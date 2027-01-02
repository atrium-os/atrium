# Sharing the iGPU's graphics queue between apps (design note)

Status: approach agreed by the reviewer (one kernel ring), 2026-12-26,
with the changes of its first read folded in. The cleaner (§3) and
per-handover ownership are on main; the shared ring (`gfx_share`) is on
main, off. **What comes next is §9**, turns between accounts, a proposal.
Spec: [atrium-gpu-amd-rdna2.md](../spec/atrium-gpu-amd-rdna2.md),
§5 "Stage 9a-9b" (the graphics queue for clients), "Copy queues for
clients" (the shared-ring pattern this follows), "A reset an app causes is
charged to it".

## 0. First: the compute leak, and the leak that exists today

**Compute queues of different clients run side by side** on the MEC, and
frescod composites on compute. A jailed app's shader may therefore read
LDS that the compositor left, which can hold pixels of other apps'
windows. A cleaner between jobs doesn't help when queues run at the same
time, and zeroing added by our compiler doesn't stop raw ISA.

- `tests/si_leftover.c` proves or disproves it:
  1. a positive control (one client reads its own writer's LDS);
  2. compute, one client after another;
  3. compute at the same time (a second process stands in for frescod);
  4. the graphics queue, one owner after the next, as today.
- Each client has its own VM, so its own VMID, which is all the hardware
  tells clients apart by. A client in another jail differs only in its
  account, so the test needs no jails. The broker-minted variant rides
  in boot B.
- If case 3 leaks, that fix comes before sharing. The two real options:
  - CU masks (`COMPUTE_STATIC_THREAD_MGMT_SE*` in the HQD/MQD) that keep
    frescod's compute on CUs no app uses. That costs frescod or apps
    CUs; gfx1036 has only 2 CUs (1 WGP), so it means one CU each.
  - Running compute from different accounts one after another, with the
    cleaner between. That costs concurrency.
  Which one is a choice about what users get (compositor smoothness
  against app throughput). It goes to Shankar with the test's result.
- The R9700 (GFX12, MES) needs the same test: its compute queues of
  different processes also run side by side.
- **Case 4 is a leak that exists today** if it fires: a second app gets
  the graphics HQD after the first, with no cleaner. The switch sequence
  and the cleaner (§3) fix that now, so they can land switched on for
  that case without waiting for sharing.

## 1. Where it stands

- gfx1036 has one graphics queue: ME pipe 0, queue 0. It is a
  `struct rdna2_hq` with `gfx` set, in slot 32.
- `rdna2_hq_create_gfx` maps it for one owner at a time (`gq_owner`).
  A second client waits 3 s, then gets `EUSERS`.
- The queue is already a kernel ring in VMID 0. A client submit becomes an
  `ACQUIRE_MEM` and an `INDIRECT_BUFFER` carrying the client's VMID
  (`fe_q_submit`). The client never writes the ring itself.
- Stop on close unmaps the HQD (preempt, then kill the VMID's waves and a
  reset unmap). Run igpu-20261226T104735Z-gqheld showed a client killed
  mid-job leaving a queue that would not stop. The driver then reset GFX
  under the other queues, and nobody was charged (the HIGH row in
  HANDOFF).

## 2. How the queue is shared: the choice

Three ways exist. I recommend the first.

**A. One kernel ring, jobs interleaved at IB boundaries (amdgpu's way on
gfx10, and ours for SDMA copy queues).**
- The HQD is mapped once and stays mapped until detach or a GPU reset.
- Each client gets a *virtual* graphics queue: its own submit sequence,
  fences and pending list.
- A kernel scheduler writes clients' jobs into the one ring in turn.
- Nothing is saved or restored between apps. Each job is self-contained:
  our executor's IB starts with `CLEAR_STATE` and sets every register its
  draws use, as radv's IBs do. The kernel adds a switch sequence (§3)
  whenever the next job belongs to a different client.
- Cost: a pipeline drain at each switch between clients. At 60 frames a
  second per app, that is tens of microseconds a frame.

**B. One HQD per client, switched by KIQ map and unmap.**
- Each client gets its own MQD and ring. The kernel unmaps one and maps
  the next on each turn.
- An unmap that preempts mid-IB needs the CP's mid-command-buffer
  preemption (MCBP), with CE/DE metadata in every frame. amdgpu has that
  for gfx10 (`gfx_v10_0_ring_preempt_ib`) but keeps it off by default. An
  unmap that waits for the IB to end gives nothing that A doesn't.
- Every switch costs a KIQ round trip and an MQD save. A wedged unmap is
  exactly the failure the HIGH row is about.

**C. Hardware scheduling (MES, user-mode queues).** gfx11 and later only.
gfx1036 has no MES.

A keeps the HQD alive through any client's death, and so removes the
cause of the HIGH row. It reuses what the SDMA path already proves. It
also leaves room for MCBP later (§4), because the scheduler, not the
client, decides what goes in the ring.

## 3. Isolation between apps

**Memory.**
- Each client keeps its own VMID and page tables, as today. A job's
  addresses translate only through its own VM.
- The `ACQUIRE_MEM` before every client IB stays. So does the cache
  upkeep under NC (`FEAT_CACHE_ISOLATED`).

**State left by the previous app: the switch sequence.** When the next
job's client differs from the last one's, the kernel writes, in VMID 0:
1. A wait for the previous job's end of pipe: `RELEASE_MEM` fence, then
   `WAIT_REG_MEM` on it, so no wave of the previous client is still
   running.
2. `CONTEXT_CONTROL` and `CLEAR_STATE`, which reset the context
   registers.
3. The cleaner (below).

What `CLEAR_STATE` doesn't reset is audited, registers and CP packet
state both, and each item is either set by the kernel at the switch or
always set by our executor before use:

- SH and uconfig registers: set by the executor's preamble and per-draw
  state.
- `SET_PREDICATION`: the kernel ends any predication at the switch.
  Negative test: A ends its IB with predication on, and B must still
  draw.
- Streamout: not offered to clients; the kernel writes the streamout
  enables off at the switch.
- GDS, GWS and OA: clients get none (`GDS_VMID*_SIZE` 0 and an empty OA
  mask for client VMIDs): `rdna2_gds_close`, at attach and after every GPU
  reset, read back (9.8, "GDS").
- Active queries (occlusion, pipeline statistics): the kernel stops them
  at the switch.
- `SET_BASE` (index buffer and draw-indirect base): the executor sets
  both before every indexed or indirect draw. The kernel resets them to
  0 at the switch too.

A hostile previous client can then neither break the next one's draws
nor leave values for it to read. Writing to privileged registers stays
refused (`si_privreg`).

**The constant engine (CE RAM), HIGH.** On gfx10, CE RAM survives from one
IB to the next. The kernel doesn't parse client IBs, so it can't refuse
`INDIRECT_BUFFER_CONST`, `WRITE_CONST_RAM` or `DUMP_CONST_RAM` by
reading them. Two ways, checked in this order:
1. Check whether the CE runs at all in our bring-up. If its microcode is
   halted or the ring has no CE stream, a client's CE packet can't run.
   The test then shows that it doesn't.
2. Otherwise, clear CE RAM at the switch: a kernel CE IB that writes it
   with zeros. Test it like the cleaner: A writes CE RAM, B dumps it and
   must see zeros, with an inject-off control.

**Leftover LDS and registers (the LeftoverLocals class of leak).**
- A wave can read LDS and VGPRs that a previous wave, possibly from
  another VMID, left behind.
- amdgpu's answer is a *cleaner shader*, run between jobs of different
  processes when `enforce_isolation` is on. It clears LDS and GPRs
  ([kernel docs](https://docs.kernel.org/gpu/amdgpu/process-isolation.html)).
- We do the same: a kernel-owned gfx1036 compute shader in VMID 0 at
  each handover (`rdna2_clean.c`). It fills every CU with workgroups
  that zero all their LDS and all their VGPRs and SGPRs, every wave
  resident at once (each waits on a counter until all are in).
- It runs on a kernel compute queue made on a free MEC slot for the
  clean and stopped after (`rdna2_clean_handover`), whatever the new
  queue's kind. On the graphics ring it timed out on almost every
  handover (run igpu-20261226T160451Z-excl). Inject 0x1000 runs it
  there the old way: no wave of it started at all ("0 of 16, then 0 of
  64", run igpu-20261226T162710Z-gfxleft), so it is not the graphics
  pipe holding part of the cores back. Why the ME starts none of this
  VMID 0 dispatch (clients' compute IBs on the graphics ring do run) is
  open, and no longer in the way. The inject is a diagnostic only:
  find out why before anyone moves the cleaner back to that ring. LDS and the register files belong to the CU and both pipes share
  them, so a clean from the MEC covers a graphics queue's next owner too.
- Order: the clean IB starts with a WAIT_REG_MEM on the graphics ring's
  last fence when that ring runs on across owners (gfx_share). The new
  owner's queue is handed back only after the clean's end-of-pipe fence
  landed, so the new owner's first job follows it.
- The parameter cache: closed, as measured. A PS reads attributes at the
  offsets `SPI_PS_INPUT_CNTL` names, which the client sets, so it might
  read past what its VS exported into what the last owner's VS left. The
  compute cleaner does not touch it. `si_leftover` case 7 tests it (run
  igpu-20261226T170518Z-gfxleft). The positive control proves the reader
  works: behind a VS that exports the marker it reads 131072 of 159744
  words as the marker. A later draw in the same VM, after the writer's
  draw finished, reads 0 of 159744, and across owners 0 with the cleaner
  on or off. So stale parameters are not readable by a later draw on
  gfx1036. If a later part or run shows otherwise, the fix is a kernel
  draw at the handover that exports zeros to every parameter.
- LDS used by a draw (case 5): closed. Within one VM a PS reading 32
  parameters (SPI puts them in its LDS) leaves 1278 of 32768 words, and
  one writing 32 KiB leaves 16384. Across owners the cleaner leaves 0;
  without it 11678 and 163840 of 327680 leak (the same run).
  GDS has its own test: see 9.8, "GDS".
- Cost, not counting making and stopping its queue: 65 to 90 us a clean over
  20 single handovers, median 74 us; the longest of 60 more 203 us
  (igpu-20261227T094046Z-deadrace; `clean_us_last`, `clean_us_max`). The
  earlier 9 to 10 ms (`clean_ms_max`) was the clock: `getsbinuptime` moves
  once a tick.
- The same leak may exist between compute queues of different clients,
  which run side by side; §0 tests it first.

**Per-jail limits.**
- A virtual graphics queue counts against the fd's existing queue quota
  (8 queues per fd).
- One per device, per jail account (`FEAT_ACCOUNT_PER_JAIL`), so a jail
  can't buy more turns by opening more queues.
- At most 16 virtual graphics queues on the device. The 17th gets `EBUSY`.
- The cleaner runs between jail accounts only. Two queues of one jail
  trust each other.

**The fault-default page and the carve-out** (settled for one owner at a
time, 2026-12-26, run next26). Client contexts end at 68 GiB on both hubs,
so no client engine reaches the carve-out by MC address. The shared dummy
page is zeroed at every handover; compute stores, SDMA fills and CP
`WRITE_DATA` were measured not to write it (LOW). Draws (8c) are the one
writer left to measure. Owners at once (gfx_share, or copy queues beside
another owner's work) still share the page and need a fault mode or a
per-owner page first.

## 4. Fair turns

- The scheduler takes turns **per jail account, not per queue**, round
  robin among accounts that have work waiting.
- A turn is one job. A frame of an app is usually one job, so two games
  alternate frame by frame.
- Each account carries its GPU time, decayed (a half-life of about a
  second). When several accounts wait, the heaviest goes last.
- A job running over 1 s while others wait earns its account a logged
  strike: a kernel log line and a per-account counter that the GPU status
  CLI shows. The job isn't killed.
- Only one client's jobs are in the ring at a time. The next client's
  jobs are written after the switch sequence, so they can't start
  before the previous client's jobs end.
- **A long job still blocks the others until it ends.** Without
  preemption, the bound is the hang check: 4 s, as today. That is
  acceptable for now, not for what ships. Changing the limit, or using
  MCBP, is a later decision for Shankar (recorded in HANDOFF); the
  strikes above give the data for it.
- **The compositor's frame deadline.**
  - frescod composites on a *compute* queue on the MEC, which runs
    beside the graphics ring and isn't behind games' draws. Raising that
    queue's HQD priority (`CP_HQD_PIPE_PRIORITY` / `QUEUE_PRIORITY`) is
    the first lever.
  - If a compositor-like client ever needs the graphics ring, the
    scheduler gets a priority class: its job goes next at every switch
    point. It then waits at most for the job in flight.
  - A hard deadline under a long game job needs MCBP. The scheduler is
    where MCBP would plug in, so nothing here blocks it. It is a later
    step that needs investigation.

## 5. What a hang, a kill or a close costs the others

Because the next client's jobs wait behind the switch sequence, at most
one client has work running when anything goes wrong.

- **Close, or kill of a client with a job running.**
  - Its pending jobs that aren't yet in the ring are dropped (their
    fences fail with `ECANCELED`).
  - The job that is running is allowed to finish, for up to 1 s (as copy
    queues do on close). That is the reviewer's "let it finish" option.
  - If it doesn't finish, the ring is reset:
    1. kill that VMID's waves (`SQ_CMD` kill VMID);
    2. reset-unmap the HQD;
    3. remap it empty, charge the reset to that client
       (`blame`/`blame_uid`);
    4. rewrite the other clients' jobs that were waiting into the new
       ring from the kernel's records. Those jobs hadn't started, so no
       innocent work is lost or repeated.
  - The HQD is never stopped for an ordinary close.
- **Hang.**
  - The client whose job is running when the 4 s check fires loses its
    queue (`EIO`) and is charged.
  - The ring is reset as above, and the others' waiting jobs are
    rewritten.
  - Only if the reset-unmap fails does the full GFX reset run (the
    existing recovery). That is charged to the same client, and the
    others' unlanded work fails with `EIO` as today.
- **The HIGH row.** Its case was a minted client killed mid-job. It is
  checked with a client minted through the broker (jail and uid):
  - the other client's work lands;
  - the reset is charged to the killed client's jail and counts toward
    the 60 s ban;
  - no full GFX reset happens.

## 6. EUSERS and the vkCreateDevice follow-up

- **`EUSERS` goes away.** A second app gets its own virtual queue.
  - The 3 s wait in `rdna2_hq_create_gfx` goes too.
  - The executor's message for `EUSERS` stays for an older module.
- **The held follow-up (create the queue at vkCreateDevice, so a second
  game is refused before it starts) is dropped.** Sharing makes it moot.

## 7. Steps, each with its test

Host work comes first for each boot: cross builds, unit tests where they
exist, and the review. Each boot needs Shankar's yes.

- **Before boot A:** `si_leftover` (§0), which can share a boot with
  other checks. If case 3 leaks, its fix comes next and goes to Shankar
  as a choice.
- **Boot A: steps 1 to 3.** Sharing sits behind a module feature bit, off
  by default. Each isolation test runs with its inject-off control.
  1. Virtual graphics queues on one kernel ring (`rdna2_gq.c` grows the
     scheduler; `fe_q_new`, submit, wait and close move to virtual
     queues). *Test* (new si-client-test case): two and three clients
     draw interleaved triangles, 50 submits each. Every one is
     pixel-exact, and each client's fences come in order. The existing 32
     cases still pass with sharing off and on.
  2. The switch sequence and the audit of §3. *Tests:* A sets the
     context, SH and uconfig registers the executor uses to garbage, and
     B's draw stays exact; A ends with predication on, and B still
     draws; the CE RAM test. *Control:* the switch sequence off (inject
     bit) shows each test can fail.
  3. The cleaner shader. *Test:* `si_leftover` case 4 and the sharing
     version of it (A and B on virtual queues): B sees zeros. *Control:*
     the cleaner off, B sees A's marker. Its cost per switch, 3 runs.
  Step 1 may reach main only with sharing off, and it stays off until
  steps 2 and 3 pass. Steps 2 and 3 go on for the one-owner-after-another
  case at once (§0).
- **Boot B: step 4, close, kill and hang (§5).** *Tests:*
  - A closes with a long job running and finishes within 1 s.
  - A's job never ends (inject: `WAIT_REG_MEM` on memory that never
    changes): B's waiting jobs land, A gets `EIO`, the reset is charged
    to A.
  - The HIGH row's kill, with a client minted through the broker: charged
    to its jail, counts toward the ban, no full GFX reset.
  - A full GFX reset happens only when the unmap is injected to fail.
  - Strikes are counted for a 2 s job while another client waits.
- **Boot C: step 5, two apps through Vulkan, and the sweep.** *Test:* the
  two-drawer case: Ludus drawing while a second client
  (`loader_graphics_instance_rows`) starts after Ludus's first frame.
  Both stay exact, and Ludus's frame time is recorded with and without
  the second app, 3 runs each. Then the `loader_*` sweep and Ludus's
  jailed gate.
- **Later:** compositor priority on the MEC queue, and MCBP
  investigation for a hard deadline.

## 8. Decided in review

- One job per turn (no 2 ms budget for now).
- The cleaner runs between jail accounts only.
- The compute leak has its own HANDOFF row.
- The cleaner runs on a kernel compute queue of its own, not the
  graphics ring (2026-12-26, after it timed out on the graphics ring).

## 9. Two accounts at once: taking turns on every queue (proposal, rewritten 2026-12-27)

Reviewed 2026-12-27 and sound as a first step; its answers are folded in
(9.7). Step (b) is built and on main, off by default (run
igpu-20261227T173743Z-turns). Step (c) is designed in 9.8, not built. Where it differs from §2 to §5 and §7,
this section holds. An **owner** is whom the cleaner separates: a jail and
its uid, or the client node's opener. An **account** is whom turns are shared
among: the app's uid (each app has its own for each person), or the owner
where a mint named no uid.

**Today** one account owns the shader cores (`excl`): a second account's
queue waits up to 3 s for the first's last queue to stop, then gets
`EUSERS`. The cleaner runs at that handover. To let two apps draw at once,
the turn has to be a job, not a queue's lifetime. CU masks can't replace
turns on gfx1036: it has one WGP, both CUs share its LDS, and `WGP_MODE` is
the client's to set (from the register's meaning, not measured).

### 9.1 The turn

- **The switch is `turns`**: kenv at attach, off by default; turning it on is
  Shankar's decision. Off, nothing changes. On, it brings the virtual
  graphics queues of `gfx_share`, and the attach refuses it with `excl=0` or
  with copy queues on (SDMA stays outside turns, so two owners would still
  share the dummy page).
- **One account's work is in the hardware at a time**, compute and graphics
  together, since both pipes use the same LDS and register files. Clients
  write no ring and ring no doorbell, so the kernel's write is the gate.
- **Alone, an account runs as today**: a submit goes straight to its ring.
- **With two or more accounts holding live shader queues, a turn is one job**
  (§8). A submit joins its account's list, in order of arrival, and the
  driver writes one job, waits for its fence, then picks the next account
  with work, round robin. An account alone with work waiting keeps going
  with no clean.
- **Round robin is by account, not by client, VM or jail.** Two clients of
  one uid share one place in the round, so opening more clients buys no more
  turns. If they are in different jails they are two owners, and the cleaner
  still runs between them. Jobs already written when the second account arrives finish
  first.
- **Cost of that rule:** an app's own compute and graphics no longer overlap,
  and the GPU idles between a job's fence and the next write. Neither is
  measured. If it matters, a turn can take several jobs later, but only with
  a time limit, because the wait for a turn is what bounds everyone else.
- **The turn's limit: 250 ms, only while another account waits** (100 ms
  while the compositor does). It runs from the later of two moments: the
  holder's work last moved on, or the other's job began to wait. Past it the
  job is killed, as one of the free kills (9.4). An app alone has no limit but the 4 s
  hang check. Both numbers are kenvs, and the check runs on the 100 ms tick,
  so a kill comes up to 100 ms late. The work an account wrote while it was
  alone gets this limit for each job once somebody waits, and 4 s in all.
- **So long compute must be split when sharing.** A dispatch of 300 ms that
  works alone is killed beside another app. That is a choice for Shankar when
  `turns` is to go on by default; the ICD and the porting notes must say it.
- **Bounds:** the list is the queue's existing 32 pending submits (`EAGAIN`
  past it). With N accounts a job waits at most N-1 turns, each of at most
  the limit, the tick, and the kill's 200 ms.
- **The compositor goes next after every app's turn** if it has work, so at
  most every second turn is its own and it can't starve the apps. Its own
  jobs have the same 250 ms limit.
- **Who is the compositor: whoever opened the client node.** The kernel sets
  a client's kind, never the client: `NODE` for work through
  `/dev/atrium-gpuN`, which attach insists is 0600 root:wheel and only the
  compositor's jail is shown, and `MINTED` for every descriptor the broker
  hands out. An app only ever holds a minted one, has no call to change its
  kind, and `CLIENT_OPEN` refuses flags it does not know. Root's own tools
  through the node count as the compositor too; they are trusted already. If
  frescod later gets a minted descriptor, the mark becomes a `CLIENT_OPEN`
  flag, which only the control node's owner (the broker) can call, set from
  the broker's own configuration and never from an app's manifest.
- **No deadlock from dependencies:** a submit waits for its in-dependencies
  before it joins the list, so a waiting job never holds the turn. An IB that
  itself waits on memory another account must write cannot be satisfied in
  its turn: it is a hang, and its account's fault.

**The handover**, on the service task, which also runs the hang check and
recovery, so the three never overlap:
1. The holder's last written fence has landed, on every ring.
2. The cleaner runs, and the dummy page is checked and zeroed.
3. The next account's job is written, on the graphics ring after the switch
   sequence (§3).

If the last account to run is the next one, 2 and the switch sequence are
skipped. "Last to run" is forgotten when that account's last queue stops, so
a new client under a reused identity is always cleaned for. If a clean fails,
its GPU reset is owed as today and the waiting jobs stay listed. When the
limit of 3 failed cleans in 60 s is reached, they fail with `EIO` rather than
wait without a bound.

### 9.2 What must change in the driver

- **`q->seq` stays the last number written; listed jobs have the numbers after
  it.** Without turns every number is written as it is given out,
  and dead ranges, kill marks and the wait after a wave kill all go up to it.
  They must keep meaning *written*. Otherwise a reset or a kill marks as lost
  jobs that never started, and the wait after a kill waits for a fence nobody
  will write.
- **The virtual graphics queue gets its own fence.** Its jobs carry the
  shared ring's numbers today, and a listed job has none yet. So each job
  ends with two `RELEASE_MEM`s: one to its own queue's fence word, with that
  queue's numbers, then the ring's.
- **The hang clock starts when the job is written**, not when it is
  submitted. Today `head_since` is set at submit, so a job that waited 4 s
  for its turn would be killed as hung.
- **A listed job counts as busy for its VM**, as one in a ring does, so
  memory it uses is not freed under it.
- **The cleaner's queue is made once and kept** (a GPU reset programs it
  again like any other). Today each handover makes and stops one, on a slot
  that is free because no client queue is live. With turns the slots may all
  be taken, so one is set aside for it.

