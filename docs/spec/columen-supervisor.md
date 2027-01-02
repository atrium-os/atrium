# The supervisor cell

The next of the service cells of [columen-cells.md](columen-cells.md) §9, after the scheduler. A design note (2026-12-29), reviewed;
built as far as §14 says. Its base is the accepted system design ([atrium-microkernel-system.md](atrium-microkernel-system.md) §2, §3, §9).

## 1. What it is

The cell that starts every service and app, decides what each may reach, hears when one stops, and starts it again. It is what `jaild` and
`portcullisd` are today. Until now the root task did this by hand for its checks. With the supervisor the root task starts four cells
(memory manager, loader, scheduler, supervisor) and then waits, and starts the last of them again when it stops (§5b).

Several things that are built wait for it: whoever says `End` for an asker that is gone (loader §8c), the badges that say what an app may
ask of the scheduler (scheduler §24), and the restarts that the system design promises (§9.1).

**Not in this slice:** signatures and `atrium.toml` itself (§3), files from the store (since built: [its note](columen-store-programs.md)), the principal table as a page mapped in every server (§8), personas, more than one
instance of an app, a person who is told, updates.

## 2. What it holds

| capability | rights | for |
|---|---|---|
| a chunk of memory for objects | as any cell whose entry says so | its Reply objects |
| the endpoints of the services, one for each name in the plan | a copy with the owner's right | to hand them out and to take them back. They are made by the root task in an account of its own, so they outlive the supervisor too, and the root task can take the supervisor's copies away when it is replaced |
| the loader's endpoint | an asker's way of its own number | the cells. It reaches those it began and no others |
| the scheduler's endpoint, without a badge | call, and mint | a badge for each cell with what its entry allows, and no more |
| its own endpoint | receive, and mint | what its cells say, and their faults |
| its CNode | read and write | its slots |

**It does not hold** `SchedControl`, the `ExecGrant`, untyped memory beyond its account, an address space other than its own, or a way into a cell that runs.

**What a broken one can do:** give a cell more than its entry says, take a service's place at the endpoint it made for it, start and end what
it likes among the files the loader's list allows. It is the root of authority for everything above it, as the system design says (§2). It can't run code that is not on the list, read
a cell's memory, take a core for itself beyond its own time and what the scheduler admits, or reach the root task's three cells but as their client.

## 3. The plan

What there is to start is a table that is built in, the **plan**: one entry for each service.

| in an entry | |
|---|---|
| name, file | the file's length, its hash, and its bytes, which are in the supervisor's own program as read-only data, or in the store ([note](columen-store-programs.md)). The loader has their hashes on its list, and the supervisor's own |
| account's limit, sizes of its CNode and stack | as `Begin` wants them |
| time | a reserve (a passive server; it starts on a shared time all the same, §4) or a class, with budget and period; and what its scheduler badge allows (window, parts for deadlines, how many times) |
| serves | the names of the endpoints it receives on. In this form one at most, as cells have one thread. With each: which kinds of capability it takes with a message, and how many (none has to be written too), and the deadline its clients call it with |
| uses | the names it may call, each with the number it knows it by, and how much memory it shares with that service, if any ([columen-shared-memory.md](columen-shared-memory.md)) |
| when it stops | start again, or leave it, or start it again whatever happens: after the sixth failure within a minute it then waits for a minute and is counted from nought ([columen-network.md](columen-network.md) §7) |

- **Names are looked up when the plan is built, not while the machine runs.** A cell is handed the endpoints its entry names, at its start, and there is nobody to ask for more. So there is no name
  service, and "what can this cell reach" is read from its entry.
- **The plan is checked when it is built** (`const`, so a wrong one is no program): each name is served by one entry; nobody uses a name nobody serves; an entry that serves says what it takes and its clients' deadline (clients have the grant right, so a server without a filter could be filled up; the runtime sets the filter from the start record, before the first receive); the uses form no circle, since passive
  servers that call each other in a circle wait for ever; every size is in the loader's bounds; reserves and deadlines fit the cores together, by the scheduler's own rule.
- `atrium.toml` becomes such an entry by a tool on the build host later. No parser runs in this cell: text from outside does not belong in the cell with the most authority. With apps that are installed
  while the machine runs, the parsing gets a cell of its own, which hands over an entry of fixed size.

