# igpu-20261227T122521Z-gfxclose: a graphics queue closed under a hung job, and the dead-range controls again

One boot on girivs-ubuntu's iGPU (gfx1036), 12:20:45Z to 12:25:29Z, kit `igpu-tools/next30`. Verdict: **PASS, 17 of 17 checks**.
Load average 1.1 to 7.1 on 24 cores (the peak, 12:23:57Z to 12:25:17Z, falls in the client runs). Modules: new `6ac338df`
(rdna2-dead-range 656f3e84b, with rdna2-gfx-close 57f9c4b36 merged in), old `b38e5554` (main bbdd2b994, the control).

| Check | Result |
|---|---|
| Dead ranges: no inject; the race forced (0x400000) | 3 of 3 each: hangs failed, the work between done |
| The forced fence moved (race and old-order runs) | 6 of 6 |
| Dead ranges: the old order (0xC00000) | 3 of 3 wrong in the way it should be: every hang reads done |
| Controls 0x100000, 0x200000 | 3 of 3 each, wrong in the way they should be |
| hangclose, gfx_share 0 (0 of 3 in the last run) and 1 | 3 of 3 each, no GPU reset |
| **hangother, new: another account after the stuck queue** | **3 of 3**: its first job ran 2 to 3 ms after the close returned, no GPU reset |
| **hangother, main (the control)** | **failed 3 of 3**: its first job got EBUSY after about 4.2 s, one GPU reset |
| ringfail; its control (0xc02008) | EIO 3 of 3; DONE 3 of 3 |
| blame | 3 of 3, charged to A |
| Witness | no reversal, assert or panic |

- **The cost is in the close:** it took 997 to 1002 ms on the new module (the 1 s given to the work), 1 ms on main.
- **Not exercised:** the branch for a ring that stays stuck or a failed preempt (RESET_QUEUES, a GPU reset owed by the closing app).
  All 6 closes the driver logged ended with the ring at its end and preempt 0.
- **Not fixed here:** a close that ends in a wave kill is not charged, so an app can loop hang and close; and a wave kill hits every
  queue of its VMID.
