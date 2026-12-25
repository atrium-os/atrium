//! Final emission: physical registers, wait-counter and hazard insertion,
//! encoding, branch fixups.
//!
//! Waits (GFX12 split counters): global loads and returning atomics count on
//! LOADCNT and complete in order, so a use of a pending result waits until
//! only the younger loads are outstanding. At labels and branches all loads
//! are drained (conservative; refined later).
//!
//! Hazards (conservative first cut, to be narrowed against the ISA guide and
//! R9700 microtests):
//! * an SGPR written by a VALU (compares, `v_div_scale`) is read by anything
//!   → `s_wait_alu` with `va_sdst = 0` first;
//! * an SGPR read by a VALU as a lane mask or operand is then written by a
//!   SALU → `s_wait_alu` with `sa_sdst = 0` first;
//! * a transcendental result (`v_rcp`) is read by a VALU → `s_wait_alu`
//!   with `va_vdst = 0` first;
//! * before every branch all of the above are resolved, since the tracking
//!   is linear and a loop's back edge would otherwise skip it.

use crate::asm::{inline_const, Asm, EXEC_LO, LITERAL};
use crate::mir::*;
use crate::regalloc::Assignment;
use std::collections::{HashMap, HashSet, VecDeque};

const VCC_LO: u16 = 106;
/// `s_wait_alu` immediates (DEPCTR fields; 0xffff waits for nothing).
const WAIT_VA_SDST: u16 = 0xf1ff;
const WAIT_SA_SDST: u16 = 0xfffe;
const WAIT_VA_VDST: u16 = 0x0fff;

struct E<'a> {
    a: Asm,
    asg: &'a Assignment,
    vregs: &'a [VRegInfo],
    loads: VecDeque<Vec<u16>>,
    /// Outstanding LDS ops in issue order (returned registers; empty for
    /// stores). DSCNT counts them all and LDS returns in order.
    ds: VecDeque<Vec<u16>>,
    /// True if an unwaited `DS_STORE` has been issued since the last full `S_WAIT_DSCNT 0`.
    has_ds_store: bool,
    /// Pre-scanned once for the function so `Barrier` / `MemoryBarrier` still wait across branches.
    any_ds_store: bool,
    /// Outstanding sample ops in issue order (SAMPLECNT).
    samples: VecDeque<Vec<u16>>,
    /// Outstanding BVH intersection ops in issue order (BVHCNT).
    bvh: VecDeque<Vec<u16>>,
    /// True if an unwaited VMEM store was issued (STORECNT).
    has_store: bool,
    /// True if an unwaited dynamic-address (`vaddr: Some(_)`) scratch store was issued.
    has_dyn_scratch_store: bool,
    valu_wrote_s: HashSet<u16>,
    valu_read_s: HashSet<u16>,
    trans: HashSet<u16>,
    /// SGPRs an outstanding SMEM load will write (KMCNT; out of order).
    smem: HashSet<u16>,
    /// Outstanding export ops in issue order (source VGPRs; EXPCNT).
    exports: VecDeque<Vec<u16>>,
    labels: HashMap<u32, usize>,
    fixups: Vec<(usize, u32)>,
}

