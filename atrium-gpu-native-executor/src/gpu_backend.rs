//! Genuine FreeBSD `'A'` GPU ABI hardware backend (`atrium-gpu-rs::amd`).
//!
//! Enforces strict GPU W^X: shader binaries (`ExecSlab`, 256B-aligned with a
//! 4 KiB zero prefetch guard, deduplicated by `code_sha256`) and PM4 command
//! buffers (`cmd_bo`) are allocated exclusively via `Vm::alloc_exec`
//! (`BIND_READONLY | BIND_EXEC`). All vertex/index/rows/joints/own/UBO/ring,
//! texture, render target, depth, HTILE, and timestamp BOs are non-executable.
//!
//! Every `unsafe` block carries an explicit `// SAFETY:` comment.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::HashMap;
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use atrium_gpu::amd::{
    Bo, Caps, Gpu, MappedBo, Syncobj, Vm, BO_CPU_ACCESS, BO_EXPORTABLE, BO_VRAM, ENGINE_GFX,
    FEAT_CACHE_ISOLATED, ISA_AMD_RDNA2, ISA_AMD_RDNA4,
};
use atrium_gpu_native_proto::{
    AotArchive, BufferUse, CompiledShader, DrawDesc, GpuParts, GpuTimestampInfo, PassDesc,
    ReadbackMode, ShaderTarget, ShareFormat, ShareTarget, SystemShaderId, TargetBudget,
    ThermalTier, CAP_DYNAMIC_RENDER_SCALE, CAP_EXPORT_SHARE, CAP_SHOW, CAP_TIMESTAMPS, CAP_VISBUF,
    JOINTS_BLOCK, MAX_FRAME_CONSTANTS, MAX_LIGHT_TABLE, OWN_BYTES, TEXTURE_GROUP_LEN,
};
use atrium_rdna4_cmd::descriptors::{
    gfx10_htile_bytes, ImageDescParams, ImageFormat, GFX10_HTILE_ALIGN, GFX10_HTILE_EXPANDED,
};
use atrium_rdna4_cmd::graphics::{
    ColorAttachment, ColorFormat, DepthHtile, DepthStencilFormat, DB_ALIGN_BYTES, RING_ALIGN,
    RING_BYTES,
};

use crate::pm4::{
    build_descriptor_table, build_descriptor_table_with_arrays, build_graphics_pipeline_state,
    build_target_image_descriptor, build_target_sampler_descriptor, colour_target_image_params,
    compute_linear_mip_layout, d32_depth_attachment, depth_clear_op, emit_subpass_pm4,
    emit_timestamp_calibration_pm4, emit_visbuf_compute_pm4, linear_clamp_sampler_params,
    material_sampler_params, nearest_clamp_sampler_params, null_ps_dwords, pack_cs_user_sgprs,
    pack_ps_user_sgprs, pack_vs_user_sgprs, resolve_lean_shown_remapped,
    rgba8_texture_image_params, scatter_rgba8_mips, scene_color_attachments, shadow_image_params,
    storage_image_params, CsUserSgprInputs, DescriptorTableBindings, EncodedDraw, LinearMipLayout,
    PreClearOp, PsUserSgprInputs, SubpassKind, SubpassPm4Spec, VisBufComputePm4Spec,
    VisBufComputeStage, VsUserSgprInputs,
};
use crate::{
    clear_shown_word, load_env_target_budget, push_sample, shown_byte, summarize_percentiles,
    Backend, BackendError, BackendResult, Kept, ReadbackStripe, ResolvedPipeline, ShareExport,
    TimingSnapshot,
};

const EXEC_SLAB_BYTES: u64 = 1024 * 1024;
const EXEC_ALIGN_BYTES: usize = 256;
const EXEC_PREFETCH_GUARD_BYTES: usize = 4096;
const DEFAULT_CMD_BO_BYTES: u64 = 128 * 1024;
const MAX_COMBINED_IB_DWORDS: usize = 262_144; // 1 MiB, well below 20-bit hardware IB count (1M dwords)
const MAX_RECYCLED_TEX_BOS: usize = 4;
const MAX_RECYCLED_TEX_BO_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RECYCLED_TEX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
const UPLOAD_RING_BYTES: u64 = 4 * 1024 * 1024;
const MAX_VIS_DRAWS: usize = 4096;
const VIS_META_BYTES: usize = 256;
const MAX_VIS_BINDLESS_SLOTS: usize = 4096;
const SUBMIT_BUSY_WAIT: Duration = Duration::from_secs(70);
const SUBMIT_BUSY_PAUSE: Duration = Duration::from_millis(500);
const WAIT_TIMEOUT_MS: u32 = 30_000;
const NOMINAL_TIMESTAMP_PERIOD_NS: f32 = 10.0;

/// Mapped GPU BO wrapper ensuring `MappedBo` always drops before its `Bo`.
struct MappedAlloc {
    // Field drop order in Rust is top-to-bottom: `mapped` drops BEFORE `bo`.
    mapped: MappedBo,
    bo: Bo<'static>,
}

impl MappedAlloc {
    fn alloc_rw(vm: &Vm<'static>, size: u64, flags: u32) -> BackendResult<Self> {
        let bo = vm
            .alloc(size, flags)
            .map_err(|e| BackendError::runtime(format!("vm.alloc({size}) failed: {e}")))?;
        let mapped = bo
            .mmap(true)
            .map_err(|e| BackendError::runtime(format!("bo.mmap(rw) failed: {e}")))?;
        Ok(Self { mapped, bo })
    }

    fn alloc_readonly(vm: &Vm<'static>, size: u64, flags: u32) -> BackendResult<Self> {
        let bo = vm
            .alloc_readonly(size, flags)
            .map_err(|e| BackendError::runtime(format!("vm.alloc_readonly({size}) failed: {e}")))?;
        let mapped = bo
            .mmap(true)
            .map_err(|e| BackendError::runtime(format!("bo.mmap(ro) failed: {e}")))?;
        Ok(Self { mapped, bo })
    }

    fn alloc_exec(vm: &Vm<'static>, size: u64, flags: u32) -> BackendResult<Self> {
        let bo = vm
            .alloc_exec(size, flags)
            .map_err(|e| BackendError::runtime(format!("vm.alloc_exec({size}) failed: {e}")))?;
        let mapped = bo
            .mmap(true)
            .map_err(|e| BackendError::runtime(format!("bo.mmap(exec) failed: {e}")))?;
        Ok(Self { mapped, bo })
    }

    fn gpu_va(&self) -> u64 {
        self.bo.gpu_va()
    }

    fn size(&self) -> u64 {
        self.bo.size()
    }
}

/// W^X executable code slab (`BIND_READONLY | BIND_EXEC`).
struct ExecSlab {
    alloc: MappedAlloc,
    cursor: usize,
}

impl ExecSlab {
    fn new(vm: &Vm<'static>, bytes: u64) -> BackendResult<Self> {
        let mut alloc = MappedAlloc::alloc_exec(vm, bytes, BO_VRAM | BO_CPU_ACCESS)?;
        if (alloc.gpu_va() & (EXEC_ALIGN_BYTES as u64 - 1)) != 0 {
            return Err(BackendError::runtime("exec slab GPU VA is not 256B-aligned"));
        }
        alloc.mapped.as_mut_slice().fill(0);
        Ok(Self { alloc, cursor: 0 })
    }

