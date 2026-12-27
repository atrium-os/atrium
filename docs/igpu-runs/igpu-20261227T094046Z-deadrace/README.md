# igpu-20261227T094046Z-deadrace: the dead-range race forced, and the cleaner's cost

One boot on girivs-ubuntu's iGPU (gfx1036), 09:39:24Z to 09:40:54Z. Module `4be6cf7e` from rdna2-boot-28 998086bff (main, rdna2-dead-range
bab58a98d, rdna2-clean-cost 4a981bfce). Kit `igpu-tools/next28`. Verdict: **FAIL, 7 of 9 checks**. Load average 0.6 to 1.0, 24 cores.

| Check | Result |
|---|---|
| The cleaner's cost, 3 runs of 20 refusals and 20 cleans | every clean landed |
| No inject: two hangs, work between them | both hangs failed, the work between done |
| The race forced (0x400000) | the fence read 0 before the wave kill and 1 after, then 2 and 3; both hangs still read failed, the work between done |
| The race with the old order (0xC00000) | **did not reach the queue self-test**: the CP check before it failed |
| Control 0x100000 (one widened range) | **did not reach the queue self-test**, the same way (it behaved as it should in igpu-20261227T085544Z-bootnext) |
| Control 0x200000 (no range) | both hangs read done, as they should |
| Witness | no reversal, assert or panic |

- **Not shown:** that the old order goes wrong under the forced race. The fix holds under it.
- **The two failed CP checks.** In both, the only difference from a passing attach is that the CPU read none of VM A's 64 stored values
  (64 in the passing ones); VM B's fault, its VMID and page, and the packet writes were all right. The injects are read only in the queue
  reset, which had not run yet, so they did not cause it. Likely cause, from the code, not proven: the test's pages are NC since 25 December,
  so stores can stay in GL2, and the fence that would write GL2 back is stuck behind VM B's fault. All other faulting CP checks on file since
  then passed (10 of 12 in 4 boots, counting this one). A lost store is not ruled out by these logs.
- **The cleaner's cost:** `clean_us_last` over 20 single handovers was 65 to 90 us (median 74); the longest of the first 60 cleans 203 us.
  This is the clean itself as the driver times it, not the whole handover.
