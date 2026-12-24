# Photos: the person's pictures as a library (proposal, 2026-12-23)

Status: proposal, for review and Shankar's answers (§7). The first Tier 2 app
of the everyday-apps list (image-viewer.md §8).

## 1. What other systems do

macOS Photos, Windows Photos and GNOME Shotwell show every picture the person
has as one timeline (by the date taken), with albums, a viewer, light edits
and import from cameras and cards. macOS and Google also index faces and
places, with on-device or cloud models.

## 2. The Atrium way

1. **The files are the library.** Photos shows the persona's `Pictures`
   folder as it is: no import into a private database, no copy. A picture
   saved by Screenshot, the browser or Files is in the library. Photos keeps
   only what it derives (thumbnails, dates, albums) in its own overlay, in
   the persona's key group (AGENTS.md, at-rest rule).
2. **Photos never parses a picture.** Pixels, sizes and the date taken
   (EXIF) come from the jailed `org.atrium.image-decode` worker, as Image
   gets them (image-viewer.md). The app holds decoded, screen-sized pixels
   and small numbers only.
3. **One folder, granted, read-only.** A new person-grantable capability,
   `pictures`, mounts the persona's `Pictures` (and nothing else of the
   home) read-only in Photos' jail. Without it Photos shows only pictures
   the person picks. What changes a picture (Delete, rotate as a copy) goes
   through Files (Scrinium), spending the press that asked for it, so an app
   the person granted, or code in its console, can read the pictures but not
   delete or rewrite them (review PH-M1).
