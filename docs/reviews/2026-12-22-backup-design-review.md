# Backup (Horreum) design review

Reviewed: docs/spec/backup.md at `ed9389351` on
`claude/project-thread-afs7tj` (proposal, before B0).

The shape is right. A sealed Tessera send copies ciphertext as stored,
so no plaintext leaves the persona's key group, `horreumd` holds no key
and has no network, the persona is the unit, versions are pins with GC,
and a new version becomes current only after its footer checks. No High.

## Medium

**BK-M1. Spell out the backup disk's key chain, and keep everything
behind the sealed layer.** The design makes the disk "a Tessera volume
made by Scrinium's *Use this disk for backups* (Dispensator `FORMAT`, as
sticks)". That makes it a **sealed volume** with its own VK in the
person's Arca (tessera-encryption.md §7.1). That's good. It also means
the restore chain is *recovery key → VK → volume → wrap(K_recovery,
K_p) → K_p*, and §4 only covers the last step. On a new machine the VK
is gone with the old Arca. So:
- Give the backup volume a **recovery slot** under the person's
  recovery key (slot type 3, §7.4), written when the disk is first
  used, so Conditor can open it with the recovery key alone.
- Put *everything* inside the sealed layer, including the "Backups of
  <machine>" label, the persona names, the version list and the
  envelopes. Persona names alone ("Therapy", "Job search") tell a
  thief something. A disk without its key is "a locked backup disk",
  as a locked stick is (§7.2: "never decoded").
- A disk from another machine is mounted by the kernel only after its
  VK is unwrapped. Until then it goes through the jailed FUSE probe,
  which reads the superblock fields and nothing else, so plugging in a
  crafted "backup disk" can't reach tessera_fs.
- Every disk belongs to **one person** (the VK is in one person's Arca).
  Another person on the machine uses their own disk. Say so in §3.

**BK-M2. The kernel gate has to enforce sealed, persona-only sends
itself.** `horreumd` is asked to refuse a domain that isn't a persona's,
but that refusal belongs in the kernel, behind the devfs node. The
stream format has a **plain** mode that *decrypts* blobs (§6.3), and the
machine's internal Tessera filesystem is not sealed. A taken-over
`horreumd` with a general SEND could therefore write plaintext (plain
mode on a persona, or any send of a domain without a key group) onto a
disk. The ioctl reached through horreumd's node should:
- refuse `plain` mode outright;
- refuse a domain with no key group (that is, not ciphertext at rest);
- refuse a target descriptor that isn't a mounted backup volume
  (a sealed volume with the backup flag), so the stream can't go to a
  pipe or a plain file horreumd opens.
Tests: plain mode is refused, a system domain is refused, and a
non-backup target is refused, each with `EPERM`.

**BK-M3. A disk becomes a person's backup only with their press.**
Vestibulum writes `wrap(K_recovery, K_p)` and the VK recovery slot only
when the *person*, signed in and unlocked, picks the disk in Settings or
Scrinium with a fresh press, bound to that disk's volume uuid. horreumd
never adopts a disk on its own, and it backs up only the personas whose
switch is on *for that disk*. Otherwise a stranger's "backup volume"
plugged into an unattended unlocked machine would collect every
persona's ciphertext plus a key envelope, ready for offline work.
(With a recovery key of 24 words or 40 characters, the offline work is
hopeless. Still, a disk shouldn't get the envelope without the person's
say.)

## Low

- **BK-L1. Persona removal and the right to forget.** Removing a persona
  (or asking for its backups to be gone) should offer to **crypto-erase**
  its backups: delete its envelope from each attached disk and mark the
  disks that aren't attached. Without K_p the versions are noise, and GC
  reclaims them.
- **BK-L2. Key generations.** If a persona's K_p is ever rotated, older
  versions on the disk are under the old key. The envelope then holds
  every generation still referenced by a kept version, and a test
  restores a version from before a rotation.
- **BK-L3. Resume and rollback.** A pending snapshot that never completes
  should be removed after N days. A disk that is older than the last
  version this machine recorded (a swapped or rolled-back disk) should
  be flagged, using Arca's highest-generation rule, so a restore never
  takes an older disk for the latest without saying so.

## Your questions

1. *What a disk thief learns from sealed streams.* With M1 (the whole
   volume sealed under VK, AEAD on every block), the thief learns the
   volume's size and how full it is. Someone who images the disk more
   than once learns which blocks changed, and so how much was backed up
   and roughly when. Keyed ids that repeat across versions sit inside the
   sealed layer, so they aren't visible. Without M1, that is with a
   plaintext header or index, the thief would learn the machine name,
   persona names, version times, record counts, and from repeated ids
   which files stayed the same between versions.
2. *Misusing the devfs-gated SEND.* Yes, unless BK-M2 is in the kernel:
   plain mode, domains with no key group, and arbitrary targets. Another
   persona's domain is still ciphertext, so the policy question (whose
   personas go to which disk) stays horreumd's, with BK-M3's per-disk
   switches.
3. *The recovery-key envelope on the disk.* Safe, *because* the recovery
   key is generated with high entropy (vestibulum.md §6.1: 24 words or
   40 characters), so offline guessing gets nowhere, and the AEAD wrap
   authenticates K_p, so a swapped envelope fails. If §9 Q3's "separate
   backup password" is chosen, it needs Argon2id with strong parameters
   and a minimum strength. Recommend (a) as proposed.
4. *Rejecting restic-style backup because of the EBADF rule.* Yes. A
   file-level engine needs a reader with the persona's key and its
   plaintext, which the at-rest rule and the service EBADF rule both
   forbid. Sealed send also costs nothing extra in dedupe, since Tessera
   is already content-addressed. The network target in §8 fits the same
   sealed stream, so (b) buys nothing (a) can't get later.

## B0 plan (`f9375d96d`, backup.md §11)

The shape is right: the stream stays a blob transport, every unit is
opened and its keyed id checked on receive without the plaintext leaving,
and a version is recorded only after the footer and the closure check.
No High.

