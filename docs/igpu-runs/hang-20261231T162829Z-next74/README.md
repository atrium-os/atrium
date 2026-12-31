# next74 on the iGPU, 2026-12-31 21:58 to 23:56 IST (box job 673, module 2ecbfa010, gfxoff=1)

No freeze; the host was healthy after guests 0 to 5. The host is owed a full power-off after guest 6.

- quick 5/5, wake 6/6, silent 4/4, full 56/56, follow 15/15.
- wake: 0 of 1700 first jobs lost on this module, 1 of 257 in the armed control. Wakes of this module: 3268 in wake, 883 in full, 212 in follow.
- power: its 3 checks pass, the verdict is NO RESULT (6 of 7 rounds, 2 of 3 A/A pairs usable). Off less on: median +1.62 W (+1.44 to +2.56);
  A/A -0.11 and -0.16 W. Round 7 (arm b7) was dropped for a grep at 1.0 core, round 0 (arm x0) for the desktop app at 0.27 and 0.29 core (limit 0.25).
- lost: FAIL 2/2, a fault of the test. Inject 0x80000000 drops every KIQ ping, so also the one before an allow. GFX was never allowed off, no wake
  happened, and the driver did what it does for a KIQ silent before an allow: 3 resets, then the device given up. A ping lost after a wake was not tested.
