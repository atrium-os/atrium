# Columen: writing files

Status: built, 2026-12-30, as described here; where that differs from the design that was reviewed first, §12 says so. It continues [columen-store.md](columen-store.md), where reading is described as built. The format is [tessera-fs.md](tessera-fs.md)'s and isn't changed.

## 1. What is promised

1. **What was answered `Done` is on the disk.** A change of names or of a file's content is answered after a flush of the disk was. There is no "later".
2. **After a power cut the volume is as it was before a change or as it is after it**, for every change, and never in between. Nothing has to be repaired or replayed at the next start.
3. **Nobody ever reads half of a new version.** Whoever writes, writes a draft; it becomes the file at once, by `Keep`.
4. **Whoever has a file open goes on reading what they found**, whatever is written, replaced or deleted meanwhile, until they close it or the store is started again.
5. A volume written here is one that Atrium's kernel mounts, and `tessera-fsck` finds good.

What is not promised: that `Failed` means that nothing was done. If the disk ends in the middle of the last step, the change is there whole or not at all, and the client has to look (§5).

## 2. The calls

They are in `files` and are the same for every file system. All need the right `MAY_WRITE`, a new bit in the badge beside the place.

| call | words | answer |
|---|---|---|
| `Draft` | an open file, or nothing for an empty one | epoch, a draft's number |
| `Write` | a draft, at which byte, the bytes (to 1,888) | epoch, how many |
| `WriteFrom` | a draft, at which byte, count, from which byte of the shared memory | epoch, how many |
| `Cut` | a draft, its new length | epoch |
| `Keep` | a draft, a directory, a path, how, time, whether it is a program | epoch, what it is |
| `MakeDirectory` | a directory, a path, time | epoch |
| `Remove` | a directory, a path, time | epoch |
| `Move` | a directory, a path, a directory, a path, how, time; both paths in one message, or a directory is opened first | epoch |
| `Tend` | | epoch, whether there is more to do |

- **A draft is a file that has no name.** It begins empty or as an open file is, and costs nothing until something is written. Its number is in the client's table beside its open files, and it can be read like one. `Close` throws it away. It is gone when the store ends: then all numbers are `Stale`, as for open files.
- **`Keep` gives the name that content**, in one step. *How* is one of three: the name must be new (`There` if it isn't); it may be there; or it must be there and still have the content that the draft began with (`Changed` if not), which is what an editor wants to know before it writes over somebody else's work. A file that was there stays the same file: the same inode with its owner and mode. The draft goes on, now as a draft of what was kept, so a program that saves again and again needs one.
- **`Move`** replaces a file if *how* says so, and never a directory. A directory can't be moved into itself. **`Remove`** takes away a file, a link, or a directory with nothing in it (`NotEmpty`).
- **A name is changed only in the client's own place**, since its directory 0 and the directories it opened are all in there. What a place is itself can't be removed or moved by its client. **No name on the way to any place of the table is made, removed, moved or replaced, by any client:** for each place its path is walked, and a change of a name that is on it, there or missing, is `Refused`. So nobody can take another's directory away, nor put one with their own content where the disk has none yet. Whoever makes the volume makes the places.
- **A file with more than one link isn't changed** (`ReadOnly`, without a line in the log, as for everything that can't be changed though nothing is wrong with it): a kernel may have made the other in somebody else's place. One of its names can be removed.
- An open directory that somebody with a place around it moves elsewhere stays open for the client that has it, who can go on making names in it. Whoever moved it sees them.
- **An open directory** is known by its inode, so a name is looked for in what the directory is now. `List` from the beginning takes the directory as it is then, and goes on in the same content for the rest of that listing. If it was removed, it has no names.
- **Time and "a program"** come from the client and are for showing only, as before. There is no clock cell yet; when there is one the store asks that, and the word goes.
- More answers: `There`, `Changed`, `NotEmpty`, `NoRoom`, `ReadOnly` (§6).

I looked at the usual way, a write into the file that others see at once, with a call that says when it has to be on the disk. It promises less, and each program then builds §1.3 for itself from a second file, a flush, a rename and another flush; many get it wrong. Tessera never changes a content in place anyway, so a draft is what there is on the disk. What it costs: a database that changes 4 KiB and wants that to be safe writes a piece of 64 KiB, some lists and a commit, about 150 KiB. For those a file of their own kind with a log comes later, if one is needed.

