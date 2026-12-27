# Cells on Columen: the runtime crate and the root task

> **Research track. This does not change Atrium as it is built today.** Atrium ships on
> the FreeBSD kernel. See [atrium-microkernel.md](atrium-microkernel.md) §20.

**Status: design note, 2026-12-27. Nothing here is built.** Sent to the Columen reviewer
before any code, as the engineering plan (§1, §6) asks. It covers the first two slices of
the userspace side of Columen: the runtime crate (`columen-rt`) and a real root task.
Slices 3 (a loader that makes a cell from a bundle) and 4 (the first native service
cells) are sketched in §6 only as far as they shape the first two; each gets its own
note before it is built.

**Companions:** [kernel spec](atrium-microkernel.md) ("kernel §n"),
[system spec](atrium-microkernel-system.md) ("system §n"),
[engineering plan](columen-engineering.md), `columen/abi` (the ABI, draft version 0).

**How to read the claims.** "Checked" means read in the code at main 7d38adb6 today.
Everything else is a proposal.

## 1. What exists and what is missing

Checked in the tree:

- The only userspace program is `columen/image/root-x86_64`, the smoke test's first
  cell: about 3,000 lines that put registers together by hand for every trap. It stays
  as it is; nothing here replaces or edits it.
- The loader carries one program, named at build time by `COLUMEN_ROOT`
  (`image/boot-x86_64/build.rs`). `scripts/columen-image.sh` always passes the test
  program. So another root program can be booted by a script of our own, with no change
  to `image/`.
- The kernel builds the first cell (`kernel/src/first.rs`): image at 2 MiB, trap page
  at `0x4000_0000`, seed page, rate page, boot information, a 64 KiB stack, one thread,
  one SchedContext. It gets no message buffer. Its root CNode has 512 slots
  (`ROOT_SLOT_BITS` 9).
- A program reaches the kernel only by a `call` into its trap page, which holds
  `syscall; ret` at offset 0 (`columen_hal::syscall::TRAP_PAGE_CODE`).
- Methods without an argument row answer `Unsupported` (`columen_abi::arguments`):
  among them `MapBatch`, `Thread.Configure`, `SetTimeoutEndpoint`, `SetPriority`,
  `SchedContext.Consumed` and `YieldTo`. Nothing in slices 1 and 2 needs them.
- An ordinary kernel gives a program no way to say anything: the `SAY` trap exists only
  in a test image's kernel (`columen_abi::test_image`), and x86 serial ports are I/O
  ports, for which there is no object.

Missing, and the subject of this note: one place that knows trap numbers, registers and
layouts; and a root task that is a system's first cell and not a test.

## 2. Layout and rules

| path | crate | what | unsafe |
|---|---|---|---|
| `columen/rt` | `columen-rt` | the runtime: traps, message buffer, typed capabilities, errors, the helpers every cell needs. `no_std`, no `alloc`, depends on `columen-abi` only | one module, `arch`, counted in the ledger |
| `columen/root` | `columen-root` | the root task: a binary for `x86_64-unknown-none` on `columen-rt` | the entry's name only |
| `columen/cells/*` | later | the loader library and the service cells (slices 3 and 4) | none planned |

- **Name.** The engineering plan (§2) calls the crate `columen-rt`; the system spec
  (§5.8) calls the native runtime `atrium-rt`. Proposal: `columen-rt` is the kernel's
  face (this note) and stays small; `atrium-rt` is built later on top of it (rings,
  services, the host backend of §5.8 rule 4) and is what apps and `libsys` use.
- **The rule from the kernel thread:** no cell names a trap number, a register or a
  word of a layout. Only `columen-rt` does, and it takes every number from
  `columen-abi`. When the ABI moves, one crate changes.
- The workspace lints apply to both crates as they do to the kernel: no panic paths,
  checked arithmetic, no `as`, everything documented. No heap in slices 1 and 2.
- Nothing outside `columen/rt`, `columen/root`, `columen/cells`, this note, a HANDOFF
  row and scripts named `columen-cells-*` is edited by this thread. The gate
  (`scripts/columen-check.sh`) and the ledger (`columen/TRUSTED.md`) sweep every crate
  under `columen/`, so two new crates need rows there and a line in the workspace's
  member list: that is a request to the kernel thread (§7, K1), not an edit of ours.

