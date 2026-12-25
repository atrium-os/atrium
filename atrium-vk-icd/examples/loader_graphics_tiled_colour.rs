//! `examples/loader_graphics_tiled_colour`: colour images keep a distinct
//! value in every texel through uploads, render-target writes, image copies,
//! blits, clears, shader reads and copies back, at every element size and at
//! sizes that end mid-block.
//!
//! Formats R8_UINT, R16_UINT, R32_UINT, R32G32_UINT and R32G32B32A32_UINT
//! (1, 2, 4, 8 and 16 bytes a texel; gfx1036 tiles the 4 and 8 byte ones
//! above 64x64, `SW_64KB_R_X`, the rest stay linear) at 300x200 (several
//! 64 KiB blocks), 65x65 and 513x65 (one texel into the next block), 65x33
//! and 513x7 (linear by size). For each:
//!
//! 1. Upload: `vkCmdCopyBufferToImage` writes `up(x, y)` into image U; a
//!    compute shader `texelFetch`es every texel into a buffer and
//!    `vkCmdCopyImageToBuffer` reads U back.
//! 2. Render: a full-screen triangle writes `rt(x, y)` (from `gl_FragCoord`)
//!    into colour attachment R; read back by `texelFetch` and by copy.
//! 3. `vkCmdCopyImage` U -> C and `vkCmdBlitImage` (nearest, 1:1) U -> B,
//!    each read back by copy; then `vkCmdClearColorImage` of C, read back.
//!
//! Every value of every readback is compared exactly (values are masked to
//! the channel width); on a mismatch the first few are printed with the
//! place their value belongs, which names a swizzle error.

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, MemoryModel, StorageClass,
};

fn up(x: u32, y: u32, c: u32) -> u32 {
    (x | y << 12 | c << 24) ^ 0x1357_0000 ^ (y.wrapping_mul(7) & 0xff)
}

fn rt(w: u32, x: u32, y: u32, c: u32) -> u32 {
    (x + y * w) * 3 + 11 + c * 0x0100_0000
}

const CLEAR: [u32; 4] = [0x1234_5678, 0x0bad_f00d, 0x7e57_ab1e, 0x0c0f_fee0];

/// Compute: texelFetch(usampler2D/utexture2D binding 0) -> buffer binding 1,
/// `comps` u32s per texel.
fn fetch_cs(comps: u32, w: u32) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_ty = b.type_function(void, vec![]);
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let v2i = b.type_vector(i32_ty, 2);
    let v3u = b.type_vector(u32_ty, 3);
    let v4u = b.type_vector(u32_ty, 4);
    let tex = b.type_image(u32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let p_tex = b.type_pointer(None, StorageClass::UniformConstant, tex);
    let rta = b.type_runtime_array(u32_ty);
    b.decorate(rta, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let st = b.type_struct(vec![rta]);
    b.decorate(st, Decoration::Block, vec![]);
    b.member_decorate(st, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let p_in = b.type_pointer(None, StorageClass::Input, v3u);
    let t = b.variable(p_tex, None, StorageClass::UniformConstant, None);
    let out = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    for (v, binding) in [(t, 0u32), (out, 1)] {
        b.decorate(v, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(v, Decoration::Binding, vec![Operand::LiteralBit32(binding)]);
    }
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let c0i = b.constant_bit32(i32_ty, 0);
    let cw = b.constant_bit32(u32_ty, w * comps);
    let ccomps = b.constant_bit32(u32_ty, comps);
    let c1u = b.constant_bit32(u32_ty, 1);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_ty).unwrap();
    b.begin_block(None).unwrap();
    let g = b.load(v3u, None, gid, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, g, vec![0]).unwrap();
    let gy = b.composite_extract(u32_ty, None, g, vec![1]).unwrap();
    let xi = b.bitcast(i32_ty, None, gx).unwrap();
    let yi = b.bitcast(i32_ty, None, gy).unwrap();
    let p = b.composite_construct(v2i, None, vec![xi, yi]).unwrap();
    let img = b.load(tex, None, t, None, vec![]).unwrap();
    let texel = b
        .image_fetch(v4u, None, img, p, Some(rspirv::spirv::ImageOperands::LOD), vec![Operand::IdRef(c0i)])
        .unwrap();
    let row = b.i_mul(u32_ty, None, gy, cw).unwrap();
    let col = b.i_mul(u32_ty, None, gx, ccomps).unwrap();
    let idx = b.i_add(u32_ty, None, row, col).unwrap();
    for c in 0..comps {
        let v = b.composite_extract(u32_ty, None, texel, vec![c]).unwrap();
        let i = if c == 0 {
            idx
        } else {
            let cc = b.constant_bit32(u32_ty, c);
            b.i_add(u32_ty, None, idx, cc).unwrap()
        };
        let dst = b.access_chain(p_u, None, out, vec![c0i, i]).unwrap();
        b.store(dst, v, None, vec![]).unwrap();
    }
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1, 1, 1]);
    b.module().assemble()
}

