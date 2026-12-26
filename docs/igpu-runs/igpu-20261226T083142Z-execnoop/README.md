# igpu-20261226T083142Z-execnoop

Branch `rdna2-binning` at 7bee6ddd5: the check of `EXEC_ON_HIER_FAIL` and
`EXEC_ON_NOOP` for memory-writing pixel shaders. Module c14c7738, executor
682c171d, driver 3a058f16. Guest up 08:30:18Z to 08:31:42Z. No timings.

- `loader_graphics_fs_writes_memory` with `FS_WRITES_MEMORY_DEPTH=d32`: the
  depth image got HTILE (`htile: depth image 16x16 D32Sfloat, 8192 bytes`)
  and its clear to 0.0 was a fast clear. Late-Z counter 256 of 256,
  early-tests counter 0, no pixel drawn: the per-pixel early test still
  kills what the HiZ test fails, so `EXEC_ON_HIER_FAIL` stays set.
- `loader_graphics_pass_barrier`: 3 of 3 passes exact with binning off and
  on (it failed in igpu-20261226T080756Z-binning before the fix).
- Sweep with binning on: 76 of 78 exit 0; `half` and `primid` are the known
  failures.
