# columen-core: design of the kernel's logic crate

Status: **design reviewed 2026-12-20; steps K1 to K3d built** (§5). Written before any code and attacked
by the adversarial reviewer first (lesson of change set 51); the review found one High
(D-1, device memory, §2.1) and its answers to the open questions are in §7. Step K0 is
done in the model (headers and the device rule; slots are 128 bytes, decision X7). Part of [the engineering plan](columen-engineering.md);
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

- Small kernel objects are a header and nothing else (the control objects) or a header
  and a short body (scheduling context, reply, thread; an endpoint too, §4b).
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
- **Where the frame is, is in the capability** (built in K3d). The slot's first word
  names the device untyped object and says "Frame"; word 13, which in other slots names
  the other end of an executable mapping (a device frame never has one), holds the offset
  of the frame's first byte from the object's, its size as a power of two, and a flag set
  in no other slot. The word is written when the slot is filled, never after, and is
  under the slot's self-check; a copy and a move carry it. Reading a capability checks
  it again: the object is a device untyped object, the size is one frames have, the
  offset a multiple of it, the end inside the object.
- **What is counted, and where.** The capabilities to all frames of one device untyped
  object are counted together in that object's count of what was made from it. With the
  last of them the object's watermark goes back to 0, and the object goes if no
  capability names it. Nothing else is counted for a device frame: it has no writers or
  executors to keep apart.
- **A revoke of a device frame is counted on its device untyped object**, there being
  nowhere else, so while it is unfinished nothing is derived from any frame of that
  object and no frame is made from it (kernel spec §3.2). The reviewer's alternative, to
  look for a marked ancestor at each derivation, needs a way up from a slot to its
  parent; a slot reaches its parent only along its siblings, which is not bounded by the
  depth limit. To be weighed again if a driver is ever seen to wait for this.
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

## 4a. Decision C-D4: a page table object is two pages

Met at step K2, not foreseen in §1. `MapTable` and `Map` walk from the address space to
the table an address falls in, and need that table's *header*: its count of entries and of
tables (only an empty table comes out), and its address and birth stamp for the record of
what is put into it (kernel spec §3.6). An entry of the table above holds the address of
the table's page. The header is elsewhere, at the far end of the untyped object the table
was made from (C-D1), and nothing leads from the page to it.

| way | why not, or why |
|---|---|
| the caller names the table above by a capability | the authority for `MapTable` and `Map` is the address space, by design: tables in a space may be held by others (C37-1), and a walk needs no capability |
| the header's address in the spare bits of the entry | x86-64 leaves 14 bits to software in an entry that points to a table; a header address needs 46 |
| the header next to the page, for this kind only | a page must be 4 KiB aligned, so a header in front of it costs a page anyway, or a second placement rule in `Retype` and its proof |
| search the headers of the untyped object | not bounded |
| **a second page in the object: one word per entry, the header of the table installed there** | chosen |

So a `PageTable` object is 8 KiB. The first page is what the processor or the IOMMU
reads, and only the kernel writes it. The second is the kernel's own. A walk goes by the
second page alone and reads the first only to ask "is this entry empty", so the kernel
never has to decode an entry, and nothing a processor does to an entry (accessed and
dirty bits) can mislead a walk. The word is written with the entry and cleared with it,
both through the record of the table that was put there.

Cost: a table maps 2 MiB with 4 KiB pages, so tables go from 0.2 % of mapped memory to
0.4 %. Only tables above the last level need the second page; a 4 KiB kind for the last
level would take the cost back, at the price of a second kind and a rule about which
goes where. Not proposed now; to look at with the other memory numbers at M3. The words
beside leaf entries are free for a use that may be worth more: the slot of the frame
capability that made the mapping, which would let the checker of §6 verify every entry
of every table against a capability.

My decision, put to the review with step K2. The model's `PAGE_TABLE_BITS` is 13 for it,
kernel spec §3.2 says two pages.

Also settled here, because the kernel spec said two things: **the top table is a
`PageTable` object like the others**, installed with `MapTable` at level 1, as in the
model. The `AddressSpace` object does not contain a root table. On x86-64 the entries of
the kernel's half of a top table are written by the kernel when the table is installed
as one and cleared when it comes out; that is for the architecture step, and until then
the user half (entries 0 to 255) is all any call reaches.

The entry format is in one file (`core/src/pte.rs`): x86-64 with four levels now. arm64
with the 4 KiB granule has the same shape and other bits; the IOMMU's format comes with
DMA domains.

## 4b. Decision C-D5: endpoints, replies and what a waiting thread keeps (step K4)

Built (`core/src/wait.rs`). Reviewed as a design on 2026-12-21 and accepted with the
additions marked "(review)" below; the code follows this section, and where building
changed it the text says so.

**An endpoint is not header-only.** §2 said so, and gate list item 12 asked the model to
learn objects without a body. It is the other way round. An endpoint that loses its last
capability with threads waiting is destroyed in steps like a CNode, and its zombie may
have to be set aside in the endpoint's own park slot (finding C50-5): that slot is 128
bytes like any other, and no header has room for it. So an endpoint's body is

| words | what |
|---|---|
| 0 to 15 | the kernel's own slot, as the first slot of a CNode or a thread: the park slot |
| 16 | the thread to be served first, by header; a flag says whether those that wait are callers or receivers |
| 17 | the root of the tree they are in (§4s) |
| 18 | how many ever joined it |

which is 152 bytes, so 256 (`2^8`): 320 bytes of memory an endpoint with its header.
The model's `ENDPOINT_BITS` becomes 8 to match. An endpoint never has callers and
receivers waiting at once (each arrival serves or sends away the other kind until none
is left), so one queue is enough. The destruction words of the header (zombie slot or
next member, scan and first member, last member) are used as for a CNode; an endpoint
has nothing to scan but its queue. **Cost, to be weighed at M1:** seL4's endpoint is 16
bytes; ours is 20 times that because a zombie is a slot. A cell with thousands of
endpoints pays for it. (review) The park slot stays: without it a destruction from
other memory would wake the endpoint's waiters at a step each, so a server could put
the last capability to its endpoint into memory lent by the memory manager and have the
manager's revoke pay for every client waiting there, which is what C50-5 forbids.
Endpoints are per service, so the size is acceptable; kernel spec §3.2 states it.
(review) The read-back checks that the callers/receivers flag changes only while the
queue is empty.

**A Reply object** keeps the model's size (64-byte body): word 0 the thread it holds, by
header. The thread names it back, and both ends are read through one accessor, as for a
thread and its SchedContext.

**A waiting thread keeps names, never slots** (C45-2, C46-1), in the words of its body
after the three it has now:

| word | what |
|---|---|
| 51 | what it waits in (none, calling, receiving, answering) and the header of the endpoint or the Reply object |
| 52, 53 | the thread to its left and to its right in the endpoint's queue, a tree since 2026-12-27 (§4s) |
| 54, 55 | its root CNode when it began to wait, by header and birth stamp: a link that may dangle, followed with `Header::lookup` |
| 56 | the address of its endpoint capability |
| 57 | receiving: the address of its Reply capability |
| 58 to 60 | calling: the addresses of the capabilities offered |
| 61 | what it does with each (move, or copy with which rights) |
| 62 to 64 | the addresses of the slots it receives into |
| 65 | what it accepts (moved, owner's right, kinds) |
| 66, 67 | how its last wait ended: nothing yet, an error, or a badge |
| 68 | answering: the Reply object that holds it, by header (added in building: the Reply object names the thread, and a link is believed only when both ends say so) |

One root for every name of a wait: a thread names slots from its root CNode and from
nowhere else (the model's forms that take bare slots are test scaffolding and have no
kernel twin). The queue is linked both ways so that taking a thread out, from anywhere,
is one step; the endpoint's ends and each neighbour's link are checked against each
other when read. (review) `SetRoot` and losing the root end a wait, so at every meeting
the thread's root slot must still name the root kept with the wait, by header and
stamp; anything else is `Corrupt`.

**Calls built:** `call`, `recv` (both by a thread, with addresses, with a budget),
`reply`, `send_now`. Every meeting follows the names again and judges both sides as
they are then.

**A message's capabilities are checked, then moved, with no way to fail between**
(gate list item 4). The model tries the transfer on a copy of the whole state and
keeps the copy if every item went through; the kernel cannot. It makes one pass that
only reads, item by item, with every check `copy` and the move make, and a second that
only writes. That is sound if no item's check depends on an earlier item's effect, and
the rules already in the model give most of it: no slot is named twice on either side
and none by both. What is left to show, item against item: two copies of capabilities
to one object (the count of capabilities, which overflows only beyond what memory can
hold); a move that takes away an executable mapping another item's capability is the
other end of (the mapping goes either way, and neither check reads it); a copy and a
move of capabilities under one revoke (both refused by the same test). The lockstep run
compares the answers of the two, so an order the kernel gets wrong shows as a
different error. (review) Four rules for the two passes:

1. Pass 1 adds up, per object, what the items will add to a count (capabilities to
   the object; for device frames the count on their device untyped object), and checks
   the count plus that sum, not the count plus one for each item alone.
2. When a frame capability and the ticket or grant its executable mapping runs through
   are both items, the mapping is dropped once: dropping a mapping whose other end is
   already cleared does nothing.
3. Pass 1 follows every address there is, the sender's endpoint capability, the
   receiver's, its Reply capability and the slots received into, before pass 2 writes
   anything. A CNode capability moved by one item, through which a later item was
   reached, changes nothing for that later item, as in the model.
4. Pass 2 never makes or destroys an object: no last capability goes, no zombie
   appears. Asserted, so that pass 2 cannot fail.

The frame-with-its-ticket pair and a device frame in a message are written-out tests
in the lockstep world. The count across items is a unit test of the core, because no
lockstep world can hold the 2^32 capabilities it takes to reach the limit: the test
writes a count one below the limit into a header and sends two copies.

**How the two passes are kept apart in the code.** `derive_into` and `move_cap` are
each a function that only reads (`derivable`, `movable`) followed by one that only
writes, and the calls outside a message use the same pair. Pass 1 of a message calls
the reading halves with the sum of rule 1; pass 2 calls the writing halves, and a
refusal there is `Corrupt`, never an error the caller sees. The kernel's count of
objects emptied is read before and after pass 2 and must not have moved (rule 4).

**An endpoint's destruction** wakes one waiter a step with `PeerGone`, the queue being
the only thing it has to go through; a thread taken out of a queue for any other reason
(suspended, its root or its own capability lost, `SetRoot`) gets `Cancelled`.

**Clock.** The model takes a stamp when a thread joins a queue (its place in line). The
kernel's queue is a list and needs no stamp, but takes one at the same moments, so that
the two clocks stay equal for the comparison. (review) Both take it after every check;
a planted fault that takes it before the last check must be found.

**Notifications** (`notify.rs`, after K4): the object is two words, the bits and the one
thread that waits; the thread names the notification back and keeps the address of the
capability it waited through. `signal` judges that thread as a meeting judges a receiver
(the capability still there, the same object, the read right) and wakes it with the word
or sends it away and keeps the bits; `wait_on` takes the word or begins to wait, judging
a thread that already waits there first. The last capability's going lets the waiter go.
No loop anywhere: each is one step.

**Not in K4:** timeouts, priorities, the layout of a message's words
(they are copied by the trap path, which comes with the hardware layer).

## 4c. Decision C-D6: cores, records and holds (step K5)

K5a is built (records, holds, `Busy`, `serve`, `retire`; `core/src/cores.rs`);
K5b (what a core runs) is not. What building changed is under "As built" at
the end of this section. Reviewed as a design on 2026-12-21: nothing
High, three findings taken in, marked "(review)". Put to the review first, as §4b was. The model is
`joined.rs`: the capability state run by K cores, each with what it runs, the
record of what it has taken away, and the holds that keep memory from being used
again while a core or the IOMMU may still reach it.

**The kernel cannot do what the model does.** The model runs a call on a copy of
the whole state, compares the mappings before and after, and for a call that
removes more than a record names tries smaller budgets until it fits. The kernel
has one state and no way back. So it writes its record while it works:

- Every removal passes one of a few functions (a mapping in `drop_mapping`; a
  table or an address space in `detach`; a thread that must stop where
  `cancel_wait` and `give_up` are called today). Each of these adds an entry to
  the record of the core that made the call. Nothing else changes in the calls.
- **The record's room is a second budget.** A loop that takes a unit of budget for
  a step (`remove_slot`, `remove_descendants`, a destruction) also stops, as
  "preempted", once the record names `RECORD_FULL` things or more. One step, and
  one call that has no loop, adds at most `STEP_MOST` entries (to be established
  from the code and asserted: I count 3, for a message with three mapped
  capabilities given away, and 2 for a table taken out, which names the table
  and its space). A record has room for `RECORD_FULL + STEP_MOST - 1` entries, so
  it cannot overflow.
- **This needs changes to the model, made first (done).** A third came out of
  making them: a lower table that was cut loose and is then removed used to be
  added to the record of the core that took the upper table out. The kernel
  spec lets a core write no record but its own (§5.5 rule 6), so the call that
  removes the table now names it in its own record and waits, and a core that
  answers a record forgets every pointer to a table it names and what it loaded
  through it. (1) Its rule for a call
  that removes too much becomes the kernel's: the call stops after the first
  step at which the record is full, instead of "as many steps as stay within the
  bound". (2) Its bound counts what the kernel must count: mappings, tables taken
  out and address spaces named, together. Today it bounds only mappings, and its
  lists of tables and spaces are as long as there are objects, which the kernel
  cannot have. The enumerations of the joined model are run again after both.

**What a record is, in memory.** Per core, in memory handed over at boot (a region
sized for the number of cores; the kernel has no memory of its own after boot,
§3.2 of the kernel spec): the cores that have yet to answer, one bit each, and one
for the IOMMU (so at most 63 cores); what the call returns when all have answered;
a serial number; and the entries. An entry is one of

| entry | names | holds |
|---|---|---|
| mapping | the frame (header and stamp), the address space or DMA domain, the address and size, the access, the table the entry was in | the frame; for a frame of device memory, its device untyped object |
| table taken out | the table, the address space it was in | the table |
| address space or DMA domain destroyed | it | it |

(review, C-K5-1) A table entry holds the address space as well as the table, as
the model does: translations and remembered table pointers are tagged with the
space's identifier, so the identifier must not go to a new space while the record
is unanswered. A destroyed space is named and held even when it has no mapping and
no table, for the same reason, and because a core that runs nothing may still have
its root loaded; the identifier is freed at `let_go`. For a destroyed DMA domain
the device table entry is cleared and invalidated before the IOMMU answers.

and, apart from the entries and not counted with them, **one place for each other
core**: the thread that core was running and the thread whose floating-point
registers it has loaded, when this call stopped or destroyed them. A core runs
one thread and has one set of registers, so these are bounded by the number of
cores and need no budget. The per-core blocks have no check word: nothing links
to them, their addresses are fixed at boot, and what they name is followed with
`Header::lookup`, which finds only the object the link was made for.

(review, C-K5-2) **No refusal follows a removal, and that is made structural.**
The first entry written in a call sets a mark; any refusal returned after it is
turned into `Corrupt`, and a planted fault that refuses after `drop_mapping` must
be found. A call that ends "preempted" with a record waits for every answer
before its core makes another call: one record a core, which is also what keeps
the holds on one object at no more than the number of cores. Asserted at `run`.

(review, C-K5-3) **`STEP_MOST` is counted, not argued.** The lockstep run keeps
the most entries any one step added and fails above the constant; a planted
fault with one place less must overflow. Two cases are written out: a thread's
destruction that empties its address-space slot, holding the last capability to
the space, in the same step as its root slot; and a stale mapping named again
inside `drop_mapping`.

**Holds.** A header gets a count of the records that name its object (7 bits in
word 1, beside the flags; one hold for each record however often it names the
object, so the count is at most the number of cores). The model counts one hold
for each naming; only "held or not" is compared. `release` refuses an object that
is held; the last capability going leaves it as it is, cut loose, and `let_go` at
the record's retirement releases it. Its untyped parent still counts it as a child
meanwhile, so the parent's memory is not handed out again; `Retype` that fails
only for that answers `Busy` (C24-1), for which an untyped header counts its
children that have no capability left (32 free bits of word 6). A device untyped
object's watermark goes back to 0 only when it has no frame capability *and* no
hold (gate list item 13).

A page table that is taken out while a walk still reaches it is named with its place:
the space, and the addresses that went through it (all 48 bits for a top table).
`Kernel::place_waits` asks the unanswered records for it before a table, a page of 2 MiB,
or anything in a DMA domain is put at an address (kernel spec §5.5 rule 9).

**Stale mappings are named again by whoever removes them** (C25-1, C26-1). When
`drop_mapping` finds the table or the address space of a mapping gone from where
it was, it asks whether a record some party has not answered names that table,
a table above it (by the links a cut-loose table keeps, at most four), or the
destroyed space; that is a scan of every core's record, bounded by cores times
room. If so the mapping gets an entry and its frame a hold, like a live one. If
not, nothing can still reach it and it is dropped without a trace, as today.

**Held back, never the remover.** `Seal` and a writable or executable `Map` answer
`Busy` while an unanswered record names a mapping of the frame that would rule
them out (same scan). `MapTable` answers `Busy` for a table that is held, or that
was beneath a table an unanswered record names. Nothing that takes away is ever
answered `Busy` or put off (C26-1).

**What a core runs.** In its block: the thread, its address space and the top
table it loaded, each by header and stamp; and the thread whose floating-point
registers are loaded. `dispatch(core, thread)` needs a thread that can run, an
address space with a top table, registers loaded on no other core, and an idle
core. The kernel never keeps a thread's root CNode per core (gate list item 2):
every call reads it from the thread.

**Every call is made by a core.** One wrapper, `Kernel::run(core, hardware, call)`:

1. A core with a record of its own makes no call.
2. Entry check: if the thread the core runs can no longer run, or the root it
   loaded is no longer its address space's top table, the core stops running it
   and the call is not made (C41-1).
3. The call. Calls of a thread (`call`, `recv`, a thread's revoke) take the thread
   from the core, not from an argument: this ends the harness handing callers in.
4. Exit: a thread of the caller's own that can no longer run (it blocked, it
   suspended itself) leaves the core here, with no record; registers of a thread
   that is gone are dropped.
5. If the record has entries: the bits of all other cores are set (and the
   IOMMU's, if a device mapping or a DMA domain is named), the hardware is told
   to interrupt them, and the answer is "waiting"; the result is kept in the
   record. Otherwise the result is returned.

`serve(core, hardware)` is what a core does when interrupted or while it waits:
for each record with its bit set, forget the mappings named (through the hardware
trait: an address range in an address space, or a whole space), stop running a
named thread or one in a named space, save or drop named registers, clear the
bit. `resume(core)` retires the core's record once no bit is set: lets go of every
hold and returns the kept result.

**The hardware trait** has only what these need: interrupt a set of cores; forget
a range of an address space on this core; forget a whole address space; ask the
IOMMU to forget, and whether it has. It is passed to `run`, `serve` and `resume`
and stored nowhere. In the lockstep run the harness is the hardware: it keeps a
TLB and a remembered table pointer for each core, **loads them by walking the
tables in the kernel's memory from the root the kernel told that core to load**,
and compares them with the model's after every step. So a missing invalidation
shows as a translation the model's core has forgotten and the kernel's has not.

**One locked section a step.** `run`, `serve`, `resume`, `dispatch` are each made
under the kernel lock here, which is the joined model's grain. Kernel spec §5.5
rule 6 lets a core clear its bit and retire its record without the lock; that is
`cores.rs`'s subject and comes with the architecture layer, where the lock is. It
changes no rule above, only who may write the word of bits.

(review, C-K5-4) `serve` answers every record that waits for the core, in one
locked section, and `resume` serves before it retires: answers in the order of
posting is a rule of the model now (`JoinRules::answer_in_order`, invariant
`AnswerOrder`), not a property of how `serve` happens to be written.

**Left to the architecture layer, stated here so they are not lost:** records are
answered oldest first or all at once, the IOMMU's by the order of its command
queue (kernel spec §5.5 rule 6); an idle core
loads the kernel's own root (the model clears what a core runs when it yields;
hardware keeps the last root loaded until told otherwise); address space
identifiers are freed only at `let_go` (C29); which cores need to be told (all, in
this step); the trap page; saving registers.

**As built (K5a).** Where the code differs from the text above, the code and
this paragraph are right.

- `Boot.cores: Option<CoreMemory>` (base, number of cores up to 63, how many
  entries make a record full). With `None` nothing is recorded or held: one
  core and no IOMMU. With cores, every call is made inside
  `Kernel::run(core, hardware, call)`.
- A core's block is 4 words and 6 words an entry. An entry is a mapping, a
  table or a space, each one thing against the room. A table taken out of a
  space a walk still reaches adds the table and the space (the space once a
  record); a destroyed space adds itself and its top table; a table already
  cut loose adds itself alone, and only while a record that counts (one some
  party has yet to answer, or the caller's own, in progress) names a table
  above it.
- One hold for each record: the entry that counts it is flagged. `HOLDS` is 7
  bits of header word 1. An untyped header counts the holds on everything made
  from it, at any depth, and on itself for device memory (`HELD_WITHIN`, 32
  bits of word 6): while that is not 0, `Retype` and `MakeDomain` answer
  `Busy` where they would answer `NoMemory`.
- The `Busy` checks of `Seal`, `Map` and `MapTable` come right after the first
  capability is resolved, before the other refusals, where the model has them.
- The function that retires a record is `retire` (`resume` is a thread's).
  `retire` answers the other cores' records first (C-K5-4).
- The hardware trait: `interrupt(cores)`, `forget(core, space, address, size)`,
  `forget_space(core, space)`, `device_forget(domain, address, size)`,
  `device_forget_domain(domain)`, `device_wait(serial)`. A record that waits
  for the IOMMU always ends what it queued with `device_wait` of its own
  serial number; the IOMMU's completion comes back as
  `iommu_answered(serial)`, which answers the records up to that number and
  no newer one (review finding C-K5a-6). Nothing is told for a mapping that
  led nowhere or for a table entry (kernel spec §5.5).
- A core that answers a record walks no table and reads no object: the entry
  carries the address, the size and the address space's name. So what the
  record names may be destroyed between posting and answer. This rests on
  the order of answers (C-K5-4, C-K5a-8).
- A record entry for a table that was cut loose asks the IOMMU too if the
  record that cut it loose still waits for the IOMMU.
- For checkers: `record(core)`, `record_entry(core, i)`, `most_in_a_step()`.
- `STEP_MOST` is 3 for messages; without threads the most a step adds is 2, so
  the largest record of K5a is 3 entries of the 4 there is room for. The fault
  "one place less must overflow" (C-K5-3) is owed at K5b, where messages run
  on cores.

**As built (K5b).** What a core runs is in the kernel now
(`core/src/cores.rs`), against the joined model's threads and waits.

- A core's block has, outside its record and kept when the record is
  retired: the thread the core runs, the address space it runs it in, the top
  table it loaded for that, and the thread whose floating-point registers are
  loaded on the core; each by header and birth stamp. A record names threads
  after its entries: room for two for each other core (the one it runs, the
  one whose registers it has), each named once and held once. Threads do not
  count against the record's room, as in the model.
- `dispatch(core, hardware, thread)`, `yield_core`, `save_registers` are the
  model's `Dispatch`, `Yield` and `SaveFpu`; each answers `false` with nothing
  changed where the model's step cannot happen.
- `run` at entry: a core whose thread can no longer run where it runs it
  (the thread, its capability to the space, or the top table the core loaded)
  stops running it and answers `Ran::Stopped`; the call is not made (C41-1).
- `run` after a call that was not refused looks at what every other core
  runs: a thread that can no longer run there, and a thread with no
  capability whose registers another core has loaded, are named, unless a
  record that core has yet to answer names the thread already. That record
  holds the thread until the core has answered, and the core stops it when
  it does. So a call waits only for the threads it stopped itself, and a
  call of a third core meanwhile posts nothing and is done at once (review
  finding C-K5b-4; before, every call of every core waited for the one core
  that had not answered).
- A thread that is released within the call that takes its last capability
  would be gone before that look. So a thread is named at the moment its
  count of capabilities reaches 0, in the three places where that happens
  (a slot emptied, a zombie folded into another destruction, the end of its
  own destruction), if another core runs it or has its registers.
- `run` at exit: the caller's own thread leaves the core if it can no longer
  run (it waits, it stopped itself), with no record; registers of a thread
  with no capability are dropped. The second also after a refused call: it
  is the one thing a refused call may change. It is state of the core's own
  hardware, not of any capability, and writes no entry.
- For the hardware layer. A core that stops at entry (`Ran::Stopped`) has
  not made the call and returns no result for it: the thread is left so
  that it makes the trap again when it next runs (C-K5b-5). The harness
  flushes nothing at a thread switch because a core that runs nothing has
  no top table loaded; a real core without address space tags flushes at
  the switch, and with tags a tag is not given out again while a record
  names its space (C-K5-1).
- `serve`: besides forgetting, a core stops running its thread if the record
  names the thread, its address space or the top table the core loaded, and
  lets go of registers of a thread the record names: saved into the thread
  if a capability still names it, dropped if not.
- `Kernel::current()` is the thread the calling core runs. The harness's
  calls of a thread (`call`, `recv`, a revoke as the thread's own) take the
  caller from it, as the trap path will; the functions still take a header.
- The hardware trait gained `load_root(core, table or none)`,
  `load_registers(core, thread)`, `unload_registers(core, thread or none)`.
- `let_go` leaves an object that is still part of a destruction made in
  steps (C-K5b-1).
- The joined model's `Call` carries up to three capabilities and `Recv` takes
  up to three, so that the meeting which gives away three mapped
  capabilities runs among cores: three entries in one step, which is
  `STEP_MOST`, counted (C-K5-3). The fault "one place less must overflow"
  cannot be planted as stated: a message's three entries always go into an
  empty record (a call that sends is not made in steps), and a call made in
  steps adds at most two in a step, so with a record full at two the room of
  four is one more than anything reaches. What guards the constant is the
  count after every step and the test that reaches three.

**Order.** K5a: the model's two changes; per-core blocks, holds, records for
mappings, tables and spaces, `serve` and `resume`, the `Busy` rules; lockstep
against the joined model without threads. K5b: what a core runs, dispatch, the
entry and exit checks, threads stopped on other cores, waiting threads leaving
their core.

**Answers of the review to the questions below:** (1) fine, every step removes at
least one thing; (2) no, see C-K5-1; (3) fine if an entry first looks in its own
record and `let_go` lowers once, with at most 63 cores asserted at boot; (4) fine
with a gate check that the region lies outside every untyped object and no link
leads into it; (5) fine.

**Questions for the review.**

1. The two model changes: is "stop after the step that fills the record" as good
   as "the most steps that fit"? It gives up nothing I can see, and the measure
   of a revoke (rounds left only fall) does not depend on which of the two.
2. Counting tables and spaces against the record's room: a revoke that destroys
   many empty address spaces now takes several rounds of waiting. Is there a
   reason a destroyed space that has no mapping and no table needs naming at all,
   other than cores that run a thread in it (which the per-core places cover)?
3. One hold for each record instead of one for each naming.
4. Per-core blocks without check words.
5. `serve` and `resume` under the lock in this step.

## 4d. Design note S-1: a thread that blocks in a call and runs again (not built)

Written before code and sent to the review. `Wait` is the first call the hardware
kernel makes in which the caller stops running and is later to go on; a call on an
endpoint is the second (the trap path answers `Unsupported` to both today). Interrupts
for drivers (hal spec §5e, H5-16) rest on it: a driver waits at its handler's
notification.

What exists. The core has `dispatch(core, thread)` and no policy; the model takes
"which thread a core runs next" as a free choice of the world around it. A thread that
begins to wait is taken off its core by the call's own record; its registers stay
loaded on that core until someone needs them. The thread object has an answer word,
which the call that ends the wait sets. Only a test image puts a thread on a second
core, with a one-slot note (hal spec §5c, H4-7), which the review allowed as a thing
to be replaced, not grown.

**S-1a. Each core has a queue of threads that are ready.** Head and tail in the core's
block, one link word in the thread, first in first out. A thread is in at most one
queue and in none while it runs or waits. A thread has a home core, a field of the
thread: the core whose queue it joins. It is set when a thread is first resumed (the
resuming core) and by the test image's call; nothing else moves it in this step. No
priorities, no time slice, no budgets, no stealing: those are the scheduler's step,
which keeps the queue and replaces the rule that picks from it.

**S-1b. Becoming ready is one place.** Every way a thread comes to be able to run
(`resume`, a wait ended by a signal, an answer, a cancellation or a send-away, time
given to its SchedContext) ends in one function that puts it on its home core's queue
if `can_run` holds and it is neither running nor queued. Every way it stops being able
to (`suspend`, a wait begun, time taken, its last capability going) takes it out: the
link is doubly threaded so that this is a fixed number of stores.

**S-1c. The invariant that says no wake-up is lost.** In the model and compared in
lockstep after every step: a thread that can run is running on a core, or is in
exactly its home core's queue; a thread in a queue can run. The model gets the queues
as state (they decide what happens next, so they are not ghost), and `Dispatch` in the
joined model becomes "a core that runs nothing takes the head of its queue" instead of
a free choice. The H4-7 note and its trap go.

**S-1d. A core that leaves the kernel with nothing to run takes its queue's head.**
In the trap path's `answer`, after the call: if the core runs no thread and has no
record to wait for, it dispatches the head; if the queue is empty it idles. A thread
that yields goes to the tail and the head is taken (which may be itself).

**S-1e. Telling another core.** Putting a thread on another core's queue sends that
core the serve interrupt the records already use, if that core is idle (a word in its
block says so, written under the lock). A core in a program is not interrupted for it
in this step: with no time slice it has nothing to do with the news until its thread
blocks or yields. That is a starvation the scheduler's step ends, and it is said in
the boot line of a test image, not hidden. An idle core that is told looks at its
queue in `serve`, which it does already for records.

**S-1f. The answer reaches the registers at dispatch.** When a thread is dispatched
and its answer word is set, the status and the value are written to its registers,
which that dispatch has just made this core's, and the word is cleared; the model
clears it at the same step. Nothing writes a waiting thread's saved registers from
another core, so the rule "registers on another core are that core's to save" is not
touched. A thread suspended while its answer is set keeps it until it runs.

**S-1g. `Wait` and `Signal` as traps.** `Wait`: capability register names the
notification, one flag word says whether to wait; bits there are returned at once in
the first message register; else the thread waits and the core goes on by S-1d.
`Signal`: capability register only; never waits; the caller is told only of its own
errors. Neither has a method row: they are traps of their own.

**S-1h. An interrupt's signal** (for H5-16) is `signal_object` made by the core the
interrupt arrives on, under the lock; a woken handler thread whose home is that core
runs at once if the core was idle, by S-1d. As built: `Kernel::arrive` (`core/src/irq.rs`;
hal spec §5e, "H5-16 as built in `columen-core`"), which clears the core's idle word and
ends in `settle` like every other entry.

Questions for the review. (1) Is a home core that nothing moves acceptable for this
step, given that it makes a busy core's queue wait while others idle? (2) S-1e leaves
a core in a program untold: is that the right side to err on before there is a timer?
(3) Should the queue be in the model as state (S-1c), or should the model keep its
free choice and the queue be checked as a refinement in lockstep only?

**The review of S-1 (2026-12-23, no High, "go ahead"): what it changes.**

- *C-S1-1 (Medium): the wake-up lost at idle.* A core that set its idle word, let the
  lock go and then halted could take the serve interrupt in between and halt with a
  thread in its queue. Rule: the idle path sets the word and looks at the queue with
  interrupts off, then lets them on and halts as one pair of instructions (an
  interrupt is taken only after the halt has begun, and ends it). `serve` clears the
  word. In the model idle is two steps, "set the word and look" and "halt", and
  lockstep holds the kernel to them. Plant: look before setting the word.
- *C-S1-2 (Low): registers loaded on a core that is not the home.* The home changes
  only while the thread neither runs nor has its registers on any core, or the change
  saves them first; asserted in lockstep.
- *S-1b.* The list of what stops a thread being able to run is everything that changes
  `can_run`: also a root or space slot that goes, the SchedContext unbound, the untyped
  memory under the thread deleted or revoked. Plant: `SetSpace` on a queued thread
  without taking it out.
- *S-1f.* A write of the thread's registers by its owner drops an answer not yet
  delivered: the owner's write wins.
- *The questions.* (1) A home that nothing moves: yes for this step, said in the boot
  line. (2) A core in a program stays untold: yes. (3) The queue is model state; the
  free-choice `Dispatch` stays as a second, wider world in the joined model, so that
  rules that hold under any choice are still checked there.

**S-1 as built in the model** (`model/src/ready.rs`, `joined.rs`,
`model/tests/joined_ready.rs`; nothing in the kernel yet). Where it differs from the
note, for the review:

- *A thread's core is its SchedContext's.* `SchedControl.Configure` names the core the
  time is on; there is no home field of the thread and no "core that resumed it". Time
  is handed out for a core, so whoever holds the SchedControl decides where a thread
  runs, and a test image needs no call of its own to put a thread on a second core. A
  thread whose time moves joins the other core's queue at the tail. And a thread
  whose SchedContext becomes another (lent time in place of its reserve, or the
  other way) joins the tail of the queue of its new time's core, also when that is
  the core it ran on: a change of time is a new turn. If it kept its turn a thread
  could hold a core by bringing such changes about itself, since a receive cut
  short is in a server's own hands (C-B-9; review of 2505818e).
- *The address space is not part of "can run".* A thread is queued by `can_run` alone
  (a capability, resumed, not waiting, time), which only ever changes one thread at a
  time. Whether its address space has a top table is looked at when the thread is at
  the head: one with nowhere to run is stopped there as `Suspend` stops one
  (`stand_down`) and the next is looked at. Otherwise taking a top table out would
  have to visit every thread of the space. So the plant asked for by the review
  ("`SetSpace` on a queued thread without taking it out") has nothing to find; the
  kernel's plant will be "`Suspend` without taking it out".
- *The model looks at every thread* at the end of each step (`make_ready`) and so
  cannot forget one; the kernel has to bring the same about where it changes a
  thread, and lockstep compares the queues after every step.
- *Taking the head is the end of a step, not a step.* Every step in which a core comes
  to run nothing (its thread waits, yields, is stopped by a record it serves, or its
  own waiting call is retired) ends with the core running its queue's head or setting
  its idle word, as the kernel does under the one hold of the lock. `Take` is a step
  only for a core that has never run anything.
- *Idle is two steps* (C-S1-1): the word is set and the queue looked at in the step
  above; `Halt` is the next. A core whose word is set takes no interrupt until it has
  halted; the interrupt, for a record or for the queue, ends the halt (`Serve`). With
  the rule `tell_idle` off, or `halt_pair` off (the interrupt taken before the halt),
  a core sleeps with a thread in its queue: `JoinBroken::LostWakeUp`, found by the
  hand case and by the enumeration (every order of 28 steps to depth 7).
- *Registers* (C-S1-2): a core that sets its idle word saves the registers it has
  loaded, so an idle core holds none. A head whose registers are still on another
  core (its time moved while that core was in the kernel) is not run; the core sets
  its idle word, and the core that lets the registers go tells it.
- *The answer* is taken from the thread when it is put on a core (`deliver`). The
  model has no call that writes a thread's registers, so "an owner's write drops a
  pending answer" is owed with that call.
- *The order of joining.* Threads that one call makes ready join in the order the call
  woke them (a stamp at each place a wait ends, a thread is resumed, time is given or
  bound, a core stops running it), not in the order of their objects; the turns are
  counted from nought again after each step, so two states that differ only in how
  long they have run are one.
- *C-S1-3 (Medium, by the review of 7ec8726, closed in the model).* A program could
  line up any number of threads with nowhere to run and make one look at the queue as
  long, under the lock. One look stops at most `MOST_STOOD_DOWN` (2, in the model and in
  the kernel alike); if the queue is not empty then, the core stays as it is, running
  nothing with its idle word clear, and looks again after letting the lock go (`Take`).
  The model counts the threads a step stopped and its check refuses more
  (`JoinBroken::LongTake`); the rule `bounded_take` off is the plant, found.
- *C-S1-4 (Low, by the same review): what being stood down means.* A thread that is
  at the head of a queue with no address space, or one with no top table, ends up as
  `Suspend` leaves one. Nobody is told, and it stays so when the space or the table
  comes back: **its owner must `Resume` it.** To be said in the ABI's text for
  `Thread.Resume` and `AddressSpace.MapTable` with the kernel code; a fault message
  to the thread's fault endpoint would be better and comes with faults as messages.
- Owed in the kernel by that review: `Configure` naming a new core for a bound,
  queued thread moves it between the queues in the same step (plant: without the
  move).
- The cores as they were, run by `Dispatch` with any thread that can run, remain the
  default of `Joined`; `with_queues` turns the queues on. Every earlier test runs in
  the wider world unchanged.

**S-1 as built in the kernel** (`core/src/ready.rs`, and what calls it in `cores.rs`,
`threads.rs`, `wait.rs`, `notify.rs`; `kernel/src/call.rs`; the image's `waiting`).

- *Where the queue is.* A core's block has the head, the tail and the idle word. A
  thread that is ready has a word saying so and on which core, and is linked through
  the two words it is linked through when it waits in an endpoint's queue: it is never
  in both, and `enqueue` refuses a thread that is in a ready queue as corrupt. The
  core of a SchedContext is six bits beside its thread.
- *One place makes a thread ready.* `requeue(thread)` reads what the thread is now
  (can it run, does a core run it, which core is its time on) and puts it in, takes
  it out or moves it. It is called wherever one of those changes: bind and unbind,
  `Configure`, `Resume`, `Suspend`, a fault, every end of a wait (answer, message,
  signal, cancel), the thread's deletion, and a core that stops running it. Nothing
  else touches a queue.
- *Settling.* Every entry of a core into the kernel ends in `settle`: a core that runs
  nothing, waits for no record and has not set its idle word looks at its queue
  (`take`: at most `MOST_STOOD_DOWN` threads stood down, then the head run, or the
  registers saved and the idle word set); the thread the core then runs is given the
  answer it waited for; and every core that gained a ready thread or registers it
  waited for, and has its idle word set, is told by the interrupt that also asks for
  answers (`Hardware::wake`). `serve` on a core whose word is set clears it and
  settles: the interrupt ends the halt whatever it was sent for.
- *The answer of a call that waited* is written when the thread is on a core again,
  by the hardware layer (`Hardware::deliver`): into the machine's registers if the
  thread's are there, else where the thread keeps them. A call that is answered at
  once and a call that waited are answered in the same two registers. This was a gap
  in the note: a `Wait` that found bits used to keep its answer for a later,
  unrelated dispatch; model and kernel now both deliver at the end of the step.
- *The calls.* `Yield` answers, then the thread goes to the tail and the head runs
  (which is the same thread if nothing else is ready). `Signal` and `Wait` are traps
  with the slot in the capability register; `Wait` answers with the bits in that
  register. Timeouts are not built. `SchedControl.Configure` takes the core as its
  third word; a core there is none of is `BadArgument`.
- *The image.* A core with nothing to run does, under one hold of the lock: answer
  what it is asked, then leave for the thread it runs, or look again (after a bounded
  look), or, with its idle word set by that same look, let the lock go and halt with
  the pair of instructions that takes an interrupt only once halted. A started core's
  first act after `start_core` is that look, so that its word is set before anybody
  could want to wake it. The boot core's first look finds the first cell's thread.
  A test image's note for another core (H4-7) is gone: its trap now only gives a
  new thread its first registers and resumes it (`test_image::START`), since no call
  writes a thread's registers yet; where the thread runs is `Configure`'s to say.
- *Two worlds, chosen when the kernel is built* (the review's answer to "queues beside
  free `Dispatch`"). `Kernel::dispatch`, which puts a thread of the caller's choosing
  on a core, is compiled only for tests and with the feature `free-dispatch`, which
  only the comparison with the model turns on; a world there runs in one mode or the
  other from its first step. The image is built without it and asserts so
  (`columen_core::FREE_DISPATCH`), and the image is no member of the workspace, so no
  other crate's features reach it.
- *C-S1-4, as the ABI now says it.* `Thread.Resume` and `AddressSpace.MapTable`: a
  thread that was ready with no address space, or one with no top table, was stopped
  when its turn came, as `Suspend` stops one, and stays stopped when the space or the
  table comes back. Its owner must `Resume` it.
- *Nothing moves a thread to another core, and no clock takes a core from a thread.*
  The image said so at boot. A thread that never calls kept its core. (No longer:
  §4f, a budget's end takes the core.)
- *What was planted* (19 faults, each found; by the three-core walk unless said):
  `Suspend` without taking out; `Configure` without the move; a look without the
  bound; no wake; the answer kept; an idle core keeping registers; a deleted thread
  left queued; a stopped thread not put back. By walks and the two hand cases: the
  core that lets registers go tells nobody; a signal's, a message's, a cancel's wake
  not queued; `Resume` and bind not queued; `Yield` not put back; a head run with its
  registers elsewhere; `serve` leaving the idle word; the idle word never set; any
  core's queue taken from.
- *Trusted, and not yet shown:* the halt pair and the interrupt that wakes are the
  processor's; the software machine in the cloud is no evidence for them, the run
  under KVM is (hardware layer spec, §10).

## 4e. Time: the deadlines of waits (kernel spec §8.1; built for `Wait`)

`core/src/clock.rs` and `core/src/tree.rs`. The kernel is told the count of the time
counter at each entry (`advance`; a count below the last one told changes nothing, since
two cores may read theirs and then take the lock the other way round) and keeps how
many waits ever had a deadline, which orders deadlines that are alike.

**Words.** A thread has six more (70 to 75, before the saved registers): its deadline
and the number of its wait; one word with whether it is in a tree, which core's, how
high the tree below it is, and the core its time was on when it last lost its
SchedContext; and the threads to its left, to its right and above it. A core's block
has three more (16 to 18; the record's entries begin at 19): the root of its tree, the
thread whose deadline is the earliest, and what its timer is set for (one more than
the count, nought for a timer that will not fire).

**The tree** is an AVL tree through those words, ordered by deadline and then by the
number of the wait (review findings C-T-1 and C-T-4). `tree.rs` knows nothing of
threads: it sees nodes through a trait (`Links`), which the kernel implements over
thread words, every link verified as it is followed, and the tests over a table.
Putting a node in goes once down and once back up to the root; taking any node out
goes down to the node after it and back up; the height of a tree of n nodes is under
1.45 log2(n + 2), under 60 for every thread 52 bits of address could hold. Every
operation counts its steps and stops the kernel at 128 (`MOST_STEPS`), so links that
are no tree (a circle) are a fault and not a hang. Tests: 60,000 random insertions and
removals among 4,096 nodes with many deadlines alike, checked against the links alone
(order, heights, balance, the node above each) and against the bound for the number of
nodes there are; nodes that come in order; a key that is there already and broken
links.

**Where a wait ends.** `leave` is the one place a thread stops waiting, whatever ended
the wait, and takes the thread out of its tree there. `requeue`, which every change of
what a thread's readiness is read from already calls, moves a deadline to the tree of
the core the thread's time is on now (review finding C-T-3: binding time that is on
another core to a waiting thread, and `Configure` naming another core). A thread that
loses its SchedContext keeps its deadline on the core that was on.

**The timer.** `Hardware::timer(core, count)` sets a core's timer, `expire(core)` is
its interrupt: the waits whose deadline the time has reached end with `TimedOut`, the
earliest first, two at most (`MOST_EXPIRED`), and the core, if it had set its idle
word, looks at its queue. The end of every entry (`settle`) sets the timer of the core
that leaves the kernel for its earliest deadline, if that is not what it is set for
already, and tells every other core whose earliest deadline is earlier than its timer
is set for (`Hardware::retime`, which comes back as `retimed`). The hardware layer's
two functions do nothing yet: no trap passes a deadline, so no image has one.

**Compared with the model** (`time_and_threads_on_queues_go_alike_in_both`): a random
walk of waits with deadlines at three notifications, signals, time passing, timers
firing, cores hearing, halts, and the calls that stop a thread or move, take and give
its time, beside the joined model. After every step each thread's deadline and the
core it is on, each core's earliest deadline, what its timer is set for as the kernel
keeps it and as the hardware was told, and who has been told are the model's. 4
million steps agree; at the usual 400,000 it sees 239 looks that end a wait, 43 that
end as many as one look may, 3 timers that fire for nothing, 122 that end a halt and
11 cores told. Two cases by hand beside it: three waits with one deadline on one core
(the timer that fired is set again for the same count,
`a_timer_that_fired_is_set_again_for_what_is_left`) and
`a_core_that_waits_in_a_call_sets_its_timer_when_it_leaves`. Planted faults: 24 (6 in
the tree, 18 in the clock and where it is called, among them "bind without the
telling" of C-T-3), 24 found; three of them only once the walk had a third
notification and the two hand cases existed.

**What the comparison found.**

- *A core that waits in a call does not set its timer until it leaves.* The model set
  it at every step of the core, the kernel at every entry, and the two disagreed about
  a core that looks again while the others have yet to answer. Both now say: a core
  that stays in the kernel sets its timer when it leaves, and the rule "a deadline has
  a timer set for it" does not hold a waiting core to it (it takes no interrupt there).
- *Suspending a waiting thread woke its idle core for nothing* (older than the clock;
  the walk with time reached it). `Suspend` ended the wait and then stopped the thread:
  for the length of the call the thread was ready and in its core's queue, and a core
  that had set its idle word was sent an interrupt for a thread that had left the queue
  again. Harmless but not what the model says; `Suspend` stops the thread first. Test:
  the end of `threads_go_between_their_queue_and_what_they_wait_in`.

**The review of the code (2026-12-23, of 3e88c39; nothing High; C-T-3 and C-T-4
closed).** Taken:

- *The tree's bound.* A step is counted for each node gone down through (fewer than
  the height) and each gone back up through (the height at most), so an operation
  takes under twice `MOST_HEIGHT` and `MOST_STEPS` leaves eight to spare; the
  arithmetic is at the constant. A tree of the full height cannot be built in a test
  (it has more nodes than a machine has pages); the tests bound the steps by the
  height the tree has. The wait number is a 64-bit count whose overflow is a fault.
- *How late a deadline is on a core that waits in a call (C-T-6).* By the round trip
  of that call's records and no more: every other core answers at its next interrupt
  for records, the waiting core's call then ends, and it sets its timer as it leaves,
  which fires at once for a deadline that has passed. The hardware layer's step
  measures it under KVM: a deadline that falls while its core waits in an `Attach`.
- *Other calls with `Suspend`'s order.* Read through: a wait ends by the kernel's hand
  in `SetSpace`, `SetRoot`, the loss of a thread's own slot, an endpoint's or
  notification's deletion, and the thread's own. In the first four the thread can run
  afterwards and its core is rightly told; a thread that is deleted is dying before
  its wait ends and joins no queue. `Suspend` was the only one.
- *Time in the walk of every call.* A new test,
  `every_call_among_three_cores_meets_deadlines_alike_in_both`: the walk of all calls among three cores with queues, with the
  clock's steps at about one in eight, so removals, records and answers meet waits
  with deadlines. The older walks keep their own worlds and random streams.

## 4f. Budgets (kernel spec §8.2; built in `columen-core` and in the hardware layer)

As built 2026-12-23, not reviewed. `core/src/clock.rs` beside the deadlines.

**The words.** A SchedContext's body, which was empty, has nine words
(`layout::sched`): budget, period, what is left, the count at which the running
period ends, the number that orders it on a timer, a word of flags (has a budget;
a period runs; is on a timer, which core's, the height of the tree below it), and
three links. The last six are laid out as a thread's deadline words are, so the
tree of §4e holds both kinds of node through one pair of functions
(`node_load`, `node_store`): a context out of time is in its core's tree by the
count at which its period ends, among the waits. Each core's block has five more
words that stay: the context the core read when it took the thread it runs (header
and birth stamp), the budget and period it read, and the count from which what
the thread runs has yet to be charged. A thread has one more word, the number of
the kernel entry in which it last joined a queue.

**The calls.** `Kernel::configure_budget(control, sched, budget, period, core)`
as in the model: `BadArgument` for a budget above its period, a period above
`MOST_PERIOD` (2^62) or a core there is not; the same words again change nothing.
`configure_sched` and `configure_sched_on` leave a context with time without an
end, or none, and no budget (`unslice`). The hardware layer's `Configure` still
calls the latter: the ABI changes with the hardware step.

**The time a core took a thread with.** A core's block names, beside the thread it
runs, the SchedContext that thread was bound to at the take (`RUN_SCHED`, words 35
and 36; header and birth stamp, with a budget or without). `still_runs` is false
where the thread is bound to another by now, so every place that asks it (entry and
exit of a call, `stop_others`, `own_stops` at a timer's entry) sends the thread
through `stand_down` and a take on the core the new time is on (C-B-9). The same
SchedContext put on another core by its owner is no stop (C-S1-2). Before this only
contexts with a budget were compared (`Counted`), and a thread that changed between
two contexts without one ran on where it was. With queues the follow at the exit of
`run_unsettled` (C-L-14) now finds nothing to move: a thread that was lent time in
its own call has left the core; it still acts where a test hands a core its thread.

**Where a core counts.** `Kernel::count`, the first thing in `settle`: once for
everything a core does under the lock, as it leaves. A core that waits in a call
counts when the call is over. What is charged is the context in the core's block,
whatever the thread is bound to by then (C-B-2), and the words are cleared once the
core has counted after it stopped running the thread. A core that stops running
its thread while it has a record of its own open (it answers another core's record
while it waits, or its own call leaves its thread waiting or stopped) does not
wait for the call's end: `stand_down` (module `cores/stand.rs`, which alone can
clear the block's thread: `set_run` takes a thread), the one place where a core's
block comes to name no thread, counts there (`count_out`) and clears the words, so that the end of
the call charges nothing (C-B-6, C-B-7). A count that finds the context out of time already
leaves it where it is on the timer: a core that was asked to stop a thread ran it
until it answered, and another core may have run the context out for another thread
by then. A core counts before it takes, so a take finds no counts left out, and
says `Corrupt` if it does. `take` reads the context,
starts a period if none runs (`begins`) and sets the count. `set_timers` asks
`Kernel::wants`: the earliest of the tree's and the end of the running thread's
budget.

**Other words (C-T-5).** `still_runs` compares what the thread is bound to now
(context, budget, period, core) with the words in the core's block; `stop_others`
names the thread in the caller's record as for any thread that can no longer run
where it runs.

**What the comparison with the model found** (walk
`budgets_and_threads_on_queues_go_alike_in_both`: 300 steps a world of
`Configure` with small budgets on any core, `Yield`, time, timers, deletions of
contexts out of time, and the calls of the walk with time; 6 million steps run by
hand, 1,250 worlds, 937 budgets filled by a timer, 1,814 contexts out of time, 607
calls that waited for a core to hear other words):

1. *Kernel:* a thread whose budget ended as its core counted stayed in the queue it
   had joined when the core stopped running it. It leaves (`out_of_time`), and
   counts as never having joined, so that its core is not woken for it.
2. *Model:* a core that waits in a call was charged at each step of the wait, and
   could lose the thread whose call it was in the middle. It counts when it
   leaves, like its timer (C-T-6). With that the model keeps, as the kernel does,
   what a core is counting apart from what it runs (`Joined::counting`).
3. *Model:* a core set its timer when its thread touched memory, which is no entry
   into the kernel. Only an entry sets it.
4. *Model, a rule:* "a thread with a revoke in progress can run" did not hold for a
   thread out of time. First answered by weakening the rule; the review made it
   whole again (C-B-3): a thread whose context runs out of time gives its revoke
   up, in `charge` before `out_of_time`, as `Suspend` does. A period can be 2^62
   counts, and nothing stays marked for it. `runs_in_time` stays for one use:
   judging whether a core that runs a thread has been told to stop (point 5).
5. *Both:* two cores can come to count on one context (it was unbound from a thread
   that still ran and bound to another). When one runs it out the other's thread
   is not stopped by a record: an empty budget is no stop. That core's timer stands
   at the end of the budget as it last knew it, or it is told to set it again
   because the end is earlier now, and it finds the budget empty when it counts.
   The model's rule for it: a core that runs a thread on an empty budget has been
   told, or its timer's count has come, or it waits (`StaleBudget` otherwise).

**Planted faults in the kernel code:** 22, of which 21 are found by the walk. Not
found: clearing a core's "something new" bit when one of two threads that joined
its queue in one entry leaves because its budget ended; the walk has no step in
which two threads join one queue and one of them is out of time at the end.

**The hardware layer** has them since 2026-12-24 (hal spec §10y): `Configure`
with a budget and a period in the ABI, the counts the kernel spends on an
interrupt left out of the charge (`Kernel::uncount` and the core block's
`UNCOUNTED` word, a step of the model since review finding C-B-4; the count at
entry and at exit is that layer's), a boot test with a thread that never
yields, and the two conditions for time without an end: the ABI says such a
context is never preempted and keeps its core (`ENDLESS`), and each core counts
them (`ENDLESS` in the core's block, `Kernel::endless_on`, kept where a context
is configured and where it goes, compared with the model's count after every
step of every walk).

## 4g. The page the kernel publishes (C-T-10, 2026-12-24)

One frame is the kernel's own: the rate page (kernel spec §8.1). `Boot::published`
names 64 bytes for its header and a page; `Kernel::boot` zeroes the page, makes a
frame header with no parent, marks it (`Header::publish`: a bit beside the count of
executable mappings, set once and part of the header's self-check, as a seal is),
and puts one capability with the rights to read and to revoke at
`Boot::published_index`, the slot before the IrqControl's. `map` refuses it for any
access but reading and for a DMA domain, `seal`, `set_trap_page` and `endorse` refuse
it, each with `WrongKind` and before the rights are looked at: one check for each
path, none left to follow from another (review of 1af4715). The count of executable
mappings beside the mark cannot reach it (a constant assertion).

**The rule for what comes later.** Wherever a caller names a frame for the kernel to
write into, the published kind is refused with `WrongKind`. Today there is one such
place, `write_frame` (the first cell's builder), and it refuses; messages go through
registers, so there is no buffer frame and no fault frame. A message buffer, a fault
frame or any other kernel-written target that is added must refuse the kind and
test that it does. Nothing else in the kernel
knows the kind: a copy, a revoke and a delete go as for any frame, and the last
delete wipes the header, after which `Kernel::published` finds nothing and forgets
where it was. `Kernel::publish(words)` writes the page from its second word on under
the version in the first (odd while written, then two more than before); it is not a
call and takes no capability. The model's `State::with_published` and `publish` are
the same object and step; the lockstep world `boot_published` walks both.

## 4h. Message words and deadlines at an endpoint (2026-12-24)

Kernel spec §6.1.2 "As built by the traps". In `core/src/wait.rs`.

- **Deadlines.** `call_until` and `recv_until` take a count like `wait_until`
  (§4e): nought only asks (a call with nought is `BadArgument`, since a call
  always waits for its answer), a count that has passed is `TimedOut` with
  nothing changed, all ones is no deadline. The thread is put on its core's
  tree at every place it begins to wait and taken off in `leave`. Where a
  receiver meets a queued caller, the caller changes its place (queue to Reply
  object) and keeps its deadline: `leave_place` ends the wait's place and not
  its timer. The model has the same (`State::call_until`, `recv_until`), and
  the lockstep walk `calls_and_receives_with_deadlines_go_alike_in_both`
  compares them.
- **Words.** A `Message` is a header word and six words
  (`MESSAGE_WORDS`, the ABI's `REGISTER_WORDS`). `call_until`, `send_now` and
  `reply` take it as an argument (review finding C-IPC-1: nothing of a message
  is kept in the kernel between two calls); a header with bit 63 set is
  refused. A thread object has seven words for one message
  (`MESSAGE_INFO` with bit 63 for "there", `MESSAGE`). A queued caller's message
  is in its own object; the meeting copies it to the receiver's; a reply writes
  it to the caller's only when the answer is no error. `settle` hands it to the
  hardware layer with the answer and clears it, so a later answer without a
  message leaves the registers alone.
- The model has no words. The lockstep harness keeps them itself (review
  finding C-IPC-2): every message of the waiting worlds says who sent it and
  which message it is, the harness works out from who met whom in the model
  what each thread carries, and after every step each thread object is read
  and must carry exactly that (`World::carry`). The run fails if no receiver
  was seen with a caller's words, no caller with an answer's, no queued caller
  with its own, or no thread whose words went with its wait. Seven planted
  faults, six found; the seventh removed a line that did nothing (the caller's
  words were cleared twice at a meeting), and the line is gone.
  In the worlds with cores nothing is read after a step, because a thread's
  words go to its registers when its core takes it: there the hardware stand-in
  notes what every `deliver` was given and the harness compares it with what is
  due to that thread, an error with no words.

## 4i. The message buffer (kernel spec §6.1.3; built 2026-12-24)

- **A fourth slot.** A thread object has four slots (`thread::SLOTS`,
  `thread::BUFFER` the last then; six since 2026-12-27); every word of the thread after them moved up by
  16. `Kernel::set_buffer` puts a child copy of the frame capability there
  with read and write and without the owner's right, after ending the thread's
  wait. The frame must be an ordinary 4 KiB frame: no device frame, not the
  page the kernel publishes, not sealed, no executable mapping (`Busy` while
  one is still being removed on some core).
- **Counted as a writer.** While the slot holds it the frame's count of
  writable mappings is one higher, so `Seal` answers `MappingConflict` and a
  mapping to execute is refused. Emptying the slot (delete, revoke, the
  thread's destruction, a new buffer) takes the count down in `bereave`. That
  slot's loss ends no wait and no revoke of the thread's (`set_own`).
- **Whose slot it is.** The slot's word 9 names the thread and has a bit of
  its own, `slot::HELD_BUFFER` (bit 54, which no record of a mapping uses).
  `handle::holder` reads a frame slot's word as a thread's link only with
  that bit; without it the word is a mapping's and the slot is nobody's own,
  whatever the word holds (review finding C-IPC-3: the first build inferred
  the kind from "no access recorded", and any such word that named no thread
  would have stopped the kernel on a delete).
- **Reading it.** `Kernel::buffer_word(thread, word)` reads one word of the
  thread's buffer through the frame's place in memory, `None` with no buffer.
  The kernel keeps the frame's address nowhere; it is found through the slot
  at each use, under the lock.
- **The words of a message.** `sendable` splits a message into the six words
  the thread object carries and the count beyond them, from the header alone.
  `sends_words` judges the sender, `takes_words` the receiver, both in the
  pass that can still refuse; `copy_words(from, to, beyond)` is in the pass
  that cannot, one read and one store a word, nothing when both are one frame.
  `call_until`, `send_now` and `reply` are told who sends; `recv_until`
  judges and copies for a caller it finds queued.
- **How it is checked.** The model has the buffer and whether a message is
  long, no words. The lockstep harness writes a pattern that names sender and
  message into the sender's buffer before each long message, keeps its own
  copy of every buffer, and after every step compares each buffer frame word
  for word with what should be there (`compare_buffers`): the words that went,
  and nothing else written. Walks with and without cores must each see a long
  message copied at a direct meeting, one taken from a queue, a long answer,
  and a pair that shares one frame. A refused call must leave every word of
  the kernel's memory as it was, buffers included. 16 planted faults, 16
  found, among them the count read again from the sender's buffer at the
  meeting and the words copied the wrong way.

## 4j. Faults as messages (kernel spec §4.3a; built 2026-12-24)

- **A slot and a word of the thread** (C-F-5, 2026-12-27; a slot address before).
  `thread::FAULT` is the thread's fifth slot, a child copy of the endpoint
  capability its owner named, with the write right only and the badge kept.
  `thread::FAULTS` has the count in its low 32 bits and a bit for "the wait
  this thread is in is a fault's". `Kernel::set_fault_endpoint` empties the
  slot and fills it; `fault_cap`, `faults_of` and `fault_wait` read them.
- **Emptying the slot can take steps.** The copy may be the last capability to
  an endpoint with waiters. `slot_stays` and `thread_stays` say which slots of a
  thread its detaching leaves to the bounded part of the destruction (the root
  CNode's and this one), as for a root CNode; `set_fault_endpoint` answers
  `Preempted` and begins again from what is left.
- **A fault's wait names no slot of the caller's CNode.** `call_as` takes the
  thread's own slot, so a thread without a root CNode is heard; the names kept
  for the wait have no root (nought for the object and its stamp). `bereave`
  ends the report if it is in the queue when the slot is emptied, and leaves
  one that a Reply object holds.
- **`Kernel::faulted(thread, budget, message)`.** For a thread a core runs.
  It counts, writes the count into the message's fifth word, and makes a call
  for the thread through `call_as`, the body `call_until` shares, with no
  deadline, nothing given and nothing accepted. A refusal of that call (an
  empty slot, memory under a revoke) stops the thread: its revoke is given up, it is no longer started,
  it has no answer and no message. `Preempted` leaves it as it was, the count
  too.
- **No answer on any end.** `cancel_wait`, the meeting in `recv_until` that
  sends a caller away, and `reply` leave the thread's answer empty when the
  mark is set, and `reply` then copies no word and moves no capability (the
  server is told `WithoutCapabilities` if it sent any). `leave_place` clears
  the mark; the meeting sets it again on the wait at the Reply object.
- **How it is checked.** The model has the same step (`State::faulted`) and
  the mark on its two waits; its invariant says a fault's wait gives and
  takes nothing, is not long and has no deadline. The lockstep harness
  compares slot, count and mark of every thread after every step, and
  that a thread which waits in nothing and is owed nothing carries no
  message. The walk `faults_among_three_cores_are_reported_or_stop_the_thread_alike_in_both`
  mixes faults, resumes, changes of the endpoint and a revoke of all memory a
  step at a time into the walk of calls and receives. 17 planted faults
  found, after two lines that no test could tell from their absence were
  removed (a second refusal of capabilities in `reply`, a second clearing of
  the address on detach). The walk revokes the capability the endpoint was set
  from and must see threads that lost it by that.
- **Registers** (kernel spec §4.3b): `read_registers` and `write_registers`
  take a thread that is not started or is in a fault's wait; the write drops
  the answer and the message of a thread that is not started (S-1f).
  `buffer_store` writes one word of a thread's buffer for an answer longer
  than the registers. In the model and the lockstep walk since 2026-12-25.
- **Registers on another core** (kernel spec §4.3b, 2026-12-25):
  `bring_home` no longer answers `Busy` alone. It sets the core block's new
  word `ASKED` (34; the entries start at 35) on the core that has the
  registers and interrupts it, once; `serve_saying` clears the word and, if
  the core runs no thread and has no record of its own open (C-R-3), unloads
  the registers into their thread, then settles: the settle is what has a
  core that stood down as many threads as one look may take its next thread
  (C-R-4). `stop_for` (a core answering a record that names the thread
  whose registers it has) unloads them unless the core has a record of its
  own open and `thread_named` still finds the thread (C-R-5). `Kernel::asked` is for checkers. A write also clears the thread's
  `UNTOLD` field (C-IPC-6).

## 4k. A receiver bound to a notification (2026-12-25)

Kernel spec §6.3a. In the model (`wait.rs`, `notify.rs`, `threads.rs`) and here,
compared in lockstep.

- **Words.** A thread has a sixth slot, `thread::BOUND`: a child copy, with the read
  right, of the notification capability it was bound with (until 2026-12-27 it kept
  an address from its root CNode). `set_own` puts it there and ends no wait;
  `bereave` ends with `PeerGone` a receive that listens when the slot is emptied
  under it. While it waits to receive it also keeps the header of the notification
  it listens to (`LISTENS`), which names the thread as its waiter.
  `Header::waiter` and `Header::listens` each read both ends. The saved registers
  moved from byte 1024 to byte 2048 of the body to make room, so there is room for 256
  words of them.
- **One place to let go.** `stop_listening` frees the notification's place and
  the thread's word. `leave_place` calls it for a receiver, so every end of a
  receive goes through it; `bind_notification` calls it and leaves the receive
  standing.
- **A signal** takes whichever wait the waiter is in out by `leave`, and for a
  receiver writes the message `Message::NOTIFIED` (the kernel's mark, no word)
  beside the answer, which the way out of the kernel puts in the header
  register as it does a message's header.
- **A receive** looks at that notification after its own checks and before it looks
  at the queue (`listens_to`): the bits, if any, are the answer (`hears_bits`),
  unless the thread's last receive was answered so (`HEARD`, a flag in the word
  of its fault count; `Kernel::heard_last`): then the callers are looked at
  first and the bits answer only if none is met (C-N-3). `AlreadyBound`
  for a place another thread holds rightly. Before it waits it sends away a
  holder that can no longer be served, as `Wait` does.
- **The waiter is judged** (`waiter_fit`) by the capability named for a `Wait`; a
  receiver listens no longer than it has its own.
- **Compared:** after every step each thread's own slot and what it
  listens to, each notification's waiter from both ends, and what a thread
  woken that way is to find in its registers (the harness tells the mock
  hardware to expect the mark and no word). The walk
  `receivers_bound_to_a_notification_among_three_cores_go_alike_in_both` binds,
  unbinds, binds to what is no notification, sets roots again, deletes the
  notification and makes it again, among calls, receives, signals and waits
  with deadlines; it must see a receive ended by a signal, one answered at
  once, one met by a caller, one unbound while it waited, one let go as the
  notification went, one timed out. 21 of 21 planted faults found (10 in the
  model by its test, 10 here by the walk, one in the entry by the host test).

## 4l. Lending a SchedContext over a call (2026-12-25; step 1)

Kernel spec §6.2a. In the model (`lend.rs`, hooks in `wait.rs`, `threads.rs`,
`ready.rs`, `joined.rs`) and here (`lend.rs`, hooks in `wait.rs`,
`threads.rs`, `ready.rs`, `clock.rs`, `cores.rs`), compared in lockstep.

- **Words.** SchedContext: `LENT` (the top Reply object) and `DEPTH` (its low eight bits;
  the rest is `FORGIVEN`, the counts run past its budgets that nobody owes, C-B-14). Reply
  object: `LENT` (the SchedContext) and `OUTER` (the Reply object below). All
  are cleared by the step that ends the lending, so none outlives the object
  it names; the model keeps birth stamps beside the names and its invariants
  check the chain (its length is the depth; each Reply object in it names the
  SchedContext and holds a caller that waits for the answer; no Reply object
  outside it names the SchedContext).
- **`lend_fit`, `lend`.** The depth is checked with the other checks of the
  caller's side at both places a meeting is made. `lend` runs after the Reply
  object holds the caller and before the receiver is made ready, so the
  receiver is queued on the core of the time it now has.
- **`unlend`.** Called wherever a Reply object lets its caller go: one place
  in the kernel (`leave_place`, the arm of a thread that waits for an answer),
  two in the model (`end_wait`, `reply_from`). It walks from the top of the
  stack down to this Reply object (at most eight), takes the SchedContext from
  its holder (off the ready queue, its deadline left on that core) and binds
  it to the caller if that is a live thread with none.
- **`recall`.** `detach_thread` of a lent SchedContext first cancels the call
  of the bottom Reply object's caller (found by walking `OUTER`, at most
  eight).
- **`may_receive`.** A receive is allowed for a thread that lacks only a
  SchedContext.
- **The lender's deadline.** `lend` leaves the lender's deadline on the core of
  the SchedContext; `lenders_follow`, called where a core takes a thread to
  run (`take`, and the tests' `dispatch`; `run_thread` in the joined model)
  and at the exit of `run_unsettled` for a calling thread that still runs
  (the joined model's `follow_here`; C-L-14), moves the lenders' deadlines to
  that core. Not at `configure_sched_on`: a
  thread whose time is moved runs on where it is (C-S1-2), and a timer on the
  new core that ended a lender's call would take the time from a thread
  another core runs, with no record (C-L-5; the joined model's `RunsStopped`
  found it once the walk mixed in the other calls of a core). `expire` on a core calls
  `own_stops` before it settles what the core runs: the timer's entry may have
  taken the time from the thread this very core runs. The joined model's
  `Expire` step does the same, and its invariant `RunsStopped` is what found
  the need.
- **Longest hold.** Each of the three walks is bounded by `MAX_LEND_DEPTH`.
- **Not built here.** The reserve is §4m; `ReplyRecv` as one step of the joined model (the traps do it; the walk
  replies and receives in two steps).
- **The walk** (`passive_servers_among_three_cores_go_alike_in_both`) must
  see: time lent, lent two deep, lent and bound to nobody (the holder
  deleted), lent time moved to another core, time lent to a thread whose
  registers another core still had, and translations forgotten (it maps and
  unmaps in the servers' address space among the rest).
- **Registers and a change of core.** One word per core names the thread
  whose registers it has, and the hardware layer saves and loads the general
  and the extended registers together under it; `take` does not run a thread
  whose registers another core has (C-S1-2). With lending that gate decides
  only in the corner its own directed test builds: an idle core has saved,
  and every other way is a record the old core answers first.

## 4m. The reserve (2026-12-25; step 2 of passive servers)

Kernel spec §6.2b. `columen/core/src/lend.rs`, with one line each in
`ready.rs`, `wait.rs` and `threads.rs`.

- **Words.** `thread::RESERVE` names the thread's reserve and
  `sched::RESERVE` the thread a SchedContext is the reserve of; both ends are
  written together (`set_reserve`, `clear_reserve`, and the destruction of
  either object in `detach_thread`). `Kernel::reserve_of` reads either end
  for checkers.
- **The rule in one place.** `requeue` begins with `reserve_fits`: a live
  thread with a reserve, no SchedContext and no wait is bound to the reserve.
  Every loss of time and every end of a wait already comes to `requeue`, so
  no caller knows about reserves. The model does the same from `woke`,
  `unlend`, `detach_thread` and `set_reserve`, and its invariant says it: a
  live thread with a reserve has a SchedContext or a wait; a thread that
  waits to receive does not hold its reserve; a reserve is never lent and is
  bound to its own thread or to nobody.
- **Off.** `reserve_rests` after `give_up` where a receive comes to wait, and
  in `lend` before a caller's time is bound. The thread's deadline stays on
  the reserve's core (`timer_stays`), as at any unbinding.
- **Receiving with nothing left.** `may_receive` asks for no time from a thread
  that is on its reserve (C-L-15): it may be used up when the answer in the same
  call gives lent time back.
- **Lending decided.** `lend_fit` and `lend` treat a receiver on its reserve
  as one without time (so the depth limit applies to it), and a caller on its
  reserve as one with nothing to lend: `NotConfigured` if the receiver has no
  time at all, a meeting without lending otherwise.
- **A SchedContext taken from a thread** in `detach_thread` ends with
  `out_of_time`, not `requeue`: lent time that is called back comes to its
  lender and can be taken from it in the same entry, and a queue joined and
  left in one entry must not count as gained, or an idle core is woken for
  nothing. The walk found this (the two sides disagreed on which core was
  told), and finds it again when the line is put back, at four times the
  length the walks had: the walks that lend time are that long now. The same
  holds if the lender goes on on its reserve, in another core's queue.
- **Longest hold.** Nothing here walks: each step is a fixed number of word
  writes. The step that takes a thread to run moves the deadlines of at most
  `MAX_LEND_DEPTH` (8) lenders to the core, a removal and an insertion in a
  timer tree each; that is counted in the bound of `take`.
- **The walks.** `reserves_among_three_cores_go_alike_in_both` must see a
  thread on its reserve and, of the calls such a thread makes, a receive that
  came to wait, one that met a lending caller, one where that caller's time
  was on another core, and a call refused. The passive walk now also counts
  a holder of moved time that is only queued on its new core while its
  lender's deadline is still on the old one (the state finding C-L-5 was
  about). `a_reserve_is_set_used_and_taken_alike_in_both` goes step by step.
- **Not built.** The timeout message or a signal a server can poll (finding
  C-L-4); `ReplyRecv` as one step of the joined model.

## 4n. What a Reply object says of its caller (2026-12-25)

Kernel spec §6.2c. Two words of the Reply object, `reply::MET` and
`reply::ANSWERED`: one more meeting where the object comes to hold a caller
(`held_for_answer`, the one place), one more answer where `reply` lets the
caller go. `Kernel::reply_meeting` answers the count of meetings if the
thread the object holds waits for an answer, else 0; `Kernel::reply_lost`
answers meetings less answers, less one if a caller is held now. Both read
through a capability with the read right and write nothing. A new Reply
object is zeroed memory, so it counts from the start. The lockstep runs
compare both words of every Reply object with the model's after every step.

## 4o. The hint that says "ask now" (2026-12-26; kernel spec §6.2d)

- **Layout.** Reply words `TAKER` (5) and `TAKER_BORN` (6): the thread that took
  the caller the object holds, by header address and birth stamp, set in
  `held_for_answer` at both meeting sites and cleared when the caller is let go.
  It is a link that may dangle (the thread can be destroyed while the caller
  waits), so it is only ever looked up by its stamp (`Header::lookup`).
  `columen_abi::buffer::HINT` is word 252 of a message buffer.
- **Where the hint is written.** `leave_place`, the `Answering` arm, which every
  end of a caller's wait comes through: if the Reply object still names a taker
  the caller leaves unanswered, and `hint` adds one to the word. The answer's
  path (`reply`) clears the name before it calls `leave`, so an answered
  caller counts nothing.
- **`hint`.** Looks the thread up by address and birth, checks that it is a
  thread, finds the buffer through the thread's own slot (`thread_buffer`) at
  that moment, and stores the word plus one, wrapping. No frame is remembered
  from the meeting (C-IPC-7). A fixed number of steps, under the lock.
- **Model.** `Obj::taker` on a Reply object, `Obj::hinted` on a frame;
  `State::hinted`, `State::taker_of`; the invariant that a Reply object names a
  taker exactly while it holds a caller.
- **Lockstep.** After every step the harness adds to its copy of each followed
  buffer's word what the model counted there (`count_hints`) and compares the
  word (`compare_hints`), also after steps that carry no message; `compare`
  checks the taker of every Reply object.

## 4p. Zeroing a step a call (2026-12-26; kernel spec §3.4a)

- **Layout.** The untyped object's word `WATERMARK` holds two fields:
  `HANDED_OUT` (41 bits, the watermark) and `CLEAN_AHEAD` (23 bits, the bytes
  beyond it that are zero). `Header::clean` is their sum; `Header::set_marks`
  writes both and refuses a clean below the watermark or more than 23 bits
  ahead (`Corrupt`). There is no setter for one alone: the three resets
  (`release` of a last child, a device range's, `let_go`'s) write `(0, 0)`.
- **`make`** (and so `retype`) returns `Progress`. After every refusal, and
  for a kind that is zeroed on memory that is not a device's: if clean is
  below the end of what it would place, it zeroes from clean up to the end or
  one step, writes the marks, and returns `Preempted` if the end is not
  reached. Otherwise it commits as before, without zeroing in the loop, and
  writes the marks `(end, max(end, min(clean, room)))`, `room` being where the
  headers begin once this call's are taken: clean gives way to them. A device
  range's clean is always its watermark. A compile-time assertion ties the
  two fields' widths to `MAX_UNTYPED_BITS` and `MAX_RETYPE_BYTES`.
- **`make_small`** is `make` for a DMA domain or an interrupt handler,
  repeated; one round by a compile-time assertion that twice the object is
  within a step.
- **The step** is `columen_abi::ZERO_STEP`. Under the features `test` and
  `test-memory` the kernel has a field for it and `zero_in_steps_of`, so that
  the lockstep run, whose memory is 16 KiB, can zero in steps of 64 bytes to
  1 KiB. The kernel image is built without them.
- **Lockstep.** `compare` holds the kernel's clean to the model's for every
  untyped object and reads every word from the watermark to clean; `note_made`
  reads every word of a new object's body; clean may fall only to `(0, 0)`.
  Two walks zero in small steps (`random_calls_with_zeroing_in_small_steps…`
  by 64 bytes, a call that only zeroed made again 7 times in 10;
  `three_cores_zeroing_in_small_steps…` by 512 among three cores), and two
  written tests: memory that held data through a reset and through a smaller
  untyped object, and the gap.

## 4q. Levels (2026-12-27; kernel spec §8.3, step 1)

- **Words.** `thread::RANK` (135) holds the level and the most, `sched::RANK` (13) the two
  a SchedContext gives; `sched::WHOLE` (12) the budget its running period began with
  (C-B-10). A core's block has one word with a bit for each level that has a ready thread
  and the two ends of 64 lists; a thread's own links are as before.
- **Which context a thread has them from** is worked out (`rank.rs`, `ranks_by`): its own,
  the one it has lent, its reserve. `ranks` is called wherever that answer can change:
  binding, taking away, setting and clearing a reserve, and `SetPriority` on the context.
- **`settle`** runs at the end of every step a core makes, whatever it was. It puts off the
  core's thread if a higher one it can run waits, takes the first one it can run, and
  puts in `woken` the cores that have gained a thread above the one they run, or whose own
  was lowered. A call that waits for other cores settles as it leaves.
- **The turn** (`Kernel::turn`) is the SchedContext the core ran on as its step began.
  `turn_ended` puts whoever has it at the step's end at the front of its level; a yield
  and a budget's end clear it.
- **Turns owed** (`sched::TURNS_OWED`, 8 bits of `TIMER`; kernel spec §8.3 point 7) are the context's. While it is lent
  each lender keeps its own count, of its own level, in its word `RANK` (`thread::TURNS_OWED`): `lend` puts what the context owes there, and `unlend`
  gives the context the larger of that and what a server that was cut off left. `trade` takes them over to the other of a pair. `emptied` adds one to
  each lender whose level is not the holder's if a thread of that level was in the queue of the context's
  core as the step began (`Kernel::waited`, the levels read in `turn_begins`, since the step may have woken others by then), and makes it one at least.
  `ready_join` puts one that owes at the tail. `take` asks `whose_turn` of the first thread it could run: who comes to the front gives one up, and goes to the
  tail again if it owes more; if all in the queue do, as many as the one that owes the least are taken off each first. A turn given up is taken off
  every lender of the same level further back as well, whose turn it is too (`gives_up_turns`; kernel spec §8.3 point 7 says why). At most `MOST_PASSED`, 8, are passed over in one look.
  A build for tests can ask for fewer (`Kernel::pass_over`, `State::pass_over`): the comparison takes 2 or 1, so that few threads are a long queue there.
  The unit tests of `ready.rs` have exactly 8, 9 and 11 threads that owe at the kernel's own 8.
- `met_below` counts the meetings of a call or a fault with a lower receiver. It is a
  counter only: the model has none.

## 4r. What a budget is overrun by (2026-12-27; kernel spec §8.2 point 3a)

`sched::OWES` (14) is nought unless `LEFT` is. `charge` adds to it what it took more
than was left; `fill` takes it off the budget it puts in (`repaid`), and where that is
more than half of it leaves nothing, begins a period at once and puts the context back
on the timer; `Configure` carries it, and where a budget was filled and no period runs
yet it carries what came off that. A period that begins no longer makes the budget whole
if it was filled already: what a core that still counted on the context took from it in
between stays taken.

**What is charged is what the core took the thread with**, never what the thread has at the
end of the entry. A core counts at the end of an entry (`settle`), and by then a call may
have given the thread other time: a `ReplyRecv` that gives back one caller's and is lent the
next one's, an `Unbind` of its own, a cancelled call that goes on on the reserve, a fault
that lends the faulter's time, another core's `Bind` between two steps. In each `still_runs`
finds, before that count, that the context bound now is not the one of the run (C-B-9,
C-T-5), and `stand_down` clears the run and leaves the count's own word. So a count that is
made while the core still names its thread has the thread's context, and one made after it
has only the recorded one: there is no moment at which the wrong one is there to be charged.
That is why a plant that charges the bound context changes nothing.

## 4s. Who waits at an endpoint (2026-12-27; kernel spec §8.3, step 2)

- **`line.rs`** has the queue: the balanced tree of the timers (`tree.rs`) over words of
  the threads that wait. The key is how far the level lies below 63, then the number the
  thread came with, so the least is served first. The two links down are the words that
  link a ready thread into its core's queue; three words are new: `QUEUE_UP` (136),
  `QUEUE_NUMBER` (137), `QUEUE_HEIGHT` (138). The number is the endpoint's own count of
  who joined (word 18), so two of one level never have the same key. It has 64 bits and
  never wraps.
- **The endpoint names the first** besides the root, so a meeting finds its thread with no
  walk. `first_waiter` believes it only if the thread waits there in the way the endpoint
  says, has nothing to its left, and is the root or to the left of the thread above it.
- **A change of level** (`set_level`, the one place the level's word is written) takes a
  thread that waits out of the tree before the word changes and puts it back after, with
  the number it had. A key never changes inside the tree.
- **In the model** nothing is kept: `first_waiter` looks through all threads for the
  highest level and the earliest stamp. The comparison walks the kernel's tree in order,
  every link up included, and it must be the model's order. One walk of its own keeps up
  to seven threads at one endpoint while their levels change.

## 4t. When a period starts, and what was run (2026-12-27; kernel spec §8.2 point 4, §8.3 points 10 and 11)

- **When.** `thread::READY_AT` (139) is written by `requeue` as a thread joins a queue of
  ready threads that was in none: moving to another core's queue or another level's leaves
  it. `begins`, which a core calls as it takes the thread, starts the period there, or where
  the last one ended if that was later, or now if it would be over. Nothing is done at the
  moment the thread becomes ready but that one store.
- **The end of the last period** stays in `sched::UNTIL` when the budget is filled
  (`PERIOD_RUNS` says that none runs), and `Configure` keeps it. Without it a context filled
  while its thread was ready on other time, its reserve, could start two periods too close.
- **What was run.** `charge` adds to `sched::RAN` (15) before anything else, also for a
  context whose budget was taken while the thread ran. `sched::EMPTIED` (48 bits of word 13)
  counts in `wait_for_period`, which every way of being out of time goes through, and where a
  budget ends with its period. A SchedContext's 16 words are all used now.
- **`consumed`** goes through the cores, 64 at most, for those that count on the context. It also
  says whether the context is the first or the second of a pair (kernel spec §8.4).
- **In the model** the same, with `ready_at` set at the end of a call; every state of the
  walk with budgets is asked that no period starts before the one before it has ended.

## 4u. A second SchedContext (2026-12-28; kernel spec §8.4)

- **Two words, none new.** The link is in `sched::RESERVE` (word 11), the header of the other:
  a reserve is never one of a pair, and the kind of what the word names says which it is
  (`Header::reserve`, `Header::second`; both ends are read). Two flags in `sched::TIMER` say
  which is the first and which rests.
- **The place.** The one that does not rest is bound, lent and on the timer as any SchedContext;
  `trade` (`second.rs`) moves all that to the other: the holder's word, the Reply objects of the
  lend, the depth, the level. No other code asks whether a context is one of two, but where it
  is bound, unbound, configured, made a reserve or deleted.
- **When.** `first_again` at every end of a wait, before `requeue`; `go_on` from `runs_out`, which
  is where a budget ends; and where a held one is given more. A context that rests is on no
  timer: its budget is filled when it is looked at, if its period has ended.
- **No way back into itself.** `runs_out` calls `go_on`, which may have to fill the other: it
  calls `filled`, the books of `fill` without what follows from them, or the calls would make a
  circle. The check of the image's call graph found the circle as first written.
- **The turn of a core** (kernel spec §8.3) is the pair's: a thread put off by a higher one goes
  on with it, whichever of the two it has by then; a budget that ends ends the turn, and the
  thread joins the tail.
- **A core that waits in a call is not told** to set its timer: it sets it as it leaves. The
  model said it was told, at a moment when the kernel did not run; both are without it now.
- **One that joins a queue, changes level and leaves it in one step** was counted as having
  joined twice, so an idle core could be told of a thread that was not there. `set_level` counts
  it once.
- **What a call waited** is two words of the core's block: `WAITS_FROM` (37), one more than the count
  from which on the wait has yet to be counted, 0 for no wait, written as the record is posted and
  cleared as it is retired; and `WAITED` (38), what is counted since `SINCE`. A count in the middle of a
  wait (the core stops its thread there) moves the first on, so nothing is counted twice. `charge`
  adds `WAITED` to the bound on what one overrun is owed (kernel spec §8.2, point 3a). `Corrupt`
  is said for a wait that begins twice or ends without having begun, for a core that takes a
  thread while it waits, and for more waited than the time that is counted with it.

## 4v. Decision C-D9 (agreed with the reviewer, measured and kept 2026-12-30): the short path of a call and its answer

**Why.** A switch between two cells costs 18 µs under KVM; 6 of them are the predictor barrier
and what it leaves cold, and most of the rest is 46 KiB of kernel code met cold (hardware layer
spec, §10zl). Doing the same steps faster no longer helps. The usual call takes almost none of
the turns the general path is built for, so it gets a path that has none of them. This is the
fast path of kernel spec §5.2.

**What it is.** Two functions of the core, one for a `Call` and one for a `ReplyRecv`. Each has
two parts. The first only reads: it answers "not this one" at the first thing that is not the
usual case, and the trap goes on to the general path as if nothing had been asked. The second
only writes, and can fail only as a fault of the kernel. There is no third state: a short path
that has written has made the whole call.

**Where it begins.** After what every trap is asked first: whether the counter stands, whether the
address of the trap is one the program may trap from, whether the thread still runs. It replaces none of that.

**The usual case**, all of it, or it is "not this one":

1. Threads are queued by cores; the core has no record to wait for, its idle word is not set,
   no other core's request is unanswered, and the thread it runs still runs there.
2. The message is in registers: no capability is sent, no word beyond the registers; and the
   call waits: its deadline is "for ever" or later than now. Slots it names for capabilities that
   may come are free.
3. The names are found in the thread's root CNode itself, with the rights the general path asks for.
4. `Call`: a receiver waits alone in the endpoint's line, what it named still names that endpoint
   and its Reply object, and the slots it named are free.
   `ReplyRecv`: the Reply object holds a caller that waits for this answer;
   the line of the endpoint has no caller in it, and no notification of the server's has anything.
5. The thread that goes on has its time on this core (its own, or, for a server without any,
   what the caller lends, also when that was lent to the caller), neither side is on a reserve,
   has a second SchedContext or
   is held at the end of a budget, and the budget of each that is counted has more left than was run.
6. No thread is ready on this core at the level of the one that goes on, or above it. So the general
   path would take that thread next, and no fairness is given up.
7. Neither thread is being stopped or moved. (A revoke of its own that the thread has not finished
   is given up, as every wait gives it up.) The endpoint, the Reply object and the address space the core goes to are live, none is being taken back or
   destroyed, and none is held by a record.
8. The general path would write nothing into a message buffer for this message.

**What it keeps.** Every header, slot and link it uses is proven as the general path proves it,
and memory is reached through `Mem` alone. No rule of the kernel is checked less; there are only
fewer questions, because each answer but one leaves the path. A number out of a register reaches a
table through the same function as on the general path, the one that cuts it (hardware layer spec,
§3, C-SP-1): the first part reads before anything is decided, on every call.

**How it is checked.** The claim is one sentence: *where the short path answers, all of the
kernel's memory, every register it writes and everything it tells the hardware are, word for word,
what the general path would have made of the same state.* That is tested as it is said:

- In the lockstep, every `Call` and `ReplyRecv` of every walk is made twice from copies of the same
  state, with the short path and without it, and the two memories are compared whole. The
  model is compared with the result as before. A walk fails that never took the short path, and
  one that never declined for each of the conditions above.
- In that comparison the clock moves on at each time it is read, so a path that reads it once more or
  at another moment differs; and what the hardware is told is compared in its order.
  Eighteen forms are counted apart (a reserve on another core, a deadline another core keeps, lent time, time lent on, a listener, a reserve, a deadline
  set and one ended, named slots, a revoke given up, budgets, levels), and each must be met.
  One difference is let through: where another core's timer was late before the entry, and
  that core has been asked already, the general path asks it again at every entry and the short
  path does not.
- **Where the walks are blind.** These are reached by directed tests only, so a change to one of them needs its test
  looked at, not a longer walk: for whom the server works and that it answered, read back from the thread after the short
  path (`the_short_path_says_for_whom_and_whether_it_was_answered`), and the three named next.
- What the walks do not come to has tests of its own (`the_short_path_sees_what_changed_since_the_receive`,
  `a_short_answer_takes_the_deadlines_of_the_lenders_along`,
  `a_receiver_whose_registers_are_on_another_core_is_not_gone_on_with`), and at every short call
  the same registers are tried from an address outside the trap page.
- **Other cores** (review finding C-FW-4). The long walks never came to a call after which another core has
  to be told. `the_short_path_goes_alike_with_a_reserve_and_deadlines_on_other_cores` is for that: the pair, the
  server's reserve or its own time, and a third thread that waits, begin on every choice of three cores;
  the caller's time, the reserve and the deadlines move. Each trap is compared as above, so in every core's
  timer, queue and count, and in whom the kernel tells.
  What the short path does to another core is little, and the steps are functions both paths call:
  it says on which core the server's deadline is (`timer_stays`), ends the other's deadline wherever that is kept
  (`timer_end`), brings the lenders' deadlines here (`lenders_follow`) and tells the core that keeps the
  server's next one (`tell_keeper`, by the same question as the general path's look at all cores). It wakes
  nobody elsewhere: it asks that the time and the registers of the thread it goes on with are not on another core.
  Each of the six is taken out of the short path alone, and a test notices: this walk the first,
  the second, the fourth and the question for the time, `a_short_answer_takes_the_deadlines_of_the_lenders_along` the
  lenders', `a_receiver_whose_registers_are_on_another_core_is_not_gone_on_with` the registers.
- The first part is given memory that cannot be written (`&self`), so "not this one" has changed
  nothing by its type. That a store in it does not compile is one of the plants.
- Each condition and each store is taken out in turn (103 plants), and a test must notice. 90 are
  noticed. The depth limit is noticed by the kernel's `lending_ends_at_the_depth_limit_in_the_kernel`, a revoke
  that is not given up by the walk (its form "a revoke given up").
- Of the other 13, ten ask what the other rules of the kernel keep true already: whoever makes a
  trap waits for nothing and has its registers on this core, a line has no thread above its only
  one, what a Reply object holds is a thread that waits by it and has no time if that is lent, a
  reserve rests while its server is on lent time. They stay, and each that fails answers `Odd`: every walk
  that makes calls as traps fails at one `Odd`, so a change elsewhere that ends such a rule is found, and
  the test image counts them ("the kernel's own"). Two more: that threads are queued by cores, which only a
  test's kernel does not do; and the address space of a caller that another core changed, which the
  question for its trap page finds as well. The last was the store that said on which core a lender's
  deadline stays: the deadline is put on this core a few lines later for every lender, so it is gone (2026-12-30).
- That a pair which only calls and answers is stopped at the end of its budget (review finding C-D9-2)
  has a test: `a_pair_that_only_takes_the_short_path_is_stopped_at_the_end_of_its_budget`. The short path sets the
  timer of its own core at every call, for the earliest of the core's deadlines and the end of what
  the next thread has left, and does not begin with a budget that is used up. What it leaves out is only
  the second word to **another** core whose timer was late already.
- The image's boot test runs with the short path; a build without it runs the same tests.
- How often each condition sent a call away is counted, and the test image prints it: that says
  whether the case is drawn too narrowly for real programs.
- This is a test and not a proof. If the Verus proofs reach this code, what is owed is: the short path
  refines the general one.

**What was drawn too narrowly at first.** As agreed, the case had no deadline, no named slot, no time lent
twice and no revoke in progress. In the cells' boot test not one call of 51,200 was such: a
server names slots for what may come, the memory manager leaves revokes for later, a
service's own call lends on what was lent to it. With those four taken in, 46,900 of them (92%) go by the short
path. The counts per condition, which the reviewer asked for, are what showed it.

**What it counts to** (the host's rig, optimised for speed, a client and a server that call and
answer, both ways): 94,800 instructions a round, against 227,400 on the general path; code met, with
the rig's own, 944 cache lines against 1,484. The short path's own functions are 14.8 KB. A call of the kernel's
own never asks for it: its time limit is nought, and that is seen before a name is read.

**When it stays.** It is a second way to do one thing, which is a cost for good. It stays only if
it takes a quarter or more off a switch between two cells under KVM, measured in turn with a build
without it, as C-D8 was, and its code is counted beside it (bytes, and cache lines met), so the reason
is seen and not only the time. Otherwise it is dropped and the measurement kept.

**It stays** (2026-12-30, 828df6a11 under KVM on a Ryzen 9 9900X, 4.4 GHz, one guest at a time, load 1 to 2.5; the cells' boot test
eight times, with it and without it in turn; the kernel proper's part of a trap that goes on to another thread, means of the boots):

| trap | general path | with the short path | |
|---|---|---|---|
| a `Call` | 90,352 counts, 20.5 µs | 49,942, 11.4 µs | 45% off |
| a `ReplyRecv` | 87,864, 20.0 µs | 50,618, 11.5 µs | 42% off |
| all that go on to another thread | 89,081, 20.2 µs | 50,282, 11.4 µs | 44% off |

The boots of one kind lie within 1.5% of each other. In the boots with it 1.4 million calls and as many answers went by it, and the ones it sent
away were mostly for a message that is not in registers. In the same minute the programs made 1.6 times as many switches. The test for a
cut call failed in all eight, with it and without it: its cut comes after fewer counts than one switch takes on this processor, which is the test's.

## 4x. Who pays for a call that was cut (2026-12-29; kernel spec §6.2e)

- **Words.** `thread::CUT_FOR` (140, 141): the context a server goes on for on its reserve, by address and stamp. `sched::CUT_LEFT` (bits 48 to 63 of `TIMER`): how much more reserves may
  charge that context, in parts of its budget (`cut_unit`: the budget over 2^16, and one). The core's block has `COUNT_CUT` (39, 40): the mark as the core last counted.
- **Set** by `unlend` with `cut`, which `leave_place` tells from two things: the Reply object still names who took the caller (`TAKER`: an answer has cleared it first), and capabilities still name the Reply object.
  `cut_off` marks one server and adds its bound to `CUT_LEFT`.
- **Cleared** in `recv_until` where it comes to wait, meets a caller (or takes that caller's mark over, both on reserves) or is told of bits (`hears_bits`); with the reserve; and by `owes_for_cut` when the bound is used up.
- **Charged** by `charge_core` after the reserve was, from `COUNT_CUT`: `OWES` and `RAN` of the context, nothing else. `counts_cut` writes `COUNT_CUT` as a core takes a thread and after each
  count; `cut_owner` is what it should be, which the sweep asks too.
- **`begins`** takes what is owed off a budget that starts as a period went by, at most half of it.
- The work of a cut grows by a few words for each of the eight servers a context can be lent through at most.

## 4y. For whom a thread works (2026-12-29; kernel spec §4.3c)

- **Words.** `thread::CALLED_BY` (142) and `thread::WORKS_FOR` (143), in the thread, and `thread::TOOK` (144): the birth stamp of the Reply object it took the message with, `ANSWERED` once that caller was answered (`was_answered`, by the thread that object names as its taker); the number of a SchedContext in word 5 of its header, since its body is full: it is
  under the header's check, and the header is cleared when the object is made. The two of a pair have the same (rule `Pair` of the sweep).
- **Written** at the three places where a thread takes a message (`call_as` with a receiver that waits, `recv_until` with a caller that waits, `send_now`), by `takes_from` with the badge and
  `makes_for(maker)`. That is asked before the meeting lends anything: after it the maker has no time of its own.
- **Cleared** where `recv_until` comes to wait and in `hears_bits`, beside `CUT_FOR`.
- **The short path** (§4v) does the same three things at its meeting, its answer and its wait: `the_short_path_says_for_whom_and_whether_it_was_answered`.

## 4w. The sweep of the checking build (C-D10)

Kernel spec §11 has a build that checks its own state. A call finds a damaged link only where it
passes, and the comparison with the model runs on a host, over an array. The sweep asks of the whole
state whether it is whole.

- **What it is:** `Kernel::sweep(&self, boot, count) -> Result<Swept, Broken>`, in `core/src/sweep.rs`
  and the files below it, there with the feature `checking` only. It takes the kernel by shared
  reference, so it repairs and changes nothing, needs no memory of its own and does not recurse. It
  is one walk in one hold of the lock: nothing to resume, no cursor that a call could pull a slot out
  from under. What it finds is a rule and the header or slot at which the rule does not hold.
- **The walk** begins at the memory and not at a capability: in each untyped object the headers lie in
  the order in which they were made, so every object is found whether or not anything leads to it,
  and one that nothing accounts for is a leak.
- **Counts that belong to the whole** (capabilities, revokes, holds, writers, runners, entries, tables,
  devices) need one more walk for each object. A caller asks for them of all, or of the object
  the walk comes to as number `n`, and so comes round to all with one more walk each time.
- **What it does not show:** that the state is the *right* one, only that it is whole. That is the
  model's part.

What it asks, by the names in `Rule`:

| rule | what holds |
|---|---|
| `Reads` | Everything read along the way verifies. |
| `Header` | A header's place holds a header or nothing, and the header, read a second way, says the same and nothing its kind can't. |
| `Place` | An object lies where the sizes of those made before it put it, in the part of its untyped object that was handed out. |
| `Marks` | The marks of an untyped object leave room for each other. |
| `Children` | An untyped object counts what was made from it. |
| `Leak` | Each object is accounted for: a capability, a record, a destruction, or something made from it. |
| `Slot` | An empty slot is empty, and a slot holds what its place may. |
| `Row` | The rows of the derivation tree link both ways, and every capability is in one. |
| `Derived` | A capability gives no more than the one above it. |
| `Stamp` | Birth stamps lie in the past, a child's behind its parent's, and depth grows downwards. |
| `Zombie` | A zombie and the object that is being destroyed name each other, and every member of a destruction is on a list. |
| `Revoke` | A revoke, its slot and its thread name each other. |
| `Frame` | No frame can be written and run, and a sealed one not written. |
| `Mapping` | A mapping is one its capability allows, and the table says it. |
| `Ticket` | A ticket is for a sealed frame. |
| `Wait` | A thread that waits is one that may, where it says it does. |
| `Line` | The queue at an endpoint is a tree in order. |
| `Ready` | A thread that can run is run or in its core's queue, and the queues link both ways. |
| `Timer` | Each core's tree of deadlines holds those that have one. |
| `Blank` | What an object's kind or state gives no meaning to is zero, and a page table has no entry that nothing put there. |
| `Level` | A level is that of the time it comes from. |
| `Budget` | A budget's words agree, and no more is owed, or owed by nobody, than was run. |
| `Pair` | A reserve and its thread, and a pair of contexts. |
| `Lent` | Lent time and the Reply objects it went through. |
| `Core` | What a core says it runs, what its record names, and its handlers, are there. |
| `Counts` | The counts of one object, or of all: capabilities, revokes, holds, writers, runners, entries, tables, devices. |
| `Number` | No two address spaces have one number, other than the one that is shared, and each that is given out is a space's. |

**How the sweep itself is checked.** The comparison with the model runs it after every step of its
random walks, where it finds nothing. `a_changed_word_of_the_state_is_noticed_by_the_sweep` changes
one bit of one word after each step of six of those walks, several hundred thousand times, sweeps, and puts the
word back. Where a header or a slot has a check over its words, half of the changes come with a check
that goes with them, so that only the rest of the state can tell. Each rule must be the one that
notices something. A bit of which half the changes go unnoticed must be in the list
below, and so must enough of a word that of the rest no more than one change in twenty does; each row must be
missed at times. The test has the same list, and another test compares this section with both. The list goes by
bits because it went by words at first: a flag beside a number was then as unjudged as the number, and
nobody saw it (the review asked for each counter and flag; a dozen were none that nothing else says).

**The sweep's own reading.** A helper that reads a header wrongly does so in the kernel and in a sweep that asks it. So the
sweep reads the header a second time (`sweep/view.rs`), by the numbers of its layout (§2) written out and
not by the fields of `layout.rs`, and compares: kind, size, address, parent, marks and counts. It has its own table of the
sizes each kind can have. And it places every object by its own arithmetic: at the first multiple of its size
behind the end of the one made before it, if that is there, and with the last one's end the mark of what was
handed out. The comparison with the model holds the same helpers against the model's objects after every step.

| what it can't judge | words | bits | of |
|---|---|---|---|
| a stamp may be any of the past | 2 | all | untyped header, cnode header, frame header, table header, space header, thread header, context header, endpoint header, notification header, reply header, handler header, device header, domain header, other header |
| where the memory of boot lies, how large it is and whether it is a device's | 0 | 0 to 57 | untyped header |
| whether the memory of boot is a device's | 1 | 52 | untyped header |
| how much was handed out, when the last object made is gone; how far the memory is clear | 4 | all | untyped header |
| a seal is the owner's word | 1 | 56 | frame header |
| the slot its destruction looks at next | 5 | 0 to 17 | cnode header |
| which core its time is on is the owner's word | 4 | 53 to 58 | context header |
| its number is the owner's word | 5 | all | context header |
| which entries of its group's table are its own | 4 | 13 to 25 | handler header |
| whether an interrupt came is the device's to say | 5 | 0 to 15 | handler header |
| a table names what it was in when that has gone | 4 to 5 | all | table header |
| rights may be fewer than those above | 0 | 58 to 61 | slot |
| a badge is the owner's word | 1 | all | slot |
| depth may be more than the row above and one | 6 | all | slot |
| a stamp may be any between two others | 7 | all | slot |
| the trap page is the hardware layer's | 0 to 2 | all | space |
| the processor marks what it used | 0 | 5 to 6 | table entry, upper half |
| how many ever joined | 18 | all | endpoint |
| counts what was spent | 48 | all | handler |
| bits a program has sent | 0 | all | notification |
| which meeting it was, by number | 3 | all | reply |
| the stamp of a thread that may be gone | 6 | all | reply |
| what the owner set: a budget, a period | 0 to 1 | all | context |
| what time has done to it: what is left, when it ends, what it owes and ran | 2 to 4, 12, 14 to 15 | all | context |
| whether a period runs | 5 | 33 | context |
| how many turns it owes, which is known only while it runs | 5 | 40 to 47 | context |
| how much more it may be charged for calls cut from it | 5 | 48 to 63 | context |
| counts nobody owes | 10 | 8 to 63 | context |
| its level is one up to its most | 13 | 0 to 15 | context |
| how often it was out of time | 13 | 16 to 63 | context |
| started or not is the owner's word | 98 | 0 | thread |
| what it waits with is read when it is met: names, gifts, the message | 102 to 115, 125 to 131 | all | thread |
| until when it waits, and the order of two alike | 118 to 119 | all | thread |
| the core it was on last | 120 | 24 to 29 | thread |
| when it joined a queue | 124, 139 | all | thread |
| counts faults, and what it has yet to be told | 132 | 0 to 31, 58 to 60 | thread |
| its level is one up to its most | 135 | 0 to 15 | thread |
| who called it, for whom and with what, which says nothing of anything else | 142 to 144 | all | thread |
| place in a queue it may have left | 137 to 138 | all | thread |
| who has yet to answer | 0 | all | core |
| what the call that waits returns | 1 | all | core |
| a number of the past | 2 | all | core |
| a yes or a no | 3, 14, 34 | 0 | core |
| counts and times of the clock | 13, 18, 21 to 23, 25 to 33, 37 to 38 | all | core |
| where the next vector is looked for | 15 | all | core |
| a vector's last handler may be gone | 0 to 1 | all | vector |
| a vector may name a handler that is gone | 0 | all | no vector |

Most of these say what a program or the clock put there, and any value is a state the kernel can be in;
the model knows which. The words of a wait are read only when it is met. A stamp or a mark that is
wrong by a little is a state that another order of calls could have made.

**What no state says by itself.** Two things are asked beside the sweep:

- *Counts that only grow* (a thread's faults, what ran on a context, how often it was out of time, what nobody
  owes, an endpoint's joins, a Reply object's numbers, a handler's and a core's counts) are no less after a step of the random walks than
  before it, for as long as their object is the same one. And what a context owes grows by no more than what was run on
  it in that step, but where its budget is made smaller than what was used of it. A boot has no memory for the last values and does not ask.
- *What a core has beside the memory* is compared with the block the kernel keeps for it: that the top table it has loaded
  is the one of what it runs, and that its timer is set for the count written down, or fired after it (or just before, with its interrupt on the way: C-T-19)
  (`Machine::agrees` in the hardware layer). Each core asks that of itself, under the lock, at every entry of an image that
  sweeps. No other core has to stop for it: what a core holds without the lock is its own, and at an entry of its own it is
  between two of them.

But what it holds names objects that all share: the thread it runs, the address space and the top table it runs it in,
and the thread whose registers it has loaded. The sweep asks for every core that each of these is there and that
capabilities name it, or a record that this core has yet to answer (rule `Core`, `sweep_loaded`). And a record waits
only once it is posted, never for its own core, and for the IOMMU only where it names something of a device. In the
walks, wherever such an object is held by one record alone, the core is taken out of those the record waits for, and the
sweep must say so; each of the four comes about.

## 4z. Programs that run freely (2026-12-29)

A walk that chooses a call and then looks for somebody to make it reaches only the states its author thought of asking for. Here programs run,
and a program picks its next trap from its own state. There are two of these, one beside the model and one on the machine.

**Beside the model** (`columen/lockstep/tests/lockstep/free.rs`). Three cores run programs. A maker builds a cell from memory of its own in 31
steps, lets it run, and takes the memory back with one revoke, most often while another core runs the cell or a server runs on its time; then
it builds the next one from the same memory. A server answers calls and is the cell's supervisor: it stops it, starts it, reads its registers and deletes it.
A client calls with deadlines. The cell calls, serves, makes and unmakes objects of its own, faults, and makes another system's calls. Every program errs now and
then. Between any two entries processors read memory, interrupts come late, and timers fire; budgets are small in two worlds of three. The model
makes every step too, and the sweep (§4w) looks at everything after each.

**On the machine** (`scripts/columen-cells-free.sh`). Five cells of one program (`columen/cells/probe/src/free.rs`) run on three cores under the root task
(`columen/cells/root/src/free.rs`), on the kernel that sweeps its whole state every 64th entry. A cell makes any method the runtime has, on what it has or on
what it has not; it gives and takes capabilities; a second thread of its own serves the others on their time. The root task answers, stops and moves cells, gives them
other budgets, takes shared objects from all of them, and takes cells down and builds them again. What is asked: no sweep finds a fault, the machine never stops, every
cell can be taken down whatever it did, and no slot or grant of it is left. There is no model beside it. What it has instead is the real entry code, address
translation, timers and interrupts, and cores that run at the same moment.

The machine's half found C-FW-2 on its first day: a program could stop the machine by a jump into the kernel's half. It runs on the kernel without the sweep too
(`COLUMEN_FREE_KERNEL=test-cells`): a sweep takes 30 to 50 ms on the software machine, in which nobody else is in the kernel, and without it the same programs
do some ten times as much in the same time. Three minutes with the sweep (software machine, 29 December 2026): 831 cells begun and all of them ended, 23,953 traps of
theirs told of, 27 of 45 methods answered, 6,118 sweeps, all whole. Of three faults planted in the kernel two were seen by the sweep within 40 s (time taken back that stays bound; a revoke that does
not tell the core that runs what it took); a stop that goes by a record already answered was not, it changes no state the sweep judges, and the walk beside the model finds it.

**Levels and pairs (the reviewer's first condition).** In half of the worlds beside the model every thread has a level, and the server is a scheduler as well: it gives the time of the cell, of the
client and of itself a level and a most, sets the level of a thread on the authority of another, and links a second budget to one of these times and cuts it again. The cell sets its own level within
its most. Every call then lends time from one level to another, now and then the time of a pair. On the machine the root task gives cells levels below its own and moves one second budget from cell to cell.

**By chance alone (its second).** In a quarter of the worlds the cell and the client make any method on anything they can name, with arguments of any kind and any number. Before many traps of all
worlds goes one that is wrong on purpose, with random words for its header, address and arguments (`World::probe`), and a trap with a number that is none carries any such number, those included that are a trap's but for one bit.
On the machine a cell makes traps of which no word comes from a list: trap numbers, addresses, headers and arguments of every size.

**At every entry (its third).** The checking kernel asks before the work of each entry whether any core runs a thread that may not run there and that the core was not told of (`Kernel::sweep_runs`); the whole sweep
comes at one entry in 64, and by then the core may have come in by itself. Both read the records on their own: the kernel's own reading, `told_to_stop`, was believed before, and so a fault in it was not seen.

With all three, three minutes on the machine (29 December 2026, the seventh seed): 719 cells begun and all ended, 18,731 traps told of and 561 of them by chance alone, 2,306 levels given, 750 pairs linked, 5,315 sweeps, all whole.

**Under KVM** (2026-12-30) the same programs do about a hundred times as much in a minute. The third boot found C-SC-21, a deleted thread that a budget went on naming; with that fixed 32 boots had no finding of the kernel's checks. Two of them did not end, because the root task had the lowest level
and a cell that never waits kept the core from it: the root task is above the cells now (`levels::ROOT`). The kernel that sweeps says of a run of more than 90 s what each core and the root task do. `COLUMEN_FREE_WITHOUT` leaves methods out of the cells' lists, to see what a run is without them. With both changes 19 boots passed, of 19.

**What neither does:** devices and DMA. They come with the device manager.

## 4za. A range of I/O ports (2026-12-30; kernel spec §7.4)

`core/src/ports.rs`. The object is a header like the other control objects' (`Boot::io_ports`), with the slot below the published page's
(`Boot::io_ports_index`). The kernel proper makes it only on a machine that has ports (`Found::ports`: x86-64): on arm64 the
slot stays empty and the boot information names no `IoPorts`, which is how a program learns it (2027-01-01). What is new is its badge: the one the kernel reads, and the one that can be set again.

- **Where a badge is set.** `derivable` is the one place where a capability gets a badge, for `Copy`, `CopyOwner`, `Mint`, the capabilities of a message and the copies the kernel keeps in a
  thread or a handler. It asks `may_badge`: for ports, both badges must be ranges and the new one inside the old; for an endpoint or a notification the old one must be nought; nothing else has a
  badge. `Move` carries the badge with the slot.
- **What an access asks** (`may_reach_ports`): the kind, the right (read or write), the width, and every port touched inside the range. The sum of port and width is made in 32 bits and one past the last
  port is refused, so nothing wraps.
- **The model** (`model/src/ports.rs`) reads and compares ranges by its own code. Its invariant is that every capability to the ports has a range and that a capability's range is
  inside that of the one it was made from; it is asked after every step. The sweep asks the same of the kernel's own slots (`badge_stands`, `badge_follows`).
- **Tests.** `no_call_that_makes_a_capability_widens_a_range` tries each call that makes one (the reviewer's request); the walk `a_range_of_ports_is_narrowed_and_reached_alike_in_both` makes about 24,000 calls
  on ranges beside, across and inside one another at the first port, the last and in between.

## 4zb. A handler for what the IOMMU refuses (2026-12-30; kernel spec §7.5)

`core/src/irq.rs`. `IRQControl.IssueHandler` with index `REFUSED` (64, one past the table), a count of one and core 0 makes a handler that has no vector
(`NO_VECTOR`). Everything else about it is a handler's: the two capabilities of its own, `Ack`, the storm rule, what a revoke does.

- **Its name is kept beside its group's.** Two words more for each group, after the one that says which domain it was told: the handler's address and birth stamp (`hears`).
  Set when the handler is issued, cleared in the same step that unbinds it. One group, one such handler: the second is `AlreadyBound`.
- **`Kernel::refused(core, groups)`** is the arrival. The hardware layer has read the logs and says which groups; for each, in one hold of the lock, the handler is looked up by address and
  stamp and is signalled, counted or switched off as by an interrupt of a device. Whose the refusal is is asked then: a handler that went before that hears nothing, and a group with none is nobody's.
- **On and off** go by `Hardware::irq_set` as for a table's entries, with the handler's own words. `irq_forget` has nothing to do for one: no unit keeps an entry for it.
- **The model** has the same place (`irq::REFUSED`) and the step `JoinStep::Refused`, for any set of groups at once. The lockstep walk of interrupts issues such handlers among the others
  and has the IOMMU speak on any core; after every step the set of groups whose refusals are to be said is the model's. The sweep asks that each name leads to a live handler of that group and that place, and that each such handler is named.

## 4zc. The lines of a group (2026-12-31; [columen-lines.md](columen-lines.md), step 1)

A handler for index `FIRST_LINE + n` (96 and up), count one, is one for the group's `n`th wire. It has a core and a vector as one for a message has.

- **How many lines a group has** is a word beside its group's others, written once at boot by `Kernel::give_lines` and read when a handler is issued. No boot calls it yet, so no group has one, and the call says `BadArgument`.
- **One arrival for each `Ack`.** The first arrival signals and enters the state a storm leads to, with a count of nought, and `irq_set` switches the line off in that same step. `Ack` switches it on and says "no", for there was no storm.
  The sweep and the model hold for a line: switched off exactly while it waits for `Ack`, and never a count.
- **The IOMMU has no part in it:** `irq_forget` is not called. The record that unbinds a handler still waits for the cores, which is what frees the vector and the line for the next.
- **The model** raises a line by what it is set to now and remembers nothing of it. The lockstep walk of interrupts issues, raises, takes, acknowledges and unbinds lines beside messages; when a core has taken one it must be off.

## 5. Order of building

Each step is a change set that goes to the reviewer, with the model's tests for that
part replayed in lockstep before the next begins.

| step | what | lockstep against |
|---|---|---|
| K0 | the model charges a header per object (C-D1), device frames have none and device untyped objects make only frames (§2.1), CNodes have at most 2^14 slots (C-D2); proof redone | model's own gate |
| K1 | `Mem`, handles, headers, slots; boot state; `Retype` of untyped and CNode; copy, mint, move, delete, revoke with zombies and park slots; lookup with slot addresses and the index-0 rule | `ops.rs`, `tree.rs`, `addr.rs`, `tests/park.rs` |
| K2 | in three parts: (a) frame, address space and page table objects, `MapTable` at an address and a level, `PageTable.Unmap`, tables cut loose with the last capability (done); (b) map, unmap and seal of frames, where the rules that need addresses are enforced (gate list item 7) (done); (c1) the control objects at boot, tickets, bound grants and executable mappings (done); (c2) DMA domains and the IOMMU's entry format (done). Not in K2: device untyped memory and device frames (§2.1), which need capabilities without a header of their own; they come as a step of their own before the hardware layer | `frames.rs` |
| K3 | threads, scheduling contexts, the thread's two slots (done: a thread's memory begins with three slots like a CNode's, so one destruction code serves both; links between a thread, its SchedContext, its slots and its revoke are checked at both ends; `SetRoot` destroys an earlier last root before it sets the next and never undoes anything) | `threads.rs` |
| K3d | device memory: device untyped objects and device frames without a header (§2.1), the uncached entry type; before K4 because it changes the shape of a capability (review of K2) (done: the lockstep world's device memory lies outside the memory the kernel is given, so one read or write of it by the kernel fails the run) | `state.rs` device rules |
| K4 | endpoints, replies, messages with capabilities, two-pass send (done, §4b) | `ipc.rs`, `wait.rs` |
| K5 | cores, records, invalidation through the hardware trait, running threads (K5a done: records, holds, `Busy`, `serve`, `retire`, §4c "As built"; K5b, what a core runs, not yet) | `joined.rs` |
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