### 9.3 What a handover costs

The clean takes 65 to 90 us, median 74; the longest seen is 203 us
(igpu-20261227T094046Z-deadrace). That is from its submit to its fence.
Not in it, and not measured: making and stopping its queue, the switch
sequence, and the wake-up of the service task.

Two apps at 60 frames a second, each with n submits a frame, alternating
fully, make 120n handovers a second. In one 16.7 ms frame that is 2n cleans:

| Submits a frame, each app | Handovers a second | Cleans in a frame, median | At the longest seen |
|---|---|---|---|
| 1 | 120 | 0.15 ms (0.9%) | 0.41 ms (2.4%) |
| 3 | 360 | 0.44 ms (2.7%) | 1.22 ms (7.3%) |

- How many submits Ludus makes a frame has to be counted first; it picks the
  row.
- The larger cost is the other app's work. Ludus at 1080p spends about 6 ms a
  frame in its scene and shadow passes, so two of them need about 12 ms plus
  the cleans: that should hold 60 a second, with little left over, and not
  120.
- A frame also waits for the job in flight when it is submitted. Beside an
  app with 30 ms jobs, a 60 Hz game misses frames whatever the clean costs.
  Only preemption (§4) changes that.
- **The compositor takes turns too**, because frescod composites on compute.
  It waits for at most one app's job and a clean (9.1), so an app with 30 ms
  jobs still costs it a frame at 60 Hz.
