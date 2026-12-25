//! `examples/loader_graphics_blit_convert`: `vkCmdBlitImage` between formats
//! of different pixel sizes, as an app that trusts `BLIT_SRC`/`BLIT_DST`
//! does it, read back by copy and checked against Vulkan's conversion rules.
//!
//! 1. RGBA32F 8x8 -> RGBA8 sRGB 8x8, nearest (16 bytes to 4): each texel is
//!    encoded linear -> sRGB.
//! 2. RGBA32F 8x8 -> RGBA8 sRGB 4x4, linear (a 2x downscale): each texel is
//!    the average of its 2x2 source block, then encoded.
//! 3. RGBA16F 8x8 -> RGBA8 UNORM 16x16, nearest (8 bytes to 4, a 2x upscale).
//! 4. RGBA8 UINT 8x8 -> RGBA16 UINT 8x8, nearest (integers widen).
//! 5. RGBA8 UNORM 8x8 -> RGBA32F 8x8, nearest (4 bytes to 16).
//!
//! A value off by more than one 8-bit step (or not exact for integers and
//! floats from 8-bit) fails.

use ash::vk;

unsafe fn mem_type(inst: &ash::Instance, pd: vk::PhysicalDevice, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    let mp = inst.get_physical_device_memory_properties(pd);
    (0..mp.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && mp.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

struct Ctx {
    inst: ash::Instance,
    pd: vk::PhysicalDevice,
    dev: ash::Device,
    queue: vk::Queue,
    qf: u32,
}

impl Ctx {
    fn buf(&self, bytes: u64) -> (vk::Buffer, vk::DeviceMemory, *mut u8) {
        // SAFETY: plain buffer creation on a live device; the mapping covers `bytes`.
        unsafe {
            let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
            let buf = self.dev.create_buffer(&vk::BufferCreateInfo::default().size(bytes).usage(usage), None).expect("buffer");
            let req = self.dev.get_buffer_memory_requirements(buf);
            let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_type(&self.inst, self.pd, req.memory_type_bits, want));
            let mem = self.dev.allocate_memory(&info, None).expect("buffer memory");
            self.dev.bind_buffer_memory(buf, mem, 0).expect("bind buffer");
            let map = self.dev.map_memory(mem, 0, bytes, vk::MemoryMapFlags::empty()).expect("map") as *mut u8;
            std::ptr::write_bytes(map, 0xEE, bytes as usize);
            (buf, mem, map)
        }
    }

    fn image(&self, format: vk::Format, w: u32) -> (vk::Image, vk::DeviceMemory) {
        // SAFETY: image creation on a live device with valid create infos.
        unsafe {
            let usage = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED;
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D { width: w, height: w, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(usage);
            let img = self.dev.create_image(&info, None).expect("image");
            let req = self.dev.get_image_memory_requirements(img);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_type(&self.inst, self.pd, req.memory_type_bits, vk::MemoryPropertyFlags::empty()));
            let mem = self.dev.allocate_memory(&info, None).expect("image memory");
            self.dev.bind_image_memory(img, mem, 0).expect("bind image");
            (img, mem)
        }
    }
}

fn srgb(l: f32) -> f32 {
    if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 }
}

fn half(f: f32) -> u16 {
    // Exact for the values used (multiples of 1/8 in [0, 1]).
    if f == 0.0 {
        return 0;
    }
    let b = f.to_bits();
    let e = ((b >> 23) & 0xff) as i32 - 127 + 15;
    ((e as u16) << 10) | ((b >> 13) & 0x3ff) as u16
}

/// Source channel value at (x, y, c) for the float sources, in [0, 1].
fn val(x: u32, y: u32, c: u32) -> f32 {
    match c {
        0 => x as f32 / 8.0,
        1 => y as f32 / 8.0,
        2 => ((x + y) % 8) as f32 / 8.0,
        _ => 1.0,
    }
}

fn f16(h: u16) -> f32 {
    let e = (h >> 10) & 0x1f;
    let m = f32::from(h & 0x3ff);
    match e {
        0 => m / 1024.0 / 16384.0,
        _ => (1.0 + m / 1024.0) * 2f32.powi(i32::from(e) - 15),
    }
}

