# What Columen's proofs and tests take on trust

A proof is only as strong as what it assumes. Every assumption is listed here; the
check script counts `assume`, `admit` and `external_body` in `columen/` and fails if the
number differs from the **Count** line below, so adding one is always a visible change.

**Count: 0** uses of `assume(`, `admit(` or `external_body` in Verus code.

## Verus

| file | proves | trusted |
|---|---|---|
| `proofs/untyped.rs` | the placement arithmetic of `retype`: no overflow, new objects inside the untyped object, above everything made before, aligned, mutually disjoint, watermark correct, refusal only when they do not fit. For all inputs | Verus and Z3 themselves; `vstd`'s arithmetic lemmas (verified when Verus is built). **Gap:** the model's `retype_inner` repeats this arithmetic by hand in plain Rust; nothing mechanical ties the two. The gap closes when `columen-core` is written in Verus and is the code that runs. The proof also assumes an untyped object of at most 2^40 units placed below 2^62 and at most 8 objects per call, which the model enforces (`MAX_UNTYPED_BITS`, `MAX_RETYPE`) for the size and count but does not state for the base |

Mutations tried against `proofs/untyped.rs`, each rejected by Verus: rounding up by a
whole `size` even when already aligned; an off-by-one in the fit test; refusing a
placement that fits.

## Kani

| file | proves | trusted |
|---|---|---|
| `model/src/proofs.rs` | for a 4-object, 3-slot capability space, three arbitrary operations keep every invariant and never return `Internal` | **Not yet run** (no Kani in cloud sessions). Bounds: `unwind(14)`; arguments limited by `kani::assume` to slot references just past the table, sizes up to 12 bits, budgets up to 4. No `kani::cover` yet, so a vacuous pass is not excluded |

## Tests

| what | trusted |
|---|---|
| `State::check` | that the listed invariants are the right ones. Review C1-3 says they are structural only and miss revocation completeness and "no authority is created"; open |
| random tests | a hand-written generator; coverage is asserted only as "each operation completed many times" |

## Tools

Verus is built from source at commit `e6c7e5995b479fcc716f465c28dfaa04ca05f489` with
Rust 1.100.1 and Z3 4.16.0 by `scripts/columen-verus-setup.sh`.
