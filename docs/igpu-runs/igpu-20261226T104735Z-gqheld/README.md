# igpu-20261226T104735Z-gqheld

Branch `rdna2-gq-held` at 87de4e924: module 57070402, si-client-test
d034989b, executor 0fa3437d, driver dc58ef09. Guest 10:45:37Z to 10:47:35Z.

- si-client-test 39 of 39, all seven checks of 24 included:
  - a second gfx owner gets EUSERS after 3.0 s, and gets the queue once the
    first closes it;
  - after a kill -9 with the job done, the next client gets it in 0.0 s;
  - after a kill -9 mid-job (WAIT_REG_MEM), the next client gets it in
    0.0 s with no EUSERS. But that queue "would not stop", and the driver
    reset GFX (291 ms) under the other open queues.
- The two-drawer check did not run: Ludus's 900 frames ended before the
  second drawer started 6 s in. Ludus md5 27b6ee31.
- Ludus's batch tests (`ludus-fixture-reference` 3bde936, md5 3ee4be24) fail
  in all four arms. The pixel counts vary from run to run.
  - Wrong pixels, as 576 rows / 10,000 crates: default 102 / 1664, binning
    off 481 / 1035, tiled colour off 314 / 1213, client direct map 0
    660 / 1398.
  - Direct map was off in every arm. The executor offered no map fd, since
    it needs `ATRIUM_VK_DIRECT_MAP=1` too.
- Sweep 78 of 80; `half` and `primid` are known.
