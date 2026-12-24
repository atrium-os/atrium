# Scrinium: the file manager and the system file picker

**Status:** built 2026-11-14 (first cut: removable sticks; home folders only by
configuration). Gate: `scripts/vm-scrinium-check.sh` on the cloud amd64 VM.
**Scope:** the Scrinium app (`scrinium/`), which is two things in one binary:

1. **The file manager.** A Pergola app in its own jail that holds the
   restricted capability `removable-files` and so has every stick, whole and
   read-write, for as long as it runs ([device-assignment.md](device-assignment.md) §4.8, §6.11).
2. **The system file picker.** The provider of Limen's `picker` role
   ([limen.md](limen.md) §2.3). An app asks for a file or a folder;
   Scrinium's window comes up as a sheet over the app's window (§4.4), in
   Scrinium's own process and jail, and only what the user picks reaches
   the app.

## 1. Short answer

- Adding a persona in Settings restarts an open Files window so it can use the
  new persona’s folders. The replacement starts in the usual view.
  See [personas.md](personas.md) §4.1.
- No app sees `/media`. The file manager sees all of it; every other app asks
  the picker and gets one file (an open descriptor) or one folder (a mount of
  that folder alone in its own jail).
- The picker is a **system** role now: limend's catalogue names
  `org.atrium.scrinium` as its only provider, so no app can register to be
  the picker and see what others pick. (limen.md had it as a user role with
  Scrinium as the default; changed, see §7.)
- A file goes back over Limen with a new op, `EMIT_FD`: the picker opens the
  file itself, from its own standing grant, and limend checks and narrows
  the descriptor before passing it on. No root process is in that path.
- A folder goes through dispensatord's new `PICKED` op, which only the
  session's picker (an app holding the restricted capability `file-picker`)
  may call. dispensatord makes the same one-shot grant `GRANT` makes.

## 2. Pieces

| Piece | Where | What |
|---|---|---|
| model | `scrinium/src/browser.rs` | places, folder listing, selection, keyboard, new folder, rename, delete, copy/cut/paste, eject; picker mode with a filter and an `Outcome` |
| file system | `scrinium/src/fs.rs` | listing (folders first, natural order, symlinks shown but never followed), names, copy/move without overwrite (`a copy.txt`, `a copy 2.txt`), size and time text |
| places | `scrinium/src/places.rs` | sticks under `/media` from dispensatord's `media` events (or a 2 s scan), free space by `statvfs`, extra places from `SCRINIUM_PLACES` |
| views | `scrinium/src/view.rs` | the manager window and the picker window, Pergola (`VirtualList` rows, `TextField` for names) |
| binary | `scrinium/src/bin/scrinium.rs` | the manager window, the picker service, the hand-over |
| demo | `scrinium/src/bin/pick_demo.rs` | `scrinium-pick-demo`, an app that asks the picker, for the gate |
| picker protocol | `limen/src/picker.rs` | `Filter`, `ToChild`, `ToParent` with their limits |

### 2.1 Places

The sidebar lists the sticks Scrinium has been given (each `/media/<part>`
in its jail), labelled by size ("16 GB stick") with an Eject button, then any
places from `SCRINIUM_PLACES="Label=/path;..."`. There is no home folder by
default: Scrinium's jail does not hold the user's files, and giving it them
is a separate decision (§8).

### 2.2 The file system rules

- Names: no `/`, no NUL, not `.` or `..`, at most 255 bytes. Non-UTF-8 names
  are skipped in listings (shown later, escaped).
- Symlinks are listed (marked) but never followed: entering one is refused,
  delete removes the link, copy skips it.
- Nothing overwrites: rename to an existing name is refused (a case-only
  rename is allowed), paste picks a free name. A folder is never copied into
  itself. Move is `rename`, else (another stick) copy then remove.

#### Copies between personas

Files gets the source and destination personas from the two places. Paste
shows their chips and the selected names. A disabled direction names the
Files switch in Settings › Personas. With that switch on, Copy or Move in
the sheet authorizes this selection once. Cancel leaves both places alone.
Files reads the switch from portcullisd again on confirmation. The broker
uses the caller’s registered owner and returns only file switches to a
manager with `home-files`.

A crossing creates new inodes in the destination. Files stages a home-folder
copy in that directory, checks its inherited group, sets regular files to
0660 and directories to 2770, and publishes under a free name. A move
removes its originals after publication. The picker stays scoped to the
caller’s places. Neutral media may supply a source. A named persona needs
an assigned destination for export.

