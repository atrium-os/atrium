//! atrium-rdna4-cmd — GFX12 command blobs.
//!
//! Builds the opaque blob that GPU ABI v2.1 §5.7 executes by reference (and
//! that the R9700 oracle runner submits through the stock amdgpu driver).
//! Register offsets and fields come from `regs.rs`, generated from Linux's
//! MIT-licensed GFX12 headers (`spec/`). This crate never hard-codes an offset.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod descriptors;
pub mod gfx10;
pub mod graphics;
pub mod regs;
use regs::Reg;

/// Dword offset of the GC register segment 0 in the MMIO map. Taken from the
/// IP-discovery table of GC 12.0.x parts; the R9700 runner reads the live value
/// from sysfs and records it with every result, so a mismatch is caught.
pub const GC_BASE_SEG0: u32 = 0x1260;
/// First dword of the SH (persistent shader state) register window that
/// `SET_SH_REG` offsets are relative to.
pub const SH_REG_START: u32 = 0x2c00;

/// PM4 type-3 opcodes used here.
pub mod op {
    /// No-op / padding.
    pub const NOP: u32 = 0x10;
    /// Set indirect buffer or shader base address (`BASE_INDEX`, `va_lo`, `va_hi`).
    pub const SET_BASE: u32 = 0x11;
    /// Launch a compute grid.
    pub const DISPATCH_DIRECT: u32 = 0x15;
    /// Launch a compute grid with dimensions read from GPU memory.
    pub const DISPATCH_INDIRECT: u32 = 0x16;
    /// Set index buffer element count bound for indirect indexed draws.
    pub const INDEX_BUFFER_SIZE: u32 = 0x13;
    /// Non-indexed indirect draw.
    pub const DRAW_INDIRECT: u32 = 0x24;
    /// Indexed indirect draw.
    pub const DRAW_INDEX_INDIRECT: u32 = 0x25;
    /// Set index buffer GPU VA for indirect indexed draws.
    pub const INDEX_BASE: u32 = 0x26;
    /// Indexed draw with explicit index buffer VA.
    pub const DRAW_INDEX_2: u32 = 0x27;
    /// Set context shadowing / loading control.
    pub const CONTEXT_CONTROL: u32 = 0x28;
    /// Load the CP's clear-state buffer into the context registers (GFX10).
    pub const CLEAR_STATE: u32 = 0x12;
    /// Set index buffer element size (`VGT_INDEX_16` / `VGT_INDEX_32`).
    pub const INDEX_TYPE: u32 = 0x2a;
    /// Non-indexed multi-draw indirect (supports indirect count and `gl_DrawID`).
    pub const DRAW_INDIRECT_MULTI: u32 = 0x2c;
    /// Non-indexed draw with hardware-generated sequential indices.
    pub const DRAW_INDEX_AUTO: u32 = 0x2d;
    /// Set instance count for subsequent draw packets.
    pub const NUM_INSTANCES: u32 = 0x2f;
    /// Indexed multi-draw indirect (supports indirect count and `gl_DrawID`).
    pub const DRAW_INDEX_INDIRECT_MULTI: u32 = 0x38;
    /// Stall CP ME/PFP until a register or memory word satisfies a comparison.
    pub const WAIT_REG_MEM: u32 = 0x3c;
    /// Stall the GFX PFP (Prefetch Parser) until ME (Micro-Engine) drains.
    pub const PFP_SYNC_ME: u32 = 0x42;
    /// A pipeline event without a memory write.
    pub const EVENT_WRITE: u32 = 0x46;
    /// End-of-pipe event with a memory write.
    pub const RELEASE_MEM: u32 = 0x49;
    /// CP DMA copy or constant fill.
    pub const DMA_DATA: u32 = 0x50;
    /// Wait for and invalidate / write back caches.
    pub const ACQUIRE_MEM: u32 = 0x58;
    /// Write context registers (`0x28000` base).
    pub const SET_CONTEXT_REG: u32 = 0x69;
    /// Write SH registers (`0x0b000` / `0x2c00` dword base).
    pub const SET_SH_REG: u32 = 0x76;
    /// Write user-config registers (`0x30000` base).
    pub const SET_UCONFIG_REG: u32 = 0x79;
    /// Write indexed user-config registers.
    pub const SET_UCONFIG_REG_INDEX: u32 = 0x7a;
    /// Write indexed SH registers (e.g. CU masks).
    pub const SET_SH_REG_INDEX: u32 = 0x9b;
}

/// Absolute dword address of a GC register.
pub fn abs(r: Reg) -> u32 {
    assert_eq!(r.base_idx, 0, "only GC segment 0 is mapped so far");
    GC_BASE_SEG0 + r.offset
}

/// A command blob under construction.
#[derive(Default, Debug, Clone)]
pub struct Blob {
    /// The dwords.
    pub dw: Vec<u32>,
    compute: bool,
}

#[inline]
pub(crate) fn checked_type3_header(compute: bool, opcode: u32, body: usize) -> Option<u32> {
    if !(1..=0x3fff).contains(&body) || opcode > 0xff {
        return None;
    }
    Some((3 << 30) | (((body as u32) - 1) << 16) | (opcode << 8) | if compute { 1 << 1 } else { 0 })
}

#[inline]
pub(crate) fn checked_pad_chunk(len: usize, align: usize) -> usize {
    if align <= 1 {
        return 0;
    }
    let rem = len % align;
    if rem == 0 {
        0
    } else {
        (align - rem).min(0x4000)
    }
}

#[inline]
pub(crate) fn checked_dma_advance(va: u64, chunk: u64) -> Option<u64> {
    va.checked_add(chunk)
}

