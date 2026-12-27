# next36, 2026-12-27: 4 queues a MEC pipe (arm A), and turns between owners (arm B)

- **Arm A**, branch `rdna2-mec-queues` e30bd1239: PASS, 8 of 8 checks.
  15 compute queues each run a job, and a 16th gets EBUSY with no GPU reset.
- **Arm B**, branch `rdna2-turns` b7bbd31c6: FAIL, 3 of 28 checks. It is not
  on main. `next.txt` has every line; that branch says what failed and why.
- **Queue numbers alias** (`slot-check.txt`): at each of the 124 attaches whose
  slot check passed, selecting queue k + 4 read queue k's PQ_BASE on all 15
  slots.

## Arm B's three failures

- **turnsib-marked** (the control: a kill also marks jobs that wait). The
  waiting job read done, 6 of 6. The driver marks a queue whose last written
  job used the killed VMID, and the test's second queue had never had a job
  written. So `turnsib` passed without being shown able to fail. The driver now
  sets a queue's VMID when it is made, and asserts it at every write.
- **turnshare, turncomporder** (whose turn is next). When the third client's 24
  jobs were done the first two had 48, 48, 33 and 36, 48, 36 together; 18 to
  30 was wanted. The jobs take under 100 us, and the count is read after the
  waiter wakes, so jobs that ran meanwhile are counted. 73 handovers a run fit
  the right order, and 33 and 36 rule out a plain round of three. But the runs
  that read 48 prove nothing either way. The test's jobs now take about 5 ms,
  it counts after each one, and it checks the driver's own log of the last 256
  jobs written (sysctl `turn_log`); turns_test 16 is the control.
