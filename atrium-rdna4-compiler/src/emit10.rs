//! Final emission for RDNA2 (GFX10.3, gfx1036): the same machine IR as
//! [`crate::emit`], encoded from AMD's RDNA2 tables
//! ([`atrium_rdna4_isa::RDNA2`]).
//!
//! What differs from GFX12, and only for compute kernels:
//!
//! * **Names.** Isel speaks GFX12. [`name10`] gives each op its GFX10.3
//!   name (`GLOBAL_LOAD_B32` is `GLOBAL_LOAD_DWORD`, `S_AND_NOT1_B32` is
//!   `S_ANDN2_B32`, ...). An op with no GFX10.3 form, or one whose GFX12
//!   form has 16-bit operands (true16 register halves), is refused with
//!   [`crate::Error::Unsupported`], never guessed.
//! * **Operand codes.** GFX12 swapped `null` and `m0`: GFX10.3 `m0` is 124,
//!   `null` is 125.
//! * **Waits.** One `s_waitcnt` with `vmcnt` (loads, returned in order),
//!   `lgkmcnt` (SMEM, out of order, so always waited to 0; LDS) and
//!   `expcnt`; stores count on `vscnt` (`s_waitcnt_vscnt null, n`).
//! * **Hazards.** GFX10 interlocks data dependencies, so none of GFX12's
//!   `s_wait_alu`. It does need (Mesa's `README-ISA.md`, "RDNA / GFX10
//!   hazards"; LLVM's `GCNHazardRecognizer`):
//!   - *VMEMtoScalarWrite*: a VMEM/DS op reads an SGPR (and EXEC), then a
//!     SALU/SMEM writes it: `s_waitcnt_depctr 0xffe3` between, unless a
//!     VALU came first. After a label any SGPR counts as read.
//!   - *SMEMtoVectorWrite*: an SMEM reads an SGPR, then a VALU writes it:
//!     `s_mov_b32 null, 0` between, unless a SALU or an `lgkmcnt` wait
//!     came first.
//!   - *LdsBranchVmemWAR*: LDS and VMEM on either side of a branch:
//!     `s_waitcnt_vscnt null, 0` at every branch and label of a kernel
//!     that uses both.
//!   - *VcmpxExecWAR* and *VcmpxPermlane* need a VALU writing EXEC
//!     (`v_cmpx`), which isel does not emit for compute; one is refused.
//! * **Local id.** The SPI gives X, Y and Z in `v0`, `v1`, `v2`; isel reads
//!   GFX12's packed `v0` (`x | y << 10 | z << 20`), so a prologue packs it.
//! * **End.** 64 `s_code_end` after the code, so instruction prefetch past
//!   `s_endpgm` reads padding, as LLVM pads GFX10 code.

use crate::asm::{inline_const, EXEC_LO, LITERAL};
use crate::mir::*;
use crate::regalloc::Assignment;
use crate::Error;
use atrium_rdna4_isa::RDNA2;
use std::collections::{HashMap, HashSet, VecDeque};

const VCC_LO: u16 = 106;
/// GFX10.3 operand codes that GFX12 swapped.
const M0_10: u16 = 124;
const NULL_10: u16 = 125;
/// GFX12's codes for the same two.
const NULL_12: u16 = 124;
const M0_12: u16 = 125;
/// `s_waitcnt_depctr` immediate LLVM uses against VMEMtoScalarWrite (waits
/// for VMEM's outstanding SGPR reads).
const DEPCTR_VMEM_SGPR: u16 = 0xffe3;
/// `s_waitcnt` field maxima (no wait).
const VMCNT_MAX: u16 = 63;
const LGKMCNT_MAX: u16 = 63;
const EXPCNT_MAX: u16 = 7;
/// Global/scratch immediate offset: 12-bit signed.
const GLOBAL_OFF: std::ops::RangeInclusive<i32> = -2048..=2047;
/// SMEM immediate offset: 21-bit signed.
const SMEM_OFF: std::ops::RangeInclusive<i32> = -(1 << 20)..=(1 << 20) - 1;

fn unsup<T>(m: impl Into<String>) -> Result<T, Error> {
    Err(Error::Unsupported(format!("gfx1036: {}", m.into())))
}

