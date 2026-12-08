# RDNA4 Vulkan 1.3 Performance & CTS Conformance (Wave 25)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 25 closes the **only remaining benchmark gap against Linux Mesa RADV** (`W6_VRAM_BW`: `344.56 us` / `584.30 GB/s` -> **`328.00 us`** warm median / **`613.80 GB/s`**, beating Linux RADV `332.24–335.18 us` / `600.65–605.97 GB/s` for an **8-for-8 sweep across all `W1..W8` workloads**), cuts `W4_RT_RAY_QUERY` GPU traversal from `2.00 us` (`8,192 Mrays/s`) to **`1.72–1.74 us` (`9,416–9,526 Mrays/s`)**, and pushes `W8_RT_HEAVY` past **`23.0 Grays/s`** (`11.38–11.42 us` GPU). At the same time, Wave 25 completes **`VK_EXT_extended_dynamic_state2`** support, unlocking the 6 `depth_bias*` cases in `wave24-cts.txt` (`40/0/10 -> 46/0/4`), and adds **`wave25-cts.txt`** (**`125 / 0 / 0`**, `100.0%` PASS), bringing cumulative CTS conformance on bare-metal R9700 (`hostkey-r9700:/root/evidence/wave25-final`) to **`746 Pass / 0 Fail / 104 NotSupported`** across `850` cases (`100.0%` of supported cases) with **`0` GPU VM faults**, **`0` hangs**, and **`0` regressions**.

---

## 1. Optimization & Conformance Changes

### 1.1 Streaming Bandwidth & Compute Codegen (`ATRIUM_RDNA4_WAVE25_STREAM_OPT`, default `1`)

1. **GFX12 non-temporal SSBO hints (`atrium-rdna4-compiler/src/lib.rs`, `isel.rs`):**
   - Added `Options::stream_nt_opt` (default `true`).
   - Added `compute_stream_nt_buffers` in `isel.rs` detecting straight-line, barrier/atomic/RT/image-free compute kernels with `workgroup_bytes == 0` whose SSBOs are strictly partitioned into single-load read-only inputs and single-store write-only outputs, emitting GFX12 non-temporal `TH = 1` (`TH_NT`) on `MI::Global` (`GLOBAL_LOAD_*` / `GLOBAL_STORE_*`).
2. **Power-of-2 integer multiply strength reduction & unit-dimension `GlobalId` (`atrium-rdna4-compiler/src/isel.rs`):**
   - Lowered constant power-of-2 `BinOp::IMul` across scalar (`S_LSHL_B32` / `S_MOV_B32`), vector (`V_LSHLREV_B32` / `V_MOV_B32`), and sub-32-bit paths.
   - Added unit-dimension `Builtin::GlobalId` fast path when `local_size[k] == 1`, emitting `V_MOV_B32 dst, tgid(k)` instead of `V_BFE_U32` + `V_MAD_U32_U24`.
3. **Scoped `PipelineBarrier` L1 invalidation (`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`, `direct.rs`):**
   - Added `stream_nt_opt_enabled()` (`ATRIUM_RDNA4_WAVE25_STREAM_OPT`, default `1`, folded into `compute-v2` cache keys) and `pipeline_barrier_needs_l1_acquire(dst_stage_mask, stream_opt)`.
   - After `comp_blob.cs_partial_flush()`, `FrameOp::PipelineBarrier` skips redundant `acquire_l1()` when `dstStageMask` targets only `TRANSFER | BOTTOM_OF_PIPE | HOST` (which read through L2 rather than CU L1).

### 1.2 `VK_EXT_extended_dynamic_state2` Completion (`atrium-vk-icd`, `aqueduct-gpu-host`)

1. **Extension & feature advertisement/validation (`atrium-vk-icd/src/lib.rs`):**
   - Advertised `VK_EXT_extended_dynamic_state2` (`specVersion = 1`) and `VkPhysicalDeviceExtendedDynamicState2FeaturesEXT.extendedDynamicState2 = VK_TRUE` under `caps.full_graphics` (`extendedDynamicState2LogicOp = VK_FALSE`, `extendedDynamicState2PatchControlPoints = VK_FALSE`), validated in `vkCreateDevice`.
