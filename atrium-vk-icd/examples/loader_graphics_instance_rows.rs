//! `examples/loader_graphics_instance_rows`: every instance of a large
//! instanced draw must see its own row of an instance-rate vertex buffer,
//! as the host last wrote it.
//!
//! Ludus draws a batch as one `vkCmdDrawIndexed` whose rows sit in a
//! `HOST_VISIBLE | HOST_COHERENT` vertex buffer on binding 1 (input rate
//! INSTANCE, stride 52: three vec4 and a uint), written by map, memcpy and
//! unmap only. Here each of `ROWS` instances (default 10,000) draws a quad
//! over its own cell of a 1280x720 R32_UINT target and writes its row's id;
//! every attribute of the row moves the quad if it is wrong, so a row read
//! stale, as zeros or from another instance leaves its cell without its id.
//! Cells sit on pixel boundaries, so every pixel has one right answer.
//!
//! - **fresh**: `FRESH` times (default 6), a new buffer written once, then
//!   one draw; the missing instances of each are listed, so a fixed tail
//!   (a record count) and a set that moves (a cache) look different.
//! - **split**: the same rows drawn as four draws with `firstInstance` at
//!   each quarter.
//! - **rewrite**: one row at a time remapped at `row * 52` for 52 bytes,
//!   given a new id, and drawn again in a new submit; then 64 rows at once,
//!   each in its own small map, before one submit.
//!
//! Each instance draws its cell as an indexed quad (6 indices), one large
//! triangle (3 vertices) or a 24-vertex mesh, so waves hold the vertices of
//! several instances in different packings. Each pass also copies the rows
//! buffer to a readback buffer in the same submit, just before the draw,
//! and compares it with what the host wrote: rows the GPU copied right but
//! drew wrong are not a stale-memory fault.
//!
//! `INSTANCE_ROWS_DEPTH=1` draws as Ludus's scene pass does: a D32_SFLOAT
//! depth attachment cleared to 0.0 (reverse Z), compare GREATER, a wall
//! over the whole target first at depth 0.0005, then the instances at
//! 0.00061, so each instance beats the wall by about 1e-4 (two steps of the
//! 14-bit HTILE Z range). The triangle passes draw the quad there, since
//! the triangle's spill would lose to the instances it overlaps.
//!
//! `INSTANCE_ROWS_LUDUS=1` draws Ludus's crate in every pass: a cube of 8
//! shared corners in a stride-20 binding (vec3 position, vec2 uv) with 36
//! UINT32 indices, and the row's last 4 bytes (the id) fetched as
//! R8G8B8A8_UNORM, as Ludus fetches its tint.
//!
//! `INSTANCE_ROWS_Z` moves the instances (behind the wall at 0.0004, every
//! instance must be reported).
//!
//! `INSTANCE_ROWS` (default 10000), `INSTANCE_ROWS_FRESH` (default 6);
//! `INSTANCE_ROWS_BREAK=n` spoils row n of each fresh buffer (a positive
//! control: those passes must report row n).

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
    MemoryModel, StorageClass,
};

const W: u32 = 1280;
const H: u32 = 720;
const CW: u32 = 12;
const CH: u32 = 7;
const COLS: u32 = W / CW;
const STRIDE: usize = 52;
const CLEAR_ID: u32 = 0xffff_ffff;
const WALL_ID: u32 = 0xeeee_eeee;
const GRID_ID: u32 = 0xdddd_dddd;
/// The grid pass: one instance of a 33 x 33 grid of shared corners
/// (1,089 vertices, 2,048 triangles) over the whole target.
const GRID: u32 = 33;
/// Ludus's depths (reverse Z, NEAR / w): the wall, then every instance.
const WALL_Z: f32 = 0.000_50;
const ROW_Z: f32 = 0.000_61;

