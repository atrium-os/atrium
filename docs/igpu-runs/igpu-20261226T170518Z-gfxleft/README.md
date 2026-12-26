# next22: the drawing leak controls, and blame on the shared graphics ring (2026-12-26 17:02Z)

Kit `igpu-tools/next22`, WITNESS+INVARIANTS ATRIUM kernel. Stages 0-6 ran main's module
(b869741ee, md5 5ca05bae); stage 7 ran rdna2-ring-blame 24cacb48d (ffc84338). si-leftover a956d0df.

**Verdict: FAIL** (next.sh rc 1; 15 of 15 checks ran, 2 failed). See VERDICT and next.txt.

## The leak controls (stage 0b cleaner on, stage 2 cleaner off)

- **lds case 5 is now proven fixed.** Both new controls show the marker within one VM:
  a PS reading 32 parameters, 1278 of 32768 words (slots 0xffffffff); a PS writing 32 KiB of
  LDS, 16384 of 32768. Across owners with the cleaner on: 0 of 327680 for both. With it off:
  11678 and 163840 of 327680 leak.
- **Case 7 (the parameter cache): no leak this way.** The positive control (reader behind a
  VS exporting the marker) reads it: 131072 of 159744 words. A second draw reading 32
  parameters after a first finished sees 0 of 159744 within one VM, and 0 across owners with
  the cleaner on or off. The hardware keeps no stale parameters readable by a later draw.
- gpr cases 5 and 6 are as in next20: 0 with the cleaner, 1296416 and 2599666 words without.
- Every compute case 2-4 leaks with the cleaner off and none does with it on. gpr64-shared case
  3 is INCONCLUSIVE again (the known test bug, the only one).

## Failures

1. **Stage 3 (inject 0x200, a queue refused after its hold).** The next queue's handover clean did
   not land on its kernel compute queue: "waves in: 0 of 16, then 0 of 64". The cleaner fault path
   then worked (not charged, GPU reset, recovery in 296 ms), but the next queue got EIO. It passed in
   next20. Across this run 440 cleans landed (the slowest 10 ms), so this one is intermittent.
   The cause is unknown. 4af1c2605 prints the cleaner queue's HQD state when this happens.
2. **Stage 7 blame: right culprit, too many resets.** si_leftover blame PASS: the stuck ring was
   reset, A's next queue EBUSY (banned), B's made. But 3 charged resets, all to A (ban tag -1),
   not 1. After the first reset, closing A and B waited on fences the reset had dropped (they never
   land), killed the VMID, the ring would not reset (inject 0x8 leaves waves), and a GPU reset
   followed each time. The oldest-not-landed lookup still found A's dropped entry. Fixed in
   4af1c2605: dropped work counts as finished, and the lookup skips the dropped range. The test
   now checks that the closes reset nothing more.

Witness: no lock order reversal, assert or panic. iGPU back on vfio-pci at 17:05:26Z.