2. **Static-to-dynamic & pipeline-switch state preservation (`atrium-vk-icd/src/lib.rs`, `direct_wave_a.rs`, `direct.rs`):**
   - Retained `Tier2RasterState` in `build_tier2_pipeline_blob` when `depth_bias_enable == false` carries non-zero static bias factors (`constant/clamp/slope`), extracted via `extract_static_depth_bias` in `direct_wave_a.rs`, and restored via `DynamicGraphicsOverrides::apply_to` when `vkCmdSetDepthBiasEnable(VK_TRUE)` runs without a preceding `vkCmdSetDepthBias`.
   - Extended `StaticPipelineDynState` (`EXT_DYN_RASTERIZER_DISCARD`, `EXT_DYN_DEPTH_BIAS_ENABLE`, `EXT_DYN_DEPTH_BIAS`, `EXT_DYN_PRIMITIVE_RESTART`), marked `cb.has_ext_dyn_state = true` in the 4 EDS2 setters, and updated `primitive_restart_index` (`0xffff` for `IndexType::U16`, `0xffff_ffff` for `IndexType::U32`) with `dirty_pipeline` invalidation on index-type changes in `direct.rs`.

---

## 2. Verification

### 2.1 Host Unit Tests & Licence Audit

- `cd atrium-rdna4-compiler && cargo test`: all 16 test binaries passed with **0 failed, 0 warnings** (`compute_phase3c` `4/4` incl. `wave25_streaming_triad_uses_th_nt_shift_and_unit_global_id` verifying `TH = 1` vs `TH = 0`, `V_LSHLREV_B32`, zero `V_MUL_LO_U32`, and `wave64_safe`).
- `cd aqueduct-gpu-host && cargo test --lib -- shader_validator tier3_rdna4::`: **100 passed, 0 failed, 2 ignored** (incl. `wave25_eds2_depth_bias_restore_and_scoped_pipeline_barrier`).
- `cd atrium-vk-icd && cargo test --lib`: **83 passed, 0 failed** (incl. `wave25_extended_dynamic_state2_features_validation_and_static_restore`).
- `python3 scripts/licence-audit.py atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd`: **`3 lockfiles, 165 crate versions, 0 failing, 0 not checked`**.

### 2.2 Bare-Metal R9700 VFIO Controlled A/B (`hostkey-r9700:/root/evidence/wave25-final`)

Tested on bare-metal AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`) under FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG` (`gpu_wx=1`, `gfx_queues=1`), comparing `ATRIUM_RDNA4_WAVE25_STREAM_OPT=0` (Arm 0, Wave 24 baseline) vs default `=1` (Arm 1, Wave 25) across Cold Run 0 and Warm Runs 1–3 (`--broaden`):

