//! Counted pure-ALU loop unrolling (8x for small bodies, 4x otherwise).
//!
//! Matches single-exit `while (i < limit)` loops whose body contains only pure
//! scalar/ALU instructions and advances `i` by constant `1`, splitting into an
//! unrolled main loop (`i < (limit >= factor ? limit - (factor - 1) : 0)`) and a
//! 1x tail loop. Preserves IEEE arithmetic order bit-for-bit (`verify` + `interp`).

use crate::*;
use std::collections::{HashMap, HashSet};

fn is_step_one_add(op: &Op, idx_param: ValueId, consts: &HashMap<ValueId, u32>) -> bool {
    match op {
        Op::Bin(BinOp::IAdd, a, b) if *a == idx_param => consts.get(b) == Some(&1),
        Op::Bin(BinOp::IAdd, a, b) if *b == idx_param => consts.get(a) == Some(&1),
        _ => false,
    }
}

fn clone_pure_inst(op: &Op, subst: &HashMap<ValueId, ValueId>) -> Op {
    let mut cloned = op.clone();
    for v in cloned.operands_mut() {
        if let Some(&mapped) = subst.get(v) {
            *v = mapped;
        }
    }
    cloned
}

struct Unroller<'a> {
    f: &'a mut Function,
    consts: HashMap<ValueId, u32>,
    defs: HashMap<ValueId, Op>,
    unrolled_from_loop: HashSet<ValueId>,
    changed: bool,
}

impl<'a> Unroller<'a> {
    fn new_const(&mut self, prelude: &mut Region, bits: u32) -> ValueId {
        let v = self.f.new_value(Ty::I32);
        prelude.push(Node::Inst(Inst {
            result: Some(v),
            op: Op::Const(bits),
        }));
        v
    }

