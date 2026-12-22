# Text Editor (`atrium-edit`, `org.atrium.edit`)

> **Status.** Built 2026-12-21 on branch `claude/project-thread-afs7tj`, host
> tests pass; not yet run on frescod. Item 2 of the everyday-apps list
> (image-viewer.md §8).

## 1. What it is

A plain-text and Markdown editor, lighter than Artifex: no projects, no
language servers, no build. Tabs of documents, find and replace, undo, and
the counts people look for. The window is `atrium-edit`; `atrium-edit
--info FILE…` is the command (§5).

| Rule | How |
|---|---|
| Least capability | `atrium.toml`: a window, `network = "none"`, `clipboard = true` (Tabula, each paste a press), `embeds = ["picker"]`, no workers, 512M. |
| Files | Only as descriptors: from Files over the document channel (`[[opens]] types = ["text/plain", "text/markdown"] mode = "edit"`), or from the system picker for Open and Save As. The app never names a path. Open asks the picker for a writable file, as an editor's Open means "to edit"; a file the place won't give for writing comes read-only and saves through Save As. |
| Untrusted input | A file's bytes. The only parsing is UTF-8 validation in safe Rust, after a size check (§2). No worker: there is nothing to parse that a jail would protect. |
| Data at rest | Only the person's own files, written where they chose. No recent list, no autosave copy. |
| Look | `atrium-chrome` `HeaderBar` (AppMark `NOTE_PENCIL`, documents as capsule tabs with "•" when changed, quick actions New / Open / Save), `StatusBar`, `CommandPalette`. No accent button: Save is the header's save action, the ask band uses secondary / destructive / ghost. |
| CLI parity | Reading is `atrium-edit --info`. Editing text from a script is what `sed`, `ed` and the shell already do; the window adds no state a script would need. |
| Defaults | Not changed: `text/plain` stays with Write until a VM run passes and Shankar chooses. Text Editor is offered under Open With. |

## 2. Reading and writing a file

- Read with `pread` from offset 0 (a descriptor from Files may already be
  read past the start), at most `MAX_FILE` = 16 MiB. A larger file is
  refused, not cut.
- Refused with words in the status bar: a NUL byte ("it isn't text"), or
  bytes that aren't UTF-8 ("it isn't UTF-8 text (byte N)"). Nothing is shown
  as replacement characters, so a save can never quietly change a file.
- Kept for the save: a UTF-8 byte order mark, and the line ending. A file
  whose lines mostly end in CRLF is edited as `\n` and written back as CRLF;
  the status bar says which.