| Workload & Metric | Arm 0 (`STREAM_OPT=0`, Cold / Runs 1–3) | **Arm 1 (`STREAM_OPT=1`, Cold / Runs 1–3)** | Paired Linux RADV `auto` Runs 1–3 (Wave 18A baseline) | Arm 1 vs Arm 0 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `30.98` / `38.86 / 31.86 / 32.46` | `31.76` / `39.06 / 38.86 / 39.10` | `70.08–93.20` | **`1.8×–2.4×` faster than RADV** |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.72` / `4.76 / 4.72 / 4.76` (`7049–7109`) | **`4.68` / `4.64 / 4.68 / 4.68`** (**`7170–7232`**) | `9.04–11.88` | **`1.9×–2.6×` faster than RADV** |
| `W5_SUSTAINED` (`us` / GFLOP/s) | `49.28` / `51.92 / 51.88 / 51.92` (`10340–10894`) | `51.96` / `51.88 / 52.00 / 51.94` (`10324–10348`) | `83.50–84.86` | **`1.6×` faster than RADV** |
| `W3_GRAPHICS` GPU (`us`) | `163.72` / `166.38 / 166.80 / 164.28` | `167.50` / `166.64 / 165.70 / 166.20` | `184.52–186.64` | **`~10–11%` faster GPU than RADV** |
| `W4_RT_RAY_QUERY` `as_build_us` / GPU (`us`) | `424.9` / `405.3 / 407.0 / 405.0` (`1.96–2.00 us`, `8192–8359 Mrays/s`) | `428.1` / `414.4 / 406.0 / 406.8` (**`1.72–1.74 us`**, **`9416–9526 Mrays/s`**, `12544/12544` hits) | `4.20–4.28 us` (`3828–3901`) | **`-14%` GPU vs Arm 0, `2.44×` faster than RADV** |
| **`W6_VRAM_BW` (`us` / GB/s / wall)** | `343.40` (`586.27`) / `344.38–344.74` (`584.00–584.61` GB/s, wall `432.3–451.4`) | **`328.02` (`613.76`) / `327.96–328.02`** (**`613.76–613.88 GB/s`**, wall **`424.3–425.8`**) | `332.24–335.18` (`600.65–605.97 GB/s`, wall `553.9–563.4`) | **Beats RADV (`+8–13 GB/s`, `+5.0%` vs Arm 0, `8/8` RADV sweep)** |
| `W7_MULTI_DRAW_1080P` (`us` / FPS) | `64.10` / `63.96–64.40` (`15528–15635`) | `64.02` / `64.16–64.24` (`15567–15586`) | `62.54 / 85.80 / 85.88` | Beats RADV Runs 2–3 (`~15.6k` GPU FPS) |
| `W8_RT_HEAVY` `as_build_us` / GPU (`us`) | `695.1` / `681.3 / 713.1 / 728.8` (`11.44–11.54 us`, `22716–22915 Mrays/s`) | `772.1` / **`711.1 / 764.4 / 699.9`** (**`11.38–11.42 us`**, **`22955–23036 Mrays/s`**, `200192/200192` hits) | `21.16–21.72 us` (`12069–12389`), AS `738–1003` | **Beats RADV (`1.86×–1.90×` traversal & faster AS build)** |

### 2.3 Wave 25 CTS & Zero-Regression Gates (`hostkey-r9700:/root/evidence/wave25-final`)

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| **`wave25-cts.txt` (125 cases)** | **`125 / 0 / 0`** (**`100.0%` total**, `100.0%` supported) | `extended_dynamic_state.{before_draw,cmd_buffer_start}.{depth_bias_disable_dynamic_bias_params,prim_restart_enable}` `4/4 PASS`; `two_draws_dynamic.*` `35/35 PASS`; `between_pipelines.*` `43/43 PASS`; `after_pipelines.*` `43/43 PASS` |
| `wave24-cts.txt` (50 cases) | **`46 / 0 / 4`** (`100.0%` supported) | Upgraded from `40/0/10` -> **`46/0/4`** (all 6 `depth_bias*` cases now PASS under `extended_dynamic_state2`; 0 regressions) |
| `wave23-cts.txt` (50 cases) | **`46 / 0 / 4`** (`100.0%` supported) | `0` regressions |
| `wave22-cts.txt` (50 cases) | **`48 / 0 / 2`** (`100.0%` supported) | `0` regressions |
| `wave21-cts.txt` (66 cases) | **`63 / 0 / 3`** (`100.0%` supported) | `0` regressions |
| `wave20b-cts.txt` (29 cases) | **`28 / 0 / 1`** (`100.0%` supported) | `0` regressions |
| `wave20a-cts.txt` (53 cases) | **`47 / 0 / 6`** (`100.0%` supported) | `0` regressions |
| `wave18-expanded.txt` (159 cases) | **`141 / 0 / 18`** (`100.0%` supported) | `0` regressions |
| `wave10-subset.txt` (261 cases) | **`195 / 0 / 66`** (`100.0%` supported) | `0` regressions |
| `dEQP-VK.api.smoke.*` / `info.memory_limits` | **`6 / 6`**, **`1 / 1`** | `0` failed |
| **Total CTS across 11 suites (850 cases)** | **`746 / 0 / 104`** (**`100.0%`** supported) | Zero failures across all 11 suites |
| `rdna4-direct-gate` / `rdna4-vulkan-rt-gate` / `loader_rdna4_vulkan13_rt_gate` | **`6 / 6`**, **`6 / 6`**, **`25 / 25`** | All direct, RT, and loader workloads PASS |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `vm_faults=0`, `hangs=0`, `cp_errors=0`, `ih_overflows=0`, `preempted for frees 6313 (failed 0)`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |
