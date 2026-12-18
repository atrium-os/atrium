# Critical review of the Atrium microkernel design

**Status: review, 2026-12-18**, asked by Shankar ("review the design with a critical eye
and provide feedback.. then we'll discuss further"). Reviewed:
[atrium-microkernel.md](../spec/atrium-microkernel.md),
[atrium-microkernel-drivers.md](../spec/atrium-microkernel-drivers.md),
[kernel-design-2026](2026-12-18-kernel-design-2026.md),
[secure-os-first-principles](2026-12-18-secure-os-first-principles.md).

The reviewer wrote the design, in about ninety minutes, answering one question at a time.
Nothing has been prototyped or measured. Read every number in the specs as borrowed or
intended, not observed. Nothing in the specs has been changed by this review.

## 1. Verdict

The direction holds: a small capability kernel, drivers and services outside it, FreeBSD
compatibility above it, FreeBSD shipping meanwhile. But the documents are **not yet a
spec to build from**. They have three kinds of problem:

1. **The trusted base is much larger than the specs say**, because the POSIX personality,
   the pager, the store, the network stack and the supervisor are where Atrium's code
   would really run, and they are barely designed (§2).
2. **Several mechanisms contradict each other or cannot work as written** (§3): reply
   objects, non-blocking `Send`, budgets for async requests, per-interrupt masking of MSI,
   the live-update replay check, the 32-byte capability.
3. **Many claims are stated as facts that are goals, or are stronger than anyone has
   achieved** (§4): proved worst-case time, "cannot crash", under 2% recorder overhead,
   within 10% of FreeBSD, exact replay of drivers.

There is also a planning problem (§5): the kernel grew with every question, no effort
estimate survives the move to a microkernel, and the cheapest high-value work (doing the
"left column" on FreeBSD) was never decided.

## 2. The biggest gaps

### G1. The real trusted base is the personality, not 15k lines

Atrium is about 350 crates written against FreeBSD. On this kernel they all run on the
POSIX/FreeBSD personality. As the spec reads ("the personality that runs Atrium's
existing services"), that is **one shared server holding every POSIX process's state**:
file tables, process trees, signals, sockets, jails. That is a monolithic kernel in user
space, new, unproved, and written by us.

- A jail escape on FreeBSD becomes a personality bug here. The logic-bug class (30% of
  FreeBSD's advisories, most jail escapes), which was the main argument for a new kernel,
  **moves into the personality rather than disappearing**.
- If it crashes, every POSIX program dies. That is a reboot in all but name, so the
  uptime claims (§8 of the spec) do not hold for anything running on it.
- Every "system call" is at least one IPC, often three (app → personality → store →
  driver), which makes the performance gates unreachable (C5 below).

**Fix to discuss:** make the personality a **library inside each cell** (a library OS, the
gVisor and Starnix approach, per jail). FreeBSD 15's `libsys.so.7` is the seam: ship our
own `libsys`, and a FreeBSD "system call" becomes a function call into in-process code
that holds only that cell's capabilities. A bug or crash stays in the cell, and a null
system call gets *faster* than FreeBSD's, not slower. Static binaries that trap directly
fall back to trap reflection. The cost is that everything shared between cells (process
ids across a jail, unix sockets, signals, the file namespace) must go through small
capability services, and that design does not exist yet.

### G2. There is no memory-management design

The spec has frames, address spaces and "you can only spend memory you hold". It has
nothing on: demand paging, the page cache, copy-on-write, swap and zram (which Atrium
already tunes), overcommit, memory pressure, or who the pager is. Consequences:

- A page fault handled by a pager cell costs a fault message plus a map call, several
  times a FreeBSD minor fault. Fault-heavy work (process start, `fork`, `mmap`, large
  allocations, JITs) is probably the largest performance risk, and the performance
  section does not mention it.
- "Mapped sealed file blocks beat `read()`" depends on this missing design.
- **Sharing versus revocation is unsolved.** A sealed object shared by ten cells is made
  from someone's untyped memory. If that holder revokes, all ten lose their mappings and
  fault. Who owns shared, deduplicated memory, and how it is accounted, needs an answer
  before "complete revocation" and "dedup by handing out the same sealed object" can both
  be true.
- A desktop with a browser needs overcommit. "No overcommit" budgets will either waste
  memory or need a balloon-style protocol between the pager and every cell.

### G3. Hardware reality, including the reasons Solum was dropped

- The design requires an IOMMU for every device and, with §11b, EL2 on arm64. Solum was
  dropped on 2026-12-01 partly because consumer arm64 machines with EL2, UEFI, GICv3 and
  SMMUv3 barely exist. The spec never answers that. It needs a stated hardware target
  (probably: x86-64 desktops and laptops with VT-d or AMD-Vi first; arm64 only in VMs).
- For years, most real hardware would be reachable only through the "FreeBSD guest for
  the long tail" (§11b). In practice that is a microkernel hosting FreeBSD in a VM, which
  is Solum's architecture again. That may be the right plan, but it should be said
  plainly and weighed against why Solum was dropped.
- **Drivers and the network stack should be ported, not written.** FreeBSD's TCP/IP
  stack and drivers are BSD-licensed. Running them inside cells (a rump-kernel style
  shim) contradicts the "no kernel KPI" decision (K-D2), but it is the only credible way
  to get a tuned TCP stack and hardware breadth with this team. "A new network stack,
  measured against FreeBSD" is a multi-year project on its own.

### G4. Who restarts the things that restart everything

The supervisor (root cell), verifier, device manager, pager and store are single points
of failure. The spec says "everything above the kernel is restartable" but not how a
stateful server comes back: the store with open files, the network stack with live TCP
connections, the supervisor that holds every capability. MINIX 3 spent a decade on this
and never recovered stateful file servers well. The system's uptime is set by these
services, not by the kernel, so "years of uptime" is a claim about code that has no
design yet.

## 3. Things that contradict or do not work as written

| # | problem | where | what to do |
|---|---|---|---|
| **X1** | **Reply objects are defined two ways.** "Made by `Call`" in §2.2; "made from the caller's own memory, bound to a notification, is the future" in §5.5. Neither says how the server gets the right to reply, and "made by Call" allocates in a kernel with no heap. In seL4 MCS the *server* supplies the reply object | §2.2, §5.1, §5.5 | pick one model and specify the transfer |
| **X2** | **`Send` "never blocks, returns `Full`" has no queue to be full.** Endpoints are rendezvous points with no buffer, and the kernel has no heap to buffer in | §3.1, §5.5 | either `Send` succeeds only if a receiver is waiting, or endpoints get a buffer donated by the receiver |
| **X3** | **Budgets for async requests are hand-waved.** "A `CallAsync` request carries a budget reference and the server runs that request on it": one server thread cannot run on many clients' budgets at once, and no object or rule is defined | §5.5 | design it, or give async servers their own budget and accept the accounting loss |
| **X4** | **Passive servers have known failure modes the spec denies.** A client's budget can run out, or be revoked, in the middle of a call, leaving the server stuck holding its internal state while every other client waits. And "priority inversion cannot happen" is wrong: a single-threaded server busy with a low-priority client blocks a high-priority one | §5.1, §5.7 | timeout-fault handlers and a priority-ceiling rule, as seL4 MCS needs |
| **X5** | **Masking every interrupt until `Ack` is not cheap for MSI.** Masking an MSI-X vector means the kernel writing the device's own registers; masking at the remapping table or GIC LPI table is slow | §8a.1 | for MSI: coalesce in the notification bit, count the rate, mask only when a storm is detected. A storm then costs some CPU until the meter trips; say so |
| **X6** | **The live-update replay check rejects the fixes that matter.** A new kernel that fixes a behavioural bug will, by definition, behave differently on recent traffic. Also "the new kernel's `Check` runs in a sandboxed mode" is never defined | §7a.7, §9.2 | allow declared divergences, which weakens the check; define the sandbox |
| **X7** | **The capability does not fit in 32 bytes.** The listed fields take 23 bytes, leaving 9 for derivation links that need at least two pointers | §2.1 | 48 or 64 bytes |
| **X8** | **A 64-bit badge cannot hold person, persona, app, publisher and instance.** It is an index into a supervisor table, so servers still do a lookup against a trusted registry, as frescod does today | §2.1, §5.1 | say so; design the registry |
| **X9** | **No path for JIT code.** Code runs only from sealed objects via the verifier (R10), but Navigator's live code, WebAssembly and Vaahana's x86 translation inside Peregrinus all generate code at run time | §2.2, charter R10 | a JIT right for named cells, with its own rules |
| **X10** | **Record and replay of a cell does not cover rings.** Ring memory is changed by the other side without the kernel seeing it, and all bulk I/O uses rings, so a driver cell's run is mostly not reproducible. The spec only admits the cell's own threads as a gap | §7a.4 | claim kernel replay only; cell replay needs ring logging, at a cost |
| **X11** | **Internal inconsistencies.** §1 says "a dozen object types" and "about 45 methods" (there are 16 and about 50); §4.1 says the kernel runs at EL1, §11b says EL2; the charter says "about 16 system calls" and the spec has 8 traps plus about 50 methods, which is 58 operations whatever we call them | several | clean up; restate R2 honestly |
| **X12** | **Leases repeat Android's wakelock problem.** Nothing limits who may hold a 1 ms realtime lease, or for how long, so one app can keep the GPU or radio awake forever | drivers §3 | lease classes granted by manifest, time-limited, with a budget |
| **X13** | **POSIX compatibility gaps in sync.** FreeBSD's `_umtx_op` has priority-inheritance and robust mutexes; dropping them breaks programs that use `PTHREAD_PRIO_INHERIT`. Hashing every lock in a program onto a few 64-bit notifications causes spurious wake storms in lock-heavy programs | §5.7 | decide: implement in the personality, or document the break |

## 4. Claims that are stronger than the evidence

| # | claim | reality |
|---|---|---|
| **C1** | "Every call has a **proved** worst-case time" (R7, §4.4, §7.1) | No sound static timing analysis exists for modern out-of-order arm64 or x86 cores. seL4's timing analysis was done for older, much simpler ARM cores. What is achievable: a proved bound on loop iterations and preemption-point spacing, plus measurement |
| **C2** | The kernel "cannot leak, cannot hang, and is proved panic-free" (§1, §8.1), stated as fact | These are proof goals. The published comparison is Atmosphere (SOSP 2025): a Verus-verified Rust microkernel, 6k lines of code, 3.3 lines of proof per line, under 2.5 person-years. Our kernel has roughly three to five times the features, so expect 50k–100k lines of proof. The unverified part (assembly, MMU, TLB, IOMMU programming, weak memory) is where the remaining bugs in such kernels live |
| **C3** | "About 10–15k lines" | That estimate predates: budgets, the idle governor and timer slack, the flight recorder, the interrupt rate meter, live update with migrations, machine-check and core-offline handling, Core and Platform objects, the hypervisor mode with stage-2 and virtual interrupts. A realistic figure is 25–40k lines. Every addition was reasonable alone; together they are kernel creep in one afternoon |
| **C4** | Timing domains and flushing "defend" against transient-execution attacks (R8, §4.3) | Time protection is still research; CPUs do not offer a way to flush all shared state (arm64 has no architectural instruction to flush the L1 data cache); no proof exists. Treat it as mitigation, and expect a visible cost every time a persona's thread switches with another's |
| **C5** | "Within 10% of FreeBSD" on an lmbench-style table through the personality (§13.4) | With a server personality, a null system call is an IPC: at least four times slower by construction, and file operations take two or three hops. The seL4 figures quoted are for 2015 CPUs, without the kernel-unmapped address-space switch this design adds on every entry, and without Meltdown mitigation. Only the library personality (G1) makes these gates reachable; page faults (G2) stay slow either way |
| **C6** | Flight recorder "always on, under 2% overhead" (§7a.1) | Logging on an IPC path of about 400 cycles costs several percent of that path, more with cache effects. It also records who talks to whom, which is sensitive metadata. Likely needs to stay off the fast path or be sampled |
| **C7** | The checking build "runs the model's invariants after every call" (§7a.2) | Whole-state checks cost time proportional to the number of objects on every call. Usable only on tiny systems unless made incremental |
| **C8** | Live update "under 1 ms", "rollback proved forward and back" (§9) | Cores in deep idle take longer than that to reach the rendezvous. Rolling back is only possible immediately: once the new kernel has created objects with no old representation, the backward migration does not exist. Each release needs new migration proofs |
| **C9** | Driver restart "is not a system crash" (§6.4) | True for the kernel, but visible to the person: a GPU driver restart kills every Vulkan app and game (only Fresco clients replay); a USB controller restart re-enumerates devices and unmounts sticks |
| **C10** | Energy attribution gives "exact answers" (drivers §10) | Proportional attribution from state tables is an estimate. Vendor latency and power figures (NVMe, ASPM) are often wrong, and per-model calibration is continuing work for one person |
| **C11** | "No root" (first-principles §2.1) | The root cell holds every capability at boot. It is root; it is just small and has no ambient interface. Capabilities also do not remove confused-deputy bugs inside services such as the supervisor |

## 5. Process and planning

- **Decisions were accepted faster than they could be examined.** MK-D1 to MK-D7 were
  accepted within minutes of a design with no prototype. They should be treated as
  provisional until M1 has numbers; X1–X4 show that MK-D2 and MK-D3 in particular rest on
  mechanisms that are not yet defined.
- **There is no effort estimate for this design.** The "3–5 years" in the investigation
  note was for a framekernel with in-kernel services. A microkernel also needs a pager,
  store, network stack, device manager, supervisor, personality, driver kit and every
  driver in user space, plus proofs. Fuchsia took a large Google team more than five
  years to ship on one simple device; Redox is ten years in. For one person with AI
  help, parity with today's Atrium on one laptop is more likely **five to eight years**
  than three to five, unless G3's "port, don't write" route is taken.
- **Opportunity cost.** Atrium on FreeBSD is close to feature-complete. The first-
  principles note listed things worth doing on FreeBSD now (caller identity stamped in
  Aqueduct, versioned saves on Tessera, destination capabilities for networked apps).
  That decision (F-D2) was never answered, and it is the best value for the least work.
- **What does hold up.** Verus proofs are machine-checked, so AI-written proofs are
  unusually trustworthy: a proof that passes is right, and human review can focus on the
  model. The event-driven kernel, no kernel heap, drivers and parsers outside, sealed
  objects, and "FreeBSD keeps shipping" all survive this review.

## 6. Suggested order for the discussion

1. **G1**: personality as a per-cell library (own `libsys`) or a shared server?
2. **G3**: hardware target, and porting FreeBSD's network stack and drivers into cells
   versus writing them (reopens K-D2).
3. **G2**: who designs the pager and shared-memory ownership, before M1 or after?
4. **Scope of the kernel** (C3): what leaves v1. Candidates: hypervisor mode, live update
   mechanism (keep only the layout rules that make it possible later), flight recorder on
   the fast path, timing domains.
5. **X1–X4**: the IPC model needs one more careful pass before any code; it may be
   simpler to adopt seL4 MCS's semantics exactly and add only sealed objects.
6. **F-D2**: start the FreeBSD-side improvements regardless.
7. Treat MK-D1 to MK-D7 as provisional until M1 measures them.

## 7. Resolution (2026-12-18)

Shankar asked for the design to be reworked to fix these findings. The fixes are in
revision 2 of [atrium-microkernel.md](../spec/atrium-microkernel.md) (its §19 maps every
finding to a section), the new
[atrium-microkernel-system.md](../spec/atrium-microkernel-system.md) (G1 to G4), and the
revised [atrium-microkernel-drivers.md](../spec/atrium-microkernel-drivers.md) (X5, X12,
C9, C10).

What the rework did not make go away:

- Nothing is measured. Page-fault cost through a user-space pager is now the named main
  risk, checked at M3.
- The memory manager and root task join the kernel as code whose failure or update means
  a reboot. "Years of uptime" is restated as a goal that needs live hand-over of the
  memory manager, which is not designed yet.
- The review proposed running FreeBSD's network stack and drivers in cells through a
  shim. Shankar chose native Rust ports of both instead (system spec §7–8): safer and
  cleaner, and about a year more work.
- Effort is five to seven years to real hardware, and F-D2 (whether the FreeBSD-side
  improvements should come first) is now milestone M0 rather than an open question, which
  still needs Shankar's agreement.

## Sources

- Atmosphere: [SOSP 2025 paper](https://mars-research.github.io/doc/2025-sosp-atmo.pdf),
  [project page](https://mars-research.github.io/projects/atmo).
- seL4 IPC figures: sel4.systems/performance (sel4bench, page dated 2026-12-17, read through the
  browser; the host is blocked from the cloud container).
- Solum's reasons: [solum.md §0](../spec/solum.md).
