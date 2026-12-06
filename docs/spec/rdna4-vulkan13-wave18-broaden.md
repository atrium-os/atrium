# RDNA4 Vulkan 1.3 Wave 18A Broadened Parity & Conformance Baseline (`GFX1201`)

- **Date:** 2026-12-07
- **Target hardware:** AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`, `SMU 14.0.3` PMFW `0x685000`, 32624 MiB VRAM).
- **Paired environments:**
  - **Linux Mesa 26.3.1 RADV (`auto` DPM):** `hostkey-r9700:/root/evidence/wave18-broaden-20261207/radv-run{1,2,3}.log` (`AMD Radeon AI PRO R9700 (RADV GFX1201)`).
  - **FreeBSD 16.0-CURRENT Atrium ICD (`Vaahana KVM + VFIO`, `gpu_wx=1`, `gfx_queues=1`):** `hostkey-r9700:/root/evidence/wave18-broaden-20261207/` (Cold Run 0, Warm Runs 1–3, `cts-wave10.qpa` 261 cases, `cts-wave18-expanded.qpa` 159 cases, power/isolation logs, PCI restoration).

---

## 1. Broadened Benchmark Workloads (`--broaden`) & Buffer Wire Fix

Extended `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` with `--broaden` / `--broaden-only` adding three CPU-verified, GPU-timestamped + wall-timed Vulkan 1.3 workloads:

1. **`W6_VRAM_BW` (Sustained VRAM Stream Triad Bandwidth):**
   - Three `64 MiB` `DEVICE_LOCAL` SSBOs (`16,777,216` × `f32`, `out[i] = a[i] * 2.0 + b[i]`, `201,326,592` B DRAM traffic per dispatch) dispatched over `(4096, 64, 1)` × `64` threads (staying within `maxComputeWorkGroupCount = 65535`), 3 warmup + 20 timed runs, full-buffer CPU comparison (`max_err <= 1e-4`).
2. **`W7_MULTI_DRAW_1080P` (1920×1080 64-Draw Textured + Depth-Tested Render Pass):**
   - `1920×1080` `R8G8B8A8_UNORM` color + `D32_SFLOAT` depth (`LESS`, depth write enabled), `256×256` `R8G8B8A8_UNORM` sampled texture (`NEAREST`), and `64` separate `vkCmdDrawIndexed` draws with `16 B` `VERTEX`-stage push constants (`vec4(dx, dy, z, tint)`), placing the nearest draw `z = 0.15` in the middle of deeper quads both before (`0..31`) and after (`33..63`) so depth testing, texturing, and push constants are all verified pixel-exact (`corner=[16, 24, 32, 255]`, `center=[200, 60, 45, 255]`), 5 warmup + 30 timed runs.
3. **`W8_RT_HEAVY` (Heavy Hardware Ray Tracing `VK_KHR_ray_query`):**
   - `512×512 = 262,144` rays traced against a `512`-triangle BVH8 BLAS+TLAS, bit-exact hit check (`200,192/200,192` hits), 5 warmup + 30 timed runs.

### Fix Catching `>16 MiB` Host-Visible Readback Limit (`aqueduct-gpu-client`)

- Running `W6_VRAM_BW` (`64 MiB` staging buffer) uncovered a real guest-client wire limit: `aqueduct::MAX_PAYLOAD` is `16 MiB` (`16 * 1024 * 1024`), and `direct.rs::buffer_read_bytes` rejects single inline reads above `MAX_PAYLOAD - 6` (`"native read exceeds wire response limit"`), causing `read_buffer` in `atrium-vk-icd` to fail with `VK_ERROR_DEVICE_LOST`.
- **Fix (`aqueduct-gpu-client/src/client.rs`, `src/lib.rs`, `tests/wire_roundtrip.rs`):** Added `MAX_INLINE_BUFFER_CHUNK = 8 * 1024 * 1024` (`8 MiB`) and transparent sequential chunking in both `GpuClient::write_buffer` and `GpuClient::read_buffer` (keeping a single zero-overhead fast path when `<= 8 MiB`, checking `u64` offset+size overflow and per-chunk response byte length). Verified with new `UnixStream` test `write_and_read_buffer_chunk_across_inline_wire_limit`.

---

## 2. Paired `W1..W8` Comparison: FreeBSD Atrium vs Linux Mesa 26.3.1 RADV (`auto`)

Source logs: `wave18-broaden-20261207/atrium-{cold,run1,run2,run3}.log` and `wave18-broaden-20261207/radv-run{1,2,3}.log`.

| Workload | Atrium Cold Run 0 | **Atrium Warm Runs 1–3** | **Linux RADV `auto` Runs 1–3** | Atrium vs RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `30.02` | `40.80 / 48.60 / 49.04` | `70.08 / 93.20 / 90.76` | **Atrium faster (`1.7×–1.9×`)** |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.76` (`7049`) | **`4.76`** (`7049.25`) | `9.04 / 11.76 / 11.88` (`2824–3712`) | **Atrium `1.9×–2.5×` faster** |
| `W2` wall median (`us`) | `40.8` | `43.1–43.5` | `44.7 / 52.3 / 52.9` | **Atrium faster** |
| `W5_SUSTAINED` 16× GPU (`us` / GFLOP/s) | `49.44` (`10859`) | **`51.96–52.08`** (`10309–10332`) | `83.50–84.86` (`6327–6430`) | **Atrium `1.6×` faster** |
| `W5` wall median (`us`) | `98.8` | `103.3–105.4` | `218.0–284.4` | **Atrium `2.1×–2.7×` faster** |
| `W3_GRAPHICS` GPU (`us`) | `165.50` | **`165.78–166.50`** | `184.52–186.64` | **Atrium ~11% faster** |
| `W3` wall median (`us`) | `218.6` | `218.9–219.8` | `278.3–280.8` | **Atrium 21% faster wall** |
| `W4_RT_RAY_QUERY` 16k rays (`us` / Mrays/s) | `1.96` (`8359`) | **`1.96–2.00`** (`8192–8359`) | `4.20–4.28` (`3828–3901`) | **Atrium `2.1×` faster** |
| **`W6_VRAM_BW`** (`us` / **GB/s** / wall `us`) | `343.40` (`586.27` / `431.5`) | **`343.38–345.50`** (**`582.71–586.31 GB/s`** / `425.2–447.2`) | `332.24–335.18` (`600.65–605.97 GB/s` / `553.9–563.4`) | **97% of RADV DRAM BW; 22% faster wall** |
| **`W7_MULTI_DRAW_1080P`** (`us` / **FPS** / wall `us`) | `294.50` (`3395.6` / `613.4`) | `294.14–294.52` (`3395.4–3399.7 FPS` / `610.4–635.0`) | **`62.54 / 85.80 / 85.88`** (**`11644–15990 FPS`** / `141.1–192.3`) | **Wave 18B target: RADV `3.4×–4.7×` faster** |
| **`W8_RT_HEAVY`** 262k rays × 512 tris (`us` / **Mrays/s** / `as_build`) | `29.06` (`9021` / `2403.5`) | `29.16–29.18` (`8984–8990 Mrays/s` / `2378–2507`) | **`21.16–21.72`** (**`12069–12389 Mrays/s`** / `738–1003`) | **Wave 18B target: RADV `1.35×` faster traversal & `2.5×` faster AS build** |

