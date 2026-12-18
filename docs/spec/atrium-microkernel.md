# The Atrium microkernel

**Status: draft spec, 2026-12-18; MK-D1 to MK-D7 accepted by Shankar the same day ("agreed with the decisions"); the name (MK-D8) is open.** Nothing is built. Working name until Shankar picks one
(NAMING.md; "Cardo" was suggested). Asked by Shankar the same day: "what is our
device-driver model? what is our method to transition from os level protected mode to
userspace? ipcs? syscalls? do we do formal verification of the kernel to harden it? the
ultimate objective is a system that can stay up for years without hanging/crashing and
requiring a shutdown.. live kernel patching should be designed in from scratch".

**Read with the [critical review](../reviews/2026-12-18-microkernel-design-review.md) (2026-12-18): it lists
gaps, contradictions and overclaims in this draft that are not yet fixed here.**

**Decided so far (Shankar, 2026-12-18):** a true microkernel with a very small trusted
surface; content addressing in the kernel only as guaranteed immutability (sealed objects).

**Background, in order:**
[kernel investigation](../reviews/2026-12-18-atrium-kernel-investigation.md) (why not a
FreeBSD port), [secure OS from first principles](../reviews/2026-12-18-secure-os-first-principles.md)
(the principles P1–P12 and the constraints), [kernel design for 2026](../reviews/2026-12-18-kernel-design-2026.md)
(the charter R1–R13 this spec implements). FreeBSD stays the shipped kernel while this
is built.

## 1. Short answer

- **Objects and capabilities.** The kernel manages a dozen object types (§2): untyped
  memory, frames, sealed objects, address spaces, threads, scheduling contexts, endpoints,
  notifications, reply objects, capability tables, IRQ handlers, DMA domains, and one
  update object. Every operation is an invocation of a capability. There are no paths,
  users, files, sockets or devices in the kernel.
- **System calls (§3).** Eight traps, async-first (§5.5): `Call`, `CallAsync`,
  `ReplyRecv`, `Send` (never blocks), `Recv`, `Signal`, `Wait`, `Yield`; every wait takes a
  timeout, and timeout 0 is a poll. Everything else (map a page, start a thread, revoke
  a grant) is a typed method invoked on an object's capability through `Call`. About 45
  methods in all, each with its rights and a worst-case time.
- **Entering and leaving the kernel (§4).** arm64: user at EL0, kernel at EL1, `SVC` for
  calls; x86-64: ring 3 to ring 0 through FRED where the CPU has it, `SYSCALL` otherwise.
  The kernel is **event-driven with one stack per core**: it never blocks inside itself,
  so between two calls its whole state is the objects in memory. That one choice is what
  makes proofs tractable, hangs impossible inside the kernel, and live replacement simple.
- **IPC (§5).** Synchronous call/reply for requests, with the caller's CPU budget lent to
  the server; notifications for events and interrupts; shared-memory rings plus doorbells
  for bulk data; sealed objects for immutable payloads. Aqueduct runs on top.
- **Drivers (§6)** are ordinary cells: a device's registers, an IRQ bound to a
  notification, and a DMA domain (IOMMU context). Every driver protocol is restartable, so
  a driver crash is a device reset and a reconnect, not a system crash. The only device
  code in the kernel is the interrupt controller, timer, IOMMU and CPU power states.
- **Verification (§7).** An executable model of the kernel in Rust; Verus proofs that the
  implementation refines it for the core (capabilities, revocation, memory, IPC,
  budgets); proofs that the kernel cannot panic; Kani on the arch layer's pure logic;
  model-based fuzzing for the rest. Honest scope: core proved, assembly and hardware
  interfaces tested.
- **Uptime (§8).** The kernel cannot leak (no heap), cannot hang (bounded calls, no
  blocking inside), and is proved panic-free. Everything above it is restartable under a
  supervisor tree. What can still force a reboot is listed, and is short.
- **Live kernel update (§9)** is whole-kernel replacement, not function patching: a new
  signed kernel image is loaded, every core meets at the kernel boundary, the new kernel
  adopts the old one's objects through a proved migration, and the system carries on.
  DMA and devices keep running through it. Target pause under 1 ms when no object layout
  changes.

## 2. Objects and capabilities

### 2.1 Capabilities

A capability is a 32-byte slot in a capability table (CNode):

| field | bits | meaning |
|---|---|---|
| object | 64 | physical address of the object, never exposed to user space |
| type | 8 | object type |
| rights | 16 | read, write, grant, grant-reply, exec-mint, map, revoke, debug, … per type |
| badge | 64 | set when a capability is minted; delivered to the receiver on every message (§5.1) |
| generation | 32 | detects stale capabilities after an object is recycled |
| derivation links | rest | position in the derivation tree, for complete revocation (§2.3) |

The layout keeps CHERI's shape (bounds, rights, sealing), so a future CHERI port maps
kernel capabilities onto hardware ones. User space names capabilities by slot index in its
own CNode; it never sees the slot's contents.

**Rights only narrow.** `Mint` and `Copy` produce a child with equal or fewer rights.
**Badges are set once**, by whoever mints; Atrium's supervisor puts the principal there
(person, persona, app, publisher, instance), so every server knows exactly who is calling
without a uid lookup.

### 2.2 Object types

| object | what it is | notes |
|---|---|---|
| **Untyped** | a power-of-two range of physical memory | the only source of kernel objects (`Retype`); holding it is holding memory (R5) |
| **Frame** | a page or large page of memory | mappable; device frames are uncached and cannot be retyped |
| **Sealed** | a frame set made permanently read-only | content addressing's kernel half; mappable read-only or, through `ExecMint`, executable (R10) |
| **AddressSpace** | a page-table root with an ASID/PCID | page-table pages come from the owner's untyped |
| **Thread** | registers, FPU/SIMD state, fault endpoint, IPC buffer, address space, CNode | no kernel stack: the kernel's stack is per core |
| **SchedContext** | a CPU budget, period, and core | a thread runs only with one; passive servers borrow the caller's (§5.1) |
| **Endpoint** | a rendezvous for synchronous messages | queues of waiting senders and receivers |
| **Notification** | a 64-bit word of event bits, with a fixed maximum of waiters set when it is made | asynchronous; IRQs, ring doorbells and contended user-space locks land here (§5.7) |
| **Reply** | a one-shot right to answer one call | made by `Call`, consumed by the reply |
| **CNode** | a table of 2^n capability slots | the kernel's only naming structure |
| **IRQHandler** | the right to receive and acknowledge one interrupt line or MSI vector | bound to a notification |
| **DMADomain** | an IOMMU context for one device function (or PASID) | maps only frames the holder owns (§6.3) |
| **Domain** | a timing-isolation domain (a persona, the vault) | the scheduler flushes micro-architectural state between domains (R8) |
| **Update** | the right to replace the kernel (§9) | held only by the supervisor |
| **Core** | one CPU core's power controls: online/offline, idle-state table, performance hints, energy counters | held by the power cell (§11a) |
| **Platform** | system sleep entry and wake sources | held by the power cell (§11a) |

Virtual CPUs for running VMs inside cells (Vaahana, Peregrinus) are a later object type,
not in v1.

### 2.3 Revocation

Every capability is a node in a derivation tree. `Revoke` on a capability deletes all its
descendants; `Revoke` on an untyped deletes every object made from it, and the memory
returns to the untyped's holder. Revocation is the only way objects die, so there is no
reference counting in the kernel and no use-after-free of kernel objects. Long revocations
are preemptible (§4.4) and resumable.

