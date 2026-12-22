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