---

## 3. Broadened Bare-Metal Vulkan 1.3 CTS Sweep (420 Cases Total)

Executed cleanly under `gpu_wx=1`, `gfx_queues=1` with **0 hangs, 0 VM faults, 0 CP errors, 0 crashes**.

### 3.1 Pinned Wave 10 Subset (`wave10-subset.txt`, 261 cases)

- **Totals (`cts-wave10.qpa`):** **128 Pass / 67 Fail / 66 NotSupported** (`128 / 195` supported = `65.6%`, vs Wave 10D `129 / 195`).
- Group breakdown:
  - `info.*`: **16 Pass / 1 Fail (`device_mandatory_features`) / 2 NotSupported**
  - `api.smoke`: **5 Pass / 1 Fail (`triangle` `Image comparison failed` in batch run; note `api.smoke.*` passed 6/6 standalone in `wave17-20261207`)**
  - `api.copy_and_blit`: **4/4 Pass**; `api.fill_and_update_buffer`: **15/15 Pass**
  - `compute.pipeline`: **19 Pass / 3 Fail / 3 NotSupported**
  - `renderpass2.suballocation`: **20/20 Pass**; `renderpass.dedicated_allocation`: **2 Pass / 14 Fail / 4 NotSupported**
  - `synchronization.basic`: **5/5 Pass**; `synchronization.smoke`: **1 Pass / 2 NotSupported**; `synchronization2.basic`: **8/8 Pass**; `synchronization2.smoke`: **2 NotSupported**
  - `query_pool.occlusion_query`: **13 Pass / 1 NotSupported**
  - `multiview`: **13 Pass / 2 Fail (`depth`, `depth_without_fragment_shader`) / 5 NotSupported**
  - `draw.renderpass`: **0/4 Fail**; `draw.dynamic_rendering`: **0/12 Fail**; `dynamic_rendering.primary_cmd_buff`: **0/15 Fail** (`Rendered depth image is not correct`)
  - `texture.filtering`: **4 Pass / 8 Fail / 3 NotSupported**; `texture.compressed`: **2 Pass / 6 Fail / 7 NotSupported**
  - `ray_query.misc`: **1 Fail (`dynamic_indexing`)**

