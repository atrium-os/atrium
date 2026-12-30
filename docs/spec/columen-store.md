# Columen: files, and the store that has them

Design, 2026-12-30, for review. Shankar chose the file store as the next step the same day, and asked about other file systems: §2 is the answer to that. This note is about **reading**. Writing gets its own (§11).

## 1. What it is

[The system note](atrium-microkernel-system.md) §6 has decided what the store is: Tessera, in a cell. So a disk that Atrium writes today is one that Columen reads, and nothing about the format is new here ([tessera-fs.md](tessera-fs.md)). What this step builds:

| piece | where | what it is |
|---|---|---|
| **files** | `columen/cells/files` | the calls about files, the service that holds rights and open files, a client, and the reading of a disk with its table of blocks. It knows no file system |
| **tessera** | `columen/cells/tessera` | one file system behind that service: a volume that is read. And the program |
| **blake3** | `columen/cells/blake3` | the hash, as `sha256` is: a small one of our own, held against the published vectors |

The decoders are the ones that Atrium's kernel module already uses, `atrium-tessera/rs/tessera-decode`: `no_std`, no `unsafe`, no panics, fuzzed against the C. They are taken as they are, by path. The model for what is above them is the boot loader's reader (`core/src/tessera_reader.c`), with three differences: nothing is allocated, what comes from the disk is checked against its hash, and what is broken is said to be broken and never to be missing.

## 2. More than one file system

Every file system is a cell of its own, with its disk and its clients and nothing else. FAT and exFAT for sticks and cards come after Tessera, then ext4 and NTFS to be read. What they share is `files`: a file system gives it these five, and has no say in anything else:

```
root of a name  ·  look a name up in a directory  ·  what something is
the bytes from here on  ·  the names in a directory from here on
```

So the rules that keep clients apart are written once, and a client doesn't know what is behind a name. Reading the disk through a shared region, copying out of it, the table of blocks and the limit on reads are in `files` too, since each of them needs these. What the calls say about a file is what all of these have: is it a file, a directory, a link, or another thing; its size; when it was changed; whether it may be run. Owners and modes are not in it: here rights are in badges, and a mode is only told to a personality that asks for it later.

**What a VFS does, and where it is here.** Its shared code is this library, in every file system's cell. Its table of mounts is with the client: a short list of prefixes, each with the store that has it, and the longest one that fits is asked, directly. The list only says where to ask; each store judges for itself. A cell in the middle, through which every call went, would cost one more switch between cells for each call, and what is wrong in it would be wrong for all of them. What is given up is one cache for all: each cell has a table of its own, of a fixed size, until measuring shows that they have to be balanced. In this step there is one store, and the list has one line.