## 3. How it lies on the disk

**A commit** makes one new state out of the last one:

```
1  contents            a pack in free space of the zone for packs
2  nodes of the trees   in free blocks of the zone for metadata
3  flush
4  the superblock      over the OLDER of the two, with a generation one higher
5  flush
```

No step writes to a block that belongs to either of the two states that the two superblocks name. Until 4 has arrived whole the newer superblock is the old one; one that is torn has a wrong checksum and doesn't count. So a power cut at any place leaves the old state or the new one, and there is nothing to replay. The older superblock keeps a whole state behind it until the next commit, for a disk whose newest one can't be read.

**No journal.** The kernel has one because it writes both superblocks in one go and because it gathers changes for seconds and makes single ones safe with redo records. Here every change is a commit. But a volume that comes from a kernel may have something in its journal which its next mount would add, on top of what was written here. **So a volume whose journal isn't empty is only read** (`ReadOnly`, a line in the log): the kernel has to mount it once and close it properly. An empty one stays empty.

**What is written is written by code of ours, in Rust.** I looked at taking the writers of the C core. They hold everything in memory from `malloc`: a whole pack, all free space, a tree's path; they write both superblocks at once; and what decides about loss (order, what may be used again, collecting) isn't in the core but in the kernel's module, between FreeBSD's vnodes and buffers. What is used is `tessera-decode`, the checked Rust code for nodes that the C core calls too: search, insert, remove, split. The C core and `tessera-fsck` stay what they are now, the second opinion in every test.

### Contents

- **Files are laid out as Atrium's kernel lays out its own**, since the kernel changes them too and knows only that form: a file up to 2 KiB is in its manifest; a larger one is a list of pieces of 64 KiB, 256 in a list, and with more than one list there is one tree above them, of up to 6,500 lists (100 GiB). A file that a kernel wrote in that form with pieces of another size (4 KiB to 1 MiB) keeps that size. One that is laid out in any other way can be read and replaced, but not be the beginning of a draft (`ReadOnly`).
- A piece of noughts is a hole and has no blob. A write may begin up to 256 MiB behind the end; what is between is holes.
- An empty file has no content at all, and an empty directory has one with no names.
- A draft at rest is what an open file is, the hash of its content and a length. While it is written the store holds one piece and one list of it, in a *pen*. They are written out when the writing goes on elsewhere, when another draft of the same client is written, and at `Keep`. There are four pens. A client has one from its first write until it has no draft any more, and a fifth that wants to write is told `Full`; so none can take another's.
- Before a piece is changed in part it is read, and held against its hash as always.
- **Nothing is looked up to find out whether somebody else has the same content.** Tessera can share pieces between files, but whoever may write could then learn from the space or the time that a content is somewhere on the disk ([tessera-fs.md](tessera-fs.md) §20). What isn't changed in a file stays shared with its last version. Sharing found later, in the background, can come with §4's collector.
- **One pack is open at a time**, for all drafts, up to 4 MiB in one run of free blocks. Pieces go into it as they come; its index is held in memory and its front written last. When it is full, or at a commit, it is closed and entered in the table of packs. What is in there of drafts that were not kept belongs to nobody after a power cut, and the collector finds it.
- A pack is never written in several runs here. Where free space is in small runs the packs are smaller, and if there is no run for one piece (69 blocks) the answer is `NoRoom`.

### Directories

A small one stays flat, up to 4 KiB, and becomes the tree of [tessera-fs.md](tessera-fs.md) beyond that, with the kernel's sizes: 32 names in a leaf, 64 children above. A change writes the nodes on the way anew. One in two levels, an old form, keeps it: its one part and its top are written anew, and `NoRoom` is said when a part doesn't fit any more.

### Trees and free space