## 4. Starting

1. For every name in the plan there is an endpoint, made by the root task (§2). **They outlive the servers** (system §9.1), and clients may be started first: their calls wait until somebody receives. So there is no order of starting to get right.
2. For each entry, an **instance**: a number from a counter that is never used twice while the machine is up. It is the badge of everything the instance is handed: of each service endpoint, of its way to the supervisor, and, with the rights of its
   entry in front, of its way to the scheduler (44 bits, which at a thousand starts a second last 500 years).
3. The time from the scheduler, then `Begin`, `File` until all is there, `Give` for each endpoint, `Start`, `Step`. Then its copy of the time is deleted, if the cell keeps its own way.
4. A server says `Ready` once. One that has not within its patience has failed.
5. **A passive server starts on a shared time of its own**, asked for by its instance's badge, and gets its reserve beside that when it says `Ready`; the shared one is ended 100 ms later. On its reserve alone it could not call a server that has used up its own: nothing is lent from a reserve, and the call fails with `NotConfigured`. So two passive servers could not say a word to each other at their start; and a start would take as long as the reserve is small. **The rule that stays:** once ready, a passive server calls another only at work for a client, whose time it then runs on and lends further. One that has work of its own is no passive server and gets a class.
   **From the answer to `Ready` to its first receive it runs on the shared time,** which the kernel uses while it is bound; so a reserve only has to hold what is left of calls that were cut off, and may be as small as the scheduler gives any. The supervisor ends the shared time 100 ms after `Ready`, whether the server is in its receive by then or not: from then on it runs on its callers' time, or, if it is late, by its reserve. No server keeps a time it does not use: the host tests hold that end to its count after every step, and the trial's boot check counts all times that are out. How often the end comes before the first receive is not counted, since nothing tells a cell that a thread waits.

A server gets the receive right on its endpoint and not the owner's, so it cannot mint clients of its own or end the endpoint. A client gets call and grant with the badge. For each name a cell uses the supervisor keeps a copy with that badge, and the cell's comes from that one: so it can
take one client's way to one service back (§5a), which costs it a slot for each.

## 5. Stopping and starting again

A cell has stopped when its fault comes, when it says that it is done, when it is not ready within 5 s of its start, or when it says anything else (§6). Then:

1. Its instance is marked dead. From here nothing it said counts. If it drove a device, the device manager is told (`LEAVE`) before anything else; if it was the device manager, the root task takes the box back, and every driver ends with it and is started again (columen-devices.md §11).
2. `End` at the loader until nought is left: its thread, memory and Reply objects go. **A caller whose request was being done is let go** by the end of the Reply object with `PeerGone`; that says that *this instance* is gone and nothing about the name: the call can be made again, and whether the last one was done is not known. (A name that is gone is an `EmptySlot`.) Callers in the queue stay there and are served by the next
   instance, or leave by the deadline that every call to a service has.
   No new instance is given the endpoint before this is done: there is never a second receiver.
3. Its times at the scheduler end, those it asked for itself too.
4. If its entry says so it is started again: a new instance on the **same endpoint**, with the next **epoch** in its start record. A server's first answer to a client carries the epoch, so a client learns that what it was told before is gone. (Each protocol says how; none
   is written yet.) It is the server's word and proves nothing: nobody takes it for who the server is.

**Backing off.** The first new start is at once, the next after 100 ms, then twice as long each time: 0, 0.1, 0.2, 0.4 and 0.8 s. What counts is how many there were in the last minute *that the cell ran*: by the clock, from each `Ready` to the failure after it, all instances together, and not the time it had of a core (2026-12-31). What a start takes is not in it: it is the supervisor's and the loader's, and with starts of 10 s and more there would never be six failures within a minute of the clock, so that a cell that fails each time would be started for ever. So the sixth failure can come 1.5 s after the first. At the sixth within a minute it is **failed**: it stays down until it is asked for, and its name
is taken from its clients by a revoke of what was minted from the endpoint, so that they get an error at once and nobody waits in the queue. **Nobody is ended for it:** a client keeps running and gets the error, also one that can do nothing without the service, and a
service that then answers its own clients with errors has not failed. So one failure goes no further than its error does. A client has the name again when it is started again itself.

