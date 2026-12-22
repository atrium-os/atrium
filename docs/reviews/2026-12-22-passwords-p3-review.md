# Passwords P3a–c review: WorkspaceAsk, arcad WS_ASK, `arca-pass`

Reviewed: `28b1d5f79` (P3a/b: arcad WS_ASK, portcullisd WorkspaceAsk) and
`5fd7d1e5d` (P3c: arca-pass, the stoa quiet check, the Terminal's
PassJob, the script) on `claude/project-thread-afs7tj` (passwords.md
§12.2). Plan review: [P2 review, P3 plan section](2026-12-22-passwords-p2-review.md).

Tests: arcad `workspace_ask` 3/3 pass, and
`scripts/arca-pass-script-test.py` passes 19/19 under a real pty.

The plan findings are in. The relay is generic: portcullisd attests and
arcad decides. The words are canonical or refused, and the store text is
cleaned. The answer is base64 in one OSC per line. Requiring a "quiet"
pty with ECHO off *and* ICANON on is stricter than I asked, and correct:
it rules out readline, zle and libedit. stoad drops a pass request from a
pty that isn't quiet, and the Terminal checks every frame again.

No High.

## Medium

**PW3c-M1. Bind the answer to the process that asked.** This is your
gap (1), and it is real. A quiet pty means *a* line reader with echo off,
and a password prompt is exactly that. If `arca-pass` exits (killed, ^C,
or a script that runs it in the background) and `ssh`, `sudo` or `git`
asks for a password next, the next frame, or a `more` within the 30 s,
goes to that prompt and ssh sends it to the remote server. base64 keeps
it from being run as a command, but the list still leaves the machine.
Fix:
- At request time, the Terminal (or stoad) records the pty's foreground
  process group (`tcgetpgrp` on the master) and, where the platform
  allows, that leader's pid and start time.
- Before *every* frame, including `more`, it checks that the same pgrp
  is still in the foreground and still quiet. If not, it stops, drops the
  rest, and sends nothing more.
- `more` carries a random token from the first answer (the script echoes
  it back), so another program can't ask for the rest.
- In the test script, kill `arca-pass` after the first frame, start
  a quiet reader in its place (`read -s`), and check that it gets no
  further frame.

## Low

**PW3c-L1. First page only.** Gap (2): one press buys one answer. That's
fine. Say so on stderr when more rows exist ("N more; open Passwords to
see all"), so a script doesn't take a partial list as complete. The
`truncated` bit should become a non-zero exit, or `"truncated": true` in
JSON.

**PW3c-L2. show and copy say "not yet".** Gap (3) is fine until P3d.
When P3d opens the window, use the two-Cancels pause from the plan
review, so a script can't keep raising Passwords.
