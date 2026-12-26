# igpu-20261226T095448Z-tiledlayers

Rerun of next11 with the fix df68dca48 (executor f87886ae; module c14c7738,
driver dc58ef09 unchanged). Guest booted 09:53:21Z, down 09:54:48Z.

- `loader_layer_clear` (26 cases) and `loader_cube_capture` (18) pass again
  with `ATRIUM_RDNA2_TILED_COLOR=0` and 1, as do `loader_tiled_layers_sample`
  (110) and `loader_mip_render` (80).
- Ludus frames identical (27b6ee31) both ways.
- Sweep 78 of 80; the two failures (`half`, `primid`) predate the branch.
