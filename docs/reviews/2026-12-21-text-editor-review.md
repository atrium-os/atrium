# Review: Text Editor (2026-12-21)

Adversarial review of commit `cb9277d3e` (branch `claude/project-thread-afs7tj`):
`atrium-edit/`, `docs/spec/text-editor.md`, and the shared find code in
`pergola/src/code/buffer.rs` (Artifex uses it too). Checked against
AGENTS.md's "Review checklist for new code", least privilege, hostile
input, the at-rest rule, CLI parity and licensing.

What was run: `cargo test` in `atrium-edit/` (6 + 12 pass), the `pergola`
lib (283 pass), `licence-audit.py atrium-edit` (0 failing), and two
throwaway Pergola probes (not committed): one timing a 15 MB document
with a 100,000-match Replace All, and one for case folding.

## Verdict

No High. The capabilities are right for an editor (window, clipboard with
a press, the picker, no network or workers). Files come only as
descriptors. Reading is bounded and refuses NUL and non-UTF-8 instead of
mangling them. Nothing is stored but the person's own files, and Replace
All has both bounds. The four Medium findings are about saving safely and
about doing whole-document work on every tick.

## Medium

### M1. A failed in-place save leaves the file half old, half new

`write_over` is `write_all_at(bytes, 0)`, then `set_len`, then `fsync`.
The spec (§7) already notes that a crash can tear the file. A more common
case is a write error partway through, such as running out of space, a
quota, or an I/O error on a stick. The first part of the file is already
overwritten when the error comes back, so the person sees "Couldn't save"
with the document still marked changed, and a file on disk that is
neither the old nor the new text. On Tessera, every overwrite allocates
new blocks (copy-on-write), so running out of space can happen even when
the new text is shorter.