impl Blob {
    /// A blob for a compute queue (sets the PM4 shader-type bit).
    pub fn compute() -> Self {
        Blob { dw: Vec::new(), compute: true }
    }

    /// True if this blob targets a compute queue (sets PM4 shader-type bit 1).
    pub fn is_compute(&self) -> bool {
        self.compute
    }

    /// Type-3 header for `opcode` with `body` dwords following.
    pub fn header(&self, opcode: u32, body: usize) -> u32 {
        checked_type3_header(self.compute, opcode, body).expect("valid PM4 type-3 header")
    }

    /// Append a packet.
    pub fn packet(&mut self, opcode: u32, body: &[u32]) -> &mut Self {
        let h = self.header(opcode, body.len());
        self.dw.push(h);
        self.dw.extend_from_slice(body);
        self
    }

    /// Write consecutive SH registers starting at `first`.
    pub fn set_sh(&mut self, first: Reg, values: &[u32]) -> &mut Self {
        let a = abs(first);
        assert!(a >= SH_REG_START && a < SH_REG_START + 0x400, "{first:?} is not an SH register");
        let mut body = vec![a - SH_REG_START];
        body.extend_from_slice(values);
        self.packet(op::SET_SH_REG, &body)
    }

    /// Pad with NOPs to a multiple of `align` dwords (IBs are padded to 8).
    pub fn pad(&mut self, align: usize) -> &mut Self {
        loop {
            let left = checked_pad_chunk(self.dw.len(), align);
            if left == 0 {
                break;
            }
            if left == 1 {
                self.dw.push(0xffff_1000); // type-2 style filler the CP skips
            } else {
                let h = self.header(op::NOP, left - 1);
                self.dw.push(h);
                self.dw.extend(std::iter::repeat(0).take(left - 1));
            }
        }
        self
    }

    /// Finish an Atrium compute submission by writing 1 to its 64-bit fence.
    /// On silicon the driver appends its own interrupting fence. Gpusim
    /// delivers the completion interrupt from this packet instead.
    pub fn finish_compute(&mut self, fence_va: u64, is_gpusim: bool) {
        let lo = fence_va as u32;
        let hi = (fence_va >> 32) as u32;
        if is_gpusim {
            self.packet(op::RELEASE_MEM, &[5 << 8, (2 << 29) | (2 << 24), lo, hi, 1, 0]);
        } else {
            // GFX12 CACHE_FLUSH_AND_INV_TS_EVENT, end of pipe, GL2 writeback.
            let eop = 1 << 22 | 1 << 21 | 3 << 25 | 5 << 8 | 0x14;
            // The silicon packet occupies eight dwords, including INT_CTXID.
            self.packet(op::RELEASE_MEM, &[eop, 2 << 29, lo, hi, 1, 0, 0]);
        }
    }

    /// Write the 64-bit GPU timestamp to `va` once all earlier work in the
    /// queue has finished (RELEASE_MEM, BOTTOM_OF_PIPE_TS, data = timestamp,
    /// sent after write confirm). Ticks run at the device's counter
    /// frequency (amdgpu `gpu_counter_freq`).
    pub fn timestamp(&mut self, va: u64) -> &mut Self {
        assert_eq!(va & 7, 0, "timestamp VA must be 8-byte aligned");
        const BOTTOM_OF_PIPE_TS: u32 = 0x28;
        let event = BOTTOM_OF_PIPE_TS | (5 << 8); // EVENT_INDEX 5: end-of-pipe
        let sel = (3 << 29) | (3 << 24); // DATA_SEL timestamp, INT_SEL after write confirm, DST_SEL memory
        self.packet(op::RELEASE_MEM, &[event, sel, va as u32, (va >> 32) as u32, 0, 0, 0])
    }

    /// Write the 64-bit GPU clock counter timestamp (`DATA_SEL = 3`, `INT_SEL = 0`,
    /// no interrupt) to `va` via GFX12 7-dword `RELEASE_MEM`.
    ///
    /// When `flush_caches` is `true`, emits `CACHE_FLUSH_AND_INV_TS_EVENT` (`0x14`)
    /// with GL2 writeback/invalidate and forward sequential ordering; otherwise
    /// emits `BOTTOM_OF_PIPE_TS` (`0x28`).
    pub fn write_timestamp(
        &mut self,
        va: u64,
        flush_caches: bool,
    ) -> Result<&mut Self, &'static str> {
        if va == 0 || (va & 7) != 0 || va.checked_add(8).is_none_or(|end| end > VA_LIMIT) {
            return Err("timestamp VA must be non-zero, 8-byte aligned, within 48-bit VA space");
        }
        const CACHE_FLUSH_AND_INV_TS_EVENT: u32 = 0x14;
        const BOTTOM_OF_PIPE_TS: u32 = 0x28;
        let event = if flush_caches {
            // GL2_INV (1<<20) | GL2_WB (1<<21) | SEQ_FORWARD (1<<22) | TEMPORAL_LU (3<<25) | EVENT_INDEX(5)
            (1 << 20) | (1 << 21) | (1 << 22) | (3 << 25) | (5 << 8) | CACHE_FLUSH_AND_INV_TS_EVENT
        } else {
            BOTTOM_OF_PIPE_TS | (5 << 8)
        };
        // DATA_SEL = 3 (64-bit GPU clock counter), INT_SEL = 0 (no interrupt), DST_SEL = 0 (MC).
        let sel = 3 << 29;
        self.packet(
            op::RELEASE_MEM,
            &[event, sel, va as u32, (va >> 32) as u32, 0, 0, 0],
        );
        Ok(self)
    }

    /// Number of dwords appended by [`Blob::eop_flush_and_wait`] (8 + 7 + 8).
    pub const EOP_FLUSH_AND_WAIT_DWORDS: usize = 23;

    /// Emit a full end-of-pipe CB/DB/GL2 writeback barrier that stalls CP ME
    /// before subsequent draws or texture fetches read prior render targets:
    /// 1. `RELEASE_MEM` (`CACHE_FLUSH_AND_INV_TS_EVENT`, `EVENT_INDEX = 5`,
    ///    `GL2_INV | GL2_WB | GCR_SEQ | CACHE_POLICY = 3`, `DATA_SEL = 1`)
    ///    writes the 32-bit `seq` value to `scratch_va` only after all prior
    ///    CB/DB/GL2 flushes drain to memory.
    /// 2. `WAIT_REG_MEM` (`FUNCTION = 3` EQUAL, `MEM_SPACE = 1`, `ENGINE_SEL = 0` ME)
    ///    polls `scratch_va` until `*(u32*)scratch_va == seq`.
    /// 3. `ACQUIRE_MEM` (`acquire_all`) invalidates GLI/GLM/GLK/GLV/GL1/GL2
    ///    once EOP writeback is confirmed complete.
    pub fn eop_flush_and_wait(
        &mut self,
        scratch_va: u64,
        seq: u32,
    ) -> Result<&mut Self, &'static str> {
        if scratch_va == 0
            || (scratch_va & 7) != 0
            || scratch_va.checked_add(8).is_none_or(|end| end > VA_LIMIT)
        {
            return Err(
                "EOP barrier scratch VA must be non-zero, 8-byte aligned, within 48-bit VA space",
            );
        }
        const CACHE_FLUSH_AND_INV_TS_EVENT: u32 = 0x14;
        // GL2_INV (1<<20) | GL2_WB (1<<21) | GCR_SEQ (1<<22) | CACHE_POLICY(3) (3<<25) | EVENT_INDEX(5)
        let event =
            (1 << 20) | (1 << 21) | (1 << 22) | (3 << 25) | (5 << 8) | CACHE_FLUSH_AND_INV_TS_EVENT;
        // DATA_SEL = 1 (32-bit immediate), INT_SEL = 0 (no interrupt), DST_SEL = 0 (MC).
        let sel = 1 << 29;
        let lo = scratch_va as u32;
        let hi = (scratch_va >> 32) as u32;
        self.packet(op::RELEASE_MEM, &[event, sel, lo, hi, seq, 0, 0]);
        // FUNCTION = 3 (EQUAL), MEM_SPACE = 1 (memory), ENGINE_SEL = 0 (ME).
        let wait_info = 3u32 | (1u32 << 4);
        self.packet(op::WAIT_REG_MEM, &[wait_info, lo, hi, seq, 0xffff_ffff, 4]);
        self.acquire_all();
        Ok(self)
    }

    /// Stall the GFX PFP (Prefetch Parser) until ME (Micro-Engine) finishes all
    /// prior packets (e.g., `CS_PARTIAL_FLUSH` + `ACQUIRE_MEM`) so PFP-fetched
    /// indirect arguments observe GPU shader writes.
    pub fn pfp_sync_me(&mut self) -> &mut Self {
        self.packet(op::PFP_SYNC_ME, &[0])
    }

    /// Wait for every earlier compute dispatch to finish before later
    /// packets run (EVENT_WRITE CS_PARTIAL_FLUSH, EVENT_INDEX 4, as Linux's
    /// soc15d.h encodes it). Follow it with [`Blob::acquire_all`] when the
    /// next dispatch reads what the earlier one wrote.
    pub fn cs_partial_flush(&mut self) -> &mut Self {
        const CS_PARTIAL_FLUSH: u32 = 0x07;
        self.packet(op::EVENT_WRITE, &[CS_PARTIAL_FLUSH | (4 << 8)])
    }

    /// Make memory written before this IB (by the CPU or by earlier work)
    /// visible to the shaders after it: ACQUIRE_MEM over the whole address
    /// range, invalidating the instruction (GLI), scalar (GLK), vector
    /// (GLV), GL1 and GL2 caches, with GL2 and GLM written back first. The
    /// same GCR_CNTL as Linux's `gfx_v12_0_emit_mem_sync` (nvd.h bit
    /// positions). Put it at the start of every IB: SMEM loads and the
    /// instruction fetch go through caches the vector path does not flush.
    pub fn acquire_all(&mut self) -> &mut Self {
        const GLI_INV: u32 = 1 << 0;
        const GLM_WB: u32 = 1 << 4;
        const GLM_INV: u32 = 1 << 5;
        const GLK_INV: u32 = 1 << 7;
        const GLV_INV: u32 = 1 << 8;
        const GL1_INV: u32 = 1 << 9;
        const GL2_INV: u32 = 1 << 14;
        const GL2_WB: u32 = 1 << 15;
        let gcr = GLI_INV | GLM_WB | GLM_INV | GLK_INV | GLV_INV | GL1_INV | GL2_INV | GL2_WB;
        // CP_COHER_CNTL, CP_COHER_SIZE (lo, hi: everything), CP_COHER_BASE
        // (lo, hi), POLL_INTERVAL, GCR_CNTL.
        self.packet(op::ACQUIRE_MEM, &[0, 0xffff_ffff, 0x00ff_ffff, 0, 0, 0xa, gcr])
    }

    /// Scoped GPU-to-GPU barrier: invalidate per-WGP L0/L1 caches (GLK/GLV/GL1)
    /// without evicting the coherent shared L2/Infinity Cache or instruction cache.
    pub fn acquire_l1(&mut self) -> &mut Self {
        const GLK_INV: u32 = 1 << 7;
        const GLV_INV: u32 = 1 << 8;
        const GL1_INV: u32 = 1 << 9;
        let gcr = GLK_INV | GLV_INV | GL1_INV;
        self.packet(op::ACQUIRE_MEM, &[0, 0xffff_ffff, 0x00ff_ffff, 0, 0, 0xa, gcr])
    }

    /// Returns true if this blob's last PM4 packet is [`Blob::acquire_l1`].
    pub fn ends_with_acquire_l1(&self) -> bool {
        const GLK_INV: u32 = 1 << 7;
        const GLV_INV: u32 = 1 << 8;
        const GL1_INV: u32 = 1 << 9;
        let gcr = GLK_INV | GLV_INV | GL1_INV;
        let h = self.header(op::ACQUIRE_MEM, 7);
        self.dw.ends_with(&[h, 0, 0xffff_ffff, 0x00ff_ffff, 0, 0, 0xa, gcr])
    }

    /// Strip a trailing `cs_partial_flush` + `acquire_l1` barrier sequence if present
    /// at the end of this blob so a caller can overlap compute with an independent
    /// render-pass fast clear and re-emit the barrier before dependent draws.
    pub fn strip_trailing_cs_barrier(&mut self) -> (bool, bool) {
        let mut had_l1 = false;
        let mut had_cs_flush = false;
        if self.ends_with_acquire_l1() {
            let new_len = self.dw.len() - 8;
            self.dw.truncate(new_len);
            had_l1 = true;
        }
        let cs_flush_pkt = [self.header(op::EVENT_WRITE, 1), 0x07 | (4 << 8)];
        if self.dw.ends_with(&cs_flush_pkt) {
            let new_len = self.dw.len() - 2;
            self.dw.truncate(new_len);
            had_cs_flush = true;
        }
        (had_cs_flush, had_l1)
    }

    /// Write back dirty L2/MALL lines to memory at IB end so host CPU reads
    /// observe GPU writes without invalidating live shader L2/I$ state mid-IB.
    pub fn wb_l2(&mut self) -> &mut Self {
        const GLM_WB: u32 = 1 << 4;
        const GL2_WB: u32 = 1 << 15;
        let gcr = GLM_WB | GL2_WB;
        self.packet(op::ACQUIRE_MEM, &[0, 0xffff_ffff, 0x00ff_ffff, 0, 0, 0xa, gcr])
    }

    /// Copy `bytes` from `src_va` to `dst_va` through L2 using CP `DMA_DATA`.
    pub fn dma_copy(&mut self, dst_va: u64, src_va: u64, mut bytes: u64) -> &mut Self {
        const DMA_DATA_CP_SYNC: u32 = 1 << 31;
        const DMA_DATA_SRC_SEL_L2: u32 = 3 << 29;
        const DMA_DATA_DST_SEL_L2: u32 = 3 << 20;
        const MAX_CHUNK: u64 = (1 << 26) - 4;
        let ctl = DMA_DATA_CP_SYNC | DMA_DATA_SRC_SEL_L2 | DMA_DATA_DST_SEL_L2;
        let mut src = src_va;
        let mut dst = dst_va;
        while bytes > 0 {
            let chunk = bytes.min(MAX_CHUNK);
            self.packet(
                op::DMA_DATA,
                &[
                    ctl,
                    src as u32,
                    (src >> 32) as u32,
                    dst as u32,
                    (dst >> 32) as u32,
                    chunk as u32,
                ],
            );
            let (Some(next_src), Some(next_dst)) = (checked_dma_advance(src, chunk), checked_dma_advance(dst, chunk)) else {
                break;
            };
            src = next_src;
            dst = next_dst;
            bytes -= chunk;
        }
        self
    }

    /// Fill `bytes` at `dst_va` with repeated `value` using CP `DMA_DATA`.
    pub fn dma_fill(&mut self, dst_va: u64, mut bytes: u64, value: u32) -> &mut Self {
        const DMA_DATA_CP_SYNC: u32 = 1 << 31;
        const DMA_DATA_SRC_SEL_DATA: u32 = 2 << 29;
        const DMA_DATA_DST_SEL_L2: u32 = 3 << 20;
        const MAX_CHUNK: u64 = (1 << 26) - 4;
        let ctl = DMA_DATA_CP_SYNC | DMA_DATA_SRC_SEL_DATA | DMA_DATA_DST_SEL_L2;
        let mut dst = dst_va;
        while bytes > 0 {
            let chunk = bytes.min(MAX_CHUNK);
            self.packet(
                op::DMA_DATA,
                &[
                    ctl,
                    value,
                    0,
                    dst as u32,
                    (dst >> 32) as u32,
                    chunk as u32,
                ],
            );
            let Some(next_dst) = checked_dma_advance(dst, chunk) else {
                break;
            };
            dst = next_dst;
            bytes -= chunk;
        }
        self
    }

    /// Little-endian bytes.
    pub fn bytes(&self) -> Vec<u8> {
        self.dw.iter().flat_map(|d| d.to_le_bytes()).collect()
    }
}

