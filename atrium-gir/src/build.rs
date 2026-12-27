//! Build GIR from the frontend IR (`atrium-spv-ir`).
//!
//! The frontend's header and merge annotations are not trusted (spec §1):
//! the region tree is rebuilt from the CFG. Loops come from DFS back edges;
//! each conditional branch reconverges at its immediate post-dominator
//! within the enclosing loop. Frontend phis are demoted to private
//! variables (stored in each predecessor, loaded at the phi), and the
//! `mem2reg` pass turns them back into SSA.

use crate::*;
use atrium_spv_ir as spv;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Why a function could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// A construct GIR (or this builder) does not handle yet.
    Unsupported(String),
    /// The input breaks an assumption the frontend guarantees.
    Malformed(String),
}

fn unsup<T>(s: impl Into<String>) -> Result<T, BuildError> {
    Err(BuildError::Unsupported(s.into()))
}

fn malformed<T>(s: impl Into<String>) -> Result<T, BuildError> {
    Err(BuildError::Malformed(s.into()))
}

type B = spv::BlockId;

/// Most exits one loop may have (its merge block and the blocks inlined
/// `return`s inside it branch to).
const MAX_LOOP_EXITS: usize = 8;

#[derive(Clone)]
struct LoopInfo {
    header: B,
    body: BTreeSet<B>,
    exit: Option<B>,
    /// Exits other than `exit` (a `return` inside the loop of an inlined
    /// function branches to the code after the call): reaching one stores
    /// its index + 1 to the private `sel` and breaks; after the loop, `sel`
    /// picks the exit to go on at. `sel` is 0 on leaving by `exit`.
    extra: Vec<B>,
    sel: Option<u32>,
}

#[derive(Clone, Copy)]
enum Val {
    V(ValueId),
    Ptr(Space, ValueId),
    /// Loaded column-major float matrix (`cols, rows in 2..=4`, columns in `data[0..cols]`).
    Mat {
        cols: u8,
        rows: u8,
        data: [ValueId; 4],
    },
    /// Stage input variable of float matrix type (`cols` consecutive `Space::Input`
    /// slots starting at `base_input`, each `vec<rows>` of f32, column byte stride `rows * 4`).
    InputMat {
        base_input: u32,
        cols: u8,
        rows: u8,
        col_bytes: u32,
    },
    /// A vertex shader's built-in output block (`gl_PerVertex`, laid out
    /// at the frontend's canonical offsets) or a lone `gl_Position`.
    Block,
    /// Image binding `(set, binding)`.
    Image(u32, u32),
    /// Sampler binding `(set, binding)`.
    Sampler(u32, u32),
    /// Combined image + sampler `(image, sampler)`.
    SampledImage((u32, u32), (u32, u32)),
    /// Indexed image handle from a descriptor array.
    ImageIndexed {
        set: u32,
        binding: u32,
        index: ValueId,
        non_uniform: bool,
    },
    /// Indexed sampler handle from a descriptor array.
    SamplerIndexed {
        set: u32,
        binding: u32,
        index: ValueId,
        non_uniform: bool,
    },
    /// Combined or split sampled image involving at least one descriptor array.
    SampledImageDyn(DescriptorSource, Option<DescriptorSource>),
    /// Acceleration structure binding `(set, binding)`.
    Accel(u32, u32),
    /// Dynamic 64-bit TLAS GPU virtual address (`vec2<i32>` `(lo, hi)`).
    AccelVa(ValueId),
    /// Texel pointer into a storage image `(image_source, coord, dim)`.
    ImageTexelPtr {
        image: DescriptorSource,
        coord: ValueId,
        dim: ImageDim,
    },
    /// Ray query slot index.
    RayQuery(u32),
}

struct Builder<'a> {
    f: &'a spv::Function,
    out: Function,
    succ: HashMap<B, Vec<B>>,
    loops: BTreeMap<B, LoopInfo>,
    vals: HashMap<spv::ValueId, Val>,
    prelude: Region,
    consts: HashMap<(u32, Ty), ValueId>,
    consts64: HashMap<u64, ValueId>,
    /// Phi demotion: stores each predecessor performs before its terminator.
    pred_stores: HashMap<B, Vec<(u32, spv::ValueId)>>,
    /// Phi result → its private variable.
    phi_var: HashMap<spv::ValueId, u32>,
    /// Values defined inside a loop and used outside it (SPIR-V lets a
    /// loop header's values reach the merge block; GIR regions don't):
    /// stored to a private at the definition, reloaded after each loop
    /// they leave. (value → (private, defining block))
    escape: HashMap<spv::ValueId, (u32, B)>,
    translated: HashSet<B>,
    /// Blocks of a loop's continue construct: reached from every
    /// `continue` path, so they are duplicated per path.
    dup_ok: HashSet<B>,
    /// Immediate post-dominators per region (keyed by loop header; `None`
    /// for the whole function), computed on first use: `succ` and `loops`
    /// are fixed once the CFG is analysed.
    ipdoms: std::cell::RefCell<HashMap<Option<B>, std::rc::Rc<HashMap<B, Option<B>>>>>,
    /// Private variables holding the stage outputs, parallel to
    /// `out.outputs`; exported before every `return`.
    out_vars: Vec<u32>,
    /// Private variables of the built-in block's members:
    /// (Position, PointSize).
    block_vars: Option<(u32, u32)>,
    /// Assigned ray-payload, hit-attribute, callable-data, and ray-query slots.
    ray_payloads: HashMap<spv::ValueId, u32>,
    hit_attrs: HashMap<spv::ValueId, u32>,
    callable_data: HashMap<spv::ValueId, u32>,
    ray_queries: u32,
    rq_array_slots: HashMap<u32, u32>,
}

fn terminator(b: &spv::Block) -> Option<&spv::Op> {
    b.insts.last().map(|i| &i.op).filter(|op| {
        matches!(
            op,
            spv::Op::Branch(_)
                | spv::Op::BranchCond { .. }
                | spv::Op::Switch { .. }
                | spv::Op::Return
                | spv::Op::ReturnValue(_)
                | spv::Op::Discard
                | spv::Op::IgnoreIntersection
                | spv::Op::TerminateRay
        )
    })
}

fn successors(b: &spv::Block) -> Vec<B> {
    match terminator(b) {
        Some(spv::Op::Branch(t)) => vec![*t],
        Some(spv::Op::BranchCond { t_block, f_block, .. }) => vec![*t_block, *f_block],
        Some(spv::Op::Switch { cases, default, .. }) => {
            let mut v: Vec<B> = cases.iter().map(|c| c.1).collect();
            v.push(*default);
            v
        }
        _ => vec![],
    }
}

/// Byte size of an SPV data/matrix type stored in private/function memory.
fn spv_data_bytes(t: &spv::Type) -> Result<u32, BuildError> {
    if let Some((cols, rows, e)) = t.matrix_shape() {
        let elem_bytes = match e {
            spv::VecElement::F16 => 2u32,
            spv::VecElement::F32 => 4u32,
            _ => return unsup("non-f16/f32 matrix"),
        };
        return Ok(u32::from(cols) * u32::from(rows) * elem_bytes);
    }
    Ok(map_ty(t)?.bytes())
}

/// Map a frontend type to GIR.
fn map_ty(t: &spv::Type) -> Result<Ty, BuildError> {
    use spv::{Type as T, VecElement as E};
    let e = |e: &E| match e {
        E::F16 => Ok(Scalar::F16),
        E::F32 => Ok(Scalar::F32),
        E::I8 | E::U8 => Ok(Scalar::I8),
        E::I16 | E::U16 => Ok(Scalar::I16),
        E::I32 | E::U32 => Ok(Scalar::I32),
        E::I64 | E::U64 => Ok(Scalar::I64),
        E::F64 => unsup("f64 vectors"),
    };
    Ok(match t {
        T::Bool => Ty::BOOL,
        T::I8 | T::U8 => Ty::I8,
        T::I16 | T::U16 => Ty::I16,
        T::I32 | T::U32 => Ty::I32,
        T::I64 | T::U64 => Ty::I64,
        T::F16 => Ty::F16,
        T::F32 => Ty::F32,
        T::Vec2(x) => Ty::V(e(x)?, 2),
        T::Vec3(x) => Ty::V(e(x)?, 3),
        T::Vec4(x) => Ty::V(e(x)?, 4),
        T::Pointer(spv::StorageClass::PhysicalStorageBuffer, _) => Ty::I64,
        other => return unsup(format!("type {other:?}")),
    })
}

/// Check the exits a loop was given against its edges: every edge out of
/// `body` goes to `exit` or to one of `extra`, and no block is named twice
/// or lies in the body. An exit missed here would be drawn into the loop.
fn check_exits(succ: &HashMap<B, Vec<B>>, header: B, body: &BTreeSet<B>, exit: Option<B>, extra: &[B]) -> Result<(), BuildError> {
    let named: Vec<B> = exit.iter().copied().chain(extra.iter().copied()).collect();
    let set: BTreeSet<B> = named.iter().copied().collect();
    if set.len() != named.len() || named.iter().any(|b| body.contains(b)) || (exit.is_none() && !extra.is_empty()) {
        return malformed(format!("loop at {header:?}: exits {named:?} are not distinct blocks outside it"));
    }
    for b in body {
        for s in succ.get(b).map(|v| v.as_slice()).unwrap_or(&[]) {
            if !body.contains(s) && !set.contains(s) {
                return malformed(format!("loop at {header:?}: {b:?} leaves to {s:?}, not one of its exits {named:?}"));
            }
        }
    }
    Ok(())
}

/// Check where the targets of a dispatch (a loop's exits, or a branch's or
/// switch's arms) meet again, by walking the CFG itself, not the
/// post-dominator tables `join` came from. Each target's code up to `join`
/// is translated as a region of its own, so no two may reach the same block
/// before it, except one in `shared` (the blocks that may be translated
/// twice). With a `join`, every path from a target in `must` reaches it
/// before leaving the enclosing loop (`around`: its header and body) or
/// ending the function; the others may leave. A wrong answer here is a
/// miscompile, so it is an error, never a guess.
fn check_meeting(
    succ: &HashMap<B, Vec<B>>,
    targets: &[B],
    must: &[B],
    join: Option<B>,
    around: Option<(B, &BTreeSet<B>)>,
    shared: &HashSet<B>,
) -> Result<(), BuildError> {
    let mut owner: HashMap<B, B> = HashMap::new();
    for &t in targets {
        let mut seen: HashSet<B> = HashSet::from([t]);
        let mut work = vec![t];
        while let Some(b) = work.pop() {
            if Some(b) == join {
                continue;
            }
            let leaves = around.is_some_and(|(h, body)| b == h || !body.contains(&b));
            let next = succ.get(&b).map(|v| v.as_slice()).unwrap_or(&[]);
            if leaves || next.is_empty() {
                if let Some(j) = join.filter(|_| must.contains(&t)) {
                    return malformed(format!("{t:?} can leave at {b:?} without reaching {j:?}, where it is said to meet the others"));
                }
                if leaves {
                    continue;
                }
            }
            if !shared.contains(&b) {
                if let Some(o) = owner.insert(b, t).filter(|o| *o != t) {
                    return malformed(format!("{o:?} and {t:?} both reach {b:?}, before the block where they are said to meet ({join:?})"));
                }
            }
            for s in next {
                if seen.insert(*s) {
                    work.push(*s);
                }
            }
        }
    }
    Ok(())
}

/// The targets that meet, and where: `chains` holds each target with its
/// post-dominators inside the region, nearest first (a target outside it
/// has none). Two targets meet when their chains share a block. `None` when
/// no two do. Two groups that meet apart have no single block to go on at:
/// refused.
fn staying(chains: &[(B, Vec<B>)]) -> Result<Option<(Vec<B>, B)>, BuildError> {
    // Chains are paths up one tree, so those that share a block share the
    // last one too.
    let mut groups: BTreeMap<B, Vec<usize>> = BTreeMap::new();
    for (i, (_, c)) in chains.iter().enumerate() {
        if let Some(root) = c.last() {
            groups.entry(*root).or_default().push(i);
        }
    }
    groups.retain(|_, g| g.len() > 1);
    if groups.len() > 1 {
        let at: Vec<B> = groups.keys().copied().collect();
        return unsup(format!("a branch whose arms meet in {} separate groups, at {at:?}", at.len()));
    }
    let Some(g) = groups.into_values().next() else { return Ok(None) };
    let meet = chains[g[0]].1.iter().copied().find(|x| g.iter().all(|&i| chains[i].1.contains(x)));
    match meet {
        Some(m) => Ok(Some((g.iter().map(|&i| chains[i].0).collect(), m))),
        None => malformed("arms that share their last post-dominator share no block"),
    }
}

/// Whether control can run off the end of `r` (no `Return`, `Break`,
/// `Continue` or the like on some path).
fn falls_through(r: &[Node]) -> bool {
    !r.iter().any(|n| match n {
        Node::Inst(i) => i.op.is_terminator(),
        Node::If { then, els, .. } => !falls_through(then) && !falls_through(els),
        Node::Loop { body, .. } => !breaks(body),
    })
}

/// Whether `r`, a loop's body, holds a `Break` of that loop.
fn breaks(r: &[Node]) -> bool {
    r.iter().any(|n| match n {
        Node::Inst(i) => matches!(i.op, Op::Break(_)),
        Node::If { then, els, .. } => breaks(then) || breaks(els),
        Node::Loop { .. } => false,
    })
}

impl<'a> Builder<'a> {
    // ── CFG analysis ────────────────────────────────────────────

    fn analyse(&mut self) -> Result<(), BuildError> {
        if self.f.blocks.is_empty() {
            return malformed("function has no blocks");
        }
        for (id, b) in &self.f.blocks {
            self.succ.insert(*id, successors(b));
        }
        // Iterative DFS for back edges.
        let mut state: HashMap<B, u8> = HashMap::new(); // 1 = on stack, 2 = done
        let mut back: Vec<(B, B)> = vec![];
        let mut stack: Vec<(B, usize)> = vec![(self.f.entry_block, 0)];
        state.insert(self.f.entry_block, 1);
        while let Some((b, i)) = stack.pop() {
            let s = self.succ.get(&b).cloned().unwrap_or_default();
            if i < s.len() {
                stack.push((b, i + 1));
                let t = s[i];
                if !self.f.blocks.contains_key(&t) {
                    return malformed(format!("branch to missing block {t:?}"));
                }
                match state.get(&t) {
                    Some(1) => back.push((b, t)),
                    Some(_) => {}
                    None => {
                        state.insert(t, 1);
                        stack.push((t, 0));
                    }
                }
            } else {
                state.insert(b, 2);
            }
        }
        // Predecessors (reachable blocks only).
        let mut pred: HashMap<B, Vec<B>> = HashMap::new();
        for b in state.keys() {
            for s in &self.succ[b] {
                pred.entry(*s).or_default().push(*b);
            }
        }
        // Natural loops, merged per header.
        for &(latch, header) in &back {
            let info = self.loops.entry(header).or_insert_with(|| LoopInfo { header, body: BTreeSet::from([header]), exit: None, extra: vec![], sel: None });
            let mut work = vec![latch];
            while let Some(b) = work.pop() {
                if info.body.insert(b) {
                    work.extend(pred.get(&b).cloned().unwrap_or_default());
                }
            }
        }
        // A structured loop's body also holds blocks that leave it by
        // `break` (they don't reach the back edge, so the natural loop
        // misses them): take everything reachable from the header
        // without passing the SPIR-V merge block, except what the merge
        // block reaches without a back edge (code after the loop, such
        // as the rest of a caller that an inlined `return` in the loop
        // branches to: that is another exit, not the body).
        // The merges of this loop and of every loop around it count: a
        // `return` in an inner loop leaves the outer one too.
        let back_set: HashSet<(B, B)> = back.iter().copied().collect();
        let natural: Vec<(B, BTreeSet<B>)> = self.loops.values().map(|l| (l.header, l.body.clone())).collect();
        let merge_of_header = |h: B| match self.f.blocks.get(&h).map(|b| &b.kind) {
            Some(atrium_spv_ir::BlockKind::LoopHeader { merge, .. }) => Some(*merge),
            _ => None,
        };
        let merges: HashMap<B, Vec<B>> = natural
            .iter()
            .map(|(h, _)| (*h, natural.iter().filter(|(_, body)| body.contains(h)).filter_map(|(o, _)| merge_of_header(*o)).collect()))
            .collect();
        for info in self.loops.values_mut() {
            let merge = match self.f.blocks.get(&info.header).map(|b| &b.kind) {
                Some(atrium_spv_ir::BlockKind::LoopHeader { merge, .. }) => *merge,
                _ => continue,
            };
            let starts = merges.get(&info.header).cloned().unwrap_or_default();
            let mut after: HashSet<B> = starts.iter().copied().collect();
            let mut work = starts;
            while let Some(b) = work.pop() {
                for s in self.succ.get(&b).map(|v| v.as_slice()).unwrap_or(&[]) {
                    if !back_set.contains(&(b, *s)) && after.insert(*s) {
                        work.push(*s);
                    }
                }
            }
            let mut work = vec![info.header];
            let mut seen = BTreeSet::from([info.header]);
            while let Some(b) = work.pop() {
                for s in &self.succ[&b] {
                    if *s != merge && !after.contains(s) && seen.insert(*s) {
                        work.push(*s);
                    }
                }
            }
            info.body.extend(seen);
        }
        for info in self.loops.values() {
            let cont = match self.f.blocks.get(&info.header).map(|b| &b.kind) {
                Some(atrium_spv_ir::BlockKind::LoopHeader { continue_, .. }) if *continue_ != info.header => *continue_,
                _ => continue,
            };
            let mut work = vec![cont];
            while let Some(b) = work.pop() {
                if b != info.header && info.body.contains(&b) && self.dup_ok.insert(b) {
                    work.extend(self.succ[&b].iter().copied());
                }
            }
        }
        for info in self.loops.values_mut() {
            let mut exits = BTreeSet::new();
            for b in &info.body {
                for s in &self.succ[b] {
                    if !info.body.contains(s) {
                        exits.insert(*s);
                    }
                }
            }
            if exits.len() > MAX_LOOP_EXITS {
                return unsup(format!("loop at {:?} has {} exits {exits:?}", info.header, exits.len()));
            }
            let merge = match self.f.blocks.get(&info.header).map(|b| &b.kind) {
                Some(atrium_spv_ir::BlockKind::LoopHeader { merge, .. }) if exits.contains(merge) => Some(*merge),
                _ => None,
            };
            let mut rest: Vec<B> = exits.into_iter().collect();
            info.exit = match merge {
                Some(m) => {
                    rest.retain(|b| *b != m);
                    Some(m)
                }
                None if rest.is_empty() => None,
                None => Some(rest.remove(0)),
            };
            if !rest.is_empty() {
                self.out.privates.push(4);
                info.sel = Some(self.out.privates.len() as u32 - 1);
            }
            info.extra = rest;
            check_exits(&self.succ, info.header, &info.body, info.exit, &info.extra)?;
        }
        Ok(())
    }

    /// Immediate post-dominator of `b` inside the loop `lp` (or the whole
    /// function), treating the loop's back and exit edges and returns as
    /// edges to a virtual sink. `None` means the sink.
    fn merge_of(&self, b: B, lp: Option<&LoopInfo>) -> Option<B> {
        let key = lp.map(|l| l.header);
        let cached = self.ipdoms.borrow().get(&key).cloned();
        let map = match cached {
            Some(m) => m,
            None => {
                let m = std::rc::Rc::new(self.ipdoms_of(lp));
                self.ipdoms.borrow_mut().insert(key, m.clone());
                m
            }
        };
        map[&b]
    }

