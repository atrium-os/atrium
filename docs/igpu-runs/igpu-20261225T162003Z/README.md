# Shipped module 8f1222a4 and the GL2 self-test (240db962, then 880f9c6b)

Shipped build of the branch (no self-test): kchk-ship.txt (si_client_test
32/32 at gfx=1, cycle, SDMA stage 7, power, gpucheck, gate 10/10, sweep 65
of 68 with the 3 known refusals), contain-ship.txt (si_contain exit 0),
cache-ship.txt (si_cache 5/5).

Self-test (gl2st.sh, 3 runs with the upkeep, 3 under inject 0x40):

- v1 (gl2st-v1.txt): the stale-clean case let A's IB finish; its fence
  writes GL2 back and invalidates it, so that case could not fail.
- v2 (gl2st.txt): A's read is followed by a wait that never ends and a
  queue reset. Both arms, all runs: B read 0/64; GL2C saw every one of
  B's requests miss (6 of 6, 5 of 5). Dirty case: the CPU saw 0/64 of A's
  fill before the queue reset and 64/64 after it. The queue reset itself
  writes GL2 back and drops A's lines, so with or without the driver's
  upkeep no line of A's reached B. The negative control still does not
  fail on gfx1036: the upkeep is defence in depth here.
