# The scheduler cell

Design note, 2026-12-27; reviewed the same day before any code (§11). Shankar agreed the direction the same day:
Laminar's style, the policy in a cell, audio and the compositor first, and a measurement before
anything for ordinary programs goes into the kernel. Background: the kernel's budgets (kernel spec
§8.2), Laminar's classes ([federation notes](atrium-scheduler-federation.md) §1.1, §3).

## 1. What it is

The kernel enforces, the cell decides. A thread runs only while its `SchedContext` has budget in the
current period; `SchedControl.Configure` is the only way time gets into one. After the start the
scheduler cell is who uses it. It is in no wake-up and no switch: if it stops, everything that has
time goes on with what it has, and only new wishes go unanswered.

It does not guess. Laminar's rule stays: a program that needs time by a deadline says so through a
service that is allowed to, and all others share.

## 2. What the kernel has today, and what follows

Each core has one queue. Threads with budget left take turns in it, and there are no priorities.
So a budget is a **ceiling, not a guarantee**: a thread that becomes ready waits for all that are in
front of it, each until its budget ends or it waits. The longest wait is the sum of what those can
still use, whatever the class of the thread.

The kernel thread's proposal for priorities, to be reviewed there: 64 levels, on the thread, round
robin within a level, a higher one takes the core at once, no change of level by a lend.

So this is built in two stages, and the first promises less:

- **Stage 1, budgets only.** The books, the classes, each asker's most, and the way of a cell's time
  from the scheduler through the loader. A deadline class gets its part of a core and **no
  promise**, and the answer to `Ask` says so, so that nobody builds on a bound that is not there.
- **Stage 2, with priorities.** Deadline classes are above the rest, and the bound comes from their
  own class alone.

## 3. Classes

| class | who | budget and period | level (stage 2) |
|---|---|---|---|
| **deadline** | what an audio or compositor service vouches for | what is asked, if it is admitted; at the end of the budget the thread waits for the next period | above all others, the shorter period the higher |
| **shared** | every program that says nothing | the budget is the period: a slice, then the back of the queue. It is never held off an idle core | one level |
| **background** | what may be late | as shared, a short slice | the lowest |

**Shares without a picker in the kernel.** Among threads of one level that always have work, round
robin gives each a part in proportion to its slice. A weight can therefore be the length of the
slice. That is coarser than Laminar in three ways: a thread that sleeps gets no credit for it; a
short wait depends on how many others are ready and not on what the thread has used; and weight
and waiting are tied together, since a thread with a large weight has a long slice, and everybody
else on that core waits for it. The last is the real cost, and §8's second load is what shows it. Whether that
is good enough is the question of §8.

At most 75 of 100 parts of a core go to deadlines, as in Laminar, and the reserves of the memory
manager and the loader (an eighth each) count against the rest.

## 4. Whose is what

- **`SchedContext`s are the scheduler's.** It makes a fixed number at its start, from memory of its
  own, and gives an asker a copy without the owner's right. So what it has given out is what its
  books say: nobody can destroy one behind its back, or keep one after `End`, which revokes every
  copy and takes the time out.
- **An asker is a badge**, as for the memory manager and the loader. The badge says which classes it
  may ask for and is made by whoever hands out the way. How many
  contexts and how much of a core an asker may have at most are numbers the root task sets for it, or
  one asker could take every row; later the program's manifest says it.
- **A cell's time.** Whoever starts a cell asks the scheduler for time and gives the copy to the
  loader with `Start`. The loader does not change.
- **The root task** starts the memory manager, the loader and the scheduler by itself, with fixed
  words, and tells the scheduler what they have. It keeps the first `SchedControl`, since a
  scheduler that stopped can only be started again with it. That it uses it for nothing else is a
  rule of the types: once the scheduler runs, what holds it has one method, to start the scheduler
  again.

- **A server's level** (stage 2). A lend carries time and no level. So a passive server's thread
  is started at a level at least as high as that of the highest class it serves, or an audio thread
  that calls the memory manager waits behind every busy shared thread. What a server does for a deadline client
  is on that client's budget, so whoever asks for the budget has to count its calls in it.

## 5. The interface

| call | with | answer |
|---|---|---|
| `Ask` | a number of the asker's choice, a class, budget and period in counts, a core or any | the core, whether there is a promise (never in stage 1), and a copy of the `SchedContext` |
| `Change` | the number, budget and period | whether there is a promise; refused with nothing changed if it does not fit |
| `End` | the number | how much is left to take back, nought when it is gone |
| `State` | | the asker's part of each core, and what is free |

The rules are the loader's: the asker names its own things, so an answer that is lost leaves
nothing nobody can name; `Refused` means nothing changed; one call does a bounded amount of work;
it runs on its caller's time, with a reserve for what a caller that goes away leaves half done.

`Change` that makes one smaller takes effect in the kernel first and in the books after; one that
makes it larger, the other way round. So the books never say less than what is out.

## 6. Admission

All in whole numbers, over a fixed number of rows, with every loop bounded.

A deadline thread with budget `C` and period `T` is admitted if, for every deadline thread of that
core with the new one included, the longest time **from the moment it becomes ready to the moment
its budget is used** is no longer than its period. The kernel's own periods say nothing about that
moment: one starts when the thread next runs, not when it became ready (kernel spec §8.2, point 4),
so a thread that has waited still "has its budget in its period" and is late. In stage 2 it is
the usual analysis of fixed priorities, with what is added for this kernel:

- a thread can use the end of one budget and the start of the next back to back, so each higher
  thread counts for one budget more than its period says. That covers a start that is late by up
  to `T - C`;
- a constant, to be measured on a real processor: the longest hold of the kernel's lock, the
  lateness of the timer, and the time that interrupts take, which is in nobody's budget.

In stage 1 admission is only this: the parts of a core (budget by period, rounded up) that are out
in the deadline class are at most 75 of 100 together, and each asker's at most its own number. The
analysis above comes with stage 2.

## 7. What is asked of the kernel thread

1. **Priorities**, as in §2, with a most that each thread may set (seL4's maximum controlled
   priority): a level is set only by a thread whose own most is at least that level, the
   scheduler's is high and nobody else's, and a cell can never raise itself above what it was
   given. That leaves one thing open: the scheduler still has to name the thread, and the write right
   on it also allows suspending it. It should do with less.
2. **`SchedContext.Consumed`**, which has a number and is not laid out: without it the scheduler
   cannot see what a thread uses, and nothing can be adjusted by measurement.
3. **Where does a thread go that a higher one put off its core**: to the front of its queue, with
   what is left of its slice, or to the back? §3's shares need the front, and the reviewer says the same.
4. **Periods with a fixed phase** for deadline contexts, that start on time whether or not the
   thread ran. Without them the bound of §6 holds as an analysis from outside; with them the kernel
   would enforce it too.
5. `Configure` on a context that is lent, or whose thread waits: as it is today, or is there more to
   know?

## 8. What is measured, and what it decides

The same three loads on Laminar and here, with at least three runs each, on a real processor:

1. An audio thread (a period of 2.7 ms) beside twice as many busy threads as there are cores: how
   many periods are missed, and the longest wait.
2. A program that wakes for a moment, as one does for a key, among busy shared ones: half of its
   waits, the 99th of 100, and the longest.
3. Busy threads with weights 1, 2 and 4: how near their parts come to that.

If 2 or 3 is clearly worse than Laminar's, the shared class gets a small picker in the kernel, with
the numbers for it. If not, the kernel stays as it is.

## 9. How it is checked

- **On a host:** the books against a second, plain count after random calls, with lost answers and
  each trap failing once. Admission against a simulation of the core, count by count, with the kernel's
  rules: what was admitted is never late, for all small cases and random larger ones (with stage 2,
  since stage 1 admits no promise).
- **On a boot:** a thread gets no more than its budget; `End` takes time from one that runs; the
  scheduler stops, and the others run on; more is asked for than there is, and refused; and in
  stage 2 a deadline thread among busy ones is never late, by the counter.
- Planted faults for each, with an unchanged copy that must pass.

## 10. Order

1. The books, the classes and admission as a library with its tests.
2. The program, its start by the root task, and cells that get their time from it.
3. Stage 2, when the kernel has priorities.
4. The measurements of §8.

Not in here: moving threads between cores by load, the energy budget across processor and GPU,
and Moderamen's modes. They set the same words later.

## 11. The review

2026-12-27, on ed07a811f. Two Medium, both taken in, and the order of building stands.

| finding or question | answer | taken |
|---|---|---|
| C-SC-1, Medium: a deadline was counted from the start of the kernel's period | from the moment the thread is ready to the moment it is done | §6, §7 |
| C-SC-2, Medium: no change of level by a lend leaves a deadline thread waiting at a passive server | the server's level is at least that of its highest client | §4 |
| the seam of two periods | one budget more for each higher thread is enough | §6 |
| weight by the length of a slice | works for busy threads, and costs everybody on the core waiting time | §3 |
| S1, the scheduler owns every context | yes: the books must be the truth. Each asker has a most | §4 |
| S2, the root task keeps `SchedControl` | yes, as a type that can only start the scheduler again | §4 |
| S3, stage 1 on its own | yes: all of it is needed in stage 2. `Ask` says that there is no promise | §2, §5 |

## 12. Step 1 as built: the books

`columen/cells/scheduler`, a library with no unsafe code. `handle` takes a request and says what to
answer; there is no program yet. What was decided on the way:

- **The badge says it all.** Bits 0 to 2 are the classes an asker may ask for, bits 8 to 15 how many
  times it has at most, bits 16 to 23 its most parts of any one core, the upper half its number. This
  rests on two things the kernel does. It refuses a second badge on a capability that has one
  (`NotBadgeable`, `core/src/kernel.rs`; tried on a boot as `no-second-badge`), so an asker cannot raise its
  own numbers. And a copy keeps the badge, so whoever is given a copy of an asker's way shares that
  asker's books and its most. So
  the scheduler keeps no list of askers, and whoever hands out the way decides. Two badges are two
  askers, also with the same number.
- **What was given back is not free at once.** An asker that ended its time and asked again would have a
  whole budget each time, and with it the core. So what a time had stays taken, from the core and from its
  asker, until its period has gone by. For `Change` too both old and new counted as a sum at first, as the
  kernel filled a budget whenever its words changed: 43 of 100 for a quarter that was changed to and fro. Since the kernel gives in the
  period that runs no more than either budget allows (6966c1c7f), the heavier of the two counts (§16), and the
  same boot check wants a quarter and sees 27 of 100 from outside; charged were 24.
- **`Change`, both ways.** Since old and new both count from before the kernel is told, the order of
  §5 is one order. If the kernel fails, which of the two is out is not known: both stay counted and the
  time can only be ended.
