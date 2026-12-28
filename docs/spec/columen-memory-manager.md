# The memory manager on Columen: its first small form

Status: design note, 2026-12-27, reviewed the same day (nothing High; §9 is the review
and wins where a section above differs). Step 1 of §8 is built (§10). Slice 3 of
[columen-cells.md](columen-cells.md) §9. What it grows into is
[the system above Columen](atrium-microkernel-system.md) §4, which stands as written.

## 1. What it is, and what it is not yet

A cell that owns the machine's data memory. The root task hands it nearly everything,
and from then on memory is given to a cell, charged to it and taken back in one place.

In this form: a cell's memory for its own kernel objects (its allowance), ordinary
pages mapped into its address space on request, a limit for each cell, and taking all
of it back when the cell ends.

It holds a capability to the address space of every cell it serves and can map anything
there: it is in the critical set, and is trusted with every cell's memory.

Not in this form, each to be added behind the same interface: paging on a fault,
overcommit (here a limit is refused when the machine has not that much left), memory
pressure, compression, swap, shared memory, sealed content, DMA memory, frames of
2 MiB. A cell's faults go on reaching the root task (columen-cells §4.4).

## 2. What the kernel's rules decide

These are facts of the kernel as it is, and most of the design follows from them.

1. **A block of untyped memory begins again only when nothing made from it is left**
   (kernel §3.3). Memory comes back a block at a time, not an object at a time.
2. **Every object's 64-byte header comes out of the same block.** So a block cannot be
   cut into two halves: it gives one child less than would fill it. Splitting by two,
   again and again, would waste half at each step; cutting once into many small equal
   pieces wastes one piece.
3. **Whoever holds a frame can read what is in it, and only `Retype` zeroes.** Pages
   that return to use through a block that began again are zeroed by the kernel. The
   manager never hands on a used frame, so it needs no zeroing of its own to be right.
4. **A boot-made untyped capability stays in the root task's CNode**; what it hands on
   is an owner's copy (finding C-L1).
5. **A CNode method works only through a capability in the caller's root CNode**
   (columen-cells §12.2).

## 3. Chunks

All memory is handled in **chunks**: untyped objects of 2 MiB, cut from the boot blocks
when first needed. **A chunk belongs to one account at a time or to none.** It is the
unit of charging, of limits and of taking back.

- Taking a chunk back is one `Revoke` of the manager's capability to it. Whatever was
  made from it, by the manager or by the cell, ends there: mappings, page tables,
  threads. The chunk then begins again and can go to anyone.
- A cell is charged for chunks and not for pages. One live page keeps its chunk, so
  charging for pages would let a cell hold far more than it pays for.
- Cost of the cut: one chunk for each boot block of up to 64 GiB.

**An allowance chunk** is given to the cell as an owner's copy (the copy is this one
cell's alone, so nobody shares its watermark; C-RT-3's R4 is about copies that two
holders use). The cell, or the loader for it, makes objects from it.

**A page chunk** stays with the manager. The first thing made from it is a CNode of 512
slots (64 KiB, 3 %), which holds the capabilities to the frames and page tables made
from the rest. So what the manager keeps about a cell's pages is paid for by that cell
and goes with the chunk.

Frames are runs of 4 KiB to 64 KiB, the largest that the request and the place allow, so
that 512 slots suffice for a chunk.

## 4. Accounts and the interface

An **account** has a limit in chunks, the chunks it holds, and the address space its
pages go into. The manager waits at one endpoint, and the badge says who calls. There
are two kinds of capability to that endpoint, and no message can turn one into the other.

**The opener's** (one badge, given to the root task, and by it to the loader later):

| call | with | answer |
|---|---|---|
| `Open` | the limit in chunks | the account's number, and the account's capability |
| `Space` | an account, a capability to its address space | |
| `Allow` | an account | an owner's copy of a fresh chunk, charged to it |
| `Close` | an account | how many chunks are still to be taken; called again until nought |
| `State` | | chunks in all, free, promised |

**An account's** (its badge is its number):

| call | with | answer |
|---|---|---|
| `Get` | how many pages, read or write | the address, all of it mapped and zero |
| `LetGo` | an address `Get` gave | |
| `Held` | | chunks held, the limit |