**What is below a file system.** The question is whether a thing has to know what a file is. *Partitions* don't: a cell between the driver and the file systems reads the table of a GPT or an MBR and gives each its range of sectors, by the disk's own calls, so that none can tell or reach further. It comes before FAT, since sticks have them. To change the table is another right, for whoever manages disks and never for a file system: a partition in use may only grow, both copies of a GPT are written one after the other, and to shrink, the file system goes first, to grow, the partition. (Told to Shankar on 2026-12-30: reading tables first, then making and formatting, then growing, with Tessera's growing in its step for writing; shrinking and moving last.) *Plain RAID, LVM and encryption of a whole disk* can be such cells too, if ever one is needed to read what others have written. *What ZFS does with a pool* does have to know: which copy of a block is the good one is said by its hash, and what is free by the file system. Tessera leaves volumes over several disks out of its first version; when they come they belong in it, over one driver for each disk. In this step the store has a whole disk.

Running FUSE file systems as they are is not this. It would be their protocol over the same calls.

## 3. The calls

| call | words | answer |
|---|---|---|
| `Find` | a directory, a path | epoch, a file's number, what it is |
| `Is` | a file | epoch, what it is |
| `Read` | a file, first byte, count (to 1,840) | epoch, count, the bytes |
| `ReadTo` | a file, first byte, count, from which byte of the shared memory | epoch, count |
| `List` | a directory, from where (two words) | epoch, where to go on, how many, and each one's length and name |
| `Close` | a file | epoch |

*What it is:* kind, size, time of change, whether it may be run. The last two are what the disk claims: they are to be shown, and that it may be run never decides whether something is run. That is for the loader, by the hash of a program.

A read may answer with fewer bytes than were asked for, but not with none before the end; the client goes on from there. Every request but one about directory 0 says the epoch in which its number was given.

- **Directory 0 is the client's own**, and there is nothing above it. A path is names with `/` between them, at most 1,024 bytes and 32 names, each of 1 to 255 bytes. An empty name, `.` and `..` are refused, not walked: whoever wants them takes them out before. A link is said to be one, and its text can be read like a file; the store never follows it. So no path leads out of the directory it began in.
- **A file's number is the client's**, in a table that the service keeps: 32 for each of up to 16 instances. It has a count in it, so an old number never means a new file. Another client's numbers mean nothing: the table is chosen by the badge's instance. When a newer instance of an entry calls, the old one's are closed; one that is older than what the table holds is refused.
- **An open file stays as it was found.** The number stands for the content's hash, and a content never changes. When the store can write, that is what keeps readers from seeing half of a change; what it must not throw away then is in this table.
- **After the store was started again the epoch is another one**, all numbers are gone (`Stale`) and the client finds its files again. It has to be ready for that at every call.
- An answer is `Done`, `Refused` (no request, no right, nonsense), `None` (there is no such name), `Not` (that is no directory, or no file), `Full` (too many open), `Stale`, `Damaged`, `Failed` (the disk did not do it), `TooMuch` (§6).

## 4. Who may see what

The plan gives each client of the store a directory. The rights in its badge are `MAY_READ` and, in eight bits, **the number of a place**. Which directory a place is, is one table that the plan and the store's program are both built from, so that they can't disagree. A link on the way to a place is refused as anywhere else. A place that isn't there on the disk is `None` for its client, and nothing else changes for others.

I looked at three others. *Numbers of inodes as handles, as NFS has them* (system note §6): with nothing kept, whoever guesses a number reads that file, unless each is sealed with a key; then it is a table with more steps. *A capability for each open file:* the kernel can do that, one badge for each, and it is right when files are handed from one program to another. It costs the client a slot and the store a way to take it back, and nobody hands files on yet. *The path of its directory in the client's start record:* then the client tells the store what it may see.

## 5. The disk is not believed

All that follows is only as good as the table of inodes, which on an unsealed volume has no hash: **whoever can write the disk decides what a file is.** What the hashes do is that content is what was meant for it, whole, or is refused.

- **Every blob is hashed before a byte of it is used**, manifests, directories and content, and has to be the one that was asked for. Its name comes from what was checked before it. So the disk, its driver, and whoever had the disk last can't give a wrong content for a hash.
- **What that does not cover:** the inode table, the registry of packs and the superblock have only a checksum, and a tree's node one over its header alone. Whoever can write the disk can put another valid file in a file's place, or an older volume. A sealed volume closes that ([tessera-encryption.md](tessera-encryption.md)); it is refused in this step, as is any bit in `incompat_flags` that isn't known.
- **Copy, then check, then read.** The driver writes into memory that is shared with it (a region, [columen-shared-memory.md](columen-shared-memory.md)). It could change it at any later time, so whatever the store reads lies in its own memory first. Nothing is ever parsed in the region. What `ReadTo` gives goes from the disk's region to the store's memory, is hashed there, and goes from there to the client's; never from one region to the other.
- Lengths, counts, places and depth come from the disk and are held against limits of ours before they are used: a blob to 1 MiB, which is the largest piece of a file that Tessera writes, and a manifest to 260 KiB; a tree of nodes to 16 levels, a tree of chunks to 6, a tree of a directory to 8; an extent list to 8 sectors.
- **Names from the disk are held to the rule for names from clients:** a directory with one that is empty or longer than 255 bytes, has a `/` or a NUL in it, or is `.` or `..` is damaged. A client may build a path from what it is told.
- A directory that isn't in order, or has a name twice, still gives the same answer each time and ends within the limits: a name may then be `None` that a `List` shows.
- A file is as long as its inode says, as for the kernel's module: what a manifest or a chunk has beyond that is never given. Where the manifest has nothing for a place before the end, or a chunk has fewer bytes than its record says, it is damaged, and no noughts are made up.
- A volume says how long it is. It may not be longer than the disk.
- **Damaged is said.** A client gets `Damaged`, and the log a line with what it was and where, once for each place and not more than 16 in all.

## 6. Memory and time

All memory is in the program: a table of 64 sectors of 4 KiB for trees and packs' indexes, three buffers of 260 KiB for manifests on the way down, and one of 1 MiB for content (two would be read over and over in a file whose tree has three levels). Whoever reads a file from its beginning to its end has each chunk read and hashed once. What is no longer used goes first. There is one table for all clients: by asking how long something takes, one can learn what another read. That is accepted for clients that the plan fixes; before apps use a store, it is to be looked at with the rest of [tessera-fs.md](tessera-fs.md) §20.

One thread, one call at a time, on its caller's time, as for the disk. So a caller can wait for the longest call of another. That is bounded: **a call reads at most 1,024 times from the disk** and takes at most 16,384 steps from block to block, since what is in the table costs no read, and one that would need more ends with `TooMuch`. A bound on number is none on time, since a disk may take its driver's whole patience for each: so **a call also ends with `TooMuch` once half a second has gone by**, looked at before each read, and its clients' patience is longer than that and one read. And since the disk's time is on nobody's account, a client whose calls cost many reads would hold the store call after call: **each has 4,096 reads in a second**, counted from its first in that second, and gets `TooMuch` for the rest of it, while others are served. What needs so many is a volume whose index of blobs is missing: then the registry's packs are looked through one by one. `ReadTo` gives as much as the region has room for and no more than what is in one chunk, so its answer may be shorter than what was asked; the client goes on from there.

To read an index of a pack only the sectors on the way of the binary search are read, not all of it as the loader does: a repacked one can have megabytes.

**The state that is read is that of the last commit.** Roots are copied on write, and the superblock with the higher generation names them. A volume that wasn't closed properly may have more in its journal; the loader leaves that alone as well, and so does this step. Nothing is ever written, not even the older superblock that a mount would mend.

## 7. Where it stands in the plan

```
disk (alone)  ←256 KiB→  store  ←64 KiB→  a client
```

The store is the disk's one client, with the right to read, and to write since [columen-store-writing.md](columen-store-writing.md), whose §5 says what follows for a driver that ends. It waits for its disk at most as long as the plan says, and its clients wait longer. When the disk's driver ends, its epoch is another one; a store that only reads has nothing to lose, so it asks once more and goes on. When that fails too, its client gets `Failed`.

If there is no Tessera volume on the disk, or one that can't be read, the store serves all the same and answers `Damaged`, with the reason in the log: a wrong disk is no fault of the program, and to start it again would change nothing.

## 8. The trusted base

No `unsafe` in any of the three crates. Nothing is added to `TRUSTED.md`. The store is trusted by its clients for what it gives them, as [the system note](atrium-microkernel-system.md) §6 says. No dependency from outside the repository.

## 9. How it is checked

*Host.* The volumes are made by the C core that Atrium uses, not by code of this step: a small program over its writers of packs, manifests and trees makes a tree of files, and the C reader and `fsck-tessera` have to find it good. Then the same questions go to both readers, and every answer has to be the same: all paths, all sizes, ranges at both ends of each chunk. The kinds that are in it: a file in its manifest, one of a list of chunks, one of a tree of chunks, one with holes, an empty one, a link; a directory in each of the three forms; packs of one and of many extents; with an index of blobs, without, and with a wrong one; both hashes.

Besides these, many trees made at random from a seed. *Hostile disks:* all of these volumes with changed bytes, with the checksums set right again so that the change gets past them; trees that go in circles; directories sorted backwards, with a name twice, with names that no client could ask for; lengths and counts at both ends of their numbers. Never a panic, never more reads than the limit, never a content that isn't the one of the right volume unless the inode table was what was changed.

*The service* over a file system in memory: numbers of others, old numbers, 33 files, a new instance, paths of all kinds against a slow and plain model.

*Boot.* A third disk with a volume on it, and a second driver for it. A client finds and reads files of each kind and holds them against what the script put there, is refused a way out of its directory, finds one file damaged on purpose to be so and goes on. The driver and then the store are ended while it reads.

*Planted faults:* each check of §5, the choice of the table by instance, the count in a number, the limits of §6.

## 10. Steps

1. `files`: calls, service, client, disk; on the host.
2. `blake3` and the volume; on the host, against the C reader.
3. The program, the plan, the boot.
4. What a read costs under KVM.

Steps 1 to 3 are done; what was built is §12.

## 11. Not in this step

- **Writing.** The next note ([columen-store-writing.md](columen-store-writing.md)). What it may throw away is decided by two things here, the files that are open and the one table of blocks, so it begins with that. The order of what is written, the journal, free space and what may be thrown away are where a file system loses data, and are 25,000 lines around FreeBSD's vnodes today. It has to be decided first how much of the format's writers is taken from the C core.
- **Sealed volumes** ([tessera-encryption.md](tessera-encryption.md), [tessera-fde.md](tessera-fde.md)). They are opened in the store's cell, never below it, so the disk's driver sees ciphertext only. It gets the volume's key at boot and those of people from Arca when they sign in. What is planned (told to Shankar on 2026-12-30): the disk that a system is installed on is always sealed, with a recovery key; what goes to other computers, as FAT and NTFS, is not, and is shown to be so. It comes before Columen is installed on a machine that somebody uses.
- Programs of the plan from the store instead of from the supervisor's file. That needs somebody to say which hash a program has to have.
- Clients that come and go, memory that they share, files handed from one to another.
- Extended attributes, snapshots, quotas.

## 12. As built

*The calls and the service* are `columen/cells/files`, *the volume* and *the program* `columen/cells/tessera`, the hash `columen/cells/blake3`. No `unsafe`, nothing from outside the repository, nothing added to `TRUSTED.md`.

- **Which directory is whose** is one table, `columen_supervisor::places`: the plan puts a row's number into a client's rights, and the store has what the number stands for. A row that is there stays.
- **How long a second is** the store hears from the supervisor, as a second word of its answer to `READY`. Without it, half a second would have been a number of counts that is right on one machine.
- **The disk is asked what it is before the first read, and again after any that failed**: until its driver has answered something, that may still be writing for the call before. A read is tried twice, so a driver that was started again is not seen by whoever reads.
- **What one start of the driver has read is held against no other** (found by the review, C-ST-1). Tables of inodes and packs and the superblock have a checksum and no hash, so a wrong block with a right checksum would have stayed for every client until it was pushed out. The table of blocks and the volume's roots are from one start of the driver, and are read again after another; the disk is asked at least every half second which one it is, so that this is noticed though all that is wanted is in the table. They are read again too after anything was found damaged. What is kept by its hash stays: that was checked over the store's own copy.
- **The volume** is opened when somebody asks for something, and its roots are kept: what is read is the state at that time, until the disk's driver or the store is started again. An open file is the inode that was found, until its client looks for the name again. The step for writing changes this, and has to say how both are renewed.
- **What was found by the tests:** the list of a directory that is too deep ended as if there was nothing more, where a look-up said that it is damaged; and a list and a look-up did not agree on which kinds of manifest may be below which. Both are damaged now, for both.
- **What is refused beside the design's list:** a pack that is sealed for a group of people is as if it wasn't there, and a file within its manifest may only be the whole file, no part of one.

**The volumes** are made by `volume/volume.c`, a program over Atrium's C core that takes a plan of files, directories and packs; `volume/build.sh` builds it with a C compiler and nothing else, and both the host tests and the boot use it. It can also write manifests that no writer makes. The host tests hold 6 volumes with one of each kind, 32 made at random, and one with 5,000 names and 150 packs against the plan and against what the boot loader's reader says, and `tessera-fsck` finds all of them good where `TESSERA_FSCK` names it. 6,000 changes to blocks, their checksums right again, gave no content that isn't the file's unless the superblock or the table of inodes was what was changed. 95 faults were planted and each is caught; five checks that no test could make fail turned out to be done elsewhere, and are gone.

**The boot** (`columen_supervisor::trial::volume`, `scripts/columen-cells-volume.py`): a second disk with a second driver, the store, and a reader that goes round for ever: five files of all three kinds, one with a hole, read into shared memory at places that are no multiple of anything; an empty one; a link, which is told and not followed; a directory of 100 names; six paths that lead out and are refused, four that are nobody's here; and one file of which the script spoiled a byte, whose beginning is good and whose rest is damaged. The log has a line for that, and one. The driver and then the store are ended while it reads. Afterwards no byte of the volume is another.

**Reviewed** on 2026-12-30: no High; C-ST-1 (Medium) repaired and closed.

**Owed:** what a read costs under KVM (§10.4). A caller that has a file open when the store is started again gets `Stale` and has to find it again; a client library that does so by itself comes with the first program that is no test.
