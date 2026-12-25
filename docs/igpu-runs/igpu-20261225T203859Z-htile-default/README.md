# iGPU run 2026-12-25 20:38Z: HTILE by default, views of some layers, export module

Kernel module rdna2 md5 8f1222a4f6a25f1d7c837a2aa11858e7 (read in the guest
before shutdown); export module 3dc5ecb3bcacb8fa018a551401508ba0.

- HTILE (htile-default c77e878fb, executor 9728d6ec): 72 examples with
  ATRIUM_RDNA2_HTILE=0 then the default (on), 69 of 72 exit 0 each, no
  difference in exit or verdict; 10 HTILE allocations with it on, 0 off. The
  three that don't exit 0 are the same both ways: loader_graphics_half and
  loader_graphics_primid (refused at pipeline create, known), and
  loader_layer_clear (main's driver; see below).
- Control: the build before the whole-image fill fix (d87e61bd8, 27c01cf0)
  fails htile_sample case 9 with HTILE on and off (450000 of 600000 texels
  wrong: the whole image cleared, not the half-size pass); the fixed build
  passes 9 of 9.
- Ring (main's ring fix): with the shared flush off, a wrap lands with compute
  open in both areas and the counts come out wrong (control fails, as it
  must). With it on every count and pixel is right; the example then also
  printed "case not reached", because under the fix no wrap finds compute
  open; the example now asks only that the part area wraps (the flush-off run
  is the proof).
- Views of some layers (rdna2-view-layers eec4eab76, executor 2e865445, driver
  026b6c59): loader_layer_clear fails 20 of 24 on main's driver and passes 24
  of 24 on the fix; a full sweep on the fix differs from the HTILE-off sweep
  only there and in htile_sample case 9 (that build is cut from main, without
  the fill fix).
- si_export 29 checks and its lifetime part 38 checks pass on the export
  module.
