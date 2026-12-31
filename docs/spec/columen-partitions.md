# Columen: partitions

*Design reviewed, and built, 2026-12-31 (`columen/cells/parts`, and the places in `columen/cells/disk`).* A disk's table of partitions is read by a small cell of its own, and each file system reaches its own partition and nothing else. [columen-fat.md](columen-fat.md) is the first file system that needs it. This step reads tables. Making and changing them is a later step with a right of its own (§8).

## 1. Who does what

| cell | knows | reaches |
|---|---|---|
| the disk's driver ([columen-disk.md](columen-disk.md)) | sectors, and which **places** there are: a place is a run of sectors with a number | the device |
| **`parts`** | what a table of partitions looks like, and which partition this system calls which place | reads the disk; tells the driver the places |
| a file system | its format | the one place that its badge names |

**The table's cell is not on the way of the data.** I looked at two ways:

- *It serves sectors itself*, as the driver does, and adds the partition's first sector. The driver stays as it is. But each read costs two calls and one more copy, since the memory that a file system shares is shared with it and not with the driver; and the cell that reads a stranger's table could read and change all data for as long as the system runs.
- *It tells the driver where the places are, and is done.* The driver compares each request with the place in the caller's badge. That is a few lines in the part of the driver that is the same for every disk (`service`). Data goes the short way, and the table's cell needs the right to read, for its first second, and the right to say places.

I take the second. The driver is trusted with keeping its clients apart in any case: it has the whole device.

## 2. Places in the driver

A client's badge has eight more bits: the number of its place, 1 to 31, or nought for the whole disk, as today. So the plan alone says who has which place, and the driver keeps no list of clients.

| call | words | answer |
|---|---|---|
| `Place` | number, first sector, count, whether it may be written, the epoch in which that was read | the driver's epoch; if it is another one, nothing was done |

- It needs its own right, `MAY_PLACE`, which only `parts` has. That right reads nothing: `parts` has `MAY_READ` beside it, and never `MAY_WRITE`. Whoever has `MAY_PLACE` never writes, whatever else its badge says, and **reads no sector that lies in a place that was said**: once the places are known, `parts` can read the table and the gaps, and nobody's data (the reviewer's point). It has all of the disk only from the driver's start until then, which is when it needs it.
- **The epoch in the call** is why a place can't come too late: the driver may start anew between two calls of `parts`, with another disk. It then answers its own epoch and does nothing, and `parts` begins again with the table.
- A place is said once. The same words again are answered as done, so that `parts` may be started again; other words for the same number are refused until the driver starts anew. So nobody's partition moves under them.
- Two places have no sector in common, or the second is refused. A place lies within the disk and is not empty.
- `Size` of a client with a place is that place's count, and its sectors begin at nought. The sum is made with arithmetic that can't wrap, and compared with the place's end, not the disk's.
- **A place that nobody has said yet** is answered `Waits`, a new answer, and not `Refused`: the client tries again after a moment. After `parts` has said all it knows it says the rest with a count of nought: *there is no such partition*, and that place is answered `Refused` from then on. So a missing partition is told from a slow start.
- After the driver was started again all places are unsaid. `parts` therefore stays: it asks for `Size` every two seconds, on a background slice, and when it sees another epoch it reads the table again, all of it within that one epoch, and compares it with the one that it knows: size of the disk, identity of the table, and each place. Only if they are the same does it say the places. If anything differs (a stick was changed for another one, or the device answers otherwise after a reset), it says every place with a count of nought, and the log says why. Otherwise a file system that keeps parts of its tables in memory would go on writing by the old numbers in somebody else's partition. What is odd but harmless, such as a second table that is damaged now, is not a difference. What it knows stays the first good table: the old stick is known again when it comes back. Clients see `Waits` meanwhile, which they treat as they treat a driver that is starting. *The table comes before the places*, and not after them as an earlier version of this note had it: a place that was said can't be taken back, and its sectors can't be read any more by this way.
- **What this does not see:** `parts` itself is started again, which forgets what it knew, and the disk is another one after that. A file system so looks itself, at each new epoch, whether its volume is the one that it knows. *A disk that is one partition as a whole* has its first sector in that place: a `parts` that was started again can't read it, and leaves the place as it was said.
- *Alternative that I don't take:* the plan ends `parts` with the driver and starts both. The supervisor can do that for whoever depends on the manager of devices, but not for one cell and its server.

**Place nought** is the whole disk. Only the plan can give it. Whoever has it can't write any more once a place was said that has a sector: the driver refuses it, whatever the plan says.

**More than one client.** The rule that a driver serves one entry alone ([columen-disk.md](columen-disk.md) §3) becomes: at most as many entries as the plan says, `most`. The plan does not give one entry two ways that it could use at once: a cell has one thread. Requests are still done one at a time, and the clients take turns: a caller stands in the driver's queue once, since each of them has one thread and waits for its answer, and the kernel serves those of one level in the order in which they came. So a file system may wait for one request of each other client before its own, each of at most 128 sectors, and for the driver's time limit if the disk hangs. For a stick with one file system that is nothing. For a system disk with several it is the reason to measure requests side by side, which stays owed there.

**Shared memory** with each client that has some: the driver finds it by the entry of the caller's badge, as now, but keeps up to four instead of one. An offset is held against the caller's own region alone. The device reaches all of them for as long as the driver runs. It could write into another client's memory; it can already give any client wrong bytes, so nothing is lost that was there.

**Who makes the disk fail** too often is cut off by the supervisor, as before (§5 there): it is counted for each caller, and now that is what keeps one client from stopping all.

