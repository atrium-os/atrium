# Backup (Horreum): proposal

> Status: **proposal, 2026-12-22**, reviewed (§10, no High; taken in),
> engine chosen by Shankar 2026-12-22: sealed Tessera copies (§9.1).
> Nothing is built. The everyday-apps list's last tier-1 app
> ([image-viewer.md](image-viewer.md) §8).

Horreum (a Roman storehouse, where grain was kept safe for later) backs up a
person's data to a disk they plug in, on its own, every hour while the disk is
there, and brings any of it back: one file from last Tuesday, or the whole
persona on a new machine.

## 1. What other systems do, and what Atrium already has

- **macOS Time Machine:** hourly to an attached or network disk, kept hourly
  for a day, daily for a month, weekly until full; browse and restore single
  files; restore a whole Mac from it. Encryption is optional, with its own
  password.
- **Windows File History / Backup:** folders to a drive, versions; system
  image separately. **GNOME Déjà Dup / restic, borg:** encrypted,
  deduplicated repositories of chunks, any target.
- **Atrium has:** Tessera, content-addressed, with an encrypted key group per
  persona (tessera-encryption.md), keyed content ids and a keyed chunker so
  the ciphertext doesn't fingerprint files (§6.1, §6.2), a diff stream format
  with a **sealed** mode that copies ciphertext as it is "for backups to a
  disk or server you don't trust ... built with backups" (§6.3,
  tessera-fs.md §16), commit snapshot records (retention 8) and named pins
  (tessera-fs.md §15), the recovery key that already wraps a copy of the
  master key and is meant to encrypt backups (vestibulum.md §6.1, §6.2), and
  personas as the unit a backup includes or leaves out (personas.md §4.2).
  Send and receive are **not built** (format only).

## 2. The Atrium way

1. **A backup never holds a person's plaintext.** It is the persona's
   ciphertext, copied as Tessera stores it (sealed send). The backup service
   holds no key of the person's, so it is no reader of their files, and a
   lost backup disk is as unreadable as a lost laptop's disk.
2. **Restore needs the person, not the machine.** Each persona's group key
   goes to the disk wrapped by the person's recovery key, so a new machine
   restores with the recovery key alone.
3. **The persona is the unit.** Each persona is backed up, or left out, on
   its own switch; Work can go to Work's disk only.
4. **Least privilege.** Sending is a kernel operation on a pinned snapshot,
   asked for by `horreumd` (own uid, its own jail, no network, no key), which
   sees only ciphertext records; the target disk is mounted for it alone.
5. **Everything the window does, a command does** (`backup now`, `backup
   list`, `backup restore`), as other apps.

## 3. Pieces

| Piece | What it does |
|---|---|
| tessera_fs `SEND` / `RECEIVE` | Kernel: from a pinned snapshot of one persona's domain, the sealed diff stream against the last one sent (HAVE = the target's ids), into a descriptor; and the reverse onto a backup volume. Ciphertext and keyed ids as stored. |
| `horreumd` | Own uid, jailed, no network. Schedules (hourly while a backup disk is attached, and on ask), pins, asks for SEND, writes the stream to the disk's volume (RECEIVE), keeps the versions (§5), unpins. |
| Backup disk | A Tessera volume made by Scrinium's "Use this disk for backups" (Dispensator `FORMAT`, as sticks). It holds per machine, per persona: received snapshots, and the persona's key wrapped by the recovery key (§4). |
| Backup settings and window | A Curia pane: the disk, last and next backup, the persona switches, Back Up Now; and the restore browser (§6). `backup` command for the same. |
| Restore | Single files: a snapshot on the backup disk mounted read-only in Files for that persona (its key is already on the machine). Whole persona on a new machine: Conditor (first-boot) offers "Restore from a backup disk", the recovery key unwraps the persona keys, RECEIVE onto the new volume. |

## 4. Keys

- The persona's group key K_p lives in the persona's Arca and TPM-sealed key
  load (tessera-encryption.md). On the backup disk it is stored only as
  `wrap(K_recovery, K_p)`, written when the disk is first used for that
  persona; Vestibulum does the wrap (it holds the recovery wrap path, §6.1)
  and `horreumd` never sees K_p.
- Arca's keychain database is backed up the same way (vestibulum.md §6.2),
  so passwords and keys come back with the persona.
- Changing the recovery key rewraps the envelope on every disk that is
  attached, and marks other disks "needs your old recovery key".

## 5. Versions kept

Hourly for 24 hours, daily for 30 days, weekly until the disk is 90% full;
then the oldest weekly goes. A version is a received snapshot root pinned on
the backup volume; dropping it unpins, and Tessera's GC frees blobs no other
version holds. A Backup never deletes the newest complete version.

## 6. Bounds and failure

- A send is resumable: the stream is written to the backup volume as a
  pending snapshot and made a version only after its footer checks
  (tessera-fs.md §16.8). An unplug mid-send leaves the last version as it was.
- A full disk refuses the new version and says so; it never drops a version
  to make room for an incomplete one.
- A disk from another machine is shown as "Backups of <machine>", read-only,
  for restore.
- `horreumd` refuses a target that isn't a backup volume (by its header), and
  a source domain that isn't a persona's.

## 7. Build order (after the decisions)

- B0 tessera core: sealed SEND and RECEIVE in userspace core with host tests
  (streams between two images; a tampered record refused; resume).
- B1 tessera_fs ioctls for them on a pinned snapshot, gated by a devfs
  node only `horreumd`'s jail gets; VM test on Tessera.
- B2 `horreumd`, the backup volume format and versions; `backup` command.
- B3 the Curia pane and the restore browser in Files.
- B4 Conditor's whole-persona restore with the recovery key.

## 8. Not in v1

Network targets (an SFTP or S3-style server holding stream files: the sealed
format already fits), backing up non-Tessera machines, backup of apps'
caches (left out by their manifests' `cache` folders), and a system image.

## 9. Decisions for Shankar

1. **Engine.** (a) Tessera sealed send per persona (recommended: no
   plaintext ever leaves the persona's key group; needs kernel send and
   receive, B0-B1); or (b) a userspace file-level backup in restic's style
   (own encrypted chunk repository, any target sooner, but `horreumd` must
   read each persona's files with its key loaded, which breaks the rule that
   system services get EBADF on a persona's files).
2. **First target.** An attached disk only (recommended), or a network
   server too in v1.
3. **Restore key.** The recovery key wraps the persona keys on the disk
   (recommended, nothing new to remember), or a separate backup password.

## 10. Review taken in (2026-12-22, docs/reviews/2026-12-22-backup-design-review.md)

- **BK-M1, the disk's own keys.** A backup disk is a sealed Tessera volume
  whose volume key has, besides the machine's Arca slot, a **recovery slot**
  under the person's recovery key, so a new machine opens it. Every name,
  version list and K_p envelope is inside the sealed layer: a thief sees
  size, fullness and, between two images of the disk, how much changed and
  when; no persona or machine names, counts or version times. A disk from
  another machine goes through the FUSE probe until the recovery key unwraps
  its volume key; after that the kernel mounts it as a trusted sealed volume. One person per disk.
- **BK-M2, the gate is the kernel's.** The SEND ioctl behind the devfs node
  refuses plain mode (it would decrypt), a domain that has no key group (not
  a persona's), and a target that isn't a mounted backup volume; each
  refusal has a test (B1).
- **BK-M3, a disk is chosen by a press.** A disk gets a persona's K_p
  envelope only when the person presses to use it for that persona, bound to
  the disk's volume uuid, with the persona switches kept per disk.
  `horreumd` never adopts a disk on its own.
- Lows: removing a persona crypto-erases its backups (the envelopes and the
  received group); every key generation a kept version still uses is kept;
  stale pending sends are cleaned at the next attach; a disk whose versions
  went backwards (an older image put back) is flagged, not written over.
- The engine and key model stand: sealed send loses no dedupe, and with a
  high-entropy recovery key the envelope is safe (a separate password would
  need Argon2id and a strength floor, one more reason for §9.3 (a)).

## 11. B0 plan: sealed send and receive in the core (2026-12-22, for review)

What reading the core showed, and what B0 does about it:

1. **A group's keys are bound to its volume.** `tessera_group_keys_init`
   derives K_gmeta, K_gblob, K_gid, K_name and K_cdc from GK *and the volume
   uuid*, and every unit's AAD starts with that uuid. Ciphertext copied as is
   to another volume only opens there if the reader uses the first volume's
   uuid. B0 makes the uuid a property of the group: the key-group record
   gains `key_uuid` (16 of its 40 reserved bytes, under the record's MAC;
   zero = the volume's own uuid, so every existing group reads as before).
   `tessera_group_keys_init` takes the group's key uuid. A group received on a
   backup disk, or restored onto a new machine, keeps its key uuid, so its
   ciphertext opens there unchanged and new writes on the new machine use the
   same keys. Nothing else in the volume changes.
2. **The tree is not all in blobs.** Directory manifests name inode numbers;
   the inode records (mode, owner, times, size, content manifest) live in the
   volume's inode table under the *machine's* K_meta. So a sealed send must
   carry them, sealed under the group's keys instead: the sender (the kernel
   in B1, a test in B0) builds an **inode set** from the pinned snapshot, the
   domain's inode records in inode order, cut into chunks of 256 records,
   each chunk a group blob (sealed under K_gblob, keyed id) and the list of
   chunks a new manifest kind `INODE_SET` (also a group blob). A version is
   one hash: that manifest's keyed id. Chunks are by inode range
   (`ino >> 8`), not by count, so a file made or deleted changes one chunk. The stream is then a pure blob
   transport, as tessera-fs.md §16 says, and an unchanged range of inodes is
   the same chunk, so incremental sends stay small.
3. **The stream.** Format version 2, header flag `SEALED`. Its header also
   holds the origin volume uuid, the group record and the domain record (both
   MAC'd under K_gmeta, so the receiver checks them with the key). `BLOB` and
   `MANIFEST` records carry the keyed id, the sealed bytes as stored (nonce,
   ciphertext, tag) and the plaintext length; nothing is opened to send.
   Plain mode (v1) is unchanged and is not used by backups (BK-M2 refuses it
   in the kernel).
4. **Receive checks every record without letting plaintext out.** The
   receiver has the group's key loaded (the persona's K_p is on the machine;
   on a new machine the recovery key brings it). For each blob it opens the
   unit (the AEAD tag), recomputes the keyed id over the plaintext, compares
   it, wipes the plaintext and stores the *sealed* bytes in a pack of that
   group. A swapped, cut or edited record is refused, and so is a record of
   another group or another origin (AAD). The footer CRC and
   `END_TARGET` close the stream; the received closure is checked before the
   version is recorded.
5. **Resume.** Received packs are written as pending; the version becomes
   real only after the footer checks. An interrupted send is resumed by a new
   send whose HAVE set is the ids already received (pending packs included),
   so nothing is sent twice. Pending packs with no version are dropped at the
   next attach (BK Lows).
6. **On the backup volume** received groups are kept per (key uuid, group
   id), so two machines' groups never collide; versions are named pins
   (`backup/<generation>`) on that group's domain.

B0 (core, host tests, no kernel): `key_uuid` with a test that old records
read the same; the inode set builder and reader; sealed stream write and
read; receive into a second image; tests: a stream between two images
restores the same tree (names, modes, contents); a flipped byte, a swapped
blob, a record from another group, a cut stream are each refused and leave
the target as it was; a resumed send sends only what was missing; an
incremental send after a change of one file is small. Plus ASan/UBSan runs
(scripts/core-host-tests.sh).

**Review taken in (2026-12-22, docs/reviews/2026-12-22-backup-design-review.md, no High):**

- B0-M1, inode numbers are the source's. A version is mounted read-only with
  its INODE_SET as a private inode table: numbers resolve there, never in
  the volume's table (test: overlapping numbers across versions and
  machines). A whole restore renumbers: the kernel, with the key, re-seals
  the directory manifests and inode chunks under the new numbers; file
  blobs open unchanged.
- B0-M2, restored records are untrusted: the owner comes from policy (the
  persona's uid), never from the record; setuid, setgid and sticky are
  cleared; device nodes, fifos and sockets are refused; symlink targets are
  bounded (1024 bytes); a version is mounted `nosuid,noexec`. Tests: a
  setuid file of another uid, a device record.
- B0-L2: every stream field is bounded before buffering (record length,
  plaintext length equal to the opened length and at most the largest
  blob, HAVE count); an older domain generation is refused.
- `key_uuid` is immutable and under the MAC (nonces are random 192-bit, so
  two machines sharing GK never reuse one). After restoring for a lost
  machine Backup offers a group key rotation. The domain's salt goes to the
  disk (not secret, needed for the ids).

Questions for review (answered above): is `key_uuid` (group keys portable between volumes)
the right fix, rather than re-sealing on restore? Is 256 records a good inode
chunk (a changed inode resends 36 KiB of records)? Should the domain record
on a backup disk keep its salt (it must, for keyed ids of a salted domain)?

### 11.1 As built (B0, steps 1 and 2, 2026-12-22)

- Step 1 (dcb07896b): `tessera_key_group_t.key_uuid`, `tessera_key_group_key_uuid`,
  `tessera_key_group_set_key_uuid` (seal.c); the kmod derives a group's keys
  with it. The MAC covers it only when set, so old records keep theirs.
- Step 2: `core/src/sealsend.c`, `include/tessera/sealsend.h`. The stream
  header (384 bytes) carries target, basis, origin uuid, generation, id
  algorithm, the group and domain records and a MAC under K_gmeta; records
  are HAS, BLOB (id, lengths, the sealed bytes) and END_TARGET; the footer has
  the count, a CRC and a MAC over the header's MAC, the count and a chain
  hash of every record header and id. `tessera_ss_receive` bounds each
  length before reading it, opens and re-ids every blob, wipes the
  plaintext and hands the sealed bytes to the caller's store, which keeps
  them pending until it returns OK. Inode chunks (`TINC`, by `ino >> 8`)
  and sets (`TISM`), and `tessera_inode_restore_clean` (B0-M2).
  `tests/test_sealsend.c` (both suites, plain and ASan/UBSan): round trip,
  resume, and the refusals of §11; nine planted faults (no id check, no
  header MAC, no footer MAC, no chain, no HAS check, no generation check,
  setuid kept, ...) each fail it.
- Review of steps 1-2 (no High or Medium) taken in: stored blobs are
  pending until the footer, and any failure calls the caller's `discard`
  (SS-L1; a cut right after a valid BLOB leaves nothing); `max_records` and
  `max_bytes` bound a stream, a BLOB the receiver already holds is refused
  as a replay (held blobs come as HAS), and `have` must be O(1) (SS-L2);
  the scratch grows to the largest blob seen (SS-L3); the inode record's
  size and offsets are static-asserted (SS-L4); `tessera_restore_symlink_ok`
  checks a target's real length and NULs (SS-L5; nlink is recomputed when
  step 3 renumbers). Five more planted faults caught.
- Step 3 (host side): `tessera_ss_walk` walks a version's closure (the set,
  its chunks, every inode's content and xattr manifests, chunk lists' data,
  trees, directory buckets and B-tree nodes), opening and re-iding each
  blob it reads and wiping it after; iterative, bounded by `max_nodes`
  (0 refused, as `max_records` and `max_bytes`: a forgotten bound is no
  default). The sender uses it for what to send, the receiver to check its
  closure before a version counts. `tessera_inode_set_find` reads a
  version through its own set (the private inode table, B0-M1). Tests over
  real manifests: the closure is every blob once; a missing data chunk or
  inode manifest fails the check; a set naming another range's chunk, a
  manifest kind no version holds, a blob swapped under another id are
  refused; two versions with the same inode numbers resolve apart.
- Writing a received group into a volume, and reading a domain's inodes
  from one, are the kmod's: it is the only owner of a volume's on-disk
  invariants (tessera-tools/src/bin/import.rs says why), so image-to-image
  send and receive, renumbering on restore and nlink are B1, in the
  kernel, with the VM test.
- Step-3 review Lows taken in (B1 core half): the walk refuses a set whose
  root is missing (ENOENT) or not a directory (ENOTDIR) (W-L1).
  `tessera_version_load` checks a version's tree from its own set only:
  a dangling entry is ENOENT (never looked up in the volume's table), a
  directory with two parents EINVAL, a cycle or an entry naming the root
  ELOOP (W-L2). It recounts nlink from the entries (a record's own count is
  ignored), drops inodes no directory reaches, and ranks the rest;
  `tessera_version_renumber` maps a backed-up number to the restore's
  (root to the target directory, others to `first_free + rank`, dropped to
  0). Flat, two-level and B-tree directories are read alike. The sealsend
  header says that xattrs and ACLs restore only after the cleaning rules
  cover them (W-L3). Seven planted faults caught.
- B1 core, the restore's rewrite (review VR-L1..L3 taken in):
  `tessera_version_restore_record` gives a record as the restore writes it:
  its new number, the recounted nlink, cleaned, a symlink's target checked,
  and a directory's manifest rebuilt in its own shape (flat, 2L buckets,
  B-tree nodes with their keys kept) with the new numbers, each node sealed
  and handed to the restore's store. Devices, fifos and sockets are dropped
  with the entries naming them (`skipped`). `tessera_version_count` is how
  many numbers to reserve besides the root's; the kmod reserves
  [first_free, first_free + count) under flush_mtx in one step before it
  writes anything, and `tessera_version_restore_check` refuses a first_free
  below FIRST_USER, a range past `ino_limit` (at most UINT32_MAX, and the
  kmod passes its walk limit) or wrapping, and a root_to inside the range
  (VR-L1). A kept child without a number is EINVAL, never entry 0. Names: no
  empty, ".", "..", '/', NUL or overlong name (in the load), no name twice
  in a directory (EEXIST, in the rewrite), and every entry's name hash must
  be in the range its bucket or B-tree key routes to (VR-L2). The walk ties
  each reference to the manifest kinds it may name: a file's to inline or
  chunk manifests, a directory's to directory kinds, a symlink's, xattrs',
  a 2L bucket, a B-tree child, a chunk-tree child; a device, fifo or socket
  has none. A blob met before under another reference is opened again for
  its kind, within the walk's bound (VR-L3). New
  `tessera_manifest_dir_btree_inner_key_at`. Eighteen planted faults
  caught; two that survive are checks the load already made (the
  rewrite's kind check, the B-tree key order that the range check
  subsumes).

## 12. B1 plan: the kernel half (2026-12-22, for review)

B1 puts the B0 core into tessera_fs behind one device node. Nothing here runs
until a VM check passes (Shankar's OK for the run).

### 12.1 The node and its sessions

- `/dev/tessera_backup` (root:wheel 0600), made by tessera_fs at load. jaild
  exposes it only in `horreumd`'s jail (a devfs ruleset named in its
  manifest's `backup` system grant; the VM check asks the kernel that the
  rule exists and that no other jail sees the node). Every ioctl below is
  refused (EPERM) on any other descriptor; there is no `vop_ioctl` path.
- A session belongs to one open of the node (`devfs_set_cdevpriv`) and dies
  with it: a killed `horreumd` leaves no half-held snapshot. One send and one
  receive (or one restore) per open, 4 opens at most.

### 12.2 Send

`BK_SEND_BEGIN {volume uuid, domain id, recv session or none}` finds the
mounted volume by uuid, so `horreumd` needs no path into a persona. It
refuses (BK-M2), each with a test:
- a domain with no key group (a system or plain domain): EPERM;
- a group whose key isn't loaded: ENOKEY (nothing is ever sent decrypted;
  there is no plain mode in this interface at all);