- **Turns are a timing side channel.** An app can tell from its own waits when
  others use the GPU, and roughly for how long. That is inherent in sharing
  one GPU in time, and accepted. It tells nothing of what they draw.

### 9.4 When the account holding the turn goes wrong

The other accounts' jobs are listed, not written, so nothing done to the
hardware can lose them. They wait.

| What the holder does | What happens to it | What the others see |
|---|---|---|
| **Hang** | past the turn's limit (at 4 s when nobody waits) its VM's waves are killed; the job and that VM's other written work read `EIO`; the queue is lost; no GPU reset (igpu-20261227T143511Z-gfxhang) | a wait of up to 0.55 s (250 ms, the tick, the kill), then a clean and their turn |
| **VM fault** | the same after about 12 ms | a wait of milliseconds |
| **Its work won't end after the kill** | a GPU reset, charged to it; banned for 60 s | a wait for the reset (about 0.3 s); their jobs are written after it. Today such work would fail with `EIO` |
| **Exit or close mid-job** | the job has 1 s, then the kill; its listed jobs are cancelled at once | a wait of up to 1.2 s |
| **Banned while it has jobs listed** | they fail with `EIO`; none is written | nothing |

**A 4 s hang found with another account waiting is charged at once**: the app
is banned for 60 s, not given one of the three free kills a minute. With the
default limits this hardly ever happens, because the limit kills the job
first: the other must have begun to wait within the hang's last 0.35 s or so.
It matters when `turn_ms` is raised. A kill at the turn's limit is a free one
first, since the job may only be slow, and so are a hang with nobody waiting,
a VM fault and a close mid-job. All of them count in one counter, so closing
the queue before the limit gains nothing. Kills within 0.9 s count as one, so
an app that keeps at it holds the others up for about 3 s before the fourth
bans it.