impl<'a> E<'a> {
    /// Operand code, plus the register codes it covers (`n` registers).
    fn code(&self, o: O) -> u16 {
        match o {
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

    fn wait_for(&mut self, regs: &[u16]) {
        if let Some(i) = self.loads.iter().rposition(|l| l.iter().any(|r| regs.contains(r))) {
            let left = self.loads.len() - 1 - i;
            self.a.sopp("S_WAIT_LOADCNT", left as u16);
            self.loads.drain(..=i);
        }
        if let Some(i) = self.ds.iter().rposition(|l| l.iter().any(|r| regs.contains(r))) {
            let left = self.ds.len() - 1 - i;
            self.a.sopp("S_WAIT_DSCNT", left as u16);
            self.ds.drain(..=i);
            if left == 0 {
                self.has_ds_store = false;
            }
        }
        if let Some(i) = self.samples.iter().rposition(|l| l.iter().any(|r| regs.contains(r))) {
            let left = self.samples.len() - 1 - i;
            self.a.sopp("S_WAIT_SAMPLECNT", left as u16);
            self.samples.drain(..=i);
        }
        if let Some(i) = self.bvh.iter().rposition(|l| l.iter().any(|r| regs.contains(r))) {
            let left = self.bvh.len() - 1 - i;
            self.a.sopp("S_WAIT_BVHCNT", left as u16);
            self.bvh.drain(..=i);
        }
    }

    /// Wait on `EXPCNT` before overwriting any VGPR still being read by an in-flight `EXPORT`.
    fn wait_exp_for(&mut self, writes: &[u16]) {
        if let Some(i) = self.exports.iter().rposition(|l| l.iter().any(|r| writes.contains(r))) {
            let left = self.exports.len() - 1 - i;
            self.a.sopp("S_WAIT_EXPCNT", left as u16);
            self.exports.drain(..=i);
        }
    }

    /// Wait for every SMEM load if any of `regs` is one of its destinations.
    fn wait_k(&mut self, regs: &[u16]) {
        if regs.iter().any(|r| self.smem.contains(r)) {
            self.a.sopp("S_WAIT_KMCNT", 0);
            self.smem.clear();
        }
    }

    fn drain(&mut self) {
        if !self.smem.is_empty() {
            self.a.sopp("S_WAIT_KMCNT", 0);
            self.smem.clear();
        }
        if !self.loads.is_empty() {
            self.a.sopp("S_WAIT_LOADCNT", 0);
            self.loads.clear();
        }
        if !self.samples.is_empty() {
            self.a.sopp("S_WAIT_SAMPLECNT", 0);
            self.samples.clear();
        }
        if !self.bvh.is_empty() {
            self.a.sopp("S_WAIT_BVHCNT", 0);
            self.bvh.clear();
        }
        if self.has_store {
            self.a.sopp("S_WAIT_STORECNT", 0);
            self.has_store = false;
            self.has_dyn_scratch_store = false;
        }
        self.drain_ds_loads();
    }

    fn drain_ds_loads(&mut self) {
        if self.ds.iter().any(|r| !r.is_empty()) {
            self.a.sopp("S_WAIT_DSCNT", 0);
            self.has_ds_store = false;
        }
        self.ds.clear();
    }

    fn drain_ds(&mut self) {
        if !self.ds.is_empty() || self.has_ds_store || self.any_ds_store {
            self.a.sopp("S_WAIT_DSCNT", 0);
            self.ds.clear();
            self.has_ds_store = false;
        }
    }

    fn sgpr_reads(&mut self, codes: &[u16]) {
        if codes.iter().any(|c| self.valu_wrote_s.contains(c)) {
            self.a.sopp("S_WAIT_ALU", WAIT_VA_SDST);
            self.valu_wrote_s.clear();
        }
    }

    /// Resolve every tracked ALU hazard. Tracking is linear, so before a
    /// branch (a loop's back edge in particular) nothing may stay pending.
    fn flush_alu(&mut self) {
        let mut w = 0xffffu16;
        if !self.valu_wrote_s.is_empty() {
            w &= WAIT_VA_SDST;
        }
        if !self.valu_read_s.is_empty() {
            w &= WAIT_SA_SDST;
        }
        if !self.trans.is_empty() {
            w &= WAIT_VA_VDST;
        }
        if w != 0xffff {
            self.a.sopp("S_WAIT_ALU", w);
        }
        self.valu_wrote_s.clear();
        self.valu_read_s.clear();
        self.trans.clear();
    }

    fn emit(&mut self, m: &MI) {
        match m {
            MI::Valu { name, dst, sdst, src, neg } => {
                let (dw, sws) = valu_widths(name);
                let codes: Vec<u16> = src.iter().map(|s| self.code(*s)).collect();
                if *name == "V_CNDMASK_B32" {
                    debug_assert!(
                        codes.get(2).copied().is_some_and(|c| c < LITERAL),
                        "V_CNDMASK_B32 SRC2 must be SGPR/const, got {codes:?}",
                    );
                }
                if matches!(*name, "V_READLANE_B32" | "V_WRITELANE_B32") {
                    debug_assert!(
                        codes.get(1).copied().is_some_and(|c| c < LITERAL),
                        "{name} lane selector must be SGPR/inline const, got {codes:?}",
                    );
                }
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
                    let vwrites: Vec<u16> = (d..d + dw as u16).collect();
                    self.wait_exp_for(&vwrites);
                    touch.extend(vwrites);
                }
                self.wait_for(&touch);
                let mut kregs = sreads.clone();
                if d < 256 {
                    kregs.extend(d..d + dw as u16);
                }
                if let Some(sd) = sdst {
                    kregs.push(self.code(*sd));
                }
                self.wait_k(&kregs);
                self.sgpr_reads(&sreads);
                if vreads.iter().any(|r| self.trans.contains(r)) {
                    self.a.sopp("S_WAIT_ALU", WAIT_VA_VDST);
                    self.trans.clear();
                }
                for s in &sreads {
                    self.valu_read_s.insert(*s);
                }
                let vdst_field = if d >= 256 { d - 256 } else { d };
                // Compact `V_FMA_F32 d, s0, s1, d` into 32-bit `V_FMAC_F32` (1 dword vs 2 dwords).
                if *name == "V_FMA_F32" && sdst.is_none() && *neg == 0 && d >= 256 && codes.len() == 3 && codes[2] == d {
                    let pair = if codes[1] >= 256 {
                        Some((codes[0], codes[1] - 256))
                    } else if codes[0] >= 256 {
                        Some((codes[1], codes[0] - 256))
                    } else {
                        None
                    };
                    if let Some((c0, v1)) = pair {
                        self.a.emit(
                            "V_FMAC_F32",
                            "ENC_VOP2",
                            &[("VDST", vdst_field as u64), ("SRC0", c0 as u64), ("VSRC1", v1 as u64)],
                        );
                        if c0 == LITERAL {
                            if let Some(l) = src[..2].iter().find_map(|s| match s {
                                O::Imm(b) if inline_const(*b).is_none() => Some(*b),
                                _ => None,
                            }) {
                                self.a.words.push(l);
                            }
                        }
                        return;
                    }
                }
                // Compact `V_FMA_F32 d, s0, v1, imm32` into 64-bit `V_FMAAK_F32` (saves VGPR + VOP2 issue).
                if *name == "V_FMA_F32" && sdst.is_none() && *neg == 0 && d >= 256 && codes.len() == 3 {
                    if let O::Imm(lit_k) = src[2] {
                        if inline_const(lit_k).is_none() {
                            let pair = if codes[1] >= 256 && codes[0] != LITERAL {
                                Some((codes[0], codes[1] - 256))
                            } else if codes[0] >= 256 && codes[1] != LITERAL {
                                Some((codes[1], codes[0] - 256))
                            } else {
                                None
                            };
                            if let Some((c0, v1)) = pair {
                                self.a.emit(
                                    "V_FMAAK_F32",
                                    "VOP2_INST_LITERAL",
                                    &[
                                        ("VDST", vdst_field as u64),
                                        ("SRC0", c0 as u64),
                                        ("VSRC1", v1 as u64),
                                        ("LITERAL", lit_k as u64),
                                    ],
                                );
                                return;
                            }
                        }
                    }
                    // Compact `V_FMA_F32 d, s0, imm32, v1` into 64-bit `V_FMAMK_F32`.
                    if codes[2] >= 256 {
                        let mk = match (src[0], src[1]) {
                            (O::Imm(lit_k), _) if inline_const(lit_k).is_none() && codes[1] != LITERAL => {
                                Some((codes[1], lit_k))
                            }
                            (_, O::Imm(lit_k)) if inline_const(lit_k).is_none() && codes[0] != LITERAL => {
                                Some((codes[0], lit_k))
                            }
                            _ => None,
                        };
                        if let Some((c0, lit_k)) = mk {
                            self.a.emit(
                                "V_FMAMK_F32",
                                "VOP2_INST_LITERAL",
                                &[
                                    ("VDST", vdst_field as u64),
                                    ("SRC0", c0 as u64),
                                    ("LITERAL", lit_k as u64),
                                    ("VSRC1", (codes[2] - 256) as u64),
                                ],
                            );
                            return;
                        }
                    }
                }
                // Compact VOP1 / VOP2 (one dword) when the operands allow it.
                if sdst.is_none() && *neg == 0 && d >= 256 {
                    if let Some((op, enc, c0, c1)) = compact(name, &codes) {
                        let mut f: Vec<(&str, u64)> = vec![("VDST", vdst_field as u64), ("SRC0", c0 as u64)];
                        if let Some(c1) = c1 {
                            f.push(("VSRC1", (c1 - 256) as u64));
                        }
                        self.a.emit(op, enc, &f);
                        if let Some(l) = src.iter().find_map(|s| match s {
                            O::Imm(b) if inline_const(*b).is_none() => Some(*b),
                            _ => None,
                        }) {
                            self.a.words.push(l);
                        }
                        if *name == "V_RCP_F32" || *name == "V_RCP_IFLAG_F32" || *name == "V_SQRT_F32" {
                            self.trans.insert(d);
                        }
                        return;
                    }
                }
                let names = ["SRC0", "SRC1", "SRC2"];
                let mut f: Vec<(&str, u64)> = vec![("VDST", vdst_field as u64)];
                for (i, c) in codes.iter().enumerate() {
                    f.push((names[i], *c as u64));
                }
                if *neg != 0 {
                    f.push(("NEG", *neg as u64));
                }
                let enc = if let Some(sd) = sdst {
                    let s = self.code(*sd);
                    f.push(("SDST", s as u64));
                    self.valu_wrote_s.insert(s);
                    "VOP3_SDST_ENC"
                } else {
                    "ENC_VOP3"
                };
                self.a.emit(name, enc, &f);
                if let Some(l) = src.iter().find_map(|s| match s {
                    O::Imm(b) if inline_const(*b).is_none() => Some(*b),
                    _ => None,
                }) {
                    self.a.words.push(l);
                }
                if d < 256 {
                    self.valu_wrote_s.insert(d);
                }
                if d >= 256 && (*name == "V_RCP_F32" || *name == "V_RCP_IFLAG_F32" || *name == "V_SQRT_F32") {
                    self.trans.insert(d);
                }
            }
            MI::Salu { name, dst, src } => {
                let codes: Vec<u16> = src.iter().map(|s| self.code(*s)).collect();
                let d = self.code(*dst);
                let mut kregs = codes.clone();
                kregs.push(d);
                self.wait_k(&kregs);
                self.sgpr_reads(&codes);
                if self.valu_read_s.contains(&d) {
                    self.a.sopp("S_WAIT_ALU", WAIT_SA_SDST);
                    self.valu_read_s.clear();
                }
                if codes.len() == 1 {
                    self.a.sop1(name, d, codes[0]);
                } else {
                    self.a.sop2(name, d, codes[0], codes[1]);
                }
                if let Some(l) = src.iter().find_map(|s| match s {
                    O::Imm(b) if inline_const(*b).is_none() => Some(*b),
                    _ => None,
                }) {
                    self.a.words.push(l);
                }
            }
            MI::Sopc { name, src } => {
                let codes: Vec<u16> = src.iter().map(|s| self.code(*s)).collect();
                self.wait_k(&codes);
                self.sgpr_reads(&codes);
                self.a.sopc(name, codes[0], codes[1]);
                if let Some(l) = src.iter().find_map(|s| match s {
                    O::Imm(b) if inline_const(*b).is_none() => Some(*b),
                    _ => None,
                }) {
                    self.a.words.push(l);
                }
            }
            MI::Global { name, vdst, vaddr, saddr, data, ioff, th, scope } => {
                let (dw, sw) = global_widths(name);
                let dw = dw as u16;
                let sw = sw as u16;
                let is_flat64 = *saddr == O::Imm(u32::from(crate::asm::NULL));
                let mut touch = self.regs(*vaddr, if is_flat64 { 2 } else { 1 });
                if let Some(x) = data {
                    touch.extend(self.regs(*x, sw));
                }
                let dregs = vdst.map(|x| self.regs(x, dw)).unwrap_or_default();
                if !dregs.is_empty() {
                    self.wait_exp_for(&dregs);
                }
                touch.extend(dregs.iter().copied());
                self.wait_for(&touch);
                let sa = if is_flat64 {
                    crate::asm::NULL
                } else {
                    let s = self.code(*saddr) as u8;
                    debug_assert_eq!(s % 2, 0);
                    self.wait_k(&[s as u16, s as u16 + 1]);
                    self.sgpr_reads(&[s as u16, s as u16 + 1]);
                    u16::from(s)
                };
                let mut f: Vec<(&str, u64)> = vec![
                    ("VADDR", (self.code(*vaddr) - 256) as u64),
                    ("SADDR", sa as u64),
                    ("IOFFSET", (*ioff as u32 & 0xff_ffff) as u64),
                    ("TH", *th as u64),
                    ("SCOPE", *scope as u64),
                ];
                if let Some(x) = vdst {
                    f.push(("VDST", (self.code(*x) - 256) as u64));
                }
                if let Some(x) = data {
                    f.push(("VSRC", (self.code(*x) - 256) as u64));
                }
                self.a.emit(name, "ENC_VGLOBAL", &f);
                if !dregs.is_empty() {
                    self.loads.push_back(dregs);
                } else if vdst.is_none() {
                    self.has_store = true;
                }
            }
            MI::Smem { name, sdst, sbase, soff, ioff } => {
                let n: u16 = match *name {
                    "S_LOAD_B32" => 1,
                    "S_LOAD_B64" => 2,
                    "S_LOAD_B96" => 3,
                    "S_LOAD_B128" => 4,
                    "S_LOAD_B256" => 8,
                    _ => 16,
                };
                let d = self.code(*sdst);
                let sb = self.code(*sbase);
                debug_assert_eq!(sb % 2, 0);
                let so = soff.map(|o| self.code(o));
                let mut reads = vec![sb, sb + 1];
                reads.extend(so);
                let mut k = reads.clone();
                k.extend(d..d + n);
                self.wait_k(&k);
                self.sgpr_reads(&reads);
                if (d..d + n).any(|r| self.valu_read_s.contains(&r)) {
                    self.a.sopp("S_WAIT_ALU", WAIT_SA_SDST);
                    self.valu_read_s.clear();
                }
                self.a.emit(name, "ENC_SMEM", &[
                    ("SDATA", d as u64),
                    ("SBASE", (sb / 2) as u64),
                    ("SOFFSET", so.unwrap_or(crate::asm::NULL) as u64),
                    ("IOFFSET", (*ioff as u32 & 0xff_ffff) as u64),
                ]);
                self.smem.extend(d..d + n);
            }
            MI::Ds { name, vdst, addr, data, data1, off } => {
                let (dw, d0w, d1w): (u16, u16, u16) = if *name == "DS_BVH_STACK_PUSH8_POP1_RTN_B32" {
                    (1, 1, 8)
                } else if *name == "DS_BVH_STACK_PUSH4_POP1_RTN_B32" {
                    (1, 1, 4)
                } else {
                    let w = ds_width(name) as u16;
                    (w, w, w)
                };
                let mut touch = self.regs(*addr, 1);
                if let Some(x) = data {
                    touch.extend(self.regs(*x, d0w));
                }
                if let Some(x) = data1 {
                    touch.extend(self.regs(*x, d1w));
                }
                let dregs = vdst.map(|x| self.regs(x, dw)).unwrap_or_default();
                if !dregs.is_empty() {
                    self.wait_exp_for(&dregs);
                }
                touch.extend(dregs.iter().copied());
                self.wait_for(&touch);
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
                self.a.emit(name, "ENC_VDS", &f);
                if dregs.is_empty() {
                    self.has_ds_store = true;
                    if !self.ds.is_empty() {
                        self.ds.push_back(dregs);
                    }
                } else {
                    self.ds.push_back(dregs);
                }
            }
            MI::Scratch { name, vdst, vaddr, data, ioff } => {
                let w: u16 = if name.ends_with("B128") { 4 } else if name.ends_with("B96") { 3 } else if name.ends_with("B64") { 2 } else { 1 };
                let mut touch = vec![];
                if let Some(x) = vaddr {
                    touch.extend(self.regs(*x, 1));
                }
                if let Some(x) = data {
                    touch.extend(self.regs(*x, w));
                }
                let dregs = vdst.map(|x| self.regs(x, w)).unwrap_or_default();
                if !dregs.is_empty() {
                    self.wait_exp_for(&dregs);
                }
                touch.extend(dregs.iter().copied());
                self.wait_for(&touch);
                // Dynamic scratch loads/stores may alias other scratch accesses on the
                // same lane at a distinct runtime address, so wait for pending stores first.
                if vdst.is_some()
                    && self.has_store
                    && (vaddr.is_some() || self.has_dyn_scratch_store)
                {
                    self.a.sopp("S_WAIT_STORECNT", 0);
                    self.has_store = false;
                    self.has_dyn_scratch_store = false;
                }
                let (sve, va) = match vaddr {
                    Some(v) => (1u64, (self.code(*v) - 256) as u64),
                    None => (0u64, 0u64),
                };
                let mut f: Vec<(&str, u64)> = vec![
                    ("SADDR", crate::asm::NULL as u64),
                    ("SVE", sve),
                    ("VADDR", va),
                    ("IOFFSET", (*ioff as u32 & 0xff_ffff) as u64),
                ];
                if let Some(x) = vdst {
                    f.push(("VDST", (self.code(*x) - 256) as u64));
                }
                if let Some(x) = data {
                    f.push(("VSRC", (self.code(*x) - 256) as u64));
                }
                self.a.emit(name, "ENC_VSCRATCH", &f);
                if !dregs.is_empty() {
                    self.loads.push_back(dregs);
                } else if vdst.is_none() {
                    self.has_store = true;
                    if vaddr.is_some() {
                        self.has_dyn_scratch_store = true;
                    }
                }
            }
            MI::Barrier => {
                // LDS and global/image/memory writes before the barrier are visible after it.
                self.drain_ds();
                if self.has_store {
                    self.a.sopp("S_WAIT_STORECNT", 0);
                    self.has_store = false;
                    self.has_dyn_scratch_store = false;
                }
                if !self.loads.is_empty() {
                    self.a.sopp("S_WAIT_LOADCNT", 0);
                    self.loads.clear();
                }
                self.a.emit("S_BARRIER_SIGNAL", "ENC_SOP1", &[("SSRC0", 193), ("SDST", 0)]); // -1: the workgroup barrier
                self.a.sopp("S_BARRIER_WAIT", 0xffff);
            }
            MI::MemoryBarrier => {
                // Flush LDS and pending VMEM stores/loads unconditionally before
                // issuing device-scope GL0/GL1/GL2 writeback+invalidate (`SCOPE = 2`).
                self.drain_ds();
                self.a.sopp("S_WAIT_STORECNT", 0);
                self.a.sopp("S_WAIT_LOADCNT", 0);
                self.has_store = false;
                self.has_dyn_scratch_store = false;
                self.loads.clear();
                self.a.emit(
                    "GLOBAL_WBINV",
                    "ENC_VGLOBAL",
                    &[("SADDR", crate::asm::NULL as u64), ("SCOPE", 2)],
                );
                self.a.sopp("S_WAIT_STORECNT", 0);
                self.a.sopp("S_WAIT_LOADCNT", 0);
            }
            MI::SendMsgRtnB64 { sdst, msg } => {
                let d = self.code(*sdst);
                debug_assert_eq!(d % 2, 0);
                self.wait_k(&[d, d + 1]);
                if self.valu_read_s.contains(&d) || self.valu_read_s.contains(&(d + 1)) {
                    self.a.sopp("S_WAIT_ALU", WAIT_SA_SDST);
                    self.valu_read_s.clear();
                }
                self.a.emit(
                    "S_SENDMSG_RTN_B64",
                    "ENC_SOP1",
                    &[("SDST", d as u64), ("SSRC0", *msg as u64)],
                );
                self.smem.extend([d, d + 1]);
            }
            MI::Label(l) => {
                self.drain();
                self.labels.insert(*l, self.a.pos());
            }
            MI::Branch { name, target } => {
                self.drain();
                if !self.exports.is_empty() {
                    self.a.sopp("S_WAIT_EXPCNT", 0);
                    self.exports.clear();
                }
                self.flush_alu();
                let p = self.a.branch(name);
                self.fixups.push((p, *target));
            }
            MI::Export { tgt, src, done, .. } => {
                let regs: Vec<u16> = src.iter().flatten().flat_map(|x| self.regs(*x, 1)).collect();
                self.wait_for(&regs);
                self.flush_alu();
                let mut f: Vec<(&str, u64)> = vec![("TGT", *tgt as u64), ("DONE", *done as u64), ("ROW_EN", 0)];
                let mut en = 0u64;
                for (i, (x, name)) in src.iter().zip(["VSRC0", "VSRC1", "VSRC2", "VSRC3"]).enumerate() {
                    let r = x.map(|x| self.code(x) - 256).unwrap_or(0);
                    if x.is_some() {
                        en |= 1 << i;
                    }
                    f.push((name, r as u64));
                }
                f.push(("EN", en));
                self.a.emit("EXPORT", "ENC_VEXPORT", &f);
                if !regs.is_empty() {
                    self.exports.push_back(regs);
                }
            }
            MI::BufStore { data, vindex, rsrc, soff, ioff } => {
                let mut regs = self.regs(*data, 4);
                regs.extend(self.regs(*vindex, 1));
                self.wait_for(&regs);
                let so = self.code(*soff);
                self.sgpr_reads(&[so, *rsrc as u16, *rsrc as u16 + 1, *rsrc as u16 + 2, *rsrc as u16 + 3]);
                self.flush_alu();
                self.a.emit("BUFFER_STORE_B128", "ENC_VBUFFER", &[
                    ("VDATA", (self.code(*data) - 256) as u64),
                    ("VADDR", (self.code(*vindex) - 256) as u64),
                    ("RSRC", *rsrc as u64),
                    ("SOFFSET", so as u64),
                    ("IOFFSET", *ioff as u64),
                    ("IDXEN", 1),
                    ("OFFEN", 0),
                    ("FORMAT", 0),
                    // Device scope, as Mesa's coherent attribute ring
                    // stores: the SPI reads them back through GL2.
                    ("SCOPE", 2),
                    ("TH", 0),
                ]);
            }
            MI::Vintrp { .. } => unreachable!("isel emits VINTRP only for GFX10.3"),
            MI::ParamLoad { vdst, attr, chan } => {
                let dregs = self.regs(*vdst, 1);
                self.wait_exp_for(&dregs);
                self.flush_alu();
                self.a.emit("DS_PARAM_LOAD", "ENC_VDSDIR", &[
                    ("VDST", (self.code(*vdst) - 256) as u64),
                    ("ATTR", *attr as u64),
                    ("ATTR_CHAN", *chan as u64),
                    ("WAIT_VA_VDST", 15),
                    ("WAIT_VM_VSRC", 1),
                ]);
            }
            MI::Interp { name, vdst, src, wait_exp } => {
                let dregs = self.regs(*vdst, 1);
                self.wait_exp_for(&dregs);
                let regs: Vec<u16> = src.iter().flat_map(|x| self.regs(*x, 1)).collect();
                self.wait_for(&regs);
                self.flush_alu();
                self.a.emit(name, "ENC_VINTERP", &[
                    ("VDST", (self.code(*vdst) - 256) as u64),
                    ("SRC0", self.code(src[0]) as u64),
                    ("SRC1", self.code(src[1]) as u64),
                    ("SRC2", self.code(src[2]) as u64),
                    ("WAIT_EXP", (*wait_exp).min(7) as u64),
                ]);
            }
            MI::MovDpp { vdst, src, ctrl } => {
                let dregs = self.regs(*vdst, 1);
                self.wait_exp_for(&dregs);
                let mut regs = self.regs(*src, 1);
                regs.extend(dregs);
                self.wait_for(&regs);
                self.flush_alu();
                self.a.emit_cond("V_MOV_B32", "VOP1_VOP_DPP16", "has_dpp16", &[
                    ("VDST", (self.code(*vdst) - 256) as u64),
                    ("SRC0", 250),
                    ("VSRC0", (self.code(*src) - 256) as u64),
                    ("DPP_CTRL", *ctrl as u64),
                    ("ROW_MASK", 0xf),
                    ("BANK_MASK", 0xf),
                ]);
            }
            MI::FmaMixF16Dpp { hi, vdst, p, bary_j, t, ctrl } => {
                let dregs = self.regs(*vdst, 1);
                self.wait_exp_for(&dregs);
                let mut regs = self.regs(*p, 1);
                regs.extend(self.regs(*bary_j, 1));
                regs.extend(self.regs(*t, 1));
                regs.extend(dregs);
                self.wait_for(&regs);
                self.flush_alu();
                let inst = if *hi { "V_FMA_MIXHI_F16" } else { "V_FMA_MIXLO_F16" };
                self.a.emit_cond(inst, "VOP3P_VOP_DPP16", "has_dpp16", &[
                    ("VDST", (self.code(*vdst) - 256) as u64),
                    ("SRC0", 250),
                    ("VSRC0", (self.code(*p) - 256) as u64),
                    ("SRC1", self.code(*bary_j) as u64),
                    ("SRC2", self.code(*t) as u64),
                    ("OPSEL_HI", 0),
                    ("OPSEL", 0),
                    ("DPP_CTRL", *ctrl as u64),
                    ("BOUND_CTRL", 0),
                    ("FI", 1),
                    ("ROW_MASK", 0xf),
                    ("BANK_MASK", 0xf),
                ]);
            }
            MI::FmaMixF16 { hi, vdst, src0, src1, src2 } => {
                let srcs = [*src0, *src1, *src2];
                let mut vreads = vec![];
                let mut sreads = vec![];
                for s in srcs {
                    for r in self.regs(s, 1) {
                        if r >= 256 {
                            vreads.push(r);
                        } else if r < 106 || r == VCC_LO {
                            sreads.push(r);
                        }
                    }
                }
                let d = self.code(*vdst);
                self.wait_exp_for(&[d]);
                let mut touch = vreads.clone();
                touch.push(d);
                self.wait_for(&touch);
                self.wait_k(&sreads);
                self.sgpr_reads(&sreads);
                if vreads.iter().any(|r| self.trans.contains(r)) {
                    self.a.sopp("S_WAIT_ALU", WAIT_VA_VDST);
                    self.trans.clear();
                }
                for s in &sreads {
                    self.valu_read_s.insert(*s);
                }
                let inst = if *hi { "V_FMA_MIXHI_F16" } else { "V_FMA_MIXLO_F16" };
                self.a.emit(
                    inst,
                    "ENC_VOP3P",
                    &[
                        ("VDST", (d - 256) as u64),
                        ("SRC0", self.code(*src0) as u64),
                        ("SRC1", self.code(*src1) as u64),
                        ("SRC2", self.code(*src2) as u64),
                        ("OPSEL_HI", 0),
                        ("OPSEL", 0),
                    ],
                );
                if let Some(l) = srcs.iter().find_map(|s| match s {
                    O::Imm(b) if inline_const(*b).is_none() => Some(*b),
                    _ => None,
                }) {
                    self.a.words.push(l);
                }
            }
            MI::Image { name, vdst, vaddr, rsrc, data, dim, dmask, th, scope, r128, addr_count } => {
                let dw = if *name == "IMAGE_BVH8_INTERSECT_RAY" {
                    10u16
                } else {
                    (*dmask).count_ones().clamp(1, 4) as u16
                };
                let mut touch = self.regs(*vaddr, *addr_count as u16);
                if let Some(x) = data {
                    touch.extend(self.regs(*x, dw));
                }
                let dregs = vdst.map(|x| self.regs(x, dw)).unwrap_or_default();
                if !dregs.is_empty() {
                    self.wait_exp_for(&dregs);
                }
                touch.extend(dregs.iter().copied());
                self.wait_for(&touch);
                let rsrc_words = if *r128 { 4 } else { 8 };
                let rs = self.code(*rsrc);
                debug_assert_eq!(rs % 4, 0);
                let kregs: Vec<u16> = (rs..rs + rsrc_words).collect();
                self.wait_k(&kregs);
                self.sgpr_reads(&kregs);
                let va_base = self.code(*vaddr) - 256;
                let vdata = vdst.or(*data).map(|x| (self.code(x) - 256) as u64).unwrap_or(0);
                let mut f: Vec<(&str, u64)> = vec![
                    ("VDATA", vdata),
                    ("RSRC", rs as u64),
                    ("DIM", *dim as u64),
                    ("DMASK", *dmask as u64),
                    ("TH", *th as u64),
                    ("SCOPE", *scope as u64),
                    ("R128", u64::from(*r128)),
                ];
                let vaddr_names = ["VADDR0", "VADDR1", "VADDR2", "VADDR3", "VADDR4"];
                let offsets: &[u16] = if *name == "IMAGE_BVH8_INTERSECT_RAY" {
                    &[0, 2, 4, 7, 10]
                } else {
                    &[0, 1, 2, 3, 4]
                };
                let n_vaddr = if *name == "IMAGE_BVH8_INTERSECT_RAY" {
                    5
                } else {
                    (*addr_count as usize).min(5)
                };
                for (field, &off) in vaddr_names.iter().zip(offsets.iter()).take(n_vaddr) {
                    f.push((*field, (va_base + off) as u64));
                }
                self.a.emit(name, "ENC_VIMAGE", &f);
                if *name == "IMAGE_BVH8_INTERSECT_RAY" {
                    self.bvh.push_back(dregs);
                } else if vdst.is_some() {
                    self.loads.push_back(dregs);
                } else {
                    self.has_store = true;
                }
            }
            MI::Sample { name, vdst, vaddr, rsrc, samp, dim, dmask, unorm, addr_count } => {
                let dw = if name.starts_with("IMAGE_GATHER4") {
                    4u16
                } else {
                    (*dmask).count_ones().clamp(1, 4) as u16
                };
                let mut touch = self.regs(*vaddr, *addr_count as u16);
                let dregs = self.regs(*vdst, dw);
                self.wait_exp_for(&dregs);
                touch.extend(dregs.iter().copied());
                self.wait_for(&touch);
                let rs = self.code(*rsrc);
                let sp = self.code(*samp);
                debug_assert_eq!(rs % 4, 0);
                debug_assert_eq!(sp % 4, 0);
                let mut kregs: Vec<u16> = (rs..rs + 8).collect();
                kregs.extend(sp..sp + 4);
                self.wait_k(&kregs);
                self.sgpr_reads(&kregs);
                let va_base = self.code(*vaddr) - 256;
                let mut f: Vec<(&str, u64)> = vec![
                    ("VDATA", (self.code(*vdst) - 256) as u64),
                    ("RSRC", rs as u64),
                    ("SAMP", sp as u64),
                    ("DIM", *dim as u64),
                    ("DMASK", *dmask as u64),
                    ("UNORM", u64::from(*unorm)),
                    ("R128", 0),
                ];
                let vaddr_names = ["VADDR0", "VADDR1", "VADDR2", "VADDR3"];
                for (i, field) in vaddr_names.iter().enumerate().take((*addr_count as usize).min(4)) {
                    f.push((*field, (va_base + i as u16) as u64));
                }
                self.a.emit(name, "ENC_VSAMPLE", &f);
                self.samples.push_back(dregs);
            }
            MI::Sopp { name, imm } => {
                self.drain();
                self.drain_ds();
                self.a.sopp(name, *imm);
            }
            MI::LoopBegin | MI::LoopEnd => {}
            MI::Endpgm => self.a.sopp("S_ENDPGM", 0),
        }
    }
}

/// Emit machine code for `mi` under `asg`.
pub fn emit(mi: &[MI], vregs: &[VRegInfo], asg: &Assignment) -> Result<Vec<u32>, crate::Error> {
    let mut e = E {
        a: Asm::default(),
        asg,
        vregs,
        loads: VecDeque::new(),
        ds: VecDeque::new(),
        has_ds_store: false,
        any_ds_store: mi.iter().any(|m| matches!(m, MI::Ds { vdst: None, .. })),
        samples: VecDeque::new(),
        bvh: VecDeque::new(),
        has_store: false,
        has_dyn_scratch_store: false,
        valu_wrote_s: HashSet::new(),
        valu_read_s: HashSet::new(),
        trans: HashSet::new(),
        smem: HashSet::new(),
        exports: VecDeque::new(),
        labels: HashMap::new(),
        fixups: vec![],
    };
    for m in mi {
        e.emit(m);
    }
    for (at, l) in std::mem::take(&mut e.fixups) {
        let target = e.labels[&l];
        e.a.patch_branch(at, target)
            .map_err(|msg| crate::Error::Unsupported(msg.into()))?;
    }
    Ok(e.a.words)
}

/// The VOP1 / VOP2 form of a VOP3 op, if it has one and its sources fit:
/// (opcode, encoding, src0, VGPR src1). VOP2 needs a VGPR in src1, so
/// commutative ops (and sub, through its reversed opcode) may swap.
/// Opcodes with implicit VCC operands or accumulators are left in VOP3.
fn compact(name: &'static str, codes: &[u16]) -> Option<(&'static str, &'static str, u16, Option<u16>)> {
    use atrium_rdna4_isa::instruction;
    let has = |op: &str, enc: &str| {
        instruction(op).map_or(false, |d| {
            d.encodings.iter().any(|e| {
                atrium_rdna4_isa::ENCODINGS[e.encoding].name == enc
                    && e.operands.iter().all(|o| o.size != 16)
            })
        })
    };
    if ["CNDMASK", "_CO_", "FMAC", "FMAMK", "FMAAK", "DOT2", "READ", "WRITELANE"].iter().any(|x| name.contains(x)) {
        return None;
    }
    match codes {
        [c0] if has(name, "ENC_VOP1") => Some((name, "ENC_VOP1", *c0, None)),
        [c0, c1] if has(name, "ENC_VOP2") => {
            if *c1 >= 256 {
                return Some((name, "ENC_VOP2", *c0, Some(*c1)));
            }
            if *c0 < 256 {
                return None;
            }
            const COMMUTATIVE: [&str; 14] = [
                "V_ADD_F32", "V_MUL_F32", "V_ADD_NC_U32", "V_AND_B32", "V_OR_B32", "V_XOR_B32",
                "V_MIN_NUM_F32", "V_MAX_NUM_F32", "V_MIN_U32", "V_MAX_U32", "V_MIN_I32", "V_MAX_I32",
                "V_MUL_U32_U24", "V_MUL_I32_I24",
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
            has(swapped, "ENC_VOP2").then_some((swapped, "ENC_VOP2", *c1, Some(*c0)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::{Class, MI, O, VRegInfo};
    use crate::regalloc::Assignment;

    fn dummy_asg(vgprs: usize, sgprs: usize) -> (Vec<VRegInfo>, Assignment) {
        let mut info = Vec::new();
        let mut phys = Vec::new();
        for i in 0..vgprs {
            info.push(VRegInfo { class: Class::V, size: 1 });
            phys.push(i as u8);
        }
        for i in 0..sgprs {
            info.push(VRegInfo { class: Class::S, size: 1 });
            phys.push(i as u8);
        }
        (info, Assignment { phys, vgprs: vgprs as u32, sgprs: sgprs as u32 })
    }

    #[test]
    fn fma_accum_compacts_to_one_dword_v_fmac_f32() {
        let (vregs, asg) = dummy_asg(4, 0);
        let mi = vec![MI::Valu {
            name: "V_FMA_F32",
            dst: O::R(2, 0),
            sdst: None,
            src: vec![O::R(0, 0), O::R(1, 0), O::R(2, 0)],
            neg: 0,
        }];
        let words = emit(&mi, &vregs, &asg).unwrap();
        assert_eq!(words.len(), 1, "expected 1-dword V_FMAC_F32 encoding, got {words:#x?}");
        // ENC_VOP2 bit 31 == 0, V_FMAC_F32 opcode 43 -> bits[30:25] == 43 (0x5600_0000).
        assert_eq!(words[0] >> 25, 43);
        assert_eq!((words[0] >> 17) & 0xff, 2);
        assert_eq!((words[0] >> 9) & 0xff, 1);
        assert_eq!(words[0] & 0x1ff, 256);
    }

    #[test]
    fn fma_const_addend_and_mul_compact_to_v_fmaak_and_v_fmamk() {
        let (vregs, asg) = dummy_asg(3, 0);
        let k_add = 0.0002f32.to_bits();
        let k_mul = 1.0001f32.to_bits();
        let words = emit(
            &[
                MI::Valu {
                    name: "V_FMA_F32",
                    dst: O::R(0, 0),
                    sdst: None,
                    src: vec![O::R(0, 0), O::R(1, 0), O::Imm(k_add)],
                    neg: 0,
                },
                MI::Valu {
                    name: "V_FMA_F32",
                    dst: O::R(2, 0),
                    sdst: None,
                    src: vec![O::R(0, 0), O::Imm(k_mul), O::R(1, 0)],
                    neg: 0,
                },
            ],
            &vregs,
            &asg,
        )
        .unwrap();
        assert_eq!(words.len(), 4, "expected two 2-dword VOP2_INST_LITERAL encodings, got {words:#x?}");
        let d0 = atrium_rdna4_isa::decode(&words[0..2]).unwrap();
        assert_eq!(d0.inst, "V_FMAAK_F32");
        assert!(d0.fields.contains(&("LITERAL", k_add as u64)));
        let d1 = atrium_rdna4_isa::decode(&words[2..4]).unwrap();
        assert_eq!(d1.inst, "V_FMAMK_F32");
        assert!(d1.fields.contains(&("LITERAL", k_mul as u64)));
    }

    #[test]
    fn export_wait_before_vgpr_overwrite_only() {
        let (vregs, asg) = dummy_asg(6, 0);
        // Overwriting v0 after exporting v[0..3] must insert `S_WAIT_EXPCNT 0`.
        // Overwriting unrelated v5 first must not insert a spurious wait.
        let words = emit(
            &[
                MI::Export { tgt: 12, src: [Some(O::R(0, 0)), Some(O::R(1, 0)), Some(O::R(2, 0)), Some(O::R(3, 0))], done: true, compr: false },
                MI::Valu { name: "V_MOV_B32", dst: O::R(5, 0), sdst: None, src: vec![O::R(4, 0)], neg: 0 },
                MI::Valu { name: "V_MOV_B32", dst: O::R(0, 0), sdst: None, src: vec![O::R(5, 0)], neg: 0 },
            ],
            &vregs,
            &asg,
        )
        .unwrap();
        let mut insts = Vec::new();
        let mut off = 0usize;
        while off < words.len() {
            let d = atrium_rdna4_isa::decode(&words[off..]).unwrap();
            insts.push(d.inst.to_string());
            off += d.words;
        }
        assert_eq!(insts, vec!["EXPORT", "V_MOV_B32", "S_WAIT_EXPCNT", "V_MOV_B32"]);
    }

    #[test]
    fn true16_f16_conversions_stay_in_vop3_for_full_vgpr_range() {
        let (vregs, asg) = dummy_asg(140, 0);
        let words = emit(
            &[
                MI::Valu {
                    name: "V_CVT_F32_F16",
                    dst: O::R(136, 0),
                    sdst: None,
                    src: vec![O::R(134, 0)],
                    neg: 0,
                },
                MI::Valu {
                    name: "V_CVT_F16_F32",
                    dst: O::R(135, 0),
                    sdst: None,
                    src: vec![O::R(136, 0)],
                    neg: 0,
                },
            ],
            &vregs,
            &asg,
        )
        .unwrap();
        assert_eq!(words.len(), 4, "expected two 2-dword ENC_VOP3 encodings, got {words:#x?}");
        let d0 = atrium_rdna4_isa::decode(&words[0..2]).unwrap();
        assert_eq!(d0.inst, "V_CVT_F32_F16");
        assert!(d0.fields.contains(&("OPSEL", 0)), "expected VOP3 OPSEL in {d0:?}");
        assert!(d0.fields.contains(&("SRC0", 256 + 134)), "expected SRC0=v134 in {d0:?}");
        let d1 = atrium_rdna4_isa::decode(&words[2..4]).unwrap();
        assert_eq!(d1.inst, "V_CVT_F16_F32");
        assert!(d1.fields.contains(&("OPSEL", 0)), "expected VOP3 OPSEL in {d1:?}");
        assert!(d1.fields.contains(&("VDST", 135)), "expected VDST=v135 in {d1:?}");
    }

    #[test]
    fn branch_out_of_range_returns_err_instead_of_panicking() {
        let (vregs, asg) = dummy_asg(2, 0);
        let mut mi = vec![MI::Branch { name: "S_BRANCH", target: 0 }];
        for _ in 0..33_000 {
            mi.push(MI::Valu {
                name: "V_MOV_B32",
                dst: O::R(0, 0),
                sdst: None,
                src: vec![O::R(1, 0)],
                neg: 0,
            });
        }
        mi.push(MI::Label(0));
        mi.push(MI::Endpgm);
        let err = emit(&mi, &vregs, &asg).unwrap_err();
        assert!(matches!(err, crate::Error::Unsupported(_)), "unexpected error: {err:?}");
    }
}
