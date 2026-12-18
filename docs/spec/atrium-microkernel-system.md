# The system above the Atrium microkernel

**Status: draft spec, 2026-12-18.** Nothing is built. Written as part of the rework Shankar
asked for after the [critical review](../reviews/2026-12-18-microkernel-design-review.md).
It answers the review's four largest gaps: what is really trusted (G1), memory (G2), where
the network stack and drivers come from (G3), and what restarting a service costs (G4).

**Companions:** [atrium-microkernel.md](atrium-microkernel.md) (the kernel, revision 2;
"kernel §n" below), [atrium-microkernel-drivers.md](atrium-microkernel-drivers.md)
(drivers and power).

**How to read the claims.** Nothing here is measured. Line counts are estimates. "Target"
means a number to check at a milestone. Where a statement about another system comes from
memory and was not rechecked today, it says so.

## 1. Short answer

- **The kernel is small, but the trusted base is not just the kernel.** Three things can
  take the whole machine down or break every boundary: the kernel, the **root task** and
  the **memory manager**. §10 lists what each security property really depends on.
- **Memory has an owner.** The memory manager holds almost all memory, is every cell's
  pager, enforces limits, overcommits with compression and swap behind it, and is the
  only party that can take a shared page away (§4).
- **FreeBSD compatibility is a library inside each cell**, not a shared server. We ship
  our own `libsys.so.7`; a bug in it can only hurt the cell it runs in. A small
  **per-jail server** holds what processes of one jail share (§5).
- **The network stack is FreeBSD's own code run in a cell (§7); drivers are native Rust
  ports of FreeBSD's drivers (§8).** Writing a TCP/IP stack, pf and a driver for every
  device from nothing was the largest hidden cost in revision 1.
- **Every service states what its restart costs the person** (§9). Some restarts are
  invisible; some lose connections or restart an app; three failures still mean a reboot.

## 2. Cells

A **cell** is an address space or a group of them, its threads, and the capabilities it
was given. Nothing else. A jail becomes a cell with one sub-cell per process.

| cell | job | restartable? | language |
|---|---|---|---|
| **root task** | receives all memory and control capabilities at boot; starts the memory manager and the supervisor; gives each its share; then waits. It is the **root of authority**: everything derives from what it handed out | no (§9) | Rust, no runtime, 2–3k lines |
| **memory manager** | pager and owner of all data memory (§4) | no (§9) | Rust, no runtime |
| **supervisor** | starts, stops and restarts cells; reads manifests; mints capabilities; publishes the principal table (§3). The roles of `jaild` and `portcullisd` today | yes | Rust |
| **verifier** | holds the `ExecGrant`; checks a sealed object's hash against a signed manifest before code is mapped executable | yes (stateless) | Rust |
| **store** | Tessera: blocks, content-addressed objects, names, encryption (§6) | yes | Tessera core + Rust |
| **network** | FreeBSD's TCP/IP stack and pf (§7) | yes | FreeBSD C on a compatibility layer |
| **device manager** | bus enumeration, hands devices to driver cells, receives storm and IOMMU faults | yes | Rust |
| **platform** | ACPI and AML, or the device tree; clocks, regulators | yes | ACPICA + Rust |
| **power** | Moderamen and Laminar's controller; holds `Core` and `Platform` capabilities | yes | Rust |
| **driver cells** | one device or controller each (drivers spec) | yes | Rust, ported from FreeBSD's drivers (§8) |
| **jail server** | one per jail: process tree, signals between processes, ptys, local sockets (§5.3) | with its jail | Rust |
| **services** | Arca, frescod, Lyra, Scrinium, Stoa and the rest, as today | yes | Rust |
| **apps** | as today | yes | anything |

**About "no root".** Earlier notes said this design has no root. What it has not got is an
ambient super-user that any process can become, or a global namespace. It does have a root
of authority: the root task, then the supervisor that distributes capabilities. A bug in
either is as serious as a kernel bug. The first-principles note is amended to say so.

## 3. The principal table

A capability's badge is an opaque 64-bit number (kernel §3.1). The supervisor allocates
badges from a counter and never reuses one. It publishes the **principal table**: a
read-only memory object mapped into every server, mapping badge to (person, persona, app,
publisher, instance, state). A server that receives a message looks the badge up: one
read of mapped memory, no call.

- The table is replaced by publishing a new sealed snapshot and swapping one pointer, so
  readers never see a half-written entry.
- No signature is needed on one machine: a server trusts the table because the capability
  to it came from the supervisor.
- When a cell ends, its entry is marked dead before its capabilities are revoked, so a
  server never serves a badge whose owner is gone.

## 4. Memory

### 4.1 The memory manager's role

The root task gives the memory manager nearly all untyped memory. From then on:

- **It is the pager of every cell.** A cell's page faults arrive at the memory manager as
  messages (kernel §4.3).
- **It owns every data frame.** Ordinary cells hold no untyped memory for data and, for
  ordinary memory, no frame capabilities either: the memory manager maps pages into the
  cell's address space on the cell's behalf. A cell holds capabilities to **memory
  objects**, which are the memory manager's own objects reached by `Call`.
- **Each cell gets a small fixed allowance** of untyped memory for its own kernel objects
  (threads, page tables, reply objects), set by its manifest.
- **Its own memory is never overcommitted or paged**, and its bookkeeping is sized from
  the amount of RAM at boot.

Estimated size: 10–15k lines of Rust. It parses nothing from outside the machine. It is
not in the first round of proofs; its interface is small enough to model and fuzz the way
the kernel's is.

### 4.2 Kinds of memory

| kind | backed by | notes |
|---|---|---|
| anonymous | zero pages, then compression, then swap | heap, stacks |
| file, read-only | sealed blocks from the store | shared by everyone who maps the same content; can always be dropped and fetched again |
| file, private writable | a copy made on first write | becomes a new sealed object when saved |
| shared | frames named by both parties | rings (kernel §6.4), shared buffers; always explicit |
| device | device frames from the device manager | not the memory manager's; never paged |

### 4.3 Making faults cheap

A fault costs about two IPCs plus the work, several times a FreeBSD minor fault
(kernel §16.2). The design avoids taking them one page at a time:

- **Program images are mapped before the first instruction runs**, with large pages where
  the sealed object allows.
- **Fault-around:** one fault maps a run of neighbouring pages (16 to 64, tuned by
  measurement) with one `MapBatch`.
- **Explicit growth:** the allocator in the runtime library asks for memory with a call
  and gets it back already mapped, instead of touching fresh pages one by one.
- **Stacks** are mapped in full up to a modest size, and grow by fault-around after that.

Whether this is enough is the main performance question of the whole design, measured at
M3 before anything is built on top.

### 4.4 Limits, overcommit and pressure

Budgets in revision 1 implied a fixed share of RAM per cell, which no desktop can afford.
Instead:

- Each cell has a **reservation** (guaranteed, small) and a **limit** (the most it may
  use), from its manifest and its persona's share. The sum of limits may exceed RAM.
- When memory runs short the memory manager, in order: drops clean file pages; asks cells
  to shrink (a **pressure level** on a shared read-only page plus a notification, which
  caches and runtimes act on); compresses anonymous pages of background cells; writes
  compressed pages to swap.
- **Swap is encrypted** with a key that exists only while that persona is unlocked, so the
  at-rest rule holds for paged-out data.
- **Ending a cell for lack of memory is the supervisor's decision**, by a stated policy
  (background before foreground, largest over its reservation first), never a side effect
  inside the memory manager. The person is told which app was closed and why.
- A cell over its limit gets an allocation failure, not a kill.

### 4.5 Sharing and revocation

The review's sharpest problem: if cell A shares a page with B and then A exits or revokes,
B loses memory it is using. Three rules close it.

1. **Every sharer's right comes from the master.** The memory manager (or the store, for
   file content) holds the master capability and mints one for each sharer. No sharer is
   another's ancestor, so one leaving does not affect the others (kernel §3.4).
2. **A page is charged to whoever created it while they hold it.** When the creator goes,
   the charge moves to the remaining holders, split evenly. Store content is charged to
   the store's cache, which the memory manager can always shrink.
3. **Revocation by substitution.** When the memory manager must take a shared page from a
   holder (the peer died and the holder did not let go within a bounded time, or policy
   demands it), it does not leave a hole: it maps a zero page in its place and signals the
   holder. A server therefore never takes a fault because a client vanished. Ring code
   already treats everything read from shared memory as hostile, so zeros are just one
   more invalid input.

Real frame capabilities leave the memory manager only where the kernel needs one: ring
memory handed to two cells, and frames a driver maps into a `DMADomain`. Those frames are
pinned (never paged or substituted) while mapped for DMA, and counted against the
driver's limit.

### 4.6 Generated code and built code

The charter said code runs only from sealed, verified objects. Two real needs break that
rule, and each is now a named, narrow exception (kernel §3.5):

| grant | who | rule |
|---|---|---|
| `jit` | Navigator's live-code engine; Peregrinus with Vaahana's translator | the cell gets an `ExecGrant` for its own address space. A frame is writable or executable, never both, anywhere. Each flip is a call and a TLB flush, so engines batch them |
| `build` | development cells (Artifex, Opifex rebuilding from source, a terminal persona doing development) | a file the cell wrote can be sealed and mapped executable **inside that cell only**. It is not verified, has no publisher, and cannot be run elsewhere until it is signed into a bundle |

Cells with either grant are jailed, hold no secrets and have only the network they were
given. Everything else still runs only verified code.

### 4.7 `fork`

`fork` is implemented by the memory manager marking the parent's writable pages read-only,
sharing them, and copying on the first write from either side. It works and it is slow:
every page written afterwards is a fault. `posix_spawn` builds the child directly and
avoids this; `vfork` is implemented as a spawn that suspends the parent. Atrium's own code
is checked for `fork` use at M6 and moved to spawn where it matters.

## 5. FreeBSD compatibility: a library in every cell

### 5.1 Mechanism

Since FreeBSD 15 the system-call stubs live in their own library, `libsys.so.7`, and
`libc.so.7` calls through it. (Known from before; the exact symbol surface is confirmed in
the census, §5.6.) So:

- **We ship our own `libsys.so.7`** with the same symbols. Each one either does the work
  inside the process or talks to another cell. FreeBSD's `libc.so.7` and every dynamically
  linked FreeBSD program above it run unmodified.
- **The dynamic linker is rebuilt** against it (it is BSD-licensed and carries its own
  system-call stubs).
