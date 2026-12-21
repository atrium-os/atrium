# Columen engineering: how the kernel is built

> **Research track. This does not change Atrium as it is built today.** Atrium ships on
> the FreeBSD kernel. See [atrium-microkernel.md](atrium-microkernel.md) §20.

**Status: in force from 2026-12-18.** Shankar: "design the kernel systematically. proper
systematic, safe rust code, adversarial review thread, formal verification, vaahana
emulation testing, proper specs, architecture, documentation." This document is the
process. The design is in [atrium-microkernel.md](atrium-microkernel.md) (kernel),
[atrium-microkernel-system.md](atrium-microkernel-system.md) (above the kernel) and
[atrium-microkernel-drivers.md](atrium-microkernel-drivers.md) (drivers).

## 1. The order of work, for every piece

1. **Spec.** The behaviour is written in a spec section first, with its decision
   recorded.
2. **Model.** It is written as an executable model in safe Rust: small, obviously
   correct where possible, with its invariants as a runnable check.
3. **Proof.** The model's invariants are checked for every case within small bounds
   (exhaustive enumeration, and Kani where it can finish) and proved, for the core,
   without bounds (Verus). Proving regularly changes the spec; that is the point.
4. **Code.** The kernel code is written to match the model, and shown to match by
   lockstep testing and refinement proofs.
5. **Test on Vaahana**, both architectures, including injected faults.
6. **Adversarial review** of the change set. Findings go in the register.
7. **Documentation** updated in the same change: spec, crate docs, this plan's status.

A piece is not done until all seven are. §8 is the checklist; §10 says honestly where
each piece stands.

## 2. Architecture

Everything lives under `columen/`, its own Cargo workspace. `(planned)` crates do not
exist yet.

| crate | what | unsafe? | depends on |
|---|---|---|---|
| `columen-model` | the executable specification: capability space now; address spaces, IPC and scheduling to follow as modules | forbidden | nothing |
| `columen-abi` | what user space and kernel share: trap numbers, method ids, message layout, error codes. The single list of operations | forbidden | nothing |
| `columen-core` (planned; design proposal in [columen-core.md](columen-core.md)) | the kernel's logic: capabilities, objects, IPC, scheduling, written against a hardware trait and with no knowledge of any CPU. Runs on the host under test | forbidden | abi |
| `columen-hal` (planned; design in [columen-hal.md](columen-hal.md), which moves the decisions into this crate and leaves the arch crates primitives only) | the hardware trait: page tables, context switch, interrupt controller, timer, IOMMU, CPU power | forbidden | abi |
| `columen-arch-x86_64`, `columen-arch-aarch64` (planned) | the implementations of that trait, entry and exit paths, boot | **the only place it is allowed** | hal |
| `columen-kernel` (planned) | the binary: core plus one arch | forbidden | core, one arch |
| `columen-lockstep` (planned) | drives `core` and `model` with the same inputs and compares every result and state | forbidden | model, core |
| `columen-rt`, root task, memory manager (planned) | user space, in the order of the system spec | forbidden outside a small audited runtime layer | abi |

**Rules of the structure**

- `core` never depends on an arch crate. Whatever needs the machine goes through `hal`,
  so nearly all kernel logic is plain safe Rust that runs, is fuzzed and is proved on the
  host.
- The model depends on nothing and nothing in the kernel depends on the model. They meet
  only in tests and proofs.
- No third-party crates in the kernel. Any proposed dependency needs a written case, the
  licence audit, and the reviewer's agreement.

## 3. Safe Rust rules

Enforced by `columen/Cargo.toml` workspace lints, which fail the build, not by habit.

| rule | how it is enforced |
|---|---|
| no `unsafe` outside the arch crates | `unsafe_code = "forbid"` in the workspace; arch crates opt out one crate at a time |
| every `unsafe` block has a `SAFETY:` comment and sits behind a safe function with a stated contract | review; plus the **unsafe ledger**: `columen/UNSAFE.md` lists every block, and the check script fails if the count in the code differs from the ledger, so adding one is always a visible line in review |
| no panic paths | clippy `indexing_slicing`, `unwrap_used`, `expect_used`, `panic`, `unreachable`, `todo`, `unimplemented` are errors. What cannot happen returns `Error::Internal`, and the proofs show it is never returned |
| no silent arithmetic | clippy `arithmetic_side_effects` and `as_conversions` are errors: every addition is checked, every conversion is `From` or `try_from` |
| no heap in the kernel | `core` and the arch crates do not link `alloc` |
| bounded work | every loop is bounded by a constant or spends a step budget; no recursion. Checked in review and by the "one step at a time" tests |
| everything documented | `missing_docs` is on; a comment states the invariant, not the history |
| one toolchain | the tree's pinned nightly; moved only for the whole tree |

