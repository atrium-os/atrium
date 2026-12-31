# Columen: FAT and exFAT

*Design, 2026-12-31, reviewed; not built.* A cell `fat` that serves the files of one FAT12, FAT16, FAT32 or exFAT volume with the calls that the store has ([columen-store.md](columen-store.md) §4, [columen-store-writing.md](columen-store-writing.md) §2). It is for sticks, cards, cameras, and the partition that firmware starts from. It is another `Volume` of the shared library `files`, with a disk's place ([columen-partitions.md](columen-partitions.md)) under it. Nothing here is meant for a system's own data.

## 1. Whose code

Atrium has `capsa-fat`, its own FAT and exFAT in safe Rust, checked against FreeBSD, Linux tools and a model. It needs a heap, holds whole directories and chains in memory, and changes files where they are. Cells have no heap and promise that a file is changed at once or not at all. So the cell gets its own reader and writer with a fixed amount of memory, as with Tessera, and `capsa-fat` is the second opinion in the tests: what one writes the other reads, both ways. What is only arithmetic (names of eight and three letters, checksums, times) is taken over from it.

The published descriptions are followed: Microsoft's for exFAT, and for FAT what is common to it and to ECMA-107. No code or table of a GPL project is looked at.

## 2. What is promised, and what this format can't

`files` promises: *each change is on the disk for certain when it is answered, or is not made at all.* FAT has no journal and no second superblock. This is what I can give, with a power cut or a stick that is pulled out at any moment:

| change | after a cut |
|---|---|
| a new file, a new directory | there with all its content, or not there |
| a file replaced by a draft | the old one whole, or the new one whole. *exFAT with a very long name:* both, in rare cases (§5) |
| removed | there, or gone |
| renamed within one sector of a directory | the one name or the other |
| moved otherwise | the one name, the other, or both |
| anything | clusters may be left that belong to nobody. They take room until a checker frees them |

Never: a file with parts of both versions; a file whose clusters another file has too, except the two names of one that was being moved, which lasts until the volume is mended; a directory that can't be read.

**The volume says that it wasn't closed.** Both formats have a bit for that. It is set and flushed before the first change, and cleared when nothing is owed any more: no draft with clusters, no clusters to free. So another system knows when to check. A volume that has it set when we come is **read, and written too**: refusing would make each stick that was once pulled out useless. The log says it. **But on such a volume no chain is ever freed**: two names may lead to the same one, from a move that was cut off or because somebody made it so, and what is freed through one name would come back as another file's bytes under the other. What is removed or replaced there keeps its clusters until a checker has been over the volume, and the bit stays set.

What a sector's write leaves when the power goes *in* it is the disk's promise and not the format's. Everything here takes a sector of 512 bytes for whole or not written.

## 3. Reading

**Is it one?** The first sector: sizes that are powers of two and within the rules, all parts in order and within the place, a number of clusters that fits the kind. The kind follows from the number of clusters, never from the text that says so. exFAT: also its checksum over eleven sectors, and if it is wrong the backup twelve sectors later. Only sectors of 512 bytes; clusters of 512 bytes to 32 MiB.

**Chains.** A step of a chain is one look into the table, by way of the blocks that `files` keeps. Each step's value has to be a cluster of the volume, or the end. To read far into a long file takes many steps: 1024 of a FAT32 table lie in one block of 4 KiB, so a file of 4 GiB with clusters of 4 KiB costs 1024 reads at worst, the most that one call may cost. So the cell remembers for 64 places of files where they were (first cluster, how far, which cluster), and a reader that goes on from there takes one step. A chain that is longer than the file's size, or shorter, is damage of that file. One that goes in a circle ends by the file's size.

exFAT files that say they lie in one piece have no chain at all, and are compared with the bitmap when they are freed, not when they are read.

**Directories** are read in order, block by block, never held. `list` goes on at an entry's number. At most 65,536 entries (FAT), and what 1024 reads give (131,072 entries) for exFAT; behind that `TooMuch`.

**Names.** On the disk UTF-16, here UTF-8. A name that can't be put into UTF-8, has a character that isn't allowed there, or is `.` or `..`, is left out of lists and can't be found; the log says once that there are such. Long names are only taken if their pieces are in order and their checksum is that of the short name behind them; else the short name counts. **Names are the same if they differ in case alone**, as every other system does it with these volumes: in exFAT by the table on the volume, if its checksum is right, else by our own, which is made when the cell is built, from the Unicode tables of Rust's library. So `child` finds `Photo.JPG` as `photo.jpg` and `There` is answered for a file that would differ in case alone. That is a difference from the store, and `Facts` says nothing of it; programs that need to know compare.

**Times** are local time without a zone in FAT. They are taken as UTC. exFAT has a zone, which is used, and written as UTC.

## 4. Who has what open

`files` promises that what was opened stays as it was. The store keeps old contents anyway. Here a replaced or removed file's clusters would be used again. So they are not free at once: the change writes down the first cluster in a list in memory of 64 *owed* chains. `Tend`, or a change that finds no room ([columen-store-writing.md](columen-store-writing.md) §14, the same way), frees a chain when nobody has it open, some of it with each step. If the list is full, the next change that would add to it is answered `Later` and does such a step itself. If everything in the list is held open: `TooMuch`.

