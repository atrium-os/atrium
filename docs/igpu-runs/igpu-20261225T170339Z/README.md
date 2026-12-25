# The blit on the GPU against the CPU path, gfx1036 (2026-12-25)

Module rdna2 md5 `8f1222a4f6a25f1d7c837a2aa11858e7`, executor md5
`7b0d166ff21f7dbc9210438aec354fcf` (the GPU blit branch), ICD md5
`bbfa1bf074361c3e9a97b44acfa99634`.

- `blit2.txt`: `loader_graphics_blit_convert` with `BLIT_TIME=1`, three runs
  with the GPU path and three with `ATRIUM_GPU_BLIT=0`. Every case right on
  both, and the FNV hash of each case's readback equal across all six runs
  (tiled 200x200 RGBA8 to 100x100 RGBA16F included). The broker logged
  "GPU blit kernel compiled" once in each GPU run and not in the CPU runs.
  1920x1080 RGBA32F to sRGB8 nearest, submit to idle: GPU 1997 to 2037 us,
  CPU 211.6 to 216.7 ms.
- `sweep2.txt`: every `loader_*` example on the GPU path: 66 of 69 exit 0;
  half, msaa and primid refused as before.