Fix, in order of preference:
1. Use the atomic replace path that already exists. `atrium_open::Opened`
   has `commit` ("opaque Scrinium authority for replacing this
   workbook"), which portcullisd honours for Sheets
   (`portcullisd/src/main.rs`, the `WorkbookOwner` / `receive_workbook_commit`
   path). Generalise it into a primitive for any `edit` type, where the
   app hands over a new content descriptor and Scrinium renames it into
   place. That gives every editor an atomic save, and it fits the
   AGENTS.md rule about building a generic primitive, not app-specific
   code.
2. Until then, reserve the space before overwriting (`posix_fallocate`
   to the new length, then write), so the common out-of-space failure
   comes before any byte changes. Keep the in-memory text marked changed
   on any error (it already is).

### M2. Every tick clones each document's whole buffer and undo history

`Doc::is_dirty` is `self.buffer.get_cloned().is_dirty()`. `Run::settle`
calls it for every open document on every loop turn (16 ms), and
`refresh` calls it again. `CodeBuffer` clones its `undo`/`redo` stacks of
`Change { parts: Vec<(Range, String)>, removed: Vec<String>, … }` along
with the rope. Measured: after one 100,000-match Replace All in a 15 MB
document, one clone takes 7 ms (release). So one such document costs about
14 ms of every 16 ms tick, and several of them saturate a core. The same
pattern is in `Doc::text`, `Doc::bytes` and `Doc::edit`, but those run
only on actions. Fix: read through a borrow
(`buffer.with(|b| b.is_dirty())`, or Pergola's equivalent) or keep the
dirty flags on `Docs` and update them on change. Add a test that counts
clones or times `settle` after a large Replace All.

### M3. One character makes case-insensitive find case-sensitive for the whole document

`folded()` lowercases only when every character in the haystack keeps its
byte length. Otherwise it searches case-sensitively, for the whole
document, without saying so. Probe: in `"Hello world, İstanbul"` or
`"Hello world, ẞ"`, a case-insensitive search for "hello" finds nothing
(`find_up_to`, `find_from` and `find_before` all agree). Any Turkish text
(İ) or German text with capital ẞ hits this. So do the Kelvin sign and
the Ångström sign, both common in pasted scientific text. Fix: fold per
character. A character whose lowercase is one character of the same byte
length is replaced by it, and any other is kept as it is. Offsets still
line up, and only those rare characters stay case-sensitive. The same
helper should replace `find_from`'s whole-string length check, which is
looser: equal total length doesn't mean equal per-character lengths. Both
are in Pergola, so Artifex gets the fix too.

### M4. Picker descriptors can be matched to the wrong request

`Embeds::take_fd` pops a FIFO queue that `poll` fills on every
`MessageFd`. The loop in `bin/atrium-edit.rs` takes a descriptor only in
the branch for the current picker. A `MessageFd` that arrives while
`picking` is `None` (`continue` before `take_fd`), or that comes from
another embed (`_ => {}`), leaves its descriptor queued. The next real
answer then pops that old one. For Save As, that means writing the
document over a file the person didn't choose. It needs the picker to
send something late or unexpected, but the cost is a file overwritten.
Fix: on every `MessageFd`, take the descriptor first, then drop it unless
it matches the open request (embed id and kind). Add a test that queues
a stray `MessageFd` before a real answer.

## Low

- **L1. A raced save can still close the document.** `saved()` closes the
  document whenever the ask was `CloseDoc(id)`, even when the
  written-bytes check left it changed. Close only if `!d.is_dirty()`.
  (Save is synchronous and the picker covers the window, so this is hard
  to reach today.)
- **L2. A file with mixed line ends changes on its first save.** If most
  lines are CRLF, the lone LF lines are written back as CRLF, even with
  no edit. That goes against §2's "a save can never quietly change a
  file". Either keep the edit-free bytes (don't write when not dirty) and
  say "mixed line ends" in the status bar, or ask.
- **L3. Two editors on one file: the last write wins without a word.**
  Note the size and mtime from `fstat` at load, and before an in-place
  save say "changed elsewhere since it was opened" if they differ.
- **L4. Names can carry bidi controls.** `clean_name` drops `is_control()`
  characters (Cc) but not format characters (Cf) such as U+202E
  RIGHT-TO-LEFT OVERRIDE, so a tab can show `evil‮txt.exe` reversed.
  Drop the bidi controls (U+202A–202E, U+2066–2069) too. Image's
  `clean_words` has the same gap.
- **L5. Open asks for write access.** The Open picker sets `write: true`,
  so every file opened that way comes writable, even one opened only to
  read. This is defensible for an editor; if it's kept, say so in the
  spec's least-capability row. Otherwise open read-only and do Save As
  (or ask the picker for write access at the first Save).
- **L6. Sizes are counted before CRLF.** Replace All's 16 MiB check (and
  the typing case in §7) counts the `\n` text, so a CRLF file can come out
  larger than `MAX_FILE` on disk and then refuse to open here. Count
  `bytes_of`'s length, or the number of newlines added, when the document
  is CRLF.
- **L7. Many files opened at once from Files are read in full before the
  16-document limit applies.** The opener thread reads each one (up to
  16 MiB) into an unbounded channel. Opens are the person's own actions,
  so this is not a hostile path, but 30 large files at once can pass
  the 512M limit. Check the count before reading, or bound the channel.
- **L8. The save runs on the window thread.** `write_over` with `fsync` on
  16 MiB can stall drawing for a moment on slow media. Move it to a
  thread when M1's replace path is built.

## Pergola's shared find (`buffer.rs`)

`find_up_to` is one pass (`match_indices` with an incremental character
count). It gives the same non-overlapping matches as the old `find_all`,
and the bound is enforced before the push. `find_before` slices to the
character offset and finds the last match. Both refuse an empty needle.
Measured: 100,000 matches in 15 MB in 115 ms. The only issue is M3's
folding, which this commit introduced in `folded()` and which was looser
before in `find_from`. Artifex's behaviour is otherwise unchanged.

## Checked and fine

- Manifest: least privilege for an editor; `[[opens]] mode = "edit"`
  gets a read-write descriptor only where portcullisd allows it (D8), and
  a `write = false` open goes to Save As.
- Reading: `pread` from 0 up to `MAX_FILE + 1`; too large, NUL and
  non-UTF-8 are all refused with words; the BOM is kept.
- Save race: `saved()` marks the document saved only when its bytes equal
  what was written (a window test covers it).
- Bounds (§3): documents, find/replace text, names, Replace All matches
  (checked before any change) and its result size.
- At rest: nothing but the person's files; no recent list, no autosave.
- Look: `HeaderBar` with capsule tabs, `StatusBar`, `CommandPalette`,
  no accent button.
- CLI parity: `--info` and opening files in a workspace. Editing from
  scripts is left to `sed` and `ed`, which is reasonable.
- Licensing: no new third-party crates; the audit passes.

## Recheck (2efe9477b, 2026-12-21)

Run: `atrium-edit` (6 + 19), `pergola` lib (285), `atrium-image` (15 + 7):
all pass.

- M1: `posix_fallocate` before the overwrite, so running out of space fails
  before any byte changes (`EINVAL`/`EOPNOTSUPP` pass through). An I/O
  error mid-write can still tear the file, and the spec says so. The
  atomic replace stays the next step (§7). Accepted for now.
- M2 fixed: `Mutable::read` / `update` (borrow, then mark dirty), used by
  `is_dirty`, `text` and `edit`.
- M3 fixed: `fold()` per character, shared by `find_from`, `find_up_to` and
  `find_before`. Pergola's old test that encoded the bug is corrected.
- M4 fixed: every `MessageFd`'s descriptor is taken as it arrives. A
  stray, foreign or second one is closed, and `Picking::Spent` marks an
  answered request. Read by hand; it has no headless test.
- L1 to L4, L6, L7 fixed: close only when saved, mixed line ends said,
  a changed-elsewhere check by stamp with Save Anyway, bidi controls
  dropped (`atrium_chrome::is_bidi_control`, Image too), sizes counted
  with CRLF, and Files opens read only when there is room (`sync_channel(1)`).
  L5 is kept and stated in the spec. L8 waits for the atomic replace.

Nothing else is open except the frescod run and the atomic replace
primitive.
