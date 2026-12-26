# iGPU run 2026-12-26 05:17Z: rdna2 c14c7738 (map fds keep no pages, mmap only in the owning jail)

Module c14c773889d61f5c592ae2479007e193 from branch `rdna2-direct-map-jail`
at 8e2f61d92; executor 4e9edc89, driver 4c9aa301.

- si_map_speed: both directions coherent, 1000 of 1000 rounds each.
- Sweeps (next.txt): 71 of 73 exit 0 with the direct map off and on, no
  per-example difference; DIRECT PROOF ok (71 examples mapped directly, the
  executor handed out map fds, no fallback), OFF PROOF ok.
- 8 MiB map and unmap, 3 runs per arm alternated: the copy path 13.9 to 14.2
  ms (map) and 16.7 to 17.1 ms (unmap) medians; the direct map 0 us medians
  (first map at most 0.71 ms).
- si_export (si_export.txt): 32 checks and, with SI_EXPORT_LIFETIME=1, 43
  checks pass, among them: a BO fd passed into another jail maps nothing
  there (EPERM) and still maps where it was made; a map fd maps nothing once
  its BO's fd is closed (ENXIO); a map fd of jail 4242's BO maps nothing
  outside that jail (EPERM); a jail-less mint's map fd maps outside every jail.
  The si_export lines at the end of next.txt say "SKIP: no device fd": the
  script had already detached the driver by then (its own last step); it was
  attached again and si_export run by hand, si_export.txt.
