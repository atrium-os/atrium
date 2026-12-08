# RDNA4 Vulkan 1.3 Wave 28: 16 MiB Slab Sub-Allocator, `W11_RT_MULTI_HITGROUP` Parity, & 124/124 RT/Ray-Query CTS

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-08  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 28 eliminates multi-BLAS/TLAS build allocation churn on RDNA4, establishes paired multi-hit-group SBT benchmark parity against Linux Mesa 26.3.1 RADV, and resolves compiler, command-stream, and SBT validation gaps across 143 new Vulkan ray tracing and ray query CTS cases:

1. **Lazy 16 MiB VRAM/Staging Slab & QueryPool Sub-Allocation (`ATRIUM_RDNA4_WAVE28_SLAB_OPT`, default `1`):** Added lazy 16 MiB device-local VRAM and host-visible staging slabs plus `QueryPoolBacking::{Dedicated, StagingSlab}` sub-allocation in `aqueduct-gpu-host` so `VK_KHR_acceleration_structure` scratch/AS buffers and query pools avoid repeated per-allocation BO churn and MES preemption sweeps. In bare-metal R9700 A/B benchmarking:
   - **`W10_RT_MULTIBOUNCE` `as_build_us`:** Improves from **`43,104.5 us` (`Arm 0`, `OPT=0`)** to **`2,413.0 us` (`Arm 1`, `OPT=1`)** (**`-94.4%`, `17.86x` faster**; range `2,320.8–2,518.0 us` across warm runs `1..3`).
   - **`W11_RT_MULTI_HITGROUP` `as_build_us`:** Improves from **`43,452.0 us` (`Arm 0`, `OPT=0`)** to **`2,707.0 us` (`Arm 1`, `OPT=1`)** (**`-93.8%`, `16.05x` faster**; range `2,508.0–2,813.4 us` across warm runs `1..3`).
   - First-time lazy slab allocation shifts ~1.3 ms into `W9_RT_PIPELINE` (`674.3 us -> 2,015.7 us`) and amortizes across subsequent multi-AS builds (`W10`, `W11`).
2. **Paired `W11_RT_MULTI_HITGROUP` Multi-Hit-Group SBT Benchmark (`262,144` primary / `375,868` total rays, `2` hit groups, `2` miss shaders):**
   - **Atrium Arm 1 vs Mesa 26.3.1 RADV:** Median GPU kernel time **`14.70 us` vs `35.96 us`** (**`2.45x` faster**, **`25,569.25` vs `10,452.39` Mrays/s**); median wall time **`56.9 us` vs `75.4 us`** (**`1.33x` faster**); warm shader lookup **`4.6 us` vs `402.6 us`** (**`87.4x` faster**), with bit-exact pixel parity (`sky=75520 occ=72900 shadowed=28714 lit=85010`).
3. **143-Case `dEQP-VK.ray_query.*` & `dEQP-VK.ray_tracing_pipeline.*` CTS Expansion (`124/124` Supported Pass, `0` Failures):**
   - Advertised `VK_KHR_shader_float_controls` (v4) and `VK_KHR_spirv_1_4` (v1) (`atrium-vk-icd`).
   - Masked `sbt_offset & 0xF`, `sbt_stride & 0xF`, and `miss_index & 0xFFFF` in `lower_trace_ray`, applied `RtSbtConfig.handle_size` (`32` B) in `ShaderRecordBuffer` loads, moved procedural AABB `AnyHit` execution into `Op::ReportIntersection` gating `RayQueryGenerateIntersection` with candidate builtin semantics, and fixed `Space::Private` dynamic indexing (`scan_special`) and `Ty::BOOL` `Private`/RT-payload load/store lowering (`atrium-rdna4-compiler`).
   - Wired GFX `SPI_TMPRING_SIZE` / `SPI_GFX_SCRATCH_BASE_{LO,HI}` scratch ring programming, attachment-less `DB_SHADER_CONTROL.EXEC_ON_NOOP` (bit 10) for side-effect-only fragment shaders (`atrium-rdna4-cmd`, `aqueduct-gpu-host`), and Vulkan-compliant `size == 0` / zero-stride (`stride == 0 && size >= 4`) SBT region validation (`validate_sbt_region`).
   - On bare-metal R9700, `wave28-cts.txt` (`143` new cases) passes **`124/143` (`86.7%`)**, **`0/143 Failed`**, **`19/143 Not supported`**, expanding cumulative verified CTS coverage across **14 suites** from **`1,101` to `1,244` cases** (`1,118 Pass / 0 Fail / 126 NotSupported`).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| RDNA4 Command Builder | Added `PartialEq, Eq` on `Scratch`, `SPI_TMPRING_SIZE`/`SPI_GFX_SCRATCH_BASE_{LO,HI}` (`0x286e8..0x286f0`) on `GraphicsPipelineState.scratch`, `(vs_scratch \|\| ps_scratch) && scratch.is_none()` validation, and attachment-less `DB_SHADER_CONTROL.EXEC_ON_NOOP` (`1 << 10`) | `atrium-rdna4-cmd/src/{lib.rs,graphics.rs,graphics/regs.rs}` |
