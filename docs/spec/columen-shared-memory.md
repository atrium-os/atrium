# Columen: memory that two cells share

Design and as built, 2026-12-30; the design is reviewed. Its first user is the disk driver ([columen-disk.md](columen-disk.md) §2), whose bytes went through messages alone before: three sectors in a call, copied twice.

## 1. What is needed

A client and a server have a piece of memory that both can read and write, so that a call only says where in it something is. A device of the server's may read and write there too. The rule that decides everything else:

**Neither of the two may be able to hurt the other by ending, or by taking memory back.** If the client gave the server memory of its own, the server would fault where it touches it after the client has ended, and a device would be refused in the middle of a request. The other way round the client would fault when the server ends, which happens to every server some day.

So the memory belongs to neither. It belongs to the relation between the two, which is an entry in the plan.

## 2. A region

- **In the plan** a use can say how much it shares: `Uses { name: "disk", shares: 16, .. }`, bytes as a power of two, from 4 KiB to 1 MiB, or none. There is one region for that use, for as long as the supervisor runs.
- **It is one frame**, so it lies in one piece for a device too, and is mapped with one call.
- **The supervisor makes all regions** when it starts, before any cell, from memory that is for nothing else. It keeps the capability with the owner's right and never revokes it while it runs. What a cell gets is a plain copy, to read and write. By the kernel's rules (kernel §3.6) a plain copy can neither seal the frame under the other nor take it back, and makes no program of it.
- **Each new instance of either side gets the same region.** The content stays as the ones before left it.
- **What an instance had goes with it, wherever it is.** A cell could hand its copy on to another one, and that would then read and write what the next instance shares. So for each of the two sides the supervisor makes a copy of its own, with the owner's right, and the cell's is made from that. When the instance is ended, after its cell is gone, everything under that copy is taken back; the region and the other side's stay. (Found by the supervisor's model test, not in the design that was reviewed.)

So neither of the two ever sees the region vanish while the supervisor runs. When the supervisor itself ends, every cell it started is to be ended anyway: the root task takes back all it had, the regions with it, and the next supervisor ends those cells and makes the regions anew, all nought. In between a cell may stop by a fault where it touches its region, as it may already by the loss of its ways. The kernel answers the taking back only when the IOMMU has let go, so no device writes to memory that is somebody else's by then.

**Where the memory comes from.** The root task keeps 2 MiB of its own memory for it from the start on and hands it to each supervisor (`Given::Block`). Whether all regions of a plan fit in there is checked when the plan is built (`Wrong::Shares`): sorted by size, the largest first, with the kernel's header for each. At most 16.

## 3. How a cell finds it

The start record gets one more kind of thing, `Shared`: a frame, and a number that says

- for the client: the number by which it knows the service, as for `Service`;
- for the server: the entry of the client, which is what the badge of that client's calls has in it;
- which of the two it is, and how large the region is.

A server so never has to believe a client which region is meant: it takes the badge of the call, and looks up the region of that entry. A client that has none is told `Refused`.

A client has at most one region with a server, since that knows it by the client's entry; the plan checks it. The loader takes a frame with `GIVE` for this kind. That it is one is for whoever gives it to see to: with something else the cell can only not map it. The runtime maps it (`OwnSpace::map`) as `Mapped`, whose words are read and written one at a time as they are now, since the other side may write at any moment. No reference to such memory is ever made.

A cell maps in its own address space, or the memory manager does, and not both (loader §10). So a cell that shares has no account of its own for now, which the plan checks.

## 4. What each side may believe

Nothing that lies there. Whoever needs to check something copies it out first and checks the copy. What counts, a sector or a length, stays in the message, which nobody else can change after it was sent.

- *A client changes what it wants written while it is being written:* it gets a mixture on the disk, in its own sectors.
- *A server writes nonsense:* it could do that in an answer as well.
- *Between two clients:* each has a region of its own.

**Between two instances of a client.** The first ended in the middle of a request, and the device may still write into the region for the second. Therefore: **a client uses its region only after its first call was answered.** A server that does one thing at a time has then finished, or given up, what it did for the one before. A server that will do several at a time has to finish the older instance's requests before it answers the new one's first call; it knows them apart by the badge, which has the number of the instance. If the driver gave the old request up because the disk was late, it ended, and the device was stopped before the next one began.

This is a rule for the client's own good and no guard. One that does not keep it meets data of its own entry and of nobody else. `columen_disk::client::Wide` keeps it: there is none before the disk said what it is.

**Between two instances of a server.** The device manager has brought the device to rest and taken its domain away before the next one starts (devices §12, §14). What was under way when the server ended may be there in part, and the client's call ended with an error.