- The trees are written copy on write, as in the C core: same split, same collapse, no merging. A node that was made for this commit and isn't committed is changed where it is. Changed nodes are held in the table of blocks and written when they are pushed out, or in step 2.
- Every tree that the superblock names stays: quotas, snapshots and the list of dead extents are carried over untouched. No snapshot is added here; a kernel does that at each of its commits.
- The index of blobs is kept up to date, and a volume that has none gets one with the first commit, as from Atrium's kernel: without it a blob is looked for in one pack after the other, and here each commit makes a pack. It has one entry for a hash. A blob whose hash is there already, since somebody else has the same content, is written all the same and its pack takes the entry over; that costs what a new entry costs. So nobody learns of it.
- **Free space for packs** is a tree of runs that isn't in the order of the disk (its keys are little-endian and compared as bytes, which can't be changed), so nothing can be looked for in it. The store reads it once, before the first change, and holds the 4,096 longest runs; the others stay in the tree and are not used until a later start.
- **Free blocks for nodes** are nowhere on the disk: a block is free if no tree reaches it. So before the first change all trees that the superblock and its snapshots name are walked, and each block reached is marked in a map of bits. The map is for 2^18 blocks, 1 GiB of nodes, some millions of files; what is behind that is never used here.
- **When a block may be used again:** one that a commit gives up is still in the state that the older superblock names, and so is free only after the next commit. That is one more map and one more list of runs, in memory alone. At the start they aren't known: so the first thing written to a volume is its own state once more, with the next generation, over the older superblock. Then both name the same, and whatever isn't reached is free. While the collector keeps a state (§4), all that this state reaches counts as used, and is free only when it is let go.
- **There has to be room to delete.** 256 blocks of the zone for packs and 256 of that for nodes are kept back: only `Remove` and the collector may use them.

## 4. What is thrown away, and when

A deleted file's blocks aren't free with the commit that deletes its name. Its pieces may be in other files, in a snapshot, in a draft, or open. The collector decides, and nobody else ever frees a pack:

1. **Begin.** Remember the state of this commit: its trees are kept whole until the collector has ended, whatever is committed meanwhile. Write down the contents of all files that are open and of all drafts.
2. **Mark.** From these contents, and from all inodes of that state and of every snapshot, with the content and the attributes: which packs hold a blob that is reached. If inode 1 pins contents by name, which only a kernel knows how to read, nothing is freed on that volume.
3. **Free.** Each pack in *that state's* table of packs that isn't marked leaves the table, and the entries of the index *that name this pack* leave the index (another pack may have the same blob, §3), in commits of a few packs. Its blocks can be used one commit later, as in §3.

*Why nothing that is needed is freed.* Every content that somebody has at the end was there at the beginning, or was made after it. If it was made after it, its new blobs are in packs that aren't in the table that is swept. The blobs that it took over are from a content that somebody had, and so back to the beginning by the same step: a draft begins from an open file or from another draft, an open file from a name, and a store never finds a blob by its hash for somebody who doesn't have it already (§3, no look-up). That is why this rule comes with that one.

- **A mark is one bit of 2^20, chosen by a hash of the pack's name and a number that is another one each time.** Two packs can have the same bit; then a dead one is kept until the next time. The error is only ever to keep. So the memory is 128 KiB, however many packs there are.
- It goes in small steps, one for each `Tend`, with at most 256 reads. The client that calls it is one of the plan with the right to do just that, on its own time. That was at the background level until 2026-12-31; then in one boot of seven others left it no time for minutes, and a volume that was written to without a pause had no room though most of it was garbage. So it has a time that it really gets, turns of 1 ms beside others of 4. In the first boot after that the collector ended 174 whole rounds while the writer made 116 changes of 90 KB on average, on a volume of 48 MiB. That is what the slice was chosen for. It is no rule for another writer or a larger volume, whose rounds are longer. What happens when the disk is full all the same is in §14. In between all others are served. If fewer than half of the nodes are free that were free at the beginning, the state that is kept is let go and the collector begins again later. A tree node that several snapshots have is walked once.
- If a blob takes more than one step to find, since the index lacks it and there are many packs, the round is given up, and all names of blobs are put into the index first, 64 with each commit. Then the round begins again.
- A pack for a group with a key of its own is never freed here.
- If anything is damaged on the way of step 2, nothing is freed: what can't be read could name something.
- **Not in this step:** a pack with one blob that is still needed keeps all its blocks. Putting such packs together comes after; the kernel's module does it too, so the volume isn't lost for it.

## 5. When the disk fails

Between two flushes nobody knows what has arrived. So:

- **If any write or flush of steps 1 to 3 fails, or was answered by another start of the driver** than the one that answered the first since the last commit, that commit isn't made. Nothing on the disk names what was written. The store goes back to the last state and begins with an empty pack; drafts that had something in the lost pack are `Failed` from then on, and can only be closed. Open files and drafts that didn't are as before.
- **If step 4 or 5 fails** it isn't known which state is there. The store asks the driver what the disk is, flushes, and only when that start of the driver has done so reads the superblock. If the new one is there, the change is done, and `Done` is the answer. If not, `Failed`, and the old state goes on. If it can't find out, the client gets `Failed`, the log says that nobody knows whether the last change is there, and the store forgets all it knew: the next change begins as after a start, with whatever the disk has then.
- What was written for a state that no superblock names yet is gone when the driver is another one. Whoever then reads it finds something else there. That is `Failed` and no damage, and the log says nothing.
- **A flush that failed is not simply tried again.** Disks and what is below them are known to forget what they couldn't write and to say yes to the next flush. After a flush that the disk *refused*, the driver refuses every other until it is started again ([columen-disk.md](columen-disk.md) §2), the store only reads from then on, until it is started again too, and says so in the log. (The kernel does the same.) A flush that had *no answer in time* is no refusal: perhaps it is done, perhaps not. The change is `Failed` or looked for as above, and the next one flushes again; if the disk refused the one before, the driver says so then. After a refusal nobody starts the driver again by themselves: a disk that can't keep what it is given is likely to be at its end, and whoever looks after the machine decides, by starting the disk's driver again and then the store. Until then everything can be read, and the line in the log is an error with the reason in it.
- `NoRoom`, `TooMuch` and damage found on the way end a commit before step 3, and it is undone in memory: the trees' roots, the maps of blocks and the lists of runs are what they were. A commit never ends after step 3 for want of time.
- The driver isn't believed for more than that it wrote what it says. What it gives back is checked as before; what it silently lost is seen when it is read.

## 6. Which volumes are written

Only when a client first wants a change, and only if all of this holds; otherwise `ReadOnly`, with the reason in the log, and reading goes on:

the journal is empty · the disk can be written and can flush · the volume is no backup disk · all trees could be walked, and every root is of its own kind, and no block of them is reached twice · no run of free space that is held overlaps another, lies outside its zone, or overlaps a pack of the table or an extent of the list of dead ones.

The last is there because free space is only what a tree with a checksum says: a wrong one would have us write over files. It is held against the present table alone. A snapshot has its own old one, and a pack that was given up since then may rightly be free; what a snapshot still needs is in the present table.

The preparation (§3: walking the trees, the free runs) can take more than one call may: it goes on where it was in the next one, and a call that finds it unfinished answers `Later`, a new answer for which the client's library asks again.

A file or directory in one of Tessera's quota domains isn't changed (`ReadOnly`): its account would be wrong then. Atrium's own volumes have such domains; those that Columen makes don't yet. **A client that may write can fill the disk.** That is accepted for the clients that the plan fixes. Before apps use a store each place has its limit, by these domains, which are made for it.

## 7. Time and memory

Writes count as reads do: at most 1,024 transfers and half a second for a call, 4,096 transfers for a client in a second. The time is looked at up to step 3.

New memory: four pens of 1 MiB, since a file of a kernel may have pieces that large, 260 KiB for the manifest that is being made, 64 KiB for the open pack's end, its index, eight maps of 32 KiB, 128 KiB of marks, two lists of runs of 64 KiB. For the same reason the buffers for reading are one of 1 MiB and three of 260 KiB. Together with the table of blocks the program has 7 MiB, all of it fixed.

A small change writes about ten blocks and waits for two flushes. Each client waits for its own; many changes in one commit, for unpacking an archive, are left until it is measured to be needed: then as a call that keeps several drafts together, not as a promise that is weaker.

## 8. How it is checked

*Every power cut.* A disk in memory with a cache: it notes each write, and a flush makes all before it certain. For each change of a long random series, and for each place in it at which the power can go: all of what was certain, with **any selection** of the writes after that, each whole, missing, or torn between two sectors. Selections are all of them where there are few, and otherwise random from a seed, with "all but one" and "only one" for each. The volume is opened again and has to be the state before or after the change, file for file and byte for byte; after `Done` only the one after. Then it is written to again.

*Two other readers.* After the series, and for a part of the cuts: the C reader gives the same files, and `tessera-fsck` finds nothing. Volumes from Atrium's own tools, and with things in them that we never write (directories in two levels, packs in several runs, pieces of odd sizes, snapshots, attributes, links), are changed here and held against a plain model.

*Never written over:* the disk in memory knows for each write which blocks the two superblocks' states reach, by a walk of its own that doesn't use the store's maps, and stops the test if one of those is written.

