# Blit between pixel sizes on gfx1036 (2026-12-25)

Module rdna2 md5 `8f1222a4f6a25f1d7c837a2aa11858e7` (read in the guest),
executor `aqueduct-gpu-host` md5 `ba78774bc3abebcf914867ae743b8e97` and ICD
md5 `832d72071f8ab22405a304558368e7ee`, both from `2a4974c75`. The ICD
cdylib is linked without `Scrt1.o` and `--dynamic-linker` (an executable's
CRT in a shared object leaves `main` undefined and the loader skips it).

- `blit.txt`: `loader_graphics_blit_convert` with `BLIT_TIME=1`, three runs
  (`exs.sh` from `igpu-20261225T103426Z`): every value right in all 6
  cases each run; a 1920x1080 RGBA32F to sRGB8 nearest blit on the CPU
  path 259 to 344 ms (9 timed runs).
- `sweep.txt`: every `loader_*` example: 66 of 69 exit 0; half, msaa and
  primid refused with an error as before.
