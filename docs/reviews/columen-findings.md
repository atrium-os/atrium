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
| F3 | med | the spec said "no reference counts" but the kernel must know when the last capability to an object goes | **fixed** as a per-object capability count, checked by the invariants; spec corrected |
| F4 | low | the invariant check wrongly rejected an object that fills its untyped exactly | **fixed** (found by the random tests; test `an_object_may_fill_its_untyped_exactly`) |
| F5 | med | a revoke can be kept from finishing by another thread deriving from the descendants while it runs | **open**, documented in kernel spec §3.3. Option: mark the whole subtree lazily |
| F6 | low | a preempted revoke that is never resumed leaves its slot marked | **open**, documented; acceptable if the invoker's restart is guaranteed by the kernel's restartable-call rule |
| F7 | low | the model's `retype` searches the object table, which is not constant-time | **not a kernel issue**: the table is a model abstraction; the kernel creates objects in place |
