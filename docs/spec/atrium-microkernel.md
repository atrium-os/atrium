# Columen: the Atrium microkernel

**Name:** Columen, the ridge beam of a Roman roof and, figuratively, the mainstay: the
one small beam the rest of the house rests on. Chosen by Shankar 2026-12-18 (MK-D8).

> **Research track. This does not change Atrium as it is built today.** Atrium ships on
> the FreeBSD kernel, and every rule in AGENTS.md about the kernel, kmods, jails and the
> VM gates still describes the real system. Do not apply anything in this document to
> the main tree's code. See §20.

**Status: draft spec, revision 2, 2026-12-18.** Nothing is built. Revision 1 was written
the same day and then reviewed critically
([review](../reviews/2026-12-18-microkernel-design-review.md)); Shankar asked for a rework
that fixes the findings. §19 maps every finding to its fix. Revision 1 is in git history
(`1ef610f`).

**Decisions:** Shankar chose a true microkernel with a very small trusted surface, and
content addressing in the kernel only as guaranteed immutability. He accepted MK-D1 to
MK-D7 on revision 1; this revision changes MK-D2 and MK-D3 and adds new ones (§18), and
he accepted all of them on 2026-12-18 ("I will go with all your recommendations"). All of them stay **provisional until milestone M1 has measured
numbers**.

**Companions:** [atrium-microkernel-system.md](atrium-microkernel-system.md) (everything
above the kernel: memory manager, FreeBSD personality, storage, network, restart);
[atrium-microkernel-drivers.md](atrium-microkernel-drivers.md) (drivers and power).
**Background:** [kernel investigation](../reviews/2026-12-18-atrium-kernel-investigation.md),
[secure OS from first principles](../reviews/2026-12-18-secure-os-first-principles.md),
[kernel design for 2026](../reviews/2026-12-18-kernel-design-2026.md) (charter R1–R13,
amended by §19 here). FreeBSD stays the shipped kernel while this is built.

**How to read the claims.** Nothing here is measured. "Target" means a number to be
checked at a milestone; "proof goal" means a property we intend to prove and have not.
Figures from other systems are named as such.

## 1. Short answer

- **A small capability kernel**: 12 object types plus 7 single-purpose control objects,
  7 traps, about 50 methods (§3, §4).
  No files, sockets, users, paths, drivers, parsers or policy.
- **Smaller v1 than revision 1** (§2): no hypervisor mode, no timing-domain flushing, no
  always-on recording on the fast path. The honest size estimate is 20–30k lines of Rust,
  not 10–15k.
- **One IPC model, taken from seL4's MCS kernel** (§6): synchronous `Call` with a reply
  object the *server* supplies; notifications; and **shared-memory rings for everything
  asynchronous**. The kernel buffers no messages and has no async call of its own.
- **Event-driven, one stack per core** (§5.4): the kernel never blocks inside itself.
  This is what makes proofs, bounded calls and whole-kernel live update possible.
- **Drivers are cells** (§7 and the drivers spec). The kernel has only the interrupt
  controller, timer, IOMMU and CPU power entry.
- **Verification** (§10): an executable model, Verus refinement proofs for the core,
  panic-freedom as a proof goal, bounded step counts between preemption points. Timing is
  measured, not proved.
- **Live update designed in** (§13): whole-kernel replacement with versioned object
  layouts; rollback only inside a confirmation window.
- **Hardware target** (§15): x86-64 machines with an IOMMU first; arm64 in VMs.
- **The kernel is not the whole trusted base.** What Atrium's code actually runs on is in
  the system spec, with an honest account of what is trusted there.

## 2. Scope of version 1

| in v1 | deferred, with the hook kept | not planned |
|---|---|---|
| capabilities, untyped memory, frames, sealed objects, address spaces, threads, budgets, endpoints, notifications, reply objects, IRQs, DMA domains, core power entry, system sleep entry, live update | **hypervisor mode and VCPU objects** (v2; the arch layer keeps EL2/VMX in mind, §15.3); **timing domains with state flushing** (research; v1 only refuses SMT sharing across domains, §5.3); **record-and-replay of the fast path** (trace builds only, §11) | in-kernel drivers, parsers, bytecode, loadable modules, message buffering, futex or lock objects, POSIX anything |

**Size.** Atmosphere, the closest published comparison (a Verus-verified Rust microkernel,
SOSP 2025), is 6k lines. This kernel adds budgets, sealed objects, DMA domains, interrupt
rate limiting, power entry, machine-check handling and live update, on two architectures.
Estimate: **20–30k lines including both arch layers**, of which the provable core is
8–12k. Every later addition needs a written case (§19, charter R2).

## 3. Objects and capabilities

### 3.1 Capabilities

A capability is a **128-byte** slot (decision X7, changed from 64 bytes by Shankar 2026-12-20: the fields the reviews added do not fit in 64, see `columen-core.md` §3) in a capability table (CNode): object pointer, type,
rights, a 64-bit badge, a generation number, and the links of the derivation tree (parent,
first child, siblings). User space names a capability by slot index in its own CNode and
never sees its contents. The fields keep CHERI's shape (bounds, rights, sealing) for a
later port.

- **Rights only narrow** when a capability is copied or minted.
- **A badge is an opaque 64-bit number** set once at mint time and delivered to the
  receiver of every message sent through that capability. It is not the identity itself:
  the supervisor publishes a read-only **principal table** that maps badges to
  (person, persona, app, publisher, instance), and servers look badges up there (system
  spec §3). The badge cannot be forged; the lookup is one read of a mapped table.

### 3.2 Object types

| object | what it is | notes |
|---|---|---|
| **Untyped** | a power-of-two range of physical memory | the only source of kernel objects (`Retype`) |
| **Frame** | a power-of-two range of memory, from one 4 KiB page to one large page, 2 MiB (§3.6) | mappable; device frames are uncached and cannot be retyped. Device memory reaches the root task at boot as *device untyped* memory: an Untyped object marked as such when the kernel makes it at boot, a mark that is the kernel's alone to set. `Retype` makes frames from it and refuses every other kind, a smaller piece of device memory included, and the frames are device frames: any other object, and the header of any object (§3.3), would be kernel state written into a device's registers. **The kernel makes one device untyped object per region a device function decodes (per BAR)** at boot, so the root task can hand a driver the owner's capability to exactly its device's memory and the driver makes the frames it wants; nothing needs splitting (design review D-1, review finding K0-1). **Devices that appear after boot are out of version 1**: nothing makes a device untyped object later, so a Thunderbolt or USB4 device whose memory is assigned at run time cannot be driven; a later version gives the bridge window's object a method for it, with headers from a static pool. **The kernel keeps back every range it drives itself**: the IOMMU's registers, the interrupt controllers (local APIC and IOAPIC, or the GIC), the timers, the kernel's own image and data. No untyped object covers them, so no cell can map them and switch off DMA remapping or raise interrupts behind `IrqControl` (review finding C15-1). **A device frame is never sealed and never mapped executable**: its content is whatever the device puts there, so the promise a sealed frame makes (the bytes never change again) cannot be kept for it, and code never runs from it. **Nor is a device frame ever mapped into a DMA domain**, for reading or writing: one device reaching another's registers goes round the second device's driver, and on a bus without access control between the two not even through the IOMMU. Device-to-device transfers, if ever wanted, get a capability of their own. `Seal`, an executable `Map` and a `Map` into a DMA domain of a device frame return `WrongKind` (review of change set 30). **A revoke through a capability to a device frame stops derivation from its whole device untyped object while it runs**: a device frame has no header to count the revoke on, so it is counted on the object the frame was made from, and until it finishes `Copy` of any frame of that region and `Retype` from it return `RevokeInProgress`. Ordinary memory and other regions are not touched. Only a holder of the owner's right on a frame of the region can start one, which a driver gets for its own device and nobody else's; a driver that revokes one of its frames in small steps holds up only its own device's memory (columen-core.md §2.1). In the model: the mark, its inheritance, the one kind `Retype` allows, no zeroing, no seal, no execution, no DMA (`Violation::Device`), and that every mapping of a device frame, and no other, is uncached (§3.6); which ranges the kernel keeps back is a matter of the boot code and is checked there. **Sealed** is a state of a frame, not a type of its own (§3.6) |
| **AddressSpace** | what a thread runs in: a top translation table, when one is installed, and an ASID/PCID | every table, the top one included, is a `PageTable` object its owner makes and installs (§3.6); the kernel adds none of its own |
| **PageTable** | one translation table, for an address space or a DMA domain: two pages, the table itself and a page of the kernel's that says which table object is installed at each entry (`columen-core` decision C-D4) | made by `Retype`, so zeroed, and paid for by whoever makes it. **Never a frame**: it cannot be mapped, sealed or endorsed, so its holder cannot read or write the translations in it (§3.6; review finding C18-1) |
| **Thread** | registers, FPU/SIMD state, fault endpoint, IPC buffer, address space, CNode, priority | no kernel stack |
| **SchedContext** | a CPU budget, period and core | a thread runs only while it has one with time in it. `Retype` makes it **empty**: budget zero, no core. Only `SchedControl.Configure` puts time in one. If `Retype` made time, every cell that holds memory could give itself any share of any core, at any period, and starve the cells with guaranteed budgets (found while modelling threads, change set 39; the same question as C4-1 and C14-1, asked of processor time) |
| **Endpoint** | a rendezvous point for synchronous messages | holds no messages, only a queue of waiting threads, callers or receivers and never both. It takes 320 bytes of its untyped memory: a header, and 256 bytes that hold the two ends of the queue and one capability slot of its own, in which what is left of its last capability is set aside when it is destroyed from other memory (§3.3; columen-core.md §4b) |
| **Notification** | a 64-bit word of event bits and at most one waiting thread (§6.3) | IRQs, doorbells, thread parking |
| **Reply** | the right to answer one call | **made by the server** from its own memory and passed to `Recv`; holds the caller while the call is in progress |
| **CNode** | a table of capability slots | the kernel's only naming structure. At most 2^14 slots (16,384), which is what one `Retype` can make and zero: 2 MiB of 128-byte capabilities. The first slot of every CNode is the kernel's own (§3.3; review finding C18-3). The first slot is the kernel's (the park slot, §3.3): index 0 names no slot, so a CNode of 2^n slots has 2^n - 1 for its holders. A larger name space is two levels of CNodes, which a slot address reaches in two lookups (§4.2). An index always fits half a word with room for the reserved value that means "none" |
| **IRQHandler** | one interrupt line or MSI vector | bound to a notification. **Not made by `Retype`**: only `IrqControl.IssueHandler` makes one, from the caller's untyped memory. For a wired interrupt the caller names the line, and gets `AlreadyBound` if that line already has a handler. For a message-signalled interrupt the caller names an index of its device group's table and a core; the kernel picks a free vector of that core (`NoVector` when the core has none) and nobody else names or sees it. The handler holds a copy of the `Device` capability it was issued through: revoking that capability unbinds the handler. Tying the vector to one device function in the interrupt-remapping table needs the `Device` capability that `Attach` takes (finding C5-3: the object is there, the tying is not built). Otherwise any cell holding memory could make a handler for another driver's interrupt and take or starve it (review finding C14-1) |
| **DMADomain** | an IOMMU context for one device function | maps only frames the holder has; made from untyped memory only with the `IommuControl` capability |
| **Device** | one group of device functions the machine cannot tell apart behind the IOMMU | **Not made by `Retype`**: only `IommuControl.IssueDevice` makes one, by the group's number as the boot information lists the groups, and there is one for a group at a time (`AlreadyMapped` while it exists; the next when its last capability is gone and the IOMMU has taken that in, `Busy` until then). It takes no memory of the caller's: its header has a fixed place the kernel keeps for the group. `DMADomain.Attach` puts a domain in front of the group and `Detach` takes it away; both need the write right on the domain and on the device, and both return when the IOMMU has taken the change in. `Attach` is refused with `PathChanged` if what stands between the group's devices and the others (bridges, bus numbers, access control, which functions are there) no longer reads as it did at boot: nothing is changed then, and the device stays blocked. A device attached to no domain is blocked. The capability `IssueDevice` gives is the root of its own derivation tree: whoever issues a device keeps that capability and hands a driver a copy, so that a revoke takes the copy back and deleting what was kept takes the device from the driver's domain. It lets go of its domain when its last capability goes, and a domain of its devices when its last capability goes (hardware layer design §5e, H5-7) |
| **Control objects** | `Core` (one CPU's power controls), `Platform` (sleep entry, wake sources), `Update` (replace the kernel), `ExecGrant` (the right to make memory executable, §3.5), `IommuControl` (the right to make DMA domains), `IrqControl` (the right to issue interrupt handlers, and with it to take the interrupt vectors of any core: the call that issues one names the core, so whoever holds this can use up every core's vectors; it is for the device manager, and a driver is handed handlers, never the control), `SchedControl` (the right to hand out processor time), `IoPorts` (the machine's I/O ports, on x86-64 alone; the badge of a capability to it is a range of them, §7.4) | each a single-purpose capability. **The kernel makes these objects at boot and gives them to the root task; `Retype` never makes one**, or whoever held untyped memory would hold the authority (review finding C4-1) |

**The kernel has no memory of its own after boot.** Everything it keeps lives in an
object that `Retype` made from someone's untyped memory, or in static data whose size
is fixed at boot (per-core state, the invalidation records of §5.5, the table of
address-space identifiers). There is no kernel heap and no pool it draws on later:
no translation table, IOMMU table, reply state or queue comes from anywhere else. So
every byte in use is either paid for by a holder of untyped memory and zeroed by
`Retype` (§3.3), or was set up by the kernel at boot. The model's accounting
invariants are this rule for the objects it has: objects never overlap, each lies
inside the untyped object it was made from, below that object's watermark (review
finding C18-4). **What the kernel knows about an object is paid for in the same
way**: `Retype` takes a 64-byte header for each object from the far end of the same
untyped object (§3.3; `columen-core.md`, decision C-D1).

