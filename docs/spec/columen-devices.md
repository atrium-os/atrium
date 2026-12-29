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
| **supervisor** | a way to copy the box into the device manager's CNode at each of its starts. It uses nothing in it | |
| **device manager** | the box: both controls, configuration space, all registers | memory of others, time to give |
| **driver** | for its own group only: the pages of its registers, its interrupt handlers, a way to ask | configuration space, a control, the Device, a domain |

- The device manager is trusted for what the IOMMU gives: who holds `IommuControl` decides what a device reaches. It is small for that reason, parses nothing but configuration space (bytes a device wrote, so each length and each link is bounded), and has no clients but drivers and the supervisor.
- It is an ordinary entry of the plan, a passive server, and may stop. The box is untouched by that. Its copies are revoked, with them every Device and handler, so its drivers lose their devices, stop at the next touch and are started again. That is coarse, and right for a first version.
- **One driver for each group, never two**, since the IOMMU cannot keep two of a group apart.

## 3. How a driver comes to its device

1. An entry of the plan may name a **device**: vendor and device number, or a class, and which one if there are several. The plan's own check refuses two entries that could match the same one.
2. The supervisor gives such an instance a way to the device manager, badged with its number (`InstanceBadge`) and the right to claim, and tells the manager which description belongs to that number. A driver cannot ask for anything else: it does not name a device, it asks for *its* device.
3. `Claim` answers with what the device is and how many register pages and interrupts there are. `Registers(n)` hands over one page, mapped without cache. `Interrupt(n)` hands over a handler, which the driver binds to its notification. A number not found is `Refused`; a device not there is `Absent`, and the supervisor does not start that entry again.
4. `Config(offset)` reads one word of the function's configuration space. **There is no call to write it.** What has to be written (decoding on, message interrupts set up, bus mastering) the manager does itself. So the list of refused writes in the system spec's §8.6 is not needed in this version.

Bus mastering is off until the group has its domain, and message interrupts are set up by the manager, for the handlers it made.

## 4. Transfers

A driver never holds a domain. The memory manager owns all data memory, a cell holds no frames, and a page a device can write must not be given to another cell while it can. So:

1. The driver asks the memory manager for pages *for its device*. The memory manager maps them for the driver and into the domain, at the same address, and marks them.
2. For that the device manager hands it the domain with the driver's number, once for each claim. The memory manager can map its own pages there and nothing else, as it holds no Device.
3. Pages come back only after `Unmap` from the domain has been answered, which the kernel already makes sure of. If the driver has ended, the group is detached first.

This is the one change to a finished cell. It comes after a driver without transfers works.

## 5. When a driver ends

For whatever reason, in this order, by the supervisor's step that ends an instance:

1. `Leave(number)` to the device manager: bus mastering off; Device revoked (handlers gone, group detached, and the kernel answers when the IOMMU has); register pages revoked.
2. The device is reset, if it has a function reset. After that the wait that PCI asks for (100 ms) is a time in the row, not a wait in the manager. One without a reset is marked so, and its driver has to be able to start from any state.
3. Only then the memory manager's `End`, so that no page is anybody's while the device can write it.

If the manager does not answer, the supervisor does not go on to step 3: it stops the manager, whose Devices then go with the copies of the box, and then goes on. A driver that failed too often is given up as any cell is; its device stays off.

## 6. Which drivers

| | what it needs | |
|---|---|---|
| **edu**, a test device of the emulator | registers, one interrupt, transfers | **first**, in the trial's plan only: every promise of §2 to §5 can be broken on purpose with it |
| **virtio block** | the same, and queues | **the first real one.** Vaahana has it on PCI, also on the software machine, and the store needs a disk next |
| serial port | I/O ports. The kernel has no object for them, and writes its own log to the first port | after the kernel thread has given a port object. The way out for the log's lines |
| keyboard, screen, network | more of the same | later |

The log's note (§1) had a serial port as the first driver. PC serial ports are I/O ports, and nothing outside the kernel can reach those yet, so the disk goes first.

## 7. What is asked of the kernel

1. Nothing for steps 1 to 4.
2. For the serial driver: an object for a range of I/O ports, and that the kernel lets go of the port it logs to, or a second port.
3. For faults and storms: the IOMMU's log is readable in test kernels only. A notification of the manager's when a group was refused something, and which, would let it end a driver whose device misbehaves. `Ack` already tells a driver of its own storm.

## 8. How it is checked

- **Host.** The parser of configuration space over random bytes and over chains that run in a circle. The rows against a plain model: any order of claims, leaves and failures leaves each group with one driver at most, bus mastering off whenever there is no domain, and nothing handed out after `Leave`.
- **Boot, with edu.** A driver reads its device's number and has an answer computed by it. It hears its interrupt. Its transfer arrives, and one to an address outside its pages does not. A driver that stops in the middle of a transfer is started again and works, and the page it had is not written afterwards. A second claimer is refused. The manager is stopped, and both come back.
- Each with a planted fault that fails exactly that check.

## 9. Steps

1. The box in the root task, the manager with enumeration, `Claim` and `Config`.
2. `Registers`, `Leave` and the reset; the edu driver without interrupts.
3. `Interrupt`.
4. Transfers, with the memory manager's part.
5. virtio block, with a note of its own.

## 10. Questions for the review

1. Is it right that the supervisor can copy the box though it never uses it? The other way is that the root task starts the device manager itself, as it does the three below the supervisor, and starts it again.
2. The memory manager gets domains to map into (§4). Is a domain without its Device little enough to hand to it, and the other way round?
3. Is it enough that a driver whose device has no reset is told so?
