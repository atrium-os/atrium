# RDNA4 Vulkan 1.3 Wave 27: `dEQP-VK.ray_query.builtin.*` (86/86, 1,101 Cumulative CTS) & Multi-Bounce `VK_KHR_ray_tracing_pipeline` Aliasing

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-08  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 27 advances native RDNA4 Vulkan 1.3 ray tracing and CTS completeness in three areas:

1. **`mat4x3<f32>` & `dEQP-VK.ray_query.builtin.*` CTS (`86/86` Pass):** Added end-to-end `mat4x3<f32>` type/matrix-indexing support (`atrium-spv-ir`, `atrium-spv-frontend`, `atrium-gir`, `atrium-rdna4-compiler`), `ObjectToWorld` / `WorldToObject` instance-node loads (`HwInstanceNode` via `tlas_va` with `inst_off != 0` guard), exact candidate and committed `ObjectRayOrigin` / `ObjectRayDirection` tracking (`RQ_STATE_DWORDS = 63`), `OpRayQueryGenerateIntersectionKHR` (`CommittedIntersectionGeneratedKHR = 2`) without clobbering candidate state, and `RayGeneration` `ray_query_arrays` linking propagation. On bare-metal R9700, `dEQP-VK.ray_query.builtin.*` (`43` `.comp.` + `43` `.rgen.` variants) passes **`86/86` (100.0%)**, expanding cumulative verified CTS coverage across **13 suites** from **`1,015` to `1,101` cases** (`994 Pass / 0 Fail / 107 NotSupported` — `100.0%` pass rate across supported cases).
2. **Multi-Bounce RT LDS Stack Aliasing (`ATRIUM_RDNA4_WAVE27_RT_MULTIBOUNCE_OPT`, default `1`):** Implemented non-overlapping ray-query/trace LDS stack interval analysis (`scan_rq_stack_intervals` + `assign_rq_lds_slots` in `atrium-rdna4-compiler/src/rt.rs`), halving per-lane LDS footprint for sequential 2-bounce RT shaders (`8192 B -> 4096 B` across primary + shadow rays) and doubling wave occupancy. In the new **`W10_RT_MULTIBOUNCE`** (`262,144` primary / `448,768` total rays, `2`-instance TLAS with shadow visibility mask) bare-metal R9700 A/B benchmark:
   - **Arm 1 (`OPT=1`) vs Arm 0 (`OPT=0`):** Median GPU kernel time improves from **`19.64 us` to `14.04 us`** (**`-28.5%` latency, `1.399x` speedup**), lifting throughput from **`22,849.69 Mrays/s` to `31,963.53 Mrays/s`** (peak **`32,146.70 Mrays/s`** on warm run 3).
   - **Atrium Arm 1 vs Linux Mesa 26.3.1 RADV (`radeon_icd.json`):** Median GPU kernel time **`14.04 us` vs `38.92 us`** (**`2.77x` faster**, `31,963.53` vs `11,530.52 Mrays/s`); median end-to-end wall time **`56.5 us` vs `77.5 us`** (**`1.37x` faster**), with bit-exact pixel parity (`sky=75520 shadowed=72900 lit=113724`).
3. **`VK_IMAGE_TYPE_3D` (`depth == 1`) 128-Byte GFX12 Linear Pitch Fix:** Propagated `ImageCreatePayload::USAGE_TYPE_3D_BIT` (`1 << 31`) from `atrium-vk-icd` through `aqueduct-gpu` and `aqueduct-gpu-host` (`compute_image_footprint`, `image_create_full`), fixing linear 3D `depth == 1` image pitch/footprint (`128 B` pitch / `4096 B` linear on GFX12).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V IR | `Type::Mat4x3(VecElement)`, `RayQueryKind::{ObjectToWorld, WorldToObject}` | `atrium-spv-ir/src/lib.rs` |
| SPIR-V Frontend | `Op::TypeMatrix` `mat4x3`, 2-index `CompositeExtract`, constant/dynamic matrix `AccessChain`, `ObjectToWorld`/`WorldToObject`, matrix byte sizes | `atrium-spv-frontend/src/{types,interface,functions}.rs` |
| GIR & Interpreter | `RayQueryField::{ObjectToWorldCol(u8), WorldToObjectCol(u8)}`, `Val::Mat4x3`, `spv_data_bytes` matrix sizes, `Op::RayQueryGenerateIntersection` commit (`committed.hit_type = 2`) | `atrium-gir/src/{lib,verify,build,interp}.rs` |
| RDNA4 Compiler | `CompileOptions::rt_wave27_opt` (default `true`), `HwInstanceNode` matrix loads (`tlas_va` waterfall + `inst_off != 0` guard), `RQ_STATE_DWORDS = 63`, non-clobbering `GenerateIntersection`/`ConfirmIntersection`, `link_function` `ray_query_arrays` propagation, `scan_rq_stack_intervals` + `assign_rq_lds_slots` LDS aliasing | `atrium-rdna4-compiler/src/{lib,isel,rt}.rs`, `atrium-rdna4-compiler/tests/images_and_rt.rs` |
| Aqueduct GPU & Host | `ImageCreatePayload::USAGE_TYPE_3D_BIT`, `is_3d()` linear GFX12 pitch (`128 B` / `4096 B` for 3D `depth == 1`), `ATRIUM_RDNA4_WAVE27_RT_MULTIBOUNCE_OPT`, disk cache tags `rt-uber-v4` / `compute-v3` | `aqueduct-gpu/src/payloads.rs`, `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a,direct}.rs` |
| Vulkan ICD & Bench | Set `USAGE_TYPE_3D_BIT` in `vkGetImageMemoryRequirements` / `vkBindImageMemory`; added `W10_RT_MULTIBOUNCE` (`encode_vk_instance_masked`, 2-instance TLAS, primary + shadow RT pipeline) | `atrium-vk-icd/src/lib.rs`, `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` |