    /// Immediate post-dominator of every block of the region (see
    /// [`Self::merge_of`]).
    fn ipdoms_of(&self, lp: Option<&LoopInfo>) -> HashMap<B, Option<B>> {
        let nodes: Vec<B> = match lp {
            Some(l) => l.body.iter().copied().collect(),
            None => self.succ.keys().copied().collect(),
        };
        let inside = |x: &B| nodes.contains(x) && lp.map_or(true, |l| *x != l.header);
        let idx: HashMap<B, usize> = nodes.iter().enumerate().map(|(i, b)| (*b, i)).collect();
        let n = nodes.len();
        let sink = n;
        let succs: Vec<Vec<usize>> = nodes
            .iter()
            .map(|x| {
                let s: Vec<usize> = self.succ[x].iter().map(|t| if inside(t) { idx[t] } else { sink }).collect();
                if s.is_empty() { vec![sink] } else { s }
            })
            .collect();
        // pdom sets as bit vectors; start from "everything".
        let full = vec![true; n + 1];
        let mut pdom: Vec<Vec<bool>> = vec![full; n + 1];
        pdom[sink] = (0..=n).map(|i| i == sink).collect();
        let mut changed = true;
        while changed {
            changed = false;
            for i in 0..n {
                let mut s = vec![true; n + 1];
                for &t in &succs[i] {
                    for k in 0..=n {
                        s[k] &= pdom[t][k];
                    }
                }
                s[i] = true;
                if s != pdom[i] {
                    pdom[i] = s;
                    changed = true;
                }
            }
        }
        let counts: Vec<usize> = pdom.iter().map(|p| p.iter().filter(|x| **x).count()).collect();
        (0..n)
            .map(|me| {
                let ipdom = (0..=n).find(|&d| d != me && pdom[me][d] && counts[d] == counts[me] - 1);
                (nodes[me], ipdom.filter(|&d| d != sink).map(|d| nodes[d]))
            })
            .collect()
    }

    /// The nearest block that post-dominates every one of `bs` inside
    /// `lp` (or the whole function); `None` when their paths only meet at
    /// the sink (a `return`, or leaving `lp`).
    fn common_pdom(&self, bs: &[B], lp: Option<&LoopInfo>) -> Option<B> {
        let chains: Vec<Vec<B>> = bs.iter().map(|b| self.pdom_chain(*b, lp)).collect();
        let (first, rest) = chains.split_first()?;
        first.iter().copied().find(|x| {
            rest.iter().all(|c| c.contains(x)) && lp.map_or(true, |l| *x != l.header && l.body.contains(x))
        })
    }

    /// Where the targets of a branch that has no post-dominator (one of
    /// them leaves: a `return`, a `break`, a loop exit) meet again: the
    /// common post-dominator, inside `lp`, of the targets that meet some
    /// other target there ([`staying`]). Blocks outside `lp` don't count:
    /// two arms that leave to the same exit do not stay. A target that
    /// leaves is left out; its region stops there too, if it gets there.
    /// `None` when no two targets meet. The answer is checked against the
    /// CFG ([`check_meeting`]).
    fn merge_of_staying(&self, targets: &[B], lp: Option<&LoopInfo>) -> Result<Option<B>, BuildError> {
        let mut ts: Vec<B> = targets.to_vec();
        ts.sort();
        ts.dedup();
        let inside = |x: &B| lp.map_or(true, |l| *x != l.header && l.body.contains(x));
        let chains: Vec<(B, Vec<B>)> = ts.iter().map(|t| (*t, self.pdom_chain(*t, lp).into_iter().filter(inside).collect())).collect();
        let Some((stay, m)) = staying(&chains)? else { return Ok(None) };
        check_meeting(&self.succ, &ts, &stay, Some(m), lp.map(|l| (l.header, &l.body)), &self.dup_ok)?;
        Ok(Some(m))
    }

    /// `b` and its post-dominators inside `lp`, nearest first.
    fn pdom_chain(&self, b: B, lp: Option<&LoopInfo>) -> Vec<B> {
        let mut c = vec![];
        let mut cur = Some(b);
        while let Some(x) = cur {
            if c.contains(&x) {
                break;
            }
            c.push(x);
            if lp.map_or(false, |l| x == l.header || !l.body.contains(&x)) {
                break;
            }
            cur = self.merge_of_opt(x, lp);
        }
        c
    }

    /// [`Self::merge_of`] for a block that may lie outside the region.
    fn merge_of_opt(&self, b: B, lp: Option<&LoopInfo>) -> Option<B> {
        if lp.map_or(!self.succ.contains_key(&b), |l| !l.body.contains(&b)) {
            return None;
        }
        self.merge_of(b, lp)
    }

    // ── Values ──────────────────────────────────────────────────

    fn konst(&mut self, bits: u32, ty: Ty) -> ValueId {
        if let Some(v) = self.consts.get(&(bits, ty)) {
            return *v;
        }
        let v = self.out.new_value(ty);
        self.prelude.push(Node::Inst(Inst { result: Some(v), op: Op::Const(bits) }));
        self.consts.insert((bits, ty), v);
        v
    }

    fn konst64(&mut self, bits: u64) -> ValueId {
        if let Some(v) = self.consts64.get(&bits) {
            return *v;
        }
        let v = self.out.new_value(Ty::I64);
        self.prelude.push(Node::Inst(Inst { result: Some(v), op: Op::ConstI64(bits) }));
        self.consts64.insert(bits, v);
        v
    }

    fn emit(&mut self, r: &mut Region, ty: Ty, op: Op) -> ValueId {
        let v = self.out.new_value(ty);
        r.push(Node::Inst(Inst { result: Some(v), op }));
        v
    }

    fn store_val_at(&mut self, r: &mut Region, s: Space, base_off: ValueId, val: Val) -> Result<(), BuildError> {
        let store_col_bytes = match val {
            Val::Mat { data, .. } => self.out.ty(data[0]).scalar().bytes(),
            _ => 0,
        };
        let mut store_cols = |cols: &[ValueId], col_bytes: u32| {
            for (i, &c) in cols.iter().enumerate() {
                let off = if i == 0 {
                    base_off
                } else if s == Space::PhysicalGlobal {
                    let k = self.konst64(u64::from(i as u32 * col_bytes));
                    self.emit(r, Ty::I64, Op::Bin(BinOp::IAdd, base_off, k))
                } else {
                    let k = self.konst(i as u32 * col_bytes, Ty::I32);
                    self.emit(r, Ty::I32, Op::Bin(BinOp::IAdd, base_off, k))
                };
                Self::emit_void(r, Op::Store(s, off, c));
            }
        };
        match val {
            Val::V(x) | Val::Ptr(Space::PhysicalGlobal, x) => {
                Self::emit_void(r, Op::Store(s, base_off, x));
                Ok(())
            }
            Val::Mat { cols, rows, data } => {
                store_cols(&data[..usize::from(cols)], u32::from(rows) * store_col_bytes);
                Ok(())
            }
            _ => unsup("store of non-data value"),
        }
    }

    fn load_matrix_cols(
        &mut self,
        r: &mut Region,
        s: Space,
        base_off: ValueId,
        cols: u8,
        rows: u8,
        sc: Scalar,
    ) -> Val {
        let col_ty = Ty::V(sc, rows);
        let col_bytes = u32::from(rows) * sc.bytes();
        let mut data = [ValueId(0); 4];
        for (i, dst) in data.iter_mut().take(usize::from(cols)).enumerate() {
            let off = if i == 0 {
                base_off
            } else if s == Space::PhysicalGlobal {
                let k = self.konst64(u64::from((i as u32) * col_bytes));
                self.emit(r, Ty::I64, Op::Bin(BinOp::IAdd, base_off, k))
            } else {
                let k = self.konst((i as u32) * col_bytes, Ty::I32);
                self.emit(r, Ty::I32, Op::Bin(BinOp::IAdd, base_off, k))
            };
            *dst = self.emit(r, col_ty, Op::Load(s, off));
        }
        Val::Mat { cols, rows, data }
    }

    fn emit_void(r: &mut Region, op: Op) {
        r.push(Node::Inst(Inst { result: None, op }));
    }

    fn val(&self, v: &spv::Value) -> Result<ValueId, BuildError> {
        match self.vals.get(&v.id) {
            Some(Val::V(x)) | Some(Val::Ptr(Space::PhysicalGlobal, x)) => Ok(*x),
            Some(
                Val::Ptr(..)
                | Val::Block
                | Val::Mat { .. }
                | Val::InputMat { .. }
                | Val::Image(..)
                | Val::Sampler(..)
                | Val::SampledImage(..)
                | Val::ImageIndexed { .. }
                | Val::SamplerIndexed { .. }
                | Val::SampledImageDyn(..)
                | Val::Accel(..)
                | Val::AccelVa(_)
                | Val::ImageTexelPtr { .. }
                | Val::RayQuery(_),
            ) => {
                unsup(format!("non-scalar value {:?} used as data", v.id))
            }
            None => malformed(format!("value {:?} used before definition", v.id)),
        }
    }

    fn ptr(&mut self, v: &spv::Value) -> Result<(Space, ValueId), BuildError> {
        if let Some(val) = self.vals.get(&v.id).copied().or_else(|| self.lone_output(v)) {
            return match val {
                Val::Ptr(s, o) => Ok((s, o)),
                Val::V(addr)
                    if matches!(
                        &v.ty,
                        spv::Type::Pointer(spv::StorageClass::PhysicalStorageBuffer, _)
                    ) =>
                {
                    Ok((Space::PhysicalGlobal, addr))
                }
                Val::Block => self.block_member(0),
                _ => unsup(format!("value {:?} is not a known pointer", v.id)),
            };
        }
        if let spv::Type::Pointer(sc, _) = &v.ty {
            let z = self.konst(0, Ty::I32);
            let space = match sc {
                spv::StorageClass::RayPayload => {
                    let next = self.ray_payloads.len() as u32;
                    let slot = *self.ray_payloads.entry(v.id).or_insert(next);
                    Space::RayPayload(slot)
                }
                spv::StorageClass::IncomingRayPayload => {
                    let next = self.ray_payloads.len() as u32;
                    let slot = *self.ray_payloads.entry(v.id).or_insert(next);
                    if let Some(prev) = self.out.incoming_ray_payload {
                        if prev != slot {
                            return unsup("multiple incoming RayPayload variables in one RT stage");
                        }
                    }
                    self.out.incoming_ray_payload = Some(slot);
                    Space::RayPayload(slot)
                }
                spv::StorageClass::HitAttribute => {
                    let next = self.hit_attrs.len() as u32;
                    let slot = *self.hit_attrs.entry(v.id).or_insert(next);
                    Space::HitAttribute(slot)
                }
                spv::StorageClass::CallableData => {
                    let next = self.callable_data.len() as u32;
                    let slot = *self.callable_data.entry(v.id).or_insert(next);
                    Space::CallableData(slot)
                }
                spv::StorageClass::IncomingCallableData => {
                    let next = self.callable_data.len() as u32;
                    let slot = *self.callable_data.entry(v.id).or_insert(next);
                    if let Some(prev) = self.out.incoming_callable_data {
                        if prev != slot {
                            return unsup("multiple incoming CallableData variables in one RT stage");
                        }
                    }
                    self.out.incoming_callable_data = Some(slot);
                    Space::CallableData(slot)
                }
                spv::StorageClass::ShaderRecordBuffer => Space::ShaderRecordBuffer,
                _ => return unsup(format!("value {:?} is not a known pointer", v.id)),
            };
            self.vals.insert(v.id, Val::Ptr(space, z));
            return Ok((space, z));
        }
        unsup(format!("value {:?} is not a known pointer", v.id))
    }

    fn sampled_image_handle(&self, v: &spv::Value) -> Result<((u32, u32), (u32, u32)), BuildError> {
        match self.vals.get(&v.id) {
            Some(Val::SampledImage(i, s)) => Ok((*i, *s)),
            _ => malformed(format!("value {:?} is not a sampled image", v.id)),
        }
    }

    fn image_dim(ty: &spv::Type) -> Result<ImageDim, BuildError> {
        let d = match ty {
            spv::Type::Image(d) | spv::Type::SampledImage(d) => d,
            other => return malformed(format!("expected Image/SampledImage type, got {other:?}")),
        };
        match d {
            spv::ImageDimensionality::Dim1D | spv::ImageDimensionality::Buffer => Ok(ImageDim::Dim1D),
            spv::ImageDimensionality::Dim1DArray => Ok(ImageDim::Dim1DArray),
            spv::ImageDimensionality::Dim2D => Ok(ImageDim::Dim2D),
            spv::ImageDimensionality::Dim2DArray => Ok(ImageDim::Dim2DArray),
            spv::ImageDimensionality::Dim3D => Ok(ImageDim::Dim3D),
            spv::ImageDimensionality::Cube => Ok(ImageDim::Cube),
            spv::ImageDimensionality::CubeArray => Ok(ImageDim::CubeArray),
            other => unsup(format!("image dimensionality {other:?}")),
        }
    }

    fn image_load_dim(ty: &spv::Type) -> Result<ImageDim, BuildError> {
        let d = match ty {
            spv::Type::Image(d) | spv::Type::SampledImage(d) => d,
            other => return malformed(format!("expected Image/SampledImage type, got {other:?}")),
        };
        match d {
            spv::ImageDimensionality::Dim1D | spv::ImageDimensionality::Buffer => Ok(ImageDim::Dim1D),
            spv::ImageDimensionality::Dim1DArray => Ok(ImageDim::Dim1DArray),
            spv::ImageDimensionality::Dim2D | spv::ImageDimensionality::Dim2DMS => Ok(ImageDim::Dim2D),
            spv::ImageDimensionality::Dim2DArray => Ok(ImageDim::Dim2DArray),
            spv::ImageDimensionality::Dim3D => Ok(ImageDim::Dim3D),
            spv::ImageDimensionality::Cube => Ok(ImageDim::Cube),
            spv::ImageDimensionality::CubeArray => Ok(ImageDim::CubeArray),
            spv::ImageDimensionality::SubpassData => Ok(ImageDim::SubpassData),
            spv::ImageDimensionality::SubpassDataMs => Ok(ImageDim::SubpassDataMs),
            other => unsup(format!("image dimensionality {other:?}")),
        }
    }

    fn reject_subpass_image_ty(ty: &spv::Type, op_name: &str) -> Result<(), BuildError> {
        if matches!(ty, spv::Type::Image(d) | spv::Type::SampledImage(d) if d.is_subpass()) {
            return unsup(format!("{op_name} is not supported on SubpassData"));
        }
        Ok(())
    }

    fn image_source(&self, v: &spv::Value) -> Result<DescriptorSource, BuildError> {
        match self.vals.get(&v.id) {
            Some(Val::Image(s, b)) | Some(Val::SampledImage((s, b), _)) => Ok(DescriptorSource::Scalar(*s, *b)),
            Some(Val::ImageIndexed { set, binding, index, non_uniform }) => Ok(DescriptorSource::Array {
                set: *set,
                binding: *binding,
                index: *index,
                non_uniform: *non_uniform,
            }),
            Some(Val::SampledImageDyn(src, _)) => Ok(*src),
            _ => malformed(format!("value {:?} is not an image handle", v.id)),
        }
    }

    fn sampler_source(&self, v: &spv::Value) -> Result<DescriptorSource, BuildError> {
        match self.vals.get(&v.id) {
            Some(Val::Sampler(s, b)) => Ok(DescriptorSource::Scalar(*s, *b)),
            Some(Val::SamplerIndexed { set, binding, index, non_uniform }) => Ok(DescriptorSource::Array {
                set: *set,
                binding: *binding,
                index: *index,
                non_uniform: *non_uniform,
            }),
            _ => malformed(format!("value {:?} is not a sampler handle", v.id)),
        }
    }

    fn accel_target(&self, v: &spv::Value) -> Result<AccelTarget, BuildError> {
        match self.vals.get(&v.id) {
            Some(Val::Accel(s, b)) => Ok(AccelTarget::Binding(*s, *b)),
            Some(Val::AccelVa(va)) => Ok(AccelTarget::DynamicVa(*va)),
            _ => malformed(format!("value {:?} is not an acceleration structure handle", v.id)),
        }
    }

    fn ray_query_ref(&mut self, r: &mut Region, v: &spv::Value) -> Result<(u32, Option<ValueId>), BuildError> {
        const MAX_RAY_QUERY_ARRAY_ELEMS: u32 = 256;
        match self.vals.get(&v.id).copied() {
            Some(Val::RayQuery(q)) => Ok((q, None)),
            Some(Val::Ptr(Space::Private(priv_idx), byte_off))
                if matches!(&v.ty, spv::Type::Pointer(_, inner) if matches!(**inner, spv::Type::RayQuery)) =>
            {
                let q = if let Some(&existing) = self.rq_array_slots.get(&priv_idx) {
                    existing
                } else {
                    let bytes = self.out.privates.get(priv_idx as usize).copied().unwrap_or(0);
                    if bytes == 0 || bytes % 16 != 0 {
                        return malformed(format!("rayQuery array private slot {priv_idx} has invalid size {bytes}"));
                    }
                    let count = bytes / 16;
                    if !(1..=MAX_RAY_QUERY_ARRAY_ELEMS).contains(&count) {
                        return unsup(format!("rayQuery array length {count} exceeds {MAX_RAY_QUERY_ARRAY_ELEMS}"));
                    }
                    self.out.privates[priv_idx as usize] = 0;
                    let q = self.ray_queries;
                    self.ray_queries += 1;
                    self.rq_array_slots.insert(priv_idx, q);
                    self.out.ray_query_arrays.push((q, count));
                    q
                };
                let shift = self.konst(4, Ty::I32);
                let idx = self.emit(r, Ty::I32, Op::Bin(BinOp::LShr, byte_off, shift));
                Ok((q, Some(idx)))
            }
            _ => {
                if matches!(&v.ty, spv::Type::Pointer(_, inner) if matches!(**inner, spv::Type::RayQuery)) {
                    let q = self.ray_queries;
                    self.ray_queries += 1;
                    self.vals.insert(v.id, Val::RayQuery(q));
                    Ok((q, None))
                } else {
                    malformed(format!("value {:?} is not a ray query", v.id))
                }
            }
        }
    }

    /// An output variable with neither a location nor another role, in a
    /// vertex shader: the built-in block (or a lone `gl_Position`).
    fn lone_output(&self, v: &spv::Value) -> Option<Val> {
        (self.block_vars.is_some() && matches!(v.ty, spv::Type::Pointer(spv::StorageClass::Output, _))).then_some(Val::Block)
    }

    /// The built-in block member at canonical byte offset `off`.
    fn block_member(&mut self, off: u32) -> Result<(Space, ValueId), BuildError> {
        use block_offsets as k;
        let (pos, psize) = self.block_vars.ok_or_else(|| BuildError::Malformed("built-in block outside a vertex shader".into()))?;
        let (var, rel) = match off {
            o if o < k::POINT_SIZE => (pos, o),
            o if o == k::POINT_SIZE => (psize, 0),
            o => return unsup(format!("built-in output at block offset {o} (clip/cull distances)")),
        };
        let o = self.konst(rel, Ty::I32);
        Ok((Space::Private(var), o))
    }

    /// `export` of the current output values.
    fn export(&mut self, r: &mut Region) {
        if self.out_vars.is_empty() {
            return;
        }
        let z = self.konst(0, Ty::I32);
        let mut vals = vec![];
        for (i, var) in self.out_vars.clone().into_iter().enumerate() {
            let ty = self.out.outputs[i].ty;
            vals.push(self.emit(r, ty, Op::Load(Space::Private(var), z)));
        }
        Self::emit_void(r, Op::Export(vals));
    }

    fn comp(&mut self, r: &mut Region, v: ValueId, i: usize) -> ValueId {
        match self.out.ty(v) {
            Ty::S(_) => v,
            Ty::V(s, _) => self.emit(r, Ty::S(s), Op::Extract(v, i as u8)),
        }
    }

