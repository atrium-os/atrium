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
