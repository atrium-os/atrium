# Columen: DMA devices with no IOMMU in front of them

Status: **proposal for review**, 2026-12-22. Written by the phones-and-tablets study
thread at Shankar's request ("we should then support this for columen", 2026-12-22).
The Columen thread owns the kernel and system specs; this note proposes changes to
them and changes nothing itself. Nothing here is built or measured.

Specs this touches: [atrium-microkernel.md](../spec/atrium-microkernel.md) §3.2
(DMADomain), §7.2 (DMA), §15.2 (not in version 1);
[atrium-microkernel-system.md](../spec/atrium-microkernel-system.md) (device manager,
trusted-base table); [atrium-microkernel-drivers.md](../spec/atrium-microkernel-drivers.md)
§9 (driver kit).

## 1. Why

Kernel spec §7.2 says: "Devices without an IOMMU in front of them are not supported."
That rule is right for the first target, x86-64 with VT-d or AMD-Vi. It rules out
almost every arm64 phone and tablet chip.

A count of IOMMU bindings in the mainline Linux device trees (read 2026-12-22):

| Chip family | IOMMU coverage |
|---|---|
| Qualcomm (SDM845, QCM6490, SM8550, SM8650, X Elite) | full: storage, USB, GPU, display, Wi-Fi |
| NVIDIA Tegra 194 and 234 | full |
| Apple M1, M2 | per-device units on USB, PCIe, display |
| NXP i.MX 95 | SMMU v3 bound to PCIe and one USB controller only |
| MediaTek MT8188, MT8195 | display, camera, video, PCIe; USB and storage unbound |
| Rockchip RK3588, RK3576, RK356x | display, video, camera, PCIe; USB, eMMC and Ethernet unbound |
| NXP i.MX 8M family, TI AM62, Allwinner A64, Amlogic | none |

A missing binding can mean the hardware has no IOMMU there or that Linux does not
describe one. Either way, the chips with public manuals (NXP, TI, ST) are the ones
without full coverage, and the chips with full coverage (Qualcomm) have no public
manuals.

So the question is whether Columen can run a DMA-capable device safely when no IOMMU
stands in front of it. The short answer: for a defined class of devices, yes, with a
weaker promise that is stated in the trusted-base table. For the rest, no.

## 2. Four classes of device function

The device manager puts every device function in one of four classes. The class is a
fact about the hardware, recorded in the platform description, not a choice a driver
makes.