**B0-M1. Inode numbers don't carry over, and the plan has to say what
replaces them.** Directory manifests name inode numbers, and
tessera-fs.md §16 says "each volume has its own inode-number space". A
sealed directory manifest copied as is still names the *source's*
numbers. Two cases need an answer:
- *Reading a version on the backup disk* (Files' single-file restore).
  The mount has to resolve a manifest's inode numbers through that
  version's `INODE_SET`, which works as a private, read-only inode table
  for the version, never through the volume's table. Say so, and test
  that two versions, and two machines' groups, whose numbers overlap
  each read their own tree.
- *A whole-persona restore onto a new machine.* Either the domain gets
  its own inode-number space (inode numbers scoped by domain, so
  received numbers can't collide), or restore renumbers and **re-seals**
  the directory manifests and inode chunks with the key loaded (the
  person is there with the recovery key, so that's allowed). Pick one in
  §11. "Ciphertext opens unchanged" holds for file blobs either way, but
  not for directories if they are renumbered.

**B0-M2. Restored inode records are someone else's metadata.** They are
authenticated, but they were written by whatever ran in that persona on
the old machine, and uids differ between machines. On restore, and on
the read-only mount:
- set the owner by policy (the persona's uid, or root for the
  directories portcullisd owns), never from the record's uid or gid;
- clear setuid, setgid and sticky bits where policy doesn't set them;
- refuse device nodes, and FIFOs or sockets if a domain can't hold them;
- bound a symlink target's length, and never follow it during receive.
The read-only snapshot mount is `nosuid,noexec` as well. Tests: a source
file that is setuid and owned by another uid comes back owned by the
persona with the bit cleared, and a device record is refused.

**B0-L1. Chunk the inode set by number range, not by count.** "Records in
inode order, cut into chunks of 256" shifts every later chunk when one
inode is created or freed in the middle, so the whole rest of the set
goes out again. Key each chunk by `ino >> 8` (a fixed range, possibly
sparse), so a change resends only the chunk it falls in. 256 records
(about 36 KiB) is a fine size.

**B0-L2. Bound every stream field before buffering** (the review
checklist; a restore reads a disk that has been elsewhere): record kind
and length, plaintext length (it must equal the opened length) under
the core's maximum blob size, the HAVE set's count, and the header's
group and domain record sizes. Refuse a domain generation lower than
the last one received (BK-L3).

**Your questions**
- *`key_uuid` instead of re-sealing.* Yes. Nonces are random 192-bit
  (§3), so two machines writing under the same group keys never reuse
  one, and re-sealing gains nothing against a thief, because the backup
  already sits under the same GK. Keep it immutable: set at group
  creation or by a receive with the key, and under the record's MAC
  (whose key is derived from it, so a forged uuid fails the MAC). One
  suggestion: after a restore because the old machine was *lost*, offer
  to rotate the group to a new generation (BK-L2), so writes on the new
  machine aren't under keys the lost disk also holds.
- *256 per chunk.* Fine, with L1's range keying.
- *The salt.* Yes, it goes to the disk. Salted keyed ids can't be
  checked without it, it isn't a secret, and it sits in the MAC'd
  domain record inside the sealed backup volume.

## B0 steps 1 and 2 (`dcb07896b`, `4e54ac74f`)

I read the code; I couldn't run it. `core-host-tests.sh` doesn't build
on this Linux box (hash.c needs FreeBSD's libmd `sha256.h`), so the
50/50 count is yours.

**Step 1 (`key_uuid`) is right.** `K_gmeta` is derived from the key uuid,
so zeroing or swapping it fails the MAC under the wrong key, and keeping
an old record's MAC input unchanged when the uuid is zero is sound. The
setter is idempotent for the same uuid and returns `EEXIST` for any
other. Verify refuses a record whose uuid isn't the keys' (`ENOKEY`).

**Step 2: no High or Medium.** What is trusted and how it is bound:
- The whole 368-byte header, including the group and domain records,
  is MAC'd. It is checked before any record is read, so nobody without
  `K_gmeta` gets past byte 384.
- Each record's header (kind, length, CRC) and id go into the chain,
  which the footer MAC covers.
- A BLOB's tail and sealed bytes are *not* in the chain. They don't need
  to be: the AEAD (AAD = uuid | kind | group | id) plus the re-id bind
  them to their id, and `slen`/`plain` are checked against `plen`.
- The footer CRC and the header CRC aren't MAC'd, which is fine: the
  MACs are what is trusted, and the CRC fix-up mutant showed it.
- `used`/`limit` are under the header MAC, so ignoring them is a choice,
  not a hole. Don't copy them into the backup volume's accounting:
  count what was stored.

**SS-L1. Records are stored before the footer proves the stream whole.**
That's inherent to streaming, but the contract has to be explicit (it's
in a comment today):
- Everything `store` takes stays pending, and a failed receive drops all
  of it.
- `TESSERA_OK` from `tessera_ss_receive` does *not* mean the version
  exists. Step 3 still has to walk the closure from `h.target` (set,
  chunks, every manifest and blob they name) through `have` before
  recording the version.
- A test should cut a stream after a valid BLOB and confirm nothing
  pending survives.

**SS-L2. Bound the work, not only each record.** The loop runs until
END_TARGET, so a stream that keeps sending HAS records (or valid BLOBs
repeated from an older stream of the same group, which also pass AEAD
and re-id) never ends. The footer MAC refuses it only at the end. Add
`max_records` and `max_bytes` to the receive options (horreumd sets them
from the disk's free space and the sender's declared count), and refuse
a repeated id (a HAS or BLOB already seen in this stream). `have` is the
caller's lookup: on a big disk make it O(1) (the pack bloom or index),
not a scan.

**SS-L3. Scratch buffers.** 2 × 16 MiB per receive is fine in userspace.
In the kmod (B1), `malloc(M_WAITOK)` of 32 MiB per receive is heavy and
can stall. Size the buffers to the largest blob actually seen (grow on
demand), or take them from a UMA zone sized to the core's real maximum
blob, and keep the full wipe of `pt` at exit.

**SS-L4. Inode chunks are raw structs.** `memcpy` of
`tessera_inode_record_t` makes the format the in-memory layout. That's
fine across arm64 and amd64, which are both little-endian. Add
`TESSERA_STATIC_ASSERT` on its size and key offsets, so a field change
can't silently change the on-disk chunk format.

**SS-L5. `restore_clean` and symlinks.** It checks `r->size` against
`TESSERA_RESTORE_SYMLINK_MAX`. The writer of the symlink's *content*
must check the target's real length the same way, because the size field
and the blob are separate. Also refuse a target containing a NUL. Hard
links: once inode numbers are remapped (B0-M1), a restored link count
must match the directory entries actually seen, or be recomputed.

## B0 step 1-2 recheck (`eb2c56744`)

SS-L1 to L5 are fixed. I ran the core suite here too (after installing
`libmd-dev libssl-dev`) and got `host tests: 50 passed, 0 failed`, plain
and under ASan/UBSan. Replays are refused through `have`, and `discard`
runs on any failure after a store. One nit: `max_records` and `max_bytes`
of 0 mean *unbounded*. Make 0 a refusal, or have the kmod and horreumd
always pass a value, so a bound can't be forgotten into "off".

## B0 step 3 host side (`51ebe35bc`)

`tessera_ss_walk` and the bound refusals look right. The walk is
iterative, every opened blob is re-id'd and wiped, chunks are tied to
their named range, unknown kinds are `ECORRUPT`, and the node bound
counts first visits. No High or Medium.

**W-L1. Check the version's root.** `root` is decoded and then never
used. Refuse a set whose root inode isn't in it, or isn't a directory,
so a version that can't be mounted is never recorded as one.

**W-L2. Directory entries aren't checked against the set.** Flat
directories, 2L buckets and B-tree leaves name inodes, and the walk
doesn't confirm that each one is in the version's set. The read-only
mount (and the B1 restore) must:
- treat a dangling entry as `ENOENT`, not as a hole into the volume's
  own table;
- refuse a directory named by more than one entry, or by one of its
  own descendants (a cycle), before walking it.
The cheapest place is a pass in the walk (collect directory inode
numbers, count references). Otherwise B1's mount does it.

**W-L3. Xattrs and ACLs on restore.** v1 xattrs are inline and v1 has
no ACLs (tessera-vfs §7.3–7.4), so nothing is missed today. When the
blob-valued xattr form or NFSv4 ACLs arrive:
- the walk must follow the value blobs;
- `restore_clean` must drop ACL entries, because their uids belong to
  the old machine and could grant another person here access;
- it must also drop xattrs outside the `user.` namespace.
Put a comment at the `XATTR_STORE` case saying so.

**On the deviation** (receive into an image, renumbering and nlink move
to B1 in the kernel): accepted, since the kmod owns the on-disk
invariants. Keep the *logic* host-testable, though:
- Write the renumbering map (old ino to new), the directory-manifest
  rewrite and re-seal, the nlink recount and W-L2's checks as pure
  core functions over a walked version, with host and ASan tests.
- The kmod then only allocates numbers and commits.
- The VM test keeps B0-M1 and M2's cases: overlapping numbers, a setuid
  file owned by another uid, a device record, a cut stream leaving
  nothing pending.

## B0 step-3 fixes and the first B1 core piece (`59460ef84`)

W-L1 to W-L3 are fixed, and so is the Contacts cause Low (`a7f962f02`).
`tessera_version_load` is sound on the points you asked about:
- A hard-linked directory, or one named twice in a single parent, fails
  as a second parent (`EINVAL`).
- An entry naming the root is `ELOOP`, and so is a cycle (bounded by n
  steps).
- A dangling entry is `ENOENT` and never falls back to the volume.
- nlink comes only from reached directories.
- Unreached subtrees are dropped.

No High or Medium.

**VR-L1. Allocate the renumbered range as one block, in 32 bits.**
`first_free + rank` is only collision-free if the kmod takes
`[first_free, first_free + count)` in a single step under `flush_mtx`
(bump `sb.next_inode_no` by `count`, where `count = n - unreached - 1`)
*before* it writes anything, so a concurrent create can't land inside
the range. Also note that `tessera_fs_alloc_inode_no` truncates to
`uint32_t`. Refuse a restore where `first_free + count` exceeds
`UINT32_MAX`, or the in-memory walk's limit (`next_inode_no + 65536`,
around line 7921), rather than wrapping into live numbers. Check that
`root_to` is outside the range and that `first_free >=
TESSERA_INODE_FIRST_USER`. Expose `count` from the version so the kmod
doesn't recompute it. The manifest rewrite must treat
`renumber() == 0` as an error and never write a 0 entry.

**VR-L2. Names aren't checked.** `"."` and `".."` aren't stored (the
kmod synthesises them at readdir), so a stored one makes the load fail
(`".."` as a second parent; `"."` as a self-parent ends as `ELOOP`).
That is safe but has no specific test or message. For the B1 rewrite,
which writes names into a live volume, also refuse in `vdir`:
- names that are empty, `.`, `..`, or contain `/` or NUL, or are longer
  than the name maximum;
- duplicate names in one directory.
A test for each.

**VR-L3. Type versus manifest kind.** A directory with a file's manifest
is `ENOTDIR`, but the reverse isn't checked. A regular file or symlink
whose manifest is a `DIRECTORY` kind passes. Require REG to be INLINE,
CHUNK_LIST or CHUNK_TREE (or zero), and LNK to be SYMLINK or INLINE,
whatever the format really uses, so the kmod never reads a file through
a directory manifest.

**Rank order.** Source inode order is fine: it's deterministic, it keeps
the source's locality (chunk ranges stay together on the new volume),
and since it reveals nothing beyond the source's own ordering, it leaks
nothing. Every directory manifest is opened twice (once per pass), and
each directory is bounded by `max_nodes` separately. That's fine for B0.
In the kmod, cap total opens across both passes too.

## Restore rewrite (`f20d40a5e`)

VR-L1 to L3 are fixed. I ran the core suite here: 50 passed. I checked
the points that could hurt and found nothing new:
- Ranks skip both dropped and unreached inodes, so the highest number
  is `first_free + count - 1`, inside the range `restore_check` proves.
- `vr_child` refuses a kept child whose number comes out as 0.
- `restore_check` bounds `ino_limit` by `UINT32_MAX` and keeps `root_to`
  out of the range.
- Symlinks are re-read and checked against their real target.
- Entries naming a dropped device go with it, which leaves the parent's
  link count right, since only directories add to it.

The two surviving mutants are redundant checks, which is fine. Keep the
B-tree key-order mutant as a known survivor in the test's comment, so it
isn't mistaken for missing coverage later. No new findings. B1 design
note next.

## B1 kernel plan (`4c1a788d6`, backup.md §12)

The shape is good. There is one node, sessions live in cdevpriv and die
with the open, plain mode doesn't exist, and HAVE stays in the kernel.
Pending packs sit under `__open_xfers`, and a version is recorded only
after the closure walk and `version_load`. The restore commits once into
an empty folder. No High.

**B1-M1. The kernel has to enforce adoption (BK-M3), not horreumd.**
Today `RECV_BEGIN` checks only `COMPAT_BACKUP`, so a taken-over horreumd
can send any persona to any attached backup disk, including one that
belongs to another person or a Work-only disk.
- Make adoption a kernel fact. When Vestibulum writes the envelope on
  the person's press, it also registers `(key uuid, group id)` on that
  backup volume (a record under the volume's VK).
- `RECV_BEGIN` names the group, and refuses one the volume hasn't
  adopted. `SEND_BEGIN` with a recv session refuses a group mismatch.
- That also answers the HAVE-oracle question. HAVE then only ever runs
  against a volume adopted for the *same* group. Keyed ids differ
  between groups anyway, so the stream size can reveal only what the
  person's own backup of that persona already holds.

**B1-M2. Don't let the stream pass through horreumd in v1.** With
`SEND_NEXT` filling a userspace buffer, horreumd holds the sealed stream
and can write it anywhere it can write. BK-M2's "target must be a
backup volume" is then horreumd's promise, not the kernel's. Until
network targets exist, either:
- make SEND require a recv session and move the bytes kernel to kernel
  (`BK_COPY {volume, domain, backup volume}`, with horreumd only driving
  and polling progress), or
- keep SEND_NEXT but jail horreumd with no writable storage outside the
  node, and have the VM check prove it (no writable mount, no network).
The first is simpler and smaller. Add a send-to-file mode later for §8's
servers, under its own grant.

**B1-M3. Restore authority.**
- The person's dir fd should carry Capsicum rights limited to what the
  ioctl needs (`CAP_IOCTL`, `CAP_FSTAT`, `CAP_LOOKUP`), and the service
  EBADF rule must still apply to horreumd's own `openat` through it, so
  it can't list or read the folder.
- The fd is single-use: the kernel marks the target directory "restore
  in progress", and a second `BK_RESTORE` on it, or one on a folder
  that has since gained entries, is refused.
- "Owner from the target directory" fails when the directory is
  root-owned (portcullisd's 0700 `persona-apps/*`), because everything
  would come back as root. Require the target to be owned by the
  persona's uid, and take uid and gid from the persona, not the
  directory.
- The VM check needs a case where horreumd's `openat(dirfd, …)` gets
  EBADF.

**B1-L1. GC of a locked group's versions.** On a backup disk most groups
are locked most of the time, so keeping their packs whole means
dropping a version frees nothing until the person unlocks. That isn't
an attacker lever (packs come only from receives, which need the key),
but it breaks §5's retention: the disk hits 90%, the oldest weekly is
dropped, space doesn't come back, and backups stall. Either:
- have horreumd retire versions only while the key is loaded (a backup
  runs then anyway) and count space as freed only after that GC, or
- record each version's pack list (under the volume's VK, no key
  needed) and refcount packs per version, so GC frees whole packs
  without opening manifests.
Test: drop a version while locked, unlock, and confirm the space returns.

**B1-L2. Session bounds.** A send holds a snapshot on the live volume
for as long as the descriptor is open, so a stuck horreumd pins space
forever. Give each session a sysctl lifetime (say 6 hours) and an idle
timeout, and log the drop. Bound the in-kernel `INODE_SET` build too (a
sysctl cap on records and bytes, with ETOOBIG), because a domain with
tens of millions of inodes shouldn't be built in kernel memory all at
once. Stream the chunks instead.

**Your questions**
- *HAVE oracle*: covered by B1-M1. With a group match and adoption, HAVE
  answers only within the person's own backup of that persona.
- *Restore authority*: B1-M3.
- *GC lever*: not a space attack. It's a retention bug (B1-L1).
- *Generation check at SEND*: yes. With a recv session, SEND_BEGIN should
  refuse a snapshot generation at or below the target's newest version,
  and set the stream's `source` to that newest version itself, so the
  incremental chain is the kernel's choice. Receive keeps its own check
  as well.

## B1 step 1 (`618e3ac2d`)

This is a syntax check only. Like you, I haven't built or loaded it.
Here's what holds:
- `FEATURE_BACKUP` can come only from the format path, and only together
  with a recovery slot.
- `GROUP_ADOPT` goes through the unjailed, `PRIV_VFS_ADMIN` gate with
  the other group ioctls, and is refused on a disk that isn't a backup
  volume.
- The node rechecks permission on every ioctl, and caps sessions at 4.
No High.

**K1-M1. The node's mode doesn't fit horreumd's own uid.** At
root:wheel 0600, only uid 0 can open it, so horreumd would have to run as
root inside its jail. That contradicts §2.4 ("own uid") and hands a
taken-over horreumd root in the jail. Have the devfs ruleset for
horreumd's jail set the node `group _horreum mode 0660` (devfs rules can
do that per jail), keep it at 0600 on the host, and have the VM check
prove two things: horreumd's uid opens it, and any other uid in the jail
is refused.

**K1-L1. Expiry must free the session's holds, not only refuse the next
call.** `ETIMEDOUT` fires only when horreumd calls again. A horreumd that
stops calling keeps the session, and from step 2 on its held snapshot,
until the fd closes. When step 2 adds holds, add a callout (or a check
on every open and at GC) that releases an expired session's snapshot and
pending packs. Test it with a session left idle past the limit while GC
runs.

**Your questions**
- *Unjailed root.* It isn't a boundary, since root can load a kmod
  anyway, but it is surface. Put it behind a loader tunable,
  `kern.tessera.backup_host=0` by default, that the VM check sets. In
  normal builds only horreumd's jail then reaches the node.
- *A token for `GROUP_ADOPT`.* Not in the kernel. It can't verify a
  frescod press, and the real binding is already there: adoption needs
  the persona's GK in the keyring under the *backup volume's* uuid, and
  only arcad loads that, after the persona is unlocked. Two
  requirements, though:
  - The press check lives in Vestibulum (a spent activation token, bound
    to the disk's uuid) before it asks arcad to load and adopt.
  - Keep the kernel's "adopted" log line, and add the key uuid and the
    volume to it, so an adoption without a matching Vestibulum log entry
    is visible.

## B1 step 2, first half (`484e1f705`, `13d526750`)

The GC_ROOT_LIST codec is strict, and the GC pass fails safe on every
error it sees: a locked group is kept whole, an unreadable set or chunk
keeps the group whole, and a damaged list or name aborts the pass. As
before, I read it but didn't build it. You asked whether a version blob
can be freed while its version is still listed. Three paths can:

**G-M1. Record domains belong to the origin, not to the backup volume.**
`tessera_fs_domain_group(tmp_, _vr[_j].quota_domain)` looks up a domain
id from the *source machine* in the *backup volume's* domain table, and
`quota_domain == 0` falls to the backup volume's default domain. Two
machines (or a machine and the backup disk itself) number domains
independently. So:
- The normal case maps to no group, or to the wrong one. That gives
  `EINTEGRITY`, and the group is kept whole on every pass, so GC never
  frees anything and §5 retention stalls (as in B1-L1).
- If two adopted groups' domain ids collide the wrong way, the
  mismatch handling (next point) frees the other group's blobs.
Fix: a version's records are checked against the *version's* domain,
the one received in the stream header and stored with the version
(group, domain id, salt), not against the volume's quota table. Test:
two machines' versions on one disk whose origins use the same domain
ids.

**G-M2. On a mismatch, keep every group involved, or abort.** When a
record's group isn't `_vg`, the code keeps only `_vg`. Suppose the name
says group X, but the set opened under Y's keys (the fetch picks the
group by pack): Y's blobs reachable only through this version are then
never marked, and they get freed. Make it `_GC_ABORT("versions-group")`,
or skip both X and the record's group. "Never free what can't be told
live" has to cover the group you didn't expect too. In the same spirit,
check that the set's own pack group is `_vg` before walking it.

**G-M3. HAVE against a blob that is garbage in the frozen scan.** A
receive that runs during a GC pass says `have() = 1` for a blob B that
no root held at the snapshot (dead, waiting to be swept). The new
version then names B without sending it, and the sweep frees it, so the
version is broken the moment it's recorded. The dedup path already has
the SATB touch barrier (#72) for exactly this. HAVE and the pre-sealed
pack add's "already held" check must go through
`tessera_fs_gc_note_hash` too. Test: start GC, drop the only version
holding B, receive a version that HAS B, finish GC, and check that B is
still there.

**Your three specific paths**
- *The erased-group branch in `_GC_WALK_RECORD`*: not reachable for
  versions once the domain check passes, since the group is loaded.
  Crypto-erase has to remove the persona's VERSION roots in the same
  commit (BK-L1), though, or restore and List will show versions whose
  blobs are gone.
- *Leaf trust*: `TESSERA_INODE_FLAG_MFT_LEAF` comes from the origin's
  record. It's authenticated, but it is still another machine's claim.
  Version walks are rare, so turn leaf trust off for VERSION records
  and pay the fetch.
- *Dedup skip (#134)*: `_gc_push_dup` skips the descent when a hash was
  pushed earlier. That's only sound if every earlier push of a
  *manifest* hash also walked it. The new `_GC_PUSH_HASH(_gr.pinned_hash)`
  for non-VERSION roots pushes without walking. Today that's harmless,
  because those roots are walked elsewhere, or there are none. Add an
  assertion, or a comment at that line, that a root's hash is pushed
  only if its walk is guaranteed.
- *The frozen registry*: fine for blobs written after the snapshot (they
  aren't sweep candidates). G-M3 is the one hole.

## B1 step 2 rest (`43ebce99b`, `b5e52e0ad`)

G-M1 and G-M2 are fixed. The set and chunks are fetched only from the
group's own packs, records are walked in that group with leaf-trust and
the erased shortcut off, a missing set or chunk aborts, and mixed
domains keep the group. The copy meets B1-M1: it requires the disk's
group record with the source's key uuid and suite. It goes beyond B1-M2,
since nothing passes through horreumd. Again I read it and didn't build
it.

**C-M1. A pass's slot check happens once, so the window you name is real
and the load-back doesn't close it.** `tessera_fs_bk_protect` reads
`bk_recv` once per pass. A copy that takes its slot *after* that relies
only on the touch filter, and the filter is checked at the gated apply.
The order that breaks it:
1. the apply checks touches for B and finds none;
2. the copy's probe answers "held" for B and notes the touch, too late;
3. the copy's load-back reads B, which still exists;
4. the version is recorded;
5. the same apply then frees B's pack.
The load-back catches the free only if the free lands before it. Fix:
have the apply re-read `bk_recv` under the same gate it frees under
(the slot is taken under the flush gate too), and skip a group that has
gained a slot since the pass's protect. Then a slot taken before the
apply makes it skip the group, and a slot taken after means the frees
are already done, so the probe answers "not held" and the copy sends B.
A cheaper alternative: once the slot is taken, the copy waits for any
in-flight pass to end before its first probe. Either way, a VM test with
a GC pass forced over a copy (a sysctl delay at the apply) proves it.

**On your other points**
- (b) The hold broken past `max_retention` with ESTALE: fine. Make sure
  ESTALE also drops the pending packs at once, not only at the next
  pass, and say in the CLI and Curia "the backup restarted because the
  disk is very busy", rather than a raw error.
- (c) No stream between the halves is accepted. Every blob is still
  opened and re-ided, and B1-M2's concern is gone because the bytes
  never leave the kernel.
- (d) The kept domain record is fine. Refuse that local id as a quota
  domain for anything created on the backup volume itself (a new inode,
  or QUOTA_SET), so nothing else lives under it.
- (e) A retry once, then fail: fine. Log both loads' missing count.
- (f) Erase dropping versions first, in their own commit: right.
- LIST without a key reveals generations and count, and nothing more.
  RETIRE requires the key and never takes the newest. Both are right.
- Ids met are kept by their first 16 bytes. Keyed ids can't be steered
  without the key, so a collision at 2^21 is negligible.

## C-M1 recheck (`d310bd55a`)

Fixed. The apply reads `bk_recv` and spares every dead candidate whose
pack belongs to a slotted group. That closes the window only if a slot
can't be taken between this read (under `flush_mtx`, then released) and
the last free. That holds because slots are taken under the flush gate
and the apply holds the gate until it's done. Put a `sx_assert` (or the
gate's equivalent) at both places, the slot take and this read, so a
later refactor that drops the gate here fails loudly. (b), (d) and (e)
are done as asked. The restore record's `parent_dir_inode` and
`quota_domain` are right. Nothing else is open before BK_RESTORE.

## BK_RESTORE (`82fac35cd`)

I read it and didn't build it. B1-M3 is met:
- The owner is taken from the domain root's uid, and a folder that uid
  doesn't own is refused.
- The target has to be a folder *inside* a domain of the same group and
  key uuid, never the domain root.
- The folder must be empty, checked again under its vnode lock at the
  final commit, so a second restore into the same folder, or one after
  it has gained entries, fails.
No High.

**Your questions**
1. *The dup made before the call*: acceptable. The close adds little.
   What protects the folder is the rights limit (`LOOKUP|FSTAT`), the
   empty check at commit (so a dup can't restore twice) and the service
   EBADF rule on horreumd's own `openat`. Keep the close, and make the VM
   check prove the rule: horreumd's `openat(dupfd, "anything")` after a
   restore gets EBADF or EACCES.
2. *Salt*: right to refuse. For the new-machine step, the domain has to
   be made with the salt and dedup policy from the disk's kept record,
   MAC-checked under the group key in the kernel, never with values
   horreumd passes in.
3. Fine.
4. *Vnode lock, then gate*: that matches `vop_mkdir` and `vop_create`
   (dvp locked, then `flush_gate_enter`), so the order is right. Run the
   VM check on a WITNESS kernel once to confirm. *A failed put*: records
   left unnamed are inode-table entries that nothing frees (RS-L1).
5. The set and chunks unnamed on the target go at the next GC once the
   slot is released, so that's harmless. You could leave them out and
   load back with the set and chunks fetched from the disk. That's your
   call.
6. See RS-L2.

**RS-L1. Make the record puts atomic, or undo them.** Either put the
records and the folder's repoint in one journal transaction, so a
failure rolls back all of them, or on a failed put delete the records
already put before releasing the gate. Otherwise every failed restore
leaks inode numbers *and* records that no GC pass reclaims. Test it with
a put forced to fail halfway (a sysctl fault point), then check the
inode table is as it was.

**RS-L2. Kernel memory scales with the version.** `out` holds
`count × sizeof(record)`, on top of the version's own records and its
nlink, parent and rank arrays. With `backup_max_nodes = 2^21`, that's
several hundred MiB of `M_WAITOK` kernel memory for a large persona,
which can stall a small guest. Build and put the records in batches
(256 at a time, in rank order; the directory manifests are already
built before the puts), and cap total restore memory with a sysctl that
refuses with ENOMEM up front, not mid-way. RS-L1's transaction then has
to span the batches, or the undo list has to.

## BK_RESTORE recheck (`76d4a163d`)

RS-L1 is fixed. The folder's record goes last, failed puts are deleted
under the gate, and the fault-point test covers it, including after a
remount. For RS-L2 your pushback is right. Batching puts before the
single gated commit would let an intervening commit make unnamed
records durable, and that is worse than the up-front 256 MiB refusal.
Keep the refusal.

**RS-L3. Drop `CAP_LOOKUP` from the accepted rights.** A dup with
`LOOKUP|FSTAT` can't `openat` (ENOTCAPABLE, as your check shows), but it
can `fstatat(dup, "name")` and `faccessat`. That tells horreumd which
names exist in the restored folder, along with their sizes, modes and
times, unless the service EBADF rule also covers lookups. The kernel
uses the vnode directly, so the restore doesn't need `LOOKUP`. Accept
`FSTAT` alone (or `FSTAT|IOCTL`), and add `fstatat(dup, <a restored
name>)` to the VM check, expecting ENOTCAPABLE. Nothing else is open in
B1 apart from the VM run.

## Copy without a snapshot (`72197d3f9`)

Holding one commit plus a source-side slot is a sound replacement for
the snapshot. Your three GC paths:

- *Compaction of partly-dead packs*: scrub compaction (E4.7) rebuilds
  only **plain** packs ("a scrub's partly-dead plain packs"), and in pass
  2 a group pack goes to `next_p` when its group is skipped before
  anything notes it. Group packs are never rebuilt, so the source slot
  covers this. Keep a comment at `tessera_fs_scrub_compact` saying group
  packs must stay out of it, and add a KASSERT, because the copy depends
  on that.
- *Deferred-dedup dead extents* (`tessera_fs_dead_extent_drain`): these
  return the *duplicate* copy's extent, and the registry keeps the
  canonical one. The copy reads by id through the registry at read time
  (`fetch_group_blob`), never by a location cached at capture, so this
  is safe. Make sure nothing in the job caches a pack offset across a
  gate release.
- *Overlay after the flush*: this is the one to check. The flush runs
  *before* `flush_gate_enter`, so writes can land between the two. If
  `s->inode_tree` under the gate holds in-memory records that aren't
  committed yet (dirty since the flush), the capture takes records that
  name blobs still in the overlay. Their raw fetch from packs then fails
  (ENOENT) and the copy fails. That's safe, but it would fail
  constantly on a busy machine. Either capture only committed state
  (flush with the gate already held, if the flush allows re-entry, or
  read the committed tree's root), or let the fetch fall back to the
  overlay for the group. It's not a correctness hole, since it fails
  closed. j->gen then names the last commit, which is right.

**(b) Holding the gate for one pass.** It blocks every create and commit
on the whole volume, all personas included, for one scan of the inode
tree, which is about 1 s on a few million inodes. Accept it for v1,
with two changes:
- Record the hold time in the log or a stat, and fail with EBUSY past
  a sysctl, so a huge volume can't freeze the desktop.
- If the inode tree's committed root is copy-on-write, pin that root
  and walk it without the gate later. That's the right shape.

**(c) Slots.** One per copy on each mount, four per mount, and at most
four sessions: fine. A slot also stops reclaim for that persona's packs
on the **live** volume for up to an hour. On a nearly full laptop,
refuse to start a copy (or end it) when the source is below a free-space
floor, rather than let the person's writes hit ENOSPC because a backup
is running.

No High or Medium.

## B2 plan (`a90104a19`, backup.md §13)

**B2-H1. A restore hands a whole persona's history to whoever holds the
folder.** §13.4 allows RESTORE from "the person's app holding the folder"
and from a console or workspace "into a folder it already holds". The
client *narrows a dup* to CAP_FSTAT and sends it, but it **keeps its own
full-rights descriptor** to the same folder. Once the kernel has
restored the version (every file of the persona, including ones deleted
since and ones that app was never given), the client reads it all
through the descriptor it kept. The kernel's checks don't help: the
folder is in the person's own domain (Personal's home is owned by the
person's uid, so the owner check passes), and a picker `NewFolder` costs
one press that meant "make a folder", not "give this app my files".
Consoles and workspaces run arbitrary code (this review's standing
premise), so "no more than it could write itself" understates it: the
caller gets more than it could *read*.

Fix:
- A whole-version restore is the person's act, so it starts only from
  Curia's Backup pane or Files (system components), with a press token
  bound to (disk, persona, generation). The same press goes in the CLI's
  case, which uses a Sigillum sheet as `arca-pass` does.
- The target folder is made by Scrinium *for horreumd*. Scrinium creates
  the empty folder and sends the CAP_FSTAT descriptor straight to
  horreumd with the press, and the client never holds it. That makes
  the dup question moot.
- RESTORE from an arbitrary app or console uid is refused.
- `backup restore` asks for that press. It doesn't open the folder
  itself.
- VM check: an app that picked a NewFolder and asks for a RESTORE gets
  refused.

**B2-M1. STATUS and LIST cross personas.** A console or app uid belongs to
one persona, but STATUS answers "each persona's last version". That
tells a Work console that a Personal backup exists and when it last ran,
and the reverse. Answer a persona's uid only about its own persona; only
the person's login uid and Curia see all of them. Also bound NOW: at
most one queued copy per persona, with repeats within, say, 10 minutes
coalesced. Each copy holds the source gate for up to 2 s for every
persona, so a console looping NOW would stall the desktop.

**B2-M2. Bind the adoption press to the persona too.** "Token bound to
the disk's uuid" lets a press on "Back up **Personal** to this disk"
be replayed or relabelled as `BACKUP_ADOPT { persona: Work }`. Bind the
token to (disk uuid, persona), and show both in the sheet's words. arcad
`GK_ADOPT` should also accept only dispensatord's uid, and only while
that persona is unlocked.

**Your questions**
- *Should horreumd see consoles at all?* Only for STATUS, LIST and NOW,
  scoped by B2-M1. Not for RESTORE (B2-H1), and not RETIRE, which is
  already Curia-only.
- *Adoption in dispensatord*: yes, that deviation is right. It is
  already the unjailed root media daemon that checks Sigillum presses
  (`FORGET`), and it owns the mount. With B2-M2 the press means exactly
  one persona on one disk. The envelope file is written root 0600,
  `O_EXCL`, inside the sealed layer, and dispensatord never holds K_p,
  only the sealed box. That's fine.
- *Stateless discovery by BK_LIST EPERM*: it leaks only to horreumd,
  which may know which of this person's personas go to which disk. It
  probes only groups that BackupSources named for the logged-in person,
  so it learns nothing about another person's groups on a disk. Keep
  it.

**Lows**
- *BK2-L1.* Unmount backup disks at logout, when the VK unloads, and
  don't keep them mounted at `/var/db/atrium/backup` across sessions.
- *BK2-L2.* When ENOSPC stops copies because nothing is due to retire,
  post a Praeco notice ("the backup disk is full") instead of only
  recording a status. The same goes for "locked, waiting" lasting more
  than a day.
- *BK2-L3.* A persona without a recovery public key gets no envelope.
  Say so at adoption time, before the press, not only afterwards.

## B2a (`86b5b0a64`, horreum/)

Ran it here: 16 host tests pass. The wire gate matches §13.7:
- RESTORE comes from Scrinium only and RETIRE from Curia only.
- Persona callers are scoped to their own persona, and anyone else is
  refused.
- Frames are capped from the header, and unknown fields are refused.
No High or Medium.

**Your two questions**
- *UTC days.* For someone in IST, the daily bucket ends at 05:30 local,
  so "Tuesday's backup" is really the 05:29 Wednesday copy. The weekly
  bucket `time / WEEK_NS` starts on a Thursday (the epoch's weekday).
  Neither loses data, but the restore browser will name the days by
  local date, and the copies kept won't line up with them. Bucket by
  local date: horreumd gets `/etc/localtime` as Mail's engine does,
  and uses `localtime_r` for (year, yday), and ISO week numbers
  (Monday start) for weeks. Then DST's 23 and 25 hour days fall out
  correctly (H2a-L1).
- *`Caller::Login` gets `Scope::All`.* That's right as long as no
  untrusted code runs as the login uid. Apps, consoles and workspaces
  each have their own uids, so today only the person's session
  components do. Pin it in a comment at `allowed` ("the login uid runs
  no app code; if workspaces ever share it, this becomes Scope::Only"),
  and make the uid-to-Caller mapping in horreumd refuse a login uid
  that the app registry also lists as an instance or workspace.

**Lows**
- *H2a-L2. `press_ok` only checks the format* (64 hex). That's fine for
  the wire layer, but the server must **spend** the token with Sigillum
  and frescod, bound to (disk, persona, generation) for RESTORE and
  RETIRE, before acting. Add a test that a well-formed but unspent token
  is refused, once B2c has the server.
- *H2a-L3. A full disk with no weekly version.* On a small disk that
  fills within 30 days, `full` finds no weekly to retire, so nothing
  goes and copies stop on ENOSPC. Fall back to the oldest daily, then
  the oldest of the last 24 hours, never the newest, and test with a
  disk that is full at day 10.
- *H2a-L4. Future-dated versions are kept forever.* That's right for a
  clock that went back. But a clock that ran in the future for weeks
  leaves hundreds of hourly versions that never age out. Once the
  newest version's time is sane again, bucket a future-dated version by
  generation order between its neighbours, or by its receive time on
  the disk, instead of exempting it.

## B2b part 2 (`c51315e7c`, dispensatord)

The shape is right. A backup disk mounts `nosuid,noexec` in a root-only
place, gets no stick server, grant or picker path, and is filtered out
of Scrinium's places, and FORMAT backup without recovery is refused. No
High or Medium.

**(1) The parent-dir check.** It holds today: `/var/db` and
`/var/db/atrium` are root's, and nobody else can write there, so nothing
can swap `backup` for a symlink between `symlink_metadata` and
`nmount`. Two hardening Lows:
- *B2b-L1. Move the root out of `/var/db/atrium`.* That tree is a jaild
  nullfs source (`etc/jaild.policy.toml`: users' policy.toml for choragusd)
  and is mounted read-only into the share sheet and forum-wm's session.
  Nullfs doesn't show submounts, so nothing leaks now. Still, keeping
  backup mounts under a tree several jails see (and that a future rw
  grant could expose) is needless. Use a root of their own, such as
  `/var/run/atrium/backup` (gone at reboot, as mounts are) or
  `/var/db/atrium-backup`, and check every component (root-owned, no
  group or other write), not only the last.
- *B2b-L2. The per-uuid mount point.* `create_dir_all(mnt)` at line
  2582 ignores errors and doesn't check what's there. Create it with
  `DirBuilder::mode(0o700).create`, then `symlink_metadata` it (a real
  directory, root, empty) before `nmount`, as `backup_root` does for
  the parent.

**(2) An older copy of a backup disk.** Mounting it read-only is right.
Restoring from an older disk image is a real need (a disk put back from
a safe). But it should never look current:
- `Volume` and BK_LIST mark it `older_copy`.
- horreumd never copies to it or retires on it (a read-only mount
  refuses that anyway).
- Curia and Files say "an older copy of this disk: read-only, for
  restore", along with the newest generation it holds.

## B2b part 3 (`58b94254d`, arcad GK_ADOPT/LOAD/DROP), and `84cd1138e`

`84cd1138e` takes in B2b-L1, B2b-L2 and (2). For the arcad part, the
design is right:
- Only dispensatord may call.
- ADOPT and DROP answer NEEDS_VERIFICATION first. That's a Sigillum
  user verification, which is stronger than a bare press, and it binds
  the persona and the disk through the item's scope.
- The 56-byte scope keeps the copy out of `VK_*` matching.
- Lock, unlock, destroy and VK_RETIRE all treat the copy as the
  folder key.
I read it and didn't run it. No High or Medium.

**Your questions**
1. *high_water 0 for the copy*: fine. Rollback of the disk is the VK's
   job (arcad's highest generation per volume key). A rolled-back disk
   opens only as an older copy, read-only, and loading the group key
   for that is right, because it's how a restore reads it. The group
   record's own generation lives inside that volume, so the VK's check
   covers it.
2. *The label in the sheet*: have arcad look it up itself. arcad already
   holds the disk's VK item (the source of `Trusted.label`), so
   `GK_ADOPT { persona, disk uuid }` should take no label, and arcad
   should name the disk from its own item for that uuid, refusing if
   there is none. Then the words in the sheet can't disagree with the
   uuid the item is scoped to, even if dispensatord is wrong or taken
   over. Keep the `sheet_text` strip, since the label is the person's
   own text.

**B2b-L3.** GK_LOAD at mount should load copies only for personas that
are unlocked *now*. A persona that unlocks later gets its copy loaded at
`V_UNLOCK_PERSONA` (for each backup disk that is mounted). Test it:
mount the disk while Work is locked, then unlock Work, and check that
BK_COPY for Work stops answering EACCES.

## Disk naming (`327b27570`) and versions per domain (`95168b602`)

`327b27570` is right. arcad names the disk from the person's own group-0
VK item and denies with no sheet when there is none, and the words now
say a disk restores here only.

`95168b602` is a good catch: per-group versions silently dropped a
group's second domain. Versions keyed per (group, domain), with domain
0 refused, are right. On your reasoning and the open question:

**PD-M1. Nested domains.** The VM check's second domain is a *sibling*
(`$M/personal` and `$M/papps`). In home.rs, though, a persona's domains
nest: a visible folder is a domain inside the home tree. A directory in
the outer domain then has an entry naming the inner domain's root
inode. The capture takes only records whose `quota_domain` is the
outer one, so the inner root isn't in the outer version's set, and
`tessera_version_load` refuses the dangling entry with ENOENT. The
outer domain's copy would then fail every time. The fix needs a
decision about the boundary, and either half works:
- At capture, record an entry whose child is another domain's root as a
  *boundary*. The load skips it (no ENOENT, no nlink), and a restore
  leaves no name for it (or a placeholder folder named for the inner
  domain's own version).
- Or back up the persona's domains as one version per group again, but
  with the set covering every domain of the group (records keep their
  domain). That sounds like the per-group design, except the capture is
  over all of the group's domains at one commit, so EALREADY can't
  arise.
The second is simpler for restore ("restore Personal as it was at 14:00"
gives one consistent tree), and it's what Time Machine does. I'd
recommend it, but it's your and Shankar's call. Either way, add a VM
check with a nested domain (`mkdir $M/personal/docs/inner`, then
`tessera-quota-set` on it, in the same group).

**Kept domain record, one per group, because salts are all zero.** The
reasoning holds today: with `SALTED` unbuilt, `K_gid[d]` is the same for
every domain of a group, so one record's id key serves all of them.
Two notes:
- *PD-L1.* Make it fail loudly when that changes. BK_COPY should refuse
  a domain whose salt isn't zero, or whose dedup policy differs from the
  kept record's (EINVAL today, but say why in the log: "per-domain kept
  records are needed"). A domain under `deferred` and another under
  `global` in the same group already trip the policy comparison. Check
  whether home.rs can make that mix, and if it can, the kept record
  has to be per domain now.
- *PD-L2. Other things keyed on group alone.* I looked:
  - `bk_recv` slots: per group, correct, since packs are per group.
  - GC's VERSION walk: correct, the domain is now in the name.
  - `tessera_gc_roots_drop_group` and erase: correct, the whole group.
  - The restore's target check compares against the one kept record,
    which is fine today (PD-L1).
  - The copy's "records of one domain" filter keys on the job's domain,
    which is correct.
  I found nothing else.

## Boundaries, horreumd core and binary (`e4f8eeab4`, `efc33ffa2`, `fca50958c`)

PD-M1 and PD-L1 are taken in (boundaries, which load skips and restore
leaves out, and a loud refusal of a salted copy), with a nested-domain
VM check. horreumd matches §13.7:
- The login uid counts only when the registry doesn't list it.
- Curia and Scrinium count only when system-installed, in Personal.
- RESTORE and RETIRE are theirs only.
- Persona callers are scoped to their own persona.
- `Purpose::Backup` is allowed only for `Label::Horreum` in sigillumd.
- The node is 0600 to 65064 through devfs ruleset 37, behind a jaild
  allowlist naming only horreumd.
Read only, not run. No High or Medium.

**Your questions**
- **(a) Sigillum's sheet instead of a press token.** Yes, and it's
  better. It is user verification (≥ `BiometricSecure`) on horreumd's
  own connection, so a client can't replay or relay it. The words come
  from horreumd's lookup of the version (persona, folder, time,
  restore or delete), and the ceremony id is checked on the answer.
  The service lock is dropped before the wait, so a pending sheet
  blocks nobody else.
- **(b) Caps with an 11-minute sheet.** They're enough. Only Curia and
  Scrinium can start a sheet, and each holds at most 4 connections, so
  at most 8 threads can wait. Persona callers' requests never wait on
  anything. One Low (HD-L1): `serve` spawns the thread *before*
  `slots.take(uid)`, so a flood of connects from one uid creates and
  destroys a thread per connect. Take the slot in the accept loop and
  close the connection unanswered there.
- **(c) Can a restore land somewhere other than the folder the person
  saw?** Not through horreumd. The descriptor comes only from Scrinium,
  which made the folder in its own UI, and the kernel accepts only an
  empty, `CAP_FSTAT`-only folder of the version's group owned by the
  persona. The sheet names *what* is restored (the source folder and
  its time) but not *where* (HD-L2). Have Scrinium send the new folder's
  display name with the descriptor, and add "into <name>" to
  `Purpose::Backup`. Scrinium is trusted for that name, as it is for
  the descriptor.

**HD-L3. 256 boundaries.** A persona with more than 256 nested domains
(visible folders) fails its copy. Make the refusal say why ("too many
folders of their own") in the status, and consider 4096, since a
boundary is one inode number.

## B3 (`f0378339d`, `2e760fa9e`): Settings page and restore in Files

**B3-M1. `Host::backups` trusts a declaration.** `has_cap` reads
`capabilities.backups = true` from the app's *installed manifest*. That
is what the publisher wrote, not what the system granted. "System-only"
is enforced where portcullisd grants and mounts, not here. The
`removable-media/` socket is also mounted for any app the person grants
`removable-files`, so a user-installed app that has `removable-files`
and declares `backups` in its own manifest gets past `Host::backups`.
It can then list backup disks and send BACKUP_ADOPT and BACKUP_STOP for
any of the person's personas, including from a Work instance. arcad's
sheet still has to be confirmed, so the person would see it, but the
authority check itself is a declaration, which the review checklist
rules out. Fix: require `portcullis_policy::installed_by_system(app)`
and a Personal instance, as horreumd's `caller::classify` already does
(and share that helper rather than writing it twice). Test it with a
non-system app that declares `backups` and holds `removable-files`, and
check it's refused.

**Your questions**
- **(a)** Too broad as written (B3-M1). With the system-install and
  Personal checks, and the ops limited to list, ADOPT and STOP, it's
  right.
- **(b)** Fine. `into` should be the name `create_new_folder` actually
  returned (with any " 2" suffix), not the name asked for. Your note
  says it is. Keep `visible()` and the `/` replacement, and also cap the
  length (say 64 characters) so the sheet can't be pushed off screen.
- **(c)** Yes, the place should decide the persona. It's where the data
  lands, and the kernel refuses a folder whose group isn't the version's
  anyway, so a mismatch fails closed. The mapping from place to persona
  must be Scrinium's own (from its place table), never a string a
  client sent. That's how it reads.

**Lows**
- *B3-L1.* "A failed restore rmdirs the folder if it's empty" is right,
  since the restore is one commit and the folder is either empty or
  full. Use `unlinkat(AT_REMOVEDIR)` on the parent's descriptor that
  `create_new_folder` used, not a path, so a rename in between can't
  remove another folder.
- *B3-L2.* The 4-hour wait has to run off Files' UI thread, with a
  progress row and a Cancel button. Cancel closes the connection, and
  horreumd's job ends with the session, so the kernel restore is
  abandoned and the folder stays empty. Test that a Cancel leaves an
  empty folder, which is then removed.
- Not done but owed: the Curia and Scrinium VM checks, and consoles
  getting no socket. Both are fine to defer.

## Side reviews (2026-12-23): Image default, `[app].commands`, dispensatord lost devd events

These aren't Backup, but they're logged here to keep them in one place.

**Image as the default (`ad470ed3a`, check `8c0bdac87`).** This closes
Image M3 and L6: seven pictures opened from a stick through Scrinium,
portcullisd and one `_imagedec` session, the jail went away at quit, and
the 12 MP picture shows no seams at fit or at 1:1. Nothing open.

**`[app].commands` (`fcbe5e06e`, recipes `695ae133d`).** Declarative is
fine as a grant, since it grants nothing. Still, have Opifex refuse at
install a bundle whose `bin/` holds an executable the manifest doesn't
name (entry, workers, pinned role entry, app-settings, commands). It
isn't a security boundary, because the console runs the app's own uid
either way. It does keep "the signed manifest says what the bundle
runs" true for every later audit, and Fabrica's check already holds
recipes to it, so the install side costs almost nothing.

**Lost devd events (`bfe4c6a11`).**
- *Can a local user make /dev names?* No. devfs nodes are made by the
  kernel. md, ggate and fuse device creation are root's, and
  dispensatord reads the host's /dev, not a jail's. The way in is a
  physical device, which is the case it exists for.
- **DE-M1. The two new rules can fight, and a late CREATE restarts a
  stick in use.** Say devd is slow for more than two ticks. Reconcile
  synthesizes the CREATE and starts the server. Then the *real* CREATE
  arrives for a name now held, which "created again without its
  DESTROY" takes as a new disk, so it stops and restarts the server
  under an app that may be writing. The test covers an event arriving
  *between* ticks, not after the reconcile acted. The reverse gap:
  unplug and replug within one tick with both events lost, and the name
  is present at both looks, so the stale server keeps serving a
  different disk. Fix both with an identity check, not names alone.
  devfs gives every new cdev a new inode, so record
  `stat("/dev/<name>").st_ino` (with `st_rdev`) when a disk is started.
  On a CREATE for a held name, or at each reconcile, treat it as a new
  disk only if that identity changed. A same-identity CREATE is a
  duplicate and gets dropped quietly. Tests: a late CREATE after a
  reconcile start makes no restart, and a quick replug with the same
  name and a new inode gets one restart.
- *Restarting a server that's in use*: when the DESTROY really was lost,
  the old disk is gone and its I/O fails anyway, so a restart is right.
  With DE-M1's identity check, that's the only case left. Make the
  release force-unmount the old mount first (through the usual eject
  path, with its "open files lose writes" log line), so the new mount
  never stacks on a dead one.
- `SO_RCVBUF` is best effort, with the result ignored: fine. Log the
  value actually granted once (`getsockopt`), so a capped
  `kern.ipc.maxsockbuf` is visible.

## Restore into a folder Files made: 74779e32a, plus horreumd's log 5263a2bc3 — 2026-12-23

**BR-H1 (High, so the fix doesn't work): step 5 still refuses Files' folder.**
`tessera_bk_restore_begin` now accepts the folder, but `tessera_bk_restore_run`
checks it again under the vnode lock and the flush gate (~40036):
`cur.uid != pol.uid` → EPERM "changed since step 1". `pol.uid` is still
`root.uid`, and `cur.uid` is Files' uid, so every restore Files starts now passes
begin and fails at step 5 with the same EPERM. Put the predicate in one function,
`restore_target_ok(&cur, &root)`, and call it at both places, so that the
re-check also covers gid and mode. Run5 would catch this. Add a positive
control to the check: a folder Files made gets "restored N items", and one
outside the group stays refused.

On the questions asked:
1. **Is a group-writable folder in the owner's group sound?** Yes, with the
   re-check fixed. Only horreumd can open `/dev/tessera_backup`, horreumd takes
   Restore only from Files, and the person confirms it on the sheet. The kernel
   adds that the folder is in the person's own domain and key group and that
   its group is not wheel. The restore also gives the folder the version root's
   owner (step 5 keeps only mode, btime and gen from `cur`), so in effect the
   kernel already chowns it to the person, and horreumd needs no separate chown.
   Say that in backup.md so nobody adds one.
2. **What else is reachable?** Another member of `files-<person>` can't call
   BK_RESTORE. Between begin and step 5 it can add an entry to the group-writable
   folder, which gives ENOTEMPTY, or rename the folder, which the domain re-check
   catches. Both only deny the restore, and Files can just make a new folder.
   Nothing else is reachable.
3. **Is an empty target enforced?** Yes. Step 5 calls `tessera_fs_dir_empty`
   under the vnode lock, before the gate, and refuses with ENOTEMPTY. Have
   `restore_words` word ENOTEMPTY too ("the folder isn't empty any more"), since
   it is now the race a group member can cause.

5263a2bc3's request log uses only horreumd's own words and the peer's uid, and
it skips the Status and List polls, so it raises nothing.

## Backup in consoles: 418ad3f27 — 2026-12-23 (not VM-run)

On the question asked: the socket being visible to the app as well as the console
is acceptable. The console runs as the app's uid, so horreumd couldn't tell the
two apart in any case. Whatever the console may ask, the app could ask by
writing into its own overlay. And horreumd's `Persona(p)` answers give only
that persona's STATUS, LIST and NOW, with NOW coalesced. Say in backup.md that
the mount stays until the jail's teardown, and that this is deliberate.

**CB-H1 (High; it predates this change in `mount_toolbox`, and this change
copies it): root mounts by a path the app controls.** `mount_backup` (and
`mount_toolbox` with `atrium/console`) run while the app is already running.
They `create_dir_all(jail_path/atrium/sockets/horreum)` and then run `mount -t
nullfs … <that path>` as root. mount(8) `realpath`s the mount point, and
`create_dir_all` succeeds on a symlink to an existing directory. Per launch.rs,
the jail's root is the app's overlay root, owned by the app uid ("the app can
make its own /var, /tmp and $HOME there"). So the app can rename `/atrium` away:
a same-parent rename needs write only on the parent, which it owns. It can then
make its own `atrium/sockets/horreum`, or `atrium/console`, as a symlink to any
host directory. The next console open makes root mount the horreum socket
folder, or the toolbox, read-only over that directory, for example over a
policy or config directory, or `/var/run/atrium/...`. Consoles run arbitrary
code, and the app is hostile by default, so this is reachable by anything with a
console.
Fix: make no mount by path inside a tree the app can write. Either:
- make the toolbox and horreum mounts when the jail is made, before any app code
  runs, along with the other `/atrium/sockets/*` mounts (static and ro, for apps
  that may have a console); or
- at console open, walk `jail_path` component by component with
  `openat(O_DIRECTORY|O_NOFOLLOW)`, require each component to be root's and not
  writable by the app, and afterwards compare `mount -p`'s recorded mount point
  with the expected path, unmounting at once on any mismatch. The check-then-mount
  window still exists here, so the first option is the real fix.
Add a VM check: as the app's uid, rename `/atrium`, plant `atrium/console` →
`/tmp/canary`, open a console, and assert that nothing gets mounted on the host's
`/tmp/canary`.

CB-L1 (Low): `copy_extra` does `symlink_metadata(src)` and then `read(src)`, by
path. Open it once with O_NOFOLLOW, fstat that fd, and read from it. The host's
`/usr/local/bin` is root's, so this is hygiene only.

## B4 plan, restore onto a new machine: dec236976 (backup.md §15) — 2026-12-23

The shape is right: envelopes, a recovery slot, and restore into empty roots
during setup. The findings, in order:

**B4-H1 (High, design): anything sealed to a public key can be forged by anyone
who has that key.** Both the K_p envelope (B4a) and the type 4 VK slot (B4b) are
ECIES to the recovery public key (`seal_persona_recovery`: an ephemeral X25519
key, then XChaCha20-Poly1305). That proves secrecy toward the holder of the
recovery key, but says nothing about who wrote the data. Someone who knows the
public key can therefore build a stick that opens with the person's real
recovery card. The public key is not a secret: it is in headers and stores.
Their envelopes would give the new machine K_p values they chose, their files
would be restored, and in B4d an Arca store under a master key they chose would
be accepted. Afterwards the new machine's personas encrypt under keys the
attacker knows. Setup is exactly where a person might be handed "your backup
stick". Fix: authenticate with a secret only the person's side holds. At
account creation, when the recovery secret is in hand, derive `K_auth =
HKDF(recovery, "atrium-horreum-backup-auth-v1")` and keep it in the store under
the master key. arcad MACs every envelope, type 4 slot and the store copy with
K_auth. Setup derives K_auth from the typed recovery key and refuses anything
that doesn't verify, before any K_p is used. Rotating the recovery key rotates
K_auth too.

**B4-M1 (Medium): AAD scope, and separating the uses.** Bind more than `(disk
uuid, group)`:
- a purpose label, distinct for envelopes, type 4 slots and the store copy;
- the user, persona, key uuid and an envelope format version;
- the recovery public key's fingerprint.
Also use a distinct HKDF info for each: `persona_rec_key`'s current label must
not be reused, or an existing persona-recovery blob and a disk envelope are
interchangeable wherever the AADs collide. A type 4 slot must never parse as an
envelope.

**B4-M2 (Medium): who holds what during setup.** Step 1 has "the envelopes open"
in setup's privileged half. That puts every K_p and the recovery key in
atrium-oobe, a root UI process. Keep the secrets in arcad instead. Setup hands
the typed recovery key to arcad once, over the setup-only verb. arcad
verifies (B4-H1), opens the envelopes, loads the groups (GK_LOAD) and opens the
store copy with V_RECOVER. It answers setup only names and counts. On the
ordering: §15.2 zeroes the recovery key "after step 2", but B4d's V_RECOVER needs
it later. Say that arcad zeroes it once all of B4c and B4d are done or have
failed. For the gate, a flag is not enough: arcad should refuse VK_OPEN_RECOVERY
unless `oobe_pending` is set **and** its own store has no person yet, and only
from host root with jid 0 (as cd1b5d160 does). Then a setup that crashed and
left the flag set doesn't leave the verb open.

**B4-M3 (Medium): rollback and stale keys.**
- (a) An old disk plus an old recovery key restores old secrets for good. When
  the person rotates a leaked recovery key, disks that weren't attached keep
  envelopes under the old key ("needs your old recovery key"). The sheet
  should say that such disks still open with the old card, and offer reseal or
  erase when the disk is next seen.
- (b) Bind the Arca store copy to the version it came with. Record the store's
  hash and a monotonic counter in the version's sealed metadata, and have setup
  restore the store from the same version as the files, never a newer or older
  one. V_RECOVER itself is no rollback risk as long as the copy is MAC'd
  (B4-H1) and inside the sealed layer.
- (c) A restored store must keep each item's policy, such as verify-each-use,
  and not come back weaker.

**B4-L1 (Low):**
- dispensatord writes envelopes with `O_EXCL`, but a reseal must replace them.
  Use a temp file, fsync and rename.
- After a migration, both machines hold the same group id, key uuid and K_p. If
  the old machine still runs and adopts the same disk, two writers share one
  group. Say what happens then, or have restore mark the old machine's
  adoption as retired on the disk.

## B4d: the Arca store on the backup disk (backup.md §15.13, 4075228bd), 2026-12-24

- **B4d-M1 (Medium).** The blob copies `header` raw. On a machine without
  a TPM, `hdr_master` is wrapped by the root key = Argon2id(passcode,
  salt) (`arca-store/src/root.rs`). Today, the only things keeping that
  wrap from an offline guess on a lost backup disk are that the salt is in
  Vestibulum's state and the parameters are high. A salt is not designed as
  a secret, and the wrap opens every item. Personas with their own secret
  likely have the same exposure. Fix: answer (a) with "raw groups, rebuilt
  header". GK_STORE writes a header that carries only the recovery-key
  wraps, the rollback counter and the auth record, and no wrap derived from
  a passcode or sealed to a TPM. V_CREATE already re-wraps under the new
  root. Test: the blob's header has no `hdr_master` root wrap, and opening
  it needs the recovery key.
- **B4d-L1 (Low).** A rollback here is worse than one for the names: an
  older store brings back items the person deleted or rotated, and
  recipients they Forgot. Setup should take the highest counter across the
  disks attached, show the date, and say "items changed after <date> are
  not in it". The spec should also say that Forget does not reach a
  backup disk until the next copy pass.
- **B4d-L2 (Low).** For (c), a 16 MiB cap is fine if a store over the cap
  makes GK_STORE refuse, never truncate. horreumd should then show
  "Passwords and keys were not copied (too large)" on the Backup page.
- (b) Don't refuse while a persona is locked: its groups stay sealed in
  the copy. Do record in the blob which personas have their own secret,
  so setup can say they come back locked.