    fn coerce_vec_elem(&mut self, r: &mut Region, v: ValueId, dst_scalar: Scalar) -> ValueId {
        let vt = self.out.ty(v);
        if dst_scalar == Scalar::I32 && vt == Ty::BOOL {
            self.as_data(r, v)
        } else if dst_scalar == Scalar::Bool && vt == Ty::I32 {
            let z = self.konst(0, Ty::I32);
            self.emit(r, Ty::BOOL, Op::Cmp(CmpOp::INe, v, z))
        } else {
            v
        }
    }

    /// Apply `mk` per component when `res` is a vector.
    fn map_n(&mut self, r: &mut Region, res: Ty, args: &[ValueId], mk: &dyn Fn(&[ValueId]) -> Op) -> ValueId {
        if res.comps() == 1 {
            return self.emit(r, res, mk(args));
        }
        let mut parts = vec![];
        for i in 0..res.comps() {
            let a: Vec<ValueId> = args.iter().map(|x| self.comp(r, *x, i)).collect();
            parts.push(self.emit(r, Ty::S(res.scalar()), mk(&a)));
        }
        self.emit(r, res, Op::Construct(parts))
    }

    /// Apply a float `mk` per component, widening `F16` lanes to `F32` and narrowing back.
    fn map_float_n(&mut self, r: &mut Region, res: Ty, args: &[ValueId], mk: &dyn Fn(&[ValueId]) -> Op) -> ValueId {
        if res.scalar() != Scalar::F16 {
            return self.map_n(r, res, args, mk);
        }
        let mut parts = Vec::with_capacity(res.comps());
        for i in 0..res.comps() {
            let widened: Vec<ValueId> = args
                .iter()
                .map(|x| {
                    let c = self.comp(r, *x, i);
                    self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, c))
                })
                .collect();
            let y32 = self.emit(r, Ty::F32, mk(&widened));
            parts.push(self.emit(r, Ty::F16, Op::Conv(ConvOp::F32ToF16, y32)));
        }
        if parts.len() == 1 { parts[0] } else { self.emit(r, res, Op::Construct(parts)) }
    }

    // ── Instructions ────────────────────────────────────────────

    fn inst(&mut self, r: &mut Region, inst: &spv::Inst) -> Result<(), BuildError> {
        use spv::Op as S;
        let res_ty = match &inst.result {
            Some(v)
                if v.ty.matrix_shape().is_none()
                    && !matches!(
                        &v.ty,
                        spv::Type::Pointer(sc, _)
                            if !matches!(sc, spv::StorageClass::PhysicalStorageBuffer)
                    )
                    && !matches!(
                        v.ty,
                        spv::Type::Void
                            | spv::Type::Image(..)
                            | spv::Type::Sampler
                            | spv::Type::SampledImage(..)
                            | spv::Type::AccelerationStructure
                            | spv::Type::RayQuery
                    ) =>
            {
                Some(map_ty(&v.ty)?)
            }
            _ => None,
        };
        let rt = || res_ty.ok_or_else(|| BuildError::Malformed(format!("{:?} has no data result", inst.op)));
        let bin = |o: BinOp| move |a: &[ValueId]| Op::Bin(o, a[0], a[1]);
        let un = |o: UnOp| move |a: &[ValueId]| Op::Un(o, a[0]);
        let cmp = |o: CmpOp, swap: bool| move |a: &[ValueId]| if swap { Op::Cmp(o, a[1], a[0]) } else { Op::Cmp(o, a[0], a[1]) };
        let out: Val = match &inst.op {
            S::ConstInt { value, kind } => {
                if matches!(kind, spv::IntKind::I64 | spv::IntKind::U64) {
                    Val::V(self.konst64(*value as u64))
                } else {
                    let t = rt()?;
                    let bits = match t {
                        Ty::BOOL => (*value != 0) as u32,
                        Ty::I8 => (*value as u32) & 0xff,
                        Ty::I16 => (*value as u32) & 0xffff,
                        _ => *value as u32,
                    };
                    Val::V(self.konst(bits, t))
                }
            }
            S::ConstFloat { value, kind } => match kind {
                spv::FloatKind::F16 => {
                    let bits = crate::interp::f32_to_f16_bits(*value as f32) as u32;
                    Val::V(self.konst(bits, Ty::F16))
                }
                spv::FloatKind::F32 => Val::V(self.konst((*value as f32).to_bits(), Ty::F32)),
                spv::FloatKind::F64 => return unsup("f64 constant"),
            },
            S::ConstNull => {
                if let Some((cols, rows, e @ (spv::VecElement::F32 | spv::VecElement::F16))) =
                    inst.result.as_ref().and_then(|v| v.ty.matrix_shape())
                {
                    let sc = if e == spv::VecElement::F16 { Scalar::F16 } else { Scalar::F32 };
                    let z = self.konst(0, Ty::S(sc));
                    let zcol = self.emit(r, Ty::V(sc, rows), Op::Construct(vec![z; usize::from(rows)]));
                    Val::Mat { cols, rows, data: [zcol; 4] }
                } else if matches!(
                    inst.result.as_ref().map(|v| &v.ty),
                    Some(spv::Type::Pointer(spv::StorageClass::PhysicalStorageBuffer, _))
                ) {
                    Val::Ptr(Space::PhysicalGlobal, self.konst64(0))
                } else {
                    let t = rt()?;
                    if t == Ty::I64 {
                        Val::V(self.konst64(0))
                    } else if t.scalar() == Scalar::I64 {
                        let z = self.konst64(0);
                        Val::V(self.emit(r, t, Op::Construct(vec![z; t.comps()])))
                    } else {
                        let z = self.konst(0, Ty::S(t.scalar()));
                        if t.comps() == 1 { Val::V(z) } else { Val::V(self.emit(r, t, Op::Construct(vec![z; t.comps()]))) }
                    }
                }
            }
            S::ConstVec(elems) => {
                if let Some((cols, rows, spv::VecElement::F32 | spv::VecElement::F16)) =
                    inst.result.as_ref().and_then(|v| v.ty.matrix_shape())
                {
                    if elems.len() != usize::from(cols) {
                        return malformed("matrix construct size mismatch");
                    }
                    let mut data = [ValueId(0); 4];
                    for (i, e) in elems.iter().enumerate() {
                        data[i] = self.val(e)?;
                    }
                    Val::Mat { cols, rows, data }
                } else {
                    let t = rt()?;
                    let mut parts = vec![];
                    for e in elems {
                        let x = self.val(e)?;
                        for i in 0..self.out.ty(x).comps() {
                            let c = self.comp(r, x, i);
                            parts.push(self.coerce_vec_elem(r, c, t.scalar()));
                        }
                    }
                    if parts.len() != t.comps() {
                        return malformed("vector construct size mismatch");
                    }
                    Val::V(self.emit(r, t, Op::Construct(parts)))
                }
            }
            S::IAdd(a, b) | S::ISub(a, b) | S::IMul(a, b) | S::UDiv(a, b) | S::SDiv(a, b) | S::UMod(a, b)
            | S::FAdd(a, b) | S::FSub(a, b) | S::FMul(a, b) | S::FDiv(a, b) | S::FMin(a, b) | S::FMax(a, b)
            | S::BitAnd(a, b) | S::BitOr(a, b) | S::BitXor(a, b) | S::Shl(a, b) | S::LShr(a, b) | S::AShr(a, b) => {
                let o = match &inst.op {
                    S::IAdd(..) => BinOp::IAdd,
                    S::ISub(..) => BinOp::ISub,
                    S::IMul(..) => BinOp::IMul,
                    S::UDiv(..) => BinOp::UDiv,
                    S::SDiv(..) => BinOp::SDiv,
                    S::UMod(..) => BinOp::UMod,
                    S::FAdd(..) => BinOp::FAdd,
                    S::FSub(..) => BinOp::FSub,
                    S::FMul(..) => BinOp::FMul,
                    S::FDiv(..) => BinOp::FDiv,
                    S::FMin(..) => BinOp::FMin,
                    S::FMax(..) => BinOp::FMax,
                    S::BitAnd(..) => BinOp::And,
                    S::BitOr(..) => BinOp::Or,
                    S::BitXor(..) => BinOp::Xor,
                    S::Shl(..) => BinOp::Shl,
                    S::LShr(..) => BinOp::LShr,
                    _ => BinOp::AShr,
                };
                if matches!(o, BinOp::FAdd | BinOp::FSub | BinOp::FMul) {
                    let va = self.vals.get(&a.id).copied();
                    let vb = self.vals.get(&b.id).copied();
                    match (va, vb) {
                        (
                            Some(Val::Mat { cols: ac, rows: ar, data: ad }),
                            Some(Val::Mat { cols: bc, rows: br, data: bd }),
                        ) if ac == bc && ar == br => {
                            let sc = self.out.ty(ad[0]).scalar();
                            let col_ty = Ty::V(sc, ar);
                            let mut data = [ValueId(0); 4];
                            for i in 0..usize::from(ac) {
                                data[i] = self.map_float_n(r, col_ty, &[ad[i], bd[i]], &bin(o));
                            }
                            return self.finish_inst(r, inst, Val::Mat { cols: ac, rows: ar, data });
                        }
                        (Some(Val::Mat { cols, rows, data }), _)
                        | (_, Some(Val::Mat { cols, rows, data })) => {
                            let s = if matches!(va, Some(Val::Mat { .. })) {
                                self.val(b)?
                            } else {
                                self.val(a)?
                            };
                            let sc = self.out.ty(data[0]).scalar();
                            let col_ty = Ty::V(sc, rows);
                            let mut out_data = [ValueId(0); 4];
                            for i in 0..usize::from(cols) {
                                out_data[i] = self.map_float_n(r, col_ty, &[data[i], s], &bin(o));
                            }
                            return self.finish_inst(r, inst, Val::Mat { cols, rows, data: out_data });
                        }
                        _ => {}
                    }
                }
                let (a, b) = (self.val(a)?, self.val(b)?);
                if matches!(o, BinOp::And | BinOp::Or | BinOp::Xor)
                    && self.out.ty(a) == Ty::BOOL && self.out.ty(b) == Ty::BOOL
                {
                    // LogicalAnd/Or arrive as a bit op on bools (then `!= 0`):
                    // combine the masks, then widen.
                    let m = self.emit(r, Ty::BOOL, Op::Bin(o, a, b));
                    Val::V(self.as_data(r, m))
                } else if matches!(o, BinOp::FAdd | BinOp::FSub | BinOp::FMul | BinOp::FDiv | BinOp::FMin | BinOp::FMax) {
                    Val::V(self.map_float_n(r, rt()?, &[a, b], &bin(o)))
                } else {
                    Val::V(self.map_n(r, rt()?, &[a, b], &bin(o)))
                }
            }
            S::FRem(a, b) => {
                let (a, b) = (self.val(a)?, self.val(b)?);
                let t = rt()?;
                let mut parts = vec![];
                for i in 0..t.comps() {
                    let (mut x, mut y) = (self.comp(r, a, i), self.comp(r, b, i));
                    if t.scalar() == Scalar::F16 {
                        x = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, x));
                        y = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, y));
                    }
                    let q = self.emit(r, Ty::F32, Op::Bin(BinOp::FDiv, x, y));
                    let tr = self.emit(r, Ty::F32, Op::Un(UnOp::FTrunc, q));
                    let p = self.emit(r, Ty::F32, Op::Bin(BinOp::FMul, tr, y));
                    let rem32 = self.emit(r, Ty::F32, Op::Bin(BinOp::FSub, x, p));
                    parts.push(if t.scalar() == Scalar::F16 {
                        self.emit(r, Ty::F16, Op::Conv(ConvOp::F32ToF16, rem32))
                    } else {
                        rem32
                    });
                }
                Val::V(if parts.len() == 1 { parts[0] } else { self.emit(r, t, Op::Construct(parts)) })
            }
            S::MatrixTimesVector { matrix, vector } => {
                let (mat_cols, rows, cols_vec): (u8, usize, Vec<ValueId>) =
                    if let Some(Val::Mat { cols, rows, data }) = self.vals.get(&matrix.id).copied() {
                        (cols, usize::from(rows), data[..usize::from(cols)].to_vec())
                    } else {
                        let shape = matrix.ty.matrix_shape().or_else(|| match &matrix.ty {
                            spv::Type::Pointer(_, inner) => inner.matrix_shape(),
                            _ => None,
                        });
                        let (cols, rows, elem) = shape.ok_or_else(|| {
                            BuildError::Malformed("MatrixTimesVector operand is not a matrix".into())
                        })?;
                        let sc = if elem == spv::VecElement::F16 { Scalar::F16 } else { Scalar::F32 };
                        let (s, o) = self.ptr(matrix)?;
                        let Val::Mat { cols: lc, rows: lr, data } =
                            self.load_matrix_cols(r, s, o, cols, rows, sc)
                        else {
                            unreachable!()
                        };
                        (lc, usize::from(lr), data[..usize::from(lc)].to_vec())
                    };
                let _ = mat_cols;
                let sc = self.out.ty(cols_vec[0]).scalar();
                let is_f16 = sc == Scalar::F16;
                let v = self.val(vector)?;
                let mut acc = Vec::with_capacity(rows);
                let c0 = cols_vec[0];
                let mut v0 = self.comp(r, v, 0);
                if is_f16 {
                    v0 = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, v0));
                }
                for row in 0..rows {
                    let mut m0r = self.comp(r, c0, row);
                    if is_f16 {
                        m0r = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, m0r));
                    }
                    acc.push(self.emit(r, Ty::F32, Op::Bin(BinOp::FMul, m0r, v0)));
                }
                for (col_idx, &col_val) in cols_vec.iter().enumerate().skip(1) {
                    let mut vc = self.comp(r, v, col_idx);
                    if is_f16 {
                        vc = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, vc));
                    }
                    for row in 0..rows {
                        let mut mcr = self.comp(r, col_val, row);
                        if is_f16 {
                            mcr = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, mcr));
                        }
                        acc[row] = self.emit(r, Ty::F32, Op::Fma(mcr, vc, acc[row]));
                    }
                }
                if is_f16 {
                    for a in &mut acc {
                        *a = self.emit(r, Ty::F16, Op::Conv(ConvOp::F32ToF16, *a));
                    }
                }
                Val::V(self.emit(r, Ty::V(sc, rows as u8), Op::Construct(acc)))
            }
            S::Transpose(matrix) => {
                let mat_val = self.vals.get(&matrix.id).copied();
                match mat_val {
                    Some(Val::Mat { cols, rows, data }) => {
                        let sc = self.out.ty(data[0]).scalar();
                        let col_count = usize::from(cols);
                        let row_count = usize::from(rows);
                        let mut out_data = [ValueId(0); 4];
                        for (row, dst) in out_data.iter_mut().take(row_count).enumerate() {
                            let elems: Vec<ValueId> = (0..col_count)
                                .map(|col| self.comp(r, data[col], row))
                                .collect();
                            *dst = self.emit(r, Ty::V(sc, cols), Op::Construct(elems));
                        }
                        Val::Mat { cols: rows, rows: cols, data: out_data }
                    }
                    _ => return malformed("Transpose operand must be a matrix value"),
                }
            }
            S::SMod(a, b) => {
                // Floored remainder (sign of the divisor): the truncated
                // remainder, plus the divisor when it is non-zero and its
                // sign differs from the divisor's.
                let (a, b) = (self.val(a)?, self.val(b)?);
                let t = rt()?;
                let st = Ty::S(t.scalar());
                let z = if st == Ty::I64 { self.konst64(0) } else { self.konst(0, st) };
                let mut parts = vec![];
                for i in 0..t.comps() {
                    let (x, y) = (self.comp(r, a, i), self.comp(r, b, i));
                    let rem = self.emit(r, st, Op::Bin(BinOp::SRem, x, y));
                    let sx = self.emit(r, st, Op::Bin(BinOp::Xor, rem, y));
                    let neg = self.emit(r, Ty::BOOL, Op::Cmp(CmpOp::SLt, sx, z));
                    let nz = self.emit(r, Ty::BOOL, Op::Cmp(CmpOp::INe, rem, z));
                    let fix = self.emit(r, Ty::BOOL, Op::Bin(BinOp::And, neg, nz));
                    let adj = self.emit(r, st, Op::Bin(BinOp::IAdd, rem, y));
                    parts.push(self.emit(r, st, Op::Select(fix, adj, rem)));
                }
                Val::V(if parts.len() == 1 { parts[0] } else { self.emit(r, t, Op::Construct(parts)) })
            }
            S::INeg(a) | S::FNeg(a) | S::FAbs(a) | S::FSqrt(a) | S::FFloor(a) | S::FCeil(a) | S::FTrunc(a)
            | S::BitNot(a) | S::Clz(a) | S::Rbit(a) => {
                let o = match &inst.op {
                    S::INeg(_) => UnOp::INeg,
                    S::FNeg(_) => UnOp::FNeg,
                    S::FAbs(_) => UnOp::FAbs,
                    S::FSqrt(_) => UnOp::FSqrt,
                    S::FFloor(_) => UnOp::FFloor,
                    S::FCeil(_) => UnOp::FCeil,
                    S::FTrunc(_) => UnOp::FTrunc,
                    S::BitNot(_) => UnOp::Not,
                    S::Clz(_) => UnOp::Clz,
                    _ => UnOp::BitReverse,
                };
                let a = self.val(a)?;
                if matches!(o, UnOp::FNeg | UnOp::FAbs | UnOp::FSqrt | UnOp::FFloor | UnOp::FCeil | UnOp::FTrunc) {
                    Val::V(self.map_float_n(r, rt()?, &[a], &un(o)))
                } else {
                    Val::V(self.map_n(r, rt()?, &[a], &un(o)))
                }
            }
            S::Fma(a, b, c) => {
                let (a, b, c) = (self.val(a)?, self.val(b)?, self.val(c)?);
                Val::V(self.map_float_n(r, rt()?, &[a, b, c], &|x| Op::Fma(x[0], x[1], x[2])))
            }
            S::IEq(a, b) | S::INe(a, b) | S::ULt(a, b) | S::ULe(a, b) | S::UGt(a, b) | S::UGe(a, b)
            | S::SLt(a, b) | S::SLe(a, b) | S::SGt(a, b) | S::SGe(a, b)
            | S::FOrdEq(a, b) | S::FOrdNe(a, b) | S::FOrdLt(a, b) | S::FOrdLe(a, b) | S::FOrdGt(a, b) | S::FOrdGe(a, b)
            | S::FUnordEq(a, b) | S::FUnordNe(a, b) | S::FUnordLt(a, b) | S::FUnordLe(a, b) | S::FUnordGt(a, b) | S::FUnordGe(a, b) => {
                let (o, swap) = match &inst.op {
                    S::IEq(..) => (CmpOp::IEq, false),
                    S::INe(..) => (CmpOp::INe, false),
                    S::ULt(..) => (CmpOp::ULt, false),
                    S::ULe(..) => (CmpOp::ULe, false),
                    S::UGt(..) => (CmpOp::ULt, true),
                    S::UGe(..) => (CmpOp::ULe, true),
                    S::SLt(..) => (CmpOp::SLt, false),
                    S::SLe(..) => (CmpOp::SLe, false),
                    S::SGt(..) => (CmpOp::SLt, true),
                    S::SGe(..) => (CmpOp::SLe, true),
                    S::FOrdEq(..) => (CmpOp::FOEq, false),
                    S::FOrdNe(..) => (CmpOp::FONe, false),
                    S::FOrdLt(..) => (CmpOp::FOLt, false),
                    S::FOrdLe(..) => (CmpOp::FOLe, false),
                    S::FOrdGt(..) => (CmpOp::FOLt, true),
                    S::FOrdGe(..) => (CmpOp::FOLe, true),
                    S::FUnordEq(..) => (CmpOp::FUEq, false),
                    S::FUnordNe(..) => (CmpOp::FUNe, false),
                    S::FUnordLt(..) => (CmpOp::FULt, false),
                    S::FUnordLe(..) => (CmpOp::FULe, false),
                    S::FUnordGt(..) => (CmpOp::FULt, true),
                    _ => (CmpOp::FULe, true),
                };
                let (a, b) = (self.val(a)?, self.val(b)?);
                // The frontend lowers LogicalNot(b) to IEqual(b, 0): compare
                // a bool operand as its 0/1 integer.
                let (a, b) = (self.as_data(r, a), self.as_data(r, b));
                let is_f16 = self.out.ty(a).scalar() == Scalar::F16;
                let t = rt()?;
                let mut parts = vec![];
                for i in 0..t.comps() {
                    let (mut ai, mut bi) = (self.comp(r, a, i), self.comp(r, b, i));
                    if is_f16 {
                        ai = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, ai));
                        bi = self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, bi));
                    }
                    let ci = self.emit(r, Ty::BOOL, cmp(o, swap)(&[ai, bi]));
                    let out_i = if t.scalar() == Scalar::Bool {
                        ci
                    } else {
                        // The frontend's own expansions (sign, step, …) type
                        // some comparisons as 0/1 integers.
                        let x = self.emit(r, Ty::I32, Op::Conv(ConvOp::BoolToI, ci));
                        match t.scalar() {
                            Scalar::F32 => self.emit(r, Ty::F32, Op::Conv(ConvOp::UToF, x)),
                            Scalar::F16 => {
                                let f = self.emit(r, Ty::F32, Op::Conv(ConvOp::UToF, x));
                                self.emit(r, Ty::F16, Op::Conv(ConvOp::F32ToF16, f))
                            }
                            _ => x,
                        }
                    };
                    parts.push(out_i);
                }
                Val::V(if parts.len() == 1 { parts[0] } else { self.emit(r, t, Op::Construct(parts)) })
            }
            S::Select { cond, t_val, f_val } => {
                let (c, t, f) = (self.val(cond)?, self.val(t_val)?, self.val(f_val)?);
                let res = rt()?;
                let cond_as_bool = |me: &mut Self, r: &mut Region, cv: ValueId| -> ValueId {
                    if me.out.ty(cv) == Ty::BOOL {
                        cv
                    } else {
                        let z = me.konst(0, Ty::I32);
                        me.emit(r, Ty::BOOL, Op::Cmp(CmpOp::INe, cv, z))
                    }
                };
                if res.comps() == 1 {
                    let cb = cond_as_bool(self, r, c);
                    let ts = self.coerce_vec_elem(r, t, res.scalar());
                    let fs = self.coerce_vec_elem(r, f, res.scalar());
                    let sel = self.emit(r, res, Op::Select(cb, ts, fs));
                    if matches!(
                        inst.result.as_ref().map(|v| &v.ty),
                        Some(spv::Type::Pointer(spv::StorageClass::PhysicalStorageBuffer, _))
                    ) {
                        Val::Ptr(Space::PhysicalGlobal, sel)
                    } else {
                        Val::V(sel)
                    }
                } else {
                    let mut parts = vec![];
                    let scalar_cond = self.out.ty(c).comps() == 1;
                    for i in 0..res.comps() {
                        let ci = if scalar_cond { c } else { self.comp(r, c, i) };
                        let cb = cond_as_bool(self, r, ci);
                        let ti_raw = self.comp(r, t, i);
                        let fi_raw = self.comp(r, f, i);
                        let ti = self.coerce_vec_elem(r, ti_raw, res.scalar());
                        let fi = self.coerce_vec_elem(r, fi_raw, res.scalar());
                        parts.push(self.emit(r, Ty::S(res.scalar()), Op::Select(cb, ti, fi)));
                    }
                    Val::V(self.emit(r, res, Op::Construct(parts)))
                }
            }
            S::ConvertSToF(a) | S::ConvertUToF(a) | S::ConvertFToS(a) | S::ConvertFToU(a) => {
                let signed = matches!(&inst.op, S::ConvertSToF(_) | S::ConvertFToS(_));
                let to_float = matches!(&inst.op, S::ConvertSToF(_) | S::ConvertUToF(_));
                let a = self.val(a)?;
                let src_ty = self.out.ty(a);
                let dst_ty = rt()?;
                let mut parts = Vec::with_capacity(dst_ty.comps());
                for i in 0..dst_ty.comps() {
                    let c = self.comp(r, a, i);
                    let out_c = if to_float {
                        let f32_v = match src_ty.scalar() {
                            Scalar::Bool => {
                                let i32_v = self.emit(r, Ty::I32, Op::Conv(ConvOp::BoolToI, c));
                                self.emit(
                                    r,
                                    Ty::F32,
                                    Op::Conv(if signed { ConvOp::SToF } else { ConvOp::UToF }, i32_v),
                                )
                            }
                            Scalar::I8 | Scalar::I16 => {
                                let ext = if signed { ConvOp::SExt } else { ConvOp::ZExt };
                                let i32_v = self.emit(r, Ty::I32, Op::Conv(ext, c));
                                self.emit(
                                    r,
                                    Ty::F32,
                                    Op::Conv(if signed { ConvOp::SToF } else { ConvOp::UToF }, i32_v),
                                )
                            }
                            Scalar::I32 => self.emit(
                                r,
                                Ty::F32,
                                Op::Conv(if signed { ConvOp::SToF } else { ConvOp::UToF }, c),
                            ),
                            Scalar::I64 => {
                                let (is_neg, abs_c) = if signed {
                                    let z64 = self.konst64(0);
                                    let is_neg = self.emit(r, Ty::BOOL, Op::Cmp(CmpOp::SLt, c, z64));
                                    let neg_c = self.emit(r, Ty::I64, Op::Un(UnOp::INeg, c));
                                    let abs_c = self.emit(r, Ty::I64, Op::Select(is_neg, neg_c, c));
                                    (Some(is_neg), abs_c)
                                } else {
                                    (None, c)
                                };
                                let lo = self.emit(r, Ty::I32, Op::Conv(ConvOp::I64ToI32, abs_c));
                                let sh32 = self.konst(32, Ty::I32);
                                let hi_64 = self.emit(r, Ty::I64, Op::Bin(BinOp::LShr, abs_c, sh32));
                                let hi = self.emit(r, Ty::I32, Op::Conv(ConvOp::I64ToI32, hi_64));
                                let hi_f = self.emit(r, Ty::F32, Op::Conv(ConvOp::UToF, hi));
                                let lo_f = self.emit(r, Ty::F32, Op::Conv(ConvOp::UToF, lo));
                                let scale = self.konst(4294967296.0_f32.to_bits(), Ty::F32);
                                let hi_scaled = self.emit(r, Ty::F32, Op::Bin(BinOp::FMul, hi_f, scale));
                                let mag = self.emit(r, Ty::F32, Op::Bin(BinOp::FAdd, hi_scaled, lo_f));
                                if let Some(is_neg) = is_neg {
                                    let neg_f = self.emit(r, Ty::F32, Op::Un(UnOp::FNeg, mag));
                                    self.emit(r, Ty::F32, Op::Select(is_neg, neg_f, mag))
                                } else {
                                    mag
                                }
                            }
                            Scalar::F16 | Scalar::F32 => {
                                return unsup(format!("int-to-float from {src_ty}"));
                            }
                        };
                        if dst_ty.scalar() == Scalar::F16 {
                            self.emit(r, Ty::F16, Op::Conv(ConvOp::F32ToF16, f32_v))
                        } else {
                            f32_v
                        }
                    } else if dst_ty.scalar() == Scalar::I64 {
                        let f32_v = match src_ty.scalar() {
                            Scalar::F16 => self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, c)),
                            Scalar::F32 => c,
                            _ => return unsup(format!("float-to-int from {src_ty}")),
                        };
                        let z0 = self.konst(0.0f32.to_bits(), Ty::F32);
                        let is_neg = if signed {
                            Some(self.emit(r, Ty::BOOL, Op::Cmp(CmpOp::FOLt, f32_v, z0)))
                        } else {
                            None
                        };
                        let mag = if signed {
                            self.emit(r, Ty::F32, Op::Un(UnOp::FAbs, f32_v))
                        } else {
                            f32_v
                        };
                        let inv2p32 = self.konst((2.0f32.powi(-32)).to_bits(), Ty::F32);
                        let p2p32 = self.konst((2.0f32.powi(32)).to_bits(), Ty::F32);
                        let scaled = self.emit(r, Ty::F32, Op::Bin(BinOp::FMul, mag, inv2p32));
                        let hi_f = self.emit(r, Ty::F32, Op::Un(UnOp::FFloor, scaled));
                        let hi = self.emit(r, Ty::I32, Op::Conv(ConvOp::FToU, hi_f));
                        let hi_as_f = self.emit(r, Ty::F32, Op::Conv(ConvOp::UToF, hi));
                        let hi_mul = self.emit(r, Ty::F32, Op::Bin(BinOp::FMul, hi_as_f, p2p32));
                        let lo_f = self.emit(r, Ty::F32, Op::Bin(BinOp::FSub, mag, hi_mul));
                        let lo = self.emit(r, Ty::I32, Op::Conv(ConvOp::FToU, lo_f));
                        let hi64 = self.emit(r, Ty::I64, Op::Conv(ConvOp::ZExt, hi));
                        let lo64 = self.emit(r, Ty::I64, Op::Conv(ConvOp::ZExt, lo));
                        let sh32 = self.konst64(32);
                        let hi_sh = self.emit(r, Ty::I64, Op::Bin(BinOp::Shl, hi64, sh32));
                        let u64_v = self.emit(r, Ty::I64, Op::Bin(BinOp::Or, hi_sh, lo64));
                        if let Some(neg_cond) = is_neg {
                            let neg = self.emit(r, Ty::I64, Op::Un(UnOp::INeg, u64_v));
                            self.emit(r, Ty::I64, Op::Select(neg_cond, neg, u64_v))
                        } else {
                            u64_v
                        }
                    } else {
                        let f32_v = match src_ty.scalar() {
                            Scalar::F16 => self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, c)),
                            Scalar::F32 => c,
                            _ => return unsup(format!("float-to-int from {src_ty}")),
                        };
                        let i32_v = self.emit(
                            r,
                            Ty::I32,
                            Op::Conv(if signed { ConvOp::FToS } else { ConvOp::FToU }, f32_v),
                        );
                        match dst_ty.scalar() {
                            Scalar::I8 | Scalar::I16 => {
                                self.emit(r, Ty::S(dst_ty.scalar()), Op::Conv(ConvOp::Trunc, i32_v))
                            }
                            Scalar::I32 => i32_v,
                            _ => return unsup(format!("float-to-int to {dst_ty}")),
                        }
                    };
                    parts.push(out_c);
                }
                Val::V(if parts.len() == 1 {
                    parts[0]
                } else {
                    self.emit(r, dst_ty, Op::Construct(parts))
                })
            }
            S::SConvert(a, k) | S::UConvert(a, k) => {
                let x = self.val(a)?;
                let src_ty = self.out.ty(x);
                let dst_ty = rt()?;
                let signed = matches!(&inst.op, S::SConvert(..));
                if src_ty == dst_ty {
                    Val::V(x)
                } else {
                    let src_s = src_ty.scalar();
                    let dst_s = dst_ty.scalar();
                    if src_ty.comps() != dst_ty.comps()
                        || !matches!(src_s, Scalar::I8 | Scalar::I16 | Scalar::I32 | Scalar::I64)
                        || !matches!(dst_s, Scalar::I8 | Scalar::I16 | Scalar::I32 | Scalar::I64)
                    {
                        return unsup(format!("integer conversion {src_ty} -> {dst_ty} ({k:?})"));
                    }
                    let mut parts = Vec::with_capacity(dst_ty.comps());
                    for i in 0..dst_ty.comps() {
                        let c = self.comp(r, x, i);
                        let converted = if src_s == dst_s {
                            c
                        } else if src_s == Scalar::I32 && dst_s == Scalar::I64 {
                            let op = if signed { ConvOp::I32ToI64S } else { ConvOp::I32ToI64U };
                            self.emit(r, Ty::I64, Op::Conv(op, c))
                        } else if src_s == Scalar::I64 && dst_s == Scalar::I32 {
                            self.emit(r, Ty::I32, Op::Conv(ConvOp::I64ToI32, c))
                        } else if src_s.bytes() < dst_s.bytes() {
                            let ext = if signed { ConvOp::SExt } else { ConvOp::ZExt };
                            if dst_s == Scalar::I64 {
                                let w32 = self.emit(r, Ty::I32, Op::Conv(ext, c));
                                let op64 = if signed { ConvOp::I32ToI64S } else { ConvOp::I32ToI64U };
                                self.emit(r, Ty::I64, Op::Conv(op64, w32))
                            } else {
                                self.emit(r, Ty::S(dst_s), Op::Conv(ext, c))
                            }
                        } else if src_s == Scalar::I64 {
                            let w32 = self.emit(r, Ty::I32, Op::Conv(ConvOp::I64ToI32, c));
                            self.emit(r, Ty::S(dst_s), Op::Conv(ConvOp::Trunc, w32))
                        } else {
                            self.emit(r, Ty::S(dst_s), Op::Conv(ConvOp::Trunc, c))
                        };
                        parts.push(converted);
                    }
                    Val::V(if parts.len() == 1 {
                        parts[0]
                    } else {
                        self.emit(r, dst_ty, Op::Construct(parts))
                    })
                }
            }
            S::FConvert(a, k) => {
                let x = self.val(a)?;
                let src_ty = self.out.ty(x);
                let dst_ty = rt()?;
                if src_ty == dst_ty {
                    Val::V(x)
                } else if src_ty.comps() == dst_ty.comps()
                    && matches!(
                        (src_ty.scalar(), dst_ty.scalar()),
                        (Scalar::F16, Scalar::F32) | (Scalar::F32, Scalar::F16)
                    )
                {
                    let conv = if src_ty.scalar() == Scalar::F16 {
                        ConvOp::F16ToF32
                    } else {
                        ConvOp::F32ToF16
                    };
                    if src_ty.comps() == 1 {
                        Val::V(self.emit(r, dst_ty, Op::Conv(conv, x)))
                    } else {
                        let dst_scalar = Ty::S(dst_ty.scalar());
                        let parts: Vec<ValueId> = (0..src_ty.comps())
                            .map(|i| {
                                let c = self.comp(r, x, i);
                                self.emit(r, dst_scalar, Op::Conv(conv, c))
                            })
                            .collect();
                        Val::V(self.emit(r, dst_ty, Op::Construct(parts)))
                    }
                } else {
                    return unsup(format!("float conversion {src_ty} -> {dst_ty} ({k:?})"));
                }
            }
            S::Bitcast(a, _) => {
                let a = self.val(a)?;
                let t = rt()?;
                let bc = if self.out.ty(a) == t { a } else { self.emit(r, t, Op::Bitcast(a)) };
                if matches!(
                    inst.result.as_ref().map(|v| &v.ty),
                    Some(spv::Type::Pointer(spv::StorageClass::PhysicalStorageBuffer, _))
                ) {
                    Val::Ptr(Space::PhysicalGlobal, bc)
                } else {
                    Val::V(bc)
                }
            }
            S::ConvertUToPtr(a) => {
                let addr = self.val(a)?;
                let a64 = if self.out.ty(addr) == Ty::I64 {
                    addr
                } else {
                    self.emit(r, Ty::I64, Op::Bitcast(addr))
                };
                Val::Ptr(Space::PhysicalGlobal, a64)
            }
            S::ConvertPtrToU(p) => {
                let (_, addr) = self.ptr(p)?;
                let t = rt()?;
                if self.out.ty(addr) == t {
                    Val::V(addr)
                } else {
                    Val::V(self.emit(r, t, Op::Bitcast(addr)))
                }
            }
            S::VectorExtract { vector, index } => {
                match self.vals.get(&vector.id).copied() {
                    Some(Val::Mat { cols, data, .. }) => {
                        if (*index as usize) >= usize::from(cols) {
                            return Err(BuildError::Malformed("Matrix column index out of range".into()));
                        }
                        Val::V(data[*index as usize])
                    }
                    _ => {
                        let v = self.val(vector)?;
                        Val::V(self.comp(r, v, *index as usize))
                    }
                }
            }
            S::VectorInsert { vector, scalar, index } => {
                let (v, s) = (self.val(vector)?, self.val(scalar)?);
                let t = rt()?;
                let parts: Vec<ValueId> = (0..t.comps())
                    .map(|i| {
                        let elem = if i == *index as usize { s } else { self.comp(r, v, i) };
                        self.coerce_vec_elem(r, elem, t.scalar())
                    })
                    .collect();
                Val::V(self.emit(r, t, Op::Construct(parts)))
            }
            S::VectorShuffle { src1, src2, components } => {
                let (a, b) = (self.val(src1)?, self.val(src2)?);
                let na = self.out.ty(a).comps();
                let t = rt()?;
                let mut parts = vec![];
                for &c in components {
                    let c = c as usize;
                    let elem = if c < na { self.comp(r, a, c) } else { self.comp(r, b, c - na) };
                    parts.push(self.coerce_vec_elem(r, elem, t.scalar()));
                }
                Val::V(if parts.len() == 1 { parts[0] } else { self.emit(r, t, Op::Construct(parts)) })
            }
            S::Dot(a, b) => {
                let (a, b) = (self.val(a)?, self.val(b)?);
                let n = self.out.ty(a).comps();
                let mut acc = None;
                for i in 0..n {
                    let (x, y) = (self.comp(r, a, i), self.comp(r, b, i));
                    let p = self.emit(r, Ty::F32, Op::Bin(BinOp::FMul, x, y));
                    acc = Some(match acc {
                        None => p,
                        Some(s) => self.emit(r, Ty::F32, Op::Bin(BinOp::FAdd, s, p)),
                    });
                }
                Val::V(acc.unwrap())
            }
            S::IntDot { kind, a, b, acc, packed } => {
                let a = self.val(a)?;
                let b = self.val(b)?;
                let acc = match acc {
                    Some(c) => Some(self.val(c)?),
                    None => None,
                };
                let kind = match kind {
                    spv::IntDotKind::Signed => IntDotKind::Signed,
                    spv::IntDotKind::Unsigned => IntDotKind::Unsigned,
                    spv::IntDotKind::SignedUnsigned => IntDotKind::SignedUnsigned,
                };
                Val::V(self.emit(r, rt()?, Op::IntDot { kind, a, b, acc, packed: *packed }))
            }
            S::LoadBuiltin(k) => {
                let (b, t) = match k {
                    spv::BuiltinKind::GlobalInvocationId => (Builtin::GlobalId, Ty::V(Scalar::I32, 3)),
                    spv::BuiltinKind::LocalInvocationId => (Builtin::LocalId, Ty::V(Scalar::I32, 3)),
                    spv::BuiltinKind::WorkgroupId => (Builtin::WorkgroupId, Ty::V(Scalar::I32, 3)),
                    spv::BuiltinKind::NumWorkgroups => (Builtin::NumWorkgroups, Ty::V(Scalar::I32, 3)),
                    spv::BuiltinKind::LocalInvocationIndex => (Builtin::LocalIndex, Ty::I32),
                    spv::BuiltinKind::SubgroupSize => (Builtin::SubgroupSize, Ty::I32),
                    spv::BuiltinKind::SubgroupLocalInvocationId => (Builtin::SubgroupLocalId, Ty::I32),
                    spv::BuiltinKind::SubgroupId => (Builtin::SubgroupId, Ty::I32),
                    spv::BuiltinKind::NumSubgroups => (Builtin::NumSubgroups, Ty::I32),
                    spv::BuiltinKind::SubgroupEqMask
                    | spv::BuiltinKind::SubgroupGeMask
                    | spv::BuiltinKind::SubgroupGtMask
                    | spv::BuiltinKind::SubgroupLeMask
                    | spv::BuiltinKind::SubgroupLtMask => {
                        return unsup("Subgroup*Mask should be lowered in spv-frontend");
                    }
                    spv::BuiltinKind::VertexIndex => (Builtin::VertexIndex, Ty::I32),
                    spv::BuiltinKind::InstanceIndex => (Builtin::InstanceIndex, Ty::I32),
                    spv::BuiltinKind::BaseVertex => (Builtin::BaseVertex, Ty::I32),
                    spv::BuiltinKind::BaseInstance => (Builtin::BaseInstance, Ty::I32),
                    spv::BuiltinKind::DrawIndex => (Builtin::DrawIndex, Ty::I32),
                    spv::BuiltinKind::FragCoord => (Builtin::FragCoord, Ty::V(Scalar::F32, 4)),
                    spv::BuiltinKind::HelperInvocation => (Builtin::HelperInvocation, Ty::BOOL),
                    spv::BuiltinKind::FrontFacing => (Builtin::FrontFacing, Ty::I32),
                    spv::BuiltinKind::PrimitiveId => (Builtin::PrimitiveId, Ty::I32),
                    spv::BuiltinKind::ViewIndex => {
                        if !matches!(self.out.stage, Stage::Vertex | Stage::Fragment) {
                            return unsup(format!("ViewIndex in {:?} stage", self.out.stage));
                        }
                        (Builtin::ViewIndex, Ty::I32)
                    }
                    spv::BuiltinKind::LaunchId => (Builtin::LaunchId, Ty::V(Scalar::I32, 3)),
                    spv::BuiltinKind::LaunchSize => (Builtin::LaunchSize, Ty::V(Scalar::I32, 3)),
                    spv::BuiltinKind::WorldRayOrigin => (Builtin::WorldRayOrigin, Ty::V(Scalar::F32, 3)),
                    spv::BuiltinKind::WorldRayDirection => (Builtin::WorldRayDirection, Ty::V(Scalar::F32, 3)),
                    spv::BuiltinKind::ObjectRayOrigin => (Builtin::ObjectRayOrigin, Ty::V(Scalar::F32, 3)),
                    spv::BuiltinKind::ObjectRayDirection => (Builtin::ObjectRayDirection, Ty::V(Scalar::F32, 3)),
                    spv::BuiltinKind::RayTmin => (Builtin::RayTmin, Ty::F32),
                    spv::BuiltinKind::RayTmax => (Builtin::RayTmax, Ty::F32),
                    spv::BuiltinKind::InstanceCustomIndex => (Builtin::InstanceCustomIndex, Ty::I32),
                    spv::BuiltinKind::InstanceId => (Builtin::InstanceId, Ty::I32),
                    spv::BuiltinKind::HitKind => (Builtin::HitKind, Ty::I32),
                    spv::BuiltinKind::IncomingRayFlags => (Builtin::IncomingRayFlags, Ty::I32),
                    spv::BuiltinKind::CullMask => (Builtin::CullMask, Ty::I32),
                    spv::BuiltinKind::RayGeometryIndex => (Builtin::RayGeometryIndex, Ty::I32),
                    spv::BuiltinKind::ObjectToWorld | spv::BuiltinKind::WorldToObject => {
                        let is_obj_to_world = matches!(k, spv::BuiltinKind::ObjectToWorld);
                        let col_ty = Ty::V(Scalar::F32, 3);
                        let mut cols = [ValueId(0); 4];
                        for (c, dst) in cols.iter_mut().enumerate() {
                            let b = if is_obj_to_world {
                                Builtin::ObjectToWorldCol(c as u8)
                            } else {
                                Builtin::WorldToObjectCol(c as u8)
                            };
                            *dst = self.emit(r, col_ty, Op::Builtin(b));
                        }
                        let val = if matches!(&inst.result, Some(spv::Value { ty: spv::Type::Mat3x4(_), .. })) {
                            let mut rows = [ValueId(0); 4];
                            let row_ty = Ty::V(Scalar::F32, 4);
                            for (row_idx, row_dst) in rows.iter_mut().take(3).enumerate() {
                                let mut comps = Vec::with_capacity(4);
                                for &col_v in &cols {
                                    comps.push(self.comp(r, col_v, row_idx));
                                }
                                *row_dst = self.emit(r, row_ty, Op::Construct(comps));
                            }
                            Val::Mat { cols: 3, rows: 4, data: rows }
                        } else {
                            Val::Mat { cols: 4, rows: 3, data: cols }
                        };
                        return self.finish_inst(r, inst, val);
                    }
                    other => return unsup(format!("builtin {other:?}")),
                };
                Val::V(self.emit(r, t, Op::Builtin(b)))
            }
            S::AccessChain { base, byte_offset } => {
                let is_push = matches!(&inst.result, Some(spv::Value { ty: spv::Type::Pointer(spv::StorageClass::PushConstant, _), .. }));
                if is_push && !self.vals.contains_key(&base.id) {
                    let z = self.konst(0, Ty::I32);
                    self.vals.insert(base.id, Val::Ptr(Space::Push, z));
                }
                if let Some(Val::Block) = self.vals.get(&base.id).copied().or_else(|| self.lone_output(base)) {
                    let (s, o) = self.block_member(*byte_offset)?;
                    self.vals.insert(inst.result.as_ref().unwrap().id, Val::Ptr(s, o));
                    return Ok(());
                }
                if let Some(Val::InputMat { base_input, cols, col_bytes, .. }) =
                    self.vals.get(&base.id).copied()
                {
                    let col = *byte_offset / col_bytes;
                    let rem = *byte_offset % col_bytes;
                    if col >= u32::from(cols) {
                        return malformed("InputMat column index out of range");
                    }
                    Val::Ptr(Space::Input(base_input + col), self.konst(rem, Ty::I32))
                } else {
                    let (s, o) = self.ptr(base)?;
                    if *byte_offset == 0 {
                        Val::Ptr(s, o)
                    } else if s == Space::PhysicalGlobal {
                        let k = self.konst64(u64::from(*byte_offset));
                        Val::Ptr(s, self.emit(r, Ty::I64, Op::Bin(BinOp::IAdd, o, k)))
                    } else {
                        let k = self.konst(*byte_offset, Ty::I32);
                        Val::Ptr(s, self.emit(r, Ty::I32, Op::Bin(BinOp::IAdd, o, k)))
                    }
                }
            }
            S::PtrOffsetDynamic { base, index, stride } => {
                let (s, o) = self.ptr(base)?;
                let i = self.val(index)?;
                if s == Space::PhysicalGlobal {
                    let i64 = if self.out.ty(i) == Ty::I64 {
                        i
                    } else if matches!(index.ty, spv::Type::I32 | spv::Type::I16 | spv::Type::I8) {
                        self.emit(r, Ty::I64, Op::Conv(ConvOp::SExt, i))
                    } else {
                        self.emit(r, Ty::I64, Op::Conv(ConvOp::ZExt, i))
                    };
                    let k = self.konst64(u64::from(*stride));
                    let m = self.emit(r, Ty::I64, Op::Bin(BinOp::IMul, i64, k));
                    Val::Ptr(s, self.emit(r, Ty::I64, Op::Bin(BinOp::IAdd, o, m)))
                } else {
                    let k = self.konst(*stride, Ty::I32);
                    let m = self.emit(r, Ty::I32, Op::Bin(BinOp::IMul, i, k));
                    Val::Ptr(s, self.emit(r, Ty::I32, Op::Bin(BinOp::IAdd, o, m)))
                }
            }
            S::ArrayLength { base, member_offset, array_stride } => {
                if *array_stride == 0 {
                    return malformed("ArrayLength stride must be non-zero");
                }
                let (Space::Buffer { set, binding }, o) = self.ptr(base)? else {
                    return malformed("ArrayLength base must be a StorageBuffer pointer");
                };
                let ptr_off = self
                    .consts
                    .iter()
                    .find_map(|(&(bits, ty), &vid)| (vid == o && ty == Ty::I32).then_some(bits))
                    .ok_or_else(|| {
                        BuildError::Unsupported("ArrayLength with dynamic base offset".into())
                    })?;
                let total_member_offset = member_offset
                    .checked_add(ptr_off)
                    .ok_or_else(|| BuildError::Malformed("ArrayLength offset overflow".into()))?;
                Val::V(self.emit(
                    r,
                    Ty::I32,
                    Op::ArrayLength {
                        set,
                        binding,
                        member_offset: total_member_offset,
                        array_stride: *array_stride,
                    },
                ))
            }
            S::LocalAlloc { bytes, .. } => {
                if matches!(
                    inst.result.as_ref().map(|v| &v.ty),
                    Some(spv::Type::Pointer(spv::StorageClass::Function | spv::StorageClass::Private, inner))
                        if matches!(**inner, spv::Type::RayQuery)
                ) {
                    let q = self.ray_queries;
                    self.ray_queries += 1;
                    Val::RayQuery(q)
                } else {
                    self.out.privates.push(*bytes);
                    let z = self.konst(0, Ty::I32);
                    Val::Ptr(Space::Private(self.out.privates.len() as u32 - 1), z)
                }
            }
            S::Load(p) | S::AtomicLoad(p) => {
                let is_atomic = matches!(&inst.op, S::AtomicLoad(_));
                if !is_atomic
                    && matches!(&p.ty, spv::Type::Pointer(_, inner) if matches!(**inner, spv::Type::RayQuery))
                {
                    let (q, rq_index) = self.ray_query_ref(r, p)?;
                    if rq_index.is_some() {
                        return unsup("loading bare rayQueryEXT from indexed rayQuery array element");
                    }
                    Val::RayQuery(q)
                } else {
                    if is_atomic {
                        Self::emit_void(r, Op::MemoryBarrier);
                    }
                    let image_texel = if is_atomic {
                        match self.vals.get(&p.id).copied() {
                            Some(Val::ImageTexelPtr { image, coord, dim }) => Some((image, coord, dim)),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let loaded_val = if let Some((image, coord, dim)) = image_texel {
                        let t = rt()?;
                        let vec_ty = Ty::V(t.scalar(), 4);
                        let tex = match image {
                            DescriptorSource::Scalar(s, b) => self.emit(r, vec_ty, Op::ImageLoad { image: (s, b), coord, lod: None, sample: None, dim }),
                            DescriptorSource::Array { set, binding, index, non_uniform } => self.emit(r, vec_ty, Op::ImageLoadIndexed {
                                set,
                                binding,
                                array_index: index,
                                non_uniform,
                                coord,
                                lod: None,
                                sample: None,
                                dim,
                            }),
                        };
                        Val::V(self.emit(r, t, Op::Extract(tex, 0)))
                    } else if !is_atomic
                        && matches!(self.vals.get(&p.id), Some(Val::InputMat { .. }))
                    {
                        let Some(Val::InputMat { base_input, cols, rows, col_bytes }) =
                            self.vals.get(&p.id).copied()
                        else {
                            unreachable!();
                        };
                        let zero = self.konst(0, Ty::I32);
                        let sc = if col_bytes == u32::from(rows) * 2 {
                            Scalar::F16
                        } else {
                            Scalar::F32
                        };
                        let col_ty = Ty::V(sc, rows);
                        let mut data = [ValueId(0); 4];
                        for c in 0..u32::from(cols) {
                            data[c as usize] = self.emit(
                                r,
                                col_ty,
                                Op::Load(Space::Input(base_input + c), zero),
                            );
                        }
                        Val::Mat { cols, rows, data }
                    } else {
                        let (s, o) = self.ptr(p)?;
                        if let Some((cols, rows, elem @ (spv::VecElement::F32 | spv::VecElement::F16))) =
                            inst.result.as_ref().and_then(|v| v.ty.matrix_shape())
                        {
                            let sc = if elem == spv::VecElement::F16 { Scalar::F16 } else { Scalar::F32 };
                            self.load_matrix_cols(r, s, o, cols, rows, sc)
                        } else if matches!(
                            inst.result.as_ref().map(|v| &v.ty),
                            Some(spv::Type::Pointer(spv::StorageClass::PhysicalStorageBuffer, _))
                        ) {
                            let loaded = self.emit(r, Ty::I64, Op::Load(s, o));
                            Val::Ptr(Space::PhysicalGlobal, loaded)
                        } else {
                            Val::V(self.emit(r, rt()?, Op::Load(s, o)))
                        }
                    };
                    if is_atomic {
                        Self::emit_void(r, Op::MemoryBarrier);
                    }
                    loaded_val
                }
            }
            S::Store { ptr, value } | S::AtomicStore { ptr, value } => {
                let is_atomic = matches!(&inst.op, S::AtomicStore { .. });
                if !is_atomic
                    && matches!(&ptr.ty, spv::Type::Pointer(_, inner) if matches!(**inner, spv::Type::RayQuery))
                {
                    let (src_q, src_idx) = self.ray_query_ref(r, value)?;
                    if src_idx.is_some() {
                        return unsup("storing indexed rayQuery array element into rayQuery variable");
                    }
                    self.vals.insert(ptr.id, Val::RayQuery(src_q));
                    return Ok(());
                }
                if is_atomic {
                    Self::emit_void(r, Op::MemoryBarrier);
                    if let Some(Val::ImageTexelPtr { image, coord, dim }) = self.vals.get(&ptr.id).copied() {
                        let v = self.val(value)?;
                        let v_ty = self.out.ty(v);
                        if v_ty == Ty::I32 {
                            let op_node = match image {
                                DescriptorSource::Scalar(s, b) => Op::ImageAtomic {
                                    op: AtomicOp::Exchange,
                                    image: (s, b),
                                    coord,
                                    val: v,
                                    dim,
                                },
                                DescriptorSource::Array { set, binding, index, non_uniform } => Op::ImageAtomicIndexed {
                                    op: AtomicOp::Exchange,
                                    set,
                                    binding,
                                    array_index: index,
                                    non_uniform,
                                    coord,
                                    val: v,
                                    dim,
                                },
                            };
                            let _ = self.emit(r, Ty::I32, op_node);
                        } else {
                            let z = self.konst(0, v_ty);
                            let texel = self.emit(r, Ty::V(v_ty.scalar(), 4), Op::Construct(vec![v, z, z, z]));
                            match image {
                                DescriptorSource::Scalar(s, b) => Self::emit_void(r, Op::ImageStore { image: (s, b), coord, texel, dim }),
                                DescriptorSource::Array { set, binding, index, non_uniform } => Self::emit_void(r, Op::ImageStoreIndexed {
                                    set,
                                    binding,
                                    array_index: index,
                                    non_uniform,
                                    coord,
                                    texel,
                                    dim,
                                }),
                            }
                        }
                        Self::emit_void(r, Op::MemoryBarrier);
                        return Ok(());
                    }
                }
                let (s, o) = self.ptr(ptr)?;
                if s == Space::Push {
                    return malformed("store to push constants");
                }
                let val = self.vals.get(&value.id).copied()
                    .ok_or_else(|| BuildError::Malformed(format!("value {:?} used before definition", value.id)))?;
                if is_atomic
                    && matches!(s, Space::Buffer { .. } | Space::PhysicalGlobal | Space::Workgroup)
                {
                    if let Val::V(vv) = val {
                        let v_ty = self.out.ty(vv);
                        if matches!(v_ty, Ty::I32 | Ty::I64 | Ty::F32) {
                            let _ = self.emit(r, v_ty, Op::Atomic(AtomicOp::Exchange, s, o, vv));
                            Self::emit_void(r, Op::MemoryBarrier);
                            return Ok(());
                        }
                    }
                }
                self.store_val_at(r, s, o, val)?;
                if is_atomic {
                    Self::emit_void(r, Op::MemoryBarrier);
                }
                return Ok(());
            }
            S::AtomicIAdd { ptr, value } | S::AtomicAnd { ptr, value } | S::AtomicOr { ptr, value }
            | S::AtomicXor { ptr, value } | S::AtomicSMin { ptr, value } | S::AtomicSMax { ptr, value }
            | S::AtomicUMin { ptr, value } | S::AtomicUMax { ptr, value } | S::AtomicExchange { ptr, value }
            | S::AtomicFAdd { ptr, value } | S::AtomicFMin { ptr, value } | S::AtomicFMax { ptr, value } => {
                let o = match &inst.op {
                    S::AtomicIAdd { .. } => AtomicOp::Add,
                    S::AtomicAnd { .. } => AtomicOp::And,
                    S::AtomicOr { .. } => AtomicOp::Or,
                    S::AtomicXor { .. } => AtomicOp::Xor,
                    S::AtomicSMin { .. } => AtomicOp::SMin,
                    S::AtomicSMax { .. } => AtomicOp::SMax,
                    S::AtomicUMin { .. } => AtomicOp::UMin,
                    S::AtomicUMax { .. } => AtomicOp::UMax,
                    S::AtomicFAdd { .. } => AtomicOp::FAdd,
                    S::AtomicFMin { .. } => AtomicOp::FMin,
                    S::AtomicFMax { .. } => AtomicOp::FMax,
                    _ => AtomicOp::Exchange,
                };
                if o == AtomicOp::Exchange {
                    Self::emit_void(r, Op::MemoryBarrier);
                }
                let v = self.val(value)?;
                let t = rt()?;
                let res_val = if let Some(Val::ImageTexelPtr { image, coord, dim }) = self.vals.get(&ptr.id).copied() {
                    if matches!(o, AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax) {
                        return unsup("floating-point image atomics are not supported");
                    }
                    let op_node = match image {
                        DescriptorSource::Scalar(s, b) => Op::ImageAtomic { op: o, image: (s, b), coord, val: v, dim },
                        DescriptorSource::Array { set, binding, index, non_uniform } => Op::ImageAtomicIndexed {
                            op: o,
                            set,
                            binding,
                            array_index: index,
                            non_uniform,
                            coord,
                            val: v,
                            dim,
                        },
                    };
                    Val::V(self.emit(r, t, op_node))
                } else {
                    let (s, off) = self.ptr(ptr)?;
                    Val::V(self.emit(r, t, Op::Atomic(o, s, off, v)))
                };
                if o == AtomicOp::Exchange {
                    Self::emit_void(r, Op::MemoryBarrier);
                }
                res_val
            }
            S::AtomicCompareExchange { ptr, expected, desired } => {
                Self::emit_void(r, Op::MemoryBarrier);
                let exp = self.val(expected)?;
                let des = self.val(desired)?;
                let t = rt()?;
                let res_val = if let Some(Val::ImageTexelPtr { image, coord, dim }) = self.vals.get(&ptr.id).copied() {
                    let op_node = match image {
                        DescriptorSource::Scalar(s, b) => Op::ImageAtomicCompareExchange {
                            image: (s, b),
                            coord,
                            expected: exp,
                            desired: des,
                            dim,
                        },
                        DescriptorSource::Array { set, binding, index, non_uniform } => Op::ImageAtomicCompareExchangeIndexed {
                            set,
                            binding,
                            array_index: index,
                            non_uniform,
                            coord,
                            expected: exp,
                            desired: des,
                            dim,
                        },
                    };
                    Val::V(self.emit(r, t, op_node))
                } else {
                    let (s, off) = self.ptr(ptr)?;
                    Val::V(self.emit(r, t, Op::AtomicCompareExchange(s, off, exp, des)))
                };
                Self::emit_void(r, Op::MemoryBarrier);
                res_val
            }
            S::LoadIndexed { set, binding, array_index, non_uniform, offset } => {
                let idx = self.val(array_index)?;
                let off = self.val(offset)?;
                if let Some((cols, rows, elem @ (spv::VecElement::F32 | spv::VecElement::F16))) =
                    inst.result.as_ref().and_then(|v| v.ty.matrix_shape())
                {
                    let sc = if elem == spv::VecElement::F16 { Scalar::F16 } else { Scalar::F32 };
                    let col_bytes = u32::from(rows) * sc.bytes();
                    let col_ty = Ty::V(sc, rows);
                    let mut data = [ValueId(0); 4];
                    for i in 0..u32::from(cols) {
                        let c_off = if i == 0 {
                            off
                        } else {
                            let k = self.konst(i * col_bytes, Ty::I32);
                            self.emit(r, Ty::I32, Op::Bin(BinOp::IAdd, off, k))
                        };
                        data[i as usize] = self.emit(r, col_ty, Op::LoadIndexed {
                            set: *set,
                            binding: *binding,
                            array_index: idx,
                            non_uniform: *non_uniform,
                            offset: c_off,
                        });
                    }
                    Val::Mat { cols, rows, data }
                } else {
                    Val::V(self.emit(r, rt()?, Op::LoadIndexed {
                        set: *set,
                        binding: *binding,
                        array_index: idx,
                        non_uniform: *non_uniform,
                        offset: off,
                    }))
                }
            }
            S::StoreIndexed { set, binding, array_index, non_uniform, offset, value } => {
                let idx = self.val(array_index)?;
                let off = self.val(offset)?;
                let val = self.vals.get(&value.id).copied().ok_or_else(|| {
                    BuildError::Malformed(format!("value {:?} used before definition", value.id))
                })?;
                match val {
                    Val::V(v) | Val::Ptr(Space::PhysicalGlobal, v) => {
                        Self::emit_void(r, Op::StoreIndexed {
                            set: *set,
                            binding: *binding,
                            array_index: idx,
                            non_uniform: *non_uniform,
                            offset: off,
                            val: v,
                        });
                    }
                    Val::Mat { cols, rows, data } => {
                        let col_bytes = u32::from(rows) * self.out.ty(data[0]).scalar().bytes();
                        for (i, &col_val) in data[..usize::from(cols)].iter().enumerate() {
                            let c_off = if i == 0 {
                                off
                            } else {
                                let k = self.konst(i as u32 * col_bytes, Ty::I32);
                                self.emit(r, Ty::I32, Op::Bin(BinOp::IAdd, off, k))
                            };
                            Self::emit_void(r, Op::StoreIndexed {
                                set: *set,
                                binding: *binding,
                                array_index: idx,
                                non_uniform: *non_uniform,
                                offset: c_off,
                                val: col_val,
                            });
                        }
                    }
                    _ => return unsup("store of non-data value into indexed buffer"),
                }
                return Ok(());
            }
            S::AtomicIndexed { op, set, binding, array_index, non_uniform, offset, value } => {
                use spv::IndexedAtomicOp as IA;
                let ao = match op {
                    IA::IAdd => AtomicOp::Add,
                    IA::And => AtomicOp::And,
                    IA::Or => AtomicOp::Or,
                    IA::Xor => AtomicOp::Xor,
                    IA::SMin => AtomicOp::SMin,
                    IA::SMax => AtomicOp::SMax,
                    IA::UMin => AtomicOp::UMin,
                    IA::UMax => AtomicOp::UMax,
                    IA::Exchange => AtomicOp::Exchange,
                    IA::FAdd => AtomicOp::FAdd,
                    IA::FMin => AtomicOp::FMin,
                    IA::FMax => AtomicOp::FMax,
                };
                let idx = self.val(array_index)?;
                let off = self.val(offset)?;
                let v = self.val(value)?;
                let t = rt()?;
                Val::V(self.emit(r, t, Op::AtomicIndexed {
                    op: ao,
                    set: *set,
                    binding: *binding,
                    array_index: idx,
                    non_uniform: *non_uniform,
                    offset: off,
                    val: v,
                }))
            }
            S::AtomicCompareExchangeIndexed { set, binding, array_index, non_uniform, offset, expected, desired } => {
                let idx = self.val(array_index)?;
                let off = self.val(offset)?;
                let exp = self.val(expected)?;
                let des = self.val(desired)?;
                let t = rt()?;
                Val::V(self.emit(r, t, Op::AtomicCompareExchangeIndexed {
                    set: *set,
                    binding: *binding,
                    array_index: idx,
                    non_uniform: *non_uniform,
                    offset: off,
                    expected: exp,
                    desired: des,
                }))
            }
            S::Barrier => {
                Self::emit_void(r, Op::Barrier);
                return Ok(());
            }
            S::MemoryBarrier => {
                Self::emit_void(r, Op::MemoryBarrier);
                return Ok(());
            }
            S::ReadClock { device_scope } => {
                Val::V(self.emit(r, Ty::I64, Op::ReadClock { device_scope: *device_scope }))
            }
            S::Subgroup { op, args } => Val::V(self.subgroup(r, *op, args, rt()?)?),
            S::Demote => {
                Self::emit_void(r, Op::Demote);
                return Ok(());
            }
            S::Derivative { value, axis, .. } => {
                let x = self.val(value)?;
                let op = match axis {
                    0 => DerivOp::DPdx,
                    1 => DerivOp::DPdy,
                    _ => DerivOp::Fwidth,
                };
                Val::V(self.emit(r, Ty::F32, Op::Deriv(op, x)))
            }
            S::ImageHandle { set, binding } => {
                match inst.result.as_ref().map(|v| &v.ty) {
                    Some(spv::Type::Image(_))
                    | Some(spv::Type::SampledImage(spv::ImageDimensionality::Buffer)) => Val::Image(*set, *binding),
                    Some(spv::Type::Sampler) => Val::Sampler(*set, *binding),
                    Some(spv::Type::SampledImage(_)) => Val::SampledImage((*set, *binding), (*set, *binding)),
                    other => return malformed(format!("ImageHandle with non-image type {other:?}")),
                }
            }
            S::ImageHandleIndexed { set, binding, array_index, non_uniform } => {
                let idx = self.val(array_index)?;
                match inst.result.as_ref().map(|v| &v.ty) {
                    Some(spv::Type::Image(_))
                    | Some(spv::Type::SampledImage(spv::ImageDimensionality::Buffer)) => Val::ImageIndexed {
                        set: *set,
                        binding: *binding,
                        index: idx,
                        non_uniform: *non_uniform,
                    },
                    Some(spv::Type::Sampler) => Val::SamplerIndexed {
                        set: *set,
                        binding: *binding,
                        index: idx,
                        non_uniform: *non_uniform,
                    },
                    Some(spv::Type::SampledImage(_)) => Val::SampledImageDyn(
                        DescriptorSource::Array {
                            set: *set,
                            binding: *binding,
                            index: idx,
                            non_uniform: *non_uniform,
                        },
                        None,
                    ),
                    other => return malformed(format!("ImageHandleIndexed with non-image type {other:?}")),
                }
            }
            S::CombineSampledImage { image, sampler } => {
                let i = self.image_source(image)?;
                let s = self.sampler_source(sampler)?;
                match (i, s) {
                    (DescriptorSource::Scalar(is, ib), DescriptorSource::Scalar(ss, sb)) => {
                        Val::SampledImage((is, ib), (ss, sb))
                    }
                    _ => Val::SampledImageDyn(i, Some(s)),
                }
            }
            S::ImageSampleImplicitLod { sampled_image, coord } => {
                let dim = Self::image_dim(&sampled_image.ty)?;
                let c = self.val(coord)?;
                if let Some(Val::SampledImageDyn(image, sampler)) = self.vals.get(&sampled_image.id).copied() {
                    Val::V(self.emit(r, rt()?, Op::ImageSampleIndexed {
                        image,
                        sampler,
                        coord: c,
                        bias: None,
                        lod: None,
                        dref: None,
                        dim,
                    }))
                } else {
                    let (image, sampler) = self.sampled_image_handle(sampled_image)?;
                    Val::V(self.emit(r, rt()?, Op::ImageSample { image, sampler, coord: c, dim }))
                }
            }
            S::ImageSampleBias { sampled_image, coord, bias } => {
                let dim = Self::image_dim(&sampled_image.ty)?;
                let c = self.val(coord)?;
                let b = self.val(bias)?;
                if let Some(Val::SampledImageDyn(image, sampler)) = self.vals.get(&sampled_image.id).copied() {
                    Val::V(self.emit(r, rt()?, Op::ImageSampleIndexed {
                        image,
                        sampler,
                        coord: c,
                        bias: Some(b),
                        lod: None,
                        dref: None,
                        dim,
                    }))
                } else {
                    let (image, sampler) = self.sampled_image_handle(sampled_image)?;
                    Val::V(self.emit(r, rt()?, Op::ImageSampleBias { image, sampler, coord: c, bias: b, dim }))
                }
            }
            S::ImageSampleExplicitLod { sampled_image, coord, lod } => {
                let dim = Self::image_dim(&sampled_image.ty)?;
                let c = self.val(coord)?;
                let l = self.val(lod)?;
                if let Some(Val::SampledImageDyn(image, sampler)) = self.vals.get(&sampled_image.id).copied() {
                    Val::V(self.emit(r, rt()?, Op::ImageSampleIndexed {
                        image,
                        sampler,
                        coord: c,
                        bias: None,
                        lod: Some(l),
                        dref: None,
                        dim,
                    }))
                } else {
                    let (image, sampler) = self.sampled_image_handle(sampled_image)?;
                    Val::V(self.emit(r, rt()?, Op::ImageSampleLod { image, sampler, coord: c, lod: l, dim }))
                }
            }
            S::ImageSampleDref { sampled_image, coord, dref } => {
                let dim = Self::image_dim(&sampled_image.ty)?;
                let c = self.val(coord)?;
                let d = self.val(dref)?;
                if let Some(Val::SampledImageDyn(image, sampler)) = self.vals.get(&sampled_image.id).copied() {
                    Val::V(self.emit(r, rt()?, Op::ImageSampleIndexed {
                        image,
                        sampler,
                        coord: c,
                        bias: None,
                        lod: None,
                        dref: Some(d),
                        dim,
                    }))
                } else {
                    let (image, sampler) = self.sampled_image_handle(sampled_image)?;
                    Val::V(self.emit(r, rt()?, Op::ImageSampleDref { image, sampler, coord: c, dref: d, lod: None, dim }))
                }
            }
            S::ImageSampleDrefExplicitLod { sampled_image, coord, dref, lod } => {
                let dim = Self::image_dim(&sampled_image.ty)?;
                let c = self.val(coord)?;
                let d = self.val(dref)?;
                let l = self.val(lod)?;
                if let Some(Val::SampledImageDyn(image, sampler)) = self.vals.get(&sampled_image.id).copied() {
                    Val::V(self.emit(r, rt()?, Op::ImageSampleIndexed {
                        image,
                        sampler,
                        coord: c,
                        bias: None,
                        lod: Some(l),
                        dref: Some(d),
                        dim,
                    }))
                } else {
                    let (image, sampler) = self.sampled_image_handle(sampled_image)?;
                    Val::V(self.emit(r, rt()?, Op::ImageSampleDref { image, sampler, coord: c, dref: d, lod: Some(l), dim }))
                }
            }
            S::ImageGather { sampled_image, coord, component } => {
                let dim = Self::image_dim(&sampled_image.ty)?;
                let c = self.val(coord)?;
                let comp_v = self.val(component)?;
                let comp = self
                    .consts
                    .iter()
                    .find_map(|(&(bits, ty), &vid)| (vid == comp_v && ty == Ty::I32).then_some(bits))
                    .ok_or_else(|| {
                        BuildError::Unsupported("ImageGather with non-constant component".into())
                    })?;
                if comp > 3 {
                    return malformed("ImageGather component out of range 0..=3");
                }
                if matches!(self.vals.get(&sampled_image.id), Some(Val::SampledImageDyn(..))) {
                    return Err(BuildError::Unsupported(
                        "ImageGather on indexed sampled image array".into(),
                    ));
                }
                let (image, sampler) = self.sampled_image_handle(sampled_image)?;
                Val::V(self.emit(
                    r,
                    rt()?,
                    Op::ImageGather { image, sampler, coord: c, component: comp as u8, dim },
                ))
            }
            S::ImageRead { image, coord } => {
                let dim = Self::image_load_dim(&image.ty)?;
                if dim.is_subpass() && self.out.stage != Stage::Fragment {
                    return unsup(format!("SubpassData ImageRead in {:?} stage", self.out.stage));
                }
                if dim == ImageDim::SubpassDataMs {
                    return unsup("SubpassDataMs ImageRead requires sample (use ImageFetch)");
                }
                let c = self.val(coord)?;
                match self.image_source(image)? {
                    DescriptorSource::Scalar(s, b) => Val::V(self.emit(r, rt()?, Op::ImageLoad { image: (s, b), coord: c, lod: None, sample: None, dim })),
                    DescriptorSource::Array { set, binding, index, non_uniform } => {
                        if dim.is_subpass() {
                            return unsup("descriptor-array SubpassData not supported");
                        }
                        Val::V(self.emit(r, rt()?, Op::ImageLoadIndexed { set, binding, array_index: index, non_uniform, coord: c, lod: None, sample: None, dim }))
                    }
                }
            }
            S::ImageReadLod { image, coord, lod } => {
                let dim = Self::image_load_dim(&image.ty)?;
                if dim.is_subpass() {
                    return unsup("SubpassData ImageRead does not support Lod");
                }
                let c = self.val(coord)?;
                let l = self.val(lod)?;
                match self.image_source(image)? {
                    DescriptorSource::Scalar(s, b) => Val::V(self.emit(r, rt()?, Op::ImageLoad { image: (s, b), coord: c, lod: Some(l), sample: None, dim })),
                    DescriptorSource::Array { set, binding, index, non_uniform } => {
                        Val::V(self.emit(r, rt()?, Op::ImageLoadIndexed { set, binding, array_index: index, non_uniform, coord: c, lod: Some(l), sample: None, dim }))
                    }
                }
            }
            S::ImageFetch { image, coord, lod, sample } => {
                let dim = Self::image_load_dim(&image.ty)?;
                if dim.is_subpass() && self.out.stage != Stage::Fragment {
                    return unsup(format!("SubpassData ImageFetch in {:?} stage", self.out.stage));
                }
                if dim.is_subpass() && lod.is_some() {
                    return unsup("SubpassData ImageFetch does not support Lod");
                }
                if dim == ImageDim::SubpassData && sample.is_some() {
                    return unsup("SubpassData (MS=0) ImageFetch does not support sample");
                }
                if dim == ImageDim::SubpassDataMs && sample.is_none() {
                    return unsup("SubpassDataMs (MS=1) ImageFetch requires sample");
                }
                let c = self.val(coord)?;
                let l = lod.as_ref().map(|v| self.val(v)).transpose()?;
                let samp = sample.as_ref().map(|v| self.val(v)).transpose()?;
                match self.image_source(image)? {
                    DescriptorSource::Scalar(s, b) => Val::V(self.emit(r, rt()?, Op::ImageLoad { image: (s, b), coord: c, lod: l, sample: samp, dim })),
                    DescriptorSource::Array { set, binding, index, non_uniform } => {
                        if dim.is_subpass() {
                            return unsup("descriptor-array SubpassData not supported");
                        }
                        Val::V(self.emit(r, rt()?, Op::ImageLoadIndexed { set, binding, array_index: index, non_uniform, coord: c, lod: l, sample: samp, dim }))
                    }
                }
            }
            S::ImageWrite { image, coord, texel } => {
                Self::reject_subpass_image_ty(&image.ty, "ImageWrite")?;
                let dim = Self::image_load_dim(&image.ty)?;
                let c = self.val(coord)?;
                let t = self.val(texel)?;
                match self.image_source(image)? {
                    DescriptorSource::Scalar(s, b) => Self::emit_void(r, Op::ImageStore { image: (s, b), coord: c, texel: t, dim }),
                    DescriptorSource::Array { set, binding, index, non_uniform } => {
                        Self::emit_void(r, Op::ImageStoreIndexed { set, binding, array_index: index, non_uniform, coord: c, texel: t, dim })
                    }
                }
                return Ok(());
            }
            S::ImageTexelPointer { image, coord } => {
                let dim = Self::image_load_dim(&image.ty)?;
                if dim.is_subpass() {
                    return unsup("ImageTexelPointer is not supported on SubpassData");
                }
                let src = self.image_source(image)?;
                let c = self.val(coord)?;
                Val::ImageTexelPtr { image: src, coord: c, dim }
            }
            S::ImageQuerySize(image) => {
                Self::reject_subpass_image_ty(&image.ty, "ImageQuerySize")?;
                match self.image_source(image)? {
                    DescriptorSource::Scalar(s, b) => Val::V(self.emit(r, rt()?, Op::ImageQuerySize { image: (s, b), lod: None })),
                    DescriptorSource::Array { set, binding, index, non_uniform } => {
                        Val::V(self.emit(r, rt()?, Op::ImageQuerySizeIndexed { set, binding, array_index: index, non_uniform, lod: None }))
                    }
                }
            }
            S::ImageQueryLevels(image) => {
                Self::reject_subpass_image_ty(&image.ty, "ImageQueryLevels")?;
                match self.image_source(image)? {
                    DescriptorSource::Scalar(s, b) => Val::V(self.emit(r, rt()?, Op::ImageQueryLevels { image: (s, b) })),
                    DescriptorSource::Array { set, binding, index, non_uniform } => {
                        Val::V(self.emit(r, rt()?, Op::ImageQueryLevelsIndexed { set, binding, array_index: index, non_uniform }))
                    }
                }
            }
            S::SampledImageQuerySizeLod { image, lod } => {
                Self::reject_subpass_image_ty(&image.ty, "SampledImageQuerySizeLod")?;
                let l = self.val(lod)?;
                match self.image_source(image)? {
                    DescriptorSource::Scalar(s, b) => Val::V(self.emit(r, rt()?, Op::ImageQuerySize { image: (s, b), lod: Some(l) })),
                    DescriptorSource::Array { set, binding, index, non_uniform } => {
                        Val::V(self.emit(r, rt()?, Op::ImageQuerySizeIndexed { set, binding, array_index: index, non_uniform, lod: Some(l) }))
                    }
                }
            }
            S::AccelStructHandle { set, binding } => Val::Accel(*set, *binding),
            S::AccelStructHandleIndexed { set, binding, array_index, non_uniform } => {
                let idx = self.val(array_index)?;
                let va = self.emit(
                    r,
                    Ty::V(Scalar::I32, 2),
                    Op::LoadAccelStructVa {
                        set: *set,
                        binding: *binding,
                        array_index: idx,
                        non_uniform: *non_uniform,
                    },
                );
                Val::AccelVa(va)
            }
            S::ConvertUToAccelStruct(addr) => {
                let a = self.val(addr)?;
                let va = match self.out.ty(a) {
                    Ty::V(Scalar::I32, 2) => a,
                    Ty::I64 => {
                        let sh32 = self.konst(32, Ty::I32);
                        let hi64 = self.emit(r, Ty::I64, Op::Bin(BinOp::LShr, a, sh32));
                        let lo = self.emit(r, Ty::I32, Op::Conv(ConvOp::I64ToI32, a));
                        let hi = self.emit(r, Ty::I32, Op::Conv(ConvOp::I64ToI32, hi64));
                        self.emit(r, Ty::V(Scalar::I32, 2), Op::Construct(vec![lo, hi]))
                    }
                    other => {
                        return malformed(format!(
                            "ConvertUToAccelStruct expects vec2<u32/i32> or u64/i64, got {other}"
                        ));
                    }
                };
                Val::AccelVa(va)
            }
            S::RayQueryInitialize { ray_query, accel_struct, ray_flags, cull_mask, origin, t_min, direction, t_max } => {
                let (rq, rq_index) = self.ray_query_ref(r, ray_query)?;
                let accel = self.accel_target(accel_struct)?;
                let ray_flags = self.val(ray_flags)?;
                let cull_mask = self.val(cull_mask)?;
                let origin = self.val(origin)?;
                let t_min = self.val(t_min)?;
                let direction = self.val(direction)?;
                let t_max = self.val(t_max)?;
                Self::emit_void(r, Op::RayQueryInitialize { rq, rq_index, accel, ray_flags, cull_mask, origin, t_min, direction, t_max });
                return Ok(());
            }
            S::RayQueryProceed(ray_query) => {
                let (rq, rq_index) = self.ray_query_ref(r, ray_query)?;
                Val::V(self.emit(r, Ty::BOOL, Op::RayQueryProceed { rq, rq_index }))
            }
            S::RayQueryTerminate(ray_query) => {
                let (rq, rq_index) = self.ray_query_ref(r, ray_query)?;
                Self::emit_void(r, Op::RayQueryTerminate { rq, rq_index });
                return Ok(());
            }
            S::RayQueryGenerateIntersection { ray_query, hit_t } => {
                let (rq, rq_index) = self.ray_query_ref(r, ray_query)?;
                let hit_t = self.val(hit_t)?;
                Self::emit_void(r, Op::RayQueryGenerateIntersection { rq, rq_index, hit_t });
                return Ok(());
            }
            S::RayQueryConfirmIntersection(ray_query) => {
                let (rq, rq_index) = self.ray_query_ref(r, ray_query)?;
                Self::emit_void(r, Op::RayQueryConfirmIntersection { rq, rq_index });
                return Ok(());
            }
            S::RayQueryGet { ray_query, query, committed } => {
                use spv::RayQueryKind as SK;
                let (rq, rq_index) = self.ray_query_ref(r, ray_query)?;
                let committed = committed
                    .as_ref()
                    .map(|c| {
                        let v = self.val(c)?;
                        if self.out.ty(v) == Ty::BOOL {
                            Ok(v)
                        } else {
                            let zero = self.konst(0, Ty::I32);
                            Ok(self.emit(r, Ty::BOOL, Op::Cmp(CmpOp::INe, v, zero)))
                        }
                    })
                    .transpose()?;
                match query {
                    SK::ObjectToWorld | SK::WorldToObject => {
                        let is_obj_to_world = matches!(query, SK::ObjectToWorld);
                        let mut cols = [ValueId(0); 4];
                        let col_ty = Ty::V(Scalar::F32, 3);
                        for (c, dst) in cols.iter_mut().enumerate() {
                            let field = if is_obj_to_world {
                                RayQueryField::ObjectToWorldCol(c as u8)
                            } else {
                                RayQueryField::WorldToObjectCol(c as u8)
                            };
                            *dst = self.emit(r, col_ty, Op::RayQueryGet { rq, rq_index, field, committed });
                        }
                        Val::Mat { cols: 4, rows: 3, data: cols }
                    }
                    _ => {
                        let field = match query {
                            SK::IntersectionType => RayQueryField::IntersectionType,
                            SK::T => RayQueryField::T,
                            SK::InstanceCustomIndex => RayQueryField::InstanceCustomIndex,
                            SK::InstanceId => RayQueryField::InstanceId,
                            SK::InstanceSbtOffset => RayQueryField::InstanceSbtOffset,
                            SK::GeometryIndex => RayQueryField::GeometryIndex,
                            SK::PrimitiveIndex => RayQueryField::PrimitiveIndex,
                            SK::Barycentrics => RayQueryField::Barycentrics,
                            SK::FrontFace => RayQueryField::FrontFace,
                            SK::CandidateAabbOpaque => RayQueryField::CandidateAabbOpaque,
                            SK::WorldRayOrigin => RayQueryField::WorldRayOrigin,
                            SK::WorldRayDirection => RayQueryField::WorldRayDirection,
                            SK::RayTMin => RayQueryField::RayTMin,
                            SK::RayFlags => RayQueryField::RayFlags,
                            SK::ObjectRayOrigin => RayQueryField::ObjectRayOrigin,
                            SK::ObjectRayDirection => RayQueryField::ObjectRayDirection,
                            SK::ObjectToWorld | SK::WorldToObject => unreachable!(),
                        };
                        Val::V(self.emit(r, rt()?, Op::RayQueryGet { rq, rq_index, field, committed }))
                    }
                }
            }
            S::TraceRay { accel_struct, ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max, payload } => {
                let accel = self.accel_target(accel_struct)?;
                let ray_flags = self.val(ray_flags)?;
                let cull_mask = self.val(cull_mask)?;
                let sbt_offset = self.val(sbt_offset)?;
                let sbt_stride = self.val(sbt_stride)?;
                let miss_index = self.val(miss_index)?;
                let origin = self.val(origin)?;
                let t_min = self.val(t_min)?;
                let direction = self.val(direction)?;
                let t_max = self.val(t_max)?;
                let (Space::RayPayload(slot), _) = self.ptr(payload)? else {
                    return malformed("TraceRay payload must be RayPayload storage class");
                };
                Self::emit_void(r, Op::TraceRay { accel, ray_flags, cull_mask, sbt_offset, sbt_stride, miss_index, origin, t_min, direction, t_max, payload: slot });
                return Ok(());
            }
            S::ReportIntersection { hit_t, hit_kind } => {
                let hit_t = self.val(hit_t)?;
                let hit_kind = self.val(hit_kind)?;
                Val::V(self.emit(r, Ty::BOOL, Op::ReportIntersection { hit_t, hit_kind }))
            }
            S::ExecuteCallable { sbt_index, callable_data } => {
                let sbt_index = self.val(sbt_index)?;
                let (Space::CallableData(slot), _) = self.ptr(callable_data)? else {
                    return malformed("ExecuteCallable data must be CallableData storage class");
                };
                Self::emit_void(r, Op::ExecuteCallable { sbt_index, callable_data: slot });
                return Ok(());
            }
            S::Phi(_) => {
                let res = inst.result.as_ref().unwrap();
                let var = self.phi_var[&res.id];
                let z = self.konst(0, Ty::I32);
                if let Some((cols, rows, elem @ (spv::VecElement::F32 | spv::VecElement::F16))) = res.ty.matrix_shape() {
                    let sc = if elem == spv::VecElement::F16 { Scalar::F16 } else { Scalar::F32 };
                    self.load_matrix_cols(r, Space::Private(var), z, cols, rows, sc)
                } else if matches!(
                    &res.ty,
                    spv::Type::Pointer(spv::StorageClass::PhysicalStorageBuffer, _)
                ) {
                    let loaded = self.emit(r, Ty::I64, Op::Load(Space::Private(var), z));
                    Val::Ptr(Space::PhysicalGlobal, loaded)
                } else {
                    Val::V(self.emit(r, rt()?, Op::Load(Space::Private(var), z)))
                }
            }
            other => return unsup(format!("op {other:?}")),
        };
        self.finish_inst(r, inst, out)
    }

    fn finish_inst(&mut self, r: &mut Region, inst: &spv::Inst, out: Val) -> Result<(), BuildError> {
        match &inst.result {
            Some(v) => {
                if let Some((var, _)) = self.escape.get(&v.id).copied() {
                    let z = self.konst(0, Ty::I32);
                    let _ = self.store_val_at(r, Space::Private(var), z, out);
                }
                self.vals.insert(v.id, out);
            }
            None => return malformed(format!("{:?} has no result", inst.op)),
        }
        Ok(())
    }

    /// A frontend subgroup op: vectors are done per component and `bool`
    /// data goes through `i32` (GIR subgroup data is scalar `i32`/`f32`).
    fn subgroup(&mut self, r: &mut Region, op: spv::SubgroupOp, args: &[spv::Value], res: Ty) -> Result<ValueId, BuildError> {
        use spv::{GroupArith as A, SubgroupOp as S};
        let a: Vec<ValueId> = args.iter().map(|v| self.val(v)).collect::<Result<_, _>>()?;
        let g = |x: A, is_bool: bool, is_float: bool| -> Result<GroupArith, BuildError> {
            Ok(match x {
                A::IAdd => GroupArith::IAdd,
                A::FAdd => GroupArith::FAdd,
                A::IMul => GroupArith::IMul,
                A::FMul => GroupArith::FMul,
                A::SMin => GroupArith::SMin,
                A::UMin => GroupArith::UMin,
                A::FMin => GroupArith::FMin,
                A::SMax => GroupArith::SMax,
                A::UMax => GroupArith::UMax,
                A::FMax => GroupArith::FMax,
                // Logical ops on 0/1 values are the bitwise ones.
                A::And => GroupArith::And,
                A::Or => GroupArith::Or,
                A::Xor => GroupArith::Xor,
            })
            .and_then(|o| if o.is_float() != is_float && !is_bool { unsup(format!("{x:?} on this type")) } else { Ok(o) })
        };
        let sop = |is_bool: bool, is_float: bool| -> Result<SubgroupOp, BuildError> {
            Ok(match op {
                S::Elect => SubgroupOp::Elect,
                S::All => SubgroupOp::All,
                S::Any => SubgroupOp::Any,
                S::AllEqual => SubgroupOp::AllEqual,
                S::Ballot => SubgroupOp::Ballot,
                S::Broadcast => SubgroupOp::Broadcast,
                S::BroadcastFirst => SubgroupOp::BroadcastFirst,
                S::Shuffle => SubgroupOp::Shuffle,
                S::ShuffleXor => SubgroupOp::ShuffleXor,
                S::ShuffleUp => SubgroupOp::ShuffleUp,
                S::ShuffleDown => SubgroupOp::ShuffleDown,
                S::Rotate => SubgroupOp::Rotate,
                S::Reduce(x) => SubgroupOp::Reduce(g(x, is_bool, is_float)?),
                S::InclusiveScan(x) => SubgroupOp::InclusiveScan(g(x, is_bool, is_float)?),
                S::ExclusiveScan(x) => SubgroupOp::ExclusiveScan(g(x, is_bool, is_float)?),
            })
        };
        match op {
            S::Elect => Ok(self.emit(r, Ty::BOOL, Op::Subgroup(SubgroupOp::Elect, vec![]))),
            S::All | S::Any => Ok(self.emit(r, Ty::BOOL, Op::Subgroup(sop(true, false)?, vec![a[0]]))),
            S::Ballot => {
                let m = self.emit(r, Ty::I32, Op::Subgroup(SubgroupOp::Ballot, vec![a[0]]));
                if res == Ty::I64 {
                    Ok(self.emit(r, Ty::I64, Op::Conv(ConvOp::I32ToI64U, m)))
                } else {
                    let z = self.konst(0, Ty::I32);
                    Ok(self.emit(r, res, Op::Construct(vec![m, z, z, z])))
                }
            }
            S::AllEqual => {
                // All components equal.
                let t = self.out.ty(a[0]);
                let mut acc: Option<ValueId> = None;
                for i in 0..t.comps() {
                    let x = self.comp(r, a[0], i);
                    let x = self.as_data(r, x);
                    let wide = match self.out.ty(x) {
                        Ty::I8 | Ty::I16 => self.emit(r, Ty::I32, Op::Conv(ConvOp::ZExt, x)),
                        Ty::F16 => {
                            let b = self.emit(r, Ty::I16, Op::Bitcast(x));
                            self.emit(r, Ty::I32, Op::Conv(ConvOp::ZExt, b))
                        }
                        _ => x,
                    };
                    let e = self.emit(r, Ty::BOOL, Op::Subgroup(SubgroupOp::AllEqual, vec![wide]));
                    acc = Some(match acc {
                        None => e,
                        Some(p) => self.emit(r, Ty::BOOL, Op::Bin(BinOp::And, p, e)),
                    });
                }
                Ok(acc.unwrap())
            }
            _ => {
                // Data ops: (x [, i32 operand]) -> x, per component.
                let sc = res.scalar();
                let is_bool = sc == Scalar::Bool;
                let is_float = matches!(sc, Scalar::F16 | Scalar::F32);
                let o = sop(is_bool, is_float)?;
                let extras = if a.len() > 1 { &a[1..] } else { &[] };
                let is_bitwise_or_lane = matches!(
                    o,
                    SubgroupOp::Broadcast
                        | SubgroupOp::BroadcastFirst
                        | SubgroupOp::Shuffle
                        | SubgroupOp::ShuffleXor
                        | SubgroupOp::ShuffleUp
                        | SubgroupOp::ShuffleDown
                        | SubgroupOp::Rotate
                );
                let sext = matches!(
                    o,
                    SubgroupOp::Reduce(GroupArith::SMin | GroupArith::SMax)
                        | SubgroupOp::InclusiveScan(GroupArith::SMin | GroupArith::SMax)
                        | SubgroupOp::ExclusiveScan(GroupArith::SMin | GroupArith::SMax)
                );
                let mut parts = vec![];
                for i in 0..res.comps() {
                    let x = self.comp(r, a[0], i);
                    let x = self.as_data(r, x);
                    let x_ty = self.out.ty(x);
                    let (wide_x, wide_ty) = match x_ty {
                        Ty::I8 | Ty::I16 => {
                            let c = if sext { ConvOp::SExt } else { ConvOp::ZExt };
                            (self.emit(r, Ty::I32, Op::Conv(c, x)), Ty::I32)
                        }
                        Ty::F16 if is_bitwise_or_lane => {
                            let b = self.emit(r, Ty::I16, Op::Bitcast(x));
                            (self.emit(r, Ty::I32, Op::Conv(ConvOp::ZExt, b)), Ty::I32)
                        }
                        Ty::F16 => (self.emit(r, Ty::F32, Op::Conv(ConvOp::F16ToF32, x)), Ty::F32),
                        _ => (x, x_ty),
                    };
                    let mut ops = vec![wide_x];
                    ops.extend_from_slice(extras);
                    let y = self.emit(r, wide_ty, Op::Subgroup(o, ops));
                    let narrowed = match x_ty {
                        Ty::I8 | Ty::I16 => {
                            let n = self.emit(r, x_ty, Op::Conv(ConvOp::Trunc, y));
                            // Preserve exact 8/16-bit signed identity on the first active lane
                            // for ExclusiveScan(SMin | SMax), where i32::MAX/MIN truncates to -1/0.
                            if let SubgroupOp::ExclusiveScan(arith @ (GroupArith::SMin | GroupArith::SMax)) = o {
                                let bits: u32 = match (x_ty, arith) {
                                    (Ty::I8, GroupArith::SMin) => i8::MAX as u8 as u32,
                                    (Ty::I8, _) => i8::MIN as u8 as u32,
                                    (Ty::I16, GroupArith::SMin) => i16::MAX as u16 as u32,
                                    _ => i16::MIN as u16 as u32,
                                };
                                let id_k = self.konst(bits, x_ty);
                                let first = self.emit(r, Ty::BOOL, Op::Subgroup(SubgroupOp::Elect, vec![]));
                                self.emit(r, x_ty, Op::Select(first, id_k, n))
                            } else {
                                n
                            }
                        }
                        Ty::F16 if is_bitwise_or_lane => {
                            let b = self.emit(r, Ty::I16, Op::Conv(ConvOp::Trunc, y));
                            self.emit(r, Ty::F16, Op::Bitcast(b))
                        }
                        Ty::F16 => self.emit(r, Ty::F16, Op::Conv(ConvOp::F32ToF16, y)),
                        _ => y,
                    };
                    parts.push(if is_bool {
                        let z = self.konst(0, Ty::I32);
                        self.emit(r, Ty::BOOL, Op::Cmp(CmpOp::INe, narrowed, z))
                    } else {
                        narrowed
                    });
                }
                Ok(if parts.len() == 1 { parts[0] } else { self.emit(r, res, Op::Construct(parts)) })
            }
        }
    }

    /// `bool` as `i32` 0/1; other scalars unchanged.
    fn as_data(&mut self, r: &mut Region, x: ValueId) -> ValueId {
        if self.out.ty(x) == Ty::BOOL {
            self.emit(r, Ty::I32, Op::Conv(ConvOp::BoolToI, x))
        } else {
            x
        }
    }

    // ── Structurisation ─────────────────────────────────────────

    fn block_body(&mut self, r: &mut Region, b: B) -> Result<(), BuildError> {
        // One set for the whole function: this is what catches a merge that
        // `merge_of_staying` did not find.
        if !self.translated.insert(b) && !self.dup_ok.contains(&b) {
            return unsup(format!("block {b:?} reached on two structured paths (unstructured control flow)"));
        }
        let block = &self.f.blocks[&b];
        let n = block.insts.len() - terminator(block).is_some() as usize;
        for inst in &block.insts[..n] {
            self.inst(r, inst)?;
        }
        for (var, v) in self.pred_stores.get(&b).cloned().unwrap_or_default() {
            let val = self.vals.get(&v).copied()
                .ok_or_else(|| BuildError::Malformed(format!("phi predecessor value {v:?} missing")))?;
            let z = self.konst(0, Ty::I32);
            self.store_val_at(r, Space::Private(var), z, val)?;
        }
        Ok(())
    }

    /// Build the region that starts at `start` and ends on reaching `stop`,
    /// a `return`, or (inside `lp`) a back edge or exit edge.
    /// `loop_body` is true when `start` is `lp`'s own header.
    fn region(&mut self, start: B, stop: Option<B>, lp: Option<&LoopInfo>, loop_body: bool) -> Result<Region, BuildError> {
        let mut r: Region = vec![];
        let mut cur = start;
        let mut first = true;
        loop {
            if Some(cur) == stop {
                break;
            }
            if let Some(l) = lp {
                if cur == l.header && !(first && loop_body) {
                    Self::emit_void(&mut r, Op::Continue(vec![]));
                    break;
                }
                if Some(cur) == l.exit {
                    Self::emit_void(&mut r, Op::Break(vec![]));
                    break;
                }
                if let (Some(k), Some(sel)) = (l.extra.iter().position(|e| *e == cur), l.sel) {
                    let z = self.konst(0, Ty::I32);
                    let n = self.konst(k as u32 + 1, Ty::I32);
                    Self::emit_void(&mut r, Op::Store(Space::Private(sel), z, n));
                    Self::emit_void(&mut r, Op::Break(vec![]));
                    break;
                }
            }
            let entering_own = first && loop_body;
            first = false;
            if !entering_own {
                if let Some(inner) = self.loops.get(&cur).cloned() {
                    if let Some(sel) = inner.sel {
                        let z = self.konst(0, Ty::I32);
                        Self::emit_void(&mut r, Op::Store(Space::Private(sel), z, z));
                    }
                    let body = self.region(cur, None, Some(&inner), true)?;
                    r.push(Node::Loop { inits: vec![], params: vec![], body, results: vec![] });
                    let mut leaving: Vec<(spv::ValueId, u32)> = self
                        .escape
                        .iter()
                        .filter(|(_, (_, b))| inner.body.contains(b))
                        .map(|(v, (var, _))| (*v, *var))
                        .collect();
                    leaving.sort_by_key(|(v, _)| v.0);
                    for (v, var) in leaving {
                        match self.vals.get(&v).copied() {
                            Some(Val::V(x)) => {
                                let z = self.konst(0, Ty::I32);
                                let t = self.out.ty(x);
                                let y = self.emit(&mut r, t, Op::Load(Space::Private(var), z));
                                self.vals.insert(v, Val::V(y));
                            }
                            Some(Val::Ptr(Space::PhysicalGlobal, _)) => {
                                let z = self.konst(0, Ty::I32);
                                let y = self.emit(&mut r, Ty::I64, Op::Load(Space::Private(var), z));
                                self.vals.insert(v, Val::Ptr(Space::PhysicalGlobal, y));
                            }
                            Some(Val::Mat { cols, rows, data }) => {
                                let z = self.konst(0, Ty::I32);
                                let sc = self.out.ty(data[0]).scalar();
                                let mat = self.load_matrix_cols(&mut r, Space::Private(var), z, cols, rows, sc);
                                self.vals.insert(v, mat);
                            }
                            _ => {}
                        }
                    }
                    if let (Some(sel), Some(e)) = (inner.sel, inner.exit) {
                        // Go on at the exit the loop was left by: the
                        // exits' common post-dominator (in `lp`) is where
                        // the paths meet again.
                        let targets: Vec<B> = std::iter::once(e).chain(inner.extra.iter().copied()).collect();
                        let join = self.common_pdom(&targets, lp);
                        check_meeting(&self.succ, &targets, &targets, join, lp.map(|l| (l.header, &l.body)), &self.dup_ok)?;
                        let z = self.konst(0, Ty::I32);
                        let which = self.emit(&mut r, Ty::I32, Op::Load(Space::Private(sel), z));
                        let cases: Vec<(i64, B)> = inner.extra.iter().enumerate().map(|(k, b)| (k as i64 + 1, *b)).collect();
                        let tree = self.switch_chain(which, &cases, e, join, lp)?;
                        if join.is_none() && falls_through(&tree) {
                            return malformed(format!("loop at {:?}: an exit's code runs off its end with no block to go on at", inner.header));
                        }
                        r.extend(tree);
                        match join {
                            Some(b) => {
                                cur = b;
                                continue;
                            }
                            None => break,
                        }
                    }
                    match inner.exit {
                        Some(e) => {
                            cur = e;
                            continue;
                        }
                        None => break,
                    }
                }
            }
            self.block_body(&mut r, cur)?;
            let block = &self.f.blocks[&cur];
            match terminator(block).cloned() {
                Some(spv::Op::Return) => {
                    self.export(&mut r);
                    Self::emit_void(&mut r, Op::Return);
                    break;
                }
                Some(spv::Op::Discard) => {
                    Self::emit_void(&mut r, Op::Discard);
                    break;
                }
                Some(spv::Op::IgnoreIntersection) => {
                    Self::emit_void(&mut r, Op::IgnoreIntersection);
                    break;
                }
                Some(spv::Op::TerminateRay) => {
                    Self::emit_void(&mut r, Op::TerminateRay);
                    break;
                }
                Some(spv::Op::Branch(t)) => cur = t,
                Some(spv::Op::BranchCond { cond, t_block, f_block }) => {
                    let c = self.val(&cond)?;
                    let m = match self.merge_of(cur, lp) {
                        Some(b) => Some(b),
                        None => self.merge_of_staying(&[t_block, f_block], lp)?,
                    };
                    let then = self.region(t_block, m, lp, false)?;
                    let els = self.region(f_block, m, lp, false)?;
                    r.push(Node::If { cond: c, then, els, results: vec![] });
                    match m {
                        Some(b) => cur = b,
                        None => break,
                    }
                }
                Some(spv::Op::Switch { selector, cases, default }) => {
                    let sel = self.val(&selector)?;
                    let mut targets: Vec<B> = cases.iter().map(|(_, t)| *t).collect();
                    targets.push(default);
                    let m = match self.merge_of(cur, lp) {
                        Some(b) => Some(b),
                        None => self.merge_of_staying(&targets, lp)?,
                    };
                    let tree = self.switch_chain(sel, &cases, default, m, lp)?;
                    r.extend(tree);
                    match m {
                        Some(b) => cur = b,
                        None => break,
                    }
                }
                Some(other) => return unsup(format!("terminator {other:?}")),
                None => return malformed(format!("block {cur:?} has no terminator")),
            }
        }
        Ok(r)
    }

    /// Inputs and outputs of a graphics stage. Inputs become
    /// [`Space::Input`]; outputs become private variables, exported before
    /// every `return`.
    fn stage_io(&mut self, m: &spv::Module) -> Result<(), BuildError> {
        let f = self.f;
        let zero = self.konst(0, Ty::I32);
        let mut ins: Vec<(&spv::ValueId, &u32)> = f.input_varying_byte_offset.iter().collect();
        ins.sort_by_key(|(_, o)| **o);
        for (vid, off) in ins {
            let Some(vi) = m.vertex_inputs.iter().find(|v| v.offset == *off) else {
                return malformed(format!("input at byte offset {off} has no location"));
            };
            if let Some((cols, rows, elem @ (spv::VecElement::F32 | spv::VecElement::F16))) = vi.ty.matrix_shape() {
                let sc = if elem == spv::VecElement::F16 { Scalar::F16 } else { Scalar::F32 };
                let col_ty = Ty::V(sc, rows);
                let interp = if vi.flat || sc != Scalar::F32 {
                    Interp::Flat
                } else if vi.noperspective {
                    Interp::NoPerspective
                } else {
                    Interp::Smooth
                };
                let base_input = self.out.inputs.len() as u32;
                for c in 0..u32::from(cols) {
                    self.out.inputs.push(Input {
                        location: vi.location + c,
                        ty: col_ty,
                        interp,
                    });
                }
                self.vals.insert(
                    *vid,
                    Val::InputMat {
                        base_input,
                        cols,
                        rows,
                        col_bytes: u32::from(rows) * sc.bytes(),
                    },
                );
                continue;
            }
            let ty = map_ty(&vi.ty)?;
            let interp = if vi.flat || ty.scalar() != Scalar::F32 {
                Interp::Flat
            } else if vi.noperspective {
                Interp::NoPerspective
            } else {
                Interp::Smooth
            };
            self.out.inputs.push(Input { location: vi.location, ty, interp });
            self.vals.insert(*vid, Val::Ptr(Space::Input(self.out.inputs.len() as u32 - 1), zero));
        }
        let mut outs: Vec<(&spv::ValueId, &u32)> = f.output_varying_byte_offset.iter().collect();
        outs.sort_by_key(|(_, o)| **o);
        let add = |b: &mut Self, kind: OutputKind, ty: Ty| -> u32 {
            b.out.privates.push(ty.bytes());
            let var = b.out.privates.len() as u32 - 1;
            b.out.outputs.push(Output { kind, ty });
            b.out_vars.push(var);
            var
        };
        if self.out.stage == Stage::Vertex {
            let pos = add(self, OutputKind::Position, Ty::V(Scalar::F32, 4));
            self.out.privates.push(4);
            self.block_vars = Some((pos, self.out.privates.len() as u32 - 1));
        }
        for (vid, off) in outs {
            let Some(vy) = m.varyings.iter().find(|v| v.offset == *off) else {
                return malformed(format!("output at byte offset {off} has no location"));
            };
            let ty = map_ty(&vy.ty)?;
            let var = add(self, OutputKind::Location(vy.location), ty);
            self.vals.insert(*vid, Val::Ptr(Space::Private(var), zero));
        }
        if let Some(vid) = f.frag_depth_output {
            let var = add(self, OutputKind::FragDepth, Ty::F32);
            self.vals.insert(vid, Val::Ptr(Space::Private(var), zero));
        }
        if let Some(vid) = f.sample_mask_output {
            let var = add(self, OutputKind::SampleMask, Ty::I32);
            self.vals.insert(vid, Val::Ptr(Space::Private(var), zero));
        }
        Ok(())
    }

    fn switch_chain(&mut self, sel: ValueId, cases: &[(i64, B)], default: B, m: Option<B>, lp: Option<&LoopInfo>) -> Result<Region, BuildError> {
        let Some(((v, t), rest)) = cases.split_first() else {
            return self.region(default, m, lp, false);
        };
        let mut r = vec![];
        let k = self.konst(*v as u32, Ty::I32);
        let c = self.emit(&mut r, Ty::BOOL, Op::Cmp(CmpOp::IEq, sel, k));
        let then = self.region(*t, m, lp, false)?;
        let els = self.switch_chain(sel, rest, default, m, lp)?;
        r.push(Node::If { cond: c, then, els, results: vec![] });
        Ok(r)
    }
}