| RDNA4 Compiler | Masked `sbt_offset`/`sbt_stride`/`miss_index` in `lower_trace_ray`, `RtSbtConfig.handle_size` (`32` B) skip in `ShaderRecordBuffer`, candidate `RayTmax`/`HitKind` & AABB `AnyHit` `ReportIntersection` gating, `scan_special` `Private` dynamic offset fix, and `Ty::BOOL` `Private`/payload load/store lowering | `atrium-rdna4-compiler/src/{rt.rs,isel.rs}`, `atrium-rdna4-compiler/tests/images_and_rt.rs` |
| Aqueduct GPU Host | Lazy 16 MiB VRAM/staging slabs (`ATRIUM_RDNA4_WAVE28_SLAB_OPT`, default `1`), `QueryPoolBacking::{Dedicated, StagingSlab}`, `RtSbtConfig.handle_size: RT_HANDLE_SIZE`, GFX `vs_scratch_dwords`/`ps_scratch_dwords` + `ensure_scratch`, and `validate_sbt_region` `size == 0` / `stride == 0` Vulkan compliance | `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a.rs,direct.rs}`, `aqueduct-gpu-host/src/bin/rdna4_vulkan_rt_gate.rs` |
| Vulkan ICD & Bench | Advertised `VK_KHR_shader_float_controls` (v4) and `VK_KHR_spirv_1_4` (v1); added `W11_RT_MULTI_HITGROUP` (2 hit groups, 2 miss shaders, stepped occluder verifier) | `atrium-vk-icd/src/lib.rs`, `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` |

---

## 3. Host Verification & License Audit

All four touched crates passed host unit/integration suites and permissive license auditing after the final code edit:

- **License audit:** `python3 scripts/licence-audit.py atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd` -> **`4 lockfiles, 165 crate versions, 0 failing, 0 not checked`**.
- **Host test suites:**
  - `atrium-rdna4-cmd`: **`51` passed (`43` lib + `8` dispatch), `0` failed** (includes `graphics_pipeline_emits_spi_tmpring_and_scratch_base` and `attachmentless_render_pass_sets_db_shader_control_exec_on_noop`).
  - `atrium-rdna4-compiler`: **`105` passed across all lib & integration targets (`9 + 5 + 4 + 1 + 1 + 7 + 9 + 5 + 4 + 23 + 6 + 2 + 18 + 6 + 4 + 1`), `0` failed** (includes `rt_trace_ray_masks_extra_sbt_offset_stride_miss_bits`, `rt_shader_record_buffer_adds_handle_size_offset`, `rt_procedural_aabb_anyhit_ignore_intersection_does_not_commit`, and `private_struct_array_dynamic_offset_and_bool_array_with_ray_query_array_compiles`).
  - `aqueduct-gpu-host --lib tier3_rdna4`: **`56` passed, `0` failed, `2` ignored** (includes `wave28_large_slab_tier_covers_rt_ray_and_hit_buffers`, `wave28_query_pool_staging_slab_policy`, and updated `validate_sbt_region` cases in `security_regressions`).
  - `atrium-vk-icd --lib` + `--example rdna4_perf_parity_bench`: **`85` passed, `0` failed** (includes `wave28_spirv_1_4_and_float_controls_advertised_and_accepted`).

