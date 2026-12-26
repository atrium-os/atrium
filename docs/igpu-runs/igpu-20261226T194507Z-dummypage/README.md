# next25: the dummy page and the aperture probe (2026-12-26, 19:43 to 19:45Z)

The iGPU (gfx1036), passed through to a FreeBSD guest; the ATRIUM kernel with
WITNESS and INVARIANTS. Modules from branch `rdna2-dummy-page`: P at
40a2a8108 (md5 28476212, stages 1 to 6) and E at f2a8768be (md5 fcb79701,
stages 7 to 11); si-leftover f1c20c44, next.sh 70eaab21.

**Verdict: FAIL, 8 of 18 gate checks. 4 of the 8 are passes the gate missed,
and 4 are real failures of the test, not of the driver.** Nothing in the run
says a client reached memory it should not. The questions the run was for
are **not settled; the evidence is against both channels.**

## The gate's own fault

next.sh looks for `^PASS: aperture:` and `^PASS: dummy`, but si-leftover
prints the kind first (`PASS: lds-cu aperture: …`). These four checks were
passes: 2 "B reads none of A's words", 4 "no target outside the control reads
a canary or a non-zero word" (5 of 5 PASS lines), 8 "a load past the context
end faults", 9 "B reads none of A's words".

## The real failures

1. **The aperture control (stages 4 and 8).** The control load at the
   client's own code BO (VA 0x100000000, bound read-only and executable)
   returned EIO with no fault counted, in both modules. Cause not found. Until
   the control reads its own memory, the probe has not shown it can read
   anything.
2. **Case 8's control (stage 2) and its expected leak (stage 3).** A's store to
   an unmapped VA faulted and A's queue was lost (EIO); B's load at an unmapped
   VA likewise. The fault-default page was written 0 times, with the cleaner
   on and under inject 0x100, so the leak the control expected never appeared.

## What the evidence says

- **Aperture:** each of the six targets (two canaries, the GART table, both
  ends of the system aperture, and 68 GiB under module E) read 0 of 1024
  words non-zero with no canary, and each faulted once, at the target's own
  page (dmesg: UTCL2 entries at 0xf405100000, 0xf405101000, 0xf405000000,
  0xf400000000, 0xf47ffff000, 0x1100000000). This speaks for refusal by
  translation, but it is not settled while the control fails.
- **Dummy page:** compute stores (stages 2, 3, 9) and an SDMA fill (8b) to
  unmapped VAs all faulted and wrote nothing there, and next24's handovers
  found nothing either. The finding covers only the two writers tried, a
  compute store and an SDMA fill: for them, faulting writes looked dropped.
  It says nothing of draw (CB/DB) or CP writes, which are untried, and the
  check of the page itself had no positive control in this run (next26
  plants a word to give it one). Rating: LOW, unproven.

## What passed

One handover x5; the CP and queue self-tests (E); M (P), exit 0 or 2 as
allowed; ctxend (0 bad VMIDs before and after a reset, gpu_resets 0 to 1);
8b ran; the 0x8000 case returned within its bound; WITNESS: no reversal,
assert or panic. Every module unload ended in a clean mode-2 reset.

## Next

The gate's patterns accept the kind prefix, checked against this run's saved
outputs before another boot. The aperture control moves to a data BO. Case 8
grows 8c (a draw's colour target at an unmapped VA) and 8d (a CP WRITE_DATA
to an unmapped VA). Each writer gets a positive control, the same write at a
mapped address, and an inject plants a known word on the dummy page to show
that the handover's check (`dummy_dirty`) reports and zeroes it.
