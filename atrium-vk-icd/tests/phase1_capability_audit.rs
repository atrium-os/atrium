//! Phase 1 capability audit integration tests (`docs/spec/atrium-vulkan-delivery-plan.md`).
//!
//! Spawns real Aqueduct `Listener` endpoints for each negotiated backend
//! profile (presenting Tier-1 `SoftwareBackend`, non-presenting RDNA4 profile,
//! and headless `Tier2Backend`) and verifies that:
//! 1. `vkEnumerateDeviceExtensionProperties` advertises only extensions backed
//!    by real implementations on the negotiated backend (`VK_KHR_swapchain` iff
//!    `CAPS_SHARE_SURFACE`; never stubbed `VK_KHR_push_descriptor`).
//! 2. `vkCreateDevice` rejects explicitly requested unsupported/unadvertised
//!    extensions with `VK_ERROR_EXTENSION_NOT_PRESENT` (-7).
//! 3. Surface and presentation queries reconcile with negotiated presentation
//!    capability (`VK_FALSE` / zero formats / zero present modes /
//!    `VK_ERROR_SURFACE_LOST_KHR` when absent).
//! 4. Reported numeric Vulkan core limits never drop below mandatory Vulkan
//!    1.0–1.3 core minimums, while checked backends still enforce their true
//!    runtime ceilings explicitly.

mod common;

use std::ffi::{c_void, CStr};
use std::os::raw::c_char;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aqueduct_gpu::backends::{BackendId, GpuVendor};
use aqueduct_gpu::ids::ResourceId;
use aqueduct_gpu::payloads::HandshakeResponse;
use aqueduct_gpu_host::{Backend, Listener, SoftwareBackend, Tier2Backend, Tier2Registry};
use ash::vk;
use atrium_spv_loader::LoaderConfig;
use atrium_vk_icd::{
    VkExtensionProperties, vkCreateAtriumSurfaceEXT, vkCreateDevice, vkCreateImage,
    vkCreateInstance, vkCreateSwapchainKHR, vkDestroyDevice, vkDestroyImage, vkDestroyInstance,
    vkDestroySurfaceKHR, vkEnumerateDeviceExtensionProperties, vkEnumeratePhysicalDevices,
    vkGetDeviceQueue, vkGetPhysicalDeviceFeatures2, vkGetPhysicalDeviceFormatProperties,
    vkGetPhysicalDeviceImageFormatProperties, vkGetPhysicalDeviceImageFormatProperties2,
    vkGetPhysicalDeviceProperties, vkGetPhysicalDeviceProperties2,
    vkGetPhysicalDeviceSurfaceCapabilities2KHR, vkGetPhysicalDeviceSurfaceCapabilitiesKHR,
    vkGetPhysicalDeviceSurfaceFormats2KHR, vkGetPhysicalDeviceSurfaceFormatsKHR,
    vkGetPhysicalDeviceSurfacePresentModesKHR, vkGetPhysicalDeviceSurfaceSupportKHR,
    vkQueuePresentKHR,
};
use common::{EnvLock, VkDevice, VkInstance, VkPhysicalDevice, VkQueue, tmp_socket};

const VK_SUCCESS: i32 = vk::Result::SUCCESS.as_raw();
const VK_ERROR_INITIALIZATION_FAILED: i32 = vk::Result::ERROR_INITIALIZATION_FAILED.as_raw();
const VK_ERROR_EXTENSION_NOT_PRESENT: i32 = vk::Result::ERROR_EXTENSION_NOT_PRESENT.as_raw();
const VK_ERROR_FEATURE_NOT_PRESENT: i32 = vk::Result::ERROR_FEATURE_NOT_PRESENT.as_raw();
const VK_ERROR_FORMAT_NOT_SUPPORTED: i32 = vk::Result::ERROR_FORMAT_NOT_SUPPORTED.as_raw();
const VK_ERROR_SURFACE_LOST_KHR: i32 = vk::Result::ERROR_SURFACE_LOST_KHR.as_raw();

/// Host-CPU mock of a compute-only checked RDNA4 executor (no `CAPS_CHECKED_GRAPHICS`).
struct MockRdna4ComputeOnly;

impl Backend for MockRdna4ComputeOnly {
    fn identity(&self) -> BackendId {
        BackendId::new(GpuVendor::Amd, 0x1201)
    }

    fn caps(&self) -> u64 {
        HandshakeResponse::CAPS_COMPUTE
            | HandshakeResponse::CAPS_SPIRV_UPLOAD
            | HandshakeResponse::CAPS_CHECKED_COMPUTE
    }

    fn max_frame_bytes(&self) -> u32 {
        64 << 10
    }

    fn max_fences_inflight(&self) -> u32 {
        1
    }

    fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
        [0; 32]
    }

    fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
        true
    }
}

/// Host-CPU mock of `Rdna4Backend` (`amd:4609` / GFX1201) carrying the exact
/// negotiated capability flags from `aqueduct-gpu-host/src/tier3_rdna4/device.rs`
/// (no `CAPS_SHARE_SURFACE`).
struct MockRdna4Profile;

impl Backend for MockRdna4Profile {
    fn identity(&self) -> BackendId {
        BackendId::new(GpuVendor::Amd, 0x1201)
    }

    fn caps(&self) -> u64 {
        HandshakeResponse::CAPS_COMPUTE
            | HandshakeResponse::CAPS_SPIRV_UPLOAD
            | HandshakeResponse::CAPS_CHECKED_COMPUTE
            | HandshakeResponse::CAPS_CHECKED_GRAPHICS
            | HandshakeResponse::CAPS_VERTEX_COLOR
    }