**The compositor needs a fallback, in frescod**: when its job is killed or
fails with `EIO`, or a GPU reset is running (about 0.3 s), it shows the last
frame again, and goes over to its CPU path if its queue can't be made again.
Without it one hung app still freezes the screen for as long as a reset takes.

### 9.5 Owed before sharing goes on

Turns remove the cause of several of these. Each still gets its test, because
`gfx_share` by itself (one account, several clients on one ring) keeps it.

| # | Item | What settles it | Test, and its control |
|---|---|---|---|
| 1 | **A reset nobody is charged for.** The shared ring is made with blame 0. The oldest submission that did not land now names the culprit, which is wrong if A left state that hangs B's job | the holder of the turn is charged for its ring, and the switch sequence (item 5) removes A's state | with clients minted through the broker (jail and uid), A's ring is stuck by inject while B has jobs listed: one reset, charged to A, B not banned, B's jobs land. Control: inject no-charge |
| 1b | **A GL2 or TLB flush that times out** is charged to no one, and three uncharged resets in 60 s give the GPU up for everyone | not settled: find out whether a client can cause it at will | A hangs while B frees memory, over and over: no uncharged reset. If one appears, charge the holder |
| 2 | **A kill that drops other accounts' work must be charged at once**, not be one of the free three | under turns it can't happen: only the holder's work is written | the driver counts work of another account it finds written at a kill; it stays 0, and any is charged at once. Control: an inject that writes B's job in A's turn makes it count and charge |
| 3 | **The merge past four killed ranges** marks finished work between two ranges as lost | own numbers per virtual queue (9.2) keep it inside one client; the merge itself stays | one queue with 5 kills of a sibling and none of its results read in between: work inside the ranges reads `EIO`, work after them reads done, and only the two oldest ranges merge |
| 4 | **Another client's jobs interleaved on the ring during a kill** must stay done | the fence and marks are per virtual queue | A, B, A, B on one ring in one account, A's last job hung and killed: B's jobs all read done with the right pixels. The same with two accounts, where B's are listed. Control: marks kept on the ring, B's read `EIO` |
| 5 | **State left on the graphics ring** (context registers, predication, `SET_BASE`, CE RAM) | the switch sequence of §3 | A leaves each one bad, B's draw stays exact, and B reads zeros from CE RAM. Control: the sequence off, each fails |
| 6 | **The shared dummy page** | under turns one account runs at a time, and it is zeroed at every handover. Draws were never measured as writers | case 8c, a faulting draw as the writer, B reads zeros. Control: the zeroing off |
| 7 | **VMIDs and queue slots run out.** There are 15 client VMIDs and 13 compute slots for apps with turns on, one more kept for the compositor (15 without turns), and one account may hold 4 VMs and 8 queues, so two accounts can use up the queues and four the VMIDs | not a leak, and it exists today; an account beyond the limit gets an error, not a wait | the refusal is clean, and a slot freed is usable at once. A fairer limit is a later choice |

