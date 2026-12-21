# Calculator (`atrium-calc`, `org.atrium.calc`)

> **Status.** Built 2026-12-21 on branch `claude/project-thread-afs7tj`, host
> tests pass; not yet run on frescod. Item 3 of the everyday-apps list
> (image-viewer.md §8).

## 1. What it is

A calculator with three modes (Basic, Scientific, Programmer) and a history,
as a window (`atrium-calc`) and a command (`calc`) on one engine
(`atrium_calc::engine`, `::prog`, `::session`).

| Rule | How |
|---|---|
| Least capability | `atrium.toml` asks for a window only: `network = "none"`, no files, no clipboard, no workers, `embeds = []`, 128M. |
| Data at rest | None. History is in memory, at most 100 entries, gone with the window. |
| Untrusted input | Only what the person types, still bounded (§2). |
| Look | `atrium-chrome` `HeaderBar` (AppMark `MATH_OPERATIONS`, mode capsule tabs, palette), `StatusBar`, `CommandPalette`; `=` is the one primary (accent) button; Phosphor `TRASH` for Clear History. |
| CLI parity | `calc` does every sum the window does, with `--json` (§5). Mode, angle, base and width are options. |

## 2. The engine

- Numbers are exact fractions (`num-rational`, MIT/Apache-2.0) while every
  step is exact: `0.1 + 0.2 = 0.3`, `1/3 × 3 = 1`, `2^64` in full. They become
  an `f64` only through a function with no exact answer (`sin 1`, `ln 2`,
  `sqrt 2`, `pi`, `e`).
- Exact where people expect it: `sqrt 16`, `8^(1/3)`, `∛-27`, `log 1000`,
  and in degrees `sin 30 = 0.5`, `cos 90 = 0`, `tan 45 = 1`, `asin 0.5 = 30`.
  Float rounding at a zero of a trig function is snapped to 0.
- Grammar: `+ −`, then `× ÷ mod` and side-by-side (`2π`, `2(3+1)`), then unary
  minus, then `^` (right-associative, `-2^2 = -4`), then postfix `!` and `%`
  (÷100). Functions: `sin cos tan asin acos atan ln log log2 sqrt √ cbrt ∛
  abs exp`; names `pi π e ans`. `2e3` is an exponent, `2e` is 2 × e.
- Bounds (each with a test): input ≤ 1024 bytes, nesting ≤ 64, a fraction's
  numerator and denominator ≤ 4096 bits, literals included (past that the
  value becomes a float), a power's size (e × log2 of each side) checked
  before it is worked out, factorial ≤ 400, a literal within 1e±1200.
- A float step never turns a range problem into a wrong answer: an exact
  value goes to a float with each side cut to 64 bits on its own, past a
  float's top is "Too large", and a product, quotient, power or `exp` of
  non-zero inputs that falls under 1e-308 is "Too small", never 0.
- Shown with 15 significant digits; whole numbers up to 40 digits in full;
  positional from 1e-6 up to 1e21, `1.5e25` outside.
- Every refusal has words ("Can't divide by zero", "A bracket isn't
  closed", "Logarithms need a number above 0", …).

## 3. Programmer mode

Whole numbers of 8, 16, 32 or 64 bits, signed or not. Bare numbers are read
in the chosen base; `0x 0b 0o 0d` override it (not `0b`/`0d` in hex, where
they are digits). Operators in C's order: `| ^ & << >> + - * / %`, unary
`- ~`. Arithmetic wraps at the width; a typed number wider than the word is
refused ("Too large"); a shift by the width or more empties the word (sign
fill for a negative number shifted right); a negative shift is refused. The
answer is shown in all four bases; pressing a base reads in it. Keys for
digits outside the base are disabled.

## 4. The window

Display (the sum, cut from the left so its end shows; a live preview
`= 42` while typing; the answer, or the refusal's words in the danger
colour), the mode's keys left of the basic block, a history pane on the
right when the window is at least 600 wide (newest first; pressing one puts
its sum back; Clear History). After `=`, an operator goes on from the answer
(`ans+…`) and a digit starts a new sum. Keyboard: typing, Enter or `=`,
Backspace, Esc/Delete clears, Ctrl+1/2/3 modes, Ctrl+K palette.

## 5. The command

```sh
calc '0.1+0.2' 'sqrt 2 * 3'            # 0.3, 4.24264068711929
calc --rad 'sin(pi/2)'                 # degrees by default
calc --prog --hex 'ff & ~0x0f'         # F0
calc --prog --bits 8 --unsigned '200+100'   # 44
calc --json '1/3' '1/0'                # {"input":…,"result":…,"exact":true} / {"input":…,"error":…}
printf '6*7\nans+1\n' | calc           # one sum per line; ans carries
```

Exit 1 if any sum failed, 2 for a bad option. A stdin line over 1024 bytes
is refused whole (never worked out cut short).

## 6. Tests

- Engine 7, programmer 4, session 7 unit tests (`cargo test`), including
  the bounds above.
- `tests/window.rs` (7, headless): typing and Enter, pressing keys,
  errors, history recall and clear, scientific and programmer keys, the
  base-gated digit keys, the narrow layout, and the sum kept on screen.
- `calc` by hand: the examples in §5, a 4001-byte stdin line refused.
- `licence-audit.py atrium-calc`: 0 failing.

## 7. Not yet checked / later

- A frescod run with a screenshot of each mode, light and dark (needs the
  Mac VM or the Ubuntu box; no frescod on Linux cloud hosts).
- Copying an answer needs the clipboard (Tabula); left out so the app asks
  for nothing. Add the clipboard capability and a Copy button if wanted.
- Unit conversion, and bit toggling by clicking a binary digit.

## 8. Review taken in (2026-12-21)

docs/reviews/2026-12-21-calculator-review.md. M1 (values from 1e301 up
made NaN in float steps): each side scaled on its own. L1 overflow says Too
large; L2 underflow says Too small; L3 power size by log2; L4 literal out of
range says why; L5 literals pass the size check; L6 the preview is worked
out once per change, not per frame. Recheck L7: logs and roots of values past a float's range are worked out from each side's top bits and a power of two. Tests: `floats_near_their_limits`.