- **No overcommit.** `Open` refuses a limit that the chunks not yet promised do not
  cover. A cell inside its limit is therefore never refused for lack of memory, except
  when its own chunks are fragmented and it is at its limit.
- **The cell does not choose addresses.** Pages go into a region the manager keeps for
  itself in every address space, the second 512 GiB, one entry of the top table. The
  loader uses the first. So neither meets the other's tables, and a cell learns no
  address it was not given.
- `LetGo` unmaps and deletes the frames. When a page chunk has no frames left it is
  revoked and leaves the account.
- Nothing is executable. `Get` has no way to ask for it.
- Every number is checked before it is used, an unknown label or a badge without an
  account has one answer (`Refused`), and a capability that came with a message that
  takes none is not accepted by the kernel in the first place (`Taking` names no slot
  except for `Space`).

**Work for each call is bounded**, because one thread serves everybody: `Get` gives at
most 256 pages, `Close` takes back one chunk a call. The manager waits for nobody: it
only answers and receives.

**Numbers are not used again** while the machine runs (64 bits), so a capability to a
closed account that is still about names nobody. `Close` also revokes the account's
capability.

## 5. How it starts

The root task starts it, before anything else, and gives it: owner's copies of the boot
blocks, an endpoint, time, its CNode, and its own start record.

- **What the root task keeps**: the smallest boot block of at least 16 MiB, and every
  smaller one. It has made its own objects from those, and starts the memory manager
  and the loader from them. It never makes anything from a block it gave away: the two
  copies would share a watermark. The blocks are taken out of its `Untypeds` in the
  same step, so the code that could do it has nothing to do it with.
- **The image** is built as a program of its own and linked into the root task's
  read-only data, already cut into segments by the build. **The root task parses no
  ELF.** It copies each segment into fresh frames through a window in its own address
  space, unmaps, seals and endorses them, and maps them in the new cell as the segment
  says. The copying is a small library crate, `columen/cells/place`, which the loader
  cell uses later for images that are not linked in.
- **The start record**: one sealed page with the addresses of the trap page, the message
  buffer and the stack, and which slot holds what. `columen-rt` gets a reader for it,
  checked like the boot information, and a `cell_entry!` beside `root_entry!`. It is
  the same record every later cell starts from.

**Its own bookkeeping** is a table with a fixed-size row for each chunk there can be,
sized at its start from the blocks it was given, from its own memory. It has no heap.
There can be at most 16,287 page chunks (one slot of its root CNode each), 32 GiB; more
is said at the start and not left out silently.

**If it faults, the machine stops.** It is in the critical set (system §9.3). The root
task says which fault and stops.

## 6. How it is checked

- **The safe logic against a model on the host.** The library is generic over the gate.
  A small kernel of the tests keeps blocks, children and mappings by the rules of §2,
  and a random run of several hundred thousand calls by several clients, malformed ones
  among them, holds after every call: no chunk in two accounts; charges equal chunks
  held; promised never above what there is; `Close` leaves nothing; and the count of
  free chunks returns to what it was when every account is closed.
- **A boot under Vaahana**, in `columen-cells-smoke.sh`: a cell gets pages, writes them
  and gives them back; a second account that gets the same chunk reads zeros; a limit is
  met and refused; a cell is closed while it runs and touching its page is then its
  fault; a thousand accounts opened and closed leave the same chunks free; each
  malformed call has its refusal and the manager still answers.
- Planted faults for each, with an unchanged copy that must pass beside them.

## 7. Questions for the reviewer

- **M1. Chunks of 2 MiB as the unit of charge.** A cell that needs one page and an
  allowance costs 4 MiB. With a hundred cells that is 400 MiB, too much for a small
  machine and little for the first target. A second, smaller size (256 KiB) would answer
  it at the price of a second pool. My choice is one size now. Is there a reason to
  settle it before anything depends on it?
- **M2. An owner's copy to the cell.** It can retype its chunk however it likes, make
  untyped children and pass them on. The manager's `Revoke` ends all of it (§3.3's rule
  that one revoke of the lending capability takes everything). Is there a path by which
  something made from the chunk outlives it?