    fn try_alloc(&mut self, code: &[u32]) -> Option<u64> {
        let byte_len = code.len().checked_mul(4)?;
        let padded = byte_len.checked_next_multiple_of(EXEC_ALIGN_BYTES)?;
        let usable = self.alloc.mapped.len().checked_sub(EXEC_PREFETCH_GUARD_BYTES)?;
        let end = self.cursor.checked_add(padded)?;
        if end > usable {
            return None;
        }
        let off = self.cursor;
        let dst = self.alloc.mapped.as_mut_slice().get_mut(off..off + byte_len)?;
        for (i, w) in code.iter().enumerate() {
            dst[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        self.cursor = end;
        self.alloc.gpu_va().checked_add(off as u64)
    }
}

/// Simple per-frame linear bump allocator over a GPU read-only BO.
struct UploadRing {
    alloc: MappedAlloc,
    cursor: usize,
}

impl UploadRing {
    fn new(vm: &Vm<'static>, size: u64) -> BackendResult<Self> {
        let mut alloc = MappedAlloc::alloc_readonly(vm, size, BO_VRAM | BO_CPU_ACCESS)?;
        alloc.mapped.as_mut_slice().fill(0);
        Ok(Self { alloc, cursor: 0 })
    }

    fn reset(&mut self) {
        self.cursor = 0;
    }

    fn write_aligned(&mut self, bytes: &[u8], align: usize) -> BackendResult<u64> {
        let a = align.max(1);
        let off = self
            .cursor
            .checked_next_multiple_of(a)
            .ok_or_else(|| BackendError::runtime("upload ring offset overflow"))?;
        let end = off
            .checked_add(bytes.len())
            .ok_or_else(|| BackendError::runtime("upload ring end overflow"))?;
        if end > self.alloc.mapped.len() {
            return Err(BackendError::runtime("upload ring exhausted for frame"));
        }
        if !bytes.is_empty() {
            self.alloc.mapped.as_mut_slice()[off..end].copy_from_slice(bytes);
        }
        self.cursor = end;
        self.alloc
            .gpu_va()
            .checked_add(off as u64)
            .ok_or_else(|| BackendError::runtime("upload ring VA overflow"))
    }
}

struct GpuBuffer {
    usage: BufferUse,
    total_bytes: usize,
    alloc: MappedAlloc,
}

struct GpuTexture {
    plain: bool,
    width: u32,
    height: u32,
    levels: Vec<(u32, u32)>,
    packed_total: usize,
    packed_staging: Vec<u8>,
    written: usize,
    layout: LinearMipLayout,
    alloc: MappedAlloc,
}

struct GpuDepthTarget {
    side_or_w: u32,
    _z_bo: Bo<'static>,
    z_va: u64,
    z_bytes: u64,
    htile: Option<GpuHtile>,
    drawn: bool,
}

struct GpuHtile {
    _alloc: MappedAlloc,
    va: u64,
    bytes: u64,
}

/// Pre-allocated Step 1.4 VisBuf BOs (zero per-frame allocations).
struct GpuVisBufSurface {
    visbuf: MappedAlloc,
    visbuf_pitch: u32,
    meta: MappedAlloc,
    frame_ubo: MappedAlloc,
    dispatch_args: MappedAlloc,
    tile_lists: MappedAlloc,
    max_tiles: u32,
    bindless_vb: MappedAlloc,
    bindless_ib: MappedAlloc,
    bindless_rows: MappedAlloc,
    bindless_tex: MappedAlloc,
}

/// Pre-uploaded Step 1.4 VisBuf AOT shaders (`SystemShaderId(49..=58)`).
struct VisBufAotShaders {
    vs_plain: (CompiledShader, u64),
    vs_rows: (CompiledShader, u64),
    vs_cut: (CompiledShader, u64),
    vs_cut_rows: (CompiledShader, u64),
    fs_opaque: (CompiledShader, u64),
    fs_cut: (CompiledShader, u64),
    cs_classify: (CompiledShader, u64),
    cs_shade: [(CompiledShader, u64); 3],
}

struct GpuSurface {
    width: u32,
    height: u32,
    render_width: u32,
    render_height: u32,
    colour: MappedAlloc,
    colour_pitch: u32,
    colour_exportable: bool,
    shown: MappedAlloc,
    shown_pitch: u32,
    shown_exportable: bool,
    visibility: MappedAlloc,
    visibility_pitch: u32,
    depth: GpuDepthTarget,
    visbuf: Option<GpuVisBufSurface>,
}

struct GpuPipeline {
    resolved: ResolvedPipeline,
    vs_va: u64,
    ps_va: u64,
    made: [bool; 3],
}

struct CachedSubpassPipeline {
    vs_abi: atrium_gpu_native_proto::ShaderAbi,
    fs_abi: Option<atrium_gpu_native_proto::ShaderAbi>,
    template: atrium_rdna4_cmd::graphics::GraphicsPipelineState,
}

/// Per-subpass encode cache avoiding repeated shader-binary clones, static
/// pipeline-state rebuilds, and duplicate descriptor-table ring uploads.
#[derive(Default)]
struct SubpassEncodeCache {
    desc_vas: HashMap<(u32, bool, Option<u32>, Option<u32>, Option<u32>), u64>,
    pipelines: HashMap<u32, CachedSubpassPipeline>,
}

/// Hardware `'A'` ABI backend for FreeBSD.
pub struct GpuBackend {
    // Dropped first (explicitly cleared in Drop before sync/vm/gpu):
    surface: Option<GpuSurface>,
    buffers: HashMap<u32, GpuBuffer>,
    textures: HashMap<u32, GpuTexture>,
    recycled_tex_bos: Vec<(u64, MappedAlloc)>,
    groups: HashMap<u32, [Option<u32>; TEXTURE_GROUP_LEN]>,
    shadows: HashMap<u32, GpuDepthTarget>,
    pipelines: HashMap<u32, GpuPipeline>,
    white_tex: Option<GpuTexture>,
    rings_bo: Option<Bo<'static>>,
    rings_va: u64,
    cmd_bo: Option<MappedAlloc>,
    ts_bo: Option<MappedAlloc>,
    frame_ubo: Option<MappedAlloc>,
    lamps_ubo: Option<MappedAlloc>,
    push_ring: Option<UploadRing>,
    desc_ring: Option<UploadRing>,
    vb_table_ring: Option<UploadRing>,
    active_exec_slab: Option<ExecSlab>,
    retired_exec_slabs: Vec<ExecSlab>,
    dedicated_exec_bos: Vec<MappedAlloc>,
    code_va_cache: HashMap<[u8; 32], u64>,
    null_ps_va: u64,
    visbuf_aot: Option<VisBufAotShaders>,
    // Synchronization & VM dropped after all BOs/MappedBos:
    sync: Option<Syncobj<'static>>,
    vm: Option<Vm<'static>>,
    // Owned raw pointer to heap-allocated `Gpu` freed strictly last in `Drop`.
    // Using `*mut Gpu` (via `Box::into_raw`) avoids `Box<T>` `noalias`/uniqueness
    // invalidation when moving `GpuBackend` or taking `&mut self` while `Vm`,
    // `Syncobj`, and `Bo` hold shared `&'static Gpu` references to this allocation.
    gpu: *mut Gpu,
    // Plain state (no GPU handles):
    target: ShaderTarget,
    adapter_name: String,
    use_htile: bool,
    next_fence: u64,
    eop_barrier_seq: u32,
    device_lost: bool,
    readback: ReadbackMode,
    read_as: Option<ReadbackMode>,
    visbuf_enabled: bool,
    shown_written: bool,
    pipelines_made: u64,
    timing_enabled: bool,
    cpu_parts: [Vec<u64>; 4],
    gpu_parts: [Vec<u64>; 4],
    timestamp_info: GpuTimestampInfo,
    last_scene_us: Option<u64>,
    target_budget: TargetBudget,
    telemetry_cache: std::sync::Mutex<Option<(Instant, ThermalTier)>>,
}

impl Drop for GpuBackend {
    fn drop(&mut self) {
        // Explicit reverse-dependency teardown:
        // 1. Drop all MappedBos and Bos (surface, resources, rings, slabs, cmd, ts).
        self.surface = None;
        self.buffers.clear();
        self.textures.clear();
        self.recycled_tex_bos.clear();
        self.groups.clear();
        self.shadows.clear();
        self.pipelines.clear();
        self.white_tex = None;
        self.rings_bo = None;
        self.cmd_bo = None;
        self.ts_bo = None;
        self.frame_ubo = None;
        self.lamps_ubo = None;
        self.push_ring = None;
        self.desc_ring = None;
        self.vb_table_ring = None;
        self.active_exec_slab = None;
        self.retired_exec_slabs.clear();
        self.dedicated_exec_bos.clear();
        // 2. Drop Syncobj and Vm while `self.gpu` is still live at its heap address.
        self.sync = None;
        self.vm = None;
        // 3. Free the heap-allocated `Gpu` strictly AFTER every `MappedBo`, `Bo`,
        //    `Syncobj`, and `Vm` referencing it has been dropped above.
        if !self.gpu.is_null() {
            let ptr = self.gpu;
            self.gpu = std::ptr::null_mut();
            // SAFETY: `ptr` was allocated via `Box::into_raw` in `from_owned_fd`
            // and no live `&'static Gpu` reference remains after steps 1-2 above.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }
}

impl GpuBackend {
    /// Initialize the FreeBSD `'A'` ABI hardware backend from a minted device fd.
    ///
    /// Must be called **before** `enter_capsicum()` so capabilities and initial
    /// rings/slabs are ready and optional `ATRIUM_GPU_TIMESTAMP_PERIOD_NS` env
    /// override is read cleanly.
    pub fn from_owned_fd(fd: OwnedFd, expected_target: Option<ShaderTarget>) -> BackendResult<Self> {
        /// RAII guard that frees the raw `Gpu` pointer if `from_owned_fd` exits
        /// early with `Err`, running strictly AFTER all later locals (`vm`, `sync`,
        /// BOs) are dropped in reverse declaration order.
        struct RawGpuGuard(*mut Gpu);
        impl Drop for RawGpuGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` came from `Box::into_raw` in `from_owned_fd`
                    // and every local holding a `&'static Gpu` derived from it was
                    // declared after `gpu_guard` and has already dropped.
                    unsafe {
                        drop(Box::from_raw(self.0));
                    }
                }
            }
        }

        let mut gpu_guard = RawGpuGuard(Box::into_raw(Box::new(Gpu::from_owned_fd(fd))));
        // SAFETY: `gpu_guard.0` points to the live heap-allocated `Gpu` and
        // remains valid and immutable until either `gpu_guard` drops on error
        // (after all later locals drop) or `GpuBackend::drop` frees `self.gpu`
        // after all `MappedBo`/`Bo`/`Syncobj`/`Vm` fields drop. Owning it via
        // `*mut Gpu` prevents `Box<T>` `noalias` invalidation.
        let gpu_ref: &'static Gpu = unsafe { &*(gpu_guard.0 as *const Gpu) };
        let caps: Caps = gpu_ref
            .caps_v3()
            .map_err(|e| BackendError::runtime(format!("gpu.caps_v3() failed: {e}")))?;
        if caps.va_size == 0 {
            return Err(BackendError::runtime("gpu.caps() reported va_size == 0"));
        }

        let target = match caps.isa_family {
            ISA_AMD_RDNA4 => ShaderTarget::Gfx12,
            ISA_AMD_RDNA2 => ShaderTarget::Gfx1036,
            other => {
                return Err(BackendError::unsupported(format!(
                    "unsupported GPU isa_family {} ({})",
                    other, caps.isa_name
                )));
            }
        };
        if let Some(exp) = expected_target {
            if exp != target {
                return Err(BackendError::invalid(format!(
                    "CLI --target {:?} disagrees with hardware GPU target {:?}",
                    exp, target
                )));
            }
        }

        let use_htile = target.is_gfx10() && (caps.features & FEAT_CACHE_ISOLATED) != 0;
        let adapter_name = if caps.isa_name.is_empty() {
            format!("atrium-native-{:?}", target)
        } else {
            format!("atrium-native-{}", caps.isa_name)
        };

        let period_ns = std::env::var("ATRIUM_GPU_TIMESTAMP_PERIOD_NS")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| {
                caps.clock_info
                    .filter(|c| c.timestamp_hz > 0)
                    .map(|c| (1_000_000_000.0f64 / c.timestamp_hz as f64) as f32)
                    .filter(|v| v.is_finite() && *v > 0.0)
            })
            .unwrap_or(NOMINAL_TIMESTAMP_PERIOD_NS);
        let timestamp_valid_bits = caps
            .clock_info
            .map(|c| c.timestamp_valid_bits)
            .filter(|&b| b > 0 && b <= 64)
            .unwrap_or(64);

        let vm = gpu_ref
            .create_vm()
            .map_err(|e| BackendError::runtime(format!("gpu.create_vm() failed: {e}")))?;
        let sync = gpu_ref
            .create_syncobj()
            .map_err(|e| BackendError::runtime(format!("gpu.create_syncobj() failed: {e}")))?;

        // Allocate 16 MiB ring buffer aligned up to RING_ALIGN (64 KiB) on both GFX12 & GFX10.3.
        let rings_bo = vm
            .alloc(RING_BYTES + RING_ALIGN, BO_VRAM)
            .map_err(|e| BackendError::runtime(format!("rings BO alloc failed: {e}")))?;
        let rings_va = align_up_u64(rings_bo.gpu_va(), RING_ALIGN)?;

        // W^X command buffer (BIND_READONLY | BIND_EXEC).
        let cmd_bo = MappedAlloc::alloc_exec(&vm, DEFAULT_CMD_BO_BYTES, BO_VRAM | BO_CPU_ACCESS)?;

        // Timestamp page (non-exec).
        let mut ts_bo = MappedAlloc::alloc_rw(&vm, 4096, BO_VRAM | BO_CPU_ACCESS)?;
        ts_bo.mapped.as_mut_slice().fill(0);

        // Per-frame read-only UBOs and upload rings.
        let mut frame_ubo = MappedAlloc::alloc_readonly(
            &vm,
            MAX_FRAME_CONSTANTS.next_multiple_of(4096) as u64,
            BO_VRAM | BO_CPU_ACCESS,
        )?;
        frame_ubo.mapped.as_mut_slice().fill(0);
        let mut lamps_ubo = MappedAlloc::alloc_readonly(
            &vm,
            MAX_LIGHT_TABLE.next_multiple_of(4096) as u64,
            BO_VRAM | BO_CPU_ACCESS,
        )?;
        lamps_ubo.mapped.as_mut_slice().fill(0);

        let push_ring = UploadRing::new(&vm, UPLOAD_RING_BYTES)?;
        let desc_ring = UploadRing::new(&vm, UPLOAD_RING_BYTES)?;
        let vb_table_ring = UploadRing::new(&vm, 256 * 1024)?;

        // W^X shader exec slab + built-in Null PS.
        let mut active_exec_slab = ExecSlab::new(&vm, EXEC_SLAB_BYTES)?;
        let null_ps_va = active_exec_slab
            .try_alloc(null_ps_dwords(target))
            .ok_or_else(|| BackendError::runtime("failed to allocate built-in Null PS in slab"))?;

        // 1x1 opaque white fallback texture.
        let white_layout = compute_linear_mip_layout(1, 1, 4, 1, target.is_gfx10())
            .map_err(BackendError::runtime)?;
        let mut white_alloc = MappedAlloc::alloc_readonly(
            &vm,
            white_layout.total_bytes.next_multiple_of(4096),
            BO_VRAM | BO_CPU_ACCESS,
        )?;
        let white_packed = vec![255u8, 255, 255, 255];
        scatter_rgba8_mips(
            &white_packed,
            &[(1, 1)],
            &white_layout,
            white_alloc.mapped.as_mut_slice(),
        )
        .map_err(BackendError::runtime)?;
        let white_tex = GpuTexture {
            plain: true,
            width: 1,
            height: 1,
            levels: vec![(1, 1)],
            packed_total: 4,
            packed_staging: Vec::new(),
            written: 4,
            layout: white_layout,
            alloc: white_alloc,
        };

        let gpu_ptr = gpu_guard.0;
        gpu_guard.0 = std::ptr::null_mut();

        Ok(Self {
            surface: None,
            buffers: HashMap::new(),
            textures: HashMap::new(),
            recycled_tex_bos: Vec::new(),
            groups: HashMap::new(),
            shadows: HashMap::new(),
            pipelines: HashMap::new(),
            white_tex: Some(white_tex),
            rings_bo: Some(rings_bo),
            rings_va,
            cmd_bo: Some(cmd_bo),
            ts_bo: Some(ts_bo),
            frame_ubo: Some(frame_ubo),
            lamps_ubo: Some(lamps_ubo),
            push_ring: Some(push_ring),
            desc_ring: Some(desc_ring),
            vb_table_ring: Some(vb_table_ring),
            active_exec_slab: Some(active_exec_slab),
            retired_exec_slabs: Vec::new(),
            dedicated_exec_bos: Vec::new(),
            code_va_cache: HashMap::new(),
            null_ps_va,
            visbuf_aot: None,
            sync: Some(sync),
            vm: Some(vm),
            gpu: gpu_ptr,
            target,
            adapter_name,
            use_htile,
            next_fence: 0,
            eop_barrier_seq: 0,
            device_lost: false,
            readback: ReadbackMode::Check,
            read_as: None,
            visbuf_enabled: false,
            shown_written: false,
            pipelines_made: 0,
            timing_enabled: false,
            cpu_parts: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            gpu_parts: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            timestamp_info: GpuTimestampInfo {
                valid_bits: timestamp_valid_bits,
                period_ns,
                calibration_ratio: None,
            },
            last_scene_us: None,
            target_budget: load_env_target_budget(),
            telemetry_cache: std::sync::Mutex::new(None),
        })
    }

    /// Clear per-session GPU resources between sequential `--backend gpu --listen`
    /// harness connections while keeping the minted device, VM, queue, and exec slabs.
    pub fn reset_session(&mut self) {
        self.surface = None;
        self.buffers.clear();
        self.textures.clear();
        self.recycled_tex_bos.clear();
        self.groups.clear();
        self.shadows.clear();
        self.pipelines.clear();
        self.readback = ReadbackMode::Check;
        self.read_as = None;
        self.visbuf_enabled = false;
        self.shown_written = false;
        self.pipelines_made = 0;
        self.timing_enabled = false;
        self.cpu_parts = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        self.gpu_parts = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        self.last_scene_us = None;
    }

    /// Pre-upload Step 1.4 VisBuf AOT shaders (`SystemShaderId(49..=58)`) into the
    /// W^X exec slab if present in `aot`. Archives without entries `49..=58` leave
    /// VisBuf disabled (`CAP_VISBUF` omitted) without failing startup.
    pub fn load_visbuf_aot(&mut self, aot: &AotArchive) -> BackendResult<bool> {
        if aot.target != self.target {
            return Ok(false);
        }
        let mut shaders = Vec::with_capacity(10);
        for id in 49..=58u16 {
            let Some(entry) = aot.get_by_id(SystemShaderId(id)) else {
                return Ok(false);
            };
            shaders.push(entry.shader.clone());
        }
        let mut uploaded = Vec::with_capacity(10);
        for sh in shaders {
            let va = self.alloc_exec_code(sh.manifest.code_sha256, &sh.code)?;
            uploaded.push((sh, va));
        }
        let mut it = uploaded.into_iter();
        self.visbuf_aot = Some(VisBufAotShaders {
            vs_plain: it.next().ok_or_else(|| BackendError::runtime("missing vis.vert"))?,
            vs_rows: it.next().ok_or_else(|| BackendError::runtime("missing vis.rows.vert"))?,
            vs_cut: it.next().ok_or_else(|| BackendError::runtime("missing vis.cut.vert"))?,
            vs_cut_rows: it
                .next()
                .ok_or_else(|| BackendError::runtime("missing vis.cut.rows.vert"))?,
            fs_opaque: it.next().ok_or_else(|| BackendError::runtime("missing vis.frag"))?,
            fs_cut: it.next().ok_or_else(|| BackendError::runtime("missing vis.cut.frag"))?,
            cs_classify: it
                .next()
                .ok_or_else(|| BackendError::runtime("missing vis_classify.comp"))?,
            cs_shade: [
                it.next()
                    .ok_or_else(|| BackendError::runtime("missing vis_shade.plain.comp"))?,
                it.next()
                    .ok_or_else(|| BackendError::runtime("missing vis_shade.bare.comp"))?,
                it.next()
                    .ok_or_else(|| BackendError::runtime("missing vis_shade.finish.comp"))?,
            ],
        });
        Ok(true)
    }

    /// Apply the broker-supplied initial §5 [`TargetBudget`] from the sealed
    /// startup memfd (overriding process environment defaults; live ABI v3
    /// telemetry still refreshes `thermal_tier` on `GetTargetBudget`).
    pub fn set_target_budget(&mut self, budget: TargetBudget) {
        self.target_budget = budget;
    }

    /// Return the underlying GPU device fd for `enter_capsicum`.
    pub fn device_fd(&self) -> RawFd {
        // SAFETY: `self.gpu` is non-null and points to the live heap-allocated
        // `Gpu` for the entire lifetime of `GpuBackend`.
        unsafe { (*self.gpu).as_raw_fd() }
    }