/// Build GIR for entry point `entry` of `m`.
///
/// Graphics stages need the frontend's `builtin_blocks` option when the
/// shader writes `gl_PerVertex` (glslang always declares it).
pub fn build(m: &spv::Module, entry: usize) -> Result<Function, BuildError> {
    let ep = m.entry_points.get(entry).ok_or_else(|| BuildError::Malformed("no such entry point".into()))?;
    let stage = match ep.stage {
        spv::ShaderStage::Compute => Stage::Compute,
        spv::ShaderStage::Vertex => Stage::Vertex,
        spv::ShaderStage::Fragment => Stage::Fragment,
        spv::ShaderStage::RayGeneration => Stage::RayGeneration,
        spv::ShaderStage::ClosestHit => Stage::ClosestHit,
        spv::ShaderStage::Miss => Stage::Miss,
        spv::ShaderStage::AnyHit => Stage::AnyHit,
        spv::ShaderStage::Intersection => Stage::Intersection,
        spv::ShaderStage::Callable => Stage::Callable,
    };
    let f = &m.functions[ep.function_index];
    let (x, y, z) = f.local_size.unwrap_or((1, 1, 1));
    let mut descriptor_arrays: Vec<DescriptorArrayDecl> = f
        .descriptor_arrays
        .iter()
        .map(|d| DescriptorArrayDecl {
            set: d.set,
            binding: d.binding,
            kind: match d.kind {
                spv::DescriptorArrayKind::Buffer => DescriptorArrayKind::Buffer,
                spv::DescriptorArrayKind::StorageImage => DescriptorArrayKind::StorageImage,
                spv::DescriptorArrayKind::CombinedImageSampler => DescriptorArrayKind::CombinedImageSampler,
                spv::DescriptorArrayKind::SampledImage => DescriptorArrayKind::SampledImage,
                spv::DescriptorArrayKind::Sampler => DescriptorArrayKind::Sampler,
                spv::DescriptorArrayKind::AccelerationStructure => DescriptorArrayKind::AccelerationStructure,
            },
            max_count: d.array_len,
        })
        .collect();
    descriptor_arrays.sort();
    descriptor_arrays.dedup();
    let mut b = Builder {
        f,
        out: Function {
            name: ep.name.clone(),
            stage,
            inputs: vec![],
            outputs: vec![],
            local_size: [x, y, z],
            types: vec![],
            privates: vec![],
            workgroup_bytes: f.workgroup_size,
            buffers: vec![],
            push_bytes: m.push_constants_size,
            descriptor_arrays,
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: true,
            body: vec![],
        },
        succ: HashMap::new(),
        ipdoms: Default::default(),
        loops: BTreeMap::new(),
        vals: HashMap::new(),
        prelude: vec![],
        consts: HashMap::new(),
        consts64: HashMap::new(),
        pred_stores: HashMap::new(),
        phi_var: HashMap::new(),
        escape: HashMap::new(),
        translated: HashSet::new(),
        dup_ok: HashSet::new(),
        out_vars: vec![],
        block_vars: None,
        ray_payloads: HashMap::new(),
        hit_attrs: HashMap::new(),
        callable_data: HashMap::new(),
        ray_queries: 0,
        rq_array_slots: HashMap::new(),
    };
    b.analyse()?;
    if matches!(stage, Stage::Vertex | Stage::Fragment) {
        b.stage_io(m)?;
    }

    let zero = b.konst(0, Ty::I32);
    let mut bufs: Vec<(u32, u32)> = f.ssbo_bindings.values().chain(f.ubo_bindings.values()).copied().collect();
    bufs.sort();
    bufs.dedup();
    b.out.buffers = bufs;
    for (vid, (set, binding)) in f.ssbo_bindings.iter().chain(f.ubo_bindings.iter()) {
        b.vals.insert(spv::ValueId(*vid), Val::Ptr(Space::Buffer { set: *set, binding: *binding }, zero));
    }
    for (vid, off) in &f.workgroup_var_offset {
        let o = b.konst(*off, Ty::I32);
        b.vals.insert(*vid, Val::Ptr(Space::Workgroup, o));
    }
    // Demote phis.
    let mut ids: Vec<&B> = f.blocks.keys().collect();
    ids.sort();
    for id in ids {
        for inst in &f.blocks[id].insts {
            if let (spv::Op::Phi(arms), Some(res)) = (&inst.op, &inst.result) {
                let bytes = spv_data_bytes(&res.ty)?;
                b.out.privates.push(bytes);
                let var = b.out.privates.len() as u32 - 1;
                b.phi_var.insert(res.id, var);
                for arm in arms {
                    b.pred_stores.entry(arm.from).or_default().push((var, arm.value.id));
                }
            }
        }
    }
    // Values that leave a loop.
    let mut def_block: HashMap<spv::ValueId, (B, spv::Type)> = HashMap::new();
    for (id, blk) in &f.blocks {
        for inst in &blk.insts {
            if let Some(res) = &inst.result {
                def_block.insert(res.id, (*id, res.ty.clone()));
            }
        }
    }
    let mut uses: Vec<(spv::ValueId, B)> = vec![];
    for (id, blk) in &f.blocks {
        for inst in &blk.insts {
            if let spv::Op::Phi(arms) = &inst.op {
                uses.extend(arms.iter().map(|a| (a.value.id, a.from)));
                continue;
            }
            let mut ops = vec![];
            inst.op.referenced_value_ids(&mut ops);
            uses.extend(ops.into_iter().map(|v| (v, *id)));
        }
    }
    uses.sort_by_key(|(v, b)| (v.0, b.0));
    uses.dedup();
    let loops: Vec<LoopInfo> = b.loops.values().cloned().collect();
    for (v, ub) in uses {
        let Some((db, ty)) = def_block.get(&v).cloned() else { continue };
        if matches!(
            ty,
            spv::Type::Pointer(sc, _)
                if !matches!(sc, spv::StorageClass::PhysicalStorageBuffer)
        ) || matches!(
            ty,
            spv::Type::Void
                | spv::Type::Image(..)
                | spv::Type::Sampler
                | spv::Type::SampledImage(..)
                | spv::Type::AccelerationStructure
                | spv::Type::RayQuery
        ) || b.escape.contains_key(&v)
        {
            continue;
        }
        if loops.iter().any(|l| l.body.contains(&db) && !l.body.contains(&ub)) {
            let bytes = spv_data_bytes(&ty)?;
            b.out.privates.push(bytes);
            b.escape.insert(v, (b.out.privates.len() as u32 - 1, db));
        }
    }
    let body = b.region(f.entry_block, None, None, false)?;
    let mut all = std::mem::take(&mut b.prelude);
    all.extend(body);
    b.out.body = all;
    Ok(b.out)
}