A power cut then leaves those chains without an owner, and the bit of §2 set.

## 5. Writing

A draft is a chain of its own from its first cluster on, marked as used in the table and named by no directory. Clusters are taken near the last one, so that files lie in one piece where that is possible, by a search that goes on from where the last one ended and at most once around. `NoBlocks` if there is none.

**A draft that begins as a file** needs a copy of it, since a chain can't have two beginnings. It is copied when the first byte is written, piece by piece, with `Later` in between, up to where the change begins at once and the rest when the draft is kept. Changing one byte of a film costs the whole film. That is the price of the promise in §2. Programs that go on writing at the end of a large file on a stick need another call, that changes a file where it is and promises less; it is owed, and not in this step.

**The order**, with `|` for a flush:

- *Keep, new name:* content and its chain `|` the entries of the directory, all in one sector if there is one with room for them `|`. If they need two sectors (the second is the one that comes later *in the directory*, wherever its cluster lies): the later sector first, `|`, then the one that makes them count. A piece of a long name without its short entry is skipped by every reader.
- *Keep, in place of a file:* content and chain `|` the short entry alone, in its sector: first cluster, size, time `|`, and the old chain is owed.
- *exFAT:* an entry set has a checksum over all of it, so it counts only as a whole. If it lies in one sector it is changed there in one write. Else a new set is written to a place where it lies in one sector, if there is one for its length (names to 210 characters), `|`, and then the old set is struck out. Between the two both names are there; that is the case in the table of §2. Names of more than 210 characters take two sectors: the second sector first, `|`, then the first.
- *Remove:* the first entry of the set struck out, then the rest `|`. The chain is owed.
- *Move:* a directory never goes into itself or anything below it: the way up from the new parent is followed first, through its `..` (exFAT has none: there the way down that the call came by is compared), at most 128 steps. In one sector if both sets are in it. Else the new set `|` the old one struck out `|`. A directory that gets another parent has its `..` written before that.
- *A directory that grows* gets a cluster of noughts `|` and then the link to it in the table. exFAT: the cluster of noughts, the bitmap and the link, then the length in the parent's entry set, `|` after each, and then what is new in it.
- The second copy of the table is written with the first. exFAT's bitmap is written with the chain. The count of free clusters in FAT32's information sector is written when the volume is closed (§2), and never believed when it is read, but as a place to begin.

If a write fails or had no answer: `Unsure`, all that is kept in memory is thrown away and read again, and drafts are lost (`Later` in their next call, then `Stale`), as with the store.

**The short name** beside a long one has to be new in its directory. It is made with a number behind it, and tried with at most sixteen numbers, the later ones from a hash of the long name; each try reads the directory once. If all are taken: `TooMuch`.

**Limits:** a file larger than the free space can't be changed at all, since it is copied first. A file on FAT has at most 4 GiB less one byte, and a name 255 units of UTF-16. Beyond that `NoRoom` and `Refused`.

## 6. Which volumes are written

Those that are right in all that §3 checks, on a place that may be written. Not those with a second table that is switched off or a table other than the first in use (FAT32 can say so): they are read. exFAT with two tables (TexFAT): read.

A damaged part is a fault of that file or directory. When a change meets one it ends with `Damaged`, and nothing of it was written that counts.

## 7. Memory

The blocks of `files`, two pens of 64 KiB, one table of case (128 KiB, for exFAT), a name (510 bytes) or two, 64 places, 64 owed chains. Under 1 MiB, and no heap.

## 8. How it is checked

- **Against a model and a second opinion:** random acts as for the store, on volumes of each kind and of several sizes of clusters. After each act `capsa-fat` reads the volume, and it has to be the model's.
- **Checkers of others:** `fsck.fat` and `fsck.exfat`, if installed, run as programs over pictures that the tests leave. They are not part of anything that is built or shipped. Volumes to begin with come from `mkfs.fat`, `mkfs.exfat` and `newfs_msdos` once, and from our own maker in every run.
- **Power cuts:** between any two flushes each subset of the sectors written since may be on the disk. For all subsets of up to eight, and random ones beyond, what §2 says is checked, by both readers.
- **Lies:** every field of the first sector, of entries, chains and the table of case with wrong values; chains in circles and into each other; random volumes. No panic, no loop without an end, no read or write outside of the place, nobody's new bytes in another's file, also if the volume begins with two names for one chain: one is removed, a new file is written, and the other still reads what it did.
- **Boot:** a FAT32 and an exFAT partition, a cell that reads and one that changes for ever, and tidying; the drivers end; afterwards a program on the host reads both.
- Planted mistakes in each step of §5's orders.

## 9. Steps

1. Reading, both formats, on the host.
2. The cell with partitions, and the boot, read only. *Then main, if Shankar says so.*
3. Writing, on the host, with the power cuts.
4. The boot with writing.

Not in this step: making a volume (format), mending one (a checker), changing files where they are, volume names, attributes other than *read only*, which makes a file `Fixed`.