- **M3. Long revokes.** One thread serves everybody, and a chunk full of small objects
  takes many steps to revoke. `Close` is one chunk a call, but that chunk is taken in one
  go. Should the manager answer "not yet" after a number of steps and go on with others?
- **M4. The opener's capability** can close any account. The loader will hold it. Should
  each opener reach only the accounts it opened, from the start?
- **M5. The root task's reserve** is 16 MiB by a guess. What must fit is the memory
  manager and the loader, both small.
- **M6. Large frames.** By §2 (2), a 2 MiB frame needs a block larger than itself, and
  half of a 4 MiB chunk would be lost. Left out here. It matters for large mappings
  later and may be a request to the kernel thread then.

## 8. Order of building

1. `Untypeds` split, `place`, the start record, `cell_entry!`; the root task starts an
   empty cell from an image of its own.
2. The manager's library with its model test.
3. The manager's cell, the root task as opener, and the smoke checks.

## 9. The review (5165855, nothing High) and what changes

| id | sev | finding | what is done |
|---|---|---|---|
| C-MM-1 | Medium | what names an object of a chunk without descending from it, and does the name die with the object? A loader's ticket for a frame whose memory is another cell's by now would be the bad case | answered by the kernel thread, below |
| C-MM-2 | Low | `LetGo` frees nothing inside a chunk: a cell that gets and lets go in turn uses its chunks up with few live pages and meets its limit | a stated limit of this form, not a leak. The model test has it: churn within the limit is refused after a known number of rounds, and a chunk whose last page went is whole again |

- **M1.** One size now. Every answer that speaks of chunks says their size
  (`chunk_bits`), so no client has it as a constant and a second pool changes no
  interface.
- **M2.** Whatever was made from the chunk descends from the manager's capability,
  wherever copies went, so one `Revoke` ends it. A cell may pass its owner's copy to
  another cell: the `Revoke` reaches it there, and the charge stays with the account.
- **M2, "begins again" is not at once.** After the `Revoke` is done, frames that a core
  or the IOMMU has not answered for are still held, and `Retype` says `Busy`. A chunk
  counts as free only when its first `Retype` after the `Revoke` has succeeded.
- **M3. `Close` makes one bounded step of one `Revoke` a call** and answers "more"; its
  caller calls again. The manager never loops on it.
- **M3. The manager is a passive server**: it has no time of its own, runs on its
  caller's, and has a reserve (kernel §6.2b). A cell that calls without end, or makes
  its chunks slow to take apart, pays for it out of its own budget. Its rules are the
  kernel's for such a server: a reserve sized for what lends no time, and
  `Reply.Meeting` asked at its give-up points, which are between two frames of a `Get`
  and between two steps of a `Close`. A request whose caller has gone is dropped there,
  and what `Get` had mapped for it is let go.
- **M4. An opener reaches the accounts it opened** and no others. Each has a badge of its
  own and an account records its opener.
- **M5. The reserve is computed.** The build knows the sizes of the images; the root task
  adds up their segments, objects and stacks with a stated margin, holds the sum against
  what it keeps, and stops at boot if it is short.
- **M6.** Left out.
- **`Space`** takes an address space and nothing else, and one for an account: a second is
  refused while the first is there.
- **`Get` may do part.** `Map` can say `Busy`; the bound of 256 pages holds with it. The
  answer says how many pages were done, and the caller asks for the rest.

### 9.1 What names an object of a chunk after the chunk was revoked

From the kernel thread, 2026-12-27. The kernel's rule: a link that is no capability is
cut when its object's last capability goes, or carries the object's birth stamp, which is
never used twice, and is checked when it is used.

- **A ticket or a bound grant** has the stamp, which `Map` compares: for a frame or a
  space that is gone it maps nothing, whatever lies there now. It stays in its slot, of
  no use, until deleted. So the bad case cannot happen.
- **A trap page** is registered for good. If its frame goes, that address space can make
  no call again. **Trap pages never come from a chunk that can be taken back before the
  cell ends.**