/// Everything one compute dispatch needs.
#[derive(Debug, Clone)]
pub struct Dispatch {
    /// GPU VA of the shader; must be 256-byte aligned.
    pub shader_va: u64,
    /// VGPRs used per thread.
    pub vgprs: u32,
    /// User SGPR values (s0..), at most 16. The workgroup id is not placed
    /// after them: GFX12 loads it into TTMP9 (X) and TTMP7 ({Z, Y}), per the
    /// RDNA4 ISA guide §3.5.3.4 ("CS SGPR Load").
    pub user_sgprs: Vec<u32>,
    /// Threads per workgroup.
    pub threads: [u32; 3],
    /// Workgroups.
    pub groups: [u32; 3],
    /// Wave32 (true) or wave64.
    pub wave32: bool,
    /// Workgroup Processor mode (`WGP_MODE = 1`); safe only without workgroup barriers/LDS.
    pub wgp_mode: bool,
    /// Workgroup-shared memory (LDS) per workgroup, in bytes.
    pub lds_bytes: u32,
    /// Scratch (register spill) memory, if the shader needs any.
    pub scratch: Option<Scratch>,
}

/// A scratch ring: `waves` slots **per shader engine** of `wave_bytes` each, from `va`.
/// The SPI gives each launched wave a slot as its SCRATCH_BASE (RDNA4 ISA guide
/// §3.4.8) and holds back waves while all slots are taken, so `waves` bounds
/// concurrency, not the dispatch size. On a 4-SE GFX12 card (Navi48 / R9700),
/// backing memory MUST be at least `num_se * s.bytes()` (`4 * s.bytes()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scratch {
    /// GPU VA of the ring; 256-byte aligned.
    pub va: u64,
    /// Bytes per wave: dwords per lane × 4 × lanes, rounded up to
    /// [`SCRATCH_WAVE_UNIT`].
    pub wave_bytes: u32,
    /// Wave slots per shader engine in the ring (`1..=MAX_SCRATCH_WAVES_PER_SE`).
    pub waves: u32,
}

