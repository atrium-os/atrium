# iGPU run 2026-12-26 04:29Z: main as merged, and the direct-map cache test

The guest booted at 04:28Z with kernel module 0b26821e (main at ecd9a63bf,
with the export code). It ran executor 586c1660 (main at 3657796b8) and
driver 37d4466e. The script is `igpu-tools/next2/next.sh`; the full log is
next.txt.

## Sweep of main (sw3.txt)

70 of 73 examples exit 0, and HTILE was allocated 10 times.
- `half` and `primid` are the known compile refusals.
- `loader_layer_clear`: all 24 single-mip cases and both RGBA8 2-mip cases
  are right. The D32 2-mip image is refused at bind, because the executor
  refuses depth attachments with more than one mip (`compute_image_footprint`).
  So the whole-layer depth fill bug fixed in 93967f3cb could not be reached on
  this driver. The example now reports that refusal instead of panicking.

## Ring pair

`RING PAIR: ok`.
- With the shared flush on, the run passes: 33 wraps for each render area, none
  with compute open.
- With the flush off, it fails: 2 submits are wrong, and each area logs 1 wrap
  with compute open.

## Today's copy path at 8 MiB (loader_map_readback_prof, ATRIUM_VK_PULL_PROF=1)

3 sets of 5 rounds each.

| step | time |
|---|---|
| map (pull) | median 13.8 to 14.9 ms; 12.6 to 32.7 ms, and the first round of each set is 31.6 to 32.7 ms |
| unmap (push) | median 16.0 to 16.8 ms; 14.8 to 22.1 ms |
| the executor's copy out of the BO (host-read-prof) | 0.58 to 0.73 ms; the first two reads of each set take 3.3 and 2.1 ms |
| the driver's copy into its mapping (store) | 0.65 to 2.15 ms |
| the round trip (buf-read) | 11.9 to 30.6 ms |

So the socket and wire leg takes about 11 to 13 ms of the 14 ms pull. That
is the cost, not uncached memory.

## si_map_speed (map fd, 8 MiB exportable BO)

- **GPU writes, CPU reads:** 1000 of 1000 rounds clean, with the CPU's lines
  cached before each GPU write.
- **CPU writes, GPU reads:** 1000 of 1000 rounds clean.
- The client did no flush or invalidate of its own in either direction.
- **Timing**, 3 runs per arm, arms alternated, caches pushed out before each:

| arm | median | spread |
|---|---|---|
| read through the map fd | 373 us (22.5 GB/s) | 357 to 1753 us |
| read through the BO fd's mmap | 367 us | 288 to 1781 us |
| BO_READ | 490 us | 370 to 495 us |
| write through the map fd | 287 us (29 GB/s) | 276 to 300 us |
| malloc to malloc copy | 355 us | 315 to 383 us |
| socketpair to a child | 6.9 ms | 6.8 to 7.6 ms |

- **Memory type:** the map read runs at 95% of a malloc copy, so it behaves as
  cached (WB) under this hypervisor. IA32_PAT could not be read, because
  cpuctl is not in this kernel.

## Export

- si_export: 29 checks passed.
- Lifetime part: 38 checks passed.
- The module unloaded at the end, and dmesg shows no fault.
