# Columen: the disk driver

Design, 2026-12-30, reviewed, and built the same day (§10 says how it differs). It is step 5 of [columen-devices.md](columen-devices.md) §9, and uses its §11 to §14.

## 1. What it is

A cell that has one disk and serves blocks of it to whoever the plan lets. It is the first driver that is of use, and the store needs it next. The first disk is virtio block on PCI, which Vaahana has.

It is made of three parts, so that the next disk or the next machine changes one of them:

| part | knows | next to it later |
|---|---|---|
| **service** (`service`) | calls, rights, sectors, epochs | nothing: the same for every disk |
| **request** (`block`) | what a virtio block device wants for a read, a write, a flush | NVMe, an SD card |
| **transport** (`pci`) | where status, features, queue and notification of a virtio device are | the same registers without PCI, on a board that a [forma](forma.md) describes |

The queue (`queue`) lies between the last two and is for every virtio device. All of it is host code over traits, in `columen/cells/disk`; the program only puts them together.

## 2. The calls

| call | words | answer |
|---|---|---|
| `Size` | | epoch, sectors, whether it can be written |
| `Read` | first sector, count (1 to 3) | epoch, the bytes |
| `Write` | first sector, count, the bytes | epoch |
| `Flush` | | epoch |
| `ReadTo` | first sector, count, from which byte of the shared memory | epoch |
| `WriteFrom` | the same | epoch |

A sector has 512 bytes, as in virtio. The right to read and the right to write are two bits in the badge; `Flush` needs the right to write.

**In `Read` and `Write` the bytes are in the message.** A message has 240 words, so three sectors fit. That copies each block twice and costs a call for each 1.5 KiB, which is slow for a store that wants 4 KiB at a time. I looked at two ways to do without, and neither is safe:

- *The client sends a frame of its own.* It can take that back at any time. The driver would fault where it copies, or the device would be refused in the middle of a request, after which some devices do nothing more for anybody.
- *The driver lends a frame of its own to the client.* Then the client faults when the driver ends, and a client must survive its server.

Both go away with memory that belongs to neither and outlives both ([columen-shared-memory.md](columen-shared-memory.md)). If the plan has a client share some with the driver, `ReadTo` and `WriteFrom` name a place there, for as many sectors as it has room for, and nothing is copied. The driver never looks into it. The other calls stay as they are. A disk whose blocks are larger than a sector (4096) can't be written in pieces of three sectors without reading first, so such a disk is refused, with a line in the log, until then.

**What a client can rely on.** `Write` is answered when the device has it, and it is on the disk for certain when a `Flush` after it was answered. If the device says that it has no such cache, `Flush` has nothing to do. **The epoch is in every answer:** it is another one after the driver was started again, and what was written and not flushed before that may be gone, since the device was reset. Whoever writes keeps what it wrote until its `Flush` was answered with the same epoch.

Once the device has refused a `Flush`, every `Flush` fails until the driver was started again. A disk may forget what it couldn't keep and say yes the next time, and whoever asked may have waited no longer or be another client. So a client whose `Flush` had no answer in time may ask again and believe what it hears.

A request that failed has done an unknown part of its work: of a `Write` of three sectors some may be the new ones and some the old. That is said, and not tried again by the driver. Whoever needs all or nothing has to keep the old ones elsewhere until a `Flush` was answered.

## 3. One request at a time

The driver has one thread and serves on its callers' time. It gives the device a request, waits for its interrupt, and answers. While it waits it uses no time, and the next caller waits. So a caller at a high level can wait for the request of one at a low level: for one request, at most the time limit of §5. That is enough for one store that is its only client, and **the plan refuses more clients than it says**: a service says how many entries may call it (`most`), and a plan in which more do does not build. A disk with partitions has several, each with its own ([columen-partitions.md](columen-partitions.md) §2). That goes when there are more requests at a time. More at a time comes when it is measured to be too slow; the kernel can wake a server for a message or a notification, whichever comes first, so it needs nothing new.

## 4. What the device reaches

Four buffers of `Reach`, and the domain has nothing else:

| buffer | the device may | what is in it |
|---|---|---|
| orders | read | the queue's descriptors, its ring of offers, the header of the request |
| out | read | the bytes of a `Write` |
| answers | write | the ring of what is done, the status of the request |
| in | write | the bytes of a `Read` |

So a device can't change what it was told to do, nor what is to be written. Vaahana's device has to offer the feature that says its accesses go through the IOMMU (`ACCESS_PLATFORM`), and one without it is refused: it would reach nothing here, or everything.

**The device is not trusted with anything but its own blocks.** What it writes is read once and compared with the one thing it can be: the ring's count is one more than before, the entry is the descriptor that was offered, the length is no more than was asked, the status is one of three. (A length that is less is not held against it: devices are known to count wrongly there, and what was not written is nought.) Anything else is a broken device (§5). `in` is made nought before each `Read`, so that a device that says done and wrote nothing does not give one client what another read before. The bytes are copied out of it once. A device may still write to `in` after it said that it is done. That harms nobody as long as there is one request at a time: the next one makes it nought again, and until then nobody reads it.

**A client is not trusted either.** Count and place are held against the size of the disk by arithmetic that can't wrap; the number of bytes has to be that of the sectors, no more and no fewer.

**Order.** Descriptors and header, then the ring's entry, `order()`, the ring's count, `order()`, the notification. On the way back: the count of what is done, `order()`, then the rest.

## 5. When something goes wrong

