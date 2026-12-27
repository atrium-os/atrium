# The memory manager on Columen: its first small form

Status: design note, 2026-12-27, not reviewed, nothing built. Slice 3 of
[columen-cells.md](columen-cells.md) §9. What it grows into is
[the system above Columen](atrium-microkernel-system.md) §4, which stands as written.

## 1. What it is, and what it is not yet

A cell that owns the machine's data memory. The root task hands it nearly everything,
and from then on memory is given to a cell, charged to it and taken back in one place.

In this form: a cell's memory for its own kernel objects (its allowance), ordinary
pages mapped into its address space on request, a limit for each cell, and taking all
of it back when the cell ends.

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
There can be at most 16,383 page chunks (one slot of its root CNode each), 32 GiB; more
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
