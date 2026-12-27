# next36, 2026-12-27: 4 queues a MEC pipe (arm A), and turns between owners (arm B)

- **Arm A**, branch `rdna2-mec-queues` e30bd1239: PASS, 8 of 8 checks.
  15 compute queues each run a job, and a 16th gets EBUSY with no GPU reset.
- **Arm B**, branch `rdna2-turns` b7bbd31c6: FAIL, 3 of 28 checks. It is not
  on main. `next.txt` has every line; that branch says what failed and why.
- **Queue numbers alias** (`slot-check.txt`): at each of the 124 attaches whose
  slot check passed, selecting queue k + 4 read queue k's PQ_BASE on all 15
  slots.
