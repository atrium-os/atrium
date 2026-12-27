# igpu-20261227T154730Z-turns: no turn was ever given; the cleaner's queue sat on a MEC queue this GPU does not have

One boot on girivs-ubuntu's iGPU (gfx1036), kit `igpu-tools/next35`, run started 15:39:50Z, guest down 15:47:38Z. Module
`a3ac1288` (rdna2-turns 5fc51dc3a). Verdict: **FAIL, 15 of 27 checks failed**; 93 client runs, 3 an arm. Load average at most 2.13.

- **Turns off (`turns=0`): every check passed**, 3 of 3: excl, killsib, killcharge, hangclose, hangother, stuckclose (stuck ring and
  failed preempt), gfxhang (hang and fault). Witness clean over the whole run.
- **Turns on: no handover succeeded.** The cleaner's queue was put on pipe 3 queue 7, whose HQD never took ACTIVE (171 of 171
  attempts, three tries each). So each clean failed, each cost a GPU reset, and after three nobody got the cores for 60 s: every job
  read EIO. It failed closed, no job ran uncleaned and `turn_overlap` stayed 0, but nothing about turns was tested.
- **Cause:** the driver takes MEC1 for 4 pipes of 8 queues, as on gfx10.1. gfx10.3 has 4 a pipe: amdgpu sets 4 for Sienna Cichlid
  ([patch](https://lists.freedesktop.org/archives/amd-gfx/2020-June/050045.html); its value for 10.3.6 was not read). Our own logs
  agree: queues 0 to 3 of every pipe have run, none above has, and in igpu-20261225T080932Z a client got exactly 15 queues
  before pipe 0 queue 4 failed and cost a GPU reset charged to no one. **main has this too**, for a 16th compute queue.
- **Do not read these passes as evidence:** the controls `turnsib` with turns_test 4 and `turnlong` with turns_test 2 passed only
  because every job read EIO. Both now also require that the rest worked. `turnoverlap` (turns_test 1) skips the clean, so it
  did run, and its counters do count.