Tests may use `unwrap` and indexing, with an explicit `allow` at the top of the file.

## 4. Verification

### 4.1 Levels

| level | what it shows | tool |
|---|---|---|
| V0 | no undefined behaviour by construction, no panic paths | the lints of §3 |
| V1 | each operation does what its spec says, case by case; the invariant check catches broken states | unit tests; hand-broken states in `invariants.rs` |
| V2 | invariants hold over long random sequences, with preemption and interleaving | `tests/random.rs`, later the lockstep fuzzer |
| V3 | invariants and step rules hold for **every** sequence and argument within small bounds | `tests/exhaustive.rs` (enumeration in plain Rust, a test); Kani for what it can finish. Kani could not finish whole-state checks of the model (finding K-1) |
| V4 | invariants hold without bounds, and the kernel code refines the model | Verus |
| V5 | the binary has no panic machinery and no unexpected symbols | inspection of the linked kernel, in CI |

### 4.2 Tests must be able to fail

A passing test proves nothing unless it fails on wrong code. For each crate:

- the invariant check has a test per violation that breaks a state by hand;
- before a change set is called done, a few **mutations** are applied by hand to the
  code (drop a check, skip a step) and the tests are confirmed to fail; the mutations
  tried are listed in the commit message;
- random tests assert that every operation actually completed many times, so a
  generator that only produces rejected calls cannot pass.

### 4.3 Proof order

1. Capability space: tree well-formed, rights only narrow, counts exact (model: V2 done).
2. Untyped accounting: objects never overlap, memory returns exactly once.
3. Revoke: complete, and terminates in a bounded number of steps for a quiet tree.
4. Frames, mappings and sealing (answers review findings H1 and H2 first).
5. IPC and reply objects; budgets; then the scheduler.

### 4.4 The trusted base of the proofs

A proof is only as good as what it assumes. `columen/TRUSTED.md` lists every `assume`, every Kani stub or unwind bound, every
Verus `external_body` and trusted specification, with the reason. The check script
counts them in the code and fails on a mismatch with the ledger, the same way as for
`unsafe`.

### 4.5 Tools