## 3. Slice 1: `columen-rt`

### 3.1 The one way into the kernel

```text
pub struct Registers { trap, capability, info, second, timeout, words: [u64; 6] }
pub trait Gate { fn enter(&self, r: &mut Registers); }
```

`Registers` is the image of what `columen_abi::x86_64` assigns: in, the trap number,
the capability, the header, the second capability, the deadline and six words; out, the
status, the badge, the header and six words in the same fields. Every trap passes all
of them and reads all of them back, so no trap leaves a register "as it happens to be"
(the ABI warns that a blocking trap reads the deadline register whatever is in it).

`Gate` has two implementations:

- `arch::x86_64::TrapPage { address }`: one `asm!` block, `call {page}` with every
  register named as in or out and `rcx`, `r11` lost. This block is the crate's first
  line of `unsafe`. The address comes from the boot information (the root task) or
  from the start record a cell is given (§6); it is not a constant of the crate.
- on a host, a test double: every other line of the crate is safe code generic over
  `Gate`, so it is tested with `cargo test` on any machine.

### 3.2 What the tests compare with

A test double that only records what the runtime wrote would repeat the runtime's own
idea of the ABI. Two cross-checks instead:

1. **Against the argument table.** For every method the runtime offers, a test makes
   the call into a recording gate and checks the message against
   `columen_abi::arguments::layout(method)`: the count of words, and a slot address at
   each position the table calls a slot, an index where it calls an index. A method
   whose row is `None` is not offered at all, and a test fails when the table gains a
   row the runtime lacks or loses one it has, so the two cannot drift silently.
2. **Against the kernel's own reader (proposal, K2 in §7).** `columen-kernel` runs on a
   host and `kernel/src/call.rs` turns an entry's registers into a call. A host `Gate`
   that hands `Registers` to that code, over a kernel booted in memory as the kernel's
   own tests boot one, makes each runtime call a real call: `Retype`, `Map`, `Mint`,
   a `Call` met by a `Recv`. It would be a dev-dependency only, in `rt/tests`, and
   nothing of the kernel's would change. Whether the kernel's host harness can be used
   this way from outside is a question for the kernel thread; if not, check 1 and the
   boot test stand alone.

### 3.3 Errors and answers

- `Error` is `columen_abi::Error` plus `Unknown(u64)` for a status word that is none.
  No status is dropped or mapped to a default.
- **Retry is explicit and bounded.** `Busy` and `Preempted` mean "make the same call
  again" (ABI). The runtime gives `again(limit, call)`, which makes the call at most
  `limit` times and returns the last answer; no helper loops without a bound. For
  `Retype` the bound is computed: the bytes to zero divided by `ZERO_STEP`, plus a
  margin, since each `Preempted` has zeroed one step.
