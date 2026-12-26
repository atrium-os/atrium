# igpu-20261226T085310Z-wave64

Branch `rdna2-wave64` at 4f1d7680c, module c14c7738, executor 9be4919f,
driver 3a058f16. Guest up 08:51:18Z to 08:53:11Z. `ATRIUM_RDNA2_PS_WAVE64`
0 and 1 alternated, 3 rounds; median (range):

| | wave32 | wave64 |
|---|---|---|
| W3 512² 1024 tris, gpu µs | 2034.4 (2034.1–2034.4) | 2022.4 (2021.9–2022.5) |
| W3 2048² 256 tris, gpu µs | 8763.0 (8762.5–8764.5) | 8750.2 (8749.2–8761.5) |
| Ludus shadow pass, gpu µs (6) | 1079 (1056–1131) | 1123 (1078–1187) |
| Ludus scene pass, gpu µs (6) | 1369 (1327–1404) | 1409 (1368–1531) |
| Ludus frame md5 | 27b6ee31 ×3 | 27b6ee31 ×3 |
| wave64 shaders logged (8 a worker) | 0 | 24 |

`loader_graphics_mixed_waves` exact in both arms; with wave64 the executor
logged a pass of 1 wave32 and 1 wave64 draw. Sweep with wave64: 77 of 79
(`half`, `primid` known). Wave64 stays off by default on gfx1036
(`ATRIUM_RDNA2_PS_WAVE64=1` turns it on) until more Ludus runs settle it.