    fn max_frame_bytes(&self) -> u32 {
        64 << 10
    }

    fn max_fences_inflight(&self) -> u32 {
        1
    }

    fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
        [0; 32]
    }

    fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
        true
    }
}

fn spawn_listener(name: &str, backend: Arc<dyn Backend>) -> (PathBuf, thread::JoinHandle<()>) {
    let sock = tmp_socket(name);
    let _ = std::fs::remove_file(&sock);
    let listener = Listener::bind(&sock, backend).expect("bind aqueduct listener");
    let handle = thread::spawn(move || {
        let _ = listener.accept_loop();
    });
    thread::sleep(Duration::from_millis(40));
    (sock, handle)
}

unsafe fn enumerate_device_extensions(pd: VkPhysicalDevice) -> Vec<(String, u32)> {
    assert_eq!(
        std::mem::size_of::<vk::ExtensionProperties>(),
        std::mem::size_of::<VkExtensionProperties>(),
    );
    let mut count: u32 = 99;
    // SAFETY: pd is a live physical device from this instance; count is writable.
    let r = unsafe {
        vkEnumerateDeviceExtensionProperties(pd, std::ptr::null(), &mut count, std::ptr::null_mut())
    };
    assert_eq!(r, VK_SUCCESS);
    if count == 0 {
        return Vec::new();
    }
    let mut raw = vec![vk::ExtensionProperties::default(); count as usize];
    let mut cap = count;
    // SAFETY: raw has capacity for `cap` ExtensionProperties structs of matching ABI layout.
    let r = unsafe {
        vkEnumerateDeviceExtensionProperties(
            pd,
            std::ptr::null(),
            &mut cap,
            raw.as_mut_ptr().cast::<VkExtensionProperties>(),
        )
    };
    assert_eq!(r, VK_SUCCESS);
    assert_eq!(cap, count);
    raw.into_iter()
        .map(|ext| {
            let name = ext
                .extension_name_as_c_str()
                .expect("NUL-terminated extension name")
                .to_str()
                .expect("UTF-8 extension name")
                .to_owned();
            (name, ext.spec_version)
        })
        .collect()
}

unsafe fn create_surface(instance: VkInstance, window_id: u32) -> u64 {
    let mut surf_info = [0u8; 24];
    surf_info[0..4].copy_from_slice(&1_000_310_000u32.to_le_bytes());
    surf_info[20..24].copy_from_slice(&window_id.to_le_bytes());
    let mut surface: u64 = 0;
    // SAFETY: surf_info matches VkAtriumSurfaceCreateInfoEXT layout and surface is writable.
    let r = unsafe {
        vkCreateAtriumSurfaceEXT(
            instance,
            surf_info.as_ptr().cast::<c_void>(),
            std::ptr::null(),
            &mut surface,
        )
    };
    assert_eq!(r, VK_SUCCESS);
    assert_eq!(surface, u64::from(window_id));
    surface
}

fn assert_vulkan_core_numeric_limits(l: &vk::PhysicalDeviceLimits) {
    // Vulkan 1.0–1.3 Required Limits lower bounds (never lowered below mandatory minimums).
    assert!(l.max_image_dimension1_d >= 4096);
    assert!(l.max_image_dimension2_d >= 4096);
    assert!(l.max_image_dimension3_d >= 256);
    assert!(l.max_image_dimension_cube >= 4096);
    assert!(l.max_image_array_layers >= 256);
    assert!(l.max_texel_buffer_elements >= 65536);
    assert!(l.max_uniform_buffer_range >= 16384);
    assert!(l.max_storage_buffer_range >= 128 * 1024 * 1024);
    assert!(l.max_push_constants_size >= 128);
    assert!(l.max_memory_allocation_count >= 4096);
    assert!(l.max_sampler_allocation_count >= 4000);
    assert!(l.buffer_image_granularity.is_power_of_two() && l.buffer_image_granularity <= 131072);

    assert!(l.max_bound_descriptor_sets >= 4);
    assert!(l.max_per_stage_descriptor_samplers >= 16);
    assert!(l.max_per_stage_descriptor_uniform_buffers >= 12);
    assert!(l.max_per_stage_descriptor_storage_buffers >= 4);
    assert!(l.max_per_stage_descriptor_sampled_images >= 16);
    assert!(l.max_per_stage_descriptor_storage_images >= 4);
    assert!(l.max_per_stage_descriptor_input_attachments >= 4);
    assert!(l.max_per_stage_resources >= 128);
    assert!(l.max_descriptor_set_samplers >= 96);
    assert!(l.max_descriptor_set_uniform_buffers >= 72);
    assert!(l.max_descriptor_set_uniform_buffers_dynamic >= 8);
    assert!(l.max_descriptor_set_storage_buffers >= 24);
    assert!(l.max_descriptor_set_storage_buffers_dynamic >= 4);
    assert!(l.max_descriptor_set_sampled_images >= 96);
    assert!(l.max_descriptor_set_storage_images >= 24);
    assert!(l.max_descriptor_set_input_attachments >= 4);

    assert!(l.max_vertex_input_attributes >= 16);
    assert!(l.max_vertex_input_bindings >= 16);
    assert!(l.max_vertex_input_attribute_offset >= 2047);
    assert!(l.max_vertex_input_binding_stride >= 2048);
    assert!(l.max_vertex_output_components >= 64);
    assert!(l.max_fragment_input_components >= 64);
    assert!(l.max_fragment_output_attachments >= 4);
    assert!(l.max_fragment_combined_output_resources >= 4);

    assert!(l.max_compute_shared_memory_size >= 16384);
    assert!(l.max_compute_work_group_count[0] >= 65535);
    assert!(l.max_compute_work_group_count[1] >= 65535);
    assert!(l.max_compute_work_group_count[2] >= 65535);
    assert!(l.max_compute_work_group_invocations >= 128);
    assert!(l.max_compute_work_group_size[0] >= 128);
    assert!(l.max_compute_work_group_size[1] >= 128);
    assert!(l.max_compute_work_group_size[2] >= 64);

    assert!(l.sub_pixel_precision_bits >= 4);
    assert!(l.sub_texel_precision_bits >= 4);
    assert!(l.mipmap_precision_bits >= 4);
    assert!(l.max_draw_indexed_index_value >= (1 << 24) - 1);
    assert!(l.max_draw_indirect_count >= 1);
    assert!(l.max_sampler_lod_bias >= 2.0);
    assert!(l.max_sampler_anisotropy >= 1.0);
    assert!(l.max_viewports >= 1);
    assert!(l.max_viewport_dimensions[0] >= l.max_image_dimension2_d);
    assert!(l.max_viewport_dimensions[1] >= l.max_image_dimension2_d);
    assert!(l.viewport_bounds_range[0] <= -(2.0 * l.max_viewport_dimensions[0] as f32));
    assert!(l.viewport_bounds_range[1] >= (2.0 * l.max_viewport_dimensions[0] as f32) - 1.0);
    assert!(l.min_memory_map_alignment >= 64 && l.min_memory_map_alignment.is_power_of_two());
    assert!(l.min_texel_buffer_offset_alignment <= 256 && l.min_texel_buffer_offset_alignment.is_power_of_two());
    assert!(l.min_uniform_buffer_offset_alignment <= 256 && l.min_uniform_buffer_offset_alignment.is_power_of_two());
    assert!(l.min_storage_buffer_offset_alignment <= 256 && l.min_storage_buffer_offset_alignment.is_power_of_two());
    assert!(l.min_texel_offset <= -8 && l.max_texel_offset >= 7);
    assert!(l.max_framebuffer_width >= 4096);
    assert!(l.max_framebuffer_height >= 4096);
    assert!(l.max_framebuffer_layers >= 256);
    assert!(l.max_color_attachments >= 4);
    assert!(l.max_sample_mask_words >= 1);
    assert!(l.discrete_queue_priorities >= 2);
    assert!(l.non_coherent_atom_size <= 256 && l.non_coherent_atom_size.is_power_of_two());
}