/// Bytes per COMPUTE_TMPRING_SIZE.WAVESIZE step: 256 bytes (64 dwords),
/// verified on the R9700 (2026-12-05 via `scratch_layout`, where each wave32
/// dword `k` of lane `t` lands at `(k * 32 + t) * 4`).
pub const SCRATCH_WAVE_UNIT: u32 = 256;

/// Maximum safe `COMPUTE_TMPRING_SIZE.WAVES` (wave slots per shader engine)
/// verified on R9700 silicon (Navi48: 16 CUs/SE × 2 SIMDs × 16 waves = 512).
/// Silicon sweeps showed 0 collisions at 64, 256, and 512, whereas >= 1023
/// wraps/aliases slots even with 4x backing memory.
pub const MAX_SCRATCH_WAVES_PER_SE: u32 = 512;

impl Scratch {
    /// Checked bytes per wave for `dwords_per_lane` of scratch at `lanes` per wave.
    pub fn try_wave_bytes(dwords_per_lane: u32, lanes: u32) -> Result<u32, &'static str> {
        dwords_per_lane
            .checked_mul(4)
            .and_then(|b| b.checked_mul(lanes))
            .and_then(|b| b.checked_next_multiple_of(SCRATCH_WAVE_UNIT))
            .ok_or("scratch wave_bytes overflow")
    }
    /// Bytes per wave for `dwords_per_lane` of scratch at `lanes` per wave.
    pub fn wave_bytes(dwords_per_lane: u32, lanes: u32) -> u32 {
        Self::try_wave_bytes(dwords_per_lane, lanes).expect("scratch wave_bytes overflow")
    }
    /// Ring size in bytes.
    pub fn bytes(&self) -> u64 {
        self.wave_bytes as u64 * self.waves as u64
    }
}

/// Bytes per COMPUTE_PGM_RSRC2.LDS_SIZE step, measured on the R9700
/// (2026-11-04): 512, not the 1 KiB LDS block of the ISA guide §3.3.5.
pub const LDS_SIZE_UNIT: u32 = 512;

/// GPU virtual address ceiling (48-bit VA space).
const VA_LIMIT: u64 = 1 << 48;

/// Everything an indirect compute dispatch needs (group counts read from GPU memory).
///
/// The buffer at `indirect_va` must contain three `u32` values `[groups_x, groups_y, groups_z]`.
#[derive(Debug, Clone)]
pub struct IndirectDispatch {
    /// GPU VA of the shader; must be 256-byte aligned.
    pub shader_va: u64,
    /// VGPRs used per thread.
    pub vgprs: u32,
    /// User SGPR values (s0..), at most 16.
    pub user_sgprs: Vec<u32>,
    /// Threads per workgroup.
    pub threads: [u32; 3],
    /// 4-byte aligned GPU VA of `[groups_x, groups_y, groups_z]` in device memory.
    pub indirect_va: u64,
    /// Wave32 (true) or wave64.
    pub wave32: bool,
    /// Workgroup Processor mode (`WGP_MODE = 1`); safe only without workgroup barriers/LDS.
    pub wgp_mode: bool,
    /// Workgroup-shared memory (LDS) per workgroup, in bytes.
    pub lds_bytes: u32,
    /// Scratch (register spill) memory, if the shader needs any.
    pub scratch: Option<Scratch>,
}

