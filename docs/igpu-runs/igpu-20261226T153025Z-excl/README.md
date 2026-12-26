# next19: the cleaner and one owner at a time (2026-12-26, 15:28Z)

Kernel ATRIUM (INVARIANTS+WITNESS) f9fd2972; module 9565c033
(`rdna2-shared-gq` 816fbeb9b); executor ea59a27f; driver dc58ef09;
si-leftover e8f1af93. The run finished with no panic and no WITNESS lines.

- **The cleaner works on compute.** With it on, nothing leaks one
  after the other: gpr and gpr64-shared case 2 show 0 of 3594240 words,
  and the lds kinds show 0 words. With it off (inject 0x100), every kind
  leaks in cases 2, 3 and 4, as in next17. 173 cleans landed.
- **lds cases are INCONCLUSIVE.** The lds writer and reader ran on 3 of
  the 4 SIMDs in the control too, so this is the test's coverage, not the
  cleaner's.
- **Case 3, gpr, PASS.** The reader was let in after the writer's queue
  was gone, and the cleaner had run.
- **On the graphics ring, the cleaner did not land (ETIMEDOUT).**
  - Its SET_SH_REG and EVENT_WRITE lacked the shader-type bit.
  - The graphics queue then would not stop, and the third reset in 60 s
    gave up on the device. Everything after that failed: rows, Ludus and
    the excl cases.
  - Fixed in bd2cd0c14.
- **si_client_test 4 and 5 failed with EUSERS.** The test makes a second
  VM while the first VM's queue lives, and each VM was its own owner.
  Unminted clients are now owned by their real uid (bd2cd0c14).
- **inject 0x200:** the refusal (EIO) and excl_n 0 pass. The next queue
  failed: the refused queue never named its slot, so freeing it stopped
  pipe 0 queue 0, the KIQ's. Fixed in bd2cd0c14.
- **inject 0x400 (the cleaner's IB too long):** EIO, excl_n 0, no clean
  counted. PASS.