    fn vm(&self) -> BackendResult<&Vm<'static>> {
        self.vm
            .as_ref()
            .ok_or_else(|| BackendError::runtime("GPU VM is unavailable"))
    }

    fn alloc_depth_target(&self, width: u32, height: u32) -> BackendResult<GpuDepthTarget> {
        let vm = self.vm()?;
        let z_bytes = DepthStencilFormat::D32Sfloat
            .sw_64kb_2d_z_bytes(width, height)
            .ok_or_else(|| BackendError::runtime("depth target size overflow"))?;
        let z_bo = vm
            .alloc(z_bytes + DB_ALIGN_BYTES, BO_VRAM)
            .map_err(|e| BackendError::runtime(format!("depth BO alloc failed: {e}")))?;
        let z_va = align_up_u64(z_bo.gpu_va(), DB_ALIGN_BYTES)?;

        let htile = if self.use_htile {
            let hbytes = gfx10_htile_bytes(width, height);
            let mut alloc = MappedAlloc::alloc_rw(
                vm,
                (hbytes + GFX10_HTILE_ALIGN).next_multiple_of(4096),
                BO_VRAM | BO_CPU_ACCESS,
            )?;
            let va = align_up_u64(alloc.gpu_va(), GFX10_HTILE_ALIGN)?;
            let off = (va - alloc.gpu_va()) as usize;
            let slice = alloc.mapped.as_mut_slice();
            let end = off
                .checked_add(hbytes as usize)
                .ok_or_else(|| BackendError::runtime("HTILE init overflow"))?;
            if let Some(region) = slice.get_mut(off..end) {
                for chunk in region.as_chunks_mut::<4>().0 {
                    *chunk = GFX10_HTILE_EXPANDED.to_le_bytes();
                }
            }
            Some(GpuHtile {
                _alloc: alloc,
                va,
                bytes: hbytes,
            })
        } else {
            None
        };

        Ok(GpuDepthTarget {
            side_or_w: width,
            _z_bo: z_bo,
            z_va,
            z_bytes,
            htile,
            drawn: false,
        })
    }

    fn alloc_exec_code(&mut self, code_sha256: [u8; 32], code: &[u32]) -> BackendResult<u64> {
        if let Some(&va) = self.code_va_cache.get(&code_sha256) {
            return Ok(va);
        }
        if let Some(slab) = self.active_exec_slab.as_mut() {
            if let Some(va) = slab.try_alloc(code) {
                self.code_va_cache.insert(code_sha256, va);
                return Ok(va);
            }
        }
        let byte_len = code
            .len()
            .checked_mul(4)
            .ok_or_else(|| BackendError::runtime("shader code byte length overflow"))?;
        if byte_len + EXEC_PREFETCH_GUARD_BYTES <= EXEC_SLAB_BYTES as usize {
            let mut slab = ExecSlab::new(self.vm()?, EXEC_SLAB_BYTES)?;
            let va = slab
                .try_alloc(code)
                .ok_or_else(|| BackendError::runtime("shader binary did not fit fresh exec slab"))?;
            if let Some(old) = self.active_exec_slab.replace(slab) {
                self.retired_exec_slabs.push(old);
            }
            self.code_va_cache.insert(code_sha256, va);
            Ok(va)
        } else {
            let alloc_len = (byte_len + EXEC_PREFETCH_GUARD_BYTES).next_multiple_of(4096) as u64;
            let mut alloc = MappedAlloc::alloc_exec(self.vm()?, alloc_len, BO_VRAM | BO_CPU_ACCESS)?;
            if (alloc.gpu_va() & (EXEC_ALIGN_BYTES as u64 - 1)) != 0 {
                return Err(BackendError::runtime("dedicated shader BO not 256B-aligned"));
            }
            let slice = alloc.mapped.as_mut_slice();
            slice.fill(0);
            for (i, w) in code.iter().enumerate() {
                slice[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
            }
            let va = alloc.gpu_va();
            self.dedicated_exec_bos.push(alloc);
            self.code_va_cache.insert(code_sha256, va);
            Ok(va)
        }
    }

    fn ensure_cmd_bo(&mut self, bytes_needed: usize) -> BackendResult<()> {
        let cur = self.cmd_bo.as_ref().map_or(0, |c| c.mapped.len());
        if bytes_needed <= cur {
            return Ok(());
        }
        let want = (bytes_needed.next_multiple_of(4096) as u64).max(DEFAULT_CMD_BO_BYTES);
        let vm = self.vm()?;
        let fresh = MappedAlloc::alloc_exec(vm, want, BO_VRAM | BO_CPU_ACCESS)?;
        self.cmd_bo = Some(fresh);
        Ok(())
    }

    fn submit_ib(&mut self, dwords: &[u32]) -> BackendResult<()> {
        if self.device_lost {
            return Err(BackendError::runtime(
                "GPU device is lost after a prior submission timeout/failure",
            ));
        }
        if dwords.is_empty() {
            return Err(BackendError::runtime("refusing to submit empty PM4 IB"));
        }
        let byte_len = dwords
            .len()
            .checked_mul(4)
            .ok_or_else(|| BackendError::runtime("PM4 IB byte length overflow"))?;
        self.ensure_cmd_bo(byte_len)?;

        let cmd = self
            .cmd_bo
            .as_mut()
            .ok_or_else(|| BackendError::runtime("cmd_bo missing"))?;
        let dst = cmd.mapped.as_mut_slice();
        for (chunk, &w) in dst[..byte_len].as_chunks_mut::<4>().0.iter_mut().zip(dwords) {
            *chunk = w.to_le_bytes();
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);

        self.next_fence = self.next_fence.wrapping_add(1).max(1);
        let fence_val = self.next_fence;
        let n_dwords = u32::try_from(dwords.len())
            .map_err(|_| BackendError::runtime("PM4 IB dword count overflow"))?;

        let vm = self
            .vm
            .as_ref()
            .ok_or_else(|| BackendError::runtime("GPU VM missing"))?;
        let sync = self
            .sync
            .as_ref()
            .ok_or_else(|| BackendError::runtime("GPU Syncobj missing"))?;
        let cmd_bo = &self
            .cmd_bo
            .as_ref()
            .ok_or_else(|| BackendError::runtime("cmd_bo missing"))?
            .bo;

        let started = Instant::now();
        loop {
            match vm.submit_multi(
                cmd_bo,
                n_dwords,
                ENGINE_GFX,
                true,
                &[],
                &[(sync, fence_val)],
                0,
            ) {
                Ok(_) => break,
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    if started.elapsed() >= SUBMIT_BUSY_WAIT {
                        self.device_lost = true;
                        return Err(BackendError::runtime(
                            "GPU queue remained EBUSY past 70s reset cooldown",
                        ));
                    }
                    std::thread::sleep(SUBMIT_BUSY_PAUSE);
                }
                Err(e) if e.raw_os_error() == Some(libc::EUSERS) => {
                    return Err(BackendError::runtime(
                        "another client holds this GPU's graphics queue (EUSERS)",
                    ));
                }
                Err(e) => {
                    self.device_lost = true;
                    return Err(BackendError::runtime(format!("submit_multi failed: {e}")));
                }
            }
        }

        if let Err(e) = sync.wait(fence_val, WAIT_TIMEOUT_MS) {
            self.device_lost = true;
            return Err(BackendError::runtime(format!("syncobj.wait failed: {e}")));
        }
        Ok(())
    }

    fn ts_slot_va(&self, slot: usize) -> BackendResult<u64> {
        let ts = self
            .ts_bo
            .as_ref()
            .ok_or_else(|| BackendError::runtime("timestamp BO missing"))?;
        ts.gpu_va()
            .checked_add((slot * 8) as u64)
            .ok_or_else(|| BackendError::runtime("timestamp VA overflow"))
    }

    fn read_ts_slot(&self, slot: usize) -> BackendResult<u64> {
        let ts = self
            .ts_bo
            .as_ref()
            .ok_or_else(|| BackendError::runtime("timestamp BO missing"))?;
        let off = slot * 8;
        let bytes: [u8; 8] = ts
            .mapped
            .as_slice()
            .get(off..off + 8)
            .ok_or_else(|| BackendError::runtime("timestamp slot out of bounds"))?
            .try_into()
            .map_err(|_| BackendError::runtime("timestamp slice conversion failed"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn record_gpu_pass_us(&mut self, part_idx: usize, start_slot: usize, end_slot: usize) {
        if !self.timing_enabled {
            return;
        }
        if let (Ok(s), Ok(e)) = (self.read_ts_slot(start_slot), self.read_ts_slot(end_slot)) {
            let delta = e.wrapping_sub(s);
            let us = ((delta as f64) * (self.timestamp_info.period_ns as f64) / 1000.0).round()
                as u64;
            push_sample(&mut self.gpu_parts[part_idx], us);
        }
    }

    fn append_eop_barrier(&mut self, dst: &mut Vec<u32>) -> BackendResult<()> {
        // Monotonic non-zero sequence value on ts_bo slot 9 (zero-initialized
        // on open; never reset across sessions so EQUAL polling cannot spuriously
        // match a prior barrier's value even across wrap-around).
        self.eop_barrier_seq = self.eop_barrier_seq.wrapping_add(1);
        if self.eop_barrier_seq == 0 {
            self.eop_barrier_seq = 1;
        }
        let seq = self.eop_barrier_seq;
        let scratch_va = self.ts_slot_va(9)?;
        let mut barrier = atrium_rdna4_cmd::Blob::default();
        barrier
            .eop_flush_and_wait(scratch_va, seq)
            .map_err(BackendError::runtime)?;
        barrier.pad(8);
        dst.extend_from_slice(&barrier.dw);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_show_subpass(
        &mut self,
        pass: &PassDesc,
        show_draw: &DrawDesc,
        kept: Kept,
        w: u32,
        h: u32,
        shown_va: u64,
        shown_pitch: u32,
    ) -> BackendResult<(Vec<u32>, u64)> {
        let copy_start = Instant::now();
        let pid = show_draw
            .pipeline
            .ok_or_else(|| BackendError::invalid("show draw missing pipeline"))?;
        let mut show_cache = SubpassEncodeCache::default();
        let encoded = self.encode_draw(
            pass,
            show_draw,
            pid,
            SubpassKind::Show,
            kept,
            &mut show_cache,
        )?;
        let timestamps = if self.timing_enabled {
            Some((self.ts_slot_va(6)?, self.ts_slot_va(7)?))
        } else {
            None
        };
        let show_att = ColorAttachment {
            va: shown_va,
            width: w,
            height: h,
            pitch_bytes: shown_pitch,
            format: ColorFormat::Rgba8Unorm,
            sample_count: 1,
            tiled_64kb: false,
            dcc: false,
            mip_level: 0,
            mip_levels: 1,
            layer: 0,
            layers: 1,
        };
        let show_dw = emit_subpass_pm4(&SubpassPm4Spec {
            target: self.target,
            rings_va: self.rings_va,
            width: w,
            height: h,
            viewport: None,
            color_attachments: vec![show_att],
            depth_stencil: None,
            depth_htile: None,
            pre_clears: Vec::new(),
            timestamps,
            draws: vec![encoded],
        })
        .map_err(BackendError::runtime)?;
        Ok((show_dw, copy_start.elapsed().as_micros() as u64))
    }

    fn realize_pipeline(&mut self, pid: u32, kept: Kept) -> BackendResult<()> {
        let p = self
            .pipelines
            .get_mut(&pid)
            .ok_or_else(|| BackendError::invalid("unknown pipeline id"))?;
        let d = &p.resolved.desc;
        let is_shadow = !d.depth_only && (d.fragment.is_none() || d.cut);
        let slot = if is_shadow || d.depth_only || d.show || d.blend.is_some() {
            0
        } else {
            kept as usize
        };
        if !p.made[slot] {
            p.made[slot] = true;
            self.pipelines_made = self.pipelines_made.saturating_add(1);
        }
        Ok(())
    }

    fn resolve_texture_image_desc(
        &self,
        tex: &GpuTexture,
    ) -> Result<[u32; 8], &'static str> {
        let params = rgba8_texture_image_params(
            tex.alloc.gpu_va(),
            tex.width,
            tex.height,
            tex.levels.len() as u32,
            tex.plain,
            tex.layout.total_bytes,
        );
        build_target_image_descriptor(self.target, &params)
    }

    fn resolve_shadow_image_desc(
        &self,
        shadow: &GpuDepthTarget,
    ) -> Result<[u32; 8], &'static str> {
        let htile_va = if self.target.is_gfx10() {
            shadow.htile.as_ref().map(|h| h.va)
        } else {
            None
        };
        let params: ImageDescParams =
            shadow_image_params(shadow.z_va, shadow.side_or_w, shadow.z_bytes, htile_va);
        build_target_image_descriptor(self.target, &params)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_draw(
        &mut self,
        pass: &PassDesc,
        draw: &atrium_gpu_native_proto::DrawDesc,
        pid: u32,
        subpass: SubpassKind,
        kept: Kept,
        cache: &mut SubpassEncodeCache,
    ) -> BackendResult<EncodedDraw> {
        if !cache.pipelines.contains_key(&pid) {
            self.realize_pipeline(pid, kept)?;
            let pipe = self
                .pipelines
                .get(&pid)
                .ok_or_else(|| BackendError::invalid("unknown draw pipeline id"))?;
            let template = build_graphics_pipeline_state(
                self.target,
                subpass,
                &pipe.resolved.desc,
                &pipe.resolved.vertex,
                pipe.resolved.fragment.as_ref(),
                pipe.vs_va,
                pipe.ps_va,
                Vec::new(),
                Vec::new(),
            )
            .map_err(BackendError::runtime)?;
            cache.pipelines.insert(
                pid,
                CachedSubpassPipeline {
                    vs_abi: pipe.resolved.vertex.manifest.abi.clone(),
                    fs_abi: pipe.resolved.fragment.as_ref().map(|f| f.manifest.abi.clone()),
                    template,
                },
            );
        }

        let vb = self
            .buffers
            .get(&draw.vertices)
            .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?;
        let vb0_va = vb.alloc.gpu_va();
        let vb0_size = vb.total_bytes as u32;

        let ib = self
            .buffers
            .get(&draw.indices)
            .ok_or_else(|| BackendError::invalid("unknown index buffer"))?;
        let index_va = ib.alloc.gpu_va();
        let max_index_count = (ib.total_bytes / 4) as u32;

        let (instance_count, first_instance, vb1_info) = if let Some(rows) = draw.rows {
            let rb = self
                .buffers
                .get(&rows.buffer)
                .ok_or_else(|| BackendError::invalid("unknown rows buffer"))?;
            (rows.count, rows.first, Some((rb.alloc.gpu_va(), rb.total_bytes as u32)))
        } else {
            (1u32, 0u32, None)
        };

        let cached = cache
            .pipelines
            .get(&pid)
            .ok_or_else(|| BackendError::runtime("cached subpass pipeline missing"))?;
        let need_push =
            !draw.constants.is_empty() && (cached.vs_abi.push || cached.fs_abi.as_ref().is_some_and(|a| a.push));

        // Upload push constants if needed.
        let push_va = if need_push {
            let ring = self
                .push_ring
                .as_mut()
                .ok_or_else(|| BackendError::runtime("push_ring missing"))?;
            ring.write_aligned(&draw.constants, 16)?
        } else {
            0
        };

        // Resolve vertex buffer pointer / vertex buffer table.
        let vbindings = cached.vs_abi.vertex_bindings();
        let vertex_ptr_va = if vbindings.is_empty() {
            0
        } else if vbindings.len() == 1 && !cached.vs_abi.vertex_buffer_sizes {
            vb0_va
        } else {
            let mut tbl = Vec::with_capacity(vbindings.len() * 16);
            for &b in &vbindings {
                let (va, sz) = match b {
                    0 => (vb0_va, vb0_size),
                    1 => vb1_info.ok_or_else(|| BackendError::invalid("missing rows buffer for binding 1"))?,
                    _ => return Err(BackendError::invalid("unsupported vertex buffer binding index")),
                };
                tbl.extend_from_slice(&va.to_le_bytes());
                if cached.vs_abi.vertex_buffer_sizes {
                    tbl.extend_from_slice(&u64::from(sz).to_le_bytes());
                }
            }
            let ring = self
                .vb_table_ring
                .as_mut()
                .ok_or_else(|| BackendError::runtime("vb_table_ring missing"))?;
            ring.write_aligned(&tbl, 16)?
        };

        // Build or reuse cached VS and PS descriptor tables (keyed by stage + per-draw bindings).
        let vs_desc_va = if cached.vs_abi.descriptor_table {
            let dkey = (pid, false, draw.texture, draw.own, draw.joints);
            if let Some(&va) = cache.desc_vas.get(&dkey) {
                va
            } else {
                let va = self.upload_stage_desc_table(pass, draw, &cached.vs_abi, subpass)?;
                cache.desc_vas.insert(dkey, va);
                va
            }
        } else {
            0
        };
        let vs_direct_bufs = if cached.vs_abi.descriptor_table {
            Vec::new()
        } else {
            self.resolve_direct_buffer_vas(pass, draw, &cached.vs_abi)?
        };
        let vs_sgprs = pack_vs_user_sgprs(&VsUserSgprInputs {
            abi: &cached.vs_abi,
            rings_va: self.rings_va,
            base_vertex: 0,
            base_instance: first_instance,
            desc_table_va: vs_desc_va,
            direct_buffer_vas: &vs_direct_bufs,
            push_va,
            push_bytes: &draw.constants,
            vertex_ptr_va,
        })
        .map_err(BackendError::runtime)?;

        let ps_sgprs = if let Some(ref fs_abi) = cached.fs_abi {
            let ps_desc_va = if fs_abi.descriptor_table {
                let dkey = (pid, true, draw.texture, draw.own, draw.joints);
                if let Some(&va) = cache.desc_vas.get(&dkey) {
                    va
                } else {
                    let va = self.upload_stage_desc_table(pass, draw, fs_abi, subpass)?;
                    cache.desc_vas.insert(dkey, va);
                    va
                }
            } else {
                0
            };
            let ps_direct_bufs = if fs_abi.descriptor_table {
                Vec::new()
            } else {
                self.resolve_direct_buffer_vas(pass, draw, fs_abi)?
            };
            pack_ps_user_sgprs(&PsUserSgprInputs {
                abi: fs_abi,
                desc_table_va: ps_desc_va,
                direct_buffer_vas: &ps_direct_bufs,
                push_va,
                push_bytes: &draw.constants,
            })
            .map_err(BackendError::runtime)?
        } else {
            Vec::new()
        };

        let mut pipeline = cached.template.clone();
        pipeline.vs_user_sgprs = vs_sgprs;
        pipeline.ps_user_sgprs = ps_sgprs;

        Ok(EncodedDraw {
            pipeline,
            index_va,
            index_count: draw.index_count,
            max_index_count,
            instance_count,
            first_instance,
            non_indexed: false,
        })
    }

    fn resolve_buffer_binding(
        &self,
        draw: &atrium_gpu_native_proto::DrawDesc,
        set: u32,
        binding: u32,
    ) -> Result<(u64, u32), &'static str> {
        match (set, binding) {
            (0, 0) => {
                let b = self.frame_ubo.as_ref().ok_or("frame_ubo missing")?;
                Ok((b.gpu_va(), MAX_FRAME_CONSTANTS as u32))
            }
            (0, 2) => {
                let b = self.lamps_ubo.as_ref().ok_or("lamps_ubo missing")?;
                Ok((b.gpu_va(), MAX_LIGHT_TABLE as u32))
            }
            (2, 0) => {
                let jid = draw.joints.ok_or("missing joints buffer for (2, 0)")?;
                let b = self.buffers.get(&jid).ok_or("unknown joints buffer")?;
                let sz = u32::try_from(b.total_bytes)
                    .unwrap_or(u32::MAX)
                    .min(JOINTS_BLOCK as u32);
                Ok((b.alloc.gpu_va(), sz))
            }
            (3, 0) => {
                let oid = draw.own.ok_or("missing own buffer for (3, 0)")?;
                let b = self.buffers.get(&oid).ok_or("unknown own buffer")?;
                let sz = u32::try_from(b.total_bytes)
                    .unwrap_or(u32::MAX)
                    .min(OWN_BYTES);
                Ok((b.alloc.gpu_va(), sz))
            }
            _ => Err("unsupported UBO (set, binding) in shader ABI"),
        }
    }

    fn resolve_direct_buffer_vas(
        &self,
        _pass: &PassDesc,
        draw: &atrium_gpu_native_proto::DrawDesc,
        abi: &atrium_gpu_native_proto::ShaderAbi,
    ) -> BackendResult<Vec<u64>> {
        let mut out = Vec::with_capacity(abi.buffers.len());
        for &(set, binding) in &abi.buffers {
            let (va, _) = self
                .resolve_buffer_binding(draw, set, binding)
                .map_err(BackendError::runtime)?;
            out.push(va);
        }
        Ok(out)
    }

    fn resolve_material_texture(
        &self,
        tex_or_group: Option<u32>,
        slot: usize,
    ) -> Result<&GpuTexture, &'static str> {
        let fallback = self.white_tex.as_ref().ok_or("white_tex missing")?;
        let Some(id) = tex_or_group else {
            return Ok(fallback);
        };
        if let Some(group) = self.groups.get(&id) {
            if let Some(Some(member_id)) = group.get(slot) {
                if let Some(t) = self.textures.get(member_id) {
                    return Ok(t);
                }
            }
            return Ok(fallback);
        }
        if slot == 0 {
            if let Some(t) = self.textures.get(&id) {
                return Ok(t);
            }
        }
        Ok(fallback)
    }

    fn upload_stage_desc_table(
        &mut self,
        pass: &PassDesc,
        draw: &atrium_gpu_native_proto::DrawDesc,
        abi: &atrium_gpu_native_proto::ShaderAbi,
        subpass: SubpassKind,
    ) -> BackendResult<u64> {
        if !abi.descriptor_table {
            return Ok(0);
        }
        let table_bytes = {
            let buf_fn = |set: u32, binding: u32| self.resolve_buffer_binding(draw, set, binding);
            let img_fn = |set: u32, binding: u32| -> Result<[u32; 8], &'static str> {
                match (set, binding) {
                    (0, 1) => {
                        let sh = self.shadows.get(&pass.shadow).ok_or("unknown shadow target")?;
                        self.resolve_shadow_image_desc(sh)
                    }
                    (0, 3) => {
                        let tex = pass
                            .lights
                            .as_ref()
                            .and_then(|l| self.textures.get(&l.cells))
                            .or(self.white_tex.as_ref())
                            .ok_or("white_tex missing")?;
                        self.resolve_texture_image_desc(tex)
                    }
                    (0, 4..=7) => {
                        let idx = (binding - 4) as usize;
                        let sid = pass
                            .lights
                            .as_ref()
                            .and_then(|l| l.shadows[idx])
                            .unwrap_or(pass.shadow);
                        let sh = self.shadows.get(&sid).ok_or("unknown spot shadow target")?;
                        self.resolve_shadow_image_desc(sh)
                    }
                    (0, 8..=9) => {
                        let idx = (binding - 8) as usize;
                        let sid = pass.far_shadows[idx].unwrap_or(pass.shadow);
                        let sh = self.shadows.get(&sid).ok_or("unknown far shadow target")?;
                        self.resolve_shadow_image_desc(sh)
                    }
                    (1, 0) if subpass == SubpassKind::Show => {
                        let surf = self.surface.as_ref().ok_or("surface not initialized")?;
                        let params = colour_target_image_params(
                            surf.colour.gpu_va(),
                            surf.render_width,
                            surf.render_height,
                            surf.colour_pitch,
                            surf.colour.size(),
                        );
                        build_target_image_descriptor(self.target, &params)
                    }
                    (1, 0..=4) => {
                        let tex = self.resolve_material_texture(draw.texture, binding as usize)?;
                        self.resolve_texture_image_desc(tex)
                    }
                    _ => Err("unsupported image (set, binding) in shader ABI"),
                }
            };
            let samp_fn = |set: u32, binding: u32| -> Result<[u32; 4], &'static str> {
                match (set, binding) {
                    (0, 1 | 3 | 4..=9) => {
                        build_target_sampler_descriptor(self.target, &nearest_clamp_sampler_params())
                    }
                    (1, 0) if subpass == SubpassKind::Show => {
                        let surf = self.surface.as_ref().ok_or("surface not initialized")?;
                        let params = if surf.render_width < surf.width || surf.render_height < surf.height {
                            linear_clamp_sampler_params()
                        } else {
                            nearest_clamp_sampler_params()
                        };
                        build_target_sampler_descriptor(self.target, &params)
                    }
                    (1, 0..=4) => {
                        let tex = self.resolve_material_texture(draw.texture, binding as usize)?;
                        let params = material_sampler_params(self.target, tex.levels.len() as u32);
                        build_target_sampler_descriptor(self.target, &params)
                    }
                    _ => Err("unsupported sampler (set, binding) in shader ABI"),
                }
            };
            let bindings = DescriptorTableBindings {
                buffer: &buf_fn,
                image: &img_fn,
                sampler: &samp_fn,
            };
            build_descriptor_table(abi, &bindings).map_err(BackendError::runtime)?
        };

        let ring = self
            .desc_ring
            .as_mut()
            .ok_or_else(|| BackendError::runtime("desc_ring missing"))?;
        ring.write_aligned(&table_bytes, 32)
    }

    fn visbuf_draw_class_gpu(pipe: &GpuPipeline, draw: &DrawDesc) -> Option<(u8, bool)> {
        let desc = &pipe.resolved.desc;
        if desc.own
            || desc.show
            || desc.depth_only
            || desc.blend.is_some()
            || desc.skin_offset.is_some()
        {
            return None;
        }
        if draw.index_count == 0
            || !draw.index_count.is_multiple_of(3)
            || desc.vertex_stride < 12
            || desc.vertex_stride > 255 * 4
            || !desc.vertex_stride.is_multiple_of(4)
        {
            return None;
        }
        if desc.uv_offset.is_some_and(|o| o != 12)
            || desc.normal_offset.is_some_and(|o| o != 20)
            || (desc.uv_offset.is_some() && desc.vertex_stride < 20)
            || (desc.normal_offset.is_some() && desc.vertex_stride < 32)
        {
            return None;
        }
        let (first_inst, inst_count) = draw.rows.map_or((0u32, 1u32), |r| (r.first, r.count));
        if first_inst.checked_add(inst_count).is_none_or(|end| end > 0xFFFF) {
            return None;
        }
        let fm = pipe.resolved.fragment.as_ref()?;
        if desc.finish {
            if fm.manifest.ps_uses_kill && (desc.uv_offset != Some(12) || desc.vertex_stride < 20) {
                return None;
            }
            let bare = !fm.manifest.abi.images.contains(&(1, 0));
            let cls = if bare { 1u8 } else { 2u8 };
            Some((cls, fm.manifest.ps_uses_kill))
        } else {
            if fm.manifest.ps_uses_kill {
                return None;
            }
            Some((0u8, false))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_scene_visbuf(
        &mut self,
        pass: &PassDesc,
        kept: Kept,
        w: u32,
        h: u32,
        rw: u32,
        rh: u32,
        colour_va: u64,
        colour_pitch: u32,
        shown_va: u64,
        shown_pitch: u32,
        vis_va: u64,
        vis_pitch: u32,
        z_va: u64,
        z_bytes: u64,
        htile_info: Option<(u64, u64)>,
    ) -> BackendResult<()> {
        if !pass.depth_prepass.is_empty() {
            return Err(BackendError::invalid(
                "depth_prepass is incompatible with SetVisbuf(true)",
            ));
        }

        // 1. Partition draws into VisBuf-eligible vs trailing forward draws.
        struct VisEntry {
            draw_idx: usize,
            pid: u32,
            cls: u8,
            is_cut: bool,
            has_rows: bool,
            stride_floats: u32,
            has_uv: bool,
            has_normal: bool,
            max_verts: u32,
            max_rows: u32,
        }
        let mut vis_entries: Vec<VisEntry> = Vec::new();
        let mut trailing_draws: Vec<(usize, u32)> = Vec::new();

        for (di, draw) in pass.draws.iter().enumerate() {
            let pid = draw.pipeline.unwrap_or(pass.pipeline);
            let pipe = self
                .pipelines
                .get(&pid)
                .ok_or_else(|| BackendError::invalid("unknown scene draw pipeline"))?;
            if vis_entries.len() < MAX_VIS_DRAWS {
                if let Some((cls, is_cut)) = Self::visbuf_draw_class_gpu(pipe, draw) {
                    let stride_bytes = pipe.resolved.desc.vertex_stride as usize;
                    let vb_buf = self
                        .buffers
                        .get(&draw.vertices)
                        .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?;
                    let ib_buf = self
                        .buffers
                        .get(&draw.indices)
                        .ok_or_else(|| BackendError::invalid("unknown index buffer"))?;
                    let max_verts = (vb_buf.total_bytes / stride_bytes).min(u32::MAX as usize) as u32;
                    let ib_bytes_needed = (draw.index_count as usize).saturating_mul(4);
                    let max_rows = if let Some(r) = draw.rows {
                        let rb = self
                            .buffers
                            .get(&r.buffer)
                            .ok_or_else(|| BackendError::invalid("unknown rows buffer"))?;
                        (rb.total_bytes / 52).min(u32::MAX as usize) as u32
                    } else {
                        0
                    };
                    let rows_ok = draw
                        .rows
                        .map_or(true, |r| r.first.checked_add(r.count).is_some_and(|end| end <= max_rows));
                    if max_verts > 0 && ib_bytes_needed <= ib_buf.total_bytes && rows_ok {
                        vis_entries.push(VisEntry {
                            draw_idx: di,
                            pid,
                            cls,
                            is_cut,
                            has_rows: draw.rows.is_some(),
                            stride_floats: pipe.resolved.desc.vertex_stride / 4,
                            has_uv: pipe.resolved.desc.uv_offset.is_some(),
                            has_normal: pipe.resolved.desc.normal_offset.is_some(),
                            max_verts,
                            max_rows,
                        });
                        continue;
                    }
                }
            }
            if pipe.resolved.desc.depth_equal {
                return Err(BackendError::invalid(
                    "depth_equal trailing pipelines are incompatible with SetVisbuf(true)",
                ));
            }
            trailing_draws.push((di, pid));
        }

        // 2. Build bindless VB/IB/Rows/Tex tables and 256B `VisDrawMeta[]` records.
        let mut vb_slots: HashMap<u32, u32> = HashMap::new();
        let mut vb_list: Vec<u64> = Vec::new();
        let mut ib_slots: HashMap<u32, u32> = HashMap::new();
        let mut ib_list: Vec<u64> = Vec::new();
        let mut rows_slots: HashMap<u32, u32> = HashMap::new();
        let mut rows_list: Vec<u64> = Vec::new();
        // Texture bindless table entries: key = Option<tex_id> (None = white_tex).
        let mut tex_slots: HashMap<Option<u32>, u32> = HashMap::new();
        let mut tex_descs: Vec<([u32; 8], [u32; 4])> = Vec::new();
        let mut meta_bytes = vec![0u8; vis_entries.len() * VIS_META_BYTES];

        for (slot_i, entry) in vis_entries.iter().enumerate() {
            let draw = &pass.draws[entry.draw_idx];
            let vb_slot = if let Some(&s) = vb_slots.get(&draw.vertices) {
                s
            } else {
                let s = vb_list.len() as u32;
                if (s as usize) >= MAX_VIS_BINDLESS_SLOTS {
                    return Err(BackendError::runtime("VisBuf bindless VB table full"));
                }
                let b = self
                    .buffers
                    .get(&draw.vertices)
                    .ok_or_else(|| BackendError::invalid("unknown vertex buffer"))?;
                vb_list.push(b.alloc.gpu_va());
                vb_slots.insert(draw.vertices, s);
                s
            };
            let ib_slot = if let Some(&s) = ib_slots.get(&draw.indices) {
                s
            } else {
                let s = ib_list.len() as u32;
                if (s as usize) >= MAX_VIS_BINDLESS_SLOTS {
                    return Err(BackendError::runtime("VisBuf bindless IB table full"));
                }
                let b = self
                    .buffers
                    .get(&draw.indices)
                    .ok_or_else(|| BackendError::invalid("unknown index buffer"))?;
                ib_list.push(b.alloc.gpu_va());
                ib_slots.insert(draw.indices, s);
                s
            };
            let rows_slot = if let Some(r) = draw.rows {
                if let Some(&s) = rows_slots.get(&r.buffer) {
                    s
                } else {
                    let s = rows_list.len() as u32;
                    if (s as usize) >= MAX_VIS_BINDLESS_SLOTS {
                        return Err(BackendError::runtime("VisBuf bindless Rows table full"));
                    }
                    let b = self
                        .buffers
                        .get(&r.buffer)
                        .ok_or_else(|| BackendError::invalid("unknown rows buffer"))?;
                    rows_list.push(b.alloc.gpu_va());
                    rows_slots.insert(r.buffer, s);
                    s
                }
            } else {
                0
            };

            let mut slot_ids = [0u32; 5];
            let mut slot_wh = [0x0001_0001u32; 5];
            if entry.cls == 0 || entry.cls == 2 {
                let num_slots = if entry.cls == 0 { 1usize } else { 5usize };
                for s_idx in 0..num_slots {
                    let resolved_id: Option<u32> = match draw.texture {
                        None => None,
                        Some(id) => {
                            if let Some(grp) = self.groups.get(&id) {
                                grp.get(s_idx).copied().flatten().filter(|m| self.textures.contains_key(m))
                            } else if s_idx == 0 && self.textures.contains_key(&id) {
                                Some(id)
                            } else {
                                None
                            }
                        }
                    };
                    let tex = match resolved_id {
                        Some(tid) => self
                            .textures
                            .get(&tid)
                            .ok_or_else(|| BackendError::invalid("unknown texture"))?,
                        None => self
                            .white_tex
                            .as_ref()
                            .ok_or_else(|| BackendError::runtime("white_tex missing"))?,
                    };
                    slot_wh[s_idx] = (tex.width & 0xFFFF) | ((tex.height & 0xFFFF) << 16);
                    let bind_slot = if let Some(&existing) = tex_slots.get(&resolved_id) {
                        existing
                    } else {
                        let next_s = tex_descs.len() as u32;
                        if (next_s as usize) >= MAX_VIS_BINDLESS_SLOTS {
                            return Err(BackendError::runtime("VisBuf bindless texture table full"));
                        }
                        let img_d = self
                            .resolve_texture_image_desc(tex)
                            .map_err(BackendError::runtime)?;
                        let samp_p = material_sampler_params(self.target, tex.levels.len() as u32);
                        let samp_d = build_target_sampler_descriptor(self.target, &samp_p)
                            .map_err(BackendError::runtime)?;
                        tex_descs.push((img_d, samp_d));
                        tex_slots.insert(resolved_id, next_s);
                        next_s
                    };
                    slot_ids[s_idx] = bind_slot;
                }
            }

            let off = slot_i * VIS_META_BYTES;
            let dst = &mut meta_bytes[off..off + VIS_META_BYTES];
            let c_len = draw.constants.len().min(128);
            dst[0..c_len].copy_from_slice(&draw.constants[..c_len]);
            if let Some(oid) = draw.own {
                if let Some(own_buf) = self.buffers.get(&oid) {
                    let o_len = own_buf.total_bytes.min(64);
                    dst[128..128 + o_len].copy_from_slice(&own_buf.alloc.mapped.as_slice()[..o_len]);
                }
            }
            let flags = u32::from(entry.has_uv)
                | (u32::from(entry.has_normal) << 1)
                | (u32::from(entry.has_rows) << 2)
                | (u32::from(entry.cls == 0 && draw.texture.is_some()) << 3);
            let packed_w = u32::from(entry.cls) | ((entry.stride_floats & 0xFF) << 8) | (flags << 16);

            let write_uvec4 = |buf: &mut [u8], o: usize, v: [u32; 4]| {
                for (k, word) in v.iter().enumerate() {
                    buf[o + k * 4..o + (k + 1) * 4].copy_from_slice(&word.to_le_bytes());
                }
            };
            write_uvec4(dst, 192, [vb_slot, ib_slot, rows_slot, packed_w]);
            write_uvec4(dst, 208, [slot_ids[0], slot_ids[1], slot_ids[2], slot_ids[3]]);
            write_uvec4(dst, 224, [slot_ids[4], slot_wh[0], slot_wh[1], slot_wh[2]]);
            write_uvec4(dst, 240, [slot_wh[3], slot_wh[4], entry.max_verts, entry.max_rows]);
        }

        // 3. Populate pre-allocated VisBuf surface BOs (zero BO allocations).
        // Dispatch `vis_classify` across the full surface `(w, h)` so DRS margins
        // outside `[0..rw, 0..rh]` are cleared identically to the forward path.
        let full_tiles_x = w.div_ceil(8).max(1);
        let full_tiles_y = h.div_ceil(8).max(1);
        let out_mask: u32 = match kept {
            Kept::All => 1 | 2 | 4,
            Kept::Colour => 1,
            Kept::Shown => 2,
        };
        let (
            visbuf_va,
            visbuf_pitch,
            visbuf_size,
            meta_va,
            meta_size,
            vframe_va,
            dargs_va,
            tlists_va,
            tlists_size,
            b_vb_va,
            b_ib_va,
            b_rows_va,
            b_tex_va,
            colour_size,
            shown_size,
            pick_size,
        ) = {
            let s = self
                .surface
                .as_mut()
                .ok_or_else(|| BackendError::runtime("surface not initialized"))?;
            let colour_size = s.colour.size();
            let shown_size = s.shown.size();
            let pick_size = s.visibility.size();
            let vb = s
                .visbuf
                .as_mut()
                .ok_or_else(|| BackendError::runtime("VisBuf surface BOs not allocated"))?;

            if !meta_bytes.is_empty() {
                vb.meta.mapped.as_mut_slice()[..meta_bytes.len()].copy_from_slice(&meta_bytes);
            }

            // Write 48B `VisFrame` UBO (`dims = [rw, rh, w, h]`, `flags = [out_mask, draw_count, 0, max_tiles]`).
            let mut vf = [0u8; 48];
            vf[0..4].copy_from_slice(&rw.to_le_bytes());
            vf[4..8].copy_from_slice(&rh.to_le_bytes());
            vf[8..12].copy_from_slice(&w.to_le_bytes());
            vf[12..16].copy_from_slice(&h.to_le_bytes());
            vf[16..20].copy_from_slice(&out_mask.to_le_bytes());
            vf[20..24].copy_from_slice(&(vis_entries.len() as u32).to_le_bytes());
            vf[24..28].copy_from_slice(&0u32.to_le_bytes());
            vf[28..32].copy_from_slice(&vb.max_tiles.to_le_bytes());
            vf[32..36].copy_from_slice(&pass.clear[0].to_le_bytes());
            vf[36..40].copy_from_slice(&pass.clear[1].to_le_bytes());
            vf[40..44].copy_from_slice(&pass.clear[2].to_le_bytes());
            vf[44..48].copy_from_slice(&pass.clear[3].to_le_bytes());
            vb.frame_ubo.mapped.as_mut_slice()[..48].copy_from_slice(&vf);

            // Reset 4x16B `VisDispatchArgsBuf` to `[0, 1, 1, 0]` per class.
            let dargs_slice = vb.dispatch_args.mapped.as_mut_slice();
            for k in 0..4usize {
                let o = k * 16;
                dargs_slice[o..o + 4].copy_from_slice(&0u32.to_le_bytes());
                dargs_slice[o + 4..o + 8].copy_from_slice(&1u32.to_le_bytes());
                dargs_slice[o + 8..o + 12].copy_from_slice(&1u32.to_le_bytes());
                dargs_slice[o + 12..o + 16].copy_from_slice(&0u32.to_le_bytes());
            }

            // Write bindless buffer & combined-image-sampler descriptor arrays.
            let write_buf_arr = |alloc: &mut MappedAlloc, vas: &[u64]| {
                let sl = alloc.mapped.as_mut_slice();
                for (i, &va) in vas.iter().enumerate() {
                    let o = i * 16;
                    sl[o..o + 4].copy_from_slice(&(va as u32).to_le_bytes());
                    sl[o + 4..o + 8].copy_from_slice(&((va >> 32) as u32).to_le_bytes());
                    sl[o + 8..o + 16].fill(0);
                }
            };
            write_buf_arr(&mut vb.bindless_vb, &vb_list);
            write_buf_arr(&mut vb.bindless_ib, &ib_list);
            write_buf_arr(&mut vb.bindless_rows, &rows_list);
            {
                let sl = vb.bindless_tex.mapped.as_mut_slice();
                for (i, (img_d, samp_d)) in tex_descs.iter().enumerate() {
                    let o = i * 48;
                    for (j, w32) in img_d.iter().enumerate() {
                        sl[o + j * 4..o + (j + 1) * 4].copy_from_slice(&w32.to_le_bytes());
                    }
                    for (j, w32) in samp_d.iter().enumerate() {
                        sl[o + 32 + j * 4..o + 32 + (j + 1) * 4].copy_from_slice(&w32.to_le_bytes());
                    }
                }
            }

            (
                vb.visbuf.gpu_va(),
                vb.visbuf_pitch,
                vb.visbuf.size(),
                vb.meta.gpu_va(),
                vb.meta.size(),
                vb.frame_ubo.gpu_va(),
                vb.dispatch_args.gpu_va(),
                vb.tile_lists.gpu_va(),
                vb.tile_lists.size(),
                vb.bindless_vb.gpu_va(),
                vb.bindless_ib.gpu_va(),
                vb.bindless_rows.gpu_va(),
                vb.bindless_tex.gpu_va(),
                colour_size,
                shown_size,
                pick_size,
            )
        };

        // 4. Stage 1: VisBuf raster pass (`DRAW_INDEX_AUTO` vertex pulling -> `Rg32Uint` + `D32Sfloat`).
        let mut vis_draws = Vec::with_capacity(vis_entries.len());
        for (slot_i, entry) in vis_entries.iter().enumerate() {
            let draw = &pass.draws[entry.draw_idx];
            let (vs, vs_va, fs, ps_va) = {
                let aot = self
                    .visbuf_aot
                    .as_ref()
                    .ok_or_else(|| BackendError::runtime("visbuf_aot missing"))?;
                let (v, vva) = match (entry.is_cut, entry.has_rows) {
                    (false, false) => &aot.vs_plain,
                    (false, true) => &aot.vs_rows,
                    (true, false) => &aot.vs_cut,
                    (true, true) => &aot.vs_cut_rows,
                };
                let (f, fva) = if entry.is_cut {
                    &aot.fs_cut
                } else {
                    &aot.fs_opaque
                };
                (v.clone(), *vva, f.clone(), *fva)
            };

            let mut push80 = [0u8; 80];
            let c_len = draw.constants.len().min(64);
            push80[..c_len].copy_from_slice(&draw.constants[..c_len]);
            let slot_1based = (slot_i as u32) + 1;
            push80[64..68].copy_from_slice(&slot_1based.to_le_bytes());
            push80[68..72].copy_from_slice(&entry.stride_floats.to_le_bytes());
            push80[72..76].copy_from_slice(&entry.max_verts.to_le_bytes());
            push80[76..80].copy_from_slice(&entry.max_rows.to_le_bytes());
            let push_va = self
                .push_ring
                .as_mut()
                .ok_or_else(|| BackendError::runtime("push_ring missing"))?
                .write_aligned(&push80, 16)?;

            // VS buffers: (2,0)=IB, (2,1)=VB, (2,2)=Rows.
            let vs_buf_fn = |set: u32, binding: u32| -> Result<(u64, u32), &'static str> {
                match (set, binding) {
                    (2, 0) => {
                        let b = self.buffers.get(&draw.indices).ok_or("unknown index buffer")?;
                        Ok((b.alloc.gpu_va(), b.total_bytes as u32))
                    }
                    (2, 1) => {
                        let b = self.buffers.get(&draw.vertices).ok_or("unknown vertex buffer")?;
                        Ok((b.alloc.gpu_va(), b.total_bytes as u32))
                    }
                    (2, 2) => {
                        let rid = draw.rows.ok_or("missing rows buffer")?.buffer;
                        let b = self.buffers.get(&rid).ok_or("unknown rows buffer")?;
                        Ok((b.alloc.gpu_va(), b.total_bytes as u32))
                    }
                    _ => Err("unsupported vis.vert buffer binding"),
                }
            };
            let vs_desc_va = if vs.manifest.abi.descriptor_table {
                let tbl = build_descriptor_table(
                    &vs.manifest.abi,
                    &DescriptorTableBindings {
                        buffer: &vs_buf_fn,
                        image: &|_, _| Err("vis.vert has no images"),
                        sampler: &|_, _| Err("vis.vert has no samplers"),
                    },
                )
                .map_err(BackendError::runtime)?;
                self.desc_ring
                    .as_mut()
                    .ok_or_else(|| BackendError::runtime("desc_ring missing"))?
                    .write_aligned(&tbl, 32)?
            } else {
                0
            };
            let vs_direct: Vec<u64> = if vs.manifest.abi.descriptor_table {
                Vec::new()
            } else {
                vs.manifest
                    .abi
                    .buffers
                    .iter()
                    .map(|&(s, b)| vs_buf_fn(s, b).map(|(va, _)| va))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(BackendError::runtime)?
            };
            let (instance_count, first_instance) =
                draw.rows.map_or((1u32, 0u32), |r| (r.count, r.first));
            let vs_sgprs = pack_vs_user_sgprs(&VsUserSgprInputs {
                abi: &vs.manifest.abi,
                rings_va: self.rings_va,
                base_vertex: 0,
                base_instance: first_instance,
                desc_table_va: vs_desc_va,
                direct_buffer_vas: &vs_direct,
                push_va,
                push_bytes: &push80,
                vertex_ptr_va: 0,
            })
            .map_err(BackendError::runtime)?;

            let ps_desc_va = self.upload_stage_desc_table(
                pass,
                draw,
                &fs.manifest.abi,
                SubpassKind::VisBuf,
            )?;
            let ps_direct = if fs.manifest.abi.descriptor_table {
                Vec::new()
            } else {
                self.resolve_direct_buffer_vas(pass, draw, &fs.manifest.abi)?
            };
            let ps_sgprs = pack_ps_user_sgprs(&PsUserSgprInputs {
                abi: &fs.manifest.abi,
                desc_table_va: ps_desc_va,
                direct_buffer_vas: &ps_direct,
                push_va,
                push_bytes: &push80,
            })
            .map_err(BackendError::runtime)?;

            let orig_desc = self
                .pipelines
                .get(&entry.pid)
                .ok_or_else(|| BackendError::invalid("unknown pipeline"))?
                .resolved
                .desc
                .clone();
            let pipeline = build_graphics_pipeline_state(
                self.target,
                SubpassKind::VisBuf,
                &orig_desc,
                &vs,
                Some(&fs),
                vs_va,
                ps_va,
                vs_sgprs,
                ps_sgprs,
            )
            .map_err(BackendError::runtime)?;
            vis_draws.push(EncodedDraw {
                pipeline,
                index_va: 0,
                index_count: draw.index_count,
                max_index_count: draw.index_count,
                instance_count,
                first_instance,
                non_indexed: true,
            });
        }

        let vis_att = ColorAttachment {
            va: visbuf_va,
            width: w,
            height: h,
            pitch_bytes: visbuf_pitch,
            format: ColorFormat::Rg32Uint,
            sample_count: 1,
            tiled_64kb: false,
            dcc: false,
            mip_level: 0,
            mip_levels: 1,
            layer: 0,
            layers: 1,
        };
        let raster_ts = if self.timing_enabled {
            Some((self.ts_slot_va(2)?, self.ts_slot_va(3)?))
        } else {
            None
        };
        let raster_dw = emit_subpass_pm4(&SubpassPm4Spec {
            target: self.target,
            rings_va: self.rings_va,
            width: w,
            height: h,
            viewport: Some((rw, rh)),
            color_attachments: vec![vis_att],
            depth_stencil: Some(d32_depth_attachment(z_va, w, h)),
            depth_htile: htile_info.map(|(va, _)| DepthHtile {
                va,
                clear_depth: 0.0,
                decompress: false,
            }),
            pre_clears: vec![
                PreClearOp::DmaFill {
                    va: visbuf_va,
                    bytes: u64::from(visbuf_pitch) * u64::from(h),
                    value: 0,
                },
                depth_clear_op(self.target, z_va, z_bytes, htile_info, 0.0),
            ],
            timestamps: raster_ts,
            draws: vis_draws,
        })
        .map_err(BackendError::runtime)?;
        self.submit_ib(&raster_dw)?;
        self.record_gpu_pass_us(1, 2, 3);

        // 5. Stage 2+3: Compute classify + 3x indirect material-class shading IB.
        let (cs_classify, cs_classify_va, cs_shade) = {
            let aot = self
                .visbuf_aot
                .as_ref()
                .ok_or_else(|| BackendError::runtime("visbuf_aot missing"))?;
            (
                aot.cs_classify.0.clone(),
                aot.cs_classify.1,
                [
                    (aot.cs_shade[0].0.clone(), aot.cs_shade[0].1),
                    (aot.cs_shade[1].0.clone(), aot.cs_shade[1].1),
                    (aot.cs_shade[2].0.clone(), aot.cs_shade[2].1),
                ],
            )
        };

        let visbuf_img_d = build_target_image_descriptor(
            self.target,
            &storage_image_params(
                visbuf_va,
                w,
                h,
                visbuf_pitch,
                ImageFormat::Rg32Uint,
                visbuf_size,
            ),
        )
        .map_err(BackendError::runtime)?;
        let out_colour_d = build_target_image_descriptor(
            self.target,
            &storage_image_params(
                colour_va,
                w,
                h,
                colour_pitch,
                ImageFormat::Rgba32F,
                colour_size,
            ),
        )
        .map_err(BackendError::runtime)?;
        let out_shown_d = build_target_image_descriptor(
            self.target,
            &storage_image_params(
                shown_va,
                w,
                h,
                shown_pitch,
                ImageFormat::Rgba8Unorm,
                shown_size,
            ),
        )
        .map_err(BackendError::runtime)?;
        let out_pick_d = build_target_image_descriptor(
            self.target,
            &storage_image_params(vis_va, w, h, vis_pitch, ImageFormat::Rg32Uint, pick_size),
        )
        .map_err(BackendError::runtime)?;
        let nearest_samp =
            build_target_sampler_descriptor(self.target, &nearest_clamp_sampler_params())
                .map_err(BackendError::runtime)?;

        let frame_ubo_va = self
            .frame_ubo
            .as_ref()
            .ok_or_else(|| BackendError::runtime("frame_ubo missing"))?
            .gpu_va();
        let lamps_ubo_va = self
            .lamps_ubo
            .as_ref()
            .ok_or_else(|| BackendError::runtime("lamps_ubo missing"))?
            .gpu_va();

        let build_cs_stage = |this: &mut Self,
                              sh: &CompiledShader,
                              va: u64,
                              groups: [u32; 3]|
         -> BackendResult<VisBufComputeStage> {
            let tbl = {
                let buf_fn = |set: u32, binding: u32| -> Result<(u64, u32), &'static str> {
                    match (set, binding) {
                        (0, 0) => Ok((frame_ubo_va, MAX_FRAME_CONSTANTS as u32)),
                        (0, 2) => Ok((lamps_ubo_va, MAX_LIGHT_TABLE as u32)),
                        (0, 10) => Ok((vframe_va, 48)),
                        (0, 11) => Ok((meta_va, meta_size as u32)),
                        (0, 13) => Ok((dargs_va, 64)),
                        (0, 14) => Ok((tlists_va, tlists_size as u32)),
                        _ => Err("unsupported vis compute buffer binding"),
                    }
                };
                let img_fn = |set: u32, binding: u32| -> Result<[u32; 8], &'static str> {
                    match (set, binding) {
                        (0, 1) => {
                            let sh_t = this
                                .shadows
                                .get(&pass.shadow)
                                .ok_or("unknown shadow target")?;
                            this.resolve_shadow_image_desc(sh_t)
                        }
                        (0, 3) => {
                            let tex = pass
                                .lights
                                .as_ref()
                                .and_then(|l| this.textures.get(&l.cells))
                                .or(this.white_tex.as_ref())
                                .ok_or("white_tex missing")?;
                            this.resolve_texture_image_desc(tex)
                        }
                        (0, 4..=7) => {
                            let idx = (binding - 4) as usize;
                            let sid = pass
                                .lights
                                .as_ref()
                                .and_then(|l| l.shadows[idx])
                                .unwrap_or(pass.shadow);
                            let sh_t = this
                                .shadows
                                .get(&sid)
                                .ok_or("unknown spot shadow target")?;
                            this.resolve_shadow_image_desc(sh_t)
                        }
                        (0, 8..=9) => {
                            let idx = (binding - 8) as usize;
                            let sid = pass.far_shadows[idx].unwrap_or(pass.shadow);
                            let sh_t = this
                                .shadows
                                .get(&sid)
                                .ok_or("unknown far shadow target")?;
                            this.resolve_shadow_image_desc(sh_t)
                        }
                        (0, 12) => Ok(visbuf_img_d),
                        (0, 15) => Ok(out_colour_d),
                        (0, 16) => Ok(out_shown_d),
                        (0, 17) => Ok(out_pick_d),
                        _ => Err("unsupported vis compute image binding"),
                    }
                };
                let samp_fn = |set: u32, binding: u32| -> Result<[u32; 4], &'static str> {
                    match (set, binding) {
                        (0, 1 | 3 | 4..=9) => Ok(nearest_samp),
                        _ => Err("unsupported vis compute sampler binding"),
                    }
                };
                let arr_fn = |set: u32, binding: u32| -> Result<(u64, u32, u32), &'static str> {
                    match (set, binding) {
                        (1, 0) => Ok((b_vb_va, vb_list.len() as u32, 16)),
                        (1, 1) => Ok((b_ib_va, ib_list.len() as u32, 16)),
                        (1, 2) => Ok((b_rows_va, rows_list.len() as u32, 16)),
                        (1, 3) => Ok((b_tex_va, tex_descs.len() as u32, 48)),
                        _ => Err("unsupported vis compute descriptor array binding"),
                    }
                };
                build_descriptor_table_with_arrays(
                    &sh.manifest.abi,
                    &DescriptorTableBindings {
                        buffer: &buf_fn,
                        image: &img_fn,
                        sampler: &samp_fn,
                    },
                    &arr_fn,
                )
                .map_err(BackendError::runtime)?
            };
            let desc_va = this
                .desc_ring
                .as_mut()
                .ok_or_else(|| BackendError::runtime("desc_ring missing"))?
                .write_aligned(&tbl, 32)?;
            let sgprs = pack_cs_user_sgprs(&CsUserSgprInputs {
                abi: &sh.manifest.abi,
                desc_table_va: desc_va,
                direct_buffer_vas: &[],
                push_va: 0,
                push_bytes: &[],
                num_workgroups: groups,
            })
            .map_err(BackendError::runtime)?;
            Ok(VisBufComputeStage {
                shader_va: va,
                vgprs: sh.manifest.vgprs.max(1),
                lds_bytes: sh.manifest.lds_bytes,
                user_sgprs: sgprs,
                threads: sh.manifest.local_size,
            })
        };

        let classify_groups = [full_tiles_x, full_tiles_y, 1];
        let classify_stage = build_cs_stage(self, &cs_classify, cs_classify_va, classify_groups)?;
        let shade_stages = [
            build_cs_stage(self, &cs_shade[0].0, cs_shade[0].1, [0, 1, 1])?,
            build_cs_stage(self, &cs_shade[1].0, cs_shade[1].1, [0, 1, 1])?,
            build_cs_stage(self, &cs_shade[2].0, cs_shade[2].1, [0, 1, 1])?,
        ];

        let comp_ts = if self.timing_enabled {
            Some((self.ts_slot_va(4)?, self.ts_slot_va(5)?))
        } else {
            None
        };
        let comp_dw = emit_visbuf_compute_pm4(&VisBufComputePm4Spec {
            target: self.target,
            classify: classify_stage,
            classify_groups,
            shade_classes: shade_stages,
            dispatch_args_va: dargs_va,
            timestamps: comp_ts,
        })
        .map_err(BackendError::runtime)?;
        self.submit_ib(&comp_dw)?;
        self.record_gpu_pass_us(2, 4, 5);

        // 6. Stage 4: Trailing forward draws (skinned, custom Stage, blended Sheer, Particle)
        // rendered over the exact same reversed-Z depth buffer and VisBuf-shaded targets.
        if !trailing_draws.is_empty() {
            let mut trail_check = Vec::with_capacity(trailing_draws.len());
            for &(_, pid) in &trailing_draws {
                let pipe = self
                    .pipelines
                    .get(&pid)
                    .ok_or_else(|| BackendError::invalid("unknown trailing pipeline"))?;
                trail_check.push((&pipe.resolved.desc, pipe.resolved.fragment.as_ref()));
            }
            let lean_shown_remapped =
                resolve_lean_shown_remapped(kept, trail_check).map_err(BackendError::invalid)?;
            let mut trail_encoded = Vec::with_capacity(trailing_draws.len());
            let mut trail_cache = SubpassEncodeCache::default();
            for &(di, pid) in &trailing_draws {
                trail_encoded.push(self.encode_draw(
                    pass,
                    &pass.draws[di],
                    pid,
                    SubpassKind::SceneColour {
                        kept,
                        lean_shown_remapped,
                    },
                    kept,
                    &mut trail_cache,
                )?);
            }
            let trail_dw = emit_subpass_pm4(&SubpassPm4Spec {
                target: self.target,
                rings_va: self.rings_va,
                width: w,
                height: h,
                viewport: Some((rw, rh)),
                color_attachments: scene_color_attachments(
                    kept,
                    w,
                    h,
                    colour_va,
                    colour_pitch,
                    shown_va,
                    shown_pitch,
                    vis_va,
                    vis_pitch,
                    lean_shown_remapped,
                ),
                depth_stencil: Some(d32_depth_attachment(z_va, w, h)),
                depth_htile: htile_info.map(|(va, _)| DepthHtile {
                    va,
                    clear_depth: 0.0,
                    decompress: false,
                }),
                pre_clears: Vec::new(),
                timestamps: None,
                draws: trail_encoded,
            })
            .map_err(BackendError::runtime)?;
            self.submit_ib(&trail_dw)?;
        }

        Ok(())
    }
}

