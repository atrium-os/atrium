# Drawing into colour mips above 0, rerun (2026-12-26 06:43Z)

Branch `rdna2-mip-render` at a9ec99555 (the example's readback buffer sized
for every mip): executor md5 217128a6, driver 3811d430 (unchanged from
`igpu-20261226T061750Z-mip-render`, whose sweep of 74 examples stands),
rdna2 module c14c7738. `next5/next.sh`.

- `loader_mip_render`, 3 runs: PASS each, all 32 passes exact (64x48 and
  101x61 four-mip RGBA8 images of one and two layers; mips 1 and 2; render
  pass and dynamic rendering; with and without a draw; every texel of every
  subresource read back), and a pass through two mips refused at record by
  name with the device up.
- `loader_layer_clear`: PASS, 26 cases, 2 multi-mip depth cases refused.
- Control, main's executor 4e9edc89 and driver 4c9aa301: all 32 passes
  refused at record by name (32 of 33 "wrong"), the two-mip pass refused
  with the device up.