- **A bound notification's address** is the number of a slot in the thread's root CNode,
  looked up each time. Nothing dangles, but whoever fills that slot with something else
  redirects what the thread hears. A thread's fault endpoint is a capability the thread
  holds: a revoke takes it, and the thread's next fault stops it.
- **An interrupt handler that loses its notification is unbound for good.** A
  notification a long-lived handler signals never comes from a lent chunk.
- **A thread that loses its root CNode runs on**, and its calls answer `NotConfigured`;
  one that loses its address space stops when a core would run it.
- Reply objects, lent and reserve time and DMA domains hold capabilities or are let go
  when the object goes.
- A thread destroyed from other memory holds nothing of the chunk (model test
  `columen/model/tests/park.rs`).
- **The IOMMU:** a `Revoke` answers done only when every core and the IOMMU have answered
  its record. `Busy` on the next `Retype` can then only come from another core's call
  that still waits for a record of its own; no cell's help is needed for that to end.

All points are answered. The kernel spec has the whole list as §3.4b, with a test for
each of its lines (608c1dd). What it asks of this design: trap pages and long-lived
handlers' notifications never come from a chunk, and a dead ticket is its holder's to
delete.

## 10. Step 1 as built: a cell from an image of its own

2026-12-27; reviewed the same day, the findings are at the end.

- **The build cuts the image, not the root task.** `columen/cells/root/build.rs` reads
  the cell's program with the loader's own ELF reader (`columen_hal::elf`, a dependency
  of the build only) and writes a `columen_place::Image`: for each segment an address, a
  size, its bytes and what may be done there. `COLUMEN_CELL_PROBE` names the program;
  a build for the machine without it is refused.
- **`columen/cells/place`** (no unsafe) puts an image into a cell in the making: frames
  of 4 to 64 KiB, each filled through a window, sealed unless it is to be written, run
  only with a ticket. The start record goes in the same way, as an image of one segment.
- **The window** (`columen_rt::window`) is one place in the root task's address space. A
  frame is mapped there, filled and unmapped before it is sealed or mapped for the cell.
- **The start record** (`columen_rt::record`): 64 words at the start of a sealed page. It
  names the trap page, the message buffer, the stack and the capabilities the cell was
  given, each by what it is for. Writer and reader are in one file. `cell_entry!` reads
  it, or stops.
- **`Root::make_cell`** makes every cell, the second thread of slice 2 too. **A cell that
  cannot be finished leaves nothing**: its grants are taken back and the root task's two
  slots are free again. That closes the first point of columen-cells §12.5.
- **The root task's memory is split before anything is made from it**: it keeps the
  smallest block of at least 16 MiB and every smaller one. The others are out of its
  reach in `Root::rest`, for the memory manager. That the 16 MiB suffice is a guess until
  step 3 computes it (M5).
- **Checked:** 31 host tests; `columen-cells-smoke.sh` 76 of 76. A cell of its own,
  `columen/cells/probe`, says its number, its data as the file has it and as it wrote it,
  its noughts, a sum over its constants and that its stack is where the record says; then
  it ends by a fault of its own. Taken down and started again it finds the same. Asked for
  while it is there, a second with its number is refused and the first keeps what it has.
  Started with too little memory, at five sizes that fail at different points, nothing is
  left. Planted faults: 45 in the host tests, 28 at boot, each found by the check meant
  for it, and the 32 of slice 1 once more.

| id | sev | finding | what is done |
|---|---|---|---|
| C-RT-6 | Medium | `Window::fill` and `own_buffer` were safe functions over any `Gate`: safe code with a gate that only says a frame is mapped could write anywhere | both can now be had only through an `unsafe` contract: the gate is the real one, the address space is the program's own, nothing else uses the place. The window also makes the frame itself, so a caller cannot name one that something else has mapped. `Root::begin` takes the same contract, and its gate and address space are no longer public. A doctest holds that safe code does not compile |

- The memory the root task does not keep is a value of a type with no way in: what else
  used it would not compile. Only the start of the memory manager will open it.
- **A known loss.** A chunk's number is its place in a cell's address space (step 2), so a
  cell can foresee where its pages will be: no address randomisation there. The number is
  the manager's own count and says nothing of physical memory.

## 11. Step 2 as built: the manager's logic