fn emit_compute_state(
    b: &mut Blob,
    shader_va: u64,
    vgprs: u32,
    user_sgprs: &[u32],
    threads: [u32; 3],
    start: [u32; 3],
    wave32: bool,
    wgp_mode: bool,
    lds_bytes: u32,
    scratch: Option<Scratch>,
) {
    use regs::*;
    assert_eq!(shader_va & 0xff, 0, "shader VA must be 256-byte aligned");
    assert!(user_sgprs.len() <= 16);
    assert!(lds_bytes <= 64 * 1024, "LDS is 64 KiB per workgroup");
    let granule = if wave32 { 8 } else { 4 };
    let vgpr_field = (vgprs.max(1) + granule - 1) / granule - 1;
    let rsrc1 = (vgpr_field << compute_pgm_rsrc1::VGPRS_SHIFT)
        // FLOAT_MODE: round to nearest even; denormals preserved for f32 (0x30)
        // and f16/f64 (0xc0). GIR and its interpreter are IEEE with denormals,
        // and the exact f32 division sequence needs them on.
        | (0xf0 << compute_pgm_rsrc1::FLOAT_MODE_SHIFT)
        | (u32::from(wgp_mode) << compute_pgm_rsrc1::WGP_MODE_SHIFT)
        | (1 << compute_pgm_rsrc1::MEM_ORDERED_SHIFT)
        | (1 << compute_pgm_rsrc1::FWD_PROGRESS_SHIFT);
    let rsrc2 = ((user_sgprs.len() as u32) << compute_pgm_rsrc2::USER_SGPR_SHIFT)
        // Local id packed in v0 (X 9:0, Y 19:10, Z 29:20). TIDIG_COMP_CNT = 2
        // makes the SPI write all three; at 0, Y and Z read as 0 (R9700,
        // atrium13: an 8x8 workgroup wrote only its first row).
        | (2 << compute_pgm_rsrc2::TIDIG_COMP_CNT_SHIFT)
        // Workgroup ids: X in TTMP9 always; TGID_Y/Z_EN make the CP load
        // TTMP7 = {Z, Y} too (RDNA4 ISA guide §3.5.3.4).
        | compute_pgm_rsrc2::TGID_X_EN_MASK
        | compute_pgm_rsrc2::TGID_Y_EN_MASK
        | compute_pgm_rsrc2::TGID_Z_EN_MASK
        | (lds_bytes.div_ceil(LDS_SIZE_UNIT) << compute_pgm_rsrc2::LDS_SIZE_SHIFT)
        | if scratch.is_some() { compute_pgm_rsrc2::SCRATCH_EN_MASK } else { 0 };
    b.set_sh(COMPUTE_PGM_LO, &[(shader_va >> 8) as u32, (shader_va >> 40) as u32]);
    b.set_sh(COMPUTE_PGM_RSRC1, &[rsrc1, rsrc2]);
    b.set_sh(COMPUTE_PGM_RSRC3, &[16 << compute_pgm_rsrc3::INST_PREF_SIZE_SHIFT]);
    b.set_sh(COMPUTE_DISPATCH_INTERLEAVE, &[64 << compute_dispatch_interleave::INTERLEAVE_1D_SHIFT]);
    b.set_sh(COMPUTE_RESOURCE_LIMITS, &[0]);
    match scratch {
        Some(s) => {
            assert_eq!(s.va & 0xff, 0, "scratch VA must be 256-byte aligned");
            assert_eq!(s.wave_bytes % SCRATCH_WAVE_UNIT, 0);
            assert!((1..=MAX_SCRATCH_WAVES_PER_SE).contains(&s.waves), "waves={} exceeds per-SE ceiling {}", s.waves, MAX_SCRATCH_WAVES_PER_SE);
            let size = (s.waves << compute_tmpring_size::WAVES_SHIFT)
                | ((s.wave_bytes / SCRATCH_WAVE_UNIT) << compute_tmpring_size::WAVESIZE_SHIFT);
            b.set_sh(COMPUTE_TMPRING_SIZE, &[size]);
            b.set_sh(COMPUTE_DISPATCH_SCRATCH_BASE_LO, &[(s.va >> 8) as u32, (s.va >> 40) as u32 & 0xff]);
        }
        None => {
            b.set_sh(COMPUTE_TMPRING_SIZE, &[0]);
        }
    }
    // All CUs on every shader engine.
    for se in [COMPUTE_STATIC_THREAD_MGMT_SE0, COMPUTE_STATIC_THREAD_MGMT_SE1,
               COMPUTE_STATIC_THREAD_MGMT_SE2, COMPUTE_STATIC_THREAD_MGMT_SE3] {
        b.set_sh(se, &[0xffff_ffff]);
    }
    b.set_sh(COMPUTE_START_X, &start);
    b.set_sh(COMPUTE_NUM_THREAD_X, &threads);
    if !user_sgprs.is_empty() {
        b.set_sh(COMPUTE_USER_DATA_0, user_sgprs);
    }
}

/// Append the state and launch for `d` to `b`.
pub fn emit_dispatch(b: &mut Blob, d: &Dispatch) {
    emit_dispatch_at(b, d, [0; 3]);
}

/// Append only a `DISPATCH_DIRECT` launch packet when the preceding dispatch
/// in `b` already programmed identical compute shader/resource SH state.
pub fn emit_dispatch_direct_only(b: &mut Blob, groups: [u32; 3], start: [u32; 3], wave32: bool) {
    use regs::compute_dispatch_initiator;
    let end: [u32; 3] = std::array::from_fn(|i| {
        start[i]
            .checked_add(groups[i])
            .expect("dispatch workgroup end id overflow")
    });
    let initiator = (1 << compute_dispatch_initiator::COMPUTE_SHADER_EN_SHIFT)
        | if start == [0; 3] { 1 << compute_dispatch_initiator::FORCE_START_AT_000_SHIFT } else { 0 }
        | if wave32 { 1 << compute_dispatch_initiator::CS_W32_EN_SHIFT } else { 0 };
    b.packet(op::DISPATCH_DIRECT, &[end[0], end[1], end[2], initiator]);
}

/// Like [`emit_dispatch`], with the workgroup ids starting at `start`
/// (COMPUTE_START_X/Y/Z, FORCE_START_AT_000 clear): `d.groups` workgroups
/// with ids `start .. start + groups`. Lets a kernel run on a sub-rectangle
/// of its grid without knowing it.
///
/// DISPATCH_DIRECT's dimensions are the end ids (exclusive), not counts, when
/// the start is nonzero: R9700 atrium18 (2026-11-04) ran a start-X 2, 6-group
/// dispatch sent as dim 6 and got only groups 2..5. So the packet carries
/// `start + groups`.
pub fn emit_dispatch_at(b: &mut Blob, d: &Dispatch, start: [u32; 3]) {
    emit_compute_state(
        b,
        d.shader_va,
        d.vgprs,
        &d.user_sgprs,
        d.threads,
        start,
        d.wave32,
        d.wgp_mode,
        d.lds_bytes,
        d.scratch,
    );
    emit_dispatch_direct_only(b, d.groups, start, d.wave32);
}

