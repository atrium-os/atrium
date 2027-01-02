# next77 on the iGPU, 2027-01-02 18:14 to 19:09 IST (cold boot 3 of 3, module 39ea88a8f, gfxoff=1)

Every part passed and the host did not freeze. Kit 24e8aac47, manifest 851634465b7299835323c63c89210004. Started by the owner with start77.sh.
Host kernel Linux 7.3.0-27-generic, boot id 9a02434d, powered off before it (journal: power-off target 2027-01-01 23:15:59 IST, up again 2027-01-02 18:10:25 IST).

- soak: 0 of 1200 first jobs lost (600 with turns off, 600 on); the armed control (97f075343) lost 1 of 131.
- use: 3 x 150 draws of three accounts by turns, every one exact and in order; three clients sharing by turns, graphics and compute, 3 times each, level; 117 jobs, one each 500 ms.
- light: PASSES. An app that draws each 500 ms uses less with GFXOFF on, not more: on less off is a median -1.46 W (-1.79 to -1.13) over 5 of 5 rounds, by package less cores,
  and -1.46 W (-1.80 to -1.12) by the whole package. A/A +0.24, -0.16, +0.01 W (whole package +0.25, -0.16, +0.01). GFX was off for 120 of 150 s in each arm with it on,
  292 wakes for 291 jobs.
- Wakes of this module: 1329 in the soak's guest, 1460 in light's. allow_ping_fails 0, pg_found 0, gpu_resets 0, gpu_dead 0, gfx_refused 0 in all 28 runs.
  One ping of ws1 took 974 us (the others at most 65); the limit is 100 ms.
- Wakes on the shipping code in all: 4363 (next74) + 1709 (next75) + 1329 (next76) + 2789 here = 10190, none lost: under 0.03 % at 95 % confidence.
- Host: healthy by the 10 s check throughout; no AER or vfio error line.