struct Case {
    name: &'static str,
    src: vk::Format,
    sbytes: usize,
    dst: vk::Format,
    dbytes: usize,
    sw: u32,
    dw: u32,
    filter: vk::Filter,
    put: fn(u32, u32, &mut [u8]),
    want: fn(u32, u32, u32) -> f32,
    read: fn(&[u8], u32) -> f32,
    tol: f32,
}

/// Wall time of one 1920x1080 RGBA32F -> RGBA8 sRGB blit (nearest, 1:1),
/// submit to idle, after one untimed warm-up; three timed runs.
fn time_full_screen(ctx: &Ctx) {
    let (w, h) = (1920u32, 1080u32);
    let mk = |format| {
        // SAFETY: image creation on a live device with valid create infos.
        unsafe {
            let usage = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(usage);
            let img = ctx.dev.create_image(&info, None).expect("image");
            let req = ctx.dev.get_image_memory_requirements(img);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_type(&ctx.inst, ctx.pd, req.memory_type_bits, vk::MemoryPropertyFlags::empty()));
            let mem = ctx.dev.allocate_memory(&info, None).expect("image memory");
            ctx.dev.bind_image_memory(img, mem, 0).expect("bind image");
            (img, mem)
        }
    };
    let (si, sm) = mk(vk::Format::R32G32B32A32_SFLOAT);
    let (di, dm) = mk(vk::Format::R8G8B8A8_SRGB);
    // SAFETY: command buffers recorded and submitted on a live device, each waited on.
    unsafe {
        let dev = &ctx.dev;
        let cp = dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(ctx.qf), None).expect("pool");
        let range = vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let run = |first: bool| {
            let cb = dev
                .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cp).command_buffer_count(1))
                .expect("cb")[0];
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            if first {
                let clear = vk::ClearColorValue { float32: [0.25, 0.5, 0.75, 1.0] };
                let b = |img, to| {
                    [vk::ImageMemoryBarrier::default()
                        .image(img)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(to)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .subresource_range(range)]
                };
                let st = vk::PipelineStageFlags::TRANSFER;
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TOP_OF_PIPE, st, vk::DependencyFlags::empty(), &[], &[], &b(si, vk::ImageLayout::TRANSFER_DST_OPTIMAL));
                dev.cmd_clear_color_image(cb, si, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &clear, &[range]);
                let mut t = b(si, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
                t[0] = t[0].old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL).src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ);
                dev.cmd_pipeline_barrier(cb, st, st, vk::DependencyFlags::empty(), &[], &[], &t);
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TOP_OF_PIPE, st, vk::DependencyFlags::empty(), &[], &[], &b(di, vk::ImageLayout::TRANSFER_DST_OPTIMAL));
            }
            let blit = vk::ImageBlit {
                src_subresource: layers,
                src_offsets: [vk::Offset3D::default(), vk::Offset3D { x: w as i32, y: h as i32, z: 1 }],
                dst_subresource: layers,
                dst_offsets: [vk::Offset3D::default(), vk::Offset3D { x: w as i32, y: h as i32, z: 1 }],
            };
            dev.cmd_blit_image(cb, si, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, di, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], vk::Filter::NEAREST);
            dev.end_command_buffer(cb).expect("end");
            let cbs = [cb];
            let t0 = std::time::Instant::now();
            dev.queue_submit(ctx.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null()).expect("submit");
            dev.queue_wait_idle(ctx.queue).expect("wait idle");
            let us = t0.elapsed().as_micros();
            dev.free_command_buffers(cp, &cbs);
            us
        };
        let warm = run(true);
        let t: Vec<u128> = (0..3).map(|_| run(false)).collect();
        println!("TIME 1920x1080 RGBA32F -> RGBA8 sRGB blit (nearest): warm-up {warm} us (with clear), runs {t:?} us");
        dev.destroy_command_pool(cp, None);
        for (i, m) in [(si, sm), (di, dm)] {
            dev.destroy_image(i, None);
            dev.free_memory(m, None);
        }
    }
}