/// VS: a full-screen triangle from gl_VertexIndex.
fn fullscreen_vs() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_ty = b.type_function(void, vec![]);
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let v4f = b.type_vector(f32_ty, 4);
    let pv = b.type_struct(vec![v4f]);
    b.member_decorate(pv, 0, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(pv, Decoration::Block, vec![]);
    let p_pv = b.type_pointer(None, StorageClass::Output, pv);
    let p_out = b.type_pointer(None, StorageClass::Output, v4f);
    let p_vi = b.type_pointer(None, StorageClass::Input, i32_ty);
    let pv_var = b.variable(p_pv, None, StorageClass::Output, None);
    let vi = b.variable(p_vi, None, StorageClass::Input, None);
    b.decorate(vi, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let c0 = b.constant_bit32(i32_ty, 0);
    let c1 = b.constant_bit32(i32_ty, 1);
    let c2 = b.constant_bit32(i32_ty, 2);
    let c4f = b.constant_bit32(f32_ty, 4.0f32.to_bits());
    let c1f = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let c0f = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_ty).unwrap();
    b.begin_block(None).unwrap();
    // x = (vi & 1) * 4 - 1, y = (vi >> 1) * 4 - 1: (-1,-1), (3,-1), (-1,3).
    let v = b.load(i32_ty, None, vi, None, vec![]).unwrap();
    let xb = b.bitwise_and(i32_ty, None, v, c1).unwrap();
    let yb = b.shift_right_arithmetic(i32_ty, None, v, c1).unwrap();
    let yb = b.bitwise_and(i32_ty, None, yb, c1).unwrap();
    let _ = c2;
    let xf = b.convert_s_to_f(f32_ty, None, xb).unwrap();
    let yf = b.convert_s_to_f(f32_ty, None, yb).unwrap();
    let xf = b.f_mul(f32_ty, None, xf, c4f).unwrap();
    let yf = b.f_mul(f32_ty, None, yf, c4f).unwrap();
    let xf = b.f_sub(f32_ty, None, xf, c1f).unwrap();
    let yf = b.f_sub(f32_ty, None, yf, c1f).unwrap();
    let pos = b.composite_construct(v4f, None, vec![xf, yf, c0f, c1f]).unwrap();
    let dst = b.access_chain(p_out, None, pv_var, vec![c0]).unwrap();
    b.store(dst, pos, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![vi, pv_var]);
    b.module().assemble()
}