2026-12-27. `columen/cells/memory` is a library over any gate, with no unsafe code: the
rows, the lists and every call of §4. `Manager::handle` answers one request,
`Manager::settle` hears whether a capability in the answer was taken, `Manager::serve`
is the loop around them. The labels, badges and answers are in `memory/src/calls.rs`,
which has no other content, for its clients to use.

**Where things are.** Chunk `n`'s capability is in slot `n + 1` of one CNode; what
belongs to accounts is in a second. A page chunk shows as the `n`th 2 MiB of the
manager's region in whichever address space has it, and page `p` of those addresses is
page `p` of the chunk and slot `p + 1` of its CNode. So an address alone finds the
frame, and nothing is kept for a page but one bit: whether a `Get` began there.

**What a chunk of pages costs.** 16 pages for its CNode, one for its page table, 8 for
the kernel's headers. An account's first page chunk also has the tables above, and keeps
31 pages for more of them. It goes last, since the others' mappings are beneath its
tables. So the first 2 MiB has 456 pages to give and each other one 487.

**What differs from §3 and §4:**

- **`Get` gives pages to be read and written, no others.** Read-only pages of a cell's
  own that it could never have filled are of no use. (The reviewer agrees.)
- **The answer to a call is one of five:** done, refused, limit, later, failed. `Later`
  is the kernel's `Busy` and `Preempted`, after a bounded number of tries: the caller
  asks again in its own time. An opener that names an account that is not its own is
  told what it is told of one that does not exist.
- **`Close` answers at least how many steps are left**, and nought when it is done. The
  account's own capability goes first, so nothing is asked of it any more.
- **`LetGo` in part is not letting go.** The first frame goes last, so if the kernel
  puts off one in the middle, the same address can be given back again.
- **One badge, the root task's, reaches every account**, for what an opener that ended
  left open. Any other opener reaches its own.
- **What was handed over and not taken was never given.** An account nobody heard of is
  closed and a chunk nobody took leaves its account.

**A chunk that came back is tried before it is used** (§9, M2): half of it at once, for
which there is room only if it begins anew. One that does not yet goes to the end of the
list, and at most eight are looked at for one request.

- **A cell's way in hangs under an owner's copy of the endpoint**, one for each account.
  A capability with a badge never carries the owner's right, so it cannot be revoked
  itself; the copy above it can, and that ends the cell's and every copy it made. While
  such a revoke is under way the kernel copies the endpoint for nobody. So whoever opens
  an account goes on with the revoke of one that is closing, and no opener can hold up
  the others by stopping in the middle.

**Checked.** The model test holds the books against a small kernel after each of 144,000
random requests by up to six clients, nonsense among them, with calls put off, frames
held, mappings refused and callers that leave; it fails if any of the outcomes it is
there for did not come about. Twelve more tests are for one rule each: the limit; the churn
of C-MM-2 (57 rounds of eight pages); the thousand accounts; a chunk that is held; parts;
the order of the chunks; closing. 55 planted faults: 54 found by the tests, one refused
by the compiler; the unchanged copy passes.

What it found, and what holding the small kernel against the real one's source found:

- A trial that was cut short left its half behind, and the next chunk tried was taken for
  a bad one and lost.
- The way in was revoked through itself, which the kernel refuses (above). The small
  kernel had allowed it.
- Deleting from an empty slot is no error in the kernel, so letting the same address go
  twice counted twice. The first frame is now unmapped first, which says whether it is
  there.

**The review of it** (1dbce5e):

| id | sev | finding | what is done |
|---|---|---|---|
| C-MM-3 | Medium | `LetGo` cuts the frames of a `Get` again and has to come to the same cut; does it when what follows has changed? | it did not in one case: a page table for another GiB, made from an account's first chunk right behind a `Get`'s pages, was not marked as their end, and a frame could stay mapped. Every page at which something else begins is marked now and no mark is ever taken away, which is the invariant; test `a_table_ends_what_is_before_it` |

- A chunk the kernel refuses to begin anew is **lost**, and one that has been tried a
  thousand times is **stuck**. `State` says how many of each there are; both must be
  nought. A stuck one is not given up: another core that is slow costs time and not
  memory.