Also needed before `turns` goes on, from the review:

| # | Item | Test, and its control |
|---|---|---|
| 8 | **The turn's limit** (9.1) | A's endless job with B waiting is killed within 0.6 s, as a free kill, and B's job lands; closes that kill count with it, the fourth bans; the same job alone runs to the 4 s check. Control: a limit of 4 s, B waits that long |
| 9 | **The compositor next, after every app's turn, with the short limit** (9.1) | two apps and a node client all with work: every second turn is the node's. A minted client asking for it is refused. Behind A's endless job the node waits under 0.45 s |
| 10 | **frescod's fallback** (9.4) | a GPU reset and a killed job under a running frescod: the last frame stays up, then new ones come |
| 11 | **Round robin by account** (9.1) | two clients of uid A and one of uid B, all always with work: B gets half the turns, not a third |
| 12 | **The limit written down for app authors**, and Shankar's choice of its value | the ICD's notes say to split long compute ([written](../spec/aqueduct-gpu.md), §7.1.2; the value is still to be chosen) |
| 13 | **The limit for a queue being closed.** Today a close gives the job up to 1 s to finish whoever waits, and one that finishes in it is not counted. While another account waits, the grace must be what is left of the 250 ms, and a job that runs over is killed and counted as a kill at the limit | a loop of open, 0.9 s of work and close, with B waiting: each is killed at the limit and counted, and the fourth bans. Control: today's grace, none is counted |

*Item 10, what it has to do* (reviewed 2 January, not written). On main only
the display's reset event sends frescod to the CPU path. Any other renderer
error but EBUSY ends its frame loop, and a raster whose fence reads an error
never lands, so its window stays on its last frame.

- A compose that fails, or a device reset: everything goes to the CPU path at
  once and the frame is drawn again.
- A window's raster that fails is that window's fault (it runs a client's
  scene): after its second failure in a short time that window alone is drawn
  on the CPU, the rest stay on the GPU. A failed raster never becomes the front
  surface.
- Back to the GPU after 5 s without a failure, doubled (to about 60 s) each
  time it fails again, with a new queue and VM: a lost queue answers EIO for
  good. A banned jail stays on the CPU path; frescod does not exit.
- One function for the display loop and the headless one, and headless can take
  the GPU renderer, since the iGPU has no display driver before stage 8. Test
  there: a raster killed, a compose failed, a GPU reset; each path against its
  own reference frame. On a screen: owed until stage 8.

*Item 13 as built* (branch `rdna2-close-limit`, not run yet): `rdna2_turn_check`
marks a closing queue past the limit too, and the close (`fe_vq_drain`) stops
waiting at that mark, so its grace is what is left of the limit; with nobody
waiting it is the second it was. The kill is counted as any close's;
`turn_close_overruns` counts the closes cut short so. A compute queue's close never waited
longer than 100 ms for its work, so this is the graphics queues' only. Test:
`si_leftover turngrace` (a 0.2 s job closed with another waiting finishes too);
control `turns_test` 0x40000, where a closing queue is not marked.

**The bound, accepted in review:** an account whose jobs keep running over the
limit holds the others up for about 3 s a minute, since its fourth such event
bans it for 60 s (kills within 0.9 s are one event). Until item 13 is in,
closes that finish within their 1 s are outside it.

**A hang that fills the cores.** A dispatch of hung waves can take every wave
slot: in igpu-20261227T190257Z-gds, 128 waves (4096 lanes) of a refused GDS job
started, of the 512 it asked for, and none ended. With owners at once
(`excl` 0) everyone else would then wait for a slot until the kill at 4 s,
whatever the waves hang on: a loop, a GDS access, anything that never returns.
This is read from the lane count, not measured with a second account.
`si_leftover gdshang` hangs one workgroup only, so it shows that the GDS block
holds no one up, not this. With turns the turn's limit bounds it. A later limit
of wave slots per account, for owners at once, must cover this case too, and
its test is a full-size hang beside another account's job.

### 9.6 Steps and boots

Each step is a branch the reviewer clears before it is built, and each boot
needs Shankar's yes. Every timing is 3 runs an arm.

- **(b) Turns on compute queues**, with the graphics queue still one owner's,
  though its jobs take turns as well. It lands and boots alone, first. It
  includes all of 9.2 except the virtual queue's fence, and the limit, the
  compositor's place and round robin by account. **Boot 1:**
  - Two accounts alternate for at least 1000 handovers: B reads only zeros
    from LDS and registers, and every result is right. Control: the cleaner
    off, B reads A's marker.
  - The driver checks at every write that no other account's work is unlanded
    (`turn_overlap` stays 0). Control: an inject makes it count.
  - Every row of 9.4 on compute, with B's jobs landing. Items 2, 8, 9 and 11.
  - A job that waits longer than 4 s for its turn is not killed. Control: the
    clock started at submit.
  - Times: the whole handover, and one account alone with `turns` on and off.
  - The existing `si_leftover` and si-client-test cases pass with it off and
    on.
- **(c) Virtual graphics queues and the switch sequence. Boot 2:** three
  accounts draw interleaved triangles, 50 submits each, every one exact and
  in order; 9.4 on graphics; items 1, 1b and 3 to 7.
- **(d) Ludus beside a second app, and frescod's fallback. Boot 3:** two
  drawers through Vulkan, both exact, with frame times alone and together;
  the `loader_*` sweep; Ludus's jailed gate; then frescod's compositing time
  beside a game, and item 10.

Three boots if each passes the first time. After boot 3 Shankar gets the
numbers and decides whether `turns` goes on by default.

### 9.7 Settled in review (2026-12-27)

- One job a turn to start with. Later a turn could be every job an account had
  ready when it began, within the limit. Measure first.
