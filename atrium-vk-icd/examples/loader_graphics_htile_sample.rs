//! `examples/loader_graphics_htile_sample`: a depth image that is drawn and
//! then sampled, as a shadow map is, must read back exactly the depth the CPU
//! expects at every pixel: through a fast clear, a clear to another value
//! and an in-pass `vkCmdClearAttachments`.
//!
//! Each case clears a D32 image (usage depth attachment and sampled only, so
//! on gfx1036 it may get a TC-compatible HTILE with `ATRIUM_RDNA2_HTILE=1`),
//! draws `QUADS` overlapping rectangles at distinct depths with writes on, then
//! samples it with a nearest sampler at every pixel centre into an R32_UINT
//! target as the depth's bits. A tile the DB left compressed or cleared that
//! the texture unit reads wrong shows as a pixel whose bits differ.
//!
//! Cases: `clear 1.0, LESS` and `clear 0.0, GREATER` (HTILE fast clears),
//! `clear 0.5, GREATER` (texels written, HTILE expanded), and `clear 1.0,
//! then vkCmdClearAttachments to 0.0, GREATER`; and two whose clears end
//! inside tiles: a `vkCmdClearAttachments` rect after half the rectangles,
//! and a second pass whose render area is part of the image. Each runs `RUNS` times and
//! prints an FNV-1a hash of the read-back bits, which must not change with
//! `ATRIUM_RDNA2_HTILE`. `HTILE_SAMPLE_SIZE=WxH` (default 1000x600, not a
//! multiple of the 512x256 HTILE metablock), `HTILE_SAMPLE_RUNS` (default 3),
//! `HTILE_SAMPLE_QUADS` (default 200).

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel, FunctionControl,
    ImageFormat, ImageOperands, MemoryModel, StorageClass,
};

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n.max(1)
    }
}

