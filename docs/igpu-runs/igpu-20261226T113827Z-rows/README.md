# igpu-20261226T113827Z-rows

Branch `rdna2-instance-rows` at f20fdfa84: module 3f6e8532 (main plus
inject 0x80), executor 0fa3437d, driver dc58ef09, example
`loader_graphics_instance_rows` 6dbef1f6. Guest booted 11:36:48Z, down
11:38:27Z.

- `loader_graphics_instance_rows` passes all 17 passes in every arm. Each
  pass draws 10,000 instances from a stride-52 instance-rate buffer, as a
  quad, one triangle and a 24-vertex mesh. The arms:
  - copy path, 3 runs;
  - direct map, 3 runs (3 map fds handed out);
  - binning off, 1 run;
  - client pages MTYPE UC (inject 0x80), 3 runs.
  So instance fetch, host writes and GL2 are not the fault.
- Ludus's batch tests (`ludus-fixture-reference` 3bde936) fail in every arm,
  including direct map really on (2 fds) and UC pages. Wrong pixels, as 576
  rows / 10,000 crates:
  - direct map: 1034 / 1640;
  - copy path: 828 / 1041;
  - UC + direct map: 592 / 1306.
  The pairs are mostly (seen 0, wanted a crate): the background where a
  crate should be. The example has no depth buffer, and Ludus's tests have
  one with HTILE (1280x720 D32), so the depth path is the next suspect.
- Two drawers: Ludus was still running when the second drawer started (1 s
  in), but the second drawer got the gfx queue and passed. Most likely
  Ludus had not made its gfx queue yet, so the case is still not exercised.
