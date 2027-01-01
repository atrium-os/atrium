# next75 on the iGPU, 2027-01-01 20:58 to 22:06 IST (cold boot 1 of 3, module 39ea88a8f, gfxoff=1)

Every part passed and the host did not freeze. Kit e0175847c, manifest 8c3cb0788fb6afa37a2873d8905a77c0. Started by the owner with start75.sh.
The host kernel was Linux 7.3.0-27-generic; next74 ran on 7.3.0-23, so its watts are not to be compared with these. The host had been powered off
for 10 h 32 min before this boot (boot id d67849a7), and no iGPU guest had run in it.

- power: SAVES. Idle, off less on: median +1.49 W (+1.43 to +1.88) over 7 of 7 rounds; A/A +0.08, +0.19, -0.31 W. Every window usable.
- soak: 0 of 1700 first jobs lost (850 with turns off, 850 with turns on). Wakes of this module 1702; allow_ping_fails 0, pg_found 0, gpu_resets 0.
  The armed control (97f075343) lost 1 of 133, 7.5 ms after the allow, with its one planned reset.
- lost: 3 of 3. A ping lost after a wake, the part that next74 could not test.
- Wakes on the shipping code so far: 4363 in next74, 1702 in this soak and 7 in the power arms: 6072, none lost.
- Host kernel log: each guest's own vfio resets, nothing from AER.
- Two starts before this one (20:33Z on 31 December and 13:11Z on 1 January) tested nothing: the desktop app stayed open and the kit refused.
  So the wait for the apps is tested both ways. The stop on a real host error still is not.
- After guest 3 the host is owed a full power-off.
- kernel.log: the Wi-Fi lines (hardware addresses) are left out.
