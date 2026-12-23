# Archive design review

Reviewed: docs/spec/archive.md at `b3571f17a` on
`claude/project-thread-afs7tj` (proposal, before A0).

The shape is right. The app parses nothing. A one-shot decoder with no
capability, in capability mode, holds only the descriptor. The app
re-checks every name and size and writes with `openat`/`mkdirat`
`O_EXCL|O_NOFOLLOW` under a fresh folder. Links, devices and setuid
bits are dropped, and nested archives aren't opened. There's no RAR,
and every crate goes through licence-audit. No High.

## Medium

**AR-M1. A damaged or cancelled entry leaves a truncated file that looks
whole.** §5 says "never truncates silently", but §4 keeps "what was
written" on Cancel or error. Damaged archives are the common case, so
the file that was being written when the stream broke ends up in the
folder at a plausible size with no sign anything is wrong.
- Write each file as a fresh hidden name (`.<name>.part-<rand>`,
  `O_EXCL`).
- `renameat` it into place only when its bytes reach the declared size,
  and, for zip, match the declared CRC-32, which the app computes itself
  as the bytes arrive. Both values come from the decoder, so this guards
  against damage, not a hostile decoder, and that's the point here.
- On a stop, remove the part file. The band names the entries that
  didn't finish.
- Test: an archive truncated in the middle of an entry, where that
  entry's name never appears in the destination.

## Low

- **AR-L1. Bound the list by bytes as well as by count.** 1,000,000
  entries × 1,024-byte names is about 1 GiB of names, while the app has
  512 MiB, so a crafted list can get the app OOM-killed. Cap the total
  name bytes (say 64 MiB) in the decoder and again in the app, and stop
  the list with words when it is reached. Listing a `.tar.gz` means
  decompressing all of it: bound the list pass by the same 64 GiB
  ratio and the same silence rule, so a tarball of zeros can't keep the
  decoder busy for minutes before anything shows.
