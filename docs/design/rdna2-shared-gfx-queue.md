# Sharing the iGPU's graphics queue between apps (design note)

Status: proposal for review, 2026-12-26. Nothing here is built yet.
Spec: [atrium-gpu-amd-rdna2.md](../spec/atrium-gpu-amd-rdna2.md),
§5 "Stage 9a-9b" (the graphics queue for clients), "Copy queues for
clients" (the shared-ring pattern this follows), "A reset an app causes is
charged to it".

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

What `CLEAR_STATE` doesn't reset (SH and uconfig registers) is set by our
executor's preamble and per-draw state. A step audits that, and a test
proves it (§6 step 2). A hostile previous client can then neither break
the next one's draws nor leave values for it to read. Writing to
privileged registers stays refused (`si_privreg`).

**Leftover LDS and registers (the LeftoverLocals class of leak).**
- A wave can read LDS and VGPRs that a previous wave, possibly from
  another VMID, left behind.
- amdgpu's answer is a *cleaner shader*, run between jobs of different
  processes when `enforce_isolation` is on. It clears LDS and GPRs
  ([kernel docs](https://docs.kernel.org/gpu/amdgpu/process-isolation.html)).
- We'd do the same: a kernel-owned gfx1036 compute shader, dispatched on
  the graphics ring in VMID 0 at each switch. It fills every CU with
  workgroups that zero all their LDS and all their VGPRs and SGPRs.
  Cost to be measured (expected tens of µs).
- The same leak exists today between compute queues of different clients,
  which run side by side on the MEC. That is out of scope here, but I've
  noted it for a row of its own: it would need the cleaner between jobs
  on the MEC too, or keeping clients off shared CUs.

**Per-jail limits.**
- A virtual graphics queue counts against the fd's existing queue quota
  (8 queues per fd).
- One per device, per jail account (`FEAT_ACCOUNT_PER_JAIL`), so a jail
  can't buy more turns by opening more queues.
- At most 16 virtual graphics queues on the device. The 17th gets `EBUSY`.

## 4. Fair turns

- The scheduler takes turns **per jail account, not per queue**, round
  robin among accounts that have work waiting.
- A turn is one job, or a client's jobs up to a 2 ms budget estimated
  from that client's recent job times. Then the next account goes. A
  frame of an app is usually one job, so two games alternate frame by
  frame.
- Only one client's jobs are in the ring at a time. The next client's
  jobs are written after the switch sequence, so they can't start
  before the previous client's jobs end.
- **A long job still blocks the others until it ends.** Without
  preemption, the bound is the hang check: 4 s, as today. A shorter limit
  while others wait (for example, a job running 1 s with others queued is
  stopped and charged as a hang) would change what users get: long
  legitimate work would fail. I'd leave it at 4 s and ask Shankar before
  shortening it.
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

Each kernel step needs a boot (Shankar's yes for each). Host work comes
first: kernel unit tests where they exist, cross builds, and the review.

1. **Virtual graphics queues on one kernel ring** (`rdna2_gq.c` grows the
   scheduler; `fe_q_new`, submit, wait and close move to virtual queues).
   - *Test* (new si-client-test case): two and three clients drawing
     interleaved triangles, 50 submits each. Every one is pixel-exact,
     and each client's fences come in order. The existing 32 cases still
     pass.
   - **Boot.**
2. **The switch sequence** (wait, `CONTEXT_CONTROL`, `CLEAR_STATE`) and
   the register audit.
   - *Test:* client A's IB sets the context, SH and uconfig registers the
     executor uses to garbage. Client B's draw must stay exact.
   - *Negative control:* the switch sequence off (an inject bit) shows the
     test can fail.
   - **Boot.**
3. **The cleaner shader.**
   - *Test:* client A writes a pattern to all of LDS and its VGPRs.
     Client B reads LDS and VGPRs without writing them and must see zeros.
   - *Negative control:* with the cleaner off (inject bit), B sees A's
     pattern.
   - Measure the cleaner's cost per switch, 3 runs.
   - **Boot.**
4. **Close, kill and hang** (§5).
   - *Tests:*
     - A closes with a long job running and finishes within 1 s.
     - A's job never ends (inject: `WAIT_REG_MEM` on memory that never
       changes): B's waiting jobs land, A gets `EIO`, the reset is
       charged to A.
     - The minted-through-the-broker kill of the HIGH row.
     - A full GFX reset happens only when the unmap is injected to fail.
   - **Boot.**
5. **Two apps through Vulkan.**
   - *Test:* the two-drawer case: Ludus drawing while a second client
     (`loader_graphics_instance_rows`) starts after Ludus's first frame.
     Both stay exact, and Ludus's frame time is recorded with and without
     the second app, 3 runs each.
   - Then the `loader_*` sweep and Ludus's jailed gate.
   - **Boot.**
6. **Later:** compositor priority on the MEC queue, and MCBP
   investigation for a hard deadline.

## 8. Open questions for the reviewer

- Is per-account round robin with a 2 ms turn budget the right default,
  or one job per turn?
- Should the cleaner run on every client switch, or only between
  different jail accounts (cheaper; two queues of one jail trust each
  other)? I lean to between accounts.
- Should the compute-queue LeftoverLocals gap get its own row now?
