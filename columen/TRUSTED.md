# What Columen's proofs and tests take on trust

A proof is only as strong as what it assumes. Every assumption is listed here; the
check script counts `assume`, `admit`, `assume_specification`, `external_body` and the
`verifier::external*` and `verifier::trusted` attributes in `columen/proofs` and fails if the
number differs from the **Count** line below, so adding one is always a visible change.

**Count: 0** uses of any of these in Verus code.

## Verus

| file | proves | trusted |
|---|---|---|
| `proofs/untyped.rs` | the placement arithmetic of `retype`, as the function `place`: no overflow, new objects inside the untyped object and above the watermark it was given, aligned, mutually disjoint, new watermark correct, refusal only when they do not fit. For all inputs with objects no larger than the untyped | Verus and Z3 themselves; `vstd`'s arithmetic lemmas (verified when Verus is built). **What it does not prove** (review C2-4): that new objects miss the existing ones, which also needs the model's invariant that every live object lies below the watermark (checked by `State::check`, not proved); and that resetting the watermark when the last object goes is safe, which is the step that matters most for memory safety and is where a stale TLB entry would bite (finding C1-9). **Gap:** the model's `retype` repeats this arithmetic by hand in plain Rust; nothing mechanical ties the two. The gap closes when `columen-core` is written in Verus and is the code that runs. The proof assumes an untyped object of at most 2^40 units placed below 2^62 and at most 8 objects per call; the model enforces the size and count (`MAX_UNTYPED_BITS`, `MAX_RETYPE`) and refuses larger objects before the arithmetic, but does not state the bound on the base |

Mutations tried against `proofs/untyped.rs`, each rejected by Verus: rounding up by a
whole `size` even when already aligned; an off-by-one in the fit test; refusing a
placement that fits.

## Kani

| file | proves | trusted |
|---|---|---|
| `model/src/proofs.rs` | `boot_keeps_the_invariants`: on a 4-object, 4-slot space, boot leaves every invariant in place, and the invariant check itself has no overflow, no index out of range and no loop past `unwind(18)` on that state (3053 checks, about 2 minutes). `rights_only_narrow`: rights masks only narrow | Kani 0.68.0 and CBMC 6.11.0. Both run from a concrete or two-byte input: they say nothing about the operations. Kani reports two unsupported constructs in the build (`caller_location` and the foreign function `rust_begin_unwind`); both are in the panic path of `core`, and both checks pass as unreachable in each harness, which is also what the no-panic lints promise |

**What Kani does not prove here** (first Kani run, finding K-1): that sequences of
operations keep the invariants. The two harnesses written for that
(`three_operations_keep_the_invariants`, `nested_revokes_in_any_order`) and a
one-operation harness with a concrete slot list all exhausted 13 to 14 GB in CBMC's
symbolic execution, before the solver started: the whole-state check has 22 loops over
a state that is symbolic after any operation. They are removed. That claim is carried
by the exhaustive tests below, which are complete within their bounds but are tests of
the model, not proofs; proofs of the operations are left to Verus on `columen-core`.

Recipe (cloud sessions too; the Mac is not needed):
`cargo install --locked kani-verifier && cargo kani setup`, then
`sh scripts/columen-check.sh --kani`, which runs Kani from outside the tree with a
memory cap (`COLUMEN_KANI_MEM_KB`, default 12 GB) and a time limit for each harness
(`COLUMEN_KANI_TIMEOUT`, default 20 minutes).

## Tests

