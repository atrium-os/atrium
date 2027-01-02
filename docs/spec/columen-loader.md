# The loader cell

Slice 4 of [columen-cells.md](columen-cells.md) §9, after the memory manager. A design note
with the changes of its review (§9). Steps 1 and 2 of §8 are built (§8a, §8b); where building it
changed the design, the sections below say what is so now, and §8b why. The reviewer's R2 (§8
there) decided that the loader is a cell of its own and not a library in the root task.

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
- **Time.** The asker gives the loader a copy of a `SchedContext` that is configured already, and
  the loader binds it, or sets it as a reserve. The asker may keep its own or delete it; with
  one it can stop its own cell and do nothing else. So the loader needs no `SchedControl`, which could take
  all time of every core.
- **Faults.** The asker hands over the endpoint the cell's faults go to, with the badge the
  asker chose. The loader hears of none.

## 4. The interface

The asker's badge says who asks; nought is nobody. A cell belongs to the asker that began it,
which also chose its number: two askers can use the same one for two cells. So an asker always
knows what to end, also when it did not hear the answer to `Begin`.

| call | with | answer |
|---|---|---|
| `Begin` | a number, the file's length and its hash, which has to be on the list and is what the bytes are held against at the end ([programs from the store](columen-store-programs.md) §2), the limit in chunks, the sizes of its CNode and stack, whether it gets a way to its account | the numbers of its two accounts, the cell's and the copy's |
| `File` | a cell, how many bytes went before, the next bytes: at most 1904 in one message | how much of it is still to come |
| `Give` | a cell, what it is for (`Given`), a number, an endpoint, a notification or a frame that is shared; or nothing, for a chunk of its account | |
| `Start` | a cell, whether the time is a reserve; its time and its parent's endpoint | how much is left to do |
| `Step` | a cell | how much is left to do, nought when it runs |
| `End` | a cell | how much is left to take back, nought when it is gone or was not there |
| `State` | | how many cells the asker has, for how many there is room, and how many of the asker's failed or are being ended |
| `Retime` | a cell that runs, a time | |
| `Open` | an asker, a cell of theirs, the number of its account, what is to come (`Given`), a hash; the root task alone | the slot, and a capability to write to the cell's CNode |

- **The file comes in messages**, and the loader writes it into frames that only it can write.
  Nothing of the asker's is ever mapped in the loader: an asker can take a frame back at any
  time, and the loader would fault on it while it reads, for everybody. What was checked is
  what is used. The copy is in an account of its own, opened beside the cell's and closed just
  before the cell runs. It needs as much as the file while the cell is being built. The most is
  16 MiB, about 8,800 messages.
- **What comes with a message** is at most two capabilities, to an endpoint, a notification or a
  `SchedContext`, without the owner's right. The kernel refuses the rest for the loader. So
  deleting what was not asked for is one short step, whatever the asker made of it.
- **The start record** is written by the loader from what `Give` said, through its
  window, and unmapped from the loader before the thread is resumed: the program relies on
  nobody changing it. A name the cell was
  not given is not in it. The cell gets no capability to its own thread, address space or
  CNode, and none to memory but its account, if the asker says that it has one.
- **The work of one call is bounded**, since one thread serves everybody: a call copies,
  hashes or places at most 256 KiB, and a frame more. Whoever wants a cell pays for all of it, because the
  loader runs on the caller's time.
- **The caller's time can end in the middle, or be taken away.** `Unbind` on a
  `SchedContext` that is lent takes it back at once, so any asker can do this whenever it
  likes. The loader then goes on, on its reserve, to the end of the call or to its next call to
  the memory manager, and its answer goes to nobody. That call is refused (`NotConfigured`): a
  reserve is never lent, and the memory manager has no time while it waits (kernel spec §6.2b). So
  the reserve is sized for one step of 256 KiB, and every place where a call can end, or fail, leaves
  a cell that `End` takes away, on the time of whoever asks for that.
- **An error ends the cell.** After any answer but `Done` and `Refused` the only thing left to
  ask is `End`, so no half cell can be gone on with. That holds for `Begin` too. The one exception is a
  `Retime` that failed: the cell runs on, perhaps without time, and the call can be made again.
