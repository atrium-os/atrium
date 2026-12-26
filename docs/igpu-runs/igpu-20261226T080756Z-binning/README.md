# igpu-20261226T080756Z-binning

Branch `rdna2-binning` at 93475da0a (plus `loader_graphics_set_binding`),
module c14c7738, executor 4e4bf4a7, driver 3a058f16. Guest up 08:06:03Z
to 08:07:56Z. `next.txt` is the guest script's output (`next8/next.sh`),
`sweep.txt` the sweep with binning on.

Binning off (`ATRIUM_RDNA2_BINNING=0`) and on, alternated, 3 rounds;
median (range):

| | off | on |
|---|---|---|
| W3 512² 1024 tris, gpu µs | 2309 (2298–2314) | 2035 (2035–2035) |
| W3 2048² 256 tris, gpu µs | 10536 (9708–10721) | 8784 (8766–8784) |
| Ludus yard shadow pass, gpu µs (6) | 1508 (1497–1564) | 1090 (1067–1117) |
| Ludus yard scene pass, gpu µs (6) | 1458 (1385–1536) | 1434 (1379–1466) |
| Ludus frame md5 | 27b6ee31 ×3 | 27b6ee31 ×3 |

radv's W3 at 512² is 1979 µs, so binning takes us from 13% behind to 3%.

Sweep: 75 of 78 exit 0. `half` and `primid` are the known failures.
`loader_graphics_pass_barrier` fails with binning off and on alike: every
pixel reads 0, so draw 1 (fragment stores, no colour written) never ran.
gfx1036's `DB_SHADER_CONTROL` lacked radv's `EXEC_ON_HIER_FAIL` and
`EXEC_ON_NOOP` for a memory-writing pixel shader; fixed after this run, to
be checked by the next one. `frag_discard`, `set_binding`, `htile_sample`,
`depth_order`, `fs_writes_memory` and `discard` pass; `msaa` skips (no 4x).