- Save first reserves the new length (`posix_fallocate`; a filesystem that
  can't is not an error), so running out of space fails before any byte
  changes. Then it writes the bytes over the descriptor from offset 0, sets
  the length and `fsync`s. A save is in place, not a rename, because the
  app holds a descriptor and not a directory: an I/O error or a crash
  mid-write can still leave the file half written (§7).
- A file with mixed line ends says so in the status bar ("Mixed line ends,
  saved as CRLF"), and Save on a document with no changes writes nothing,
  so opening and saving never rewrites a file's line ends unasked.
- At open and after each save the file's size and change time are noted.
  If they differ at the next Save, the ask band says "X was changed
  elsewhere since it was opened here." with Save Anyway / Cancel.
- A save that raced an edit (the person typed while it was written) leaves
  the document marked changed: it is marked saved only if its bytes still
  equal what was written.
- A document opened from a read-only place, or new, saves through the
  picker (Save As). A picker answer that can't be written is said, not
  dropped.

## 3. Bounds

| What | Bound | On reaching it |
|---|---|---|
| File size | 16 MiB | refused with words |
| Files from Files waiting to be read | 1 | the channel waits; a file is read only if another document has room |
| Documents open | 16 | "16 documents are open already" |
| Find / replace text | 1024 bytes | cut at a character boundary |
| A file's name in a tab | 255 bytes, control characters dropped | cut |
| Matches for Replace All | 100,000 | nothing replaced, said |
| Replace All's result | 16 MiB as written, CRLF and BOM counted | nothing replaced, said |

Find goes over the rope in one pass (Pergola `CodeBuffer::find_up_to`,
`find_before`); the earlier `find_all` copied the text once per match, so a
document with many matches cost its size times their number. Artifex shares
the fix.

## 4. The window

- Header: the AppMark, the documents as capsule tabs, New / Open / Save,
  and the palette button.
- Under it, when needed, one ask band: "X has changes that aren't saved."
  with Save / Don't Save / Cancel, or for closing the window "N documents
  have changes…" with Close Anyway / Cancel.
- The find bar (Ctrl+F or Ctrl+H): Find and Replace fields, Previous, Next,
  Replace, All, and Aa (match case; off by default). The selection, if it is
  on one line, fills Find. Find Previous and Next wrap.
- Names shown in tabs drop control and bidi characters
  (`atrium_chrome::is_bidi_control`), so a name can't read reversed.
- The text: Pergola `CodeGrid` with line numbers (toggled from the palette)
  and Ctrl+= / Ctrl+- for size, 9 to 36 px. The grid is keyed by the
  document, so an opened document or a tab switched to takes the keys.
- Status bar: "Ln, Col · words, characters · Markdown or Plain text · UTF-8
  · LF or CRLF", and on the right the last thing that happened.
- Keys: Ctrl+N, O, S, Shift+S, W, F, H, G, Shift+G, F3, Ctrl+Tab,
  Ctrl+Shift+Tab, Esc (closes the ask, then the find bar), Ctrl+Z,
  Ctrl+Shift+Z. Ctrl+Shift+P opens the palette.
- Closing the window: Pergola can't refuse a close, so the first close with
  changed documents shows the ask; a second close means it and quits.

## 5. The command

```
atrium-edit FILE…             # open these (a workspace run); written in place when they open for writing
atrium-edit --info FILE…      # no window: lines, words, characters, line ends
```

`--info` exits 1 if a file isn't text, with the same words the window uses.

## 6. Tests

- `src/lib.rs`: 6 unit tests (BOM, CRLF majority, NUL and non-UTF-8
  refused, names, counts, the document list and its limit).
- `tests/window.rs`: 19 headless window tests (§9 lists the ones the review added): open, type, save in place
  with CRLF kept; a save racing an edit stays changed; a new document saves
  through the picker and then in place; binary and Latin-1 files refused
  with words; find, replace, replace all and its undo, match case; find
  previous wraps; Replace All's two bounds; the close-document ask (Cancel,
  Save then close, Don't Save); a failed save keeps the document; the
  close-window ask; tabs, Markdown in the status bar and the 16-document
  limit; Open asks for the picker.
- Pergola: `find_up_to_is_one_pass_and_bounded`.

## 7. Not yet checked / later

- A frescod run: the window, typing, the picker for Open and Save As, a
  document from Files written in place.
- Save is in place. The fix is a generic atomic replace: the Sheets path
  (`atrium_open::Opened.commit`, portcullisd's `WorkbookOwner` /
  `receive_workbook_commit`) made a primitive for any `edit` type, where the
  app hands a new content descriptor and Scrinium renames it into place.
  Until then an I/O error or crash mid-save can leave a torn file. When
  that lands, the write and `fsync` move off the window thread too (L8).
- Pergola's `CodeGrid` itself clones the buffer on each render and key; on
  a very large document with a long undo history that is a few ms a key.
  `Mutable::read`/`update` (new here) are the fix there, for Artifex too.
- Typing and paste can take a document past 16 MiB; it still saves, but
  won't open again here. A bound on edits is later.
- Markdown is edited as text; a preview pane is later.
- A Fabrica recipe.

## 9. Review taken in (2026-12-21)

Review: [docs/reviews/2026-12-21-text-editor-review.md](../reviews/2026-12-21-text-editor-review.md)
(on the reviewer's branch). No High.

| Finding | What changed |
|---|---|
| M1 torn file on a failed save | space reserved with `posix_fallocate` before any write; the atomic replace primitive is §7's next step |
| M2 a buffer clone per document per frame | Pergola `Mutable::read`/`update` borrow instead of cloning; `Doc::is_dirty`, `text`, `edit` and the status bar use them, and the counts are cached per buffer version. Test `a_frame_doesnt_copy_a_large_document`: 200 frames took 25 s before, well under 0.2 s now |
| M3 one İ made find case-sensitive | Pergola folds per character (`fold`); only a character whose lowercase changes length stays as it is; `find_from` uses the same helper. Tests in Pergola and `case_insensitive_find_survives_a_dotted_capital_i` (fail before) |
| M4 picker descriptors matched to the wrong request | every `MessageFd`'s descriptor is taken as it comes; one with no request open, from another embed, or a second for the same request is closed |
| L1 close after a raced save | closes only if the document is no longer changed (test) |
| L2 mixed line ends rewritten | said in the status bar; Save with no changes writes nothing (test) |
| L3 changed elsewhere | size and change time checked before an in-place save; ask band (test) |
| L4 bidi controls in names | `atrium_chrome::is_bidi_control`, used by Text Editor's and Image's names (tests) |
| L5 Open asks for write | kept, and said in §1 |
| L6 CRLF growth uncounted | `saved_len` counts CRLF and BOM for Replace All's bound (test fails before) |
| L7 every file read before the limit | the channel holds one file, unread; it is read only if there is room |
| L8 fsync on the window thread | moves with the atomic replace (§7) |
