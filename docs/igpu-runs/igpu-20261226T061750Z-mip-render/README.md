# Drawing into colour mips above 0, first iGPU run (2026-12-26 06:17Z)

Branch `rdna2-mip-render` at afa408074: executor md5 217128a6, driver
3811d430, rdna2 module c14c7738. `next4/next.sh` (staged by `next4-run.sh`).

- `loader_mip_render`, 3 runs: the first 24 of 32 cases right in every run
  (64x48 at one and two layers, 101x61 at one layer; mips 1 and 2; render
  pass and dynamic rendering; with and without a draw). The 25th case
  (101x61, two layers) lost the session: "native buffer read out of
  range". That was the example's fault, not the driver's: its readback
  buffer was sized to the last mip's first texel, not its end, so the copy
  of 101x61x2's last mip ran past it, and the executor refused it as it
  should. Fixed in the next commit (the buffer holds every mip).
- `loader_layer_clear`: PASS, 26 cases, 2 multi-mip depth cases refused.
- Sweep: 71 of 74 exit 0. The three that don't are `loader_mip_render`
  (above) and `loader_graphics_half` / `loader_graphics_primid`, the known
  compiler refusals; every other example as on main.
- Control, `loader_mip_render` on main's executor 4e9edc89 and driver
  4c9aa301: all 32 passes refused at record by name, and the two-mip pass
  refused with the device up.
