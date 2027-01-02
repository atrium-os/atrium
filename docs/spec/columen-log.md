# The first service on Columen: a log cell

**Status: built (§13), 2026-12-29.** Shankar chose the log as the first service (2026-12-29, 13:04Z). The note was reviewed before it was built. Research track, as all of Columen.

**Proposed name:** Acta (the *Acta diurna*, Rome's posted daily record), to be added to [NAMING.md](../NAMING.md) if it is taken. Below it is "the log".

**Builds on:** the [supervisor](columen-supervisor.md), whose plan it is the first entry of; the [loader](columen-loader.md); the [scheduler](columen-scheduler.md); the kernel spec for calls and reserves (§6).

## 1. Which service, and why this one

What is there: a kernel, the root task, memory manager, loader, scheduler and supervisor. The supervisor can start and restart services, and there are none.

| candidate | what it gives | what it waits for | place |
|---|---|---|---|
| **log**: keeps the last lines of every cell | every later service and driver can say what went wrong. Today a cell on an ordinary kernel can't say anything at all (`SAY` is in test kernels only), and of a cell that stopped nobody can read why | nothing | **first** |
| **serial console driver** | the first driver, and the way for the log's lines to leave the machine | x86 serial ports are I/O ports: the kernel hands them out by the range (kernel spec §7.4). A PCI or memory-mapped one needs the device manager | second, with the device manager |
| **store** (Tessera) in memory only | files: the plan's programs need not be built into the supervisor; what most services stand on | a way to share memory between cells, state that survives a restart, the principal table, and the rest of Tessera's decoders in Rust. Without a disk nothing it keeps lasts | the first big one, after the driver of a disk |
| **block driver** (virtio) | the disk | the device manager; DMA behind an IOMMU for a virtio device | before the store |
| **verifier** | takes the right to make code runnable from the loader | worth it once programs come from files; today the loader has a fixed list of hashes | with the store |
| **Arca** (secrets) | keys that are used and never read | a disk to keep them on, persons and personas | after the store |
| **clock** | the time of day | a hardware clock, so a driver. Counting time needs no service: a cell can read the counter | later |
| **name service** | | the plan does its job, on purpose (supervisor §3) | not at all |

**The log first, for three reasons.** It waits for nothing. The two hard ones after it, the device manager and the first driver, are much slower to build without it. And it is small, a few hundred lines, but has what every service will need, so those things are settled on something that may fail without harm: many clients that do not trust each other, a right to read apart from the right to write, and state that outlives the instance.

**What it is not:** nothing a person sees. With no console its lines can be read by a cell on the machine and by nobody else until the serial driver is there. In a test kernel a reader passes them to `SAY`.

**If Shankar would rather see something sooner:** the device manager with a serial or framebuffer driver is the runner-up. It means asking the kernel thread for more first, and building it without a log.

## 2. What it does

- It keeps, in memory, the last lines of each entry of the plan, and gives them to whoever may read.
- **One ring for each entry**, of a fixed size (16 KiB), and not one for all: a cell that writes without a pause pushes out its own old lines and nobody else's. The ring belongs to the entry and not to the instance, so the last lines of an instance that stopped are there when the next one runs.
- **Who said it is told by the badge** and not by the line. The badge holds the instance's number, its low five bits are the entry, and the name of an entry is asked of the supervisor (`List`). So the principal table is not needed yet: it is needed when an answer depends on a person or a persona.
- **The log puts the time on each line**, the processor's counter when it took it.
- It parses nothing. A line is a severity, a number and some bytes.

## 3. What it hears

| who | call | words | answer |
|---|---|---|---|
| whoever has the name | `Say` | severity (1 to 4); a code of the cell's own; how many lines it lost before this one; length; up to 224 bytes | the epoch |
| who may read | `Read` | an entry; a line's number | the first line from that number on: its number, time, instance, severity, code, length, bytes. Nothing if there is none yet |
| who may read | `Bounds` | an entry | the number of its oldest line and the next one's; how many were pushed out; how many its cells said they lost |

- A line's number grows by one within its entry. **A gap is seen:** who asks for line 10 and gets line 14 knows that four are gone. Numbers begin at the epoch times 2^40, so none is used again after a restart.
- Everything else, a length beyond the limit, an unknown entry or a capability in the message is `Refused` and changes nothing.
- **Bytes stay as they came and are hostile.** Whoever shows them escapes what is not printable, so that no cell steers the reader's terminal. The client library does it, in one place.

## 4. Saying a line must not hurt who says it

- **It is a call, on the caller's time.** The log is a passive server: a cell that writes a lot spends its own time on it, also when it breaks its calls off (C-L-4). A `Send` without an answer would run on the log's reserve, which is everybody's, so there is none.
- **It costs two switches between cells**, some tens of microseconds. A thread with a deadline, such as audio, does not log from its loop: it keeps its lines and says them from another thread, or later. The library says so.
- **A line is never worth a failure.** The library's `say` returns nothing. The call has a short deadline (20 ms); if it fails, the line is dropped and counted, for the next second no other is tried, and the first line after that says how many were lost, which `Bounds` adds up for the entry. A cell that never says a line again can't tell of its loss: then the new epoch in the numbers and the supervisor's events (§6) show that the log was away. So a service with a dead log runs on nearly as fast as with one.
- **Nobody waits long in its queue.** Work for each call is bounded by one line. So whoever floods it delays another by one line for each thread that floods.

## 5. Who may read

A cell can receive on one endpoint only, so "may write" and "may read" can't be two names. **The right goes into the badge:** an entry's `uses` gets a few bits of rights, which the supervisor puts above the instance's number (bits 44 and up; the number has 44, as at the scheduler). A service sees both and nobody can change them. The supervisor does not know what a service's bits mean.

This is for all services and not just the log, and it touches one thing that is built: what the loader says of a stopped cell's caller (`AT_WORK`) is a badge, so the supervisor must take the number out of it before it looks for whom to blame. 

**A badge is a type of the runtime** (reviewer): `InstanceBadge`, with `number()`, `entry()` and `rights()`. The supervisor mints through it and services get no other form of it, so no place can take a badge with rights for a number. That holds for the caller in `ReadFaults` and `AT_WORK`, for the entry in the low five bits, for `LEAVE`'s range at the scheduler, for the records of `CutOffs` and `Events`, and for every service that keeps something by badge. A lint or a test of the sources refuses to compare plain numbers of badges in a service. One test: a client with every right set is blamed, counted and kept exactly like one with none.

In the plan the only readers are the tests', and a reader sees every entry. **Before `cell` or any other reader that is no test, the right to read is given for each entry.**

## 6. What the supervisor knows goes another way

The most useful lines are the supervisor's: this cell stopped, with this fault, at that one's work; it was started again; it was given up. **It does not say them to the log.** It waits for nobody it starts (supervisor §6), and that the log itself stopped could not be said there.

It keeps the last 16 events of each entry in its own memory, so that a cell that stops over and over pushes out nothing that says why another did, and whoever manages reads them with a new call, `Events`, as `CutOffs` today. A reader puts both together by time. Each event is a time, an entry, an instance, what happened, and two words of detail.

The four cells below the supervisor say nothing either: when one of those stops, the machine stops, and the kernel says why.

## 7. When it stops

- It starts with nothing it must fetch, so it is there again at once. Its clients lose at most the lines of that moment.
- **In the first form its rings are gone with it.** That is the wrong thing for a log and is accepted for one step only.
- **Then: memory that outlives the instance** (supervisor §5b). The loader keeps an account of its own for a cell's number, which `End` leaves alone, and maps its pages into every new instance. They survive a new start of the supervisor as well, since the numbers there stay the same. The store and Arca will want the same. It comes before any service relies on reading the log after the log's own restart.
- **What the last instance left is hostile input:** it may have stopped in the middle of a line or after writing anything anywhere. The new one checks each ring, takes what is whole and empties the rest. A ring must not be able to stop the next instance too: it would be given up after the sixth time.
- The manager maps an account's pages into one address space today. How it is to be another one later is for the note of that step, with the reviewer.

## 8. Private things

- **No secrets in a line.** That is a rule for who writes; the log can't check it.
- Lines are in memory only and gone when the machine is switched off. Nothing goes to a disk before it is settled whose key it lies under.
- **Apps get no way to it in this form**, only services of the system. What an app of a persona says belongs to that persona, and keeping those apart needs the principal table.

## 9. What it costs

16 KiB for each of up to 32 entries: 512 KiB, one 2 MiB chunk with its program's data beside its other chunks. A reserve of 1 ms in 20, as the other servers' (§13 says why not less), used only from `Ready` to the first receive and for calls that were broken off; checked against the plan's sum. To be measured: a `Say` from end to end, and how much slower an honest caller gets beside one that floods.

## 10. How it is checked

- **On a host:** the rings against a plain list as a model, with random calls of random askers, lengths at every limit, full rings, wrap-around. One that floods leaves every other ring as it was. Every message that is no request changes nothing. Later: rings of random bytes for a new instance to start with.
- **On a boot:** cells of the trial say lines and a reader finds them under the right entry and instance; the last line of a cell that then faults is there after its end; one that floods pushes out nobody else's; who may only write is refused a `Read`; the log is made to fault, its clients go on, and what they lost is counted; the supervisor's events name the fault.
- Faults planted for each check, beside an unchanged copy that must pass.

## 11. Order of building

1. Rights in a badge (§5), in the plan and the supervisor, and the blame rule's test for it.
2. The log's logic as a library, with its model test, and the client library.
3. Its program, in the trial's plan and as the first entry of the real one; the boot checks.
4. The supervisor's `Events`.
5. Memory that outlives an instance: a note of its own, then the rings in it.

After that the device manager and the first driver, whose note begins with what the kernel has to give for a serial port.

No change of the kernel or its ABI is needed for 1 to 4.

## 12. Questions and answers

**For the reviewer**, answered on 2026-12-29 (nothing against the note):

- **L1.** Rights above bit 44 of every service's badge: yes, as a type, see §5.
- **L2.** The supervisor's own events are better than a `Send`, which would run on the log's reserve and fail just when the events matter.
- **L3.** The loss of the rings is accepted for steps 2 to 4: the last lines of a *client* that stopped survive already, since its ring is the entry's.
- **L4.** A client that stops the log is cut off from it like from any service; the events name it. Enough.

**For Shankar**

- **Which service first.** Answered: the log. Then the device manager with a serial driver, then the disk and the store.
- The name.

## 13. As built (2026-12-29)

Steps 1 to 4 of §11, without any change of the kernel.

**Rights in a badge.** `columen_rt::badge::InstanceBadge`: the number in the low 44 bits, 20 rights above. The plan's `uses` have `rights`, refused beyond those bits when the plan is built. The supervisor masks the caller that `AT_WORK` names before it looks for whom to blame; one client of the host tests and the one that harms in the boot test have every right at the store, and are blamed, counted and cut off like one with none. Two badges have no `==`, which would tell one instance with different rights apart; `same_instance` compares them (reviewer). A test of the log's sources finds the badge of a message taken apart in one place only.

**The log** (`columen/cells/log`, package `columen-log`). `rings` keeps the lines, `Log::handle` decides, `client::Says` and `client::Reads` ask, and `Display` for a line writes out controls, letters that turn or hide others, backslashes and what is no UTF-8. A line has four words in front of its text, so a ring holds 64 of the longest lines and 512 empty ones. `Say` from a number without a start is refused as well: no instance has it.

- After a line that failed `Says` is quiet for 50 times its deadline, which is a second for the 20 ms of the system's plan: a cell is not told how long a second is.
- A server that says a line has to say anew what it takes with a message, since a call uses the same words. `Says` does it, for the `Serving` it is made with.

**In the plans.** The log is the first entry of the system's plan, so an ordinary machine starts it now. In the trial's plan it is first too, and three cells say lines. What it needs of its own time is only the way from `Ready` to its first receive. **300 µs in 20 ms, the least there is, was too little for that on the software machine:** in 3 of 5 boots it took more than five seconds, and clients that wait for it before they are ready were started again. With 1 ms, as the other servers have, 3 of 3 boots are good. The reviewer's explanation is the scheduler's edge at twice the lateness: a run that is over by more than half of its budget skips a period. **The better cure, tried since (below):** a server keeps its shared time beside the reserve until it is in its first receive (the kernel uses the bound one while there is one, so the thread's reserve is untouched), and the supervisor ends that time a moment later. Then a reserve is there for calls that were cut off and nothing else, and 300 µs are enough for every server.

**Smaller reserves: a first try, and what it found (2026-12-29).** In a separate copy each server kept its shared time beside its reserve until 100 ms after `Ready`, and every reserve in the trial was 300 µs. No server was late any more, but in 6 of 7 boots one client was served far too rarely, and in the four of them that were looked at more closely one call of it hung in a server for ten seconds and more. A trace in a scratch copy of the kernel says why: the server was given its core in every second period or so, was charged once for 0.65 to 1.4 ms each time, and its saved registers never changed. Coming out of the kernel takes longer there than the whole budget, so the program never runs. A call puts a server on its reserve only when the caller's time is taken away, or its own shared time ends, in the middle of a request. The least budget of the scheduler, 300 µs, is thus no promise that a thread gets anywhere on a slow host, and 1 ms is not far from it on this one. It is not expected under KVM, but was not measured there. Asked of the kernel thread: a thread on a fresh budget always gets to run something. **Since then** the kernel sets its timer last on the way out and never less than a small time ahead (C-B-16, on `main` as b1b83a938). With that the change is in: every reserve in both plans is 380 µs in 20 ms, where it was 1 ms. That is twice the scheduler's `late`, with up to 40 µs for that lead in it, as the software machine needs (review; the first boots had 310). Nine boots on the software machine are clean: no client hangs, and the one that asks without a pause is served 6,000 to 24,000 times in a round (45 to 50 where it hung), and only the times that should be are out at the end. Seven planted faults in the loader and the supervisor, all found by host tests. The trace and the log of the first try are in the project's files, `kernel/columen-cells-early/`.

**Events.** `Events` (6) takes the number of an event and gives the first from there on: number, time, instance, and what in three words (`columen_supervisor::events::What`: runs, stopped by a fault at which instruction and whose call, ended for what it said or did not say in time, cut off from whom, down and why, told to stop, told to start, and that nobody was blamed because the loader could not say at whose work it was). 16 are kept of each entry. A supervisor's numbers begin behind all that one before it can have made. It counts against the 20 requests in a second, so to read a few hundred takes some ten seconds.

**Checks.** 11 host tests of the log (its rings against plain lists over 60,000 random calls), 3 new ones of the supervisor's events, and the supervisor's test of anything at any time now holds the last event of each entry against how it is. 55 planted faults: 52 found at first, the other three after a check was added (a refused line taken for one that was kept; what a server takes not said anew; events numbered from nought again by the next supervisor). Five new checks on a boot, and one boot with a fault planted for each of them failed those five and no other:

| check | what must be so |
|---|---|
| `last-words-are-kept` | the store stops three times, each time right after a line: all three are there, by three instances, in order |
| `who-says-too-much-pushes-out-its-own` | of 1000 lines of the greatest length the last 64 are there and 936 are counted as pushed out; none is lost |
| `who-says-may-not-read` | without the right both `Read` and `Bounds` are refused |
| `log-starts-again` | restarted (`Restart`, supervisor §16): the next instance's numbers begin at its epoch, the old lines are gone, and a client that knows nothing of it says lines again |
| `a-manager-is-told-what-happened` | the events name three faults of the store at that client's calls, then the cut, and the six starts of one that was given up |

**Owed:** what a `Say` costs from end to end and beside one that floods, under KVM. **Not built:** step 5, memory that outlives an instance, before any service relies on reading the log after its own restart; rights to read for each entry, before any reader that is no test.
