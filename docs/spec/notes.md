# Notes (`atrium-notes`, `org.atrium.notes`)

> **Status.** Accepted 2026-12-22 (§8: private store, `notes` only in
> Notes' own console, locked notes later); reviewed (§9); N1 storage, N2
> the window (§9b) and N3 Export/Import and the `notes` command (§9c)
> built, not yet on frescod or in a VM.
> Item 7 of the everyday-apps list (image-viewer.md §8).

## 1. What it is

Quick notes that keep themselves: a list of notes on the left, the note on
the right, typed straight in with nothing to save. Search across all of
them, pin a few to the top, checklists, and Recently deleted for 30 days.
Plain Markdown underneath, so a note can always leave as a file.

It is not Write (documents you name, format and print) and not Text Editor
(files from Files). Notes owns its notes, like Passwords owns sign-ins.

## 2. The Atrium way

| Rule | How |
|---|---|
| Least capability | `atrium.toml`: `graphics = "fresco"`, `clipboard = true` (Tabula, a press each), `embeds = ["picker"]` (Export and Import only), `network = "none"`, no workers, 384M. No `home-files`, no `open-uri`. |
| Data at rest | The notes live in the app's own data (`$HOME/notes/` in its jail): that persona's app overlay, in the persona's key group (AGENTS.md at-rest rule). Each persona's Notes is its own instance with its own notes. portcullisd already refuses a launch on storage that isn't sealed unless the machine opted out; Notes reads `ATRIUM_APP_DATA` and, on `plain`, shows "Notes on this device are not encrypted" in the status bar. |
| Untrusted input | Only files the person imports through the picker: size-checked, UTF-8 checked in safe Rust, refused with words otherwise (as Text Editor, text-editor.md §2). Notes it wrote itself are read with the same checks, since a crash or a full disk can leave anything. No worker: there is no format to parse beyond UTF-8. |
| Look | `atrium-chrome`: `AppMark` (Phosphor "note", added to Pergola's verified icons in N2; Text Editor has `NOTE_PENCIL`), `HeaderBar` with New as the one `accent_fill` action, search in the header, `StatusBar` ("N notes · saved"), `CommandPalette`. The list uses the standard sidebar rows; Recently deleted is a capsule tab beside Notes. |
| CLI parity | §6. |

## 3. Storage

- One file per note: `$HOME/notes/<id>.md`, `id` 32 hex from `getrandom`.
  The note's text is the file, as typed (UTF-8, `\n`). The title shown is
  its first non-empty line, Markdown marks stripped, cut at 80 characters.
- Metadata beside it in one file, `$HOME/notes/index` (a small
  length-prefixed binary list: id, created, changed, pinned; versioned,
  bounded, refused whole when malformed and rebuilt from the notes' files
  with their mtimes, so a bad index loses only pins).
- Every write is atomic: a fresh `O_EXCL` temporary in the same directory,
  `write`, `fsync`, `rename`, `fsync` of the directory. Notes owns the
  directory, so unlike Text Editor it can rename (no torn notes).
- Saving is automatic: 1 s after the last key (a note over 64 KiB at most
  every 10 s while typing), on switching note, on hiding the window and on
  close, on a worker thread so typing never waits on `fsync`. Nothing is
  ever asked "save?".
- Recently deleted: Delete moves the file to `$HOME/notes/deleted/<id>.md`,
  records when, and sets the file's time to then (so a rebuilt index keeps
  it); Put Back moves it back; entries older than 30 days are removed from
  Notes at start and once an hour. Empty Recently deleted removes all,
  after an ask band. When Recently deleted is full, Delete asks first
  ("Recently deleted is full: its oldest note will be removed").
- **Removed is not erased** (review M1): Tessera keeps snapshots of the
  app's data (three, for 7 days) and shared blobs until they are
  collected, so a note removed from Notes, and every autosaved version of
  it, can stay on the disk that long, sealed in the persona's key group.
  Erasure on demand comes with locked notes (§7): their key in Arca, and
  removing the key is the erasure.
- **One writer** (review M2): the store holds `flock` on
  `$HOME/notes/.lock` while it is open. A second Notes (a restart racing
  the old one, or the `notes` command in Notes' console, §6) opens it
  read-only and says so.
- Only regular `<32 hex>.md` files are read, opened with `O_NOFOLLOW`;
  stale temporaries are removed by the writer at start.
- Bounds: 4096 notes (and 4096 in Recently deleted), 1 MiB a note, 64 MiB
  in all. At a bound: "Notes is full: delete some notes first" and nothing
  is lost (typing past 1 MiB in a note is refused with words, as a paste
  is). Files over the bounds or not UTF-8 found at start are listed as
  "Can't be opened" with Export (bytes as they are) and Delete, never
  dropped.

## 4. The window

- Header: AppMark, the capsule tabs Notes / Recently deleted, the search
  field, New (accent), and the palette button.
- Left, the list: pinned notes first, then by last change; each row is the
  title and a line of "when · first words". Search filters by title and
  text (Text Editor's per-character case folding, one pass over each note, as its
  find), and the matches are marked in the note.
- Right, the note: Pergola `CodeGrid` without line numbers, wrapped, with
  Markdown shown as typed (headings larger is later, §7). Ctrl+L turns the
  line into a checklist item (`- [ ] `) and back; Ctrl+Enter ticks it.
- Keys: Ctrl+N new, Ctrl+F search, Ctrl+Up/Down previous/next note,
  Ctrl+Shift+P palette, Delete (in the list) to Recently deleted, Ctrl+Z,
  Ctrl+Shift+Z. Palette: Pin, Export…, Import…, Copy as Markdown, Empty
  Recently deleted.
- Status bar: "N notes · Saved" or "Saving…", words and characters of the
  open note, and the at-rest line when storage is plain.
- Export: the picker's Save (one note, `title.md`); Import: the picker's
  Open for one or more `.md`/`.txt` files, each a new note.

## 5. Bounds on what comes in

| What | Bound | On reaching it |
|---|---|---|
| Import a file | 1 MiB, UTF-8, no NUL | refused with words |
| Files imported at once | 64 | the rest refused, said |
| Search text | 256 bytes | cut at a character boundary |
| A note's text | 1 MiB | the edit refused, said |
| Notes, deleted notes | 4096 each | "Notes is full" |
| All notes | 64 MiB | "Notes is full" |

## 6. The command

The notes are in Notes' own jail, so a command in a workspace can't read
them, and should not without the person's say: a workspace runs code the
person didn't write (the review premise, cd4703842). Three ways, §8 Q2:

- **(a) The `notes` command in Notes' own console (recommended, from the
  review).** The bundle carries `bin/notes`: `list`, `show ID`, `new
  TEXT|-`, `export ID`, `import FILE`, `delete ID`, `restore ID`, on the
  same store with the same lock and bounds. It runs where the window runs,
  in Notes' jail, through the Terminal's console for Notes (H5), so it
  adds no new trust: a workspace still reaches nothing. Notes is therefore
  not system-granted (it holds only the person's own data).
- (b) `notes` in a workspace, press-gated like `arca-pass`
  (passwords.md §12): the generic `WorkspaceAsk` relay, with Notes as a
  service. Needs Notes to serve a socket while it runs, or a small
  `notesd`; more surface for a modest gain.
- (c) Keep notes as Markdown files in a Notes folder in the person's
  home (Files' places), where any tool reaches them. Gives up the
  per-app privacy: every app with `home-files` and every workspace the
  person gives the folder sees every note.

## 7. Later

- Rendered Markdown (headings, bold, links shown, checkboxes clickable).
- Pictures in notes (pasted or dropped, kept beside the note, decoded by
  `org.atrium.image-decode`).
- Locked notes, sealed with a key in Arca and opened with Sigillum's sheet.
- Folders or tags; share sheet; print through Prelum.
- Sync between devices (needs a network capability and a service; not in
  this app).

## 8. Questions for Shankar

Answered 2026-12-22: Q1 and Q2 as recommended (option (a) of §6: the
private store, and `notes` only in Notes' own console); Q3 later.

1. **Where notes live.** Notes' own private store, one Markdown file per
   note, with Export/Import (recommended), or a Notes folder in your home
   folder (§6 c).
2. **The command.** `notes` in Notes' own console only (recommended), or
   also in workspaces, press-gated like `arca-pass` (§6 b).
3. **Locked notes** (sealed in Arca): later (recommended), or in the
   first build.

## 9. Design review taken in (2026-12-22)

Review: docs/reviews/2026-12-22-notes-design-review.md (no High). M1
retention said (§3), M2 the lock (§3, built in N1), the Lows in §3 and
§4 (link-free scan, deletion time on the file, ask when Recently deleted
is full, saving on a worker, bidi out of titles, Text Editor's folding for
search), and §6 (a) as the console command.

N1 built: `atrium-notes/src/store.rs`, 7 host tests in `tests/store.rs`
(a torn temporary and a bad index lose only pins; unreadable files and
links; Recently deleted's time survives a rebuild; bounds; the lock).

### 9.1 N1 review taken in (2026-12-22)

N1 review (no High or Medium): L1 delete puts the time on the file and
syncs it before the move, then syncs both folders, so a lost index never
erases a note as 30 days old; L2 the scan stops at 2 × 4096 notes and
64 MiB read, notes open with `O_NONBLOCK` and are checked as regular files
after opening (a FIFO can't hang the start); L3 "full" says to empty
Recently deleted too. Tests: `a_lost_index_still_finds_it_deleted_now`,
`a_fifo_in_place_of_a_note_does_not_hang_the_start`. The order itself (time
before move) can't be shown by a host test, which can't stop between the
two.

## 9a. Build order

N1 storage (`src/store.rs`: atomic write, index, bounds, Recently deleted,
rebuild; host tests with a temp dir, including a torn temporary and a
malformed index). N2 the window (headless window tests: type, autosave,
search, pin, delete and put back, checklist keys, bounds said). N3 Export
and Import through the picker, `--check`, a bundle script, the HANDOFF row.

## 9b. N2 as built (2026-12-22)

`src/ui.rs` (`NotesView`, `Run`) and `src/bin/atrium-notes.rs`, manifest
`atrium.toml` (graphics, clipboard, no network, 384M).

- `Run` holds the store behind a mutex and the notes' texts for search
  (bounded by the store's 64 MiB). Typing goes into a `pergola::code`
  `CodeBuffer`; `tick` saves 1 s after the last key, and a note over 64 KiB
  at most every 10 s while typed. A save is an `Effect::Save {id, text,
  version}` run on the binary's worker thread in order; its answer
  `Msg::Saved` marks the buffer saved only if it is still that version. A
  failed save keeps the words in the window and says why; the next change
  asks again. Switching notes, deleting, a new note, a tab change and
  closing save the open note at once (close waits for the worker).
- Search: `pergola::code::fold` (Text Editor's per-character folding, now
  public) over titles and texts, at most 256 bytes.
- Recently deleted is the second capsule tab; its notes aren't typed in
  (Put Back first). Delete when Recently deleted is full asks in a band;
  Empty asks in a band.
- Keys: Ctrl+N new, Ctrl+L checklist item on/off, Ctrl+Enter tick,
  Ctrl+1/2 tabs, Ctrl+Up/Down step; Delete and Escape when no note has the
  keys. Command palette has every action.
- A second Notes (the lock held elsewhere) shows the notes read-only and
  says so; plain app data adds "Notes on this device are not encrypted".
- AppMark uses `NOTE_PENCIL` (as Text Editor); a Phosphor "note" glyph
  isn't in Pergola's verified set yet.
- `tests/window.rs`, 6 headless tests: autosave after the pause and not
  before, switching saves first, folded search inside notes, pin / delete
  / put back / Empty with Cancel, checklist keys keep the caret, a refused
  save keeps the words, a second Notes only reads. Positive control:
  without the save on switching, the switching test fails.

### 9b.1 N2 review taken in (2026-12-22)

M1: search no longer refolds every note on each edit. `Run` keeps each
note's folded text (at most 64 MiB more) and the set of notes that match;
a changed note is refolded alone (`set_text`), and every note is filtered
again only when the search changes. Test
`searching_while_typing_stays_quick_over_many_notes` (100 edits with a
search over about 16 MiB of notes, under 2 s in a debug build); the old
code ran for more than 10 minutes on it. L1: a refused save waits 5 s,
then 10, doubling to a minute, before trying again unless the note is
edited (`a_refused_save_waits_before_trying_again`, which fails without
the wait). L2: `edit_line` slices with `get` and gives up on a bad range.
A second Notes says "read-only, may be out of date". The list shows a
note's title as typed, not as last saved.

## 9c. N3 as built (2026-12-22)

- Export and Import (palette, `pick.rs`): the system picker, as in Text
  Editor; each descriptor is paired only with its own answer. Export
  writes the note as it is in the window (saved or not), named from its
  title with no `/`, `\`, `:`, controls or bidi, at most 60 characters,
  `.md`. Import reads a regular file only, at most 1 MiB, UTF-8 without
  NUL, as a new note. Both run on the worker. File names are shown with
  their control characters visible.
- `notes` (`src/cli.rs`, `src/bin/notes.rs`): `list [--deleted]`, `show`,
  `new TEXT…|-`, `import FILE…`, `export`, `delete`, `restore`; ids by a
  unique start of at least 4 hex digits. Same store, lock and bounds as
  the window. To a terminal, a note's control and bidi characters are
  shown, never sent (a note can't drive the terminal or ask it for
  anything); to a file or pipe, the text as is.
- portcullisd: an app console's `PATH` is the toolbox, then the app's own
  `/bin` (homes.md §4), so `notes` runs by name. Generic: any app's
  bundle commands, as the app's uid.
- `scripts/notes-bundle.sh` installs the window and `bin/notes`; no system
  grant.
- Known limit: while the window is open it holds the lock, so `notes`
  only reads (`list`, `show`, `export`) and says why. Later, if wanted:
  the window takes the lock only to write and rereads the index when it
  changed.
- Tests: 5 for the command (`tests/cli.rs`; a note with OSC and bidi
  shown to a terminal, which fails without `visible`), 3 more window
  tests (Export and Import, the backoff, the search timing), 2 for the
  picker's routing and names.