## 3. The call set

### 3.1 Traps

| trap | effect | blocks? |
|---|---|---|
| `Call(cap, msg)` | send to an endpoint and await the reply in one trap, with a direct switch to the server; or invoke a method on any other object | until the reply (endpoint) / no (methods) |
| `CallAsync(ep, msg, reply)` | send a request and return at once; the reply lands later as a completion on the notification the caller bound to its Reply object (§5.5) | no |
| `ReplyRecv(reply, ep, msg)` | answer one call and wait for the next, in one trap (the server fast path) | yes |
| `Send(ep, msg)` | one-way message; **never blocks**: if the receiver's queue is full it returns `Full` to the sender, never drops silently | no |
| `Recv(ep, timeout)` | wait for a message or a notification bound to the thread; timeout 0 polls | yes |
| `Signal(ntfn)` | OR bits into a notification | no |
| `Wait(ntfn, mask, timeout, hint)` | wait for any bit in `mask`, return and clear those bits; timeout 0 polls; `hint` is the expected wait (§5.5); several threads may wait on different bits of one notification (§5.7) | yes |
| `Yield` | give up the rest of the current budget slice | no |

Every blocking trap takes an optional **timeout**, so every wait in the system is bounded
(the project rule "bound every wait loop" holds at the lowest level).

### 3.2 Methods (invoked through `Call`)

| object | methods |
|---|---|
| Untyped | `Retype(type, size, count, dest slots)` |
| CNode | `Copy`, `Mint(rights, badge)`, `Move`, `Delete`, `Revoke`, `Rotate` |
| Frame | `Map(as, vaddr, rights, cache)`, `Unmap`, `Seal` → Sealed |
| Sealed | `Map(as, vaddr, read)`, `ExecMint(as, vaddr)` (needs exec-mint right) |
| AddressSpace | `AssignASID`, `MapTable`, `Flush` |
| Thread | `Configure`, `SetSpace`, `SetIPCBuffer`, `SetFaultEndpoint`, `SetPriority`, `BindSchedContext`, `BindNotification`, `Resume`, `Suspend`, `ReadRegisters`/`WriteRegisters` (debug right only) |
| SchedContext | `Configure(budget, period, core, domain)`, `Consumed` |
| IRQHandler | `SetNotification`, `Ack`, `Clear` |
| DMADomain | `Attach(device)`, `Map(frame, iova, rights)`, `Unmap` (returns only after IOTLB invalidation completes), `Detach` |
| Domain | `Configure(flush policy, core set)` |
| Update | `Stage(image)`, `Check`, `Commit`, `Abandon` (§9) |
| Core | `SetOnline(bool)`, `SetIdleTable(states)`, `SetPerf(min, max, preference)`, `ReadCounters` (§11a) |
| Platform | `Suspend(state, params)`, `SetWakeSource(irq, on)` (§11a) |
| IRQHandler (addition) | `SetAffinity(core)`, `SetWake(on)` |

That is 8 traps and about 50 methods. Adding either is a charter change (R2).

### 3.3 Faults are messages

A thread's page fault, undefined instruction, alignment fault, CFI violation (PAC, BTI,
GCS, CET), tag mismatch (MTE) or timeout is turned into a message on its **fault
endpoint**, normally held by the supervisor. The kernel never kills anything by policy;
the supervisor decides to restart, debug or drop. This is how crashes become restarts (§8).

## 4. Entering and leaving the kernel

### 4.1 Privilege levels

| | user | kernel | not used in v1 |
|---|---|---|---|
| **arm64** | EL0 | EL1 | EL2 (VHE only later, for VCPUs), EL3 (firmware; PSCI calls only) |
| **x86-64** | ring 3 | ring 0 | VMX root/non-root later, for VCPUs |

### 4.2 How a call enters

- **arm64:** `SVC #0` with the trap number in `x7`, the capability index in `x0` and up to
  six message words in `x1`–`x6`; longer messages use the thread's IPC buffer (up to 120
  words and 4 capabilities), which the kernel reads **once** (R4). Interrupts and faults
  enter through the vector table at `VBAR_EL1`.
- **x86-64:** **FRED** (Flexible Return and Event Delivery) where the CPU has it: one
  hardware-defined entry for syscalls, interrupts and exceptions, with no `swapgs` and no
  stack switching tricks, which removes a long list of historic entry bugs. Without FRED:
  `SYSCALL`/`SYSRET`, with the return path checking for a canonical user RIP (the
  `SYSRET` privilege bug) and using `IRET` when in doubt. Same register convention in
  spirit: trap in `rax`, capability in `rdi`, message words in `rsi`, `rdx`, `r10`, `r8`,
  `r9`, `r12`.
- **Fast path:** `Call` and `ReplyRecv` between two threads on the same core with
  register-sized messages and no capability transfer take a short, separately verified
  path (target: a few hundred cycles, as in seL4).

### 4.3 Address spaces and the kernel's own mapping

- The kernel is **not mapped in user address spaces** (R8). On arm64 the user's `TTBR1`
  maps only a small entry trampoline, switched to the full kernel tables on entry; `E0PD`
  is set where present; ASIDs make both switches free of TLB flushes. On x86-64 the same
  with PCIDs (a KPTI-style split, always on).
- Hardware user-memory guards are always on: PAN and PXN/UXN on arm64; SMAP and SMEP on
  x86-64. The kernel reads user memory only through one copy routine.
- CFI is on in the kernel: PAC on return addresses and BTI landing pads (arm64), CET
  shadow stack and IBT (x86-64). User cells get the same (GCS on arm64 where present).
- Switching between timing domains (§2.2 Domain) flushes branch predictors, L1D and
  other per-core state the CPU allows flushing.

### 4.4 Event-driven kernel, one stack per core

- The kernel runs with interrupts masked and never sleeps. A call either finishes or
  leaves the thread blocked *as data in an object* (a queue on an endpoint) and returns to
  another thread. There is no kernel thread and no saved kernel stack.
- Long operations (revoking a large tree, clearing a large retyped region) have
  **preemption points**: they check for a pending interrupt every bounded step, record
  progress in the object, and restart the call later. So every entry has a proved
  worst-case time (R7).
- **Multicore v1:** one kernel lock, held for the few microseconds a call takes. seL4
  shows this scales well for short calls; we measure on 8–16 cores before any finer
  locking, and keep the per-core fast path lock-free where the proof allows. A clustered
  design (a kernel instance per core group) is the fallback if the lock shows up.

## 5. IPC

### 5.1 Synchronous calls

- `Call` on an endpoint transfers the message and, optionally, up to 4 capabilities, and
  gives the server a **Reply** object. The server's `ReplyRecv` answers and waits.
- The receiver gets the **badge** of the capability the caller used. Atrium identity
  (person, persona, app, publisher, instance) arrives with every request, unforgeably.
- **Budget lending:** servers are *passive* (they have no SchedContext of their own); the
  caller's budget runs the server for the length of the call. A hostile client cannot make
  a server work on someone else's time, and priority inversion through servers cannot
  happen.
- A call can time out; a server that dies mid-call makes the caller's call return an
  error (the Reply object is revoked), never a hang.

### 5.2 Notifications

Async event bits. Interrupts, ring doorbells, timers and "data ready" all land here. A
thread can wait on one notification and one endpoint at once.

### 5.3 Rings and sealed objects for bulk data

