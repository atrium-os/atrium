# Colour and depth at different layers, iGPU run (2026-12-26 06:57Z)

Branch `rdna2-mixed-layers` at d87e74daa: executor md5 699ad008, driver
ef98b4b1, rdna2 module c14c7738. `next6/next.sh`.

- `loader_cube_capture`, 3 runs: PASS each, 18 of 18 (colour and depth at
  different layers of 4-layer images, and face 4 of a cube with a one-layer
  depth image; depth cleared and depth loaded, where only the right depth
  layer's 0.1 rejects the draw; two-layer clear-only passes with colour at
  2-3 and depth at 0-1; render pass and dynamic rendering; every layer of
  both images read back).
- `loader_mip_render`: PASS 32. `loader_layer_clear`: PASS 26.
- Sweep: 73 of 75 exit 0; the two that don't are the known compiler
  refusals (`loader_graphics_half`, `loader_graphics_primid`).
- Control, main's executor 217128a6 and driver 3811d430: every case refused
  at record by name.
- Not run: the two-layer dynamic case against 9ec97d2c6's driver (the
  layered-clear bug the review found). Its fix sends layers 1.. of depth
  and stencil at the depth view's base; the case above checks the result.
- After the run, not in it: a failed push of those layered clears now fails
  the recording (review nit); host tests only.
