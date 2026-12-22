# Notes (`atrium-notes`, `org.atrium.notes`)

> **Status.** Proposal 2026-12-22, for review and Shankar's answers to §8.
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
- Saving is automatic: 1 s after the last key, on switching note, on
  hiding the window and on close. Nothing is ever asked "save?".
- Recently deleted: Delete moves the file to `$HOME/notes/deleted/<id>.md`
  and records when; Put Back moves it back; entries older than 30 days are
  removed at start and once an hour. Empty Recently deleted removes all,
  after an ask band.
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
  text (case and accents folded, one pass over each note, as Text Editor's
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

- **(a) None at first (recommended).** Export and Import cover moving
  notes out and in; `atrium-notes --check DIR` (no window) checks a notes
  directory for the bounds and format, for tests and for a backup to use.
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

1. **Where notes live.** Notes' own private store, one Markdown file per
   note, with Export/Import (recommended), or a Notes folder in your home
   folder (§6 c).
2. **A `notes` command in workspaces.** None at first (recommended), or
   press-gated like `arca-pass` (§6 b).
3. **Locked notes** (sealed in Arca): later (recommended), or in the
   first build.

## 9. Build order

N1 storage (`src/store.rs`: atomic write, index, bounds, Recently deleted,
rebuild; host tests with a temp dir, including a torn temporary and a
malformed index). N2 the window (headless window tests: type, autosave,
search, pin, delete and put back, checklist keys, bounds said). N3 Export
and Import through the picker, `--check`, a bundle script, the HANDOFF row.
