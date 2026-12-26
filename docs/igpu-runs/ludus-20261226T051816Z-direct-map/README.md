# Ludus 1080p, direct host mapping off and on (2026-12-26 05:18Z)

Branch `rdna2-direct-map-jail` at 8e2f61d92 (scratch worktree), rdna2 module
md5 `c14c773889d61f5c592ae2479007e193`, jailed gate (`ludus-jail-gate.sh`),
`LUDUS_BIG_PLAY=1920x1080`, `LUDUS_READBACK_COMPARE=2`. Arms alternated:
`LUDUS_DIRECT_MAP=0` (dm0) and `=1` (dm1, the bundle file `direct-map` in the
worker and executor bundles), three runs each. Only doc commits ran on the
host during the series. Every run: `ludus-jails: 52 ok, 0 failed`.

The dm1 runs show the ICD's "direct map on" line and the executor's
"direct-map: a map fd went to a client" lines; the dm0 runs show neither.

Big-play worker, microseconds, median (p10-p90):

| run | read (frame readback) | scene | shadow | hand-over write |
|---|---|---|---|---|
| dm0-1 | 28055 (27149-29276) | 4539 | 1711 | 5092 (p90 10324) |
| dm0-2 | 27466 (26780-28666) | 4301 | 1683 | 5091 (p90 10085) |
| dm0-3 | 27477 (26659-28838) | 4288 | 1682 | 5043 (p90 10113) |
| dm1-1 | 908 (878-998) | 4314 | 1639 | 5140 (p90 6249) |
| dm1-2 | 905 (873-1000) | 4255 | 1618 | 5081 (p90 6085) |
| dm1-3 | 908 (878-991) | 4269 | 1638 | 5068 (p90 6057) |

The readback falls from 27.5 ms to 0.9 ms (medians of the three medians),
about 30 times; the spreads do not overlap. Scene and shadow passes are
within 2% (the shadow about 3% faster on). The hand-over's p90 write falls
from about 10 ms to 6 ms. The frame count (about 500) is the same in both
arms because the play is paced; the frames' own time is what changed.
