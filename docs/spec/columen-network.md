# Columen: the network driver

Design, 2027-01-01, with the review of the same day worked in (§11), and built that day (§12 says how it differs). It is the next driver after the [disk](columen-disk.md), on the same footing: [columen-devices.md](columen-devices.md) §11 to §14 for the device, [columen-shared-memory.md](columen-shared-memory.md) for the frames. What the whole network is to be is in the [system's spec](atrium-microkernel-system.md) §7.

## 1. What it is, and what not

A cell that has one network card and carries Ethernet frames between it and **one** client. That client will be the cell that switches and filters (system's spec §7.2); until there is one it is a cell of the trial. The driver knows nothing of addresses, protocols or personas, and looks into no frame. The first card is virtio's on PCI, which Vaahana has.

| part | knows | next to it later |
|---|---|---|
| **service** (`service`) | calls, the slots and who has each, epochs | nothing: the same for every card |
| **card** (`card`) | what a virtio card wants for a frame, its address, its link | another card's rings |
| **transport and rings** (`columen/cells/virtio`) | virtio on PCI, a ring with many requests under way | virtio without PCI |

The third part was inside `columen/cells/disk`. It has a crate of its own now, which the disk uses too. Two copies of code that stands before a hostile device would be one too many.

## 2. Frames are in slots that the two share

The plan has the client share a region with the driver (`shares`), 64 KiB to 256 KiB. It is cut into slots of 2048 bytes, 32 to 128 of them. A frame begins at the start of its slot and has 14 to 1514 bytes, or 1518 with a tag, without the checksum that the card adds.

**Each slot belongs to the client or to the driver, and that is all the state there is.** At the start of an epoch all are the client's. It gives the driver slots with a frame to send and empty ones to be filled, and has each back when the card is done with it. The driver keeps who has which, so a slot can't be given twice.

The card writes and reads the slots itself. The driver never copies a frame, nor maps the region. The header that virtio puts before each frame is in a page of the driver's, so the client never sees one, and the card after this can do without.

## 3. The calls

| call | words | answer |
|---|---|---|
| `Begin` | | epoch; the card's address; the longest frame; how many slots; for each one a bit whether the driver has it; and a capability to wait for news with |
| `Exchange` | epoch, what to wake it for, then a word for each slot given | epoch, then a word for each slot that comes back |
| `Link` | | epoch, whether the cable is in, and the counts of §7 |

A word of `Exchange` says which slot, how long, and what: *send this*, *fill this*; and on the way back: *sent*, *filled*, *came back empty*. A message has room for all 128 slots, so an answer is never cut and there is nothing like "there is more".

**One call does both directions.** Under load a call carries many frames, and when there is little to do each has its own. That is the same gain that a ring in shared memory would give without a second thing to believe, and the numbers will say whether it is enough (§9).

The whole call is refused, and nothing of it done, if a slot isn't the client's, is named twice or isn't there, a length is out of range, there are more under way than the card's ring has, or the epoch is not this one.

## 4. On whose time

The driver has no time of its own once it is ready: it works in its client's call, as the disk does. But nobody asks for a frame that comes in. There were three ways:

- *The driver gets a reserve and hears the interrupt itself.* Then whoever sends us frames spends the driver's time, and the client's call waits when that is used up.
- *The client's call waits until something comes.* Then it can't send in the meantime, or the driver needs a second thread and a lock.
- *The client hears the interrupt.* The driver makes a notification, binds the card's interrupt to it, and gives the client a copy with nothing but the right to wait. The client wakes on its own time and makes an `Exchange`, in which the driver answers the interrupt and looks at the rings.

It is the third. A flood costs the client's reserve and nobody else's, and with that used up the slots stay full and the card throws the rest away, which is what is wanted. The client can bind the notification to its thread and hear its own callers and the card in one receive, which the switch needs. For that the plan has such a client *listen* to the driver, and then the notification is made for both by the supervisor ([filter](columen-network-filter.md) §7): the driver sets the card's interrupt to it in place of one of its own, rings it once when it is there, and `Begin` hands out nothing.

**What the client holds can't harm the driver.** It can take the bits, which are only for it. It can't ring the notification nor hand on what the driver has: the copy has the right to read alone. When the driver ends the notification goes with it, and a client that waits gets an error, not a fault. When the client ends its copy goes, and the next one gets another with `Begin`. The handler takes a notification only once (`SetNotification`), and that is why it is the driver's.

**The driver uses it for nothing of its own,** since its client can take the bits at any time: it never waits there, and no answer of its depends on one.

**No wake-up is lost.** In `Exchange` the driver first answers the interrupt (`Ack`). Then it takes all that is done, tells the ring from which one on it wants to hear, `order()`, and looks again. If there is more it takes that, tells the ring again and looks again, until there is nothing. That ends, as nothing new is given to the card meanwhile. To tell the ring before taking, or to look once only, would lose one: a card that rings once per wish doesn't ring for what it did before it saw the wish.

**How many interrupts.** The kernel turns an entry off after the fourth that nobody answered, and on again with `Ack`; since the ring is looked at after that, nothing is lost by it, but each time costs. So the driver takes virtio's feature for it (`EVENT_IDX`) if there is one: the card rings once, and not again before the next `Exchange`. Without it the card can at most ring once for each slot it has. For frames that were sent it doesn't ring at all unless the client asks, which it does when it has no slot left.

## 5. What the card reaches, and what it is believed

Reads: a page for each ring with the descriptors and the offers, and a page of headers to send, which are nought for ever. Writes: a page for each ring with what is done, and the page of headers received. Reads and writes: the region. Nothing else is in its domain; a card without `ACCESS_PLATFORM` is refused.

**The rings.** A request has a fixed place in the descriptors, so what a card says is done must be one of the places that are under way, each once, and no more of them than there are. The word is read once, after `order()`. Anything else is a broken card.

**The length** of a frame received is what the card says, less its header. More than the slot has is a broken card. Fewer than 14 bytes of frame, or nothing at all, comes back empty and is counted: devices give a slot back like that when a frame didn't fit.

**The header** of a frame received says nothing but noughts where a card could ask for checksums or segments, as neither was agreed on (§6). One that says something there is a broken card. How many buffers it says is not looked at: older ones leave that out.

**The slots may change at any time.** The card can write to the whole region whenever it likes, also to a frame that it gave back or that is to be sent. So what a client decides by a frame, it must decide by its own copy: read once, out of the slot, then judge, then hand on that copy and never the slot. This is the rule for the switch, and it means one copy of each frame there. To do without, the card's reach would have to be taken back for each frame, which costs more than the copy.

**Old bytes in a slot.** A card that says 1500 and wrote 100 shows the client what another frame left there. It is not made nought before, unlike with the disk: each frame went through the card in the first place, and it could have sent them again itself. The same for frames to be sent. That holds as long as the region is never another plan entry's, and it never is (shared memory §2).

**The client** is held to §3. It can send what it likes under any address: to stop that is the filter's work, and is why nobody else gets this name.

## 6. Features

Needed: `VERSION_1`, `ACCESS_PLATFORM`, `MAC`. Taken if offered: `STATUS`, `EVENT_IDX`, and `MTU` if it says 1500 or less, since a driver that takes it must be able to hold such a frame; less than 1280 is refused, as IPv6 needs that. An address that is nought or for a group is refused.

**Not taken: checksums and segments done by the card, merged buffers, several queues, the control queue.** With the first two, the header says things of a frame that somebody has to believe. They make a card faster, and come back when a stack is there and the numbers ask for them.

## 7. When something goes wrong

- *The card is broken or asks to be reset:* a line in the log, and the driver ends.
- *A frame to be sent isn't sent in time* (the plan's patience, as for the disk, and only as long as the cable is in): the same. With the cable out the time begins anew when it is in again, so a loose one is no failure. That a slot to be filled isn't, is no fault: nobody sent us anything.
- **Here the driver answers first and then ends,** unlike the disk. The disk leaves its caller waiting so that one of several clients that makes it fail is found and cut off. This one has a single client, and whoever sends us frames may be able to make a card fail; to cut the switch off would finish their work for them. The failure is the driver's own.
- **The driver is never given up.** A cell that fails five times in a minute of its running is, and whoever can make a card fail from outside would have the machine off the network for good. So a plan entry can say that it is always started again: after the fifth time it waits a minute, and then the counting begins anew. Only a person stops it, and the log says each time. That is a small change to the supervisor.
- *The driver was started again:* another epoch. The manager brought the card to rest and its domain is gone before the next one begins, so no old write arrives. All slots are the client's, and frames under way are lost, as frames may be.
- *The client was started again:* the region is the supervisor's and not its own, so it stays where it is, for the card too, and frames that come in the meantime find their slots. The new one asks `Begin`, learns which slots the driver still has, and goes on. What was received for the one before it gets; it is the same plan entry.
- *There is a lack:* a line that says what, and the driver says that it is done.

`Link` counts since the start: frames and bytes each way, slots that came back empty. The client asks as often as it wants to know of the cable; the driver takes no interrupt for it.

## 8. How it is checked

*Host.* The ring with a card in software that follows the specification and gives back in any order, and with one that writes at random: never a panic, never a slot that is two parties', never a place twice. The disk's tests over the moved ring, all of them unchanged. The service against a plain model that keeps who has each slot, with random calls, good and bad, restarts of either side in between. A wake-up that would be lost: the card finishes something between each two steps of `Exchange`, and the client must be rung or told. The cable out for longer than the patience, with frames under way: no failure. Planted faults for each rule of §3 to §5, each of which has to fail.

*On a boot.* Vaahana gives the card a cable to a UDP port (`--nic socket:`), and a small program in Python is at the other end, so nothing of ours judges itself. It sends back each frame with its bytes changed in a way that both know, and by itself sends the shortest, the longest, one too long, and a flood (and, as designed, one of 13 bytes, see §12). Checked: each frame once and right, in both directions; frames after the flood still come; driver and client each started again under the flood, with the card never found broken by it; the counts of both ends against each other; that a store at work beside a flood keeps its time.

It is one more PCI device, which moves the number of the test device (`PLACES` in the trial). On arm64 in Vaahana there is no IOMMU yet, so there the driver is refused, and the check is left out by name.

## 9. Numbers wanted

Under KVM, each at least three times: from a frame's arrival to the client having it; what an `Exchange` costs with 1, 8 and 32 frames; frames a second each way at 64 and 1514 bytes, and the client's share of a core at that. And how much of a call is telling the card (`EVENT_IDX` would let the driver leave that out while the card is at work, which it doesn't look at yet: C-NW-3). They decide whether a call for each batch is enough or the client needs a ring of its own.

## 10. Steps

1. `columen/cells/virtio` out of the disk: many requests under way, several rings, features as the driver says. The disk's behaviour unchanged, its tests and the faults planted in what has moved.
2. The card and the service, on the host.
3. Always started again, in the supervisor. The program, its entry in the trial, the boot check.
4. The numbers under KVM.

Then the switch and the first stack, which are notes of their own. No new `unsafe` and nothing asked of the kernel.

## 11. What the review said

2027-01-01, no High. *C-NW-1 (Medium):* a loose cable or a peer could have the driver given up for good: the patience stops with the cable out, and the driver is never given up (§7). *C-NW-2 (Medium):* whose the region is when the client is started again: the supervisor's, so the card never loses it (§7). Small: the notification is for the client alone (§4), a header that says what was not agreed on is refused (§5), and the disk's planted faults run over the code that has moved (§10).

## 12. As built

2027-01-01. `columen/cells/virtio` has the ring, the registers on PCI and the pieces of them; `columen/cells/net` has the card, the service, the client's side and the program.

- **Late is judged twice.** The driver runs only when it is asked, so at the moment of the call it can't know how long the cable was out before. A frame counts as late if it was there for the patience at one look, and again a whole patience later, with the cable in both times.
- **The order in `Exchange`** is: answer the interrupt, give the card what is new, then tell it what to wake for and take all that is done, again and again until a turn brought nothing. So the wish is always told before the last look (§4).
- **64 frames under way each way,** or as many as the card's ring has pairs of entries.
- **The supervisor:** an entry says `Again::Never`, `Mostly` or `Always`. For the last one the sixth failure within a minute is followed by a minute's wait and a count from nought. What ends by itself with `DONE`, or whose device isn't there, stays down as any other.
- **The driver says in the log what it did not get** when it can't begin, and not only what the card lacks.

What the first boots found, and no test on the host could: the program had no layout for the linker, and the loader refused it; its records were too large for its stack of 16 KiB, which the page below that caught (they are 9 KiB at most now, with all calls); and the device manager's client left the slot of its last answer named in the message buffer, so that the next call was refused (`OccupiedSlot`). The other clients that are handed something already took the name out again, and this one does now too.

**Checked on the host** by 15 tests over a card in software and over the bare ring, with 49 planted faults, each of them caught. Four were not at first, which gave three more tests: a card that doesn't say whether its cable is in, one that is rung for before there is a client, an interrupt that is never answered, and a slot that comes back in a way in which it was not given. The disk's 13 tests pass over the moved crate unchanged.

**On a boot** `scripts/columen-cells-peer.py` is at the other end of the cable. The cell `carries` asks four frames about every 50 ms in the lengths 24 to 1518 and compares each answer byte for byte; the peer sends frames of its own in between, of 14 bytes, of 1519 and 1600 (each has to come back as an empty slot), and 100 at once. The checks are `frames-are-carried`, `frames-go-on-in-another-epoch` (after the device manager was started again twice), `slots-outlast-who-gave-them` (another client, the same driver), `frames-outlast-their-driver`, `frames-again` with the second supervisor, and what the peer itself counted. In the first good boot it had 8,744 frames and none was wrong. Two faults planted for a boot fail `frames-are-carried`: a peer that changes one byte in every ninth answer, and a driver that never answers the card's interrupt. The second passed the check as it was first, since the few times the interrupt does ring were enough for it; the client now has to have been woken eight times in each epoch.

**A machine without devices** (arm64 in Vaahana for now): every check that needs one is named as `left out` and not as failed. The script that knows its machine wants each by name, so on x86-64 a check left out fails the run.

Owed: the numbers of §9; a store at work beside a flood (§8), since the flood of a boot is short; a frame of 13 bytes, which Vaahana's cable doesn't carry, so only the host's tests have it.

**The code's review** (2027-01-01) had nothing of High or Medium. C-NW-3: see §9. C-NW-4, that an answer has room for every slot: `ROOM` is defined as two more than there are slots, so the branch is only there because nothing may panic. C-NW-5, that a register can't be outside what the manager gave: each access is looked up in the mapped pieces and refused beyond the end of one (`Pieces::at`, `Mapped`), so a capability that says too much leads to a card that isn't begun.
