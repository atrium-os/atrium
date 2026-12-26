# igpu-20261226T123316Z-cube

Branch `rdna2-instance-rows` at 59e7afa78: module 3f6e8532 (inject 0),
executor 46d712c5 (with the geometry-engine switches), driver dc58ef09,
example ef447a2e, Ludus probe kit 8d3ffe95. Guest booted 12:30:49Z, down
12:33:16Z.

**Found: vertex reuse across instances.** With Ludus's crate (8 shared
corners, 36 UINT32 indices), `loader_graphics_instance_rows` loses
instances on the iGPU. VGT_REUSE_OFF fixes it, and so does
BREAK_WAVE_AT_EOI.

- The cube example with `INSTANCE_ROWS_LUDUS=1`:
  - with depth: 18, 19 and 19 of 19 passes wrong, 1 to 15 instances each,
    mostly in runs of three (243-245, 392-394, 819-821);
  - without depth: 19 of 19 wrong, 20 to 57 instances each;
  - `ATRIUM_RDNA2_GE_EOI=1`: 19 of 19 right;
  - `ATRIUM_RDNA2_REUSE_OFF=1`: 19 of 19 right;
  - the rows the GPU copied match the host's in every pass.
  The quad, triangle and 24-vertex examples share no vertex between
  instances' triangles in a way that reuse can confuse, which is why they
  passed before.
- Ludus's batch tests, 2 rounds:
  - default: fail, fail;
  - EOI: the 576 test passes, the 10,000 test fails;
  - reuse off: 2 of 2 pass, both rounds;
  - VS_W32: fail, fail.
- Ludus's probe, SIDE=100, no sun:
  - 1 to 64 rows: 9 px in every arm, even with one draw per instance
    (Ludus's own tolerance question, not this fault);
  - plain: 129 px at 1024 rows, 1302 at 10,000;
  - one draw per instance: 36 at 1024, 158 at 10,000;
  - no wall: 33 at 1024, 1274 at 10,000.
