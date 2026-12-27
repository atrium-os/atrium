# next26: the dummy page and the aperture probe, with a control for every writer (2026-12-26, 21:08 to 21:10Z)

One boot of the iGPU guest (gfx1036), on Shankar's yes at 20:53:31Z. Kit
`atrium-gpu-amd/tests/kits/next26` at rdna2-dummy-page cccf8918b: module D
md5 22c9e75bacf4cd1e27b4d0f0f6f3c476, si-leftover e10103587f5d43eea758cdae69ef9743,
next.sh 0c57e5159af3d0a1901ba5738406bada. The gate reads only si-leftover's
`GATE <case> PASS|FAIL|SKIP` tokens, and no unmapped result is read unless
its writer's mapped control passed.

**Verdict: PASS, 17 of 17 checks** (`next.txt`, `VERDICT`).

## What it shows
- **The handover check works (positive control).** With inject 0x80000 a
  word planted on the dummy page was counted at the next handover
  (dummy_dirty 0 to 1), logged ("held 2 non-zero words (the first two
  0x9a17c0de 0): zeroed"), and not counted again at the one after.
- **Every writer's control landed**, at a mapped address: compute store
  (case 8, twice), SDMA fill (8b, copy=1), CP WRITE_DATA (8d), and the
  aperture's data-BO load, both as the first work after attach and after a
  second handover.
- **With those controls passing, the dummy page was written 0 times** by a
  compute store, an SDMA fill or a CP WRITE_DATA at an unmapped address;
  each faulted (EIO, faults +1 or +2) and its queue was lost. B read none of
  A's words. Rating for the dummy-page channel: LOW for these three writers.
  Draw (CB/DB) writes are still untried.
- **Aperture:** none of the six targets (the default page, the page after
  it, the GART table, both ends of the carve-out, above the 68 GiB end) was
  read by MC address: each faulted at its own page and read 0.
- **next25's control EIO is explained, and it is the test's.** The old
  control loaded at the client's own code BO. Its destination clear fails
  with EINVAL ("the destination's clear failed (Invalid argument)", recorded
  as `its own code BO`), and the job then fails EIO. It never was a
  dropped-work EIO: the driver's new "dropped by an engine or GPU reset"
  line appears 0 times in this run. The control is now a data BO.
- ctxend (the end as made, before and after a GPU reset), M one pass (exit 2
  with only gpr64-shared case 3 inconclusive, as before), WITNESS clean.
