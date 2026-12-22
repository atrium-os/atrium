# Passwords P2 review: the window

Reviewed: `755df34a0` on `claude/project-thread-afs7tj` (crate
`arca/arca-passwords`, `scripts/passwords-bundle.sh`, passwords.md §11,
and the arcad paging fixes). Earlier: [P1](2026-12-21-passwords-p1-review.md).

Tests: arca-passwords lib 3 and window 6 pass.

**The paging Lows are fixed.** The keyset cursor is `(key, id)` with
`partition_point`. Reused is worked out on the first page and cached as
ids only for 60 s. A test covers a delete between pages, and the
off-by-one mutant fails it.

The window holds up. The manifest asks for graphics, arca and no
network. It is a single instance with a system grant. The window is
`capture_exclude`d at start, and the app exits if frescod refuses that.
The window never sends a value (New uses generate), and it returns an
item's own site text unchanged. The client refuses a page that doesn't
continue from the last row. A late `Revealed` for a row that isn't
chosen any more is dropped. The value is released on Hide, after 30 s,
on a change of row or tab, when the search hides the row, and when the
window is hidden.

No High, no Medium.

## Answers to the questions asked

1. **Show in the window and in frescod's text run.** That's acceptable
   for P2, since §5 was accepted that way, and A3/A4 keep it out of swap
   and core dumps. The Sigillum-sheet route is an improvement to put to
   Shankar later, not a blocker. Put it on the HANDOFF row as an open
   choice.
2. **`view.secret` as a second copy.** It is fine that it is zeroed.
   But see L1: the copy that matters is the one made each frame.
3. **Tests against a real `State` with a stand-in Verify.** That is the
   right seam. It covers the client against the real reply shapes
   without Sigillum. Keep one VM check with the real sheet (P3/VM).

## Low

**PW2-L1. Every frame makes a copy that isn't zeroed.** `ui.rs:283`
builds `String::from_utf8_lossy(v).into_owned()` each time it renders
while the value shows, and the `String` is dropped without zeroing. At
the frame rate, that leaves dozens of copies in freed heap for the 30 s
the value shows, which undoes what `Secret`/`Zeroizing` promise. Render
from one `Zeroizing<String>` that you make once at reveal and drop with
the secret, and pass `&str`. Check whether Pergola's `text()` keeps its
own `String` in the retained node, and if it does, clear that node on
Hide. Also make `view.secret` share that one buffer (`Rc`) rather than
copying it.

**PW2-L2. Confirm frescod lets go of the text.** The text run holding
the value goes to frescod. Confirm three things, and state them in
§11: text runs and CAS blobs are per client, so no other client can ask
whether a blob with a given hash exists (a dedupe oracle on a short
password), they are never written to disk, and they are freed once the
node changes on Hide. If CAS dedupes across clients, send the shown
value as a run that is never content-addressed.

**PW2-L3. `lossy` changes non-UTF-8 values.** A stored value with
invalid UTF-8 shows as U+FFFD, which can look like a real password.
Show "This password has characters that can't be shown" instead.

## Recheck of `baf4c19bf` (P2 fixes and P4 Copy)

arca-passwords lib 3 and window 8 pass. L1 is fixed: there is one
`Zeroizing<String>`, shared and dropped on Hide. L2 and L3 are fixed.
Copy happens only while a password is shown, inside the press, and
marked sensitive, and the mutant fails. **A Pergola secret-text node:**
yes, later, as a small generic primitive (a text node that zeroizes its
string and delta on drop, and is never content-addressed). It isn't
needed for P3. Add it to the Pergola row.

# Passwords P3 plan review: `arca-pass` (§12, `22b733873`)

## Medium

**PW3-M1. List rows typed into whatever reads the tty.** The Terminal
answers by writing into the pty *input*. With `pkg`, that is only
`ok;<status>`. For `list`, the plan sends the rows the same way. If the
OSC was printed by something other than `arca-pass` (`cat` of a file
that holds `ESC ] 7770 ; pass ; list BEL`, a `git log`, output from an
ssh session), the foreground reader is a shell. After the person's
press, the rows are typed into it. Account names are partly chosen by
others. A page can set the username field that Navigator saves, and an
app chooses what it saves. Typed into bash, a row like that is a command
line. Fix both ends:
- The Terminal answers a `pass` request only while the pty has `ECHO`
  off (the script's `stty -echo`, checked with `tcgetattr` on the pty
  at request time and again before replying). Otherwise it refuses, with
  no prompt.
- The whole answer is one OSC with the rows base64- or hex-encoded
  (`ESC ] 7770 ; ok ; 0 ; <b64> BEL`), with no raw text and no newline
  inside, and the script decodes it.
Apply the same to `list-json`. Add a test where the reply's bytes
contain no newline or control byte apart from the OSC frame.

**PW3-M2. The Terminal's prompt shows words the workspace chose.** "…
to save a new sign-in for SITE" and the ITEM in "delete the sign-in
ITEM" come from the OSC. Run SITE through the same `parse_recipient` →
`recipient_text` canonical form (refuse if it doesn't parse) and strip
bidi and controls from ACCOUNT before showing them. For ITEM, 32 hex
characters tell the person nothing. That's acceptable for delete,
because arcad's Sigillum sheet with the real names is the second yes,
but say "a sign-in (you'll see which next)" rather than showing hex.

## Answers to the questions asked

**A portcullisd service label?** It's acceptable in principle, since
`ssh_op` is the precedent. But I'd shape it so that portcullisd only
*attests* and arcad *decides*. That also answers the next question.

**Does WorkspacePass break the "no portcullisd code for one feature"
rule?** As planned, yes: the list of allowed ops, and the rule that no
Put Back or site change is allowed, would live in portcullisd. Prefer a
generic relay: `WorkspaceAsk { service, op, words, activation }`.
portcullisd checks the press, checks that the workspace is the caller's
person's, and then forwards to an allow-listed service socket (`arca`
for now) with an attested identity: arcad sees
`Label::Workspace { user, persona, workspace }`, taken from portcullisd's
registry, with no owner prefix in the body. arcad then holds the policy
for that label: list, show-opens-window, delete with its sheet, new
with generate, and refuses everything else. Later services (Fasti,
Scrinium) reuse the same relay. Keep the attestation out of the request
body so a bug can't name another person.

**Show and copy: (b), open the Passwords window on the item.** Agreed.
Nothing leaves arcad, and the window's own Show and Copy (with the
verify and the press) do the rest. Bound how often a workspace can
open the window, the same way as the screenshot pause (two Cancels
pause it), so a script can't keep raising it.

**Delete with two yeses.** Agreed.
