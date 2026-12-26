# next24: the cleaner's pages mapped and flushed at attach (igpu-20261226T182818Z)

Verdict PASS: 20 of 20 gate checks ran, 0 failed. Ryzen 7950X iGPU
(gfx1036) passed to a FreeBSD guest; ATRIUM kernel with WITNESS and
INVARIANTS.

Modules: rdna2-ring-blame 9598933c2 (33c0beb6) for A0 to D, then the
split module for main, rdna2-clean-flush ea379514f (3aef5a2a), for S.

| Stage | What | Result |
|---|---|---|
| A0 | fresh attach, one ordinary handover, x50 | 50/50 |
| A | inject 0x200 (a refused queue, then a handover), x50 | 50/50 (next23: 11/50) |
| L | negative control, inject 0x4200 (pages mapped at the first clean, no flush), x20 | 6/20 failed, as required; each fails closed, not charged to the new owner |
| M | si-leftover cases 2-7, cleaner on | pass; gpr64-shared case 3 inconclusive (its known test bug) |
| D | blame (excl 0, gfx_share 1, inject 0x2008) | exit 0, one charged reset, sharing on |
| S | split module: A x20, L x5, M | 20/20; 2/5 failed (control); M pass |

The dummy page was never found written ("dummy page held": 0 lines over
the whole run). WITNESS: no reversal, assert or panic.

This fixes next23's failure. Its likely cause, not yet proven, is that the
cleaner's GART entries were mapped without a flush (see
igpu-20261226T175606Z-cleanflake). The fix (map and flush at attach)
removes the failure, and the control (map at the first clean, no flush)
brings it back. The dummy page held nothing after any L failure, though,
so the cleaner's waves did not write their counters there by the stale
entries as that cause predicted; that is still open.

Files: next.txt (the gate log), leftover-main.txt, leftover-split.txt,
excl-blame.txt, dmesg-all.txt.gz (every dmesg -c of the run).
