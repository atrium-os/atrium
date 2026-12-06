//! Timing cases: the desktop shaders at large sizes, run both by our backend
//! (through `amdgpu_runner` with GPU timestamps) and by the system Vulkan
//! driver (`runner/vk_bench.c`, RADV on the R9700) on the same SPIR-V,
//! inputs and buffer placement (CPU-visible VRAM). The inputs are generated
//! on the GPU box by `runner/bench_tool.c`, which mirrors
//! [`crate::cases::desktop`]'s generator, so the script stays small.
//! Correctness at these sizes is checked by comparing the two drivers'
//! outputs; the small sizes are checked against the GIR interpreter by the
//! ordinary cases.

use crate::cases::{CODE_VA, IB_OFFSET};
use atrium_rdna4_cmd::{emit_dispatch, Blob, Dispatch};

/// GPU address of the timestamp buffer (two u64: start, end).
pub const TS_VA: u64 = 0x1_0001_0000;
/// GPU address of the first benchmark data buffer; buffers are 256 MiB apart.
pub const BENCH_VA: u64 = 0x2_0000_0000;
/// GPU address of the scratch ring of spilling benchmarks.
pub const BENCH_SCRATCH_VA: u64 = 0x3_0000_0000;
/// Scratch ring slots per shader engine: every wave per SE the R9700 can hold
/// (16 CUs/SE × 2 SIMDs × 16 waves = 512 per SE -> 2048 total across 4 SEs),
/// so spilling never limits occupancy and never aliases slots. Verified on R9700
/// silicon (w512 = 0/262144 collisions at 4x ring size; >= 1023 collides).
pub const BENCH_SCRATCH_WAVES: u32 = 512;

/// The scratch ring for `dwords` per lane: the dispatch field and its
/// `job.txt` line (4x the ring, as in the oracle cases).
///
/// Diagnosis knobs (bench v7 found spilled shaders wrong on silicon only):
/// `ATRIUM_BENCH_SCRATCH_X` multiplies the per-wave slot (2: as if the
/// card laid scratch out for 64 lanes), `ATRIUM_BENCH_SCRATCH_WAVES` sets
/// COMPUTE_TMPRING_SIZE.WAVES (512 is RADV's per-SE value on the R9700).
fn bench_ring(dwords: u32) -> (Option<atrium_rdna4_cmd::Scratch>, String) {
    if dwords == 0 {
        return (None, String::new());
    }
    let knob = |k: &str, d: u32| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let wave_bytes = atrium_rdna4_cmd::Scratch::wave_bytes(dwords, 32) * knob("ATRIUM_BENCH_SCRATCH_X", 1);
    let s = atrium_rdna4_cmd::Scratch { va: BENCH_SCRATCH_VA, wave_bytes, waves: knob("ATRIUM_BENCH_SCRATCH_WAVES", BENCH_SCRATCH_WAVES) };
    let size = 4 * s.bytes();
    assert!(size < 128 << 20, "scratch ring of {dwords} dwords per lane is too large");
    (Some(s), format!("bo scratch {BENCH_SCRATCH_VA:x} {size} - 0\n"))
}

/// The name suffix for the current compile cap (`""` at 256).
fn cap_suffix() -> String {
    match crate::cases::cap() {
        256 => String::new(),
        c => format!("_v{c}"),
    }
}

/// One benchmark: everything the script needs for both drivers.
#[derive(Debug, Clone)]
pub struct Bench {
    /// Name (`<shader>_<nodes>`).
    pub name: String,
    /// `plain` or `glyph` (input layout for `bench_tool gen`).
    pub kind: &'static str,
    /// Scene nodes.
    pub nodes: u32,
    /// Bytes per instance record.
    pub record: u32,
    /// Code buffer: shader at 0, indirect buffer at [`IB_OFFSET`].
    pub code: Vec<u8>,
    /// SPIR-V for the Vulkan run.
    pub spv: Vec<u8>,
    /// `job.txt` for `amdgpu_runner`.
    pub job: String,
    /// `bench.txt` for `vk_bench`.
    pub vk: String,
    /// Buffer names, in binding order.
    pub buffers: Vec<&'static str>,
    /// Our code size (dwords), VGPRs and SGPRs, for the report.
    pub stats: (usize, u32, u32),
    /// Input files carried in the script (`kind == "files"`): name, bytes.
    pub inputs: Vec<(String, Vec<u8>)>,
    /// Output buffer both drivers must agree on (`kind == "files"`).
    pub compare: Option<&'static str>,
    /// VGPR and SGPR compile caps it was built under (for `compile-time`).
    pub caps: (u32, u32),
}