**What is left from an earlier instance of the client** its next one can read. That is the same entry of the same plan. When one entry serves several people one after the other, that is not good enough: then the supervisor has to end both sides, or the server has to be asked to let go of the region first. That comes with the principal table. **Until then no entry changes its person, and that alone keeps two people apart here.**

## 5. The device

The server lets its device reach the region by a call of its own, `Reach::shared(region)`, which is the one exception to "only frames that it made itself" (devices §14). It is mapped once, at the start, for reading and writing, and stays until the server ends. A device that goes wrong can write into the region at any time. It could tell its server wrong bytes before as well; it reaches no more than the data of whoever uses the disk.

A device may also write after it said that it was done. With one client that is that client's own data, and harms nobody. **With several clients this has to be decided anew:** the device would reach all their regions at once, and one that goes wrong could write one client's data into another's. Mapping only the one that is in work costs an answer of the IOMMU for each request. Decided for the disk with partitions ([columen-partitions.md](columen-partitions.md) §2): the device reaches the memory of up to four clients for as long as the driver runs. It can give each of them wrong bytes in any case, and what it could do more is no more than that; and the driver holds an offset against the caller's own memory alone.

## 6. The disk's calls

| call | words | answer |
|---|---|---|
| `ReadTo` | first sector, count, from which byte of the region | epoch |
| `WriteFrom` | the same | epoch |

Count is at least one and at most what fits in the region, the byte a multiple of 512, and byte and count times 512 are checked together against its size without wrapping. The device gets one descriptor with the place in the region instead of one of the driver's own buffers. The driver itself never maps the region. It is not made nought before a read, since whatever is there is the client's own. After a call that failed nobody knows what is in it.

The calls with the bytes in the message stay for clients without a region. Everything else in [columen-disk.md](columen-disk.md) holds as it is: one request at a time, one client, the epoch, what a `Flush` means.

## 7. What it costs in trust

The supervisor holds a capability to every region and could map it. It could call every service in anybody's name before that, since it makes the badges; so it learns nothing new. It never maps one, and has no code to: a test of the plan's fails if the supervisor's source names an address space, a window or a mapping.

No new `unsafe`: `Mapped` is what is used for device registers and buffers already.

## 8. How it is checked

*Host:* the plan refuses a size that is out of range, too much in all, a share with a cell that has an account, and a server without memory of its own. The supervisor's model has the regions: each instance of the two entries gets the region of its use and no other cell does, without the owner's right, over every ending and restart in any order, and a failed step leaves none. That a copy which was handed on ends with its instance. The loader passes the frame on, and it outlives the cell. The disk's service with every pair of places and counts around the ends of the region and of the disk, none and too many among them, and all rights; the driver over the device in software, which writes and reads in the region and nowhere beside what was asked.

*Boot:* the cell that uses the disk reads 64 KiB in one call and finds the script's words, is refused seven kinds of wrong places, and writes three sectors from the middle of the region. It goes on when the driver was ended twice. It leaves a count in the region, is ended and started again, and the next one finds it, while the disk's driver ran on (`what-two-share-outlives-both`); after the supervisor was started again it is nought. The file is looked at afterwards, as before.

*What it brings:* the boot measures both ways, a read of three sectors in the message, and of 3, 8 and 128 sectors in the region.

*Under KVM* (2026-12-30, 63d6e9100, Ryzen 9 9900X at 4.4 thousand million counts a second, the kernel with its tests, Vaahana's disk; middle of 101): a read costs 142 µs for 3 sectors and 141 µs for 8 in the region, and 141 µs for one sector in the message. Of that, 62 to 79 µs is what a call costs that never gets to the device. In three more boots the same day (ad716ca14) 128 sectors in the region, 64 KiB, cost 143 to 144 µs, and three by message 141 to 170. So the size costs nothing that can be seen, up to the most one call takes, while the same 64 KiB by message are 43 calls of that price. The disk is Vaahana's, with the file in the host's memory: a real one adds its own time.

## 9. Not in this step

- **Memory that a program shares when it wants to**, such as a window's picture with the compositor: made while it runs, of the size it asks for, given to somebody it names. That needs the memory manager and a way to take it back that the other side survives. The kind in the start record and the rules of §4 are the same; who makes the memory is not.
- Regions between more than two.
- Rings of requests in shared memory, with a notification instead of a call for each. The numbers of §8 decide whether they are worth it.

## 10. Whom this does not serve

A region is for two entries of the plan. That is right for the disk, and for a store with a fixed set of clients. It is not for a file store or a network that serves apps, which come and go and can't each be an entry of the plan: that needs the first kind in §9, and nobody should stretch regions of the plan to it.
