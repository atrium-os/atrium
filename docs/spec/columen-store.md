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
the bytes from here on  ·  the entries of a directory from here on
```

So the rules that keep clients apart are written once, and a client doesn't know what is behind a name. Reading the disk through a shared region, copying out of it, the table of blocks and the limit on reads are in `files` too, since each of them needs these. What the calls say about a file is what all of these have: is it a file, a directory, a link, or another thing; its size; when it was changed; whether it may be run. Owners and modes are not in it: here rights are in badges, and a mode is only told to a personality that asks for it later.

**What a VFS does, and where it is here.** Its shared code is this library, in every file system's cell. Its table of mounts is with the client: a short list of prefixes, each with the store that has it, and the longest one that fits is asked, directly. The list only says where to ask; each store judges for itself. A cell in the middle, through which every call went, would cost one more switch between cells for each call, and what is wrong in it would be wrong for all of them. What is given up is one cache for all: each cell has a table of its own, of a fixed size, until measuring shows that they have to be balanced. In this step there is one store, and the list has one line.

Running FUSE file systems as they are is not this. It would be their protocol over the same calls.

## 3. The calls

| call | words | answer |
|---|---|---|
| `Find` | a directory, a path | epoch, a file's number, what it is |
| `Is` | a file | epoch, what it is |
| `Read` | a file, first byte, count (to 1,840) | epoch, count, the bytes |
| `ReadTo` | a file, first byte, count, from which byte of the shared memory | epoch, count |
| `List` | a directory, from where | epoch, where to go on, entries: kind, length of the name, the name |
| `Close` | a file | epoch |

*What it is:* kind, size, time of change, whether it may be run.

- **Directory 0 is the client's own**, and there is nothing above it. A path is names with `/` between them, at most 1,024 bytes and 32 names, each of 1 to 255 bytes. An empty name, `.` and `..` are refused, not walked: whoever wants them takes them out before. A link is said to be one, and its text can be read like a file; the store never follows it. So no path leads out of the directory it began in.
- **A file's number is the client's**, in a table that the service keeps: 32 for each of up to 16 instances. It has a count in it, so an old number never means a new file. Another client's numbers mean nothing: the table is chosen by the badge's instance. When a new instance of an entry calls, the old one's are closed.
- **An open file stays as it was found.** The number stands for the content's hash, and a content never changes. When the store can write, that is what keeps readers from seeing half of a change; what it must not throw away then is in this table.
- **After the store was started again the epoch is another one**, all numbers are gone (`Stale`) and the client finds its files again. It has to be ready for that at every call.
- An answer is `Done`, `Refused` (no request, no right, nonsense), `None` (there is no such name), `Not` (that is no directory, or no file), `Full` (too many open), `Stale`, `Damaged`, `Failed` (the disk did not do it), `TooMuch` (§6).

## 4. Who may see what

The plan gives each client of the store a directory. The rights in its badge are `MAY_READ` and, in eight bits, **the number of a place**. Which directory a place is, is a table in the store's program, built from the same tree as the plan: today `places: [b"/", ...]`. A place that isn't there on the disk is `None` for its client, and nothing else changes for others.

I looked at three others. *Numbers of inodes as handles, as NFS has them* (system note §6): with nothing kept, whoever guesses a number reads that file, unless each is sealed with a key; then it is a table with more steps. *A capability for each open file:* the kernel can do that, one badge for each, and it is right when files are handed from one program to another. It costs the client a slot and the store a way to take it back, and nobody hands files on yet. *The path of its directory in the client's start record:* then the client tells the store what it may see.

## 5. The disk is not believed

- **Every blob is hashed before a byte of it is used**, manifests, directories and content, and has to be the one that was asked for. Its name comes from what was checked before it. So the disk, its driver, and whoever had the disk last can't give a wrong content for a hash.
- **What that does not cover:** the inode table, the registry of packs and the superblock have only a checksum. Whoever can write the disk can put another valid file in a file's place, or an older volume. A sealed volume closes that ([tessera-encryption.md](tessera-encryption.md)); it is refused in this step, as is any bit in `incompat_flags` that isn't known.
- **Copy, then check, then read.** The driver writes into memory that is shared with it (a region, [columen-shared-memory.md](columen-shared-memory.md)). It could change it at any later time, so whatever the store reads lies in its own memory first. Nothing is ever parsed in the region.
- Lengths, counts, places and depth come from the disk and are held against limits of ours before they are used: a blob to 256 KiB, which is the largest chunk Tessera writes; a tree of nodes to 16 levels, a tree of chunks to 6, a tree of a directory to 8; an extent list to 8 sectors.
- A volume says how long it is. It may not be longer than the disk.
- **Damaged is said.** A client gets `Damaged`, and the log a line with what it was and where, once for each place and not more than 16 in all.

## 6. Memory and time

All memory is in the program: a table of 64 sectors of 4 KiB for trees and packs' indexes, two blobs for manifests on the way down, and one of 256 KiB for content. Whoever reads a file from its beginning to its end has each chunk read and hashed once. What is no longer used goes first. There is one table for all clients: by asking how long something takes, one can learn what another read. That is accepted for clients that the plan fixes; before apps use a store, it is to be looked at with the rest of [tessera-fs.md](tessera-fs.md) §20.

One thread, one call at a time, on its caller's time, as for the disk. So a caller can wait for the longest call of another. That is bounded: **a call reads at most 1,024 times from the disk**, and one that would need more ends with `TooMuch`. What needs so many is a volume whose index of blobs is missing: then the registry's packs are looked through one by one. `ReadTo` gives as much as the region has room for and no more than what is in one chunk, so its answer may be shorter than what was asked; the client goes on from there.

To read an index of a pack only the sectors on the way of the binary search are read, not all of it as the loader does: a repacked one can have megabytes.

**The state that is read is that of the last commit.** Roots are copied on write, and the superblock with the higher generation names them. A volume that wasn't closed properly may have more in its journal; the loader leaves that alone as well, and so does this step. Nothing is ever written, not even the older superblock that a mount would mend.

## 7. Where it stands in the plan

```
disk (alone)  ←512 KiB→  store  ←64 KiB→  a client
```

The store is the disk's one client, with the right to read. It waits for its disk at most as long as the plan says, and its clients wait longer. When the disk's driver ends, its epoch is another one; the store has written nothing, so it asks once more and goes on. When that fails too, its client gets `Failed`.

If there is no Tessera volume on the disk, or one that can't be read, the store serves all the same and answers `Damaged`, with the reason in the log: a wrong disk is no fault of the program, and to start it again would change nothing.

## 8. The trusted base

No `unsafe` in any of the three crates. Nothing is added to `TRUSTED.md`. The store is trusted by its clients for what it gives them, as [the system note](atrium-microkernel-system.md) §6 says. No dependency from outside the repository.

## 9. How it is checked

*Host.* The volumes are made by the C core that Atrium uses, not by code of this step: a small program over its writers of packs, manifests and trees makes a tree of files, and the C reader and `fsck-tessera` have to find it good. Then the same questions go to both readers, and every answer has to be the same: all paths, all sizes, ranges at both ends of each chunk. The kinds that are in it: a file in its manifest, one of a list of chunks, one of a tree of chunks, one with holes, an empty one, a link; a directory in each of the three forms; packs of one and of many extents; with an index of blobs, without, and with a wrong one; both hashes.

*Hostile disks:* volumes with changed bytes, with the checksums set right again so that the change gets past them; trees that go in circles; lengths and counts at both ends of their numbers. Never a panic, never more reads than the limit, never a content that isn't the one of the right volume unless the inode table was what was changed.

*The service* over a file system in memory: numbers of others, old numbers, 33 files, a new instance, paths of all kinds against a slow and plain model.

*Boot.* A third disk with a volume on it, and a second driver for it. A client finds and reads files of each kind and holds them against what the script put there, is refused a way out of its directory, finds one file damaged on purpose to be so and goes on. The driver and then the store are ended while it reads.

*Planted faults:* each check of §5, the choice of the table by instance, the count in a number, the limits of §6.

## 10. Steps

1. `files`: calls, service, client, disk; on the host.
2. `blake3` and the volume; on the host, against the C reader.
3. The program, the plan, the boot.
4. What a read costs under KVM.

## 11. Not in this step

- **Writing.** The next note. The order of what is written, the journal, free space and what may be thrown away are where a file system loses data, and are 25,000 lines around FreeBSD's vnodes today. It has to be decided first how much of the format's writers is taken from the C core.
- Sealed volumes and their keys: with Arca.
- Programs of the plan from the store instead of from the supervisor's file. That needs somebody to say which hash a program has to have.
- Clients that come and go, memory that they share, files handed from one to another.
- Extended attributes, snapshots, quotas.