---

## 3. Host Verification & License Audit

All 7 touched crates passed host unit/integration tests and permissive license checks after the final code edit:

- **License audit:** `python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-compiler aqueduct-gpu aqueduct-gpu-host atrium-vk-icd` -> **`7 lockfiles, 219 crate versions, 0 failing, 0 not checked`**.
- **Host test suites:**
  - `atrium-spv-frontend`: **`63` passed, `0` failed**
  - `atrium-gir`: **`47` passed, `0` failed**
  - `atrium-rdna4-compiler`: **`101` passed, `0` failed** (includes `wave27_multibounce_rt_aliases_non_overlapping_lds_stacks`, `wave27_spv_mat4x3_object_to_world_and_object_ray_compiles`, `wave27_ray_query_generate_intersection_and_rgen_array_linking`)
  - `aqueduct-gpu`: **`67` passed (`39 + 28`), `0` failed**
  - `aqueduct-gpu-host --lib tier3_rdna4`: **`54` passed, `0` failed, `2` ignored** (`wave27_multibounce_rt_opt_halves_nested_lds`, `wave27_3d_depth1_footprint_and_descriptor_use_128b_linear_pitch`)
  - `atrium-vk-icd --lib` + `--example rdna4_perf_parity_bench`: **`84` passed, `0` failed** (`wave27_3d_depth1_image_memory_requirements_match_footprint`), benchmark binary builds cleanly.

---

## 4. Paired RADV vs Atrium A/B Benchmark Results (`hostkey-r9700`, `W1..W10 --broaden`)

Every arm ran **`3` warm steady-state iterations (`run 1..3`)** on bare-metal R9700 (`GFX1201`), plus an uncached **cold run (`run 0`)** for Atrium Arm 1 (`OPT=1`). Medians across the 3 warm runs are reported below.

### 4.1 3-Run Median GPU & Wall Comparison

| Workload | Mesa 26.3.1 RADV (`gpu_med_us` / perf) | Atrium Arm 0 `OPT=0` (`gpu_med_us` / perf) | Atrium Arm 1 `OPT=1` (`gpu_med_us` / perf) | Atrium Arm 1 vs RADV |
|---|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `92.94 us` (`3.67x`) | `48.84 us` (`2.88x`) | `49.90 us` (`3.00x`) | **`1.86x` faster** |
| `W2_COMPUTE` | `9.00 us` (`3,728.27` GFLOP/s) | `4.70 us` (`7,139.24` GFLOP/s) | `4.68 us` (`7,169.75` GFLOP/s) | **`1.92x` faster** |
| `W5_SUSTAINED_COMPUTE` | `85.54 us` (`6,276.26` GFLOP/s) | `52.04 us` (`10,316.50` GFLOP/s) | `52.08 us` (`10,308.58` GFLOP/s) | **`1.64x` faster** |
| `W3_GRAPHICS` | `186.80 us` | `165.08 us` | `165.90 us` | **`1.13x` faster** |
| `W4_RT_RAY_QUERY` | `4.20 us` (`3,900.95` Mrays/s) | `1.76 us` (`9,309.09` Mrays/s) | `1.72 us` (`9,525.58` Mrays/s) | **`2.44x` faster** |
| `W6_VRAM_BW` | `332.86 us` (`604.84` GB/s) | `328.04 us` (`613.73` GB/s) | `327.92 us` (`613.95` GB/s) | **`1.02x` faster** |
| `W7_MULTI_DRAW_1080P` | `86.16 us` (`11,606.3` FPS) | `64.38 us` (`15,532.8` FPS) | `64.34 us` (`15,542.4` FPS) | **`1.34x` faster** |
| `W8_RT_HEAVY` | `21.64 us` (`12,113.86` Mrays/s) | `11.48 us` (`22,834.84` Mrays/s) | `11.50 us` (`22,795.13` Mrays/s) | **`1.88x` faster** |
| `W9_RT_PIPELINE` | `24.20 us` (`10,832.40` Mrays/s) | `12.04 us` (`21,772.76` Mrays/s) | `11.76 us` (`22,291.16` Mrays/s) | **`2.06x` faster** |
| **`W10_RT_MULTIBOUNCE`** | `38.92 us` (`11,530.52` Mrays/s) | `19.64 us` (`22,849.69` Mrays/s) | **`14.04 us` (`31,963.53` Mrays/s)** | **`2.77x` faster** |

