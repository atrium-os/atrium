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
| H1 | high | `Seal` has no stated precondition: a surviving writable capability, CPU mapping or DMA mapping lets sealed content change after it was hashed | **open.** Next change set: `Seal` succeeds only on a frame with no writable mapping (CPU or IOMMU) and no other writable capability; modelled before any code |
| H2 | high | the executable-or-writable rule and "revoke unmaps DMA" need to find a frame's mappings, but the spec had no reverse map | **open.** Proposed: a mapping is recorded in the capability that made it (one mapping per frame capability, as seL4 does), so mappings are found by walking the frame's capabilities in the derivation tree. Next change set, in the model first |
| H3 | high | trap dispatch removes the trap-page defence from every cell that uses it | **designed.** Off unless the manifest asks; the default FreeBSD personality does not use it (kernel spec §5.2) |
| H4 | high | one kernel lock, interrupts masked, and TLB-shootdown IPIs can deadlock; same for the live-update rendezvous | **open.** Proposed: the lock holder never waits for acknowledgements while holding the lock; cores waiting for the lock poll and service shootdown requests. To be modelled with the scheduler |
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
| C1-8 | med | the H2 proposal (find mappings by walking caps) is unbounded and races `Seal` | **accepted, open**: per-frame counters instead; decide what happens to the memory manager's writable master on `Seal`. Next model |
| C1-9 | med | the H4 proposal needs a pending-shootdown state that `Seal`, `MapExec` and memory reuse wait on | **accepted, open**. Next model |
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