- **A half cell is taken back by its asker's next calls.** Every call first does one step of `End` for
  a cell of the same asker that failed, unless it is the one the call names, on the time of that call. An
  asker whose time was taken in the middle does not always know what it left, and what it
  left holds chunks (the reviewer's finding, 2026-12-27). `State` asked until its third number
  is nought takes back all of it. So a `Step` that was cut short costs the cell: it cannot be gone on
  with, and the asker begins it again. Two threads of one asker do not get in each other's way:
  `End` says `Done` whichever of them ended the cell. For the same reason `End` of a cell that is not there is `Done`.
- **`Retime` gives a cell that runs another time** in place of what it has, or had (a first reserve goes beside its time, which whoever gave that ends): only the loader
  holds the cell's thread, and a time that came from a scheduler goes when that is started again
  (columen-scheduler.md §13). It needs nothing from the memory manager, so it ends on the loader's reserve
  if the caller's time is taken in the middle. One thing the loader cannot do: if its capability to the
  old time was revoked while that is still bound, it has nothing to unbind it with, and `Retime` fails with
  `AlreadyMapped`. Whoever has that time unbinds it and asks again. The scheduler's `End` unbinds what
  it takes back, and a context that is destroyed is unbound, so neither leads there. **Checked on a boot** (`other-time-though-cut-short`): 16 calls
  cut short, the cell never counts as failed, and has its part of the core at the end.
  Thirteen planted faults in this and the step before it, all found by the host tests.
- **`Open` is a way into a cell that does not run yet,** for what the loader must never hold: the device box
  (columen-devices.md §11). It is the only call that names a cell of somebody else's, and only the root task's badge (1)
  may make it. It is refused unless that cell has the whole of the file with that hash, and the number of its account is
  the one named, so it can't be meant for one cell and reach the next with the same number. Asked again it names the same slot.
  Whatever the asker gives after that goes to other slots.
- **`Give` can say `Space`:** the cell gets a capability to its own address space, to map frames that it comes by itself.
  Refused together with a way to its account, since the memory manager maps in that space and has to know all that is there.
- **`Refused` means that nothing changed,** but for that step of a cell that had failed. It is the one answer for everything that is not the
  asker's, not the next thing to do, or out of range, and for a `Begin` when there is no room
  for another cell.

## 5. The file

The reader is `columen_elf`, which the boot loader reads the kernel with: at most eight
segments, no segment both written and run, none beyond the room for programs, none that
overlap, an entry inside code. It has no unsafe code and was tested against damaged files.

**It must be on the list.** The loader hashes its copy (SHA-256) and refuses a file whose hash
is not on a list it is built with. The build makes the list from the programs of the image, as
the boot loader's build writes down the hash of the kernel. So a second asker can start those
programs and no others, and a new program is a change to the list. The verifier's manifests
take its place later. The kernel and the cells use no
crate from outside, so the hash is a small crate of our
own, checked against the published test vectors and against the build host's tool.

The headers have to be in the file's first page.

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

- **Done** (2026-12-28, `columen/elf`): the file reader `columen_hal::elf` in a crate of its own, so that a cell does not link code
  for the kernel's hardware.
- A fault endpoint that the thread holds itself (the reviewer's C-F-5). **Done** (2026-12-27): the
  thread keeps a copy, made from slot `PARENT` of the cell's CNode when the thread is put together,
  and what the cell does to that slot later changes nothing. The slot stays, because it is also the
  cell's way to call its parent: the memory manager and the loader say there that they are ready. A
  cell that has nothing to say may delete it.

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

## 8b. Step 2 as built

2026-12-27. `columen/cells/sha256` (no unsafe code, fed a piece at a time), and
`columen/cells/loader` with everything but its program. New in the runtime: `sheets.rs`, frames
that are mapped one at a time in the window while a piece of them is copied. So no address of
the loader's is ever one of the file's for longer than a copy takes, and the slice over the
mapped copy that §5 had is not needed. Two unsafe blocks for the copy, one for the slice it
reads from.

**What changed against the reviewed note, and why:**

| was | is | because |
|---|---|---|
| `File` takes a frame of the asker's | the bytes, in the message | the asker can take the frame back while the loader reads it. The fault would stop the only loader. It could also name a smaller frame than it says |
| the loader numbers the cells | the asker does | an answer to `Begin` that is lost would leave a cell nobody can name |
| any capability can be given | three kinds, no owner's right | deleting the last capability to a large CNode or to untyped memory is work without a bound of the loader's |
| `Give` hands over memory | the loader takes a chunk from the cell's account | the same |

**A cell's slots.** The loader's root CNode has 16 for each cell: its CNode, its parts, its
file's sheets, the first chunk of its account and those of its file. All of them are made from
the two accounts, so they are empty when these are closed; the test looks after every request.

**What a cell is given** is 30 things at most, and no more than its own slots hold: the start
record names 32 here, and two of these are the loader's. It was 14 until the network filter,
which has two for each lane, had five of them.

**How many chunks a program needs** is worked out from its headers before anything is placed,
as an upper bound, and asked for one a time. `Limit` is the answer to a file that needs more than
16, or more slots than the 1,024 for its parts.

**Tests.** The host test runs the real memory manager behind the loader. The small kernel of the
manager's test is a crate now (`columen/cells/small`), and learned sealing, tickets and
threads; what a cell must never ask for is an assertion in it (a sealed frame written, an
unsealed one run, a ticket used twice).
- Two askers at random with four cells, with calls put off and accounts too small. When a cell
  runs, every byte of every page, what may be done with it, the start record and every slot of
  its CNode are held against the file and what was given; no page of it is mapped anywhere else.
- Nonsense in every state: 40 requests, after which nothing has changed.
- Each trap of a cell's whole life fails once, with each of three errors, and each call to the
  memory manager is once not heard and once heard with its answer lost. `End` leaves the
  manager's books as they were and no slot full.
- Damaged files: every header field at five values, every length up to the first segment, headers
  beyond the first page. One bit changed anywhere.
- 60 random programs of up to 8 segments; the longest file.

It found one fault of the loader's: where a segment goes on in memory beyond its bytes in the
file, it read nothing from beyond the file's end, which the window refuses.

**Left for later:** an asker that goes away without ending its cells leaves its rows full. The root
task can take the memory back, but a row is free only when its asker says `End`. With the
supervisor there will be somebody to say it for another.

## 8c. Step 3 as built

2026-12-27. The loader is a program (`loader/src/main.rs`), and the root task starts it as
cell 2, after the memory manager and before anything else. `loader/src/client.rs` is what an
asker uses: a call for each row of §4, and `STEPS`, how often it asks at most.

**What it is given**, each by a kind of its own in the start record, so that nothing is known by
its slot's number: its CNode, 64 KiB for what it makes itself, the endpoint it serves, an
opener's way to the memory manager, its address space (for its window), the right to make code
runnable, the trap page, how long it waits for the memory manager (a second), and its free
slots. Two kinds are new for all cells, the address space and the patience, and two are for the
loader alone. `Started::own_space` gives the window once; it lies at an address of its own above the
stack, and that nothing the root task or the loader places reaches it is checked when it is built.

**The list.** The build hashes the files that `COLUMEN_LOADER_FILES` names, and without that
variable the program does not build. The image to run has an empty list, because its root task
loads nothing yet. The test image has two files: the probe, and the probe with its first segment
marked to be written and run, so that what refuses that one is the reader and not the list. The smoke script holds
the hashes in both programs against `sha256sum`.

**What changed against the reviewed note:**

| was | is | because |
|---|---|---|
| `Begin` answers nothing | the numbers of the cell's two accounts | when the loader stops, the root task ends the cell through the memory manager and has to name them |
| the asker's time is moved to the loader | a copy goes with `Start` | a `Start` that is refused or fails leaves the asker with its own, and whether it keeps one is for it to decide: it can only stop its own cell (L2) |

**On a boot** (14 checks of the root task, and one of the hashes): those of §6, with the slots of a loaded cell's
CNode looked at one by one by the cell itself. The memory manager's books are compared before
and after each.

**Planted faults**, each a boot of its own beside an unchanged copy that passed: 18 of 18 found, in
what the loader is given, its list, the order of its accounts, what `End` leaves behind, the
window laid over the stack, a second way to the parent in the cell's CNode, and a list with wrong
hashes. A window at another free address is no fault, and passes.

**The review of steps 2 and 3** (2026-12-27, nothing Medium), and what came of it:

- *A file that covers what the cell has beside its program* (stack, buffer, record, trap page,
  window) is refused with `NotAllowed` as soon as its last part is there. The reader's room for
  segments ends at `ROOM.1`, far below all of them; that it does is checked when the loader is
  built, and the test has a file for the stack, the trap page and the window, and one over all.
- *The limit of slots for a cell's parts* is never the first to be met with 16 chunks at most. A
  test holds it to where there may be more, and the planted fault that went unseen (step 2) is
  found by it.
- *An asker that goes away* leaves its rows full until somebody says `End` for it. That is the
  supervisor's job, when there is one.
- *Time taken back in the middle of a call* (L2) is what the kernel does (`unbind_sched`, kernel
  spec §6.2): the loader goes on on its reserve, to the end of the step.
  **Checked on a boot** (`time-taken-in-the-middle`): a cell begins, fills and ends another through
  the loader over and over, and the root task takes its time away at ever other moments, asks the
  loader something itself, and gives the time back. It ends when 16 calls were cut short, and one of each kind was not: each ended
  with `Cancelled`, the loader answered the root task every time, and at the end every row and every
  chunk is back. This showed that a step which needs the memory manager cannot finish on the reserve,
  which §4 had wrong; the cell can then only be ended, and is.

**Its reserve is measured, in the software machine only.** A program of 1 MiB was started, and the
longest `Step` took 17.4, 18.2 and 18.4 million counts in three boots (18 ms). That is more than the memory manager's
budget of 1 million, so an aborted step would have gone on over some twenty of its periods, with
every other asker waiting. The loader has its own now: 2^25 counts (34 million) in 2^28, the
same eighth of a core, and one step fits in it at once. Set again from a real
processor on 2026-12-27: 2 ms in 16 (columen-scheduler.md §15).

## 9. The review of this note

Nothing of the design falls. What changed by it:

| question | answer | taken |
|---|---|---|
| L1, no signature yet | a list of hashes from the start, or the right to call the loader quietly becomes the right to run code when a second asker comes | §5 |
| L2, time from the asker | for the cell's own time it can only stop its own cell. The time it lends is the lever: the kernel takes it back in the middle of a call (`unbind_sched`, kernel spec §6.2) | §3, §4 |
| L3, a ticket as the proof that a frame is sealed | works, but leaves a ticket on data if the loader stops in between. Better to copy first and check the copy | §4 |
| L4, waiting for the memory manager | no cycle, since the manager never calls the loader. The danger is a cell left half done | §4, §6 |
| L5, `columen_hal` in a cell | `elf` is its own crate since 2026-12-28 | §7 |
