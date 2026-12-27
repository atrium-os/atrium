# next37, 2026-12-27: turns between owners, and the queue select's lock

- **Turns** (`rdna2-turns` 0e3cb0462, `next.txt`): PASS, 29 of 29 checks, 105
  client runs. The driver's log shows the order right at every one of 72 jobs,
  3 of 3 for each test, and wrong under the control (turns_test 16), 3 of 3.
- **Lock** (`rdna2-select-lock` b9e98f412, `lock/`): PASS, 5 of 5 checks. Three
  attaches with gmc=6, then 8 client runs, with `grbm_select` asserting
  `hq_mtx`.
- Times, 3 runs each, with WITNESS on: a job and its wait takes 32 to 36 us for
  one account alone with turns on (30 to 37 with turns off), and 79 to 89 us
  when two accounts alternate, a clean between every two jobs.
- Each branch had its own module. Main has both; that combination was not
  booted here.
