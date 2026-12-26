# igpu-20261226T093303Z-tiledlayers

Branch `rdna2-tiled-layers` at 839a50cd7, module c14c7738, executor
90872cfd, driver dc58ef09. Guest up 09:31:36Z to 09:33:04Z.

- `loader_tiled_layers_sample` (110 samplings: 2D, 2D-array and cube views
  from layers 0 and 1, after an upload, subresource clears and draws) and
  `loader_mip_render` (80 cases, with tiled 3-layer images) pass with
  `ATRIUM_RDNA2_TILED_COLOR=0` and with tiling on, where the executor logged
  the 128x128 7-layer and 300x200 3-layer images tiled `SW_64KB_R_X`.
- Ludus frames identical (27b6ee31) both ways.
- Sweep 76 of 80. `half` and `primid` are known; `loader_layer_clear` and
  `loader_cube_capture` failed in both arms: the commit sent every layered
  `tiled_64kb` image through the named-layer path, depth arrays
  (`SW_64KB_Z_X`) too, whose descriptors refuse layers. Fixed after the run
  (named layers only for gfx1036 `SW_64KB_R_X` colour), to be rerun.