- a volume that is itself a backup volume: EINVAL.
It commits, holds that commit's snapshot for the session (GC anchoring as a
held snapshot), reads the domain's inode records from the snapshot's inode
tree, and builds the version's INODE_SET (sealed chunks of 256 records by
`ino >> 8`, then the set) in kernel memory. `BK_SEND_NEXT {buf, len <= 1 MiB}`
fills the caller's buffer with the next stream bytes (header, then HAS or BLOB
records in `tessera_ss_walk` order, then the footer) and returns 0 at the end.
Blobs go as stored: their sealed bytes read from the group's packs, never
opened to send; manifests are opened (in kernel) only to walk. When the begin
names a receive session on the same open, the walk asks that session's
volume whether it holds each id (HAVE in kernel: an incremental send carries
only new blobs, and `horreumd` learns no ids of its own).

### 12.3 Receive

`BK_RECV_BEGIN {backup volume uuid}` refuses a target whose superblock lacks
the new `TESSERA_COMPAT_BACKUP` flag (set only by the backup disk's format)
with EINVAL. `BK_RECV_PUT {buf, len <= 1 MiB}` feeds `tessera_ss_receive`
through an in-kernel queue; the receiver's key for the group must be loaded
(the persona's K_p is on the machine), every blob is opened, re-ided and
wiped, and its sealed bytes go to a new pre-sealed pack add (the bytes as
they came, in a pack of that group on the backup volume, keyed by
(key uuid, group id) so two machines' groups never meet). Packs are pending
under an `__open_xfers` GC root until `BK_RECV_END`, which checks the
closure (`tessera_ss_walk` with every id present), runs
`tessera_version_load` (the tree check), and only then records the version
as a GC root `backup/<generation>` naming the INODE_SET id. Any failure, a
cut stream or a closed descriptor drops the pending packs. A generation at or
below the newest version is refused (rollback, B0-L2). The group and domain
records come from the stream header, MAC-checked with the key.

### 12.4 GC learns versions

A GC root whose pinned hash is an INODE_SET (a new root flag `VERSION`) is
walked with `tessera_ss_walk` (its fetch is the volume's sealed fetch, its
visit marks live) when its group's key is loaded; when it is locked, the
group's packs are kept whole, as GC already does for locked groups. Dropping
a version is removing its root; the next GC frees what no other version
holds. Test: two versions sharing blobs, drop one, everything the other
needs is still there and the rest is freed.

### 12.5 Restore

`BK_RESTORE {backup volume uuid, version id, target dir fd}`: the dir fd comes
from the person (Files' or the picker's new folder, passed to `horreumd`),
so `horreumd` chooses no place in a persona. The target must be an empty
directory on a live Tessera volume, in a domain whose group is the version's
(same group id and key uuid: the same persona, or the persona restored on a
new machine). Then, in this order:
1. load and check the version (`tessera_version_load`);
2. reserve `tessera_version_count` numbers in one step under `flush_mtx`
   (VR-L1), with `ino_limit` the volume's walk limit, and check
   (`tessera_version_restore_check`);
3. copy, sealed and unchanged, every closure blob the target volume lacks
   (pre-sealed pack add again);
4. `tessera_version_restore_record` for each kept record, its rebuilt
   directory manifests published into the target group, the owner from the
   target directory (the persona's uid and gid);
5. write the records and repoint the target directory at the rebuilt root
   manifest in one commit. Until then nothing names the new records, so a
   failure leaves the folder empty and the reserved numbers unused.

Opens are capped across steps 1 and 4 (one `max_nodes` budget, a sysctl,
default 1 << 22). A version is restored as a whole folder; single files come
from the version mount (B3: the INODE_SET as a private inode table,
read-only, `nosuid,noexec`).

### 12.6 Kernel stack

The kmod's stack is 16 KiB and stack overflows have happened before
(#114). `tessera_ss_walk` and the load are iterative; `vr_node` recurses
about 420 bytes a level, so a restore walks at most
`TESSERA_RESTORE_DIR_DEPTH` 8 levels of directory nodes (fanout 32..64:
10^13 names) and refuses a deeper, hand-made tree with ELOOP (host test at
8 and 9 levels).

### 12.7 The VM check (`scripts/backup-vm-check.sh`, `gate.sh`)

On an arm64 Vaahana guest booted on kernel.atrium, with two md-backed
Tessera volumes (a persona volume with a key group, a backup volume):
send, receive and restore a tree, and compare names, modes, sizes and
contents; an incremental send after one file changes is small; each BK-M2
refusal; a cut stream leaves no version and its packs go at the next GC;
restoring twice into two folders gives disjoint numbers (overlap, B0-M1);
a setuid file of another uid comes back owned by the persona without
setuid, and a device record is dropped (B0-M2); the node is absent in
another jail; GC with two versions as 12.4.

### 12.8 Review taken in (2026-12-22, no High)

- **B1-M1, adoption is a kernel fact.** When the person presses to use a
  disk for a persona (BK-M3), Vestibulum writes the K_p envelope and
  registers (key uuid, group id) as adopted on that volume, under its VK
  (`BK_ADOPT`, Vestibulum's uid only, not on the node). A copy names the
  group, and is refused (EPERM) unless the target volume has adopted it; the
  source's group must be the same. So HAVE is answered only from the
  person's own backup of that group (keyed ids differ across groups anyway).
- **B1-M2, the stream doesn't pass through `horreumd` in v1.** `SEND_NEXT`
  and `RECV_PUT` go; one `BK_COPY {source volume uuid, domain, target
  volume uuid}` runs send and receive in the kernel (the stream format
  between them, in kernel memory, so receive's checks run as written and a
  network target later reuses it). `horreumd` drives and waits; it never
  holds stream bytes. `BK_COPY` returns after a bounded slice (EAGAIN with a
  cursor kept in the session) so no ioctl holds locks long.
- **B1-M3, restore authority.** The target dir fd is single use (consumed
  by `BK_RESTORE`, accepted only with CAP_FSTAT (was CAP_LOOKUP; RS-L3) limited by
  Capsicum before it is passed), the target must be owned by the persona's
  uid, and uid and gid come from the persona (the domain's owner), never
  from the directory or the caller. The VM check keeps the at-rest rule:
  `horreumd`'s own `openat` on that fd gets EBADF.
- **B1-L1, retention while locked.** Versions are retired only while the
  group's key is loaded (GC can then free what no other version holds); a
  locked group's packs are kept whole, and a full disk asks for the
  person's unlock rather than stalling quietly.
- **B1-L2, sessions end.** A session holds its snapshot for at most 1 hour
  and 5 minutes idle; the INODE_SET is built chunk by chunk as the copy
  walks (no whole-domain buffer).
- **Generation.** `BK_COPY` reads the target's newest version of the group
  itself, sends against it and refuses a snapshot at or below it.

### 12.9 As built

- Step 1: `TESSERA_FEATURE_BACKUP` (format.h; `tessera_format_opts_t.features`,
  only that bit passes, host test), set by `TKEY_FORMAT_BACKUP` (only with
  `TKEY_FORMAT_RECOVERY`) and `mkfs-tessera --sealed --backup`.
  `TESSERA_IOC_GROUP_ADOPT` (keyring.h; unjailed root, only on a backup disk)
  makes a group record for keys derived with the given key uuid, through
  the same `tessera_fs_group_make` as GROUP_CREATE. `/dev/tessera_backup`
  (tessera/backup.h: COPY, LIST, RETIRE, RESTORE) answers unjailed root or
  a jail with `allow.tessera_backup`, at most 4 sessions (one per open,
  cdevpriv), each ending after 1 hour or 5 minutes idle (ETIMEDOUT); the
  four operations answer EOPNOTSUPP until steps 2 and 3. `sealsend.c` is in
  the kmod's sources. Checked here against upstream FreeBSD headers
  (`clang -fsyntax-only`, arm64); not yet built with make.py or loaded.
- Step 1 review (no High) taken in: unjailed root may use the node only
  with the loader tunable `kern.tessera.backup_host=1` (the VM check sets
  it); the node is root:wheel 0600 on the host and horreumd's jail's devfs
  ruleset gives it group `_horreum`, mode 0660, so horreumd runs as its own
  uid (K1-M1, B2 with jaild; the VM check opens it as `_horreum` and fails
  as another uid in that jail); an adoption logs the volume and key uuids
  in full. Owed with step 2 (K1-L1): an expired session's holds are released
  from a callout and at the next open and GC, not only at its next call.
  The press stays Vestibulum's to check (a spent token bound to the disk
  uuid); the kernel's binding is that the GK must be in the keyring under
  the backup volume's uuid, which only arcad loads after unlock.
- Step 2, first half: versions are GC roots in inode 1's GC_ROOT_LIST
  (tessera-fs.md §15, now with entries that `tessera_manifest_gc_root_at`
  reads and checks, and a VERSION flag), named
  `backup/<group>/<generation>` (16 hex digits each,
  `tessera_version_name`). GC's pass 1 walks each VERSION root after the
  snapshots: the set, its chunks and every record through the same record
  walk as live inodes. A version of a locked group, one whose set or chunk
  won't open, and one holding a record of a domain outside its group keep
  the whole group's packs; a damaged list or name aborts the pass.
- Step 2a review (G-M1..M3, no High) taken in: a version's set and chunks
  are fetched only from its own group's packs (`tessera_fs_fetch_group_blob`,
  which answers ENOENT for a pack of any other group or of the volume key),
  and its records are walked in that group, not in the group their quota
  domain names on the backup volume (that id is the origin's). Leaf-trust
  and the erased-group shortcut are off for version records. A set or chunk
  the group's packs don't hold aborts the pass; records of more than one
  quota domain keep the group whole. Owed with the copy: HAVE and the
  already-held check of the pack add go through the GC barrier
  (`tessera_fs_gc_note_hash`), so a blob dead at the GC snapshot is never
  answered held during a pass (G-M3); and a group erase removes that
  group's VERSION roots in the same commit.
- Step 2c, BK_COPY, LIST and RETIRE (kmod, after the core list helpers
  `tessera_gc_roots_edit`, `tessera_gc_roots_drop_group` and
  `tessera_version_roots`, host-tested with planted faults). BK_COPY starts
  one worker thread owned by the session (first call EAGAIN; later calls
  wait up to a second; closing the descriptor cancels and waits for it, so
  nothing it holds outlives the session, which also covers K1-L1: holds
  live only as long as the worker, which stops at the session's hour). The
  worker:
  1. checks: source not a backup disk, disk is one, same hash algorithm;
     the domain has a key group and a root (EPERM otherwise); the group's
     key is loaded on both (EACCES; FreeBSD has no ENOKEY); the disk has a
     group record with the source's key uuid and suite (EPERM); the disk's
     kept domain record for the group has the same salt and dedup policy
     (EINVAL) or is made now (fresh local id, root 0, MAC'd under the
     group; restore and loads need its id key, and the backup volume's
     own records never point at it).
  2. protects the group on the disk (`bk_recv` slot, taken under the flush
     gate): a GC pass keeps every pack of a group being copied into, and
     after the copy until a pass froze roots at or after the commit that
     recorded the version (`tessera_gc_scan.generation`); a pass started
     before the slot was taken sees the copy's HAVE answers in its touch
     filter (`tessera_fs_gc_note_hash`, G-M3).
  3. commits the source and holds that commit's snapshot (`bk_hold`):
     retention skips a held snapshot while the count is within
     max_retention, as the min-age floor does; past it, or when GC retires
     it by name, the hold is broken and the copy fails ESTALE.
  4. refuses a generation at or below the disk's newest version of the
     group (EALREADY), here and again under the root list's lock at the end.
  5. reads the domain's records from the snapshot's inode tree and computes
     each 256-record chunk's keyed id only (no whole-domain buffer); the set
     is sealed and kept. A chunk is made again from the snapshot when the
     walk reaches it, and must come out with the same id.
  6. walks the closure over the source (`tessera_ss_walk`): an id the
     disk's overlay or index places in a pack of the group (front opened,
     index hit) is not copied; any other is read sealed from the source
     group's packs (`tessera_fs_fetch_group_blob` raw), opened and re-ided
     (`tessera_ss_open_blob`), and written as it was into a pack of the
     group on the disk (up to 8 MiB / 1024 blobs a pack, pending until the
     commit). The ids met are kept by their first 16 bytes, at most
     `kern.tessera.backup_max_nodes` (2^21).
  7. commits the disk and loads the version back from the disk alone
     (`tessera_version_load` with fetches from the group's packs there).
     If an id is missing (a held blob a failed copy left without its
     children), the walk runs once more going into held blobs too, then
     loads again.
  8. records `backup/<group>/<generation>` as a VERSION root in inode 1's
     GC_ROOT_LIST (inode 1 made on first use, S_IFREG 0600, nlink 1, uid 0),
     commits, and stamps the protection's generation.
  Deviation from §12.8 B1-M2: the stream format isn't used between the two
  halves, since both are this kernel and every blob is still opened and
  re-ided before it is kept; `tessera_ss_receive` stays for a network
  target. Known costs: a manifest the copy writes is read twice from the
  source (once to copy at its visit, once when the walk opens it), and an
  incremental copy still opens every manifest of the version (the walk
  re-checks the kind of a held one) though no unchanged data. A failed
  copy's packs are named by no root and go at the next GC pass after its
  slot is released. BK_LIST (no key needed) gives a group's versions
  newest first, at most 4096; BK_RETIRE drops one root, only with the
  group's key loaded and never the newest (EBUSY). GROUP_ERASE on a backup
  disk first drops all of the group's VERSION roots in their own commit,
  so no root names a group about to lose its record, and skips the kept
  domain's missing root. Checked here with `clang -fsyntax-only` against
  upstream FreeBSD headers; not built with make.py, loaded or run.
- Step 2c review (C-M1, no High) taken in: the GC apply, under the gate
  copies take their slots under, reads the slots again and spares every
  dead candidate pack of a group with a slot (`struct dead.group`), so a
  "held" answer given after the touch filter looked can't be followed by a
  free of that pack. A broken hold's message says in plain words that the
  backup restarts; a failed copy's slot is released at once, so its
  pending packs go at the next pass. The disk's kept domain record (root
  0) takes no writes (`tessera_fs_wctx_domain` answers EPERM), and nothing
  can join it (domain ioctls need a root directory). Each load-back logs
  how many ids the disk lacked and the first.
- Restore needs the records' links rewritten too:
  `tessera_version_restore_record` now renumbers a directory's
  `parent_dir_inode` (the root's comes from the caller, other kinds get 0)
  and sets every record's quota domain to the target's (host-tested,
  planted faults caught).
- Step 3, BK_RESTORE (kmod, `tessera_bk_restore_*`), as §12.5 with these
  choices. The descriptor must carry only CAP_FSTAT (RS-L3, below)
  and is closed in the caller's table by the first call (a copy made with
  dup before the call stays open: single use binds this session only). The
  folder must be a live directory, not a domain root, in a domain of the
  version's group whose key uuid is the one the disk adopted, owned by the
  domain root's uid; owners of the restored records are the domain root's.
  The version's ids are keyed by the origin domain's salt, so the target
  domain must have the same salt and dedup policy as the disk's kept record
  (EINVAL otherwise): a restore into the same persona works; one onto a new
  machine needs that machine's domain made with the backup's salt, a later
  step. Order: the closure is walked over the disk and each blob the target
  lacks is copied sealed, unchanged, into a pack of the group on the target
  (HAVE answers kept as for a copy: touch note plus a bk_recv slot on the
  target); the target is committed and the version loaded from the target
  alone, so every id the records name is there (a load that finds one
  missing walks again in full); numbers are reserved in one step under
  flush_mtx (ino_limit UINT32_MAX); records are rebuilt into memory (one
  array of the version's size) with the rebuilt directories in a pack; then,
  with the folder's vnode locked, it checks again that the folder is empty,
  charges the domain's quota for the files' sizes, and under the gate puts
  every record and the folder's own (its mode and birth time kept, gen + 1);
  the name cache under it is purged and the target committed. Known costs:
  the set and its chunks are copied to the target too (named by nothing
  there; one chunk per 256 records), and a failed record put inside the
  final gate leaves the records put before it unnamed (logged; EIO).
  `kmod/tessera-backup.c` drives the ioctls for `scripts/backup-vm-check.sh`
  (19 checks after the review: copy twice with fewer blobs the second time, list, GC on the
  disk, retire, the three restore refusals, restored bytes and cleaning,
  remount, GC on the source). Syntax-checked only; not yet run.
- Step 3 review (no High; B1-M3 met) taken in. RS-L1: the folder's
  own record is put last, and a put that fails takes back every record put
  before it, still under the gate, so no commit sees them (the reserved
  numbers stay unused). The VM check drives this through the test sysctl
  `kern.tessera.backup_restore_fail_at`. RS-L2: a restore over
  `kern.tessera.backup_restore_max_bytes` (default 256 MiB, counting the
  version's arrays and the rebuilt records) is refused up front with ENOMEM.
  Records are not put in batches before the one gated commit, because a
  commit in between would make unnamed records durable. The VM check also
  shows that a dup of the folder's descriptor made before the call can't
  open or stat a restored name (ENOTCAPABLE; RS-L3: the descriptor must
  carry only CAP_FSTAT, since the kernel works on the vnode and needs no
  lookup right, so a kept copy learns nothing of what is restored), and it should run once on a WITNESS
  kernel (vnode lock, then the gate, as in vop_mkdir). On a new machine the
  persona's domain is to be made from the disk's kept record, its salt and
  policy MAC-checked in the kernel, never values from horreumd (later step).
  19 checks.
- First VM run (2026-12-22, Ubuntu box, amd64 KVM) found that BK_COPY
  answered EOPNOTSUPP on every sealed source, because sealed volumes keep
  no snapshots (their roots would need their tags kept). Fixed with the
  coordinator's pick, "a backup-only hold of one commit". No snapshot is
  held: the copy takes a bk_recv slot for the group on the source too, so
  GC frees none of the group's packs while the copy runs. It commits the
  source and, under its gate, copies the domain's records out of the
  committed inode tree into memory (bounded by `kern.tessera.backup_max_bytes`,
  E2BIG). The chunks are sealed from those records twice, once for the ids
  and once in the walk. The bk_hold slots, their retention exception and
  ESTALE are gone. This changes no on-disk format, and sealed volumes still
  keep no history. Cost: the source's gate is held for one pass over its
  inode tree.
  The check's results now go to a file in the guest and are printed twice
  at the end. The host keeps the first whole copy of each, since kernel
  console lines had cut into one.
- Review of the one-commit hold (no High or Medium) taken in. Compaction
  never rebuilds a key group's pack (a comment at
  `tessera_fs_scrub_compact_one`, which already refuses them). The capture
  asserts that it holds the gate. It also reads only committed state: the
  in-memory inode tree changes only in a commit, and a commit packs the
  blobs it names first. It logs how long it held the gate and answers EBUSY
  past `kern.tessera.backup_capture_max_ms` (2000).
  Open (Low): end or refuse a copy when the source falls below a free-space
  floor, because the source slot stops the persona's reclaim for up to the
  session's hour. Later: walk a pinned copy-on-write root without the gate.
- Run 4 (with the walk's new note) found the next refusal. The kmod
  points a fifo (and any device or socket) at the empty INLINE manifest
  that every empty file shares, and the closure walk refused any special
  that names a manifest. A special may now name an INLINE manifest only if
  its body is empty (`W_SPECIAL`, checked on revisits too). Restores still
  drop specials.
- B1 VM-checked: `ARCH=amd64 scripts/backup-vm-check.sh` passed 19 of 19
  on the Ubuntu box (amd64 KVM, 2026-12-22, cd2abe171), on ATRIUM-NODEBUG
  and once on the ATRIUM (WITNESS) kernel, with no lock order reversals and
  no panics. That run also found that the "version recorded" log line
  printed past the end of the unterminated name, which is now fixed.

## 13. B2 plan: horreumd, backup disks and the `backup` command (2026-12-22, for review)

B1 gave the kernel half (§12.9). This step makes it a service a person
uses. It is built as these pieces, in this order.

### 13.1 The disk (dispensatord)

- `FORMAT { part, persona, label, recovery, backup: true }`: as a sealed
  stick (tessera-encryption.md §7.2a), with `TKEY_FORMAT_BACKUP`. A backup
  disk always has a recovery slot (BK-M1). v1 uses the stick's type-3
  recovery code. The person's own recovery key (an X25519 slot sealed to
  arca-store's `recovery_pubkey`, so nothing new to remember, §9.3) comes
  with B4, which is the step that reads it.
- At plug-in, dispensatord reads `TESSERA_FEATURE_BACKUP` beside the
  SEALED bit (a fixed superblock field, `sealed.rs`). It loads the VK as for
  a stick, through arcad `VK_FIND`. The disk is mounted `nosuid,noexec` at
  `/var/db/horreum/<uuid>`, in a root-only 0700 directory, not
  `/media`. It is not listed to apps, not grantable and not in the picker:
  the ioctls name volumes by uuid, so horreumd needs no path into it.
  `Volume` gains `backup: bool`. Only Curia's Backup pane and Scrinium's
  eject see these disks.
- With the VK, arcad also loads each group key it holds for that disk's
  uuid (13.2), so a copy finds the group's key loaded on both volumes
  while the persona is unlocked. A locked persona's key isn't loaded, and
  its copy answers EACCES and waits.

### 13.2 Choosing a disk for a persona (BK-M3)

- Curia's Backup pane shows "Back up <persona> to this disk" for an
  attached backup disk. The press goes to dispensatord as the new media op
  `BACKUP_ADOPT { part, persona }`, with the press token bound to the
  disk's uuid (the Sigillum press check, as `FORGET`).
- dispensatord (unjailed root) has arcad `GK_ADOPT { persona, disk uuid }`
  store a key item scoped `(group key id, disk uuid, group)` and load it.
  Then dispensatord issues `TESSERA_IOC_GROUP_ADOPT` on the disk's root, with
  the group's key uuid. Deviation from §12.8: the ioctl is dispensatord's,
  not Vestibulum's, because it needs unjailed root and the mount, and the
  press is checked the same way.
- The envelope for B4: arcad seals K_p to the person's recovery public
  key (arca-store `recovery_pubkey`, X25519 sealed box bound to the disk
  uuid and group). dispensatord writes it as
  `/var/db/horreum/<uuid>/.horreum/<group>.key` (root, 0600,
  `O_EXCL`), inside the sealed layer. A persona without a recovery public key
  gets no envelope, and the pane says the disk can restore only on this machine.
- "Stop backing up <persona> here" (a press) drops the item and the key. The
  versions stay until the person erases them (Lows of §10: a removed persona
  crypto-erases its group on the disk).

### 13.3 horreumd

- `horreum/` (Rust): `horreum-core` (the retention rule, the schedule, the
  wire and the `/dev/tessera_backup` calls, host-tested), `horreumd` and
  `backup`. It runs as `_horreum` (65064) in its own jail via jaild
  `[services.horreumd]`: network disabled, children 0, no mounts beyond its
  binary, libs and its socket directory, devfs ruleset `atrium_backup`
  (`tessera_backup` unhidden, group `_horreum`, 0660), `allow.tessera_backup`.
  It keeps no state on disk. The disks hold the versions, and which persona
  goes where is the adoption on the disk.
- Its sources: portcullisd `BackupSources { user }` answers the logged-in
  person's personas as `(persona, volume uuid, domain, group)`, from
  atrium-volumes. dispensatord `LIST`/`SUBSCRIBE` answer the attached
  backup disks (horreumd is a desktop component for these two ops only).
- Schedule: with a disk attached, each adopted persona is copied hourly,
  at attach and on Back Up Now. Adoption is learned from BK_LIST answering
  (EPERM means not adopted). One copy runs at a time, on one session. EACCES
  (locked) waits for the next unlock event. EALREADY is fine. A failure is
  kept for the status, and retried at the next hour.
- Versions kept (§5): after each copy horreumd retires by rule. It keeps
  every version from the last 24 hours, the newest of each day for 30 days,
  and the newest of each week beyond. When the disk is over 90% full it
  retires the oldest weekly. It never retires the newest version, and the
  kernel refuses that anyway. BK_LIST gains `vol_bytes` and `vol_free` (out),
  so horreumd needs no path to `statfs`. If a copy fails ENOSPC, it is not
  made room for by retiring anything that isn't due.

### 13.4 The wire and who may ask

The socket is `/atrium/sockets/horreum/horreum.sock` (peer uid by
`getpeereid`, frames bounded at 64 KiB):

| op | who | what |
|---|---|---|
| `STATUS` | the person's login uid, Curia, a console | disks, each persona's last version, last error, next time |
| `LIST { disk, persona }` | the same | versions (generation, time) |
| `NOW { persona }` | the same | start a copy (harmless: the same copy the hour makes) |
| `RETIRE { disk, persona, generation }` | Curia only, with a press token | drop a version (the newest is refused) |
| `RESTORE { disk, persona, generation }` + a descriptor | the person's app holding the folder | BK_RESTORE into it |

Restore: the person picks a new folder in the picker (`Kind::NewFolder`,
scrinium.md §4.3a), so the client holds an empty directory's descriptor in
the right persona. It narrows it to CAP_FSTAT and sends it with the
version. horreumd checks the descriptor's rights (`cap_rights_get`) and
passes it on. The kernel does the rest (domain, owner, emptiness, §12.9). A
console or workspace uid can restore only into a folder it already holds,
which is no more than it could write itself.

### 13.5 The `backup` command

`backup status`, `backup now [persona]`, `backup list [persona]`,
`backup restore <persona> <generation> <new empty folder>`. The last one
opens the folder `O_DIRECTORY`, checks it is empty and narrows it itself.
Retiring isn't offered: it needs a press.

### 13.6 Build order and checks

- B2a: `horreum-core`, the retention rule, the wire and the ioctl FFI,
  with host tests (retention across a year of hourly versions, a 91% disk,
  the newest never retired, bounded frames).
- B2b: the kernel's BK_LIST `vol_bytes`/`vol_free`; dispensatord
  `backup` format and mount; arcad `GK_ADOPT` and loading at mount;
  `BACKUP_ADOPT`.
- B2c: horreumd and its jail, portcullisd `BackupSources`, the `backup`
  command; `scripts/horreum-vm-check.sh` (format a disk, adopt by press, an
  hourly copy, retire by rule, a restore through the command, locked
  persona waits).
- B3 is the Curia pane and restore in Files; B4 is the new machine.

### 13.7 Plan review taken in (2026-12-22, one High)

- **B2-H1, a restore is started only by a press in Curia or Files.** If
  a client narrowed a dup and kept its own full-rights descriptor, it
  could read the whole restored version through it, including files it
  was never given. So `RESTORE` comes only from Curia's Backup pane or
  Scrinium, with a press bound to `(disk, persona, generation)`.
  Scrinium makes the new folder itself and sends only the CAP_FSTAT
  descriptor to horreumd, so no app ever holds the folder. A RESTORE
  from any other uid (an app, a console, a workspace) is refused, with a
  VM check. `backup restore` asks for the press through a Sigillum sheet,
  and Scrinium makes the folder.
- **B2-M1, answers stay in the caller's persona.** STATUS, LIST and NOW
  from a persona's uid (a console, an app's command) answer only that
  persona. The login uid and Curia see every persona of the person.
  Workspaces get nothing. NOW is coalesced to one queued copy per
  persona and at most one every 10 minutes, since each copy holds the
  source's gate for up to `backup_capture_max_ms`.
- **B2-M2, the adopt press names the persona.** The press is bound to
  `(disk uuid, persona)`. arcad answers `GK_ADOPT` only to dispensatord,
  and only while that persona is unlocked.
- Answers to the plan's questions: consoles get STATUS, LIST and NOW,
  scoped. Adoption stays dispensatord's. Discovery by BK_LIST's EPERM
  stays, since it tells only horreumd and only about this person's
  groups.
- Lows: backup disks are unmounted at logout, as sticks are. A full disk,
  or a copy waiting more than a day on a locked persona, gets a Praeco
  notice. The adopt sheet says before the press when there will be no
  envelope, which means no restore on a new machine.

### 13.8 As built: B2a (2026-12-22)

`horreum/` (lib only so far, 16 host tests, 6 of 6 planted faults
caught):
- `retention::due(versions, now, full)` implements §5 and §13.3. It never
  retires the newest version by generation, nor one dated in the future.
  `full` is used past 90%. A year of hourly copies, retired after each
  one, leaves 24 hourly, about 30 daily and about 48 weekly versions.
- `schedule::Schedule`: hourly per persona from the last copy started, at
  attach, and NOW coalesced (one queued copy, not within 10 minutes of the
  last).
- `wire`: `CLASS_BACKUP` (24, new in aqueduct) with JSON frames, requests
  at most 4 KiB and replies at most 1 MiB, unknown fields refused, the
  length refused from the header. `allowed(caller, request)` holds the rule
  of §13.7: RESTORE only from Scrinium, RETIRE only from Curia, both with a
  well-formed press token, a persona caller scoped to its own persona,
  and workspaces refused.
- `dev`: the backup.h structs with size asserts, the ioctl numbers
  (tested against FreeBSD's `_IOC` encoding), and `Device` (FreeBSD only,
  type-checked with `-Zbuild-std --target x86_64-unknown-freebsd`).
  BK_LIST's disk sizes come with B2b.
- B2a review (no High or Medium) taken in. Days are the person's local
  days (`retention::Local`, `localtime_r`, so DST is right) and weeks are
  ISO weeks starting on Monday. A full disk with no weekly version gives up
  its oldest daily one, then the oldest of the last day, so copies go on.
  A time past a later version's, or past now (a clock set ahead), is taken
  down to it, so such versions age out. The login uid's `Scope::All` holds
  because no app code runs as it, and horreumd will refuse a login uid that
  the registry also lists as an instance. Owed with horreumd: the press is
  spent with Sigillum, bound to (disk, persona, generation), with a test
  that an unspent token is refused. 19 host tests now, 9 planted faults.
- B2b, first part: BK_LIST also answers the disk's `vol_bytes` and
  `vol_free` (physical; a backup disk is never jail-visible), and
  `horreum::dev::Device::list` returns them.
- B2b, second part: dispensatord's backup disks. `sealed::header` reads
  `TESSERA_FEATURE_BACKUP` (`Header::Sealed { backup, .. }`). A backup disk
  is mounted (always `nosuid,noexec`) at `sealed::backup_mountpoint(uuid)`
  under `BACKUP_ROOT`, which dispensatord makes root-owned 0700 and refuses
  to use if it is anything else (not a directory, another owner, open to
  others). This covers plug-in, format, the recovery-code open and the
  older-copy open. The disk's top stays root's. `serve_trusted` refuses
  it, so no stick server, grant or picker ever has a path into it. Its
  `Volume` is published with `backup: true` and an empty `mountpoint`.
  Scrinium leaves it out of its places (`places::sticks`), and the bar
  shows it as "backup disk" with Eject only. `FORMAT { backup: true }`
  without `recovery` is refused, and `--backup` on the
  `dispensatord --media format` command sets it. Host tests cover the
  header, the mount point, the places filter and the bar's words. Nothing
  here has run in a VM yet.
- B2b review (no High or Medium) taken in. The mount root is
  `/var/db/horreum`, outside `/var/db/atrium` (a nullfs source for the
  share sheet and forum-wm). Every directory above it must be root's and
  not group/other writable. The root itself and each disk's mount point
  are made 0700 with `DirBuilder` and refused unless they are root's real,
  private directories, and a mount point must be empty. A backup disk
  brought back from elsewhere at an older generation opens read-only, as
  an older stick does (`Volume.older`), for restore only. The bar says
  "older copy, read-only for restore". horreumd must not copy to such a
  disk or retire versions on it, and the Backup pane shows the newest
  generation it holds (owed with B2c: BK_LIST says the mount is
  read-only).
- B2b, third part: choosing a disk for a persona (§13.2). arcad has three
  new volume ops, for dispensatord only. `GK_ADOPT` (0xBC) takes `owner |
  disk uuid | disk label` and answers `NEEDS_VERIFICATION` first; Sigillum
  then asks "Back up “work” to the backup disk “Shelf”" (words stripped of
  controls and direction marks). arcad finds the persona's one key group
  key (`UNSUPPORTED` for none or for several) and stores a copy item
  scoped `key_id | disk uuid | group | home uuid` (56 bytes, so VK_LOAD
  and VK_FIND never see it). It loads that item for the disk's uuid and
  answers `key_id | group | key_uuid`. Asked again, it gives the same copy.
  `GK_LOAD` (0xBD), at a backup disk's mount, loads the user's copies for
  that disk in every unlocked persona. `GK_DROP` (0xBE) is verified the
  same way ("Stop backing up …") and deletes the copy, and the kernel
  drops its key. Copies lock and unlock with their persona (V_LOCK_PERSONA,
  V_UNLOCK_PERSONA) and go at logout. They are destroyed with the persona
  (PERSONA_DESTROY), and VK_RETIRE of the group's key deletes its copies
  too. dispensatord's media ops `BACKUP_ADOPT` (0x11) and `BACKUP_STOP`
  (0x12) take `Backup { part, persona }`, for an open backup disk of the
  session's user that isn't an older copy (stopping works on one).
  dispensatord then issues `TESSERA_IOC_GROUP_ADOPT` on the disk's root
  (EEXIST counts as done) and syncs. The CLI is
  `dispensatord --backup-to|--backup-stop PART PERSONA`. The envelope
  (`.horreum/<group>.key`) is left to B4, the step that reads it, so a
  disk made now restores only on this machine. Host tests: 5 in arcad
  (5 planted faults caught), the media checks, and dispensator's
  request/answer encoding.
- Its review (no High or Medium) taken in. arcad names the disk itself.
  GK_ADOPT and GK_DROP take only `owner | disk uuid`, and the sheet's name
  is the account of the user's own key item for that uuid (any persona).
  With no such item the request is refused and no sheet is shown, so the
  words can't disagree with the scope. The adopt sheet also says "It can
  be restored on this computer only." (no envelope until B4). A copy's
  high-water mark stays 0, since rollback is the disk key's job. GK_LOAD
  loads only personas unlocked at mount, and V_UNLOCK_PERSONA loads a
  persona's copies when it is unlocked. The VM check is owed with B2c:
  mount while Work is locked, unlock Work, then BK_COPY no longer answers
  EACCES.

### 13.9 Versions per folder (2026-12-22, found while planning horreumd)

A persona's key group is not one quota domain. portcullisd puts each of a
persona's folders in the group as its own domain: Personal's parts of
`~/.atrium` (root and files), a named persona's overlay folder, and its
visible folders. Versions were named `backup/<group>/<generation>`, and
BK_COPY refused a generation at or below the group's newest. So the second
domain's copy at the same commit answered EALREADY, which §13.3 treats as
fine. That domain would never have been backed up, and the failure was
silent. Domains copied at different commits would have interleaved under
one name, which would break retention and restore.

- A version is now per (group, domain). It is named
  `backup/<group>/<domain>/<generation>` (57 bytes; domain nonzero), with
  the domain's id on the origin volume, as BK_COPY was given it. The core's
  `tessera_version_roots(p, group, domain, …)` lists one domain's versions.
  `tessera_version_domains(p, group, …)` lists the domains a group has
  versions of, for the new machine (B4). Dropping a group (crypto-erase)
  takes every domain's versions.
- The kernel's newest check is per domain. BK_LIST, BK_RETIRE and
  BK_RESTORE take `domain` (structs 64, 40 and 56 bytes), and BK_COPY
  refuses domain 0. Nothing else changes. The salt and dedup policy check
  against the disk's one kept domain record per group still holds, because
  every domain of a group has the same (SALTED is not built, so salts are
  zero).
- horreumd copies each of a persona's domains in turn, one copy at a time,
  and keeps versions per folder (`wire::Folder`). STATUS shows each folder's
  newest. LIST, RETIRE and RESTORE name the folder.
- Host tests: version names with domains, two domains at one generation,
  domains listed, the group drop (core, ASan; 4 planted faults caught).
  `scripts/backup-vm-check.sh` gains `second_domain` (20 checks): the
  group's second domain copied right after the first, its own version, and
  the first's list unchanged. The kernel is syntax-checked only; the VM
  run is owed.

### 13.10 Review of §13.9 taken in: folders inside folders, one record per group

- **PD-M1, a domain inside another domain of its group.** A version's
  directories may name another domain's root. The capture leaves that
  inode out, so the load answered ENOENT and the outer folder could never
  be copied. Today's folders are siblings (`home.rs`: the visible
  folders, `~/.atrium/{apps,state,workspaces,cache}` and
  `persona-apps/<p>`, under directories in no group). A domain's root
  renames only between directories of one group, and QUOTA_SET inside a
  domain changes that domain's limit. So nesting comes only from making the
  inner domain first and the outer around it, but nothing stops that.
  Of the reviewer's two fixes I took (a), boundaries, because it keeps
  §13.9's per-folder versions:
  - An inode set lists its **boundaries**: the roots of the group's other
    domains at that commit, ascending, at most 256 (one per domain). The
    count is the header's word at 28, the inode numbers follow the chunk
    entries, and the set is `TESSERA_INODE_SET_BYTES(n, nb)` bytes. Both
    encode and decode refuse 0, the root, disorder, too many, or a length
    that disagrees.
  - `tessera_version_load` skips an entry that names a boundary and counts
    it in `bounded`, so it adds no link and no parent. A boundary that is
    also in the set is EINVAL, and any other missing inode is still
    ENOENT. A restore leaves the entry out, as it does a fifo.
  - The kernel reads the group's other domains' roots under the gate in
    the same pass as the records. Two domains with one root are
    EINTEGRITY.
  - Each folder is still copied and restored on its own, so an outer
    folder's restore has no entry for the inner one. The inner one is
    restored from its own versions.
- **PD-L1, one kept record per group.** The disk keeps one domain record
  per group, and every copy's and restore's blob ids come from it. Ids
  differ only for a salted domain (`tessera_group_domain_id_key`), and
  global and deferred differ only in how the volume publishes. A group can
  mix those two today: portcullisd's directory-backed overlay fallback arms
  deferred with QUOTA_SET and DEDUP_POLICY on `~/.atrium/apps/<id>`, which
  lies inside the `apps` domain, so it sets that whole domain's limit and
  policy. That is a separate portcullisd matter, noted here. The checks now
  compare the two id keys and refuse with a log line that names the domain
  and both policies. The first copy of a group refuses a salted domain
  (EOPNOTSUPP, logged) until records are kept per domain. Before, a
  deferred domain beside a global one was a silent EINVAL.
- **PD-L2:** the reviewer found nothing else that should be per domain
  (receive slots, the GC walk, the group drop, the restore target check,
  the capture filter).
- Host tests: set boundaries round trip; each refusal both ways; a
  boundary entry loads, an unlisted one stays ENOENT, a listed one in the
  set is EINVAL; a restore without the entry. ASan, 6 planted faults
  caught (one survived until the decode's root check got its own test).
  `backup-vm-check.sh` gains `nested_domain` (21 checks). The kernel is
  syntax-checked only.

### 13.11 As built: B2c, part 1 (2026-12-22)

horreumd's pieces outside its own binary, each host-tested where the
crate's tests build on Linux:

- **Who is asking** (`horreum::caller`). The person's login uid counts
  only while no registry entry names it. Curia and Scrinium count only
  as their Personal instance, and only when the installer put them there
  (`portcullis_policy::installed_by_system`). A persona's apps and
  consoles count as that persona. Workspaces, session parts, other people
  and strangers count as Other.
- **The service core** (`horreum::service`). It tracks the disks and the
  sources and knows which copies are due. A copy is `begin`, `execute`
  (the kernel calls, run with the state unlocked) and `finish`. A copy
  goes folder by folder. It LISTs first, and EPERM means not adopted: no
  copy and no status row. EACCES (locked) stops the copy, and it is asked
  again at the unlock, spaced as NOW. EALREADY is fine. After ENOSPC the
  rule still runs, but nothing that isn't due is retired. A read-only
  (older) disk is only listed: never copied to, never retired on, and no
  next time is shown. LIST, RETIRE and NOW name a folder, and the folder
  is checked against the persona's own, so a domain id never reaches
  another persona's folder. Sources and disks are bounded (64 personas,
  64 folders, 8 disks; names 255 bytes with no controls) and refused
  whole when malformed. 27 tests; 12 planted faults, all caught after one
  test was made sharper.
- **No press tokens: Sigillum's own sheet** (deviation from §13.7's
  "press bound to"). RETIRE and RESTORE carry no token. horreumd, as
  `Label::Horreum` (by `SIGILLUM_HORREUM_UID`), asks `VERIFY_USER` with
  the new `Purpose::Backup { restore, persona, folder, when }`. The sheet
  reads "Backup asks to restore Work’s “Documents” into a new folder /
  Backed up <when>", or "…to delete a backup of…". The answer comes on
  horreumd's own connection, so there is nothing to replay, as for
  arcad's verify-each-use. Only horreumd may ask for that purpose, and
  horreumd may ask for nothing else. The persona, folder and time are
  checked (no controls or bidi, bounded). B2-H1 still holds: only Curia
  (RETIRE) and Scrinium (RESTORE) may send the request, and the person
  confirms what it names.
- **Sources.** atrium-volumes `GroupSources { person }` (root only, read
  only) answers each persona group with its volume, whether it is open,
  and each folder's domain. A folder counts only if it is its group's
  own root, as the expected-groups check says (atrium-volumes already
  refuses a folder inside another of the group). portcullisd
  `BackupSources` relays that, for the `_horreum` uid only, as
  `BackupPersona { persona, volume_uuid, group, open, folders: [{domain,
  name}] }`, with names under the home (`Documents`, `.atrium/apps`) and
  the person's login uid. horreumd polls it, and a persona that goes from
  locked to open is its unlock. atrium-volumes' tests (39) ran on Linux
  in a scratch copy with sockmux's kqueue stubbed. portcullisd is only
  type-checked for FreeBSD.
- **Disks.** dispensatord's `Volume` gains `uuid` (hex, backup disks
  only). The media service gains `Host::watches`: horreumd's uid may LIST
  and SUBSCRIBE and nothing else (a test checks that it can't eject,
  adopt or forget).
- Still to build in B2c: the `backup` command and
  `scripts/horreum-vm-check.sh`.

### 13.12 As built: B2c, part 2, horreumd (2026-12-22)

- **The jail.** `horreum/etc/services.d/48-atrium-horreumd.toml`: _horreum
  (65064), no network, devfs ruleset 37 `atrium_backup` (basics plus
  `tessera_backup`, 0600 to 65064, pinned to the horreumd jail), and the new
  jail grant `allow.tessera_backup`. jaild gains `allow_tessera_backup`
  (request, spec, validator) and the policy's `[tessera_backup]`
  allowlist, which names only `atrium-horreumd`. A build jail may have
  neither grant, and no service class without devices may have it. The
  jail sees its socket dir, portcullisd's, removable-media's and
  Sigillum's sockets, the launch registry, `/etc/atrium/policy.toml` and
  the installed apps, all read-only. It never sees a backup disk's files
  or a persona's files, and a test checks that.
- **The daemon** (`horreum/src/bin/horreumd.rs`, glue in
  `horreum::daemon`). Three threads:
  - *Disks.* dispensatord's SUBSCRIBE stream; at each event LIST again, and
    the backup disks with a uuid become the service's disks.
  - *Worker.* Every minute it asks portcullisd `BackupSources`. A persona
    that goes from locked to open is its unlock. No one logged in means no
    sources and no answers. Then it runs the due copies (`begin`, then
    `execute` on its own device session with the state unlocked, then
    `finish`), and sleeps until the next copy, the next minute, or a kick
    (NOW, a disk change).
  - *Connections.* One thread each, 16 at once and 4 per uid; past that
    the connection is closed unanswered. 10 s to send the request, which
    is one frame of at most 4 KiB with at most one descriptor. The caller
    is told from the peer uid (§13.11). The fields are checked by
    `wire::allowed`, and only RESTORE may carry a descriptor.
- **Delete and restore.** horreumd looks up the version on the disk (no
  sheet for a version that isn't there). Then it asks Sigillum
  `VERIFY_USER` for the seat's person, with `Purpose::Backup` naming the
  persona, the folder's name and the version's local time ("22 Dec 2026,
  14:05"), at `BiometricSecure` or stronger. Only then does it RETIRE or
  RESTORE. A restore hands the kernel the new folder's descriptor on the
  first call and polls; copies are polled once a second, for at most a day.
- Without the node (no FEATURE_BACKUP) STATUS and NOW still answer, and
  every kernel call says the backup device is unavailable.
- 35 horreum tests (8 for the glue; 8 planted faults all caught). jaild's
  validator test and the shipped-manifest test are type-checked for
  FreeBSD only: jaild's tests don't build on Linux.
- Curia's, Scrinium's and the consoles' jails don't mount
  `/atrium/sockets/horreum` yet. That comes with B3 and the `backup`
  command.
- **Review of parts 1 and 2** (no High or Medium). The reviewer accepted
  Sigillum's sheet in place of the press token: it verifies the user,
  runs on horreumd's own connection, and checks the ceremony id. Its
  three Lows are fixed:
  - HD-L1: the connection slot is taken in the accept loop, before a
    thread is made.
  - HD-L2: RESTORE carries `into`, the name Files gave the new folder
    (words, at most 64 bytes, checked by horreumd and by sigillumd). The
    sheet says "…into the new folder “Documents 2”". A delete names
    nowhere, and sigillumd refuses one that does.
  - HD-L3: more than 256 other folders in the group fail the copy
    loudly. The kernel logs it, and the status says "too much to copy at
    once, or too many folders". The limit stays at 256 for now.

### 13.13 As built: the `backup` command (2026-12-22)

`horreum/src/bin/backup.rs`, with the logic in `horreum::cli`:

- `backup status` shows each disk's free space and each persona it backs
  up: the next copy, the last failure, and each folder's newest version.
- `backup list [--persona NAME] [--disk ID] FOLDER` lists a folder's
  versions by name, newest first. With no disk named, it uses the one
  disk that has the folder, and asks for `--disk` when there are two.
- `backup now [--persona NAME]` asks for a copy now.
- `backup delete` and `backup restore` only say where to do it: Settings
  and Files, where the person confirms on the sheet (B2-H1). This is the
  one place where the command line does less than the window, on
  purpose.
- Everything horreumd says is printed with controls and direction marks
  replaced. A reply is refused by its header past 1 MiB. horreumd answers
  the command as the caller it is: the login shell sees every persona,
  and a persona's console sees only its own persona.
- Consoles (2026-12-23): when portcullisd launches an app that may have a
  console, it puts the host's `/usr/local/bin/backup` in the console's
  toolbox (if it is root's and writable by no one else) and has jaild
  mount the toolbox and `/atrium/sockets/horreum` read-only in the app's
  jail as it makes it, before the app's code runs. They stay until the
  jail's teardown, on purpose. Nothing is ever mounted later by path in
  the app's tree, which the app can rename and plant links in (review
  CB-H1: the toolbox used to be mounted at the console's first open). horreumd answers the app's uid for its
  persona only, so the app's own processes, which see the socket too while
  it is mounted, get no more than the console. Workspaces don't get it.
  `backup` is dynamically linked against what an Atrium app's root
  carries, so it runs in a Rust app's console. `scripts/vm-console-check.sh`
  checks the mount, `backup status` reaching horreumd, `backup restore`
  pointing to Files, and that a link the app plants for either mount point
  gets nothing mounted on its target.
- 40 horreum tests. 8 more planted faults were tried and all were caught
  after one test was sharpened (a reply header past the bound must be
  refused without waiting for the body).

**The VM check** is `scripts/horreum-vm-check.sh` (16 checks). It boots
the kernel and module the way `backup-vm-check.sh` does, and runs horreumd
unjailed as root against `horreum/examples/horreum-stand-in.rs`. The
stand-in plays portcullisd (BackupSources), dispensatord (the real media
server code with one backup disk) and Sigillum (logs each purpose and
answers from a file). Its registry names Curia, Scrinium and a Personal
app, and its system policy makes the first two system-installed.

The check covers:
- the copies horreumd makes on its own
- `backup status`, `list` and `now`
- refusals by caller
- delete and restore both waiting on the sheet
- a restore through Scrinium's CAP_FSTAT descriptor, with the sheet naming
  the new folder

The jail itself (the manifest, ruleset 37, `allow.tessera_backup`) is
checked when horreumd ships in the image. It has not been run yet. A
Linux smoke run of the daemon against the stand-ins, with no kernel, got
the expected answers for STATUS, NOW and the refusals.

## 14. B3: Settings' Backup page and restore in Files (2026-12-22)

**VM check (2026-12-23).** `scripts/vm-console-check.sh` passed 47/0 on
5931d085e (run 4): `backup status` from a console reaches horreumd ("no one
is logged in" with no seat), `backup restore` points to Settings and Files,
the toolbox and the socket are read-only mounts in the app's jail. CB-H1:
as the app's uid, `mv /atrium /atrium-moved` WORKS on the union and a link
can be planted at `atrium/console`; at the next start portcullisd refuses
("is in the way: not a folder") and mounts nothing. The move also carried
the live mounts with it, so teardown by path missed four of them; teardown
now unmounts by file-system id (portcullis-mounts `converge_by_id`), and
the check asserts no mount of the app outlives it. Seen, not fixed: the
app's devfs is busy at jaild's RemoveJail while its console jail is still
there (portcullisd's retry clears it).

**After the review of that run.** `/atrium` in an app's jail is now a
root-owned 1 MiB tmpfs that jaild mounts first, with every socket, toolbox
and channel mount inside it (portcullisd launch.rs, jail_request maps the
one tmpfs): a mount's root can't be renamed and the app can't write in it,
so the move and the plant are gone, not only refused at the next start.
portcullisd refuses a launch when the overlay's `/atrium` is a link or a
file, and `ensure_mountpoints` makes mount points without following any
link below the jail root (`portcullis_mounts::dirs_beneath`; before, a
link at `/atrium` had root make folders on the host). Teardown removes
the console jail before the app's, and a retry is logged as a bug. The
check asks the kernel that the app jail has `allow.mount` false and
`enforce_statfs` 2.
Then, from the review: the tmpfs is in every app jail (not only those with
a mount under it), nosuid and noexec; jaild's AttachMount under `/atrium`
refuses unless `/atrium` is a root-owned folder others can't write
(`attach.atrium_not_root`); Opifex refuses a bundle that ships `atrium`
(a reserved name, so the tmpfs hides nothing); and when an app's entry
ends, its console jail is removed before the app's (a `/dev` still mounted
after that is logged as a bug).
Checked 2026-12-24 (run 7, 59520c2e2): `vm-console-check.sh` 52/0, with
automount 70/0, Clock 28/0 and `arca-vm-test.sh` 144/0 on the tmpfs change
(runs 5-6). As the app's uid, `mv /atrium` gets "Device busy" and a link in
it "Permission denied". Root in the app's jail and in its console jail is
refused a tmpfs mount ("Operation not permitted"); jls's two names for the
flag disagree on these classed jails (`allow.mount` and `allow.nomount`
both read as set), so the check asks by mounting. Still seen: teardown's
first pass leaves something for ~100 ms after the app restarts (logged as
"BUG?"; it clears).

### 14.1 Who may choose and see (built)

Settings is not a session component, so dispensatord refused it the
backup disk calls (B2b). A new restricted capability fixes that without
making Curia part of the session:

- **`backups`** (portcullis-toml, system-only, approved for Settings and
  Files): the jail mounts horreumd's `horreum/` socket and
  `removable-media/`. jaild's socket list allows `horreum`.
- **dispensatord** `Host::backups(uid)`: the session's own components, or
  an app of the session's user (by the launch registry, not a session
  uid) whose installed manifest holds `backups`. Such a caller may list
  the disks (`watches`) and adopt or stop a persona on a backup disk
  (`BACKUP_ADOPT`/`BACKUP_STOP`, still verified on Sigillum's sheet by
  arcad). It gets nothing else of the removable-media socket: no sticks,
  no grants, no formats.
- **horreumd** answers STATUS with every persona in the caller's scope on
  every disk, each marked adopted, not adopted, or not yet asked
  (`PersonaStatus.adopted`). A disk says its partition name (`part`, for
  `BACKUP_ADOPT`) and whether it is an older read-only copy.
- **NOW after adoption**: Settings adopts a persona on a disk, then asks
  NOW. NOW queues on every writable disk and re-asks a disk that had said
  "not adopted", so the copy starts within the spacing rather than at the
  next hourly look. With only an older read-only copy attached, NOW is
  refused.
- `backup status` shows "Not backed up here: … (choose in Settings,
  Backup)" and marks older copies "kept for restore".

Tests: 41 horreum (new: NOW re-asks after an adoption; read-only only is
refused), atrium-media 14 (Settings may choose and list, and does
nothing else), portcullis-toml/-policy/-jail. Planted faults on the NOW
filter and the re-ask were caught.

### 14.2 Settings: the Backup page (built)

`curia/src/backup.rs`, a page after Printers (icon `HARD_DRIVES`, palette
"Backup — Backup Disks, Personas & Versions"). Asked again every 10 s
while it shows and after each change; one change at a time.

- One card per attached backup disk: its partition name, free space (or
  "known after the first copy"), and "an older copy, kept for restore"
  for a read-only one.
- In it, each persona horreumd lists: backed up here (with the next copy
  and the last failure), not backed up here, or still being checked.
  - **Back up here…** (writable disks only, a persona the disk said it
    doesn't back up): dispensatord `BACKUP_ADOPT` by the disk's `part`,
    with Arca's persona name (`personal` for Personal). arcad has the
    person confirm on Sigillum's sheet. Then NOW, so the first copy
    starts at once.
  - **Stop…** asks again in place ("its versions stay on the disk,
    sealed"), then `BACKUP_STOP`, confirmed on the sheet the same way.
  - Each folder with its newest version and **Versions**: the list, newest
    first, each with **Delete…** (horreumd RETIRE, confirmed on the
    sheet). The newest has none: retention keeps it. A line points to
    Files for restoring.
- **Back Up Now**, the page's one accent button: NOW for each persona a
  writable disk backs up.
- Everything horreumd or dispensatord says is shown through
  `horreum::cli::visible`; an answer of the wrong kind is a failure, not
  a success.

Tests: 5 model tests (adopt only where it can, by the disk's part; Stop
asks twice; Back Up Now only for writable disks; versions of one folder,
late answers dropped, delete only a listed version), and Curia's chrome
test renders the page populated (≤ 1 accent button, header, glyphs, op
budget). Planted faults caught: adopt on a read-only disk, a late
versions answer, NOW for a read-only disk, a second accent button.

### 14.3 Files: Restore from backup (built)

`scrinium/src/restore.rs` and a sheet in `view.rs`, opened from the
toolbar's More menu or the palette ("Restore from Backup…") in a writable
folder of the person's or a persona's own places.

- The place decides the persona: `home:*` is Personal, `persona:NAME:*`
  is NAME. Sticks, shares and Workspaces take no restore, so a version is
  only ever restored into its own persona's key group.
- The sheet lists that persona's folders that have a version on any
  attached backup disk (at most 8), then the chosen folder's versions
  (newest first, newest picked), then **Restore…**, its one accent
  button, which runs once until answered. Escape and Cancel don't close
  it while a restore runs.
- The app makes a new empty folder "NAME (restored)" in the open folder
  (`fs::create_new_folder`, the next free name; at most 58 bytes so a
  " (NN)" still fits the sheet's 64), opens it `O_DIRECTORY|O_NOFOLLOW`,
  and sends RESTORE with `into` = the name it got, through
  `horreum::cli::restore`. That cuts the descriptor to CAP_FSTAT before
  it goes (and fails off FreeBSD) and waits at most 4 h for the answer.
  horreumd shows the sheet. A failed restore removes the folder if it is
  still empty.
- `SCRINIUM_HORREUM_SOCK` overrides the socket for a development run.

Tests: 3 model tests and a view test (only the place's persona is
listed; one press restores the newest once; one accent button; the sheet
stays while it runs). Planted faults caught: Workspaces as Personal,
another persona's folders listed, a second press while busy, a second
accent button. The stick check in `restore_persona` is a second guard
(stick ids never start with `home:` or `persona:`), so no test can fail on
it alone.

The VM check covering Settings' and Files' calls is
`scripts/vm-backup-apps-check.sh` (16 checks, written 2026-12-23, not yet
run): this tree's kernel and tessera_fs.ko booted once in the apps VM, a
sealed Personal folder as alice's Documents, a disk that adopted its
group, the real horreumd (now logging each now, delete and restore it is
asked for and how it went), and Settings and Files on a headless frescod
as their registry uids: Back Up Now, Restore refused then confirmed on the
sheet into "Documents (restored)", and Delete… of the older version
refused then confirmed. Consoles mount the socket since (§13.13).

Its first full run (run 4) found that a restore from Files could never
work: BK_RESTORE took only a folder owned by the domain's owner, and Files
makes "NAME (restored)" as its own uid in the person's files group
(scrinium.md H1). The kernel now also takes a folder in the domain owner's
group that the group may write (never root's group), checked at step 1
and again under the lock at step 5 (`tessera_bk_restore_target_ok`,
review BR-H1); step 5 already gives the folder the version root's owner,
so it ends the person's and horreumd chowns nothing. Files makes the
folder 0770 (the person's group writes it), as for any New Folder. The folder must still
be empty at step 5 (ENOTEMPTY otherwise). horreumd words a restore's EPERM as the
folder or the disk (`service::restore_words`).

**Passed 2026-12-23, run 6: 17 of 17** on the Ubuntu box (amd64 KVM,
ATRIUM-NODEBUG, main 303240160, tessera_fs.ko from 3084db2d7): Files'
restore "restored 3 items" with the first version's words and bytes, a
root:wheel folder in Documents refused and left empty, the older version
deleted and the newest kept. Run 5 found the last refusal: Files made the
folder 0755 (no group write); every folder Files makes is now 0770
(99086b02c). Evidence on the box:
`~/atrium-vm/evidence/backup-apps-2026-12-23-run6/`.

### 14.4 Review of B3 (2026-12-22), taken in

- **B3-M1** (Medium): `Host::backups` trusted a manifest's declaration of
  `backups`; an app the person installed with `removable-files` that
  declared it could list disks and adopt or stop any persona. Now only
  Settings' Personal instance, put there by the installer, chooses
  (`horreum::caller::chooses_backups`, the same rule as horreumd's
  `classify`; dispensatord reads the system policy, `DISPENSATOR_POLICY`).
  Files lists the disks through `removable-files` as before. Test: a
  declaring app, Files, Work's Settings, another person's, a workspace and
  a session part are refused.
- `into` is the name `create_new_folder` returned (≤ 64 bytes).
- A failed restore's folder is removed with `unlinkat` on the parent's
  descriptor, held from before the folder was made.
- Cancel while a restore runs (button or Escape) shuts its connection.
  horreumd looks after the sheet's yes (`daemon::WhileAsked`,
  `peer_gone`) and starts nothing for a caller that left. Tests: a fake
  horreumd sees the request and then the close, the empty folder goes,
  and a yes after the caller left restores nothing. Once the kernel's
  restore has started it runs to its end.

### 14.5 First VM runs (2026-12-22, Ubuntu box, amd64 KVM under Vaahana)

Kernel ATRIUM-NODEBUG (freebsd-src 0f17f096a1f), tessera_fs.ko from
a8013127b. Evidence: `~/atrium-vm/evidence/backup-2026-12-22/` on the box.

- `horreum-vm-check.sh`: **16/16** on its first run, with no script
  changes.
- `backup-vm-check.sh`: **20/21**. The failure was `nested_domain`, whose
  setup could not be built. A folder joins a group only while it is
  empty, so an outer folder around a grouped domain is refused
  (ENOTEMPTY). A quota set inside a domain only changes that domain's
  limit, so the inner folder never becomes a domain (EINVAL when it is
  grouped). Renaming a domain's root in gets EXDEV. So with today's
  ioctls a group's domains can't nest at all, and §13.10's boundaries are
  a second guard. The check now asserts both refusals (still 21 checks).
  Re-run on 858e92a1c: **21/21** (same kernel, module sha256 c8b1321c…).
- horreumd's refusal of a restore from Settings now says "only from
  Files".

## 15. B4 plan: a whole persona onto a new machine (2026-12-23, for review)

What is built leaves three gaps for a new machine: the disk opens only by
this machine's Arca slot or the stick's own recovery code (§13.1); no
persona's group key K_p leaves the machine (GK_ADOPT says "this computer
only", §13.2); and nothing in first-boot setup reads a backup disk.

### 15.1 Steps

- **B4a, the envelope.** At GK_ADOPT, when the person's store has a
  recovery public key, arcad seals `{user, persona, group id, key uuid,
  K_p}` to it (X25519 + XChaCha20-Poly1305, as `seal_persona_recovery`,
  AAD bound to `(disk uuid, group)`) and answers it to dispensatord, which
  writes `/var/db/horreum/<uuid>/.horreum/<group>.key` (root, 0600,
  `O_EXCL`, fsync, inside the sealed layer). The sheet then says the disk
  can restore on a new computer with the recovery key. A recovery key
  change reseals every attached disk's envelopes; others are marked "needs
  your old recovery key" (§4).
- **B4b, the disk opens with the recovery key.** A new VK slot type 4:
  the VK sealed to the same recovery public key, AAD bound to the disk
  uuid. arcad adds it at the first adoption (it holds the VK then); the
  kernel only stores slots, as for type 3. arcad's `VK_OPEN_RECOVERY
  {part, recovery[32]}` (callable only by the first-boot setup, §15.2)
  opens type 4 and answers the VK to the kernel load, never to the caller.
- **B4c, first-boot restore.** Setup (conditor.md §6.2, step 3) offers
  "Restore from a backup disk" before making the account: plug the disk,
  type the recovery key card. Then, all in setup's privileged half:
  1. VK_OPEN_RECOVERY mounts the disk read-only as a trusted sealed
     volume; the envelopes open with the same key, giving the user name,
     each persona and its K_p, group id and key uuid;
  2. the account is made with `create_with_recovery` and **the same
     recovery key**, so the person's card keeps working;
  3. `ensure_person` makes each persona's key group from its envelope
     (same group id, key uuid and K_p) instead of a fresh one, and its
     domains empty;
  4. each domain's newest version is restored into its empty root with
     BK_RESTORE (the target's group is the version's, §12.5);
  5. the disk is adopted for each persona on this machine (GK_ADOPT
     again; the envelopes stay).
  A persona with no envelope is listed as "can't be restored here".
- **B4d, passwords and keys come back too.** arcad writes its store for
  the person (already ciphertext under the master key, whose
  recovery-wrapped copy is in the header) to `.horreum/arca/<user>.store`
  after each copy. Setup restores it, opens it with V_RECOVER and rekeys
  it to the new passcode; TPM-sealed parts are made again on this machine.

### 15.2 Rules

- Only setup's privileged half (atrium-oobe as root, before any account
  exists, with `oobe_pending`) may call VK_OPEN_RECOVERY; after first boot
  arcad refuses it. A disk from another machine on a running system stays
  §6's "Backups of <machine>", read-only, through the FUSE probe.
- The recovery key is typed in setup's trusted surface, expanded with the
  same HKDF as the account's, and zeroed after step 2.
- Restore never chooses a place: the targets are the domains' roots, empty,
  made in step 3.

### 15.3 Questions for Shankar

1. Restore in first-boot setup keeping the old recovery key (recommended),
   or after setup, from Settings, onto a fresh account with a new key.
2. Passwords and keys (Arca) come back with the files (recommended), or
   files only.
3. The disk opens with the person's recovery key (a new slot, recommended:
   nothing new to keep), or with the stick's own printed recovery code
   from formatting.

### 15.4 Plan review taken in (2026-12-23, report 6ff0a9f09)

- **B4-H1, everything on the disk is authenticated.** A seal to the
  recovery public key keeps a secret but proves no author: anyone with the
  public key could make a disk that opens with the person's real card and
  carries keys they chose. At account creation arcad derives
  `K_auth = HKDF(recovery, "atrium-horreum-backup-auth-v1")` and keeps it in
  the store; it MACs every envelope, type 4 slot and store copy it writes.
  Setup derives K_auth from the typed key and refuses anything that doesn't
  verify before it uses any key in it. A store made before this has no
  K_auth: its disks restore only here until the person confirms the
  recovery key once (Settings asks), which lets arcad derive it.
- **B4-M1, the binding.** Each blob's AAD names its purpose (envelope,
  type 4 slot, store copy), a format version, the user, the persona, the
  key uuid, the disk uuid and the recovery public key's fingerprint, and
  its key comes from its own HKDF info, so no blob can stand in for
  another or for a persona-recovery file.
- **B4-M2, arcad holds the keys.** Setup hands arcad the typed key once
  (`RESTORE_BEGIN`); arcad verifies, opens the slot, loads each K_p with
  GK_LOAD, runs V_RECOVER on the store copy, and answers names and counts
  only. It zeroes the key at `RESTORE_END` (after B4d, not after step 2).
  arcad takes `RESTORE_BEGIN` only while `oobe_pending` is set, no person
  exists in the store, and the caller is root on the host (jail 0).
- **B4-M3, rollback.** (a) A disk not attached when the recovery key
  changes still opens with the old card; when it is next seen, Settings
  offers to reseal it or erase it. (b) The store copy's hash and a counter
  go into the version's metadata, and setup restores the store from the
  same version as the files. (c) Each Arca item keeps its own policy
  (verify each use, and so on) through the restore.
- **B4-L1.** A reseal replaces envelopes (temporary file, fsync, rename),
  so `O_EXCL` is only for the first write. A disk the old machine still
  adopts for the same group keeps working there: both machines hold the
  same K_p, and each sees the other's versions as the group's.

### 15.5 B4a as built (2026-12-24)

Shankar chose first-boot restore with all three recommended answers of
§15.3 (2026-12-24).

- **The backup key.** arca-store keeps `K_auth` in the header, sealed
  under the after-first-unlock key (AAD `arca/v1/backup-auth`, user), so
  it is there from the first unlock on, locked screen included, as
  backups run then. A header with it is `ARCAHDR4` (v3's fields, then the
  sealed key); a store without it keeps writing v3. `set_backup_auth`
  takes a key once (the same key again is a no-op, another is refused:
  nothing changes a recovery key yet). arcad derives it
  (`horreum::backup_auth`, HKDF-SHA256 with info
  `atrium-horreum-backup-auth-v1`) at `V_CREATE` when a recovery key is
  given (TPM and plain paths), and at `V_RECOVER` for a store made before
  it, which also gets its recovery public key there if it had none. That
  is the "confirm the recovery key once" of B4-H1; Settings does not ask
  for it yet.
- **The envelope** (`arcad/src/horreum.rs`). `"HORRENV1"` | disk uuid |
  group | ephemeral X25519 key | nonce | ciphertext | tag | HMAC-SHA256.
  The AEAD key is HKDF(shared secret, salt = ephemeral key and recovery
  public key, info `atrium-horreum-envelope-key-v1`); its AAD names the
  purpose, version 1, the disk, the group, the recovery key's fingerprint
  and the ephemeral key. The HMAC key is HKDF(K_auth, info
  `atrium-horreum-envelope-mac-v1`) and covers every byte before it; the
  opener checks it first. Deviation from B4-M1: the user, the persona,
  the folder key's id and the key uuid are in the ciphertext, not the
  AAD, because setup learns them from the envelope (the AEAD covers them
  all the same). The key id is the persona's own folder key, not the
  disk's copy. Nothing in the clear names a person.
- **GK_ADOPT** answers the envelope after its 40 bytes when the store has
  a recovery public key and K_auth, and the sheet then says "It can be
  restored on this computer, or on a new one with your recovery key"
  (otherwise "on this computer only", as before). dispensatord writes it
  after the kernel adopted the group: `.horreum/` (root's 0700 directory,
  made if missing, refused if a link or not private), a fresh 0600
  temporary with `O_EXCL|O_NOFOLLOW`, written and synced, renamed to
  `<group>.key`, then the directory synced (B4-L1). Each adoption writes a
  fresh envelope over the last. The answer names whether one was written.
- **Tests (host).** arca-store `backup_auth` (2: kept sealed, through lock
  and reopen; tampered refused), arcad `horreum` (5: opens, wrong key or
  disk or group, a seal to the public key without K_auth refused, every
  flipped and cut byte refused, the derivation), arcad `volume` (3: the
  envelope opens with the recovery key only and carries K_p; none without
  a recovery key and the sheet says so; an older store gets K_auth at
  V_RECOVER), dispensator `sealed` (the answer with an envelope and its
  bound; `keep_envelope` mode, replace, refuses a shared directory or a
  link). The TPM tests (`tpm_machine`, `tpm_p34`) fail on this Ubuntu's
  swtpm at the same lines with and without this change (7 tests, before
  this work too); `tpm_p34` now expects `ARCAHDR4`.
- **Review (2026-12-24): holds up.** Taken in or owed: setup refuses a
  set of envelopes whose `user` differ (B4c); K_auth's extra power is that
  it can forge restores for future machines, so rotating it is the fix
  after a compromise: a recovery key change is its own verb (one store
  update sets the new public key and K_auth and zeroes the old, reseals
  attached disks by rename, and records other adopted disks' uuids with
  the old fingerprint for B4-M3a); `set_backup_auth` keeps refusing a
  second key. `.horreum`'s owner and mode are checked by fstat of the
  opened descriptor. A wrong recovery key at `V_RECOVER` leaves the store
  without K_auth (tested). Low, for the next format version: the X25519
  scalar is the raw recovery bytes, as `recovery_pubkey` has it; derive it
  with its own HKDF info then.

### 15.6 B4b as built (2026-12-24)

- **Slot type 4** (`TESSERA_KEY_SLOT_RECOVERY_KEY`, format.h). arcad
  (`horreum::make_vk_slot`) seals the disk's volume key to the recovery
  public key: type 4 | 0 | flags 0 | version u32 = 1 | ephemeral key 32 |
  nonce 24 | ciphertext 32 | tag 16 | HMAC 32 | credential_id = the
  volume key's id | zeros. Its AEAD key and MAC key have their own HKDF
  infos (`atrium-horreum-vk-slot-key-v1`, `-mac-v1`); the AAD names the
  purpose, version, volume uuid, key id, recovery key fingerprint and the
  ephemeral key; the MAC covers the whole slot but itself, and the uuid.
  `open_vk_slot` checks the shape, then the MAC, then the seal.
- **GK_ADOPT** answers `40 bytes | slot 256 | envelope` when the store can
  restore elsewhere; the slot comes from the disk's own key item (the one
  the sheet names). dispensatord then calls `TESSERA_IOC_SET_RK_SLOT`
  (`_IOW('T', 14, uint8_t[256])`, keyring.h), writes the envelope, and
  syncs. The kernel takes the slot only on a sealed backup volume mounted
  read-write, only of type 4 naming the volume's own key id, replaces the
  volume's type 4 slot or takes the first unused one (ENOSPC when none),
  and marks the superblock dirty, so the next commit writes it under the
  HMAC. The kernel never reads it: only arcad's `VK_OPEN_RECOVERY` will
  (B4c, first-boot setup only).
- **Review (2026-12-24) taken in.** B4b-M1, a disk shared by two people:
  the slot carries the recovery key's fingerprint at 160..192, in the
  clear and under the MAC, and the kernel replaces only the type 4 slot
  with the same fingerprint, else takes an unused slot, else ENOSPC (the
  answer says the disk has no room for another person's recovery key and
  restores on this computer only). A recovery key change replaces that
  person's slot by fingerprint. B4b-M2: SET_RK_SLOT and the older
  CLEAR_RECOVERY now take only a directory, so they always run under the
  flush gate the commit takes: no commit sees a slot half copied, and two
  calls can't choose one empty slot. The kernel refuses a slot whose fixed
  fields aren't version 1's (no KDF, no flags, version 1, zeros after the
  fingerprint). Every commit takes that gate (the concurrent GC holds it
  from its apply step through its commit), and `tessera_commit_sb` now
  asserts it after mount (KASSERT, INVARIANTS kernels). The disk item GK_ADOPT reads is the requesting user's own
  (any of their personas, the disk's uuid, group 0): a Personal adoption
  may read the disk's key from Work's items. The VM check adopts one disk
  for two users.
- **Tests (host).** arcad `horreum` (the slot opens its own volume only,
  every flipped byte, a seal without K_auth), `volume` (the slot in the
  answer opens the disk's key from the keyring, not with the passcode),
  dispensator `sealed` (slot and envelope parsing and bounds). The kmod
  case is not built here (no FreeBSD tree in the cloud); it is built and
  run with B4c's VM check.

### 15.7 B4c design: the restore, op by op (2026-12-24, for review)

The restore runs in two halves: first-boot setup, before any account
exists, opens the disk and makes the account; the person's first login
makes the persona folders in the old groups and fills them.

**Setup's half** (atrium-oobe's privileged half: root on the host, while
`oobe_pending`).

1. The person picks "Restore from a backup disk", plugs it in, and types
   the recovery key card and a new passcode. Setup expands the card with
   ostiarius' HKDF, as for an account.
2. Setup reads the disk's superblock: uuid, key id, the eight slots.
   arcad `RS_BEGIN {recovery[32], uuid, key_id, slot[256] x n<=8}`.
   arcad takes it only from uid 0 in jail 0 (peer xucred), only while no
   person's store exists (arcad can't see `oobe_pending`; an empty store
   is the same state, and it ends for good at the first V_CREATE), and
   only with no restore running. It picks the type 4 slot whose
   fingerprint is the typed key's, opens it (`open_vk_slot`), loads the
   VK into the kernel keyring for `(key_id, uuid, group 0)`, and holds
   the recovery key and the VK. Answers OK, WRONG_ROOT (no slot opens), or
   DENIED.
3. Setup mounts the disk read-only, `nosuid,noexec`, at a root-only
   directory, as dispensatord does.
4. For each `.horreum/<group>.key` (at most 64, each at most
   `ENVELOPE_MAX`, read with O_NOFOLLOW): `RS_ENVELOPE {uuid, group,
   bytes}`. arcad opens it with the held key, refuses one whose user
   differs from the first, or a second for the same persona, and holds
   it. Answers `user, persona` (never a key). Setup shows "Restore
   <user>: <personas>".
5. Setup provisions the account under the envelopes' user name, then
   `V_CREATE` with the passcode and the same recovery key, as always.
   With a restore held, arcad refuses a V_CREATE for another user or
   with another recovery key. After making the store it adds, from what
   it holds: each persona's folder key as a *restored* volume key item
   (a new scope, `key_id | key uuid | group`, bound to no volume yet);
   the disk's own key as a stick key item in Personal (scope `key_id |
   disk uuid | 0`, account "Backup disk", from its slot), so the disk
   opens here from now on; and each persona's copy for the disk (the
   items GK_ADOPT makes), so the disk is already this machine's backup
   disk for each persona. The recovery key is the proof here, stronger
   than a press.
6. `RS_END`: arcad zeroes the recovery key, the VK and the envelopes,
   and drops the disk key from the keyring (it loads again from its item
   at the next attach). A restore not ended is ended when 30 minutes
   pass or arcad restarts (nothing is on disk until step 5).

**The first login's half.**

7. atrium-volumes, preparing a persona with no group yet, first asks
   `VK_RESTORED {owner, uuid}`. When the persona has a restored item,
   arcad rebinds it to this volume (scope `key_id | uuid | group`, with
   the key uuid kept for the kernel), loads it, and answers `key_id,
   group, key uuid`. atrium-volumes then makes the group with
   `GROUP_ADOPT` (the old key uuid) instead of `GROUP_CREATE`, and its
   domains empty as usual. Kernel change: `GROUP_ADOPT` is allowed on a
   live volume too when the key uuid is not the volume's own.
8. The files: Settings' Backup page (after login) shows "Bring back your
   files from <disk>" for each restored persona; one press per persona
   (B2-H1) has horreumd restore each domain's newest version on the disk
   into that domain's empty root. The root's CAP_FSTAT descriptor comes
   from atrium-volumes, which made it, never from an app. A domain whose
   root is no longer empty is skipped and named.

**Questions for review.** (a) Is "no store exists" an adequate stand-in
for `oobe_pending` at arcad? (b) Step 5 makes the disk copies without a
press: the recovery key proves more than a press does, but is the
person told? (c) Step 7 widens GROUP_ADOPT to live volumes: root only,
logged, but is there a way to keep it to restored groups? (d) Step 8
waits for a press after login rather than restoring in setup: setup has
no persona folders to restore into, and the press keeps B2-H1 whole.

**Review of §15.7 (2026-12-24) taken in.** B4c-M1: for a restored
persona atrium-volumes leaves the domain roots empty and makes no default
folders until the restore finishes or the person picks "Start fresh";
the press shows at first login, before apps start. (a) Setup checks that
no passwd account at uid >= 1000 exists before RS_BEGIN, and arcad keeps
a one-way mark (`first-account-made`, written at the first V_CREATE in
its own directory) besides the empty store, so the window never opens
again, stores mounted or not. (b) The setup screen says, before step 5,
"<disk> becomes this computer's backup disk for Personal, Work", and
that both computers write to it if the old one still uses it (B4-L1).
(c) GROUP_ADOPT on a live volume takes only a key arcad loaded as
restored (a one-shot mark on its keyring entry, used up by the adoption)
and refuses a group id already present. (d) As designed.

### 15.8 B4c as built: arcad's half (2026-12-24)

- `rs_op` 0xF0..0xF2 (`arcad/src/server/restore.rs`), only on arcad's
  setup socket, `/var/run/arca-setup/arcad-setup.sock` (0600, uid 0 peers
  only, label `Setup`). arcad is jailed and can't tell host root from a
  jail's root by uid, so reach decides (review): the directory is mounted
  into arcad's jail alone, and jaild refuses any other jail a mount of it
  or of a directory above it (`[arca_setup] allow_jails`, rule
  `arca_setup.not_allowed`, validator test). Root on the ordinary socket
  is refused. Setup checks the passwd accounts itself.
- RS_BEGIN takes 1 to 8 slots and the disk's key id, and loads the disk
  key only if a type 4 slot opens with the typed key (WRONG_ROOT
  otherwise). It is refused while a restore runs, while any store exists
  or `users/` can't be read, and once `first-account-made` exists.
- RS_ENVELOPE answers `user, persona`; it refuses a second user, a second
  envelope for a persona or a group, more than 64, and a disk other than
  the begun one.
- V_CREATE with a restore held: only the envelopes' user, only with the
  held recovery key, and only once at least one envelope is held. After
  the store is made: the mark, then the disk's key as a Personal item
  (account "Backup disk", scope `key_id | disk | 0`), each persona's
  folder key as a restored item (48-byte scope `key_id | key uuid |
  group | "restored"`), and each persona's copy for the disk (the
  GK_ADOPT item). Then the restore ends: everything held is zeroed and
  the disk key leaves the keyring. RS_END does the same; so does age (30
  minutes) at the next restore call.
- Tests: `tests/restore.rs` (3) runs an old machine's backup and a new
  machine's restore end to end in arcad: root only, the wrong card,
  another group's name, one envelope per persona, only alice and only
  the same card, GK_LOAD loads Work's own key for the disk afterwards,
  the disk's sheet names "Backup disk", never again after an account,
  across a restart, and with `users/` gone; tampered and foreign slots.
  Three planted faults (any user or card at V_CREATE, no envelope
  checks, no mark) are each caught.
- Review of the arcad half taken in: every check fails closed (a mark
  that can't be read, or `users/` that can't be listed, counts as an
  account); the mark is made with O_EXCL and the directory synced, and
  only after the import; an import that fails removes the new store
  again, so setup can retry. Removing a restored persona removes its
  restored key and disk copy (tested). The kernel's restored mark:
  `TKEY_LOAD_RESTORED` (group keys only, not with OLDER_RO);
  `GROUP_ADOPT` on a live volume needs a key uuid other than the
  volume's and a key carrying the mark, and the attempt uses the mark up,
  made or not, so it can't be replayed.
- VK_RESTORED (0xBF, from atrium-volumes only): `owner, uuid, done`.
  With `done` 0, when the persona has a restored item, arcad adds the
  bound item (scope `key_id | uuid | group`, account without "
  (restored)") unless an earlier attempt did, loads the key marked
  restored (dropping and loading it again when an earlier attempt's load
  is there, since each GROUP_ADOPT uses the mark), and answers `key_id,
  group, key uuid`; empty when nothing was restored. The restored item
  stays until `done` 1, which atrium-volumes sends once the group is
  recorded, so a failure or crash at any point resumes at the next
  login. Only VK_RESTORED loads a key marked, and only while the
  restored item exists: after `done` no path arms the mark again.
  DENIED when the persona has another group key bound to this
  volume, so a restored key never makes a second group. The bound scope
  needs no key uuid: GROUP_ADOPT writes it into the volume's group
  record, under the record's MAC, and the kernel derives the group's
  keys from the record's key uuid at every load (`tessera_fs.c`, the
  group key load: `tessera_key_group_key_uuid`), so the ordinary VK_LOAD
  after a reboot opens it.
- atrium-volumes (`persona.rs` `restored_group`): a persona with no group
  asks VK_RESTORED first; with an answer it makes the group with
  GROUP_ADOPT (the key's old uuid; refused when it is this volume's or
  the group is 0; EEXIST, a group made by an attempt that died, is taken
  and the folders' key check still applies), records it
  `restore_pending`, sends `done`, and makes the domain roots empty. While
  the restore is pending, a plain folder that has files stays plain and
  is named in `waiting` (B4c-M1): nothing moves in until the restore or
  "Start fresh". `FoldersReady.restore_pending` tells portcullisd. Tests:
  adopt with empty roots and a waiting folder over two logins, a restore
  that died part way resumes, a bad answer is refused, other personas
  mint as before; arcad: the retry answers again with the key marked
  again and one bound item, done needs a bind, another group key
  refuses. The VM check must reboot after a restore and read a restored
  file (review).
- Next: the restore press after login that clears `restore_pending`,
  then B4d.

### 15.9 B4c as built: setup's half (2026-12-24)

Headless first; the setup screens call the same functions.

- `atrium-oobe --restore-begin --disk DEV --recovery-file F [--oobe-file
  F]`, as root (`src/restore.rs`). It refuses a machine whose passwd has
  any account from uid 1000 up other than the one this setup makes
  (oobe-pending's user, since `--provision-account` may run first;
  arcad's mark and empty store are the gate that holds). It reads the two
  superblock copies (copy B when A isn't a backup disk's) and takes the
  type 4 slots only; a disk without one says it restores only on the
  computer that made it. RS_BEGIN with the expanded card, then a
  read-only `nosuid,noexec` nmount at a fresh 0700 directory under the
  root-only `/var/db/atrium/restore`, `.horreum/<group>.key` read with
  O_NOFOLLOW (decimal ids only, so half-written temporaries are skipped;
  root's own directory; at most 64, each at most `ENVELOPE_MAX`), unmount,
  then RS_ENVELOPE each. An envelope sealed to another recovery key
  (another person on a shared disk) is skipped. The backups must be
  oobe-pending's user's. Any failure after RS_BEGIN sends RS_END. Prints
  `RESTORE_BEGUN user=<u> personas=<a,b>`.
- `atrium-oobe --first-boot-cli ... --recovery-file F`: seals the account
  with that existing card (arcad's held restore requires it), shows no
  new one, and prints `RESTORE_SEALED`. arcad imports the restored keys
  at that V_CREATE and ends the restore.
- `atrium-oobe --restore-end`: cancel.
- `arcad::client::SetupLink` is the setup socket's client.
- Tests: `restore.rs` (6: header slots and copy B, passwd, envelope
  names, begin with another person's key skipped, someone else's or the
  wrong key ends the restore, another account never begins; run on Linux
  in a scratch crate, since atrium-oobe's tree needs FreeBSD), and
  `lib.rs` (sealing with the old card answers it at recovery; strict
  flags), built for FreeBSD and run there.
- Review of the setup half taken in: B4c-M2, the passwd rule counts
  only people's uids (1000 up to the app uids at 50000), so service and
  app accounts on a real image don't refuse (tested with one). Key files
  that don't open are counted and reported ("another person's, or
  damaged"); none opening after the card opened the slot fails as damage.
  The device must be a character device directly under `/dev`, opened
  with O_NOFOLLOW, and not one of this machine's own volumes (by uuid).
  The superblock copy is chosen as the kernel chooses it, the newer
  generation of the two that read as a backup disk's. The kernel uses
  only the key id, uuid, sealed flag and suite of a copy before that
  copy's HMAC verifies under the loaded key (`tessera_fs.c`, the sealed
  mount: `tessera_sb_verify` on each copy, then the newer of those that
  verify). The setup screens prefill the account step with the name
  RS_ENVELOPE gave (with the screens, below).
- Not yet: the setup screens (pick the disk, type the card, "<disk>
  becomes this computer's backup disk for …" with the B4-L1 note).

### 15.10 B4c design: bringing the files back after login (2026-12-24)

The first login has each restored persona's folders as empty roots of
its old group (§15.8). The files come back by one press per persona, as
B2-H1 asks of every restore.

1. **Who knows.** atrium-volumes records `restore_pending` per group.
   portcullisd's `BackupSources` (horreumd only) carries it per persona,
   with each pending folder's name under the home (`Documents`, ...).
2. **What shows.** Curia's Backup page asks horreumd `Status`, which now
   says per persona `restore_pending` and, for each disk that holds that
   persona's group, the newest version of each folder whose name is a
   pending folder's. The page shows "Bring back Work's files from <disk>
   (as of <time>)" and "Start fresh", before anything else on the page.
   Curia opens on it at the first login while a persona is pending.
3. **The press.** Curia sends horreumd `RestoreHome { disk, persona }`
   (Curia only, as RETIRE). horreumd shows Sigillum's sheet naming the
   persona, the disk and the time ("Put Work's files from <disk>, as of
   <time>, back in Documents, Pictures"). On yes, for each pending folder
   matched by name, horreumd asks portcullisd `RestoreTarget { persona,
   name }`; portcullisd asks atrium-volumes, which opens that domain root
   (O_DIRECTORY|O_NOFOLLOW from a dir fd walk, as Backup sources are
   checked), checks it is the group's own root, still pending and empty,
   and passes a CAP_FSTAT descriptor back (atrium-fdpass) through
   portcullisd to horreumd. horreumd runs BK_RESTORE of the newest version
   into it. A folder that is no longer empty, or not matched, is skipped
   and named in the reply.
4. **Kernel.** BK_RESTORE refuses a domain's root today (it restores into
   a new folder inside a domain). It gains one case: the target may be a
   domain root when the root is empty, the domain's group is an adopted
   one (its record's key uuid is not the volume's), and the job's source
   group is that same group. Nothing else changes: the owner rule
   (`tessera_bk_restore_target_ok`) still applies.
5. **The end.** After the last folder, horreumd sends portcullisd
   `RestoreFinished { persona }`; atrium-volumes clears `restore_pending`
   (only for that person's group, and only from horreumd via
   portcullisd), and the plain folders that waited move in at the next
   login, as any. "Start fresh" (Curia only, no sheet: nothing is lost,
   the disk keeps its copies) clears it the same way without restoring.
6. **Afterwards.** The disk keeps backing the persona up (step 5 of §15.7
   made its copy item), so the next backup writes to it from this
   machine.

Questions for review: (a) is the kernel's root case narrow enough, or
should atrium-volumes instead make a fresh subfolder per folder, as
Files does, and avoid the kernel change? (b) Name matching of folders
between machines: a person with two folders of one name on the old
machine, or none here. (c) Should "Start fresh" need the sheet, since it
ends the prompt for good (the restore can still be done by hand from
Files, as B2)? (d) Curia opening itself at first login.

**Review of §15.10 (2026-12-24) taken in.** (a) The kernel widens, tied
to the flow: at the restored GROUP_ADOPT atrium-volumes marks each new
empty domain root RESTORE_ROOT (a domain flag, under the record's MAC);
BK_RESTORE into a root needs the flag and clears it whatever the result,
the domain and key-group checks as for folders. Start fresh clears it
too, so after the flow no root is a target again. (b) Folders match by
the name recorded in the version. Two old folders of one name: neither
comes back by itself, the page lists them as "restore from Files". A
name with no folder here: atrium-volumes makes one (empty, flagged), so
a person's Projects comes back too. (c) Start fresh needs no sheet, and
doesn't end the offer: "Bring back from <disk>" stays on Backup while the
disk holds the group, the B2 way (into new folders) once roots have
files. (d) Curia opens at first login once per login while a persona is
pending, without taking focus from a window the person opened (or a
Praeco notice that opens it). portcullisd's RestoreTarget and
RestoreFinished check that the caller is horreumd by uid and that the
persona is that session person's; a finish for another person's group is
refused.

### 15.11 B4c restore roots, as built (kernel and atrium-volumes, 2026-12-24)

- **The flag.** `tessera_quota_domain_t` takes byte 17 (was pad) as
  `flags`; `TESSERA_QD_RESTORE_ROOT` (0x01) is the only known bit. The
  domain MAC covers the flags byte when it is non-zero, so every record
  made before keeps its MAC (the tail is a version byte 1, then the
  flags), and verify refuses unknown bits
  (`core/src/seal.c`, test in `core/tests/test_keygroup.c`).
- **Marking.** `TESSERA_IOC_QUOTA_GROUP_RESTORE` (`'T'`, 15) is
  QUOTA_GROUP for an empty domain root whose group is adopted (its record's
  key uuid is not the volume's), and seals the domain with the flag.
  atrium-volumes uses it for every folder it makes while the group's
  `restore_pending` is set (`Kernel::join_group(.., restore)`).
  `GROUP_INFO` answers `TESSERA_GROUP_INFO_RESTORE_ROOT` (0x40) on such a
  root.
- **Taking it.** BK_RESTORE whose target is the domain's root needs the
  flag. Last in step 1, once both groups' keys are open
  (`tessera_bk_root_claim`), under the flush gate and `groups_sx` (that
  order, as QUOTA_GROUP and GROUP_ERASE), it checks again that the domain
  is the job's group's, rooted there, flagged, of an adopted group, then
  verifies the record, clears the flag and seals it again: no second job and
  no Start fresh finds it. A job that fails before it puts its first record
  gives the flag back the same way (a transient EACCES or ENOSPC spends
  nothing); from the first record on it is spent. Claims are kept per
  volume under the gate (`bk_root_claim`, one per backup session; EBUSY
  past that), so a Start fresh that comes while a job holds the root
  returns 0 and marks the claim, and that job's give-back then drops the
  restore instead of setting the flag again. Step 5's check under the
  lock (the domain still in the job's group; an erased group has no domain
  record) is the same as for folders. The root keeps its mode, birth,
  owner, group, domain and parent; only its entries come from the version.
  A folder inside a domain restores as before.
- **Start fresh.** `TESSERA_IOC_RESTORE_ROOT_CLEAR` (`'T'`, 16, argument
  0) on the root clears it (ENOENT when it isn't set; the group must be
  open). Both new ioctls are unjailed root with PRIV_VFS_ADMIN, and take the
  flush gate themselves.
- **VM 2026-12-24** (Ubuntu box, amd64 under Vaahana+KVM, ATRIUM-NODEBUG
  kernel sha256 fad1781f…, tessera_fs.ko built from 1ae9f6e7b):
  `scripts/vm-restore-root-check.sh` 13/13 on its first run, with no panic
  or integrity error in dmesg: a root restore into an adopted group, the
  root's domain, owner and mode as before, GROUP_INFO without
  RESTORE_ROOT after, Start fresh clearing it, and a restore into a root
  after Start fresh refused (Documents and Pictures both at generation 2,
  so the refusal is the rule's). Evidence
  `~/atrium-vm/evidence/restore-root-2026-12-24-run1/` on the box. Still
  owed: a job stopped before step 5 keeping the flag, and Start fresh
  during a job then its cancel.

### 15.12 B4c bringing the files back, as built (2026-12-24)

- **Names on the disk.** The disk keeps what the person calls each folder
  of a group: `.horreum/<group>.names` (lines `domain<TAB>name`, at most 64,
  names of at most 255 bytes with no control), root's 0600 file beside the
  envelope, written by dispensatord (`BACKUP_NAMES` 0x13, horreumd's uid
  only, not on an older copy). horreumd reads each attached disk's names for
  each persona's group once, and after each copy writes the persona's
  folders now, then the disk's older folders of other names. A persona
  still waiting for its restore writes none: the old names are how its
  folders are found.
- **Sources.** atrium-volumes' `GroupSources` says per group
  `restore_pending` and per folder `restore_root` (GROUP_INFO's flag on the
  root); portcullisd's `BackupSources` passes both on.
- **The offer.** For a waiting persona horreumd plans on each disk
  (`Service::home_plan`): each waiting folder takes the one old folder of
  its name that isn't one of the persona's folders here, with its newest
  version. Two old folders of one name, one without a version, or an old
  name with no folder here are listed as "restore it from Files". STATUS
  carries `restore_pending` and `restorable` per persona.
- **The press.** Settings' Backup page shows, in the persona's block,
  "Bring back <persona>, as of <time>, from this disk: Documents, ..." with
  Bring back… and Start fresh (neither an accent CTA), and opens on Backup
  once at its start while a persona waits. `RESTOREHOME { disk, persona }`
  (Curia only): Sigillum's new `BackupHome` purpose names the persona,
  the folders, the disk and the time; then per folder portcullisd's
  `RestoreTarget { persona, name }` (horreumd's uid, the session person,
  only a folder atrium-volumes reports waiting, opened beneath the home
  without links, owned by the person, cut to CAP_FSTAT) and BK_RESTORE from
  the old domain into it. When none failed, `RestoreFinished { persona }`:
  atrium-volumes clears every root still waiting (RESTORE_ROOT_CLEAR) and
  `restore_pending`, so the plain folders that waited move in at the next
  login. A failure leaves the persona waiting, to press again.
  `STARTFRESH { persona }` (Curia only, no sheet) sends `RestoreFinished`
  alone.
- **Review of §15.12 taken in (2026-12-24).** M1: the names file is
  authenticated. It starts `HORRNAM1 <mac>`; arcad's `GK_NAMES` (0x1B0,
  dispensatord only, a store with the backup key) answers
  HMAC-SHA256 under HKDF(K_auth, `atrium-horreum-names-mac-v1`) of the
  purpose, version 1, the disk, the group and the names, so the same key
  on a new computer checks what the old one wrote. dispensatord MACs on
  write and checks on read (constant time); a file without a MAC or with
  a wrong one reads as no names (logged), so every folder is offered
  from Files only. A rolled-back names file can only give an older
  mapping this person's Arca made for the same group. Low (b):
  atrium-volumes reports each folder's `dev`/`ino`, and portcullisd
  refuses a target whose opened descriptor isn't that folder. Low (c):
  RESTOREHOME and STARTFRESH run one at a time per persona (horreumd
  refuses the second). (d) The plan carries the old domain ids from the
  one read through the sheet to each BK_RESTORE. The banner says what
  stays on the disk ("Projects stays on the disk; restore it from
  Files", STATUS `left`).
- Not yet: Settings opening by itself at the first login (it opens on
  Backup when the person opens it); a name with no folder here is not made
  (listed for Files). VM checks with the B4 run.

### 15.13 B4d design: passwords and keys come back (2026-12-24, for review)

The person's Arca store (`users/<user>/`: `header` and `groups/*`, all
ciphertext under the master key, whose recovery-wrapped copy is in the
header) travels on each backup disk the person backs up to, and setup
brings it back with the files' keys.

- **The copy.** arcad's `GK_STORE {user, disk uuid}` (dispensatord only,
  the store unlocked or after its first unlock, with a recovery public key
  and K_auth) answers one blob: `"HORRSTO1"` | version 1 | disk uuid |
  user | made-at (Unix ns) | the store's rollback counter | n files ×
  (name, bytes) | HMAC-SHA256 under HKDF(K_auth,
  `atrium-horreum-store-mac-v1`) of everything before it. The files are
  the store directory's regular files as written (names checked: `header`
  or `groups/<hex>`), at most 16 MiB in all; nothing is decrypted to make
  it. The frame cap for this one answer is 16 MiB.
- **On the disk.** horreumd asks dispensatord `BACKUP_STORE {disk}`
  (horreumd's uid only, the session's user, a read-write trusted backup
  disk) after a copy pass that copied anything for that user; dispensatord
  asks arcad as `_dispensator-vk` and keeps the blob as
  `.horreum/arca/<user>.store` (root's 0700 directories, a fresh 0600
  temporary, synced, renamed, directory synced, as the envelopes). Not on
  an older copy, not while a persona of the user waits for its restore.
- **At setup.** After `RS_ENVELOPE`, setup reads
  `.horreum/arca/<user>.store` for the envelopes' user (O_NOFOLLOW, the
  cap) and hands it over: `RS_STORE {blob}`. arcad checks the MAC with the
  K_auth it derives from the held recovery key first, then the disk uuid
  and the user against the held envelopes, then the file names, and holds
  it. Setup shows "Passwords and keys as of <made-at>" beside the folders.
- **V_CREATE with a store held.** Instead of a fresh store, arcad writes
  the files into a new `users/<user>/` (0700, O_EXCL each file, synced),
  opens it, and runs `recover_root_with_personas` with the held recovery
  key and the new passcode's root key (TPM sealing as V_CREATE does it on
  this machine), so the master key and every item are the old ones and
  the old passcode no longer opens it. Then, as now: the restored volume
  key items, the GK_ADOPT copies, the mark. The machine's rollback record
  is set to the copy's counter. A copy that fails to open leaves no store
  and the V_CREATE fails (setup offers "Start fresh without passwords").
- **What stays behind.** Items bound to the old machine (its volume keys,
  TPM-bound items) come back but load nothing here; personas with their
  own secret come back locked until it is typed. Each item keeps its class
  and policy (B4-M3c).
- **Rollback.** A disk holder can put an older blob in place (each one
  verifies). The worst case is an older store of the same person, which
  the setup screen dates before anything is made. Binding it to a files
  generation is left out for the same reason as the names (§15.12).

Questions for review: (a) is copying the raw directory (rather than
re-exporting items) right, given the header's recovery wrap is the only
way in? (b) Should GK_STORE refuse while a persona is locked (its secret's
items are in the copy either way, still sealed)? (c) Is 16 MiB a sane cap?

### 15.14 B4d as built (2026-12-24)

Review of §15.13 taken in (report on the reviewer's branch, 69537c1af):

- **M1, no root wrap leaves the machine.** The copy's header is
  `Store::backup_header`: the same fields with an empty root wrap and not
  TPM-enrolled, so it opens only through `recover_root_with_personas` with
  the recovery key (arca-store test
  `a_backup_header_opens_only_with_the_recovery_key`). The group files go
  as written; the TPM's files stay behind. The copy names the personas
  sealed under their own secret (`sealed_personas`): setup says they come
  back locked (on a TPM machine their secret was that TPM's).
- **Parts.** arcad's frames are at most 64 KiB, so `GK_STORE` (0x1B1)
  answers the copy 48 KiB at a time from one sealed copy held 60 seconds
  for that user and disk (let go once handed out whole), and `RS_STORE`
  (0xF3) takes it the same way, in order, checked when whole. Over 16 MiB,
  or over 4096 files, GK_STORE refuses (never truncates) and the Backup
  page's disk line says "Passwords and keys weren't copied: <why>"
  (STATUS `passwords`).
- **On the disk.** horreumd's `BACKUP_STORE` (dispensatord 0x14, horreumd's
  uid) after a pass that copied to the disk, never while a persona waits;
  dispensatord's worker reads the parts through `_dispensator-vk` and keeps
  `.horreum/arca/<user>.store` (`arca` root's own 0700 directory, the file
  as the envelopes).
- **At setup.** `atrium-oobe` keeps the disk mounted through the key files
  and then reads `.horreum/arca/<user>.store` for the envelopes' user (root's
  0700 folder, O_NOFOLLOW, the cap) and hands it over; a copy arcad refuses
  ends the restore. `RESTORE_BEGUN` names `store=<made-at>` and the locked
  personas, or `store=none` (the account starts with no passwords).
- **V_CREATE** with a copy held writes it into `users/<user>/` (0700,
  O_EXCL, synced), opens it with the held recovery key and wraps the master
  key under the new root (TPM as this machine does it). Deviation: the
  rollback counter is anchored to this machine's counter with
  `reset_rollback_counter`, as after a TPM's loss: a TPM counter can't be
  set to the copy's. Test: `the_old_store_comes_back_with_the_recovery_key_and_its_items_in_it`.
- **L1 owed.** One disk per restore (RS_BEGIN takes one), so "the highest
  counter across the attached disks" waits for a multi-disk restore; the
  setup line dates the copy. A Forget reaches a disk only at its next copy.
- **VM 2026-12-24.** `arca-vm-test.sh` (`NAV=0 VK_ONLY=1`) 180/0 once
  arcad's jail could mount `/var/run/arca-setup` (jaild policy d52fbc4ae);
  179/1 on cd87236b3, the one failure an unprivileged run of arca-store's
  `backup_auth` suite that didn't come back in 40 runs. atrium-oobe's
  FreeBSD tests 29/0 on cd87236b3, `the_persons_store_copy_goes_to_arcad_and_a_bad_one_ends_the_restore`
  among them. Owed: an end-to-end restore with a reboot and a read-back.

