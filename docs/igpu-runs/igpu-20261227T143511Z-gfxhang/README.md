# igpu-20261227T143511Z-gfxhang: a hung or faulted graphics queue is freed without a GPU reset

One boot on girivs-ubuntu's iGPU (gfx1036), run started 14:27:06Z, guest down 14:35:19Z, kit `igpu-tools/next34`. Verdict: **PASS,
23 of 23 checks**, 51 client runs, 3 an arm, each on a fresh attach. Module `54f9ce07` (rdna2-no-resetq 88765bc03); main's driver
before it is `cbe0309b`. Load average at most 1.27 on 24 cores. A second queue of the same account, on a VM of its own, has a job running.

| Arm | The job | GPU resets | The other queue's job | The next graphics queue |
|---|---|---|---|---|
| **Hang**, found by the 4 s check | EIO, 3 of 3 | **0** | still runs | 1024 of 1024 words right |
| **VM fault** (a store to an unmapped address) | EIO after 12 to 13 ms, 3 of 3 | **0** | still runs | 1024 of 1024 words right |
| Control: hang, waves left (inject 0x8) | EIO | 1, 3 of 3 | lost | refused: the account is banned for a minute |
| Control: hang, main's driver before this | EIO | 1, 3 of 3 | lost | refused, the same |

- **The fault arm's outcome was open:** the kit allowed, before the boot, one GPU reset if the fence did not land within 200 ms of a
  faulted store. It landed all 3 times. No fault stayed latched (`fault_left` 0) and none was another VMID's (`fault_other` 0).
- **The closes without RESET_QUEUES:** a stuck ring and a failed preempt each end in one GPU reset charged to the closer, 3 of 3.
- killcharge, hangclose, hangother, killsib, blame, ringfail and its control: 3 of 3. Witness clean.
- **Read the numbers, not the words, in the two controls' RESULT lines:** they say "Device busy" for every error, because the test
  prints several `strerror` results in one call and they share a buffer. The checks compare the numbers (5, EIO).