| Class | What it is | Examples | Support |
|---|---|---|---|
| **A. No DMA** | The device cannot write memory by itself. All data moves through its registers. | I2C, SPI and UART controllers in interrupt mode, GPIO, PWM, timers, the power chip, sensors, a touch controller, anything attached *behind* a USB or SDIO controller | Supported today. Needs only device frames and an IRQHandler. No change. |
| **B. DMA behind an IOMMU** | A bus master with an IOMMU unit in front of it. | Everything on x86-64; on RK3588 the display, video codecs, camera capture and PCIe; on MediaTek the display and video blocks | Supported today through `DMADomain`. A partial IOMMU counts: the class is per device function, not per machine. |
| **C. Fixed-function DMA, no IOMMU** | A bus master whose hardware reads and writes memory only where its registers or descriptors point, and which runs no code of its own. | SDHCI and uSDHC storage controllers (ADMA2), xHCI and DWC3 USB controllers, Ethernet MACs, simple display controllers that scan out from a pointer register, camera bridges | **Proposed here** (§3). |
| **D. Self-directed DMA, no IOMMU** | A bus master that runs firmware or scripts of its own, or whose reach cannot be bounded by owning a few registers. | A PCIe Wi-Fi card, a discrete GPU, a programmable DMA engine that runs loaded scripts (such as NXP's SDMA), a modem that shares memory with the host | **Not supported**, with one exception: a hardware region firewall (§3.1). |

Two notes on the classes:

- **Most of a phone is class A.** A Wi-Fi chip on SDIO or a modem on USB cannot do DMA
  itself. Only the SDIO or USB host controller in front of it can, and that controller
  is class C. A hostile Wi-Fi firmware is then contained by the host controller's
  window, not by trust in the Wi-Fi chip.
- **A GPU with its own page tables is a special case of the same idea.** Mali, Adreno
  and Vivante GPUs reach memory only through GPU page tables that the driver writes.
  The part of the driver that writes those tables is a guard in the sense of §3.2,
  and must be split from the part that builds command streams. The GPU ABI already
  says the driver and the GPU's own MMU are what isolate GPU clients.

## 3. Class C: one concept, three ways to enforce it

The proposal is one concept, the **DMA window**: a fixed set of frames that one device
function may reach, chosen when the device is handed to its driver and unchanged for
as long as the driver holds it.

- With an IOMMU the window can be any frames, changed at any time. That is today's
  `DMADomain`.
- With no IOMMU the window is a fixed pool. Data is copied between the pool and the
  client's own frames (a bounce buffer). The device is told only addresses inside the
  pool.

What differs is who makes sure the device stays inside the window.

### 3.1 Tier 2: a region firewall (hardware-enforced)

Several chips without an IOMMU have a bus firewall: a unit that assigns each bus
master to a domain and gives each domain access to a few fixed memory regions.

- ST's STM32MP2 has the Resource Isolation Framework. Its binding describes units
  that "assign all non RIF-aware bus master to one security domain" and assign
  address-space subregions to domains.
- MediaTek Chromebooks confine the Wi-Fi chip to a 64 MiB region with a memory
  protection unit; mainline Linux describes it as a `restricted-dma-pool`.
- NXP i.MX 8M parts have a Resource Domain Controller and TI's K3 parts have
  firewalls. **These two are from memory and must be checked in the reference
  manuals** before any plan rests on them, in particular whether they can limit a
  master's memory reach and with what granularity.

With a firewall the window is enforced by hardware. A hostile driver, a hostile
device firmware and a wrong descriptor all hit the firewall. This tier also admits
some class D devices, since the device no longer has to be trusted to follow its
descriptors.

Limits: regions are few and coarse, they are fixed, and there is no per-page
mapping, so every transfer is copied.

Kernel shape (for the Columen thread to decide): a second backend for `DMADomain`.
`Map` accepts only frames inside the domain's window, the bus address equals the
physical address, and the kernel programs the firewall once when the domain is made.
At boot every firewalled master is denied all memory, as every IOMMU device-table
entry is blocking at boot today.

### 3.2 Tier 3: a guard cell (software-enforced)

With no firewall, a small trusted cell, the **DMA guard**, stands where the IOMMU
would. There is one guard per controller family.

- The guard holds the device frames that contain the controller's pointer registers
  (ring base, descriptor table base, scan-out address) and the memory that holds the
  descriptors themselves.
- The untrusted driver cell holds the other registers, the interrupt, and the window
  frames mapped read-write so it can fill and drain buffers.
- To start a transfer the driver asks the guard to queue "window frame F, offset,
  length" in a descriptor. The guard checks that F is in the window and writes the
  descriptor. Requests travel on a shared ring with a notification, as every
  asynchronous path in Columen does, so a batch of transfers costs one wake.
- The driver never writes an address the device will follow.

What this gives: a buggy or hostile driver cell cannot make the device touch memory
outside the window.

What this does not give: nothing in hardware stops the device. If the controller has
a silicon bug, an undocumented register, or a debug mode that the guard's author
missed, the window does not hold. The guard, and its author's reading of the
controller's manual, join the trusted base.

Where pointer registers share a 4 KiB page with ordinary registers, the guard must
own the whole page and forward the ordinary writes. That is a cost per register
write on that page and makes the guard larger. Each controller family needs its own
audit of which pages the guard must own; this is the main work per family.

Kernel shape: possibly none. The guard is built from device frames, ordinary frames,
endpoints and rings that exist today. The change is to policy and to the trusted
base: the root task may hand out the device memory of a class C master, split
between a guard and a driver.

### 3.3 What each tier defends against

| Threat | Tier 1: IOMMU | Tier 2: firewall | Tier 3: guard |
|---|---|---|---|
| Driver bug writes a bad address | stopped | stopped | stopped |
| Driver cell is hostile | stopped | stopped | stopped |
| Device firmware is hostile | stopped | stopped | **not stopped** (so class D is refused) |
| Controller has a silicon bug or hidden register | stopped | stopped | **not stopped** |
| Client data seen by another client of the same device | no | within the window, by the driver, which sees its clients' data anyway | same as tier 2 |
| Zero-copy transfers | yes | no | no |
| Extra trusted code | IOMMU driver in the kernel | firewall setup in the kernel | one guard cell per controller family |

## 4. Rules that keep the weaker tiers honest

1. **The tier is a machine fact, visible and measured.** The boot record and the
   measured-boot log state the lowest tier in use. Settings shows it. A policy may
   refuse to release some secrets on a machine below tier 1.
2. **The window is fixed.** Its frames come from memory set aside for that device
   function and are used for nothing else while the driver holds the device. There
   is no IOTLB to invalidate, so there is no safe way to take one frame back from a
   running device.
3. **Giving the window back needs the device stopped.** The window's memory returns
   to general use only after the device has been reset, or (tier 2) the firewall has
   been set to deny. If neither can be confirmed, the memory is retired, not reused.
   Losing a few megabytes is better than a late write into someone else's frame.
4. **Class D with no firewall stays unsupported.** The device manager refuses to
   start a driver for it. A board that needs such a device does not run Columen.
5. **Prefer no DMA.** Where a controller has an interrupt-driven mode that is fast
   enough (audio links, UARTs, low-rate SPI), the driver uses it and the device is
   class A. Programmable DMA engines are left unused.
6. **Boot.** With an IOMMU every device is blocked at boot. Without one, a device
   the firmware left running can write memory before any guard exists. The boot
   loader must stop every bus master before it hands over, and the boot chain's
   place in the trusted base says so. The root task resets each class C device
   before it hands out the device's memory.
7. **Each guard is small, in safe Rust, and reviewed as trusted code.** A size
   target per guard should be set once the first is written.

## 5. What this reopens

| Machine | Class A | Class B | Class C (guard or firewall) | Class D or open |
|---|---|---|---|---|
| Librem 5 (i.MX 8M Quad) | power chip, charger, fuel gauge, touch, sensors, panel control, modem (behind USB), Wi-Fi (behind SDIO) | none | uSDHC storage and SDIO host, DWC3 USB, LCDIF display, camera bridge | SDMA (leave unused, use interrupt mode for audio); Vivante GPU needs the split of §2; whether the chip's domain controller gives tier 2 is unchecked |
| RK3588 devices | I2C parts, sensors, touch | display, video codecs, camera capture, PCIe, neural unit | USB controllers, eMMC and SD, Ethernet | Mali GPU needs the split of §2 |
| MediaTek tablets | I2C parts, sensors, touch | display, video, camera, PCIe | USB, storage | Wi-Fi where a protection unit confines it is tier 2 |

The phones-and-tablets study had dropped the Librem 5 and the Rockchip devices for
lack of an IOMMU. With this proposal they are possible at tier 3, with tier 2 on the
Librem 5 if its domain controller turns out to be enough.

## 6. Costs to measure

Nothing here is measured. Before any of it is accepted as more than a design:

- **Copy cost.** Storage and network throughput with bounce buffers against the same
  device with an IOMMU, at least three runs per arm, on real silicon.
- **Guard cost.** Wakes and time per transfer batch through the guard's ring.
- **Window size.** How much memory each class C device needs set aside, and what
  that costs a 3 GB machine.
- **Guard size.** Lines of trusted code for the first guard (SDHCI is the natural
  first: one descriptor table, well specified).

## 7. Tests

- **A hostile driver for each tier**, as the positive control: a driver cell that
  tries to queue an address outside its window. Tier 1 must fault at the IOMMU,
  tier 2 at the firewall, tier 3 at the guard. The test must fail when the guard's
  check is removed.
- **A device model that follows its descriptors exactly**, in Vaahana, so a wrong
  descriptor produces a real write to the wrong place and the test can see it.
- **Window return**: hand a window back without a reset and check the memory is
  retired, not reused.
- **Boot**: start with a bus master left running by the loader and check the root
  task resets it before its memory is handed out.

## 8. Decisions asked of Shankar

Numbered here as DN-1 to DN-5; the Columen thread gives them their final numbers.

| | Decision | Recommendation |
|---|---|---|
| DN-1 | Admit class C devices at tier 2 and tier 3 | Yes. Shankar said so on 2026-12-22; this note is the detail. |
| DN-2 | Keep class D with no firewall unsupported | Yes. Software cannot contain a device that runs its own firmware. |
| DN-3 | Fixed windows with copying only; no zero-copy below tier 1 | Yes for the first version. Zero-copy needs a kernel record of frames in use by a device and is a later question. |
| DN-4 | Show and measure the tier, and let policy act on it | Yes. A weaker machine should say so. |
| DN-5 | When to build | After the IOMMU step (H5) on x86-64, and only when Columen reaches arm64 hardware. It changes nothing in the version 1 x86-64 plan. |

## 9. Open questions for the Columen thread and the reviewer

1. Does tier 2 belong in the kernel as a second `DMADomain` backend, or in the root
   task as a one-time firewall setup with no kernel object at all?
2. Does tier 3 need anything from the kernel? One candidate: a mark on window
   frames so that `Retype` of their untyped memory is refused until the device
   manager confirms the reset (rule 3), instead of trusting the device manager.
3. Where pointer registers share a page with hot registers, is forwarding through
   the guard fast enough, or is that controller family simply refused?
4. Should the guard and the driver be two cells, or one cell with the guard as a
   verified library and the driver in safe Rust against it? Two cells is the
   stronger claim; one cell is faster and smaller.
5. How does a restart of the driver cell, which Columen allows, interact with a
   window that still has transfers in flight?
