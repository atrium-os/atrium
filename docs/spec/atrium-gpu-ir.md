# Atrium GPU IR (GIR) — the compiler core shared by GPU backends

**Status:** design, 2026-11-04. Refines §3 of
[`atrium-rdna4-vulkan-backend.md`](atrium-rdna4-vulkan-backend.md). The
user asked for a properly layered compiler core, like LLVM, that can target
more than one GPU architecture, instead of a one-shot lowering from the
frontend IR to RDNA4.

## 0. Decision

The shader compiler has three levels:

| Level | Crate | Shared by | Purpose |
|---|---|---|---|
| 1. Frontend IR | `atrium-spv-ir` / `atrium-spv-frontend` (exists) | CPU and GPU | SPIR-V parsed once; close to SPIR-V |
| 2. **GIR** | `atrium-gir` (new) | every GPU target | SSA with explicit regions, address spaces, uniformity; target-independent optimisation |
| 3. Machine layer | `atrium-rdna4-compiler` (first), `atrium-xe-compiler` (possible later) | one target each | instruction selection, register allocation, waits, hazards, encoding |

This is the shape of LLVM IR → MIR and of Mesa's NIR → backend IRs. We take
the shape, not the code. LLVM stays the documented fallback for the RDNA4
machine layer only (backend design §9).

## 1. Why a new level instead of compiling the frontend IR directly

The frontend IR is a faithful SPIR-V translation tuned for the CPU backends.
Three things are missing for GPUs, and the desktop shaders already hit all
three (measured 2026-11-04 on the four `op_*` compute shaders):

1. **Control flow is not reliably structured.** Header blocks carry `merge`
   ids that need not name a real block (op_rectangle: `IfHeader { merge: 11 }`,
   with no block 11), and op_glyph_run's `for` loop has no `LoopHeader` at all:
   it is a plain back edge 12 → 4. Divergent execution needs to know exactly
   where lanes reconverge, so GIR rebuilds the regions from the CFG itself.
2. **Variables are memory.** op_glyph_run keeps its loop counter in a
   `Function`-storage `LocalAlloc`, loaded and stored each iteration. A GPU has
   no cheap per-lane stack; this must become SSA (mem2reg) before register
   allocation.
3. **No notion of the wave.** Nothing says which values are the same for every
   lane (uniform: scalar registers on AMD, cheaper everywhere), which branches
   are divergent, or how wide a subgroup is.

Doing these once, in a target-independent IR, means a second GPU target only
writes level 3.

## 2. Which targets are realistic

| Vendor | ISA public? | Plan |
|---|---|---|
| AMD RDNA4 (GFX12) | Yes: machine-readable XML (MIT) + ISA guide | First target; R9700 is the oracle |
| AMD RDNA3 / older GCN | Yes, same XML family | Cheap follow-on if ever needed |
| Intel Xe / Xe2 | Yes: Intel PRMs | Possible second target; nothing scheduled |
| NVIDIA, Apple, Arm Mali, Qualcomm Adreno | No | Out of scope; GIR does not assume AMD, but no backend is planned |

GIR must therefore not bake in AMD facts: wave size, the scalar/vector
register split, descriptor formats and wait counters all live in level 3.

## 3. GIR data model

**Functions and regions.** A function body is a tree of regions, as in NIR:

```
Region  = [Node]
Node    = Block([Inst])
        | If   { cond: Value, then: Region, else: Region, results: [Phi] }
        | Loop { body: Region, results: [Phi] }      // exits via Break/Continue
Inst terminators inside regions: Break(depth), Continue(depth), Return
```

Every reconvergence point is explicit: the end of an `If`, the end of a
`Loop`. A divergent branch is lowered by the target from this tree, so no
backend reconstructs it. Values merged at the end of an `If`, and loop-carried
values, are `Phi`s that belong to the region node (loop phis at the head, if
phis at the end).

**Values.** SSA. Types: `bool`, `i32`/`u32`, `f32`, `f16`, `i64`/`u64`,
`f64`, plus `vecN<T>` for memory ops only. Arithmetic is scalarised when GIR
is built: both AMD and Intel run one lane per invocation, so a vector add is
N scalar adds. Loads and stores keep their width (a `vec4` load stays one
128-bit load).

