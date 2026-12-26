# Tiled colour images with mips, iGPU run (2026-12-26 07:26Z)

Branch `rdna2-tiled-mips` at b50682d20: executor md5 61f25304, driver
3a058f16, rdna2 module c14c7738. `next7/next.sh`.

- `loader_mip_render`, 3 runs: PASS 56 each. 16 cases draw into tiled
  300x200 and 256x256 RGBA8 images (SW_64KB_R_X, 4 mips) at mip 1 and at
  mip 3, which is in the mip tail; 8 of them draw with mip 0's viewport and
  scissor, and every other mip must stay untouched. Every texel starts
  with its own value.
- The executor log shows the images were tiled: 72 made, 256x256 as a
  393216-byte chain and 300x200 as a 655360-byte chain (addrlib's sizes).
- `loader_graphics_mipmap`, `loader_graphics_tiled_colour`,
  `loader_cube_capture` (18) and `loader_layer_clear` (26): PASS.
- Sweep: 73 of 75 exit 0; the two that don't are the known compiler
  refusals (`loader_graphics_half`, `loader_graphics_primid`).
- Control, main's executor 699ad008 and driver ef98b4b1: its mipped images
  stay linear (0 tiled), and the 8 wide draws are WRONG: they write green
  into mips 0, 1 and 2 outside the level drawn into. So main had that bug
  for linear mips too; the screen scissor clamp fixes both layouts.