/// FS: out uvec4(rt(x, y, 0..4)) & mask from gl_FragCoord. The mask keeps
/// each value inside the channel: an integer output the format cannot hold is
/// undefined in Vulkan (the RB clamps it).
fn rt_fs(w: u32, mask: u32) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_ty = b.type_function(void, vec![]);
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let v4f = b.type_vector(f32_ty, 4);
    let v4u = b.type_vector(u32_ty, 4);
    let p_fc = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out = b.type_pointer(None, StorageClass::Output, v4u);
    let fc = b.variable(p_fc, None, StorageClass::Input, None);
    b.decorate(fc, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let cw = b.constant_bit32(u32_ty, w);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c11 = b.constant_bit32(u32_ty, 11);
    let c1m = b.constant_bit32(u32_ty, 0x0100_0000);
    let c0u = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_ty).unwrap();
    b.begin_block(None).unwrap();
    let f = b.load(v4f, None, fc, None, vec![]).unwrap();
    let fx = b.composite_extract(f32_ty, None, f, vec![0]).unwrap();
    let fy = b.composite_extract(f32_ty, None, f, vec![1]).unwrap();
    // gl_FragCoord is the pixel centre (x + 0.5); truncation gives x.
    let x = b.convert_f_to_u(u32_ty, None, fx).unwrap();
    let y = b.convert_f_to_u(u32_ty, None, fy).unwrap();
    let yw = b.i_mul(u32_ty, None, y, cw).unwrap();
    let i = b.i_add(u32_ty, None, x, yw).unwrap();
    let i3 = b.i_mul(u32_ty, None, i, c3).unwrap();
    let r = b.i_add(u32_ty, None, i3, c11).unwrap();
    let g = b.i_add(u32_ty, None, r, c1m).unwrap();
    let c2m = b.constant_bit32(u32_ty, 0x0200_0000);
    let c3m = b.constant_bit32(u32_ty, 0x0300_0000);
    let bl = b.i_add(u32_ty, None, r, c2m).unwrap();
    let al = b.i_add(u32_ty, None, r, c3m).unwrap();
    let _ = c0u;
    let cm = b.constant_bit32(u32_ty, mask);
    let [r, g, bl, al] = [r, g, bl, al].map(|v| b.bitwise_and(u32_ty, None, v, cm).unwrap());
    let v = b.composite_construct(v4u, None, vec![r, g, bl, al]).unwrap();
    b.store(out, v, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![fc, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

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

struct HostBuf {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    map: *mut u32,
}

impl Ctx {
    fn host_buf(&self, bytes: u64, usage: vk::BufferUsageFlags) -> HostBuf {
        // SAFETY: plain buffer creation on a live device; the mapping covers `bytes`.
        unsafe {
            let buf = self.dev.create_buffer(&vk::BufferCreateInfo::default().size(bytes).usage(usage), None).expect("buffer");
            let req = self.dev.get_buffer_memory_requirements(buf);
            let mem = self
                .dev
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mem_type(
                        &self.inst,
                        self.pd,
                        req.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )),
                    None,
                )
                .expect("buffer memory");
            self.dev.bind_buffer_memory(buf, mem, 0).expect("bind buffer");
            let map = self.dev.map_memory(mem, 0, bytes, vk::MemoryMapFlags::empty()).expect("map") as *mut u32;
            std::ptr::write_bytes(map as *mut u8, 0xEE, bytes as usize);
            HostBuf { buf, mem, map }
        }
    }

    fn image(&self, format: vk::Format, usage: vk::ImageUsageFlags, (w, h): (u32, u32)) -> (vk::Image, vk::DeviceMemory, vk::ImageView) {
        // SAFETY: image creation on a live device with valid create infos.
        unsafe {
            let img = self
                .dev
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(format)
                        .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage),
                    None,
                )
                .expect("image");
            let req = self.dev.get_image_memory_requirements(img);
            let mem = self
                .dev
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mem_type(&self.inst, self.pd, req.memory_type_bits, vk::MemoryPropertyFlags::empty())),
                    None,
                )
                .expect("image memory");
            self.dev.bind_image_memory(img, mem, 0).expect("bind image");
            let view = self
                .dev
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(colour_range()),
                    None,
                )
                .expect("view");
            (img, mem, view)
        }
    }
}

fn colour_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

/// `got` holds `comps` channels a texel, each `cbytes` wide, packed.
fn check(name: &str, got: &[u8], (w, h): (u32, u32), comps: u32, cbytes: u32, want: impl Fn(u32, u32, u32) -> u32) -> usize {
    let mut bad = 0;
    let n = (w * h) as usize;
    let at = |i: usize| (i as u32 % w, i as u32 / w);
    let mask = if cbytes == 4 { u32::MAX } else { (1u32 << (8 * cbytes)) - 1 };
    let want = |x, y, c| want(x, y, c) & mask;
    let read = |i: usize, c: u32| {
        let o = (i * comps as usize + c as usize) * cbytes as usize;
        let mut v = [0u8; 4];
        v[..cbytes as usize].copy_from_slice(&got[o..o + cbytes as usize]);
        u32::from_le_bytes(v)
    };
    for i in 0..n {
        for c in 0..comps {
            let g = read(i, c);
            let (x, y) = at(i);
            if g != want(x, y, c) {
                if bad < 4 {
                    let found = (0..n).find(|&j| {
                        let (jx, jy) = at(j);
                        (0..comps).any(|k| want(jx, jy, k) == g)
                    });
                    eprintln!(
                        "{name}: texel ({x}, {y}) comp {c} = {g:#x} (want {:#x}); that value belongs at {:?}",
                        want(x, y, c),
                        found.map(at)
                    );
                }
                bad += 1;
            }
        }
    }
    if bad != 0 {
        println!("{name}: {} of {} values exact", n * comps as usize - bad, n * comps as usize);
    }
    bad
}