- **A known cost:** a cell that made many copies of its way in makes the `Open`s of
  others slow while it is being closed, a bounded step each. The kernel refuses copies
  of the endpoint until that revoke is done, so to leave it to its own opener would let
  one opener stop the others for as long as it likes.

So the small kernel is only as good as its reading of the real one: the boot checks of
step 3 ask the same things there.

A cell's own objects in an allowance chunk are its own affair, and no test here has a real
one.

## 12. Step 3 as built: the memory manager runs

2026-12-27. `columen-memory` is a program, linked into the root task as the probe is, and
`Root::start_memory_manager` starts it before anything else. Both root tasks do, the one
to run and the test's.

**What it is given**, by its start record: its own CNode (read and write, no owner's
right), a piece of memory for its own objects, the endpoint it serves with every right,
every block the root task does not keep, and which slots are empty. `Needs::of` says from
the blocks how large its CNode and its own memory are, and both sides use it. The record
now holds 60 entries (it was 28): with 6 GiB the firmware leaves 24 blocks, and one was
left out. What is left out or has no row is said in `Memory`, and the boot check wants
both to be nought. A chunk's slot, plus 96 for everything else, makes 16,287 chunks the
most, a little under 32 GiB.

**It has no time but a reserve.** It runs on the time of whoever calls it. Until it is
ready the reserve is half of a core, afterwards an eighth. The rule for its size (C-L-3):
enough for the `Send`s and `Signal`s it accepts, which are none, since it only answers
calls; and for the end of a request whose caller ran out of time in the middle, a bounded
number of steps (§4).

**Its first call is to the root task**: ready, with the chunks it has. The root task waits
five seconds at most and answers. From then on the root task's calls to it have a
deadline, because the root task is also who hears of its faults. When it stops,
`Root::serve` ends with an error, and the root task's own end stops the machine. The
kernel writes down the registers then, and two of them say which step of the root task
ended (`rdi`: 1 its beginning, 2 this start, 3 serving) and by which error (`rsi`,
`Error::word`).

**It never calls the root task again.** Each would wait for the other. It cannot be left
without the way: that slot of its own CNode is there for the one call. (Its faults are
reported through a capability its thread holds, not through that slot.) So the program makes the one call and does not tell the
library of the slot, and the model's small kernel refuses any call to an endpoint, in every
random run.

**Its endpoint** is an owner's copy beneath the root task's own. It has to be an owner's:
each account's way in is revoked through a copy of it. A revoke reaches what is beneath the
capability it is made on, so the manager can end every way in that it gave and not the root
task's, which is made from the original.

**M5, what the root task keeps.** The memory manager's image is about 60 KiB and its
tables 1.3 MiB. With 30 GiB its cell takes 4 MiB and its own objects 4. The start computes
both and refuses, before it makes anything, if either is more than a quarter of the 16 MiB.
A host test makes the cell over a kernel that keeps the books of untyped memory exactly, for
CNodes of every size and 80 programs, and holds what it took against the estimate. **It
found a machine that would not have started:** the cell needed 8 MiB then, half of which was
a gap in front of its CNode, and 8 MiB do not fit behind anything else in a block of 16. The
CNode is made first now, and there is no gap. The boot says how much is left (380 KiB of
2 MiB with 768 MiB).

**Its clients** use `columen_memory::client`: `Opener` and `Account`, with every call's
deadline given by the caller. `Later` is asked again 10,000 times at most, with a yield
between. `No` says which of the refusals it was, or that the call itself failed.

**Checked on a boot** (22 checks, 98 in all): the chunks are those of the blocks; a limit
beyond them; no pages without an address space; the same chunk nought again after it was
written and let go; the limit met; letting go twice; an object made in an allowance chunk;
17 malformed calls from both kinds of caller, and two the kernel refuses; an account nobody
took; closing ends the way in, the chunk and what was made of it; 300 accounts, more than
there are rows, leave everything free. Then a cell of its own gets pages and uses them, its
account is closed while it runs, and its next touch is its own page fault. The same passes
with 128 MiB, 768 MiB, 6 GiB and 30 GiB. Three more boots have something else in the memory
manager's place: one that is ready after four and a half seconds is waited for; with one that
says nothing, and with one that stops a second after it was ready, the machine stops and says
which it was.

