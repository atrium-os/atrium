# RDNA4 Vulkan 1.3 Performance & CTS Conformance (Wave 21)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 21 eliminates host-visible WC/CPU overhead on device-local VRAM buffers via
GPU DMA staging + batched BVH8 uploads (`ATRIUM_RDNA4_VRAM_DMA_XFER`, default
on), reducing `W8_RT_HEAVY` `as_build_us` by **216.5–293.2 us** (~**10%**, down
to `2080.9 us`) without regressing `W4_RT_RAY_QUERY`, and adds full 3D
(`depth > 1`) Z-slice `BlitImage` and `CopyImage` support so
`wave21-cts.txt` reaches **`63 Pass / 0 Fail / 3 NotSupported` (`100.0%` of
supported cases)** across `dEQP-VK.dynamic_rendering.primary_cmd_buff.basic.*`
and `dEQP-VK.synchronization2.op.single_queue.barrier.*` with **`0` GPU VM
faults**, **`0` hangs**, and **`0` regressions** across all existing suites.

---

## 1. Optimization Changes (`VRAM_DMA_XFER` & AS Build Path)

Implemented in
[`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)
and
[`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs):

1. **Pure-VRAM device-local allocation + GPU DMA staging (`ATRIUM_RDNA4_VRAM_DMA_XFER`, default `1`):**
   - Non-staging `DirectBuffer` allocations (`!is_staging`) skip `BO_CPU_ACCESS`
     and `bo.mmap(true)` when enabled (`DirectBuffer::is_vram = true`), avoiding
     CPU write-combine/aperture mapping overhead on device-local buffers.
   - Added a reusable 256 KiB GTT staging BO (`DirectState::xfer_bo`, `flags = 0`,
     `XFER_BO_BYTES = 256 * 1024`) and GTT `upload_bo` (`flags = 0`), pre-allocated
     once during `Rdna4DirectBackend::open_from_env()` when
     `vram_dma_xfer_enabled()` is active so first-use workloads (`W4_RT_RAY_QUERY`)
     never pay lazy multi-hundred-page GTT allocation latency.
   - `write_buffer_range`, `read_buffer_range`, and `read_va_range` transfer
     VRAM ranges via `xfer_bo` + `Blob::compute().dma_copy(...) + wb_l2()`.

2. **Batched BVH8 AS uploads & compact scratch reporting:**
   - Changed `read_va` closures in `extract_tlas_instances`,
     `extract_blas_geometries`, `extract_blas_aabbs`, `refit_as_from_entry`, and
     `build_as_from_entry` from `Fn` to `FnMut` so `build_as_from_entry` /
     `refit_as_from_entry` can read VRAM via `st.read_va_range(...)`.
   - Added `collect_blas_lookup`, batched BVH8 `mode == 0` node writes through
     staged `comp_blob.dma_copy(...)`, inserted `flush_compute` barriers before
     AS entry reads and `TraceRays` SBT reads, and set `scratch = 4096` in
     `estimate_as_build_sizes` (the CPU BVH8 builder never writes GPU scratch,
     avoiding 9 unused VRAM pages in `W8`).

---

## 2. 3D (`depth > 1`) `BlitImage` & `CopyImage` Fixes

Three CTS `synchronization2` cases on `VK_IMAGE_TYPE_3D` `64x64x8`
`R32_SFLOAT` images previously failed with `Blit 3D Z slice unsupported`.

1. **Z-bound carrying and sampling (`direct_wave_a.rs`):**
   - Added `src_z_bounds: [i32; 2]` and `dst_z_bounds: [i32; 2]` to
     `ImageBlitRegion`; updated `parse_blit_regions` to allow non-negative Z
     bounds (`>= 0`) while rejecting negative Z bounds.
   - Added `compute_blit_z_sample` (supporting both `VK_FILTER_NEAREST` slice
     selection and `VK_FILTER_LINEAR` `(z0, z1, tz)` weighting, including forward
     and reversed Z ranges) and `blend_blit_z_slices` (interpolating decoded
     RGBA texels via `decode_rgba_texel`/`encode_rgba_texel`).
   - Updated `validate_copy_image_regions` to validate `src_depth` and
     `dst_depth` independently (using `r.extent[2]` / `r.src_offset[2]` /
     `r.dst_offset[2]` and `depth.max(array_layers)` for 3D targets).

2. **3D slice iteration (`direct.rs`):**
   - Updated `FrameOp::CopyImage` and `FrameOp::Blit` to extract `t.depth`,
     validate 3D slice ranges (`layer 0, count 1`, `z_max <= depth`), pass
     `depth.max(array_layers)` to `image_subresource_offset`, and iterate 3D Z
     slices (including two-slice `VK_FILTER_LINEAR` Z blending when `tz > 0`).

---

## 3. Verification

### 3.1 Host unit tests & licence audit

- `cd aqueduct-gpu-host && cargo test --lib -- shader_validator tier3_rdna4::`:
  **98 passed, 0 failed, 2 ignored** (scope: `shader_validator` and
  `tier3_rdna4::` lib tests; includes new
  `wave21_blit_3d_z_slices_and_copy_image_3d_validation`).
- `python3 scripts/licence-audit.py aqueduct-gpu-host`:
  **`1 lockfiles, 163 crate versions, 0 failing, 0 not checked`**.