/// One format and size: upload, render, copy, blit and clear, each read back.
fn run(ctx: &Ctx, format: vk::Format, comps: u32, cbytes: u32, (w, h): (u32, u32)) -> usize {
    let dev = &ctx.dev;
    let n = (w * h) as usize;
    let texel = (comps * cbytes) as usize;
    let bytes = (n * texel) as u64;
    // The fetch shader writes 4 bytes a channel.
    let fetch_bytes = (n * comps as usize * 4) as u64;
    let tex_usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC;
    let xfer = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
    let u_img = ctx.image(format, tex_usage | vk::ImageUsageFlags::TRANSFER_DST, (w, h));
    let r_img = ctx.image(format, tex_usage | vk::ImageUsageFlags::COLOR_ATTACHMENT, (w, h));
    let c_img = ctx.image(format, xfer | vk::ImageUsageFlags::SAMPLED, (w, h));
    let b_img = ctx.image(format, xfer | vk::ImageUsageFlags::SAMPLED, (w, h));
    let upb = ctx.host_buf(bytes, vk::BufferUsageFlags::TRANSFER_SRC);
    // 0: fetch U, 1: copy U, 2: fetch R, 3: copy R, 4: copy C, 5: copy B, 6: copy C after clear.
    let outs: Vec<HostBuf> = (0..7)
        .map(|i| {
            if i == 0 || i == 2 {
                ctx.host_buf(fetch_bytes, vk::BufferUsageFlags::STORAGE_BUFFER)
            } else {
                ctx.host_buf(bytes, vk::BufferUsageFlags::TRANSFER_DST)
            }
        })
        .collect();
    // SAFETY: the upload mapping is `bytes` long, not yet given to the GPU.
    unsafe {
        let u = std::slice::from_raw_parts_mut(upb.map.cast::<u8>(), bytes as usize);
        for i in 0..n {
            for c in 0..comps {
                let v = up(i as u32 % w, i as u32 / w, c).to_le_bytes();
                let o = i * texel + (c * cbytes) as usize;
                u[o..o + cbytes as usize].copy_from_slice(&v[..cbytes as usize]);
            }
        }
    }

    // Compute fetch pipeline.
    let cs = fetch_cs(comps, w);
    let cs_mod = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&cs), None) }.expect("cs");
    let binds = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
    let dsl = unsafe { dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binds), None) }
        .expect("dsl");
    let dsls = [dsl, dsl];
    let cpl = unsafe { dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls[..1]), None) }
        .expect("cpl");
    let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(cs_mod).name(c"main");
    let cpipe = unsafe {
        dev.create_compute_pipelines(vk::PipelineCache::null(), &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(cpl)], None)
    }
    .map_err(|(_, e)| e)
    .expect("compute pipeline")[0];
    let sizes = [
        vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 2 },
        vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 2 },
    ];
    let pool = unsafe { dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(2).pool_sizes(&sizes), None) }
        .expect("pool");
    let sets = unsafe { dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&dsls)) }
        .expect("sets");
    for (set, view, out) in [(sets[0], u_img.2, &outs[0]), (sets[1], r_img.2, &outs[2])] {
        let ii = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: view, image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL }];
        let bi = [vk::DescriptorBufferInfo { buffer: out.buf, offset: 0, range: vk::WHOLE_SIZE }];
        let writes = [
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&ii),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&bi),
        ];
        unsafe { dev.update_descriptor_sets(&writes, &[]) };
    }

    // Graphics: render pass into R.
    let att = [vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::DONT_CARE)
        .store_op(vk::AttachmentStoreOp::STORE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let cref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
    let sub = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&cref)];
    let rp = unsafe { dev.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&sub), None) }
        .expect("render pass");
    let views = [r_img.2];
    let fb = unsafe {
        dev.create_framebuffer(
            &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&views).width(w).height(h).layers(1),
            None,
        )
    }
    .expect("framebuffer");
    let vs = fullscreen_vs();
    let fs = rt_fs(w, mask(cbytes));
    let vs_mod = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vs), None) }.expect("vs");
    let fs_mod = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&fs), None) }.expect("fs");
    let gpl = unsafe { dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None) }.expect("gpl");
    let stages = [
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs_mod).name(c"main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs_mod).name(c"main"),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default();
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp = [vk::Viewport { x: 0.0, y: 0.0, width: w as f32, height: h as f32, min_depth: 0.0, max_depth: 1.0 }];
    let sc = [vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: w, height: h } }];
    let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vp).scissors(&sc);
    let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
    let gp_ci = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vps)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .color_blend_state(&cbs)
        .layout(gpl)
        .render_pass(rp)
        .subpass(0);
    let gpipe = unsafe { dev.create_graphics_pipelines(vk::PipelineCache::null(), &[gp_ci], None) }
        .map_err(|(_, e)| e)
        .expect("graphics pipeline")[0];

    let cp = unsafe { dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(ctx.qf), None) }
        .expect("command pool");
    let cb = unsafe { dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cp).command_buffer_count(1)) }
        .expect("command buffer")[0];
    let layers = vk::ImageSubresourceLayers {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        base_array_layer: 0,
        layer_count: 1,
    };
    let region = [vk::BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        image_subresource: layers,
        image_offset: vk::Offset3D::default(),
        image_extent: vk::Extent3D { width: w, height: h, depth: 1 },
    }];
    let barrier = |img: vk::Image, from, to, sa, da, ss, ds| unsafe {
        let b = [vk::ImageMemoryBarrier::default()
            .old_layout(from)
            .new_layout(to)
            .src_access_mask(sa)
            .dst_access_mask(da)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(img)
            .subresource_range(colour_range())];
        dev.cmd_pipeline_barrier(cb, ss, ds, vk::DependencyFlags::empty(), &[], &[], &b);
    };
    use vk::{AccessFlags as A, ImageLayout as L, PipelineStageFlags as S};
    let (gx, gy) = (w, h);
    let clear = vk::ClearColorValue { uint32: CLEAR };
    unsafe {
        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
        // 1. Upload U, fetch it, copy it back.
        barrier(u_img.0, L::UNDEFINED, L::TRANSFER_DST_OPTIMAL, A::empty(), A::TRANSFER_WRITE, S::TOP_OF_PIPE, S::TRANSFER);
        dev.cmd_copy_buffer_to_image(cb, upb.buf, u_img.0, L::TRANSFER_DST_OPTIMAL, &region);
        barrier(u_img.0, L::TRANSFER_DST_OPTIMAL, L::SHADER_READ_ONLY_OPTIMAL, A::TRANSFER_WRITE, A::SHADER_READ, S::TRANSFER, S::COMPUTE_SHADER);
        dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
        dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, cpl, 0, &[sets[0]], &[]);
        dev.cmd_dispatch(cb, gx, gy, 1);
        barrier(u_img.0, L::SHADER_READ_ONLY_OPTIMAL, L::TRANSFER_SRC_OPTIMAL, A::SHADER_READ, A::TRANSFER_READ, S::COMPUTE_SHADER, S::TRANSFER);
        dev.cmd_copy_image_to_buffer(cb, u_img.0, L::TRANSFER_SRC_OPTIMAL, outs[1].buf, &region);
        // 2. Render R, fetch it, copy it back.
        dev.cmd_begin_render_pass(
            cb,
            &vk::RenderPassBeginInfo::default().render_pass(rp).framebuffer(fb).render_area(sc[0]),
            vk::SubpassContents::INLINE,
        );
        dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gpipe);
        dev.cmd_draw(cb, 3, 1, 0, 0);
        dev.cmd_end_render_pass(cb);
        barrier(
            r_img.0,
            L::SHADER_READ_ONLY_OPTIMAL,
            L::SHADER_READ_ONLY_OPTIMAL,
            A::COLOR_ATTACHMENT_WRITE,
            A::SHADER_READ,
            S::COLOR_ATTACHMENT_OUTPUT,
            S::COMPUTE_SHADER,
        );
        dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
        dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, cpl, 0, &[sets[1]], &[]);
        dev.cmd_dispatch(cb, gx, gy, 1);
        barrier(r_img.0, L::SHADER_READ_ONLY_OPTIMAL, L::TRANSFER_SRC_OPTIMAL, A::SHADER_READ, A::TRANSFER_READ, S::COMPUTE_SHADER, S::TRANSFER);
        dev.cmd_copy_image_to_buffer(cb, r_img.0, L::TRANSFER_SRC_OPTIMAL, outs[3].buf, &region);
        // 3. Copy U -> C, blit U -> B, read both back; clear C, read it back.
        for img in [c_img.0, b_img.0] {
            barrier(img, L::UNDEFINED, L::TRANSFER_DST_OPTIMAL, A::empty(), A::TRANSFER_WRITE, S::TOP_OF_PIPE, S::TRANSFER);
        }
        let ext = vk::Extent3D { width: w, height: h, depth: 1 };
        dev.cmd_copy_image(
            cb,
            u_img.0,
            L::TRANSFER_SRC_OPTIMAL,
            c_img.0,
            L::TRANSFER_DST_OPTIMAL,
            &[vk::ImageCopy { src_subresource: layers, src_offset: vk::Offset3D::default(), dst_subresource: layers, dst_offset: vk::Offset3D::default(), extent: ext }],
        );
        let corner = [vk::Offset3D::default(), vk::Offset3D { x: w as i32, y: h as i32, z: 1 }];
        dev.cmd_blit_image(
            cb,
            u_img.0,
            L::TRANSFER_SRC_OPTIMAL,
            b_img.0,
            L::TRANSFER_DST_OPTIMAL,
            &[vk::ImageBlit { src_subresource: layers, src_offsets: corner, dst_subresource: layers, dst_offsets: corner }],
            vk::Filter::NEAREST,
        );
        for img in [c_img.0, b_img.0] {
            barrier(img, L::TRANSFER_DST_OPTIMAL, L::TRANSFER_SRC_OPTIMAL, A::TRANSFER_WRITE, A::TRANSFER_READ, S::TRANSFER, S::TRANSFER);
        }
        dev.cmd_copy_image_to_buffer(cb, c_img.0, L::TRANSFER_SRC_OPTIMAL, outs[4].buf, &region);
        dev.cmd_copy_image_to_buffer(cb, b_img.0, L::TRANSFER_SRC_OPTIMAL, outs[5].buf, &region);
        barrier(c_img.0, L::TRANSFER_SRC_OPTIMAL, L::TRANSFER_DST_OPTIMAL, A::TRANSFER_READ, A::TRANSFER_WRITE, S::TRANSFER, S::TRANSFER);
        dev.cmd_clear_color_image(cb, c_img.0, L::TRANSFER_DST_OPTIMAL, &clear, &[colour_range()]);
        barrier(c_img.0, L::TRANSFER_DST_OPTIMAL, L::TRANSFER_SRC_OPTIMAL, A::TRANSFER_WRITE, A::TRANSFER_READ, S::TRANSFER, S::TRANSFER);
        dev.cmd_copy_image_to_buffer(cb, c_img.0, L::TRANSFER_SRC_OPTIMAL, outs[6].buf, &region);
        let host = [vk::MemoryBarrier::default().src_access_mask(A::TRANSFER_WRITE | A::SHADER_WRITE).dst_access_mask(A::HOST_READ)];
        dev.cmd_pipeline_barrier(cb, S::TRANSFER | S::COMPUTE_SHADER, S::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
        dev.end_command_buffer(cb).expect("end");
        let cbs = [cb];
        dev.queue_submit(ctx.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null()).expect("submit");
        dev.queue_wait_idle(ctx.queue).expect("wait idle");
    }
    // SAFETY: the queue is idle, so the GPU no longer writes the mappings.
    let got: Vec<&[u8]> = outs
        .iter()
        .enumerate()
        .map(|(i, o)| unsafe {
            std::slice::from_raw_parts(o.map.cast::<u8>(), if i == 0 || i == 2 { fetch_bytes } else { bytes } as usize)
        })
        .collect();
    let tag = format!("{format:?} {w}x{h}");
    let rt = |x, y, c| rt(w, x, y, c);
    let cleared = |_, _, c: u32| CLEAR[c as usize];
    let s = (w, h);
    let bad = check(&format!("{tag} upload, texelFetch"), got[0], s, comps, 4, |x, y, c| up(x, y, c) & mask(cbytes))
        + check(&format!("{tag} upload, copy"), got[1], s, comps, cbytes, up)
        + check(&format!("{tag} render, texelFetch"), got[2], s, comps, 4, |x, y, c| rt(x, y, c) & mask(cbytes))
        + check(&format!("{tag} render, copy"), got[3], s, comps, cbytes, rt)
        + check(&format!("{tag} copy image, copy"), got[4], s, comps, cbytes, up)
        + check(&format!("{tag} blit, copy"), got[5], s, comps, cbytes, up)
        + check(&format!("{tag} clear, copy"), got[6], s, comps, cbytes, cleared);
    println!("{tag}: {}", if bad == 0 { "every value exact in all 7 readbacks" } else { "WRONG" });

    unsafe {
        dev.destroy_command_pool(cp, None);
        dev.destroy_pipeline(gpipe, None);
        dev.destroy_pipeline(cpipe, None);
        dev.destroy_pipeline_layout(gpl, None);
        dev.destroy_pipeline_layout(cpl, None);
        dev.destroy_shader_module(vs_mod, None);
        dev.destroy_shader_module(fs_mod, None);
        dev.destroy_shader_module(cs_mod, None);
        dev.destroy_framebuffer(fb, None);
        dev.destroy_render_pass(rp, None);
        dev.destroy_descriptor_pool(pool, None);
        dev.destroy_descriptor_set_layout(dsl, None);
        for (img, mem, view) in [u_img, r_img, c_img, b_img] {
            dev.destroy_image_view(view, None);
            dev.destroy_image(img, None);
            dev.free_memory(mem, None);
        }
        for b in outs.iter().chain([&upb]) {
            dev.unmap_memory(b.mem);
            dev.destroy_buffer(b.buf, None);
            dev.free_memory(b.mem, None);
        }
    }
    bad
}

