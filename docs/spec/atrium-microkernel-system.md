# The system above Columen, the Atrium microkernel

> **Research track. This does not change Atrium as it is built today.** Atrium ships on
> the FreeBSD kernel, and every rule in AGENTS.md about the kernel, kmods, jails and the
> VM gates still describes the real system. Do not apply anything in this document to
> the main tree's code. See §20 of [atrium-microkernel.md](atrium-microkernel.md).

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
- **The network stack and the drivers are native Rust, ported from FreeBSD's** (§7, §8):
  the protocol and hardware knowledge is kept, FreeBSD's kernel conventions are not, and
  each port is checked against the original. No FreeBSD kernel code runs in the system.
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
| **verifier** | holds the unbound `ExecGrant`; checks a sealed frame's hash against a signed manifest and endorses it (kernel spec §3.5) by making an exec ticket for it. A frame maps executable only with its ticket, tickets and what was mapped with them go when the grant for that signing key is revoked, and the verifier is not in the fault path. Tickets are held by the memory manager and the loaders (spawn service, jail servers), not by application cells: a ticket lets its holder run that frame in any address space it can map into | yes (stateless) | Rust |
| **store** | Tessera: blocks, content-addressed objects, names, encryption (§6) | yes | Tessera core + Rust |
| **network** | one TCP/IP stack instance per persona, plus a small switch-and-filter cell (§7) | yes | Rust, ported from FreeBSD's stack |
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

### 2.1 Jails, natively