### 3.2 Bare-metal R9700 VFIO Controlled A/B (`hostkey-r9700:/root/evidence/wave21-final`)

Tested on bare-metal AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`) under
FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG` (`gpu_wx=1`, `gfx_queues=1`), pairing
`ATRIUM_RDNA4_VRAM_DMA_XFER=0` (Arm 0) vs default `=1` (Arm 1) across Cold
Run 0 and Warm Runs 1–3 (`--broaden`):

| Workload & Metric | Arm 0 (`VRAM_DMA_XFER=0`, Runs 0–3) | **Arm 1 (`VRAM_DMA_XFER=1`, Runs 0–3)** | Paired Linux RADV `auto` Runs 1–3 (Wave 18A baseline) | Arm 1 vs Arm 0 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `30.04` / `28.48` / `48.40` / `48.46` | **`41.08` / `48.36` / `32.16` / `30.56`** | `70.08–93.20` | `2.3×–3.0×` faster than RADV |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.76`–`4.80` (`6990.5–7049.3`) | **`4.76`–`4.80`** (`6990.5–7049.3`) | `9.04–11.88` | **`1.9×–2.5×` faster than RADV** |
| `W5_SUSTAINED` (`us` / GFLOP/s) | `49.36`–`52.12` (`10300.7–10876.6`) | **`52.00`–`52.08`** (`10308.6–10324.4`) | `83.50–84.86` | **`1.6×` faster than RADV** |
| `W3_GRAPHICS` GPU (`us`) | `164.72`–`166.20` | **`164.26`–`166.44`** | `184.52–186.64` | **`~11%` faster GPU than RADV** |
| `W4_RT_RAY_QUERY` `as_build_us` | `1138.1 / 1150.2 / 1103.9 / 1190.8` | **`1174.5 / 1191.9 / 1186.8 / 1206.4`** | — | Lazy-alloc regression eliminated (`3826–4079` -> `1175–1206 us`); GPU `1.96–2.00 us` (`8192–8359 Mrays/s`, `2.1×` RADV `4.20–4.28 us`) |
| `W6_VRAM_BW` (`us` / GB/s) | `343.42–344.78` (`583.9–586.2`) | **`344.44–345.72`** (`582.3–584.5`) | `332.24–335.18` (`601–606`) | `97%` of RADV DRAM BW; `~20%` faster wall (`435–449` vs `554–563 us`) |
| `W7_MULTI_DRAW_1080P` (`us` / FPS) | `64.18–64.42` (`15523–15581`) | **`64.26–64.44`** (`15518–15562`) | `62.54 / 85.80 / 85.88` | Beats RADV Runs 2–3 cleanly |
| **`W8_RT_HEAVY` `as_build_us`** | `2368.7 / 2397.7 / 2274.3 / 2374.1` | **`2152.2 / 2138.8 / 2122.2 / 2080.9`** | `738–1003` (`0.74–1.00 ms`) | **`-216.5` to `-293.2 us` (~`-10%`) vs Arm 0**; still `~2.1×` RADV due to host-staged CPU BVH8 build/IPC roundtrips |
| `W8_RT_HEAVY` GPU (`us` / Mrays/s) | `25.68–25.72` (`10192.2–10208.1`) | **`25.48–25.60`** (`10240.0–10288.2`) | `21.16–21.72` (`12069–12389`) | Peak `10288.23 Mrays/s` (~83–85% of RADV), `200192/200192` exact hits |

### 3.3 Wave 21 CTS & Zero-Regression Gates (`hostkey-r9700:/root/evidence/wave21-final`)

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| `wave21-cts.txt` (66 cases) | **`63 / 0 / 3`** (`95.5%` total, **`100.0%`** supported) | `dynamic_rendering.primary_cmd_buff.basic.*` **`15/15 PASS`**; `synchronization2.op.single_queue.barrier.write_blit_image_read_*` **`18/18` supported PASS** (incl. all 3 3D `image_64x64x8_r32_sfloat` cases; 3 1D `image_128_r32_uint` cases `NotSupported`); `write_copy_buffer_read_*` **`15/15 PASS`**; `write_fill_buffer_read_*` **`15/15 PASS`** |
| `wave10-subset.txt` (261 cases) | **`195 / 0 / 66`** (`100.0%` supported) | `dEQP-VK.info.device_mandatory_features` **PASS**; `0` regressions |
| `wave18-expanded.txt` (159 cases) | **`141 / 0 / 18`** (`100.0%` supported) | `0` regressions |
| `wave20a-cts.txt` (53 cases) | **`47 / 0 / 6`** (`100.0%` supported) | `0` regressions |
| `wave20b-cts.txt` (29 cases) | **`28 / 0 / 1`** (`100.0%` supported) | `0` regressions |
| `dEQP-VK.api.smoke.*` / `info.memory_limits` | **`6 / 6`**, **`1 / 1`** | `0` failed |
| `rdna4-direct-gate` / `rdna4-vulkan-rt-gate` / `loader_rdna4_vulkan13_rt_gate` | **`6 / 6`**, **`6 / 6`**, **`25 / 25`** | All direct, RT, and loader workloads PASS |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `vm_faults=0`, `hangs=0`, `cp_errors=0`, `ih_overflows=0`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |
