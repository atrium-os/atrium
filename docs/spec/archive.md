# Archive (`atrium-archive`, `org.atrium.archive`)

> **Status.** Proposal 2026-12-22, for review and Shankar's answers (§9).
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
| tar, and tar inside gzip, xz, zstd, bzip2 | yes | `.tar.zst` | `tar` 0.4 (MIT/Apache), `flate2`, `lzma-rs` (MIT), `ruzstd` (MIT), `bzip2` 0.6 with its Rust backend (MIT/Apache) |
| a lone `.gz`, `.xz`, `.zst`, `.bz2` | yes (one file out) | no | as above |
| 7z | read (§9 Q1) | no | `sevenz-rust2` (Apache-2.0) |
| RAR | no: unRAR's licence isn't permissive; Files says "Archive can't open RAR files" | no | none |
| encrypted zip | ZIP 2.0 and AES, with a password asked in the window, never kept; ZIP 2.0 is labelled weak | no (later) | `zip` |

Every crate is checked with `scripts/licence-audit.py` before it is added.
No crate does I/O of its own in the decoder beyond the descriptor it is
handed.

## 4. The window

- **Open**: the list of entries as the decoder returned it, folders first,
  a path bar to go into them. A damaged archive shows what could be read,
  and a band says where it stopped ("The archive is damaged after 1,180
  items; those can still be taken out").
- **Extract** (all, or the selection): the picker asks for a folder (the
  last one used is offered first). Archive makes a new folder in it named
  after the archive (`photos`, then `photos 2` if taken) and puts
  everything inside, so an archive can never spill into or overwrite
  what's there. Progress band with Cancel; on Cancel or error, what was
  written stays, and the band says how much.
- **Open one file** (double-click): extracted to a private temporary in
  Archive's app data, then handed to its opener the way Files does
  (Monstrator), read-only. Temporaries are removed when the window closes
  and at start.
- **New archive**: the picker for files and folders, then a sheet: name,
  zip or `.tar.zst`, then Save through the picker. Symlinks inside picked
  folders are stored as links, never followed.
- Keys: Ctrl+O open, Ctrl+E extract, Ctrl+N new, Enter opens, Backspace
  goes up, Ctrl+A select all.

## 5. Bounds on what comes in

Checked in the decoder and again in the app; anything over a bound stops
that entry or the whole job with words, never truncates silently.

- **Names**: UTF-8 (zip's CP437 names are decoded; anything else is shown
  with escapes), at most 1,024 bytes and 64 parts; `\` is a separator only
  in zip; no empty, `.`, `..`, absolute or drive-letter parts; no NUL, no
  control characters, bidi controls shown, not obeyed. A refused name is
  listed with its reason and skipped.
- **Kinds**: regular files and folders are extracted. Symlinks are listed
  and skipped ("links aren't taken out"), as are hard links, devices,
  FIFOs and sockets. Modes keep only the owner/group/other `rwx` bits
  (never setuid, setgid or sticky); times are kept.
- **Writing**: every file is created with `openat` under the new folder's
  descriptor, `O_CREAT | O_EXCL | O_NOFOLLOW`, each folder with `mkdirat`
  and opened `O_DIRECTORY | O_NOFOLLOW`, one level at a time, so no name
  can climb out or follow a link planted earlier in the same archive. A
  name that repeats gets `name 2`.
- **Sizes**: at most 1,000,000 entries listed; each entry's bytes may not
  pass its declared size, and the whole job may not pass the space free in
  the destination less 1 GiB, nor 64 GiB, nor 1,000 times the archive's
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
  `.tar.zst` writer from picked descriptors and folder mounts), `ui`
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
workspace can see. Archive adds no command of its own: its console would
see only Archive's own app data, not the person's files (§9 Q2).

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