fn main() -> std::process::ExitCode {
    let entry = unsafe { ash::Entry::load() }.expect("libvulkan");
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let inst = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }.expect("instance");
    let pd = unsafe { inst.enumerate_physical_devices() }.expect("devices")[0];
    let qf = unsafe { inst.get_physical_device_queue_family_properties(pd) }
        .iter()
        .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
        .expect("graphics queue") as u32;
    let prio = [1.0f32];
    let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
    let dev = unsafe { inst.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qci), None) }.expect("device");
    let queue = unsafe { dev.get_device_queue(qf, 0) };
    let ctx = Ctx { inst, pd, dev, queue, qf };

    let cases = [
        Case {
            name: "RGBA32F -> RGBA8 sRGB, nearest 1:1",
            src: vk::Format::R32G32B32A32_SFLOAT,
            sbytes: 16,
            dst: vk::Format::R8G8B8A8_SRGB,
            dbytes: 4,
            sw: 8,
            dw: 8,
            filter: vk::Filter::NEAREST,
            put: |x, y, t| (0..4).for_each(|c| t[c * 4..c * 4 + 4].copy_from_slice(&val(x, y, c as u32).to_le_bytes())),
            want: |x, y, c| if c == 3 { 1.0 } else { srgb(val(x, y, c)) },
            read: |b, c| f32::from(b[c as usize]) / 255.0,
            tol: 1.01 / 255.0,
        },
        Case {
            name: "RGBA32F -> RGBA8 sRGB, linear 2:1",
            src: vk::Format::R32G32B32A32_SFLOAT,
            sbytes: 16,
            dst: vk::Format::R8G8B8A8_SRGB,
            dbytes: 4,
            sw: 8,
            dw: 4,
            filter: vk::Filter::LINEAR,
            put: |x, y, t| (0..4).for_each(|c| t[c * 4..c * 4 + 4].copy_from_slice(&val(x, y, c as u32).to_le_bytes())),
            want: |x, y, c| {
                let avg = (0..4).map(|k| val(2 * x + k % 2, 2 * y + k / 2, c)).sum::<f32>() / 4.0;
                if c == 3 { 1.0 } else { srgb(avg) }
            },
            read: |b, c| f32::from(b[c as usize]) / 255.0,
            tol: 1.01 / 255.0,
        },
        Case {
            name: "RGBA16F -> RGBA8 UNORM, nearest 1:2",
            src: vk::Format::R16G16B16A16_SFLOAT,
            sbytes: 8,
            dst: vk::Format::R8G8B8A8_UNORM,
            dbytes: 4,
            sw: 8,
            dw: 16,
            filter: vk::Filter::NEAREST,
            put: |x, y, t| (0..4).for_each(|c| t[c * 2..c * 2 + 2].copy_from_slice(&half(val(x, y, c as u32)).to_le_bytes())),
            want: |x, y, c| val(x / 2, y / 2, c),
            read: |b, c| f32::from(b[c as usize]) / 255.0,
            tol: 0.51 / 255.0,
        },
        Case {
            name: "RGBA8 UINT -> RGBA16 UINT, nearest 1:1",
            src: vk::Format::R8G8B8A8_UINT,
            sbytes: 4,
            dst: vk::Format::R16G16B16A16_UINT,
            dbytes: 8,
            sw: 8,
            dw: 8,
            filter: vk::Filter::NEAREST,
            put: |x, y, t| t.copy_from_slice(&[x as u8 * 31, y as u8 * 29, 200 + x as u8, 255]),
            want: |x, y, c| [x * 31, y * 29, 200 + x, 255][c as usize] as f32,
            read: |b, c| f32::from(u16::from_le_bytes([b[2 * c as usize], b[2 * c as usize + 1]])),
            tol: 0.0,
        },
        Case {
            name: "RGBA8 UNORM -> RGBA32F, nearest 1:1",
            src: vk::Format::R8G8B8A8_UNORM,
            sbytes: 4,
            dst: vk::Format::R32G32B32A32_SFLOAT,
            dbytes: 16,
            sw: 8,
            dw: 8,
            filter: vk::Filter::NEAREST,
            put: |x, y, t| t.copy_from_slice(&[x as u8 * 32, y as u8 * 32, 255, 0]),
            want: |x, y, c| [x * 32, y * 32, 255, 0][c as usize] as f32 / 255.0,
            read: |b, c| f32::from_le_bytes(b[4 * c as usize..4 * c as usize + 4].try_into().unwrap()),
            tol: 1e-6,
        },
        Case {
            name: "RGBA8 UNORM 200x200 -> RGBA16F 100x100, linear 2:1 (both tiled on gfx1036)",
            src: vk::Format::R8G8B8A8_UNORM,
            sbytes: 4,
            dst: vk::Format::R16G16B16A16_SFLOAT,
            dbytes: 8,
            sw: 200,
            dw: 100,
            filter: vk::Filter::LINEAR,
            put: |x, y, t| t.copy_from_slice(&[(x % 251) as u8, (y % 241) as u8, ((x * 7 + y * 3) % 256) as u8, 255]),
            want: |x, y, c| {
                let p = |x: u32, y: u32| [(x % 251) as f32, (y % 241) as f32, ((x * 7 + y * 3) % 256) as f32, 255.0];
                (0..4).map(|k| p(2 * x + k % 2, 2 * y + k / 2)[c as usize]).sum::<f32>() / 4.0 / 255.0
            },
            read: |b, c| f16(u16::from_le_bytes([b[2 * c as usize], b[2 * c as usize + 1]])),
            tol: 1.0 / 512.0,
        },
    ];

    let mut bad_cases = 0;
    for case in &cases {
        let props = unsafe { ctx.inst.get_physical_device_format_properties(ctx.pd, case.src) };
        let dprops = unsafe { ctx.inst.get_physical_device_format_properties(ctx.pd, case.dst) };
        let blit_ok = props.optimal_tiling_features.contains(vk::FormatFeatureFlags::BLIT_SRC)
            && dprops.optimal_tiling_features.contains(vk::FormatFeatureFlags::BLIT_DST)
            && (case.filter == vk::Filter::NEAREST
                || props.optimal_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR));
        if !blit_ok {
            println!("{}: not advertised, skipped", case.name);
            continue;
        }
        let (si, sm) = ctx.image(case.src, case.sw);
        let (di, dm) = ctx.image(case.dst, case.dw);
        let sbytes = (case.sw * case.sw) as usize * case.sbytes;
        let dbytes = (case.dw * case.dw) as usize * case.dbytes;
        let (ub, um, umap) = ctx.buf(sbytes as u64);
        let (rb, rm, rmap) = ctx.buf(dbytes as u64);
        // SAFETY: the upload mapping is `sbytes` long, not yet given to the GPU.
        let up = unsafe { std::slice::from_raw_parts_mut(umap, sbytes) };
        for y in 0..case.sw {
            for x in 0..case.sw {
                let o = ((y * case.sw + x) as usize) * case.sbytes;
                (case.put)(x, y, &mut up[o..o + case.sbytes]);
            }
        }
        // SAFETY: one command buffer recorded and submitted on a live device,
        // waited on before the mappings are read.
        unsafe {
            let dev = &ctx.dev;
            let cp = dev
                .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(ctx.qf), None)
                .expect("pool");
            let cb = dev
                .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cp).command_buffer_count(1))
                .expect("cb")[0];
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            type L = vk::ImageLayout;
            type A = vk::AccessFlags;
            type S = vk::PipelineStageFlags;
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let barrier = |img, from, to, sa, da| {
                let b = [vk::ImageMemoryBarrier::default()
                    .image(img)
                    .old_layout(from)
                    .new_layout(to)
                    .src_access_mask(sa)
                    .dst_access_mask(da)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(range)];
                dev.cmd_pipeline_barrier(cb, S::TOP_OF_PIPE | S::TRANSFER, S::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &b);
            };
            let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
            let region = |w| {
                [vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: layers,
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D { width: w, height: w, depth: 1 },
                }]
            };
            barrier(si, L::UNDEFINED, L::TRANSFER_DST_OPTIMAL, A::empty(), A::TRANSFER_WRITE);
            barrier(di, L::UNDEFINED, L::TRANSFER_DST_OPTIMAL, A::empty(), A::TRANSFER_WRITE);
            dev.cmd_copy_buffer_to_image(cb, ub, si, L::TRANSFER_DST_OPTIMAL, &region(case.sw));
            barrier(si, L::TRANSFER_DST_OPTIMAL, L::TRANSFER_SRC_OPTIMAL, A::TRANSFER_WRITE, A::TRANSFER_READ);
            let blit = vk::ImageBlit {
                src_subresource: layers,
                src_offsets: [vk::Offset3D::default(), vk::Offset3D { x: case.sw as i32, y: case.sw as i32, z: 1 }],
                dst_subresource: layers,
                dst_offsets: [vk::Offset3D::default(), vk::Offset3D { x: case.dw as i32, y: case.dw as i32, z: 1 }],
            };
            dev.cmd_blit_image(cb, si, L::TRANSFER_SRC_OPTIMAL, di, L::TRANSFER_DST_OPTIMAL, &[blit], case.filter);
            barrier(di, L::TRANSFER_DST_OPTIMAL, L::TRANSFER_SRC_OPTIMAL, A::TRANSFER_WRITE, A::TRANSFER_READ);
            dev.cmd_copy_image_to_buffer(cb, di, L::TRANSFER_SRC_OPTIMAL, rb, &region(case.dw));
            let host = [vk::MemoryBarrier::default().src_access_mask(A::TRANSFER_WRITE).dst_access_mask(A::HOST_READ)];
            dev.cmd_pipeline_barrier(cb, S::TRANSFER, S::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
            dev.end_command_buffer(cb).expect("end");
            let cbs = [cb];
            dev.queue_submit(ctx.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null()).expect("submit");
            dev.queue_wait_idle(ctx.queue).expect("wait idle (a lost device here is the bug)");
            dev.destroy_command_pool(cp, None);
        }
        // SAFETY: the queue is idle, so the GPU no longer writes the mapping.
        let got = unsafe { std::slice::from_raw_parts(rmap, dbytes) };
        let mut bad = 0;
        for y in 0..case.dw {
            for x in 0..case.dw {
                let o = ((y * case.dw + x) as usize) * case.dbytes;
                for c in 0..4 {
                    let g = (case.read)(&got[o..o + case.dbytes], c);
                    let w = (case.want)(x, y, c);
                    if (g - w).abs() > case.tol {
                        if bad < 4 {
                            eprintln!("{}: ({x}, {y}) comp {c} = {g} (want {w})", case.name);
                        }
                        bad += 1;
                    }
                }
            }
        }
        // FNV-1a of the bytes read back: equal between runs that must
        // give the same pixels (the GPU and CPU blit paths).
        let hash = got.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
        println!("{}: {} (bytes {hash:016x})", case.name, if bad == 0 { "every value right".to_string() } else { format!("{bad} values WRONG") });
        bad_cases += usize::from(bad != 0);
        unsafe {
            for (b, m) in [(ub, um), (rb, rm)] {
                ctx.dev.unmap_memory(m);
                ctx.dev.destroy_buffer(b, None);
                ctx.dev.free_memory(m, None);
            }
            for (i, m) in [(si, sm), (di, dm)] {
                ctx.dev.destroy_image(i, None);
                ctx.dev.free_memory(m, None);
            }
        }
    }
    if std::env::var_os("BLIT_TIME").is_some() {
        time_full_screen(&ctx);
    }
    unsafe {
        ctx.dev.destroy_device(None);
        ctx.inst.destroy_instance(None);
    }
    if bad_cases == 0 {
        println!("PASS: blits between 16, 8 and 4 byte pixels, nearest and linear, scaled up and down, convert as Vulkan says");
        0.into()
    } else {
        eprintln!("FAIL: {bad_cases} of {} blit cases wrong", cases.len());
        1.into()
    }
}