- *The device says that the request failed:* `Failed`, and the driver goes on.
- *It does not answer in time, or answers nonsense, or asks to be reset:* a line in the log that says which of these it was, and the driver stops, **with the caller unanswered**. The supervisor starts it again, the manager resets the device (§12 there), and the epoch is another one. The caller's call ends with an error, and the stop is held against it (supervisor §15): a client that finds a way to make the disk fail is cut off after its third time. The other way round, answering first, nobody would ever be found to have done it, and one client could keep the disk down for all. The price is that a client can be cut off from a disk that is itself broken; it has not much to lose there, and the log's line under the driver's epoch tells a person the one from the other. A disk that is broken for good leads to the driver being given up, as any cell that fails too often.
- *In time* is as long as the driver waits for an answer of the device manager. The plan says that; a cell has no other measure of a second. The disk's own clients have to be told a longer time.
- *There is no such disk:* the driver never starts. *It lacks what is needed:* a line in the log that says what, and the driver says that it is done.

There is no reset by the driver itself: one way to get a device to its beginning is enough, and that one takes its memory away first.

**Interrupts are hints.** After each the driver looks at the ring, and waits on if there is nothing. The device gets one queue and one interrupt; changes of its configuration are not listened to.

## 6. Starting

By the virtio 1.x specification, §3.1: status nought and read back so; the driver is there; the features. Needed: `VERSION_1`, `ACCESS_PLATFORM`. Taken if offered: `FLUSH`, `RO`, `BLK_SIZE`. Nothing else, so that nothing that is not understood is in force. Then the status that says so, read back; the queue (8 entries, or fewer if the device has fewer, and at least 4), its three places, its interrupt, read back since a device may refuse it; on.

Where these registers are, a device says in its configuration space, which the driver reads through the manager's `Config`. Each place is a range, an offset and a length, and is held against the pieces of registers that the manager gives (§12 there), so nothing outside of those is ever touched. Where the queue is told of something new is a product and a sum of numbers that the device says: both are checked against overflow and the end of the structure. The table for interrupts is not among them; whichever number the driver writes there, the table has its own entries alone.

**The runtime needs three more ways to reach a register:** reads of one and of two bytes, and a write of one byte, as the specification asks for each field by its own size. That is `unsafe` code in the module of the processor, and is counted in `TRUSTED.md`, which needs Shankar's word.

## 7. How it is checked

*Host.* The queue and the request over a device in software that does what the specification says, and over one that writes at random into all it may write: never a panic, never a wait without an end, never bytes that were not asked for, never an answer *done* unless the ring says so. The transport over registers that check each access's size and the order of the steps, and over configuration spaces of random bytes. The service over a disk that is an array, with random requests at both ends of the disk and of the numbers.

*Boot.* `scripts/columen-cells-disk.py` makes a disk whose every sector has its own number in it, a second one beside the one the machine starts from. The cell that uses it writes nothing before it has seen that the disk has the right size and the right words in it: a wrong plan is to be a failed test and not somebody's lost disk. It reads sectors from both ends and the middle, is refused beyond the end and without the right, writes four sectors and flushes. Then it goes on for ever: it writes a sector for the epoch it sees, flushes, and reads that and what it wrote at first. Meanwhile the root task has the device manager end twice, and the disk's driver with it, and the cell has to come to the third epoch without having been started again itself. After that the supervisor stops, and everything begins once more on the disk as it is by then. **When the machine is off the script looks at the file:** seven sectors have been written, 100 to 102, 201 to 203 and the last one, and all others are as they were.

*Planted faults:* each line of the order in §4; each comparison of what the device wrote; `in` not made nought; the epoch.

## 8. Steps

1. Queue, request and transport, on the host. *Done.*
2. The driver with the service, and the boot. *Done.*
3. What a call costs on a real processor: measured on 2026-12-30, figures in [columen-shared-memory.md](columen-shared-memory.md) §8. Owed: what four in a row cost, which decides about more requests at a time.

   The boot tells it in counts of the time counter (`COLUMEN-TEST root trial c`, four words, each the middle one of 101 and above bit 32 the least): a call that the driver answers by itself, a read of one sector and of three, a write of three. `trial d` has the same for what is shared: how many instances of the client were there before, and reads of 3, 8 and 128 sectors.

## 9. What the review said

The design had no High. (1) To begin with the bytes in the message is right. (2) Not answer first: §5 as it is now. (3) The disk by its place is right for a system. Also: look before the first write (§7), one client (§3), three sectors may tear (§2), the checked address (§6), late writes to `in` (§4). Of the code: no High either; a device that counts too few bytes goes on (§4), the ring's entries are written each time instead of being taken to be nought, and the log says why the driver stopped (§5).

## 10. As built

- **The disk of the boot test is the second of its kind and not named by its place:** the place is another one in the software machine and under KVM. That is why its user looks at size and contents first. A system's plan names the place.
- **The device's order of bytes** is asked for in one function (`of_device`), so nothing changes on a machine of the other order.
- **A second request while one is under way** is refused before anything is written: the first version of the code found that out only after it had changed the header that the device might be reading. No caller could bring that about; a test does.
- **The runtime** reads one and two bytes and writes one (`Mapped::read8`, `read16`, `write8`).
- **Checked by** nine tests on the host with a device that does what the specification says and holds the driver to it: the size of each access, the order of the steps, what may be read when, that the ring's count comes after a barrier, which buffer it may write. 70,000 requests in a row, more than the ring's counts have numbers; 24,000 answers with a wrong byte in them; 200,000 configuration spaces with a wrong field. 57 planted faults: all caught but one that changes nothing, since a fourth sector has no room in the message either.