- **AR-L2. Mask the modes.** Keep only `0755` for folders and `0755`/`0644`
  for files (the owner's `rwx`, `r-x`/`r--` for group and other).
  Group or other *write* from an archive has no use in a person's
  folder; bsdtar run as non-root does the same (umask).
- **AR-L3. Collisions between kinds.** "A name that repeats gets
  `name 2`" covers file/file. Say what happens when a file `a` is
  followed by `a/b` (or the other way round): the later entries' folder
  becomes `a 2/`, and every entry under it is mapped the same way, with
  a test. Without that rule, a mkdirat EEXIST mid-job is an error path
  nobody tested.
- **AR-L4. The new folder's name comes from the archive's name.** That
  name is a single component: strip `/`, NUL and controls, leave out a
  leading `.`, and cap it at 255 bytes. Stripping the extension can leave
  it empty (`.zip`), so fall back to "Archive".
- **AR-L5. Open one file.** Hand the opener a read-only *descriptor*,
  never the temporary's path, and remove the file as soon as the opener
  has it, not when the window closes. The entry's name (that is, the
  archive's author) picks which app opens it, so it goes through the
  same Files "open with" rules as any file. A bundle or manifest opens
  only through Opifex's install sheet, which shows the signature. The
  title says "from <archive>". The temporary is in Archive's own app
  data, in the persona's key group, which is correct.
- **AR-L6. The password goes only to the decoder**, as stated. Also hold
  it in a zeroized buffer in the app, never in the window's text model
  after it is sent, and never in the "last destinations" data.
- **AR-L7. Packing reads the picked folders** through the picker's
  folder grant. Walk them with `openat(O_NOFOLLOW)` and `fdopendir`,
  store links as links (as stated), and skip FIFOs and devices with
  words, because opening a FIFO blocks. Bound the walk (entries, depth)
  as for extraction.

## §9

Q1: (a), the Rust crates. The app's re-check is the real defence either
way, and memory-safe parsers make a takeover of the decoder much less
likely. Q2: (a) is fine for CLI parity. The workspace's bsdtar already
refuses `..` and absolute paths unless `-P` is given, and doesn't
restore setuid as non-root; that's worth one line in §7. Q3: (a) is
fine, because packing parses nothing untrusted.

## A0 the decoder (`6f6e65063`, atrium-archive-decode)

The review was taken into the spec at fac567901. Tests pass (6 + 9).

**read()/walk() state, as asked.** I don't find a stale chunk. Each walk
has its own `sync_channel(1)` pair, and replacing `o.reading` drops the
old receiver, so the old thread's next `put.send` fails and it exits.
Nothing from it can reach the new channel. Moving to the next entry
needs `r.ended`, and the walk is then blocked in `wants.recv`. Skipping
forward within an entry (`at > r.at`) restarts and passes over the
bytes, which is correct if slow. A thread outlives its session only by
the one `fill` of `CHUNK` it is in, which the budget bounds, and the
process is one-shot anyway. The zip walk shares one budget across
entries, and the zip crate checks CRC at EOF, so a damaged entry fails
rather than ending short. Good.
- **A0-L1.** Each restart gets a *fresh* `out_budget`. The app drives
  restarts, so this is bounded by what the app asks. Still, keep one
  budget for the session (an `Arc<AtomicU64>` in `Opened`) so the "1000×
  the archive" bound holds per archive, not per walk.

**detect() on tiny or odd input** is fine. Fewer than 6 bytes falls
through to "isn't an archive". A lone stream's tar peek is
budget-limited to 1 MiB, and its errors mean "not a tar".
- **A0-L2.** It misses zips with a prefix (self-extracting, or `PK`
  not at 0): `ZipArchive::new` finds the end record on its own, so try
  it as a last resort before giving up. It also misses v7 tarballs with
  no `ustar` magic. Both are Low, and the words should say "can't tell
  what this is", not "isn't an archive".

**A0-L3. GNU long names and pax headers are read whole.** tar 0.4.47's
`read_all` reads a longname/pax entry up to its declared size, limited
only by the budget. A `.tar.gz` of about 1 MiB carrying a 1 GiB
longname of zeros passes the 1000× budget and runs into the decoder's
256 MiB limit, so the decoder dies. Because the list is built in one
pass before the first page, nothing is shown. The jail contains it, but
§4's "show what could be read" is lost. Either check the header size
yourself before `entries()` hands it over (walk the raw headers, or set
a smaller budget for each extension header), or build the list
incrementally so that the pages sent before the death survive. Add a
crafted-archive test.

**A0-L4. Names.** `parts` refuses `\u{FFFD}`, and `list_tar` makes
non-UTF-8 names with `from_utf8_lossy`. So every Latin-1 or Shift-JIS
name in an old tarball is refused, where §5 says "shown with escapes".
Send the raw bytes, or a reversible escape, and let the app make a safe
name from it. Separately, `is_control` doesn't cover the bidi controls
(they are `Cf`), so a name with `U+202E` is *written* to disk as is,
and Files will show it reversed. Replace bidi controls in written names
(e.g. with `_`), as the label rules do elsewhere.

Dropping `.` parts instead of refusing them is fine. `a/./b` and `a/b`
then collide, and the dedupe rule (AR-L3) handles that.

## A0 recheck and A1 the extractor (`0e3c2d37e`)

A0-L1 to L4 are fixed: one budget per session, a last-resort zip open,
the bounded `tarwalk.rs` (extension headers at most 64 KiB, data only
streamed or skipped, tar now only a dev-dependency), `%XX` names, and
bidi written as `_`. Tests pass: decoder 8+12, app 2+6. No Medium.

**Your questions.**
- *Placeholder then rename.* This is sound against the hazards that
  matter. Both names are `O_EXCL|O_NOFOLLOW`, `renameat` replaces only
  our own placeholder, and failures remove both. The crash case leaves
  an empty file under the real name, which is exactly the "looks whole"
  problem from AR-M1, now only on a crash. **A1-L1:** prefer
  `linkat(part → name)`. It fails with `EEXIST`, so it reserves and
  publishes in one step: try the next number, then `unlinkat(part)`.
  After that, a crash leaves only the hidden part file. Keep the
  placeholder as the fallback where the file system refuses hard links
  (check Tessera).
- *The cached dir fd* is fine. It names the inode we made and walked to
  with `O_NOFOLLOW`, so if the person's workspace renames or swaps a
  folder mid-job, writes still land in the folder we made and never
  follow a link. The cache is keyed by made parts, and those are unique.
- *Bidi as `_`* is right. **A1-L2:** also replace U+2028 and U+2029
  (line and paragraph separators). They aren't `Cc`, so `parts` lets them
  through, and Files would draw such a name on two lines. Leave
  ZWJ/ZWNJ alone, since emoji and Indic scripts need them.

**tarwalk.**
- **A1-L3.** Data is kept only for kinds `0`, NUL, `7` and `S`.
  Anything else gets `left = 0`, so a member of an unknown kind with
  data (GNU `D` dumpdir in incremental archives, `N`, vendor types) is
  followed by its data being parsed as a header. The checksum then
  fails, the archive reads as "damaged", and the rest of the archive is
  lost. Skip `size` bytes for every kind except `1`, `2`, `3`, `4`, `5`
  and `6` (POSIX says unknown types are read as regular files). List
  those members as `Other`.
- **A1-L4.** GNU sparse (`S`) is stored as data. The stored bytes are
  the sparse map plus the pieces, not the file, so writing them gives a
  wrong file that still passes the size check. pax-format sparse
  (`GNU.sparse.*` keys, `GNUSparseFile.0/` names) does the same through
  `0`. Until sparse is supported, list both as `Other` ("sparse files
  aren't supported yet").

**Extractor, small.**
- **A1-L5.** A `pick` index past the list is `continue`d silently.
  Count it as skipped ("no such item"), or refuse the job.
- Picking a folder entry makes only the folder. The window has to turn
  a folder pick into its entries (A2), so note that in §4.

## A1 recheck and A2 the window (`702e480ab`)

A1-L1 to L5 are fixed. linkat publish, with the placeholder only as a
fallback; Tessera has `vop_link`. U+2028/9 become `_`. Unknown tar
kinds have their data skipped (the `D` test and its mutant). There is
`Kind::Sparse`, and out-of-range picks are counted. Tests pass:
decoder 8+13, app 6+6+1+5.

**A2-M1. The picker hands over only *removable-media* folders.** The
Folder branch of `ToParent::decode` requires `at.starts_with("/media/")`.
Scrinium's `Outcome::Folder` goes through `atrium_media::client::picked`
with a partition (`part`), that is, a Capsa/dispensatord grant on a
stick. So "Extract → pick a folder" can only target a USB stick. It
can't target Documents or Downloads, which is where nearly every
extraction goes. As built, the main action doesn't work for the
ordinary case.
Suggestion (least privilege, and it also removes the `File::open(at)`
path): add a picker kind **`NewFolder { name }`**, next to `Save`.
- The person picks a folder in Scrinium.
- Scrinium makes `<name>` there with `mkdirat`, numbered if the name is
  taken (it already does that for Save: "q4 (2).csv").
- It records the origin and hands over the new folder's **directory
  descriptor** with `EMIT_FD` (limend checks that it is a directory and
  that it is new).
Archive then extracts under that descriptor. It never sees the
siblings, can't write anywhere else in the person's folder, and the "a
new folder, never spilling into what's there" rule from §4 is enforced
by Scrinium, not only by Archive. Keep the `/media` mount route for
sticks if you want it. Test: the descriptor is a directory, it is
empty, and `openat(fd, "..")` is refused or stays inside (capability
mode in the app is optional; `O_RESOLVE_BENEATH` on FreeBSD 13+ is enough).

**picked() routing, as asked.** It's sound. A descriptor is taken with
its own message, a message from another embed has its fd dropped, and
`Spent` stops a second File pairing with a used pick. A message out of
shape drops the fd and keeps the pick open.
- **A2-L1.** On the `/media` route, open `at` with
  `O_DIRECTORY|O_NOFOLLOW|O_CLOEXEC` rather than `File::open`. Today a
  non-directory or a link at that path is opened and fails only later.
- **A2-L2. Listing indexes.** `list()` checks `next > from`, but not
  `next == from + page.len()` (or a non-empty page). A decoder bug that
  overlaps or skips makes the app's index *i* a different entry from
  the decoder's *i*, so bytes would be written under another entry's
  name. That's not a security issue (a hostile decoder can lie anyway),
  but it's a silent corruption path. Refuse a page that doesn't line up.
- **A2-L3. Closing mid-extract** sets `cancel` and returns at once, so
  the process exits with a part file left behind. Wait (bounded, say
  2 s) for the worker to clean up and send `Extracted`, then exit.
- **A2-L4.** `l.format.unwrap_or(Zip)` treats an unknown format as zip
  for the backslash rule. Refuse extraction with no format instead.

The manifest is right: no system-only or restricted keys, `network =
"none"`, the `archive` decoder, and the picker embed. The test for no
warnings is good.

## A2 recheck, NewFolder and A3 packing (`02c46a6a1`)

A2-M1 is fixed as suggested. limend accepts one NewFolder fd per embed,
and only after the parent's `Open(NewFolder)`. It must be an empty
`O_RDONLY` directory, checked with a separate descriptor, then narrowed,
and a directory sent with a File message is still `BAD_FD`. Scrinium
makes the folder numbered, never through a link, refuses `..`/hidden/`/`
names, and removes it with rmdir if it is refused. The mutants are
caught. A2-L2 to L4 are fixed, and L1 is moot. Suites pass: atrium-archive
(incl. pack), limen 45+37+2, scrinium 60+1+3+3.

**Your questions.**
- *Are the rights too wide?* `LINKAT_SOURCE/TARGET` stay: the publish
  step needs them, and with a capability dirfd both ends are beneath it.
  **A3-L1: drop `CAP_FCHMOD`.** Files under the fd inherit its rights,
  so a taken-over Archive could `fchmod` a file it made to `04755`. An
  owner may set setuid on their own file, giving a setuid-to-Archive's-uid
  binary in the person's folder. Archive doesn't need fchmod: create the
  part file with its final mode (`0644`/`0755`, under umask) in the
  `openat`. It is a hidden name until it is linked, so `0600` first
  buys nothing. Also check that the person's home and Tessera volumes
  are mounted `nosuid`, which settles this whatever the rights are.
  Everything else (`FTRUNCATE`, `FSYNC`, `FUTIMES`, `UNLINKAT`,
  `RENAMEAT`, `MKDIRAT`) is what the writer uses.
- *Is Capsicum as good as O_RESOLVE_BENEATH?* Yes, on FreeBSD. A lookup
  relative to a rights-limited dirfd is "strictly relative" even when
  the process is *not* in capability mode. Absolute paths, a `..` that
  climbs above the fd, and symlinks that lead out all fail with
  `ENOTCAPABLE`. Since the Linux host test can't show this, **A3-L2:**
  add a FreeBSD-only test (cfg'd, run in the cross-built limen suite on
  the VM) that narrows a new folder and asserts that `openat(fd,
  "../x")`, `openat(fd, "/etc/passwd")`, and a link `in -> ..` followed
  by `in/x` each fail with `ENOTCAPABLE`, and that `openat(fd, "a/b")`
  works.

**A3 packing** is fine. Inputs are picked read-only fds or stick
folders walked with `statat(NOFOLLOW)` and `O_NOFOLLOW|O_NONBLOCK`
followed by a regular-file `fstat`. `pread` runs from 0 under an `Exact`
size, so a file that shrinks fails loudly instead of padding. Modes
are masked to `0o777` in both the tar and zip writers, and links and
devices are skipped by name. Dropping `.tar.zst` because ruzstd's
encoder panics on a write error is the right call, so record it in §3's
table. **A3-L3:** `MAX_ITEMS` is checked per directory listing, so make
sure `tick()` enforces the 1M total across the walk, as §5 says, and
add a test with two folders whose sum crosses the cap.

## A3 recheck and A4 Open one file (`5321a0f4b`)

A3-L1 to L3 are fixed. `CAP_FCHMOD` is gone and the part file gets its
final mode at `openat`. App-jail mounts are `nosuid`; the home volume is
a VM check. The FreeBSD `ENOTCAPABLE` test is in (cfg'd, to be run in
the VM), and the total item cap is tested. The sealed-file read is
bounded (256 MiB, longer/shorter/CRC checked, Cancel per chunk), the
name is cleaned, and `open_attachment` is shared with Mail. Suites pass.

**A4-M1. The press is read after it has been put away, so Open never
works.** pergola's `with_activation(token, f)` sets `CURRENT` only for
the length of the input dispatch and puts the previous value (None)
back afterwards. `Effect::OpenEntry` is handled after
`window.step_with` returns, outside any dispatch, so
`current_activation()` is `None`, and `unwrap_or_default()` sends an
all-zero token. portcullisd refuses it (which fails closed, so nothing
unsafe happens), but double-click and Enter never open anything. Every
other caller (forum-dock, navigator-ui) reads it *inside* the click
closure. Fix: read the token in the row's click and key handlers, carry
it in `Action::Open { index, press }`, and pass it through `Effect`.
Treat a `None` there as "no press", with no default. Add a headless
test: a dispatched click yields an effect with `Some(press)`, and an
effect produced outside dispatch carries `None` and opens nothing.
(This is also your first question: no, reading it after the step isn't
acceptable, because there's nothing left to read.)

**System grant or person-grantable `open-attachments`?** Keep the
system grant. `OpenAttachment` lets the holder put bytes it chose in
front of any opener app, under a name it chose, with one press. That's
right for Mail and Archive, whose job that is. A person-grantable
version would hand every app a "launch another app on content I
crafted" primitive, which is exactly the path that should stay with
the system's own handlers. The console Archive loses has no use: §7
chose workspace bsdtar as the CLI and Archive has no command. Say that
in §7, so H5's "no console" is visibly a non-cost here.

## A4-M1 recheck (`273eff0aa`)

Fixed. The double click reads the press inside dispatch. Enter is
handled before dispatch, so it takes the raw event's press through
`activation_of`, which is now public. The function is unchanged, and
the token is already in the event it is given, so this widens nothing.
The press is carried as `Option` all the way through, there is no
default token, and a `None` opens nothing. The headless test sends a
real double click through `handle_event_activated`, and it found the A2
row-hit bug as well, which shows the test exercises the real dispatch
path. Suites pass (atrium-archive 6+7+1+3+8). Archive has nothing open
but its VM run.

The row-hit lesson (a hit `Rect` drawn *before* the row's texts loses
clicks to them) should be checked across the other apps' list views.
I'll look at the earlier everyday apps when they are next re-run in the VM.

## Pergola: presses on words (`58030b22e`)

The generic fix is the right place for this. A non-Text node without a
handler still keeps the press, as before; a Text node with its own
handler, or with a clickable ancestor, behaves as before; and the
test covers both the case that falls through and the panel case.

*Is a Text node used to block a press anywhere?* I found none either.
There is one shape where the change does move a press, though: words
inside a `Stack { fill: None }` drawn as an *overlay*, such as a
tooltip, a hint or empty-state line, a drag label, or a banner over a
list. A transparent Stack was already see-through, so before this
change the words were the only thing that kept the press, and now the
press reaches whatever is drawn under the overlay. This is not a
security issue: one window's tree belongs to one app, and embeds are
separate surfaces in frescod. It is a UX trap all the same: a click on
a tooltip's text opens the row under it.
- **PG-L1.** Narrow the fall-through to what the row pattern needs:
  take the node beneath the words only if it is a *sibling drawn
  earlier under the same parent* as the Text node (or that parent
  itself). For the row, that is exactly the hit Rect. For an overlay,
  the content beneath is in another subtree, so nothing falls through.
  Add a test case: text in a `Stack{fill:None}` overlay over a clickable
  row does not click the row.
- **PG-L2.** `dragging` still uses the plain `hit`, so a drag that
  starts on a row's label doesn't drag the row (for example, reordering
  alarms or moving files in a list). Use `target` there too, so press,
  click, hover and drag all agree.

PG-L1 and L2 are fixed in `637c906ca`. Text can fall through only to
an earlier sibling under its own parent; the walk climbs, and fails to
`None` if it never reaches that level. The overlay hint and the drag on
a label are tested, and pergola lib 286 passes. The parent itself isn't
accepted as a fall-through target. That's fine, because a parent with a
handler is already reached by bubbling. Nothing open.

## Extract through Files (`390e450d2`, check `7c42c7a0b`), 2026-12-23

The reason for the change is right. A directory fd can't beat Unix
permissions: Archive's uid isn't in `files-alice`, so every create
returns EACCES. Letting Files make each item keeps the folder Files'
own. Read only, not run. No High or Medium.

**What an app can make Files do.** Within the one new folder the person
pressed for (the `Filling` comes only after `Open(NewFolder)`, once):
- make folders up to 64 levels deep (mode 0770, parent setgid);
- make part files: empty, O_EXCL, 0660 or 0770, with a descriptor
  narrowed to write, seek, fstat, ftruncate, fsync and futimes, so no
  read and no chmod;
- rename or link only parts it made for this embed into plain names,
  never replacing anything;
- discard only its own parts, with at most 16 open and 1,000,000 items.
Every walk is component by component, `O_NOFOLLOW|O_DIRECTORY`, from
Files' own fd of the new folder. If the person drops a symlink into the
folder mid-extraction, Files won't follow it, and a name the person made
is refused, never replaced (your test with `.x.part-9` shows that). So
an app can fill only that folder, only with new things, which is what
the press meant. limend's state is tight too: one pending step, an
answer only for the pending id, an fd exactly when the step was a
Part, `check_new_part` (empty, regular, O_RDWR), and Finish only with
nothing pending.

**AF-L1. `plain_name` lets bidi and line separators through.**
`clean()` refuses `char::is_control` only. U+202E (RLO) and the other
bidi controls, plus U+2028/2029, aren't `Cc`, so an archive entry named
`invoice\u{202E}fdp.exe` becomes a file in Documents that Files shows
as `invoiceexe.pdf`. Archive's own extractor handled this before (A1
review). Now that Files makes the names, Files must refuse or escape
them. Refuse every `Cf` (format) character and U+2028/2029 in
`plain_name`, or have Archive escape them to `%XX` before sending, and
have Files refuse them anyway. Test it with the RLO name.

**AF-L2. A step Files never answers.** If Files stalls, for example on a
slow stick, Archive's Remote maker waits forever with one step pending.
Give the window thread a per-step timeout (say 30 s, then cancel and
keep the parts for cleanup at Finish or drop), and show progress, so a
stuck extraction can be cancelled.

**256 messages a second.** About 100 small files a second is fine for
v1, since a 10,000-file archive takes under 2 minutes, and the per-embed
cap is the right bound. If it matters later, add a `Small { at, name,
bytes ≤ 64 KiB }` step that makes, writes and places a small file in a
single message, which roughly triples small-file speed without a new fd
path.

## VM-run change sets: f5acfcce9, e7635734a, 2da1560a1, 859bda5cd, 4f019eb2d — 2026-12-23

f5acfcce9 (`open-attachments` mounts portcullisd's socket) is fine. OpenAttachment
still checks the caller's manifest, and since b02f7f7df a socket holder can no
longer Launch. e7635734a, 2da1560a1 and 4f019eb2d raise nothing.

**AX-M1 (Medium): 859bda5cd's floor is relative to what is free, so it isn't a
floor.** `room(free, keep)` keeps `min(keep, free/4)`, and `free` is measured
once per job (`extract.rs:250`, `:324`). Each job may therefore use three
quarters of what is left. Extract four archives one after another on the 604 MiB
guest and free space falls 604 → 151 → 38 → 9 → 2 MiB. Two jobs that start
together both see the same `free`. On a guest where the destination shares a
filesystem with the system, that ends in exactly the full-disk failure the floor
was there to prevent.
Fix:
- Derive the floor from the filesystem's size, not from its free space. For
  example, `keep = clamp(f_blocks*f_frsize / 20, 64 MiB, 1 GiB)`. That stays the
  same from job to job and from one concurrent job to another, and a small test
  disk still gets a small floor.
- When an item is refused for space, say so loudly, with the size: "needs N MB
  more free; M MB is kept free for the system".
- Add a test that runs several jobs one after another and checks the floor holds.

**AX-L3 (Low, predates this change): an unknown free space means no limit.**
`free()` and the `:324` path map an `fstatvfs` error to `u64::MAX`, so a failure
of the bound check fails open. Refuse the job instead ("can't tell how much
room the disk has").
