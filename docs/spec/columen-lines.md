# Columen: wired interrupts (lines)

Design, 2026-12-31, for the kernel's first machine that has devices with lines of their own (arm64). Step 1 (§7) is built ([columen-core.md](columen-core.md) §4zc); no machine's boot uses it yet. It fills in what the
[kernel spec](atrium-microkernel.md) §3.2 and §7.1 say of lines in two sentences each. Messages (MSI, MSI-X) are as built; what arm64 changes for them is §6.

## 1. What differs from a message

| | Message | Line |
|---|---|---|
| Who raises it | the device writes; the IOMMU's table says which entries are its own | a wire; no device can raise another's |
| How long | an event, over when it has arrived | a level: it stays until the driver has seen to the device |
| Whose number | an entry of the group's table | a number of the machine's controller, the same for all cores |
| Repeats before `Ack` | counted, off at a fixed count | must be none, or the core never leaves the kernel |

## 2. Decisions

- **L-1. A line belongs to one group, and the platform description says so.** The kernel takes the list from the description at boot: per group up to 32 lines, each with the controller's number and
  its kind (level or edge, and which way). The kind is never a caller's to say: a level line set as an edge loses interrupts, and which it is is a fact of the board.
- **L-2. A line that two groups share is given to nobody.** Whoever held it could keep the other's interrupt off for as long as it liked. The boot leaves it out of both lists and says so. PCI's
  four old lines (INTx) are such: they stay off, a PCI function uses messages.
- **A group that has only lines, with no IOMMU before it, is not in Columen proper** (Shankar, 2026-12-31): the kernel cannot tell by itself that a device starts no transfers. Such a group is allowed in test
  images and in the variant for boards without full protection, built in by a feature, and the check looks that no other image has it. A short list of kinds of device in the kernel may come back when a real
  board needs it. In such a build nothing is ever attached to the group: no unit would answer.
- **L-3. No new method and no new object.** `IrqControl.IssueHandler` takes the index in the group's table: 0 to 63 are its messages, 64 is "the IOMMU refused an access", and **96 to 127 are the
  group's lines**, in the order of the description. The count is one. So the caller names "the second line of my device", never a number of the machine's, and another driver's line cannot be named at
  all. An index past the group's lines is `BadArgument`, as on every machine that has none, so x86-64 stays as it is; a line with a handler is `AlreadyBound`. The index has seven bits in a
  handler's word today, so nothing about its layout changes.
- **L-4. One arrival for each `Ack`, for both kinds.** The first arrival switches the line off and signals; `Ack` switches it on again. In the core this is the state "switched off" which a storm of
  messages leads to, entered at the first arrival instead of the fourth, so `Ack`, unbinding and the sweep keep the one rule they have. `Ack` answers "was switched off" for a storm only, so for a line
  it says no. An edge that comes while the line is off is remembered by the controller, once, and arrives after `Ack`: nothing is lost, and a wire that chatters costs one entry for each `Ack`.
- **L-5. The line is off before the controller is told that the interrupt is over.** The other way round the level is still there and the core takes it again at once. This is the one order that must
  be right, and it is the hardware layer's: `irq_set(irq, false)` for a line holds when it returns, and is called before the end of the interrupt is written.
- **L-6. A line goes to the core the handler was made for** and to one of its vectors, which the kernel picks as for a message. The hardware layer keeps the way back, from the controller's number to
  the core and the vector.

## 3. On the GICv3

