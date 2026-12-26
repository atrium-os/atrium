# iGPU run 2026-12-26 04:47Z: direct host mapping, off against on

The guest booted at 04:46Z with kernel module 0b26821e. It ran executor
01ae1bea and driver 64fcc2d0, both built from branch `rdna2-direct-map` at
b6f43b409. The script is `igpu-tools/next3/next.sh`; the full log is next.txt.

## Sweeps (dm0.txt is off, dm1.txt is on)

- 71 of 73 examples exit 0 both ways, and the per-example diff shows no
  difference. `half` and `primid` are the known compile refusals.
- **Proof the on sweep took the direct path:** 71 example outputs carry the
  driver's "direct map on" line. The executor's log has "a map fd went to a
  client" lines (once per worker; sizes 4 KiB to 1 MiB). No fallback line
  appears anywhere.
- **Proof the off sweep did not:** neither line appears.

## 8 MiB through a HOST_COHERENT mapping (loader_map_readback_prof)

Off and on were alternated, 3 runs each, 5 rounds per run. Every word was
checked both ways in every round. The log labels every run "run 1": the
script's `start` reuses the loop variable. There were three runs of each
arm.

| | map (the pull) | unmap (the push) |
|---|---|---|
| off: the copy path | median 14.0 to 14.9 ms; 12.5 to 33.2 ms | median 16.4 to 16.8 ms; 15.2 to 22.2 ms |
| on: the direct map | median 0 ms (under 1 us); 0 to 0.65 ms, the first map, which fetches the fd and mmaps | 0 ms |

With the direct map, a frame's readback of 8 MiB costs the CPU's own read
of the pages, 0.37 ms in si_map_speed (run 04:29Z), and nothing else.