---

## 4. Paired RADV vs Atrium A/B Benchmark Results (`hostkey-r9700`, `W1..W11 --broaden`)

Paired measurements compare **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** against FreeBSD 16.0-CURRENT VFIO **Atrium Arm 0 (`ATRIUM_RDNA4_WAVE28_SLAB_OPT=0`)** and **Atrium Arm 1 (default `ATRIUM_RDNA4_WAVE28_SLAB_OPT=1`)** across 3 warm steady-state runs (`run 1..3`) plus cold uncached `run 0`. Medians across `run 1..3` are reported below.

### 4.1 3-Run Median GPU & Wall Comparison (`W1..W11`)

| Workload | Mesa 26.3.1 RADV (`gpu_med_us` / perf) | Atrium Arm 0 `OPT=0` (`gpu_med_us` / perf) | Atrium Arm 1 `OPT=1` (`gpu_med_us` / perf) | Atrium Arm 1 vs RADV |
|---|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `94.40 us` (`3.39x`) | `48.76 us` (`2.95x`) | `49.50 us` (`2.99x`) | **`1.91x` faster** |
| `W2_COMPUTE` | `8.96 us` (`3,744.91` GFLOP/s) | `4.68 us` (`7,169.75` GFLOP/s) | `4.68 us` (`7,169.75` GFLOP/s) | **`1.91x` faster** |
| `W5_SUSTAINED_COMPUTE` | `83.28 us` (`6,446.58` GFLOP/s) | `52.04 us` (`10,316.50` GFLOP/s) | `52.12 us` (`10,300.67` GFLOP/s) | **`1.60x` faster** |
| `W3_GRAPHICS` | `185.70 us` | `165.88 us` | `164.74 us` | **`1.13x` faster** |
| `W4_RT_RAY_QUERY` | `4.20 us` (`3,900.95` Mrays/s) | `1.72 us` (`9,525.58` Mrays/s) | `1.72 us` (`9,525.58` Mrays/s) | **`2.44x` faster** |
| `W6_VRAM_BW` | `333.00 us` (`604.58` GB/s) | `328.08 us` (`613.65` GB/s) | `327.28 us` (`615.15` GB/s) | **`1.02x` faster** |
| `W7_MULTI_DRAW_1080P` | `63.56 us` (`15,733.2` FPS) | `64.34 us` (`15,542.4` FPS) | `64.28 us` (`15,556.9` FPS) | `0.99x` |
| `W8_RT_HEAVY` | `21.68 us` (`12,091.51` Mrays/s) | `11.52 us` (`22,755.56` Mrays/s) | `11.48 us` (`22,834.84` Mrays/s) | **`1.89x` faster** |
| `W9_RT_PIPELINE` | `23.90 us` (`10,968.37` Mrays/s) | `12.04 us` (`21,772.76` Mrays/s) | `12.30 us` (`21,312.52` Mrays/s) | **`1.94x` faster** |
| `W10_RT_MULTIBOUNCE` | `38.52 us` (`11,650.26` Mrays/s) | `14.48 us` (`30,992.27` Mrays/s) | `14.08 us` (`31,872.73` Mrays/s) | **`2.74x` faster** |
| **`W11_RT_MULTI_HITGROUP`** | `35.96 us` (`10,452.39` Mrays/s) | `14.44 us` (`26,029.64` Mrays/s) | **`14.70 us` (`25,569.25` Mrays/s)** | **`2.45x` faster** |

### 4.2 Slab Sub-Allocator `as_build_us` & `W11_RT_MULTI_HITGROUP` Per-Run Detail

