# igpu-20261227T085544Z-bootnext: the shadow fix, copy queues, dead ranges

One boot on girivs-ubuntu's iGPU (gfx1036), 08:47:41Z to 08:56:03Z. Modules: rdna2-boot-next d8aa78ea0 (`a64f103d`), and
rdna2-copy-bound 76e7d0784 for the copy stages (`1b8b4e28`). Executors: d8aa78ea0 (`d96befd6`), and rdna2-boot-flushwait efbbf0eb1
for the last stage (`2911bcc1`). Ludus's reference program from 64a122fe. Verdict: 28 of 29 checks, then 5 of 5; the one failure
is the kit's own mistake (below).

| Stage | Result |
|---|---|
| `loader_graphics_depth_discard`, kill export on, 3 runs | every texel exact |
| the same, off (the control), 3 runs | the discard does nothing: 32,768 of 65,536 texels wrong for the checkerboard, and for the 8-pixel squares too |
| Ludus's three cut-out shadow tests, on, 3 runs | all pass; the batch 2,154 of 921,551 px off, the turned spot within its allowance |
| the same, off (the control), 3 runs | all three fail, with igpu-42's own counts: 17,233 and 14,088 px |
| the other 31 reference tests, on | all pass |
| si-client-test | passes |
| copy queues, merged with main (copy1's sections 1 to 5) | all 13 checks pass, the unchecked control faults as it should |
| dead ranges, and the controls 0x100000 and 0x200000 | pass; both controls fail as they should |
| CB/DB flush wait at an attachment barrier, own executor | 3 of 3 exact, no GPU reset |
| witness | no reversal, assert or panic |

- **The failed check** ran `si-leftover einval` with `gfx=1`; that mode needs `gfx=0`, so the graphics queue it expects refused was
  given, and each run did 40 cleans, not 20. All 120 cleans landed.
- **The cleaner's cost is still not measured.** `clean_us_last` reads 0 and `clean_us_max` 10,003: `getsbinuptime` only moves once a
  clock tick, so a clean reads as nothing or as one tick. No clean's wait slept to its timeout (`clean_wait_timeouts` 0 of 235).
- **Dead ranges: the race itself did not happen here.** The fence read the same before and after the wave kill in both resets
  (0 and 0, 2 and 2), where igpu-20261227T041943Z lost its range to a fence that landed in between.
- Load average during the boot: 1.4 to 3.7 (another thread's builds), 24 cores.
