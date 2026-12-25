//! Machine IR: RDNA4 instructions on virtual registers, in linear order.

/// A virtual register (a group of `size` consecutive physical registers).
pub type VR = u32;

/// Register class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Vector registers (one value per lane).
    V,
    /// Scalar registers (one value per wave; lane masks live here).
    S,
}

/// A virtual register's shape.
#[derive(Debug, Clone, Copy)]
pub struct VRegInfo {
    /// Class.
    pub class: Class,
    /// Number of consecutive registers.
    pub size: u8,
}

/// An operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum O {
    /// Component `.1` of virtual register `.0`.
    R(VR, u8),
    /// Physical VGPR.
    PV(u8),
    /// Physical SGPR.
    PS(u8),
    /// `exec_lo`.
    Exec,
    /// `vcc_lo`.
    Vcc,
    /// 32-bit immediate (inline constant or literal).
    Imm(u32),
}

/// A machine instruction.
#[derive(Debug, Clone)]
pub enum MI {
    /// VALU op in VOP3 form. `dst` is a VGPR, or an SGPR for compares;
    /// `sdst` is the extra scalar destination of `v_div_scale`.
    Valu {
        /// Instruction name.
        name: &'static str,
        /// Destination.
        dst: O,
        /// Scalar destination (VOP3 SDST form only).
        sdst: Option<O>,
        /// Sources.
        src: Vec<O>,
        /// NEG modifier bits (bit i negates source i).
        neg: u8,
    },
    /// SALU op (SOP1 with one source, SOP2 with two).
    Salu {
        /// Instruction name.
        name: &'static str,
        /// Destination.
        dst: O,
        /// Sources.
        src: Vec<O>,
    },
    /// Global memory op: address = SGPR pair `saddr` + `vaddr` + `ioff`.
    Global {
        /// Instruction name.
        name: &'static str,
        /// Loaded or returned data.
        vdst: Option<O>,
        /// 32-bit offset VGPR.
        vaddr: O,
        /// First SGPR operand of the 64-bit base address.
        saddr: O,
        /// Stored data.
        data: Option<O>,
        /// Immediate byte offset.
        ioff: i32,
        /// Temporal hint (atomics: 1 = return the old value).
        th: u8,
        /// Coherence scope.
        scope: u8,
    },
    /// Scalar memory load: `sdst` = the dwords at SGPR pair `sbase` +
    /// `soff` (an SGPR, if any) + `ioff`. Ignores EXEC; returns out of
    /// order (KMCNT).
    Smem {
        /// Instruction name.
        name: &'static str,
        /// Destination SGPR group.
        sdst: O,
        /// First SGPR operand of the 64-bit base address.
        sbase: O,
        /// Dynamic byte offset SGPR.
        soff: Option<O>,
        /// Immediate byte offset (signed 24-bit).
        ioff: i32,
    },
    /// LDS (workgroup memory) op: address = `addr` + `off` bytes.
    Ds {
        /// Instruction name.
        name: &'static str,
        /// Loaded or returned data.
        vdst: Option<O>,
        /// Byte-address VGPR.
        addr: O,
        /// Stored data / atomic operand (or `cmp` for `DS_CMPSTORE`).
        data: Option<O>,
        /// Second stored data / atomic operand (`src` for `DS_CMPSTORE`).
        data1: Option<O>,
        /// Immediate byte offset (0..=65535).
        off: u16,
    },
    /// Scratch (per-lane private memory) access: `vaddr == None` uses ST
    /// mode (spills/reloads at `ioff`); `vaddr == Some(v)` uses SVE = 1
    /// (`v + ioff` per lane).
    Scratch {
        /// Instruction name.
        name: &'static str,
        /// Loaded data.
        vdst: Option<O>,
        /// Optional per-lane VGPR byte address (`Some` -> `SVE = 1`).
        vaddr: Option<O>,
        /// Stored data.
        data: Option<O>,
        /// Immediate byte offset added to `vaddr` (or `0` in ST mode).
        ioff: i32,
    },
    /// Workgroup execution and LDS memory barrier.
    Barrier,
    /// Memory-only device/workgroup cache writeback & invalidation fence (`GLOBAL_WBINV`).
    MemoryBarrier,
    /// `s_sendmsg_rtn_b64 sdst, msg` (`MSG_RTN_GET_REALTIME` = `0x83`, KMCNT).
    SendMsgRtnB64 {
        /// 2-aligned destination SGPR pair.
        sdst: O,
        /// `OPR_SENDMSG_RTN` message id.
        msg: u8,
    },
    /// Export to a graphics target (position, primitive, colour, depth):
    /// one VGPR per enabled component.
    Export {
        /// Target (`TGT` field).
        tgt: u8,
        /// Component sources; `None` = not written.
        src: [Option<O>; 4],
        /// Last export of the shader.
        done: bool,
        /// Two VGPRs of packed 16-bit pairs (`SPI_SHADER_FP16_ABGR` and the
        /// other 16-bit formats). GFX10 needs the `COMPR` bit for them;
        /// GFX11+ exports them as two plain components.
        compr: bool,
    },
    /// `buffer_store_b128` with an index (`idxen`): the attribute ring.
    BufStore {
        /// The 4 data VGPRs.
        data: O,
        /// Index VGPR.
        vindex: O,
        /// First SGPR of the buffer descriptor (4-aligned).
        rsrc: u8,
        /// Byte offset SGPR.
        soff: O,
        /// Immediate byte offset.
        ioff: u32,
    },
    /// `ds_param_load`: attribute `attr`, channel `chan` of the primitive
    /// (per quad: P0, P1−P0, P2−P0), `m0` holding the primitive mask.
    /// Counted on EXPCNT.
    ParamLoad {
        /// Destination VGPR.
        vdst: O,
        /// Attribute index.
        attr: u8,
        /// Channel.
        chan: u8,
    },
    /// `v_interp_p10_f32` / `v_interp_p2_f32` (VINTERP).
    Interp {
        /// Instruction name.
        name: &'static str,
        /// Destination.
        vdst: O,
        /// Sources.
        src: [O; 3],
        /// `WAIT_EXP` field (`0..=7`, `7` waits for nothing).
        wait_exp: u8,
    },
    /// GFX10.3 `v_interp_p1_f32` / `v_interp_p2_f32` / `v_interp_mov_f32`
    /// (VINTRP): attribute `attr`, channel `chan` from LDS, `m0` holding
    /// the primitive mask. P2 also reads `vdst` (P1's partial result).
    Vintrp {
        /// Instruction name.
        name: &'static str,
        /// Destination.
        vdst: O,
        /// Barycentric VGPR (P1: I, P2: J), or for MOV an immediate
        /// parameter select (0 P10, 1 P20, 2 P0).
        vsrc: O,
        /// Attribute index.
        attr: u8,
        /// Channel.
        chan: u8,
    },
    /// `v_mov_b32` with a DPP16 quad permutation.
    MovDpp {
        /// Destination.
        vdst: O,
        /// Source VGPR.
        src: O,
        /// `DPP_CTRL`.
        ctrl: u16,
    },
    /// Fused `v_fma_mixlo_f16` / `v_fma_mixhi_f16` with DPP16 on `SRC0` (`P20` broadcast)
    /// for single-op smooth fragment interpolation + FP16 packing.
    FmaMixF16Dpp {
        /// `false` -> `V_FMA_MIXLO_F16` (low 16 bits), `true` -> `V_FMA_MIXHI_F16` (high 16 bits).
        hi: bool,
        /// Destination packed VGPR (`vdst`).
        vdst: O,
        /// Parameter VGPR loaded via `DS_PARAM_LOAD` (DPP16 `VSRC0`).
        p: O,
        /// Perspective/linear `j` barycentric physical VGPR (`SRC1`).
        bary_j: O,
        /// Intermediate `P10 * i + P0` VGPR from `V_INTERP_P10_F32` (`SRC2`).
        t: O,
        /// `DPP_CTRL` (e.g. `0xAA` = `quad_perm:[2,2,2,2]`).
        ctrl: u16,
    },
    /// Fused `v_fma_mixlo_f16` / `v_fma_mixhi_f16` (`ENC_VOP3P` / `VOP3P_INST_LITERAL`)
    /// computing `fma_f32(src0, src1, src2)` into `vdst` low/high 16 bits.
    FmaMixF16 {
        /// `false` -> `V_FMA_MIXLO_F16` (low 16 bits), `true` -> `V_FMA_MIXHI_F16` (high 16 bits).
        hi: bool,
        /// Destination packed VGPR (`vdst`).
        vdst: O,
        /// FP32 multiplicative operand `a` (`SRC0`).
        src0: O,
        /// FP32 multiplicative operand `b` (`SRC1`).
        src1: O,
        /// FP32 additive operand `c` (`SRC2`).
        src2: O,
    },
    /// `ENC_VIMAGE` instruction (`IMAGE_LOAD`, `IMAGE_STORE`, `IMAGE_ATOMIC_*`, `IMAGE_GET_RESINFO`, `IMAGE_BVH8_INTERSECT_RAY`).
    Image {
        /// Instruction name.
        name: &'static str,
        /// Returned data (`VDATA` output), if any.
        vdst: Option<O>,
        /// Address VGPR group (`VADDR0..VADDR4`, contiguous).
        vaddr: O,
        /// Resource descriptor SGPR group (`RSRC`, 4-aligned: 4 or 8 SGPRs).
        rsrc: O,
        /// Stored/input data (`VDATA` input for `IMAGE_STORE` / `IMAGE_ATOMIC_*`), if any.
        data: Option<O>,
        /// Image dimensionality (`DIM` field).
        dim: u8,
        /// Component enable mask (`DMASK` field).
        dmask: u8,
        /// Temporal hint (`TH` field: atomics `1` = return old value).
        th: u8,
        /// Memory coherence scope (`SCOPE` field: `0` = CU, `2` = device/GL2).
        scope: u8,
        /// True for 128-bit `RSRC` (4 SGPRs, e.g. BVH8), false for 256-bit (8 SGPRs).
        r128: bool,
        /// Number of consecutive `VADDR` VGPRs.
        addr_count: u8,
    },
    /// `ENC_VSAMPLE` instruction (`IMAGE_SAMPLE`, `IMAGE_SAMPLE_L`).
    Sample {
        /// Instruction name.
        name: &'static str,
        /// Returned data (`VDATA` output, 4 VGPRs).
        vdst: O,
        /// Coordinate/LOD VGPR group (`VADDR0..VADDR3`, contiguous).
        vaddr: O,
        /// Image resource descriptor SGPR group (`RSRC`, 8 SGPRs, 4-aligned).
        rsrc: O,
        /// Sampler descriptor SGPR group (`SAMP`, 4 SGPRs, 4-aligned).
        samp: O,
        /// Image dimensionality (`DIM` field).
        dim: u8,
        /// Component enable mask (`DMASK` field).
        dmask: u8,
        /// Force unnormalized coordinates (`UNORM` field).
        unorm: bool,
        /// Number of consecutive `VADDR` VGPRs.
        addr_count: u8,
    },
    /// SOPP with an immediate (`s_sendmsg`).
    Sopp {
        /// Instruction name.
        name: &'static str,
        /// The immediate.
        imm: u16,
    },
    /// SOPC scalar comparison setting SCC (`S_CMP_LT_U32`, etc.).
    Sopc {
        /// Instruction name.
        name: &'static str,
        /// Two scalar sources.
        src: [O; 2],
    },
    /// Branch target.
    Label(u32),
    /// SOPP branch to a label.
    Branch {
        /// Instruction name.
        name: &'static str,
        /// Label id.
        target: u32,
    },
    /// Start of a loop (liveness marker, emits nothing).
    LoopBegin,
    /// End of a loop, after its back branch (liveness marker).
    LoopEnd,
    /// End of program.
    Endpgm,
}