- A 4 s hang with another account waiting is charged at once; a kill at the
  turn's limit is one of the three free ones. With the limit in force the
  first can hardly ever happen (9.4).
- The compositor is whoever opened the client node (`NODE`). The only way
  round that is a descriptor of that node passed on by frescod or by root,
  and both are trusted.
- The compute step lands alone, behind the bit, with its own boot.
- **Shankar's to choose when `turns` is to go on by default:** the turn's
  limit, since it kills slow jobs that work (the fourth such kill in a
  minute bans the app for 60 s).

### 9.8 Step (c) in detail: virtual graphics queues (proposal, 2026-12-27)

Reviewed 2026-12-27 and sound; its answers are folded in. Nothing built. From
reading the driver; what is not known is said.

**The virtual queue becomes a queue with its own numbers.** Today's
(`gfx_share`) borrows the shared ring's: its `seq` is a ring number, and its
fence, dead ranges and "busy" are read from the ring. A waiting job has no
ring number, and a skipped one (`rdna2_hq_skip`) would move the ring's fence.
So:
- It gets a writeback page of its own, mapped in the GART in a window after
  the hardware slots', and its own `seq` from 0. `rdna2_hq_landed`, `_busy`,
  `_dead`, `_dropped`, `_killed` and `_skip` then read it like any queue, and
  the `q->ring` cases in them go.
- Each job ends with two `RELEASE_MEM`s: the virtual queue's fence first, with
  no interrupt, then the ring's with one. Whoever sees the ring's fence sees
  the queue's.
- `turn_q()` walks the virtual queues after `hq_live[]`. The list becomes an
  array of 16, the most there can be; the 17th client gets `EBUSY`. The ring
  itself is never an owner's: it is not `held`, so turns do not see it.
- A GPU reset gives every virtual queue its dead range from its own fence, as
  `rdna2_hq_restore` does for a hardware queue, before the ring is programmed.
- The ring is made for the first client and kept until detach. Making it for
  each first client and stopping it after the last costs a KIQ round trip and
  the preamble, and it is the only reason for `gq_gen` and `gq_making`.
- With `turns` on, graphics clients get virtual queues. `gfx_share` alone (no
  turns) goes: nothing uses it, and it would double every test. Its two
  tests (`blame`, `ringfail`) move to turns.

As built (branch `rdna2-vgq`; passed in kit next58, 2026-12-31): a virtual queue has a
slot after the hardware's in `hq_live[]` (`RDNA2_VQ_N`, 16), so kills, turns and
the reset walk it like any queue. Three things wait for `gfx_share` to go: the
`own[]` list, since without turns several clients' work is on the ring at once;
`gq_making`, which only covers making the ring; and the refusal of `turns` with
it. If the ring does not take after a GPU reset, its queues read as lost, and
it is made again once the last of them is gone.
A virtual queue's kill after a VM fault unlatches that fault
(`rdna2_hq_fault_unlatch`), as `rdna2_hq_reset` does for a queue with a ring of
its own. With `turns` on, graphics clients now get virtual queues, and the last
of the 16 slots is the compositor's, so the 16th app's queue gets `EBUSY`.

**Kill, hang and close** act on the virtual queue: kill its VMID's waves, wait
200 ms for its last written number, then a dead range on the queue. If the
ring does not get there, `hq_mark_bad` charges the holder of the turn, which
is the queue itself: `rdna2_hq_own` goes as well, since under turns the oldest
unlanded job on the ring is always the holder's.

**The switch sequence** is written at the first graphics job after a
handover, and after a GPU reset. It is about 950 dwords and the ring has
1024, so it goes in a kernel page and the ring gets one `INDIRECT_BUFFER` in
VMID 0:
1. The clear-state buffer as at queue creation (`gfx10_csb`: `CONTEXT_CONTROL`,
   every context register, `CLEAR_STATE`).
2. `SET_PREDICATION` off, both `SET_BASE`s to 0, `NUM_INSTANCES` 1, streamout
   enables 0, and queries stopped.
3. The SH and uconfig registers our executor relies on without setting them.
   The list comes from an audit of its preamble, and is part of the review.
The wait for the previous owner's work is not needed in it: the driver writes
the next job only after the ring's fence landed.
- *Not known:* whether this chip takes the clear-state buffer from an IB. It
  is written straight to the ring today. If not, the graphics ring grows to
  16 KiB and the sequence goes there.
As built (`rdna2_switch.c`, same branch; passed in kit next58):
- The IB is built once at attach in two GART pages. If that fails, there are no
  virtual queues. It is a submission of its own before the job it is for, and
  no client's. The next job's hang check bounds it, and the GPU reset is charged
  to the client whose work ran before it (`switch_hangs` counts them).
- It goes before a job unless the ring's state is already that owner's: a
  handover, a GPU reset and a new ring each make it owed again.
- *The audit.* Our executor's preamble does not set `REQ_CTRL_ESGS`,
  `REQ_CTRL_LSHS`, the HS stage, the legacy VS stage or any compute register
  of the graphics pipe. Sooner than follow that list, which changes with the
  executor, part 3 writes every SH and uconfig register Mesa shadows for
  GFX10.3 (`ac_shadowed_regs.c`), those two and `COMPUTE_REQ_CTRL`, and the
  eight scratch registers: zero, with every CU enabled. Left out:
  `VGT_PRIMITIVE_TYPE` and `VGT_INDEX_TYPE`, which each draw sets.
- *Performance counters* (passed in kit next58). One owner could leave them counting
  and read the next owner's work from them. The handover, not the sequence,
  stops them, since a compute client can set them too: `CP_PERFMON_CNTL` 0
  (disabled and reset, the streaming ones too), `RLC_PERFMON_CNTL` and
  `RLC_PERFMON_CLK_CNTL` 0, a thread trace turned off (logged, with its status
  before and after) and its buffer registers zeroed (`clean_counters`, by
  register access, turns on or off). *Open:* which counters are selected stays
  readable by the next owner; the trace part has no test but its log line.
- *GDS by its registers* (next42: not reached). `GDS_RD_ADDR`, `GDS_WR_DATA` and
  their pairs are uconfig registers with no VMID in them, so a client's IB may
  reach GDS past its closed range, from a compute queue too. `si_leftover
  gdsreg` probes it. The kernel puts nothing in GDS: no kernel job or register
  write stores there, and only VMID 0 has a range. What was in it before
  attach or a GPU reset is zeroed at attach and in each recovery
  (`rdna2_gds_zero`), and its first and last KiB are read back by the same job:
  on next40 the job landed, yet the registers read all ones before and after, so
  they can't tell whether it worked. `gds_word` is a kernel job now too, and
  `gds_word_reg` the registers. A failure is logged and counted (`gds_zero_failed`) and
  tried once more at the next handover; if that fails too, GDS keeps what it held
  and work goes on (controls: `turns_test` 0x1000, and
  0x2000, where only the first try fails). The zeroing is defence in depth
  behind the closed ranges, which next42 showed to hold on this path (a client's
  reads gave 0 and its writes did not land, on both queue families). If a client may have a
  range (`gds_reach`: `rdna2_gds_open`, or inject 0x2000), a failed zeroing
  stops every handover until a GPU reset and a try that works; `si_leftover
  gdsblock` tests both. Every kit that changes how GDS is handled runs `gdsreg`. With `clean_gds` on, the
  handover's clean must zero it, or nobody gets the GPU. The remedy
  between owners, kenv `clean_gds` (off until it has run): the cleaner zeroes
  all 64 KiB from VMID 0 with `DMA_DATA` at every handover. It goes on by
  default if the probe shows that clients reach GDS; if the CP refuses them, it
  stays off and that is recorded here.