4. **Persona-scoped.** Work's Photos sees Work's Pictures only.
5. **CLI parity.** `photos` in Photos' console: `list`, `albums`, `album
   add/remove`, `show ID` (path and date), `thumbs --rebuild`.

## 3. Pieces

| Piece | What it does |
|---|---|
| `atrium-photos/` (org.atrium.photos) | The window: a timeline grid by month, albums, a full-size viewer (Image's tiled drawing), Show in Files, Open with Image, Delete (asked of Files on a confirmed band that says "Only Backup can bring it back" until Files has a trash, PH-L3). One instance per persona (PH-L1). |
| `pictures` capability | portcullisd mounts `<persona home>/Pictures` **read-only** at `/atrium/home/Pictures` through the persona's files group, as `home-files` does for Files, for this one folder. Person-granted, listed in the consent sheet as "Your Pictures folder (to look at)". |
| image-decode, `DecodeFacts` | One new call on the existing worker (frame version 3, built in P0): a decode into a box, as `DecodeSized`, plus the date taken and the orientation from EXIF. A thumbnail is this call with a box of at most 512 px. |
| The index | `$HOME/.local/share/atrium-photos/index` in Photos' overlay: one record per file (identity, size, mtime, date taken, size), thumbnails as raw pixel files beside it (§12), a 256 MiB cap with oldest-first eviction. Rebuilt from the files at any time. |
| Albums | `albums.toml` in the same folder: names and file identities. Exported as a folder of links in Files on request. |

**Identity of a file** (PH-M4) is `(st_dev, st_ino, st_birthtime)`, plus
Tessera's content id where the file has one. A record whose identity no
longer matches the file at its path is dropped, never adopted: a reused
inode can't swap another picture into an album.

**Derived copies go with the picture** (PH-M2). Each walk drops records and
thumbnails of files that are gone; Photos' own Delete removes both at once;
`thumbs --rebuild` starts from an empty index. Backups of Photos' overlay
keep old thumbnails until those backup versions are retired (backup.md
§5): that is said in the consent sheet's line for Photos.

## 4. Bounds

- At most 200 000 pictures indexed per persona; a larger folder is shown
  newest first, the rest named in a band.
- The walk of `Pictures` is `openat` + `O_NOFOLLOW` beneath the mount, at
  most 32 levels, one thumbnail job in the decoder at a time, newest first.
- A file that the decoder refuses is shown as a grey tile with its name and
  the decoder's words; it never stops the walk.
- Names are attacker text (a download names itself): shown with control and
  bidirectional characters removed and cut to 255 bytes (PH-L2).
- Thumbnails: the decoder's existing ceilings (4096 px box, 64 MiB of
  pixels, 96 MiB file, its 20 s call timeout, the worker jail's rlimits);
  one job at a time.
- EXIF (PH-M3, `atrium-image-decode/src/exif.rs`): JPEG segments walked
  only to the first scan, at most 64; the first APP1 `Exif` block (a
  segment, so at most 64 KiB); IFD0 and the EXIF directory only (depth 2;
  a pointer back to IFD0 is refused); at most 512 entries a directory;
  every offset checked against the block with checked arithmetic; only
  three tags read, each with its exact type and count (Orientation SHORT×1,
  DateTimeOriginal and DateTime ASCII×20), so no count×size product is
  formed. MakerNote, the interop directory, the embedded thumbnail and GPS
  are never read or returned. The first of each tag in a
  directory wins, and Image reads the same facts from the same reader, so
  the two can't show one file differently. An orientation outside 1..8 is
  none (drawn upright); a date says whether it is DateTimeOriginal (taken)
  or DateTime (last changed), labelled so in the inspector and `photos
  show`; with neither, Photos uses the file's birth time, labelled
  "added"; a date must match `YYYY:MM:DD HH:MM:SS` digit by digit with
  every field in range, or there is no date. Malformed EXIF is no facts,
  never an error.

## 5. Not in v1

Faces, places, search by content, sharing links, cloud sync, RAW
development, video (Player plays those), import from cameras and phones
(PTP/MTP) — a stick or card is imported by Files' copy into Pictures today.

## 6. Build order

- P0 the decoder's call, host-tested, with bounds tests. **Built**: §9.
- P1 the `pictures` capability in portcullis-toml, portcullis-policy and
  portcullisd's mounts; consent words; jaild policy entry.
- P2 the index and walk (`atrium-photos/src/library.rs`), host-tested on a
  folder of fixtures.
- P3 the window, albums and viewer; `scripts/photos-bundle.sh`.
- P4 the `photos` command; Fabrica recipe.
- P5 a VM check: grant, walk, thumbnails through the decoder, an album,
  delete through Files, a write to the mount refused, Work's index holds
  none of Personal's names.

## 7. Questions for Shankar

1. **How Photos sees pictures.** The `pictures` capability for the
   persona's Pictures folder, person-granted (recommended); or only pictures
   the person picks, kept in Photos' own library (a copy).
2. **Edits.** None in v1 beyond rotate, written as a new copy beside the
   original (recommended); or crop and light adjustments too, also as
   copies.
3. **Faces and places.** Left out (recommended: no model and no network);
   or planned for later with an on-device model in its own jail.

## 8. Review

Design review: docs/reviews/2026-12-23-photos-design-review.md. Taken in:
PH-M1 (read-only mount, changes through Files), PH-M2 (derived copies
dropped with the picture), PH-M3 (EXIF bounds above, fuzz stand-in test),
PH-M4 (identity with birth time), PH-L1..L3.

## 9. As built: P0

`DecodeFacts` / `PictureFacts` (sdk/atrium-assets, frame version 3; v1 and
v2 unchanged, so apps built before keep working) and
`Decoder::decode_facts`, which falls back to `decode_sized` with empty
facts on a decoder older than version 3. The client checks the answer
again: the date by `is_exif_time`, the orientation by the message's 0..=8
bound, the pixels by the box. The decoder's EXIF reader is
`atrium-image-decode/src/exif.rs`. Host tests: both byte orders,
orientation 9, month 13, a control in the date, lengths past the end and
under 2, an EXIF pointer back to IFD0, a date offset past the block, a
directory of 65 535 entries, 64 segments before the block, and every byte
of a good block changed to 5 values and every cut of it (the stand-in for
a fuzz target until the tree has cargo-fuzz).

## 11. As built: P1 (2026-12-24)

- `pictures` in portcullis-toml (`Capabilities::pictures`), person-
  grantable with the console kept (`PERSON_GRANTABLE`), so a person allows
  it on the install sheet and the app stays theirs. The schema test that
  walks every system-only name checks it is neither restricted nor part
  of the system.
- portcullis-policy: the grant diff and the sheet's words, "Look at your
  Pictures folder (not change it)".
- portcullisd (`launch.rs`, `home::pictures_mount`): for an instance
  holding it (and not `home-files`), its persona's Pictures (the person's
  for Personal, `~/.atrium/personas/<p>/Pictures` otherwise), the instance
  uid given that persona's files group, mounted nullfs `ro,nosuid,noexec`
  at `/atrium/home/Pictures`. A failure stops the launch.
- jaild needs no new entry: a classed app jail's read-only mounts under
  `/home/{owner}` are already allowed (`class_rw_subtrees`).
- Review (P1-M1): jaild refuses an app jail any read-write mount in or
  above its owner's home (`/home/<owner>`, `/usr/home/<owner>`) except
  under its app folders (`~/.atrium/apps/`, `~/.atrium/persona-apps/`:
  overlays, pane data, recovery stores, all root-made), unless its app id
  is in `apps.files_writers` (the file manager only); rule
  `apps.person_folder_rw`. Also allowed: exactly a workspace's `work`
  (`~/.atrium/workspaces/<name>/work`), which portcullisd mounts into an
  IDE after the person picks that workspace (the dev-mode rerun's IDE check
  found the rule had broken it). An allowlist, so folders the list never named
  (~/Projects) are covered; the source is judged after links are
  resolved where it exists, with no `.` or `..`. Host test (FreeBSD).
  Narrowed after review to the request's own app id: under `apps/` or
  `persona-apps/<persona>/` only `<id>` (and below), Personal's pre-E6
  `<id>@<persona>`, `.pane-data/<id>`, and for an app in
  `apps.recovery_writers` (Sheets) `.sheets-recovery-<key>`; app A asking
  for B's overlay is refused. A source that doesn't exist is judged as
  written (a nullfs mount of it fails anyway); jaild never makes one.
- Review (P1-M2): the persona's files group is given to the process for
  this launch only (`AppRun::grant_groups`, passed in jaild's exec groups),
  never written to group(5), so it ends with the grant. `home-files`
  still adds Scrinium's uid to group(5); moving it to the same per-launch
  groups is owed.
- Checked in the VM with P5: mount -p shows Pictures as the jail's only
  `/home` folder mount, read-only; after a revoke and relaunch, the
  process's groups no longer hold the files group.

## 10. As built: P2 (2026-12-24)

`atrium-photos/src/library.rs` and `names.rs`, host-tested:

- `walk(root fd)`: every folder opened `openat(O_DIRECTORY | O_NOFOLLOW)`
  relative to the one above, never by path; links counted as left out,
  never followed; at most 32 levels, 200 000 pictures, 4096-byte paths;
  hidden names and names that aren't UTF-8 left out; pictures by name
  (jpg, jpeg, png, gif, webp, svg; the decoder decides what they are).
- `Identity { dev, ino, birth }` (`st_birthtime` on FreeBSD); the
  thumbnail is named by it.
- `Index::reconcile`: a record stays only while path, identity, size and
  change time all hold; any other is dropped with its thumbnail and the
  file at that path decoded afresh, newest first (PH-M2, PH-M4).
  `forget` for Photos' own Delete. `timeline` by date taken, else change
  time. The index is one JSON record a line, written whole and renamed;
  a broken line is skipped (that picture is decoded again).
- `Thumbs::trim` keeps the folder under 256 MiB, least recently used
  first, and touches only names of the thumbnail form.
- `names::shown`: controls, bidirectional and zero-width characters
  removed, cut to 255 bytes (PH-L2).

Every option on the Photos card needs this: with "only pictures you pick",
the walk's root is Photos' own folder of copies instead of Pictures.

After review (docs/reviews 8540e6559): folders wait on the walk's stack as
(parent descriptor, name) and are opened only when popped, so at most 32
are open (PH2-M1); no per-folder sort, `found` sorted once; at most 2 000 000
entries a walk; `open_found` opens a picture for the decoder `O_NOFOLLOW`
along its path and refuses it unless its identity and size are the walk's
(PH2-M2); thumbnails are trimmed by `last_shown` in the record, not atime;
the index read is capped at 256 MiB; shown names also lose U+2028/2029,
U+FFF9..FFFB and the tag characters. 9 host tests. Still to do with
albums (music.md MU-M2): a record whose inode changed but whose content is
the same (a restore) is kept.

## 12. As built: P3 (2026-12-24)

- `atrium-photos/src/thumb.rs`: thumbnails are raw pixels, not PNG, so
  Photos never parses a picture format, its own included: `ATPHTHM1`, u32
  LE width and height (each 1..=256), then exactly width × height × 3 RGB
  bytes; anything else is not a thumbnail. Decoded into a 256 px box
  (`THUMB_BOX`, under §4's 512), at most 192 KiB each, so the 256 MiB
  budget holds about 1 300; the rest are decoded again when shown. Read
  `O_NOFOLLOW`, at most the largest size plus one byte; written as a fresh
  0600 file, synced, renamed over. Names `<dev>-<ino>-<birth>.thumb`.
  `upright` turns and mirrors decoded pixels by the EXIF orientation (the
  decoder returns them as stored).
- `atrium-photos/src/ui.rs` (`PhotosView`, `Run`): the timeline newest
  first, by date taken, else change time, in month sections of 160 pt
  tiles; only rows within a screen of the view are drawn, and at most 400
  thumbnails are held in memory (400 × 256² × 4 bytes, about 100 MiB at
  most). One thumbnail job in the decoder at a
  time, the ones on screen before the rest of the queue. A refused picture
  is a grey tile with its shown name and the decoder's words, recorded so
  it isn't asked again until the file changes. A refusal is believed only
  from a fresh session: the session that refused is ended and the picture
  asked once more; and a session decodes at most 64 pictures, so a picture
  that takes the worker over without crashing it speaks for at most 63
  after it (review P3-L1). A refusal because a session broke (a crash, a
  timeout) or the file couldn't be opened is recorded with `retry` and
  asked again at the next start. No decoder at all records
  nothing and stops asking until "Look for New Pictures". The viewer fits
  the picture (Image's tiled drawing, decoded to the screen's box), steps
  with Left/Right, Escape goes back; the status bar says "taken",
  "changed" or "added" by where the date came from. Index saved every 64
  new records and when the queue empties, trimming thumbnails to budget.
- Show in Files: the picker's `Show` ask with `Folder::Pictures` and the
  person's press (`pergola::files::show`); for a picture in a folder
  below, the new `ShowAt` (§13).
- Not built: Open with Image. The only way to hand a file to another app
  is `open-attachments`, which is system-only and would cost Photos its
  console (and the `photos` command). The person-grantable route would be
  a generic "open this granted file in its default app" on the opener
  service, covered by grants portcullisd already makes, not a Photos
  capability (review). Until then the person opens it in Image from Files. Albums wait on
  MU-M2.
- `atrium-photos/atrium.toml`: `pictures`, decoders `image`, embeds
  `picker`; not system-granted. `scripts/photos-bundle.sh` installs it.
- Host tests (`tests/window.rs`, 10, with a broken session's refusal
  asked again at the next start only; lib 11): walk then one job at a time,
  months by date taken, raw thumbnails on disk and read back after a
  restart with nothing decoded again, grey tile with a bidi control
  removed and not asked again, a changed file decoded again, the viewer's
  box, steps and errors, Show in Files only with a press and only at the
  top, a file swapped under a path refused, no folder, no decoder.

## 13. As built: P3b, Delete through Files (2026-12-24)

- limen picker: `ToChild::ShowAt { folder, at, name, press }` and
  `ToChild::Remove { folder, at, name }`, appended so older variants keep
  their wire numbers; `at` and `name` are `fill_name`s, fewer than 64
  parts (`below_folder`). `pergola::files::show_at`, `remove` and
  `removed` (Done = deleted, Cancelled = kept, Failed = why).
- Files (`scrinium/src/remove.rs`): only Pictures, only for the asking
  app's persona, and only for an app holding `pictures`: Files asks
  portcullisd (`AppHolds { uid, persona, capability }`, answered to the
  file manager only, of the same person's instance in the persona whose
  Pictures Files resolved, by the person's live grant under the Launch
  gate's rule, so a no or a revoke is no; `portcullisd/src/holds.rs`;
  anything else is no). It walks from the place's root one
  folder at a time `O_DIRECTORY | O_NOFOLLOW`, opens the entry
  `O_NOFOLLOW | O_NONBLOCK` (never read) and refuses anything but a plain
  file. Its own sheet in the app's slot says what it found: "Delete
  “a.jpg”? org.atrium.photos asks to delete it from Pictures › 2024 ›
  July", the size and date from its own look, and "Only Backup can bring
  it back" (Files has no trash). Cancel or Delete (the person's press in
  Files' window). At Delete, FreeBSD's `funlinkat` removes the name only
  while it still names the open file (elsewhere a fresh look at device
  and inode), else "changed since you were asked; nothing was deleted".
- Review P3b-M1: every refusal (no grant, no such folder or file, not a
  file) is said only in Files' sheet, with Close; the app hears the same
  Cancelled as for the person's no, so asking is no oracle of the
  person's file names. One sheet per app at a time, and none for 10 s
  after one ends; a turned-away ask is Cancelled with no sheet.
- Photos: Delete (key, header button, palette) on the open picture asks
  once; while Files asks, its sheet has the whole window. Only Files'
  yes forgets the record and its thumbnail and moves the viewer to the
  next picture; a no keeps everything; a refusal is said in the status
  bar.
- The `pictures` grant's words are now "Look at your Pictures folder (not
  change it; deleting a picture asks you each time)".
- Not done: the app's own press is not asked for a Remove (the press that
  counts is the person's in Files' sheet). Owed for CLI parity: a `files`
  command with `rm` and `show` (there is none yet; today it is `rm` in the
  person's own shell).
- Host tests: limen `show_at_and_remove_take_a_path_of_plain_names_below_a_folder`;
  scrinium `remove` (2: deleted only while the same file; nothing outside,
  no link, folder, FIFO or odd name); pergola `files_is_asked_to_delete_a_picture_below_pictures_and_answers_yes_no_or_why`
  against limend in process; Photos `delete_asks_files_once_and_only_its_yes_forgets_the_picture`.

## 14. As built: P4, the `photos` command (2026-12-24)

- `bin/photos` (`atrium-photos/src/cli.rs`, manifest `commands`), in
  Photos' own console: `photos list [YYYY-MM]` prints one line per picture
  from Photos' index (id, date, size, name below Pictures), newest first;
  `photos show ID` prints that record (ID is the thumbnail name without
  `.thumb`); `photos thumbs --rebuild` removes Photos' thumbnails and index so the
  next start makes them again. `albums` says albums aren't built yet.
- It reads only Photos' own data (`~/.local/share/atrium-photos`); deleting
  goes through Files as in §13 (no `photos rm`).


## 15. P5, the VM check (2026-12-24)

`scripts/vm-photos-check.sh` (41 checks, `scripts/lib/gate.sh`): the
grant, the jail's only `/home` mount being the persona's Pictures,
read-only, the files group held by the process for the launch only (never
in group(5)), a write refused, the walk leaving a link out, two hostile files
refused by the decoder without stopping the pictures after them (one mid-session, asked again in a fresh session, P3-L1) (Photos logs
counts when it saves its index), `photos list`, Delete through Files' sheet
removing only that file, a revoke turning Files' sheet into a refusal
(AppHolds no, in portcullisd's log) and the next launch refused, and Work's instance seeing only
Work's Pictures. Every launch goes through the person's grant (never
`--no-prompt`, which grants the whole manifest); a persona added to the
policy file reaches portcullisd by `portcullis daemon reload`. Passed 41/41
on the Ubuntu box (amd64, 2026-12-24); the first run found only check-script
faults (the bypass let the launch after a revoke start, the jail has no
shell for the write probe, a quoting slip, and the decode order varies, so
one or both refusals are asked again).