/// The frontend's canonical built-in block offsets
/// (`atrium_spv_frontend::interface::BUILTIN_BLOCK_*`; GIR does not depend
/// on the frontend crate, so they are repeated here).
mod block_offsets {
    pub const POINT_SIZE: u32 = 16;
}

#[cfg(test)]
mod exit_checks {
    use super::*;

    fn graph(edges: &[(u32, &[u32])]) -> HashMap<B, Vec<B>> {
        edges.iter().map(|(b, s)| (spv::BlockId(*b), s.iter().map(|x| spv::BlockId(*x)).collect())).collect()
    }

    fn ids(v: &[u32]) -> Vec<B> {
        v.iter().map(|b| spv::BlockId(*b)).collect()
    }

    /// 1 is a loop's header, 2 its body; it leaves to 3 (its merge) and 4
    /// (a `return`); both go on to 5, which returns.
    fn two_exits() -> HashMap<B, Vec<B>> {
        graph(&[(1, &[2, 3]), (2, &[1, 4]), (3, &[5]), (4, &[5]), (5, &[])])
    }

    #[test]
    fn exits_must_be_all_the_blocks_a_loop_leaves_to() {
        let (g, body) = (two_exits(), ids(&[1, 2]).into_iter().collect::<BTreeSet<B>>());
        let (h, m, r) = (spv::BlockId(1), spv::BlockId(3), spv::BlockId(4));
        assert!(check_exits(&g, h, &body, Some(m), &[r]).is_ok());
        assert!(check_exits(&g, h, &body, Some(m), &[]).is_err(), "the return's exit is missing");
        assert!(check_exits(&g, h, &body, Some(m), &[r, m]).is_err(), "named twice");
        assert!(check_exits(&g, h, &body, Some(spv::BlockId(2)), &[m, r]).is_err(), "inside the loop");
    }