*Failing disks:* each transfer in turn is refused, or the driver is another one from there on, or a flush is refused.

*The collector* at every step against changes, open files and drafts at random: at the end each content that somebody has is read whole, and with nobody holding anything, one more round leaves no dead pack but those with the same bit.

*Hostile volumes* as for reading, now with changes, among them free space that has a pack's blocks: no panic, no transfer outside the volume, never one to a superblock whose state can't be walked.

*Boot.* A writer that makes, changes, moves and deletes for ever while the reader of the last step goes on; the driver and the store are ended in between; the same volume is written here, by Atrium's kernel, and here again, with `tessera-fsck` after each; Vaahana itself is ended without warning in the middle, several times, and started again on the same disk. Then the script reads the volume with the C reader and `tessera-fsck`, and every change that the writer had said to be done is there.

*Planted faults:* each of the five steps left out or in another order, the wrong superblock written over, a block used one commit too early, the state that the collector keeps not counted as used, an entry of the index removed by its hash alone, each root of the collector left out, its step 3 with the present table instead of that state's, each way back of §5.

## 9. Growing

A volume grows by one commit: `total_sectors` and the zone for packs get longer, and the new run goes into the free space. The zone for nodes stays as long as it was. So nothing in the above may take either length for fixed, and the superblock's are read again with each state. The call itself comes with the cell for partitions, since the partition has to grow first; it needs a right that no client of files has.

## 10. Steps

1. Trees, runs, packs and the commit, with the power cuts of §8; no calls yet.
2. Drafts and directories; the calls and the service.
3. The collector.
4. The program, the plan, the boot.

Each is reviewed; they go to main together or one by one, as Shankar decides.

## 11. Not in this step

Links made here, attributes, snapshots made here, packs put together, sharing of equal pieces, limits for places, sealed volumes, clients that come and go, growing (§9).

## 12. What is different from the first design

- The layout of files (§3): 256 pieces a list and one tree, not 128 and four levels. The first would have been a valid volume, but the kernel's writer looks for its own form.
- Pens of 1 MiB. The reader took pieces of 256 KiB at most, and Atrium's kernel writes files of 64 MiB and more in pieces of 1 MiB: such files were said to be damaged.
- An index of blobs is made where there was none, and the collector completes one that lacks entries.
- After an unknown state the store goes on by looking again, instead of only reading: it finds out what is there in the same way as after a start. Only a flush that the driver refused ends the writing; one that had no answer in time doesn't.
- A round is given up by what it costs (half of the free nodes), not at an eighth of the zone, which on a small volume it could never reach and on a large one would be late.

## 13. As checked

