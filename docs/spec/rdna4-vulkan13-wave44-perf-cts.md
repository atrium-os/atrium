# RDNA4 Vulkan 1.3 — Wave 44: 100 Device & 9 Instance Extensions, CTS Remediation Clusters 1–6, `15/15` RADV Sweep & `+800` Unseen CTS (`7,829` Cumulative)

**Status:** **COMPLETE** on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`) in FreeBSD `amd64` under Vaahana (`KEEP_VFIO=1`), with full `15/15` RADV sweep (`W1..W15` all `< 1.0x`), `205/800` Pass / `0` Fail / `595` NotSupported across `800` strictly unseen CTS cases (`7,829` cumulative unique CTS cases across Waves 5–44 with `0` failures), `VM_FAULTS=0`, `IDLE_OK=1`, and `FINAL_RC=0`.

## Scope & Implemented Changes

### 1. Vulkan Extensions (`6 -> 9` Instance, `84 -> 100` Device)

- **3 new instance extensions (`atrium-vk-icd/src/lib.rs`):**
  - `VK_KHR_external_memory_capabilities` (v1)
  - `VK_KHR_external_semaphore_capabilities` (v1)
  - `VK_KHR_external_fence_capabilities` (v1)
- **16 new device extensions under full RDNA4 caps (`atrium-vk-icd/src/lib.rs`):**
  - `VK_KHR_shader_subgroup_rotate` (v2)
  - `VK_KHR_shader_float_controls2` (v1)
  - `VK_KHR_shader_maximal_reconvergence` (v1)
  - `VK_EXT_shader_atomic_float` (v1)
  - `VK_EXT_shader_atomic_float2` (v1)
  - `VK_EXT_texel_buffer_alignment` (v1)
  - `VK_EXT_separate_stencil_usage` (v1)
  - `VK_EXT_depth_range_unrestricted` (v1)
  - `VK_EXT_shader_module_identifier` (v1)
  - `VK_KHR_calibrated_timestamps` (v1)
  - `VK_EXT_calibrated_timestamps` (v2)
  - `VK_EXT_pipeline_robustness` (v1)
  - `VK_EXT_memory_priority` (v1)
  - `VK_EXT_pageable_device_local_memory` (v1)
  - `VK_EXT_attachment_feedback_loop_layout` (v1)
  - `VK_EXT_depth_bias_control` (v1)

### 2. Compiler, Cmd, IPC & Host Plumbing Across 8 Crates

- **`atrium-spv-ir/src/lib.rs` & `atrium-spv-frontend/src/{lib.rs,functions.rs}`:**
  - Allowed `GroupNonUniformRotateKHR`, `FloatControls2`, `AtomicFloat32AddEXT`, and `AtomicFloat32MinMaxEXT`.
  - Added `AtomicFAdd`/`AtomicFMin`/`AtomicFMax`, `IndexedAtomicOp::{FAdd, FMin, FMax}`, and `SubgroupOp::Rotate` lowering.
- **`atrium-gir/src/{lib.rs,verify.rs,build.rs,interp.rs}`:**
  - Added `AtomicOp::{FAdd, FMin, FMax}` and `SubgroupOp::Rotate`; mapped float32 `AtomicStore` to `Exchange`; added verifier and interpreter support.
- **`atrium-rdna4-compiler/src/{lib.rs,isel.rs}`:**
  - Lowered `SubgroupOp::Rotate` (`DS_BPERMUTE_B32`) and LDS/global float32 atomics (`DS_{ADD,MIN_NUM,MAX_NUM}{,_RTN}_F32`, `GLOBAL_ATOMIC_{ADD,MIN_NUM,MAX_NUM}_F32`), rejecting unsupported float image atomics.
  - Added `Options::robust_buffer_access` (`abi.buffer_sizes = true`, SMEM disabled on `Space::Buffer`, `emit_buffer_bounds_mask` via `V_ADD_NC_U32`/`V_CMP_LT_U32`/`V_CMP_GE_U32`/`S_AND_B32`, pre-zeroing, per-dword `GLOBAL_LOAD_B32`, and `S_AND_SAVEEXEC_B32`/`S_MOV_B32 EXEC_LO` store guarding).
- **`atrium-rdna4-cmd/src/graphics.rs` & `aqueduct-gpu/src/pipeline.rs`:**
  - Added `DepthBiasRepresentation` (`LeastRepresentableValueFormat`, `LeastRepresentableValueForceUnorm`, `Float`), `DepthBiasState.{representation, exact}`, `emit_depth_bias`, and `Tier2RasterState.{depth_bias_representation, depth_bias_exact}`.
  - Added `robust_buffer_access: bool` to `Tier2ComputeStateBlob` and `Tier2PipelineStateBlob`.
- **`aqueduct-gpu-host/src/{shader_validator.rs,session.rs}`, `src/tier3_rdna4/{direct_wave_a.rs,direct.rs}` & `atrium-vk-icd/src/lib.rs`:**
  - Allowed Wave 44 SPIR-V capabilities, extended `FrameOp::SetDepthBias` (12/16-byte) and `depth_bias_from_raster`, parsed `VK_EXT_depth_bias_control`, and added Wave 44 features/properties/entrypoints and validation rules.

### 3. CTS Remediation Clusters (`wave44-final-v1 -> v2 -> v3`)

- **Cluster 1 — Suballocated Aliased Image Binding (`aliasing.suballocated.image_8_33`):**
  - Removed `!self.table.image_in_region` restriction in `aqueduct-gpu-host/src/session.rs`.
  - Wrapped `DirectTarget` primary BO in `TargetBoStorage` (`Arc<Mutex<TargetBoStorage>>` + `DirectState::shared_target_bos` keyed by `(backing_region, region_offset)`).
  - Updated `vkBindBufferMemory2` / `vkBindImageMemory2` in `atrium-vk-icd/src/lib.rs` to walk `pNext` for `VK_STRUCTURE_TYPE_BIND_MEMORY_STATUS_KHR` and write per-bind `VkResult`.
- **Cluster 2 — Single-Layer Dynamic Rendering Clear & Shader Module Identifier Lookup:**
  - Added `single_layer_clear` (`flags & 0x2000`, set when `view_mask == 0` in `vkCmdBeginRendering`) across `ParsedBeginRenderPass`, `ActiveRenderPass`, and `rp_preclear_layer_range`.
  - Added `AtriumDevice::shader_modules_by_id` (capped at `2048`), `extract_stage_module_identifier`, `resolve_stage_shader_module` lookup by ID after `vkDestroyShaderModule`, and `VK_PIPELINE_CREATE_FAIL_ON_PIPELINE_COMPILE_REQUIRED_BIT` handling for unknown IDs.
- **Cluster 3 — Opaque Capture Address Entrypoints:**
  - Added and wired `vkGetBufferOpaqueCaptureAddress{,KHR}` and `vkGetDeviceMemoryOpaqueCaptureAddress{,KHR}` in `atrium-vk-icd/src/lib.rs` (fixed `SIGSEGV`).
- **Cluster 4 — Pipeline & Device `robustBufferAccess` Plumbing:**
  - Extracted device-level and `VK_EXT_pipeline_robustness` `robustBufferAccess` in `atrium-vk-icd/src/lib.rs` and plumbed `CompilerOptions::robust_buffer_access` into VS (`graphics-vs-v9`), FS (`graphics-fs-v14`), and CS (`compute-v11`) caches in `aqueduct-gpu-host/src/tier3_rdna4/direct.rs`.

## Host Verification & License Audit

- `atrium-spv-ir`: `cargo test` (`0 passed; 0 failed`)
- `atrium-spv-frontend`: `cargo test` (`20` lib + `56` across 15 integration suites = `76 passed; 0 failed`, incl. `security_regressions` `14 passed`)
- `atrium-gir`: `cargo test` (`0` lib + `52` across 13 integration suites = `52 passed; 0 failed`, incl. `interp` `15 passed`)
- `atrium-rdna4-cmd`: `cargo test` (`66` lib + `8` dispatch = `74 passed; 0 failed`)
- `atrium-rdna4-compiler`: `cargo test` (`14` lib + `126` across 15 integration suites = `140 passed; 0 failed`)
- `aqueduct-gpu`: `cargo test --lib` (`44 passed; 0 failed`)
- `aqueduct-gpu-host`: `cargo test --lib -- --skip moltenvk::tests` (`244 passed; 0 failed; 2 ignored; 10 filtered`)
- `atrium-vk-icd`: `cargo test --lib` (`99 passed; 0 failed`)
- `python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu aqueduct-gpu-host atrium-vk-icd`:
  - `8` lockfiles, `219` crate versions, `0` failing, `0` not checked.

## Bare-Metal R9700 Verification (`hostkey-r9700:/root/evidence/wave44-final-v3/`)

### Guest Binaries & Kernel Modules (`SHA-256`)

- `atrium_gpu_amd_pci.ko`: `dec830dd0c74dd17eaa666aef7ccd91f0999a0f8a0d1cd8abeb2382ffc999b3f`
- `atrium_gpu_amd.ko`: `6600524c411f06502d65e6369b9c1b71e3f3ae181b5a75e7dc6508596c882bc6`
- `aqueduct-gpu-host`: `bc4559a1aa007be3a0e7cedd073da0f0635a88c6c05a3e85bce1ae9f54c2e53e`
- `libatrium_vk_icd.so`: `4b306e9f5a230fd1e7dc5015a17d0fe39f3038478ab29504007f852fd4ba2975` (`scripts/vaahana-amd64-dev/vulkan/check-icd-elf.sh` exit `0`)
- `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`
- `deqp-vk`: `d8886cf8dc9d48cff73203a1390a0cd4aaee7d358c8504b90c0cf9b62fe76453`

### Performance Parity vs RADV (`15/15` Wins)

Medians across `r=1..3` (`/root/evidence/wave44-final-v3/bench-wave44-final-r{1,2,3}.log`, with `r=0` cold pass also `ALL_PASS`) compared to paired Linux RADV (`hostkey-r9700:/root/evidence/wave36-final/radv-run{1,2,3}.log`):

| Workload | Atrium r=0 | Atrium r=1..3 (us) | Atrium med (us) | RADV med (us) | Ratio (Atrium/RADV) |
| --- | ---: | --- | ---: | ---: | ---: |
| `W1_CALIBRATION` | 52.36 | 55.46, 55.58, 55.54 | 55.54 | 96.56 | **0.575x** |
| `W2_COMPUTE` | 4.64 | 4.68, 4.72, 4.68 | 4.68 | 9.04 | **0.518x** |
| `W3_GRAPHICS` | 164.00 | 164.48, 164.28, 165.52 | 164.48 | 182.96 | **0.899x** |
| `W4_RT_RAY_QUERY` | 1.76 | 1.76, 1.76, 1.76 | 1.76 | 4.20 | **0.419x** |
| `W5_SUSTAINED_COMPUTE` | 52.12 | 52.12, 65.40, 65.56 | 65.40 | 82.92 | **0.789x** |
| `W6_VRAM_BW` | 327.28 | 328.16, 328.50, 328.62 | 328.50 | 335.02 | **0.981x** |
| `W7_MULTI_DRAW_1080P` | 62.00 | 61.98, 62.00, 62.00 | 62.00 | 85.94 | **0.721x** |
| `W8_RT_HEAVY` | 13.48 | 13.40, 13.40, 13.52 | 13.40 | 21.60 | **0.620x** |
| `W9_RT_PIPELINE` | 13.12 | 13.06, 13.12, 13.12 | 13.12 | 24.00 | **0.547x** |
| `W10_RT_MULTIBOUNCE` | 16.18 | 16.24, 16.12, 16.20 | 16.20 | 38.52 | **0.421x** |
| `W11_RT_MULTI_HITGROUP` | 16.42 | 16.32, 16.32, 16.34 | 16.32 | 35.98 | **0.454x** |
| `W12_INDIRECT_DRAW_1080P` | 61.90 | 61.96, 62.04, 62.16 | 62.04 | 62.84 | **0.987x** |
| `W13_RT_INSTANCED_TRANSFORMS` | 16.12 | 16.12, 16.16, 16.16 | 16.16 | 33.56 | **0.482x** |
| `W14_DYNAMIC_RENDERING_MRT` | 67.68 | 67.72, 67.82, 67.76 | 67.76 | 76.96 | **0.880x** |
| `W15_COMPUTE_TO_GFX_SYNC2` | 12.80 | 12.68, 12.76, 12.80 | 12.76 | 14.16 | **0.901x** |

### CTS Unseen Sweep (`/root/vk-cts/out/wave44-cts.txt`)

- **Run totals (`cts-wave44-final.log`):** `205/800` Pass (`25.6%`), `0/800` Fail (`0.0%`), `595/800` NotSupported (`74.4%`), `0` Warnings, `0` Waived.
- **Overlap vs prior 7,029 unique cases (Waves 5–43):** `0` -> **`7,829` cumulative unique CTS cases (`3,400` cumulative Pass, `0` Fail)**.
- **Per-suite breakdown (`800` total):**
  - `dEQP-VK.api`: `21` Pass, `0` Fail, `53` NotSupported (`74` cases)
  - `dEQP-VK.binding_model`: `12` Pass, `0` Fail, `23` NotSupported (`35` cases)
  - `dEQP-VK.compute`: `0` Pass, `0` Fail, `45` NotSupported (`45` cases)
  - `dEQP-VK.draw`: `12` Pass, `0` Fail, `28` NotSupported (`40` cases)
  - `dEQP-VK.dynamic_rendering`: `5` Pass, `0` Fail, `35` NotSupported (`40` cases)
  - `dEQP-VK.dynamic_state`: `2` Pass, `0` Fail, `28` NotSupported (`30` cases)
  - `dEQP-VK.image`: `0` Pass, `0` Fail, `21` NotSupported (`21` cases)
  - `dEQP-VK.memory`: `29` Pass, `0` Fail, `17` NotSupported (`46` cases)
  - `dEQP-VK.memory_model`: `20` Pass, `0` Fail, `5` NotSupported (`25` cases)
  - `dEQP-VK.pipeline`: `24` Pass, `0` Fail, `122` NotSupported (`146` cases)
  - `dEQP-VK.rasterization`: `24` Pass, `0` Fail, `19` NotSupported (`43` cases)
  - `dEQP-VK.ray_query`: `6` Pass, `0` Fail, `19` NotSupported (`25` cases)
  - `dEQP-VK.ray_tracing_pipeline`: `11` Pass, `0` Fail, `14` NotSupported (`25` cases)
  - `dEQP-VK.reconvergence`: `0` Pass, `0` Fail, `25` NotSupported (`25` cases)
  - `dEQP-VK.renderpass2`: `5` Pass, `0` Fail, `20` NotSupported (`25` cases)
  - `dEQP-VK.robustness`: `4` Pass, `0` Fail, `36` NotSupported (`40` cases)
  - `dEQP-VK.spirv_assembly`: `7` Pass, `0` Fail, `43` NotSupported (`50` cases)
  - `dEQP-VK.ssbo`: `14` Pass, `0` Fail, `1` NotSupported (`15` cases)
  - `dEQP-VK.subgroups`: `9` Pass, `0` Fail, `23` NotSupported (`32` cases)
  - `dEQP-VK.wsi`: `0` Pass, `0` Fail, `18` NotSupported (`18` cases)
- **Hardware health:** `VM_FAULTS=0`, `IDLE_OK=1` (`IDLE_SAMPLE #2`: `holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=12`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`, `KEEP_VFIO=1`.