    #[test]
    fn exits_must_meet_where_the_builder_says() {
        let (g, t, none) = (two_exits(), ids(&[3, 4]), HashSet::new());
        assert!(check_meeting(&g, &t, &t, Some(spv::BlockId(5)), None, &none).is_ok());
        // 4 goes to 5 without passing 3.
        assert!(check_meeting(&g, &t, &t, Some(spv::BlockId(3)), None, &none).is_err(), "a join one exit misses");
        assert!(check_meeting(&g, &t, &t, None, None, &none).is_err(), "they meet at 5");
        // Apart to the end: no join, and none may be claimed.
        let apart = graph(&[(3, &[5]), (4, &[6]), (5, &[]), (6, &[])]);
        assert!(check_meeting(&apart, &t, &t, None, None, &none).is_ok());
        assert!(check_meeting(&apart, &t, &t, Some(spv::BlockId(5)), None, &none).is_err());
        // Inside a loop around both (header 0): 4 leaves it, 3 goes round.
        let nested = graph(&[(0, &[3]), (3, &[0]), (4, &[7]), (7, &[])]);
        let body: BTreeSet<B> = ids(&[0, 3]).into_iter().collect();
        let around = Some((spv::BlockId(0), &body));
        assert!(check_meeting(&nested, &t, &t, None, around, &none).is_ok());
        assert!(check_meeting(&nested, &t, &t, Some(spv::BlockId(0)), around, &none).is_err());
    }