The arm64 regression `scrinium/tests/file_crossings.rs` drives the Files
keyboard shortcuts and the sheet button. Its socket fixture covers a
disabled or wrong-kind switch, revocation, cancellation and source
replacement. With `SCRINIUM_TEST_CROSSING_ROOT` set, it uses the live
broker and the existing `home/Documents` and `personas/work/Documents`
fixture directories. Run this mode as the registered Files uid in empty
fixture directories with distinct files groups and a Personal → Work
`files` switch. The test checks bytes, collisions, inode identity,
0660 permissions, the destination group and the reverse-direction refusal.

### 2.3 The manager window

Sidebar of places; toolbar with Back, Up and the path as crumbs; actions New
folder, Rename, Delete (asks first), Copy, Cut, Paste and Show hidden files;
the list (name, size, modified); a status line with the item count and free
space. Double-click or Enter opens a folder.

A double-clicked app bundle (`.insula`, by its bytes) goes to the install sheet
(opifex.md §7.4, 2026-11-18): Scrinium opens it read-only and sends it as a
descriptor with the ask `"SideLoad"` (`scrinium::install`), never a path; the
sheet shows the person what it is and who signed it, and the status line says
what they decided. `removable-files` mounts the sheet's socket for this.

### 2.4 Keys

Up/Down move, Shift extends, Home/End, Enter opens, Backspace or Alt-Up goes
up, Alt-Left back, Delete asks to delete, Ctrl-A all, Ctrl-C/X/V, Ctrl-Shift-N
new folder, Ctrl-E rename, Ctrl-H hidden files, Ctrl-R reload, Escape cancels
an edit (or the pick).

## 3. Trust

Scrinium is system-trusted UI: it decides what an app gets. That trust is
held in three places, each checked by someone else:

- limend gives the `picker` role only to the uid registered for
  `org.atrium.scrinium`, and tells Scrinium the parent's uid (from the
  parent's socket credentials), so an app cannot claim to be someone else.
- dispensatord gives the standing grant only to an app whose installed
  manifest holds `removable-files`, and `PICKED` only to one holding
  `file-picker`; both are restricted capabilities that portcullisd installs
  only with policy approval.
- An app sees none of the picker. Scrinium's window is its own surface,
  placed over the app by frescod as a sheet (§4.4, limen.md §5.1); the app
  cannot read its pixels, send it input, move it, shrink it or draw over
  its frame.

## 4. The picker

### 4.1 How an app asks

```rust
use limen::picker::{Filter, ToChild, ToParent};
let e = embeds.request("picker", token, SLOT)?;          // pergola::embed
embeds.send(e, ToChild::Open(Filter::file(&["txt", "md"])).encode())?;
// then, from embeds.poll():
//   ParentEvent::MessageFd { bytes } + embeds.take_fd()  -> ToParent::File { name, size, write }
//   ParentEvent::Message { bytes }                       -> Folder { at, name, read_only } | Done { files } | Cancelled | Failed { why }
```

`Filter { kind: File | Folder | Save | Workbook, extensions, multiple, write, title }`. Limits:
16 extensions of 16 bytes, a title of 80, 64 files, names of 255; anything
over is refused by the decoder. The app never names a path or a stick.

For a persona-sensitive selection, the app sends `OpenInPersona` with a single read-only file filter and its expected persona. Scrinium requires a matching `ParentPersona` event from Limen before it renders the listing. An absent identity or a mismatch returns a failure, including when the app requests Personal. Calendar uses this request for local calendar imports.

### 4.2 Files

For each picked file Scrinium opens the path itself, `O_NOFOLLOW`, read-only
or read-write as the filter asked, and sends `ToParent::File` with
`EMIT_FD`. limend (limen.md §2.0, §2.3):

- takes a descriptor from a child only for a role whose catalogue row says
  `returns_fd` (today `picker` alone), only once the embed is attached;
- `fstat`s it: a regular file only (no directory, socket, pipe or device),
  opened `O_RDONLY` or `O_RDWR`;
- narrows it with Capsicum to read, seek and fstat, plus write, ftruncate and
  fsync for `O_RDWR`;
- passes it in the same frame as `ParentEvent::MessageFd`.

Then `Done { files }`, and the app detaches. Nothing is mounted in the app's
jail for a file.