/// The GFX10.3 name of a GFX12 op, as RDNA2's tables spell it.
pub fn name10(n: &str) -> Option<&'static str> {
    let fixed: Option<&str> = match n {
        "S_AND_NOT1_B32" => Some("S_ANDN2_B32"),
        "S_OR_NOT1_B32" => Some("S_ORN2_B32"),
        "S_AND_NOT1_SAVEEXEC_B32" => Some("S_ANDN2_SAVEEXEC_B32"),
        "S_OR_NOT1_SAVEEXEC_B32" => Some("S_ORN2_SAVEEXEC_B32"),
        "S_AND_NOT0_SAVEEXEC_B32" => Some("S_ANDN1_SAVEEXEC_B32"),
        "S_OR_NOT0_SAVEEXEC_B32" => Some("S_ORN1_SAVEEXEC_B32"),
        "S_AND_NOT1_WREXEC_B32" => Some("S_ANDN2_WREXEC_B32"),
        "S_AND_NOT0_WREXEC_B32" => Some("S_ANDN1_WREXEC_B32"),
        "S_CTZ_I32_B32" => Some("S_FF1_I32_B32"),
        "S_CLZ_I32_U32" => Some("S_FLBIT_I32_B32"),
        "S_CLS_I32" => Some("S_FLBIT_I32"),
        "S_ADD_CO_U32" => Some("S_ADD_U32"),
        "S_SUB_CO_U32" => Some("S_SUB_U32"),
        "S_ADD_CO_CI_U32" => Some("S_ADDC_U32"),
        "S_SUB_CO_CI_U32" => Some("S_SUBB_U32"),
        "S_LOAD_B32" => Some("S_LOAD_DWORD"),
        "S_LOAD_B64" => Some("S_LOAD_DWORDX2"),
        "S_LOAD_B128" => Some("S_LOAD_DWORDX4"),
        "S_LOAD_B256" => Some("S_LOAD_DWORDX8"),
        "S_LOAD_B512" => Some("S_LOAD_DWORDX16"),
        "V_CLZ_I32_U32" => Some("V_FFBH_U32"),
        "V_CTZ_I32_B32" => Some("V_FFBL_B32"),
        "V_CLS_I32" => Some("V_FFBH_I32"),
        "V_MIN_NUM_F32" => Some("V_MIN_F32"),
        "V_MAX_NUM_F32" => Some("V_MAX_F32"),
        "V_MIN_NUM_F64" => Some("V_MIN_F64"),
        "V_MAX_NUM_F64" => Some("V_MAX_F64"),
        _ => None,
    };
    let owned;
    let m: &str = match fixed {
        Some(x) => x,
        None if n.starts_with("GLOBAL_LOAD_") || n.starts_with("GLOBAL_STORE_") => {
            let (head, ty) = n.rsplit_once('_')?;
            let t = match ty {
                "B32" => "DWORD",
                "B64" => "DWORDX2",
                "B96" => "DWORDX3",
                "B128" => "DWORDX4",
                "U8" => "UBYTE",
                "I8" => "SBYTE",
                "U16" => "USHORT",
                "I16" => "SSHORT",
                "B8" => "BYTE",
                "B16" => "SHORT",
                _ => return None,
            };
            owned = format!("{head}_{t}");
            &owned
        }
        None if n.starts_with("GLOBAL_ATOMIC_") => {
            let rest = &n["GLOBAL_ATOMIC_".len()..];
            let (op, ty) = rest.rsplit_once('_')?;
            let wide = matches!(ty, "B64" | "U64" | "I64");
            let base = match (op, ty) {
                ("ADD", "U32" | "U64") => "ADD",
                ("SUB", "U32" | "U64") => "SUB",
                ("MIN", "I32" | "I64") => "SMIN",
                ("MAX", "I32" | "I64") => "SMAX",
                ("MIN", "U32" | "U64") => "UMIN",
                ("MAX", "U32" | "U64") => "UMAX",
                ("AND", "B32" | "B64") => "AND",
                ("OR", "B32" | "B64") => "OR",
                ("XOR", "B32" | "B64") => "XOR",
                ("SWAP", "B32" | "B64") => "SWAP",
                ("CMPSWAP", "B32" | "B64") => "CMPSWAP",
                ("INC", "U32" | "U64") => "INC",
                ("DEC", "U32" | "U64") => "DEC",
                ("MIN_NUM", "F32") => "FMIN",
                ("MAX_NUM", "F32") => "FMAX",
                _ => return None,
            };
            owned = format!("GLOBAL_ATOMIC_{base}{}", if wide { "_X2" } else { "" });
            &owned
        }
        None if n.starts_with("DS_LOAD_") || n.starts_with("DS_STORE_") => {
            if n.contains("2ADDR") || n.contains("ADDTID") {
                return None;
            }
            owned = n.replacen("DS_LOAD_", "DS_READ_", 1).replacen("DS_STORE_", "DS_WRITE_", 1);
            &owned
        }
        None if n.starts_with("DS_") && (n.contains("_NUM_") || n.contains("CMPSTORE") || n.contains("STOREXCHG")) => return None,
        None => n,
    };
    RDNA2.instruction(m).map(|d| d.name)
}

