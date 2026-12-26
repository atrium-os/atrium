//! Direct host mapping (`ATRIUM_VK_DIRECT_MAP=1`), driver side, against a
//! real `Session` whose backend hands out a file as each region's map fd:
//! the app's pointer is into that fd's pages (no copy), a second map of
//! mapped memory is refused, two threads racing to map one memory end with
//! one mapping and one map fd, and an image cannot bind mapped memory.

mod common;

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::thread;

use aqueduct::Connection;
use aqueduct_gpu::backends::{BackendId, GpuVendor};
use aqueduct_gpu::payloads::{HandshakeResponse, ImageCreatePayload};
use aqueduct_gpu::ResourceId;
use aqueduct_gpu_host::{Backend, Session};
use ash::vk;

const MAPPED: u64 = 1 << 20;

/// Each region's "BO" is a file of `MAPPED` bytes; the test reads it back
/// through the file to see what the app's pointer wrote.
#[derive(Default)]
struct Regions {
    files: Vec<(ResourceId, std::fs::File)>,
}

struct MapBackend {
    regions: Arc<Mutex<Regions>>,
}

impl Backend for MapBackend {
    fn identity(&self) -> BackendId {
        BackendId::new(GpuVendor::Amd, 0x13c0)
    }
    fn caps(&self) -> u64 {
        HandshakeResponse::CAPS_FULL_GRAPHICS
            | HandshakeResponse::CAPS_CHECKED_COMPUTE
            | HandshakeResponse::CAPS_CHECKED_GRAPHICS
    }
    fn max_frame_bytes(&self) -> u32 {
        4 * 1024 * 1024
    }
    fn max_fences_inflight(&self) -> u32 {
        32
    }
    fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
        [0x3D; 32]
    }
    fn submit_frame(&self, _fence: ResourceId, _timeline: u64, _frame: &[u8]) -> bool {
        true
    }
    fn image_create_full(&self, _id: ResourceId, _req: &ImageCreatePayload) -> Result<(), String> {
        Ok(())
    }
    fn memory_region_map_fd(&self, region: ResourceId) -> Result<Option<(OwnedFd, u64)>, String> {
        let f = tempfile::tempfile().map_err(|e| e.to_string())?;
        f.set_len(MAPPED).map_err(|e| e.to_string())?;
        let fd = f.as_fd().try_clone_to_owned().map_err(|e| e.to_string())?;
        self.regions.lock().unwrap().files.push((region, f));
        Ok(Some((fd, MAPPED)))
    }
}

unsafe extern "system" fn gipa(instance: vk::Instance, name: *const std::os::raw::c_char) -> vk::PFN_vkVoidFunction {
    use ash::vk::Handle;
    // SAFETY: forwards to the ICD's entry point with the loader's arguments.
    let raw = unsafe { atrium_vk_icd::vk_icdGetInstanceProcAddr(instance.as_raw() as *mut std::ffi::c_void, name) };
    // SAFETY: the ICD returns Vulkan function pointers or null.
    unsafe { std::mem::transmute(raw) }
}

#[test]
fn a_mapping_is_the_executors_pages_and_one_memory_gets_one() {
    std::env::set_var("ATRIUM_VK_DIRECT_MAP", "1");
    let sock = common::tmp_socket("direct-map");
    let _ = std::fs::remove_file(&sock);
    let _env = common::EnvLock::set(&sock);
    let listener = UnixListener::bind(&sock).expect("bind");
    let regions = Arc::new(Mutex::new(Regions::default()));
    let backend = Arc::new(MapBackend { regions: Arc::clone(&regions) });
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        Session::new(Connection::wrap(stream).expect("wrap"), backend).run()
    });

    // SAFETY: `gipa` forwards to the ICD; every object below is destroyed
    // before the instance, and mappings are written only while mapped.
    unsafe {
        let entry = ash::Entry::from_static_fn(ash::StaticFn { get_instance_proc_addr: gipa });
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let instance = entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None).expect("instance");
        let pd = instance.enumerate_physical_devices().expect("pds")[0];
        let qi = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&[1.0])];
        let dev = instance.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qi), None).expect("device");
        let alloc = || {
            dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(65536).memory_type_index(0), None)
                .expect("host-visible memory")
        };
        let file_of = |n: usize| regions.lock().unwrap().files[n].1.try_clone().unwrap();

        // 1. The pointer is into the map fd's pages: a write shows in the file.
        let a = alloc();
        let p = dev.map_memory(a, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()).expect("map").cast::<u32>();
        assert_eq!(regions.lock().unwrap().files.len(), 1, "the first map asked for one map fd");
        for i in 0..16 {
            p.add(i).write_volatile(0xd1ec_0000 | i as u32);
        }
        let mut word = [0u8; 4];
        file_of(0).read_exact_at(&mut word, 15 * 4).unwrap();
        assert_eq!(u32::from_le_bytes(word), 0xd1ec_000f, "the write reached the executor's pages");
        file_of(0).write_all_at(&0x5eed_u32.to_le_bytes(), 64).unwrap();
        assert_eq!(p.add(16).read_volatile(), 0x5eed, "the executor's write shows through the pointer");

        // 2. A second map while mapped is refused; after unmap, a map is the same pages.
        assert!(dev.map_memory(a, 0, 64, vk::MemoryMapFlags::empty()).is_err(), "a second map of mapped memory");
        dev.unmap_memory(a);
        let q = dev.map_memory(a, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()).expect("map again").cast::<u32>();
        assert_eq!(q.add(15).read_volatile(), 0xd1ec_000f);
        assert_eq!(regions.lock().unwrap().files.len(), 1, "a remap asks for no new fd");
        dev.unmap_memory(a);

        // 3. Two threads race to map one memory: one mapping, one map fd.
        let b = alloc();
        let (d1, d2) = (dev.clone(), dev.clone());
        let t1 = thread::spawn(move || d1.map_memory(b, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()).map(|p| p as usize));
        let t2 = thread::spawn(move || d2.map_memory(b, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()).map(|p| p as usize));
        let (r1, r2) = (t1.join().unwrap(), t2.join().unwrap());
        assert_eq!([&r1, &r2].iter().filter(|r| r.is_ok()).count(), 1, "exactly one racing map succeeds: {r1:?} {r2:?}");
        assert_eq!(regions.lock().unwrap().files.len(), 2, "the race asked for one map fd");
        dev.unmap_memory(b);

        // 4. An image cannot bind directly mapped memory.
        let img = dev
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: 16, height: 16, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::LINEAR)
                    .usage(vk::ImageUsageFlags::TRANSFER_SRC)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
            .expect("image");
        assert_eq!(dev.bind_image_memory(img, a, 0), Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY));
        dev.destroy_image(img, None);

        dev.free_memory(a, None);
        dev.free_memory(b, None);
        dev.destroy_device(None);
        instance.destroy_instance(None);
    }
    drop(server);
}