/// Register widths `(dst_regs, &[src_regs...])` for VALU ops with 64-bit operands.
pub(crate) fn valu_widths(name: &str) -> (u8, &'static [u8]) {
    match name {
        "V_LSHLREV_B64" | "V_LSHRREV_B64" | "V_ASHRREV_I64" => (2, &[1, 2]),
        n if n.starts_with("V_CMP_") && (n.ends_with("_U64") || n.ends_with("_I64")) => (1, &[2, 2]),
        _ => (1, &[1, 1, 1]),
    }
}

/// Register widths `(vdst_regs, vsrc_regs)` for `GLOBAL_*` instructions.
pub(crate) fn global_widths(name: &str) -> (u8, u8) {
    let is_64 = name.ends_with("B64") || name.ends_with("U64") || name.ends_with("I64");
    if name.contains("ATOMIC") {
        let dw = if is_64 { 2 } else { 1 };
        let sw = if name.contains("CMPSWAP_B64") {
            4
        } else if name.contains("CMPSWAP_B32") {
            2
        } else {
            dw
        };
        (dw, sw)
    } else {
        let w = if name.ends_with("B128") {
            4
        } else if name.ends_with("B96") {
            3
        } else if is_64 {
            2
        } else {
            1
        };
        (w, w)
    }
}