/// Append state and an indirect compute dispatch (`DISPATCH_INDIRECT`) to `b`.
///
/// Validates `shader_va`, `indirect_va`, `vgprs`, `threads`, `user_sgprs`,
/// `lds_bytes`, and `scratch` before emitting any packets.
pub fn dispatch_indirect(b: &mut Blob, d: &IndirectDispatch) -> Result<(), &'static str> {
    use regs::compute_dispatch_initiator;
    if d.shader_va == 0
        || d.shader_va & 0xff != 0
        || d.shader_va.checked_add(256).is_none_or(|e| e > VA_LIMIT)
    {
        return Err("invalid compute shader VA");
    }
    if d.indirect_va == 0
        || d.indirect_va & 3 != 0
        || d.indirect_va.checked_add(12).is_none_or(|e| e > VA_LIMIT)
    {
        return Err("invalid indirect dispatch buffer VA");
    }
    if !(1..=256).contains(&d.vgprs) {
        return Err("invalid compute VGPR count");
    }
    if d.user_sgprs.len() > 16 {
        return Err("compute user_sgprs exceed 16");
    }
    if d.threads.contains(&0) {
        return Err("compute thread count must be non-zero");
    }
    if d.lds_bytes > 64 * 1024 {
        return Err("LDS exceeds 64 KiB per workgroup");
    }
    if let Some(s) = d.scratch {
        if s.va == 0
            || s.va & 0xff != 0
            || s.wave_bytes == 0
            || s.wave_bytes % SCRATCH_WAVE_UNIT != 0
            || !(1..=MAX_SCRATCH_WAVES_PER_SE).contains(&s.waves)
            || s.va.checked_add(s.bytes() * 4).is_none_or(|e| e > VA_LIMIT)
        {
            return Err("invalid scratch ring parameters");
        }
    }

    if !b.is_compute() {
        return emit_dispatch_indirect_gfx(b, d);
    }
    emit_compute_state(
        b,
        d.shader_va,
        d.vgprs,
        &d.user_sgprs,
        d.threads,
        [0; 3],
        d.wave32,
        d.wgp_mode,
        d.lds_bytes,
        d.scratch,
    );
    let initiator = (1 << compute_dispatch_initiator::COMPUTE_SHADER_EN_SHIFT)
        | (1 << compute_dispatch_initiator::FORCE_START_AT_000_SHIFT)
        | if d.wave32 { 1 << compute_dispatch_initiator::CS_W32_EN_SHIFT } else { 0 };
    b.packet(
        op::DISPATCH_INDIRECT,
        &[d.indirect_va as u32, (d.indirect_va >> 32) as u32, initiator],
    );
    Ok(())
}

