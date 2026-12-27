# igpu-20261227T132838Z-killcharge: apps that keep hanging the GPU are charged, and the two close paths nothing had reached

One boot on girivs-ubuntu's iGPU (gfx1036), 13:20:48Z to 13:28:46Z, kit `igpu-tools/next31`. Verdict: **PASS, 16 of 16 checks**,
27 client runs, 3 an arm. Load average 0.2 to 1.1 on 24 cores. Module `9dee882d` (rdna2-kill-charge 02cbf67f4); the controls are
the same module with inject 0x4000000, which charges nobody.

| Check | Result |
|---|---|
| Three hung closes a minute, graphics and compute | free, 3 of 3 each |
| **The fourth** | **charged to its account, whose next mint gets EBUSY, 3 of 3 each**; the other account runs on |
| Ten hung queues opened up front, closed one by one | charged at the 4th close, 3 of 3 |
| An exit with 4 hung queues; a queue the hang check killed | not charged; counted once; 3 of 3 each |
| Control: nobody charged | only the three charge checks fail, 3 of 3 |
| **A close whose ring stays stuck** (inject 0x1000000) | **3 of 3**: one GPU reset, charged to A alone, B's jobs run, A's job never reads done |
| **A close whose preempt fails** (inject 0x2000000) | **3 of 3**, the same |
| Control for both: nobody charged | only the charge check fails, 3 of 3 each |
| The ban ends | A's queue works again 61.1 s after the close, once a path |
| hangclose, hangother, blame (gfx_share 1) | 3 of 3 each |
| Witness | no reversal, assert or panic |

- **The cost of a forced close:** it returned after 1105 to 1115 ms, the GPU reset was done 1404 to 1433 ms after it began, and B's
  first job had run after 1409 to 1439 ms.
- **RESET_QUEUES never took the queue off** in these 12 forced closes (error 60 each time), so all of them went on to the GPU reset.
  The case where it works has not been seen.
- **Each expected kill happened** (dmesg-all.txt, one killcharge run): 7 graphics and 7 compute closes, 4 for the exit with
  4 hung queues (each on a VM of its own, so 4 real kills made one event), 1 by the hang check and 4 of the queues opened up front.
- **Not fixed here:** a child that closes its dead parent's queues one by one is charged for them (`rdna2-kill-teardown`), and a wave
  kill hits every queue of its VMID.