    fn try_unroll_loop(
        &mut self,
        inits: &[ValueId],
        params: &[ValueId],
        body: &Region,
        results: &[ValueId],
        out: &mut Region,
    ) -> Option<Node> {
        if inits.len() != params.len() || params.is_empty() {
            return None;
        }

        // Expect `body` = `[pre_insts..., Node::If { cond, then, els, results: [] }]`.
        let (if_node, pre_nodes) = body.split_last()?;
        let Node::If {
            cond,
            then,
            els,
            results: if_results,
        } = if_node
        else {
            return None;
        };
        if !if_results.is_empty() {
            return None;
        }

        // Check `pre_nodes` are pure instructions defining values local to header (e.g. `cond`).
        let mut header_defs: HashMap<ValueId, Op> = HashMap::new();
        let mut header_insts: Vec<&Inst> = Vec::with_capacity(pre_nodes.len());
        for n in pre_nodes {
            let Node::Inst(inst) = n else { return None };
            if !inst.op.is_pure() {
                return None;
            }
            if let Some(r) = inst.result {
                header_defs.insert(r, inst.op.clone());
            }
            header_insts.push(inst);
        }

        // `cond` must be `Op::Cmp(ULt | SLt, idx_param, limit)`.
        let cond_op = header_defs
            .get(cond)
            .or_else(|| self.defs.get(cond))?
            .clone();
        let Op::Cmp(cmp_op @ (CmpOp::ULt | CmpOp::SLt), idx_param, limit) = cond_op else {
            return None;
        };
        let idx_slot = params.iter().position(|&p| p == idx_param)?;
        if self.f.ty(idx_param) != Ty::I32 || self.f.ty(limit) != Ty::I32 {
            return None;
        }
        // Only unroll loops whose counter starts at 0 (common canonical Vulkan loop)
        // and whose init didn't already come from our unrolled main loop.
        if self.consts.get(&inits[idx_slot]) != Some(&0)
            || self.unrolled_from_loop.contains(&inits[idx_slot])
        {
            return None;
        }
        // Reject if `limit` is mutated by the loop itself or defined in the header.
        if params.contains(&limit) || header_defs.contains_key(&limit) {
            return None;
        }
        // `limit` cannot already be a small constant < 8 (no win over fold / tiny tail).
        if let Some(&k) = self.consts.get(&limit) {
            if k < 8 {
                return None;
            }
        }

        // `els` must be `[Break(break_vals)]` with values defined outside `then`.
        if els.len() != 1 {
            return None;
        }
        let Node::Inst(Inst {
            result: None,
            op: Op::Break(break_vals),
        }) = &els[0]
        else {
            return None;
        };
        if break_vals.len() != results.len()
            || break_vals.iter().any(|v| header_defs.contains_key(v))
        {
            return None;
        }

        // `then` must be pure instructions ending with `Continue(cont_vals)`.
        let (cont_node, body_nodes) = then.split_last()?;
        if body_nodes.len() > 20 || body_nodes.is_empty() {
            return None;
        }
        let Node::Inst(Inst {
            result: None,
            op: Op::Continue(cont_vals),
        }) = cont_node
        else {
            return None;
        };
        if cont_vals.len() != params.len() {
            return None;
        }

        let mut body_insts: Vec<&Inst> = Vec::with_capacity(body_nodes.len());
        let mut body_defs: HashMap<ValueId, Op> = HashMap::new();
        for n in body_nodes {
            let Node::Inst(inst) = n else { return None };
            // Restrict to pure arithmetic / const / select / cmp / conv / bitcast (no mem/subgroups).
            if !matches!(
                inst.op,
                Op::Const(_)
                    | Op::ConstI64(_)
                    | Op::Un(..)
                    | Op::Bin(..)
                    | Op::Fma(..)
                    | Op::Cmp(..)
                    | Op::Select(..)
                    | Op::Conv(..)
                    | Op::Bitcast(..)
            ) {
                return None;
            }
            if let Some(r) = inst.result {
                body_defs.insert(r, inst.op.clone());
            }
            body_insts.push(inst);
        }

        // Verify `idx` increments by constant 1 via a pure `IAdd` in `then`.
        let next_idx = cont_vals[idx_slot];
        let next_idx_op = body_defs.get(&next_idx)?;
        if !is_step_one_add(next_idx_op, idx_param, &self.consts) {
            return None;
        }
        // `break_vals` may only reference loop `params` or invariants outside the loop.
        if break_vals.iter().any(|v| body_defs.contains_key(v)) {
            return None;
        }

        let factor: u32 = if body_nodes.len() <= 6
            && self.consts.get(&limit).is_none_or(|&k| k >= 8)
        {
            8
        } else {
            4
        };

        // Compute `main_limit = Select(cmp_op(limit, factor), 0, limit - (factor - 1))`.
        let c0 = self.new_const(out, 0);
        let c_sub = self.new_const(out, factor - 1);
        let c_fac = self.new_const(out, factor);
        let lt_fac = self.f.new_value(Ty::BOOL);
        out.push(Node::Inst(Inst {
            result: Some(lt_fac),
            op: Op::Cmp(cmp_op, limit, c_fac),
        }));
        let limit_sub = self.f.new_value(Ty::I32);
        out.push(Node::Inst(Inst {
            result: Some(limit_sub),
            op: Op::Bin(BinOp::ISub, limit, c_sub),
        }));
        let main_limit = self.f.new_value(Ty::I32);
        out.push(Node::Inst(Inst {
            result: Some(main_limit),
            op: Op::Select(lt_fac, c0, limit_sub),
        }));

        // Construct unrolled main loop carrying all `params.len()` values into `mid_results`.
        let main_params: Vec<ValueId> = params.iter().map(|&p| self.f.new_value(self.f.ty(p))).collect();
        let mid_results: Vec<ValueId> = params.iter().map(|&p| self.f.new_value(self.f.ty(p))).collect();
        for &mr in &mid_results {
            self.unrolled_from_loop.insert(mr);
        }

        let main_cond = self.f.new_value(Ty::BOOL);
        let mut main_body: Region = Vec::new();
        main_body.push(Node::Inst(Inst {
            result: Some(main_cond),
            op: Op::Cmp(cmp_op, main_params[idx_slot], main_limit),
        }));

        let mut main_then: Region = Vec::new();
        let mut cur_state: Vec<ValueId> = main_params.clone();
        for _step in 0..factor {
            let mut subst: HashMap<ValueId, ValueId> = HashMap::with_capacity(params.len() + header_defs.len() + body_defs.len());
            for (k, &orig_p) in params.iter().enumerate() {
                subst.insert(orig_p, cur_state[k]);
            }
            for inst in &body_insts {
                let op = clone_pure_inst(&inst.op, &subst);
                let new_res = inst.result.map(|r| {
                    let nr = self.f.new_value(self.f.ty(r));
                    subst.insert(r, nr);
                    nr
                });
                main_then.push(Node::Inst(Inst { result: new_res, op }));
            }
            cur_state = cont_vals
                .iter()
                .map(|v| subst.get(v).copied().unwrap_or(*v))
                .collect();
        }
        main_then.push(Node::Inst(Inst {
            result: None,
            op: Op::Continue(cur_state),
        }));

        let main_els = vec![Node::Inst(Inst {
            result: None,
            op: Op::Break(main_params.clone()),
        })];

        main_body.push(Node::If {
            cond: main_cond,
            then: main_then,
            els: main_els,
            results: vec![],
        });

        out.push(Node::Loop {
            inits: inits.to_vec(),
            params: main_params,
            body: main_body,
            results: mid_results.clone(),
        });

        // Remainder 1x loop preserves original `params`, `body`, and `results`, fed by `mid_results`.
        self.changed = true;
        Some(Node::Loop {
            inits: mid_results,
            params: params.to_vec(),
            body: body.clone(),
            results: results.to_vec(),
        })
    }

    fn region(&mut self, r: Region) -> Region {
        let mut out = Region::with_capacity(r.len());
        for node in r {
            match node {
                Node::Inst(inst) => {
                    if let Some(res) = inst.result {
                        match inst.op {
                            Op::Const(b) => {
                                self.consts.insert(res, b);
                            }
                            _ => {}
                        }
                        self.defs.insert(res, inst.op.clone());
                    }
                    out.push(Node::Inst(inst));
                }
                Node::If {
                    cond,
                    then,
                    els,
                    results,
                } => {
                    let then = self.region(then);
                    let els = self.region(els);
                    out.push(Node::If {
                        cond,
                        then,
                        els,
                        results,
                    });
                }
                Node::Loop {
                    inits,
                    params,
                    body,
                    results,
                } => {
                    let body = self.region(body);
                    if let Some(rem_loop) = self.try_unroll_loop(&inits, &params, &body, &results, &mut out) {
                        out.push(rem_loop);
                    } else {
                        out.push(Node::Loop {
                            inits,
                            params,
                            body,
                            results,
                        });
                    }
                }
            }
        }
        out
    }
}

/// Unroll simple counted pure-ALU loops by 8x (small bodies) or 4x. Returns `true` if any loop changed.
pub fn unroll(f: &mut Function) -> bool {
    let body = std::mem::take(&mut f.body);
    let mut u = Unroller {
        f,
        consts: HashMap::new(),
        defs: HashMap::new(),
        unrolled_from_loop: HashSet::new(),
        changed: false,
    };
    let new_body = u.region(body);
    let changed = u.changed;
    f.body = new_body;
    changed
}
