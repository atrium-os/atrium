# igpu-20261227T140435Z-killsib: a job killed along with another queue of its VM reads EIO

Stage 1 of one boot on girivs-ubuntu's iGPU (gfx1036), run started 13:58:37Z, kit `igpu-tools/next33`. Verdict: **PASS, 21 of 21
checks**, 33 client runs and 15 self-test runs, 3 an arm. Load average at most 0.86 on 24 cores. Module `cbe0309b`
(rdna2-kill-siblings db225c916); the control is the same module with inject 0x40000000, which marks nothing.

Two queues on one VM, both with an endless job; stopping one kills the waves of both. What the other queue's job reads:

| Stopped / beside it | Fix, gfx_share 0 and 1 | Control, gfx_share 0 and 1 |
|---|---|---|
| compute closed / compute | EIO, 6 of 6 | **DONE, 6 of 6** |
| graphics closed / compute | EIO, 6 of 6 | **DONE, 6 of 6** |
| compute closed / graphics | EIO, 6 of 6 | **DONE, 6 of 6** |
| compute killed by the hang check / compute | EIO, 6 of 6 | **DONE, 6 of 6** |

- So the bug was real: without the marks, killed work read as finished every time. With them EIO came 0 to 23 ms after the close.
- In every run a job that queue had finished earlier stayed done, and its next job ran.
- The dead ranges (their add was rewritten) and their four controls, hangclose, hangother, ringfail, blame and killcharge: 3 of 3.
- Not covered: the merge past four ranges, and another account's jobs interleaved on the shared ring during a kill. Both tests are
  owed before `gfx_share` goes on.
