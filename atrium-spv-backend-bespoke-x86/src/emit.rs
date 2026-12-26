//! Emission: allocated VCode → x86-64 machine code through iced-x86.
//!
//! Scratch registers, never allocated: xmm14 and xmm15, eax/rax and
//! r11d/r11. A spilled operand is either used directly as a memory operand
//! (where the instruction has an r/m form) or loaded into a scratch. A
//! spilled result is computed into a scratch and stored.
//!
//! Frame: callee-saved GPRs that the allocator used are pushed, then
//! `sub rsp` reserves the 16-byte spill slots, keeping rsp 16-aligned.

use std::collections::HashMap;

use iced_x86::code_asm::*;
use iced_x86::BlockEncoderOptions;

use crate::regalloc::{Allocation, Loc};
use crate::vcode::{
    gpr, Addr, AtomicOp, Base, CArg, Class, DivKind, FCond, GOp, GUnOp, ICond, Label, MInst, PReg, ShiftOp, VCode, VReg, XOp,
    XUnOp,
};
use crate::BackendError;

const XMM: [AsmRegisterXmm; 16] = [
    xmm0, xmm1, xmm2, xmm3, xmm4, xmm5, xmm6, xmm7, xmm8, xmm9, xmm10, xmm11, xmm12, xmm13, xmm14,
    xmm15,
];
const G64: [AsmRegister64; 16] =
    [rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8, r9, r10, r11, r12, r13, r14, r15];
const G32: [AsmRegister32; 16] = [
    eax, ecx, edx, ebx, esp, ebp, esi, edi, r8d, r9d, r10d, r11d, r12d, r13d, r14d, r15d,
];

const XS0: AsmRegisterXmm = xmm14;
const XS1: AsmRegisterXmm = xmm15;

/// Callee-saved GPRs (SysV), in push order.
const CALLEE_SAVED: [u8; 6] = [3, 5, 12, 13, 14, 15];

pub(crate) fn enc(e: IcedError) -> BackendError {
    BackendError::Internal(format!("iced-x86: {e}"))
}

#[derive(Clone, Copy)]
enum G {
    R(AsmRegister32),
    M(AsmMemoryOperand),
}

#[derive(Clone, Copy)]
enum X {
    R(AsmRegisterXmm),
    M(AsmMemoryOperand),
}

/// `$a.$m($d, rm)` for a G operand.
macro_rules! g2 {
    ($a:expr, $m:ident, $d:expr, $s:expr) => {
        match $s {
            G::R(r) => $a.$m($d, r),
            G::M(m) => $a.$m($d, m),
        }
        .map_err(enc)
    };
}

/// `$a.$m($d, $s1, rm)` for an X operand.
macro_rules! x3 {
    ($a:expr, $m:ident, $d:expr, $s1:expr, $s2:expr) => {
        match $s2 {
            X::R(r) => $a.$m($d, $s1, r),
            X::M(m) => $a.$m($d, $s1, m),
        }
        .map_err(enc)
    };
}

struct Emit<'a> {
    a: CodeAssembler,
    al: &'a Allocation,
    classes: &'a [Class],
    frame: i32,
    /// rsp offset of the LocalAlloc area.
    locals: i32,
    /// rsp offset of the helper-call area.
    helper: i32,
    saved: Vec<u8>,
    labels: HashMap<Label, CodeLabel>,
    /// Constant pool: 16-byte entries (the value in all four lanes, so
    /// packed ops can read them too), placed after the code.
    pool: Vec<(u32, CodeLabel)>,
    /// How many instructions had been emitted when the last label was
    /// bound (see [`Emit::bind`]).
    bound_at: Option<usize>,
}

/// Emit a function. Returns code and `(code offset, spirv offset)` marks.
/// The third value is the length of the instructions; the constant pool
/// follows them.
pub(crate) fn emit(vc: &VCode, alloc: &Allocation) -> Result<(Vec<u8>, Vec<(u32, u32)>, usize), BackendError> {
    let mut used = [false; 16];
    for loc in &alloc.locs {
        if let Loc::Reg(PReg::G(r)) = loc {
            used[*r as usize] = true;
        }
    }
    let saved: Vec<u8> = CALLEE_SAVED.iter().copied().filter(|&r| used[r as usize]).collect();
    // Frame, from rsp up: spill slots, LocalAlloc area, padding, saved
    // registers, return address. On entry rsp ≡ 8 (mod 16); keep it
    // 16-aligned after the frame.
    let locals = 16 * alloc.num_slots as i32;
    let local_bytes = vc.local_bytes.div_ceil(16) as i32 * 16;
    let helper = locals + local_bytes;
    let local_bytes = local_bytes + vc.helper_bytes.div_ceil(16) as i32 * 16;
    let has_calls = vc.insts.iter().any(|i| i.is_call());
    // A call needs rsp 16-aligned, so a function with calls always
    // aligns; a leaf with no frame skips it.
    let frame = if locals + local_bytes == 0 && !has_calls {
        0
    } else {
        let mut f = locals + local_bytes;
        if (8 + 8 * saved.len() as i32 + f) % 16 != 0 {
            f += 8;
        }
        f
    };
    let mut e = Emit {
        a: CodeAssembler::new(64).map_err(enc)?,
        al: alloc,
        classes: &vc.classes,
        frame,
        locals,
        helper,
        saved,
        labels: HashMap::new(),
        pool: Vec::new(),
        bound_at: None,
    };
    for i in 0..vc.num_labels {
        let l = e.a.create_label();
        e.labels.insert(Label(i), l);
    }

    let mut marks: Vec<(usize, u32)> = Vec::new();
    let insts = &vc.insts;
    let mut use_count = vec![0u32; vc.classes.len()];
    let mut tmp = Vec::new();
    for inst in insts {
        tmp.clear();
        inst.uses(&mut tmp);
        for v in &tmp {
            use_count[v.0 as usize] += 1;
        }
    }
    let mut fused: Vec<usize> = Vec::new();
    let mut skip_to = 0usize;
    for (i, inst) in insts.iter().enumerate() {
        if skip_to > i {
            continue;
        }
        if let MInst::Mark(s) = inst {
            marks.push((e.a.instructions().len(), *s));
            continue;
        }
        if fused.contains(&i) {
            continue;
        }
        // A compare whose only use is the branch or select right after it
        // sets the flags for that consumer directly (no setcc + test).
        if let Some(cc) = fused_cc(inst) {
            let mut j = i + 1;
            while matches!(insts.get(j), Some(MInst::Mark(_))) {
                j += 1;
            }
            let d = match inst {
                MInst::GCmp { d, .. } | MInst::GCmpI { d, .. } | MInst::FCmp { d, .. } => *d,
                _ => unreachable!(),
            };
            let consumer = match insts.get(j) {
                Some(MInst::Br { c, .. }) | Some(MInst::GSelect { c, .. }) if *c == d && use_count[d.0 as usize] == 1 => {
                    Some(&insts[j])
                }
                _ => None,
            };
            if let Some(cons) = consumer {
                e.cmp_flags(inst)?;
                // Marks between the two keep their place.
                for m in &insts[i + 1..j] {
                    if let MInst::Mark(s) = m {
                        marks.push((e.a.instructions().len(), *s));
                    }
                }
                e.fused(cc, cons, next_label(insts, j + 1))?;
                fused.push(j);
                skip_to = j + 1;
                continue;
            }
        }
        let next = next_label(insts, i + 1);
        e.inst(inst, next)?;
    }

    // A label bound after the last instruction has nothing to bind to (or
    // would bind to the pool's first entry): code that reaches it has run
    // off the function's end, so it traps there.
    if e.bound_at == Some(e.a.instructions().len()) {
        e.a.ud2().map_err(enc)?;
    }
    // The constant pool goes after the code. VEX memory operands don't
    // need alignment, so the entries aren't aligned.
    let code_insts = e.a.instructions().len();
    for (bits, mut l) in std::mem::take(&mut e.pool) {
        e.bind(&mut l)?;
        e.a.dd(&[bits; 4]).map_err(enc)?;
    }
    let result = e
        .a
        .assemble_options(0, BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS)
        .map_err(enc)?;
    let offsets = result.inner.new_instruction_offsets;
    let code = result.inner.code_buffer;
    let code_len = offsets.get(code_insts).map_or(code.len(), |&o| o as usize);
    let pcs = marks
        .into_iter()
        .map(|(idx, spirv)| (offsets.get(idx).copied().unwrap_or(code.len() as u32), spirv))
        .collect();
    Ok((code, pcs, code_len))
}

/// The label placed right after position `i`, if only markers come first.
/// A single x86 condition code.
#[derive(Clone, Copy)]
enum Cc {
    E,
    Ne,
    B,
    Be,
    A,
    Ae,
    L,
    Le,
    G,
    Ge,
}

impl Cc {
    fn inv(self) -> Cc {
        use Cc::*;
        match self {
            E => Ne,
            Ne => E,
            B => Ae,
            Ae => B,
            Be => A,
            A => Be,
            L => Ge,
            Ge => L,
            Le => G,
            G => Le,
        }
    }
}

/// The condition a compare's result equals after [`Emit::cmp_flags`], if
/// one x86 condition code expresses it (ordered == and unordered != need
/// the parity flag as well, so they don't fuse).
fn fused_cc(inst: &MInst) -> Option<Cc> {
    use FCond::*;
    Some(match inst {
        MInst::GCmp { cc, .. } | MInst::GCmpI { cc, .. } => match cc {
            ICond::Eq => Cc::E,
            ICond::Ne => Cc::Ne,
            ICond::Ult => Cc::B,
            ICond::Ule => Cc::Be,
            ICond::Ugt => Cc::A,
            ICond::Uge => Cc::Ae,
            ICond::Slt => Cc::L,
            ICond::Sle => Cc::Le,
            ICond::Sgt => Cc::G,
            ICond::Sge => Cc::Ge,
        },
        MInst::FCmp { cc, .. } => match cc {
            OrdEq | UnordNe => return None,
            OrdNe => Cc::Ne,
            OrdLt | OrdGt => Cc::A,
            OrdLe | OrdGe => Cc::Ae,
            UnordEq => Cc::E,
            UnordLt | UnordGt => Cc::B,
            UnordLe | UnordGe => Cc::Be,
        },
        _ => return None,
    })
}