/// Register width for `DS_*` instructions (standard forms).
pub(crate) fn ds_width(name: &str) -> u8 {
    if name.ends_with("B128") {
        4
    } else if name.ends_with("B96") {
        3
    } else if name.ends_with("B64") || name.ends_with("U64") || name.ends_with("I64") {
        2
    } else {
        1
    }
}

impl MI {
    /// Virtual registers read and written: (uses, defs).
    pub fn regs(&self) -> (Vec<VR>, Vec<VR>) {
        let (mut u, mut d) = (vec![], vec![]);
        self.each_reg(|x, def| if def { d.push(x) } else { u.push(x) });
        (u, d)
    }

    /// Every virtual register operand, with whether it is a definition, in
    /// the order [`Self::regs`] lists them; allocates nothing.
    pub fn each_reg(&self, mut f: impl FnMut(VR, bool)) {
        let mut r = |o: &O, def: bool| {
            if let O::R(x, _) = o {
                f(*x, def)
            }
        };
        match self {
            MI::Valu { dst, sdst, src, .. } => {
                r(dst, true);
                if let Some(s) = sdst {
                    r(s, true);
                }
                for s in src {
                    r(s, false);
                }
            }
            MI::Salu { dst, src, .. } => {
                r(dst, true);
                for s in src {
                    r(s, false);
                }
            }
            MI::Smem { sdst, sbase, soff, .. } => {
                r(sdst, true);
                r(sbase, false);
                if let Some(x) = soff {
                    r(x, false);
                }
            }
            MI::Ds { vdst, addr, data, data1, .. } => {
                if let Some(x) = vdst {
                    r(x, true);
                }
                r(addr, false);
                if let Some(x) = data {
                    r(x, false);
                }
                if let Some(x) = data1 {
                    r(x, false);
                }
            }
            MI::Global { vdst, vaddr, saddr, data, .. } => {
                if let Some(x) = vdst {
                    r(x, true);
                }
                r(vaddr, false);
                if *saddr != O::Imm(u32::from(crate::asm::NULL)) {
                    r(saddr, false);
                }
                if let Some(x) = data {
                    r(x, false);
                }
            }
            MI::Scratch { vdst, vaddr, data, .. } => {
                if let Some(x) = vdst {
                    r(x, true);
                }
                if let Some(x) = vaddr {
                    r(x, false);
                }
                if let Some(x) = data {
                    r(x, false);
                }
            }
            MI::Export { src, .. } => {
                for x in src.iter().flatten() {
                    r(x, false);
                }
            }
            MI::BufStore { data, vindex, soff, .. } => {
                r(data, false);
                r(vindex, false);
                r(soff, false);
            }
            MI::ParamLoad { vdst, .. } => r(vdst, true),
            MI::Vintrp { name, vdst, vsrc, .. } => {
                if *name == "V_INTERP_P2_F32" {
                    r(vdst, false);
                }
                r(vdst, true);
                r(vsrc, false);
            }
            MI::Interp { vdst, src, .. } => {
                r(vdst, true);
                for x in src {
                    r(x, false);
                }
            }
            MI::MovDpp { vdst, src, .. } => {
                r(vdst, true);
                r(src, false);
            }
            MI::FmaMixF16Dpp { hi, vdst, p, bary_j, t, .. } => {
                r(vdst, true);
                if *hi {
                    r(vdst, false);
                }
                r(p, false);
                r(bary_j, false);
                r(t, false);
            }
            MI::FmaMixF16 { hi, vdst, src0, src1, src2 } => {
                r(vdst, true);
                if *hi {
                    r(vdst, false);
                }
                r(src0, false);
                r(src1, false);
                r(src2, false);
            }
            MI::Image { vdst, vaddr, rsrc, data, .. } => {
                if let Some(x) = vdst {
                    r(x, true);
                }
                r(vaddr, false);
                r(rsrc, false);
                if let Some(x) = data {
                    r(x, false);
                }
            }
            MI::Sample { vdst, vaddr, rsrc, samp, .. } => {
                r(vdst, true);
                r(vaddr, false);
                r(rsrc, false);
                r(samp, false);
            }
            MI::Sopc { src, .. } => {
                for s in src {
                    r(s, false);
                }
            }
            MI::SendMsgRtnB64 { sdst, .. } => {
                r(sdst, true);
            }
            _ => {}
        }
    }

