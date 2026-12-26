# next20: the cleaner on its own compute queue, leak cases that draw (2026-12-26, 16:24Z)

Kernel ATRIUM (INVARIANTS+WITNESS) f9fd2972; module a83921b3
(`rdna2-shared-gq` 6c2647dfe); si-leftover f0653a73. There was no panic
and no WITNESS line.

- **Cleaner on (the MEC queue), cases 2-7: no leak anywhere.**
  - This includes case 4, compute on the graphics queue, which failed
    with EIO before.
  - 418 cleans, the slowest 9 ms.
  - Ludus batch passes (2 of 2). Rows (depth) passes.
  - The one INCONCLUSIVE is gpr64-shared case 3: the concurrent writer
    child exits 1 every run, with the cleaner on or off. That's a test
    bug, still open.
- **Cleaner off (inject 0x100):**
  - cases 2-4 leak in every kind;
  - gpr case 5 (a draw, then compute) leaks 1294348 of 1797120 words;
  - gpr case 6 (compute, then a draw) leaks 2599473 of 3169920.
  - So the compute cleaner does clear what graphics shaders leave in the
    VGPRs, and what a graphics shader would read.
- **Not shown yet:**
  - lds-cu case 5: the draw leaves no marker in LDS, even in one VM
    (control 0 words). Nothing is there to leak, so it proves nothing.
  - Case 7, the parameter cache: 0 words of the marker in one VM, with
    the cleaner on and with it off. The reader did read words that
    weren't 0. A positive control is missing: the reader path reading
    the marker when its own VS exports it.
- **Stage 6 (inject 0x1000), the cleaner on the graphics ring:**
  - "waves in: 0 of 16, then 0 of 64": none of its waves started;
  - so the graphics pipe isn't holding part of the cores back; the ME
    runs no wave of this VMID 0 dispatch;
  - then a reset, and the device lived.
- **One owner, and injects 0x200, 0x400 and 0x800: PASS.**
  - Charged 0, giving up 0, faults 3.
  - The 0x800 timeout log reads "16 of 16, then 0 of 64": the injected
    hang holds dispatch A back from finishing.
- **Already in the previous run too:**
  - si-client-test's hang tests leave the graphics queue unstoppable
    ("KIQ fence 68/69 missing"), and a reset follows;
  - the same lines are in run igpu-20261226T160451Z-excl.