fn env_or(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn fnv(words: &[u32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for w in words {
        for b in w.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// `in vec3 pos (0)`: `gl_Position = vec4(pos, 1)`.
fn vertex_shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec3 = b.type_vector(f32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![vec4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec3 = b.type_pointer(None, StorageClass::Input, vec3);
    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let pv = b.variable(ptr_pv, None, StorageClass::Output, None);
    let zero = b.constant_bit32(i32_ty, 0);
    let one = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let pos = b.load(vec3, None, in_pos, None, vec![]).expect("load");
    let x = b.composite_extract(f32_ty, None, pos, vec![0]).expect("x");
    let y = b.composite_extract(f32_ty, None, pos, vec![1]).expect("y");
    let z = b.composite_extract(f32_ty, None, pos, vec![2]).expect("z");
    let pos4 = b.composite_construct(vec4, None, vec![x, y, z, one]).expect("vec4");
    let dst = b.access_chain(ptr_out_vec4, None, pv, vec![zero]).expect("chain");
    b.store(dst, pos4, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, pv]);
    b.module().assemble()
}

/// A depth-only pass's fragment shader: nothing to write.
fn empty_fragment_shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let void_fn = b.type_function(void, vec![]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

/// `sampler2D depth (set 0, binding 0); out uint bits (0)`:
/// `bits = floatBitsToUint(textureLod(depth, gl_FragCoord.xy * (1/w, 1/h), 0).r)`.
fn sample_fragment_shader(w: u32, h: u32) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let vec2 = b.type_vector(f32_ty, 2);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let img = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let simg = b.type_sampled_image(img);
    let ptr_simg = b.type_pointer(None, StorageClass::UniformConstant, simg);
    let tex = b.variable(ptr_simg, None, StorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let ptr_in_vec4 = b.type_pointer(None, StorageClass::Input, vec4);
    let frag = b.variable(ptr_in_vec4, None, StorageClass::Input, None);
    b.decorate(frag, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, u32_ty);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let inv_w = b.constant_bit32(f32_ty, (1.0 / w as f32).to_bits());
    let inv_h = b.constant_bit32(f32_ty, (1.0 / h as f32).to_bits());
    let inv = b.constant_composite(vec2, vec![inv_w, inv_h]);
    let lod0 = b.constant_bit32(f32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let fc = b.load(vec4, None, frag, None, vec![]).expect("load");
    let xy = b.vector_shuffle(vec2, None, fc, fc, vec![0, 1]).expect("xy");
    let uv = b.f_mul(vec2, None, xy, inv).expect("uv");
    let s = b.load(simg, None, tex, None, vec![]).expect("load tex");
    let texel = b
        .image_sample_explicit_lod(vec4, None, s, uv, ImageOperands::LOD, vec![Operand::IdRef(lod0)])
        .expect("sample");
    let r = b.composite_extract(f32_ty, None, texel, vec![0]).expect("r");
    let bits = b.bitcast(u32_ty, None, r).expect("bits");
    b.store(out, bits, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![frag, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

/// Compute, 8x8: `texelFetch(texture2D binding 0, gid.xy, 0).r` as bits into
/// `uint[] binding 1` at `gid.y * w + gid.x`.
fn fetch_cs(w: u32) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_ty = b.type_function(void, vec![]);
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let v2i = b.type_vector(i32_ty, 2);
    let v3u = b.type_vector(u32_ty, 3);
    let v4f = b.type_vector(f32_ty, 4);
    let tex = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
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
    let cw = b.constant_bit32(u32_ty, w);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_ty).expect("function");
    b.begin_block(None).expect("block");
    let g = b.load(v3u, None, gid, None, vec![]).expect("gid");
    let gx = b.composite_extract(u32_ty, None, g, vec![0]).expect("x");
    let gy = b.composite_extract(u32_ty, None, g, vec![1]).expect("y");
    let xi = b.bitcast(i32_ty, None, gx).expect("xi");
    let yi = b.bitcast(i32_ty, None, gy).expect("yi");
    let p = b.composite_construct(v2i, None, vec![xi, yi]).expect("p");
    let img = b.load(tex, None, t, None, vec![]).expect("img");
    let texel = b.image_fetch(v4f, None, img, p, Some(ImageOperands::LOD), vec![Operand::IdRef(c0i)]).expect("fetch");
    let r = b.composite_extract(f32_ty, None, texel, vec![0]).expect("r");
    let bits = b.bitcast(u32_ty, None, r).expect("bits");
    let row = b.i_mul(u32_ty, None, gy, cw).expect("row");
    let idx = b.i_add(u32_ty, None, row, gx).expect("idx");
    let dst = b.access_chain(p_u, None, out, vec![c0i, idx]).expect("dst");
    b.store(dst, bits, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid]);
    b.execution_mode(main, ExecutionMode::LocalSize, [8, 8, 1]);
    b.module().assemble()
}

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    clear: f32,
    /// `vkCmdClearAttachments` of the whole image to this before the draw.
    clear_attachments: Option<f32>,
    /// `vkCmdClearAttachments` of `(x, y, w, h)` to the depth, after half
    /// the rectangles.
    clear_rect: Option<(u32, u32, u32, u32, f32)>,
    /// A second pass whose render area is `(x, y, w, h)`, cleared to the
    /// depth and drawing nothing.
    clear_area: Option<(u32, u32, u32, u32, f32)>,
    /// Before that pass, a dispatch reads the whole image: it must see the
    /// depth before the clear.
    fetch_before_area: bool,
    /// A second pass on a framebuffer of `(w, h)` (smaller than the image),
    /// its whole area cleared to the depth: the clear must stay inside it.
    small_fb: Option<(u32, u32, f32)>,
    /// This many small `vkCmdClearAttachments` rects (more than the
    /// executor's 256 fast-clear push slots) before the draw.
    many_rects: u32,
    op: vk::CompareOp,
}

impl Default for Case {
    fn default() -> Self {
        Case {
            name: "",
            clear: 1.0,
            clear_attachments: None,
            clear_rect: None,
            clear_area: None,
            fetch_before_area: false,
            small_fb: None,
            many_rects: 0,
            op: vk::CompareOp::LESS,
        }
    }
}

struct Quad {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    depth: f32,
}

fn main() -> std::process::ExitCode {
    let (w, h) = std::env::var("HTILE_SAMPLE_SIZE")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((1000u32, 600u32));
    let runs = env_or("HTILE_SAMPLE_RUNS", 3);
    let nquads = env_or("HTILE_SAMPLE_QUADS", 200);
    let cases = [
        Case { name: "clear 1.0, LESS", clear: 1.0, ..Case::default() },
        Case { name: "clear 0.0, GREATER", clear: 0.0, op: vk::CompareOp::GREATER, ..Case::default() },
        Case { name: "clear 0.5, GREATER", clear: 0.5, op: vk::CompareOp::GREATER, ..Case::default() },
        Case {
            name: "clear 1.0, ClearAttachments 0.0, GREATER",
            clear: 1.0,
            clear_attachments: Some(0.0),
            op: vk::CompareOp::GREATER,
            ..Case::default()
        },
        // Rects that start and end inside 8x8 tiles and metablocks.
        Case {
            name: "clear 1.0, LESS, half drawn, ClearAttachments rect 0.25",
            clear: 1.0,
            clear_rect: Some((101, 53, (w / 2).max(1), (h / 2).max(1), 0.25)),
            ..Case::default()
        },
        Case {
            name: "clear 1.0, LESS, then a pass with a part render area cleared to 0.0",
            clear: 1.0,
            clear_area: Some((37, 19, (w * 2 / 3).max(1), (h * 3 / 5).max(1), 0.0)),
            ..Case::default()
        },
        // The dispatch is recorded just before the pass, so the driver may
        // run it with the pass's own work; the clear must not overtake it.
        Case {
            name: "clear 1.0, LESS, a dispatch reads it, then a part render area cleared to 0.0",
            clear: 1.0,
            clear_area: Some((37, 19, (w * 2 / 3).max(1), (h * 3 / 5).max(1), 0.0)),
            fetch_before_area: w % 8 == 0 && h % 8 == 0,
            ..Case::default()
        },
        Case { name: "clear 1.0, 300 ClearAttachments rects, LESS", many_rects: 300, ..Case::default() },
        // The pass's extent is the framebuffer's, not the image's: a clear
        // that fills the whole image would wipe depth outside it.
        Case {
            name: "clear 1.0, LESS, then a smaller framebuffer's whole area cleared to 0.0",
            clear: 1.0,
            small_fb: Some(((w / 2).max(1), (h / 2).max(1), 0.0)),
            ..Case::default()
        },
    ];
    // Small rects, each starting and ending inside 8x8 tiles.
    let small_rect = |k: u32| -> (u32, u32, u32, u32, f32) {
        let (rw, rh) = (13u32.min(w), 9u32.min(h));
        ((k * 37) % (w - rw + 1), (k * 23) % (h - rh + 1), rw, rh, (k % 7 + 1) as f32 / 10.0)
    };

    let mut rng = Lcg(0x4854_494c);
    let mut order: Vec<u32> = (0..nquads).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i as u32 + 1) as usize);
    }
    let quads: Vec<Quad> = (0..nquads)
        .map(|i| {
            let qw = 4 + rng.below(w / 3);
            let qh = 4 + rng.below(h / 3);
            let x0 = rng.below(w - qw.min(w - 1));
            let y0 = rng.below(h - qh.min(h - 1));
            Quad {
                x0,
                y0,
                x1: (x0 + qw).min(w),
                y1: (y0 + qh).min(h),
                depth: (order[i as usize] + 1) as f32 / (nquads + 2) as f32,
            }
        })
        .collect();
    let ndc_x = |px: u32| px as f32 * 2.0 / w as f32 - 1.0;
    let ndc_y = |py: u32| py as f32 * 2.0 / h as f32 - 1.0;
    let mut verts: Vec<u8> = Vec::with_capacity((quads.len() + 1) * 6 * 12);
    for q in &quads {
        let c = [(q.x0, q.y0), (q.x1, q.y0), (q.x1, q.y1), (q.x0, q.y0), (q.x1, q.y1), (q.x0, q.y1)];
        for (x, y) in c {
            for f in [ndc_x(x), ndc_y(y), q.depth] {
                verts.extend_from_slice(&f.to_le_bytes());
            }
        }
    }
    // The sampling pass's full-screen triangle.
    let full_at = (verts.len() / 12) as u32;
    for (x, y) in [(-1.0f32, -1.0f32), (3.0, -1.0), (-1.0, 3.0)] {
        for f in [x, y, 0.0] {
            verts.extend_from_slice(&f.to_le_bytes());
        }
    }

    let entry = unsafe { ash::Entry::load() }.expect("libvulkan");
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
    let inst = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .expect("instance");
    let pd = unsafe { inst.enumerate_physical_devices() }.expect("devices")[0];
    let props = unsafe { inst.get_physical_device_memory_properties(pd) };
    let qf = unsafe { inst.get_physical_device_queue_family_properties(pd) }
        .iter()
        .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
        .expect("graphics queue") as u32;
    let prio = [1.0f32];
    let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
    let dev = unsafe { inst.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qci), None) }
        .expect("device");
    let queue = unsafe { dev.get_device_queue(qf, 0) };

    let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    let buffer = |size: u64, usage: vk::BufferUsageFlags| unsafe {
        let buf = dev.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None).expect("buffer");
        let req = dev.get_buffer_memory_requirements(buf);
        let mem = dev
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(memory_type(&props, req.memory_type_bits, host)),
                None,
            )
            .expect("buffer memory");
        dev.bind_buffer_memory(buf, mem, 0).expect("bind buffer");
        (buf, mem)
    };
    let image = |format: vk::Format, usage: vk::ImageUsageFlags, aspect: vk::ImageAspectFlags| unsafe {
        let img = dev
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
        let req = dev.get_image_memory_requirements(img);
        let mem = dev
            .allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(memory_type(
                    &props,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )),
                None,
            )
            .expect("image memory");
        dev.bind_image_memory(img, mem, 0).expect("bind image");
        let view = dev
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: aspect,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )
            .expect("view");
        (img, mem, view)
    };

    let (vb, vmem) = buffer(verts.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    unsafe {
        let p = dev.map_memory(vmem, 0, verts.len() as u64, vk::MemoryMapFlags::empty()).expect("map");
        std::ptr::copy_nonoverlapping(verts.as_ptr(), p.cast::<u8>(), verts.len());
        dev.unmap_memory(vmem);
    }
    let out_bytes = u64::from(w * h * 4);
    let (ob, omem) = buffer(out_bytes, vk::BufferUsageFlags::TRANSFER_DST);
    let colour = image(
        vk::Format::R32_UINT,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageAspectFlags::COLOR,
    );
    let depth = image(
        vk::Format::D32_SFLOAT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED,
        vk::ImageAspectFlags::DEPTH,
    );

    // Pass 1: depth only, cleared, left for sampling.
    let datt = [vk::AttachmentDescription::default()
        .format(vk::Format::D32_SFLOAT)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let dref = vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL };
    let dsub = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .depth_stencil_attachment(&dref)];
    let ddeps = [vk::SubpassDependency::default()
        .src_subpass(0)
        .dst_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(vk::PipelineStageFlags::LATE_FRAGMENT_TESTS)
        .dst_stage_mask(vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::COMPUTE_SHADER)
        .src_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::SHADER_READ)];
    let depth_rp = unsafe {
        dev.create_render_pass(
            &vk::RenderPassCreateInfo::default().attachments(&datt).subpasses(&dsub).dependencies(&ddeps),
            None,
        )
    }
    .expect("depth render pass");
    // The same, kept: what is outside a part render area stays.
    let katt = [datt[0].initial_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let kdeps = [
        vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::LATE_FRAGMENT_TESTS)
            .dst_stage_mask(vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS)
            .src_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)
            .dst_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE),
        ddeps[0],
    ];
    let keep_rp = unsafe {
        dev.create_render_pass(
            &vk::RenderPassCreateInfo::default().attachments(&katt).subpasses(&dsub).dependencies(&kdeps),
            None,
        )
    }
    .expect("kept depth render pass");
    // Pass 2: sample the depth into R32_UINT.
    let catt = [vk::AttachmentDescription::default()
        .format(vk::Format::R32_UINT)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::DONT_CARE)
        .store_op(vk::AttachmentStoreOp::STORE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
    let cref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
    let csub = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&cref)];
    let cdeps = [vk::SubpassDependency::default()
        .src_subpass(0)
        .dst_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
    let sample_rp = unsafe {
        dev.create_render_pass(
            &vk::RenderPassCreateInfo::default().attachments(&catt).subpasses(&csub).dependencies(&cdeps),
            None,
        )
    }
    .expect("sample render pass");
    let fb = |rp: vk::RenderPass, view: vk::ImageView| unsafe {
        let v = [view];
        dev.create_framebuffer(
            &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&v).width(w).height(h).layers(1),
            None,
        )
        .expect("framebuffer")
    };
    let depth_fb = fb(depth_rp, depth.2);
    let keep_fb = fb(keep_rp, depth.2);
    let small_fbs: Vec<Option<vk::Framebuffer>> = cases
        .iter()
        .map(|c| {
            c.small_fb.map(|(sw, sh, _)| unsafe {
                let v = [depth.2];
                dev.create_framebuffer(
                    &vk::FramebufferCreateInfo::default().render_pass(keep_rp).attachments(&v).width(sw).height(sh).layers(1),
                    None,
                )
                .expect("small framebuffer")
            })
        })
        .collect();
    let sample_fb = fb(sample_rp, colour.2);

    let sampler = unsafe {
        dev.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .max_lod(0.0),
            None,
        )
    }
    .expect("sampler");
    let bindings = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
    let dsl = unsafe {
        dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
    }
    .expect("set layout");
    let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 1 }];
    let dpool = unsafe {
        dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None)
    }
    .expect("descriptor pool");
    let dsls = [dsl];
    let set = unsafe {
        dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(dpool).set_layouts(&dsls))
    }
    .expect("descriptor set")[0];
    let ii = [vk::DescriptorImageInfo {
        sampler,
        image_view: depth.2,
        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    }];
    unsafe {
        dev.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&ii)],
            &[],
        )
    };

    let (vs_code, efs_code, sfs_code) = (vertex_shader(), empty_fragment_shader(), sample_fragment_shader(w, h));
    let module = |code: &[u32]| unsafe {
        dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None).expect("module")
    };
    let (vs, efs, sfs) = (module(&vs_code), module(&efs_code), module(&sfs_code));
    let depth_layout = unsafe { dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None) }
        .expect("layout");
    let sample_layout = unsafe {
        dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls), None)
    }
    .expect("layout");
    let bind = [vk::VertexInputBindingDescription { binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX }];
    let attrs =
        [vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32_SFLOAT, offset: 0 }];
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&bind)
        .vertex_attribute_descriptions(&attrs);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp = [vk::Viewport { x: 0.0, y: 0.0, width: w as f32, height: h as f32, min_depth: 0.0, max_depth: 1.0 }];
    let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: w, height: h } };
    let sc = [area];
    let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vp).scissors(&sc);
    let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let pipeline = |stages: &[vk::PipelineShaderStageCreateInfo],
                    ds: &vk::PipelineDepthStencilStateCreateInfo,
                    cbs: &vk::PipelineColorBlendStateCreateInfo,
                    layout: vk::PipelineLayout,
                    rp: vk::RenderPass| unsafe {
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vps)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .depth_stencil_state(ds)
            .color_blend_state(cbs)
            .layout(layout)
            .render_pass(rp)
            .subpass(0);
        dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
            .map_err(|(_, e)| e)
            .expect("pipeline")[0]
    };
    let depth_stages = [
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(efs).name(c"main"),
    ];
    let sample_stages = [
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(sfs).name(c"main"),
    ];
    let no_cb = vk::PipelineColorBlendStateCreateInfo::default();
    let depth_pipes: Vec<vk::Pipeline> = cases
        .iter()
        .map(|c| {
            let ds = vk::PipelineDepthStencilStateCreateInfo::default()
                .depth_test_enable(true)
                .depth_write_enable(true)
                .depth_compare_op(c.op);
            pipeline(&depth_stages, &ds, &no_cb, depth_layout, depth_rp)
        })
        .collect();
    let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::R)];
    let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
    let sample_pipe = pipeline(
        &sample_stages,
        &vk::PipelineDepthStencilStateCreateInfo::default(),
        &cbs,
        sample_layout,
        sample_rp,
    );

    // The dispatch that reads the depth image (sampled image + storage buffer).
    let (fb_buf, fb_mem) = buffer(out_bytes, vk::BufferUsageFlags::STORAGE_BUFFER);
    let cbind = [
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
    let cdsl = unsafe {
        dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&cbind), None)
    }
    .expect("compute set layout");
    let csizes = [
        vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 1 },
        vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 },
    ];
    let cpool = unsafe {
        dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&csizes), None)
    }
    .expect("compute descriptor pool");
    let cdsls = [cdsl];
    let cset = unsafe {
        dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(cpool).set_layouts(&cdsls))
    }
    .expect("compute descriptor set")[0];
    let cii = [vk::DescriptorImageInfo {
        sampler: vk::Sampler::null(),
        image_view: depth.2,
        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    }];
    let cbi = [vk::DescriptorBufferInfo { buffer: fb_buf, offset: 0, range: out_bytes }];
    unsafe {
        dev.update_descriptor_sets(
            &[
                vk::WriteDescriptorSet::default()
                    .dst_set(cset)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(&cii),
                vk::WriteDescriptorSet::default()
                    .dst_set(cset)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&cbi),
            ],
            &[],
        )
    };
    let cs_code = fetch_cs(w);
    let cs = module(&cs_code);
    let clayout = unsafe {
        dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&cdsls), None)
    }
    .expect("compute layout");
    let cpipe = unsafe {
        dev.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs)
                        .name(c"main"),
                )
                .layout(clayout)],
            None,
        )
    }
    .map_err(|(_, e)| e)
    .expect("compute pipeline")[0];

    let pool = unsafe { dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf), None) }
        .expect("pool");
    let cb = unsafe {
        dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))
    }
    .expect("command buffer")[0];
    let fence = unsafe { dev.create_fence(&vk::FenceCreateInfo::default(), None) }.expect("fence");
    let region = [vk::BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        image_subresource: vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        },
        image_offset: vk::Offset3D::default(),
        image_extent: vk::Extent3D { width: w, height: h, depth: 1 },
    }];

    let mut failed = 0u32;
    for (ci, case) in cases.iter().enumerate() {
        let start = case.clear_attachments.unwrap_or(case.clear);
        let mut best = vec![start; (w * h) as usize];
        let draw = |best: &mut Vec<f32>, quads: &[Quad]| {
            for q in quads {
                for y in q.y0..q.y1 {
                    for x in q.x0..q.x1 {
                        let i = (y * w + x) as usize;
                        let pass = match case.op {
                            vk::CompareOp::LESS => q.depth < best[i],
                            _ => q.depth > best[i],
                        };
                        if pass {
                            best[i] = q.depth;
                        }
                    }
                }
            }
        };
        let fill = |best: &mut Vec<f32>, (x0, y0, rw, rh, d): (u32, u32, u32, u32, f32)| {
            for y in y0..(y0 + rh).min(h) {
                for x in x0..(x0 + rw).min(w) {
                    best[(y * w + x) as usize] = d;
                }
            }
        };
        if let Some(r) = case.clear_rect {
            draw(&mut best, &quads[..quads.len() / 2]);
            fill(&mut best, r);
        }
        for k in 0..case.many_rects {
            fill(&mut best, small_rect(k));
        }
        draw(&mut best, &quads);
        let want_fetch: Vec<u32> = best.iter().map(|d| d.to_bits()).collect();
        if let Some(a) = case.clear_area {
            fill(&mut best, a);
        }
        if let Some((sw, sh, d)) = case.small_fb {
            fill(&mut best, (0, 0, sw, sh, d));
        }
        let want: Vec<u32> = best.iter().map(|d| d.to_bits()).collect();
        let mut hashes = Vec::new();
        let mut wrong = 0u32;
        for run in 0..runs {
            let dclear = [vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue { depth: case.clear, stencil: 0 },
            }];
            unsafe {
                dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
                dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
                dev.cmd_begin_render_pass(
                    cb,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(depth_rp)
                        .framebuffer(depth_fb)
                        .render_area(area)
                        .clear_values(&dclear),
                    vk::SubpassContents::INLINE,
                );
                dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, depth_pipes[ci]);
                dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
                if let Some(d) = case.clear_attachments {
                    // A first draw, so the clear lands on tiles the DB wrote.
                    dev.cmd_draw(cb, nquads * 3, 1, 0, 0);
                    let att = [vk::ClearAttachment {
                        aspect_mask: vk::ImageAspectFlags::DEPTH,
                        color_attachment: 0,
                        clear_value: vk::ClearValue {
                            depth_stencil: vk::ClearDepthStencilValue { depth: d, stencil: 0 },
                        },
                    }];
                    let rect = [vk::ClearRect { rect: area, base_array_layer: 0, layer_count: 1 }];
                    dev.cmd_clear_attachments(cb, &att, &rect);
                }
                if let Some((x, y, rw, rh, d)) = case.clear_rect {
                    dev.cmd_draw(cb, nquads / 2 * 6, 1, 0, 0);
                    let att = [vk::ClearAttachment {
                        aspect_mask: vk::ImageAspectFlags::DEPTH,
                        color_attachment: 0,
                        clear_value: vk::ClearValue {
                            depth_stencil: vk::ClearDepthStencilValue { depth: d, stencil: 0 },
                        },
                    }];
                    let rect = [vk::ClearRect {
                        rect: vk::Rect2D {
                            offset: vk::Offset2D { x: x as i32, y: y as i32 },
                            extent: vk::Extent2D { width: rw.min(w - x), height: rh.min(h - y) },
                        },
                        base_array_layer: 0,
                        layer_count: 1,
                    }];
                    dev.cmd_clear_attachments(cb, &att, &rect);
                }
                for k in 0..case.many_rects {
                    let (x, y, rw, rh, d) = small_rect(k);
                    let att = [vk::ClearAttachment {
                        aspect_mask: vk::ImageAspectFlags::DEPTH,
                        color_attachment: 0,
                        clear_value: vk::ClearValue {
                            depth_stencil: vk::ClearDepthStencilValue { depth: d, stencil: 0 },
                        },
                    }];
                    let rect = [vk::ClearRect {
                        rect: vk::Rect2D {
                            offset: vk::Offset2D { x: x as i32, y: y as i32 },
                            extent: vk::Extent2D { width: rw, height: rh },
                        },
                        base_array_layer: 0,
                        layer_count: 1,
                    }];
                    dev.cmd_clear_attachments(cb, &att, &rect);
                }
                dev.cmd_draw(cb, nquads * 6, 1, 0, 0);
                dev.cmd_end_render_pass(cb);
                if let Some((x, y, rw, rh, d)) = case.clear_area {
                    if case.fetch_before_area {
                        dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
                        dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, clayout, 0, &[cset], &[]);
                        dev.cmd_dispatch(cb, w / 8, h / 8, 1);
                        // The dispatch's read before the pass's depth writes.
                        let mb = [vk::MemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::SHADER_READ)
                            .dst_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)];
                        dev.cmd_pipeline_barrier(
                            cb,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                            vk::DependencyFlags::empty(),
                            &mb,
                            &[],
                            &[],
                        );
                    }
                    let c = [vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: d, stencil: 0 } }];
                    let part = vk::Rect2D {
                        offset: vk::Offset2D { x: x as i32, y: y as i32 },
                        extent: vk::Extent2D { width: rw.min(w - x), height: rh.min(h - y) },
                    };
                    dev.cmd_begin_render_pass(
                        cb,
                        &vk::RenderPassBeginInfo::default()
                            .render_pass(keep_rp)
                            .framebuffer(keep_fb)
                            .render_area(part)
                            .clear_values(&c),
                        vk::SubpassContents::INLINE,
                    );
                    dev.cmd_end_render_pass(cb);
                }
                if let (Some((sw, sh, d)), Some(sfb)) = (case.small_fb, small_fbs[ci]) {
                    let c = [vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: d, stencil: 0 } }];
                    let whole = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: sw, height: sh } };
                    dev.cmd_begin_render_pass(
                        cb,
                        &vk::RenderPassBeginInfo::default()
                            .render_pass(keep_rp)
                            .framebuffer(sfb)
                            .render_area(whole)
                            .clear_values(&c),
                        vk::SubpassContents::INLINE,
                    );
                    dev.cmd_end_render_pass(cb);
                }
                dev.cmd_begin_render_pass(
                    cb,
                    &vk::RenderPassBeginInfo::default().render_pass(sample_rp).framebuffer(sample_fb).render_area(area),
                    vk::SubpassContents::INLINE,
                );
                dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, sample_pipe);
                dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, sample_layout, 0, &[set], &[]);
                dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
                dev.cmd_draw(cb, 3, 1, full_at, 0);
                dev.cmd_end_render_pass(cb);
                dev.cmd_copy_image_to_buffer(cb, colour.0, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ob, &region);
                dev.end_command_buffer(cb).expect("end");
                let cbs = [cb];
                dev.reset_fences(&[fence]).expect("reset fence");
                dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], fence).expect("submit");
                dev.wait_for_fences(&[fence], true, 10_000_000_000).expect("wait");
            }
            let got: Vec<u32> = unsafe {
                let p = dev.map_memory(omem, 0, out_bytes, vk::MemoryMapFlags::empty()).expect("map out");
                let v = std::slice::from_raw_parts(p.cast::<u32>(), (w * h) as usize).to_vec();
                dev.unmap_memory(omem);
                v
            };
            if case.fetch_before_area {
                let fetched: Vec<u32> = unsafe {
                    let p = dev.map_memory(fb_mem, 0, out_bytes, vk::MemoryMapFlags::empty()).expect("map fetch");
                    let v = std::slice::from_raw_parts(p.cast::<u32>(), (w * h) as usize).to_vec();
                    dev.unmap_memory(fb_mem);
                    v
                };
                let fbad = (0..fetched.len()).filter(|&i| fetched[i] != want_fetch[i]).count();
                if fbad != 0 {
                    wrong += 1;
                    let i = (0..fetched.len()).find(|&i| fetched[i] != want_fetch[i]).unwrap_or(0);
                    println!(
                        "{}: run {run}: the dispatch read {fbad} pixels wrong, e.g. ({}, {}) {} want {}",
                        case.name,
                        i as u32 % w,
                        i as u32 / w,
                        f32::from_bits(fetched[i]),
                        f32::from_bits(want_fetch[i])
                    );
                }
            }
            let bad: Vec<usize> = (0..got.len()).filter(|&i| got[i] != want[i]).collect();
            if !bad.is_empty() {
                wrong += 1;
                let shown: Vec<String> = bad
                    .iter()
                    .take(4)
                    .map(|&i| {
                        format!(
                            "({}, {}) {} want {}",
                            i as u32 % w,
                            i as u32 / w,
                            f32::from_bits(got[i]),
                            f32::from_bits(want[i])
                        )
                    })
                    .collect();
                println!("{}: run {run}: {} of {} pixels wrong, e.g. {}", case.name, bad.len(), got.len(), shown.join("; "));
            }
            hashes.push(format!("{:016x}", fnv(&got)));
        }
        let verdict = if wrong == 0 { "ok" } else { "WRONG" };
        println!("{}: {verdict}, hash {} ({runs} runs)", case.name, hashes.join(" "));
        failed += u32::from(wrong != 0);
    }
    unsafe {
        let _ = dev.device_wait_idle();
        dev.destroy_fence(fence, None);
        dev.destroy_command_pool(pool, None);
        for p in depth_pipes {
            dev.destroy_pipeline(p, None);
        }
        dev.destroy_pipeline(sample_pipe, None);
        dev.destroy_pipeline_layout(depth_layout, None);
        dev.destroy_pipeline_layout(sample_layout, None);
        for m in [vs, efs, sfs] {
            dev.destroy_shader_module(m, None);
        }
        dev.destroy_pipeline(cpipe, None);
        dev.destroy_pipeline_layout(clayout, None);
        dev.destroy_shader_module(cs, None);
        dev.destroy_descriptor_pool(cpool, None);
        dev.destroy_descriptor_set_layout(cdsl, None);
        dev.destroy_buffer(fb_buf, None);
        dev.free_memory(fb_mem, None);
        dev.destroy_descriptor_pool(dpool, None);
        dev.destroy_descriptor_set_layout(dsl, None);
        dev.destroy_sampler(sampler, None);
        dev.destroy_framebuffer(depth_fb, None);
        dev.destroy_framebuffer(keep_fb, None);
        for f in small_fbs.into_iter().flatten() {
            dev.destroy_framebuffer(f, None);
        }
        dev.destroy_render_pass(keep_rp, None);
        dev.destroy_framebuffer(sample_fb, None);
        dev.destroy_render_pass(depth_rp, None);
        dev.destroy_render_pass(sample_rp, None);
        for (img, mem, view) in [colour, depth] {
            dev.destroy_image_view(view, None);
            dev.destroy_image(img, None);
            dev.free_memory(mem, None);
        }
        for (b, m) in [(vb, vmem), (ob, omem)] {
            dev.destroy_buffer(b, None);
            dev.free_memory(m, None);
        }
        dev.destroy_device(None);
        inst.destroy_instance(None);
    }
    if failed == 0 {
        println!("PASS: {} cases at {w}x{h}, every sampled depth exact in all {runs} runs", cases.len());
        0.into()
    } else {
        println!("FAIL: {failed} of {} cases wrong", cases.len());
        1.into()
    }
}
