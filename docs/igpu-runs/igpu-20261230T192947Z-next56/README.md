# next56, 2026-12-30 19:29Z: the new queue setup keeps the first job; no freeze

RLC power gating on, GFXOFF never allowed (hq_try 32). No odd run in 38 attaches.
- First job of a new queue after idle, trail=3, arms in turn: old setup (pgon3) lost 14 of 14, new setup (pgmap3, hq_try 512) lost 0 of 14.
- Existing queue at normal speed, gaps of 1, 5, 20 and 300 ms: 0 of 240 lost with either setup, so this arm does not tell them apart.
- New setup: 15 maps and 15 unmaps an attach, slowest 7.3 ms and 1.7 ms; no HQD register differed from its MQD.

hq_try 512 is: a filled MQD, SET_RESOURCES, the KIQ maps and unmaps the queue, and no compute queue on the KIQ's pipe. Which of these saves the job was not separated.
Not shown: anything with GFXOFF on, and nothing about the host freezes, which only came with it on.