Shankar asked (2026-12-18) what the native answer to jails is. **The cell is the jail.**
It is not a feature of the FreeBSD personality: the isolation is made of kernel objects,
and a cell can run native code, the FreeBSD personality or a foreign one inside the same
walls. The FreeBSD personality is the default inside cells today (Shankar's choice)
because Atrium's code is written for it, not because jails need it.

A FreeBSD jail starts from a process that can see the whole system and takes things away.
A cell starts with nothing and is given things. Each jail feature has a direct
counterpart:

| a jail has | a cell has |
|---|---|
| its own root filesystem (the bundle) and overlay | directory capabilities to the sealed bundle and its overlay volume. There is no global namespace behind them to escape into |
| its own network stack (vnet) and pf rules | a network identity in its persona's stack instance and rules in the filter cell (§7) |
| its own process tree; other jails' processes invisible | a jail server holding only its own processes (§5.3). No system-wide process table exists |
| `allow.*` parameters and privilege restrictions on root | nothing to restrict: there is no root inside. Authority is exactly the capabilities granted from the manifest |
| a devfs ruleset | capabilities to specific devices or services, or none |
| resource limits (rctl) | a memory reservation and limit (§4.4), CPU budgets (SchedContexts), a kernel-object allowance, device-lease budgets (drivers spec §3.5) |
| a syscall filter (sysfil) | not needed as a separate mechanism: the kernel has about 50 operations and each acts only on a capability the cell holds |
| nested jails | sub-cells: a cell with the spawn right can create children holding a subset of what it holds. Revoking the parent removes the whole subtree |
| removal, with "dying" jails that linger while something holds a reference | one `Revoke` on the cell's root capability. Everything derived from it is gone when the call returns, and the memory is back |
| `jail_set` called only by `jaild`; manifests enforced by `portcullisd` | cells made only by the supervisor, from the same signed `atrium.toml`. Manifest capabilities become kernel capabilities one for one, so app authors see no change |
| `jls`, `jexec` | `cell` commands on the supervisor (list, inspect what a cell holds, run a shell inside with the cell's own capabilities), on the command line as well as in Curia |

**For FreeBSD programs that use the jail API**, the personality presents the cell as a
jail: `jail_get` reports its parameters, and `jail_set` from inside creates a sub-cell if
the cell holds the spawn right.

**What is better than a jail**

- A jail's wall is the whole FreeBSD kernel behaving correctly; jail and Capsicum escapes
  were among the logic bugs in the 2026-11-07 advisory review. A cell's wall is the
  microkernel's capability check and the page tables.
- "What can this app reach?" has a complete answer: list its capabilities.
- The persona boundary and the jail boundary are the same mechanism at two levels.
- Teardown is complete and immediate.

**What costs more, and the gate for it**

- Jails are nearly free because they share one kernel. Each cell with processes has a
  jail server, its own page tables and its own copy of writable library data (code pages
  are shared sealed objects).
- **Gate:** starting a cell for an app is no slower than starting its jail is today, and
  the idle memory cost per cell is measured and published at M6. If cells turn out
  markedly heavier than jails, the jail server is the first thing to slim or share
  within a persona.

### 2.2 Asking for a capability (proposed 2026-12-21)

**Status: proposed, SY-D14.** Shankar asked (2026-12-21) whether cells need a way to
*request* capabilities, not only to be given them at start and to give them up.

**Why.** A cell starts with exactly its manifest's grants (§2.1). Without a way to gain
something later, every manifest asks for everything it might ever need, and the closed
start becomes an open one in disguise. Today's Atrium has the pieces separately: the
Scrinium picker (the powerbox), the Limen and Monstrator brokers, Fresco's activation
capabilities, portcullisd's consent sheets. This section makes them one mechanism.

**How it relates to Capsicum.** Two layers nest. The supervisor builds a cell from
nothing (the outer wall, mandatory). Inside it the FreeBSD personality presents the grants
as an ordinary system, and `cap_enter` deletes them from a process (the inner layer,
voluntary; §5.10.3). Requesting is the third direction: a narrow, decided-elsewhere way
back up, never above what the manifest allows to be asked for.

**The mechanism**

1. **One request endpoint per cell**, minted by the supervisor, to its **broker**. A
   request names a *kind* (a folder or file, a destination, a device class such as camera
   or microphone, a role offered by another app, more memory or CPU budget, a
   notification permission) and bounded, typed parameters. It never names an object by a
   path, an id or a hash the cell could not already reach: a hash is never a capability.
2. **The manifest declares what may be asked for**, in a section separate from what is
   granted at start (`[requests]` beside `[capabilities]` in `atrium.toml`). A kind not
   declared is refused at once, with no prompt, so a compromised app can neither reach
   it nor bother the person with it. Requests are rate-limited per cell; a refusal by the
   person suppresses the same request for a time the person chose.
3. **Someone outside the cell decides.** Either policy (manifest, persona and publisher
   rules, Curia settings: "Mail · Work may always reach these servers") or the person.
   A prompt is drawn by Fresco on the trusted path, carries the persona's colour and the
   app's verified name, cannot be covered or imitated by the app, and needs a fresh
   activation from real input (the compositor's rule in the first-principles note §2.4).
   The requester's words appear only as clearly marked, length-bounded text.
4. **The person chooses the object; the app chooses only the kind.** For files, folders,
   contacts and destinations the broker opens the owning service's picker (Scrinium for
   files, as today) and the app receives a capability to what was picked and nothing
   else.
5. **What comes back is narrow and revocable.** The broker asks the owning service
   (store, network, device manager, Limen) to mint the capability, derived from a parent
   the broker keeps, so revoking that parent takes it away. Each grant is scoped to the
   persona, may be once, for this session, until a time, or remembered; it is recorded
   against the cell's badge in the principal table and listed in Curia and by the `cell`
   command, where the person can revoke it. A remembered grant is re-issued at the next
   start from the record, not held by the app.
6. **Failure denies.** A broker, policy or prompt that fails, times out or is dismissed
   is a refusal (AGENTS review rule: an error on an authority check denies).

**For FreeBSD programs.** FreeBSD's answer to "ask after `cap_enter`" is Casper
(`libcasper`: DNS, a file by path, `sysctl`, `pwd`/`grp` lookups). The FreeBSD personality
implements the Casper services on the broker, so existing Capsicum code keeps working.
An `open` of a path the process cannot reach is **not** turned into a request: it fails
as it would in a jail, because silent prompts on ordinary calls teach people to click
yes. Programs that want to ask use the portal or Casper API explicitly.

**What it is not.** Not a way to raise authority inside the critical set: the root task,
memory manager and kernel never take requests. Not a substitute for roles: app-to-app
contracts stay with Limen, which is one of the kinds the broker routes to.

**Checks:** undeclared kinds refused with no prompt; a prompt cannot be produced without
real input; a remembered grant disappears from the cell's CSpace when revoked in Curia,
checked by raw kernel calls on the old slot; planted faults (accept undeclared kind,
skip activation, keep the grant after revoke) must each fail a test.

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
  enter the library through trap dispatch (§5.9).

**What this buys.** The library holds only its own cell's capabilities. A memory bug or a
logic bug in the emulation of `ioctl` or `sysctl` gives an attacker nothing the cell did
not already have. Revision 1's shared personality server would have been a second kernel:
every process's descriptors and every path lookup in one address space.

### 5.2 What the library does itself

| FreeBSD concept | in the library |
|---|---|
| file descriptors | a table from number to an open-file record (capability, offset, flags). `dup`, `close`, `fcntl` are local. A record shared with another process moves out of the library (§5.10.1, proposed) |
| paths | resolved against the directory capabilities the cell was granted (its bundle root, its overlay, granted folders). There is no global namespace to escape to; `..` above a granted root stops |
| time | read from a shared page, no call |
| threads | `thr_new` makes a Thread from the cell's allowance |
| memory | `mmap`, `munmap`, `mprotect` keep the region list and call the memory manager |
| locks | `_umtx_op` on `atrium-sync` (§5.5) |
| `kqueue`, `poll`, `select` | wait on notifications bound to rings and timers |
| signals to itself, masks, handlers | local (§5.4) |
| Capsicum | capability mode deletes the process's directory capabilities; rights are narrowed copies of the underlying capabilities, with the wider original deleted (§5.10.3, proposed). A natural fit |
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
state shared between processes. Proposed refinements (§5.10): it starts only when a jail
first needs a second process or a pty, and it sets up pipes and local sockets but is not
in their data path.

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
  `/dev` nodes, the Linux ABI. `ptrace` is limited to a debugger cell that was given an
  owner's capability to the target's threads.
- **Atrium's own daemons run this way first.** About 355 crates target FreeBSD today.
  At M6 and M7 they run as FreeBSD programs on the library, unchanged. A native Rust
  runtime with no FreeBSD layer is written only for the root task, memory manager,
  supervisor, verifier and Rust drivers. Moving services to it is later, case by case.

### 5.7 How much FreeBSD compatibility is actually needed

Shankar asked (2026-12-18) whether the FreeBSD binary ABI is needed at all. Taking the
levels apart:

| level | what it means | needed? |
|---|---|---|
| **kernel trap ABI** | a program that issues FreeBSD system calls itself (static binaries, Go's runtime) runs unmodified | Not needed by anything Atrium ships, but it comes with the trap dispatch that the Linux personality needs anyway (§5.9) |
| **unmodified FreeBSD packages** | prebuilt binaries from FreeBSD's package repository run as they are, with every `ioctl`, `sysctl` and structure layout they expect | A goal of the FreeBSD personality (§5.9), reached progressively; Opifex can always rebuild from source (opifex.md §10.5) |
| **FreeBSD libc API, at source level** | code written against FreeBSD's libc and headers compiles and runs: Rust's `std`, the `libc` crate, `mio`, `tokio`, `rustix`, and C software from ports | **Yes.** About 355 Atrium crates and every third-party crate under them are written for `target_os = "freebsd"`. A new target name would mean forking and maintaining patches to that whole ecosystem |
| **native Atrium API** | capabilities, rings and notifications used directly, async, no descriptors or paths | **Yes, for new code**, growing over time. Apps already reach the system through the SDK (Aqueduct, Pergola), so most can move under them without changing |

The first answer here was "the API, not the ABI". After Shankar's direction in §5.9 the
position is: the FreeBSD personality is a designed, permanent part of the system and aims
at full C API compatibility. It is still built in census order, most-used first.

### 5.8 Direction: the native API is the destination, libc is the bridge

**Decided by Shankar 2026-12-18:** long term, Atrium's code uses the native API
(capabilities, rings and notifications directly). The libc API is adopted as a temporary
bridge and code migrates off it steadily.

There is no technical reason to keep libc for Atrium's own code. It brings ambient
paths, integer descriptors, blocking calls, signals and `fork`, each of which this design
has to emulate and none of which it wants. What it offers is compatibility and saved
effort, nothing else.

**Rules that make the migration possible**

1. **One runtime, two faces.** The native runtime (`atrium-rt`) is the only thing that
   talks to the kernel and to other cells. Our `libsys` is written *on top of it*. So the
   two APIs never disagree, and a process can use both at once.
2. **Migration is per crate, inside a running program.** A daemon can move its hot path
   to rings and capabilities while the rest of it still calls libc. Nothing needs a
   flag day.
3. **Progress is measured.** For every binary, count the `libsys` symbols it still
   imports. When the count reaches zero the binary links without libc and is native. The
   counts are a table in CI, per service, falling over time.
4. **The native API has a host backend**, so crates written against it still run
   `cargo test` on the Mac and on Linux as they do today. Without this, migrating would
   cost us host testing.
5. **New code is native from the day the runtime exists.** The libc face is for code
   that already exists.

**Order**

1. The critical set and drivers: native from the start (they never had libc).
2. System services with the most to gain and the least POSIX in them: Arca, the store's
   clients, frescod, Lyra, the supervisor's helpers.
3. The SDK's internals (Aqueduct, Pergola, `atrium-chrome`). Apps sit on the SDK, so
   most apps become native without their own code changing.
4. The remaining services and apps.

**What stays on libc for good**

Software we do not write: compilers and build tools (`rustc`, `cargo`, clang), `git`,
shells, language runtimes, third-party C libraries, and anything a developer builds on
the machine. For these the libc face is permanent, and that is acceptable because it is
a library inside the cell that uses it. A cell that does not link it carries none of it,
and a cell that does can reach only its own capabilities through it. It becomes a
compatibility environment for foreign software, in the way Peregrinus is for Linux and
Windows programs, and stops being part of the system proper.

**The ongoing cost of native, stated once.** Third-party Rust crates assume an operating
system. Native services either avoid `std`-bound crates, or use them through a Rust
`std` implemented on `atrium-rt` for an Atrium target, which is real work to write and to
keep current. That port is planned after M7, when the native API has settled; until
then native code uses `atrium-rt` directly and `core`/`alloc`.

### 5.9 Personalities: one surface, several APIs

**Shankar's direction, 2026-12-18:** this is what Solum was reaching for. Put one uniform
surface underneath, and let a FreeBSD API, a Linux API or something else sit on top of
it, without paying for a hypervisor layer. Given that intent, full C API compatibility is
by design and not a compromise.

That is the structure here, stated as a principle:

- **The uniform surface is the native API**: capabilities, rings, notifications, memory
  objects, and the services reached through them (store, network, compositor, audio).
  Every program on the machine, whatever API it was written for, ends up as a cell
  holding capabilities to those same objects. The supervisor, the power cell, Curia and
  the debugger see one kind of thing.
- **A personality is a library in the cell** that presents some other system's API and
  implements it on the native surface. It runs with the cell's own authority and nothing
  more. There is no layer beneath the kernel, no second kernel and no guest.
- **Cost:** a call into a personality is a function call. When it needs a service it uses
  the same ring or IPC a native program would. A hypervisor would add world switches and
  a second scheduler and memory manager; this adds none.

| personality | for | how programs enter it | depth |
|---|---|---|---|
| **native** | Atrium's own code, over time (§5.8) | direct | all of it |
| **FreeBSD** | everything written for FreeBSD's libc: today's Atrium code, ports, developer tools | FreeBSD's `libc` over our `libsys` (§5.1); programs that trap directly use trap dispatch below | **full C API compatibility is the aim**, built outward from the census (§5.6) |
| **Linux** | foreign Linux programs under Peregrinus | Linux programs issue system calls directly, so they enter through trap dispatch | what Peregrinus's supported apps need; Peregrinus already handles their system calls in user space today |
| **Windows** | foreign Windows programs under Peregrinus | as today, through Peregrinus's loader and runtime | as Peregrinus defines |

**Trap dispatch (one small kernel mechanism, proposed as MK-D13).** Linux binaries, and
static FreeBSD ones, execute the system-call instruction themselves. The trap-page rule
already says such a trap is not a kernel call. Instead of only turning it into a fault
message, an address space may register a **dispatch entry** in its trap page: a foreign
trap then resumes the same thread at that entry with the trapping registers saved. The
personality library handles the call and returns. That is one kernel entry and exit per
foreign call with no IPC, the same idea as Linux's syscall user dispatch, which exists
for the same purpose. With it, the kernel trap ABI of §5.7 is supported after all, for
FreeBSD and Linux alike, at no cost to programs that do not use it.

**What a personality cannot do**, by construction: give a program authority its cell
does not hold; share state with another cell except through that jail's server; add
anything to the kernel. Features that assume a monolithic kernel (Linux namespaces,
`/proc` in full, kernel modules, eBPF, device `ioctl`s for hardware we drive differently)
are provided only as far as real programs need, as an emulation inside the cell.

**Study, 2026-12-21:** what a Linux personality would cover, cost and need, and how it
changes the 2026-11-07 Linux decision on Columen: [2026-12-21-columen-personalities.md](../reviews/2026-12-21-columen-personalities.md)
(open; nothing decided).

**What needs a virtual machine instead:** a whole unmodified operating system. That
remains the v2 option of kernel §15.3, as a cell hosted by the kernel, never as a layer
beneath it.

**How this sits with §5.8.** Both hold. Atrium's own code moves to the native API because
it is the better API. The personalities stay, permanently and on purpose, as the way
foreign software runs. The FreeBSD personality is therefore a maintained part of the
system and not a stopgap.

### 5.10 Refinements to the library-and-jail-server shape (proposed 2026-12-21)

**Status: proposed, not decided.** Shankar asked (2026-12-21) whether a library in each
cell plus a server per jail is the best shape. The answer was yes against the
alternatives (one shared server is a second kernel; a library alone has no owner for the
process tree, `wait`, signals between processes and ptys; putting that state in the
supervisor makes it global again). The shape stays. Four places where §5.1–§5.5 as
written are wrong or wasteful follow, each with a decision in §11.

#### 5.10.1 Shared open files (SY-D10)

**The gap.** §5.2 keeps each descriptor's offset and status flags inside the process. In
POSIX, `fork`, inheritance at spawn and `SCM_RIGHTS` share one *open file description*:
parent and child move the same offset and see the same `O_APPEND` and `O_NONBLOCK`. Shells
depend on it (`( cmd1; cmd2 ) >> log`, a child writing to the parent's stdout), and so do
`make` jobs and log rotation. A per-process copy gives interleaved writes that overwrite
each other.

**Proposal: local until shared, then the object's owner keeps it.**

- The library's table is two levels: descriptor number to open-file record, record to
  (capability, offset, flags, lock owner). `dup` and `dup2` share the record inside the
  process, at no cost.
- When a record is first shared with another process, the library **promotes** it: it
  asks the cell that owns the object for an *open-file capability* and drops its own
  offset.
  - files: the store keeps offset and status flags for that open file, and performs
    `O_APPEND` writes atomically at the end, which it has to do anyway;
  - ttys and ptys: the jail server;
  - pipes and sockets: there is no offset; the shared status flags live in the record
    held by the pipe's or socket's owner.
- After promotion, reads and writes through that descriptor name the open-file capability
  and let the owner apply the offset. A read that could have come from a mapped sealed
  block costs a call to the store instead. Only shared descriptors pay this, and most of
  them are stdout and stderr.
- **Record locks.** `flock` belongs to the open file description, POSIX `fcntl` locks to
  the process: both are kept by the store, keyed by the open-file capability or by the
  process's badge. A lock does not outlive its holder: when the jail server reports a
  process dead, the store drops that badge's locks.

**Checks:** a shell test where a parent and a child append to one file in turns, and a
`make -j` log, both compared byte for byte against FreeBSD; a planted fault that keeps the
offset local after `fork` must fail them.

#### 5.10.2 The jail server starts on first need (SY-D11)

**The gap.** Most app jails are one process. Today's sysfil `app` and `networked` profiles
do not allow `fork` (peregrinus.md §7.1), and Atrium's split apps use `[[workers]]`,
which are separate cells. A server per jail is then a cell, page tables and writable data
that nothing uses.

**Proposal.**

- A cell starts with **no jail server**. Its library answers the one-process questions
  itself: `getpid`, `getppid` (the supervisor's fixed answer), signals to itself, process
  group and session of one, `wait` with no children (`ECHILD`).
- **Triggers:** the first `fork`, `pdfork`, `vfork`, `posix_spawn` or `execve` of a child;
  `posix_openpt`; binding or connecting a Unix socket by name; named shared memory; a
  `_umtx` wait on shared memory.
- On a trigger the library calls the **supervisor** (an endpoint minted from the manifest),
  which starts the jail server and gives both sides their capabilities. The app never
  starts or impersonates its own jail server. The library hands its process record over
  once, and from then on the server owns it; the handover cannot be undone.
- A cell whose manifest does not grant spawning or ptys never has one. Its triggers fail
  as `fork` fails in a sysfil `app` jail today, with an error and not a crash.

**Gate:** the M6 per-cell idle memory figure (§2.1) is measured for a one-process app with
and without a jail server, and the difference is published.

#### 5.10.3 Restrictions are capability facts, not library flags (SY-D12)

**The gap.** The library runs in the same address space as the program. A restriction it
only remembers stops nothing once the program's code is compromised: injected code calls
the kernel with whatever capabilities are in the process's CSpace. §5.2 said capability
mode means "path lookup is off", which would be such a flag.

**Rule.** Every restriction the personality promises takes effect as a change to what the
process holds, so that it holds even against code that ignores the library.

| promise | what actually happens |
|---|---|
| `cap_enter` | the library deletes the process's directory capabilities (bundle root, overlay, granted folders) and its capability to ask the jail server for path-based operations; the jail server records the process as in capability mode and refuses `execve` by path for it |
| `cap_rights_limit` | mint a copy with fewer rights, put it in the descriptor's place, delete the original |
| `setrlimit` lowering memory or processes | ask the memory manager or jail server to lower the process's limit; raising it back is refused, as for a non-root process today |
| privilege drop (`setuid` and the like) | the process gives up capabilities; a uid in the cell is a label for programs that read it, never an authority |
| `close` of the last descriptor to an object | the capability is deleted, not just unlisted |

Each process in a jail has its own CSpace (§2.1, sub-cells), so one process's
restrictions never depend on a sibling's library either.

**Checks:** after `cap_enter`, a test makes raw kernel calls with the slot numbers that
used to hold the directory capabilities and expects empty slots. The same for
`cap_rights_limit` with the original slot. A planted fault that only sets a flag must fail.

#### 5.10.4 The jail server introduces processes and steps aside (SY-D13)

**The gap.** §5.3 routes local sockets and ptys through the jail server. That puts a
server in the data path of every pipe, makes it a place where every byte between a jail's
processes can be read, and makes a restart of it cut every connection.

**Proposal.**

- **Pipes and Unix sockets.** The jail server handles names and rendezvous only (`bind`,
  `connect`, `listen` by path, and `pipe`/`socketpair` between a parent and its child).
  For each connection it asks the memory manager for a shared ring and a pair of
  notifications, granted directly to the two ends. The jail server never maps the ring.
  Bytes flow between the two processes with no server involved.
- **Passing descriptors (`SCM_RIGHTS`).** Rings carry bytes, not capabilities. Each
  connection also gets an endpoint; capabilities travel in kernel IPC messages and the
  ring carries a sequence number that marks where in the byte stream they belong.
- **Ptys.** The same: the jail server creates the pair and holds the controlling-terminal
  state (sessions, foreground group, job-control signals); the bytes go over a ring
  between the terminal and the processes.
- **What stays in the jail server:** the process table, `wait`, process groups and
  sessions, `kill` and job control, names of sockets and shared memory, rendezvous,
  cross-process `_umtx` queues, open-file records for ttys (§5.10.1), walking robust
  lists of dead processes. Estimate 6–10k lines instead of 10–15k.
- **Restart effect:** with rings granted directly, established pipes and sockets keep
  working while a jail server restarts; new connections wait for it. Whether a jail can
  rebuild its process table after a restart or must restart with it is settled with §9.2
  at M6.

**One connection primitive, not two.** A ring for bytes plus an endpoint for capabilities is
exactly an Aqueduct connection on Columen (kernel §6.8). So pipes, Unix sockets and ptys
are built on Aqueduct's connection layer, with the POSIX byte-stream framing on top, and
not as a second mechanism. Aqueduct stays the substrate for all communication in Atrium:
services talk Aqueduct messages over it, POSIX programs see descriptors over the same
connections. On FreeBSD today Aqueduct runs over Unix sockets and descriptor passing; on
Columen its transport becomes endpoints and rings, and the API above it does not change.

**Checks:** a pipe throughput test against FreeBSD (three runs per arm), and a test that a
pipe between two processes keeps carrying data while the jail server is killed and
restarted.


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

## 7. Network: a native stack ported from FreeBSD's

**Changed 2026-12-18 at Shankar's request:** the network stack is native too. It is a Rust
stack written for this system, **ported from FreeBSD's stack the way drivers are** (§8):
the protocol behaviour is kept, FreeBSD's kernel conventions are dropped. No FreeBSD
kernel code runs anywhere in the system, and no compatibility layer exists.

### 7.1 What is kept and what is dropped

| kept from FreeBSD | dropped |
|---|---|
| the TCP state machine and its corner cases, loss recovery (RACK, SACK), congestion control (CUBIC, NewReno), timers, path MTU handling, IPv4 and IPv6 with neighbour discovery and ARP, ICMP, UDP, fragment handling, routing lookup; pf's rule and state model, tables, NAT and scrub behaviour | mbufs, socket buffers and the socket layer, VNET, `ifnet`, netisr, epoch sections and the lock order, `sysctl` and `ioctl` configuration, pf's text and `ioctl` interface, and protocols Atrium does not use (SCTP, netgraph, ipfw, legacy tunnels) |

The scope is what Atrium uses, taken from a census of today's system the same way the
system-call scope is (§5.6).

### 7.2 Shape

Being native lets the stack follow this design instead of a monolithic kernel's:

- **One stack instance per persona**, as separate cells, from the start. With FreeBSD's
  code this was a later step because VNET shares one address space. A compromised stack
  instance now reaches one persona's traffic, not everyone's.
- **A small switch-and-filter cell** sits between the instances and the NIC drivers. It
  holds the pf-equivalent filter and nothing else. It takes its rules from `portcullisd`
  as a typed, validated rule set, not as text for another parser.
- **A jail's network identity** (its address, its routes, its filter rules) is a
  capability-scoped view inside its persona's instance, replacing VNET.
- **Sockets** are rings between the personality library and the stack instance, with
  buffers in shared memory, so data is not copied between cells. `kqueue` readiness
  arrives as notifications.
- **Packets are owned buffers** passed by reference through rings from driver to filter
  to stack, with every length checked at each boundary.
- **Async Rust throughout**: one task per connection's timers and one per ring, on the
  executor of kernel §6.6, with no shared locks between connections' fast paths.
- **Wi-Fi:** Aura's MLME, EAP and key handling are already Rust in user space
  (`aura/aura-mlme` and its siblings); the 802.11 parts still taken from net80211 are
  ported with the Wi-Fi driver.

### 7.3 How correctness is checked

A network stack's value is decades of interoperability fixes, so the port is judged
against the original, not against the RFCs alone:

1. **Differential testing against FreeBSD.** The same scripted packet exchanges are run
   against FreeBSD's stack in a VM and against the port; the packets each emits are
   compared, including timing classes (retransmit, delayed ACK, window updates).
2. **FreeBSD's own regression tests** for TCP, IP and pf, re-targeted at the port. pf has
   a large test suite; passing the part that matches our scope is a gate.
3. **Fuzzing** of every packet parser and the TCP state machine, and model checking of
   the state machine's invariants with Kani, as the rest of Atrium's Rust already is.
4. **Interoperability runs** against real peers: Linux, Windows, macOS, common routers,
   lossy and reordering links.
5. **Performance against FreeBSD** on the same hardware (kernel §16.3).

### 7.4 What it costs

- **This is the largest single piece of new code in the system** after the personality
  library. A rough estimate is 40–70k lines of Rust and one to two years of work, which
  moves the whole plan from "four to six" to about **five to seven years** (kernel §17).
- **Tuning has to be re-earned.** FreeBSD's throughput and latency under odd conditions
  come from years of production use. The port starts from the same algorithms, but the
  gate of "within 15% of FreeBSD" may take several rounds.
- **Upstream fixes are tracked by hand**, as for drivers: the port records its FreeBSD
  base commit, and changes to the files it came from are reviewed on a schedule.
  Security advisories against FreeBSD's stack are checked against the port one by one;
  memory-safety ones mostly will not apply, logic ones may.
- **Until it is ready** there is no fallback stack. Early milestones need only virtio
  networking with IPv4, UDP and basic TCP, so the stack is built in that order and each
  milestone uses what exists.

### 7.5 Restart and trust

- **Restart:** TCP connections of that persona are lost; applications see a reset, as if
  the network had dropped. Listening and UDP sockets are re-created by each library from
  its own record, so servers do not need to restart. Other personas are unaffected.
- **Trust:** a stack instance sees its persona's traffic that TLS does not protect. The
  filter cell sees all packets and must be correct for isolation between jails on the
  network; it is small and is the part to model first.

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

### 8.5 What is not ported

**ACPICA** in the platform cell is used as it is. It is Intel's OS-independent ACPI
interpreter (BSD-style licence option, as FreeBSD uses it), not FreeBSD code, and an AML
interpreter is not something to rewrite without cause. It is confined to the platform
cell.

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
| a network stack instance | that persona's TCP connections reset; servers keep listening; other personas unaffected |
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
| traffic not protected by TLS stays private | the above + that persona's stack instance, the filter cell, NIC driver | + an estimated 40–70k lines of Rust |
| what is on screen and typed stays private | the above + frescod, Tactus, GPU and display drivers | as today |
| an app behaves as its code says | the above + its own copy of the personality library, its jail server | + 30–50k (library), 10–15k (jail server) |
| the machine stays up | kernel, root task, memory manager; plus each driver's device not hanging the bus | |

For comparison, on FreeBSD today every row depends on the whole kernel, every loaded
module and every root process. The gain is real, and it is "tens of thousands of lines
for isolation, and a named list for everything else", not "a 10k-line trusted base".

## 11. Decisions for Shankar

| # | decision | recommendation |
|---|---|---|
| **SY-D1** | FreeBSD compatibility as a library in each cell (our own `libsys.so.7` under FreeBSD's libc, rebuilt dynamic linker) plus one small jail server per jail (§5). Full C API compatibility is the aim, by design (§5.7, §5.9) | **Accepted** (Shankar 2026-12-18) |
| **SY-D2** | A memory manager that owns all data memory, with limits, overcommit, encrypted swap and revocation by substitution; it joins the critical set (§4, §9.3) | **Accepted** (Shankar 2026-12-18) |
| **SY-D3** | A native Rust network stack and filter ported from FreeBSD's TCP/IP and pf, one instance per persona plus a small filter cell, checked by differential testing against FreeBSD. Chosen by Shankar 2026-12-18 (§7) | **Decided** |
| **SY-D4** | Drivers are native Rust ports of FreeBSD's drivers on the driver kit, checked by trace comparison, with upstream changes tracked per driver; no BSD shim for drivers, so K-D2 stands. Chosen by Shankar 2026-12-18 (§8) | **Decided** |
| **SY-D5** | Critical set of three (kernel, root task, memory manager); everything else restarts with the effects in §9.2; endpoints and rings outlive servers | **Accepted** (Shankar 2026-12-18) |
| **SY-D7** | The native API is the destination; the libc API is a temporary bridge for Atrium's own code and permanent only for software we do not write. `libsys` is built on the native runtime, migration is per crate and measured by remaining `libsys` imports. Chosen by Shankar 2026-12-18 (§5.8) | **Decided** |
| **SY-D8** | Personalities as a designed feature: one native surface, with FreeBSD, Linux and Windows APIs as libraries in the cell, and no hypervisor layer. Shankar's direction 2026-12-18 (§5.9) | **Decided** |
| **SY-D9** | The cell is the native jail (§2.1); the FreeBSD personality is the default inside cells. Shankar 2026-12-18 | **Decided** |
| **SY-D10** | Open file descriptions shared after `fork`, spawn or `SCM_RIGHTS` move to the object's owner (store, jail server), which keeps offset, status flags and locks; unshared ones stay in the library (§5.10.1) | **Proposed** 2026-12-21: recommend yes |
| **SY-D11** | No jail server until a jail first needs a second process, a pty, a named socket or shared memory; the supervisor starts it (§5.10.2) | **Proposed** 2026-12-21: recommend yes |
| **SY-D12** | Every restriction the personality promises (`cap_enter`, `cap_rights_limit`, lowered limits, privilege drops) is a change to the capabilities the process holds, never a flag in the library (§5.10.3) | **Proposed** 2026-12-21: recommend yes |
| **SY-D13** | The jail server does names and rendezvous; pipes, Unix sockets and ptys carry data over Aqueduct connections (ring + endpoint) granted directly to both ends (§5.10.4) | **Proposed** 2026-12-21: recommend yes |
| **SY-D14** | One request endpoint per cell to a supervisor broker; manifest `[requests]` bounds what may be asked; policy or a trusted-path prompt decides; the person picks objects; grants are narrow, revocable and listed; Casper on top for FreeBSD programs (§2.2) | **Proposed** 2026-12-21: recommend yes |
| **SY-D6** | Two narrow exceptions to "only verified code runs": `jit` and `build` grants (§4.6); and Atrium's daemons run as FreeBSD programs on the library first (§5.6) | **Accepted** (Shankar 2026-12-18) |