## 5a. Whose fault it was

From the review (C-SV-1, Medium-High): a client that sends the request that kills a server can send it again. Six within a minute and the service would be failed for everybody.

- **A fault is put down to whoever made the call that was being done,** and not to the service. If A calls X, X calls Y, and Y stops, that is X. The first caller A alone would be the wrong one: X may do harm of its own while it has a call of A's in hand, and A would be cut off for it (reviewer, 2026-12-29; as first built it was the other way round).
- **For whom X did it counts too, but only through several.** The kernel says as well whose work it was in the first place, A. When Y stopped at A's work through two different callers within a minute that Y ran, A is cut off: both would have to lie. So X alone can frame nobody. The other side of it: a bad A that finds a request which X passes on and which kills Y gets X cut off from Y. X is the one that can refuse such a request, and has its ways again when it is started again.
- **Where the two come from** (kernel thread and this one, 2026-12-29). For whom: a number at the time the thread runs on, which only the scheduler can set, so nobody can forge it. The caller: the badge of the last message the thread took. The supervisor makes every way to Y with the instance's number, and a way with a badge can't be given another. A badge can be forged only on an endpoint of one's own, so **a server receives on no endpoint but those it was started with.** A way that was handed on still says who had it, and that is right.
  A server that has several callers in hand at once is taken to be at work for the last one; ours take one at a time, and one that will not has to have a thread for each. One that hands work on between threads of its own is without a caller there, and its faults count for itself.
- **The kernel has to say it.** The server's own word would be good for nothing: what stopped may have been taken over. A lying server could only blame its own clients, whom it can refuse anyway, but a mark it leaves is lost or stale just when it matters. Asked of the kernel thread: both, with the fault or by `ReadFaults`.
- **At the third within a minute that client is cut off,** a minute that the service ran, as in §5: a service that is down is harmed by nobody, and by the clock alone a client that kills it would never be cut off on a machine where it takes 20 s to come back (reviewer, 2026-12-31): its ways to every name from which the plan's uses lead to the service that stopped are revoked. It gets errors and lives on; it has them again when it is started again, and that counts as a new start for its own backing off. The service is started again at once and the fault does not count for it.
- **Every cut-off is written down with its chain** (who, through which names, which service), and can be read by whoever manages: an honest A whose ordinary request meets a fault of X's is cut off too, and a pattern over several clients is how that shows.
- When X calls Y on time of its own, X is both. That is right: X chose to make the call.
- **A fault after the answer is the service's own.** The kernel says whether the last call it took was answered already; then neither the caller nor whom it was for is blamed (reviewer, 2026-12-29).
- A fault with nobody to blame counts for the service, as in §5. That is also what is left of the finding: a request that does its harm only after the answer, or one from many clients of whom each does it twice. Then the service is failed, which is the honest state of a service that cannot be kept up. The bound is three for each of the plan's clients of that service, the third being the one after which it is cut off (`Plan::harm`). So a cell that an app starts for itself gets no service's name but through the plan.

## 5b. What is lost

**What is not kept:** a new instance starts with nothing. State that must survive (system §9.1) needs memory that belongs to somebody else, and is for the first service that has any.

**When the supervisor itself stops.** The root task hears of it, starts it again with the same badge at the loader, and up to a limit as in §5: after the *supervisor's own* sixth stop within a minute the machine stops, as it does without a scheduler. (A service that stops for the sixth time stays down, and nothing else stops for it.) The new one asks the loader and the scheduler to end what its number still has, and starts the plan from the
beginning. So every cell above it restarts, on the same endpoints. The system design wants running cells to run on (§9.2). That needs the supervisor's rows outside of it as well, and is a step of its own after this one works; it is written here so that nobody takes the first form for the promised one.

If one of the three below it stops, the machine stops, as today.

## 6. What it hears

One endpoint and one thread. Who speaks is told by the badge.