fn next_label(insts: &[MInst], mut i: usize) -> Option<Label> {
    while i < insts.len() {
        match &insts[i] {
            MInst::Mark(_) => i += 1,
            MInst::Label(l) => return Some(*l),
            _ => return None,
        }
    }
    None
}

impl<'a> Emit<'a> {
    fn is_x_vreg(&self, v: VReg) -> bool {
        self.classes[v.0 as usize] == Class::X
    }

    fn loc(&self, v: VReg) -> Loc {
        self.al.locs[v.0 as usize]
    }

    fn slot_d(&self, s: u32) -> AsmMemoryOperand {
        dword_ptr(rsp + 16 * s as i32)
    }

    fn slot_x(&self, s: u32) -> AsmMemoryOperand {
        xmmword_ptr(rsp + 16 * s as i32)
    }

    fn label(&self, l: Label) -> CodeLabel {
        self.labels[&l]
    }

    // ── operand access ────────────────────────────────────────────────

    fn g(&self, v: VReg) -> Result<G, BackendError> {
        match self.loc(v) {
            Loc::Reg(PReg::G(r)) => Ok(G::R(G32[r as usize])),
            Loc::Slot(s) => Ok(G::M(self.slot_d(s))),
            Loc::Reg(PReg::X(x)) => Err(Self::unexpected_xmm("GPR vreg", v, x)),
        }
    }

    /// GPR operand in a register, loading a spilled one into `scratch`.
    fn g_reg(&mut self, v: VReg, scratch: AsmRegister32) -> Result<AsmRegister32, BackendError> {
        match self.g(v)? {
            G::R(r) => Ok(r),
            G::M(m) => {
                self.a.mov(scratch, m).map_err(enc)?;
                Ok(scratch)
            }
        }
    }

    /// Register a GPR result is computed into: its own, or eax if spilled.
    fn g_dst(&self, v: VReg) -> Result<AsmRegister32, BackendError> {
        match self.g(v)? {
            G::R(r) => Ok(r),
            G::M(_) => Ok(eax),
        }
    }

    fn g_fin(&mut self, v: VReg, r: AsmRegister32) -> Result<(), BackendError> {
        match self.g(v)? {
            G::R(d) if d == r => Ok(()),
            G::R(d) => self.a.mov(d, r).map_err(enc),
            G::M(m) => self.a.mov(m, r).map_err(enc),
        }
    }

    /// Address operand base register: a pointer vreg (loaded into r11 if
    /// spilled) or rsp for the locals area, plus the extra displacement.
    fn base(&mut self, b: Base) -> Result<(AsmRegister64, i32), BackendError> {
        match b {
            Base::V(v) => Ok((self.g64(v)?, 0)),
            Base::Locals => Ok((rsp, self.locals)),
            Base::Helper => Ok((rsp, self.helper)),
        }
    }

    fn unexpected_xmm(what: &str, v: VReg, r: u8) -> BackendError {
        BackendError::Internal(format!("{what} v{} allocated to XMM register xmm{r}", v.0))
    }

    /// Store a 64-bit result computed in `r` (r11 for spilled dests).
    fn p_fin(&mut self, v: VReg, r: AsmRegister64) -> Result<(), BackendError> {
        match self.loc(v) {
            Loc::Reg(PReg::G(d)) if G64[d as usize] == r => Ok(()),
            Loc::Reg(PReg::G(d)) => self.a.mov(G64[d as usize], r).map_err(enc),
            Loc::Slot(s) => self.a.mov(qword_ptr(rsp + 16 * s as i32), r).map_err(enc),
            Loc::Reg(PReg::X(x)) => Err(Self::unexpected_xmm("pointer dest", v, x)),
        }
    }

    fn p_dst(&self, v: VReg) -> AsmRegister64 {
        match self.loc(v) {
            Loc::Reg(PReg::G(d)) => G64[d as usize],
            _ => r11,
        }
    }

    /// A pointer vreg in a register (r11 if spilled).
    fn g64(&mut self, v: VReg) -> Result<AsmRegister64, BackendError> {
        match self.loc(v) {
            Loc::Reg(PReg::G(r)) => Ok(G64[r as usize]),
            Loc::Slot(s) => {
                self.a.mov(r11, qword_ptr(rsp + 16 * s as i32)).map_err(enc)?;
                Ok(r11)
            }
            Loc::Reg(PReg::X(x)) => Err(Self::unexpected_xmm("pointer operand", v, x)),
        }
    }

    fn mem(&mut self, addr: Addr) -> Result<AsmMemoryOperand, BackendError> {
        let (b, disp) = self.base(addr.base)?;
        Ok(dword_ptr(b + (disp + addr.off)))
    }

    fn x_preg(&self, v: VReg) -> Option<AsmRegisterXmm> {
        match self.loc(v) {
            Loc::Reg(PReg::X(r)) => Some(XMM[r as usize]),
            _ => None,
        }
    }

    /// XMM operand as r/m with a 32-bit memory size (scalar ops).
    fn x_ss(&self, v: VReg) -> X {
        match self.loc(v) {
            Loc::Reg(PReg::X(r)) => X::R(XMM[r as usize]),
            Loc::Slot(s) => X::M(self.slot_d(s)),
            Loc::Reg(PReg::G(_)) => unreachable!("XMM vreg in a GPR"),
        }
    }

    /// XMM operand as r/m with a 128-bit memory size (packed bit ops).
    fn x_ps(&self, v: VReg) -> X {
        match self.loc(v) {
            Loc::Reg(PReg::X(r)) => X::R(XMM[r as usize]),
            Loc::Slot(s) => X::M(self.slot_x(s)),
            Loc::Reg(PReg::G(_)) => unreachable!("XMM vreg in a GPR"),
        }
    }

    fn x_reg(&mut self, v: VReg, scratch: AsmRegisterXmm) -> Result<AsmRegisterXmm, BackendError> {
        match self.x_ss(v) {
            X::R(r) => Ok(r),
            X::M(m) => {
                self.a.vmovss(scratch, m).map_err(enc)?;
                Ok(scratch)
            }
        }
    }

    /// The pool entry holding `bits`, added on first use.
    fn pool_label(&mut self, bits: u32) -> CodeLabel {
        if let Some(&(_, l)) = self.pool.iter().find(|(b, _)| *b == bits) {
            return l;
        }
        let l = self.a.create_label();
        self.pool.push((bits, l));
        l
    }

    fn x_dst(&self, v: VReg) -> AsmRegisterXmm {
        self.x_preg(v).unwrap_or(XS1)
    }

    fn x_fin(&mut self, v: VReg, r: AsmRegisterXmm) -> Result<(), BackendError> {
        match self.x_ss(v) {
            X::R(d) if d == r => Ok(()),
            X::R(d) => self.a.vmovaps(d, r).map_err(enc),
            X::M(m) => self.a.vmovss(m, r).map_err(enc),
        }
    }

    /// Set flags for "is `c` non-zero".
    fn test_bool(&mut self, c: VReg) -> Result<(), BackendError> {
        match self.g(c)? {
            G::R(r) => self.a.test(r, r).map_err(enc),
            G::M(m) => self.a.cmp(m, 0).map_err(enc),
        }
    }

    /// Binds `l` to the next instruction emitted. Every label goes through
    /// here, never `set_label` directly. iced allows one label per
    /// instruction, so when the last label bound has had no instruction
    /// since (an empty block, or an op whose code ends at an internal label
    /// and emits nothing more), a NOP goes between the two.
    fn bind(&mut self, l: &mut CodeLabel) -> Result<(), BackendError> {
        if self.bound_at == Some(self.a.instructions().len()) {
            self.a.nop().map_err(enc)?;
        }
        self.a.set_label(l).map_err(enc)?;
        self.bound_at = Some(self.a.instructions().len());
        Ok(())
    }

    // ── instructions ──────────────────────────────────────────────────

