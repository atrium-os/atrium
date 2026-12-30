# next51, 2026-12-30 18:31Z: ended cleanly, no freeze

First job after idle, trail=3, 21 attaches per arm (guests 2 to 4):

| arm | GFXOFF | RLC power gating | wake_ping | lost |
|---|---|---|---|---|
| ctl3 | allowed | on | off | 17 of 21 |
| ping3 | allowed | on | 100 ms | 20 of 21 |
| nopg3 | allowed | off | off | 1 of 21 |
| pgon3 | never allowed | on | off | 21 of 21 |

RLC power gating alone is enough to lose the job. The ping landed after every wake (0.6 to 0.7 ms) and did not cure it, so the gate skipped the soak.
Whether power gating also causes the host freeze is not known. nopg3 does not show that GFX really powered down.
No SMU message went unanswered: the fix for next50's stop held over 84 attaches. Next kit: next52 (hq_try 256).
