# Columen findings register

Every finding against Columen's specs or code, from the adversarial review thread, from
the model and tests, or from anyone else. One row each; rows are never deleted. Rules in
[columen-engineering.md](../spec/columen-engineering.md) §6: no milestone closes with a
High finding open.

Status: **open** (not yet answered), **designed** (answered in a spec, not yet in code
or model), **fixed** (in code or model, with a test or proof), **rejected** (with the
reason).

## From the baseline spec review, 2026-12-18

Reviewer's full text: project files `reviews/columen/2026-12-18-baseline-spec-review.md`.

| id | sev | finding | status |
|---|---|---|---|
| H1 | high | `Seal` has no stated precondition: a surviving writable capability, CPU mapping or DMA mapping lets sealed content change after it was hashed | **fixed in the model** (kernel spec §3.6). Sealed is a state of the frame, set once, for the life of the object, not a separate object type. `Seal` is refused while any writable mapping exists, CPU or DMA, through any capability; afterwards no capability can map the frame writable, whatever its rights. Tests `a_sealed_frame_cannot_be_written_again_by_anyone`, `sealing_lasts_exactly_as_long_as_the_frame_object`, `a_mapping_in_a_cnode_being_destroyed_still_counts`; the random test keeps its own count of stores and checks no sealed frame ever changes. **Open part:** the window between removing a mapping and the last TLB or IOMMU forgetting it (C1-9, with H4) |
| H2 | high | the executable-or-writable rule and "revoke unmaps DMA" need to find a frame's mappings, but the spec had no reverse map | **fixed in the model** (kernel spec §3.6). One mapping per frame capability, recorded in the capability, so removing the capability removes the mapping without a search; three counts per frame (CPU writers, DMA writers, executors) answer "is it writable or executable anywhere" in one read (C1-8). Tests `a_frame_is_never_writable_and_executable_at_once`, `deleting_or_revoking_a_capability_removes_its_mapping`, `a_mapping_moves_with_its_capability`; the random test rebuilds the answer from its own record of mappings |
| H3 | high | trap dispatch removes the trap-page defence from every cell that uses it | **designed.** Off unless the manifest asks; the default FreeBSD personality does not use it (kernel spec §5.2) |
| H4 | high | one kernel lock, interrupts masked, and TLB-shootdown IPIs can deadlock; same for the live-update rendezvous | **fixed in the model for shootdown** (kernel spec §5.5; `columen-model` `cores.rs`): nobody waits holding the lock, a core waiting in the kernel serves invalidation requests, `unmap` waits without the lock. Every interleaving of two and three cores enumerated (`tests/cores.rs`): no deadlock, and the design as first written (holder waits, spinners do not poll) does deadlock in the same check. **Open part:** the live-update rendezvous, which must follow the same two rules and is not modelled |
| H5 | high | revoking a lent SchedContext must not wait on the server | **designed.** Completes in the kernel; the fault is a notice (kernel spec §6.2) |
| M1 | med | the "no SMT sharing across personas" rule needs a domain label in the kernel | **open** |
| M2 | med | "a passing proof is sound" ignores `assume`, `external_body` and trusted specs | **designed.** Trusted-base ledger counted in CI (engineering §4.4) |
| M3 | med | badge minting and re-badging rules; one principal table in every server leaks all principals | **partly fixed.** The model allows a badge to be set once and never changed (tests `mint_badges_once...`). Scoping the principal table per server: **open** |
| M4 | med | a fault with no fault endpoint or no waiting receiver was undefined | **designed.** Kernel spec §4.3 |
| M5 | med | object and method counts were wrong | **fixed** in kernel spec §1 and §4.2; the ABI crate becomes the single list |
| M6 | med | live update: interrupts and IOMMU faults during the rendezvous; rollback cannot undo replies already sent | **open** |
| L* | low | low items in the reviewer's file | **open**, taken with the section each touches |

## From building the capability-space model, 2026-12-18

| id | sev | finding | status |
|---|---|---|---|
| F1 | high | a revoke could destroy the CNode holding the slot being revoked; the slot's remaining descendants were then handed to its parent and survived | **fixed** in the model by marking the slot under revoke (test `a_revoke_completes_even_if_it_destroys_its_own_slot`, which fails without the mark); kernel spec §3.3 |
| F2 | med | with a parent pointer in every slot, `Move` and the reparenting in `Delete` cost time proportional to the number of children, breaking the bounded-step rule | **fixed**: links are first child, next, and a `prev` that doubles as the parent link; every step is O(1) (kernel spec §3.3) |
| F8 | high | found while fixing C1-1: passing a deleted capability's children to its parent took one step per child. Capabilities in a CNode being destroyed need not derive from anything under revoke, so a cell could keep adding children to them and keep the destroyer busy for ever | **fixed**: a slot knows both ends of its list of children, so all children pass up in one step (test `deleting_a_capability_with_many_copies_takes_one_step`; bound checked by `a_revoke_finishes_whatever_others_do`) |
| F3 | med | the spec said "no reference counts" but the kernel must know when the last capability to an object goes | **fixed** as a per-object capability count, checked by the invariants; spec corrected |
| F4 | low | the invariant check wrongly rejected an object that fills its untyped exactly | **fixed** (found by the random tests; test `an_object_may_fill_its_untyped_exactly`) |
| F5 | med, raised to high by C1-1 | a revoke can be kept from finishing by another thread deriving from the descendants while it runs | **fixed**, see C1-1 |
| F6 | low, raised to high by C2-2 | a preempted revoke that is never resumed leaves its slot marked, and since C1-1's fix that stops all derivation from the object | **fixed**, see C2-2: the kernel gives a revoke up when its thread is suspended or destroyed (`abort_revoke`) |
| F7 | low | the model's `retype` searches the object table, which is not constant-time | **not a kernel issue**: the table is a model abstraction; the kernel creates objects in place |

## From the review of change set 1 (3c5430a..fb7563b), 2026-12-18

Reviewer's full text and probes: project files `reviews/columen/2026-12-18-cs1-review.md`
and `cs1-probe.rs`.

| id | sev | finding | status |
|---|---|---|---|
| C1-1 | high | a cell being reclaimed can keep the revoke from finishing by retyping from its own untyped between the revoker's steps | **fixed** in the model, reworked after C2-1 and C2-2. A count of revokes in progress on each object; `copy`, `mint` and `retype` refuse while the object, or an untyped object it was made from, has one, and nothing can be put into a CNode made from it. Tests `a_revoke_cannot_be_outrun_by_the_cell_being_reclaimed`, `nothing_is_put_into_a_cnode_under_revoke`, `a_revoke_finishes_whatever_others_do`, invariant `DerivedDuringRevoke`. Kernel spec §3.3 |
| C1-2 | high | one kernel-wide destruction queue: whoever calls next pays for another cell's delete | **fixed** in the model. No queue. The last capability to a CNode stays in its slot as a zombie; only its deleter, or a revoke above, does the work. `copy`, `mint`, `move` and `retype` take no budget at all. Tests `an_unfinished_delete_costs_nobody_else`, `whoever_revokes_above_an_unfinished_delete_finishes_it`, `cnodes_that_hold_each_other_are_destroyed_together`, `a_destruction_takes_over_one_it_finds_inside`, `taking_over_a_destruction_releases_what_it_had_set_aside`, `an_abandoned_destruction_is_still_reclaimed_from_above`. Not done: a per-CNode occupancy count to skip empty slots (the cost is the deleter's own) |
| C1-3a | med | revocation completeness was not an invariant | **fixed**: ghost creation stamps and a stamp on the revoke mark; invariant "no capability to the object, or to anything made from its memory, is younger than the mark" |
| C1-3b | med | the carve rule accepted an object hanging under a capability to an outer untyped, where revoking its own untyped misses it | **fixed** by changing the rule, not only the check: deleting an untyped capability now deletes what was made through it. Invariant requires the immediate untyped, except for capabilities already on their way out (zombies, and what a running revoke has pulled up). Tests `deleting_an_untyped_capability_deletes_what_was_made_through_it`, `an_object_under_the_wrong_untyped_is_caught` |
| C1-3c | med | no property that an operation creates no authority | **partly fixed** as state invariants: a child is a narrowed copy of its parent or made from its parent's untyped; a child is younger than its parent; every capability to carved memory has a parent. A transition-level statement (every capability after a step existed before or is a narrowing or a fresh object) is **open**, for the Verus refinement |
| C1-3d | med | boot objects not checked for overlap | **fixed** (`overlapping_boot_objects_are_caught`) |
| C1-3e | med | the test oracle used the links under test | **fixed**: the random tests keep their own record of every derivation, built from operation results only, and compare the model's parents and what every revoke leaves against it |
| C1-4 | med | revoking one copy of an untyped capability does not reclaim what a sibling copy made | **documented** as the rule (kernel spec §3.3 limits; test `revoking_one_copy_of_an_untyped_capability_leaves_its_siblings_objects`). The "deleting the original splits the authority" half is gone: deleting the original now takes the copies' objects with it. System spec §4 still to say the memory manager revokes the capability it kept: **open** |
| C1-5 | med | H5's fix lets a client drain a server's emergency budget by revoking its own SchedContext in mid-call | **open**, for the IPC model: per-call abort budget charged to the client, Reply objects with a generation |
| C1-6 | med | §5.2 claimed the trap page stops reused code | **fixed** in the text: hardening against injected code only |
| C1-7 | med | one cell's fault flood can starve everyone's page faults at the memory manager | **open**, for the system spec: a fault endpoint per cell or round-robin by badge |
| C1-8 | med | the H2 proposal (find mappings by walking caps) is unbounded and races `Seal` | **fixed in the model**: per-frame counts, nothing is walked. The memory manager's writable master stays a capability with the write right, but a sealed frame refuses every writable mapping, so the right is dead for that frame. The race with another core is C1-9: **open** |
| C1-9 | med | the H4 proposal needs a pending-shootdown state that `Seal`, `MapExec` and memory reuse wait on | **fixed in the lock and shootdown model** (kernel spec §5.5 rules 3 and 4): a removed mapping counts until every core has answered; `seal` and writable or executable `map` wait for it without the lock. In every reachable state no TLB holds a translation the kernel does not know of, and no sealed frame is writable in any TLB. **Open part:** the capability model's counts still drop at `unmap` (the two models are not joined), and the IOMMU is not modelled |
| C1-10 | low | the Kani harnesses could pass while proving nothing | **partly fixed**: `kani::cover!` for the states that matter, boot failure is now a failure, the ledger lists the bounds. Still **not run** |
| C1-11 | low | no interleaving in the revoke test; the gate counted results, not names | **fixed**: see C1-1; `columen-check.sh` now requires every `#[test]` in the sources to appear by name as passed (positive control done) |
| C1-12 | low | u32 counts; uncollected CNode cycles; "the model is the authority" makes model bugs normative | counts: **open** (u64 in the kernel). Cycles: **documented** (§3.3 limits). Authority: **accepted**, engineering §7 now says a difference between prose and model is a finding |

Findings made while fixing these: F8 above, and three limits written into kernel spec
§3.3 (unfinished revoke of a stopped thread; a cell that deletes its own way to its
CSpace; uncollected cycles).

Mutation check of this change set: ten faults planted in the model one at a time
(derivation ignoring a revoke, in `copy` and in `retype`; the block not following untyped
parents; an own zombie dropped from the tree; an untyped delete passing children up;
revoke without the right; a wrong link when passing children up; a set-aside CNode
leaked; a zombie left usable; `move` forgetting the last child). The tests caught all
ten. Two were missed at first and got tests.

## From the review of change set 2 (fb7563b..ffd80af), 2026-12-18

Reviewer's full text and probes: project files `reviews/columen/2026-12-18-cs2-review.md`
and `cs2-probe.rs`. The reviewer found no fault in the destruction code (zombies,
adoption, husk) and confirmed the CS1 attacks no longer work. The fix for C1-1 had two
new faults of its own.

| id | sev | finding | status |
|---|---|---|---|
| C2-1 | high | a revoke higher up pulled capabilities up beneath itself; a revoke lower down then returned Done while a capability it had delegated survived and still worked. The test oracle had an exemption that hid it | **fixed** by taking the cause away. A revoke removes leaves first and moves nothing; it finds the next leaf by walking down, which is bounded because a capability can be at most 64 derivations deep (`MAX_DEPTH`, new error `TooDeep`). The oracle's exemption is gone, and it now checks that every capability hangs under the nearest surviving capability it came from, exactly. Tests `a_revoke_that_stops_early_leaves_the_rest_where_it_was`, `a_chain_of_derivations_has_a_limit`, Kani harness `nested_revokes_in_any_order` (not run). Cost: the depth limit, see kernel spec §3.3 |
| C2-2 | high | an unfinished revoke stopped derivation for every holder at no cost: (a) deleting an untyped copy raised the mark without the right; (b) clients' capabilities kept the right by default and the mark went up before the first step was paid; (c) a cell can stop its own thread in mid-revoke | **fixed**. (a) `Retype` needs the Revoke right, so nothing can hang beneath an untyped capability that lacks it, and deleting such a capability raises no mark. (b) `Mint` never passes the right on, and a step is paid before the mark goes up. (c) `abort_revoke`: the kernel gives a revoke up when its thread is suspended or destroyed; safe because nothing was moved. Deleting a marked capability ends its revoke and passes the rest up. Tests `a_client_cannot_stop_the_server_minting`, `an_untyped_capability_without_the_owners_right_cannot_stop_anyone`, `a_stopped_revoke_is_given_up_and_the_others_carry_on`, `deleting_a_capability_ends_its_revoke_and_passes_the_rest_up`. **Not taken:** giving a revoke up when the thread runs out of budget, because then the cell being reclaimed gets its turn between the revoker's steps and C1-1 is back. **Left, stated in the spec:** parties who were each given the Revoke right on one object can hold each other up while their thread is alive; a holder above can always end it. The thread side of `abort_revoke` is modelled with threads: **open** |
| C2-3 | med | the work of a revoke could grow after it began: a holder moved an outside untyped capability into a CNode that was going to be destroyed | **fixed** for what the reviewer showed: `copy`, `mint`, `move` and `retype` refuse a destination in a CNode made from memory under revoke. The claim is corrected in the spec: a holder can still add to its *own* objects that it had tied to the doomed CNodes beforehand, up to the memory it owns. A test that asserts the bound in terms of the revoked memory needs a closure oracle: **open**; the existing test only shows termination |
| C2-4 | med | the Verus proof covers `place` only, and the ledger said a little more | **fixed in part**: `retype` now refuses objects larger than the untyped before the arithmetic, so the model only uses it inside the proof's precondition; the ledger says what the overlap claim leans on and that the watermark reset is not proved; the assumption counter also counts `assume_specification` and `verifier::external*` and `trusted`. A side-by-side test of `place` and the model's copy: **open** until `columen-core` is in Verus |
| C2-5 | med | copies kept the Revoke right by default | **fixed**: see C2-2 (b); `Rights::SHARED` is the default mask for the ABI |
| C2-6 | low | Kani still unrun; the harness is too small to reach adoption with a husk | **open**. A harness for nested revokes is written; one for nested destruction is still to write. None run |
| C2-7 | low | `blocked` relies on a child untyped being strictly smaller than its parent, which was not an invariant | **fixed**: now checked in `check_memory` |
| C2-8 | low | a zombie stays for ever if its deleter stops | **documented** (kernel spec §3.3 limits); a revoke from above finishes it. No abort is possible for a destruction |

Mutation check of this change set: sixteen faults planted one at a time (derivation
ignoring a revoke on the source, or a doomed destination, in `copy`, `move` and `retype`;
`retype` without the owner's right; `mint` keeping the right; the mark raised before it
is paid for; the depth not counted, or not limited; an abort that does nothing; an
untyped delete passing children up; revoke without the right; the block not following
untyped parents; an own zombie dropped from the tree; a set-aside CNode leaked). The case
tests caught all sixteen.

## From the review of change set 3 (ffd80af..a352fac), 2026-12-18

Reviewer's full text and probe: project files `reviews/columen/2026-12-18-cs3-review.md`
and `cs3-probe.rs`. No High finding: C2-1 is confirmed fixed, and the leaf-first revoke
and the depth limit held against the reviewer's probes.

| id | sev | finding | status |
|---|---|---|---|
| C3-1 | med | a plain `Copy` with a full mask still passed the Revoke right, so a careless server gave every client the means to stop it | **fixed**: `copy` never passes the right, whatever the mask; `copy_owner` is the separate, explicit operation that can. Test `a_plain_copy_never_passes_on_the_owners_right` |
| C3-2 | med | a thread can stop for good without being suspended or destroyed (SchedContext unbound, no refill, outranked), and keeps its revoke; and a marked slot could be moved, leaving the kernel's record of it stale | **fixed in part**. `move` refuses a slot with a revoke in progress (test `a_capability_in_the_middle_of_a_revoke_cannot_be_moved`). The spec (§3.3) now defines when a revoke is given up in terms the kernel can check: thread suspended or destroyed, SchedContext unbound or destroyed, the thread starts another revoke, the slot goes. A thread that has a budget and is merely outranked keeps it; that can only happen between co-owners, and a holder above ends it. **Open:** the thread side is prose until the model has threads |
| C3-3 | med | destroying the CNode that holds the revoker's slot cancels the revoke; the revoker only sees `InvalidSlot` | **documented** as the rule (§3.3): that error on a revoke means "not finished". A manager keeps the capability it revokes through where nobody else can destroy it. Covered by `a_revoke_completes_even_if_it_destroys_its_own_slot` for the revoker's own doing |
| C3-4 | med | the depth limit of 64 depends on how IPC passes capabilities on | **decided** (§3.3): a capability the sender gives away is moved, which costs no depth; only a sender that keeps its own copies. Budget written down. **Modelled** in change set 42 (`ipc.rs`: a move costs no depth, a copy one level; test `moving_along_a_chain_costs_no_depth_and_copying_does`) |
| C3-5 | low | the tight bound test for C2-3 is still missing | **open** |
| C3-6 | low | Kani still not run | **open**; needs the Mac |

Model of frames, mappings and sealing (same change set as these fixes). Design changes
against revision 2 of the spec, each a finding of its own:

- **Sealed is not an object type.** It is a permanent state of a frame. Revision 2 had
  `Frame.Seal` produce a Sealed object and never said what became of the frame
  capabilities that already existed. The object count goes from 12 to 11.
- **`ExecGrant` has two forms.** Unbound: only sealed frames, in any address space
  (the verifier's). Bound once to an address space: only there, and there also frames
  that are not sealed (a JIT's, a build cell's). Revision 2 said "limited to its
  address space" without a mechanism.
- **A device that can write a frame is a writer** for the executable-or-writable rule
  and for `Seal`.
- **A mapping into a destroyed address space still counts** until its capability is
  unmapped or deleted, so the counts never need a walk when an address space goes.

Mutation check of this change set: twenty faults planted one at a time (`Seal` ignoring
CPU writers, or DMA writers, or the write right; a writable mapping ignoring the seal, or
executable mappings, or the write right; an executable mapping ignoring CPU writers, or
DMA writers, or allowed in a DMA domain, or with no grant check; an unbound grant
allowing unsealed frames; a bound grant working anywhere; a grant bound twice; a mapping
outliving its capability; a second mapping through one capability; a store through a
read-only mapping, or into a destroyed address space; unmap not lowering the count; a
plain copy keeping the Revoke right; a marked slot moved). The case tests caught all
twenty. Of ten of them tried against the random tests alone, eight were caught; the two
missed (an executable mapping ignoring DMA writers, an unbound grant allowing unsealed
frames) need a state the random mix reaches too rarely, so for those two the case tests
are the only guard.

## From the review of change set 4 (a352fac..c8a831d), 2026-12-18

Reviewer's full text and probes: project files `reviews/columen/2026-12-18-cs4-review.md`
and `cs4-probe.rs`. The frame rules themselves held (counts, the `Seal` precondition,
one mapping per capability; no state inherited when sealed memory is reused). The faults
were in who can get an ExecGrant and in what binding one did.

| id | sev | finding | status |
|---|---|---|---|
| C4-1 | high | any cell could `Retype` an ExecGrant from its own memory, seal its own frame and run it, or bind a second grant and run unsealed code: `jit` for everyone, no verifier | **fixed**. Control objects (ExecGrant, new IommuControl) are made at boot only (`boot_full`) and `retype` refuses them; a DMA domain needs the IommuControl capability (`make_dma_domain`). Invariant `ControlObject`: no control object has an untyped parent. The random test asserts that retyping one never succeeds and that every ExecGrant capability names the boot object. Test `control_objects_cannot_be_made_from_untyped_memory` |
| C4-2 | high | `bind_grant` wrote the binding into the shared object: a holder of a copy of the verifier's grant bound it to its own address space, stopping signed code loading and running unchecked code | **fixed**. The binding is in the capability. `bind_grant` makes a bound child and leaves every other capability as it was; copies inherit the binding (invariant `Binding`); binding needs the write right and the Revoke right, which a plain copy never has; the bound capability carries the read right only. Tests `binding_a_grant_changes_nobody_elses_grant`, `executable_mappings_need_a_grant_that_fits`; the random test keeps its own record of which capability was bound to what and checks every executable mapping against it |
| C4-3 | med | `Seal` needed only the write right and is permanent for every holder: a peer with a shared writable copy could seal the owner's frame | **fixed**: `seal` needs the Revoke right too. Test `only_the_owner_can_seal`. Consequence for the system design, in §3.6: the memory manager hands a cell its own frames with `CopyOwner` |
| C4-4 | med | kernel writes (IPC buffer, fault messages) are not counted | **spec** (§3.6): `SetIPCBuffer` counts as a writer. **Open** in the model until it has threads |
| C4-5 | med | a stale mapping into a destroyed address space blocks `Seal` and executable maps while its holder keeps the capability | **documented** (§3.6); a revoke from above is the remedy |
| C4-6 | low | §3.6 was placed inside §4 | **fixed** |

Why the tests missed C4-1 and C4-2: the generator and the fixtures made grants by
`retype`, as an attacker would, and no test asked who was *allowed* to. The oracle
checked what a grant did, not where it came from. It now checks both.

Mutation check of this change set: eleven faults planted one at a time (`retype` making
control objects, or DMA domains; binding without the owner's right; a bound capability
keeping all rights; a copy of a bound grant coming out unbound; sealing without the
owner's right; a DMA domain made without the control capability's right, or with a
capability of the wrong kind; a bound grant working anywhere; an unbound grant allowing
unsealed frames; binding a bound grant). The case tests caught ten. The eleventh cannot
be observed: a bound capability never has the rights binding needs, so the check it
removes is a second guard, and stays. The random tests alone caught six of the seven
they were tried against (not: binding without the owner's right), including the two the
last round's random tests had missed.

## From the review of change set 5 (c8a831d..fb11339), 2026-12-18

Reviewer's full text and probes: project files `reviews/columen/2026-12-18-cs5-review.md`
and `cs5-probe.rs`. C4-1, C4-2 and C4-3 confirmed fixed.

| id | sev | finding | status |
|---|---|---|---|
| C5-1 | high | an unbound grant mapped any sealed frame executable; any cell can seal its own frame, and any holder of the grant could copy it on, so every copy was a verifier. Also undecided: who maps program images | **fixed**, with a change of design (kernel spec §3.5). The grant no longer maps anything. `endorse(frame, grant, dst)` makes a frame capability with the new Exec right, only for a sealed frame and only with an unbound grant; an executable mapping needs that right, or a bound grant that fits. The Exec right stays on every copy and exists only on sealed frames (invariant `Endorsement`). An unbound grant is copied only by its owner. The memory manager maps images with endorsed capabilities, so the verifier is out of the fault path. Tests `only_what_the_verifier_endorsed_runs`, `executable_mappings_need_a_grant_that_fits`; the random test records which capabilities were endorsed and checks every executable mapping and every Exec right against that. **Limit, stated:** an endorsement hangs under the frame capability, so the verifier cannot withdraw one |
| C5-2 | med | an executable mapping needed only the read right: a JIT cell with a read share could run someone's frame and keep its writer out | **fixed**: running an unsealed frame needs the write right on it. Test `a_reader_cannot_lock_the_writer_out_by_running_the_frame` |
| C5-3 | med | `make_dma_domain` is a placeholder: nothing ties a domain to a device | **open**, for the DMA model: `Attach` needs a device-function capability, one domain per function, interrupt remapping modelled with it |
| C5-4 | low | say what a ring's server does when the owner seals it | **documented** (§6.4) |

Mutation check of this change set: seven faults planted one at a time (the grant passed
on by a non-owner; an unsealed frame endorsed; endorsing with a bound grant, or with a
grant lacking the read right; the endorsement lost on copy; a reader running an unsealed
frame; an executable mapping needing nothing). The case tests caught six at first and
all seven after one assertion was added. The random tests alone caught all four they
were tried against.

## From the review of change set 6 (fb11339..abf70e7), 2026-12-18

Reviewer's full text and probe: project files `reviews/columen/2026-12-18-cs6-review.md`
and `cs6-probe.rs`. No High finding; C5-1 and C5-2 confirmed fixed.

| id | sev | finding | status |
|---|---|---|---|
| C6-1 | med | the Exec right followed every copy of an endorsed frame, including read-only data shares, and survived the revoke of the grant: a compromised key or a vulnerable release kept running wherever the block had been shared | **fixed**, design changed again (kernel spec §3.5). The endorsement is on the grant side: `endorse` makes an *exec ticket*, a child of the verifier's grant naming one frame object by number and birth stamp. An executable mapping needs a read capability to the frame and a ticket for it (or a bound grant). `Rights::EXEC` is gone. Revoking the grant removes every ticket. Tests `only_what_the_verifier_endorsed_runs`, `a_ticket_does_not_outlive_its_frame`. **Limits, stated:** existing mappings are not removed by revoking the grant; withdrawal is all or nothing (the root task revokes its grant, which also removes the bound grants); withdrawing one manifest's tickets is **open** |
| C6-2 | med | the invariants did not check where the Exec right came from; only the random test's own record caught a planted fault | **moot**: the right no longer exists. The lesson stands for tickets: invariants `Binding` and `Endorsement` check that a ticket is only on a grant capability, is inherited unchanged, and names a sealed frame or one that is gone; provenance is still only in the random test's record |
| C6-3 | low | moving a mapped capability to another cell hands over a mapping in the sender's address space | **spec** (§3.3): a transfer over IPC unmaps first. **Modelled** in change set 42, also for a ticket or bound grant that a mapping runs through |
| C6-4 | low | Kani has never been compiled, six change sets on | **open**. No Kani in the cloud session; the harness must at least be built with `cargo kani --only-codegen` on the Mac before the next model module |
| C6-5 | low | record that the root task never makes a second owner of the grant | **documented** (§3.5) |

Mutation check of this change set: seven faults planted one at a time (a ticket good for
any frame; a ticket outliving its frame object; an unsealed frame endorsed; endorsing
with a ticket; a ticket lost on copy; the unbound grant mapping sealed frames by itself;
the grant passed on by a non-owner). The case tests caught all seven; the random tests
alone caught the three they were tried against.

## From the review of change set 7 (abf70e7..82af235), 2026-12-18

Reviewer's full text and probes: project files `reviews/columen/2026-12-18-cs7-review.md`
and `cs7-probe.rs`. No High finding; C6-1 and C6-2 confirmed fixed; the owner-check
bypass for tickets and stale tickets were attacked and held.

| id | sev | finding | status |
|---|---|---|---|
| C7-1 | med | after the grant was revoked the ticket was gone but the executable mapping made with it stayed, and the loaded code is what matters | **fixed**: an executable mapping records the ticket or bound grant that allowed it and that capability records the mapping (one mapping per ticket capability). Removing the capability removes the mapping in the same step; `move` keeps the two tied. Invariant in `check_frames` (both directions). Tests `withdrawing_a_ticket_unmaps_what_it_allowed`, `withdrawing_a_bound_grant_unmaps_generated_code`; the random test expects a mapping exactly as long as both its capabilities live |
| C7-2 | med | per-key withdrawal already works with owner's copies kept by the root task, but the spec said it did not; and deleting the verifier's handle leaves its tickets alive | **documented** (§3.5): the per-key layout, and withdraw by revoke, never delete. My statement in the last change set was wrong |
| C7-3 | low | say who holds tickets | **documented** (system spec §2 table): the memory manager and the loaders |
| C7-4 | low | Kani precondition | **open**, as C6-4 |

Mutation check of this change set: five faults planted one at a time (a ticket removed
and its mapping left; many mappings through one ticket; a moved frame, or a moved ticket,
losing the link; unmap leaving the ticket taken). The case tests caught all five. The
random tests caught the first and missed the third when tried alone: they rarely move a
capability that is mapped executable.

## From the review of change set 8 (82af235..31fb3b2), 2026-12-18

Reviewer's full text and probes: project files `reviews/columen/2026-12-18-cs8-review.md`
and `cs8-probe.rs`. No High finding; C7-1 confirmed fixed. Tickets in dying CNodes,
the revoke budget, cross-cell moves and deletes during a revoke, pinning and zombies
were attacked and held. **The frame model is frozen here** until the Kani harness has
been built and run (C6-4); the reviewer agrees.

| id | sev | finding | status |
|---|---|---|---|
| C8-1 | med | one executable mapping per ticket means one ticket capability per code page per address space (about 2,500 for a 10 MB program), and one bound-grant capability per JIT page | **fixed by design** (2026-12-19, kernel spec §3.5, §3.6; corrected after the review of change set 17, below): a frame is any power of two from 4 KiB to one large page (2 MiB), mapped whole in at most 256 page-table entries; a program segment is a few such frames, so a 10 MB program needs about 20 to 25 tickets instead of 2,500. In the model (`retype` of a frame takes a size; test `a_large_frame_is_one_frame_with_one_seal_and_one_ticket`). Cost moved to the memory manager, which needs contiguous memory; measured at M3 |
| C8-2 | low | the random generator rarely moves a capability that is mapped executable | **fixed**: the frame-heavy mix now does so on purpose; the planted fault it had missed (a moved frame losing its ticket link) is caught by the random tests alone |
| C8-3 | low | say that an abandoned destruction keeps executable mappings until a revoke from above | **documented** (§3.6) |

## From the first Kani run (review of C6-4 and C7-4), 2026-12-19

Reviewer's full text: project files `reviews/columen/2026-12-19-kani-run.md`. The
reviewer installed Kani in a cloud session and ran the harnesses on main 753c265; the
Mac was not needed.

| id | sev | finding | status |
|---|---|---|---|
| K-1 | high (process) | the two Kani harnesses that carried the bounded claims cannot finish: CBMC runs out of memory (14 GB) in symbolic execution, even for one operation | **method changed**. Confirmed here: a one-operation harness with a concrete slot list and five concrete worlds also ran out of memory after 9 minutes. The claim "every short sequence with every argument keeps every invariant" is now checked by exhaustive enumeration in plain Rust (`model/tests/exhaustive.rs`, in the gate): about 363,000 distinct states since change set 10, no violation. It also checks what the Kani harnesses did not: a refused operation changes nothing, and step rules about who may do what (part of C1-3c). Kani keeps the two proofs it finishes: boot keeps the invariants (3053 checks) and rights only narrow. The non-finishing harnesses are removed. It is a test, complete within its bounds, not a proof; the ledger says so. Proofs of the operations stay with Verus on `columen-core` |
| K-2 | med | Kani reports two unsupported constructs in the build | **answered**: `caller_location` and the foreign function `rust_begin_unwind`, both in `core`'s panic path. Both checks pass (unreachable) in each harness; recorded in the ledger |
| K-3 | low | `release()` looped up to 41 times, more than the unwind bound, and stayed within it only because the state was tiny | **fixed**: the walk is bounded by the number of objects |
| K-4 | low | the ledger and notes said Kani needs the Mac | **fixed**: cloud recipe in the ledger; `columen-check.sh --kani` runs outside the tree with a memory cap and a time limit and requires "0 failures" |

C6-4 and C7-4 (build the Kani harness before the next model module) are closed by this:
the harness is built and run, and the gate with `--kani` passes.

Mutation check of the exhaustive tests: nine faults planted one at a time (plain copy
passing the owner's right; seal with a CPU writer; seal, retype, or bind without the
owner's right; a ticket for an unsealed frame; a ticket removed and its mapping left).
Before the step rules were added the tests caught only the two that break a state
invariant, which is why the rules were added; with them, all are caught except "bind
without the owner's right", which is equivalent (deriving from an unbound grant already
needs that right).

## From the review of change set 9 (753c265..0f3793b), 2026-12-19

Reviewer's full text: project files `reviews/columen/2026-12-19-cs9-review.md`. No High
finding; K-2, K-3, K-4 confirmed; the freeze of the frame model ends. The reviewer
planted six faults of its own and the exhaustive tests missed five (M2..M6), three of
which every test missed.

| id | sev | finding | status |
|---|---|---|---|
| C9-1 | med | the operations tried never made a capability with REVOKE but not WRITE, nor any partial mask but READ, so half of every owner's rule was unguarded | **fixed**: five masks for a copy (all, read, write, read and write, none) and four for an owner's copy (all, read+revoke, write+revoke, revoke alone) |
| C9-2 | med | no prepared world could hold a second frame, so a ticket was never tried on the wrong frame; the step rule for executable mappings only rejected "no grant" | **fixed**: worlds have ten root slots; two new worlds with two frames and one ticket (the other frame unsealed, or sealed); the step rule requires a readable ticket naming this frame or a grant bound to this space |
| C9-3 | low | retype never got two destinations | **fixed**: retype of two endpoints with every pair of destinations |
| C9-4 | low | budgets only 1 and unlimited | **fixed**: 2 added |
| C9-5 | low | step rules missing | **fixed** for map (read on the frame, write on the space), make-domain (the control capability), endorse (read on both, an unbound grant, the ticket names the frame and is read only), bind (write on the space), and copies (same object, binding and ticket; no more rights). None for `store`: it stands for hardware and deliberately ignores whether the capability can still be named, which a first rule written here got wrong |

Mutation check: the reviewer's M2 to M6 (seal or retype needing only REVOKE; any ticket
runs any frame; endorse without READ on the frame; an executable mapping through a
grant capability without READ) and two more (bind needing only REVOKE; a DMA domain
without WRITE on the control capability), planted one at a time: the exhaustive tests
catch all seven.

## From the review of change set 10 (0f3793b..c04edae), 2026-12-19

Reviewer's report by message; nothing above Low, C9-1 to C9-5 closed, all six of the
reviewer's faults caught by the exhaustive tests alone.

| id | sev | finding | status |
|---|---|---|---|
| C10-1 | low | `store` should have a step rule that looks only at the mapping | **fixed**: a successful store needs a writable mapping recorded in the slot, on a frame that is not sealed, and changes that frame's version by exactly one (`State::recorded_mapping`, for checkers) |
| C10-2 | low | the step rules restate the model's own preconditions, so they cannot catch a rule that is wrong in both places; the spec's text is the cross-check | **accepted**: keep §3.5, §3.6 and the rules in step |

## From the review of change set 11 (c04edae..fb8740d), 2026-12-19

Reviewer's full text and probes: project files `reviews/columen/2026-12-19-cs11-review.md`
and `cs11-probe-*`. One High, one Medium, in the lock and shootdown model.

| id | sev | finding | status |
|---|---|---|---|
| C11-1 | high | the end of `unmap` (see that every core answered, then clear the record) was one step in the model and is two operations in a kernel; in between, the page can be mapped again, loaded by a third core and unmapped again, and the late clear erased the newer record: the frame looked reusable while a core could still write it | **fixed** (spec §5.5 rule 6): one record per core, made and retired only by that core, so no one else's record can be in its place; the model takes the two steps separately (`Mode::Finishing`). Test `a_late_retiring_does_not_erase_a_later_invalidation` replays the probe; the enumeration covers every interleaving through the gap. Lesson: I listed "the record is touched without the lock" as an assumption to attack and had still modelled the unlocked check-and-clear as atomic; anything done without the lock gets one step per memory operation |
| C11-2 | med | a waiting call waited for every pending invalidation of the frame, of any access and in any address space, so holders of read capabilities mapping and unmapping in turn kept the owner's `seal` waiting for ever, and "bounded by interrupt latency" was false | **fixed** (rule 4): a call waits for exactly the invalidations that were in its way when it looked (a set of cores; a sequence number in the kernel). Checked in every state of every machine size: no step of another core increases what a waiting core waits for, and once all cores have served their requests nobody waits. A machine with three address spaces is added. Without polling while spinning the second property fails, which corrects my earlier "latency only" |
| C11-3 | low | records keyed by (space, frame) collide when a frame is mapped twice in one space | **moot for the record** (now per core); the "same page" wait in `map` still compares space and frame, noted in §5.5 for the join |
| C11-4 | low | translations loaded in kernel mode or speculatively matter for targeted shootdown | **noted** in §5.5's open list |
| C11-5 | low | IOMMU: ATS caches and in-flight DMA need a drain; live update: parked cores must poll | **noted** in §5.5's open list |

## From the review of change set 12 (fb8740d..3a8d7eb), 2026-12-19

Reviewer's full text and probe: project files `reviews/columen/2026-12-19-cs12-review.md`,
`cs12-probe-retry.rs`. No High; C11-1 and C11-2 confirmed fixed; the per-core record,
the sequence-number abstraction and the drain argument were attacked and held.

| id | sev | finding | status |
|---|---|---|---|
| C12-1 | med | a call that waited and tried again could wait again, for ever, without leaving the kernel: two writers taking turns kept the caller's core going round with interrupts masked | **fixed** (§5.5 rule 4): a call waits in the kernel once; the second time it returns the retryable `Busy` (`Mode::Respin`, `Mode::Reholding`, `Outcome::Busy`). Checked on every edge of every graph: each step a core takes in the kernel lowers a fixed distance to user mode (at most seven), and after the others have served their requests every core in the kernel has a step of its own to take. `Busy` goes into the ABI for `Seal` and `Map` |
| C12-2 | low | a record names one page; range unmap, CNode delete, address-space destroy and revoke need records for sets | **fixed in the model and spec** (§5.5 rule 7): one record covers a batch of mappings of an address space (`Call::UnmapAll`, test `one_invalidation_covers_a_batch_of_mappings`; every interleaving re-enumerated). The batching inside `Revoke` and CNode deletion belongs to the join |
| C12-3 | low | waiters read the sequence number and flags without the lock | **documented** (rule 6): one word, or a sequence lock |
| C12-4 | low | `reusable()` has no caller; the watermark reset is not modelled | **open**, in §5.5's list, for the join |

## From the review of change set 14 (b5ae87c..1721ca4, `columen-abi`), 2026-12-19

Reviewer's full text: project files `reviews/columen/2026-12-19-cs14-review.md`. One
High, three Medium. (Change set 13 was reviewed by message: C12-1 confirmed fixed, no
findings; its note on `Busy` is in the ABI's text.)

| id | sev | finding | status |
|---|---|---|---|
| C14-1 | high | an IRQHandler was an ordinary object type, so any cell holding untyped memory could `Retype` a handler for any interrupt line or vector and take or starve another driver's interrupts: C4-1 again, for interrupts | **fixed in the ABI and spec** (§3.2, §4.2): a sixth control object `IrqControl`, made at boot, with `IssueHandler`; `Retype` refuses IRQHandler. `ObjectType::retypable` is now a written-out list of the nine types that are nothing but memory, and a test with no wildcard puts every type on one side. Device memory reaches the root task as device untyped from which only frames can be made. **Still open:** C5-3 (`Attach` needs a device-function capability). Lesson, a second time: the question "who can make one of these" was asked of the two objects the model has and not of the list |
| C14-2 | med | the spec check read only tables: §6.2 named an `Unbind` no table had; `ReadRegisters` cited a debug right that does not exist; the fault check ran one way and the object-type check stopped at five | **fixed**: `SchedContext.Unbind` added; the register methods need the owner's right on the Thread (there is no debug right; this is my decision and open to challenge); the fault list is a table in §4.3 compared both ways; and a new test requires every capitalised word in backticks in §3 to §6 to be a crate item or on a short written list |
| C14-3 | med | one limit mixed capabilities transferred over IPC with capability arguments; the word limit had no basis | **fixed** (§4.2 "Arguments"): capability arguments are slot indices in message words; the header's count is for transfer only (`MAX_TRANSFER_CAPS` 3); 240 words, sized by `MapBatch`, provisional until M3 |
| C14-4 | med | two ways to map executable (`Frame.Map` with exec access, `AddressSpace.MapExec`) and an unmap by address that contradicts "a mapping is recorded in its capability" | **fixed**: `MapExec` and `UnmapExec` removed; one `Frame.Map` and one `Frame.Unmap`, as in the model |
| C14-5 | low | missing error codes and fault kinds | **fixed**: ten errors added (`PeerGone`, `ReplyUsed`, `PartialTransfer`, `NotConfigured`, `AlreadyBound`, `AboveCeiling`, `Cancelled`, `Unsupported`, `TooLate`, `BadImage`) and five faults (breakpoint, arithmetic, protection, floating point, other); the kernel's own inconsistency has no code, it stops the kernel. These have no model behind them yet and will move when threads, IPC and update are modelled |

## From the review of change set 15 (1721ca4..d26dc7b), 2026-12-19

Reviewer's report by message. No High; C14-1 to C14-5 closed.

| id | sev | finding | status |
|---|---|---|---|
| C15-1 | med | device untyped memory must not cover registers the kernel drives itself (IOMMU, interrupt controllers, timers), or a cell mapping them undoes `IrqControl` and DMA remapping; and "device" must be a recorded property | **fixed in the spec** (§3.2): the kernel keeps those ranges back; "device" is a mark on the untyped object set at boot and inherited; `Retype` makes only frames and smaller device untyped from it (`ObjectType::from_device_memory`, with a test). **Not in the model**: to add with `columen-core`'s boot |
| C15-2 | low | tying register access to the owner's right gives a read-only inspector too much | **accepted and recorded** (§4.2), left as is |
| C15-3 | low | `IssueHandler` on a line that has a handler; who picks an MSI vector | **documented** (§3.2): `AlreadyBound`; the kernel picks the vector and returns it |
| C15-4 | low | the two-word `MapBatch` entry needs a stated packing; how an argument names a slot in another CNode | **fixed**: `SlotAddr` (one word, at most two lookups) and `BatchEntry` (two words, strict decoding) in the crate with tests; 119 entries per call |

## From the review of change set 16 (d26dc7b..7e6ae48), 2026-12-19

Reviewer's report by message. No High; C15-1 to C15-4 closed.

| id | sev | finding | status |
|---|---|---|---|
| C16-1 | med | nothing said which rights the CNode capability of the second lookup needs, so a holder of a read-only capability to a shared CNode could put capabilities into it or delete them | **fixed in the spec and ABI text** (§4.2): read to use or copy, write to place or remove. **Not in the model**, which names a CNode by object; it is on the list for the join in `columen-core`, with a step rule "a placement went through a CNode capability with the write right" |
| C16-2 | low | the reserved index must never be a real one | **fixed**: a CNode has at most 2^24 slots (§3.2, `MAX_CNODE_SLOTS`, checked at compile time) |

## From the review of change set 17 (7e6ae48..cfec847), 2026-12-19

Report in project files `reviews/columen/2026-12-19-cs17-review.md`. One High. The
batch record of the lock model was found sound, and C16-1 and C16-2 closed. Fixed in
change set 18.

| id | sev | finding | status |
|---|---|---|---|
| C17-1 | **high** | nothing said who clears memory before it is reused, so a cell given revoked memory could read the last owner's data or the remains of kernel objects; with frames up to 2^38 bytes zeroing could not be a bounded step | **fixed** (§3.3): everything `Retype` makes is zeroed in that call (untyped children and device frames excepted, neither readable as old contents), and one call makes at most 2 MiB of such objects. Model: mark `zeroed` on every object, set only by `retype`, invariant `NotZeroed`, the per-call bound in `retype` (tests `an_object_that_was_not_zeroed_is_caught`, `a_large_frame_is_one_frame_with_one_seal_and_one_ticket`; both rules mutation-checked). The model has no contents, so "zeroed" is a mark the code must honour, not a proof about bytes; that proof belongs to `columen-core` |
| C17-2 | med | about ten tickets was optimistic (segments are not aligned to their size); fragmentation over a long uptime pushes back to small frames | **corrected** (§3.5): about 20 to 25 per 10 MB segment; the fallback is stated and measured at M3 |
| C17-3 | med | large frames cut ASLR entropy | **bounded and recorded** (§3.5): with the 2 MiB cap the loss is at most 9 bits, and a loader can use smaller frames |
| C17-4 | med | "one bound grant for a JIT's whole region" does not hold | **corrected** (§3.5): one frame and one bound-grant copy per chunk the JIT switches on its own; the chunked code cache is the stated pattern |
| C17-5 | med | the 256-entry bound depends on 1 GiB pages (`pdpe1gb`) and on the arm64 granule | **fixed** (§3.6): frames are capped at one large page, 2 MiB, which every target CPU has; sizes are constants of the architecture port (`MIN_FRAME_BITS`, `MAX_FRAME_BITS` in `columen-abi`, compared with the model) |
| C17-6 | med | cache maintenance for executable frames on arm64 was unbounded | **fixed** (§3.6): done by the kernel at each executable mapping, bounded by the cap; cost measured at M1 |
| C17-7 | low | large frames do not suit anonymous memory | **documented** (§3.6) |
| C17-8 | low | a huge invalidation should become an address-space flush | **documented** (§5.5 rule 7) |

Open from this round: the time to zero 2 MiB and to do the cache maintenance with
the kernel lock held (measure at M1, lower the bound if needed); frames larger than
2 MiB, if a GPU heap or a VM ever needs them, want a preemptible `Retype`.

## From the review of change set 18 (cfec847..b68a98b), 2026-12-19

Report in project files `reviews/columen/2026-12-19-cs18-review.md`. One High.
Zeroing at `Retype` was confirmed as the right choice (no reuse path in the model
bypasses it), and C17-3, C17-5, C17-6 closed. Fixed in change set 19.

| id | sev | finding | status |
|---|---|---|---|
| C18-1 | **high** | page-table pages had no type, no maker and no zeroing rule: either a frame served as a table (its holder writes its own translations) or the kernel took memory without `Retype` (stale bytes become translations); the same for IOMMU tables | **fixed in the spec, the ABI and, for the type, the model**: `PageTable` is an object type made only by `Retype`, never mappable, sealable or endorsable (`Kind::PageTable`; test `a_page_table_is_made_zeroed_and_is_never_a_frame`; step rules in the exhaustive tests; a planted "map accepts a page table" is caught). `AddressSpace.MapTable`, the new `DMADomain.MapTable` and `PageTable.Unmap` install and remove it; `Map` never allocates (§3.6). **Open:** where a table is installed, its entry count, and the check-before-clear walk are spec text only; they go into the join with the lock model in `columen-core` and need their own review |
| C18-2 | med | device memory that holds data (video memory, controller buffers) carries one holder's data to the next | **documented** (§3.2): reissued only after a device reset, and cleared by the driver where a reset does not; a duty of the root task and the driver, which the kernel cannot check |
| C18-3 | med | 2^24 CNode slots is a 1 GiB object, which the 2 MiB bound cannot make; zeroing 2 MiB holds the lock for 50 to 200 µs | **fixed**: at most 2^15 slots (`MAX_CNODE_SLOTS`, tied to the bound at compile time), larger name spaces in two levels; the alternative of zeroing outside the lock is written down in §3.3 and not built until M1's measurement asks for it |
| C18-4 | low | "the kernel's only memory source after boot is `Retype`" should be a rule | **stated** (§3.2). No new invariant: the model's accounting invariants (no overlap, inside the parent, below the watermark) already say it for the objects the model has |
| C18-5 | low | boot-made objects | **stated** (§3.2): zeroed by the kernel at boot; the initial untyped memory is not and need not be |

## From the review of change set 19 (b68a98b..e635bb8), 2026-12-19

Report in project files `reviews/columen/2026-12-19-cs19-review.md`. One High, in
rules that exist only as spec text. C18-2, C18-3 and C18-5 closed; the shape of
page tables as objects was found sound. Answered in change set 20, in the spec.

| id | sev | finding | status |
|---|---|---|---|
| C19-1 | **high** | removing a table stated no invalidation; CPUs and IOMMUs cache pointers to intermediate tables (x86 also speculatively), so a table's memory made into a frame would be walked as a page table | **fixed in the spec and modelled** (§3.6, §5.5 rule 8; change set 21): removing any table pointer is an unmap under rules 3 and 5, its invalidation covers the walk caches, and the memory is not reused until every core answered. In `cores.rs` a record can name the table, each core remembers whether it walked it, and `Broken::TablePointer` is checked in every reachable state of two and three cores; without the request, or with reuse not waiting, the enumeration fails (`what_each_table_rule_is_needed_for`). The IOMMU as a party is still open |
| C19-2 | med | a record named (space, address, level); after the address space's memory is reused, an old capability's unmap could clear another's mapping | **fixed in the spec** (§3.6): a record names the table object that holds the entry, its generation number and the index; no walk from the root. An ASID or PCID is reused only after a flush by it was answered everywhere |
| C19-3 | med | nothing kept `Map`, `MapTable` and `Unmap` to the user range; can the trap page be unmapped | **fixed in the spec** (§3.6): user range only, kernel entries are named by no record; nothing else is ever mapped at the registered trap address, and losing the trap page harms only its address space |
| C19-4 | low | a large page and a table at one place | **fixed in the spec** (§3.6): `AlreadyMapped` both ways |
| C19-5 | low | two tables at one place over time | **fixed** with C19-2, by the same record |

C18-4 stays a stated rule; the reviewer asks for it as an invariant at the join
(the objects' memory covers everything that is not free untyped memory).

The join of the two models now has a written list: tables and where they are
installed, their counts, records by table and generation, rule 8, the batching of
rule 7 inside `Revoke` and CNode deletion, the wait at a watermark reset, the
rights on a CNode capability (C16-1), device untyped memory (C15-1), and C18-4 as
an invariant.

## From the review of change set 20 (e635bb8..7aaf0f3), 2026-12-19

Report by message. C19-1 to C19-5 closed in the text; the records by table,
generation and index withstood `Move`, delete against detach, and a detached live
table. One High.

| id | sev | finding | status |
|---|---|---|---|
| C20-1 | **high** | after a table is detached and before every core answered, `Frame.Unmap` of a frame beneath it lowers the frame's counts and records nothing, and the detach record names no frame, so `Seal` succeeds while a core still writes the frame through its old translation | **fixed in the spec and modelled** (§5.5 rule 8, second part; change set 21): a record that names no frame covers every frame, and the calls of rule 4 wait for it whatever their frame. In `cores.rs` the reviewer's sequence is the test `seal_waits_for_a_deleted_table_to_be_forgotten`, and the enumeration with the rule off reaches a sealed frame that a core still writes. The check "every translation a core holds is in an installed table or covered by an unanswered record" holds in every reachable state |

## From the review of change set 21 (7aaf0f3..40eded0), 2026-12-19

Report by message. No High. The table model was found to be the right shape (walk
bit, table flag, `TablePointer` invariant, the atoms). Fixed in change set 22.

| id | sev | finding | status |
|---|---|---|---|
| C21-1 | med | the rule "a record that names no frame holds back `Seal` and `Map` of every frame in every address space" let any cell delay all others by deleting and remaking its tables in a loop; the ABI's text on `Busy` was then wrong | **fixed in the model and spec** (§5.5 rule 8): the covering rule is gone. Instead the removal of a mapping beneath a deleted table waits for that table's record before the mapping stops counting, and nothing else waits. Re-enumerated (the rule off is caught); `another_address_space_never_waits_for_a_table` shows calls in another address space go through with the record unanswered; the checks for waits that grow or never end hold with three cores. `Busy` from `Unmap` documented in the ABI |
| C21-2 | note | real walks have several steps and rely on the invalidation ending walks under way (the barrier after a broadcast invalidation on arm64) | **stated** in rule 8 |

## From the review of change set 22 (40eded0..fae557a), 2026-12-19

Report by message. No High; C21-1 closed. The reviewer listed the other paths that
let go of a mapping beneath a removed table (capability deletion in all its forms,
revoke, address-space destruction, the DMA side), which must wait the same way and
return `Preempted`, never `Busy`; and that memory is released only when stale
mappings and table records are both gone. All are in §5.5 rule 8 now and on the list
for the join, each to get a test there.

## What the join of the two models must cover

Collected from the sections above, for `columen-core`:

1. Tables as objects in the capability model: where each is installed, entry counts,
   records by table object, generation and index (C18-1, C19-2, C19-5).
2. Rule 8 for every removal path: `Unmap`, capability deletion (also from a zombie
   CNode and through an untyped capability), `Revoke`, address-space destruction,
   DMA unmap and DMA table removal; `Preempted` for the ones that cannot be refused
   (C20-1, review of change set 22).
3. Release of memory only when counts are zero, stale mappings counted, and no
   record names the frame or its table.
4. Batching of rule 7 inside `Revoke` and CNode deletion (C12-2).
5. The wait at a reset of an untyped object's watermark (rule 4).
6. Rights on the CNode capability of a two-step slot address, with a step rule
   (C16-1).
7. Device untyped memory (C15-1).
8. "The objects' memory covers everything that is not free untyped memory" as an
   invariant (C18-4).
9. The IOMMU as a party that answers (C19-1).

Status after change set 23 (`columen/model/src/joined.rs`, the first part of the
join): item 2 is modelled for `Unmap`, capability deletion, `Revoke` and
address-space destruction, with `Busy` and `Preempted` as the spec says; item 3 for
frames (no frame destroyed while a record names it; a mapping into a destroyed
address space counts until that record is answered); item 4 (a revoke removes
mappings a record's worth at a time). Open: items 1, 5 to 9, the DMA side of item
2, and preemption inside a revoke (the join gives `Delete` and `Revoke` a budget
that always finishes).

## From the review of change set 23 (fae557a..3476a55, the first part of the join), 2026-12-19

Report in project files `reviews/columen/2026-12-19-cs23-review.md`, with the probe
`cs23-probe-revoke-starve.rs`. One High. Fixed in change set 24.

| id | sev | finding | status |
|---|---|---|---|
| C23-1 | **high** | "a call that would remove mappings removes them first, and nothing else" left no trace of a revoke: the capabilities stayed usable, so a cell that mapped again after each round kept the owner's `Revoke` from ever completing (C1-1 again) | **fixed** (spec §5.5, §3.3; `joined.rs`): the call does its work on the capabilities in the same locked section; the frame object is held (`Obj.held`, `hold`/`let_go` in the capability model) until the record is retired and released then. Tests `a_revoke_cannot_be_kept_going_by_mapping_again`, `a_frame_is_held_while_a_core_can_still_reach_it`; in the enumeration a `Delete` or `Revoke` that waits always leaves fewer capabilities (`no_progress` is 0) |
| C23-2 | med | two capabilities mapping one frame alike in one address space looked like one mapping, so removing one sent no request | **fixed**: a translation carries the birth stamp of the capability it was made through |
| C23-3 | med | device mappings were instant | **fixed**: the IOMMU is a party with its own cache; a record naming a device mapping or a destroyed DMA domain waits for it (`a_device_mapping_waits_for_the_iommu`; the rule off is caught) |
| C23-4 | low | only full budgets | **fixed**: `Delete` and `Revoke` carry a budget, enumerated at 1 and full; a call that would remove more mappings than a record names is cut to the steps that fit |
| C23-5 | low | one prepared world | **fixed**: a second world with a sealed, endorsed frame that is run and a frame a device writes |

## From the review of change set 24 (3476a55..1f16cb1), 2026-12-19

Report by message. No High; C23-1 to C23-5 closed. The reviewer checked the held
frame with no capability (tickets, the parent's child count and watermark, a revoke
of the untyped object, the budget search, the bound on `dead_waits`) and found it
sound.

| id | sev | finding | status |
|---|---|---|---|
| C24-1 | low | while a revoker waits, a `Retype` from the same untyped memory got `NoMemory`, which the memory manager cannot tell from full | **fixed** (§5.5, `joined.rs`): `Busy` when a held frame lies in that memory; test `memory_about_to_be_free_reads_as_busy` |

## Change set 25 (7f49e50..), 2026-12-20: tables as installed objects

Item 1 of the join list, and the table side of items 2, 3 and 9. Not from a review;
nobody has reviewed it yet.

- Capability model (`state.rs`, `frames.rs`, `tree.rs`, `invariants.rs`): a
  `PageTable` records where it is installed and counts its entries; an address
  space or DMA domain records its table; a mapping records the table object and its
  birth stamp. `map_table` (write right on both, `AlreadyMapped` for an installed
  table or a space that has one, `NotEmpty`), `unmap_table` (`NotMapped`,
  `NotEmpty`), `map` returns `NotConfigured` with no table. The last capability to
  a table or to its space detaches the table at once. New invariant
  `TableAccounting`. Tests: three in `tests/frames.rs`; the exhaustive enumeration
  has both operations, step rules for them, for `map` and for `store`, and two more
  worlds (a mapping under a deleted table, a table of a deleted space); the random
  runs make, install and take out tables.
- Joined model (`joined.rs`): each core and the IOMMU remember one table pointer;
  step `CachedTouch` loads a translation through it without a walk from the root.
  Taking a table out posts a record for its address space and holds the table
  object; `MapTable` of a held table is `Busy`. Two more rule switches
  (`table_shoot_down`, `hold_tables`) and two more invariants (`FreedTable`,
  `StaleWalk`); each switch off is found by a scripted test and by the enumeration.
- Simplifications to weigh: one table per space and no addresses or levels; the
  record for a table names the whole address space, so `Serve` also drops
  translations made there after the table left (harmless, wider than needed); one
  remembered pointer per core.
- Planted faults (each built in its own directory): see the table in the commit
  message of this change set.

Join list after this change set: item 1 done within the simplifications above; open
are 5 (watermark reset), 6 (C16-1), 7 (C15-1), 8 (C18-4), preemption inside a
revoke, and addresses with table levels.

## From the review of change set 25 (7f49e50..3b5e588), 2026-12-20

Report in project files `reviews/columen/2026-12-20-cs25-review.md`, with the probe
`cs25-probe-table-churn.rs`. One High, fixed in change set 26.

| id | sev | finding | status |
|---|---|---|---|
| C25-1 | **high** | a stale mapping was held back while any unanswered record named its address space, and every table record names the whole space: two cores taking empty tables in and out in turn kept one unanswered for ever, so `Revoke` and `Delete` of a frame mapped there returned `Preempted` without progress for as long as the cell liked (C23-1 again) | **fixed** (spec §5.5, `joined.rs` `Record::tells_of`): a record holds back a mapping only if it names that mapping, the table the mapping recorded (object and birth stamp), or destroyed its address space. A table that is out cannot go in again while it holds the entry, so that record cannot be renewed. Test `table_churn_in_an_address_space_does_not_hold_back_a_revoke` (the probe; fails on the old rule) |
| C25-2 | low | "known to a record" accepted any translation labelled with a named address space | **fixed**: a translation carries the table it was read from, and the invariant uses the same narrow test as the wait. A translation loaded across address spaces through a remembered pointer is still told of by the record that names that table, so with `hold_tables` off it is `StaleWalk` that finds it, not `StaleEntry` |
| C25-3 | low | the enumeration keeps hashes of states | **noted** in the test: two SipHash values with different prefixes, about 128 bits; every state of the last layer is still checked, only not expanded |

The enumeration also checks that a `Delete`, `Revoke` or `Unmap` that was held back
gets through once the records there were at that moment are answered (`stuck`). That
check does not find C25-1 on the old rule: the failure needs new records to keep
coming, which is a cycle and not a state. Only the scripted test finds it. A lasso
search over the joined model's graph is not possible as it stands, because the
capability model's clock makes every state new; it is open, with the other points of
the join list.

## From the review of change set 26 (3b5e588..7dfbaf1), 2026-12-20

Report by message. C25-1 to C25-3 closed. The reviewer proposed a check on every
step: the records that hold a `Delete`, `Revoke` or `Unmap` back never gain a member.
Building it (`Joined::held_back_by`) showed a second form of C25-1 that the reviewer's
probe and my fix both missed:

| id | sev | finding | status |
|---|---|---|---|
| C26-1 | **high** (found by the author with the reviewer's check) | with the wait narrowed to one record, the removal of a stale mapping still returned `Busy` or `Preempted` without doing anything. Between two attempts of a `Revoke` the cell could unmap, map again under a new table and delete that table, and so hold the revoke back for ever. A `Revoke` of an untyped object was also held back anew by each further table the cell deleted | **fixed** in change set 27 (spec §5.5, `joined.rs` `removed`): a stale mapping removed while its record is unanswered is treated as a live one: the capability work is done at once, the translation is named in the remover's record and the frame is held. No removing call is ever put off. Checked in every state of the enumeration and the random runs (`put_off`), and `only_seal_map_and_map_table_are_held_back_and_each_time_by_a_record` |

Consequences to weigh in review: `Unmap` no longer returns `Busy` in the joined model
(the ABI still lists it; the lock model `cores.rs` still has the older rule
`stale_unmap_waits`, which is safe and now stricter than needed); a removal of a stale
mapping costs one more round of invalidations; the rule switch `dead_waits` now means
"stale mappings are named like live ones".

## From the review of change set 27 (7dfbaf1..8d12698), 2026-12-20

Report by message. No High; C26-1 closed.

| id | sev | finding | status |
|---|---|---|---|
| C27-1 | med | the new rule was only in the middle of §5.5: rule 4, rule 8, the ABI text on `Busy` and the lock model still described a removal that waits and returns `Busy` or `Preempted` | **fixed** in change set 28: rule 4 and rule 8 rewritten; `Error::Busy` text; `cores.rs` does a stale unmap like a live one (own invalidation, never `Again`), enumerated over the whole graph as before; ABI test `the_spec_never_has_a_removing_call_return_busy` pins the wording |
| C27-2 | low | a cell can make a manager pay one invalidation round per few stale mappings | **accepted**, linear in what the cell holds; noted in §5.5 to size the batch and measure at M3 |

## Change set 29 (45af018..), 2026-12-20: destroyed address spaces are held; item 5 of the join list

Not from a review. Reading item 5 (the wait at a reset of an untyped object's
watermark) against the joined model:

- The reset happens only in `release`, when an untyped object's last object goes,
  and a held object is not released. So for frames and tables the wait is already
  there, and `Retype` reads `Busy` meanwhile (C24-1). Nothing to add.
- But an address space was released the moment its last capability went, with a
  record still unanswered, and its root table is part of that object. Its memory
  could then be made into a frame while a core still walked from it. The same for a
  DMA domain and the IOMMU. **This was a hole of High weight in the joined model**
  (the invariants looked at frames and tables only). Fixed: a record holds every
  address space and DMA domain it names (`JoinRules::hold_spaces`); new invariant
  `FreedSpace`; test `a_destroyed_address_space_keeps_its_memory_until_every_core_has_answered`;
  the rule off is found by that test and by the enumeration.

Join list now: items 1 to 5 and 9 done within the stated simplifications. Open: 6
(C16-1, rights on the CNode capability of a two-step slot address), 7 (C15-1, device
untyped memory), 8 (C18-4), preemption inside a revoke, addresses and table levels.


## From the review of change set 29 (45af018..81a7fff), 2026-12-20

Report by message. No High. Points for `columen-core`, where threads and per-core
state first exist (none of it is in a model yet):

| id | sev | finding | status |
|---|---|---|---|
| C29-1 | med | a core may still have a destroyed space's root loaded (CR3, TTBR0) | **decided** for `columen-core`: a Thread holds a capability to its address space, as in seL4, so the space of a thread that can run is never freed; the record covers the cores that only remember it |
| C29-2 | med | an address-space identifier (PCID, ASID) reused before every core answered tags old entries as the new space's | **decided**: the identifier returns to the pool only when the space is let go |
| C29-3 | med | the IOMMU's context entry points at the DMA domain's root | **decided**: the entry is cleared in the locked step, the domain is held until the IOMMU has answered |
| C29-4 | med | deleting a thread that runs on another core, or whose floating-point state is still loaded there | **open**, `columen-core`: thread deletion waits for that core's answer like an unmap |
| C29-5 | low | per-core timer and interrupt paths refer to SchedContexts | **open**, `columen-core`: they take the lock before touching one |

## Change set 30 (81a7fff..), 2026-12-20: device memory; item 7 of the join list (C15-1)

The capability model now has device memory as the spec (§3.2) describes it:

- `Obj.device`; `State::boot_with_device` gives the root task a second, device
  untyped object. `Retype` from device memory makes only smaller device untyped
  objects and frames (`WrongKind` otherwise); the children carry the mark; a device
  frame is not zeroed.
- New, and **my decision, for the reviewer to weigh**: a device frame is never
  sealed and never mapped executable (`BadArgument`). The device changes its content,
  so a seal would promise what the kernel cannot keep, and an endorsement of it would
  let a device choose the code.
- Invariant `Violation::Device`: the mark is on untyped objects and frames only,
  equals the parent's mark, and a device frame is unsealed, not zeroed, with no
  executable mapping. The exhaustive test has a device world and step rules.
- Test `device_memory_becomes_frames_and_nothing_else`. Four planted faults (any
  kind from device memory; mark not inherited; seal allowed; execution allowed) are
  each found by that test and by the enumeration.

Not done: device memory in `tests/random.rs` and in the joined model (a device frame
there is still an ordinary frame attached for DMA); which ranges the kernel keeps
back, which only boot code can show.

Join list now: open 6 (C16-1), 8 (C18-4), preemption inside a revoke, addresses and
table levels.

## From the review of change set 30 (81a7fff..60ac88b), 2026-12-20

Report by message. No High; never sealed, never executable agreed.

| id | sev | finding | status |
|---|---|---|---|
| C30-1 | low | `BadArgument` hides why a device frame is refused | **fixed** in change set 31: `WrongKind` |
| C30-2 | med | a device frame could be mapped into a DMA domain: one device writes another's registers, round its driver, and without ACS on the path not through the IOMMU | **fixed** in change set 31: refused (`WrongKind`), read or write; in the `Device` invariant; spec §3.2. Device-to-device transfers wait for a capability of their own |
| C30-3 | med | "a device frame is mapped uncached" is spec text only; a cached alias of device registers can end in a machine check | **fixed** in change set 52 (`Mapping.uncached`, checked in both models); was: record the memory type in the mapping and check it when device memory enters the joined model |
| C30-4 | low | ACPI NVS should be kept back by the kernel; tables handed out as device frames need only be read | **open**, boot code |

The reviewer checked that the mark cannot be gained or lost (it is on the object, set
from the parent at the one place objects are made).

## Change set 31 (60ac88b..), 2026-12-20: slot addresses; item 6 of the join list (C16-1)

New module `addr.rs`: `SlotAddr` (a slot of the caller's root CNode, or of a second
CNode through a capability in the root CNode), `Reach` (use, place, remove, take),
`State::resolve`, and `copy_at`, `copy_owner_at`, `mint_at`, `move_at`, `delete_at`,
`revoke_at`, `retype_at`.

- **Changed from the spec text of change set 16, my decision, for the reviewer to
  weigh**: moving a capability out of a CNode needs the read right as well as the
  write right. With write alone a drop box (a CNode others may only put things into)
  could be emptied into the holder's own CNode.
- `tests/addr.rs`, four tests: each reach against all 16 sets of rights; a reader; a
  writer without the read right; and every two calls of a cell with a step rule
  stated on the result (shared CNode unchanged without write; nothing gained from it
  without read). Ten planted faults found, nine by the enumeration alone.

Not done: the other operations (map, seal, endorse and the rest) take `SlotRef`
still; they only use what they name, so `resolve(.., Reach::Use)` in front of each
is the whole rule, and `columen-core` must put it there. Capabilities transferred by
IPC name slots too and are not modelled. Not in the joined model.

Join list now: open 8 (C18-4), preemption inside a revoke, addresses and table
levels, device memory and slot addresses in the joined model.

## From the review of change set 31 (60ac88b..cafc36f), 2026-12-20

Report by message. No High. C30-1 and C30-2 closed; read and write to move out agreed.

| id | sev | finding | status |
|---|---|---|---|
| C31-1 | med | `Revoke` through a CNode capability with the write right alone: the writer of a drop box could revoke the whole tree of an owner's copy someone put there | **fixed** in change set 32: `Reach::Revoke` needs read and write |
| C31-2 | med | an owner's copy could be taken out with the read right alone: a reader of a directory of services could then revoke them for everyone | **fixed** in change set 32: `Reach::Own` needs read and the owner's right on the CNode capability |
| C31-3 | med | nesting: a CNode capability stored in a readable CNode comes out with its own rights, so "read-only" does not hold all the way down | **accepted** for version 1 and written into §4.2: plain capability semantics, no weak read. Whoever fills a shared CNode decides what the capabilities in it allow |
| C31-4 | low | when IPC transfer is modelled: receiving into a slot is `Place` on the receiver's CNode capability; say what the grant right on an endpoint means beside these | **fixed** in change set 42 (spec §6.1.1, `send_at`) |
| C31-5 | med (found by the author while writing the step rule) | `Delete` of a capability to untyped memory deletes what was made through it (change set 2), so a writer without the read right still takes back, by deleting, what `Revoke` is now refused for. And `Move` out with read and write carries the owner's right out without the owner's right on the CNode capability | **open, sent to the reviewer**. Candidates: deleting or moving out a capability that carries the owner's right needs what `Revoke` and `Own` need |

Step rules added for C31-1 and C31-2; thirteen planted faults found, twelve by the
enumeration alone.

## From the review of change set 32 (cafc36f..fcc2f0e), 2026-12-20

Report by message. C31-1 to C31-4 closed. On C31-5 the reviewer's principle: an
operation whose effect reaches beyond the slot needs what the operation with that
effect needs.

| id | sev | finding | status |
|---|---|---|---|
| C31-5a | med | `Delete` of a capability carrying the owner's right, with write alone, has the effect of `Revoke` | **fixed** in change set 33: needs read and write (`resolve_removal`). The exemption in the step rule is gone |
| C31-5b | med | `Move` out of a capability carrying the owner's right | **fixed** in change set 33: needs read, write and the owner's right on the CNode capability |
| C32-1 | med | deleting a capability with a revoke in progress gives the revoke up (C3-3); a writer could cancel the owner's revoke again and again | **fixed** by C31-5a (a revoking capability carries the owner's right); second world and step rule "no revoke under way ends without read and write" |
| C32-2 | low | deleting the last capability to a CNode stored in the shared CNode destroys it and its contents | **accepted** and written into §4.2: a last copy without the owner's right, put where others may write, is given away |

Sixteen planted faults found, fifteen by the enumeration alone.

## C18-4 as an invariant (item 8 of the join list), 2026-12-20

No new code; the rule "everything in use is an object made by `Retype` or static
data" is carried by these checks, which together are the invariant asked for:

- capability model (`State::check`): every object lies inside the untyped object it
  was made from, below its watermark, overlapping no other (`OutOfBounds`,
  `Overlap`, `UntypedAccounting`); a held object is still an object there, so its
  memory is not handed out (`Retype` reads `Busy`, C24-1);
- joined model: whatever a core, the IOMMU or a record can still reach is a live or
  held object (`FreedFrame`, `FreedTable`, `FreedSpace`, `StaleWalk`), and the
  records themselves are one per core, a fixed array.

What no model can show: that kernel code has no allocator. That is a property of
`columen-core` (no `alloc` crate, checked by the gate when the crate exists).
Sent to the reviewer to confirm or reopen.

## From the review of change set 33 (fcc2f0e..ad10319), 2026-12-20

Report by message. C31-5 closed. A restarted `Delete` of a zombie needing write alone
is right and now said in §4.2. C18-4 confirmed for the model. For `columen-core` the
gate must check, besides "no `alloc` crate": no `static mut` and no global arena
outside the boot-time static tables listed in `TRUSTED.md`, and no per-core pool
that grows after boot (**open**, with the crate).

## Change set 34 (ad10319..), 2026-12-20: a part-done revoke among several cores

The joined model has run `Revoke` with a budget of one step since change set 24, so
a revoke part done already met every call of the other core. What was missing was a
statement of what must then hold. Added to the enumeration, on every step taken
while a revoke of the frame owner's capability or of the boot untyped capability is
part done:

- no step of any core leaves more capabilities below the revoked one than before
  (`revoke_grew`), and
- each further round of that revoke removes at least one or ends it (`revoke_idle`).

Together: the rounds a revoke needs are bounded by what was below it when it began,
whatever the other cores do meanwhile. This is C1-1 for several cores. 163,970 such
steps at depth 5; both counts are 0. With derivation from an object under revoke
allowed again (copy; retype; only the object itself and not the memory it came from
blocking) the first count is 1026, 2472 and 700. The second count has no planted
fault that makes it fire, so it is a check without a positive control.

Not modelled, and not possible without threads: a revoke given up because its
thread is suspended or destroyed (`abort_revoke`), and who may then continue it.

Join list now: open are addresses and table levels, and device memory, the memory
type of a mapping (C30-3) and slot addresses in the joined model. Everything else
on the list waits for `columen-core` or for threads.

## From the review of change set 34 (ad10319..3fcaf09), 2026-12-20

Report in project files `reviews/columen/2026-12-20-cs34-review.md`. No High.

| id | sev | finding | status |
|---|---|---|---|
| C34-1 | med | the measure "capabilities below the revoked one" misses the work of a CNode destruction the revoke has to finish, and no joined world had a revoke meet a zombie: a revoke that leaves a zombie alone passed all joined tests | **fixed** in change set 35: the measure counts steps (capabilities below, plus, when a zombie is below, the capabilities inside CNodes being destroyed and the slots those destructions have still to look at, `State::slots_to_scan`); new world and test `a_revoke_that_meets_a_cnode_being_destroyed_finishes_it`. Not taken: ordering against the mappings for growth, see below |
| C34-2 | low | only two slots were watched | **fixed**: every slot with a revoke part done |
| C34-3 | - | a planted fault for `revoke_idle` (a resumed revoke does nothing) | **added**: `revoke_idle` 3220 and 2612 in the two worlds. The reviewer's other fault (a zombie met by a revoke is left alone) makes the new test run without end, since a full-budget revoke then never finishes; counted as found, though by a time limit |

Two things the new world showed:

- A destruction spends one round on every slot of the CNode, the empty ones too. So
  the rounds of a revoke are bounded by the capabilities below it plus the slots of
  the CNodes it has to destroy (at most 2^15 each), not by the capabilities alone.
  Known since C1-2 (the remover pays), now part of the stated bound.
- While a revoke of untyped memory is part done, a frame capability below it can
  still be mapped. That is no derivation and adds no round, because the mapping goes
  in the same step as its capability; so growth is measured on steps only, and the
  mappings count only as progress of a round. It costs the revoker one more
  translation to invalidate. **Accepted**; refusing `Map` under a revoke would be
  the alternative.

## Before `columen-core`: what the reviewer lists as still missing (2026-12-20)

As model or spec items, none of them started:

1. Threads: a thread holds a capability to its address space; deleting a thread that
   runs on another core or whose floating-point state is loaded there; the
   scheduler's references to SchedContexts and threads; `abort_revoke` when the
   revoker is stopped (C29-1, C29-4, C29-5).
2. Address-space identifiers freed only when the space is let go (C29-2).
3. IOMMU: device TLBs (ATS) and draining; the live-update rendezvous must poll.
4. Capability transfer by IPC through slot addresses (C6-3, C3-4, C31-4).
5. The gate of the core crate forbids `alloc`, `static mut`, global arenas and
   growing per-core pools (C18-4).
6. Addresses and table levels: one record covers all levels freed by one detach.
   (Two levels done in change sets 37 and 38, held lazily; left: indexes, frame
   sizes at levels and more than two levels, C37-2, C19-4, C38-2.)
7. Device memory, the memory type of a mapping (C30-3) and slot addresses in the
   joined model.
8. The measure of a revoke's remaining steps (change set 36) grows with the kernel:
   destroying an endpoint or notification cancels queued threads, a round each;
   capabilities in flight in a message or a Reply object; thread or SchedContext
   teardown that waits for another core (a lent SchedContext, H5). Each counted
   from the start, nothing global (review of change set 36, which closed C35-1 to
   C35-3 with no new finding).

## From the review of change set 35 (3fcaf09..5e65364), 2026-12-20

Probe `reviews/columen/cs35-probe-zombie-jump.rs`. No High; the model stands, the
check was wrong.

| id | sev | finding | status |
|---|---|---|---|
| C35-1 | med | the measure added a CNode's contents and scan only once a zombie existed, so it jumped up on the revoker's own round that began the destruction; the world started after the jump and never saw it | **fixed** in change set 36: counted from the start for every CNode all of whose capabilities are to be removed, nested ones and what is below an owner's untyped capability inside one included; one more step for a destruction not yet begun (the round that finds the last capability only marks it, which the first run of the new world showed). Two start states, one round before a destruction begins and just after; a CNode inside the CNode; a second capability to the outer one |
| C35-2 | low | the scan count and the sweep of dying CNodes were global | **fixed**: `State::slots_to_scan(cnode)`, and only CNodes reached from the revoked slot |
| C35-3 | low | the fault "a zombie met by a revoke is left alone" was caught only by a time limit | **fixed**: the world asserts that a revoke with a budget of 10,000 steps is done |

Accepted by the reviewer: growth measured on steps only (rounds stay within twice
the capabilities); the scan of empty slots, which is of the order of the memory
being revoked. For `columen-core`: keep a count of occupied slots in each CNode so
the scan of a destruction stops when it reaches zero.

## Change set 37 (b2d1fe1..), 2026-12-20: two levels of tables in the capability model

First half of "addresses and table levels"; the joined model follows after review.

- `map_lower_table(table, space)`: a table one level down, in the space's top
  table. **Authority as in the ABI**: write on the table and on the space; no
  capability to the top table. (A first draft named the upper table by a capability
  to it; that asked for a different authority than `AddressSpace.MapTable` and was
  dropped before review.)
- `map_at(frame, space, under, ..)`: `under` is the lower table the address falls
  in, named by object as the address would name it, with no capability.
- `Obj.tables` counts the lower tables of a top table. `unmap_table` and both
  installs refuse a table that holds mappings or tables (`NotEmpty`).
- `detach`: when a top table dies, every table in it is installed nowhere and keeps
  its entries; when a space dies its top table is out and keeps its lower tables.
  A mapping is live only if its table is the top table of its space or in it.
- Invariant `TableAccounting` also recounts lower tables and refuses a third level.
- Tests: `a_table_goes_one_level_down_and_comes_out_with_the_level_above`; the
  exhaustive test has operations `MapLower` and `MapUnder`, a two-level world and
  step rules for both (19 kinds of operation, about 50 s).

Planted faults: 7 of 8 found (installed with entries or tables in it; taken out
with tables in it; lower tables keep their place when the upper dies; any table
stands for an address; the parent does not count; a lower table already installed
elsewhere; no right on the space needed). Not found, and I believe not findable: a
mapping counted live whatever its top table is installed in. Under the other rules
a top table with a table in it is never installed anywhere else, so the extra check
is a second lock on the same door.

Stated simplifications: two levels; no index within a table, so "this address is
taken" exists only as one mapping per frame capability; a 2 MiB frame and a 4 KiB
frame map alike; cost in the model of cutting lower tables loose is a scan of the
object table (in the kernel: the 512 entries of the dying table). Not in
`tests/random.rs`. Not in the joined model.

For the joined model (next): a core remembers a pointer per level; a record that
takes a top table out names every table below it, each held until answered; a
lower table cut loose goes in nowhere (`MapTable` reads `Busy`) until then.

## From the review of change set 37 (b2d1fe1..528f847), 2026-12-20

Report by message, code and §3.6 read, no probe. No High. The eighth planted fault
is unreachable in the capability model; keep it for the joined model, where a
destroyed space that is held keeps its identity until it is let go.

| id | sev | finding | status |
|---|---|---|---|
| C37-1 | low | the holder of a top table gets `NotEmpty` when someone else holds a table in it | **documented** (§3.6): delete and make anew |
| C37-2 | med, spec | with no index, `map_at(None)` puts a 4 KiB frame in the top table; in hardware that entry would be a 2 MiB leaf. §3.6 never stated the refusal | **stated** (§3.6): frame size must equal the entry size of the level. To model with C19-4 when the model has sizes at levels |
| C37-3 | med, plan | walk caches keep pointers to lower tables by address, so a lower table cut loose stays reachable until the record of the removal above is answered; holding every table below eagerly costs 512 per level | **taken into the plan**: hold lazily. Removing or deleting a lower table while the removal of a table above it, or of its space, is unanswered joins that one record: the table is held, the call is never `Busy`. Install of such a table reads `Busy` until answered |

## Change set 38 (79834e7..), 2026-12-20: two levels of tables among several cores (C37-3)

Second half of "addresses and table levels".

- **Capability model, changed from change set 37**: a dying top table no longer
  visits its lower tables. Each lower table keeps its link (object and birth
  stamp of the table above); the link counts only while the table above exists
  with a capability (`State::table_place`). `forget_place` lowers the count above
  only if that object is still the same one. The invariant allows a link to an
  object that is gone.
- **Joined model**: a translation carries the link of its table (`above`), and a
  record tells of a translation when it names that upper table. Calls
  `MapLowerTable` and `MapUnder`. A lower table whose link names a table that an
  unanswered record took out: install reads `Busy` (`was_under`); its removal,
  with nothing mapped in it, is done at once and the table joins that record
  (held, released when the record retires); with a mapping in it the caller
  posts a record of its own for the mapping and waits, as for any removal. A
  remembered pointer is in order if a walk from its space still reaches the
  table, or a record tells of it and no walk reaches it from anywhere.
- **Tests**: a scripted case (`a_lower_table_cut_loose_waits_for_the_removal_above_it`)
  and a third enumerated world with a mapping in a lower table (four steps, five
  in the long run), with counters that the join and the `Busy` both occur.
  Gate threshold 158 tests.
- **Planted faults** (`/tmp/mut/run_j2.py` style, each in its own copy): six of six seen. No hold of
  a deleted cut-loose table; such a table installed elsewhere at once; a record
  that does not tell of what is under its table; a mapping live whatever is
  above its table (the fault that was unreachable in change set 37); leaving
  does not lower the count above: each by the scripted test and the
  enumeration. A dead upper table still counted as a way in: by the scripted
  test only, so the enumerated world does not reach that case.
- **Not covered**: more than two levels (the rules do not look at depth, but no
  test has three); frame sizes at levels (C37-2); lower tables in the random run.

## From the review of change set 38 (79834e7..6300329), 2026-12-20

Report by message, code read, no probe. No High. Joining the first record that
names the upper table is safe (only one unanswered record can name a table and
its birth stamp, since a held table is installed nowhere); reuse of the upper
table's id is safe; a top table that went with its space is named by that
record. Depth 4 accepted with the scripted test and the planted faults.

| id | sev | finding | status |
|---|---|---|---|
| C38-1 | low | the join could pick a record already answered and not yet resumed, holding the lower table for no reason | **fixed**: the join and the `Busy` for an install look only at unanswered records. The check asked for (a lower table linked to a held table implies a record names that table) is already implied: every object's hold count equals the record entries naming it. Building it showed that the enumeration had only ever joined answered records; its counter now counts any deleted cut-loose table that stays, and the scripted test has the case of an empty table deleted under an unanswered record (done at once, memory kept until the answer) |
| C38-2 | med, before N levels | the walk upward is one hop, in the join (`through`) and in the capability model's `mapping_live`: with three levels a table two below the top would take its parent's parent for a space, and the join looks only at the direct parent's record | **fixed** in change set 52 (walk to the root, any table above); was open, for the join with indexes and levels, together with C37-2 and C19-4: walk up to the root (bounded by the number of levels), join a record naming any ancestor, set a space only for an address space or DMA domain |

## Change set 39 (eb16e27..), 2026-12-20: threads in the capability model

Item 1 of "Before `columen-core`", first part (one processor; several cores next).

| id | sev | finding | status |
|---|---|---|---|
| C39-1 | high, spec (found by the author while modelling) | `SchedContext` is made by `Retype` and had a `Configure` method of its own: any cell holding memory could give itself any budget on any core. Nothing said who hands out processor time | **fixed**: seventh control object `SchedControl`, made at boot; `SchedControl.Configure` is the only way time gets into a SchedContext; `Retype` makes it empty; `SchedContext.Configure` removed (ABI: object type 38, method 0x2600, still 55 methods). In the model: `Kind::SchedControl`, `boot_with_sched`, `configure_sched` |

- **Model** (`threads.rs`): `Kind::Thread`, `Kind::SchedContext`; `set_space`,
  `bind_sched`, `unbind_sched`, `configure_sched`, `resume`, `suspend`, each
  needing WRITE on what it changes; `revoke_as(thread, slot, budget)`; `fault`
  (the kernel's step for a thread whose address space is gone).
- **Decision to review: a thread names its space and does not hold it** (lazy
  link by object and birth stamp, as for lower tables; spec §3.3). C29-1 asked
  that a thread hold a capability to its space. Not done, because a capability
  inside a thread made from other memory would keep a revoked space alive, and
  a destroyed space would have to visit its threads. The loaded root is
  protected by the record of the space's destruction, as since change set 29.
- **A revoke belongs to a thread** (C3-2, open since change set 3): given up on
  suspend, destruction of the thread, unbind, destruction or emptying of its
  SchedContext, a revoke begun on another slot, and at the fault step of a
  thread with no space. A thread and its SchedContext name each other and are
  cleared together (one hop). Taking over: another thread calling `Revoke` on
  the same slot becomes its owner.
- **Tests**: `tests/threads.rs`, 8 tests; every sequence of four calls from four
  starts (about 20,000 states). Fifteen planted faults, all seen
  (`/tmp/mut/run_th.py` style); one needed a new case (a revoke whose first
  round removes its own thread's SchedContext). Gate threshold 166.
- **Not covered**: several cores (a thread running elsewhere when it, its
  SchedContext or its space goes; the scheduler's references); priorities and
  budgets that run out; lent SchedContexts (H5); one `SchedControl` for all
  cores, where seL4 has one per core; threads in the exhaustive and random runs
  of the other tests; the measure of a revoke's remaining steps with threads in
  it (item 8).

## From the review of change set 39 (eb16e27..c09175d), 2026-12-20

Report by message with probe p22 (`reviews/columen/cs39-probe-space-copy.rs`).
`SchedControl` accepted as it is (one for all cores in v1; emptying a
SchedContext is the root task's to do; WRITE for bind, suspend, unbind).

| id | sev | finding | status |
|---|---|---|---|
| C39-2 | high | the thread only named the space object, so a holder whose copy of the space capability was revoked kept running inside the space (probe p22). The author's objection to a capability in the thread held only for one outside the derivation tree | **fixed** (change set 40): `SetSpace` puts a child copy, without the owner's right, in a slot inside the thread; revoke reaches it; the lazy link (`Obj.space`) is gone. The probe is now a test. This also answers C29-1 as it was asked |
| C39-3 | med | a revoker with no space kept its mark until its fault step, freezing derivation for others meanwhile | **fixed**, eagerly instead of lazily: the step that takes the thread's space capability away gives up its revoke (one hop). Invariant: a thread with a revoke can run and has a space. A thread that has time but is never chosen still keeps its revoke (the co-owner case of §3.3) |
| C39-4 | low | a call with no budget took a revoke over and could then drop it | **fixed**: a revoke already in progress changes owner only if the call removed something |
| C39-5 | low | `SetSpace` with write alone | **fixed**: read and write on the address space |

Tests: 10 in `tests/threads.rs`; nineteen planted faults, all seen; three of
them needed new cases (two revokes at once, a refused `SetSpace` keeping the
earlier choice, a revoke whose first round stops its own thread). Gate
threshold 168. Left for the joined model: taking the space capability from a
thread that runs on another core is a removal with a record.

## From the review of change set 40 (c09175d..417698d), 2026-12-20

Nothing new; C39-2 to C39-4 closed. Taken into the spec (§3.3): the thread's
slot is the one capability slot outside a CNode, a real entry of the derivation
tree, zeroed by `Retype`; `SetSpace` can return `TooDeep`; an address space is
reclaimed by revoking, never by deleting, while threads run in it. For the
measure of a revoke's steps (item 8): a thread below the slot costs 1, plus 1
if its copy is the last capability to its space.

## Change set 41 (92699d5..), 2026-12-20: threads among several cores

Item 1 of "Before `columen-core`", second part (C29-1, C29-4, C29-5 as far as the
model goes).

- **Joined model**: each core may be running a thread (`JoinStep::Dispatch`,
  `Yield`), in the address space whose root it loaded; a core running a thread
  reaches that space only. Calls `Suspend`, `ResumeThread`, `SetSpace`,
  `Unbind`, `Configure`. After its work on the capabilities, a call names in its
  record every thread that another core runs and that can no longer run there,
  holds the thread object, and waits. A core that answers stops running a
  thread the record names, or any thread in a space the record destroyed. The
  caller's own thread stops at once. Rules `stop_threads`, `hold_threads`;
  broken invariants `RunsStopped`, `FreedThread`.
- **Tests** (`tests/joined_threads.rs`, 6): each of seven stopping calls with
  the thread on another core; the caller's own thread; a thread whose copy is
  the last capability to its space (both objects wait together); a core reaches
  only its thread's space; every sequence of five steps of two cores (about
  46,000 states); each rule off found by a scripted case and the enumeration.
  The rule "once no call waits, what runs can run where it runs" is written in
  the test as well, because the model's own check uses the function a fault
  would be planted in. Nine planted faults, all seen. Gate threshold 174.
- **Not covered**: address-space identifiers (freed at let go, C29-2);
  floating-point state left on another core; the scheduler's queues and their
  references to SchedContexts; more than one thread; a lent SchedContext (H5);
  threads in the worlds of `tests/joined.rs`, so the measure of a revoke's
  steps does not count thread slots yet; the fault step for a thread with no
  space is the capability model's `fault` and is not a step of a core here.

## From the review of change set 41 (417698d..7a4cb11), 2026-12-20

No High.

| id | sev | finding | status |
|---|---|---|---|
| C41-1 | med | a thread stopped by a committed call could still make a call before its core answered: suspended from core 0, it resumed itself on core 1, and the suspender was told "done" of a thread that could run | **fixed** (change set 42): at kernel entry a core whose thread can no longer run there does not execute the call and stops running it. Test with three such calls; planted fault seen |
| C41-2 | advice | what needs a record is per-core state read without the lock: root and identifier, TLB, current thread, floating-point owner. Run queues need none | **taken** (spec §5.5). Floating-point owner per core modelled: set at dispatch, kept after a yield, saved by a step of its own; a thread is not dispatched elsewhere before that; a thread destroyed under it is named in the record and held |
| C41-3 | advice | a second thread before IPC | **done**: two threads in one space in `tests/joined_threads.rs`; a `Revoke` made by a core that runs a thread is that thread's (`revoke_as`), so takeovers and give-ups across cores are in the enumeration (the boot memory revoked in rounds of two) |

Planted faults: thirteen seen. A fourteenth ("two cores run one thread") turned
out to remove a check that the floating-point rule makes redundant, and the
check was removed instead.

## Change set 42 (7a4cb11..), 2026-12-20: capabilities in a message

Item 4 of "Before `columen-core`" (C3-4, C6-3, C31-4), the transfer only.

- **Rules** (spec §6.1.1, new): the grant right on the sender's endpoint
  capability to send capabilities at all; all or nothing, loudly; a capability
  given away is moved and arrives unmapped; one kept is copied a level down
  without the owner's right; the unbound ExecGrant passes only from its owner;
  slots are slot addresses. The spec said "up to 4" in one place and 3 in
  another: 3.
- **Decisions to review**: (1) a send that cannot deliver every capability is
  refused whole, where seL4 delivers what fits and tells the receiver the
  count; (2) the receiver needs no grant right, it opts in by naming slots;
  (3) the moved-ExecGrant rule, which is new and closes a way round C5-1;
  (4) moving a ticket or bound grant unmaps what ran through it.
- **Model**: `ipc.rs` (`State::send`, `send_at`, `Give`, `MAX_MESSAGE_CAPS`);
  `KernelCall::Send` in the joined model, where a moved mapped frame capability
  makes the sender wait for the other cores.
- **Tests**: `tests/ipc.rs`, 11. Fourteen planted faults, all seen. Gate
  threshold 187.
- **Not covered**: endpoint queues, blocking, Reply objects, capabilities in
  flight while a thread waits (the transfer here is one step with both sides
  present); badges beyond the one returned; the measure of a revoke's steps
  with messages in it (item 8); transfer in the exhaustive and random runs.

## From the review of change set 42 (7a4cb11..34fe8e5), 2026-12-20

No High. The reviewer agreed with all-or-nothing, with the receiver needing
only the read right and its named slots, with the ExecGrant rule and with
copies never carrying the owner's right, and confirmed every path into a CNode
under revoke is refused. Fixed in change set 43:

| Id | Severity | Finding | State |
|---|---|---|---|
| C42-1 | medium | a receiver had no say in what it was given; a moved untyped capability with the owner's right, or the last capability to a full CNode, leaves the receiver to pay for the sender's teardown when it deletes it | **fixed**: `Accept` (moved or copies only, owner's right, set of kinds) is part of the receive; anything else refuses the whole send with `NotAccepted` (model error, ABI code 24, which replaces the unused `PartialTransfer`). Spec §6.1.1. The encoding in `Recv`'s arguments is open until `Recv` has a layout in `columen-abi` |
| C42-2 | low | slots were checked for being named twice on each side, not across sides; with a shared CNode a send could fill a slot it had just emptied, or send on what it had just delivered | **fixed**: no slot named by both sides, and every destination is checked empty against the state the send found |
| C42-3 | low | a moved page table capability stayed installed in the sender's space, so the receiver could take the sender's table out | **fixed**: an installed table is not given away (`AlreadyMapped`); a copy is allowed, as with `copy` |

Also from the review: the kernel must do a send in two passes (check all, then
commit with steps that cannot fail); now in spec §6.1.1. Tests: three new in
`tests/ipc.rs` (14), five planted faults seen (`/tmp/cs43/mut.py`). The sixth
check, "destination empty at the start", is implied by the other rules in the
model (a planted fault there cannot show); it is kept because the kernel's
first pass needs it. Gate threshold 190.

For the next change set (queues, Reply objects, capabilities in flight): the
revoke measure must count capabilities in flight and queued senders.

## From the review of change set 43 (34fe8e5..839b96f), 2026-12-20

C42-1, C42-2, C42-3 closed, nothing new. On the question asked: copies alone
do not bound what a receiver may have to pay, because a copy becomes the last
capability when the sender deletes its own. Only a CNode's last capability is
costly (a step per slot, nested CNodes too); untyped copies carry no owner's
right, and spaces, tables and threads are cut loose in bounded steps.
`Accept::COPIES` now leaves CNodes out; endpoints and notifications are to
join them when queues exist. The `Recv` encoding of the filter goes in the
ABI change set that lays out `Recv`.

## Change set 44 (599f0c2..), 2026-12-20: waiting at an endpoint

The rest of item 4 of "Before `columen-core`": queues, blocking, Reply objects.

- **Rules** (spec §6.1.2, new): nothing is in flight (a queued caller keeps its
  capabilities; the transfer is made and judged at the meeting); the Reply
  object holds the caller; ending a wait from outside is one step; an endpoint
  with waiters is destroyed a waiter a step by whoever removes its last
  capability; a waiting thread has no revoke in progress.
- **Decisions to review**: (1) no capability is ever in flight, so a queued
  caller can be refused when it is met, long after its `Call` began; (2) a
  receiver is judged only when it begins to wait, so taking its endpoint
  capability away does not dislodge it (a caller is judged again when met:
  the two sides differ); (3) endpoint destruction reuses the zombie machinery
  of CNodes (`clear_leaf`, `destroy_step`), with the endpoint as a root or as
  a member of a CNode's destruction; (4) a receive sends away every caller it
  cannot serve before it serves one, unbounded but one step each;
  (5) answering needs only the Reply capability; (6) the caller's slots for
  the answer are not checked empty until the answer comes.
- **Model**: `wait.rs` (`Wait`, `State::call`, `recv`, `reply`, `send_now`,
  `wait_of`, `answer`, `held_by`, `waiters`); `Kind::Reply`; errors `NotReady`,
  `PeerGone`, `ReplyUsed`, `Cancelled` (all with ABI codes already);
  `can_run` is false while a thread waits; `Accept::COPIES` leaves endpoints
  out as well as CNodes; `check()` has the waiting rules and allows a dying
  endpoint.
- **Tests**: `tests/wait.rs`, 13. Twenty planted faults, all seen
  (`/tmp/cs44/mut.py`; one escaped at first, the waiting receiver's filter,
  and has a test now). Gate threshold 203.
- **Not covered**: timeouts, priorities and the bound notification; waiting
  among several cores (a thread that blocks leaves its core; a wake is a
  dispatch); the revoke measure of the joined tests does not count waiters
  (a waiter of an endpoint whose last capability is below costs one step);
  slot addresses of a queued caller are kept resolved in the model, where the
  kernel resolves them again at the meeting; faults delivered as messages.

## From the review of change set 44 (c9d1aa3), 2026-12-20

One High, against the decision that a receiver is judged only when it begins
to wait. Probes `cs44-probe-receiver.rs` (p23, p24). Fixed in change set 45:

| Id | Severity | Finding | State |
|---|---|---|---|
| C44-1 | **high** | a receiver whose endpoint capability was revoked while it waited still got the next caller's message and the capabilities in it (C7-1 and C39-2 a third time: authority that outlives its capability) | **fixed**: `Wait::Receiving` keeps the slot of the receiver's endpoint capability; at every meeting `receiver_fit` checks it again (there, an endpoint capability, the same endpoint, the read right). A receiver that fails leaves the queue with the error and the caller goes on |
| C44-2 | medium | a receiver whose named slot had been filled stayed first in line, and every caller got `OccupiedSlot` | **fixed**: the receiver's slots are checked at the meeting too (valid, empty, no revoke in the way); the receiver gets the error, not the caller |
| C44-3 | medium | the loops that send unservable waiters away cost one step per waiter in a single call | **fixed**: `call`, `recv` and `send_now` take a budget and return `Preempted`; each waiter sent away is one unit, and that work stays done |
| C44-4 | low | the caller's slots for the answer were not checked until the answer | **fixed**: checked empty at the call, and again at the answer |

Consequence: a refused `Call` or `Send` may have sent broken receivers away
(nothing else changes). Tests: four new in `tests/wait.rs` (17), with the
reviewer's scenario of p23; eight new planted faults, 27 in all, all seen.
Gate threshold 207. Lesson, now three times over: whatever a thread may do
because it holds a capability is checked again at the moment it is done, or
is itself a child of that capability.

## From the review of change set 45 (c9d1aa3..246bbed), 2026-12-20

C44-1 to C44-4 closed. Two more of the same family, fixed in change set 46:

| Id | Severity | Finding | State |
|---|---|---|---|
| C45-1 | low/medium | a waiting receiver's Reply capability was not judged at the meeting: with it revoked the receiver still took a call, and the caller was held by a Reply the receiver could not answer through | **fixed**: `Wait::Receiving` keeps the address of the Reply capability (`by`); `receiver_fit` needs it there, a Reply capability, the same object, with the write right |
| C45-2 | medium | a queued caller's slots were kept resolved: with the CNode capability it reached them through revoked, the meeting still moved capabilities out of a CNode the caller could no longer reach; the same for a receiver's slots and for the caller's answer slots | **fixed**: a wait keeps `Named` addresses (root CNode and `SlotAddr`) and follows them again at the meeting and at the answer, with Use, Take and Own, or Place (`caller_fit`, `receiving_slots`); `call_at` and `recv_at` take addresses, and `call` and `recv` are the one-lookup case |

The reviewer confirmed that after `receiver_fit` every error of the transfer is
the caller's. Tests: two new in `tests/wait.rs` (19); 32 planted faults, all
seen. Gate threshold 209.

## From the review of change set 46 (246bbed..8912b8d), 2026-12-20

C45-1 and C45-2 closed. One High, in what change set 46 added. Probe
`cs46-probe-root-reuse.rs` (p25).

| Id | Severity | Finding | State |
|---|---|---|---|
| C46-1 | **high** | a kept name held its root CNode as a bare object number; with that CNode destroyed and a new one made in its place, a queued call ran in the new CNode: sent under another cell's badge, giving away a capability that cell holds | **fixed in change set 47, the lesser way**: `Named` carries when its root CNode was made, and `rooted` refuses a mismatch with `InvalidSlot`, at every use. **Open, next change set**: the reviewer's preferred fix, and the general answer to "a thread has no capability to its root CNode": the thread holds its root as a child copy in a second slot of its own (the C39-2 pattern), and every address a thread gives is followed from there. That needs thread destruction to cope with a thread slot holding the last capability to a CNode, so it is a change to the destruction code and gets a change set of its own |

Note on the model's `*_at` calls (CS31): they take the caller's root CNode as
an argument, which stands for "who is calling" and is not checked; with the
thread's own root slot that argument goes away.
Tests: one new in `tests/wait.rs` (20), the reviewer's scenario for a caller, a
receiver and an answer; one more planted fault, seen. Gate threshold 210.
Lesson: an object number kept across any step in which the object can die
needs its birth stamp; everywhere else in the model already had one.

## From the review of change set 47 (8912b8d..4f791ad), 2026-12-20

C46-1 closed for reuse of the CNode's place. The reviewer agreed to split the
fuller fix and added one finding. Both are in change set 48.

| Id | Severity | Finding | State |
|---|---|---|---|
| C46-1 (rest) | high, held open | which CNode a thread's addresses start from was an argument of the model's calls, checked against nothing; a thread kept naming slots in a CNode after the capability it reached it through was gone | **fixed in change set 48**: a thread holds a child copy of its root CNode capability in a second slot of its own (`Thread.SetRoot`, `threads.rs`); `call_at` and `recv_at` take the root from there and nowhere else; the birth stamp in `Named` stays as a second check |
| C47-1 | medium | `SetRoot` or `SetSpace` on a waiting thread: the wait named slots from the old root | **fixed**: both end the wait with `Cancelled`; so does every step that takes the root or the space away (`bereave` in `tree.rs`), for all three kinds of wait |

## Change set 48: the thread's root CNode, 2026-12-20

- **Rule** (spec §3.3, §6.1.2): `SetRoot` needs write on the thread and read,
  write and the owner's right on the CNode capability, because a thread
  reaches every slot of its root for every purpose and that is what those
  three allow through a CNode capability (§4.2). The thread's copy is a child
  of the capability given, without the owner's right. *Author's decision, for
  the reviewer to attack*: the copy's own rights are not consulted when the
  thread names a first-level slot; the check is made once, at `SetRoot`.
- **The copy can be the last capability to the CNode.** Then removing it is
  the destruction of a CNode. Consequences, all in the model: a zombie may sit
  in a thread's slot; `SetRoot` over such a root takes a budget and returns
  `Preempted`; a thread that loses its last capability while holding such a
  root becomes a zombie itself (it stops being a thread in that first step)
  and is a root or member of a destruction with two slots to scan.
- **Found by the random run while writing it** (author's own, fixed before the
  first commit): `SetRoot` on a thread whose last capability is inside the
  root CNode being given up destroyed the thread and then wrote the new root
  into the freed object. Only the thread itself can make that call. Now the
  call ends there: the thread is gone with its CNode.
- **Known and accepted**: a thread and its root CNode can hold the last
  capability to each other. Nothing names either, and both go when their
  untyped memory is revoked (tested). A thread that gave up such a root with
  too little budget is left without a root, its destruction unfinished,
  until that revoke.
- **Not needed after all**: an explicit cancel in `SetSpace` is redundant in
  reachable states (a waiting thread always has a space, and removing the old
  copy already ends the wait); it stays as a second line. The same holds for
  `can_run` refusing a dying thread.
- **Tests**: `tests/roots.rs`, 12. Twenty planted faults
  (`/tmp/cs48/mut.py`), all seen. The 32 of the waiting model run again:
  31 seen; the one that drops the explicit cancel when a thread is destroyed
  now changes nothing, because removing the thread's copy of its space
  already ends the wait (a second line, like the two above). Gate threshold
  222.
- **Toolchain observation, not a finding against the model (T-1)**: two of the
  planted-fault builds crashed with SIGSEGV at release optimisation before any
  test could judge them. The disassembly of `set_root` in that build computes
  an index into `r11`, then runs the inline stack probe for its 110 KB frame,
  which uses `r11` as its loop bound, then uses `r11` as the index: it looks
  like a compiler fault (rustc 1.97.0, x86-64, large frame). The unchanged
  code does not show it, and both builds behave at optimisation level 1,
  where the tests see the planted faults. For `columen-core`: no large
  frames in the kernel (a rule the core gate should check), and the lockstep
  fuzzer compares the model with the kernel built by the same compiler, so a
  fault of this kind in either shows as a difference.
- **Still open**: the model's direct calls (`call`, `recv`, `send`, and the
  `*_at` calls of `addr.rs`) take their slots or root from the test; the
  revoke measure of the joined tests counts neither waiters nor a thread's
  root slot; a thread held by an invalidation record while destroyed in
  steps (`release_member` keeps it for `let_go`) is covered by no test until
  waiting is in the joined model.

## From the review of change set 48 (4f791ad..99f2548), 2026-12-20

C46-1 and C47-1 closed. No High. The four decisions were accepted.

| Id | Severity | Finding | State |
|---|---|---|---|
| C48-1 | low, v2 | a root is all or nothing: no restricted root for a sandboxed thread | **written down** as a known limit (spec §3.3); if wanted, `SetRoot` passes on the rights it was given and first-level lookups consult them |
| C48-2 | low | the spec did not say who finishes a destruction whose caller is gone | **fixed in the spec** (§3.3): only a revoke from above; a cell can strand its own memory until the memory manager revokes |
| C48-3 | medium, for `columen-core` | a kernel stack is about 16 KB a core: the kernel must never copy the state or hold message-sized arrays on the stack; the two-pass send of §6.1.1 replaces the model's copy | **open, on the core gate list**: a stack-size check (emitted stack sizes or a lint on large frames) |
| (4) | test owed | a thread held by a record while it is destroyed in steps (`release_member`) | **owed in joined waiting**, with a planted fault that frees on no capabilities while still held |

T-1, checked as the reviewer asked: both builds fail the same way with a
64 MiB thread stack (so not an overflow of the frame), pass with the fault
seen at optimisation level 1, and the faulting instruction is the use of `r11`
right after the stack probe loop that overwrote it. Not yet minimised or
reported; reporting upstream is a post outside the project and waits for
Shankar's word.

## Change set 49: waiting among several cores, 2026-12-20

- **What is modelled** (`joined.rs`, spec §5.5): `Call`, `Recv`, the answer,
  `Send` and `SetRoot` are kernel calls of the thread a core runs. Nothing new
  was needed in the rules: a thread that waits cannot run, so the rule that a
  core in the kernel stops running a thread that can no longer run takes a
  blocked thread off its core, and waking touches no core. A meeting that
  moves a mapped capability is a removal with a record.
- **Seen while testing, behaviour kept**: destroying a thread that blocked on
  a core waits for that core until it has saved the thread's floating-point
  registers (the rule of change set 42 applies to blocked threads as to
  yielded ones); taking a waiting thread's SchedContext does not end its wait.
- **Review of change set 48, point 4**: done. A thread destroyed in steps while
  one core runs it and a third finishes the destruction stays until the last
  record naming it is retired; the planted fault that frees it at the end of
  the destruction while held is seen.
- **Tests**: `tests/joined_waiting.rs`, 7; every interleaving of 5 steps of
  two cores from three starts, about 58,000 states (6 steps with
  `COLUMEN_FUZZ_STEPS`). Seven planted faults (`/tmp/cs48/mutj.py`), all
  seen. Gate threshold 229.
- **Not done, next change set**: the revoke measure of `tests/joined.rs`
  with waiters (a step each for an endpoint below), thread roots (two slots
  and the root CNode's destruction for a thread below) and the two send-away
  loops. Here only the weaker checks: a refused call changes nothing but the
  queue, and a preempted `Send` shortened it (not reached in the
  enumeration, where budgets of 1 always suffice with one receiver).
- `State::slots_to_scan` counts two slots for a thread.

## From the review of change set 49 (99f2548..91fbca2), 2026-12-20

No High. The three behaviours kept in change set 49 were accepted.

| Id | Severity | Finding | State |
|---|---|---|---|
| (b) | spec | a waiting thread without a SchedContext keeps its wait (the passive server) was only in §5.5 | **written** in §6.1.2 |
| (c) | spec, for `columen-core` | nothing said the kernel never caches a thread's root CNode per core; a cache would need a record | **written** in §5.5; **on the core gate list** beside C48-3 |
| C49-1 | medium, coverage | the enumeration never reached a send-away loop cut short by its budget | **fixed** in change set 50: a second world with two receivers, or two callers, that can no longer be served, budgets 0 and 1 |
| | practice | mutant builds at optimisation level 1 until T-1 is understood | superseded: T-1 is understood, see below |

**T-1 closed, 2026-12-20.** Shankar asked whether the fault was already fixed.
It is a known and open fault of LLVM since version 17 (Rust 1.73):
[rust-lang/rust#165204](https://github.com/rust-lang/rust/issues/165204),
waiting on [llvm-project#237885](https://github.com/llvm/llvm-project/issues/237885).
The prologue of a function is placed after code that keeps a value in `r11`,
and the inline stack probe of a frame over 8 pages overwrites it. Our case
still crashes with rustc 1.97.0, 1.100.1 and the nightly of 2026-12-19; the
disassembly shows the pattern of the report. With
`-C llvm-args=-enable-shrink-wrap=false`, the workaround named there, the
same build runs and the tests see the planted fault. Nothing to report. The
fault gives wrong values in safe code and need not crash, so
`scripts/columen-check.sh` now sets that flag for every build of the model,
and the mutant runs use it at the normal optimisation level. For
`columen-core`: the same flag for x86-64 kernel builds until the pinned
compiler has the fix, besides the rule against large frames (C48-3).

## Change set 50: what a revoke has left, with waiters and thread roots, 2026-12-20

- **The measure** (`tests/joined_waiting.rs`): on every state of the
  enumeration in which a revoke is part done, the test finishes that revoke
  on a copy, one unit of budget a round, and counts the rounds. No step of
  any party may leave more rounds than before, and a round of the revoke
  itself must leave fewer. This is the work itself, not a formula for it, so
  it cannot forget a kind of object; the older hand-written measure of
  `tests/joined.rs` is unchanged. About 93,000 states, 83,000 steps taken
  while a revoke was part done, 3,700 rounds.
- **Found by it, fixed (C50-1, medium, mine)**: a thread destroyed in steps
  whose two slots another party had emptied still cost the revoke one round
  for each empty slot, so a `Delete` by another party could add a round to a
  revoke in progress. `destroy_step` now passes over a thread's empty slots
  in the step that finds them.
- **Found by the new world, fixed (C50-2, medium, mine)**: a `Call` or `Send`
  that sent receivers away and then failed for its own reason (`NotReady`, or
  a capability not accepted) returned the error with the queue changed. The
  capability model allowed that; the several-core model drops whatever a
  refused call did, so the work was lost there and the same broken receiver
  was met by every later send. The rule is now one: an error changes nothing,
  and such a call returns `Preempted` (spec §6.1.2). The random walk of
  `tests/wait.rs` checks it for every refused call.
- **C49-1**: `crowd()`, four threads at one endpoint; starts with two
  receivers, or two callers, whose capabilities have been taken; every
  interleaving of 4 steps (5 with `COLUMEN_FUZZ_STEPS`) with budgets 0 and 1.
  A call out of budget with budget 0 changes nothing; with budget 1 it has
  shortened the queue.
- **Two bounds accepted and written down** (spec §3.3), for the reviewer to
  attack: (1) threads may still join the queue of an endpoint whose
  capabilities are being revoked until its last capability goes, a round
  each (the alternative, refusing a wait at an endpoint under a revoke,
  needs the revoke mark on the endpoint object); (2) whoever revokes a
  thread pays for a root CNode made from other memory when the thread's copy
  becomes the last capability to it.
- **Tests and planted faults**: 234 tests (gate threshold 234), check with
  Verus 8 of 8. All builds with shrink-wrapping off. Planted faults: joined
  waiting 11 of 11 (four new: the empty-slot skip, the `Preempted` of a send
  that cleared the queue, each loop's budget), roots 19 of 19 with the two
  that used to crash now seen at the normal optimisation level, the wait
  model 33 of 34 (the one missed, w8, has been a redundant check since
  change set 48).

## From the review of change set 50 (91fbca2..33ef6eb), 2026-12-20

No High. C50-1 and C50-2 confirmed. Looping a caller on `Preempted` needs a
party that does as much work as the caller each round.

| Id | Severity | Finding | State |
|---|---|---|---|
| C50-3 | low | `Preempted` hides a definitive error for one round; the reviewer would return the caller's error with the send-aways kept | **kept as it is, my decision**: one rule for every call, "an error means nothing changed", which the random walk and the several-core explorer check for every refused call and the lockstep fuzzer can rely on; the cost is one more trap on a rare path. Reopen if a runtime needs the error at once |
| C50-4 | medium-low | any thread in the system could join the queue of an endpoint under revoke and add a round | **fixed** in change set 51: `Call` and `Recv` on an endpoint whose memory is under revoke return `RevokeInProgress`. Narrower than the reviewer's wording on purpose: a revoke of the endpoint capability's own copies does not destroy the endpoint, so it stops nobody (a server cutting off one client must not fail the others) |
| C50-5 | medium | a cell hangs trees of CNodes made from memory V in a CNode or thread made from lent memory U; the memory manager's revoke of U pays for V's trees | **fixed** in change set 51, below |
| T-1 | note | name the issue in the ledger so the flag goes when it is fixed | **done**: `columen/TRUSTED.md`, "Build flags" |

## Change set 51: a destruction finishes only its own memory's objects, 2026-12-20

Design agreed with the reviewer before building (its points P1 to P3).

- **The rule** (spec §3.3, `tree.rs` `destroy_step`, `park`, `within`): a
  destruction takes in only objects made from the same untyped object as its
  root. A zombie of any other object, met in a slot being emptied, is moved in
  one step to that object's own park slot; it keeps its place in the
  derivation tree and is finished only by a revoke above it. A foreign
  untyped capability with the owner's right is dropped like a copy (its
  children pass to the capability it came from). The same for `Delete` and
  `Revoke`.
- **P1** (park slot of a CNode cannot be a header): in the kernel it is slot 0
  of the CNode, which no call can name; 2^n - 1 usable slots (spec §3.2,
  §3.3, `columen_abi::PARK_INDEX`). The model keeps a separate row (index
  `PARK`), refused by `validate`. **For `columen-core`**: refuse index 0 in
  the lookup, and boot's root CNode must keep slot 0 free.
- **P2**: no park slot for an untyped object; hoisting is enough, as the
  reviewer argued (nothing more can be made without the owner's right, and
  the region stays inside the parent's watermark until the parent's revoke).
- **P3**: a zombie in its own object's park slot is outside the scan in the
  model; in the kernel the scan starts at slot 1. Covered by
  `tests/park.rs` (CNode), `tests/wait.rs` (endpoint), `tests/roots.rs`
  (thread).
- **Boot-made objects**: the test applies only to zombies and to untyped
  capabilities, and a control object is neither, so none is ever foreign;
  `check()` now says that a park slot holds nothing but the zombie of its
  own object. Not made immortal: deleting the last capability to one frees
  the object as before.
- **The older gap, closed**: a destruction rooted in memory V, begun and left,
  could take in a CNode made from U, which no revoke of U then found.
  `memory_is_whole_again_after_its_revoke_whoever_left_a_destruction` stops
  V's delete at every budget and revokes U.
- **Behaviour that changed, on purpose**: a thread whose root CNode was made
  from other memory no longer drags it into its own deletion (three steps,
  then the CNode waits for its memory's revoke); what is left of a thread
  whose last capability was in a CNode of other memory waits likewise; an
  endpoint set aside keeps its waiters waiting. Five older tests rewritten
  to say so.
- **Tests and planted faults**: `tests/park.rs` 6, one more in
  `tests/wait.rs`; 241 tests. Seven planted faults, all seen. Every
  enumeration and random run passes with the rule in.
- **Found by rerunning the older planted faults**: with parking, the fault
  "`SetRoot` does not notice that its thread died with the old root" was no
  longer seen: it left a root in a dead thread that is set aside, and no
  invariant spoke of that slot. `check()` now requires a dying thread's root
  slot to hold the last capability to its CNode, its zombie, or nothing.
  Roots 19 of 19, joined waiting 11 of 11.

## From the review of change set 51 (33ef6eb..a25464b), 2026-12-20

C50-4 and C50-5 closed, no High. Keeping `Preempted` (C50-3) and the narrower
C50-4 were agreed. A parked object is always under some owner capability,
the boot untyped at the last, so some revoke finishes it; none is reachable
in the model.

| Id | Severity | Finding | State |
|---|---|---|---|
| C51-1 | low, lockstep | the model's index 0 is the root CNode's capability to itself, the ABI's index 0 is the park slot | **written down**: kernel index = model index + 1 (`columen_abi::PARK_INDEX` docs, spec §3.3), boot's capabilities start at index 1 (spec §3.2); **for `columen-core`**: the lockstep fuzzer translates by it |
| | spec | every kernel path that takes an index must refuse 0 | **listed** in spec §3.3 and pinned by an ABI test, for the kernel's tests to follow |
| | spec | the memory manager learns of stranded memory only by revoking; control objects cannot be made again | **written** in §3.3 and §3.2 |

## Change set 52 (8b2234b..), 2026-12-20: table levels to the root (C38-2), memory type (C30-3)

**Levels.** A page table goes in at any level down to the fourth
(`MAX_TABLE_LEVELS`, in the model and the ABI crate; `map_table_under(table,
space, under)`, a fifth level is `BadArgument`, a table of another space or of
none is `NotConfigured`). Everything that asked "is this table reachable" with
one hop now walks the records upward to the address space or DMA domain
(`State::table_root`, at most four steps; every table on the way has a
capability and is the object the record below it names). A mapping is live only
if that walk ends in its space. In the joined model a translation carries every
table above its entry (`tables_above`), a record tells of a translation if it
names any of them, a table cut loose joins the unanswered record naming any
table above it, and installing such a table reads `Busy` for the same record.

| id | sev | finding | status |
|---|---|---|---|
| C52-1 | med, mine | whether a call took a mapping away was decided by comparing translations whole, the tables above included. Deleting a middle table that was already cut loose changed that list for the mappings below it, so the call was taken for a removal and its caller waited for nothing. With two levels the same comparison was what made the delete of a cut-loose lower table with a mapping inside wait, by accident of the same field | **fixed**: the comparison leaves the tables above out, and says outright that a mapping goes with the lower table it is in. Found by the three-level scripted test |
| C37-2 | med, spec | a frame is mapped only where an entry is its size | **stays spec text**, for `columen-core`. My decision, for the reviewer to attack: the model has no addresses, so a table has a depth but no index; a level argument on every map would mean rewriting about 200 top-level maps in the tests or cutting what the enumerations cover, to state a rule the kernel checks with one comparison of two numbers it has in hand |
| C19-4 | low, spec | a large page and a table at one place | **stays spec text** for the same reason (needs indexes) |

**Memory type.** `Mapping.uncached`, set by the kernel from the frame's device
mark when the mapping is made; no argument for it. `check()` compares every
mapping with its frame; a translation in the joined model carries the type and
`Joined::check` compares it again (`JoinBroken::MemoryType`). Device memory is
in one scripted several-core test (registers mapped, loaded uncached by another
core, taken back with the wait); it is still not in the enumerated worlds or the
random run. Write-combining is not in version 0.

- **Tests**: `tables_go_four_levels_down_and_a_mapping_needs_every_level_above`
  (frames), `a_table_two_levels_below_a_removal_waits_for_it`,
  `every_short_interleaving_with_three_levels_of_tables_keeps_every_invariant`,
  `device_registers_are_reached_uncached_and_let_go_like_any_frame` (joined);
  `a_fifth_level_of_tables_and_a_wrong_memory_type_are_caught` (invariants);
  the step list of every enumeration gained three calls at the third level. 247
  tests.
- **Planted faults**: 14, by `/tmp/cs52/mut.py` style runs over the library tests,
  frames, joined and exhaustive. Seen, 11: the walk stopped after two steps; a
  record telling only of the nearest table above; the join looking only at the
  nearest; the list of tables above cut to one; no limit on depth; a table of
  another space accepted; a mapping accepted under the top table by name; a
  mapping never going with its lower table; the depth invariant off; a device
  mapping cached, in the table and in the translation. Not seen, 3, each a check
  that another rule already makes true: the walk requiring a capability on every
  table (a table without one has no record of its place, by `check()`), the
  walk requiring the space to name the top table back (same), and `Busy` for an
  install looking past the nearest table above (a table whose nearest is only
  kept has joined the record, which then names it). Kept as written.
- **Not covered**: the fourth level among cores (the joined worlds have fourteen
  objects); indexes and sizes; three levels in the random run.

## From the review of change set 52 (8b2234b..3f433d3), 2026-12-20

C38-2 and C30-3 closed, no High. C52-1 agreed as a stated rule: the removing
record names the space through the walk, `tells_of` looks at every table above,
and a lower table with entries goes in nowhere (`NotEmpty`, or `Busy` while cut
loose); the frame stays counted until its own capability unmaps it, which is
the careful side. The three planted faults not seen are implied: `detach`
clears the record of a table's place at its last capability, and a cut-loose
table whose nearest table is alive is refused as `AlreadyMapped` before `Busy`
is asked.

| Id | Severity | Finding | State |
|---|---|---|---|
| C52-2 | low | tie the two level constants together; say that four levels means LA57 and 52-bit addresses are off | **done**: one assertion over both constants, §3.6 names the constant as the architecture port's |
| C37-2, C19-4 | spec | may stay spec text if the kernel's gate has named tests with addresses | **on the gate list** below |

## The gate list for `columen-core`, in one place (2026-12-20)

Collected from the reviews; each is a check of the gate or a named test, and
the crate does not pass review without it.

1. Stack: no frame larger than a fixed bound and no copy of the kernel state;
   a kernel stack is about 16 KB a core (C48-3).
2. No per-core cache of a thread's root CNode; it is read from the thread
   under the lock (review of change set 49).
3. Index 0 of every CNode is refused on every path that takes an index, and
   the lockstep fuzzer maps model index n to kernel index n + 1 (C51-1).
4. A send validates everything, then commits without a failure path (review
   of change set 42). **In the code since step K4**: a reading pass and a
   writing pass, a refusal in the second is `Corrupt`, and the count of
   objects emptied may not move across it.
5. No `alloc`, no `static mut`, no global arena, no pool that grows (C18-4).
6. x86-64 builds carry `-C llvm-args=-enable-shrink-wrap=false` until
   rust-lang/rust#165204 is fixed (T-1).
7. Tests with addresses, by name: a 4 KiB frame at a 2 MiB-level entry is
   refused; a large page where a table is, and `MapTable` where a large page
   is, are refused; nothing covers the trap page (C37-2, C19-4, C19-3).
   **In the gate since step K2, second part** (`columen/lockstep/tests/large.rs`),
   except the trap page, which has no address before `SetTrapPage` (K3).
8. Every `unsafe` block is in the ledger (`columen/TRUSTED.md`); the first
   change set with any goes to the reviewer before more is built on it.
9. Each CNode keeps a count of occupied slots (review of change set 35); an
   address space identifier is freed only when its space is let go (C29).
10. The crate-wide `allow(dead_code)` in `columen-core` is gone by the end of
    step K1 (review of K1, first part). **Done** in K1's second part; three
    functions carry their own until their callers exist (`Header::lookup`,
    `SlotAt::lookup`: K3; `Header::seal`: K2) and must lose it then.
11. At K4 the planted fault "mint keeps the owner's right" must be found by
    the lockstep run (it cannot be before endpoints exist). **Found at K4**
    by the random run of the wait worlds.
12. Before K4 the model and the kernel must agree on the size of an endpoint
    and a reply, or the two disagree on `NoMemory`. (First written as "the
    model learns objects without a body". Turned round at K4: an endpoint
    needs a park slot of its own, so the kernel's endpoint has a body of 256
    bytes and the model's size follows; columen-core.md §4b.)
13. At K5 a device untyped object's watermark goes back to 0 only when no
    record holds one of its frames, and `Retype` from it answers `Busy`
    until then, as for ordinary memory (C-K3d-2, C18-2).
14. At the hal step boot takes a list of device regions, one per region a
    device function decodes, not one region (K0-1; review of K3d).
15. At K4 a device frame's capability is moved and copied in a message with
    its place word intact, and a device frame is in the lockstep world for
    messages (review of K3d). **Done at K4**: the wait worlds hold one, and
    `device_frames_cross_in_a_message_counted_on_their_region` is written out.

## Design review of `columen-core` (docs/spec/columen-core.md, a336c7c), 2026-12-20

Before any kernel code. Report in project files
`reviews/columen/2026-12-20-core-design-review.md`.

| Id | Severity | Finding | State |
|---|---|---|---|
| D-1 | **high**, design | object headers come from the parent untyped object's memory, and a device untyped object's memory is a device's registers: a header there is a write to the device | **fixed in the design and in the model** (step K0 below): a device frame has no header, a device untyped object makes frames only; its own header is static, made at boot, and carries the counts for all its frames |
| | design | the table of address-space identifiers and the IOMMU's root and context tables must be static, sized at boot | **stated** in columen-core.md §2.1 |
| | design | handles made from links need more than module privacy | **taken**: a self-check word in every header and slot, verified in release builds; the gate restricts the raw constructors to one module (columen-core.md §4) |
| | design | two watermarks, 128-byte slots (the slot keeps only a revoke mark), the model changed first | **agreed**; whether decision X7 (64-byte slots) changes is Shankar's to say, asked 2026-12-20 |

## Step K0 (26b8bf8..), 2026-12-20: the model charges a header for every object

- `HEADER_BITS` = 6 (model and ABI, `OBJECT_HEADER_BITS`). `retype` places objects
  upward as before and counts 64 units per object from the untyped object's far
  end (`Obj.headers`); `NoMemory` when objects and headers would meet; headers
  return when the last child goes. A device frame costs none, and device memory
  makes frames only (`WrongKind` for a smaller piece of device memory, which
  change set 30 allowed).
- `check()`: headers are whole, at least one per child, apart from what is
  handed out, none on device memory or on anything that is not untyped.
- Proof: `proofs/untyped.rs` redone with headers, 19 verified; four planted
  faults in the proved function rejected (`columen/TRUSTED.md`).
- Tests: the two tests that counted memory to the last unit rewritten
  (`retype_runs_out_of_memory_exactly_where_the_headers_begin`,
  `an_object_and_its_header_may_fill_an_untyped_exactly`); "the memory is whole
  again" is now a half and a quarter, since two halves no longer fit; device
  frames fill sixteen pages of device memory exactly; one invariant test. The
  boot enumeration starts from 2^14 units instead of 2^13. 248 tests.
- Planted faults: 8 of 8 seen (no charge; a charge for device frames; old
  headers forgotten; the count not stored; not reset; a device untyped child
  allowed; one header for several objects; the fit tested against the end).
- Not done here: slot size and `MAX_CNODE_SLOTS` (wait for Shankar on X7); the
  kernel's real object sizes, which replace the model's small ones in K1.

## From the review of step K0 (a336c7c..94fdad5), 2026-12-20

D-1 closed, no High. Frames-only device memory loses no driver use. Header
exhaustion is the same rule as body space.

| Id | Severity | Finding | State |
|---|---|---|---|
| K0-1 | med, design | with no splitting, what boot makes is the unit of delegation; and nothing makes a device untyped object after boot | **stated** in spec §3.2: one device untyped object per BAR at boot; hotplugged devices are out of version 1 |
| | spec | the headers a `Retype` writes belong to its zeroing bound | **stated** in §3.3 |
| | lockstep | the abstraction must check every header's address against its untyped object's header range, bodies and nested ranges | **in the design** (columen-core.md §6), for K1 |

## Step K1, first part (7dafea1..), 2026-12-21: `columen-core` begins

New crate `columen/core`, `no_std`, no `unsafe`, one dependency (`columen-abi`).
No operations yet; this part is sent early because everything later stands on it.

- `mem.rs`: `Phys` (an aligned address below 2^52), `Fault`, the `Mem` trait
  (`load`, `store`, `zero`, by word), `ArrayMem` for tests.
- `layout.rs`: every field position of the 8-word header and the 16-word slot,
  with compile-time assertions; `Field::set` refuses a value that does not fit.
- `handle.rs`: `Header` and `SlotAt`. Their inner address is private to the
  module, so the language itself keeps other modules from making one. Made by
  `create` (a new header), `from_link` (verified by the self-check word: address,
  birth stamp, boot key; never 0) and `SlotAt::in_cnode` (a user's index,
  bounded by the CNode's size, index 0 refused). An emptied slot and a destroyed
  header are zeroed, so old links stop verifying.
- Gate: a new check that the crate has no allocator, no writable or growing
  static, no `std`, no `unsafe` and one dependency, with a positive control for
  its pattern. 255 tests, 7 of them here.
- Decided here, for the review: the check word is keyed with boot entropy, since
  a frame's contents are the user's and an unkeyed check could be forged there;
  the capability's kind is kept in the slot as well as in the header (as the
  model does); `allow(dead_code)` for the crate until the operations exist.
- Also: `ObjectType::from_device_memory` is frames only (K0 left the ABI
  helper behind).

## From the review of step K1, first part (7dafea1..0690355), 2026-12-21

No High.

| Id | Rank | Finding | Answer |
|---|---|---|---|
| C-K1 | med-low | the check word was an invertible mix: one header an attacker reads gives the key | **fixed**: `check.rs`, SipHash-1-3 keyed with 128 bits of boot entropy, low bit forced so the word is never 0. The same code run as SipHash-2-4 matches the two published vectors and the standard library's SipHash for random keys and messages |
| C-K2 | low | `Keys` derived `Debug` | **fixed**: written by hand, prints no key |
| | | the header's check covered address and birth stamp only | **fixed**: it covers word 0 (body, size, kind) and the fixed part of word 1 (parent, device, zeroed); the flags that change later are left out |
| C-K3 | med | one way to follow a link, which treated a dangling link as a fault | **fixed**: `from_link` for links that must hold (a `Fault` if not) and `lookup(raw, born)` for links that may dangle (`None` when the thing is gone or the address was reused), for headers and slots, with a test that reuses an address |
| | | slot kind against header kind | **fixed**: the header's kind is the object's; `cap()` returns `Corrupt` on a mismatch and `fill` refuses to write one |

Added beyond the review: a slot's check also covers its capability word
(object, kind, rights; not the zombie and revoking flags) and its badge, and
`cap()` verifies it on every read. An operation that changes rights or a badge
in place must therefore write the check again; none does so far.

Planted faults (`/tmp/k1m/run.py`, 11): ten caught. The one that escapes
removes the kind comparison in `cap()`, which the check word now makes
unreachable (a changed kind already fails the check); it stays as a second
line. Gate threshold 258 tests, 10 in `columen-core`.

Second answer of the review (240db95): all three closed, nothing new. Taken in
the next commit: the sealed flag is under the header's check and `Header::seal`
writes the check again (a cleared flag is a header that does not verify); the
source of the boot key and the cost to measure at M1 are in columen-core.md §4;
owed with the tree operations: a test that a move leaves the source all zero
and the destination verifying. Gate threshold 259.

## Step K1, second part (c1171d8..), 2026-12-21: the capability operations on real memory

`columen-core` now has the operations: `core/src/kernel.rs` (`Kernel::boot`,
`retype` of untyped memory and CNodes, `copy`, `copy_owner`, `mint`,
`move_cap`, `delete`, `revoke`, with zombies, members, husks and park slots)
and `core/src/object.rs` (what a header records beyond the common fields).
The code follows the model's `ops.rs` and `tree.rs` rule for rule and in the
same order. New crate `columen/lockstep`: every call goes to the kernel (over
an array filled with junk) and to the model, the answers must be equal, a
refused call must leave both unchanged, and after every call the kernel's
memory is read back and compared with the model's state: every header field,
every slot of every CNode including the kernel's own, every tree link, every
step of a destruction, where each body and header lies in its untyped object,
and that a freed header is all zero.

For that the model got two things that change none of its rules:
`State::boot_sized` (a CNode's memory is as large as the kernel's CNode, so
that both run out of memory at the same call) and `view.rs` (read-only views
of an object and a slot).

Decided here, for the review:

- A `SlotName` is a CNode's header and an index: what is left of a slot
  address once the CNode capability has been looked up. The lookup itself
  (`addr.rs`, rights on the CNode capability) is not in this change set.
- Layout: capability count and revokes share word 3 of every header. A dying
  CNode needs five links and a position; three words hold four of them
  (the first member is stored without its six zero bits, beside the scan
  position) and the husk is in word 14 of the CNode's own first slot. The
  husk and a zombie in that slot never happen together (the model refuses to
  set a root with a husk aside); the kernel refuses both ways.
- `Retype` refuses every kind but untyped memory and CNode with `WrongKind`
  until K2 to K4 build them.
- A CNode's size is given to `Retype` as a number of slots, 2 to 2^14.

### Found by the lockstep run, in the model

| Id | Rank | Finding | Answer |
|---|---|---|---|
| L-1 | med, model | The rule of change set 51 (an untyped capability with children in a CNode destroyed from other memory is dropped like a copy, its children pass to the capability above) was tested only with a copy of another capability to the same untyped object. When it is the capability the objects were made through and the one above names the memory further up, the invariant checker called the result `BadDerivation`; when it is the capability to the memory made at boot, `Orphan`. The kernel and the model agreed on what they did; the checker and the rule did not | **decided** (mine, for the review): the behaviour stays, since taking the objects back would bill the destruction for another memory's trees, which is what C50-5 removed. The untyped object gets a ghost mark `adrift` when that happens, cleared when its last object is gone, and the two invariants allow an object to hang above its own memory, or below nothing, only past memory that is adrift. Spec §3.3 says what happens to the untyped object. Tests: `tests/park.rs` (the state, and that a revoke from above still finds everything) and an invariant test that each of the two trees without the mark is still a violation |

What L-1 leaves open, for the reviewer: a capability to the memory made at
boot that ends in a foreign dying CNode leaves everything made through it
with no capability above, for good. Nothing gains authority, but nobody can
revoke those objects any more. Only the root task holds that capability.
The alternative is to take everything back at the destroyer's cost.

Checks of this step: lockstep, about 190,000 calls in 1,600 worlds, no
difference. Planted faults in the kernel code (`/tmp/k1m/lock.py`, each built
and run against the lockstep tests): 44, 43 found. The one not found keeps the
owner's right on a minted capability; mint succeeds only on endpoints and
notifications, which the kernel cannot make before K4, so that path is not
reached at all yet (in the ledger). Gate threshold 266 tests.

## From the review of step K1, second part (c1171d8..aed68d7), 2026-12-21

No High in the kernel code.

| Id | Rank | Finding | Answer |
|---|---|---|---|
| C-L1 | med | L-1's boot case is a leak: hoisting the children of a capability with nothing above it leaves them out of any revoke's reach for good | **fixed** in model and kernel: `Move` of a capability to untyped memory with nothing above it (one the kernel made at boot) into a CNode made from memory is refused with `WrongKind` (the error is my choice); the holder hands on an owner's copy, whose children a hoist puts below the boot capability. The `Orphan` invariant is strict again, and the hoist step treats a capability with nothing above it as a broken kernel (`Internal`, `Fault`). Spec §3.3 |
| | | is `adrift` tight? (a) the untyped object's header stays while its objects do | yes: it is released only with no capability and no child, in the bounded walk up from the last child's release, paid by whoever removes that child; the lockstep run follows every object's parent link after every call, and now counts such objects (`capless_memory`, must be seen) |
| | | (b) no `Retype` from adrift memory | **not so, and left so**: when a copy with the owner's right survived the hoist, its holder still makes objects from the memory, and they hang below that copy as usual. With no capability left nothing can. Tested both ways in the invariant test. Told the reviewer |
| | | (c) the memory above does not reset its watermark meanwhile | the adrift object is itself a child of the memory above for as long as it lives, so that count is not zero; the lockstep run checks every body against its parent's watermark after every call |
| | | husk in slot 0 against a zombie set aside there | never both: a root has a husk only when its zombie sits in one of its own members, and a member has no capability, so no other destruction scans it or can adopt it; a zombie is set aside only by a destruction that finds it while scanning. A revoke that meets it as a leaf adopts or finishes it and never sets it aside. The model refuses the combination as `Internal` and no run has produced it. Written at `Header::husk` |
| | | caps and revokes in one word | compile-time assertion on both fields; and a count that would pass 32 bits is now a refusal (`NoMemory`, before anything is changed) where it was a `Fault`: capabilities to one object, and objects from one untyped object (my finding; needs 512 GiB of CNodes or a 1 TiB untyped object of 16-byte pieces) |
| | | planted fault "mint keeps the owner's right" | kept in `/tmp/k1m/lock.py` as k23; on the gate list: must be found at K4 |

Also in this change set: the lookup of slot addresses in the kernel
(`core/src/addr.rs`: `Reach`, `resolve`, the `_at` calls; the rules of the
model's `addr.rs`), in the lockstep run as 40 % of the calls, from the root
CNode or another; and decision X7 as Shankar changed it on 2026-12-20:
128-byte slots, CNodes of at most 2^14 slots (spec §3.1, §3.2; ABI).


Checks: the lockstep run now makes about 26,000 calls by address (6,000 of
them refused for rights, 3,000 through a second CNode), all agreeing.
Thirteen planted faults in the lookup and in the Move rule
(`/tmp/k1m/addr.py`: a right swapped or dropped for each reach, the
owner's-right test on removal and on moving out, the kind and zombie tests
on the CNode capability, the Move rule off, widened and inverted): all
thirteen seen by the lockstep run.

## From the review of 4bd4499, 2026-12-21

C-L1, the husk question and the counts are closed; retyping from memory
whose only capability is a surviving owner's copy is accepted. Nothing above
Low.

| Id | Rank | Finding | Answer |
|---|---|---|---|
| C-L2 | low | `WrongKind` for the refused `Move` points at the object's type, and the type is fine | **fixed**: `BadArgument`, in model, kernel, spec §3.3 and the ABI's `Move`. Tested: a send that gives the boot-made memory capability away is refused the same way and moves nothing (`tests/ipc.rs`), and an owner's copy of it into a CNode made from memory still works (lockstep). Spec §3.2 says the other boot-made capabilities may be moved anywhere |

## Step K2, first part (0b8551b..), 2026-12-21: page tables on real memory

`columen-core` gets frames, address spaces and page tables from `Retype`, and the
table calls: `map_table(table, space, vaddr, level)`, `unmap_table`, and the
cut made when the last capability to a table or a space goes (`core/src/tables.rs`,
`pte.rs`; records in the header, `object.rs`). The rules are the model's
(`frames.rs`: `install`, `unmap_table`, `forget_place`, `detach`); the addresses
are new.

- **Decision C-D4 (mine, for the review): a page table object is two pages**
  (`docs/spec/columen-core.md` §4a). A walk needs the header of the table an
  address falls in, and an entry only has the address of its page. The second page
  has one word per entry: the header of the table installed there. The model's
  `PAGE_TABLE_BITS` is 13.
- **The top table is a `PageTable` like the others** (level 1). The kernel spec
  said in one place that the root table is part of the `AddressSpace` object; the
  model never had it so. Spec §3.2 and §3.6 now say what the model does. For K5:
  what a record must hold when a space is destroyed is its top table, since that
  is the memory the cores' root pointers name; the joined model holds the space.
  To reconcile there.
- **What the kernel checks that the model cannot**: the level exists; the address
  is a user address and the first of an entry of the table above (`BadArgument`);
  the entry is empty (`AlreadyMapped`). After the model's checks, in the model's
  order, so that every answer the model gives is the kernel's.
- **Found in the model while writing the kernel**: `install` forgot a stale
  record of the table's old place before it had decided that the call succeeds, so
  a refused `MapTable` (`NotConfigured`, `BadArgument`) could change the state.
  Harmless (the record led nowhere) and against the rule that an error changes
  nothing. Reordered; the lockstep run asserts the rule for both sides on every
  refusal.
- **Not yet**: the entries of the kernel's half of a top table (architecture
  step); invalidation and holding of removed tables (K5, as in the joined model);
  a large page where a table is (part b); DMA domains and the IOMMU's format
  (part c); the trap page's address (K3, with `SetTrapPage`).

Checks: the lockstep run has worlds of 128 KiB with an address space and six
tables to begin with, about 20,000 calls done and 60,000 refused, table calls
mixed with the capability calls. After every call each table's place, level,
index and counts are compared with the model's, and all 512 entries of every
table, with the kernel's word beside each, must be exactly the tables the model
has installed there, at the index they were put, and zero elsewhere. Seen and
required: top tables, lower ones, the last level, tables holding tables, tables
whose record leads to a table that is gone (10,000 states), `Unmap`, and every
refusal (`AlreadyMapped`, `NotMapped`, `NotConfigured`, `NotEmpty`,
`BadArgument`, `NoRights`, `WrongKind`). A directed test covers what the model
cannot ask (levels 0 and 5, an address in the middle of an entry, with page
bits, in the kernel's half, beyond 48 bits, a taken entry; each leaves the
memory unchanged) and four levels with the second one deleted.

Planted faults in the table code (`/tmp/k1m/tab.py`, 22: a right, each
precondition, the walk one level off, the count, the entry, the kernel's word,
the user bit of an entry, the cut at each end, the stored level, the object's
size, each address check): 21 found at first. The one not found left a top
table's record pointing at its destroyed address space, which reads the same as
no record; the comparison now requires both ends cut together, and finds it.
Gate 9/9 with Verus, 270 tests.

## From the review of step K2, first part (4bd4499..7a175b5), 2026-12-21

No High in the kernel code. One High in the design, in the joined model, found
through my question about what holds the top table.

| Id | Rank | Finding | Answer |
|---|---|---|---|
| C-K2a-1 | **high** | The joined model's running core named (thread, space), and every access walked from the address space's current top table, as if the root register were read again each time. Hardware keeps it. A core that answered the removal of its top table by flushing only would walk on from a table that is then let go and can be made into a frame | **fixed in the model and the spec**: what a core runs has a root (table and birth stamp); a call that changes an address space's top table names the threads other cores run there; a core that answers a record naming its address space or its root stops running the thread; dispatch needs a top table and reads it under the lock; the same check at kernel entry. Checker: `StaleRoot`, and `FreedTable` for a root. Rule switch `reload_roots`: off, the written-out case gives `StaleRoot` and then `FreedTable`, and the search finds `StaleRoot` unaided at depth 4. With the rule on, the search (now with the top table taken out, put back and deleted among its calls) keeps every invariant. Spec §5.5. For `columen-core` K5: the IPI handler must not return to user mode on the old root |
| | | C-D4: assert that the kernel's word is non-zero exactly where the entry is a table pointer, cleared together | the lockstep comparison already requires each (entry, word) pair to be exactly what the model's records give, for all 512 places of every table after every call; the planted faults t9 (word not written) and t10 (not cleared) are found by it |
| | | are kernel-only refusals compared too | the directed test runs each on a copy and requires the copy to equal the kernel's memory word for word |
| | | accessed and dirty bits | for the architecture ledger: hardware sets them in present entries, so an entry is read by the kernel only as "zero or not", which they cannot change; the host memory cannot show a processor writing them. Part b keeps to that |
| | | the user range covers the top index | compile-time assertion in `pte.rs` (47 bits = entries 0 to 255), unit test and directed test at entries 255 and 256 |

## Step K2, second part (0632a82..), 2026-12-21: frames mapped, unmapped and sealed

`core/src/frames.rs`: `Frame.Map` at an address, `Frame.Unmap`, `Frame.Seal`, on
the same memory as the tables of the first part.

- **Where a mapping is kept.** In the frame capability's own slot, four words:
  the table it went into with that table's birth stamp and the index, the access,
  the address space with its birth stamp, and the two flags (DMA, uncached). One
  mapping per capability, as in the model; a `Move` carries it, a copy starts
  without one. The frame's header holds the three counts (writers by processor,
  writers by DMA, executors) and the sealed bit; a table's header counts the
  entries in use.
- **The level comes from the frame, never from the caller.** A 2 MiB frame is one
  entry of a level 3 table with the large-page bit; a frame of 4 KiB to 1 MiB is
  1 to 256 entries of one level 4 table. `Map` walks to that level and no
  further, so a small frame cannot become an entry of a higher level whatever
  the address is (C37-2 holds by construction; the test still asks).
- **A large page and a table at one place** (C19-4): an entry that is taken
  answers `AlreadyMapped` to both calls. A walk that meets a large page on its
  way down also answers `AlreadyMapped` (the place is taken), where a missing
  table answers `NotConfigured`. The kernel tells the two apart by its own word
  beside the entry (C-D4), never by reading the entry's bits.
- **Addresses.** The frame's address must be a multiple of its size and in the
  user's half; all its entries must be free, or nothing is written.
- **A mapping whose table is gone.** `Unmap` and the last capability's removal
  find the table by address and birth stamp; when it is gone, or made again as
  something else, only the record and the frame's counts are undone.
- **Executable mappings** are refused with `NoRights` for now: there are no
  grants and no tickets before part c. The refusal for a writable mapping of a
  frame that has executors is written and cannot be reached until then.
- **Entry format.** Present and user always; writable only for a writable
  mapping; no-execute unless executable; cache-disable and write-through for
  uncached device memory; bit 7 for a large page.
- **Spec**: §5.5 now says that `Resume` of a thread whose address space has no
  top table succeeds and the thread is not dispatched (asked by the review).

Checks: the lockstep run now maps, unmaps and seals among the table and
capability calls, in worlds that begin with four levels and three frames. After
every call it compares each frame capability's mapping record (table, birth
stamps, index, access, space) and each frame's sealed bit and three counts with
the model's, and every entry of every table must be exactly a table pointer, a
leaf with the flags its mapping asks for, or zero. Seen and required in one run:
about 870 mappings done (540 writable, 12,000 pages), 530 unmapped, 7,000 states
with a mapping whose table is gone, 680 seals, and the refusals `Sealed` and
`MappingConflict` over a hundred times each. Three tests on a 4 MiB machine
that the model cannot describe: a small frame at every level's entry, a large
page against a table both ways, and addresses outside the user's half.

Planted faults in the frame code (`/tmp/k1m/frm.py`, 27: each right, each
precondition, the alignment and range checks, the level taken from the size, the
free-entry check, each count, each flag of an entry, the record's fields, the
undoing at unmap and at the last capability, the seal's rights and its writers
check): 27 found; the first test to fail was the lockstep comparison for 6,
the unit test of the entry format for 2 and the three address tests for 19
(those run first, so this does not say the comparison would have missed them). Not planted because it
cannot be reached yet: the executors check on a writable map (part c).

## From the review of step K2, second part (0632a82..b4284eb), 2026-12-21

No High. The five decisions put to the review stand.

| Id | Rank | Finding | Answer |
|---|---|---|---|
| C-K2b-1 | note, architecture | the uncached type relies on entry 3 of the page attribute table staying "uncacheable"; a large page carries its attribute-table bit elsewhere | **written beside the constant** (`core/src/pte.rs`); for the architecture step: entry 3 is never reprogrammed, write-combining takes another entry |
| C-K2b-2 | note, boot | "not executable" relies on the processor's no-execute feature being on | **in the spec** (§3.6) as a boot requirement that is checked; written beside the constant |
| C-K2b-3 | low | address 0 could be mapped; a kernel null dereference would read user memory unless the processor refuses kernel access to user pages | **both**: `Map` refuses any frame below 64 KiB (`BadArgument`, `MIN_USER_ADDRESS`; a table may be installed there and stays empty there), and the spec makes the processor features a boot requirement. Test: `no_frame_goes_outside_the_users_addresses` |
| | note | removing a mapping costs up to 256 stores inside one step of a revoke | for the per-step cost table at the M1 lock-hold measurement |
| | asked | the unreachable "writable while executable" check becomes a planted fault at part c | done below (g13) |

## Step K2, third part, first half (b4284eb..), 2026-12-21: grants, tickets, executable mappings

`core/src/grants.rs` (`ExecGrant.Endorse`, `ExecGrant.Bind`), the executable case
of `Frame.Map`, and the control objects at boot. DMA domains and the IOMMU's
entry format are the second half.

- **Control objects.** Boot is given 64 bytes for each and makes the ExecGrant and
  the IommuControl object there. A control object is its header: the header names
  itself as the body. Their capabilities are in the last two slots of the root
  CNode. Nothing else makes one: neither kind is on `Retype`'s list.
- **What a capability to the ExecGrant is** (unbound, bound to a space, a ticket
  for a frame) is two words of its slot, written when the slot is filled: the
  object's header address with a flag, and the object's birth stamp. **Both are
  under the slot's check word**, with the rights and the badge: a slot whose
  binding or ticket was changed in memory no longer reads as a capability. A copy
  carries them; nothing changes them. Those two words are the ones a frame
  capability uses for its mapping record, so a grant slot never reads as mapped
  and refuses a record.
- **One executable mapping per ticket or bound capability** (C7-1): the frame
  capability's slot and the grant's slot name each other in one word each. The
  link is one the kernel keeps true (followed with `from_link`, a fault if it does
  not hold): a `Move` of either end rewrites the other's word, and the removal of
  either capability, by delete, revoke or a CNode's destruction, takes the mapping
  away in that step, entries and count.
- **The rules of `Map` for an executable mapping**, in the model's order: not in a
  DMA domain, not a device frame, a grant named, of the right kind, with the read
  right, and either a ticket for this very frame (header and birth stamp) or a
  capability bound to this very space with the frame sealed or the caller's frame
  capability writable (C5-2); no writer anywhere; the grant not already running a
  mapping. The entry is written without the no-execute bit, never writable.
- **Only the owner passes the unbound grant on** (C5-1): `Copy` and `Mint` of it
  need the owner's right; `Endorse` and `Bind` are uses, not copies.
- **The model** gained `State::boot_full_sized` and the `runs` link in its
  read-only view. No rule changed.

Checks. A third kind of world in the lockstep run (control objects, four levels
of tables, three frames, a ticket and a bound capability to begin with; 500
worlds, 100,000 calls): after every call each ExecGrant capability's binding or
ticket, both ends of every executable mapping, the executors count and the entry
bits are compared with the model's. Seen and required: tickets and bound
capabilities made by random calls, mappings through each, mappings taken away by
a call that was not `Unmap`, an end of a running mapping moved, and the refusals
`NotSealed`, `MappingConflict`, `AlreadyMapped`, `NoRights`, `WrongKind`. Two
written-out sequences: every refusal of an executable mapping and every way of
taking one away, ending with a revoke of the grant that takes all of them; and a
ticket whose frame is deleted and made again at the same header, which the old
ticket does not run. A unit test changes each grant word in memory and requires
the slot to stop reading.

Planted faults (`/tmp/k1m/grn.py`, 30: the owner rule, the copy carrying the
binding, each condition of an executable mapping, the peer link at move, at
unmap and at removal from either end, the entry bit, the count, each check of
`Endorse` and `Bind`, the rights of what they make, the check word's coverage,
the 64 KiB rule, and g13, the writable-while-executable check that part b could
not reach): 27 found at first. Of the three not found:
- g5 (a ticket matched by header address alone): **a real gap in the tests**,
  closed by the second written-out sequence, which finds it.
- g8 (a bound capability matched by birth stamp alone): equivalent. Birth stamps
  come from one clock and are never used twice, so the address adds nothing; it
  stays as a second check.
- g23 (`Bind` of a bound capability answers `BadArgument`): unreachable, in the
  model too. A bound capability and a ticket carry the read right only, so the
  rights check answers first. Kept as a defence.

Not reached in the kernel yet, and so not tested there: an executable mapping of
a device frame or in a DMA domain (no device memory and no domains before the
second half).

## From the review of step K2, third part, first half (b4284eb..86e3288), 2026-12-21

No High. The decisions put to the review stand.

| Id | Rank | Finding | Answer |
|---|---|---|---|
| C-K2c-1 | med-low | the link between the two ends of an executable mapping was followed with a check that some occupied slot is there. After a kernel bug that left it stale, another capability in that slot would pass, and removing a grant would drop someone else's mapping | **fixed**: following the link requires the slot it leads to to name this one back, and is a fault otherwise (`SlotAt::peer`). Unit test with a one-sided link, a moved end and another capability in the place; the lockstep comparison already requires both ends after every call. Planted fault d20 |
| | optional | the mapping record is not under the slot's check | not done: it would mean a hash at every map and unmap; the record leads only to a table found by address and birth stamp, and its entries are cleared only where they are non-zero. To weigh again with the measurements at M1 |
| | asked | the control capabilities' places in the root CNode as ABI constants, never the kernel's own slot | open, **before any root-task code**: boot refuses a root CNode too small for them today |
| | asked | is the writable-while-executable check among the planted faults | yes, g13, found |

## Step K2, third part, second half (86e3288..), 2026-12-21: DMA domains

`core/src/dma.rs` (`IommuControl.MakeDomain`), `pte::Format`, and the DMA cases
of `MapTable` and `Map`. This ends step K2 except for device memory, below.

- **Making a domain** needs the IommuControl capability with the write right and
  is otherwise a `Retype`; `Retype` itself refuses the kind. A domain is an
  object of one page like an address space, and like it has a top table
  installed with `MapTable`.
- **The IOMMU's format.** A table installed in a domain gets its pointer entries
  and its page entries in AMD's IOMMU format (the first hardware): present, a
  read and a write permission, and in a pointer the number of levels below it. A
  page entry of the level's own size has no level below, at the last level and
  one above alike; there is no "large" bit. The format is decided by the space the
  call names, at install and at map; a table is installed only while empty, so
  no entry is read or cleared in the other format (clearing writes zero in
  both).
- **A device's addresses.** All 48 bits, the upper half of the top table
  included; address 0 is an address. `Map` refuses the interrupt-message range
  and the bus's own range below 1 TiB before it looks for a table.
- **A device's write counts** in the frame's second count: against `Seal`,
  against an executable mapping, and a sealed frame is not mapped writable for a
  device either. A device runs nothing (`BadArgument`), and a grant is not bound
  to a domain (`WrongKind`).
- **Where the bit positions come from**: FreeBSD's AMD IOMMU driver
  (`sys/x86/iommu/amd_reg.h`, `amd_idpgtbl.c`: the entry's fields and how the
  driver fills the level field), read for the facts; no code taken. **Not checked
  against AMD's specification text or against hardware**, and Intel's format is
  not written. In the trusted-base ledger until Vaahana's IOMMU reads these
  tables.

Checks. A fourth kind of world in the lockstep run (the grant world plus a
domain with four levels of tables): 500 worlds, 100,000 calls, about 850
domains made, 2,500 tables installed in domains, 480 frames mapped for a device
(245 writable), 17,000 states with a frame a device can write. Every entry of
every table is compared in the format of the space it was installed in. A
written-out sequence for the rules about sealing and running; a kernel-only
test for the exact bits, the upper half and the two ranges; a unit test of the
format.

Planted faults (`/tmp/k1m/dma.py`, 18: the control capability's kind and right,
the kind on `Retype`'s list, the format at install and at map, each bit and the
level field, the 48-bit limit, the ranges, the device's count at map, unmap,
seal and execute, execution in a domain, the back-pointer check of C-K2c-1, and
the 64 KiB rule wrongly applied to a device): 18 found.

**Not built: device memory.** Device untyped objects and device frames
(columen-core.md §2.1: a frame capability without a header of its own) are not
in the kernel yet, so three refusals written in `Map` and `Seal` are not reached:
a device frame in a DMA domain, executable, or sealed. They are a step of their
own before the hardware layer, with the uncached entry type, which only they
use.

Review of the second half (d269149): no High; C-K2c-1 closed. The reviewer read
the device table entry against AMD's IOMMU specification and found the same
fields (present bit 0, next level bits 9 to 11, read bit 61, write bit 62; a
next level of 0 in a level-2 entry is a 2 MiB page). It stays in the
trusted-base ledger until something reads the tables. Taken from the review:

- **C-K2c2-1 (Medium, for the architecture layer's gate list).** The firmware's
  IVRS table can name exclusion ranges, which let a flagged device bypass
  translation: the kernel never programs one. Where the table names unity-mapped
  ranges, `Map` refuses a device address that overlaps one unless that domain was
  given the identity map. ATS is off in every device table entry (C11-4). A next
  level of 7 is never written and is `Corrupt` when read.
- **Order changed.** Device memory is built after K3 and before K4, not before
  the hardware layer: a frame capability without a header changes what a
  capability check reads (slot kind against header kind, the check word, lookup
  by birth stamp, the hold count on the untyped object), and K4 moves
  capabilities and K5 holds frames in records, so both would be built twice.

### Step K3: threads

`core/src/threads.rs`, with changes in `kernel.rs`, `handle.rs`, `object.rs`
and `layout.rs`. Built against the model's `threads.rs` and run beside it.

What is where:

- **A thread's memory begins with three slots**, laid out as a CNode's first
  three: the kernel's own (where what is left of a thread is set aside), the
  slot of its address space and the slot of its root CNode. So the code that
  destroys a CNode in steps destroys a thread, with a limit of two slots, and
  the model's index n is the kernel's n + 1 for a thread as for a CNode. No
  name a call gives reaches them: a name is looked up only in a CNode. After
  the slots: the thread's SchedContext, the slot of its revoke, and whether it
  was resumed. A SchedContext keeps its thread and its time in its header.
- **`SetSpace` and `SetRoot`** put a child copy (read and write, never the
  owner's right) into the thread's slot through the same code as `Copy`.
  Such a slot names its thread, in the word a frame capability uses for its
  mapping; whoever empties it, or turns it into a zombie, ends the thread's
  revoke in the same step.
- **Three links with two ends**, each checked at both ends when followed
  (the lesson of C-K2c-1): a thread and its SchedContext, a thread and the
  slot of its revoke, a thread's slot and its thread. A slot names its
  revoker in the word that, in an empty first slot, names a husk; a zombie
  has no revoke, so the two never meet.
- **The SchedControl** is the third control object made at boot, its
  capability three slots before the last of the root CNode. `Retype` makes
  threads (2 KiB) and SchedContexts (128 bytes), empty of time.
- **`Revoke` as a thread's call** (`revoke_as`): the caller is given by the
  kernel as a header and looked up again by its birth stamp afterwards, since
  the revoke may have destroyed it. "Did this call remove anything" is a
  count of slots emptied, kept outside the kernel's memory.

Findings of this step, all mine:

- **C-K3-1 (Medium, model and spec; fixed).** The model's `SetRoot` tried
  the whole call on a copy of its state: destroy the earlier root CNode, then
  make the copy, and on a refusal of the copy throw everything away. A kernel
  cannot undo a destruction. Now a `SetRoot` that finds an earlier root
  which takes steps only destroys it and answers `Preempted`, also from the
  call that finishes; the call made again finds the slot empty and sets the
  root after checking everything first. The one-step replacement (the earlier
  root is not the last capability) checks first too, with one subtlety:
  emptying the slot gives up the thread's own revoke, which may be the very
  thing that would refuse the copy, so the check discounts it
  (`blocked_but`). Spec §3.3 and the method table changed; two model tests
  rewritten.
- **C-K3-2 (Low, model; fixed).** `revoke_as` answered `Internal` for a slot
  index outside every CNode, before `Revoke`'s own check. Now `InvalidSlot`.
  Found by the first random run.
- **C-K3-3 (Low, kernel; fixed).** Ending a revoke cleared the slot's mark
  before it checked the thread's end of the link, so a link found wrong left
  the slot half changed. The check is first now. Found by the unit test
  written for the check.

Checks. A fifth kind of world in the lockstep run (the SchedControl, two
CNodes, two threads, two SchedContexts, an address space and a CNode to be a
root): 500 worlds, 100,000 calls. Seen: 12,800 states with a thread that can
run in a space, 440 with a thread's revoke under way, 4,900 with a thread
holding the last capability to its root, 1,900 with a thread being destroyed
in steps, 190 with a thread as or with a husk, 1,300 with something set
aside; `NotConfigured`, `AlreadyMapped`, `NotMapped` and `RevokeInProgress`
all answered. Six written-out sequences (a thread and its root that hold each
other, from the same memory and from different memory; `SetRoot` over a last
root; who owns a revoke and when it is given up; the depth limit; a root
destroyed under a thread with a revoke) and three unit tests of the links.

Planted faults (`/tmp/k1m/thr.py`, 53): 48 found at first; three more after
tests were added for them (the depth check in `SetSpace`, the end of a revoke
when a root becomes a zombie, which 100,000 random calls never reached, and
the resumed word holding neither 0 nor 1); two are equivalent (a zombie CNode
in a thread's root slot always has one capability; a thread being destroyed
has already lost its SchedContext, so the test for "dying" in `can_run`
changes nothing).

**Not built here, moved to later steps:** waiting and what ends a wait (K4);
which core runs a thread, and with it the rules that a thread with no top
table is not dispatched and where the trap page may be (K5); device memory
is the next step (K3d).

Review of K3 (ecdb03a): no High. Taken from it, in the next commit:

- **C-K3-4 (Medium-low, kernel; fixed).** (The reviewer's "C-K3-2"; the
  number was taken above.) `SlotAt::in_cnode`, the one way from a user's index
  to a slot, had been widened to take a thread's header, so a single
  forgotten kind check in a caller would have let an index reach a thread's
  own slots. It takes a CNode and nothing else again; the kernel's own walk
  over the slots of a CNode or a thread (`destroy_step`) uses a
  crate-private `SlotAt::holding`, and a thread's two slots are reached by
  `SlotAt::in_thread`. A unit test names slots "in" a thread in `Copy` and
  `Delete` and wants `InvalidSlot`; three planted faults (the kind check
  dropped from `validate`, from `validate_resume`, from `in_cnode`), each
  found.
- **`Preempted` with budget left** is accepted, with the ABI saying what it
  means: "call again, the state has moved forward", not only "the budget ran
  out" (ABI error text and spec §4.2).
- **The discount in `blocked_but`** follows the walk up the untyped
  ancestors: asked for and confirmed by a written-out sequence in which a
  thread is revoking the untyped object its new root CNode was made from
  (it may take the root, since replacing its old one ends that revoke;
  another thread may not; nor may it, once it has no earlier root to give
  up).
- **`Kernel.emptied`** is `None` between calls: the one call that counts
  sets it and takes it back before anything else, a refusal included.
  Two planted faults (the count not taken back, the count never raised),
  found. To be per core at K5.
- The back-pointer checks are in the lockstep read-back already: the
  comparison reads each link through the accessor that checks both ends
  (`Header::sched`, `Header::revoking`, `SlotAt::holder`), for every thread,
  SchedContext and slot after every call.

Planted faults after these: 58, 56 found, two equivalent.

## Step K3d: device memory (2026-12-21)

Device untyped memory at boot and device frames without a header
(columen-core.md §2.1), which the review of K2 asked for before K4 because
they change what a capability looks like.

**What a device frame's capability is.** Its first word names the device
untyped object and says "Frame". Word 13 of the slot (the other end of an
executable mapping in other slots; a device frame never has one) holds the
frame's offset in that object, its size, and a flag set nowhere else. The
word is fixed when the slot is filled and is under the slot's self-check,
with the kind and the object. `SlotAt::cap` returns the place with the
capability (`CapWord.device`) and checks it against the object each time:
a device untyped object, a size frames have, an offset that is a multiple
of it, an end inside. Code that takes a frame capability for a header
reads an untyped object's header instead and faults on the kind, loudly.

**Counts.** The capabilities to all frames of a device untyped object are
counted together, in that object's count of what was made from it; with the
last one its watermark goes back to 0. Nothing is counted per frame (no
sealing, no execution, no device mapping, so nothing to keep apart).

**C-K3d-1 (design, mine; told to the reviewer before building; accepted
as "safe but coarse").** A revoke through a device frame's capability has
no header to be counted on, so it is counted on the device untyped object:
while it is unfinished, nothing is derived from any frame of that region
and no frame is made from it (`RevokeInProgress`). The model changed to
say the same (`State::revoke_home`), so the lockstep run compares it; the
kernel spec says it in §3.2. The reviewer's finer alternative, a walk up
the capability's ancestors at each derivation, was not taken: a slot
reaches its parent only along its siblings, so the walk is not bounded by
the depth limit. Who is held up: only holders of frames of the same device
region, by a holder of the owner's right on one of them, which is that
device's driver.

**The kernel never touches device memory.** `Retype` from it makes no
header and zeroes nothing, `Map` writes only table entries. In the lockstep
world the device memory is at an address far outside the memory the kernel
is given, so any access is a fault; a planted fault that zeroes one word of
a new device frame is found by that.

**Checks.** One model test (the region-wide stop and its end), two unit
tests (the place under the check word; what boot takes as device memory),
a random run of 20,000 calls in 100 worlds (2,220 device frames made,
1,684 gone, device memory used again from its start 109 times, 522 checks
with a device frame's revoke unfinished) and one written-out sequence.
34 planted faults: 31 found. Three change nothing a test can see, and are
kept as written: the second check of the place in `SlotAt::cap` (the
self-check already covers the word, and only `fill` writes it); the
release of a device untyped object when its last frame goes and no
capability names it (frames are derivation children of a capability to it,
so today the frames always go first; records that hold frames, K5, may
change that); the explicit refusal to endorse a device frame (an untyped
object's header never has the sealed flag). One fault first got through
(boot took a device region that was not a multiple of its size) and has a
test now.

**Runner hazard found.** The fault runner copies the tree with file times
kept, so a fault left built in the shared target directory by the previous
run looked "fresh" to cargo and the next run's first build was the old
fault. The runners now touch every source file after copying. Results
within one run were not affected (each fault rewrites its file).

**Left for later:** device memory in the joined model's records (a record
that names a device frame holds its region, C18-2), with K5; the reset of
a device before its memory goes to a new holder (spec §3.2) is the root
task's and the driver's.

Review of K3d (11caf7f): no High; the reviewer went through every use of a
capability's object outside `handle.rs` and found no path missed. Taken, in
the next commit:

- **The order of the refusals is pinned.** `seal` and `endorse` refuse a
  device frame before they read any frame field, which matters because the
  words a frame keeps its counts in are an untyped object's watermarks. Two
  of the kernel's readers were quiet about being asked of the wrong kind
  (`is_sealed` answered "no", the three counts answered 0), so a refusal
  moved below the read changed nothing visible, and my sentence above that
  such a read "faults on the kind, loudly" was not true of them. They are
  loud now: `Header::is_sealed`, `cpu_writers`, `dma_writers` and
  `executors` are `Corrupt` for anything but a frame, and the lockstep
  read-back asks them only of frames (and checks that they refuse the
  rest). Four more planted faults (each refusal moved below the read; each
  reader made quiet again), all found; the fault that drops the refusal in
  `endorse`, which had no visible effect before, is found too.
- **C-K3d-3 (Low; fixed).** The model counted a writable mapping of a
  device frame and the kernel did not, with the harness looking away. The
  model counts nothing on a device frame now, and its invariant says so
  (`Violation::Device`), so a later rule that reads those counts cannot
  mean two things.
- **C-K3d-2 (Medium, for K5; gate list item 13).** The watermark of a
  device untyped object is reset when the last capability to its last
  frame goes. Once records hold frames, a stale translation may still
  reach a page of that region, and a `Retype` after the reset would hand
  the same device addresses out again. The reset must wait for the holds.
- One region at boot is fine until the hal step; the list of regions is
  gate list item 14. The region-wide revoke count is accepted as stated in
  spec §3.2.

Planted faults for K3d after these: 38, 36 found, two with no visible
effect (the second check of the place behind the slot's self-check; the
release the derivation tree makes unreachable).

## Step K4: endpoints, replies and messages with capabilities (2026-12-21)

The design is columen-core.md §4b, reviewed before any of it was built.
`core/src/wait.rs` is the code: `call` and `recv` by a thread with slot
addresses and a budget, `reply`, `send_now`; an endpoint's queue as a list
through the waiting threads, checked at both ends of every link; the Reply
object and the thread it holds; what a waiting thread keeps (names, never
slots); the two-pass transfer; an endpoint destroyed a waiter a step, and
set aside in its own park slot when its last capability lay in a CNode of
other memory.

**What building changed in the design.**

- A thread that waits for an answer names its Reply object (thread word
  68). The design had only the Reply object's word; with one end a wrong
  link cannot be noticed, and every other link in the kernel has two.
- `derive_into` and `move_cap` were each split into a function that only
  reads and one that only writes, for every caller, not only for messages.
  The reading half of a copy takes "how many more are coming for this
  object" (reviewer's rule 1), which is 0 outside a message.
- Taking a thread out of a queue reads and checks every link it will
  write, and that the ends are ends, before it writes one. A unit test
  showed the first version did not notice an endpoint whose "last" was
  wrong when the first thread left.

**Checks.** The lockstep comparison reads back, for every endpoint, its
queue thread by thread and its park slot; for every Reply object the
thread held; for every thread what it waits in, each name it gave, and how
its last wait ended. A flag change of a queue (callers to receivers) is
accepted only if no thread is in both the queue before and after. Random
run: 1,000 worlds of 200 calls, 65 % of them waits (481 meetings by a
call, 560 by a receive, 747 answers, 1,255 sends, 2,595 endpoint zombies,
45 messages with a device frame); the run fails if any of 16 kinds of
event or any of a list of refusals was never seen. Five written-out
sequences and two unit tests.

**Planted faults: 62, 60 found.** Ten of the 60 only after new tests,
which is what the run is for:

- *A waiter judged again when met* (three faults: the receiver's read
  right, and for each side that its capability still names this endpoint).
  The random run does not get there: it needs the slot a waiting thread
  named emptied and filled again with a weaker capability or one to
  another endpoint, while a second capability keeps the endpoint alive.
  Written out now, for a receiver and a caller
  (`a_waiter_whose_capability_was_exchanged_is_sent_away_when_met`). These
  are the checks of findings C44-1 and C45-2, so the gap mattered.
- *A ticket given away alone* did not take the frame's executable mapping
  with it, and *an installed page table* could be given away: the wait
  worlds have neither tickets nor tables. Both are in the written-out
  frame-and-ticket test now.
- *`SetRoot` with no budget* on a waiting thread that holds the last
  capability to its root: the wait must end before the destruction has
  budget to begin. Written out.
- *The root kept with a wait is another CNode than the one in the root
  slot* (reviewer's rule for every meeting), and *a queue's last thread
  says something follows it*: both are states only wrong memory gives, so
  both are in the unit test that writes wrong words.

Two change nothing a test can see: `cancel_wait` in `detach_thread` and at
the commit of `SetSpace`/`SetRoot`. A waiting thread always has an address
space and a root, emptying either slot goes through `bereave`, and
`bereave` ends the wait. The two calls stay, as the place where the rule
(C47-1) is said; they cost one read.

Asked for by the design review and found: "mint keeps the owner's right"
(gate list item 11); the clock taken before the last check, at each of the
three places; the count checked per item instead of across items.

**Not reached, stated:** the count across items is a unit test (a header
written one below the limit), since no lockstep world holds 2^32
capabilities. The wait worlds have one endpoint to begin with and three
threads. Nothing here runs a thread: "can run" is compared, and a thread
that blocks is not yet taken off a core (K5). Notifications, timeouts,
priorities and the words of a message are not in K4.

**Left open.** `Accept`, `Give` and `Kinds` live in the core crate and
probably belong in the ABI crate with the message header. The size of an
endpoint (320 bytes with its header) is to be weighed at M1.

Review of K4 (7fc3aa0): no High; the reviewer walked the second pass of a
transfer, the sums per object, and every path that ends a wait, and found
nothing. Taken, in the next commit:

- **What changes between a wait and its meeting** is what a random run
  seldom makes, and where three faults had got through. A directed test
  now writes out every pair: one waiting thread (a receiver, or a caller
  that gives away or copies), and one of 29 changes to what it named (its
  endpoint capability, its Reply capability, the capability offered, the
  slot received into, the CNode capability its addresses pass through, its
  root: deleted, moved, exchanged for a weaker or another one, revoked),
  made before the meeting or, for a caller, between the meeting and the
  answer. 174 cases, the kernel and the model compared after every call;
  they end in 15 different ways and the test fails if the main ones are
  missing. A capability exchanged for one with another badge is met with
  the new badge, pinned.
- **The send-away loop under a budget** (C49-1) is written out in the
  lockstep: budget 0 changes nothing, each unit sends one broken receiver
  away, and a call out of budget is to be made again.
- **What a receiver accepts** is judged on the offered capability's own
  rights in the model and the kernel alike (the owner's right matters only
  for a capability given away; a copy never carries it).
- **Stranded waiters.** Kernel spec §3.3 now says that threads at an
  endpoint that was set aside have the timeout as their remedy, as against
  a server that does not answer, and that the memory manager takes a
  cell's memory back with one revoke from the capability all of it was
  made through.

**C-K4-1 (Medium; mine, seen while writing the directed test; the
reviewer's rating and rule; fixed).** An answer whose capability could not
be placed (the caller's slot gone, full, or out of reach, or the capability
not what the caller accepts) was refused to the server with the caller
still held. A client that fills or revokes its own answer slots then keeps
the server's Reply object for as long as the server retries the same
answer, and a server with one Reply object serves nobody else: finding
C44-2 again, one side's fault blamed on the other. Now, in the model first
and then the kernel: `reply` judges the server's items (each there, none
twice), then the caller's side as it is at that moment; if the caller
cannot take the capabilities, nothing moves, the caller is let go with the
error as its answer, the Reply object is free, and the server is told
`Answered::WithoutCapabilities` (ABI: result word `ANSWERED_WITHOUT_CAPS`,
a success). The server's own failures stay refusals with the caller held.
Model tests rewritten for the rule (four places asserted the old one); the
directed test asserts for every change to a caller's slots that the server
is not refused, its Reply object is free, its capability stayed and it can
receive again; one written-out lockstep test for "not accepted", "more
than the slots named" and the server's own two mistakes. Four planted
faults (the old rule back; either check of the caller's side dropped; the
caller told all went well), four found.

Not covered: an answer where the server names an item twice *and* the
caller's slots are bad is refused to the server (its mistake is judged
first); the order is in the code and in no test.

Review of b2e90e9: C-K4-1 closed. The reviewer went through what the
transfer can still refuse once the caller's side has passed, and every one
is the server's or the object's. One of them is pinned by a written case
at its request: answering with the capability to the boot memory (C-L1) is
refused to the server, with the caller still held, although the rule looks
at where the caller's CNode came from.

## Step K5, design and the model's changes (2026-12-21)

Design: columen-core.md §4c, reviewed before any code. No High.

| id | rank | what | state |
|---|---|---|---|
| C-K5-1 | Medium | a destroyed address space needs an entry and a hold even with no mapping and no table: translations and table pointers are tagged with its identifier, which must not go to a new space while a record is unanswered; a core that runs nothing may still have its root loaded; a destroyed DMA domain's device table entry must be cleared and invalidated | **in the design**; the model already names and holds them; the idle root and the device table entry are on the architecture layer's list |
| C-K5-2 | Medium | writing the record during the call: no refusal may follow a removal; a core with a record makes no other call | **in the design** as a mark set by the first entry and an assertion at `run`; planted fault owed at K5a |
| C-K5-3 | Low | the most one step adds to a record must be counted by running, with a fault that overflows | **in the design**; owed at K5a |

**The model changed first** (`model/src/joined.rs`), because the kernel cannot
run a call on a copy and choose how much of it to do:

1. A call whose record would be full stops after the step that fills it (the
   model had "as many steps as stay within the bound").
2. What counts is everything a record names: mappings, tables taken out,
   address spaces and DMA domains (the model bounded mappings only, and had
   lists of tables and spaces as long as there are objects). Full at 2, room
   for 4 in the model's small worlds.
3. Mine, found on the way: a lower table cut loose and then removed was added
   to the record of the core that had taken the upper table out, which is one
   core writing another's record, against kernel spec §5.5 rule 6 and not
   something the kernel's bounded record could take. The call that removes it
   now names it in its own record and waits; a core that answers a record
   forgets every pointer to a table it names and everything loaded through
   it. (The first version forgot only by address space, and the enumeration
   with two levels found a core remembering a freed table.)

All of the joined model's tests pass again, with two rewritten for (3) and
one new for (2), which fails when tables and spaces are not counted. One
assumption is now leaned on and stated: a core answers all the records that
wait for it in one step, so two records about one table cannot be answered
apart.

Review of the model's changes (2cc9b05): nothing above Low; naming a
cut-loose table in the remover's own record accepted.

- **C-K5-4 (Low; fixed in the model).** That change leaned on a core
  answering all its records in one step. What soundness needs is that
  answers come in the order of posting: the record of an upper table is
  always older than the record of a table cut loose beneath it, and a walk
  cache may lead from the upper into the lower. Now a rule
  (`JoinRules::answer_in_order`) with an invariant on every state
  (`AnswerOrder`: no party has answered a record while an older one still
  waits for it), and a second half the review's wording did not have: the
  *owner* of the newer record is never asked to answer it, so nothing in a
  state shows it retiring its record, and freeing the lower table, while it
  still owes an answer for the upper. So a core retires its own record only
  when it has answered every other (`Resume` is not enabled before). Three
  tests that resumed without serving were changed to serve first. Control:
  with the rule off a party answers only the newest record, and a written
  sequence of three cores breaks the invariant. (The two-core enumeration
  cannot: with two cores the only party that answers early is the owner.)
  Kernel spec §5.5 rule 6 says it for the architecture layer and the IOMMU's
  command queue.


## Step K5a: records, holds and `Busy` in the kernel (2026-12-21)

Code: `core/src/cores.rs` (new), and the places where something is taken
away in `kernel.rs`, `frames.rs`, `tables.rs`. Design: columen-core.md §4c,
with what building changed under "As built". The lockstep harness
(`lockstep/tests/lockstep.rs`, "the kernel on several cores") runs the kernel
as three cores beside `Joined` and is itself the hardware: a translation
buffer of two entries and one remembered table pointer for each core and for
the IOMMU, loaded by walking the entries in the kernel's memory from the top
table of the address space, and dropped only by what the kernel tells the
hardware trait. After every step it compares, position by position, the
buffers and pointers with the model's; each core's record entry by entry
(which object, as what, told to the hardware or not), its waiting bits and
the IOMMU's; held or not for every object; and everything the one-core
lockstep compares.

**More changes to the model, made before the kernel code** (the kernel cannot
do what the model did):

1. A table that goes takes no mapping out of the capabilities. The model
   named the mappings of a deleted lower table in that step: up to 512 for a
   table of the last level, which no step of the kernel can list. A mapping
   is named when its capability loses it.
2. The record is written a step at a time, as the kernel writes it: what the
   call has named in its earlier steps counts like a record some party has
   yet to answer when a later step asks whether a stale mapping or a
   cut-loose table must be named.
3. A record says for each mapping whether it was live when removed. A party
   that answers forgets live mappings and whole address spaces, which is
   what the kernel can tell hardware; nothing for a mapping that led nowhere
   or for a table named alone.

**Found by the lockstep run.** All four were differences between the model
and the kernel at some step of the random run; each has a written-out test
now.

| id | rank | what | state |
|---|---|---|---|
| C-K5a-1 | **High** (model and kernel) | A table of a DMA domain, cut loose when the domain was destroyed, was then deleted by another core. Its record named the table alone and so did not ask the IOMMU; the cores answered, the record was retired and the table freed while the IOMMU, which had not yet answered the domain's destruction, still remembered a pointer to it. The model's own invariant (`FreedTable`) said so; no enumeration of the model had reached it (it needs a device's touch, a domain destroyed and a table deleted by two cores, in that order). | **fixed in both**: a record that names a cut-loose table waits for the IOMMU if a record that cut it loose still does. Test `a_table_under_the_iommus_pointer_waits_for_the_iommu`; kernel spec §5.5 |
| C-K5a-2 | Medium (model) | The model named an address space only in the step in which its object went. A space already held by an older record (a table had left it) does not go with its last capability, so its destroyer named nothing, while a core that had answered the older record could have loaded translations of it since. The kernel named it. | **fixed in the model**: named by the call that takes its last capability. Test `a_space_destroyed_while_held_is_named_by_its_destroyer` |
| C-K5a-3 | Low (model) | `MakeDomain` from memory taken up only by held objects was `NoMemory` in the model and `Busy` in the kernel. It takes memory as `Retype` does. | **fixed in the model**; spec §5.5 rule 4 and the ABI's text for `Busy` say so |
| C-K5a-4 | Low (model) | For a budget over 64 the model followed 64 steps one by one and took the rest of the call as one step, running past the step that fills the record, where the kernel stops. | **fixed in the model**: followed step by step up to 4096; a larger call that has not ended by then is `Internal` |
| C-K5a-5 | Low (model) | Two loads of one entry were two translations in the model when a table above had been taken out between them (the translation carries the tables above it). To hardware they are one entry. | **fixed in the model**: `load` compares without the tables above and keeps the one held |
| C-K5a-6 | Medium (review of K5a) | `iommu_answered()` took no argument and answered every record that waited for the IOMMU. An IOMMU's completion says only that the commands queued before a wait descriptor have run; a record posted since has commands behind it, and its frames would be let go while the IOMMU still translated to them. | **fixed in both**: a record that waits for the IOMMU ends what it queued with `device_wait(serial)`; `iommu_answered(serial)` answers records up to that serial. A report of a serial newer than any wait request given to the IOMMU is a fault and answers nothing (the reviewer's follow-up; the same test). At the architecture layer: ATS stays off as a boot check, since a wait descriptor does not cover a device's own translation cache (C-K2c2-1). Model step `IommuServeTo`, in the enumeration (oldest first) and the random run; with the order rule off a report of the newer record alone is `AnswerOrder`. Tests `the_iommu_answers_up_to_the_record_it_reports` (model), `the_iommus_report_answers_no_record_newer_than_it_names` (lockstep); kernel spec §5.5 rule 6 |
| C-K5a-7 | Low (review of K5a) | The harness loaded only the first page of a frame, so a forget that covered less than the whole mapping would not have been seen. | **fixed**: it loads the last page; planted faults with the size forced to one page (below) |
| C-K5a-8 | Low (review of K5a) | That a core answering a record reads nothing but the entry rests on the order of answers, and nothing said so or tried it with the space destroyed in between. | **closed**: comment in `forget_all`, columen-core.md §4c, test `a_space_destroyed_before_a_core_answers_changes_nothing_in_the_answer` |

**What the harness had to learn** (limits of the comparison, not faults): the
model tells mappings apart by the capability they were made through, the
kernel and hardware by address. So the harness maps one capability at the
same place of one table with one access every time, and never gives two
capabilities the same place. A table with no capability that a record holds
is compared only as memory that stays.

**Planted faults** (`/tmp/k1m/cores.py`, 48 in the new code, five of them after the review: the IOMMU answer ignoring the serial or taking only an equal one, no wait descriptor, the size of a forget forced to one page for a core and for the IOMMU): 46 found. One
was found only after a test was written for it: a mapping whose table was cut
loose long before, removed while the record of its address space's
destruction is unanswered (the random run never took a table out, let
everyone answer, and then destroyed the space with the mapping still
recorded; test `a_mapping_of_a_destroyed_space_is_named_though_its_table_left_before`).
Two change nothing a test can see: `release_member` keeping a held member
(below), and a second check of the hold count where a destruction's member
is already known to have none. Also written out: a core with a record makes
no call and a refusal after a removal stops the kernel (C-K5-2); boot refuses
per-core memory that overlaps the untyped memory, device memory, the root
CNode or a header (`cores::tests`, the review's condition on question 4).
The most one step added to a record is checked after every step (C-K5-3).

**Owed at K5b**: the fault "a record with one place less must overflow"
(C-K5-3): without messages on cores the most a step adds is 2 and the
largest record is 3 of 4. `release_member` keeping a held member is not
reached until a thread can be held.

## Step K5b: what a core runs (2026-12-21)

`core/src/cores.rs`: what each core runs and whose registers it has loaded,
in its block; `dispatch`, `yield_core`, `save_registers`; the entry and exit
checks of `run`; threads named in records and held; `serve` stops a thread
and lets go of registers. Design: columen-core.md §4c, "As built (K5b)".
The lockstep harness runs the world of waiting threads on three cores beside
the joined model (`three_cores_run_threads_alike_in_both`): after every step
what each core runs, the top table it walks from, the registers it has and
the threads each record names are the model's; the harness as hardware
refuses registers loaded on two cores or saved into the wrong thread.

| id | rank | what | state |
|---|---|---|---|
| C-K5b-1 | **High** (model; the kernel was written with the check) | `let_go` released an object with no capability and no hold left, also when it was still part of a destruction made in steps: a thread destroyed in steps, folded into another destruction (so with no capability), named because a core still had its registers, and its record retired before the destruction reached it. The destruction then came to a member that was gone (`Internal` in the model; in a kernel written the same way, a freed header on a list). Not reached by the model's own tests: no core there holds a thread that is destroyed in steps (TRUSTED.md said so). Found by the lockstep random run, world 89 of the first 166. | **fixed in the model** (`tree.rs`: not while `dying`; it goes at its turn, `release_member`). Test `a_thread_named_while_part_of_a_destruction_goes_when_its_turn_comes`; kernel spec §5.5 |
| C-K5b-2 | Low (harness) | Two generators picked an object in the order of a hash map, so a world did not run the same way twice and `COLUMEN_WORLD` could not replay a failure of the device or thread worlds. | **fixed**: by the model's object order |
| C-K5b-3 | note | A call that takes nothing away could wait: by the first rule every call of another core named a thread that can no longer run where a core still runs it, until that core had answered. | **superseded by C-K5b-4** |
| C-K5b-4 | Medium (review) | Naming by state made every successful call of every core post a record, interrupt all cores and wait for as long as one core had not answered: that core's answer time became every other core's call latency. | **fixed**: a core that a record it has yet to answer already tells to stop the thread is told nothing again (model `naming`, kernel `told_to_stop` in `stop_others` and `note_thread`); a call waits only for what it stopped. Tests in `a_thread_stopped_from_another_core_makes_no_call_of_its_own` (a third core's `Retype` and its delete of the thread's last capability are done at once; a core that answered and runs the thread again is told again) |
| C-K5b-5 | Low (hardware layer) | `Ran::Stopped` must leave the thread so that the trap is made again when it next runs; no result is ever returned for a call that did not run. A switch of threads flushes unless address spaces are tagged, and a tag is not reused while a record names its space. | **noted** in columen-core.md §4c for the hardware layer |
| C-K5-3 | (owed from K5a) | The most a step names. | **closed as far as it can be**: the joined model's `Call`/`Recv` carry three capabilities; test `a_message_names_three_mappings_in_one_step_and_no_step_names_more` reaches three, the count after every step forbids more. "One place less must overflow" cannot happen with a record full at two (columen-core.md §4c) |

**Written out**: a thread stopped from another core makes no call of its own
(C41-1); a thread destroyed while another core runs it stays until that core
has stopped, and its registers are dropped, not saved; C-K5b-1; a thread that
waits leaves its core with no record and starts again where its registers
are, or elsewhere once saved; a core stops a thread whose top table was
taken out, at its answer or at its next entry.

**Planted faults** (`/tmp/k1m/run5b.py`): 44 with the four against C-K5b-4, 43 found. Four escaped the first run and have written-out
cases now: the thread named where a destruction takes it in and where
its own destruction ends, when the whole of it happens in one call
(the naming after the call had hidden both when the calls were small);
a new top table installed before the core enters; a core given another
thread saving the registers it has. The one not found is equivalent:
`serve` also asks whether the record names the loaded top table, and a
top table is never taken out without its space being named.

## Hardware layer: review of the design (2026-12-21)

Design `docs/spec/columen-hal.md`, reviewed before any code (report in project
files, `reviews/columen/2026-12-21-hal-design-review.md`). The table of findings
and where each went is §13 of the design. Open until built: C-H-2, C-H-3,
C-H-4, C-H-5.

**C-H-1 (High) built, step H0 (first part).** A top table of an address space
gets the kernel's half when it goes in (`Boot.kernel_half`, 256 words copied by
the core) and keeps it until it goes in somewhere below a top, which is `Busy`
while a record names it; nothing clears it in a removing call or at `let_go`.
Model: `Obj.kernel_half`, joined invariant `NoKernelHalf`. Lockstep: the flag
and all 256 entries compared after every step, the entries of every loaded
root checked; test `a_top_table_keeps_the_kernels_half_until_it_goes_in_elsewhere`.
Planted faults (`/tmp/k1m/runh0.py`): 5, all found. **Closed by the review**
(e9b7c3f), with three things taken: the copy is skipped for a table that kept
its half only because the template never changes (said beside it); the kernel
binary must refuse to boot without core blocks (design §11, a gate check when
the binary exists); the entries against the template are checked in lockstep.

**Device memory as a list (H0, second part).** `Boot.devices` is a slice of
ranges, one untyped object each; boot refuses overlap with another range or
with ordinary memory and a shared header, and a kernel half inside any of
them. Model `State::with_devices`. The lockstep worlds have a root CNode of
seven slots, so a second range fits only in a world of its own: test
`two_ranges_of_device_memory_are_two_objects`; the random runs still have
one range. Unit tests `boot_takes_device_memory_only_as_whole_regions_that_are_apart`,
`boot_refuses_a_kernel_half_that_a_user_could_reach`. Planted faults
(`/tmp/k1m/rund.py`): 6, 5 found; the sixth (the check that a root slot is
empty before a boot capability goes in) cannot be reached while the indexes
differ, and stays as a guard.

**Cores that answer first (H0, third part).** The lockstep harness can make
every core answer the records that wait for it before each call, dispatch,
yield and saving of registers, which is what taking the kernel's lock will do
(design §6). Test `three_cores_that_answer_first_run_threads_alike_in_both`;
it asserts that no call is then ever stopped at entry, and the older run
asserts that some are.

**Review of the second and third parts** (efeb921, fb26adc): nothing above Low.
Open:

- **C-H0-1 (Low), built.** Boot did not refuse every overlap among the things
  it is told of, and knew nothing of the kernel's other memory. Now `Boot.owned`
  lists the ranges the kernel owns besides (image, stacks, its own tables, the
  IOMMU's tables, what the loader left), and boot refuses any two of all the
  named things that overlap: ordinary memory, each device range, each header,
  the root CNode, the cores' blocks, the words of the kernel's half, each owned
  range. `Fenced` (core `mem.rs`) is memory that refuses every load, store and
  zeroing that touches an owned range; the kernel binary runs on it. Tests
  `boot_refuses_memory_of_the_kernels_that_is_anything_else_too`,
  `fenced_memory_refuses_every_word_of_an_owned_range`. Planted faults
  (`/tmp/k1m/runown.py`): 9, all found.
- **C-H0-2 (Low), built.** Every other device world of
  `three_cores_remove_wait_and_answer_alike_in_both` has two device ranges (the
  address space moves into the third CNode to make room in the root). The two
  cross-range cases, a frame made from one range and one range starting again
  while a record holds the other, are rare in the gate's short run (0 and 1 in
  166 worlds), so that run only counts them and asserts them in a long run
  (12 million steps: 31 and 16). They are certain in the written test
  `a_held_range_of_device_memory_does_not_hold_another`, both ways round.

**The trap page (H0, last part), built.** Design note `docs/spec/columen-hal.md`
§5a, reviewed before code: nothing High. C-TP-1 (Medium: the whole trap
instruction must lie in the page; `Map` is refused on overlap, not on equal
addresses; no 32-bit entry), C-TP-2 (Low: every `0F 05` in the page is an entry,
so the page holds only stubs and its build checks that), and registering needs
the owner's right on the space. Built as the note's "As built" says: model
(`set_trap_page`, `JoinStep::Trap`), kernel (`set_trap_page`, the check in
`map`, `judge_trap`), lockstep. Planted faults (`/tmp/k1m/runtrap.py`): 34
(22 kernel, 12 model), 33 found, one equivalent. Three of them first escaped or
were found only from the other side, and each has its own assertion now: a
frame mapped to be run in another address space (kernel), a frame capability
without the read right, a device frame (model: only the error differs). Left
for the entry stubs (H3), with their own planted fault: the 32-bit entry and
`SYSENTER`/`INT`; left for the build of the stubs: C-TP-2.

Found while building: the kernel's `map` must make the trap-page check after
"no table there" and "entry taken", or the harness's place for "no such table"
could be answered differently by model and kernel; and a model with no
addresses cannot refuse a mapping over the page, so the lockstep harness asks
the kernel for the page's address on purpose and expects the refusal.

**Step H1, part 1 (the hardware layer on the host), built.** `columen/hal`:
firmware table readers, the memory map, the AMD IOMMU's values; the x86-64
register assignment in the ABI crate. As built: `docs/spec/columen-hal.md`
§10a. 20 new tests; planted faults (`/tmp/k1m/runhal.py`) 29, all found. The
gate has a tenth check, the core's memory rules applied to the new crate
outside its tests.

- **C-H1-1 (mine, open; before H2).** `Boot` names one range of untyped memory;
  a machine's free memory is many blocks. `Boot.untyped` becomes a list like
  `Boot.devices`, model and lockstep with it.
- **Open, before `load_registers` can be written:** the thread object has no
  room for its registers (2 KiB; the extended state alone can be 2.7 KiB).
- **To check at the first boot (H2):** the ACPI and IVRS layouts in `acpi.rs`
  against real tables. They were written without the specifications at hand.

**Step H1, part 2, built.** Review of part 1 (14dd9e9): nothing High.

- **C-H1-2 (Medium), built.** A PCI function no IOMMU stands before, or one
  behind an IOMMU the firmware left out of its table, writes to memory
  whatever the device table says. `acpi.rs` reads the IVHD device entries
  into covered ranges and aliases; `every_function_is_behind_an_iommu` walks
  configuration space and refuses the machine (`Uncovered`, `HiddenIommu`).
  Owed at H2: IOMMUs up before anything else, the loader clears bus-master
  enable before leaving boot services, a boot test line for both.
- **C-H1-3 (Low), built.** Two tables with one signature, or a listed table
  that cannot be read, is an error. Owed at H4: processors are started one by
  one by number, never "all but me".
- **C-H1-4 (Low), built.** `Region` carries the firmware's type and
  attributes; free is type 7, write-back, not special purpose, decided and
  tested in `memory.rs`. `Free::keep_out` for the IVRS's unity and exclusion
  ranges.
- **Built with it:** the thread object is two pages with fixed places for its
  registers; `Hardware` methods are given the kernel's memory; `x86_64.rs`
  (`Cpu`, `TopTable`, `Machine`) and three machines under every lockstep world
  with cores. As built: `docs/spec/columen-hal.md` §10b.
- **Mine, open, H5:** DMA domains have no numbers. The machine stops if it is
  asked to forget for a device while any entry translates; none can yet.
- **Mine, closed in the step below:** C-H1-1 (`Boot` with a list of untyped
  ranges).

## Between H1 and H2: memory in several ranges, and the review's notes on part 2 (2026-12-21)

- **C-H1-1 (mine, closed).** `Boot.more: &[MoreMemory]` names every range of
  memory after the first: one untyped object each, like the first, its
  capability at `Boot::memory_index_of(n)` (the slots after the first's, below
  the SchedControl's). Boot refuses a size out of range, a base that is no
  multiple of the size, more ranges than there are slots, and any range or
  header that is anything else named at boot (the one pairwise loop). The
  model has `State::with_memory` and `memory_untyped_slot_of`. Lockstep: a
  second range at the end of the array; every third world of the plain random
  run has it; written tests `two_ranges_of_memory_are_two_objects` and
  `a_held_range_of_memory_does_not_hold_another` (three cores: a frame of the
  second range that a record names makes that range answer `Busy`, the first
  goes on). Planted faults: 18, all found (a nineteenth showed a branch that
  could not matter, which was removed: a slot a device's range has taken is
  found full by the placing itself).
- **Review of part 2, taken in:** no user entry the kernel can make is global
  (a test in `core/src/pte.rs`, so forgetting by address stays enough); a
  thread's register area reads zero at its format word unless a save wrote it
  (asserted beneath every lockstep world with cores); an interrupt asked for
  the asking core itself stops the machine (`Broken::WrongCore`).
- **Open, H2:** one XSAVE mask for all cores, checked on each as it comes up;
  `translating` tied to the bind call when DMA domains get numbers (H5).

## Step H2: first boot on one core (2026-12-21)

As built: `docs/spec/columen-hal.md` §10d. Unsafe code: `columen/TRUSTED.md`,
"Unsafe code". Reviewed 2026-12-21 (no High); the review's findings and what was
done are at the end of this section. The review numbered its findings C-H2-5 to
C-H2-8, which meets two of mine below: mine are C-H2-4 and "a fault resets the
machine", the review's keep their numbers.

- **Built.** Seven modules in `columen-hal` (`features`, `uart`, `paging`, `elf`,
  `handover`, `ram`, and three functions in `memory`), the crates
  `columen-kernel` (the boot, safe, host-tested) and `columen-arch-x86_64` (the
  primitives), and the two images in `columen/image/`. A smoke build boots
  under QEMU 8.2 with OVMF on three processors and 768 MiB to "boot ok":
  `sh scripts/columen-smoke.sh`, 16 checks; with `COLUMEN_SMOKE_CPU=qemu64` it
  fails as it must (the loader stops and names what the processor lacks).
- **The review's three answers on memory, taken in.** The kernel's device
  registers (local APIC, IOAPICs, IOMMU registers, ECAM ranges) are in
  `Boot.owned` and out of free memory; at most 64 blocks, what fits in none is
  counted and said, and more than a hundredth lost stops the boot; the boot
  information for the root task is H3's, with the list the review gave.
- **C-H2-1 (mine, closed): the `uefi` crate brings an MPL-2.0 crate.** The
  design chose `uefi` after checking its own licence. The licence audit, run
  when the loader was first built, failed on `ucs2` beneath it. The loader now
  uses only the table layouts of `uefi-raw` and makes its six firmware calls
  itself. Lesson: audit the whole tree of a dependency before a design names
  it, not the crate's own licence line.
- **C-H2-2 (mine, closed): the lint check could not see a crate that left the
  lints out.** The gate looked for a crate that overrides the workspace's
  safety lints, and would have passed a crate that simply did not take them.
  It now requires `[lints] workspace = true` of every crate but the three
  with unsafe code, and of those the three lints that hold each unsafe block
  to one thing with its reason.
- **C-H2-3 (mine, open, for the review): the loader's tables are the
  kernel's.** The kernel runs for good on page tables the loader built (with
  the hal's builder), and checks of them only what the hand-over says. A
  kernel that rebuilt its own tables from free memory, as the design had it,
  would trust the loader for one jump only. Kept as built because it is one
  builder instead of two and the loader is in the trusted base either way
  (it placed the kernel's image); to be decided with the review.
- **C-H2-4 (mine, open, H3): the direct map covers device registers as
  ordinary cached memory**, and the boot stack has no guard page. Nothing
  touches a register yet. Both must be gone before the first one is touched.
- **(mine, open, H3, no number): a fault resets the machine.** There is no IDT;
  the kernel runs on the firmware's GDT. The smoke run ends a reset as a
  failed run (`-no-reboot`).
- **Planted faults: 80, 77 found** (`/tmp/k1m/runh2.py` in the session that
  built it). First pass 67 of 81; the escapes led to: a test that no entry at
  any level of the kernel's tables has the user bit (two faults had hidden
  behind the walk, which reports "user" only when every level says so); a
  hand-over with only one of the two seeds set though unseeded; each word of
  both sources of the key changed alone (a key made without the processor's
  second number had passed); the kernel's half found word for word in the
  template page; a machine whose firmware names an IOMMU, a range of
  configuration space and a range asked for a device, all inside memory the
  map calls free; and two checks of the source, for the half and the owned
  list, which no boot can show to be missing. One fault showed a condition
  that could not matter (the top bit of the highest CPUID leaf compared after
  the leaf itself), which was removed. Not found, and why: a 4 KiB page asked
  for under a 1 GiB page (no caller can ask: the image's range and the direct
  map share no entry of the top table); the search for the free range that
  holds an address stepping one range early (ranges that touch are one range);
  an unaligned address in `Ram` (the address type has none).
- **Vaahana.** Not run there yet. The ordinary build needs x2APIC, the TSC
  deadline timer, `XSAVES` and an invariant TSC, which QEMU without hardware
  virtualisation lacks; whether Vaahana's x86 machine has them is not known.
  With hardware virtualisation on an AMD host they come from the processor.
- **Run on Vaahana (2026-12-21).** The ordinary build boots on the Ubuntu
  machine (Ryzen 9 9900X) under Vaahana with KVM to "boot ok", no feature
  missing; under QEMU with KVM it needs `-cpu host,+invtsc`.
- **Review C-H2-5 (Medium, closed): the direct map covered device registers as
  cached memory.** A cached alias of a device's registers lets the processor
  read them by guessing, and beside an uncached user mapping of the same page
  is a conflict of memory types that neither maker defines. Now the direct map
  covers what the map calls memory and nothing else, in 1 GiB, 2 MiB and 4 KiB
  pages (`Free::mapped`, `paging::map_direct(base, end)`); the lower half for
  the hand-over likewise. This closes the first half of my C-H2-4. Open with
  it: firmware that keeps ACPI's tables in reserved memory is refused.
- **Review C-H2-6 (Low, (b) closed, (a) open for H5).** The page the kernel's
  half is copied from is read-only through the kernel's memory once written
  (`Ram::seal`). Owed at H5: what the kernel takes from free memory later (the
  IOMMU's tables) must be kept from `Ram` too.
- **Review C-H2-7 (Low, closed): the kernel looks at the loader's tables.**
  `paging::check_half`, called before the lower half goes: no user bit at any
  level, every page global, none written and run, the direct map never run,
  at its own place and only over memory, nothing mapped elsewhere. A failure
  is `Stopped::Tables` before any store. This is the answer to my C-H2-3: the
  loader's tables stay, checked.
- **Review C-H2-8 (Low, closed): nothing between the map and the leaving.**
  The loader's `leave` reads the map and leaves, up to three times, and asks
  the firmware nothing else between or after; the rule is in the ledger row.
- **Review, smoke build and keys (closed).** A smoke image says "SMOKE IMAGE"
  first, has its own loader name, and the image script refuses the words in an
  ordinary image. The key takes `RDSEED` before `RDRAND`, passes over all ones,
  all zeros and a repeat, mixes the time of three steps, and the serial line
  names the sources.
- **Review: the gate's new checks, positive controls (done).** On a copy with
  five violations planted the three checks fail and name each.
- **Planted faults for this round: 30, 29 found.** Escapes that led to tests:
  a large page with a well-aligned address where the image's pages are; a
  generator whose first number is all ones or all zeros; a processor with the
  entropy source and no generator. One condition could not matter (the
  alignment of a page's address, which the place check or the level check
  already decides) and was removed. Not found: the bound on tables looked
  into, which no tables can reach (shared tables fail the place check at
  their first page).

## Step H3, design (2026-12-22)

Design note: `docs/spec/columen-hal.md` §5b. Reviewed before code: one High.

- **C-H3-1 (High, in the design; to be shown closed by code and test line 9 at
  step (a)).** The debug exception needs a stack of its own: a user's trap flag
  makes the single-step trap arrive at the first instruction of the `SYSCALL`
  entry, in ring 0 on the user's stack pointer. The note had no debug stack.
- **C-H3-2 (Medium, in the design).** The root task's seed shares no input with
  the kernel's key. As built in H2 the key already uses only its own half of
  the firmware's bytes; the test that says so comes with the boot information.
- **C-H3-3 (Low, in the design).** Entries that can come from kernel mode decide
  `swapgs` by the GS base, and the final `IRET` has an exception-table entry.
- **C-H3-4 (Low, in the design).** No line per fault outside smoke and test
  images.

## Step H3 (a): the kernel's stacks and the processor's tables (2026-12-22)

As built: `docs/spec/columen-hal.md` §10e. Reviewed on 57108df: no High. The
review's answers: a step-only debug status is enough for the hazard, and at step
(c) a kernel-mode step whose address is not the first instruction of the
`SYSCALL` stub stops as a kernel bug instead of being stepped over; a user's
`INT1` becomes a fault message at (c); the reset of DR6 is right; the writable
direct-map addresses of the tables are acceptable while `Ram` cannot reach them
(ledger row; the interrupt table's frame read-only there once the direct map has
4 KiB edges).

- **C-H3-1, first half.** The debug exception has its own stack in the table
  (`descriptors::stack_of`, host test; planted fault d3 found), every core has
  the stack mapped with unmapped pages around it, and the kernel takes a single
  step in kernel mode, clears the flag and goes on (`columen_kernel::trap`, 4
  host tests; smoke check). The second half is test line 9 with a user's trap
  flag and `SYSCALL`, at step (c): until there is user mode nothing can show that
  the stack is needed.
- **C-H3-4.** `trap` writes a line on the returning path only when told it is a
  smoke image; a host test compares the output with the empty string.
- **C-H3a-1 (mine, Medium, since H2, fixed).** `scripts/columen-image.sh` could
  build a loader that holds another kernel than the one it had looked at: Cargo
  gives back an earlier build of the kernel with its earlier time, and the loader
  that takes it in as bytes is then not rebuilt. An ordinary loader built after a
  smoke build could have held the smoke kernel, which runs without four processor
  features. Found when the two new smoke builds booted the plain one. Fixed: the
  kernel is copied under a name of its build's own before the loader is built.
  The review found the check after it too weak (the smoke image's words tell a
  smoke kernel from an ordinary one and nothing more: an older ordinary kernel
  would pass). Now the loader's build script writes the SHA-256 of the bytes it
  took in into the loader, the script compares it with `sha256sum` of the kernel
  it built, and the loader says it on the serial port. Planted: the kernel
  changed after the loader was built is refused.
- **C-H3a-2 (mine, Low, closed at H4 part 4, §10t).** `columen_trap` takes up the serial port without
  regard to who was writing. Right with one core and interrupts off; at H4 a
  stopping core must take the port's lock or write nothing.
- **C-H3a-3 (mine, Low, open).** What the boot made (the kernel, the machine)
  stays on the loader's stack while the boot core runs on its own. The loader's
  stack stays mapped, so this is sound; it should move to the core's own memory
  when cores get theirs (H4).

Planted faults: 63 in `descriptors.rs`, `paging.rs`, `own.rs`, `trap.rs` and the
boot, all found. Four escaped the first run and each got a test: the stacks'
places written out (a missing gap below the call stack was hidden by the unused
pages of the core before), a read-only page of the kernel's own that could be
run, a large page in the kernel's own region, and a step that also lost the
interrupt flag. Three more against the smoke boots, all found (§10e).

## Step H3 (b): the floating-point and vector registers (2026-12-22)

As built: `docs/spec/columen-hal.md` §10f. Not yet reviewed. The review's list for
this step (C-H-2) and where each item is:

- *The flags mask.* `registers::clean` keeps seven flags and sets two; a test goes
  over each of the 64 bits.
- *Constant selectors.* A thread's saved registers have no selector; the exit
  path loads the kernel's constants (step (c)).
- *FS and GS base canonical.* Stricter: below `1 << 47`, like the two pointers.
- *The kernel-formatted area.* `extended::State::first` is the only source of a
  saved area that the processor did not write itself; there is no call that takes
  one from a user.
- *XCR0 read back, the CPUID size at most 4 KiB.* `extended::apply`; the boot
  stops otherwise (`Stopped::Extended`).
- *The `XRSTORS` entry with the reload of the first state.* One address
  (`columen_restore_at`), compared in `columen_kernel::trap`; the reload is
  `Machine::load_registers`. The two planted faults asked for: "recovery without
  the reload" (m1) and "a second address accepted" (t15, t16), both found.

Mine:
- **C-H3b-1 (Medium, open until (c)/(d)).** `Machine::refused()` names the thread
  whose saved state the processor refused, and nobody asks it yet: the path that
  stops that thread with a fault and tells the core it holds nobody's registers
  does not exist before threads run. Until then a refused state would leave the
  thread running on the first state. No thread runs yet.
- **C-H3b-2 (Low, open).** `Thread.WriteRegisters` and `ReadRegisters` are in the
  ABI's table and the kernel proper has no method behind them. The checked
  function exists; the calls come after the root task.
- **C-H3b-3 (Low, by design).** A smoke build never uses the compacted form, even
  on a processor that has it, so that one image has one instruction at the
  recoverable address. The compacted form (`XSAVES`, `XRSTORS`) runs only in the
  kernel proper and in the test image, on a machine with every feature.

Planted faults: 47 in `extended.rs`, `registers.rs`, the machine, the trap
judgement and the boot, all found; one escaped first (the user half's end taken
as `1 << 48`: the tests used the constant itself) and got its literal.

Review of (b) (86b445b, 2026-12-22): no High. Taken in with step (c): the
standard form cannot be built outside a smoke image and the image script looks at
the restore instruction; the recovery needs the kernel's code segment, vector 13
and the exact address; a program's own bases are never passed through `clean`
(`registers::taken` checks nothing, `leave` refuses only what the processor would
fault on); the test line with a base of GS in the kernel's half. The first state's
own load is the same instruction and so the same address: a refusal there is not
gone on from by the machine (`Broken::NoFirstState`, sticky), which is the stop
the review asked for one level up. Owed with (d): "leaving with a refusal not
taken up stops", with its planted fault. Run on the Ryzen 9 9900X under KVM and
Vaahana: mask 0xe7, 2432 bytes, compacted form, the spoiled area refused and
gone on from.

## Step H3 (c): the ways in and the way out (2026-12-22)

As built: `docs/spec/columen-hal.md` §10g. Not yet reviewed. It departs from the
reviewed note in one point the review should look at first: **no entry but the
one of `SYSCALL` touches GS, and that one exchanges it back before it joins the
others**, where the note (C-H3-3) had entries decide by reading the base. The
argument is in §10g; what it rests on is that no code of the kernel reads through
GS, which the image's disassembly can be searched for.

Mine:
- **C-H3c-1 (High as designed, fixed before it ran).** The note's `FMASK` cleared
  interrupts, direction, trap and alignment check. A program can set the
  nested-task flag with `POPF`; `SYSCALL` would keep it, and the kernel's `IRETQ`
  faults with it set: a kernel fault at will. `FMASK` clears it too; the test
  image's program makes such a call (`call-with-nested-task-flag`), and the
  planted fault (the flag left out of the mask) fails the host test and stops
  the smoke boot.
- **C-H3c-2 (Medium, fixed).** `SYSCALL` in the last two bytes of the user's half
  saves a return address that is not canonical, and `IRETQ` to it faults in the
  kernel. `registers::leave` refuses an instruction pointer at or above
  `1 << 47`; the caller makes it the thread's fault. The same for a base that is
  not canonical, which no saved base can be.
- **C-H3c-3 (Low, fixed).** The firmware's local descriptor table register was
  left as found. `load_tables` loads none.
- **C-H3c-4 (Low, open until (d)).** The first program is mapped by the test
  image's own stores into the lower half, not through the kernel's calls. It
  shows the entry code and the judgement; it shows nothing about address spaces.
  It goes when the root task is there.
- **C-H3c-5 (Low, open).** The frame check adds up what a function takes from
  the stack pointer in its disassembly. It bounds a frame, not a chain of calls;
  the measured depth (1056 bytes at the last call of the test image) is one path.
- **C-H3c-6 (Low, open, H4).** The context an entry works on is found through a
  word at the top of the core's call stack, written once by the image. For more
  cores each gets its own; the boot state on the loader's stack (C-H3a-3) is the
  same matter.

Planted faults: 67 in `syscall.rs`, `registers.rs`, the trap judgement, the boot
and the stacks, all found by the host tests after three tests were added (a step
at the call entry under a code segment that is nobody's; the test image's eight
pages counted by what is left for everybody else; the two kept words of a call
stack as written-out addresses). Six more in the entry code and the registers'
values, looked for by the smoke boot on copies: the second `SWAPGS` left out
(double fault, found), the nested-task flag left out of `FMASK` (general
protection at the kernel's `IRETQ`, found), the core's addresses computed wrongly
(found), the gate of vector 0x80 opened to programs (found). **Two the emulator
does not show**: the trap flag left out of `FMASK` (QEMU's translator does not
step the kernel after `SYSCALL`; to be run under KVM), and `SYSENTER` given a
code segment (the emulated processor and the Ryzen both refuse the instruction
in 64-bit mode whatever the register holds; only an Intel processor would show
it). Both are found by the host tests of the values.

Review of (c) (306f09c, 2026-12-22): no High; the entry without GS was found
better than C-H3-3 (no handler reads GS, and no conditional `SWAPGS` to
speculate over). Taken in on the same day: the core computed from the stack
pointer is checked and an entry on a stack that is no core's stops (planted);
`FMASK` clears the resume flag too; `leave` tested with I/O privilege 3;
`Entered::kept` refuses any frame but the one at the top of the call stack, and
entries from a program that arrive on a stack of their own are moved there
first. `SYSENTER` with a code segment is recorded as **needing an Intel
processor to show, not as passed**.

- **C-H3c-7 (Medium, the review's, open for H4).** A `&mut` to the boot state
  for each core cannot carry over to several cores: two cores holding `&mut` to
  one kernel is undefined behaviour even under the lock. Shared kernel state is
  to be reached only through the ticket lock's guard, per-core blocks apart. To
  settle in the H4 note.
- **C-H3c-8 (Medium, mine, from the run on the real processor, fixed).** With
  the trap flag left out of `FMASK` on purpose, the Ryzen reported the step at
  the call entry and the kernel cleared the flag and went on: a wrong mask
  register passed every line. A step at a call entry now stops when the trap
  flag is still set in the flags it saved. With the right mask the Ryzen
  reports no step there at all (C-H3-1's case does not arise on Zen 5; the
  stack of its own and the rule stay). To run again on that machine.

Planted faults of the follow-up: 11 on the host (one equivalent: the start of
the own region subtracted without a check gives no core either way; one escaped
first, the trap flag confused with the interrupt flag, and got its case), all
others found; in the entry code, the move to the call stack left out (the
program's single step then finds no context and stops).


Second run on the Ryzen (76680f3, 2026-12-22): twelve lines ok under KVM and
under Vaahana, 46 of 46 in the smoke script; with the trap flag left out of
`FMASK` the kernel stops at the call entry (vector 1, exit 35). C-H3c-8 is
shown fixed on the machine that found it.

Review of 76680f3: **closed**. One ask, taken in: the test in that path is made
direct. The kernel reads `FMASK` back and compares it whole with the boot's
value before it goes on from a step at a call entry; the trap flag in the saved
flags stays as the second check (it is the right one on Intel too, where the
step is reported). The register is read only on that path. Planted: the
comparison left out, only the trap flag compared, a superset accepted, the
register read at every entry; all four found. A machine check stays on its own
stack with no copy and stops.

## Step H3 (d), part 1: the boot information's layout and the seed (2026-12-22)

As built: columen-hal.md §10h. Mine, found while building:

- **C-H3d-1 (Low, fixed before it ran).** The first reader of a device's
  identity word tested the wrong bits for "nothing else is set" (a missing pair
  of brackets), so an identity with undefined bits would have been read as a PCI
  function. The test of entries that cannot be has seven such words.
- **C-H3d-2 (note).** The rate of the time counter is not taken from CPUID leaf
  0x16 (nominal MHz): unknown is said instead. The design note named both leaves.
- A number from the processor is now checked against every earlier one, not
  only the one before (a test repeats each of the six pairs).

Planted faults: 27 (16 in the reader and writer of the layout, 8 in the seed, 3 in the rate), 25 found; two escaped first (one table more than a reader looks through; a table of a known kind with shorter entries read as that kind) and got their cases; two are equivalent (the writer's last comparison of its own count; a crystal rate of zero gives a rate of zero, which is none either way).

Review of part 1 (398935c): no High. The mask check and the separate seed are
closed. Answers taken into part 2: (a) the frame writer sits behind a token made
once, with the conditions of §10i and a gate rule that no trap path names it;
(b) registers are judged when written as well as at the exit; (c) no dispatch
entry for the root task's trap page; (d) the seed is in a frame of its own, not
sealed, mapped in the root task only, and no longer in the header; (e) a host
test in place of lockstep for now, with the six assertions the review named.

## Step H3 (d), part 2: the first cell (2026-12-22)

As built: columen-hal.md §10i. Mine, found while building:

- **C-H3d-3 (Medium, fixed).** The check of stack frames counted a frame taken
  in a loop as one page, so `boot`'s 46 KiB passed a limit of 8 KiB, and the
  loader's 64 KiB stack had under 3 KiB left; this step's larger result ran off
  it in the smoke boot (a silent reset: the guard held, nothing was
  overwritten). The script reads the loop now, refuses what it cannot read, and
  bounds the boot-only frames together at half the loader's stack (now
  256 KiB). Control: with the old 64 KiB the new check refuses the image.
  Open beside it: a fault before the kernel's own tables are loaded says
  nothing (reset); C-H3a-3 (boot state on the loader's stack) is the same area.
- **C-H3b-2 closed**: `WriteRegisters` and `ReadRegisters` exist in the core.
- `registers::leave` does not judge a stack pointer, by design (a program can
  load any); the test says so instead of expecting a refusal.
- The boot processor is assumed to be the first the firmware lists (part 3
  compares it with the processor's own number).

Planted faults: 44 (core methods, hand-over fields, the boot's list, the
builder's steps, rights and addresses, the reader over carried bytes), all
found; six escaped first and got assertions: a word of the boot information
skipped when its value is zero, the access of an image segment, the bound of
the carried file, the bytes of the cores' memory in the list, keeping the file
out of free memory, and the check that the file is mapped.

Review of part 2 (351bd36): no High. Taken in the same day:

- The judge of a thread's registers is where the words are stored
  (`Hardware::registers_ok`, asked by the core's `write_registers`), not in each
  caller.
- **C-H3d-4 (reviewer, closed).** A fault before the kernel's own tables reset
  the machine without a word. The image loads first tables of its own
  (`descriptors::Early`); the smoke run makes such a fault and reads the line.
- **C-H3d-5 (reviewer, partly open).** The stack check fails closed on what it
  cannot read, follows the call graph, refuses recursion, bounds the deepest
  path of each entry, and has three planted controls in every image build.
  Open: calls through pointers (text formatting) are bounded by an assumption
  of three nested levels, not by proof; no second source for frame sizes on a
  stable compiler. A kernel that formats no text on the trap path would close
  the first.
- Root task addresses stay fixed; they are all in the boot information.

Planted faults for these: 8 (judge left out of the core, judge that accepts
everything or short words, five in the early tables), all found.

Review of 90426c2: C-H3d-4 and C-H3d-5 closed. Owed before H4: no `core::fmt` on
any path from `columen_trap` or a handler with a stack of its own, and the
stack check refusing every call through a pointer reachable from them; the
assumption stands in `columen/TRUSTED.md` until then. No second source for
frame sizes is wanted.

## Step H3 (d), part 3a: entries from a program, on the host (2026-12-22)

As built: columen-hal.md §10j. Mine:

- **C-H3d-6 (note, for the review).** A record waits for every core the kernel
  has memory for, and until H4 only one runs. `call::entered` answers for the
  others with a hardware that does nothing (`NotStarted`). True while they have
  never loaded a table; it has to go when they start.
- **C-H3d-7 (open, design).** Where each method's arguments lie in the message
  words is not written anywhere. Three methods without arguments are read;
  the rest answer `Unsupported`.
- **C-H3b-1 closed**: `depart` refuses a thread whose saved state was refused
  until that is taken up (planted fault c12).

Planted faults: 21 in `call.rs` and the machine's registers, 20 found. Not
reachable yet: the answer of a call that was preempted (no method read so far
takes steps). First escape, closed: the registers read from the thread at a
first departure are the machine's afterwards.

Review of d0275bc (no High):

- **C-H3d-8 (Medium, reviewer; closed).** A core keeps a thread's registers
  until another thread runs there, so the thread's own area could be old when
  `read_registers` read it, and what `write_registers` wrote could be written
  over at the later save. Rule now: any read or write of the area first brings
  the registers home (`bring_home`). The core that makes the call saves them;
  from anywhere else the answer is `Busy` and nothing changes. Test
  `registers_a_core_still_holds_come_home_before_they_are_read_or_written`
  fails without the save.
- **C-H3d-6 closed.** A core block has a word that says the core has started.
  `start_core` alone sets it, once (`Corrupt` the second time), and a retired
  record leaves it. Every other entry of a core is `Corrupt` without it, and
  `serve_for_unstarted` is `Corrupt` with it; `NotStarted` is gone from the
  kernel crate. The first build marked a core at whatever it did first; the
  reviewer asked for the one named call, so a stray act on a core that never
  runs stops the machine instead of leaving records nobody answers. Mine,
  found by the lockstep run on the way: retiring a record cleared the word.
- C-H3d-7: the shape is agreed (a table in `columen-abi` that drives the
  decoder and is checked against §4.2; CNode methods as the model's `*_at`
  calls; every slot argument a `SlotAddr` resolved from the thread's root with
  the model's reach). Not built.
- `Yield` answering 0 stands until there is a scheduler.

Planted faults: 6 (no save; no `Busy`; a core that acts without having
started; a core that starts twice; an answer made for a started core; a retire
that clears the mark), all found.

After 0dcac46 the reviewer asked for one named call that starts a core instead of
a mark set by whatever a core does first (a stray act on a core that never runs
would have left records nobody answers): built as said above, 71fac2b, closed.

## Step H3 (d), part 3b: the first program runs (2026-12-22)

As built: columen-hal.md §10k. Mine:

- **C-H3c-4 closed.** The hand-mapped program and its 256 bytes of assembly in the
  architecture crate are gone. The first program is a file the loader carries, in
  the first cell the kernel builds, and judges its own entries.
- **C-H3d-9 (mine, closed).** With the machine in the image the image holds all of
  `columen-core`, and the stack check refused it: two circles of functions that
  call each other. Both end after two rounds, for reasons that are in the code and
  now in the check (`CYCLES`, each with its reason). Until this step the check had
  never seen the kernel proper.
- **C-H3d-10 (mine, closed).** A record was to interrupt every other core. Cores
  that have not started take no interrupt (their controller is not even in the mode
  the register belongs to), so the first `Unmap` in the image would have written a
  register that faults. Only started cores are interrupted now; the test
  `a_page_unmapped_by_a_call_is_forgotten_before_the_call_answers` asserts that no
  interrupt command was written.
- **C-H3d-11 (mine, closed).** The machine wrote the predictor's command register
  without anything having asked whether the processor has it. It is a feature the
  boot checks now (`Feature::Barrier`), waived in the smoke build, where the
  machine does not write the register (`Setup::barrier`).
- **C-H3d-12 (note).** The emulator used for smoke boots (QEMU 8.2, translating)
  takes a page fault with the supervisor's error code when a program's own `IRETQ`
  reads its stack while SMAP is on. No processor does. The test program does not
  use `IRETQ`; nothing in the kernel depends on it.
- **C-H3d-13 (open, H4).** The kernel takes the first processor the firmware lists
  for the one that boots. The image compares it with the processor's own number
  and stops if they differ; finding the right one belongs to starting the others.
- A fault of the test program's own, found with a debugger and not a finding
  against the kernel: the check of a trap number that is none went on without the
  trap page's return and left a word on the stack.

Planted faults: 6 on the host (every other core interrupted; the predictor's
command written without the feature; the return stack not filled; the processor's
number from the first leaf only; a length taken from words without the mark; the
feature only as AMD reports it), all found. The smoke boot has 59 checks.

Review of 2de36fe (no High). Asked for and built:

- **C-H3d-9 again.** The two bounds are enforced by `columen-core` itself: a
  count passed round each circle, `Corrupt` when it is spent (columen-hal.md
  §10k). Planted: each constant at 0; both make tests fail (8 or more each), so
  the bound in the stack check is the one the code keeps. The gate refuses a
  circle's constant inside the circle and any call of its functions with a count
  that is neither the constant (from outside) nor what the caller was given
  (`scripts/columen-rounds.py`; reviewer's ask on 37b8e87, which closed the rest).
- **C-H3d-14 (reviewer, closed).** `EXPECT` in a test image: one fault only; only
  the program's faults; the address must lie in the program's own code, which the
  kernel knows from the file (`Cell::code`) and checks when it is asked; and no
  ordinary image may hold the two trap numbers (the image script looks for their
  bytes in the kernel and in the first program, and for a test image requires
  them, so that the check is known to read something). The program has an 18th
  check for the refused address. The smoke boot has 60 checks.
- **C-H3d-7 (reviewer, built).** The table of every method's arguments is in
  `columen-abi` and in the kernel spec (§4.2a), compared by a test; the kernel
  reads calls by it and makes 23 methods (columen-hal.md §10l). Mine, on the way:
  a ticket given to `Frame.Map` with an access that is not executable was ignored
  by the core's call; the reading refuses it, as a `MapBatch` entry is refused.
  Open questions for the reviewer: the capability a CNode method is made on is
  only looked at for its kind; the step budget of 32 is a guess; the bound of the
  stack for one entry rose from 3016 to 5496 bytes. Planted: 8, all found, three
  after I wrote the tests they showed missing (the access bits not cut from the
  address, a delete looked up with the reach alone, capabilities in a method's
  header).
- **Review of a5dc8e6 (no High).** C-H3d-15 (Low, closed): the capability a
  CNode method was made on carried no authority. Now it is the CNode that holds
  the slot the call changes, and its rights decide (test
  `a_cnodes_method_needs_the_rights_on_the_capability_it_is_made_on`: a
  read-only one places and deletes nothing, a write-only one gives nothing out
  and deletes no owner's capability). A ticket beside an access that is not
  executable is refused in the core and the model, not only where a call is
  read. **L-2 (mine):** that change moved the random three-core run's stream and
  its check "`Seal` was held back at least once" failed: it had been met once in
  the gate's 100,000 steps, by luck. The generator now seals a frame while
  another core waits for answers, half the time it could (5 times in 100,000
  steps, 20 in 300,000); the written test of the same thing was there already.
  The reviewer found that too thin (holds of `Map` had fallen to 2), and asked
  for what is built now: while it can, a core's call is steered to one of the
  five kinds a record holds back, chosen evenly (`held_back_op`: `Seal`, a
  mapping to write, a mapping to run, `MapTable`, `Retype` from held memory;
  where nothing is there to meet, the unmap that makes it so), and the run fails
  if any kind is held back fewer than 10 times in 100,000 steps (each is met 25
  times or more; before, 1, 8, 0 apart, 38 and 11). Each kind has a written test
  as well; the one for a mapping to write was missing and is
  `a_mapping_to_write_waits_while_a_processor_may_still_run_the_frame`.
  For H4, from the reviewer: measure the longest lock hold of one call of 32
  steps and set the budget from it; report each interrupt stack's bound on its
  own, none over half its stack.
- **Closed before H4 (review of 90426c2): calls through pointers on the way
  from an entry.** `uart::Log` writes text and numbers without `core::fmt`;
  the trap path and everything the image does for a program use it; the
  stack check fails the build if a function `columen_trap` reaches calls
  through a pointer that is no constant of the image (planted and refused;
  a constant in a register counts only with no jump arriving between its
  load and the call, the reviewer's condition, planted and refused too),
  and counts each entry against its own stack with half of it allowed: 5368
  of 16384 from a program, 1024 of 8192 on each of the four stacks of a
  core's own, 6392 with a fault of the kernel's own inside. As built: design
  §10m. Left assumed: the boot's formatting, on the loader's stack.
- **Step H3 (e), built: the window on the firmware's tables** (design §5b,
  as built §10n). Closes what C-H2-5 left open: firmware that keeps ACPI's
  tables in reserved memory boots. Mine, found while building:
  **C-H3e-1 (Medium, accepted with a check after the fact):** a firmware
  map calls registers reserved as readily as it calls tables so, so "the
  map says reserved" does not keep a table pointer out of a device's
  registers. The fixed registers below 4 GiB are never let in; everything
  the tables name as registers is compared afterwards and stops the boot;
  a read with an effect would still have happened. **C-H3e-2 (Low,
  fixed):** the first tests passed with the leaf entry writable or
  runnable, since the tables above it took the right away; the test now
  looks at every entry made. **C-H3e-3 (Low, open):** the window is run
  for real only under QEMU with a loader that relabels memory; no machine
  with such firmware has been tried. **C-H3e-4 (Low, open):** the boot's
  frames are 118 KiB of the 128 KiB allowed on the loader's stack.
- **Review of 887d188 (step (e)): no High.** C-H3e-1 narrowed as the
  reviewer asked: window pages are uncached (and the boot now looks at the
  page attribute table, which nothing did before: a machine with another
  type at entry 0 or 3 is refused); the tables are read in the order of
  what they name and the registers each names are closed to later reads;
  what the map calls reserved and also anything else is not reserved.
  Found while doing it, **C-H3e-6 (Low, accepted):** finding a table by
  its signature reads four bytes of every table the root table lists, so
  "only three tables can land in registers unchecked" holds for whole
  tables, not for those four bytes. **C-H3e-5 (Low, closed):** the
  loader's stack is 128 pages, the boot's frames 123 KiB of the 256 KiB
  allowed. Eight more planted faults, all found.
- **Step H4, design note (hardware layer design §5c), reviewed 2026-12-22:
  no High.** To build with it: **C-H4-1 (Medium, open until built):** a
  serve interrupt taken from a program can stop that very thread; every
  way out of the kernel looks at what the core runs after the lock is
  dropped and idles if nothing. **C-H4-2 (Low, open until built):** the PM
  timer only where the FADT names a port. The note for another core
  (H4-7) is a test image's only. Left-out and late processors get INIT.
  Lock and wait bounds are 10 s under a hypervisor.
- **Step H4, part 1 (design §10o):** the ticket lock, the power timer's
  table entry and the rate measurement, host only. C-H4-2 is built here
  (ports only). 16 planted faults, all found in the end.
- **Step H4, part 1, reviewed (ba0ecbf): nothing above Low; C-H4-2
  closed.** Asked for and built: the lock's holder word (a second take
  by the holder is `Again` at once), the orderings written down in
  `Counter`, the dead lock after a given-up wait written down, looks at
  the timer bracketed by two counter readings, three windows of which two
  agree. **C-H4-3 (Low, open, mine):** the lock's memory orderings are
  not tested by anything: the host test runs on x86, which hides a wrong
  one. Owed with the arm64 port: a run under a checker (loom is MIT) or
  on arm64 hardware.
- **Step H4, part 2 (design §10p):** the boot finds its own processor;
  shared state in its own pages behind the lock's guard; each core's
  state in its own pages. With it, built and waiting for the review to
  close them: **C-H3d-13** (the boot core is found, not assumed),
  **C-H3a-3** (nothing of the boot stays on the loader's stack),
  **C-H3c-6** (the context word names the core's own state),
  **C-H3c-7** (no `&mut` to the kernel outside the guard). **C-H3a-2**
  stays open for part 4 (a stopping core writes the serial line without
  the lock until there is a word that says who stops). 11 planted
  faults, all found.
- **Step H4, part 2, reviewed (2509f98): no High. C-H3d-13, C-H3a-3,
  C-H3c-6, C-H3c-7 closed by the review.** Two points, both built:
  **C-H4-4 (the review's, Medium, fixed):** a guard that is not tied to a
  stack frame can be kept, and the core leave the kernel with the lock;
  now asked on every way out, with a smoke image that keeps it.
  **C-H4-5 (the review's, Low, fixed):** a refused give was silent in
  `Drop`; now the giving core stops the machine there. Both closed by
  the review of c874d89.
- **The quirks register (design §5d), reviewed 2026-12-22:** nothing
  wrong as written; Q-5 (no xAPIC fallback) and Q-13 (no errata table
  yet) accepted for this step, the table being a gate before any claim
  about bare metal beyond the machines run on. Five rows added at the
  review's word: MTRRs and microcode revision compared per processor,
  SMT siblings (decided: started, not co-scheduled, enforced by the
  scheduler), no page below 1 MiB, Zen 5 `RDSEED`.
- **Step H4, part 3, first half (design §10q):** the rate of the time
  counter, measured. **C-H4-6 (Low, open, mine):** a measured rate is not
  marked as measured in the boot information (no header word for it).
- **Step H4, part 3, the host side of starting processors (design
  §10r):** the controller's switch-on, the start sequence, the start
  table, the page below 1 MiB, the comparison of processors, the
  hypervisor's rate leaf. Not used by the image yet. 25 planted faults,
  all found.
- **1572c7c reviewed: no findings; Q-23 to Q-27 closed as rows.** Two
  answers for the machine side: a non-maskable interrupt during a start
  is accepted as a row (Q-30), with the tables loaded first and no such
  interrupt sent to a core that has not said it runs; the return from an
  interrupt in kernel code is accepted only at the address after the
  halt, with a planted fault for the halt's own address.
- **Step H4, part 3, the other processors run (design §10s).**
  **C-H4-7 (mine, found by the first start under the emulator, fixed):**
  comparing memory type ranges and leaving out whoever differs (Q-23 as
  first written) left out every started processor under QEMU's
  translator, which clears the ranges at `INIT` (Q-28). The ranges are
  now given as FreeBSD gives them, then compared again; other microcode
  or another count of ranges is still left out, never given.
  **C-H4-8 (mine, fixed):** the smoke boot waived x2APIC because the
  installed emulator lacks it; with the waiver every multi-processor
  path was unreachable in the smoke boot. The waiver is gone and the
  smoke boot needs QEMU 9.0 or later (Q-29). **C-H4-9 (Low, open,
  mine):** a processor that is left out halts with interrupts off but
  is not reset: it keeps the kernel's top table loaded. Nothing sends
  it anything; part 4's stop reaches it like any other. **C-H4-10
  (Low, open, mine):** an interrupt that arrives while a program runs
  returns to the program without the controller being told it was
  handled. No core sends one to a core that runs a program yet; it has
  to be handled before part 4 runs a thread on a second core. The same
  holds for a line the firmware left unmasked at an I/O interrupt
  controller: in a program it returns unanswered, where a core waits it
  stops the machine, said. Those controllers' entries are masked when
  they are first driven (H5); none was seen under the emulator.
- **598d00f reviewed (2026-12-22): no High.** On `Likeness::give`: write
  the top table's register again where global translations were already
  off (latent); a mismatch after the give is its own leave-out, not a
  retry; **C-H4-11 (Low)**: a capability above 32 ranges must be refused,
  not cut short. On leaving out: do not stop the machine; reset the
  processor (closes C-H4-9) and record it in the boot information;
  compare `TSC_ADJUST` and `SPEC_CTRL` with the boot core's.
- **Step H4, part 4, first batch (design §10t).** Built: the stop word
  and the non-maskable interrupt (**C-H3a-2 closed**: one stop, one
  report); a left-out processor is reset (**C-H4-9 closed**); the two
  points on `give`. **C-H4-11: not a fault as built**, `Likeness::read`
  refuses a count above 32 at the boot core, which then starts no other
  processor (host test with 33). **C-H4-12 (Low, open, mine):** the boot
  information is sealed before the other processors start, so it cannot
  say which were left out; the root task has to ask the kernel which
  cores run, a call that is not laid out. `TSC_ADJUST` and `SPEC_CTRL`:
  nothing sets them yet, so there is nothing to compare (Q-11, C-H-3).
  **C-H4-13 (Low, open, mine):** a core that claims the stop and then
  hangs before or while it writes leaves the machine halted with no
  line, or half of one; nothing watches the reporter.
- **4faec2f reviewed (2026-12-22): no High.** **C-H4-14 (Medium):** the
  bit a new core sets and the word a stopping core claims are a
  store-then-load on each side, and need sequentially consistent
  orderings, else a core that starts during a stop is neither told nor
  sees it. An entry with no core should claim whenever the word's page
  is mapped. C-H4-13: a short first line before the telling narrows it.
  C-H4-12: start the processors before the first cell is built.
- **Step H4, part 4, second batch (design §10u).** **C-H4-14 closed**
  (orderings, two host tests with threads). **C-H4-10 closed** (the
  asking vector is served and answered, a spurious one returns, any
  other stops). **C-H4-12 closed** (processors start first; a reason
  byte per processor in the boot information; the test program reads
  it; a smoke image leaves one out as the control). **C-H4-13 stays
  Low, narrowed:** one short line is written before any core is told.
- **91f1795 reviewed (2026-12-22): no High.** C-H4-10, C-H4-12, C-H4-14
  closed. A started core should not wait for the lock while the boot
  core builds the first cell; compare the interrupt table's limit too;
  **C-H4-15 (Low):** a masked 8259 can still raise its spurious
  interrupt, at the firmware's vectors.
- **Step H4, part 4, third batch (design §10v).** **C-H4-1 closed**: a
  core leaves for the thread the kernel says it runs and never goes
  back to a program when it runs none (host test with two machines;
  image test on a second core; planted in the image and found).
  **C-H4-15 closed** (quirk Q-31). H4-7 built for test images only.
  **C-H4-16 (Low, mine):** no image showed a core giving up its wait
  for the lock.
- **5c74a9c reviewed (2026-12-22): no High.** C-H4-1 and C-H4-15
  closed. Taken: an entry compares the number of the state it found
  with the core its stack is; **C-H4-16 closed** by a smoke image whose
  third processor keeps the lock; for the scheduler, a wake-up that
  reaches a core in a program is acted on at that serve (design §10v).
- **C-H4-17 (High, found by the run on the Ubuntu box, fixed):** the
  start page's segments were not marked accessed and the page is mapped
  read-only, so a processor's load of the 64-bit code segment faulted
  with no handler and reset the machine: no second processor ever
  started under KVM or Vaahana. The emulator's translator does not make
  that write, so the smoke run passed. Fixed by marking the segments
  (quirk Q-31a, host test). What it says about the checks: the smoke
  run under the translator is not evidence for anything the processor
  checks and the translator does not; a step that touches processor
  state is closed only by the run under KVM.
- **C-H4-18: siblings of C-H4-17** (the review's list, 2026-12-22):
  what a processor writes or checks and the translator does not. Each
  wants a host test over every word the builders make, and the run
  under KVM. (1) accessed bits in every descriptor of the kernel's own
  table: **done**, all four are marked, values in the test; ran on the
  box (86c8ce7). (2) the task state segment's busy mark at `LTR`: the
  table is writable then, one such descriptor per table, one `LTR` per
  core: holds as built (the box runs 16 cores), no test of its own.
  (3) accessed and dirty marks in page tables: nothing compares an
  entry word for word (with nought, or by bits); **tested** in the
  hardware layer with the marks set in every entry (the look at the
  kernel's half, every walk, both drops, mapping beside). The kernel
  proper's own tables are not yet tested so. (4) reserved bits by
  level: **tested** over every word the builders of the hardware layer
  make and every entry the kernel proper can make; the processor's
  address width is read and boot stops on memory above it (it was not
  read at all before: a firmware map with memory above the width would
  have been a fault at its first use); the no-execute bit is switched
  on in the start code before paging (read). Device memory gets the
  same bound at H5. (5) the start code pushes nothing before it has the
  kernel's stack: holds (read). (6) the saved area of extended
  registers aligned to 64 bytes: checked where it is used
  (`Machine::area`, `Entered`), runs on the box, **no test names it**.
  (7) the interrupt controller's registers: **tested**, every write of
  `apic::on` and every command word against the bits each register
  has. (8) model-specific registers: the registers of the ways in are
  **tested** (addresses canonical, the mask within 32 bits); the
  extended features register is only ever given the three bits the
  kernel requires as features; the page attribute table is read, not
  written; the predictor's command is the one bit, and only where the
  processor has it. Not covered: `SPEC_CTRL` and range masks, which
  nothing writes yet. (9) the user's selectors at level 3: tested.
  Seven planted faults, seven found.
- **C-H4-19 (Medium, mine, fixed):** a firmware table that listed the
  number of all ones as a processor made the boot core send its reset
  and start-up commands there, which in this mode is every processor,
  itself included. Such an entry is passed over whatever its flags,
  counted and said in a line; the table is not refused for it, since
  boards list such entries for empty places (the review's word). A
  boot core with that number is in no list and stops as not listed
  (`the_number_that_means_every_processor_is_no_processor`).
  The review of be72170 (no High) also asked, and it is done: a
  processor that does not say its address width stops the boot
  (`Stopped::Width`), nothing is guessed; the bits memory encryption
  takes from an address (leaf 0x8000_001f) are taken off the width
  where the processor has it, switched on or not; every command word
  is asserted to carry no shorthand. be72170 ran on the box under KVM
  with 3 and 16 processors and under Vaahana with 3.
- **The lock's hold (review of 1a00f88), done in the image:** a test
  image's program line is kept by the call and written by the core
  after it gave the lock back (`test::say`), as is the line of a core
  that runs nothing more. Measured on the box at 8151f84: 0.11 to
  0.16 ms at most in five runs, from 0.6 to 0.7 ms (and 6.6 ms once).
- **C-H4-20 (Low, mine, found by the run on the box, fixed):** with
  the lines out of the lock nothing ordered two cores that write the
  serial line at once, and in every run under KVM and Vaahana two
  program lines fell letter by letter into a line of another core's;
  the smoke run in the cloud passed 110 of 110. No test failed, but a
  check that looks for whole lines would have. A core now takes the
  line's turn for each line it writes while others run
  (`Stopping::speak` and `spoke`, a word in the page of the stop
  word; host test with four threads), with a bound after which it
  writes all the same, and it waits for no lock with the turn. A
  core that stops the machine writes without it, as before. The
  lesson is the one of C-H4-17 again: what only shows when cores
  truly run at once is built when the box has run it.
  The review of 6633969 (nothing above Low) asks, and it is owed in
  the next change of the image: one rule in place of a list (once the
  first processor is started every line that is no stop takes the
  turn, the boot core's and `columen: idle` too); the order stated
  and checked (the lock, then the turn, never the lock with the
  turn); a stop's line begins with a line feed (it does).
- **The gate and the model's cores test (review of 6633969), done:**
  that test keeps every state of three cores and peaks near 12 GB;
  inside the run of the whole workspace the system killed it twice on
  the cloud machine of 16 GB, and Cargo ran nothing after it. The
  gate now runs everything else first and that test as a step of its
  own, one test at a time, and checks the names of both against the
  sources as before (13 lines with the Verus proofs). Owed: a cheaper
  set of visited states for it (hashes only, as `tests/joined.rs`
  has) before the model grows.
- **The line's turn, as the review of 6633969 asked, done:** the
  serial port of the hardware layer itself keeps a line and sends it
  with the turn (`Serial::in_turn`), so there is one rule and no list
  of places: every line of a core that has its state, from before the
  first other processor is started. The turn is had only while one
  line is sent and nothing is waited for with it, so the order (the
  lock, then the turn) cannot be broken by a caller. A core that
  stops the machine leaves the turn (`out_of_turn` in `claim_stop`):
  what it had begun goes out and its report begins with a line feed.
  Host tests: one core's lines, and four threads that write at once.
- **The review of 551bf9e (groups; no High):** done: ports also
  refuse requests that say they are translated, where they can; the
  parallel with Linux is written where the rule is. Owed, in the
  design note as H5-14: `Attach` reads the group's way again and
  refuses what differs from boot; every inferred root bus covered by
  the IVRS. Not confirmed: whether a device table entry without
  translation refuses translated requests by itself.
- **The review of 0cc33a5 (closed), owed:** a host test that every
  fixed line of the kernel fits the 160 bytes that are kept, and a
  mark on a piece that continues a longer line; `Attach` refuses a
  group with a root-bus function that has the ATS capability until
  the specification is read (in the note, H5-14).
- **C-H4-18 item 6, done:** a test of its own names where the area
  of extended registers lies and that only such an address reaches
  the processor (`the_area_of_extended_registers_is_placed_as_the_
  processor_needs`). A piece that goes on with a longer line begins
  with `+`. Still owed: the check that every fixed line fits.
- **The review of H5-15 (no High):** C-H5-2 (Medium, open until
  built): the device region's top-table entries before the template
  of the kernel's half is taken; C-H5-3 (Low, open until built):
  pages of 2 MiB only wholly inside one owned range. Both are in the
  note with their tests.
- **C-H5-2 and C-H5-3 built (for the review to close):** the device
  region is made in `own::make`; the look is taken of the whole half
  after it and again of the copy every later top table comes from,
  and both compare the count of device pages. `map_devices` makes a
  page of 2 MiB only wholly inside the range it is given. Planted:
  the region's entry left out of the copy stops the boot by the new
  line; 12 of 14 found, the two others change nothing seen (as built,
  hal spec §5e). The note's 2^46 became 2^45: the room between the
  direct map and the window.
- **The review of 873cfd4 and 73b5368 (nothing above Low):** C-H5-2
  and C-H5-3 closed. C-H5-4 (Low, done): the look has an entry of its
  own for the half kept by itself (`paging::check_copied_half`), so no
  caller hands it an address that is no table; the look of a whole
  table goes through it. 2^45 accepted; the highest register address
  seen on the box goes into the as-built note with the first run that
  touches one.
- **Owed items done:** every line the kernel, its trap path and its
  image can say is measured at its longest by a host test and fits
  `uart::LINE` (two lines were shortened for it); C-H4-18 item 2 has
  its tests (one task segment a table, unmarked; each core's table
  its own page, written where the processor is told it is; tables
  loaded once a core).
- **The boot step (H5-1, H5-2), built, not yet reviewed, not yet run
  on a processor:** the IOMMU is on with every device blocked before
  the kernel proper has its memory; a machine with none boots only an
  image built to say so (as built, hal spec §5e).
  - The review asked that only the IOMMU's own code may write to an
    IOMMU's function. As built nobody may: `devices::Reach` refuses
    and counts such a write, and a count other than nought stops the
    boot. Reads are allowed, the walks need them.
  - 21 planted faults, 20 found: a write let through to the unit's
    own function, an access off its place or past the end of a
    range, a register of an unlisted unit, a unit believed off that
    stayed on, the control register not read back, the exclusion
    range left as found, any answer taken for the wait's, the
    functions not looked at before a unit is touched, units never
    switched off, the answer word kept, the look for hidden units
    skipped, one block of memory for all units, no wait, a boot
    without a unit in an ordinary image, the memory not said to the
    root task, a unit not started where the image waives. One test
    was sharpened (a full command buffer is given up after the looks
    it has). The one not found changes nothing seen.
  - **The review of b485f96 and b4ba9d1 (no High; C-H5-4 closed):**
    reads of an IOMMU's own function are fine. Taken: `off` waits,
    bounded, until the unit's status says it reads no command and
    writes no log before any other register is written (a unit the
    firmware left with commands in flight must not have its table
    moved under it), with a recorded unit that goes on running as
    the test; a store into a unit's table through the kernel's
    memory is refused, under test (owed since C-H2-6(a)); the loader
    walks with or without an IVRS; its second walk says its count
    on the serial port (C-H5-6 closed); the boot says where each
    unit's registers are.
  - **The review of 56b77da (nothing above Low; C-H5-6 closed):**
    the four status bits were checked by the reviewer against two
    sources, which the code now names. **C-H5-7 (Low, done):**
    switching off a unit the firmware left running throws its event
    log away; where its reader and its writer stood is read first
    and said if they differ, nothing of the log is read. The wait's
    bound: each look is one register read and nothing else, so 2^20
    of them are a tenth of a second on a processor and a second or
    two where each read leaves a guest; **no time has been measured**,
    the box's firmware (OVMF) leaves the unit off. Owed with the
    first machine whose firmware leaves one on.
  - **C-H5-5 (Low, mine, done with the later steps):** the units
    were not handed to the machine after the boot, the event log was
    off and the groups were counted but not kept. All three are
    built since (the units and groups with `Attach`, the log with
    H5-10): a fault a blocked device causes is counted in the
    unit's `Seen`.
  - **C-H5-6 (Low, closed):** the loader's second walk, after the
    firmware is left, said nothing. It says its count now; a
    function that keeps the bit is still the kernel's to stop for.
- **`Attach` and `Detach` in the model and the kernel code (H5-7),
  built, not yet reviewed.** Hal spec §5e, "H5-7 as built". Three
  departures from the reviewed note, each mine and open for the
  review: (1) a Device is issued by `IommuControl.IssueDevice(group)`
  and not handed over at boot (the root CNode cannot be counted on to
  hold 256 capabilities; found when the lockstep worlds, whose root
  has seven slots, had no room for one); (2) an attachment takes no
  entry in a record: the groups a call changed are a bit each beside
  the record, and the hardware is told where each stands when the
  record is posted; (3) `Attach` waits for the IOMMU as `Detach` does.
  - 29 planted faults in the model and the kernel code (attachment
    counts and links, the order of what the IOMMU is told, issuing,
    rights, the top-table rule, issuing again, the hold), 29 found.
  - **C-H5-11 (Medium, mine, found while writing, closed in the same
    change):** a group's entry in the device table holds the address
    of its domain's top table, so a top table taken out or put in
    under an attached device has to be told to the IOMMU like an
    attachment. The first version told it only of `Attach` and
    `Detach`: a unit would have gone on walking from a table that was
    cut loose (held by its record, so no memory was reused, but the
    device would have got through a domain the kernel thought empty,
    and a new top table would never have been walked). Now
    `Hardware::device_set` carries the top table, the kernel marks
    the domain's groups when the top table changes, the model names
    the devices, and the lockstep mock asserts at every device touch
    that the table it was told is the domain's.
  - **C-H5-8 (Medium, mine, built, run under KVM at 2e1548d with QEMU's AMD IOMMU, reviewed at 8e6e4f6, see below):** the hardware
    layer now writes the device table (hal spec §5e, "The device table
    is written"): `iommu::set_entry` (blocked first word, the number,
    the new first word, then the unit told to read the entry again),
    a domain known to a unit by the number of each group attached,
    the functions kept at boot for every core's machine, the kernel
    booted with a place for each group, and a waiting core reading
    what the units have answered. The test image issues the first
    group's device, puts it behind a domain with a top table, takes
    it away, puts it back and deletes the domain; under an emulated
    unit every call returns. Not yet shown: a device doing DMA
    through a domain, which needs device memory handed out
    (C-H5-14, open, mine).
  - **The review of 8e6e4f6 (read, not probed under KVM).** Two points
    were raised as High from AMD's rules; both hold in the code as it
    was, and each now has a planted fault that a test finds. The
    reviewer read the code at 81ffda4 and withdrew both as findings;
    the tests and planted faults stay. It accepted a function kept
    for every unit of its segment on one condition, which is a rule
    now: every invalidation goes to every unit (`command_all`), and
    no path that tells one unit alone may be added without looking
    at this again.
    - **C-H5-15 (interrupts; holds as built, the machine evidence is
      owed):** an entry with its interrupt-table bit clear lets a
      device's interrupt requests through unchanged, so a hostile
      driver's device could raise any vector on any core. Every entry
      the kernel makes, blocked or translating, has the third word 1
      and the fourth 0: the interrupt table valid, of length 0, its
      control "abort", and none of the pass bits (`amdvi::blocked`,
      `amdvi::translating`; both pinned whole in `amdvi`'s tests).
      `set_entry` writes the first two words only, and the boot wrote
      the other two of all 65536. Planted "an entry lets interrupts
      through": found. Owed with the `edu` test (C-H5-14): under KVM
      with `intremap=on`, an MSI from the device is refused.
    - **C-H5-16 (what a unit holds under a number that is used again;
      holds as built):** a group's number is the same in every domain
      it is put behind, and telling a unit to read an entry again does
      not drop the translations it holds under the number.
      `Machine::device_set` therefore ends, for an attach and for a
      detach alike, with "forget everything of this number" to every
      unit (`amdvi::invalidate_domain`: all addresses, tables too),
      after the entries; the wait the record is answered by is asked
      after that, on the same command buffer, which a unit reads in
      order. Planted "units keep what they held under the number":
      found. No entry says the device may ask for translations (the
      second word is the number alone, pinned; planted and found), so
      no device holds translations of its own and there is none to
      call back. The lockstep mock remembers by group, which is the
      number less one; it did not tell an entry's re-read from a
      forget (C-H5-17, Low, mine, done): the mock now holds what the
      IOMMU read by the numbers of the groups it read it for, "read
      the entry again" drops nothing, a forget that names a domain
      drops only under the numbers of the groups given with it, and
      `device_set` is the entry and then the number, as two commands.
      Planted in the harness (the number not forgotten): the model
      holds nothing where the mock still holds the page, seen at the
      IOMMU's report
      (`an_entry_read_again_is_not_a_forget_and_the_harness_tells_them_apart`).
      Still not there: the hardware layer's own machine with a unit
      under the lockstep, so that the two commands come from the code
      that writes them.
    - The smaller points: turning an entry off through a blocked word
      is harmless. A function listed under two units: the list does
      not say which unit stands before which function (`Covered` has
      no unit), so a function is kept for every unit of its segment
      and its entry written in each table, the same in all; a unit it
      is not behind never looks at it. Said in the spec; not a stop.
      Past `MOST_KEPT` the boot stops (`Why::Functions`), tested at
      exactly 1024 and at 1056. The frame of `iommu::keep`: the list
      comes back by value, so it is in the caller's frame whatever is
      inlined; both functions are named boot-only with 8192 bytes in
      the frame check, which the gate's boot test runs on every kind
      of image now.
    - 15 planted faults for this step: 13 found by host tests (5 after
      three tests were added: pages forgotten for every group of a
      domain, a function kept under every number and unit and for no
      unit of another segment, the list's end). One is no fault (a
      refused entry command unsaid: the forget that follows is
      refused and said). One, "a waiting call never reads what the
      IOMMU answered", is found by the boot test only (`device-attach`
      never returns): the kernel crate's host tests had no world
      with a group (C-H5-18, Low, mine, done): `runs_with_an_iommu`
      is a program on a machine with a unit, made with the units,
      functions and watched words the boot kept.
      `a_program_attaches_a_device_and_the_path_is_read_again` (the
      entry before, behind the domain and after a detach; a changed
      header gives `PathChanged` and writes nothing) and
      `a_call_that_waits_for_the_iommu_returns_when_the_unit_has_answered`.
      Both plants (the answer never read; the path's answer ignored)
      are found by them now.
  - **A device's interrupt refused (H5-9; mine, built, cloud only;
    e1692d3 reviewed with nothing above Low, the rest not yet).** The
    test program has `edu` interrupt behind its domain and the boot
    test reads in the emulator's trace that each interrupt reached
    the unit and none left it (hal spec §5e, "A device's interrupt is
    refused"). After the review of e1692d3:
    - every kind of message (fixed, lowest priority, system
      management, non-maskable, reset, old controllers) and an
      address with bit 4 set: refused;
    - a copy to 0xfee0_0000 instead of a message: refused; QEMU
      judges it under the interrupt controller's number (quirk Q-35),
      which will matter when that entry gets an interrupt table;
    - a pin, through the interrupt controller unmasked by the smoke
      loader: refused, on QEMU 10.1 and later. QEMU 9.2.4 let the pin
      interrupt around the unit and the kernel stopped at it (quirk
      Q-36); the cloud now runs QEMU 11.0.3, the Ubuntu box's;
    - `Frame.Map` into a domain at 0xfee0_0000 and in the range
      below 1 TiB was refused already (the core's `DMA_HOLES`); the
      test program now shows it, and the entry test names the two
      fields for the bus's own messages. QEMU models no such range:
      no copy there is tested;
    - **C-H5-21 (Low, by the review, closed):** the control is a
      standing boot, `--smoke-open`: no entry has an interrupt table,
      the device's message passes, the kernel stops at vector 81.
    Planted by hand before that: "pass" in the entry's interrupt
    control: found only by the trace, since QEMU loses such a message
    itself (quirk Q-34).
    Run under KVM at c116780 with the unit remapping interrupts:
    messages and the copy refused, the control stops at vector 81.
    The pin is delivered there whatever the unit says (quirk Q-37, a
    route QEMU does not take back): owed on a real machine.
  - **C-H5-14 (mine, built, run under KVM at 68edf2c, not yet
    reviewed):** device memory handed to the root task and a device doing
    transfers through a domain (hal spec §5e, "Device memory for the
    root task", "A device does transfers"). What the first run found:
    QEMU's unit translates nothing for QEMU's own devices by default
    (quirk Q-33), so every earlier run with `-device amd-iommu` showed
    commands and waits and no translation; the test's first transfer
    failed until the emulator was told. Changed with it: the kernel
    proper's `owned` list no longer holds configuration space, only
    the IOMMU functions' pages of it (the rest is the root task's, as
    H5-8 has it). Two planted faults seen through the device (in the
    cloud's emulator, whose unit keeps translations it has walked):
    `device_set` without its last "forget everything of this number"
    and the device's copy arrives after `Detach` (the test stops at
    its step 31); `device_forget` sending nothing and the copy arrives
    after `Frame.Unmap` is back (step 25). A skipped "read this entry
    again" is not seen there: that emulator reads the entry at every
    walk. The second of them was planted on the Ubuntu box under
    KVM too and seen at the same step. Open here: no interrupt from the device is tried
    (the entry refuses them; with `intremap=on` under KVM an MSI must
    not arrive); the root task can write any function's base address
    registers and so move a device's registers over another range
    after boot (the kernel's own registers are protected by the
    IOMMU functions' pages being kept and by nothing else: to look
    at with H5-14).
  - **The review of 73313a3 (no High).**
    - **C-H5-19 (Medium, by the review, a design rule, written):**
      configuration space goes to the root task whole apart from the
      IOMMUs' pages; handed on to a driver, a port's page breaks the
      groups and a device's own page moves its registers over
      anything. Rule written in the system spec §8.6 and the hal spec
      §5e: bridge and port pages stay with the root task, a driver
      reaches configuration space only through the root task's bus
      service, which refuses the writes that matter. The kernel does
      not enforce it. Stays open as a gate on the root task's design.
    - **C-H5-20 (Low, by the review, closed):** the boot test now
      names what `allowed` refuses: a range of registers over the
      unit's registers, over the local interrupt controller's page,
      in the I/O interrupt controllers' window, at the timer's page,
      over memory, and inside configuration space; six left out, said.
    - The slots: a constant assertion that the most blocks, the most
      ranges and the fixed slots fit the root task's first table
      (64 + 96 + 16 of 512); the boot stops if they meet anyway.
    - Sizing a register of a live device: accepted, bus mastering
      being off since before the firmware was left; nothing returns
      between decoding off and the command word set back.
  - **C-H5-9 (Low, mine, half closed):** a group with a function the
    firmware wants memory mapped for as it is, is never given out (hal
    spec §5e, "Which groups are given out"): done in the hardware
    layer's grouping, so that neither the core nor the model changed.
    Open: `Attach` reads the group's path again (H5-14), with what the
    review added to watch (each member's identity and its header's
    multi-function bit, translation blocking on ports, functions that
    were absent still absent, nothing new behind the path), the reads
    of one `Attach` bounded and the bound said.
  - **C-H5-22 (Low, by the review, closed):** a number that was no
    group's first place could be issued and attached nothing. Groups
    are now numbered with none left out; every grouping test checks
    it, and the boot test that each number below the count has a
    function kept under it. A test that issues such a number through
    a call needs a test world with a group, which the kernel crate
    does not have (C-H5-18).
  - **Notifications (model and `columen-core`; the two traps are not
    built; mine, 2026-12-23).** Found
    when the interrupt work was to begin: neither the model nor the
    kernel had `Signal` or `Wait`, and a device's interrupt is
    delivered through them. `model/src/notify.rs`, kernel spec §6.3
    "As modelled": one waiter and not a queue (the spec's wording
    changed; the reviewer agreed before the code), the waiter judged
    at the signal, a signal one step that touches at most one thread
    (asserted in the random walk), `Joined` has the two calls.
    - **C-N-1 (Medium, by the review, closed in the model):** a
      waiter that lost its capability kept the place until the next
      signal, which may depend on the thread it kept out. It is
      judged when another thread comes to wait and sent away.
      Planted (not judged at `Wait`): found.
    - Eight planted faults in the model, eight found by
      `model/tests/notify.rs`: a cancelled wait that keeps the place,
      a waiter not judged at the signal, not judged at a wait, a word
      shown twice, bits lost with a waiter sent away, no letting go
      when the notification goes, a wait begun under a revoke, a wait
      without the read right.
    - By the review of ce6187d (closed, C-N-1 too): every sequence
      of 15 calls up to depth 7 from a world with two threads, a
      read copy each, a badged and a plain write copy and a revoke
      of the original is enumerated
      (`every_short_sequence_of_signals_waits_and_revokes_keeps_the_rules`),
      with the rules of a signal and a wait checked after each call.
      It finds the seven of the eight plants that its calls can
      reach. The eighth is the wait begun under a revoke: the
      enumeration's revoke runs to its end in the one call, so no
      state of it has memory that is still being taken back; the
      test `nobody_begins_to_wait_at_memory_being_taken_back` and
      the lockstep walk, whose revokes are cut short, reach it.
    - In `columen-core` (`core/src/notify.rs`, not yet reviewed):
      the word and the one waiter are two words of the object, the
      thread names the notification back (`Waiting::Notified`), both
      ends are read whenever either is followed, a signal is a fixed
      number of loads and stores. Lockstep makes notifications,
      signals and waits beside every other call and compares each
      object's word and waiter after each; the walk must have seen
      threads waiting, waits begun, signals that woke and bits kept.
      Nine planted faults, nine found: five by the walk (a word
      shown twice, no letting go when the last capability goes, a
      wait without the read right, a wait begun under a revoke, a
      waiter that keeps its revoke), four only by the hand-written
      case added for them
      (`a_waiter_whose_capability_went_is_sent_away_and_the_bits_are_kept`:
      the waiter not judged at the signal, not judged at the next
      wait, bits lost with a waiter sent away, the badge not used).
      The walk mints no badged notification capability and rarely
      takes a waiter's capability away: that is why it missed them.
    - **C-N-2 (Low, by the review of 56f17dd, which found nothing
      above Low; closed in the tests):** four plants were found only
      by one hand case. The walk now mints badged capabilities to
      notifications (badges 0, 1 and the top bit), moves or deletes
      the capability a thread waits through, and then mostly makes
      the signal or the wait that meets the stranded waiter; it must
      have seen a badge's bit kept, a signal that sent a waiter away
      and a wait that took a place. After every step: a notification
      has a waiter only while its word is 0, and that waiter names
      it back. Without the hand case the suite finds all nine.
    - **Design note S-1** (`docs/spec/columen-core.md` §4d: a ready
      queue per core, the answer delivered at dispatch; reviewed, no
      High, nothing built). **C-S1-1 (Medium, by the review, open
      until built):** a core could halt with a thread in its queue
      (the serve interrupt taken between letting the lock go and
      halting): the idle word is set and the queue looked at with
      interrupts off, then on-and-halt as one pair; two steps in the
      model; plant "look before setting the word". **C-S1-2 (Low,
      open):** the home core changes only while the thread's
      registers are on no core. Also owed: every change of `can_run`
      goes through the two functions (plant: `SetSpace` on a queued
      thread), an owner's register write drops a pending answer.
      In the model since (`model/src/ready.rs`, `Joined::with_queues`,
      `tests/joined_ready.rs`, seven tests): a thread's core is its
      SchedContext's, the address space is looked at only at the
      head, idle is two steps, an idle core holds no registers. Two
      plants as rules (`tell_idle`, `halt_pair`), both found by the
      hand case and by the enumeration. Not in the kernel yet.
      Reviewed at 7ec8726, no High; C-S1-1 and C-S1-2 closed in the
      model. **C-S1-3 (Medium, closed in the model):** one look at a
      queue could stop any number of threads with nowhere to run,
      under the lock; bounded (`MOST_STOOD_DOWN`), the core looks
      again in a step of its own, plant `bounded_take` found.
      **C-S1-4 (Low, open as text):** a thread stood down stays as
      `Suspend` leaves one and its owner must `Resume` it; to be in
      the ABI's text. Threads woken by one call join in the order
      they were woken. Owed in the kernel: `Configure` with a new
      core moves a queued thread in the same step (plant).
      **In the kernel since** (`core/src/ready.rs`, the image's
      `waiting`; as built in `columen-core.md` §4d): one function
      makes a thread ready, every entry ends in `settle`, an answer is
      written when the thread is on a core again, `Yield`, `Signal`
      and `Wait` are kernel calls, `Configure` names the core, the
      test image's note for another core (H4-7) is gone. The bound is
      2 in both (the review). Free `Dispatch` is a feature of the
      build that only the comparison turns on; the image asserts it
      is off. Lockstep: two three-core walks on queues (queue order,
      idle word and who was told compared after every step) and two
      hand cases. **19 planted faults, 19 found**, 8 by the walk
      alone (list in the spec). **Found while building, mine:** a
      `Wait` answered at once kept its answer until some later
      dispatch (model and kernel now deliver at the end of the step);
      a started core that had not yet set its idle word would never
      be woken for a thread (its first act is now a look at its
      queue); a wake sent while the word was still set can arrive
      after the core woke for an earlier one, in a program, and is
      then an interrupt with nothing to answer (harmless; the test
      image no longer counts it as an answer). C-S1-4 is in the
      kernel spec's text. **Open:** timeouts of `Wait`; a clock
      (nothing preempts); nothing moves a thread between cores;
      `Recv`, `Send`, `ReplyRecv` as traps; the boot core ends a
      test image's run only when the first thread is suspended, so a
      first thread stopped by another while its core idles ends
      nothing. Cloud smoke on Vaahana's software machine 145 of 145;
      on the box under Vaahana with KVM (f49508c) 145 of 145 three
      times and four boots with 16 processors, nothing hung (hal
      spec §10w).
      Reviewed at 347d984 (the call path: `answer`, `settled`): no
      High; the status written before the core settles and the later
      answer written over it by `deliver` is the right order. Asked:
      the plants again on the final code. Done on 347d984: the 19
      found again, and a twentieth (the answer taken from the thread
      and not written) found. Not yet read by the review: `serve` on
      an idle core, the call sites of `requeue`, the image's `gone`.
    - Open: `Busy` is not used (a second waiter gets `AlreadyBound`);
      a bound notification. (The two traps are built: see S-1.)
  - **Interrupts for drivers, a change to the note before building
    (2026-12-23). C-H5-32 (High, by the review, design only, taken):**
    a handler that names its Device by an object link stays bound
    when the root task revokes the driver's copy of the Device, so
    the driver keeps a lost device's interrupts (C39-2, C7-1 again).
    The handler holds a child copy of the caller's Device capability
    in a slot of its own; revoking the capability it was issued
    through unbinds it in that step, through the record. Hal spec
    §5e, "A change to point 3". Plant owed: revoke the driver's copy
    with a handler bound, then fire.
  - **Time for programs, a design note (mine, 2026-12-23; for the
    review before the clock is built).** Kernel spec §8.1: one
    monotonic count read without a trap, its rate in a read-only
    page, an absolute deadline on every blocking trap, no timer
    object, the date kept by a service. **Reviewed (no High):**
    C-T-1 (Medium): waiters in order of deadline must not be a list
    a user can make long and the kernel inserts into under its
    lock: a structure with a bounded step, the bound asserted;
    moving a thread to another core moves its deadline. C-T-2
    (Medium): the counter restarts or jumps across suspend-to-RAM,
    so the page has an offset the kernel updates at resume under
    the version word. Also: programs never read the performance
    counters (`CR4.PCE` stays clear); bits and a passed deadline in
    one step return the bits; the required list says what a
    hypervisor, Vaahana first, must guarantee of the counter. A
    fine counter for every thread now, the per-thread bit kept:
    agreed. All taken into §8.1.
  - **Time in the model: a wait with a deadline (mine, 2026-12-23;
    not reviewed).** `model/src/clock.rs` and the joined model:
    kernel spec §8.1, "As built in the model". Only `Wait` takes a
    deadline so far; budgets are a note of their own (§8.2, for the
    review before they are built). What the model fixed that the
    note left open: a deadline is on the timer of the core the
    thread's time is on, and of the core it last was on for a thread
    that has lost its time; one look at a timer ends at most two
    waits, the earliest first, and leaves the timer where the next
    stands (the bound C-T-1 asks of the look; the bound of finding
    the earliest is the kernel code's, the model searches); the core
    that takes a wait sets its own timer before it leaves the
    kernel; a core is told only when another core's call made its
    earliest deadline earlier, which today only moving a waiting
    thread's time does; a timer left set for a wait that ended
    otherwise fires for nothing and is set again, and nobody is
    told for that. Rule broken when the telling or the setting is
    left out: `LostDeadline`. 13 tests, one of them every order of
    waits, signals, moves and time to depth 7; 20 planted faults,
    20 found.
    **Reviewed (no High).** After a look the timer is the earliest
    or unset: asserted at every look of the enumeration. **C-T-3
    (Medium, taken):** a waiting thread that is given time on
    another core takes its deadline there and that core is told;
    the model does it for every path at the end of the step, the
    test is
    `a_waiting_thread_given_time_on_another_core_takes_its_deadline_there`,
    and the kernel code owes the plant "bind without the telling".
    **C-T-4 (Medium, taken):** no leftist heap (taking an arbitrary
    node out has no clean worst-case bound): an AVL tree through
    thread words, its steps counted and bounded. 21 plants, 21
    found.
  - **Time in the kernel code: the deadlines of waits (mine,
    2026-12-23; not reviewed).** Kernel code design §4e:
    `core/src/tree.rs` (an AVL tree through the nodes' own words,
    steps counted, 128 at most), `core/src/clock.rs`, six words in
    a thread and three in a core's block. C-T-4 is built as taken.
    C-T-3 is built in one place: `requeue`, which every change of a
    thread's time already calls, moves the deadline, and the end of
    the entry tells the core. The comparison with the model
    (`time_and_threads_on_queues_go_alike_in_both`, 4 million steps
    clean) found two things. **C-T-6 (Low, mine, fixed in both):**
    a core that waits in a call sets its timer when it leaves, not
    at each look; the model's rule exempts a waiting core.
    **C-S1-5 (Low, mine, older than the clock, fixed):** `Suspend`
    ended a thread's wait before it stopped the thread, so an idle
    core was woken for a thread that had left its queue again by
    the end of the call. The hardware layer's timer does nothing
    yet: no trap passes a deadline.
    **Reviewed 2026-12-23 (of 3e88c39): nothing High; C-T-3 and
    C-T-4 closed on the as-built.** Taken: the tree's step bound
    argued at the constant; the lateness of a deadline on a core
    that waits in a call is the round trip of that call's records,
    to be measured under KVM in the hardware layer's step; the
    other calls that end a wait read through for `Suspend`'s order
    (none has it); time at a low rate in the walk of every call
    (`every_call_among_three_cores_meets_deadlines_alike_in_both`).
  - **The clock in the hardware layer (mine, 2026-12-23; not
    reviewed).** Hal spec §10x: each core's timer in TSC-deadline
    mode at vector 0xf1, `Hardware::timer` writes the count,
    `retime` is the interrupt a record sends, the kernel is told
    the time at every entry, the `Wait` trap's deadline is in R10.
    13 of 13 planted faults found in `hal` and `kernel`, one in
    the image by the boot test (160 checks). Under KVM on the box:
    160 of 160 three times; the 200,000-message storm that was
    owed passed 42, 39 and 22 messages. Owed: the rate page
    (C-T-2), the lateness of C-T-6 measured, a timer where
    TSC-deadline is absent.
    **Reviewed 2026-12-23 (of 2ae3dd4): nothing High; the storm
    numbers settle C-H5-31 (what passes does not grow with the
    storm).** **C-T-7 (Medium, open, before any native boot):**
    AMD processors have long lacked TSC-deadline mode; KVM
    emulates it, so the box's runs say nothing of the Zen 5
    itself. The boot refuses a processor without it today
    (`Feature::TscDeadline`), which is a refusal and no timer: the
    one-shot timer of the local controller is needed before a
    native boot, and the host's `/proc/cpuinfo` is to be read for
    `tsc_deadline_timer` at the next run on the box. With it, the
    fence a processor needs between the mode's write and the first
    count (as Linux has it). **C-T-8 (Medium, open, a gate on
    suspend):** the kernel keeps the highest count it was told, so
    a counter that starts again at resume would stop the kernel's
    time until it passes the old value; before any resume path
    exists, the kernel's time is the counter plus an offset set at
    resume (C-T-2's offset, for each core). **Built 2026-12-24,
    not reviewed** (hal spec §10x "A counter that began again"):
    `Machine` adds an offset to the counter for all the kernel is
    told of time and takes it off what it writes to the deadline
    register; `columen_kernel::jumped` sets it from what the
    kernel had counted and writes the rate page again. Host tests
    in hal and kernel, 5 planted faults found. Left to the suspend
    path: a caller, one counter value for every core, and programs
    taking their deadlines from the page's offset.
    **Reviewed 2026-12-24 (of d539e7d): nothing High; C-T-11
    closed** (0.20 to 0.25 ms in §8, zeroing in steps deferred; the
    2 MiB zeroing on a real machine, and whether `rep stosb` or
    non-temporal stores change it, is on that list). Sleep time not
    counted is right for waits and budgets, and the ABI says a
    deadline does not pass during sleep. **C-T-12 (Medium, the
    reviewer's; built, not reviewed):** a program may have read a
    count past what the kernel was last told, so resuming at the
    kernel's time could show it time going back. `jumped` takes the
    last count read before the sleep and goes on from the later
    (test: a reading 300 counts past the kernel's; plant found).
    The sum of counter and offset is asserted not to saturate in a
    debug build. The check of each core's counter at its start is
    written as the resume path's contract. Taken now: the two
    timeouts that are no count are named in the ABI (`NO_WAIT`,
    `FOREVER`) and the register's text says a register left as it
    is waits until whatever is in it (Low). A timer that fires
    with nothing due is covered (kernel test "fires early", the
    walk's `expired_for_nothing`); the timer's and a device's
    interrupt both in service where a core waits is answered in
    the image's loop, timer first, and is checked by no test on
    the host (owed: a boot test case).
    **C-T-12 closed by the reviewer 2026-12-24** (of b27bde5).
  - **The message traps (mine, 2026-12-24; not reviewed).** `Send`,
    `Recv`, `Call` on an endpoint and `ReplyRecv` are traps of a
    thread now, each with the deadline register (kernel spec §6.1.2
    "As built by the traps"; core spec §4h; hal spec §10za). What
    the reviewer asked to see, and where it stands:
    (1) *bounded before buffered*: a trap carries the six words of
    the registers and no capability; a header that counts more
    words or any capability is refused with `Unsupported` before
    anything is kept, since no thread has a buffer yet. The words
    are kept in the caller's own thread object, six at most.
    (2) *a refused send changes nothing*: no capability travels by
    a trap yet, so the two passes of `core/src/wait.rs` are not
    reached from here; the host test compares the kernel's memory
    across a refused `ReplyRecv`.
    (3) *registers on another core*: an answer's words are written
    to the waiting thread's object under the lock and reach its
    registers when its own core takes it (`settle`, `deliver`),
    never from the core that answered. The boot test makes 100
    calls to a server on another core.
    (4) *deadlines*: a call's deadline holds from the queue through
    the wait for the answer; an answer after `TimedOut` gets
    `ReplyUsed` and changes no word (host test); model and kernel
    walk side by side with deadlines (11 planted faults found).
    (5) *`ReplyRecv` refused in its second half*: the status has
    `REPLIED` (bit 32) beside the error, the caller has its answer
    (host test).
    (6) *a Reply object deleted during a call*: as before this
    step (the model's and lockstep's tests of K4); no trap-level
    test of it was added.
    12 planted faults in the trap path and the delivery, 12 found
    (one only after the test was given a server with a deadline of
    its own). Not built: capabilities by a trap, the buffer for
    more than six words, the bound notification of `Recv`, a
    badge other than nought through `Mint` in the boot test.
    **Reviewed 2026-12-24 (of 65d3a56): nothing High.**
    **C-IPC-1 (Low, the reviewer's; built):** the message was held
    in a field of the kernel between `offer` and the call that
    took it, safe only by care. It is an argument of `call_until`,
    `send_now` and `reply` now and the field is gone.
    **C-IPC-2 (Medium, the reviewer's; built, not reviewed):**
    nothing compared message words, and words that reach the wrong
    thread are a leak. The lockstep harness tags every message with
    its sender and its number and compares what every thread
    carries after every step (core spec §4h); six of seven planted
    faults found, among them the two asked for (a receiver left
    with the message before, a cancelled caller's words kept); the
    seventh was a line that did nothing. A thread's words go when
    its wait ends (`leave_place`), which the check covers.
    Point 6 has its test at the traps: the server deletes its Reply
    capability while it holds a caller, and the deleting call is
    back with the caller able to run and `PeerGone` its answer.
    **Reviewed 2026-12-24 (of 51ef626): C-IPC-1 closed; C-IPC-2
    closed for the worlds without cores.** Owed (Low): in the
    worlds with cores the hardware stand-in records the words
    `deliver` writes and compares them with the tag expected for
    that thread. **Built (not reviewed):** the stand-in notes for
    every `deliver` the thread, whether the answer was an error,
    and the words the thread object held; after each step they are
    compared with what the harness says is due to that thread
    (`after_step`). The walk with deadlines must see more answers
    with words than it has worlds (226 in 150); four planted faults
    found by that walk alone. The design note for the message
    buffer is kernel spec §6.1.3, **reviewed 2026-12-24: nothing
    High, go ahead**, with three points to build in: one frame as
    the buffer of both sides (define and test), a copy in a single
    pass that reads nothing back from the buffer (plant: the header
    read again at the meeting), and ABI text that a caller keeps
    its buffer while it waits. Answers: refuse and never cut short;
    2 KiB under the lock is fine and is counted in the longest
    hold; capability names in registers if they fit.
  - **The message buffer and capabilities by a trap (mine,
    2026-12-24; not reviewed).** Kernel spec §6.1.3 "As built",
    core spec §4i, hal spec §10zb. The review's points as built:
    one frame as both buffers is allowed and nothing is copied
    (seen in both walks); the copy is one pass with the count from
    the header kept in the thread object (the plant that reads it
    again from the sender's buffer is found); the ABI text says a
    caller keeps its buffer while it waits. Capability names are
    in the buffer, read once: x86-64 has two registers free, not
    three. What the comparison with the model found while it was
    built: the kernel assumed that emptying any slot of a thread
    ends the thread's revoke, which is not so for the buffer slot
    (`Corrupt` in the random walk; fixed in `set_own`). Planted
    faults: 16 of 16 in model and core, 10 of 10 in the traps.
    **Asked of the review:** losing a buffer ends no wait and is
    judged at the meeting (only `SetIPCBuffer` cancels); a
    receiver with no buffer names no slots and accepts by the
    default; `NotAccepted` for the sender whose receiver has no
    buffer, `NotConfigured` for the one who has none itself.
    **Reviewed 2026-12-24 (of 30e81d57): nothing High; the
    questions are answered with "fine"; the Low on C-IPC-2 is
    closed.** **C-IPC-3 (Medium, the reviewer's; built, not
    reviewed):** a thread's buffer slot was told from a frame
    capability in a CNode by inference (a frame, no access
    recorded, a non-zero word), so a frame slot whose mapping word
    had no access and named no thread would have been `Corrupt`,
    which stops the kernel, on a path a program reaches. Fixed as
    the review preferred: the slot's word has a bit of its own
    (`slot::HELD_BUFFER`), a frame slot without it is never read
    as a thread's, and the unit test
    `only_the_buffer_bit_makes_a_frame_slot_a_threads` writes
    eight mapping words without the bit (none is a fault) and one
    with it that names no thread (a fault); it fails on the first
    build. The review's test for point 1 (a waiting receiver whose
    buffer is revoked is not handed a long message, the sender has
    `NotAccepted`, no word is written) is the last part of the
    traps' host test.
  - **Faults as messages (mine, 2026-12-24; the design
    reviewed, the build not).** Kernel spec §4.3a, core spec §4j,
    hal spec §10zc. **C-F-1 (Medium, the reviewer's, on the
    design; built):** the error code of a page fault at a kernel
    address would tell a program, through its handler, whether
    the kernel has a page there. The message carries a fixed code
    for every address at or above the end of the programs' range;
    the host test compares four such addresses with different
    error codes from the processor and the last address a program
    has, and both off-by-one plants are found. **Changed from the
    reviewed note, with the reviewer's agreement:** the fault
    endpoint is a slot address in the thread's root CNode, looked
    up at each fault, not a capability in a slot of the thread
    (that slot could have held the last capability to an endpoint
    with waiters). The reviewer's two conditions are in §4.3a and
    in the ABI's text: the kernel's mark says a message is a
    fault and nothing about whose, which the badge says; and
    where the name must not be changed by the cell, a supervisor
    keeps the slot out of its reach. A thread stopped for want of
    an endpoint keeps no message. What the comparison with the
    model found while it was built: nothing in the kernel code; a
    mismatch in what a fault's wait accepts (the harness and the
    kernel spelled "everything" differently; a fault now accepts
    nothing in both). Planted faults: 17 of 17 in model and core
    (five were missed at first: two were lines with no effect,
    now removed; one needed a check that a thread owed nothing
    carries no message; two needed a revoker that faults in the
    walk), 9 of 9 in the entries. **Asked of the review:** the
    build; whether `Preempted` from the fault path (the thread
    simply faults again) can be made to spin by another cell that
    keeps feeding the endpoint receivers that must be sent away.
    **Reviewed 2026-12-24 (of 5bca2269): nothing High; C-F-1
    closed; the spin is no worse than for a call.** **C-F-2 (Low,
    the reviewer's; built, not reviewed):** after `SetRoot` the
    old address was read in the new CNode; `SetRoot` now forgets
    it (model, core, the walk; two plants found). **C-F-3 (Medium,
    the reviewer's; checked, test built, not reviewed):** no
    program may reach a kernel vector by an interrupt instruction.
    Every gate was already for the kernel only, the breakpoint's
    too (the reviewer expected that one open; kept closed, the
    one-byte breakpoint is a protection fault with error code 26:
    asked). Boot test `int-every-number` and four exceptions made
    on purpose; which exceptions a program can cause at all is
    listed in kernel spec §4.3a. **Reviewed 2026-12-24 (of
    123fad8f): C-F-2 and C-F-3 closed; the breakpoint's gate
    stays closed.** The Low of mine (alignment checking in CR0
    left as the loader had it) is built as the reviewer chose:
    a known bit, clear; vector 17 cannot come from a program.
    **C-R-2 (Medium, the reviewer's; checked, test built, not
    reviewed):** a program may run with the flag that opens its
    memory to the kernel, and gates do not clear it. The call
    mask holds it and the one entry path clears it (both were so);
    now the image stops if it ever finds itself with it, the test
    program enters by a call, a fault and a timer's interrupt
    with it set, and the plant (the clearing instruction removed)
    stops the machine. Hal spec §10ze. **Reviewed 2026-12-24 (of
    1b2b83aa): closed, and the alignment Low with it.** Asked and
    built: the image build refuses a kernel that holds the
    instruction that opens program memory.
  - **A receiver bound to a notification (mine, 2026-12-25;
    reviewed at d749208e, no High).** Kernel spec §6.3a, core spec §4k, hal spec
    §10zf. The thread is bound by an address; a receive takes
    bits that are there before any caller; while it waits it has
    the notification's one place; a signal ends the receive under
    the kernel's mark; every other end frees the place; unbinding
    is one step. Model, kernel proper, lockstep walk, entries,
    boot test. 21 of 21 planted faults. **Asked of the review:**
    bits before callers (a flood of signals can keep a server
    from its callers: is that the server's own matter?); a
    receive refused outright when the bound address leads
    nowhere; the mark alone telling an answer from a message.
    **Answered:** refused, not deaf, is right; a rebind taking
    effect at the next receive is fine and is now said in the
    ABI; the mark is safe only if no program can set it, which
    the host test now shows for `Call`, `Send` and `ReplyRecv`
    and the ABI's test pins. **C-N-3 (Medium, the reviewer's;
    built, not reviewed):** bits gather, so a holder of the right
    to signal needs only one bit between each two receives to
    keep every caller out for good, and servers hand that right
    to clients. Built as asked: after a receive answered at once
    with bits, a caller that waits is met first and the bits
    wait one receive (one flag in the thread object); model test
    and host test with a signal before every receive, the caller
    met by the second; the walk compares the flag and counts
    such turns. The walk also counts signals from the receiver's
    own core (the reviewer's weak point).
  - **Passive servers: lending a SchedContext over a call (mine,
    2026-12-25; the rule reviewed before and during the build,
    the build not reviewed).** Kernel spec §6.2a, core spec §4l,
    hal spec §10zg. Step 1 of two: lending and its return; no
    timeout message yet. 23 of 23 planted faults.
    **C-L-1 (the reviewer's, before the build; built, the answer
    read and agreed):** time taken from a thread that runs on
    another core must stop it there first. Built so that the one
    path that is not a call (a lender's deadline) fires on the
    core where the server runs: the deadline is kept on the lent
    SchedContext's core and moves with it, a lender is bound to
    no other time meanwhile, and the timer's entry stops what its
    own core runs. The walk failed with `RunsStopped` before this
    and finds each part removed.
    **C-L-2 (the reviewer's; built, agreed):** a link that
    outlives its object. The stack is at most 8 deep and the step
    that ends a lending clears every link above it, so none is
    left; the model test deletes a Reply object two deep and
    retypes one in its place.
    **C-L-3 (High as a gate, the reviewer's; OPEN, gate in
    force):** the receiving half of a passive server's
    `ReplyRecv` can be made to come back `Preempted` by any
    client that queues more unservable callers than one entry
    sends away; the server has given the time back and never
    receives again, for every client. **Gate, also in kernel
    spec §6.2a: no passive server on main serves an endpoint an
    untrusted cell can call until step 2's emergency
    SchedContext covers this case.** Step 2 must also bound it:
    sending away is charged to the emergency SchedContext, which
    goes on from the head of the queue in its next period; test
    with ten times the per-entry bound of unservable callers
    ahead of a good caller, served within a bounded number of
    periods.
    **Reviewed 2026-12-25 (of 60376f5a): no High; the gate in
    force is the right state for main.** Asked and built: a host
    test of the kernel at the depth limit and one more (3 of 3
    plants); deletion of the holder in the walk; the walk counts
    lending to a thread whose registers another core has, and
    maps and unmaps in the servers' space. On the extended
    registers: one owner word covers general and extended state,
    saved and loaded together; the plant (take while another
    core owns them) is found by the directed test of C-S1-2 and
    by no walk, because every other path is a record answered
    first or an idle core that has saved. **Not reviewed: these
    answers.**
    **C-L-5 (High, mine, found by the walk once it mixed in a
    core's other calls; fixed, not reviewed):** a lender's
    deadline followed the SchedContext when `Configure` moved
    it, but the thread that has the time runs on where it ran;
    the timer on the new core then ended the lender's call and
    took the time from a thread another core was running, with
    no record (`RunsStopped`). Was on main from 60376f5a, under
    the C-L-3 gate. Now the deadlines follow the thread, at each
    take. Old rule in both model and kernel: the walk fails;
    either side alone: the walk fails.
    **C-L-4 (Medium, the reviewer's, on the design of step 2;
    OPEN):** with the reserve and no timeout message, a client
    that cuts every call short makes the server finish each dead
    request at the reserve's rate, and real callers queue behind
    it: one client can throttle all to about that rate. Bound to
    state: per dead request, at most its remaining work at the
    reserve's rate. Closing it needs the timeout message or a
    signal the server can poll. Until then: passive servers for
    trusted cells, and for app cells only with the reserve sized
    for it.
    **Reviewed 2026-12-25 (of b68cb0bd): the C-L-5 fix is right.
    C-L-5 was found by the model's invariant in the walk, under
    the C-L-3 gate, before any app cell could use a passive
    server.** Its three checks, built: the take's bound counts
    the up to eight lenders' deadlines it moves (core spec §4m);
    the passive walk counts a holder that is only queued on its
    new core while its lender's deadline is on the old one, and
    must see it; this wording.
    **Step 2, the reserve (built 2026-12-25; not reviewed).**
    Kernel spec §6.2b, core spec §4m, hal spec §10zh. C-L-3 is
    answered for a server with a reserve: it is never left with
    no SchedContext and no wait. Departures from the reviewed
    note, for the reviewer: a link, not a thread slot;
    `SchedContext.Unbind` takes it away; one rule in place of
    three cases, which also covers a server woken by a message
    that is no call; the dead request's answer is `ReplyUsed`,
    and a `ReplyRecv` refused so has not received (a server
    makes a `Recv` next). 29 planted faults, all found: four
    escaped the first tests (the depth limit for a receiver on
    its reserve, two reserves meeting, lent time nobody holds as
    a reserve, a revoke not given up) and have tests now; one
    (a queue joined and left in one entry counted as gained)
    needed the lending walks four times as long. The reviewer's
    tests: reserve then a caller on another core (counted in
    the walk); 20 unservable callers at 2 an entry ahead of a
    good one (model; not through the traps, where it needs more
    than 32); sent-away callers stay sent away when the entry
    that meets the good caller comes mid-way (same test).
    **Reviewed 2026-12-25 (of 8082a0b2): no High. C-L-3 is
    CLOSED for servers with a reserve; the gate stands for
    servers without one. The C-L-5 checks are closed. C-L-4
    stays open, and beside it now: a passive server pays from
    its reserve for every Send and Signal it accepts (kernel
    spec §6.2b).** Asked and built: the wording on taking a
    reserve back; a receive cut short on the reserve through
    the traps (33 unservable callers, the entry bound as it
    is); the reserve's budget ending mid-work (model).
    **C-L-6 (Low, the reviewer's; built, not reviewed):** a
    `ReplyRecv` whose answer found nobody was refused whole, so
    a server loop that only made it again would spin on its
    reserve. Now the receive half is made all the same; only
    the server's own errors refuse the whole. Host tests (a
    dead caller, then one `ReplyRecv` that meets the next) and
    the boot cases follow; the line taken out fails three host
    tests. **Reviewed 2026-12-25 (of c6f2fb5f): C-L-6 closed,
    the two tests closed.**
    **C-L-4, step 3 (built 2026-12-25):** `Reply.Meeting` and `Reply.Lost`, kernel spec
    §6.2c. A server asks whether its caller is still there and
    drops a dead request; the bound becomes the work between
    two questions. **C-L-7 (Low, the reviewer's; built):** the
    answer is the number of the meeting, not yes or no, so a
    Reply object reused for a later caller is not mistaken for
    the request that died. Departures for the reviewer: the
    number is read by the question, not delivered with the
    receive (no register is free in an answer); the count of
    dead requests is `Reply.Lost`, not a status flag (a receive
    that succeeds answers 0, at once or later from the hardware
    layer). 15 planted faults, all found. **Reviewed 2026-12-25
    (of 2a9e94b7): C-L-4 closed as a kernel finding, C-L-7
    closed, both departures accepted.** The gate now reads as a
    rule for the server (kernel spec §6.2b): a passive server
    may serve app cells when it has a reserve sized for the
    Sends and Signals it accepts, and it asks `Reply.Meeting`
    at its cheap give-up points. The root task's design keeps
    it. At the reviewer's ask the two questions are steps of
    the lockstep walks (asked with a caller there, with one
    lost, and refused).
    **C-L-8 (Medium, mine; fixed 2026-12-25; reviewed
    2026-12-25 of 9ae1f453: closed, and C-L-9 with it, nothing
    to reword. Low owed: the directed test's case among cores,
    with the lender's deadline following a nested caller that
    is sent away, when a walk's world has room for it):** the new steps changed the walks' order
    and a walk of three cores then failed. A receive that only
    looks, or is past its deadline, sent away the callers it
    could not meet and was then refused (`NotReady`,
    `TimedOut`): an error from a call that had changed
    something, against the rule of kernel spec §6.1.2 that
    `Call` and `Send` already kept by answering `Preempted`.
    The joined model of several cores drops a refused call's
    copy, so there the callers waited on, and model and kernel
    parted. First fix (main cd94854d, reviewed: right): the
    joined model kept the send-aways. Second fix, in its place:
    the kernel and the model answer `Preempted` for such a
    receive, as for a call, so "an error has changed nothing"
    holds for every call and the reviewer's C-L-9 (reword the
    rule for five calls) has nothing left to reword. Test
    `a_receive_that_sent_callers_away_is_preempted_and_not_refused`
    (the same receive made again is refused with the state
    equal). At the reviewer's ask the walks of three cores now
    put the endpoint's capability aside while callers wait and
    receive by the other slot, mostly only looking: the old
    code planted back in the kernel, or in the model, fails
    five walks. The walk with a bound notification has no slot
    to spare and does not. A server on lent time, queued in a
    call of its own and sent away by another's receive, is a
    directed lockstep test
    (`a_server_on_lent_time_sent_away_from_its_own_call_goes_on_alike_in_both`),
    not a counted case of the passive walk: that world has
    three threads and no slot for a third Reply object, which
    the case needs. It is without cores, so it does not show
    the lender's deadline following (C-L-5). **That case
    among cores, built 2026-12-25 (reviewed 2026-12-25 of
    6c1a211d: closed; the chain of two lenders it asked for
    is below):**
    `a_server_on_lent_time_sent_away_among_cores_takes_its_lenders_deadline_along`,
    with queues, a thread on each of three cores, directly
    and by traps. The client's call has a deadline; the lent
    time is then put on core 1 while the server runs on
    core 0; the server calls on through a copy that goes and
    is sent away by the third thread's receive. It is then
    in core 1's queue with the lender's deadline still on
    core 0 (the state C-L-5 was about); core 1 takes it and
    the deadline comes along and is armed there; at the time
    core 0's timer fires for nothing and core 1's ends the
    call, the client has its time back and core 1 runs it,
    the server has none. Plants: the kernel leaves the
    deadline behind at the take, the model does, both do:
    all found (the third by the test's own assertions).
    **Two lenders in a chain (reviewed 2026-12-25 of
    89f7677c: closed):**
    `a_server_two_calls_deep_takes_both_lenders_deadlines_along`.
    A client calls a passive server, which calls a second,
    with deadlines of 50 and 30; the time is put on core 1;
    the second server's own call ends at its deadline on
    core 1's timer (the world has no fourth thread whose
    receive could send it away, so this differs from the
    reviewer's wording) and core 1 takes it: both lenders'
    deadlines are on core 1 after that one take and its
    timer is set for the earlier. Core 0's timer fires for
    nothing; core 1's ends the inner call, the first server
    runs there with the client's deadline armed; then that
    ends the outer call. Plants: only the nearest lender's
    deadline moved (kernel, model, both) and only the
    outermost (kernel): all found.
    A fault report
    never answers an error after send-aways: `Preempted`
    passes through it.
    **C-L-11 (Medium, the reviewer's, on C-L-10; part one
    built 2026-12-25 and reviewed: accepted; part two built
    the same day, not reviewed):** C-L-10 lived in the trap
    layer, which no check among cores runs. Part one, built:
    `run_unsettled` looks for threads that other cores can no
    longer run after a refused call as well, and a refused call
    that left one is the kernel's own fault and stops the
    machine ("no refusal follows a removal"), where before the
    thread ran on untold. So the shape of C-L-10 cannot recur
    silently in another trap, and `Pending.late` is a choice
    about the status word. The same directed test plants it: a
    call that answers and then returns an error is `Corrupt`;
    with the old wrapper it is a plain refusal. Part two, as
    the reviewer set it out (several machines over one kernel,
    one for each core): `columen/kernel/tests/boot.rs` has a
    world of three threads on two cores with a machine each
    (`two_cores`), the directed case of C-L-10 through
    `entered` and `waited`
    (`an_answer_from_another_core_stops_the_server_before_the_call_returns`:
    core 1 waits, core 0 is interrupted and stops the server,
    then the status is the receive's error with `REPLIED`),
    and a walk, `the_traps_among_two_cores_never_stop_the_machine`:
    120 worlds of 250 steps, about 12,900 traps (Call, Recv,
    ReplyRecv with deadlines of nought, soon and never, Yield,
    the server's time unbound and bound, Suspend, Resume) and
    interrupts (the other core's and the timer's), with time
    passing; 64 calls waited for the other core, 278 answers
    had a refused receive. It compares with no model: the
    kernel's own stops are its checks, and it asserts that it
    came through those states. With the old `ReplyRecv` planted
    back it stops in world 5. Weak points: no model beside it,
    so a wrong answer that breaks no kernel check passes; two
    cores and three threads; no Signal or notification in it;
    one endpoint. **Reviewed 2026-12-25 (of 9bb729fa): C-L-11
    closed.**
    **C-L-12 (Medium, the reviewer's: give that walk an
    oracle; half (b) built 2026-12-25, not reviewed; half (a)
    owed):** (b) the walk keeps each thread's registers across
    entries (an interrupt finds them as they are; the core
    leaves for the thread before each look) and checks what
    every trap left: each message carries a tag of its own in
    two words; a receive that met a caller must show the badge
    and the tag of a call that was made and that no receive
    had before; a call that came back with nought must show
    the tag of the answer that was sent to it, by the trap
    that made the Reply object let its caller go, and a call
    with an answer sent must not come back with an error. A
    thread stopped before its trap was made is told from one
    whose trap was made by its instruction. Four wrong
    deliveries planted in the kernel proper (no words from the
    queue, badge nought, an answer without words, no words at
    a waiting receiver) are each found in the first world.
    **Reviewed 2026-12-25 (of 21f4a2af): half (b) closed with
    one change, built the same day and not reviewed:** the walk
    keeps its own record of the call the Reply object holds,
    from the tag the receive showed, and an answer must go to
    that call (315 of 330 answers; the other 15 went while a
    receive that had met a caller was not yet looked at, where
    the record is behind and the check is waived). What the
    kernel says of the Reply object stays as the second
    source. The record cannot say that a caller was dropped
    unanswered: a caller's own deadline does the same, and
    only the model (half a) knows the time. The label and the
    length of every message received and every answer are
    checked too. **Reviewed 2026-12-25 (of ab2ed4f2): closed,**
    with two plants asked for and run: a header that says one
    word more than the message has (in the hardware layer's
    delivery) is found in the first world by the header check;
    an answer written to the first queued caller in place of
    the held one is found in the sixth, by the receive check
    ("received a call nobody sent": the queued caller's own
    message was overwritten).
    Half (a), how it is to be built: not by reading a booted
    kernel back into a model state (the lockstep run compares
    a kernel and a model that were made alike, by a map from
    the model's objects to the kernel's; it has no reader of
    an arbitrary kernel), but by putting the traps into the
    lockstep run: `columen_kernel::call::entered` is generic
    over what it asks of a core's hardware (the trait
    `Enters`: the time, the entered thread's registers, the
    end of an interrupt, two reads for devices), so the
    lockstep's own hardware can stand under the real trap
    code, and a cored walk there can make its message calls
    as traps with the model beside them and the whole
    comparison after every step. **Reviewed 2026-12-25: the
    plan agreed,** with conditions: the booted walk and its
    oracle stay (they alone see the hardware layer's machine
    under the trap code, the state a boot makes, and the real
    bounds); budgets small in the lockstep run; the place
    where a step's records are told stays in the kernel
    proper. The trait is on main (cb47032c; no change of
    behaviour).
    **Half (a) built 2026-12-25, not reviewed.** A world of
    the lockstep run can make its `Call`, `Recv` and
    `ReplyRecv` as traps: the registers set as the ABI says
    (every message register set, those past the header's
    count with words that are nobody's), the trap from the
    threads' trap page, `call::entered` over the harness's
    hardware (the registers are the hardware layer's own
    machine's, which is told everything), the model beside
    it, the whole comparison after every step, and what the
    trap came to read from the thread's registers as the
    thread would read it. A trap that waits is looked at
    again by `call::waited`. The steps of one entry are 4
    there (`Enters::steps`; a machine gives 32). Five walks
    among three cores run so (plain, passive servers,
    reserves, bound receivers, beside faults: about 9,000
    traps), and the directed test of C-L-10 runs by traps
    too. Seen and asserted in the passive walk: done,
    refused, preempted, a thread stopped before its trap, a
    trap that waited for another core and was looked at
    again, an answer that went with the receive refused.
    Plants in the trap code, 8 of 8 found: words past the
    count kept; C-L-10's rule gone (by the directed test
    only: the status reads the same, and the kernel stops
    only where the answer took time from a thread elsewhere,
    which the walks did not meet with a refused receive); a
    stopped thread's trap not rewound; `ReplyUsed` refusing
    the whole; `Preempted` told as done; the timeout
    ignored; `REPLIED` not said; the receive half given the
    endpoint's slot as its Reply.
    What it does not check, said plainly: a `Call` on a
    capability that is no endpoint is a method and is not
    made by a trap there; long messages are not made by traps
    (a thread with a buffer accepts what its buffer says,
    and the harness does not write that word yet); `Signal`,
    `Wait`, `Send`, `Yield` and the faults themselves are
    not traps there yet; the depth bound of 8 is the
    kernel's own in both. The hardware layer's machine gives
    the trap code its part in one small test
    (`the_machine_gives_the_trap_code_what_it_asks`).
    **C-L-13 (Low, mine; fixed 2026-12-25 as the reviewer
    ruled, the fix not reviewed):** one order of errors for
    every trap, written in the kernel spec §6.1.2 and in the
    ABI's `Error`: the thread's own state, then the
    capability named, then the arguments. The traps say
    `NotConfigured` for a thread with no root CNode (was
    `InvalidSlot`); the kernel proper's call and the model's
    look the capability up before they judge the deadline.
    The lockstep run asserts equal errors again for a call
    whose capability is not found. Plants: the old order in
    the kernel proper, and in the model, are each found by
    the walks; `InvalidSlot` back in the trap was found by
    nothing then. **Reviewed 2026-12-25 (of 9c2cbd43):
    C-L-13 closed,** with a test asked for and added the same
    day (not reviewed): a thread with an address space, a
    trap page and time but no root CNode makes `Call`,
    `Signal`, `Send`, `Recv` and `ReplyRecv` through the trap
    code, and each answers `NotConfigured`
    (`a_trap_of_a_thread_with_no_root_cnode_is_refused_for_that_first`
    in the kernel crate's boot tests); with `InvalidSlot`
    back in the traps it fails at `Call`. As it was found: the `Call` trap looks its
    capability up before anything else, to tell a message
    call from a method, so a call with a capability that is
    not found and a deadline of nought is refused for the
    capability; the kernel proper and the model judge the
    deadline first, and name a thread with no root CNode
    `NotConfigured` where the trap says `InvalidSlot`. One
    order should be written into the ABI. (Making the trap
    fall through to the message call was tried and undone:
    a method on an empty slot then answered with a
    deadline's error.)
    **Reviewed 2026-12-25 (of 50a416fb): C-L-12 closed.**
    Grown the same day (not reviewed): long messages by
    traps (before each trap the harness writes into the
    thread's buffer what it accepts: everything, into no
    slot; the walk with long messages runs by traps; plant:
    the accept word read from the wrong place, found) and
    `Wait` by traps (the walk with bound receivers, 285 of
    them; plant: its timeout ignored, found).
    **Reviewed 2026-12-25 (of 3ab61e13): closed.** Then
    `Signal` and `Send` (not reviewed): the joined model has
    them by the running thread with the capability named by
    an address (`SignalBy`, `SendBy`: the thread, its root,
    the lookup, then the call), apart from the signal of an
    interrupt, which names no capability and looks nothing
    up; the walks by traps use them (the sends of the
    long-message walk, the signals of the bound-receivers
    walk). Plants: a `Send` trap that does not say who sends
    (a long message is then refused or not copied), and a
    `Signal` trap that signals nothing: both found.
    **Reviewed 2026-12-25 (of 880f1a35): closed,** with a
    count asked for and added: what `Send` traps are refused
    with is counted by kind; the long-message walk asserts
    `NotReady`, `EmptySlot`, `WrongKind` and `NotConfigured`
    (it also meets `NotAccepted`), and `NoRights`, which no
    walk can meet since every capability there has every
    right, is in the directed test (a send through a copy
    that may only receive).
    Then the faults and `Yield` (**reviewed 2026-12-25, of
    effa7d0f: closed,** with faults where time is lent asked
    for next, below). A fault of
    the walk with faults is reported by the kernel's own
    code for it (`call::faulted`, a page fault with a fixed
    address and error code), and the words a handler
    receives are held against the message that code writes.
    Nothing is written to a faulting thread's registers, so
    the outcome is not read back: the model's is taken and
    the comparison after the step holds the kernel to it;
    what the code says of a thread nobody heard is held
    against the model (176 faults in the walk, 51 unheard).
    `Yield` is a trap wherever the model lets the core
    yield, likewise with the model's outcome taken. Plants:
    an unheard fault not told, the report's address and
    error swapped, a `Yield` that does not yield: all found.
    Not reached: a fault whose report the model refuses or
    makes wait for another core would be "unbuilt" in the
    trap code and stop the machine; the walks never met one
    (the harness would panic on it).
    Faults where time is lent (**reviewed 2026-12-25, of
    e89963e5: closed,** with a directed test asked for so
    the handler on its reserve does not rest on one seeded
    case: `a_queued_fault_report_is_received_by_a_handler_on_its_reserve`,
    directly and by traps; the two plants that touch it are
    found by it alone): three walks
    more, the passive-server walk and the walk with
    reserves with faults among them, directly and with
    every call a trap and every fault through
    `call::faulted`. A thread on lent time faults there more
    often than the rest. Counted and asserted: faults by a
    thread on lent time (43 in the passive walk), reports
    that lent the faulter's time to a handler (25), a report
    met by a handler on its reserve (1, in the walk with
    reserves: only a receive that takes the report from the
    queue can be made on a reserve), lenders whose deadline
    ended their call while a thread on their time waited
    with a report (4; 13 with reserves). A fault while the
    lender's deadline is armed on *another* core is counted
    and asserted to be nought: the deadline follows the lent
    time to the core its holder runs on (C-L-5), and a
    thread that faults is running; it was on the faulter's
    core all 43 times. Kernel and model agree in every walk,
    and no report came to the "unbuilt" stop: none was
    refused or left a record. Plants in the core's waits: a
    report met at once that lends nothing (found), one met
    from the queue that lends nothing (found only with
    reserves, as it must be: a receiver that runs without a
    reserve has time already), an answered report that
    leaves an answer (found).
    Capabilities in messages by traps (**reviewed
    2026-12-25, of aed2f0aa: closed,** with the limits
    ordered: two and three in one message first, then an
    answer that carries one, then deadlines; first of them
    below). A
    call or a receive of a thread with a message buffer
    that gives or takes capabilities is a trap: the harness
    writes the capabilities given (slot address and how each
    travels), the slots for those that come and the word
    that says what is accepted into the thread's buffer, and
    the header counts those given. The joined model's `Call`
    and `Recv` take what is accepted now (they were
    "anything"), so narrower accepts run beside the model.
    A walk aimed at it (the long-message walk with one slot
    kept free for what travels): 900 calls that name
    capabilities, 1,157 receives that name slots, 37 calls
    and 18 receives after which other slots hold
    capabilities, 19 of those with less than everything
    accepted, 14 calls refused `NotAccepted`. Plants in
    `given` and `taken` (slot and manner swapped, a copy as
    a gift, no slot named, slots read from the wrong words,
    the header's count ignored, owner never accepted, gifts
    always accepted, every kind accepted): 8 of 8 found.
    Two and three in one message (not reviewed). The walk
    makes nothing now: it uses the endpoint and a Reply
    object the world has in its root CNode, so three slots
    are free for what travels. Calls give up to three,
    copies and gifts mixed, now and then one source twice
    or a page table that is installed (refused by the
    checks of the handing over itself, after the receiver
    was asked what it accepts); receives name one to three
    of the free slots. Counted and asserted: traps after
    which two more slots hold a capability (23), three (7),
    calls with two or more refused (381), beside 46 calls
    and 28 receives that moved any and 43 `NotAccepted`.
    What a wrong capability delivered would be caught by:
    after every step each slot is compared between kernel
    and model for object, kind, rights, badge, birth stamp,
    zombie, holder, revoker and mapping, and each object
    for its parent, children and count of capabilities (the
    derivation is by object; a slot has no parent of its
    own). A refused call is held to the model's state, which
    a refusal does not change; the byte-for-byte check of
    the kernel's memory on a refusal is off in worlds with
    ready queues, as before. Plants in `hand_over`: only the
    first item asked whether it is accepted (found), the
    third item not checked before the first is handed over
    (found, once the installed table was among the gifts:
    it had escaped before), one source named twice allowed
    (found), what each copy adds to an object's count not
    added up (escaped in the walk, where no object comes
    near the end of its 32-bit count; I wrote here that only
    reading held that line, which was wrong: the core's unit
    test `copies_of_one_object_in_one_message_are_counted_together`
    sets the count to one below its end and finds the plant,
    checked 2026-12-25).
    An answer that carries a capability (not reviewed). The
    joined model's `ReplyRecv` takes one, copied whole,
    named by an address looked up after the Reply
    capability's and before anything is done; by trap where
    the thread has a buffer to name it in. In the same walk:
    147 such answers to a caller that waited for one, 30
    after which another slot held a capability, 100 that let
    the caller go with an error because it could not take it
    (C-K4-1: it named no slot, the slot was full, or it does
    not accept the kind). Plants: the trap drops the
    answer's capabilities (found); the caller that cannot
    take is told all is well (found); the answer does not
    ask what the caller accepts (found).
    **Reviewed 2026-12-25 (of 64fcd0d7): closed,** with
    one finding from what was seen while building it:
    **C-IPC-4 (Low, fixed).** The `ReplyRecv` trap dropped
    `Answered::WithoutCapabilities`: a server whose answer
    gave a capability away to a caller that could not take
    it was not told that it still had it. First build
    (c5ac76c2): status `REPLIED | CAPS_KEPT` (bit 33, the
    kernel's alone) and no receive made.
    **C-IPC-5 (Medium, the reviewer's, of c5ac76c2; fixed,
    reviewed 2026-12-25 of 4a3b2ae0: closed).** Leaving the receive out broke what
    C-L-6 secured: a passive server's answer gives the
    caller's time back, and the trap then returned it to
    user mode with no time. Without a reserve it stopped
    for good, set off by any client that accepts nothing.
    Now the receive is always made. The thread carries a
    flag (core: bit 59 beside its fault count, set by
    `Kernel::say_kept`; model: `kept`), the hardware
    layer's `deliver` says `REPLIED | CAPS_KEPT` beside the
    status of the answer it hands the thread, and the core
    clears the flag there. A receive that ends in the trap
    with an error or `Preempted` says the bits in that
    status and the flag is taken back. The joined model's
    `ReplyRecv` does the same, and the lockstep run
    compares the flag of every thread after every step and
    holds each such trap to exactly one way of telling
    (status, with an answer handed over in that entry, or
    still waiting). Boot test: a passive server with no
    reserve, a caller that takes nothing, an answer with a
    gift; the server waits, the gift is in its slot, the
    caller has `NotAccepted`, and the next call reaches the
    server with both bits and its message, once. The
    hardware layer's own test of `deliver` with the flag
    set and clear, which the reviewer asked for, is in
    `the_answer_of_a_call_that_waited_is_written_where_the_registers_are`
    (the plant that leaves the bit out fails it).
    **The registers' calls held to the model (2026-12-25;
    reviewed of 5c4b29c5: both conditions closed, C-IPC-6
    accepted; C-R-3 and C-R-4 below built the same day, not
    reviewed).** **C-R-3 (Medium if true, the reviewer's):**
    a serve unloaded asked-for registers whenever the core
    ran nothing, also in the middle of the core's own call.
    The trap layer writes a call's status only where the
    registers still are (`answer` in `kernel/src/call.rs`
    asks `registers_mut` and writes nothing when they have
    left), so nothing was written to a core as if they were
    loaded; but the status of that call would have been
    lost. Now a core with a record of its own open keeps
    what it has loaded; the ask is cleared and the caller
    asks again. Model the same; in the walk an asked core
    was in its own call 4 times; third part of the directed
    lockstep test; plant "gives them up in its own call"
    found. **C-R-4 (Low, the reviewer's):** the world for
    the escaped plant is built:
    `a_core_asked_for_registers_between_two_looks_takes_its_next_thread`
    (queues; two threads with nowhere to run stood down in
    one look, a ready thread behind them, the ask arrives;
    the serve saves and takes the ready thread with no
    interrupt or wake more). The plant is found by it: 13 of
    13 now. C-R-3 and C-R-4 reviewed of 8cfde9d4: closed.
    **C-R-5 (Medium, the reviewer's; design agreed, built
    2026-12-25, not reviewed).** A record that named a
    thread took its registers from a core waiting in that
    thread's own call: the call's status was then written
    nowhere, and the thread, started again, could be taken
    by a core and run past its trap while the call was
    still open. The reviewer's two remedies (answer
    `Preempted`, or wind the instruction back) would make a
    committed call twice. Built: a core with a record of
    its own open keeps the registers of a thread that
    still has a capability when it answers a record naming
    it (`stop_for`; joined model `Serve`); it stops running
    it as before. Of a thread with no capability left it
    lets go at once. Tests:
    `a_thread_stopped_in_the_middle_of_its_call_has_the_calls_status_when_it_runs_again`
    (direct and by trap: suspended mid-`ReplyRecv`, started
    again and refused by dispatch, registers `Busy` with
    the asking core not waiting, then the status `REPLIED`
    with the receive's error in the registers the core
    saves) and
    `a_core_in_its_own_call_lets_go_of_the_registers_of_a_thread_that_is_destroyed`
    (by Delete of the last capability and by Revoke of the
    memory it came from). Plants, 6: gives up as before
    (kernel; kernel and model); keeps a dying thread's
    (kernel; both; model alone); both keep it with the
    test's own look removed, which the joined model's
    `FreedThread` check finds after the step that frees the
    thread. All found. Reviewed of 32b2b708: closed, with
    two Lows, both built 2026-12-25: the same test has a
    third arm (Revoke of the memory of a CNode that holds
    the thread's only capability, where the thread still
    has a capability until the dying CNode's slot is
    reached) and a fourth (the core's own call deletes the
    thread whose registers it has: they go before the call
    waits). The plants that keep a dying thread's
    registers are found by the new arms too.
    (What follows is the entry as first written.)
     `Thread.ReadRegisters`,
    `WriteRegisters` and `ReadFaults` are in the model
    (`State::read_registers`, `write_registers`,
    `read_faults`; joined calls of the same names) and in the
    lockstep walk
    `the_registers_of_stopped_threads_are_read_and_written_among_cores`
    (three cores, handed threads and queues: 162 reads, 136
    writes, 93 writes refused for their words, 71 reads of
    faults, 23 calls answered `Busy`, all 23 made once the
    asked cores had served). The reviewer's two conditions:
    (1) `Busy` is never for good: the call sets a word in the
    block of the core that has the registers and interrupts
    it, once; that core's next serve saves them if it runs no
    thread. The walk serves only cores the kernel says were
    asked and fails if a `Busy` call names none or stays
    `Busy` after four rounds. (2) What a write stored is
    compared with the harness's own account of the cleaned
    registers, and the write goes through
    `columen_kernel::first::write_registers`. Directed tests:
    `registers_loaded_on_another_core_come_home_when_that_core_serves`
    (lockstep), `registers_on_another_core_come_home_when_it_serves`
    and
    `registers_are_the_owners_and_only_of_a_thread_that_does_not_run`
    (model). **C-IPC-6 (Low, the author's, fixed):** a
    write to a stopped thread dropped its answer and left the
    flag that has `CAPS_KEPT` said with the next answer, so
    the program the thread was made into would have been
    told of an answer it never made; the write clears it, in
    the model too. Plants, 12: no tell; asked and not
    interrupted; interrupted every time; no cleaning;
    refused words written; a serve that saves nothing; a
    serve that stays asked; a serve that takes a running
    thread's registers; the flag left; a running thread's
    registers read; the calling core's own not saved: 11
    found. **One escaped:** a served ask that does not
    settle. It differs from the model only when the asked
    core runs nothing, has not set its idle word and has
    registers loaded with no record to answer, which with
    queues is a core that stood down as many threads as one
    look may; no world reaches that. Owed. A thread in a
    fault's wait whose registers are on another core
    (built 2026-12-25, test only, not reviewed): the walk
    with faults reads and writes the registers of threads
    that wait with a report
    (`the_registers_of_threads_that_wait_with_a_fault_are_read_and_written_among_cores`).
    Its cores keep queues, and a core that finds nothing to
    run holds no thread's registers, so no such call is
    `Busy` there; that case is the directed test
    `the_registers_of_a_thread_in_a_faults_wait_come_home_from_the_core_it_faulted_on`
    (free dispatch: `Busy` and the faulting core asked and
    interrupted, the asking core not waiting, then read and
    written after it served, the thread waiting still).
    Plants, 5 of 5: the kernel refuses a thread in a fault's
    wait (directed; walk), kernel and model refuse it
    (directed; the walk by its count), the kernel does not
    bring a started thread's registers home.
    Reviewed of 77d57be3: closed. The reviewer's question
    after it, whether with queues a fault's own entry can
    wait for other cores with the thread's registers
    loaded: no. A fault makes its thread wait as a caller
    and may wake a receiver; it stops no thread that runs
    on another core and removes no mapping, so it opens no
    record. Asserted in every walk with faults (the call
    is never `Waiting` and the core does not wait after
    it). Positive control (the reviewer's ask, 2026-12-26):
    a plant in kernel and model alike has a fault stop the
    third thread as Suspend would. It ESCAPED every walk
    with faults at first, and that showed a gap of the
    walks, not of the assertion: their three threads' time
    is on core 0 from the world's making, so two cores
    hardly ever run threads at once there and no call of
    those walks waits for another core. The walk with
    registers now puts each thread's time on a core of its
    own (two or three cores ran threads at 91 of 409 faults
    that met a running core in the last run), and there the
    plant is found by the assertion.
    **C-W-1 (Medium, the reviewer's number for the gap
    above; built 2026-12-26, not reviewed).** The walks
    whose cores keep queues ran nearly everything on core
    0, so what they showed of cases among cores was thinner
    than stated. Built: (1) in half the worlds of every
    deadline and fault walk (17 tests) each thread's time
    is on a core of its own; the other half stays on core 0
    so that threads still meet on one core (signals from
    the receiver's own core and the like went to nothing
    with every world spread). (2) Every walk with queues
    counts the steps after which two cores or more ran
    threads and asserts a floor (`ran_together`, per
    thousand): deadline and fault walks 25 (seen 38 to 64;
    with the spread switched off 0 to 12, so all 17 fail
    the floor: its positive control); every call among
    three cores 25 (52); budgets 20 (40); queues that
    answer first 20 (44); queues 15 (31); time 8 (18);
    interrupts 4 (10). The last six were not respread:
    their generator moves time between cores itself.
    Restated floor: long messages copied, more than half
    the worlds (was more than the worlds). (3) the plant
    "a fault stops the third thread" stays in the runner
    (`faultopen`). The plants of the closed findings run
    again against the respread walks (2026-12-26, at
    b26c40f9; not reviewed): every plant of the runners
    that are still on this machine and whose tests include
    a walk with queues, 166 in all. Lending, reserves,
    receive and answer, the Reply object (four runners, 98
    plants, against every lockstep test named "alike in
    both"): 85 found, 3 have no place in today's code, 10
    escape the lockstep and are found by the test that
    first found them (model tests of depth and waits, the
    kernel crate's host tests: plants in the model alone,
    in the kernel crate or in the ABI, which the lockstep
    cannot see). Faults, traps, kept capabilities,
    deadlines with capabilities, faults on lent time,
    chains (runners as they were, 66 plants): 60 found, 4
    have no place in today's code, 1 ("a report met at once
    lends nothing") escapes the plain fault walk and the
    directed test and is found by both walks with lent
    time, 1 escapes everything, below. The two plants of
    C-L-1 (no follow at the take; kernel alone, both): 11
    and 19 lockstep tests fail. No closed finding reopens.
    **The walks with time, budgets and interrupts respread
    too, and the plants of C-T, C-S1 and C-B-3 rerun
    (2026-12-26, the reviewer's three asks; built, not
    reviewed).** (1) The same half-and-half spread (`spread`
    in the lockstep: every SchedContext's time on a core of
    its own in every other world) in the walks with time,
    budgets, interrupts, every call with deadlines, and the
    two with registers and queues. Steps after which two
    cores or more ran threads, in a hundred, before and
    after: time 1.8 and 6.0, budgets 4.0 and 6.9,
    interrupts 1.0 and 41, every call 5.2 and 24.5, take
    3.1 and 33.8, answer first 4.4 and 38; each walk asserts
    a floor a little under its share. No test failed for
    the spread: no sibling of C-L-14 came up (a budget
    charged on the wrong core, an overrun counted on a core
    that no longer runs the context, an interrupt's
    uncounted time crossing cores were looked for by the
    plants below). The plants, 124 in nine runners (clock,
    budgets in model and core, uncounted time, interrupts
    in model and core), against those walks: 91 found; 17
    had no place in today's code and 2 did not build as
    my runner paired them (these 19 re-anchored since:
    16 put where their rule is today and run against the
    lockstep and the model's tests of clock, budgets and
    interrupts, all found, by 2 to 40 tests each; two
    were older texts of plants that a later runner has
    and finds; one was a placeholder); 14
    escape the walks, and of those 8 are found by the
    directed tests that first found them (model tests of
    the clock, budgets and interrupts; the lockstep's
    directed test of a vector given again), 3 are
    equivalent (a filled budget that keeps its old period:
    a budget is filled only at its period's end or after,
    where the old period counts as none; a core not told
    of a thread that joined beside one that left, and an
    arrival that goes by the vector alone, both not found
    when they were written either), and 3 are these.
    **Lost since it was written, found again:** "the same
    words again make the budget whole" (core) failed the
    budget walk when written and failed nothing now, with
    or without the spread: the walk gave the same budget,
    period and core again too rarely. The walk now gives a
    context that has spent some of its budget its own last
    words again in a quarter of its configures, counts
    them and asserts the count; the plant fails it.
    **Two guard lines no test reaches:** in the core's
    `charge`, "out of time already: another core ran it
    out", and at a take, the core's uncounted time set to
    nothing. A probe that panics in either passes every
    test of the core, the kernel crate and the lockstep.
    I believe both cannot be reached since a call that
    changes whose time a core counts stops that core
    through a record first, and a core counts whenever its
    thread stops; both stay as guards, and the reviewer is
    asked to find a way in. (2) The seven plants with no
    place in the code: four re-anchored and found (a lent
    SchedContext bound again, 2 tests; a thread that has
    lent bound to other time, 12; a fault nobody can hear
    tells the faulter why, 9; a new root keeps the fault
    address, 7). Three guarded rules that later findings
    replaced: the follow at Configure (C-L-5 moved it to
    the take, held by the plants of C-L-1 and C-L-14), and
    "the server is told in the status that its answer's
    capabilities were kept" and "no receive after such an
    answer" (C-L-6 and C-IPC-4, C-IPC-5: the receive is
    made and the kept capabilities are said with it; held
    by the two plants of the kept-capabilities runner,
    both found). (3) **The open Low is closed by its test
    (mine; not reviewed): an answer to a fault report with
    more words than registers.** The plant "the kernel
    copies an answer's buffered words to a thread that
    waits with a fault report" escaped every test. The
    lockstep test
    `a_long_answer_to_a_fault_report_leaves_the_faulters_buffer_as_it_was`
    gives the faulter and the handler a buffer each and
    answers six reports, long ones among them: after every
    step the faulter's buffer holds what it held, its
    registers carry no word of the answer, and it has no
    answer. The plant fails it at word 0 of the faulter's
    buffer.
    **C-L-14 (High, agreed by the reviewer; first written
    here as C-L-13, a number already taken: a thread runs on with no
    time and nobody is told; mine, found by the spread;
    built 2026-12-26, not reviewed).** The lenders'
    deadlines were brought to the core of the thread that
    has their time only where a core takes a thread. A
    thread on its reserve that receives and meets a queued
    caller goes on at once on the caller's time: no core
    takes it, the caller's deadline stayed on the caller's
    core, fired there, took the time back, and the server
    ran on on another core with no SchedContext and no
    record or interrupt to stop it, until its next entry.
    Kernel and model had the same hole; the joined model's
    check (a core runs a thread that cannot run) found it
    in the first respread run of the walks with reserves,
    and the count "a fault while the lender's deadline is
    armed on another core", asserted never, came to 3.
    Fix: at the exit of a call after which the calling
    thread runs on, the lenders' deadlines of its time
    follow to that core (kernel `run_unsettled`; joined
    model `follow_here`). Plants, 2 of 2 in the walk with
    reserves: the kernel alone without it (the earliest
    deadline differs after a receive), both without it
    (the joined model's check). Both ESCAPE the walk with
    passive servers and no reserves: there a server that
    receives does not run. After the reviewer's attack
    (2026-12-26; built, not reviewed): the rule is an
    invariant of the joined model, checked after every step
    of the lockstep: no core runs a thread on lent time
    while a caller that lent it, at any depth, has its
    deadline on another core (`LenderElsewhere`). It holds
    in all 122 lockstep tests. The reviewer's four cases:
    (1) an answer in a chain and (3) a timer that ends a
    call in a chain make the next thread ready, and a core
    takes it; (2) a Call to a passive server likewise.
    There is no direct switch: a core comes to run a thread
    in two places only (the take, and the tests' dispatch),
    and both follow. (4) a caller that already has lenders:
    the follow walks the whole chain, tested. Directed test
    `a_thread_on_its_reserve_that_meets_a_caller_has_the_lenders_deadlines_on_its_core`,
    plain and two deep (the receiver meets a server that
    waits on a client's time: both deadlines come to its
    core; the deadline then ends the call there and the
    receiver is on its reserve again). Plants, 7 of 7: no
    follow at the exit, kernel alone and both, in the walk
    and in the directed test; only the nearest lender
    followed, kernel alone and both, in the directed test,
    and both in the whole lockstep. The invariant finds the
    plants that are in kernel and model alike at the very
    step. The count "a fault while the lender's deadline is
    armed on another core" stays, as a sample.
    Reviewed of c2692da9: closed. The reviewer's question
    after it: the check as first written let a core that
    has been told to stop the thread off the rule; what
    does a deadline do that fires in that window? There is
    no such window: with the exception taken out the check
    holds in all 122 lockstep tests, so it is unconditional
    now (2026-12-26, not reviewed). A lender's deadline is
    on the core that runs the thread from the step that
    core comes to run it, told or not.
    **Deadlines with capabilities (reviewed 2026-12-25 of
    359e10d6: closed).** The
    joined model's `Call` and `Recv` take a deadline, and
    the walk gives one to three in eight of the calls and
    receives that carry or take capabilities: soon, or
    nought (refused for a call, a look for a receive). In
    one run: 14 callers timed out in the queue with what
    they offered, which the comparison of every slot after
    every step finds in their slots still; 78 callers timed
    out after a server had met them; 15 receivers that
    named slots timed out. Plants: the trap's call with
    capabilities without its deadline, its receive without,
    and the model's call without: all found by this walk
    alone. **Reviewed 2026-12-25 (of 359e10d6): closed,**
    with one ask, done: the rule a program needs is in the
    ABI at `Transfer` (a capability given in a call is the
    server's from the meeting; `TimedOut`, `Cancelled` or
    `PeerGone` after it does not bring it back) and pinned
    in the boot test of long messages: a gift met, the
    deadline passes, the caller has `TimedOut`, the gift is
    in the slot the server named.
    Limit: an answer carries one capability, copied, never
    a gift.
    **C-L-10 (Medium, mine; fixed 2026-12-25; reviewed
    2026-12-25 of b84c2ee4: the fix is right):**
    found by putting `ReplyRecv` into the joined model as one
    call and into the walks of three cores (it was two calls
    there, so the walks never made the trap's own sequence). A
    thread other than the server that holds lent time answers
    through the Reply object, on another core than the one the
    server runs on: the answer takes the time back. If the
    receive half was then refused (`NotReady` for a receive
    that only looks, a wrong endpoint capability), the trap
    returned the refusal, and `run_unsettled` tells other cores
    to stop what they can no longer run only after a call that
    was made. So the server ran on with no SchedContext, on
    nobody's time, until its core next entered the kernel. Any
    cell with three threads and two cores could do it to
    itself, for uncounted time. Fix in `columen/kernel/src/call.rs`:
    after an answer that went the trap's call is made (`Ok`),
    and the receive's error goes to the status word aside
    (`Pending.late`), with `REPLIED` as before. Kernel spec
    §6.1.2. Test
    `an_answer_that_stops_a_thread_elsewhere_stands_when_its_receive_is_refused`
    (lockstep, three cores): the old behaviour planted back
    answers `NotReady` where the model waits for the other
    core. Weak points: the lockstep closure repeats the trap's
    few lines and does not run `call.rs` itself, whose hosts
    tests have one core; the walks reached "answer stops a
    thread elsewhere" once in a walk and never with a refused
    receive, so the directed test is the only cover; the same
    shape (work that takes from other cores, then a refusal)
    was looked for in the other traps by reading only: `Call`,
    `Send` and `Recv` answer `Preempted` after work (C-L-8),
    and no other trap has two halves.
  - **`Thread.ReadFaults` (mine, 2026-12-24; not reviewed).** A
    fault reported nowhere left only a count nobody could read.
    The call reads it and the address faults go to, into the
    caller's buffer, for the read right alone. Kernel spec §4.3a,
    hal spec §10ze. **Reviewed 2026-12-24 (of a9695a6b): no
    finding; two lines of wording asked for and written (the
    count is a side signal; it saturates).** The image build's
    check for the opening instruction: closed.
  - **The registers' calls (mine, 2026-12-24; not reviewed).**
    Kernel spec §4.3b, hal spec §10zd. By the caller's message
    buffer; a thread in a fault's wait may be read and written
    (its handler moves it on); S-1f built. 9 of 9 planted faults.
    Not in the model, said in TRUSTED. **Reviewed 2026-12-24 (of
    123fad8f): good; owed when a cell other than the first can
    call it: the image in the lockstep mock.**
  - **Budgets in the kernel code (mine, 2026-12-23; not
    reviewed).** `docs/spec/columen-core.md` §4f. Words in the
    SchedContext's body and in each core's block; a context out
    of time is a node of the core's tree of deadlines beside the
    waits; `count` at the start of `settle`. The comparison with
    the model found five things, three of them the model's (a
    waiting core charged in the middle of its call; a timer set
    at a touch of memory; the rule that a thread with a revoke
    can run, which a thread out of time need not). 21 of 22
    planted faults found; the one not found is named there.
  - **Review of 9db61c3 (reviewer, 2026-12-24; no High). C-T-7
    closed.** **C-T-9 (Low, built):** the lowest of three rates
    and rounding down set the timer early by the spread; now the
    highest, rounded up, the timer's count read after the
    counter's, agreement within 1/1024 (was 1/64), four rounds
    at most. Each arriving processor measures its own timer once
    against the boot processor's rate and is left out on a
    mismatch. `CPUID` as the fence is fine and is at the mode's
    write only. Owed from it: an image-level count of timer
    interrupts that found nothing due, with the plant "keep the
    lowest". On the long hold of the lock: three counters asked
    for; two are built (before the kernel proper is asked, in its
    answer): the long holds are in the answer, where a storming
    handler is switched off. Still to do: the event log emptied
    before the device test, and the old runs' logs read again.
  - **C-T-7 built (mine, 2026-12-24; reviewed, closed).** Hal spec
    §10z. `tsc-deadline` is not asked for any more; where the
    boot processor lacks it the cores' timers count down, at a
    rate measured three times at boot (within one part in 64,
    the lowest kept, else the boot stops), set so that they are
    late and never early. `CPUID` stands between the write of
    the deadline mode and the first count. An image that hides
    the processor's bit passes every timer test of the boot
    test; a planted fault hangs it. Not shown on a processor
    itself.
  - **C-B-6 (Medium, the reviewer's, 2026-12-26; reproduced
    and built the same day, not reviewed): a core in a call
    of its own charged a budget for a thread it no longer
    ran.** The reviewer found the way into the two guard
    lines I had called unreached (register, C-W-1). A core
    that waits in a call of its own does not count until
    the call is over, and counted then by the SchedContext
    it had taken its thread with. If the thread was stopped
    from another core meanwhile (C-R-5: the core stops
    running it and keeps its registers), the rest of the
    call was still taken from that budget; and if the
    SchedContext was then unbound, bound to another thread
    and run on another core, that thread paid for the first
    core's wait, as a false overrun where the budget was
    already spent. Reproduced in the lockstep before the
    fix (a probe in the guard fired). **Fix:** `stop_for`
    counts there and then when a core with a record of its
    own stops running its thread (`count_out`: charge by
    the words of the take, clear them); the joined model
    counts at the same step. **The two guards:** (1) "out
    of time already" in `charge` is reachable and right
    without any call that waits: a core asked to stop a
    thread runs it until it answers, the SchedContext can
    be rebound and run out on another core before that,
    and the late count must leave it where it is on the
    timer. It stays, with a comment that says so, and has
    a test now. (2) Counts left out at a take: `settle`
    counts before it takes and neither runs on a core with
    a record, every path that clears the count clears the
    counts left out with it, and `uncount` refuses a core
    that counts for nothing. The reset at the take is a
    check now and says `Corrupt`. Tests (lockstep, queue
    world, four threads):
    `a_core_in_its_own_call_counts_when_it_stops_running_its_thread`
    (three counts run, one left out, stopped in its call:
    two are taken at once and nothing is left out; the
    time goes to a fourth thread on core 1, which uses
    four of five; the first core's call ends three counts
    later and takes nothing) and
    `a_late_count_leaves_a_context_another_core_ran_out_on_its_timer`.
    Planted faults, 4 of 4 found: no count at the stand
    down in the kernel, none in the model, the count kept
    after it, the guard removed (`Corrupt` in the timer's
    tree). The walk with budgets fails for the first plant
    too, so it reaches a stand down inside a call; the
    second test's order (rebound and run out before the
    answer) only the directed test reaches. For the
    reviewer: C-B-2's rule "the
    context read at the take, whatever the thread is bound
    to by then" still holds for a core that is not in a
    call, where the time until it answers was really run.
  - **Three lenders in a chain, and a reserve at its end (owed
    since the test of two; not reviewed).** Lockstep
    `a_server_three_calls_deep_takes_all_three_lenders_deadlines_along`:
    a client calls a server that calls a second that calls a third,
    each with a deadline, the inner the earlier; the lent time is put
    on another core, which takes the third server, and all three
    deadlines are there in the one take, the timer set for the
    earliest; each call ends there in turn and the time goes back a
    step at a time. Run again with a reserve for the third server:
    when its caller's deadline takes the lent time it goes on with
    the reserve, keeps the core until it leaves it, is then taken by
    the core its reserve is on, and no deadline of a lender goes with
    it. Two planted faults, the walk over the lenders stopped after
    two in the kernel and in the model, are each found by this test
    and by no other of the 128 in that binary: no walk moves lent
    time three deep and has it taken.
  - **C-B-8 (the reviewer's question on that test; not a fault,
    tests added; not reviewed).** The question: when a caller's
    deadline takes lent time from a server that goes on with its
    reserve, no core takes the server anew, so does the core go on
    counting the lent time, which is another thread's by then, and
    never the reserve? It does not. What a core read at the take
    names the SchedContext (`Counted.sched`, object and birth), and
    `own_stops`, which `expire` calls after the timer's entry,
    stands the thread down where that differs from what the thread
    has now (`still_runs`): `stand_down` counts the lent time up to
    that moment, and the thread goes to the queue of the core its
    reserve is on, where it is taken and counted by the reserve's
    words. The joined model holds the same as an invariant after
    every step (`StaleBudget`, C-B-1: a core that runs a thread by
    words that are its SchedContext's no longer has been told). The
    test of three lenders now runs six ways, with a budget on the
    lent time, on the reserve, on both and on neither: the lent time
    has 180 of 200 left at the deadline 20 counts in and 140 at the
    end, the reserve its whole 5 when it is taken on its own core,
    and it ends there 5 counts later. Three planted faults, each
    found by this test: no comparison of what was counted in
    `still_runs` (6 tests fail), none in the model's `runs` (6), no
    `own_stops` at `expire` (11). Closed by the reviewer; what was
    left, the stay where neither time has a budget, is C-B-9.
  - **Zeroing a step a call, and C-Z-1 (the reviewer's, on the
    design note: would be High if built wrong; built so that it
    does not arise; the build not reviewed).** Kernel spec §3.4a,
    core spec §4p; closes what C-T-11 and C18-3 left owed. An
    untyped object keeps how far beyond its watermark its memory is
    zero; a `Retype` zeroes at most 64 KiB a call and answers
    `Preempted` until that covers what it would place; nothing is
    born before. C-Z-1: a smaller untyped object is not zeroed, so
    it is born with nothing clean, never with its size; the written
    lockstep test fills a frame with ones, deletes it, makes the
    same memory a smaller untyped object (the ones still there) and
    a frame from that, read zero in every word. The reviewer's
    other points, each built: device memory never zeroed and never
    `Preempted` (model test, and the lockstep holds a device
    range's clean to its watermark); clean is state of the model,
    compared after every step, and every word from the watermark to
    clean is read in the kernel's memory; the joined enumeration
    counts a `Preempted` `Retype` that left no more zeroed
    (`zero_idle`, none in 1,000 and more such steps with a step of
    a quarter page); the reset writes both numbers as one word, and
    a smaller untyped object's reset leaves its parent's alone.
    Planted faults, 13 of 13 found (`zero.py`): the reset leaves
    clean standing (in the kernel; in both); a step that zeroes
    nothing; one that leaves its last word; born a step early
    (kernel; both); a smaller untyped object born clean (both);
    `Preempted` with nothing zeroed (kernel; model, where the
    joined enumeration's count finds it); the gap skipped (kernel;
    both, found by the walk among three cores and the model's
    test, and since by a written test of the gap); device memory
    zeroed; zeroing before the destinations are checked. Root
    image: `retype-largest-frame` repeats the call and holds the
    answers to 31 to 63; the test image says the most one entry
    zeroed, 65,728 bytes, held by the smoke test to a step and a
    kilobyte. Not done: the measurement under KVM of the new
    longest hold; the Verus proof says nothing of clean (the
    placement it proves is unchanged); `MakeDomain` and
    `IssueHandler` in the model with a smaller step than the
    kernel's repeat inside one step, which only a test's step can
    show.
    **Reviewed 2026-12-26 (of 276951eb): C-Z-1 and the step closed,
    three Lows, each done.** (1) The 23-bit field: a compile-time
    assertion ties the two fields to `MAX_UNTYPED_BITS` and
    `MAX_RETYPE_BYTES`; the store already refused what does not fit
    (`Corrupt`, nothing written), now with a unit test of pairs one
    beyond the field, far beyond, below the watermark and beyond
    any object, and of the most that fits read back. (2) A written
    lockstep test resets an untyped object with clean standing over
    400 times, all its memory filled with ones before and after.
    (3) `columen/proofs/clean.rs`: the encoding round trip both
    ways, and `watermark <= clean`, clean below the headers and
    under 4 MiB ahead kept by the step, the making and the reset;
    six mutations rejected.
    **C-Z-2 (mine, found writing that proof; Medium; fixed, not
    reviewed): clean could stand where new headers are written.**
    Memory zeroed ahead for a larger object can reach up to where
    the next headers go; a call that then makes more small objects
    than that one would have takes its headers from there, and
    clean was left as it was: the model's invariant `clean +
    headers <= size` broken, and in the kernel header words inside
    memory called clean. No byte of anyone's was readable by it,
    since objects end below the headers whatever clean says; a
    later change that trusted clean alone would have been wrong.
    Now clean is cut back to where the headers begin when objects
    are made. Tests: the model's and the lockstep run's
    `clean_memory_gives_way_to_the_headers…` (the first failed the
    invariant before the fix); the harness lets clean fall only to
    `(0, 0)` or to exactly the headers' floor. No walk had met it:
    it needs zeroing to within a header of the far end.
    Planted faults: 4 of 4 found (clean left standing at the
    commit, in the kernel and in both; a store of the marks that
    cuts what does not fit; a reset that leaves clean standing).
    **The stack check stopped the KVM run of 276951eb.** On the
    Ubuntu box the same commit builds with larger frames than in
    the cloud (an entry from a program could take 8,264 bytes of a
    core's stack, limit 8,192; here 7,656), so no guest booted and
    the timing is still owed. `Untyped.Retype`,
    `Thread.ReadRegisters` and `Thread.WriteRegisters` are now
    functions of their own in `kernel/src/call.rs`, which takes
    their arrays out of the frame of every call: 448 bytes less
    here (7,208). Why the two machines' builds differ with one
    compiler is not known.
    **The KVM run of 130e8db2 (2026-12-26): 219 of 219 in 3 runs.**
    The box's build passes the stack check with 7,800 bytes. Longest
    hold of the lock 0.125 to 0.149 ms in 14 of 15 boots (was 0.20
    to 0.25 ms with 2 MiB zeroed in one call); no entry zeroed more
    than 65,728 bytes. The longest entry is now one call that
    zeroes 4,288 bytes (header 0x30100), not a zeroing step: owed,
    which call and why. One boot showed 0.27 ms on another entry
    under host load 4.8, taken as the host's and not confirmed.
    Logs `~/atrium-vm/columen-h4/committed-130e8db2/` on the box.
    **C-K-1 (the reviewer's, Medium; cause found and fixed, not
    reviewed): the kernel's stack use depended on the machine that
    built it.** Cause: `scripts/columen-image.sh` and
    `scripts/columen-check.sh` run Cargo from a clean directory
    outside the tree, where `rust-toolchain.toml` does not apply,
    so each machine used its default compiler: the Ubuntu box the
    pinned nightly (rustc 1.102, LLVM 23), the cloud sessions
    stable 1.97 (LLVM 22). Every gate run and every image booted
    in the cloud until now was built by the second, and every KVM
    run on the box by the first; all else was equal (flags, lock
    files, library sources: compared). Fixed: both scripts read the
    channel from `rust-toolchain.toml`, set `RUSTUP_TOOLCHAIN` and
    stop if it is not installed (Verus and Kani keep their own).
    With it the cloud's image has the box's frames exactly (913
    functions, 7,800 and 9,696 bytes). The pinned compiler's lints
    found three things the other did not (two small rewrites in the
    hardware layer; large frames of unoptimised test harnesses,
    allowed there by name). What the reviewer also asked: the check
    fails the image build on every machine (it did: that stopped
    the box); every kernel stack has an unmapped page below it and
    the double fault a stack of its own, checked by the smoke run's
    overflow image (C48-3, H3-1; its C-K-2 on this was raised on a
    wrong note of mine and withdrawn). The budget is half of the
    16 KiB call stack, so 7,800 leaves 392 bytes before the build
    refuses and 8,584 before the page below. (2026-12-27, built,
    not reviewed: the deepest path is 6,568 bytes in the test
    image, was 7,848, and 6,280 in the ordinary one, was 7,560,
    so 1,624 before the build refuses. Nothing does less: the
    traps that carry a message (`Send`, `Recv`, `ReplyRecv`, a
    call on an endpoint) and every method but the five that take
    capabilities away are made by functions of their own that
    are never built into their caller, so the room they keep
    for a message is no part of the stack of the calls that go
    deepest in the kernel proper. `COLUMEN_FRAMES_PATH=1` makes
    the check print the deepest path from each entry, a function
    a line; the largest frames left on it are the trap's own
    664, `from_program` 568, `entered` and `run_unsettled` 408
    each. Accepted by the reviewer (6795ae14), with two Lows,
    built, not reviewed: one of the five methods handed on to
    `invoke_other` by a slip stops the kernel and is no refusal
    (planted: `CNodeRevoke` handed on, four of the kernel's host
    tests fail); and the frame check warns where an entry's
    deepest path is past seven eighths of what it may take, so
    7,168 of the 8,192, not at the three quarters the reviewer
    named, which the test image's 6,568 is already past.) Owed
    (Low): the
    overflow plant on a second core's call stack and on one of the
    fault stacks; a walk world that makes a large object and then
    several small ones, for C-Z-2's rule.
    **Reviewed 2026-12-26 (of 9dec908b): C-K-1 closed.** Asked for
    and built: the choice of compiler is in one file,
    `scripts/lib/columen-toolchain.sh`, which the image build, the
    gate and the smoke run source; the kernel image prints the
    compiler that built it at boot (`columen: built by …`, from its
    build script asking the compiler itself) and the smoke run
    requires it to be the pinned one (220 checks). **T-1 on the
    pinned compiler (Medium, asked):** the 2026-12-20 reproducer
    still crashes (`roots` and `wait` end with signal 11) on
    nightly-2026-11-14 without the shrink-wrap flag and runs with
    it, so the flag is needed and not caution. There is no minimal
    case, so no canary test in the tree: the reproducer (a copy of
    two crates with a planted fault, 196 KB) is kept with its
    recipe in the project files (`kernel/t1-reproducer.tar.gz`) and
    is to be run again whenever the pin moves. A sample of planted
    faults was run again on the pinned compiler: eight runners
    (C-Z-2 and the lows, zeroing, the meeting number, the hint,
    C-B-8, C-B-9, faults through an open endpoint, the kept flag),
    45 faults, each found by the same tests as on the other
    compiler where the earlier result was written down (C-B-9's
    counts 9, 1, 9, 0 and its third plant that changes nothing; the
    hint's "no birth check" by 8 walks), and one of C-B-8's that no
    longer applies because the model's code changed since. No
    difference, so no full rerun.
    **Accepted 2026-12-26 (of 660c0245), three Lows, done.** (1)
    The pin the T-1 reproducer was last run on is in
    `columen/t1-checked-pin`, and the gate stops when
    `rust-toolchain.toml` names another. The kernel image is built
    with the flag too (`scripts/columen-image.sh`, the kernel's
    build; seen in the compiler's command line on the box). (2) The
    compiler check has fired once on purpose: the smoke image built
    by stable 1.97 printed its own name, and the run failed that
    one check and passed the other 220. (3) The plant runners are
    in the project files (`kernel/plants/`, 36 scripts, set to the
    pinned compiler); those of C-L-14 and C-R-5 are gone and are
    to be written again from this register when that code is next
    touched.
    **Which hold is the kernel's.** The test image now also says
    the longest hold among entries that zeroed a whole step and
    among entries that zeroed nothing (smoke check 221). On the
    software machine the first is about 208 thousand counts and the
    second 2.2 to 2.9 million, so there the longest hold is not
    zeroing at all; under KVM the split is owed and will say
    whether the 0.13 ms entry is the kernel's work or the host
    giving the guest its memory at the first touch (not known).
    **Under KVM at 29d602f5 (3 runs, 221 of 221 each):** a whole
    step 14 to 21 µs (60,500 to 94,160 counts); nothing zeroed 26
    to 36 µs, 0.11 ms with the IOMMU on (owed: which entry); the
    longest still the `Retype` of a 4 KiB object at 0.13 to 0.19
    ms, so not zeroing, and still not explained. (2026-12-27: a
    likely cause, not shown. Vaahana backs a KVM guest's memory
    by an anonymous mapping with huge pages asked for, handed
    over at first touch, so the first write to a fresh 2 MiB of
    the guest's memory has the host zero 2 MiB, which is about
    that time. The test is one variable: the same run with the
    guest's memory handed over before the first processor runs,
    Vaahana's `--mem-prealloc`, written and not yet merged.
    **Shown the same day (Vaahana ce04db3, KVM, 100495a6, runs
    alternating, host load 1.9 to 3.3, huge pages on request,
    251 of 251 in all four):** without the option the longest
    hold of every boot was that `Retype` (header 0x30100, 4,288
    bytes zeroed), 590,832 and 659,120 counts in the main boot
    and up to 781,660 in the others; with it 120,780 and 129,492
    in the main boot, by entries that zeroed 448 bytes or
    nothing, and the `Retype` is the longest in one boot of
    sixteen. So the 0.13 to 0.19 ms was the host's first touch,
    and the kernel's own longest hold there is about 0.03 ms.
    Two boots of each run with the option still show about
    480,000 counts by an entry that zeroed nothing, the one
    named above as 0.11 ms with the IOMMU on: owed, which entry
    (the candidates by the lines: trap 6, and the test image's
    own trap that prints). The populate takes 28 to 34 ms for
    768 MiB. Logs
    `~/atrium-vm/columen-h4/committed-100495a6/` on the box.
    The reviewer: settled in direction; a third run of each arm
    is owed (the rule is three), with the entry that zeroed
    nothing named, which the test image now says.
    **The third run of each (d8b79cfc, load 0.4 before, up to
    2.2 during, 251 of 251 both):** main boot 565,532 counts
    without the option (the `Retype` again) and 167,728 with it
    (a `Call` that zeroed nothing). Three of three each way, so
    closed: 566 to 659 thousand counts against 121 to 168
    thousand. The entry that zeroes nothing and holds about
    0.11 ms is named, and is no matter of memory: in the boot
    with the IOMMU on it is `DmaDomain.Attach` (header 0x10b00),
    486,552 counts without the option and 495,704 with it; in
    every other boot the longest such entry is 104 to 220
    thousand. Attach writes the device's table entry and waits
    for the unit to have taken its commands, and under an
    emulator each of those register accesses leaves the guest;
    how many it makes, and so how much of the time is the
    emulator's, is not counted yet (owed, Low). The line's
    "trap" is the register a trap's number would be in: for an
    entry by a fault or an interrupt it is whatever the program
    had there (0x5d519b99 in one boot). The reviewer's Low,
    built: the two lines say how the entry came, a trap with its
    number and header, a fault of the program's or an interrupt
    with its vector. Its note on Attach: when the accesses are
    counted, split them from the wait for the unit's completion;
    if the wait is what holds the lock it will on a real machine
    too, and the question is then whether Attach can post its
    commands under the lock and wait without it, as records do.
    A design note when it comes to that; owed.)
    **C-W-2 (Medium, the reviewer's, open): nothing compares what
    the traps make of a program's words with the model.** The
    lockstep's operations call the kernel proper; `make`,
    `invoke`, `invoke_other` and the reading of arguments
    (`columen/kernel/src/call.rs`) are seen by host tests only,
    and the plant above passed all 136 lockstep tests. Owed: a
    walk that makes every method by its trap, with arguments at
    random and bad slots, kinds and rights among them, and
    compares each answer with the model's; an extension of the
    walk that already goes through `Enters` where there is one.
    The plant must then be found by it.
    **First part built (2026-12-27, not reviewed).** In the walks
    whose calls are made as traps, eleven methods now go by the
    `Call` trap on their capability with the method as the label
    and their slots as addresses in the words (`method_trap` in
    the lockstep): `Frame.Unmap` and `Seal`, `PageTable.Unmap`,
    `Thread.Resume`, `Suspend`, `SetSpace`, `SetIpcBuffer`,
    `BindSchedContext`, `SetReserve` and `SetRoot`,
    `SchedContext.Unbind`. One goes by trap where the thread has
    an address for every slot by which the model lets it reach
    the slot as the method's row says (its root CNode, or one
    CNode capability there), and the capability is of the
    method's kind; a few hundred a walk do, and one walk asserts
    five of them by number. Planted: `Resume` made as `Suspend`,
    and `BindSchedContext` with its two slots changed over; each
    is found by eight walks, and neither by any test of the
    lockstep before. What the walk found of the harness, not of
    the kernel: a trap that waits looks once before it lets the
    lock go, and a look answers the other cores first, so the
    model is given the core's serve right after such a call
    (asserted to happen). **Still owed:** the CNode's methods
    (made on a CNode capability with indices, `Revoke` among them,
    which the first plant needs), `Retype`, `Map` and the methods
    with numbers; `SetRoot`, whose walk never asks for the trap
    code's own count of steps; and a right that is missing, which
    no walk world has (every capability there carries all).
    **Second part built (2026-12-27, not reviewed): traps wrong on
    purpose.** In the same walks, before about three calls in
    ten, the thread that is to call first makes a `Call` trap
    with any address, a label (mostly a method of the kind of
    object found there, else any method or any number), a count
    of words (mostly the one the method takes) and any words
    (`probe` in the lockstep, drawing from a generator of its
    own). What it must be refused for is worked out from the
    model's lookup and the ABI's table of arguments in the order
    of the kernel's specification §6.1.2, and compared with the
    trap's status; one with nothing wrong is not made. It goes
    as a step of the walk (the model is given a call that is
    refused), so the core's timer and a thread stopped before
    its trap are the model's too, and the whole state is
    compared after it. One walk makes about 320 of them and
    asserts three errors by name: a lookup that fails
    (`WrongKind`), `BadMethod` and `BadArgument`. Planted: the
    kind of the object checked after the message is read (found
    by seven walks), and capabilities in a method's message no
    longer refused (found by one). **Third part built
    (2026-12-27, not reviewed): rights missing, empty slots, bad
    headers.** Each walk by traps has a third more worlds (nine
    at least; the others are as they were), in which one
    capability lacks one of read, write and revoke, each alone
    in some world: the capability to a CNode in the threads'
    root, so what they reach through it they reach with less, or
    a second capability to a thread, on which half of that
    thread's calls are then made, by trap. The probe now also
    names empty slots and slots through such a CNode capability
    on purpose, sends a header with a bit turned or any word
    (refused before the capability is looked for), and carries a
    capability in one of four. One walk asserts refusals by
    probe for `WrongKind`, `BadMethod`, `BadArgument`,
    `EmptySlot` and `NoRights`, and `NoRights` for a method made
    by its trap. Planted: `Thread.Suspend` without its write
    right (found by four walks by trap), the lookup's read right
    not asked of the CNode capability (ten), capabilities in a
    method's message not refused (nine, where it was one). Not
    built: a zombie a thread can name (the model holds none in
    such a slot; the kernel is asked), and `Unsupported` is met
    by chance only. One boot's longest
    was 0.78 ms in the test image's own trap that prints a line
    (`SAY`), which no kernel to run has. Logs
    `~/atrium-vm/columen-h4/committed-29d602f5/` on the box.
    **One run not explained.** One smoke run of ten at this state,
    on the software machine, had `FAILED` in the main boot's
    output and passed everything else; the log was overwritten
    before it was read, and nine runs since passed. The smoke run
    now prints such lines. Open until it comes again or a cause is
    found.
    **C-F-4 (the reviewer's name for it, Medium; the kernel's own,
    fixed; accepted by the reviewer at aa28c3cc).** Caught by a loop of smoke runs with
    every log kept: 3 of 18. Always the image for a machine without
    a timer set by the time counter (`once`), and always
    `processors-run`: a started processor left out with
    `Left::Timer`, which now carries the rate it measured. I took
    it for the software machine's fault and was wrong. The Vaahana
    thread reproduced it (7 of 15 boots) and traced every register
    access: the emulated timer and counter run from one clock, and
    the fault is in how the kernel measured. It read the time
    counter, and then the timer's count; whatever time passed
    between the two was counted as the timer's, and on an emulated
    machine that is 2 to 20 µs of a 10 ms window, up to 0.25%,
    where two measurements must agree within 0.1%. A real machine
    under a hypervisor that takes the processor away between the
    two readings has the same fault, more rarely. Fixed
    (`columen_kernel::once_measure`): the timer is read between
    two readings of the counter at each end; only readings no
    longer than twice the shortest of sixteen count; the timer's
    counts are set against the least the counter can have made
    between them, so the rate is still never too low (C-T-9); and
    the window is a hundredth of a second or as long as makes the
    two readings an eighth of the tolerance. Test:
    `a_processor_on_a_machine_slow_to_read_its_timer_is_not_left_out`
    (four readings of five take a third of a percent of the
    window; fails with the filter planted away). Measured on the
    software machine: the boot processor's rate over 159 boots
    6,442,775 to 6,443,668, a spread of 0.014% where it was 0.2%
    (6,447,108 to 6,461,735), no processor left out in those 159
    boots nor in 10 whole smoke runs, half under load. Not
    explained: in one boot of an intermediate build (16 tries, the
    old measurement) both started processors reported a rate of
    about 625,100, a tenth; the Vaahana thread's trace shows no
    such reading at the device, and it has not come again. The
    serial logs are in the project files (`kernel/c-f-4/`). It was
    the first place the reviewer named, in another form: not a
    spin count, but two readings taken for one moment.
    **Under KVM, and early timers once (open).** Three boots at
    05a349bb on the box: one passed 221, two failed the check that
    no timer comes early by more than a 1024th of its wait: in one
    the `once` image (10 interrupts, by up to 1,737,740 counts,
    0.39 ms, and its measured rate 60,377,822 where the other two
    boots had 60,985,512 and 61,012,002, 1% lower), in the other
    the main, `iommu` and `window` images (by up to 4,743,160
    counts, 1.1 ms), which set their timer by the time counter and
    measure no rate, so the measurement cannot be their cause. No
    processor was left out. A control followed: six boots
    alternating 29d602f5 and 05a349bb, two busy loops beside all of
    them: all six 221 of 221; early interrupts only in the first
    two boots, one of each commit, by 118,848 counts at most
    (27 µs, inside the margin); the rate 61,006,608 to 61,027,789
    in all six (0.035%), the old measurement 0.01% above the new.
    So the two commits do not differ, and the failure is not
    reproduced. Its cause is not known. What fits both failed
    boots is the guest's time counter running ahead for a while
    against the host clock that fires its timers (a 1% low rate
    and early deadline timers are the same thing seen twice); the
    host's clock source is `tsc` with no instability logged, and
    another project's job ran beside those three boots. Open until
    it comes again with a trace: the next KVM runs keep every
    serial log, and the Vaahana thread is to be asked how its KVM
    side keeps the guest counter and the timer clock together.
    Logs: `~/atrium-vm/columen-h4/committed-05a349bb/` and
    `control-05a349bb-vs-29d602f5/` on the box.
    The Vaahana thread's answer: under KVM both timers are KVM's
    own, fired from the host's clock, and the guest's counter is
    the hardware's with an offset, unscaled; the two disagree
    while the host's clock is slewed (or the host has given up the
    counter as its clock source, which it had not). The host's
    time service is to be read on the next run on the box.
    **C-T-13 (the reviewer's, Low; fixed; closed by the reviewer).** The
    wait of one measurement had no upper bound: on a host where a
    reading takes 20 µs it was a third of a second, twelve times
    and for each processor, and at a millisecond minutes, silently.
    Now a tenth of a second at most (`columen_kernel::ONCE_MOST`);
    a machine slower than that is measured over a tenth of a
    second and its measurements agree or the boot says so (the
    boot processor stops the boot, a started processor is left out
    with the rate it measured). A timer that runs down within the
    wait reads nought and is refused, as before; one that ends
    just short of nought is a good measurement, since the timer
    stops at nought and does not wrap. In a tenth of a second only
    a timer of more than 42,000 million counts a second runs
    down. Test:
    `a_measurement_of_a_timer_waits_a_tenth_of_a_second_at_most`
    (fails with the bound planted away: the wait is five times
    that).
    **C-T-14 (the reviewer's, Medium; built; closed by the reviewer at 113d6663).**
    Deadlines are in one kernel time, each core's timer is set
    against its own counter, and deadlines move between cores. My
    first answer was that counters out of step make a timer late
    and never early, because the kernel's time is the highest
    count any core told it and `expire` judges after the firing
    core told its own. The reviewer: true in kernel time and not
    in real time. A core whose counter is ahead by s fires a
    deadline s early in real time and the early check is silent,
    since the check reads the same counter; and it pushes the time
    on for every other core by s at once. Medium, both ways.
    Built: at its arrival a started processor sets its counter
    beside the boot processor's (hardware spec §10zj,
    `others::Apart`: its reading, the boot processor's, its
    reading again, sixteen times), says the result in every boot,
    and is left out past a 65536th of a second
    (`Left::Counter`). No offset is kept and applied (the
    reviewer's other way, and its second point, an early check
    corrected by the offset): past the bound there is no such
    core, within it the error is the bound at most, and the
    exchanges say how small a step they would have missed. Tests:
    `a_processor_whose_time_counter_is_out_of_step_is_seen_and_left_out`;
    the smoke run, on a Vaahana machine with the third
    processor's counter 2,000,000 counts ahead and then behind
    (its `--tsc-offset`, made for this by the Vaahana thread, PR
    173): the step is said with its direction, within an
    exchange's length, the processor is left out and nothing else
    fails; in every other boot both started processors say they
    are in step as far as about a thousand counts say (a
    microsecond on the software machine). The Vaahana thread ran
    08de14f7, without the check, on that machine: four deadline
    tests failed with the counter 50 ms ahead, none with it
    behind. A step that appears after the arrival: see below.
    **Under KVM (2026-12-27, three boots at 1208cd23 on the box,
    Vaahana 26c5684, load 1.2 to 1.8, no other guest): 232 of 232
    each.** Every started processor in step with the boot
    processor's counter as far as 220 to 1,232 counts say (50 to
    280 ns at 4.4e9 a second), after one exchange, two at most.
    The machine's offset of 2,000,000 counts on the third
    processor, by KVM's own per-processor offset (its first run
    anywhere): `Counter(ffffffffffe17d38)` and `Counter(1e834c)`,
    the same in all three within a few hundred counts, the
    processor left out, nothing else failed. The fences: "the
    processor says always order" on this Zen processor; with the
    word taken away, read by `RDTSCP`, as under any hypervisor.
    No core's counter seen behind another's (0 counts). No timer
    interrupt before its count in any image (0 of 0), and the
    count-down timer's rate 61,011,699 to 61,012,821 (0.002%).
    The lock: 60,456 to 78,144 counts for an entry that zeroed a
    whole step, 117,304 to 174,944 for one that zeroed nothing,
    638,132 to 662,772 the longest (the 4 KiB `Retype`, as
    before): the two fences a reading now costs do not show.
    Logs `~/atrium-vm/columen-h4/committed-1208cd23/`.
    **The early timers of 26 December, what the host says.** Its
    clock is kept by `systemd-timesyncd` against one server with
    a delay of 288 ms and a jitter of 85 ms, offset 36 ms at the
    time of reading; no entry of the time service and no kernel
    line on clocks between 20:30Z and 21:30Z that day. Nothing
    there shows a step or a slew at 20:50Z, and nothing rules one
    out: a slew of that service is not logged. Still open, not
    reproduced in nine boots since.
    **C-T-15 (the reviewer's, Medium; built; closed by the reviewer).**
    `RDTSC` is not ordered with the loads and stores around it:
    the reading after an exchange could be made before the load
    of the answer finished, and the bounds came out too narrow.
    Built: every reading of the counter is `LFENCE`, `RDTSC`,
    `LFENCE` (`Core::time`), the measurement of the count-down
    timer included. No host test can show a fence: the control is
    the instruction itself, and the exchanges' own account (the
    software machine's exchanges still allow about a thousand
    counts, as before). The reviewer's Low on it, built: on an
    AMD or Hygon processor the boot asks whether `LFENCE` orders
    (CPUID 0x8000_0021 EAX bit 2), sets the register that makes
    it (0xc001_1029 bit 1) where that is not said and reads it
    back, and where the write does not hold reads the counter by
    `RDTSCP`; it says which. Each path runs once in the smoke run
    on Vaahana's machine options made for it, and the pure
    function has its host test. My first build kept the choice in
    a global word; the smoke run's check that the kernel's image
    has no writable segment caught it, and it is a word of each
    core's own state now.
    Two Lows of the reviewer on that, built: only an Intel
    processor is taken at its maker's word, and one of a maker
    the kernel does not know reads by `RDTSCP` (before, every
    maker but AMD and Hygon passed as ordering); and the register
    is not written under a hypervisor, which may refuse it with a
    fault that would stop the boot, nor on a processor before
    family 10h, which has none. The reviewer asked for an access
    that survives the fault; the kernel had none, and I chose not
    to write where a fault can come over building one for this
    single use.
    **That access, built (2026-12-27, not reviewed).** Two more
    instructions whose general protection fault the kernel goes
    on from, beside the load of extended registers: a `RDMSR` and
    a `WRMSR` in assembly routines of their own
    (`columen_register_read`, `columen_register_write`; the
    architecture crate's `Core::msr_if_there` and
    `set_msr_if_taken`), each known to the trap code by its
    address (`trap::Places::registers`) and sent on to one place
    where the routine answers "refused"; a refused read stores
    nothing. The trap code looks for them before it asks which
    core's stack the entry is on, and only for the kernel's code
    segment, so the boot core may ask once its own tables are
    loaded and before it is on its own stack; the boot's question
    about the fences moved to after that load for it. `fence` now
    asks the register on any AMD or Hygon processor that does not
    say its fences order, under a hypervisor too: a refused read
    or write, or a write that does not hold, is the other way of
    reading. Checks: host tests
    `a_refused_register_goes_on_where_the_access_says_so` (every
    other vector there, a byte off, the place gone on to and
    another segment all stop) and the fences' test with a
    register that refuses the read or the write; every test
    image reads and writes a register no processor has
    (0x8000_0000) and reads one every processor has, and says
    `COLUMEN-TEST refused-register ok` (smoke: 257 checks on the
    software machine, 251 under KVM, with the line that says what
    a look at the counter's adjustment costs, C-T-17). Weak points: the write
    routine writes whatever it is given, so its callers answer
    for the register as `set_msr`'s do; a hypervisor that
    ignores unknown registers instead of refusing them would
    fail the test line, not the kernel.
    Under KVM (three runs at f6c618e3, Vaahana aea4980, load 0.4
    to 2.1): the register no processor has was refused and gone
    on from in all 54 boots that ask. With the processor's word
    for its fences taken away (`-lfence-serializing`) the kernel
    now asks the register under the hypervisor, KVM took the
    bit, and the boot said "set to order" where it said "the
    other way" before; the smoke run expected the old line and
    missed that one check (250 of 251 each); it takes either
    line under KVM now.
    **What the look at the counter's adjustment costs (C-T-17,
    measured as the reviewer asked; open).** In the same runs,
    1,024 looks in each of 54 boots: 7,920 to 8,272 counts at
    the least and 8,026 to 8,375 on average, where two readings
    of the counter lie 44 apart. At the box's 4.4 thousand
    million counts a second that is 1.8 µs for every entry from
    a program and every wake of an idle core, and twice that for
    an interrupt's entry: the read leaves the guest. (On the
    software machine 353 to 445; no number from a processor
    itself yet.) Under a hypervisor nothing but the guest's own
    ring 0 writes that register, so the look buys little there
    and costs most. The reviewer's answer, built (not
    reviewed): where the processor says it is hosted the
    register is not watched, and the boot says "not watched
    for: hosted"; the two images that set the counter forward
    watch all the same, so the smoke run still shows the core's
    own stop on both machines, and they carry the line with the
    cost. C-T-17 stays closed. Under Vaahana with KVM at
    da78119a: 251 of 251 three times, the boot saying "not
    watched for: hosted", the forward images stopping with a
    look at 7,964 to 8,140 counts. The reviewer accepted it
    (af0725b8) and closed C-K-3, with two Lows, both built (not
    reviewed): a doctest on `Platform::set_msr_if_taken` that
    must fail to compile shows that the number of the entry of
    `SYSCALL` is no argument for it (beside one that compiles
    with a name of the list); and the kernel image does not
    compile unless the test register is in the list exactly
    when the image is a test image
    (`columen_hal::features::REFUSABLE_TEST`), and a kernel that
    has it says "TEST this kernel may write a register no
    processor has" when it boots, which the smoke run asserts
    and which the gate for the first image that is no test
    image is to find absent.
    **C-K-3 (Low, the reviewer's; built, not reviewed).** The
    write that is gone on from took any register's number and
    any value: a wrong number in a later change (the entry of
    `SYSCALL`, EFER) would have been a quiet way into the
    kernel's own entries. It takes one of a closed list now
    (`columen_hal::features::Refusable`: the fences' setting,
    and for a test image a register no processor has, which is
    there only with the feature test images build with); a write
    of any other register through it does not compile. The read
    still takes a number: a read changes nothing. The reviewer's
    two other points: only vector 13 at exactly those two
    addresses is gone on from (the host test tries every other
    vector there, and an interrupt nothing holds back that lands
    there goes its usual way); and a hypervisor that answers for
    the register no processor has is said by the test line
    ("not refused") and fails nothing, since that refusal is no
    rule of the architecture.
    The exchanges are adaptive (the reviewer's answer to my
    question): they go on until they place the difference within
    half the bound or show a step past it, 64 at most, and the
    line says how many (2 or 3 on the software machine).
    **C-T-16 (the reviewer's, Medium; built; closed by the reviewer).** An
    exchange that could not tell passed as in step: `step()` is
    nought whenever nought lies between the two bounds, however
    wide. Built: `Apart::in_step` wants all that the exchanges
    allow within the bound (`may_be`), and a processor that fails
    that, or was never answered, is left out with `Left::Unsure`.
    The test's slow answers (a step of 3,000 under answers of
    5,000, a bound of 4,000) are refused; the boot's line says
    what the exchanges allow.
    **A step after the arrival (the reviewer's, Low; half
    built).** Every count the kernel is told is read under its
    lock, so one below an earlier one proves a core behind
    another. `Kernel::advance` keeps the most (`went_back`;
    lockstep test
    `a_count_below_an_earlier_one_is_kept_account_of`); a test
    image says it and fails past twice the bound; the smoke run
    checks the line (0 in every boot). Built since (the gate for
    the first image that is not a test image): any image stops
    the machine when a count lay below an earlier one by more
    than twice the bound, at the end of the entry that saw it or
    where an idle core looks at its queue; the smoke image
    `--smoke-back` has a started core write its counter back by a
    hundredth of a second and the machine stops, said by that
    core (Vaahana honours the write from its PR 174 on, made for
    this). Reviewed at 1cf9cc77 (2026-12-27): accepted; twice
    the bound is the least that does not stop a healthy machine.
    **C-T-17 (Low, the reviewer's; built 2026-12-27; reviewed at
    51851340 and closed as Low with the hole named below; the
    stop's turn at the serial line and the overflow of an
    exception's own stack were accepted with it).** The stop above comes after the fact. A core
    whose counter steps *forward* fires its own deadlines early
    and runs what they wake, and nothing sees it until another
    core enters the kernel after it; on a machine whose other
    cores sleep that can be long. (A core set back is harmless
    until it enters and seen when it does.) The reviewer's first
    cure was an entry every 10 ms; the kernel has no tick by an
    accepted decision (kernel spec §8), and the cure built needs
    none, with the reviewer's agreement: each core keeps what
    the register for its counter's adjustment (`IA32_TSC_ADJUST`,
    where CPUID leaf 7 says it is there) held when the core
    started, and reads it before it tells the kernel the time:
    in `call::entered`, which every entry from a program goes
    through, and where an idle core wakes (`Machine::
    counter_stands`). A write of the counter moves the register
    and a write of the register moves the counter, so both show.
    A change breaks the machine (`Broken::CounterMoved`): the
    kernel is not told the new time, no deadline is looked at,
    and the machine stops with "a processor's time counter was
    written after it started", said by the core whose counter it
    was. The boot says whether the register is watched, and a
    started core without it says so. Checks: hal test
    `a_time_counter_that_was_written_is_seen_where_its_
    adjustment_is_watched`; two smoke images
    (`--smoke-forward`, `--smoke-forward-adjust`) have the first
    started core set its counter forward by a hundredth of a
    second by either write, and the machine stops at that core's
    next entry with that line and no other. `--smoke-back` now
    has its core take the register as it is after the write, so
    that it still shows the check between cores. What stays
    open, Low: a hypervisor that moves a virtual processor's
    counter (nothing shows in the guest), a processor without
    the register, and a counter that drifts; for those the stop
    between cores is the backstop, after the fact. Not shown: an
    early expiry counted as none (the smoke images stop before
    any summary; the stop's own line is the evidence). The
    reviewer's two checks: a timer interrupt that arrives while a
    program runs comes through `call::entered` like every entry
    from a program (`Entry::Interrupt`), so the register is read
    first; and the second reading of the time within an
    interrupt's entry (`interrupted`) does reach
    `Kernel::advance`, so it has the look in front of it too
    (built after the review). Owed: what the read costs an entry
    under KVM, measured with and without it.
    Under KVM (three runs at e66c3d2e, the box's Ryzen 9 9900X,
    which has the register, as its guests do): the machine
    stopped in all six boots of the two images, said by core 1
    with that line. Two checks of each run missed all the same:
    the core that stops the machine wrote without the serial
    line's turn, the boot core was writing the first program's
    lines at that moment, and the two came out mixed byte by
    byte (the software machine never showed it; `--smoke-back`
    stops at the same place and passed nine boots by luck).
    Built for it (mine, Low, not reviewed): the core that claims
    the stop takes the turn before its first line and keeps it
    (`said_first`); it waits for the turn as long as a line does
    and no longer, so a core that died with the turn still holds
    nothing up.
    With it (three runs at b982a19a, load 2 to 3): 249 of 249
    each; in all twelve logs of images that stop, the line that
    says who stops the machine and the line that says why are
    whole, each on a line of its own. The overflow of the debug
    exception's own stack was a double fault at
    0xfffffffec000ef48 in all six KVM boots of the two rounds.
    Under KVM (three boots at 34c12a05, Vaahana aea4980, load
    under 1.5): the counter set back stopped the machine in all
    three, said by core 1. Two runs 239 of 239; the third missed
    one check, and the check was wrong: with the counter of the
    third processor 2,000,000 ahead, the kernel said
    `Counter(ffffffffffe407c4)`, 1,833,020 at least, and left the
    processor out, where the smoke's pattern wanted a number
    within 65,536 of 2,000,000. The exchanges stop at the first
    one that shows a step past the bound, and that one had taken
    167,000 counts (38 µs: the host took the processor away in
    it). "At least" is what the kernel says and it was true. The
    pattern now takes any step of that direction between
    1,048,576 and 2,097,151 counts. The host's clocks are kept
    beside every serial log now (Vaahana's `--clock-trace`, its
    first run): in the main boot the host's clock ran 11 parts in
    a million against the unslewed one, steadily, no step.
    **The stack of a started core (owed Low from the review of
    the stacks; built; reviewed at 1cf9cc77 and closed).** `--smoke-overflow-other`:
    the first started core runs its stack over. A double fault on
    that core's own stack for it, at an address in the page below
    that core's call stack (0xfffffffec0020...), not the boot
    core's; core 1 says it stops the machine.
    **The same on a stack an exception has for itself (owed from
    the same review; built 2026-12-27, not reviewed).**
    `--smoke-overflow-own`: the kernel raises the debug exception
    from its own code (`INT1`, one more `unsafe` line in the
    architecture crate, test builds only) and the entry runs the
    stack over. The double fault names an address in the page
    below the debug exception's stack (0xfffffffec000e...; that
    stack is the highest of the four, so the page below it is the
    one above the machine check's), and is taken on its own
    stack. Shown for the debug exception's stack only, on the
    boot core only: the three others have the same shape by the
    same loop (`columen-kernel` `own.rs`), and a stack overrun
    inside the double fault's own entry is a reset, which nothing
    can say.
    The bound is in the ABI (`COUNTER_STEP_PART`).
    **The row that claimed what was not built (Low, the kernel's
    own slip, found by the reviewer's question; fixed).** The
    hardware spec's row Q-11 said a started processor's
    `TSC_ADJUST` "is read and said if it is not the boot
    processor's". No code ever read it; the row was written with
    the design and never set against the build. Corrected with
    C-T-14. The check that would have caught it: the as-built
    sections are compared with the code by the ABI test only for
    names in backticks that are in the ABI; a quirk row's
    "handled" column is prose. Each row of the quirks table now
    owes a test name or the words "not built" when it is next
    touched.
  - **The hint that says "ask now", and C-IPC-7 (the reviewer's, on
    the design note; built so that it cannot arise; not reviewed).**
    Kernel spec §6.2d: word 252 of a server's message buffer is one
    more for each caller the server took that leaves unanswered.
    C-IPC-7, High if built wrong: a frame remembered at the meeting
    may be revoked and retyped into another cell's memory before the
    caller leaves, and the kernel would write there. Built: the
    Reply object names the thread (address and birth stamp), and
    `hint` finds the buffer through the thread's own slot when it
    writes. Tests: lockstep
    `a_caller_that_leaves_unanswered_counts_in_the_buffer_its_server_has_then`
    (a deadline counts one; an answer none; with another buffer set
    and the old frame deleted between meeting and departure, the new
    buffer has the hint and the memory where the old was is as it
    was); the harness follows the hint word of every buffer after
    every step, and the walks with buffers must see more than 20
    hints (69, 81 and 124 measured); the kernel's host test of the
    reserve reads the word through the kernel after each of two
    deadlines (1, then 2). Eight planted faults, all found: no
    hint; a hint for an answered caller; no birth check (8 walks,
    which destroy servers that hold callers); the name not cleared
    at the departure; another word; the caller's buffer in place of
    the taker's; no count in the model; a count for a receiver's
    wait in the model. Reviewed at c884f6b4: built right; two Lows
    asked for and done. (1) The test now makes the old buffer from
    a small untyped object of its own, and after the delete makes a
    frame from the same memory (the same place, asserted) that a
    third thread takes as its buffer: that memory is unchanged when
    the caller leaves and the server's new buffer has 1. The
    reviewer's plant is written on purpose in the runner
    (`meeting.py`: the buffer's frame kept in the Reply object's
    spare word at the meeting, the hint written there): the test
    fails, in the harness's own comparison of the hint word of the
    third thread's buffer; the walk with long messages among cores
    does not find it, no walk swaps a buffer and reuses its memory.
    (2) The ABI asserts at compile time that the hint word lies
    beyond the last message word and every word a message names;
    the kernel's host test of long messages sends the largest
    message, 240 words with every word set, as a call and as its
    answer, into buffers whose hint words hold known values, and
    both are as they were. Not done: a root image case (no trap
    changed).
  - **C-B-9 (Low, the reviewer's; fixed, not reviewed).** With no
    budget on the lent time nor on the reserve, a server that a
    caller's deadline put back on its reserve kept the core it was
    on, where its reserve is not, until it left it: only contexts
    with a budget were compared (`Counted`), and the second server,
    with the lent time back on that time's own core, waited behind
    it. Time without an end comes from SchedControl only, hence Low.
    Fix, as the reviewer proposed: a core's block names the
    SchedContext its thread was bound to at the take (`RUN_SCHED`),
    `still_runs` is false where the thread is bound to another now,
    budget or none, and the joined model's `Run` has the same and
    its `runs` compares it. C-S1-2 stays what it says: the same
    context put elsewhere by its owner is no stop. What changes
    beside the stay: a thread on its reserve that meets a lending
    caller in its receive no longer runs on where it is with the
    lender's deadline moved to it (C-L-14), it is taken by the core
    the lent time is on, where that deadline is already; and a
    server whose time changes waits its turn behind the threads in
    that queue (on one core, behind the callers it sent away and its
    timed-out caller). Three host tests of the kernel that read
    statuses in the old order follow the new one. Tests: the
    three-lender test's run with a reserve and no budget (the
    server leaves core 1 at the deadline) and the C-L-14 test,
    rewritten. Plants: no comparison in `still_runs`, and none in
    the model's `runs`: 9 lockstep tests fail for each (those two
    and seven walks), and one host test of the kernel for the
    first. A third, `RUN_SCHED` not cleared at a stand down, changes
    nothing: the words are read only while the block names a thread
    and are written at every take. Said plainly: the follow at the
    exit of `run_unsettled` now moves nothing in a world with queues
    and is kept for worlds where a test hands a core its thread.
    Gate, and the boot under Vaahana 218 of 218 (software machine;
    kernel logic only, no processor behaviour).
  - **C-B-7 (Medium, the reviewer's, on its reading of
    6be9147a; reproduced and built 2026-12-26, not
    reviewed): the same at the end of a core's own call.**
    The reviewer accepted C-B-6 for `stop_for` and counted
    six places where a core's block comes to name no
    thread; only `stop_for` counted. At the exit of `run`
    the caller's own thread leaves the core if it can no
    longer run, and the call may have opened a record: the
    count stayed deferred with the SchedContext, as in
    C-B-6. Reproduced: a thread on a budget answers for a
    server (the answer takes lent time from a thread core
    0 runs: a record) and receives (it waits and leaves
    core 2); after the call the kernel had 5 left of the
    budget and the model 3, since the model's rule of
    C-B-6 already covered every such step. No walk had met
    it. **Fix, as the reviewer proposed:** one
    `Kernel::stand_down` (no thread in the block, no top
    table loaded, `count_out` if the core has a record,
    the thread to its queue), called by all six: the
    exit and the entry of `run`, `stop_for`, `own_stops`,
    `yield_core`, and `count` itself. Tests: lockstep
    `a_core_whose_call_leaves_its_thread_waiting_counts_as_the_thread_leaves`
    (two of five taken as the thread leaves; the time goes
    to a fourth thread on core 0 that uses four of five
    while core 2 still waits; the call's end three counts
    later takes nothing), and the source test
    `a_core_stops_running_a_thread_in_one_place_only`
    (`columen/core/tests/source.rs`: the text that clears
    a block's thread occurs in `stand_down` alone; it
    would not see a clearing through a variable). Planted
    faults, 2 of 2: `stand_down` without the count (this
    test and C-B-6's fail), a place that clears the block
    outside it (the source test fails).
    **Closed by the reviewer on 8ab116b1, with two Lows,
    both built (2026-12-26, not reviewed).** (1) The types
    hold the one place: `set_run` takes a thread and
    cannot say "none"; `clear_run` is private to the
    module `cores/stand.rs`, which has `stand_down` and
    nothing else. The source test stays as a backstop and
    now checks that module's shape and that no other file
    writes the block's thread word. (2) A budget that ends
    at the stand down: lockstep
    `a_budget_that_ends_at_a_stand_down_leaves_the_thread_in_no_queue`
    (a thread that could run otherwise: its core, waiting
    in a call, is asked to stop it because its space's top
    table is taken out; six counts against five). The
    thread is in no queue and its SchedContext on the
    timer. The check that holds it is the harness's "the
    queue of ready threads" after every step (each core's
    queue read from the kernel against the model's
    `turn_of`, one place a thread at most) with the
    timers' comparison. Two lines each hold the rule: the
    thread leaves the core after the count and `requeue`
    judges it by its budget, and `out_of_time` takes a
    thread out of its queue. Either planted fault alone
    (the thread leaves before the count; no `out_of_time`)
    changes nothing; both together fail that check at the
    step. C-B-6's test also runs once with the budget
    ending at the stand down of a suspended thread.
  - **C-B-4 and C-B-5 built (mine, 2026-12-25; reviewed, closed.
    The KVM run: 49fec04, 171 of 171 three times,
    logs `committed-49fec04/`; the lock's hold in the storm
    group is 36,564 to 40,568 counts at most, as before).**
    One change answers both. Each core keeps the counts that are
    not its thread's since it last counted (`UNCOUNTED` in the
    core's block, `Kernel::uncount`); the next charge leaves
    them out and clears them. The model has the step
    (`JoinStep::Uncount`, bounded by the time since the core
    last counted, nothing on a core that counts for no budget or
    waits), the budget walk makes it and compares the word after
    every step. The timer is not written on the way out of an
    interrupt any more: it fires where the budget would have
    ended, finds what was left out still left and is set for
    that, which is one timer interrupt more in a period with
    interrupts and no register write for each interrupt. Planted
    faults: 5 of 6 found (charge ignores the word, in model and
    core; the word not cleared at the charge; no bound; a
    waiting core); clearing the word where a core takes a thread
    changes nothing that can be seen, since the charge before
    it has cleared it. To attack: a thread that draws interrupts
    to stretch its run (each fire of the timer finds less left,
    but is the sum bounded by the handling time?), and the
    reviewer's owed count of timer interrupts with nothing due,
    which now has fires that are meant.
  - **The long hold found (mine, 2026-12-24; the reviewer agreed: nothing to change in the kernel).** Hal
    spec §10y. Of the longest hold of the first measured group
    under KVM (677,864 / 2,364,164 / 759,087 counts) all but
    about 12,000 is the telling of the IOMMUs to forget the
    entries of a handler that a storm switched off: the write
    of the command tail, which on Vaahana's unit waits for the
    unit's lock while the emulated storm delivers a batch of 64
    messages (the Vaahana thread's account). With its storm
    stepping aside for a waiting processor (build 6b4cebe) the
    hold is 111,408 / 167,023 / 135,168 counts, on a host that
    another job kept busy. Writing the entries is 484
    counts at most. The logs were emptied before. Not the
    kernel's work; what a real unit takes is owed on a real
    machine. The Vaahana thread is told of the number.
  - **A full command buffer at a switch-off (the reviewer's, on
    7b61d85; built 2026-12-24, not reviewed).** The wait for room is
    under the lock. It was bounded (`COMMAND_SPINS` looks, then the
    machine's loud stop) and not counted. Now every look that found
    the buffer full is counted in the unit's fifth `Seen` word, the
    test image prints the sum, and the boot test wants nought with
    the IOMMU on, storm and all. The bound itself is to be set from
    what a real unit takes (hal §5d).
  - **The rate page (C-T-2; built 2026-12-24; reviewed at bee8758,
    no High).** Hal spec §10x. A sealed frame of the first cell with
    multiplier, shift, offset and a version word; no path writes it
    again yet, which is C-T-8's to build before any suspend. The
    waited-look count: closed by the reviewer.
  - **C-T-6, the lateness measured (2026-12-24, 6f5d6e1; not
    reviewed).** Each core keeps how late the latest end of a wait
    or a budget came (`Kernel::late_by`); the test image prints the
    most over the cores (plant: keep the least, 2 kernel tests
    fail). Five runs under KVM on the box, 181 of 181 each, host
    load 3.1 to 5.3 of 24 from others' programs, no other guest:
    81,600 to 204,844 counts (19 to 47 µs) in the four images whose
    timer is set by a count; 346,084 to 359,724 (79 to 82 µs) in
    the image whose timer counts down, the same in all five, which
    is not explained yet (to be split: the rounding to late, the
    rate kept, or the hypervisor's own timer). No timer early. The
    number is no bound: in the same runs one entry held the lock for
    41 to 45 million counts (about 10 ms) in the image with the
    IOMMU, and 7.3 and 16.0 million once each in two others in run
    4; no deadline fell into those holds. The entry is named in the
    kept logs (`committed-6f5d6e1/`), to be read at the next run.
    The first group's hold for a device interrupt: 124,871 to
    212,387 counts, none of the 5 million seen on the busy host.
    **Reviewed 2026-12-24 (of 27e29bc): closed as a measure, not a
    bound.** Taken: a second word, `OVERRUN` (`Kernel::overrun`):
    by how much a charge ran past what a budget had left, the most
    per core, printed beside the other (plant: keep the least, 2
    kernel tests fail); both stay test measures. The steady 80 µs
    of the count-down timer is taken for the host's (a one-shot
    timer under KVM is a host timer with the thread's slack, 50 µs
    by default; it does not scale with the wait as a wrong rate
    would): to be tested with the slack set to 1 on Vaahana's
    processor threads, then written as a quirk.
  - **C-T-11 (Medium, the reviewer's, then Low; what it asked for is
    built 2026-12-26, see "Zeroing a step a call"; the new longest
    hold is not yet measured under KVM): one entry from a
    program held the one lock for about 10 ms under KVM** (41 to 45
    million counts in the image with the IOMMU, five of five runs
    at 6f5d6e1). Every core's calls and interrupts wait behind such
    a hold; it comes before C-T-8. What reading the test image
    found first: the measure took its end after the image wrote its
    `TEST measured:` lines to the serial line, which it does after
    letting the lock go, and that image writes three groups of
    them; the same in the loop of a call that waits. The end is now
    taken where the lock is let go. Not yet run under KVM again, so
    it is not known whether that is the whole 10 ms; nor are the
    7.3 and 16.0 million of run 4 in two other images named. If a
    hold of that size is left it is named from the log's own line
    (trap and header) and split; the suspects are a `Retype`'s
    zeroing under the lock (owed since C18) and a long `Attach`. No
    bound is raised for it.
    **Run again 2026-12-24 (e15fc6f, five runs under KVM, 183 of
    183 each, load 2.2 to 4.8 of 24, no other guest; logs in
    `committed-e15fc6f/`; not reviewed).** The kept logs of 6f5d6e1
    name the 10 ms entry: trap `0x7e570041`, the test image's own
    `MEASURE`, so it was the serial lines and no hold of the lock.
    With the end taken where the lock is let go, the longest hold
    by one entry is 523,028 to 777,392 counts (0.12 to 0.18 ms) in
    24 of 25 boots, and the entry is `Untyped.Retype` (header
    `0x30100`) in 23 of them, `Frame.Unmap` in one: the zeroing
    under the lock is the longest thing, as suspected, at a sixth
    of a millisecond for what the test program retypes. Left open:
    three single boots with a hold of 7.3, 16.0 (both `Retype`, at
    6f5d6e1) and 12.4 million counts (`Thread.Suspend`, e15fc6f),
    2 to 4 ms, on a host that others' programs load; whether the
    host took the processor away inside the hold or the kernel did
    that much work is not told apart by this measure. To tell: keep
    beside the longest hold the count of its steps, or read the
    hypervisor's steal time. And one budget run past its end by
    9.5 million counts (2 ms) in one boot, where the others are
    7,676 to 82,960: the same question.
    **The count-down timer's 80 µs is not the timer slack.** Two of
    the five runs had Vaahana's `VAAHANA_TIMERSLACK_NS=1` (its PR
    160; the line is in the logs 39 times a run): the image whose
    timer counts down was 293,900 and 357,876 counts late, as the
    plain runs (321,532 to 352,288). What the slack did change:
    timers set by a count came early in those two runs, 1 to 3 in
    five of ten boots, by 20,964 to 39,972 counts (5 to 9 µs),
    never in the plain runs; under the bound the boot test holds
    them to. KVM gives a deadline timer early by its own advance
    and a tighter host timer shows it. The 80 µs is then KVM's path
    for a timer that is not a deadline timer, and is written as a
    quirk of that hypervisor; a real processor's own count-down
    timer is on the list of what a real machine owes.
    **Reviewed 2026-12-24 (of 2726d50): lowered to Low, open.**
    Asked and built (6e5f9a6): the kernel's work beside its
    longest hold (bytes zeroed, counted by the hal's memory in a
    test image; looks of a waiting call), and a case of the root
    test that retypes the largest frame. Under KVM at 0429c55 (five
    runs, 186 of 186): the 2 MiB `Retype` holds the lock 0.20 to
    0.25 ms on the quiet host, the longest entry in every boot;
    under the reviewer's 1 ms, so zeroing in preempted steps waits
    and the number stands in kernel spec §8 as the worst hold a
    program can cause. The count told the host's time from the
    kernel's in two loaded boots (1.6 and 2.0 million counts for
    4,288 bytes zeroed). Not reviewed.
  - **C-T-10 (Medium, the reviewer's; built 2026-12-24; closed by
    the reviewer at 1af4715: see hal spec §10x "The page is the
    kernel's own"). From that review, built and not reviewed:
    `endorse` and `write_frame` refuse the kind themselves (plants
    found), the executors count is asserted below the mark, and
    core spec §4g has the rule for any later kernel-written
    target.**
    A sealed frame cannot
    carry C-T-8's offset, so the page would be made anew the day
    resume exists, and every program's mapping with it. It is to be
    a kernel-owned boot frame of its own kind before anything depends
    on it: not from an untyped, never retyped, its capability mapped
    to be read only (`Map` with write or run refused as `WrongKind`),
    the last delete removing the mappings and leaving the memory,
    the kernel alone writing it under the version word. Plant: map
    it to be written (found, with nine others). Taken at once from
    the same review:
    the sum of count and offset is made in 128 bits and the product
    in two halves, so a count near the counter's end with an offset
    does not wrap and time does not go back (host test; the plant
    "sum in 64 bits" is found); the ABI says a program must do
    without the page where the rate is not known.
  - **Review of f18f82f (reviewer, 2026-12-25; no High).** The
    short wait as a host test is enough. `Ack` with write alone
    is right. **C-B-6 (Low, built):** `InterruptTime` needed
    write on the control, so that watching a core's time took
    the power to hand it out; it needs read and no more now
    (`Kernel::held`), and a kernel test has a read-only copy
    answered and refused `Configure`, and a write-only copy
    refused the answer.
  - **A word for a call's answer, and the two read paths (mine,
    2026-12-25; reviewed, see above).** `IRQHandler.Ack` answers the
    handler's count, `SchedControl.InterruptTime(core)` the
    core's (a new method, 58 now). First message register and a
    header of one word, only with status nought. To attack: what
    the registers hold after a refused call (as they were), a
    caller that reads the word of a method that answers none
    (its own register, unchanged), `Ack` on a handler it may not
    write (refused before any count is read). Also the short
    wait the reviewer asked for: a host test (kernel `boot.rs`)
    with a wait of 5,000,000 counts and an interrupt 50,000
    early, which `early_far` keeps and a 4096th of a second
    would pass. On the host's mock clock, not on a machine: the
    image's waits cannot be made the only ones.
  - **Review of ac5c6b1 (reviewer, 2026-12-25).** Interrupt
    cost counters closed. The early rule: a floor and a part of
    the wait, not a fixed part of a second; a plant at 1%; and
    the image to check that no wait ends `TimedOut` before its
    count. Built (hal spec §10z): `EARLY_FAR` against a 1024th
    of the wait and 20 millionths of a second; the 1% plant is
    found on the software machine, though the first rule would
    have found it too there (a long wait); `other-core-times-out`
    reads the counter after the answer.
  - **The early count failed under KVM (mine, 2026-12-25;
    reviewed, see above).** At eede774 two of three KVM runs counted 1 to 3
    early timer interrupts (TSC-deadline images only) where the
    boot test wanted none; three runs at 49fec04 had none, by
    luck. Not a wrong rate: the waiting loop read the time
    before asking whether the timer fired (fixed), and a
    hypervisor may deliver a little early. The test now wants
    none early by more than a 4096th of a second (`EARLY_BY`).
    Lesson: three clean runs were not enough to call a count of
    nought a property.
  - **Interrupt time counted (mine, 2026-12-25; shape reviewed
    before, the build not).** A word for each core and one for
    each handler, counted from where the lock is taken (the
    reviewer's condition: never the wait for it, which would be
    a timing channel into other cores). Hal spec §10y. No call
    reads them yet (no answer word); the test image prints them
    and the boot test checks that the handler's grows in the
    storm and that the core's is never under its handlers'.
  - **Review of 3eef80b (reviewer, 2026-12-25).** C-B-4, C-B-5
    closed. C-T-9 closed with its plant at half the rate: the
    spread of one part in 1024 is below what a control on the
    time counter can see, and its direction rests on the hal
    test of `once_rate`. The split of `arrive` in the first
    group stays owed.
  - **The count owed for C-T-9 (mine, 2026-12-25; reviewed, see
    above).**
    As the reviewer asked: timer interrupts that come before
    the count they were set for, for each core (`Kernel::early`),
    said by the test image, nought wanted by the boot test in
    every image. The plant it named (keep the lowest rate) is
    NOT found: the count stays nought, because rates within one
    part in 1024 are early by less than the entry takes. Half
    the rate is found (8 early, three tests fail). So the count
    is a control for a wrong rate, not for the spread; the
    spread's direction rests on the reading of `once_measured`
    and the hal test of `once_rate` alone.
  - **Review of aa2455e (reviewer, 2026-12-25; no High).** C-T-9
    closed apart from the owed count and plant. The long hold of
    the first measured group is cleared as no regression. Asked:
    that forgetting an interrupt table entry posts its command
    and returns (it does: `iommu.rs` `command` waits only while
    the buffer is full, bounded, and for no completion), and one
    run with `arrive` split once (storm decision, entry set,
    entry forgotten, signal) and the event log emptied before
    the device test.
  - **Review of a257dd7 (reviewer, 2026-12-24; no High).** C-B-3
    closed. No unbounded gain by drawing interrupts: what is not
    charged is the kernel's handling time, about four arrivals
    for each `Ack`, and each `Ack` is a charged call. Open:
    **C-B-4 (Low)** put `uncounted` into the model as a step
    that moves the count's start later by a bounded amount, so
    that the comparison sees it. **C-B-5 (Low)** the timer's
    register is written on every way out of an interrupt, which
    is an exit to the hypervisor under KVM: write it only when
    the earliest count changed, and measure again. Asked for:
    interrupt time counted for each core, and for each handler,
    so that a scheduler can see who costs whom. For C-T-7:
    calibrate three times over about 10 ms and refuse if they
    differ; round so that the timer is late, never early; the
    image that hides the CPUID bit is the positive control.
  - **Budgets in the hardware layer (mine, 2026-12-24; reviewed,
    see above).** Hal spec §10y. `Configure(sched, budget,
    period, core)`; time without an end only by its name
    (`ENDLESS`, period nought), said in the ABI to be never
    preempted, and counted for each core (the two conditions of
    the model's review). An interrupt's time in the kernel is
    charged to nobody. Root test with a thread that never
    yields, on the program's core and on another. C-T-7 (no
    TSC-deadline) is not in it: such a processor is refused at
    boot by name; a timer for it is the next step.
  - **C-B-3 (Medium, reviewer, 2026-12-24; closed in the model
    and the kernel, not yet closed by the reviewer).** A thread
    out of time kept its revoke: the subtree stayed marked for a
    period, which can be 2^62 counts. Now running out of time
    gives the revoke up, as Suspend does; the rule "a thread with
    a revoke can run" is whole again. Test and plant in the
    model. From the same review: the bound "after a rebind, two
    budgets at most in a period" is stated in kernel spec §8.2
    with a test that stands at it.
  - **C-B-2 (Medium, mine, 2026-12-23; closed in the model,
    accepted by the reviewer 2026-12-24).** The charge went to the SchedContext the thread
    was bound to when its core counted: unbind just before the
    budget ends, let the core count, bind again, and the thread
    ran for nothing. Now the charge goes to the context the core
    read when it took the thread (`charge_context`), bound or
    not. Kernel spec §8.2. Two tests, two plants found. Periods
    are at most 2^62 counts.
  - **C-B-1 (Low, reviewer, 2026-12-23; closed in the model).**
    `wants()` left a run with stale budget words out and said
    nothing. Now `JoinBroken::StaleBudget` after every step for
    such a run that has not been told; the plant "other words
    are not told" is found by the budget enumeration and by a
    hand test; `tell_timer` off is found by `joined_clock`'s
    enumeration, and the budget enumeration asserts nothing is
    late without it. From the same review: the charge is the
    thread's that ran before the step (test and plant); time
    without an end stays, on two conditions owed by the kernel
    step (the ABI says it owns its core; the boot lines count
    them per core).
  - **Budgets in the model (mine, 2026-12-23; reviewed, nothing
    High).**
    Kernel spec §8.2 "As built in the model": a budget and a
    period for each SchedContext, cores that charge the thread
    they run and set their timer for the end of its budget, a
    context out of time on its core's timer until its period
    ends, other words told to the core that runs the thread by
    the record a stop uses (C-T-5). 12 tests, 20 of 20 planted
    faults. Six choices listed there for the review, among them
    that time without an end is kept.
  - **Budgets, a design note (mine, 2026-12-23; reviewed).** Kernel
    spec §8.2. The seam of two budgets back to back is taken for
    this version; a thread pays for its own calls and not for an
    interrupt that is for someone else (its clock stops across the
    arrival, the time is counted for the handler). **C-T-5 (Medium,
    taken into the note, to build):** `Configure` on a context whose
    thread runs on another core reaches that core by a record.
    Point 6 now says that a context whose budget is its period is
    left on its core only when priorities exist.
  - **Interrupts for drivers in the model (mine, 2026-12-23; not
    reviewed).** `model/src/irq.rs` and the joined model: hal spec
    §5e, "H5-16 as built in the model". C-H5-32 is built as taken:
    the handler's copy of the Device capability is a leaf in a slot
    of its own, and the step that empties the slot unbinds the
    handler (`handler_lost`, from the one place a slot is emptied).
    The plant the review asked for (the unbinding left out; revoke
    the Device the driver's copy came from, then fire) is found by
    the model's own invariant and by two tests. Said differently
    than the note had it: *deleting* the capability a handler was
    issued through does not unbind it, only revoking does, as for a
    thread's address space (the copy is hoisted to the parent, who
    can revoke it). Two rules of the joined model, each shown
    necessary by switching it off: a handler that is unbound is
    named in the call's record and held until the record is retired
    (off: a core's page names freed memory after one call); its
    vector is given to nobody until the record is retired, not just
    until its core has answered (off: with the IOMMU still to
    answer, the old group's device fires the next group's handler,
    found in three steps). Plants: 18 of 18 found.
    **Reviewed at 4ae7ffc: no High; C-H5-32 closed.** Taken from the
    review: a group's index is kept until the record is retired, as
    the vector is (rule `entry_waits`, shown necessary); a handler
    takes one notification, once, and losing it unbinds the handler
    for good like losing the device; plants for both found (20 of
    20). Conditions for `columen-core`: lockstep maps the per-core
    slot (pending, count, stormed) to the model's handler state and
    takes the arrival without the lock one memory operation a step;
    an arrival that delivers nothing, a stormed one included, still
    acknowledges the interrupt controller and never stops the
    machine. Not in the model:
    spans longer than one entry under the IOMMU's memory (each index
    is remembered alone), `SetAffinity`, pins of the I/O controller.
  - **Interrupts for drivers in `columen-core` (mine, 2026-12-23; not
    reviewed).** `core/src/irq.rs`, `core/src/cores.rs`, the three
    calls in `kernel/src/call.rs`: hal spec §5e, "H5-16 as built in
    `columen-core`". **A change from the shape the review saw, for the
    review to judge:** there is no per-core page read without the
    lock. Every arrival takes the kernel's lock (`Kernel::arrive`);
    the handler a vector is for is two words in the core's own block,
    written and cleared under the lock; pending, the count and the
    storm mark are in the handler's header. **This reopens
    C-H5-31** (Medium, taken): there a device was to take the lock at
    most once for each `Ack`; as built it takes it for the arrival
    that delivers, for three that are counted, and for what the IOMMU
    still sends until it has forgotten the entries. Bounded for each
    `Ack`, not once. Open until the review accepts the bound or the
    unlocked count is built into the hardware layer's entry; the
    storm run under KVM is to measure it. The review's conditions
    (1) and (2) were about the unlocked reader and fall away with
    it; the lockstep refinement map the review asked for is
    then the plain comparison of handler state and vector words after
    every step. Condition (3) holds and is tested: six handlers
    revoked with their Device go two to a record. Condition (4):
    `IrqControl` is the right to take the vectors of any core (kernel
    spec §3.2). **Found by the comparison, in the model:** (a) the
    model named an unbound handler's group among the groups whose
    Device the IOMMU was told of, so `IssueDevice` was `Busy` where
    the kernel is not: the model keeps the two apart now
    (`irq_groups`); (b) a Device that goes together with its domain
    in one call: the kernel marks the group told and `IssueDevice` is
    `Busy` until the IOMMU has answered, the model answered `Done`:
    the kernel is right, the model names the group now; (c) the
    model's record weight did not count handlers; (d) the model
    checked nothing of the core named at `IssueHandler`
    (`handler_cores`). **Open, Low:** `AlreadyBound` looks at every
    vector of every core under the lock; `Ack` answers with the
    status alone, since a call has no word for an answer yet, so a
    driver is not told that its entries had been off; the kernel
    crate gives its cores no vectors until the hardware layer
    delivers a device's interrupt, so in an image `IssueHandler`
    answers `NoVector` (tested as that). **Plants:** 26 in the
    kernel's code and the mock machine, 25 found by the lockstep
    tests; the one not found takes away the comparison of the core
    and vector in `arrive`, which nothing reaches (a vector's words
    name a handler only while it is bound there or a record holds
    it): kept as a second check. One plant (a vector given before
    the record is retired, with the group rule left on) was found
    only after a hand case was added for it. The model's 21 plants
    are found again after its changes.
    **Reviewed at 497be7a (arrive and arrived read; no High).** The
    lock on every arrival is accepted, with no unlocked word: a
    driver makes its device take the lock about 1 + 3 times for each
    `Ack`, plus what was on its way before the IOMMU forgot, a small
    constant over what any program gets by making calls. **C-H5-31
    closes on the storm run under KVM**, which has to measure
    `arrive`'s hold of the lock (worst and median), the wait for the
    lock another core's calls see during the storm against a run
    without it, and the arrivals counted after the storm mark is set,
    which must stay small and not grow with the storm's length.
    **Measured 2026-12-23** (Vaahana with KVM on the box, commit
    4089177, three runs with three processors and one with 16; table
    in the hal spec §5e, "Under KVM"): of 20,000 unanswered messages
    18 to 46 passed before the entries were off; `arrive`'s hold of
    the lock was at most 14,608 to 43,956 counts of the time counter,
    half under 4,096 to 8,192; the wait for the lock by another
    core's 514 entries was at most 308 to 880 counts with the device
    quiet and 19,492 to 48,576 in the storm, half under 64 to 256 in
    both. The box was loaded (3.5 to 8). For the review to close.
    - **C-H5-34 (Medium, a check).** `arrive` answers a fault when
      the core has a record of its own. That is right only if no
      interrupt is taken while a core has a record. It is so by how
      the image is built: the one place the kernel sets the interrupt
      flag is the halt of a core with nothing to do
      (`columen_idle`), and a call that waits for answers polls with
      the flag clear until its record is retired, never reaching
      that halt. Owed with the hardware layer's step, where a
      device's interrupt first arrives: the invariant in the spec
      (a core has a record only with its interrupt flag clear), a
      check of the flag where the wait polls, and the plant (the
      flag set in the wait loop: the machine must stop with that
      said, not at `arrive`).
      **Built with the hardware layer's step** (hal spec §5e, "H5-16
      as built in the hardware layer"): the invariant is in the spec,
      the image checks the flag each time a waiting call takes the
      lock again, and with the flag set in the wait loop six boots of
      the smoke run stop with "interrupts were on where a call waits
      for other cores", none at `arrive`. For the review to close.
      Closed by the review of 7159c23, with C-H5-31.
    - **C-H5-36 (Low, by the review of 2445d61, built).** A core
      that waits again without telling the kernel of an interrupt it
      took was found only by the boot test running out of time. The
      waiting loop now looks at the interrupt controller once more
      before it halts and stops the machine with "an interrupt was
      taken and never handled"; planted, the boot stops with those
      words. With the same change the QEMU run of the boot test is
      taken out (hal spec §5d, "One emulator").
    - **C-H5-35 (Low, a check): closed by the count.** A handler's
      copy can be the last capability to its Device only when no
      other handler is bound to it, since each bound handler holds a
      copy; what the leaf round then does is take the Device out of
      its domain, which does not go round again. Test: the issuer
      deletes its Device capability, then the handler is deleted
      (`a_handlers_copy_that_is_the_last_capability_takes_the_device_with_it`).
    - **Least privilege (taken).** The handler's copy of the Device
      capability carries no right at all (it had read and write);
      its copy of the notification's carried the write right alone
      already.
  - **The smoke run under Vaahana (mine, 2026-12-23; Shankar: Columen
    uses Vaahana instead of QEMU).** `scripts/columen-smoke.sh`
    boots under Vaahana with KVM where there is KVM and falls back
    to QEMU's translator elsewhere, which it calls a check before
    the real one. The trace checks read Vaahana's lines; they do not
    count by reason, since Vaahana names a refused SMI
    `delivery-mode` where QEMU says interrupt control. Two places
    where Vaahana is the more faithful: a copy to where interrupts
    are written is judged under the device's own number (Q-35 is
    QEMU's alone), and the device raises its pin whenever its
    status stands with messages off. First run on the box (85607a7,
    Vaahana 1187ad3 under KVM): 134 of 138, every boot ended as it
    should and the trace checks held; the four that differed were
    checks of what QEMU's translator does (a feature waived, memory
    type ranges cleared at a processor's start, a rate that has to
    be measured), now told apart by machine: 138 of 138 twice at
    dafc14d (logs `~/atrium-vm/columen-h4/committed-dafc14d/`).
    In the cloud, where there is no KVM, the script runs Vaahana's
    software machine (`--accel soft`, Vaahana 07fb5db): 138 of 138,
    called a check of the script and the boot and no evidence of a
    processor. QEMU is used only where no Vaahana is found.
    Owed from Vaahana's own runs: the DMA test's step 37 must
    accept any function number of the group (an alias), and
    (Low) the kernel maps 512 KiB for each unit, which stops the
    boot when two units' registers are 16 KiB apart.
  - **C-H5-31 (Medium, by the review of the note H5-16, taken into
    the design, nothing built):** the entry of a device's interrupt
    took the kernel's lock, so a storming device put every core
    behind the core it hits, bounded by a limit that needed a timer
    that does not exist. Now: arrivals while the handler is pending
    are counted and acknowledged without the lock; the lock is taken
    once for each `Ack`; at `MOST_UNANSWERED` the entry is written
    disabled. Owed with the code: the slot in the model, the plant
    (an arrival that takes the lock while pending), the lock's hold
    under an `edu` storm on the box. With it, Low: notifications are
    hints (late arrivals), vectors given in turn, a span of indexes
    for a device with several messages, the order of writes for the
    device entry's third word.
  - **C-H5-23 (Medium, by the review, closed in code, owed on a real
    unit):** the exclusion range. `start` wrote the base as nought
    already; now the limit too, and the base is read back, before the
    unit is on. Planted: the unit keeps the range in use either way:
    refused, the control register not written. The boot test's
    firmware leaves one in use for all devices. An IVMD that asks for
    exclusion keeps its group back like one that asks for unity.
  - **C-H5-24 (High by my reading, mine, found by the KVM run of
    8edf4a7, fixed, not yet reviewed):** `start` switched a unit on
    with new tables and told it of nothing: a unit that the firmware
    had on could go by entries, interrupt tables and translations it
    read from the firmware's tables. Every earlier run passed, since
    the cloud's emulator keeps nothing across the switch. Under KVM
    with a split interrupt controller the routes of the I/O interrupt
    controller's pins, made by the test loader while the unit was
    off, stayed, and the pin interrupt arrived: the kernel stopped at
    vector 86 in all four runs. Now `iommu::forget_all` after every
    `start` (hal spec §5e). Host tests for both ways of saying it and
    for a unit that takes no commands; the boot test sees the command
    before the first wait.
    The second KVM run (c116780) shows it take: the pins' routes
    are asked for again and refused. The pin still arrives there, by
    QEMU's fault (Q-37).
  - **C-H5-25 (Medium, by the review of fc4ddee, closed by the
    review of 4779fb2):** nothing masked the I/O interrupt
    controllers' pins: from the firmware until the unit was on with
    the kernel's tables a pin's interrupt was judged by nobody, and
    the test's own unmasking in the loader made routes that a
    hypervisor kept (Q-37). Now the boot core masks both old
    controllers and every pin of every I/O interrupt controller the
    firmware names, and reads each back, before any unit is touched
    (hal spec §5e); a pin or line not known to be masked stops the
    boot. The test's unmasking moved into the kernel's boot, after
    every unit has answered (`pins`, test and smoke images only), and
    the loader's unsafe block for it is gone (boot image 26 lines).
    Host tests: `hal/src/ioapic.rs` (4), `Reach` reaches a
    controller's two registers alone, the boot test
    `every_pin_is_masked_before_an_iommu_is_touched` (order against
    the unit's first write; a pin that stays open, a controller of
    200 pins, an old controller's line that reads open: each stops
    with no unit written). KVM run of 29ffa78 on the Ubuntu box:
    `--test` and `--test-pins` four times run to `columen: idle`; in
    the pin runs all 64 requests with vector 86 under the
    controller's number are refused and none is passed on, where the
    two runs before stopped at vector 86; `--smoke-open` stops at
    vector 81 as it must; without interrupt remapping (`intremap=off`)
    the pin arrives, as nothing is there to refuse it. Logs
    `~/atrium-vm/columen-h4/committed-29ffa78/`. That the boot core
    takes no interrupt in that time is said, not tested: nothing in
    the boot sets the flag.
  - **C-H5-9, the second half (built, not yet reviewed):** `Attach`
    reads the group's path again (hal spec §5e, "`Attach` reads the
    group's path again"). As the reviewer asked: the reads are in the
    hardware layer (`pci::watches` at boot, `Machine::path_stands` at
    the call), the core's `attach` takes the answer through an
    argument and asks once, after every other refusal and before any
    change; the model has the fact per group (`State::path_moved`)
    and refuses with the new `PathChanged` (33), and the lockstep run
    changes paths at random (asked and refused counts must both be
    above nought). At most 128 reads for a group, or the group is not
    given out; ARI forwarding on a port keeps what is below it back
    (reviewer's addition) rather than walking functions 8 to 255.
    Planted: the core ignoring the answer (lockstep: four tests
    fail), the header's bits not watched (the hal test names the
    change it misses). Not shown: a path changing on a running
    machine; no emulator run changes one.
  - **C-H5-28 (Medium, by the review of 101cdfb, holds as built; a
    test added, not yet reviewed):** bridges above a group that are
    not its members must be watched for it. They were: my note to
    the review said otherwise and was wrong. `pci::watches` watches
    each bridge for the group of everything behind it, at any depth
    (who it is, header, the three bus numbers, the access control
    word, ARI forwarding); the first test had it one bridge up, and
    `every_bridge_above_a_group_is_watched_for_it_however_far_up`
    has it three up with seven changes. Planted: only member
    bridges watched (three tests fail). Also taken from that
    review: what the check is for and what it costs, said in §5e;
    the lock's longest hold with an `Attach` is owed from the next
    box run.
  - **C-H5-28: closed by the review of aab5945.**
  - **C-H5-29 (Low, by that review, holds as built; made plain and
    tested, not yet reviewed):** a bridge whose own group is kept
    back must still be watched for the groups behind it. It was:
    every function there is has a group, given out or not, so the
    walk passed none over. The walk now passes over only a unit's own
    function, whatever the groups say, and
    `a_bridge_that_is_kept_back_is_still_watched_for_what_is_behind_it`
    has a root port the firmware asks memory for above an endpoint
    that is given out.
  - **The unit's log (H5-10), built, not yet reviewed:** hal spec
    §5e, "The unit's log". What the review said it will check:
    overflow is counted and never a stop (hal test
    `a_full_log_is_counted_and_started_again_and_is_no_error`);
    events are bounded (32 a look, the writer's place only as an
    offset inside the log) and parsed by kind only
    (`amdvi::event`); the log's page is out of `Ram`'s reach (the
    kernel boot test loads and stores it and is refused). Not
    shown: an overflow in an emulator (quirk Q-38); a fault of a
    unit's own on a machine.
  - **C-H5-29: closed by the review of c96710d.**
  - **From the review of c96710d (the unit's log), taken:** nothing a
    device can cause may be a fault of the unit's (hal test
    `nothing_a_device_can_cause_stops_the_unit_or_the_machine`:
    codes 2, 8, 9 and every unknown one, with a full log each
    round, never an error); code 7 is with the unit's own only while
    no device has a translation cache of its own, written at
    `amdvi::Kind`; a restart never switches the unit itself off
    (every control word written has bit 0) and happens at most once
    a look (no loop in `iommu::events`).
  - **The lock's longest hold, measured (asked by that review):**
    under KVM it is `DmaDomain.Attach` or `Detach`, 0.45 to 0.72 ms
    on a busy box (hal spec §5e, "The lock's longest hold"); the
    time goes to telling the units, each write a way out to the
    emulator, not to the configuration reads. Not yet measured on a
    machine.
  - **A fault of the test program's, found by Vaahana's first run
    with its own AMD unit (2026-12-23):** the program read a
    device's registers before switching its memory decoding on.
    Fixed; QEMU's firmware had hidden it.
  - **C-H5-30 (Low, by that review, open):** a machine that attaches
    nothing never looks at the logs after boot, so a hardware error
    of a unit goes unseen. Owed: a look on a slow timer tick, one
    read of where the unit writes, until the unit's own interrupt
    exists. There is no timer tick yet.
  - **C-H5-26 (Low, by the review of 4779fb2, built, not yet
    reviewed):** the boot looks at the flag (`Platform::interrupts_on`)
    before anything of an interrupt controller or a unit is touched
    and again when every unit has answered, and stops
    (`Stopped::InterruptsOn`) if the boot core takes interrupts at
    either look. Kernel test
    `the_boot_core_takes_no_interrupt_until_the_iommus_have_answered`
    (on from the start: nothing is written; switched on while the
    units were started: seen when they have answered). The first
    time the core does take interrupts is when it idles or leaves
    for a program, both after `boot` has returned.
  - **C-H5-27 (Low, by the same review, half built):** every local
    vector, the processor's own two pins among them, was already
    masked on every core by `apic::on`; each is now read back
    (`Refused::Local`), but for what the controller alone sets.
    Open: the second pin as a non-maskable interrupt where the
    firmware's table says so. It is masked everywhere, the safe
    side, and a machine's hardware-error interrupt does not arrive.
  - **C-H5-10 (Medium by the review, closed):** a Device issued again
    while a record that changed where its group stands was unanswered
    could be attached at once, while the IOMMU might still go by the
    old entry. Now `IssueDevice` is `Busy` until the IOMMU has
    answered the record that last told it of the group (it adds, so
    "busy" is allowed). The kernel keeps that record's number beside
    the group's header (a group's place is 128 bytes now); the model's
    records name the groups of the devices they name. Only a caller
    that may issue is told "busy". Lockstep case
    `a_group_is_issued_again_only_when_the_iommu_has_answered`.
  - **The review of cb5cb59 (no High, read without probes).** Besides
    C-H5-10: (2) a detach on one core and the domain deleted on
    another leaves the domain and its top table held until the IOMMU
    has answered: lockstep case
    `a_domain_deleted_after_its_device_left_stays_until_the_iommu_has_answered`,
    and after every lockstep step the mock's remembered entry of each
    group must lead to a domain and a top table that are still there
    (counted when one is kept with no capability left). (4) Other
    ways to change what an entry leads to: a domain deleted with
    devices attached blocks each in that call (`detach_devices`); a
    top table's last capability going by Delete, Revoke or the
    deletion of its untyped memory all pass the one `detach`, which
    marks the domain's groups; a Device capability is the root of its
    own derivation tree, so revoking IommuControl takes none away, and
    the last one going is a detach; the entry's other fields do not
    change, since a top table is always the top level and a domain's
    entry always allows reading and writing (what a device may write
    is in the tables).
  - **C-H5-12 (Low, mine, closed):** the model kept what the IOMMU
    remembers by Device object, the machine by group. The review
    asked for the two views to be compared after every lockstep step;
    the comparison failed at once in
    `a_group_is_issued_again_only_when_the_iommu_has_answered` (an
    object number given to another group's device took the old
    group's memory with it). The model now keeps it by group, as the
    machine does, and the comparison stays.
  - **C-H5-13 (Low, by the review, closed as a rule):** a Device
    capability is the root of its own derivation tree, so nothing
    revoked above it takes it back. Whoever issues a device keeps the
    capability it was issued and hands the driver a copy: a revoke of
    what was kept takes the copy, and deleting what was kept takes
    the device from the driver's domain, with no capability to that
    domain. Kernel spec §3.2 (Device) says so; lockstep case
    `a_device_handed_to_a_driver_is_taken_back_by_whoever_issued_it`.
    The kernel does not refuse a move of the original: the root task
    is the only issuer and the rule is its own to keep. If issuing is
    ever delegated this has to be looked at again: a delegated issuer
    could hand out its original.
  - The serial writer's bound on a line's wait for its turn
    (`Ports::TURN_LOOKS`) is raised only in the hal's test module; the
    machine's ports are pinned to 2^24 by a constant assertion in the
    arch crate and the default by a hal test.
- **C-H5-1 (Low, mine, open):** `pci::groups` takes a bus that no
  bridge leads to for a root bus (it cannot tell several host
  bridges from a bridge whose bus numbers are broken without the
  firmware's namespace). Functions listed behind a broken bridge
  would be apart from it.
  **C-H4-1** was open until the third batch. 38 planted faults: 36 found at once, two (a caller that keeps looking with the lock; start tables taken above 4 GiB) after a test was sharpened for each.
- A fault of the first program's own thread with nowhere to report it stops
  the machine (kernel spec §4.3a): accepted, the root task is in the critical
  set.


## Memory taken back, and the cells' workspace in the gate (2026-12-27, not reviewed)

- **C-MM-1 (Medium, from the memory manager's note), the kernel's side:**
  which names lead into memory that was revoked. The list is kernel spec
  §3.4b, made by reading each link and then by test: 23 cases in four lockstep
  tests, each of which makes the link, revokes the range, checks that all of it
  can be handed out again and makes the same kind in the same place. No link
  survives. Planted, one at a time: the birth stamp not compared for a ticket,
  a bound grant and a trap page; the caller of a dying Reply object, the waiter
  of a dying notification, the handler that loses its notification, a reserve
  and lent time left as they were; a record retired without the IOMMU's answer.
  Nine of nine found. Three things the design above the kernel has to know: a
  trap page or a handler's notification must not come from memory that is lent,
  and a dead ticket is its holder's to delete.
- **The gate covers `columen/cells`** (`columen-rt` and the root task, on main
  since 1916702): format, lints, docs, tests, the three lints on unsafe code,
  and a count of its own in `columen/TRUSTED.md`, apart from the kernel's.
  The reviewer accepted the kernel's side of C-MM-1 (608c1dd9).
- **C-MM-2 (Low, the reviewer's), built another way than it asked:** the list
  in §3.4b was made by reading. The review asked for every stored name of an
  address and a birth stamp to be of one type, with a check of each such name.
  A type covers the links that use it; a link stored as a bare word is the one
  to fear. So the lockstep harness reads the kernel's memory itself, after every
  step of every walk: headers, CNode slots, the bodies of threads, spaces,
  endpoints, notifications, Reply objects, SchedContexts and handlers, and the
  cores' blocks. A word that has the address of a header whose object is gone
  is allowed at a listed place only (`STAMPED`), and each of those has the birth
  stamp beside it. About 300,000 such names are met in a run, at eight of the
  ten places listed (the other two are the second and third entry of a core's
  record). Three were missing from §3.4b's reading, all of them stamped: who
  took the caller a Reply object holds, and two of a core's own, whose time it
  counts and whose it last ran on. Planted: a thread that also remembers its SchedContext
  in a spare word, which the model does not know. 33 tests fail by it. Not
  covered: a name by the address of a body and not of a header (the entries of
  page tables, and the top table a core has loaded, both walked by the
  harness's machine), and names by slot address (a bound notification, a fault
  endpoint until C-F-5), which are looked up through the CNode each time.
- **The machine of the kernel's host tests is a module of its own**
  (`columen/kernel/tests/rig`), so that tests of the cells' crates run against
  the kernel and not against a kernel written for the test.
- **C-IPC-8 (Low, the reviewer's), built:** a `ReplyRecv` whose receive
  succeeded looked the same after an answer that went and after one whose
  caller had left. Now the status says `ANSWER_LOST` (bit 34, never beside
  `REPLIED`) with whatever the receive ends with, at once or after a wait,
  once; what the answer named stays the server's. The two things a server may
  have yet to hear are one value of the thread, `Answered` (`tell_later`,
  `untold_of`), alike in kernel and model. The walks of three cores compare,
  for every `ReplyRecv` made as a trap, how the model let the caller go with
  what the thread is told and where, and meet a lost answer both beside an
  error and with a later message. Host tests: beside an error, with a caller
  that already waits, and with a message long after. Nine planted faults, nine
  found. In the root test image a server that answers nobody is told so once,
  with the next call (cases `reserve-serves-a-message`, on both cores), which
  the smoke test asks for. The runtime of the cells (`Served::answer_lost`) knows the mark; its
  `hand_over` keeps its way. `ANSWERED_WITHOUT_CAPS`, which nothing used since
  C-IPC-4, is gone from the ABI.
- **C-MM-2 and C-IPC-8 accepted by the reviewer** (2026-12-27).
- **C-F-5 (Low), built:** the fault endpoint was a slot address looked up in the
  faulting thread's own root CNode, so a cell had to hold a capability to its own
  handler, could call it, and could stop its reports by emptying the slot. Now
  the thread holds a child copy of the capability its owner named, in a slot of
  its own (kernel spec §4.3a, core spec §4j). With it, C-F-2's rule (a new root
  forgets the address) has no object and is gone. New directed tests: a thread
  that holds the last capability to its fault endpoint, with callers waiting there,
  lets go a step at a time by another choice, by its own deletion and by a revoke
  of the endpoint's memory, in the model and side by side. 18 planted
  faults, 18 found.
- **C-L-15 (Medium, found by the cells' thread in its boots), built:** a passive
  server whose reserve was used up answered with `ReplyRecv`; the answer gave the
  lent time back, and the receive was refused with `NotConfigured`, though a
  server with no SchedContext may wait there. It had to stand still for the
  reserve's next period and call again, and its callers with it. `may_receive` lets
  a thread on its reserve wait whatever is left in that. Directed lockstep test
  (used up, and with no time in it at all), which fails without the change. A
  thread that has used up time of its own needs nothing: a core counts at the
  end of the call.
- **C-T-18 (Low, found by the cells' thread in its boots), built:** the test image
  sometimes said that a timer came early, by up to the whole of a two-second wait.
  A core's timer is set, then set again for a later count; if both counts pass
  before the core looks, two interrupts come. The first look forgot both counts, so
  the second interrupt was judged against the next deadline. Nothing but the count
  of early interrupts was wrong. `expire` keeps the later count now until the
  interrupt after. The host test (`two_threads_of_one_core_take_turns_by_yield_wait_and_signal`)
  fails without it, and still counts an interrupt nothing was set for. On boots in
  the software machine: none in eight with it, one in nine without, which shows little.
- **C-T-20 (Low, open; the cells' thread, 2026-12-30): one early timer again.** One of nine cells
  boots in the software machine said that an interrupt of a timer came 12,867,591 counts (12.9 ms)
  before its count. Everything else in that boot passed, and the latest end of a wait there was 28.8 ms
  late, so the host did stop it for that long at times. The image that found the software machine's own
  fault of this kind (mended in Vaahana's PR 187; it had shown three in one boot) shows none now in nine
  boots, three at a time, with waits up to 79 ms late. So it is another case than that one, in the
  kernel's count, the kernel or the machine: not known. An interrupt that comes too early costs a look at the
  clock and ends no wait. **Seen again on 2026-12-31**, in the sixth of
  eight boots: 2,048,769 counts (2.0 ms) early, the latest end of a wait 47 ms late, so about 2 boots of 17. The
  kernel's side was read for it: `expire` judges by the earliest count set since the last interrupt it
  took, and no order was found in which the kernel forgets a count that can still fire, as long as a
  write of the deadline replaces the one before it for good. Whether the software machine keeps to that
  (its timer's thread stopped by the host between finding a deadline passed and raising the interrupt)
  was asked of Vaahana's thread: it does, looking, clearing and raising are one step under one lock, and a stop
  of the host only makes a timer late. So the test image now keeps, for each core, the last 14 settings of
  its timer and interrupts it handled, and says them for the first interrupt that comes much too early, with
  what the processor's register held then (`Hasty` in the kernel image; tried by forcing one). **Recorded the same day** in
  a boot of the cells' (core 2, 3.6 ms early): the timer was set for 171,441,289,233, an interrupt was handled at
  171,441,680,730, the timer was set for 171,445,365,834, and an interrupt of the timer came at once. The kernel had
  forgotten the first count by then, which only `expire` does, so that count seems to have interrupted twice; or
  the interrupt that was handled was another one. The record did not say which, nor whether one waited: now it
  names the timer's own and says at each setting whether one of the timer's waits in the controller. Next: the same
  record once more, from the boots that run anyway. Nothing but the count is known to be wrong: the look finds
  nothing due and ends no wait.
- **A64-14 (High, the reviewer's, 2026-12-31; arm64 only, open):** a program may use the vector registers, and the
  arm64 kernel neither saves nor loads them, so a thread could read what the one before it on the core left there.
  x86-64 is not affected. As it turned out nothing could be read: with `FPEN` at 01 a program's use traps, which
  we had taken for the kernel's. The registers are to be saved and loaded with the others
  ([columen-vectors.md](../spec/columen-vectors.md) §8); built on the ARM thread's branch (9dc618690), for the round after this.
- **C-PS-1 (Medium-High while open, the reviewer's, 2026-12-31, on both architectures), fixed:** between a removal and
  the last core's answer another core could put a page table where a page of 2 MiB had been, or the other way round. A
  core that had not answered then had one address in two sizes, which stops some processors with a machine check: any
  cell with two threads could have tried for it, also on main up to dfdc7ee5a. Kernel spec §5.5 rule 9 is new:
  such a call is `Busy` until the place is forgotten. The record of a table that is taken out now says which addresses
  it was for. Only the place counts, so nobody can hold another back by removing elsewhere
  (`whoever_removes_elsewhere_holds_no_table_back`). Tests: both directions
  (`a_page_changes_its_size_only_when_nobody_remembers_the_old_one`), a device's page, a top table. Planted: no wait, the
  space alone, a top table without its place, the large page ignored, the table ignored, a device's small page let
  through: six of six found; and with the rule off in the kernel and in the harness's own reckoning, the look at what
  the cores remember finds the two sizes. (A top table whose record named fewer addresses is no fault by itself: the
  next one is for all addresses and overlaps it anyway.)
- **A DMA domain's page mapped anew before the IOMMU has answered (asked by the arm64 thread's work, 2026-12-31),
  fixed by the same rule:** harmless on the IOMMUs of x86-64, not allowed on an SMMU.
- **Whose entries were made nought (the arm64 thread's and the reviewer's question, 2026-12-31), built:**
  `Order::Cleared` says so, with the number of the space, so that arm64 forgets for one space and not for all. It stays
  a broadcast that is over before the lock is free. A shorter way, a store barrier there and the cores' own answers,
  was looked at and is not safe: nothing holds a small `Map` back from the place. On the Mac a missing broadcast does
  not show (its host broadcasts by itself), so that is owed to a board or to KVM on arm64.
- **A64-13 (Medium, the reviewer's, 2026-12-31, on arm64's address-space numbers), built in the core:** a processor
  has 255 numbers for spaces at the least, so a cell that makes spaces could have used them all and kept everybody
  else, the root task included, from another. A space now gets the lowest free number when it is made and, where none
  is free, the number 0, which all such spaces share and which a core forgets each time it loads one of them: nobody
  is refused, and only the spaces beyond the numbers are slower (`core/src/numbers.rs`). A number is free again when
  the space's memory is, which is after every core has answered the record that names the space. The sweep has a rule
  for it (`Number`): no two spaces have one number, and every number given out is a space's. Planted: a number given
  back as the space is destroyed, before the cores have answered: found by the sweep in all seven of the walks among
  cores that were tried. x86-64 does not use the numbers (decision H-D2).
  The lowest free number is found by a look at four words, under the lock of the call that makes the space, so nothing
  that grows is added to the longest hold (the reviewer's Low). x86-64's PCIDs, if they are ever used, are the same
  numbers under the same rule; that is said beside the numbering.
- **Who is waited for (asked by the arm64 thread, 2026-12-31):** every core but the one that calls, whether or not it
  runs anything, so a core that sleeps with translations of a space it ran is waited for too. That was so already and
  is now tested by itself (`a_core_that_ran_a_space_and_sleeps_now_is_waited_for`); a kernel that skips cores that run
  nothing fails that test and 20 others of the 23 among cores.
- **A counter read is held in order by the compiler too (Low, own finding, 2026-12-31), built:** the instructions that
  read a time counter were ordered for the processor (C-T-15), but the compiler was told that they touch no memory,
  and could have moved the read ahead of the lock or of a word another core wrote. Nothing was seen moved. The check
  script now refuses an unordered read of a counter in the kernel, with four planted ones.
- **A least lead of nought (Low, the reviewer's, 2026-12-31), built:** `Found::check` let it pass where nobody knows
  the counter's rate. It is refused now, and `rest::least_ahead` never answers it.
- **A64-3, A64-4 (Medium, the reviewer's, 2026-12-31, on arm64), built as far as the core goes:** what cores
  share without the kernel's lock is listed in [columen-orders.md](../spec/columen-orders.md), and the core announces
  each store to a translation table (`Mem::order`), which the lockstep suite checks over both architectures' tables.
  13 planted faults, all found. Every arm64 entry of a program is of one address space (`nG`), marked used, and
  never the kernel's to run: a test over all of them, 4 planted faults found. Open until an arm64
  kernel runs: the barrier before an interrupt to another core, cleaning before `CPU_ON`, the forms of `TLBI`, `ASIDBits`.
- **C-H4-3, one step more (2026-12-31):** the lock and the published page's reader are tried in every order of
  two cores over a memory that shows a load any value it may (`columen/hal/tests/orders.rs`). Left: a run
  on real arm64 cores.
- **C-F-5 accepted by the reviewer** (2026-12-27); it asked for the state of a thread
  whose queued report ends as the slot is emptied, which the model test asserts: it
  runs its instruction again, faults, finds no endpoint and stops, counted.
- **C-L-16 (from the reviewer's look at C-L-15), built:** a budget of nought makes a
  reserve that is never filled, and a server left on one stands still for good with
  the caller it holds. `Thread.SetReserve` refuses a SchedContext with no time
  (`NotConfigured`), and `SchedControl.Configure` refuses to take the time of
  one that is a reserve (`AlreadyBound`). `may_receive` is as it was: a server
  refused there would have nobody to tell and nothing to run on. The model's
  checker asks it of every state.
- **The bound notification is the thread's own (Low, asked for with C-F-5), built:** it
  was an address in the thread's own root CNode, which its program could empty.
  `Thread.BindNotification` names a slot of its caller's now, and the thread keeps a
  child copy with the read right (kernel spec §6.3a, core spec §4k). A receive that
  listens there ends with `PeerGone` when the copy is revoked.
  A server that does not wait in such a receive as that happens is not told; its next
  receive listens to nothing. Planted faults for this, C-L-16, C-B-10 and C-T-18: 26. Five
  were not found at first and have tests now (one of them showed a line the kernel did
  not need, which is gone), and one changes nothing: a SchedContext remembers whose timer it is on, so the
  order of two steps does not matter.
- **C-B-10 (Low, the reviewer's; the cells' thread asked for it too, for its
  scheduler), built:** `SchedControl.Configure` with other words made the budget whole,
  so changing a guaranteed budget from 300 to 301 of 1,000 and back gave its thread
  nearly the whole core. Now a period that runs goes on, and what was used stays used
  (kernel spec §8.2, choice 3), in the kernel and the model. Model test
  `a_budget_that_is_changed_goes_on_with_what_was_used_of_it`; the walk with budgets
  counts such changes, with some of the budget left and with none. To shorten a period
  does not end the one that runs, else two calls would again be a new budget.
- **Two things the longer reserves walk found** (it has eight times the worlds of
  a plain walk now, as the new calls shifted its rolls and one case was met no
  more). (i) In the kernel, older than C-F-5 and harmless: a lender whose time is
  called back and taken in one step (`SchedContext.Unbind` on lent time) goes on
  on its reserve; if that is another core's, the first core was interrupted for a
  thread it does not have. `Kernel::out_of_time` takes the interrupt back for
  a thread that went to any other queue, not only for one that went to none. (ii)
  In the harness only: a thread deleted by another core just before its trap has
  no saved registers to look at.

- **C-B-10, revised with the reviewer:** as first built, a budget raised, lowered and
  raised within one period could still give more than either. The context keeps the
  budget its period began with, and what was used is counted against the smaller of that
  and the new one. So a lower budget holds at once and a higher one from the next period,
  as does a new length (kernel spec §8.2, choice 3). Tests in the model and the
  comparison (`a_budget_raised_lowered_and_raised_in_one_period_gives_no_more_alike_in_both`).

## Priorities, step 1 (2026-12-27)

Kernel spec §8.3 as built, core spec §4q, hal spec §10zk. The design note's review:

- **C-P-1 (Medium), built:** `Thread.SetPriority` was to use the caller's own most, so a
  server that sets levels for others could be talked into using its own. The authority is
  a thread the call names.
- **C-P-2 (Medium), built:** a level set on a thread outlived the guaranteed time it was
  given for. Level and most go with the SchedContext, in both directions.
- **C-P-3 (Medium, found while building; older than priorities), built:** a core whose
  first ready thread still had its registers on another core took the next one, or idled,
  and in one order of steps nobody told it when the first could run: an idle core slept
  with a ready thread in its queue. Such a thread keeps its place, and the core that lets
  go of its registers tells the core it waits on.
- **A caller above its server (Low, the reviewer's), built:** counted, `Kernel::met_below`.
- **C-B-11 (Medium, the reviewer's, from the scheduler cell's analysis), built:** what a
  thread ran past the end of its budget was forgotten, so a thread that is overrun in every
  period had more than its share for good. It is owed now and comes off the next periods'
  budgets (kernel spec §8.2, point 3a; core spec §4r). Built first so that any rest of the
  budget was given, however small; on a boot of the cells the scheduler's server then came
  to its first receive after two seconds, and once not in time. Its thread runs with at
  least half a budget now, or not in that period. The model's walk
  `over_any_periods_no_more_is_run_than_their_budgets_and_one_overrun` states the rule; the
  comparison's walks with budgets assert that they meet debts below a budget, above one, and
  periods that go by for them.
- **C-B-12 (Medium, the reviewer's, on C-B-11), written down:** a budget below twice the
  longest overrun can lose every other period, and a debt of a little over half a budget
  costs a whole one. The guarantee is stated for budgets of at least twice that (kernel spec
  §8.2, point 3a), and the scheduler that gives budgets out holds to it. It was met the
  same day: the scheduler cell's own reserve of 250 µs is below it in the software machine,
  and the cells' boot test failed there in half the runs on main 6966c1c7f, pushed on one
  run that passed. The reserve is 500 µs in 16 ms now, the same part of the core. Not taken: giving
  half a budget and carrying the rest of the debt. A context would then owe and have time
  left at once, and the start of a period, `Configure` and a budget made smaller would each
  need a rule for that; what it saves is at most half a budget for one long overrun.
- **From the same review, built 2026-12-28:** (a) a core that was told to look hears it within
  two steps of its own (going to sleep, if it was about to, and the interrupt), stated in the
  joined model (`Joined::hears_in`) for every state the two walks of queues and levels
  reach. Three planted cores that never hear were found. That a told core of the kernel is
  one the model has told is compared at every step already; (b) one call of the boot test is
  made to a server of a lower level (`lower-server-answers`), and the count of such calls is
  1 there and not 0.

## Priorities, step 2 (2026-12-27)

Kernel spec §8.3 point 9, core spec §4s: callers and receivers wait at an endpoint by level,
then by arrival. As the design note the reviewer accepted, with these choices for review:

- the number that orders equals is the endpoint's own count, kept when a level changes, so
  a thread raised to a level is placed among those of it by when it came to the endpoint
  and not by when it was raised;
- the endpoint's destruction still wakes one waiter a step, now the highest first;
- a queue whose links are damaged is refused where it is met, not looked for: the first
  thread, the threads next to one that leaves, and those gone through on the way.

## Priorities, steps 3 and 4 (2026-12-27)

Kernel spec §8.2 point 4 and §8.3 points 10 and 11, core spec §4t. For review:

- **C-SC-1 (Medium), built:** a period starts when the thread became ready. Written down as
  the thread joins its queue and used as a core takes it, so that nothing is counted for a
  thread that is made ready and stopped again before it runs.
- **Not in the design note:** the end of the last period is kept after the budget is filled
  and through `Configure`. A thread that has been ready on its reserve since before its own
  context was filled would otherwise start that context's next period before the last had
  ended.
- **The design note's claim was too strong:** a thread that is released a little early finds
  not a whole budget but the rest of the old one until the old period ends. Said in §8.2.
- **`Consumed`:** the third word counts times, not periods: other words for a budget can
  take what is left of it twice in one period.

## DMA devices with no IOMMU: review of the proposal (2026-12-22)

The phones-and-tablets study proposed device classes and two weaker tiers
([proposal](2026-12-22-columen-dma-without-iommu.md)); Shankar said to support it.
The design thread's review is
[2026-12-22-columen-dma-without-iommu-review.md](2026-12-22-columen-dma-without-iommu-review.md),
findings N-1 to N-10. Two rank High against the proposal as written and are answered
in the kernel spec §7.2a by one mechanism, the *exposed* mark on untyped memory: N-1
(a window frame can be sealed and made executable, then changed by the device) and
N-2 (the window's life depended on a cell counting right). Nothing is built; the
mark is not in the model. The standing reviewer has not yet looked at §7.2a.

## Priorities, steps 2 to 4: the review (2026-12-28)

On 04a01d528, no High. C-B-12 as built is accepted.

- **C-B-13 (Medium until shown), shown:** can a context get a fresh period, or lose its debt,
  by going from hand to hand? No: `Unbind`, `Bind`, `SetReserve` and a lend touch none of the
  words of its budget. The model's test of the window rule did not see that, though: it never
  rebound, and its allowance for one overrun would have hidden a budget given twice. Its walk
  now also takes the time away, gives it to another thread, makes it a reserve, lends it and
  calls it back, and nobody runs over in every other world. Five faults were planted (a fresh
  period at `Bind`, at `SetReserve` and at a lend; the debt forgotten at `Bind` and at
  `SetReserve`): all found, two of them only since the worlds without overruns.
- **`Consumed`, built:** the count of emptied budgets has 48 bits (two thousand years at a
  period of 250 µs) and not 32. A later answer can be less than an earlier one: an interrupt
  the other core is in counts as its thread's until it is over. The difference is what
  interrupts took since and never more; that is written in the kernel spec (§8.3, point 11),
  shown by a test, and the cells take differences with `Consumed::since`, which does not go
  below nought. Not taken: the largest answer kept in the kernel. The object has no word left
  and would double in size for it.
- **The number that orders alike waiters** has 64 bits and never wraps: at a thousand million
  waits a second it lasts 580 years.
- **Damaged links in an endpoint's line that no call passes** are for the periodic sweep of
  the checking build (kernel spec §11), which is not built.
- **On a real processor** (2026-12-28, 1c329bd2d, a Ryzen 9 9900X under KVM with nothing else
  running): the kernel's boot test passed three times of three, 255 checks each. The longest
  hold of the lock by a program's entry was 0.15 ms, 14 µs for one that zeroed a step and 25
  to 29 µs for one that zeroed nothing; the latest end of a wait or a budget came 0.3 to
  0.4 ms after its count, once 0.9. The cells' test failed three times of three, in two
  checks that took a slow machine for granted (`served-when-its-time-ran-out`,
  `two-cut-callers-wait-a-period`); both were already replaced on main (7eb5d6099). With
  their successors, at e2413c6ff on the same machine, the cells' test passed three times of
  three, 144 checks each, and the kernel's once more, 255.

### Every method by its trap (2026-12-28, C-W-2's fourth part, not reviewed)

The lockstep's walks by traps make a method as the program does whenever the thread has an
address for every slot it names: the CNode's methods on a capability to the CNode with
indices, `Retype`, `Map`, `MapTable`, the control objects' methods and those with numbers
now go that way too, with the trap code's own count of steps (32) in calls made in steps. A
new walk, `the_methods_of_every_object_made_by_their_traps_go_alike_in_both`, gives the
threads three different roots, one of them the first CNode with all memory and the control
objects in it, and makes 34 of the 42 methods there is code for, and says so by name. Not in
it: `ReadRegisters`, `WriteRegisters`, `ReadFaults`, `Consumed`, `InterruptTime`,
`Reply.Meeting` and `Reply.Lost`, whose answers are words the walk does not compare, and
`Mint`, which the model with cores does not have.

- **C-W-3 (Medium, mine, the kernel's, fixed): a revoke made by a trap belonged to nobody.**
  `CNode.Revoke` called `Kernel::revoke`, not `revoke_as` with the thread that made the
  trap. A revoke in steps marks its slot, and nothing can be derived from it until the
  revoke is over; the thread it belongs to gives it up when it is stopped or ends (C3-2).
  With no thread to belong to, the mark of a revoke whose maker was gone stayed until
  somebody revoked the same slot again: memory a dead cell had begun to take back could be
  used by nobody else. The model has had the rule since C3-2 and the lockstep compared
  `revoke_as` with it; only the trap code did not call it. Found by an older walk with faults
  as soon as its revokes went by the trap, and by the new walk.
- **Of the harness, not of the kernel:** a thread that takes its own last capability by a
  trap has no status anywhere, and what is left is the comparison after the step; an
  interrupt that tells a core to look at its queue is spent when that core answers the
  others in a trap that waits.
- **Plants:** 20 slips in the trap code (one method made as another, slots or numbers
  changed over, an argument dropped, a constant for a number, the device's path taken to
  stand). 19 are found by the new walk, the lost owner of a revoke among them. **Not found
  by any host test: `SetTrapPage` that forgets the entry it is given.** A page is registered
  once for good, a thread that traps has one, and no world has a second address space with a
  page to register. Owed; built since (C-W-4, below).

### The bound on what an overrun costs, and cheaper entries (2026-12-28; the bound and the speed reviewed, what was asked for after not yet)

- **C-B-14 (Medium, the reviewer's and the cells' thread's), built:** what is run past a budget
  came off the next ones whatever it was, so a pause of the host's in a deadline thread's turn
  kept that thread off its core for about three times the pause. One overrun is owed 150 µs at
  most now; the rest is counted (`Kernel::forgiven`, one count for each core, in the boot test's lines) and
  owed by nobody. The bound is on one overrun and not on the sum, since two cores can count
  on one context for a moment. The model has the same rule (`State::owe_at_most`), every
  third world of the budgets' walk runs with a bound of nought to three counts, and two
  tests with fixed steps cover a pause and two cores that both run over. Six plants (no bound,
  half of it, a bound on the sum, nothing counted, all counted, the boot sets none): all
  found. **What it gives away:** a thread that makes a call longer than the bound as its
  budget ends has the difference for nothing. The longest hold measured is 0.1 ms.
  In the software machine, where the kernel is some twenty times slower, that happens all
  the time, and shares measured there are looser than they were.
- **C-B-14, what the reviewer asked for after that, built:** the bound is the larger of 150 µs
  and sixteen steps of zeroing as the boot measures one, both printed; the invariant is written
  down (kernel spec §8.2, point 3a) and a test image compares its own shortest hold with a
  whole step zeroed with the bound, loud if it is longer; what nobody owes is counted for
  each context too and is the fourth word of `SchedContext.Consumed`.
- **C-B-15 (Medium until shown, the reviewer's):** three holds of the lock longer than the
  bound in the cells' boot under KVM: the host's, or the kernel's? A test image counts now how
  often the kernel read or wrote its memory in each hold, and says for the first six that were
  too long which entry it was, how long, and that count; and the same for the hold with the
  most work. In the software machine the longest had 700 to 1,400 accesses, the work of any
  short call, while the busiest hold, 8,000 accesses, took a third less than the bound: those
  were first times of an entry, which that machine translates then. The claim that a step of
  zeroing is the longest work was wrong all the same: a receive that sends 32 callers away
  is (17,000 accesses, a host test's figure), so the bound is sixteen steps and not eight. Under
  KVM (057d1d305, girivs-ubuntu, all checks passed): in one boot of the cells' test two holds
  were too long, 596 accesses in 828,960 counts (a `Yield`) and 1,793 in 946,528, beside the
  busiest hold of that boot with 7,898 in 178,992; in the next boot, and in the kernel's own,
  none. So a hold is long by chance and not by its work: the processor was taken away.
  That is inferred and was not seen: such holds are counted, and what they cost a budget past
  the bound is forgiven, but they are not explained. Owed: at the next run under KVM, a trace
  of the host's side (its scheduler, or KVM's exits) that has one of them in it. The
  author's guess, that the host gave memory at its first use, was wrong: the boot with the two
  long holds had all its memory given beforehand (`COLUMEN_VAAHANA_EXTRA`, which the cells'
  script takes now), and the one without had none. On the reviewer's suggestion the lockstep
  counts the words read, written and zeroed in every trap, call, fault, timer, request and look at a
  queue of its several-core worlds, and stops at one above a quarter of the bound's 131,000:
  the most of a trap in any walk is 2,138, so the claim no longer hangs on a clock. Its worlds are small;
  the host test above has the longest entry. The plant the reviewer asked for in place of the
  one that could not be seen, a `still_runs` that compares neither the count's words nor the
  bound context, so that the recorded one is charged on, is found by 14 tests. Its last two
  points, Low, built: the calls that walks make on the core directly are counted too (3,843
  at the most), and the longest entry of each other kind of work made in steps has a host test
  by its trap: 8,694 words for a step of zeroing, 1,740 for a CNode of the most slots, 6,620
  for a round of a revoke that takes threads away. The receive's 17,000 stay the most.
- **C-W-4 (Medium, the reviewer's), built:** `SetTrapPage` by its trap has two tests now, each
  in a world with a second address space: in the host's rig the calling thread goes to live
  in it and traps from outside its page, with an entry given and with none; in the lockstep
  the call is made as a trap beside the model. A `SetTrapPage` that forgets the entry is
  found by both.
- **C-D9 (performance), agreed:** the short path of a call and its answer, core spec §4v. The
  reviewer added: what the objects and the address space must be, a buffer that would be written,
  that it begins after the trap's own checks, a clock that moves at each read, the hardware's calls in
  their order, counts of why it was declined, a store in its first part that does not compile, its
  code counted, and what a proof would owe. Built on the branch, wider than agreed (deadlines, named
  slots, time lent on, a revoke given up), because as agreed not one call of the real cells was
  the usual one; 92% are now. The comparison found two mistakes in it while it was written (a turn
  left set, the caller's named slots not cleared).
- **C-D9-2 (the reviewer's, High until shown otherwise), answered:** the comparison lets one difference
  through, a second word to a core whose timer is late. That is never the core that makes the call:
  the short path sets its own core's timer at every call. A test has a pair that takes no other path stopped at
  the end of its budget; without that line it fails.
- **C-D9-3 (the reviewer's), built:** what the short path takes for granted is asked and answers
  `Odd`, and a walk fails at one. Sorting them so showed that three of the "cannot happen" conditions do happen: a
  caller that another core stopped, or whose time or address space it changed, and whose own core
  has not heard yet. The conditions were there; tests are now too.
- **C-FW-4 (High if the short path were on main; found by the free programs in their first run on it, 2026-12-29), fixed:** a server
  answers on the short path and listens again with a deadline. If its reserve is on another core, that core keeps the deadline
  (the server's time was last there), and the short path set its own core's timer only. The other core was never told, so the
  wait ended when that core next came into the kernel for something else, or never. It is told now (`tell_keeper`), by the
  same judgment as at the end of the general path. The three walks that set the same calls side by side had servers with a
  reserve and servers with deadlines and passed for days; no walk had the reserve on another core at a short answer. Test:
  `a_short_answer_tells_the_core_that_keeps_the_next_deadline`, which fails without the line; all 400 free worlds agree since.
  The reviewer accepted it (2026-12-30) with three conditions before the short path goes to main, built: the steps that reach another
  core are functions that both paths call; a walk with the pair, the reserve, a third thread and the deadlines on every choice
  of three cores compares the two paths in all cores' timers and queues (`the_short_path_goes_alike_with_a_reserve_and_deadlines_on_other_cores`:
  of 1,303 answers another core had to be told after 367, where the long walks had 14 answers with a reserve elsewhere and never one that told);
  and each such step is taken out of the short path alone, which a test notices every time (core spec, §4v).
- **C-D9, decided (2026-12-30):** the measurement under KVM: a switch costs the kernel proper 50,282 counts with it and 89,081 without, 44% less where 25% was asked (core spec §4v). It stays, and is on main.
- **C-SP-1 (Medium, found while answering the reviewer on C-D9), fixed:** the reviewer asked that
  a short path for calls (in work, on the branch) cut a program's index as the general path does.
  The general path did not: a slot's
  index out of a register was compared with the CNode's size and used, so a processor that
  guessed the comparison wrong could read a slot's words anywhere the direct map reaches and leave a
  trace of them. `within` cuts it by arithmetic at the one place slots are found, and at the five others
  where a program's number becomes a place (hardware layer spec, §3). The review of it: `within` held
  only for an index below 2^63 past its table (every one there is has 32 bits or fewer), it now holds
  for all; the words of a message buffer are cut as well; the kernel is built without jump tables, of
  which it had 53, the one of the methods among them. Looked at and left: the entry `IssueHandler`
  names is only stored, and the level `SetPriority` names reaches a queue through `ready_word` alone.
- **C-D8 (performance, the design thread's), measured and dropped (2026-12-28):** prove a header
  once in a hold of the lock, and remember it until the kernel stores into it. Built with the
  reviewer's conditions and its plants, on the understanding that it stays only if it takes 5%
  or more off a switch between programs. Under KVM on the Ryzen 9 9900X, the cells' boot test,
  three boots of each in turn: the kernel's part of a trap on to another thread 79,544 counts
  without it and 79,108 with it (18.1 and 18.0 µs, 0.5%); of a trap back to the same thread
  10,415 and 9,353 (10%, 0.24 µs). The host rig's 13% did not carry over: a switch between
  programs meets cold memory, and computing a check is not what it waits for. It is out of the
  code: a header is checked at each use, with nothing remembered.
- **C-B-15, seen from the host's side in the same eight boots:** the longest hold of all, 887 µs,
  has a wait of 841 µs of its processor's thread in the host's run queue (the host's `schedstat`,
  read about every millisecond), the only wait of more than 0.2 ms any processor's thread had. Eight
  others, of 159 to 550 µs with 484 to 1,687 accesses each, have none over 20 µs that was seen: what
  held those is not the host's queue, and is not known. The most work done in one hold took 37 to 52 µs in
  every boot, with 7,146 to 7,898 accesses. Owed: the host's trace of what stops the guest (its exits, its
  interrupts) over one such hold.
- **The predictor barrier, measured in the same runs:** without it (two boots of a build that
  is on no branch's tip) the same trap takes 51,900 counts: the barrier and what it leaves cold are
  6.2 µs of 18, 34%. It stays (it is what keeps one cell from steering another's
  predictions); what is left to win is the 11.8 µs of the rest.
- **C-SW-1 (performance, the cells' thread's measurement):** where 48 µs of a switch went, and
  what was done about it, is in the hardware layer spec, §10zl. `Ram` keeps the range of
  the last access; it is only ever a range of the free list, which does not change, and an
  answer of no is never taken from it. `Ram` holds a `Cell` and so cannot be shared between
  cores; the only thing that shares it is `Locked`, which gives it out under the lock.
  `Header::body_of` refuses a header whose kind is not the one asked for, which a freed
  header's never is (C-MM-1's rule stands). `runs_on` is asked anew in each `requeue`, after
  the reserve and the lend have changed what they change, and is no part of what is charged:
  that is the context the core recorded when it took the thread (C-B-2). Asking `runs_on`
  before the reserve has changed things is found by four tests. Charging the context the
  thread has now instead of the recorded one is not: an assertion that the two are alike
  whenever there is anything to charge held in all walks, since whatever takes a running
  thread's time counts first or stops the thread first.
- **Eight plants** in this set (the entry of the trap page dropped; what nobody owes not
  counted for the context, wiped by a lend, read from the core's sum; the bound without the
  step, or of a step of nought; the two above): seven found, the eighth is the one that
  changes nothing. The lend that wipes the count was found by no test at first: no walk lent
  time that has a budget. Each walk with servers on their callers' time and with reserves
  has worlds more now where all time has a small budget and the bound is nought to three.
- **Of the build:** the ordinary kernel image, the one without tests, was over a frame bound
  since before 6966c1c7f, and nothing built it. The bound for `_start` is 44 KiB now and the
  boot test builds that image too. The state the cores share is held to its pages when the image
  is built; one that outgrew them was found only as an image with its start code gone.
- **C-SC-11, C-SC-12 (the reviewer's, on the design of the second SchedContext), built:** kernel
  spec §8.4, core spec §4u. The pair is one for binding, lending, giving back and taking; the
  link ends with `Unbind` of the first, with no time in either, and with a `Configure` of a first
  that nobody has. Three things in the build are not as the note had them: the lending stack
  names the current one and not the first; a held thread has the level of the one that is filled
  first; the link also ends when the last holder is deleted or cannot take the pair back. The
  walks with pairs, one with every budget small and one where they are lent, found four faults
  before anything else did: a thread counted as joining a queue twice in one step, a waiting
  core that the model told of a timer, the model's level read before the caller's wait was
  written, and the count of what a timer ended in the test itself. The call graph check of the image
  found a circle of calls.
  Plants: 7 in the model and 26 in the core. The walks found all but four, for which there are two tests by
  single steps now: a held thread that keeps its revoke, a turn that is not the pair's, an answer that
  leaves the caller on the second, and a reserve that is one of a pair.
  Under KVM at 4a7cb33d8, one boot of the kernel's test and two of the cells': 259 of 259, 145 of 145
  twice; a trap on to another thread 80,100 counts, as before the change (79,500).
- **C-SC-13 (Medium until shown, the reviewer's): the link shares the reserve's word.** It does, on
  purpose: a context is never both. `SetReserve` refuses one of a pair, `SetSecond` a reserve in either
  place, and the kind of what the word names says which it is, so that `cut` of a reserve finds no
  pair and touches nothing. Now with tests: each of the three refusals left out is found, and the end
  of a link that is not there leaves the reserve. From the same review, built: `sched::TIMED` has its own
  name (the bit was shared on purpose, as the layout said); `trade` compares the Reply objects it renamed
  with the depth of the lend and says `Corrupt` if they differ, and a pair changes places at the
  depth limit in a host test. That a context of which nothing is left is current only while it is on the
  timer and its thread held, and that the resting one is then used up too and ends no earlier, was an
  invariant of the model already, asked of every state of every walk.
- **C-SC-14 (Medium, the reviewer's fourth point), built:** a budget that ends while the thread's own call
  waits for the other cores was forgiven beyond the bound of C-B-14, and nothing bounds such a
  wait. What the call waited is owed in full now. It was so before the second SchedContext; what
  changed there was only the model's claim. Plants, all found: a wait forgiven, one that goes on not
  counted, the next thread owing the last one's, waits kept after a count, and for C-SC-13 a
  reserve in either place of a link and a Reply object left with the old context. The boot tests print the
  longest such wait: 0.08 ms under KVM on three cores (three boots at 7913420be, 259 of 259 and 145
  of 145 twice), so within the bound of 0.15 ms there; it grows with the cores.
  Open (Low): what an entry waits for the lock itself is in the overrun but under the
  bound; with many cores that queue for it, it could be longer than the bound. Under KVM the mean is 0.04 µs with
  the few cores the tests have.
- **C-SC-15 (Medium until shown, the reviewer's), built:** the word for what a call waited meant the count
  it waited from while the wait ran, and the counts waited after. Read as the other it would be
  a debt of the machine's whole time, or none. Two words now, and the kernel says `Corrupt`
  where they do not fit (core spec §4u). Tests: a wait looked at five times is counted once (unit test); by single
  steps beside the model, a thread stopped by another core in the middle of its call's wait, which owes what it had waited
  and no more when the wait goes on, and the next thread on that core, which owes
  the bound for a pause and nothing of the wait. The walks have the rest: calls that come back `Preempted` after a
  wait, and other cores' interrupts in it. A core that waits takes no timer interrupt. Seven plants
  found, six by the comparison and the seventh, one wait counted twice, by the unit test, which is the only one that
  can reach it. Closed by the reviewer at 8f366e944. Owed at the next KVM slot: the longest wait of a call on
  as many cores as the machine gives, since it grows with them.
  **Measured** (KVM, 4.4 GHz, 24 threads, b5b12ea1f, 30 waits in each boot): at most 0.61 ms on 3 cores,
  0.57 on 8, 0.11 on 16, and 2.7 and 2.9 ms in two boots on 24, where the guest had every thread the host has.
  So it did not grow with the cores as long as the host had some to spare, and one figure of a boot is mostly how long the host took to run
  the processor that was asked: 0.08 ms was the longest on 3 in earlier boots. What the kernel's own part
  is, a longest value under a host does not say. The boot line has the sum beside the longest now, for a mean; owed: a run on hardware. The rule
  of C-SC-14 stands either way: a thread owes what its own call waited, also where that was the host's.
- **Two requests of the scheduler cell (Low, 2026-12-28).** (1) *A read of the pair*, from its review finding
  C-SC-16, built: the fifth word of `SchedContext.Consumed` says 0, 1 or 2. Compared with the model for both
  contexts after every link made and ended in the walks, by the call in a host test, and in the root cell's tour on a boot.
  (2) *One call for words and level*, not built: the scheduler can order the two calls so that nothing between them is
  more than what it has admitted (kernel spec §8.4, "Words and level by two calls"), and what can be done outside
  stays outside. It is open again if a case is found that this does not cover.

### What a method answers, by its trap (2026-12-28, the rest of C-W-2, not reviewed)

The walk of the methods by their traps left eight out: seven whose answer is words and `Mint`. A second
walk, `what_methods_made_by_their_traps_answer_is_what_the_model_says`, makes them. One word is read from the
caller's registers with its header (`Reply.Meeting`, `Reply.Lost`, `SchedControl.InterruptTime`); words in the
message buffer (`ReadFaults`, `Consumed`, `ReadRegisters`) are put into what the harness says every buffer
holds, so a word too many and a word in another thread's buffer are seen as well; `WriteRegisters` takes them from there
and what the thread keeps is compared. With that every method there is code for is made by its trap beside
the model, and the walks say so by name. The time of interrupts is the kernel's own count, since the
model has no clock for it; the model says who may ask. A caller without a buffer (`NotConfigured`) is the host tests' at first.

Closed by the reviewer at afdc511ec, with three Lows, all answered: (1) that the interrupts' time is not compared with itself alone
has its control in the host tests: an interrupt the kernel is made to take 50 counts over is counted as 50, exactly,
for its core and taken off nobody's budget (`a_thread_that_never_yields_loses_the_core_when_its_budget_ends`). (2) That
`ReadRegisters` is compared with the area the kernel keeps has its end-to-end check on a boot: the cells'
`moved-in-a-call-and-all-is-kept`, where a thread that goes on on another core finds its registers as they were. (3)
Threads without a message buffer ask the four methods that need one in the walk too, by the traps that are wrong
on purpose, and are told `NotConfigured`.

- **No difference between the kernel and the model was found.**
- **Plants:** 11 slips in the trap code (one question answered as another, words or places changed over, a register
  left out each way, the wrong register, no header, no badge). 8 were found at first. The other three needed what the walk did
  not have: a caller held by the Reply object that is asked, interrupts that differ by core, and linked pairs. With those
  all 11 are found.

### A turn that lasted as long as the calls went on (C-SC-19, High, found by the cells thread, 2026-12-28)

Shared time has a budget as long as its period, so where it ends it is filled at once and the thread goes to the
tail of its level. If a server ran on it by then, the server went to the tail of its own level, where it is mostly alone,
and the answer put the caller at the front: it had the time the core ran on, and nothing remembered that its budget
had ended. A caller got 807 to 843 of 1000 counts beside three threads that only computed (250 each is fair), and up
to 893 through two servers.

**Fix (kernel spec §8.3 point 7):** where a budget ends, every caller along the lend whose level is not that of the
server that has the time is marked (one flag in the thread's word of its level; at most `MAX_LEND_DEPTH`), and a marked thread
joins the tail when it next joins a queue. The server still finishes on the new budget, so nobody's reserve pays. The same holds
where the budget is out of time until its period ends, and for a pair of contexts, whichever of the two ends.
A first version marked every caller, and one slice cost a caller two turns where the server had its level: found by the test
that adds up the time, so a level gives one turn up for each end.

- **Tests:** `a_budget_that_ends_while_it_is_lent_ends_the_callers_turn` and `a_budget_that_ends_two_calls_down_ends_both_callers_turns`
  (by the calls and by the traps, servers of the callers' level and above, each with a budget that does not end as the control),
  and `one_that_calls_without_a_pause_gets_no_more_than_one_that_computes`, which adds up the time. In every walk with cores a rule
  asks the queues themselves, whatever kernel and model remember (the reviewer's): no answer puts a caller before a thread of its
  level that was ready before it, with time whose budget ended since a thread of that level last joined a queue with it.
- **Plant:** the mark left out of the kernel and the model alike: all three tests find it, the last by that rule. The long walk of lent
  pairs does not: with three threads that case is too rare there.
- **Left, and said in the spec:** a call that takes several slices on end gives one turn up for all of them (mended below).

**The second cause (found by the cells thread, 2026-12-28, after the fix above):** beside three that computed the caller still had 290 to 500 of 1000
in the software machine, and I had put that down to the machine. The cells thread counted: the caller's slices ended as often
as each other's, but its turns were 7.2 ms long and theirs 4.0. The period runs with the clock, the budget without what the kernel takes for each
switch, and a period that had gone by filled the budget whenever a core took the thread, also in the middle of its turn. The reviewer had
asked for the same load with the model's clock, and there it is plain: with three counts of the kernel's for each switch the
thread that only computed got none of 1466.

**Fix (kernel spec §8.2 point 4):** a budget as long as its period is a slice, which only its end fills. The cells thread's trial of it in the
software machine: 248 to 252 of 1000 through one server and 282 to 297 through two.

- **Test:** `one_that_calls_without_a_pause_gets_no_more_than_one_that_computes` now has the kernel's part of each switch, servers of the caller's
  own level and above, and a caller whose slice is the second of a pair, in 24 runs of 2000 steps; after every step the two are within a slice and a half
  of each other (two and a half for the pair, which gives up a turn as it goes over to its second). It fails without the fix.
- **What it costs:** a thread that wakes has what is left of its slice and not a new one, so once in each slice's worth of its running it waits for one turn
  of the others at its level.

**The third cause (seen by the cells thread as 285 to 393 of 1000 through two servers, named by the reviewer, shown 2026-12-29):** the "Left"
line above. In the model's clock, a caller through two servers beside two that compute (333 each is fair): calls shorter than a slice of 40 give
338, calls of 45 counts 372, of 80 counts 506, of 160 counts 673, that is m of m + 2 for a call of m slices. A machine whose calls are slow has slices end inside calls more often.

**Fix (kernel spec §8.3 point 7):** the mark is a count, `turns_owed`: one for each budget that ends while others of the caller's level wait on
its core, and one at least. The same calls now give 338, 339, 342 and 351, and the difference is less than a call and a slice at the end, which does not grow.

- **Tests:** `a_call_of_several_slices_gives_up_as_many_turns` (calls of 3, 45, 80 and 160 counts, servers above the caller and at its level, by calls and
  by traps, with and without the kernel's part of a switch), `slices_that_end_while_nobody_waits_are_no_turns_to_give_up` and
  `several_that_owe_turns_go_alike_in_both` (all three call, and have other levels and budgets, are stopped and started as they owe; or the caller has a pair). In every
  walk what each thread and each context owes is compared after every step.

**C-SC-20 (Medium, by the review of 9c6562cdc): the first version of that count was the thread's, and a program could wipe it** by stopping and starting its own
thread, or by taking its time and giving it back. It is the context's now, like debt. Moving it was not enough: joining the tail took one off, so each stop and
start shed one without anybody having gone before (a caller had 880 beside 720 and 720 with calls just over a slice). Found by the test for the finding, which stops and starts the
caller, or takes and gives back its time, after every answer; a turn is given up only at the front of the queue now. The second point of the
review: with everybody owing, looks went round with nothing running. Now all give up alike and one runs in that look, for up to 8 threads.

- **The worst moment** (`no_moment_to_stop_a_caller_sheds_a_turn_it_owes`): the caller is stopped and started, or its time taken and given back, at 2, 20 or
  100 of a hundred of the steps at which it waits for the core, with calls of 45, 80 and 160 counts. It never gains: the most it had was 271 of 1000 where 333 is its share, since
  each time it goes to the tail and owes what it owed. On the version before, the cells thread's boot gave such a program 283 to 297 of 1000 where 250 is its share.
- **Plants:** 12 of 12 in the kernel noticed for the two together: what a caller further back of the same level owes not taken off, a slice counted that
  ended as the first other came, a turn given up by joining, counted whether anybody waits or not, one mark in place of a count, counted
  at the server's own level too, wiped by `Unbind`, not brought back by the answer, left with a server that was cut off, lost as the pair goes over, no common part taken off, and one too few given up at the front.
- **The review of 261c3851f asked for three more** (tests and words only, the kernel is as it was):
  - *Why does a caller further back owe one less when the nearer one gives a turn up?* Both counted the same slice, which cost their level one turn
    (kernel design §8.3 point 7). The worst-moment test has the chain with its first server at the caller's level too: 349 of 1000 at most, 333 is the share.
  - *Queues at the kernel's own limit.* The comparison has 1 or 2 where the kernel has 8, so the unit tests of `ready.rs` have exactly 8 that owe (one look, the first
    of those that owe the least runs, the others have given up as many) and 9 (nobody runs in the first look, the ninth is in front, and the second look runs one).
  - *Looking on ends.* 11 threads that owe up to 255 each: every look that runs nobody takes 8 turns off, and the number of looks has a bound. In the walks a look
    that runs nobody has to leave fewer threads or fewer turns.
  - **Plants:** 5 of 5: room for 7, a look that gives nothing up, no common part, back to the front of the queue, a long queue taken for a short one.
- **Left:** more than 255 slices in one call are not counted, and time that is moved to another core takes what it owes along.

### The sweep of the checking build (C-D10, 2026-12-28)

What the comparison with the model cannot do is look at the image's own memory with real cores. The sweep can: one walk over
everything the kernel keeps, with 26 rules (core design §4w). It runs after every step of the random walks, at every
sixty-fourth entry of a kernel built for it, and once before that kernel's machine ends the run.

- **It found no fault in the kernel**, in the walks, in the kernel's boot test and in the cells'. Where it stopped it asked too much:
  a budget of nought with a period, and the word beside entry 256 of a table that lies below another, which is a link there and the
  mark of the kernel's half only in a top table. The cells' boot test met that; the walks never put anything in the upper half of
  a lower table, and now do so first.
- **Control:** one bit of one word changed after each step, about 400,000 times, half of them with a matching check. Every rule is the one
  that notices something. The words it can't judge are a list in the design with a reason for each, which the test compares with
  what it saw: a new word nobody asks about fails the test. The list made the sweep ask more: a thread's revoke, turns that are over,
  bits no field has, a table that is installed nowhere, and all of a core's record, of which it had only counted the holds.
- **Control on the machine:** an image that changes one bit of the first program's thread stops at the next sweep and names the rule.
- **C-T-19 (Low, found by the sweep in one of three of the cells' boots of main 261c3851f):** a core's timer could stay on for a count that the kernel had written down as none.
  A timer is set, then set again for a later count, and the interrupt of the first setting was on its way. As it is taken the kernel notes that nothing is set, and the
  register was written again only if something was wanted at the end of that step. If another core had ended that wait meanwhile, nothing was. A program saw one needless interrupt at
  most, and no wait was lost or ended early. `expire` turns the timer off now unless the count that is written down has come. The host test
  (`a_late_interrupt_of_an_earlier_setting_leaves_no_timer_on`) stops with the same words as that boot without the change. The check itself was
  too strict in one place: a hypervisor's timer may fire a little before its count (1 to 3 times in a boot under KVM), and a core that comes
  in for something else just then has the interrupt on its way still. That is taken for fired now. The comparison with the model never had such an interrupt: a core's timer fired there at its count and at
  no other time. The walks have them now (`JoinStep::Stray`), at any time and with any setting, and compare what the timer is set for after each: five of them fail without the change, and
  five failed with its first version, which looked only for an earlier setting and would have missed a timer that a hypervisor fires early.
  The new steps also showed a word the sweep did not judge: of a thread in a queue of ready ones, the link up in an endpoint's tree has to be zero (`Blank` asks that now).
- **The kernel that ships** is built without it: the image does not build with the feature on, and the image script looks for the
  sweep's words in every image.
- **The review (2026-12-28)** found it sound and asked for two things, both done. *A reading of its own:* `sweep/view.rs` reads each header a second time by
  numbers written out, and each object must lie exactly where the sizes of those before it put it. *Each counter and
  flag in the list again:* lent depth, holds, `RESTS`, `TIMED` and `FIRST` had rules already, but the list went by words and
  so could not show it. It goes by bits now, and a dozen that something else does say became rules: an object's size and a control object's address, the marks for device
  memory and for memory that was cleared, unused bits beside links, a slot's word for a zombie's revoke, whether a period runs, and what a core's record names (nothing asked that of it before).
- **Also done:** counts that only grow are compared from step to step in the walks, and each core of an image that sweeps compares its loaded table and its timer with
  what is written down for it, at every entry. That stands for the sweep with every core stopped: what a core holds without the lock is only its own, so
  it can ask it of itself. The review found that half right, since what it holds names shared objects: the sweep now asks that each is alive, or named by a record
  that core has yet to answer, and each of the four kinds is taken from its record in the walks and noticed. The first boot found a mistake in the new reading of headers that no walk has a case of: the root CNode lies on a slot's
  size and not on its own.
- **Debt:** the sweep asks that a context owes no more than was run on it, and the walks that no step adds more to the debt than it ran.
- **A thread part of the way through its destruction** may have its registers on a core for as long as a slot still has it. Its last capability goes only
  with a record that names it, which the sweep asks for from then on; the plant (registers alone are no reason to name it) is noticed by four tests.
- **Owed then:** worlds in which programs run freely; built since ("Programs that run freely", below).
- **Left:** a fault that needs cores to contend
  may hide behind the time a sweep takes.

### Who pays for a call that was broken off (C-L-4 and C-SC-18, Medium, built 2026-12-29)

C-L-4 was closed as a kernel finding with a rule for servers: ask whether the caller is still there. The cells thread then counted what is left of it (C-SC-18): a program that breaks off its own calls
had 17 to 74 of 1000 of a core on top of its time, from the reserves of the memory manager and the loader; up to six tenths of its own time by the design. The reviewer put the two together: what a
reserve spends on finishing such a call is owed, as debt, by the context the call was cut from.

**Built (kernel spec §6.2e, core spec §4x).** Each server that loses lent time by a cut is marked with that context; while it runs on its reserve a core charges the context what it charges the reserve; the mark goes as the
server comes to receive.

- **The reviewer's condition:** the total for one call has an end, not only the debt at one moment, or a server that never comes back would take its caller's time in every period. The bound is one budget, the smaller of the
  reserve's and the context's. The mark is dropped there.
- **Different from the design note:** the charge is debt only and never comes off the budget that runs. Taking it from there would have needed the core that runs the
  context to be told, and what it had run by then and not yet counted would have been forgiven past 150 µs. A budget that starts because its period went by now repays, too.
  A server that gives its Reply object away marks nobody.
- **Tests:** `a_call_broken_off_is_paid_by_the_time_it_was_cut_from` (10 counts of finishing are 10 of debt, and 390 of the next 400; an answered call and a Reply object given away are none),
  `a_server_that_never_comes_back_costs_a_broken_off_call_one_budget`, `a_call_broken_off_through_two_servers_is_paid_for_both`, `work_for_a_broken_off_call_is_paid_where_it_is_handed_on`,
  `the_time_a_call_was_cut_from_may_go_or_change_hands`, and `calls_broken_off_at_random_are_paid_alike_in_both`: 60 worlds of a caller, two servers in a row and a fourth thread that stops, starts and changes
  them, where the walks before met a marked server in a few dozen states and never a debt.
- **The sweep** asks that a marked server has a reserve and does not wait to receive, that a core charges whom its thread goes on for, and that only a budget owes.
- **Plants:** 14 of 14 in the kernel noticed: an answer or a Reply object given away marks, the server that had the time or the one in between not marked, the mark outlives its bound, no bound, the bound by
  the context's budget only, the mark kept over a receive, not taken over, taken over from a caller that has time of its own, read after the step in place of as last counted, no repaying of a period that went by, not counted as run, kept without a reserve.
  A fifteenth changed nothing and showed a line that was there twice; it is gone.
- **The control of the sweep** picks among the kinds of objects half of the time now, and the number of a core's record and its vectors' words more often: words that are seldom there came too seldom to say anything about them.

**The review (2026-12-29)** found nothing High and asked three things. *New words with a larger budget must not make what may still be charged larger:* they set it to nought already
(`the_time_a_call_was_cut_from_may_go_or_change_hands` has the larger budget now too). *A mark that is taken over in place of another one:* the first is dropped, since the server that comes to receive is done with that request; the rule says so
and `a_server_that_takes_the_next_call_is_done_with_the_one_before` holds it. *The step in which a mark changes is charged to the old one:* accepted, and written down.

### For whom a server worked when it failed (C-SV-1, asked for by the cells thread, built 2026-12-29)

The supervisor starts a server again that failed and has to know whose request did it. The kernel keeps two words with each thread now, who called it and for whom, and `Thread.ReadFaults` says them
(kernel spec §4.3c).

- **The way there.** The first design named the badge of the call that lent the time the thread runs on; a client that breaks its call off escapes that, so the words are written at the meeting. The second passed the first caller's
  badge on. The reviewer wanted a flag on endpoints, so that all numbers come from one minter; but the flag would be set by an endpoint's owner, and an app can own one, mint somebody else's badge on it and call itself. So the number is a word of the
  SchedContext, which only the holder of the SchedControl sets. Who called stays the badge: a server's thread may have no time of its own, and a caller without a number could not be named.
- **Only by `ReadFaults`:** the reviewer's condition. A server must not learn which app asked through a service in between.
- **Whether it has answered** (the reviewer's addition): a server that fails between its answer and its next receive fails for itself, and its last caller, chatty and honest, must not be cut off for it.
- **Tests:** `a_server_is_known_to_work_for_whoever_asked_first`, `a_server_is_known_to_have_answered`; the words of every thread and the number of every context are compared after each step of all walks, and the walks with time
  give three contexts of four a number.
- **The sweep** can't judge either: they say nothing of anything else (core spec §4w), but for a pair of contexts, below.
- **The review (2026-12-29)** closed the kernel's side and had three Lows. *One number for a pair:* the kernel sees to it now, `SetSecond` gives the second the first's and `SetNumber` sets both; the model and the sweep ask it.
  *A number set while the time is lent or bound:* allowed, with the reason in kernel spec §4.3c: a reserve is numbered anew while it is its thread's, and a message keeps the number it was taken with. *What of the short path only directed tests reach* is written in its section of the core spec, on the branch with it.

### Trap dispatch (MK-D13), built (2026-12-29)

A trap from outside the trap page of an address space that asked for dispatch goes on at the entry in that page (kernel spec §5.2). The model and the core
decided that already; the trap code stopped the machine there, which it no longer does.

- **Tests:** `a_page_of_trap_stubs_has_the_entry_the_call_gave_it` (four numbers, two of them the kernel's own traps; every register compared); in the
  comparison every trap a walk makes goes through the kernel's trap code now, and not only through the judgment, with all
  registers looked at after it: a call from the page, a fault, a dispatch, or a thread that was stopped and makes it again.
- **Plants:** 6 of 6 noticed: a page with an entry registered though it can be written, `rcx` lost, a flag changed, on after the trap and not at the entry, a stopped thread that goes on past its trap, and an entry in the second half of the page cut down to the first.
- **On the machine:** `foreign-calls-reach-the-entry`: a program in an address space of its own makes two calls by another system's numbers; the entry makes a call of this
  kernel in the middle of each and answers. The program and the entry are in two pages the first program writes, seals and has endorsed. The root image itself still has its two call instructions and no more.
- **What it opens** is what the design says: injected code reaches the entry, where it had been a fault. It is off unless the maker of the address space asks, and no call turns it on later.
- **C-TD-1 (the reviewer's, before the push):** does the entry give native calls back to code outside the page? Not by the kernel: a trap from outside is never a kernel call, and the
  test makes `Yield` and `Call` there with and without an entry. Sorting by kind can't be done on x86-64, since the other systems use the same instruction and overlapping numbers.
  It is a rule for the library now (kernel spec §5.2): what arrives at the entry is the other system's call, always, and it is held to the manifest's list of calls. The page is a sealed frame (refused at the trap otherwise, tested with an entry too), so injected code can't rewrite the rule's keeper. Agreed by the reviewer. Also asked and written there: which instructions it is about, and why nothing comes between the judgment and the write.
  `foreign-call-in-single-steps` shows that a program in single steps is stopped after the entry's first instruction, not in place of the call.
- **Software machine only** so far: `SYSCALL` on a real processor is the same path as for every other trap.

### Programs that run freely (built 2026-12-29)

Until now a walk chose a call and looked for somebody to make it. In these a program picks its next trap from its own state (core spec §4z): one kind beside the
model on the host, one on the machine under the kernel that sweeps its state.

- **C-FW-1 (Low, the model only).** The joined model let the turn of a stopped thread go when it yielded; the kernel answers it with a fault. The model does too now
  (`a_thread_that_was_stopped_yields_nothing`).
- **C-FW-3 (Low, the model only).** A core's timer fires while another core's call takes the top table from under the thread that runs there and waits for the answer. The kernel stops the thread at the timer already, the model did so only at the answer.
  Both are allowed; the model does as the kernel does. One world in 340 of the long run came to it.
- **C-FW-2 (High, the kernel): any program could stop the machine.** Found on the first day, in the third boot of the free cells. A program jumps to an address of the kernel's half, or to one that is none; it faults with
  that address as its next instruction; whoever hears of it answers, or stops the thread and starts it again. `registers::leave` refused such an address, its comment said that the caller makes a fault of the thread of it, and the caller stopped the machine.
  Now the thread goes on where it was and makes the same fault again, and an address the processor does not take is replaced by the first of the kernel's half, where it faults as well.
  *Tests:* `the_way_out_never_has_what_the_processor_would_fault_on_in_the_kernel`, the two boot tests on the host that asked for the refusal, and the boot case `fault-in-the-kernels-half-made-again`, which stops the machine with the code as it was.
  *The reviewer (2026-12-29) agreed and asked for three things to be written down.* There is one way out to a program, `IRETQ`; `SYSRET` with such an address would fault in the kernel on Intel processors, on the program's stack, and
  an AMD machine would not show it, so `scripts/columen-image.sh` refuses a kernel that has a second `iretq` or any `sysret`. Nothing of the kernel's half is ever a program's: the boot judges the tables it runs on (`paging::check_half`) and a program's tables end
  below it. And the kernel does not run with five levels of tables, where the half begins elsewhere. *Owed:* a run under KVM.
- **Plants beside the model, 9 of 9 noticed:** a frame not held by the record of its mapping; time that became somebody else's; a thread told to stop by a record that was answered already; another budget taken for a stop; the holder of time that
  was taken back left bound; a lender's deadline that does not go with the time it lent; a revoke that does not tell the core that runs what it took; the registers of a thread that is gone neither held nor told of; and a table taken from under a thread that does not stop it. The
  last was missed at first: the maker takes tables away from running cells since.
- **A timer that came early, the emulator's (Vaahana PR 187).** Some boots saw timer interrupts before the deadline in the processor's register, by up to half a millisecond. A record of one core's whole use of its timer showed why: a deadline that is written after it has passed
  has to interrupt at once, and the software machine did it a little later from another thread, so that it could come a second time after an earlier interrupt. The kernel counts such an interrupt, ends nothing by it and sets the timer again.
- **How long they ran:** beside the model 400 worlds of 2,500 steps, a million in all, each world by a seed of its own; thirty of them run in the gate. On the machine: see core spec §4z.

**The reviewer's three conditions, before the item closes (2026-12-29), built.** Core spec §4z has how.

- **Levels and pairs.** Half of the worlds have levels and a scheduler of their own, which sets them and links and cuts pairs of contexts; the cell sets its own level; calls lend across levels, over two calls, and with a pair's time. On the
  machine cells have levels, and one second budget goes from cell to cell. Nothing was found in the kernel.
- **A mode that chooses from no list.** Beside the model any method on anything the thread can name with any argument, and trap numbers that are none; on the machine traps of which every word is random.
- **A stop is never run past, asked at every entry** (`Kernel::sweep_runs`). It reads the records itself: the sweep used the kernel's own `told_to_stop` before, and a fault in that was believed by both.
- **One rule of the sweep was wrong:** that nobody is asked for registers it doesn't have. A core that comes into the kernel by itself lets a stopped thread's registers go with its answer, and the interrupt that asked for them comes after; it finds
  nothing to do. The model says the same. World 331 of 400 came to it; the rule is gone.
- **The check of the walk was wrong once too:** a maker that waits for other cores after its revoke has done its work can find new objects in the memory it took back, made there meanwhile by another with a capability to it.
- **Plants in levels and pairs, 9:** the 30 worlds of the gate notice six (a pair that changes over does not give its thread the other's level; time that came by a lend gives a level; never back to the first; a cut that does not look at the second;
  a level given to a context does not reach its thread; a level above the most), the 400 one more (turns owed forgotten as a pair changes over). The programs were changed twice for this: they lent over one call only, and no budget was as long as its period. **Two were noticed by no test, old or new**,
  and have one of their own now: `a_pair_lent_over_two_calls_changes_over_at_that_depth` and `a_revoke_ends_with_a_link_that_leaves_its_thread_no_time`.
- **The plant the machine missed** (a stop that goes by a record already answered) is still not seen there, in 40 s with the sweep and in two minutes with fewer sweeps. It takes a call that waits for two cores of which one has answered, while the stopped thread is started, taken
  by that core and stopped by a third. The new question does see it: asked where the walk beside the model finds the plant, `Kernel::sweep_runs` says so of the core that runs on.

### A program with a very small budget that never ran (C-B-16, Medium, found by the cells thread, built 2026-12-29)

On the software machine a server with 300 µs of every 20 ms was charged 0.65 to 1.4 ms each time it had the core, for ten seconds, with the same registers each time: it never ran an instruction, and its caller waited for good. The end of a
budget is counted from the entry, the way out took longer than the budget, and the timer was written for a count that had passed. `repaid` guards against the same end where a debt leaves a sliver of a budget; nothing did where the budget itself is one.

- **Now** the timer is written last and never for less than a least time ahead (kernel spec §8.2, hal spec §10zm). Nothing leaves the charge.
- **The reviewer (2026-12-29)** agreed before it was built, with conditions: the write next to the way out; the least time measured at boot, small, and printed; the bound on one overrun longer by it, or a tiny budget would have the difference for nothing; a test with
  an interrupt that waits already. All are in.
- **The boot case was wrong at first:** it asked only that the program counts on now and then, and passed with the code as it was. It looks at every turn now, by what `SchedContext.Consumed` says was charged.
- **For whoever admits threads:** a thread's end comes later by the least time, at most, than it did.
- **A fault of the first build, found before it was on main** by the cells' boot test under the kernel that checks its state: it took a count that has passed for a timer that is off, and saved the write that stops it. The timer is written once as the core leaves now, whatever was asked.
- **The cells' boot test takes about 200 seconds on the software machine**, with this change and without it, and had a limit of 240, which one of the runs met. The limit is 400.
- **Timer interrupts that looked early (Low, by the first version that was on main, b1b83a938).** The timer was set for the least time ahead while its interrupt for the same end already waited, and came twice; the second met the next, later count and was counted as early. It ended nothing, but 12 to 37 of them in the cells' boot test
  hid what the count is for, a timer at a wrong rate. One interrupt does for both now (`a_timer_is_not_set_again_for_a_moment_ahead_where_its_interrupt_waits`); two boots, on two versions of the emulator, have none. The reviewer (2026-12-29) sees no way to lose the one interrupt on a processor and asks that a host which takes it back is noticed: the request bit is read again after the timer is written nought, and when a core leaves with one waiting (`a_timer_interrupt_that_a_host_takes_back_is_asked_for_again`); the sweeping kernel stops at an entry where it is neither waiting nor being served. Accepted (2026-12-29); its last ask, a count of them in every kernel, is `Machine::taken_back`, and a test boot prints the most of one core.
- **The reviewer (2026-12-29) accepted C-B-16** and asked for the lost turns to be counted in every boot. Tried by comparing where a program is at the timer with where its turn began: 100 of 466 turns, nearly all of them loops that are back where they were. That says nothing, so it is not kept. The boot case knows exactly: 0 to 4 turns lost of 96 in seven boots on the software machine, where the code as it was loses 80 or 81 in each of three.

### I/O ports for drivers (reviewed as a design 2026-12-30, built the same day)

Asked for by the cells thread, for the serial console's driver and the device manager. Kernel spec §7.4, core spec §4za, hal spec §10zn. The reviewer found no High in the note. What it asked for:

- **A range in the badge is accepted** if every call that makes a capability passes the comparison: there is one place that sets a badge, and a model test goes through each call.
- **The list of kept ports is asked about every byte** of an access, and is longer than the note's: the NMI bit's port, the port beside the old timer, the timer, the firmware-call ports, the board's configuration. All in.
- **The device manager** hands out ranges from its own list and leaves I/O decoding off in every PCI function: said in the spec, to be built with it.
- **A refused kept port** has the error of a port outside the range, and the kernel counts it.
- **C-IO-1 (Medium): an access to 0x60 or 0x64 can be long on a real board**, where the firmware emulates a keyboard controller for a USB keyboard. The access stays under the lock: the chipset sends that interrupt to every core and the firmware keeps them until it is done, so letting the lock go
  first frees nobody. The order of drivers takes the emulation away (the USB controller is taken over from the firmware first). **Open:** the measurement of one such read on the board, with the first boot there.
- **Found while building:** with this change the image's state shared by the cores outgrew its pages by a few bytes of its lock's, which the build's own check did not count: that kernel would have stopped at every boot. It has a page more, and the check counts the lock.

### Who hears that a device's access was refused (built 2026-12-30)

Asked for by the cells thread, for the device manager. The first note bound a notification to the group's Device. The second, which is built (kernel spec §7.5, core spec §4zb, hal spec §10zo), makes it an interrupt handler with a place of its own; the reviewer accepted it with conditions:

- **No vector of a core's is spent on it.** It has none.
- **A device still writing when its group is issued again.** The boot test does that: the new handler hears of nothing from before. What the device does afterwards is told, so the device manager stops the device first: said in the spec, to be built with the manager.
- **Where the wait for the entry is.** There is none: a refusal judged by the old entry is noted for nobody or not told, and neither is wrong. The reads are bounded.
- **The stamp is looked at before the signal,** and a planted fault shows that the walk finds it missing.
- **256 events in one hold** of the lock. Under KVM (828df6a11, three runs of the smoke, 2026-12-30) every check passed, with the unit's own interrupt and a storm of 200,000 interrupts, nearly all refused (the endless one sent nothing then: see below). The longest hold in the boots with the IOMMU was 430,672 to 431,420 counts, 98 µs, below the 150 µs asked; the boots without it had 297,308 to 330,264.
  The latest end of a wait there was 29 and 30 µs late in two runs and 0.67 ms in one. Ten more boots with the storm and ten without, in turn (646c3464c, 2026-12-30): the latest end was 136,172 to 384,040 counts late with it (the middle 172,000; at most 87 µs) and 126,448 to 206,440 without.
  0.67 ms did not come again, so nothing says the storm did it. The longest hold was 424,292 to 474,672 counts, and once 1,314,808 (0.30 ms), in the storm's own question to the unit (`Device.Refused`, which zeroed nothing). Each of its register reads leaves the virtual machine, so a host that is away in one is the likely reason; that is a guess.
  **Open:** the same hold on a real unit.
- **C-RF-1 (Medium), built:** the unit must be told of every change of the bit that holds events back, and a storm must be bounded even if the bit never takes. The command was posted already, and a test looks for it. The bound is new (C-RF-4).
- **C-RF-2 (Medium, found by the author after the review), built:** the bit does not hold back refused interrupt requests and malformed ones, so any device could keep the unit interrupting for nobody. The same bound ends it.
- **C-RF-4 (Medium), built:** the first bound counted interrupts in a row that told nobody anything. A supervisor that answers at once began the count anew each time, and the work is charged to nobody. The bound is now by time:
  32 at once, one in a millisecond for long, whoever is told. The review asked too that a group's events be held back from the first refusal until its acknowledgement. Not built: the storm rule does it after the third, which the model and the core have already,
  and the sum over all groups is bounded by the unit's own limit. **Open:** the longest hold and the lateness of deadlines on the boot core with a device that refuses as fast as it can, under KVM.
- **C-RF-5 (Low), written down:** a storm behind one group can hush the other groups of its unit, which then have to ask. A host test has the innocent group's question answered so. To hold a group's events back from its first refusal would slow such a storm and not end it.
  **Built (2026-12-30):** the boot test has two devices behind the unit. One storms; the holder of the other is told once that something may be missing, finds by asking what its own device was refused while the storm goes on, and is signalled again after it. With a kernel that tells only the first group the boot does not get past the wait.
- **The endless storm of the boot test sent nothing (found 2026-12-30, by that test).** Its device's message interrupt had been switched off, and what the program heard was left over from the storm before, whose refused messages had used up the unit's interrupts. So the bound (C-RF-4) had been seen at work, but by the storm of 200,000 messages and not by the endless one,
  and the runs under KVM up to 18d1799b6 say nothing of the endless one. The test now takes away what is left, switches the interrupt on, and the smoke counts the messages in the emulator's trace: 2,176 in the first boot. The reviewer opened C-RF-4 again for the measurement.
- **Measured under KVM with the endless storm** (8c8c1d1b9, Vaahana c9f32ed, 2026-12-30): the whole smoke three times, 283 of 283 each, then ten short boots with that storm and ten without, in turn; all passed. With it, 13 boots of 997 to 1,472 messages: the longest hold 411,576 to 650,936 counts (94 to 148 µs), the latest end of a wait 97,637 to 267,484 (at most 61 µs), and once 1,702,368 (0.39 ms).
  Without it, the ten: 409,068 to 794,244 and once 4,644,112 (1.06 ms), and 89,585 to 344,748 (78 µs). Three more boots without it, whose test stopped early, had 680,284 as their longest hold and two late ends of 0.31 and 0.33 ms. So the storm makes neither longer, and now and then either is long without it.
  The hold of 1.06 ms was one device interrupt that made 129 accesses to memory: that is no work of the kernel's, and what is left are the writes to the IOMMU's and the interrupt controller's registers, each of which leaves the virtual machine. That the host was away in one is likely and not shown: its clock was sampled every 0.1 s, too seldom to see it.
  **C-RF-4 closed by the reviewer (2026-12-30).** The three that stopped early count in no comparison. **Open:** a trace of the host's (C-B-15), and the same on a board; the two kinds of hold over 150 µs are in a table in the hal spec, §10zo.
- **C-RF-3 (Medium, found by the boot test of C-RF-2), built:** a question read 32 events. A full log read in part is not started again, so no more was logged and no interrupt came. A question now reads the whole log.
- **A log that was full, and a unit that cannot interrupt,** are said in the answer (two marks), and a full log signals every handler once.
- **What firmware left in the unit's message address** is written over and read back before the unit is on.
- **Found while building:** the unit's own function was not allowed to write memory, so its interrupt never came. Only the boot showed it: no host test has a unit that sends anything.

### The free cells under KVM: a budget that names a thread that is gone (C-SC-21, High, found 2026-12-30)

The cells that do as they like (core spec §4z) had only run on the software machine. Under KVM their programs do about a hundred times as much, and in the third boot the kernel stopped itself on its check of its own memory. Eleven more boots with a kernel that says what it found met it twice.

- **What happened.** A thread that has a pair of budgets gets the first back when a wait ends, if there is time in it again. A thread that was deleted in the middle of a wait read which of the two it had, then ended the wait, and then let go of the one it had read. The first, which the end of the wait had just put in its place, went on naming the thread. The next that looked at that budget found no object there, and the kernel stopped.
  Any cell with a pair, or that serves a caller with one, could do it: the whole machine stops, so High.
- **Now** what the thread has is read after its wait has ended. The model had the same mistake, so the walks beside it could not see it: no walk deleted a thread that waited on its second budget with the first filled.
- **Tests that fail without it:** `a_thread_that_goes_while_it_waits_lets_go_of_the_pair` (model, with the pair its own and lent), the model's random walk over pairs, which now deletes threads, and `a_server_that_goes_while_it_waits_lets_go_of_the_pair` beside the model.
- **What a stop says.** A kernel that finds its own memory wrong names the kind of fault and the place, and the sweeping kernel the last 48 entries of all cores. Without that the two stops said nothing to go by.
- **With the fix** (d829791c3, 2026-12-30): 32 boots under KVM, none stopped, 30 passed and two (seeds 6 and 19) did not end.
- **The two that did not end were the test's fault.** The root task ran at the lowest level and the cells at 0 to 4, with budgets up to a whole core. A cell that never waits then keeps its core from the root task for good, which is what levels are for; the root task runs above the cells now.
  The cell made one refused call for ever because the state of its random numbers was nought, which gives nought again. It replaces a nought and counts it (`free noughts`). One cell may write another's registers there, and that is where the noughts come from: 19 more boots under KVM (aaf9773d7, 2026-12-30), all passed. In six of ten there were noughts (1 to 170); in none of the nine whose cells left out `Thread.WriteRegisters` and `Thread.SetSpace`.
- **Memory taken back under an attached device** (asked by the cells thread): a manager that ends half-way leaves a device behind a domain whose memory is then revoked. The walks met it by chance; `memory_taken_back_under_an_attached_device_waits_for_the_iommu` does it on purpose: the revoke ends only after the IOMMU has let go, and the device object stays, attached to nothing.
  The device writes at every moment it can meanwhile, and another core asks for the memory (the reviewer's wishes). Four planted faults (nobody waits for the IOMMU, the kernel alone does not, the domain's forget is not told, the hardware keeps a table pointer) are found by the standing checks. With those checks off,
  the test finds the first and the last two by itself, and a fifth, translations that stay remembered; the second ends in the mock's own answer protocol. Its assertion that a remembered translation leads to memory still held is a second net and never fired: a record that lets go of its frames too early is found before it, by the sweep, by the search for names of objects that are gone, and by the harness itself.

### Vector registers, the kernel's part (built 2026-12-31; under KVM 289 of 289 three times)

- **C-VX-1 (the reviewer's, on the design):** who writes a thread's saved registers must check each field before the write is taken. Nothing but the processor writes them today, so it stays open as a rule for the call that will.
- What was asked for in the review of the design is built ([columen-vectors.md](../spec/columen-vectors.md) §10): the common part of the processors in the rate page, the look through the finished kernel for who touches these registers, the stop in the sweeping kernel, the boot test with every register, the page used again, and the timing setting.
  Each was tried on a kernel with the fault it is for: a processor said to lack AES, seven faults in what the look reads, an x87 instruction in the kernel, a save without AVX, and a first state that is not loaded.
- **The reviewer (2026-12-31) found nothing High in the code.** C-VX-2 (Low to Medium, built): writes of CR4 are looked for like those of CR0. Built too: every named target of a jump is an instruction that was read, and a program left with its registers forbidden stops the sweeping kernel by name; a kernel whose way out forgets to allow them is found by that.
  A processor cannot arrive after the words are written: the boot core waits for each to say how it went, then has the start page halt whoever still begins there, and only then writes them.

### The loader, a full log in the storm test, and a late entry on arm64 (2026-12-31)

- **The boot stopped for good with a writable FAT disk (found by the cells' thread), repaired.** The loader took bus mastering from every function before it left the firmware and again after. EDK2 keeps its variables in a file on the first FAT volume it can write to, and writes it while its drivers are told to stop: behind an IOMMU the disk no longer answered, and the firmware waited for ever.
  Now the loader takes it only after it has left (hal spec H5-2). Nothing is lost by it: until that moment the devices could write anyway, while the kernel was being copied, and the kernel looks at every function again before it touches an IOMMU. The smoke's boot with an IOMMU has such a disk now (`scripts/columen-smoke-volume.py`), and checks that the firmware wrote to it; the old loader stops there.
- **The storm test waited for a refusal that was lost (the test's fault), repaired.** With that disk 3 of 17 boots failed `device-dma`: while one device storms, the unit's log fills up and what comes then is lost. The kernel said so each time (`LOST`), and the test went on asking for the one access that was gone. It now has the access made again when it hears that. Shown by waiting on purpose until the log is full: 4 of 4 failed before, with 1 to 3 losses told, 5 of 5 pass after.
- **A64-9 (Medium, the reviewer's; arm64), the core's part built:** without `FEAT_ETS2` another core may still fault at a page that was just mapped. `Kernel::reaches_now` says whether the tables of the thread that runs let it do that access at that address now; if so the fault is nobody's news and the instruction runs again. Tests in the core and beside the model. The call from arm64's fault path is still to come with its count.
- **An address outside the direct map reads as all ones and says nothing (Low, the reviewer's):** on x86-64 no address of the kernel proper gets there. `Ram` refuses one outside the memory map, which stops the machine, and the boot walks the direct map over every range of that map. arm64 needs the same walk.
- **C-BM-1 (first Medium, now Low; the reviewer's):** what the loader checked can be changed by a device until bus mastering is off. A second look by the loader stops an accident and not an attacker, who could change the loader too; against that only the firmware's own protection helps. Built: after the walk the loader compares the kernel's segments, the noughts behind them and the first program with its own copies and stops at the first difference (three plants, each found), and the kernel says whether the IVRS claims protection before the boot (`IVinfo`, bit 1). Whether to refuse a machine that does not claim it belongs to the measured boot, and is Shankar's.
- **C-SF-1 (Medium, the reviewer's; arm64, open):** the retry of A64-9 has to be bounded: three times in a row for the same thread, instruction and address, then the fault is reported and a second count says that the tables and the processor disagree. With the call from arm64's fault path. The plant: an entry without the access flag.
- **Open on arm64 (the reviewer's):** A64-10, a clean of code outside the direct map must stop and not be passed over; A64-11, what runs before the MMU is on; C17-6, how long the clean of a 2 MiB frame holds the lock.
- **The boot in two halves (2026-12-31; the reviewer found nothing High).** `columen_kernel::rest` is the same on every architecture and takes one record of what was found ([columen-arm64-notes.md](../spec/columen-arm64-notes.md)).
  - **C-SD-1 (Medium), built but for arm64's part:** an arm64 processor without random numbers of its own may make its key from the firmware's bytes. Bytes that are plainly not random stop the boot. arm64's half has to wipe the firmware's copy; Vaahana's tree needs a new seed at each start, with a check that two boots differ.
  - **C-SD-2 (Medium), built:** `Found::check`, before anything is made of the record. Ten plants, one for each thing it looks at and one for the seeds, each found by its test.
- **The calls and the first program without x86-64's registers (2026-12-31).** [columen-arm64-notes.md](../spec/columen-arm64-notes.md), "The calls and the first program". x86-64 does what it did; arm64's half is tested on a host with a hardware of the test's own.
  - **A64-9 and C-SF-1, the kernel's call:** built, under the lock, with the machine's count.
  - **No right widens in place (Low, the reviewer's), built:** `set_entry` refuses to make an entry in use another one.
  - **The least lead of a timer** is worked out once (`rest::least_ahead`).
  - **The stack a call takes on x86-64 (Low, the reviewer's), made less:** the check of the frames measures it at every build, and it had come to 7,992 bytes of the 8,192 allowed. The largest frame on that path, 2,760 bytes, was a test image's: the numbers it says when the first program has gone, under everything the core did afterwards. They are said by a function of their own now: 7,448 bytes, and 9,328 with a fault of the kernel's own inside.
    8 KiB is half of the core's stack. The other half is for that fault, which saves and says on the same stack, and for what the reading of the disassembly cannot see.
  - **The frame of `rest::rest` on arm64 (Low, the reviewer's), made less:** 42 KiB from 48, and the boot's deepest path 79.6 KB from 85.6 of the 98.3 allowed, which are three quarters of the stack. What is left is what a boot makes and hands on by value, once: the kernel with its record of the free memory, the list of what the root task is told, and the free memory while it is given out. Nobody but the boot has it on a stack, and each build measures it.
  - **Trap dispatch on arm64 (Low, the reviewer's), tested:** registering an entry is answered `Unsupported` and registers nothing, and a trap from outside the trap page stays the program's fault, told at its `SVC` and never answered.
