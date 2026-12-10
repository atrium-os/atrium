//! Uniformity (divergence) analysis.
//!
//! A value is *uniform* when every invocation of a subgroup that computes it
//! gets the same result; otherwise it is *divergent*. Targets put uniform
//! values in scalar registers (SGPRs on AMD) and branch on uniform
//! conditions with scalar branches.
//!
//! Divergent sources: local/global invocation ids, the local index and
//! the subgroup invocation id, atomic results, subgroup elect, shuffles
//! and scans, loads from private memory, loads at a divergent offset,
//! and loads from a storage buffer the kernel also writes (a scalar load of
//! such a buffer may not see the kernel's own vector stores, so it must stay
//! a per-lane load). Propagation: an op is divergent if an operand is; an
//! `if`'s results are divergent if its condition or a yielded value is; a
//! loop's parameters and results are divergent if an incoming value is or if
//! any invocation can leave or skip an iteration under a divergent condition.
//! Votes, ballots, broadcasts and reductions are uniform whatever their
//! operands. Conservative: unknown means divergent.

use crate::*;
use std::collections::HashSet;

/// Result of the analysis.
#[derive(Debug, Clone)]
pub struct Uniformity {
    /// `divergent[v]` for every value.
    pub divergent: Vec<bool>,
}

impl Uniformity {
    /// True if `v` is the same for every invocation in a subgroup.
    pub fn is_uniform(&self, v: ValueId) -> bool {
        !self.divergent[v.0 as usize]
    }
}

fn written_buffers(r: &Region, out: &mut HashSet<Space>, out_arrays: &mut HashSet<(u32, u32)>) {
    for n in r {
        match n {
            Node::Inst(i) => match &i.op {
                Op::Store(s @ (Space::Buffer { .. } | Space::PhysicalGlobal), ..)
                | Op::Atomic(_, s @ (Space::Buffer { .. } | Space::PhysicalGlobal), ..)
                | Op::AtomicCompareExchange(s @ (Space::Buffer { .. } | Space::PhysicalGlobal), ..) => {
                    out.insert(*s);
                }
                Op::StoreIndexed { set, binding, .. }
                | Op::AtomicIndexed { set, binding, .. }
                | Op::AtomicCompareExchangeIndexed { set, binding, .. } => {
                    out_arrays.insert((*set, *binding));
                }
                _ => {}
            },
            Node::If { then, els, .. } => {
                written_buffers(then, out, out_arrays);
                written_buffers(els, out, out_arrays);
            }
            Node::Loop { body, .. } => written_buffers(body, out, out_arrays),
        }
    }
}

struct U<'a> {
    d: &'a mut Vec<bool>,
    written: HashSet<Space>,
    written_arrays: HashSet<(u32, u32)>,
    changed: bool,
}

impl<'a> U<'a> {
    fn mark(&mut self, v: ValueId) {
        if !self.d[v.0 as usize] {
            self.d[v.0 as usize] = true;
            self.changed = true;
        }
    }
    fn div(&self, v: ValueId) -> bool {
        self.d[v.0 as usize]
    }

