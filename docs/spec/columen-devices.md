# Columen's device manager, and the first drivers (design, 2026-12-29; nothing built)

The cell that finds the machine's devices and hands each to one driver. It follows the system spec (§2 the table of cells, §8.6 configuration space) and the hardware layer's spec (§5e). It is the option recommended to Shankar on the card of 2026-12-29; this note is written while the card is open, and no code follows before the answer and a review.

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
- **How the box gets there without passing the supervisor.** At each start of the device manager the supervisor names the cell to the root task. The root task asks the loader, which made the cell, whether it runs the device manager's file, by its hash, and has the loader place the copy. Another file is refused, whatever the supervisor says of it. Three conditions (review): the hash is of what the loader mapped and sealed for that instance, not of a file it was shown; the instance is named by its number with its start in it, and one that is no longer that is refused, so the box never goes to whoever has the cell now; and the root task is the parent of every copy. It revokes the last one before it gives the next, and at the supervisor's word when the manager ends, before any driver's memory goes back (§5), and needs neither of the two for that. So a supervisor that has been taken over can start and stop the manager and lie to it about who claims what, but holds no `IommuControl` at any time.
- **Neither of the two has both:** the device manager holds Devices and no pages of cells, the memory manager holds domains and no Device. A check of the plan and of the start record says so.
- It is an ordinary entry of the plan, a passive server, and may stop. The box is untouched by that. Its copies are revoked, with them every Device and handler, so its drivers lose their devices, stop at the next touch and are started again. That is coarse, and right for a first version.
- **One driver for each group, never two**, since the IOMMU cannot keep two of a group apart.

## 3. How a driver comes to its device

1. An entry of the plan may name a **device**: vendor and device number, or a class, and which one if there are several. The plan's own check refuses two entries that could match the same one.
2. The supervisor gives such an instance a way to the device manager, badged with its number (`InstanceBadge`) and the right to claim, and tells the manager which description belongs to that number. A driver cannot ask for anything else: it does not name a device, it asks for *its* device.
3. `Claim` answers with what the device is and how many register pages and interrupts there are. `Registers(n)` hands over one page, mapped without cache. `Interrupt(n)` hands over a handler, which the driver binds to its notification. A number not found is `Refused`; a device not there is `Absent`, and the supervisor does not start that entry again.
4. `Config(offset)` reads one word of the function's configuration space. **There is no call to write it.** What has to be written (decoding on, message interrupts set up, bus mastering) the manager does itself. So the list of refused writes in the system spec's §8.6 is not needed in this version.

Bus mastering is off until the group has its domain, and message interrupts are set up by the manager, for the handlers it made.

**Interrupts a driver could make up (C-DV-1, review).** A device can be told to write any interrupt message. What stops it is the kernel: with an IOMMU every group's messages are looked up in that group's own table from the boot on, an empty entry refuses, and no entry passes a message as it was sent (hardware layer's spec §5e). Without an IOMMU no device is handed out at all. So the worst a driver can do is ring its own group's handlers. On top of that, a page that holds the device's MSI-X table or its pending bits is not handed to the driver. A device that keeps registers its driver needs in the same page is refused in this version.

**No translations kept in devices.** The IOMMU's entries never allow a device to ask for translations (ATS), so a detach has nothing to call back from a device. The manager leaves that capability off in the function as well.

## 4. Transfers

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
2. `Registers`, `Leave` and the reset; the edu driver without interrupts.
3. `Interrupt`.
4. Transfers, with the memory manager's part.
5. virtio block, with a note of its own.

## 10. The review (2026-12-29)

Read at 77ff6a8e3. What came of it is in the text above:

- What guards memory is the detach, not bus mastering or the reset; a new manager could have let an old transfer into a new driver's pages (§5).
- C-DV-1, interrupts that a driver makes up: the kernel's interrupt tables stop them already; the page of the MSI-X table is withheld on top (§3).
- The supervisor never holds the box (§2). It was to copy it in the first form.
- A domain without its Device is little enough for the memory manager, and the split is checked (§2).
- A device without a reset goes to one entry of the plan only (§5). Limits for the enumeration, and more planted faults (§2, §8).

The root task's call and the loader's answer about a file's hash are new for both, and belong to step 1.
