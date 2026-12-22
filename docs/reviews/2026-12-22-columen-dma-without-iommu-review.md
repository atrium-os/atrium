# Review: DMA devices with no IOMMU, against Columen's DMA rules

2026-12-22, by the Columen design thread, of
[2026-12-22-columen-dma-without-iommu.md](2026-12-22-columen-dma-without-iommu.md)
(the proposal from the phones-and-tablets study). Shankar's word, 2026-12-22: "yes, we
should then support this for columen". Nothing here is built, modelled or measured.
What this review changes in the specs is listed in §5.

## 1. Verdict

The classes (A no DMA, B behind an IOMMU, C fixed-function with no IOMMU, D
self-directed with no IOMMU) and the three tiers are taken as proposed. Class D with
no firewall stays unsupported. The proposal is right that most of the work is above
the kernel. It is wrong in one place that matters: it says tier 3 may need nothing
from the kernel. It needs one small thing (finding N-1), without which an untrusted
driver breaks two kernel promises while the guard does its job correctly.

## 2. Findings

| # | rank | finding | what the specs now say |
|---|---|---|---|
| N-1 | **High** (for the design as proposed) | **A window frame can be sealed and made executable.** The driver holds the window frames as ordinary frames. It seals one, has the verifier endorse it (the hash is right at that moment), maps it executable, then asks the guard to queue a read from the storage card into that same frame. The guard's check passes, since the frame is in the window. The bytes of a sealed, executable frame change. "Sealed bytes never change" and "only verified code runs" are both gone, and nobody trusted made a mistake. The same holds for a frame the driver seals and gives to another cell as a sealed object. | Window memory is a third kind of untyped memory, **exposed** (kernel spec §7.2a): marked by the kernel at boot only, inherited, `Retype` makes frames and nothing else from it, and its frames are never sealed, never executable, never mapped into a DMA domain (`WrongKind`), as device frames. Unlike device frames they are cached and are zeroed at `Retype`. |
| N-2 | **High** (same) | **The window's life must not depend on the device manager counting right.** With an IOMMU a wrong device manager cannot hurt the kernel: `Unmap` waits for the invalidation and the kernel holds the frame until then. Rule 3 of the proposal (give the window back only after a confirmed reset) puts that in a cell. A late write then lands in whatever the memory became, a CNode or a page table included. | Exposed memory never becomes anything else. It is set aside per device function at boot for as long as the machine is up, and since `Retype` makes only frames from it, no kernel object can ever sit where a device may still write. A lifecycle mistake above the kernel then costs that device's own clients their data and nothing else. This answers question 2 without a "reset confirmed" call. |
| N-3 | Medium | **"Pointer registers" is too narrow.** The guard must own every register that decides where *or how much* the device writes, and the path that starts a transfer. SDHCI as the example: in SDMA mode the length is block size times block count, registers the proposal leaves with the driver, so the device runs past the end of the window; the DMA-select bits choose that mode; a software reset puts the ADMA address register back to 0, and a transfer started then reads descriptors from physical address 0. | The audit per controller family lists four things: registers that hold an address, registers that hold a length or count, registers that choose the DMA mode, and the register that starts a transfer. The guard owns all four. The driver's requests already go through the guard, so this costs no extra crossing. |
| N-4 | Medium | **For xHCI the guard is most of the data path.** Every transfer request block carries a buffer pointer; the device context array, the command ring, every transfer ring and the event ring table are all pointers the controller follows, and the event ring's dequeue pointer is written at every interrupt. A guard for xHCI builds every ring entry. It is not small, and USB is what a phone's modem sits behind. | Said plainly in the system spec's trusted-base row: the guard for a USB host controller is counted at the size of the controller driver's transfer path, not at a "small guard". SDHCI stays the first guard. Whether xHCI's guard is acceptable is decided when its size is known. |
| N-5 | Medium | **What tier 3 weakens is the kernel's own integrity, not only isolation between cells.** A guard bug, a controller bug or a bus master the boot loader left running writes kernel memory. Every proof and every model result about the kernel assumes no hardware writes memory behind it. | New hardware assumption in the kernel spec §10 and in `columen/TRUSTED.md` when built: on a machine below tier 1, "no bus master writes outside its window" rests on each guard, each controller's documentation and the boot chain. The tier is in the boot record (the proposal's rule 1, kept). |
| N-6 | Medium | **The boot check cannot be kept on a device-tree machine.** On x86-64 the kernel walks configuration space and refuses to start if a function has no IOMMU before it (C-H1-2). A device tree is a list somebody wrote: a master it leaves out is invisible. | On such a machine the platform description is trusted and measured, and the trusted-base table says so. The kernel still refuses to start when a described bus master has neither an IOMMU, nor a firewall entry, nor an exposed window with a class C mark. |
| N-7 | Low | **Class C rests on a vendor's word** that the controller runs no code. Some xHCI controllers load firmware (Renesas's discrete parts do). | The class is recorded per exact part, with the source of the claim, in the platform description. A controller that loads firmware is class D. |
| N-8 | Low | **GPUs behind their own page tables** (the proposal's §2 note) are neither accepted nor refused here. A GPU runs programs clients supply; what stands between them and memory is the GPU's own MMU and a guard that writes its tables. That is a different argument from "fixed function" and needs its own note. | Left open, named in §7.2a. |
| N-9 | Low | **Interrupts.** With no IOMMU there is no interrupt remapping. Wired interrupts cannot be forged. A device that can write memory can write a message-interrupt frame's register and raise any message interrupt; the window (tiers 2 and 3) is what stops it, so the frame's address must be outside every window, which holds since windows are ordinary memory. | One sentence in §7.2a. |
| N-10 | Low | The NXP and TI firewall claims are unchecked, as the proposal says. Not checked here either: the manuals are not reachable from this session. | Stays open in the proposal. |

## 3. Answers to the proposal's five questions

1. **Tier 2: kernel object or root task?** Neither a second `DMADomain` backend nor
   the root task. The kernel's boot code programs the firewall once, from the
   platform description, so that each master reaches its exposed window and nothing
   else, locks it where the hardware can, and keeps the firewall's registers back
   from every device untyped object, as it keeps the IOMMU's (C15-1). A `DMADomain`
   exists to make `Map` and `Unmap` safe while the device runs; a fixed window has
   neither. The root task is refused for the reason the IOMMU's registers are: what
   can switch off the rule must not be in a cell's reach.
2. **Does tier 3 need the kernel?** Yes: the exposed mark (N-1, N-2). Not a
   "retype refused until reset is confirmed" call: exposed memory is never retyped
   into anything but frames, so there is nothing to confirm to the kernel.
3. **Hot registers on a guard's page.** Decided per family by measurement against
   the driver gates (drivers spec §11). A family that misses them is refused, not
   run without the guard.
4. **Two cells or one?** Two. Columen's boundary is the address space. A driver
   ported from FreeBSD parses what a hostile device sends; safe Rust does not make a
   compromised driver honest, and a library in the same address space protects
   nothing from it.
5. **Restart of the driver cell with transfers in flight.** The guard outlives the
   driver. When the driver cell ends, the device manager tells the guard; the guard
   stops the controller and waits, bounded, for the reset to read back. Then the
   window's frames are revoked (which unmaps them and waits for the cores) and made
   again, which zeroes them, for the next driver. If the reset cannot be confirmed
   the device function is retired until the next boot; its window stays where it is.
   The guard's own descriptor memory is exposed memory of the same device, so a
   guard that dies leaves descriptors only where that device's next guard will be.

## 4. Decisions

| | decision | state |
|---|---|---|
| DN-1 → **MK-D14** | DMA devices with no IOMMU are supported as a stated, weaker tier (classes A to D; tiers 2 and 3) | accepted in principle by Shankar 2026-12-22; the detail is this review's and provisional |
| DN-2 | class D with no firewall stays unsupported | proposed, part of MK-D14 as written |
| DN-3 | fixed windows with copying; no zero-copy below tier 1 | proposed; N-1 and N-2 are why |
| DN-4 | the tier is in the boot record and measured, and policy may act on it | proposed |
| DN-5 | not in version 1; built after H5 and only when Columen reaches arm64 hardware | proposed |

## 5. What changed in the specs

- Kernel spec: §7.2 (the rule now names the exception), new §7.2a, §10 (the
  assumption), §15.2, §18 (MK-D14).
- System spec: the device manager's row, a new cell row for the DMA guard, a row in
  §10 "What is actually trusted".
- Drivers spec §9: a driver for a class C device never holds the registers of N-3.
- `columen-hal.md` §10: step H6, after H5, not scheduled.
- Not changed: the model and `columen-core`. The exposed mark is a second mark
  beside the device mark, with the same refusals; it goes into the model first, with
  the exhaustive worlds, when this is built.

## 6. The standing reviewer on §7.2a (2026-12-22)

No High, three Mediums, all taken into §7.2a the same day: **N-R1** the kernel must
never act on data a device can change between two reads, so an exposed frame is
refused as an IPC buffer and the other places the kernel reads a frame are audited;
**N-R2** "zeroed at `Retype`" promises nothing while a device can still write, so a
range is bound to one device function for the machine's life and reissued only after
the guard has stopped the device; **N-R3** a window must not overlap an interrupt
controller's message register or any owned device memory. Also: resume must program
a firewall again before any device leaves reset; where a master's address width is
below the machine's memory, kernel memory is placed above it; cached mappings are
for coherent masters only.