- **Rings:** two cells share frames (granted by capability), lay out a ring buffer, and
  ring each other's notification. No kernel copy, no kernel parsing. This is how block I/O,
  network frames, audio, input events and GPU submission move. It is io_uring's speed
  without io_uring's in-kernel engine.
- **Sealed objects:** immutable payloads (a Fresco scene, a file block, an update chunk)
  pass as a capability to a sealed object: zero-copy, and the receiver reads exactly what
  the sender produced.

### 5.4 Aqueduct on top

Aqueduct's envelope and class registry map directly: a connection is an endpoint
capability; the envelope is the message; CAS payloads are sealed objects; Aqueduct's
"who is calling" is the badge. The service layer above Aqueduct changes little.

### 5.5 Async first, with sync as a fused fast path

Asked 2026-12-18: "should the os be fully async or also support sync syscalls? i refer
you to our hardware OS in Karythra." Karythra (`~/src/hw/karythra`, Shankar's
content-addressed processor) has no system calls at all: tasks talk through hardware
mailboxes (`MBSEND` never blocks; `MBWAIT` yields the core and the TSU wakes the task the
moment a message arrives), `SPAWN` returns a future, `AWAIT` yields with a latency hint
(`AWAIT.L1` … `AWAIT.USER`), and messages carry content hashes, not data. The Laminar
scheduler started there too.

**Answer: async first, no blocking system calls, and one fused synchronous call kept
for speed.**

- **Nothing in the kernel blocks except waiting for a message or an event**, which is
  exactly Karythra's `MBWAIT`. There is no blocking `read` or `write` in the kernel because
  the kernel has no I/O: every I/O request is a message to a cell, so it is asynchronous by
  construction.