/// True if the GFX12 definition of `n` has a 16-bit operand: those use
/// GFX12's true16 register halves, which GFX10.3 does not have.
fn is_true16(n: &str) -> bool {
    atrium_rdna4_isa::instruction(n).is_some_and(|d| d.encodings.iter().any(|e| e.operands.iter().any(|o| o.size == 16)))
}

struct E<'a> {
    words: Vec<u32>,
    asg: &'a Assignment,
    vregs: &'a [VRegInfo],
    /// Outstanding VMEM loads in issue order (returned registers; VMCNT).
    loads: VecDeque<Vec<u16>>,
    /// SGPRs an outstanding SMEM load will write (LGKMCNT; out of order).
    smem: HashSet<u16>,
    /// An LDS op is outstanding (LGKMCNT).
    ds: bool,
    /// An unwaited VMEM store (VSCNT).
    has_store: bool,
    /// SGPRs (and EXEC) read by a VMEM/DS op since the last VALU or wait.
    vmem_read_s: HashSet<u16>,
    /// SGPRs read by an SMEM since the last SALU or LGKMCNT wait.
    smem_read_s: HashSet<u16>,
    /// The kernel has both LDS and VMEM ops (LdsBranchVmemWAR).
    lds_and_vmem: bool,
    /// After a label the VMEM reads of the other predecessors are not
    /// known: treat every SGPR as read until a VALU clears it. (Their SMEM
    /// reads are: every branch and label waits for SMEM first.)
    vmem_read_any: bool,
    uses_vmem: bool,
    labels: HashMap<u32, usize>,
    fixups: Vec<(usize, u32)>,
}

impl<'a> E<'a> {
    fn enc(&mut self, inst: &str, enc: &str, fields: &[(&str, u64)]) -> Result<(), Error> {
        let w = RDNA2
            .encode(inst, enc, "default", fields)
            .map_err(|e| Error::Internal(format!("gfx1036 encode {inst} {enc} {fields:?}: {e:?}")))?;
        self.words.extend(w);
        Ok(())
    }

    fn has(op: &str, enc: &str) -> bool {
        RDNA2.instruction(op).is_some_and(|d| d.encodings.iter().any(|e| RDNA2.encodings[e.encoding].name == enc))
    }

    fn sopp(&mut self, inst: &str, simm: u16) -> Result<(), Error> {
        self.enc(inst, "ENC_SOPP", &[("SIMM16", simm as u64)])
    }

    /// GFX10.3 operand code.
    fn code(&self, o: O) -> u16 {
        let c = match o {
            O::R(r, c) => {
                let p = self.asg.phys[r as usize] as u16 + c as u16;
                match self.vregs[r as usize].class {
                    Class::V => 256 + p,
                    Class::S => p,
                }
            }
            O::PV(p) => 256 + p as u16,
            O::PS(p) => p as u16,
            O::Exec => EXEC_LO,
            O::Vcc => VCC_LO,
            O::Imm(b) => inline_const(b).unwrap_or(LITERAL),
        };
        match c {
            NULL_12 if !matches!(o, O::Imm(_)) => NULL_10,
            M0_12 if !matches!(o, O::Imm(_)) => M0_10,
            _ => c,
        }
    }

    fn regs(&self, o: O, n: u16) -> Vec<u16> {
        match o {
            O::Imm(_) => vec![],
            _ => {
                let c = self.code(o);
                (c..c + n).collect()
            }
        }
    }

    fn literal(&mut self, src: &[O]) {
        if let Some(l) = src.iter().find_map(|s| match s {
            O::Imm(b) if inline_const(*b).is_none() => Some(*b),
            _ => None,
        }) {
            self.words.push(l);
        }
    }

    /// `s_waitcnt` with the given counts (`None`: that counter is not waited).
    fn waitcnt(&mut self, vm: Option<u16>, lgkm: Option<u16>) -> Result<(), Error> {
        let vm = vm.unwrap_or(VMCNT_MAX).min(VMCNT_MAX);
        let lgkm = lgkm.unwrap_or(LGKMCNT_MAX).min(LGKMCNT_MAX);
        let simm = (vm & 0xf) | (EXPCNT_MAX << 4) | (lgkm << 8) | ((vm >> 4) << 14);
        self.sopp("S_WAITCNT", simm)?;
        // An `lgkmcnt(0)` wait ends SMEMtoVectorWrite. VMEMtoScalarWrite
        // needs a VALU or `s_waitcnt_depctr` (LLVM counts only an all-zero
        // `s_waitcnt`, which this never emits).
        if lgkm == 0 {
            self.smem_read_s.clear();
        }
        Ok(())
    }

