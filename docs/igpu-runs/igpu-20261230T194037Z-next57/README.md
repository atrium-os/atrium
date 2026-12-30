# next57, 2026-12-30 19:40Z: the new queue setup with GFXOFF on; no freeze in 750 wakes

GFXOFF and RLC power gating on. hq_try 512: a filled MQD, SET_RESOURCES, the KIQ maps and unmaps the queue, no compute queue on the KIQ's pipe.
- First job of a new queue after a GFXOFF wake, trail=3, arms in turn: old setup (ctl3) lost 14 of 14, new setup (map3) 0 of 14.
- Soak at normal speed (trail=1, as in both freezes), 512 with wake_ping=100: 750 wakes in 75 attaches, 750 pings answered (slowest 1003 us), 0 of 750 jobs lost, no odd run.
- No queue stopped by registers after an unmap, no HQD register different from its MQD, no unanswered SMU message.
- A ping lost on purpose was caught.

What it does not show: which of the two (the ping, the queue setup) keeps the freeze away; the soak had no control arm; what froze the host was never seen.
0 in 750 bounds the rate below about 0.4 % (95 %); the old setup froze twice in about 32 wakes at normal speed.