### 4.2 `W10_RT_MULTIBOUNCE` Per-Run Detail (`262,144` primary / `448,768` total rays, `sky=75520 shadowed=72900 lit=113724`)

| Run | RADV `gpu_med_us` (`wall_med_us` / Mrays/s) | Atrium Arm 0 `gpu_med_us` (`wall_med_us` / Mrays/s) | Atrium Arm 1 `gpu_med_us` (`wall_med_us` / Mrays/s) |
|---|---|---|---|
| Cold (`run 0`) | — | — | `14.50 us` (`57.6 us` / `30,949.52`) |
| Warm `run 1` | `37.58 us` (`75.6 us` / `11,941.67`) | `19.44 us` (`62.2 us` / `23,084.77`) | `14.16 us` (`56.5 us` / `31,692.66`) |
| Warm `run 2` | `38.92 us` (`102.0 us` / `11,530.52`) | `19.64 us` (`68.7 us` / `22,849.69`) | `14.04 us` (`56.6 us` / `31,963.53`) |
| Warm `run 3` | `38.98 us` (`77.5 us` / `11,512.78`) | `19.90 us` (`63.0 us` / `22,551.16`) | `13.96 us` (`55.9 us` / `32,146.70`) |
| **3-Run Median** | **`38.92 us` (`77.5 us` / `11,530.52`)** | **`19.64 us` (`63.0 us` / `22,849.69`)** | **`14.04 us` (`56.5 us` / `31,963.53`)** |

**Compilation, AS Build & Trade-off Notes:**
- **Shader warm compile (`W10`):** Atrium Arm 1 achieves **`4.1–4.6 us`** warm disk-cache lookup vs **`370.5–426.3 us`** on RADV (`cold_compile_us` `1041.0–1096.0 us` across `run 1..3` process restarts; first-ever process `11,457.5 us`).
- **Known asymmetry (`as_build_us`):** `W10` multi-instance AS build (2 BLASes + 2-instance TLAS) takes `43.56–44.39 ms` on Atrium vs `1.85–1.87 ms` warm (`9.56 ms` cold) on RADV (`W8`/`W9` single-BLAS AS builds match RADV at `630.8–784.3 us` vs `516.5–903.3 us`). Optimizing multi-BLAS/TLAS build batching is queued for Wave 28.

---

## 5. Vulkan CTS Cumulative Coverage (`13` Suites, `1,101` Cases)

- **Wave 27 addition (`dEQP-VK.ray_query.builtin.*`, `43` `.comp.` + `43` `.rgen.`):** **`86/86 Passed (100.0%)`**, **`0/86 Failed`**, **`0` NotSupported / Warnings / Waived**.
- **Cumulative Waves 10–27 total across 13 suites:** **`994 Pass / 0 Fail / 107 NotSupported`** across **`1,101` cases** (`100.0%` of supported cases).

---

## 6. Bare-Metal Gates, Soak & Hardware Health

- **Gates (post-final build on VFIO FreeBSD guest):**
  - `rdna4-direct-gate`: **`6/6 ALL PASS`**
  - `rdna4-vulkan-rt-gate`: **`6/6 ALL PASS`**
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**
- **Multi-VMID Stress Soak:** `4`-client concurrent `x20` rounds -> **`4/4 SOAK_PASS`** (`completed=100%`).
- **Kernel & GPU Health (`dmesg` + sysctl idle check):** `172` submits, `4778` EOP IVs routed (`0` unrouted), **`queues lost to faults 0, hangs 0`**, **`preempted for frees 2850 (failed 0)`**, MMHUB & GFXHUB `fault status 0`, **`IDLE_CHECK PASS`** (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).
