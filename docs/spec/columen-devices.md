# Columen's device manager, and the first drivers (design, 2026-12-29; built, 2026-12-30)

The cell that finds the machine's devices and hands each to one driver. It follows the system spec (§2 the table of cells, §8.6 configuration space) and the hardware layer's spec (§5e). Shankar chose it on 2026-12-30. What is built is in §11, where it is also said what came out differently from the design above it.

## 1. What there is

- The kernel hands the root task, at boot, each function's page of PCI configuration space but the IOMMUs' own, each range of device registers that is safe to hand out (at most 96), a list of functions with the group of each, and the two controls `IommuControl` and `IrqControl`. A **group** is what the IOMMU cannot tell apart. Without an IOMMU nothing is handed out.
- `IssueDevice` makes the one Device object of a group. A DMA domain is attached to it, and handlers for message interrupts are made below it. When the Device is revoked its handlers go and the group reaches no memory.
- The root task's tour tries these calls on one group that nobody drives. No cell uses a device yet, and none can be given one.

## 2. Who holds what

| | holds | never holds |
|---|---|---|
| **root task** | the originals of all of it, in one CNode, the *device box* | |
| **supervisor** | one right at the root task's endpoint: *give the box to cell n* | anything that is in the box |
| **device manager** | the box: both controls, configuration space, all registers | memory of others, time to give |
| **driver** | for its own group only: the pages of its registers, its interrupt handlers, a way to ask | configuration space, a control, the Device, a domain |

- The device manager is trusted for what the IOMMU gives: who holds `IommuControl` decides what a device reaches. It is small for that reason, parses nothing but configuration space (bytes a device wrote, so each length and each link is bounded), and has no clients but drivers and the supervisor. Its limits are fixed: 256 functions, 48 capabilities in a function's chain (four bytes each) and 480 in the extended one (eight bytes each), which is as many as fit without one lying in another. A machine with more functions, or a function whose chain is longer, points outside its page or runs in a circle, is refused and said, never cut short: of the machine nothing is handed out, of the function's group nothing.
- **How the box gets there without passing the supervisor.** At each start of the device manager the supervisor names the cell to the root task. The root task asks the loader, which made the cell, for a way into it, and gets one only if the cell is made of the device manager's file, by its hash, and does not run yet; then it places the copy itself (§11). Another file is refused, whatever the supervisor says of it. Three conditions (review): the hash is of what the loader mapped and sealed for that instance, not of a file it was shown; the instance is named by its number with its start in it, and one that is no longer that is refused, so the box never goes to whoever has the cell now; and the root task is the parent of every copy. It revokes the last one before it gives the next, and at the supervisor's word when the manager ends, before any driver's memory goes back (§5), and needs neither of the two for that. So a supervisor that has been taken over can start and stop the manager and lie to it about who claims what, but holds no `IommuControl` at any time.
- **Neither of the two has both:** the device manager holds Devices and no pages of cells, the memory manager holds domains and no Device. A check of the plan and of the start record says so.
- It is an ordinary entry of the plan, a passive server, and may stop. The box is untouched by that. Its copies are revoked, with them every Device and handler, so its drivers lose their devices, stop at the next touch and are started again. That is coarse, and right for a first version.
- **One driver for each group, never two**, since the IOMMU cannot keep two of a group apart.

## 3. How a driver comes to its device

1. An entry of the plan may name a **device**: vendor and device number, and which one if there are several. (By class: not yet.) The plan's own check refuses two entries that could match the same one.
2. The supervisor gives such an instance a way to the device manager, badged with its number (`InstanceBadge`) and the right to claim, and tells the manager which description belongs to that number. A driver cannot ask for anything else: it does not name a device, it asks for *its* device.
3. `Claim` answers with what the device is and how many register pages and interrupts there are. `Registers(n)` hands over one page, mapped without cache. `Interrupt(n)` hands over a handler, which the driver binds to its notification. A number not found is `Refused`; a device not there is `Absent`, and the supervisor does not start that entry again.
4. `Config(offset)` reads one word of the function's configuration space. **There is no call to write it.** What has to be written (decoding on, message interrupts set up, bus mastering) the manager does itself. So the list of refused writes in the system spec's §8.6 is not needed in this version.

