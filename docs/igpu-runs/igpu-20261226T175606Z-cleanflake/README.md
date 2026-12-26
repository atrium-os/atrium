# next23: the handover clean that does not land, and the shared-ring blame fix (2026-12-26 17:49Z)

Kit `igpu-tools/next23`, WITNESS+INVARIANTS ATRIUM kernel. Module rdna2-ring-blame 4af1c2605
(187011ed) for A0, A, B, C and D; main b869741ee (5ca05bae) for M. si-leftover d8039bdf.

**Verdict: FAIL** (next.sh rc 1; 16 of 16 checks ran, 1 failed: A).

| Stage | Result |
|---|---|
| A0: fresh attach, one ordinary handover, x50 | 50 of 50 (each the first clean since the attach) |
| A: fresh attach, inject 0x200 (a queue refused after its hold), then the handover, x50 | **11 of 50**: 39 cleans did not land |
| B: a real refusal (EINVAL, gfx off), then a handover, x20 | PASS: 20 EINVAL, 20 made, cleans +20, no reset |
| C: the first handover after a GPU reset, x20 | 20 of 20 |
| M: main's module, si-leftover cases 2-7, cleaner on | PASS (gpr64-shared case 3 the only inconclusive) |
| D: blame on the shared ring | PASS: A banned, B made, **1** charged reset, closing A and B reset nothing more |
| WITNESS over the whole run (every stage's dmesg kept in dmesg-all.txt.gz) | no reversal, sleeping-with, assert or panic |

## The failing clean

Every failed round looks the same: the cleaner's queue (pipe 2 queue 0) is ACTIVE, PQ_RPTR 0x30
of WPTR 0x62 (stopped inside the first dispatch), IB_RPTR 0, HQ_STATUS0 0x8000, ERROR 0,
DEQUEUE_STATUS 0; "waves in: 0 of 16, then 0 of 64"; no VM fault logged. The fault path holds each
time (not charged, a GPU reset, recovery in 297 ms).

A0 never fails and A fails 78% of the time, so the first clean after an attach is not the cause:
the refused queue before it makes it likely. Cause, from the code (not yet proven on the GPU):
`clean_code` wrote the cleaner's three GART entries through the BAR and **did not flush the GART**
(HDP, then both hubs) after. rdna2_gart_map's contract is that the caller flushes, and every other
caller does; the flush in the cleaner queue's own hq_create runs before clean_code. Until a flush,
the cleaner's fetches and counter writes can go by the unmapped entries to the zeroed dummy page,
so its waves never count each other and spin to the timeout, with no fault logged. (A first reading
blamed an earlier attach's freed pages: wrong, the attach zeroes the whole table and flushes.) Why
the refused queue makes it likely does not show in the code. Fix: e32437d11 and 66c786903 map and
flush the pages at attach, before the client node exists, and free them only after pointing them at
the dummy page and flushing; inject 0x4000 keeps the old unflushed mapping as the negative control.
The next boot's A x50 (39 of 50 failed here) and that control test it.

Not client-triggered as far as the code shows: the only refusal a client can reach (B) went
through 20 times with no failed clean.