- Off can mean two things there. **Proposed: the interrupt is left *active*.** The controller is used with the drop of priority and the deactivation apart (`EOImode` 1): the end of the interrupt lets others in,
  and an interrupt that is still active is not given again until it is deactivated. The kernel deactivates everything else at once (timer, other cores', messages), and a line at `Ack`, by the
  distributor's register, since `Ack` may come from any core: `GICD_ICACTIVER`, with the lock held, and not `ICC_DIR_EL1`, which is
  written at a core's own interface and is kept for what that core took itself (C-LN-1). Nothing has to be waited for with the lock held. The cost is one more system register write in every other interrupt.
- The other way is the enable bit (`GICD_ICENABLER`), which holds only when the distributor says so (`RWP`): a wait on a device's register, under the lock, in every interrupt of a line. It is used
  when a handler is unbound, which is rare, and there the wait gets a bound; past it the machine stops, for the next owner's safety rests on it.
- To switch on a line for a new handler: off, not active, and for an edge not pending; then the route (`GICD_IROUTER`), then on. An edge of the earlier owner's time is so not told to the new one. One that
  comes after the pending bit was cleared is told, rightly: the device sent it as it is now, and the line is this group's by the description. A
  level that is still up is, and must be: it is the device's state now.
- Whether the lines used are really off at boot is not trusted: the boot switches all of them off, waits for `RWP` once, with the bound
  that unbinding has, and clears what is active and what is pending (C-LN-2).
- A route never changes under a handler: it stays on the core it was made for. A line comes to another core only by a new handler, which switches it on in the order above, so it is
  not active then.

## 4. Unbinding

As for a message: the handler is unbound, the line is off, and the record holds the handler until every core has answered. A core that had taken the interrupt before finds the vector names nobody and ends it,
and the line is left not active. The IOMMU has nothing to forget for a line: `irq_forget` is not called and the record does not wait for it, but it waits for every core. (This is so because a line goes to the GIC past the IOMMU. A pin of a PC's
I/O APIC goes through the interrupt table of the IOMMU: if x86-64 is ever given lines, unbinding one must ask it to forget and wait, C-LN-10. A record that unbinds a line and a message waits for it already.)

**The wait for the cores is what keeps a late interrupt off the next owner's line (C-LN-7), and must never be narrowed.** A core can have taken the interrupt from the controller and stand at the lock while
another core unbinds the handler and wants to bind the line again. Three things together make that safe:

1. `IssueHandler` answers `Busy` for the whole group while any record names an unbound handler of it (`Kernel::irq_kept`), so the line gets no new owner before the core it went to has answered.
2. That core answers in the entry in which it handles the interrupt: `Kernel::arrive` answers what waits for the core before it returns, and the interrupt is ended (`Enters::handled`) right after it, with the
   lock still held. Nobody else holds the lock between the answer and the end, so no end can come after the line is somebody else's.
3. Which handler a line leads to is decided with the lock held. The hardware layer says the core and vector of the line's last handler (`Lines::taken`); if the line was switched off while the core stood at the
   lock, that vector names nobody, `arrive` says `Unbound`, and the priority is dropped and nothing more: the unbinding has made the line not active already. It is no interrupt that nothing asked for, which
   stops the machine.

`irq_set(irq, false)` comes from two places. In an arrival it is for the very interrupt this core is taking and for no other; from an unbinding it comes in a call, where the core is taking none.

## 5. What the root task sees

The boot information gets, beside each function's group, how many lines the group has and the name the description gives each. The controller's numbers are not told: nobody outside the kernel has a use for them. The
device manager gives a driver its handler from the plan, as for messages.

## 6. Messages on arm64

- **With an ITS and an SMMU** (Columen proper asks for both: the identity an ITS goes by means something only where the SMMU goes by it too; the ITS is the machine's own table for messages) nothing in the core changes: a device's identity and the number it writes (its *event*) are looked up in a table per device, which is what a group's table
  is. The event is the index, 0 to 63.
- **With one GICv2m frame for each group, behind an SMMU** (the ARM thread's proposal, 2026-12-31; fit for Columen proper): the frame does what a table per group does, for a device reaches no frame but its
  own. It holds on these terms: (a) a frame has a page of its own, and the description gives it to one group; a frame two groups share, or one in a page with anything else, is refused at boot. (b) The kernel
  alone maps that page into the domain the group is attached to, and hands out no capability to it. (c) A number outside the frame's own range does nothing. *Open (C-LN-4, Medium):* Arm's text for the frame has not been read for this. Until it is cited here, or if it
  leaves it open, such a frame is accepted only on a board whose manual says that such a write is ignored, and the description names that. Vaahana ignores them, which shows what Vaahana does. (d) The group's table has as many entries as the frame has numbers, fixed at boot, and the limit on unanswered arrivals is held by the distributor's enable bit.
  (e) It holds only where the write goes through the SMMU: with the separation (ACS) up to the root. Functions without it can reach each other's targets past their domain, and the rule that puts them in one
  group is what keeps the frame safe as well (C-LN-5, Medium, held by that rule).
  Such frames are rare on real chips: most have one for all devices, which (a) refuses. So on most boards messages will come by an ITS or not at all.
- **With one frame for all**, as Vaahana's machine has today, or with no SMMU: whoever reaches the frame can raise any of its numbers, so *one driver can raise another's interrupt*. That is for the variant
  for boards without full protection and for tests, never for Columen proper (C-DV-1).
- **The ITS reads its own tables from memory** (devices, collections, commands). Those pages are the kernel's, in no DMA domain and never handed out: whoever writes them writes its own identity. Of the ITS
  only the page of `GITS_TRANSLATER` may be mapped into a domain. That gets a check of its own, with a plant, in the step that builds the ITS (C-LN-3, Medium, open until then).
- **What a driver writes into its device** is not the same everywhere: an address and a first number, one pair for each group. The boot information says them, beside how many entries the group's table has: on
  x86-64 0xfee00000, 0 and 64 for every group; with an ITS the address the kernel mapped its page at, 0 and 64; with a frame that frame's address, its first number and its count. Then a cell needs no code of an
  architecture for it, and `message(n)` in the cells' runtime goes.
  *As built (2026-12-31):* the table `Group` of the boot information, one entry for each group a listed function is in. Besides the address and the first number it says how many table entries and how many lines
  the group has. The count is a power of two and the first number a multiple of it, else the entry is not read: plain MSI puts the entry into the low bits of its number. Whether a function can use the pair is
  looked at by whoever sets it up: MSI has 16 bits for the number and MSI-X 32, and a function without 64-bit messages needs an address below 4 GiB. A group that is not in the table has no messages and no lines.
  On arm64 a group is told of a frame only if that frame meets (a) to (e); one whose device sits on a frame it shares gets no entry and so no messages, never the shared frame's address.
- A driver's DMA domain must hold no mapping of the frame or the ITS register that it can also use as memory; how the message's address is reached through stage 1 of the SMMU is for the driver's own note.

## 7. Steps and tests

1. Core and model: the index range, L-4, a list of lines per group. Lockstep walks with lines beside messages: an arrival while off, `Ack` twice, `Ack` from another core, unbinding while off, the
   same line for a new handler. Planted: the line not switched off at the first arrival; switched on at `Ack` after unbinding; the count of four used for a line.
2. The GIC's part in `columen-hal`, decided with arrays, with the order of §3 written down by a test. Planted: the end before the off; an edge of the earlier owner's told to the new one.
3. A boot case with a device whose level stays up until its register is written: the driver gets exactly as many signals as it acknowledged, plus one, while another thread on that core keeps its time. Then one that
   never acknowledges: one signal, and the core goes on. And one whose `Ack` comes from another core than the one that took the interrupt: the next arrival comes.

Step 1 is the kernel thread's, step 2 the ARM thread's. Of step 1, seven planted faults were tried and seven found; the last of them, `Ack` calling an ordinary arrival a storm, only after the walks compared that answer at all. It needs a device with a line on Vaahana's machine: the serial port (PL011) has one.

## 8. Open

- **Waking the machine from sleep** by a line (`Platform`'s wake sources) comes with suspend.
- **More than 32 lines** for one group: no board we looked at; the description's reader refuses it.
