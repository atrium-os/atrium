# The loader cell

Slice 4 of [columen-cells.md](columen-cells.md) §9, after the memory manager. A design note:
nothing here is built. It has the changes of its review (§9). The reviewer's R2 (§8 there) decided that the loader is a cell of its
own and not a library in the root task.

## 1. What it is

A cell that is handed a program file, and starts it as a new cell. It reads the file, which
is input from outside, and it vouches for code. Both are kept out of the root task, which
reads no file format and is the critical set.

In this first form its one client is the root task, and later the supervisor. Whoever asks
is called the **asker**.

Not in this slice: signatures and the verifier (a list of hashes stands in, §5), layout at random addresses, code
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
somebody else started, take time nobody gave, or take memory that was promised to somebody. It is the only
loader, so it can refuse everybody. The root task can still end every cell, through its own
way to the memory manager.

## 3. Whose is what

- **Memory.** The loader opens an account with the limit the asker names, and asks for
  allowance chunks. Everything of the cell is made from them: the CNode, address space,
  thread, frames, page tables, and the CNode the loader keeps its parts in. The cell pays
  for itself, and the loader for nothing.
- **Its end is the account's end.** `Close` at the memory manager takes back every chunk,
  and with them the thread, the mappings and the loader's own names for the parts. The
  loader keeps no second list of what to undo. Half a cell ends the same way.
- **Tickets** hang under the loader's copy of the grant, in the CNode of the cell's parts,
  so they go with it. One that was somewhere else and outlived its frame would vouch for
  nothing: a ticket names the frame by its birth (memory manager note §9.1, C-MM-1). Revoking the root task's grant above the loader ends every one.
- **Time.** The asker moves a `SchedContext` to the loader that is configured already, and the
  loader binds it, or sets it as a reserve. The asker keeps what it was made from and no
  working copy; with one it could stop its own cell and do nothing else. So the loader needs no `SchedControl`, which could take
  all time of every core.
- **Faults.** The asker hands over the endpoint the cell's faults go to, with the badge the
  asker chose. The loader hears of none.

## 4. The interface

The asker's badge says who asks. A cell belongs to the asker that began it. Numbers are not
used again.

| call | with | answer |
|---|---|---|
| `Begin` | the limit in chunks, the sizes of its CNode and stack | the cell's number |
| `File` | a cell, a frame, how many of its bytes count | how much of it is left to copy |
| `Give` | a cell, what it is for (`Given`), a number, a capability | |
| `Start` | a cell, its time, its parent's endpoint; whether the time is a reserve | |
| `Step` | a cell | how much is left to do, nought when it runs |
| `End` | a cell | how much is left to take back, nought when it is gone |
| `State` | | cells, and chunks in their accounts |

- **The loader works on its own copy of the file.** The asker's frames are read once, into
  frames only the loader can write, and never looked at again. So it does not matter whether
  the asker still writes to them, and what was checked is what is used. The copy is in an
  account of its own, opened beside the cell's and closed when the cell runs. It needs as much
  as the file while the cell is being built. The most is 16 MiB.
- **The start record** is written by the loader from what `Give` said, through its
  window, and unmapped from the loader before the thread is resumed: the program relies on
  nobody changing it. A name the cell was
  not given is not in it. The cell gets no capability to its own thread, address space or
  CNode, and none to memory but its account, if the asker says that it has one.
- **The work of one call is bounded**, since one thread serves everybody: a call copies,
  hashes or places at most 256 KiB. Whoever wants a cell pays for all of it, because the
  loader runs on the caller's time.
- **The caller's time can end in the middle, or be taken away.** `Unbind` on a
  `SchedContext` that is lent takes it back at once, so any asker can do this whenever it
  likes. The loader then goes on, on its reserve, to the end of the call, and its answer goes
  to nobody. So the reserve is sized for one step of 256 KiB, every call to the memory
  manager has a deadline, and every place where a call can end leaves a cell that `End` takes
  away.
