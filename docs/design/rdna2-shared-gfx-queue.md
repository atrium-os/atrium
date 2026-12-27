# Sharing the iGPU's graphics queue between apps (design note)

Status: approach agreed by the reviewer (one kernel ring), 2026-12-26,
with the changes of its first read folded in. Nothing here is built yet.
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
  mask for client VMIDs). The audit checks the module sets them so.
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
  GDS does not apply (clients get none).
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

## 9. Two accounts at once: taking turns on every queue (proposal, 2026-12-27)

Today one account owns the iGPU (graphics ring and every MEC queue) and a
second account's queue waits up to 3 s for the first's last queue to stop,
then gets `EUSERS`. To let two apps draw at once, the turn has to be a job,
not a queue's lifetime. Not reviewed; nothing built.

**Why not CU masks on gfx1036 (§0's first option).** The part has one WGP
(two CUs), and a WGP's LDS is shared by both CUs. Whether a wave may use the
whole WGP's LDS is `WGP_MODE` in the dispatch's `COMPUTE_PGM_RSRC1`, which
the client's own IB sets, so a CU mask that gave each account one CU would
still leave the other CU's LDS readable. (From the register's meaning, not
measured; `si_leftover` with a CU mask would show it.) So on gfx1036 the
accounts take turns.

**The turn.**
- Every client queue is already a kernel ring (`rdna2_hq_submit` writes
  `ACQUIRE_MEM` + the client's IB), so the kernel decides what reaches the
  hardware. A queue of an account that does not hold the turn keeps its
  submits in a kernel list instead of its ring.
- An account holds the turn until its work in the rings lands and another
  account has work waiting (or after a budget, §4's one job per turn to
  start with). Then: wait for every ring's last fence, run the cleaner,
  hand the turn on and write the waiting account's listed submits into
  its rings.
- Compute and graphics take turns together: LDS and the register files
  are the CU's, so a clean between accounts must have both pipes idle.
- The compositor is the exception to watch: frescod composites on compute,
  and taking turns with it would put games' frames in its way. Until §4's
  priority lands, frescod's account goes next at every turn.

**What it costs: the clean, per turn.** At 60 frames a second each, two
apps hand over about 120 times a second, so the clean has to be well under
a millisecond. **It is: 65 to 90 us, median 74, the longest seen 203 us**
(igpu-20261227T094046Z-deadrace), so 120 a second cost about 9 ms of each
second, plus making and stopping the cleaner's queue, not measured. `clean_ms_max` had read 9 to 10 ms, which was the clock's step. How
it was measured, and what is left:
1. `clean_us_max` and `clean_us_last` (µs), and a count of waits that ended
   by the 10 ms timeout rather than an interrupt.
2. The cleaner's queue made once at attach and kept (no create and stop per
   clean).
3. Measured over 3 runs of the existing exclusivity kit; no new hardware
   behaviour is needed.
If the clean stays near 10 ms on the GPU itself, sharing by turns costs too
much for games and the choice (turns, or one owner, or a smaller clean)
goes to Shankar with the numbers.

**Steps.** (a) the clean's cost, above; (b) turns between accounts behind a
feature bit, off by default, with the existing `si_leftover` cases run with
two accounts interleaving (B must read zeros; control: the cleaner off);
(c) the graphics queue's virtual queues (§2 A, §7 boot A) on top of the
same turn; (d) Ludus beside a second app (§7 boot C).

