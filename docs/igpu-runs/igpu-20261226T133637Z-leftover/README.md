# igpu-20261226T133637Z-leftover (next17)

Main 1969434d9 build: module 3f6e8532, executor ea59a27f, driver dc58ef09,
rows example 769cd807; si-leftover b9032375 (branch rdna2-shared-gq 2971f77b5).

- si_leftover: LDS (CU mode, 64 KiB) and VGPRs/SGPRs left by one VMID are
  read by another, one after another on compute and on the graphics queue,
  and at the same time on compute. The WGP-mode arm (128 KiB) is void: its
  own control read 0 within one VMID (a gfx10 workgroup has at most 64 KiB).
- Main-build check: instance rows with Ludus's cube PASS (depth x2, flat x1);
  Ludus's batch tests 2/2.