fn mask(cbytes: u32) -> u32 {
    if cbytes == 4 { u32::MAX } else { (1u32 << (8 * cbytes)) - 1 }
}

fn main() -> std::process::ExitCode {
    let entry = unsafe { ash::Entry::load() }.expect("libvulkan");
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let inst = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .expect("instance");
    let pd = unsafe { inst.enumerate_physical_devices() }.expect("devices")[0];
    let qf = unsafe { inst.get_physical_device_queue_family_properties(pd) }
        .iter()
        .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE))
        .expect("graphics queue") as u32;
    let prio = [1.0f32];
    let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
    let dev = unsafe { inst.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qci), None) }
        .expect("device");
    let queue = unsafe { dev.get_device_queue(qf, 0) };
    let ctx = Ctx { inst, pd, dev, queue, qf };
    let formats = [
        (vk::Format::R8_UINT, 1, 1),
        (vk::Format::R16_UINT, 1, 2),
        (vk::Format::R32_UINT, 1, 4),
        (vk::Format::R32G32_UINT, 2, 4),
        (vk::Format::R32G32B32A32_UINT, 4, 4),
    ];
    let sizes = [(300, 200), (65, 65), (513, 65), (65, 33), (513, 7)];
    let mut bad = 0;
    for (format, comps, cbytes) in formats {
        for size in sizes {
            bad += run(&ctx, format, comps, cbytes, size);
        }
    }
    unsafe {
        ctx.dev.destroy_device(None);
        ctx.inst.destroy_instance(None);
    }
    if bad == 0 {
        println!("PASS: 1, 2, 4, 8 and 16 bpp colour images at 5 sizes keep every value through upload, render, copy, blit, clear, texelFetch and copy back");
        0.into()
    } else {
        eprintln!("FAIL: {bad} values wrong");
        1.into()
    }
}