/// The glyph total `bench_tool gen glyph <nodes>` produces (same generator
/// and draw order as `cases::desktop`).
pub fn glyph_total(nodes: u32) -> u32 {
    let mut r = crate::cases::Rng(0x5eed ^ nodes as u64);
    for _ in 0..4 + 16 * nodes as usize {
        r.next();
    }
    (0..nodes).map(|_| r.next() % 4).sum()
}

fn entry_name(spv: &[u8]) -> String {
    let w: Vec<u32> = spv.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    let mut i = 5;
    while i < w.len() {
        let (len, op) = ((w[i] >> 16) as usize, w[i] & 0xffff);
        if op == 15 {
            let bytes: Vec<u8> = w[i + 3..i + len].iter().flat_map(|x| x.to_le_bytes()).collect();
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            return String::from_utf8_lossy(&bytes[..end]).into_owned();
        }
        i += len.max(1);
    }
    "main".into()
}

/// The benchmark for desktop shader `shader` (path under `bundles/`) at
/// `nodes` scene nodes, submitted `repeat` times per driver. `None` when the
/// SPIR-V is not built.
pub fn desktop(shader: &str, spv_path: &str, nodes: u32, record: u32, repeat: u32) -> Option<Bench> {
    let spv = std::fs::read(format!("{}/../bundles/{spv_path}", env!("CARGO_MANIFEST_DIR"))).ok()?;
    let m = atrium_spv_frontend::translate_with_options(&spv, &atrium_spv_frontend::Options { native_subgroups: true, ..Default::default() }).expect("frontend");
    let mut g = atrium_gir::build::build(&m, 0).expect("gir");
    atrium_gir::passes::optimize(&mut g);
    atrium_gir::verify::verify(&g).expect("verify");
    let bin = crate::cases::compile(&g).expect("rdna4 compile");
    let (ring, ring_line) = bench_ring(bin.scratch_dwords);
    let glyph = spv_path.contains("glyph");
    let n = nodes as u64;
    let max_inst = if glyph { glyph_total(nodes) as u64 } else { n };
    let (names, sizes): (Vec<&'static str>, Vec<u64>) = if glyph {
        (vec!["scene", "glyphs", "instances", "counter"], vec![16 + 64 * n, 48 * max_inst, record as u64 * max_inst, 4])
    } else {
        (vec!["scene", "instances", "counter"], vec![16 + 64 * n, record as u64 * max_inst, 4])
    };
    assert_eq!(bin.abi.buffers.len(), names.len());
    // The R9700 box has no resizable BAR: CPU-visible VRAM is 256 MiB, and
    // buffers beyond it spill (the first glyph_run runs took ~20 ms).
    assert!(sizes.iter().sum::<u64>() < 240 << 20, "{shader} at {nodes} nodes exceeds visible VRAM");
    let va = |i: usize| BENCH_VA + (i as u64) * 0x1000_0000;
    let groups = (nodes + 63) / 64 + 1;

    let mut user = vec![];
    for (set, binding) in &bin.abi.buffers {
        assert_eq!(*set, 0);
        let a = va(*binding as usize);
        user.extend([a as u32, (a >> 32) as u32]);
    }
    let mut ib = Blob::compute();
    ib.acquire_all();
    ib.timestamp(TS_VA);
    emit_dispatch(&mut ib, &Dispatch { shader_va: CODE_VA, vgprs: bin.vgprs, user_sgprs: user, threads: bin.local_size, groups: [groups, 1, 1], wave32: true, wgp_mode: false, lds_bytes: bin.lds_bytes, scratch: ring });
    ib.timestamp(TS_VA + 8);
    ib.pad(8);
    let mut code: Vec<u8> = bin.code.iter().flat_map(|d| d.to_le_bytes()).collect();
    assert!(code.len() <= IB_OFFSET as usize);
    code.resize(IB_OFFSET as usize, 0);
    code.extend(ib.bytes());

    let name = format!("{shader}_{nodes}{}", cap_suffix());
    let input = |b: &str| if b == "scene" || b == "glyphs" { format!("{b}.in") } else { "-".into() };
    let mut job = format!("# atrium-rdna4-oracle bench {name}\nip compute\ntimeout_ms 10000\ndomain vram\nrepeat {repeat}\ntimestamps ts\n");
    job += &format!("bo code {CODE_VA:x} {} code.in 0\nbo ts {TS_VA:x} 4096 - 0\n{ring_line}", 0x2000);
    let mut vk = format!("spv shader.spv\nentry {}\ngroups {groups} 1 1\nrepeat {repeat}\n", entry_name(&spv));
    for (i, b) in names.iter().enumerate() {
        job += &format!("bo {b} {:x} {} {} 1\n", va(i), sizes[i], input(b));
        vk += &format!("buf {i} {} {} {b}\n", sizes[i], input(b));
    }
    job += &format!("ib code {IB_OFFSET} {}\n", ib.dw.len());
    Some(Bench {
        name,
        kind: if glyph { "glyph" } else { "plain" },
        nodes,
        record,
        code,
        spv,
        job,
        vk,
        buffers: names,
        stats: (bin.code.len(), bin.vgprs, bin.sgprs),
        inputs: vec![],
        compare: None,
        caps: (crate::cases::cap(), crate::cases::scap()),
    })
}