/// Append a GFX12 indirect compute dispatch onto a **graphics-ring** `Blob`,
/// tagging `COMPUTE_*` `SET_SH_REG`, `SET_BASE(1, indirect_va)`, and
/// `DISPATCH_INDIRECT` packets with `shader_type = 1` (compute).
pub fn emit_dispatch_indirect_gfx(b: &mut Blob, d: &IndirectDispatch) -> Result<(), &'static str> {
    use regs::compute_dispatch_initiator;
    if d.shader_va == 0
        || d.shader_va & 0xff != 0
        || d.shader_va.checked_add(256).is_none_or(|e| e > VA_LIMIT)
    {
        return Err("invalid compute shader VA");
    }
    if d.indirect_va == 0
        || d.indirect_va & 3 != 0
        || d.indirect_va.checked_add(12).is_none_or(|e| e > VA_LIMIT)
    {
        return Err("invalid indirect dispatch buffer VA");
    }
    if !(1..=256).contains(&d.vgprs) {
        return Err("invalid compute VGPR count");
    }
    if d.user_sgprs.len() > 16 {
        return Err("compute user_sgprs exceed 16");
    }
    if d.threads.contains(&0) {
        return Err("compute thread count must be non-zero");
    }
    if d.lds_bytes > 64 * 1024 {
        return Err("LDS exceeds 64 KiB per workgroup");
    }
    if let Some(s) = d.scratch {
        if s.va == 0
            || s.va & 0xff != 0
            || s.wave_bytes == 0
            || s.wave_bytes % SCRATCH_WAVE_UNIT != 0
            || !(1..=MAX_SCRATCH_WAVES_PER_SE).contains(&s.waves)
            || s.va.checked_add(s.bytes() * 4).is_none_or(|e| e > VA_LIMIT)
        {
            return Err("invalid scratch ring parameters");
        }
    }
    let mut sh = Blob::compute();
    emit_compute_state(
        &mut sh,
        d.shader_va,
        d.vgprs,
        &d.user_sgprs,
        d.threads,
        [0; 3],
        d.wave32,
        d.wgp_mode,
        d.lds_bytes,
        d.scratch,
    );
    b.dw.extend_from_slice(&sh.dw);
    let mut base = Blob::compute();
    base.packet(
        op::SET_BASE,
        &[1, d.indirect_va as u32, (d.indirect_va >> 32) as u32],
    );
    b.dw.extend_from_slice(&base.dw);
    let initiator = (1 << compute_dispatch_initiator::COMPUTE_SHADER_EN_SHIFT)
        | (1 << compute_dispatch_initiator::FORCE_START_AT_000_SHIFT)
        | if d.wave32 { 1 << compute_dispatch_initiator::CS_W32_EN_SHIFT } else { 0 };
    let mut launch = Blob::compute();
    launch.packet(op::DISPATCH_INDIRECT, &[0, initiator]);
    b.dw.extend_from_slice(&launch.dw);
    Ok(())
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn pad_and_dma_and_header_reject_degenerate_inputs_without_panic() {
        assert_eq!(checked_type3_header(false, 0x100, 1), None);
        assert_eq!(checked_type3_header(false, op::NOP, 0), None);
        assert_eq!(checked_type3_header(true, op::NOP, 0x4000), None);
        assert!(checked_type3_header(true, op::NOP, 1).is_some());

        let mut b = Blob::compute();
        b.pad(0);
        assert_eq!(b.dw.len(), 0);
        b.dw.push(1);
        b.pad(8);
        assert_eq!(b.dw.len(), 8);

        let mut dma = Blob::compute();
        dma.dma_copy(u64::MAX - 4, u64::MAX - 4, 16);
        assert!(!dma.dw.is_empty());
        assert_eq!(checked_dma_advance(u64::MAX, 1), None);
    }

    #[test]
    fn gfx12_dispatch_indirect_gfx_ring_sets_shader_type_compute() {
        let ind = IndirectDispatch {
            shader_va: 0x0001_0000_0000,
            vgprs: 16,
            user_sgprs: vec![0x1111_2222, 0x3333_4444],
            threads: [8, 8, 1],
            indirect_va: 0x0002_0000_1000,
            wave32: true,
            wgp_mode: false,
            lds_bytes: 0,
            scratch: None,
        };
        let mut bg_direct = Blob::default();
        dispatch_indirect(&mut bg_direct, &ind).unwrap();
        let mut bg_explicit = Blob::default();
        emit_dispatch_indirect_gfx(&mut bg_explicit, &ind).unwrap();
        assert_eq!(bg_direct.dw, bg_explicit.dw);
        let n = bg_direct.dw.len();
        assert_ne!(bg_direct.dw[0] & (1 << 1), 0, "SET_SH_REG must have shader_type=1");
        assert_eq!(bg_direct.dw[n - 7], Blob::compute().header(op::SET_BASE, 3));
        assert_eq!(bg_direct.dw[n - 3], Blob::compute().header(op::DISPATCH_INDIRECT, 2));
    }

    #[test]
    fn eop_flush_and_wait_emits_release_wait_acquire_and_validates_va() {
        let mut b = Blob::default();
        assert!(b.eop_flush_and_wait(0, 1).is_err());
        assert!(b.eop_flush_and_wait(0x1004, 1).is_err());
        assert!(b.eop_flush_and_wait(VA_LIMIT, 1).is_err());
        assert!(b.dw.is_empty());

        let va = 0x0000_1234_5678_9000u64;
        let seq = 42u32;
        b.eop_flush_and_wait(va, seq).unwrap();
        assert_eq!(b.dw.len(), Blob::EOP_FLUSH_AND_WAIT_DWORDS);
        // 1. RELEASE_MEM (8 dwords): CACHE_FLUSH_AND_INV_TS_EVENT + EOP + GCR + DATA_SEL=1
        assert_eq!(b.dw[0], b.header(op::RELEASE_MEM, 7));
        assert_eq!(
            b.dw[1],
            (1 << 20) | (1 << 21) | (1 << 22) | (3 << 25) | (5 << 8) | 0x14
        );
        assert_eq!(b.dw[2], 1 << 29);
        assert_eq!(b.dw[3], va as u32);
        assert_eq!(b.dw[4], (va >> 32) as u32);
        assert_eq!(b.dw[5], seq);
        assert_eq!(b.dw[6], 0);
        assert_eq!(b.dw[7], 0);
        // 2. WAIT_REG_MEM (7 dwords): EQUAL (3) | MEM (1<<4) | ME (0)
        assert_eq!(b.dw[8], b.header(op::WAIT_REG_MEM, 6));
        assert_eq!(b.dw[9], 3 | (1 << 4));
        assert_eq!(b.dw[10], va as u32);
        assert_eq!(b.dw[11], (va >> 32) as u32);
        assert_eq!(b.dw[12], seq);
        assert_eq!(b.dw[13], 0xffff_ffff);
        assert_eq!(b.dw[14], 4);
        // 3. ACQUIRE_MEM (8 dwords): acquire_all
        assert_eq!(b.dw[15], b.header(op::ACQUIRE_MEM, 7));
        assert_eq!(b.dw[22], 0x0000_c3b1);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn checked_type3_header_respects_pm4_bounds() {
        let compute: bool = kani::any();
        let opcode: u32 = kani::any();
        let body: usize = kani::any();
        if let Some(h) = checked_type3_header(compute, opcode, body) {
            assert!((1..=0x3fff).contains(&body));
            assert!(opcode <= 0xff);
            assert_eq!(h >> 30, 3);
        } else {
            assert!(body == 0 || body > 0x3fff || opcode > 0xff);
        }
    }

    #[kani::proof]
    fn checked_pad_chunk_bounded_and_div_safe() {
        let len: usize = kani::any();
        assert_eq!(checked_pad_chunk(len, 0), 0);
        assert_eq!(checked_pad_chunk(len, 1), 0);
        let c8 = checked_pad_chunk(len, 8);
        assert!(c8 < 8);
        assert!((c8 == 0) == (len % 8 == 0));
        let cbig = checked_pad_chunk(len, 0x8000);
        assert!(cbig <= 0x4000);
        assert!((cbig == 0) == (len % 0x8000 == 0));
    }

    #[kani::proof]
    fn checked_dma_advance_no_wrap() {
        let va: u64 = kani::any();
        let chunk: u64 = kani::any();
        if let Some(next) = checked_dma_advance(va, chunk) {
            assert!(next >= va);
            assert_eq!(next - va, chunk);
        } else {
            assert!(va > u64::MAX - chunk);
        }
    }
}
