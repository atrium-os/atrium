# Review: Calculator (2026-12-21)

Adversarial review of commit `a7b0d637a` (branch `claude/project-thread-afs7tj`):
`atrium-calc/` and `docs/spec/calculator.md`. Checked against AGENTS.md's
"Review checklist for new code", least privilege, bounded input, the
at-rest rule, CLI parity and licensing.

What was run: `cargo test` in `atrium-calc/` (17 + 7 pass),
`licence-audit.py atrium-calc` (0 failing), and the release `calc` binary
against about 40 hostile or edge-case sums, including maximum-length
(1 KiB) inputs built to stress the size checks.

## Verdict

No High. The manifest asks for a window and nothing else, nothing is
stored, the `num-*` crates are MIT/Apache-2.0, there is one accent button,
and the bounds hold: the worst 1 KiB inputs I could build (200 × `400!`,
110 × `1e1000/7`, 80 × `(1e1000+1/3)`, 63 nested `sqrt`, 1e1200 `mod`
chains) finish in 5 to 42 ms. The stdin reader is bounded. One Medium
correctness bug in the float conversion, and several wrong or misleading
answers at the edges.

## Medium

### M1. Numbers from about 1e301 to 1.8e308 break any float step

`ratio_f64` shifts the numerator and the denominator right by the same
amount (`max(bits) - 1000`) so neither overflows. When the denominator is
small, it shifts to 0, the division gives NaN, and the sum fails with "Not
defined for that number", although the value fits an `f64`:

| Sum | Answer | Should be |
|---|---|---|
| `ln(1e305)` | Not defined for that number | 702.28… |
| `sqrt(3e302)` | Not defined for that number | 1.73e151 |
| `1e305/3 + pi` | Not defined for that number | 3.33e304 |
| `2^1010 * 1.5 + e` | Not defined for that number | 1.65e304 |

(`1e301 + pi` still works, because there the shift is 0.) Fix: scale each
side to at most 64 significant bits on its own, then put the exponent
difference back (`(n_hi / d_hi) * 2^(shift_n - shift_d)`, by `powi` or
`ldexp`). Map an infinite result to "Too large". Add these four sums as
tests: each one fails on the current code.

## Low

- **L1. Overflow is reported as "Not defined".** Through the same path,
  `1e1000*1e1000`, `400!*400!`, `(1e1000+1/3)^2` and `sin(1e1000)` say "Not
  defined for that number". The number is defined, just too large, so
  these should say "Too large to work out". This mostly goes away with M1.
- **L2. Underflow shows as an exact 0.** `(1/3)^2048*(1/7)^2048` and
  `1e-1000*1e-1000` show `0`, which reads as exact for a number that isn't
  zero. (The JSON says `"exact":false`; the window doesn't.) Say "Too small
  to show", or show `≈ 0`.
- **L3. The power estimate refuses sums that fit.** `pow` refuses when
  `bits(base) × e > 4096`. `bits(3)` is 2, so `3^2500` (3963 bits, inside
  the bound) is refused, and so is a whole sum like `2^4000/3^2500` (about
  2.07e11). Estimate with `e × log2(|base|)` (or `(bits − 1) × e + 1` as a
  lower bound, checking the result afterwards).
- **L4. A literal past the exponent limit says "written wrong".**
  `1e1200 mod 7` gives "A number is written wrong". The number is written
  right but is too large, so say "Too large".
- **L5. Literals skip the 4096-bit rule.** `Tok::Num` goes straight to
  `Num::Exact`. A 1 KiB literal with `e1000` is about 7,400 bits, so the
  module's "every number on the way is bounded to `MAX_BITS`" doesn't
  hold for literals. The input length still bounds it (measured: no cost
  problem), so this is only about the invariant. Pass literals through
  `checked` so it holds as documented.
- **L6. The preview is worked out in `render`.** `Session::preview` runs
  `eval` each time the window draws. It's cheap (at most about 40 ms
  measured for the worst 1 KiB sum), but a draw that does arithmetic is
  the wrong place. Work it out once when the input changes and keep it.

## Checked and fine

- Manifest: window only (`network = "none"`, no files, clipboard,
  workers or embeds), 128M.
- At rest: nothing; history is in memory, at most 100 entries.
- Bounds: input 1 KiB, nesting 64 (every recursive path through
  `expr`/`unary`/`^`/functions/`√` counts), factorial ≤ 400, products and
  quotients checked before they are worked out, `checked` after.
  Timings above.
- `calc` stdin: each line read through `take(1025)`. An overlong line is
  skipped in 64 KiB chunks with the buffer cleared, then refused whole;
  bad UTF-8 is replaced and then bounded by `eval`; a broken stdout exits
  1. JSON strings escape quotes, backslashes and control characters.
- Programmer mode: wrapping arithmetic at the width, `i64::MIN / -1` by
  `wrapping_div`, divide by zero refused, shifts ≥ width defined,
  negative shifts refused, numbers wider than the word refused.
- CLI parity: every window sum, mode, angle, base and width is a `calc`
  option; history recall maps to `ans` on stdin.
- Look: `HeaderBar` with capsule tabs, `StatusBar`, `CommandPalette`, one
  accent (`=`). Not yet seen on frescod (spec §7).

## Recheck (f60aa3acd, 2026-12-21)

Run: `cargo test` (18 + 7 pass), the release `calc` against the sums
above plus edge cases on both sides of the float range, and the 1 KiB
stress sums again (6 to 46 ms).

- M1 fixed: `ln(1e305)` 702.288453363184, `sqrt(3e302)` 1.73205080756888e151,
  `1e305/3 + pi` 3.33333333333333e304, `2^1010 * 1.5 + e`
  1.64583722063811e304.
- L1 to L6 fixed: overflow says Too large; float underflow says "Too small
  to show"; `3^2500` is exact and `2^4000/3^2500` is 207417720342.07;
  `1e1200 mod 7` is 1 (correct); `1e99999999999` is Too large; literals
  are checked; the preview is cached.
- Edges also right: `1e-320` (subnormal) is kept, `1e308*10` is 1e309
  (exact), `0*1e-1000` is 0, `exp(-1000)` is Too small.

One new Low, optional:

- **L7. A function of an exact number past the float range can't be
  worked out.** `ln(1e1200/7)` is about 2761.2, but it says Too large,
  because the argument goes through `f64` first. The same happens for
  `log` and `log2` (and for `sqrt` and `cbrt` when the root isn't exact).
  For the logs, `ln(n/d) = ln(n_hi) − ln(d_hi) + (shift_n − shift_d) × ln 2`
  works from the 64-bit parts that `ratio_f64` already makes. If that's
  not worth doing, say "Too large for this function" rather than "Too
  large".

Nothing else is open except the frescod run (spec §7).

## L7 recheck (e0e310c29)

Fixed. Tests pass (18 + 7). Checked against independent values:
`ln(1e1200/7)` 2761.1562014438, `log(1e1200/7)` 1199.15490195999,
`sqrt(1e601/3)` 1.82574185835055e300, `cbrt(-1e900/7)`
−5.2275795857471e299, `ln(1e-1200/7)` −2765.04802174191,
`log2(2^4000/3)` 3998.41503749928. Domain errors are unchanged. Nothing
is open in code; the frescod run (spec §7) remains.