    /// Every register operand, mutably, each with whether it is a
    /// definition and how many consecutive registers it covers.
    pub fn operands_mut(&mut self) -> Vec<(&mut O, bool, u8)> {
        fn scratch_width(name: &str) -> u8 {
            if name.ends_with("B128") {
                4
            } else if name.ends_with("B96") {
                3
            } else if name.ends_with("B64") {
                2
            } else {
                1
            }
        }
        let mut v: Vec<(&mut O, bool, u8)> = vec![];
        match self {
            MI::Valu { name, dst, sdst, src, .. } => {
                let (dw, sws) = valu_widths(name);
                v.push((dst, true, dw));
                if let Some(s) = sdst {
                    v.push((s, true, 1));
                }
                for (i, s) in src.iter_mut().enumerate() {
                    let sw = sws.get(i).copied().unwrap_or(1);
                    v.push((s, false, sw));
                }
            }
            MI::Salu { dst, src, .. } => {
                v.push((dst, true, 1));
                v.extend(src.iter_mut().map(|s| (s, false, 1)));
            }
            MI::Global { name, vdst, vaddr, saddr, data, .. } => {
                let (dw, sw) = global_widths(name);
                let is_flat64 = *saddr == O::Imm(u32::from(crate::asm::NULL));
                if let Some(x) = vdst {
                    v.push((x, true, dw));
                }
                v.push((vaddr, false, if is_flat64 { 2 } else { 1 }));
                if !is_flat64 {
                    v.push((saddr, false, 2));
                }
                if let Some(x) = data {
                    v.push((x, false, sw));
                }
            }
            MI::Ds { name, vdst, addr, data, data1, .. } => {
                if *name == "DS_BVH_STACK_PUSH8_POP1_RTN_B32" {
                    if let Some(x) = vdst {
                        v.push((x, true, 1));
                    }
                    v.push((addr, false, 1));
                    if let Some(x) = data {
                        v.push((x, false, 1));
                    }
                    if let Some(x) = data1 {
                        v.push((x, false, 8));
                    }
                } else if *name == "DS_BVH_STACK_PUSH4_POP1_RTN_B32" {
                    if let Some(x) = vdst {
                        v.push((x, true, 1));
                    }
                    v.push((addr, false, 1));
                    if let Some(x) = data {
                        v.push((x, false, 1));
                    }
                    if let Some(x) = data1 {
                        v.push((x, false, 4));
                    }
                } else {
                    let w = ds_width(name);
                    if let Some(x) = vdst {
                        v.push((x, true, w));
                    }
                    v.push((addr, false, 1));
                    if let Some(x) = data {
                        v.push((x, false, w));
                    }
                    if let Some(x) = data1 {
                        v.push((x, false, w));
                    }
                }
            }
            MI::Scratch { name, vdst, vaddr, data, .. } => {
                let w = scratch_width(name);
                if let Some(x) = vdst {
                    v.push((x, true, w));
                }
                if let Some(x) = vaddr {
                    v.push((x, false, 1));
                }
                if let Some(x) = data {
                    v.push((x, false, w));
                }
            }
            MI::Smem { name, sdst, sbase, soff, .. } => {
                let w = match *name {
                    "S_LOAD_B32" => 1,
                    "S_LOAD_B64" => 2,
                    "S_LOAD_B96" => 3,
                    "S_LOAD_B128" => 4,
                    "S_LOAD_B256" => 8,
                    _ => 16,
                };
                v.push((sdst, true, w));
                v.push((sbase, false, 2));
                if let Some(x) = soff {
                    v.push((x, false, 1));
                }
            }
            MI::Export { src, .. } => {
                v.extend(src.iter_mut().flatten().map(|x| (x, false, 1)));
            }
            MI::BufStore { data, vindex, soff, .. } => {
                v.push((data, false, 4));
                v.push((vindex, false, 1));
                v.push((soff, false, 1));
            }
            MI::ParamLoad { vdst, .. } => v.push((vdst, true, 1)),
            MI::Vintrp { vdst, vsrc, .. } => {
                v.push((vdst, true, 1));
                v.push((vsrc, false, 1));
            }
            MI::Interp { vdst, src, .. } => {
                v.push((vdst, true, 1));
                v.extend(src.iter_mut().map(|x| (x, false, 1)));
            }
            MI::MovDpp { vdst, src, .. } => {
                v.push((vdst, true, 1));
                v.push((src, false, 1));
            }
            MI::FmaMixF16Dpp { vdst, p, bary_j, t, .. } => {
                v.push((vdst, true, 1));
                v.push((p, false, 1));
                v.push((bary_j, false, 1));
                v.push((t, false, 1));
            }
            MI::FmaMixF16 { vdst, src0, src1, src2, .. } => {
                v.push((vdst, true, 1));
                v.push((src0, false, 1));
                v.push((src1, false, 1));
                v.push((src2, false, 1));
            }
            MI::Image { name, vdst, vaddr, rsrc, data, dmask, r128, addr_count, .. } => {
                let dw = if *name == "IMAGE_BVH8_INTERSECT_RAY" {
                    10
                } else {
                    (*dmask).count_ones().clamp(1, 4) as u8
                };
                if let Some(x) = vdst {
                    v.push((x, true, dw));
                }
                v.push((vaddr, false, *addr_count));
                v.push((rsrc, false, if *r128 { 4 } else { 8 }));
                if let Some(x) = data {
                    v.push((x, false, dw));
                }
            }
            MI::Sample { name, vdst, vaddr, rsrc, samp, dmask, addr_count, .. } => {
                let dw = if name.starts_with("IMAGE_GATHER4") {
                    4u8
                } else {
                    (*dmask).count_ones().clamp(1, 4) as u8
                };
                v.push((vdst, true, dw));
                v.push((vaddr, false, *addr_count));
                v.push((rsrc, false, 8));
                v.push((samp, false, 4));
            }
            MI::Sopc { src, .. } => {
                v.extend(src.iter_mut().map(|s| (s, false, 1)));
            }
            MI::SendMsgRtnB64 { sdst, .. } => {
                v.push((sdst, true, 2));
            }
            _ => {}
        }
        v
    }
}
