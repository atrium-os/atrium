# igpu-20261227T041943Z-copybound: the copy1 rerun (kit d073b4fec)

One boot, 04:17:47Z to 04:19:50Z on 27 Dec, the iGPU (gfx1036) passed through
on girivs-ubuntu. Kit `atrium-gpu-amd/tests/kits/copy1` at d073b4fec (next.sh
md5 10477196a5ae714a56211687325c8a62). Modules: C = rdna2-copy-bound,
R = rdna2-dead-range, M = main's driver (the rdna2-dummy-main merge).

Verdict: FAIL, 23 of 25 checks passed; all 25 ran.

## What the rerun settles

- **The private counters are root-only.** copy_charges, copy_charge_uid,
  copy_uncharged (C) and ih_faults, dummy_dirty (M, on main): root read a
  number; `su -m nobody` and a jailed root read nothing, while their
  `kern.ostype` controls read `FreeBSD` (rootonly.txt). The two failures of
  the first run (igpu-20261226T213503Z) were the kit judging sysctl's exit
  status, which is 0 on EPERM; graded on output they pass.
- **Copy queues (C), stages 1 to 5:** every arm passed again, 9e at
  31 to 32 GB/s, 9d/9e/9g charge A only, 9f no charge, the unchecked
  negative control faults.
- **Main's driver (M), stage 7:** the plant control, case 8 (no dummy-page
  write), the aperture (6 targets, both controls, the code-BO clear lands).
- Witness: no reversal, assert or panic across every attach.

## The two failures: the driver, not the kit

Stage 6 ran the hq self-test in all three loads of R (its result line is in
each log), but the three logs are byte-identical: in every arm, inject 0,
0x100000 and 0x200000 alike, the reset recorded **0 dead ranges**
(`... (0 range(s))`), so B's hung work reads DONE and the self-test fails.
The 0x200000 check passed only because "no range" is its expected result.

rdna2_hq_reset adds a range only when `q->seq - fence > 0`, with the fence
read from writeback **after** `sq_kill_vmid`. The likely reading (not yet
shown) is that killing the faulting waves lets the CP reach the EOP and
write the fence, so by the time the reset reads it the hung work looks
landed. The fix to try: take the fence before the waves are killed, and
treat everything after it as dropped.