- **Verus** is built from source at a pinned commit by `scripts/columen-verus-setup.sh`
  (Shankar's OK, 2026-12-18). `sh scripts/columen-check.sh --verus` runs every file in
  `columen/proofs/` and requires each to report verified items and no errors.
- **Kani** (0.68.0) installs in a cloud session or on the Mac with `cargo install --locked
  kani-verifier && cargo kani setup`; `--kani` runs Columen's harnesses from outside the
  tree, with a memory cap and a time limit for each harness.
- Proof files are mutated by hand like tests (§4.2): a proof that still passes after the
  code under it is broken proves nothing. The mutations tried are listed in
  `columen/TRUSTED.md`.

## 5. Testing on Vaahana

| tier | what | where |
|---|---|---|
| T0 | unit, random and proof checks of the pure crates | any host; `scripts/columen-check.sh` |
| T1 | lockstep: kernel core against the model | any host |
| T2 | boot tests: the kernel boots in Vaahana on arm64 and x86-64, runs test cells, reports pass or fail over the serial port | the Mac (and a Linux host for x86-64) |
| T3 | fault injection from the device side: interrupt storms, DMA to forbidden addresses, memory errors, devices that never answer | Vaahana device models |
| T4 | trace comparison for ported drivers and the network stack against FreeBSD (system spec §7.3, §8.3) | Vaahana |
| T5 | real hardware: the R9700 box | later |

- Columen's VMs are disposable and its own. It never uses the shared Mac VM or its
  queue, and holds Vaahana's heavy lock like any other gate.
- **Needed from Vaahana** (a separate project; requests go through Shankar): GICv3 with
  an SMMUv3 on arm64; an IOMMU with interrupt remapping on x86-64; FRED if it can be
  modelled; a way to record device register traffic; hooks to inject the faults of T3.
  Which of these exist today has not been checked from this session.
- Vaahana is not available in cloud sessions, so T2 and above run on the Mac. T0 and T1
  run anywhere and gate every change.

## 6. Adversarial review

- A standing review thread, "Review Columen kernel code adversarially", receives every
  change set (specs and code) and attacks it: soundness of unsafe code, capability and
  revocation logic, mismatches between spec and code, claims without evidence, tests
  that cannot fail, proofs resting on assumptions.
- Its findings, and anything found while building, go in
  [columen-findings.md](../reviews/columen-findings.md): one row each, never deleted,
  with a status.
- **No milestone closes with a High finding open.** A finding is closed by a fix with a
  test or proof, or by a written reason the reviewer accepts.
- The author does not mark their own work reviewed.

## 7. Documentation

| what | where | rule |
|---|---|---|
| design and decisions | the three specs | normative; changed in the same commit as the behaviour |
| the precise rules of the capability space | `columen-model` | the model is what the kernel is checked against. A difference between prose and model is a finding in the register, decided on its merits; neither wins by default (review C1-12) |
| how the code is organised | `columen/README.md`, each crate's top-level doc comment | kept current; `missing_docs` enforces item docs |
| process | this file | |
| findings | `docs/reviews/columen-findings.md` | |
| what is unsafe, what is assumed | `columen/UNSAFE.md`, `columen/TRUSTED.md` | counted against the code |
| where work stands | the Columen row of `docs/HANDOFF.md`; §10 here | updated before every hand-over |

## 8. Definition of done for a change set

- [ ] The spec section exists and matches.
- [ ] `sh scripts/columen-check.sh` passes: format, lints as errors, all tests.
- [ ] New invariants have a broken-state test; mutations tried are named in the commit.
- [ ] The exhaustive tests reach the change (their coverage asserts say so), and
      `--kani` has been run, or the commit says plainly that it was not.
- [ ] No new `unsafe` or proof assumption without its ledger line.
- [ ] Docs updated; findings register updated.
- [ ] Sent to the review thread; High findings answered.

## 9. Keeping out of the regular flow

As kernel spec §20: nothing outside `columen/` depends on it; the regular build, image
and gates do not build or run it; its script is `scripts/columen-check.sh` and its
future gates are named `columen-*`. `scripts/kani-check.sh` and the other tree-wide
sweeps list their crates explicitly and do not include Columen.

## 10. Where things stand

| piece | spec | model | V1 | V2 | V3 | V4 | code | Vaahana | reviewed |
|---|---|---|---|---|---|---|---|---|---|
| capability space (objects, derivation tree, retype, copy, mint, move, delete, revoke) | kernel §3.3 | `columen-model` | done | done | exhaustive enumeration in the gate (about 363,000 distinct states, no violation); Kani: boot and rights proofs pass, whole-state harnesses could not finish and were removed (K-1) | started: `proofs/untyped.rs` proves retype's placement arithmetic for all inputs (18 verified, 0 errors) | not started | n/a | reviewed three times on 2026-12-18. The third review found no High; its Medium findings C3-1 and C3-2 (plain copy passed the Revoke right; a marked slot could be moved) are fixed, the rest are spec text or open (register) |
| frames, mappings, sealing (map, unmap, seal, ExecGrant binding) | kernel §3.5, §3.6 | `columen-model` (`frames.rs`) | done | done (own frame-heavy run with a content oracle) | as the row above: five prepared frame worlds enumerated | not started | not started | n/a | reviewed twice (change sets 4 and 5: three High on ExecGrant, C4-1, C4-2 and C5-1, fixed; change sets 6, 7 and 8 had no High; frozen until the Kani harness had been built and run, which it now has: the freeze has ended). The shootdown window and kernel writes to the IPC buffer are not modelled (C1-9, C4-4) |
| IPC, reply objects, budgets | kernel §6 | not started | | | | | | | |
| locking and shootdown | kernel §5.5 | `columen-model` (`cores.rs`) | done | n/a: every interleaving is enumerated | whole reachable graph for five machine sizes, three of them again with translation tables (about 35 million states): invariants, and no deadlock | not started | not started | n/a | reviewed once (change set 11: one High, C11-1, fixed in change set 12; change set 12 reviewed, no High). Open: live-update rendezvous, targeted shootdown, IOMMU, joining with the capability model |
| the ABI: traps, object types, methods, rights, errors, message header | kernel §3.2, §4 | n/a (a list, not behaviour) | every number unique and decoding back over its whole range; strict decoding of rights, status and header | n/a | n/a | n/a | `columen-abi`, done as a draft (version 0); the spec's tables are compared with it by its tests | n/a | reviewed once (change set 14: one High, C14-1, fixed in change set 15; change set 15 reviewed, no High) |
| scheduling | kernel §8 | not started | | | | | | | |
| boot on Vaahana (M1) | kernel §14 | n/a | | | | | not started | not started | |

**Next, in order:** the rest of the join (the list is at the end of the findings register: tables as installed objects, the IOMMU, preemption inside a revoke); `columen-core`'s capability
space with the lockstep fuzzer; then the first boot on Vaahana.