fn env_or(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Row `i` of the instance buffer with id `id`: `a = (x0, y0, sx, sy)` in
/// NDC, `b = (1, 2, 3, 4)`, `c = (5, 6, 7, 8)`, then the id. The shader puts
/// the corner at `a.xy + corner * a.zw + (b.x - 1) + (c.w - 8)`, z
/// `(b.y - 2) + (c.x - 5)`, and writes `id + (b.w - 4) + (c.z - 7)` as a uint.
fn row(i: u32, id: u32) -> [u8; STRIDE] {
    let (cx, cy) = (i % COLS, i / COLS);
    let ndc = |p: u32, n: u32| p as f32 * 2.0 / n as f32 - 1.0;
    let a = [ndc(cx * CW, W), ndc(cy * CH, H), CW as f32 * 2.0 / W as f32, CH as f32 * 2.0 / H as f32];
    let mut r = [0u8; STRIDE];
    for (k, f) in a.iter().chain(&[1.0, 2.0, 3.0, 4.0]).chain(&[5.0, 6.0, 7.0, 8.0]).enumerate() {
        r[k * 4..k * 4 + 4].copy_from_slice(&f.to_le_bytes());
    }
    r[48..52].copy_from_slice(&id.to_le_bytes());
    r
}

/// `in vec2 corner (0); in vec4 a (2), b (3), c (4); in uint id (5)`;
/// `flat out uint seen (0)`, as `row` describes.
fn vertex_shader(unorm: bool) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let vec2 = b.type_vector(f32_ty, 2);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![vec4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec2 = b.type_pointer(None, StorageClass::Input, vec2);
    let ptr_in_vec4 = b.type_pointer(None, StorageClass::Input, vec4);
    let ptr_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
    let ptr_out_u32 = b.type_pointer(None, StorageClass::Output, u32_ty);
    let input = |b: &mut rspirv::dr::Builder, ty, loc: u32| {
        let v = b.variable(ty, None, StorageClass::Input, None);
        b.decorate(v, Decoration::Location, vec![Operand::LiteralBit32(loc)]);
        v
    };
    let in_corner = input(&mut b, ptr_in_vec2, 0);
    let in_a = input(&mut b, ptr_in_vec4, 2);
    let in_b = input(&mut b, ptr_in_vec4, 3);
    let in_c = input(&mut b, ptr_in_vec4, 4);
    let in_id = input(&mut b, if unorm { ptr_in_vec4 } else { ptr_in_u32 }, 5);
    let out_id = b.variable(ptr_out_u32, None, StorageClass::Output, None);
    b.decorate(out_id, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(out_id, Decoration::Flat, vec![]);
    let pv = b.variable(ptr_pv, None, StorageClass::Output, None);
    let zero = b.constant_bit32(i32_ty, 0);
    let c = |b: &mut rspirv::dr::Builder, v: f32| b.constant_bit32(f32_ty, v.to_bits());
    let (one, two, four, five, seven, eight) = (c(&mut b, 1.0), c(&mut b, 2.0), c(&mut b, 4.0), c(&mut b, 5.0), c(&mut b, 7.0), c(&mut b, 8.0));
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let corner = b.load(vec2, None, in_corner, None, vec![]).expect("corner");
    let a = b.load(vec4, None, in_a, None, vec![]).expect("a");
    let bv = b.load(vec4, None, in_b, None, vec![]).expect("b");
    let cv = b.load(vec4, None, in_c, None, vec![]).expect("c");
    let id = if unorm {
        // The id's four bytes fetched as R8G8B8A8_UNORM, as Ludus's tint:
        // id = sum(uint(v[k] * 255 + 0.5) << 8k).
        let v = b.load(vec4, None, in_id, None, vec![]).expect("tint");
        let k255 = b.constant_bit32(f32_ty, 255f32.to_bits());
        let half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
        let mut id = b.constant_bit32(u32_ty, 0);
        for k in 0..4u32 {
            let e = b.composite_extract(f32_ty, None, v, vec![k]).expect("byte");
            let e = b.f_mul(f32_ty, None, e, k255).expect("mul");
            let e = b.f_add(f32_ty, None, e, half).expect("add");
            let e = b.convert_f_to_u(u32_ty, None, e).expect("f2u");
            let sh = b.constant_bit32(u32_ty, 8 * k);
            let e = b.shift_left_logical(u32_ty, None, e, sh).expect("shl");
            id = b.bitwise_or(u32_ty, None, id, e).expect("or");
        }
        id
    } else {
        b.load(u32_ty, None, in_id, None, vec![]).expect("id")
    };
    let ex = |b: &mut rspirv::dr::Builder, v, i: u32| b.composite_extract(f32_ty, None, v, vec![i]).expect("extract");
    let (ax, ay, az, aw) = (ex(&mut b, a, 0), ex(&mut b, a, 1), ex(&mut b, a, 2), ex(&mut b, a, 3));
    let (bx, by, bw) = (ex(&mut b, bv, 0), ex(&mut b, bv, 1), ex(&mut b, bv, 3));
    let (cx, cz, cw) = (ex(&mut b, cv, 0), ex(&mut b, cv, 2), ex(&mut b, cv, 3));
    let (kx, ky) = (ex(&mut b, corner, 0), ex(&mut b, corner, 1));
    let sub = |b: &mut rspirv::dr::Builder, x, y| b.f_sub(f32_ty, None, x, y).expect("sub");
    let add = |b: &mut rspirv::dr::Builder, x, y| b.f_add(f32_ty, None, x, y).expect("add");
    let mul = |b: &mut rspirv::dr::Builder, x, y| b.f_mul(f32_ty, None, x, y).expect("mul");
    // x = ax + kx * az + (bx - 1) + (cw - 8); y = ay + ky * aw.
    let t = mul(&mut b, kx, az);
    let x = add(&mut b, ax, t);
    let e1 = sub(&mut b, bx, one);
    let x = add(&mut b, x, e1);
    let e2 = sub(&mut b, cw, eight);
    let x = add(&mut b, x, e2);
    let t = mul(&mut b, ky, aw);
    let y = add(&mut b, ay, t);
    // z = (by - 2) + (cx - 5), 0 for a right row; outside [0, 1] culls it.
    let z1 = sub(&mut b, by, two);
    let z2 = sub(&mut b, cx, five);
    let z = add(&mut b, z1, z2);
    let pos4 = b.composite_construct(vec4, None, vec![x, y, z, one]).expect("vec4");
    let dst = b.access_chain(ptr_out_vec4, None, pv, vec![zero]).expect("chain");
    b.store(dst, pos4, None, vec![]).expect("store");
    // seen = id + uint((bw - 4) + (cz - 7)).
    let d1 = sub(&mut b, bw, four);
    let d2 = sub(&mut b, cz, seven);
    let d = add(&mut b, d1, d2);
    let du = b.convert_f_to_u(u32_ty, None, d).expect("f2u");
    let seen = b.i_add(u32_ty, None, id, du).expect("iadd");
    b.store(out_id, seen, None, vec![]).expect("store id");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_corner, in_a, in_b, in_c, in_id, out_id, pv]);
    b.module().assemble()
}

/// `flat in uint seen (0); out uint colour (0)`: `colour = seen`.
fn fragment_shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let ptr_in = b.type_pointer(None, StorageClass::Input, u32_ty);
    let ptr_out = b.type_pointer(None, StorageClass::Output, u32_ty);
    let input = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(input, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(input, Decoration::Flat, vec![]);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let v = b.load(u32_ty, None, input, None, vec![]).expect("load");
    b.store(out, v, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![input, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

/// The instances whose cell does not hold exactly `ids[i]` in every pixel.
fn wrong_instances(got: &[u32], ids: &[u32]) -> Vec<u32> {
    let mut bad = Vec::new();
    for (i, &id) in ids.iter().enumerate() {
        let (cx, cy) = (i as u32 % COLS, i as u32 / COLS);
        let ok = (0..CH).all(|y| (0..CW).all(|x| got[((cy * CH + y) * W + cx * CW + x) as usize] == id));
        if !ok {
            bad.push(i as u32);
        }
    }
    bad
}

fn describe(bad: &[u32]) -> String {
    let shown: Vec<String> = bad.iter().take(12).map(|i| i.to_string()).collect();
    let tail = bad.windows(2).all(|p| p[1] == p[0] + 1);
    format!(
        "{} wrong{}: {}{}",
        bad.len(),
        if bad.len() > 1 && tail { " (one run of rows)" } else { "" },
        shown.join(", "),
        if bad.len() > 12 { ", ..." } else { "" }
    )
}

fn main() -> std::process::ExitCode {
    let rows = env_or("INSTANCE_ROWS", 10_000).min(COLS * (H / CH));
    let fresh = env_or("INSTANCE_ROWS_FRESH", 6);
    let depth = env_or("INSTANCE_ROWS_DEPTH", 0) == 1;
    let ludus = env_or("INSTANCE_ROWS_LUDUS", 0) == 1;
    if ludus {
        println!("mesh: Ludus's cube (8 shared corners, stride 20, 36 UINT32 indices), the id fetched as R8G8B8A8_UNORM");
    }
    // `INSTANCE_ROWS_Z`: the instances' depth (a control: behind the wall,
    // every instance must be reported).
    let row_z = std::env::var("INSTANCE_ROWS_Z").ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(ROW_Z);
    println!("depth: {}", if depth { "D32, cleared to 0.0, GREATER, a wall at 0.0005 drawn first" } else { "none" });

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

    // HOST_CACHED where there is one, as Ludus prefers.
    let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    let host_cached = host | vk::MemoryPropertyFlags::HOST_CACHED;
    let buffer = |size: u64, usage: vk::BufferUsageFlags| unsafe {
        let buf = dev.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None).expect("buffer");
        let req = dev.get_buffer_memory_requirements(buf);
        let ty = (0..props.memory_type_count)
            .find(|&i| {
                req.memory_type_bits & (1 << i) != 0
                    && props.memory_types[i as usize].property_flags.contains(host_cached)
            })
            .unwrap_or_else(|| memory_type(&props, req.memory_type_bits, host));
        let mem = dev
            .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)
            .expect("buffer memory");
        dev.bind_buffer_memory(buf, mem, 0).expect("bind buffer");
        (buf, mem)
    };
    let write = |mem: vk::DeviceMemory, off: u64, bytes: &[u8]| unsafe {
        let p = dev.map_memory(mem, off, bytes.len() as u64, vk::MemoryMapFlags::empty()).expect("map");
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), bytes.len());
        dev.unmap_memory(mem);
    };

    // Binding 0: a unit quad's corners, by index.
    let corners: Vec<u8> = [[0f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
        .iter()
        .flat_map(|c| c.iter().flat_map(|f| f.to_le_bytes()))
        .collect();
    let (cvb, cmem) = buffer(corners.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    write(cmem, 0, &corners);
    // The same cell drawn with other vertex counts, so a wave holds the
    // vertices of other instances: one triangle (0,0) (2,0) (0,2) holding
    // the cell (its spill is painted over by the later instances right and
    // below, and falls off the screen at the edges), and a 24-vertex mesh
    // of four copies of the quad's two triangles.
    let flat = |pts: &[[f32; 2]]| -> Vec<u8> { pts.iter().flat_map(|c| c.iter().flat_map(|f| f.to_le_bytes())).collect() };
    let tri3 = flat(&[[0.0, 0.0], [2.0, 0.0], [0.0, 2.0]]);
    let quad6 = [[0f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let mesh24 = flat(&quad6.repeat(4));
    let (tvb, tmem) = buffer(tri3.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    write(tmem, 0, &tri3);
    let (mvb, mmem) = buffer(mesh24.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    write(mmem, 0, &mesh24);
    // The wall: one instance over the whole target.
    let mut wall = row(0, WALL_ID);
    for (k, f) in [-1.0f32, -1.0, 2.0, 2.0].iter().enumerate() {
        wall[k * 4..k * 4 + 4].copy_from_slice(&f.to_le_bytes());
    }
    let (wvb, wmem) = buffer(STRIDE as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    write(wmem, 0, &wall);
    let mut grid_row = wall;
    grid_row[48..52].copy_from_slice(&GRID_ID.to_le_bytes());
    let (grvb, grmem) = buffer(STRIDE as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    write(grmem, 0, &grid_row);
    let indices: Vec<u8> = [0u16, 1, 2, 0, 2, 3].iter().flat_map(|i| i.to_le_bytes()).collect();
    let (ib, imem) = buffer(indices.len() as u64, vk::BufferUsageFlags::INDEX_BUFFER);
    write(imem, 0, &indices);
    // Ludus's crate: a cube of 8 shared corners (x, y, z, u, v; stride 20)
    // and 36 UINT32 indices. Seen along z, its front and back faces cover
    // the cell and its sides are edge-on.
    // 8 corners far off the target, then the cube: draws bind it 160
    // bytes in, and the vertexOffset pass binds it at 0 with vertexOffset
    // 8, so an offset ignored draws nothing on the target.
    let cube: Vec<u8> = (0..16u32)
        .flat_map(|k| {
            let far = if k < 8 { 50.0 } else { 0.0 };
            [(k & 1) as f32 + far, (k >> 1 & 1) as f32 + far, (k >> 2 & 1) as f32, 0.0, 0.0]
        })
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let faces: [u32; 36] = [
        0, 1, 3, 0, 3, 2, 4, 6, 7, 4, 7, 5, 0, 4, 5, 0, 5, 1, 2, 3, 7, 2, 7, 6, 0, 2, 6, 0, 6, 4, 1, 5, 7, 1, 7, 3,
    ];
    let cube_ix: Vec<u8> = faces.iter().flat_map(|i| i.to_le_bytes()).collect();
    let (kvb, kmem) = buffer(cube.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    write(kmem, 0, &cube);
    let (kib, kimem) = buffer(cube_ix.len() as u64, vk::BufferUsageFlags::INDEX_BUFFER);
    write(kimem, 0, &cube_ix);
    // The grid, in this mode's corner layout (stride 8, or Ludus's 20).
    let n = GRID - 1;
    let grid: Vec<u8> = (0..GRID * GRID)
        .flat_map(|k| {
            let (x, y) = ((k % GRID) as f32 / n as f32, (k / GRID) as f32 / n as f32);
            if ludus { vec![x, y, 0.0, 0.0, 0.0] } else { vec![x, y] }
        })
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let grid_ix: Vec<u8> = (0..n * n)
        .flat_map(|c| {
            let (i, j) = (c % n, c / n);
            let v = |di: u32, dj: u32| (j + dj) * GRID + i + di;
            [v(0, 0), v(1, 0), v(1, 1), v(0, 0), v(1, 1), v(0, 1)]
        })
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let (gvb, gmem) = buffer(grid.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    write(gmem, 0, &grid);
    let (gib, gimem) = buffer(grid_ix.len() as u64, vk::BufferUsageFlags::INDEX_BUFFER);
    write(gimem, 0, &grid_ix);
    let out_bytes = u64::from(W * H * 4);
    let (ob, omem) = buffer(out_bytes, vk::BufferUsageFlags::TRANSFER_DST);

    let img = unsafe {
        dev.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::R32_UINT)
                .extent(vk::Extent3D { width: W, height: H, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC),
            None,
        )
    }
    .expect("image");
    let req = unsafe { dev.get_image_memory_requirements(img) };
    let img_mem = unsafe {
        dev.allocate_memory(
            &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(memory_type(
                &props,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )),
            None,
        )
    }
    .expect("image memory");
    unsafe { dev.bind_image_memory(img, img_mem, 0) }.expect("bind image");
    let view = unsafe {
        dev.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::R32_UINT)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )
    }
    .expect("view");
    // Ludus's scene depth: D32_SFLOAT, cleared to 0.0, not kept.
    let dimg = unsafe {
        dev.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::D32_SFLOAT)
                .extent(vk::Extent3D { width: W, height: H, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT),
            None,
        )
    }
    .expect("depth image");
    let dreq = unsafe { dev.get_image_memory_requirements(dimg) };
    let dmem = unsafe {
        dev.allocate_memory(
            &vk::MemoryAllocateInfo::default().allocation_size(dreq.size).memory_type_index(memory_type(
                &props,
                dreq.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )),
            None,
        )
    }
    .expect("depth memory");
    unsafe { dev.bind_image_memory(dimg, dmem, 0) }.expect("bind depth");
    let dview = unsafe {
        dev.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(dimg)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::D32_SFLOAT)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::DEPTH,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )
    }
    .expect("depth view");
    let atts = [vk::AttachmentDescription::default()
        .format(vk::Format::R32_UINT)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL),
        vk::AttachmentDescription::default()
            .format(vk::Format::D32_SFLOAT)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::DONT_CARE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)];
    let atts = if depth { &atts[..] } else { &atts[..1] };
    let dref = vk::AttachmentReference { attachment: 1, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL };
    let cref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
    let mut sub0 = vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&cref);
    if depth {
        sub0 = sub0.depth_stencil_attachment(&dref);
    }
    let sub = [sub0];
    let deps = [vk::SubpassDependency::default()
        .src_subpass(0)
        .dst_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
    let rp = unsafe {
        dev.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(atts).subpasses(&sub).dependencies(&deps), None)
    }
    .expect("render pass");
    let views_both = [view, dview];
    let views = if depth { &views_both[..] } else { &views_both[..1] };
    let fb = unsafe {
        dev.create_framebuffer(
            &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(views).width(W).height(H).layers(1),
            None,
        )
    }
    .expect("framebuffer");
    let (vs_code, fs_code) = (vertex_shader(ludus), fragment_shader());
    // `INSTANCE_ROWS_SPV=path`: write the vertex shader's SPIR-V there (to
    // compile it offline and read its fetch).
    if let Ok(path) = std::env::var("INSTANCE_ROWS_SPV") {
        let bytes: Vec<u8> = vs_code.iter().flat_map(|w| w.to_le_bytes()).collect();
        std::fs::write(&path, bytes).expect("write SPIR-V");
    }
    let vs = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vs_code), None) }.expect("vs");
    let fs = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&fs_code), None) }.expect("fs");
    let layout = unsafe { dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None) }.expect("layout");
    let stages = [
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
    ];
    let bind = [
        vk::VertexInputBindingDescription { binding: 0, stride: if ludus { 20 } else { 8 }, input_rate: vk::VertexInputRate::VERTEX },
        vk::VertexInputBindingDescription { binding: 1, stride: STRIDE as u32, input_rate: vk::VertexInputRate::INSTANCE },
    ];
    let attrs = [
        vk::VertexInputAttributeDescription {
            location: 0,
            binding: 0,
            format: if ludus { vk::Format::R32G32B32_SFLOAT } else { vk::Format::R32G32_SFLOAT },
            offset: 0,
        },
        vk::VertexInputAttributeDescription { location: 2, binding: 1, format: vk::Format::R32G32B32A32_SFLOAT, offset: 0 },
        vk::VertexInputAttributeDescription { location: 3, binding: 1, format: vk::Format::R32G32B32A32_SFLOAT, offset: 16 },
        vk::VertexInputAttributeDescription { location: 4, binding: 1, format: vk::Format::R32G32B32A32_SFLOAT, offset: 32 },
        vk::VertexInputAttributeDescription {
            location: 5,
            binding: 1,
            format: if ludus { vk::Format::R8G8B8A8_UNORM } else { vk::Format::R32_UINT },
            offset: 48,
        },
        // Ludus's uv, which this shader does not read.
        vk::VertexInputAttributeDescription { location: 1, binding: 0, format: vk::Format::R32G32_SFLOAT, offset: 12 },
    ];
    let attrs = if ludus { &attrs[..] } else { &attrs[..5] };
    let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&bind).vertex_attribute_descriptions(attrs);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp = [vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 }];
    let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: W, height: H } };
    let sc = [area];
    let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vp).scissors(&sc);
    // The viewport is set per draw: its depth range places the wall and
    // the instances (the shader's z is 0).
    let dyn_states = [vk::DynamicState::VIEWPORT];
    let dyn_info = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::GREATER);
    let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::R)];
    let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vps)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .color_blend_state(&cbs)
        .dynamic_state(&dyn_info)
        .layout(layout)
        .render_pass(rp)
        .subpass(0);
    let info = if depth { info.depth_stencil_state(&ds) } else { info };
    let pipe = unsafe { dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map_err(|(_, e)| e)
        .expect("pipeline")[0];
    let pool = unsafe { dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf), None) }
        .expect("pool");
    let cb = unsafe {
        dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))
    }
    .expect("command buffer")[0];
    let fence = unsafe { dev.create_fence(&vk::FenceCreateInfo::default(), None) }.expect("fence");
    let clears_both = [
        vk::ClearValue { color: vk::ClearColorValue { uint32: [CLEAR_ID; 4] } },
        vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 } },
    ];
    let clears = if depth { &clears_both[..] } else { &clears_both[..1] };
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
        image_extent: vk::Extent3D { width: W, height: H, depth: 1 },
    }];

    // What the GPU reads as the rows: `vb` copied here in the same submit,
    // just before the draw.
    let rows_bytes = u64::from(rows) * STRIDE as u64;
    let (rb, rbmem) = buffer(rows_bytes, vk::BufferUsageFlags::TRANSFER_DST);

    // One pass: the rows of `vb` copied to `rb`, then drawn as `draws`
    // draws over equal shares of the instances in `shape` (6: the indexed
    // quad, 3: the triangle, 24: the mesh), then the target read back.
    // Returns the pixels and the rows as the GPU read them.
    // `shape` 37: the cube at vertexOffset 8 (its second copy).
    // GPU time of the last pass's render pass, in ticks.
    let qp = unsafe {
        dev.create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2), None)
    }
    .expect("query pool");
    let tick_ns = f64::from(unsafe { inst.get_physical_device_properties(pd) }.limits.timestamp_period);
    let ticks = std::cell::Cell::new(None::<u64>);
    let draw = |vb: vk::Buffer, draws: u32, shape: u32| -> (Vec<u32>, Vec<u8>) {
        let vertex_offset = if shape == 37 { 8 } else { 0 };
        unsafe {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            dev.cmd_copy_buffer(cb, vb, rb, &[vk::BufferCopy { src_offset: 0, dst_offset: 0, size: rows_bytes }]);
            dev.cmd_reset_query_pool(cb, qp, 0, 2);
            dev.cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, qp, 0);
            dev.cmd_begin_render_pass(
                cb,
                &vk::RenderPassBeginInfo::default().render_pass(rp).framebuffer(fb).render_area(area).clear_values(clears),
                vk::SubpassContents::INLINE,
            );
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            let at = |z: f32| [vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: z, max_depth: z }];
            if depth && ludus {
                dev.cmd_set_viewport(cb, 0, &at(WALL_Z));
                dev.cmd_bind_vertex_buffers(cb, 0, &[kvb, wvb], &[160, 0]);
                dev.cmd_bind_index_buffer(cb, kib, 0, vk::IndexType::UINT32);
                dev.cmd_draw_indexed(cb, 36, 1, 0, 0, 0);
            } else if depth {
                dev.cmd_set_viewport(cb, 0, &at(WALL_Z));
                dev.cmd_bind_vertex_buffers(cb, 0, &[cvb, wvb], &[0, 0]);
                dev.cmd_bind_index_buffer(cb, ib, 0, vk::IndexType::UINT16);
                dev.cmd_draw_indexed(cb, 6, 1, 0, 0, 0);
            }
            dev.cmd_set_viewport(cb, 0, &at(row_z));
            // The triangle's spill would lose to the instances it overlaps
            // at the same depth under GREATER: with depth it is the quad.
            let shape = if depth && shape == 3 { 6 } else { shape };
            let grid_pass = shape == GRID * GRID;
            if grid_pass {
                dev.cmd_bind_vertex_buffers(cb, 0, &[gvb, grvb], &[0, 0]);
                dev.cmd_bind_index_buffer(cb, gib, 0, vk::IndexType::UINT32);
                dev.cmd_draw_indexed(cb, (GRID - 1) * (GRID - 1) * 6, 1, 0, 0, 0);
            }
            // Ludus's mode draws its cube in every pass.
            let shape = if ludus { 36 } else { shape };
            let draws = if grid_pass { 0 } else { draws };
            let corner_vb = match shape { 3 => tvb, 24 => mvb, 36 => kvb, _ => cvb };
            let corner_at = if shape == 36 && vertex_offset == 0 { 160 } else { 0 };
            dev.cmd_bind_vertex_buffers(cb, 0, &[corner_vb, vb], &[corner_at, 0]);
            if shape == 36 {
                dev.cmd_bind_index_buffer(cb, kib, 0, vk::IndexType::UINT32);
            } else {
                dev.cmd_bind_index_buffer(cb, ib, 0, vk::IndexType::UINT16);
            }
            // `draws` past 1000 names the share: 1128 is draws of 128.
            let share = if draws > 1000 { draws - 1000 } else { rows.div_ceil(draws.max(1)) };
            for k in 0..if draws == 0 { 0 } else { rows.div_ceil(share) } {
                let first = k * share;
                let n = share.min(rows.saturating_sub(first));
                if n > 0 && shape == 36 {
                    dev.cmd_draw_indexed(cb, 36, n, 0, vertex_offset, first);
                } else if n > 0 && shape == 6 {
                    dev.cmd_draw_indexed(cb, 6, n, 0, 0, first);
                } else if n > 0 {
                    dev.cmd_draw(cb, shape, n, 0, first);
                }
            }
            dev.cmd_end_render_pass(cb);
            dev.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, qp, 1);
            dev.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ob, &region);
            dev.end_command_buffer(cb).expect("end");
            let cbs = [cb];
            dev.reset_fences(&[fence]).expect("reset fence");
            dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], fence).expect("submit");
            dev.wait_for_fences(&[fence], true, 10_000_000_000).expect("wait");
            let mut t = [0u64; 2];
            ticks.set(
                dev.get_query_pool_results(qp, 0, &mut t, vk::QueryResultFlags::TYPE_64)
                    .ok()
                    .map(|()| t[1].wrapping_sub(t[0])),
            );
            let p = dev.map_memory(omem, 0, out_bytes, vk::MemoryMapFlags::empty()).expect("map out");
            let v = std::slice::from_raw_parts(p.cast::<u32>(), (W * H) as usize).to_vec();
            dev.unmap_memory(omem);
            let p = dev.map_memory(rbmem, 0, rows_bytes, vk::MemoryMapFlags::empty()).expect("map rows");
            let r = std::slice::from_raw_parts(p.cast::<u8>(), rows_bytes as usize).to_vec();
            dev.unmap_memory(rbmem);
            (v, r)
        }
    };

    let mut ids: Vec<u32> = (0..rows).map(|i| 0x1000_0000 | i).collect();
    let all: Vec<u8> = (0..rows).flat_map(|i| row(i, ids[i as usize])).collect();
    // What the host has written into the rows buffer in use.
    let mut host = all.clone();
    let mut failed = 0u32;
    let mut checks = 0u32;
    let (mut grid_failed, mut grid_checks) = (0u32, 0u32);
    // A pass's verdict: its wrong instances, and the rows whose bytes as the
    // GPU copied them differ from what the host wrote.
    let mut report = |what: String, (got, seen): (Vec<u32>, Vec<u8>), ids: &[u32], host: &[u8]| {
        checks += 1;
        let bad = wrong_instances(&got, ids);
        let stale: Vec<u32> = (0..rows)
            .filter(|&i| seen[i as usize * STRIDE..(i as usize + 1) * STRIDE] != host[i as usize * STRIDE..(i as usize + 1) * STRIDE])
            .collect();
        if bad.is_empty() && stale.is_empty() {
            println!("ok: {what}");
        } else {
            failed += 1;
            println!("WRONG: {what}: drawn {}; rows the GPU copied unlike the host's: {}", describe(&bad), describe(&stale));
        }
    };

    // fresh: a new buffer each time, written once before its first draw.
    let mut kept: Option<(vk::Buffer, vk::DeviceMemory)> = None;
    for f in 0..fresh {
        let (vb, vmem) = buffer(all.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC);
        write(vmem, 0, &all);
        // The positive control: `INSTANCE_ROWS_BREAK=n` zeroes row n's
        // second vec4 behind the check's back, which must show as row n.
        host.copy_from_slice(&all);
        if let Some(n) = std::env::var("INSTANCE_ROWS_BREAK").ok().and_then(|v| v.parse::<usize>().ok()) {
            write(vmem, (n * STRIDE + 16) as u64, &[0u8; 16]);
            host[n * STRIDE + 16..n * STRIDE + 32].fill(0);
        }
        let shape = [6, 3, 24][f as usize % 3];
        report(format!("fresh buffer {f}: {rows} instances of {shape} vertices in one draw"), draw(vb, 1, shape), &ids, &host);
        if let Some((b, m)) = kept.replace((vb, vmem)) {
            unsafe {
                dev.destroy_buffer(b, None);
                dev.free_memory(m, None);
            }
        }
    }
    let (vb, vmem) = kept.expect("a buffer");
    // `INSTANCE_ROWS_TIME=n`: the render pass's GPU time over n passes of
    // the one-draw case and of the grid, as a median and range, before the
    // checks.
    let timed = env_or("INSTANCE_ROWS_TIME", 0);
    for (what, shape) in [(format!("{rows} instances of {} in one draw", if ludus { "the cube" } else { "the quad" }), 6), ("the grid".to_string(), GRID * GRID)] {
        if timed == 0 {
            break;
        }
        let mut us: Vec<f64> = (0..timed)
            .filter_map(|_| {
                let _ = draw(vb, 1, shape);
                ticks.get().map(|t| t as f64 * tick_ns / 1000.0)
            })
            .collect();
        us.sort_by(f64::total_cmp);
        match (us.first(), us.get(us.len() / 2), us.last()) {
            (Some(lo), Some(mid), Some(hi)) => println!("time: {what}: median {mid:.1} us, {lo:.1} to {hi:.1} over {} passes", us.len()),
            _ => println!("time: {what}: no timestamps"),
        }
    }
    // The grid: one draw of one instance with heavy vertex sharing; every
    // pixel must hold its id (a corner shaded wrong leaves a hole).
    {
        let (got, _) = draw(vb, 1, GRID * GRID);
        let holes = got.iter().filter(|&&p| p != GRID_ID).count();
        grid_checks += 1;
        if holes == 0 {
            println!("ok: one instance of a {GRID}x{GRID} grid of shared corners covers the target");
        } else {
            grid_failed += 1;
            println!("WRONG: one instance of a {GRID}x{GRID} grid of shared corners leaves {holes} px without its id");
        }
    }
    for shape in [6, 3, 24] {
        report(format!("split: {rows} instances of {shape} vertices in four draws by firstInstance"), draw(vb, 4, shape), &ids, &host);
    }
    if ludus {
        // The reviewer's case: draws of 128 instances (firstInstance 0,
        // 128, 256, ...), and the cube at vertexOffset 8.
        report(format!("{rows} instances of the cube in draws of 128"), draw(vb, 1128, 36), &ids, &host);
        report(format!("{rows} instances of the cube at vertexOffset 8"), draw(vb, 1, 37), &ids, &host);
    }

    // rewrite: one row at a time, then 64 rows in their own maps.
    let mut lcg = 0x1036_5eedu64;
    let mut pick = || {
        lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((lcg >> 33) as u32) % rows
    };
    for k in 0..4 {
        let r = pick();
        ids[r as usize] = 0x2000_0000 | (k << 16) | r;
        let bytes = row(r, ids[r as usize]);
        write(vmem, r as u64 * STRIDE as u64, &bytes);
        host[r as usize * STRIDE..(r as usize + 1) * STRIDE].copy_from_slice(&bytes);
        report(format!("rewrite of row {r} alone (52 bytes at {})", r as usize * STRIDE), draw(vb, 1, 6), &ids, &host);
    }
    for k in 0..64 {
        let r = pick();
        ids[r as usize] = 0x3000_0000 | (k << 16) | r;
        let bytes = row(r, ids[r as usize]);
        write(vmem, r as u64 * STRIDE as u64, &bytes);
        host[r as usize * STRIDE..(r as usize + 1) * STRIDE].copy_from_slice(&bytes);
    }
    report("rewrite of 64 rows, each its own map, then one draw".into(), draw(vb, 1, 6), &ids, &host);
    for shape in [6, 3, 24] {
        report(format!("the same rows drawn again as {shape} vertices, unchanged"), draw(vb, 1, shape), &ids, &host);
    }

    unsafe {
        let _ = dev.device_wait_idle();
        dev.destroy_query_pool(qp, None);
        dev.destroy_fence(fence, None);
        dev.destroy_command_pool(pool, None);
        dev.destroy_pipeline(pipe, None);
        dev.destroy_pipeline_layout(layout, None);
        dev.destroy_shader_module(vs, None);
        dev.destroy_shader_module(fs, None);
        dev.destroy_framebuffer(fb, None);
        dev.destroy_render_pass(rp, None);
        dev.destroy_image_view(view, None);
        dev.destroy_image_view(dview, None);
        dev.destroy_image(dimg, None);
        dev.free_memory(dmem, None);
        dev.destroy_image(img, None);
        dev.free_memory(img_mem, None);
        for (b, m) in [(vb, vmem), (cvb, cmem), (tvb, tmem), (mvb, mmem), (wvb, wmem), (kvb, kmem), (kib, kimem), (gvb, gmem), (gib, gimem), (grvb, grmem), (rb, rbmem), (ib, imem), (ob, omem)] {
            dev.destroy_buffer(b, None);
            dev.free_memory(m, None);
        }
        dev.destroy_device(None);
        inst.destroy_instance(None);
    }
    let (failed, checks) = (failed + grid_failed, checks + grid_checks);
    if failed == 0 {
        println!("PASS: {checks} passes of {rows} instances from a stride-52 instance-rate buffer, every instance's cell holds its row's id");
        0.into()
    } else {
        println!("FAIL: {failed} of {checks} passes have instances that did not see their row");
        1.into()
    }
}
