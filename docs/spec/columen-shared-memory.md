# Columen: memory that two cells share

Design, 2026-12-30, for review. Nothing is built. Its first user is the disk driver ([columen-disk.md](columen-disk.md) §2), whose bytes go through messages today: three sectors in a call, copied twice.

## 1. What is needed

A client and a server have a piece of memory that both can read and write, so that a call only says where in it something is. A device of the server's may read and write there too. The rule that decides everything else:

**Neither of the two may be able to hurt the other by ending, or by taking memory back.** If the client gave the server memory of its own, the server would fault where it touches it after the client has ended, and a device would be refused in the middle of a request. The other way round the client would fault when the server ends, which happens to every server some day.

So the memory belongs to neither. It belongs to the relation between the two, which is an entry in the plan.

## 2. A region

- **In the plan** a use can say how much it shares: `Uses { name: "disk", shares: 16, .. }`, bytes as a power of two, from 4 KiB to 1 MiB, or none. There is one region for that use, for as long as the supervisor runs.
- **It is one frame**, so it lies in one piece for a device too, and is mapped with one call.
- **The supervisor makes all regions** when it starts, before any cell, from memory that is for nothing else. It keeps the capability with the owner's right and never revokes it while it runs. What a cell gets is a plain copy, to read and write. By the kernel's rules (kernel §3.6) a plain copy can neither seal the frame under the other nor take it back, and makes no program of it.
- **Each new instance of either side gets the same region.** The content stays as the ones before left it.
- When the supervisor ends, every cell it started is ended first, and then the memory is taken back as a whole. The kernel answers that only when the IOMMU has let go.

So nobody ever sees a region vanish, and there is no error for that case, because there is no such case.

**Where the memory comes from.** The root task opens an account with the memory manager for the supervisor and gives it one chunk (2 MiB). Whether all regions of a plan fit in there is checked when the plan is built (`Wrong::Shares`): sorted by size, the largest first, with the kernel's header for each. The account is closed when the supervisor's cells are gone.

## 3. How a cell finds it

The start record gets one more kind of thing, `Shared`: a frame, and a number that says

- for the client: the number by which it knows the service, as for `Service`;
- for the server: the entry of the client, which is what the badge of that client's calls has in it;
- which of the two it is, and how large the region is.

A server so never has to believe a client which region is meant: it takes the badge of the call, and looks up the region of that entry. A client that has none is told `Refused`.

The loader takes a frame with `GIVE` for this kind and for no other. The runtime maps it (`OwnSpace::map`) as `Mapped`, whose words are read and written one at a time as they are now, since the other side may write at any moment. No reference to such memory is ever made.

A cell maps in its own address space, or the memory manager does, and not both (loader §10). So a cell that shares has no account of its own for now, which the plan checks.

## 4. What each side may believe

Nothing that lies there. Whoever needs to check something copies it out first and checks the copy. What counts, a sector or a length, stays in the message, which nobody else can change after it was sent.

- *A client changes what it wants written while it is being written:* it gets a mixture on the disk, in its own sectors.
- *A server writes nonsense:* it could do that in an answer as well.
- *Between two clients:* each has a region of its own, and nobody has two regions that are another's.

**Between two instances of a client.** The first ended in the middle of a request, and the device may still write into the region for the second. Therefore: **a client uses its region only after its first call was answered.** A server that does one thing at a time has then finished, or given up, what it did for the one before. A server that will do several at a time has to finish the older instance's requests before it answers the new one's first call; it knows them apart by the badge, which has the number of the instance.

**Between two instances of a server.** The device manager has brought the device to rest and taken its domain away before the next one starts (devices §12, §14). What was under way when the server ended may be there in part, and the client's call ended with an error.

**What is left from an earlier instance of the client** its next one can read. That is the same entry of the same plan. When one entry serves several people one after the other, that is not good enough: then the supervisor has to end both sides, or the server has to be asked to let go of the region first. That comes with the principal table, and until then no entry changes its person.

## 5. The device

The server lets its device reach the region by a call of its own, `Reach::shared(region)`, which is the one exception to "only frames that it made itself" (devices §14). It is mapped once, at the start, for reading and writing, and stays until the server ends. A device that goes wrong can write into the region at any time. It could tell its server wrong bytes before as well; it reaches no more than the data of whoever uses the disk.

With several clients the device reaches all their regions at once. Mapping only the one that is in work costs an answer of the IOMMU for each request. It is measured before it is decided, when there is a second client.

## 6. The disk's calls

| call | words | answer |
|---|---|---|
| `ReadTo` | first sector, count, from which byte of the region | epoch |
| `WriteFrom` | the same | epoch |

Count is at most what fits in the region, the byte a multiple of 512, and both are checked together without wrapping. The device gets one descriptor with the place in the region instead of one of the driver's own buffers. The region is not made nought before a read, since whatever is there is the client's own. After a call that failed nobody knows what is in it.

The calls with the bytes in the message stay for clients without a region. Everything else in [columen-disk.md](columen-disk.md) holds as it is: one request at a time, one client, the epoch, what a `Flush` means.

## 7. What it costs in trust

The supervisor holds a capability to every region and could map it. It could call every service in anybody's name before that, since it makes the badges; so it learns nothing new. It never maps one, and has no code to.

No new `unsafe`: `Mapped` is what is used for device registers and buffers already.

## 8. How it is checked

*Host:* the plan refuses a size that is out of range, too much in all, a share with a cell that has an account, and a server without memory of its own. The supervisor's model has the regions: each instance of the two entries gets the region of its use and no other cell does, without the owner's right, over every ending and restart in any order, and a failed step leaves none. The loader takes a frame for `Shared` alone. The disk's service with random places and counts around the ends of the region and the disk.

*Boot:* the cell that uses the disk reads and writes 64 KiB in one call and finds the script's words. It leaves a mark in the region, is ended and started again, and the next one finds it, while the disk's driver ran on. The same when the driver ends. Another cell has no region. The file is looked at afterwards, as now.

*What it brings:* the boot measures both ways, a read of three sectors in the message and of 8 and of 128 sectors in the region.

## 9. Not in this step

- **Memory that a program shares when it wants to**, such as a window's picture with the compositor: made while it runs, of the size it asks for, given to somebody it names. That needs the memory manager and a way to take it back that the other side survives. The kind in the start record and the rules of §4 are the same; who makes the memory is not.
- Regions between more than two.
- Rings of requests in shared memory, with a notification instead of a call for each. The numbers of §8 decide whether they are worth it.

## 10. Questions for the review

1. The region belongs to the plan's use and outlives both, instead of being lent by one of them: is there a case where that is too little for a file store or a network?
2. The supervisor makes the regions. The other way is that the memory manager makes them and the supervisor only names numbers, so that it never holds a frame. It costs calls in two cells of the critical set. I think it is not worth it as long as the supervisor makes all badges.
3. "The first call was answered" as the point from which a new instance may use the region (§4): is that enough with one request at a time, when the driver has given up a request because it was late? The driver ends then, and the next one's device is at rest.