#[test]
fn presenting_software_backend_advertises_swapchain_only_and_enforces_extensions() {
    let (sock, _server) = spawn_listener("p1-presenting", Arc::new(SoftwareBackend::new()));
    let _env = EnvLock::set(&sock);

    let mut instance: VkInstance = std::ptr::null_mut();
    // SAFETY: instance out-pointer is valid.
    assert_eq!(
        unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance) },
        VK_SUCCESS,
    );
    let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
    let mut count: u32 = 1;
    // SAFETY: instance is live and pds holds 1 slot.
    assert_eq!(unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()) }, VK_SUCCESS);
    assert_eq!(count, 1);
    let pd = pds[0];

    // Advertises ONLY VK_KHR_swapchain (rev 70); stubbed VK_KHR_push_descriptor is withheld.
    // SAFETY: pd is live.
    let exts = unsafe { enumerate_device_extensions(pd) };
    assert_eq!(exts, vec![("VK_KHR_swapchain".to_owned(), 70)]);

    // Surface queries report presentation support for queue family 0 and reject family 1.
    // SAFETY: instance is live.
    let surface = unsafe { create_surface(instance, 77) };
    let mut supported: u32 = 0;
    // SAFETY: pd is live and supported is writable.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(pd, 0, surface, &mut supported) }, VK_SUCCESS);
    assert_eq!(supported, vk::TRUE);
    // SAFETY: pd is live and supported is writable.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(pd, 1, surface, &mut supported) }, VK_SUCCESS);
    assert_eq!(supported, vk::FALSE);

    let mut caps = vk::SurfaceCapabilitiesKHR::default();
    // SAFETY: pd is live and caps matches VkSurfaceCapabilitiesKHR.
    assert_eq!(
        unsafe { vkGetPhysicalDeviceSurfaceCapabilitiesKHR(pd, surface, (&mut caps as *mut vk::SurfaceCapabilitiesKHR).cast::<c_void>()) },
        VK_SUCCESS,
    );
    assert!(caps.min_image_count >= 1);

    let mut fmt_count: u32 = 0;
    // SAFETY: pd is live.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceFormatsKHR(pd, surface, &mut fmt_count, std::ptr::null_mut()) }, VK_SUCCESS);
    assert_eq!(fmt_count, 4);

    let mut mode_count: u32 = 0;
    // SAFETY: pd is live.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfacePresentModesKHR(pd, surface, &mut mode_count, std::ptr::null_mut()) }, VK_SUCCESS);
    assert_eq!(mode_count, 1);

    // vkCreateDevice accepts VK_KHR_swapchain.
    let swapchain_ext = [c"VK_KHR_swapchain".as_ptr()];
    let ok_info = vk::DeviceCreateInfo::default().enabled_extension_names(&swapchain_ext);
    let mut device: VkDevice = std::ptr::null_mut();
    // SAFETY: pd is live and ok_info is valid for this call.
    assert_eq!(
        unsafe { vkCreateDevice(pd, (&ok_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut device) },
        VK_SUCCESS,
    );
    assert!(!device.is_null());
    // SAFETY: device was created above.
    unsafe { vkDestroyDevice(device, std::ptr::null()); }

    // vkCreateDevice rejects stubbed VK_KHR_push_descriptor and unknown extensions.
    for ext_name in [c"VK_KHR_push_descriptor", c"VK_KHR_nonexistent_ext"] {
        let exts = [ext_name.as_ptr()];
        let bad_info = vk::DeviceCreateInfo::default().enabled_extension_names(&exts);
        let mut rejected: VkDevice = std::ptr::null_mut();
        // SAFETY: pd is live and bad_info is valid for this call.
        let r = unsafe {
            vkCreateDevice(pd, (&bad_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut rejected)
        };
        assert_eq!(r, VK_ERROR_EXTENSION_NOT_PRESENT, "must reject {ext_name:?}");
        assert!(rejected.is_null());
    }

    // SAFETY: handles belong to this test.
    unsafe {
        vkDestroySurfaceKHR(instance, surface, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn non_presenting_rdna4_profile_withholds_swapchain_and_rejects_presentation() {
    let (sock, _server) = spawn_listener("p1-rdna4", Arc::new(MockRdna4Profile));
    let _env = EnvLock::set(&sock);

    let mut instance: VkInstance = std::ptr::null_mut();
    // SAFETY: instance out-pointer is valid.
    assert_eq!(
        unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance) },
        VK_SUCCESS,
    );
    let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
    let mut count: u32 = 1;
    // SAFETY: instance is live.
    assert_eq!(unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()) }, VK_SUCCESS);
    assert_eq!(count, 1);
    let pd = pds[0];

    // Confirm negotiated backend identity matches R9700 GFX1201 (`amd:4609`) and API 1.3.0.
    let mut props = vk::PhysicalDeviceProperties::default();
    // SAFETY: pd is live and props is writable.
    unsafe { vkGetPhysicalDeviceProperties(pd, &mut props); }
    assert_eq!(props.vendor_id, GpuVendor::Amd as u32);
    assert_eq!(props.device_id, 0x1201);
    assert_eq!(props.api_version, vk::make_api_version(0, 1, 3, 0));
    // SAFETY: device_name is NUL-terminated by vkGetPhysicalDeviceProperties.
    let dev_name = unsafe { CStr::from_ptr(props.device_name.as_ptr() as *const c_char) };
    assert_eq!(dev_name.to_str().unwrap(), "atrium-vk-icd (amd:4609)");

    // No device extensions advertised when CAPS_SHARE_SURFACE is absent.
    // SAFETY: pd is live.
    let exts = unsafe { enumerate_device_extensions(pd) };
    assert!(exts.is_empty(), "RDNA4 profile without presentation must advertise 0 extensions, got {exts:?}");

    // Surface queries report no presentation support on this physical device.
    // SAFETY: instance is live.
    let surface = unsafe { create_surface(instance, 88) };
    let mut supported: u32 = vk::TRUE;
    // SAFETY: pd is live and supported is writable.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(pd, 0, surface, &mut supported) }, VK_SUCCESS);
    assert_eq!(supported, vk::FALSE);

    let mut caps_bytes = [0x5Au8; 52];
    // SAFETY: pd is live and caps_bytes holds VkSurfaceCapabilitiesKHR (52 bytes).
    assert_eq!(
        unsafe { vkGetPhysicalDeviceSurfaceCapabilitiesKHR(pd, surface, caps_bytes.as_mut_ptr().cast::<c_void>()) },
        VK_ERROR_SURFACE_LOST_KHR,
    );
    assert!(caps_bytes.iter().all(|&b| b == 0), "rejected surface caps must be zeroed");

    let mut surface_info2 = [0u8; 24];
    surface_info2[0..4].copy_from_slice(&(vk::StructureType::PHYSICAL_DEVICE_SURFACE_INFO_2_KHR.as_raw() as u32).to_le_bytes());
    surface_info2[16..24].copy_from_slice(&surface.to_le_bytes());
    let mut caps2_bytes = [0x5Au8; 16 + 52];
    caps2_bytes[8..16].copy_from_slice(&0u64.to_le_bytes());
    // SAFETY: surface_info2 and caps2_bytes match *2KHR ABI layouts.
    assert_eq!(
        unsafe {
            vkGetPhysicalDeviceSurfaceCapabilities2KHR(
                pd,
                surface_info2.as_ptr().cast::<c_void>(),
                caps2_bytes.as_mut_ptr().cast::<c_void>(),
            )
        },
        VK_ERROR_SURFACE_LOST_KHR,
    );
    assert!(caps2_bytes[16..].iter().all(|&b| b == 0));

    let mut fmt_count: u32 = 99;
    // SAFETY: pd is live.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceFormatsKHR(pd, surface, &mut fmt_count, std::ptr::null_mut()) }, VK_SUCCESS);
    assert_eq!(fmt_count, 0);

    let mut fmt2_count: u32 = 99;
    // SAFETY: pd is live and surface_info2 is valid.
    assert_eq!(
        unsafe {
            vkGetPhysicalDeviceSurfaceFormats2KHR(
                pd,
                surface_info2.as_ptr().cast::<c_void>(),
                &mut fmt2_count,
                std::ptr::null_mut(),
            )
        },
        VK_SUCCESS,
    );
    assert_eq!(fmt2_count, 0);

    let mut mode_count: u32 = 99;
    // SAFETY: pd is live.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfacePresentModesKHR(pd, surface, &mut mode_count, std::ptr::null_mut()) }, VK_SUCCESS);
    assert_eq!(mode_count, 0);

    // Explicitly requesting VK_KHR_swapchain or VK_KHR_push_descriptor fails with VK_ERROR_EXTENSION_NOT_PRESENT.
    for ext_name in [c"VK_KHR_swapchain", c"VK_KHR_push_descriptor"] {
        let req = [ext_name.as_ptr()];
        let info = vk::DeviceCreateInfo::default().enabled_extension_names(&req);
        let mut rejected: VkDevice = std::ptr::null_mut();
        // SAFETY: pd is live and info is valid.
        let r = unsafe {
            vkCreateDevice(pd, (&info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut rejected)
        };
        assert_eq!(r, VK_ERROR_EXTENSION_NOT_PRESENT, "RDNA4 profile must reject {ext_name:?}");
        assert!(rejected.is_null());
    }

    // Creating a device with zero extensions succeeds.
    let empty_info = vk::DeviceCreateInfo::default();
    let mut device: VkDevice = std::ptr::null_mut();
    // SAFETY: pd is live and empty_info is valid.
    assert_eq!(
        unsafe { vkCreateDevice(pd, (&empty_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut device) },
        VK_SUCCESS,
    );
    assert!(!device.is_null());

    // Even direct swapchain creation and queue present fail explicitly on a checked non-presenting backend.
    let mut sc_info = [0u8; 104];
    sc_info[0..4].copy_from_slice(&(vk::StructureType::SWAPCHAIN_CREATE_INFO_KHR.as_raw() as u32).to_le_bytes());
    sc_info[24..32].copy_from_slice(&surface.to_le_bytes());
    sc_info[32..36].copy_from_slice(&2u32.to_le_bytes());
    sc_info[36..40].copy_from_slice(&(vk::Format::R8G8B8A8_UNORM.as_raw() as u32).to_le_bytes());
    sc_info[44..48].copy_from_slice(&8u32.to_le_bytes());
    sc_info[48..52].copy_from_slice(&8u32.to_le_bytes());
    sc_info[52..56].copy_from_slice(&1u32.to_le_bytes());
    sc_info[56..60].copy_from_slice(&vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw().to_le_bytes());
    let mut swapchain: u64 = 0xDEAD;
    // SAFETY: device is live and sc_info matches VkSwapchainCreateInfoKHR.
    assert_eq!(
        unsafe { vkCreateSwapchainKHR(device, sc_info.as_ptr().cast::<c_void>(), std::ptr::null(), &mut swapchain) },
        VK_ERROR_SURFACE_LOST_KHR,
    );
    assert_eq!(swapchain, 0);

    let mut queue: VkQueue = std::ptr::null_mut();
    // SAFETY: device is live.
    unsafe { vkGetDeviceQueue(device, 0, 0, &mut queue); }
    assert!(!queue.is_null());
    let mut present_result: i32 = VK_SUCCESS;
    let sc_arr = [0u64];
    let idx_arr = [0u32];
    let mut present_info = [0u8; 64];
    present_info[0..4].copy_from_slice(&(vk::StructureType::PRESENT_INFO_KHR.as_raw() as u32).to_le_bytes());
    present_info[32..36].copy_from_slice(&1u32.to_le_bytes());
    present_info[40..48].copy_from_slice(&(sc_arr.as_ptr() as u64).to_le_bytes());
    present_info[48..56].copy_from_slice(&(idx_arr.as_ptr() as u64).to_le_bytes());
    present_info[56..64].copy_from_slice(&(&mut present_result as *mut i32 as u64).to_le_bytes());
    // SAFETY: queue is live and present_info matches VkPresentInfoKHR.
    assert_eq!(
        unsafe { vkQueuePresentKHR(queue, present_info.as_ptr().cast::<c_void>()) },
        VK_ERROR_SURFACE_LOST_KHR,
    );
    assert_eq!(present_result, VK_ERROR_SURFACE_LOST_KHR);

    // SAFETY: handles belong to this test.
    unsafe {
        vkDestroyDevice(device, std::ptr::null());
        vkDestroySurfaceKHR(instance, surface, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn tier2_headless_backend_withholds_swapchain_and_enforces_device_extensions() {
    let cache_dir = tempfile::TempDir::new().expect("tempdir");
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: PathBuf::from("/nonexistent/atrium-spv-compile"),
    }));
    let (sock, _server) = spawn_listener("p1-tier2", Arc::new(Tier2Backend::new(registry)));
    let _env = EnvLock::set(&sock);

    let mut instance: VkInstance = std::ptr::null_mut();
    // SAFETY: instance out-pointer is valid.
    assert_eq!(
        unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance) },
        VK_SUCCESS,
    );
    let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
    let mut count: u32 = 1;
    // SAFETY: instance is live.
    assert_eq!(unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()) }, VK_SUCCESS);
    assert_eq!(count, 1);
    let pd = pds[0];

    // Tier2Backend negotiates caps == 0 (no CAPS_SHARE_SURFACE), so 0 extensions advertised.
    // SAFETY: pd is live.
    assert!(unsafe { enumerate_device_extensions(pd) }.is_empty());

    // SAFETY: instance is live.
    let surface = unsafe { create_surface(instance, 99) };
    let mut supported: u32 = vk::TRUE;
    // SAFETY: pd is live.
    assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(pd, 0, surface, &mut supported) }, VK_SUCCESS);
    assert_eq!(supported, vk::FALSE);

    // Requesting VK_KHR_swapchain fails with VK_ERROR_EXTENSION_NOT_PRESENT.
    let swapchain_ext = [c"VK_KHR_swapchain".as_ptr()];
    let bad_info = vk::DeviceCreateInfo::default().enabled_extension_names(&swapchain_ext);
    let mut rejected: VkDevice = std::ptr::null_mut();
    // SAFETY: pd is live and bad_info is valid.
    assert_eq!(
        unsafe { vkCreateDevice(pd, (&bad_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut rejected) },
        VK_ERROR_EXTENSION_NOT_PRESENT,
    );
    assert!(rejected.is_null());

    // Requesting zero extensions succeeds.
    let ok_info = vk::DeviceCreateInfo::default();
    let mut device: VkDevice = std::ptr::null_mut();
    // SAFETY: pd is live and ok_info is valid.
    assert_eq!(
        unsafe { vkCreateDevice(pd, (&ok_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut device) },
        VK_SUCCESS,
    );
    assert!(!device.is_null());

    // SAFETY: handles belong to this test.
    unsafe {
        vkDestroyDevice(device, std::ptr::null());
        vkDestroySurfaceKHR(instance, surface, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn numeric_vulkan_core_limits_audit_never_lowers_below_mandatory_minimums() {
    for (label, backend) in [
        ("p1-limits-sw", Arc::new(SoftwareBackend::new()) as Arc<dyn Backend>),
        ("p1-limits-rdna4", Arc::new(MockRdna4Profile) as Arc<dyn Backend>),
    ] {
        let (sock, _server) = spawn_listener(label, backend);
        let _env = EnvLock::set(&sock);

        let mut instance: VkInstance = std::ptr::null_mut();
        // SAFETY: instance out-pointer is valid.
        assert_eq!(
            unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance) },
            VK_SUCCESS,
        );
        let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
        let mut count: u32 = 1;
        // SAFETY: instance is live.
        assert_eq!(unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()) }, VK_SUCCESS);
        assert_eq!(count, 1);
        let pd = pds[0];

        let mut props = vk::PhysicalDeviceProperties::default();
        // SAFETY: pd is live and props is writable.
        unsafe { vkGetPhysicalDeviceProperties(pd, &mut props); }
        assert_vulkan_core_numeric_limits(&props.limits);

        if label == "p1-limits-rdna4" {
            // Confirm limits were NOT lowered below Vulkan core minimums to hide the F6 64x64 ceiling,
            // while the checked graphics path still rejects >64x64 image creation explicitly.
            assert_eq!(props.limits.max_image_dimension2_d, 16384);
            assert_eq!(props.limits.max_compute_work_group_count, [65535, 65535, 65535]);

            let ok_info = vk::DeviceCreateInfo::default();
            let mut device: VkDevice = std::ptr::null_mut();
            // SAFETY: pd is live.
            assert_eq!(
                unsafe { vkCreateDevice(pd, (&ok_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut device) },
                VK_SUCCESS,
            );

            let too_big = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .extent(vk::Extent3D { width: 128, height: 128, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            let mut img: u64 = 0;
            // SAFETY: device is live and too_big is a valid VkImageCreateInfo.
            assert_eq!(
                unsafe { vkCreateImage(device, (&too_big as *const vk::ImageCreateInfo).cast::<c_void>(), std::ptr::null(), &mut img) },
                VK_ERROR_FORMAT_NOT_SUPPORTED,
                "checked RDNA4 profile must explicitly reject >64x64 images",
            );
            assert_eq!(img, 0);

            let fits = vk::ImageCreateInfo {
                extent: vk::Extent3D { width: 8, height: 8, depth: 1 },
                ..too_big
            };
            // SAFETY: device is live and fits is a valid VkImageCreateInfo.
            assert_eq!(
                unsafe { vkCreateImage(device, (&fits as *const vk::ImageCreateInfo).cast::<c_void>(), std::ptr::null(), &mut img) },
                VK_SUCCESS,
            );
            assert_ne!(img, 0);

            // SAFETY: handles belong to this test.
            unsafe {
                vkDestroyImage(device, img, std::ptr::null());
                vkDestroyDevice(device, std::ptr::null());
            }
        }

        // SAFETY: instance was created above.
        unsafe { vkDestroyInstance(instance, std::ptr::null()); }
        let _ = std::fs::remove_file(&sock);
    }
}

#[test]
fn properties2_features2_formats_and_device_validation_over_aqueduct_backends() {
    let cache_dir = tempfile::TempDir::new().expect("tempdir");
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: PathBuf::from("/nonexistent/atrium-spv-compile"),
    }));

    // 1. Checked RDNA4 graphics (`amd:4609`): wave32 subgroup, 64 MiB buffer/alloc,
    //    64x64 1-mip R8G8B8A8_UNORM OPTIMAL image format properties, strict feature/queue checks.
    {
        let (sock, _server) = spawn_listener("p1-pnext-rdna4", Arc::new(MockRdna4Profile));
        let _env = EnvLock::set(&sock);

        let mut instance: VkInstance = std::ptr::null_mut();
        // SAFETY: instance out-pointer is valid.
        assert_eq!(unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance) }, VK_SUCCESS);
        let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
        let mut count: u32 = 1;
        // SAFETY: instance is live.
        assert_eq!(unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()) }, VK_SUCCESS);
        let pd = pds[0];

        let mut drv = vk::PhysicalDeviceDriverProperties::default();
        let mut sg = vk::PhysicalDeviceSubgroupProperties {
            p_next: (&mut drv as *mut vk::PhysicalDeviceDriverProperties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p13 = vk::PhysicalDeviceVulkan13Properties {
            p_next: (&mut sg as *mut vk::PhysicalDeviceSubgroupProperties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p12 = vk::PhysicalDeviceVulkan12Properties {
            p_next: (&mut p13 as *mut vk::PhysicalDeviceVulkan13Properties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p11 = vk::PhysicalDeviceVulkan11Properties {
            p_next: (&mut p12 as *mut vk::PhysicalDeviceVulkan12Properties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p2 = vk::PhysicalDeviceProperties2 {
            p_next: (&mut p11 as *mut vk::PhysicalDeviceVulkan11Properties).cast::<c_void>(),
            ..Default::default()
        };
        // SAFETY: pd is live and p2 chains writable Vulkan 1.1/1.2/1.3/Subgroup/Driver structs.
        unsafe { vkGetPhysicalDeviceProperties2(pd, (&mut p2 as *mut vk::PhysicalDeviceProperties2).cast::<c_void>()); }
        assert_eq!(sg.subgroup_size, 32);
        assert_eq!(p11.subgroup_size, 32);
        assert_eq!(p11.max_memory_allocation_size, 64 * 1024 * 1024);
        assert_eq!(p13.min_subgroup_size, 32);
        assert_eq!(p13.max_subgroup_size, 32);
        assert_eq!(p13.max_compute_workgroup_subgroups, 4);
        assert_eq!(p13.max_buffer_size, 64 * 1024 * 1024);
        assert_eq!(drv.driver_name_as_c_str().unwrap().to_str().unwrap(), "Atrium Vulkan ICD");
        assert_eq!(drv.driver_info_as_c_str().unwrap().to_str().unwrap(), "atrium-vk-icd (amd:4609)");
        assert_eq!(p12.driver_info_as_c_str().unwrap().to_str().unwrap(), "atrium-vk-icd (amd:4609)");

        // Features2 clears dirtied 1.1/1.2/1.3 feature structs to VK_FALSE.
        let mut f13 = vk::PhysicalDeviceVulkan13Features { dynamic_rendering: vk::TRUE, ..Default::default() };
        let mut f12 = vk::PhysicalDeviceVulkan12Features {
            p_next: (&mut f13 as *mut vk::PhysicalDeviceVulkan13Features).cast::<c_void>(),
            timeline_semaphore: vk::TRUE,
            ..Default::default()
        };
        let mut f11 = vk::PhysicalDeviceVulkan11Features {
            p_next: (&mut f12 as *mut vk::PhysicalDeviceVulkan12Features).cast::<c_void>(),
            multiview: vk::TRUE,
            ..Default::default()
        };
        let mut f2 = vk::PhysicalDeviceFeatures2 {
            p_next: (&mut f11 as *mut vk::PhysicalDeviceVulkan11Features).cast::<c_void>(),
            ..Default::default()
        };
        // SAFETY: pd is live and f2 chain is writable.
        unsafe { vkGetPhysicalDeviceFeatures2(pd, (&mut f2 as *mut vk::PhysicalDeviceFeatures2).cast::<c_void>()); }
        assert_eq!(f11.multiview, vk::FALSE);
        assert_eq!(f12.timeline_semaphore, vk::FALSE);
        assert_eq!(f13.dynamic_rendering, vk::FALSE);

        // Format and ImageFormatProperties2 reflect RDNA4's real 64x64 / R8G8B8A8_UNORM / 1-mip limits.
        let mut fp = vk::FormatProperties::default();
        // SAFETY: pd and fp are valid.
        unsafe { vkGetPhysicalDeviceFormatProperties(pd, vk::Format::R8G8B8A8_UNORM, &mut fp); }
        assert_eq!(fp.optimal_tiling_features, vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::TRANSFER_SRC);
        assert!(fp.linear_tiling_features.is_empty());

        let info2 = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(vk::Format::R8G8B8A8_UNORM)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC);
        let mut out2 = vk::ImageFormatProperties2::default();
        // SAFETY: pd, info2, and out2 are valid.
        assert_eq!(
            unsafe {
                vkGetPhysicalDeviceImageFormatProperties2(
                    pd,
                    (&info2 as *const vk::PhysicalDeviceImageFormatInfo2).cast::<c_void>(),
                    (&mut out2 as *mut vk::ImageFormatProperties2).cast::<c_void>(),
                )
            },
            VK_SUCCESS,
        );
        assert_eq!(out2.image_format_properties.max_extent, vk::Extent3D { width: 64, height: 64, depth: 1 });
        assert_eq!(out2.image_format_properties.max_mip_levels, 1);
        assert_eq!(out2.image_format_properties.max_array_layers, 1);

        // Unsupported format on RDNA4 is rejected with VK_ERROR_FORMAT_NOT_SUPPORTED.
        let mut ifp = vk::ImageFormatProperties::default();
        // SAFETY: pd and ifp are valid.
        assert_eq!(
            unsafe {
                vkGetPhysicalDeviceImageFormatProperties(
                    pd,
                    vk::Format::B8G8R8A8_UNORM,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT,
                    vk::ImageCreateFlags::empty(),
                    &mut ifp,
                )
            },
            VK_ERROR_FORMAT_NOT_SUPPORTED,
        );

        // vkCreateDevice rejects unsupported features (VK_ERROR_FEATURE_NOT_PRESENT) and invalid queues.
        let prio = [1.0_f32];
        let valid_q = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&prio)];
        let bad_feats = vk::PhysicalDeviceFeatures { robust_buffer_access: vk::TRUE, ..Default::default() };
        let bad_feat_info = vk::DeviceCreateInfo::default().queue_create_infos(&valid_q).enabled_features(&bad_feats);
        let mut dev: VkDevice = std::ptr::null_mut();
        // SAFETY: pd and bad_feat_info are valid.
        assert_eq!(
            unsafe { vkCreateDevice(pd, (&bad_feat_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut dev) },
            VK_ERROR_FEATURE_NOT_PRESENT,
        );
        assert!(dev.is_null());

        let bad_q = [vk::DeviceQueueCreateInfo::default().queue_family_index(1).queue_priorities(&prio)];
        let bad_q_info = vk::DeviceCreateInfo::default().queue_create_infos(&bad_q);
        // SAFETY: pd and bad_q_info are valid.
        assert_eq!(
            unsafe { vkCreateDevice(pd, (&bad_q_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut dev) },
            VK_ERROR_INITIALIZATION_FAILED,
        );
        assert!(dev.is_null());

        // Valid queue create info + all-false features succeeds.
        let ok_feats = vk::PhysicalDeviceFeatures::default();
        let ok_info = vk::DeviceCreateInfo::default().queue_create_infos(&valid_q).enabled_features(&ok_feats);
        // SAFETY: pd and ok_info are valid.
        assert_eq!(
            unsafe { vkCreateDevice(pd, (&ok_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut dev) },
            VK_SUCCESS,
        );
        assert!(!dev.is_null());

        // SAFETY: handles belong to this test.
        unsafe {
            vkDestroyDevice(dev, std::ptr::null());
            vkDestroyInstance(instance, std::ptr::null());
        }
        let _ = std::fs::remove_file(&sock);
    }

    // 2. Checked compute-only RDNA4 rejects all image formats and reports COMPUTE-only subgroup stages.
    {
        let (sock, _server) = spawn_listener("p1-pnext-rdna4-cs", Arc::new(MockRdna4ComputeOnly));
        let _env = EnvLock::set(&sock);

        let mut instance: VkInstance = std::ptr::null_mut();
        // SAFETY: instance out-pointer is valid.
        assert_eq!(unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance) }, VK_SUCCESS);
        let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
        let mut count: u32 = 1;
        // SAFETY: instance is live.
        assert_eq!(unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()) }, VK_SUCCESS);
        let pd = pds[0];

        let mut sg = vk::PhysicalDeviceSubgroupProperties::default();
        let mut p2 = vk::PhysicalDeviceProperties2 {
            p_next: (&mut sg as *mut vk::PhysicalDeviceSubgroupProperties).cast::<c_void>(),
            ..Default::default()
        };
        // SAFETY: pd and p2 chain are valid.
        unsafe { vkGetPhysicalDeviceProperties2(pd, (&mut p2 as *mut vk::PhysicalDeviceProperties2).cast::<c_void>()); }
        assert_eq!(sg.subgroup_size, 32);
        assert_eq!(sg.supported_stages, vk::ShaderStageFlags::COMPUTE);

        let mut ifp = vk::ImageFormatProperties::default();
        // SAFETY: pd and ifp are valid.
        assert_eq!(
            unsafe {
                vkGetPhysicalDeviceImageFormatProperties(
                    pd,
                    vk::Format::R8G8B8A8_UNORM,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT,
                    vk::ImageCreateFlags::empty(),
                    &mut ifp,
                )
            },
            VK_ERROR_FORMAT_NOT_SUPPORTED,
        );

        // SAFETY: instance was created above.
        unsafe { vkDestroyInstance(instance, std::ptr::null()); }
        let _ = std::fs::remove_file(&sock);
    }

    // 3. Tier2Backend (`software:2`): subgroup_size 1, 256 MiB maxBufferSize, 16384x16384 14-mip image format props.
    {
        let (sock, _server) = spawn_listener("p1-pnext-tier2", Arc::new(Tier2Backend::new(registry)));
        let _env = EnvLock::set(&sock);

        let mut instance: VkInstance = std::ptr::null_mut();
        // SAFETY: instance out-pointer is valid.
        assert_eq!(unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance) }, VK_SUCCESS);
        let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
        let mut count: u32 = 1;
        // SAFETY: instance is live.
        assert_eq!(unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()) }, VK_SUCCESS);
        let pd = pds[0];

        let mut p13 = vk::PhysicalDeviceVulkan13Properties::default();
        let mut sg = vk::PhysicalDeviceSubgroupProperties {
            p_next: (&mut p13 as *mut vk::PhysicalDeviceVulkan13Properties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p2 = vk::PhysicalDeviceProperties2 {
            p_next: (&mut sg as *mut vk::PhysicalDeviceSubgroupProperties).cast::<c_void>(),
            ..Default::default()
        };
        // SAFETY: pd and p2 chain are valid.
        unsafe { vkGetPhysicalDeviceProperties2(pd, (&mut p2 as *mut vk::PhysicalDeviceProperties2).cast::<c_void>()); }
        assert_eq!(sg.subgroup_size, 1);
        assert_eq!(p13.max_buffer_size, 256 * 1024 * 1024);

        let mut ifp = vk::ImageFormatProperties::default();
        // SAFETY: pd and ifp are valid.
        assert_eq!(
            unsafe {
                vkGetPhysicalDeviceImageFormatProperties(
                    pd,
                    vk::Format::B8G8R8A8_UNORM,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT,
                    vk::ImageCreateFlags::empty(),
                    &mut ifp,
                )
            },
            VK_SUCCESS,
        );
        assert_eq!(ifp.max_extent, vk::Extent3D { width: 16384, height: 16384, depth: 1 });
        assert_eq!(ifp.max_mip_levels, 14);
        assert_eq!(ifp.max_array_layers, 256);

        // SAFETY: instance was created above.
        unsafe { vkDestroyInstance(instance, std::ptr::null()); }
        let _ = std::fs::remove_file(&sock);
    }
}
