# Columen on arm64: where x86-64 shows (notes of the kernel's thread, 2026-12-31)

Written for the thread that brings Columen up on an arm64 Mac (Vaahana on HVF), from reading main at c5e1f9969. It is a list to start from, not a design:
where the line between the architectures goes is still to be written and reviewed.

## Already neutral

- `columen-model`, and `columen-core` with its trait `Hardware` (`core/src/cores.rs`) as the line to the machine. That line is to stay.
- `cells/rt` has its architecture part in `src/arch`.

## Where x86-64 shows

1. **`core/src/pte.rs`** has x86-64's entry bits; its header says that arm64 gets its own functions, chosen when it is built. The upper half of every top table is
   the kernel's (`KERNEL_HALF`, with a mark, copied into each). arm64 has a root of its own for that, so the rule belongs to the architecture,
   in the sweep and the lockstep test too. AMD's format for devices is in the same file.
2. **The registers.** The saved image of x86-64 is 20 words, asserted in `kernel/src/call.rs`; arm64 needs about 35. `call.rs` and `first.rs` name x86 registers.
   The registers of a call on arm64 are drafted in the kernel spec (`SVC`, the trap's number in `x7`).
3. **The crate `columen-kernel`** has the most: `Platform` stands on x86's extended control register, and `lib.rs`, `others.rs`, `trap.rs` and `call.rs` use CPUID, model-specific registers, both interrupt controllers, AMD's IOMMU and
   `columen_hal::x86_64::Machine` directly. The order of the boot, the hand-over of memory and the first cell in there are general and should be shared.
4. **`columen-hal`** is mostly x86. General: `lock`, `ram`, `memory`, `time`, `pci`, and `uart` but for its port I/O.
5. **The ABI:** the I/O ports, the bases of FS and GS, x86's fault codes, the names in `columen_abi::x86_64`, and boot information that speaks of ACPI and the interrupt controller's numbers.
6. **Around it:** the loader, the scripts and the image checks (`columen-frames.py`, `columen-vectors.py`) name x86 targets and instructions.

## What x86 hides and arm64 will show

- **The order of memory.** x86 keeps stores in order and arm64 does not. To check first: the rate page, whose version, words and version again are written and read
  with no barrier written down (`Kernel::publish`, `Rate::read`, `Processors::read`); the words that cores leave for each other; a table's entry before the invalidate that follows it.
- **A live entry that is changed** needs break-before-make, and a broadcast invalidate needs its `DSB ISH`. The kernel counts on each core answering an interrupt; that protocol is right for arm64 as well and simplest to keep at first.
- **Code pages.** The data cache is to be cleaned and the instruction cache invalidated before a page is run (kernel spec, memory). No code does it yet.
- **No IOMMU.** The kernel stops without one. Only the image kind `--test-no-iommu` goes on. Where the virtual machine has no SMMU that kind is the one to use, and no cell gets a device there that writes memory by itself.
- **Vectors:** [columen-vectors.md](columen-vectors.md) §8. NEON is saved at each switch, SVE and SME stay off, the kernel uses none.
- **The granule.** Tables here are 4 KiB with four levels. Whether the Mac's processor and HVF give a guest that granule is the first thing to ask of the machine.

## How to go about it

- First a short design note for the line between the architectures, read by the kernel's thread and the reviewer, before kernel code moves.
- Then moves that change nothing on x86-64, in small commits, each with `scripts/columen-check.sh` and the kernel's smoke passing. Then a hardware layer and an `arch-aarch64` crate for arm64.
- Numbers in the ABI and changes in `core`, `model` or `lockstep` are agreed with the kernel's thread first. `unsafe` is only in the architecture crate and the images, counted in `columen/TRUSTED.md`. No code is copied from FreeBSD, Linux or QEMU.
- A first goal: one core, the serial line, the tables, a program at EL0, one `SVC` and back.

## Answers to the first draft of the boundary (2026-12-31)

The arm64 thread's draft is `docs/spec/columen-arm64.md` on its branch (read at 2e4c4c58e). Its cut into three
layers is right. The answers, and what the draft does not have yet:

**1. The entry format: yes to a trait, not as a second type parameter.** The core's kernel is generic over its memory
everywhere, so the architecture is an associated type of `Mem`: no signature gains a parameter, and the host builds
and tests both. The trait holds more than the entries: the table and leaf formats, which part of a top table is the
kernel's (none on arm64), the bits of a program's address (47 on x86-64, 48 on arm64) and the used and dirty bits
the sweep has to pass over (none on arm64). The size of the saved image is the hal's and the ABI's; the core does not know it. The kernel's thread makes this change
in `core`, `model` and `lockstep`.

**2. `Platform`: yes to the cut, by a trait beneath instead of an associated type.** `Platform` keeps what every
machine has. `x86_64::Platform: Platform` has the rest, and only x86-64's own boot asks for it. For what the way of a
trap uses of the hal's machine by name (handled, fired, leaves, in service, refused, time) there is one trait over
`Hardware`, in the kernel crate, that both machines implement. No calls through pointers: an entry's stack is
measured, which needs every call to be known.

**3. The call registers mirror x86-64's, one for one:**

| | in | out |
|---|---|---|
| `x7` | trap number | status |
| `x0` | capability | badge |
| `x1` | message header | message header |
| `x2` | second capability | as it was |
| `x3` | timeout | as it was |
| `x4` to `x6`, `x8` to `x10` | message words | message words |

The draft had the answer in `x0` and `x1`, which has no place for the third of status, badge and header. Every other
register is left as it was. A trap that is made again finds its arguments where they were.
`SVC` leaves the address after itself, so the judge of the trap page looks at that less four.

*The saved image is 35 words:* `x0` to `x30`, the stack, the program counter, `PSTATE`, `TPIDR_EL0`. `TPIDRRO_EL0`
is not in it and is nought for everybody: a program cannot write it, and one that is not kept must not carry
anything over. `Thread.WriteRegisters` does not refuse a `PSTATE`, it keeps what a program can set itself (the
condition flags, `DIT`, `SSBS`) and makes the rest, as on x86-64: EL0 on its own stack, AArch64, no
interrupt masked (one that is masked would keep the core from the kernel's timer), no single step. An interrupt
saves and gives back `BTYPE` as it was. An address that is no program's is refused as the program counter there, but one
that a program *jumped to* is its fault and must never stop the machine (C-FW-2 was that).

**4. Memory order: yes, `Release` and `Acquire`, on every word of the rate page,** the version and the others. With that
the reading by version is right on arm64 too. The kernel's words among cores are under the lock, which has them. The
kernel's thread changes the kernel's side of the page, the cells' thread `rt`'s.

**5. The call for code: yes, but at each executable mapping, not at the first,** before the entry is written, over
the whole frame (kernel spec §3.6). A frame may be written again between two such mappings. The invalidation has
to reach every core.

### What the draft does not have

- **An entry must not become visible before what it points to (High if left out).** The core zeroes a table or a
  frame, under an earlier hold of the lock perhaps, and then stores the entry. Another core's walker takes no
  lock. On arm64 a barrier (`DSB ISHST`) goes before the entry is stored.
- **`DSB ISHST` in `forget` alone is not enough.** `forget` runs on the core that *answers*. The barrier that completes a
  store is the one of the core that made it, before it lets go of the lock and before it sends the interrupt. The same
  after a new entry, or the program that is told of its mapping faults on it. (The answering core needs its own before its `TLBI` as well.)
- **Break before make is broken by the core as it is.** `Map` and `MapTable` take a place whose entry is nought,
  also while other cores have not answered for what was there. On x86-64 only the cell itself can be
  confused by that. On arm64 a core that holds the old translation when the new entry comes, above all of
  another size, may put the two together, and a hostile cell can bring that about on purpose. *Proposed:* the
  core that clears an entry invalidates it on all cores itself (`TLBI ...IS`, `DSB ISH`) before it lets go of the lock. The protocol of
  records and answers stays as it is for everything else.
- So there are four points and not one, empty on x86-64: before an entry is stored, after entries are
  stored, after entries are cleared (with the range or the whole space), and code. *As built:* they are not methods of `Hardware` but one of the memory, `Mem::order`
  with `columen_core::Order`, which the hal's `Words` passes to the architecture crate: they are about stores, and the calls that make them have no `Hardware` at hand.
  The lockstep suite holds the kernel to them in every world: an entry not announced, announced early, written again before the old one is forgotten, or run
  without `Order::Code` fails the test.
- **A change of the root is not one step.** The new `TTBR0_EL1` with the same ASID lets a walk under way fill in an
  entry of the old one after the invalidation. Go by an empty root: walks off, `ISB`, `TLBI`, `DSB`, the new root, `ISB`, walks
  on. A program's entries are never global.
- **ASIDs.** One for all is enough for the first boot. As I read the architecture, the promise that one
  program's branches do not steer another's (`CSV2`) is between *contexts*, and the ASID is what tells two programs at EL0
  apart. So before two cells that do not trust each other run, each address space needs its own. To be checked in the manual.
  Freeing the ASID at `let_go` is enough (the reviewer, 2026-12-31) on three conditions. Every entry of a program is of one space (`nG`): held by a test in `core/src/pte.rs`. What forgets a
  removed table uses the forms that drop the walk's own cache too: `TLBI ASIDE1` or `VAE1`, never `VALE1`. And the size is read, not assumed: `ASIDBits` of `ID_AA64MMFR0_EL1`, with `TCR_EL1.AS`
  to match; where there are more spaces than numbers, a number is given again only after `let_go` and a flush of it on every core, without generations.
- **Stores before an interrupt to another core:** `DSB ISHST` before `ICC_SGI1R_EL1` is written, `ISB` after.
- **Before `CPU_ON`:** what the started core reads with its caches off is cleaned to memory ([columen-orders.md](columen-orders.md)).
- **What EL0 may do is a table of its own in the note,** each register written at boot and never left at its reset value: cache
  maintenance (`SCTLR_EL1.UCI`, off), `WFI` and `WFE`, the counter and timer (`CNTKCTL_EL1`: read the virtual
  counter, nothing else), the performance counters, the debug registers, `CPACR_EL1`, `TBI0` off, pointer authentication (off until its keys
  belong to the thread's state).
- **Messages of devices (GICv2m) name no sender,** so the rule of C-DV-1 cannot be kept: no cell is given a
  device's interrupt there, except under `--test-no-iommu`.
- **The state of a thread:** what a program can set itself is kept, in what an entry saves and in what
  `Thread.WriteRegisters` is given: the four flags, `DIT`, `SSBS`, `TCO` and `BTYPE`, each where the processor has it. An
  exit that takes them for a fault of the kernel's would stop the machine for a program that wrote `DIT`; one that clears them would take the even timing from
  it at the next interrupt. *Proposed:* a thread starts with `DIT` on, as even timing is on for all on x86-64.
- **Open: the trap dispatch (kernel spec §5.2).** `SYSCALL` leaves the address after the trap in `rcx`; `SVC` leaves it only in `ELR_EL1`, which the
  dispatch overwrites, and no register is free (Linux keeps them all). `TPIDRRO_EL0`, which programs can read and not write, is the place that
  suggests itself; it would then belong to the thread. To be decided with the first Linux program there.
- **The rate page's words for arm64:** an own list of what processors can do; `registers` is never
  nought, so bit 0 is NEON; `saved` is 528 bytes.

### Who does what

- *The arm64 thread:* its own crates and images; the move of the hal's x86-64 files (yes, go on: nothing of the kernel's thread is open
  there); then the cut of `Platform`. No old names are kept beside the new, and the scripts and `TRUSTED.md` that name paths
  move in the same commit. No line of an x86-64 function changes.
- *The kernel's thread:* `core`, `model`, `lockstep`, `abi`: the architecture of `Mem`, the four methods, the
  constants of `columen_abi::aarch64`, the rate page. It can begin before the moves end.
- *To main:* the arm64 thread pushes its branch. The kernel's thread runs the whole check with the proofs and the boots, then merges.
- *§4, how the machine is described:* settled by Shankar (2026-12-31): Forma first, with Vaahana's arm64 board as the first file, since most arm64 boards give no ACPI tables. ACPI on
  arm64 comes later, for servers and laptops. The loader stays one UEFI application.

### With the reviewer's points (A64-1 to A64-5)

- **A64-1:** as in 3 above: `PSTATE` is made by the kernel for every image it takes, and the registers of the table of EL0 are written at boot.
- **A64-2:** never at a cell's request, bounded by the largest frame. Once for each sealed content is enough for a sealed frame. Generated code is not sealed (an
  `ExecGrant` bound to a space allows a frame that can be written again), so there it is at each mapping. The rule is at each mapping; once a seal is a saving to make later.
- **A64-3: the kernel's thread makes the list** of every word that cores read and write without the lock or around it, each with its order and why, the
  lint for a `Relaxed` with no reason beside it, and the checks of the orders. It is about code of its own, and it is right for x86-64 too. C-H4-3 (the lock's orders) goes into it.
- **A64-4:** an ASID is free again only when the object's memory is (`let_go`).
- **A64-5:** the limits of addresses come with the architecture of `Mem`. The frames of the interrupt controller are the kernel's own at boot, as the registers of
  the I/O interrupt controllers are; the arm64 boot names them.

### A page just mapped, and a core that has not seen it (A64-9)

On a processor without `FEAT_ETS2` a core may take a translation fault at an address whose entry another core has already written and told of. So a translation fault from a program is held against the tables before anybody hears of it: with the lock held, before the fault is anybody's, `Kernel::reaches_now(core, address, access)`. Yes means back to the same instruction, and one more in a count the boot says; no means the fault is reported as always. Only translation faults: one for want of a permission is what it says. A program that faults so for ever spends its own time.

That a fault for want of a permission is what it says rests on a rule of the core: an entry in use never becomes another, not even one with more rights to the same page. It is taken out first, and what the processors keep of it with it (`Order::Cleared`). `set_entry`, the one place where a program's or a device's entries are written, looks and stops the machine otherwise (test `an_entry_in_use_never_becomes_another`).

### The boot in two halves

`columen_kernel::rest::rest` is the end of every boot: the kernel proper's memory, the root task's blocks, the key, the first objects and the core that boots. It asks nothing of the machine. An architecture's half comes before it and hands over one `rest::Found`:

- the free memory, how much there was, and what was taken of it with the reason (`Notes`);
- the processors by the number their interrupt controller knows them by, and which one boots;
- the time counter's rate and the least time a timer is set ahead;
- the vectors for devices' interrupts, the groups behind the IOMMUs, the ranges of device memory for the root task and the registers no object may lie over (all nothing at first);
- where the first program's file is;
- the firmware's random bytes, the names of the processor's own sources, and two times of the boot.

x86-64's half is `x86_64::boot::boot`; it says the same lines as before in the same order, but for the timer's least lead, which it now says before the key. arm64's goes to `aarch64::boot`, with its own `Booted` and its own reasons to stop (`From<rest::Refused>`). Where address spaces have no half of the kernel's (`Architecture::KERNEL_HALF`), no page is taken for one and the closure that would fill it is never called.

**Random numbers.** x86-64 stops without `RDRAND`. arm64 processors often have no `RNDR`: `Seeds::enough` lets the firmware's bytes alone make the key and the root task's seed, each from its own 32 bytes, and then the boot says "NOTHING of the processor's" on every run. A firmware that gives none stops the boot. Where the firmware offers a generator by call (TRNG, Arm DEN0098), it belongs in `Platform::random`.

A key of the firmware's bytes alone is as good as they are. Bytes that are plainly none (nought, all ones, a word twice, the kernel's and the root task's alike) stop the boot. A firmware that gives the same bytes at every start, such as a device tree file with `rng-seed` written into it, gives the same key at every start, and the kernel cannot see it. The count of time goes in as noise and is not counted on. An architecture's half writes noughts over the firmware's copy as soon as it has read it, and memory a device tree lay in is all nought before it is ever free (C-SD-1).

**What is looked at.** `Found::check` runs before anything is made and names what cannot be: a boot core that is not listed, a processor listed twice, a timer's lead under five microseconds, and any of the kernel's registers, a device's registers, the program's file or what was taken lying in what is called free, or not adding up with it (C-SD-2). What only the architecture's half can know it checks itself: that the file is in memory the map names, that no group is told of without an IOMMU, and on arm64 that the counter's rate is there.

### The calls and the first program

`call.rs` and `first.rs` are written once. What differs is behind two traits:

- `columen_kernel::user::Registers`, a thread's registers: which register has which word of a trap (`Place`), the image of `Thread.ReadRegisters` in the ABI's order, what a thread may have (`clean`, with what the processor has: `Able`), how a program begins (`begin`), the words of the page of trap stubs, how long the trap's instruction is, and what a fault's words mean (`meant`). x86-64's is in `x86_64/user.rs`, arm64's in `aarch64/user.rs`.
- `call::Enters`, a core's hardware, which names its registers (`Enters::Registers`) and says what the processor has (`able`).

An entry comes in as `call::Entry`: a trap, a fault with the processor's three words, or an interrupt by what it is for (`Interrupt`). arm64's fault words are those of `columen_hal::aarch64::trap::Entry::Fault`. On arm64 the address is the one an abort was about and nought for every other fault, as the ABI says; an abort's status decides between a page, an alignment and a tag fault.

**A fault that is run again.** `entered` asks `Registers::may_be_stale` first. Where that names an access, it asks the tables with the lock held and hands `Enters::runs_again` the thread, the instruction, the address and the answer; the machine counts and bounds it (`trap::Retry`, C-SF-1). Any other entry but an interrupt hands it `None`, which ends the count. x86-64 names none.

**The trap page.** The kernel proper gets the address of the trap's instruction and its length (4), so an `SVC` that is not in the page is a fault. A dispatch of foreign traps (`AddressSpace.SetTrapPage` with an offset) is refused with `Unsupported` on arm64 until it is settled how the program learns where it came from.

**The first program** is built from `first::Boot`, which an architecture's `Booted` turns into; its file must be for that machine (`elf::Machine`). `tests/aarch64_first.rs` boots arm64's half on a host, builds the first program over arm64's tables and makes its calls and its faults.
