# columen-core: design of the kernel's logic crate

Status: **design reviewed 2026-12-20, not built**. Written before any code and attacked
by the adversarial reviewer first (lesson of change set 51); the review found one High
(D-1, device memory, §2.1) and its answers to the open questions are in §7. Step K0 is
done in the model (headers and the device rule; the slot size waits for Shankar's word on
decision X7). K1 is next. Part of [the engineering plan](columen-engineering.md);
the behaviour is fixed by [the kernel spec](atrium-microkernel.md) and by `columen-model`.
This document decides only what the model leaves open: where the kernel's state lives in
memory, how safe Rust reaches it, and in what order the crate is built and checked.

## 1. What the model leaves open

The model keeps objects in an array of records and slots in arrays beside them. A kernel
has neither. Three questions follow, and the first two change numbers that the kernel
spec has already stated, so they are decisions and not details.

1. **Where is an object's record?** Every object in the model has one (kind, size,
   parent, capability count, hold count, birth stamp, and the fields of its kind: a
   frame's three counts and seal, a table's place and entry count, a thread's wait).
   For a small kernel object the record can be the object. But a frame's memory is all
   the user's, a page table's is all the processor's, and a CNode's is all slots.
2. **Does a slot fit in 64 bytes?** Kernel spec §3.1 says so (decision X7). The model's
   slot has grown since: besides the capability, the badge and four tree links it holds
   a mapping (table, table's birth stamp, place in it), the ticket that allowed an
   executable mapping, and who is revoking it.
3. **How does code with no `unsafe` read and write memory by address?**

## 2. Decision C-D1: every object has a 64-byte header, taken from its parent's memory

`Retype` of an object takes two pieces from the untyped object: the **body**, sized and
aligned as today (4 KiB for a frame or table, `2^n` slots for a CNode), and a **header**
of 64 bytes. Bodies are placed upward from the untyped object's base by the watermark, as
in the model now; headers are placed downward from its end by a second watermark. `Retype`
returns `NoMemory` when the two would meet. A capability points at the header; the header
holds the body's address and size.

- Small kernel objects (endpoint, notification, reply, exec grant, scheduling context) are
  a header and nothing else, or a header and a short body (thread).
- An untyped object's header is in *its* parent's memory. The headers of the untyped
  objects the kernel makes at boot, and of the seven control objects, are in static memory
  whose size is fixed at boot, which the rule of kernel spec §3.2 allows.
- Header memory comes back with the rest when the untyped object has no children left and
  its watermarks are reset. Nothing is freed one header at a time.

### 2.1 Device memory has no headers (review finding D-1)

A device untyped object's memory is a device's registers. A header written there would be
a write to the device. So:

- **A device frame has no header.** Its capability names the device untyped object's
  header, the offset and the size. Nothing a frame's header carries is needed: sealing,
  executable mappings and DMA mappings of a device frame are all refused already (kernel
  spec §3.2).
- **A device untyped object makes frames and nothing else.** The smaller device untyped
  objects that `Retype` allowed until now would each need a header, and there is no place
  for one that the derivation tree accounts for. The kernel makes one device untyped
  object per region a device function decodes (per BAR) at boot, so the root task can give
  a driver the owner's capability to exactly its device; devices that appear after boot
  are out of version 1 (review finding K0-1). The model and kernel spec §3.2 changed in
  K0.
- The device untyped object's own header is static, made at boot. It counts the
  capabilities to all its frames together and holds one hold count for them: while a
  record still names any of its frames, `Retype` from it returns `Busy` (C18-2). A record
  names the untyped object's birth stamp and the frame's offset.
- Rejected: a reserve of header memory per device region made at boot (4 MiB for a
  256 MiB region), and headers from a second, ordinary untyped object (revoking that one
  would free headers in use).

Also static and sized at boot, and said here so that nobody takes them from an object:
the table of address-space identifiers, and the IOMMU's root and context tables (one entry
per device function).

Why headers from the parent and not the alternatives:

| alternative | why not |
|---|---|
| a record per page of RAM, sized at boot (as Linux's `struct page`) | untyped objects nest at one address (U, a child of half its size at the same base, a frame at the same base): one record per page is not enough, two per page (one per node of the buddy tree) costs about 2 % of all RAM for ever, whoever uses it. It is kernel memory nobody pays for, against the rule of §3.2 |
| no record at all, everything in capabilities (seL4) | the model's safety rules count per object: writers and executors of a frame, entries of a table, capabilities to an object. Deriving these from the tree on demand is unbounded |
| the header inside the body | impossible for frames and page tables; for a CNode it is the park slot's place and that is taken |

**Costs, stated.** 64 bytes per object: 1.6 % for a 4 KiB frame, nothing to speak of for
a 2 MiB one. An untyped object of `2^n` bytes no longer yields a single object of `2^n`
bytes: a 2 MiB frame needs an untyped object of at least 4 MiB (the rest serves smaller
objects). The memory manager's sizing must know it. The model's `retype` must charge the
header too, or the lockstep run disagrees on `NoMemory`; that is a change to the model and
to the one Verus proof (`proofs/untyped.rs`, placement arithmetic), made before the kernel
code.

**Header layout** (8 words; exact bits fixed in the code with compile-time assertions):

| word | all kinds | kind-specific use |
|---|---|---|
| 0 | body address, size as a power of two, kind, flags (device, zeroed, dying, parked, sealed) | |
| 1 | parent untyped object's header | |
| 2 | birth stamp (64-bit, from the kernel's clock under the lock; never reused) | |
| 3 | capability count, revokes in progress on capabilities to the object | |
| 4-5 | | untyped: two watermarks (the child count is in word 6). Kinds that are held by invalidation records keep that count here. Frame: writers by processors, writers by devices, executors. Table: where installed (header and its stamp), entries, tables below. Space: its top table and stamp. Endpoint: queue head and tail. Reply, scheduling context: their one link |
| 4-6 | CNode being destroyed (as built in K1): word 4 the zombie's slot (a root) or the next member (a member); word 5 the scan position and the first member; word 6 the last member. The husk does not fit: it is kept in word 14 of the CNode's own first slot, which is empty whenever there is a husk | thread: continues in its body (registers, wait, the two kernel-held slots) |
| 7 | **self-check**: a value derived from the header's own address and its birth stamp | |

## 3. Decision C-D2: a capability slot is 128 bytes

**Decided** by Shankar 2026-12-20 ("128 is ok"); kernel spec §3.1, §3.2 and X7 and the
ABI's `MAX_CNODE_SLOTS` (2^14) say so now.

The inventory of one slot for a frame capability under revoke with an executable mapping,
which the model allows:

| field | bits |
|---|---|
| object header address (64-byte aligned, 52-bit physical), kind, rights, depth, zombie | 64 |
| badge | 64 |
| four tree links, each a slot address with spare low bits; parent flags | 4 x 64 |
| mapping: table header, index, access, memory type, device side | 64 |
| mapping: the table's birth stamp | 64 |
| the ticket or grant that allowed execution (a slot address) | 46 |
| the revoking thread (a header address) and that thread's birth stamp, or the revoke mark | 46 + 64 |

That is ten words and some. The spare bits of the four links give 72. So 64 bytes does not
hold it, and every way of squeezing drops something a review put there: a shorter birth
stamp wraps (the spec promises none does), a revoker found lazily undoes C39-3, a mapping
without its table's stamp undoes C19-2.

Proposed: **128 bytes, 16 words**, the same for every kind, with room left (about four
words) instead of a layout that is full on its first day. Consequences:

- `MAX_CNODE_SLOTS` goes from 2^15 to 2^14, so that one `Retype` still makes and zeroes at
  most 2 MiB (C18-3).
- Memory: a pager holds one capability per mapped frame, so 4 KiB pages cost 3.1 % in
  slots instead of 1.6 %, plus 1.6 % for headers (C-D1). Large pages cost nothing
  measurable. This is the number to measure at M3 beside the page-fault path.
- Kernel spec §3.1, §3.2 and decision X7 change. X7 was accepted by Shankar as part of the
  design; all of those are provisional until M1, and he is told of this one.

The alternative kept open: 64 bytes for every kind but `Frame` and `ExecGrant`, with those
two taking a double slot. It halves the cost for everything that is not memory, and makes
slot arithmetic depend on kind, which every lookup pays for. Not proposed.

## 4. Decision C-D3: memory through one trait, by address, in words

`columen-core` has no `unsafe` (workspace lint, forbidden). It never holds a Rust
reference into object memory. It reaches memory through a trait of the hardware layer:

```rust
pub trait Mem {
    fn load(&self, at: Phys) -> Result<u64, Fault>;      // one aligned word
    fn store(&mut self, at: Phys, word: u64) -> Result<(), Fault>;
    fn zero(&mut self, from: Phys, words: usize) -> Result<(), Fault>;
}
```

- On the host (tests, fuzzing, lockstep) `Mem` is a vector of words with a map of which
  ranges exist. In the kernel it is the direct map: two short `unsafe` functions in the
  arch crate, both in the ledger, checking the address against the RAM map made at boot.
- Core code works with small typed handles (`Header(Phys)`, `SlotAt(Phys)`) whose methods
  load and store fields. A handle is only made from a capability already read from a slot,
  from a link read from a header or slot, or from the boot information. No handle is made
  from a number a user supplied: users name slots by index, and the index is bounded
  against the CNode's size in its header.
- **Every handle made from a link is verified** (review, question 4): a header carries a
  self-check word derived from its own address and birth stamp, a slot one derived from
  its address; the constructor loads it and returns `Fault` on a mismatch, in release
  builds too. The gate checks that the two constructors from a raw address appear in the
  handle module and nowhere else, and that module is the first to get Verus proofs.
- **What the check word is** (review of K1, first part): SipHash-1-3, keyed with 128 bits
  taken at boot, over the address, the birth stamp and every field that is fixed when the
  thing is made or set once and never cleared. For a header that is word 0 (body, size,
  kind), the parent, the device and zeroed flags and the sealed flag (`Seal` writes the
  check again); for a slot the object, kind, rights and badge. Counts, tree links and the
  flags of a destruction are outside it. A link that must hold is followed with
  `from_link` and a mismatch is a `Fault`; a link that may dangle is followed with
  `lookup(address, birth stamp)` and a mismatch means the thing is gone.
- **Where the key comes from**: on x86-64 `RDSEED` with retries, then `RDRAND`, mixed with
  what the loader passes from `EFI_RNG_PROTOCOL`; on arm64 `RNDR` where the processor has
  it, otherwise the loader's value. With none of them the kernel still boots and the boot
  information says the key is weak, for the root task to report: the key guards against
  the kernel's own wrong links, so refusing to boot would be out of proportion.
- **Cost to measure at M1**: one SipHash per capability read, three to six per call; the
  number goes beside the IPC round trip before the design is called settled.
- What this buys: no aliasing argument anywhere in the logic (there are no references to
  alias), the same code runs on the host bit for bit, and the trusted part of memory
  access is two functions.
- What it does not buy: a wrong address is still a wrong address. Reading a frame as if it
  were a header is not undefined behaviour in Rust, and is still a broken kernel. The
  defences are that handles have the three sources above and no other (a rule the gate
  checks by keeping the constructors private to one module), the lockstep run, and the
  invariant checker of §6 walking real memory.
- The lock: the first version has one kernel lock (kernel spec §5.5), so `&mut` access to
  the `Mem` is the lock. What cores read without it (the invalidation records, a core's
  own run state) is not in object memory and is not behind `Mem`.

## 5. Order of building

Each step is a change set that goes to the reviewer, with the model's tests for that
part replayed in lockstep before the next begins.

| step | what | lockstep against |
|---|---|---|
| K0 | the model charges a header per object (C-D1), device frames have none and device untyped objects make only frames (§2.1), CNodes have at most 2^14 slots (C-D2); proof redone | model's own gate |
| K1 | `Mem`, handles, headers, slots; boot state; `Retype` of untyped and CNode; copy, mint, move, delete, revoke with zombies and park slots; lookup with slot addresses and the index-0 rule | `ops.rs`, `tree.rs`, `addr.rs`, `tests/park.rs` |
| K2 | frames, tables with real indexes and levels, map, unmap, seal, grants and tickets; here the rules that need addresses are first enforced (gate list item 7) | `frames.rs` |
| K3 | threads, scheduling contexts, the thread's two slots | `threads.rs` |
| K4 | endpoints, replies, messages with capabilities, two-pass send | `ipc.rs`, `wait.rs` |
| K5 | cores, records, invalidation through the hardware trait, running threads | `joined.rs` |
| then | `columen-hal`, `columen-arch-x86_64`, boot on Vaahana (M1) | |

Verus proofs of single operations begin at K1, on the kernel's code and not the model's.

## 6. How it is checked

- **Lockstep** (`columen-lockstep`): the same sequence of calls goes to the model and to
  the core on host memory. After every call: the same result (same error, same progress),
  and the core's memory read back into a model state (an abstraction function, written
  once, in the lockstep crate) equals the model's state. The abstraction also checks what
  the model only counts: every header lies in its untyped object's header range, and
  overlaps no body and no nested untyped object's range (review of K0). Model slot index `n` is kernel
  index `n + 1` (C51-1). Sequences: the model's enumerations where they are small enough,
  and long random runs.
- **Invariants on real memory**: the abstraction function refuses memory it cannot read
  back (a link to something that is not a slot, a header whose kind and size disagree, two
  bodies that overlap), so every lockstep step is also a structural check.
- **The gate list** of the findings register (stack frames, no root cache, index 0, the
  two-pass send, no allocation or growing statics, the build flag for the stack probe
  fault, the named tests with addresses, every `unsafe` in the ledger).
- **Planted faults** against the lockstep run, as for the model.

## 7. Questions put to the review, and its answers

Answers (report in project files `reviews/columen/2026-12-20-core-design-review.md`):
(1) device memory, finding D-1, now §2.1; the other paths are fine. (2) Two watermarks.
(3) 128 bytes for every slot; the slot can keep only a revoke mark, with the thread
holding the slot and the mark, which saves a word and is taken; whether X7 changes is
Shankar's to say. (4) Not enough alone: the self-check word and the gate of §4. (5) K0
first.

1. C-D1: is there a case where an object must exist and its parent has no room for a
   header, other than "the call returns `NoMemory`"? (Zombies and park slots need no new
   header; a Reply made by a server is an ordinary object.)
2. C-D1: two watermarks against one. One watermark with headers interleaved is simpler and
   wastes alignment padding between 4 KiB bodies.
3. C-D2: 128 bytes for every slot, against the double slot for two kinds.
4. C-D3: is "no handle from a user's number" checkable enough as a module-privacy rule?
5. K0 before K1: changing the model first keeps the lockstep exact. The alternative is an
   abstraction function that hides headers and a lockstep that tolerates `NoMemory`
   differences, which hides real ones.
