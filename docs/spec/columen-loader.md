# The loader cell

Slice 4 of [columen-cells.md](columen-cells.md) §9, after the memory manager. A design note:
nothing here is built. The reviewer's R2 (§8 there) decided that the loader is a cell of its
own and not a library in the root task.

## 1. What it is

A cell that is handed a program file, and starts it as a new cell. It reads the file, which
is input from outside, and it vouches for code. Both are kept out of the root task, which
reads no file format and is the critical set.

In this first form its one client is the root task, and later the supervisor. Whoever asks
is called the **asker**.

Not in this slice: signatures and the verifier (§7, L1), layout at random addresses, code
frames shared between cells, more than one thread at the start, starting a cell again when
it faults (the supervisor's), files from the store.

## 2. What it holds

| capability | rights | for |
|---|---|---|
| the memory manager | an opener's way of its own number | an account for each cell, and its end. It reaches the accounts it opened and no others |
| the `ExecGrant` | a plain copy: `Endorse`, no `Bind`, not to be passed on | a ticket for each frame of code it made |
| the trap page | read | to map it into each cell |
| its endpoint | receive | to serve |
| its CNode and a piece of memory | read and write; owner's | its own window, tables, and one slot for each cell |
| the root task's endpoint | the way every cell has | its own faults, and that it is ready |

**It does not hold** the right to give time, any memory of a cell but through that cell's
account, or a way to a cell it started. It never calls the root task after it is ready
(memory manager note §12).

**What a broken loader can do:** run code of its choice in the cells it starts, with what
their askers handed over for them, and spoil its own accounts. It can't reach a cell
somebody else started, take time nobody gave, or take more memory than nobody else was
promised.

## 3. Whose is what

- **Memory.** The loader opens an account with the limit the asker names, and asks for
  allowance chunks. Everything of the cell is made from them: the CNode, address space,
  thread, frames, page tables, and the CNode the loader keeps its parts in. The cell pays
  for itself, and the loader for nothing.
- **Its end is the account's end.** `Close` at the memory manager takes back every chunk,
  and with them the thread, the mappings and the loader's own names for the parts. The
  loader keeps no second list of what to undo. Half a cell ends the same way.
- **Tickets** hang under the loader's copy of the grant, in the CNode of the cell's parts,
  so they go with it. Revoking the root task's grant above the loader ends every one.
- **Time.** The asker hands over a `SchedContext` that is configured already, and the loader
  binds it, or sets it as a reserve. So the loader needs no `SchedControl`, which could take
  all time of every core.
- **Faults.** The asker hands over the endpoint the cell's faults go to, with the badge the
  asker chose. The loader hears of none.

## 4. The interface

The asker's badge says who asks. A cell belongs to the asker that began it. Numbers are not
used again.

| call | with | answer |
|---|---|---|
| `Begin` | the limit in chunks, the sizes of its CNode and stack | the cell's number |
| `Image` | a cell, a sealed frame, how many of its bytes count | |
| `Give` | a cell, what it is for (`Given`), a number, a capability | |
| `Start` | a cell, its time, its parent's endpoint; whether the time is a reserve | |
| `Step` | a cell | how much is left to do, nought when it runs |
| `End` | a cell | how much is left to take back, nought when it is gone |
| `State` | | cells, and chunks in their accounts |

- **The file comes in sealed frames**, at most eight of up to 2 MiB, in the order of the
  file. Only a sealed frame is taken: what was checked is then what is used, and nobody can
  change it in between. A plain copy of a frame does not show whether it is sealed, but the
  kernel makes a ticket for a sealed frame only (`Endorse`, `NotSealed`). So the loader makes
  one and deletes it at once (L3).
- **The start record** is written by the loader from what `Give` said. A name the cell was
  not given is not in it. The cell gets no capability to its own thread, address space or
  CNode, and none to memory but its account, if the asker says that it has one.
- **The work of one call is bounded**, since one thread serves everybody. `Start` checks
  the whole file before anything is made. `Step` then copies at most 1 MiB. Whoever wants a
  cell pays for all of it, because the loader runs on the caller's time.
- **An error ends the cell.** After any refusal in `Start` or `Step` the only thing left to
  ask is `End`, so no half cell can be gone on with.
- One answer for everything that is not the asker's: `Refused`.

## 5. The file

The reader is `columen_hal::elf`, which the boot loader reads the kernel with: at most eight
segments, no segment both written and run, none beyond the room for programs, none that
overlap, an entry inside code. It has no unsafe code and was tested against damaged files.

What is new is reading through frames that are mapped in the loader. That takes one unsafe
block in the runtime: a slice over frames that are sealed and mapped for as long as the slice
is used.

**Copying** is `columen/cells/place`, as in the root task: a fresh frame, written through a
window, unmapped, sealed unless it is written, vouched for if it is code, mapped in the cell.

`Making` (root task) is most of what is needed and moves to a crate both use. The two differ
in who keeps the shares and tickets: the root task's ledger, or the cell's parts. That is a
trait with two implementations, and not a flag.

## 6. How it starts and how it is checked

The root task starts it second, as it started the memory manager, from an image linked in,
passive on a reserve. The root task's other cells then come from the loader, and what it
still starts by itself is these two.

- **On a host**, over a small kernel: random calls by several askers, nonsense among them,
  with calls put off and accounts at their limits. After each: a cell's parts are all in its
  own chunks; every frame of code is sealed and has one ticket; nothing is mapped both to be
  written and run; when every cell has ended, the memory manager's books and the loader's
  slots are as they were.
- **Damaged files**: every header field at its edges, and files cut short at every length up
  to the first segment. Each is refused before anything is made.
- **On a boot**: the probe started by the loader finds what it finds when the root task
  starts it; what is in its CNode is what it was given and no more (the root task looks at
  every slot); a cell ended while it runs; one that faults is heard of by its asker; a file
  with a segment that is written and run is refused; a frame that is not sealed is refused;
  300 cells begun and ended leave the memory manager's state as it was; when the loader
  stops, the cells it started run on, and the root task ends them through its own way to the
  memory manager.
- Planted faults for each, with an unchanged copy that must pass.

## 7. Questions for the reviewer

- **L1. No signature yet.** The loader vouches for whatever its askers hand it, and the
  asker is the root task, whose images are linked in. Until there is a verifier the right to
  call the loader is the right to run code. Is it enough that only the root task has that
  way, or should the loader compare a hash against a list from its start already?
- **L2. Time from the asker** as a configured `SchedContext`. Is there a way for an asker to
  use it on the loader afterwards, by configuring or unbinding it while the cell runs, that
  does more than stop its own cell?
- **L3. A ticket as the proof that a frame is sealed** (§4). For the moment it exists it
  names a frame of data. It is in the loader's own CNode and is not mapped with. Do you see
  harm in it, or a better question to ask the kernel?
- **L4. The way to the memory manager.** The loader waits for the memory manager, on time its
  own caller lent it. If that time ends in the middle, both have a reserve. Is there an order
  in which one of them is left holding a caller for good?
- **L5. `columen_hal` in a cell.** Only `elf` is wanted. I would ask the kernel thread to put
  it in a crate of its own, so that a cell does not link code for the kernel's hardware.

## 8. Order of building

1. `Making` out of the root task, no change in what it does; the smoke run stays as it is.
2. The loader's logic as a library with its model test and the damaged files.
3. Its program, its start by the root task, the boot checks.
