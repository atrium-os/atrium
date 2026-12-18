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
| `model/src/proofs.rs` | for a 4-object, 3-slot capability space, three arbitrary operations keep every invariant and never return `Internal`; and two revokes, one beneath the other, stepped and given up in any order, leave everything where it was and complete exactly (`nested_revokes_in_any_order`) | **Not yet run** (no Kani in cloud sessions), so today it proves nothing. Bounds: `unwind(14)`, probably too small for the loops in `check` and to be tuned on the first run; arguments limited by `kani::assume` to slot references just past the table, sizes up to 12 bits, budgets up to 4. `kani::cover!` lines report whether a preempted operation, an unfinished destruction, a new object and a refused derivation are reached |

## Tests

| what | trusted |
|---|---|
| `State::check` | that the listed invariants are the right ones. They now include revocation completeness (ghost stamps) and the derivation rules, but "no operation creates authority" is stated only as properties of states, not of steps; that is left for the Verus refinement (finding C1-3c) |
| random tests | a hand-written generator. Coverage is asserted: each operation completed many times, preemptions, zombies, refused derivations, restarts. The tests keep their own record of derivations, built only from operation results, and compare the model against it exactly (every capability under the nearest surviving one it came from; nothing derived from a revoked capability left), with no exemptions; the record's own rules are hand-written too. The step bound they assert for a revoke is the size of the whole capability space, so it shows termination, not the bound the spec states (finding C2-3) |
| mutation checks | done by hand per change set and listed in the findings register; not yet automated |
| Miri | the case tests passed under Miri for model v1. Not rerun for v2 (too slow for the session); the crate forbids `unsafe`, so Miri can only find problems in `core` itself |

## Tools

Verus is built from source at commit `e6c7e5995b479fcc716f465c28dfaa04ca05f489` with
Rust 1.100.1 and Z3 4.16.0 by `scripts/columen-verus-setup.sh`.