    fn vscnt0(&mut self) -> Result<(), Error> {
        self.enc("S_WAITCNT_VSCNT", "ENC_SOPK", &[("SDST", NULL_10 as u64), ("SIMM16", 0)])?;
        self.has_store = false;
        Ok(())
    }

    /// Wait for the loads that write or read any of `regs`.
    fn wait_for(&mut self, regs: &[u16]) -> Result<(), Error> {
        if let Some(i) = self.loads.iter().rposition(|l| l.iter().any(|r| regs.contains(r))) {
            let left = self.loads.len() - 1 - i;
            self.waitcnt(Some(left as u16), None)?;
            self.loads.drain(..=i);
        }
        Ok(())
    }

    /// Wait for every SMEM load (and LDS op) if any of `regs` is an SMEM destination.
    fn wait_k(&mut self, regs: &[u16]) -> Result<(), Error> {
        if regs.iter().any(|r| self.smem.contains(r)) {
            self.waitcnt(None, Some(0))?;
            self.smem.clear();
            self.ds = false;
        }
        Ok(())
    }

    fn wait_ds(&mut self) -> Result<(), Error> {
        if self.ds {
            self.waitcnt(None, Some(0))?;
            self.smem.clear();
            self.ds = false;
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<(), Error> {
        let vm = (!self.loads.is_empty()).then_some(0);
        let lgkm = (!self.smem.is_empty() || self.ds).then_some(0);
        if vm.is_some() || lgkm.is_some() {
            self.waitcnt(vm, lgkm)?;
        }
        self.loads.clear();
        self.smem.clear();
        self.ds = false;
        if self.has_store {
            self.vscnt0()?;
        }
        Ok(())
    }

    /// A SALU/SMEM is about to write `w`: VMEMtoScalarWrite.
    fn scalar_write(&mut self, w: &[u16]) -> Result<(), Error> {
        if self.vmem_read_any || w.iter().any(|r| self.vmem_read_s.contains(r)) {
            self.sopp("S_WAITCNT_DEPCTR", DEPCTR_VMEM_SGPR)?;
            self.vmem_read_s.clear();
            self.vmem_read_any = false;
        }
        Ok(())
    }

    /// A VALU is about to write SGPRs `w`: SMEMtoVectorWrite.
    fn vector_write_s(&mut self, w: &[u16]) -> Result<(), Error> {
        if !w.is_empty() && w.iter().any(|r| self.smem_read_s.contains(r)) {
            self.enc("S_MOV_B32", "ENC_SOP1", &[("SDST", NULL_10 as u64), ("SSRC0", 128)])?;
            self.smem_read_s.clear();
        }
        Ok(())
    }

    fn vmem_reads(&mut self, sgprs: &[u16]) {
        self.vmem_read_s.extend(sgprs.iter().copied());
        self.vmem_read_s.insert(EXEC_LO);
    }

    fn emit(&mut self, m: &MI) -> Result<(), Error> {
        match m {
            MI::Valu { name, dst, sdst, src, neg } => {
                if name.starts_with("V_CMPX") || name.contains("PERMLANE") {
                    return unsup(format!("{name} (VALU EXEC write / permlane hazards)"));
                }
                if is_true16(name) {
                    return unsup(format!("{name}: 16-bit operands"));
                }
                let op = name10(name).map_or_else(|| unsup(format!("{name} has no GFX10.3 form")), Ok)?;
                let (dw, sws) = valu_widths(name);
                let codes: Vec<u16> = src.iter().map(|s| self.code(*s)).collect();
                let mut vreads: Vec<u16> = vec![];
                let mut sreads: Vec<u16> = vec![];
                for (i, s) in src.iter().enumerate() {
                    let sw = sws.get(i).copied().unwrap_or(1) as u16;
                    for r in self.regs(*s, sw) {
                        if r >= 256 {
                            vreads.push(r);
                        } else if r < 106 || r == VCC_LO {
                            sreads.push(r);
                        }
                    }
                }
                if *name == "V_DIV_FMAS_F32" {
                    sreads.push(VCC_LO);
                }
                let d = self.code(*dst);
                let mut touch = vreads.clone();
                if d >= 256 {
                    touch.extend(d..d + dw as u16);
                }
                self.wait_for(&touch)?;
                let mut kregs = sreads.clone();
                let mut swrites: Vec<u16> = vec![];
                if d < 256 {
                    swrites.extend(d..d + dw as u16);
                }
                if let Some(sd) = sdst {
                    swrites.push(self.code(*sd));
                }
                kregs.extend(swrites.iter().copied());
                self.wait_k(&kregs)?;
                self.vector_write_s(&swrites)?;
                self.valu(op, d, *sdst, src, &codes, *neg)?;
                self.vmem_read_s.clear();
                self.vmem_read_any = false;
            }
            MI::Salu { name, dst, src } => {
                let op = name10(name).map_or_else(|| unsup(format!("{name} has no GFX10.3 form")), Ok)?;
                let codes: Vec<u16> = src.iter().map(|s| self.code(*s)).collect();
                let d = self.code(*dst);
                let mut kregs = codes.clone();
                kregs.push(d);
                self.wait_k(&kregs)?;
                let mut w = vec![d];
                if op.contains("SAVEEXEC") || op.contains("WREXEC") {
                    w.push(EXEC_LO);
                }
                self.scalar_write(&w)?;
                if codes.len() == 1 {
                    self.enc(op, "ENC_SOP1", &[("SDST", d as u64), ("SSRC0", codes[0] as u64)])?;
                } else {
                    self.enc(op, "ENC_SOP2", &[("SDST", d as u64), ("SSRC0", codes[0] as u64), ("SSRC1", codes[1] as u64)])?;
                }
                self.literal(src);
                self.smem_read_s.clear();
            }
            MI::Sopc { name, src } => {
                let op = name10(name).map_or_else(|| unsup(format!("{name} has no GFX10.3 form")), Ok)?;
                let codes: Vec<u16> = src.iter().map(|s| self.code(*s)).collect();
                self.wait_k(&codes)?;
                self.enc(op, "ENC_SOPC", &[("SSRC0", codes[0] as u64), ("SSRC1", codes[1] as u64)])?;
                self.literal(src);
                self.smem_read_s.clear();
            }
            MI::Global { name, vdst, vaddr, saddr, data, ioff, th, scope } => {
                let op = name10(name).map_or_else(|| unsup(format!("{name} has no GFX10.3 form")), Ok)?;
                if !GLOBAL_OFF.contains(ioff) {
                    return unsup(format!("{name} offset {ioff} (GFX10.3 global offsets are 12-bit signed)"));
                }
                let (dw, sw) = global_widths(name);
                let (dw, sw) = (dw as u16, sw as u16);
                let is_flat64 = *saddr == O::Imm(u32::from(crate::asm::NULL));
                let mut touch = self.regs(*vaddr, if is_flat64 { 2 } else { 1 });
                if let Some(x) = data {
                    touch.extend(self.regs(*x, sw));
                }
                let dregs = vdst.map(|x| self.regs(x, dw)).unwrap_or_default();
                touch.extend(dregs.iter().copied());
                self.wait_for(&touch)?;
                let sa = if is_flat64 {
                    NULL_10
                } else {
                    let s = self.code(*saddr);
                    if s % 2 != 0 {
                        return Err(Error::Internal(format!("gfx1036: {name} SADDR s{s} is odd")));
                    }
                    self.wait_k(&[s, s + 1])?;
                    s
                };
                let atomic = name.contains("ATOMIC");
                // Returning atomics set GLC; device-scope loads bypass L0
                // and L1 (GLC and DLC), stores and atomics never set DLC.
                let (glc, dlc) = if atomic {
                    ((*th & 1) as u64, 0)
                } else if vdst.is_some() && *scope >= 2 {
                    (1, 1)
                } else {
                    (0, 0)
                };
                let mut f: Vec<(&str, u64)> = vec![
                    ("ADDR", (self.code(*vaddr) - 256) as u64),
                    ("SADDR", sa as u64),
                    ("OFFSET", (*ioff as u32 & 0xfff) as u64),
                    ("GLC", glc),
                    ("DLC", dlc),
                ];
                if let Some(x) = vdst {
                    f.push(("VDST", (self.code(*x) - 256) as u64));
                }
                if let Some(x) = data {
                    f.push(("DATA", (self.code(*x) - 256) as u64));
                }
                self.enc(op, "ENC_FLAT_GLBL", &f)?;
                let read: Vec<u16> = if is_flat64 { vec![] } else { vec![sa, sa + 1] };
                self.vmem_reads(&read);
                if !dregs.is_empty() {
                    self.loads.push_back(dregs);
                } else if vdst.is_none() {
                    self.has_store = true;
                }
            }
            MI::Smem { name, sdst, sbase, soff, ioff } => {
                let op = name10(name).map_or_else(|| unsup(format!("{name} has no GFX10.3 form")), Ok)?;
                if !SMEM_OFF.contains(ioff) {
                    return unsup(format!("{name} offset {ioff}"));
                }
                let n: u16 = match op {
                    "S_LOAD_DWORD" => 1,
                    "S_LOAD_DWORDX2" => 2,
                    "S_LOAD_DWORDX4" => 4,
                    "S_LOAD_DWORDX8" => 8,
                    _ => 16,
                };
                let d = self.code(*sdst);
                let sb = self.code(*sbase);
                if sb % 2 != 0 {
                    return Err(Error::Internal(format!("gfx1036: {name} SBASE s{sb} is odd")));
                }
                let so = soff.map(|o| self.code(o));
                let mut reads = vec![sb, sb + 1];
                reads.extend(so);
                let mut k = reads.clone();
                k.extend(d..d + n);
                self.wait_k(&k)?;
                let w: Vec<u16> = (d..d + n).collect();
                self.scalar_write(&w)?;
                self.enc(op, "ENC_SMEM", &[
                    ("SDATA", d as u64),
                    ("SBASE", (sb / 2) as u64),
                    ("SOFFSET", so.unwrap_or(NULL_10) as u64),
                    ("OFFSET", (*ioff as u32 & 0x1f_ffff) as u64),
                ])?;
                self.smem.extend(d..d + n);
                self.smem_read_s.extend(reads);
            }
            MI::Ds { name, vdst, addr, data, data1, off } => {
                let op = name10(name).map_or_else(|| unsup(format!("{name} has no GFX10.3 form")), Ok)?;
                let w = ds_width(name) as u16;
                let mut touch = self.regs(*addr, 1);
                if let Some(x) = data {
                    touch.extend(self.regs(*x, w));
                }
                if let Some(x) = data1 {
                    touch.extend(self.regs(*x, w));
                }
                let dregs = vdst.map(|x| self.regs(x, w)).unwrap_or_default();
                touch.extend(dregs.iter().copied());
                self.wait_for(&touch)?;
                // LDS results return in order, but share LGKMCNT with SMEM
                // (out of order): a later use waits for all of them.
                self.wait_ds()?;
                let mut f: Vec<(&str, u64)> = vec![
                    ("ADDR", (self.code(*addr) - 256) as u64),
                    ("OFFSET0", (*off & 0xff) as u64),
                    ("OFFSET1", (*off >> 8) as u64),
                ];
                if let Some(x) = vdst {
                    f.push(("VDST", (self.code(*x) - 256) as u64));
                }
                if let Some(x) = data {
                    f.push(("DATA0", (self.code(*x) - 256) as u64));
                }
                if let Some(x) = data1 {
                    f.push(("DATA1", (self.code(*x) - 256) as u64));
                }
                self.enc(op, "ENC_DS", &f)?;
                self.vmem_reads(&[]);
                self.ds = true;
            }
            MI::Barrier => {
                self.wait_ds()?;
                if self.has_store {
                    self.vscnt0()?;
                }
                if !self.loads.is_empty() {
                    self.waitcnt(Some(0), None)?;
                    self.loads.clear();
                }
                self.sopp("S_BARRIER", 0)?;
            }
            MI::MemoryBarrier => {
                // Every access done, then L0 and L1 invalidated so later
                // loads see other waves' writes (stores write through to L2).
                self.waitcnt(Some(0), Some(0))?;
                self.loads.clear();
                self.smem.clear();
                self.ds = false;
                self.vscnt0()?;
                self.enc("BUFFER_GL1_INV", "ENC_MUBUF", &[])?;
                self.enc("BUFFER_GL0_INV", "ENC_MUBUF", &[])?;
            }
            MI::Label(l) => {
                self.drain()?;
                if self.lds_and_vmem {
                    self.vscnt0()?;
                }
                self.labels.insert(*l, self.words.len());
                self.vmem_read_any = self.uses_vmem;
            }
            MI::Branch { name, target } => {
                self.drain()?;
                if self.lds_and_vmem {
                    self.vscnt0()?;
                }
                let op = name10(name).map_or_else(|| unsup(format!("{name} has no GFX10.3 form")), Ok)?;
                let p = self.words.len();
                self.sopp(op, 0)?;
                self.fixups.push((p, *target));
            }
            MI::Sopp { name, imm } => {
                let op = match *name {
                    n if n.starts_with("S_WAIT_") => return unsup(format!("{n} (a GFX12 counter)")),
                    n => name10(n).map_or_else(|| unsup(format!("{n} has no GFX10.3 form")), Ok)?,
                };
                self.drain()?;
                self.sopp(op, *imm)?;
            }
            MI::LoopBegin | MI::LoopEnd => {}
            MI::Endpgm => self.sopp("S_ENDPGM", 0)?,
            MI::Scratch { .. } => return unsup("scratch"),
            MI::SendMsgRtnB64 { .. } => return unsup("s_sendmsg_rtn"),
            MI::Export { .. } | MI::BufStore { .. } | MI::ParamLoad { .. } | MI::Interp { .. } => return unsup("graphics"),
            MI::MovDpp { .. } | MI::FmaMixF16Dpp { .. } | MI::FmaMixF16 { .. } => return unsup("DPP and mixed-precision ops"),
            MI::Image { .. } | MI::Sample { .. } => return unsup("images"),
        }
        Ok(())
    }

    /// One VALU op: VOP1/VOP2 when its operands allow, else VOP3.
    fn valu(&mut self, op: &'static str, d: u16, sdst: Option<O>, src: &[O], codes: &[u16], neg: u8) -> Result<(), Error> {
        let vdst = if d >= 256 { d - 256 } else { d };
        // `v_readfirstlane_b32 sN, vM` writes an SGPR: VOP1, as LLVM emits it.
        if op == "V_READFIRSTLANE_B32" {
            return self.enc(op, "ENC_VOP1", &[("VDST", d as u64), ("SRC0", codes[0] as u64)]);
        }
        // `v_fma_f32 d, a, b, d`: VOP2 `v_fmac_f32`.
        if op == "V_FMA_F32" && sdst.is_none() && neg == 0 && d >= 256 && codes.len() == 3 && codes[2] == d {
            let pair = if codes[1] >= 256 {
                Some((codes[0], codes[1] - 256))
            } else if codes[0] >= 256 {
                Some((codes[1], codes[0] - 256))
            } else {
                None
            };
            if let Some((c0, v1)) = pair {
                self.enc("V_FMAC_F32", "ENC_VOP2", &[("VDST", vdst as u64), ("SRC0", c0 as u64), ("VSRC1", v1 as u64)])?;
                if c0 == LITERAL {
                    self.literal(&src[..2]);
                }
                return Ok(());
            }
        }
        if sdst.is_none() && neg == 0 && d >= 256 {
            if let Some((cop, enc, c0, c1)) = compact10(op, codes) {
                let mut f: Vec<(&str, u64)> = vec![("VDST", vdst as u64), ("SRC0", c0 as u64)];
                if let Some(c1) = c1 {
                    f.push(("VSRC1", (c1 - 256) as u64));
                }
                self.enc(cop, enc, &f)?;
                self.literal(src);
                return Ok(());
            }
        }
        let names = ["SRC0", "SRC1", "SRC2"];
        let mut f: Vec<(&str, u64)> = vec![("VDST", vdst as u64)];
        for (i, c) in codes.iter().enumerate() {
            f.push((names[i], *c as u64));
        }
        if neg != 0 {
            f.push(("NEG", neg as u64));
        }
        let enc = if let Some(sd) = sdst {
            f.push(("SDST", self.code(sd) as u64));
            "VOP3_SDST_ENC"
        } else {
            "ENC_VOP3"
        };
        self.enc(op, enc, &f)?;
        self.literal(src);
        Ok(())
    }
}

/// The VOP1/VOP2 form of a GFX10.3 VALU op when its sources fit, as
/// [`crate::emit`]'s `compact` does for GFX12.
fn compact10(name: &'static str, codes: &[u16]) -> Option<(&'static str, &'static str, u16, Option<u16>)> {
    if ["CNDMASK", "_CO_", "FMAC", "FMAMK", "FMAAK", "DOT2", "READ", "WRITELANE"].iter().any(|x| name.contains(x)) {
        return None;
    }
    match codes {
        [c0] if E::has(name, "ENC_VOP1") => Some((name, "ENC_VOP1", *c0, None)),
        [c0, c1] if E::has(name, "ENC_VOP2") => {
            if *c1 >= 256 {
                return Some((name, "ENC_VOP2", *c0, Some(*c1)));
            }
            if *c0 < 256 {
                return None;
            }
            const COMMUTATIVE: [&str; 14] = [
                "V_ADD_F32", "V_MUL_F32", "V_ADD_NC_U32", "V_AND_B32", "V_OR_B32", "V_XOR_B32", "V_MIN_F32", "V_MAX_F32", "V_MIN_U32",
                "V_MAX_U32", "V_MIN_I32", "V_MAX_I32", "V_MUL_U32_U24", "V_MUL_I32_I24",
            ];
            let swapped = if COMMUTATIVE.contains(&name) {
                name
            } else {
                match name {
                    "V_SUB_F32" => "V_SUBREV_F32",
                    "V_SUBREV_F32" => "V_SUB_F32",
                    "V_SUB_NC_U32" => "V_SUBREV_NC_U32",
                    "V_SUBREV_NC_U32" => "V_SUB_NC_U32",
                    _ => return None,
                }
            };
            E::has(swapped, "ENC_VOP2").then_some((swapped, "ENC_VOP2", *c1, Some(*c0)))
        }
        _ => None,
    }
}

/// Emit GFX10.3 machine code for `mi` under `asg`.
pub fn emit(mi: &[MI], vregs: &[VRegInfo], asg: &Assignment) -> Result<Vec<u32>, Error> {
    let uses_ds = mi.iter().any(|m| matches!(m, MI::Ds { .. }));
    let uses_vmem = mi.iter().any(|m| matches!(m, MI::Global { .. } | MI::Ds { .. }));
    let mut e = E {
        words: vec![],
        asg,
        vregs,
        loads: VecDeque::new(),
        smem: HashSet::new(),
        ds: false,
        has_store: false,
        vmem_read_s: HashSet::new(),
        smem_read_s: HashSet::new(),
        lds_and_vmem: uses_ds && mi.iter().any(|m| matches!(m, MI::Global { .. })),
        vmem_read_any: false,
        uses_vmem,
        labels: HashMap::new(),
        fixups: vec![],
    };
    // Pack the local id as GFX12 delivers it: v0 = x | y << 10 | z << 20.
    e.enc("V_LSHLREV_B32", "ENC_VOP2", &[("VDST", 1), ("SRC0", 128 + 10), ("VSRC1", 1)])?;
    e.enc("V_LSHLREV_B32", "ENC_VOP2", &[("VDST", 2), ("SRC0", 128 + 20), ("VSRC1", 2)])?;
    e.enc("V_OR3_B32", "ENC_VOP3", &[("VDST", 0), ("SRC0", 256), ("SRC1", 257), ("SRC2", 258)])?;
    for m in mi {
        e.emit(m)?;
    }
    for (at, l) in std::mem::take(&mut e.fixups) {
        let target = *e.labels.get(&l).ok_or_else(|| Error::Internal(format!("gfx1036: branch to undefined label {l}")))?;
        let simm = crate::asm::checked_branch_simm16(at, target, e.words.len()).map_err(|m| Error::Unsupported(m.into()))?;
        e.words[at] = (e.words[at] & 0xffff_0000) | simm as u32;
    }
    for _ in 0..64 {
        e.sopp("S_CODE_END", 0)?;
    }
    Ok(e.words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_map_to_gfx10_3() {
        assert_eq!(name10("GLOBAL_LOAD_B32"), Some("GLOBAL_LOAD_DWORD"));
        assert_eq!(name10("GLOBAL_LOAD_B128"), Some("GLOBAL_LOAD_DWORDX4"));
        assert_eq!(name10("GLOBAL_STORE_B32"), Some("GLOBAL_STORE_DWORD"));
        assert_eq!(name10("GLOBAL_ATOMIC_OR_B32"), Some("GLOBAL_ATOMIC_OR"));
        assert_eq!(name10("GLOBAL_ATOMIC_MAX_U64"), Some("GLOBAL_ATOMIC_UMAX_X2"));
        assert_eq!(name10("GLOBAL_ATOMIC_ADD_F32"), None);
        assert_eq!(name10("S_AND_NOT1_B32"), Some("S_ANDN2_B32"));
        assert_eq!(name10("S_LOAD_B96"), None);
        assert_eq!(name10("S_ADD_CO_U32"), Some("S_ADD_U32"));
        assert_eq!(name10("V_CLZ_I32_U32"), Some("V_FFBH_U32"));
        assert_eq!(name10("V_FMA_F32"), Some("V_FMA_F32"));
        assert_eq!(name10("DS_LOAD_B32"), Some("DS_READ_B32"));
        assert_eq!(name10("S_WAIT_LOADCNT"), None);
    }

    #[test]
    fn swapped_operand_codes() {
        assert_eq!((M0_10, NULL_10), (124, 125));
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    /// The memory barrier's cache invalidates encode as `llvm-mc -mcpu=gfx1036`
    /// assembles `buffer_gl1_inv` / `buffer_gl0_inv`.
    #[test]
    fn cache_invalidates_encode() {
        for (n, w0) in [("BUFFER_GL1_INV", 0xe1c8_0000u32), ("BUFFER_GL0_INV", 0xe1c4_0000)] {
            let w = RDNA2.encode(n, "ENC_MUBUF", "default", &[]).unwrap();
            assert_eq!(w, [w0, 0], "{n}");
        }
    }
}
