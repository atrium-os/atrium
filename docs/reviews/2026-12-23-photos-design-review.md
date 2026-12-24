# Photos design review (docs/spec/photos.md, 1535e9ea5), 2026-12-23

Reviewer: the everyday-apps adversarial review thread. Ranked High, Medium or
Low. I edited no code.

The shape is right. The files are the library, Photos parses nothing itself,
it is persona-scoped, and it has a CLI. What I'd change:

## PH-M1 (Medium): make `pictures` read-only, and send writes through Scrinium

A person-grantable read-write mount of Pictures hands any app the person says
yes to the power to delete or rewrite every picture. That includes a
third-party "photos" app, and through its console, arbitrary code running as
that app. Files has no trash, so a delete can't be taken back.
- `pictures` grants **read-only**. That is the iOS-style library permission,
  and safe to make person-grantable.
- Photos' Delete and "Rotate as a copy" go through Scrinium with the press's
  activation, the way Save and Delete already do for other apps. So a change
  happens only on the person's own gesture, for the file shown, and Photos'
  compromise or console can't touch the folder by itself.
- If you keep read-write anyway, make the read-write form a separate
  restricted capability (system-installed Photos only), and keep the
  person-grantable one read-only.

## PH-M2 (Medium): derived copies outlive the pictures

Thumbnails are copies of the pictures. A picture deleted in Files, or by
another app, leaves its thumbnail and index record in Photos' overlay until
eviction, and in the backups of that overlay. That is a privacy surprise:
the person deleted it, but a copy is still kept.
- Each walk purges the records and thumbnails of files that are gone, before
  it adds anything.
- Photos' own Delete removes both at once.
- `thumbs --rebuild` starts from empty.
Say in the spec that the backups of Photos' overlay hold thumbnails until
their versions are retired.

## PH-M3 (Medium): the decoder's Meta and Thumb bounds need spelling out

"64 KiB of EXIF" is the APP1 size and nothing more. Bound the parse itself:
- IFD offsets must stay inside the block, and no offset may be visited twice
  (no cycles);
- at most N entries per IFD, at most depth 2 (IFD0 → ExifIFD), and
  `count × type size` is checked for overflow;
- do not parse MakerNote, the interop IFD or the embedded thumbnail;
- Orientation outside 1..8 means 1;
- the date matches `YYYY:MM:DD HH:MM:SS` exactly, is range-checked, and
  otherwise counts as no date; OffsetTime is optional;
- **GPS is never read or returned** (places are out of scope), so no location
  can reach the index.
For Thumb, cap the pixel count (decompression bombs), decode downscaled where
the format allows, and run each job under the worker's memory rlimit and a
time limit. Add a fuzz target for Meta in P0, plus tests for a cyclic IFD, an
overflowing count and an orientation of 9.

## PH-M4 (Medium): album identity

With path + inode, a deleted file's inode can be reused by a new picture, and
the album then silently shows a different, possibly private, picture. Use
`(st_ino, st_birthtime)` as the identity, with the file's generation number if
Tessera exposes one, and the path only as a hint. When they don't match, drop
the entry and say so; never adopt the new file. If Tessera can give a content
id, that is better still for an "exported folder of links".

## PH-L1 (Low): Photos must be instanced per persona

"Work's Photos sees Work's Pictures only" holds only if Photos runs as one
instance per persona, with an overlay in each persona's key group. A Photos
that "runs once for every persona" would put both personas' names in one
index. State it in the manifest section, and have P5 assert it: Work's
overlay index holds none of Personal's file names.

## PH-L2 (Low): names are hostile

Downloads and other apps put files in Pictures, so their names are attacker
text. Strip control characters and bidi overrides, and cut names to a length,
in the grey tile and the inspector. The walk's `O_NOFOLLOW` covers symlinks.
Hard links into Pictures can come only from files-group holders, which are
trusted. Note that in the spec.

## PH-L3 (Low): Delete with no trash

Until Files has a trash, say on the band that the delete can't be undone except
from Backup, or wait for the trash before shipping Delete.

On the questions for Shankar (§7): I'd recommend 1 with PH-M1 (read-only
grant, writes through Scrinium), 2 as recommended (rotate as a copy, through
Scrinium), and 3 as recommended.

## P2, the library walk and index: 313288561 — 2026-12-24

The walk is right where it matters. Every folder is opened by `openat` from
its parent with NOFOLLOW, `statat` doesn't follow links, a record is never
adopted (reconcile matches path, id, size and mtime), and only names of the
thumbnail form are touched. Findings:

- **PH2-M1 (Medium): the stack holds open fds for every pending folder.** A
  folder with 100k subfolders opens 100k descriptors before descending. Past
  the fd limit, every later open is a "refused" folder, and memory grows with
  it. Push `(Rc<parent fd>, name, path, depth)` instead, and open a folder only
  when it is popped. Then at most MAX_DEPTH folders are open at once.
- **PH2-M2 (Medium, for P3): decode by the fd, not the path.** The walk's
  `Found` is a snapshot. Whatever opens a picture for the decoder must
  `openat(parent, name, O_NOFOLLOW)`, `fstat` the fd, and require
  `(dev, ino, birth, size)` to equal `Found` before sending it. Otherwise a
  swap between the walk and the decode could feed a different file under a
  record's identity.
- **Your (1) and (4): bound the work, not just the pictures.** Don't sort each
  folder's names, because nothing needs that order. Sort `found` (at most
  200k) once at the end instead. That removes the up to 1M × 255-byte vector
  per folder. Add a total-entries cap for the whole walk (say 2M), so a tree
  of many 1M-entry folders can't run unbounded, and count it in `left_out`.
- **Your (3) (Low): LRU by atime.** On noatime, atime is the creation time,
  so trim is really FIFO. Keep `last_shown` in the index record, written with
  the index, and trim by that, falling back to mtime. Then the mount options
  don't matter.
- **PH2-L1 (Low):** `Index::load` reads the whole file. Cap it by size first
  (e.g. 200k × 1 KiB) and refuse anything over that.
- **PH2-L2 (Low): `names::shown`.** Also drop U+2028 and U+2029, which
  `is_control` doesn't cover and which break lines; the tag characters
  U+E0001..U+E007F; and U+FFF9..U+FFFB. Add test cases for them.
