# next76 on the iGPU, 2027-01-01 22:37 to 22:49 IST (cold boot 2 of 3, module 39ea88a8f, gfxoff=1)

No freeze, no lost job. The run ended after its first guest because of a fault in one of its own checks, so the light arm did not run.
Kit 9c9241e1c, manifest 13b290c81089935009db22185a8d56b3. Host kernel Linux 7.3.0-27-generic, boot id 22f2b7b2, powered off before it (journal: power-off target 22:09:26 IST).

- soak: 0 of 1200 first jobs lost (600 with turns off, 600 on). Wakes of this module 1329; allow_ping_fails 0, pg_found 0, gpu_resets 0, gpu_dead 0 in all 12 runs.
  The armed control (97f075343) lost 1 of 190, 4.8 ms after the allow.
- use: 3 x 150 draws of three accounts by turns, every one exact and in order; three clients sharing by turns, graphics and compute, 3 times each, level; 117 jobs, one each 500 ms.
- The failed check, "use by turns", wanted no GATE ... FAIL line from turnshare and turncomporder. Both print a second gate, NAME-wrong, that passes only in their control
  (next74's good runs have the same line), so the check could not pass. Nothing it looked at was wrong. Put right in next77; over these results the corrected check passes, the old one fails.
- Wakes on the shipping code so far: 6072 + 1329 = 7401, none lost.
- Host: healthy by the 10 s check throughout; no AER or vfio error line.
- replay-use-check.txt: both checks over this run's own files (next77-kit/replay-use.sh).