    /// Walk `r`. `divergent_ctl` says some enclosing condition (inside the
    /// innermost loop) is divergent. Returns true if a `break`, `continue`
    /// or `return` happens under divergent control in this loop level.
    fn region(&mut self, r: &Region, divergent_ctl: bool, loop_vals: Option<(&[ValueId], &[ValueId])>) -> bool {
        let mut divergent_exit = false;
        for n in r {
            match n {
                Node::Inst(i) => {
                    let ops = i.op.operands();
                    let any = ops.iter().any(|v| self.div(*v));
                    match &i.op {
                        Op::Continue(v) | Op::Break(v) => {
                            if divergent_ctl {
                                divergent_exit = true;
                            }
                            if let Some((params, results)) = loop_vals {
                                let slots = if matches!(i.op, Op::Continue(_)) { params } else { results };
                                for (s, x) in slots.iter().zip(v) {
                                    if self.div(*x) {
                                        self.mark(*s);
                                    }
                                }
                            }
                        }
                        Op::Return | Op::Discard | Op::IgnoreIntersection | Op::TerminateRay => {
                            if divergent_ctl {
                                divergent_exit = true;
                            }
                        }
                        _ => {}
                    }
                    let Some(res) = i.result else { continue };
                    // Subgroup results that are the same in every active
                    // invocation are uniform whatever their operands.
                    if let Op::Subgroup(o, _) = &i.op {
                        let uniform = matches!(o, SubgroupOp::All | SubgroupOp::Any | SubgroupOp::AllEqual | SubgroupOp::Ballot
                            | SubgroupOp::Broadcast | SubgroupOp::BroadcastFirst | SubgroupOp::Reduce(_));
                        if !uniform {
                            self.mark(res);
                        }
                        continue;
                    }
                    let source = match &i.op {
                        Op::Builtin(b) => !matches!(
                            b,
                            Builtin::WorkgroupId
                                | Builtin::NumWorkgroups
                                | Builtin::SubgroupSize
                                | Builtin::SubgroupId
                                | Builtin::NumSubgroups
                                | Builtin::BaseVertex
                                | Builtin::BaseInstance
                                | Builtin::DrawIndex
                                | Builtin::ViewIndex
                                | Builtin::LaunchSize
                        ),
                        Op::Atomic(..)
                        | Op::AtomicCompareExchange(..)
                        | Op::AtomicIndexed { .. }
                        | Op::AtomicCompareExchangeIndexed { .. }
                        | Op::Deriv(..)
                        | Op::ImageSample { .. }
                        | Op::ImageSampleBias { .. }
                        | Op::ImageSampleLod { .. }
                        | Op::ImageGather { .. }
                        | Op::ImageSampleDref { .. }
                        | Op::ImageSampleIndexed { .. }
                        | Op::ImageLoad { .. }
                        | Op::ImageLoadIndexed { .. }
                        | Op::ImageAtomic { .. }
                        | Op::ImageAtomicCompareExchange { .. }
                        | Op::ImageAtomicIndexed { .. }
                        | Op::ImageAtomicCompareExchangeIndexed { .. }
                        | Op::RayQueryProceed { .. }
                        | Op::RayQueryGet { .. }
                        | Op::ReportIntersection { .. } => true,
                        Op::ImageQuerySizeIndexed { non_uniform, .. }
                        | Op::ImageQueryLevelsIndexed { non_uniform, .. }
                        | Op::LoadAccelStructVa { non_uniform, .. } => *non_uniform,
                        Op::LoadIndexed { set, binding, non_uniform, .. } => {
                            *non_uniform || self.written_arrays.contains(&(*set, *binding))
                        }
                        Op::Load(
                            Space::Private(_)
                            | Space::Input(_)
                            | Space::RayPayload(_)
                            | Space::HitAttribute(_)
                            | Space::CallableData(_)
                            | Space::PhysicalGlobal,
                            _,
                        ) => true,
                        Op::Load(s @ Space::Buffer { .. }, _) => {
                            self.written.contains(s) || self.written.contains(&Space::PhysicalGlobal)
                        }
                        _ => false,
                    };
                    if source || any {
                        self.mark(res);
                    }
                }
                Node::If { cond, then, els, results } => {
                    let dc = divergent_ctl || self.div(*cond);
                    divergent_exit |= self.region(then, dc, loop_vals);
                    divergent_exit |= self.region(els, dc, loop_vals);
                    let yielded = |arm: &Region| match arm.last() {
                        Some(Node::Inst(Inst { op: Op::Yield(v), .. })) => v.clone(),
                        _ => vec![],
                    };
                    let (yt, ye) = (yielded(then), yielded(els));
                    for (k, r) in results.iter().enumerate() {
                        let d = self.div(*cond) || yt.get(k).map_or(false, |v| self.div(*v)) || ye.get(k).map_or(false, |v| self.div(*v));
                        if d {
                            self.mark(*r);
                        }
                    }
                }
                Node::Loop { inits, params, body, results } => {
                    for (p, i) in params.iter().zip(inits) {
                        if self.div(*i) {
                            self.mark(*p);
                        }
                    }
                    // Inside the body, control starts uniform relative to
                    // the loop; the enclosing state still counts for exits
                    // of outer loops but not for this loop's own exits.
                    let inner_div_exit = self.region(body, false, Some((params, results)));
                    if inner_div_exit {
                        // Invocations iterate different numbers of times.
                        for v in params.iter().chain(results) {
                            self.mark(*v);
                        }
                    }
                    if divergent_ctl && contains_return(body) {
                        divergent_exit = true;
                    }
                }
            }
        }
        divergent_exit
    }
}

fn contains_return(r: &Region) -> bool {
    r.iter().any(|n| match n {
        Node::Inst(i) => matches!(i.op, Op::Return | Op::Discard | Op::IgnoreIntersection | Op::TerminateRay),
        Node::If { then, els, .. } => contains_return(then) || contains_return(els),
        Node::Loop { body, .. } => contains_return(body),
    })
}

/// Compute uniformity for `f`.
pub fn analyse(f: &Function) -> Uniformity {
    let mut d = vec![false; f.types.len()];
    let mut written = HashSet::new();
    let mut written_arrays = HashSet::new();
    written_buffers(&f.body, &mut written, &mut written_arrays);
    loop {
        let mut u = U { d: &mut d, written: written.clone(), written_arrays: written_arrays.clone(), changed: false };
        u.region(&f.body, false, None);
        if !u.changed {
            break;
        }
    }
    Uniformity { divergent: d }
}