- `turns_test` leaves a part out: 0x20 the context registers, 0x40 the SH and
  uconfig registers, 0x80 the CP state. 0x100 leaves the constant engine's RAM
  as it is, 0x4000 halts that engine,
  0x200 leaves a virtual queue's fault latched, 0x400 hangs one sequence that
  follows an app's work, 0x800 leaves the performance counters on. Root's sysctls: `switches`,
  the sequences written, and `me_cntl`, `CP_ME_CNTL` read back.
- The constant engine runs, and a kernel IB for it zeroes all 64 KiB of its RAM
  in every new graphics ring's preamble (so with `turns` off too) and before
  every switch sequence (`rdna2_ce_prepare`, `rdna2_ce_put`). It needs no wait for the ME: the engine reads the ring in order.
- An owner's own next job does not get the sequence, so a client may rely on
  its own state from job to job only while it is alone. Our executor sets its
  state in every IB; the ICD's notes must say it.

**The constant engine, halted: tried, and it can't be.** Boot next40
(2026-12-27, run igpu-20261227T211842Z-vgq): with `CP_ME_CNTL` bit 24 set the
CP never read the first graphics ring (rptr 0 of 953), so there was no graphics
queue at all, and the kit stopped at its first test. The same preamble was read
at all 15 attaches of the boot before, with the engine running. So the second
way of section 3: it runs, and the kernel clears its RAM. `turns_test` 0x4000 halts it
again, to show that this alone was the cause. What follows is the proposal as it
was reviewed.

Boot next41 (2026-12-28, run igpu-20261228T052904Z-vgq) showed the rest of
that: with the engine running and its RAM cleared the preamble was read and the
queue's own check passed; with 0x4000 it was not (rptr 0). It then stopped on a
fault of `si_leftover`'s: `turndraw` wanted every word of a draw's waves to be
the marker, and a wave's uncovered lanes store none.

**Boot next42 (2026-12-28, run igpu-20261228T061006Z-vgq): 33 of 44 checks.**
Three accounts' 150 draws by turns were exact and in order in all three runs, and after
GFXOFF and a GPU reset; what one leaves in registers, context, the CP, LDS and
VGPRS did not reach the next, and the controls did show it. A client's register packets read
0 from GDS and changed nothing in it (6 of 6 on both queue families), so
`clean_gds` stays off by the rule set before the boot. What failed:
- *The cleaner waited for a fence that never comes.* It starts with a wait for
  the shared ring's last fence. A GPU reset that drops work leaves that fence
  unlanded for good, so no clean landed after it, and each failed clean asked
  for another reset, until three in 60 s stopped the handovers. Now
  `rdna2_hq_fence` names a fence only if work is outstanding, and while a GPU
  reset is owed it refuses: stuck waves may still run then, so nothing is cleaned
  before the reset, and that is not counted as a failed clean.
- *One kill did not end a client's endless job with another client's job behind
  it on the ring*, so a GPU reset followed (`turnabab`). The cause is not known.
  The kill is now repeated every 20 ms while the job has not landed, as amdgpu's
  soft recovery does; the CP's state is logged if that fails, and the test has two more
  shapes to tell a VMID apart from a job behind.
- *The constant engine's tests read nothing*, their controls included: the
  packets sat in an ordinary client IB. Either the engine ignores them there,
  and then no client reaches its RAM and main has no gap, or the test is wrong. `turns_test`
  0x8000 makes the kernel hand the client's IB to the engine itself
  (`turnceraw`), which shows the test's packets work, and the kernel's clear.
- *Two expectations were wrong:* the queue whose job a hang took is lost, so
  the test must open another (`turnswhang`, `turnbase`). A client whose own indirect
  draw reads an unmapped address stops the CP, and that costs a GPU reset, charged to it.

**Boot next43 (2026-12-28, run igpu-20261228T074033Z-vgq): 38 of 42 checks.**
The reset storms are gone: an owed reset, a stuck ring, a hanging switch and the
constant engine's waits each cost at most one GPU reset, charged to its owner, and the next
client's work landed (3 of 3 each). `turnabab` passed in all three shapes with no
reset, but 75 of 81 logged kills needed one kill and 6 needed three (the ones
read were VM faults), so the repeat is not shown to be what fixed it. With
0x8000 the kernel's clear of the constant engine's RAM works, and without it B
reads A's words; from an ordinary client IB nothing reached the engine (3 of 3),
so main has no gap by that route, and the clear on main
(branch rdna2-ce-clear) is defence in depth. The dummy page is still not shown either way:
B's load brought nothing. The failures:
- `turnreset` wanted `ECANCELED` for a closed job that its own reset had
  dropped; `EIO` is right.
- One was the kit's: a check whose helper was missing.
- "After every run" stopped at a run it misread (the engines are halted after a
  GPU reset with no graphics queue, which is normal) and so hid a real fault:
  `turnshare` and `turncomporder` counted `turn_foreign` 1 in 6 of 6 runs. A close that
  killed looked for others' work after the kill, when the next account's job
  could be written already, and in the runs read the closer was charged and banned at its
  first kill instead of its fourth. It is now asked just before the kill
  (`rdna2_turn_beside`).
- The kernel job that reads GDS's first word failed in one of three runs right
  after GFXOFF (two of three on next42) and landed later in the same run. The
  cause is not known; the driver now logs the step and the error.

Seen besides: 1 of 67 forced stops of a compute queue timed out, with turns off,
and cost its account one GPU reset.

**Work lost to a reset its account did not owe.** An app behind another's stuck
job, or with copies in flight, can still lose work to that reset. Such a job
fails with `ECANCELED`, not `EIO`; it is counted (`spared_jobs`), its account is
neither charged nor banned, and its queue is not lost, so the app can submit
again. `EIO` stays for every queue of the account that owed the reset (the same
jail or uid, as for a ban). A reset nobody is charged for spares everyone but the
queue that stuck. When the driver cannot tell any more (more than four such
ranges on one queue; a copy queue keeps only the newest) it says `EIO`, never the
reverse. A closed queue's jobs read `ECANCELED` too, as before; those are not
counted in `spared_jobs`, and the reset's log line names each queue whose jobs are. Tests: `turninno` (another account's stuck
job), `turnasked` (a reset root asked for), and `turnlost` as the control (one
account: `EIO`, nothing counted). `copyspare` does the same for
copies, with turns off, the culprit's own copies as its control.
Review made this a condition of merging. Before `turns` is on by default,
measure how often the kill alone is enough (its count is logged) and how often an
innocent app loses. This part is not compiled or run yet.