- **`Send` never blocks** (Karythra's `MBSEND`). A full queue returns `Full` to the sender.
  Karythra drops on a full mailbox; we refuse loudly instead, per the project rule that
  silent drops hide bugs.
- **`CallAsync` is a request with a future.** The Reply object is the future: it is made
  from the caller's own memory, bound to a notification, and completes exactly once. A
  cell can have only as many requests in flight as Reply objects it has made, so
  **back-pressure comes from memory the caller holds**, not from a server-side queue a
  hostile client can fill.
- **`Call` stays, as the fused form of "send, then await the reply".** It is not a
  different model, it is `CallAsync` plus `Wait` in one trap, and it is kept because a
  fused call does three things the split form cannot:
  1. **Direct switch:** the kernel moves straight from the caller to the waiting server
     on the same core, with no trip through the scheduler (the IPC fast path, a few
     hundred cycles).
  2. **Budget lending:** while the caller waits, its CPU budget runs the server (§5.1).
     With split async calls the server works on its own time, so accounting needs the
     explicit rule below.
  3. **Simple proofs and simple servers** for small control requests.
- **Who pays for async work:** a `CallAsync` request carries a budget reference from the
  caller's SchedContext, and the server runs that request on it. A server never spends its
  own time on a client's work, sync or async.
- **Wait hints, from Karythra's `AWAIT.*`:** `Wait` and `Recv` take the expected wait
  (cache-short, device-short, network, human). The kernel spins briefly for short waits,
  and for long ones parks the core in a deeper idle state. This is how the latency hint
  turns into power saving on hardware that has no TSU.
- **Bulk data** stays on shared rings with completion queues (§5.3), the async form for
  throughput; payloads are sealed objects, Karythra's "messages carry hashes".
- **In user space,** each cell runs one Rust async executor that waits on one
  notification. Blocking APIs are library code: the POSIX personality's `read()` is an
  await inside the personality, so FreeBSD programs still see blocking calls.

What we do not copy from Karythra: futures as kernel objects with `FCHAIN`/`FJOIN`
(composition belongs in the user-space executor, keeping the kernel small), and global
mailbox numbers (ours are capabilities, so a cell can only reach mailboxes it was given).

### 5.6 Async first on a general-purpose CPU

Karythra makes waiting nearly free in hardware: the TSU parks a task and wakes it on the
mailbox write. An ordinary CPU has no such unit, so the costs change:

- **A wake is a scheduler pass**, and across cores an IPI; a core in a deep idle state can
  take tens of microseconds to come back. A small request done as `CallAsync` + `Wait`
  therefore costs several times a fused `Call`, which switches directly to the server on
  the same core. This is why `Call` stays (§5.5); M1 measures both.
- **Rings amortise the cost**: many requests per doorbell, so storage, network, audio and
  scene uploads gain from async exactly as io_uring and NVMe queues do.
- **Hot pairs share a core or poll**: a chatty client and server are placed on one core,
  or the receiver waits on the ring's cache line in user space where the CPU allows it
  (arm64 `WFE`/`WFET`, x86 `UMONITOR`/`UMWAIT`), the closest a general CPU gets to
  `MBWAIT`, with no kernel entry. Intel user interrupts (UINTR) are a later option for
  cross-core doorbells without the kernel.
- **Service cores** (the compositor, audio, the network stack) can be pinned, which is
  Karythra's spatial multiplexing approximated on a CPU.
- **Cancellation**: dropping a Rust future does not stop the server's work, so every
  protocol is idempotent and epoch-based (§6.4); a cancelled request may still complete,
  and its Reply is simply discarded.

Atrium's daemons are already event loops on kqueue (over 400 uses in the tree), so moving
them to one executor waiting on one notification is a change of transport, not of style.

### 5.7 Synchronisation

Asked 2026-12-18: "synchronisation primitives?"

**Inside the kernel** there is almost nothing to synchronise, by design:

- The kernel runs with interrupts masked and never sleeps (§4.4), so there are no sleeping
  locks, no RCU, no reference counts (objects die only by revocation, §2.3) and no
  deferred work.
- Multicore v1 uses **one fair lock** (a ticket or MCS lock; MK-D7). Every hold is short
  and bounded by preemption points, so the worst wait is the number of cores times the
  longest hold, which goes into the bounded-time proof.
- Cross-core actions (waking a thread on another core, TLB shootdowns, live-update
  rendezvous) are IPIs with bounded handlers; ASID/PCID generations avoid most shootdowns.
- Atomics follow the Rust (C++11) memory model with explicit orderings; arm64 requires
  LSE atomics (ARMv8.1, which every target has), so there are no LL/SC retry loops.

**In user space**, the kernel offers only two blocking primitives, the notification and
the endpoint, and everything else is a library (`atrium-sync`) built on atomics:

| primitive | how |
|---|---|
| `Mutex`, `RwLock`, `Condvar`, `Semaphore`, `Barrier`, `Once`, thread parking | an atomic word per lock; uncontended operations never enter the kernel. A contended waiter marks the word, then `Wait`s on **one bit of a notification**; the releaser sees the mark and `Signal`s that bit. Each lock hashes to (notification, bit), so a cell needs a handful of notifications, not one per lock. Spurious wakeups are allowed and rechecked, as with futexes |
| futexes for the POSIX personality and Rust `std` | FreeBSD `_umtx_op` wait/wake implemented the same way in the personality; no requeue and no kernel priority-inheritance futexes, the two features behind the worst Linux futex exploits |
| short spins | a bounded spin (about a microsecond) before waiting, using `WFE` (arm64) or `UMWAIT` (x86) so spinning costs little power |
| read-mostly data | publish an immutable snapshot (a sealed object, §2.12 of the first-principles study) and swap one pointer; readers never lock. Content addressing makes this the natural pattern for configuration, policy and catalogues |
| async code | the executor's own primitives (async mutex, channels) sit on the same notification bits |

**Rules across trust boundaries:**

- **Never share a lock with a less-trusted cell.** A holder that never releases is a
  denial of service, and a lock word in shared memory can be forged. Between cells, use
  only lock-free single-producer/single-consumer rings with a doorbell (§5.3), and the
  consumer validates every index and length it reads (AGENTS.md: bound everything a peer
  controls).
- **Priority inversion:** within a cell, threads trust each other; realtime threads
  (audio, the compositor's frame thread) stay lock-free and talk to other threads over
  rings, as Lyra does today. Across cells, inversion cannot arise because servers run on
  their callers' budgets (§5.1).

**Every wait has a timeout** (§3.1), so a lost wakeup is a bounded delay, never a hang.

**Verification:** the kernel lock is inside the Verus proof (§7); `atrium-sync` is
model-checked with `loom` (MIT), which explores thread interleavings exhaustively for
small cases, plus Kani harnesses; debug builds check lock ordering to catch deadlocks.

## 6. The device-driver model

Power-aware driving (leases, boost, predictive wake, batching, warm resume) is specified in
[atrium-microkernel-drivers.md](atrium-microkernel-drivers.md).

### 6.1 A driver is a cell

A driver cell is given exactly:

- **MMIO:** device frames for its function's registers (uncached, not executable).
- **Interrupts:** an IRQHandler bound to a notification (MSI/MSI-X vectors through the
  interrupt remapper; legacy lines only where nothing else exists).
- **DMA:** a DMADomain for its function, and frames it may map into it.
- **Budget:** a SchedContext.
- **Upstream:** an endpoint to the device manager and the class protocol it serves.

It holds no secrets, no files and no network unless its job is the network. Drivers that
parse hostile input (USB class drivers, Bluetooth, Wi-Fi frames) are split as Atrium
already does: the controller driver moves bytes, a separate cell parses them.

### 6.2 Who owns what

| piece | where |
|---|---|
| interrupt controller (GICv3/v4, APIC/x2APIC), timers, IOMMU programming, CPU idle and power states (PSCI, MWAIT/ACPI C-states via the power cell's hints) | **kernel** arch layer: the only device code in the kernel |
| ACPI tables and the AML interpreter; device tree | **platform cell** (AML is firmware-supplied bytecode: interpreted outside the kernel) |
| PCI enumeration, config space, resets, power | **device manager cell** (Dispensator's successor): hands each function's capabilities to its driver cell |
| NVMe, virtio, xHCI, NICs, AMD GPU and display, audio controllers, Wi-Fi | one **driver cell** per device |
| USB class drivers (HID, storage, audio, Bluetooth HCI), filesystems on removable media | separate **parser cells**, as Tactus, Vinculum and Capsa are today |

### 6.3 DMA safety

- No device runs before its IOMMU domain exists; default deny. Interrupt remapping on.
- A DMADomain maps only frames whose capability the driver holds, and the kernel records
  each mapping in the frame's derivation tree: revoking the frame unmaps it from the IOMMU
  **and waits for the IOTLB invalidation to complete** before the memory can be reused
  (a classic driver use-after-free).
- ATS (device-side translation caching) is off for any device that is not soldered down.

### 6.4 Restartable by contract

Every class protocol (block, network, input, audio, display, USB transfer) carries an
**epoch** and uses idempotent requests. When a driver faults: the supervisor revokes its
cell, the device manager resets the function (FLR or controller reset), the IOMMU domain
is cleared, a fresh driver cell starts, and clients see "epoch changed", resubmit what was
in flight and carry on. Fresco clients already survive a renderer restart this way
(fresco-recovery.md); every driver protocol must do the same before it ships.

### 6.5 Performance

The data path never enters the kernel except for doorbells: the driver maps its queues,
the client maps its ring, interrupts arrive as notification bits. A driver may poll with
its own budget when latency matters more than power (NVMe, audio).

## 7. Formal verification

### 7.1 What is proved, and how

| layer | method | properties |
|---|---|---|
| **Abstract model** | an executable specification in Rust: kernel state as plain data, each trap and method as a pure function | the reference everything else is checked against |
| **Core** (capabilities, derivation tree, retype, revoke, IPC transfer, scheduler and budgets, sealed objects, update migration) | **Verus**: the implementation refines the model | rights never grow; revocation is complete; objects never overlap; untyped memory is never handed out twice; a sealed object never becomes writable; one cell cannot read or write another's memory without a capability; budgets are enforced |
| **Whole kernel** | Verus and the compiler: **no panics**, no arithmetic overflow, no out-of-bounds index, no `unwrap` | the kernel cannot crash on any input (§8) |
| **Bounded time** | static WCET analysis per call on the compiled binary, plus a proof that every loop has a preemption point | the kernel cannot hang (R7) |
| **Arch layer** (entry assembly, context switch, page-table formats, cache and TLB maintenance) | **Kani** for the pure logic (page-table encoders, register packing); review and model-based tests for assembly; later, ISA semantics (Sail models for Arm and x86) | the small part no prover covers yet, kept to a few thousand lines |
| **Above the kernel** | Kani and Miri as today (1178 harnesses); fuzzing | the supervisor, vault and verifier proved for their key invariants first |

### 7.2 Testing that backs the proofs

- **Model-based fuzzing:** random sequences of traps run against the kernel and the
  executable model in lockstep; any divergence is a bug in one of them.
- **syzkaller** descriptions for the 8 traps and 45 methods.
- **AI audit** of every kernel change, and the standing adversarial reviewer.

### 7.3 Honest scope

seL4's full proof took about 20 person-years with a specialist team. We aim for the
core's refinement proof and whole-kernel panic freedom, which are smaller, and grow the
proof as the kernel stabilises. The kernel is kept to roughly 10–15k lines precisely so
this stays possible.

## 7a. Debugging

Asked 2026-12-18: "debugging features? kernel bugs are usually hard to find". They are
hard in monolithic kernels for three reasons: the state is huge and unstructured, the
failing run cannot be reproduced, and the crash destroys the evidence. Each is answered
by a property this kernel already has.

### 7a.1 Every kernel run can be replayed

- The kernel is event-driven and its state between calls is only its objects (§4.4).
  Its behaviour is therefore a pure function of its inputs: the traps and their
  arguments, interrupts, timer reads, IPIs and the hardware values it reads.
- A **flight recorder** logs those inputs in a per-core binary ring, always on (a few
  nanoseconds per event; target under 2% overhead), together with every scheduling
  decision, IPC transfer, fault and update step.
- **Replay** feeds a recorded trace into the executable model (§7.1) or into the kernel
  itself under Vaahana, and reproduces the run exactly, as many times as needed.
- **Divergence finds the bug**: replaying the same trace through the model and the kernel
  in lockstep stops at the first call where they disagree, which is where the bug is.
  The model-based fuzzer (§7.2) uses the same machinery, so every fuzzer finding arrives
  with a replayable trace.

### 7a.2 Bugs are caught at the call that causes them

A **checking build** of the kernel runs the model's invariants after every call (the
capability tree is consistent, untyped regions do not overlap, every queue is well-formed,
no sealed object is writable). Corruption is reported at the call that caused it, not
millions of instructions later where it crashes. On arm64 hardware with memory tagging the
checking build also tags kernel objects, so a stray access in the arch layer faults at
once.

### 7a.3 Kernel state is structured and inspectable

- Every kernel object has a typed, versioned layout (needed for live update, §9.4). The
  same schema makes any snapshot of kernel memory **self-describing**: a tool can walk it
  offline and print every object, capability and queue by name.
- A **debugger cell** holding the Debug capability can read a consistent, read-only
  snapshot of kernel objects on a running system ("show every capability this app holds,
  and where it came from", "why is this thread blocked"). Kernel addresses are never shown
  to anything without that capability.
- **If the kernel ever stops unexpectedly** (in the arch layer or because hardware fails),
  a minimal handler writes the registers, the flight-recorder rings and a snapshot marker
  to a reserved region that survives a warm reset, then reboots. The next boot collects
  them as a crash bundle. On hardware that cannot keep memory over reset, the bundle goes
  to the disk's reserved area before the reset. This replaces "capture the hung guest
  with dump-guest-memory" (AGENTS.md) for this kernel.

### 7a.4 Debugging cells (drivers, services, apps)

- A debugger cell attaches to a thread with the debug right: read and write registers,
  hardware breakpoints and watchpoints (the kernel switches debug registers per thread),
  single step, and faults delivered to the debugger's endpoint. A GDB remote stub runs in
  the debugger cell, so Artifex's debugger and plain `gdb`/`lldb` both work.
- **Record and replay a cell**: everything a cell receives comes through messages,
  notifications and ring doorbells, which the kernel can log for that cell alone. A
  crashing driver or service can then be replayed deterministically, offline, with the
  debugger attached. Races inside shared memory between the cell's own threads are the
  one thing this does not capture.
- A cell that crashes leaves a **core bundle** (registers, its recent trace, its memory if
  its manifest allows) for its supervisor; personal data stays in the persona's key group
  (AGENTS.md at-rest rule), so cores of persona apps are encrypted to that persona or not
  kept.

### 7a.5 Tracing and profiling

- The flight recorder, per-cell CPU and energy accounting, IPC latency histograms and
  hardware counters (PMU, read through the Core capability) are exported in atrium-trace's
  format, so kernel, driver and app events appear on one timeline.
- A sampling profiler cell uses the PMU with the Debug capability; it sees only the
  cells it was given.
- Hardware instruction trace (Arm ETE/CoreSight, Intel PT) can be enabled for the kernel
  in checking builds, for a full control-flow record leading up to a failure.

### 7a.6 Below the kernel

During bring-up, Vaahana and QEMU gdbstubs debug the kernel itself (Vaahana's EL2 gdbstub
is on its request list); on hardware, JTAG/CoreSight. These are for the arch layer; the
rest of the kernel is debugged by replay.

### 7a.7 Before a live update

`Update.Check` (§9.2) replays the last seconds of the flight recorder through the new
kernel in its sandboxed mode and compares the results with what the running kernel did.
A new kernel that behaves differently on real recent traffic is rejected before it is
committed.

## 8. Years of uptime

### 8.1 Why the kernel will not crash or hang

- **No panics:** proved (§7). There is no `panic!`, `unwrap` or unchecked index in the
  kernel; every error is a return value to the caller.
- **No hangs inside the kernel:** event-driven, no blocking, bounded calls (§4.4).
- **No leaks or fragmentation:** no heap. Kernel memory belongs to whoever donated it
  and comes back on revoke.
- **No wrap-around:** time is a 64-bit nanosecond counter (584 years); object generations,
  badges and ASIDs have generation counters, so reuse is safe forever.
- **A hardware watchdog** is fed by the kernel only while the scheduler makes progress on
  every core, so a hardware fault that freezes a core is caught.

### 8.2 Why the rest keeps running

- **Supervisor tree:** every cell has a supervisor with a restart budget (Portcullis's
  failure-budget supervisor, generalised). A crash is a fault message, then a restart.
- **State outside the process:** services keep durable state in Tessera and hand over
  live state on restart; clients reconnect by epoch.
- **Leaks are contained** by each cell's memory budget, and a leaking service can be
  restarted on a schedule without anyone noticing ("rejuvenation").
- **Everything updates live:** cells by restart with hand-over (atrium-liveupd already
  does this on FreeBSD), the kernel by §9.
- **Memory errors:** a corrected ECC error is logged; an uncorrectable one in a cell's
  memory faults that cell (the page is retired and the cell restarts); a failing core can
  be taken offline.

### 8.3 What can still force a reboot

1. An uncorrectable memory error in the kernel's own memory (kept small, so rare).
2. A firmware (UEFI) update, or CPU microcode that cannot be loaded late.
3. A hardware change the platform cannot hot-plug.
4. A kernel update that changes an object layout no migration can express (designed to be
   rare; §9.4).

For those, a reboot should cost seconds and lose nothing: Stoa already keeps sessions
across restarts, and boot is about 5 s today.

## 8a. Abnormal hardware: storms, faults and failing devices

Asked 2026-12-18: "hw interrupt storms etc - is the os able to handle abnormal stuff like
this". The rule: **every hardware event source is masked until handled, rate-limited and
charged to a cell; every hardware failure becomes a fault message; the kernel never
loops waiting on hardware.** (Solum's P0 stopped at exactly this kind of failure: about
500k vGIC maintenance interrupts a second starved the guest's disk.)

### 8a.1 Interrupt storms

- **Masked until acknowledged.** When an interrupt arrives, the kernel masks its source
  (the GIC or IOAPIC line, or the MSI-X vector's mask bit), sets the bit in the bound
  notification and returns. The source stays masked until the driver calls
  `IRQHandler.Ack`. A stuck line or a flooding device therefore delivers **at most one
  interrupt per acknowledgement**, and the driver's acknowledgements run on the driver's
  own budget. A storm costs its driver's CPU share, not the system's.
- **Rate meter in the kernel.** Each IRQ handler counts arrivals per period and how often
  the line re-asserts immediately after an `Ack`. Over a threshold, the kernel leaves the
  source masked and sends a **storm fault** to the device manager. The device manager
  resets the device and restarts its driver (§6.4); if it storms again, the driver runs in
  **polling mode at a low rate** and the person is told the device is misbehaving.
- **MSI without a mask bit** is disabled at the interrupt-remapping table instead, which
  also stops a device from forging interrupts it was not given.
- **Shared legacy lines** (INTx) are avoided; where unavoidable, a storm masks the line
  and every sharer falls back to slow polling until the culprit is reset.
- **Spurious interrupts** are counted and handled in constant time.
- **The kernel's own sources** (timer, IPIs) are generated only by the kernel and are
  bounded by construction.
- **Firmware events:** ACPI GPE storms, a frequent laptop bug, are ordinary interrupts to
  the platform cell, so the same masking and rate limits apply; the platform cell keeps
  a per-model list of GPEs to leave disabled. An AML method that loops forever exhausts the
  platform cell's budget and is killed by its supervisor, not the machine.

### 8a.2 Devices that misbehave or die

| failure | what happens |
|---|---|
| DMA outside its mappings | the IOMMU blocks it and records a fault; the kernel turns it into a fault message; the device is reset and its driver restarted. Repeated faults put the device's DMA domain into block-all |
| IOMMU fault queue flood | handled like an interrupt storm: masked, rate-limited, device isolated |
| device stops answering | the driver kit's per-request and per-transition watchdogs fire; function-level reset, then secondary bus reset, then power-cycling the slot (D3cold); if nothing works the device is marked failed and removed, and the system carries on |
| PCIe errors (AER) | correctable: counted; uncorrectable non-fatal: device reset; fatal: the port is contained (DPC) so the error cannot spread, then reset |
| surprise removal (a dock, a USB4 device) | reads return all ones; the driver kit checks every read for it, and the driver cell ends cleanly |
| a malicious external device | no DMA without an IOMMU domain, ATS off, interrupt remapping on, and new PCIe tunnels (Thunderbolt/USB4) authorised only by the device manager under Dispensator's rules, never while locked |

### 8a.3 CPU, memory and platform faults

| failure | what happens |
|---|---|
| corrected memory errors | counted per page; a page that keeps correcting is retired before it fails |
| uncorrected error in a cell's memory (arm64 synchronous external abort, x86 machine check) | the page is retired and the cell faults and restarts (§8.2). Copies between cells use machine-check-safe routines, so a bad page in one cell cannot take down the cell copying from it |
| uncorrected error in kernel memory | one of the few reboot cases (§8.3); kernel memory is small, so the odds are low, and Stoa restores the session |
| a core stops making progress | the progress watchdog (§8.1) sends it a non-maskable interrupt (SDEI on arm64, NMI on x86), records its state, takes it offline and moves its cells to other cores |
| thermal emergency | the thermal interrupt goes to the power cell, which throttles; hardware throttling (PROCHOT) as the backstop; at the critical temperature an orderly shutdown protects the hardware |
| unstable clock (a time source that jumps or stops) | detected against a second source; the kernel switches to the other |
| firmware stealing time (SMIs) | cannot be prevented; counted where the CPU reports it, and shown with power data |
| battery critical | the power cell saves the session and hibernates or shuts down |

### 8a.4 Storms from software

A cell signalling in a loop, flooding an endpoint or waking a device constantly is bounded
by its budget (§11), by back-pressure from the Reply objects it has to pay for (§5.5) and
by its activity leases (drivers spec §3). It slows itself down and nobody else.

### 8a.5 Proof and tests

- The interrupt entry path is part of the bounded-time proof (§7): masking, setting a bit
  and returning takes constant time, whatever the device does.
- **Fault injection** at every milestone from M4: interrupt storms (stuck level line,
  1M MSI/s), DMA outside mappings, a device that never completes, AER errors, surprise
  removal, and corrupted memory in a cell. QEMU covers most of these today; the rest go
  on Vaahana's request list.
- **Gate:** under a 1M interrupts-a-second storm on one device, budgeted cells keep their
  deadlines (audio has no underruns, frames are not missed), the storm is detected and the
  device reset within 100 ms, and nothing outside that device's driver restarts.

## 9. Live kernel update, designed in

### 9.1 Why whole-kernel replacement

Function-level live patching (kpatch, FreeBSD KLP, which Atrium already runs) is fragile:
it needs a consistency model for threads inside patched functions, cannot change data
layouts, and accumulates patches. This kernel can do better because of two properties
it has from the start:

- **No thread is ever inside the kernel between calls** (§4.4). At a call boundary the
  whole kernel state is the objects in memory plus a small per-core block.
- **No heap.** Every object lives at a known address in typed, versioned layout.

So an update replaces the **entire kernel image** and lets the new kernel adopt the old
one's objects.

### 9.2 Steps

1. **Deliver.** The new kernel arrives as a sealed object, signed with the hybrid boot key
   (classical plus ML-DSA, R13). The verifier cell checks it.
2. **Stage** (`Update.Stage`). The kernel loads the image into reserved memory. The new
   kernel's own `Check` entry, running in a sandboxed mode, reads the old kernel's state
   schema version and confirms it can adopt it.
3. **Quiesce** (`Update.Commit`). The kernel sends an IPI to every core; each finishes
   its current call (bounded time) and parks at the kernel boundary with interrupts masked.
   Devices are **not** stopped: DMA continues because IOMMU tables are ordinary objects
   that do not move; pending interrupts stay pending and are delivered after.
4. **Migrate.** The new kernel runs the migration for each object type whose layout
   changed (none, for most updates), switches the exception vectors and syscall entry,
   reloads per-core state, and releases the cores.
5. **Confirm.** The supervisor runs health checks. The old image stays staged until it
   passes.

Target pause: under 1 ms when no layout changes; bounded by the number of objects of a
changed type otherwise.

### 9.3 Rollback

Each migration comes as a pair (forward and back), both proved against the model to
preserve the abstract state. A failed health check runs the backward migration through
the same steps. A kernel that fails its own `Check` never commits.

### 9.4 Keeping updates migratable

- Every object layout has a version and reserved space, so most changes are additions.
- The user-visible ABI (traps, methods, capability semantics) is versioned and only
  extended; a new kernel must accept every old capability.
- A change that cannot be migrated is a charter-level decision and implies a reboot (§8.3).

### 9.5 The rest of the system

Cells update by restart with hand-over; the supervisor and vault, which hold the most
state, get explicit state-export methods. Firmware and microcode follow their own paths.

## 10. Boot

1. The UEFI loader (Atrium's P5B loader, measured into the TPM) loads the kernel and the
   initial cell images, all sealed and signed.
2. The kernel sets up the arch layer and IOMMU (all devices blocked), turns all free memory
   into untyped capabilities and creates the **root cell** (the supervisor) with them,
   the device capabilities and the Update capability.
3. The supervisor starts, in order: the verifier, the platform cell (ACPI or device tree),
   the device manager, storage drivers and the store (Tessera), the vault (Arca, unsealing
   its keys against the TPM measurements), the compositor and input, the network, and the
   POSIX/FreeBSD personality that runs Atrium's existing services.

## 11. Scheduling

- Fixed priorities plus budgets (SchedContexts): a thread runs only while its budget
  lasts in each period. The compositor and audio get guaranteed budgets; apps share
  the rest.
- Passive servers run on their callers' budgets (§5.1).
- Timing domains (persona, vault) get core sets and flush rules; the vault never shares
  an SMT core with anything.
- Performance and efficiency cores are a SchedContext property; Laminar's classes and
  Moderamen's game mode become budget policies in user space.
- Idle: the kernel parks idle cores in the deepest state the power cell allows.

## 11a. Power and low-power states

Asked 2026-12-18. This keeps the decisions of [power-and-sleep.md](power-and-sleep.md)
(accepted 2026-12-17: Moderamen owns power policy, fewer than 5 wakeups a second on an
idle desktop, deep idle states, S0ix/S3/PSCI with lock before sleep) and of
[atrium-power-posture.md](atrium-power-posture.md) and [energy-policy.md](energy-policy.md)
(one posture knob, a hard energy cap split by `water_fill`, "coordinated, not coupled").
What changes is where each piece lives.

### 11a.1 Mechanism in the kernel, policy in the power cell

The **power cell** is Moderamen plus Laminar's controller, running in user space. It
holds the Core and Platform capabilities. The kernel does only what must happen on the
idle path or at ring 0:

| in the kernel | in the power cell |
|---|---|
| pick an idle state when a core has nothing to run: the deepest state in the core's table whose exit latency fits both the next timer deadline and the tightest wait hint (§5.5); a bounded table lookup | the idle tables themselves, from ACPI `_LPI`/`_CST` or device-tree PSCI states via the platform cell |
| enter the state: PSCI `CPU_SUSPEND`, `WFI`/`WFE`; `MWAIT` with C-state hints | posture, energy cap, `water_fill` across CPU, GPU and display |
| write performance hints that need ring 0 (x86 HWP `IA32_HWP_REQUEST`); on arm64, CPPC or SCMI frequency control is a device the power cell drives itself | DVFS and core-parking decisions (Laminar's RLC loop) |
| read energy counters (x86 RAPL, arm64 Activity Monitors) | turning counters into per-cell energy and the "what is using power" view |
| take a core offline and back (PSCI `CPU_OFF`/`CPU_ON`, x86 INIT/SIPI) | which cores to park |
| the last steps of system sleep (§11a.4) | everything before and after them |

### 11a.2 Why this kernel idles well

- **Tickless, always.** There is no periodic tick. A core's timer is programmed for its
  next real deadline: a budget refill or a timeout a cell asked for.
- **No kernel housekeeping.** The kernel has no threads, no deferred work, no timers of
  its own. Every wakeup on the machine belongs to a cell and is counted against it, so
  "who is waking the CPU" has an exact answer, and the 5-wakeups-a-second budget is
  checkable per cell.
- **Timer slack.** Every timeout carries a slack window (the wait hint sets it); the
  kernel merges timers whose windows overlap into one wakeup.
- **Async first helps.** Nothing spins in the kernel, rings batch work into fewer
  doorbells, and long waits go straight to deep idle (§5.5).
- **Interrupt steering.** Device interrupts can be routed to one housekeeping core
  (`IRQHandler.SetAffinity`), so the others stay in their deepest state.
- **Budgets are an energy lever.** Atrium's energy cap already splits power across CPU,
  GPU and display with `water_fill`; on this kernel the CPU share becomes SchedContext
  budgets, so a capped background app *cannot* spend more than its share.
- **Polling is budgeted.** User-space polling of a ring (§5.6) is allowed only within a
  cell's budget and only under the performance posture or for deadline-critical classes
  (audio, games); the x86 `UMWAIT` maximum is set by the kernel. Otherwise cells wait.

### 11a.3 Devices

Device power (GPU GfxOff, display panel self-refresh and backlight, NVMe APST, PCIe
ASPM, USB autosuspend, Wi-Fi power save) is each driver cell's job, as in
power-and-sleep.md. Every class protocol gains `Suspend`, `Resume` and an idle hint, next
to the epoch rules of §6.4. On laptops these decide battery life far more than the
kernel does: a kernel can only let a machine sleep well, the drivers make it happen.

### 11a.4 System sleep

- **Primary: suspend-to-idle (S0ix / "modern standby", and arm64's equivalent).** Every
  core in its deepest idle state, every device in its lowest state, wake on any wake
  source. This needs no special kernel path: it is idle with devices off.
- **S3 / PSCI `SYSTEM_SUSPEND`** where the platform has it: the power cell runs the
  sequence (lock the screen and drop persona keys per power-and-sleep D2, suspend
  drivers, have the platform cell evaluate ACPI `_PTS`/`_S3`), then calls
  `Platform.Suspend`, and the kernel does the last steps: save per-core state, write back
  caches, enter the state. Resume runs the same in reverse.
- **The kernel's part is tiny** because nothing lives inside it between calls (§4.4):
  per-core registers, the interrupt controller, the IOMMU and the timer. A driver that
  fails to resume is restarted like any crashed driver (§6.4), rather than hanging the
  machine, which is the most common way sleep goes wrong on other systems.
- **Wake sources** are IRQHandlers marked with `SetWake` (lid, keyboard, RTC alarm,
  wake-on-LAN). A **dark wake** (fetch mail, then sleep) runs with a small budget and the
  screen off, so it cannot drain the battery.
- Hibernation (S4) is later; it writes state only to encrypted storage, with the
  persona keys handled as for sleep.

### 11a.5 Gates

Measured against FreeBSD on the same machine, as in §13:

| gate | target |
|---|---|
| wakeups on an idle, locked desktop | under 5 a second, every one attributed to a cell |
| idle package power | equal or lower |
| deepest idle-state residency on an idle desktop | equal or higher |
| suspend-to-idle drain | measured per hour; equal or lower |
| resume to unlocked screen | under 1 s after the firmware hands over |
| suspend/resume soak | 1000 cycles with no lost device and no restart needed beyond driver cells |

## 11b. No hypervisor underneath: the kernel hosts VMs itself

Asked 2026-12-18: "do we need a solum like thin hypervisor layer? ... some kind of unified
VM view outside it (perhaps even POSIX, if needed), but ... only if it helps and doesn't
hurt performance." Solum was dropped on 2026-12-01 for FreeBSD ([solum.md §0](solum.md)).

**Answer: no separate layer. This kernel already is the thin hypervisor Solum was
meant to be, and it should host VMs directly, so every workload is a cell.**

- **Solum's goals are already met here.** Solum was to own CPU, memory, the IOMMU and
  interrupts, keep drivers in crash-isolated domains, and guard passthrough, because the
  FreeBSD kernel could not. This kernel owns exactly those things (§2, §6) and nothing
  else, and it is the part we prove (§7). A layer beneath it would be a second small
  kernel doing the same job, with a second trusted base to verify.
- **A layer beneath costs performance.** Every native program would run under two-stage
  address translation (a TLB miss walks up to 24 page-table entries instead of 4, costing
  a few percent and more on memory-heavy work), interrupts would be routed twice, and
  two schedulers would disagree about time. None of it would buy isolation the kernel
  does not already give.
- **The reasons hypervisors guard other kernels do not apply.** Windows VBS/HVCI and
  Android's pKVM exist to protect a large, unverified kernel from itself. A 10–15k-line
  kernel with a proved core is what those systems are trying to approximate.

### 11b.1 VMs as cells: the unified view

The kernel gains the later **VCPU** object (§2.2) and uses the hardware virtualisation
extensions directly:

- **arm64:** the kernel runs at EL2 with VHE, so native cells run at EL0 under it with
  **no stage-2 translation and no cost**; only VM cells get stage-2 tables. **x86-64:**
  the kernel runs in VMX root (or SVM host) mode; native cells are ordinary ring 3.
- A **VM cell** is a cell whose threads are VCPUs. It has the same budgets (SchedContexts),
  the same activity leases, the same capabilities and the same fault-to-supervisor path
  as any other cell. Its devices are virtio queues served by ordinary driver cells, or a
  device passed through with its DMA domain (§6.3).
- The **unified view** is therefore the cell: a native Atrium service, a POSIX/FreeBSD
  program in the personality, a Linux or Windows VM (Peregrinus, Vaahana as a VMM in a
  cell), and a whole FreeBSD guest are all cells, listed, budgeted, leased and revoked the
  same way, in Curia and on the command line.

### 11b.2 A FreeBSD guest as the compatibility long tail

The POSIX/FreeBSD personality (M6) runs FreeBSD programs natively. For whatever it
does not cover yet (a driver we have not written, a kernel feature no one ported), an
unmodified FreeBSD kernel can run as a **VM cell** with virtio devices served by our
driver cells. That gives full FreeBSD compatibility from early on, at VM cost only for
the things that need it, and it shrinks as the personality grows. This is the opposite of
Solum: FreeBSD runs *inside* a cell, not Atrium on top of a layer.

### 11b.3 Hardware isolation we use instead of building

Where the platform offers it, the vault cell can run in a confidential-computing realm
(Arm CCA, AMD SEV-SNP, Intel TDX) so its keys are protected even from a compromised
kernel. That is the one property a layer below the kernel could add; the hardware
provides it without us writing that layer (kernel-design-2026 §3).

### 11b.4 Milestones

Native cells first: M1–M5 run at EL1 under Vaahana, whose arm64 EL2 support was still
missing on 2026-11-27. The kernel's arch layer is written so moving to EL2/VHE changes no
other code. VCPU objects and VM cells come after M7; the FreeBSD guest cell is the first
user.

## 12. Milestones

These replace K1–K7 of the investigation note, which assumed a framekernel. All under
Vaahana first (arm64 HVF on the Mac, `x86-sys` for amd64); IOMMU work on QEMU's SMMUv3 and
intel-iommu until Vaahana has them (its Solum gap list had SMMUv3 and virtual VT-d missing).

| step | what | exit gate |
|---|---|---|
| **M1 boot and IPC** | arm64 boot, untyped/retype, CNodes, address spaces, threads, endpoints, the fast path | two cells exchange a million calls; cycles measured for `Call`, `CallAsync`+`Wait` and a ring, same core and across cores, with idle states on and off |
| **M2 model and first proofs** | the executable model; Verus proofs for capabilities, derivation, retype, revoke; panic-freedom of the core | proofs pass in CI; model-based fuzzing finds no divergence in 24 h |
| **M3 scheduling and faults** | SchedContexts, budget lending, timeouts, fault messages, the supervisor restarting a crashing cell | a cell that crashes in a loop never disturbs a budgeted cell's deadlines |
| **M4 devices** | IRQ handlers, DMA domains, virtio-blk and virtio-net driver cells, restart by epoch | killing the block driver mid-write loses nothing |
| **M5 live update** | `Update` object, quiesce, migrate, rollback | the kernel is replaced 1000 times while a ring streams data, no loss, pause measured |
| **M6 personality** | the POSIX/FreeBSD personality running static, then dynamic FreeBSD binaries | `sh` and one Atrium Rust daemon run unmodified |
| **M7 Atrium on top** | jaild, portcullisd, Tessera, Arca, frescod | a jailed Atrium app draws a window |
| **M8 amd64 and hardware** | x86-64 port (FRED), NVMe, xHCI, the AMD GPU | the R9700 box boots it |

## 13. Performance: will it be comparable?

Asked 2026-12-18 after the decisions: "what about perf? will this be comparable to other
OSes?" Short answer: **comparable or better for what a desktop does most (compute,
graphics, audio, interaction), comparable for bulk I/O once the rings are in place, and
slower at first for workloads made of many small POSIX calls** (builds, `git`, shell
scripts), until the personality caches well.

### 13.1 The numbers that decide it

| operation | cost | source |
|---|---|---|
| seL4 IPC call + reply, same core, Armv8 A57 @1.9 GHz | 419 + 431 cycles ≈ 0.45 µs | sel4.systems/performance, sel4bench, 2026-12-17 |
| seL4 IPC call + reply, x86-64 Skylake @3.4 GHz, no Meltdown mitigation | 741 + 598 cycles ≈ 0.4 µs | same |
| seL4 notify to a higher-priority thread, Skylake / A57 | 754 / 1068 cycles | same |
| seL4 with budgets (MCS), A57 | 433 + 448 cycles: budgets cost almost nothing | same |
| Linux or FreeBSD null system call, recent CPU with mitigations | about 0.1–0.2 µs | widely measured (lmbench `lat_syscall`) |
| Linux or FreeBSD round trip between two processes (pipe, unix socket, futex wake) | several µs | widely measured (lmbench `lat_pipe`, `lat_unix`) |

So a microkernel call between two programs is **faster than any IPC a Unix kernel offers
between processes**, but **slower than a Unix system call that stays inside the kernel**.
Performance comes down to how many of those in-kernel calls become calls to another cell,
and how many we avoid altogether.

### 13.2 Where it is the same or better

- **Compute** (apps, games, compilers' inner loops): runs natively; the kernel is not
  involved. Desktop apps spend a few percent of their time in the kernel.
- **Graphics**: GPU submission is already a user-space ring to the hardware with a
  doorbell, as on FreeBSD today; the GPU's own work is unchanged.
- **Audio and frame pacing**: budgets give guarantees a general-purpose kernel does not,
  so latency under load should be better, not just comparable.
- **NVMe storage and networking at high rates**: user-space drivers on rings are what
  SPDK and DPDK use to beat in-kernel stacks; the same structure is the default here.
- **Reading files**: Tessera content is immutable, so a file's blocks can be mapped
  straight into the reader as sealed objects. A large read becomes memory loads with no
  call at all, which beats `read()`.

### 13.3 Where it will be slower, and the fix

| workload | why | fix |
|---|---|---|
| many small file operations (`stat`, `open`, small `read`): builds, `git`, package installs | each is a call to the store cell instead of a call into the kernel | the personality caches directory entries and metadata; immutable content makes the cache safe; batch over rings |
| `fork` + `exec` heavy scripts | copy-on-write fork is done by the personality, not the kernel | `posix_spawn` and `pdfork` paths optimised first (Atrium's own code already prefers them) |
| TCP throughput and latency | a new network stack takes years to tune | a ring-based stack from the start; measure against FreeBSD every milestone |
| many short calls between chatty services | each hop is ~0.4 µs plus work | co-locate pairs on one core, batch, or merge the services |
| switching between timing domains (persona, vault) | flushing micro-architectural state costs thousands of cycles | flush only at domain boundaries, never on ordinary calls (§4.3) |
| many cores | one kernel lock (MK-D7) | calls are short; measure at 8–16 cores; the fallback is per-core-group kernels |

Published results for older microkernel systems (SawMill's file-system split about 18%
slower, the OSKit network stack about 13%) came from wrapping monolithic code in servers;
they are what to avoid, not what to expect from a design built on rings.

### 13.4 Gates

Each milestone measures against FreeBSD on the same machine, at least 3 runs per arm
(AGENTS.md), and reports any arm more than 10% worse with its cause:

| gate | target |
|---|---|
| `Call` + reply, same core, arm64 | under 1000 cycles |
| ring doorbell to wake-up, same core / across cores | measured, idle states on and off (M1) |
| lmbench-style table (syscall, pipe, unix socket, page fault, fork/exec, mmap) through the personality | within 10%, or a written reason |
| Tessera sequential and random read, metadata walk | within 10% of the FreeBSD kmod |
| Fresco frame time, audio round-trip latency under load | equal or better |
| build of a large Rust crate (Fabrica), `git status` on a large tree | within 20% at M7, within 10% by M8 |
| iperf TCP and UDP | within 10% by M8 |

## 14. Decisions for Shankar

| # | decision | recommendation |
|---|---|---|
| **MK-D1** (accepted) | Event-driven kernel with one stack per core (no blocking inside the kernel) | **Yes**: it is what makes the proofs, the no-hang guarantee and §9 possible |
| **MK-D2** (accepted) | 8 async-first traps plus typed methods on capabilities (§3, §5.5): no blocking system calls; `Call` kept as the fused send-and-await fast path | **Yes** |
| **MK-D3** (accepted) | Passive servers on borrowed budgets (§5.1) | **Yes** |
| **MK-D4** (accepted) | Drivers as cells; only interrupt controller, timer, IOMMU and CPU power states in the kernel; AML outside (§6) | **Yes** |
| **MK-D5** (accepted) | Verification scope: Verus refinement of the core plus whole-kernel panic freedom now; arch layer tested; grow later (§7) | **Yes** |
| **MK-D6** (accepted) | Live update as whole-kernel replacement with proved migrations, not function patching (§9) | **Yes** |
| **MK-D7** (accepted) | One kernel lock on multicore in v1, measured before anything finer (§4.4) | **Yes** |
| **MK-D8** | The kernel's name | Shankar's choice |
| **MK-D9** | No hypervisor beneath the kernel; the kernel runs at EL2/VMX root and hosts VMs as cells, with a FreeBSD guest cell for the compatibility long tail (§11b) | **Yes** |
