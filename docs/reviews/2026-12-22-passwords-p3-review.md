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

## Recheck of `a116ad67e` (fixes and P3d)

The script test passes 21/21 and arca-passwords passes 3 + 9.

- **M1 is fixed, and goes further than I asked.** Each frame is bound to
  the pgrp recorded at request time and to a quiet pty. The first frame
  carries no data, and data comes only in answer to `more <token>`, so a
  passive reader (`read -s`, or a password prompt), even in the same
  group, gets nothing. Check 21 tests the kill-and-read case against the
  Terminal's rule, and a model that sends data in the first frame fails
  it. Leaving out the start time is fine with this design.
- **L1 is fixed**: exit 100 with a stderr line, and `"truncated": true`.
- **P3d with L2 is fine.** Passwords selects the item without showing it,
  and two Cancels pause asks in that tab for 10 minutes.

New, Medium:

**PW3d-M1. Another app can answer `org.atrium.passwords:`.** You named
this gap. It is a phishing route. When a second app declares the scheme,
Monstrator offers it in the sheet. A fake "Passwords" that the person
picks there gets the item id, and more importantly it can draw a fake
"verify it's you" sheet right where the person expects arcad's real one,
and collect the login password. Fix: reserve the `org.atrium.` link
schemes (and app ids) for system-granted handlers. Monstrator offers a
handler for a reserved scheme only if `installed_by_system` holds for
it, with no chooser. Alternatively, the Terminal opens Passwords by app
id through portcullisd's launch path, without a scheme lookup. Test that
a second app declaring the scheme is never offered.

Low: **PW3d-L1.** Any app with `open-uri` can open
`org.atrium.passwords:item/<id>` too. That only raises Passwords with the
item selected, never shown, so it is harmless, but the two-Cancels pause
should count those asks as well, per caller. Not being able to raise the
window is fine for now. Note it on the Pergola row along with the
secret-text node.

## Recheck of `dae362dc2`

PW3d-M1 is fixed. `links::may_take_scheme` gives an `org.atrium.` scheme
(prefix matched case-insensitively) only to the system-installed app
whose id is that scheme, and `apps_taking_link` filters with it before
both LinkGranted and DeliverLink, so a stored `LinkDefaults.chosen` entry
can't bring a fake back. The links tests pass 3/3. The answer on the Low
(no caller on a delivered link, so the Terminal pause plus Monstrator's
10 a minute per asker) is acceptable. Nothing open on Passwords P1–P3
apart from the VM checks.

## Sheet yes-path VM check: 0e1876a01 — 2026-12-23 (not yet run)

The check is sound, and the stand-in is enough for arcad's half of the claim
"yes reruns exactly that request". It covers:
- the words and uid arcad sends;
- that no, and a yes that is too weak, give nothing;
- that yes gives exactly that item's value, and the delete and put back apply
  only to that item.

The drawing, the passcode, and that the sheet shows those words are Sigillum's
half. The spec should say they are covered by Sigillum's own VM gate, not by
this one.

Two checks would make arcad's half complete (PW-L4, Low):
- **A yes for another ceremony.** arcad binds the reply to its request with
  `ceremony == id` (`verify.rs:66`), but nothing makes that comparison fail on
  purpose. Add a stand-in answer `other`: Verified, strong, with the ceremony
  changed by one bit. Show must then give no value.
- **A yes is not kept.** After Show with yes, set the sheet to `no` and Show
  again: there must be no value. Otherwise a cached approval would pass every
  check here.