    fn inst(&mut self, inst: &MInst, next: Option<Label>) -> Result<(), BackendError> {
        use MInst as M;
        match inst {
            M::Mark(_) => {}
            M::Label(l) => {
                let mut lab = self.label(*l);
                self.bind(&mut lab)?;
                self.labels.insert(*l, lab);
            }
            M::Entry { .. } => {
                for &r in &self.saved.clone() {
                    self.a.push(G64[r as usize]).map_err(enc)?;
                }
                if self.frame > 0 {
                    self.a.sub(rsp, self.frame).map_err(enc)?;
                }
            }
            M::StackArg { d, off, wide } => {
                let at = rsp + (self.frame + 8 * self.saved.len() as i32 + *off);
                if *wide {
                    let r = self.p_dst(*d);
                    self.a.mov(r, qword_ptr(at)).map_err(enc)?;
                    self.p_fin(*d, r)?;
                } else {
                    let r = self.g_dst(*d)?;
                    self.a.mov(r, dword_ptr(at)).map_err(enc)?;
                    self.g_fin(*d, r)?;
                }
            }
            M::PLoad { d, addr } => {
                let (b, disp) = self.base(addr.base)?;
                let r = self.p_dst(*d);
                self.a.mov(r, qword_ptr(b + (disp + addr.off))).map_err(enc)?;
                self.p_fin(*d, r)?;
            }
            M::PtrAdd { d, base, idx, stride } => self.ptr_add(*d, Some(*base), *idx, *stride)?,
            M::PScale { d, idx, stride } => self.ptr_add(*d, None, *idx, *stride)?,
            M::Guard { d, buf, size, sink, doff, off, bytes } => {
                self.guard(*d, *buf, *size, *sink, *doff, *off, *bytes)?
            }
            M::PMov { d, s } => match (self.loc(*d), self.loc(*s)) {
                (a, b) if a == b => {}
                (Loc::Reg(PReg::G(rd)), Loc::Reg(PReg::G(rs))) => {
                    self.a.mov(G64[rd as usize], G64[rs as usize]).map_err(enc)?
                }
                (_, _) => {
                    let r = self.g64(*s)?;
                    self.p_fin(*d, r)?;
                }
            },
            M::Call { table, off } => {
                let t = self.g64(*table)?;
                self.a.mov(rax, qword_ptr(t + *off)).map_err(enc)?;
                self.a.call(rax).map_err(enc)?;
            }
            M::CallHelper { table, fn_off, args, ret } => self.call_helper(*table, *fn_off, args, *ret)?,
            M::LoadNumWorkgroups { table, dst } => {
                let mut fallback = self.a.create_label();
                let mut done = self.a.create_label();
                let t = self.g64(*table)?;
                self.a.test(t, t).map_err(enc)?;
                self.a.je(fallback).map_err(enc)?;
                self.a
                    .mov(r11, qword_ptr(t + crate::vcode::SSBO_NUM_WORKGROUPS_OFFSET))
                    .map_err(enc)?;
                self.a.test(r11, r11).map_err(enc)?;
                self.a.je(fallback).map_err(enc)?;
                self.a.lea(rdi, qword_ptr(rsp + self.helper)).map_err(enc)?;
                self.a.call(r11).map_err(enc)?;
                for (lane, &d) in dst.iter().enumerate() {
                    self.a
                        .mov(eax, dword_ptr(rsp + (self.helper + 4 * lane as i32)))
                        .map_err(enc)?;
                    self.g_fin(d, eax)?;
                }
                self.a.jmp(done).map_err(enc)?;
                self.bind(&mut fallback)?;
                for &d in dst.iter() {
                    match self.loc(d) {
                        Loc::Reg(PReg::G(r)) => self.a.mov(G32[r as usize], 1).map_err(enc)?,
                        Loc::Slot(s) => self.a.mov(self.slot_d(s), 1).map_err(enc)?,
                        Loc::Reg(PReg::X(x)) => {
                            return Err(Self::unexpected_xmm("LoadNumWorkgroups dest", d, x));
                        }
                    }
                }
                self.bind(&mut done)?;
                self.a.nop().map_err(enc)?;
            }
            M::AtomicStore { addr, s } => {
                let m = self.mem(*addr)?;
                let g_src = self.g(*s)?;
                g2!(self.a, mov, eax, g_src)?;
                self.a.xchg(m, eax).map_err(enc)?;
            }
            M::AtomicRmw { op, d, addr, v } => self.atomic_rmw(*op, *d, *addr, *v)?,
            M::AtomicCas { d, addr, expected, desired } => {
                let m = self.mem(*addr)?;
                let ge = self.g(*expected)?;
                g2!(self.a, mov, eax, ge)?;
                match self.g(*desired)? {
                    G::R(r) => {
                        self.a.lock().cmpxchg(m, r).map_err(enc)?;
                    }
                    G::M(md) => {
                        let t = self.red_zone_temp(&[addr.base_reg(&self.al.locs)])?;
                        self.a.mov(G32[t as usize], md).map_err(enc)?;
                        self.a.lock().cmpxchg(m, G32[t as usize]).map_err(enc)?;
                        self.a.mov(G64[t as usize], qword_ptr(rsp - 8)).map_err(enc)?;
                    }
                }
                self.g_fin(*d, eax)?;
            }
            M::Ret => {
                if self.frame > 0 {
                    self.a.add(rsp, self.frame).map_err(enc)?;
                }
                for &r in self.saved.clone().iter().rev() {
                    self.a.pop(G64[r as usize]).map_err(enc)?;
                }
                self.a.ret().map_err(enc)?;
            }

            // ── XMM ───────────────────────────────────────────────────
            M::XConst { d, bits } => match self.x_preg(*d) {
                Some(x) if *bits == 0 => self.a.vxorps(x, x, x).map_err(enc)?,
                Some(x) => {
                    self.a.mov(eax, *bits as i32).map_err(enc)?;
                    self.a.vmovd(x, eax).map_err(enc)?;
                }
                None => {
                    let Loc::Slot(s) = self.loc(*d) else { unreachable!() };
                    self.a.mov(self.slot_d(s), *bits as i32).map_err(enc)?;
                }
            },
            M::XMov { d, s } => self.xmov(*d, *s)?,
            M::XBin { op: op @ (XOp::Min | XOp::Max), d, a, b } => self.min_max(matches!(op, XOp::Min), *d, *a, *b)?,
            M::XBin { op, d, a, b } => {
                let ra = self.x_reg(*a, XS0)?;
                let rd = self.x_dst(*d);
                let (bss, bps) = (self.x_ss(*b), self.x_ps(*b));
                let a = &mut self.a;
                match op {
                    XOp::Add => x3!(a, vaddss, rd, ra, bss)?,
                    XOp::Sub => x3!(a, vsubss, rd, ra, bss)?,
                    XOp::Mul => x3!(a, vmulss, rd, ra, bss)?,
                    XOp::Div => x3!(a, vdivss, rd, ra, bss)?,
                    XOp::Min => x3!(a, vminss, rd, ra, bss)?,
                    XOp::Max => x3!(a, vmaxss, rd, ra, bss)?,
                    XOp::And => x3!(a, vandps, rd, ra, bps)?,
                    XOp::Xor => x3!(a, vxorps, rd, ra, bps)?,
                }
                self.x_fin(*d, rd)?;
            }
            M::XBinC { op, d, a, bits } => {
                let ra = self.x_reg(*a, XS0)?;
                let rd = self.x_dst(*d);
                let l = self.pool_label(*bits);
                let (mss, mps) = (dword_ptr(l), xmmword_ptr(l));
                let a = &mut self.a;
                match op {
                    XOp::Add => a.vaddss(rd, ra, mss),
                    XOp::Sub => a.vsubss(rd, ra, mss),
                    XOp::Mul => a.vmulss(rd, ra, mss),
                    XOp::Div => a.vdivss(rd, ra, mss),
                    XOp::And => a.vandps(rd, ra, mps),
                    XOp::Xor => a.vxorps(rd, ra, mps),
                    XOp::Min | XOp::Max => unreachable!("min/max are never folded"),
                }
                .map_err(enc)?;
                self.x_fin(*d, rd)?;
            }
            M::XFma { d, a, b, c } => self.fma(*d, *a, *b, *c)?,
            M::VLoad { .. }
            | M::VStore { .. }
            | M::VBin { .. }
            | M::VFma { .. }
            | M::VBroadcast { .. }
            | M::VPack { .. }
            | M::VUn { .. }
            | M::VBinC { .. }
            | M::VDot { .. }
            | M::XExtract { .. } => self.packed(inst)?,
            M::XUn { op, d, a } => {
                let ra = self.x_reg(*a, XS0)?;
                let rd = self.x_dst(*d);
                match op {
                    XUnOp::Sqrt => self.a.vsqrtss(rd, ra, ra).map_err(enc)?,
                    XUnOp::Round(imm) => self.a.vroundss(rd, ra, ra, *imm as i32).map_err(enc)?,
                }
                self.x_fin(*d, rd)?;
            }
            M::XLoad { d, addr } => {
                let m = self.mem(*addr)?;
                match self.loc(*d) {
                    Loc::Reg(PReg::X(r)) => self.a.vmovss(XMM[r as usize], m).map_err(enc)?,
                    Loc::Slot(s) => {
                        self.a.mov(eax, m).map_err(enc)?;
                        self.a.mov(self.slot_d(s), eax).map_err(enc)?;
                    }
                    _ => unreachable!(),
                }
            }
            M::XStore { addr, s } => {
                let m = self.mem(*addr)?;
                match self.loc(*s) {
                    Loc::Reg(PReg::X(r)) => self.a.vmovss(m, XMM[r as usize]).map_err(enc)?,
                    Loc::Slot(k) => {
                        self.a.mov(eax, self.slot_d(k)).map_err(enc)?;
                        self.a.mov(m, eax).map_err(enc)?;
                    }
                    _ => unreachable!(),
                }
            }
            M::XSelect { d, c, t, f } => {
                // Mask from the bool: 0 → 0, 1 → all ones; vblendvps picks
                // t where the mask's sign bit is set.
                let gc = self.g(*c)?;
                g2!(self.a, mov, eax, gc)?;
                self.a.neg(eax).map_err(enc)?;
                self.a.vmovd(XS1, eax).map_err(enc)?;
                let rf = self.x_reg(*f, XS0)?;
                let rd = self.x_preg(*d).unwrap_or(XS0);
                match self.x_ps(*t) {
                    X::R(r) => self.a.vblendvps(rd, rf, r, XS1).map_err(enc)?,
                    X::M(m) => self.a.vblendvps(rd, rf, m, XS1).map_err(enc)?,
                }
                self.x_fin(*d, rd)?;
            }

            // ── GPR ───────────────────────────────────────────────────
            M::GConst { d, imm } => match self.g(*d)? {
                G::R(r) if *imm == 0 => self.a.xor(r, r).map_err(enc)?,
                G::R(r) => self.a.mov(r, *imm).map_err(enc)?,
                G::M(m) => self.a.mov(m, *imm).map_err(enc)?,
            },
            M::GMov { d, s } => match (self.g(*d)?, self.g(*s)?) {
                (G::R(rd), G::R(rs)) if rd == rs => {}
                (G::R(rd), src) => g2!(self.a, mov, rd, src)?,
                (G::M(md), G::R(rs)) => self.a.mov(md, rs).map_err(enc)?,
                (G::M(md), G::M(ms)) => {
                    if self.loc(*d) != self.loc(*s) {
                        self.a.mov(eax, ms).map_err(enc)?;
                        self.a.mov(md, eax).map_err(enc)?;
                    }
                }
            },
            M::GBin { op, d, a, b } => self.gbin(*op, *d, *a, *b)?,
            M::GShift { op, d, a, b } => self.shift(*op, *d, *a, *b)?,
            M::GUn { op, d, a } => {
                let rd = self.g_dst(*d)?;
                match op {
                    GUnOp::Lzcnt => {
                        let ga = self.g(*a)?;
                        g2!(self.a, lzcnt, rd, ga)?;
                    }
                    GUnOp::Rbit => {
                        let ga = self.g(*a)?;
                        g2!(self.a, mov, eax, ga)?;
                        self.a.bswap(eax).map_err(enc)?;
                        for (sh, mask) in [(4, 0x0f0f_0f0fu32), (2, 0x3333_3333), (1, 0x5555_5555)] {
                            // eax = ((eax >> sh) & m) | ((eax & m) << sh)
                            self.a.mov(r11d, eax).map_err(enc)?;
                            self.a.shr(eax, sh).map_err(enc)?;
                            self.a.and(eax, mask as i32).map_err(enc)?;
                            self.a.and(r11d, mask as i32).map_err(enc)?;
                            self.a.shl(r11d, sh).map_err(enc)?;
                            self.a.or(eax, r11d).map_err(enc)?;
                        }
                        self.a.mov(rd, eax).map_err(enc)?;
                    }
                    GUnOp::Neg | GUnOp::Not => {
                        let ga = self.g(*a)?;
                        if ga.reg() != Some(rd) {
                            g2!(self.a, mov, rd, ga)?;
                        }
                        if *op == GUnOp::Neg {
                            self.a.neg(rd).map_err(enc)?;
                        } else {
                            self.a.not(rd).map_err(enc)?;
                        }
                    }
                }
                self.g_fin(*d, rd)?;
            }
            M::GDiv { kind, d, a, b } => self.div(*kind, *d, *a, *b)?,
            M::GCmpI { d, .. } => {
                self.cmp_flags(inst)?;
                let cc = fused_cc(inst).expect("integer condition");
                self.setcc_al(cc)?;
                self.bool_from_al(*d)?;
            }
            M::GBinI { op, d, a, imm } => self.gbin_imm(*op, *d, *a, *imm)?,
            M::GShiftI { op, d, a, imm } => {
                let rd = self.g_dst(*d)?;
                let ga = self.g(*a)?;
                if ga.reg() != Some(rd) {
                    g2!(self.a, mov, rd, ga)?;
                }
                if *imm != 0 {
                    let i = *imm as u32;
                    match op {
                        ShiftOp::Shl => self.a.shl(rd, i),
                        ShiftOp::LShr => self.a.shr(rd, i),
                        ShiftOp::AShr => self.a.sar(rd, i),
                    }
                    .map_err(enc)?;
                }
                self.g_fin(*d, rd)?;
            }
            M::GCmp { cc, d, a, b } => {
                let ra = self.g_reg(*a, eax)?;
                let gb = self.g(*b)?;
                g2!(self.a, cmp, ra, gb)?;
                let a = &mut self.a;
                match cc {
                    ICond::Eq => a.sete(al),
                    ICond::Ne => a.setne(al),
                    ICond::Ult => a.setb(al),
                    ICond::Ule => a.setbe(al),
                    ICond::Ugt => a.seta(al),
                    ICond::Uge => a.setae(al),
                    ICond::Slt => a.setl(al),
                    ICond::Sle => a.setle(al),
                    ICond::Sgt => a.setg(al),
                    ICond::Sge => a.setge(al),
                }
                .map_err(enc)?;
                self.bool_from_al(*d)?;
            }
            M::FCmp { cc, d, a, b } => {
                use FCond::*;
                let (x, y) = match cc {
                    OrdLt | OrdLe | UnordGt | UnordGe => (*b, *a),
                    _ => (*a, *b),
                };
                let rx = self.x_reg(x, XS0)?;
                match self.x_ss(y) {
                    X::R(r) => self.a.vucomiss(rx, r).map_err(enc)?,
                    X::M(m) => self.a.vucomiss(rx, m).map_err(enc)?,
                }
                let a = &mut self.a;
                match cc {
                    OrdEq => {
                        a.sete(al).map_err(enc)?;
                        a.setnp(r11b).map_err(enc)?;
                        a.and(al, r11b).map_err(enc)?;
                    }
                    UnordNe => {
                        a.setne(al).map_err(enc)?;
                        a.setp(r11b).map_err(enc)?;
                        a.or(al, r11b).map_err(enc)?;
                    }
                    OrdNe => a.setne(al).map_err(enc)?,
                    OrdLt | OrdGt => a.seta(al).map_err(enc)?,
                    OrdLe | OrdGe => a.setae(al).map_err(enc)?,
                    UnordEq => a.sete(al).map_err(enc)?,
                    UnordLt | UnordGt => a.setb(al).map_err(enc)?,
                    UnordLe | UnordGe => a.setbe(al).map_err(enc)?,
                }
                self.bool_from_al(*d)?;
            }
            M::GSelect { d, c, t, f } => {
                self.test_bool(*c)?;
                let rd = self.g_dst(*d)?;
                let gt = self.g(*t)?;
                let gf = self.g(*f)?;
                if gt.reg() == Some(rd) {
                    g2!(self.a, cmove, rd, gf)?;
                } else {
                    if gf.reg() != Some(rd) {
                        g2!(self.a, mov, rd, gf)?; // mov keeps the flags
                    }
                    g2!(self.a, cmovne, rd, gt)?;
                }
                self.g_fin(*d, rd)?;
            }
            M::GLoad { d, addr } => {
                let m = self.mem(*addr)?;
                let rd = self.g_dst(*d)?;
                self.a.mov(rd, m).map_err(enc)?;
                self.g_fin(*d, rd)?;
            }
            M::GStore { addr, s } => {
                let rs = self.g_reg(*s, eax)?;
                let m = self.mem(*addr)?;
                self.a.mov(m, rs).map_err(enc)?;
            }

            // ── conversions ───────────────────────────────────────────
            M::CvtSToF { d, a } => {
                let rd = self.x_dst(*d);
                self.a.vxorps(rd, rd, rd).map_err(enc)?;
                match self.g(*a)? {
                    G::R(r) => self.a.vcvtsi2ss(rd, rd, r).map_err(enc)?,
                    G::M(m) => self.a.vcvtsi2ss(rd, rd, m).map_err(enc)?,
                }
                self.x_fin(*d, rd)?;
            }
            M::CvtUToF { d, a } => {
                // Zero-extend to 64 bits (a 32-bit mov does), convert as i64.
                let ga = self.g(*a)?;
                g2!(self.a, mov, eax, ga)?;
                let rd = self.x_dst(*d);
                self.a.vxorps(rd, rd, rd).map_err(enc)?;
                self.a.vcvtsi2ss(rd, rd, rax).map_err(enc)?;
                self.x_fin(*d, rd)?;
            }
            M::CvtFToS { d, a } => {
                let ra = self.x_reg(*a, XS0)?;
                let mut done = self.a.create_label();
                let mut nan = self.a.create_label();
                let a = &mut self.a;
                a.vcvttss2si(eax, ra).map_err(enc)?;
                a.cmp(eax, i32::MIN).map_err(enc)?;
                a.jne(done).map_err(enc)?;
                // Out of range or NaN: NaN → 0, positive → i32::MAX,
                // negative stays i32::MIN.
                a.vucomiss(ra, ra).map_err(enc)?;
                a.jp(nan).map_err(enc)?;
                a.vmovd(r11d, ra).map_err(enc)?;
                a.test(r11d, r11d).map_err(enc)?;
                a.js(done).map_err(enc)?;
                a.mov(eax, i32::MAX).map_err(enc)?;
                a.jmp(done).map_err(enc)?;
                self.bind(&mut nan)?;
                self.a.xor(eax, eax).map_err(enc)?;
                self.bind(&mut done)?;
                self.g_fin(*d, eax)?;
            }
            M::CvtFToU { d, a } => {
                let ra = self.x_reg(*a, XS0)?;
                let mut done = self.a.create_label();
                let mut special = self.a.create_label();
                let mut zero = self.a.create_label();
                let a = &mut self.a;
                a.vcvttss2si(rax, ra).map_err(enc)?;
                a.test(rax, rax).map_err(enc)?;
                a.js(special).map_err(enc)?;
                a.mov(r11d, -1).map_err(enc)?; // r11 = 0xffff_ffff
                a.cmp(rax, r11).map_err(enc)?;
                a.jbe(done).map_err(enc)?;
                a.mov(eax, -1).map_err(enc)?;
                a.jmp(done).map_err(enc)?;
                // rax < 0: x ≤ -1, NaN, or x ≥ 2^63.
                self.bind(&mut special)?;
                let a = &mut self.a;
                a.vucomiss(ra, ra).map_err(enc)?;
                a.jp(zero).map_err(enc)?;
                a.vmovd(r11d, ra).map_err(enc)?;
                a.test(r11d, r11d).map_err(enc)?;
                a.js(zero).map_err(enc)?;
                a.mov(eax, -1).map_err(enc)?;
                a.jmp(done).map_err(enc)?;
                self.bind(&mut zero)?;
                self.a.xor(eax, eax).map_err(enc)?;
                self.bind(&mut done)?;
                self.g_fin(*d, eax)?;
            }
            M::MovXToG { d, s } => match (self.g(*d)?, self.x_ss(*s)) {
                (G::R(rd), X::R(rs)) => self.a.vmovd(rd, rs).map_err(enc)?,
                (G::R(rd), X::M(ms)) => self.a.mov(rd, ms).map_err(enc)?,
                (G::M(md), X::R(rs)) => self.a.vmovd(md, rs).map_err(enc)?,
                (G::M(md), X::M(ms)) => {
                    self.a.mov(eax, ms).map_err(enc)?;
                    self.a.mov(md, eax).map_err(enc)?;
                }
            },
            M::MovGToX { d, s } => match (self.x_ss(*d), self.g(*s)?) {
                (X::R(rd), G::R(rs)) => self.a.vmovd(rd, rs).map_err(enc)?,
                (X::R(rd), G::M(ms)) => self.a.vmovd(rd, ms).map_err(enc)?,
                (X::M(md), G::R(rs)) => self.a.mov(md, rs).map_err(enc)?,
                (X::M(md), G::M(ms)) => {
                    self.a.mov(eax, ms).map_err(enc)?;
                    self.a.mov(md, eax).map_err(enc)?;
                }
            },

            // ── control ───────────────────────────────────────────────
            M::Jmp(l) => {
                if next != Some(*l) {
                    self.a.jmp(self.label(*l)).map_err(enc)?;
                }
            }
            M::Br { c, t, f } => {
                self.test_bool(*c)?;
                if t == f {
                    if next != Some(*t) {
                        self.a.jmp(self.label(*t)).map_err(enc)?;
                    }
                } else if next == Some(*f) {
                    self.a.jne(self.label(*t)).map_err(enc)?;
                } else if next == Some(*t) {
                    self.a.je(self.label(*f)).map_err(enc)?;
                } else {
                    self.a.jne(self.label(*t)).map_err(enc)?;
                    self.a.jmp(self.label(*f)).map_err(enc)?;
                }
            }
            M::CaseEq { s, imm, t } => {
                match self.g(*s)? {
                    G::R(r) => self.a.cmp(r, *imm).map_err(enc)?,
                    G::M(m) => self.a.cmp(m, *imm).map_err(enc)?,
                }
                self.a.je(self.label(*t)).map_err(enc)?;
            }
        }
        Ok(())
    }