When Sheets asks for `Workbook`, Limen identifies the parent. Scrinium
spends the picker's confirmation press through Portcullis and sends the file
directly to a new Sheets jail in the parent's persona. The parent receives
`Done { files: 0 }` after the broker accepts the launch. Sheets review inputs
use ordinary `File` mode. `Save` creates a unique named file in the chosen
folder and sends its writable descriptor to the parent. For Sheets, the request
includes a sealed snapshot of up to 2 GiB. Scrinium syncs it before publishing
the new name with a no-replace rename and returns a session save grant.
Scrinium keeps the last 128 grants. Each pins a directory and workbook inode.
For workbooks within the 2 GiB snapshot limit, a grant records a BLAKE3
digest of the opened bytes. Grant creation and commit verification read the pinned
workbook in positioned reads of up to 1 MiB. Each pass uses a heap buffer
capped at the smaller of the workbook length and 1 MiB. Commit checks the pinned file’s size, modification
time, mode, owner, group and contents. It checks that the selected name still
refers to that inode and that its change time stayed stable during validation
before replacing it. UFS soft updates can advance change time after rename,
even after both directories have been synced. A later change time alone can
therefore coexist with a valid grant. A same-size external write still fails
the content check if the writer restores the modification time. For larger
originals the grant retains the strict timestamp check. Scrinium hashes the
replacement while staging it in 64 KiB chunks and syncs both directories after publication.
On a Tessera-backed target, syncing the staged file commits a generation
with the original workbook at its live name. Rename replaces that entry, and
the directory sync commits the published workbook. VFS forwards these
operations through nullfs grants. The host can read each revision at
`<mount>/.tessera/snapshots/<generation>/<relative workbook path>` while
Tessera retains the generation. Scrinium leaves retention to the filesystem;
the document jail needs only its existing workbook grant. Other filesystems
continue to use their own sync and rename guarantees.

**Browse Versions.** Scrinium keeps up to eight predecessor descriptors per live
workbook save grant on Tessera or a nullfs grant mount. A newly opened grant for the
same live inode can reuse that cache. The host Portcullis service resolves the live
descriptor to its backing Tessera mount and searches recent retained generations for
the same relative path. It refuses symlink traversal and verifies the historical file
against the predecessor descriptor's identity and bytes. UFS has no native history.
On selection the host seals the matched bytes before spawning a new Sheets jail.
This keeps the selected bytes available if Tessera retires the generation during
document startup. Scrinium opens the copy under a name that includes its generation,
with no save grant. Neither application receives a directory from the snapshot namespace.
The cache covers successful Scrinium saves during its session and is cleared when
Scrinium exits.

Hard links, special permissions, filesystem flags and user extended attributes
require Save As. Replacement preserves ownership, mode and supported access ACLs.

**Ownership (2026-11-27).** Scrinium runs as its own app uid and reaches the
person's folders through `files-<user>` (§9), so it cannot `fchown` a new inode
to the person. It stages the replacement with the workbook's group, mode and
ACLs while it still owns it. Just before the rename, under the publish lock and
after the last identity check, it asks portcullisd (`WorkbookOwner`, with the
writable workbook descriptor and the staged one) to give the replacement the
workbook's owner. portcullisd takes the request only from Scrinium's uid and
only when the result grants nothing the writable descriptor did not: the
workbook is open read-write, regular, one link, owned by the session's person;
the replacement is Scrinium's own, one link, on the same filesystem, with the
same group and permission bits, and neither has special bits or flags. It sets
only the uid, keeping the group, and checks the result. A workbook owned by
anyone else (another person, root, a stale app uid) still requires Save As.
Code: `scrinium/src/workbook.rs` (`give_back`),
`portcullis/portcullisd/src/workbook_owner.rs`.
A directory sync error after rename means publication could have succeeded.

On macOS, `cargo test -p portcullisd --lib` in `portcullis/` exercises the
ownership policy and rejects a read-only workbook. The transfer itself needs
root. All four ownership checks ran as root in the November 27 FreeBSD arm64
guest check, which also saved and reopened the workbook in a fresh jail.
The document channel and jaild receive descriptors through `atrium-fdpass`.
FreeBSD sets close-on-exec in `recvmsg`. On macOS the helper sets it
with `fcntl` and returns an error if that fails. The full daemon and integration targets run on FreeBSD.

Known limit: the descriptor is on Scrinium's grant mount, so it stops working
if Scrinium's jail goes, or the session locks, the stick is ejected or
unplugged. That matches §4.8.4's one-shot rule.