| what | trusted |
|---|---|
| `State::check` | that the listed invariants are the right ones. They now include revocation completeness (ghost stamps) and the derivation rules, but "no operation creates authority" is stated only as properties of states, not of steps; that is left for the Verus refinement (finding C1-3c) |
| exhaustive tests (`model/tests/exhaustive.rs`) | complete only within their bounds: every sequence of up to 3 operations from boot on a 6-object, 6-slot space (9306 operations), and every sequence of up to 2 from each of the prepared worlds on an 8-object, 10-slot space (14,664 operations; the worlds: a written frame; a sealed frame running through a ticket; two frames with a ticket for one, the other unsealed or sealed; a frame running through a bound grant; a revoke in progress; a DMA domain; translation tables deleted, orphaned or taken out; two levels of tables with a mapping in the lower one; device memory, which only the capability model knows: the random run and the several-core model do not). Arguments come from fixed sets: 11 or 13 slot references, five rights masks for a copy and four for an owner's copy (so capabilities with only one of WRITE and REVOKE exist), budgets 1, 2 and unlimited, retype of one object of each kind and of two endpoints. For every distinct state: `State::check`, no internal error, a refused operation changed nothing, the step rules (who may copy what, make objects, seal, bind, revoke, endorse, map readable, writable or executable, and through which ticket or grant), and everything half done can be finished. About 363,000 distinct states. Trusted: the argument sets and the worlds, chosen by hand; the step rules, hand-written (none for `store`, which stands for hardware); nothing beyond the depth (`COLUMEN_EXHAUSTIVE_WORLD_DEPTH=3` goes one deeper in the worlds, far too slow for the gate). Coverage is asserted (every operation succeeds, preemptions occur, executable mappings exist) |
| capabilities run by several cores (`model/tests/joined.rs`) | every sequence of five steps (six in the long run) of two cores and the IOMMU from two prepared worlds, and random runs of three cores: the capability model's invariants, no stale translation in a core or the IOMMU, no translation to a destroyed frame, no sealed frame writable, never writable and executable, frames, page tables and address spaces held exactly as records name them, no translation or table pointer of an address space whose object is gone, no remembered table pointer to a destroyed table or to one that is installed elsewhere, and a removing call that waits leaves fewer capabilities; while any revoke is part done no step of any core leaves it more steps to take than before, and each further round of it takes one or ends it, where a step removes a capability, begins the destruction of a CNode or looks at one of its slots, counted from the start for every CNode whose capabilities are all to be removed (two more worlds, with a CNode inside another, start one round before and just after a destruction begins; five planted faults seen). Trusted: the measure itself, written in the test. Trusted: that one locked section is one step (the lock model covers how the lock is taken and how cores wait); that a mapping is a frame in an address space with no address; that a core may load any live mapping; the two prepared worlds and the list of calls; depth, not the whole graph; that the capability a mapping was made through stands for its address; one page table per address space, no levels, one remembered table pointer per core. Each of the eight rules switched off is found by a scripted test and by the enumeration |
| slot addresses (`model/tests/addr.rs`) | every two calls of one cell (copy, owner's copy, mint, move, delete, revoke, retype of an endpoint or a CNode, over eight addresses: four slots of its own CNode and four of a shared one) for each of the 16 sets of rights on its capability to the shared CNode, from a world at rest and from one with a revoke under way in the shared CNode: without the write right the shared CNode's capabilities are unchanged, without the read right the cell gains no object that was there, without the owner's right no owner's copy comes out, without read and write nothing made through the memory capability there is taken back and no revoke under way there ends. Trusted: the one world; two calls, since at three a cell may rightly empty a slot it filled itself; that a thread reaches its own root CNode with full rights (no threads in the model); that every other operation only uses the capabilities it names, so needs the read right (not enumerated; `columen-core` must route every argument through `resolve`). Sixteen planted faults found, fifteen of them by the enumeration alone |
| lock and shootdown (`model/tests/cores.rs`) | the whole graph of reachable states of `Machine` for 2 cores with 2 frames, 2 cores in 2 address spaces, 3 cores with 1 frame, and 3 cores in 2 and in 3 address spaces, and again with the calls on translation tables for 2 cores, 2 cores in 2 address spaces and 3 cores (about 35 million states in all): the invariants in every state; from every state a state with nothing in progress is reachable; no step of another core makes a waiting core wait for more; once all cores have served their requests nobody waits and every core in the kernel can take a step of its own; and every such step lowers a fixed distance to user mode. Trusted: that the steps are the right atoms (a call is "take the lock" then "do everything and release"; a TLB load is one step, as it is within one instruction; serving requests is one step; seeing that all have answered and retiring the record are two steps since review finding C11-1); the sizes; that every other core is always told; that one table per address space stands for a tree of them, and that a core's memory of a table is one bit which only a request naming the table clears. Reachability is not fairness: it shows a way out exists, not that it is taken. The same check with a rule switched off fails (deadlock twice, a stale translation once, and for the three table rules a remembered table twice and a sealed frame written once), which is its positive control. Not joined with the capability model |
| the ABI (`abi/tests/abi.rs`) | that the spec's tables are parsed as intended (a method is a word in backticks outside parentheses in §4.2; a planted extra method in the spec made the test fail; since review finding C14-2 the fault table is compared both ways and the prose of §3 to §6 may name, in backticks and capitalised, only crate items or a short written list). The comparison is of names and counts: what each method does and takes is not in the crate yet |
| random tests | a hand-written generator. Coverage is asserted: each operation completed many times, preemptions, zombies, refused derivations, restarts. The tests keep their own record of derivations, built only from operation results, and compare the model against it exactly (every capability under the nearest surviving one it came from; nothing derived from a revoked capability left), with no exemptions; the record's own rules are hand-written too. The step bound they assert for a revoke is the size of the whole capability space, so it shows termination, not the bound the spec states (finding C2-3) |
| mutation checks | done by hand per change set and listed in the findings register; not yet automated |
| Miri | the case tests passed under Miri for model v1. Not rerun for v2 (too slow for the session); the crate forbids `unsafe`, so Miri can only find problems in `core` itself |

## Tools

Verus is built from source at commit `e6c7e5995b479fcc716f465c28dfaa04ca05f489` with
Rust 1.100.1 and Z3 4.16.0 by `scripts/columen-verus-setup.sh`.