    /// A switch at 1 in a loop (header 0): 2 and 3 both leave to 9, outside
    /// it; 4 and 5 meet at 6, which goes round.
    #[test]
    fn arms_that_leave_to_one_exit_do_not_stay() {
        let g = graph(&[(0, &[1]), (1, &[2, 3, 4, 5]), (2, &[9]), (3, &[9]), (4, &[6]), (5, &[6]), (6, &[0]), (9, &[])]);
        let body: BTreeSet<B> = ids(&[0, 1, 2, 3, 4, 5, 6]).into_iter().collect();
        let chain = |b: u32, c: &[u32]| (spv::BlockId(b), ids(c));
        let (stay, m) = staying(&[chain(2, &[2]), chain(3, &[3]), chain(4, &[4, 6]), chain(5, &[5, 6])]).unwrap().unwrap();
        assert_eq!((stay.clone(), m), (ids(&[4, 5]), spv::BlockId(6)));
        let around = Some((spv::BlockId(0), &body));
        assert!(check_meeting(&g, &ids(&[2, 3, 4, 5]), &stay, Some(m), around, &HashSet::new()).is_ok());
        // Nobody meets, and one arm outside the loop altogether.
        assert_eq!(staying(&[chain(2, &[2]), chain(3, &[3]), chain(9, &[])]).unwrap(), None);
    }