Bus mastering is off until the group has its domain, and message interrupts are set up by the manager, for the handlers it made.

**Interrupts a driver could make up (C-DV-1, review).** A device can be told to write any interrupt message. What stops it is the kernel: with an IOMMU every group's messages are looked up in that group's own table from the boot on, an empty entry refuses, and no entry passes a message as it was sent (hardware layer's spec §5e). Without an IOMMU no device is handed out at all. So the worst a driver can do is ring its own group's handlers. On top of that, a page that holds the device's MSI-X table or its pending bits is not handed to the driver. A device that keeps registers its driver needs in the same page is refused in this version.

**No translations kept in devices.** The IOMMU's entries never allow a device to ask for translations (ATS), so a detach has nothing to call back from a device. The manager leaves that capability off in the function as well.

## 4. Transfers

**Built otherwise: §14.** The driver maps its own frames, and the memory manager is not changed.

A driver never holds a domain. The memory manager owns all data memory, a cell holds no frames, and a page a device can write must not be given to another cell while it can. So:

1. The driver asks the memory manager for pages *for its device*. The memory manager maps them for the driver and into the domain, at the same address, and marks them.
2. For that the device manager hands it the domain with the driver's number, once for each claim. The memory manager can map its own pages there and nothing else, as it holds no Device.
3. Pages come back only after `Unmap` from the domain has been answered, which the kernel already makes sure of. If the driver has ended, the group is detached first.

This is the one change to a finished cell. It comes after a driver without transfers works.

## 5. When a driver ends, and before one begins

**What guards memory is the detach, and nothing else:** the Device is revoked, and the kernel answers when the IOMMU has let go of the group. Bus mastering and the reset are not guards. They bring the device to rest, and matter for the next driver.

When an instance ends, for whatever reason, by the supervisor's step for that:

1. `Leave(number)` to the device manager: Device revoked, waited for; register pages and handlers revoked; bus mastering off.
2. Then the memory manager's `End`. From here on the pages may be anybody's.
3. The reset, if the function has one, with the 100 ms that PCI asks for as a time in the manager's row. Nobody waits for it but the next claim of this device.

If the manager does not answer, the supervisor stops it. The copies of the box are revoked with it, so every group is detached, and only when that is answered does step 2 go on.

**A new manager trusts nothing it finds.** One that was stopped leaves devices with bus mastering on and their queues still programmed. They reach nothing while detached, but a new domain would let an old transfer into the new driver's pages. So at each of its starts, before the first attach, the manager turns bus mastering off and resets each function it will hand out. The same holds for every later attach: **no group is attached unless its functions were quieted since they last had a driver.** A function without a reset cannot be shown to be quiet: turning bus mastering on again may let the old queues run. It is not handed out a second time before the machine restarts, unless its driver's entry in the plan says that the device has a stop of its own, and that step is run with bus mastering off. And it goes only to the same entry of the plan again, never to another: what is left on the device (its own memory, keys, the state of its firmware) stays with whom it belonged to.

A driver that failed too often is given up as any cell is; its device stays detached and off.

## 6. Which drivers

| | what it needs | |
|---|---|---|
| **edu**, a test device of the emulator | registers, one interrupt, transfers | **first**, in the trial's plan only: every promise of §2 to §5 can be broken on purpose with it |
| **virtio block** | the same, and queues | **the first real one.** Vaahana has it on PCI, also on the software machine, and the store needs a disk next |
| serial port | I/O ports: `IoPorts`, on `main` since 2026-12-30 (kernel spec §7.4), narrowed to the port's eight by its badge | after the disk, or before it if somebody has to see the log's lines. Not a PCI device, so no claim: the plan's entry names the ports. A test kernel keeps the first port for itself, so the driver takes the second there |
| keyboard, screen, network | more of the same | later |

The log's note (§1) had a serial port as the first driver. The disk goes first because the store waits for it and because it tries what this note is about; a serial port has neither transfers nor a group.

## 7. What is asked of the kernel

1. Nothing that steps 1 to 4 wait for.
2. For the serial driver: an object for a range of I/O ports. **Given** (§6). The root task holds the one for all ports, and puts it in no box: only a narrowed copy leaves it.
3. A test with a planted fault, that a message does not pass where a table is missing: there is one (`--smoke-open`, C-H5-21, hardware layer's spec §5e), in every run of `scripts/columen-smoke.sh`. It is for AMD's unit only; for Intel's there is nothing yet.
4. For faults and storms: **built, on the kernel's branch** and not on `main` before a run on a processor. `IssueHandler` with the index `cap::REFUSED` for a group's Device gives a handler that is signalled when the IOMMU refused the group something; `refusals()` says how many since the last question, and the last one's function, direction and address. The manager holds it, not the driver, and ends a driver whose device goes on doing that. What an old driver's device still does is told of under the next one, so the manager asks once after the reset and before the attach, and counts from there.

## 8. How it is checked

- **Host.** The parser of configuration space over random bytes and over chains that run in a circle. The rows against a plain model: any order of claims, leaves and failures leaves each group with one driver at most, bus mastering off whenever there is no domain, and nothing handed out after `Leave`.
- **Boot, with edu.** A driver reads its device's number and has an answer computed by it. It hears its interrupt. Its transfer arrives, and one to an address outside its pages does not. A driver that stops in the middle of a transfer is started again and works, and the page it had is not written afterwards. The manager is stopped in the middle of a transfer, and the pages of the driver after that are never written by the old one. A second claimer is refused. The manager is stopped, and both come back.
- Each with a planted fault that fails exactly that check. Among them: a group attached at the start before bus mastering was off, the MSI-X page handed out, a device without a reset given to another entry, the box given to a cell with another file. That no group is attached without interrupt remapping is the kernel's to test: no cell can bring it about.

## 9. Steps

1. The box in the root task with the call that gives it, the manager with enumeration, `Claim` and `Config`.
2. `Registers`, `Leave` and the reset; the edu driver without interrupts. From the review of step 1:
   - An entry of the plan may name a **place on the bus** for a device that is always at the same one, and the disk does. Vendor, device and position alone are the device's own claim: one with the disk's numbers and an earlier place would get the disk's driver (C-DM-2).
   - At every start the manager turns bus mastering off and resets each function, before any group has a domain. With a planted fault for it.
   - Every page that the MSI-X table or its waiting bits touch is withheld, both sized by the number of interrupts (up to 32 KiB, and 8 bytes for each 64). One that ends outside its range makes the function's interrupts unusable.
   - A capability is only written if all of it lies below 0x100, and what was read of a function at boot is read and checked again before each write.
3. `Interrupt`.
4. Transfers (§14: without the memory manager).
5. virtio block, with a note of its own: [columen-disk.md](columen-disk.md).

## 10. The review (2026-12-29)

Read at 77ff6a8e3. What came of it is in the text above:

- What guards memory is the detach, not bus mastering or the reset; a new manager could have let an old transfer into a new driver's pages (§5).
- C-DV-1, interrupts that a driver makes up: the kernel's interrupt tables stop them already; the page of the MSI-X table is withheld on top (§3).
- The supervisor never holds the box (§2). It was to copy it in the first form.
- A domain without its Device is little enough for the memory manager, and the split is checked (§2).
- A device without a reset goes to one entry of the plan only (§5). Limits for the enumeration, and more planted faults (§2, §8).

The root task's call and the loader's answer about a file's hash are new for both, and belong to step 1.

## 11. Step 1 as built (2026-12-30)

`columen/cells/devices` is the manager, `root/src/devices.rs` the box, `supervisor/src/devices.rs` what the supervisor says to both. The manager is in the trial's plan only; the system's plan gets it with the disk driver, since before that nobody would ask it.

**The box** is a CNode of the root task's with 128 slots. Slot 1 has two sealed pages that say what is in the others: the functions with their groups, the pieces of configuration space, the ranges of registers. Then come `IommuControl`, `IrqControl` and at most 96 ranges, each a copy that the root task can revoke. Ranges that belong to no function (`Identity::Platform`) stay outside. The manager's capability to the box only lets it use what is inside: it can put nothing in, take nothing out and revoke nothing. The pages are read strictly: one entry that is none, and nothing of the machine is handed out, since a function left out in silence could be the one that makes its group unfit.

**Giving it.** The loader does not touch the box. It has a call for the root task alone, `OPEN`: named are the asker, the cell, the number of its account (which no two instances share), what is to come, and the hash. The answer is the slot, which the start record names, and a capability to write to the cell's CNode. It is refused unless that very cell has all of that very file and does not run yet. The hash is the one the loader made of the copy that the cell is built from. The root task puts the box in, and deletes that way at once. So the root task is the parent of the copy, as the review asks. The hash is built into the root task; one built without it gives the box to nobody.

**Taking it back.** The capabilities to the box are revoked first, so that nothing new is made, then what hangs below each thing in it. The supervisor asks for it as the first step of the manager's end; the root task does it by itself before it gives the box to the next, and before it starts another supervisor.

**The supervisor** says `EXPECT` to the manager before it begins a driver, and `LEAVE` as the first step of that driver's end, before the loader ends the cell. A driver waits for as long as the manager is on its way, or stopped by somebody who may start it again. If the manager was given up, so is the driver. When the manager stops, each driver is ended with it and started again; that is no failure of theirs. A manager that does not answer within a second is ended, which takes the box back. A device that is not there leaves the entry down, with a reason of its own (`Absent`), and is looked for again when somebody starts it.

**Found on the way: a call to a cell that waits for its own answer.** The supervisor used to give an answer together with its next receive, and did a step in between. With the manager there, that step can be a call to the very cell whose `READY` it had just heard. That one waited for its answer, and the supervisor for that one's, until the second was over. Now each answer is given before the next step. In the first two boots this happened once each.

**What the manager maps.** A frame for each bus that has a function in it, for reading. They are at `0x7000_0000` and up, in its own address space, which the supervisor has the loader give it (`Given::Space`; refused for a cell with a way to its account, whose space is the memory manager's).

**No processor and no machine by name** (Shankar, 2026-12-30). Cells use `columen_rt::arch::own`, which is the module of the processor they are built for; only that module is to be written for another one. A device is described by an enum whose one form is a function of the PCI, and the message says which form it is, so that devices on no bus can be added without a change to what is there. What the manager has of the machine it has from the kernel's tables, never from the firmware's. How a machine that can't be asked what it has is described, is in [forma.md](forma.md): Atrium's own description, made when the system is built, and no device tree read by a system that runs.

**Checked.** On the host: the manager over made-up machines (a group is one instance's or nobody's; what is not a function is not there), the box over the small kernel with a failure at each of its calls, the supervisor with a played manager that fails, is silent or stops at any time. On a boot, five checks with the test device of the software machine: a driver reads the vendor and device number of its own device; so does its next instance; a device that is not there is said to be absent; when the first driver is stopped for good, the next that wants the device has it; and when the manager stops, its drivers start again with the new one. 41 planted faults, 40 found. The last one (the plan forgets that the box and the space take two slots) changes nothing today: the most that a manager can be given is 13 things, and the smallest CNode has room for 14.

**The review** (2026-12-30): nothing High; the box and taking it back are sound. C-DM-1 (Low) is done: on a machine with more devices than there is room for (256 functions, 96 ranges) nothing but the pages goes into the box. The pages say so, the manager writes an error to the log, and every device is one that is not there. The numbers a device says of itself are a claim (C-DM-2, Medium); that and three more points are in step 2 of §9.

**Not there yet:** a system plan with a manager; a boot check that a cell of another file does not get the box (the host tests have it, with another hash and with none).

## 12. Step 2 as built: registers, quiet devices, and taking them back (2026-12-30)

`devices/src/pci.rs` reads configuration space, `writes.rs` is the only file that writes there, `cut.rs` cuts ranges into pieces, and `lib.rs` decides.

**Registers come in pieces, each a frame of its own.** A frame may be any power of two from 4 KiB to 2 MiB. Each range of a function is cut into the largest such frames that hold no page of the MSI-X table or its waiting bits. A range without either is one frame if it is no larger than 2 MiB. They are made out of the range in order, so what lies between is made too, and kept from everybody. At most 32 pieces for a function and 256 in all; a function that needs more is nobody's. `Registers(n)` gives a driver its n-th piece: which range it is of, from where, how large, and a copy of the frame for reading and writing, without the owner's right. The frames are in a CNode that the manager makes for them: it was given none, and only through one can it take back what it has handed out. The driver maps it in its own address space, which the supervisor has the loader give to each driver without an account (`Given::Space`). A driver with an account comes with step 4, where the memory manager maps what a driver shows it. A range that is less than a page has no piece (C-DM-3; the kernel hands out whole pages, none over another's).

**What is written to configuration space** is this and no more, each write with everything off and read back:

| when | what | why |
|---|---|---|
| when a manager starts, to every function but bridges | bus mastering off, the rest of the command as it was | whatever the last manager left reaches no memory; a second lock beside the IOMMU, which refuses all of them from the boot on |
| at `Expect` | the command off, then the reset, if it has one | its queues and registers are as at the beginning |
| 100 ms later at the soonest | the six base addresses as they were, the ROM's off; then the command: answers at its registers | a reset forgets them |
| at `Leave` | the command off, then the frames revoked | the driver's mappings are gone; the reset waits for the next `Expect` |

- *Bridges are left alone.* Their bit for bus mastering lets through what is behind them, which step 4 needs.
- *Where the base addresses belong, the kernel says,* by the ranges in the box. What is read from the function says only which kind each one is, in bits that can't be written. At the first manager they must be there already; a later one may find a function that forgot them, since the manager before it ended in the middle of a reset. A base address among memory that is none of the kernel's ranges makes the function nobody's, for then nobody could put it back. Those for I/O ports are left as they are: nothing ever answers there. One that says nought may be none, or one that was given no place, and would answer at the bottom of memory once the function answers at all: it is asked with all ones while the function is off, and if it is there the function is nobody's (C-DM-5). So a device can't move its registers to another's.
- *What a function was at the start, it must be before the reset and after it:* numbers, class, kind of header, interrupts, the place of the reset. If not, it is nobody's from then on.
- *Never bus mastering,* but for messages (§13), and never the bit for I/O ports. The command is written as two bytes, so the status beside it is not touched.
- *Which reset counts:* the function's own, by PCI Express or by Advanced Features. Not the one by its power state, and never the bus's, which takes others with it.
- *Nobody waits in the manager.* Until the function is back the answer to `Expect` is `Later`, and the supervisor asks again. All ones or `0xffff0001` means not yet; after a second that is the end of it. While it is being reset for one entry, nobody else gets it or anything in its group. A new manager waits, a second at most, until every function answers again: one that is away for a reset could not be made out, and would be nobody's for good. How long a second is, the pages in the box say (`hz`); without a clock nothing is handed out.

**A device is whose it was first.** A device with memory of its own keeps what is in it over a reset. The answer to `Expect` says which function it is, and the supervisor, which outlives the manager, keeps that with the entry for good. An entry that is led to another function than before, or to one that another entry had, stays down (`Absent`). After a restart of the supervisor that record is empty; then only the plan speaks for it, which is fixed and leads to the same function unless one has vanished from the machine. That is what is left of this point.

**A function without a reset.** Its base addresses are written and its ROM turned off all the same. After its first driver nobody can say what it still does. It goes out a second time only to the entry that had it, and only if the plan says that its driver begins by stopping it (`stops`). Whether it had a driver before, a new manager can't know. So the box has one more slot, with a second capability to its pages, until the root task takes the box back for the first time. A manager that can't map it counts every function as used.

**By place** (C-DM-2). `Description::PciAt` is a function by segment, bus, device and function, if it also has the numbers. Where the machine's own disk is, is known only for a machine that is built for it; for others something has to look for it at the start, which is for the disk's note.

**The first in the plan is the first.** Two entries with the same numbers may lead to one device, by its numbers and by its place, or when one of two devices is gone. Which of them has it must not depend on which is quicker. So a driver is told to the manager only when every entry before it with the same numbers has had its answer once, or is down. A plan in which that and the names lead round in a circle is not built. (Found on a boot after the design: the supervisor was busy for longer than the second for which the manager keeps a device for whoever asked, and after its restart another entry was given the device.)

**Two entries that lead to one group** the plan can't see. The second is answered `Absent`, which is no failure of the manager's. In step 1 the manager refused it, and the supervisor would have ended it for that, again and again.

**Changed from the design:** the reset comes when somebody wants the device and not when a manager starts or a driver leaves, so nothing has to wait for it at either; the base addresses are worked out from the kernel's ranges and not only read; bridges keep their bit; the record of who had what is the supervisor's.

**What it costs in trust.** The manager is the only cell that can write to configuration space. The runtime has two more `unsafe` lines, a register written with four bytes and with two.

**Found by the tests on the way.** Two faults of the design, both after a manager that ends in the middle of a reset: the next one took the function for a missing one, and then for one whose registers were elsewhere. The model of the machine on the host has time, resets that forget, and new managers at any moment, and showed both within seconds.

## 13. Step 3 as built: interrupts (2026-12-30)

**The call.** `Interrupt(n)`: a driver's n-th interrupt. The answer brings a copy of its `IRQHandler`, with the rights to name a notification and to answer, and no other. The driver binds a notification of its own to it, and waits for that. Asked again for the same one it is given the same handler.

**How many.** As many as the device can send (`Claim` says it), and no more than the driver's entry in the plan allows (`interrupts`), which the supervisor tells the manager with `Expect`, and never more than 16. All of them come to core 0 in this version, which has 192 vectors, some of them the kernel's own. So a plan with more than 128 in all, or 16 for one, is not built (C-DM-4). The kernel has 64 for a group; 16 is what the manager keeps memory for, as a handler takes 576 bytes. A message interrupt without a table comes in powers of two: of an allowance of three the driver has two.

**What the manager makes, and from what.** The `Device` of the group comes from the box's control, at the first `Interrupt`, and each handler when it is asked for: entry `n` of the group's table for the n-th. They are made in a block of memory that belongs to a row for the group. Both are revoked at `Leave`, the block stays: a driver that is started again without end costs the manager nothing. A group is what the kernel says cannot be told apart by the IOMMU, and that takes access control into account: functions below a switch without it are one group.

**Who tells the device.** The manager, as for all that is in configuration space:

| | what is written | when |
|---|---|---|
| message interrupts | off; the address, its upper half where there is one, the number of the first entry (nought); then how many and on | at the first `Interrupt` |
| with a table (MSI-X) | on with everything masked, then each of its entries masked, one by one; then in entry `n` masked, the address, its upper half, `n`, unmasked; then the mask for everything off | the first half at the first `Interrupt`, entry `n` at its own |
| pins | the command's bit that turns the pin off, whenever the command is written | always |
| the command | bus mastering on, since a message is a write to memory | last, at the first `Interrupt` |
| a function without a reset | messages off | when it is brought to rest at `Expect` |

- *The handler is there before the device is told of it.* If there is none to be had the device is told nothing.
- *The address and the word of a message* come from the kernel: the boot information says per group where a device writes, the first number and how many entries there are (`boot::Group`, [columen-lines.md](columen-lines.md)). The root task writes that list into the box's pages (`Contents::group`), for at most 192 groups, and the manager looks each function's up once. Entry `n` is `first + n`. A group that is not in the list sends nothing: a driver that asks is refused before anything is written, and keeps its device. So is what a function can't write: without a table the word has 16 bits, and for some the address 32 (`Interrupts::sendable`).
- *The table is in registers that the driver does not get* (§12). The manager maps those pages itself, uncached as every device's are, at the first interrupt that needs them, and keeps them. That is the only thing the manager touches in a device's registers. It is written and never believed: what is read back is read to make the write arrive.

**Bus mastering is on without a domain.** The group is attached to nothing until step 4, so the IOMMU refuses each of its transfers, and a message is looked up in the group's own table, where only the entries with a handler are on. What a device can do with it is ring its own driver. The rule of §12, never bus mastering, is now: never before the group has its `Device`, and off before that goes.

**`Leave`,** in this order: the command off, read back; the `Device` revoked and deleted, which turns every handler off and is over when the IOMMU has answered; the block revoked; the frames revoked, as before. If one of these can't be done the answer is `Refused`, and the supervisor ends the manager, which takes the box and with it the `Device`.

**A storm** is the kernel's to stop (an entry that is not answered is turned off after a fixed number, hardware layer's spec H5-16) and the driver's to answer. The manager does nothing about it.

**A notification is a hint:** an interrupt of the driver before may arrive late at a new one. A driver looks at its device each time, and the trial's driver does.

**Trust.** Nothing new is `unsafe`: the table is written through `Mapped`, as registers are.

**Checks.** On the host the model of the machine has both capabilities and the table, full of somebody's leftovers, and works out which entries of the group's table each function could ring at any moment: only those with a handler that its driver asked for, never with the pin on, never with bus mastering and no `Device`. It refuses a word written in the wrong order: an entry that is not masked, an address while messages are on, an entry unmasked before its handler is there. On a boot the driver of the test device has it interrupt twice, hears both, finds the device's own word for why, answers, and is refused one more than there are.

**Not there yet:** what the IOMMU refused (kernel spec §7.5) is of use once a device has transfers that are allowed, so it comes with step 4. More cores for interrupts come when a plan needs more than one core's.

**The review** (2026-12-30, 073e1bf3d and 917c51cb9): nothing High. C-DM-5 (Medium, in §12), C-DM-6 (every entry of a table is masked, not only those that are used) and C-DM-7 (a message's word has two bytes, more is refused) are done.

## 14. Step 4 as built: transfers (2026-12-30)

**Changed from §4: the driver holds its domain, and the memory manager stays as it is.** §4 had the memory manager map pages for devices, since a cell held no frames and a page that a device can write must not be given to another cell. Both have another answer now:

- *A cell has frames.* Whoever has `memory` in the plan gets a chunk of 2 MiB of its account's, as untyped memory, and makes what it likes from it. The kernel zeroes what is made.
- *A page cannot be given to another cell while a device can write it.* The chunk goes back by a revoke, and the kernel answers that only when the IOMMU has forgotten each mapping (kernel spec §5.5). That holds for every frame, whoever mapped it. And `Leave` comes before the memory manager's `End` (§5).

So what a domain in the hands of the driver allows is to let its own device reach frames that the driver holds itself, with the rights that it has: the kernel takes a mapping for writing only from a capability that may write, and refuses sealed and executable frames and those of device registers. The driver has no `Device`, so it can attach and detach nothing. The memory manager is in the critical set, and one that does not learn of devices is better than one that does.

**The call.** `Transfers()`: the driver's domain, with the rights to read and to write, not the owner's. At the first such call the manager makes it in the group's block (§13), then the handler for refusals (below), attaches the group's `Device`, and turns bus mastering on, in this order. Asked again it gives the same one, and a call that failed half way goes on where it stopped. The plan says who may (`transfers`, only for an entry that drives a device and has memory), so a driver that needs none has none.

**Before it asks, the driver has stopped its device.** After a reset there is nothing to stop. For a device without one (`stops`, §5) this is where its own stop belongs: before `Transfers` and before the first `Interrupt`, which turns bus mastering on too.

**`Reach`** (`columen_devices::reach`) is what the driver does with it:

- It makes a CNode of its own from its chunk, since a mapping is recorded in the capability it was made with, so that a frame that is mapped twice needs two, and copying one takes a CNode capability.
- `buffer(bits, access)` makes a frame, maps it for the driver and in the domain, and says both places. It maps only frames that it made itself. Letting a device reach what the driver shares with a client is a call of its own, on purpose: `Reach::shared` ([columen-shared-memory.md](columen-shared-memory.md) §5).
- What the device calls it starts at 1 MiB and counts up to 3 GiB, for devices that can say no more. A place is never used twice: at the end the answer is `NoMemory`, not the beginning again.
- A frame can be mapped for the device to read only, and `hide` takes one out of the domain; it is answered when the IOMMU has forgotten it.

**Order between the two.** Before a driver tells the device that there is something to do, and between looking at what the device wrote last and reading the rest, it calls `arch::own::order()`: on x86 a full fence, on another processor the barrier that devices take part in. What is in a buffer is read once, copied, and checked after that, since a device may write it at any time.

**What the IOMMU refused** (kernel spec §7.5). The kernel notes refused accesses only while the group has a handler of index 64, with a notification. The manager makes both; nobody waits on that notification. `Strays()` answers how many there were since the last question, the last address, and whether it was a write, whether some were lost, and whether the unit is silent. It acknowledges the handler, which says no more after three that nobody did, so the count is *at least* so many. **Nobody is told at once:** the manager runs on its callers' time and cannot wait for a notification. A driver that wants to know soon asks from time to time; else the only record is the one at `Leave`, whose answer has the count and the address, and which the supervisor keeps as an event of the instance (`Strayed`). A refused access has done no harm, and nobody is ended for one.

**`Leave`** is as in §13. The command off first; the question; then the `Device` goes, which detaches the group and is answered when the IOMMU has let go; then the block, and with it the domain and every copy of it. The driver's tables and frames are still there, mapped in nothing, until the memory manager takes the chunk.

**What it costs in trust.** The manager can now give a device the reach of memory, but only through a domain in which only the driver has mapped anything. No new `unsafe`.

**Checks.** *Host:* the model has the domain, what a group was refused, and what is on: a domain is only a holder's whose entry has the plan's word; never bus mastering for a driver that asked for neither; nothing left after `Leave`; the end in the order above. *On a boot* the driver of the test device lets it copy a buffer into its own memory and back to another, and finds there what it wrote and nought beyond; then the device tries a write where it may only read, a write and a read where nothing is, and a write to a buffer that was hidden: nothing changes, and `Strays` names each. Every driver finds its new buffers nought, while the device of the one before was made to write to its memory for as long as that lived. The last access of each driver goes where it may not and is told to nobody, and the supervisor's events have it.

**The review** (2026-12-30, e78eff7ba): nothing High. C-DM-8 (Low): a failed `Attach` left a group without a domain until its driver's end, since the notification can be named to a handler only once. What was done before counts as done now. What a group has is a module of its own (`groups.rs`), so that the host tests run it, and `Reach` too, over the small kernel: they make each single call of the kernel fail once, and see that the next try has all of it, that nothing is left at the end, and that a device never reaches what its driver was not given. An acknowledgement that fails shows in the answer as *may have lost some*.

**Since then:** memory that two cells share, which outlives both of them, so that no device loses a page in the middle of a request: [columen-shared-memory.md](columen-shared-memory.md).

## 15. Drivers that come later: what is missing

Shankar asked on 2026-12-30 what there is in place of kernel modules and drivers from others. A driver is a cell like any other, so nothing is loaded into the kernel. The plan and the loader's list of hashes are fixed when the system is built, though, so three things are missing, and a fourth for firmware. None is designed yet, and the order is Shankar's to say; the first needs the file store, since a driver's files have to be somewhere.

1. **A driver for a running system.** It would come as a signed package that says which devices it is for, and be started when one is there. The check of signatures is designed and not built; which driver a device goes to is not designed. What holds today has to hold then too: no two entries match one device, and what a device says of itself is only its claim, so that a disk the system relies on is known by its place on the bus (C-DM-2).
2. **Devices that come and go** while it runs. A driver of a bus, as for USB, has to hand each device on to that device's own driver.
3. **An interface that is promised to stay** for authors outside. The kit for drivers is designed ([atrium-microkernel-drivers.md](atrium-microkernel-drivers.md) §9), the promise is not made.
4. **Firmware of devices** (asked by Shankar the same day; what follows is a proposal, not decided). What a device loads at each start comes out of its driver's own package and needs no right. What stays in the device would go through an update service: it checks the signature, that the file is for exactly this device and not older than what is there, and asks the person. It alone would have the right, in its badge at the driver's endpoint, to have firmware installed. The limit of this: a driver that somebody has taken over can send its device that command itself, over the registers it works with, and the kernel can't tell. A cell of its own for the control registers would help only where a device has them in other pages than those for its data. The board's firmware and the processor's microcode are the kernel thread's.