| from | call | answer |
|---|---|---|
| a cell | `Ready`, once | the epoch |
| a cell | `Done`: it has nothing more to do | none; it is ended |
| the kernel, for a cell | its fault | none; §5 |
| the one entry that `fetches` | `Next`, `Part`, `None`: programs from the store | what is wanted next ([note](columen-store-programs.md) §5) |
| whoever may manage | `List`, `State` of an entry, `CutOffs`, `Stop`, `Start`, `Events` | §16, and for `Events` the [log's note](columen-log.md) §13 |

- **A cell has one or two things to say in its life.** Anything else, or a second `Ready`, is taken for a failure and ends it. The supervisor runs on its own time and not on the caller's, so a cell that calls without a pause would use that up. So one call too many costs the cell its life and the supervisor one
  receive, and the restarts are bounded by §5.
- **To manage** is a right of its own, in a badge that no entry of the plan gives by itself. There is one, for the `cell` command (list, state, stop, start) and Curia later. A request takes one bounded step; a start goes on in the background. At most 20 are done in a second; one more waits for its answer until the next, so that a loop cannot use up the time that new starts need.
- **It waits for nobody it starts.** It calls the loader, the scheduler and the memory manager and no other cell, each call with a deadline. None of the three ever calls it. So there is no circle.
- What it has to do later (a new start that is due, a cell that is not ready in time, the next step of a start) is one list by time; its receive has the first as its deadline. Between two steps of a long start it looks at the endpoint, so a fault is heard within one step of the
  loader's.

## 7. Its time, and what is asked of the scheduler

- **Its own.** It is an active cell: a deadline of 2 ms in 20, so that busy apps cannot keep a service down. Files are loaded on it too. When it is used up in a call the loader waits with it until the next period, up to 18 ms; the loader has no other client but the root task. To be measured.
- **Reserves for services.** Today only the root task sets reserves, with `SchedControl`, before the scheduler has it. A passive service needs one too. So the scheduler gets a fifth class, **`Reserve`**: a budget and a period at the servers' level (4), counted among the parts of the core as those of the three
  servers are, on the core with the most room (§23 there), asked for on the endpoint without a badge. The supervisor asks for it and passes it to `Start` as a reserve; the service never sees it.
- **Ending another's times.** An asker names its times itself, so the supervisor cannot know which ones a dead cell had. One more call at the scheduler, **`LEAVE`**, with the badge of an instance: end all it has, one step a call, until nought. The instance's way to the scheduler is taken back *before* that, by a revoke of the supervisor's copy it was made from
  (it may have handed it on, and a copy would outlive it), so nobody asks for more meanwhile. The order is what carries it: `End` at the loader first, so no thread of the instance is left that could be in a call; then the revoke; then `LEAVE`. The scheduler keeps no list of the dead: the number is never given again. Who may is told by the endpoint **without a badge**, on which nobody else calls: the root task has one, which made the endpoint, and the supervisor has a copy, and nobody else may get one. Whoever has it can mint any badge anyway, so this gives them nothing new. The same holds for asking for `Reserve`,
  which then needs no bit.

## 8. The principal table

The scheduler does not need it: what an asker may do is in its badge. The first service that asks "which app, which person" does. The table needs a page that the supervisor writes and servers read, so a cell must be able to be started with a frame it did not make (a new kind of `Give` at the loader, sealed or read-only), and the
rule of system §3: marked dead *before* the capabilities go. **It comes with that service**, and its form is settled here only so far: one row for each instance number still alive, and the numbers are the badges.

## 9. How it is checked

- **On a host,** with the real loader, memory manager and scheduler behind it over the small kernel, as the loader's test has the manager: random plans; cells that say anything at any time; faults at random, also in the middle of a start; every call to the three failing once, and once done with its answer lost; time cut short at each
  step. After each: every cell holds what its entry names and nothing else, slot by slot; no two instances had one number; at most one receiver on an endpoint, looked at in the moment of `Give`; after the end of all, the books of the three are as they were.
- **The plan's check** against plans with each fault: a circle, a name twice, a name nobody serves, too much of a core.
- **The backing off** against a clock of the test's own.
- **On a boot,** with the probe as service and clients: the clients are started first and are served; the server is made to fault while it has a request, the one caller gets `PeerGone`, the one in the queue is served by the next instance, with a new epoch; a server that faults always is failed after the sixth time and its clients get an error;
  a client that always sends the killing request is cut off and gets an error, while an honest one beside it is served all the time;
  a cell that calls the supervisor without a pause is ended, and another is started again meanwhile; a cell that kept a time of its own leaves none behind; the supervisor is made to fault and everything is there again.
- Faults planted for each, beside an unchanged copy that must pass.

## 10. Order of building

1. The scheduler's `Reserve` and `LEAVE`, in its books, with their tests.
2. The plan and its check; the supervisor's logic as a library with its model test: starting, ending, starting again.
3. Its program, its start by the root task, the boot checks.
4. The calls to manage.
5. After that, notes of their own: running cells survive the supervisor's restart; the principal table with the first service that needs it.

Each step is reviewed, and each push to `main` needs Shankar's word.

## 11. The review (2026-12-29)

Nothing falls. Taken in: C-SV-1 (§5a); the endpoints from the root task's account (S1); its own time, with a limit for whoever manages (S2); callers stay in the queue, with a deadline that the plan says (S3); `LEAVE` by the endpoint without a badge (S4); the deadline class (S5); one receiver
at any time; no client is ended for a service; the epoch is no identity; what a server takes is in the plan.

## 12. Step 1 as built (2026-12-29)

In `columen/cells/scheduler`. Whoever calls without a badge is `Asker::WHOLE`: it may have times of the class `Reserve` and nothing else, end them, and end all of an asker's with `LEAVE`. A `Reserve` has its parts of a core like a deadline, and rests like one when it is ended. It is not in the
sum that promises deadlines, since it is below them all, and it is promised nothing of when; other words for it are refused (end it and ask again). `LEAVE` takes those that still have time first, so that one that will not end does not keep the others.
Until now a call without a badge was refused for everything; the root task's own calls have one.

Three tests more on the host, and the random calls have reserves and `LEAVE` among them. Twelve planted faults, all found (one only after the third test was written for it). Not yet used by anything on a boot: that comes with step 3.

Added for step 2: `LEAVE` with two words ends the times of all askers with a number from the first to the second. A supervisor that is started after another does not know which instances that one had; it knows that all their numbers are below its own first.

## 13. Step 2 as built (2026-12-29)

`columen/cells/supervisor`: `plan.rs` (the plan and its check, all `const`), `lib.rs` (the rows and their steps), `calls.rs`. A library; its program comes with step 3.

- **An instance's number** is a count of all starts with the entry in its last five bits (32 entries at most), so whose a badge is needs no table, also when the instance is gone. A supervisor is told how many starts there were before it.
- **At the loader** a cell is named by its entry, not by its instance: there is one at a time, and the next supervisor finds what the last one had by it. Every entry begins with an end.
- **For each way** (where it receives, to the supervisor, to the scheduler, each name) there are two slots: a copy with the owner's right that stays, and under it the way with the badge, of which the cell's is a copy. A revoke of the first takes the way and all that was handed on. 24 slots for each entry.
- **A reserve belongs to the entry**, not to the instance: asked for once, given to the next instance as it is, ended when the entry is down. So a restart never waits for room, and what the last instance used up of it is not given again. Any other time is asked for by the instance's own badge and goes with it. An end that began to give the reserve back has none to go on with: if a start is asked for in the middle of that, the rest is given back first and a new one asked for. (Until 2026-12-30 the next instance could run with half of one, which gave it no time.)
- **No room for a time** is nobody's failure: it is asked for again every 100 ms.
- **Whoever is heard and not answered is held** by the Reply object it came with, one for each entry and one more to receive with: a thread that faulted would run on if it were let go. If the way to the supervisor was handed on, it is another cell's thread that is held; it is let go at the end, or nothing could be received with that object again.
- **An entry that is down** for whatever reason has its name taken from all that use it, and one that starts meanwhile has the slot and nothing in it: the error is the same for both.
- In the start record the number of `Serves` is what the server takes with a message, as the kernel wants it, and that of `Service` is the number the cell knows the name by, with the milliseconds it waits for an answer from bit 32 on. The runtime does not read them yet: step 3.
- **For whom a fault was** is worked out and tested, but comes as nought until the kernel says it. The caller comes through the loader, which has the thread.

40 tests: seven of the plan's check, one of them against the scheduler's own rule for every class and many words; the others with the real loader, memory manager and scheduler over the small kernel, where after every step each cell that runs is held against the plan, slot by slot. Each of the supervisor's traps fails once and each answer is lost once, at a start and at a restart;
a second supervisor takes over in the middle of a start; and 40 random runs in which cells say, fault, ask for times and hand on what they like. 41 planted faults: 39 found at once, two only after a test each was written (an end that takes the loader several calls; no room for a time). Found by the tests in the code itself: a supervisor that never rested once a name was taken from a cell that had not said that it is ready.

## 14. Step 3 as built (2026-12-29)

- **The program** (`supervisor/src/main.rs`) has its plan built in: `system.rs`, empty until there is a service, or `trial_plan.rs` with the feature `trial`, which only the boot test builds. Its file for the test is stripped, as the loader copies all of it.
- **Its start** (`root/src/supervisor.rs`): the root task starts it from its own image, like the other three, and not through the loader. It makes the sixteen names' endpoints and the supervisor's own from its own memory, so they outlive it, and asks the scheduler for its time, 2 ms in 20. It keeps that time, and binds the next supervisor to it. Each start gets a **generation**, from which its count of starts begins (2^24 starts each), so no number comes twice.
- **The runtime** reads what the start record says of a service: `Serving` (the endpoint, and the filter to set before the first receive) and `Service` (the way, and how long to wait). The patience is there in units of 2^16 counts, not in milliseconds: a cell has no rate to work those out with.
- **`memory` in an entry:** who receives needs a Reply object, and so a chunk of its account's memory to make it from.
- **The loader's `RETIME`** has a second word, whether the new time is a reserve: that is how a passive server gets its reserve (§4). A start whose reserve could not be put in place has failed, as any start.
- **Until it is ready** an instance's shared time counts among those its entry lets it have: one that may have one can ask for it after its start.

On a boot, fifteen checks, with eight cells of one program (`columen-trial`), a witness among them that is told what each saw: whoever asks without a pause is served by three instances one after the other, with no error; whoever makes the service stop is let go with `PeerGone`, twice; one that stops each time is started six times and then whoever hopes for it has an error; one that says too much is ended, six times;
one that holds a second time of its own gets no third and leaves none; then the supervisor is made to fault, is started again, and all of it once more with new numbers; at the end the scheduler has as many times free as before.

On the host 41 tests of the supervisor, with the loader's, the runtime's and the plan's for what is new. 22 planted faults for this step, all found, two of them only after a check was added (a shared time that is never ended after the start; a service's number of which only the low bits were compared). One more, without the delete of the shared time's slot, changed nothing, since `LEAVE` has emptied it: that delete is gone.