*The proposal.* Its microcode is loaded and `gq_me_start` clears its
halt bit, so it runs, and "it cannot run here" (section 3, way 1) is not true
today. Proposal: leave it halted (`CP_ME_CNTL` bit 24). Nothing of ours uses
it. *Not known:* whether the ME and PFP run with it halted, and whether the
preamble's `SET_BASE` for the CE partition then matters. The kernel can't refuse
a client's CE packets, since it does not parse IBs, so a test covers them.
It passes only if all of these hold; if one fails, the CE stays on and the
switch clears its RAM with a kernel CE IB:
- draws are exact with it halted, after a GFXOFF exit and after a GPU reset;
- a client sends `INDIRECT_BUFFER_CONST` on the graphics ring, and
  `WAIT_ON_CE_COUNTER` and `INCREMENT_DE_COUNTER` from the ME side: it ends in
  the kill, or in a reset charged to that client, never an uncharged one;
- the CE is still halted after that recovery (`CP_ME_CNTL` read back);
- the next owner's draw is exact.

**GDS: a gap that exists today, turns or not.** Section 3 says clients get no
GDS, GWS or OA, and that an audit checks it. The module writes none of those
registers, and nothing tests it. If the reset values let a client VMID in, GDS
is memory that every owner shares, and the cleaner does not clear it. So:
- first a test, `si_leftover` mode `gds` (branch `rdna2-gds`), on today's
  module: A fills GDS and reads it back, then B, another owner, reads all of
  it. The attach also reads back, for each client VMID, its GDS, GWS and OA
  ranges, `SH_MEM_CONFIG` and `SH_MEM_BASES`, the trap handler's TBA and TMA
  (nothing sets them; 0 or the same for all is fine, since a client's trap
  only jumps inside its own VM) and the scratch setup. Positive control: one
  VMID given a size on purpose;
- then the attach, and every GPU reset, zeroes the ranges for VMIDs 1 to 15,
  and the same test reads none of A's words.
  As built (branch `rdna2-gds`): `rdna2_gds_close`, called by
  `rdna2_vm_init` and `rdna2_vm_restore`, writes 0 to the four registers of
  VMIDs 1 to 15 and reads them back; one that is not 0 fails the attach (no
  client node) or the recovery. Offsets are from Linux 7.3's
  `gc_10_3_0_offset.h`, the values from `gfx_v10_0_init_gds_vmid`.
Both arms go in one kit, ahead of the rest of step (c). One module does both:
- as attached with inject 0x2000 it leaves the ranges as the reset gave them,
  which is today's behaviour; root's sysctl `vmid_regs` reads all 16 VMIDs'
  registers back (`si_leftover gds` and `gdsregs` print them);
- the control: with that inject, `gds_open` gives VMIDs all of GDS, and then
  B must read A's words. If it does not, the test can't see a leak and its
  pass means nothing;
- without the inject, `gdsregs` checks the ranges are 0 as attached, after a
  GFXOFF exit and after a GPU reset, and `gds` that B reads none of A's words.
- first run (igpu-20261227T190257Z-gds): **the gap was real.** The reset gives
  every VMID all 64 KiB of GDS and 64 GWS entries, and B read 16352 of A's 16384
  words, 3 of 3. With the fix every range reads 0 in all three states, and B
  read none. That run's verdict is still FAIL, for the `gds` jobs did not
  complete in either arm, which the checks asked for. The likely cause: a GDS
  access out of range never returns, so its wave hangs (RADV has a note that
  streamout hangs with too little GDS). Open, that was the one wave with the
  last word, which the shader's M0 can't take in; closed, it is every wave, and
  the job is killed as any endless one is, with no GPU reset. The test now
  leaves the last 256 bytes out, expects that kill when closed (`gds-refused`),
  and runs an ordinary job after it (`gds-next`).
- `gdshang` (kenv `excl` 0): while a client's one-workgroup job hangs, first in
  a loop, then on a refused GDS read, a third account's jobs on another queue
  must take no longer than before.
- second run (igpu-20261227T194004Z-gds): **PASS, 7 of 7**, 3 runs a case, the
  same module. Control: every job landed and B read all 16320 of A's words, so
  leaving the last 256 bytes out did end the hang there. Fixed: the accesses
  are refused, B reads nothing, there is no GPU reset, and an ordinary job runs
  after. The third account's slowest job took under 1 ms alone, beside the loop
  and beside the hung GDS read.
- not read back: `COMPUTE_TMPRING_SIZE` and `SPI_TMPRING_SIZE`. They are
  registers a client's own IB sets, and scratch is addressed in its own VM.

**Commits, each reviewed:**
1. GDS closed, with its test. Worth having on its own.
2. The virtual queue's own fence and numbers, the kept ring, and turns over
   them; `turns` still refuses graphics clients.
3. The switch sequence and the constant engine, with an inject that leaves
   each part out; then graphics clients are let in.
4. The tests of 9.5 items 1, 1b, 3 to 7, and three accounts drawing
   interleaved.
1 has a kit of its own, first; 2 to 4 share a boot, each with its own verdict.

**The tests (commit 4, `si_leftover`; passed in kit next58):**
- `SI_TURN_FAMILY=gfx` runs the turn modes of boot 1 on graphics queues: 9.4's
  rows, the order, and `turnslots` with 15 queues for apps.
- `turndraw`: three accounts, 50 draws each, all three submitted before any is
  waited for; every pixel and word right, the log in order.
- `turnstate` (item 5): eight registers and predication, first within one
  account (what does not stay there is reported as not shown), then across.
  Controls: `turns_test` 0x20, 0x40 and 0x80.
- `turnce`: the constant engine from a client: A's words in its RAM stay for A
  and read zero for B; counters left unlike, and an endless wait, cost only A,
  an engine left waiting after A's job landed (`turnce-spin`) too.
  Control: `turns_test` 0x100.
- `turnring` (item 1, inject 8), `turnfree` (1b), `turnabab` (4), and
  `turnlost`, which is `ringfail` for one owner's two clients. `ringfail`'s
  control has no counterpart: a virtual queue's fence is no longer the ring's.
- After the first review (passed in kit next58): `turnswhang` (a sequence that hangs
  is charged to the client before it), `turnbase` (`SET_BASE` left by another
  owner; control 0x80), `turndummy` (item 6, a draw as the writer; control
  inject 0x100), `perfleft` (control 0x800), `gdsreg` (with and without
  `clean_gds`), and `drawexcl`, drawing with turns off, and the constant
  engine's RAM from one owner to the next there.
- *Not written:* item 3, since the fourth kill bans the account, so five need
  the driver's self-test. It can wait (review). `SET_BASE` for dispatches on the
  graphics ring is put back but not tested.

**Settled in review:** the constant engine was to be halted, on the test above;
it failed (above), so its RAM is cleared. An
idle mapped ring is normal for GFXOFF; check that the sequence assumes no
state survives a GFXOFF exit, and that a doorbell wakes it. The switch
sequence is where no client can write or skip it, and runs before the new
owner's first job. `gfx_share` goes once drawing by turns passes, after its
two tests have moved. GDS comes first.
