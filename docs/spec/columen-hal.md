# Columen: the hardware layer (design, before any code)

> **Research track. This does not change Atrium as it is built today.** Atrium ships on
> the FreeBSD kernel. Columen lives in `columen/` with its own scripts and gates (kernel
> spec §20).

Status: **design, reviewed once 2026-12-21 (one High and four Medium, all taken in below
and marked with their numbers; report in project files
`reviews/columen/2026-12-21-hal-design-review.md`). Nothing here is built.** It follows
`columen-core.md` (steps K1 to K5, all reviewed) and is the first part of Columen with
`unsafe` code, so it is put to the review thread before a line is written, as K5 was.
Kernel spec: `atrium-microkernel.md` §5 (entry, the lock), §7 (devices), §14 (boot),
§15 (hardware). Process: `columen-engineering.md`.

## 1. What is fixed already

`columen-core` is complete as logic: capabilities, memory, tables, threads, waiting,
cores and records. It reaches the machine through two traits and three entry points.

| from the core | what the hardware layer must give |
|---|---|
| `Mem` (load, store, zero a word by physical address) | the direct map, checked against the RAM map |
| `Hardware` (interrupt cores, forget, forget a space, the three IOMMU requests, load a top table, load and unload registers) | the processor and the IOMMU |
| `Boot` (untyped memory, device memory, core blocks, the key) | what the loader found |
| `Kernel::run`, `serve`, `retire`, `dispatch`, `yield_core`, `save_registers`, `tick`, `iommu_answered` | calls made by the trap path, the interrupt path and the idle loop, each under the lock |

The reviews left a list for this layer. Each item has a place below (§12 is the table).

## 2. Decision H-D1: the unsafe part is primitives only

Three crates, as the engineering document planned, with one rule added.

| crate | content | `unsafe` |
|---|---|---|
| `columen-hal` | everything about the hardware that is a *decision*: the format of ACPI tables and what is read from them, the memory map turned into untyped regions, control register and MSR values, the IOMMU's device table entries and commands, the interrupt controller's register values, the order of bring-up, the implementation of `Hardware` and `Mem` | forbidden |
| `columen-arch-x86_64` | the *primitives*: read and write a word of physical memory, a control register, an MSR, an I/O port; `invlpg`; `xsaves`/`xrstors`; the entry and exit stubs in assembly; the stack switch | the only place |
| `columen-boot` | the UEFI loader (§4) | its own ledger |
| `columen-kernel` | the binary: core, hal, one arch, the panic handler | forbidden |

`columen-hal` is written against a small trait `Cpu` that the arch crate implements with
its primitives and that tests implement with a recording mock. So the code that decides
*which* value goes into CR3, which bits a device table entry has, or in which order the
records are served, is safe Rust that runs on any host, with tests, planted faults and
the lockstep harness. The arch crate has no `if` that is a policy.

The rule for the gate: every `unsafe` block in the arch crate is one primitive (one
instruction, or one volatile access), has a `SAFETY:` comment and a row in
`columen/TRUSTED.md`; the gate counts them and compares with the ledger. The assembly
stubs are listed whole.

What this does not buy: a primitive used with a wrong value still breaks the machine,
and some wrong values break Rust's own rules too (a CR3 that unmaps the kernel's stack,
a store over the kernel's image). So the trait is not left as wide as the instructions
are (review, C-H-5):

- The arch crate's `Cpu` value is made by one `unsafe` constructor whose contract is
  written out (called once per core, on that core, after the loader's hand-over). The
  obligation is visible there, and `hal` stays free of `unsafe`.
- `write_cr3` does not take a number. It takes a `TopTable`, a value made only from a
  table that has the kernel's half (the core's `load_root`) or from the kernel's own root, so only a table that has the kernel's half in it can
  be loaded.
- `Mem` refuses, by one range check made from `BootInfo`, the kernel's image, stacks
  and page tables, the per-core blocks, and the IOMMU's device table and command
  buffer. The core never names those addresses; the check is for a wrong link.
- Beyond that the defence is the mock: the sequence of primitive calls for each
  `Hardware` method is asserted in host tests (§11).

## 3. Decision H-D2: x86-64 first, with what the two target machines have

Targets: Vaahana `x86-sys` and the R9700 box (AMD, Zen 5). The kernel refuses to boot,
with a line on the serial port, unless the processor has all of:

long mode with NX, 1 GiB pages, SMEP, SMAP, UMIP, global pages, `FSGSBASE`, `XSAVES`,
x2APIC, the TSC deadline timer with an invariant TSC, `RDTSCP`, PAT, and `RDRAND` or
`RDSEED`.

- **FRED is not used in the first version.** Zen 5 does not have it (AMD has said Zen 6 will). The entry is
  `SYSCALL`, with `IRET` out whenever the return is not provably safe for `SYSRET`
  (kernel spec §5.2). The entry code is behind one function of the `Cpu` trait, so FRED
  is a second implementation later, not a change of design.
- **PCID is not used in the first version.** Every change of CR3 flushes what is not
  global. This is the simple answer to the review's point on tags (C-K5b-5): there are
  none, so none is reused. The cost is a full flush at each switch between address
  spaces; measured at M1, and PCID comes back then with the rule "a tag is given out
  again only at `let_go` of the space" (C29).
- CR4, CR0 and EFER values are constants in `hal`, written once per core at bring-up and
  read back; a mismatch stops the boot. CR0.WP, CR4.SMEP, SMAP, UMIP, PGE, OSXSAVE,
  FSGSBASE on; EFER.NXE, SCE on. CET (shadow stack, IBT) is in the spec and is left for
  the step after M1, noted here so it is not forgotten.
- **Speculation between cells** (review, C-H-3). No PCID means a switch flushes the
  TLB; it does nothing for the branch predictors. Part of the boot constants and of the
  read-back check, per core: automatic IBRS on (AMD; enhanced IBRS on Intel when that
  is built), an indirect branch predictor barrier (IBPB) at every switch between two
  different address spaces, the return stack filled at the same switch, speculative
  store bypass disabled for every thread in the first version (a per-thread choice can
  come with measurements), and the processor's reported state for the return-predictor
  faults of its family (SRSO, Retbleed) read at boot: mitigated by the microcode and
  settings above, or the boot is refused with the reason on the serial port. SMT stays
  as kernel spec §5.3 has it. What is still not claimed is in that section too.
- **A program's number and the processor's guesses** (C-SP-1). An index out of a program's
  registers is compared with its table's size, and a processor may read with it before it knows how
  the comparison ends. So where the kernel turns such a number into a place (a slot of a CNode,
  an entry of a page table, a core, a vector, a group of devices, a level) the index is also
  cut by arithmetic (`within`, `columen-core/src/mem.rs`): a guess past the comparison reads the
  table's first place and nothing else. The words of a message are cut to its buffer's page in the same
  way, one by one, since a program says how many there are. A test holds that list of functions.
  The kernel is built without jump tables (`-C jump-tables=no`): a method's number would choose a word
  of one, and a guess past the check would jump where the word beyond it says. The image's build
  refuses a kernel that has one. What is not claimed: that no other branch in the kernel can be
  guessed wrong with some effect.
- PAT: entry 3 is uncached, for device frames (C30-3); the model's `Mapping.uncached`
  selects it. The PAT MSR value is one constant, the same on every core.
- arm64 is not designed here. The traits are meant to fit it (the `Hardware` trait has
  nothing of x86 in it); it gets its own document when x86-64 boots.

## 4. Boot

1. **`columen-boot`**, a UEFI application. It reads the kernel image and the root task
   image (in the first version both are inside the loader's own image), takes the memory
   map, the ACPI root pointer and 32 bytes from `EFI_RNG_PROTOCOL` if present, builds
   the first page tables, leaves boot services and jumps to the kernel with one
   structure, `BootInfo` (versioned, kernel spec §13.2).
   **As built (H2):** not the `uefi` crate, as first written here. The crate itself is
   MIT OR Apache-2.0 since 0.39, but it depends on `ucs2`, which is MPL-2.0 (found by
   the licence audit), and on procedural macros. The loader takes only the table
   layouts from `uefi-raw` (MIT OR Apache-2.0, two small dependencies, no code that
   runs) and makes its six firmware calls itself, each one unsafe block with its
   reason and a row in `columen/TRUSTED.md` (§10d).
   Measured boot (TPM, signed images) is in the kernel spec §14 and not in this step.
2. **The kernel's memory, all made at boot.** The kernel has no memory of its own after
   boot (kernel spec §3.2). From the RAM the map calls free, the kernel takes at boot,
   once: its page tables (the direct map of all RAM with 1 GiB and 2 MiB pages, its own
   image, the kernel's device registers), one stack of 16 KiB per core with an unmapped
   page below it, three small stacks per core for NMI, double fault and machine check,
   the per-core blocks of K5, the IOMMU's device table and command buffer, and the
   `BootInfo` copy. Everything else that is RAM becomes untyped memory for the root
   task. The list of what was taken is in the boot information the root task gets.
3. **The kernel's half of every top table.** The 256 upper entries of the kernel's top
   table point to tables made in step 2 and never change afterwards. When a `PageTable`
   becomes a top table (`MapTable` at the top) those 256 entries are copied into it
   (C-D4 said this was for this layer). Because the tables below never change, no top
   table ever needs to be updated later.
   **The kernel's half is not cleared when the table comes out** (review, C-H-1, High).
   Another core may still be in user mode with that table loaded, not having answered
   the record yet; its next interrupt or trap needs the kernel's half to reach the
   handler and the stack, and without it the machine resets.
   **As built (H0, 2026-12-21)**, simpler than first written here and with no new
   `Hardware` method. Boot gives the core the address of 256 words, the kernel's half
   as the hardware layer made it (`Boot.kernel_half`; refused if it overlaps untyped or
   device memory). `MapTable` at the top of an address space copies them into the
   table; the core copies words and knows nothing of their format. A table keeps the
   half when it comes out, however it comes out, and for as long as it is installed
   nowhere. It is taken away in one place only: `MapTable` of that table anywhere but
   at the top of an address space (below another table, or as the top of a DMA
   domain). That call is `Busy` while any record names the table, so when it clears
   the half every core has answered and none has the table loaded. There is no
   clearing at `let_go` and none in a removing call, so the reviewer's second edge (a
   thread taking out the top table its own core runs from) cannot arise: the core
   loads the kernel's root at the exit of that call and the table is untouched.
   Whether a table has the half is said by the kernel's own word beside entry 256,
   which a table that is a top table or installed nowhere uses for nothing else. The
   model has the same flag on a table (`kernel_half`), set and cleared at the same
   places, and the joined model's `check` fails with `NoKernelHalf` if a core has a
   table loaded without it. The lockstep harness compares the flag and all 256 entries
   after every step, and checks the entries of whatever each core has loaded. Test
   `a_top_table_keeps_the_kernels_half_until_it_goes_in_elsewhere`; five planted
   faults (cleared where a table is cut loose, where a space is destroyed, not cleared
   below a top, not cleared for a DMA domain, not given), all found.
   A table's memory that goes back to its untyped object with the half still in it is
   zeroed by the next `Retype`, like all memory.
   The kernel is mapped but not readable in user spaces, as kernel spec §5.3 says for
   processors without Meltdown. The boot check for that is the CPUID/`ARCH_CAPABILITIES`
   bit; a vulnerable processor is refused in the first version (no trampoline yet).
4. **Devices blocked first.** Before interrupts are on and before the root task exists,
   the IOMMU is on with every device table entry valid and blocking (§9).
5. **The root task** is an ordinary first cell: the kernel calls `Kernel::boot`, makes
   its CNode, thread, address space and tables with the same functions a `Retype` uses,
   maps the image (sealed, executable where the image says so), puts all untyped and
   device capabilities and the control objects into its CNode, and dispatches it on the
   boot core. Other cores idle until the root task makes threads for them.

## 5. Entering and leaving the kernel

- One kernel stack per core; the kernel runs with interrupts masked and never sleeps
  (kernel spec §5.4). An entry saves the thread's registers into the thread object
  (through `Mem`, like everything else), takes the lock, calls into the core, releases
  the lock, and returns to whatever thread the core runs then.
- **`SYSCALL` only from the trap page.** The return address the processor saved must lie
  in the trap page registered for the address space; otherwise the entry is a fault
  message, or with trap dispatch on, a resume at the registered entry (kernel spec
  §5.2). `SetTrapPage` is in the ABI and not in the core yet: it is built with this
  step, model first.
- **A call that was not made is made again** (C-K5b-5, C41-1). When `run` answers
  `Ran::Stopped`, nothing is written to the thread's result registers and its saved
  instruction pointer is put back to the trap instruction. When the thread next runs,
  it traps again. A test with the mock asserts that `Stopped` writes no result
  register. As the review asked (its answer to question 4): the pointer is moved back
  only for an entry that the stub recorded as "`SYSCALL` from the trap page", never by
  looking at the bytes before the return address. A trap from elsewhere that trap
  dispatch sends to the registered entry is not a kernel call: the redirect is made
  under the lock after the check that the thread still runs, and for a stopped thread
  the saved state is left as it was, so the foreign trap happens again.
  `SYSCALL` overwrites RCX and R11, so no argument of the ABI travels in them: the
  register assignment for x86-64 goes into `columen-abi` with a test for that, or a
  call made again would read garbage.
- **Register state a user can set** (review, C-H-2). `Thread.WriteRegisters` and the
  registers a thread starts with are a set of validated fields, never an image copied
  into the save area: the instruction and stack pointers canonical; the flags masked
  (I/O privilege 0, nested task, virtual 8086 and resume cleared, interrupts on);
  segment selectors fixed by the kernel; no debug registers in the first version (the
  class of the `MOV SS` debug exception); and the extended state written by the kernel
  into an area it formatted itself, so that its header (which components are present,
  the compacted format) is never a user's bytes. Otherwise `XRSTORS` faults in the
  kernel, and the rule below would let a thread's owner stop the machine. A fault of
  `XRSTORS` on the way out to a thread is handled anyway: it suspends that thread with
  a fault message and is the one kernel-mode exception that is not a kernel bug.
  As the review asked: the recovery is an exception-table entry for that one
  instruction and no other (any other fault in the kernel still stops the machine);
  after it the core's registers are a mix of two threads, so the first thing done is
  to load the initial state from an area of the kernel's own and to record that the
  core has nobody's registers (nothing is saved back, nothing reaches the next
  thread); and if it happens under the lock (a dispatch), the core's block is made
  consistent before the lock is released. Planted fault: the recovery without the
  reload must show the first thread's state in the mock.
- **The mask of `XSAVES` and `XRSTORS` is always everything enabled** (XCR0 and the
  supervisor states), one constant; a test with the mock asserts it for every save and
  restore, since a narrower mask leaves the last thread's wide registers to the next.
- **Out by `IRET` always in the first version.** It needs no argument about canonical
  return addresses and none about the stack segment attributes that `SYSRET` leaves
  wrong on AMD processors. `SYSRET` is a measured optimisation for M1, with both
  points to answer then.
- **NMI, machine check, debug and double fault** have a stack each per core (IST). They
  take no lock and print nothing under one. An NMI is either the stop request of
  another core or unexpected, and both end in "stop this core"; a machine check stops
  every core by sending them that NMI. A second one arriving while the first is
  handled finds the core already stopping and returns to the halt loop; the handlers
  are written to be entered twice on the same stack at their first instruction (they
  do not return to what they interrupted). Review, question 2: with that, the lock has
  no deadlock, and a core spinning for it with interrupts masked is still reached by
  the stop request.
- **`swapgs`.** The kernel is entered from user mode by `SYSCALL`, interrupts and
  exceptions, and from kernel mode only at one place: the idle loop, which runs with
  the kernel's GS base. NMI and machine check use their own stacks and read the GS base
  MSR to decide, never the saved privilege level. With `FSGSBASE` on, user code can set
  its GS base to anything, so no path trusts it.
- Exceptions in the kernel (page fault, general protection, double fault) are a kernel
  bug: print the registers on the serial port and stop every core. No recovery in the
  first version.
- **Registers of the floating-point unit** are switched eagerly at `load_registers` and
  `unload_registers` with `XSAVES`/`XRSTORS`. No use of CR0.TS: a core never runs a
  thread while another thread's registers are loaded, which is the rule the harness
  already checks, and the lazy scheme leaks on some processors. The model's "registers
  stay on the core" then means: they stay while the core idles or runs the kernel.
  XCR0 is x87, SSE, AVX and AVX-512 where present; the save area (up to about 2.7 KiB)
  is part of the thread object, whose size grows for it. AMX is left off.

## 5a. The trap page (design note, before code)

What the kernel spec fixes (§5.2, §3.6): one sealed, executable page of trap stubs
per address space, registered once; a trap from elsewhere is a fault, or with trap
dispatch on, a resume at a registered entry; nothing else is ever mapped at the
page's address. What it leaves open is how the page is named, what is stored, and
who checks what. This note settles those. It is built model first.

- **The call names a mapping, not an address.**
  `AddressSpace.SetTrapPage(space, frame, dispatch)`: `frame` is a capability to a
  4 KiB frame that is sealed and that this very capability maps executable into
  `space` now. The address is read from the capability's mapping record. So there
  is no address argument to validate, and nothing else can be at that address when
  the call is made. Rights: WRITE and REVOKE on the space, READ on the frame. The
  registration is for good and cannot be taken back, so it needs the owner's right
  ("a call needs what its effect needs"; the review's answer). It costs a maker
  nothing: it registers before it hands out copies with WRITE, and the copy a thread
  holds in its own slot never has REVOKE.
- **What the address space keeps**: the address; the frame as object and birth stamp;
  whether dispatch is on and its offset in the page. Four words of the address space
  object, zero until set. A frame made later from the same memory has another birth
  stamp and is not the registered frame.
- **Once.** A second call is refused (`AlreadyBound`) whatever it names. Nothing
  clears the registration; it ends with the address space object (Retype zeroes).
  Whoever makes a cell sets the page before the cell's first thread runs. A cell
  that is given its own space capability with nothing set could register a page of
  its own making only if it can also make sealed executable memory, which takes a
  ticket or a bound grant; a maker that sets the page first closes that too.
  Unmapping the page or deleting the frame's last capability leaves the address
  space with no traps for good; anyone with WRITE on the space could harm it as much
  in other ways.
- **The address stays the page's.** `Map` whose range overlaps the registered page
  (an overlap of ranges, not equal addresses: review finding C-TP-1) is refused (`MappingConflict`) unless the frame is the registered one (object and
  birth stamp) and the access is executable. A 2 MiB frame over the address is
  therefore refused too. `MapTable` is not refused: a table goes in empty (§3.6), so
  it brings no mapping to the address, and a table above the address is needed to
  map the page at all. (The kernel spec's "`Map` and `MapTable`" is corrected to
  `Map` in the same change.) Since the frame is sealed, the bytes at that address
  are the same for the life of the space, or there are none.
- **Losing the mapping** is as §3.6 says: the address space then has no place to
  trap from. A core that has not answered the removal's record may still run the
  page; the record holds the frame until then, so it runs the same bytes.
- **The check at entry** is the core's, so lockstep sees it:
  `Kernel::judge_trap(core, at, length)` under the lock, after the check that the
  core's thread still runs (`Ran::Stopped` comes first, C41-1). `at` is the address
  of the trap instruction, which the entry stub computes from the saved return
  address and the fixed length of the instruction it was entered by; the whole
  instruction must lie in the page of the address space the core runs: with the page
  at `A`, `A <= at` and `at + length <= A + 4096`. A `SYSCALL` whose first byte is
  the last of the page before, or whose second byte is the first of the page after,
  is not from the page: the attacker maps the neighbour (C-TP-1). Answers:
  `Call` (go on to decode the call), `Dispatch(entry)` (dispatch is on and the trap
  came from elsewhere: resume the thread at `entry`), `Fault` (deliver
  `TrapOutsideTrapPage`). An address space with no page set answers `Fault` to every
  trap: nothing runs kernel calls by default. The check compares addresses only; it
  does not walk the tables, because of the rule above.
- **Dispatch** (MK-D13) is the third argument: off, or on with an offset below 4096
  into the page. It is fixed with the page, so "off unless the manifest asks" is the
  maker's choice and cannot be turned on later by the cell. On x86-64 the redirect
  writes only the instruction pointer: `SYSCALL` has already put the trapping return
  address in RCX and the flags in R11, which is what the personality library needs,
  and no other register is touched. arm64 needs a place for the return address
  (`SVC` overwrites no register) and is decided with the arm64 layer. *As built (2026-12-29):* `dispatched` in
  `kernel/src/call.rs`, after the core has judged the trap and the thread still runs; the way back is `IRETQ`, which
  restores all registers (`SYSRET` would not: it takes the address and the flags from RCX and R11).
- **No other way in.** A `SYSCALL` made in 32-bit mode enters at another address
  (`CSTAR`), which is a stub that raises the fault; the kernel's descriptor table has
  no 32-bit user code segment, so no thread gets there by a far jump either.
  `SYSENTER` and `INT` to a vector that is not an exception fault in the processor.
- **What the page holds** (C-TP-2): every pair of bytes `0F 05` in the page is an
  entry the kernel accepts, wherever it lies, in an immediate too. The page holds
  only the stubs, and the build of the library that supplies it fails when the pair
  occurs anywhere but as a stub's own instruction (on arm64, any `SVC` word that is
  not a stub's). Binding each method to an offset in the page, as OpenBSD binds call
  numbers to call sites, is left for later.
- **Refusals**: `WrongKind` (not a frame and an address space; a device frame),
  `NoRights`, `BadArgument` (an offset out of the page; a frame of more than 4 KiB),
  `AlreadyBound`, `NotSealed`, `NotMapped` (not mapped executable into this space by
  this capability, or the walk from the space no longer reaches the entry).
- **Model.** The capability model has no addresses, so it carries the registration
  (frame, birth stamp, dispatch) on the space object, `State::set_trap_page` with
  the refusals above, and two rules for the enumeration: a registration never
  changes while the space object lives, and the registered frame was sealed when it
  was set. `Joined` gets a step "the thread a core runs traps, from the page or
  from elsewhere" with the three answers, taken after the stopped check. The address
  rule is the kernel's alone: written tests in the core (another frame, the same
  frame readable, a 2 MiB frame whose range holds the address but does not begin
  there, a trap that begins one byte before the page and one that ends one byte
  after it, the registered frame again after
  an unmap, a new frame from the same memory), and in lockstep a check after every
  step that the entry at a registered address is empty or maps the registered frame
  executable.
- **Planted faults**: second call accepted; unsealed frame accepted; address taken
  from an argument and not the record; birth stamp not compared at `Map`; large
  frame over the address accepted; judgement before the stopped check; no page
  answers `Call`; only the first byte of the instruction checked; only the last;
  equal addresses in place of overlap at `Map`; WRITE alone enough to register;
  dispatch offset not bounded. With the entry stubs (H3): the 32-bit entry reaching
  the call path.

**As built (H0).** Model: `State::set_trap_page`, the registration on the space
object (`ObjView.trap`), invariant `TrapPage`; `KernelCall::SetTrapPage`,
`JoinStep::Trap { core, from_page }` with the answers `TrapCall`, `TrapDispatch`,
`TrapFault` (and `Fault` for a stopped thread, as for a call); the enumeration has
the call with its own step rules and, for every step of every call, "a registration
is made by this call only and never changes while the space is the same object".
Kernel: `Kernel::set_trap_page` and the check in `Kernel::map` (`core/src/frames.rs`),
three words at the start of the address space's body (`layout::space`, read back
strictly by `Header::trap_page`), `Kernel::judge_trap(at, length)` for use inside
`Kernel::run`, which has made the stopped check by then: called outside a call it is
a fault. The check in `map` comes after "no table there" and "entry taken", so those
answers are as before. Lockstep: the registration compared after every step and
against what it was when made; every mapping the walk from a space reaches over a
registered page must be the page itself, to be run; the harness asks the kernel for
the page's address with other frames every other time it comes up and expects the
refusal; cores trap from eight places in and around the page. Written tests
`nothing_but_the_trap_page_is_ever_mapped_at_its_address`,
`a_trap_is_a_call_only_when_all_of_it_lies_in_the_trap_page` (lockstep),
`a_trap_page_is_registered_once_by_the_owner_and_is_a_sealed_mapped_page`,
`a_trap_page_is_one_page`, `a_trap_is_a_call_only_from_the_page_its_space_registered`
(model). Not built here, because it is the entry stubs' (H3): the 32-bit entry, and
moving the instruction pointer for dispatch.

The review of this note (2026-12-21) found nothing High; its points C-TP-1 (Medium:
whole instruction inside the page, overlap not equality, no 32-bit entry) and
C-TP-2 (Low: stray instruction bytes in the page) and its answer on rights are
taken in above.

## 5b. Step H3: traps, the root task and its boot information (design note, before code)

For review as a whole, before code. §5 and §5a decided the rules; this says how each
is built, in which crate, and how it is checked. Nothing here is built.

**H3-1. The kernel's own mappings.** H2 keeps the loader's tables and adds nothing.
H3 needs to add three things to the upper half, so the kernel gets a table builder at
run time: `paging` over pages taken from free memory at boot (a fixed count, taken
before the blocks are cut, listed in what the kernel took). It maps only into one
region of its own, the gigabyte below the stack's (`0xffff_fffe_c000_0000` on), which
`check_half` learns as a third place with its own rules, all of it never executable:

- *Stacks with guards (closes C-H2-4).* Per core: the call stack of 16 KiB and three
  IST stacks of 8 KiB (NMI, double fault, machine check, debug). **The debug
  exception has its own stack** (review of this note, C-H3-1, High; the note first
  had none, on the grounds that users have no single step, which is not the
  kernel's to say): a user sets the trap flag with `POPF` and executes `SYSCALL`;
  the single-step trap is then taken at the first instruction of the entry stub, in
  ring 0, with the user's stack pointer and GS base still loaded (`FMASK` clears the
  flag only for what follows). Without a stack of its own the processor would push
  the frame at the user's stack pointer. The handler: a debug exception from kernel
  mode whose instruction pointer is inside the entry stubs before the stack switch
  (a range of two symbols), or one with only the single-step bit in DR6, clears the
  trap flag in its frame and returns; from user mode it is a fault message like any
  other; anything else stops the machine. `INT1` (`ICEBP`), which ignores a gate's
  privilege level, takes the same path. To confirm against Intel's and AMD's text
  when it is built; the stack and the handler stay either way. Each stack has an
  unmapped page below and above. The boot stack of the loader is left after the
  switch to the boot core's call stack and its pages are never used again (loader
  data, not free). The frames are from free memory at boot and stay the kernel's.
  The 16 KiB check of C48-3: the image script fails the build if any function's
  frame in the kernel image exceeds 4 KiB (from `-Z emit-stack-sizes` or the
  disassembled prologues), and the smoke run prints the deepest use of the boot
  core's call stack found by a fill pattern.
- *The firmware's tables where the map does not call them memory* (review of
  fdf4732). A read-only, never-executed, cached window used by the `Firmware` reader
  only, never part of the direct map or of `Ram`. A page is mapped into it on demand
  when a table's header or body is read, and only if the firmware's map calls that
  page reserved, ACPI or ACPI NVS, and it lies in no range the kernel owns (APIC,
  IOAPIC, IOMMU registers, ECAM) and in none the map calls a device's. Only the
  extents the root pointer and the root table name, each table at most 1 MiB as now.
  The window is unmapped before the root task's first instruction; what the root task
  needs of the tables it gets as frames (H3-7). Planted fault: a table pointer into a
  device's registers must be refused and nothing mapped.
- *No APIC window*: x2APIC is by MSR (§8). The uncached window is H5's, for the IOMMU.

**H3-2. GDT, TSS, IDT** (hal decides every word, arch loads). The GDT has the null
entry, kernel code, kernel data, user data, user code (the order `SYSCALL`/`IRET`
need), and the TSS; one per core, in the core's own memory. The TSS holds the call
stack for entries from user mode, the three IST stacks, and an I/O map base beyond
its limit: no thread has any port. The IDT is one for all cores, read-only once
built: **every gate has privilege level 0**, so a user's `INT n` is a general
protection fault and becomes a fault message; vectors 2, 8 and 18 use their IST
stacks; all 256 vectors are present and lead to a stub that pushes its vector, so
nothing arrives unnamed. Checked on the host: the tables as words (hal tests), the
gate and descriptor formats against written-out examples from the manuals.

**H3-3. `SYSCALL` and the ways in.** `EFER.SCE` on; `STAR` for the selectors above;
`LSTAR` = the entry stub; **`CSTAR` and the `SYSENTER` MSRs = a stub that makes a
fault message** (32-bit `SYSCALL` and `SYSENTER` reach no call path; with no
compatibility-mode code segment in the GDT a thread cannot be in that mode at all,
and the stub is the second line); `FMASK` clears interrupts, direction, trap and
alignment-check flags. Each MSR is written by hal's list and read back, like the
control registers. **Out by `IRET` always.** `swapgs`: entries from user mode by
`SYSCALL` swap always; **every entry that can come from kernel mode (interrupts,
exceptions, NMI, machine check, debug) decides by reading the GS base** (`RDGSBASE`,
which the feature check requires) against the core's block address, never by the
saved privilege level, and restores what it found (review C-H3-3: the saved level is
wrong in the windows of the stubs where the kernel runs on the user's GS base, and
"no exception can arrive there" should be a defence, not an assumption). The final
`IRET` has an exception-table entry like `XRSTORS`: a fault there prints and stops
cleanly on the kernel's GS base. Planted fault: an `IRET` with a bad stack segment
must not run kernel code on the user's GS base.

**H3-4. The entry stubs and the trap.** The stubs are assembly in the arch crate,
each a row in the ledger, built so that the hal can be tested without them: a stub
saves the general registers into the thread's register area (the address is in the
core's block, reached by GS), switches to the call stack, and calls one safe function
of `columen-kernel` with (core, kind, vector, error code). Everything after is safe
code over `Machine`: for a `SYSCALL`, the saved return address and the instruction's
length (2) go to `Kernel::judge_trap` inside `run`; `Call` runs the call, `Dispatch`
writes the entry into the saved instruction pointer, `Fault` makes the fault message
(§10zc).
**`Stopped` rewinds the saved instruction pointer by 2 only when the stub recorded
"`SYSCALL` from the trap page"** in the entry kind, and writes no result register; an
interrupt or exception that finds the thread stopped changes nothing in its saved
state. **`Dispatch` writes the instruction pointer only when `run` returned `Done`.**
The trap page's build check (C-TP-2): the stub page is assembled from a list and the
build fails if the bytes `0F 05` occur anywhere but at the listed offsets.

**H3-5. Registers a user sets.** `Thread.WriteRegisters` and the registers the root
task starts with go through one hal function over validated fields: instruction and
stack pointer canonical and in the user half; flags = (given & the arithmetic and
direction flags) | interrupts on | bit 1; selectors the kernel's constants; FS and GS
base canonical; no debug registers. The extended state area is formatted by the
kernel (compacted header for the one mask, `XCR0` | supervisor states), never copied
from a user: a user's values are written into the fields of a formatted area.
`XCR0` is set at boot to x87, SSE, AVX and AVX-512 where present, read back, and the
size CPUID reports for it must fit the thread's 4 KiB area or the boot stops.
**`XRSTORS` on the way out is the one recoverable kernel fault**: one exception-table
entry (the instruction's address, in the arch crate, a single symbol the handler
compares with), and the recovery is to load the initial state from the kernel's own
area, mark the core as holding nobody's registers, suspend the thread with a fault,
and leave by the dispatch path. Any other fault in kernel mode prints the registers
on the serial line and stops every core. Planted faults: recovery without the
reload; a second address accepted by the table.

**H3-6. The root task.** The loader carries a second image, the root task's ELF
(first version: a test program of a few pages that makes calls and prints through a
debug call that exists only in smoke and test images). After `Kernel::boot` the
kernel builds the first cell **with the kernel's own calls, as a caller with the
root CNode**: `Retype` for a CNode, an address space, tables, a thread and frames;
the image's bytes are written into frames through `Ram` before they are mapped;
`Seal` on the code and read-only frames; executable mappings through an exec ticket
from the boot ExecGrant, which is the only way anything becomes executable. **The
trap page is made the same way and registered with `SetTrapPage`, the same code
path every later cell uses**: a 4 KiB frame holding the stub page's bytes (which the
kernel image carries, built by the check of H3-4), sealed, mapped executable by a
ticket, then registered with the dispatch offset. No special case in the core. Then
`SetSpace`, `SetRoot`, `WriteRegisters` (H3-5), a SchedContext from the SchedControl,
`Resume`, and `dispatch` on the boot core. What is built this way is compared in the
host test with the same sequence run on the lockstep harness's kernel: the same
calls, the same answers.

**H3-7. The boot information.** One or more **sealed, read-only frames whose
capability is in the root CNode**, mapped read-only at an address passed in a
register at the first instruction; not kernel memory the root task reads. Layout in
`columen-abi` (a version and a size first, every table with a count and an entry
size, so a newer kernel can add fields): for each block of memory its base, size
and slot; for each range of device memory its base, size, slot and what it is (PCI
segment, bus, device, function and BAR, or "platform": none are handed out before
H5, the table is there and empty); the ECAM ranges and their slots (H5), which
devices each IOMMU stands before, aliases, the ranges firmware asks to keep mapped;
the processors with their APIC ids in the kernel's numbering; the TSC frequency
(CPUID leaf 0x15 or 0x16, else "unknown", never a guess); the framebuffer as a
device range (H5); **32 bytes of seed for the root task, the second half of the
firmware's bytes mixed with two fresh numbers from the processor, never the kernel's
key and not derived from it** (review C-H3-2: no input may feed both. The loader
asks the firmware for 64 bytes; the hand-over carries them as `kernel_seed` and
`task_seed`, four words each; the kernel's key uses `kernel_seed` and its own two
processor numbers only, as built in H2; the root seed uses `task_seed` and two
further processor numbers drawn after the key's, each checked against all earlier
ones. A test changes each input word and asserts it moves exactly one of the two); what the kernel took (bytes and why); bytes lost to
no block. The ACPI tables the root task needs are given as frames with read-only
capabilities over the reclaimable ranges; NVS and reserved ranges are not given in
v1 (the root task gets the list of what exists and cannot map it).

**H3-8. What is checked where.**
- *Host*: every table and value above as words (hal tests); the trap judgement
  already (K, §5a); the first cell's construction against the lockstep kernel.
- *The mock machine's sequences that become lines of a boot*, printed by a test
  image as `COLUMEN-TEST name ok|FAILED` and read by the smoke script, with a count
  it must reach: (1) a call from the trap page returns its result; (2) `SYSCALL`
  from outside the page is a fault and not a call; (3) `INT 0x80`, 32-bit `SYSCALL`
  where the emulator allows making one, and a privileged instruction are faults;
  (4) dispatch writes the instruction pointer only after `Done` (a trap from outside
  with dispatch on arrives at the registered entry with the trapping address in the
  agreed register); (5) the top table is loaded before the old one is released
  (CR3 read at the two points of a space switch between two test spaces, S1, idle,
  S2: the kernel-only root is loaded while idle); (6) a stopped call is made again
  (needs a second core: H4, listed here so it is not lost); (7) a guard page stops
  the machine with the double-fault line and does not silently corrupt (a test image
  that recurses in the kernel behind a test-only call); (8) the user cannot read or
  write a kernel address, a guard page, or the boot information writably.
- *Planted faults* as before, plus the two of H3-5 and one each for: a gate with
  user privilege, `FMASK` without the interrupt flag, the I/O map inside the TSS
  limit, a rewind for an entry that was no `SYSCALL`.

**Order of building.** (a) run-time table builder, stacks with guards, GDT, TSS,
IDT, a fault in the kernel prints and stops: closes "a fault resets the machine";
(b) `XCR0`, the register area, `WriteRegisters`; (c) `SYSCALL` MSRs, stubs, trap
page build check; (d) the root task and boot information; (e) the firmware window.
Each a push with the gate and a smoke run, and a run on Vaahana at (a) and (d).

**Settled with the review (2026-12-22).** (i) The debug call for test images is a
trap number that only smoke and test images compile in; the image script refuses it
in an ordinary image, like the smoke words. (ii) Until fault endpoints exist a fault
suspends the thread; the line about it is printed only by smoke and test images
(C-H3-4: a line per fault under the lock with interrupts off would let a cell that
faults in a loop hold the lock for a millisecond per eleven characters). (iii) Cores
are numbered in the MADT's order with the boot core first, the APIC id beside each
index in the boot information, and H4 keeps that order. The review's findings on
this note: C-H3-1 (High, the debug stack), C-H3-2, C-H3-3, C-H3-4, all written in
above; a ninth test line is added: (9) a user sets the trap flag, makes a call, and
the call returns normally.

## 5c. Step H4: more processors (design note, before code)

What H3 left: one core runs, the others have stacks and tables and load
nothing. The kernel is one `Kernel` on the loader's stack, reached by one
`&mut`. This step starts the other processors, puts the lock of §6 in, and
makes the serve interrupt real. No scheduler: a core runs the thread it is
given.

**H4-1. What is shared, and how it is reached.** Three kinds of state:

| state | whose | where | reached by |
|---|---|---|---|
| `Kernel<Ram<Direct>>`, the serial line, the first cell's facts | all cores | pages taken at boot (`Why::Cores`), no longer the loader's stack (C-H3a-3) | only through the lock's guard |
| `Machine<Core>` (what is loaded, learned, refused; the registers of the thread that entered), the test image's `expected` | one core | that core's own pages | the core itself, through its context word |
| what the boot found (`Facts`) | all, read-only | with the shared state | a shared reference, made before the second core starts |

The context word above each core's call stack (C-H3c-6) points to that
core's own state, and that holds a pointer to the shared state. There is no
`&mut Kernel` outside the guard (C-H3c-7): the image has
`Shared::lock(&self, core) -> Guard`, the guard derefs to the kernel and the
serial line, and dropping it releases. The one unsafe step, a `&mut` from
the pointer while the lock is held, is in the architecture crate beside the
lock, with the lock's algorithm in `columen-hal` and tested on the host with
real threads. The kernel's image keeps no writable data, as now.

**H4-2. The lock.** A ticket lock: one word, two halves (next ticket, now
serving), `lock xadd` to take a ticket, `pause` until served, an add to
release. Interrupts are off whenever the kernel runs, so a holder is never
interrupted except by an NMI or a machine check, both of which stop the
machine. `hal::lock::Ticket<W: Word>` holds the algorithm over a trait for
the atomic word; the host test runs it on `AtomicU64` with 8 threads, counts
that the protected counter never tears, and that tickets are served in the
order taken. Taking the lock **serves first** (§6): the guard is only handed
out after `Kernel::serve(core)`.

**The wait is bounded and loud.** A core that spins for the lock longer than
a bound (1 second by its time counter, far above any locked section
measured) stops the machine with a line naming the ticket it waited for and
the one being served. A SIGKILL is a bug report; so is a core that never
gets the lock.

**H4-3. Which processor is this (C-H3d-13).** Every core reads its x2APIC
identifier from the processor (MSR 0x802) and looks it up in the list the
firmware gave; its index there is its number, as the boot information
already says. The boot core does this before it makes anything per core,
and stops if it is not listed. Until now it assumed it was the first.

**H4-4. Starting a processor.** One at a time, by number, never by
broadcast (§9: one the firmware does not list stays asleep).

1. *The page it wakes on.* One page below 1 MiB, taken from free memory
   before the blocks are made (`Why::Processor`), and a start table of four
   pages: a top table with the kernel's half and one entry that maps that
   page at its own address, to run and nothing else beside it. The code for
   it is in the architecture crate (16-bit, then 32-bit, then 64-bit, at
   most 256 bytes), copied in with four numbers: the start table, the
   kernel's own top table, the entry in the image, and the core's number.
   A waking processor turns on what it must for long mode (PAE, EFER.LME
   and NXE, paging), jumps to the image through the start table, loads the
   kernel's own table there, and takes its call stack from its number. From
   then on it is in Rust.
2. *The sequence.* x2APIC: INIT to the one identifier, 10 ms, start-up with
   the page's number, 200 µs, start-up again. Then the boot core waits for
   the word the new core writes, up to 100 ms. Times are by the time
   counter, whose rate is measured first (H4-6).
3. *What the new core does before it says it is there*, on its own stack
   with its own `Core`: checks that it has every feature the boot core
   required (`features::missing`, the same list) and the same page
   attribute table, sets the control registers and reads them back
   (`features::control::apply`), turns the extended registers on with the
   boot core's mask and compares the sizes, loads its segment, task and
   interrupt tables (written at boot), writes the registers of the ways in,
   turns its x2APIC on with the spurious vector and every local vector
   masked, sets the speculation controls the boot core set. Anything that
   differs: it writes why into its word and halts for good, and the boot
   goes on without it, said on the serial line.
4. *Then*, under the lock: `Kernel::start_core(n)` first, before any other
   call (the rule from 71fac2b). Then it idles: `sti; hlt`.
5. *A processor that does not answer* is sent INIT again and left out. When
   every listed processor has been tried, the page's code is overwritten
   with a loop of `cli; hlt` and the page and the start table stay the
   kernel's: a processor that wakes late for any reason halts.

Until a core has started, the boot core answers for it
(`serve_for_unstarted`), as now.

**H4-5. Interrupts in this step.** Three vectors beyond the faults: serve
(`SERVE_VECTOR`), spurious, and nothing else; the legacy controllers are
masked at boot (ports 0x21 and 0xa1) and every I/O interrupt controller
entry is masked. The serve handler acknowledges (MSR 0x80b), takes the lock,
which serves, releases, and returns: from a program, by the way out as any
entry; from idle, to the idle loop, which then looks whether it has been
given a thread. No timer yet: nothing preempts a program, and a program that
spins holds its core. That is a hole a test image can live with and a
product cannot; the timer and `Kernel::tick` come with the scheduler.

**H4-6. The rate of the time counter.** From CPUID leaf 0x15 where it has
all three numbers (Intel). Otherwise measured against the ACPI power
management timer (3.579545 MHz, its port from the FADT, 24 or 32 bits by
the FADT's flag) over 50 ms, twice, and refused if the two differ by more
than one part in a thousand. No HPET in this step. A machine with neither
does not start further processors and says so. The measured rate goes into
the boot information in place of 0, marked as measured.

**H4-7. Giving a core a thread.** There is no scheduler and this step adds
none. `Thread.Resume` on a thread whose scheduling context names another
core leaves a note for that core in the shared state (one slot per core:
the thread's object and its birth stamp) and sends it the serve interrupt.
The core, when idle and after serving, takes the note and calls
`Kernel::dispatch`, which already refuses a thread that cannot run, has no
space, or is loaded elsewhere; the birth stamp is compared under the lock
before the header is used, so a thread deleted in between is not looked at.
A second resume for a core that still has a note replaces it. This is the
smallest thing that lets a test program run code on another core, and it
is to be replaced by the scheduler, not grown.

**H4-8. A call that waits.** `Ran::Waiting`: the core drops the lock and
loops, taking the lock (which serves), trying `retire`, dropping it,
`pause`, as §6 says. The loop is bounded like the lock's wait, and loud.
With more than one core `Ran::Stopped` can now happen (a thread suspended
from another core between its trap and the lock): the entry is made again
from the instruction, as §5 says and as nothing has yet tested (H3-8 point
6).

**H4-9. Stopping with more than one core.** The core that stops claims a
word (compare and exchange); if it gets it, it sends every started core an
NMI and prints. A core that takes an NMI while the word is claimed halts
without a line. A core that stops and finds the word claimed halts too. So
one stop is one report, and the serial line, which is otherwise used only
under the lock, is written without it only by the one core that holds the
word.

**H4-10. Stacks.** Unchanged: the entry from a program on the call stack,
the four others at 8 KiB. The serve interrupt arrives on the call stack
(from a program) or on the idle core's call stack; its depth joins the
check's report as an entry of its own, at most half the stack as the others.

**What is measured** (not product numbers under an emulator): the longest
locked section of one call of `STEPS` = 32 steps, the lock's wait with 2, 4
and 8 cores taking it in turn, the time from the interrupt command to the
other core's answer. On the Ubuntu machine under KVM and Vaahana; under TCG
only that it works.

**What is tested.** Host: the lock (threads), the start page's numbers and
tables (`paging` walks: the page runs at its own address and nothing else
is below the kernel's half), the PM timer arithmetic with wrap at 24 bits,
the start sequence against a recorded processor (order of the commands and
the waits), a core that reports a difference is left out, the note for
another core with a thread deleted in between. Image, smoke boot with 3
processors: all three say they are there, each by its own identifier; the
test program resumes a thread on core 1 and on core 2 and each says its
line from there; an unmap while the other core runs the thread makes that
core serve before the call returns (the K5 scenario, on real cores); a
thread suspended from another core between trap and lock is entered again;
a smoke image whose second core is made to lack a feature boots with two;
a smoke image that takes the lock and never releases stops with the lock's
line. Planted faults for each.

**What this step does not do.** No timer, no preemption, no scheduler, no
idle states beyond `hlt`, no hot-plug, no starting of processors the
firmware does not list, no per-core measurement of anything a product would
quote. The IOMMU is still off (H5), so the hole of §9 between boot and H5
stays as it is.

**The review of this note (2026-12-22, no High): what it adds.**

- *H4-7 is a test image's only.* The note for another core is compiled
  out of an ordinary image, as the test traps are, and the image script
  refuses an ordinary image that has it. The scheduler replaces it. The
  lockstep run claims nothing about it.
- *C-H4-1 (Medium): a serve can stop the thread it interrupted.* Serving
  may answer a record that stops this core's thread: the core then runs
  nothing and has the kernel's own table loaded. So after the guard is
  dropped, on every way out of the kernel and not only after calls, the
  core looks at what it runs; if nothing, it goes to idle and never
  returns to the program. Planted fault: return after a stop. Image test:
  core 1 suspends the thread that spins on core 2, and core 2 idles.
- *A processor left out, or late, is sent INIT* and stays unstarted for
  good, so that the boot core's `serve_for_unstarted` answers for it. INIT
  leaves it waiting for a start-up with nothing running; `hlt` could be
  woken. A core that fails its checks does so before it loads its own
  segment, task and interrupt tables.
- *The bounds of H4-2 and H4-8 are 1 second on a machine and 10 seconds
  under a hypervisor* (CPUID leaf 1, ECX bit 31), where a processor can be
  taken away for longer than that by the host; the boot says which.
- *C-H4-2 (Low): the PM timer only by port.* The FADT's extended address
  for it may name memory; only I/O space is taken in this step, anything
  else is "no such timer". The FADT is read through the same reader as the
  other tables, after the table of configuration space, with the registers
  named before it closed to it.
- Text from a lock holder cut by a stopping core's lines is accepted.

**Questions that were asked of the review.** (1) Is the note of H4-7 acceptable as a
stand-in, or should this step stop at "all cores idle and serve" and leave
running code on another core to the scheduler's step? (2) The start page is
executable and mapped at its own address in a table of its own, never in
the kernel's: is leaving it mapped there for good (with the halt loop)
better than freeing the start table? (3) One second for the lock's bound.
(4) A processor that differs is left out rather than stopping the machine.

## 5d. Quirks register: what other kernels learned, and what Columen does (2026-12-22)

Platforms to test on are the scarce thing, so what can be learned without
them is taken from FreeBSD's sources (BSD licence; files under `sys/`, read
at `main` on 2026-12-22) before the code is written. Each row names where
it was learned, what Columen does, and how that is tested without the
machine: a host test on the recorded test machine, a smoke check, or "not
yet". A row is a decision; a quirk met on a real run is added here with the
run that showed it. Nothing here is worked around silently: a quirk either
has a row or stops the boot.

**Starting processors (x86-64).** `x86/x86/mp_x86.c` `ipi_startup`,
`amd64/amd64/mp_machdep.c` `start_ap`, `amd64/amd64/mpboot.S`.

| # | What was learned | Columen | Tested by |
|---|---|---|---|
| Q-1 | The sequence is INIT (level, assert), INIT de-assert, 10 ms, start-up, 200 µs, start-up again, 200 µs. The second start-up is for a processor whose INIT was latched (an old Pentium fault): it is ignored where the first was taken. | The same order and waits. In x2APIC mode the command register is one write and has no "delivery pending" bit to wait on, so the 20 µs delivery waits fall away. The de-assert is sent, as FreeBSD sends it: modern processors ignore it. | host: the order of the commands and the waits against a recorded controller (H4 note) |
| Q-2 | FreeBSD waits up to 5 seconds for a started processor to say it is there. | The note said 100 ms. Changed: 100 ms on a machine, 5 s where the processor says it runs under a hypervisor, since a virtual processor may not be given time at once. | host; smoke with 3 processors |
| Q-3 | A second start-up taken by a processor that already runs would restart it in the middle of the start code. | The start page's parameters are written once per processor and the answer word is that processor's own; a processor that comes through the start code twice finds its word already written and halts (it has a number and a stack only once). | host: the start page's words; planted fault |
| Q-4 | The start code must not rely on what the firmware left: A20, segment limits, the cache-disable bits in CR0. | The start code sets every bit it needs itself (protected mode, PAE, long mode and no-execute, paging and write protect) and clears CD and NW; the Rust entry then applies `features::control::apply`, the same function the boot core used, and reads back. | host for `apply`; smoke |
| Q-5 | Some Sandy Bridge notebook firmware (three vendors) cannot start processors in x2APIC mode; a DMAR table can opt out of x2APIC; VMware without interrupt redirection cannot use it. FreeBSD then falls back to xAPIC. | Columen has no xAPIC path (H-D decision: x2APIC is required). The boot reads the DMAR opt-out flag when the Intel IOMMU is read (H5) and refuses with that reason; until then a machine that cannot start a processor in x2APIC mode leaves it out and says so, and runs with fewer. No vendor list. | not yet (H5); left-out path: host |
| Q-6 | AMD machines with identifiers above 254 need the IOMMU's interrupt remapping to route device interrupts to them. | Device interrupts are H5 and later. The start-up itself addresses by the 32-bit identifier and has no such limit. Recorded for H5. | not yet |
| Q-7 | The firmware may hand over with x2APIC already on (it must, above 254). Turning it off and on again is forbidden without a reset of the controller. | The controller is turned on by setting bits only (enable, x2APIC), never by clearing; where it is on already nothing is written to the base register. Its identifier read from the controller is compared with CPUID's. | host: a controller already in x2APIC mode |

**The time counter.** `x86/x86/tsc.c`.

| # | What was learned | Columen | Tested by |
|---|---|---|---|
| Q-8 | KVM, VMware and Hyper-V say the counter's rate in hypervisor leaf 0x4000_0010 (EAX, in kHz), where the highest hypervisor leaf (0x4000_0000 EAX) reaches it. | Taken before measuring, where the processor says it runs under a hypervisor: exact, and no 100 ms of boot. The measurement stays for the rest, and is still made once under a hypervisor on a test image to compare (one part in a thousand, else the boot says they differ). | host; the Ubuntu run under KVM |
| Q-9 | CPUID leaf 0x16 (MHz, as printed on the box) may be off by as much as 1 %. | Not used, as before (never a guess). | host (already) |
| Q-10 | The counter is only good for time where it is invariant (CPUID 0x8000_0007 EDX bit 8); under a hypervisor that bit may be absent though the counter is steady. | Invariance is on the required list already; a smoke image waives it. Under KVM the flag must be passed (`+invtsc`), which the run recipes do. No model list. | host, smoke (already) |
| Q-11 | Counters of different processors may be out of step (firmware that writes the counter, or `TSC_ADJUST`). FreeBSD compares them across processors and demotes the counter. | Columen's waits read one processor's counter at both ends, so a step between processors cannot shorten or lengthen a wait. The kernel's one time is the highest count any core has told it, and each core's timer is set against its own counter: a core whose counter is ahead ends its waits early in real time by the step and pushes the time on for the others; one that is behind ends them late (review finding C-T-14). A started processor sets its counter beside the boot processor's at its arrival (§10zj), says the result in every boot, and is left out where the step is more than a 65536th of a second. `TSC_ADJUST` is not read: what the counter says is compared, whoever set it. | built; tested with a Vaahana processor whose counter is offset |
| Q-12 | The legacy interval timer (8254) is missing or dead on newer machines; FreeBSD no longer trusts it for calibration. | Never used. The power management timer by port, the hypervisor's leaf, or CPUID 0x15; else no rate, no further processors, said. HPET is the next source to add if a machine has none of those (hardware-reduced ACPI). | host (already) |

**Processors that differ, and errata.** `amd64/amd64/initcpu.c`,
`x86/x86/identcpu.c`.

| # | What was learned | Columen | Tested by |
|---|---|---|---|
| Q-13 | Errata are fixed by model: write an MSR bit on family, model and stepping (AMD 721, 793, the Ryzen 1 list, Zenbleed's chicken bit; Intel's per-microcode fixes). Under a hypervisor the errata registers fault, so FreeBSD skips them all there. | There is no errata table yet, and this is the largest known gap for bare metal. The rule when it comes: a table in `columen-hal` of (vendor, family, model range, stepping range, register, bits), applied on every processor before it runs anything of a program's, never under a hypervisor, each row naming the vendor's document, each tested on the recorded machine. Zenbleed (Zen 2) is the one that matters for isolation and goes first. | not yet |
| Q-14 | Hybrid processors (performance and efficiency cores) differ in features between cores. | A processor that lacks what the boot processor required is left out (H4-4). Where an efficiency core boots, the performance cores pass; where it is the other way round they may not. Said on the serial line, counted in the boot information. A product decision for later: required features are the intersection, found before any is turned on. | host: a second processor that lacks a feature |
| Q-15 | Stopping processors with `MWAIT` is broken on some models (Apollo Lake); FreeBSD keeps a flag. | Columen stops with `hlt` in a loop with interrupts off, after an NMI; no `MWAIT` anywhere yet. Recorded for the idle states' step. | smoke (part 4) |
| Q-16 | The local controller's page is kept mapped uncached even in x2APIC mode, "to work around errata present on all Intel processors". | The kernel maps nothing at the controller's address and that address is in the list the firmware window never opens (`WINDOW_NEVER`); the direct map covers memory only. So no cached mapping of it exists. | host (already: the window's tests) |

**Added by the review of this register (2026-12-22; nothing wrong as
written, Q-5 and Q-13 accepted for this step).** Sources: Linux's
"inconsistent MTRRs" warning, vendor notices.

| # | What was learned | Columen | Tested by |
|---|---|---|---|
| Q-23 | Firmware sometimes leaves a started processor's memory type ranges (MTRRs) unlike the boot processor's. The window on the firmware's tables and the rule that the same memory has the same caching everywhere (C-H2-5) rest on MTRRs and the page attribute table agreeing on every core. FreeBSD does not compare: it writes the boot processor's ranges to every processor it starts (`x86/x86/x86_mem.c`, `x86_mrAPinit` and `x86_mrstoreone`). | A started processor reads its ranges and compares them with the boot processor's. Since §10s: where it differs in the ranges and in nothing else (the same microcode, page attributes and count of ranges), it is given the boot processor's in FreeBSD's order, which is the manuals' (global translations off, cache off, caches emptied, ranges off, each written, emptied again, default and switches as the boot processor's, control registers back), then read and compared again; it says in its line that this was done. One that still differs, or differs in anything else, is left out with the first register said. | host: ranges lost and given, in order; ranges that do not take; other microcode or count never given. Smoke: Q-28 |
| Q-24 | Mitigations come with microcode the firmware loads, and firmware has updated only the boot processor. | Each processor's microcode revision (MSR 0x8b) is read and said; one whose revision is not the boot processor's is left out. The errata table (Q-13), when it exists, names a least revision per row. | host |
| Q-25 | Threads of one core (SMT) share predictors and caches. The kernel spec says no two personas share a core's threads. | Decided for this step: every listed thread is started, and nothing co-schedules, so two cells on sibling threads can share a predictor until the scheduler's step, which is where the rule is enforced (a core's threads go to one persona or stay idle). Said in the boot line that counts the processors. Only a test image runs code on a second processor in this step (H4-7). | - |
| Q-26 | Firmware may leave no usable page below 1 MiB. | Then no further processor is started, said, and the boot goes on with one. Not a stop. | host: a map with nothing free below 1 MiB |
| Q-27 | AMD reported in 2025 that `RDSEED` on Zen 5 can return 0 while saying it succeeded. | The rule that passes over 0, all ones and a repeat (H2) covers it and is kept for that reason: it is not a nicety to simplify away. | host (already: the key's tests) |

| Q-28 | QEMU's translator clears a processor's memory type ranges when it resets it by `INIT` (`target/i386/cpu.c`: the ranges are outside what `do_cpu_init` keeps). A processor keeps them, and KVM does. Found by the first start under the emulator: both started processors were unlike the boot processor in the default type. | Q-23's giving covers it. Every smoke boot therefore runs that path, and checks that each started processor said so. | smoke |
| Q-29 | QEMU's translator has the controller's register mode (x2APIC) from 9.0 on only; 8.2 (Ubuntu 24.04) has not. | The mode is no longer waived in a smoke build (Q-5 stands: no fallback), so the smoke boot needs QEMU 9.0 or later, says so when it meets an older one, and takes the binary from `COLUMEN_QEMU`. | smoke |
| Q-30 | Between the first instruction of a started processor and its own tables in the kernel, a non-maskable interrupt has no handler: the machine resets. FreeBSD and Linux have the same window. | Accepted (review of 1572c7c), and kept short: the start code loads no interrupt table at all, and the first thing the processor does in the kernel after loading the kernel's top table is to load its own segment, task and interrupt tables (`others::arrive`). The kernel itself sends a non-maskable interrupt only to stop cores, and from part 4 on only to a core that has said it runs. What is left is a platform's own (a watchdog, a bus error). | host: the tables are loaded before any register is written |
| Q-31 | A masked 8259 still raises the lowest line of each controller when a line goes away before it is taken (the spurious IRQ 7 and 15), at whatever vectors the firmware left: from 8 on if it never set the controllers up, which are the processor's exceptions. | `columen_hal::x86_64::legacy::quiet`: both controllers are set up in full with vectors 0x20 to 0x2f and then masked; 0x27 and 0x2f are passed over with nothing told to either controller, where a core waits and while a program runs; any other of their vectors is a stop (C-H4-15). A machine with no such controller (the firmware's table can say so) ignores the writes. | Host tests against a model of the controller's set-up words; the two vectors in the trap and call tests. Not seen in the emulator. |
| Q-31a | A processor that loads a code or data segment whose descriptor is not marked accessed writes the mark into the table. If the table lies in a page mapped read-only, with write protection on, that is a page fault. QEMU's translator does not make the write; KVM and Vaahana on a Zen 5 do. Linux's start code marks its segments beforehand for this reason. | The start page's segments are marked accessed (`start::SEGMENTS`); the page stays read and run only. Found on the Ubuntu box: every start of a second processor reset the guest at the far jump into 64-bit code, where the emulator in the cloud passed 110 of 110 (C-H4-17). | Host test `no_segment_is_left_for_the_processor_to_mark`. The smoke run cannot show it: the gate for it is the run under KVM. |
| Q-31b | In x2APIC mode a write that sets a bit a register of the interrupt controller does not have is a general protection fault: anything but nought to the end-of-interrupt register, bits 12, 13, 16, 17 and 20 to 31 of the command, a kind in the error vector. QEMU's translator takes them. A command to the number of all ones goes to every processor, the sender too. | Host test `nothing_is_written_where_a_register_has_no_bit` over every write of `apic::on` and every command word, none with a shorthand; an entry of the firmware's table with the number of all ones (or 255 in the old kind of entry) is passed over whatever its flags, counted and said (boards list such entries for empty places; C-H4-19). | The host tests; the run under KVM for what they cannot see. |
| Q-31c | A page-table entry with a bit set where its level has none is a page fault at its first use: an address bit above the processor's width (36 to 52, CPUID 0x8000_0008), the page-size bit in the top table, an address bit below the size of a large page (bit 12 there is a memory type). QEMU's translator does not check all of them. A processor also writes the accessed and dirty marks into entries by itself. | `features::physical_bits`, less the bits memory encryption takes where the processor has it, on or off; a processor that does not say its width stops the boot (no guess); boot stops on a memory map with memory above the width; device memory is held to the same bound when it is handed out (H5). Nothing in the kernel compares an entry word for word with what it wrote: with nought, or by bits. | Host tests `no_entry_has_a_bit_its_level_has_not_and_the_processors_marks_change_nothing` (hal, every word every builder makes, then with the marks set), `no_entry_for_a_processor_has_a_bit_its_level_has_not` (core), `memory_above_the_processors_address_bits_stops_the_boot`. |
| Q-32 | PCI configuration space reached through memory (the MCFG's ranges) must be read and written with the accumulator as the instruction's register on AMD processors from family 10h on: their manuals say so, and the families that trap such an access to emulate it decode nothing else. A compiler picks any register for a volatile access. Linux and FreeBSD both write the instruction out for this reason (read for the fact, nothing taken). The same holds for the width: a register read wider or narrower than it is, is another access to the device. | `arch-x86_64` `Devices`: six accesses, each one `mov` of the width asked with `al`/`ax`/`eax`/`rax` named in the instruction. | None on a host (the instruction is not run there); the image's disassembly has `mov (%reg),%eax` forms at these functions; first run on the box under KVM is with the IOMMU step. |
| Q-40 | QEMU's AMD IOMMU writes nought for the address of every event (seen with 11.0.3 as built in the cloud): `amdvi_encode_event` sets the address with a mask made by shifting a 64-bit word by 64, which C does not define, and the compiler made the mask nought. A real unit gives the address. Read in `hw/i386/amd_iommu.c` for the fact, nothing taken. | Nothing in the kernel: the address is said, never followed. | The emulator test takes an address of nought or the right page; that an address is read from the second word is held by the host tests. Not reported upstream. |
| Q-39 | QEMU's AMD IOMMU names the device of a refused access in its event log by device and function only: the bus number is left out (`amdvi_page_fault` is given `devfn`). A real unit gives the whole number. Read in QEMU's `hw/i386/amd_iommu.c` (11.0.3) for the fact, nothing taken. | Nothing in the kernel: the number is said and counted, never followed. | The emulator test has its device on bus 0, where the two agree; a device on another bus would read wrong there. |
| Q-38 | QEMU's AMD IOMMU marks an overflow of its event log only when the log's interrupt is enabled; with it off, as the kernel has it, events that do not fit are dropped with no mark. A real unit sets the mark and stops writing the log. Read in the same file (`amdvi_log_event`). | Nothing in the kernel: an overflow that is not marked is not counted, and the log goes on when it is read. | The restart of a full log is shown by host tests only; no emulator run shows it. |
| Q-37 | Under KVM with a split interrupt controller, QEMU keeps a route for each unmasked pin of the I/O interrupt controller in the host kernel, made through the IOMMU's interrupt remapping when the pin is unmasked or the unit says its tables changed. When the remapping *refuses* the pin, QEMU leaves the route as it was: a pin unmasked while the unit was off goes on being delivered after the unit is on and refuses it. Read in QEMU's `accel/kvm/kvm-all.c` and `hw/intc/ioapic.c` (11.0.3) for the fact, nothing taken. A real unit judges each interrupt as it passes. | Nothing in the kernel. The kernel masks every pin before a unit is on and a test opens its pins only afterwards (C-H5-25), so no route is made while the unit is off; `--test-pins` then passes under KVM. | Seen 2026-12-23 on the Ubuntu box: 64 routes passed while the unit was off, 8 asked again and refused after `forget_all`, the pin delivered all the same at vector 86. |
| Q-36 | In QEMU before 10.1 the interrupts of the I/O interrupt controller do not pass the AMD IOMMU at all: the controller's way to memory is made before the unit's region for interrupt messages, so its part of that region is empty, and the unit's translation lets the interrupt addresses through as they are. A pin interrupt arrives although the controller's entry in the device table refuses it. Read in QEMU's `hw/i386/amd_iommu.c` (9.2.4 against 10.1) for the fact, nothing taken. | Nothing in the kernel. The boot test needs QEMU 10.1 or later. | Seen 2026-12-23: with 9.2.4 the test's pin interrupt stopped the kernel at vector 86 with no line of the unit's in the trace; with 11.0.3 the trace shows it refused. |
| Q-35 | QEMU's AMD IOMMU judges a device's *copy* to the interrupt addresses (a transfer to 0xfee0_0000, not a message interrupt) under the I/O interrupt controller's number, not the device's: the write carries no requester. A real unit knows who wrote. Read in QEMU's `hw/i386/amd_iommu.c` for the fact, nothing taken. | Nothing in the kernel now. When the controller's entry gets an interrupt table (pins in use), a test under QEMU of "a device cannot forge a pin interrupt by copying" would show the forgery passing, wrongly for real hardware: that test needs a real unit. | The boot test's trace: the two messages of the copy carry number 0xa0. |
| Q-34 | QEMU's AMD IOMMU (9.2.4), for a device table entry whose interrupt control says "pass unmapped", hands on a message built from an empty record (vector 0) and not the device's own: the interrupt is lost where a real unit delivers it. Read in QEMU's `hw/i386/amd_iommu.c` for the fact, nothing taken. | Nothing in the kernel, which never writes "pass". A test that an interrupt is refused must not take "no interrupt arrived" under QEMU as its proof. | The boot test reads the emulator's trace for what the unit did with each message; a planted "pass" shows there and nowhere else (seen 2026-12-23). |
| Q-33 | QEMU's AMD IOMMU does not translate the transfers of QEMU's own devices unless told to: while it offers pass-through (`pt`, on by default, to 9.2 at least) each device's address space is plain memory and the unit's tables are never walked; from QEMU 10.1 the switch is `dma-remap=on`. Commands, waits and the device table all work meanwhile, so a kernel that only writes entries and waits looks right. Read in QEMU's `hw/i386/amd_iommu.c` for the fact, nothing taken. | Nothing in the kernel: a real unit translates. The emulator is started with `-device amd-iommu,pt=off` (or `dma-remap=on`) wherever a device does transfers. | The boot test's `device-dma`: without the switch the device's copy does not arrive in the page its domain holds, and the test fails at its first transfer (seen 2026-12-23). |

**Owed on a real machine (the box's own hardware, not an emulator on
it):** what an emulator cannot show. So far: a device that copies to
the interrupt addresses is judged under its own number (Q-35), which
decides whether a pin interrupt can be forged once the interrupt
controller's entry has a table; transfers to the ranges below 1 TiB
that are the bus's own are refused (no emulator models them); an
exclusion range the firmware left in use is gone after `start`
(C-H5-23); a pin interrupt is refused by the interrupt controller's
entry with the unit judging it (shown under KVM since C-H5-25);
a unit the firmware left on goes by nothing of the firmware's tables
after `forget_all` (C-H5-24); the layout of the device table entry's interrupt word
and of an interrupt table entry (H5-16), which only Vaahana's unit has
read; the timer that counts down (§10z) on the processor itself: that
its rate measures the same three times, how late a deadline is by it,
and that it goes on counting where a core halts (the processor must
say so, CPUID leaf 6 EAX bit 2, before any idle state deeper than a
halt is used: a gate on that step); what a command to the unit costs
where a handler is switched off (the tail write is made under the
kernel's lock, once per unit for an Ack at most), and that its buffer
is never found full there: the buffer has 256 places and a switch-off
posts one command a unit, so a full one means a unit that has stopped
reading. The wait for room is bounded (`COMMAND_SPINS` looks, each a
register read) and ends in the machine's loud stop `CommandsFull`,
never in a write over a command not yet read; how long those looks
take on a real unit is not known, and the bound is to be set from
that. The zeroing of one step of 64 KiB with the lock held (kernel
spec §3.4a; a whole 2 MiB frame took 0.20 to 0.25 ms under KVM before
the steps): the bare machine's time, and whether `rep stosb` or stores
that pass the cache change it. For arm64, when there is one: memory
the kernel zeroed is to be cleaned to the point of coherency before a
device can be given it as a target, since a device's write does not
pass the processor's cache. A count-down timer's
lateness on a processor's own controller (KVM's is 80 µs late).

**One emulator, since 2026-12-23.** The boot test ran under QEMU as well
until the step that delivers a device's interrupt; QEMU's AMD IOMMU was a
second, independent reading of AMD's specification, and it is what found
Q-33 to Q-37. The QEMU run is taken out (Shankar's word is Vaahana; the
path could no longer be run where the script is checked, and an unrun path
is worse than none; agreed with the review). The cost: where Vaahana and
this kernel misread the specification alike, nothing shows it until
hardware. The list above is the only check against that. It is kept
current with every step that touches the unit, and it is run on the box's
own AMD unit as soon as the kernel boots there natively.

**A gate for later:** no claim about bare metal beyond the machines a
step was run on before the errata table of Q-13 exists.

**Under a hypervisor.**

| # | What was learned | Columen | Tested by |
|---|---|---|---|
| Q-17 | A virtual processor can be taken away for long between any two instructions. | Bounds ten times longer under a hypervisor; looks at two clocks are bracketed (§10o); waits read one processor's counter. | host, smoke |
| Q-18 | KVM offers paravirtual help (a clock page, a "stolen time" count, end-of-interrupt without an exit). | None is used: one more interface to trust per hypervisor. To be looked at when numbers under KVM matter. | - |
| Q-19 | HVF (Apple Silicon) differs from KVM in how PSCI is called, which interrupt controller a guest gets, and whether EL2 is offered. This row is from memory and not from a source read on this date: to be checked against Vaahana's own HVF code when the arm64 crate begins. | For the arm64 crate: the PSCI conduit (HVC or SMC) is read from the firmware's tables, never assumed; the counter's rate is read from `CNTFRQ_EL0`. Vaahana is ours and is the first arm64 platform. | not yet |

**Starting processors (arm64), notes for that crate.**
`arm64/arm64/mp_machdep.c`.

| # | What was learned | Columen |
|---|---|---|
| Q-20 | PSCI `CPU_ON` is the way; a spin table is the fallback on boards without PSCI. Some firmware's processor list names processors that do not exist, and `CPU_ON` fails for them (FreeBSD has a quirk flag by board name). | PSCI only at first. A processor whose `CPU_ON` fails or that does not answer is left out and said, as on x86: the same rule covers the bad list without a board table. |
| Q-21 | Some older U-Boot PSCI passes the wrong context to the started processor, so FreeBSD checks the processor's own `MPIDR` against what it expected and searches for the right one. | Every processor finds its own number from its own identifier (H4-3) and never from what it was passed: the same rule as on x86, and the reason it is a rule. |
| Q-22 | `CPU_ON` may answer "already on" for a processor the firmware left running. | Treated as not started by us: left out, said. |

## 5e. Step H5: the IOMMU (design note, before code, 2026-12-22)

What exists: `columen_hal::x86_64::amdvi` (device table entries, commands, the wait's
serial), `acpi` (IVRS units, covered ranges, aliases,
`every_function_is_behind_an_iommu`), `Machine::start_iommu`, the four `Hardware`
methods for a device's translations, and in the core `IommuControl.MakeDomain`
and a domain's tables and mappings by the same calls as an address space's. The
image boots with `units: &[]`: no IOMMU is touched, and the boot line says so.
What does not exist: any code that reads configuration space, device memory for
the root task, `DmaDomain.Attach` and `Detach` in the model or the core, and a
device to test with.

**H5-1. The order at boot.** After the firmware's tables are read and before the
first cell is built, on the boot core, with no other processor started:

1. every IOMMU of the IVRS is found, its registers mapped uncached in the kernel's
   half (the window's flags, C-H2-6a), and its own configuration function noted;
2. if its control register says it is on (firmware that keeps DMA protection until
   hand-over), it is turned off first: the table base must not change under a
   running unit. Said on the serial line either way;
3. the tables are taken from free memory before the blocks for the root task are
   made: 2 MiB of device table for each unit (65 536 entries of 32 bytes), one
   page of command buffer, one page of event log, one word for the wait's serial.
   They are in the kernel's own list (`Why::Iommu`) and in no untyped memory;
4. every entry is written blocked (valid, translation valid, no table, no read, no
   write; interrupt table valid with length zero, so no device interrupts), then
   base registers, then the control register, read back (`start_iommu` as built);
5. one `COMPLETION_WAIT` is queued and awaited with the bound of a lock wait. A
   unit that does not answer stops the boot: every later wait would hang.
6. coverage: configuration space is walked through the MCFG's regions, and
   `every_function_is_behind_an_iommu` is run on what is really there. A function
   no unit covers, or a unit the table left out, stops the boot (C-H1-2).

A machine with no IVRS at all does not boot an ordinary image. A smoke image
waives it, as it waives other features of the emulator, and says so; the smoke
run that tests H5 adds the emulator's unit and does not waive.

**H5-2. Before the IOMMU is on** (the review's "pre-IOMMU window"). From the
moment the firmware lets go until step 4, a device with bus mastering on writes
where it likes. Three things, in order of strength:

- the loader, right after it has left boot services, clears bus-master enable
  in the command register of every function it finds through the MCFG, bridges
  included (a bridge with it clear forwards nothing upstream). It reads each
  back and says how many it cleared. Not before it leaves: the firmware tells
  its drivers to stop only then, and one that writes to its disk at that
  moment (EDK2 keeps its variables in a file on a writable FAT volume) waits
  for ever for a device that has lost the bit. What a device could do in the
  moments between is no more than it could do while the kernel was copied.
  Then it holds the kernel and the first program against its own copy, byte by
  byte with the noughts behind them, and stops if one differs: a driver that
  left its device running is found that way. That is for accidents. It guards
  against nothing that means harm, which could have changed the loader too;
- the kernel does the same walk again in step 6 and refuses a function whose
  enable is set;
- what stays trusted and goes into the trusted-base table: a device that ignores
  its enable bit, for the time between hand-over and step 4, on firmware that
  hands over with the IOMMU off. Where the firmware hands over with it on, step
  2 shortens the window to the instructions between off and on; a later step can
  keep the firmware's unit on and switch tables with the entries invalidated
  one by one, which is not built here;
- and until the loader has done its walk, the loader itself and all it has
  checked rest on the firmware having kept devices from memory (C-BM-1). AMD's
  table says whether it did (`IVinfo`, bit 1), and the kernel says that line in
  every boot with an IOMMU. To refuse a machine that does not claim it would
  turn away most; that is a choice for the measured boot.

**H5-3. Coverage and aliases.** A request arrives with the number of the alias,
not of the function, where the table says so (a conventional bridge, a quirked
device). All 65 536 entries block, so an alias blocks by default. `Attach` works
on a group: the function, its alias, and every other function with that alias.
The group is computed by the kernel from the IVRS at boot, it is not the
caller's to say. Functions below a switch without access control services can
reach each other without passing the unit: version 1 reports such a switch at
boot and treats everything below it as one group.

**H5-4. The entry's bits, as tested** (C-H-4, Q3). The encoder has no parameter
for the I/O TLB enable, system management, suppress, or pass-through bits; a
host test asserts them clear for every entry it can make (built). What H5 adds
is the same seen on a unit: the test device is told to read and to write memory
while its entry blocks, and both are refused, with an event in the log for each
that names the device and the address. Then with a domain attached and a frame
mapped read-only: the read works, the write is refused and logged. The bit
positions were taken from other kernels' sources when H1 was written; before
code they are compared with AMD's IOMMU specification (48882), table by table,
and the comparison goes into the as-built section.

**H5-5. The wait's serial** (C-K5a-6). As built on the host: `device_wait(serial)`
queues a `COMPLETION_WAIT` that stores the serial in the kernel's word;
`Machine::answered` reads the word of every unit and gives the oldest; the core
that waits passes it to `iommu_answered`. New: the store address must be one the
unit accepts (below its physical limit, aligned to 8), checked when the word is
taken; and the first wait of step 5 proves the path before anything depends on
it. The command buffer has 256 entries: a call queues at most as many commands
as fit between two waits, and a full buffer is waited on, bounded, not written
over (to state as a number in the as-built section).

**H5-6. `device_forget` with nothing to forget** (C-H1 part 2, Q4). A domain that
no group is attached to has no translations in any unit: the method queues
nothing and the record's wait for the IOMMU is answered at once, by the rule
`answered` already has for a machine with no unit. With a group attached, the
command goes to the units that stand before that group only.

**H5-7. `Attach` and `Detach`** (C5-3), first in the model, then the core in
lockstep, then the ABI's argument rows (they are `not_yet`).

- `DmaDomain.Attach(device)` needs the write right on the domain and a
  capability that names the device: a new object kind, `Device`, made by the
  kernel at boot for each group and given to the root task, never made from
  memory (the pattern of IrqControl, C14-1). It holds the group's numbers.
- A group is attached to one domain at most. Attaching writes the entries of the
  whole group (table root, levels, domain number), then invalidates each, then
  waits. `Detach`, deleting the domain, and deleting or revoking the Device
  capability's last copy write the blocking entry back, invalidate, and wait
  before the domain's tables or frames can be reused (C-K5-1): a removal with a
  record, like an unmap.
- The domain number in the entry is the kernel's, 16 bits, taken at attach and
  given back only when the unit has answered the detach (the rule for tags).
- Device memory is never mapped into a domain in version 1 (CS30).
- Frames a domain maps with write count against sealing and execution through
  the count the core already has (`dma_writers`).

**H5-8. Device memory and configuration space for the root task.** The kernel
reads each function's BARs at boot (sizing by writing ones, with memory decode
off and restored), makes one device untyped object per memory BAR, and lists
them in the boot information with bus, device, function and BAR number. Not
listed, and in no object: the BARs and configuration pages of every IOMMU
function, the local and I/O interrupt controllers' pages, the HPET, and
anything inside `WINDOW_NEVER`. Configuration space goes to the root task as
device memory of its own, without those pages (C-H-4). A BAR above what the
direct map covers, or one that overlaps another or memory, is left out and said.

**H5-9. Interrupt remapping.** In this step: every entry has an interrupt table
that is valid and empty, the unit's remapping is on, and so no device
interrupts, MSI or pin. `IrqControl`, handler objects and notifications are a
later step of the core with a model; the note for it says only what H5 must not
foreclose: the remapping table of a group is the kernel's memory, one entry per
handler object, written only by the kernel; in x2APIC mode a unit needs the
extended destination feature for a 32-bit destination, which boot checks and
reports now, so that a machine without it is known before that step.

**H5-10. The unit's own log.** The event log is read by polling: at boot after
each step, and in a test image when the program asks (a test trap that prints
and clears it). A fault of the unit's own (a hardware error, an illegal entry it
read) is a stop. A device's refused access is a line in a test image and counted
otherwise; who hears of it later (the driver's supervisor) is not this step.

**H5-11. The test.** QEMU's `amd-iommu` and its `edu` test device, which copies
between an address it is given and its own buffer. The test program maps the
device's registers from its device untyped object, makes a domain, and walks
the cases of H5-4, plus: unmap, and the device's next access is refused once
the call has returned (the wait is real); detach, and everything is refused
again; a second domain cannot take the attached group. The smoke run gains a
boot with the unit and these lines, and a boot of an ordinary-rule image with no
unit that must stop. Then the R9700 box under KVM with an emulated unit, and
Vaahana, where the unit's model has to be found or written (we own it); a real
unit only when Columen boots on the box itself, which no step schedules yet.

**H5-12. Not in this step.** VT-d. Guest translation, PASIDs, page requests.
ATS, which stays off. Interrupt delivery. Suspend and resume of a unit. Hot
plug: a function that appears after boot has a blocking entry and no object.

**The review of this note (2026-12-22, no High): what it changes.**

- *The Device object per group stays* (question 1): the root task can hand one
  group to one driver manager without handing out IommuControl.
- *Off, then on, is accepted* (question 2) under a rule: a unit the firmware left
  on is turned off only after the walk of H5-2 has read every bus-master enable
  back clear. So step 6's walk moves before step 2, and the order is a test of
  the mock sequence: no write to a unit's control register before the last
  read-back.
- *Bus-master enable is cleared after the firmware has let go, not before*
  (question 3): its own exit callbacks may use a device and wait for it. Never
  on an IOMMU's function, which is skipped as its BARs are. The count line
  stays. Who sets the bit again: the root task, in configuration space, for the
  function and every bridge on its path, when it attaches the group; the kernel
  does not.
- *Groups* (question 4): one group below a switch without access control
  services, and one for the functions of a multi-function device without it,
  also when not below a switch. The groups are printed at boot.
- *The event log* (question 5): polling, and an overflow is counted and the log
  restarted, never a stop; only the unit's own errors stop.
- *H5-8:* BARs are sized with decode off; expansion ROM BARs and IOMMU functions
  are skipped; virtual functions (SR-IOV) are out of version 1.
- *H5-7:* `Attach` refuses a group one of whose functions has a unity range in
  the IVRS, which keeps "stays blocked" (§9).
- *H5-11:* one more case, the twin of the K5 test on a unit: a write mapping is
  unmapped while the device copies in a loop, and once the call has returned
  no copy writes.

**H5-13. Device memory and the processor's address width** (added after
C-H4-18). A range of a device's registers that reaches beyond the address
bits the processor has (`features::physical_bits`) is left out and said, like
one above the direct map: an entry that maps it is a fault at its first use.

**H5-14. `Attach` looks again** (the review of 551bf9e). The groups are found
once, and the root task has configuration space: it can switch access control
off or give buses other numbers, by mistake or not, and the kernel's groups
would be wrong in silence. `Attach` reads again, for the group it is given,
each member's and each bridge's access control on the way and each bridge's
bus numbers, and refuses if anything differs from what was read at boot.
Keeping the bridges' pages of configuration space from the root task is for
version 2 (it needs them for bus-master enable on the way and for hot plug).
And at boot: every root bus that is inferred must be covered by the IVRS, as
every function already must.
Until the specification is read for whether an entry without translation
refuses a request that says it is translated: `Attach` refuses a group that
holds a function on a root bus (an endpoint integrated in the root complex,
with no port above it to refuse such requests) that says it can translate
for itself (the ATS capability). Below a port the port refuses them.

**H5-15. Where the kernel reaches device registers** (a design point of its
own, for the review before any of it is written: it adds mappings to the
kernel's half).

Until now the kernel's half maps memory (the direct map), the image, the
kernel's own pages and, during boot only, the read-only window. The registers
of an IOMMU and configuration space are neither memory nor read-only, and the
kernel needs both for good: a unit is driven at every unmap, and `Attach`
reads a group's way again (H5-14).

- A second fixed-offset region, the *device region*: `DEVICES + address`,
  under top-table entries of its own, for addresses below 2^46. It is never
  dropped.
- What may be mapped there is decided by one list, the ranges the boot
  already calls owned and keeps out of every block and every device's range
  (C-H1-1): each unit's registers (512 KiB, pages of 4 KiB) and each range of
  configuration space the MCFG names (pages of 2 MiB where the range is
  aligned so, else 4 KiB). Nothing else: no memory, not the local interrupt
  controller's page (the kernel uses its registers by MSR), nothing of
  `WINDOW_NEVER` but units that lie there.
- Every entry: written and read, never run, never the user's, uncached (the
  window's flags plus write), global like the rest of the kernel's half.
- Its tables come from free memory at boot, before the blocks are made, and
  are in the kernel's own list (`Why::Tables`): at most 3 for each unit and 3
  for each range of configuration space, with the bounds of the firmware
  tables' reader (8 units, 8 segments) 48 pages.
- The look at the kernel's half (`check_half`) is taken once, of the loader's
  tables, before any of this exists. The device region gets a look of its own
  after it is built and before the first register is touched: every leaf
  under its top-table entries lies in an owned range, at `DEVICES + address`,
  with exactly those flags, and no other top-table entry changed.
- The configuration pages of an IOMMU's own function are in the region like
  the rest of its bus (a page of 2 MiB cannot leave one function out); the
  kernel reads and writes configuration space only through `pci::Config`,
  whose implementation for the machine refuses an address outside the MCFG's
  ranges. The root task's copy of configuration space still leaves those
  pages out (H5-8), in pages of 4 KiB.
- Two mappings of the same registers with different memory types are a fault
  of their own on x86: both this one and the root task's device frames are
  uncached, by the one constant.
- An address above the processor's width is refused before it is mapped
  (H5-13).
- Started processors share the region: it is in the kernel's half, which a
  started processor's table copies entry for entry.

**The review of H5-15 (2026-12-22, no High): what it changes.**

- *Order* (C-H5-2, Medium): the kernel's half is copied into every top table
  when an address space is adopted and never brought up to date (C-H-1). So
  the device region's top-table entries are made in the boot step that makes
  the kernel's own region: before the template of the half is taken, before
  any top table is adopted and before any other processor is started. The
  look refuses a template without them. Planted fault: the region built after
  the template is copied, and the look must fail.
- *Mapped for good* (question 1): yes. Mapping on demand would change the
  kernel's half at run time and need every core to forget a global entry.
- *Pages of 2 MiB* (question 2) only where the whole 2 MiB lies inside one
  owned range, 4 KiB at the edges (C-H5-3, Low: configuration space is 1 MiB
  a bus, and a range that begins at an odd bus or ends off 2 MiB would
  otherwise cover a neighbour). Host test with an MCFG that begins at bus 1.
  `pci::Config` for the machine refuses an IOMMU's own function to every
  caller but the IOMMU's own code.
- *The look* (question 3): the whole half again, with the device region's
  rules added: it also finds a builder that wrote outside its own entries.

Questions that were asked: (1) keep configuration space mapped for good, or map
a group's functions only while `Attach` looks; (2) pages of 2 MiB for
configuration space, or 4 KiB throughout at up to 129 tables a segment, so
that the IOMMU's own function can be left out of the kernel's mapping too;
(3) is one more look enough, or should the kernel's half be looked at again
whole after the region is built.

**H5-16. Interrupts for drivers: a design note, before any code** (asked by
the review of 2b7ce15; its eight questions in order). Until this is built
every device interrupt is refused (H5-9) and nothing here changes that for a
device nobody made a handler for.

1. *Whose the entries are.* One interrupt table per **group**, as a domain is
   per group: the functions of a group cannot be told apart by the unit
   (H5-14), so every number the group speaks under points to the one table.
   The table is the kernel's memory, a page for each group that is given out,
   taken with the units' memory at boot and out of the kernel proper's reach;
   only the hardware layer writes it. The vector and the core are chosen by
   the kernel alone. A driver names an index of its own group and a core it
   would like; it never sees or names a vector.
2. *Vectors.* Each core has its own 256. Never given out: 0 to 31 (the
   processor's), 0x20 to 0x2f (where the old controllers' lines would
   arrive), 0xf0 to 0xff (the kernel's: serving another core, the timer to
   come, errors, the spurious vector). Open to handlers: 0x30 to 0xef on
   each core, 192, each (core, vector) given to one handler at a time and
   kept in that core's own page so that an arrival is looked up without a
   search. When a core has none left the call says so (`NoMemory` is wrong
   for it: a new error, `NoVector`) and the caller may ask for another core.
3. *Binding.* `IrqControl.IssueHandler(untyped, device, index, slot)` makes an
   IRQHandler from the caller's memory for entry `index` of the group whose
   **Device** capability is given (write right): a handler is a child of
   that Device in the derivation tree. One handler per (group, index):
   `AlreadyBound` otherwise. `SetNotification` names where arrivals go;
   only then, and only once a (core, vector) is had, is the entry written
   enabled. Deleting the handler writes its entry disabled, tells every unit
   to read the group's table again (`INVALIDATE_INTERRUPT_TABLE` for each
   number of the group) and waits (`COMPLETION_WAIT`) exactly as `Detach`
   does: the handler's memory, its index and its (core, vector) are held by
   the record until every unit has answered. An interrupt the core had
   already taken in may still arrive afterwards at a vector that is then
   nobody's: in the open range that is counted and acknowledged, not a stop
   (today any interrupt nothing asked for stops the machine; outside the
   open range it still does). Deleting or revoking the Device takes all of
   the group's handlers with it (they are below it), each entry disabled,
   one invalidation and one wait for the group; `IssueDevice` is `Busy`
   until it is answered, as now, and a Device issued again starts with an
   empty table.
4. *Who writes the device's message address and data.* The driver or the bus
   service, through the device's configuration space or its own registers:
   the address every such interrupt has (0xfee0_0000) and, as data, the
   index. The kernel writes nothing of a device's. Nothing a device sends
   can name another group's entry: the unit looks the data up in the table
   its *own number* points to, an index beyond the table's length or at a
   disabled entry is refused, and so the worst a device can do with a
   message table of its own (MSI-X, in memory its driver holds) is fire the
   handlers of its own group. A write to any other address is a transfer and
   goes through its domain.
5. *Only looked-up interrupts.* A group with a handler has interrupt control
   "looked up in the table"; without one it stays "refused". An entry is
   only ever: enabled, fixed delivery, one core by its number, one vector.
   Never set in an entry or a device's table entry: the pass bits for INIT,
   NMI, ExtINT and the two local pins, lowest-priority delivery, and nothing
   is ever passed on as the device sent it. A refused interrupt is logged
   by the unit and counted with the refused accesses (H5-10).
6. *The I/O interrupt controller.* Its pins speak under the controller's
   own number (the firmware's table names it). That number gets its own
   table, written only by the kernel, empty until a handler for a pin
   exists. Handlers for pins come after message interrupts, as a step of
   their own: `IssueHandler` for a line needs no Device, the kernel writes
   the pin's word and the table's entry, and a level-triggered line is
   masked at the controller when it fires until `Ack` (kernel spec §7.1). A
   machine whose table does not name the controller's number has no pin
   handlers, said at boot. The timer's number (HPET) is never given out.
7. *A storm.* As the kernel spec has it (§7.1): an arrival sets the
   handler's notification, which holds one bit however often it is set, so
   repeats wake nobody; each arrival costs one short entry on the core it
   targets. Masking a message interrupt until `Ack` would cost a table
   write, an invalidation and a wait for each interrupt, with the kernel's
   lock: not done. Instead each handler counts arrivals in a period, and
   over its limit (fixed in this version) the kernel writes the entry
   disabled and tells the units, without waiting; the handler is then
   *stormed*, the notification is set once more, and `Ack` says so and
   enables the entry again. So a device costs its target core at most the
   limit of entries a period. The entry of an interrupt takes the kernel's
   lock like any other; that cost is stated, not hidden, until the lock is
   split.
8. *Model and lockstep.* The model gets, per group, its entries (index to
   handler, enabled or not, core and vector), and the units' remembered copy
   of each, as it has for a group's domain; a record names the groups whose
   tables changed, and the rule is the one for domains: nothing an entry
   named (the handler's memory, its index, its core and vector) is reused
   while a unit may still act on the old entry. A device firing an index is
   a step of the model: delivered to the handler the units remember, or
   refused. Lockstep compares that with the mock at every firing. Plants: a
   delete that skips the invalidation (a stale entry delivers to memory
   reused), a (core, vector) given out again before the answer, an entry
   left enabled when its Device went, an index taken from another group.

*Open in this note.* (a) Entry width: the narrow entry holds a core number
of 8 bits, the wide one (where the unit has both the wide format and the
x2APIC feature) 32. The kernel would use the wide where it can and
otherwise give device interrupts only to cores numbered below 255, said at
boot; the bit positions are to be read in two independent sources before
code, as for the status register. (b) How many entries a group gets: 64
proposed (a device with a queue per core wants more on a large machine;
256 fit the page with wide entries). (c) Whether `SetAffinity` on a live
handler is "new entry, invalidate, wait, free the old vector" (proposed) or
refused in the first version.

**The review of H5-16 (2026-12-23, no High, "go ahead"): what it changes.**

- *C-H5-31 (Medium), point 7: a storm must not put every core behind the
  kernel's lock, and the limit must not need a timer.* Taken, as a mix of
  the two ways offered. Each core's page has, for each open vector, the
  handler it is for, a *pending* word and a count. An arrival, **without
  the lock**: if pending is already set, add one to the count and
  acknowledge the controller, nothing else; at a fixed count
  (`MOST_UNANSWERED`) write the handler's table entry disabled (one word,
  at an address the slot names) and mark the slot stormed. Only an arrival
  that finds pending clear takes the lock, sets the notification and wakes
  its waiter, and sets pending. `Ack` (under the lock) clears pending and
  the count, and for a stormed handler writes the entry enabled again and
  tells the units. So the lock is taken for a device at most once for each
  `Ack` of its driver, which the driver pays for with its own time; all
  other arrivals cost the target core one short entry each and no other
  core anything; a driver that never answers has its interrupt off after
  `MOST_UNANSWERED` arrivals. No timer. The slot is read without the lock,
  so by the rule for such state the handler's deletion clears it through a
  record that core answers, before the handler's memory or the vector is
  used again. The model gets the slot (pending, count, stormed) and the
  step "arrives without the lock"; the lock's hold is measured under an
  `edu` storm on the box.
- *Late arrivals (Low).* An interrupt the core's controller had already
  taken in can arrive after the units answered, and after the vector has a
  new handler it shows as one arrival there. Stated as the rule:
  **a notification is a hint; a driver looks at its device's state.**
  Vectors of a core are given out in turn, so one freed is the last to be
  given again.
- *Within a group* every device can fire every handler of the group: said,
  it follows from the group. A device with several messages for one
  capability adds to the low bits of the data, so the indexes from `index`
  for that many must all be the caller's: `IssueHandler` takes a count (a
  power of two, 1 to 32), wants `index` a multiple of it, and makes one
  handler for the span or refuses.
- *Order of writes when a group gets its table.* The device table entry's
  third word changes after boot for the first time: the table is written
  first (every entry refusing), then the word (valid, looked up, length,
  address), then the units are told of the device entry and the table, then
  the wait. Entries nobody has stay refusing.
- (a) wide entries where the unit says it has them, else cores below 255
  and `NoVector` for others; (b) 64 entries a group in this version, up to
  2048 later; (c) `SetAffinity` on a live handler is refused in this
  version.

**A change to point 3 before building, and its review (2026-12-23).** The
model has no tree of objects below a Device (a Device is a root of the
derivation tree, made by `IssueDevice`), so "a handler is a child of that
Device" was to become: the handler is an ordinary object from the caller's
untyped memory that names its Device by an object link, with the core named
at `IssueHandler`. The review refused the link:

- *C-H5-32 (High, design; nothing was built).* The root task hands a driver
  a copy of a Device and keeps the original (the rule of C-H5-13); to take
  the device back it revokes the copy. The Device object lives on, so a
  handler that only names the object stays bound, and the driver goes on
  receiving the interrupts of a device it has lost. The pattern of C39-2
  and C7-1 again. **Taken:** a handler holds a *child copy of the caller's
  Device capability in a slot of its own*, as a thread holds its address
  space (`derive_into`; no slot address reaches it). Revoking the
  capability the handler was issued through takes the handler's copy with
  it and unbinds the handler in that step (deleting it does not: the copy
  then hangs below the capability that one was copied from, whose holder
  can revoke it, as with a thread's address space): its entry is written
  disabled, the units are told, and the record holds what the entry named
  until they have answered. A Device that goes takes every copy and so
  unbinds them all. An unbound handler stays an object its owner deletes;
  it delivers nothing and cannot be bound again.
- The core named at `IssueHandler`, and the per-core slot cleared only
  through a record that core answers: accepted.
- Plant asked for: revoke the driver's copy of the Device while a handler is
  bound through it, then fire. Nothing may reach the notification.

**H5-16 as built in the model** (`model/src/irq.rs`, `model/src/joined.rs`;
nothing in `columen-core` or the hardware layer yet).

- *The capability model.* Two kinds: `IrqControl`, a control object made at
  boot, and `IrqHandler`, which `Retype` refuses and only
  `issue_handler(control, untyped, device, (index, count), core, slot)`
  makes: write right on the control and on the Device capability, a span
  that is a power of two up to 32, starts at a multiple of itself and ends
  inside the 64 entries, and that no bound handler of the group meets
  (`AlreadyBound`); a vector of the named core, the first free one from
  where the core's turn stands (`NoVector`, a new error, 34, when there is
  none). The handler has two slots of its own, as a thread has: a child
  copy of the Device capability it was issued through, and a child copy of
  the notification's capability that `set_notification` puts there (write
  right on both, the badge is the bits an arrival sets, bit 0 without one;
  once: a second call is `AlreadyBound`). The step that empties either slot
  unbinds the handler for good (`NotMapped` from `Ack` and
  `SetNotification` afterwards): whoever revokes the device or the
  notification ends the interrupt, and a driver that wants it again has a
  new handler issued (review of 4ae7ffc; as first built, a handler that
  lost its notification stayed bound and took another). The handler's last
  capability going empties both. `fire(group, index)` is the machine's
  step: refused without a bound handler that has a notification and is not
  switched off; else the notification is signalled and *pending* set, or,
  with pending set, the arrival is counted, and at `MOST_UNANSWERED` (3)
  the handler is *stormed* and its entry off until `ack`, which says so.
  Invariant (`Violation::Interrupt`): bound exactly while the first slot
  holds a capability to the Device of the handler's group; no two bound
  handlers share an entry or a (core, vector); nothing pending without a
  notification.
- *With cores and the IOMMU* (`Joined`). The machine remembers three
  things the capabilities do not say: the entries the IOMMU has read
  (`Fire` reads the table and remembers the entry, `CachedFire` goes by
  what is remembered, whatever the table says now), for each core the
  handler each of its vectors is for (written under the lock by the call
  that makes a handler), and the interrupts on their way to a core.
  `Arrive(core, vector)` is a core outside the kernel taking one: nobody's
  vector, counted; a handler that is no longer bound there or has no
  notification, nothing; else the capability model's arrival. A call that
  unbinds a handler names it in its record, with its group (so the IOMMU
  is asked) and its (core, vector): each core takes the handler out of its
  own page when it answers, the IOMMU forgets the handler's entries when
  it answers, the handler's memory is held until the record is retired.
  `IssueHandler` is `Busy` while a record the IOMMU has yet to answer
  names the group, while a record that took a handler out of the group's
  table is not retired (review of 4ae7ffc: the index is kept as long as
  the vector; with the rule off the IOMMU's remembered entry stands for
  the new handler of the same index, `CrossedInterrupt`), and while any
  record not yet retired keeps the vector the call would get. That last
  rule is stronger than "until its core has answered" and the model shows
  why: the core answers first, the
  vector goes to a handler of another group, and the IOMMU, which has not
  answered, sends the first group's interrupt to it
  (`JoinBroken::CrossedInterrupt`, found in three steps with the rule
  off). With queues of ready threads an arrival ends a halt like the wake
  from another core, and is not taken between setting the idle word and
  halting; every state of a driver waiting, its device firing, its core
  halting and the manager revoking the device is enumerated, and no
  wake-up is lost.
- *For the kernel.* A core's free vector must be judged against the
  records as well as against the bound handlers; the per-core page is
  written by another core (at `IssueHandler`) only for a vector that no
  record keeps, so the owning core never reads a half-made slot for a
  vector it can still get an interrupt at, except the late arrival the
  note accepts.

**H5-16 as built in `columen-core`** (`core/src/irq.rs`, `core/src/cores.rs`;
the calls have numbers and the kernel crate answers them, the hardware
layer's part is described after this one). One thing is simpler than
the shape the review saw, and the review's two conditions for the core
change with it.

- *Every arrival takes the kernel's lock.* The note had a core's own page
  of slots that the core reads without the lock, with a stamp checked
  before the lock is taken. As built there is no such page and no
  unlocked read: `Kernel::arrive(core, vector, hw)` is one entry like a
  call, under the lock, and does all of it. What it reads are the core's
  *vector words*: two words for each vector (the handler's header place
  and the stamp it was born with) at the end of the core's own block,
  which is kernel memory no capability reaches, is not part of the core's
  record and is not zeroed when a record is retired. They are written
  under the lock by `IssueHandler` and cleared under the lock when that
  core serves a record that names the handler. The review's condition (1),
  the page out of every Frame's reach, holds because the words are in the
  core block; condition (2), the stamp check before the lock, has no
  unlocked reader left to protect and is the comparison `arrive` makes
  under the lock: a vector whose words name a handler that is gone, born
  again, or no longer bound there is `Arrived::Unbound` and delivers
  nothing. **This goes back on C-H5-31 as it was taken**; the review
  has since accepted the bound below, with no unlocked word, and closes
  the finding on the numbers of the storm run under KVM: that finding had an arrival that finds pending
  set counted without the lock, so that a device takes the lock at most
  once for each `Ack`. As built a device takes it for every arrival
  until its entries are off: one that delivers, `MOST_UNANSWERED` (3)
  that are counted, and then whatever the IOMMU had read before it was
  told to forget, which is not waited for. That is bounded for each
  `Ack` but it is more than once, and each of those arrivals waits for
  the lock with every other entry. The lock's hold was 0.11 to 0.20 ms
  at worst on the box. To measure in the storm run: `arrive`'s hold,
  the wait other cores' calls see, and the arrivals counted after the
  storm mark is set, which must not grow with the storm's length.
- *What an arrival answers.* `Nobodys` (no words for the vector),
  `Unbound`, `Counted` (pending was set), `Stormed` (the third unanswered
  arrival: the handler's entries are switched off through
  `Hardware::irq_set(.., false)` and forgotten through `irq_forget`, until
  `Ack`), `Delivered` (the notification is signalled, with what the signal
  did). An arrival on a core that has a record to answer is a fault of the
  caller: the entry path serves first. An arrival clears the core's idle
  word and settles the queues, so a thread it wakes is taken on this core
  at once or its core is told. Pending, the count of unanswered arrivals
  and the storm mark are in the handler's header; `Ack` clears them and
  says whether the entries were off.
- *The object.* Header word A: bound, group, first entry, count, core,
  vector. Three slots like a thread's: the kernel's, the Device copy, the
  notification copy; a capability held there names its holder as a
  thread's does, and the step that empties either slot calls
  `handler_lost`.
- *Records.* A handler that is unbound is an entry of the call's record
  (`What::Handler`): it counts against the record's room (64 handlers
  revoked with their Device go through `Preempted` like 64 mappings), it
  marks the record as one the IOMMU must answer, and the handler's memory
  is held until the record is retired. At post the caller's hardware layer
  switches the entries off and forgets them; each core that serves the
  record clears the vector's words if they still name that handler.
- *`Busy`.* `IssueHandler` is `Busy` while the group's last telling of the
  IOMMU is unanswered, and while any record that is not retired has a
  handler entry of the same group or of the vector the call would get.
  This is the model's three rules; the model's own rule was made exact for
  it (it had counted an unbound handler's group as a group whose Device
  was told, which made `IssueDevice` busy where the kernel is not).
- *Who may take vectors.* `IssueHandler` names any core and takes one of
  its vectors: the IrqControl capability is the right to use up the
  vectors of every core, and whoever holds it (the device manager) is
  trusted with that. A driver gets handlers, never the control.
- *Found by the comparison.* `IssueDevice` for a group whose Device and
  domain went in one call: the kernel answered `Busy` until the IOMMU had
  answered, the model `Done` (the model did not name the group in that
  record). The kernel is right; the model now names it. `AlreadyBound` is
  found by looking at every vector of every core, cores times vectors
  lookups under the lock (Low: a per-group list would make it the span).
- *Lockstep.* The mock machine keeps the IOMMU's table and what it has
  read, the interrupts on their way, and compares after every step: the
  table with the model's `handler_for`, each core's vector words with the
  model's, every remembered entry justified by the table or by a record
  not yet answered. Runs: a random one of handlers issued, bound, fired,
  stormed, acked, revoked and deleted on three cores (4 million steps
  agree), one with threads on ready queues, and hand cases for the kept
  entry and vector, the storm, and a thread woken by an arrival on another
  core and on its own halted core.

**H5-16 as built in the hardware layer** (`hal/src/x86_64/amdvi.rs`, `iommu.rs`,
`x86_64.rs`, `kernel/src/iommu.rs`, `call.rs`, `trap.rs`, the image's waiting
loop). With this a device's interrupt reaches the driver that holds its
handler, on a machine with an AMD IOMMU. What differs from the note is said
first.

- **Every given group has its interrupt table from the boot on**, not from
  its first handler. The boot zeroes one table of 64 entries of four bytes
  for each group (`INTERRUPT_MEMORY`, 16 pages after the watch memory) and
  writes the third word of every kept function's device table entry once:
  table valid, its length, its address, interrupts looked up (`IntCtl` = 2),
  no pass bit; then `INVALIDATE_DEVTAB_ENTRY` and
  `INVALIDATE_INTERRUPT_TABLE` for the function, and a wait for every unit.
  An entry of nought refuses, so a group's interrupts are refused exactly as
  before until a handler's entry is written, and **the device table's
  interrupt word never changes after the boot**: binding and unbinding write
  only table entries (`Machine::irq_set`) and have the units read the table
  again (`irq_forget`, to every unit, for every number the group's functions
  speak under). A function that is in no given group keeps the entry that
  aborts.
- **Entries are the narrow kind only**: remapped, fixed delivery, physical
  destination of eight bits, vector. A machine with a processor whose
  number at the interrupt controller is 255 or more gets no vectors at all
  (the boot says so; `IssueHandler` answers `NoVector`). The wide entries of
  x2APIC mode (control bits `GA_EN` and `XTEN`) are owed (Low).
- **Vectors.** A core has `MOST_VECTORS` = 128 for handlers; the kernel's
  vector `n` of a core is the processor's vector 0x30 + `n` (0x30 to 0xaf).
  The kernel gives its cores vectors only where an IOMMU started; on any
  other kernel a device's interrupt at one of these vectors stops the
  machine as before.
- **How an arrival reaches the kernel.** From a program: the entry code
  hands `Entry::Interrupt(vector)` to `call::entered`, which calls
  `Kernel::arrive` under the lock the entry already has, tells the
  interrupt controller (`handled`), and goes back to the program or to the
  queue. Where a core waits (interrupts are on only at its halt): the trap
  returns to the waiting loop **without telling the controller**, and the
  loop, once it has the lock, reads the controller's in-service registers
  (`Machine::in_service`, highest first), calls `arrive` for each and tells
  the controller after each. The in-service registers are the list: nothing
  of the kernel's is written outside the lock. A vector with nobody bound
  is passed over, as in the core.
- **The invariant `arrive` rests on (C-H5-34)**: a core has a record of its
  own only with its interrupt flag clear. The one place the kernel sets the
  flag is the halt of a core with nothing to do, and a call that waits for
  other cores never reaches it. The image checks the flag each time the
  waiting call takes the lock again and stops the machine with "interrupts
  were on where a call waits for other cores". Planted (the flag set in the
  wait loop): six boots of the smoke run stop with those words, none at
  `arrive`.

Tested on the host: the entry and device-table values against written-out
bits (`amdvi`), the table writes and the commands against a recording
processor (`x86_64`), the boot's tables and commands, and one test that goes
through the calls a program makes (`a_devices_interrupt_goes_from_its_groups_
table_to_its_handlers_notification`: bind, the entry on only with a
notification, arrival and one end-of-interrupt each, the storm switch-off at
`MOST_UNANSWERED`, `Ack`, revoke of the Device). Ten planted faults in the new
hal and kernel code, ten found (one only after a test line was added: an
entry written must leave the one beside it).

In the boot test (`columen-smoke.sh`, 154 checks) the root program takes a
handler for the first entry of the `edu` device's group on its own core and,
with a second processor, one for the second entry there; each interrupt
arrives once while the program runs and once while it waits with its core
halted. Then two storms from Vaahana's `edu` (as fast as the machine takes
messages): 20,000 that nobody answers, of which the IOMMU must refuse most
because the kernel switched the entries off, and one without end while the
program calls `Ack` 512 times, with the kernel of a test image saying how
long its lock was held for one interrupt and how long an entry from a
program waited for the lock (`test_image::MEASURE`), against 512 calls with
the device quiet. The test's older messages moved to vector 0xb1 and beyond
the table's end, so that they are still refused and, in the image whose
device tables let interrupts through, still stop the machine.

**Seen so far only on Vaahana's software machine**, which is no evidence of a
processor: of the 20,000, about 200 passed before the entries were off
(192 and 256 in two runs); the kernel counted about 450 arrivals for some
13,500 messages passed during the answered storm (the controller holds one
pending interrupt per vector, so most messages fall together). The numbers
under KVM follow.

**Under KVM** (Vaahana with KVM on the Ryzen box, commit 4089177, boot test
154 of 154 three times with three processors and one boot of the test image
with 16; the box's load was 3.5 to 8 from other work, so the times are a
loaded machine's). Times are counts of the time counter, whose rate the log
does not say; a median is given as the power of two half the values are
under.

| | 3 processors, three runs | 16 processors |
|---|---|---|
| storm nobody answered, 20,000 messages: passed before the entries were off | 18, 34, 46 | 27 |
| answered storm, 512 `Ack`s: messages the IOMMU passed | 221, 24, 225 | 658 |
| the same: arrivals the kernel was told of | 82, 5, 56 | 131 |
| lock held for one arrival: longest | 18,436; 18,788; 43,956 | 14,608 |
| the same: half under | 8,192; 4,096; 8,192 | 8,192 |
| wait for the lock by the program's 514 entries, device quiet: longest | 352; 308; 880 | 352 |
| the same: half under | 64; 64; 128 | 128 |
| the same in the storm: longest | 24,068; 23,980; 48,576 | 19,492 |
| the same: half under | 128; 64; 128 | 256 |

What it says: the unanswered storm costs a few tens of arrivals however
long it is (the kernel's three, and what the unit passed before it had read
its table again), and the rest is refused at the IOMMU. In the answered
storm an entry from a program on another core waits for the lock about as
long as one arrival holds it at the worst, and half the entries wait no
longer than with the device quiet, to within a factor of two to four. The
longest hold for one arrival is some thousand times below the longest hold
by one call of the program in the same runs (about 11 to 14 million counts,
the test image's own line). For the review to judge (C-H5-31).

**After the review of this step** (no High; C-H5-31 and C-H5-34 closed on
the above). The measured lines now end with the time counter's rate, so the
numbers read as time (if the box's counter is its processor's 4.4 thousand
million a second, as the review took it, the longest hold for one arrival
was about 10 microseconds and another core's longest wait went from about
0.2 to about 11). The unanswered storm is 200,000 messages: on Vaahana's
software machine 192 passed, as with 20,000; **the run under KVM with the
longer storm is owed**, and is what shows there that the count does not
grow. The refused messages reach the unit's log as code 2, the kind that is
counted for the device and never stops the kernel. Planted: a core that
waits again without telling the kernel of what it took (the waiting loop
without `devices`): the program's wait never ends and the boot test fails
seven checks at its time limit. The table's length in a device table entry
is pinned by the boot test of the kept functions (the third word, whole).
Where the device has no storm register (QEMU's `edu`) the program says so
and makes none; **the QEMU fallback of the boot test could not be run** in
the cloud session this was written in (its QEMU build was gone, the
installed one is too old), so that path is unverified since this step.

On the box the compiler gave a started core's first function a frame of
4104 bytes where the cloud's gave 4088 (the limit is a page): the state
built there now has a function of its own (`own`, 3784 bytes), and the first
try at this run booted nothing because the image's own check refused it.

Trusted here: the bit positions of the device table entry's third word and
of the table entry, read in two independent sources and exercised by
Vaahana's unit, not checked against AMD's specification or hardware; that a
unit caches table entries only until `INVALIDATE_INTERRUPT_TABLE` (Vaahana's
does, on purpose). QEMU's `edu` has no storm register (see "After the review"
below).


**H5-7 as built** (model, `columen-core`, lockstep; the hardware layer's part
is not written yet). Three things differ from the note above, and each is for
the review.

- *A device is issued, not handed over at boot.* The note had the kernel make a
  `Device` capability for each group at boot and put them in the root CNode. A
  machine can have 256 groups and the root CNode is as large as the loader made
  it, so the kernel now keeps only the memory for the headers
  (`Boot.groups`: 64 bytes a group, zeroed at boot) and makes the object when
  the holder of the IommuControl capability asks:
  `IommuControl.IssueDevice(group, slot)`, the pattern of
  `IrqControl.IssueHandler`. It needs the write right, refuses a number the
  machine has no group for (`BadArgument`) and a group whose device exists
  (`AlreadyMapped`), and takes none of the caller's memory. When the last
  capability to a device is gone the object is gone and the group can be
  issued again, attached to nothing. The authority is where it was: whoever
  holds IommuControl could attach every device before, and can now. The boot
  information has to list the groups by number (owed with the next step).
- *An attachment is no entry in a record.* A call that changes which domain
  stands in front of a group sets a bit for the group, kept beside the record
  for the length of the call (`Kernel.changed`, 256 bits). When the record is
  posted the kernel tells the hardware, for each such group, the domain the
  group is attached to *then* (`Hardware::device_set(group, domain or none)`),
  before anything of a domain is forgotten, and the record waits for the
  IOMMU. So a call that destroys a domain with every group of the machine
  attached still writes one entry (the domain), and no record's size depends
  on the number of devices. `Attach` waits like `Detach`: the IOMMU may
  remember that the device was blocked.
- *A domain left with no device is forgotten whole, at once.* `Detach` of a
  domain's last device (or that device's last capability) names the domain in
  the record like a destroyed one, and `device_forget_domain` goes to the
  units. That is what makes H5-6 safe: nothing is queued for a domain no group
  is attached to, so nothing of it may be left in a unit when the last group
  goes. The joined model checks both halves (`StaleDevice`,
  `UnattachedEntry`).

- *The device table is written (C-H5-8).* At boot the kernel keeps, after the
  units' memory, one word for each number a unit may know a function by
  (`iommu::Function`: unit, number, group): every function once for each unit
  of its segment, and once more under each number the firmware's table says it
  also speaks under. A group's number is the place of its first function, and
  each group has a 128-byte place in the kernel's memory. Every core's machine
  is made with the units and that list. `device_set(group, to)` writes the
  entry of each of the group's numbers (`iommu::set_entry`): the first word,
  which says whether and from where addresses are translated, as a blocked
  one first and as the new one last, the domain's number between; then
  INVALIDATE_DEVTAB_ENTRY for that number; and when all are written,
  INVALIDATE_IOMMU_PAGES for the whole of the group's domain number on every
  unit. The words about interrupts stay as the boot wrote them.
- *A unit knows a domain by its groups.* The domain number in an entry is the
  group's number plus one (zero is what a blocked entry says). So no numbers
  are handed out or taken back, a number never stands for two domains' tables
  without a flush between (every `device_set` flushes it), and a domain with
  several groups costs one command for each when something of it is
  forgotten: the kernel passes `device_forget` and `device_forget_domain` the
  set of groups attached to the domain now. A group taken away by the same
  call was flushed whole by its `device_set`, which comes first.
- *Who answers.* A core that looks at a call that waits first reads what
  every unit has answered (`Machine::answered`, the least of the units'
  answer words) and passes it to `Kernel::iommu_answered`.
- *Run under KVM (2e1548d, 2026-12-23).* On the Ubuntu box with
  `-device amd-iommu`, three runs with 3 processors and one with 16: the
  test program's `device-attach ok` in each, 26 lines ok, the log ends
  with `columen: idle`, 6 functions in 4 groups, the lock held for at most
  0.6 to 0.7 million counts. Without a unit (`--test-no-iommu`) the program
  gets `BadArgument` from `IssueDevice`, as it should; Vaahana names no
  IOMMU and the ordinary test image stops there. That box's compiler puts
  the list of functions in the frame of `kernel::iommu::keep` (the cloud's
  left it in `pci::groups`), so the frame check allows that boot-only
  function the same 8192 bytes. What the run does not show: no device
  did DMA, so a wrong entry or a skipped invalidation would not be seen
  yet (C-H5-14).
- *What an entry never allows (C-H5-15, C-H5-16).* The third and
  fourth words of every entry are 1 and 0, as the boot wrote them:
  interrupt requests of the device are refused, not passed (no
  remapping yet; a driver gets interrupts when that is built). The
  second word is the number alone: the device may not ask the unit for
  translations, so it keeps none. A group has one number in every
  domain, so each `device_set`, to a domain or to blocked, ends with
  every unit told to forget all it holds under the number; the wait
  that answers the record goes on the same buffer after it. The list
  of covered ranges names no unit, so a function is kept for every
  unit of its segment and its entry is the same in each table.
- *Device memory for the root task (H5-8, C-H5-14).* When the units are
  on, the boot reads each function's base address registers
  (`pci::bars`: decoding off, ones written, the register set back) and
  makes a list of ranges (`kernel/src/handed.rs`): configuration space
  first, cut into pieces that are each a power of two with the page of
  every IOMMU's own function in none (`pci::pieces`), then each range
  of registers that is whole pages, below the processor's address
  width, outside the interrupt controllers' addresses, over nothing
  the firmware's map names, over no register the kernel drives and
  over no range already taken. What is refused is counted and said.
  Each range is a device untyped object (`Boot.devices`) in a slot of
  the root task's first table, which has 512 slots now; the boot
  information lists the ranges of registers with segment, bus, device,
  function and register, the pieces of configuration space with the
  function of their first page, and every function with its group
  (table 8; an IOMMU's own has none). The kernel proper is told that
  only the IOMMU functions' pages of configuration space are its own
  (`Boot.owned`), no longer all of it; the boot's own check that no
  firmware table lies in configuration space stays. On a machine with
  no IOMMU nothing is handed out. At most 96 ranges; with QEMU's q35
  there are 22.
- *A device does transfers (H5-11).* The test program
  (`image/root-x86_64`, `Driver::run`) finds QEMU's `edu` device by
  reading configuration space through frames it makes from a piece,
  maps the first page of the device's registers, sets memory decoding
  and bus mastering, issues the group's Device, makes a domain with
  four levels of tables and one page of its own at 16 MiB of the
  domain's addresses, attaches, and has the device copy eight bytes
  from the page and back: they arrive. `Frame.Unmap` of the page's
  capability for the domain, and when the call is back a copy to the
  page writes nothing; mapped again, it arrives; after `Detach`,
  nothing. In the cloud under QEMU 9.2.4 (translated) with
  `-device amd-iommu,pt=off -device edu` (quirk Q-33).
  Under KVM on the Ubuntu box (68edf2c, QEMU 11.0.3,
  `-device amd-iommu,dma-remap=on -device edu`): three runs with 3
  processors and one with 16, `device-dma ok` in each, 22 ranges
  handed out and none left out, the log ends with `columen: idle`.
  The controls: with the unit left at QEMU's default the test fails at
  its first copy, as it must (Q-33); with no `edu` and with no unit
  the program says there is nothing to drive. One planted fault there
  (`device_forget` sends nothing): the copy arrives after
  `Frame.Unmap` is back and the test stops at that step. Logs:
  `~/atrium-vm/columen-h4/committed-68edf2c/`.
- *A device's interrupt is refused (H5-9).* In the same test, with
  the group behind its domain and the device allowed to start
  transfers, the program has the device interrupt in every way there
  is, and runs on:
  - by message, to the first processor: a vector (0x51), then the
    same as each other kind a message can ask for (lowest priority,
    system management, the interrupt that cannot be masked, a
    processor's reset, an interrupt of the old controllers), then a
    vector at an address with bit 4 set;
  - by copying eight bytes to where messages are written
    (0xfee0_0000), which needs no message interrupt at all: the unit
    takes the copy for two messages;
  - by its pin, with the message interrupt off. The kernel uses no
    pin and leaves the I/O interrupt controller masked, so the smoke
    loader unmasks the pins of PCI devices (16 to 23, vector 0x56).
    That controller's interrupts pass the unit under the controller's
    own number (00:14.0 here), whose entry is blocked like every
    other. **Before the kernel uses any pin, that entry needs an
    interrupt table**: until then every pin interrupt is refused,
    which is right while only the local controller is used.
  "Nothing arrived" alone shows little, so the boot test reads the
  emulator's own trace (`-trace amdvi_ir_*`): each of the ten reached
  the unit, six were refused by the entry's interrupt control, three
  for want of a pass bit (system management is refused by the
  emulator before either), and none was passed on.
  The program also asks for a page of the domain at 0xfee0_0000 and
  at 0xfd_f800_0000 and is refused both (`BadArgument`): no driver
  has memory where a device's writes are messages. The entry's two
  fields for the bus's own messages (port I/O, system management) are
  nought, which refuses them, and the entry test names both. QEMU
  does not model the ranges below 1 TiB, so no copy there is tested.
  The control is a boot of its own (`--smoke-open`, C-H5-21): an
  image that writes every entry's interrupt word as nought, so that
  no entry has an interrupt table; the device's first message passes
  and the kernel stops at `an interrupt nothing asked for, while a
  program ran: vector 81`. An entry that says "pass" (planted once)
  is seen only in the trace (quirk Q-34).
  The emulator must be QEMU 10.1 or later for the pin (quirk Q-36);
  the cloud runs 11.0.3 as the Ubuntu box does.
  Under KVM on the Ubuntu box (c116780, QEMU 11.0.3,
  `-machine q35,kernel-irqchip=split -cpu host,+invtsc`,
  `-device amd-iommu,dma-remap=on,intremap=on`,
  `-device edu,dma_mask=0xffffffff`): the test image (`--test`) runs
  to `columen: idle` with `device-dma ok` and
  `device-interrupt none-arrived ok`, the trace shows the seven
  messages and the two of the copy refused and none passed on; the
  control image (`--smoke-open`) stops at vector 81. The pin cannot
  be shown there: with the pins unmasked by the loader
  (`--test-pins`, and every smoke image) the kernel stops at vector
  86 in every run, by a fault of the emulator's and not the unit's
  (quirk Q-37). What those runs do show is `forget_all` at work: the
  eight routes of the pins are asked for again when the unit is told
  to forget, and each is refused. So smoke images are for the
  translating emulator only. Logs:
  `~/atrium-vm/columen-h4/committed-c116780/` (and `committed-8edf4a7/`
  for the run before the unit was told to forget).
  Since the kernel masks every pin itself and the test opens its pins
  only when the unit has answered (C-H5-25, below), the pin is shown
  there too: in the run of 29ffa78 `--test-pins` runs to
  `columen: idle` four times of four, all 64 requests of vector 86
  refused and none passed on
  (`~/atrium-vm/columen-h4/committed-29ffa78/`). With QEMU's interrupt
  remapping off (`intremap=off`) the pin arrives and the kernel stops
  at it: nothing is there to refuse it, and a machine whose unit
  cannot remap interrupts is one the kernel must not open a pin on
  (owed with interrupts for drivers).
- *Who may have a page of configuration space (C-H5-19).* The root
  task, and nobody it starts. A port's page undoes the groups and a
  device's own page moves its registers anywhere, and the kernel
  looked at both once, at boot. The rule is the root task's (system
  spec §8.6): bridge and port pages are never handed on, and a driver
  reaches its device's configuration space only through the root
  task's bus service, which refuses writes to base address registers,
  bus numbers and the capabilities isolation rests on. `Attach`
  reading the group's path again (H5-14) is the kernel's half of this
  and is not built.
- *Which groups are given out, and under which numbers (H5-14, C-H5-9,
  C-H5-22).* The groups that may be given to a driver are numbered from
  nought with none left out, in the order of their first functions:
  every number below the count the core is told is a group's, and
  `IssueDevice` refuses any other. (Until 2026-12-23 a group's number
  was the place of its first function among all functions, so a number
  that was no group's could be issued, and attaching it wrote nothing.)
  A group is **not given out** if the firmware asks, for any function
  of it, that memory be mapped as it is or left out of translation (an
  IVMD block: for that function, for a range with it, for every
  device, or for a number the function also speaks under; a block of a
  kind that is not known counts for every device). Such a group has no
  number, nothing of it is kept for the machine that runs, its entries
  stay as every function's begin, blocked, and the root task is told
  its functions have no group. The boot says how many functions that
  is and how many groups are given; on a machine whose firmware asks
  it for every device nothing can be driven, and that line is how it
  is known.
- *The exclusion range (C-H5-23).* A unit has a range of memory that
  transfers reach untranslated, for the devices whose entry allows it
  or, with one bit, for all. No entry the kernel makes allows it (the
  entry test), and `start` writes the range's base and limit as nought
  and reads the base back before the unit is switched on: a unit whose
  range stays in use is refused (`Exclusion`). The boot test has the
  firmware leave a range in use for every device and finds it gone.
- *A unit just switched on forgets what it held (C-H5-24).* After the
  control register is written and before the first wait, the unit is
  told to forget everything: every device's entry, every interrupt
  table, every translation, with the one command for it where the unit
  says it has that (extended features bit 6), else number by number
  (65536 entries, 65536 interrupt tables, 65536 domains). The tables
  changed from the firmware's to the kernel's, and a unit is told of
  every change to its tables; until 2026-12-23 it was told of none of
  this one. Found by the first run of the interrupt tests under KVM
  (8edf4a7): an interrupt route made while the unit was off stayed in
  use after it was on with every entry blocked, and a pin interrupt
  arrived. On a real unit the same holds for whatever it read while
  the firmware had it on.
- *No pin interrupts before a unit judges it (C-H5-25).* On the boot
  core, before any unit is touched, the kernel sets up and masks the
  two old interrupt controllers and reads both masks back, then masks
  every pin of every I/O interrupt controller the firmware names
  (`hal/src/x86_64/ioapic.rs`: the masked word of a pin first, then the word
  that says where it would go, both read back; a controller that says
  it has more than 120 pins cannot be). A line or pin that does not
  read back masked stops the boot with no unit touched. The firmware
  leaves pins open, and from the moment a unit that was on goes off
  until it is on with the kernel's tables nobody judges an interrupt;
  under a hypervisor a route made then goes on being used (Q-37). The
  boot core takes no interrupt in that time: it has taken none since
  the loader and takes the first when it idles or leaves for a
  program. The controllers' pages are in the list of what the kernel
  drives (`devices::Driven`), mapped in its device region and kept
  from everybody else; of each page `Reach` lets through the two
  registers and no more. This is done on a machine without an IOMMU
  too. The kernel proper opens no pin again. A test image (`pins`,
  in every smoke image and `--test-pins`) opens pins 16 to 23 after
  every unit is on, was told to forget and has answered: the loader
  used to open them before the kernel ran, which is what showed
  C-H5-24 and then hid behind Q-37.
- *`Attach` reads the group's path again (H5-14, C-H5-9).* At boot,
  for every group that is given out, the kernel keeps what it read of
  everything that puts the group's devices apart from the others
  (`pci::watches`): of each function of the group, of each function
  of the same devices and of each bridge on the way to one, which
  function it is (vendor and device), the header's layout with the
  bit for more functions, a bridge's three bus numbers, what its
  access control has switched on (the bit that refuses translated
  requests among them), and that a port does not take the device
  below it for one of many functions (ARI); that the functions of its
  devices that are not there are not there; and that nothing is where
  nothing was behind a bridge of the group below which requests turn
  round. Each is four bytes of configuration space, a mask and a
  value, two words kept after the functions' words (512 KiB for the
  most there can be). `DmaDomain.Attach` reads the group's words
  again, inside the call and under the kernel's lock, when nothing
  else refuses the call and before anything is changed
  (`Machine::path_stands`, asked by `Kernel::attach` through its
  `stands` argument; `kernel/src/call.rs`). A word that reads
  otherwise refuses the call with `PathChanged`: nothing is changed,
  the IOMMU is told nothing, and the device stays blocked. A device
  attached before its path changed stays attached: the kernel looks
  when it is asked to let a device through and at no other time, and
  taking it away then is the root task's to do. The bound is said:
  at most 128 reads for one `Attach`, each a read of configuration
  space through the device region (and a scan of the kept words, in
  memory). A group that would need more is not given out, like a
  group the firmware asks memory for, and is counted on the same
  boot line; so is a group with a bus behind one of its bridges that
  configuration space does not reach, and a group below a port that
  has ARI forwarding on (its further functions are not walked).
  What is not watched: a device that appears beside the group on a
  bus where devices are apart anyway is no part of the group; the
  firmware's table of aliases does not change. The model has the
  fact as a bit for each group that the machine sets
  (`State::path_moved`), `attach` refuses with `PathChanged`, and
  the lockstep run changes paths at random and compares the answers;
  in it the kernel is seen to ask once, and for the device's group.
  Host tests: `a_groups_path_is_read_again_and_any_change_of_it_is_seen`
  (twelve changes, each breaking exactly the groups it matters to),
  `a_group_whose_path_cannot_be_read_again_is_not_given_out`,
  `a_groups_path_stands_while_every_word_kept_for_it_reads_as_it_did`,
  the model's `a_device_whose_path_changed_is_not_attached` and the
  lockstep case `a_device_whose_path_changed_is_not_put_behind_a_domain`.
  Not shown in an emulator: nothing there changes a path under the
  kernel (a hot-plug test is owed with a machine that can).
  *What is watched above a group (C-H5-28).* Every bridge with the
  group's devices behind it is watched for the group, member or not
  and however far up: a port that keeps what is below it apart is
  where the group ends, so it is not a member, and its state is what
  the group relies on. Of each: who it is, its header, its three bus
  numbers (a bridge numbered anew moves the numbers the unit knows the
  group's devices by), what it has switched on of access control
  (source validation, translation blocking and the rest of that
  word), and ARI forwarding. Test
  `every_bridge_above_a_group_is_watched_for_it_however_far_up` (an
  endpoint below a root port and a switch's two ports; seven changes
  above it). The firmware's IVRS is not read again: it does not
  change after boot.
  *What the check is for.* Configuration space is written only by the
  root program's bus service, which is trusted; a driver cannot. So
  the check stands against firmware, system management code and
  hot-plug, not against drivers, and only at the moment of `Attach`:
  a path that changes later is for the event log (H5-10) and, with a
  machine that has it, hot-plug to see.
  *Its cost.* `Attach` is the one call whose hold of the kernel's lock
  grows with configuration reads: at most 128, each a read that is
  not cached (well under a microsecond on a machine, an exit to the
  emulator under KVM). The lock's longest hold with an `Attach` in it
  is owed from the next box run.
  On the Ubuntu box under KVM (8ca39c0, logs
  `~/atrium-vm/columen-h4/committed-8ca39c0/`): the test image with
  the pins opened ran four times (3 processors three times, 16 once),
  each to idle with `device-attach ok` and `device-dma ok`, so the
  words kept at boot read the same through real configuration space
  at the call; 7 functions in 5 groups, none held back. This box's
  compiler passed the frames check too.
- *The unit's log (H5-10), as built.* Each unit gets a page for its
  event log (256 events, the smallest a unit takes) beside its command
  page, in the units' memory, which the kernel proper cannot load or
  store. `iommu::start` clears the page, names it to the unit, sets
  where the reader and the writer stand to nought and clears the marks
  of an overflow and of an owed interrupt, all before the unit is on;
  the control register is then on, commands, log (0x1005), and still no
  interrupt of the unit's own. `iommu::events` is one look: where the
  unit writes is taken only as an offset into the log on an event's
  boundary, at most 32 events are read, and of an event only the code
  is acted on, and only to pick whose doing it is
  (`amdvi::Kind`): a device's refused access (2), a device's request
  that no device may make (8, 9), the unit's own (1, 3 to 7), or
  unknown. The device number and the address are said or counted,
  never followed. The first three are counted in four words beside the
  unit's answer word (`iommu::Seen`), with how often the log was full.
  A full log is never an error, since a device can fill it at will: it
  is counted, and when it has been read to its end the log is switched
  off, the mark cleared, and switched on again with the control
  register read back. A fault of the unit's own is one
  (`Refused::Fault`): at boot it stops the boot, afterwards it breaks
  the machine (`Broken::UnitFault`), because the unit says it could not
  take what the kernel wrote or the hardware is faulty. An invalidation
  a device did not answer in time (7) is counted with those: no device
  is given address translation of its own yet (H5-14), so it cannot
  happen, and if it does the wait the kernel relies on did not hold.
  *When it is looked at.* At boot once every unit is started (up to 16
  looks each; anything found is said in one line), by the running
  machine whenever it queues a wait on the units
  (`Machine::device_wait`, so with every `Attach`, `Detach` and
  removal from a domain), and in a test image when the program asks
  (`test_image::EVENTS`, answered with the count and the last event).
  A device refused as fast as it can ask costs each look 32 events and
  no more. Nobody is told of a device's refused access yet beyond the
  counts; who hears of it (the driver's supervisor) is with interrupts
  for drivers.
  Tests: `what_a_unit_logged_is_read_counted_by_kind_and_given_back`,
  `one_look_at_a_log_is_bounded_and_the_log_goes_round`,
  `a_full_log_is_counted_and_started_again_and_is_no_error`,
  `a_fault_of_the_units_own_is_returned_and_nothing_after_it_is_read`,
  `the_units_logs_are_looked_at_with_every_wait_and_a_units_own_fault_breaks_the_machine`,
  and in the kernel's boot tests a unit that logs a fault of its own
  when its log goes on (the boot stops) and one that logs 40 refused
  accesses (said, counted, nothing stopped). In the emulator the test
  program has the device write to a page just taken out of its domain
  and then asks for the log: code 2, the device's number, and that
  address or none. QEMU's device writes its eight bytes as two
  accesses of four, so there are two events, and the cloud's build of
  QEMU writes no address, so the test takes one to four events and an
  address of nought (quirks Q-38 to Q-40).
  On the Ubuntu box under KVM (412578d, logs
  `~/atrium-vm/columen-h4/committed-412578d/`): the test image with
  the pins opened four times (3 processors three times, 16 once),
  each to idle with `device-dma ok` and no line of events at boot;
  QEMU's trace has the two refused accesses, at 0x1000000 and
  0x1000004.
  *The lock's longest hold.* The test image names the entry that held
  the kernel's lock longest. Under KVM on the box (58cf846, six runs,
  logs `committed-58cf846/`, the box busy with other work at a load
  of 13) it was `DmaDomain.Attach` in four runs and `DmaDomain.Detach`
  in two, 2.0 to 3.2 million counts of a counter at 4.4 thousand
  million a second: 0.45 to 0.72 ms. `Detach` reads no path, so what
  takes the time is telling the units (each register write and each
  command is a way out to the emulator there), not the configuration
  reads of `Attach`. In the cloud's translator the longest is a
  `Frame.Unmap`. No machine has measured it yet.
  *On Vaahana.* The first run of the kernel on a unit that is not
  QEMU's (Vaahana's own AMD unit and test device, its pull request
  155, 2026-12-23, by the thread that builds it): the test image
  boots with the unit, the device behind a root port with access
  control, 3 and 16 processors, with and without the one command that
  forgets everything: every line ok. It found a fault of the test
  program's: the program read the device's registers before it
  switched the device's memory decoding on, which QEMU's firmware
  leaves on and Vaahana's does not. Decoding is now switched on
  first.
- *A group is issued again only when the IOMMU has answered.* The kernel
  keeps, beside each group's header, the number of the record that last told
  the IOMMU where the group stands. While the IOMMU has yet to answer that
  record `IssueDevice` is `Busy` (C-H5-10): the next holder never attaches a
  group the IOMMU may still let through to where the last device stood.
- *A domain's top table is part of what the IOMMU is told.* What a unit reads
  of a group's entry leads to the top table of the group's domain. So
  `device_set` names the domain and its top table together (or neither: a
  group attached to a domain with no top table is blocked like one attached
  to nothing), and a call that changes the top table of a domain with a
  device attached tells the IOMMU again and waits for it: taking the table
  out, which waited already, and putting one in, which is the one call that
  adds something and still waits. The lockstep run checks at every touch by
  a device that the table the kernel named is the one the domain has.

The header words: a Device keeps its domain's header and birth stamp, a DMA
domain the number of devices attached; a domain's devices are found by one look
at each group's header (no list). Tests: `model/tests/devices.rs`,
`model/tests/joined_devices.rs` (every interleaving of seven steps with two
cores, two devices and two domains), the lockstep run (devices are issued,
attached and taken away in the random runs with one core and with three; the
run counts calls that waited for the IOMMU both ways, a device refused for want
of a group behind its domain and a device let through after the kernel had
taken it away), and two cases by hand.

**As built so far**:

- The device region (H5-15 with its review), the first piece the boot uses:
  `paging::DEVICES` is `0xffff_a000_0000_0000`, between the direct map and
  the window, for addresses below 2^45 (`MOST_DEVICES`; the note said 2^46,
  which has no room in one piece: registers beyond it stop the boot like
  registers above the processor's width, with a line, H5-13).
  `paging::map_devices(pages, root, base, bytes)` maps a range with a page
  of 2 MiB only where all of it lies in that range and pages of 4 KiB at the
  ends (C-H5-3; host test with configuration space from bus 1), and refuses
  what is mapped already. `paging::check_half_with(.., devices)` looks at
  the whole half and in the region takes only pages of those two sizes with
  exactly a device page's bits (the processor's two marks aside), each
  address at its own place, wholly inside what the caller says is driven;
  `check_half` as before takes nothing there, so the loader's tables with a
  device region are refused. `check_copied_half` is the same look of the 256
  words of a half kept by itself (C-H5-4). The kernel makes the region in `own::make`, the
  step that makes its own pages, from the units' registers and the MCFG's
  ranges (not the interrupt controllers' pages), with
  `paging::device_tables` more pages of tables in the same block; the look
  after it compares the count of device pages with what was made, and says
  one line. C-H5-2: after the kernel's half is copied to the page every
  later top table is made from, the look is taken of *that copy* and
  compared with both counts; with the device region's entry left out of the
  copy the boot stops with "the kernel's half that every address space gets
  is not as it was made" (planted, and found by that line). Nothing reads or
  writes through the region yet, so no processor has been asked to walk
  these entries: the run under KVM is due with the first register touched.
  14 planted faults: 12 found; 2 change nothing that can be seen (a page of
  1 GiB is refused by its bits before its level is asked; the count
  compared after the copy is the plant above, seen from its other side).
- The boot step (H5-1, H5-2), as built:
  - *One way to a device's registers.* `hal/src/devices.rs`: `Driven::of`
    makes the one list from the IVRS and the MCFG (each unit's 512 KiB, each
    range of configuration space); the boot maps exactly `Driven::ranges` and
    holds its looks to `Driven::holds`. `Reach<R: Raw>` lets an access
    through only if it is a register of a listed unit (8 bytes on a multiple
    of 8) or lies in configuration space (2 or 4 bytes on their multiple),
    and implements `pci::Config` and the tables' `Bytes` over it. **No write
    reaches an IOMMU's own function, from anywhere**: the review asked that
    only the IOMMU's own code may; that code needs none (the firmware set the
    function up and the unit is driven by its registers), so there is no
    such path at all, and a write that is tried is counted and stops the
    boot (`Why::Writes`). Reads of that function are allowed: the walks need
    its header to go on to the functions beside it.
  - *The accesses* are in `arch-x86_64` (`Devices`, six `mov`s through the
    accumulator, quirk Q-32), made by `Core::devices` for the boot and by
    `Devices::as_the_firmware_maps` for the loader.
  - *One unit's order of writes* is `hal/src/x86_64/iommu.rs`, over a trait, under
    host test: `off` (a unit the firmware left with anything set in its
    control register gets the whole register cleared, must read nought,
    and is then waited for, `OFF_LOOKS` looks at most, until its status
    says that no command is read and no log written; no other register
    of it is written before that: the review of b485f96; where the
    firmware's reader and the unit's writer stood in its event log is
    read before and said if they differ, `left_unread`), `start` (the 65 536 entries
    blocked, the answer word, then table base, command buffer, head, tail,
    exclusion base nought, control, read back equal), `command`, `wait`.
    `x86_64::Machine` goes through the same functions.
  - *The boot's order* is `kernel/src/iommu.rs` `start`, called on the boot
    core after the kernel's own tables are loaded (a fault from here on is
    said) and before the kernel proper's memory is taken: (1) every function
    is looked at, nothing written, and one that may start transfers stops
    the boot before any unit is touched; (2) every unit that was on goes
    off; (3) each unit is started in memory of its own (2 MiB of table, a
    page of commands, a page for the answer word; one block for all units,
    said to the root task as `Why::Iommu`, in no untyped memory) and answers
    one wait within `WAIT_LOOKS` (2^22 looks), after which its answer word
    is nought again, since the numbers of waits are the kernel's from then
    on; (4) every function is behind a unit and no unit is hidden; (5) the
    groups are found, which switches access control on at the ports that
    have it. Lines: "N iommus on, every device blocked; M were on and went
    off first; answered at look L" and "F functions behind them, none may
    start transfers, in G groups".
  - *No IOMMU, no boot*: `Stopped::NoIommu`. `Platform::without_iommu` is
    true only in an image built with the feature `no-iommu` (the smoke
    images, and `scripts/columen-image.sh --test-no-iommu` for an emulator
    that has none, such as Vaahana today); such an image says "IMAGE FOR A
    MACHINE WITHOUT AN IOMMU" first and "NO IOMMU: a device that may start
    transfers writes where it likes" where the step would be, and the image
    script refuses those words in any other kind. A machine that has a unit
    gets it started whatever the image waives.
  - *The loader* (H5-2) reads the MCFG and the IVRS where the firmware has
    them, and right after it has left the firmware it takes bus mastering
    from every function (`pci::quiet`, the IOMMUs' own left alone) and says
    "after the firmware, bus mastering taken from C of F functions" on the
    serial port (the firmware's console is gone by then). A function that
    keeps the bit is refused by the kernel, which looks at every one again.
    Until 31 December 2026 it did this before leaving too, and the boot
    stopped for good with a writable FAT volume attached (H5-2).
    It does so with or without an IVRS (the review of b485f96):
    an image for a machine with no IOMMU starts from the state the real
    one starts from.
  - *The units' memory is out of the kernel proper's reach*: it leaves
    free memory before the kernel's `Ram` is made from what is free, and
    a host test holds that a load or a store of a unit's table, command
    page or answer word through the kernel's memory is refused. The boot
    says where each unit's registers and table are.
  - *Not in this step*: the units are not yet handed to the machine that
    runs after the boot (every entry blocks and nothing is asked of a unit
    until a device is given out, H5-7); the event log is not switched on
    (H5-10; it is now, see "The unit's log" above); the groups are counted and said, not yet kept for `Attach`
    (H5-14).
  - *Runs*: QEMU 9.2.4 (translated) with `-device amd-iommu`: "bus mastering
    taken from 6 of 6 functions", "1 iommus on, every device blocked; 0 were
    on and went off first; answered at look 1", "6 functions behind them,
    none may start transfers, in 4 groups", and the test program as before
    (exit 33). A translator is no evidence for what a processor or a real
    unit checks, so the step went to the branch first (b485f96) and was run
    on the Ubuntu box (QEMU 11.0.3 under KVM, `-machine q35 -device
    amd-iommu`, OVMF; Vaahana 0.1.0; logs
    `~/atrium-vm/columen-h4/committed-b485f96/`), 9 runs, all as expected:
    - the test image with the unit, 3 processors three times and 16 once:
      the same four lines with the same numbers (6 of 6, look 1, 6
      functions, 4 groups), 25 of 25 program lines, "columen: idle", exit
      33; the lock's longest hold 0.12 ms in three runs and 0.41 ms in one;
    - the test image with no unit, under KVM and under Vaahana: "columen:
      STOP the firmware names no IOMMU", no program line;
    - the image built with `--test-no-iommu`, under KVM once and Vaahana
      twice: its two lines, 25 of 25, "columen: idle".
    The run found that `scripts/columen-image.sh --test-no-iommu` refused
    its own image (the check of the form extended registers are saved in
    took the kind for a smoke kind); corrected. The unit's registers are at
    QEMU's fixed 0xfed8_0000 there. The follow-up (7c53980: the wait in
    `off`, the loader's walk without an IVRS and its second line, the
    line that says where a unit is) ran there too, 7 runs, all as
    expected (logs `committed-7c53980/`): "an iommu's registers are at
    0xfed80000", the highest register address met so far; the loader's
    second line whole and on its own in every run, "0 more of 6"; under
    Vaahana "3 of 4" and "0 more of 4". A real unit has not been driven yet: the
    box's own (the R9700 machine's) is the first, with H2's bare-metal run.
- `hal/src/pci.rs`, first piece (7f79638): the `Config` trait, `each`,
  `quiet` and `all_quiet` (H5-2), `bars` (H5-8).
- Groups (H5-3 with the review's rule): `pci::groups(config, spaces, iommus)`
  gives every function but an IOMMU's own a group, up to `MOST_FUNCTIONS`
  (256; with more, nothing is known of what stands between them and every
  function listed is one group). Three things put functions together. The
  functions of one device, unless each stands alone: it has access control
  services, and what it can redirect of requests and completions to its
  peers is on (what it cannot redirect it does not do, by that capability's
  definition: this is PCI Express's rule and Linux reads the capability the
  same way, so a later reader should not "mend" it; a function with no such
  capability at all does not stand alone). A function and every bridge on the way to it that does not
  pass: a bridge passes if it is a switch's upstream port, or a root or
  downstream port that can check the source and send requests, completions
  and all else up, and has all four on (and refuses requests that say they
  are translated already, where it can: whether an entry of the IOMMU's
  table without translation refuses those by itself is not confirmed from
  the specification yet, so the port's own refusal is switched on wherever
  there is one); a conventional bridge, a bridge to
  or from conventional PCI and a port without all of that do not. And the
  functions the IVRS lists under one number, with the function of that
  number. The kernel switches the bits on where a function can do them and
  reads them back; one that does not take the write is as one without. A
  bridge whose buses cannot be (none, its own, backwards) is counted and has
  nothing behind it. Both capability lists are walked with a bound and
  within their place. Known limit (C-H5-1, Low): a bus that no bridge leads
  to is taken for a root bus; with a broken bridge above it, functions the
  firmware still lists there would be apart. The root task has
  configuration space and can undo all of this: it is in the critical set
  for what is apart from what, as it is for bus-master enable.

**Questions that were asked of the review.** (1) Is a `Device` object per group the right
carrier for `Attach`, or should `IommuControl` attach by number, with the root
task trusted for which number? (2) Turning a firmware-enabled unit off before
turning it on with our tables: accept the short window, or build the in-place
switch now? (3) Clearing bus-master enable on bridges in the loader: any
firmware known to hang its own exit path on that? (4) One group for everything
below a switch without access control services: too coarse for the box's
slots? (5) Is polling the event log enough until notifications exist?

## 6. The lock, and serving records

- One ticket lock, a word in boot memory (kernel spec §5.4: fair, one lock, measured
  before anything finer). Interrupts are masked while waiting for it and while holding
  it.
- **Nobody waits holding the lock** (§5.5 rule 1). A core whose call is `Waiting`
  releases the lock and loops: take the lock, serve, try to retire, release, `pause`.
- **Every time a core takes the lock it serves first**: all records that wait for it,
  in the order they were posted, in that one locked section (§5.5 rule 6, C-K5-4).
  So a core that spins for the lock needs no poll of its own: the holder never waits,
  the lock is fair, and the core serves as soon as it has it. The interrupt sent by
  `Hardware::interrupt` is only for cores in user mode or idle. This is a narrowing of
  what the model allows (the model lets a core make a call before it serves), so no
  model change is needed. **Built (H0):** the lockstep run has a mode in which a core
  answers before every call, dispatch, yield and saving of registers
  (`three_cores_that_answer_first_run_threads_alike_in_both`). In it no core ever
  enters a call with a thread another core's call has stopped, in any world
  (asserted): the core stopped running it when it answered. So with this lock
  `Ran::Stopped` is not expected to happen at all; the entry check stays as the
  defence it is, and the rule of §5 for it stays.
- **The interrupt for serving** is one fixed vector. Its handler takes the lock (which
  serves) and returns. A core that idles has interrupts on at exactly one instruction
  (`sti; hlt`).
- §5.5 rule 6 allows a core to clear its bit without the lock. Not used in the first
  version: serving is always under the lock. Simpler, and it is what was tested in K5.
- How long a `Waiting` core spins with interrupts masked is bounded by the other cores'
  longest locked section and by the IOMMU's completion. Measured at M1; if the IOMMU
  makes it long, the wait moves to the thread (the core runs others meanwhile), which
  needs "one record per thread" and so a model change. Not now.

## 7. The `Hardware` methods on x86-64

| method | what the processor is told |
|---|---|
| `interrupt(cores)` | one x2APIC IPI per set bit, the serve vector |
| `forget(core, space, vaddr, bits)` | `invlpg` for each 4 KiB page of the range if it is at most 32 pages, else as `forget_space`. Done on the serving core for itself. With no tags a core holds only translations of the space it has loaded, so invalidating for another space is wasted work and never wrong |
| `forget_space(core, space)` | write CR3 again with the same value: everything not global goes, and with it every cached pointer to a table (C19-1) |
| `load_root(core, Some(table))` | CR3 = the table's first page |
| `load_root(core, None)` | CR3 = the kernel's own top table, which maps nothing of any cell (C-K5-1 (b)). An idle core is always in this state |
| `load_registers`, `unload_registers` | §5 |
| `device_forget`, `device_forget_domain`, `device_wait` | §9 |

Intel's manual says `invlpg` also drops every cached table pointer of the current
address space; AMD's manual was not at hand, so that is still to check. The design does
not depend on it: every removal of a table is a `forget_space`.

## 8. Interrupts and time

- x2APIC only (register access by MSR, no mapping). The legacy PIC is masked at boot.
- The timer is the local APIC in TSC deadline mode. Its interrupt calls `Kernel::tick`
  and is the preemption point of long calls.
- Device interrupts go through the IOMMU's interrupt remapping table to `IRQHandler`
  objects and notifications. **Not in this step**: notifications and `IrqControl` are in
  the ABI and the model's plans, not in the core. Until then the remapping table is
  valid and empty, so no device can interrupt.
- The scheduler: the core has `dispatch(core, thread)` and no policy. This step uses the
  smallest thing that boots (the root task's thread on the boot core, run until it
  blocks). The real scheduler (`SchedContext` budgets, kernel spec §8) is a step of the
  core with a model, before more than one cell runs.

## 9. The IOMMU

AMD-Vi first (the R9700 box); VT-d behind the same four functions when a machine needs
it.

- **Boot checks, each a refusal to start with a serial line** (C-K2c2-1): the IVRS
  table is parsed in `hal` (safe code, fuzzed on the host). Exclusion ranges are never
  programmed. A unity-mapped range in the table is recorded, and `Map` into a DMA domain
  refuses a device address inside one. A device the table says must have such a range
  stays blocked in the first version.
- **Every device table entry is valid and blocks** from before the root task exists. A
  domain is bound to a device by a call (C5-3, not in the core yet); unbinding and
  destroying a domain writes the blocking entry back and invalidates it (C-K5-1).
- **ATS stays off at the IOMMU**, which is where it can be enforced: the device table
  entry's I/O TLB enable bit is never set, so a device's translation request is
  refused whatever its own configuration space says (to confirm in AMD's IOMMU
  specification before H1; found so far only in how other kernels use the bit). The
  encoder of entries has no
  parameter for the bit, and a host test asserts it for every entry the encoder can
  make. The next-level value 7 is never written and is `Corrupt` when read.
- `device_forget` and `device_forget_domain` are `INVALIDATE_IOMMU_PAGES` commands;
  `device_wait(serial)` is a `COMPLETION_WAIT` that stores the serial number, 64 bits,
  into a word of boot memory. The core that waits reads that word in its loop (§6) and
  calls `iommu_answered` with it. On VT-d the wait descriptor carries 32 bits: the low
  half is stored and the full number recovered from the newest serial asked, which the
  kernel already keeps; noted for when VT-d is built.
- **PCI configuration space** is device memory the kernel gives only to the root task,
  as its own region, never as part of a device's untyped memory. Whoever writes it can
  move one device's registers over another's, so it belongs with the critical set
  (system spec §2), not with drivers.
  **Not all of it** (review, C-H-4). The IOMMU is itself a PCI function, and its
  configuration space holds its register base and its enable bit: with it the root task
  could switch off every DMA rule. The pages of configuration space of each IOMMU
  function, and of the host bridge where it holds anything the kernel relies on, are
  left out of the region the root task gets (the space is one 4 KiB page per function).
  The legacy way in, I/O ports 0xCF8 and 0xCFC, is denied: there is no port capability
  in the first version at all, and the I/O permission bitmap denies every port.
  What remains trusted to the root task, and goes into the trusted-base table: where
  BARs are placed, including not over the kernel's own registers. Later, when drivers
  get configuration access of their own, the kernel owns the bridge windows and checks
  BAR writes.
- **Device memory** becomes one device untyped object per BAR. **Built (H0):**
  `Boot.devices` is a list; boot refuses a range that overlaps another, or the memory
  the system is made from, or shares a header; the first range's capability is where
  it was in the root CNode and the others go downwards from the slot before the
  SchedControl's (`Boot::device_index_of`; provisional like every root index until
  they are constants of the ABI). The model has `State::with_devices`. The kernel's own registers
  (IOMMU, HPET if used, the serial port) are never in any of them (C15-1).

## 10. Order of building

| step | what | checked by |
|---|---|---|
| H0 | model and core changes this design needs: the kernel's half of a top table (**built**, §4 step 3); device memory as a list (**built**, §9); a serve-first mode in lockstep (**built**, §6); kernel-owned ranges in `Boot` and `Fenced` memory (**built**, C-H0-1); `SetTrapPage` and the judging of a trap (**built**, §5a) | the gate as it is |
| H1 | `columen-hal`: ACPI parsing (MADT, IVRS, MCFG), memory map to regions, register constants, device table entry and command encoders, `Hardware` and `Mem` over a mock `Cpu` | host tests, fuzzing of the parsers, planted faults |
| H2 | `columen-arch-x86_64` primitives, `columen-boot`, the kernel binary: boots on one core to a line on the serial port | QEMU in a cloud session as a first check; Vaahana on the Ubuntu box |
| H3 | the trap path and the root task: a test cell makes every kind of call and reports over serial | the same |
| H4 | more cores: the lock, the serve interrupt, real invalidation; the test cell runs the K5 scenarios on real cores | the same, plus the timings of §6 |
| H5 | the IOMMU: blocked at boot, a DMA domain, completion waits | needs an IOMMU model in the emulator, or the R9700 box |
| H6 (after version 1, not scheduled) | DMA devices with no IOMMU before them: the exposed mark on untyped memory in the model and the core, the class of each bus master read from the platform description, a region firewall programmed at boot where the chip has one (kernel spec §7.2a, MK-D14) | needs arm64 hardware, and in Vaahana a device model that follows its descriptors exactly so a wrong one writes to the wrong place |

### 10a. As built (H1, part 1, 2026-12-21)

Crate `columen/hal` (`columen-hal`): `no_std`, no `unsafe`, no allocation outside its
tests (a gate check, as for the core), depends on the ABI crate and the core only.

- **Firmware tables** (`acpi.rs`). Read through a trait `Bytes` (bytes at a physical
  address), never by a pointer. Root pointer of revision 2 or later with both
  checksums, the 64-bit root table, at most 256 tables listed, a table at most 1 MiB,
  every checksum verified before a field is used, every entry's length checked against
  its kind and the table's end. A list longer than the kernel has room for is an error
  and never a truncation: a processor or an IOMMU the kernel does not know of is one it
  does not control. MADT: processors that run or can be started, each once (the two
  ways firmware lists them agree), at most 63 (the core's limit); I/O APICs and
  interrupt overrides recorded for later. MCFG: whole bus ranges that do not share a
  bus within a segment. IVRS: each IOMMU once however many of its three descriptions
  are present (two that differ are an error), and the ranges firmware asks to be mapped
  for a device, recorded so that such a device stays blocked (§9).
  The layouts were written from the specifications as remembered, with no copy of them
  at hand; they are to be compared with real tables at the first boot (QEMU's and the
  R9700 box's), which is a check of H2.
- **The memory map** (`memory.rs`). `Free::from_map`: memory is free where the map says
  so and no other entry touches it, whichever comes first in the map; free entries are
  cut inward to whole pages, everything else outward; nothing below 1 MiB, nothing
  beyond what a processor addresses; at most 256 separate ranges, more is an error.
  `Free::take(bytes, align)` is how the kernel takes its own memory, once, from the
  top. `Free::blocks(most)` gives what is left as blocks whose base is a multiple of
  their power-of-two size, each as large as its place allows: the untyped memory. A
  random test compares all three with a plain list of pages.
- **The AMD IOMMU's values** (`amdvi.rs`). Offsets, the control value (on, commands
  read, nothing else), a full device table of 65536 entries (never a shorter one: a
  device beyond the end of a short table is not translated), one page of commands.
  Two entry encoders, `blocked()` and `translating(root, levels, domain)`. There is no
  parameter for the bit that lets a device keep translations (ATS), none for the
  exclusion range, none for interrupts passing; a test reads every entry the encoders
  can make back with shifts written a second time and asserts those bits, that no
  undecided bit is set and that the level field is never 7. Commands: completion wait
  that stores the record's serial number, invalidate one page or an aligned power of
  two (always with cached table pointers, C19-1), a whole domain, a device's entry,
  its interrupt table. The field positions were compared with FreeBSD's register
  header (`sys/x86/iommu/amd_reg.h`, BSD-2-Clause, read as a reference; nothing
  copied), since AMD's document could not be fetched from a cloud session.
- **Registers of a kernel call on x86-64** (`columen_abi::x86_64`, kernel spec §5.2):
  trap number `rax`, capability `rdi`, header `rsi`, second capability `rdx`, timeout
  `r10`, message words `r8 r9 r12 r13 r14 r15`; `rcx` and `r11` carry nothing. The
  test holds the spec's sentence to the crate and checks each register has one job.

Planted faults (`/tmp/k1m/runhal.py`): 29, all found (one only after a case was added:
a processor that is not running but can be started).

Found while building, for part 2 or before H2:

- **C-H1-1.** `Boot` takes one range of untyped memory. A real map gives many blocks
  (the random test's maps give up to dozens); `Boot.untyped` must become a list, as
  device memory did in H0, with the model's root slots to match. Until then a kernel
  could hand out only the largest block.
- The thread object had no room for registers: it was 2 KiB and the extended state
  alone is up to about 2.7 KiB (§5). Answered in part 2 (§10b).
- `Hardware` methods get object headers and no memory, and the layer must read where
  a table and a thread's save area are. Answered in part 2 (§10b).

Where it runs: this is a question for Shankar and is asked separately. A cloud session
has neither Vaahana nor hardware virtualisation; QEMU with software emulation can be
installed there and is enough for H2 and H3 as a smoke test. Vaahana is the stated
target (engineering §5), and the Ubuntu box has it and KVM. Nothing of Columen uses the
shared Mac VM.

### 10b. As built (H1, part 2, 2026-12-21)

The review of part 1 found nothing High; its three points are built here.

- **Every device behind an IOMMU, or no boot** (review, C-H1-2, Medium). Blocking
  every device table entry does nothing for a function no IOMMU stands before, or one
  behind an IOMMU the firmware switched off and left out of its table. `acpi.rs` now
  reads the device entries of each IVHD block (one function, a range, an alias, the
  extended forms, the special entries, "all"; kinds it does not know are passed over
  by their size, which can only make the kernel believe less is covered) into ranges
  of covered functions and a list of aliases (needed at H5).
  `every_function_is_behind_an_iommu` walks configuration space where the MCFG says
  it is, reading only, and refuses the machine with `Uncovered(segment, function)` or,
  for a function of class 08/06 that the IVRS does not list, `HiddenIommu`.
  **The window before the IOMMU is on:** a device the firmware left able to write to
  memory can do so until its table entry blocks. So bringing the IOMMUs up is the
  first thing the kernel does after it has its own page tables, before interrupts and
  before any memory becomes untyped; and the loader clears the bus-master bit of
  every function before it leaves the firmware's boot services (H2, with a boot test
  line for it).
- **A table listed twice, or a listed table that cannot be read, is refused**
  (C-H1-3). Processors are only ever started one by one, by their own number, never
  "all but me": one the firmware does not list stays asleep (a rule for H4).
- **What is free is decided here, from the firmware's own numbers** (C-H1-4).
  `Region` carries the UEFI type and attributes; free is type 7 with the write-back
  attribute and without "special purpose". `Free::keep_out` takes out the ranges the
  IVRS asks to be left alone for a device (unity and exclusion), by whole pages.

Then the part the step is named for.

- **The thread object is two pages** (`THREAD_BITS` 13, model and kernel), with two
  places the kernel zeroes and never reads: general registers at byte 2048
  (`THREAD_REGISTERS`) and the extended state at byte 4096 (`THREAD_EXTENDED`).
- **`Hardware` methods are given the kernel's memory** (`mem: &M`) with every object
  they are given. The layer reads where a table or a thread's save area is through it
  for the length of the call and keeps nothing; it needs no second way to the
  kernel's memory. (This replaces the last note of §10a.)
- **`x86_64.rs`: `Cpu`, `TopTable`, `Machine`.** `Cpu` is eight primitives (load the
  root register, `invlpg`, write an MSR, `xsaves`, `xrstors`, fill the return stack,
  read and write a word of the layer's own memory or of a device the kernel drives).
  One `Machine` per core implements `Hardware`:
  - `load_root(None)` loads the kernel's own table: an idle core has nothing of a
    cell's (C-K5-1 (b)). `load_root(Some(table))` reads the table's kernel-half mark
    through the kernel's memory and refuses a table without it (C-H-5: a `TopTable`
    can be made nowhere else).
  - Before a table other than the last one learned from is loaded, the indirect
    predictor is flushed and the return stack filled (C-H-3). "The last one" is a
    table by address and birth stamp, and is forgotten whenever the core is told to
    forget a whole address space: a table can leave one address space and become the
    top of another only through such a record, so the same table loaded again later
    is never taken for the same address space by mistake.
  - `forget` is `invlpg` per page up to 32 pages and a reload of the root above;
    `forget_space` is the reload. No tags, so the address space named is not looked
    at.
  - Registers: one mask for every save and restore. A thread nothing was ever saved
    for (the format word of its area is zero, as `Retype` left it) is given the
    kernel's own fresh state, never what the core held.
  - `interrupt` writes the x2APIC command register once per other core, by that
    core's own number.
  - The IOMMU: `start_iommu` writes all 65536 entries blocked, then the registers,
    then turns it on and reads the control register back. `device_wait` writes one
    completion wait at the tail (both words before the tail moves) to every IOMMU,
    and `answered` is the smallest number any of them has stored. A command buffer
    that stays full is a broken machine, not an overwrite.
  - **Domains have no numbers yet.** While every entry blocks, no IOMMU holds a
    translation and `device_forget` has nothing to do. The machine counts translating
    entries (none can be written yet) and stops if asked to forget with any: binding
    a device (H5) cannot be added without giving domains numbers.
  - Nothing panics and the trait cannot fail, so a request that cannot be right (for
    another core, a table without the kernel's half) leaves the kernel's own table
    loaded and is remembered in `Machine::broken`, which the entry code asks after
    every call and which stops the machine.
- **Under the lockstep runs.** Every world with cores now has three real `Machine`s
  over a recording processor beneath the harness's hardware. Each request of the
  kernel goes through the machine first, and what the machine told the processor is
  compared with what the request needs, said a second time by the harness: the root
  register holds exactly the table's address or the kernel's; a forgotten range is
  every page of it or a reload of the right root; a save goes to the thread's own
  area with the full mask; a restore comes from that area if this thread (by birth
  stamp) was saved there and from the fresh state otherwise; and a core that is
  dispatched into another address space than its last has flushed its predictors,
  judged from what the kernel says the core runs, not from the machine's memory.
  In one gate run: about 1,470 loads, 326 changes of address space, 330 fresh starts,
  250 restores, 450 forgets by page.

Not in part 2, on purpose: the control register and MSR constants of bring-up and the
speculation settings (they need a processor to be read back from, so they come with
the arch crate at H2), the trap entry and exit sequences (H3: the stopped call, the
dispatch redirect), and `Boot` with a list of untyped ranges (C-H1-1, before H2).

### 10c. As built (between H1 and H2, 2026-12-21)

**Memory in several ranges (C-H1-1).** `Boot.more` is a list of `MoreMemory { header,
base, bits }`: every block `memory.rs` cuts the free ranges into, after the first,
becomes an untyped object like the first, not zeroed and not read at boot. Its
capability is in the root CNode at `Boot::memory_index_of(n)`, the slots after the
first untyped object's and below the SchedControl's, so the loader must give the root
CNode enough slots for the blocks it hands over (`Free::blocks(most)` bounds them).
Boot refuses a block that is out of size, not at a multiple of its size, or over
anything else it is told of, its own header included. The boot information that tells
the root task how many there are is H2's.

**The review's notes on part 2.** No entry the kernel writes for a user mapping or a
table has the global bit, so forgetting by address is enough (`pte.rs` test). The
lockstep machines assert that a thread's register area has a zero format word until
the first save. `Machine::interrupt` stops (`Broken::WrongCore`) when asked for its
own core.

### 10d. As built (H2, first boot on one core, 2026-12-21)

**What runs.** `sh scripts/columen-image.sh` builds the kernel for a bare x86-64
machine and then the UEFI loader with the kernel inside it. The loader checks the
processor, reads the kernel's image, builds the page tables, takes the firmware's
memory map, the ACPI root pointer and 64 random bytes if the firmware has them,
leaves the firmware and jumps. The kernel checks the processor again, sets the
control registers and reads each back, checks the hand-over, unmaps the lower half,
reads the memory map and the ACPI tables, takes its own memory, cuts the rest into
blocks, makes its keys, and calls `Kernel::boot`. It says each step on the serial
line and then idles: there is no trap path and no root task yet (H3).
`sh scripts/columen-smoke.sh` boots a smoke build under QEMU with OVMF and reads
the serial line (16 checks).

**Where the code is.**

| crate | what | unsafe |
|---|---|---|
| `columen-hal` (seven new modules) | `features` (which CPUID bits the kernel needs; the control register values and the order of setting them, each read back), `uart` (16550, bounded wait, counts what it drops), `paging` (the kernel's half: 4 KiB pages of the image and stack, 1 GiB pages of the direct map, the walk the tests check them with), `elf` (the kernel's image: page-aligned segments inside the image's range, none writable and executable, the entry inside executed file bytes), `handover` (what the loader passes: 17 words and the memory map, every field checked), `ram` (`Ram`: the kernel's `Mem` over the direct map, refusing every word outside what the firmware called free; `Firmware`: read-only bytes for the table readers), `memory` (`Free::from_regions`, `holds`, `largest_blocks`) | none |
| `columen-kernel` | the boot as one safe function over a `Platform` trait (registers, CPUID, random numbers, words of memory). The whole boot runs on a host in its tests, on a machine made of a map of words | none |
| `columen-arch-x86_64` | the primitives: control registers, MSRs, ports, `RDRAND`, `RDSEED`, the time counter, `HLT`, one word through the direct map, the jump | 21 lines |
| `columen/image/kernel-x86_64` | the entry point, the `Platform` made of the primitives, the panic handler | 2 lines |
| `columen/image/boot-x86_64` | the loader | 23 lines |

The two images are a second workspace (`columen/image/`) because they build for no
host. Everything in them that decides something is a call into the safe crates.

**Differences from §4 as designed, for the review.**

1. **The loader builds the kernel's half, and the kernel keeps it.** §4 step 2 had
   the kernel make its own tables from free memory. As built, the loader builds them
   with `columen_hal::x86_64::paging` in pages the firmware calls loader data, which the
   kernel never counts as free, and the kernel runs on them for good: it clears the
   lower half, copies entries 256 to 511 into the template page for `Boot.kernel_half`,
   and changes nothing else. One builder, tested on a host, instead of two; but the
   loader's tables are in the trusted base (`TRUSTED.md`), and the kernel cannot check
   them beyond running on them.
2. **`Ram`, not `Fenced`.** The kernel's memory is fenced by what it may touch (the
   ranges free at boot, after the kernel's device registers and the firmware's unity
   ranges are taken out), not by a list of what it may not. `Boot.owned` still names
   the local APIC page, every IOAPIC, every IOMMU's registers and every ECAM range, so
   `Kernel::boot`'s overlap loop refuses memory over them (the review's point 1).
3. **Layout.** Direct map at `0xffff_8000_0000_0000`, writable, global, never
   executable, **of what the firmware's map calls memory and of nothing else**
   (`Region::ram`: the loader's and the firmware's code and data, ordinary memory,
   ACPI's two kinds; not reserved, unusable, a device's registers or persistent
   memory). Ranges that touch are one; each is mapped in the largest pages that fit
   inside it, 1 GiB, 2 MiB or 4 KiB, so nothing beside it is mapped. As first built
   the direct map covered everything below the top of memory in 1 GiB pages, device
   registers included, as cached memory; the review (C-H2-5) asked for this before
   the first boot outside an emulator that translates. What follows from it: a table
   the firmware keeps where its map names no memory (some machines put ACPI's tables
   in reserved memory) is not read through the direct map; it is read through the
   window of §5b, as built in §10n. Image at `0xffff_ffff_8000_0000`; the
   linker script makes two segments, code and read-only data, and the kernel has no
   writable data at all. Stack below `0xffff_ffff_4000_0000`.
   **The kernel looks at the loader's tables before it relies on them**
   (`paging::check_half`, review C-H2-7): every entry of the upper half at every
   level; none is the user's; every page is global; none is both written and run;
   the direct map is never run, has each address at its own place and covers only
   what the map handed over calls memory; nothing is mapped outside the direct map
   and the last four gigabytes. Anything else stops the boot before a word is
   written. Tables are read only inside mapped memory.
4. **The boot core's stack is 64 KiB** (256 KiB since §10i), not 16: `Kernel::boot` and the boot's own
   tables (64 blocks, the owned list) are on it. The 16 KiB bound of C48-3 is for the
   stacks cores run calls on, made at H3 and H4 with their guard pages; the boot stack
   has no guard page yet.
5. **At most 64 blocks of memory** go to the root task, the largest; what fits in
   none is counted, said on the serial line and in `Facts`, and the boot stops if it
   is more than a hundredth of what is handed over (the review's point 2). With 768
   MiB under QEMU: 41 blocks, nothing lost.
6. **Keys.** Two numbers from the processor: from its entropy source (`RDSEED`)
   where CPUID says it has one, from its generator (`RDRAND`) for what the source
   did not give within 64 tries. A number of all zeros or all ones is passed over
   (a broken generator has given all ones with its flag set), and the second must
   differ from the first; with neither source the boot stops. They are mixed with
   the firmware's bytes when it gave any, and with the processor's count of time at
   three steps of the boot, which adds little and costs nothing. The kernel says on
   the serial line which sources fed the key. The second half of the firmware's
   bytes is kept apart for the root task and is not in the kernel's key. The
   processor alone is trusted when the firmware gives nothing (review: do not stop).
   The page the kernel's half is copied from is closed to writing once it is written
   (`Ram::seal`, review C-H2-6).
7. **Device memory is not handed out** (`Boot.devices` is empty) and the IOMMU is
   not on. Nothing can use a device yet, since nothing runs; both are H5, and the
   kernel says "NOT YET" for each on the serial line so a log cannot be mistaken.
   `every_function_is_behind_an_iommu` is not called yet for the same reason.
8. **The smoke build.** QEMU 8.2 without hardware virtualisation has no x2APIC, no
   TSC deadline timer, no `XSAVES` and no invariant TSC. A build with the feature
   `smoke` runs without exactly these four (`features::SMOKE_WAIVED`; five since §10k, with the predictor's command; four again since §10s, where x2APIC is no longer waived), prints
   "SMOKE BUILD, NOT A KERNEL TO RUN" for each one the processor lacks, and ends the
   run through the emulator's exit port. Nothing in H2 uses the four. The ordinary
   build refuses such a processor in the loader and again in the kernel. A smoke
   image prints "SMOKE IMAGE" first of all, its loader has its own file name
   (`columen-boot-smoke.efi`), and the image script fails if an ordinary kernel
   image contains those words or a smoke image lacks them.
9. **Leaving the firmware.** Between reading the memory map and leaving, the loader
   asks nothing else of the firmware, and after a refusal only those two calls
   again, three times at most (review C-H2-8).

**On Vaahana (2026-12-21).** The ordinary build of 8759a8a boots on the Ubuntu
machine (Ryzen 9 9900X) under Vaahana 0.1.0 with KVM, three processors, 768 MiB, to
"boot ok", with no feature missing. Under QEMU with KVM it boots with
`-cpu host,+invtsc`; without `+invtsc` the loader stops, rightly, for the invariant
TSC. Vaahana has no exit port, so a smoke image only halts there.

**Checks.** 49 new tests (433 in all). The boot's tests: a usual machine boots and
every byte of free memory is accounted for; the kernel stores to no word outside free
memory (the machine's memory records every store); the key depends on both sources;
each way of stopping; the smoke waiver waives only its four; the source never boots
`Kernel` without the cores' memory (C-H-1, also a gate check). The gate has two new
checks: `columen-kernel` under the same memory rules as the core, and unsafe code
counted against `TRUSTED.md` crate by crate and found nowhere else; the lint check
now requires every crate to take the workspace lints, where before it only looked for
an override. The smoke script's positive control: `COLUMEN_SMOKE_CPU=qemu64` must
fail (the loader names what is missing and stops). Each of the gate's new checks
was seen to fail on a copy with one violation planted (a crate without the lints,
an arch crate without one of its three, a writable static in `columen-kernel`, an
unsafe block outside the ledger and one more inside it). Planted faults:
see the findings register, step H2.

**Not checked, and owed.** Nothing here has run on hardware or on Vaahana. The ACPI
readers have now read QEMU's tables (3 processors, one configuration space) and no
IVRS. The control register values have been set and read back under QEMU only. Owed
at H3: GDT, IDT and TSS (the kernel runs on the firmware's GDT until then, and any
fault resets the machine), `XCR0`, the trap path, the root task and its boot
information, guard pages, the serial port from ACPI's SPCR. At H4: the other cores.
At H5: the IOMMU, device memory, the uncached window.

### 10e. As built (H3 step (a): the kernel's stacks and the processor's tables, 2026-12-22)

The first of the five steps of §5b. From here on a fault of the kernel's is an
entry into the kernel that says what happened and stops, and no longer a reset.

**`columen-hal`**
- `descriptors.rs` (new): the words of the segment table (nothing, kernel code,
  kernel data, user data, user code, the task state segment; no 32-bit code
  segment), of the task state segment (the stack for entries from user mode, four
  stacks of their own, the I/O map beyond the limit) and of an interrupt gate
  (interrupt gate, privilege level 0, the vector's own stack if it has one). `Frame`
  is the 22 words the entry code saves. `WITH_ERROR_CODE` is the one number that
  says for which vectors the processor pushes an error code. 7 tests, with the
  words written out from the manuals' layout and not computed.
- `paging.rs`: the kernel's own region at `OWN` (`0xffff_fffe_c000_0000`, 1 GiB):
  32 pages for each of up to 256 cores, of which 12 are mapped (a call stack of
  16 KiB and four stacks of 8 KiB: non-maskable interrupt, double fault, machine
  check, debug exception) with a page that is never mapped below, between and
  above; then the interrupt table's page at `INTERRUPT_TABLE`. `Stacks::of(core)`,
  `map_own` (4 KiB, global, never run, written only if asked), `own_tables(cores)`
  (how many pages of tables that takes, shown exact by a test). `check_half` knows
  the region: small pages that are never run, and counts them.
- `uart.rs`: `Serial::resume`, a port taken up again without being set again.

**`columen-kernel`**
- `own.rs`: `make` maps every listed core's stacks and writes every core's segment
  table and task state segment (one page each, reached by the processor through the
  direct map, because it writes them) and the one interrupt table, which is mapped
  read-only at `INTERRUPT_TABLE`. All of it is in memory taken **before** the kernel
  proper's `Ram` is made: nothing the kernel proper does can write a stack or a
  table. Pages for tables come zeroed from a pool of exactly `own_tables(cores)`.
- `boot`: refuses a loader that mapped anything in `OWN`; after `make` it looks at
  the kernel's half again with `check_half` and requires exactly the pages just
  made; then `Platform::load_tables`. `Facts` has the boot core's stack top.
- `trap.rs`: `trap(frame, told, log, loud)`, safe, host-tested (4 tests). Every
  entry stops with the vector's name, the address and all registers, except a
  debug exception in kernel mode whose status says one step and nothing else
  (review finding C-H3-1): its trap flag is cleared and the kernel goes on, saying
  so only in a smoke image (C-H3-4). An entry from user mode stops: there is none
  yet.

**`columen-arch-x86_64`** (`entry.rs`, behind the crate's `entry` feature, which only
the kernel's image turns on): 256 stubs of 16 bytes assembled from
`WITH_ERROR_CODE`, one common piece that saves the registers, calls `columen_trap`
and returns with `IRETQ`; `Core::entry`, `Core::load_tables` (`LGDT`, far return,
segment registers, `LTR`, `LIDT`), `Core::run_on` (go on on another stack),
`Entered` (CR2, DR6 read and reset). Unsafe lines 21 to 32; rows in
`columen/TRUSTED.md`.

**The image.** `_start` boots, then goes on on the boot core's own stack
(`on_own_stack`); `columen_trap` is the function the entry code calls. Two more
smoke builds end in a fault made on purpose (`--smoke-undefined`,
`--smoke-overflow`). Later two more of the second kind: a started core's
call stack (`--smoke-overflow-other`), and the stack the debug exception has
for itself, which the kernel reaches by raising that exception from its own
code (`--smoke-overflow-own`).

**What ran.** `sh scripts/columen-smoke.sh`, now three boots and 28 checks: the
stacks of 3 cores and the tables are made and loaded, the boot core runs on its own
stack; a single step in kernel mode is taken and returned from; `UD2` stops with
"vector 6 (invalid opcode)" and the registers; a function that calls itself until
the stack ends stops with "vector 8 (double fault)", the faulting address in the
unmapped page below the stack. Positive controls on copies: without the 16 bytes
dropped before `IRETQ`, with vector 8 taken to have no error code, and with the
double fault on no stack of its own, the script fails (10, 2 and 3 checks; the last
is a reset of the machine, which is what H2 did at every fault). Planted faults in
the safe code: 63, all found (register, step H3 (a)).

**Found on the way (C-H3a-1, Medium, since H2, fixed).** The image script could
put another kernel into the loader than the one it had just looked at. Cargo gives
back an earlier build of the kernel with its earlier time when the features change
back, and then does not see that the loader, which takes the kernel in as bytes,
is out of date: an ordinary loader built after a smoke build could have held the
smoke kernel. The script now copies the kernel under a name of its build's own
before the loader is built, and the loader carries the SHA-256 of the kernel it
took in, which the script compares with the kernel it built and the loader says
on the serial port (review of 57108df).

**On Vaahana (2026-12-22, the Ubuntu machine, commit 57108df).** The ordinary
build boots under Vaahana with KVM (3 processors, 768 MiB) to "idle" in about two
seconds: the stacks of 3 cores and the tables are made and loaded, the boot core
goes on on its own stack, nothing stops. The same under QEMU with KVM
(`-cpu host,+invtsc`). The two fault images under QEMU with KVM stop as under
translation: invalid opcode with the registers, and the double fault with the
faulting address in the page below the stack. The smoke script under translation
there: 28 of 28. Logs: `~/atrium-vm/columen-h3a/` on that machine.

**Not shown, and owed.** That the debug exception's own stack is needed cannot be
shown before there is user mode: a step in kernel mode returns on any stack. The
table says it has one (host test), and the test line with a user's trap flag and a
system call comes at step (c). The non-maskable interrupt's and the machine
check's stacks have never been entered. No entry from user mode exists: no
`SWAPGS`, no GS base, no speculation barriers on entry (steps (c), H4). The other
cores have stacks and tables, and load nothing until H4. `columen_trap` writes to
the serial port without regard to who was writing: with one core and interrupts
off nobody is. The two stack checks of H3-1 (no function's frame above 4 KiB in
the image, and the deepest use of the call stack found by a fill pattern) are not
built: the boot itself still runs on the loader's stack of 64 KiB (256 KiB since §10i), which has an
unmapped page below, and its frame is several pages (the memory map's lists); only
the tail of the boot runs on the call stack. They come with step (c), when calls
run there, and the rule will be about what the trap path can reach.

### 10f. As built (H3 step (b): the floating-point and vector registers, 2026-12-22)

**`columen-hal`**
- `extended.rs` (new): which registers are turned on (`mask`: x87 and SSE always;
  AVX where the processor has the instructions and can save the state; AVX-512
  only with AVX and all three of its parts; never a component the kernel does not
  know, and no supervisor component), `apply` (XCR0 written and read back, the
  supervisor state register written to nothing and read back where there is one,
  then the size of a saved area asked of the processor: it must be between 576 and
  4096 bytes, the page a thread object has, or the boot stops), and `State::first`,
  the words of the state a thread starts in (the two control words at their reset
  values, no component named as changed, the compacted form's mask with its
  mark). 4 tests.
- `registers.rs` (new): a thread's saved registers (20 words at
  `THREAD_REGISTERS`: the sixteen general registers by their encoding number, the
  instruction pointer, the flags, the bases of FS and GS) and `clean`, the one way
  a given value becomes a thread's (review finding C-H-2): instruction pointer,
  stack pointer and both bases must be below `1 << 47` (an address at or above it
  is refused whether canonical or not); of the flags only carry, parity, adjust,
  zero, sign, direction and overflow are kept, and interrupts are on; there is no
  field for a selector or a debug register. `write` stores the cleaned registers
  or nothing. 3 tests, one of them over every bit of the flags.
- `x86_64.rs`: `Cpu::restore` now says whether the processor took the area.
  `Machine::load_registers`: an area nothing was saved into gets the first state;
  an area the processor refuses gets the first state loaded in its place and the
  thread is named once by `Machine::refused()`, for whoever stops it with a fault;
  if the first state itself is refused the machine is broken (`NoFirstState`).
  Which word says "saved" comes from `State::saved_word` (the standard form has
  no mark; the SSE control word, which a processor always writes, serves).

**`columen-kernel`**: `boot` turns the registers on after the control registers
(`Stopped::Extended`), takes one page for the first state with the stacks' memory
(outside `Ram`), and one more only if the image is a test image (`Platform::spare`).
`trap` takes the one recoverable place (`Recover { at, to }`): a general
protection fault in kernel mode at exactly `at` goes on at `to`; everything else as
before. 5 tests in `tests/trap.rs`.

**`columen-arch-x86_64`**: `XGETBV`/`XSETBV`; `columen_restore` in assembly with its
two addresses; `Core::save`, `Core::restore` (a page under the direct map, at a
multiple of 64 bytes, or nothing is done); `Entered::recoverable`. With the crate's
`standard-form` feature the two instructions are `XSAVE` and `XRSTOR`. Unsafe lines
32 to 39.

**Images.** There are test images now and smoke images are one kind of them:
`--test` (every feature needed, the compacted form, for KVM and Vaahana) and
`--smoke` (runs without four features, the standard form, for an emulator that
translates). Both say what they are and the image script refuses either as a
kernel. After the boot a test image loads the first state, saves and loads again,
puts a word no processor accepts into the saved area, and expects the load to be
refused, the kernel to go on, and the first state to load after it:
`COLUMEN-TEST refused-state ok`.

**What ran.** Smoke under QEMU: 31 of 31, with `XRSTOR` refusing the area and the
kernel going on. Planted faults: see the register. On the Ubuntu machine
(Ryzen 9 9900X) the test image of 86b445b ran the compacted form on the real
processor, under QEMU with KVM and under Vaahana with KVM: mask 0xe7 (x87, SSE, AVX,
AVX-512), 2432 bytes saved, `XRSTORS` refused the spoiled area, the kernel went on,
`COLUMEN-TEST refused-state ok`, exit code 33 under QEMU. Vaahana ignores the write
to the exit port and the cores halt at `idle`. Logs there: `~/atrium-vm/columen-h3b/`.

**Not built in this step, and owed.** `Thread.WriteRegisters` and `ReadRegisters`
as calls: the kernel proper has no method for them yet; the function they will go
through is here and the root task's first registers use it at step (d). A user
cannot set floating-point or vector registers through the kernel at all in this
version: there is no call for it, and a saved area is only ever written by the
processor. `Machine::refused()` is asked by nobody yet: the dispatch path that
stops the thread with a fault and tells the core it holds nobody's registers comes
with (c) and (d). The exit to user mode must clean the saved registers again
before `IRET` (c).

### 10g. As built (H3 step (c): the ways in and the way out, 2026-12-22)

**What differs from the note in §5b, and why.**
- *The kernel never uses GS, so no entry has to find out whose base is loaded.*
  H3-3 had every entry that can come from kernel mode read the GS base and compare
  it with the core's block. As built there is nothing to compare: the entry of
  `SYSCALL` is the only code that needs a register to find the kernel's stack
  with, so it alone executes `SWAPGS`, takes the stack, pushes, and executes
  `SWAPGS` again, five instructions later, with interrupts off. Every other entry
  arrives on a stack the processor chose (the task state segment's, or a stack of
  its own) and leaves GS alone. The program's base stays loaded while the kernel
  runs, and the kernel does not read through it. Which core an entry is on comes
  from the stack pointer: all stacks of a core lie in that core's 128 KiB of the
  kernel's own region, so the entry code masks the stack pointer and passes the
  result. The planted fault "an `IRET` with a bad stack segment must not run
  kernel code on the user's GS base" has no subject left: such a fault is a
  kernel fault at a kernel address and stops like any other.
- *`SYSCALL` makes the same frame as an interrupt.* Its entry pushes the five
  words the processor pushes at an interrupt (the user's two segments as
  constants, the stack pointer, the flags from R11, the return address from RCX),
  a zero and a number no vector has (256; 257 for the entry of 32-bit code), and
  joins the common code. There is one frame layout and one way out, `IRETQ`.
- *The registers are saved on the core's stack, not into the thread.* The stub
  pushes them as in step (a); safe code copies them into the thread's area
  (`registers::taken`) and builds what is restored (`registers::leave`). The
  kernel has one stack per core and never sleeps, so the frame at the top of the
  call stack is always "what runs when this entry returns".
- *`SYSENTER` has no stub.* Its segment register is zero, so the processor
  refuses the instruction in the program (general protection; on AMD the
  instruction does not exist in 64-bit mode). Stack and entry are zero as well.
- *`FMASK` also clears the nested-task flag* (finding C-H3c-1 below).

**`columen-hal`**
- `syscall.rs` (new): the eight registers and their values (`STAR` for the
  kernel's segments, `LSTAR`, `CSTAR`, `FMASK` = trap, interrupts, direction,
  nested task, alignment check; the three of `SYSENTER` zero; the base `SWAPGS`
  exchanges = the core's page of tables through the direct map), `apply` (the two
  entries must lie in the image and the page in the kernel's half before anything
  is written; each register is written and read back), the two entry numbers, the
  places in the core's page (the stack is read from the task state segment's own
  word at 0x104, so the entry and the processor cannot disagree; the scratch word
  at 0x200), and the trap page as bytes (`0F 05 C3`, the rest `INT3`) with
  `calls_in`, which finds every place a `SYSCALL` begins. 5 tests.
- `registers.rs`: `taken` (a frame and the two bases as a thread's registers,
  unchecked: they are the thread's own doing), `leave` (the frame that is
  restored: the user's two segments as constants whatever was saved; the flags
  cut to those a program can set itself with interrupts on, so never I/O
  privilege, virtual 8086 or the virtual interrupt pair; the stack pointer as
  saved; the instruction pointer as saved if it is canonical, and else, as
  `SYSCALL` at the last bytes of the user's half saves it, the first address of
  the kernel's half; refused only if a base is not canonical), `canonical`.
  3 more tests.
  **A program's next instruction keeps no core in the kernel** (review finding
  C-FW-2, High). A jump to an address of the kernel's faults with that address as
  the next instruction. Until 29 December 2026 `leave` refused every one at or
  above `1 << 47`, and the image stopped the machine for it, so any program whose
  fault was then answered could stop everything. `IRETQ` to ring 3 takes every
  canonical address, and the fetch from the kernel's half faults there, in the
  program. What a holder of the thread may write (`clean`) is as strict as it was.
- `paging.rs`: the top 16 bytes of a call stack are kept (`Stacks::enter`,
  `Stacks::kept`): the last word is the image's, and the first frame ends below
  it. Every word of a call stack is filled with `STACK_FILL` at boot.

**`columen-kernel`**
- `trap.rs`: an entry whose code segment is the user's is named and not decided
  (`Trapped::User(Entry::Call | Fault | Interrupt)`; a call from 32-bit code is
  an invalid-opcode fault; a non-maskable interrupt or machine check stops
  whoever ran). The single step that is gone on from is now only the one at the
  first instruction of a call entry (`Places`), as the review of (a) asked; any
  other step in the kernel stops. The refused load needs the kernel's code
  segment, vector 13 and the exact address. 7 tests.
- `lib.rs`: after the tables are loaded the ways in are set
  (`Stopped::Calls`); `Facts` has the stack's first frame, the kept word, the
  call stack's memory, the entries and the core's page.

**`columen-arch-x86_64`** (unsafe 49 lines): the two call entries and the label
the way out starts at, in the same assembly; `Core::calls`, `bases`, `set_bases`
(refuses a base the processor would fault on), `Core::leave` (the first way out:
the stack pointer set to a frame, then the common restore), `Entered::kept`
(the image's word at the top of the call stack as a reference),
`Entered::exchanged_base`, `LLDT` with no table in `load_tables`. With the `test`
feature: a program of 256 bytes for the test image. `Core::step` is gone: a step
in the kernel now stops.

**The image.** `columen_trap(frame, own)`. An ordinary image has no program, and
an entry from user mode stops it as before. The standard form of saved registers
is refused at compile time without `smoke`, and `scripts/columen-image.sh`
refuses an image whose restore instruction is not the one of its kind (review of
(b)).

**The first program (test and smoke images only).** Until the root task exists
(step (d)), the test image maps a page of code and a page of stack by hand into
the lower half of the loaded tables, leaves for it through `registers::leave`
and `Core::leave`, and compares every entry with what had to arrive. Each is a
`COLUMEN-TEST` line: a call; a call with the trap flag set (C-H3-1: at most one
step reported at the entry, the call arrives with the flag in the saved flags);
the program's own single step (which arrives on the debug exception's stack and
is handled on the call stack); `INT 0x80` (general protection, error 0x402); a
privileged instruction; `SYSENTER`; a call after the program gave GS a base in
the kernel's half (the base is still loaded at the entry, the kernel's is still
in the exchange register, the kernel got there: review of (b)); a call with the
nested-task flag set; a read of the kernel's image; a write to the program's own
code; a last call. Then it prints how deep the boot core's call stack was used.

**The frame check** (`scripts/columen-frames.py`, run by the image script on
every image): no function takes a page or more of stack, except three that run
only on the loader's stack while the kernel boots (`_start`, `boot`, the two
readers of the memory map), each with its own limit. Largest today: 1864 bytes.

**What ran.** Smoke under QEMU: 46 of 46; the emulator reports no step at the
call entry, the stack was used to 1056 bytes of 16384. Planted faults: see
the register.

**On the Ubuntu machine** (Ryzen 9 9900X; 306f09c under QEMU with KVM and under
Vaahana with KVM): all twelve lines ok, exit code 33, the stack used to 1056
bytes. **The processor reports no step at the call entry** when the mask
register clears the trap flag (0, as the emulator; C-H3-1 asked for this to be
confirmed when built: on Zen 5 the case does not arise, and the debug
exception's own stack and the rule stay for a processor where it does). With
the trap flag left out of the mask on purpose, the processor did report the
step at the entry, on the debug stack with the program's stack pointer still
loaded, and the kernel as it then was cleared the flag and went on: the planted
fault was not caught. Hence the rule as it is now (below).

**After the review of this step and that run** (no High):
- *A step at a call entry is gone on from only if the trap flag is clear in
  the flags it saved.* Set there, the mask register is not what the boot wrote
  and every instruction of the kernel would be stepped: that stops.
- *Every entry from a program is handled on the core's call stack.* The debug
  exception and the non-maskable interrupt arrive on stacks of their own; when
  the saved code segment is a program's, the entry code copies the frame to the
  top of the call stack and goes on there, so "the frame at the top of the call
  stack is what runs next" holds for every entry from a program.
  `Entered::kept` gives the image's context only for a frame at that place, so
  never to an entry that interrupted the kernel.
- *The core comes from the stack pointer and is checked*
  (`paging::core_at`): an entry on a stack that is no core's stops, whoever
  made it.
- `FMASK` clears the resume flag as well. `leave` is tested with I/O privilege
  3 in the saved flags.

**The second run on the Ryzen 9 9900X** (76680f3, 2026-12-22, logs
`~/atrium-vm/columen-h3c2/` there): under QEMU with KVM and under Vaahana all
twelve lines end in ok, no step is reported at the call entry, the call stack is
used to 808 bytes; the smoke script gives 46 of 46. With the trap flag left out
of the mask (planted in a scratch worktree) the kernel now stops at the first
call made with the trap flag set: `STOP kernel fault: vector 1 (debug)` at the
call entry, flags 0x102, exit 35.

**After the review of 76680f3** (closed): before a step at a call entry is gone
on from, the kernel reads the mask register and compares it whole with what the
boot wrote (`Entered::call_mask`, the `mask` argument of `trap`); the trap flag
in the saved flags stays as the second check. The register is read only on that
path, once. A machine check stays on its own stack and stops, with no copy.

**Not built in this step, and owed.** Nothing asks `Machine::refused()` yet: the
hardware layer's machine enters the image with the root task (step (d)), and
with it the rule "leaving for a thread with a refusal not taken up stops". The
trap page's bytes exist and are checked; registering the page is step (d). A
call from the 32-bit entry cannot be made on purpose. Mitigations for
speculation at the entry (C-H-3) are not in.

### 10h. As built (H3 step (d), part 1: the boot information's layout and the seed, 2026-12-22)

**The layout** is `columen_abi::boot`, one module for both sides: the kernel
writes with `Contents::write` (word by word through a function it is given, so
straight into the frames, with no buffer) and the root task reads with
`Info::read`. A header of 16 words (`COLUMEN\0`; version, header words and
number of tables; total words; the first and last empty slot of the root CNode;
its size and the boot processor; the time counter's rate; bytes in no block;
four words of seed), a directory of two words a table (kind, words an entry,
count; place), then the tables: memory blocks (base, bits, slot), device memory
(with the PCI function and base register or "platform"; empty until H5),
configuration space (empty until H5), processors (APIC number, in the kernel's
numbering by place), what the kernel took (base, bytes, why), the capabilities
the root task starts with (what, slot, a value such as the address a frame is
mapped at), what the firmware keeps (step (e)), the PCI functions with the group of each, and, since 2026-12-31,
how the devices of each group send their interrupts: the number and address of the message for entry 0, how many
entries the group has, and how many lines (`Group`). A driver writes `first + n` for entry `n` on every machine.
The count is a power of two and `first` a multiple of it, for plain MSI puts the entry into the low bits. Nothing is a pointer.
A reader skips tables it does not know and the words it does not know at the
end of an entry and of the header; the version changes only when an existing
word changes meaning, and another version is refused. The reader checks every
table of the directory against the words it was given before it reads one,
those of unknown kinds too; at most 2^18 words and 64 tables.

**The seed** (C-H3-2). The boot draws four numbers from the processor instead of
two, each checked against all before it. The key is made as before from the
first two, the kernel's half of the firmware's bytes and the times of three
steps. The seed is the task's half of the firmware's bytes with the other two
numbers, each number reaching two words (once as it is, once stirred); the times
are not in it. `Booted.seed` carries it to where the boot information is written.
A test changes each of the fifteen inputs and asserts that it moves the key or
the seed and never both.

**The time counter's rate** (`features::time_hz`) is CPUID leaf 0x15 when all
three of its numbers are there, else unknown (0 in the header). **Differs from
the note**: leaf 0x16 is not used, since its rates are the nominal ones in MHz
and the kernel hands on no guess. No AMD processor has leaf 0x15, so on the
Ryzen the root task will measure the rate against another clock.

**Owed in (d)**: writing the tables from a boot (the list of what was taken is
not kept yet), the first cell, the machine in the image, the test lines. The
first two are part 2, below.

### 10i. As built (H3 step (d), part 2: the first cell, 2026-12-22)

**Three methods of the core** (`columen-core`, `first.rs`), none of them a call
a program can make yet:

- `Kernel::first_cell()` gives a token, `First`, once: it cannot be copied and
  cannot be made any other way. `write_frame(&First, frame, word, value)` writes
  a word of a frame and is the only way the kernel writes into memory it has
  handed out. The frame is ordinary memory, the capability has read and write,
  the frame is not sealed, this is its only capability, nothing maps it and
  nothing of an old mapping lingers. So what is written is what is sealed
  afterwards, and nobody else can have seen or changed it between. The gate
  refuses the two names anywhere in the kernel, the hardware layer, the
  processor's crate and the image outside `kernel/src/first.rs` (with a planted
  line as its own control): no path from a trap reaches them.
- `write_registers(thread, words)` and `read_registers(thread, words)`
  (`Thread.WriteRegisters`, `ReadRegisters`): the owner's right with write or
  read, at most 384 words, and only for a thread that is not started
  (`NotReady` otherwise: the registers of a running thread are on a processor).
  The core keeps the words and does not know what they mean, so it asks the
  machine before it keeps any: `Hardware::registers_ok(words)`, which for x86-64
  is `registers::clean` on exactly twenty words. No caller can leave the
  question out (review of part 2), and `leave` asks again at every exit to user
  mode: the second is the one that holds, the first gives the caller its answer
  at the call (`BadArgument`). A test writes
  words past the first check and sees `leave` refuse each kind but one: a stack
  pointer is not judged at all, since a program can load any itself.

**The hand-over is version 2**, 19 words: two more name the root task's file
(base and bytes, both zero for none; page-aligned, at most 16 MiB, inside the
direct map). The kernel refuses a file that is not in mapped memory and keeps
its pages out of the free memory, so it lies in no block. **No loader carries a
file yet**: both words are zero in every image until part 3.

**What the boot remembers** (`Told` in `Booted`): the blocks with their slots,
every range it took with the reason (tables, stacks, per-processor pages,
objects, the cores' memory, the test image's spare pages; at most 16, and a boot
that took more stops), the processors in the kernel's numbering, the time
counter's rate, the bytes in no block, the file, the empty slots of the root
CNode and the three control capabilities. The kernel's own image is the
loader's and not in the list; the boot processor is taken to be the first the
firmware lists, which part 3 compares with the processor's own number.

**The first cell** (`columen-kernel`, `first.rs`; `build` on any memory,
`build_from` on a boot's). The file is read first, through `elf::Image::
read_within` (the same reader as the kernel's own image, with the bounds given),
before the token is taken: a file that is no root task makes nothing. Then, all
by calls any holder of the same capabilities could make, out of the smallest
block that has twice the need and at least 4 MiB:

| Address | What | How |
|---|---|---|
| `0x20_0000` up to `0x4000_0000` | the image's segments, as linked | frames of the size the alignment allows, written, sealed, endorsed with one ticket a page where they run, mapped read, or read and run; writable segments are not sealed and are mapped write |
| `0x4000_0000` | the trap page | the three bytes of the call, then breakpoints; sealed, endorsed, mapped to run, registered with `SetTrapPage` (no dispatch entry) |
| `0x4000_2000` | the seed | a frame of its own, written, **not** sealed, mapped read and write here and nowhere else |
| `0x4004_0000` | the boot information | written last, sealed, mapped read only |
| `0x4010_0000` | the stack, 64 KiB | zero, mapped write, nothing mapped below it |

The thread gets the address space and the root CNode, a scheduling context
bound to it, registers (the entry, the stack's top less a word, the boot
information's address as the first argument, everything else zero and the
extended registers in their first state) and is resumed. The boot information
lists every capability made, with what it is and where it is mapped, so the
root task's list and its CNode can be compared. **There is no randomising of
these addresses**: the root task is one fixed program, and what it starts gets
addresses from it.

**Checked on the host** (`kernel/tests/boot.rs`, `mod first_cell`, on real
tables built by `paging` and read back entry by entry): nothing is mapped both
writable and executable; the trap page is registered, sealed and executable at
its address and holds the bytes; nothing a program can reach is in the kernel's
half; the boot information is sealed and read-only and says exactly what the
root CNode holds; the seed is mapped in this address space only and is in no
other frame; every byte of the image is where the file says and the rest is
zero; the file is in no block wherever the loader left it; the list of what was
taken is right for 1, 3 and 63 processors; the token is gone after the cell.
The comparison of the first cell against the model (lockstep) follows with
part 3, as the review agreed.

**The loader's stack was nearly full, and the build did not see it**
(C-H3d-3). `boot` takes 46 KiB of stack in one frame, in a loop of one page at a
time that `scripts/columen-frames.py` counted as one page; with the 2 KiB this
step adds, the smoke boot ran off the 64 KiB and reset (the page below is
unmapped, so nothing was overwritten, and no table for faults is loaded that
early, so nothing was said). The script now reads the loop's size, treats any
other way of moving the stack pointer as too large, and refuses an image whose
boot-only functions together take more than half of the loader's stack, which
it reads from the loader's source; the stack is 256 KiB.

**After the review of part 2** (no High), three things:

- *The machine judges registers*, as above.
- *A fault during the boot is said.* The image's first lines fill
  `descriptors::Early` on the loader's stack (a segment table, a task state
  segment, an interrupt table whose every gate leads to the entry code used
  later, and a stack of 4 KiB that every vector is taken on) and load it. Until
  the boot loads the kernel's own tables, any fault, a stack that ran over
  included, ends in the stop line with the vector and the registers (the entry
  is on a stack that is no core's, which the trap code already refuses). The
  smoke run has an image that executes an undefined instruction right there
  (`--smoke-early`, 4 checks, 50 in all).
- *The check of stack use* (`scripts/columen-frames.py`) now counts pushes and
  alignment, refuses any move of the stack pointer it does not know (the entry
  code's few are named), follows calls and jumps between functions, refuses a
  function that can reach itself (the table check is named with its four
  levels), and adds up the deepest path from each entry against that entry's
  stack: the boot on the loader's (77 KiB of 256), the boot core after it on a
  call stack (1.2 KiB of 16), a trap on the smallest stack it can arrive on
  (1.7 KiB of 8). A call through a constant of the image is followed. Any other
  call through a pointer (90 in 20 functions, all formatting of text) is taken
  to reach the deepest of the 30 functions whose address the image keeps, and
  such calls to nest at most three deep; that is an assumption, beside which
  stands the depth the test image measures (824 bytes). Every image build runs
  the script three more times with a planted fault (a 9 KiB frame, two
  functions calling each other, a frame of unknown size) and fails if one
  passes. Not done: comparing with the compiler's own frame sizes
  (`-Z emit-stack-sizes` needs a nightly compiler; the images build on stable).

**The root task's addresses** are fixed and all of them are in the boot
information's list of capabilities (what, slot, address), so nothing else has
to know them; nothing is mapped below 2 MiB.

**Owed**: the scheduler's time step needs a measured rate where the processor
names none (every AMD one): against the ACPI timer or the HPET, at H4.

### 10j. As built (H3 step (d), part 3a: entries from a program, on the host, 2026-12-22)

Part 3 is in two pushes. This one is everything about an entry from a program
that a host can decide; the next puts it into the image with a root task.

**The machine keeps the general registers** (`hal/src/x86_64.rs`). The image
gives it what the entry code saved (`Machine::arrive`), the call is answered in
them (`registers_mut`), and `depart(mem, thread)` answers the frame to restore
(`registers::leave`), reading the registers from the thread if the machine has
none, as at a thread's first run. When the kernel has a core's registers
unloaded, the general ones are written to the thread with the extended ones, or
dropped with them; when it has a thread's loaded, the machine forgets what it
kept. A core that stops running a thread keeps its registers until another
thread needs the core, as the kernel proper already has it for the extended
ones. **`depart` refuses a thread whose saved extended registers the processor
would not load until `refused()` was taken up** (C-H3b-1): such a thread never
runs with another state by oversight.

**An entry** (`kernel/src/call.rs`, `entered`): a fault of the processor's is
handed back as the thread's fault; an interrupt goes back (nothing is asked of
a device yet); a `SYSCALL` is judged inside `Kernel::run` by where its two
bytes lie (`judge_trap`), so a thread that was stopped on its way in makes no
call: its instruction pointer is put back on the instruction, and the call is
made if it runs again. A call from outside the trap page is the thread's fault
and reads nothing. From the page, the trap number, the capability (a
`SlotAddr`, looked up from the thread's root CNode) and the message header are
read from the registers once; the answer is written to the status register, 0
or the error's number. A call that takes something away has answered only when
`retire` says every core has forgotten it; until other cores are started (H4)
the running core answers for them, since a core that never ran has nothing to
forget. What this kernel does not do yet stops the machine with a name
(`Went::Unbuilt`: an answer for a thread whose registers left the
core, a record nobody answers) instead of going on as if it had.

**What is read so far.** The traps `Call` on an object and `Yield`; the methods
without arguments, `Frame.Unmap`, `Frame.Seal`, `Thread.Suspend`. Every other
trap and method of the ABI answers `Unsupported`; a method of another kind of
object or an unknown label `BadMethod`; argument words where there are none
`BadArgument`; an unknown trap number is the thread's fault, unless a test
image claims the number (its own print call). **Where each method's arguments
lie in the message words is not specified yet** (the kernel spec says only
that capability arguments are slot words): that is a design note of its own
before the rest is read.

**Checked on the host** (`kernel/tests/boot.rs`, the first cell on real tables,
the real `Machine` over a processor that records): the core leaves for the
first cell with exactly the registers it was given; a trap is a call from every
place in the trap page and a fault from the image, from the page's last byte
and from before it, and none of that writes a word or tells the processor
anything; each refusal's number; `Frame.Unmap` has the page out of the tables
and this processor told to forget it when the call answers; a thread that
suspends itself leaves the core with the kernel's own table loaded and goes on
after the call when it runs again, with its registers kept on the core or saved
to the thread between; a thread stopped before its call makes it later; the
refused state.

After the review of d0275bc:

- **Registers come home first.** `read_registers` and `write_registers` take
  the hardware. If a core still holds the thread's registers, the core that
  makes the call saves them to the thread before the area is read or written
  (`Kernel::run_with` gives a call the hardware); asked from outside that core
  the answer is `Busy`.
- **A core starts once, and does nothing before.** Word 3 of a core block
  is set by `Kernel::start_core(core)` alone, which is `Corrupt` the second
  time; nothing clears it. `run`, `dispatch`, `yield_core`, `save_registers`,
  `serve` and `retire` are `Corrupt` for a core without the mark.
  `Kernel::serve_for_unstarted(core)` answers the records for such a core and
  tells no hardware anything; for a started core it is `Corrupt`. The boot
  starts core 0 right after `Kernel::boot`; `call::entered` answers for the
  cores that H4 will start.

### 10k. As built (H3 step (d), part 3b: the first program runs, 2026-12-22)

The kernel image leaves for a program that is a file of its own, built from the
first cell the kernel made by its own calls. The hand-mapped test program of step
(c) is gone (C-H3c-4).

- **The first program** is the crate `columen/image/root-x86_64`: `no_std`, linked
  for 2 MiB (`root.ld`), three parts that each begin at a page. `_start(info)` reads
  the boot information where the kernel mapped it (`Info::length` on the header,
  then `Info::read`), finds its trap page and its thread in the object table, and
  makes every call by `call` to the trap page. There is no root task yet: the
  ordinary program makes one `Yield` and then `Thread.Suspend` on itself. It depends
  on `columen-abi` and nothing else.
- **The loader carries the file** (`COLUMEN_ROOT`, as it carries the kernel): copied
  into pages of its own, `task` and `task_bytes` in the hand-over, its SHA-256 said
  on the serial line and compared by the image script.
- **The image** (`image/kernel-x86_64`): `_start` makes the hardware layer's
  `Machine<Core>` for the boot core (`Setup` from the boot's facts; the kernel's top
  table is the one loaded after the boot) and builds the first cell there, on the
  loader's stack (`first::build_from(booted, words, direct, hw)`; the builder's
  lists are more than a core's stack is for). The processor that boots must be the
  first the firmware lists (`features::controller_id`); otherwise the boot stops.
  On its own stack the boot core has the kernel dispatch the cell's thread, takes
  the frame from `Machine::depart`, loads the two bases and leaves (`Core::leave`).
- **Every entry from the program** reaches `user()` in the image: the base the call
  entry exchanges must be the kernel's page; `Machine::arrive` gets the registers;
  `call::entered` makes the call; then by what it answers: back to the thread
  through `depart`; the core idle, when it runs no thread (the program stopped
  itself); a fault of the thread, which stops the machine with a line, since faults
  are no messages yet; or something unbuilt, which stops it too.
- **`impl Cpu for Core`** in the architecture crate: load a `TopTable`, `INVLPG`,
  the two registers the machine writes, and `columen_fill_returns`, thirty-two calls
  that overwrite the return predictor.
- **The predictor's command is a feature** (`Feature::Barrier`, IBPB, as AMD or as
  Intel reports it). The ordinary build refuses a processor without it. The smoke
  build waives it, the emulator predicts nothing, and `Setup::barrier` keeps the
  machine from writing a register that is not there; the return stack is filled
  everywhere.
- **Only cores that have started are interrupted** when a record is posted
  (`cores.rs`): one that has not takes no interrupt yet and is answered for.
- **The test image's program** (feature `test` of the first program, given by the
  image script to a test or smoke kernel only) makes 18 kinds of entry and says each
  result itself. Two trap numbers that only a test image's kernel answers
  (`columen_abi::test_image`): `SAY`, a line of at most 48 bytes in six registers,
  printed after `COLUMEN-TEST` with anything but plain text replaced; and `EXPECT`,
  which names where the program goes on after its next fault, with the fault's code,
  error and address in three registers. A fault nobody expected stops the machine.
  The lines: a call; a trap number that is none; the call instruction with the trap
  flag (outside the trap page, so also refused as that); its own single step;
  `int 0x80`; a privileged instruction; `SYSENTER`; a base of GS of its own kept
  over a call; the nested-task flag kept over a call; a read of the kernel's image;
  a write to its own code; a write to the boot information; the call instruction
  outside the trap page; a method of another kind of object; an empty slot; a page
  unmapped by a call and then touched; `EXPECT` with an address on its stack, which
  is refused; the last call. Then it suspends itself and
  the kernel says the program left the core.
- **The stack check knows the kernel proper now** (`scripts/columen-frames.py`):
  the image holds all of `columen-core`, and two circles of functions in it are
  named with their bound (`CYCLES`): `clear_leaf`, `detach`, `detach_thread`, twice
  (a thread's own two capabilities are no thread's); `revoke_step`, `destroy_step`,
  `slot_step`, twice (a step of a destruction names its root, and a revoke step that
  is given one starts no other). A circle is counted as one function that takes what
  all of them take, that many times. `columen_fill_returns` is the one function that
  may call into its own middle, and its 256 bytes are counted. The bound for an
  entry is 3016 bytes of a core's stack; the smoke run used 2832.

After the review of 2de36fe (no High):

- **The two bounds are counts in the code.** `clear_leaf`, `detach` and
  `detach_thread` take `rounds` and pass it on; `detach_thread` takes one off for
  each of the thread's own slots it empties and answers `Corrupt` with none left
  (`LEAF_ROUNDS` = 1 from everywhere else). `destroy_step`, `slot_step` and
  `revoke_step` take `rounds` the same way, and `revoke_step` takes one off where
  it steps into a destruction it met (`STEP_ROUNDS` = 1). With either constant at
  0 the tests of `columen-core` and the lockstep run fail (planted, both found),
  which shows that the second round is real and the third is not. What no test
  shows, a function of a circle starting the count again, the gate reads from the
  source (`scripts/columen-rounds.py`, with three planted faults it must refuse).
- **`EXPECT` has four limits.** It holds for one fault (taken when the fault
  comes). Only a fault of the program's comes to it; the kernel's own stop the
  machine in a test image as in any. The kernel answers it only for an address in
  the part of the program's image that is run and holds its entry (`Cell::code`,
  from the file the kernel built the cell from); any other address is a trap
  number that is none, and the program's 18th check makes that fault. And the image
  script refuses an ordinary kernel or first program that holds either of the two
  numbers, and a test image that holds neither.

Not in yet: `Yield` does nothing; a fault of the first program stops the machine;
the processor that boots is taken to be the first listed, not found.

**On a processor (2026-12-22, 2de36fe, Ryzen 9 9900X, logs `~/atrium-vm/columen-h3d/`
on the Ubuntu machine).** The test image under QEMU with KVM (`-cpu host,+invtsc`,
3 cores) and under Vaahana (`x86-sys`, 3 cores): all 17 lines of the program ok on
both, the same lines in the same order, the call stack used to 2832 bytes on both
(as under the translating emulator), the program left the core, no stop. The
ordinary image on both: boots with every feature, the predictor's command among
them (Vaahana passes it through), builds the first cell, leaves for the program,
the program leaves the core, idle. The two differ only in what the firmware hands
over (free memory, the number of blocks, the words of boot information). The 18th
check and the counts in the core came after that run.

### 10l. As built (H3 step (d): calls read by the table of arguments, 2026-12-22)

Review finding C-H3d-7: where a method's arguments lie was written nowhere, so the
kernel read only the three methods that have none.

- **The table** is `columen_abi::arguments::LAYOUTS` (kernel spec §4.2a, which has the
  same table; a test of the crate compares them word for word and requires a row for
  every method, in the methods' order). A row says what the call does with the slot
  of the capability it is made on and what each message word is: a slot with its
  reach, a slot or none, a list of slots to the end, a set of rights, or a number the
  method judges. 27 of the then 57 methods are laid out; the others say so and are
  answered `Unsupported`. `Reach` moved from the core to the ABI crate with the
  table.
- **The kernel reads a call by it** (`columen-kernel` `call.rs`, `Message`): the
  count of words must be the row's, no capabilities are carried, a set of rights has
  no other bit, all before anything is looked up; then each slot is looked up from
  the caller's root CNode with the reach of its word. The six methods of a CNode
  give their slot addresses to the core's `*_at` calls, which know more than a reach
  (what deleting or moving a capability needs depends on the capability); the code
  names the reach it relies on and the table must say the same, else the call is
  not made. **A CNode method is made on the CNode that holds the slot it changes**
  (review finding C-H3d-15): that slot is an index in it (`Word::Index`), turned
  into the address that goes through the capability the call was made on, so that
  capability's rights decide, and it must be one of the root CNode's (for the root
  CNode's own slots, its own capability there). A ticket or grant beside an access
  that is not executable is `BadArgument` from the core's `map` and the model's.
- **Made now:** `Retype`; `Frame.Map`, `Unmap`, `Seal`; `SetTrapPage`, `MapTable`;
  `Thread.SetSpace`, `SetRoot`, `BindSchedContext`, `Resume`, `Suspend`;
  `SchedContext.Unbind`; `PageTable.Unmap`; `Copy`, `CopyOwner`, `Mint`, `Move`,
  `Delete`, `Revoke`; `ExecGrant.Bind`, `Endorse`; `MakeDomain`;
  `SchedControl.Configure`. Words in registers only (six): `Retype` makes at most
  four objects in a call until the IPC buffer is read. Calls that work in steps take
  32 before they answer `Preempted`; the number is provisional.
- **Tests.** On the host a program's calls make a frame, map it, copy, move, revoke
  and delete its capability, seal a second frame, have it endorsed and map it to
  run, and change slots of a second CNode through capabilities with fewer rights
  (`kernel/tests/boot.rs`); eight planted faults in the reading, all found (three
  only after tests were added for them). The test image's program has two more
  checks (it makes a frame, maps and writes it, deletes the capability and faults on
  the address): 20 lines, smoke boot 62 checks.
- **The stack.** With the calls reachable from an entry the bound for one entry is
  5496 bytes of a core's 16 KiB (it was 3016), and the smoke run used 3920.

Not laid out: the methods that need the IPC buffer or objects not built
(`MapBatch`, registers of a thread, endpoints' and notifications' settings,
interrupts, DMA domains' own methods, cores, platform, update).

### 10m. As built (before H4: nothing an entry reaches calls through a pointer, 2026-12-22)

The review of 90426c2 asked that the depth of an entry be read from the
image and not assumed. It is now.

- **`uart::Log`** (`hal/src/uart.rs`): `text`, `hex` (as `{:#x}`) and
  `decimal`, each a plain loop over a small array on the stack. Everything
  that takes text takes a log, by its `write_str` alone. `trap::trap` and
  `trap::stop` take a `Log` and write the same lines as before, byte for
  byte (the tests of `kernel/tests/trap.rs` compare them); in the image
  `user`, `finish`, `idle` and the test image's lines do the same. The boot
  (`_start`, `on_own_stack`, `first_program`, `columen_kernel::boot`) still
  formats with `core::fmt`: it runs once, on stacks with room, and its lines
  carry values of many types.
- **The check** (`scripts/columen-frames.py`): a function that `columen_trap`
  reaches and that calls through a pointer which is no constant of the image
  fails the build (planted fault `pointer`). A constant loaded into a
  register and called from it (`memcpy` is called so) is followed only
  within one run of instructions: no write of the register and no place a
  jump of the function arrives at lies between the load and the call, jump
  tables read from the image (planted fault `gap`: a jump into the gap
  fails the build, and the same lines without the jump are followed). The
  constant is a word of a read-only segment that is a function's address.
- **Each entry against its own stack.** What the kernel does for a program
  is one function of the image, `from_program`, since such an entry is
  always on the call stack. The check reports, and allows half the stack
  for each:

  | entry | bound (test image) | stack |
  |---|---|---|
  | from a program | 5368 | call stack, 16384 |
  | non-maskable interrupt, double fault, machine check, debug exception: `columen_trap` without `from_program` | 1024 each | its own, 8192 |
  | a fault of the kernel's own inside an entry from a program | 6392 | call stack, 16384 (may fill it) |

  The ordinary image: 5352, 1104, 6456. Measured in the smoke boot: see
  the `TEST the call stack was used` line, compared as before.
  (The table is of the day it was written. At 2026-12-27: 6,568 for an
  entry from a program in the test image and 6,280 in the ordinary one,
  after the traps that carry a message and the methods that take no
  capability away were made functions of their own; with
  `COLUMEN_FRAMES_PATH=1` the check prints the deepest path from each
  entry.)

### 10n. As built (H3 step (e): the window on the firmware's tables, 2026-12-22)

The design is the paragraph of §5b. As built it is narrower in one place
and has one rule more.

- **Where.** `paging::WINDOW` is `0xffff_c000_0000_0000`: physical address
  `a` is read at `WINDOW + a`, for `a` below `MOST_DIRECT`. Nothing else is
  ever in those 64 entries of the top table.
- **What is let in** (`columen_kernel::window::Window::open`): a page the
  firmware's map calls reserved (type 0) and does not also call memory, that
  is not in `0xfec0_0000..0x1_0000_0000` (`paging::window_takes`: the
  processor's and the board's fixed registers and the flash, whatever a map
  says), up to 1024 pages in at most 16 ranges that do not touch. ACPI's two
  kinds of memory are in the direct map already and never come here, which
  is the narrowing: the design said "reserved, ACPI or ACPI NVS". A device's
  registers by the map's word, unusable or persistent memory, a kind not
  known and a place the map does not name are refused, and nothing is mapped
  or taken for them.
- **How it is mapped** (`paging::map_window`): present and never run at
  every level, not writable at any, not the user's, not global, pages of
  4 KiB only, and uncached (entry 3 of the page attribute table; the boot
  refuses a machine whose table is not write-back at entry 0 and
  uncacheable at entry 3, `features::control::pat_ok`), so that the
  processor reads the bytes a table's reader asks for and nothing around
  them (review of 887d188). Its tables are 8 pages taken from free memory when the first
  page is let in, zeroed, and written down for the root task as taken.
- **How it is read** (`ram::Windowed`): the reader tries memory first; what
  is not memory is read through the window only after every page the read
  touches was let in. A read half in memory and half not is refused.
- **How it ends.** When the tables are read, or refused, the boot clears the
  window's entries of the top table (`paging::drop_window`) and loads the
  table again; the pages were not global, so the processor keeps nothing.
  The look at the kernel's half that follows (`check_half`, after the
  stacks are made) refuses a table with anything left there. The design
  said "before the root task's first instruction"; it is gone before the
  kernel has made its first object.
- **The rule more.** Reserved says little: firmware calls registers so too.
  After the tables are read, every range of registers they name (the I/O
  interrupt controllers, each IOMMU, each range of configuration space) is
  compared with what was let in, and the boot stops if a table lay in one.
  That is after the read: a register with an effect on being read would
  have had it. Accepted for a table pointer from the firmware itself, and
  written in TRUSTED.md. Narrowed after the review of 887d188: the tables
  are read in the order of what they can name (processors and I/O
  interrupt controllers, then IOMMUs, then configuration space), and the
  registers each names are closed to every later read
  (`Window::never`); if one was let in before, the boot stops there.
  What stays: to find a table, the first four bytes of every table the
  root table lists are read before any is known. And what the map calls
  reserved and also anything else, a device's registers above all, is not
  reserved (`Free::reserved`).
- **What the root task gets of the tables** is still what the boot
  information says (processors, configuration space); frames of the tables
  themselves are not handed out yet.

Checked by: `paging` (2 tests), `ram` (1), `memory` (1), and five boots on
the host machine of `kernel/tests/boot.rs`, whose `through_window` walks the
real tables at every read and fails on a page that is not there or is more
than readable; 22 planted faults, all found (two only after the tests looked
at each entry itself and at the window alone). For real: the smoke boot's
`--smoke-window` loader calls the memory of ACPI's tables reserved and maps
none of it, and the kernel under QEMU reads 8 pages through the window,
finds the same processors and runs the first program as before (smoke boot
69 checks). No machine with such firmware has been tried.

Owed at H4, collected: find the boot processor (C-H3d-13), the serial line
and the boot state shared between cores (C-H3a-2, C-H3a-3), a context word
per core and no `&mut` to one kernel from two cores (C-H3c-6, C-H3c-7), the
measured rate of the time counter, each new core calling `start_core`
first, the longest lock hold of a call of 32 steps, and the page attribute
table looked at on each core. The loader's stack is 512 KiB since the
review (C-H3e-5); the boot's frames take 123 KiB of the 256 KiB the check
allows, and the check fails at the limit as before.

### 10o. As built (H4, part 1: the lock and the clock arithmetic, on the host, 2026-12-22)

Three pieces of §5c that decide and touch no hardware. Nothing in the
image uses them yet.

- **`hal::lock::Ticket<C: Counter>`** (H4-2): two counters, the next number
  and the one served; `take(wait)` takes a number and looks until it is
  served, asking `wait` each time whether to go on, and gives `Stuck
  { waited, serving }` when told no; `give(Held)` serves the next and
  refuses a lock that is not the one served. `Counter` is implemented for
  `AtomicU32`. Tested with 8 threads of 5,000 turns each on a counter
  written in two steps: none lost, the lock had in the order of the
  numbers, also where the numbers go round.
- **`acpi::PowerTimer::read`** (H4-6, C-H4-2): the timer's port and width
  from the fixed description table. The long form wins where it says
  anything; a timer anywhere but in port space is none, and the short form
  is not fallen back on; none where the firmware says the machine has no
  such hardware. Offsets checked against ACPICA's `actbl.h` in FreeBSD.
- **`hal::time`** (H4-6): `counted` (24 or 32 bits, going round), `rate`,
  `agree` (one part in a thousand), and `measure` over a trait of the two
  clocks: from an edge of the timer, 50 ms, twice, the mean if they agree.
  Each wait is bounded by a number of looks; a timer that stands, a window
  twice as long as asked (the timer may have gone round unseen) or two
  measurements that differ give no rate.

After the review of this part (2026-12-22, nothing above Low):

- The lock has a third word, **who holds it** (the core's number and one
  more, 0 for nobody; only the holder writes it). `take(core, wait)` by
  the core that holds it is `Lost::Again` at once, with no wait and no
  number used up; `give` also refuses a name that is not its core's.
  `Stuck` says which core held the lock. A wait given up leaves the lock
  dead, and that is meant: the way that stops the machine never takes it,
  and the others give up in their turn.
- `Counter` says what each use must promise where memory is ordered less
  strictly than on x86: handing out numbers promises nothing else
  (relaxed), the holder's writes carry what it wrote before (release), a
  look sees it (acquire). The host test runs in release mode on 8
  threads, on an x86 machine: that does not test those orderings, which
  wait for a checker (loom) or an arm64 run. Open, Low: C-H4-3.
- The numbers go round after 2^32 takes and are only compared for being
  the same; tested from just below the top.
- **Each look at the timer is bracketed** by two readings of the time
  counter. `measure` first makes 32 looks and takes four times the
  shortest as the longest a look may take; an edge is used only from a
  look no longer than that, so a processor taken away between a reading
  of one clock and the other spoils no measurement. Then up to three
  windows, the mean of the first two that agree.

16 planted faults: 15 found, one after a test was added (a small address
in memory space taken as a port); two of them by a test that never ended
and was killed, which is the way a lock that is never given back shows.
After the review: 12 more, 9 found, the other 3 after tests were added
(a look not bracketed at either end, which three windows had hidden, and
a pair that differs taken).

### 10p. As built (H4, part 2: shared state behind the lock, one core still, 2026-12-22)

- **Which processor boots (H4-3, C-H3d-13).** `columen_kernel::boot` reads
  the processor's own number (`features::controller_id`) and finds it in
  the firmware's list; the place there is the core's number
  (`Facts::core`). The stack the image goes on on, the tables loaded, the
  core started and the processor marked as booting in the boot information
  are that core's. A processor the firmware does not list stops the boot
  (`Stopped::NotListed`). The identifier is read by CPUID here; the read
  from the controller itself (MSR 0x802) comes with the controller in part
  3, and the two are compared then.
- **Pages for the image's state (H4-1).** `Platform::state()` says how
  many pages the image wants for what all cores share and for each core;
  the boot takes them before the kernel proper is given memory, says them
  to the root task as the cores' (`Why::Cores`) and writes nothing there
  (`Facts::shared`, `Facts::locals`). The image asks for 4 and 2.
- **`columen_arch_x86_64::lock::Locked<T>`** holds the ticket lock and the
  value; `lock(core, wait)` gives a `Guard` that derefs to the value and
  gives the lock back when dropped. Three unsafe lines; tested with 8
  threads on the host. `Direct::keep(at, pages, value)` moves a value into
  such pages for good (three more).
- **The image.** `Shared { booted, cell }` lies in the shared pages inside
  a `Locked`; `Local { hw, number, facts, shared, patience, expected }`
  lies in the core's own pages, and the word above the core's call stack
  names it (C-H3c-6). Nothing of the boot stays on the loader's stack
  (C-H3a-3) and there is no `&mut` to the kernel outside a guard
  (C-H3c-7). An entry from a program takes the lock before it looks at
  anything shared and drops it before the way out; the boot core takes it
  to dispatch the first program. The serial line is written by a core that
  has the lock, by the boot core while it is the only one, and by a core
  that stops the machine (C-H3a-2: the last still without the word that
  says who stops, which is part 4).
- **The wait (H4-2).** `hal::lock::Patience`: 1 second, 10 where the
  processor says it runs under a hypervisor (`features::hypervisor`), by
  the time counter where its rate is known and else by a count of looks
  (2^27 for a second). The boot says which. A wait given up, or a core
  that comes for the lock while it has it, stops the machine with a line
  that names the numbers and the holding core.

Not yet: serving on taking the lock is still inside the kernel's `run`
(one core runs, so there is nothing to serve for itself); a smoke image
that shows the lock's stop line needs a second core and comes with part 4.

After the review of this part (2026-12-22, no High; C-H3d-13, C-H3a-3,
C-H3c-6 and C-H3c-7 closed):

- **No way out with the lock.** The guard is not tied to a stack frame, so
  it could be kept past the entry. On every way out of the kernel (back to
  a program, to the first program, to idling) the core asks the lock
  whether its own name is on it (`Local::may_leave`) and stops the machine
  if so. A smoke image (`--smoke-held`) keeps the guard on purpose and
  must stop with that line; with the check taken out, the smoke run fails
  two checks.
- **A lock that does not take back what was given stops the core that
  gives.** `Locked::lock` takes what to do then (`Stop`, by type: no call
  through a pointer on the trap path); the image's `Halt` says the line
  and halts. Tested on the host over a lock whose words the test writes
  (`Locked::over`, `Counter for &C`). `Io::halt` is one more unsafe line
  (61 in the architecture crate).

Checked: 11 planted faults, all found (the first core taken for the one
that boots, in five places; the pages not said or too few; the wait's two
bounds; a guard that does not give). Emulator boot: 71 checks.

### 10q. As built (H4, part 3, first half: the time counter's rate, 2026-12-22)

- The boot reads the fixed description table (`FACP`) last of the
  firmware's tables, through the same reader, and takes the power
  management timer from it only where it is read by port
  (`acpi::PowerTimer`, C-H4-2).
- Where the processor does not say its time counter's rate (CPUID leaf
  0x15: no AMD processor, no emulator) the boot measures it:
  `hal::time::measure` over `Platform::power_timer(port)` and
  `Platform::counter()`, each wait bounded by `TIMER_LOOKS` = 2^21 looks.
  About 100 ms of boot time. The image reads the port with `Io::read_word`
  (one unsafe line; 62 in the architecture crate).
- The rate goes to the root task in the boot information's `time_hz` and
  to the lock's wait (`Patience`), which is then by the time counter. The
  boot says which of the three it is: said by the processor, measured, or
  not known (then nothing is guessed, the wait is counted in looks, and
  no further processor is started).
- **C-H4-6 (Low, open, mine):** the note said the boot information marks a
  measured rate as measured. It does not: the header has no word for it.
  `Facts::time` says it inside the kernel, the boot line says it on the
  serial line, and the ABI's text for `time_hz` now says the rate may be
  a measurement to a part in a thousand. A flag wants a header word and
  goes in with the next change to the boot information's layout.

Checked: host test of the whole boot with a machine whose two clocks
advance at each look (measured to a part in ten thousand in two windows
with a 24-bit timer that goes round in the first; nothing looked at where
the processor says; a timer in memory or no table gives no rate; a port
where nothing counts ends its waits). 6 planted faults, all found, one
after the test's timer was made to go round. Emulator: 2,100,00x,xxx
counts a second in five boots of one run, within 5 parts in a million of
each other (TCG; not a product number).

### 10r. As built (H4, part 3, the host side of starting processors, 2026-12-22)

What decides, written and tested on the host before any of it runs on a
processor. The image uses none of it yet.

- **`features::hypervisor_hz`** (Q-8): the time counter's rate from leaf
  0x4000_0010 where the processor says it runs under a hypervisor and the
  hypervisor's leaves reach that far. The boot takes it after CPUID 0x15
  and before measuring, and says "the hypervisor says". QEMU's software
  emulation has no such leaf, so the smoke boot still measures.
- **`hal::apic`**: `on(registers, number)` puts the controller in x2APIC
  mode by setting bits only and not at all where the firmware left it so
  (Q-7), compares the controller's number with the processor's (H4-3),
  masks the local vectors the controller says it has and no others (a
  write to one that is not there is a fault), and sets the spurious
  vector with the switch on, read back. `command::{init, init_end, start,
  nmi, fixed}` are the command words. `start(starter, id, page, hosted)`
  is the sequence of Q-1 and the wait of Q-2 over a trait for the command
  register, the waiting and the answer; a processor that does not answer
  is reset once more and left.
- **`paging::start_table`**: the four pages a starting processor loads:
  the kernel's half word for word, and below it the start page at its own
  address, to read and run, not written, and no other page. Refuses a
  page not below 1 MiB and tables not below 4 GiB.
- **`Free::low`, `Free::take_below`**: what the map calls free in the
  first megabyte is still never in the free memory; it is looked at apart
  (without the first page, without what anything else in the map
  touches) for the one page a processor starts on (Q-26).
- **`hal::alike::Likeness`** (Q-23, Q-24): the microcode's revision, the
  page attribute table, and the memory type ranges (capability, default,
  fixed, variable) of one processor; `differs` names the first register in
  which another is unlike. The revision is read as each maker says (a
  write of zero and the signature first on Intel's, no write elsewhere);
  registers the processor does not have are not read.

Checked: 25 planted faults, all found.

### 10s. As built (H4, part 3: the other processors run, 2026-12-22)

Every processor the firmware lists is started, set up and compared like
the one that booted, starts with the kernel, and waits; a call that takes
a page away now waits for cores that have started, which answer for
themselves when they are interrupted.

- **The start page** (`hal::start`, `arch::start`). The code is the
  architecture crate's, linked among what is only read and never run
  there: 16-bit code that holds no address. It is copied to a page below
  1 MiB whose last 128 bytes hold everything it reads (`hal::start::at`):
  four flat segments, what `LGDT` reads, the two far jumps' targets, the
  start table, the stack, the entry, one argument, and a word the
  processor exchanges for 1 before anything else (Q-3: one that finds 1
  halts). The parts for 32 and for 64 bits begin at fixed places
  (`PROTECTED`, `LONG`), so the words can be written without knowing the
  code. `Start::check` refuses a page not below 1 MiB, a table not below
  4 GiB, a stack that is no multiple of 16 in the kernel's half, an entry
  outside the image, and code that would lie over the words;
  `others::write_start` writes all 512 words or none. In real mode the
  processor turns the cache on as every other has it (a reset turns it
  off, Q-4), goes to 32 bits, turns on four-level tables, long mode and
  no-execute, loads the start table, goes to 64 bits, takes its stack and
  jumps to the image's `arrived` with the address of its `Wake`. When all
  are started the page is filled with `CLI; HLT; JMP` (`others::quiet`):
  whoever begins there afterwards halts.
- **The boot** takes that page from `Free::low` and four pages below
  4 GiB for the table, makes the table after the kernel's own pages are
  mapped and looked at (so its upper half is the complete one), says
  both, and notes the table's pages as taken. Without either, said, it
  runs alone. It turns its own controller on (`apic::on`) once its tables
  are loaded; a controller that is not as set stops the boot.
- **Arriving** (`kernel::others::arrive`), the same functions in the same
  order as the boot: the processor's own segment, task and interrupt
  tables first (from here a fault is said, Q-30), the features, the
  control registers with the page attribute table, the comparison of
  Q-23 and Q-24 with the giving of ranges, the extended registers (the
  state must be the boot processor's), the ways in with its own page as
  the base the call entry exchanges, its controller with its number
  compared. A processor that fails any of them says why, under the lock,
  and halts with interrupts off; nothing of the kernel's was touched, and
  the others go on. The kernel proper still counts it as a core that has
  not started, and answers records for it as before.
- **The image.** Each core's pages (`Platform::state`) now hold two
  things: what it is started with (`Wake`: its numbers, the kernel's top
  table, the boot's facts, the boot processor's likeness, where the
  shared state is, and one atomic word it answers in), written by the
  boot core and from then on only read by both; and its own state
  (`Local`), which it makes itself. `start_others` masks the legacy
  controller, then for each processor writes the page, sends the commands
  of `apic::start` with waits counted on the time counter (no rate known:
  nobody is started, said), and waits, bounded as a wait for the lock is,
  for the processor to say that it runs or is left out; one that arrived
  and says no more stops the machine. While it waits the boot core writes
  nothing: the serial line is the started processor's, under the lock.
  The first thing a started processor does with the kernel is
  `Kernel::start_core`.
- **Waiting with interrupts on** (`arch::start` `columen_idle`): `STI;
  HLT; CLI; RET`. The one place in the kernel where an interrupt is
  taken, and since `STI` lets none in before the instruction after it,
  only once the core has halted: what the processor saves is the address
  of the `CLI`. `trap()` returns from an interrupt in kernel code only
  when the saved address is that one and interrupts were on in the saved
  flags, and only for two vectors: the one another core sends to have
  records looked at (the controller is told it was handled) and the one
  the controller raises for an interrupt that went away (it is not). Any
  other vector there, and either anywhere else, stops. After the `CLI`
  the core takes the lock, answers its records (`Kernel::serve`) and
  halts again, so an interrupt that arrives between the look and the halt
  is taken as soon as it halts. The boot core waits the same way once the
  first program has left it.
- **A call that waits** (C-H3d-6 becomes H4-8). `call::entered` no longer
  loops with the lock while a started core has not answered: it answers
  for the cores that have not started (`Kernel::has_started`), and if the
  call is still waiting returns `Went::Waiting` with what it needs to go
  on. The image lets the lock go, takes it again and asks `call::waited`,
  for as long as a core waits for the lock; then the machine stops with
  "other cores did not forget what a call took away".

Measured under QEMU 9.2 (translated, three processors; no product
number): two of the test program's calls waited for the other cores, and
each of the two answered both times.

Checked: 12 new host tests; the smoke boot has 88 checks, 13 of them new:
every processor runs, in order, each was given the boot processor's
ranges (Q-28), the calls that waited and the answers of each core, and an
image whose started cores never answer (`--smoke-deaf`) stops at the
first such call. 38 planted faults: 36 found at once, two (a caller that keeps looking with the lock; start tables taken above 4 GiB) after a test was sharpened for each.

Not built yet: a core that stops does not stop the others (part 4, with
the stop word and the non-maskable interrupt, C-H3a-2); nothing runs a
thread on a started core, so C-H4-1 (look at what the core runs after the
guard drops) has nothing to bite on until part 4; an interrupt that
arrives while a program runs is still not said to be handled, which is
right only while no core sends one to a core that runs a program (true
now: only cores that run programs post records, and one core does).

### 10t. As built (H4, part 4, first batch: one stop is one report, 2026-12-22)

- **The stop word** (H4-9, closing C-H3a-2). `columen_hal::x86_64::stopping::Stopping`: a
  word a stopping core claims by compare and exchange, a bit for every core that
  said it runs, and each such core's number at its interrupt controller. `claim`
  gives the caller the numbers of the other cores that run, once, if the word was
  free. Host tests, one with eight threads stopping at once: one wins, each other
  core is told once.
- **Where it is.** A core that stops may have nothing in hand to find shared state
  by (an entry that interrupted the kernel has only its stack), and the kernel's
  image has no part that is written (the loader refuses one, and the smoke boot
  checks it). So the boot takes one more page, all zeros, and maps it for writing
  at a fixed address of the kernel's own, the page after the interrupt table
  (`paging::STOPPING`); a `Stopping` of all zeros is one in which nothing stops
  and no core runs. `columen_arch_x86_64::stopping()` makes the reference
  (unsafe: the kernel's own tables must be loaded). An entry on a stack that is
  no core's, which may be from before those tables, shares nothing and reports
  as before. The first try was a static in the image; the loader stopped at it.
- **Every stop claims before it writes.** `claim_stop` in the image, before each
  line that begins a stop after the other processors may run, and inside `lost`,
  which writes who held the lock. A core that does not get the word halts with
  nothing said. A core that has the word may come again (a lock it did not get,
  then the stop that follows); a fault while it reports does not, and halts.
- **In `trap`**: two more arguments. `stopping`, whether a stop is claimed: the
  non-maskable interrupt is then the claiming core's word and the answer is the new
  `Trapped::Halt`, wherever it found the core and before anything else is looked
  at. `claim`, asked before any stop of `trap`'s own is written; where it is not
  had the answer is `Halt` and nothing is written. Without a claimed stop the same
  interrupt is the machine's own and stops it with a line, as before.
- **Who is told** (Q-30, and the review of 598d00f): only cores that said they run,
  which they do after their own tables are loaded and they have started with the
  kernel. A core that says it runs then looks at the word once, since a stop
  claimed just before was not sent to it. The command is `Io::stop(id)` in the
  architecture crate, which can send nothing else.
- **A processor that is left out is reset** (closing C-H4-9): after it has said why
  and halted, the boot core sends it `INIT` (`apic::park`), so it waits for a
  start-up nobody sends, with no table of the kernel's loaded. The start page is
  quiet by then (Q-3).
- **Memory type ranges, the review's points.** `Likeness::give` takes a second
  function, `forget`, and asks it where global translations were off already, once
  before the cache is switched off and once after it is back: switching them is
  what forgets otherwise, and the function no longer depends on the kernel
  running with them on (latent; the kernel does). A processor that still differs
  after it was given is left out as `Left::NotGiven`, its own line, and never given
  twice. A capability that names more than 32 variable ranges was already refused
  at the boot core, which then starts no other processor
  (`Likeness::read`, `TooMany`; C-H4-11 as the review put it does not arise).
- **Smoke**: 93 checks. The image whose cores never answer now also shows one stop
  line only, with two cores told. A new image (`--smoke-stop`) has the first
  started core stop the machine as soon as it runs and wait two seconds before it
  leaves the emulator: the boot core, which is starting the next processor, halts,
  and the log shows no third processor, no first program and one stop line.
- **Planted faults**: 21 on the host, all found at once (the claim, who is told,
  the two new arguments of `trap`, the two points on `give`, the reset of a
  left-out processor, the page of the word). One in the emulator: with a stop that
  tells nobody, the `--smoke-stop` boot shows the third processor's line after the
  stop, which the check refuses.
- **The smoke script takes a lock** (a directory beside the images' build
  directory): two runs at once share the images and the logs, and one then boots
  what the other built. It happened while this step was built and read as a kernel
  fault for half an hour.

Not built yet: C-H4-12, a left-out processor is not in the boot information (it
is sealed before the others start; the root task will ask the kernel which cores
run); `SPEC_CTRL` is compared when something sets it; the time counters are compared since §10zj (Q-11,
C-H-3); C-H4-10 and C-H4-1, with the test thread on a second core.

### 10u. As built (H4, part 4, second batch: the review of the stop, 2026-12-22)

- **Told or sees it** (review finding C-H4-14, Medium, closed). A core that
  begins to run sets its bit and then reads the stop word; a core that stops
  writes the word and then reads the bits. Each stores and then loads the
  other's word, so every one of those four is sequentially consistent: with
  anything weaker both may read the old value on a machine whose stores wait in
  a buffer, and the new core would be neither told nor see the stop. Host
  tests: two threads started together 20 000 times, never neither; four cores
  that begin together are all noted (a plain store in place of the locked one
  loses one).
- **One short line first** (C-H4-13, narrowed). `claim_saying` gives the caller
  a step once the word is had and before any core is told; the image writes
  "the machine is stopped by core N" there. A core that then hangs while it
  tells the others or writes why has said at least that. Nothing watches the
  reporter still: that needs a second clock, and stays open as Low.
- **An entry with no core** (the reviewer's second point). An entry whose stack
  is no core's claims the stop whenever the page of the word is mapped, which
  the entry reads from the interrupt table's address (`Entered::own_tables`):
  only with the kernel's own table loaded is the page there. Before that, no
  other core runs.
- **An interrupt while a program runs** (C-H4-10, closed). The vector another
  core asks with: the core looks at its records, tells its controller, and
  goes on with what it runs then, or idles if that is nothing. A spurious one:
  back, the controller not told. Any other: a stop, said, since nothing asked
  for one and passing over it would hold back every later one.
- **Which processors run, in the boot information** (C-H4-12, closed). The
  other processors are started before the first cell is built, on the loader's
  stack still. Each entry of the processors table has a byte: zero if it runs,
  otherwise why not (`columen_abi::boot::left`: not started, no answer, the
  features, control registers, memory type ranges, unlike the boot processor,
  ranges not taken, extended state, call registers, interrupt controller, no
  place for it). A processor that is left out writes its reason before it says
  so. The test program reads the table: every listed processor runs and one of
  them is the boot processor. A smoke image (`--smoke-left`) leaves the third
  out whatever it is, as the control: that check fails there with the
  processor's number and reason, and nothing else does.
- **Numbers.** 588 tests; smoke 100 checks; unsafe lines: architecture 77
  (the read of the interrupt table's address). Planted faults: 15, 14 found at
  once, one (a plain store for a core's bit) after a test was added.

### 10v. As built (H4, part 4, third batch: a thread on a second core, 2026-12-22)

- **A thread given to another core** (H4-7, a test image's only).
  `columen_kernel::given`: `named` looks the thread's slot up within the call, as
  the caller reaches it; `give` writes its first registers, resumes it and makes
  a note (the object and the stamp it was made with), all through the kernel's
  own calls with the rights those need; `take` has a core that runs nothing
  dispatch it, if it is still that thread and can run. The image keeps one note
  per core in the shared state, written with the lock by the core whose program
  made the test trap (`columen_abi::test_image::RUN_ON`, begins only inside the
  program's own code), which then sends the asking interrupt. The note slots
  start empty. The image script refuses the trap's number in a kernel to run.
- **What a core runs when it leaves** (C-H4-1, closed). After every entry from a
  program the core leaves for the thread the kernel says it runs
  (`Kernel::thread_on`), not for the one it came from; if it runs none it never
  goes back: the core the first program began on ends the run, any other waits.
  A core's own values (the base its call entry exchanges, its stack for calls)
  are taken by its number, not the boot core's.
- **The test.** The program makes a thread and a scheduling context by calls,
  and has core 1 run a loop that counts in a word of the program's. The count
  moves; `Thread.Suspend` from core 0 waits for core 1, which answers from the
  interrupt, runs nothing and says that it waits; the count stands. Given
  again, it counts again. Host test of the same with two machines on one
  memory. Planted in the image (a core goes back to a program though it runs
  nothing): the machine stops with the program's fault.
- **Started cores and the lock** (the review's point on 91f1795). A started core
  halts until it is first asked and takes the lock only then, so the boot core
  may hold the lock for as long as the first cell takes to build.
- **The old interrupt controllers** (C-H4-15, closed): quirk Q-31.
- **The interrupt table's limit** is compared with the base where an entry asks
  whether the kernel's own tables are loaded.
- **Measured.** A test image says the longest one entry from its program held
  the kernel's lock, in counts of the time counter; the number that matters is
  the one of a run under a hypervisor on the processor, not the emulator's.
  The stacks: at most 1120 of 8192 bytes on each interrupt stack, 6664 of 16384
  on the call stack with a fault of the kernel's own inside an entry.
- **A core that gives up the lock** (C-H4-16, closed after the review of
  5c74a9c). A smoke image (`--smoke-stuck`) has the third processor take the
  lock and spin: the boot core waits its bound, says which number waited, which
  was served and on which core, and stops the machine, once.
- **Whose state an entry uses** (the same review). The state an entry from a
  program works on is found from the stack the entry is on; its number is
  compared with the core that stack is, and anything else is a stop.
- **For the scheduler** (the same review, not built): a thread given to a core
  that runs a program waits here until that core idles, which is right for a
  test and wrong for a scheduler. A wake-up that reaches a core in a program
  has to be acted on at that serve, as a decision to preempt: with no timer,
  "until the thread blocks" can be for ever.
- **On the Ubuntu box** (Ryzen 9 9900X, QEMU 11.0.3 with KVM, Vaahana 0.1.0 with
  three processors; logs in `~/atrium-vm/columen-h4/`). f516297 as it was: every
  boot with more than one processor reset the guest when the second was
  started, under both, with no line (C-H4-17, quirk Q-31a: an unmarked segment
  in a read-only page). With the segments marked: three runs of the test image
  under KVM and one under Vaahana, every line of the program ok, 3 of 3
  processors, core 1 took and left the thread twice, both cores answered each
  of the 4 calls that waited. Vaahana lacked nothing the kernel asked for.
  The longest hold of the lock by one entry: 3.8, 8.2 and 11.8 million counts
  under KVM at 4.4 thousand million a second (0.9 to 2.7 ms), 2.6 million
  under Vaahana. That is under a hypervisor on the processor, with page-sized
  zeroing and a serial line written inside the hold in a test image; it is the
  first number, not one to quote for the product.
  **1a00f88 as committed** (logs in `committed-1a00f88/` there): 3 processors
  under KVM twice and under Vaahana once, 8 and 16 processors under KVM, each
  with every processor running, 25 program lines ok, every started core
  answering each of the 4 calls that waited, nothing failed, stopped or left
  out. The longest hold of the lock: 0.6 to 1 ms in four runs and 6.6 ms in
  one (a single run; the writes to the serial line inside the hold are the
  likely cause and move out of it before the scheduler, C-H4-18).
  **86c8ce7** (the kernel's own segments marked accessed; `committed-86c8ce7/`):
  3 and 16 processors under KVM, 3 under Vaahana, all as above; the lock held
  0.6 to 0.7 ms at most.
  **be72170** (the tests of C-H4-18, the address width read at boot;
  `committed-be72170/`): the same three runs, all as above, no line about the
  width; the lock held 0.6 to 0.7 ms at most.
  **8151f84** (a program's lines written after the lock is given back;
  `committed-8151f84/`): 3 processors under KVM three times, 16 once, Vaahana
  once, every processor running and nothing stopped; the lock held 0.11 to
  0.16 ms at most (565 136 to 684 024 counts at 4.4 GHz), a fifth of before.
  But two of the 25 program lines came out letter by letter inside a line of
  core 1's in every run: the kernel's lock had been what kept lines whole, and
  the translator in the cloud never showed two cores writing at once
  (C-H4-20). Since then a line is written with the line's turn
  (`Stopping::speak`), lock or no lock.
  **fcf0212** (the line's turn; `committed-fcf0212/`): 3 processors under KVM
  five times, 16 twice, Vaahana twice: 25 of 25 program lines whole in every
  run, no line that begins with anything but the kernel's or the program's
  mark (the same check finds the three mixed lines of 8151f84), the lock held
  0.11 to 0.15 ms at most.
  **f961a3d** (the serial port itself keeps a line and sends it with the turn;
  `committed-f961a3d/`): the same nine runs, every line whole, each log ending
  with `columen: idle` and nothing left unsent, the lock held 0.11 to 0.20 ms
  at most.
- **Numbers.** 592 tests; smoke 110 checks; unsafe lines: the first program 12
  (one names the type of the counting code's address). Planted faults: 13 on
  the host, 12 found; the one not found (a note taken for a thread whose
  capabilities are gone) is refused a second time by `dispatch`. One in the
  emulator, found.

### 10w. As built (threads run from their cores' queues, 2026-12-23)

The design is `columen-core.md` §4d (note S-1 and "as built in the kernel"). What it
changed here, where it supersedes H4-7 and §10v:

- **Two more things the kernel asks of the machine.** `Hardware::wake(cores)`: the
  interrupt of a record (`SERVE_VECTOR`), also to the core itself, for cores that
  have set their idle word and have something to look at. `Hardware::deliver(core,
  thread, answer)`: the answer of a call the thread waited in, status in the trap
  register and the value in the capability register, written into the machine's
  registers if the thread's are there and otherwise where the thread keeps them.
  Host tests for both (`a_core_is_woken_by_the_interrupt_of_a_record_and_may_wake_itself`,
  `the_answer_of_a_call_that_waited_is_written_where_the_registers_are`).
- **The note for another core is gone** (`given::Note`, `given::take`, the image's
  `notes`). `given::give` writes a new thread's first registers and resumes it, for
  the test trap `test_image::START` (was `RUN_ON`; it no longer names a core). The
  thread runs where `SchedControl.Configure` put its time.
- **The call path** (`kernel/src/call.rs`). The call is run without settling, its
  status is written while the caller's registers are still on the core, and only
  then does the core settle (`settled`): a `Yield` puts the thread at the tail, a
  core that runs nothing looks at its queue, cores that gained something are woken.
  What the core leaves for is whatever it runs then.
- **The idle loop** (`waiting` in the image): answer, then leave for a thread, look
  again, or halt, as §4d says. An interrupt that only wakes is counted as no answer
  by the test image (`Kernel::is_asked`, `serve_saying`).
- **When a test image's run ends.** The boot core ends it when it runs nothing and
  the first cell's thread is not resumed (the first program ends by suspending
  itself). While that thread only waits, the boot core idles like any other.
- **The first program's new checks** (test image): `signal-then-wait` (bits taken
  without waiting); `same-core-yield-wait` (a second thread on the boot core runs
  only when the first yields, waits, is signalled and counts the bit at the next
  yield: every step in order, no clock involved); with a second core
  `other-core-waits` (a thread there waits, each signal wakes its core) and
  `wait-for-other-core` (the first thread waits, the boot core idles, and a thread
  on the other core signals after twenty million turns of a loop);
  `notification-deleted`. The script also asks for the two lines of the boot core
  idling and taking its thread again between those results. 145 checks.
- **A compiler matter.** Two copies of the saved frame in `user` had the compiler
  keep the copying function's address in a register, which the frames check refuses
  on the trap path as a call through a pointer; the frame is now copied once.
- **Run** on Vaahana's software machine in the cloud (145 of 145), which is no
  evidence for the halt pair or for an interrupt ending a halt, and **on the Ubuntu
  box under Vaahana with KVM** (f49508c, 2026-12-23; logs
  `~/atrium-vm/columen-h4/committed-f49508c/`): the boot test three times, 145 of 145
  each; the smoke image and the test image for a machine without an IOMMU twice each
  with 16 processors. In every log all the checks above say ok, core 1 took a thread
  from its queue five times and was left with none five times, the boot core idled
  once while its thread waited and took it again once, and the log ends with the
  idle line. Nothing hung. The longest hold of the lock by one entry was 0.48 to 0.79
  million counts of the time counter. Not run: the test image with an IOMMU at 16
  processors (the boot test runs it at 3).

### 10x. As built (each core's timer and waits with a deadline, 2026-12-23)

Kernel spec §8.1, kernel code design §4e. The kernel proper keeps the deadlines; this
layer gives it the time and one timer for each core.

- **The time** is the processor's time stamp counter, unchanged: a deadline is a count
  of it. `Cpu::time` (one `RDTSC`), `Machine::time`; `columen_kernel::call::entered`
  tells the kernel proper (`Kernel::advance`) at every entry from a program, and the
  image's waiting loop each time a core wakes. Two cores may tell it counts out of
  order; the kernel keeps the highest.
- **The timer** is the local interrupt controller's in TSC-deadline mode, which the
  boot already refuses to run without (`Feature::TscDeadline`). `apic::timer` writes
  the timer's local vector (MSR 0x832: vector 0xf1, mode 10b, not masked), reads it
  back, and writes no count (MSR 0x6e0 = 0); the boot processor and every other one
  do it after `apic::on`. The boot says `columen: each core's timer interrupts at a
  count of the time counter; none is set yet`.
- **`Hardware::timer(core, at)`** writes the count to MSR 0x6e0, nought for none. Only
  for the core the machine is (anything else is `WrongCore`). A count that has passed
  interrupts at once, which is how a look that ended as many waits as it may is
  followed by the next. **`Hardware::retime(cores)`** sends the interrupt a record
  sends (0xf0): the core that takes it sets its timer as it leaves the kernel
  (`Kernel::retimed`, after `serve`, from a program and where a core waits).
- **The timer's interrupt** (`TIMER_VECTOR` 0xf1, of the priority of the kernel's
  other vector and above every device's). From a program: `Kernel::expire`, the
  controller is told, and the core goes back to its thread or idles. Where a core
  waits: the trap returns without telling the controller, as for a device's, and the
  waiting loop asks the controller's in-service bit (`Machine::timer_fired`) under
  the lock, before the devices' vectors (the timer's is the higher, so the end of
  interrupt answers for it first). A timer that fires with nothing due (the wait
  ended as it fired, or the count was replaced while the interrupt was already on
  its way) costs one look.
- **The `Wait` trap** takes its deadline in the ABI's `TIMEOUT` register (R10):
  nought only asks (`NotReady`), all ones waits without end, anything else is a
  count (`TimedOut` at once if it has passed and no bit is there).
- **What the processors can do, built 2026-12-31.** `columen_hal::x86_64::common` asks each processor for the
  instructions on its list that need no register the kernel left off; `others::arrive` hands them to the boot
  core, which keeps what all have, and `tell_processors` writes that, the registers that are on and the size of their standard form
  into the rate page's next three words (`columen_abi::processors`), under the same version. A jump of the counter writes the first five again and leaves those three.
  In the same steps each processor sets the bit that keeps data out of the time of its instructions, where it has one (`secret_timing`, one more
  name in `Refusable`). The why is in [columen-vectors.md](columen-vectors.md).
  No processor can arrive after those words are written: the boot core has waited for each to say how it went, and the start page halts whoever still begins there.
  If processors are ever added to a running machine, one that lacks an instruction programs were told of must be refused.
- **The rate page (C-T-2), built 2026-12-24.** `columen_abi::rate`: five words of
  one page, the version (even; odd while the kernel writes), a multiplier, a shift,
  an offset and the rate itself. Nanoseconds are `((count + offset) * multiplier) >>
  shift`, the sum and the product in more than 64 bits, so that neither wraps; the multiplier is the largest that fits a word
  (at least 2^62), so the time is short of the true one by less than a nanosecond
  and a part in 2^62 and never over it, and it never goes back as the count goes on
  (host tests, nine rates from 1 to 2^64 - 1 counts a second). `Rate::read` is the
  reader's loop: version, words, version again, start over unless both are the same
  even number, give up after eight readings. The kernel makes the page when it
  builds the first cell (`first::RATE`, a sealed frame mapped to be read, listed as
  `What::Rate`, one capability, like the boot information's), and only where it
  knows the rate: a machine whose rate is nobody's word has no page, and the root
  task finds none in its list. CR4's bit that lets programs read the performance
  counters is among those that must read clear (`features::PCE`): the time counter
  is all a program reads. The boot test's program reads the page, finds the header's
  rate in it, a second for a second's counts, and its own timed wait a fiftieth of
  a second by it; a write to the page is a fault (two checks). Planted: the frame
  made to be written, the offset left out, each half of the version check gone, a
  short shift: 5 of 5 found on the host. Under KVM on the box at d7048a0, with
  Vaahana e8890b1: the boot test 178 of 178 three times, the page read and the
  write refused in each, no command to a unit waited for room, and the longest
  hold of the first measured group 286,220 / 164,252 / 150,040 counts. **The page is the kernel's own (C-T-10, built
  2026-12-24).** It was a sealed frame of the first cell's memory at first; a sealed
  frame is never written, so the day the counter can jump the page and every
  program's mapping of it would have had to be made anew. Now it is a frame of its
  own kind, *published*: made at boot of a page the kernel took for itself and of no
  untyped object (`Boot::published`), marked in its header under the header's
  self-check, with one capability in the root CNode that reads and revokes and no
  more. `Map` of it to be written or run, or into a DMA domain, is `WrongKind`
  whatever rights the capability has, and so are `Seal` and `SetTrapPage`; nothing
  is made of it. Copies are revoked like any; with its last capability the mappings
  go and the object with them, the memory goes to nobody, and the kernel publishes
  nothing after that. The kernel alone writes it (`Kernel::publish`): the version
  made odd, the words, the version two more than it was. The model has the same
  object (`State::with_published`, `publish`), the two are walked side by side
  (`a_published_page_is_read_and_nothing_else_in_both`), and the boot test's program
  asks for a writable mapping and for a seal and is refused both. Planted in the
  kernel's code: each of the three refusals weakened or gone, the version left odd,
  a word too many let in, the capability made with every right, the mark never set,
  the mark left out of the self-check: 10 of 10 found. Under KVM on the box at
  1af4715: the boot test 179 of 179 three times. The host was busy with others' work
  (load 9), so the timings of those runs are not to be used: one run had one hold of
  5,001,348 counts in the first measured group (the others 227,303 and 125,883), and
  one run had a timer a little early in four of its five boots (by 29,149 counts at
  most, under the bound). To be measured again on a quiet host. **Not in it:** a caller of
  `publish` after boot. That is the suspend step's (C-T-8), which now needs no new
  page and no change to a reader.
- **A counter that began again (C-T-8), built 2026-12-24, not reviewed.** The
  kernel's time is the processor's counter plus an offset each core's `Machine`
  keeps (`Machine::time`, `offset`, `set_offset`; nought from boot, never lower).
  Everything the kernel proper is told of time goes through `Machine::time`; the
  deadline register is written with the kernel's count less the offset (one from
  before the counter's beginning has passed), and a count-down timer is set from
  the kernel's time. `columen_kernel::jumped(booted, hw, last)`, called with the lock by
  the core that finds its counter below what the kernel had counted, adds the
  difference to the later of the kernel's time and `last`, the count the suspend
  path read as its last act with the other cores stopped (a program reads the
  counter with no trap and may have seen one past what the kernel was last told:
  review finding C-T-12, tested with a reading 300 counts past it), writes the rate page again with that offset (version two more, the
  rate as it was) and returns what every other core is to be given before it reads
  the time. A program's nanoseconds go on from where they were; the time the
  machine slept is not counted (a wall clock is a service's, kernel design §8.1).
  Tests: hal `a_core_adds_what_its_counter_lost_and_sets_its_timer_by_the_counter`;
  the kernel crate's deadline test lets the counter begin again at 500, and wants
  the kernel's time unmoved, the page's offset and version, `nanoseconds` alike
  before and after, the deadline register at the counter's count, and the wait
  ended at it. Planted faults: 5 of 5 found. **Not in it:** any caller (there is no
  suspend path); every other core is started again as at boot, with the check of
  its counter against the first's, before it is given the offset: that check is
  part of the resume path's contract; a program's deadline is a count of the kernel's time, which the
  root test still takes from the bare counter, right only while the offset is
  nought: `Rate::time` gives that count, and the root test is to use it before a
  path sets an offset.
- **How late a deadline is (C-T-6), counted since 2026-12-24.** Each core keeps by
  how many counts the latest was late of the waits and budgets its timer ended: the
  kernel's time where `expire` ended one, less the count it was to end at
  (`Kernel::late_by`, a word of the core's block). It takes in everything between
  the count and the end: a core that waited in a call and set its timer only when it
  left, a core with its interrupts off, the entry itself, a hypervisor that did not
  run the processor. The test image prints the most over the cores when its program
  has ended, and the boot test wants the line; it is no bound: a bound needs the
  longest stretch a core spends in the kernel, which is the lock's hold above.
  *Under KVM* (6f5d6e1, five runs on the box, 181 of 181 each, load 3.1 to 5.3 of
  24 from others' programs, no other guest; logs in `committed-6f5d6e1/`): 81,600
  to 204,844 counts, 19 to 47 µs, in the four images whose timer is set by a count
  of the counter; 346,084 to 359,724 counts, 79 to 82 µs, in the image whose timer
  counts down, alike in all five runs and not explained yet. In the same runs one
  entry from the program held the lock for 41 to 45 million counts (about 10 ms)
  in the image with the IOMMU, with no deadline inside the hold: so the lateness
  seen is that of an idle or lightly used core, and the hold is what a bound has
  to be built from. That hold is finding C-T-11: its measure ended after the test
  image's own lines were written to the serial line, outside the lock, which is
  put right. A second word,
  `Kernel::overrun`, keeps by how much a charge ran past what a budget had left
  (which comes off the next budget since C-B-11).
  *Under KVM again* (e15fc6f, five runs, 183 of 183 each; `committed-e15fc6f/`):
  the 10 ms was the test image's own `MEASURE` trap writing its lines. The longest
  hold by one entry is 0.12 to 0.18 ms in 24 of 25 boots and is `Untyped.Retype`
  in 23 of them (the zeroing under the lock); one boot had 12.4 million counts
  (2.8 ms) in a `Thread.Suspend`, and two at 6f5d6e1 had 7.3 and 16.0 million in a
  `Retype`, on a host others load: not told apart from the host taking the
  processor away. A wait ended 89,388 to 197,012 counts late (20 to 45 µs) with
  two boots at 724,396 and 2,678,564; a budget was run past its end by 7,676 to
  82,960 counts (2 to 19 µs), once by 9.5 million.
  *A quirk of KVM:* a timer that counts down fires about 80 µs late (293,900 to
  357,876 counts in ten boots), with the host's timer slack at 50 µs or at 1 ns
  alike; a deadline timer does not, and with the slack at 1 ns it comes 5 to 9 µs
  early now and then, which the kernel counts and bears.
  *What the kernel did in its longest hold* (0429c55, five runs under KVM, 186 of
  186 each; `committed-0429c55/`): the test image says beside the hold the bytes
  the kernel had zeroed for that entry and how often the call had looked for other
  cores' answers, and the test program retypes the largest frame, 2 MiB. On the
  quiet host (three runs, load 1.4 to 4.0) the longest hold is that `Retype` in
  every boot, 2,097,344 bytes zeroed, 862,444 to 1,083,852 counts (0.20 to 0.25 ms),
  once 1,612,556. With the host loaded by others (6.8 and 9.4) two boots had holds
  of 1.6 and 2.0 million counts by a `Retype` that had zeroed 4,288 bytes: a
  thread object's worth, which takes 0.13 ms elsewhere, so that time was the
  host's and not the kernel's. That is what the count is for. Timers came early
  only in those two loaded runs (once per boot, 7,060 to 32,537 counts).
- **Not built:** `Recv`/`Call`
  deadlines (no such traps yet). A timer for a processor without TSC-deadline
  (review finding C-T-7; built since, §10z). The kernel's time as counter
  plus an offset set at resume (C-T-8: a gate on any suspend path). Budgets (kernel
  spec §8.2): nothing takes the core from a thread yet.

**Tests.** `hal`: `the_timer_is_set_to_a_deadline_at_its_vector_and_read_back`,
`a_core_sets_its_own_timer_and_tells_another_to_set_its`. `kernel`: the end of
`two_threads_of_one_core_take_turns_by_yield_wait_and_signal` (timer set at the wait,
a timer that fires early, the timeout, a passed deadline, nought),
`a_core_that_gains_a_deadline_is_told_and_sets_its_timer` (a waiting thread's time
moved to a core that runs a thread), the trap tests for vector 0xf1 where a core
waits and anywhere else. Planted faults: 13 in `hal` and `kernel`, 13 found; one in
the image's waiting loop (the timer's bit never asked), found by the boot test.

**Boot test** (`scripts/columen-smoke.sh`, 160 checks): the root program's
`wait-times-out` (nobody signals: its core halts, the timer ends the halt at the
count, `TimedOut` not before the count and less than a second after),
`wait-deadline-passed` (a passed deadline, nought, and bits that win over a passed
deadline), `signal-before-deadline` (a signal from another core ends a wait whose
deadline is 30 seconds off) and `other-core-times-out` (a thread on another core
times out there). On Vaahana's software machine in the cloud: 160 of 160, which is
a check and not evidence of the processor's timer.

**Under KVM** (the Ubuntu box, Vaahana 1187ad3 with KVM, ab108fe, 2026-12-23; logs
`~/atrium-vm/columen-h4/committed-ab108fe/`; load about 5): the boot test three
times, 160 of 160 each, the four timeout cases ok in every boot of every run. The
counter makes 4,399,999,000 counts a second there. The storm that was owed at
200,000 messages (C-H5-31's follow-up): 42, 39 and 22 of 200,000 passed before the
switch-off, against 18, 34 and 46 of 20,000 before, so what passes does not grow
with the storm's length; the lock was held for one device's interrupt 18,216,
42,636 and 24,288 counts at most (half under 8,192), and an entry from a program
waited for it 25,476, 47,608 and 35,816 counts at most (half under 64 to 128).
Not measured: how late a timeout is (the test bounds it by a second), and the
lateness of a deadline on a core that waits in a call (C-T-6).

### 10y. As built (budgets: a thread that never yields loses the core, 2026-12-24)

Kernel spec §8.2, `columen-core.md` §4f. What this layer adds to the budgets that
`columen-core` keeps:

- **The call.** `SchedControl.Configure(sched, budget, period, core)`, the budget
  and the period in counts of the time counter. Nought takes the time away. A
  budget above its period and a period above 2^62 are bad arguments. Time without
  an end is asked for by its name and nothing else: a budget of `ENDLESS` (all
  ones) with a period of nought; `ENDLESS` with any other period is a bad
  argument, so a budget that is merely large is never taken for it. The ABI says
  what it means: the thread is never preempted and keeps its core until it waits,
  yields or is stopped, and whoever holds `SchedControl` answers for each.
- **Counted.** Each core's block has the number of SchedContexts with time without
  an end on it (`Kernel::endless_on`). A test image says them when its program has
  ended: `columen: TEST time without an end is in 1 on core 0; no more` (the
  program's own; what the tests made and deleted in between is gone from the
  count, which the boot test checks).
- **The timer needs nothing new.** The end of the running thread's budget is one
  of the counts a core sets its timer for (`Kernel::wants`), and the timer's
  interrupt (`expire`) counts first: a thread whose budget has ended leaves the
  core for the tail of its queue, or for its period's end.
- **An interrupt's time is nobody's.** `call::entered` reads the count when it is
  entered and, for an interrupt it has handled, again as it goes back to the
  thread: `Kernel::uncount` adds what lay between to the core's count of what
  is not the thread's (the core block's `UNCOUNTED` word), which the next
  charge leaves out and clears. It is never more than the time since the core
  last counted, and nothing on a core that counts for no budget or waits in a
  call. This is a step of the model (`JoinStep::Uncount`) and compared with
  it after every step of the budget walk (review finding C-B-4). The timer is
  not written on the way out (C-B-5; the first form moved the count's start
  and set the timer again, one write of the timer's register for every
  interrupt, which under a hypervisor is an exit): it fires where the budget
  would have ended, the core finds as much of it left as was left out and sets
  the timer for that. A budget that met interrupts costs one timer interrupt
  more in a period, and each of those finds less left than the one before, so
  they end. Such an interrupt is one that finds nothing due, by design: a
  count of timer interrupts with nothing due does not show a wrong rate by
  itself where budgets run. Under Vaahana with KVM on the box (49fec04, three
  runs, 171 of 171 each): in the storm group the lock was held for one device
  interrupt 40,568, 36,564 and 37,708 counts at most (half under 4,096 to
  8,192), which is where it was before budgets (14,600 to 44,000): the write
  that is gone does not show in this number, whose worst case is elsewhere.
  A call's time is the caller's. Nobody is charged for an interrupt: a storm of
  them is bounded by the storm rules (§5e), not by a budget.
- **Where the long hold of the first measured group is** (owed to the reviewer
  since aa2455e). The test image's machine counts what it spends writing
  interrupt table entries and what it spends telling the IOMMUs to forget
  them (hal cargo feature `measure`, only in test images:
  `Machine::told`), and the root program has the IOMMUs' logs emptied before
  the device's first storm. Under KVM at ba85323, three runs: the longest of
  the eight holds was 677,864, 2,364,164 and 759,087 counts, of which
  663,300, 2,353,164 and 744,656 went on telling the IOMMUs to forget the
  entries of the handler that was switched off, and 484 at most on writing
  them. That is one command to each unit (`INVALIDATE_INTERRUPT_TABLE` for
  each function of the group, the tail register written, no wait for a
  completion). The command itself is a few millionths of a second in
  Vaahana's unit, its author says: the time is the wait for the unit's one
  lock, which the emulated device's storm thread holds while it judges and
  delivers a batch of 64 messages and writes its trace, and the switch-off is
  by its nature made while the storm runs. So the hold is the emulator's
  storm keeping the guest's command waiting, once for each switch-off, which
  a device can cause once for each `Ack`; a real unit takes commands between
  messages. With Vaahana's storm made to step aside for a waiting processor
  (its build 6b4cebe, not merged yet), the same three runs: the longest hold
  111,408, 167,023 and 135,168 counts, of which 104,808, 160,248 and 128,480
  on that telling; the answered storm's longest 18,744 to 22,924. A job that
  was not ours kept the host busy in those runs, so they are a comparison
  and no more. In the storm that is answered no hold
  spent anything on either (33,352 to 68,860 counts at most). What a real
  unit takes for the tail write is on the list of what is owed on a real
  machine (§5d).
- **What interrupts cost is counted** (asked for by the reviewer, so that a
  scheduler can see who costs whom). Each core's block has a word for the
  counts the kernel spent on interrupts on that core (`INTERRUPTS`: the
  timer's, other cores' and every device's, also where the core waited idle),
  and each handler has one for its own interrupts (the word after its slots,
  `Kernel::interrupt_cost`, `interrupts_spent`, `handler_spent`). Both only
  grow, and wrap. Both count from where the kernel's lock is taken, never the
  wait for it: the wait is what other cores did, and a driver that read it in
  its handler's count would learn of them. The hardware layer says the counts
  as it leaves (`call::interrupted`, and the image's loop where a core waits),
  for it has the clock; the model has no such words. **Two calls read them**
  (2026-12-25): the handler's count is the answer of `IRQHandler.Ack`, for the
  driver that holds the handler, and the core's that of
  `SchedControl.InterruptTime(core)`, for whoever owns the core's time. They
  are the first calls with a word for their answer: `invoke` leaves the word
  for `call::answer`, which puts it in the first message register and sets
  the message header to one word, only where the status is nought (`Pending`
  carries it for a call that waits for other cores; neither of the two
  does). The root test asks both (`interrupt-time-answered`, and
  `device-interrupt cost-answered`: the answer of `Ack` after the storm is
  more than before it). Under KVM at b5dab54, three runs, 175 of 175 each:
  both cases pass in every image that has them. The test image prints both where the program
  asks for what was measured, and the boot test wants the handler's count to
  grow in the storm and the core's never to be under its handlers'. Under KVM
  (cfe0724, five runs) the core that has the handler had spent 953,700 to
  1,434,180 counts on interrupts before the storm, 271,788 to 695,244 of them
  on the handler's, and 1,531,329 to 2,590,625 after it, 1,035,757 to
  1,819,066 on the handler's.
- **The boot line** is now `columen: nothing moves it to another core; its
  budget's end takes the core from it`.

Checks. Kernel test `a_thread_that_never_yields_loses_the_core_when_its_budget_ends`
(the timer set for the budget's end; an interrupt at 1100 that the kernel takes
50 counts over leaves 400 of 500 and moves the end to 1550; the thread loses the
core there, is ready at the period's end 3000, and runs when the other yields;
`ENDLESS` counted and uncounted; the bad arguments). Root test, two cases, a
fiftieth of a second in every fifth: `budget-ends` (a thread that only counts, on
the program's core: the program yields and is back no earlier than the budget;
out of time the other does not run at a second yield, nor while the program runs
past the period's end; it runs again at the next yield) and `other-core-budget`
(alone on another core: over three periods it is seen to stand still for at
least half of what a period leaves). The boot test has 163 checks. Planted:
`Configure` taking a budget for time without an end hangs the boot test at
`budget-ends`, as a kernel that preempts nothing must.

**On Vaahana's software machine** 163 of 163, which is a check and not evidence
of a processor's timer.

**Under KVM** (the Ubuntu box, Vaahana 1187ad3 with KVM, c66f995, 2026-12-24;
logs `~/atrium-vm/columen-h4/committed-c66f995/`; load about 3): the boot test
three times, 163 of 163 each, `budget-ends` and `other-core-budget` ok in every
boot of every run, and the count of time without an end back at the program's
own in each. One boot of the test image with 16 processors and the IOMMU: every
case ok, ended through the exit port. The lock was held for one device's
interrupt 105,468, 268,224 and 255,332 counts at most in the three runs (half
under 16,384). That is the first group of eight interrupts, which was 151,756
to 357,368 before budgets too (§10z has the older logs read again): no
change.

**Not built here** when this was written: a timer for a processor without
TSC-deadline (C-T-7). The box's own processor (Ryzen 9 9900X) does not list
`tsc_deadline_timer`; KVM gives it to the guest. §10z has it.

### 10z. As built (a timer that counts down, for a processor without TSC-deadline, 2026-12-24)

Review finding C-T-7. `tsc-deadline` is no longer a feature the boot asks for
(`features::UNASKED`; the smoke build no longer waives it either): the kernel
uses that timer where the boot processor has it and the local controller's
count-down timer where not. Every core's timer is set the way the boot
processor's is; a processor that lacks the mode the boot processor uses is
left out as before.

- **The mode.** `apic::timer_once`: the count stopped, the divider at 16 and read
  back, the timer's vector with no mode bits (once) and read back. `apic::timer`
  (the other kind) is now followed by a `CPUID`, an instruction the processor
  waits for, between the write that chose the mode and the first count: neither
  that write nor the count's is one it waits for.
- **The rate** is said by no processor. `once_measured` at boot, on the boot
  processor: with the timer masked, three times, it counts down from all ones
  while the time counter makes a hundredth of a second's counts (a bounded
  number of looks). At each end the count is read between two readings of the
  counter, and only a reading no longer than twice the shortest of sixteen
  counts; the timer's counts are set against the least the counter can have
  made between the two, so that the rate comes out higher, never lower, and
  too high by no more than the two readings took of the whole. On a machine
  whose readings are slow the whole is longer than a hundredth of a second: as
  long as makes the two readings an eighth of the tolerance, and a tenth of a
  second at most (C-T-13: a slow host does not make the boot seconds longer;
  past that the measurements agree or the boot says they do not) (review finding
  C-F-4: with the count read once after the counter, an emulated machine's
  slow readings made the measurements differ by up to a quarter of a percent
  and started processors were left out). The three must be within one part in
  1024; the highest is kept, as counts of the timer for 2^32 of the counter's
  (`apic::once_rate`, rounded up, one word in `Facts`, `Setup` and `Machine`):
  a higher rate sets more counts for the same time ahead, so the timer is late
  and never early (review finding C-T-9: the first build kept the lowest and
  rounded down, which is early by the spread and costs an interrupt that finds
  nothing due). Three that differ are measured again, four rounds at most (a
  hypervisor may take the processor away in the middle of one). No round that
  agrees, a timer that does not count, or a counter whose own rate is not
  known: the boot stops (`Stopped::NoTimer`). Never a guess.
- **A count of what came early.** Each core counts the interrupts of its
  timer that came before every count the timer had been set for since it last
  fired (`FLOOR` and `EARLY` in the core's block, `Kernel::early`; the
  earliest since the last fire, since an interrupt of a timer set earlier may
  be on its way when the timer is set later). At an interrupt that comes before the
  count written down the core turns the timer off before it sets it anew: the
  register may hold a later count still (review finding C-T-19). A timer that runs faster than
  the kernel believes shows there and nowhere else: a budget's timer that
  finds some of the budget left (§10y) fires at its count and is not counted.
  The test image says the sum as it ends, and the boot test wants nought, in
  every image. Its control: with half the measured rate planted, the image
  with the timer that counts down says 8 and three of its tests fail (on the
  software machine). With the lowest of the three rates planted it says
  nought: three rates within one part in 1024 are early by less than the
  kernel takes to read the counter after the interrupt, so the count shows a
  wrong rate and not the spread of a right one. A count more than the
  register holds ahead (below) would be counted too; no test waits a minute.
  Under KVM on the box (49fec04, three runs): nought in every image, the
  measured rate 61,022,017, 61,023,128 and 61,022,213.
  **Nought was the wrong thing to want.** At eede774 two of three runs under
  KVM counted 1 to 3 early interrupts in the images whose timer is set by a
  count of the time counter (none where it counts down), and the boot test
  failed on them. Two causes, neither a wrong rate: the image's waiting loop
  read the time before it asked whether the timer had fired (one that fired
  between the two looked early; it asks first now), and a hypervisor may
  deliver a timer a little before its count. So each core also keeps by how
  much the earliest came early (`EARLY_BY`, `Kernel::early_by`), the image
  says count and amount, and what the boot test wants is that none came early
  by more than a 4096th of a second: the half-rate plant is early by
  thousandths of a second. Under KVM at cfe0724, five runs, 173 of 173 each:
  at most one early interrupt in an image, by 14,584 counts at most (about
  3 millionths of a second; the allowance is 1,074,218 counts there), none
  where the timer counts down.
  **Judged against the wait** (the reviewer, on that rule: a fixed part of a
  second misses a rate that is 1% off on every wait under about 24 thousandths
  of a second). A wrong rate is early in proportion to the wait, a
  hypervisor by an amount. So each core keeps when it set the earliest count
  (`FLOOR_SET`) and the most by which an interrupt came early that was early
  by more than a 1024th of what lay between (`EARLY_FAR`, `Kernel::early_far`,
  `EARLY_PART`); the image fails when that is more than a 50000th of a second
  (20 millionths; KVM's 3 are under it). Controls on the software machine: a
  rate planted 1% low is found (early by 1,572,415 counts of 1,000,000,000 a
  second, and both other processors are left out by `once_alike`, whose own
  measurement disagrees); it would have been found by the first rule too in
  this image, which has a wait long enough, so that the new rule is the
  stricter one is by its arithmetic and not by this run. And the test program
  checks the one thing that matters to a program: a wait that ends `TimedOut`
  ends at or after its count, on its own core (`wait-times-out`) and now on
  another (`other-core-times-out` reads the counter after the answer).
  Under KVM at 02b472b, five runs, 173 of 173 each: no early interrupt at all
  this time, in any image.
- **Setting it.** `Machine::timer` reads the counter, takes what lies between
  now and the count that is meant, and writes `once_count`: that times the
  rate, rounded up and one more, so that the interrupt comes at the count or
  after it. Never nought for a count (nought stops the timer and is what none
  is): a count that has come is one. At most what the register holds (about a
  minute at a thousand million a second): a count further ahead interrupts
  early, the kernel finds nothing due and sets it again, as for any interrupt
  of the timer with nothing due. `columen-core` knows nothing of the kind of
  timer.
- **One rate for all cores**, the boot processor's: the controllers' timers of
  one machine count from one clock. Each processor that arrives says so of
  this machine: it measures its own once (again if it does not agree, four
  times at most) and is left out where it is not within one part in 1024 of
  the boot processor's (`once_alike`, `Left::Timer`). A hundredth of a second
  for each processor at its start.

Checks. Kernel tests
`a_processor_whose_timer_counts_at_another_rate_is_left_out` and
`a_processor_whose_timer_counts_down_has_its_rate_measured_or_stops_the_boot`
(the rate within a part in ten thousand above the exact one, never below; every write to the
timer's registers in order; the other kind's register never written; three that
differ, a timer that stands, a counter of unknown rate each stop the boot). Hal
test `a_timer_that_counts_down_is_set_from_what_lies_ahead` (late, never early,
for rates that do not divide). The boot test has an image that takes the
processor to have no TSC-deadline whatever it says (`--smoke-once`: the bit is
taken out of what `CPUID` answers): it says how the timers are set, and the
waits with a deadline and the threads that lose their core by a budget pass on
this core and on another. Six checks; the boot test has 169. Planted: a timer
that is always written nought hangs that image at its first wait with a
deadline.

**On Vaahana's software machine** 169 of 169; the rate measured there is
6,430,052 for 2^32 (a clock of 24 million a second against a counter of a
thousand million, about a part in five hundred low). A check, not evidence of
a processor's timer.

**Under KVM** (the Ubuntu box, Vaahana 1187ad3 with KVM, 1a0c354, 2026-12-24;
logs `~/atrium-vm/columen-h4/committed-1a0c354/`; load about 4): the boot test
three times, 169 of 169 each. The image without TSC-deadline measured
61,009,949, 61,009,131 and 61,004,532 counts for 2^32 of the counter's in the
three runs (a clock of a thousand million a second divided by 16, against a
counter of 4,399,999,000; the runs within a part in ten thousand of each
other), and its five timer cases are ok in each. This is the hypervisor's
emulation of the timer, not a processor's.

In the same runs the lock was held for one device's interrupt 714,428, 603,196
and 603,064 counts at most in the first group of eight interrupts. That is no
change by budgets: the logs of the older runs, read again, have 233,200 to
357,368 for that group at 4089177 and 151,756 to 330,308 at ab108fe, before
budgets, and 105,468 to 268,224 at c66f995; the numbers quoted earlier (18,216
to 42,636) were the answered storm's group, which is 13,200 to 23,716 now. Half
of the first group's holds are under 16,384 in every run of every commit.

A test image now says, of each hold, the part before the kernel proper was
asked and the part it took to answer (two more `TEST measured` lines). Under
KVM at 8c274ec (three runs, load about 4, logs
`~/atrium-vm/columen-h4/committed-8c274ec/`): first group 320,804, 614,328 and
633,116 at most, of which before the kernel was asked 2,728 at most and in its
answer 318,120 to 629,508; the storm's group 13,200 to 23,716, of which in the
answer 11,792 to 22,440. So the long hold is one arrival's answer in the first
group: the one that switches a storming handler off, which writes the IOMMU's
registers, each write an exit to the emulator under a hypervisor. How long that
takes on a processor's own IOMMU is owed on a real machine. The same runs: 169
of 169 each with the rate kept highest (61,021,724, 61,022,603 and 61,022,310,
within two parts in a hundred thousand), and no processor left out for its
timer.

**Not shown anywhere yet:** this timer on a processor itself (§5d list).

### 10za. As built (the message traps, 2026-12-24)

Kernel spec §6.1.2 "As built by the traps", core spec §4h.

- `Machine::deliver` writes, after the status and the badge, the header and the
  six word registers when the answer is no error and the thread has a message.
  Otherwise those registers stay as the thread left them.
- `kernel/src/call.rs`: `carried` reads a header and the word registers and
  refuses what the registers cannot hold; `Trap::Call` on an endpoint, `Send`,
  `Recv` and `ReplyRecv` call the kernel proper with the deadline register.
  `ReplyRecv` remembers that its answer went out, and the status of a refused
  receive half has `columen_abi::REPLIED`.
- Host test `a_client_and_a_server_exchange_messages_by_the_traps`
  (`kernel/tests/boot.rs`): two threads of one core, both orders of meeting, a
  send, deadlines on a receive and on a call, a late answer, `REPLIED`. 12
  planted faults found.
- The test program has a thread that serves (`columen_test_serves`: receive,
  answer with the sum of two words, wait again in the same trap). Cases
  `call-answered` (server on the caller's core), `message-nobody-there` (a send,
  a receive that asks, an answer with no caller, a receive and a call that end
  at their deadlines), `other-core-call-answered` (100 calls to a server on
  another core) and `endpoint-deleted`. Smoke boot 190 checks.
- Under KVM (4035f86, the box, three runs, 190 of 190 each;
  `committed-4035f86/`): the four cases pass in every image that runs the
  program, with the server on the caller's core and on another. The box was
  loaded (about 5), so no timing is taken from these runs.

### 10zb. As built (the message buffer and capabilities by a trap, 2026-12-24)

Kernel spec §6.1.3 "As built", core spec §4i.

- `kernel/src/call.rs`: `carried` no longer refuses a long message or one with
  capabilities. `given` reads from the sender's buffer, once, the slot address
  and the way of travelling of each capability the header counts; `taken`
  reads what a receive names; `sent_by` looks the slots up. `Call` on an
  endpoint, `Send`, `Recv` and `ReplyRecv` use them. `ReplyRecv` reads
  everything its two halves need from the buffer before the answer goes.
  `Thread.SetIPCBuffer` has its row of arguments and is dispatched.
- Nothing in the hardware layer changed: the kernel reaches a buffer by the
  frame's place in its own mapping of memory, as it reaches any object.
- Host test
  `a_long_message_and_a_capability_go_by_the_traps_through_the_buffers`
  (`kernel/tests/boot.rs`): the refusals without a buffer; a capability given
  away to a server that takes none given away; a call of ten words with a
  copied capability met from the queue, four words written and not a fifth; a
  long answer; a long send; a server that lost its buffer to a revoke waits
  on, is not handed a long message and is handed a short one. 10 planted
  faults, 10 found.
- The test program's server answers with the header it was sent and counts up
  the first word of its buffer. Cases `long-call-answered` (ten words there
  and back, read in both frames), `capability-each-way` (a copy of a
  notification's capability into the slot each side names, a bit signalled
  through one and heard through the other) and `buffer-taken-back` (after a
  revoke of the frame the thread has no buffer). Smoke boot 193 checks, under
  Vaahana's software machine in the cloud.
- Under KVM (b3b2315b, the box, three runs, 193 of 193 each;
  `committed-b3b2315b/`): the three cases pass in every image that runs the
  program. The box was loaded (about 6), so no timing is taken from these
  runs.

### 10zc. As built (faults as messages, 2026-12-24)

Kernel spec §4.3a, core spec §4j.

- `kernel/src/call.rs`: `entered` and `waited` still answer `Went::Fault(why)`
  and change nothing. The image then calls `faulted(k, hw, core, why)` (a test
  image first asks whether its program said the fault would come). `report`
  makes the message: the kind from the vector (`kind`), the instruction, the
  address only for a page fault, the error code or the fixed one for an
  address at or above `registers::USER_END` (C-F-1), the vector, and the
  kernel's mark in the header. For the two faults of a trap the saved
  instruction pointer is put back by the trap's length first, so the trap is
  what is told and what is made again. `Kernel::faulted` runs inside
  `run_unsettled`, and the core settles afterwards: the thread has left it,
  waiting or stopped.
- `Reported::unheard` names the thread when nobody could be told. The image
  stops the machine if that is the first program's own thread, and goes on
  otherwise.
- Nothing is delivered to a thread whose wait was a fault's: its answer is
  none, so `settle` writes no register, and the registers saved when it left
  the core are loaded as they were.
- `Thread.SetFaultEndpoint` has its row of arguments (a slot of the caller's, or
  all ones; until 2026-12-27 an address in the thread's root CNode) and is made in
  the `STEPS` of a call that can answer `Preempted` (C-F-5).
- Host test `a_fault_is_a_message_at_the_threads_fault_endpoint`
  (`kernel/tests/boot.rs`). 9 planted faults, 9 found: the processor's error
  code told for a kernel address; an earlier page fault's address left in;
  the mark not set; a trap's instruction not put back; a stopped thread not
  told of; a kind wrong; the boundary of the programs' addresses off by one
  either way; all ones taken for an address.
- The test program has a thread that faults (`columen_test_faults`) and hears
  of it itself: cases `fault-mended`, `fault-never-answered`, `fault-nowhere`,
  `fault-thread-ended`, the first, second and last again with the thread on
  another core, and `fault-capability-deleted`. Smoke boot 201 checks, under
  Vaahana's software machine in the cloud.
- Under KVM (80fc8944, the box, three runs, 201 of 201 each;
  `committed-80fc8944/`): the eight cases pass in every image that runs the
  program (looked at in all six images of the third run). The box was loaded
  (5 to 8), so no timing is taken from these runs.

### 10zd. As built (after the review of faults; the registers' calls, 2026-12-24)

- **C-F-2.** `Kernel::set_root` forgot the thread's fault address in the step
  that sets the new root. Gone with C-F-5: the thread holds a capability, which a
  new root does not touch (core spec §4j).
- **C-F-3.** Nothing to change: `descriptors::gate` makes every gate for
  privilege level 0, the breakpoint's too, and a unit test says so
  (`every_gate_is_for_the_kernel_only_and_four_have_their_own_stack`). New in
  the test program: `int-every-number` (an interrupt instruction for each of
  the 256 numbers, from a table of four-byte stubs; each must be refused as
  vector 13 with error code n * 8 + 2, and none may come back),
  `breakpoint-instruction`, and four exceptions made on purpose:
  `divide-by-nought` (0), `stack-at-no-address` (12), `simd-exception` (19),
  `x87-exception` (16).
- **Vaahana's software machine** gets three of these wrong (2026-12-24, told
  to the Vaahana thread): `int 8` from a program resets the guest; a read
  through a stack pointer at no address arrives as vector 13; an unmasked SIMD
  division by nought ends the Vaahana process with the host's own
  floating-point signal. Until it is mended the boot test passes only under
  KVM.
- **The registers' calls** (kernel spec §4.3b). `invoke` in
  `kernel/src/call.rs`: `Thread.ReadRegisters` asks for the caller's buffer
  first, has the kernel proper read the twenty words, and stores them with
  `Kernel::buffer_store`; `Thread.WriteRegisters` reads the twenty words from
  the buffer once and goes through `first::write_registers`, which makes them
  a thread's (`registers::clean`) or refuses. In the kernel proper
  `registers_of_stopped` also takes a thread in a fault's wait, and
  `write_registers` drops the answer a stopped thread was owed.
- Test program: `fault-moved-past` and `other-core-fault-moved-past`; the
  thread that faults now waits for good after the instruction that is none.
  Smoke boot 209 checks.
- Under KVM (9218fcc1, the box, three runs, 209 of 209 each, load about 2.5;
  `committed-9218fcc1/`): the processor refuses each of the 256 interrupt
  instructions and the one-byte breakpoint as said, and raises vectors 0, 12,
  16 and 19 for the four cases, in every image that runs the program. The
  software machine's three bugs are mended in Vaahana PR 161 (not merged when
  this was written).

### 10ze. As built (second review of faults: the access flag, 2026-12-24)

- **C-R-2 (Medium, the reviewer's).** A program may set the alignment flag
  (bit 18), which is also the flag that opens program memory to a kernel that
  guards it (SMAP); `registers::clean` lets it keep the flag, as the processor
  does. Checked: `FMASK` holds it (and trap, interrupts, direction, nested
  task, resume), so a call arrives without it; every other entry (all 256
  stubs and both call entries) goes through `columen_entered`, which clears
  direction and the access flag before any compiled code runs. New: the image
  refuses to go on (`STOP`) if an entry from a program finds the core's own
  flags with either set. Test program: `entries-with-access-flag` (a call and
  a page fault made with the flag set; the program still has the flag after
  the call), and the thread of `budget-ends` now runs with the flag set, so
  the timer's interrupt finds it so; a test image counts such entries by kind
  and the smoke check wants each kind at least once. Planted fault: with the
  clearing instruction removed the machine stops at the page fault (the call
  alone would not show it: `FMASK` covers it).
- **Alignment checking off.** `CR0_KNOWN` now includes the alignment mask
  (bit 18), wanted clear: the firmware here leaves it set, the kernel clears
  it on every core and refuses a core where it stays. Vector 17 cannot come
  from a program.
- Smoke boot 211 checks.
- The image build (`scripts/columen-image.sh`) refuses a kernel whose
  disassembly has the instruction that opens program memory, or has the one
  that closes it other than once (asked by the review; plant found).
- Under KVM (20f0ed4d, the box, three runs, 211 of 211 each, load 1.5 to 3;
  `committed-20f0ed4d/`): one call, one fault and two interrupts found the
  program with the flag set in each run, and the kernel never had it; every
  core took the control registers with the alignment mask clear.
- **`Thread.ReadFaults`** (kernel spec §4.3a; mine, after the review).
  `Kernel::read_faults` in the kernel proper (the read right, not the
  owner's), and in `invoke` two words stored into the caller's buffer: the
  count, and one or nought for whether it has a fault endpoint. Host test: in
  `a_threads_registers_are_read_and_written_through_the_callers_buffer`. Test
  program: `fault-nowhere` now reads the count (3) of a thread whose fault was
  reported nowhere. Not in the model or the lockstep comparison, as the
  registers' calls are not: it changes nothing.
  Planted faults: 6 of 6 found (words swapped, a third word, the owner's
  right asked for, the address left out, no look for the buffer: the host
  test; the count left at nought: the boot test). Run on the software machine
  only (211 of 211): it is the kernel's own logic and nothing of the
  processor's.

### 10zf. As built (a receiver bound to a notification, 2026-12-25)

- Kernel spec §6.3a, core spec §4k. In the entries: `invoke` hands
  `Thread.BindNotification` to the kernel proper (one word, the slot or
  all ones). The traps needed nothing: a receive answered by a notification
  leaves an answer and a message in the thread as a meeting does, and the way
  out writes status, badge register and header as for any message.
- Host test `a_receiver_hears_the_notification_it_is_bound_to` (through the
  traps: bits before a caller, a signal ending a receive, unbound while it
  waits, bound again).
- Test program: `receive-hears-bits`, `receive-woken-by-signal` (the signal
  comes from the other core), `receive-unbound`. Smoke boot 214 checks. (The
  count the script declared had stood at 209 while 211 ran; the script only
  fails when fewer run than declared. It is right again.)
- Under KVM (79458998, the box, three runs, 214 of 214 each, load 1 to 3;
  `committed-79458998/`): the three cases pass in every run, the signal that
  ends the receive coming from the other core.
- After the review (no High; C-N-3 Medium): bits no longer answer twice
  running while a caller waits (kernel spec §6.3a). The host test through the
  traps signals before every receive and sees the caller met by the second;
  it also sends a header with the kernel's mark by `Call`, `Send` and
  `ReplyRecv` and has `BadArgument` each time with nothing sent, and the ABI's
  own test pins that no header with a kernel's mark is a program's. The
  three-core walk has a busy signaller, compares the flag after every step,
  and counts receives ended by a signal from the receiver's own core and
  callers met while bits waited; both must be seen. Planted faults: 15 of 15
  found (bits always first, in the model, in the kernel and in both at once;
  each place the flag is set or cleared). Kernel logic only: run on
  the software machine, not again under KVM.

### 10zg. As built (a passive server, 2026-12-25)

- Kernel spec §6.2a, core spec §4l. The entries needed nothing new: the
  traps call the kernel proper as before, and `SchedContext.Unbind` was
  already wired.
- Host test `a_server_without_time_runs_on_its_callers` (through the traps: a
  server with time of its own is lent none; its time taken, three rounds of a
  call that lends and a `ReplyRecv` that gives back and waits without time;
  the lender refused other time meanwhile; the server unbinding the time it
  was lent ends the client's call with `Cancelled` and leaves the core idle).
- Test program: `passive-call-answered` (the server on this core) and
  `other-core-passive-call-answered` (the server is started on the other
  core, its time is taken there, and each of a hundred calls then runs it on
  this core on this thread's time). Smoke boot 216 checks.
- Planted faults: 23 of 23 found (each place time is taken, given back or
  forgotten; the depth and its limit at both meeting places; the lender's
  deadline at the lending and when the time is moved; the core's own stop
  when its timer takes the time; the two refusals; the receive allowed to a
  thread without time).
- The second boot case moves a thread between cores from one call to the
  next, which is the processor's business: run under KVM before main.
- After the review (no High; four asks): host test
  `lending_ends_at_the_depth_limit_in_the_kernel` through the traps (eight
  servers in a row are lent the time, the ninth is refused with `TooDeep` and
  nothing changes, and from one step back it is reached at depth eight; 3 of
  3 planted faults). The walk deletes the holder of lent time, counts time
  lent to a thread whose registers another core has, and maps and unmaps.
  That last mix found C-L-5 (core spec §4l), fixed: kernel logic only, run
  on the software machine.
- Under KVM (5f654ff4, the box, three runs, 216 of 216 each, load 1 to 2;
  `committed-5f654ff4/`): both cases pass in every run and in each of the six
  boots that run the test program.

### 10zh. As built (the reserve, 2026-12-25)

- Kernel spec §6.2b, core spec §4m. One new entry: `Thread.SetReserve`
  (`kernel/src/call.rs`), which calls the kernel proper. Nothing in the
  hardware layer changed, and nothing here is the processor's business: the
  reserve is bound and taken off by the kernel's own bookkeeping.
- Host tests through the traps: `a_server_left_without_time_finishes_on_its_reserve`
  (a deadline passes mid-request and the timer's entry leaves the server on
  its reserve; `ReplyRecv` answers `ReplyUsed`, a `Recv` then meets the next
  caller and that caller's time takes over; with nobody waiting the server
  waits and the reserve is off; a caller on its own reserve is refused by a
  server with no time, and meets one that is on its reserve with nothing
  lent; `SchedContext.Unbind` takes the reserve away), and the depth limit
  with the ninth server on its reserve.
- Test image: `reserve-serves-a-message` and
  `other-core-reserve-serves-a-message`. A passive server is sent a message
  that is no call and does not run (the count stays); given a reserve it runs
  at once, counts the message and finds nobody to answer. 218 checks.
- After the review (C-L-6): `ReplyRecv` goes on to receive when its answer
  finds nobody; the boot cases expect that (`NotReady` from a `ReplyRecv`
  that only asks; the server of `reserve-serves-a-message` is passive again
  and serves a call after). Host test
  `a_receive_cut_short_on_the_reserve_is_made_again`. Kernel logic only: run
  on the software machine, 218 of 218.
- Under Vaahana's software machine: 218 of 218.
- Under KVM (b3b18ba4, the box, three runs, 218 of 218 each, load under 2;
  `committed-b3b18ba4/`): both cases pass in each of the six boots of every
  run that go through the test program.

### 10zi. As built (a Reply object's two questions, 2026-12-25)

- Kernel spec §6.2c, core spec §4n. Two entries in `kernel/src/call.rs`,
  `Reply.Meeting` and `Reply.Lost`, each answering with a word in the first
  message register as `IRQHandler.Ack` does. Nothing in the hardware layer
  changed. Host test: within
  `a_server_left_without_time_finishes_on_its_reserve`. No boot case.

### 10zj. As built (a started processor's time counter beside the boot processor's, 2026-12-26)

- Review finding C-T-14. `columen_kernel::others::Apart`: the started
  processor reads its counter, the boot processor (which waits for it in
  `start_others` and does nothing else) reads its own and answers through
  three words of the processor's `Wake`, and the started processor reads its
  own again; until the exchanges place the difference within half the bound
  or show a step past it, 64 times at most (`STEP_EXCHANGES`), and the line
  says how many it took. In step, the boot processor's
  count lies between the two readings. Each exchange bounds the difference
  from both sides, the exchanges together by the narrowest: the step is what
  no delay explains, with its direction; exchanges that contradict each other
  (a counter written in between) are a step too.
- Past a 65536th of a second (`STEP_PART`, 15 µs) the processor is left out
  with `Left::Counter(step)`, told to the first program as
  `columen_abi::boot::left::UNLIKE`. A processor that runs says
  `columen: processor N's time counter is in step with the boot processor's,
  as far as M counts say` (M is the most the exchanges allow the two to
  differ by), or that it is out of step by so many counts at least and which
  way, and by how many at most.
- All that the exchanges allow must lie within the bound (C-T-16): where the
  boot processor's answers were so slow that a step past the bound may be
  there unseen, or no exchange was answered in 2^24 looks, the processor is
  left out with `Left::Unsure` (how far out of step it may be). Not being
  able to tell is not being in step.
- The time counter is read in its place among the instructions around it
  (C-T-15): `columen_arch_x86_64::Core::time` is `LFENCE`, `RDTSC`, `LFENCE`,
  for every reading the kernel makes. Without it the processor may read the
  counter before the load of the answer has finished.
- Whether `LFENCE` orders is asked (`columen_kernel::fence`, by the boot
  processor and by each that arrives). Intel says of its processors that it
  always does, and they are taken at that. On an AMD or Hygon processor it is
  a setting: CPUID 0x8000_0021 EAX bit 2 says it always orders; where that is
  not said, bit 1 of the register 0xc001_1029 is written and read back, but
  only on a processor that has the register (family 10h on) and runs under no
  hypervisor. A hypervisor may answer the write with a fault, and the kernel
  has no access to a register that survives one (owed with the first use
  that needs it). Where the register is not written or does not hold, and on
  a processor of any other maker, that core reads its counter by `RDTSCP`
  and `LFENCE`, which is in order whatever `LFENCE` does
  (`Core::order_by_rdtscp`, a word of the core's own state: the image has no
  writable data), and the boot says that the kernel's other fences rest on
  nothing checked. The boot says which of the four it was. Checked by
  `the_fences_are_made_to_order_where_that_is_a_setting` and by the smoke
  run, which boots the software machine as an AMD processor that says so,
  one under a hypervisor that does not, and one on its own whose register
  holds and one whose does not (Vaahana's `--cpu vendor=amd`,
  `-lfence-serializing`, `-hypervisor`, `-de-cfg-lfence`), and under KVM
  takes the processor's word away, where the kernel must go the other way.
- After the arrival (`Kernel::went_back`): every count the kernel is told
  is read by a core that holds its lock, so none lies below an earlier one
  where the counters are in step. The kernel keeps by how much at most one
  did, and the image stops the machine when that is more than twice the
  bound (two cores each within the bound of the boot processor's may differ
  by two), at the end of the entry that saw it and where an idle core looks
  at its queue: which core is out of step cannot be told from one count, so
  none is left out. A smoke image has the first started core write its
  counter back by a hundredth of a second (`--smoke-back`), and the machine
  stops with the line; every other boot says 0 counts.
  That stop is after the fact: a core whose counter steps forward would
  fire its deadlines early until another core enters the kernel after it.
- A write of a core's counter after the arrival (C-T-17): where the
  processor has the register for the counter's adjustment
  (`IA32_TSC_ADJUST`), the core keeps what it held at its start
  (`Machine::watch_counter`) and reads it before it tells the kernel the
  time, at every entry from a program and where an idle core wakes
  (`Machine::counter_stands`). A write of the counter or of the register
  changes it; the kernel is then told no time, and the machine stops, said
  by that core, before a wait can end early. No tick is needed for it
  (kernel spec §8). Not under a hypervisor: there only the guest's own
  kernel writes the register and a read of it leaves the guest (1.8 µs an
  entry under KVM), so a hosted kernel does not watch. The boot says
  whether the register is watched, and why not. Not
  seen this way: a hypervisor that moves a virtual processor's counter, a
  processor without the register, a counter that drifts; the stop above
  stays for those. Smoke images `--smoke-forward` and
  `--smoke-forward-adjust`.
- No offset is kept per core and none applied: a core within the bound is
  taken as in step, and the kernel's deadlines are then wrong by the bound at
  most on such a core, which the ABI says (`COUNTER_STEP_PART`). The bound is far below what the boot's other waits
  resolve and far above what an exchange takes on a real processor (tens of
  counts); under an emulator an exchange took about a microsecond.
- Checked: host test
  `a_processor_whose_time_counter_is_out_of_step_is_seen_and_left_out`; the
  smoke run boots the plain image on a machine whose third processor's
  counter is 2,000,000 counts ahead, and again as far behind (Vaahana's
  `--tsc-offset`): the processor says the step within what an exchange took
  (`Counter(ffffffffffe17d8c)` and `Counter(1e82c5)` on the software
  machine), is left out, and nothing else fails. Before this check that
  machine failed four tests of deadlines with the counter ahead and none
  with it behind (the Vaahana thread's run at 08de14f7). The smoke image that
  shows a left-out processor now plants a shift of a hundredth of a second
  in that processor's readings in place of a made-up reason.

### 10zk. As built (levels of threads by the traps, 2026-12-27)

Kernel spec §8.3, core spec §4q. Nothing new for a processor: a core with a higher thread
to run is sent the interrupt that wakes an idle one, whose entry already ends in "take
what is to run". The first cell's SchedContext is given level nought and a most of 63 by a
step of its own (`Step::SetPriority`, `first.rs`).

- Host test `a_thread_that_is_raised_takes_the_core_by_the_traps`: both calls and their
  refusals; the caller is put off by the thread it raises and has its status when it is
  back; an equal level takes no core; another core is told only for a higher thread.
- On a booted machine: `higher-thread-takes-the-core` (raised, a second thread runs before
  the call that raised it returns, and again at each signal, with no yield; lowered, it is
  ready and no more), `other-core-wakes-a-higher` (a program that makes no call is
  interrupted for a thread above it that another core signals), and the count of calls
  that met a server below their level, which is none.

`SchedContext.Consumed` (kernel spec §8.3 point 11) writes into the caller's message buffer
as `Thread.ReadFaults` does. The order at an endpoint and the start of a period are the
core's alone: nothing here changed for them.

### 10zl. As built (what a switch costs, 2026-12-28)

The cells' thread measured 48 µs for a call and its answer between two cells on one core,
where FreeBSD's switch takes 13. A test image now times every entry from a program by its
kind and by whether the core goes on with another thread: the wait for the lock, the way in,
the kernel proper, the way out; and traps that switch by their number, with the least of
each. The boot prints it (`columen: TEST entries:`, `TEST traps to another thread:`).

Under KVM on a Ryzen 9 9900X (4.4 GHz, load below 1), means over the cells' boot test:

| entry | kernel proper | all the rest |
|---|---|---|
| a trap, back to the same thread | 4.6 µs | 0.3 µs |
| a trap, on to another thread | 24.5 µs | 0.9 µs |
| the timer, on to another thread | 14.6 µs | 1.1 µs |

- **The barrier at a change of cell** (IBPB, §3) takes 0.15 µs itself and about 5 µs
  altogether: the kernel's code after it runs with nothing predicted (85,800 counts a
  switching trap without it, 108,000 with it). It stays: it is what keeps one cell from
  steering another's speculation. Less code between two barriers makes it cheaper.
- **The rest was the kernel's own work done again and again.** One yield made 1,200 checked
  accesses to kernel memory and verified 94 headers, most of them the same few. Changed,
  with no rule given up: `Ram` looks first at the free range the last access was in, and
  searches the list only when the bytes are not in it (the search was 40% of all
  instructions); a body's address and its object's kind are read from their one word once;
  readiness finds the thread's SchedContext once and not three times; small functions are
  marked to be inlined. A call and its answer went from 531,000 instructions to 224,000 in the
  host's test rig, and in the cells' boot test in the software machine a switching trap
  from 399,000 counts to 206,000. Optimising for speed (`opt-level` 3) gave 2% and frames
  over the bound: not taken.
- **The same under KVM** (757e9b7b1, two boots, the means of both runs): a trap back to the
  same thread 2.3 µs of the kernel proper instead of 4.6, a trap on to another thread 18.1 µs
  instead of 24.5, the timer on to another 11.2 µs instead of 14.7. Half the instructions
  gave a quarter of the time where the core changes cells. In the kernel's own boot test,
  whose threads share an address space and so meet no barrier, a switching trap takes
  4.9 µs. The least of one between cells is 9.6 µs. So most of what is left is the kernel's code and data met
  cold after the barrier and another cell, not work done twice.
- **How much code that is** (counted in the host's rig, at the image's optimisation level,
  2026-12-28): a call and its answer run 17,000 different instructions in 1,484 cache lines,
  93 KiB, almost all of them in every round: 46 KiB a switch, where the processor's first
  instruction cache holds 32. A yield to another thread runs 43 KiB. The 227,000
  instructions of a round are repeats of these, and repeats are nearly free: remembering
  proven headers took 13% of them away and 0.5% of the time (C-D8). So the general path is not
  tuned further for a switch. What makes one cheaper is a path that meets less code: the
  fast path for `Call` and `ReplyRecv` (kernel spec §5.2), which is the next step.
- **The storm in the boot test** (`device-interrupt`) made its 512 calls before the
  emulated device had begun to interrupt, once the calls took half as long: five checks
  failed under KVM. The program now begins to measure when the first of the storm's
  interrupts is in the handler's count.
  At 0a814e95a, with that and all the rest of this section, under KVM: the kernel's boot test
  258 of 258, the cells' 144 of 144; a step of zeroing 7.3 µs, the bound 150 µs, no hold in the
  kernel's test longer than it.
- **The bound on what an overrun costs** (kernel spec §8.2, point 3a) is set by the boot from
  a step of zeroing it measures in the first block of the root task's memory, before
  anything is made there (`MOST_OWED_MICROS`, `MOST_OWED_STEPS`).

### 10zm. As built (the timer is written last, 2026-12-29)

`Hardware::timer` only notes what the timer is to be set for, or that it is to be off.
`Machine::leaves` writes it, once for all that was asked on the way, as the last thing the
image does before it loads the registers of a program or halts: it is part of the question whether
the core may leave (`Local::leaves`), which every way out asks. It reads the time there and
sets the timer for the count that was asked for or for `Setup::least` from now, whichever is later
(kernel spec §8.2, review finding C-B-16).

Where that is a moment ahead and an interrupt of the timer waits already, that one does for both, and
nothing is set: a second would come just after the kernel has asked for a later count. It would end
nothing, but it would count as one that came early, by which the kernel knows a timer at a wrong rate.
The cells' boot test had 12 to 37 of those in a boot before this was so, and has none. A processor
keeps an interrupt that waits when the timer is written nought. Should a host take it back, at once or
later, the timer is set again before the core leaves and it is counted (`Machine::taken_back`; a test boot prints
the most of one core), and the sweeping kernel stops with a line that says so. Whoever comes to mask the timer or to change its vector (live update) has to set it again first.

`Kernel::expire` always says that nothing is set, since a timer may be on still for the later count.
That a count has passed does not mean that the timer is off: the first build took it so and saved
the write, and the kernel that checks its state stopped within a minute of the cells' boot test, with
a timer on that nobody had asked for.

At each entry `Machine::agrees` compares the register with the count that was written, and the count
that was meant with the kernel's. A count that was noted and never written is refused there, so a way
out that forgets `leaves` stops the machine at its next entry.

The least time is the larger of 5 µs and eight times the middle one of five timed writes of the
timer (a hypervisor may take the processor in one of them). An interrupt that waits already from an earlier setting still comes before the program's
first instruction: the kernel finds nothing due, and the program has the core and its budget.

*Checked:* `a_timer_leaves_the_program_the_least_time`; the interrupt that waits, in
`a_thread_that_never_yields_loses_the_core_when_its_budget_ends`; and the boot case
`tiny-budget-runs`, a program with a budget of ten microseconds,
which counts on in every turn its time was charged for (a third may be lost, to an interrupt
that waited or a host that took the processor: 0 to 4 of 96 are, and 80 with the timer written
as it was before).

### 10zn. As built (I/O ports for drivers, 2026-12-30)

Kernel spec §7.4. The range is the kernel proper's (core spec §4za); which ports nobody gets is this layer's.

- **`ports.rs`** has the list. `ALWAYS` is what every PC has, with a word for each on why. `Kept::read` adds what the
  fixed description table names, from the short form and the long: the port that calls the firmware, the event, control and general event
  blocks with the lengths the table says, reset, and the two sleep registers. A field the table is too short for names nothing; an address that is nought or is no port's
  neither. The timer is not kept: a read of it changes nothing and a write is ignored. With no room to say more ranges than 24, every port is kept.
- **`Machine::port_read` and `port_write`** ask the list about every port an access touches, make the access or refuse, and count the refusals (`kept_asked`). They are the only way from a
  program's call to an `IN` or `OUT`; the instructions are in `arch-x86_64` (`Io::read_wide`, `write_wide`), one for each width.
- **The access is made with the lock held**, in the call. Nothing it could be waited for by another core is asked of it afterwards.
- **A test image keeps its own serial line**, but for the last port (the scratch register, which the kernel never touches), and the port that ends the run. The boot test uses
  that one port: a driver's range of one, written and read back twice; the port before it, two bytes across its end and a wider range refused; three kept ports refused and counted; and
  after the owner's revoke, nothing (`port-read-back`, `port-range-holds`, `port-kept`, `port-revoked`).
- **Not run on a real board, nor yet under KVM.** What an access costs there is to be measured with the others.

### 10zo. As built (the refused access is told, 2026-12-30)

Kernel spec §7.5; this replaces two sentences of "The unit's log (H5-10), as built": the control register is now 0x100d (on, commands, log, the log's interrupt).

- **The entry says whether the log says it.** Bit 98 of an entry of the device table (`entry::QUIET`, bit 34 of its second word) holds back the events of that device. `blocked()` and `translating()` set it;
  `iommu::tell` rewrites the one word for a group's functions and has the unit read the entry again. Where a group moves to another domain the bit goes with it (`device_set`).
- **What is noted.** Each group has 32 bytes after the interrupt tables (`Noted`: whether somebody hears, whether there is news, how many, the last one's function, direction and address, and
  the address that goes with the last answer). `iommu::events` notes while it reads: the function's number leads to the group by the kernel's own list, never by an index a device chose.
- **The unit's interrupt.** The message goes into the message capability of the unit's own PCI function: the boot core, vector 0xb0, one message (`Reach::set_message`), before the unit is on. It does not pass through the unit's own tables.
  **The function must be allowed to write memory** (the command register's bus master bit): without it no message is sent and nothing says so. The first boot waited for ever for that reason, and a board's firmware need not have set the bit either.
- **On the interrupt** the mark in the status register is taken away first and the logs are read after, to the end they had then: what is logged in between sends another. All 256 events of a unit at most, in one hold: 512 loads from ordinary memory
  and about as many register accesses as units.
  A log that was full is started again by whoever reads it (the interrupt or a question), and every group that is heard gets the mark `Noted::lost`. A question reads the whole log too:
  a full one that is read in part is never started again, and the unit says nothing more. The boot test found that.
- **What an interrupt of the unit's may cost** (`iommu::spent`): one word for each unit, after what is counted of its log, holds until when its interrupts have used what they may. Each adds `Unit::every`
  (a millisecond of the time counter, set at boot) to the later of that and now. When that is 32 of them ahead, the control register is written without the log's interrupt (0x1005);
  `iommu::speak`, at a question or when a handler of a group behind that unit is switched on, writes 0x100d again if the time has come. It takes the unit's mark away first, so that the next event makes a new one,
  and the logs are read after it, never before. A log started again keeps the register as it was.
- **A new holder** (`device_begins`, at the issue of the Device): the logs are read to the end, then the group's words begin at nought. `listen` (a handler begins, or `Ack` after a storm) reads the logs, keeps the count and clears the bit.
- **The unit reads the entry again** at every change of the bit: the command that invalidates it is posted with the change, and a host test looks for it (C-RF-1).
- **The boot test** drives it with the emulator's `edu`: the write that no longer arrives wakes the program that waits; the answer has the function, the direction and the page; five that nobody answers for leave the source off, and a sixth is not even counted; after `Ack` the next is told;
  then a write is refused, the handler and the Device are deleted, another write is refused, the group is issued again and its new handler hears of neither, and hears of the next.
  Before that the device interrupts as fast as it can, without end, at a unit that refuses each: the program that hears the group is signalled with the mark alone, stops the device, and asks until the unit may interrupt again and nothing is left.
  A second device, in a group of its own, is refused a write meanwhile: its holder is signalled with the mark too, and finds that write by asking while the storm goes on (C-RF-5). (Until 2026-12-30 this storm sent nothing, its device's message interrupt being off; the smoke counts its messages now.)
- **Under KVM** (828df6a11, 2026-12-30): the smoke three times, 280 of 280 each, both `device-refused` lines among them. With an endless storm that sends, and the second device (8c8c1d1b9, the same day): 283 of 283 three times, and twenty short boots with and without that storm, whose longest holds and latest ends do not differ by it (the findings register, C-RF-4). Not on a board yet.
- **Holds of the lock over the 150 µs asked, as seen under KVM only.** Both are few accesses for their length, and are put down to the hypervisor until a host's trace (C-B-15) or a board says otherwise:

  | What held it | Longest | What it did | Seen |
  |---|---|---|---|
  | a device's interrupt (vector 0xb0) | 4,644,112 counts, 1.06 ms | 129 accesses to memory, and register writes to the IOMMU and the interrupt controller | once in 20 short boots, with no storm |
  | `Device.Refused` | 1,314,808 counts, 0.30 ms; 794,244, 0.18 ms | zeroed nothing; 505 accesses in the second; register reads of the unit. Its usual hold is 0.1 ms | once in each of two rounds of 20 boots |

## 11. How it is checked

- `hal` is under the workspace lints (no `unsafe`, no panics, no unchecked arithmetic,
  no `as`), the core's "no allocation, no writable statics" check is extended to it,
  and its parsers take bytes from firmware as hostile: bounded, no slicing by a length
  from the table without a check.
- **Sequences against the mock.** For each `Hardware` method and each bring-up stage a
  host test asserts the exact list of primitive calls. This is where "an idle core has
  the kernel's root loaded" (C-K5-1 (b)) is a gate check on the real code: the same
  function that runs in the kernel runs in the test.
- **Lockstep with the real `Hardware`.** The harness keeps its own model of a TLB; the
  mock `Cpu` under the real `hal` feeds it. So the K5 random runs check the x86-64
  invalidation choices (which `invlpg`, when a CR3 write), not only the core's requests.
- **Stack** (C48-3): the kernel is built with stack sizes emitted; the gate fails if any
  function's frame is above 2 KiB or the sum along the deepest call path found in the
  binary's call graph is above 12 KiB, and every stack has an unmapped page below it.
  The core has no recursion (to be made a gate check with the call graph). This is a
  bound on what the compiler emitted, per build, not a proof.
- **The kernel binary never boots the core without core blocks** (`Boot.cores` is
  `None` only in host tests). With none, nothing is named or held, and a thread on a
  single core could take out the top table it runs on and install it below another
  with nothing to say `Busy`. One core is a kernel with one block. A gate check on
  the binary's boot path, not a convention (review of H0).
- **Build flags**: shrink wrapping off, as in the gate today, until the compiler issue
  (T-1) is fixed; the kernel build and the gate share one file of flags so they cannot
  differ.
- Boot tests print `COLUMEN-TEST <name> ok|FAIL` lines; the runner compares the names
  that printed with the names expected, and a missing line is a failure.

## 12. The review's list for this layer

| point | where |
|---|---|
| C-K5-1 (b) idle core loads the kernel's root | §7, §11 |
| tags reused only after `let_go` (C29, C-K5b-5) | §3: no tags in the first version |
| ATS off, exclusion ranges, unity maps, next level 7 (C-K2c2-1) | §9 |
| the serial number in the wait descriptor (C-K5a-6) | §9 |
| `Stopped` makes the trap again (C-K5b-5, C41-1) | §5 |
| serve in posting order, all at once (§5.5 rule 6, C-K5-4) | §6 |
| shrink wrapping off (T-1) | §11 |
| 16 KiB stack check (C48-3) | §11 |
| kernel half of a top table (C19-3, C-D4) | §4 |
| kernel registers out of device memory (C15-1), one untyped per BAR | §9 |
| uncached mappings (C30-3) | §3 |
| ACPI NVS and reserved memory never untyped (C30-4) | §4 step 2: only what the map calls free |

## 13. The review of this design (2026-12-21)

| id | rank | what | where it went |
|---|---|---|---|
| C-H-1 | **High** | the kernel's half of a top table cleared in the call that takes the table out, while another core still has it loaded: its next interrupt finds no kernel, and the machine resets. Any owner of a space could do it | **built in H0**, §4 step 3 "As built": kept until the table goes in somewhere below a top; model flag and invariant; five planted faults |
| C-H-2 | Medium | register state from a user (`WriteRegisters`) as a raw image; the save and restore mask; nesting of NMI and machine check; the `SYSRET` stack segment on AMD | §5 |
| C-H-3 | Medium | nothing about speculation between cells | §3 |
| C-H-4 | Medium | the IOMMU's own configuration space in the root task's hands; ports 0xCF8/0xCFC | §9 |
| C-H-5 | Low | a safe `write_cr3(any)` and `Mem::store(any)` are not safe in Rust's sense | §2: `TopTable` token, `Mem` range check, `unsafe` constructor |
| Q2 | answer | no deadlock if NMI and machine check take no lock and only stop the core | §5 |
| Q4 | answer | move the pointer back only for a recorded `SYSCALL` from the trap page; no argument in RCX or R11 | §5 |
| Q6 | answer | no FRED, no PCID in the first version: agreed | §3 |