### 4.3 Folders: `PICKED`

`PICKED` (dispensatord media socket, op 6): `{part, path, app_uid,
read_only}`. dispensatord:

1. refuses a malformed request (`..`, an empty part, uid 0 as caller or
   target), a stick that is not served (`NOT_FOUND`), a locked or absent
   session;
2. checks the caller is an app of the session's user whose manifest holds
   `file-picker`, else "`<app>` is not the session's picker";
3. checks `app_uid` is an app (not the session's user) of the same user, and
   finds the one jail its processes run in;
4. makes a grant exactly as `GRANT` does (§6.11): that folder alone, owned by
   the app's uid, 0700, at `/media/<part>` in the app's jail, read-only if
   asked. It ends with the jail, on eject, unplug, lock and logout.

Scrinium then sends `Folder { at: "/media/<part>", name, read_only }` and
`Done`. One folder per stick per app at a time: while a grant from a stick is
in the app's jail, a second pick from it is refused `BUSY` ("already has
/media/<part>"); the picker says so.

CLI for tests: `atrium-dispensatord --picked PART PATH APP_UID`
(`PICKED_RO=1` for read-only).

### 4.3a New folders (`Kind::NewFolder`, 2026-12-22)

For an app that fills a folder of its own making (Archive's Extract). The
user picks where, as for Save (only folders shown, button "Make folder",
any writable place, not only sticks). Scrinium makes the folder named as
the app asked, numbered when taken (`photos (2)`), never through a link
(`fs::create_new_folder`), records `atrium.origin`, and says `Filling {
name, free }`; if limend refuses, Scrinium removes the empty folder.

The folder stays Scrinium's (2026-12-23, archive.md §16): the app runs as
its own uid, which H1 keeps out of the person's folders, so a directory
descriptor would let it make nothing there. Instead the app asks for each
step (`Fill`: a folder, an empty hidden part file, placing a finished part
under its name, removing one; [limen.md](limen.md) picker table) and
`fill::Filler` does it: every path walked from the new folder one level at
a time with `O_NOFOLLOW`, folders 0770 (keeping the parent's setgid bit),
files 0660 or 0770, never replacing a name (`linkat`, or an `O_EXCL`
placeholder and `renameat` where there are no hard links), only parts it
made for this embed placed or removed, at most 16 parts open and
1,000,000 items. What the app made is the person's, as a Save is. Parts
not placed go at `Finish` or when the embed goes.

### 4.4 The picker window: a sheet

Shankar 2026-11-14: modal to the app that asked, not to the system. The
picker is a Limen slot of kind `sheet` (limen.md §5.1):

- **The system places it.** 640 x 440, centred across the app's window and
  48 px below its top; the app's slot rect is ignored, so the app can't
  shrink or hide it. It moves with the app's window and has no title bar of
  its own; it can't be dragged. A window smaller than the sheet has it
  hanging past its edges, still centred on it.
- **Modal to that app only.** While it is up, frescod dims the app's window
  (a translucent layer under the sheet), gives the app and its other slots
  no pointer input, and sends keys meant for the app to the sheet. Every
  other app and the desktop work as usual.
- **A frame the app can't draw.** frescod's chrome draws a 2 px frame round
  the sheet in the focus ring's blue and a tag above it, `system:
  org.atrium.scrinium` (the chrome's font has lowercase only). A fake
  picker drawn by an app gets nothing, since the app still can't reach the
  stick, but the frame is what says this one is real.
- Escape or Cancel closes it.

Inside it: title (the app's, or "Choose a file" / "Choose a folder"), a line saying for
which app and whether it may change what it gets, the sidebar of sticks, Up
and crumbs, the list filtered to the extensions (folders always shown), and
Cancel plus Open / Choose folder. Escape cancels.

### 4.5 Show in Files

Any app can ask Files to show the person one of their files (2026-11-25,
first for Navigator's Downloads list): `limen::picker::ToChild::Show {
folder, name }` on a `picker` embed, or `pergola::files::show`.

- The app names one of the person's five folders (`Folder::Downloads`, ...)
  and the file's own name (`plain_name`: no `/`, not `.` or `..`, no control
  characters, at most 255 bytes). Never a path, and never another persona's
  folder: Scrinium uses the persona limend sent (`ParentPersona`), so a Work
  app's ask opens Work's Downloads. No persona: refused.
- Only on the person's press. The app sends the activation token of its
  button press (`press`); Scrinium has limend spend it (`SPEND_SHOW`), and
  limend asks frescod to `CONSUME` it for purpose `SHOW` with the parent's
  uid as presenter. frescod lists `_limen` as `SHOW`'s only broker and takes
  a button press or Enter from the parent's own window, once. No press: the
  ask fails with "Show in Files needs your press", and no window opens or
  moves.
- Scrinium opens a Files window of its own (the file manager, not a sheet)
  on that folder with the file selected, or says in it that the file is not
  there any more. The picker's sheet never comes up.
- The app gets back only `Done { files: 0 }` once the window is asked for,
  or `Failed { why }`. It learns nothing of the folder, not even whether the
  file is there.
- One window per asking app: a second ask moves it. At most 4 such windows
  at once, across apps; past that the ask is refused.
- Ejecting a stick is left to the Files app's own window.
- `ShowAt { folder, at, name, press }` (2026-12-24, for Photos): the same,
  for a file in the folder `at` below, each part a `fill_name`, fewer than
  64; the window walks into it as the person would.
- `Remove { folder, at, name }` (2026-12-24, photos.md §13): Files asks
  the person in a sheet of its own whether to delete that file, showing
  only what it found itself, and deletes only that file on the person's
  press there. Pictures only; `scrinium/src/remove.rs`.

Tests: `show_takes_a_plain_name_in_one_of_the_persons_folders` and
`files_spends_the_parents_press_for_show_in_files_once` (limen),
`show_in_files_opens_the_personas_folder_on_the_file` (scrinium),
`files_is_asked_to_show_a_name_in_a_folder_and_says_only_whether_it_took_it`
(pergola, against limend in process).

## 5. Running it

```
scrinium [--no-window] [--no-picker]
  FRESCO_SOCKET, LIMEN_SOCKET
  SCRINIUM_SIZE=960x600  SCRINIUM_SECS=n  SCRINIUM_OPEN=/path
  SCRINIUM_MEDIA=/media  SCRINIUM_MEDIA_SOCKET=...  SCRINIUM_PLACES="Label=/path;..."
  SCRINIUM_TRACE=1   log a line per change (place, path, entries, selection)
```

At start Scrinium asks dispensatord for its standing grant (`ATTACH_ALL`) if
the media socket is there.

## 6. The gate

`scripts/vm-scrinium-check.sh` (after `vm-automount-check.sh` has set the VM
up), on the cloud amd64 VM with frescod headless and limend: two jails
(Scrinium with `removable-files` + `file-picker`, a notes app without), a
FAT32 stick plugged through QEMU. It checks the `PICKED` refusals, the
manager listing the stick, keys (into a folder, a new folder from the
keyboard that alice then sees on her own mount), Scrinium providing the
picker, the picker in the app's slot, a read-only file pick read through the
descriptor and not writable, a writable pick whose line lands on the stick, a
folder pick mounted in the app's jail as only that folder (50601, 0700) that
the app writes into, and the grant ending with the app's jail. Screenshots
land in `scratch/scrinium/`. **0 failed** 2026-11-14 (TCG, about 20 minutes).
The sheet (§4.4) adds: two presses on the app beside and below the sheet
reach nothing, the picks are made at the sheet's frescod-chosen place, and
Escape typed with the app focused reaches the sheet and cancels.

Setting it up needs: `/usr/bin/env` in the test jails (the script copies
it), and frescod started with `FRESCOD_SLOT_UIDS=0` so that limend, run as
root here, may bind slots (else frescod logs "activation socket: refused uid
0" and the picker never appears). The host needs `dosfstools`, `exfatprogs`
and `libmd-dev` for `vm-automount-check.sh`.

## 7. Changes elsewhere

- limen.md: `picker` is a system role (provider Scrinium); `EMIT_FD` (0x15),
  `ParentEvent::MessageFd`, catalogue `returns_fd`; the picker's messages are
  per item (`File`, `Folder`, then `Done`) rather than one `Picked`.
- device-assignment.md §4.8.6: the picker does not go through portcullisd;
  files come from Scrinium's own grant over `EMIT_FD`, folders over `PICKED`
  gated on `file-picker`. `OPEN` stays root-only and unused by the picker.
- portcullis: capability `file-picker` (restricted, consent "Be the file
  picker: give other apps the files and folders you pick"); it also gives
  the `removable-media/` socket.

## 8. Not yet

- Home folders: proposed in §9, awaiting Shankar's decision.
- "Open with" ([opening-files.md](opening-files.md), proposed), thumbnails, search, drag and drop (Tabula), trash.
- "Always allow for this app" (device-assignment.md §4.8.4), listed in Curia.
- Activation tokens: a pick is a user gesture inside Scrinium's own window;
  dispensatord could also ask frescod for proof (tabula.md §2).
- More than one file per pick is in the protocol and the model but the gate
  only covers one.

## 9. Home folders (proposed 2026-11-15)

The layout around these folders (no user context, per-app data under the
home, workspaces and consoles) is in [homes.md](homes.md).

Asked for by Officina's O5h (recent files), which needs Scrinium to hold
the user's files and to issue bookmarks (officina.md §4.3). Today no app
can reach the user's files: portcullisd runs every app as its own per-app
uid, never the person's (portcullis.md §9.0), and `filesystem = ["~/…"]`
names the app uid's own home, not the person's.

**The folders.** Documents, Downloads, Pictures, Music and Videos, under
the person's own home on the host (`/home/<user>/`), made at first login.
They are the only part of the home Scrinium ever sees; dotfiles and app
state are elsewhere.

**Who may touch them (H1, the choice).**

| option | how | for | against |
|---|---|---|---|
| **A. A files group (recommended)** | each person gets a group `files-<user>`; the five folders are `<user>:files-<user>`, mode 2770 (setgid, so new files keep the group), and files are made 0660. A new restricted capability `home-files` (system apps only, like `removable-files`) makes portcullisd add that one group to the app uid's supplementary groups at launch, and mounts the five folders into the jail. Only Scrinium asks for it. | keeps the per-app uid rule; the kernel enforces it; a small change in portcullisd | files written by the person's own shell need the group and mode (atrium-session sets umask 007 and the setgid folders do the rest) |
| B. Scrinium runs as the person | an exception to the per-app uid rule for one system app | least code | breaks portcullis.md §9.0; Scrinium decodes thumbnails and previews of untrusted files later, so it should be the least privileged, not the most |
| C. Everything through dispensatord | Scrinium holds no permission; every list, rename, copy and open is a request to root | the narrowest app | every file operation becomes IPC to a root daemon: much more root code and slower listings |

**Picking from home.** Files: as today, Scrinium opens the file and hands
the app a Capsicum-narrowed descriptor (`EMIT_FD`), so the app's uid
doesn't matter. Folders: refused for home in v1 ("pick a folder on a stick,
or pick files"), because a folder mount would need the app to hold the
group for as long as it runs. Folder picks from home get their own
decision later.

**Bookmarks (O5h).** Scrinium keeps up to eight Sheets bookmarks in its
private per-person app state. The picker lists the display names and uses
opaque row IDs internally. Each record holds the filesystem identity,
native file handle, and a relative name hint. Personal home exports are
eligible. Persona folders, removable and network media, and files with
multiple hard links are outside this first implementation.

1. Scrinium opens the workbook within its existing home-folder grant.
   Portcullis accepts the descriptor from Scrinium, verifies the backing
   vnode through any nullfs layers, and issues a native file handle with
   `getfh(2)`. It checks the handle through `fhopen(2)` against the selected
   descriptor. UFS supplies its persistent filesystem ID. Tessera supplies
   its volume UUID alongside the native vnode identifier.
2. On selection, Scrinium walks the relative name hint with no symlink
   traversal. When the hint is stale it looks for the inode within its
   current home exports, bounded to 16,384 entries and 32 directory
   levels. Portcullis checks the candidate’s native handle and opens it by
   handle. The file sent to Sheets is the descriptor Scrinium opened
   within its existing scope. A matching name, timestamp, or content
   alone cannot redeem a bookmark.
3. A successful Scrinium Save advances an existing bookmark to the
   verified published inode. Save As records a separate workbook. A
   missing or replaced workbook is reported by name in the picker.

H1 and H2 provide the home exports and descriptor picker. H3 now uses
Scrinium’s application sandbox for bookmark storage and Portcullis for
native identity checks. The Sheets restart gate covers a move, a
byte-identical replacement, and Save through the refreshed grant.

| | decision | recommendation |
|---|---|---|
| H1 | how Scrinium may touch the person's files | A, a per-person files group given by the restricted capability `home-files` |
| H2 | folder picks from home | not in v1; files only |
| H3 | bookmark identity | FreeBSD file handles through Portcullis, stored privately by Scrinium for personal home folders |