- **`End`** takes the time out first, so that a thread on it stops at once, then every copy, then the
  context from whatever thread still has it: bound, lent or as a reserve. Without the last, the next
  one to get the context could not bind it. Only then is it nobody's. A holder cannot stop this by
  lending the context to a server that never answers: the kernel ends the first lender's call
  (`Cancelled`) and the context is back within the same `Unbind` (`recall`, `core/src/lend.rs`; the
  loader's boot check does this 16 times). Were the kernel ever to say otherwise, each `End` would
  still be bounded and answer that something is left, and the parts would stay taken in `State`.
- **Bounds for every word:** a least budget, a longest period for deadlines and a longest slice for each
  other class, given at the start. Without a longest period, 75 of 100 parts could be seven seconds in ten.
- **The reserves of servers** are a number for each core that the scheduler is given at its start. The
  deadlines get 75 parts or what those leave, whichever is less. Two eighths are 26 parts, rounded up,
  so 74 are left.
- **Any core:** for a deadline the one with the most room, for the others the one with the fewest of
  their class.
- **`Limit` is another answer than `Refused`:** it may fit later. Neither changes anything.
- An asker learns from `State` and `Limit` how much of a core others have. That is accepted: whoever
  shares a core can measure it.

Tests: eleven, on a host. The random one makes 36,000 calls with a clock that moves, traps that fail and revokes that are
cut short, and counts from what the kernel was told, not from the books, what is out and was within
its last period: never more than the core's or the asker's most, and never more than the books say. 39
planted faults, all found, and the unchanged copy passes; one of them (a context that is still bound) was
found only after a test was added for it, and another (a word too many in `Change`) likewise.

## 13. Step 2 as built: it runs

The scheduler is a cell, started by the root task after the memory manager and the loader. It is
passive on a reserve of a 32nd of a core, and makes its 64 contexts when it starts.

- **What it is told.** The start record has three new entries: `Control` (the `SchedControl`, with the
  counts of the time counter in a second), `Cores` (how many), and `Spoken` (for a core: the parts out
  already). The root task works out the last from the three servers' reserves: 13, 13 and 7 parts (4 until 2026-12-28)
  of its own core, so 70 were left there and 75 on every other (since §23 they are on different cores). A core that does not run is all out,
  and nothing is given on it.
- **The bounds,** from that rate: no budget under 20 microseconds, no period of a deadline over 100
  milliseconds, slices of 10 milliseconds at most, or 2 in the background. Guesses, for §8 to correct.
- **`SchedControl` leaves the root task's hands.** `start_scheduler` moves it into `Scheduler`, in a
  field nobody else can name (its type is not copied, and is the root task's from the start), and the one thing that can be done with it is `Scheduler::again`. The
  root task can then give no time itself (`NoRights`) and so makes no more cells of its own: they come
  from the loader, on time from the scheduler.
- **When it stops,** what it gave goes on being used, with nobody to change it. **When it is started again,
  every time it gave is gone,** because the contexts were made from its memory. The ways to it stay
  good, since the endpoint is the root task's. **A cell cannot ask for itself then, because it stands still:**
  its context is gone, and its thread with it from every queue. Whoever started it gets a new time
  and gives it to the cell with the loader's `Retime` (the reviewer's C-SC-4, Medium). Until that is
  done for a cell, it does not run; the root task, the memory manager and the loader go on, on reserves
  that are not the scheduler's. Nobody does it by itself yet: that is the supervisor's. To keep the times over a
  restart, the contexts and the books would have to live outside the cell. That is not built, and
  is a question for when there is a supervisor.
- **The client** (`client.rs`) says `NoTime` for an answer whose context did not arrive, which is ended
  like any other.

Boot checks, fourteen, on the software machine with three cores: it starts, and has room; its state is what the
reserves leave; a time is given, more parts than are free are not, and neither is a number twice;
a cell the loader starts runs on it; with 25 parts it gets 26 to 28 of 100 (measured from outside,
which counts the kernel's own work with it), changed to 40 it gets 41, and none after `End`; the parts are free
again; a cell with a time on any core runs on another, where there is most room; what was given goes
on while the scheduler is stopped, and is gone when it has started again; the cell then stands still, and runs
on with the same part of the core once it has another time by `Retime`. No number here is a timing of
a product: §8 is that.

Eight planted faults, each found by these checks: what is spoken for ignored, a clock that stands still, a copy
that cannot be bound, an answer without its context, bounds from a wrong rate, a restart over what is left
of the last run, a root task that keeps its right, and one core only.

Not in yet: promises (stage 2), and the measurements.

## 14. Stage 2 against the kernel's note on priorities

Kernel spec §8.3 (2026-12-27, not built), read for what §3, §4 and §6 need:

- **Its point 7 is enough:** a server's level is at least its highest client's, seen to by whoever starts
  it, and one term in the analysis for the longest request.
- **Its point 8 is enough,** with one care of the scheduler's: a release that comes a little late, and the next on time, are
  less than a period apart, and a thread that uses its whole budget then waits for that little, at every
  release from then on. So the period the kernel is told is shorter than the one that was asked for by the most a release can
  be late, and admission counts the shorter one.
- **Its point 2 is not enough as it stands:** a level set through any capability to a thread, with no right, says nothing about
  whose thread it is. An asker could name a thread of another cell and have it put in the background. What
  the scheduler can vouch for is the context, which it owns. So it asks for a level that is said with
  the time: named by the `SchedContext`, for the thread that is bound to it or has it as a reserve.

The kernel thread agreed to that (2026-12-27; it stands unless the review of §8.3 objects): `SchedControl.SetPriority` names a `SchedContext`, which keeps
the level and the most and hands them to the thread whenever it is bound or made its reserve. It also
agreed that a change of words leaves the smaller budget until the running period ends (§12); both come with its first
step, and the double count goes then.

## 15. The servers' reserves, to be measured

The reserves of the memory manager, the loader and the scheduler are guesses from the software machine.
`scripts/columen-cells-measure.sh build IMAGE` builds a root task that starts the three and then calls
them for 21 rounds: accounts with 256 pages at a time, a program of 640 KiB loaded and ended, times given,
changed and ended. `run IMAGE BOOTS` boots it and says, for each kind of call, the longest of a round in
microseconds: the least of the rounds, the middle one and the most. It is what the caller waits, so a
call of the loader's has the memory manager's part in it.

On the real processor: under KVM with the guest's memory taken beforehand
(`COLUMEN_ACCEL=kvm COLUMEN_MEASURE_ARGS=--mem-prealloc`), nothing else running, five boots, and the load of
the host written beside the numbers.

**Measured 2026-12-27** on 31fa65040, on a Ryzen 9 9900X (time counter 4.4 GHz), in a test image under KVM, at a
load of 0.7. The middle of the five boots' middles, and the most of all 105 rounds, in microseconds:

| call | middle | most | call | middle | most |
|---|---|---|---|---|---|
| memory `Open` | 67 | 114 | loader `Begin` | 621 | 673 |
| `Allow` | 85 | 121 | `File`, one part | 139 | 306 |
| `Get`, 256 pages | 469 | 632 | `File`, the last | 101 | 117 |
| `LetGo`, 256 pages | 766 | 1151 | `Start` | 75 | 85 |
| `Close`, one step | 147 | 195 | `Step` | 646 | 782 |
| scheduler `Time` | 61 | 76 | `End`, one step | 766 | 910 |
| `Change` | 57 | 79 | `End` | 96 | 121 |
| `State` | 51 | 69 | | | |

**The reserves from it,** in microseconds now and not in counts, which stand for another time on every
processor. **The rule: a reserve holds one longest call and one `late`** (150 µs, §16), the debt it may carry
into a period from the one before (C-B-11):

| server | longest call | with `late` | reserve, in 16 ms |
|---|---|---|---|
| memory manager | 1.15 ms | 1.30 ms | 2 ms |
| loader | 0.91 ms | 1.06 ms | 2 ms |
| scheduler | 0.12 ms | 0.27 ms | 1 ms |

The scheduler's own is one millisecond since the looks of §25 came in. A look is a step of 32 calls of the kernel at
most, in place of a request and not beside one, so its sum is that step and one `late`. How long such a step takes on a real processor is
owed; 32 calls of 10 µs would be 0.32 ms, and with `late` 0.47 ms. A step that is overdue is taken on the time of the next caller, whoever that is. **So a call
of the scheduler's can be longer by one step, and a thread with a deadline that calls it (`Change`) has to count that in or call from another
thread:** like asking for memory, it is outside of what the deadline's promise covers.

When a later measurement brings a sum near its reserve, the reserve has to grow. By this rule a call whose caller
goes away ends within one budget, and a second cut in the same period waits for the next. The boot check is
`two-cut-callers-wait-a-period`: the first is over within half a period, the second when the next has begun. Its
reserve holds a call and a half; with just one the debt made the second wait for two periods as often as for
one. The script holds a boot under KVM to that at the first try; that boot is owed.

One and a half times is thin for the memory manager, so these numbers are owed again on hardware without a
hypervisor; how often each server's reserve ran dry is said in every boot (`root reserve`: the counts used, and how often nothing was left).
**Calls that are cut are not all that uses it.** Behind an answer that hands a capability over the server ran on its
reserve, wrote down whether it was taken and went back to its receive, since the answer gave the caller's time back
(memory manager's note §12). Many of those one after another used the reserve up without anybody going away: in the software
machine, where all of it takes some twenty times as long, 56 of the memory manager's 67 empty reserves
came from giving out all 321 chunks of the machine in one row (a third of a millisecond each), two from its start, nine from the
checks that empty it on purpose, and none from the 300 accounts opened and ended one after the other. Whoever asked
then waited for up to a period. Whether a cell could bring that
about on a real processor is not known: the measurement above was made with the reserves of before, whose period was too short for
such a wait to stand out. Since 2026-12-28 the memory manager writes it
down on the time of its next caller, and such a row empties nothing (its note §13).

The parts of the core are as they were (an eighth, an eighth and a 32nd). The periods are short, since each is a term in the
admission of a deadline (kernel spec §8.3, point 7). In the software machine a step takes some twenty times as long
and ends over several periods; the boot checks pass there.

**The scheduler's was 0.25 ms in 8 until 2026-12-28,** the same part. In the software machine nearly all of 250 µs went on
the way into the cell and out of it, period after period. Until the kernel took back what a budget is overrun by (C-B-11)
the overruns hid that. After it the first answer, 0.6 ms of work, came after 0.4 to more than 2 seconds in ten boots,
and `scheduler-state` gave up on it in half of them. With 0.5 ms in 16 it comes within 51 ms (six boots, all passed).

**It is 1 ms in 16 since the evening of that day,** 7 parts and not 4. The kernel thread saw `scheduler-starts-again` give up in about one cloud boot of eight, with 14 to 110 periods until the first answer. Here it did not come in some 60 boots, but the reserve ran dry 18 to 33 times
in a boot and does so 3 to 5 times now (nine boots). The longer pair of the same part, 1 ms in 32, was tried and not taken: a dry reserve keeps a change of front waiting for a period, and §25 looks once in a period. On a real processor the smaller one never ran dry, so this is for slow machines and for §25.

`two-cut-callers-wait-a-period` wants one good try of up to eight, since the length of a call varies in the software
machine: it finds only faults that show every time. Two were planted, a reserve that is not refilled for 64 periods and
one that holds four calls; both were found, an unchanged copy passed. **Under KVM it is to come out at a single try.**

**A part measured from outside is more than the part charged (review finding C-SC-5).** One boot of six showed 324 of
1000 where 250 are given. A throwaway kernel that says what it charges, nine boots, three at a time:

| Of 1000, 250 given | Seen from outside | Charged | Of that within the budget |
|---|---|---|---|
| Most windows, 5 ms of 20 | 260 to 266 | 251 to 257 | 247 to 249 |
| The largest | 323 | 274 | 249 |
| Most windows, a quarter of a 4 194 304 count period | 290 to 304 | 252 to 267 | 234 to 242 |
| No cell with a time at all | up to 63 | 0 | 0 |

- The outliers are the machine's: single gaps of up to 9 ms, and the last row has them with no cell to run. The boot
  with the 324 was not seen again, so for that one this is the likely cause, not a shown one.
- About 10 of 1000 at 20 ms, and some 35 at the short period, are charged to nobody: the way in and out of the kernel
  and the interrupts, which it leaves out on purpose, and the asking thread's own calls.
- What a thread ran past its budget was charged and then forgotten: some 5 of 1000 at 20 ms and 15 to 25 at the short
  period. Since 6966c1c7f the kernel takes it off the next budgets (C-B-11).

The boot checks keep 340 as their upper limit for what is seen from outside. Where the root task has the context itself
(`budget-changed-to-and-fro`), the check also asks the kernel what was charged (`Consumed`) and wants that below 270.

**What stands out:** `State` does next to nothing, and the call and its answer take 51 microseconds. A few would be
expected. Where they go is not known yet: it can be the kernel's test build, the change of address space with its
barrier, or the hypervisor. It is a floor under every call to a server, and to be found before §8's loads
are compared.

## 16. Stage 2, levels and a promise (2026-12-28, reviewed; built)

On the kernel's steps 1 to 3 (kernel spec §8.3: levels go with the `SchedContext`; a changed budget
keeps the smaller one until the running period ends; what is overrun is paid back; a period starts when
the thread becomes ready).

**Levels.** Fixed, and said with the context, whose most is its level: a cell can put its own threads lower and none higher.

| level | who |
|---|---|
| 0 | what has no level yet: the cells the root task makes before the scheduler runs |
| 1, 2 | background, shared |
| 4 | the servers: memory manager, loader, scheduler (on their reserves' contexts) |
| 5 | the root task, once the scheduler runs |
| 8 to 59 | deadlines: four levels for each doubling of the period, the shortest the highest |

- **A deadline's level follows from its period alone,** so a new one never changes another's, and no call
  has many levels to set. Two in one level count against each other as if each were the higher.
- **The servers are below the deadlines, and this changes §4.** There (C-SC-2) a server was to be at the level of its
  highest client. Then every deadline on every core could be kept waiting for one whole request of any
  program: 1.15 ms, measured, out of an audio period of 2.7. Below the deadlines, a request is put off at once,
  and costs a deadline nothing. The price: **the promise does not cover a call that a deadline thread makes to
  one of these three.** Such a call goes on at level 4, after every deadline of the core, though before every shared
  thread. A thread with a deadline allocates and loads before it begins, as audio code does today. A
  server that deadlines do need in their work (the audio or compositor service) runs on a deadline time itself.
- **Page faults (review finding C-SC-6).** The memory manager is where a page would come from. Today every page an account gets
  is there and mapped before the answer, none is ever taken from a cell that has it but by its asker's own call, there is no swap and no copy on
  write; a thread that touches anything else has a fault, stops, and whoever started it is told, so it is not silent.
  **The rule for when the memory manager learns more than that:** the memory of a thread with a deadline is there and stays
  before the time is asked for, in an account that says so, and the memory manager refuses to take it back. Without such an account there is
  no promise. That goes into the memory manager's note with the first page that is not there from the start.
- **A request of a shared thread** runs at level 4 on its asker's budget, above every other shared thread for as long as
  that lasts. The servers' reserves are a fixed load above the shared class, and the deadlines have the smaller
  of 75 parts and what the reserves leave (§12).

**Admission.** For each deadline `j` of the core that a new one can delay, and for the new one,

`R = late + C_j + sum over the others i at its level or above of (ceil((R + T_i - C_i) / T_i) * C_i + late)`

and it is admitted if every `R` is at most `T_j`. The rounding has the seam in it (C-SC-1): one budget at the very end of a period
and the next ones back to back. `late` is one constant for the longest hold of the kernel's lock and
the timer's lateness: once for the thread's own start and once for each other's overrun, which the kernel pays
back later (C-B-11). The parts of §6 stay as a second limit: 75 of 100, less the reserves.

- **`T` is shorter than what was asked for by `late`** (§14), for the kernel and in the books, so that a release that is late by that much
  and the next one on time find a whole budget.
- **The least budget is twice `late`** (C-B-12), or a thread that is overrun loses every other period.
- **One rule turns microseconds into counts** (`words`, 2026-12-31): the budget down and the period up, and the bounds the other way about, so a time that is within them in microseconds is within them at every rate of the counter, and takes the same parts of a core.
  Until then `late` was rounded up and doubled, and the supervisor rounded the 380 of a service up once. At 1,000,000,000 counts a second both are 380,000. On girivs-ubuntu one boot of the host came up with 4,400,018,000, where 1,672,007 were asked for and 1,672,008 were the least: every service with a reserve was refused at each start. The software machine has always the same rate, so only the host tests see others.
- **`late` is 190 microseconds until it is measured** without a hypervisor (review finding C-SC-8: 100 was too little with an IOMMU). One value for every machine, the larger one. The kernel thread's figures under KVM on a
  quiet host: 26 to 36 for the longest hold (up to 110 in the boots with an IOMMU), and 2 to 19 for a budget run past its end, so up to 129 together. No budget is
  below 380. The last 40 of `late` are the timer's: since 2026-12-29 the kernel sets it no less than a small time ahead, so that whoever is given the core runs (C-B-16). That time is 5 on a processor and 33 to 39 on the software machine; the larger one is taken for all here too (review), and where a boot says more than 40, what is promised of budgets is no promise. In a hypervisor's guest nothing bounds it, so there the promise is as good as the host.
- **Waiting for the kernel's lock is the waiting thread's own time (C-SC-7),** also when another core holds it. The kernel reads the
  counter for what it leaves out only when it has the lock (`began` in `kernel/src/call.rs`), so the wait
  is charged to the thread that runs, and it is within its budget: `C_j` has to be asked for with one longest hold for each call it
  makes and for each interrupt that comes meanwhile. For the others it is within their `C_i`. No term is missing in the sum.
- **Interrupts are not in the sum.** The 25 parts that never go to deadlines are what covers them until they are measured. Their time is in nobody's budget, and nothing bounds how often other cores wake a
  thread here. The kernel counts it (`InterruptTime`). It is to be measured in §8, and is a stated hole until then.
- **Bounded work:** at most 16 deadlines on a core, and one count of steps for the whole call; when it is used up the
  answer is `Limit`. For any core, the three with the most room are tried.
- `Ask` and `Change` answer 1 for every deadline that is admitted, and 0 for the other classes.

**A change** (this ends the double count of §12). In the period that runs a thread gets no more than either
budget allows, and the new words hold from the next. So of a core it has the larger of old and new parts, not their sum,
until the old period has gone by. After several changes it has the most of all that still count. And in the analysis it counts, until then, with the larger budget, the
shorter period and the higher level. A time can then be made smaller in place on a full core, and a second change need
not wait for the first. Both must fit: the heavier one beside the others, and the new words for itself. The level is another at once in the
kernel, up or down; down costs only the thread that is changed. The promise for the new words starts when the old period has gone by. An `End` stays as it is: another
context is another budget, so what was given back rests for its period.

**How it is checked.** The formula against a simulation of one core, count by count, with the kernel's rules
(levels, turns within a level, budgets, a period from the moment of being ready, overruns paid back, a hold of
up to `late` at the worst moment) and threads that are released as badly as they can be: all sets of small numbers, and random larger
ones. Nothing admitted is ever late; and as a control, admission without the seam and without `late`
must be caught. On a boot: a deadline among busy shared cells is never late by the counter; a shared cell cannot
raise itself; `budget-changed-to-and-fro` asserts 25 and the seam.

**The review's answers (2026-12-28).** The servers belong below the deadlines, with C-SC-6 written down. One `late`
for each other thread is enough. The envelope of a change is safe if all changes that still count are in it.

**As built.** `promise.rs` has the formula, `lib.rs` the levels, and the root task sets the servers' level and its own.

- **What it costs in parts** (known, accepted at the review; a tighter test would be held against the same simulation). The seam counts a second budget of every other thread, so equal deadlines do not
  fill 75 parts: three of 20 in 100 with one period are not promised, three of 18 are. Refills that follow the use of a
  budget (the sporadic rule, kernel spec §8.2 point 4) would give that back. Whether it is needed is for real loads to say.
- **Tests:** 21 on a host. The formula is held against the simulation for 16,594 sets of two and three small deadlines (in 11,042 the
  worst case is met to the count), 3,663 random ones of up to five, and 4,708 whose others are given other words
  meanwhile; none was late. Without the seam 237 of 3,000 were, and without `late` 23. The random calls to the books now also work out, from
  what the kernel was told alone, that every deadline that is out is still kept.
- **Boot checks:** the to and fro of §12; a deadline of 3 ms of work in 20, beside the root task working without a pause at the shared
  level and loading a program over and over, is done in 3.8 ms at most in sixteen periods; and as a control all sixteen are late if the root task is
  above it and makes no call. A shared cell that always has work gets nothing
  beside the root task, and nearly all of the core once that is at its level. The interrupts' time of each core is said at the end.
- **Planted faults:** 69 on a host and three on a boot, all found but two that are the same program: without `budget <= period` in
  `Bounds::hold`, since the shared classes want the two equal there and `Bounds::deadline` refuses a budget above the
  shorter period; and a change that asks for room for the new parts alone, since the old ones were let in
  before and nothing was given in their place. The second is how the code is now.

**Owed.** `late`, the time that admission takes and the interrupts, on a real processor; and a check on two cores for C-SC-7:
short calls without a pause on one, a deadline that makes many calls on the other, and what is charged to it grows.
**Not on `main` before the kernel's step 3,** a period from the moment of being ready: without it the promise is false.

**What does not belong in a deadline's work** (C-SC-6 and C-SC-14): a call that allocates, and a call that can wait for other cores: `Frame.Seal`, `Unmap`, and a `Map` or `Retype` that meets a record, or taking a capability
away. What such a call waited is owed in full by the thread that made it. Under KVM one wait was 0.6 ms on 3 cores and up to 2.9 ms on 24, mostly the host's, so a deadline can lose most of a budget
in one call. Do that work before, or in another thread.

## 17. The comparison with Laminar (design, 2026-12-28, reviewed)

How §8 is done, and what is decided from it, said before there are numbers.

**The two sides.** Both are guests of the same Vaahana on the same machine under KVM, with four
processors each, every one held to a core of the host's, the guest's memory taken beforehand and nothing else
running. The loads are on the first three; the fourth has the stall probe alone. On one side Columen
with its three servers and its cells; on the other the Atrium kernel with Laminar, whose guest first
says `kern.sched.name` and its build. Runs go in the order
A B B A A B, so three pairs, and never in the software machine.

**One program's logic for both.** A crate `columen/cells/loads` without a system in it holds the loads:
what each thread does, how it counts, and how the counts become numbers. A cell and a FreeBSD program are
thin fronts to it. Both read the same time counter. A thread's own work is counted as the probe
does it: short steps from one look at the counter to the next are its own, a long one is somebody else's.

| load | threads | what is counted |
|---|---|---|
| 1, audio | one with 0.5 ms of work every 2.7 ms, declared (`Deadline`; Laminar's lane); six busy ones | periods not done in time of 10,000; the longest from release to done |
| 2, a key | on each core one that sleeps 7 to 23 ms, at random from a fixed seed, and works 0.2 ms; beside it two busy ones | from the moment it was to wake to its first step: the middle, the 99th of 100 and the longest: of each run (6,000, so 60 are beyond the 99th) and of all three together |
| 3, weights | on each core three busy ones with weights 1, 2 and 4, for 20 s | each one's part of its core, and the largest distance from 1/7, 2/7, 4/7: over the whole, and over each window of 200 ms, so that a lean that comes and goes is seen |

**What differs, and how it is dealt with.**

- *Cores.* A time here stays on its core; Laminar moves threads. **Who places them:** one table in the
  crate, by load and thread, for both. Here it is the core named in `Ask`; on Laminar the set of processors of the
  thread. Laminar also runs loads 2 and 3 free to move, on the same three processors, which decides nothing about the
  picker (below).
- *Weights.* Here a weight is the length of the slice. On Laminar they are the `nice` values whose
  weights in its table come nearest to 1, 2 and 4, and its parts are held against those weights.
- *The slice.* Load 2 depends on it more than on anything else. It runs here with 4 ms, 2 ms and 1 ms, and
  the number of switches is said for each, since a short slice is paid with them.
- *The host.* The stall probe runs on the fourth processor through every load and notes the moment and length of
  each step longer than 50 microseconds. No note is left out for it (a long delay would have more chances to be than
  a short one, C-SC-9): what the probe was kept from is taken off each delay it overlaps, and both numbers are said. So is the part
  of the notes that a stall touched; if it differs by more than 3 of 100 between two runs held against each other, nothing
  is decided. It does not see a stall of one other processor alone; what is left of that is for the pairs to even out.
- *The guests themselves.* The same processors, memory, processor flags and number of disks, and of FreeBSD nothing runs but
  the kernel, a shell and the loads. In each boot a probe runs on every core for a minute with nothing else; if
  one guest is kept from its cores more than twice as long as the other, nothing is decided. Steps of 5 to 20 microseconds are counted
  too, but a difference there is only to be explained: most of them will be FreeBSD's clock tick, and that is a part of
  what is compared.

**What decides.** A side is clearly worse only if it is in each of the three pairs.

- *Load 1:* a period that is missed here is a fault to be found, not a reason for a picker. The
  promise of §16 says there is none.
- *Load 2 is clearly worse* if the 99th is more than twice that of Laminar held to its cores and more than 2 ms
  above it (a frame at 120 Hz is 8.3), with every one of the three slices. If the 1 ms slice alone is good, the
  slice is the answer, unless its switches take more than 1 of 100 parts of the core: their number, times what one costs as
  measured by itself (two threads that take turns, from one's last look at the counter to the other's first).
- *Load 3 is clearly worse* if a part is more than 5 of 100 away from its weight here and not on Laminar, over
  the whole or in more than 1 of 100 pieces of a second. (In 20 seconds that is any one of them.)

If 2 or 3 is clearly worse, a picker is asked of the kernel thread, with the numbers. If neither
is, the kernel stays as it is. Nearly equal is not worse.

**Moving** is judged by the same rules between Laminar free and Laminar held. If free is clearly better, moving by load is
written down as owed (kernel spec §8.3, point 11). It is no reason for a picker.

**With the same boots:** one of the smoke script with `COLUMEN_ACCEL=kvm` (§15, two cut callers at the
first try), and what §16 owes: `late`, how long admission takes, the interrupts' time.

**Checked before any run on that machine:** the counting on a host, with made up counters whose answer is known, a
missed period and an unfair part among them; both fronts in the software machine, whose numbers say
nothing.

**Controls on the machine itself.** The audio thread undeclared, on both sides: it has to miss. And a bad picker on
purpose, here: the shared threads with slices of 100 ms, which is first come, first served for these loads.
Load 2 has to come out clearly worse by the rules above, or the rules have not been shown to fire. The
scheduler gives no such slice (10 ms is its most, §4), and is not to be taught it for a test: the root task,
which has the right to give time until the scheduler runs and keeps it for its restart, puts the 100 ms into the
time behind the scheduler's back, in the measuring build alone. That shows that the rules fire, and says nothing of a
picker. On Laminar the same: its slices are set to a tenth of a second and a thread that wakes is kept from coming
before their end, and the rules have to find that clearly worse than Laminar as it is.

**Known beforehand.** Laminar's own slices are 94 ms, and 16 ms from three threads on a core. Over a window of 200 ms its parts may
well be far from the weights for that alone. So the parts are judged over a second, which holds a whole round of such slices,
and those over 200 ms are said beside it. If Columen has more short steps in its idle minute, that is what its
interrupts cost, those through the IOMMU too, and is said as that.

## 18. The comparison's programs (as built, 2026-12-28)

| what | where |
|---|---|
| the loads, their threads and what they note | `columen/cells/loads`, without unsafe code and without a system |
| a thread as a cell | `columen-loads`, started by the loader; `root/src/loads.rs`, feature `loads`, tells all of a load the same start and prints what they noted |
| a thread as a process | `scripts/columen-cells-loads`, on its own because it needs `libc` and unsafe code; it refuses a kernel without Laminar |
| the numbers and the rules of §17 | `columen-loads-report`, of the loads' crate |
| both guests in turn, held to cores | `scripts/columen-cells-loads.py` |

- **When all begin.** Each thread is there and waits before the start is named, a tenth of a second ahead (a whole
  second for processes). One that comes too late fails the run. Whoever is done waits a tenth of a second past the
  end before it says anything, so that no thread's words are in another's time.
- **What a thread ran itself.** Steps of up to 20 microseconds from one look at the counter to the next. An
  interrupt that is shorter counts as its own, on both sides.
- **Weights on Laminar** are `nice` 0, -3 and -6, which its table has as 1024, 1991 and 3906. The parts are held
  against those numbers and not against 1, 2 and 4.
- **The IOMMU is not alike.** Columen does not start without one, and FreeBSD's disk driver takes no disk behind one.
  Neither guest speaks to a device during a load, so it should cost nothing then; the idle minute is what shows it.
- **The verdict is "not known"**, and not "no", if a run is missing, the host treated the guests unlike (§19), or the bad slices were
  not found on both sides.
- **What was tried in the software machine:** the runs of the cells; the processes in a plain FreeBSD guest, whose
  scheduler is ULE or 4BSD; the script, and how it makes a disk with another kernel. The bad slices were found on
  this side (180 ms in the middle, against 2 to 7). Laminar's lane, weights and bad slices have run nowhere yet: the first
  thing on the real machine is a short run (`--millis 2000`, one pair) that decides nothing.

To build and run them:

```sh
sh scripts/columen-cells-measure.sh build-loads loads.efi
cargo build --release --manifest-path columen/cells/Cargo.toml -p columen-loads --bin columen-loads-report
# with the FreeBSD linker flags of cloud-vm.sh env (ARCH=amd64):
cargo build --release --target x86_64-unknown-freebsd --manifest-path scripts/columen-cells-loads/Cargo.toml
python3 scripts/columen-cells-loads.py --prepare freebsd.raw --kernel DIR-OF-ATRIUM-NODEBUG --disk atrium.raw
python3 scripts/columen-cells-loads.py --image loads.efi --disk atrium.raw \
    --program .../columen-loads-laminar --report .../columen-loads-report --out DIR
```

Ten runs of Columen take five minutes, nine of Laminar four and a half: three pairs are about thirty with the boots.

## 19. The short trial, and what it changed (2026-12-28)

One pair with loads of 2 seconds on girivs-ubuntu under KVM. It decides nothing. By the rules of §17 the long runs would have
ended in "not known" however long they ran.

| | Columen | Laminar, held |
|---|---|---|
| audio, declared: periods missed of 740 | 0 (longest 0.8 ms) | 4 (longest 10.7 ms) |
| audio, not declared | 540 | 5 |
| a key, 99th of 100 | 2.1, 4.1 and 8.1 ms with slices of 1, 2 and 4 ms | 0.016 ms (longest 12.7 ms) |
| a key with the bad slices, middle | 185 ms | 0.011 ms: the control did not fire |
| one switch between two threads | 48 us | 13 us |
| weights, furthest from them | 0.2 of 100 | 52 of 100 |
| kept from an idle core, of a second | 2970 us | 957 us |

The long runs were stopped in their second pair. Their first pair was whole and was read too: see below.

**Log of what was changed after numbers were seen.** All of it on 2026-12-28, after the short trial (T) or after that pair and
the review (P). **Only runs of a commit that has this whole table count. From then on every change of a rule, a load or a control
is a new line here and voids all runs before it.** The limits (twice and 2 ms, 5 of 100, 1 of 100) are as they were.

| after | what | why |
|---|---|---|
| T | *Alike* is asked of the host: how long each of the guest's processors waited for a core of the host's (`schedstat`), over the whole boot, within a factor of 2. Before, it was how long the idle guest's probe was kept from its core | the probe mixes the host with each guest's kernel, whose cost is a part of what is compared. It is still printed |
| P | Beside it is said how long each processor ran in the host itself (its time less the guest's, `/proc`), and how many exits there were, if the user may read KVM's counters | `schedstat` does not see the time in an exit. It decides nothing |
| T | The probe's slice here is a second, put in as the bad slices are; it was 10 ms | the ends of its own slices were counted as what others took: one of 50 to 70 us every 10 ms, on each core |
| T | Notes touched by a stall hold back only the audio and the keys, not the weights | nearly every window of 200 ms is touched by one |
| P | Instead, a window or second with stalls of more than 1 of 100 of its length is left out of its side's weights; with more than 10 of 100 of either left out there is no answer | the review: accept it only with a bound |
| T | Laminar's bad slices: all threads of that run are in the realtime class at one priority, where it takes turns by slices. Before, two settings were to keep a woken thread waiting | the control did not fire: see the first finding |
| T | The host's other work is kept off both threads of the guests' cores | only the one was kept free |
| P | A new run, `key-above`: slices of 4 ms, and the keys' threads one level above the shared ones (level 3, 1 ms in 10) | see the second finding |
| P | A picker is asked for because of the keys only if `key-above` is clearly later than Laminar too, in all pairs. If it is in none, a level is the answer; if in some, it is not known | that is what we would ship |

The new control has to be tried on the real machine before the long runs. If it does not fire there, the verdict stays "not known".

**One whole pair under the old rules** (void for the verdict, and said for what it shows):

| | Columen | Laminar, held |
|---|---|---|
| audio, declared: missed of 10,000 | 7, longest 11.0 ms | 3, longest 8.0 ms, all from one delay at the start |
| audio, not declared | 7284 | 1 |
| a key, middle and 99th | 1.6 and 2.1 ms, 3.1 and 4.1, 6.1 and 8.1, with slices of 1, 2 and 4 ms | 0.009 and 0.014 ms |
| nobody's time with those slices | 5.0, 2.6 and 1.4 of 100 | 0.1 of 100 |
| one switch | 48 us | 11 us |
| weights, furthest from them | 0.2 of 100 | 58 of 100 |

**What was learnt already.**

1. **Laminar's slices do not govern how long a key waits.** A thread that wakes comes before a busy one at once, whatever
   their length. It has the credit for it: a thread that slept is put at most `kern.sched.lag_cap`, 1,000,000, behind the
   others' virtual time, and for `nice` 0 that is about 1000 ticks of 127 in a second, or eight seconds of a core.
2. **What the shared class here lacks is that,** and not a shorter slice: it goes to the back of the queue. The levels of §16 can
   give it without a picker, so that is tried first. What a level cannot do: a thread there has a budget, and once it is used waits
   for its next period although the core may be idle.
3. **The same credit lets Laminar starve busy threads.** In 20 seconds with three on a core, one had the whole core for the
   first 8, 10 and 15 seconds, and one on each core had nothing at all from the second second to the end. By its
   source this is a fault and not meant: the queue's floor is set to the winner's virtual time, so it falls when a sleeper
   with credit wins, and the next one's credit is counted from there. The credits add up. A simulation of those rules gives the same
   pattern, and right shares once the floor cannot fall. No kernel has been tried with that. The comparison takes Laminar as it is.

4. **The 7 missed periods here are one delay of 10.5 ms, most likely 3 ms of the host's made longer by our own rule.** In that window
   of 200 ms the two busy threads of the core ran 3.3 ms less than in the middle one, the least of all 135, and on the other cores nothing
   was missing. So the core was gone for about 3 ms and not for 10. If that fell into the audio thread's turn, it was
   charged to it: about 3 ms more than its budget of 0.8, which is paid back (C-B-11) with the budgets of four periods of
   2.55 ms, or 10.2. That explains both numbers, but was not seen directly. §16 says that the promise is as good as the
   host, so it is not broken; but a stall of 3 ms need not cost 10. A thread cannot itself overrun by more than `late`, so
   what is above that is not its doing. Whether the debt is to have a bound is a question for the kernel thread. On a machine without a
   hypervisor the firmware's own interrupts can do the same.
5. **Laminar's 3 missed periods** are one delay of 8 ms at the very start, in which no core lost time.

**Open:** why a switch costs 48 us (with the kernel thread).

## 20. What others do, and what fits here (2026-12-28; a study, nothing built)

Asked for by Shankar on 2026-12-28. Read: the source of the BSDs, and of Linux and XNU only the documentation (Linux is GPL: ideas, no code).
Of Fuchsia and of the two papers only summaries could be read from the cloud.

| system | how it picks | what is good | what is not |
|---|---|---|---|
| FreeBSD ULE (`sched_ule.c`) | guesses who is interactive from its sleep against its running, and lets that go first | quick for who sleeps much, nothing to declare | a guess that a program can play. ["The Battle of the Schedulers"](https://www.usenix.org/conference/atc18/presentation/bouron) (ATC 2018) found that it can starve threads |
| OpenBSD (`sched_bsd.c`), NetBSD `4BSD` | priority falls with the time used and comes back with time; OpenBSD changes between equals every 100 ms | small | slow to react, no real weights |
| NetBSD `M2` (`sched_m2.c`) | slices of 20 to 150 ms by priority | simple | its own list still has "fair share queue" to do |
| DragonFly (`usched_dfly.c`) | time used, and seven weights for where to run | keeps two that talk close to each other | its source calls one of the weights "ridiculously sensitive" |
| Linux CFS ([doc](https://docs.kernel.org/scheduler/sched-design-CFS.html)), Fuchsia's fair class | least virtual time, or first virtual finish | fair by weight, a sleeper goes first, no guess | needs a rule for the credit of a sleeper, which is where Laminar's fault was. CFS's floor "is a monotonic increasing value" |
| Linux EEVDF ([doc](https://docs.kernel.org/scheduler/sched-eevdf.html)), since 6.6 | of those who are owed time the one with the first virtual deadline; a short request gives an early one | quick and fair apart from each other | more to get right: there were [reports of slower databases](https://patchew.org/linux/20241017052000.99200-1-cpru@amazon.com/20241017052000.99200-2-cpru@amazon.com) and the rules for credit were changed since |
| Linux `SCHED_DEADLINE` ([doc](https://docs.kernel.org/scheduler/sched-deadline.html)) | budget in a period, first deadline first, admission; can hand out what others leave | a real promise | only for who knows its needs |
| Linux `sched_ext` ([doc](https://docs.kernel.org/scheduler/sched-ext.html)) | the policy is a program that can be changed; if a ready task stalls, the kernel goes back to its own | the policy outside, and a watch over it | |
| macOS (XNU [Clutch](https://github.com/apple-oss-distributions/xnu/blob/main/doc/scheduler/sched_clutch_edge.md)) | shares between groups of threads, not threads; each class has a longest wait (0 to 250 ms) and a "warp" of 1 to 8 ms by which a higher one may go first | an app gets no more by having more threads; the advantage is bounded | three layers, many constants |
| seL4 MCS ([doc](https://docs.sel4.systems/Tutorials/mcs.html)) | the kernel has budgets and priorities, the policy is a program | what Columen has | its answer for ordinary programs is the program's to find |

**In a simulation of one core** (`scripts/columen-cells-schedulers.py`; for turns it gives what was measured to within 0.03 ms).
Slices of 4 ms, a switch of 10 us; until a key's thread runs, and until its work is done, the 99th in ms:

| | 0.2 ms of work, two busy | 0.2 ms, weights 1, 2, 4 | 3 ms, two busy | 3 ms, eight busy |
|---|---|---|---|---|
| turns, as now | 8.0, 8.2 | 27.9, 28.1 | 8.0, 11.0 | 32.0, 35.0 |
| a level above, 1 ms in 10, held when it is used | 0.01, 0.2 | 0.01, 0.2 | 4.9, **32.0** | 4.9, 32.0 |
| the same, but one of the others when it is used | 0.01, 0.2 | 0.01, 0.2 | 0.01, 11.0 | 4.9, 32.0 |
| least virtual time first | 0.01, 0.2 | 0.01, 0.2 | 0.01, 3.0 | 24.1, 27.1 |
| EEVDF, the key's thread asks for 1 ms | 0.9, 1.1 | 5.8, 6.0 | 0.9, 9.0 | 8.0, 27.1 |

All keep the weights. It knows nothing of several cores.

**Only turns are checked against a machine; the rest are guesses that give a rough order, not numbers** (from the review). Least virtual time has one
more check: Laminar's keys took 0.014 ms at the 99th in the long pair, with work of 0.2 ms beside two busy threads, against 0.01 here. The level above
is checked by `key-above` in the comparison. EEVDF follows the published rule and no version of Linux: a thread wakes with no
lag (Linux keeps it and lets it decay), the first deadline runs from each wake on (Linux lets the running one go on to its own first,
`RUN_TO_PARITY`), and the key's thread has its own request of 1 ms (as `sched_setattr` can give it). The first two are in its favour.
Before EEVDF is an argument for or against anything, Linux itself is to run the same loads in a guest beside the others.

**What follows, proposed:**

1. **The frame stays.** Promises for who declares, budgets and levels in the kernel, the policy in a cell: that is `SCHED_DEADLINE`,
   seL4 and `sched_ext` together, and nothing read here speaks against it.
2. **No guessing** (ULE, 4BSD). A program that is hostile plays it, and every client here is to be taken as hostile.
3. **A level above the shared one for who waits for a person,** with a small budget, given by the scheduler cell and not taken: the bounded advantage of
   XNU's warp. For short work it is as quick as a fair picker. That is `key-above` in the comparison.
4. **One thing is missing for it in the kernel:** a thread there whose budget is used is held until the next period, even beside an idle core,
   and longer work takes three times as long as with turns. It should go on at the shared level instead. A second level
   in one `SchedContext` would not do (review finding C-SC-10, Medium): what is lent to a server runs at the server's level, so an empty
   context that goes on would give its thread that level without a bound; and its debt, its refill and what counts as having a budget
   would all need a rule more. Instead **a context may name a second one, of the shared class,** and a thread whose first is
   used up runs on that as if it were bound to it, until the first is filled again. Charge, debt, lending and level are then
   each context's own, by the rules there are. It costs a slot for a capability. To be asked of the kernel thread if `key-above` is good
   in the comparison, with where the thread joins its queue each time.
5. **A fair picker stays the second choice.** It is better in one case, longer work beside few others, and costs the most in the kernel:
   an ordered queue, and the rules for credit that went wrong in Laminar and were changed again in Linux. If it is needed, then with a floor that never
   falls and a credit of a slice at most.
6. **Shares by app, not by thread** (XNU). Here a cell with more threads gets more of a core. The scheduler cell can divide a cell's weight among its
   times; the kernel has no part in it.
7. **A watch for who waits too long** (`sched_ext`). The longest wait of a ready thread, by core, would have shown Laminar's fault at once.
   First as a check in the tests.

**The limit for point 3** (from the review): on each core the deadlines, the reserves and the budgets above together at most 75 of 100
parts, those budgets alone at most 10, and one of them at most 1 ms in 10. The shared class keeps a quarter of every core. What does not fit is
refused with an answer, never made smaller silently. The deadlines' own admission does not change: all of this is below them.

Who is given that level is open: the shell knows which app a person is using.

## 21. The comparison's answer (2026-12-28): no picker, a level

Three pairs of whole runs on girivs-ubuntu under KVM, 06:49 to 07:20 UTC, by the rules of §17 with the log of §19 and none changed since. Measured:
`78cdd21be` with the kernel of `0a814e95a` (on `main` as `bc793b5dc`, which differs in one bound that is the same there), against
Laminar in `ATRIUM-NODEBUG`. The host kept each guest's processors for 20 to 26 and 58 to 70 us of a second: alike by the rule. Both
controls were found on both sides. Three pairs, or their range:

| | Columen | Laminar, held |
|---|---|---|
| audio, declared: missed of 30,000 | **0**, longest 0.84 ms | 14, in one delay of 8 to 16 ms at each start |
| audio, not declared: missed of 10,000 | 7269 to 7271 | 3 and 8, and 7196 in the second pair |
| a key, 99th of 100: slices of 1, 2, 4 ms | 2.1, 4.1, 8.0 ms | 0.015 ms, longest 14.8 |
| **a key a level above, slices of 4 ms** | **0.029 ms, longest 0.26** | |
| one switch | 25.5 us | 11 to 13 us (118 ms in the second pair, where the two did not take turns) |
| furthest from the weights, of 100 | 0.0 to 0.1 | 71 to 85 |

**By the rules:** a key among the shared threads is clearly later than Laminar's with every slice. A level above it is not, in any pair. The weights are right
here. So **no picker is asked of the kernel.** The 7 missed periods of §19 did not come back; that run had the older rule for
debts, so this agrees with point 4 there and does not prove it.

**What it does not say:**

- The level helps only who is given it. A program that says nothing waits its turn, and audio that is not declared misses most of its
  periods, where Laminar is mostly in time without being told. So the scheduler has to give the level without each program asking (§20, point 3).
- The key's work was 0.2 ms, within the budget. Longer work is held when the budget is used, which is what the second context of §20, point 4 is for.
- Nothing about moving threads between cores: all were held here. Laminar free was not clearly better than held.
- Laminar's shares are what its fault makes of them (§19). With that repaired its numbers have to be taken again before they are used for anything else.

**Who says that a thread waits for a person** (open, with a proposal; without it an app that the scheduler does not know of still
waits 2 to 8 ms, and "a level is enough" holds for nobody): the program's signed manifest says that it has a window or takes input,
which makes it one that *may* have the level; the compositor, which knows what input goes where, says which one has it *now*; the scheduler cell gives
it within the limits of §20. A program cannot ask for itself. The fallback (C-SC-10) belongs to the answer too and is not designed yet.

Reviewed on 2026-12-28 without objection. The raw notes of Laminar's boots are in `~/atrium-vm/columen-loads/run2/laminar-{1,2,3}.txt` on girivs-ubuntu.

**Next, in this order:** the design of the second context with the kernel thread; the class above the shared one in the scheduler, with the limits of
§20; and who is given it.

## 22. The front: a level for who waits for a person (design, 2026-12-28; reviewed; built)

Against the kernel thread's note on a second `SchedContext` (kernel spec §8.4, branch only). Two things are asked to be other there.

**A. Back to the first only when the thread next becomes ready, not when the first is filled.** The note has it go back at once,
to the tail of the first's level, and then to the tail of the second's when that is used. A thread that always has work is so taken out of its place among the
shared ones every period, and with a round longer than the period it never comes to the front there: it has less than one that has
no first at all. In a simulation of one core (`scripts/columen-cells-second.py`; slices of 4 ms, 1 ms in 10 above; it
is held against no machine), a thread that never waits, in parts of 100, and the 99th of 100 until 3 ms of work is done:

| beside | fair | back when filled | back when next ready | 3 ms: no first | back when filled | back when next ready |
|---|---|---|---|---|---|---|
| 1 busy | 50 | 50.0 | 49.9 | 11.0 | 7.0 | 7.0 ms |
| 2 busy | 33 | **19.7** | 33.2 | 19.0 | 19.4 | 11.0 ms |
| 3 busy | 25 | **11.4** | 24.9 | 27.0 | 22.8 | 15.0 ms |
| 8 busy | 11 | 10.0 | 11.1 | 67.1 | 22.9 | 35.1 ms |

Short work (0.2 ms) is done in 0.2 ms with both. Only beside many busy threads is longer work done sooner with the first rule. The
second rule also needs no place on the timer for the first while the thread is ready on the second, and it is what the level is
for: the moment after a key, not a tenth of the core for who computes.

- A thread that never waits never comes back to its first. That is meant: it is not one that waits for a person.
- **A call made on the second stays on the second until its answer,** through every server it goes on to, also when the first is filled
  meanwhile. The answer makes the caller ready, and there it goes back.
- It is to be checked in the kernel's own model too, which has the levels and the queues, with "back at the refill" as a planted fault.

**B. The link is made and ended with the `SchedControl`,** not with the write right on the two contexts. An asker has that right on all its
times. It could tie the first of one to another of its own; `END` of the first then finds it bound to nobody, and by point 8 of the note the
link stays: the next asker that is given this context would run on the time of the one before. And there has to be a way to
end the link that names the first alone, since who takes a time back must not have to know the other end. From the review (C-SC-12, Medium):
the kernel cuts the link itself wherever a context changes hands, so that nothing rests on the scheduler remembering it. `END` revokes both, and
that has to be enough. Other words for the second (`CHANGE`) are no change of hands: there the link should stay (asked of the kernel thread).

**The class.** `Front`, a fourth: a shared time with a little above it. It has two rows of the books, so two contexts, both the scheduler's.

- The asker says budget and period as for `Shared`; those are the second's. The first is always 1 ms in 10. The asker has a copy
  of the first alone, binds and lends it as any other, and never sees the second.
- **It does not give the level.** The first is at the shared level until the app is in front, and with rule A the thread is then an
  ordinary one. In front the first is at level 3. So to be in front or not is one `SetPriority`, with no budget changed, no link made and nothing to admit.
- The badge says who may ask for the class; it goes out by the program's signed manifest ("has a window or takes input").
- `CHANGE` changes the second. `END` takes the time of both away, ends the link, revokes the first and unbinds it, and frees the two rows
  together. What fails on the way in or out leaves both rows `Ending`, as today.

**Who is in front.** One more call, `FRONT`, with the badge of an asker or nought for nobody. Only a badge with a bit of its own may make it, which
goes to the compositor. A program cannot make it for itself.

- **The badge, not the number in it** (from the review). To the scheduler an asker is its badge: two cells with one badge share their times and can end each
  other's already, so the front adds no new way to be taken for another. Only who holds the endpoint without a badge can make one: the root task, which
  gives every asker another number.
- **The level is taken from the one before at once,** and given to the new one when a period has gone by since: up to 10 ms at a change of window. So no core has more
  than one first above the shared level in any period. If nobody had it, it is given at once.
- **The last change wins.** One that comes within the 10 ms only puts another name in place of the one that waits, and the moment stays. So
  there is no `LIMIT`, a caller that never stops cannot put it off, and it is given to at most one asker in a period.
- **Who does it when the moment comes:** the scheduler's own receive ends then (it has a deadline while a change waits), and it runs on its reserve for
  that; or the next request does it, if one comes first. It is at most one `SetPriority` for each core, and what failed is done again
  at the next round.

**The limits.** An asker has at most one `Front` time on a core, so on each core at most one first is above the shared level: 10 of 100 parts.

- **Those 10 are set aside on every core, always.** Deadlines have at most 65 less the reserves, not 75. Else either a deadline would be refused because
  of the window that happens to be in front, or an app would come to the front and be slow because of a deadline. The price is 10 parts
  for deadlines, also where no window is. The review agrees: to refuse the front on a full core would be seen at every change of window.
  The 10 is a value the scheduler is started with, for each core, so that a machine for audio can have less on purpose; nought
  means no `Front` time there.
- **Deadlines and servers are above and see nothing of it.** Their promise does not change.

**What it does not do:** a front app's other threads are ordinary; two screens with a person each have one front between them; an
input that a program makes itself is not the compositor's to judge.

**How it is checked.** On a host: the random calls to the books get the class, `FRONT` and failures, and from what the kernel was told alone no
core has two firsts above the shared level, no link is left on a context that is free, and no deadline is admitted beyond 65. On a boot: a key's
thread in front beside two busy ones is quick, and slow when another is in front (the control); a thread in front that always has work keeps its fair
share beside three busy ones, which fails with the note's rule; two changes in one period leave the last one in front, and only that one; an app that calls `FRONT` itself is refused; and a context that was ended
and given out again has no time but its own.

**Order:** the kernel's note with A and B; the books on a host; then, with the kernel's step, the rest.

**The kernel's answer** (its spec §8.4, on `main` as `14569b32a`): A and B are in. In one point it differs from A: a server that has the caller's pair and becomes ready after a wait of its
own goes to the first if that has time, like anybody. Nothing here speaks against it.

**As built** (`columen/cells/scheduler`, on the kernel's `SchedControl.SetSecond`).

- **The pair is made last,** after both have their words and levels, since the kernel ends it when a first that nobody has gets words. It ends
  it too when the first is unbound, when either gets a budget of nought, and when the last thread that had it goes. So `END` has no call for it.
- **A `Front` time is for one thread.** Whoever has it can unbind it, or end the cell it ran, and then has the small budget alone. `CHANGE` makes the pair
  again; otherwise the time is ended and another asked for. Whether it is still a pair is asked and not read from an error with several meanings (review finding
  C-SC-16, Medium, closed): the *second*'s place in a pair, which `SchedContext.Consumed` says
  (kernel spec §8.4), and which changes nothing. Only the scheduler makes pairs, so it is this one's. A pair that cannot be made is `FAILED`.
- **Words and a level are two calls,** in the order of kernel spec §8.4: a level that goes down is told before the words, one that goes up after them. So in between nobody has more than
  the old or than the new. The books count the old and the new until a period after the *second* call; if one of the two fails the time can only be ended, and both count until then.
  Tested after every call of the random runs, and with a clock that goes on with each call; planted and found: either order for both, the old words let go at the first call, and
  the period counted from the beginning of the request.
- **A thread that is late and catches up does not wait,** so it goes on with its second until it is ready again after a real wait.
- **What a change of front costs the reserve** (review). At most one level is told for each `Front` time of one asker: one for each core, and
  never more than 32, since there are 64 contexts and each takes two. One go tells 16 at most and what is left comes a period later or with the next
  request. By the rule of §15 the reserve has 500 less 150 = 350 us for one call; 16 at 5 us, an estimate from the measured system calls, are 80. So
  it holds for as many cores as there can be (64); a change on more than 16 takes a period longer for each step.
- **Nobody has a way to a context before its level is told,** which the tests assert after every call. An `ASK` that fails gives nothing out; a
  `CHANGE` that fails leaves a time that can only be ended, and the books count the heavier of both levels until then.
- **The deadlines of a core have 75 less its reserves less 10.** Before it was the smaller of 75 and what the reserves leave. That is
  35 on the first core, where the three servers' reserves are 30, and 65 on every other; it was 70 and 75.
  The old rule did not keep the limit of §20 (found while building, C-SC-13, fixed). A deadline on any core goes to
  the one with the most room. The reserves are on different cores since (§23), so it is 61 on the first (58 with the reserve of §15 as it is now) and 52 on the next two.
- A `Front` time counts as two of the times an asker may have. When it is ended, its first rests for a period, or its asker would
  have another whole budget by asking again.
- A time that is asked for by who is in front is up from the start.
- A level the kernel did not take is told again at the next request, or after a period. Nobody is put up before all others are down, and the period
  that is waited for begins then.
- **What is set aside is a number for each core** and not a count of times: ten askers that could be in front on one core take nothing from its deadlines, and neither
  does the one that is.
- **Tests:** 11 more on a host. After every call each core is looked at from what the kernel was told: no second budget above the shared level within
  a period, no pair in which one is free, no copy of a second, deadlines within what is left. 60 runs of 600 random calls with failures.
- **On a boot,** 3 checks more, 147 of 147 in all, and 12 more boots of 12: a cell that always has work goes on past its small budget; nobody puts itself in front; and a quarter of
  a millisecond of work every 20 ms, beside the root task, which always has work, is done within the period in front (4 to 12 ms at most in the software
  machine, where one step of the loader takes milliseconds) and more than 300 ms late while another is in front. The level comes a period after it is said, with
  no other call, so the receive with a deadline is in it.
- **`deadline-is-kept-beside-busy-ones` failed in 3 of about 50 boots in the software machine (2026-12-28), explained:** three emulators ran at once on four processors. Sampled from the host in six boots, a
  thread of theirs waited more than 5 ms for a processor 122 to 144 times in each, and 12 ms at most; the check has 2 ms to spare in a period, and one of the six failed. In two boots
  that ran alone there was no such wait. So boots that are to show times run one at a time. The check stays strict.
- **Planted faults:** 33, all found: 30 on the host, and 4 on a boot, one of them on both (it waits for ever; a wait that ends is taken for a failure; no pair;
  a level that is no higher).
- **The check takes the best of three tries.** In the software machine about one try in fifteen misses. Timed inside the scheduler: it wakes when it should, and its reserve then runs dry
  while it tells the level, once as a rule and five times in the worst (80 ms). Everything takes some twenty times as long there. On a real processor
  it was owed with one try under KVM, with how often the reserve ran dry meanwhile. **Run 2026-12-28** (two boots at b5b12ea1f): the first try did in both, the longest round took 0.57 and 0.74 ms, and the reserve
  ran dry 0 times. So 0.5 ms is enough.
- The boot's check that a number is given only once asked for less than the least budget, so it was refused
  for that and proved nothing; repaired. A share beside two busy threads is checked in the kernel's own tests and not on a boot here.

## 23. The servers' reserves on different cores (2026-12-28; built and reviewed)

Asked for in the review of §22: all three reserves were on the root task's core, 30 of its 100 parts, which left 35 for deadlines there, and one core carried
the worst case of all three servers.

- **Where.** The scheduler's reserve, the smallest, stays on the root task's core. The memory manager's goes to the next core that runs and the loader's to the one after that,
  round and round: on two cores the loader's is back on the first, and on one all are there. Deadlines then have 61 (58 now), 52 and 52 of the first three cores and 65 of the others.
- **When.** At the server's start its first time is on the root task's core as before; its reserve is put on its own core when it says that it is ready. The scheduler is told the parts of
  each core as before, at its start.
- **What changes for a server.** Nothing while it works on its caller's time, on the caller's core. When its caller goes away in the middle it goes on on its reserve's core,
  beside the callers and not behind them. The next caller's time brings it back.
- **What it costs.** In the software machine, two runs of two boots of 21 rounds each way in the order A B B A, the longest call of a round (`scripts/columen-cells-measure.sh`): no kind of call has a
  middle that is clearly higher in both runs, most are up to a tenth lower. A move between cores is dearer on a processor, so it is measured there again.
- **What a server keeps when it moves** (asked for in the review): `moved-in-a-call-and-all-is-kept`. A server with its reserve on the next core is called from the root task's core, the call is given up
  after a quarter of its work, and the server is called again: at once in every other round of 16. Else the root task, which is above it, spins first, so that work done meanwhile was done on the other core
  (0.7 ms of the 0.75 left). The server has one word in a vector register and in memory over the way there, and another over the way back; the root task has one of its own in the same
  register. Faults planted and found: the kernel does not save the vector registers on the other core (16 of 16 rounds), does not load them on the first one, and the reserve stays on the root task's core.
  Both calls are the root task's own, one after the other; a second thread that calls while the server is still on the other core is owed (Low).
- **Under KVM** (2026-12-28, girivs-ubuntu, b5b12ea1f, one guest at a time, two boots): the smoke is 149 of 149 both times, `deadline-is-kept-beside-busy-ones` among them; the move check has nothing out of place, with at least
  0.73 ms of a round's work done on the other core.
- **Tests:** on a host for every set of running cores up to six and every core of the root task; on a boot the parts of two cores and the check above; the smoke is 148 of 148.

## 24. Who says who is in front, and who may be (design, 2026-12-28; reviewed, nothing in the way; the root task's part built)

§22 has the call and a bit in the badge for who may make it. This says who gets that badge, how it names an app, and who gets
the class. There is no compositor and no supervisor on Columen yet, so most of it is for whoever builds those; what can be built now is at the end.

**May: the supervisor, from the signed manifest.** No new key in `atrium.toml`: a cell whose manifest lets it have a window (`graphics` with one of the `fresco` values) gets the
class `Front` in its scheduler badge, and one without never does. `Shared` and `Background` are for everybody. `Deadline` needs a
key of its own, with the parts of a core it is for, since it takes something from others for good; that key is not designed here.

**Now: frescod, and nobody else.** It holds the one badge with the choosing bit, which has no class: it can say who is in front and ask for no time with it. For its own threads it has another.

- **Why not Forum.** `forum-wm` names the window that is to have the focus, but frescod decides who gets the keys: a menu that is open, an embedded window that was
  given them, the lock screen, a window that has just closed (`Compositor::keyboard_window`). Two places that each know most of it would differ now and then. So Forum gets no new capability, and the front is by definition
  **the owner of the window that gets the keys**.
- **When.** Whenever that owner changes, after the keys go to the new one, and not at every key. Nobody with a window that takes keys: nought. A lock screen or a system view is a cell with a window like any other.
- **frescod never waits for it.** The call has a deadline of 1 ms and runs on its own time. If it fails or is late, the newest answer to "who" is said again with the next frame, until one call is
  answered. An answer of "it will be" (0) is enough. By §22 the last one counts, so nothing is queued.
- **The first key in a window just chosen** can come within the 10 ms in which the level is not there yet; it is then handled as today, on an ordinary slice. Accepted: the keys that follow are not.

**How it names an app.** frescod knows its clients by their badges at *its* endpoint, and the scheduler by theirs at the scheduler's. The supervisor makes both, so it writes the
scheduler badge into the client's row of the principal table (atrium-microkernel-system.md §3), which every server reads anyway. Then:

- a badge in that table is a name and no right: without the bit nobody can use it, and with it one can choose who is quick, no more;
- **the rule for every server** (from the review; the confused deputy of C-P-1): a badge that comes as a *word* counts only from the holder of a capability made for just that. Here that is the choosing
  badge. No server does anything "on behalf of badge N" for anybody else;
- **the scheduler badge is for scheduling and nothing else** (from the review). An app and its helper cells have the same one, and are not the same principal: no server keys a quota, a secret, a setting or
  anything but time by it. For those each cell has its own principal;
- a cell has one scheduler badge for its whole life, and **numbers are never given twice** (C-SC-17, Medium): so the name of a dead one raises nobody. The first design had 32 bits for the number.
  A system that opens every document in a cell of its own can use those up in months, and then starts no cell. The badge is packed now: 5 bits for classes and choosing, 7 for the parts, 8 for how many times, and
  **44 for the number**. At a thousand cells a second that is 557 years. After the last one there is none (`Numbers::give`), and a number too large is nobody's;
- a row marked dead, or one without the class: frescod says nought.

**When somebody ends** (from the review).

- **frescod:** the supervisor says nought in the same handling in which it takes the fault, before frescod is started again. Else an app that can make frescod fail would stay in front for as
  long as it can do that. A call that frescod had under way is over by then: its times and its way are taken back first.
- **The app in front:** the supervisor ends all its times (`END`), and with that nothing of it is above the others. It does not say nought for it: by then frescod
  may have named the next one, and that would be undone. The name that is left raises nobody, since the number does not come again.

**An app of several cells** (from the review). Navigator's engines are cells of their own and are fed by rings and notifications, not by calls; an app with workers is the same. If only the cell with the window were in front, the browser would
be slow though its window is quick. No new mechanism is needed, because **a time is a capability and the asker is the app**:

- One cell of the app, its main one, has the app's way to the scheduler; the others have none and do not need any. It asks for one `Front` time for itself and
  one for each helper that a person waits for, each on another core, and hands a helper its `SchedContext` when it has it started, or later (`Retime`).
- All of them are the times of one asker, so `FRONT` with its badge raises all at once, and lowers all.
- The row of the principal table of a helper cell has the badge of its *app's* asker. So an embedded window that has the keys names the app, and the app stays in front as a whole when the keys go from its own window to the page.
- A helper cannot take more than it was handed, nor end another's time. The main cell can take each back at any time (`END`), so a page in the background has an ordinary one.
- **To move it from one helper to another** (the engine of the tab that is shown now) the main cell keeps its copy of the context, with the write right, and does three things: `Retime` of the old helper to an
  ordinary time, by which the old one loses the first; `Retime` of the new one to the `Front` time; and `CHANGE` of that with the same words. The last is needed because the kernel ends a pair when nobody has the
  first of it (§22), and without it the new helper would have the small budget and nothing to go on with. In between nobody has more than before. Without this the first helpers to
  start would keep the front for ever. That a copy is revoked takes no time back from a thread; `Retime` or `END` does.
- **The front goes to the least trusted cell of the app, by design:** the engine that reads the web is the one a person waits for, and the one most likely to be taken over. It then has at most 1 ms in 10 on one core above
  the shared ones, for as long as the app has the keys and its main cell leaves it there. That is accepted.
- **What it costs:** an asker has one `Front` time on a core at most, as before, since only one first is above the shared level on each core. So as many cells of an app are quick
  as there are cores, and on a machine with two cores the window and one engine are. A third is refused the class there and asks for `Shared`. That the kernel
  gives each a core of its own is also what one wants of them. One `Front` time counts as two against the most an asker can have, so the supervisor sets that to twice the cores and what else the app needs.
- A helper that is *called* works on its caller's time and needs nothing. Work handed over without a call to a cell of *another* app is ordinary.

**The deadline lane of forum.md §2.5** (the focused window's frames on time) is another thing: a promise with a budget, for a frame clock, asked for as `Deadline` and refused
when there is no room. The front is a level for the moment after an input and never refused. A game has both.

**What each can do if it is hostile.**

| who | can | can not |
|---|---|---|
| an app | be in front while it has the keys, as any app; ask for `Front` times up to its limit | say who is in front; have more than 1 ms in 10 on a core above the shared ones; keep it when the keys go |
| frescod | keep an app of its choice in front, or change it all the time | break a deadline, take more than 10 of 100 parts of a core, use up the scheduler's reserve (at most 16 levels a request, one change in a period) |
| Forum | choose who has the focus, as today | reach the scheduler for it |

An app learns nothing new: it is told of the focus already.

**As built,** in the root task and the scheduler's crate, which stand in for the supervisor:

- `Asker::of_cell(number, Manifest)` is the one place where a manifest becomes rights: `Front` only with a window, `Deadline` only with parts for it, never the choosing bit. `Asker::chooser(number)` is the other kind, with no class. A badge with
  both is no badge (`from_badge`).
- **On a boot** (`only-who-is-chosen-is-in-front`): four cells of the loader's. One has the choosing badge and nothing else; it asks for a time and is refused, and then says each name it is told. Two have the badge of a
  manifest with a window and a `Front` time each; a fourth is a server that both call for half of their work. The root task always has work meanwhile, among those that share. With one of them in front, its round, the half done by the server included, takes
  about 1.5 ms in the software machine, and the other's over 60 ms at the same time; then the other way round. With the name of an asker that has ended both are slow.
  So the one that has the keys and the server it calls are above the others, and nobody else is.
- **Then the move:** the first one's asker gives its `Front` time to the second cell by the three steps above. In between the kernel says that there is no pair, and at the end that there is one; with that asker in front the second cell is
  quick from then on, and the first is slow in every round.
- In the software machine a round in front is quick in about four of five: the kernel for tests writes a line at every turn, on the thread's own time, and that is most of the 1 ms. Two quick rounds of eight are
  asked for, and *every* round of whoever is not in front has to be slow.
- **Planted and found:** every `Front` time raised, no name taken, a number given twice (that the first version of the check did not find: it let the slow ones have another try too); a move without its last step.
- `budget-changed-to-and-fro` failed once in some 40 boots: what is seen from outside had a stall of the machine in it (369 of 1000, the kernel's own count 265). It takes the least of three now; the kernel's
  count has to be right each time.
- **Two checks that could fail by themselves** (found after the push, fixed). (a) This one: when one cell was late with its call, the root task listened for it, heard the call by which another only waits for its time, and gave up
  (`why answer 4`, 1 of some 30 boots; always with the chooser made 60 ms late on purpose). A cell heard that way is told to wait again now, and a round that was not made ready a period before it begins is not judged.
  How many rounds in front were quick went with the speed of the machine, 0 to 8 of 8, so it goes on until there are two of each kind, 24 rounds at most; every other round still has to be slow.
  (b) `deadline-is-kept-beside-busy-ones` missed 4 of 16 periods in 1 of 18 boots, the longest taking 43 ms. A pause of the whole machine by `SIGSTOP` does the same: one of 20 ms gave 3 misses and 44 ms (or 2 and 24), one of 4 or 8 ms none.
  The budget has 2 ms to spare; what a pause takes beyond that is paid by waiting for the next period. That the one boot had such a pause was not seen, only that it looks the same. The check prints each try and asks for one of three without a miss; a root task above the deadline
  misses in all three. What this gives up: a fault that misses in one boot of many is a printed line, not a failure. So the smoke script counts them (from the review): `COLUMEN_CELLS_BOOTS=9` boots nine times, and more than one that needed another try
  fails the run; under KVM none may.
- Owed: the check with an app of two cells on two cores on a boot (on a host the books raise all of an asker's times); the same under KVM.

The rest (the word in the principal table, the call in frescod) goes to the supervisor's and frescod's own notes when those are written for Columen.

## 25. Shares by app (design, 2026-12-28; reviewed twice; built, the code at the reviewer)

**What is wrong now.** Turns are by thread. An app with eight busy threads on a core gets 88 parts of 100 beside an app with one (§20, point 6). Whoever makes more threads gets more, which a hostile
app does on purpose and a build does without meaning to.

**The rule:** on each core every *asker* (§24: an app with all its cells is one) has one share of a turn, and its threads that are ready at the same time divide it. The kernel has no part in it: the scheduler tells it shorter slices.

**The hard part is "ready at the same time".** The scheduler sees no queue, only what each time has used (`Consumed`). `scripts/columen-cells-shares.py` simulates one core with a switch of 25 us, shares of 4 ms and a look every 100 ms
(parts of 100, by app; the fair answer is an equal part, or less for who sleeps):

| load | as now | by count of threads | by use | by turns | by turns, back by halves |
|---|---|---|---|---|---|
| 1 busy; 8 busy | 11, 88 | 49, 49 | 48, 49 | 48, 49 | 48, 49 |
| 1 busy; 1 busy and 9 that sleep | 50, 50 | **88, 11** | 50, 50 | 50, 50 | 50, 50 |
| 1 busy; 8 of which one is ready at a time, 30 ms each | 53, 46 | **89, 10** | **79, 20** | 53, 46 | 53, 46 |
| four with 1 busy; 8 together for 0.1 s of every 0.2 | 17 each, 32 | 22, 9 | 17, **32** | 17, **32** | 22, 10 |
| four with 1 busy; 1 busy and 7 more for 0.1 s of every 0.2 | 14, 42 | 22, 10 | 16, **35** | 16, **35** | 21, 17 |
| two with 1 busy; 8 busy, each ended and made anew every 50 ms | 10, 78 | 45, 9 | 13, **74** | 11, **78** | 11, **77**; with the number kept 32, 33 |
| two with 1 busy; 8 asleep for 1 ms before and after each look | 10, 78 | 44, 10 | 33, 32 | 32, 34 | 33, 33 |

- *By count* punishes every app with threads that sleep, which is every app with a window.
- *By use* (the sum of what its threads used, by the largest) takes a thread that hands over to the next for two at once.
- **By turns:** the turns a time had are its use by its slice. The one on the core that had the most was ready the longest, and an app's threads ready together are the sum of its turns by that most. It needs only `Consumed.ran`.
- **Back by halves:** the number for an app goes up at once and comes down by half of the way at each look, and not at all in a look in which the app was ready for less than 9 parts of 10. Without that, an app that is
  busy in every second look has long slices in just those.

- **The number is the asker's, for a core, and outlasts its times** (from the review). The scheduler keeps a table of its own, one row for each asker and core: the number, and the turns used since the last look, those of times that ended or whose slice changed
  included, each by the slice it was used with. A new time is handed out with the slice of now. A row without times is forgotten after 1.6 s, so ending everything gains one look in 1.6 s. A full table gives a new time its share by the count of threads.

**Why another's thread is the yardstick** (asked in the review; an app's own use alone is the column "by use", which takes a thread that hands over for two at once and gives that app 20 of 100 for 50). What a hostile thread can do with it:

- *Have fewer turns than it could:* then somebody else's are the most, at worst those of the app itself. That is "by use", never worse. It takes nothing below what that column shows.
- *Have more turns than a thread that is always ready:* turns come from the queue, and nobody has two in one (that was not so before the changes of §26), but for a call to a server: that goes on at the server's level when the slice is used up. So at most the length of one server's step a turn. With steps
  of 0.1 ms and slices of 0.5 ms the simulation gives 28, 35, 35 for three equal apps of which two have eight threads, and one of those calls all the time. With 0.5 ms it would be 19, 39, 39: the bound is an app's threads times the least slice and one server's step.
  The yardstick is not the cause (all numbers change by the same factor) but the least slice: nothing shorter is left to tell. In numbers of a processor: with a slice cut to 0.5 ms and a call of 0.9 ms (the loader's longest, §15) a caller runs two slices on end, paid from its own budget, and since §26 gives up a turn for each. (This said that the step beyond the slice is on the server's reserve and nobody pays for it, C-SC-18. It is not: measured in §27.)

**Whose is a server's work on lent time?** The caller's asker, by the context: `Consumed` counts by context and knows no thread.

**As it would be built:**

1. **One core in one period of the scheduler's reserve** (16 ms), round and round, over the cores where two askers have shared times and one of them has two or more; each of those at most every 100 ms. So with more than six such cores a look is later than 100 ms: 0.4 s with 24, 1 s with 64. No other core costs anything.
   If nothing ran on a core since its last look, the next is after twice as long, up to 1.6 s.
2. A look reads `Consumed` of the shared times of that core (at most 16, `MOST_ON_CORE`) and tells the kernel the slices that differ by more than an eighth, at most 16 calls. There is **no look in a period with a change of front** or with a level still to be told: it waits for the next. So the
   reserve has to hold the larger of the two and not the sum. How long the largest look takes and how often the reserve is dry is measured on a boot, as for the front, before it goes to `main`.
3. The second context of a time in front is a shared time like others and counts. The first is not: its bound is its own (1 ms in 10, one for each core and asker).
4. No slice under 0.5 ms: at 25 us a switch that is 5 parts of 100 lost. So more than eight busy threads on one core are still more than one share (16 beside 1: 64 of 100, not 94).
5. **A share is the same for everybody, 4 ms.** Now an asker names its slice up to 10 ms, and so its weight. The bound of the shared class comes down to 4 ms: asking for less gives less, asking for more is refused. An app that may be late has the background class. When weights come
   they are in the scheduler's books by asker and not in the badge, which stays a name (from the review).
6. The books of the admission do not change: a shared time has no parts in it. `Change` by an asker says what the slice is divided from, not what is told.

**What it does not do:**

- Nothing across cores. An app with a thread on each of eight cores has a share of each. How many times it may have at all is in its manifest.
- No credit for sleep. An app that is ready half of the time gets half of its share. Who waits for a person has the front (§22), who has a deadline declares it.
- For up to one look (100 ms) after eight threads wake for the first time they have eight slices.
- The simulation is one core with whole turns. It is an argument for the rule, not a number for a product.

**To be checked:** host tests of the rule against the table's loads and of a time that is made, ended or moved between two looks; on a boot, one app with one busy cell beside one with three, on one core, by the kernel's own count: a half each within
five parts, where it is a quarter and three quarters without the rule; and that a sleeping cell more costs its app nothing. Planted: no division, by count, a number that never comes down. Also planted: a number that ends with its times.

Looks at times that nobody can know (a quarter earlier or later at random) change nothing in the simulation, since a look counts all that was used since the last and not who is ready just then. They are left out.

**As built** (`scheduler/src/shares.rs` has the rule and the table, `lib.rs` the looks):

- A look goes in steps of 32 calls of the kernel at most, one step in 16 ms, on the reserve. With 16 shared times on a core or fewer that is one step; there can be up to 64 on one, and then it takes several, and what is read last had a little longer to run.
- The times ended, changed or asked for are read then, so what a time ran counts for its asker also when it is gone, and by the slice it had. That is one call of the kernel more in `Ask`, `Change` and `End`, on the caller's time.
- An asker that never leaves a moment without a request would hold up the looks, which come when nobody asks. One that is overdue by 100 ms is taken before the next request, on that caller's time.
- A slice that the kernel does not take breaks nothing: the one it has is a slice as well. It is told again at the next look.
- Only a time that is as it was given can be told a slice, and of a pair only the second, never the first with its small budget. The books say so themselves: a row has the slice that was asked for (`Row::asked`) only while that holds, and loses it in the step that begins its end or in which something of it breaks. A slice told to one that ends would give it time again.
- How many slices the kernel did not take is counted and said (`State`), and a boot prints it: `root by app ... and untold 0`.
- An app alone on a core has whole slices. The table remembers an asker without times for 1.6 s.
- The longest slice of the shared class is 4 ms. The loads of §17 that ask for more, for a weight, are refused now; they belong to that comparison and are not run again without a way to say a weight.

**Checked:** the loads of the table above against the rule itself; the whole scheduler with threads that take turns by the slices the small kernel was told (a time in front among them, two cores, everything ended and asked for again, each kind of failure at each of the first
twelve calls of a look); the random tests with 3000 seeds each, every time. **On a boot** (`an-app-has-one-share`): one busy cell of one app beside three of another: 473 to 500 of 1000, and about 167 for each of the three, by the kernel's count; without the division each of the four has about 250.
**Planted and found:** no division (also on a boot), a number that never comes down, one that comes down at once, one that comes down in sleep, one that ends with its times, the use of an ended time lost, a slice for one that ends, for one that broke, for its second, for a first and for a deadline, slices not taken and not counted, a look beside a change of front, a step without a limit, looks held up by requests.

More seeds first showed a promise to a deadline that did not hold, also with the code on `main`. It was the test: it counted a time whose level the kernel had refused, which was answered with `Failed` and which nobody has.

**Owed:** how long the longest step takes on a real processor, and whether the reserve holds it (in the software machine it ran dry 5 to 24 times in a boot, 3 to 5 without the looks); C-SC-18 with its figure by asker (done, §27).

## 26. Who calls a server kept the core (C-SC-19 and C-SC-20, found and fixed 2026-12-28 and 29)

Found while counting C-SC-18. A shared time has as much budget as period, so the kernel fills its slice again at once when it ends. If that
happens while a server works on the time, the server goes to the end of its own level, where it is alone, and goes on; and its answer puts the caller
in front again, since it "goes on with the turn". So the turn passes only when a slice happens to end while the caller itself runs, and a thread
that calls a server without a pause keeps the core for many slices. §25 does not correct it: its yardstick is the thread with the most turns on the core, and that is then the caller.

**Measured** in the software machine at `8cb51b3b5`: four apps with a thread and a 4 ms slice each, of which one calls the loader without a pause and three only compute. By the kernel's
count the caller had 762 to 879 of 1000 in seven boots, where 250 is fair, and each of the others 36 to 86. At one level with slices of 500 ms another thread
waited up to 16 s for its turn. The loader's reserve was not used at all: with whole slices the caller pays for the server's work and only keeps the turn, so the unpaid step of C-SC-18 does not arise here.

How much depends on how much of its time the caller spends in servers, which is what the cause says. Three boots each, in 1000 for the caller:

| the caller | had |
|---|---|
| calls the loader, which calls the memory manager (two servers) | 843, 883, 893 |
| asks the loader for its state, answered by the loader alone | 528, 455, 466 |
| the same, with a little work of its own after each answer | 391, 351, 403 |

The reviewer has it as **C-SC-19, High** for the shared class. Deadlines are not concerned. C-SC-18 stays an item of its own, for budgets below the period.

**The way out is the kernel's**: when a budget ends, every thread that waits in a call with that time joins the end of its level when it
goes on. The server still finishes on the new slice, and nobody's reserve pays. A period a little longer than the slice would also pass the turn on, but would put every cut call on the servers' reserves; not done.

**With the kernel's change** (`1246198d6`, kernel spec §8.3 point 7) the turns are even: 40 slices ended for the caller and 40 for each of the others in the same time. But each of the
caller's was 7.2 ms long and each of the others' 4.0, so it still had 374 to 393 of 1000 with one server and 394 to 399 with two (two boots, slices and time by the kernel's own counts). A call of the
loader's for its state takes 0.3 ms there, so what a server does after a slice's end is not the reason.

**The second cause:** the budget is filled again when its period has gone by, also in the middle of a turn. A period goes by on the clock, and what a budget is charged leaves out the
kernel's own part of each switch. So with a switch every moment a 4 ms period ends before 4 ms are used up, the next step of the call fills the slice again (`Kernel::begins`), and the turn goes on. A thread that only computes uses its slice in just its period and never sees this.

**Tried** in a scratch copy of the kernel: where the budget is as long as the period, `begins` leaves the slice as it is, and it is filled only when it is used up. Four boots, all checks good: 248 to 251 with one server, 248 to 252 with a little work, 282 to 297 with two
(there a call is long, and one that takes several slices gives up one turn for all of them). Leaving the slice but beginning a new period is wrong: a slice that ends then has to wait for the period, and calls are cut (`who-takes-nothing-holds-nobody-up` failed in both boots). Handed to the kernel thread.

**The third cause:** a call that took several slices gave up one turn for all of them, so a call of *m* slices had *m* of *m* + 3 beside three others. The kernel thread showed it in the model's clock with a chain of two servers.

**Fixed** in the kernel in three steps: `1246198d6` (the turn ends with a budget that ends while it is lent), `6abd02c01` (a budget as long as its period is filled only by its end) and, on `main` with `9c6562cdc`, one turn given up for each budget that ended while
others of the level waited (kernel spec §8.2 point 4 and §8.3 point 7). The price of the second: a thread that wakes has what is left of its slice and not a new one, so it waits one round of its level once for each slice it runs.

**The boot checks it,** 220 to 280 of 1000 for the caller in each of the three ways: `who-calls-two-servers-has-its-share`, `who-calls-a-server-has-its-share`, `who-calls-and-works-has-its-share`. In thousandths, in the software machine:

| the caller | as found | after the first step | after two | after three |
|---|---|---|---|---|
| through two servers | 762 to 893 | 394 to 399 | 285 to 393 | 247 to 260 |
| one server | 455 to 528 | 374 to 393 | 246 to 252 | 246 to 251 |
| one server, and works | 351 to 403 | 332 to 352 | 246 to 252 | 247 to 251 |

**Who tries to be rid of what it owes (C-SC-20).** The count of owed turns was the thread's, so a second thread of the same app could wipe it by stopping and starting the caller, or by taking its time away and giving it back.
Caller through two servers, the app's two times added up, in thousandths: 283 to 292 by the first way and 288 to 297 by the second, where the same helper that only yields left 259 to 267. A reset that the caller itself asks for costs it (87 to 150), because by the time it runs
again the turns are given up. Fixed in the kernel with `261c3851f`: the count is the time's, and a turn is given up only at the front of the queue. The boot check `who-starts-again-has-its-share` does both ways in turn: 256, 266 and 269, and 301 to 304 on the kernel before the fix, where it fails.
It also fails if the helper did not run.
*2026-12-31:* in one boot of the software machine it was 214, below the 220 it asked for in a look of 800 ms. In forty seconds of the same, looked at every 100 ms with nothing else on the machine, the looks of 800 ms lay between 214 and 271: too short a look, about 50 turns for each app.
A longer look alone was no better: with *half* of the fault put back (a stop, or a time taken away, wipes what is owed; the turn is still given up only at the front) it caught one of three, since that gives much less than the 301 to 304 of the whole fault. Sound and half broken in turn, a boot each, after 3.2 s to settle and with a look of 6.4 s, in thousandths:

| kernel | six boots |
|---|---|
| sound | 258, 262, 260, 259, 244, 258 |
| half of the fault | 279, 272, 288, 265, 283, 279 |

So the check looks that long now at this one way, with the limits of the others, 220 to 280. It is a smoke check: it catches the whole fault and mostly not half of it. A limit between the two rows would be fitted to these twelve boots and too near to both (four more sound boots had 237 to 264).
The net for this is the kernel's own search for the worst moment, in the lockstep suite. With the same half of the fault in the kernel alone, all three of its tests of owed turns fail at the first stop of a caller that owes one. Owed: a pair in one boot, the caller with a helper that resets beside one with a helper that only yields, and a limit from 20 boots of each kind.
In the forty seconds, with this task awake every 100 ms, the resets cost their app 23 of 1000 against a helper that only yields (238 against 261). Why is read from the kernel and not measured: who is stopped or has no time leaves the queue and joins it again at the tail. Only who holds the thread or its time with the write right can do that to it.
Not in the boot check: a helper that waits a fixed time after a signal before each call, to meet the caller while it waits with a debt. The kernel's model covers when the reset comes instead (at 2, 20 and 100 % of the steps at which the caller is queued, calls of one to four slices: it never gains).

**Owed:** the same under KVM.

## 27. What a server's reserve does for whom (C-SC-18, measured 2026-12-29)

**A slice that ends in the middle of a call costs the server nothing.** The server keeps the caller's time and goes on when that is filled again, at once for a shared time and in the next period for a deadline (kernel spec §6.2b). Its reserve is used only when the call
itself ends early: by the caller's own deadline for it, or because its time is taken or its cell ended.

One asker beside three that only compute, on one core, in the software machine at `f4785bb31`; what each had in 1000 of a core for 0.8 s, and the reserves of the loader and the memory manager in the same time, by the kernel's counts:

| the asker calls loader and memory manager without a pause | its own time | the two reserves | boots |
|---|---|---|---|
| shared, 4 ms | 227 to 240 | 0 | 3 |
| in front, 0.5 ms (without and with waits) | 6 to 15 of the small budget; the second was not counted | 0 | 3 and 3 |
| deadline, 0.5 ms in 5 (without and with waits) | 94 to 99 | 0 | 3 and 3 |
| **and breaks off each call after 0 to 1.5 million counts:** | | | |
| shared, 4 ms | 106 to 119 | 49, 64, 74 | 3 |
| shared, 0.5 ms | 38 to 40 | 17, 20, 24 | 3 |
| deadline, 0.5 ms in 5 | 99 to 101 | 43, 52, 58 | 3 |

So who breaks off its calls gets up to six tenths of its own time on top, unpaid. The shared one still has less in all (at most 193) than the 250 it has by calling properly; only a deadline gains, and only work that nobody hears the end of. The most it can come to is
the reserves' own size, 125 of 1000 of a core for each of the two servers, on whichever cores they are. What it does to others is the older finding C-L-4: they wait while the server ends the request at its reserve's rate. That was not measured here.

**Decided by the reviewer:** C-SC-18 is closed into C-L-4 (Medium), and the kernel is to charge that work, as a debt, to the context the call was cut from. The scheduler needs nothing for it. Then a boot check: an asker's own time and what the reserves spent for it are together no more than it was given.
**The boot check** (2026-12-29, `who-breaks-off-pays-for-it`; the kernel charges it since `893c6511c`): one of four askers breaks each call to the loader off after 40,000 counts and waits a while, so that what it runs itself is about as much as what the two reserves spend for it. What the kernel counts for it was 2.10 and 2.23 times the reserves' part, and 1.16 and 1.19 times on the kernel before, in two boots each; the line is at 1.5. That "own time and reserves are together no more than was given" can't be looked at directly: the charge is in the own time by now. An earlier form, which added up all that ran on the core, was within the noise of what the kernel uses itself.

**On a real processor that check had nothing to judge** (2026-12-30, nine KVM boots, it failed in each): what was left of a call when it was broken off was so little work there that the reserves had 0.14 % of the time, and its own part was four times that. A run of a second also can't tell the two kernels apart on every machine: two other forms of it, tried in the cloud against a kernel without the charge, were too noisy. Since then the calls are looked at one by one. The caller is alone on the core, the root task holds it between any two calls until the reserves are whole, and reads what the kernel counted for the caller and what the reserves had. Every second call is one for which the loader does nothing, the others are the beginning and the end of a cell. Of 24 calls the third for which the reserves had the most is held against the third for which they had the least: what is counted more for the caller is what they had more. In the cloud that was 0.89 to 1.48 times with the charge (fifteen boots) and 0.06 to 0.41 times without it (four): the second is what a longer call costs the caller itself, and is in the first as well. So a kernel that charged twice would come to 2 and more; the lines are at 0.65 and 1.7. If the two thirds are too close together the check fails, since it could not tell. Under KVM it is 1.34, 1.39 and 1.42 (three boots, 2026-12-30).

**A better measure** (2027-01-01). One cloud boot had 1.78 and failed, and one under HVF on arm64 1.85; sixty old boots lay between 0.88 and 1.78, so no line parted them from a kernel that charges twice. What a longer call costs the caller itself was in the figure. Now the caller says how long each call was under way, and that is taken off what it is charged; so is what the kernel counts besides, by the calls for which the reserves had nothing. Of each other call it is what remains in parts of what the reserves had, and the middle one counts. In the software machine, over the same images but for the kernel:

| the kernel charges it | the middle one | boots |
|---|---|---|
| once | 0.59 to 0.83 | 7 |
| never (planted) | below 0 | 3 |
| twice (planted) | 1.58 to 1.84 | 5 |

It is less than 1 because the time a call is under way has some in it in which the caller waits. The lines were at 0.25 and 1.2.

**What is taken off, put right** (2027-01-01). Three boots under HVF gave 0.35, 0.49 and 0.53, near the lower line, and the reason was the check's own. It took the third of the calls for which the reserves had *least* for those that had nothing. On the Mac only one to three of 24 calls have nothing, so the middle one of that third was a whole call, and it was taken off every other one. Now only the calls for which the reserves had nothing count as such, which gives 0.97 to 0.99 from the same lines. So that there are some on every machine, each fifth call is one for which the loader does nothing and is let go to its end, and not broken off. The other four begin a cell and end it, of 40 calls in all. With that, in the software machine:

| the kernel charges it | the middle one | boots | calls it is the middle of |
|---|---|---|---|
| once | 0.64 to 1.09 | 5 | 21 to 25 |
| never (planted) | 0 to 0.01 | 3 | 23 to 25 |
| twice (planted) | 1.70 to 2.05 | 5 | 24 to 27 |

The lines are at 0.25 and 1.35. With fewer than three calls for which the reserves had nothing, or fewer than six others, the check fails: it has nothing to judge by. Under HVF it is 0.97 with the right kernel and 1.93 with the one that charges twice, over 32 calls in each.

Owed under KVM: how long other askers wait while a reserve is drained so.