**Boot.** The memory the kernel starts in was last written by firmware, by a
previous system (a warm reboot) or, in a live update, by the old kernel. The kernel
zeroes its static data and every object it makes at boot (the root CNode, the
control objects, the root task's first objects) before use. A control object is a
header and nothing more; the capabilities to the control objects are in the last
slots of the root CNode, the `ExecGrant` in the very last and the `IommuControl`
before it, and the boot information tells the root task which. The untyped memory it
hands to the root task is not zeroed and need not be, for the reason a child untyped
object is not: nothing can read it until `Retype` has zeroed the object made from it
(review finding C18-5). A machine's memory has holes, so that memory reaches the root task as several untyped objects, one for each power-of-two block the boot code cuts the free ranges into, in consecutive slots from the first; none overlaps another or anything the kernel keeps. The capabilities the kernel puts in the root task's CNode
start at index 1: index 0 is the park slot (§3.3). A control object exists once. The capabilities the kernel
makes at boot have nothing above them in the derivation tree. Those to untyped memory
stay in a boot-made CNode (§3.3); the others (control objects, the root CNode's own
capability) may be moved anywhere, and losing one, the root CNode's included, is the
root task's own loss.
Nothing makes another, so a root task that deletes its last capability to one has
lost that authority for good.

**Device memory that holds data.** A device frame is not zeroed, because the kernel
must not write to device registers. But some device memory is plain storage: video
memory and framebuffers, a controller's memory buffer. What one driver cell left
there is readable by the next holder. The rule is the root task's, since only it
hands out device untyped memory: **device memory goes to a new holder only after the
device has been reset**, and where a reset does not clear the memory (video memory
on most GPUs) the driver cell that takes it over clears it before it serves any
client. The same holds inside a driver that serves several personas: the GPU driver
clears a buffer before it gives it to another client, as it would on any system
(drivers spec). The kernel cannot check this; it is in the trusted-base table of the
system spec against the root task and each such driver (review finding C18-2).

### 3.3 Deletion and revocation

The rules below are fixed by the executable model in `columen/model`, which is the
normative statement of them; the kernel is checked against it
([columen-engineering.md](columen-engineering.md) §4).

- **The derivation tree.** Every capability is a node. A copy or mint is a child of its
  source; an object made by `Retype` is a child of the untyped capability used. A child
  is always either a copy of its parent with the same or fewer rights, or an object made
  from the untyped memory its parent names.
- **Links without a parent pointer.** A slot stores its first and last child, its next
  and previous sibling, and two bits: the first child's `prev` and the last child's
  `next` point at the parent instead. No other slot knows its parent. Moving a
  capability, and passing *all* of a deleted capability's children to its parent, then
  touch a constant number of slots however many children there are. (With only one end
  of the list, passing children up was one step per child, and a cell could make someone
  else's delete as slow as it liked by making copies. Review finding C1-1, second half.)
- **`Copy`, `Mint` and `Move` are constant-time, and `Retype` is bounded** (by the
  zeroing rule below). None of them does work left over by anyone else.
- **Every object has a header, taken from the same untyped object.** What the kernel
  keeps about an object (kind, size, counts, birth stamp) cannot be in the object:
  a frame's memory is the user's and a page table's is the processor's. `Retype`
  places objects upward from the untyped object's start, each aligned to its size,
  and their headers, 64 bytes each, downward from its end; it returns `NoMemory`
  when the two would meet. The headers one call writes (at most eight) are part of
  what that call zeroes. So an untyped object of `2^n` bytes never yields one
  object of `2^n` bytes: a 2 MiB frame needs at least 4 MiB of untyped memory, the
  rest serving smaller objects. Headers come back with everything else, when the
  untyped object's last child is gone. Device frames have no header (§3.2). In the
  model: `Obj.headers`, charged by `retype`, with the invariant that objects and
  headers stay apart; the placement arithmetic with headers is proved for all
  inputs (`columen/proofs/untyped.rs`).
- **Everything `Retype` makes is zeroed in that call.** Kernel objects and frames
  start as zeros; what the memory held before, another cell's data or the remains of
  a CNode or a thread's registers, is never readable through a new object. The two
  exceptions carry no contents: a smaller untyped object is not zeroed (it cannot be
  read or mapped, and what is later made from it is zeroed then), and a device frame
  is device memory, which the kernel does not write. So that the zeroing is a
  bounded step, **one `Retype` call makes at most one large page (2 MiB) of objects
  other than untyped ones** and returns `BadArgument` for more; whoever wants more
  calls again. Zeroing 2 MiB with the lock held took 0.20 to 0.25 ms under KVM, and
  with one lock every other core entering the kernel waited that long (review
  findings C18-3, C-T-11). So **one call zeroes at most one step of 64 KiB** and
  answers `Preempted` until all that the objects need is zero; what it zeroed is
  the untyped object's and stays (§3.4a). In the model every object carries a
  "was zeroed" mark, set only by `Retype`, and an invariant says every live object
  other than an untyped one has it (review finding C17-1: nothing said who clears
  memory before it is reused, and with large frames it could no longer be assumed
  to be a 4 KiB step).
- **`Delete`** removes one capability. Copies made from it pass to its parent, in one
  step. If it was the last capability to its object, the object is destroyed. One
  exception: a frame that an unanswered invalidation still names (§5.5) stays, with
  no capability, until that invalidation has been answered, and is destroyed then.
- **An untyped capability takes with it what was made through it.** Deleting an untyped
  capability that could make objects deletes its descendants, as a revoke does. So an
  object always hangs under a capability to the untyped object it was made from, and
  revoking that capability finds it. (Before, the objects passed to the capability
  above, where a revoke of their own untyped missed them. Review finding C1-3b.)
- **`Revoke`** deletes every descendant of a capability. Three rules make it safe:
  - *Leaves first, and nothing moves.* A step removes one descendant that has nothing
    beneath it. A capability never goes before what was derived from it, and whatever
    is left if the revoke stops early hangs exactly where it did. So a holder further
    down can always revoke exactly what it delegated, whatever happens above it.
    (Review finding C2-1: the first fix pulled capabilities up as it went, and a revoke
    lower down could then report completion while one of its capabilities lived on.)
  - *The work only shrinks.* From the moment a revoke begins until it ends, nothing can
    be derived, by anyone, from the object or from anything made from that object's
    memory, and nothing can be put into a CNode made from that memory: `Copy`, `Mint`,
    `Retype` and `Move` return `RevokeInProgress`. The kernel keeps a count of revokes
    in progress on each object and checks the object and the untyped objects it was
    made from, at most 36 of them. (Review findings C1-1 and C2-3: a cell being
    reclaimed could keep its own reclaim from finishing.)
  - *Bounded depth.* To find the next leaf the kernel walks down from the revoked
    capability. A capability can therefore be at most **64 derivations** from the top
    of its tree; a deeper `Copy`, `Mint`, `Retype` or `Thread.SetSpace` (which makes a copy, below) returns `TooDeep`. The count is an
    upper bound kept in the capability: it is one more than the source's, and it is not
    lowered when capabilities in between are deleted, which is what keeps `Delete`
    constant-time. `Move` does not add to it. So a capability handed on by copying and
    deleting the original, 64 times over, has to be fetched fresh from its origin; hand
    such things on with `Move`. **A capability sent in a message that the sender gives
    away is moved, not copied** (a frame capability with a mapping is unmapped first,
    or the receiver would control a mapping in the sender's address space), so passing something along a chain of services costs
    no depth; only a sender that keeps its own makes a copy, one level down. As a
    budget: the memory manager's master is at depth 2 or 3, each layer that delegates
    and wants to revoke later uses one level, and nothing in the system design has
    more than about ten such layers (review finding C3-4).
- **Stopping the other holders is the owner's right.** A revoke stops every holder of
  the object deriving from it while it runs. So:
  - `Revoke` needs the **Revoke right**, and so does `Retype` (whoever can make objects
    from memory can take them back). An untyped capability without the right can only
    be copied and deleted, and nothing ever hangs beneath it that a delete would have
    to take along.
  - `Mint` and `Copy` never pass the Revoke right on, whatever mask the caller wrote:
    a capability handed to someone else is not, by a slip in a mask, the right to stop
    everyone using the object. Keeping it takes a method of its own, `CopyOwner`,
    which exists to make a co-owner on purpose. (Review finding C3-1: with a mask that
    could ask for it, one careless `Copy` with "all rights" gave it away.)
  - The mark costs a step before it goes up, so there is no free way to raise it.
  - **A revoke belongs to one thread and one slot, and is given up when that thread
    can no longer be relied on to finish it.** The kernel records, in the thread, the
    slot of its revoke in progress. The revoke is given up when the thread is
    suspended or destroyed, when it loses its SchedContext (unbound, or the
    SchedContext destroyed), when it starts a revoke through another slot (a thread
    has at most one), and when the slot itself goes (below). What it deleted stays
    deleted, the rest is untouched, and the other holders carry on. A thread that is
    only preempted or waiting for its next refill keeps its revoke; otherwise the cell
    being reclaimed could undo the work between the revoker's steps. A thread that has
    a budget but is never chosen because others outrank it also keeps it: that is the
    co-owner case below, and the remedy is the same. (Review finding C3-2.) Since
    change set 39 the model has threads (`columen/model/src/threads.rs`): a revoke
    in progress names its thread and the thread its revoke; each way of stopping
    above gives it up in that same step, one hop away, and a second thread that
    calls `Revoke` on the same slot takes the revoke over if its call removed
    something (a call that does no work takes nothing over, C39-4). Emptying the thread's
    SchedContext through `SchedControl` counts as losing it.
  - **A thread holds a capability to its address space, inside the thread.**
    `SetSpace` needs write on the thread and read and write on the address space
    (what runs there reads and writes it), and puts a copy of the capability it
    was given, without the owner's right, into a slot of the thread that no slot
    address reaches. The copy is a child of that capability in the derivation
    tree. So the right to run in a space is withdrawn like any other: revoke the
    capability it came through, or the space, or the memory beneath, and the
    thread's copy goes with the rest. The space lives while a thread holds it,
    whoever else lets go (review finding C29-1). A thread without the capability
    has nowhere to return to: it gives up its revoke in the step that takes the
    capability away, and is suspended when it is next about to run, with a fault
    to its fault endpoint if it has one. **This, the root slot below, the message buffer's (§6.1.3) and the
    fault endpoint's (§4.3a) are a thread's capability slots outside a CNode.** In the kernel it is a field of the thread and a real entry of the
    derivation tree, with its links, so that a revoke's walk reaches it; `Retype`
    zeroes it with the rest of the thread, so a thread made in reused memory never
    starts with a stale entry. Deleting the thread's last capability removes that
    copy in the same step, and with it the address space if it was the last
    capability to it: bounded, since destroying a space only takes its top table
    out (§3.6). **Deleting every other capability to an address space does not
    reclaim it while threads run in it; `Revoke` does.** The memory manager
    reclaims spaces by revoking, never by deleting. (A first version, change set 39, had the
    thread only name the space object. A holder whose copy was revoked then went
    on running inside the owner's space: review finding C39-2, the lesson of C7-1
    again. Authority gained through a capability goes when the capability goes.)
  - **A thread holds a capability to its root CNode the same way.** `SetRoot`
    puts a child copy of the CNode capability it is given, without the owner's
    right, into a second slot of the thread. Every slot address the thread gives
    (§4.2) starts from the CNode that copy names; a thread without it can name
    nothing, and its calls that name a slot return `NotConfigured`. A thread
    reaches every slot of its root CNode for every purpose, so `SetRoot` needs
    what that is worth through a CNode capability: read, write and the owner's
    right (and write on the thread). The reach is withdrawn like any other:
    revoke the capability it came through and the thread's copy goes, in that
    step ending a revoke or a wait the thread is in (§6.1.2; review findings
    C46-1, C47-1). **The thread's copy can come to be the last capability to
    the CNode**, when every other holder deletes its own. The CNode then lives
    as long as the thread, and removing the copy is the destruction of a CNode,
    which takes steps (zombies, below). So three things are done in steps and paid by
    whoever began them: `SetRoot` over such a root returns `Preempted` until the
    old CNode is gone, the thread having no root meanwhile, and `Preempted` once
    more from the call that removes the last of it: the call made again finds
    the thread's slot empty and sets the new root in one step, after checking
    everything that could refuse it. So a `SetRoot` that is refused has changed
    nothing, and the kernel never has to undo a destruction, which it could not
    (finding C-K3-1, found when the rule was written as kernel code: the model
    had tried the whole call on a copy of its state); a revoke from above
    leaves the zombie in the thread's slot and finishes it like any other; and
    **a thread that loses its last capability while it holds such a root is
    destroyed in steps, like a CNode**: in the first step it stops being a
    thread (out of its queue, its SchedContext, its address space and its
    revoke), the capability to it stays as a zombie, and the rest of the delete
    or revoke empties the CNode. The two slots of the thread itself, once
    empty, are passed over in the step that finds them, so a thread whose root
    has gone takes no step more than its root did. With another capability to
    the CNode left, deleting the thread is one step as before. A thread and its root CNode can
    hold the last capability to each other; nobody can name either then, and
    both go when the memory they were made from is revoked, which is how memory
    is reclaimed in any case. A thread that gives up a root CNode holding the
    last capability to itself is destroyed with it, and the call made again
    finds no thread. **A destruction its caller
    left unfinished** (the caller died, or lost its root, part way) is finished
    only by a revoke from above. A cell can strand memory of its own this way;
    it is the cell's memory, and the memory manager gets it back by revoking,
    as always. **Known limit of v1**: a root is all or nothing. There is no
    restricted root (a read-only capability space for a sandboxed thread); if
    one is wanted, `SetRoot` would pass on the rights it was given and every
    first-level lookup would consult them as the second lookup does (§4.2;
    review note C48-1).
    Among several cores, taking that capability from a thread that is running
    elsewhere is a removal with a record (§5.5).
  - **The capability being revoked through cannot be moved** until the revoke is over
    or given up: `Move` returns `RevokeInProgress`. The kernel's record names the slot.
  - **Destroying the CNode that holds that slot ends the revoke.** The revoker's next
    call fails with `InvalidSlot`, and that is how it learns: the revoke did not
    finish, and what was left is where it was. A manager that must know its revoke
    finished keeps the capability it revokes through in a CNode nobody else can
    destroy (review finding C3-3).
  - Deleting a capability that is being revoked ends that revoke and passes what is
    left to its parent. (If it finished the revoke instead, a cell could mark a
    capability with a million copies beneath it, hand it to a victim, and make the
    victim's delete pay for them.)
  (Review finding C2-2: with the first fix, a client could stop a server minting, and a
  holder of an untyped copy could stop the owner, both for nothing.)
  What is left: holders who were each given the Revoke right on the same object are
  co-owners and can hold each other up for as long as their revoking thread is neither
  finished nor stopped. **Do not give two parties that do not trust each other the
  Revoke right on one object; retype a child untyped for each.** Whoever holds a
  capability above can always end it by revoking or deleting from there.
- **One count per object.** Each object records how many capabilities name it, so the
  kernel knows when the last one goes. Revision 2 said "no reference counts"; that is
  corrected. The count is bounded by the number of slots and is checked by the
  invariants. Memory still returns only through the untyped object it came from, which
  starts again from empty when the last object made from it is gone.
- **Whoever destroys pays (zombies).** Destroying a CNode means removing every
  capability in it. When the last capability to a CNode is deleted it stays in its slot
  as a **zombie**: it cannot be used, copied or moved, the CNode's slots can no longer
  be named, and the slot stays occupied. The work is done only by whoever deletes that
  slot again or revokes above it, in preemptible steps charged to that caller. A CNode
  found dying inside another dying CNode joins that destruction if it was made from the same untyped object, and is set aside otherwise (below). (Before, pending
  destruction sat in one kernel-wide queue that every caller had to drain first, so one
  cell could make every other cell pay for its deletes. Review finding C1-2.)
- **Every step is constant-time.** `Delete` and `Revoke` are sequences of O(1) steps
  with a preemption point between any two, and the invariants hold at every one. A
  preempted call is simply made again.

Limits, stated so nobody assumes otherwise:

- **How long a revoke takes.** Its steps are bounded by what is tied to the revoked
  capability: its descendants, the CNodes made from the revoked memory with everything
  in them, and every object whose only capabilities are stored there. Nothing derived
  from the revoked object can be added, and nothing can be put into those CNodes. But a
  holder can still add to an object of its *own* that it had already tied to them (a
  CNode made from other memory whose only capability sits in a doomed CNode), up to the
  memory it owns. That work destroys the holder's own objects and is finite. A manager
  that wants a hard bound stops the cell's threads before it revokes (review finding
  C2-3).
- A revoke reclaims what was made through the revoked capability and its descendants,
  not what was made through a *sibling* copy of it. To be sure of reclaiming an untyped
  object, revoke the capability the copies were made from. The memory manager keeps that
  one (review finding C1-4).
- A destruction whose deleter stops stays unfinished: the zombie keeps its slot and
  the objects named from inside the CNode stay alive. It cannot be given up the way a
  revoke can. Whoever holds a capability above finishes it by revoking (review finding
  C2-8).
- A cell that revokes or deletes the capabilities it reaches its own CSpace through can
  leave a destruction unfinished that it can no longer name. Same remedy.
- **Nothing others do adds to a revoke in progress.** Measured in rounds of
  one unit of budget, what a revoke has left never grows by a step of another
  party beyond a constant. Two rules make it so (review findings C50-4 and
  C50-5). (1) Nobody begins to wait at an endpoint whose memory is being taken
  back: `Call` and `Recv` there return `RevokeInProgress` (§6.1.2), so the
  number of threads to wake only falls. (2) A destruction finishes only what
  was made from the same memory as its root, next point.
- **A destruction finishes only what was made from the same untyped object as
  its root; the rest is set aside.** Without this a cell could build trees of
  CNodes from one range of memory, hang them by their last capability in a
  CNode or a thread made from another range, and have whoever takes the
  second range back, the memory manager, pay a step for every slot of the
  first. So when a destruction meets, in a slot it is emptying, the zombie of
  an object made from other memory (a CNode, an endpoint with waiters, a
  thread that holds the last capability to its root), it does not take that
  destruction in. It moves the zombie, in one step, to the object's own
  **park slot**: a slot nobody can name, the first slot of a CNode (so a CNode
  of 2^n slots has 2^n - 1 usable ones, and index 0 names no slot), the first
  slot of a thread (whose memory begins with three slots: this one, the one
  for its address space and the one for its root CNode; no name reaches any of
  them), or a slot kept for it in an endpoint. The zombie keeps its place in the
  derivation tree, so a revoke of the memory the object was made from, or of
  anything above it, finds it and finishes it, at its own cost. Nothing else
  can. The same holds for an untyped capability with the owner's right found
  in a dying CNode: what was made through it is taken back only when its
  memory is the root's own or lies within it; otherwise the capability is
  dropped as a copy would be, and what was made through it passes to the
  capability it came from, where a revoke of that memory finds it. If it was
  the only capability to its untyped object, that object stays, with no
  capability, for as long as anything made from it does, and goes with the
  last of it; until then its objects hang below the capability the untyped
  object itself was made through. A capability to untyped memory that the
  kernel made at boot has nothing above it to hand them to, so it never gets
  into such a CNode: `Move` of it into a CNode that was made from memory is
  refused (`BadArgument`), and its holder hands on an owner's copy instead
  (review finding C-L1). The rule
  is the same for `Delete` and `Revoke`. "Same untyped object" and not "same
  range above" so that every object a destruction has taken in lies under
  every untyped object its root lies under: a revoke of memory then always
  finds the root of any destruction that holds objects of that memory, and
  when it returns the memory is whole. (Before, a destruction that one cell
  began and left could hold another range's CNode where no revoke of that
  range found it.) What this costs: a cell that deletes a tree built from
  several untyped objects leaves the foreign parts dead and unreachable until
  it revokes those; threads waiting at an endpoint that is set aside go on
  waiting until its memory is revoked or their own wait is ended. That gives
  a server no power it lacked (it can leave its callers unanswered anyway),
  and the clients' remedy is the same in both cases: the timeout every
  blocking trap takes (§4.1). The kernel
  tells nobody that something was set aside: the memory manager gets stranded
  memory back only by revoking the untyped capability it lent, and it takes a
  cell's memory back with one revoke, of the capability all of that cell's
  memory was made through, so that nothing of the cell is "other memory" to
  that revoke and nothing of it is left set aside (review of step K4). **Every path
  that takes a slot index refuses index 0** with `InvalidSlot`: the first
  lookup and the second lookup of a slot address, the restart of a preempted
  `Delete` or `Revoke`, the slots named to receive capabilities, the
  destinations of `Retype`, and the CNode given to `SetRoot` when its
  capability is looked up. Modelled in `tree.rs` (`park`), tests in
  `tests/park.rs`; the model keeps the park slot beside a CNode's slots, so a
  model index is the kernel's index minus one.
- CNodes that hold each other's only capabilities and are reachable from nowhere are
  not collected; they go when the untyped they were made from is revoked.

### 3.4 Who owns shared memory

Revocation and sharing only fit together under one rule, enforced by how the system is
built rather than by the kernel: **ordinary cells never hold untyped memory for data
pages.** The memory manager retypes all data frames and hands out capabilities derived
from its own. A cell that seals a frame and shares it does not become the ancestor of the
other holders' capabilities: the memory manager or the store mints each sharer's
capability from the master. So one cell exiting or revoking its copy never takes memory
away from another. Only the memory manager can reclaim a shared page, and it does so
through the paging protocol (system spec §4). Cells hold untyped only in a small, fixed
allowance for their own kernel objects (threads, page tables, reply objects).

### 3.4a Zeroing in bounded steps: a design note (2026-12-26; design reviewed, built, the build not reviewed)

Today one `Retype` zeroes everything it makes with the lock held, up to 2 MiB,
which is the longest hold a program can cause: 0.20 to 0.25 ms under KVM (§8,
review finding C-T-11). This note replaces that with steps of a fixed size. It
changes one thing a caller sees: **`Retype` may answer `Preempted`, and the
caller repeats the same call.**

**The rule.** An untyped object keeps one more number beside its watermark:
**clean**, with `watermark <= clean`, and every byte from the watermark up to
clean is zero. It belongs to the untyped object, never to a caller or a thread.
A `Retype` first makes every check it makes today (rights, the slots, the
depth, room for the objects and their headers) and refuses as today. Then, with
`end` the end of the objects it would place:

1. If clean is below `end`, it zeroes from clean upward, at most **one step**
   (`ZERO_STEP` bytes, proposed 64 KiB) and moves clean.
2. If clean has reached `end`, it finishes in the same call as it does today:
   headers written (at most 512 bytes, zeroed there), watermark moved to `end`,
   capabilities placed.
3. Otherwise it answers `Preempted`. Nothing else has changed: no object, no
   header, no capability, no watermark move, no memory tied to anyone.

So a call holds the lock for one step of zeroing plus what a small `Retype`
costs today, whatever is asked for.

**What the reviewer said it would attack, answered.**

- *Every `Preempted` leaves progress that cannot be undone (CS23).* Each one
  has moved clean up by a whole step, and nothing moves clean down but the
  untyped object's own reset (below). The measure is `limit - clean`: it falls
  by a step with each `Preempted`, so the calls on one untyped object that can
  answer `Preempted` between two resets are at most its size divided by the
  step, whoever makes them and in whatever order.
- *No capability to a partly zeroed object ever exists.* The object is born
  only when the last byte is zero, in the call that finds it so. Until then
  there is no object at all, only a number in the untyped object; the model's
  "was zeroed" mark and its invariant stay as they are.
- *A `Revoke` or `Delete` of the untyped object in the middle.* There is
  nothing to join, end or come back to, because the zeroing is no one's: it
  made no object and holds no thread. A revoke finds what it finds today. A
  `Retype` on memory under a revoke is refused `RevokeInProgress` at entry, as
  today, before it zeroes anything (CS27: no call waits for a zeroing).
- *Two callers on one untyped object.* The clean memory is the untyped
  object's. Whoever calls next continues from clean, and whoever's call first
  finds enough takes it; one caller's steps can end up in another's object.
  Both hold the right to write and the right to revoke on the same memory, so either could have used
  it all anyway, and a holder that wants its own gives each party a smaller
  untyped object. No caller can move clean down, so none can make another's
  zeroing start again; a caller that keeps taking the clean memory in small
  objects is using the memory up, and the other ends with `NoMemory` after a
  bounded number of calls.
- *Bytes per locked step, and DMA.* One step, `ZERO_STEP`, a constant of the
  ABI; from the measured 2 MiB it should be 6 to 8 microseconds at 64 KiB,
  and it is measured under KVM before the step closes, with the bare machine's
  owed as before. Memory between the watermark and the untyped object's end is
  in no object, so no frame names it, and only a frame can be mapped, for a
  processor or for a device. Memory comes back below the watermark only by
  the reset, which already waits until every record of a mapping made from
  that memory is answered, the IOMMU's included (`held_within`). So nothing
  can write clean memory but the kernel's own zeroing, from the moment it is
  zeroed to the moment an object is born there.

**The reset.** When an untyped object's last child goes and its watermark
returns to zero, clean returns to zero in the same step, by the same function:
that memory held objects. This is the one place the rule can leak another
cell's data, a clean left standing over memory that was used, so it is an
invariant of the model (`watermark <= clean <= the headers' floor`, and a reset
sets both) and the first planted fault of the tests.

**The gap.** A new object is placed at the next multiple of its size, so there
can be a gap between the watermark and its start. This note zeroes the gap too,
because then clean is one number that every request can use and nothing ever
discards it. The cost is at most the size of the object again (a 2 MiB frame
after a small object: up to 4 MiB of zeroing, in steps). The other design, a
clean range that starts at the object, zeroes less but must throw the range
away when a request of another size comes, and that is exactly the reset by
another caller the reviewer asked to rule out.

**What is not zeroed stays so.** A smaller untyped object is not zeroed and
starts with clean equal to its own watermark, zero; the parent's clean is
moved up to its new watermark if it was below. Device memory is never zeroed
and has no clean.

**How it is checked.** Model: `clean` on the untyped object, `Retype`
answering `Preempted`, the invariant above, the measure falling on every
`Preempted` in the joined model's enumeration. Lockstep: clean compared after
every step, and the harness reads the kernel's memory: every byte from the
watermark to clean of every untyped object is zero after every step, and every
new object's body is zero at birth; walks with two callers on one untyped
object, with a revoke and with a last child's delete between the steps.
Planted faults: clean left standing at the reset; a step that moves clean
without zeroing; an object born one step early; clean moved down by a request
of another size. Kernel: the root image's library repeats `Retype` on
`Preempted`, and the test image counts the answers for a 2 MiB frame (32, or
more with a gap) and measures the longest hold again.

**The review's answers (2026-12-26).** The gap is zeroed: one number nobody
discards is worth the cost. `Preempted` for every step, 32 calls for a 2 MiB
frame: it bounds the time under the lock and the caller's own budget pays for
its zeroing. 64 KiB, measured under KVM before the step closes. To be built
in, and built: a smaller untyped object is born with nothing clean, never
with its size (finding C-Z-1); device memory never takes this path and has
no clean memory; clean is real state of the model and is compared with the
kernel's memory, read; a `Preempted` that zeroed nothing is a planted fault
the tests must find; the reset of a smaller untyped object returns its
numbers alone. For arm64, later: zeroed memory is to be cleaned to the point
of coherency before it can be a device's target (hardware layer spec, the
real machine's list).

**As built (2026-12-26).** As above, with three things the note did not say.
*Where clean is kept:* in the untyped object's header beside the watermark,
as the bytes clean beyond it, in 23 bits; it is never more than the gap and
the object of one call, under 4 MiB, which the model holds as an invariant.
The reset writes the word whole, so there is no way to return the watermark
and leave clean standing. *The calls that make an object and do more*
(`IommuControl.MakeDomain`, `IrqControl.IssueHandler`) make one object so
small that one step covers its gap and itself (asserted at compile time), and
never answer `Preempted`. *What one entry zeroes:* the step, and the header
and slot of what it makes; the test image says the most any entry from the
program had the kernel zero, 65,728 bytes with a 2 MiB frame retyped in 32 to
63 calls, and the boot test holds it to that. The kernel's own building of
the first cell repeats the call like any caller. The placement arithmetic and
its proof are unchanged. The worst hold a program can cause is to be measured
again under KVM (§8).

**Clean gives way to headers (found 2026-12-26 while writing the proof; the
note above did not have it).** Headers are taken from the untyped object's far
end, and memory zeroed ahead for a larger object can reach up to where the
next headers go. A call that then makes more objects than that one would have
writes its headers into memory called clean. So when objects are made, clean
is cut back to where the headers now begin: `clean = max(end, min(clean, size
- headers))`. This is the second thing that moves clean down, by at most the
512 bytes of one call's headers, and only in a call that makes objects, so the
bound on `Preempted` answers stands with that much added per call that makes
something. As first built the model's invariant could be broken this way (no
byte of another cell's was readable: objects end below the headers whatever
clean says). Tests in the model and the lockstep run, and it is one of the
facts `columen/proofs/clean.rs` proves: the encoding of the two numbers in one
word, and that a step, the making of objects and the reset each keep
`watermark <= clean`, clean below the headers, and clean less than 4 MiB
ahead. The review's three Lows on the build are closed with it: the field's
width is tied to the largest call at compile time and a pair that does not
fit is refused where it is stored; a written test resets memory with clean
standing over 400 times; the proof.

### 3.4b Taking memory back: what still names an object that is gone

As built, 2026-12-27 (asked by the memory manager's design, review finding
C-MM-1). A holder of an untyped capability lends the range, ends everything made
from it with one `Revoke` of that capability, and lends it again. Every
capability to an object of the range descends from the revoked one, so none is
left. This section is about what is **not** such a capability and names an object
of the range from outside. One rule covers all of it: **a link that is not a
capability is cut when the last capability to its object goes, or it carries the
object's birth stamp and is compared where it is used.** A stamp is a count that
never repeats, so an object made later in the same place is not the one named.

| What names it | What happens when the object goes |
|---|---|
| A ticket names a frame; a bound grant names an address space | Stamp, compared at `Map`: `NoRights`. The dead ticket stays in its slot, good for nothing; its holder deletes it. A mapping that is run goes with the frame's capability |
| The trap page of an address space names a frame | Stamp, compared at `Map`. The registration is for the life of the space: no other frame is ever mapped in its place, so **the space can make no call again**. Trap pages do not come from memory that is lent and taken back while the space lives |
| A thread's address space, root CNode, message buffer | The thread holds a child capability in a slot of its own, which the revoke empties. Without a space the thread is stopped when a core would run it; without a root it runs on and its calls answer `NotConfigured`; losing either ends its wait (`Cancelled`). Without a buffer it runs on |
| A thread that waits at an endpoint or a notification | The wait ends (`PeerGone`) |
| A Reply object that holds a caller | The call ends (`PeerGone`). A receiver that named the Reply object when it began to wait is given no caller with it: the name is looked up again at the meeting |
| A caller in the range that an outside Reply object holds, or that waits at an outside endpoint | It is taken off; the Reply object is free |
| A SchedContext bound to a thread, or its reserve | Both sides are cleared: the thread has none |
| A SchedContext lent over calls | Called back first: the first lender's call ends (`Cancelled`), and neither it nor the server has the time |
| A thread's fault endpoint | The thread holds a child capability in a slot of its own, which the revoke empties: its next fault stops it. A report that waits in the queue ends and the thread runs its instruction again; one a handler holds stays with the handler |
| A thread's bound notification | Not a link to an object: a slot address, looked up at each use. Whatever is in the slot then is meant, so whoever refills the slot decides who hears |
| An interrupt handler's notification, and its device | Child capabilities in the handler's own slots. **Without either the handler is bound to nothing, for good**; its entry and vector are free. A notification that a long-lived handler signals does not come from memory that is lent |
| A mapping of a frame, by a processor or a device | Goes with the capability it was made through |
| A page table installed in an outside space | Comes out of it; what was mapped through it is mapped no more |
| Whoever took the caller a Reply object holds | Stamp, compared before the hint is written (§6.2d) |
| The time a server's reserve goes on for (§6.2e), in its thread and in a core's block | Stamp, compared at each charge: nobody owes |
| A DMA domain with a device behind it | The device is attached to nothing and blocked |
| A thread of other memory whose root CNode is of the range | Its zombie is set aside in its own memory (§3.3) and holds nothing of the range |

**When the range is whole.** `Revoke` answers done only when every core and the
IOMMU have answered the record of what it took. After that one thing can keep a
piece of the range: the record of a call that another core has not finished.
`Retype` answers `Busy` then, not `NoMemory`. It ends without the help of any
cell: a core that runs a program is interrupted and answers in the kernel, and
the IOMMU answers a command. The kernel has no answer to hardware that never
answers: the call that waits does not end, and where no other core runs the
machine stops.

Tests (model and kernel side by side, `columen/lockstep/tests/lockstep.rs`):
`no_thread_keeps_a_name_into_memory_that_was_taken_back`,
`no_mapping_or_grant_…`, `no_interrupt_reaches_memory_…`,
`a_range_taken_back_among_cores_is_busy_until_all_have_answered_and_then_whole`.
Each makes the link, takes the range back, checks that all of it can be handed
out, and makes an object of the same kind in the same place. The two slot
addresses are in the random walks of faults and of bound receivers. The set-aside
zombie is in `columen/model/tests/park.rs`.

That the table is whole is checked too: after every step of every walk the harness
reads the kernel's memory word by word, and a word that has the address of the header
of an object that is gone is a fault unless it is at one of the places that keep a
stamp, listed there. A link added later that is neither cut nor stamped fails
those tests. Outside it are names by slot address (the two above), and page tables,
which name bodies and not headers and are walked entry by entry. A core keeps two such
stamped names of its own, whose time it counts and whose it last ran on, and its last
record's; they lead to nothing a cell can use.

### 3.5 Executable memory

- **There is one ExecGrant object**, made at boot. Every right to make memory
  executable is a capability derived from the root task's capability to it, and can be
  revoked from there. A cell cannot make one from its own memory (review finding
  C4-1: in the first model it could, which gave every cell `jit`).
- **Signed code is endorsed, frame by frame.** The verifier cell holds an unbound
  ExecGrant capability. It checks a sealed frame's hash against a signed manifest and
  calls `ExecGrant.Endorse`, which makes an **exec ticket**: a capability derived from
  the verifier's grant that names that one frame object. A read capability to the
  frame plus a ticket for it maps executable in any address space; nothing else does,
  outside the JIT rule below. Because the frame is sealed (§3.6), what was checked is
  what runs.
  - **A capability to the frame alone runs nothing.** A read share of a store block
    stays data unless its holder was also given the ticket. Tickets may be copied
    freely: each vouches for that one verified frame, and stops being good for
    anything when the frame object is gone. The memory manager maps program images
    and serves faults on code pages with the tickets it was given, so the verifier is
    not in the fault path and needs no right on any address space.
  - **Endorsements can be withdrawn, and the code goes with them.** A ticket hangs
    under the grant it was made with, and an executable mapping is tied to the ticket
    that allowed it: one mapping per ticket capability (copy the ticket to map the
    frame again), each recorded in the other. Removing a ticket, by deleting it or by
    a revoke above it, removes its mapping in the same step. So revoking a grant
    unloads everything it vouched for, which is the answer to a compromised signing
    key or a release found to be vulnerable. (Review findings C6-1 and C7-1: first the
    endorsement was a right on the frame capability, which followed every copy and
    could not be taken back; then the tickets went but what was already mapped
    stayed.) The same holds for a JIT's bound grant and what it mapped.
  - **Cost.** One ticket capability per executable mapping would mean one per 4 KiB
    code page per address space, about 2,500 for a 10 MB program (review finding
    C8-1). So a frame can be any power of two (§3.6): a program segment is cut into a
    few power-of-two frames of up to 2 MiB, each sealed, endorsed and mapped as one.
    Segments are aligned to 4 KiB or 64 KiB, not to their size, so a 10 MB text
    segment is about five 2 MiB frames in the middle and up to nine smaller ones at
    each end: **about 20 to 25 tickets per address space**, and a little more for a
    whole program since writable and executable parts never share a frame (review
    finding C17-2 corrected the first estimate of ten). No new kind of ticket is
    needed. The prices:
    - The memory manager must find contiguous, aligned memory for each frame.
      Frames are pinned and the kernel never moves them, so over a long uptime
      fragmentation pushes it back to smaller frames and the ticket count up, in the
      worst case to one per page again. The fallback is always legal; how far it
      goes is measured at M3 with the paging numbers (§16.2).
    - Code is loaded whole before it is sealed, which the verifier needs anyway
      since it hashes all of it.
    - **Address-space layout randomisation loses bits.** A frame is mapped at a
      multiple of its size, in every process that maps it, so an image cut into
      2 MiB frames can be placed only at 2 MiB steps: 9 bits fewer than page
      granularity. That is the limit a large page sets on any system; the cap on
      frame size (§3.6) keeps it there. A loader that wants the full entropy for an
      image uses smaller frames and pays in tickets (review finding C17-3).
    - **A JIT needs one frame and one copy of its bound grant per piece of code it
      switches on its own.** One capability allows one executable mapping, and a
      frame is writable or executable as a whole. So a JIT does not get its whole
      region for one capability, as an earlier text here said: it cuts its code
      cache into chunks (64 KiB to 2 MiB each is typical), each a frame; it fills a
      chunk while that chunk is writable and not executable, then maps it executable,
      and to patch code it either writes a new chunk or takes one chunk out of
      execution for the moment. Threads running code in other chunks are not
      disturbed. The count is the number of chunks, tens to a few hundred for a
      large browser engine, each one slot in the JIT's own CNode (review finding
      C17-4).
  - **Withdrawal per signing key.** The root task keeps, in its own CSpace, one
    owner's copy of the grant (`CopyOwner`) per key or publisher, and gives the
    verifier a plain copy of each. The verifier makes each ticket with the copy for
    the key that signed the frame. Revoking one intermediate removes that key's
    tickets and mappings and leaves the others. **Withdraw by `Revoke`, never by
    `Delete`**: deleting a capability passes what hangs beneath it to its parent
    (§3.3), so deleting the verifier's handle would leave its tickets alive.
    These intermediates never leave the root task; that is what "the root task
    makes no second owner" means.
  - **The unbound grant does not spread.** Only its owner (the root task, holding
    the Revoke right) can copy it; the verifier, which was handed a plain copy, can
    make tickets with it and cannot pass it on. (Review finding C5-1: before, an unbound grant mapped any sealed frame
    executable, any cell can seal its own frame, and any holder could copy the grant
    on, so every copy was a verifier.)
- **Binding makes a new capability.** `ExecGrant.Bind` makes a child capability bound
  to one address space; the capability it was made from, and everyone else's, stay as
  they were. Every copy of a bound capability is bound the same way and none can be
  bound again. `Bind` is the owner's operation (write right and Revoke right), so a
  cell that was handed a grant to use cannot bind one for itself. (Review finding
  C4-2: the first model stored the binding in the shared object, and a holder of a
  copy could take the verifier's grant away and run unchecked code with it.)
- **Generated code (JIT):** a cell whose manifest grants `jit` (Navigator's live-code
  engine, every Peregrinus cell, whether Vaahana's translator runs in it or foreign code runs natively, since that code is unverified either way) receives from the root task an ExecGrant capability **bound to
  its address space**. A bound grant works only there, and there it also allows frames
  that are not sealed, **if the caller's frame capability has the write right**: a
  JIT runs what it could write. (Review finding C5-2: with the read right alone, a
  cell with a read share of someone's frame could map it executable and keep the
  writer out of its own frame.) The kernel enforces one rule on every frame: **a frame mapped
  executable anywhere is mapped writable nowhere**, by a CPU or by a device. A JIT
  writes, unmaps, then maps executable; patching code means flipping back. JIT cells
  are jailed and hold no secrets (system spec §4.6).
- **Code built on the machine:** a development cell whose manifest grants `build` may run
  what it has just compiled, under the same rule and only inside that cell (system spec
  §4.6). Without this exception no compiler or build script could work.

### 3.6 Frames, mappings and sealing

Fixed by the model (`columen/model/src/frames.rs`), like §3.3.

- **A frame is a power of two bytes, from one page to one large page**, chosen at
  `Retype`: 4 KiB to 2 MiB on both first architectures (x86-64, and arm64 with the
  4 KiB granule, the only granule Columen uses). It is mapped whole, at an address
  that is a multiple of its size: a 2 MiB frame is one large-page entry, a smaller
  frame of 2^b bytes is 2^(b-12) entries of one page-table page, at most 256. So
  mapping or unmapping any frame is one bounded step and its invalidation one range.
  Sealing, the counts, tickets and the one-mapping rule apply to the frame as a
  whole. There is no mapping of part of a frame; whoever wants page granularity
  makes page-sized frames.
  - **Why the cap is one large page.** Everything the kernel does to a whole frame
    in one step has to stay bounded: zeroing it at `Retype` (§3.3), writing its
    page-table entries, and on arm64 the cache maintenance below. 2 MiB pages exist
    on every CPU we target, while 1 GiB pages need a CPU feature (`pdpe1gb`) that
    many virtual CPU models hide, and other arm64 granules have other sizes. The
    page size, the smallest and the largest frame are therefore constants of the
    architecture port, in the ABI's per-architecture part, and a `Retype` above the
    largest is refused. An earlier text allowed frames up to 2^38 bytes; review
    findings C17-1, C17-5 and C17-6 showed that none of the three steps is bounded
    at that size. Larger frames (for a GPU heap or a VM's memory) can come back
    later with a preemptible `Retype`; nothing here depends on them.
  - **Instruction caches.** On arm64 the kernel cleans the data cache and
    invalidates the instruction cache over the frame's range each time it makes an
    executable mapping, before the mapping is visible. At most 2 MiB, so bounded;
    measured at M1. Memory can become executable in no other way, so instructions
    left in a cache from what the memory held before are never run.
  - **What large frames are for.** Sealed program images and buffers of a known
    size (rings, DMA buffers, framebuffers). Not anonymous memory: a capability
    names the whole frame, so there is no sharing, protection change, page-out or
    zero-page substitution for part of one. The memory manager backs heaps, stacks
    and the FreeBSD personality's page-granular `mmap` with page-sized frames
    (review finding C17-7).
- **One mapping per capability.** A mapping is made through a frame capability and
  recorded in it: which address space or DMA domain, and with what access (read,
  write, execute). To map a frame twice, copy the capability. So deleting or revoking
  a capability removes its mapping with no search, and "who has this frame mapped" is
  the set of capabilities to it. (Review finding H2: a reverse map from frames to
  mappings was needed and missing.)
- **An executable mapping also names the ticket or bound grant that allowed it**
  (§3.5), and that capability names the mapping; moving either keeps the two tied.
- **Translation tables are objects, and the kernel never makes one on its own.**
  Every table, the top one included, is a `PageTable` object that the owner of the
  address space makes with `Retype` (so it starts as zeros, which is an empty table in every
  format we use) and installs with `AddressSpace.MapTable` or `DMADomain.MapTable`
  at an address and a level: level 1 is the top table, which has no address, and a
  table of level n + 1 goes into the entry for the address in the table of level n
  that a walk from the space reaches. The address must be a user address and the
  first one that entry covers (`BadArgument` otherwise), and the entry must be
  empty (`AlreadyMapped`). An address space with no top table has no
  translations; nothing runs in it. (Earlier text made the root table part of the
  `AddressSpace` object. The model never did, since change set 25, and
  `columen-core` follows the model: one kind of table, one set of rules for every
  level.) `Map` never allocates: where the table for an address
  is missing it returns `NotConfigured`, and the caller installs one and calls
  again. The rules:
  - **A table is not memory to its holder.** No operation maps a `PageTable`, and a
    frame is never accepted as a table. Otherwise a cell would keep a writable
    mapping of its own page table and map anything; or the kernel would take a page
    from untyped memory without `Retype`, and whatever bytes were there would be
    live translations, for a device as well as for a CPU (review finding C18-1).
  - **Only an empty table is installed, and in one place.** The table object counts
    its entries and records where it is installed. `MapTable` needs the write right
    on the address space and on the table, and refuses a table that is installed
    (`AlreadyMapped`) or holds entries (`NotEmpty`).
  - **A pointer to a table is a translation, and removing one is an unmap.** CPUs
    remember where intermediate tables are (the paging-structure caches of x86,
    which are also filled speculatively; the walk caches of arm64), and IOMMUs do
    the same. If the memory of a removed table were made into a frame while one core
    still held such a pointer, that core would walk bytes its attacker chose as a
    page table. So every removal of a table pointer, by `PageTable.Unmap`, by the
    detach below, or of an entry in a root, follows rules 3 and 5 of §5.5 like the
    removal of a mapping: the entry is cleared under the lock, an invalidation that
    covers the walk caches goes to every core (and to the IOMMU for a DMA domain),
    the caller waits for the answers, and **the table's memory is not reused, by
    `Retype` or as a table elsewhere, until all have answered**. That the table was
    empty changes nothing: the pointer to it was cached, not its entries (review
    finding C19-1). This is rule 8 of §5.5, and the lock model enumerates it.
  - **`PageTable.Unmap` takes out an empty table** and returns `NotEmpty` for one
    that still holds entries: unmap what is under it first. Afterwards the table
    can be installed again.
  - **Deleting or revoking the last capability to a table cannot be refused**
    (§3.3), so it detaches the table as it is: one entry cleared in its parent, one
    invalidation of the whole address space (§5.5 rule 7), and the memory is free
    when every core has answered. What was mapped beneath it is no longer reachable.
    The frame capabilities that made those mappings still record them and the
    frames' counts still include them, which errs on the safe side (a frame counted
    as writable cannot be sealed); `Frame.Unmap` clears the record.
  - **A record names the table it wrote into, not a path.** The record of a mapping
    (in the frame capability) or of an installation (in the table object) is the
    table object that holds the entry, that object's generation number, and the
    index of the entry; for an entry in a root the object is the address space or
    DMA domain itself. Every object gets a new generation number when it is made,
    as the model already does for the frames that tickets name. A removal looks at
    that object: if it is gone, or its generation is another (its memory was made
    into something new), the removal clears only its own record. Otherwise the
    entry at that index is the one this capability wrote, because an entry is only
    ever written into an empty place and cleared through its own record; the
    removal clears it, lowers the table's count, and invalidates. No walk from the
    root is involved, so nothing installed later at the same address can be
    mistaken for it: not another table at the same place, and not a new address
    space that happens to reuse the old one's memory (review findings C19-2 and
    C19-5, which broke an earlier rule here that walked from the root and compared
    only the last entry). A table detached from its parent but still alive is
    emptied in the same way, entry by entry, and can then be installed again; until
    then its count keeps it out.
  - **An address-space identifier (ASID, PCID) is given to another address space
    only after a flush by that identifier has been answered by every core.**
  - **Only the user's part of an address space can be changed.** `Map`, `MapTable`
    and `MapBatch` refuse (`BadArgument`) any address outside the user range of the
    architecture. The kernel's own mappings are not reachable through any object:
    on arm64 they hang from a separate root, and on x86-64 the root entries for the
    kernel half are written by the kernel when the address space is made and no
    record ever names them. Otherwise a cell could put its frames at kernel
    addresses, or clear an entry every address space shares (review finding C19-3).
  - **Nothing is mapped in the first 64 KiB.** `Map` and `MapBatch` refuse
    (`BadArgument`) a frame below that address in every address space; a table may
    be installed there, and stays empty there. A null pointer with a small offset
    then faults whoever follows it, the kernel included. Boot also requires and
    checks that the processor refuses kernel access to and execution of user pages
    (SMEP and SMAP on x86-64, PAN and the equivalent on arm64) and that its
    no-execute feature is on, without which the "not executable" bit of every
    entry means nothing (review findings C-K2b-2 and C-K2b-3).
  - **The trap page keeps its address.** For the life of an address space nothing
    else is mapped at the address registered with `SetTrapPage`: a `Map` that
    would cover it with something other than the registered frame, executable, is
    refused (`MappingConflict`). A table goes in empty, so `MapTable` brings
    nothing there. Its mapping can be lost like any other, by deleting the frame's
    capability or a table above it; the address space then has no place to trap
    from and every trap from it is a fault, which harms only itself.
  - **A frame is mapped only where an entry is its size.** A 4 KiB frame goes into
    the lowest level and a 2 MiB frame one level up; `Map` of a frame at a level
    whose entries cover more or less than the frame is refused (`BadArgument`).
    Otherwise a 4 KiB frame entered one level up would be a 2 MiB translation and
    expose the memory that follows it (review finding C37-2). This rule is spec
    text only and is for `columen-core` to enforce and test: the model has no
    addresses, so a table there has a depth but no index, and a frame's size
    cannot be compared with a place in it.
  - **A table someone else holds can keep the one above it from coming out.** The
    holder of the upper table then gets `NotEmpty` from `PageTable.Unmap` and has
    no capability to empty it; the remedy is to delete the upper table and make a
    new one (review finding C37-1).
  - **A large page and a table cannot share a place.** `Map` of a 2 MiB frame where
    a table is installed, and `MapTable` where a 2 MiB mapping is, return
    `AlreadyMapped` (review finding C19-4). A table's level is fixed when it is
    installed, and only the kernel writes its entries, which is why one type serves
    every level.
  - A table for a DMA domain follows the same rules with the IOMMU's invalidation
    in place of the TLB's. Its entries are in the IOMMU's format, which is decided
    when the table is installed: a table goes in only while it is empty, so none of
    its entries is ever read in the other format. A device's addresses are all the
    bits the IOMMU's tables translate (48 with four levels); there is no kernel
    half and no empty first 64 KiB. `Map` refuses (`BadArgument`) the ranges an
    IOMMU does not translate whatever its tables say: on x86-64 the range in which
    a device's write is an interrupt message (`0xFEE0_0000` to `0xFEEF_FFFF`) and,
    with AMD's IOMMU, the bus's own range below 1 TiB (`0xFD_0000_0000` to
    `0xFF_FFFF_FFFF`). A device never executes, so its entries carry a read and a
    write permission and nothing else.

  The capability model has these rules (`map_table`, `unmap_table`, change set 25):
  a table is installed empty, in one place, with the write right on both
  capabilities; `Map` returns `NotConfigured` where no table is; a mapping records
  the table object and its generation, and its removal looks only there; the last
  capability to a table, or to its address space, takes the table out as it is. The
  invariants recount every table's entries from the mapping records in every state.
  Since change set 37 the capability model has two levels: a top table per address
  space or DMA domain and tables installed in it (`map_lower_table`, with the same
  rights as the top table: write on the table and on the space, no capability to
  the table above, since the kernel reaches that by its own walk). An address is
  the table its entry falls in (`map_at`); a mapping there is live only while its
  table is in the top table and the top table in the space. A table comes out
  only when it holds neither mappings nor tables; the last capability to a top
  table, or to its space, cannot be refused, and then every table below is
  installed nowhere, with what it holds, until it has been emptied. The kernel
  does not visit the tables below to say so (512 of them per level): each lower
  table keeps its record of the table above, by object and generation, and that
  record counts only while the table above still has a capability; once it has
  none, the lower table is installed nowhere by that fact alone (review finding
  C37-3). Since change set 52 a table goes in at any level down to the fourth
  (`MAX_TABLE_LEVELS`, the depth of a 48-bit address space and a constant of the
  architecture port: version 1 runs with five-level paging (LA57) off on x86-64
  and with 48-bit virtual addresses on arm64, not 52; `map_table_under`
  names the table the address falls in, and one more level is `BadArgument`). The
  rules look only at what is above and below a table, and where they ask "can a
  walk reach this table" they follow the records upward to the address space or
  DMA domain, through every table on the way, each with a capability and each
  the object the record below it names: a walk bounded by the number of levels
  (review finding C38-2). A table reached from one space takes no table and no
  mapping on behalf of another. The trap page's address, the user range, the
  large-page rule and the frame-size rule remain spec text only. The
  invalidation of table pointers is in the joined model (§5.5), at every level.
  **The memory type of an entry is the kernel's choice**: uncached for a device
  frame, cached for all other memory, set from the frame when the mapping is made
  and recorded in it; `Map` takes no argument for it. In the model the invariants
  compare every mapping's type with its frame, and the joined model does the same
  for every translation a core holds (review finding C30-3). Write-combining for
  a frame buffer would be a third type asked for by the driver; it is not in
  version 0.
- **Three counts per frame**: writable CPU mappings, writable DMA mappings, executable
  mappings. They change only where a mapping is made or removed, and the invariants
  recount them from the capabilities at every step.
- **Writable and executable never together.** A writable mapping is refused while the
  frame is executable anywhere, and the reverse, counting DMA: a device that can
  write a frame is a writer.
- **`Seal` makes a frame read-only for the rest of its life.** It changes the frame
  for every holder, so it is the owner's operation: it needs the write right and the
  Revoke right, which a capability shared by plain `Copy` never has. The memory
  manager hands a cell its own frames with `CopyOwner`; a peer the cell shares a ring
  or buffer with gets a plain copy and cannot seal it under the cell (review finding
  C4-3). It is refused (`MappingConflict`) while any writable mapping exists, CPU or DMA,
  through any capability. After it, no capability to that frame can make a writable
  mapping, whatever its rights; the frame stays sealed until the last capability is
  gone and the memory returns to its untyped. Sealing is a state of the frame, set
  once, not a new object: revision 2 had a separate Sealed object type, which left
  open what happened to the frame capabilities that existed before. (Review finding
  H1: `Seal` had no stated preconditions, and a writable mapping or a DMA mapping
  made earlier would have gone on writing "immutable" content.)
- **A mapping whose address space has been destroyed still counts** until its
  capability is unmapped or deleted. The count can only err towards refusing. So a
  holder who keeps such a capability keeps `Seal` and executable mappings of that
  frame refused; the remedy is the usual one, a revoke from above (review finding
  C4-5).
- **An abandoned destruction keeps its mappings.** A frame capability or a ticket in a
  CNode whose destruction was started and not finished keeps its mapping until that
  slot is cleared. Withdrawing the key, or any revoke from above, still reaches it
  through the derivation tree and removes it (review finding C8-3).
- **The kernel's own writes count.** A frame set as a thread's IPC buffer is written
  by the kernel, so `SetIPCBuffer` counts as a writable CPU mapping for as long as it
  is set: it is refused on a sealed or executable frame, and `Seal` is refused while
  it stands. The kernel writes fault and IPC messages nowhere else. (Review finding
  C4-4. Not in the model until it has threads.)
- **A mapping counts until every core has forgotten it** (§5.5): each count includes
  mappings that were removed from the table and whose invalidation is still pending,
  and `Seal`, a writable `Map` and an executable `Map` wait for those. The capability
  model itself still treats `unmap` as instant; the lock and shootdown model covers
  the window separately, and the two are not joined yet. The IOMMU side of the window
  is not modelled.

## 4. The call set

### 4.1 Traps

| trap | effect | blocks? |
|---|---|---|
| `Call(cap, msg)` | on an endpoint: send and wait for the reply, switching directly to the server; on any other object: invoke a method | until the reply, or the timeout |
| `ReplyRecv(reply, ep, msg)` | answer one call and wait for the next (the server's loop) | yes |
| `Recv(ep, reply, timeout)` | wait for a message, or for the notification bound to the thread; timeout 0 polls | yes |
| `Send(ep, msg)` | deliver a one-way message **only if a receiver is already waiting**; otherwise return `NotReady`. Used for fault replies and hand-offs. Anything that must queue uses a ring (§6.4) | no |
| `Signal(ntfn)` | OR bits into a notification and wake the thread waiting there | no |
| `Wait(ntfn, timeout, hint)` | wait for bits, return and clear them; timeout 0 polls; `hint` is the expected wait, for idle-state choice (§9) | yes |
| `Yield` | give up the rest of the current budget slice | no |

Every blocking trap takes a timeout.

### 4.2 Methods (invoked through `Call`)

| object | methods |
|---|---|
| Untyped | `Retype` |
| CNode | `Copy`, `CopyOwner`, `Mint`, `Move`, `Delete`, `Revoke` |
| Frame | `Map` (into an address space: readable, writable, or executable with a ticket for the frame or an `ExecGrant` bound to that address space), `Unmap` (the mapping made through this capability, whatever its access), `Seal` |
| ExecGrant | `Bind` (makes a capability bound to one address space), `Endorse` (makes an exec ticket for one sealed frame) |
| IommuControl | `MakeDomain` (a DMADomain from untyped memory), `IssueDevice` (the Device of one group of device functions, by the group's number) |
| IrqControl | `IssueHandler` (an IRQHandler for one line or vector, from untyped memory) |
| SchedControl | `Configure` (set the budget, period and core of a SchedContext; the only way time gets into one), `InterruptTime` (what interrupts have cost a core), `SetPriority` (the level and the most that go with a SchedContext, §8.3), `SetSecond` (the SchedContext a thread goes on on when its own is used up, §8.4), `SetNumber` (whom threads work for whose own time it is, §4.3c) |
| IoPorts | `Read` (1, 2 or 4 bytes at a port), `Write` (the same). Every port touched lies in the capability's range (§7.4) |
| AddressSpace | `AssignASID`, `SetTrapPage`, `MapTable` (install an empty `PageTable` at an address and level), `MapBatch` (many frames in one call, for the pager; each entry as `Frame.Map`), `Flush` |
| Thread | `Configure`, `SetSpace` (needs read and write on the address space; `TooDeep` if the copy it makes would be too deep, `RevokeInProgress` as for a copy), `SetIPCBuffer`, `SetFaultEndpoint` (needs the write right on both; `Preempted` while the last capability to the earlier endpoint, if the thread held it, sends its waiters away; §4.3a), `SetTimeoutEndpoint`, `SetPriority` (a level up to the most of a thread that is named beside it, §8.3), `BindSchedContext`, `BindNotification`, `Resume`, `Suspend`, `ReadRegisters`/`WriteRegisters` (both need the owner's right on the Thread capability, with the read right or the write right; there is no separate debug right; `NotReady` for a thread that has been resumed and not suspended since, whose registers are on a core; `BadArgument` for a value no thread may have), `SetRoot` (needs read, write and the owner's right on the CNode capability; ends a wait the thread is in; `Preempted` while the earlier root CNode, if the thread held the last capability to it, is destroyed, and from the call that finishes that; the next call sets the root), `ReadFaults` (needs the read right; two words into the caller's message buffer, §4.3a), `SetReserve` (needs the write right on both; `AlreadyMapped` if the thread has a reserve or the SchedContext is bound, lent or a reserve, §6.2b) |
| SchedContext | `Consumed` (needs the read right; five words into the caller's message buffer, §8.3), `YieldTo`, `Unbind` (take it from the thread it is bound or lent to, §6.2) |
| IRQHandler | `SetNotification`, `Ack`, `SetAffinity`, `SetWake` |
| Reply | `Meeting` (the number of the meeting its caller came by, or 0 if it holds none), `Lost` (how many callers it let go without an answer); both need the read right (§6.2c) |
| DMADomain | `Attach`, `Map`, `Unmap` (returns after the IOTLB invalidation completes), `Detach`, `MapTable` |
| PageTable | `Unmap` (only when empty) |
| Device | `Refused` (what the IOMMU refused the group since the last question), `RefusedAddress` (the last one's address); both need the write right (§7.5) |
| Core | `SetOnline`, `SetIdleLimit`, `SetPerf`, `ReadCounters` |
| Platform | `Suspend`, `SetWakeSource` |
| Update | `Stage`, `Commit`, `Confirm`, `Abandon` |

7 traps and 69 methods: 74 operations in all. The list is the `columen-abi` crate
(`columen/abi`), which also holds the object types, the rights, the error codes and the
message header; its tests compare this table, the traps of §4.1, the object types of
§3.2 and the faults of §4.3 with the crate word for word, so neither changes alone.
The ABI is a draft (version 0) until the first boot milestone. Two errors are
retryable: `Preempted` (a long operation stopped part way, usually because its
step budget ran out; what it did stays done and the same call continues it. It
means "call again, the state has moved forward", not only "the budget ran out":
`SetRoot` answers it from the call that finishes destroying an earlier root,
§3.3) and `Busy` (§5.5).

**Arguments.** A method's capability arguments are slot indices in the caller's CNode,
carried in message words, as in seL4; the kernel looks each one up. The message
header's capability count is only for capabilities *transferred* through an endpoint
(at most 3 per message). A message has at most 240 words after the header: the first
six in registers, the rest in the thread's IPC buffer, one 4 KiB frame. The limit is
sized by `MapBatch`, 119 entries of two words after the word naming the CNode, and is provisional until the pager is
measured at M3. A slot is named by one word (`SlotAddr`): the low half is an index, and the high half
either is all ones, meaning the index is in the thread's own root CNode, or is the
index in the root CNode of a capability to another CNode, in which the low half is
then looked up. That is at most two lookups, never a walk; a CNode deeper than that
is reached by first copying a capability to it into the root CNode. **The capability
used for the second lookup must carry the right for what is done through it**: the
read right to use or copy a capability found there, the write right to put one there
(the destination of `Copy`, `Mint`, `Move` and `Retype`) or delete one (`Delete`),
and both rights to move one out (the source of `Move`), since that is removing and
getting at once, or to `Revoke` through one, since that uses the capability and
reaches every copy made from it in every CNode. A copy that keeps the owner's right
comes out only if the CNode capability carries the owner's right too: a reader of a
directory of services copies the services out, but only the directory's owner gets
a copy it could revoke them with. **A call needs what its effect needs, whatever it
is called**: deleting a capability that carries the owner's right can take back what
was made through it or give up a revoke in progress on it, so it needs read and
write like `Revoke`; moving such a capability out is taking an owner's copy, so it
needs read, write and the owner's right. A capability without the owner's right is
deleted with write alone even if it is the last to its object: whoever put a last
copy into a CNode others may write gave the object away. A `Delete` called again on
a CNode capability whose destruction has begun needs write alone, on purpose: the
destruction was decided, with the rights that took, by whoever began it; continuing
only finishes it, at the continuer's cost. These rights do not reach further down: a
capability to a second CNode copied out of the first keeps its own rights, as any
capability does (no "weak" read in version 1; accepted, review of change set 31).
Otherwise a holder of a read-only capability to a
shared CNode could fill or empty it, and a holder of a write-only one, a drop box,
could take out what it may not copy out (review finding C16-1). In the model this is
`State::resolve` with six kinds of reach, the rule for capabilities that carry the owner's right, and the `_at` forms of the seven capability-space operations
(`addr.rs`); a test runs every two calls of a cell for every set of rights on its
CNode capability and checks on the result, not on the model's own decision, that
without the write right the shared CNode is unchanged, without the read right the
cell gained no object from it, without the owner's right no owner's copy came out,
and without both read and write nothing made through a capability there was taken
back and no revoke under way there was ended. A `MapBatch` call
names one CNode in its first word and then has two words per entry: the frame's index
in that CNode in the low half of the first and the index of its ticket or bound grant
in the high half (all ones for none), then the page-aligned address with the access in
its two lowest bits. Reading a thread's registers needs the owner's right like writing
them; a read-only inspector (a crash reporter, a profiler) therefore gets more than it
needs, which is accepted for now (review finding C15-2: `ReadRegisters` could later
ask only for the read right on an owner's copy). **There is one way to map a frame and one to unmap it**
(`Frame.Map`, `Frame.Unmap`), because a mapping is recorded in the capability it was
made through (§3.6); an unmap by address would have nothing to find it by (review
finding C14-4). The kernel's own inconsistency is never an error code: it stops the
kernel (§11). Charter R2's "about 16 system
calls" was wrong by a factor of three and is amended (§19): the rule is a **fixed,
enumerated ABI in which every operation has a model, a proof obligation and a fuzzer
description, and additions need a written case**.

### 4.2a Where a method's arguments are

A method's arguments are the message words after the header, in this order. The table
is `columen_abi::arguments::LAYOUTS`; the kernel reads a call by it, and a test of the
crate compares the two word for word. `on` is what the call does with the slot of the
capability it is made on, and each word is one of: `slot` and a reach, a slot address
looked up with the rights that reach needs through a second CNode (the paragraph above:
`use` read, `place` and `remove` write, `own` read and the owner's right, `revoke` and
`take` read and write); the same `or none`, where the word of all ones names no slot;
`index` and a reach, an index in the CNode the call is made on, reached through that
capability and so with its rights; `slots`, every remaining word a slot, at least one; `rights`, a set of rights with no
other bit set; `value`, a number the method judges. A message with another number of
words, or with capabilities to transfer, is `BadArgument`; so is a ticket or grant
given to `Frame.Map` with an access that is not executable. A CNode method is made
on a capability to the CNode that holds the slot it changes (where a copy or a move
goes, what is deleted or revoked through), and that capability must be one of the
caller's root CNode's: for a slot of the root CNode itself, the root CNode's own
capability there. The capability a method is made on is thus never without meaning:
its rights decide (review finding C-H3d-15). Where a copy or move comes from is a
slot address like any other.
Methods not laid out yet answer `Unsupported`, as does a message longer than the six
words in registers until the IPC buffer is read. `Delete`, `Revoke` and `SetRoot` work
in steps and answer `Preempted` after a number of them that the kernel chooses.
A method that answers with a word puts it in the first message register and sets the
message header to one word; the others leave both as they were. Two do. The answer of
`IRQHandler.Ack` is the counts of the time counter the kernel has spent on that
handler's interrupts, and that of `SchedControl.InterruptTime` what it has spent on all
interrupts on the core named, which needs the read right on the control and no more
(a service that watches a core's time holds a copy that cannot hand time out; review
finding C-B-6). Both count from where the kernel's lock is taken, never
the wait for it (which is what other cores did, and would tell a driver of them), only
grow, and wrap.

| method | on | words |
|---|---|---|
| `Untyped.Retype` | `use` | `value` the object type, `value` the size in bits, `slots place` where the new capabilities go |
| `Frame.Map` | `use` | `slot use` the address space, `value` the address, with the access in its two lowest bits, `slot use or none` the ticket or bound grant of an executable mapping |
| `Frame.Unmap` | `use` | none |
| `Frame.Seal` | `use` | none |
| `AddressSpace.AssignASID` | | not laid out yet |
| `AddressSpace.SetTrapPage` | `use` | `slot use` the frame, `value` the offset of the dispatch stub in it, or all ones for none |
| `AddressSpace.MapTable` | `use` | `slot use` the table, `value` the address, `value` the level |
| `AddressSpace.MapBatch` | | not laid out yet |
| `AddressSpace.Flush` | | not laid out yet |
| `Thread.Configure` | | not laid out yet |
| `Thread.SetSpace` | `use` | `slot use` the address space |
| `Thread.SetIPCBuffer` | `use` | `slot use` the frame (§6.1.3) |
| `Thread.SetFaultEndpoint` | `use` | `slot use or none` the endpoint capability its faults are reported through a copy of (§4.3a) |
| `Thread.SetTimeoutEndpoint` | | not laid out yet |
| `Thread.SetPriority` | `use` | `value` the level, `slot use` a thread whose most bounds it (§8.3) |
| `Thread.BindSchedContext` | `use` | `slot use` the SchedContext |
| `Thread.BindNotification` | `use` | `slot use or none` the notification it listens to while it receives, which needs the read right: the thread gets a copy of its own; it takes effect at the thread's next receive (§6.3a) |
| `Thread.Resume` | `use` | none |
| `Thread.Suspend` | `use` | none |
| `Thread.ReadRegisters` | `use` | none |
| `Thread.WriteRegisters` | `use` | none |
| `Thread.SetRoot` | `use` | `slot use` the CNode |
| `Thread.ReadFaults` | `use` | none |
| `Thread.SetReserve` | `use` | `slot use` the SchedContext, which must have time in it (§6.2b) |
| `SchedContext.Consumed` | `use` | none |
| `SchedContext.YieldTo` | | not laid out yet |
| `SchedContext.Unbind` | `use` | none |
| `Reply.Meeting` | `use` | none |
| `Reply.Lost` | `use` | none |
| `CNode.Copy` | `use` | `slot use` from, `index place` to, `rights` the rights to keep |
| `CNode.CopyOwner` | `use` | `slot own` from, `index place` to, `rights` the rights to keep |
| `CNode.Mint` | `use` | `slot use` from, `index place` to, `rights` the rights to keep, `value` the badge |
| `CNode.Move` | `use` | `slot take` from, `index place` to |
| `CNode.Delete` | `use` | `index remove` the slot |
| `CNode.Revoke` | `use` | `index revoke` the slot |
| `IRQHandler.SetNotification` | `use` | `slot use` the notification; once: a handler that has one answers that it is already bound |
| `IRQHandler.Ack` | `use` | none |
| `IRQHandler.SetAffinity` | | not laid out yet |
| `IRQHandler.SetWake` | | not laid out yet |
| `DMADomain.Attach` | `use` | `slot use` the device |
| `DMADomain.Map` | | not laid out yet |
| `DMADomain.Unmap` | | not laid out yet |
| `DMADomain.Detach` | `use` | `slot use` the device |
| `DMADomain.MapTable` | `use` | `slot use` the table, `value` the address, `value` the level |
| `PageTable.Unmap` | `use` | none |
| `Device.Refused` | `use` | none |
| `Device.RefusedAddress` | `use` | none |
| `Core.SetOnline` | | not laid out yet |
| `Core.SetIdleLimit` | | not laid out yet |
| `Core.SetPerf` | | not laid out yet |
| `Core.ReadCounters` | | not laid out yet |
| `Platform.Suspend` | | not laid out yet |
| `Platform.SetWakeSource` | | not laid out yet |
| `Update.Stage` | | not laid out yet |
| `Update.Commit` | | not laid out yet |
| `Update.Confirm` | | not laid out yet |
| `Update.Abandon` | | not laid out yet |
| `ExecGrant.Bind` | `use` | `slot use` the address space, `slot place` where the bound capability goes |
| `ExecGrant.Endorse` | `use` | `slot use` the sealed frame, `slot place` where its ticket goes |
| `IommuControl.MakeDomain` | `use` | `slot use` the untyped memory, `slot place` where the capability to the domain goes |
| `IommuControl.IssueDevice` | `use` | `value` the number of the group, `slot place` where the capability to its device goes |
| `IrqControl.IssueHandler` | `use` | `slot use` the untyped memory, `slot use` the device, `value` the first entry of the group's table (64: what the IOMMU refuses the group; from 96: the group's lines), `value` how many entries (a power of two up to 32; one for those two), `value` the core, `slot place` where the capability to the handler goes |
| `SchedControl.Configure` | `use` | `slot use` the SchedContext, `value` the budget and `value` the period in counts of the time counter (other words than before are no new budget while a period runs, §8.2; a budget of nought takes the time away, and is refused as already bound for a SchedContext that is a thread's reserve, §6.2b; a budget above its period, or a period above 2^62, is a bad argument; a budget of all ones, which the ABI names ENDLESS, with a period of nought is time without an end: the thread is never preempted and keeps its core until it waits, yields or is stopped, and the kernel counts such contexts for each core), `value` the core the time is on, which is the core its thread runs on; a core there is none of is a bad argument |
| `SchedControl.InterruptTime` | `use` | `value` the core |
| `SchedControl.SetPriority` | `use` | `slot use` the SchedContext, `value` the level, `value` the most, which is no lower and at most 63 (§8.3) |
| `SchedControl.SetSecond` | `use` | `slot use` the first SchedContext, `slot use or none` the second, or none to end the link; both must have time, on one core, and be tied to nothing else (§8.4) |
| `SchedControl.SetNumber` | `use` | `slot use` the SchedContext, `value` the number, 0 for none (§4.3c) |
| `IoPorts.Read` | `use` | `value` the port, `value` how many bytes: 1, 2 or 4 |
| `IoPorts.Write` | `use` | `value` the port, `value` how many bytes, `value` what is written |

### 4.3 Faults are messages

A fault makes the faulting thread wait on its fault endpoint exactly as a `Call` would:
it queues there until a handler receives, so no handler need be waiting. A thread with
no fault endpoint is suspended and stays so until whoever holds its Thread capability
acts. How this is built is §4.3a. A fault inside the handler of last resort (the root task) stops the system with a
crash record, since nothing is left to decide.

Each of these becomes a message, on the thread's **fault endpoint** unless noted:

| fault | when |
|---|---|
| page fault | an access the address space does not allow |
| undefined instruction | an instruction the CPU does not know |
| alignment fault | a misaligned access |
| CFI violation | a control-flow integrity check failed |
| tag mismatch | a memory tag did not match |
| unknown trap number | a trap number that names no trap |
| trap from outside the trap page | a trap instruction elsewhere (§5.2), unless trap dispatch is on |
| breakpoint | a breakpoint, watchpoint or single step |
| arithmetic fault | a division by zero or overflow trap |
| protection fault | a privileged or malformed instruction, or a bad segment or system-register access |
| floating-point fault | an unmasked floating-point or SIMD exception |
| other architecture fault | anything else the CPU raises; the message carries the raw cause |
| timeout | the budget ran out while the thread was serving someone else's call; sent to its **timeout endpoint** (§6.2) |

The kernel never kills anything by policy.

#### 4.3a Faults as messages, as built (2026-12-24)

**Decided (Shankar, 2026-12-27): the report carries no registers.** It stays the five
words below. Whoever handles the fault reads the thread's registers with
`Thread.ReadRegisters`, which asks for the owner's right on the thread's capability: the
report goes to whoever the thread's fault endpoint was set to, which takes only the write
right on the thread, and registers go only to its owner. A page fault's handler needs the address
and the error code and nothing more. Trap dispatch for personalities (§5.2) is designed
apart and may carry registers on its own terms.

Built for the processor's faults and the two faults of a trap; the timeout
endpoint is not part of it. Reviewed as a design before it was built (the
review's answers are at the end).

**The fault endpoint is a capability the thread holds** (review finding C-F-5,
2026-12-27; until then it was a slot address looked up in the thread's root CNode at
each fault). `Thread.SetFaultEndpoint` names a slot of its *caller's*, as
`Thread.SetSpace` does, and needs the write right on the thread and on the endpoint.
The thread gets a copy in a slot of its own that no slot address reaches: a child of
the capability named, with the same badge and the write (send) right only. That badge
is what the handler sees.

- *The faulting cell needs no capability to its handler*, and cannot redirect or
  silence its reports by what it does to its own CNode. Whoever holds the thread with
  the write right can; a supervisor keeps that right.
- *It is withdrawn like any other capability.* Revoking the capability it came from,
  the endpoint or the memory beneath empties the slot. A report that is still in the
  endpoint's queue then ends and the thread runs its instruction again; a report a
  handler already holds stays with that handler until it answers. The thread's next
  fault has nowhere to go and stops it.
- *Setting it ends no wait the thread made itself*, only a fault report of its own
  that is still in the queue. All ones for the slot takes the endpoint away.
- *The endpoint lives while a thread holds it.* If the thread's copy is the last
  capability, taking it away destroys the endpoint and sends away whoever waits
  there, a bounded number of threads in one call: `SetFaultEndpoint` and the deletion
  of the thread answer `Preempted` until that is done. A deleted thread whose endpoint
  came from other memory sets it aside there (§3.3).
- *`Thread.SetRoot` leaves it alone* (until 2026-12-27 it forgot the address, review
  finding C-F-2): a capability means the same in every CNode.

*The kernel's mark says "a fault", never "whose".* Whoever can write a thread and
send to an endpoint can aim the thread's faults there, also at a service's own
endpoint, with the badge of the capability it used. So a handler tells who faulted by
the badge and by nothing else, as for a call.

**What is a fault.** Every entry from a program that is not a trap the ABI knows,
made from the trap page: a processor exception, a trap from outside the trap page,
an unknown trap number. A non-maskable interrupt and a machine check are the
kernel's own and never a thread's fault.

| exception (x86-64 vector) | fault |
|---|---|
| 14 | page fault |
| 6 | undefined instruction |
| 17 | alignment fault |
| 21 | CFI violation |
| 1, 3 | breakpoint |
| 0, 4, 5 | arithmetic fault |
| 10, 11, 12, 13 | protection fault |
| 16, 19 | floating-point fault |
| any other | other architecture fault |

**An interrupt instruction reaches nothing of the kernel's** (review finding
C-F-3). Every gate of the interrupt table is for the kernel's privilege level
only, the breakpoint's too, so an INT n instruction from a program is a protection fault for
every n, with the error code naming the table's entry (n * 8 + 2), and so is
the one-byte breakpoint instruction (error code 26, at the instruction's own address, which is what a
debugger that plants one looks for). No program can make the kernel take its
timer's vector, the vector its cores send each other, or a device's.

Which exceptions a program can cause, on this kernel as it sets the processor up:
0 by a division; 1 by the trap flag; 6; 12 by a stack pointer at no address;
13; 14; 16 and 19 by unmasking floating-point exceptions. Never from a program
in 64-bit mode here: 17 (the kernel insists that alignment checking is off in
CR0, so a program's flag for it does nothing); 3, 4 and 5 (their
instructions are refused or do not exist), 7 (the kernel switches extended
state eagerly), 10 and 11 (no task switch, no segment that is not present), 21
(no shadow stack or branch tracking is turned on), 30. Their kinds are in the
table for completeness.

**The message.** Written by the kernel into the thread object's own message words:
no buffer of the faulting thread is read or needed, and there are no capabilities.

| Word | What |
|---|---|
| header | the label is the fault's number (`columen_abi::Fault`), five words, and the kernel's mark (`columen_abi::FAULT_REPORT`, bit 32) |
| 0 | the instruction's address; for the two faults of a trap, the trap instruction's |
| 1 | the address of a page fault; the number of an unknown trap; otherwise nought, never what an earlier page fault left in the processor |
| 2 | the processor's error code. For a page fault at an address above every program's, a fixed value (`columen_abi::x86_64::OUTSIDE_ERROR`: present, from a program), whatever the access was and whatever the kernel has there (C-F-1) |
| 3 | the processor's vector; nought for the two faults of a trap |
| 4 | how many faults the thread has had, this one included; it stops at the largest number |

**The kernel's mark.** A program chooses the label of its own messages, so a label
alone cannot tell a handler that a fault is real. Bit 32 of the header is the
kernel's: set in a fault message, and a header a program sends with it is refused
at the trap (`BadArgument`). A handler that shares its endpoint with ordinary
callers checks the bit.

**The wait.** The thread leaves its core and waits at the endpoint as a caller
does: in the queue until a receiver meets it, then on that receiver's Reply object.
It has no deadline, sends and takes no capability and no word beyond the
registers'. The receiver is judged at the meeting as for any call. A fault that
finds receivers it must send away and runs out of its budget of steps changes
nothing: the thread runs its instruction again and faults again.

**Every end of that wait writes nothing into the thread's registers.** The thread
did not make a call, so there is no place an answer could go: its registers are
exactly those of the fault, and it runs the instruction again (for a trap: makes
the trap again).

- *The handler answers.* The answer's label and words are dropped. Capabilities in
  it do not move, and the handler is told so as for an answer whose capabilities
  found no room (C-K4-1). A handler that wants the thread to go on elsewhere
  writes its registers before it answers (§4.3b).
- *The wait is cancelled* (`SetSpace`, `SetRoot`, `SetIPCBuffer` on the thread; the
  endpoint or the Reply object goes away; the thread's own capability is revoked or
  set anew while the report is still in the queue). The thread is ready again, untold. Whether
  it faults again is decided afresh.
- *The thread is suspended or destroyed.* As for any waiting thread.

So a handler that does not want the thread to run does not answer, or suspends it.

**Nowhere to report it.** A thread that faults with no fault endpoint (none was
set, or the capability was revoked), or with one whose memory is under a revoke, is stopped as
`Thread.Suspend` stops it, and gives up a revoke of its own. The fault is counted;
its message is not kept. Resumed, it runs the instruction again.

**The handler of last resort.** If the thread the kernel made at boot is stopped
this way, the machine stops with a line on the serial port: nothing is left to
decide. (A root task may give its own first thread an endpoint it serves from
another thread; then the rule never fires.) Any other thread is just stopped.

**Bounds.** A thread has one fault outstanding, because it does not run while it
waits. A thread that faults again each time it is answered costs its handler one
meeting each time, by the handler's own choice to answer, and the count in word 4
shows the loop.

**What the test image keeps.** A test image's program may still say that its next
fault is expected (`columen_abi::test_image::EXPECT`); that is looked at first and
is not in an ordinary image.

**How it is checked.** Model (`State::faulted`, a mark on the two waits of a
call) and kernel core (`Kernel::faulted`) step for step in a walk of three cores
with faults, receives, answers, resumes and a revoke under way, where the
counters for "met from the queue", "met at once", "gone on untold", "stopped"
and "a revoker's fault" must all be above nought; 17 planted faults there, all
found. Host test by the entries (`a_fault_is_a_message_at_the_threads_fault_endpoint`):
each exception to its kind, the two trap faults, the badge of the capability it was set from,
the registers after an answer equal to those of the fault, C-F-1 with four
addresses of the kernel's half and the last address a program has; 9 planted
faults, all found. Boot test on the same core and on another: a thread writes
where nothing is mapped, the root task hears of it, maps a frame, answers, and
the thread's write lands; its undefined instruction is heard of next, never
answered, and the thread suspended; resumed with nowhere to report, it is stopped
and the next message's count shows the fault was counted.

**Not built yet.** A call that reads a thread's count of faults (the registers'
calls are §4.3b); the timeout endpoint; a crash record for the handler
of last resort beyond the serial line.

**The review's answers to the design (2026-12-24: go ahead, one Medium).**

- **C-F-1 (Medium), built.** The error code of a page fault at an address in the
  kernel's half says whether that page is mapped, which would let a program read
  the kernel's layout through its handler: the message carries a fixed code there.
- A fault that has no address carries nought in word 1. Built.
- The kernel's bit; run again on every end, with a count of faults; the answer's
  label and words ignored, said in the ABI; one flag for the boot thread.
- The endpoint as a name in the thread's root CNode instead of a slot of the
  thread: accepted for that version. Replaced on 2026-12-27 by the capability
  described above (review finding C-F-5).

**The count by a call.** `Thread.ReadFaults` takes no message words and needs
the read right on the thread capability, not the owner's. It writes five words at
the start of the message area of the caller's message buffer (`NotConfigured`
without one): how many faults the thread has had, one if it has a
fault endpoint and nought if not, who called it, for whom it works and one if it has answered (§4.3c). It does not say which: the thread's capability has
no address to give. A fault that was reported nowhere
left no message; the count is what tells whoever started the thread why it
stands still. The count stops at the largest value its field holds (2^32 - 1)
and stays there: a reader must not take that value standing still for "no new
faults". A count of faults is a side signal about what the thread touched
(attacks that watch a program through its page faults begin with one), so a
read copy of a thread capability is not harmless to hand out: its holders
should be the thread's owner and its supervisors.

#### 4.3b A thread's registers by a call, as built (2026-12-24)

`Thread.ReadRegisters` and `Thread.WriteRegisters` take no message words. The
registers are an image of as many words as the architecture says (x86-64: twenty,
`columen_abi::x86_64::REGISTER_IMAGE`: the sixteen general registers by number,
the instruction's address, the flags, the bases of FS and GS) at the start of the
message area of the **caller's** message buffer (§6.1.3): read from there once by
the one call, written there by the other once the call has passed every check.
A caller with no buffer is answered `NotConfigured`.

- **Rights.** The owner's right on the thread capability, with read or write.
- **Which threads.** One that is not started (never resumed, or suspended), or
  one that waits for its fault to be answered (§4.3a), queued or held. Any other
  is `NotReady`: its registers are on a processor, or an answer is on its way
  into them.
- **`Busy`, never for good.** A core that ran the thread may still have its
  registers loaded. The calling core saves its own at once. One on another
  core is that core's to save: the call has it asked, by an interrupt and once
  however many calls come, and answers `Busy`; the core saves them when it
  serves that interrupt, if it runs no thread by then (a thread it runs has
  them in use, and is no stopped thread) and is not in the middle of a call
  of its own: such a call's answer goes where the registers are, so they stay
  until it is over, and the caller that is `Busy` again asks again (review
  finding C-R-3). So a caller that tries again after `Busy` is held up by one
  interrupt's round trip, plus the records that core had to answer first or
  the call it was in. Each `Busy` costs the other core at most one interrupt,
  and the caller needs the owner's right on the stopped thread to cause it. With queues an idle core holds no registers, so this
  is seldom met; the rule does not rest on that.
- **What may be written.** An instruction address, a stack pointer or a base that
  is not a program's is `BadArgument` and nothing is kept. Of the flags only
  those a program could set itself are kept. The way out of the kernel checks
  again.
- **A thread stopped in the middle of its own call** (review finding C-R-5).
  A call that waits for other cores has done its work at entry; only its
  status is still to come. If the thread is stopped meanwhile from another
  core, its core stops running it and **keeps its registers until the call
  is over**: the status is written to them and they are saved with it. No
  core takes the thread while they are there, so a thread started again
  cannot run past its trap with no status; a call for its registers is
  `Busy` (and waits for nobody) until then. The call is never made again
  and never answered `Preempted` in place of its status: it was made once.
  A thread that is being destroyed is owed no status and gives its
  registers up at once: no thread object is freed while a core has its
  registers loaded (the joined model's check for a freed thread, run after
  every step of the lockstep walks).
- **The owner's write wins** (rule S-1f). A stopped thread that was owed an
  answer (it was suspended in a call, say, and is owed "cancelled") loses that
  answer when its registers are written: it runs with exactly what was written.
  What it was to be told beside its next answer (that an answer of its own
  went without its capabilities, §6.1.2) goes too: that was for the program
  it was (review finding C-IPC-6).
  A thread in a fault's wait is owed none, and the message it waits with is the
  fault's, which stays for the handler.
- **For a fault handler** this is the way to move a thread on: receive the fault,
  read, change, write, answer. The answer itself still carries nothing.

Checked by the host test
`a_threads_registers_are_read_and_written_through_the_callers_buffer` (9 planted
faults, 9 found) and the boot test cases `fault-moved-past` on the same core and
on another. **Compared with the model since 2026-12-25:** the model says who
may read and write, of which threads, in which order the refusals come, what a
write drops, and when the answer is `Busy` and who is asked; the lockstep walk
`the_registers_of_stopped_threads_are_read_and_written_among_cores` makes the
calls from three cores, with and without queues, and a call answered `Busy`
must go through once the cores that were asked have served. The model has no
register values: what a write stored is compared by the harness with its own
account of what a thread may keep of what was given (addresses below 2^47 in
the instruction pointer, the stack pointer and the two bases, or the write is
refused; the flags cut to those a program may set, with the two that are always
set), and the write is made by the kernel's own function for a caller's write.
`Thread.ReadFaults` is in the same walk.

#### 4.3c For whom a thread worked when it faulted (as built 2026-12-29)

Asked for by the supervisor (review finding C-SV-1). A client can stop a server again and again with one bad request. Whoever starts the
server anew has to know whom to cut off, and the server is no witness: it has just failed.

1. **What the kernel keeps**, in words of each thread, written at the meeting by which it took its last message (a `Call`, a `Send` or a fault report):
   - **who called**: the badge of that message.
   - **for whom**: what the maker of the message worked for, or if that was nobody, the number of the maker's own time. So A calls X and X calls Y: Y was called by X and works for A.
   - **whether it has answered**: set when the caller of that message is answered, by whatever thread, and by no answer to an earlier one. What the thread does from there on is its own doing, though it still says for whom it was called. A `Send` has no answer.
2. **The number** is a word of a SchedContext that `SchedControl.SetNumber` sets, with the write right on both, at any time and whatever the context is bound to. It is not the badge: badges are minted by whoever
   owns an endpoint, so an app could mint another's on an endpoint of its own, call itself through it and work "for" whom it likes. No app can make time or number it. *Own* time is the
   context a thread is bound to, or else its reserve; time that was lent to it is not its own, so a server is never taken for a caller that has no number. A pair (§8.4) has one number:
   the second takes the first's as they are linked, and setting either's sets both. It may be set while the time is bound or lent, unlike what ties contexts together: a reserve is numbered anew when its cell starts again, and
   nobody is blamed for another by it, since a message says the number its maker's time had when it was taken.
   Who called can be the badge, since it is one given out for an endpoint the receiver was told to serve.
3. **Why not by the time a thread runs on.** A client would escape that: it sends the bad request with a short deadline, its time goes back before the fault, and the server fails on its
   reserve, for nobody (§6.2e). A one-way message, and a server with time of its own, would name nobody either.
4. **When they are cleared.** When the thread comes to wait in a receive, and when it is told of bits. They stay when the caller goes, when a time is numbered anew and when the thread answers: a server that fails after its answer, before it receives
   again, failed for that caller. A server that holds several callers at once is named the last one it took. That it has answered says that it may have failed
   for itself: the supervisor counts that against the service and nobody else (the reviewer's condition).
5. **Who may read them.** Only `Thread.ReadFaults` says them, with the read right on the thread, also while the thread waits for its fault's handler and for one that nobody heard. They are not in the fault message and no call tells a thread its own: a
   server would learn through any service in between which app asked. Whoever holds a thread's capability with that right can: a server is not given its own.
6. **What it does not prove.** X can take a call of A and then send Y a bad request of its own: Y was called by X and works for A. So the supervisor counts
   against who called, and cuts off "for whom" only when it came through two different callers. And a server that asks something for itself after an answer and before its next receive asks for its last caller.


## 5. Entering and leaving the kernel

### 5.1 Privilege levels

User code at EL0 (arm64) or ring 3 (x86-64); the kernel at EL1 or ring 0. EL2 and VMX are
not used in v1 (§15.3).

### 5.2 Entry

- **arm64:** `SVC`. Registers: trap number in `x7`, capability in `x0`, message header in `x1`,
  second capability in `x2`, timeout in `x3`, message words in `x4`, `x5`, `x6`, `x8`, `x9`, `x10`;
  out, the status in `x7`, the badge in `x0`, the header and the words where they came in. All
  from `x11` on are left as they were, the stack pointer and the flags with them
  (`columen_abi::aarch64`). A fault's cause is the exception class with 0x40 added, since class 0 is
  an instruction the processor does not know and a cause of 0 is a trap. On both, a longer
  message goes through the thread's IPC buffer, read once.
- **x86-64:** FRED where the CPU has it (one hardware-defined entry, which removes the
  `swapgs` and stack-switch bug classes); otherwise `SYSCALL`, returning through `IRET`
  whenever the return address is not provably canonical. The first version uses
  `SYSCALL` and always `IRET` (hardware layer design §3, §5). Registers: trap number
  in `rax`, capability in `rdi`, message header in `rsi`, second capability in `rdx`,
  timeout in `r10`, message words in `r8`, `r9`, `r12`, `r13`, `r14`, `r15`; out, the
  status in `rax`, the badge in `rdi`, the header and the words where they came in.
  `rcx` and `r11` carry nothing either way, because `SYSCALL` overwrites them before
  the kernel runs, and a trap that is made again must find every argument where it
  was; `rbx`, `rbp`, `rsp` are left as they were.
- **Traps are accepted only from the trap page.** Each address space registers one
  sealed, executable page of trap stubs (`AddressSpace.SetTrapPage`, once). The call
  names the page by the frame capability that maps it, not by an address, and needs
  the owner's right on the address space, since nothing takes a registration back
  (hardware layer design §5a). A trap instruction that does not lie wholly in that
  page is not a kernel call: it becomes a fault message (§4.3). An address space
  with no page registered makes no kernel calls. This
  is OpenBSD's pinned-system-call idea. It stops *injected* code from making kernel
  calls of its own. It is hardening, not a defence against code reuse: the stubs take
  the trap number in a register, so an attacker who can already jump to chosen addresses
  with chosen registers can jump to a stub (review finding C1-6). What limits such an
  attacker is the capabilities the cell holds, as for any other code in the cell.
- **Trap dispatch (MK-D13).** An address space may also register a dispatch
  entry in its trap page. A trap from elsewhere then resumes the same thread at that
  entry with the trapping registers saved, instead of raising a fault. This is how a
  Linux or static FreeBSD binary's own system calls reach the personality library in
  its cell (system spec §5.9): one kernel entry and exit, no IPC. It grants nothing; the
  handler has only the cell's capabilities.
  **It is off unless the cell's manifest asks for it**, because with it on, a trap from
  injected code reaches the personality library instead of faulting, and the trap-page
  defence is reduced to whatever that library checks. Cells that run dynamically linked
  FreeBSD programs do not need it (their calls go through `libsys` and the trap page),
  so the default FreeBSD personality keeps the full defence. Only cells declared to run
  Linux or static binaries turn it on.
  *As built (2026-12-29).* The kernel writes nothing but the instruction pointer. Every other register is the
  program's own, on x86-64 the address after the trap in `rcx` and the flags in `r11`, where the
  processor put them for a kernel. The one instruction this is about is `SYSCALL`: an interrupt instruction with a number that is no exception's, the older system-enter instruction and
  the 32-bit form are faults in every address space (hardware layer spec §5a), so an entry can always rely on those two registers. Three things follow for whoever writes the entry: it runs on the
  program's stack, which may be anything, so it must find memory of its own before it pushes; the flags are the
  program's too, the direction flag among them; and a stub's own call overwrites `rcx` and `r11`, so both are
  put away first. The number is not looked at: one that is also a trap of this kernel is the other system's when it
  is made outside the page. The time is the thread's own, as for any entry. A thread that was stopped before its trap makes the trap
  again; the judgment and the write are in one hold of the kernel's lock, so nothing comes between them. A signal handler or a second thread needs nothing special, since the kernel keeps no state about it.
  *What is left of the pinning (C-TD-1).* A trap from outside the page is never a call of this kernel, with an entry or without, whatever its number.
  It can't be sorted by kind instead: the instruction and the register of the number are the same for Linux, FreeBSD and
  this kernel, and the numbers overlap (0, 1 and 2 are `read`, `write` and `open` on Linux). So the duty is the
  library's: **what arrives at its entry is a call of the other system, always, and it never takes a number, a capability
  address or a label of this kernel from it.** Injected code in such a cell can then make the other system's calls, as it could on that system, with what the
  library makes of them, and no native call; for that it has to jump into the page, as in any cell.
  The page is a sealed frame, which `AddressSpace.SetTrapPage` asks for, so the code that keeps this rule can't be rewritten from inside the cell. The library
  holds the calls that reach the entry to the same list of calls its manifest allows (what the sysfil class is to a FreeBSD jail) as those made through `libsys`.
  That is hardening within the cell; what the cell can do to others is bounded by its capabilities alone.
- **Fast path:** `Call` and `ReplyRecv` on the same core with a register-sized message.
  Target: within 1.5 times seL4's published figure on the same class of CPU. Measured at
  M1 on the target hardware (§16).

### 5.3 The kernel's mapping, and mitigations

- **The kernel is mapped but inaccessible in user address spaces on CPUs that are not
  vulnerable to Meltdown** (arm64 with `E0PD`/CSV3, current Intel and AMD), as seL4 and
  Linux do. Only on vulnerable CPUs is the kernel unmapped behind a trampoline. Revision 1
  unmapped it always, which would have added an address-space switch to every call for no
  gain on current hardware.
- PAN, PXN/UXN, SMAP and SMEP always on. One routine copies from user memory.
- CFI in the kernel and in cells: PAC and BTI (arm64, GCS where present); CET shadow
  stack and IBT (x86-64).
- Spectre-class mitigations as on other kernels (hardened indirect branches, barriers on
  the user-copy path, predictor barriers on switches between cells of different
  principals where the CPU offers a cheap one).
- **SMT:** threads of different personas, and the vault, never share a physical core.
- **Not claimed:** protection against all timing channels. Flushing micro-architectural
  state between "timing domains" is deferred as research (§2); CPUs do not offer a way to
  flush everything, and nobody has proved it works.

### 5.4 Event-driven kernel, one stack per core

- The kernel runs with interrupts masked and never sleeps. A call finishes, or leaves the
  thread blocked as data in an object and switches to another thread.
- Long operations have **preemption points**: after a bounded number of steps they check
  for a pending interrupt, record progress in the object and restart later.
- **Proof goal:** a bound on the number of steps between preemption points, for every
  call. **Not a proved time**: sound worst-case timing analysis does not exist for modern
  out-of-order cores, so worst-case time is *measured* on each target under adversarial
  cache conditions and reported (charter R7, amended).
- **Multicore v1:** one fair kernel lock (ticket or MCS). Measured at 8–16 cores before
  any finer locking. No lock-free paths in v1; they would complicate the proof.

### 5.5 The lock, other cores, and removed mappings

With more than one core, removing a mapping is not instant: another core may hold the
translation in its TLB and use it until told to forget it. With one lock and interrupts
masked in the kernel, telling it is also where a deadlock hides (review findings H4 and
C1-9). The rules, modelled in `columen-model` (`cores.rs`) and checked over every
interleaving of two and three cores:

1. **Nobody waits while holding the lock.** A call takes the lock, does a bounded amount
   of work and gives it back. A call that must wait for other cores waits without it.
2. **A core that waits in the kernel serves invalidation requests**, whether it waits
   for the lock or for other cores. Interrupts are masked there, so it polls. A core in
   user mode or idle takes the interrupt.
3. **A mapping counts until every core has forgotten it.** `Unmap` (and every removal
   of a mapping: delete, revoke, destroying an address space) takes the entry out of
   the page table at once, under the lock, so no TLB can load it again, and records a
   *pending invalidation* naming the cores that have yet to answer. Until the last has
   answered, the frame still counts as written, or as run, in the counts of §3.6.
4. **Calls that depend on the counts wait for pending invalidations.** `Seal`, a
   writable or executable `Map`, and anything that would reuse the frame's memory
   (the reset of an untyped object's watermark, §3.3) give the lock back when the only
   thing in their way is a pending invalidation, wait, and try again. If a mapping
   still in a table is in the way they are refused as before. **They wait for exactly
   the invalidations that were in the way when they looked, and for no later ones**:
   `Seal` for removed writable mappings of the frame, a writable `Map` for removed
   executable ones, an executable `Map` for removed writable ones, any `Map` for a
   removed mapping of the same page. So the wait only shrinks, and ends when the cores
   named have served their requests; no stream of new calls by others can prolong it
   (review finding C11-2). When the call is tried again a mapping made meanwhile can
   refuse it, as it could have before. **A call waits in the kernel once.** If the
   second try meets another pending invalidation, the call returns the retryable error
   `Busy` with nothing done, and the caller decides whether to call again. Otherwise
   two cells taking turns at mapping and unmapping could keep the caller's core going
   round in the kernel, interrupts masked, away from its timer and its other threads
   (review finding C12-1). A call thus costs its core at most seven steps of its own.
   An owner who keeps losing to writers ends the conflict by revoking them. Only `Seal`, `Map`, `MapTable` and `Retype` (the last when memory is taken only by what records hold; `IommuControl.MakeDomain` takes memory as `Retype` does and is answered as it is) are ever answered `Busy` because of a record; a call that takes something away never is (rule 8).
5. **`Unmap` returns when the mapping is gone everywhere.** The caller waits, without
   the lock, until every core has answered. After it returns nothing can reach the
   frame through that mapping; revocation by the memory manager relies on this.
6. **Each core has one invalidation record, which only it makes and retires.** A core
   does one `Unmap` at a time, so one record per core is enough. The core fills it in
   under the lock and retires it, without the lock, after it has seen every answer;
   other cores only clear their own flag in it. Because nobody else ever makes a
   record in that place, "see that all have answered" and "retire" need not be one
   atomic operation, and are not in the model. (With one shared record per page, a
   late retiring erased a newer invalidation of the same page, and the frame looked
   reusable while a core could still write it: review finding C11-1.) The record
   carries a sequence number, raised at each new invalidation, so that a core waiting
   under rule 4 can tell the invalidation it waits for from the same core's next one.
   Waiters read the sequence number and the flags without the lock, so the two must
   be read consistently: one machine word, or a sequence lock on the record.
   **Answers come in the order the records were posted.** A core, and the IOMMU,
   answers the records that wait for it oldest first (or all at once), and a core
   answers every record that waits for it before it retires its own. A page table
   cut loose is named by a later record than the table above it, and a walk cache
   may still lead from the upper table into the lower one: whoever has answered for
   the lower must have answered for the upper, or the lower table's memory could be
   used again under a pointer (review finding C-K5-4). For an IOMMU with queued
   invalidation this is the order of its queue: a wait descriptor fences only what
   was queued before it.
   So the IOMMU's report says which record it has come to: every record that
   waits for the IOMMU puts a wait descriptor carrying its sequence number at the
   end of what it queued (also when it queued nothing, for a table cut loose),
   and a report of a number answers that record and every older one, never a
   newer one, whose commands may not have run (review finding C-K5a-6).
   **Every core is a party to every record**, whatever address space it runs:
   there is no targeted invalidation in version 1. The rule that nothing is told
   to hardware for a stale mapping or a table named alone rests on that and on
   the order of answers together: whoever answers such a record has already
   answered the record that took the way to it away. Targeted invalidation, if
   it comes, must keep both or tell hardware more.

7. **One record covers a batch of mappings.** A record names an address space and up
   to a fixed number of mappings removed from it (frame and access each), or the
   whole address space. `MapBatch`'s counterpart, a revoke, and the deletion of a
   CNode remove mappings a batch at a time: take them out of the tables under the
   lock, a step at a time, writing each into the record as it goes, and stop after
   the step that fills the record; send one round of requests, wait as in rule 5 (a
   preemption point), then go on. What counts against the record's room is all it
   names: mappings removed, page tables taken out, address spaces and DMA domains
   destroyed or that a table was taken out of. The record has room for the most one
   step can add beyond "full", so it never overflows (columen-core.md §4c). So removing n mappings costs about n divided by the record
   size rounds, not n (review finding C12-2). Destroying an address space is one
   record for the whole space; its mappings then lead nowhere and their later removal
   sends nothing. A frame in a record counts as in rule 3 until the round is
   answered. In the model one record holds every mapping of an address space
   (`Call::UnmapAll`); the record size is chosen when `columen-core` is written.
   A record that would name more pages than a threshold becomes a flush of the
   whole address space (by its ASID or PCID), which the model's record already
   covers (review finding C17-8).

8. **A pointer to a table is covered like a mapping.** Clearing an entry that points
   to a translation table (§3.6) makes a record as rule 3 does, naming the table.
   The request it sends must also empty each core's cache of intermediate tables
   for that address space, and the IOMMU's for a DMA domain. The table's memory
   counts as in use until every party has answered, so `Retype` cannot hand it out
   and it cannot be installed elsewhere before that (review finding C19-1).

   The request must also end walks that are under way: a core in the middle of a
   walk through the table when the entry is cleared must not finish it afterwards.
   On x86 the invalidation instruction (`INVLPG`, `INVPCID` or a reload of CR3) on
   each core does this; on arm64 the broadcast `TLBI` must be followed by `DSB ISH`
   on the core that sent it before it counts the answer. Leaving the barrier out
   breaks this rule without any test on one core noticing.

   **What was beneath a removed table goes on counting until the table is
   forgotten.** A record for a table, or for a whole address space that is destroyed
   (rule 7), removes translations of frames it does not list. A later `Frame.Unmap`
   of such a frame, or the deletion of its capability, finds the entry already out
   of reach; if it let go of the frame's count at once and did nothing else, `Seal`
   could succeed while a core still writes the frame through a translation the
   request has not reached (review finding C20-1). So **such a removal is done like
   the removal of a live mapping**: while the record of its table or address space
   is unanswered, the remover clears its own record at once, leaves an invalidation
   of its own that names the mapping, and waits for that; the mapping counts, and
   the frame's memory stays, until every core has answered it. It is not told to
   come back when the table's record has been answered. Two earlier versions of
   this rule were wrong in ways worth keeping in mind. The first made `Seal` and
   `Map` of every frame in every address space wait for table records, which let
   one cell delay all others by deleting and remaking its tables in a loop (review
   finding C21-1). The second made the removal itself wait and return a retryable
   error, which let the owner of the address space decide whether the removal ever
   finished (review findings C25-1 and C26-1). Now nothing waits for a table's
   record except `MapTable` of that same table, and each record costs the cell that
   caused it a full round of requests that it waits for itself.

   Every way of letting go of such a mapping follows this, not only `Frame.Unmap`:
   - deleting the frame's capability, also as a step of destroying a CNode and when
     an untyped capability takes with it what was made through it (§3.3);
   - a `Revoke` above the frame's capability;
   - destroying the address space, which puts every mapping in it in this state;
   - on the device side, `DMADomain.Unmap` and the removal of a DMA domain or one of
     its tables, which wait for the IOMMU's answer, since writable device mappings
     are a count too.

   **None of these is ever refused or put off because of a record.** Removing the
   mappings is work done at once; what a long deletion or revocation reports with
   `Preempted` is that its step budget, or the number of mappings one record can
   name, ran out with its progress kept (§3.3). And a frame's memory is given back
   only when its counts are zero, counting mappings in this state, and no record
   names it or the table it was under. A cell can make a manager pay one round of
   invalidations for every few mappings it left in this state; that is linear in
   what the cell already holds, the batch a record names should be sized with it in
   mind, and it is to be measured at M3. Both models have the rule (`cores.rs` for
   `Unmap`, `joined.rs` for every removing call).

   In the model (`cores.rs`) each address space has one table below its root, each
   core remembers whether it has walked it, and four calls delete the table as it
   is, take it out empty, install one, and reuse a deleted table's memory. Every
   interleaving of two and three cores is enumerated with these calls
   (`tests/cores.rs`, about 13 million states more). In every reachable state: a
   core remembers only a table that is installed or one it has been asked to
   forget, never memory that has stopped being a table; every translation a core
   holds is in an installed table or covered by a record; no sealed frame is
   writable anywhere. With any one of the three parts switched off (no request when
   a table goes, reuse without waiting, a removal beneath a deleted table not
   waiting) the enumeration finds the failure. A core in another address space
   never meets a table's record (`another_address_space_never_waits_for_a_table`). Not modelled: more than one table
   in an address space and levels of tables, the entry counts, records by
   generation, the IOMMU as a party.

9. **A place is written again only when nobody remembers what was there, where that
   matters.** A core that has not answered may still have the old translation of an
   address when another core maps something new there. For two pages of one size that
   is harmless on x86-64: the core uses the old one until it answers, the old frame is
   held by the record and is given to nobody, whoever runs there belongs to the same
   address space and reached the frame before, and whoever unmapped it is told "done"
   only after every answer. Two things are not harmless (review finding C-PS-1):
   - **Another size.** A large page and a page table for one address at once can stop
     the machine on some processors (Intel SDM vol. 3A §4.10.2.3 and the "iTLB
     multihit" machine check; AMD erratum 383). So `MapTable` returns `Busy` while an
     unanswered record took a table, or a page of 2 MiB, from the addresses the new
     table is for, and `Map` of a frame of 2 MiB while one took a table from there.
     There is one pair of sizes, 4 KiB and 2 MiB: the kernel makes no page of 1 GiB.
     A top table is for all addresses of its space, and its record says so: no new one
     goes in until every core has answered for the old. arm64 needs that too, since a
     core would load the new table under the number whose old translations it still has.
   - **A DMA domain.** The IOMMU answers in its own time, and an SMMU may not have two
     different entries for one address at all. There every `Map` and `MapTable` waits
     for whatever was taken from the same addresses.

   A `Map` of small pages into an address space never waits. On arm64 it need not
   either: entries made nought are forgotten by every core before the lock is free
   (`Order::Cleared`, "break before make"). The rule is the same on both.

   **Only the place counts, never the space.** Whoever takes things out elsewhere in
   the space, on however many cores, holds nobody back; a new record about the same
   place comes only from somebody who first put something there again, and that would
   be in the way as well (`AlreadyMapped`). So nobody gets a power over another by it
   that filling the place does not give. A manager that meets `Busy` at one place time
   after time counts it against the owner of the space, like any other request that
   cannot be served, and leaves the place alone (its policy, not the kernel's).

   The model has no addresses, so whoever makes a call in it says whether its place was
   just taken from. In lockstep the harness works that out by itself, and after every
   step it asks of whatever each core and the IOMMU remember that no other size (for the
   IOMMU: no other entry) stands at that address in memory.

What the model shows. With these rules, in every reachable state: every translation
any core holds is in the page table or is covered by a pending invalidation naming
that core; no sealed frame is writable in any table or TLB; no frame is writable in
one place and executable in another; and a state with nothing in progress can always
be reached (no deadlock, no call that can never finish). Every step a core takes in
the kernel brings it nearer to user mode by a fixed measure, so no call goes round.
Waiting is bounded in this sense: no step of another core ever makes a waiting core wait for more answers, and
once every core has served its requests (the lock holder first finishing its call) no
core waits for anything. Switch a rule off and the
same check fails as expected: a holder that waits with the lock deadlocks against a
core that spins without polling (H4 as found); two cores waiting for each other
without polling never finish; without rule 3 a core writes through a translation the
kernel has forgotten. It also shows which rule is for what: once rule 1 holds, polling
while spinning for the lock is not needed against deadlock, but without it the wait is
no longer bounded by the answers (an `Unmap` would wait for each spinner to get the
lock and finish its call); both rules stay.

**The two models joined** (`columen/model/src/joined.rs`, first part). The
capability model's own operations (`Retype`, `Copy`, `Move`, `Delete`, `Revoke`,
`Map`, `Unmap`, `Seal`, `Endorse`, `MapTable`, `PageTable.Unmap`) are kernel calls
made by cores that each have a TLB and remember one table pointer, to a top
table or to a lower one. One locked section is one step; how the lock is taken is the lock model's
subject. The rules above become rules about real operations:

- **A call that removes mappings does its work on the capabilities in the same
  locked section**, takes the mappings out of the tables, leaves a record naming
  them, and waits for the answers. The capabilities are gone at once. A first
  version only unmapped and had the call made again after the wait; a cell that
  mapped its copy again each time could keep an owner's `Revoke` going for ever
  (review finding C23-1, the same failure as C1-1).
- **A frame named by a record is held.** The frame object, and so its memory,
  stays until the record is retired, even when its last capability has been deleted
  meanwhile; it is released when the record goes. No call is refused or delayed for
  it. Memory is therefore never handed out again while a core or a device can
  reach it, and an untyped object's memory is not reused while a frame made from it
  is held, since the frame still counts as its child. A `Retype` that finds no room
  only because of held frames returns `Busy`, not `NoMemory`: the memory is about to
  be free, and the memory manager must be able to tell that from full (review
  finding C24-1).
- **A record names a bounded number of things**: mappings removed, page tables
  taken out, address spaces and DMA domains, counted together. The kernel
  writes the record while the call works. A `Delete` or `Revoke` stops after
  the step that fills the record, waits, returns `Preempted`, and is made
  again; what it has done stays done. A record has room for what the last step
  may add beyond "full".
- **A mapping is named when its capability loses it, and in no other way.** A
  table that goes takes no mapping out of the capabilities, at whatever level:
  the record names the table (a table of the last level has 512 entries, and
  no step can list them). Each mapping in it is named later by whoever removes
  it, as rule 8 says.
- **What the hardware is told is less than what a record names.** A party that
  answers forgets each mapping that was live when it was removed (its address
  range in its address space) and the whole of each address space or DMA
  domain named. For a mapping that already led nowhere, and for a table named
  without its address space, nothing is told: an older record names the
  address space, and every party answers that one first (rule 6). Those
  entries are there for what they hold.
- `Seal` and a writable or executable `Map` return `Busy` while a record names a
  removed mapping of the frame that would have ruled them out.
- Destroying an address space or a DMA domain is one record for the whole of it.
  A mapping into a destroyed one that is removed while that record is unanswered
  is removed like a live mapping (see rule 8 below): named in the remover's record,
  its frame held.
- **The IOMMU is a party.** A record that names a device mapping or a destroyed
  DMA domain also waits for the IOMMU to complete its invalidation. So does a
  record that names a table cut loose by a removal the IOMMU has yet to
  answer: the IOMMU remembers table pointers as a core does, and unlike the
  cores it is not asked by every record. (Found by the lockstep run of step
  K5a: the table of a destroyed domain was deleted by another core, whose
  record held it only until the cores had answered, and was freed under the
  IOMMU's pointer.)
- **An address space is named by the call that takes its last capability,
  whether or not an older record already holds it.** A party that has answered
  the older record (which named the space because a table left it) may have
  loaded translations of the space since. (Found by the lockstep run of step
  K5a, in the model: it named a space only when the object went.)
- **A destroyed address space or DMA domain is held as well.** Its root table is
  part of the object, and a core that has not answered may still be walking from
  it (the IOMMU, for a domain). The object stays, with no capability and its table
  taken out, until the record is retired. Without this the root's memory could be
  made into a frame while a core's translation register still points at it.
- **Memory comes back only through objects that are let go of.** An untyped
  object's watermark is reset when its last object is released, and a held frame,
  table, address space or domain is not released. So the reset of rule 4 needs no
  wait of its own: there is nothing to reset to while a record names anything made
  from that memory, and a `Retype` that finds the memory taken only by held
  objects is told `Busy`.
- **The kernel reads a thread's root CNode from the thread, under the lock, at
  every call.** No core keeps a copy of it between calls. So taking a thread's
  root away needs no record and no answer from another core: the next lookup
  finds none. A per-core cache of the root, or of slots found through it,
  would be state read without the lock, and would need an invalidation record
  like a translation does (review of change set 49). The core's gate forbids
  one.
- **A thread that blocks leaves its core in the same locked section, and a
  thread that is woken runs nowhere until it is picked.** `Call` and `Recv`
  are calls of the thread the core runs. If the thread waits when the call
  returns, the core runs nothing; no other core is told, since none runs it.
  Waking (a meeting, an answer, an endpoint destroyed, a wait cancelled) is a
  change of the thread object under the lock and involves no core. The woken
  thread's floating-point registers may still be loaded on the core it blocked
  on: it starts there, or elsewhere once they are saved, and a call that
  destroys it meanwhile waits for that core, as below. A capability moved in a
  message arrives unmapped (§6.1.1), so the call that makes a meeting can be a
  removal with a record and waits for the answers like any other; the transfer
  is committed before the wait. Taking a waiting thread's SchedContext away
  does not end its wait: it is served in its turn and runs when it has time.
  **A thread destroyed in steps (§3.3) that a core still runs** is named and
  held from the step that makes it a zombie; whichever core finishes the
  destruction, the thread's memory stays until the last record naming it is
  retired. And the other way round: a record that names such a thread may be
  retired while the destruction still has steps to take; the thread then goes
  when its turn in the destruction comes, not at the retirement (finding
  C-K5b-1: the model released it there). Modelled in `joined.rs` with every interleaving of five steps of
  two cores (`tests/joined_waiting.rs`).
- **The root a core has loaded is a table pointer like any other, and the
  longest-lived one.** A processor walks from the root register (CR3, TTBR0)
  until the kernel writes it again; it does not read the address space's top
  table at each access. So a call that takes the top table out of an address
  space, or lets it go with its last capability, names the threads that other
  cores run there, and a core that answers a record naming the address space it
  runs a thread in, or the table it has loaded as root, **stops running the
  thread**: it leaves the root register pointing at nothing of the user's, and
  the next dispatch reads the top table from the address space under the lock.
  A thread whose address space has no top table is not dispatched. (`Resume` of such
  a thread succeeds all the same, and so does everything else done to it. When
  its turn on its core comes and it still has no address space, or one with no
  top table, it is stopped as `Suspend` stops a thread, and nobody is told: it
  does not start by itself when the table is installed. **Its owner must
  `Resume` it again**, after `AddressSpace.MapTable` has put the top table in.
  That is not a hang of the kernel's but something its creator has left undone;
  a fault message to the thread's fault endpoint will say so once faults are
  messages. Review finding C-S1-4.) The table is
  held by the record until every core has answered, like any table taken out
  (rule 8), so between the removal and the answer the core walks from memory
  that is still that table. A new top table installed in the meantime changes
  nothing for that core: it has not answered yet, and when it does it stops.
  The same check stands at kernel entry: a core whose loaded root is no longer
  its thread's top table does not execute the thread's call. Without this, a
  core that only flushed its translations would keep walking from a table whose
  memory `Retype` can then hand out as a frame, filled with entries of its new
  owner's choice (review finding C-K2a-1). Modelled in `joined.rs` (each running
  core has a root, and the checker requires it to be the top table of the
  address space or about to be told otherwise; the rule switched off is found
  by the search), `tests/joined_threads.rs`.
- **A thread that another core is running is stopped like a translation is
  removed.** A core runs a thread in the address space whose root it loaded when
  it picked the thread. A call that leaves the thread unable to run there
  (`Suspend`; the thread's last capability; its SchedContext unbound, emptied or
  destroyed; its capability to the address space revoked or replaced by
  `SetSpace`) does its work at once, names the thread in its record, and returns
  only when that core has stopped running it. Until then the core runs on, in the
  old address space: that is the window every removal has, and it ends before
  the caller is told the call is done. **The thread object is held by the
  record**, with no capability left if it was deleted, because the core saves
  the registers into it when it stops; its memory is made into nothing else
  until the record is retired. A core that answers a record which destroyed the
  address space it has loaded stops running there too and forgets the root. If
  the caller's own core runs the thread, nothing waits: the caller is in the
  kernel and simply does not return to it. Nobody dispatches a thread that a
  core is still running. **A thread that a committed call has stopped makes no
  call of its own**: at kernel entry, under the lock, a core whose thread can no
  longer run there does not execute the call; it stops running the thread, which
  is what it was asked to do. Otherwise a suspended thread could resume itself
  in the time its core takes to answer, and the suspender be told "done" of a
  thread that runs (review finding C41-1). **What needs a record is per-core
  state read without the lock**: the loaded root and its identifier, the TLB,
  the current thread, and the owner of the floating-point registers. Run queues
  change only under the lock and need none. A core keeps the registers of the
  last thread it ran; that thread is not started on another core until they are
  saved, and a thread destroyed meanwhile is named in the record and held until
  that core has dropped them. (Reviews of change sets 29, 40 and 41. Not
  modelled: address space identifiers, which are freed when the space is let
  go.)
- **A lower table cut loose is held by the record that cut it loose, and only
  when someone asks.** When a table leaves its place, its record names that
  table and the address space, not the tables below, which are not visited, at
  whatever depth they are: a table two or three levels down belongs to the
  record of whichever table above it was taken out (review finding C38-2). A
  core that has not answered may still remember a pointer to a lower table and
  load what is mapped there. So until that one record is retired: installing
  such a lower table anywhere returns `Busy`; removing its last capability
  takes the capability away at once, and the call that removed it names the
  table in its own record and waits for the answers, the table object held
  until then, as for a mapping that already leads nowhere (a core writes no
  record but its own, rule 6; a core that answers a record naming a table
  forgets every pointer to that table and everything it loaded through it); a
  mapping in it is told of by that record, so
  `Seal` and a conflicting `Map` of its frame wait for it. The wait is for one
  identified record that nobody can renew (review finding C37-3).
- **Rule 8 on the real operations.** A table that leaves its place, by
  `PageTable.Unmap`, with its last capability, or with its address space, is one
  record for the whole address space, empty or not. The table object is held like a
  frame until the record is retired: its memory is made into nothing else, and
  `MapTable` returns `Busy` for it. What was mapped beneath a deleted table leads
  nowhere, and its frame cannot be sealed, because the count still includes it.
  **But removing such a mapping is never put off.** While that record is
  unanswered, an `Unmap`, `Delete` or `Revoke` treats the mapping as a live one:
  the capability work is done in the same locked section, the translation is named
  in the remover's own record, and the frame is held until that record is retired.
  An earlier rule answered `Busy` or `Preempted` until the table's record had been
  answered. Then the owner of the address space decided whether a memory manager's
  `Revoke` ever finished: by keeping some record about the space unanswered with
  empty tables taken in and out on two cores (review finding C25-1), and, once the
  wait was narrowed to the one record, by unmapping, mapping again under a new
  table and deleting that table between the manager's attempts (C26-1). It is the
  failure of C23-1 and C1-1 again, and the answer is the same: **a call that takes
  memory back makes progress that cannot be undone in its first locked section, and
  is held back by nothing another party can do.** Only `Seal`, `Map`, `MapTable`
  and `Retype` are ever told `Busy` for a record (rule 9 has the last cases). A
  core can load a translation through the pointer it remembers without a walk from
  the root, whatever has become of the table; the model has that step.

Checked in every state: the capability model's invariants; every translation a core
or the IOMMU holds is a live mapping or named by a record still waiting for that
party; nobody holds a translation to a frame object that no longer exists; no
sealed frame is writable through a translation; no frame is writable in one place
and executable in another; each frame is held exactly once for each record entry
that names it, each table once for each record that took it out, and each address
space or DMA domain once for each record that names it; no party holds a
translation or a table pointer of an address space whose object is gone; a table
pointer a core or the IOMMU remembers leads to a table object that still exists,
and that table is installed where the pointer says, or is installed nowhere and a
record still waiting for that party says so. A mapping is told from another by the capability it was made
through, which stands for its address. Every sequence of five steps of two cores
and the IOMMU is enumerated from two prepared worlds (a shared writable frame; a
sealed frame that is run, with a frame a device writes), six in the long run, with
`Delete` and `Revoke` at the smallest budget as well as a full one; three cores run
long random sequences. A removing call that waits always leaves fewer capabilities
than it found, so it cannot be made to go round. With any one of the eight rules off,
a step-by-step test of that rule and the enumeration find the failure. Tables are at up to
three levels there (four in the capability model alone). Not in the join yet:
the remaining points of the list at the end of the findings register.

Not covered yet, and open: telling only the cores that can hold the translation
instead of all of them (an optimisation with its own argument, by address-space
activity masks, which must also count translations loaded while a core is in the
kernel and speculatively); the batching of rule 7 inside `Revoke` and CNode deletion, which belongs to the join
with the capability model; a
frame mapped twice in one address space (records must
then be told apart by mapping, not by page, when this is joined with the capability
model); address-space switches and tagged TLBs; IOMMU invalidation, which
has the same shape with the IOMMU as one more party that must answer, and which
`Seal` must wait for in the same way, including device-side translation caches (ATS)
and DMA already in flight, which need a drain; the fairness of the lock; the live-update
rendezvous of §13, which must follow rules 1 and 2 (a parked core keeps serving
requests) and is the remaining part of H4;
and the join with the capability model, whose counts still drop at `unmap`.

## 6. IPC

The kernel offers three things: a synchronous call, an event bit, and shared memory.
Everything asynchronous is built from the last two in user space.

### 6.1 Calls and replies

1. A server makes Reply objects from its own memory (one per call it can have in
   progress) and waits with `Recv(ep, reply)`.
2. A client's `Call` transfers the message and up to 3 capabilities (§6.1.1), blocks the client
   *on the server's Reply object*, and switches to the server. The server receives the
   badge of the capability the client used.
3. The server answers with `ReplyRecv`, which wakes the client and waits again.

If the server dies or the Reply object is revoked, the client's call returns an error.
The client's timeout bounds its wait in every case.

#### 6.1.1 Capabilities in a message

Modelled in `columen/model/src/ipc.rs` (the transfer; waiting is §6.1.2).

- **Sending capabilities needs the grant right** on the sender's capability to the
  endpoint, besides the write right every send needs; receiving needs the read
  right. That is all the grant right means: it says nothing about what may be
  sent, only that this holder may pass capabilities to whoever receives there. A
  server hands clients endpoint capabilities without it unless they are to pass
  it capabilities. The receiver chooses how many it takes by naming empty slots
  with its `Recv`; it names none and gets none.
- **All or nothing.** If any capability cannot be delivered (more than the
  receiver named slots for, a slot that is not empty, a revoke in the way, a copy
  too deep, more than three), the send is refused with an error, the message is
  not delivered and nothing has changed on either side. Nothing is dropped
  silently: a sender that believed it had handed something over and had not is a
  bug that hides. The kernel does this in two passes under the lock: first every
  item and every destination is checked against the state as the send found it,
  then the transfer is made by steps that cannot fail. The model gets the same
  effect by working on a copy.
- **The receiver says what it accepts**, with its `Recv`, beside the slots:
  whether it takes capabilities given away at all (otherwise only copies),
  whether it takes one that carries the owner's right, and which object types. A
  send carrying anything else is refused whole with `NotAccepted`. The reason is
  cost, not authority: whoever deletes a capability pays for what goes with it
  (§3.3), so a server that took whatever its clients chose to give it could be
  handed a client's teardown to pay for, an untyped capability with everything
  made from it, or the last capability to a full CNode (review finding C42-1). A
  server facing clients it does not trust accepts copies only, and no CNode: a
  copy can become the last capability to its object, when the sender deletes its
  own, and the last capability to a CNode is the one whose deletion costs a step
  per slot, nested CNodes included, and the last capability to an endpoint costs
  a step per thread waiting there (§6.1.2), so no endpoint either; every other
  kind's is bounded. A receiver that wants CNodes or endpoints from a party it
  trusts says so. The encoding of
  this argument is fixed with the rest of `Recv` (not in `columen-abi` yet).
- **A slot is named once in a send**, by either side. Where both sides reach one
  CNode, a slot the sender empties is not one the receiver fills, and nothing
  delivered by one item is sent on by a later one; every slot received into was
  empty when the send began (review finding C42-2).
- **A capability given away is moved.** It keeps its place in the derivation tree
  and all its rights, the owner's right included, and costs no depth (§3.3). It
  arrives with no mapping: a frame capability is unmapped first, and what ran
  through a ticket or bound grant is unmapped too, or the receiver would control
  a mapping in the sender's address space (review finding C6-3). Among several
  cores that unmapping is a removal like any other (§5.5): the receiver has the
  capability at once and the sender's call returns when every core has answered.
  A capability with a revoke in progress on it is not moved. A page table that
  is installed is not moved either (`AlreadyMapped`): its holder takes it out
  first. Moved as it is, the receiver could unmap or delete it and take the
  sender's translations apart; a copy is the sender's choice, since it keeps its
  own capability (review finding C42-3).
- **A capability the sender keeps is copied**: the receiver gets a child, one
  level down, with the rights the sender chose and never the owner's right. The
  sender can revoke it later if it holds the owner's right itself.
- **The unbound ExecGrant passes only from its owner**, moved or copied. A move
  through an endpoint would otherwise get round the rule that whoever was handed
  the grant to use cannot hand it on (§3.5, review finding C5-1).
- **Slots are slot addresses (§4.2).** Sending out of a CNode reached through a
  capability needs on that capability what `Move` or `Copy` needs; a slot to
  receive into needs what placing a capability needs, write (review finding
  C31-4).

#### 6.1.2 Waiting

Modelled in `columen/model/src/wait.rs` (in the capability model; not yet among
several cores, and without timeouts or priorities).

- **One order of errors, for every trap** (review finding C-L-13). Of several
  things wrong with one trap, the thread is told the first in this order,
  which follows what a program can know: its own state (a thread with no root
  CNode names nothing and gets `NotConfigured`); then the capability the trap
  names, with the errors of looking it up in the order the lookup meets them
  (the trap has to look it up first in any case, to tell a message call from
  a method); then the arguments of the call that kind of capability takes (a
  deadline of nought is `BadArgument`, then counts, then rights). The trap
  code, the kernel proper and the model keep this order, and the lockstep run
  compares the error itself, not only that all refuse. Built for `Call`; the
  other traps name their capability first already.

- **Nothing is in flight.** A caller that finds no receiver waits in the
  endpoint's queue with its message still its own: the capabilities it offered
  stay in its slots. The transfer of §6.1.1 is made when a receiver meets the
  caller, against the state as it is then. A capability taken from the caller
  while it waited is not delivered; a caller whose endpoint capability was taken
  or weakened is not served. Its `Call` returns the error and the receiver goes
  on to the next caller. So there is never a capability in nobody's slot, and a
  revoke has nothing to look for in queues or messages.
- **A receiver is judged at the meeting too**, like the caller. Its endpoint
  capability must still be in the slot it received through, still name the
  endpoint and still carry the read right; its Reply capability must still name
  its Reply object with the write right, since a receiver that can no longer
  answer must not be handed a call (review finding C45-1); and the slots it
  named must still be empty and free to place into. A receiver that fails this is taken out of the
  queue, its `Recv` returning the error, and the caller goes on to the next
  receiver. So the right to receive ends when the capability is revoked, also
  for a thread that already waits: a service that has been uninstalled does not
  get the next client's request and the capabilities in it (review finding
  C44-1). And one broken receiver does not stall the endpoint for every caller
  (C44-2). Only what is wrong on the caller's side, its own capabilities or what
  the receiver does not accept, fails the call.
- **A wait keeps addresses, not slots.** What a waiting thread named, its
  endpoint and Reply capabilities, the capabilities it offers and the slots it
  receives into, are slot addresses (§4.2). They are followed again when the
  transfer is made, and for the answer, with what using, moving out, copying or
  placing needs on the CNode capability on the way. A CNode capability taken
  from a thread while it waited takes with it what the thread reached through
  it: nothing is moved out of, or placed into, a CNode the thread can no longer
  reach (review finding C45-2). The cost is bounded: at most three capabilities
  and three slots a side, two lookups each. The root CNode the addresses start
  from is remembered by identity, not by place: if it is destroyed while the
  thread waits, the addresses lead nowhere, even when a new CNode has been made
  in the same memory (review finding C46-1; otherwise a queued call would be
  sent under another cell's badge, with another cell's capabilities).
- **A thread that loses its root CNode or its address space waits no longer.**
  A thread holds its root CNode as a capability in a slot of its own, as it
  holds its address space (§3.3). The step that takes either away (a revoke of
  the capability it came through, of the object, or of the memory beneath) ends
  the thread's wait with `Cancelled`, whichever of the three waits it is: it
  leaves the endpoint's queue, and a Reply object that held it holds nothing.
  `SetRoot` and `SetSpace` on a waiting thread end its wait the same way; what
  the thread named, it named from the root it had (review finding C47-1). So no
  meeting ever follows an address from a CNode the thread has lost.
- **A thread without a SchedContext keeps its wait.** Taking the SchedContext
  of a waiting thread, or never giving it one, changes nothing about the wait:
  it is met in its turn, and runs when it has time. This is how a server
  thread that runs on its callers' time waits (the passive server of seL4's
  MCS kernel).
- **The Reply object holds the caller** from the meeting until the answer.
  `ReplyRecv`'s answer may carry capabilities, into slots the caller named with
  its `Call` and under what the caller said it accepts. What the caller cannot
  take is the caller's loss and never holds the server: if, when the answer
  is given, the caller's slots are gone, full or out of its reach, or the
  answer carries what it does not accept, no capability moves, the caller is
  let go with that error as the result of its `Call`, the capabilities stay
  with the server, and the server's result word says "answered, capabilities
  not taken" (a success; the constant is in `columen-abi`). The Reply object
  is free either way. Only the server's own mistakes (a slot it named that is
  empty, a capability it may not give) are refused to it with the caller
  still held. Were the answer refused for the caller's slots instead, a
  client could fill its own slots and keep a server's Reply object for as
  long as the server went on trying (review finding C-K4-1). Answering
  needs only the write right on the Reply capability: no endpoint, no grant
  right. A Reply object holds one thread at a time, a receiver waiting with it or
  a caller to be answered; using it for a second receive meanwhile is
  `ReplyUsed`.
- **`Send` never waits**: with no receiver waiting it returns `NotReady`, and it
  leaves the receiver's Reply object unused.
- **A call that returns an error has changed nothing.** A `Call` or `Send`
  that sent receivers away (below) and then fails for a reason of its own,
  nobody left to receive or a capability the receiver does not accept, returns
  `Preempted` instead: that work is done and stays done. Made again, it meets
  the error with nothing changed. The same holds for a receive (as built
  2026-12-25, review finding C-L-8): a `Recv` that sent callers away and then
  has nobody, and only looks or is past its deadline, returns `Preempted`
  and not `NotReady` or `TimedOut`. So a server that polls cleans its queue
  once, and the next poll is refused with nothing changed.
- **Ending a wait from outside is one step.** Suspending a thread, or destroying
  it, takes it out of its queue or off the Reply object that holds it (the wait
  ends with `Cancelled`; a timeout is the same step, made by the thread's own
  core). Destroying a Reply object lets go of the one thread it holds, which gets
  `PeerGone`. A server that dies with a call in progress leaves the caller held
  until the Reply object goes, which it does with the server's memory.
- **Nobody begins to wait at an endpoint whose memory is being taken back.**
  While a revoke is in progress on the untyped object an endpoint was made
  from, or on one above it, `Call` and `Recv` on the endpoint return
  `RevokeInProgress`. Every thread waiting when the endpoint dies costs the
  revoker a step, and that number may only fall once the revoke has begun
  (review finding C50-4). A revoke of an endpoint capability's copies does not
  destroy the endpoint and stops nobody.
- **Destroying an endpoint costs its deleter a step per waiting thread.** When
  the last capability to an endpoint with threads waiting is removed, the
  endpoint is destroyed like a CNode (§3.3): the capability stays as a zombie,
  from that step on nobody can wait there or send there, and each further step
  of the delete or revoke that began it wakes one waiter with `PeerGone`. The
  number of waiters only falls, so the destruction ends, and it is paid for by
  whoever removes the capability, never by a later caller (review finding C1-2).
  A call already delivered is not disturbed: its caller is held by the Reply
  object, not by the endpoint.
- **Sending the unservable away is paid for and preemptible.** A `Recv` that
  finds callers it cannot serve returns each its error before it serves one or
  waits; a `Call` or `Send` does the same with receivers. Each waiter sent away
  is one step of the call's budget. When the budget runs out the call returns
  `Preempted` with that work done, and is made again; a waiter sent away does
  not come back by itself. So a party that queues many threads and then takes
  their capabilities away cannot make one call of its peer long (review finding
  C44-3).
- **The slots a caller names for the answer are empty when it calls**, and are
  checked again when the answer comes.
- **A thread that waits has no revoke in progress**: blocking gives it up, as
  suspending does (§3.3).

**As built by the traps (2026-12-24).** `Call` on an endpoint, `Recv`,
`ReplyRecv` and `Send` are traps of a running thread (`columen/kernel/src/call.rs`).

- `Recv` names the endpoint and, in the second capability register, the Reply
  object. `ReplyRecv` names the Reply capability and, in the second, the endpoint.
- A message is its header and up to six words, all in registers. A header that
  counts more than six words, or any capability, is refused with `Unsupported`
  until a thread has a buffer; nothing is kept of a refused message. Words the
  header does not count never reach the receiver: it finds nought there.
- A caller that waits keeps its message in its own thread object. At the meeting
  it is copied to the receiver's thread object, and it reaches the receiver's
  registers when the receiver's own core next takes the thread. No core writes
  the registers of a thread another core has.
- An answer that is an error comes alone: the header and the word registers are
  as the trap left them.
- Each of the four takes the deadline register of §8.1. A call's deadline holds
  from the queue until the answer; when it passes, the caller has `TimedOut`
  wherever it stood, and an answer made later finds no caller (`ReplyUsed`) and
  changes nothing. `Send` never waits. What the call offered goes with where
  it stood: in the queue the capabilities are in the caller's slots still;
  after the meeting one that was given away is the server's, and neither the
  deadline nor a cancelled wait nor `PeerGone` brings it back (the ABI says
  so at `Transfer`; boot test, 2026-12-25).
- `ReplyRecv` is two steps. If the answer is refused, nothing has happened. If
  the answer went out and the receive is refused, the status carries the flag
  `REPLIED` (bit 32) beside the error: the server goes on with `Recv` and does
  not answer again. An answer that finds nobody, because the caller's call
  ended first, is not the server's error: the receive half is made all the
  same (review finding C-L-6). The server is told with `ANSWER_LOST` (bit
  34), never beside `REPLIED`, in the status of whatever that receive answers
  it with, as `CAPS_KEPT` below; every capability the answer named is in the
  server's slot still. So after a `ReplyRecv` a status with none of the three
  bits and no error says that the answer was delivered whole, and an error
  with none of them is the reply half's, which changed nothing (as built
  2026-12-27, review finding C-IPC-8: before, a receive that succeeded looked
  the same after a delivered answer and after a lost one). A server for which
  neither matters masks the bits off.
- An answer the caller cannot take as it was sent (its capabilities, or words
  beyond the registers) lets the caller go with the reason (C-K4-1). The
  server is told with `CAPS_KEPT` (bit 33), always beside `REPLIED`: every
  capability the answer named is in the server's slot still, a gift too. A
  server that believed a frame or an endpoint handed over would lose track of
  it or hand it out twice (review finding C-IPC-4). The receive half is made
  all the same, and the two bits come in the status of whatever that receive
  next answers the server with: the next message (error bits nought, the
  message as ever), a timeout, a cancelled wait, or the refusal of a receive
  that ended at once. They are said once. So the server learns of it before
  it handles the next request. The receive is never left out: a passive
  server runs on its caller's time, the answer gives that time back, and a
  server returned to user mode there would have none to run on, for good if
  it has no reserve (as built 2026-12-25, review finding C-IPC-5; the first
  build returned at once without the receive). The thread carries the flag
  while it waits (two bits beside its fault count say which of the two it has
  yet to hear, or neither); the hardware layer reads it where it hands the
  thread an answer.
- Inside the kernel a `ReplyRecv` whose answer went is a call that was made,
  whatever its receive comes to (as built 2026-12-25, finding C-L-10): the
  answer may have taken lent time from a server that another core runs, and
  the cores are told to stop what they can no longer run only after a call
  that was made. Before, a receive refused in that state refused the whole
  call for the kernel's books, no core was told, and the server ran on with
  no time until its core next came into the kernel. The program sees no
  difference: the status is the receive's error with `REPLIED`, as above.
  The model of several cores has the trap as one call (`ReplyRecv` in
  `joined.rs`), and the walks of three cores make it. The kernel proper
  now also looks for such threads after a refused call, and one that left
  any stops the machine as the kernel's own fault (finding C-L-11), so no
  other trap can leave a thread running untold in this way.

The bound notification of `Recv` is §6.3a.

#### 6.1.3 The message buffer and capabilities by a trap (design note of 2026-12-24, reviewed; built the same day, the build not yet reviewed)

What is missing after the traps of §6.1.2: a message longer than six words, and
capabilities in a message sent by a trap. Both need a place the program and the
kernel share, the thread's message buffer.

**What a buffer is.** One 4 KiB frame, set by `Thread.SetIPCBuffer(frame)`.

- The frame must be ordinary memory of 4 KiB: not a device frame, not the page the
  kernel publishes (columen-core §4g), not exposed memory (§7.2a), not sealed, and
  with no executable mapping. Each is refused with `WrongKind` or the error `Map`
  for writing would give, and each refusal has its test.
- The call needs the write right on the thread capability and read and write on the
  frame capability.
- The thread keeps a child copy of the frame capability in a slot of its own, as it
  does for its address space and its root CNode (C39-2). A revoke of the frame from
  above, or of the capability it was set through, takes the buffer away like any
  other derived capability. The thread object grows a fourth slot.
- While it is set, the buffer counts as a writable mapping of the frame (§3.6, "the
  kernel's own writes count"): `Seal` and a mapping to execute are refused.
- The program maps the same frame wherever it likes to read and write it. The kernel
  does not care whether or where it is mapped.

**How the kernel reaches it.** By the frame's physical address through its own
mapping of memory, under the kernel's lock, never through an address of the
program's. So there is no user address the kernel dereferences, no window in which
user memory is open to the kernel, and no page fault of the kernel's on a user page.

**What holds the frame while the kernel writes.** The thread's own capability. Every
write happens under the lock; a delete or revoke that would free the frame takes the
same lock and empties the thread's slot first; the kernel finds the frame through
that slot at each use and keeps its address nowhere else (no core caches it). So a
write never lands in memory that was given back. The frame's own destruction waits
for cores that may still have it mapped, as for any frame; the kernel's writes need
no record because they are not made through a translation.

**Layout** (512 words; all of it is the program's to read and write):

| Words | What |
|---|---|
| 0 to 233 | message words 6 to 239 |
| 240 to 245 | up to three capabilities to send: for each, a slot address and a word saying given away or copied with which rights |
| 248 to 250 | up to three slot addresses to receive into |
| 251 | what the receiver accepts (§6.1.1) |

**Bounds, before anything is copied.** The header is read from the register. More
than 240 words or more than 3 capabilities is `BadArgument`. More than six words, or
any capability, from a thread with no buffer is `NotConfigured`. The capability
words (at most six to send; four to receive) are each read once into the kernel's
own variables and checked there; the buffer is not read again for them. A queued
caller's capability names are kept in its thread object, as today.

**The words.** The six in registers are taken at the trap, as today. The rest stay
in the sender's buffer until the meeting and are then copied, word by word, each
read once, straight into the receiver's buffer under the lock: at most 234 words,
about 2 KiB. The kernel looks at none of them. A caller that waits in the queue may
go on changing its buffer through another thread; that changes its own message and
nothing else. An answer's words are copied into the caller's buffer by the core that
answers; the registers still wait for the caller's own core (§6.1.2).

**A receiver that cannot take the message.** Judged at the meeting, like slots
(C44-1): a message of more than six words for a receiver with no buffer is refused
as a message with more capabilities than the receiver named slots for is, the
sender has the error, the receiver waits on, and nothing was written.

**A buffer that went while its thread waited.** A queued caller whose message needs
a buffer and which has none when it is met is sent away with `NotConfigured` and
nothing is written anywhere. A receiver that named slots through a buffer it has
lost is treated as one with no buffer. `SetIPCBuffer` on a thread that waits ends
the wait with `Cancelled`, as `SetRoot` does (C47-1).

**Capabilities by a trap.** The two passes of §6.1.1 as they are in
`core/src/wait.rs`: the first checks every item, every destination, the receiver's
buffer and the count of words against the state as the send found it; the second
moves the capabilities and copies the words and cannot fail. A refused transfer
changes nothing, the receiver's buffer included.

**How it is checked.** The model gets the buffer as a thing a thread has (the frame
and its counts), not the words. The lockstep harness's tags (C-IPC-2) grow to the
buffer's words, and in the worlds with cores the hardware stand-in records what
`deliver` writes and compares it with the tag expected for that thread (the
review's extension). Planted faults for each refusal above.

**Open questions for the review.**
1. Refuse (as above) or cut short a long message for a receiver with no buffer?
   Refusing keeps "nothing is dropped silently"; it also lets a server without a
   buffer bound what clients can make it copy.
2. Is a copy of 2 KiB under the lock acceptable beside the 2 MiB zeroing of C-T-11?
3. Capability names in the buffer, or in three more registers? The buffer costs a
   read of shared memory, once; registers are full on x86-64.

**The review's answers (2026-12-24, nothing High).** Refuse, never cut short. A copy
of 2 KiB under the lock is fine. Capability names in registers if three slot
addresses fit beside the header and the deadline, otherwise from the buffer, once.
Three points to build in: one frame as the buffer of both sides is defined and
tested; the copy is one pass that reads nothing back from a buffer; the ABI says
that a caller keeps its buffer while it waits.

**As built (2026-12-24).** As the note says, with these choices and differences.

- **Errors.** A sender with no buffer whose message needs one: `NotConfigured`,
  nothing changed. A receiver with no buffer met by such a message: the sender has
  `NotAccepted` and the receiver waits on. A queued caller that has lost its buffer
  when a receiver meets it is sent away with `NotConfigured`, which costs the
  receive one unit of its budget like any caller sent away. An answer too long for
  a caller that has lost its buffer lets the caller go with `NotAccepted`; no
  capability of the answer moves, and the server is told so as for an answer whose
  capabilities found no room (C-K4-1). A server with no buffer that would answer
  at length has `NotConfigured` and its caller still waits.
- **Losing a buffer ends no wait.** Only `SetIPCBuffer` on the thread does
  (`Cancelled`). A buffer taken away by a revoke or a delete is found missing at
  the meeting, where both sides are judged anyway. The thread gives up no revoke
  of its own for it either.
- **A frame that still has an executable mapping being removed** on some core is
  `Busy` to `SetIPCBuffer`, as it is to a mapping for writing.
- **One frame as both buffers.** Allowed. The words are where they are to be and
  nothing is copied.
- **The copy.** One pass, each word read from the sender's frame once and stored
  in the receiver's. The count comes from the header the kernel took from the
  register at the trap and kept in the thread object; no header and no count is
  read from a buffer. At most 234 words, beside the 2 MiB a `Retype` zeroes under
  the same lock (§8).
- **Capability names are in the buffer** (words 240 to 245 to send, 248 to 250 and
  251 to receive, `columen_abi::buffer`): x86-64 has two registers free beside the
  header, the deadline and six words, not three. Each word is read once at the
  trap, into the kernel's variables; a word that is no way to send a capability
  (`columen_abi::Transfer`) or no statement of what is taken (`columen_abi::Taking`)
  is `BadArgument` and nothing is looked up. A thread with no buffer names no slot
  to receive into and accepts as §6.1.1 says by default.
- **Where.** Model: `threads.rs` (`set_buffer`, the third slot), `wait.rs` (a
  message is long or not; the model has no words). Kernel: `core/src/threads.rs`,
  `core/src/wait.rs` (`copy_words`), `kernel/src/call.rs` (`given`, `taken`,
  `sent_by`). How each is checked: core spec §4i, hal spec §10zb.

### 6.2 Passive servers, and their limits

A **passive server** has no budget of its own; during a call it runs on the caller's
SchedContext, so the caller pays for the work. This is allowed for `Call` only, under
rules taken from seL4 MCS practice:

- **A lent budget can run out mid-call.** The kernel then sends a timeout fault to the
  server's timeout endpoint. Policy lives there: every passive server is started with a
  small emergency budget used only to abort the request cleanly and reply with an error.
  A server that cannot abort cleanly must not be passive.
- **Revoking a lent SchedContext completes in the kernel.** `Revoke` or `Unbind` on a
  SchedContext that is lent takes it from the server at once: the server stops running
  on it, the caller's `Call` fails, and the server receives a timeout fault as a notice
  to clean up on its emergency budget. The revoke never waits for the server, so a
  server cannot hold a client's budget.
- **Priority inversion is bounded, not impossible.** A single-threaded server busy with a
  low-priority client makes a high-priority client wait for that one request. Endpoints
  queue by priority, the server runs at a ceiling priority set by the supervisor (at
  least that of its highest client), and each request is bounded by the server's own
  per-request limit enforced through the timeout fault. Services with realtime clients
  (audio, the compositor) use rings and their own threads instead.
- **Active servers** (their own SchedContext, assigned by the supervisor) are the default
  for anything asynchronous or long-running. They account work per client themselves,
  from the badge on each ring; the kernel does not do it for them.

#### 6.2a Lending, as built (2026-12-25; step 1 of two, the build not yet reviewed)

Step 1 is the lending itself. Step 2 is the timeout message, the thread's slot
for the capability it goes to, and the emergency SchedContext. **Until step 2
is built there is a gate (review finding C-L-3, High as a gate): no passive
server serves an endpoint that an untrusted cell can call.** The reason is the
last limit below. The code may be on main; the root task's own passive servers
are not to be used with app cells.

- **When time is lent.** At a meeting of a `Call`, or of a fault report, where
  the receiver is bound to no SchedContext and the caller is bound to one, the
  caller's SchedContext is bound to the receiver. A receiver with time of its
  own is lent nothing (an active server). `Send` lends nothing. A thread that
  lacks only a SchedContext may receive (that is the receiving half of a
  passive server's `ReplyRecv`, and its first `Recv` once its time is taken);
  every other call still wants a thread that can run.
- **The stack.** A SchedContext that is lent names the Reply object it last
  went through and how deep it is; each such Reply object names the
  SchedContext and the Reply object below it. A server running on lent time
  that calls another passive server lends it on. `MAX_LEND_DEPTH` is 8: a
  meeting that would lend deeper is refused, and the error (`TooDeep`) is the
  caller's, like every other fault on the caller's side of a meeting; a caller
  that waited in the queue is sent away with it and the server waits on.
- **How it comes back.** Whenever a Reply object lets its caller go (the
  answer, the caller's deadline, its suspension or deletion, the Reply object
  or the endpoint deleted, the caller's capabilities gone), in that same step
  the Reply objects above it in the stack forget the SchedContext, the thread
  that had it loses it, and the caller is bound to it again. Servers further
  down the chain that were working for that caller simply stop, with no time,
  until someone lends to them again; their later answers move nothing. This is
  a limit until step 2 tells them.
- **A caller that is gone.** If the caller no longer exists, or is being
  destroyed, the SchedContext is left bound to nobody. Whoever holds a
  capability to it with the write right can bind it again; what it had used of
  its budget stays used (a SchedContext that was out of time is still out of
  time when it is next bound).
- **Unbind and deletion.** `SchedContext.Unbind`, or the end of the last
  capability, on a SchedContext that is lent ends the first lender's call with
  `Cancelled`, which brings it back as above, and then takes it from that
  lender. This is one step in the kernel and waits for no server (the second
  rule of §6.2).
- **What is refused while lent.** A SchedContext that is lent is bound to no
  other thread (`AlreadyMapped`), and a thread that has lent its SchedContext
  is bound to no other until its call ends (`AlreadyMapped`). The second rule
  keeps a lender's deadline where the lent time is, below.
- **Deadlines and cores.** A lender's deadline is kept on the timer of the core
  that runs the thread which has the lent time: it is put on the
  SchedContext's core at the lending, and moved (for at most eight lenders)
  each time a core takes that thread to run, and at the end of a call after
  which the calling thread runs on (review finding C-L-14: a thread on its
  reserve that receives and meets a caller with time goes on at once on that
  caller's time, and no core takes it). It does not move when
  `SchedControl.Configure` moves the SchedContext, because the thread runs on
  where it ran until it next leaves that core. So the timer that ends a
  lender's call fires on the core where the server runs on its time, and that
  core stops running the server in the same entry; no other core has to be
  told (review findings C-L-1 and C-L-5). Every other way a call ends is a call of some
  thread and goes through the records that stop a thread on another core.
- **Limits of step 1.** (1) Nothing tells a server that the time it was lent
  is gone: it stops where it is. (2) The receiving half of a passive server's
  `ReplyRecv` can come back `Preempted` when more callers have to be sent away
  than one entry sends; the answer is given and the time with it, so the
  server has no time on which to receive again, and never serves again. Any
  client can bring that about by queueing unservable callers, which is why the
  gate above stands. Both limits are those of a server without a reserve:
  §6.2b.

#### 6.2b The reserve: a passive server left without time (as built 2026-12-25; step 2, reviewed)

Step 1 leaves a passive server dead in two cases, and any client can bring
about either: (a) the receiving half of its `ReplyRecv` comes back
`Preempted` after the time went back with the answer (finding C-L-3); (b) the
caller's call ends while the server works on it (a short deadline is enough),
the time goes back, and the server stops in the middle of the request and
never comes to receive again. Both are the same fault: a thread that has work
to do and no time, with nobody who will lend it any. One mechanism answers
both, and it needs no message.

- **The reserve.** A thread may have a reserve: a SchedContext that the
  kernel binds to it only when it would otherwise be left with work and no
  time. `Thread.SetReserve` sets it and needs the write right on both
  capabilities. The thread names the SchedContext and the SchedContext names
  the thread (a link like the one between a thread and its bound
  SchedContext, written at both ends together; no slot of the thread holds a
  capability for it). A cell that is given neither a writable capability to
  its own thread nor one to the reserve cannot change it. The supervisor
  that starts a passive server gives the reserve a small budget and a period
  with `SchedControl.Configure`, as for any SchedContext. Whoever holds a
  writable capability to the reserve takes it back with `SchedContext.Unbind`
  on it; that, and not revoking a copy the cell holds, is the way.
- **The one rule.** A live thread that has a reserve is never left with no
  SchedContext and no wait. Wherever that would happen the reserve is bound:
  lent time is taken from it while it works (its caller's call ended, by a
  deadline or otherwise, or the lent time was unbound); a wait of its own
  ends and it has no time (a message that is no call, or a notification,
  woke it: nothing was lent; or an answer came to a call it made); its own
  SchedContext is unbound or deleted; or the reserve is set on a thread that
  is already in that state. The kernel proper does this in the one place
  every loss of time and every end of a wait comes to (`requeue`).
- **When it comes off.** When the thread comes to wait in a receive, which is
  the passive state; and at a meeting in its receive with a caller that
  lends, where the reserve comes off first and the caller's time is lent as
  in step 1. A thread that makes a call of its own while on its reserve keeps
  it through that wait.
- **A change of time is a new turn.** Whenever the time a thread runs on
  becomes another SchedContext, the reserve in place of lent time or lent
  time in place of the reserve, the core that runs it stops running it at
  once, counts the old time up to that moment, and the thread waits its turn
  in the queue of the core the new time is on. That holds with a budget and
  without (review finding C-B-9). So a server that falls back to its reserve
  runs behind the threads already waiting there, its timed-out caller among
  them on a single core, and a reserve never keeps a core that only lent
  time put its thread on.
- **Used up, it still lets the thread wait.** The answer that gives a caller's time
  back can leave the server on a reserve with nothing left in it for this period. The
  receive that follows waits all the same, as for a thread with no SchedContext
  at all, and the next caller's time serves it (review finding C-L-15).
- **Never lent.** A reserve is not lent and is not counted as time a receiver
  has when lending is decided. A `Call` by a thread that runs on its reserve,
  meeting a receiver with no time at all, is refused at the meeting with the
  caller's error `NotConfigured` (a queued caller is sent away with it). When
  the receiver has time of its own, or runs on its own reserve, the two meet
  and nothing is lent: each goes on on what it has. The depth limit of §6.2a
  holds for a receiver on its reserve as for one with no time.
- **What is refused.** `Thread.SetReserve` answers `AlreadyMapped` if the
  thread has a reserve, or the SchedContext is bound, lent (also when nobody
  holds it) or a reserve already. `Thread.BindSchedContext` refuses a
  SchedContext that is a reserve (`AlreadyMapped`).
- **A reserve has time in it** (review finding C-L-16). `Thread.SetReserve`
  answers `NotConfigured` for a SchedContext with none, and
  `SchedControl.Configure` answers `AlreadyBound` to a budget of nought for one that
  is a reserve: whoever would take that time takes the reserve, with
  `SchedContext.Unbind`. A used-up reserve is filled again in its next period; an
  empty one would leave a server where it stands for good, with the caller it
  holds.
- **Taking it away.** `SchedContext.Unbind` on the reserve ends the link; if
  the thread runs on it, the thread has no time from then and gives up a
  revoke it had begun, as at any unbinding. Deleting the thread or the
  SchedContext ends the link too.
- **What the server sees.** Nothing new while it works: it goes on where it
  was, at the reserve's rate. Its answer to the request that died finds
  nobody, and its `ReplyRecv` receives all the same (§6.1.2, finding C-L-6),
  so the ordinary loop does not spin on the reserve. A server whose lent time is merely out of budget
  for this period waits for the refill like any thread; the caller's remedy
  is its own deadline, which brings the reserve in.
- **Case (a), bounded.** The answer gives the time back and the server is on
  its reserve before the receive half begins, so a receive that comes back
  `Preempted` leaves it able to run and it makes the receive again. Each
  caller sent away stays sent away. A good caller behind N unservable ones is
  reached after at most N divided by the per-entry bound (32) entries, all of
  them charged to the reserve; out of budget, the thread waits for the next
  period and goes on from the head of the queue.
- **What a client can still do.** Make the server finish one request on its
  reserve: the next callers wait for that request at the reserve's rate. That
  is the bounded inversion of §6.2 (one request), now at a slower rate chosen
  by the supervisor: per dead request, at most its remaining work at the
  reserve's rate. A client that cuts every call short can so hold all clients
  to about the reserve's rate (review finding C-L-4; who pays for that is §6.2e). A server
  that must drop a dead request at once needs to be told; the timeout message
  of §6.2, or a signal it can poll, would do that and is left for a later
  step, since nothing stays dead without it. Until then a passive server is
  for trusted cells, and for app cells only with a reserve sized for this.
- **What a sender can do.** A passive server pays from its reserve for every
  message that is no call and every signal of a notification it listens to:
  nothing is lent with those. A client with a capability to send, or one that
  may signal, can so make the server work at the reserve's rate with no call
  at all. It is bounded by that rate, and callers are still met in their turn
  (§6.3a). A server that hands out such capabilities sizes its reserve for
  them.
- **A request finished on the reserve** cannot call a passive server that has
  no reserve bound; it is dead already.
- **A thread without a reserve** behaves as in step 1 and stays under the
  gate.
- **Departures from the design note this section replaced.** The note held
  the reserve as a child copy of the capability in a slot of the thread; the
  build uses a link, which needs no fourth use of a thread slot and makes
  `SchedContext.Unbind` the way to take it away. The note listed three cases
  of binding; the build has the one rule above, of which they are instances,
  and which also covers a server woken by a message that is no call. The note
  said the dead request's answer fails with `PeerGone`; a plain answer gets
  `ReplyUsed`, as for any Reply object that holds nobody, and `ReplyRecv`
  goes on to receive.
- **Evidence.** Model and kernel in lockstep: a three-core walk with reserves
  that counts threads on their reserve and, of calls made by such a thread, a
  receive that came to wait, one that met a lending caller, that caller's
  time being on another core, and a call refused because a reserve is not
  lent; a step-by-step test (set, used, a revoke given up when it is taken
  away, lent time that nobody holds refused as a reserve). In the model, 20
  unservable callers ahead of a good one at 2 an entry: nine entries are
  `Preempted` and the tenth meets the good caller. Through the traps on the
  host: a caller's deadline passes mid-request and the server goes on on its
  reserve, its answer fails, it serves the next caller on that caller's time;
  two threads on their reserves meet and nothing is lent; the depth limit
  with the last server on its reserve; 33 unservable callers ahead of a good
  one, where the first receive on the reserve answers `Preempted` with 32
  sent away and the second meets the good caller. In the model, the reserve's
  budget ending in the middle of that work: out of time until the period
  ends, then on from the head of the queue. Two boot cases in the test image.
  29 faults planted in the model and the kernel proper were each found.
- **Gate C-L-3** is closed for servers with a reserve (reviewed 2026-12-25,
  no High). It stands for servers without one.
- **The rule for a server, as the gate now reads** (reviewed 2026-12-25).
  A passive server may serve app cells when (1) it has a reserve, sized for
  the Sends and Signals it accepts, since those lend it no time and are paid
  from the reserve, and (2) it asks the Reply object for its meeting (§6.2c)
  at its cheap give-up points, and drops a request whose caller has gone.
  This is a rule for the server, not something the kernel enforces: the
  root task's design, which starts the system's servers and hands out their
  endpoints, is where it is kept.

#### 6.2c A server asks whether its caller is still there (as built 2026-12-25; step 3, reviewed)

Finding C-L-4: with the reserve, a server whose caller has gone finishes the
dead request at the reserve's rate, because nothing tells it. A client that
cuts every call short holds the server, and every other client, to about that
rate.

- **What the kernel already knows.** A Reply object holds its caller from the
  meeting until the caller is let go, by the answer or by anything else (a
  deadline, a cancellation, the caller's end).
- **`Reply.Meeting`.** Needs the read right and answers one word: the number
  of the meeting by which the Reply object came to hold its caller, or 0 if
  it holds none (a receiver that waits with it is no caller). The kernel
  counts the meetings of each Reply object from 1. A server asks at the
  points of its work where giving up is cheap, and drops a request whose
  caller has gone. It changes nothing and takes a fixed number of steps.
- **Why a number and not yes or no** (review finding C-L-7). A Reply object
  that lost its caller can be used in a later receive and hold another. A
  server with several requests in hand that asks about the first would be
  told "there" for the second. A server that reuses Reply objects so keeps
  the number it read when it took the request, and any other answer later
  means that request's caller has gone. The number is not delivered with the
  receive: every register of an answer has a job, so a server that needs it
  asks once at the start of the request. One that uses a Reply object for
  one request at a time needs only "not 0".
- **`Reply.Lost`.** Needs the read right and answers one word: how many
  callers the Reply object held and let go without an answer. That is what
  sizing a reserve needs. The status of the `ReplyRecv` itself says
  `ANSWER_LOST` too (§6.1.2, since 2026-12-27); the count also has the callers
  a server never tried to answer.
- **Why a question and not a message.** It is authoritative and per request:
  it names the Reply object of the request and nobody can forge it. A timeout
  message (§6.2) needs an endpoint, a thread to hear it and a way to
  interrupt the one that works; a bit signalled on the server's bound
  notification can be forged by whoever may signal it, does not say which
  request, and is not heard by a thread that works or waits in a call of its
  own. Either can be added later as a hint that says "ask now".
- **What it costs, and the bound.** One trap for each question. A dead
  request costs the server at most its work up to the next question, at the
  reserve's rate, and C-L-4's bound becomes: per call cut short, at most the
  longest stretch of work the server does between two questions. A server
  that never asks is where it was.
- **What it does not do.** A server waiting in a call of its own (to a
  server further down) cannot ask until that call ends; its own deadline on
  that call is the remedy, as for any caller. That call runs on the time its
  caller lent, so its deadline should not be later than the caller's. A
  server whose lent time is merely out of budget is not running and asks
  nothing; that is the caller's to end, by its deadline.
- **Evidence.** The model and the kernel keep the two counts alike (compared
  for every Reply object after every step of the lockstep runs). Model test
  `a_reply_object_says_whether_its_caller_is_there` (a waiting receiver, a
  caller met either way round, answered, cancelled, deleted, the next caller
  under another number, the rights, a Reply object made anew). Through the
  traps, in the reserve's host test: the server asks while its caller is
  there (2, none lost), after the caller's deadline (0, one lost), and after
  the same Reply object has met the next caller (3, not the 2 it had kept).
  15 planted faults, all found. No boot case: kernel logic only.
- The two questions are steps of the model-and-kernel walks too: asked of a
  Reply object that holds a caller, of one that has lost one, and of what
  will not say, with the same answer from both each time.
- **C-L-4** is closed as a kernel finding (reviewed 2026-12-25, of
  2a9e94b7), and C-L-7 with it. What is left is the rule for the server in
  §6.2b, and the cost for a server that does not ask.

#### 6.2d A hint that says "ask now" (as built 2026-12-26; reviewed)

§6.2c left a server to ask at its give-up points, one trap a question. A
server that asks often pays for it on every request, and one that asks
seldom works on for callers that have gone. The hint makes "nothing has
changed" free, so that the question is asked only when it can say something
new.

- **What it is.** One word of the server thread's message buffer, word 252
  (the first after those the layout of §6.1.3 names). The kernel adds one
  to it whenever a Reply object lets a caller go without an answer and the
  thread that took that caller in its receive is this thread. It wraps. The
  server reads the word as plain memory, with no trap; when it is not what
  it was at the last look, the server asks `Reply.Meeting` for the requests
  it has in hand. The word says "ask now" and nothing more: which request,
  and whether one has gone at all, is the question's to say.
- **What the kernel must remember.** A Reply object that holds a caller
  names the thread that received with it, by object and birth stamp, from
  the meeting until it lets the caller go. A thread that is gone, or has no
  message buffer by then, gets no hint.
- **A write the thread did not ask for.** Until now the kernel writes a
  thread's buffer only in that thread's own receive or answer. This write
  comes when a deadline, a cancellation or the caller's end comes, on any
  core, while the server may be running on another. It is one word, stored
  under the kernel's lock in a fixed number of steps. The buffer's frame is
  already counted as written by the kernel for as long as it is a buffer
  (it cannot be sealed or run), so no rule of §3.5 is touched.
- **Why it cannot mislead.** Only the kernel and whoever can write the
  server's own buffer frame can change the word. A wrong value costs the
  server a needless question or a missed hint, which leaves it where §6.2c
  alone would: the answer of `Reply.Meeting` stays the authority.
- **What it tells whom.** The word counts departures of the server's own
  callers, which `Reply.Lost` already tells it. A server that maps its
  buffer's frame into another cell shows that cell the count as well; that
  is the server's choice, as with every word of its buffer.
- **What it does not do.** It wakes nobody. A server that waits in a call
  of its own does not look at memory, and hears of a caller's departure
  only when that call returns; ending such a call early needs the timeout
  message of §6.2 or a cancellation by the kernel, and is not in this step.
- **Bound.** C-L-4's bound, "per call cut short, at most the longest stretch
  of work between two questions", becomes "between two looks at one word",
  and a look costs a memory read.
- **Settled in review.** A count, of 64 bits, and the server compares with
  the value it last saw. A hint for every server, with lent time or its own:
  the Reply object alone decides. The write goes to a buffer whose thread
  runs on another core without telling that core; it is one aligned store,
  so a read is never torn, and the server may see it late: the answer of
  `Reply.Meeting` is the authority and no ordering is owed.
- **The buffer is found when the kernel writes** (review finding C-IPC-7).
  The Reply object remembers the thread, never a frame. A frame remembered
  from the meeting could be revoked and be another cell's memory by the time
  the caller leaves. If the thread has another buffer by then the hint goes
  to that one; with none, or with the thread gone, nothing is written.
- **The word is the kernel's alone.** No message reaches word 252 and none
  carries it: a long message ends at word 233.
- **As built.** In the model, in the kernel proper and in the lockstep
  harness, which follows the word of every message buffer after every step.
  No new call and no change in the traps. Tests and planted faults are in
  the findings register (C-IPC-7). Not built: a root image case; the word is
  kernel logic with no processor behaviour of its own.

#### 6.2e What a cut call costs a reserve is owed by the time it was cut from (as built 2026-12-29)

Findings C-L-4 and C-SC-18. A caller that breaks its call off (its deadline, a `Suspend`, the end of its thread, its time called back) has its time back at
once, and the server finishes the request on its reserve (§6.2b). Nobody paid for that: a program that broke off
every call had up to six tenths of its own time on top, from the reserves of servers that others need. Now it owes that time.

1. **Who is marked.** When a Reply object lets its caller go **with no answer**, the context lent through it comes back. Every server that loses
   it there, the one that had it and those in between that wait for a server further on, is marked with that context, by address
   and birth stamp. No link is kept: the context may go at any time, and then nobody owes. Only a server with a reserve is marked, and only where both the
   reserve and the context have a budget. An answer marks nobody, and neither does the end of the Reply object itself: a server that gives it away with a caller in it does that of its own accord.
2. **What is owed.** What a marked server's reserve is charged, the context owes as well: a debt, which its next budgets repay (§8.2 point 3a). Nothing is taken from what is left of the
   budget that runs, so whoever runs on it, on whatever core, is not stopped, and no timer is set again. The reserve pays as before: a server never has more time by this. What is owed so counts as run
   on the context: `SchedContext.Consumed` says it.
3. **How much at most.** For each server marked, one budget, the smaller of the reserve's and the context's own. Then the mark is dropped, and the rest of what that server does is
   nobody's. So a server that never comes back to receive costs the caller that budget once and not in every period, and no server can bill a caller for more than it broke off (the reviewer's condition).
   The context keeps the sum of what may yet be charged, never more than one budget of its own at a time, in parts of its budget (sixteen bits; a part is less than a sixty-thousandth, or one count).
4. **Until when.** The mark goes when the server comes to wait in a receive, meets a caller there, or is told of bits. If it is on its reserve and
   meets a caller that is on its own, it takes that caller's mark over: the work goes on for the same context, within the same bound. A mark of its own, for another context,
   is dropped there: that request is behind it, and that context owes what was spent until then and no more. It goes with the reserve, too.
5. **Repaying.** A budget that was used up is filled less what is owed, as before. One that was not used up, whose period went by, is now begun less what is owed as
   well, but never less than half of it: the thread is on its way to a core. Other words by `SchedControl` forgive no debt, but nothing more is charged for calls cut before them.
6. **Not paid.** Time without an end owes nothing, as it has no budget to repay from. An active server pays for itself, as always. A reserve without a budget is counted by no core and charges nobody.
7. **Where it is kept.** Two words of the server's thread for the mark, and two of the core's block: the mark as it was when the core last counted, since a core counts at the end of a
   step in which the mark may have gone or changed. That step is the old one's.

### 6.3 Notifications

A word of event bits. `Signal` never blocks. Interrupts, ring doorbells, timers and
thread wake-ups land here. A thread can be bound to one notification and then receives its
bits while waiting on an endpoint too.

As modelled (`columen/model/src/notify.rs`, 2026-12-23; the kernel code follows it):

- `Signal` adds the bits of the capability it is made through (its badge; bit 0 for a
  capability with none) and needs the write right. It is one step: no loop, never put
  off, and it touches at most one thread. An interrupt makes the same step.
- `Wait` needs the read right and takes the whole word, leaving nought; with no bits it
  waits. Bits are neither lost nor shown twice.
- **One thread waits at a notification, not a queue** (this replaces "a queue of waiting
  threads" of earlier revisions). A queue would have to be walked, by a step that must
  not loop, past waiters that can no longer be served. A second thread that would wait
  gets `AlreadyBound`: a fault in how the cell was put together, not a state to try
  again in. The read right on a notification is the right to be its one consumer and is
  handed to one; whoever holds it can take the place and the bits. What needs many
  threads behind one event gives each its own notification (§6.5).
- The waiter is judged when the signal comes, as a receiver is at a meeting (§6.1.2): its
  capability must still be there with the read right. One that fails gets its error and
  none of the bits. It is judged the same way when another thread comes to wait, and
  then loses the place (review finding C-N-1), so a thread without authority never keeps
  a rightful consumer out.
- Suspending or destroying the waiter, giving it another address space or root, or the
  notification's last capability going ends the wait in the same step. A notification
  is never destroyed in steps.
- Nobody begins to wait at a notification whose memory is being taken back.
- Not yet: the `hint`.

#### 6.3a A notification a receiver also listens to, as built (2026-12-25)

A server that waits at its endpoint must still hear of an interrupt or a timer.
`Thread.BindNotification` binds a thread to a notification its caller names, or to
none (all ones). It needs the write right on the thread and the read right on the
notification.

- **The thread holds the capability itself** (review finding C-F-5, asked for here
  too): a child copy with the read right alone, in a slot of the thread's own that no
  address reaches, as its fault endpoint is kept (§4.3a). What runs in the thread needs
  no capability to its notification, and nothing it does to its CNode stops it
  hearing; a new root changes nothing. The copy counts: a notification lives as long as
  a thread is bound to it. Revoking the capability the copy was made from takes
  the copy. A receive that listens there then ends with `PeerGone`; a thread that is
  not in such a receive is not told, and its next receives listen to nothing.
- **A receive looks at the notification first.** If the notification has bits when the
  thread makes `Recv` (or the receiving half of `ReplyRecv`), they are the answer,
  before any caller that waits: the status is success, the bits are where a badge would
  be, the header is the kernel's mark alone (bit 33, `columen_abi::NOTIFIED`, which no
  program can send), there are no words, and the Reply object the receive brought holds
  nobody. The callers stay in the queue for the next receive.
- **Bits do not answer twice running while a caller waits** (review finding
  C-N-3). Bits gather in one word, so whoever may signal needs no flood to be
  first every time: one bit set between each two receives would do, and a
  server often hands the right to signal to its clients. So a receive that
  follows one answered at once with bits meets a caller that waits first, and
  the bits wait for the receive after it; with nobody to meet, the bits answer
  as before. A caller in the queue is therefore met within two receives,
  whatever is signalled. The thread keeps one flag for this: set by a receive
  answered at once with bits, cleared when a receive meets a caller or comes to
  wait. In such a receive the callers that can no longer be served are sent
  away before the bits answer, each for a unit of the receive's budget, as in
  any receive that looks at the queue: so what holds is that a receive that is
  *refused* changes nothing, not that one answered with bits changes nothing
  else. A receive that comes back `Preempted` keeps the flag, and looks at the
  callers again when it is made again, not at the bits.
- **While it waits it has the notification's one place** (§6.3), beside its
  place among the endpoint's receivers. If another thread has that place and
  can still be served, the receive is refused with `AlreadyBound` before
  anything changes; one that can no longer be served is sent away, as a thread
  that came to wait there would send it.
- **A signal ends the receive** in the signal's one step: the thread leaves the
  endpoint's queue, its Reply object is free, and it is answered as above. It
  has the right to the bits for as long as it listens, since losing its copy ends the
  receive. What arrives is a notification's answer and never a message: no
  caller was met.
- **Every other end of the receive frees the place** in the same step: a caller
  or a send that meets it, its deadline, a suspension, a new root or address
  space, its Reply object or the endpoint going.
- **Binding again or unbinding while it waits** is one step: the place is free
  at once, the thread goes on receiving at the endpoint alone, and the new
  notification counts from its next receive: a rebind takes effect at the next
  receive, never in the one that waits.
- A thread may still wait at the same notification with `Wait`; it is then a
  waiter like any other.

### 6.4 Rings: the asynchronous path

A ring is frames shared between two cells, a single-producer/single-consumer buffer in
them, and a notification each way. The kernel is not involved except for doorbells.

- **Requests and completions are ring entries.** A client submits many requests and
  awaits completions; this is what `CallAsync` was meant to be in revision 1, without any
  kernel object.
- **The client supplies the ring's memory**, out of its own allowance, when it opens a
  connection. A client can therefore have only as many requests in flight as it paid for,
  and a full ring is the client's own back-pressure. No server-side queue can be filled
  by a hostile client.
- **Doorbell suppression** by event index, as virtio does: a producer signals only when
  the consumer is waiting.
- **Each side treats the other as hostile**: every index and length read from shared
  memory is validated, and read once.
- **Cancellation:** abandoning a request does not stop the server's work. Protocols are
  idempotent and carry an epoch; a late completion is discarded.
- **A ring's owner can end it by sealing the frames.** The other side then gets `Sealed`
  when it next maps the ring writable, and treats that as the connection closed (§3.6:
  sealing is the owner's operation).

### 6.5 Sealed objects

Immutable payloads (a Fresco scene, a file block, an update chunk) travel as a capability
to a sealed frame (§3.6), minted by the memory manager or the store (§3.4). The receiver reads
exactly what the sender produced, with no copy.

### 6.6 Async first, on an ordinary CPU

Karythra, Shankar's hardware design, has mailboxes whose waits are nearly free because
its scheduling unit parks and wakes tasks in silicon. On Arm and x86 a wake is a scheduler
pass, plus an interrupt between cores, plus tens of microseconds if the target core was
in deep idle. So:

- **Small control requests use `Call`**: one trap each way, a direct switch on the same
  core.
- **Throughput paths use rings**, where one wake carries many requests.
- **Waits carry a hint** (Karythra's `AWAIT.L1` … `AWAIT.USER`), which chooses between a
  short spin and a deep idle state (§9).
- **Hot pairs** are placed on one core, or the receiver waits on the ring's memory in user
  space where the CPU allows it (`WFE`/`WFET`, `UMWAIT`), within its budget.

M1 measures all three (call, ring with doorbell, ring with user-space wait), same core and
across cores, idle states on and off. The split between `Call` and rings is revisited if
the numbers say otherwise.

### 6.7 Synchronisation

**In the kernel:** the one lock of §5.4, used by the rules of §5.5; IPIs with bounded handlers; no sleeping locks,
RCU or reference counts. arm64 requires LSE atomics.

**In user space**, a library (`atrium-sync`) in the style of Rust's `parking_lot`:

- A lock is an atomic word; uncontended operations never enter the kernel.
- **Every thread has its own notification.** A contended thread adds itself to a queue
  kept *in user space* (a table of wait queues keyed by lock address), then waits on its
  own notification; whoever unlocks takes a thread off the queue and signals exactly that
  thread. No kernel change is needed, and there are no collisions or wake storms.
  (Revision 1 hashed locks onto shared notification bits; that is dropped.)
- Mutex, read-write lock, condition variable, semaphore, barrier and once are built on
  this, as is the async executor's parking.
- **Read-mostly data:** publish a sealed snapshot and swap one pointer.
- **Between cells: no shared locks**, only the rings of §6.4.

FreeBSD's `_umtx_op`, including priority-inheritance and robust mutexes, is implemented
by the personality library on top of this (system spec §5.5). The kernel has no futex.

### 6.8 Aqueduct

A connection is an endpoint capability for control and a ring for traffic; the envelope
is the message; CAS payloads are sealed objects; "who is calling" is the badge.

## 7. Devices: what the kernel provides

Driver structure, power and restart are in the drivers spec. The kernel provides three
mechanisms.

### 7.1 Interrupts

- **Level-triggered lines** are masked at the controller when they fire and stay masked
  until the driver's `Ack`. A stuck line delivers one interrupt per acknowledgement.
- **MSI and MSI-X are not masked per interrupt** (that would mean the kernel writing
  device registers, or slow updates to the remapping table). An arriving MSI sets its
  notification bit, which coalesces repeats: a bit already set wakes no one. Each arrival
  still costs a short, constant kernel entry.
- **Unanswered arrivals, not a rate** (changed with review finding C-H5-31; hardware
  layer design §5e): an arrival that finds the handler's last one not yet acknowledged
  is only counted, on the core it arrives on and without the kernel's lock. At a fixed
  count the kernel writes the handler's entry of the interrupt-remapping table disabled;
  `Ack` says that this happened and enables it again. So a device costs its target core
  a short entry for each arrival up to that count for each `Ack` of its driver, and no
  other core anything; a driver that never answers has its interrupt off. No timer and
  no period is involved.
- Interrupt remapping is always on, so a device cannot raise vectors it was not given.

### 7.2 DMA

A device function can reach memory only through its DMADomain. No domain, no DMA. A
mapping names a frame capability; revoking the frame unmaps it and waits for the IOTLB
invalidation before the memory is reused. Devices without an IOMMU in front of them are
not supported in version 1 (§15). Later they are, as a weaker and stated tier (§7.2a).

### 7.2a Devices with no IOMMU in front of them (decided, not in version 1, not built)

Most arm64 phone and tablet chips put no IOMMU before storage, USB or Ethernet. Shankar
decided on 2026-12-22 that Columen supports such devices as a clearly weaker class
(MK-D14). The proposal is
[2026-12-22-columen-dma-without-iommu.md](../reviews/2026-12-22-columen-dma-without-iommu.md)
and its review against the rules of this spec is
[2026-12-22-columen-dma-without-iommu-review.md](../reviews/2026-12-22-columen-dma-without-iommu-review.md).
What the kernel's part is:

- **Four classes of device function**, a fact of the hardware recorded in the platform
  description: **A** cannot write memory by itself; **B** is a bus master behind an
  IOMMU (`DMADomain`, as above); **C** is a bus master with no IOMMU that reads and
  writes only where its registers and descriptors point and runs no code of its own;
  **D** is a bus master with no IOMMU that runs firmware or cannot be bounded by owning
  some of its registers. Class D is refused unless a hardware firewall confines it.
- **The window.** A class C function reaches a fixed set of frames, its window, and
  data is copied in and out of it. The window is made of **exposed memory**: a third
  kind of untyped memory beside ordinary and device memory. The kernel marks it at boot
  from the platform description and at no other time; the mark is inherited; `Retype`
  makes frames from it and refuses every other kind, so no kernel object is ever where
  a device may write; it never returns to general use while the machine is up. An
  exposed frame is zeroed at `Retype` and mapped cached, as an ordinary frame, and is
  **never sealed, never mapped executable and never mapped into a DMA domain**
  (`WrongKind`), as a device frame: its bytes change when the device says so, whatever
  its holder promised (review finding N-1). The kernel takes none of its own memory
  from it. An exposed frame holds whatever the device and its guard allow: zeroing at
  `Retype` says nothing about the next moment, so each exposed range belongs to one
  device function for as long as the machine is up, and a new holder gets its frames
  only after the guard has stopped the device (reviewer, N-R2).
- **The kernel never acts on what a device can change between two reads** (reviewer,
  N-R1). The audit, with one refusal in the model's exhaustive worlds for each when
  this is built: an exposed frame is refused as an IPC buffer (`WrongKind`), and
  anywhere else the kernel would read a frame a cell names; a trap page, the boot
  information and an exec ticket all need a sealed frame, which an exposed frame
  cannot be; a thread's registers are in the thread object; `WriteFrame` is the
  boot's only; a page table cannot be made from exposed memory.
- **Where the windows are.** Boot refuses a window that overlaps any register the
  kernel drives, any device's memory, or an interrupt controller's message register:
  on arm64 a write to the interrupt translation service's register is an interrupt
  (reviewer, N-R3). Where a class C master addresses less than the machine's memory
  (many are 32-bit), windows go below that limit and the kernel's own memory and
  ordinary untyped memory above it, so that not even a wrong guard can point the
  device at the kernel; the boot record says for each such master whether that
  placement held.
- **Cached, for coherent masters only.** A master that does not take part in cache
  coherence, common on phone chips, needs cache maintenance around each transfer;
  that is the guard's work and part of its audit.
- **Tier 2, a region firewall.** Where the chip has a bus firewall that can confine a
  master to a memory region, the kernel's boot code programs it once so each master
  reaches its window and nothing else, locks it where the hardware can, and keeps the
  firewall's registers out of every device untyped object, as the IOMMU's. There is no
  kernel object for it: nothing is mapped or unmapped while the device runs, and a
  driver's restart needs no call. Resume does need the kernel: many firewalls lose
  their state with their power domain, so the resume path programs and locks them
  again before any device leaves reset (§9).
- **Tier 3, a guard cell.** With no firewall, a small trusted cell per controller
  family holds every register that decides where or how much the device writes, the
  registers that choose its DMA mode and the one that starts a transfer, and writes
  every descriptor (system spec §2). The kernel's part is the exposed mark and nothing
  else. **What the kernel then promises is weaker**: its own memory is safe from that
  device only as far as the guard, the controller's documentation and the boot chain
  are right (§10). The boot record states the lowest tier in use on the machine.
- **Boot.** On a machine whose devices are described and not enumerated, the kernel
  cannot look for a bus master nobody described; the platform description is trusted
  and measured. It refuses to start when a described bus master has neither an IOMMU,
  nor a firewall entry, nor a window with a class C mark.
- **Interrupts.** There is no interrupt remapping without an IOMMU. A wired interrupt
  cannot be forged; a message interrupt can be raised by any device that can write the
  interrupt controller's message register, and the window is what prevents that.
- **Open:** GPUs that reach memory through page tables of their own (N-8); which
  controller families are worth a guard (USB host controllers need a large one, N-4);
  whether the firewalls of NXP's and TI's chips can confine a master (unchecked).

Not in the model and not in `columen-core`. When it is built the mark goes into the
model first, beside the device mark, with its refusals in the exhaustive worlds.

### 7.3 Faults from hardware

| event | kernel action |
|---|---|
| IOMMU fault | recorded, rate-limited like an interrupt, sent to the device manager |
| corrected memory error | counted per frame, reported to the memory manager |
| uncorrected error in a cell's frame | the frame is retired; the cell gets a fault. Kernel copies between cells use machine-check-safe routines |
| uncorrected error in kernel memory | stop, save a crash record, reboot (§12) |
| a core stops making progress | watchdog interrupt (SDEI or NMI); the core is taken offline and its threads moved |
| thermal, power and firmware events | delivered as interrupts to the platform and power cells |

### 7.4 I/O ports (2026-12-30; reviewed, built)

**What needs them.** On x86-64 a few devices of the board have no registers in memory: the serial
port, the keyboard controller of most laptops (also of their built-in keyboard), the embedded controller
(battery, lid). No PCI device Atrium supports needs its I/O BAR. arm64 has no ports. The first two users are the
serial console driver ([columen-log.md](columen-log.md)) and the device manager.

**The object.** One control object, `IoPorts`, made at boot and given to the root task like the others of §3.2, on
x86-64 only. A capability to it carries a **range of ports in its badge**: the first port in bits 0 to 15 and how many, one at
least, in bits 16 to 32 (`columen_abi::ports`). The boot capability has all 65,536. A capability minted from one has a range **inside** the range of the one
it is made from, at any depth; the kernel compares, and refuses anything else with `BadArgument`. So a driver is handed its eight ports and no memory is spent on
an object for them. Who may use a port at the same time as another is for whoever hands the ranges out, as with a device
frame: the kernel keeps no list. Taking a range back is `Revoke` on the capability it was made from: a minted one never has the
owner's right, so whoever hands ranges out keeps an owner's copy.

This is a second meaning of the badge, for this one type: it is not opaque but read by the kernel. One function
gives a capability its badge, whichever call makes it (`derivable` in the kernel proper), and there the ranges are compared. The alternative
is an object for each range, made from untyped memory as an interrupt handler is. It would need a check that ranges
do not overlap, over a list that grows, and gives nothing the derivation tree does not give already.

**The two methods.** `IoPorts.Read`: a port and a width (1, 2 or 4 bytes), needs the read right, answers the value. `IoPorts.Write`: the same and
a value, needs the write right. All bytes named must lie in the range, and the value must fit the width. One access a call; no strings of accesses, no direct
access from user mode. The processor's own way (a permission bitmap of 8 KiB in the task state of the core, changed at every switch) is
not used: it costs every switch something for devices that move a few bytes a second.

**Where the access is made.** Under the kernel's lock, after the capability is found and before the lock is let go. So
when a `Revoke` has returned, no access through what it took away is still to come. An access takes about
a microsecond on a board and an exit to the host under a hypervisor, where it is as long as the host likes; it is
one access a call, and it is counted in the longest hold. One kind is longer on a board: where the firmware emulates a keyboard controller for a USB keyboard, an access
to 0x60 or 0x64 runs firmware code (review finding C-IO-1). The chipset sends the interrupt for that to **every** core, and the firmware keeps them until it is done, so the other cores wait as long
with the lock as without it (to be seen on a board: one such read is timed with the first boot there). What helps is to take the emulation away: the driver of a USB controller takes the controller over from the firmware
before the driver of the keyboard controller is started. That is the device manager's to order.

**What nobody gets.** The kernel keeps some ports for itself. An access that touches one with any of its bytes is refused whatever the capability says
(four bytes at 0xCF5 reach 0xCF8), with the error a port outside the range has. The kernel counts those refusals (a test image prints the count): there is one
only where whoever hands out ranges gave one that is too wide.

| ports | why |
|---|---|
| 0x20, 0x21, 0xA0, 0xA1, 0x4D0, 0x4D1 | the old interrupt controllers, which the kernel has masked |
| 0xCF8 to 0xCFF | the old way into configuration space (hardware layer spec, the bus) and the reset port in its middle |
| 0x00 to 0x1F, 0x80 to 0x8F, 0xC0 to 0xDF, 0x40B, 0x4D6 | the old DMA controller |
| 0x40 to 0x43 | the old timer |
| 0x61, 0x70 to 0x77 | what raises NMIs and what holds them back; the firmware's settings, in the same chip as the clock with the date |
| 0x92 | resets the processor |
| 0xB2, 0xB3 | runs the firmware's code |
| 0x2E, 0x2F, 0x4E, 0x4F, 0xCD6, 0xCD7 | the board's configuration and power management |
| the event, control, sleep, reset and firmware-call ports the firmware's fixed table (`FACP`) names | sleep and reset belong to `Platform`; the last runs firmware code that no rule of the kernel holds for |
| in a test image, the first serial line but for its last port, and the port that ends the run | the image writes there |

It is a list of what is known to be dangerous, so it is the weaker kind. The other kind, of what is known to be harmless, would
have to be read out of the firmware's byte code, which the kernel does not run. So the boot capability is as strong as the
root task, and is to go to the device manager only, which hands out ranges from a list of its own and no others. Two things stay with it. A driver of the keyboard controller can still reset the machine: that controller has the
line. And a PCI device's I/O BAR could be set on top of a port of the board by whoever writes configuration space: the device manager leaves
the decoding of I/O off in every function.

**Not here:** the date. Its ports are kept, for the NMI bit beside it; the firmware's word on the date at boot is to come with the boot information.

### 7.5 Who hears that a device's access was refused (built 2026-12-30)

§7.3 says it is sent to the device manager. This is how (core spec §4zb, hardware layer spec §10zo; the design was agreed with the reviewer).

**An interrupt handler for it.** The interrupt table of a group has 64 entries. Index 64, with a count of one, is not an entry of
the table: it is "the unit refused an access of this group". A handler is issued for it like any other, with the IrqControl capability and the
group's Device, and it has what every handler has: copies of its own of the Device's capability and the notification's, and nothing left when either is revoked;
one signal until it is acknowledged; what comes meanwhile is counted, and after three the source is switched off until then. (The first design bound
a notification to the Device. This one needs no new slot, and the rules, the model and the sweep are there already.) It takes none of a
core's vectors, for nothing arrives at one: the kernel makes the signal itself. Its core is given as nought.

**The question.** Whoever holds the Device with the write right asks how many refused accesses were read since the last question, and of the
last one the function's number, the address, and whether it was a read or a write. The answer clears the count. These come from the log, which a device
fills as it likes: they are said and never followed. The order for a supervisor is: wait, acknowledge, ask. Nothing is lost by it: the count is kept
over the acknowledgement, and a refusal between the last two is at most one signal more, which finds a count of nought. The answer has two marks beside:
**something may be missing** (an IOMMU's log was full, or the kernel had stopped its interrupt, below; then the count is "at least"), and **this
IOMMU cannot interrupt**, never or not at present: whoever wants to know asks from time to time until that is not said.

**The source is off unless somebody listens.** AMD's device table entry has a bit that holds back the events of its device (bit 98). The kernel sets it in
every entry, and clears it for a group while a handler of index 64 is bound, has its notification and is not switched off. So a device nobody watches cannot
fill the log, a storm costs a few events and one interrupt for each acknowledgement of its own supervisor, and one device does not hide another's refusal.
The unit is told to read the entry again. Nothing waits for that: what it logs before it has done so is read and counted.
When the bit is set, what is still logged is for nobody; when it is cleared, a refusal the unit judges by the old entry is one not told.

**The unit's interrupt is bounded by time.** That bit holds back refused accesses only. A device can also make the unit log interrupt requests it may not make, or malformed ones, as many as it
likes, and a supervisor that acknowledges at once hears its device's refusals as fast as they come. Reading the log is charged to nobody. So a unit may interrupt 32 times at once and
once in a millisecond for long, whoever is told and whatever they answer. Beyond that its interrupt is switched off, and every group with a handler is signalled once with the mark that
something may be missing. The first question or acknowledgement after time has given all of it back (at most 32 ms) switches it on; until then the answer says that the unit cannot interrupt.
The kernel sets no timer for it: a supervisor that wants to hear again asks again. The bound holds whatever the unit makes of the bit in its table.
**A storm behind one group can so hush the others of its unit** (C-RF-5): a device that is refused as fast as it can, with a supervisor that acknowledges at once, uses up what the unit may.
Supervisors of devices that behave are told so by the marks and ask from time to time while it lasts; it costs them prompt notice and nothing else. The remedy is the device manager's: stop the device that storms.

**Whose event it is.** The group of the function whose number is in the event. When the kernel issues a group's Device it reads the log to its
end and forgets what it had noted of that group, so nothing logged for an earlier holder is told to the next. What is logged while a handler is switched off is nobody's.

**What the kernel cannot tell apart** is a device that still works off its earlier holder's orders: its access is refused now, and now is when it is told. So
the device manager gives a group to somebody else only when the device has been stopped: bus mastering off in every function, then its reset.
The boot test issues a group whose device is still writing and looks that the new handler hears of nothing from before.

**When the kernel looks.** At each wait on a unit, as today; at the question; and at the unit's own interrupt, which comes to the boot core (by the message
address in the unit's PCI function, not through its own table; what the firmware had written there is written over and read back before the unit is on). A look reads the log to the end it had when the look began: at most its 256
events, from ordinary memory, in one hold of the lock.

**A unit that cannot interrupt** (its own function is in no configuration space the firmware names, or does not take the message) is said at boot.
Its refusals are noted when something else has the logs looked at, and the question finds them; its groups' handlers are signalled only when another unit interrupts. The device
manager asks from time to time on such a machine.

**An interrupt request that was refused** is in the log too. It is counted as today and told to nobody: the kernel refuses them itself for a handler that is switched
off. A storm of them ends as said above.

**Intel's unit** has a few registers for refused accesses and drops what does not fit, so there one device can hide
another's refusal; it is said here for when that unit is built.

**What the driver's supervisor does with it** is its policy: the kernel does not detach the device. Its next access is refused like the first.

## 8. Scheduling

Fixed priorities plus budgets: a thread runs only while its SchedContext has budget in the
current period. The compositor and audio get guaranteed budgets. Laminar's controller and
Moderamen's game mode become user-space policy that sets budgets and priorities. The
kernel has no tick: each core's timer is set for its next real deadline.

**The worst hold of the kernel's lock a program can cause, as measured
(2026-12-24, review finding C-T-11).** One `Untyped.Retype` of the largest frame,
2 MiB, zeroed with the lock held: 0.20 to 0.25 ms under KVM on a quiet host
(862,444 to 1,083,852 counts at 4.4 thousand million a second, 13 boots), every
other entry of the boot test below it. Every core's calls and interrupts, and so
every deadline, can be late by that much on top of the 19 to 47 µs a deadline is
late on an idle core. It is a hypervisor's number; the bare machine's is owed
(hardware layer spec §5d). **Since 2026-12-26 a `Retype` zeroes a step of 64 KiB
a call (§3.4a)**, so this is no longer the worst hold. Measured 2026-12-26 at
130e8db2 (3 runs of the boot test under KVM, 15 boots, host load 1.1 to 2.7):
the longest hold was 551,144 to 655,732 counts, 0.125 to 0.149 ms, in 14 of the
15 boots, and no entry zeroed more than 65,728 bytes (one step, a header and a
slot). That longest entry is not a zeroing step: it is the same call in all 14
(trap 0, message header 0x30100, 4,288 bytes zeroed), and which part of it
takes the time is not yet known; it is the next thing to cut. The fifteenth
boot showed 1,198,824 counts (0.27 ms) on another entry that zeroed 128 bytes,
while the host's load rose to 4.8: taken as the host running something else,
not as the kernel's, and not confirmed. Measured again 2026-12-26 at 29d602f5
with the holds told apart (3 runs, 15 boots, host load 0.7 to 2.6): an entry
that zeroes a whole step of 64 KiB holds the lock 60,500 to 94,160 counts,
14 to 21 µs; an entry that zeroes nothing at most 113,036 to 158,004 counts,
26 to 36 µs (0.11 ms in the boots with the IOMMU on). The longest is still
that one `Untyped.Retype` of a 4 KiB object, 563,244 to 829,708 counts, 0.13 to
0.19 ms: nine times a zeroing step for a sixteenth of the bytes, so it is not
zeroing. What it is, the kernel's own work in that call or the hypervisor
giving the guest that memory at its first touch, is not yet known.

### 8.1 Time for programs: a design note (2026-12-23; reviewed, no High; built for `Wait` in the model, the kernel code and the hardware layer; the rate page built 2026-12-24)

*Since 2026-12-31* the same page says, after the rate, which instructions all processors have, which extended registers are on and how large
their saved form is ([columen-vectors.md](columen-vectors.md) §3), so that no program has to ask the one processor it is on.

Shankar asked what a program that needs timing gets from the kernel. This is the
proposal, to be reviewed before the clock is built. It adds no object type.

1. **One time base.** The count of the processor's own counter (the invariant TSC on
   x86-64, the virtual counter on arm64), which the hardware layer already requires to be
   steady and reads its rate for at boot. Monotonic, never set, the same on every core:
   a started core whose counter is out of step with the boot core's is corrected at its
   start or the machine does not use it (quirk Q-11 becomes a rule with this step).
2. **Reading it costs no trap.** A program reads the counter with the processor's own
   instruction. To turn counts into nanoseconds it needs the rate, which the kernel
   publishes in one read-only page: a multiplier and a shift, an offset that is added to
   the count, and a version word that is odd while the kernel writes the page. The kernel
   writes it at boot and again whenever the counter itself has jumped, which it does
   across suspend-to-RAM on most machines: at resume the offset takes up the difference,
   so that the time a program computes never goes back (review finding C-T-2).
   The page is a frame of the kernel's own memory, handed to the root task at boot as a
   capability that can only be mapped for reading and never retyped, and the root task
   hands copies on.
3. **Waiting for a time.** Every blocking trap takes a deadline (§4: `Wait`, `Recv`,
   `Call`): an absolute count, not a length, so that a wait that is started again after
   a signal or a preemption does not drift; zero polls and all ones waits for good. The
   kernel sets each core's timer for the earliest deadline of the threads waiting on that
   core or the end of the running thread's budget, whichever is first (§8: no tick). A
   deadline that has passed ends the wait with `TimedOut` in the same step a
   cancellation does (§6.1); where the bits arrive and the deadline passes in one step,
   the wait returns the bits. How many threads wait with a deadline is the users' to
   choose, so the structure that finds the earliest must take a bounded step for each
   wait begun, ended or timed out, whatever their number, and the bound is asserted like
   the other bounds of work under the lock (review finding C-T-1): a heap whose links are
   in the thread objects, or a wheel of buckets as wide as the slack, decided when it is
   built. A thread whose time moves to another core takes its deadline along in that
   step.
4. **Timers.** Not an object. A program with several things to wait for waits on its
   notification with the deadline of its earliest timer; that is one trap for interrupts,
   messages from other cores and time together. A service that wants to wake others at
   times signals their notifications.
5. **Slack.** A deadline comes with a window (§9): the kernel may end the wait up to
   that much later, to end it together with another of the same core. The default
   window is fixed in this version; setting it per thread comes with the power work.
6. **The date.** Not the kernel's. A time service holds the real-time clock's driver
   and the network's time, and publishes "count at a known date, and the date" in a page
   of its own that programs map for reading, with the same version word. Setting the
   date changes that page and nothing in the kernel; no wait is ever measured in dates.

Open, for the review:

- *Who may read the counter.* A fine counter is what a timing side channel is measured
  with. The processor can make the instruction trap for chosen threads (`CR4.TSD` on
  x86-64, `CNTKCTL_EL1` on arm64). Proposed: every thread may read it in this version,
  and the bit is kept per thread in the hardware layer's saved state so that a later
  right ("may read fine time") costs no change of layout. A thread without it would
  get time from a trap, at a coarser grain.
- *Sleep.* Decided with the review: time is "time the machine ran". The kernel's
  offset (point 2) hides the counter's jump at resume and adds nothing for the time
  slept; the time service knows the date on both sides and publishes it.
- *A machine whose counter cannot be trusted* (a hypervisor that moves the guest to a
  host with another rate). Not supported in this version: such a machine does not pass
  the required list. The list has to say what a hypervisor must guarantee for this: a
  counter that does not stop or jump while the guest runs, and its rate stated. Vaahana
  is the first to be held to it.
- *The performance counters* are never readable by programs (`CR4.PCE` stays clear):
  they are a finer side channel than the time counter and no program needs them for
  time.
- *The deadline's width.* 64 bits of counts last for centuries at any real rate; the
  message registers have room (§5.3 gives the timeout one register).

#### As built in the model (2026-12-23; `Wait` only, not reviewed)

`columen/model/src/clock.rs` and the joined model (`joined.rs`). The model's time is
one count that only goes forward (`advance`); nothing in the model reads a rate.

- **The wait.** `wait_until(thread, notification, deadline)`: bits that are there are
  taken whatever the deadline says; without bits, zero answers `NotReady`, a deadline
  the count has reached answers `TimedOut` without waiting, all ones waits with no
  deadline, and anything else waits with the deadline kept in the thread (`until`,
  with the number of the wait, which orders two deadlines that are alike). Whatever
  ends a wait ends its deadline: the six places that end one clear both, and the
  invariant checker refuses a deadline on a thread that is not in a wait that has one.
  `Recv` and `Call` take theirs when their traps are built.
- **Whose timer.** A deadline is on the timer of the core the thread's time is on. A
  thread whose time was taken away while it waits keeps the deadline on the core that
  time was on (`timed`): it still has to be told `TimedOut`, and then cannot run until
  it has time again. `timer_of(core)` is the earliest deadline on the core.
- **A look at the timer** (`expire(core)`) ends the waits whose deadline has come, the
  earliest first, at most `MOST_EXPIRED` (two) of them, each with `TimedOut` by the
  step a cancellation takes. A timer that still stands at a count that has passed fires
  again at once: a thousand waits with one deadline cost a thousand short holds of the
  lock, not one long one.
- **Among several cores** (with the queues of ready threads). Each core has what its
  timer is set to (`armed`). A core that has been in the kernel leaves with its timer
  set to `timer_of` (rule `arm_own`; one that stays, waiting in its call for the other
  cores, sets it when that is over, and the rule below does not hold it to a deadline
  until then, since it takes no interrupt there): the wait it took is its own running thread's,
  whose time is on this core, so the core that makes a deadline is the core that keeps
  it. Another core's earliest deadline becomes earlier by a call of this one only when
  the time of a thread that waits is moved there (`SchedControl.Configure` on its
  SchedContext): that core is told (`retime`, rule `tell_timer`; in the kernel the
  interrupt that also asks for answers) and sets its timer when it hears. The timer's
  interrupt (`Expire`) and that one (`Retime`) end a halt and are not taken between the
  idle word and the halt, like every other. A timer set earlier than it need be (the
  wait was signalled, or moved away) is left: it fires, finds nothing, and is set for
  what is left.
- **The rule.** In every state, for every core: if a deadline is on the core, its
  timer is set for that count or an earlier one, or the core has been told and has yet
  to hear (`LostDeadline` otherwise). With `arm_own` or `tell_timer` off, the
  enumeration (every order of waits with two deadlines, a poll, signals, moves of a
  thread's time between two cores, suspend and resume, halts, and time, to depth 7)
  reaches a state that breaks it; with both on, none does, and a wait is seen to end on
  the core its thread's time was moved to.
- **Left to the kernel code.** The model finds the earliest by looking at every
  thread. The kernel keeps, for each core, a balanced search tree (AVL) of the threads
  with a deadline on it, linked through words of the thread objects and ordered by
  deadline and then by the number of the wait, with the earliest remembered beside the
  root. Beginning, ending and timing out a wait each cost a number of steps bounded by
  the tree's height, which is bounded by the logarithm of the most threads the
  machine's memory can hold; every operation counts its steps and a count over the
  bound stops the kernel (C-T-1). A heap with leftist links was planned first and
  dropped at the review: taking an arbitrary node out of one has no clean worst-case
  bound (C-T-4). Built: kernel code design §4e; the processor's timer and the trap's
  deadline register, hardware layer design §10x.

**Reviewed (2026-12-23), no High.** Taken: after a look the timer is set for the
earliest deadline the core keeps or for none, which the enumeration now asserts at
every look, so that a program that begins waits and has them signalled cannot leave a
timer firing over and over. C-T-3 (Medium): a thread that waits with a deadline, has
lost its time and is given time on another core takes its deadline there, and that
core is told. The model had it by construction (the timers are compared at the end of
every step, whatever the call was); it now has the test, and the kernel code, where
each path is written out, gets the plant "bind without the telling". C-T-4 (Medium):
the structure, above.

### 8.2 Budgets: a design note (2026-12-23; reviewed; built in the model)

What takes a core back from a thread that does not give it up. For the review before
it is built; §8.1's timer is what it runs on.

1. **What a SchedContext holds.** A budget and a period, in counts, and the core
   (`SchedControl.Configure(budget, period, core)`; budget nought is a context with no
   time, which is what `Retype` makes). The kernel adds two words it alone writes: how
   much of the budget is left, and the count at which the period ends.
2. **Charging.** A core knows since when it has run its thread. Whenever it is in the
   kernel for any reason, and when it stops running the thread, the time since is taken
   from what is left. A thread pays for its own calls. It does not pay for an interrupt
   that is for someone else (review): the thread's clock stops where the kernel is
   entered for a device's interrupt, the timer's or another core's request and starts
   again where the kernel is left, and that time is counted against the handler it was
   for, so that a device cannot spend a victim's budget. There is no tick: the core's
   timer is set for the earlier of its earliest deadline (§8.1) and "since + left" of
   the thread it runs.
3. **The end of a budget** is the timer's interrupt on the core that runs the thread.
   The thread leaves the core as by `Yield`. If the period has ended as well (always so
   where budget and period are equal, which is plain round robin with the budget as the
   slice), the budget is filled again, the next period starts now, and the thread joins
   the tail of its queue. Otherwise the context is out of time: its thread cannot run,
   and is in no queue, until the count the period ends at; that count is a deadline on
   the core's timer like a wait's, and the look that finds it fills the budget and
   starts the next period there.
3a. **What is run past a budget is owed** (review finding C-B-11). The timer's interrupt
   comes a moment late, and a core that is kept from looking comes later: what the thread
   ran meanwhile comes off the budget of the next period. Where it is more than half of
   that budget the period goes by without the thread instead, and each such period pays a
   budget off. So a thread that runs in a period has at least half its budget: with a
   sliver of it the timer could take the core back before the thread's first instruction,
   in every period anew (found on a boot, where a server with 250 µs of every 8 ms took two
   seconds to come to its first receive). And between the starts of
   any two periods no more is run than a budget for each and one overrun, however often
   the thread is overrun. `Configure` with other words forgives nothing of it; taking the
   time (a budget of nought) does.
   **A thread that is given its core runs, however small its budget** (review finding C-B-16,
   2026-12-29). A budget is counted from the kernel's entry, so one shorter than the kernel's way
   out is over before the thread's first instruction, and the timer's interrupt would take the
   core back there, in every period anew. The timer is therefore never set for less than a least
   time ahead of the moment the core leaves: 5 µs, or eight times what this machine takes to
   write its timer, measured at boot and printed. The kernel judges a budget by the time it is
   entered at, so what the thread runs beyond its budget is charged and owed like any overrun, and the
   bound below is longer by the least time: the thread runs in fewer periods, and has no more of
   the core. A deadline is later by the least time at most.
   **One overrun is owed up to a bound, and the rest by nobody** (review finding C-B-14). A
   thread that calls the kernel as its budget ends runs over by the kernel's longest
   hold at most (0.1 ms measured under KVM). The bound is 150 µs, or sixteen steps of zeroing
   (§3.4a) where those take longer: the boot measures a step, the least of four, and prints
   both. The invariant is that no entry's work takes longer than the bound. The most work in
   one entry is a receive that sends away callers it cannot serve until it is out of steps
   (32): 17,000 words read and written, where sixteen steps of zeroing are 131,000; a host
   test holds the first under a quarter of the second. A test image
   compares the shortest hold in which a whole step was zeroed with the bound and says FAILED
   if it is longer, and names the entries that held longer with the work done in each
   (review finding C-B-15). What
   is longer was no work of the thread's: a hypervisor or the firmware had the processor.
   Until 2026-12-28 that was paid back too, and a pause of 3 ms in the turn of a thread with
   1 ms of every 4 kept it off its core for three periods more. Now a pause costs at most the
   rest of the period it falls in, and the one after is shorter by the bound. The kernel
   counts for each core and for each context what nobody owed, and `Consumed` says the
   context's: whoever admits threads by their budgets adds it to what it takes to be used.
   All of it is also in the counts run.
   **What the thread's own call waited is owed in full, whatever the bound** (review finding
   C-SC-14). A call that takes something away returns when every other core has forgotten it,
   and its core does nothing else meanwhile, not even set its timer. That wait is as long as the
   others take to come to it, each with its own hold of the lock before: no bound of one core's
   work holds it. A thread that makes such a call as its budget ends keeps its core from the
   others on it by its own doing, so the bound on one overrun is made longer by the counts its
   calls waited since the core last counted. What a hypervisor does to another
   core in that time is owed too: it cannot be told apart. A thread that is stopped in the middle of
   the wait owes what it had waited by then.
   Where a
   machine's kernel holds a core for longer than the bound, a thread can have the difference
   for nothing, once a period. What an interrupt costs, from its entry on, is in nobody's budget
   (§8.3) and so in nobody's debt.
   **What this guarantees** (review finding C-B-12): with H the longest time a budget is
   overrun by on a machine, a budget of at least 2 H never loses a whole period, and its
   thread has at least the budget less H in each. H is never more than the bound of 3a and the longest wait of a call the thread makes. Below 2 H one overrun can cost a whole
   period, also more than was run too long: the thread then runs in every other period
   only. The kernel does not refuse such a budget, as H is measured and not known; the
   scheduler that gives budgets out does.
4. **A period starts when the thread became ready after the last one ended**, not on a
   fixed grid (until 2026-12-27: when it first ran, so that a thread that had to wait
   once for its core was that much later in every period after it, review finding
   C-SC-1). A thread that was ready before the last one ended starts the next where that
   ended, and one that waited so long that the period would be over by now starts it as
   it runs. So no two periods of a context start less than a period apart. A thread that is
   released every period, never earlier after the last time than a period, and is done
   within it finds its budget whole; if it is released earlier by some jitter it has what
   is left of the old budget for that long. A thread that slept through periods gets one budget when it wakes, never
   the sum of those it did not use. Known cost, stated and accepted at the review for
   this version: a thread can run the end of one budget and the start of the next back
   to back, so twice the budget within one period's length at the seam, and never
   more. The sporadic rule (several refills, each a period after the time it was used)
   comes with audio, and fits these words without a change of the call.
   **A budget as long as its period has none of this: it is a slice**, and only its end
   gives the next one, with a turn for the others (review finding C-SC-19). The period goes
   by with all that happens, and the budget only with what is the thread's: what the kernel
   takes for a switch is in nobody's (point 2). So a thread that calls without a pause came to the
   end of the period with some of its slice left, and had a whole new one in the middle of
   its turn, time and again. A thread that wakes has what is left of its slice, so once in
   each slice's worth of what it runs it waits for a turn of the others, however long it slept.
5. **Bounds.** A look at the timer ends at most `MOST_EXPIRED` waits and fills at most
   that many budgets. Contexts out of time are in the same per-core structure as the
   waits, linked through their own words, so the bound of C-T-1 covers them.
6. **Who can stop whom.** In this step every context is taken off its core at the end
   of its budget, the one whose budget is its period included (point 3): among equals
   that is round robin. When priorities exist, a thread of the highest priority whose
   budget is its period is never kept off its core by the kernel, and only then; only
   `SchedControl` makes a context, and whoever holds `SchedControl` for a core owns
   that core's time. The root task hands `SchedControl` to the scheduler service and
   nobody else.
6a. **`Configure` reaches a running thread at once** (review finding C-T-5, Medium).
   Lowering the budget of a context, taking its time or moving its core while its
   thread runs on another core is told to that core by a record, as `Suspend` is: the
   call is not done until that core has been in the kernel, charged the thread and set
   its timer by the new words. Waiting for the old budget to end is no answer where
   the old budget never ends.
7. **Not in this step:** priorities (one queue per core, as now), the timeout fault
   and the emergency budget of passive servers (§6.2), slack (§9), and moving a
   context's time between cores other than by `Configure`.

**Reviewed (2026-12-23).** The three questions asked are answered in the points
above: the seam is taken for now (4), another's interrupt is not charged to the
running thread (2), `Configure` reaches a running thread by a record (6a, C-T-5).

#### As built in the model (2026-12-23; reviewed)

`columen/model/src/clock.rs` (the contexts) and `joined.rs` (the cores). Tests:
`model/tests/budget.rs` (6), `model/tests/joined_budget.rs` (6, one of them every
order of 25 steps to depth 5 from a world with budgets, 18,595 states). Planted
faults: 20, all found (a twenty-first, a filled budget that keeps the count of its
old period, changes nothing that can be seen: the next run starts a period either
way).

- **The context.** `State::configure_budget(control, sched, budget, period, core)`.
  A budget above its period is `BadArgument`. Three words the kernel alone writes:
  what is left, the count the running period ends at (none when the next period
  starts as the thread next runs), and, for a context out of time, its place on the
  core's timer. A thread whose context has a budget and nothing left cannot run.
- **Who counts.** The cores do. A core that takes a thread starts a period if none
  runs or the last has ended (`State::begins`) and counts from then. Whenever the core
  has been in the kernel, for the thread's own call or for an interrupt, what the
  thread ran since the core last counted is taken from the budget (`State::charge`),
  also when the thread stopped running there in that entry. A thread whose budget
  has ended leaves the core as by `Yield`: with its budget whole if its period has
  ended too, out of time until the period ends otherwise.
- **The timer.** A core's timer is set for the earliest of the deadlines it keeps
  (§8.1), the counts at which contexts out of time on it are filled, and the end of
  the budget of the thread it runs (`Joined::wants`). The rule of §8.1 ("a count a
  core keeps has a timer set for it, or the core is in the kernel, or it has been
  told") covers all three; a core that does not set its own timer breaks it at the
  first thread it takes. One look fills budgets and ends waits in one order,
  `MOST_EXPIRED` together.
- **Other words reach the core (C-T-5).** A core remembers the context, budget,
  period and core it read when it took the thread. A call that leaves any of them
  other than that (`Configure` with other words, taking the time, another context)
  names the thread in its record like a `Suspend`, and is not over until the core
  that runs the thread has answered: that core stops running it, and takes it again
  from its queue by the new words if it can run. The same words again change
  nothing and ask nobody.

**Choices made while building, for the review.**

1. *Charged as the core leaves the kernel*, not as it enters: the same count in the
   model, where an entry takes no time. In the kernel this is where the time in the
   kernel for another's interrupt is left out (point 2): a step of the model
   since review finding C-B-4 (`JoinStep::Uncount`), bounded by the time since the
   core last counted. A core that waits in a call of its own counts when the call
   is over, with one exception (review finding C-B-6): if it stops running its
   thread while it waits (the thread is suspended or loses its time from another
   core), or if the call itself leaves the thread waiting or stopped with other
   cores still to answer (C-B-7), it counts there and then and counts for nothing afterwards. The rest of
   its call is no thread's time, and the SchedContext may belong to another thread
   by the time the call is over.
2. *Time without an end is kept* (`Configure` with only "time: yes", as before
   budgets): such a context is never counted and its thread is never taken off its
   core. It is what every test before budgets uses. Whether the ABI keeps it (all
   ones as the budget, say) or every context must have a budget is open; only
   `SchedControl` could give it either way.
3. *`Configure` with other words is no new budget* (as built first it was: whole at
   every change, so a scheduler that changed a guaranteed budget by one count now and
   then gave its thread nearly the whole core; review finding C-B-10). A period that
   runs goes on to the count it was to end at, also with another period's length and on
   another core, and what was used of the earlier budget is used of the new one. A
   lower budget holds at once: no more than was used gives none until that end. A
   higher one holds from the next period, so what the period began with still bounds
   this one, and a budget that is raised, lowered and raised gives no more than either
   (the context keeps the budget its period began with). A period's new length, too,
   holds from the next one: a scheduler that wants both at a known count makes the call
   when the period is over, and one that shortens a period gives, until then, the
   smaller share. Where no period
   runs, or it has ended, the budget is whole and the next period starts as the
   thread next runs. Taking the time (a budget of nought) and time without an end both
   forget the period: whoever holds `SchedControl` and means to begin anew says so with
   two calls.
4. *A thread told of other words loses its place*: it joins the tail of its queue.
   Simpler than changing the words under a running thread, and bounded.
5. *Being out of time is the context's*, whoever is bound to it and whether anyone
   is: it stays on its core's timer until the period ends. A deleted context leaves
   nothing there.
6. *The core is compared only for a context with a budget.* A context with time
   without an end that is moved to another core while its thread runs keeps running
   where it is until it leaves the core, as before this step.

**The review (2026-12-23): nothing High.** All six choices stand. Taken from it:

- *(1)* The charge is the thread's that ran before the step, never the one the core
  took in the same step: test
  `a_thread_that_hands_the_core_over_is_charged_and_the_next_is_not`, and the fault
  "the charge goes to whoever runs at the end of the step" is found by it.
- *(2)* Time without an end stays, for the root task and a scheduler service, on two
  conditions that the kernel's step owes: the ABI says plainly that such a context is
  never taken off its core and so owns it, and the boot lines (or a call) say how
  many there are on each core.
- *(5)* The test that binding an out-of-time context to another thread gives that
  thread no time before the period ends is
  `being_out_of_time_is_the_contexts_whoever_is_bound_to_it`.
- **C-B-1 (Low, closed in the model).** `Joined::wants` leaves out a run whose
  words are its context's no longer: a path that drops something and says nothing.
  It says so now: a core that runs a thread by such words and has not been told is
  `JoinBroken::StaleBudget`, checked after every step, and the enumeration finds the
  fault "other words for a budget are not told to the core" by it. The rule
  `tell_timer` taken away is found by the enumeration of `joined_clock` (the waits
  it is for); in the world of budgets the enumeration asserts the other thing, that
  nothing is late without it, since no core's call makes the end of a budget on
  another core earlier but by a record.

**C-B-2 (Medium, mine, 2026-12-23; closed in the model).** Found while laying out
the kernel's words. The charge went to whatever SchedContext the thread was bound
to when its core counted. A helper on another core that unbound the thread from its
time just before the budget ended, so that the core counted while the thread had
none, and then bound it again, let the thread run for nothing; and a thread bound
to another context meanwhile had what it ran taken from that one. Now the charge
goes to the context the core read when it took the thread
(`State::charge_context`, by object and birth stamp), bound or not; a context that
is gone is charged nothing. A context already out of time that is charged again
(two cores ran threads on it) keeps its place on the timer. Tests
`a_thread_unbound_from_its_time_while_it_runs_has_paid_for_what_it_ran`,
`a_context_out_of_time_that_is_charged_again_keeps_its_place`; both faults planted
and found. With it: a period is at most `MOST_PERIOD` (2^62 counts), so that no sum
of counts a program chose can run over.

**The review of the kernel's budgets (reviewer, 2026-12-24; no High).** C-B-1 is
closed and C-B-2 accepted.

- **C-B-3 (Medium, closed in the model and the kernel).** A thread out of time
  kept its revoke, so what it was revoking stayed marked, and closed to every
  other derivation, for as long as a period is: up to 2^62 counts, and the
  period is not the choice of whoever waits for that memory. Now a thread whose
  context runs out of time gives its revoke up, as one that is suspended or
  waits does (`give_up` where the charge finds the budget empty, in the model
  and in the kernel). A revoke can be made again by anyone with the right, and
  the rule of CS23 keeps one that is made again from starving. The rule "a
  thread with a revoke in progress can run" is whole again (`can_run`, which an
  empty budget fails). Test `a_thread_out_of_time_gives_up_its_revoke`; the
  fault "keeps the mark when out of time" planted in the model and in the kernel and
  found in both (by the test, and by the comparison's walk of budgets).
- **The bound on overrun.** One context that two cores count on (unbound from a
  thread that still ran, bound to another thread, put on another core, before
  the first core had heard) is run by each for what that core last knew was
  left and no longer. So after a rebind the most that is run in a period is the
  budget once for each core that counts on it, and since a thread record
  reaches the first core within one entry, twice the budget in all. Test
  `two_cores_that_count_on_one_context_run_two_budgets_at_most` stands at that
  bound: both cores run four counts of a budget of four. What the second ran is
  owed (point 3a), so the next period goes by for it.
- The stack of 8 MiB for the comparison's debug build is the test's, not the
  kernel's; the image's check of frame sizes is the guard for the kernel.

### 8.3 Priorities (as built, 2026-12-27)

What makes a budget a guarantee. Without them a thread that becomes ready waits for all
in front of it, whatever they are. Asked for by the scheduler cell
([its note](columen-scheduler.md) §2, §7) and by MK-D3 (a server's ceiling). No object
type is added.

**As built.**

1. **A thread has a level, 0 to 63, and a most**, the highest level its authority gives.
   Both go with its SchedContext: `SchedControl.SetPriority` sets them there, and the
   thread has them from the moment it is given that context (`BindSchedContext`,
   `SetReserve`) or, if it has it already, at once. A thread has those of the context it
   was bound to, also while that is lent; without one those of its reserve; without
   either, nought and nought. So a level never outlives the time it was given with
   (review finding C-P-2: a thread whose guaranteed time was taken and which was given a
   small context would have kept the high level). The scheduler needs no capability to the
   thread at all.
2. **`Thread.SetPriority`** sets the level alone, with the write right on the thread and
   on a second thread, the authority, whose most the level may not exceed. A cell orders
   its own threads with it, for instance for a lock that raises its owner. The authority
   is named and not the caller's own, so that a server that sets levels for others is not
   talked into using its own (C-P-1). The most does not change, and the level is set anew
   whenever the thread is given its time or its context is given another level.
3. `Retype` makes both nought, and the first cell's own context has level nought and a
   most of 63. So nothing changes until somebody sets a level.
4. **The queue of a core** is 64 queues and one word with a bit for each that is not
   empty. The highest is found by one instruction, whatever is ready. Within a level
   threads take turns: whoever wakes, yields or comes to the end of its budget joins the
   tail.
5. **A thread whose registers are still on another core is passed over and keeps its
   place** (C-P-3): the next in the order runs, and a lower one is put off again as soon
   as the other core has let go, by the interrupt that tells of it. Sent to the tail
   instead, a guaranteed thread that was moved would have waited a round of its level.
6. **A higher thread takes the core at once**, at the end of the step of the kernel that
   made it ready or raised it, or lowered the one that runs. If it is on another core,
   that core is sent the interrupt that wakes an idle one, and nobody waits for it:
   nothing is taken away. A core that waits in a call of its own looks as it leaves. An
   equal level never does this. The delay is the longest hold of the kernel's lock and an
   interrupt; a long call ends its step and answers `Preempted`, as before.
7. **The turn goes with the time.** The thread that at the end of a core's step has the
   SchedContext the core ran on, and is ready there, joins the front of its level and not
   the tail: a thread that is put off by a higher one, a server that was lent the time by
   a call, the caller that has it back with the answer. It is one budget, so nobody else
   gets less, and a call costs no round of the level each way. A yield and the end of a
   budget end the turn. Two threads that call each other therefore keep a level's turn for
   as long as that budget lasts and no longer. **A budget that ends while it is lent ends
   the turn of everybody who waits for an answer with it** (review finding C-SC-19), once for
   each level: the server that has the time joins the tail of its own level and goes on with
   the next budget, and a caller of another level, the first or any server between, joins the
   tail of its level when its answer comes. Until this was so a thread that called a server
   without a pause was hardly ever the one that ran at the end of its budget, and kept its
   level's turn: beside three others that only computed it had about 800 of 1000 counts where
   250 is its share. What the server still takes after the end is on the caller's next
   budget, which is not filled before it is used up (§8.2 point 4), so it never adds up.
   **A call that takes several slices costs as many turns.** Each budget that ends while others
   of the caller's level wait for the core is one more turn the caller owes that level: it joins the tail with the
   answer, and when it has come to the front that turn is given up. If it owes more it goes behind the others
   again instead of running. Before this a call of two slices through two
   servers had 506 of 1000 beside two that computed and one of four slices 673, where 333 is the share; now they have 342 and 351. A budget that
   ends while nobody of the level waits took nothing from anybody and is not counted (but the
   caller still joins the tail once), and one that is alone at its level when it comes to the
   front owes nothing any more: a caller that was served for long on an idle core does not wait for that later.
   - **The time owes them, not the thread** (C-SC-20). They go with the SchedContext through
     unbinding, binding, stopping and starting its thread, as what is owed of a budget does (§8.2 point 3a), and a turn counts
     as given up only once the thread that has the time has come to the front: a program could shed one
     with each stop of its own thread otherwise. Time without an end, or none, given
     by `SchedControl.Configure` ends them, and another budget does not.
   - **What is owed goes up to 255 and stays there**, so a call of more than 255 slices costs
     its caller 255 turns.
   - **Somebody always runs.** If all that are ready at a level owe turns, all give up as many
     as the one that owes the least, and that one runs: it is what going round would come to. One look does that for up to
     8 threads; of a longer queue in which the first 8 all owe more, the core passes over those, lets the lock go and looks on at once.
     That ends: such a look takes one turn from each of the 8, nothing owes more than 255, and so there are at most 255 rounds of the queue.
   - **One turn is given up once, whoever counts it.** With servers in between, two callers of one level can wait
     for the same time, one further back than the other. A budget that ends then is counted for both, since neither
     knows who will have the time when that level is next served. It is one slice, and the others of the level lost one turn by
     it. So when the nearer one has the time back and gives a turn up at the front of the level, the caller further back owes one less as well:
     it has waited all that while too, since it is that caller's time that stood back. What was counted before the
     nearer one was called is the further one's alone, and stays. A chain whose first server is of
     the caller's level gets 349 of 1000 at most, whenever it is stopped and started, where 333 is the share.
8. **A lend changes no level (C-SC-2).** So a server's level must be at least that of its
   highest client, and whoever starts the server and the scheduler see to it: the kernel
   does not check, because it cannot know who will call, but it counts the calls and
   fault reports that met a receiver below their maker (`Kernel::met_below`; the test
   image prints it).
9. **At an endpoint the highest level is served first** (step 2), callers and receivers
   alike, and of one level whoever has waited longest. The level is the one the thread
   has when it is met: one that is raised or lowered as it waits is served by its new
   level, and among those of it by when it came. The queue is a tree like the timer's
   (§8.1, C-T-4), so joining it, leaving it and moving in it cost its height, however
   many wait; who is first is one word. A caller of a low level can wait for as long as
   higher ones keep calling: that is what a level means, and a deadline bounds it for
   the caller. A service that must be fair among its clients gives them endpoints of
   their own, or takes the calls and answers in its own order.
10. **What a thread waited for its core puts no later period off** (step 3, review finding
   C-SC-1): a period starts when the thread became ready, §8.2 point 4.
11. **`SchedContext.Consumed`** (step 4), with the read right, writes five words at the
   start of the message area of the caller's message buffer (`NotConfigured` without one):
   how many counts of the time counter threads have run on the context since it was made;
   how many are left of its budget now; how many times nothing was left of a budget,
   because it was run, was owed, or was taken by other words for it; how many were run
   past its budgets that nobody owes (§8.2, point 3a); and its place in a pair (§8.4): 0 in
   none, 1 the first, 2 the second. In the first two is
   also what a thread that a core runs on it at this moment has used since that core last
   counted; an interrupt that core is in at that moment comes off again when it is over.
   So a later answer can be less than an earlier one, by what interrupts took on the
   cores in between and never by more: a reader takes no difference below nought. Time without an end, which only the first
   cell's context has, is not counted. What an interrupt took is in none of them
   (`SchedControl.InterruptTime`). A thread's use of time says something about what it
   does, so a read copy of a SchedContext is for its owner and the scheduler only.

**What the kernel then promises**, and no more: on one core, a thread that is ready and has
budget runs unless a thread of a higher level that has budget does, or one of its own level
whose turn it is. How long that can be is what admission computes, from the budgets and:

- the longest hold of the lock, the timer's lateness, and the time of interrupts, which is
  in nobody's budget. Among these are the interrupts by which threads on *other* cores wake
  higher threads here: each costs this core one entry, and only the rate at which those
  others may signal bounds them;
- for each core, the longest single request of any server at that level or above,
  whoever's request it is, and for a passive server that may be left on its reserve, that
  reserve's period;
- one budget more for each higher thread at the seam of two periods.

A SchedContext with time without an end at a high level owns its core; the test image
counts those.

**In the model** (`threads.rs`, `joined.rs`) every state of the cores is asked: no
core is outside the kernel with a thread below one that waits in its queue and could run,
unless it has been told and has yet to hear; no thread has a level or a most its context
did not give it or its authority allow. The comparison with the kernel compares levels, the
order of every queue and who was told.

**Not planned here:** moving a thread by load, a picker for the shared class (the
scheduler's §8 measures first), the time-out endpoint.

### 8.4 A second SchedContext (2026-12-28; built)

Asked for by the scheduler cell ([its note](columen-scheduler.md) §20). A thread that
answers a key or a pointer has a small budget above the shared level. When that is used
it is held until the next period, even beside an idle core. It should go on as an ordinary
shared thread instead. No object type is added.

1. **A SchedContext, the first, can name another, the second.** The link is made and ended
   with `SchedControl.SetSecond`, which names the first, and the second or none. Not with
   the write right on both: a program has that on all its own times, and could link one to
   another before it gives the first back, so that whoever is given the first next would run on
   the program's time (the scheduler cell's finding, its note §22). The link is a word in each, like the
   reserve's (§6.2b), with the birth stamp; no slot holds a capability for it. It ends too
   when either context goes, and when the first's time is taken (point 9). `SchedContext.Unbind` on a second answers `NotMapped`: it is
   bound to nobody.
2. **The two are one pair** (review finding C-SC-11). A thread is bound to the pair by its
   first; what is bound, lent, given back and taken is always the pair, whichever of the two
   is current. What a thread is bound to and what the lending stack (§6.2a) names is the current
   one, which has the pair's place; the other is nobody's and on no timer. A change between them
   moves the place, in work the depth of a lend bounds, so lending, the reserve and the timer get
   no new case. Whoever has the pair runs on the current one.
3. **Which is current** is settled at three moments and at no other:
   - **Whoever has the pair becomes ready after a wait** (an answer counts, and so does a call
     that lends the pair to a server, and the answer to a call that server made in its turn): the first, if anything is left of its budget or a new period of
     it can start; else the second, by the same test; else neither, and it is held.
   - **The current one is used up.** The first: the second becomes current, or neither. The second:
     the first if there is time in it by now, or neither. A context whose period
     ends with its budget (a plain slice) is not used up, it is filled, and stays current.
   - **It is held and one of the two is filled**: that one.

   **The first being filled changes nothing by itself** while the thread is ready on the second.
   Otherwise a thread that always has work would be taken out of its place in the shared queue in
   every period and might never reach the front of it: in the scheduler cell's simulation
   19.7 parts of 100 beside two busy threads instead of 33.
4. **Each keeps its own books.** Budget, period, what is owed, what nobody owes, and
   `Consumed` are each context's own, by the rules of §8.2. A core counts against the one it
   took the thread with, and an overrun is owed by that one.
5. **A change between them is a change of time** (§6.2b, C-B-9): the core counts the old one up to
   that moment, and the thread joins the tail of the new one's level. So a server that has the pair in
   the middle of a request goes on on the second when the first is used up, and is not stopped for
   a period. That is shared time spent at a server's level, as with any shared caller today.
6. **Levels.** A thread bound to the first has the level and the most of the current one; when it is
   held, of the one that is filled first, which has the place. A level set with `Thread.SetPriority`
   lasts until the next change between them. A server that was lent the pair keeps its own level (§8.3 point
   8). `SchedControl.SetPriority` on the context that is not current is kept for when it is,
   and moves nobody.
7. **One core.** The second is on the first's core. Another is refused when the link is made,
   and `SchedControl.Configure` refuses to move either while they are linked: whoever moves a
   thread suspends it, ends the link, moves both, links them again and resumes the thread.
   A change between them is so never told to another core. The kernel does not refuse a
   resume before the link is there again: it sees two contexts and a thread with no second, which
   is allowed and gives less time, never more.
8. **Changing the second alone.** `Configure` with other words reaches a core that runs a thread
   on it as §8.2 point 6a says. A budget of nought for it ends the link. When the link
   ends while the second is current, the thread is held, or goes to the first if there is time in it.
9. **Taking the first** stops the thread, whatever is left of the second: `Unbind` on the first,
   or a budget of nought for it, is no time at all, and never a budget that is used up. The
   two are told apart by the budget's word, not by what is left. Only the reserve of a server
   steps in, as today. **Both also end the link** (review finding C-SC-12), so a first that goes to
   another thread or another asker never brings the old one's second along. A `Configure` of
   either with a budget that is not nought keeps it while somebody has the pair: that is how a
   share is changed while it is in use. Of a first that nobody has it ends the link: that one is
   being handed on, and the link is made after it. The link ends as well when the last thread that
   had the pair is deleted, or cannot take it back.
10. **What is refused.** A second that is bound, lent, a reserve, or named already; one
    that names a second itself; a first that is a reserve or is some context's second. There
    are no chains, and a second belongs to one first.
11. **What it costs others.** At most one switch down for each period of the first, and one up when the
    thread wakes, as any thread of that level does. A pair has one place on its core's timer at most,
    the earlier end of period of the two, and only while it is held. So the bound on
    one look (§8.2 point 5) counts threads, as it does now. The threads that are admitted by
    their budgets see nothing new: above the shared level the pair takes what the first alone
    takes.

**The errors.** `NotConfigured` if either has no time; `BadArgument` for one context twice, for
two cores, and for a second named as the first of a link to end; `AlreadyMapped` for everything
else in point 10, for a `Configure` that would move one of a pair to another core, and where a
second is to be bound or made a reserve. To end a link that is not there is no error.

**Whether two are still a pair** can be asked, since the kernel ends a link by itself (points 8
and 9): `SchedContext.Consumed` on either says its place. The answer holds for the moment of
the call.

**Words and level by two calls.** There is no call that sets a budget and a level in one step,
because admission does not need it. **A level that goes down goes first; one that goes up goes
last.** Between the two calls stand the old words at a level below the old one, or the new
words at a level below the new one: no more to anybody than the old, or than the new, whatever the
words do. Three things go with it. Whoever keeps books counts the old and the new until
the *second* call is through, and not the first. If the second fails, the thread has less than the books
say, which harms nobody else: the call is made again or the first taken back. And no thread is
given the time between them.

**True in every state of the model:** a core counts a thread's time to the current one of its
pair and to nothing else; no thread is held while something is left of either, unless the first has
no budget at all; no context is on two sides of a link, or a second and bound, lent or a
reserve; no core's timer has more places for budgets than it has held threads; the
counts charged to both add up to what the thread ran.

**Plants, each found by a test:** a chain of servers that stays on a used-up first; an answer that
gives back one of the two; a budget of nought for the first that falls back to the second, and
a used-up one that does not; a timer place for each of the two; a first that is filled and takes
the thread out of the shared queue; a chain of three; a second that two firsts share; a first that
is unbound, or given no budget, and keeps its link.

## 9. Power

Mechanism in the kernel, policy in the power cell (Moderamen plus Laminar's controller),
keeping the decisions of [power-and-sleep.md](power-and-sleep.md).

- **Idle:** when a core has nothing to run, the kernel enters the deepest idle state that
  fits the next timer deadline, the tightest wait hint, and the limit the power cell set
  with `Core.SetIdleLimit`. A table lookup; the table comes from the platform cell.
- **No housekeeping:** the kernel has no threads or timers of its own, so every wakeup
  belongs to a cell and is counted against it.
- **Timer slack:** each timeout has a slack window; the kernel fires timers whose windows
  overlap together.
- `Core.SetPerf` writes performance hints that need ring 0; `Core.ReadCounters` reads
  energy counters; `Core.SetOnline` parks a core.
- **Sleep:** suspend-to-idle needs no kernel path. For S3 or PSCI `SYSTEM_SUSPEND` the
  power cell runs the sequence and `Platform.Suspend` does the last steps.

Targets and gates are in the drivers spec §11.

## 10. Verification

| layer | method | status |
|---|---|---|
| **Model** | an executable specification in Rust: state as plain data, each operation a pure function | written first, at M2 |
| **Core** (capabilities and the derivation tree, retype and revoke, IPC transfer, budgets, sealed objects, the executable-or-writable rule) | Verus: the code refines the model | proof goal. Rights never grow; revocation is complete; memory is never handed out twice; a sealed object is never writable; no cell reaches another's memory without a capability |
| **Whole kernel** | Verus and compiler checks: no panic, no overflow, no out-of-bounds index | proof goal, core first, then outward |
| **Bounded steps** | a proof that every loop reaches a preemption point within a fixed count | proof goal; time itself is measured (§5.4) |
| **Arch layer** (entry assembly, context switch, page tables, TLB and cache maintenance, IOMMU and interrupt-controller programming) | Kani on the pure logic; tests, fuzzing and review for the rest | **not proved**. This is where bugs in verified kernels are found; it is kept as small as possible and gets the most review |
| **Migrations** for live update | each is a function on the model, proved to preserve it | per release (§13) |

**Cost.** Atmosphere reports 3.3 lines of proof per line of code and under 2.5
person-years for 6k lines. For an 8–12k-line core, expect 30–40k lines of proof and
person-years of work, even with AI writing most of it. Verus checks proofs mechanically,
so an AI-written proof that passes is sound; human review goes into the model, because a
proof is only as good as what it proves.

**One assumption under every row: no hardware writes memory behind the kernel.** With
an IOMMU before every device the kernel enforces that itself. On a machine with a
device at tier 2 or tier 3 (§7.2a) it rests on the firewall's setup, or on each guard
cell, each guarded controller's documentation and the boot loader having stopped every
bus master. Such a machine says so in its boot record, and `columen/TRUSTED.md` will
name each guard when one exists.

**Testing beside the proofs:** the kernel and the model run in lockstep under a fuzzer
(any divergence is a bug in one of them); syzkaller descriptions for every operation;
fault injection (§7); AI audit and the adversarial reviewer on every change.

## 11. Debugging

- **Model lockstep** is the main tool: a failing sequence of operations is replayed
  against the model until the first disagreement.
- **Trace builds** record every kernel input (traps, interrupts, timer reads, lock order
  between cores), which makes a kernel run replayable exactly. The cost on the IPC fast
  path is several percent, so this is a build for testing, not the shipped kernel.
- **Shipped kernels** keep a small per-core ring of slow-path events only (capability
  operations, faults, interrupts above a rate, scheduling changes of state, update
  steps). It records who talks to whom, so it is readable only with the Debug capability.
- **Checking builds** verify the model's invariants on the objects each call touched,
  plus a periodic full sweep. The sweep goes through every endpoint's line as well
  (order, heights, links both ways, every waiter's level): a call finds a damaged link
  only where it passes. (Checking everything on every call, as revision 1 said,
  does not scale.)
- **Self-describing state:** object layouts are typed and versioned (§13), so a snapshot
  of kernel memory can be walked offline. A debugger cell with the Debug capability can
  read a consistent read-only snapshot of a running system.
- **If the kernel stops**, a minimal handler saves registers and the event rings to
  memory that survives a warm reset; the next boot collects a crash bundle.
- **Debugging cells:** attach with an owner's capability to the cell's threads (registers, hardware breakpoints and
  watchpoints, single step); a GDB remote stub runs in the debugger cell.
- **Replaying a cell** works only for what arrives through the kernel. Ring contents
  change without the kernel seeing them, so a cell is replayable only when run in a debug
  mode that logs its rings, at a cost. Drivers are therefore debugged mainly with fault
  injection and device models.

## 12. Uptime: what the kernel contributes

- No heap, so no leaks or fragmentation in the kernel.
- No blocking inside the kernel and bounded steps per call, so no hang inside it (proof
  goal).
- No panic paths (proof goal). Until those proofs exist these are design properties
  backed by tests, not guarantees.
- 64-bit time and generation counters, so nothing wraps.
- A watchdog fed only while every core's scheduler makes progress.

The kernel alone does not give years of uptime. That depends on the memory manager, the
root task and how stateful services restart, which the system spec covers (§9 there),
including the list of events that still force a reboot.

## 13. Live update

### 13.1 Approach

Whole-kernel replacement. It is possible because no thread is ever inside the kernel
between calls (§5.4) and every object sits at a known address in a versioned layout.

### 13.2 Rules that apply from the first line of code

- Every object layout has a version and reserved space.
- A restartable operation records its progress in a form the next version can read.
- The user-visible ABI is versioned and only extended.
- Arch-layer state that must survive (interrupt-controller, IOMMU and timer setup) is
  described in a per-core and per-device record, also versioned.

### 13.3 Steps

1. **Deliver:** the new image is a sealed object, signed with the hybrid boot key and
   checked by the verifier.
2. **Check, outside the kernel:** each kernel release ships its migration code also as a
   user-mode library. An update cell runs it in a sandbox against a read-only snapshot of
   the running kernel's objects, and compares the result with the model. Releases are also
   replayed against recorded traces **in CI**, where expected differences can be
   reviewed; that replay is not a gate on the device, since a fix that changes behaviour
   would fail it by design.
3. **Stage:** `Update.Stage` loads the image into reserved memory.
4. **Commit:** every core is brought to the kernel boundary by IPI. Devices are not
   stopped; DMA continues because IOMMU tables do not move. The new kernel migrates the
   objects whose layout changed, takes over the vectors and per-core state, and releases
   the cores.
5. **Confirmation window:** the new kernel runs in a compatible mode in which it creates
   no state the old one could not read. If health checks fail, the old kernel is restored
   by the backward migration. `Update.Confirm` ends the window; **after that there is no
   rollback**, only another update.

### 13.4 Targets

Pause under 10 ms on an awake machine when no layout changes (bounded by the slowest core
reaching the rendezvous, so cores in deep idle are woken first); measured at M5. A change
no migration can express means a reboot, and is a charter-level decision.

## 14. Boot

1. The measured UEFI loader loads the kernel and the first cell images, all sealed and
   signed.
2. The kernel sets up the arch layer with every device blocked at the IOMMU, turns free
   memory into untyped capabilities, and starts the **root task** with all of them.
3. The root task starts the memory manager, the supervisor and the rest (system spec §2).

## 15. Hardware target

### 15.1 Version 1

- **x86-64 machines with VT-d or AMD-Vi and interrupt remapping**: the R9700 box first,
  then one chosen laptop. FRED where present.
- **arm64 in virtual machines** (Vaahana, QEMU `virt` with GICv3 and SMMUv3), which is
  also the daily development target on the Mac.

### 15.2 Not in version 1

- arm64 hardware. Consumer arm64 machines with UEFI, GICv3 and an SMMU in front of every
  device are rare; this is one of the reasons Solum was dropped, and it applies here too.
  SystemReady-class arm64 machines are the first candidates later.
- Any device with no IOMMU in front of it. After version 1 such devices are supported as a
  weaker, stated tier (§7.2a, MK-D14), built after the IOMMU step on x86-64 and only
  when Columen reaches arm64 hardware.

### 15.3 Virtual machines

Deferred to v2. The plan stays as revision 1 had it: no hypervisor beneath the kernel;
the kernel itself gains a hypervisor mode (EL2 with VHE, VMX root) and VCPU objects, so a
VM is a cell. Running an unmodified FreeBSD as such a VM for hardware we have no driver
for is possible then. It should be judged honestly when it comes up: a microkernel hosting
FreeBSD for device support is the shape Solum had, and Solum was dropped for cost and
hardware reasons that would need to have changed.

## 16. Performance

### 16.1 What is known

| operation | figure | source |
|---|---|---|
| seL4 `Call` + reply, same core | 419 + 431 cycles (Cortex-A57); 741 + 598 (Skylake, no Meltdown mitigation) | sel4bench, published 2026-12-17. Old CPUs; a guide, not our number |
| Unix null system call | roughly 0.1–0.2 µs | lmbench-style measurements |
| Unix round trip between two processes | several µs | same |
| minor page fault on Linux or FreeBSD | roughly 0.3–0.5 µs | same |

### 16.2 Where time goes on this design

- **Compute, GPU submission, large reads of mapped files:** the kernel is not involved.
  Expected to match FreeBSD.
- **FreeBSD "system calls":** with the personality as a library in each cell (system spec
  §5), most are function calls that touch no other cell. Faster than a real system call
  when they stay in the library (time, descriptors, signal masks, cached metadata);
  one or two IPC hops when they reach the store, the network cell or the jail server.
- **Page faults:** a fault goes to the memory manager and comes back as a mapping: about
  two IPCs plus the work, likely **3–5 times** a FreeBSD minor fault. Mitigated by mapping
  many pages per fault, mapping program images eagerly with large pages, and `MapBatch`.
  Executable memory costs one ticket capability per frame on top (§3.5), a handful for
  a program since frames can be large; measure that with the rest at M3.
  Peregrinus's fault path (a handler thread in the same cell that reads fault
  messages, for Windows exceptions and guard pages) and its memory path (large sparse
  reservations, many protection flips of code frames) are among the M3 measurements
  (peregrinus.md §11.4, asks C3, C4 and C6). **Open, to be decided on those numbers:**
  an answer to a fault report that carries registers. Today a handler that changes the
  faulter's context makes four entries (the report, a read of the registers, a write,
  the answer), because the answer's words are ignored (§4.3a).
  Fault-heavy work (process start, `fork`, big allocations) is the main performance risk.
- **`fork`:** slow by construction (copy-on-write through the memory manager). Atrium's
  own code mostly uses `posix_spawn` and `pdfork`+`exec`, which avoid most of it.
- **Network:** a native Rust stack ported from FreeBSD's (system spec §7). The
  algorithms are the same, but its tuning has to be re-earned by measurement.

### 16.3 Gates

Measured against FreeBSD on the same machine, at least three runs per arm. These are
targets to test, and each is revisited if M1's primitives miss theirs.

| gate | target |
|---|---|
| `Call` + reply, same core | within 1.5× seL4's figure for that CPU class |
| null and library-only FreeBSD calls | equal or faster |
| file open/stat/small read, warm | within 2× at M6, within 1.3× by M8 |
| page-fault microbenchmark | within 5×; workloads below must still pass |
| process start (`posix_spawn` of a Rust binary) | within 1.5× |
| build of a large Rust crate; `git status` on a large tree | within 30% at M7, within 15% by M8 |
| Tessera sequential and random read | within 10% |
| TCP throughput and latency | within 15% |
| Fresco frame time; audio latency under load | equal or better |

If the build and file gates cannot be met, the design has failed at its main job and the
kernel/user split is reconsidered; that is what the gates are for.

## 17. Milestones and effort

| step | what | exit gate | rough effort (one person with AI help) |
|---|---|---|---|
| **M0** | the FreeBSD-side improvements from the first-principles note (caller identity in Aqueduct, versioned saves, destination capabilities) | each its own small spec | weeks each; independent of the kernel |
| **M1** | boot on arm64 `virt` and x86-64; untyped, CNodes, address spaces, threads, endpoints, notifications, the fast path | call, ring and wake costs measured on real x86-64 hardware; decisions MK-D1..D7 confirmed or changed | 2–4 months |
| **M2** | the model; Verus proofs for capabilities, derivation, retype, revoke; lockstep fuzzing | proofs in CI; 24 h of fuzzing with no divergence | 4–8 months, overlapping M3 |
| **M3** | budgets, faults, timeouts; root task, memory manager with paging; a native "hello" cell | fault and paging costs measured; a crashing cell is restarted without disturbing a budgeted one | 3–5 months |
| **M4** | IRQs, DMA domains, virtio block and network driver cells, fault injection | storm and DMA-fault gates pass | 3–4 months |
| **M5** | live update | 1000 replacements under load, pause measured | 2–3 months |
| **M6** | the FreeBSD personality library and jail server; the store | `sh`, a Rust daemon and a small build run unmodified; file gates | 6–12 months |
| **M7** | the native network stack and filter (started earlier, alongside M4, with IPv4, UDP and basic TCP); Atrium's services; frescod | a jailed Atrium app draws a window and fetches a page; the stack's differential and pf tests pass | 12–24 months |
| **M8** | real hardware: NVMe, xHCI, a NIC, the AMD GPU on the R9700 box | the box boots to the desktop; all gates | 12 months or more |

**Total: about five to seven years to M8.** Drivers and the network stack are native
Rust ports of FreeBSD's (system spec §7–8), chosen by Shankar over running FreeBSD's C on
a shim; that costs roughly a year more than the shim would have and leaves no FreeBSD
kernel code or compatibility layer in the system. This replaces the "3–5 years" of the
investigation note, which assumed in-kernel services. M1 costs little
and answers the questions the rest depends on.

## 18. Decisions

| # | decision | state |
|---|---|---|
| MK-D1 | event-driven kernel, one stack per core | accepted on rev 1; unchanged; provisional until M1 |
| **MK-D2** | **changed:** 7 traps; no kernel async call; everything asynchronous is rings plus notifications; `Send` delivers only to a waiting receiver | accepted 2026-12-18 |
| **MK-D3** | **changed:** passive servers only for `Call`, with timeout faults, an emergency budget and a priority ceiling; active servers are the default | accepted 2026-12-18 |
| MK-D4 | drivers as cells; AML outside the kernel | accepted; unchanged |
| MK-D5 | verification scope: Verus core proofs and panic-freedom as goals; arch layer tested; **time measured, not proved** | accepted; wording corrected |
| MK-D6 | live update by whole-kernel replacement; **rollback only inside a confirmation window; pause target 10 ms** | accepted; claims corrected |
| MK-D7 | one kernel lock in v1 | accepted; unchanged |
| MK-D8 | the kernel's name: **Columen** | decided 2026-12-18 |
| **MK-D9** | **changed:** no hypervisor beneath the kernel (as before); hosting VMs moves to v2 | accepted 2026-12-18 |
| **MK-D10** | v1 scope cuts: no timing-domain flushing, no fast-path recording in shipped kernels (§2) | accepted 2026-12-18 |
| **MK-D11** | hardware target: x86-64 with an IOMMU first; arm64 in VMs only (§15) | accepted 2026-12-18 |
| **MK-D13** | trap dispatch for personalities (§5.2; system spec §5.9) | accepted 2026-12-18 |
| **MK-D12** | all MK decisions are provisional until M1's measurements | accepted 2026-12-18 |
| **MK-D14** | DMA devices with no IOMMU are supported as a weaker, stated tier: device classes A to D, windows of exposed memory, a region firewall or a guard cell; class D with no firewall stays unsupported; not in version 1 (§7.2a) | accepted in principle 2026-12-22 ("we should then support this for columen"); the detail is provisional and nothing is built |

System-level decisions (personality as a library, the memory manager, native ports of FreeBSD's
network stack and drivers, the critical set) are SY-D1 to SY-D6 in the system spec.

## 19. Changes from revision 1

| finding (review) | fix |
|---|---|
| G1 personality is the real trusted base | personality is a library in each cell plus a small per-jail server (system §5); honest trusted-base table (system §10) |
| G2 no memory design | memory manager, paging, quotas, overcommit, shared-memory ownership (§3.4; system §4) |
| G3 hardware and Solum's reasons | §15; VMs deferred and judged honestly (§15.3); network stack and drivers as native Rust ports of FreeBSD's (system §7–8) |
| G4 restarting stateful services | critical set and per-service restart table (system §9) |
| X1 reply objects | server-supplied, as in seL4 MCS (§3.2, §6.1) |
| X2 `Send` returning `Full` | `Send` delivers only to a waiting receiver; queues are rings (§4.1, §6.4) |
| X3 budgets for async requests | no kernel async call; active servers account per client (§6.2, §6.4) |
| X4 passive-server failure modes | timeout faults, emergency budget, priority ceiling; inversion stated as bounded (§6.2) |
| X5 MSI masking | coalescing, rate meter, disable on storm, cost stated (§7.1) |
| X6 update replay check | check runs outside the kernel on a snapshot; trace replay moved to CI (§13.3) |
| X7 capability size | 128 bytes (§3.1; was 64, changed 2026-12-20) |
| X8 badge contents | opaque number plus the principal table (§3.1; system §3) |
| X9 JIT | `ExecGrant` and the executable-or-writable rule (§3.5) |
| X10 replaying cells | limited to debug mode with ring logging (§11) |
| X11 inconsistencies | counts restated (§1, §4.2); kernel at EL1 in v1 (§5.1) |
| X12 leases as wakelocks | drivers spec §3.5 |
| X13 futex gaps and wake storms | per-thread parking (§6.7); PI and robust mutexes in the personality (system §5.5) |
| C1 proved worst-case time | bounded steps proved, time measured (§5.4, §10) |
| C2 "cannot crash" stated as fact | proof goals, labelled (§10, §12) |
| C3 kernel size | 20–30k lines; v1 scope cut (§2) |
| C4 timing domains | deferred; SMT rule kept; not claimed (§5.3) |
| C5 performance gates | restated per operation, with page faults named (§16) |
| C6 recorder overhead | trace builds only; small slow-path ring when shipped (§11) |
| C7 checking build | incremental (§11) |
| C8 update pause and rollback | 10 ms target; confirmation window (§13) |
| C9 driver restart effects | drivers spec §6 |
| C10 energy attribution | drivers spec §10 |
| C11 "no root" | the root task is the root of authority; system §2 says so |
| planning | effort re-estimated (§17); M0 added; decisions provisional (§18) |

**Charter amendments** (kernel-design-2026 §4): R2 becomes "a fixed, enumerated ABI of
about 50 operations, each modelled, proved and fuzzed; additions need a written case".
R7 becomes "bounded steps between preemption points, proved; worst-case time measured".
R8 becomes "the kernel is inaccessible from user space, and unmapped on CPUs that need
it; no SMT sharing across personas; timing-channel flushing is research". R10 gains the
JIT and build exceptions of §3.5.

## 20. Living beside the shipped system

Shankar, 2026-12-18: Atrium continues on the FreeBSD kernel for now and Columen replaces
it gradually; while it is in `main` it must not interfere with the regular flow.

**Rules**

1. **Its own directory.** All Columen code lives under a top-level `columen/` (kernel,
   root task, memory manager, native runtime, ported drivers and stack). Nothing outside
   that directory depends on it.
2. **Not in the regular build or gates.** `scripts/bootstrap-atrium.sh`, the image build,
   the existing VM gates and CI jobs do not build, run or wait for anything in
   `columen/`. Columen has its own scripts and its own gates, named `columen-*`.
3. **No edits to shared code for Columen's sake** unless the change is also correct and
   tested for FreeBSD. Where a shared crate needs a second backend (the native API's
   host and Columen backends), it is behind a Cargo feature that is off by default.
4. **The FreeBSD fork is untouched** by this work. M0 items are ordinary Atrium
   improvements on FreeBSD with their own specs and go through the normal flow.
5. **Shared documents stay truthful about today.** AGENTS.md, RUNBOOK.md and README.md
   keep describing the FreeBSD-based system. Columen has one HANDOFF row and one NAMING
   row, both marked as a research track.
6. **VM use.** Columen boots in its own disposable Vaahana VMs and never uses or blocks
   the shared Mac VM queue.
7. **Its unsafe code and dependencies follow the same review, licence and verification
   rules** as the rest of the tree.

**How replacement happens**

- **Nothing switches until a gate says so.** Each milestone in §17 has an exit gate
  against FreeBSD on the same machine.
- **Service by service, not all at once.** A service is ready for Columen when it runs
  there under the FreeBSD personality and passes the same checks it passes on FreeBSD.
  The same source builds for both; that is what the personality is for.
- **Two images for a long time.** After M7 there is an Atrium-on-Columen image beside the
  regular one, for testing. The regular image stays the default until M8's gates pass on
  real hardware and Shankar decides to switch.
- **The way back stays open.** Until that switch, anything built for Columen that does
  not also work on FreeBSD stays out of the regular image.