- **An error ends the cell.** After any refusal in `Start` or `Step` the only thing left to
  ask is `End`, so no half cell can be gone on with.
- One answer for everything that is not the asker's, and for a `Begin` when there is no slot
  for another cell: `Refused`.

## 5. The file

The reader is `columen_hal::elf`, which the boot loader reads the kernel with: at most eight
segments, no segment both written and run, none beyond the room for programs, none that
overlap, an entry inside code. It has no unsafe code and was tested against damaged files.

**It must be on the list.** The loader hashes its copy (SHA-256) and refuses a file whose hash
is not on a list it is built with. The build makes the list from the programs of the image, as
the boot loader's build writes down the hash of the kernel. So a second asker can start those
programs and no others, and a new program is a change to the list. The verifier's manifests
take its place later. The kernel and the cells use no
crate from outside, so the hash is a small crate of our
own, checked against the published test vectors and against the build host's tool.

What is new is reading the copy, which is mapped in the loader. That takes one unsafe block in
the runtime: a slice over frames that nothing writes to any more.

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
  own chunks; every frame of code is sealed and has one ticket; the start record is not mapped in the
  loader when the thread is resumed; nothing is mapped both to be
  written and run; when every cell has ended, the memory manager's books and the loader's
  slots are as they were.
- **Where time ends**: the caller goes away at each question the loader asks in `Begin`,
  `File`, `Start` and `Step`, one run for each. `End` then leaves the memory manager's books as
  they were.
- **Full**: `Begin` until there is no slot, then one ends and one more begins.
- **Damaged files**: every header field at its edges, and files cut short at every length up
  to the first segment. Each is refused before anything is made.
- **On a boot**: the probe started by the loader finds what it finds when the root task
  starts it; what is in its CNode is what it was given and no more (the root task looks at
  every slot); a cell ended while it runs; one that faults is heard of by its asker; a file
  with a segment that is written and run is refused; a file with one bit changed is refused;
  300 cells begun and ended leave the memory manager's state as it was; when the loader
  stops, the cells it started run on, and the root task ends them through its own way to the
  memory manager.
- Planted faults for each, with an unchanged copy that must pass.

## 7. Asked of the kernel thread

- The file reader `columen_hal::elf` in a crate of its own, so that a cell does not link code
  for the kernel's hardware.
- A fault endpoint that the thread holds itself (the reviewer's C-F-5). The loader keeps the
  way to the root task only for its faults, as the memory manager does.

## 8. Order of building

1. `Making` out of the root task, no change in what it does; the smoke run stays as it is.
2. The hash, and the loader's logic as a library with its model test and the damaged files.
3. Its program, its start by the root task, the boot checks.

## 8a. Step 1 as built

2026-12-27. `Making` is in `columen/cells/place` (`making.rs`), with no unsafe code and no
notion of a ledger, of time or of the root task. What differs between builders is the trait
`Shares`: a capability to a frame for this cell, and a ticket. The root task's is a view of
its ledger (`starting::Ledger`); the loader's will put both in the cell's parts. The thread
gets a `SchedContext` that somebody configured, as §3 wants it. The root task does what it did:
the same tests, and smoke 98 of 98.

## 9. The review of this note

Nothing of the design falls. What changed by it:

| question | answer | taken |
|---|---|---|
| L1, no signature yet | a list of hashes from the start, or the right to call the loader quietly becomes the right to run code when a second asker comes | §5 |
| L2, time from the asker | for the cell's own time it can only stop its own cell. The time it lends is the lever: the kernel takes it back in the middle of a call (`unbind_sched`, kernel spec §6.2) | §3, §4 |
| L3, a ticket as the proof that a frame is sealed | works, but leaves a ticket on data if the loader stops in between. Better to copy first and check the copy | §4 |
| L4, waiting for the memory manager | no cycle, since the manager never calls the loader. The danger is a cell left half done | §4, §6 |
| L5, `columen_hal` in a cell | ask for `elf` as its own crate | §7 |