§6 asks for a thousand accounts. The test on the host has them; the boot has 300, since
each takes tens of milliseconds in the software machine.

27 planted faults, 11 for the tests on the host and 16 on a boot: all found, and the
unchanged copies pass. One of them, a block not given, was not found at first. The check
that counts the chunks from the blocks came from that.

A program with nothing in `.data` had its `.bss` begin in the middle of a page, which the
build refused. The layout file sets the page now and not the section.

**Not checked:** any time under KVM.

**The review of it** (89fc6a2) found nothing Medium. What it asked for is above: the
reserve's rule, the two sides of the five seconds, the rule that it calls nobody, the
estimate against exact books, and the stop.

**A fault the loader's first boots found** (2026-12-27, fixed). About one capability in four
hundred that an answer handed over was taken back though its caller had received it: the
manager took the chunk for its own again, and the caller lost it with the next `Retype`. The
manager runs on its caller's time, and the answer gives that back. With nothing of its reserve
left in that period, the kernel refuses the receive behind the answer with `NotConfigured` and
not `NotReady`. `ipc::hand_over` took any error but `NotReady` for an answer that did not go.
It goes now by what the kernel says of the answer alone (`REPLIED`, `CAPS_KEPT`,
`ANSWER_LOST`), which it says beside every error of the receive. The boot has a check for it, 99
in all: every chunk of the machine goes into one account, one call each, and the account has
as many as were received. It failed on each of five boots before the fix.

**When its reserve has run out, a caller waits for the next period.** The end of each answer
and the way back to the receive are on the reserve (the caller's time went back with the
answer), so the rule for its size above is not the whole of it: many calls one after the other
use it up. The manager then:

- *does not spin.* Refused with `NotConfigured`, it has nothing left to run on: the kernel takes
  it off the core, and on again when the period has ended. It calls the receive once for each
  time it is refused, does not yield in between, and stops after 10,000 refusals in a row;
- *loses nobody.* Callers wait at its endpoint with their own time and their own deadline and
  are served in their order; each one's call runs on that caller's time again;
- *keeps a caller waiting for up to a period*, 2^23 counts, about 8 ms at a thousand million
  counts a second. That is accepted for now. The size is to be set from timings on a real
  processor, which are owed; the software machine says nothing about them. Since C-L-15 the
  kernel lets a thread on a spent reserve wait in a receive, so a plain `ReplyRecv` costs its
  callers nothing. The wait is still there behind an answer that hands something over: the
  manager then runs on, on its reserve, to write down what became of it.

The boot check `served-when-its-time-ran-out` (100 checks now) gives the manager its own budget
in a period eight times as long, opens and ends 25 accounts, and wants the longest call to be
more than a quarter of that period (the reserve did run out) and less than three. In 17 boots
the longest was one period in eleven and just under two in six. The second is this image's own:
its kernel says a line on the serial port each time it takes a thread from the queue, on that
thread's time; that is why the bound is three, and it is to be two where a kernel without those
lines runs it (a real processor). With a budget of 2^18, about what such a line costs, the manager got nothing done
for seconds; with those lines left out of the kernel the same boots ran through. So a reserve
must be well above what the kernel itself spends between taking a thread and its first
instruction.

**Later, when something needs it** (Shankar asked about memory speed, 2026-12-27):

- *Channels.* The memory controller spreads neighbouring addresses over the channels by
  itself, so a chunk uses all of them. Nothing to do here.
- *Pages of 2 MiB*, for fewer walks of the tables. `Get` ends at 1 MiB, and M6 has why a
  2 MiB frame does not fit in a chunk.
- *Machines whose memory belongs to different processors.* An account would prefer blocks
  near the core its cell runs on. The boot information does not say which those are yet.

## 13. What became of an answer, on the next caller's time (built 2026-12-28)

**C-MM-4, Medium, closed by this.** Behind an answer that hands a capability over (`Open`, `Allow`) the
manager went back to its own reserve to learn whether it was taken. In the software machine a
row of 321 `Allow`s left the reserve empty 56 times, and whoever asked then waited for up to a period
(16 ms). Not measured on a real processor.