impl Backend for GpuBackend {
    fn shader_target(&self) -> ShaderTarget {
        self.target
    }

    fn caps_flags(&self, transport_supports_fdpass: bool) -> u32 {
        let mut flags = CAP_SHOW | CAP_TIMESTAMPS | CAP_DYNAMIC_RENDER_SCALE;
        if self.visbuf_aot.is_some() {
            flags |= CAP_VISBUF;
        }
        if transport_supports_fdpass {
            flags |= CAP_EXPORT_SHARE;
        }
        flags
    }

    fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    fn timestamp_info(&self) -> Option<GpuTimestampInfo> {
        Some(self.timestamp_info)
    }

    fn init_surface(&mut self, width: u32, height: u32) -> BackendResult<()> {
        let vm = self.vm()?;
        let colour_pitch = ColorFormat::Rgba32F
            .checked_aligned_pitch_bytes(width)
            .ok_or_else(|| BackendError::runtime("colour pitch overflow"))?;
        let shown_pitch = ColorFormat::Rgba8Unorm
            .checked_aligned_pitch_bytes(width)
            .ok_or_else(|| BackendError::runtime("shown pitch overflow"))?;
        let visibility_pitch = ColorFormat::Rg32Uint
            .checked_aligned_pitch_bytes(width)
            .ok_or_else(|| BackendError::runtime("visibility pitch overflow"))?;

        let colour_bytes = (u64::from(colour_pitch) * u64::from(height)).next_multiple_of(4096);
        let shown_bytes = (u64::from(shown_pitch) * u64::from(height)).next_multiple_of(4096);
        let vis_bytes = (u64::from(visibility_pitch) * u64::from(height)).next_multiple_of(4096);

        let (colour, colour_exportable) = match MappedAlloc::alloc_rw(
            vm,
            colour_bytes,
            BO_VRAM | BO_CPU_ACCESS | BO_EXPORTABLE,
        ) {
            Ok(a) => (a, true),
            Err(_) => (
                MappedAlloc::alloc_rw(vm, colour_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                false,
            ),
        };
        let (shown, shown_exportable) = match MappedAlloc::alloc_rw(
            vm,
            shown_bytes,
            BO_VRAM | BO_CPU_ACCESS | BO_EXPORTABLE,
        ) {
            Ok(a) => (a, true),
            Err(_) => (
                MappedAlloc::alloc_rw(vm, shown_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                false,
            ),
        };
        let visibility = MappedAlloc::alloc_rw(vm, vis_bytes, BO_VRAM | BO_CPU_ACCESS)?;
        let depth = self.alloc_depth_target(width, height)?;

        let visbuf = if self.visbuf_aot.is_some() {
            let max_tiles = width
                .div_ceil(8)
                .checked_mul(height.div_ceil(8))
                .ok_or_else(|| BackendError::runtime("visbuf tile count overflow"))?
                .max(1);
            let tile_list_bytes = (u64::from(max_tiles) * 3 * 4).next_multiple_of(4096);
            let meta_bytes = ((MAX_VIS_DRAWS * VIS_META_BYTES) as u64).next_multiple_of(4096);
            let buf_tbl_bytes = ((MAX_VIS_BINDLESS_SLOTS * 16) as u64).next_multiple_of(4096);
            let tex_tbl_bytes = ((MAX_VIS_BINDLESS_SLOTS * 48) as u64).next_multiple_of(4096);
            Some(GpuVisBufSurface {
                visbuf: MappedAlloc::alloc_rw(vm, vis_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                visbuf_pitch: visibility_pitch,
                meta: MappedAlloc::alloc_readonly(vm, meta_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                frame_ubo: MappedAlloc::alloc_readonly(vm, 4096, BO_VRAM | BO_CPU_ACCESS)?,
                dispatch_args: MappedAlloc::alloc_rw(vm, 4096, BO_VRAM | BO_CPU_ACCESS)?,
                tile_lists: MappedAlloc::alloc_rw(vm, tile_list_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                max_tiles,
                bindless_vb: MappedAlloc::alloc_readonly(vm, buf_tbl_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                bindless_ib: MappedAlloc::alloc_readonly(vm, buf_tbl_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                bindless_rows: MappedAlloc::alloc_readonly(vm, buf_tbl_bytes, BO_VRAM | BO_CPU_ACCESS)?,
                bindless_tex: MappedAlloc::alloc_readonly(vm, tex_tbl_bytes, BO_VRAM | BO_CPU_ACCESS)?,
            })
        } else {
            None
        };

        self.surface = Some(GpuSurface {
            width,
            height,
            render_width: width,
            render_height: height,
            colour,
            colour_pitch,
            colour_exportable,
            shown,
            shown_pitch,
            shown_exportable,
            visibility,
            visibility_pitch,
            depth,
            visbuf,
        });
        self.shown_written = false;
        Ok(())
    }

    fn get_target_budget(&self) -> TargetBudget {
        const TELEMETRY_CACHE_TTL: Duration = Duration::from_millis(250);
        let mut budget = self.target_budget;
        let now = Instant::now();
        {
            let guard = self
                .telemetry_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((ts, cached_tier)) = *guard {
                if now.saturating_duration_since(ts) < TELEMETRY_CACHE_TTL {
                    budget.thermal_tier = cached_tier;
                    return budget;
                }
            }
        }
        if !self.gpu.is_null() {
            // SAFETY: `self.gpu` points to the live heap-allocated `Gpu` for
            // the entire lifetime of `GpuBackend`, and `query_telemetry` only
            // issues a read-only ioctl on its fd.
            let gpu_ref = unsafe { &*self.gpu };
            if let Ok(telem) = gpu_ref.query_telemetry() {
                let tier = match telem.out_thermal_tier {
                    0 => ThermalTier::Nominal,
                    1 => ThermalTier::Warm,
                    2 => ThermalTier::Throttling,
                    _ => ThermalTier::Critical,
                };
                budget.thermal_tier = tier;
                let mut guard = self
                    .telemetry_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = Some((now, tier));
            }
        }
        budget
    }

    fn set_render_scale(&mut self, render_width: u32, render_height: u32) -> BackendResult<()> {
        let surf = self
            .surface
            .as_mut()
            .ok_or_else(|| BackendError::invalid("surface not initialized"))?;
        if render_width == 0
            || render_width > surf.width
            || render_height == 0
            || render_height > surf.height
        {
            return Err(BackendError::invalid(
                "set_render_scale extent must be in 1..=surface extent",
            ));
        }
        // Zero VRAM BO reallocation: reuse the pre-allocated surface targets
        // with an updated viewport/scissor and Show sample extent.
        surf.render_width = render_width;
        surf.render_height = render_height;
        Ok(())
    }

    fn set_visbuf(&mut self, enabled: bool) -> BackendResult<()> {
        if enabled && self.visbuf_aot.is_none() {
            return Err(BackendError::unsupported(
                "VisBuf AOT shaders (SystemShaderId 49..=58) not loaded",
            ));
        }
        self.visbuf_enabled = enabled;
        Ok(())
    }

    fn create_buffer(
        &mut self,
        id: u32,
        usage: BufferUse,
        total_bytes: u64,
        data: &[u8],
    ) -> BackendResult<()> {
        let logical = usize::try_from(total_bytes)
            .map_err(|_| BackendError::invalid("buffer total_bytes overflow"))?;
        let min_backing = match usage {
            BufferUse::Joints => logical.max(JOINTS_BLOCK as usize),
            BufferUse::Own => logical.max(OWN_BYTES as usize),
            _ => logical.max(4),
        };
        let alloc_size = (min_backing as u64).next_multiple_of(4096);
        let vm = self.vm()?;
        let mut alloc = MappedAlloc::alloc_readonly(vm, alloc_size, BO_VRAM | BO_CPU_ACCESS)?;
        let slice = alloc.mapped.as_mut_slice();
        slice.fill(0);
        if !data.is_empty() {
            slice
                .get_mut(..data.len())
                .ok_or_else(|| BackendError::invalid("initial buffer data exceeds backing"))?
                .copy_from_slice(data);
        }
        self.buffers.insert(
            id,
            GpuBuffer {
                usage,
                total_bytes: logical,
                alloc,
            },
        );
        Ok(())
    }

    fn write_buffer(&mut self, id: u32, offset: u64, data: &[u8]) -> BackendResult<()> {
        let buf = self
            .buffers
            .get_mut(&id)
            .ok_or_else(|| BackendError::invalid("unknown buffer id"))?;
        let off = usize::try_from(offset)
            .map_err(|_| BackendError::invalid("write_buffer offset overflow"))?;
        let end = off
            .checked_add(data.len())
            .ok_or_else(|| BackendError::invalid("write_buffer end overflow"))?;
        if end > buf.total_bytes {
            return Err(BackendError::invalid("write_buffer out of bounds"));
        }
        buf.alloc.mapped.as_mut_slice()[off..end].copy_from_slice(data);
        let _ = buf.usage;
        Ok(())
    }

    fn destroy_buffer(&mut self, id: u32) -> BackendResult<()> {
        self.buffers.remove(&id);
        Ok(())
    }

    fn create_texture(
        &mut self,
        id: u32,
        plain: bool,
        levels: &[(u32, u32)],
        data: &[u8],
    ) -> BackendResult<()> {
        let &(width, height) = levels
            .first()
            .ok_or_else(|| BackendError::invalid("texture must have at least 1 mip level"))?;
        let mut packed_total: usize = 0;
        for &(lw, lh) in levels {
            let lvl_bytes = (lw as usize)
                .checked_mul(lh as usize)
                .and_then(|p| p.checked_mul(4))
                .ok_or_else(|| BackendError::invalid("texture byte size overflow"))?;
            packed_total = packed_total
                .checked_add(lvl_bytes)
                .ok_or_else(|| BackendError::invalid("texture total size overflow"))?;
        }
        if data.len() > packed_total {
            return Err(BackendError::invalid("initial texture data exceeds total"));
        }
        let layout =
            compute_linear_mip_layout(width, height, 4, levels.len() as u32, self.target.is_gfx10())
                .map_err(BackendError::runtime)?;
        let want_bytes = layout
            .total_bytes
            .checked_next_multiple_of(4096)
            .ok_or_else(|| BackendError::invalid("texture aligned size overflow"))?;
        let mut alloc = if let Some(idx) = self
            .recycled_tex_bos
            .iter()
            .position(|(sz, _)| *sz == want_bytes)
        {
            self.recycled_tex_bos.swap_remove(idx).1
        } else {
            let vm = self.vm()?;
            MappedAlloc::alloc_readonly(vm, want_bytes, BO_VRAM | BO_CPU_ACCESS)?
        };
        let written = data.len();
        let packed_staging = if written == packed_total {
            scatter_rgba8_mips(data, levels, &layout, alloc.mapped.as_mut_slice())
                .map_err(BackendError::runtime)?;
            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            Vec::new()
        } else {
            let mut staging = vec![0u8; packed_total];
            if !data.is_empty() {
                staging[..data.len()].copy_from_slice(data);
            }
            staging
        };
        self.textures.insert(
            id,
            GpuTexture {
                plain,
                width,
                height,
                levels: levels.to_vec(),
                packed_total,
                packed_staging,
                written,
                layout,
                alloc,
            },
        );
        Ok(())
    }

    fn upload_texture_chunk(&mut self, id: u32, offset: u64, data: &[u8]) -> BackendResult<()> {
        let tex = self
            .textures
            .get_mut(&id)
            .ok_or_else(|| BackendError::invalid("unknown texture id"))?;
        let off = usize::try_from(offset)
            .map_err(|_| BackendError::invalid("texture chunk offset overflow"))?;
        let end = off
            .checked_add(data.len())
            .ok_or_else(|| BackendError::invalid("texture chunk end overflow"))?;
        tex.packed_staging
            .get_mut(off..end)
            .ok_or_else(|| BackendError::invalid("texture chunk out of bounds"))?
            .copy_from_slice(data);
        tex.written = tex.written.max(end);
        if tex.written == tex.packed_total {
            scatter_rgba8_mips(
                &tex.packed_staging,
                &tex.levels,
                &tex.layout,
                tex.alloc.mapped.as_mut_slice(),
            )
            .map_err(BackendError::runtime)?;
            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            tex.packed_staging.clear();
            tex.packed_staging.shrink_to_fit();
        }
        Ok(())
    }

    fn create_texture_group(
        &mut self,
        id: u32,
        members: [Option<u32>; TEXTURE_GROUP_LEN],
    ) -> BackendResult<()> {
        self.groups.insert(id, members);
        Ok(())
    }

    fn destroy_texture(&mut self, id: u32) -> BackendResult<()> {
        if self.groups.remove(&id).is_some() {
            return Ok(());
        }
        if let Some(tex) = self.textures.remove(&id) {
            let sz = tex.alloc.size();
            if !self.device_lost
                && tex.levels.len() == 1
                && sz <= MAX_RECYCLED_TEX_BO_BYTES
                && self.recycled_tex_bos.len() < MAX_RECYCLED_TEX_BOS
            {
                let cur_total: u64 = self.recycled_tex_bos.iter().map(|(b, _)| *b).sum();
                if cur_total.saturating_add(sz) <= MAX_RECYCLED_TEX_TOTAL_BYTES {
                    self.recycled_tex_bos.push((sz, tex.alloc));
                }
            }
        }
        self.groups.retain(|_, members| !members.contains(&Some(id)));
        Ok(())
    }

    fn create_shadow_target(&mut self, id: u32, side: u32) -> BackendResult<()> {
        let target = self.alloc_depth_target(side, side)?;
        self.shadows.insert(id, target);
        Ok(())
    }

    fn load_pipeline(&mut self, id: u32, resolved: ResolvedPipeline) -> BackendResult<()> {
        let vs_va = self.alloc_exec_code(resolved.vertex.manifest.code_sha256, &resolved.vertex.code)?;
        let ps_va = match &resolved.fragment {
            Some(fs) => self.alloc_exec_code(fs.manifest.code_sha256, &fs.code)?,
            None => self.null_ps_va,
        };
        self.pipelines.insert(
            id,
            GpuPipeline {
                resolved,
                vs_va,
                ps_va,
                made: [false; 3],
            },
        );
        Ok(())
    }

    fn make_ready(&mut self, pipelines: &[u32], showing: bool) -> BackendResult<u64> {
        let kept = Kept::for_mode(self.readback, showing);
        for &pid in pipelines {
            self.realize_pipeline(pid, kept)?;
        }
        Ok(self.pipelines_made)
    }

    fn set_readback(&mut self, mode: ReadbackMode) -> BackendResult<()> {
        self.readback = mode;
        Ok(())
    }

    fn render_pass(&mut self, pass: &PassDesc) -> BackendResult<(Option<u64>, u64)> {
        let cpu_start = Instant::now();
        let pass_pipe = self
            .pipelines
            .get(&pass.pipeline)
            .ok_or_else(|| BackendError::invalid("unknown pass pipeline"))?;
        let is_shadow =
            !pass_pipe.resolved.desc.depth_only && (pass_pipe.resolved.desc.fragment.is_none() || pass_pipe.resolved.desc.cut);

        if let Some(r) = self.push_ring.as_mut() {
            r.reset();
        }
        if let Some(r) = self.desc_ring.as_mut() {
            r.reset();
        }
        if let Some(r) = self.vb_table_ring.as_mut() {
            r.reset();
        }

        if is_shadow {
            let (side, z_va, z_bytes, htile_info) = {
                let sh = self
                    .shadows
                    .get(&pass.shadow)
                    .ok_or_else(|| BackendError::invalid("unknown shadow target"))?;
                (
                    sh.side_or_w,
                    sh.z_va,
                    sh.z_bytes,
                    sh.htile.as_ref().map(|h| (h.va, h.bytes)),
                )
            };

            let mut encoded = Vec::with_capacity(pass.draws.len());
            let mut shadow_cache = SubpassEncodeCache::default();
            for draw in &pass.draws {
                let pid = draw.pipeline.unwrap_or(pass.pipeline);
                encoded.push(self.encode_draw(
                    pass,
                    draw,
                    pid,
                    SubpassKind::Shadow,
                    Kept::All,
                    &mut shadow_cache,
                )?);
            }

            let timestamps = if self.timing_enabled {
                Some((self.ts_slot_va(0)?, self.ts_slot_va(1)?))
            } else {
                None
            };
            let dw = emit_subpass_pm4(&SubpassPm4Spec {
                target: self.target,
                rings_va: self.rings_va,
                width: side,
                height: side,
                viewport: None,
                color_attachments: Vec::new(),
                depth_stencil: Some(d32_depth_attachment(z_va, side, side)),
                depth_htile: htile_info.map(|(va, _)| DepthHtile {
                    va,
                    clear_depth: 1.0,
                    decompress: false,
                }),
                pre_clears: vec![depth_clear_op(self.target, z_va, z_bytes, htile_info, 1.0)],
                timestamps,
                draws: encoded,
            })
            .map_err(BackendError::runtime)?;

            self.submit_ib(&dw)?;
            if let Some(sh) = self.shadows.get_mut(&pass.shadow) {
                sh.drawn = true;
            }
            if self.timing_enabled {
                push_sample(&mut self.cpu_parts[0], cpu_start.elapsed().as_micros() as u64);
                self.record_gpu_pass_us(0, 0, 1);
            }
            return Ok((self.last_scene_us, self.pipelines_made));
        }

        // Scene pass: upload frame UBO and optional lamps UBO (zero-padded).
        if let Some(fubo) = self.frame_ubo.as_mut() {
            let slice = fubo.mapped.as_mut_slice();
            slice[..MAX_FRAME_CONSTANTS].fill(0);
            let n = pass.frame_constants.len().min(MAX_FRAME_CONSTANTS);
            slice[..n].copy_from_slice(&pass.frame_constants[..n]);
        }
        if let Some(lubo) = self.lamps_ubo.as_mut() {
            let slice = lubo.mapped.as_mut_slice();
            slice[..MAX_LIGHT_TABLE].fill(0);
            if let Some(lights) = &pass.lights {
                let n = lights.table.len().min(MAX_LIGHT_TABLE);
                slice[..n].copy_from_slice(&lights.table[..n]);
            }
        }

        let kept = Kept::for_mode(self.readback, pass.show.is_some());
        let (
            w,
            h,
            rw,
            rh,
            colour_va,
            colour_pitch,
            shown_va,
            shown_pitch,
            vis_va,
            vis_pitch,
            z_va,
            z_bytes,
            htile_info,
        ) = {
            let s = self
                .surface
                .as_ref()
                .ok_or_else(|| BackendError::runtime("surface not initialized"))?;
            (
                s.width,
                s.height,
                s.render_width.clamp(1, s.width),
                s.render_height.clamp(1, s.height),
                s.colour.gpu_va(),
                s.colour_pitch,
                s.shown.gpu_va(),
                s.shown_pitch,
                s.visibility.gpu_va(),
                s.visibility_pitch,
                s.depth.z_va,
                s.depth.z_bytes,
                s.depth.htile.as_ref().map(|h| (h.va, h.bytes)),
            )
        };

        let mut ran_show_combined = false;
        if self.visbuf_enabled {
            self.render_scene_visbuf(
                pass,
                kept,
                w,
                h,
                rw,
                rh,
                colour_va,
                colour_pitch,
                shown_va,
                shown_pitch,
                vis_va,
                vis_pitch,
                z_va,
                z_bytes,
                htile_info,
            )?;
        } else {
            // 1. Optional reverse-Z depth pre-pass.
            let ran_prepass = !pass.depth_prepass.is_empty();
            let pre_dw = if ran_prepass {
                let mut pre_draws = Vec::with_capacity(pass.depth_prepass.len());
                let mut pre_cache = SubpassEncodeCache::default();
                for draw in &pass.depth_prepass {
                    let pid = draw
                        .pipeline
                        .ok_or_else(|| BackendError::invalid("depth_prepass draw missing pipeline"))?;
                    pre_draws.push(self.encode_draw(
                        pass,
                        draw,
                        pid,
                        SubpassKind::DepthPrepass,
                        kept,
                        &mut pre_cache,
                    )?);
                }
                let timestamps = if self.timing_enabled {
                    Some((self.ts_slot_va(2)?, self.ts_slot_va(3)?))
                } else {
                    None
                };
                let dw = emit_subpass_pm4(&SubpassPm4Spec {
                    target: self.target,
                    rings_va: self.rings_va,
                    width: w,
                    height: h,
                    viewport: Some((rw, rh)),
                    color_attachments: Vec::new(),
                    depth_stencil: Some(d32_depth_attachment(z_va, w, h)),
                    depth_htile: htile_info.map(|(va, _)| DepthHtile {
                        va,
                        clear_depth: 0.0,
                        decompress: false,
                    }),
                    pre_clears: vec![depth_clear_op(self.target, z_va, z_bytes, htile_info, 0.0)],
                    timestamps,
                    draws: pre_draws,
                })
                .map_err(BackendError::runtime)?;
                Some(dw)
            } else {
                None
            };

            // 2. Scene colour pass.
            // Pre-clear RGBA32F COLOUR on the GPU: DmaFill for all-zero, or write at
            // most a 4 KiB CPU pixel seed and expand across the surface via CP DMA doubling.
            // Safe to seed before submitting `pre_dw` because depth_prepass has no color
            // attachments and never reads or writes `s.colour`.
            let mut pre_clears = Vec::new();
            if kept != Kept::Shown {
                if pass.clear == [0.0; 4] {
                    pre_clears.push(PreClearOp::DmaFill {
                        va: colour_va,
                        bytes: u64::from(colour_pitch) * u64::from(h),
                        value: 0,
                    });
                } else if let Some(s) = self.surface.as_mut() {
                    let mut px = [0u8; 16];
                    for (i, &c) in pass.clear.iter().enumerate() {
                        px[i * 4..i * 4 + 4].copy_from_slice(&c.to_le_bytes());
                    }
                    let dst = s.colour.mapped.as_mut_slice();
                    let pitch = s.colour_pitch as usize;
                    let total_bytes = pitch.saturating_mul(h as usize);
                    if pitch.is_multiple_of(16) && total_bytes >= 16 && total_bytes <= dst.len() {
                        let seed_bytes = (total_bytes.min(4096) / 16) * 16;
                        for chunk in dst[..seed_bytes].as_chunks_mut::<16>().0 {
                            *chunk = px;
                        }
                        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
                        pre_clears.push(PreClearOp::DmaRepeatSeed {
                            va: colour_va,
                            seed_bytes: seed_bytes as u64,
                            total_bytes: total_bytes as u64,
                        });
                    } else {
                        for y in 0..(h as usize) {
                            let row = &mut dst[y * pitch..y * pitch + (w as usize) * 16];
                            for chunk in row.as_chunks_mut::<16>().0 {
                                *chunk = px;
                            }
                        }
                    }
                }
            }
            if kept == Kept::All || kept == Kept::Shown {
                pre_clears.push(PreClearOp::DmaFill {
                    va: shown_va,
                    bytes: u64::from(shown_pitch) * u64::from(h),
                    value: clear_shown_word(pass.clear),
                });
            }
            if kept == Kept::All {
                pre_clears.push(PreClearOp::DmaFill {
                    va: vis_va,
                    bytes: u64::from(vis_pitch) * u64::from(h),
                    value: 0,
                });
            }
            if !ran_prepass {
                pre_clears.push(depth_clear_op(self.target, z_va, z_bytes, htile_info, 0.0));
            }

            let mut shown_check = Vec::with_capacity(pass.draws.len());
            for draw in &pass.draws {
                let pid = draw.pipeline.unwrap_or(pass.pipeline);
                let pipe = self
                    .pipelines
                    .get(&pid)
                    .ok_or_else(|| BackendError::invalid("unknown scene draw pipeline"))?;
                shown_check.push((&pipe.resolved.desc, pipe.resolved.fragment.as_ref()));
            }
            let lean_shown_remapped =
                resolve_lean_shown_remapped(kept, shown_check).map_err(BackendError::invalid)?;

            let mut scene_draws = Vec::with_capacity(pass.draws.len());
            let mut scene_cache = SubpassEncodeCache::default();
            for draw in &pass.draws {
                let pid = draw.pipeline.unwrap_or(pass.pipeline);
                scene_draws.push(self.encode_draw(
                    pass,
                    draw,
                    pid,
                    SubpassKind::SceneColour {
                        kept,
                        lean_shown_remapped,
                    },
                    kept,
                    &mut scene_cache,
                )?);
            }

            let timestamps = if self.timing_enabled {
                Some((self.ts_slot_va(4)?, self.ts_slot_va(5)?))
            } else {
                None
            };
            let scene_dw = emit_subpass_pm4(&SubpassPm4Spec {
                target: self.target,
                rings_va: self.rings_va,
                width: w,
                height: h,
                viewport: Some((rw, rh)),
                color_attachments: scene_color_attachments(
                    kept,
                    w,
                    h,
                    colour_va,
                    colour_pitch,
                    shown_va,
                    shown_pitch,
                    vis_va,
                    vis_pitch,
                    lean_shown_remapped,
                ),
                depth_stencil: Some(d32_depth_attachment(z_va, w, h)),
                depth_htile: htile_info.map(|(va, _)| DepthHtile {
                    va,
                    clear_depth: 0.0,
                    decompress: false,
                }),
                pre_clears,
                timestamps,
                draws: scene_draws,
            })
            .map_err(BackendError::runtime)?;

            // 3. Encode optional show pass upfront so prepass + scene + show execute
            // in one combined GPU submission separated by EOP flush-and-wait barriers.
            let show_encoded = if let Some(show_draw) = &pass.show {
                Some(self.encode_show_subpass(pass, show_draw, kept, w, h, shown_va, shown_pitch)?)
            } else {
                None
            };

            const EOP_BARRIER_PADDED_DWORDS: usize =
                atrium_rdna4_cmd::Blob::EOP_FLUSH_AND_WAIT_DWORDS.next_multiple_of(8);
            let barrier_count =
                usize::from(pre_dw.is_some()) + usize::from(show_encoded.is_some());
            let total_dw = pre_dw.as_ref().map_or(0, Vec::len)
                + scene_dw.len()
                + show_encoded.as_ref().map_or(0, |(dw, _)| dw.len())
                + barrier_count * EOP_BARRIER_PADDED_DWORDS;
            let mut show_submit_us: u64 = 0;
            if total_dw <= MAX_COMBINED_IB_DWORDS {
                let mut combined = Vec::with_capacity(total_dw);
                if let Some(ref dw) = pre_dw {
                    combined.extend_from_slice(dw);
                    self.append_eop_barrier(&mut combined)?;
                }
                combined.extend_from_slice(&scene_dw);
                if let Some((ref dw, _)) = show_encoded {
                    self.append_eop_barrier(&mut combined)?;
                    combined.extend_from_slice(dw);
                }
                self.submit_ib(&combined)?;
            } else {
                if let Some(ref dw) = pre_dw {
                    self.submit_ib(dw)?;
                }
                self.submit_ib(&scene_dw)?;
                if let Some((ref dw, _)) = show_encoded {
                    let submit_start = Instant::now();
                    self.submit_ib(dw)?;
                    show_submit_us = submit_start.elapsed().as_micros() as u64;
                }
            }

            if pre_dw.is_some() {
                self.record_gpu_pass_us(1, 2, 3);
            }
            self.record_gpu_pass_us(2, 4, 5);
            if let Some((_, encode_us)) = show_encoded {
                ran_show_combined = true;
                if self.timing_enabled {
                    push_sample(
                        &mut self.cpu_parts[2],
                        encode_us.saturating_add(show_submit_us),
                    );
                    self.record_gpu_pass_us(3, 6, 7);
                }
            }
        }

        // 3. Optional show presentation pass (`COLOUR` -> `SHOWN`) for VisBuf mode
        // (forward mode already executed `show` in the combined IB above).
        if let Some(show_draw) = &pass.show {
            if !ran_show_combined {
                let (show_dw, encode_us) =
                    self.encode_show_subpass(pass, show_draw, kept, w, h, shown_va, shown_pitch)?;
                let submit_start = Instant::now();
                self.submit_ib(&show_dw)?;
                if self.timing_enabled {
                    let total_us =
                        encode_us.saturating_add(submit_start.elapsed().as_micros() as u64);
                    push_sample(&mut self.cpu_parts[2], total_us);
                    self.record_gpu_pass_us(3, 6, 7);
                }
            }
        } else {
            if (rw < w || rh < h) && (kept == Kept::All || kept == Kept::Shown) {
                if let Some(s) = self.surface.as_mut() {
                    // Reverse-order in-place upscale from [0..rw, 0..rh] into [0..w, 0..h]
                    // with zero allocation: since rw <= w and rh <= h, src_x <= x and src_y <= y.
                    let dst = s.shown.mapped.as_mut_slice();
                    let pitch = s.shown_pitch as usize;
                    let wu = w as usize;
                    let hu = h as usize;
                    let rwu = rw as usize;
                    let rhu = rh as usize;
                    for y in (0..hu).rev() {
                        let sy = (y * rhu) / hu;
                        for x in (0..wu).rev() {
                            let sx = (x * rwu) / wu;
                            let src_off = sy * pitch + sx * 4;
                            let dst_off = y * pitch + x * 4;
                            if src_off != dst_off && dst_off + 4 <= dst.len() && src_off + 4 <= dst.len() {
                                let px = [
                                    dst[src_off],
                                    dst[src_off + 1],
                                    dst[src_off + 2],
                                    dst[src_off + 3],
                                ];
                                dst[dst_off..dst_off + 4].copy_from_slice(&px);
                            }
                        }
                    }
                }
            }
            if self.timing_enabled {
                push_sample(&mut self.cpu_parts[2], 0);
            }
        }

        let scene_us = cpu_start.elapsed().as_micros() as u64;
        self.last_scene_us = Some(scene_us);
        self.read_as = Some(self.readback);
        self.shown_written = self.readback == ReadbackMode::Shown || pass.show.is_some();
        if self.timing_enabled {
            push_sample(&mut self.cpu_parts[1], scene_us);
        }
        Ok((self.last_scene_us, self.pipelines_made))
    }

    fn read_colour(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        let s = self
            .surface
            .as_ref()
            .ok_or_else(|| BackendError::runtime("surface not initialized"))?;
        read_linear_stripe(
            s.colour.mapped.as_slice(),
            s.width,
            s.colour_pitch,
            16,
            start_row,
            row_count,
        )
    }

    fn read_visibility(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        let s = self
            .surface
            .as_ref()
            .ok_or_else(|| BackendError::runtime("surface not initialized"))?;
        read_linear_stripe(
            s.visibility.mapped.as_slice(),
            s.width,
            s.visibility_pitch,
            8,
            start_row,
            row_count,
        )
    }

    fn read_shown(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe> {
        let started = Instant::now();
        let (stripe, height) = {
            let s = self
                .surface
                .as_ref()
                .ok_or_else(|| BackendError::runtime("surface not initialized"))?;
            let stripe = if self.shown_written {
                read_linear_stripe(
                    s.shown.mapped.as_slice(),
                    s.width,
                    s.shown_pitch,
                    4,
                    start_row,
                    row_count,
                )?
            } else {
                // Fallback when neither ReadbackMode::Shown nor a show draw wrote `s.shown`.
                if row_count == 0 {
                    return Err(BackendError::invalid("readback row_count must be > 0"));
                }
                let end_row = start_row
                    .checked_add(row_count)
                    .ok_or_else(|| BackendError::invalid("readback row range overflow"))?;
                if end_row > s.height {
                    return Err(BackendError::invalid("readback row range out of bounds"));
                }
                let wu = s.width as usize;
                let hu = s.height as usize;
                let rwu = s.render_width.clamp(1, s.width) as usize;
                let rhu = s.render_height.clamp(1, s.height) as usize;
                let pitch = s.colour_pitch as usize;
                let src = s.colour.mapped.as_slice();
                let mut data = Vec::with_capacity((wu * (row_count as usize)) * 4);
                for y in (start_row as usize)..(end_row as usize) {
                    let sy = if rhu < hu { (y * rhu) / hu } else { y };
                    let row_base = sy
                        .checked_mul(pitch)
                        .ok_or_else(|| BackendError::invalid("colour row offset overflow"))?;
                    for x in 0..wu {
                        let sx = if rwu < wu { (x * rwu) / wu } else { x };
                        let off = row_base
                            .checked_add(sx * 16)
                            .ok_or_else(|| BackendError::invalid("colour pixel offset overflow"))?;
                        let px = src
                            .get(off..off + 16)
                            .ok_or_else(|| BackendError::invalid("colour readback out of bounds"))?;
                        let r = f32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                        let g = f32::from_le_bytes([px[4], px[5], px[6], px[7]]);
                        let b = f32::from_le_bytes([px[8], px[9], px[10], px[11]]);
                        data.push(shown_byte(r));
                        data.push(shown_byte(g));
                        data.push(shown_byte(b));
                        data.push(255);
                    }
                }
                ReadbackStripe {
                    start_row,
                    row_count,
                    row_stride_bytes: s.width * 4,
                    data,
                }
            };
            (stripe, s.height)
        };
        if self.timing_enabled
            && self.shown_written
            && start_row.saturating_add(row_count) == height
        {
            push_sample(&mut self.cpu_parts[3], started.elapsed().as_micros() as u64);
        }
        Ok(stripe)
    }

    fn export_share(
        &mut self,
        target: ShareTarget,
        transport_supports_fdpass: bool,
    ) -> BackendResult<ShareExport> {
        let s = self
            .surface
            .as_ref()
            .ok_or_else(|| BackendError::runtime("surface not initialized"))?;
        let (alloc, stride_bytes, format, exportable) = match target {
            ShareTarget::Shown => (
                &s.shown,
                s.shown_pitch,
                ShareFormat::Rgba8Unorm,
                s.shown_exportable,
            ),
            ShareTarget::Colour => (
                &s.colour,
                s.colour_pitch,
                ShareFormat::Rgba32F,
                s.colour_exportable,
            ),
        };
        let fd = if transport_supports_fdpass && exportable {
            match alloc.bo.export_share() {
                Ok(fd) => Some(fd),
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOTTY) | Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP)
                    ) =>
                {
                    None
                }
                Err(e) => {
                    return Err(BackendError::runtime(format!("Bo::export_share failed: {e}")));
                }
            }
        } else {
            None
        };
        Ok(ShareExport {
            width: s.width,
            height: s.height,
            stride_bytes,
            size_bytes: alloc.size(),
            format,
            fd,
        })
    }

    fn set_timing(
        &mut self,
        enabled: bool,
        calibrate_gpu: bool,
    ) -> BackendResult<Option<GpuTimestampInfo>> {
        self.timing_enabled = enabled;
        if calibrate_gpu {
            // Prefer ABI v3 CLOCK_CALIBRATE ('A', 89) when supported by the kernel
            // (reads always-on GPU refclk without waking GFXOFF); fall back cleanly
            // to the Stage 1 PM4 calibration path on pre-v3 kernels.
            const MAX_CALIBRATION_DEVIATION_NS: u64 = 5_000_000;
            let ts_mask: u64 = match self.timestamp_info.valid_bits {
                0 | 64.. => u64::MAX,
                bits => (1u64 << bits) - 1,
            };
            let calibrated_via_v3 = {
                // SAFETY: `self.gpu` is owned by `GpuBackend` and remains valid for `&self`.
                let gpu = unsafe { &*self.gpu };
                match gpu.clock_calibrate() {
                    Ok(a) if a.out_max_deviation_ns <= MAX_CALIBRATION_DEVIATION_NS => {
                        std::thread::sleep(Duration::from_millis(50));
                        match gpu.clock_calibrate() {
                            Ok(b)
                                if b.out_cpu_ns > a.out_cpu_ns
                                    && b.out_max_deviation_ns <= MAX_CALIBRATION_DEVIATION_NS =>
                            {
                                let cpu_delta_ns = (b.out_cpu_ns - a.out_cpu_ns) as f64;
                                let raw_delta =
                                    b.out_gpu_timestamp.wrapping_sub(a.out_gpu_timestamp) & ts_mask;
                                let gpu_delta_ns =
                                    (raw_delta as f64) * (self.timestamp_info.period_ns as f64);
                                if cpu_delta_ns > 0.0 && gpu_delta_ns > 0.0 {
                                    self.timestamp_info.calibration_ratio =
                                        Some(gpu_delta_ns / cpu_delta_ns);
                                    true
                                } else {
                                    false
                                }
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                }
            };
            if !calibrated_via_v3 {
                // Positive-control calibration without touching pass sample counts!
                let cal_va = self.ts_slot_va(8)?;
                let dw = emit_timestamp_calibration_pm4(cal_va).map_err(BackendError::runtime)?;
                let a_before = Instant::now();
                self.submit_ib(&dw)?;
                let a_after = Instant::now();
                let ts_a = self.read_ts_slot(8)?;

                std::thread::sleep(Duration::from_millis(50));

                let b_before = Instant::now();
                self.submit_ib(&dw)?;
                let b_after = Instant::now();
                let ts_b = self.read_ts_slot(8)?;

                let cpu_before = b_before.duration_since(a_before).as_nanos() as f64;
                let cpu_after = b_after.duration_since(a_after).as_nanos() as f64;
                let cpu_delta_ns = 0.5 * (cpu_before + cpu_after);
                let gpu_delta_ns =
                    (ts_b.wrapping_sub(ts_a) as f64) * (self.timestamp_info.period_ns as f64);
                if cpu_delta_ns > 0.0 && gpu_delta_ns > 0.0 {
                    self.timestamp_info.calibration_ratio = Some(gpu_delta_ns / cpu_delta_ns);
                }
            }
        }
        Ok(Some(self.timestamp_info))
    }

    fn get_timing(&self) -> TimingSnapshot {
        let cpu_parts = if self.timing_enabled {
            Some([
                summarize_percentiles(&self.cpu_parts[0]),
                summarize_percentiles(&self.cpu_parts[1]),
                summarize_percentiles(&self.cpu_parts[2]),
                summarize_percentiles(&self.cpu_parts[3]),
            ])
        } else {
            None
        };
        let gpu_parts = if self.timing_enabled {
            Some(GpuParts {
                shadow: summarize_percentiles(&self.gpu_parts[0]),
                depth_prepass: summarize_percentiles(&self.gpu_parts[1]),
                scene_colour: summarize_percentiles(&self.gpu_parts[2]),
                show: summarize_percentiles(&self.gpu_parts[3]),
            })
        } else {
            None
        };
        TimingSnapshot {
            cpu_parts,
            gpu_parts,
            timestamp_info: Some(self.timestamp_info),
            last_scene_us: self.last_scene_us,
            pipelines_made: self.pipelines_made,
        }
    }
}

fn align_up_u64(val: u64, align: u64) -> BackendResult<u64> {
    val.checked_next_multiple_of(align)
        .ok_or_else(|| BackendError::runtime("GPU VA alignment overflow"))
}

fn read_linear_stripe(
    src: &[u8],
    width: u32,
    pitch_bytes: u32,
    bpp: u32,
    start_row: u32,
    row_count: u32,
) -> BackendResult<ReadbackStripe> {
    let row_bytes = (width as usize)
        .checked_mul(bpp as usize)
        .ok_or_else(|| BackendError::runtime("readback row_bytes overflow"))?;
    let total = row_bytes
        .checked_mul(row_count as usize)
        .ok_or_else(|| BackendError::runtime("readback total bytes overflow"))?;
    let mut data = Vec::with_capacity(total);
    let pitch = pitch_bytes as usize;
    for r in 0..(row_count as usize) {
        let y = (start_row as usize)
            .checked_add(r)
            .ok_or_else(|| BackendError::runtime("readback row index overflow"))?;
        let off = y
            .checked_mul(pitch)
            .ok_or_else(|| BackendError::runtime("readback src offset overflow"))?;
        let end = off
            .checked_add(row_bytes)
            .ok_or_else(|| BackendError::runtime("readback src end overflow"))?;
        let row = src
            .get(off..end)
            .ok_or_else(|| BackendError::runtime("readback src row out of bounds"))?;
        data.extend_from_slice(row);
    }
    Ok(ReadbackStripe {
        start_row,
        row_count,
        row_stride_bytes: row_bytes as u32,
        data,
    })
}
