# igpu-20261227T105637Z-cpcheck: the CP check's missing stores, the dead-range controls, a close under a hung job

One boot on girivs-ubuntu's iGPU (gfx1036), 10:47:36Z to 10:56:45Z, kit `igpu-tools/next29`. Verdict: **FAIL, 15 of 17 checks**. Load
average at most 1.2, 24 cores. Modules: new `fb92fc09` (rdna2-boot-29 4a5a9bd69: rdna2-dead-range, stop-fence and clean-cost), old
`4be6cf7e` (the previous run's), olda `f37b4cdd` (old plus VM A's own write-back fence, rdna2-boot-28a 6aa556f51).

| Check | Result |
|---|---|
| CP check, new | 30 of 30, 64 stores each |
| CP check, old plus VM A's fence | 10 of 10 |
| CP check, old | 1 of 30 failed, with 0 stores (recorded, not judged) |
| Dead ranges: no inject; the race forced (0x400000) | 3 of 3 each |
| **Dead ranges: the old order (0xC00000)** | **counted as failed**: round 1's line was cut by another console line ("the second hang DON"); to be run again |
| Controls 0x100000, 0x200000 | 3 of 3 each, wrong in the way they should be |
| **hangclose, gfx_share 0** | **0 of 3**: the job never reads done, but the next graphics queue's first job fails with EIO |
| hangclose, gfx_share 1 | 3 of 3 |
| ringfail; its control (0xc02008) | EIO 3 of 3; DONE 3 of 3 |
| blame | 3 of 3 |
| Witness | no reversal, assert or panic |

- **hangclose with gfx_share=1 shows that the fixed path runs.** Only the KASSERT (`gq_gen`) guards against reading the freed ring itself.
- **The old module read a killed compute job as DONE in 3 of 3 closes** (`hco*.txt`), the new one in 0 of 3: what rdna2-stop-fence fixes.
- **A graphics queue closed under a hung job leaves the ring stuck** (old and new alike, 6 of 6). The stop trusts an inactive HQD and marks
  no reset owed, so the next queue is made, its first job never lands, its reset fails (60) and the GPU is reset. Which unmap returned
  success is not in the logs. By the code another app can be the one hit, and charged; that was not run here. Fix, not yet built or
  run: branch `rdna2-gfx-close`.
- **The CP check:** with VM A's own fence no attach missed its stores (40 of 40). One failure in 30 without it is a low rate, so this run
  alone does not say much; it fits the stores sitting in GL2 rather than being lost.