**What it takes on a slow machine:** in software the supervisor makes about one step in each of its periods, so a restart takes some seconds there. The clients of the test wait 15 s, and those of the service that is made to stop three times a minute, since one call can stand behind all three (on 2026-12-30 a slow host made 15 s too few, on main too). To be measured under KVM, with whether 2 ms in 20 is enough.

## 15. Whose fault it was, as built (2026-12-29)

On the kernel's `SchedControl.SetNumber` and `Thread.ReadFaults` (kernel spec §4.3c, `main` 35eff197e). Three small parts:

- **The scheduler** gives each time it hands out the number of its asker, both halves of a time in front. An asker's number is the instance's, so it is the same number as in the badges. A reserve is nobody's (0): a passive server that is ready works for its clients only (§4), and one that called another on its own account would be that one's direct caller, whom §5a blames first anyway.
- **The loader** answers a new call, `AT_WORK`, about a cell of the asker's that runs or was stopped by a fault: the badge of the call it took last, for whom that was, and whether it was answered.
- **The supervisor** asks that when it hears of a fault, before it ends the cell. After an answer, or if it can't find out, nobody is blamed and the failure is the service's own.

**Nobody but the loader has a capability to a cell's thread**, so no server can read who calls another.

On a boot (§14's cells): one makes the store stop with each call, and has no way there any more after the third; the one beside it asks without a pause the whole time and has not one error; the store is started again at once each time and never counts as failed. And the loader says of a cell at work that both its caller and whom it works for are the one that asks. 13 planted faults, all found on the host. Found by the tests in the code itself: a number the kernel refuses in the middle of a time in front left a row in the scheduler's books that pointed at one that was not there yet; it is told once both are there. Planted for the reviewer on a boot: a server that gets no reserve when it is ready is held for ever, and all of the supervisor's checks fail by it.

## 16. Step 4 as built: to manage (2026-12-29)

`columen_supervisor::manage` decides, `client::Manager` asks. The right is the supervisor's endpoint with the badge 1, which no instance's number can be. So far only the root task's test has one; the `cell` command gets it when there is one.

| call | word | answer |
|---|---|---|
| `List` | which entry, from 0 | how many there are, its name (32 bytes at most) |
| `State` | which | starts, runs, ends, or down (done, failed, stopped by hand); epoch; number of the last instance; failures in the last minute that it ran (it counts to five); since when it waits for its program from the store, or nought |
| `CutOffs` | which, the latest first | the client's and the service's instance, the client's names that lead there, who called, for whom, when |
| `Stop` | which | at once; it is ended and stays down. One that is down already stays as it is, so a failure is still told as one |
| `Start` | which | at once: who runs and has lost its way to this one, a bit for each entry. One that is down is started, and its failures and what it did to services are forgotten. One that runs goes on |
| `Restart` | which | as to `Start`. One that runs is ended and started again in one request, with nothing held against it. To any other it is `Start`: one that is being started after a failure keeps its wait and its failures |

- **A stop is an end like any other** (§5), and whoever uses the name of what is down has an error at once. A stop or a start that comes while the entry is being ended changes only what comes after that end: a new instance never starts before the last one's end, revoke and `LEAVE` are done, so there is one receiver at most. A stop during a start ends what was begun. None of it counts as a failure or against a client. Host tests put stops and starts at every step of a start and of an end.
- **A client that lives does not get its way back** when a service that was down is started by hand: its next start has it. So `Start` answers with those clients, and so it does each time it is asked, also for a service that runs. They are not started again by themselves, since a cell loses with its end what it had in memory: `cell` says who they are, and the person decides. A client that was cut off for what it did (§15) is among them. A stop followed by a start before the end is over is a restart, and the clients keep their ways. Whether the start comes in time nobody can promise: it may be the request that waits for the next second (below), and by then the service is down and its clients have lost their ways. So there is `Restart` (2027-01-01), which is both in one request; `a_restart_takes_nobodys_way` does it both ways. Found by one boot of nine under KVM, where the log was stopped and started and whoever said lines there never said one again.
- **20 in a second.** The next one is held on a Reply object of its own and done when the second is over; it is one of the things due by time (§6). While one waits, another is refused at once: that is a second thread of the same holder. Refusing costs a receive, so a holder with several threads can still use up the supervisor's time; it could stop every entry as well, so this is no more than the right gives.

51 host tests of the supervisor; its test of anything at any time now also manages. 24 planted faults: 19 found at first, 3 more after checks were added (a stop that hides a failure, a start that keeps what was held against the entry, one Reply object too few); the last two change nothing that can be seen: a start that does not set when it is due (an entry that is down has been due since it went down; the line is gone), and a stop during an end that begins that end anew (every step of an end can be made twice, so it only takes longer). 7 more for what `Start` answers and for stops and starts in the middle: 6 found, the seventh (it names whoever lost any way at all) after a check was added. On a boot: the names and states of the trial's cells, who was cut off, a stop, a start that is served again, and 41 requests without a pause, which take two seconds at least. A boot with a fault planted for each of these five checks fails all five and no other.

## 17. Devices in the plan (2026-12-30)

An entry may drive one device, or manage them all (`Devices`). The plan is refused when it is built if two entries drive the same one, if drivers have nobody who manages or no way there, if two manage, or if the one that does has an account of its own. What the supervisor says to the device manager and to the root task about the box is in columen-devices.md §11. A service can say that it serves one entry `alone` (the disk, [columen-disk.md](columen-disk.md) §3): then a plan in which two entries call it is refused too.

**Each answer is given before the next step.** Until now the answer to what the supervisor had heard went out with its next receive, and it did a step of its work in between. With the device manager that step may be a call to the very cell that waits for the answer. `serve` now takes turns: one step, one receive, the answer (`ipc::hand_over`).

It calls the device manager on its own time and with a second's patience. One that gives no answer is ended for it, so the supervisor waits for each instance at most once.
The loader and the scheduler have ten (2026-12-31; it was one). Nothing ends them for it, but the start that was asked for is lost, since nobody knows what was done, and counts as a failure of the entry. In the software machine, two boots at once on one computer, a call took up to 4.6 s, and healthy cells failed to start again and again; one boot of five showed it by itself.
That is no call that hangs: in those boots the supervisor used all of its 2 ms in 20 from the beginning to the end and was behind all the time (28 s run in 300), and one of the two had a call that took more than ten. What it is, one slow boot by itself showed with its new print (2026-12-31, 28.5 s run, its budget used up 14,599 times in 300 s). The loader and the memory manager run on their caller's time, so all the work of a start is on the supervisor's 2 ms in 20: 7 to 8 s of the clock for one start in that boot. And two cells of the test fail each time. In a normal boot each is given up at the sixth failure within a minute. In the slow one each came round every 15 s, so that never happened, and the two of them kept the supervisor busy to the end. That rule goes by the time a cell ran now (§5). The harms of a client go by it too (§5a). How much of a core the supervisor needs on a real processor is owed (§9).
Every boot of the test image prints what the supervisor ran, how often its budget was used up and the longest of its steps (`root supervisor ran` and `root supervisor longest step`; the last is in the answer to `STATE`), so that the next such boot says which it was.
What one thing holds the supervisor up for longer than a second is added to the time in which the cells just started have to say `Ready`: they may have said it, and nobody listened.
The time whoever fetches has from one part to the next is moved the same way. Each such step still brings a deadline a second nearer, so a cell that hangs is late in the end whatever others ask for. No other deadline ends a cell.
One message is heard after each step, so a `Ready` can wait behind others. How many is bounded: whoever calls blocks, so there is at most one for each thread that has a way to the supervisor, and a cell that floods it delays others only within what the plan gives it. To take in all that waits before anybody is judged late is a later step.
Such a start is told as an event of its own, `Unanswered`, and no longer as one that "could not be started".
So is one whose time the scheduler refuses (`Wrong::Time`, `3 7 0`): the plan and the scheduler do not agree then, and no retry helps (columen-scheduler.md §14).

## 18. What an entry listens to, and its secret (2027-01-02)

For the cell between the network card and the stacks ([filter](columen-network-filter.md) §7, §11).

- **`listens`** names a service that the entry uses, that has an interrupt and no other client, or none and shares memory with it; else the plan is refused (`Wrong::Listens`). The supervisor makes one notification for such a pair, among the regions that two cells share and from the same memory. It stays as long as they do. The client gets it with the read right (`Given::Listens`) and its thread is bound to it by the loader before it runs; the service gets it with both rights (`Given::Rings`). No cell gets a capability to its own thread, with which it could turn its faults away from the supervisor.
- **Without an interrupt** a service can be listened to by a client that shares memory with it, and by as many as do (the stacks and their filter). Each pair has a notification of its own, so one that is rung says to nobody what another client does, and a client can ring none: it may only read. The service tells them apart by the client's entry, as it does the memory.
- **Any receive of a thread that listens hears the bell,** also the one behind an answer that is handed over on its own (`ipc::hand_over`, which receives at an endpoint where nobody calls). Until 2027-01-02 its bits were thrown away there, and the cell slept with work waiting, until something else woke it. Now they are given to whoever hands over, who has to look at them before it waits again. The same case had been taken for an answer of which nothing is known, and a question whose answer had found nobody was forgotten: its app waited for it in vain.
- *C-RT-1 (Low, open; reviewer, 2027-01-02):* a plan can give `listens` to a program that has no use for a bell. Its loop takes the bits for a receive that failed, and ends after many. In the plans there are only the filter, the stack and the names cell listen, which do hear it. Before others do, a program has to say that it hears bells, or every server's loop takes them as nothing.
- **`secret`** gives an entry 128 bits (`Given::Secret`, twice), the same for each of its instances until the machine starts again. The root task tells each supervisor the same secret, hashed from what the kernel drew for it; an entry's is a hash of that with its number. So nobody learns another's from its own.