**Per-value facts** filled by passes: `uniform` (same across the subgroup),
known constant, and known alignment for addresses.

**Memory and resources.** Address spaces: `Buffer(binding)`, `Push`,
`Workgroup` (LDS / SLM), `Private` (rare after mem2reg; scratch), `Image`.
Buffer access is `load(Buffer(b), byte_offset, width)`, never a raw pointer;
the target decides how `b` becomes an address or descriptor. Atomics carry the
SPIR-V scope and semantics. Builtins (`global_id`, `local_id`,
`workgroup_id`, `vertex_id`, `frag_coord`, …) are ops that the target maps to
its input registers.

**Subgroup ops** are first-class (`ballot`, `broadcast`, `reduce(add|min|…)`,
scans, shuffles, votes, `elect`; see §4), with the subgroup size a property
the target supplies (AMD 32 or 64, Intel 8, 16 or 32; fixed at 32 for now).
On RDNA4 votes and ballots are SALU ops on EXEC, broadcasts are
`v_readlane`/`v_readfirstlane`, shuffles are `ds_bpermute`, and reductions
and scans are a scalar loop over the active lanes (DPP is the planned
faster form).

## 4. Building GIR from the frontend IR

1. **CFG rebuild.** Successors from terminators only; the frontend's header and
   merge annotations are ignored.
2. **Loops.** Back edges from a DFS; natural loop bodies; one loop region per
   header. Irreducible control flow is rejected (SPIR-V forbids it).