- **Programs that issue system calls directly** (static binaries, runtimes such as Go's)
  hit the trap-page rule: the trap is not from the registered page, so the kernel turns it
  into a fault message, a handler thread of the library in the same cell performs the
  call, and the program resumes. Correct, and about two IPCs slower per call. Programs we
  care about are relinked instead.

**What this buys.** The library holds only its own cell's capabilities. A memory bug or a
logic bug in the emulation of `ioctl` or `sysctl` gives an attacker nothing the cell did
not already have. Revision 1's shared personality server would have been a second kernel:
every process's descriptors and every path lookup in one address space.

### 5.2 What the library does itself

| FreeBSD concept | in the library |
|---|---|
| file descriptors | a table from number to (capability, offset, flags). `dup`, `close`, `fcntl` are local |
| paths | resolved against the directory capabilities the cell was granted (its bundle root, its overlay, granted folders). There is no global namespace to escape to; `..` above a granted root stops |
| time | read from a shared page, no call |
| threads | `thr_new` makes a Thread from the cell's allowance |
| memory | `mmap`, `munmap`, `mprotect` keep the region list and call the memory manager |
| locks | `_umtx_op` on `atrium-sync` (§5.5) |
| `kqueue`, `poll`, `select` | wait on notifications bound to rings and timers |
| signals to itself, masks, handlers | local (§5.4) |
| Capsicum | capability mode means "path lookup is off"; rights are narrowed copies of the underlying capabilities. A natural fit |
| `sysctl` | a read-only snapshot of the names programs actually read |
| `/dev/null`, `zero`, `random`, `fd`, `tty` | library objects |

### 5.3 What needs another cell

| need | goes to |
|---|---|
| file contents and metadata | the store (§6); warm reads come from mapped sealed blocks |
| sockets | the network cell (§7) |
| process ids, parent and child, `wait`, exit status, process groups, sessions | the **jail server** |
| signals between processes, `kill` | the jail server, which holds each process's signal notification |
| ptys, local (Unix-domain) sockets and passing descriptors over them, named shared memory | the jail server. Passing a descriptor is passing a capability |
| starting a process | the jail server asks the supervisor's spawn service; the verifier checks the image |

The **jail server** is one small cell per jail (estimate 10–15k lines). If it is
compromised or crashes, that jail is affected and no other. It is the only personality
state shared between processes.

### 5.4 Signals

The sender (jail server, a timer, the library itself) sets a bit on the target process's
signal notification. A signal thread in the target's library wakes, suspends the chosen
thread (it holds capabilities to its own threads), rewrites its registers to enter the
handler, and resumes it. `SIGKILL` and `SIGSTOP` are done by the jail server directly.
Slower than FreeBSD's delivery, and rare enough not to matter outside of benchmarks that
measure exactly this.

### 5.5 `_umtx_op`

- **Inside one process:** wait and wake map onto per-thread parking (kernel §6.7).
- **Shared between processes** (a lock in shared memory): the wait queue is kept by the
  jail server, keyed by (memory object, offset). A slow path by nature.
- **Priority inheritance:** the library raises the owner's priority with
  `Thread.SetPriority`, which works up to the cell's ceiling. Across processes the jail
  server does it. Inheritance above the cell's ceiling is not available, by design.
- **Robust mutexes:** on thread exit the library walks the robust list. When a process
  dies the jail server walks it, reading the list through the memory manager before the
  address space is torn down.

### 5.6 Scope

- **First target:** the 145 system calls of today's sysfil base profile, then the 188 in
  the union of all profiles. The census (run the existing VM gates with sysfil in log
  mode and record calls, `ioctl`s and `sysctl`s actually used) is still the first task and
  is useful to sysfil either way.
- **Not provided:** kernel modules, `mount` from inside a jail, `jail_set` from apps
  (only the supervisor makes jails, as only `jaild` does today), procfs, arbitrary
  `/dev` nodes, the Linux ABI. `ptrace` is limited to a debugger cell that was given the
  debug right on the target.
- **Atrium's own daemons run this way first.** About 355 crates target FreeBSD today.
  At M6 and M7 they run as FreeBSD programs on the library, unchanged. A native Rust
  runtime with no FreeBSD layer is written only for the root task, memory manager,
  supervisor, verifier and Rust drivers. Moving services to it is later, case by case.

## 6. Storage

- **The store is Tessera in a cell.** The Tessera core already builds and is tested on the
  host outside any kernel (`scripts/core-host-tests.sh`); the VFS glue is what gets
  replaced. On-disk decoders move to Rust as already decided (D3 of the 2026-11-07
  review). Below it is a block driver cell reached over a ring; the block driver sees
  only ciphertext.
- **Reads:** file content is sealed blocks. The store hands the client a mapping, and a
  warm read is a copy from mapped memory with no call. Warm directory lookups use sealed
  per-directory snapshots the same way. Both are targets, gated in kernel §16.3.
- **Writes** go to private pages and become new sealed objects at commit.
- **Handles are stateless:** an open file is (object id, generation, rights) in a
  capability's badge and the client's own table, in the manner of NFS file handles. The
  store keeps nothing per open file that cannot be rebuilt.
- **Restart:** clients see a new epoch and resend requests that were not acknowledged.
  Requests are idempotent (they name offsets and versions). A commit that was
  acknowledged is durable; one that was not is retried. Target: the pause is under one
  second and no application sees an error.
- **Trust, stated plainly:** the store holds the keys of every unlocked persona, so it is
  trusted for the confidentiality and integrity of their files. One store per persona
  over a shared block allocator would narrow that; it is the recommended second step
  once a single store works, not part of v1.

## 7. Network

**FreeBSD's TCP/IP stack and pf run in a network cell.** FreeBSD's stack has been run in
user space before (libuinet, and F-Stack on DPDK; known from before, not rechecked today),
so this is porting, not research. Atrium keeps the stack it already tunes and the pf rules
`portcullisd` already writes.

- **VNET stays.** Each jail has its own network stack instance as today, all inside the
  one network cell in v1.
- **Sockets** are rings between the library and the network cell, with socket buffers in
  shared memory. Readiness for `kqueue` arrives as notifications.
- **NIC drivers** are separate cells; packets cross on rings. Aura (Wi-Fi) keeps net80211
  with the stack and its driver in a driver cell.
- **A compatibility layer, for the stack only,** supplies what the stack expects from a kernel: `malloc` and UMA zones,
  mbufs, mutexes and read-write locks (on `atrium-sync`), callouts, taskqueues, epoch
  sections, kernel threads, `ifnet` glue and `sysctl`. Estimate 15–25k lines. Tracking
  upstream is a rebase of the stack plus fixes to that layer.
- **Restart:** TCP connections are lost; applications see a reset, as if the network had
  dropped. Listening and UDP sockets are re-created by each library from its own record,
  so servers do not need to restart. No attempt is made to carry TCP state across.
- **Trust, stated plainly:** this is several hundred thousand lines of C, where much of
  FreeBSD's memory-safety history lies. In a cell, a compromise yields a network
  position across all jails (it can read and alter whatever TLS does not protect) and
  nothing else: no files, no keys, no other cell's memory. One instance per persona is the
  later narrowing step.

## 8. Drivers: native ports of FreeBSD's drivers

**Changed 2026-12-18 at Shankar's request:** drivers are not run through a BSD shim. Each
driver we need is **ported to a native Atrium driver in Rust on the driver kit**, with
FreeBSD's driver as the reference. K-D2 ("no kernel KPI") therefore stands for drivers.

### 8.1 What is kept and what is dropped

| kept from the FreeBSD driver | dropped |
|---|---|
| the hardware knowledge: register sequences, initialisation order, timing, quirk tables, device-id lists, firmware handling, error recovery | newbus, `bus_space`/`bus_dma` idioms, mbufs, taskqueues, callouts, sleepable locks, `sysctl` knobs, `ioctl` interfaces, the kernel's power callbacks |

What takes years to learn about a device is in the left column. The right column is
FreeBSD's way of fitting a driver into FreeBSD, and a shim would have had to imitate all
of it for ever.

### 8.2 Why this is better than a shim

- **Drivers get the whole design**, not a coarse wrapper: leases, the power table, warm
  state, restart by epoch, rings. A shimmed driver would have had only suspend and resume.
- **Memory-safe.** A port is Rust; a shimmed driver stays C. Device input (descriptors,
  completion entries, firmware replies) is parsed by code that cannot overrun.
- **No shim to write, test and keep in step with FreeBSD's internals.**
- **Smaller.** Much of a FreeBSD driver is glue to the right-hand column above.

### 8.3 What it costs, and how the cost is controlled

- **Upstream fixes no longer arrive by rebase.** Each port records the FreeBSD commit it
  was made from. A scheduled job lists upstream changes to that driver since then, and
  each is read and either applied to the port or marked not applicable. Quirk and
  device-id tables are generated from the FreeBSD source, so those update mechanically.
- **Translation can lose a quirk** that the C code encoded in an ordering or a delay.
  Three checks guard against that:
  1. **Trace comparison.** Run the FreeBSD driver and the port against the same device
     model in Vaahana (and against real hardware through a recording layer) and compare
     the sequence of register reads and writes for the same workload. Differences are
     either explained or fixed.
  2. **The driver's existing tests and workloads**, run against the port.
  3. **Fault injection** from the device side (kernel §7), which the C drivers were never
     subjected to.
- **Effort per driver** is weeks to months with AI help, more for the USB stack, which is
  a stack and not one driver. Sizes are counted when each port starts; no figure is
  claimed here.
- **Licence:** FreeBSD's drivers are BSD-licensed; a port is a derived work and keeps the
  original copyright notices. Vendor-supplied files inside some drivers are checked one
  by one.

### 8.4 Order of work

1. virtio block and network (small, and needed for M4 in VMs).
2. NVMe.
3. xHCI and the USB core, then HID and storage classes.
4. One wired NIC (the R9700 box's).
5. Atrium's own GPU and display drivers, which are already ours and FreeBSD-native C:
   ported the same way, hardware knowledge kept, glue replaced.
6. Wi-Fi (Aura) and Bluetooth (Vinculum's host stack is already Rust in user space).

### 8.5 What still uses FreeBSD code as it is

- **The network stack and pf** (§7). A TCP/IP stack is not a driver: it is several
  hundred thousand lines whose value is its tuned behaviour, and translating it is a
  project of its own. It runs unchanged on a compatibility layer inside the network cell
  only, and that layer now serves one tenant. Replacing it with a native stack is a
  separate, later question.
- **net80211** stays with the stack for the same reason.
- **ACPICA** in the platform cell (BSD-style licence option, as FreeBSD uses it).

## 9. Restart, and what still forces a reboot

### 9.1 How restart works

- **Endpoints outlive servers.** A service's endpoint is made by the supervisor from its
  own memory; the server only receives on it. When the server dies, clients' capabilities
  stay valid, calls in progress fail with an error, and the new instance receives on the
  same endpoint.
- **Rings outlive servers** because the client supplied the memory. The memory manager
  knows who shares each ring; the new instance gets the list and maps them again.
- **Every protocol carries an epoch.** After a restart the epoch changes; clients resend
  what was not acknowledged and drop late answers.
- **State that must survive** is kept outside the server: in the store, or in a memory
  object that belongs to the supervisor and is handed to each new instance. Servers are
  written to start from that state every time, so the crash path is the normal start
  path.
- **Restart loops back off.** After a set number of failures in a set time the service is
  marked failed and the person is told; the machine does not reboot itself in a loop.

### 9.2 What the person sees

| what fails | effect |
|---|---|
| a driver | drivers spec §6: a pause for storage and network; a re-enumeration for USB; lost GPU contexts for apps using the GPU directly |
| store | a pause, target under 1 s; nothing lost that was acknowledged |
| network | TCP connections reset; servers keep listening |
| verifier, device manager, power | nothing visible; new work waits for the restart. The power cell's absence means a safe default posture |
| platform (ACPI) | usually nothing; AML state is re-read. Firmware that keeps hidden state across calls can misbehave after this, and that is a known risk |
| supervisor | running cells keep running; nothing can start or stop until it is back. It rebuilds its tables from its own memory object and from what the kernel reports |
| jail server | that jail's processes lose their process tree: **the app restarts**. Its saved state is whatever the app saved |
| frescod | windows vanish and come back. Scenes are retained and content-addressed, so apps re-attach without redrawing from nothing; target under 1 s |
| Lyra | an audible gap |
| Arca | secrets stay sealed on disk; personas stay unlocked only if the small key-holder cell survived, otherwise the person unlocks again |
| an app | that app restarts |

### 9.3 The critical set

| component | why it cannot restart in v1 |
|---|---|
| kernel | by definition. Replaced live by kernel §13, never restarted |
| root task | every capability derives from it |
| memory manager | it holds the meaning of every mapping in the machine |

A failure in any of them saves a crash record and reboots. Their combined size (estimate
35–50k lines, of which the kernel core is the proved part) is the code that years of
uptime actually rest on.

### 9.4 Events that still force a reboot

- a fault in the critical set, or an uncorrected memory error in its memory;
- **an update to the root task or the memory manager.** The kernel can be replaced live;
  these two cannot in v1. Handing the memory manager's state to a new instance is
  designable (its state is a set of tables) and is the first uptime item for v2;
- firmware updates, and microcode updates that need a reset;
- a kernel update that changes a boot-time structure and has no migration step.

So the honest uptime statement for v1 is: **no unplanned reboot from any software fault
outside the critical set, and planned reboots only for the items above.** "Years" becomes
true when updates to the memory manager can be applied live and its fault rate is shown
to be low; neither is promised yet.

## 10. What is actually trusted

For each property, the parts that must be correct. "Kernel core" always includes the CPU
and firmware.

| property | depends on | rough size |
|---|---|---|
| one cell cannot read or write another's memory | kernel, root task, memory manager | 35–50k lines |
| a cell holds only the authority it was granted | the above + supervisor | + 10–20k |
| only verified code runs (outside `jit` and `build` cells) | the above + verifier and its signature code | + 3–5k and the crypto |
| a persona's files stay private and intact | the above + store, key holder | + Tessera (48.5k lines of C today, moving to Rust) |
| traffic not protected by TLS stays private | the above + network cell, NIC driver | + FreeBSD's stack, several hundred thousand lines of C |
| what is on screen and typed stays private | the above + frescod, Tactus, GPU and display drivers | as today |
| an app behaves as its code says | the above + its own copy of the personality library, its jail server | + 30–50k (library), 10–15k (jail server) |
| the machine stays up | kernel, root task, memory manager; plus each driver's device not hanging the bus | |

For comparison, on FreeBSD today every row depends on the whole kernel, every loaded
module and every root process. The gain is real, and it is "tens of thousands of lines
for isolation, and a named list for everything else", not "a 10k-line trusted base".

## 11. Decisions for Shankar

| # | decision | recommendation |
|---|---|---|
| **SY-D1** | FreeBSD compatibility as a library in each cell (our own `libsys.so.7`, rebuilt dynamic linker, direct traps reflected) plus one small jail server per jail (§5) | **Yes** |
| **SY-D2** | A memory manager that owns all data memory, with limits, overcommit, encrypted swap and revocation by substitution; it joins the critical set (§4, §9.3) | **Yes** |
| **SY-D3** | FreeBSD's TCP/IP stack and pf in one network cell in v1; one per persona later (§7) | **Yes** |
| **SY-D4** | Drivers are native Rust ports of FreeBSD's drivers on the driver kit, checked by trace comparison, with upstream changes tracked per driver; no BSD shim for drivers, so K-D2 stands. Chosen by Shankar 2026-12-18 (§8) | **Decided** |
| **SY-D5** | Critical set of three (kernel, root task, memory manager); everything else restarts with the effects in §9.2; endpoints and rings outlive servers | **Yes** |
| **SY-D6** | Two narrow exceptions to "only verified code runs": `jit` and `build` grants (§4.6); and Atrium's daemons run as FreeBSD programs on the library first (§5.6) | **Yes** |