/// Every benchmark: the four desktop shaders at a small size (launch cost
/// dominates) and a large one (throughput).
pub fn all() -> Vec<Bench> {
    let mut v = vec![];
    for (nodes, repeat) in [(1u32 << 12, 50u32), (1 << 20, 20)] {
        for (n, p, rec) in crate::cases::DESKTOP {
            v.extend(desktop(n, p, nodes, rec, repeat));
        }
    }
    // glyph_run scaling: 1M took ~20 ms on both drivers, far above its
    // memory traffic; intermediate sizes show where it stops scaling.
    let (n, p, rec) = crate::cases::DESKTOP[3];
    for nodes in [1u32 << 16, 1 << 18] {
        v.extend(desktop(n, p, nodes, rec, 20));
    }
    v.extend(fresco(false, 20));
    v.extend(fresco(true, 20));
    // Spilling: raster at 96 VGPRs (16 waves per SIMD, a few spills) and 64
    // against its unspilled 120 (12 waves); glyph_run and path forced to
    // spill heavily, against their unspilled runs above.
    for cap in [96, 64] {
        v.extend(crate::cases::with_cap(cap, || fresco(true, 20)));
    }
    crate::cases::with_cap(16, || {
        let (n, p, rec) = crate::cases::DESKTOP[3];
        v.extend(desktop(n, p, 1 << 18, rec, 20));
        let (n, p, rec) = crate::cases::DESKTOP[2];
        v.extend(desktop(n, p, 1 << 20, rec, 20));
    });
    v
}