### 3.2 New Wave 18 Expanded Subset ([rdna4-vulkan13-cts-wave18-expanded-cases.txt](rdna4-vulkan13-cts-wave18-expanded-cases.txt), 159 cases)

- **Totals (`cts-wave18-expanded.qpa`):** **54 Pass / 69 Fail / 36 NotSupported** (`54 / 123` supported = `43.9%`).
- Group breakdown & top failure clusters:
  - `compute.pipeline` (`basic.*` beyond Wave 10): **18 Pass / 2 Fail** (`ssbo_unsized_arr_multiple_groups`, `ssbo_unsized_arr_single_invocation` pipeline creation)
  - `synchronization2.op`: **14 Pass / 5 Fail / 6 NotSupported** (all 5 failures in `write_clear_color_image_read_*`)
  - `ssbo.layout`: **7 Pass / 6 Fail** (`bvec2/3/4`, `f16vec2` pipeline creation failures)
  - `ubo.2_level_array`: **6 Pass / 6 Fail** (`bvec2/3/4` pipeline creation failures)
  - `spirv_assembly.instruction`: **7 Pass / 9 Fail** (`frexpstruct`, `modfstruct`, etc.)
  - `subgroups.{basic,arithmetic,shuffle,vote}` (`36` cases): **2 Pass (`vote`) / 16 Fail / 18 NotSupported** (most compute subgroup ops failing `vkCreateComputePipelines`)
  - `ray_query.acceleration_structures`: **0 Pass / 25 Fail** (`Format not supported for acceleration structure vertex buffers` — vertex buffer format feature bit gap)
  - `dynamic_state.fast_linked_library`: **12 NotSupported** (`VK_EXT_graphics_pipeline_library` not exposed)

---

## 4. Verification, Idle Proof & PCI Restoration

- **Host tests (`cargo test` after last edit):**
  - `aqueduct-gpu-client`: **6/6 lib + 15/15 `wire_roundtrip` PASS** (incl. `write_and_read_buffer_chunk_across_inline_wire_limit`)
  - `atrium-vk-icd`: **73/73 lib PASS** (`cargo check --example rdna4_perf_parity_bench` clean)
  - `licence-audit.py`: **2 lockfiles, 155 crate versions, 0 failing, 0 not checked**
- **Silicon safety & idle proof (`wave18-broaden-20261207`):**
  - Isolation: `vm_faults=0, hangs=0, cp_errors=0, fences_failed=0, dummy_dirty=0, ih_overflows=0`; active & post `bos=0, vms=0`.
  - `IDLE_SAMPLE #2`: `holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0` (`IDLE_CHECK PASS`).
  - Host PCI restored: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
