# Columen on arm64: the line between the architectures (draft for review, 2026-12-31)

**Status:** draft by the arm64 thread, for the kernel's thread and the Columen reviewer to read before any kernel code moves. It builds on
[columen-arm64-notes.md](columen-arm64-notes.md) (where x86-64 shows today) and answers Q-19 of [columen-hal.md](columen-hal.md). Nothing in `core`, `model`, `lockstep` or the ABI changes without the kernel's thread.

The first machine is Vaahana's arm64 board on Hypervisor.framework, on an Apple M4 Max (macOS 27.2). The first goal is the one the kernel's thread set: one core, the serial line, the tables, a program at EL0, one `SVC` and back.

## 1. What the machine says (measured 2026-12-31)

A bare probe ([scratch/columen-arm64-probe](../../scratch/columen-arm64-probe/README.md)) booted under `vaahana run` at EL1, read the ID registers, turned on the MMU with 4 KiB tables, ran at EL0 through a mapping that EL1 may not execute, and came back by `SVC` with `x7 = 42`, `EC = 0x15`. So the first goal's path works on this machine as it is.

| Question | Answer on the Mac | What it means for Columen |
|---|---|---|
| 4 KiB granule | yes (`TGran4 = 0`); 16 KiB yes; 64 KiB **no** | The 4 KiB, four-level tables of the kernel spec stand. No 64 KiB variant is to be planned for Apple machines. |
| Physical address size | 40 bits (`PARange = 2`) | Fine under 48-bit virtual addresses. The direct map must stop at what `PARange` says, not at a constant. |
| Exception levels | EL0 and EL1 only, **no EL2** | Columen runs at EL1, as the spec says. Nothing may assume EL2 or VHE. |
| Access flag and dirty bit in hardware | **no** (`HAFDBS = 0`) | Every entry the kernel writes has AF set; a missing one is an access fault the kernel never takes on purpose. |
| Break-before-make relief | none (`BBM = 0`) | A live entry is changed only by invalid, `TLBI`, `DSB ISH`, new entry. |
| Caches for code | `IDC = 1`, `DIC = 0` | No data clean is needed for a code page, but the instruction cache **is** to be invalidated (`IC IVAU` or `IC IALLUIS`) before a page is run. The operation still goes in, as on any arm64 the rule is "clean, then invalidate", and this machine lets the clean be skipped. |
| Timer | generic timer, `CNTFRQ_EL0` = 24 MHz, virtual timer PPI 11 | `time.rs` reads the rate, as Q-19 already said. |
| Interrupt controller | GICv3 (Hypervisor.framework's own), system registers; **no ITS**; MSIs through a GICv2m frame | MSIs have no device identity on this board: an MSI from one device can name another's interrupt. Without an IOMMU that is already the case for memory; it is to be said in the same breath. |
| PSCI | 1.0 over **HVC**, SMCCC 1.1 | The conduit is read from the description, never assumed. `CPU_ON` is the way to start cores. |
| Random | **no `RNDR`**; the board's device tree has no `rng-seed`; there is virtio-rng | The boot needs another source. See §4. |
| IOMMU | **none** (no SMMU model in Vaahana) | Only the image kind `--test-no-iommu` boots, and no cell gets a device that writes memory by itself. |
| Protection | PAN, PAC (`API = 5`), BTI, `CSV2` with `CSV2_2`, `CSV3`, `DIT`, LSE atomics; **no `ClearBHB` and no `ECBHB`**, and Vaahana answers SMCCC `ARCH_WORKAROUND_3` as not supported | Meltdown-free (`CSV3`), so one table root per space with no kernel shadow. LSE is there, as the spec requires. Spectre-BHB is open: the entry from EL0 either runs the branch-history loop of Arm's guidance for this core or the claim is left out, said at boot (§6, Lows). |
| Vectors | NEON; **no SVE**; **SME (version 2) is visible** | `CPACR_EL1` is written at boot with `FPEN` set and `ZEN` and `SMEN` trapping: its reset value is not to be relied on. A cell that uses SME faults. |
| Boot | `vaahana run --kernel` takes an arm64 `Image` at RAM + 512 KiB (RAM at 1 GiB), MMU off, `x0` = device tree. Also UEFI (EDK2 `ArmVirtQemuKernel`, `guest/uefi/vaahana-uefi.fd`), which gives a device tree and no ACPI. | §4. |

## 2. The line

Three layers, as on x86-64 today; what changes is that the middle one gets an architecture of its own beside x86's.

1. **`columen-core` and `columen-model`: no architecture.** `core::cores::Hardware` stays the line, method for method. Two things in `core` are x86 now and move behind it:
   - **The entry format** (`core/src/pte.rs`). *Agreed with the kernel's thread:* an associated type of `Mem`, which also holds the address bits and the image size, so that both architectures are built and tested on any host and lockstep runs both. The kernel's thread makes this change.
   - **The kernel's half.** On x86-64 the upper 256 entries of every top table are the kernel's and copied in; on arm64 the kernel has its own root (`TTBR1_EL1`) and a cell's top table is all the cell's. A constant of the architecture of `Mem` (the kernel's entries, none on arm64) carries the rule into `MapTable`, the sweep and the lockstep test.
2. **`columen-hal`: decisions, per architecture.** The crate keeps its rule (no `unsafe`, everything tested with arrays) and is cut into a general part and one module per architecture:
   - general, unchanged: `lock`, `ram`, `memory`, `time`, `pci`, `elf`, `handover`, `uart` with the port I/O taken out to a trait (PL011 is MMIO), `acpi` (arm64 SystemReady machines are ACPI too);
   - `x86_64/`: `x86_64.rs` (the `Machine` and `Cpu`), `apic`, `ioapic`, `legacy`, `amdvi`, `descriptors`, `syscall`, `features`, `extended`, `ports`, `stopping`;
   - `aarch64/` (new): `gic` (GICv3 distributor, redistributors, system registers), `timer`, `psci`, `mmu` (`MAIR`, `TCR`, two roots, break-before-make), `vectors` (the table and the saved image), `features` (ID registers into the rate page's common words), `smmu` later.
   Moving the x86 files into `x86_64/` changes no line of them and is the first commit.
3. **`columen-arch-x86_64` and `columen-arch-aarch64`: primitives only.** One instruction or one access each, as today. The arm64 `Cpu` is `msr`/`mrs` of named registers, `TLBI` forms, `DSB`/`ISB`, `DC`/`IC`, `HVC`, `WFI`, the entry and exit stubs. All the `unsafe` of arm64 is here and in its images, counted in `columen/TRUSTED.md`.

**`columen-kernel`** is where x86 shows most. The boot's order, the hand-over of memory, the first objects and the first cell (`first.rs`, `own.rs`, `given.rs`, `handed.rs`, `window.rs`) are general and stay. `Platform` is cut in two (*agreed:* as a trait beneath it, `x86_64::Platform: Platform`, and one more trait for what the trap path uses):

- `Platform`: what every machine has. Physical memory by word, the direct size, the window, devices, reload the root, a random word, the time, the entry address of a vector, whether it runs without an IOMMU.
- `x86_64::Platform` and `aarch64::Platform`, with what one architecture's boot does in its own order: on x86-64 CPUID, the model-specific registers, the two old controllers, the segment and interrupt tables, `SYSCALL`'s entries, the I/O interrupt controller's pins (`opened_pins`); on arm64 the ID registers, `VBAR_EL1`, `CPACR_EL1`, the GIC, the timer's interrupt.

`trap.rs`, `others.rs` and `call.rs` use `columen_hal::x86_64::Machine` by name today; they get it through the trap path's trait instead. The arm64 thread makes these moves after the hal's files, one file a commit, no line of an x86-64 function changed, no old name kept beside the new, scripts and `TRUSTED.md` moved in the same commit, each with `columen-check.sh` and the smoke passing and no change on x86-64.

**The cells** (from the cells thread's list, 2026-12-31): `rt/src/arch` stays the one switch and gets `aarch64.rs` (the trap, the counter, `order`, `stop`, the first references to the shared pages), with its rows in `TRUSTED.md`. The start registers and the register image's size and program-counter place (`start.rs`, `buffer.rs`, `log.rs`) come from `columen_abi`'s per-architecture constants, not from numbers in the cells; arm64's stack starts 16-byte aligned. The `extern "sysv64"` entries become `extern "C"`. `columen-elf` takes machine 183 beside 62, the image's own machine only. `order()` stays a full fence: the disk's queue uses it so that its stores to memory the device reads are seen before the store that rings the device's register. On arm64 it is `DSB SY` (a `DMB OSH` orders normal memory against device memory only for the outer shareable domain, and whether that covers what a device reads is not shown here, so the stronger one first). The kernel makes the instruction cache right at each executable mapping (§6, A64-2); no cell asks for it. Sizes to watch: the 35-word image within a message (240 bytes of words), and 4 KiB stacks of cells with larger saved frames, to be measured. With no IOMMU on this machine no driver gets a device that writes memory, so the disk driver, the store, `fetch` and what is read from the store do not run here; the trial's plan gets a form without them that names each check left out. The memory manager, loader, scheduler, supervisor and log run. `tour.rs`, `devices.rs` and `trial.rs` keep their x86 parts behind the architecture; on arm64 the tour has no ports.

## 3. The ABI (to agree with the kernel's thread)

- **Call registers**, *agreed:* they mirror x86-64's. `SVC #0`; `x7` the trap number in and the status out; `x0` the capability in and the badge out; `x1` the message header; the rest in the same order as x86-64's. The constants are the kernel's thread's, in `columen_abi::aarch64`.
- **The saved image**, *agreed:* 35 words (31 general registers, `SP_EL0`, `ELR_EL1`, `SPSR_EL1`, `TPIDR_EL0`; no `TPIDRRO_EL0`) against x86-64's 20. The size assertion in `call.rs` becomes a constant of the architecture in `columen_abi::aarch64`. NEON's 32 × 16 bytes, `FPCR` and `FPSR` go in the vector area, as SSE does (vectors §8).
- **`registers_ok`** on arm64: §6, A64-1(a).
- **Faults** to a cell: the `ESR_EL1` class and the fault address, beside x86's codes in a per-architecture enum of `columen_abi`.
- **Boot information**: what speaks of ACPI and the APIC's numbers becomes a per-architecture part. arm64 gives the GIC's addresses, the timer's interrupt, the PSCI conduit, and processors by `MPIDR`.

## 4. How it boots on Vaahana

The loader stays one shape: a UEFI application (`columen-boot`, built for `aarch64-unknown-uefi` as well) that takes the memory map and a random seed, builds the first tables and jumps with `BootInfo`. Vaahana's UEFI firmware already boots FreeBSD this way. What differs is where the description of the machine comes from, since Forma's rule is that no running Atrium reads a device tree:

- **(A) Vaahana's arm64 board gives ACPI tables** through UEFI (MADT with GICC and GICD entries, GTDT, SPCR, MCFG, later IORT for an SMMU), as SystemReady machines do and as QEMU's `virt` does. Columen's `acpi` reads them on both architectures; Forma stays for SoC boards. Cost: table generation in Vaahana's `fw_cfg` (ours, a few hundred lines) and the arm64 entries in `acpi.rs`.
- **(B) The first forma, `boards/vaahana-virt.forma.toml`**, built into the image, as agreed on 30 December ("built with the first arm64 board"). Memory, processors and the seed still come from the firmware. Cost: the Forma format and its build-time checker now.

**Decided by Shankar, 2026-12-31: (B) first.** Most arm64 boards (SBCs, phones, SoC boards: hundreds of types) describe themselves with a device tree and have no ACPI; ACPI is on servers, Windows-on-Arm laptops and virtual machines. Forma is needed for the many either way, and Vaahana's board, with few devices, is a small first forma. The loader is still one UEFI application: most current boards' U-Boot offers UEFI (Arm's EBBR), and servers and laptops have full UEFI. (A), ACPI on arm64, comes later, for servers and laptops. Until the forma's reader exists, the arm64 work boots as the probe does, by direct `Image`, with the few addresses it needs as constants of a test image; no device tree parser is written.

**The seed:** the loader asks `EFI_RNG_PROTOCOL` (on Vaahana, EDK2's virtio-rng driver behind it); under direct boot, Vaahana gives the device tree an `rng-seed` (a small change in Vaahana, our code). The kernel refuses to start with no seed, as it does now.

**Entry at EL2 (Shankar, 2026-12-31).** On bare metal the firmware (UEFI, U-Boot, the Linux convention) hands over at EL2 where the processor has it, and every core started by `CPU_ON` arrives there too. So the arm64 entry reads `CurrentEL` on each core and, at EL2, runs one step before it goes to EL1: `HCR_EL2` with EL1 in AArch64, stage 2 off and no traps of EL1's work; `CNTHCTL_EL2` and `CNTVOFF_EL2 = 0` for the counter and timer; `CPTR_EL2` open for the vector registers (EL1's own `CPACR_EL1` then decides); `ICC_SRE_EL2` letting EL1 use the GIC's system registers; `MDCR_EL2` with no debug traps to EL2; `VPIDR_EL2` and `VMPIDR_EL2` from `MIDR_EL1` and `MPIDR_EL1`; `HCR_EL2.HCD = 1`, so that `HVC` is undefined at EL1 and nothing can call into EL2; `VBAR_EL2` at a small table that stops loudly on anything that still arrives; then `SPSR_EL2` to EL1h with `DAIF` masked and `ERET`. A kernel that entered at EL2 owns EL2, so its PSCI conduit must be `SMC`: the conduit the description names is checked against how the kernel entered, and a description that says `HVC` there stops the boot (an `HVC` would land in Columen's own EL2 and `CPU_ON` would fail without a word). `CNTHCTL_EL2` gives EL1 the physical counter and timer (`EL1PCTEN`, `EL1PCEN`, or their places with `E2H = 1`). Apple's cores fix `HCR_EL2.E2H` at 1: the step must not assume it can be cleared, and runs EL1 with `E2H = 1, TGE = 0`, as KVM does for its guests there. Under Vaahana the board enters at EL1; a smoke image with the guest's EL2 turned on (nested, macOS 15 and later on M3 and up) enters at EL2 and must reach EL1, so the step is tested before any board.

**What Vaahana showed of it (2026-12-31).** Under `vaahana run --el2` the first image (`image/kernel-aarch64`) enters at EL2, sets `HCR_EL2 = RW | HCD | API | APK` (under HVF `E2H` can be cleared, unlike on the bare cores), drops to EL1, writes and reads back the control registers, and gets PSCI 1.0 by `SMC` from EL1: HVF hands an `SMC` from the guest's EL1 to Vaahana although the machine has no EL3. (A first reading said that `SMC` was undefined there; it was the probe's own `HVC`, which `HCD` makes undefined.) `CNTHCTL_EL2` reaches Vaahana, which now completes it on HVF's copy (Vaahana `53d5b66`); the counter runs and the virtual timer fires at EL1 after the drop. *Decided (with the reviewer and the kernel's thread):* no code is left at EL2 (no relay); a real board without EL3 that needs one gets it later, under its own review. And:
- **PSCI checked by its property.** After the drop, with the vectors in place, the boot calls `PSCI_VERSION` once by the conduit the description names. An undefined exception stops at the vectors; an answer that is no version stops with "PSCI not reachable from EL1" (and `ID_AA64PFR0_EL1.EL3 = 0` as the likely reason), before any second core starts. This also catches a wrong conduit in any description. Done in the first image.
- **The counter and timer checked, not trusted.** After the drop, the boot reads `CNTVCT_EL0` and arms the virtual timer once, masked, and waits for `ISTATUS` within ten times what it was armed for. Done in the first image.
- A `--test-el2-drop` image kind is not needed while Vaahana answers `SMC` from EL1; it comes if a test machine stops doing so.

## 5. What x86 hides, and where each is fixed

From [columen-arm64-notes.md](columen-arm64-notes.md), with the place each goes:

- **Memory order.** Every load and store one core makes for another gets its ordering written down; the scope is §6, A64-3. `Release` and `Acquire` cost nothing on x86-64 (the same instructions) and are right on both; it is a change in the kernel and `rt`, to be made by the kernel's thread or agreed with it.
- **A table's entry**, from the kernel's thread: a barrier before an entry is stored and one after, on the core that stores it, not in `forget`. Today the core could refill an entry it cleared before the other cores have answered, which breaks break-before-make; changing `TTBR0_EL1` goes by way of an empty root. `Hardware` gains four methods for these, which the kernel's thread adds. The interrupt-each-core protocol stays as it is at first, though arm64 could broadcast. Before an interrupt to another core, `DSB ISHST` and then `ICC_SGI1R_EL1`, `ISB` after.
- **Code pages**: a new `Hardware` method, `made_code(frame)`, empty on x86-64. *Agreed:* at each executable mapping, before the entry is written, preemptible over the frame; once per sealed content is a saving for later (generated code under an `ExecGrant` is not sealed). Bounded as §6, A64-2 says.
- **No IOMMU on Vaahana**: `--test-no-iommu` only. Messages of devices through GICv2m name no sender, so C-DV-1 cannot be kept and no cell gets a device's interrupt there except under that kind. An SMMUv3 model in Vaahana is a workstream of its own, after the first boot.
- **Boards without an IOMMU** (*decided by Shankar, 2026-12-31:* Columen proper keeps the whole promise, on PCs, servers and every board with an SMMU, and never takes way 2; way 2 is for a separate embedded or board variant only, an image kind recorded in the image and said at every boot, which no forma can turn on. Its details are for the kernel's thread and the reviewer when the variant is taken up; nothing is built for it now). Many arm64 boards have no SMMU, or one only before the display or video blocks and none before Ethernet, USB or PCIe (a Raspberry Pi 4 is one). Columen today gives no cell a device that may start transfers unless an IOMMU confines it (`--test-no-iommu` aside, a test kind that says so at every boot). Two ways for such boards:
  - *1. No device that transfers.* Serial, GPIO, I2C, SPI, timers and polled registers stay wholly confined; nothing changes in the promise. Enough for some embedded work, not for a general system.
  - *2. Named devices trusted (the board variant's way).* The forma names each device that transfers with no IOMMU before it; its driver cell becomes part of the trusted base, as seL4 takes DMA drivers on such hardware. The kind is recorded in the image, said at every boot with the devices it names, and the trusted drivers are counted as `TRUSTED.md` counts unsafe code. Every other cell keeps the whole promise, and a board with an SMMU never takes this way. Bounce buffers in the kernel's memory do not help: nothing keeps the device to them.
  Most phones and tablets have SMMUs; the boards without are mostly cheap single-board computers and embedded SoCs. Real-hardware arm64 tests of Columen proper need a board with an SMMU before its network and storage.

## 6. Rules from the review (2026-12-31, at 2e4c4c58e)

The reviewer found two Highs, both rules the draft did not state. They are rules of the arm64 layer from here on.

**A64-1 (High): a cell must not be able to keep a core.** On x86-64 `RFLAGS.IF` is forced on; arm64 needs three things.
- (a) `registers_ok` forces, in every image the kernel takes (`Thread.WriteRegisters`, the trap's dispatch, free worlds), `SPSR` to `D = A = I = F = 0`, `SS = 0`, `IL = 0`, `M = EL0t`, `nRW = 0`: it refuses or clears as C-FW-2 does. `ELR` is a user address below `2^(64 - T0SZ)`.
- (b) The boot writes, and does not take from reset: `SCTLR_EL1.UMA = 0` (EL0 cannot touch `DAIF`) and `UCI = 0` (no cache maintenance from EL0), `DZE` and `UCT` decided (*proposed:* `DZE = 1`, since `DC ZVA` reaches only what EL0 can already write; `UCT = 1`, since `CTR_EL0` hides nothing); `CNTKCTL_EL1` with `EL0VCTEN = 1` and every other enable 0 (the virtual count only, no timer registers); `PMUSERENR_EL0 = 0`; `MDSCR_EL1.KDE = MDE = 0`; `CPACR_EL1` as §1.
- (c) A boot self-check reads each back and stops loudly on a difference, and the image scan finds every write of `SPSR_EL1` and these registers.

**A64-2 (High): stale instructions.** `made_code` runs at each executable mapping, before the entry is written, preemptible over the frame. Running it once for each sealed content (at `Seal`, or the first executable map after it, after every `Retype` or zeroing) is a saving for later. Without it a frame that held cell A's code, reused and sealed by B, can run A's instructions from the instruction cache.
- The kernel calls it inside `Seal` or the map, never because a cell asks: a call a cell could make would let any cell make every core run `IC IALLUIS`.
- It is bounded or preemptible past 2 MiB (C17-6): `IC IVAU` over the range through the direct map, then `DSB ISH`. Other cores are in step at their next `ERET`, which is a context synchronisation.

**A64-3 (Medium): every cross-core protocol, not only the rate page.** Each unlocked protocol that `cores` and lockstep check rests on x86's store order: the per-core invalidation records, `Run`, the short path's deadline (C-FW-4), the lock itself, and the "answered" word after a local `TLBI` and `DSB`. Before the second core starts on arm64: a list of every load and store one core makes for another, each with its ordering; a lint that refuses `Relaxed` there without a written reason; and litmus or loom checks of the record protocol.

**A64-4 (Medium): address space numbers.** The ASID goes in `TTBR0_EL1` and is freed only at `let_go`, as C29 has it for PCIDs; on rollover `TLBI ASIDE1IS`. `MapTable` and `Map` refuse addresses at or above `2^(64 - T0SZ)`. `TBI0 = 0`, or else the checks of `ELR` and of fault addresses take tags into account; *proposed:* `TBI0 = 0`.

**A64-5 (Medium): device untyped.** The device memory given to the root task excludes the GIC distributor, the redistributors, the GICv2m frame and the timer's frames (C15-1 on arm64).

**A64-6 (Medium, on §4): a forma is checked against the machine.** A forma is built into the image and the machine may not match it. At boot every device range it names (GIC distributor and redistributors, GICv2m frame, PL011, timer frames, PCI windows) is checked against the firmware's memory map: a range that overlaps RAM or another range, or lies beyond `PARange`, stops the boot loudly and is never handed out as device untyped. Otherwise a wrong or stale file becomes a device frame over RAM, which gives a cell any memory it likes. The same check holds for ACPI's ranges when they come.

**Lows.**
- Plants owed: the arm64 `tell` without its `DSB ISHST` before the SGI is seen to fail (the kernel's thread made the barrier a rule of `tell`); the test of nG, AF and PXN over every leaf is the kernel's thread's.
- `Entries` carries the `GP` bit, for BTI on code pages.
- Where the PAC keys live: *proposed* one set per address space, saved and loaded with the thread's switch, never readable from EL0.
- An `MRS` of an ID register from EL0 traps on this machine unless the kernel emulates it; Columen does not, and the trap is a loud fault to the cell. A cell learns features from the rate page.
- `CSV2`: 1, with `CSV2_2`. Spectre-BHB: neither `ClearBHB` nor `ECBHB`, and no firmware workaround from Vaahana; see §1.

How the review placed the five choices of §2 and §3: the entry format behind `Entries`, the cut of `Platform` and memory order are fine as directions (memory order with A64-3's scope); the call registers and saved image once A64-1(a) is in; `made_code` once A64-2 is in. For §4 the reviewer also prefers (A).

**A64-7 (Medium, review of ee86b8b4c): caches at the MMU switch.** What the boot writes with the caches off (its stack, its first tables) is in memory, but a line the firmware left in a cache could be read in its place once they are on, by the table walker first, or written back over it. The entry turns the MMU and caches off at the level it came in at (`SCTLR_EL2` or `SCTLR_EL1`), then forgets every line of the image's writable part (`DC IVAC`) before writing it; `Core::mmu_on` forgets them again, then the instruction lines (`IC IALLU`), and only then turns the MMU and caches on. Vaahana passed without it only because its caches never held a stale line.
- **Lows from that review, to do:** the conduit at an EL1 entry comes from the description's `/psci` `method`, not an assumption (the PSCI check stops the boot meanwhile); the kernel's pages move to `TTBR1_EL1` before a second address space exists, and every `TTBR0` leaf is then asserted `nG`; a fault at EL1 gets its own stack (and later a guard page), so that a bad stack pointer does not loop in the vector. Done: `SCTLR_EL2` is written with the MMU off first at an EL2 entry.

## 7. Steps

1. This note, read by the kernel's thread and the reviewer.
2. Moves that change nothing on x86-64 (`hal` into `x86_64/`, `Platform` cut, `pte` behind `Entries`), each agreed and each with the check and the smoke.
3. `hal::aarch64` and `columen-arch-aarch64`, tested on the host as `hal` is.
4. `image/kernel-aarch64` and a smoke script that boots it under `vaahana run` on the Mac: one core, serial, tables, EL0, `SVC`. Then the trap path, the timer, a second core with PSCI, the first cell.
   *Begun (2026-12-31):* `columen-arch-aarch64` (the entry, the step from EL2, the vectors, the system registers, the conduits, the PL011, `Frames` for the first tables) and `image/kernel-aarch64`, which enters at EL1 or EL2, writes and reads back the A64-1 registers, checks PSCI and the counter and timer, makes its first tables from `hal::aarch64::tables` (4 KiB, four levels, 48 bits, each part of the image with its own rights, nothing writable and executable), turns the MMU and caches on, goes to EL0 by `registers::clean` and comes back by `SVC`. `sh scripts/columen-smoke-aarch64.sh` runs it under `vaahana run --test-exit`, entered at EL1 and at EL2. Found on the way: Vaahana's HVF guest has no performance monitors (`PMUSERENR_EL0` and `PMCR_EL0` are undefined: written only where `ID_AA64DFR0_EL1.PMUVer` says they are there) and no trace unit (`CPACR_EL1.TTA` reads 0). Next: the trap path saving the 35 words and returning to EL0, then `columen_kernel::Platform` for arm64.
5. `cells/rt/src/arch/aarch64.rs` and the cells built for `aarch64-unknown-none`.
