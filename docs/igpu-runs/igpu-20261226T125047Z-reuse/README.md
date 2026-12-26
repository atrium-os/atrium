# igpu-20261226T125047Z-reuse

Branch `rdna2-instance-rows` at fa701e8ad: vertex reuse off by default.
Module 3f6e8532 (inject 0), executor c47d1381, driver dc58ef09, example
769cd807, Ludus probe kit 2 e005b13e. Guest booted at 12:48:09Z, run
12:49:04Z to 12:50:47Z, down at 12:50:48Z.

**The workaround is clean. The fault needs instancing or a sequence of
draws, so it is not count handling.**

- **Ludus's probe kit 2** (K = pixels wrong off outlines):
  - reuse off (default), plain, one draw per instance and no wall: K = 0
    up to 1024 rows, 1 at 4096, 2 at 10,000. Plain and one draw per
    instance now give the same counts (21, 45, 102 px in all);
  - reuse on, plain: K = 2 to 233, FAIL;
  - reuse on, one draw per instance: K = 4 to 66. One draw per instance
    still goes wrong, so reuse also misleads from one draw to the next.
- **The instance rows example:**
  - default: with depth ×3, flat, and quad mode, all PASS;
  - the 33x33 grid (one instance, 1,089 shared corners, 2,048 triangles)
    is right in all 20 runs, reuse on and off;
  - reuse on: ×2 FAIL, with VGT_VERTEX_REUSE_BLOCK_CNTL 0 FAIL, 30 FAIL,
    unwritten (clear state) FAIL;
  - reuse on with PRIMGEN_PASSTHRU_NO_MSG and no GS_ALLOC_REQ: ×3 FAIL;
  - the break control flags 4321 in every pass;
  - the rows the GPU copied match the host's in every pass.
- **Cost** (render-pass GPU time, 10 passes each, alternated over 3
  rounds):
  - the grid, which reuse can help: reuse off 325.2 to 325.4 µs, on 321.9
    to 324.0 µs (medians). Off costs about 1%;
  - 10,000 cubes: off 450.6 to 454.0 µs, on 1018 to 1081 µs (ranges 645
    to 1269). The wrong vertices stretch crates across the target, so
    reuse on draws more pixels, and this is no measure of reuse's own
    cost.
- **Ludus's batch tests:** default 2 of 2 pass, twice. Reuse on: both
  fail (937 and 1100 px).