    /// The flag-setting half of a GCmp/FCmp (see [`fused_cc`]).
    fn cmp_flags(&mut self, inst: &MInst) -> Result<(), BackendError> {
        use FCond::*;
        match inst {
            MInst::GCmp { a, b, .. } => {
                let ra = self.g_reg(*a, eax)?;
                let gb = self.g(*b)?;
                g2!(self.a, cmp, ra, gb)
            }
            MInst::GCmpI { a, imm, .. } => match self.g(*a)? {
                G::R(r) => self.a.cmp(r, *imm).map_err(enc),
                G::M(m) => self.a.cmp(m, *imm).map_err(enc),
            },
            MInst::FCmp { cc, a, b, .. } => {
                let (x, y) = match cc {
                    OrdLt | OrdLe | UnordGt | UnordGe => (*b, *a),
                    _ => (*a, *b),
                };
                let rx = self.x_reg(x, XS0)?;
                match self.x_ss(y) {
                    X::R(r) => self.a.vucomiss(rx, r).map_err(enc),
                    X::M(m) => self.a.vucomiss(rx, m).map_err(enc),
                }
            }
            _ => unreachable!(),
        }
    }

    fn jcc(&mut self, cc: Cc, l: Label) -> Result<(), BackendError> {
        let t = self.label(l);
        let a = &mut self.a;
        match cc {
            Cc::E => a.je(t),
            Cc::Ne => a.jne(t),
            Cc::B => a.jb(t),
            Cc::Be => a.jbe(t),
            Cc::A => a.ja(t),
            Cc::Ae => a.jae(t),
            Cc::L => a.jl(t),
            Cc::Le => a.jle(t),
            Cc::G => a.jg(t),
            Cc::Ge => a.jge(t),
        }
        .map_err(enc)
    }