**Flush** is for the whole disk. A refused flush is remembered for all clients (as it is today for one): each file system on that disk stops writing. That is right, since nobody knows whose sectors were lost. It needs the right to write and no place that may be written: whoever asks for it without one does no more than have others' sectors kept sooner.

## 3. What is read

In this order, all through sectors of 512 bytes:

1. **Sector 0.** No `55 AA` at its end: there is no table. If it is the first sector of a file system (a stick without partitions), the whole disk is one partition with no name and no identity. Whether it is one is decided by the first jump bytes and by the four entries, which would have to be a sensible table to be one: each with status `00` or `80`, within the disk, without overlap. If it could be both, it is a table only if at least one entry isn't empty and all are sensible.
2. **A table of the old kind (MBR)** with an entry of type `EE`: go to 3. Else the four entries, and one chain of logical ones, at most 128 steps, each link further on the disk than the last, all within the extended partition, with sums that can't wrap. A chain that breaks these rules ends there: what came before is used, and the log says so.
3. **The new kind (GPT).** Header in sector 1: its signature, revision 1, a length of 92 to 512, its checksum, that it names sector 1 as its own, first and last usable sector in order and within the disk. The array: entries of 128, 256, 512, 1024, 2048 or 4096 bytes, no more than 1024 of them and no more than 128 KiB together, neither in the usable part nor over a header; its checksum. The sector that the header names as the other header's lies outside of the usable part too, and not under the rows: else a partition could lie over it. Entries: each partition within the usable part, with its end not before its beginning. Two that overlap make the whole table damaged.
4. **If the first is damaged, the second** in the last sector, by the same rules. If that is good it is used, and the log says that the first is damaged. Nothing is repaired here. If both are good but not alike, the first is used, and the log says so. If both are bad there are no partitions: no place is made from half a table.

A backup that isn't at the disk's end (a disk that has grown) is found where the first header says, and that is fine as long as the first is good.

*All of the array is read once.* The sum is taken over the same bytes that the partitions are taken from, and what was found is forgotten if the sum is wrong at the end: so a device can't answer otherwise the second time. (An earlier version of this note read it twice.) To see that no two partitions overlap, the first and last sector of each are kept, at most 1024 pairs in 16 KiB, and sorted. A sector of the first table that the disk can't read is damage like any other: the second one is there for that.

## 4. Which partition is which place

By a table like that of the store's directories (`columen_supervisor::places`), in the image: number of the place, what is wanted, whether it may be written.

- `Unique(16 bytes)`: the partition with this identity. For a system: whoever installs it writes the identity that they gave. Two partitions that have it are **neither**: a copied disk must not decide which one is taken.
- `First(type)`: the first of this type, in the order of the table. For the boot test, and for the partition that firmware starts from.
- `Number(n)`: for tables of the old kind, which have no identity, and for sticks.

The attribute *read only* of a table makes the place one that can't be written, whatever the plan says. The other attributes and the names are not looked at.

What a stick needs, where nobody knows beforehand what is on it, is another step: then somebody has to be told what there is, and start a file system for each. The list of partitions with type, size and name is a second call that `parts` will serve then. It is not in this step.

## 5. What if it lies

The disk is a stranger's. The worst that its table can do is to say that a partition is somewhere else **on that same disk**. It can't reach another disk, and not make one place overlap another. A system disk's own table could be changed by whoever has the machine in hand; that is what the sealed store is for ([columen-store.md](columen-store.md)), and measured boot.

`parts` itself, if it were taken over by a table that finds a fault in it: it can read that disk and say wrong places on it, before the right ones are said. It can write nothing and knows nothing of other disks: there is one `parts` for each disk.

## 6. Time and memory

One start: the first sector, two headers, and at most 256 + 256 sectors of rows, one in a call: 35 calls for the usual table of 128 rows. Memory: a sector on the stack, and 16 KiB for the pairs. No heap.

## 7. How it is checked

*Host.* Tables made by a program that knows nothing of this code (`scripts/columen-cells-parts.py`, by the published layouts), and compared with what `sfdisk --json` says of them where that is installed; it is a checker on the development machine, is not shipped, and the test says when it was left out. Every field of a good table changed to every kind of wrong value: only sectors of the disk are ever named, nothing overlaps, no panic, no loop without an end. The second header with the first one broken in each of its parts. Random sectors as tables, 200,000 of them. A device that answers otherwise from one reading to the next.

*The driver.* Random requests by clients with several places, against an array for each place: nobody reads or changes a sector outside of theirs, at both ends of place, disk and numbers. Places said twice, otherwise, overlapping, after a restart. Two clients with shared memory, each with the other's offsets. A disk that is another one after a restart.

*Boot.* A third disk with a GPT and four partitions, two that a test cell reads and writes by the sector, one with FAT32 and one with exFAT, in whose first table two partitions overlap, so that each boot goes the second way too. (A first header with a wrong sum is no good for that: the test firmware puts it right before Columen runs.) A cell whose place doesn't exist hears so. The driver ends once, and the file systems go on.

*Planted mistakes* in each comparison of §2 and §3.

## 8. Not in this step

- **Making and changing tables**: a call with a right of its own to a cell of its own, which can write the table's sectors and no others. Growing the last partition first; moving and shrinking last. Both headers are written so that one is whole at every moment.
- The list for whoever asks what is on a stick, and file systems that are started for what is found.
- Disks with sectors of 4096 bytes (the driver refuses them so far; a table's sector is then the disk's).
- Volumes over several disks.

## 9. Steps

1. Places in the driver's service, `most` in the plan, several shared memories.
2. Reading tables, on the host.
3. The cell, the plan, the boot, with the first file system of [columen-fat.md](columen-fat.md).
