# Archive (`atrium-archive`, `org.atrium.archive`)

> **Status.** Accepted 2026-12-22 as recommended (§9: Rust crates, no RAR;
> workspace `tar` is the command; zip and `.tar.zst` packing in v1; picked
> by the coordinator, Shankar may still change it). Design review taken in
> (§10). A0 built (§11), its review taken in (§11.1); A1 built (§12, review
> §12.1); A2 the window built (§13), not yet on frescod or in a VM.
> Item 9 of the everyday-apps list (image-viewer.md §8), after Clock.

## 1. What it is

Open a zip, a tarball or a compressed file, see what is inside, and take
out all of it or the pieces you pick, into a folder you choose. Make a zip
or a `.tar.zst` from files and folders you pick. The everyday counterpart
of macOS's Archive Utility or Windows' "Extract all", with a list view like
GNOME's File Roller. It never changes an archive in place.

## 2. The Atrium way

| Rule | How |
|---|---|
| Least capability | `atrium.toml`: `graphics = "fresco"`, `embeds = ["picker"]` (the archive, the destination folder, the files to pack, and Save for a new archive), `decoders = ["archive"]`, `network = "none"`, no `home-files`, no `open-uri`. Archives reach it only as descriptors: from Files ("Open with Archive", `[[opens]]` for the formats in §3) or from the picker. |
| Untrusted input | An archive is the most hostile file an everyday app opens (traversal, bombs, odd links, damaged headers). The app never parses one. Each read goes to a new system decoder, `org.atrium.archive-decode` (`SystemWorker { name: "archive" }`, built like the image decoder, app-composition.md §3): a one-shot jail with no capability, its own uid, in capability mode, with only the archive's descriptor. It returns the list of entries, and for extraction each entry's bytes in bounded frames. The app checks every name and size again before it writes (§5), so a decoder that was taken over can't write outside the destination or past the bounds either. |
| Data at rest | Archive keeps nothing but its window size and the last few destinations' names, in its own app data. What it extracts goes where the person picked. |
| Look | `atrium-chrome`: `AppMark` (Phosphor `ARCHIVE`, already in Pergola's verified icons), `HeaderBar` with the archive's name and **Extract** as the one `accent_fill` action, a sortable list (name, size, packed, modified) with a path bar for folders inside the archive, `StatusBar` ("1,204 items · 38 MB · 12 MB packed"), `CommandPalette`. A progress band with Cancel while extracting or packing. |
| CLI parity | §7. |

## 3. Formats

All read in the decoder; the two written are made in the app from the
person's own files (no untrusted input to parse).

| Format | Read | Write | Crate (licence) |
|---|---|---|---|
| zip (stored, deflate; deflate64, bzip2, zstd, lzma where the crate reads them) | yes | yes (deflate) | `zip` 9.x (MIT), `flate2` with `rust_backend` (MIT/Apache) |
| tar, and tar inside gzip, xz, zstd, bzip2 | yes | `.tar.gz` (not `.tar.zst`: the Rust zstd encoder panics on a write error, §14) | `tar` 0.4 (MIT/Apache), `flate2`, `lzma-rs` (MIT), `ruzstd` (MIT), `bzip2` 0.6 with its Rust backend (MIT/Apache) |
| a lone `.gz`, `.xz`, `.zst`, `.bz2` | yes (one file out) | no | as above |
| 7z | read (§9 Q1) | no | `sevenz-rust2` (Apache-2.0) |
| RAR | no: unRAR's licence isn't permissive; Files says "Archive can't open RAR files" | no | none |
| encrypted zip | ZIP 2.0 and AES, with a password asked in the window, held in a zeroized buffer outside the text model and never kept (AR-L6); ZIP 2.0 is labelled weak | no (later) | `zip` |

Every crate is checked with `scripts/licence-audit.py` before it is added.
No crate does I/O of its own in the decoder beyond the descriptor it is
handed.

## 4. The window

- **Open**: the list of entries as the decoder returned it, folders first,
  a path bar to go into them. A damaged archive shows what could be read,
  and a band says where it stopped ("The archive is damaged after 1,180
  items; those can still be taken out").
- **Extract** (all, or the selection): the picker asks where, and makes a
  new, empty folder there named after the archive (`photos`, then
  `photos (2)` if taken), handing Archive only that folder (the picker's
  `NewFolder` kind, §14). Everything goes inside, so an archive can never
  spill into or overwrite what's there. A lone compressed file goes into
  a new file the picker makes instead (its `Save` kind). The name is one component (AR-L4): the archive's name
  less its archive suffixes, with no `/`, no control or bidi characters,
  no leading `.`, cut at 255 bytes on a character boundary, and "Archive"
  when nothing is left. Progress band with Cancel. Files that finished
  stay; a file that didn't is never left half-written (§5 Writing), and
  the band names what didn't finish.
- **Open one file** (double-click, AR-L5; as built §15): the entry's
  bytes go into a sealed memory file (at most 256 MiB, size and CRC
  checked as for Extract), never a file on disk, and that descriptor goes
  to portcullisd's `OpenAttachment` with the press, as Mail's attachments
  do. portcullisd decides the type from the name and bytes, opens it in
  the person's default app, and never opens a bundle (`.insula`), a
  program or a link: those families aren't declarable.
- **New archive** (v1, §14): the picker for files (several at once), then
  Save through the picker (`<file>.zip` for one file, `Archive.zip` for
  several). Zip by default; `.tar.gz` from the command palette (not
  `.tar.zst`: §14). Folders inside picked stick folders are walked without
  following links; links, devices and pipes are left out and named.
  Folders from your own places wait for a Files "Compress" action.
- Keys: Ctrl+O open, Ctrl+E extract, Ctrl+N new, Enter opens, Backspace
  goes up, Ctrl+A select all.

## 5. Bounds on what comes in

Checked in the decoder and again in the app; anything over a bound stops
that entry or the whole job with words, never truncates silently.

- **Names** (AR-L3 for repeats): UTF-8 (zip's CP437 names are decoded; any other byte becomes
  `%XX`, so Latin-1 or Shift-JIS names are kept, not refused, A0-L4), at most 1,024 bytes, 64 parts and 255 bytes a part; `\`
  is a separator only in zip; empty and `.` parts are dropped (`./a` is
  `a`, as tarballs often have); no `..`, absolute or drive-letter names; no NUL, no
  control characters, bidi controls shown, not obeyed: on the disk each one becomes `_` (A0-L4). A refused name is
  listed with its reason and skipped. The list holds at most 64 MiB of
  names in all (AR-L1); past that it stops with words.
- **Kinds**: regular files and folders are extracted. Symlinks are listed
  and skipped ("links aren't taken out"), as are hard links, devices,
  FIFOs and sockets. Modes become 0755 when any execute bit was set and
  0644 otherwise (AR-L2, as a non-root bsdtar does): no group or other
  write, never setuid, setgid or sticky. Times are kept.
- **Writing**: every file is created with `openat` under the new folder's
  descriptor, `O_CREAT | O_EXCL | O_NOFOLLOW`, each folder with `mkdirat`
  and opened `O_DIRECTORY | O_NOFOLLOW`, one level at a time, so no name
  can climb out or follow a link planted earlier in the same archive. A
  name that repeats gets `name 2`; when a file `a` is followed by
  entries under `a/`, the folder becomes `a 2/` and those entries follow
  it (AR-L3).
- **No half-written files** (AR-M1): each file is written as a hidden
  `.<name>.part-<16 hex>` (`O_EXCL`, 0600) and `renameat`'d to its name
  only once it reached the size the archive declared and, for zip, the
  CRC-32 that the app computes itself matches the entry's. A damaged,
  short or cancelled entry has its part file removed, and the band names
  it ("3 files didn't finish: …").
- **Sizes**: at most 1,000,000 entries listed (and the list pass over a
  compressed tar is held to the same ratio and silence bounds, AR-L1); each entry's bytes may not
  pass its declared size, and the whole job may not pass the space free in
  the destination less what its disk keeps free (a twentieth of the disk,
  at least 64 MiB, at most 1 GiB; review AX-M1), nor 64 GiB, nor 1,000 times the archive's
  own size once past 1 MiB (zip bombs); a nested archive is extracted as a
  file, never opened by itself.
- **Frames** from the decoder: at most 1 MiB each, the list in pages of
  4,096 entries; the decoder is killed if it sends more than the job asked
  for or stays silent for 30 s.
- **Memory**: the decoder runs with 256 MiB and the app with 512 MiB; the
  list is kept compact (one string arena).

## 6. Pieces

- `atrium-archive/` (the app): `model` (entries, path bar, selection,
  bounds), `extract` (the `openat` writer of §5), `pack` (zip and
  `.tar.zst` writer from picked descriptors and folder mounts; the walk
  uses `openat` with `O_NOFOLLOW`, skips FIFOs, devices and sockets
  (opening a FIFO would block), and stops past 1,000,000 entries or 64
  folders deep, AR-L7), `ui`
  (Pergola + atrium-chrome).
- `archive-decode/` (the decoder): reads one descriptor, answers `List`
  and `Extract { entries }` over the worker connection; `atrium-archive-wire`
  shared types, bounded postcard frames.
- portcullis-ipc `SYSTEM_WORKERS` gains `("archive", "org.atrium.archive-decode")`;
  a bundle script installs the decoder with the system grant, as for the
  image decoder.
- Files: "Open with Archive" from `[[opens]]`, and later "Compress" and
  "Extract here" in its menu, which open Archive with the selection.

## 7. The command

Workspace terminals already have FreeBSD's `tar` (bsdtar, libarchive,
BSD-licensed), which reads and writes all of §3's formats and more; that
is the command-line way to do what Archive does, on the files a
workspace can see. bsdtar refuses `..` and absolute paths on extraction
unless given `-P`. Archive adds no command of its own: its console would
see only Archive's own app data, not the person's files (§9 Q2).

Since A4 (§15) Archive holds `open-attachments` and is system-granted, so
it has no console at all. That costs nothing: the command-line way is
workspace bsdtar, and Archive has no command. `open-attachments` stays
system-only: it puts bytes and a name the holder chose in front of any
opener with one press, which is right for Mail and Archive but would let
any app launch another app on crafted content if a person could grant it
(review A4, Q2).

## 8. Build order

1. A0 the decoder and wire: `archive-decode` with zip and tar(+gz/xz/zst/bz2)
   listing and extraction frames, host tests with crafted archives
   (traversal, links, bombs, damaged headers, long and odd names,
   duplicate names).
2. A1 the app's extractor (§5 writer) and model, host tests against the
   decoder over a socket pair.
3. A2 the window, `[[opens]]`, the bundle scripts.
4. A3 packing (zip, `.tar.zst`), Open one file, 7z read if chosen.

## 9. Questions for Shankar

1. **Engine.** (a) Rust crates in the decoder jail (§3): memory-safe, host
   tested here, no RAR (recommended). (b) FreeBSD's libarchive (as
   bsdtar) in the decoder jail: more formats (RAR read, ISO, cpio, 7z
   write), the base system's code, but C parsing hostile input (held in
   the same no-capability, capability-mode jail).
2. **Command.** (a) Workspace `tar` is the command (recommended). (b) An
   `archive` command in Archive's console, which would only see files
   given to Archive.
3. **Writing in v1.** (a) zip and `.tar.zst` from the start
   (recommended). (b) Read-only first, packing later.

## 10. Design review (2026-12-22, `docs/reviews/2026-12-22-archive-design-review.md`)

No High. AR-M1 (truncated files looking complete) is taken into §5 as
part files renamed in only when size and CRC match. AR-L1 to AR-L7 are
in §4, §5, §6 and §3 where marked. The reviewer agreed with the
recommended answer to each §9 question.

## 11. A0 as built (2026-12-22)

- `atrium-archive-decode/`: the library is the wire (`Ask::{Open, List,
  Read}`, `Answer::{Opened, Page, Bytes}`, `Entry`, `Format`, `Kind`) and
  the name rules (`names::parts`), which the app uses with
  `default-features = false` so it links no parser. The `decode` feature
  is the decoder; the binary is `atrium_worker::serve` over a
  `Decoder`.
- One archive per session. `Open` gets the descriptor and the format, by
  its magic (zip; tar by a ustar header whose checksum holds; gzip, xz,
  zstd, bzip2, as a tarball when the first decompressed block is a tar
  header, else one nameless entry). 7z and RAR are refused with words.
- The archive is read only with `pread` from offset 0, so the caller's
  descriptor offset never matters.
- `List` makes the whole list in one pass at the first call, and keeps
  it, within 1,000,000 entries and 64 MiB of names. It answers pages of
  at most 4,096 entries or 1 MiB of names. Damage or a bound ends the
  list with `stopped`, and what came before is kept.
- `Read { index, at }` answers 1 MiB chunks from a walk thread that goes
  through the archive in order. Rising indexes read a tarball once; going
  back starts a new walk, which skips to `at`. An entry longer or shorter
  than its declared size fails, so it never reaches the app as whole.
- Every pass (the list, each walk) is held to `out_budget(len)`: 1,000
  times the archive, at least 1 GiB, at most 64 GiB. Past that it fails
  as a likely zip bomb.
- Crates: zip 9.10 (deflate via flate2's Rust backend, bzip2, xz, lzma;
  no zstd-in-zip and no AES yet), tar 0.4, flate2, lzma-rust2, ruzstd,
  bzip2 0.6 (libbz2-rs-sys). `licence-audit` passes.
- portcullis-ipc `SYSTEM_WORKERS` gains `("archive",
  "org.atrium.archive-decode")`. `scripts/archive-decode-bundle.sh`
  installs it as `_archivedec` (65061), which is added to jaild's
  allowed system uids and gids.
- 15 host tests (6 unit, 9 against crafted archives):
  - each compression;
  - zip read in any order;
  - traversal, link and repeated names;
  - damage kept up to where it starts, and a cut entry never handed over;
  - a bomb held to the budget;
  - pages;
  - a lone `.gz`;
  - non-archives;
  - a shared descriptor offset.

  Mutants caught: dropping the cut-short check, and dropping the budget.
- Not yet: AES zip, 7z, a VM run under portcullisd.

### 11.1 A0 review (2026-12-22): no Medium; Lows taken in

- **L1.** The list's pass has one budget. All reading in a session
  (every walk, restarts included) shares one more, so going back to an
  entry never gets a fresh 1,000×. Test: `restarts_share_one_budget`.
- **L2.** A zip with something in front of it (self-extracting) is found
  by its central directory, as a last try. Anything else, including a v7
  tar with no magic, is "Archive can't tell what this is".
- **L3.** Tarballs are read by our own bounded walker
  (`src/tarwalk.rs`, ustar/GNU/pax), not the `tar` crate. The `tar`
  crate reads a GNU long name or a pax header whole, at any declared
  size. Here an extension header past 64 KiB stops the list with words,
  and what came before is kept. Data is only streamed or skipped. Test:
  a 1 GiB long-name header in a small `.tar.gz`. The `tar` crate is now
  a dev-dependency only, for making test archives.
- **L4.** Bytes that aren't UTF-8 become `%XX` instead of U+FFFD, so
  such names are listed and extracted. Bidi controls become `_` when
  written.

## 12. A1 as built (2026-12-22): the extractor

- `atrium-archive/src/extract.rs`. `extract(dest, job, source, cancel,
  progress)` makes the new folder and walks the picked entries.
  - The new folder is named by `folder_name`, numbered on collision,
    opened `O_DIRECTORY | O_NOFOLLOW`.
  - A lone compressed file instead comes out as one new file in the
    destination (`notes.txt.gz` gives `notes.txt`, or `notes 2.txt`),
    since a folder around one file helps no one.
- Every name goes through `names::parts`. Folders are made with
  `mkdirat` and reopened from the root one level at a time with
  `O_NOFOLLOW` (the last one is cached).
- Each file first takes its final name as an empty `O_EXCL` placeholder,
  so no later entry or other writer can use it. Its bytes go to
  `.<name>.part-<hex>` (`O_EXCL`, 0600). It is checked against the
  declared size and the app's own CRC-32 (crc32fast), then `fchmod` to
  0755 or 0644, its mtime set, and `renameat` over the placeholder. On
  any failure both are removed, and the entry is listed as unfinished
  with the reason.
- Bounds: the bytes written stop at the smallest of `out_budget(archive)`,
  the disk's free space less what the disk keeps free (a twentieth of its
  size, 64 MiB to 1 GiB: it depends on the disk, not on what is free now,
  so jobs in a row never take it lower; the VM check's 4.8 GiB guest with
  604 MiB free refused every file under a flat 1 GiB), and the caller's `at_most`. Past
  that the job stops and says why.
- Links, devices and the like are skipped with words. So is an encrypted
  entry, for now.
- `Source` is the decoder session (`Ask::Read`). Tests drive the real
  decoder in-process, and a lying one.
- 8 tests:
  - hostile tar (traversal, absolute, a link and a name through it,
    file-then-folder `a 2/`, repeats, setuid, bidi);
  - zip with backslashes;
  - wrong CRC, short, long and over-room entries all leave nothing;
  - Cancel;
  - a pick;
  - a lone `.gz` next to an existing file;
  - folder names and numbering.

  Mutant caught: the CRC check dropped.

### 12.1 A1 review (2026-12-22): no Medium; Lows taken in

- **L1.** A finished part file now takes its name with `linkat`, which
  never replaces anything; a taken name tries the next number. The part
  is then removed. A crash leaves only the hidden part, never an empty
  file under the real name. Tessera has hard links (`vop_link`). Where a
  disk refuses them (`EPERM`, `EOPNOTSUPP`, `EMLINK`, `ENOSYS`), an
  `O_EXCL` placeholder and `renameat` remain as the fallback.
- **L2.** U+2028 and U+2029 also become `_` on the disk.
- **L3.** In `tarwalk`, every type except `1`..`6` is followed by its
  `size` bytes, which are skipped when not read. An unknown kind (GNU `D`,
  vendor types) is listed as Other, and the rest of the archive still
  reads. Test: `unknown_kinds_are_skipped_whole_and_sparse_files_are_marked`.
  A mutant restoring the old rule is caught.
- **L4.** Sparse files are marked with the new `Kind::Sparse` (appended
  to the wire enum): GNU `S`, and a pax `GNU.sparse.*` record. They are
  listed and skipped with "sparse files aren't supported yet".
- **L5.** A pick index past the list is counted as skipped ("it isn't in
  the archive").

## 13. A2 as built (2026-12-22): the window

- `src/model.rs`: `Listing` holds each entry's checked parts.
  - `rows(at)`: folders first, natural order (`file2` before `file10`),
    folders implied by deeper names. Refused entries come last at the top,
    with their reason.
  - `pick(at, chosen)`: rising indexes, a folder taken whole, refused
    entries never picked.
  - `file_at`, `totals`, `size_words`.
- `src/ui.rs`: `ArchiveView` and `Run`.
  - A header with `AppMark` `ARCHIVE`, the archive's name as its title,
    Open and Back as quick access, and **Extract** as the one accent CTA
    (disabled while busy or with nothing open).
  - A path bar of crumbs, the list (icon, name, size or item count, date),
    a band for progress with Cancel and for results with Close, the
    status bar ("N files · size · packed"), and the command palette.
  - Names on screen show controls and bidi controls as U+FFFD.
  - Keys: Ctrl+O, Ctrl+E, Ctrl+A, arrows, Enter (into a folder),
    Backspace (up), Escape (cancel or close).
  - Extract takes, in order: the selection; else the folder you're in;
    else everything.
  - The result band names what didn't finish and why (AR-M1).
- `src/bin/atrium-archive.rs`:
  - The worker thread holds one decoder session per archive
    (`atrium_worker::system("archive")`, 30 s silence, `MAX_ANSWER`). It
    lists page by page, refusing pages that go backwards or run past
    1,000,000 entries.
  - It extracts with the session as the `Source` and sends progress;
    Cancel sets the flag.
  - Archives come from the document channel (Files) or the picker. The
    destination is a picked folder, and a read-only one is refused with
    words.
  - Picker descriptors are taken as their message comes and dropped
    unless they answer the open request.
- `atrium.toml`: `graphics`, `network = "none"`, `decoders = ["archive"]`,
  `embeds = ["picker"]`, 512M. It opens zip, tar, gzip, xz, zstd and
  bzip2 in view mode; atrium-types gains `application/x-bzip2`. Files'
  default for these types is unchanged, so Archive is an "Open with"
  choice until a VM run.
  - `tests/manifest.rs` checks it is valid with no warnings and asks for
    nothing system-only or restricted. That test caught the `[[opens]]`
    types atrium-types doesn't know.
- `scripts/archive-bundle.sh` installs Archive, after
  `archive-decode-bundle.sh`.
- 6 + 6 + 5 + 1 host tests in the app (model, extract, window,
  manifest).
- Not yet: Open one file and packing (A3); a run on frescod and in a VM.

### 13.1 A2 review (2026-12-22, `docs/reviews/2026-12-22-archive-design-review.md`, A2 section)

- **A2-M1** (the picker handed over folders only on removable sticks, so
  Extract couldn't reach Documents): new picker kind `NewFolder`
  ([limen.md](limen.md) picker table, [scrinium.md](scrinium.md) §4).
  - `limen::picker`: `Kind::NewFolder`, `Filter::new_folder(name, origin)`
    (name rules as Save, no extensions), `ToParent::NewFolder { name }`,
    both appended so older wire values keep their numbers.
  - limend records the parent's `Open(NewFolder)` per embed and takes
    one `NewFolder` back, with a descriptor, only then:
    `fdpass::check_new_folder` (a directory, read-only, nothing in it but
    `.` and `..`, listed through a fresh `openat(".")`) and
    `fdpass::narrow_new_folder` (Capsicum rights to make and write
    beneath it). A directory never passes with `File`.
  - Scrinium: `Outcome::NewFolder`, chosen where Save would be (only
    folders shown, "Make folder"); `fs::create_new_folder` makes it
    numbered (`photos (2)`), never through a link, opens it
    `O_DIRECTORY | O_NOFOLLOW`, records `atrium.origin`, hands it over,
    and removes it again if limend refuses.
  - Archive: `extract::Target { NewFolderIn, Folder, File }`. Extract asks
    for `NewFolder` (origin "Archive: from photos.zip") and fills it
    through a duplicate of the descriptor; a lone `.gz`/`.xz`/`.zst`/`.bz2`
    asks for `Save` and writes into that file, left empty on failure.
    The stick-folder path is gone from Archive.
  - Tests: limend `a_new_folder_comes_back_once_empty_and_only_when_asked`
    (mutants: skipping the asked check, counting entries wrongly, both
    caught), fdpass `only_an_empty_directory_passes_as_a_new_folder`,
    Scrinium `a_new_folder_goes_where_a_save_would`,
    `a_new_folder_is_empty_open_and_never_an_old_one`, Archive
    `into_the_pickers_new_folder_and_new_file`.
- **L1**: moot (no `/media` folder is opened any more).
- **L2**: `list()` takes a page only when it is non-empty and `next` is
  exactly the count so far.
- **L3**: on close the window cancels, then waits up to 2 s for the
  worker, so a part file is removed.
- **L4**: an unknown format is refused, never taken as zip.

## 14. A3 as built (2026-12-22): packing

- `src/pack.rs`: `pack(inputs, format, out, cancel, progress)`.
  - `PackFormat::Zip` (deflate) and `PackFormat::TarGz`. Not `.tar.zst` as
    §3 planned: the Rust zstd encoder panics on a write error, so a full
    disk would end the app. `.tar.gz` opens everywhere.
  - `Input::File { name, file }` (a picked descriptor) or
    `Input::Folder { name, dir }`. Top-level names are made unique
    (`a.txt 2`); at most 1,000,000 items and 64 levels.
  - Folders are listed through their descriptor; each child is looked at
    with `statat(SYMLINK_NOFOLLOW)` and files opened
    `O_NOFOLLOW | O_NONBLOCK`, then `fstat` must say regular file. Links,
    devices, pipes and sockets are left out and named in `skipped`.
  - Bytes are read with `pread`, checking Cancel per chunk; a file that
    grows or shrinks while read fails the archive.
  - On any failure or Cancel the output is truncated to empty, so nothing
    half-made looks whole.
- The window: **New** in quick access and Ctrl+N (zip), "New .tar.gz
  Archive…" in the palette. The picker for files (`multiple`, read-only),
  then the picker's Save for the archive (origin "Archive"); progress
  band with Cancel; the result names how many files and what was left out.
- Tests: `tests/pack.rs` (both formats read back through the real
  decoder, links and FIFOs left out, duplicate names; Cancel leaves an
  empty file), `new_archive_asks_for_files_says_progress_and_what_was_made`.
- Not yet: Open one file (A4), packing folders from your own places
  (a Files "Compress" action), 7z read; a run on frescod and in a VM.

## 15. A4 as built (2026-12-22): Open one file

- A double-click (or Enter) on a file row: `Effect::OpenEntry { index,
  name }`; the band says "Opening “x”…", then "Opened “x” in App" or why
  not. Refused rows never open.
- The worker reads the entry through the decoder session into
  `limen::fdpass::sealed_file_with` (sealed against shrink, grow and
  write), refusing past 256 MiB, longer or shorter than listed, or a
  wrong CRC, and checking Cancel per chunk. Nothing touches the disk, so
  there is no temporary to clean up (the spec's private temporary is not
  needed).
- The name handed over is the last part only, with controls and bidi
  controls as `_`. `portcullis_ipc::open_attachment` is now the shared
  client of `OpenAttachment` (Mail's `open_in_app` calls it too).
- `open-attachments` is system-only and not person-grantable, so Archive
  is now granted `--system` by `scripts/archive-bundle.sh` (which checks
  the grant names the installed manifest) and has no console; it has no
  command of its own (§7). `tests/manifest.rs` asserts that is the only
  system-only capability.
- Tests: `a_double_click_on_a_file_opens_it_and_says_where`. The memory
  file and portcullisd's side are for the VM run.

### 15.1 A3 review (2026-12-22, design review file, A3 section): no Medium

- **A3-L1**: `narrow_new_folder` no longer grants `CAP_FCHMOD` (files
  made beneath inherit the rights, so a compromised Archive could have
  set a setuid bit on its own file in the person's folder). Extract makes
  each part file with its final mode (0644 or 0755) in the `openat`, and
  never calls `fchmod`. App-jail mounts are `nosuid` (jaild
  `resolve_mounts`); the person's home volume itself is a VM check.
- **A3-L2**: FreeBSD-only limen test
  `a_narrowed_new_folder_reaches_nothing_above_it` (`../outside`,
  `/etc/passwd`, a link `in -> ..` then `in/outside` all `ENOTCAPABLE`;
  `a/b` works; `fchmod 04755` refused), for the VM run.
- **A3-L3**: the item bound is over the whole walk: every top input and
  every listed name (left out or not) counts, and a listing is cut when
  the walk's count plus its names would pass it (`pack_bounded`; test
  `the_item_bound_is_over_the_whole_walk_not_each_folder`).
- `.tar.zst` dropped, recorded in §3.

### 15.2 A4 review (2026-12-22): A4-M1 taken in

- **A4-M1**: Open never worked: the press was read after Pergola had put
  it back (`with_activation` holds it only during dispatch), so a zero
  token went to portcullisd. Now the row's double-click handler reads
  `current_activation()` inside the dispatch and Enter's key handler
  reads the raw event's press (`pergola::window::activation_of`, now
  public, since Archive's keys are seen before dispatch). The press rides
  in `Action::Enter { i, press }` and `Effect::OpenEntry { press }`; no
  press, no open (no default token).
- Found by the new test: the row's words and icon took the click
  themselves, so only the row's bare margins answered a click. Each row
  now ends with a transparent hit area over all of it.
- Test `the_press_is_read_while_the_double_click_is_dispatched`
  (dispatched double click on the name gives `Some(press)` and an
  OpenEntry; the same without a press gives None and nothing opens).

## 16. Extract through the picker's steps (2026-12-23)

Found while writing the VM check, before it ran: the picker's new folder
in Documents is made by Files (mode 0755, the person's files group), and
Archive runs as its own uid, which is not in that group (scrinium.md H1).
The kernel refuses every file Archive makes there, even through the
folder's descriptor (Capsicum only narrows; checked with two uids on
Linux, which has the same rule). Coordinator's call, Shankar may change
it: Files makes each file for Archive.

- limen picker: `ToParent::Filling { name, free }` replaces `NewFolder`
  with a descriptor (refused now). The parent asks `ToChild::Fill { id,
  step }` one step at a time (`Folder`, `Part`, `Place`, `Discard`), and
  `Finish` at the end; the picker answers `Filled { id }` (a part's empty
  file with it) or `FillRefused { id, why, taken }`. limend
  (`NewFolder::Filling { pending }`) passes a step only while filling with
  none unanswered, and an answer only for that step; a part's descriptor
  must be an empty regular file open read-write (`fdpass::check_new_part`)
  and is narrowed to write, seek, fstat, ftruncate, fsync and futimes
  (`narrow_part`).
- Scrinium: `fill::Filler` (scrinium.md §4.3a) makes what is asked as
  Files, 0660/0770, never through a link or over a name.
- Archive: `extract::Maker` (folder, part, place, discard, free);
  `extract_into` writes through one. `Local` is the old dirfd code (a
  folder the app holds, tests); `Remote` in the binary sends each step to
  the window's thread (`FillLink`), which holds the embed, sends steps
  (tried again while limend's rate refuses them) and routes answers back;
  when the worker drops `Remote`, the window sends `Finish`. While
  filling, the window waits 1 ms per pass, not 16. The picker's slot is
  hidden once filling starts; the embed stays until `Done`.
- Cost: two picker round trips per file (part, place), one per folder,
  under limend's 256 messages a second each way: about 100 small files a
  second.
- Archive logs counts only (never names) for listing, extract and open,
  for the VM check: "listed N entries (R refused)", "extracted F files,
  D folders, B bytes; S left out, U unfinished", "an entry opened in APP".
- Tests: limen `fill_steps_name_plain_parts_and_parts_look_like_parts`,
  `only_an_empty_writable_file_passes_as_a_part`, daemon
  `a_new_folder_is_filled_through_the_picker_one_step_at_a_time` (replaces
  the descriptor test); Scrinium `fill::tests` (4: made as ours with no
  setuid bit, names never replaced and only our parts touched, nothing
  outside reached through `..` or links, parts removed at the end and
  bounded); Archive
  `through_the_pickers_steps_each_file_is_a_part_then_a_name`.
- A3-L2's FreeBSD test of the narrowed folder went with the folder
  descriptor; the part file's narrowing is checked on FreeBSD in the VM
  run.
- Review (2026-12-23, no High or Medium): an app can make Files do only
  this, inside the one folder the person pressed for. **AF-L1** taken in:
  `plain_name` let format characters through (`invoice\u{202E}fdp.exe`
  shows as `invoiceexe.pdf`), so Fill names must pass `fill_name` (no
  Unicode Cf character, no U+2028/9; `picker::is_format_char`), and
  Archive writes those characters as `_`, so it never sends one (tests in
  `fill_tests` and the extract test). **AF-L2**: a step already waits at
  most 30 s (`STEP_WAIT`), and Cancel is looked at per chunk and between
  entries. The rate is fine for v1; a one-message `Small` step for little
  files is the way if it ever matters.
- The VM run: `scripts/vm-archive-check.sh` PASSED 39/39 on 2026-12-23
  (run 5, main 859bda5cd, amd64 KVM guest; evidence
  `~/atrium-vm/evidence/archive-2026-12-23-run5/` on girivs-ubuntu):
  listing through the decoder, Extract into a new folder in Documents
  that Files makes and fills (files Files' uid, alice's files group),
  open one entry in Image, a `.tar.gz` from Files. The runs found: Files'
  uid must be registered as `org.atrium.scrinium` for limend; a doubled
  `RefCell` borrow panicked at Ctrl+E (d30ebca20); `open-attachments` had
  no portcullisd socket (f5acfcce9); Files' window didn't show the filled
  folder (2da1560a1); the 1 GiB free floor refused every file on a disk
  with 604 MiB free (859bda5cd; the floor is now per disk, AX-M1). A job
  whose disk space can't be read is refused (AX-L3), and a stop for room
  says how much is free and how much is kept.