    fn cmovcc(&mut self, cc: Cc, d: AsmRegister32, s: G) -> Result<(), BackendError> {
        macro_rules! go {
            ($m:ident) => {
                g2!(self.a, $m, d, s)
            };
        }
        match cc {
            Cc::E => go!(cmove),
            Cc::Ne => go!(cmovne),
            Cc::B => go!(cmovb),
            Cc::Be => go!(cmovbe),
            Cc::A => go!(cmova),
            Cc::Ae => go!(cmovae),
            Cc::L => go!(cmovl),
            Cc::Le => go!(cmovle),
            Cc::G => go!(cmovg),
            Cc::Ge => go!(cmovge),
        }
    }

    /// A Br or GSelect consuming flags that hold `cc`.
    fn fused(&mut self, cc: Cc, cons: &MInst, next: Option<Label>) -> Result<(), BackendError> {
        match cons {
            MInst::Br { t, f, .. } => {
                if t == f {
                    if next != Some(*t) {
                        self.a.jmp(self.label(*t)).map_err(enc)?;
                    }
                } else if next == Some(*f) {
                    self.jcc(cc, *t)?;
                } else if next == Some(*t) {
                    self.jcc(cc.inv(), *f)?;
                } else {
                    self.jcc(cc, *t)?;
                    self.a.jmp(self.label(*f)).map_err(enc)?;
                }
            }
            MInst::GSelect { d, t, f, .. } => {
                let rd = self.g_dst(*d)?;
                let gt = self.g(*t)?;
                let gf = self.g(*f)?;
                if gt.reg() == Some(rd) {
                    self.cmovcc(cc.inv(), rd, gf)?;
                } else {
                    if gf.reg() != Some(rd) {
                        g2!(self.a, mov, rd, gf)?; // mov keeps the flags
                    }
                    self.cmovcc(cc, rd, gt)?;
                }
                self.g_fin(*d, rd)?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    /// Borrow a GPR not in `avoid` as a temporary, saving it in the red
    /// zone (the 128 bytes below rsp that SysV leaves to leaf code; no
    /// call happens while it is borrowed). Restore with
    /// `mov r64, [rsp - 8]`.
    fn red_zone_temp(&mut self, avoid: &[Option<u8>]) -> Result<u8, BackendError> {
        let t = [1u8, 2, 6, 7, 8, 9, 10]
            .into_iter()
            .find(|r| !avoid.contains(&Some(*r)))
            .expect("a free temporary");
        self.a.mov(qword_ptr(rsp - 8), G64[t as usize]).map_err(enc)?;
        Ok(t)
    }

    /// d = old *addr; *addr = op(old, v). Add and exchange have single
    /// instructions; the rest are a `lock cmpxchg` loop.
    /// A helper call. The table pointer goes to rax and the function
    /// pointer to r11 first (neither is an argument register); then the
    /// register-held arguments move into their ABI registers as one
    /// parallel move (cycles broken with xchg, or xmm14 for XMM); then the
    /// rest load from memory or immediates, which read no argument
    /// register; then `call r11`.
    fn call_helper(&mut self, table: VReg, fn_off: i32, args: &[CArg], ret: Option<VReg>) -> Result<(), BackendError> {
        const INT_ARGS: [u8; 6] = [gpr::RDI, gpr::RSI, gpr::RDX, gpr::RCX, gpr::R8, gpr::R9];
        // Destination of each argument: (is_xmm, register number).
        let (mut ni, mut nx) = (0usize, 0usize);
        let mut dst = Vec::with_capacity(args.len());
        for a in args {
            if matches!(*a, CArg::V(v) if self.is_x_vreg(v)) {
                if nx == 8 {
                    return Err(BackendError::Unsupported("helper call with more than 8 float arguments".into()));
                }
                dst.push((true, nx as u8));
                nx += 1;
            } else {
                let Some(&n) = INT_ARGS.get(ni) else {
                    return Err(BackendError::Unsupported("helper call with more than 6 integer arguments".into()));
                };
                dst.push((false, n));
                ni += 1;
            }
        }
        match self.loc(table) {
            Loc::Reg(PReg::G(r)) => self.a.mov(rax, G64[r as usize]).map_err(enc)?,
            Loc::Slot(k) => self.a.mov(rax, qword_ptr(rsp + 16 * k as i32)).map_err(enc)?,
            Loc::Reg(PReg::X(x)) => return Err(Self::unexpected_xmm("helper table", table, x)),
        }
        self.a.mov(r11, qword_ptr(rax + fn_off)).map_err(enc)?;

        // Register-to-register moves, per file.
        let mut gmoves: Vec<(u8, u8)> = Vec::new();
        let mut xmoves: Vec<(u8, u8)> = Vec::new();
        for (a, &(is_x, d)) in args.iter().zip(&dst) {
            if let CArg::V(v) = *a {
                match self.loc(v) {
                    Loc::Reg(PReg::G(r)) if r != d => gmoves.push((d, r)),
                    Loc::Reg(PReg::X(r)) if r != d && is_x => xmoves.push((d, r)),
                    _ => {}
                }
            }
        }
        while !gmoves.is_empty() {
            match gmoves.iter().position(|&(d, _)| !gmoves.iter().any(|&(_, s)| s == d)) {
                Some(k) => {
                    let (d, s) = gmoves.remove(k);
                    self.a.mov(G64[d as usize], G64[s as usize]).map_err(enc)?;
                }
                None => {
                    // A cycle: swap, then d is done and d's old value
                    // now lives in s.
                    let (d, s) = gmoves.remove(0);
                    self.a.xchg(G64[d as usize], G64[s as usize]).map_err(enc)?;
                    for m in gmoves.iter_mut() {
                        if m.1 == d {
                            m.1 = s;
                        }
                    }
                }
            }
        }
        while !xmoves.is_empty() {
            match xmoves.iter().position(|&(d, _)| !xmoves.iter().any(|&(_, s)| s == d)) {
                Some(k) => {
                    let (d, s) = xmoves.remove(k);
                    self.a.vmovaps(XMM[d as usize], XMM[s as usize]).map_err(enc)?;
                }
                None => {
                    // Break the cycle through xmm14: save d's old value.
                    let d = xmoves[0].0;
                    self.a.vmovaps(XS0, XMM[d as usize]).map_err(enc)?;
                    for m in xmoves.iter_mut() {
                        if m.1 == d {
                            m.1 = 14;
                        }
                    }
                }
            }
        }

        // Everything else reads memory, immediates or rax only.
        for (a, &(is_x, d)) in args.iter().zip(&dst) {
            match *a {
                CArg::V(v) => match self.loc(v) {
                    Loc::Slot(k) if is_x => self.a.vmovss(XMM[d as usize], self.slot_d(k)).map_err(enc)?,
                    // G slots may hold stale upper bytes; int arguments
                    // only define their low 32 bits anyway.
                    Loc::Slot(k) => self.a.mov(G64[d as usize], qword_ptr(rsp + 16 * k as i32)).map_err(enc)?,
                    _ => {}
                },
                CArg::TableLoad(off) => self.a.mov(G64[d as usize], qword_ptr(rax + off)).map_err(enc)?,
                CArg::Imm(imm) => self.a.mov(G32[d as usize], imm).map_err(enc)?,
                CArg::OutBuf => self.a.lea(G64[d as usize], qword_ptr(rsp + self.helper)).map_err(enc)?,
            }
        }
        self.a.call(r11).map_err(enc)?;
        if let Some(d) = ret {
            if self.is_x_vreg(d) {
                self.x_fin(d, xmm0)?;
            } else {
                self.g_fin(d, eax)?;
            }
        }
        Ok(())
    }

    fn atomic_rmw(&mut self, op: AtomicOp, d: VReg, addr: Addr, v: VReg) -> Result<(), BackendError> {
        let m = self.mem(addr)?;
        let gv = self.g(v)?;
        match op {
            AtomicOp::Add => {
                g2!(self.a, mov, eax, gv)?;
                self.a.lock().xadd(m, eax).map_err(enc)?;
            }
            AtomicOp::Xchg => {
                g2!(self.a, mov, eax, gv)?;
                self.a.xchg(m, eax).map_err(enc)?;
            }
            _ => {
                let vreg_idx = match self.loc(v) {
                    Loc::Reg(PReg::G(r)) => Some(r),
                    _ => None,
                };
                let t = self.red_zone_temp(&[addr.base_reg(&self.al.locs), vreg_idx])?;
                let t32 = G32[t as usize];
                let mut retry = self.a.create_label();
                self.a.mov(eax, m).map_err(enc)?;
                self.bind(&mut retry)?;
                match op {
                    AtomicOp::And | AtomicOp::Or | AtomicOp::Xor => {
                        self.a.mov(t32, eax).map_err(enc)?;
                        match op {
                            AtomicOp::And => g2!(self.a, and, t32, gv)?,
                            AtomicOp::Or => g2!(self.a, or, t32, gv)?,
                            _ => g2!(self.a, xor, t32, gv)?,
                        }
                    }
                    _ => {
                        // t = v; if old is the min/max already, t = old.
                        g2!(self.a, mov, t32, gv)?;
                        g2!(self.a, cmp, eax, gv)?;
                        match op {
                            AtomicOp::SMin => self.a.cmovl(t32, eax),
                            AtomicOp::SMax => self.a.cmovg(t32, eax),
                            AtomicOp::UMin => self.a.cmovb(t32, eax),
                            _ => self.a.cmova(t32, eax),
                        }
                        .map_err(enc)?;
                    }
                }
                self.a.lock().cmpxchg(m, t32).map_err(enc)?;
                self.a.jne(retry).map_err(enc)?;
                self.a.mov(G64[t as usize], qword_ptr(rsp - 8)).map_err(enc)?;
            }
        }
        self.g_fin(d, eax)
    }

    /// d = base + zext(idx) * stride. A 32-bit GPR value is already
    /// zero-extended in its 64-bit register.
    /// d = base + zext(idx) * stride, or just zext(idx) * stride.
    fn ptr_add(&mut self, d: VReg, base: Option<Base>, idx: VReg, stride: u32) -> Result<(), BackendError> {
        let bd = match base {
            Some(b) => Some(self.base(b)?),
            None => None,
        };
        let i32r = self.g_reg(idx, eax)?;
        // A 32-bit register is zero-extended only by a 32-bit write; the
        // index's register may hold garbage above bit 31, so copy it.
        self.a.mov(eax, i32r).map_err(enc)?;
        let rd = self.p_dst(d);
        let scaled = match stride {
            1 | 2 | 4 | 8 => None,
            s if s.is_power_of_two() => {
                self.a.shl(rax, s.trailing_zeros() as i32).map_err(enc)?;
                Some(())
            }
            _ => {
                let s = i32::try_from(stride)
                    .map_err(|_| BackendError::Unsupported("PtrOffsetDynamic stride".into()))?;
                self.a.imul_3(rax, rax, s).map_err(enc)?;
                Some(())
            }
        };
        let k = if scaled.is_some() { 1 } else { stride };
        let m = match (bd, k) {
            (Some((b, disp)), 1) => ptr(b + rax + disp),
            (Some((b, disp)), 2) => ptr(b + rax * 2 + disp),
            (Some((b, disp)), 4) => ptr(b + rax * 4 + disp),
            (Some((b, disp)), _) => ptr(b + rax * 8 + disp),
            (None, 1) => ptr(rax + 0),
            (None, 2) => ptr(rax * 2),
            (None, 4) => ptr(rax * 4),
            (None, _) => ptr(rax * 8),
        };
        self.a.lea(rd, m).map_err(enc)?;
        self.p_fin(d, rd)
    }

    /// Bounds-checked SSBO address (docs/spec/tier2-robust-access.md):
    ///   rax = doff + off + bytes; cmp rax, size
    ///   d = buf + rax - bytes (lea, flags kept); cmova d, sink
    #[allow(clippy::too_many_arguments)]
    fn guard(
        &mut self,
        d: VReg,
        buf: VReg,
        size: VReg,
        sink: VReg,
        doff: Option<VReg>,
        off: i32,
        bytes: u32,
    ) -> Result<(), BackendError> {
        let n = bytes as i32;
        match doff {
            Some(o) => {
                let r = self.g64(o)?;
                self.a.lea(rax, ptr(r + (off + n))).map_err(enc)?;
            }
            None => self.a.mov(rax, (off as i64) + n as i64).map_err(enc)?,
        }
        let rs = self.g64(size)?;
        self.a.cmp(rax, rs).map_err(enc)?;
        // From here on only lea, mov and cmov: the flags must survive.
        let rb = self.g64(buf)?;
        let rd = self.p_dst(d);
        self.a.lea(rd, ptr(rb + rax - n)).map_err(enc)?;
        match self.loc(sink) {
            Loc::Reg(PReg::G(r)) => self.a.cmova(rd, G64[r as usize]).map_err(enc)?,
            Loc::Slot(k) => self.a.cmova(rd, qword_ptr(rsp + 16 * k as i32)).map_err(enc)?,
            Loc::Reg(PReg::X(x)) => return Err(Self::unexpected_xmm("guard sink", sink, x)),
        }
        self.p_fin(d, rd)
    }

    fn bool_from_al(&mut self, d: VReg) -> Result<(), BackendError> {
        let rd = self.g_dst(d)?;
        self.a.movzx(rd, al).map_err(enc)?;
        self.g_fin(d, rd)
    }

    fn xmov(&mut self, d: VReg, s: VReg) -> Result<(), BackendError> {
        match (self.loc(d), self.loc(s)) {
            (a, b) if a == b => Ok(()),
            (Loc::Reg(PReg::X(rd)), Loc::Reg(PReg::X(rs))) => {
                self.a.vmovaps(XMM[rd as usize], XMM[rs as usize]).map_err(enc)
            }
            (Loc::Reg(PReg::X(rd)), Loc::Slot(k)) => {
                self.a.vmovss(XMM[rd as usize], self.slot_d(k)).map_err(enc)
            }
            (Loc::Slot(k), Loc::Reg(PReg::X(rs))) => {
                self.a.vmovss(self.slot_d(k), XMM[rs as usize]).map_err(enc)
            }
            (Loc::Slot(kd), Loc::Slot(ks)) => {
                self.a.mov(eax, self.slot_d(ks)).map_err(enc)?;
                self.a.mov(self.slot_d(kd), eax).map_err(enc)
            }
            _ => unreachable!("XMov across classes"),
        }
    }

    /// d = a * b + c, picking the FMA form that needs no copy when d
    /// shares a register with an operand.
    // ── packed f32 (class V) ──────────────────────────────────────────

    fn v_reg(&mut self, v: VReg, scratch: AsmRegisterXmm) -> Result<AsmRegisterXmm, BackendError> {
        match self.loc(v) {
            Loc::Reg(PReg::X(r)) => Ok(XMM[r as usize]),
            Loc::Slot(k) => {
                self.a.vmovups(scratch, self.slot_x(k)).map_err(enc)?;
                Ok(scratch)
            }
            Loc::Reg(PReg::G(_)) => unreachable!(),
        }
    }

    fn v_fin(&mut self, v: VReg, r: AsmRegisterXmm) -> Result<(), BackendError> {
        match self.loc(v) {
            Loc::Reg(PReg::X(d)) if XMM[d as usize] == r => Ok(()),
            Loc::Reg(PReg::X(d)) => self.a.vmovaps(XMM[d as usize], r).map_err(enc),
            Loc::Slot(k) => self.a.vmovups(self.slot_x(k), r).map_err(enc),
            Loc::Reg(PReg::G(_)) => unreachable!(),
        }
    }

    fn packed(&mut self, inst: &MInst) -> Result<(), BackendError> {
        match inst {
            MInst::VLoad { d, addr, n } => {
                let (b, disp) = self.base(addr.base)?;
                let at = b + (disp + addr.off);
                let rd = self.x_dst(*d);
                match n {
                    4 => self.a.vmovups(rd, xmmword_ptr(at)).map_err(enc)?,
                    _ => {
                        self.a.vmovsd(rd, qword_ptr(at)).map_err(enc)?;
                        if *n == 3 {
                            self.a.vinsertps(rd, rd, dword_ptr(b + (disp + addr.off + 8)), 0x20).map_err(enc)?;
                        }
                    }
                }
                self.v_fin(*d, rd)
            }
            MInst::VStore { addr, s, n } => {
                let rs = self.v_reg(*s, XS0)?;
                let (b, disp) = self.base(addr.base)?;
                let at = b + (disp + addr.off);
                match n {
                    4 => self.a.vmovups(xmmword_ptr(at), rs).map_err(enc),
                    _ => {
                        self.a.vmovsd(qword_ptr(at), rs).map_err(enc)?;
                        if *n == 3 {
                            self.a.vextractps(dword_ptr(b + (disp + addr.off + 8)), rs, 2).map_err(enc)?;
                        }
                        Ok(())
                    }
                }
            }
            MInst::VBin { op, d, a, b } => {
                let ra = self.v_reg(*a, XS0)?;
                let rd = self.x_dst(*d);
                let rb = self.x_ps(*b);
                let a = &mut self.a;
                match op {
                    XOp::Add => x3!(a, vaddps, rd, ra, rb)?,
                    XOp::Sub => x3!(a, vsubps, rd, ra, rb)?,
                    XOp::Mul => x3!(a, vmulps, rd, ra, rb)?,
                    XOp::Div => x3!(a, vdivps, rd, ra, rb)?,
                    XOp::Min => x3!(a, vminps, rd, ra, rb)?,
                    XOp::Max => x3!(a, vmaxps, rd, ra, rb)?,
                    XOp::And => x3!(a, vandps, rd, ra, rb)?,
                    XOp::Xor => x3!(a, vxorps, rd, ra, rb)?,
                }
                self.v_fin(*d, rd)
            }
            MInst::VUn { op, d, a } => {
                let ra = self.v_reg(*a, XS0)?;
                let rd = self.x_dst(*d);
                match op {
                    XUnOp::Sqrt => self.a.vsqrtps(rd, ra).map_err(enc)?,
                    XUnOp::Round(imm) => self.a.vroundps(rd, ra, *imm as i32).map_err(enc)?,
                }
                self.v_fin(*d, rd)
            }
            MInst::VBinC { op, d, a, bits } => {
                let ra = self.v_reg(*a, XS0)?;
                let rd = self.x_dst(*d);
                let m = xmmword_ptr(self.pool_label(*bits));
                let a = &mut self.a;
                match op {
                    XOp::Add => a.vaddps(rd, ra, m),
                    XOp::Sub => a.vsubps(rd, ra, m),
                    XOp::Mul => a.vmulps(rd, ra, m),
                    XOp::Div => a.vdivps(rd, ra, m),
                    XOp::And => a.vandps(rd, ra, m),
                    XOp::Xor => a.vxorps(rd, ra, m),
                    XOp::Min | XOp::Max => unreachable!("min/max are never folded"),
                }
                .map_err(enc)?;
                self.v_fin(*d, rd)
            }
            MInst::VDot { d, a, b, n } => {
                // XS0 = a * b; then lane 0 + lane 1 (+ lane 2) (+ lane 3),
                // in that order.
                let ra = self.v_reg(*a, XS0)?;
                x3!(self.a, vmulps, XS0, ra, self.x_ps(*b))?;
                match self.x_preg(*d) {
                    Some(rd) => {
                        self.a.vmovshdup(XS1, XS0).map_err(enc)?;
                        self.a.vaddss(rd, XS0, XS1).map_err(enc)?;
                        for lane in 2..*n as i32 {
                            self.a.vpermilps(XS1, XS0, lane).map_err(enc)?;
                            self.a.vaddss(rd, rd, XS1).map_err(enc)?;
                        }
                    }
                    None => {
                        // d's 16-byte slot holds the products meanwhile.
                        let Loc::Slot(k) = self.loc(*d) else { unreachable!() };
                        let at = 16 * k as i32;
                        self.a.vmovups(xmmword_ptr(rsp + at), XS0).map_err(enc)?;
                        self.a.vmovss(XS1, dword_ptr(rsp + at)).map_err(enc)?;
                        for lane in 1..*n as i32 {
                            self.a.vaddss(XS1, XS1, dword_ptr(rsp + (at + 4 * lane))).map_err(enc)?;
                        }
                        self.a.vmovss(dword_ptr(rsp + at), XS1).map_err(enc)?;
                    }
                }
                Ok(())
            }
            MInst::VFma { d, a, b, c } => {
                // XS1 = c; XS1 += a * b.
                match self.loc(*c) {
                    Loc::Reg(PReg::X(r)) => self.a.vmovaps(XS1, XMM[r as usize]).map_err(enc)?,
                    Loc::Slot(k) => self.a.vmovups(XS1, self.slot_x(k)).map_err(enc)?,
                    Loc::Reg(PReg::G(_)) => unreachable!(),
                }
                let ra = self.v_reg(*a, XS0)?;
                x3!(self.a, vfmadd231ps, XS1, ra, self.x_ps(*b))?;
                self.v_fin(*d, XS1)
            }
            MInst::VBroadcast { d, s } => {
                let rd = self.x_dst(*d);
                match self.x_ss(*s) {
                    X::R(r) => self.a.vbroadcastss(rd, r).map_err(enc)?,
                    X::M(m) => self.a.vbroadcastss(rd, m).map_err(enc)?,
                }
                self.v_fin(*d, rd)
            }
            MInst::VPack { d, lanes } => {
                match self.x_ss(lanes[0]) {
                    X::R(r) => self.a.vmovaps(XS0, r).map_err(enc)?,
                    X::M(m) => self.a.vmovss(XS0, m).map_err(enc)?,
                }
                for (k, &l) in lanes.iter().enumerate().skip(1) {
                    let imm = (k as i32) << 4;
                    match self.x_ss(l) {
                        X::R(r) => self.a.vinsertps(XS0, XS0, r, imm).map_err(enc)?,
                        X::M(m) => self.a.vinsertps(XS0, XS0, m, imm).map_err(enc)?,
                    }
                }
                self.v_fin(*d, XS0)
            }
            MInst::XExtract { d, s, lane } => {
                let rd = self.x_dst(*d);
                match self.loc(*s) {
                    Loc::Slot(k) => {
                        self.a.vmovss(rd, dword_ptr(rsp + (16 * k as i32 + 4 * *lane as i32))).map_err(enc)?
                    }
                    Loc::Reg(PReg::X(r)) => {
                        let rs = XMM[r as usize];
                        if *lane != 0 {
                            self.a.vpermilps(rd, rs, 0x55 * *lane as i32).map_err(enc)?;
                        } else if rs != rd {
                            self.a.vmovaps(rd, rs).map_err(enc)?;
                        }
                    }
                    Loc::Reg(PReg::G(_)) => unreachable!(),
                }
                self.x_fin(*d, rd)
            }
            _ => unreachable!(),
        }
    }

    /// Cranelift's scalar fmin/fmax (`XmmMinMaxSeq`), so NaN and ±0
    /// results agree bit for bit: with t = b,
    ///   ucomiss t, a; jne mm; jp nan; {or,and}ps t, a; jmp done
    ///   nan: addss t, a; jmp done      (a NaN operand, quieted, b first)
    ///   mm:  {min,max}ss t, a          (ordered and different)
    fn min_max(&mut self, is_min: bool, d: VReg, a: VReg, b: VReg) -> Result<(), BackendError> {
        // Work in d's register unless a lives there.
        let t = match self.x_preg(d) {
            Some(r) if self.x_preg(a) != Some(r) => r,
            _ => XS1,
        };
        match self.x_ss(b) {
            X::R(r) if r == t => {}
            X::R(r) => self.a.vmovaps(t, r).map_err(enc)?,
            X::M(m) => self.a.vmovss(t, m).map_err(enc)?,
        }
        let ra = self.x_reg(a, XS0)?;
        let mut mm = self.a.create_label();
        let mut nan = self.a.create_label();
        let mut done = self.a.create_label();
        self.a.vucomiss(t, ra).map_err(enc)?;
        self.a.jne(mm).map_err(enc)?;
        self.a.jp(nan).map_err(enc)?;
        if is_min {
            self.a.vorps(t, t, ra).map_err(enc)?;
        } else {
            self.a.vandps(t, t, ra).map_err(enc)?;
        }
        self.a.jmp(done).map_err(enc)?;
        self.bind(&mut nan)?;
        self.a.vaddss(t, t, ra).map_err(enc)?;
        self.a.jmp(done).map_err(enc)?;
        self.bind(&mut mm)?;
        if is_min {
            self.a.vminss(t, t, ra).map_err(enc)?;
        } else {
            self.a.vmaxss(t, t, ra).map_err(enc)?;
        }
        self.bind(&mut done)?;
        self.x_fin(d, t)
    }

    fn fma(&mut self, d: VReg, a: VReg, b: VReg, c: VReg) -> Result<(), BackendError> {
        let rd = self.x_dst(d);
        let reg_is = |e: &Self, v: VReg| e.x_preg(v) == Some(rd) && e.x_preg(d).is_some();
        if reg_is(self, a) {
            let rb = self.x_reg(b, XS0)?;
            x3!(self.a, vfmadd213ss, rd, rb, self.x_ss(c))?;
        } else if reg_is(self, b) {
            let ra = self.x_reg(a, XS0)?;
            x3!(self.a, vfmadd213ss, rd, ra, self.x_ss(c))?;
        } else if reg_is(self, c) {
            let ra = self.x_reg(a, XS0)?;
            x3!(self.a, vfmadd231ss, rd, ra, self.x_ss(b))?;
        } else {
            match self.x_ss(a) {
                X::R(r) => self.a.vmovaps(rd, r).map_err(enc)?,
                X::M(m) => self.a.vmovss(rd, m).map_err(enc)?,
            }
            let rb = self.x_reg(b, XS0)?;
            x3!(self.a, vfmadd213ss, rd, rb, self.x_ss(c))?;
        }
        self.x_fin(d, rd)
    }

    fn gbin(&mut self, op: GOp, d: VReg, a: VReg, b: VReg) -> Result<(), BackendError> {
        fn apply(asm: &mut CodeAssembler, op: GOp, d: AsmRegister32, s: G) -> Result<(), BackendError> {
            match op {
                GOp::Add => g2!(asm, add, d, s),
                GOp::Sub => g2!(asm, sub, d, s),
                GOp::Mul => g2!(asm, imul_2, d, s),
                GOp::And => g2!(asm, and, d, s),
                GOp::Or => g2!(asm, or, d, s),
                GOp::Xor => g2!(asm, xor, d, s),
            }
        }
        let (ga, gb) = (self.g(a)?, self.g(b)?);
        let G::R(rd) = self.g(d)? else {
            g2!(self.a, mov, eax, ga)?;
            apply(&mut self.a, op, eax, gb)?;
            return self.g_fin(d, eax);
        };
        if ga.reg() == Some(rd) {
            apply(&mut self.a, op, rd, gb)
        } else if gb.reg() == Some(rd) {
            if op.commutative() {
                apply(&mut self.a, op, rd, ga)
            } else {
                g2!(self.a, mov, eax, ga)?;
                apply(&mut self.a, op, eax, gb)?;
                self.a.mov(rd, eax).map_err(enc)
            }
        } else if let (GOp::Add, G::R(x), G::R(y)) = (op, ga, gb) {
            let (x, y) = (to64(x), to64(y));
            self.a.lea(rd, ptr(x + y)).map_err(enc)
        } else {
            g2!(self.a, mov, rd, ga)?;
            apply(&mut self.a, op, rd, gb)
        }
    }

    fn setcc_al(&mut self, cc: Cc) -> Result<(), BackendError> {
        let a = &mut self.a;
        match cc {
            Cc::E => a.sete(al),
            Cc::Ne => a.setne(al),
            Cc::B => a.setb(al),
            Cc::Be => a.setbe(al),
            Cc::A => a.seta(al),
            Cc::Ae => a.setae(al),
            Cc::L => a.setl(al),
            Cc::Le => a.setle(al),
            Cc::G => a.setg(al),
            Cc::Ge => a.setge(al),
        }
        .map_err(enc)
    }

    fn gbin_imm(&mut self, op: GOp, d: VReg, a: VReg, imm: i32) -> Result<(), BackendError> {
        let ga = self.g(a)?;
        let rd = self.g_dst(d)?;
        match (op, ga) {
            (GOp::Mul, G::R(x)) => self.a.imul_3(rd, x, imm).map_err(enc)?,
            (GOp::Mul, G::M(m)) => self.a.imul_3(rd, m, imm).map_err(enc)?,
            (GOp::Add, G::R(x)) if x != rd => self.a.lea(rd, ptr(to64(x) + imm)).map_err(enc)?,
            _ => {
                if ga.reg() != Some(rd) {
                    g2!(self.a, mov, rd, ga)?;
                }
                let a = &mut self.a;
                match op {
                    GOp::Add => a.add(rd, imm),
                    GOp::Sub => a.sub(rd, imm),
                    GOp::And => a.and(rd, imm),
                    GOp::Or => a.or(rd, imm),
                    GOp::Xor => a.xor(rd, imm),
                    GOp::Mul => unreachable!(),
                }
                .map_err(enc)?;
            }
        }
        self.g_fin(d, rd)
    }

    fn shift(&mut self, op: ShiftOp, d: VReg, a: VReg, b: VReg) -> Result<(), BackendError> {
        let rb = self.g_reg(b, r11d)?;
        let rd = self.g_dst(d)?;
        let ga = self.g(a)?;
        macro_rules! sh {
            ($m:ident) => {
                match ga {
                    G::R(r) => self.a.$m(rd, r, rb),
                    G::M(m) => self.a.$m(rd, m, rb),
                }
                .map_err(enc)
            };
        }
        match op {
            ShiftOp::Shl => sh!(shlx),
            ShiftOp::LShr => sh!(shrx),
            ShiftOp::AShr => sh!(sarx),
        }?;
        self.g_fin(d, rd)
    }

    /// Integer divide/remainder with SPIR-V-undefined cases made safe, as
    /// the arm64 backend does: x/0 = 0, x%0 = x, INT_MIN/-1 = INT_MIN,
    /// INT_MIN%-1 = 0.
    fn div(&mut self, kind: DivKind, d: VReg, a: VReg, b: VReg) -> Result<(), BackendError> {
        let signed = matches!(kind, DivKind::SDiv | DivKind::SMod);
        let rem = matches!(kind, DivKind::UMod | DivKind::SMod);
        // The divisor, as it will be after rdx is clobbered.
        let gb = match self.loc(b) {
            Loc::Reg(PReg::G(r)) if r == gpr::RDX => G::R(r11d),
            _ => self.g(b)?,
        };
        let mut zero = self.a.create_label();
        let mut done = self.a.create_label();
        let mut go = self.a.create_label();
        self.a.mov(r11, rdx).map_err(enc)?;
        let ga = self.g(a)?;
        g2!(self.a, mov, eax, ga)?;
        match gb {
            G::R(r) => self.a.cmp(r, 0).map_err(enc)?,
            G::M(m) => self.a.cmp(m, 0).map_err(enc)?,
        }
        self.a.je(zero).map_err(enc)?;
        if signed {
            match gb {
                G::R(r) => self.a.cmp(r, -1).map_err(enc)?,
                G::M(m) => self.a.cmp(m, -1).map_err(enc)?,
            }
            self.a.jne(go).map_err(enc)?;
            if rem {
                self.a.xor(eax, eax).map_err(enc)?;
            } else {
                self.a.neg(eax).map_err(enc)?;
            }
            self.a.jmp(done).map_err(enc)?;
        }
        self.bind(&mut go)?;
        if signed {
            self.a.cdq().map_err(enc)?;
            match gb {
                G::R(r) => self.a.idiv(r).map_err(enc)?,
                G::M(m) => self.a.idiv(m).map_err(enc)?,
            }
        } else {
            self.a.xor(edx, edx).map_err(enc)?;
            match gb {
                G::R(r) => self.a.div(r).map_err(enc)?,
                G::M(m) => self.a.div(m).map_err(enc)?,
            }
        }
        if rem {
            self.a.mov(eax, edx).map_err(enc)?;
        }
        if kind == DivKind::SMod {
            // Floored: add the divisor when the remainder is non-zero and
            // its sign differs from the divisor's.
            self.a.test(eax, eax).map_err(enc)?;
            self.a.je(done).map_err(enc)?;
            self.a.mov(edx, eax).map_err(enc)?;
            g2!(self.a, xor, edx, gb)?;
            self.a.jns(done).map_err(enc)?;
            g2!(self.a, add, eax, gb)?;
        }
        self.a.jmp(done).map_err(enc)?;
        self.bind(&mut zero)?;
        if !rem {
            self.a.xor(eax, eax).map_err(enc)?;
        } else {
            self.a.nop().map_err(enc)?; // remainder by zero: eax already = a
        }
        self.bind(&mut done)?;
        self.a.mov(rdx, r11).map_err(enc)?;
        self.g_fin(d, eax)
    }
}

impl G {
    fn reg(self) -> Option<AsmRegister32> {
        match self {
            G::R(r) => Some(r),
            G::M(_) => None,
        }
    }
}

fn to64(r: AsmRegister32) -> AsmRegister64 {
    let i = G32.iter().position(|&x| x == r).expect("GPR");
    G64[i]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_num_workgroups_xmm_dest_or_table_returns_internal_error() {
        let vc = VCode {
            insts: vec![
                MInst::Entry { defs: vec![VReg(0)] },
                MInst::LoadNumWorkgroups {
                    table: VReg(0),
                    dst: [VReg(1), VReg(2), VReg(3)],
                },
                MInst::Ret,
            ],
            classes: vec![Class::P, Class::G, Class::G, Class::G],
            fixed: HashMap::new(),
            hints: HashMap::new(),
            num_labels: 0,
            local_bytes: 0,
            helper_bytes: 16,
        };
        let bad_dst = Allocation {
            locs: vec![
                Loc::Reg(PReg::G(gpr::RDX)),
                Loc::Reg(PReg::G(gpr::RCX)),
                Loc::Reg(PReg::X(0)),
                Loc::Reg(PReg::G(gpr::R9)),
            ],
            num_slots: 0,
        };
        assert!(matches!(emit(&vc, &bad_dst), Err(BackendError::Internal(_))));

        let bad_table = Allocation {
            locs: vec![
                Loc::Reg(PReg::X(1)),
                Loc::Reg(PReg::G(gpr::RCX)),
                Loc::Reg(PReg::G(gpr::R8)),
                Loc::Reg(PReg::G(gpr::R9)),
            ],
            num_slots: 0,
        };
        assert!(matches!(emit(&vc, &bad_table), Err(BackendError::Internal(_))));
    }

    /// Two labels with nothing between them, and a label after the last
    /// instruction (an empty last block): both assemble, and the last
    /// traps rather than running into what follows the code.
    #[test]
    fn empty_blocks_and_a_trailing_label_assemble() {
        let vc = VCode {
            insts: vec![
                MInst::Entry { defs: vec![] },
                MInst::Label(Label(0)),
                MInst::Label(Label(1)),
                MInst::Ret,
                MInst::Label(Label(2)),
            ],
            classes: vec![],
            fixed: HashMap::new(),
            hints: HashMap::new(),
            num_labels: 3,
            local_bytes: 0,
            helper_bytes: 0,
        };
        let alloc = Allocation { locs: vec![], num_slots: 0 };
        let (code, _, code_len) = emit(&vc, &alloc).expect("assembles");
        assert!(code_len >= 2 && code[..code_len].ends_with(&[0x0f, 0x0b]), "{:02x?}", &code[..code_len]);
        assert!(code[..code_len].contains(&0x90), "a NOP between the two labels: {:02x?}", &code[..code_len]);
    }
}