- A receive's answer is a type, not a status word to pick apart: `Message { badge,
  label, words, caps }`, `Notified(bits)`, `Fault(report)` are told apart by the bits
  the kernel alone sets (`NOTIFIED`, `FAULT_REPORT`), and `REPLIED`, `CAPS_KEPT`
  and `ANSWER_LOST` come back as fields of the result a server must look at before it handles what it
  received (the ABI's rule for `CAPS_KEPT`).

### 3.4 The message buffer is shared memory

The buffer is one frame the thread maps where it likes; the kernel writes a delivered
message's words there, and writes the hint word (`buffer::HINT`) **at any moment, from
any core**, when a caller of this thread leaves without an answer. So the buffer is
never a `&mut [u64; 512]`: that would promise the compiler nobody else writes it.
The runtime holds it as `&[AtomicU64; 512]` and reads and writes single words with
relaxed ordering. Making that reference from the mapped address is the crate's second
`unsafe` line, behind a constructor whose contract is "this address is a mapped,
writable 4 KiB frame that is this thread's buffer for as long as the value lives".

Over it, safe code: put message words 6 to 239, name up to three capabilities to give
(`Transfer`), name up to three slots to take into and what is accepted (`Taking`), read
the hint. Every count is checked against the ABI's limits before a word is written; a
message that does not fit is an error from the runtime, before any trap.

### 3.5 Typed capabilities

`Slot` wraps `SlotAddr`. `Cap<K>` is a slot with a marker for the kind of object
(`Untyped`, `Frame`, `Space`, `Thread`, `Sched`, `Endpoint`, `Notification`, `Reply`,
`CNode`, `PageTable`, and the control objects). Each kind has its methods as functions
with named arguments: `frame.map(gate, space, address, access, grant)`,
`cnode.mint(gate, from, index, rights, badge)`.

**The types are bookkeeping for the holder and no boundary.** The kernel judges every
call by the capability actually in the slot. A `Cap<Frame>` whose slot was emptied or
refilled gives `EmptySlot` or `WrongKind`, and the runtime passes that on. Nothing in
the runtime assumes a slot still holds what the type says.

### 3.6 The helpers every cell needs

All fixed-size, no heap:

- **`Slots`**: hands out free indices of one CNode from a bitmap, never index 0 (the
  park slot). A second level (`SlotAddr::within`) is used by the root task, whose root
  CNode has 512 slots.
- **`Memory`**: retypes objects out of the untyped blocks it was given, largest need
  first, and keeps count of what each block has left (the object's size plus the
  64-byte header, `OBJECT_HEADER_BITS`). It believes the kernel's `NoMemory` over its
  own count.
- **`Space`**: maps a frame at an address in an address space, installing the page
  tables the address needs (`MapTable` at levels 2 to 4) and remembering which it has
  installed, in a fixed table. Used by the root task for itself and, later, by the
  loader for a new cell.
- **`Clock`**: the rate page (`columen_abi::rate`) and the time counter, to turn "in
  5 ms" into the count a deadline register takes. Reading the counter (`RDTSC`) is the
  third `unsafe` line.
- **`serve`**: the loop of a server, passive or not: `Recv`, then `ReplyRecv`, with the
  cases of §3.3 and the hint word leading to `Reply.Meeting`, as kernel §6.2c and §6.2d
  describe. Built in slice 1 only as far as slice 2's fault loop needs; finished with
  slice 4.
- **`entry!` and the boot information**: the root task's `_start`, the checked read of
  the boot information (`columen_abi::boot::Info::read`, which already takes nothing on
  trust) and a panic handler that stops.

### 3.7 The unsafe ledger of `columen-rt`

Planned, each behind a safe function with a contract and a row in `TRUSTED.md`: the
trap's `call`; the reference to the message buffer; the slice over the boot
information; `RDTSC`; `UD2` in `stop`. Target: under ten lines, all in `rt/src/arch`.
A wrong line here harms the cell it runs in and nothing of the kernel's.

## 4. Slice 2: the root task

### 4.1 What it is in the design, and what it is for now

System §2: the root task receives all memory and the control capabilities, starts the
memory manager and the supervisor, gives each its share, then waits. It is in the
critical set and is meant to be 2,000 to 3,000 lines.

There is no memory manager, supervisor, verifier or store yet. **Until they exist the
root task also does the least of their jobs that a system needs to start one cell**:
it holds the memory, it endorses the images it carries, and it starts cells. That is
more authority in one program than the design wants, said plainly, and it is held to
two rules so that it does not set:

- Each borrowed job is a library crate of its own (the loader, slice 3), used by the
  root task now and moved into the cell that owns the job when that cell exists. The
  root task's own crate holds the boot, the ledger and the last-resort fault loop.
- The root task parses nothing from outside the machine. The images it starts are
  bytes linked into it at build time and are named by their SHA-256 in a table built
  beside them.

### 4.2 What it does at boot, in order

1. **Reads the boot information** and stops on a version or shape it does not know.
   Every later step takes slots and addresses from it, never from constants copied out
   of `kernel/src/first.rs`.
2. **Takes the seed**: copies the random words, overwrites the page, deletes the
   capability (the ABI's instruction for `What::Seed`).
3. **Gets a message buffer**: one frame from its memory, mapped, `SetIPCBuffer` on its
   own thread. From here on long messages and `WriteRegisters` work.
4. **Makes room for capabilities**: second-level CNodes from its memory, and a
   `Slots` over them. The 512 boot slots stay for what the kernel put there.
5. **Writes its ledger** (§4.3) for everything it holds.
6. **Makes its fault endpoint** and enters its loop (§4.4).

Slice 2 ends there, with one proof that the pieces work together: the root task makes
a second thread in its own address space (stack frame, thread, SchedContext with time
from `SchedControl`, registers through the buffer, `Resume`), the two exchange a `Call`
and a reply over an endpoint, and the second thread then faults on purpose so the fault
loop is seen to receive it. Separate address spaces are slice 3.

### 4.3 The ledger: who was given what

The root task is the root of authority, so "what can this cell reach" must have an
answer there from the first day. A fixed table in the root task's own memory: for each
thing it hands out, the cell, the kind, its own slot of the capability the cell's copy
was derived from, and the rights given. A cell is given only derived capabilities
(copies or mints of the root task's own), never a moved original, so one `Revoke` on
the root task's slot takes back everything of that grant, and taking a cell down is a
walk of its rows. The ledger is the root task's memory of what it did; the kernel's
derivation tree is the authority.

### 4.4 Faults of last resort

Every thread the root task starts reports its faults at one endpoint of the root
task's, through a capability minted with a badge that names the cell. The thread itself holds a
copy of it (`Thread.SetFaultEndpoint`); the cell's CNode has none, so a cell can neither
redirect its reports nor call the endpoint. The loop
receives a fault report (kernel §4.3a), records it, suspends the thread and leaves it
suspended: the first policy is "stop and say", and restart policy belongs to the
supervisor. A fault of the root task's own thread stops the machine (kernel §4.3);
the root task has no handler and wants none.

### 4.5 How it is checked

- Host tests of everything in `columen-rt` (§3.2) and of the root task's safe logic
  (ledger, slot and memory accounting) with the recording gate.
- A boot under Vaahana by a script of our own, `scripts/columen-cells-smoke.sh`, on
  `scripts/lib/gate.sh`: it builds the kernel and the loader with `COLUMEN_ROOT` set to
  the root task, boots in the cloud's software machine, and counts the lines the root
  task says against the ones declared. Each line is a check that can fail: the script
  is run once against a root task with a planted fault per check, and the planted
  faults are listed in the commit.
- **How the root task says a line is open (K3 in §7).** With today's kernels the only
  way is a test image's `SAY`. Proposal for now: the cells smoke boots a test kernel
  and the runtime's `log` goes to `SAY` behind a feature named `test-kernel`, off in
  any other build. This is a development aid and no design for a console.

## 5. What this note does not decide

- The memory manager's interface, the supervisor, manifests, the principal table,
  signed bundles and the verifier: system §2 to §4 stand as designed; nothing here
  changes an accepted decision of kernel §18 or system §11.
- A heap. Slices 1 and 2 have none. The first cell that needs one gets a note.
- arm64. The crate keeps everything of the architecture in `rt/src/arch`.

## 6. Slices 3 and 4, as far as they shape 1 and 2

- **Loader (slice 3).** From an image and a small description (stack size, endpoints,
  processor time, memory allowance) to a cell: CNode, address space, tables, image
  frames written through a temporary mapping in the loader's own space, then unmapped,
  sealed, endorsed and mapped as the segment's flags say; a trap page; a stack; a
  message buffer; a thread; a start record in a frame of its own that tells the cell
  where its trap page and buffer are and which slot holds what. The cell holds what
  the description names and nothing else: not its own Thread, AddressSpace or CNode
  capability, no untyped memory unless asked, no exec ticket (system §2: tickets stay
  with loaders). This is why `Space`, `Memory` and `Slots` are in the runtime and not
  in the root task.
- **Service cells (slice 4).** Passive servers over endpoints on `serve`. Candidates
  that need no hardware: a name service for endpoints, a log cell, a clock service.
  Which comes first is slice 4's note.

## 7. Questions

**For the kernel thread** (requests and questions, nothing assumed):

- **K1. Enrolling crates.** `columen-check.sh` and `TRUSTED.md` name "the four crates
  with unsafe code" and sweep all of `columen/`. Two more crates need: a member line in
  `columen/Cargo.toml` (or a third workspace under `columen/cells/`), entries in
  `UNSAFE_CRATES`, ledger rows. Which do you prefer, and do you make those edits or do
  we send them to you as a patch?
- **K2. The kernel's reader as a host test double** (§3.2, check 2): is there a way to
  boot a kernel in memory and feed it an entry's registers from another crate's tests
  without changing kernel crates?
- **K3. Saying a line.** Is a test image's kernel the right thing to boot under a root
  task that is not the test program, and does it differ from an ordinary kernel in
  anything but the extra traps? Is a log trap for development builds planned?
- **K4. One trap page for all cells.** May a loader map a copy of its own trap page's
  frame capability, with its ticket, into a new address space and register it there
  with `SetTrapPage`, or must each address space have a frame of its own? And can the
  offset of the stub (`TRAP_PAGE_CALL`, in `columen-hal` today) be stated in
  `columen-abi`, so the runtime does not copy it?
- **K5. Starting a thread.** `Thread.WriteRegisters` has an argument row now. Is it
  the way to start a second thread on an ordinary kernel, and is `test_image::START`
  kept only for the smoke test?
- **K6. The first cell's limits.** `first.rs` allows 96 capabilities and frames of up
  to 1 MiB for the image. A root task that carries other cells' images in its read-only
  data grows by their size. What is the largest image the loader and the kernel take
  today?

**For the reviewer:**

- **R1.** Is the unsafe surface of §3.7 the least it can be, and is the buffer as
  atomics (§3.4) the right reading of "the kernel writes the hint word at any moment"?
- **R2.** §4.1 puts three roles into the root task for now. Are the two rules there
  enough to keep the critical set from growing by habit, or should the loader run as a
  cell of its own from slice 3?
- **R3.** §3.2: is check 1 enough if check 2 turns out not to be possible?
- **R4.** §4.3: is "only derived capabilities leave the root task" the right rule, given
  that a boot-made untyped capability cannot be moved into a CNode made from memory
  anyway (`CNode.Move`, ABI)?

## 8. The review of this note (2026-12-27, nothing High) and what changes

The reviewer read commit 23729d3. Slice 2 stands as written; slice 1 may be built once
K1 to K3 are answered. Where a point below differs from a section above, the point
below is the design.

| id | sev | finding | what is done |
|---|---|---|---|
| C-RT-1 | Medium | the trap's `asm!` must not carry `nomem` or `readonly`: the kernel writes the message buffer during the trap, and an `asm!` that promises no memory effect lets the compiler keep buffer words across it | the block carries neither option, its ledger row says why, and a host test reads a buffer word that the test double changes inside `enter` |
| C-RT-2 | Medium | the rate page is a second region the kernel writes at any moment (a new rate, a jump); a torn read gives a deadline in the wrong unit | read as atomics under the version protocol the kernel publishes (asked of the kernel thread, K7). The buffer constructor's contract (§3.4) adds: set as no other thread's buffer |
| C-RT-3 | Medium | a `Revoke` on the root task's own slot takes back every copy made from it, not one grant's | every grant gets an intermediate copy: root slot, then the grant's copy, then the cell's copy or mint. The ledger row names the grant's copy, and taking a cell down revokes those, so one cell's end takes nothing of another's (§4.3) |

Further points, all taken:

- **R1.** The seed is overwritten with volatile stores, so the overwrite cannot be
  dropped as a dead store; the copy lives in one place and is zeroed when dropped.
  The time counter is read fenced, as the kernel reads it since C-T-15; whether the
  pinned toolchain's `_rdtsc` is a safe function is checked before it is given an
  `unsafe` line. `again` takes `ZERO_STEP` from `columen-abi`; for `Busy`, which has no
  computable bound, it makes a `Yield` between tries and ends at its bound with an
  error that is said, never silently.
- **R2. The loader is a cell of its own from slice 3**, not a library inside the root
  task. Endorsing images means holding the `ExecGrant`, and a loader inside the root
  task would make every loader bug a bug of the critical set and put every ticket in
  the root task's address space. The loader cell gets what loading needs and no more:
  authority to endorse derived from the grant, memory for the cells it builds, and an
  endpoint to the root task. §4.1's first rule becomes this; in slice 2 the root task
  starts nothing but its own second thread. §6's sketch is otherwise unchanged.
- **R3.** The comparison with the argument table is not enough alone: it does not
  check which register carries what, the label and rights encodings, or the order of
  errors. If the kernel's reader cannot be used from our tests (K2), the request to
  the kernel thread is that the decoder the kernel runs (the message's read, the slot
  address and rights decode) lives in `columen-abi`, so the runtime's encoding is
  round-tripped through it. The boot under Vaahana makes every method the runtime
  offers once by a real trap.
- **R4.** Memory is given as child untyped objects (a `Retype` of untyped memory into
  smaller untyped objects), never as copies of one untyped capability: copies share
  one watermark, so one cell's `Retype` would eat another's room, and a copy without
  the owner's right cannot retype at all. Each ledger row says which kind of grant it
  is.
- **§4.4.** A suspended thread still holds its SchedContext and its memory. The fault
  loop unbinds the thread's time when it suspends it, so a cell that faults cannot
  keep a budget pinned; its memory stays until the cell is taken down.
- **§3.6, `Slots`.** It hands out no index the kernel reserves, taken from
  `columen-abi` and the boot information's free range, not only never index 0.
- **K3.** `SAY` behind the feature `test-kernel`, with a compile-time assertion that
  no build without the feature holds the trap number, so it cannot ship.

## 9. Order of the slices (Shankar, 2026-12-27)

Shankar asked whether the memory manager should come first, so the root task never
holds its job for a while. It does, as far as it can. The runtime crate and the root
task must exist before any other cell, and in slice 2 the root task holds only what
the design always gives it (the boot memory and the control capabilities) and starts
nothing but its own second thread. The borrowed jobs of §4.1 would only have begun
with slice 3. So the order is:

1. `columen-rt`.
2. The root task.
3. **The memory manager, in a first small form**: it receives nearly all untyped
   memory from the root task, gives each cell its allowance as child untyped objects
   and its frames, and takes them back when a cell ends. No paging on fault, no
   overcommit, compression or swap yet (system §4.3 to §4.5 come later, on the same
   interface). Design note: [columen-memory-manager.md](columen-memory-manager.md).
4. The loader cell, which gets its memory from the memory manager.
5. The first service cells.

The root task then never hands memory to an ordinary cell itself, and §4.1's
"for now" shrinks to starting the memory manager and the loader.

## 10. The kernel thread's answers (2026-12-27)

- **K1.** A third workspace, `columen/cells/Cargo.toml`, with the crates under it
  (`columen/cells/rt`, later `columen/cells/root`); §2's paths change to these. The
  kernel thread fits `columen-check.sh`, the test count and `TRUSTED.md` to it from the
  counts we send; this thread never edits those.
- **K2.** `columen_kernel::call::entered` is public over any hardware that enters, and
  `kernel/tests/boot.rs` boots a kernel in memory and makes traps so. The harness is in
  that test file (over a thousand lines of it); the kernel thread has offered to lift
  it into a support module, which is asked for. Until then the checks are those of
  §11.
- **K3.** Boot a test image's kernel and use `SAY`. A log capability for development
  kernels is taken as a request.
- **K4.** A new address space gets a mapping of the trap page's frame through a ticket
  of its own (one ticket per executable mapping), then `SetTrapPage`. The stub's offset
  is to be stated in `columen-abi`.
- **K5.** `Thread.WriteRegisters` on a stopped thread, then `Resume`.
- **K6.** 96 capabilities, 16 page tables, image frames of 1 MiB; a raise is asked for
  with a number when one is needed.
- **K7.** `columen_abi::rate::Rate::read` is the protocol; the runtime gives it a
  loader of atomic words and copies nothing.

## 11. Slice 1 as built, first part (2026-12-27; reviewed, nothing High)

`columen/cells/rt`, crate `columen-rt`: 14 tests, 10 lines of `unsafe`, all in
`src/arch/x86_64.rs`.

| module | what |
|---|---|
| `lib.rs` | `Registers`, `Gate`, `Error`, `judged`, `again` (bounded, with a step between tries), `retype_tries` from `ZERO_STEP` |
| `arch/x86_64.rs` | `TrapPage` (the one `asm!` of a trap, with no option, C-RT-1), `counter` (fenced), `stop`, and the three first references: `buffer_at`, `clock_at`, `words_at` |
| `buffer.rs` | the message buffer as 512 atomic words: message words, capabilities given, slots taken into, the hint, a thread's register image |
| `cap.rs` | `invoke`, which holds every call against `columen_abi::arguments` **at run time** and sends nothing the table does not describe (`Error::Layout`); `Cap<K>` and the 40 methods the table lays out |
| `ipc.rs` | `call`, `send`, `recv`, `reply_recv`, `signal`, `wait`, `yield_now`; a receive is a message, bits or a fault by the kernel's marks |
| `slots.rs` | the free slots of one CNode, never slot 0 |
| `clock.rs` | the rate page through the ABI's reader; a deadline so many nanoseconds on, never early, never one of the two values that are no deadline |

Differences from §3, and what is not built yet:

- The comparison with the argument table is in the code, not only in a test: a call
  whose arguments are not what the table says is refused before any trap. The test
  then makes every wrapper once and compares each word, the label, the capability
  register and the count; and holds the list of methods offered to the table both
  ways.
- **The trap's instructions run on a host** (`tests/gate.rs`): a stub that stands for
  the trap page adds a different amount to each register the ABI names and overwrites
  `rcx` and `r11`, so each field of `Registers` is seen to travel in its register both
  ways. That answers part of R3 (which register carries what) without the kernel.
- Not yet built, and built with the root task that first uses them: `Memory`, `Space`,
  `serve`, the entry and the boot information's reading, the log through `SAY` with
  its compile-time bar, the seed. `Slots` knows slot 0 only; the root task gives it
  the free range the boot information names.
- Still owed for R3: every method made once by a real trap in the Vaahana boot (with
  slice 2), and the kernel's reader as a host gate once the harness is a module.

Planted faults: 32, each a change to one line of the runtime, each run against the
tests. **Correction (2026-12-27, later):** this section first said that 32 of 32 were
found. That run proved nothing: the copies it planted faults in lacked the workspace's
root, so cargo refused every one and each refusal was counted as a fault found. Run
again with a copy that has nothing planted and must pass, and with only a failing test
counted as found: 31 of 32. The one missed was a deadline rounded down, because the
test's nanosecond was a whole number of counts; the test now uses a rate where it is
not, and 32 of 32 are found.

## 12. The rest of slice 1, and slice 2, as built (2026-12-27; reviewed, nothing High)

### 12.1 The runtime

| module | what |
|---|---|
| `memory.rs` | `Untypeds`: objects out of the smallest block that has room; whether it has is asked of the kernel and not counted here. `Space::map`: a mapping with the tables it lacks, asked likewise (`NotConfigured`, `AlreadyMapped`); a table made and not needed is kept for the next |
| `start.rs` | `Boot` (boot information, trap page, the seed taken once, overwritten and its capability deleted, the clock), `root_entry!`, `own_buffer`, `given` and `Begin` for a thread begun by another |
| `log.rs` | a line through `SAY`, only with the feature `test-kernel`. The root task holds `columen_rt::TEST_KERNEL` against its own feature when it is compiled, so no other crate of a build turns it on unseen; the smoke script looks for the trap number in both programs |
| `ipc.rs` | `Incoming::word(n)`: a message's word by its number, in a register or in the buffer. Mixing the two up was the first mistake made with the crate |
| `cap.rs` | `read_faults` reads its two words from the message buffer, where the kernel puts them; a method that answers with a word is believed only if the kernel says it answered with one |
| `slots.rs` | a range comes from the boot information or from the CNode's own size and no longer from a caller's numbers |

`Slots` and `Untypeds` have room for as much as their type says (512 slots and one
block unless said otherwise) and refuse more. The first boot ran the root task's
64 KiB stack over: `Slots` had room for the largest CNode there can be, 2 KiB each, and
was moved by value.

### 12.2 The root task

`columen/cells/root`. `Root::begin` does §4.2's steps; `Root::next` answers the last
caller and waits for a call or a fault; a cell that faults is suspended and its time
unbound; `Root::take_down` ends one. `grants.rs` is the ledger of §4.3 with C-RT-3's
intermediate copies: a CNode of its own holds one capability for each grant, a row
says what it is (a copy, memory of the cell's alone, a ticket), and a cell's end
revokes and deletes its rows and no others, its memory last.

Everything a cell is made of comes from its one block of memory: its address space,
tables, thread, time, CNode, stack, buffer, and the CNode the root task keeps its
capabilities to them in. So one `Revoke` of the block is the end of all of it.

Built for a kernel to run, the root task starts nothing yet: it begins and waits.
With `test-kernel` it starts the second thread and makes the tour of §12.3.

- **The second thread is in an address space of its own**, as §10 (K4) allows, and not
  in the root task's as §4.2's last sentence had it. It runs the root task's code
  through tickets of its own and has none of its data: its fault is a read of a word
  of the root task's, and the address in the report is that word's.
- **A CNode is written only through a capability in the root CNode.** The kernel names
  the slot a CNode method changes by the invoked capability's index in the caller's
  root CNode, so a method made on a CNode capability kept in a second CNode is
  `InvalidSlot`. A cell's own CNode therefore takes a slot of the root
  CNode while it is filled. This is meant (kernel thread, 2026-12-27); it can be moved to a second CNode afterwards and back when needed.

### 12.3 How it is checked

- Host tests: 26 (`rt` 22, `root` 4). Lines with `unsafe`, declarations and blocks:
  29 in `rt/src` and one attribute (two of them only with `test-kernel`), 2 in
  `root/src`, 2 in `rt/tests`.
- `sh scripts/columen-cells-smoke.sh`: 69 checks in about 20 seconds under Vaahana's
  software machine with an IOMMU and three processors, on the tree's own `--test`
  kernel with the loader built once more around it. Nothing in `columen/image` is
  changed. 60 of the checks are lines the root task says, which must come once each,
  in order, and no others.
- **R3 is met: every method the runtime offers and every trap is made by a real trap
  and answered with success.** The gate the root task uses in this build notes which
  were, and the run fails with the name of one that was not. Devices go as far as
  attach, detach, a handler and its `Ack`; no device is driven.
- The root task as it would run is booted too: it neither stops nor leaves its core.
  It cannot say more than that.
- Planted faults, each run with an unchanged copy beside it that must pass: 30 more in
  the host tests, 30 found; 21 that need the boot, 21 found, each by the check meant
  for it. Three of the host tests were made stronger for this (a CNode smaller than the
  account; slots given back after a cell's end, and after an answer nobody took).

### 12.4 The review of 2b75503, taken in

| id | sev | finding | what is done |
|---|---|---|---|
| C-RT-4 | Medium | `Root::next` did not look at the kernel's mark that an answer's capabilities stayed here: the ledger would have had a row for something the cell never got | where the caller took nothing, or the answer was not delivered, the grants it named are taken back and their rows go. Shown by the second thread, which refuses a gift |
| C-RT-5 | Medium | the first fix took a receive that succeeded for an answer that was delivered. The kernel says `REPLIED` only beside an error (an answer whose caller has gone is no error, C-L-6), so after a success nobody can tell, and a caller that lets its deadline pass and calls again at once left a row for what nobody got | an answer that carries a capability is given alone (`ipc::hand_over`): a `ReplyRecv` that receives, without waiting, at an endpoint nobody else can reach, always ends in an error, and beside it the kernel says what became of the answer. Then a `Recv`. One trap more, for such answers only. Shown by the second thread in the reviewer's own case |

- A ticket is a type of its own that does not say its slot, so it cannot be copied:
  a copy would outlive the ticket's deletion and nothing could call it back.
- The second thread touches a word of the root task's static data in one life, and in
  another the random words the kernel drew for the root task; both are its fault.
- Cells are numbered from 1. A cell that could not be stopped is reported as that.

### 12.5 Open

- **A start that fails half way** leaves what it made in the ledger, where `take_back`
  finds it, but the two root slots it took are not given back: nothing looks after a
  cell that never was. To be done with the loader, which starts cells for others.
- **Memory given back is not free again in the root task's block.** The kernel lets a
  block begin again only when nothing made from it is left. That accounting is the
  memory manager's.
- `Thread.SetPriority` and the time-out endpoint are not laid out in the ABI, so
  neither is offered.
- Not run under KVM.