- **Host tests** (`columen/cells/tessera/src/tests/writing.rs` and `writing/collecting.rs`, `columen/cells/files/src/tests/writing.rs`): all that §8 says up to the hostile volumes. `TESSERA_FSCK` names the checker, else its part is left out.
- **Planted faults:** some fifty, each in a copy of its own. Those that were not found at first showed what no test asked: two faults in a row, a piece lost in the middle of a round, a round after an unknown state, contents that only an open file has, attributes, packs of a group. One remains, that only makes the collector ask more often than it needs.
- **The boot** (`scripts/columen-cells-smoke.sh`): one cell reads as before, one changes for ever (`columen_supervisor::trial::changes`: a file of a new size each round, in place of an older one's name, a directory that comes and goes, a list of the rounds that grows), one tidies up. The disk's driver and the store are ended in between, and the supervisor. Afterwards `columen-cells-volume.py look` reads the volume with the C reader and `tessera-fsck`: every round that was said to be done is there, and all else is as it was made.
- **Ended without a word:** `scripts/columen-cells-cuts.sh` kills the machine at a random moment of the changes, again and again on one volume, and looks after each.
- **Atrium's own kernel:** `scripts/columen-cells-atrium.py` boots a FreeBSD guest with `tessera_fs.ko` on a volume as a boot left it. It reads every file, makes, changes, moves and removes some, mounts it once more; then the cells boot on that volume again, and the look afterwards holds both sides' files against what they said.

What it found: the changer of the boot took a round that had been cut off for damage and stopped, and only the count of rounds after each cut shows that.

In the eighth of nine boots all three clients got a wrong answer once, just after the store was started again: a flush that had no answer in time was taken for a refusal, so the store wrote nothing any more, and whoever tidies up took `Later` for an error. The volume was good. A boot that ended the store again and again showed both.

Owed: that the supervisor hears of a disk that refused a flush, and shows it to a person, instead of a line in the log alone; what a change costs on a processor; packs that are partly needed are not put together yet (§4).

## 14. A disk that is full, or full of garbage

*Built 2026-12-31.*

Before this a change that found no free blocks was answered `NoRoom` at once, though a deleted file's blocks may only wait for the collector (§4). A program couldn't tell the two apart, and a user would have been told that the disk is full when it isn't.

**The rule.** `NoRoom` for want of blocks is only said to a client after a whole round of the collector that *began after that client was first refused* has ended, and there is still no room. Until then the answer is `Later`, and **the refused call itself does one step of the collector**, on the caller's time and from the caller's reads. The client library asks again already, up to 10,000 times (after that the program gets `Later` itself, which is an answer of its own and no silence), so the round comes to its end without anybody else, also if no cell tends the store, or if that one gets no time.

- *Whose blocks.* A new `Wrong::NoBlocks` is said where blocks are lacking: no run for a pack, one that is too short for the blob, a list of pieces that fits but not with the tree above it, and no free node. The other places of `NoRoom` are limits of a file or of the format (§3, §7); tidying doesn't help there, and they stay as they are. On the way out of the store both have the label `NO_ROOM`, so the calls don't change.
- *What is remembered.* One word for each client, in the service: the number of the round that was last begun when it was first refused. A call of that client that is done, or answered `NoRoom`, forgets it. Nothing is remembered for the store as a whole. So nobody can keep another from its answer, and no list is needed of all that may make garbage (a commit, a file that is closed, a draft that is dropped, a cell that ended).
- *The number of a round* goes up when one begins. A round that ends with its last pack looked at notes its number as swept. What a round looks at is fixed when it begins: the packs that the table had then. So nobody can lengthen it by writing. One that is broken off (too few nodes, a store that lost its disk) does not count, but after four more rounds have begun and none has ended the client is told `NoRoom` too: there is none, and what others do keeps the collector from ending.
- *One commit more.* What a round frees can be used one commit later (§3), so when the round has ended the call makes an empty commit if something still waits for one, once however many clients wait, and the client is told `Later` a last time.
- *What it costs.* On a disk that really is full, each try costs a round before the client hears it. Its own time and reads pay for that; others are served after each step, as with `Tend`. If its reads of this second don't suffice for a step it is told `TooMuch`, as today.
- *What it may not do.* The step is the one that `Tend` does, with all that clients have open, that client's own draft too. It frees nothing that `Tend` would not. A writer that has no right to tend can cause it only by being refused.
- If a step fails, that is the answer if the disk failed (`Failed`, `Unsure`). If the collector can't work on this volume (damage, or a kernel's pins), nothing will ever be freed: `NoRoom`, and the damage is said in the log by `Tend` as today.

**A refused change leaves nothing of itself.** Asking again is only safe if each try begins from the same place. Nodes and runs went back already. But what a change had put into the pack at hand (a directory's new content, say) stayed there, for nobody: each try would have added one more, until the pack was full and the disk with it. Now a commit marks how far the pack is when it begins, with what is in its tail, and a change that isn't made takes the pack back to that; a pack that was ended for it is open again. What a draft has written before that change stays, since the draft has it. A list of pieces is only written if the tree that names it finds room too (`Desk::fits`).

**Seen from outside.** `Tend` answers a second word: how many bytes can be written now without anything being freed before. Only who may tend gets it, since it shows what others write. The boot test's tidying cell tells the root task the least it saw, which prints it with the number of rounds, so that a drift towards full is seen before there is no room.

**How it is checked.** `columen/cells/tessera/src/tests/writing/full.rs`: a file is replaced until three times the volume has been written and nobody tends; a disk that is full is said to be after a round or two, each time, and has room again after files were deleted; a round that was under way doesn't count; rounds that are always broken off end the wait; a directory is refused thirty times for want of nodes, and after each the runs, the pack and the free nodes are what they were, with somebody's pieces in the same pack, which are read at the end; a list without its tree. The calls: `who_finds_no_room_helps_to_make_some` in `columen/cells/files/src/tests/writing.rs`. The pack is taken back too when it was ended for the change, when its tail had been written since, and when it was full, so that a commit of its own had to end it first. If the disk's driver was lost there is no pack any more, and each draft that had something in it is told (§5). Twenty-three planted mistakes.