| Run | RADV `W11` `gpu_med_us` (`as_build_us` / wall / Mrays/s) | Atrium Arm 0 `OPT=0` `W10` / `W11` `as_build_us` | Atrium Arm 1 `OPT=1` `W10` / `W11` `as_build_us` | Atrium Arm 1 `OPT=1` `W11` `gpu_med_us` (wall / Mrays/s) |
|---|---|---|---|---|
| Cold (`run 0`) | — | `43,311.4` / `42,674.7 us` | `2,527.1` / `2,521.8 us` | `14.28 us` (`57.4 us` / `26,321.29`) |
| Warm `run 1` | `35.36 us` (`2,405.8 us` / `103.6 us` / `10,629.75`) | `44,980.8` / `43,452.0 us` | `2,413.0` / `2,707.0 us` | `14.70 us` (`56.6 us` / `25,569.25`) |
| Warm `run 2` | `35.96 us` (`2,015.9 us` / `73.1 us` / `10,452.39`) | `42,785.4` / `50,642.9 us` | `2,320.8` / `2,508.0 us` | `14.96 us` (`56.9 us` / `25,124.87`) |
| Warm `run 3` | `36.06 us` (`2,196.9 us` / `75.4 us` / `10,423.41`) | `43,104.5` / `42,964.4 us` | `2,518.0` / `2,813.4 us` | `14.32 us` (`61.6 us` / `26,247.77`) |
| **3-Run Median** | **`35.96 us` (`2,196.9 us` / `75.4 us` / `10,452.39`)** | **`43,104.5` / `43,452.0 us`** | **`2,413.0` / `2,707.0 us`** | **`14.70 us` (`56.9 us` / `25,569.25`)** |

**Kernel `uq0 closed` preemption counters (`dmesg`, cumulative across module load):**
- Arm 0 (`OPT=0`) added `206` preemptions across its logged `uq0` closes (`108 -> 314`, `0` failed) while destroying/recreating dedicated AS/query BOs.
- Arm 1 (`OPT=1`) added `236` preemptions across runs `0..3` (`314 -> 458 -> 550`, `+144` then `+92`, `0` failed) with `as_build_us` reduced by **`17.86x` (`W10`)** and **`16.05x` (`W11`)**.

---

## 5. Vulkan CTS Coverage (`14` Suites, `1,244` Cumulative Cases)

**Wave 28 list (`wave28-cts.txt`, `143` new cases across `11` sub-groups):**
- `dEQP-VK.ray_query.barycentric_coordinates` (`1`)
- `dEQP-VK.ray_query.multiple_ray_queries` (`12`)
- `dEQP-VK.ray_query.procedural_geometry` (`2`)
- `dEQP-VK.ray_query.traversal_control` (`28`)
- `dEQP-VK.ray_tracing_pipeline.barycentric_coordinates` (`3`)
- `dEQP-VK.ray_tracing_pipeline.null_as` (`1`)
- `dEQP-VK.ray_tracing_pipeline.procedural_geometry` (`2`)
- `dEQP-VK.ray_tracing_pipeline.shader_binding_table` (`70`)
- `dEQP-VK.ray_tracing_pipeline.spec_constants` (`6`)
- `dEQP-VK.ray_tracing_pipeline.trace_rays_cmds` (`10`)
- `dEQP-VK.ray_tracing_pipeline.traversal_control` (`8`)

**Wave 28 bare-metal R9700 result (`wave28-final`):**
- **Passed:** **`124/143` (`86.7%`)** — **`100.0%` of supported cases**
- **Failed:** **`0/143` (`0.0%`)**
- **Not supported:** **`19/143` (`13.3%`)** (including missing optional features such as `geometryShader` / tessellation reported cleanly via `NotSupported`)
- **Warnings / Waived:** **`0/143` / `0/143`**

**Cumulative Waves 10–28 CTS total across `14` suites:** **`1,118 Pass / 0 Fail / 126 NotSupported`** across **`1,244` cases**.

---

## 6. Bare-Metal Gates, Soak & Hardware Health (`/root/evidence/wave28-final/`)

- **Regression gates (post-final build on VFIO FreeBSD guest):**
  - `rdna4-direct-gate`: **`6/6 ALL PASS`**
  - `rdna4-vulkan-rt-gate`: **`6/6 ALL PASS`**
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**
- **Multi-VMID stress soak:** `4`-client concurrent `x20` rounds -> **`4/4 SOAK_PASS`** (`completed=100%`).
- **Kernel & GPU health (`dmesg` + sysctl idle check):** `queues lost to faults 0, hangs 0`, `unrouted 0`, `failed 0`, **`VM_FAULTS=0`**, **`IDLE_CHECK PASS`** (`holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).