/// The Fresco compute renderer on a 1920x1080 desktop-like scene: bin.comp
/// (`raster == false`) or raster.comp from the reference tile masks. The
/// frame's buffers travel in the script; both drivers must produce the same
/// mask / target.
pub fn fresco(raster: bool, repeat: u32) -> Option<Bench> {
    use fresco_compute::{binding, reference, Frame, BIN_SPV, RASTER_SPV};
    let (w, h, pitch) = (1920u32, 1080u32, 1920u32);
    let f = Frame::pack(&crate::fresco::desktop_scene(), w, h, pitch);
    let mut init = f.buffers();
    if raster {
        init[binding::MASK as usize] = reference::bin(&f).iter().flat_map(|x| x.to_le_bytes()).collect();
    }
    let spv = if raster { RASTER_SPV } else { BIN_SPV };
    let opts = atrium_rdna4::Options { max_vgprs: Some(crate::cases::cap()), ..Default::default() };
    let k = atrium_rdna4::Kernel::from_spirv(spv, &opts).ok()?;
    let (ring, ring_line) = bench_ring(k.bin.scratch_dwords);
    let groups = if raster { f.raster_groups() } else { f.bin_groups() };
    let names = ["frame", "ops", "tex", "texels", "mask", "target", "lut"];
    let sizes: Vec<u64> = (0..binding::COUNT)
        .map(|b| match b as u32 {
            binding::MASK => 4 * f.mask_words() as u64,
            binding::TARGET => 4 * f.target_words() as u64,
            _ => init[b].len() as u64,
        })
        .map(|n| n.max(16))
        .collect();
    assert!(sizes.iter().sum::<u64>() < 240 << 20);
    let va = |i: usize| BENCH_VA + (i as u64) * 0x1000_0000;
    let bind: Vec<((u32, u32), u64)> = k.buffers().iter().map(|&(s, b)| ((s, b), va(b as usize))).collect();
    let mut ib = Blob::compute();
    ib.acquire_all();
    ib.timestamp(TS_VA);
    let mut d = k.dispatch_with(CODE_VA, &bind, None, groups, ring.map(|r| (r.va, r.waves))).ok()?;
    // The ring as bench_ring sized it (its knobs may enlarge the slot).
    d.scratch = ring;
    emit_dispatch(&mut ib, &d);
    ib.timestamp(TS_VA + 8);
    ib.pad(8);
    let mut code = k.code();
    let ib_off = (IB_OFFSET as usize).max(code.len().next_multiple_of(0x1000));
    code.resize(ib_off, 0);
    code.extend(ib.bytes());
    let code_size = code.len().next_multiple_of(0x1000);
    let name = format!("{}{}", if raster { "fresco_raster_1080p" } else { "fresco_bin_1080p" }, cap_suffix());
    let has_input = |b: usize| (b as u32 != binding::TARGET) && (raster || b as u32 != binding::MASK);
    let mut job = format!("# atrium-rdna4-oracle bench {name}\nip compute\ntimeout_ms 10000\ndomain vram\nrepeat {repeat}\ntimestamps ts\n");
    job += &format!("bo code {CODE_VA:x} {code_size} code.in 0\nbo ts {TS_VA:x} 4096 - 0\n{ring_line}");
    let mut vk = format!("spv shader.spv\nentry {}\ngroups {} {} {}\nrepeat {repeat}\n", entry_name(spv), groups[0], groups[1], groups[2]);
    let mut inputs = vec![];
    for (b, n) in names.iter().enumerate() {
        if !k.buffers().contains(&(0, b as u32)) {
            continue;
        }
        let input = if has_input(b) { format!("{n}.in") } else { "-".into() };
        if has_input(b) {
            inputs.push((format!("{n}.in"), init[b].clone()));
        }
        job += &format!("bo {n} {:x} {} {input} 1\n", va(b), sizes[b]);
        vk += &format!("buf {b} {} {input} {n}\n", sizes[b]);
    }
    job += &format!("ib code {ib_off} {}\n", ib.dw.len());
    let stats = (k.bin.code.len(), k.bin.vgprs, k.bin.sgprs);
    Some(Bench {
        name,
        kind: "files",
        nodes: f.ops.len() as u32,
        record: 0,
        code,
        spv: spv.to_vec(),
        job,
        vk,
        buffers: names.to_vec(),
        stats,
        inputs,
        compare: Some(if raster { "target" } else { "mask" }),
        caps: (crate::cases::cap(), crate::cases::scap()),
    })
}

/// Wall time of `repeat` compiles of `spv` (entry 0) from SPIR-V to RDNA4
/// machine code: frontend, GIR build, optimisation, verify and the backend,
/// the same work RADV does in `vkCreateComputePipelines`. One thread, ns
/// per compile, plus the code size of the last one (dwords).
pub fn compile_ns(spv: &[u8], caps: (u32, u32), repeat: u32) -> Result<(Vec<u64>, usize), atrium_rdna4::Error> {
    let opts = atrium_rdna4::Options { max_vgprs: Some(caps.0), max_sgprs: Some(caps.1), ..Default::default() };
    let mut ns = vec![];
    let mut dwords = 0;
    for _ in 0..repeat.max(1) {
        let t = std::time::Instant::now();
        let k = std::hint::black_box(atrium_rdna4::Kernel::from_spirv(std::hint::black_box(spv), &opts)?);
        ns.push(t.elapsed().as_nanos() as u64);
        dwords = k.bin.code.len();
    }
    Ok((ns, dwords))
}

/// Where one compile's time goes, ns per stage: SPIR-V frontend, GIR build,
/// GIR optimisation, GIR verify, RDNA4 backend (the same steps as
/// `Kernel::from_spirv`).
pub fn compile_stages(spv: &[u8], caps: (u32, u32)) -> [u64; 5] {
    let mut t = std::time::Instant::now();
    let mut lap = || {
        let n = t.elapsed().as_nanos() as u64;
        t = std::time::Instant::now();
        n
    };
    let fo = atrium_spv_frontend::Options { native_subgroups: true, ..Default::default() };
    let m = atrium_spv_frontend::translate_with_options(spv, &fo).expect("frontend");
    let a = lap();
    let mut g = atrium_gir::build::build(&m, 0).expect("gir");
    let b = lap();
    atrium_gir::passes::optimize(&mut g);
    let c = lap();
    atrium_gir::verify::verify(&g).expect("verify");
    let d = lap();
    let co = atrium_rdna4_compiler::Options { max_vgprs: caps.0, max_sgprs: caps.1, ..Default::default() };
    std::hint::black_box(atrium_rdna4_compiler::compile_with(&g, &co).expect("backend"));
    [a, b, c, d, lap()]
}
