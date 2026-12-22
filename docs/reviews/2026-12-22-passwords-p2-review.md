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