3. **Reconvergence.** Each conditional branch's merge point is its immediate
   post-dominator within the enclosing loop. Early `return` inside an `if`
   becomes a `Return` terminator that the target lowers by removing lanes from
   the execution mask (op_rectangle and friends all have one).
   A `return` inside a loop of a called function is, once inlined, a branch
   out of the loop to the code after the call: a second loop exit. A loop's
   body stops at what its merge block (or an enclosing loop's) reaches
   without a back edge; a loop may have up to 8 exits. Leaving by an extra
   exit stores its number to a private selector and breaks; after the loop
   the selector picks the exit, and the paths rejoin at the exits' common
   post-dominator. A branch with no post-dominator in its loop (one arm
   leaves, as a `return` case in a `switch`) reconverges where the arms that
   stay meet (`merge_of_staying`). Tests: `atrium-gir/tests/loop_return.rs`
   (results per lane, lanes leaving by different exits in one wave).
   The builder checks its own answer against the CFG and refuses the shader
   (`Malformed`) rather than guess: every edge out of a loop goes to one of
   its named exits, every path from every exit reaches the block where they
   are said to meet, and with no such block no exit's code runs off its end.
   A branch or switch with no post-dominator is checked the same way: arms
   that leave the loop, even to one and the same exit, don't count as
   staying; every arm that stays must reach the block where they meet; no
   block before it is reached from two arms. Arms that meet in two separate
   groups are refused.
   The backstop for a merge `merge_of_staying` misses is `block_body`: it
   refuses any block emitted twice in the function unless it is in `dup_ok`.
   Its `translated` set must stay one set for the whole function, never one
   per region, or a missed merge would compile wrong instead of failing.
4. **Structurisation check.** If the CFG does not fit the region tree, fail
   loudly with the SPIR-V offset. No structuriser rewrites in V1: Slang's
   output is structured.
5. **Scalarise** arithmetic, **map** SSBO pointers to `Buffer(b)` + offset
   expressions, **map** builtins.

**Subgroups (2026-11-04).** The frontend's default still lowers every
`OpGroupNonUniform*` as if the subgroup had one invocation (Tier-2's model:
`WaveActiveSum(x)` becomes `x`). GPU users translate with
`Options { native_subgroups: true }` instead: each op becomes one frontend
`Op::Subgroup { op, args }` and the subgroup builtins (`SubgroupSize`,
`SubgroupLocalInvocationId`, `SubgroupId`, `NumSubgroups`) stay builtins, so
the CPU backends never see either. The builder maps them to GIR's
`Op::Subgroup`, scalarising vectors and passing `bool` data as `i32` (votes
and ballots keep `bool`). Supported: elect, all, any, all-equal, ballot,
broadcast, broadcast-first, shuffle, shuffle-xor/up/down, and reduce,
inclusive and exclusive scan over add, mul, min, max (signed, unsigned,
float) and and/or/xor. Not yet: clustered reductions, quad ops, ballot bit
queries, inverse ballot, the subgroup mask builtins. The subgroup size is
fixed at 32 (`SUBGROUP_SIZE`) until a target needs another.

Uniformity: votes, ballots, broadcasts and reductions are uniform whatever
their operands; elect, shuffles, scans and the subgroup invocation id are
divergent. Subgroup ops are not pure (they read the execution mask), so CSE
never merges them; DCE removes unused ones.

## 5. Passes (target-independent)

In order, each one small and testable on its own:

1. `mem2reg`: Function-storage locals with only constant indexing become SSA.
2. Constant folding and algebraic simplification (`x / 4` on `u32` → `x >> 2`;
   the desktop shaders do this sixteen times per invocation).
3. CSE (the shaders recompute the same `AccessChain` base repeatedly).
4. Dead code elimination.
5. **Uniformity analysis.** Divergent sources: invocation ids, atomic results,
   loads whose address is divergent, and values defined inside divergent
   control flow and used after it. Everything else is uniform. Conservative:
   a wrong "uniform" is silent corruption.
6. Address analysis: fold constant offsets into memory ops, record alignment.

Passes run to a fixed order, not a pass manager. A GIR verifier (SSA
dominance, region well-formedness, types) runs after each pass in debug and
test builds.

## 6. The target interface

```rust
pub trait Target {
    /// Subgroup sizes the target can run, preferred first.
    fn subgroup_sizes(&self) -> &[u32];
    /// Rewrite ops the target cannot do natively (e.g. 64-bit divide)
    /// into GIR it can, before code generation.
    fn legalize(&self, f: &mut gir::Function);
    /// Produce the binary and its metadata.
    fn compile(&self, f: &gir::Function, abi: &Abi) -> Result<Binary, Error>;
}
```

`Abi` says how resources and builtins reach the shader (which user registers,
which descriptor layout). `Binary` is the code plus register counts, scratch,
LDS size and the input layout the command builder needs.

## 7. The RDNA4 machine layer (level 3, first target)

`atrium-rdna4-compiler`:

1. **Instruction selection** from GIR into a machine IR of RDNA4 instructions
   on virtual registers of class SGPR, VGPR or lane mask. Uniform GIR values
   take SGPRs and scalar instructions; the rest take VGPRs.
2. **Control flow.** `If`/`Loop`/`Break`/`Return` → EXEC save, narrow and
   restore, with scalar branches to skip regions whose mask is empty; uniform
   conditions use plain scalar branches.
3. **Register allocation.** Linear scan over the linear order of the region
   tree, with liveness extended across loop back edges. Separate SGPR and VGPR
   pools. Written generic over register classes so an Intel backend can reuse
   it.
4. **Wait insertion** from the reviewed counter table (backend design §3.7).
5. **Hazard pass** from the hazard table (§3.8).
6. **Encode** with `atrium-rdna4-isa`.

### Packed position fetch on RDNA4

The opt-in compiler entry `atrium_rdna4_compiler::vertex_fetch::compile`
accepts one vertex-rate location-0 input from binding 0, with Vulkan format
`R32G32B32_SFLOAT`, attribute offset 0 and stride 12. GIR must declare a
three-component float input at that location. The default compiler entry
continues to require an explicit fetch layout when a vertex shader reads an
attribute.

A second checked layout interleaves the same XYZ input with a location-1
`R32G32B32A32_SFLOAT` colour at byte offset 12 and stride 28. The vertex
program uses the same live-lane address for the XYZ and RGBA loads, with
`GLOBAL_LOAD_B128` at the colour offset. A shader exporting the one smooth
vec4 receives the attribute-ring descriptor in s[8:11], the draw bases in
s[12:13], and the vertex buffer address in s[14:15]. The service checks the
full stride-28 range before submission.

The 64-bit buffer pointer occupies the last aligned user-SGPR pair, after
the existing draw bases, storage-buffer pointers and optional push pointer.
A position-only shader receives first vertex in s8, first instance in s9
and the pointer in s[10:11]. The pointer includes the binding's byte offset.
After the NGG live-vertex mask is active, `GLOBAL_LOAD_B96` reads XYZ at
`(v3 + first_vertex) * 12`. A load-counter wait precedes consumption.

A graphics service must validate the actual binding, allocation and
non-indexed draw with `vertex_fetch::draw_range` before installing that
pointer. The helper checks alignment, the complete byte extent and the
addressing limit. The compiler tests cover the loader graphics clear
example's passthrough shader, including emitted operands and position
export. Graphics submission and pixel readback through F6 are pending.

## 7a. Performance: where we can beat Mesa, and how we measure

The user's goal (2026-11-04): use the freedom from legacy and DRM shapes to
do better than Mesa. Mesa's ACO is a strong compiler (close to AMD's own),
so the plan does not rely on out-optimising it instruction for instruction.
It relies on what Mesa must keep general and we need not:

1. **Offline compilation of known shaders.** Bundle shaders are compiled
   ahead of time, so the machine layer may spend seconds per shader:
   exhaustive list scheduling, optimal register allocation for small
   kernels, and occupancy-driven tuning. A fast mode remains for runtime
   pipelines.
2. **One ABI owner.** For Atrium's own shaders, buffer addresses and small
   constants arrive in user SGPRs directly (no descriptor-set indirection,
   no descriptor loads); layouts are chosen to suit scalar loads.
3. **Submission without DRM.** GPU ABI v2.1 queues and doorbells replace the
   ioctl-per-submit and buffer-list validation path.
4. **A narrow subset** (`rdna4-vulkan-subset.md`): fewer generic paths and
   pessimistic fallbacks.

**Yardstick.** The R9700 box runs Ubuntu with Mesa, so every desktop shader
is timed through RADV/ACO and through our backend on the same card (shader
time from timestamps, plus instruction and register counts from both
disassemblies). Targets, in order: correct (G3); match ACO on the four desktop
compute shaders; then beat it where the four advantages apply. Results are
checked in next to the goldens.

## 8. Testing

* **GIR interpreter** (in `atrium-gir`): runs a GIR function for a whole
  workgroup with real subgroup semantics (lanes, divergence, reconvergence).
  It gives every oracle case its expected output without a hand-written
  reference, and it checks GIR against Tier-2, which runs the same SPIR-V
  through the frontend IR. A pass bug shows up as interpreter-before ≠
  interpreter-after.
* **R9700 and gpusim** run the RDNA4 binaries as before (backend design §6).
* Every pass has unit tests on small GIR functions built in code; the four
  desktop compute shaders and the 21 Tier-B compute examples are the
  integration corpus.

## 9. Milestones

| | Deliverable | Done when |
|---|---|---|
| G0 | This spec | Agreed |
| G1 | `atrium-gir`: data structures, verifier, builder from the frontend IR, interpreter | The 4 desktop compute shaders build into GIR and the interpreter matches Tier-2 on them |
| G2 | Passes: mem2reg, folding, CSE, DCE, uniformity | Interpreter results unchanged by every pass; op_glyph_run has no locals left |
| G3 | RDNA4 machine layer: isel, control flow, regalloc, waits, encode | The 4 desktop compute shaders match on the R9700 |
| G4 | Tier-B compute widening (push constants, LDS, subgroups, images) | The 21 examples match on the R9700 |

G1–G3 replace milestone M1 of the backend design; M2 onward are unchanged.

## 10. Open questions

* Should Tier-2 (CPU) eventually consume GIR too, running a subgroup as SIMD
  lanes the way lavapipe does? It would share the passes, but Tier-2 works
  today, so this waits until GIR is stable.
* Graphics stages (NGG vertex, fragment) add inputs, outputs and
  interpolation to GIR; designed when M4 starts, not now.