**Who can do it.** Only who has an opener's way in: the root task and the loader. `Get`, `LetGo`
and `Held`, which are all that a cell's own way in allows, hand nothing over and are answered by a
plain `ReplyRecv` already. A cell reaches `Open` and `Allow` only by asking the loader for cells.

**The change.** The answer with its capability goes by the same `ReplyRecv` as every other. That
trap ends when the next request is there, on the time of the one who asks, and its marks say what
became of the answer before (`CAPS_KEPT`, `ANSWER_LOST`; with neither, and no error, it went whole;
with an error, `REPLIED` says it went). The manager then does, in this order:

1. copy the request out of the registers;
2. settle the answer before, exactly as today: nothing if it was taken; else the chunk goes
   back to the account's row, or the account nobody heard of is ended;
3. handle the request.

`Nobody` and `hand_over` are no longer used by the manager. The root task keeps them: it runs on
its own time.

**What holds.**

- *Nobody sees the state in between.* Everything that reads the books is a request, and step 2
  is before each. A fault report or a notification, which is no request, settles too.
- *An error of the receive settles as well*, by its marks, and before the receive is made again:
  the marks come once.
- *One answer at most is ever left to settle* (`Manager::unsettled`). Until it is, `Open`, `Allow`,
  `Space` and `Close` say `Later`; what a cell asks for goes on.
- *Settling that the kernel puts off goes on with the next request,* whoever makes it, where it
  stopped. The request it was tried with is not lost.
- *The payer's time may end in the middle:* the manager's thread goes on where it is, on its
  reserve. Nothing is started again.
- *What waits for long.* With no next caller the chunk nobody took stays in the hand-over slot,
  and an account keeps its row and its promise. Both are accounted to the opener that asked, never
  to free memory.

**The price.** Whoever comes next pays for settling the answer before: nothing where it was taken
(the ordinary case), one `Delete` for a chunk, a `Delete` and two steps for an account. With a
kernel that puts things off it is never more than `SETTLE_CALLS`, 11 calls with the yields between.
A test holds each settling of its runs against that, and comes to it. An opener that names no place
for what it asks for can make each next caller pay that, and no more: there is no queue of them.

**What stays.** A caller whose own time ends in the middle of a request is finished on the reserve. A
cell with a tiny budget can do that on purpose, once per period without anybody waiting and
twice with (scheduler note §15). That is the rule C-L-3 and not changed here.

**Checked on the host.** The marks to the outcomes, with an error of the receive and with something
heard. The model test settles with the *next* request, so that every pair of an answer not taken
and what follows it comes up. Settling that is put off for whole requests, and in the middle of an
account. 15 planted faults, all found: not settled, taken and not taken exchanged, the marks beside
an error passed over, forgotten when put off, handing over around it, tried for too long.

**Checked on a boot** (143 checks in all), in the software machine:

| check | before | now |
|---|---|---|
| `a-row-of-chunks-uses-no-reserve`: how often the reserve ran out over a row of all chunks (321) | 56 | 0 |
| `a-row-of-calls-waits-for-no-period`: the longest of 25 accounts opened and ended, with a reserve whose period is 128 million counts | 119 million | 1.0 to 2.3 million |
| `who-takes-nothing-holds-nobody-up`: the root task's longest call beside a cell that opens accounts without a place for them, same reserve | 125 million | 1.6 to 1.9 million |

For the third, the same call with nobody else there takes 0.7 to 2.8 million at the longest, so what
the hostile cell adds is within the machine's noise. The root task is above that cell there: between
equals a call also waits for the other's turns, which is the scheduler's doing and not the manager's.
The "before" of the last two rows is from the old way put back on purpose, and all three checks fail
with it. With settling left out `account-not-taken-is-not-there` fails and the tour stops.

`a-row-of-calls-waits-for-no-period` stands where `served-when-its-time-ran-out` was (§12): a row of
calls does not run the reserve out any more. A reserve that did run out, and who waits then, is still
in `two-cut-callers-wait-a-period`.

**Not checked:** a real processor.