    /// 1 switches to 2, 3 (meeting at 6) and 4, 5 (meeting at 7).
    #[test]
    fn two_groups_that_meet_apart_are_refused() {
        let chain = |b: u32, c: &[u32]| (spv::BlockId(b), ids(c));
        assert!(staying(&[chain(2, &[2, 6]), chain(3, &[3, 6]), chain(4, &[4, 7]), chain(5, &[5, 7])]).is_err());
        // Were 6 taken for all four, 7 would be reached from two regions.
        let g = graph(&[(2, &[6]), (3, &[6]), (4, &[7]), (5, &[7]), (6, &[]), (7, &[])]);
        let t = ids(&[2, 3, 4, 5]);
        assert!(check_meeting(&g, &t, &ids(&[2, 3]), Some(spv::BlockId(6)), None, &HashSet::new()).is_err());
        // The same inside a loop (header 0), where 6 and 7 go round.
        let g = graph(&[(0, &[2, 3, 4, 5]), (2, &[6]), (3, &[6]), (4, &[7]), (5, &[7]), (6, &[0]), (7, &[0])]);
        let body: BTreeSet<B> = ids(&[0, 2, 3, 4, 5, 6, 7]).into_iter().collect();
        assert!(check_meeting(&g, &t, &ids(&[2, 3]), Some(spv::BlockId(6)), Some((spv::BlockId(0), &body)), &HashSet::new()).is_err());
    }

    #[test]
    fn code_that_runs_off_its_end_is_seen() {
        let i = |op| Node::Inst(Inst { result: None, op });
        let arms = |then, els| Node::If { cond: ValueId(0), then, els, results: vec![] };
        let endless = |body| Node::Loop { inits: vec![], params: vec![], body, results: vec![] };
        assert!(falls_through(&[]));
        assert!(!falls_through(&[i(Op::Return)]));
        assert!(falls_through(&[arms(vec![i(Op::Return)], vec![])]));
        assert!(!falls_through(&[arms(vec![i(Op::Return)], vec![i(Op::Break(vec![]))])]));
        assert!(falls_through(&[endless(vec![i(Op::Break(vec![]))])]));
        assert!(!falls_through(&[endless(vec![i(Op::Return)])]));
    }
}
