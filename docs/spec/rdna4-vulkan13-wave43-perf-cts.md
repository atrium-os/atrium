# RDNA4 Vulkan 1.3 Wave 43: 19 Device + 1 Instance Extensions (`84` Device / `6` Instance), `SPV_KHR_expect_assume`, `VK_KHR_maintenance6`, 10 CTS Failure Clusters (`800` Unseen CTS, `0` Failures, `7,029` Cumulative) & Full `15/15` RADV Sweep

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 43 expands promoted Vulkan 1.1/1.2/1.3 & KHR/EXT device extension coverage by **19 device extensions (`65 -> 84` under full RDNA4 capabilities)** plus **1 instance extension (`5 -> 6`)**, lowers `SPV_KHR_expect_assume`, implements `VK_KHR_maintenance6` entrypoints, `vkGetRenderAreaGranularity`, filterable blit formats, and multi-layer render-pass pre-clears, and resolves all **10 CTS failure clusters** (`32/800` initial failures -> `5/800` -> `1/800` -> **`0/800` failures**) on bare-metal R9700 silicon — while preserving the **full `15/15` RADV sweep** (`W1..W15`, `0` regressions), zero GPU VM faults, clean idle power-down (`IDLE_OK=1`), and **`+800` strictly unseen CTS cases (`wave43-cts.txt` -> `7,029` cumulative unique CTS cases, `0` failures)**:

1. **19 Wave 43 Device Extensions (`65 -> 84`) + 1 Instance Extension (`5 -> 6`):**
   - **Instance (`+1`, `5 -> 6`):** `VK_KHR_device_group_creation` (v1).
   - **Device (`+19`, `65 -> 84` under full RDNA4 caps):** `VK_KHR_get_memory_requirements2` (v1), `VK_KHR_dedicated_allocation` (v3), `VK_KHR_bind_memory2` (v1), `VK_KHR_descriptor_update_template` (v1), `VK_KHR_device_group` (v4), `VK_KHR_storage_buffer_storage_class` (v1), `VK_KHR_relaxed_block_layout` (v1), `VK_EXT_image_robustness` (v1), `VK_EXT_shader_demote_to_helper_invocation` (v1), `VK_EXT_pipeline_creation_feedback` (v1), `VK_EXT_tooling_info` (v1), `VK_EXT_memory_budget` (v1), `VK_KHR_shader_subgroup_uniform_control_flow` (v1), `VK_KHR_shader_expect_assume` (v1), `VK_KHR_maintenance6` (v1), `VK_KHR_global_priority` (v1), `VK_EXT_global_priority` (v2), `VK_EXT_global_priority_query` (v1), and `VK_KHR_shader_atomic_int64` (v1).
   - **Feature/Property Queries & Entrypoints (`atrium-vk-icd`, `atrium-spv-frontend`, `shader_validator`):** `SPV_KHR_expect_assume` (`ExpectAssumeKHR` capability, `AssumeTrueKHR` ignored, `ExpectKHR` lowered to its value), `VK_KHR_maintenance6` (`vkCmdBindDescriptorSets2KHR`, `vkCmdPushConstants2KHR`, `vkCmdPushDescriptorSet2KHR`, `vkCmdPushDescriptorSetWithTemplate2KHR` and core aliases), `vkGetRenderAreaGranularity` (`1x1`), `VK_EXT_memory_budget` heap budgets, `VK_KHR_global_priority` validation (`VK_ERROR_NOT_PERMITTED_KHR` when real-time requested unprivileged), filterable blit formats (`direct_wave_a.rs`), and multi-layer render-pass pre-clears (`apply_rp_pre_clears` over `rp_preclear_layer_range` + guarding `can_use_fast_rb_clear` on `array_layers > 1`).

2. **Ten Silicon-Verified CTS Remediation Clusters (`32/800 -> 5/800 -> 1/800 -> 0/800` Fail on `wave43-final-v5`):**
   - **Cluster 1 — Shared Buffer-Buffer Aliased Memory + `FillBuffer` Acquisition:** Replaced global backing exclusivity with `SharedBufferBacking` in `aqueduct-gpu-host` (`backend.rs`, `session.rs`) while keeping buffer-image disjointness; added missing `if comp_has_work { comp_blob.acquire_all(); }` before `comp_blob.dma_fill` in `FrameOp::FillBuffer` (`direct.rs`).
   - **Cluster 2 — Vulkan 1.0 `VK_DESCRIPTOR_TYPE_SAMPLER` Immutable Pre-Seeding:** Pre-seeded immutable sampler bindings on `vkAllocateDescriptorSets` in `atrium-vk-icd/src/lib.rs` (preserving `samplers` -> `descriptor_sets` lock order).
   - **Cluster 3 — `1D` / `1DArray` / `CubeArray` Images, `Grad`, `V_MAX_NUM_F32` Cube Slice Stride & GFX12 128 B Layered Linear Pitch:**
     - Plumbed `Sampled1D`/`Image1D`/`SampledCubeArray`/`ImageCubeArray` and `WireImageViewType::{Tex1D = 4, Tex1DArray = 5}` (`atrium-spv-ir`, `atrium-spv-frontend`, `atrium-gir`, `aqueduct-gpu`, `aqueduct-gpu-host`, `atrium-vk-icd`), added `SQ_RSRC_IMG_TYPE_1D_ARRAY = 12` and multi-mip `Tex1D`/`Tex1DArray` descriptor building (`atrium-rdna4-cmd`), accepted non-multiple-of-6 backing image layers for `Cube` views (`session.rs`), and allowed `VK_IMAGE_TYPE_1D` format queries/creation in `atrium-vk-icd`.
     - Fixed `CubeArray` slice addressing (`isel.rs`): replaced invalid `V_MAX_F32` with `V_MAX_NUM_F32(0, layer_vr)` and multiplied `V_RNDNE_F32` layer by `8.0f32` instead of `6.0f32` because GFX12 `DIM=3` (`SQ_RSRC_IMG_CUBE`) packs `face` in slice bits `[2:0]`.
     - Supported `ImageOperands::GRAD` on `OpImageSampleExplicitLod` / `OpImageSampleDrefExplicitLod` (`extract_image_operand_grad` + `resolve_explicit_lod_or_grad` synthesizing `0.0f32` LOD in `atrium-spv-frontend/src/functions.rs`).
     - Aligned `!is_color_att` layered/cube `compute_image_footprint` (`direct_wave_a.rs`) and `build_image_descriptor` (`atrium-rdna4-cmd/src/descriptors.rs`) to GFX12's implicit **128 B** row alignment (`GFX12_LINEAR_ROW_ALIGN_BYTES`) while keeping 256 B slice pitch and allowing 128 B explicit `pitch_bytes` on single-layer `Tex2D` slice views — fixing the final `dEQP-VK.robustness.image_robustness...cube_array.comp` failure.
   - **Cluster 4 — Multi-Layer `vkCmdClearAttachments`, MRT & Dynamic Rendering Attachment Slices:** Offset attachment views by `base_array_layer` and clamped by `layer_count` (`atrium-vk-icd`).
   - **Cluster 5 — `HelperInvocation`, `BitFieldInsert`/`Extract` & `F16` Transcendentals:** Implemented `BuiltIn HelperInvocation` (`S_AND_NOT1_B32` against `EXEC_LO`), coerced `BitField*` `off`/`count` operands to `U32` with `Op::IEq`/`Op::UGe` bounds guards, and widened/narrowed `F16` transcendentals cleanly in `atrium-spv-frontend`.
   - **Cluster 6 — Cross-Invocation Coherent Memory (`write_after_read.*`, `AtomicStore`, `scope: 2`, Barriers):** Lowered `S::AtomicStore` on 32-bit `ImageTexelPtr` to `Op::ImageAtomic{,Indexed}(AtomicOp::Exchange, ...)` and on `Buffer`/`PhysicalGlobal`/`Workgroup` (`I32|I64`) to `Op::Atomic(AtomicOp::Exchange, ...)` wrapped in `Op::MemoryBarrier` (`atrium-gir/src/build.rs`); emitted unconditional `S_WAIT_STORECNT`/`S_WAIT_LOADCNT` + `GLOBAL_WBINV(SCOPE=2)` and promoted `GLOBAL_LOAD`/`GLOBAL_STORE`/`IMAGE_LOAD` to `scope: 2` when `has_mem_barrier` is set (`atrium-rdna4-compiler/src/{isel.rs,emit.rs}`).
   - **Cluster 7 — Dynamic `TraceRay` `AccelTarget::DynamicVa`:** Added `AccelTarget::{Binding, DynamicVa}` across `atrium-gir` and `atrium-rdna4-compiler`.
   - **Cluster 8 — Large Function Scratch & Shader Entry State Caps:** Raised push-constant byte sizing, `MAX_FUNCTION_SCRATCH_BYTES = 32768` (`atrium-spv-frontend`), and `MAX_ENTRY_STATE_SLOT_DWORDS = 8192` / `MAX_ENTRY_STATE_TOTAL_DWORDS = 16384` (`atrium-rdna4-compiler`).
   - **Cluster 9 — `UINT` Compute MSAA Resolve & Linear Mip>0 Rebase:** Added `resolve_uint_kernel` and rebased linear mip > 0 subresources in `aqueduct-gpu-host`.
   - **Cluster 10 — SPIR-V `ExpectAssumeKHR` (`Atrium` ICD & Shader Compiler):** Allowed `ExpectAssumeKHR` in `shader_validator.rs` and `atrium-spv-frontend`.

---

## 2. Changes by Layer

Wave 43 introduces zero kernel changes (reusing the silicon-verified Wave 38 `atrium_gpu_amd.ko` / `atrium_gpu_amd_pci.ko` kmods):

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V IR (`atrium-spv-ir`) | `ImageDimensionality::{Dim1DArray, CubeArray}`, `BuiltinKind::HelperInvocation` | `atrium-spv-ir/src/lib.rs` |
| SPIR-V Frontend (`atrium-spv-frontend`) | `ExpectAssumeKHR`/`AssumeTrueKHR`/`ExpectKHR`, `Sampled1D`/`Image1D`/`SampledCubeArray`/`ImageCubeArray`, `HelperInvocation`, `BitField*` U32 coercion & bounds, `F16` transcendental widen/narrow, `ImageOperands::GRAD` helper, push-constant byte sizing & `32768` B scratch cap | `atrium-spv-frontend/src/{lib.rs,types.rs,interface.rs,functions.rs}`, `atrium-spv-frontend/tests/security_regressions.rs` |
| GIR (`atrium-gir`) | `Dim1DArray`/`CubeArray`, `Builtin::HelperInvocation`, `dim` on `ImageStore`/`ImageLoadIndexed`, `AccelTarget::{Binding, DynamicVa}`, `S::AtomicStore` -> `Exchange` swap + `MemoryBarrier` | `atrium-gir/src/{lib.rs,verify.rs,interp.rs,build.rs}`, `atrium-gir/tests/interp.rs` |
| RDNA4 Compiler (`atrium-rdna4-compiler`) | `CubeArray` (`V_MAX_NUM_F32`, `8.0f32` slice stride), `HelperInvocation` (`S_AND_NOT1_B32`), unconditional waits + `GLOBAL_WBINV(SCOPE=2)` & `has_mem_barrier -> scope: 2`, `DynamicVa` `TraceRay`, `8192`/`16384` entry-state caps | `atrium-rdna4-compiler/src/{isel.rs,emit.rs,rt.rs}`, `atrium-rdna4-compiler/tests/{bindless.rs,images_and_rt.rs,security_regressions.rs}` |
| RDNA4 Cmd (`atrium-rdna4-cmd`) | `SQ_RSRC_IMG_TYPE_1D_ARRAY = 12`, multi-mip `Tex1D`/`Tex1DArray`, GFX12 128 B implicit linear pitch for layered/cube & explicit `Tex2D` 128 B slice pitch + unit tests | `atrium-rdna4-cmd/src/descriptors.rs` |
| Aqueduct GPU Wire (`aqueduct-gpu`) | `WireImageViewType::{Tex1D = 4, Tex1DArray = 5}` | `aqueduct-gpu/src/payloads.rs` |
| Aqueduct GPU Host (`aqueduct-gpu-host`) | `ExpectAssumeKHR`, `SharedBufferBacking`, `resolve_uint_kernel`, `Tex1D`/`Tex1DArray`, `Cube` layer count, filterable blits, multi-layer RP pre-clears, `FillBuffer` `acquire_all()`, layered/cube 128 B linear alignment | `aqueduct-gpu-host/src/{backend.rs,session.rs,shader_validator.rs}`, `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a.rs,direct.rs}` |
| Vulkan ICD (`atrium-vk-icd`) | 19 device + 1 instance extensions (`84`/`6`), `maintenance6` entrypoints, `vkGetRenderAreaGranularity`, immutable sampler pre-seeding, `1D`/`1DArray`/`CubeArray`, attachment view `base_array_layer`/`layer_count` clamp | `atrium-vk-icd/src/lib.rs` |
| Docs | Wave 43 spec & `HANDOFF.md` Row 38 closeout | `docs/spec/rdna4-vulkan13-wave43-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification, Cross-Build & License Audit

All modified crates passed host tests and permissive license verification after their final edits:

- **License audit (`python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu aqueduct-gpu-host atrium-vk-icd`):**
  - **`8 lockfiles, 219 crate versions, 0 failing, 0 not checked`**
- **Host tests (after each crate's final edit, `0` failures):**
  - `atrium-spv-ir`: `0` lib = **`0 passed, 0 failed`**
  - `atrium-spv-frontend`: all unit + integration suites passed = **`0 failed`** (`security_regressions` `13 passed, 0 failed`)
  - `atrium-gir`: `0` lib + `51` across 13 integration suites = **`51 passed, 0 failed`** (`bindless` `3`, `desktop` `1`, `graphics` `6`, `i64_f16_msaa` `4`, `i8_i16_dot` `3`, `interp` `14`, `multiview_subpass` `3`, `passes` `4`, `security_regressions` `7`, `tier2` `2`, `tierb` `1`, `wave20a_subgroups` `2`, `wave20b_texel_buffers` `1`)
  - `atrium-rdna4-cmd`: `65` lib + `8` (`dispatch`) = **`73 passed, 0 failed`** (incl. `wave43_tex1d_multimip_and_tex1d_array_descriptors`, `wave43_layered_cube_and_2d_slice_accept_gfx12_128b_linear_pitch`)
  - `atrium-rdna4-compiler`: `14` lib + `124` across 15 integration suites = **`138 passed, 0 failed`**
  - `aqueduct-gpu`: passed (`0` failures)
  - `aqueduct-gpu-host` (`cargo test --lib -- --skip moltenvk::tests`): **`244 passed, 0 failed`**, `2` ignored, `10` filtered (`moltenvk::tests`)
  - `atrium-vk-icd` (`cargo test --lib`): **`98 passed, 0 failed`** + `check-icd-elf.sh` passed
- **Staged binary & guest kmod SHA-256s (`hostkey-r9700:/root/evidence/wave43-final-v5`):**
  - `atrium_gpu_amd_pci.ko`: `dec830dd0c74dd17eaa666aef7ccd91f0999a0f8a0d1cd8abeb2382ffc999b3f`
  - `atrium_gpu_amd.ko`: `6600524c411f06502d65e6369b9c1b71e3f3ae181b5a75e7dc6508596c882bc6`
  - `aqueduct-gpu-host`: `d0322cabaef4889b5bf5ff2c25150bcc1f91383edb2f789550a3db46c15807c6`
  - `libatrium_vk_icd.so`: `71562f107b98cd7e4bbb13215c1506e6ba33cb50093a9966e80f914ae8ac80c1`
  - `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`
  - `deqp-vk`: `d8886cf8dc9d48cff73203a1390a0cd4aaee7d358c8504b90c0cf9b62fe76453`

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave43-final-v5/`)

Atrium results from `hostkey-r9700:/root/evidence/wave43-final-v5/` (`bench-wave43-final-r{0..3}.log`, FreeBSD 16.0-CURRENT VFIO) compared against the paired Linux Mesa 26.3.1 RADV baseline (`wave36-final/radv-run1..3.log`). All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `15/15`, `0` regressions**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium Wave 43 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`49.90 us`** `[57.34, 49.90, 48.74]` (cold `46.98 us`) | **`0.517x`** (`1.94x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.70 us`** `[4.70, 4.72, 4.68]` (cold `4.70 us`, `7,169.75` GFLOP/s `r3`) | **`0.520x`** (`1.92x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`52.10 us`** `[52.16, 52.10, 52.00]` (cold `52.14 us`, `10,324.44` GFLOP/s `r3`) | **`0.628x`** (`1.59x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`164.28 us`** `[165.02, 164.28, 164.18]` (cold `164.06 us`) | **`0.898x`** (`1.11x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.76 us`** `[1.76, 1.76, 1.76]` (cold `1.74 us`, `9,309.09` Mrays/s) | **`0.419x`** (`2.39x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.38 us`** `[328.10, 328.38, 328.62]` (cold `327.34 us`, `613.09` GB/s `r2`) | **`0.980x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`62.08 us`** `[62.08, 62.02, 62.40]` (cold `62.00 us`, `16,108.2` FPS `r1`) | **`0.722x`** (`1.38x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.48 us`** `[13.40, 13.50, 13.48]` (cold `13.52 us`, `19,446.88` Mrays/s `r3`) | **`0.624x`** (`1.60x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.08 us`** `[13.08, 13.08, 13.12]` (cold `13.08 us`, `20,041.59` Mrays/s) | **`0.545x`** (`1.83x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.20 us`** `[16.12, 16.20, 16.24]` (cold `16.12 us`, `27,701.73` Mrays/s `r2`) | **`0.421x`** (`2.38x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.38 us`** `[16.38, 16.42, 16.38]` (cold `16.36 us`, `22,946.76` Mrays/s) | **`0.455x`** (`2.20x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.96 us`** `[61.96, 62.00, 61.96]` (cold `61.92 us`, `16,139.4` FPS) | **`0.986x`** (`1.01x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.16 us`** `[16.16, 16.16, 16.12]` (cold `16.14 us`, `16,221.78` Mrays/s) | **`0.482x`** (`2.08x` faster) |
| `W14_DYNAMIC_RENDERING_MRT` | `76.96 us` `[77.04, 76.96, 76.88]` | **`67.84 us`** `[67.84, 67.70, 67.84]` (cold `67.78 us`) | **`0.881x`** (`1.13x` faster) |
| `W15_COMPUTE_TO_GFX_SYNC2` | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.76 us`** `[12.68, 12.76, 12.80]` (cold `12.76 us`) | **`0.901x`** (`1.11x` faster) |

---

## 5. Vulkan CTS Coverage (`wave43-final-v5`, `0` Failures)

- **`wave43-cts.txt` (`800` strictly unseen CTS cases across 22 CTS suites -> `7,029` cumulative unique cases):**
  - **Total:** **`Passed: 207/800 (25.9%)`**, **`Failed: 0/800 (0.0%)`**, **`Not supported: 593/800 (74.1%)`**, `Warnings: 0/800 (0.0%)`, `Waived: 0/800 (0.0%)` (executed count reconciled = `800`).
  - **Cumulative R9700 total (`Waves 5–43`):** **`7,029` unique CTS cases** — **`3,195` Pass / `0` Fail / `3,860` NotSupported** across `7,055` case-runs.
  - **Per-suite breakdown (`cts-wave43-final.log`):**
    - `dEQP-VK.api`: `14` Pass, `0` Fail, `69` NotSupported (`83` cases)
    - `dEQP-VK.binding_model`: `12` Pass, `0` Fail, `23` NotSupported (`35` cases)
    - `dEQP-VK.compute`: `2` Pass, `0` Fail, `53` NotSupported (`55` cases)
    - `dEQP-VK.device_group`: `3` Pass, `0` Fail, `9` NotSupported (`12` cases)
    - `dEQP-VK.draw`: `23` Pass, `0` Fail, `22` NotSupported (`45` cases)
    - `dEQP-VK.dynamic_rendering`: `3` Pass, `0` Fail, `47` NotSupported (`50` cases)
    - `dEQP-VK.dynamic_state`: `5` Pass, `0` Fail, `35` NotSupported (`40` cases)
    - `dEQP-VK.memory`: `34` Pass, `0` Fail, `6` NotSupported (`40` cases)
    - `dEQP-VK.memory_model`: `20` Pass, `0` Fail, `10` NotSupported (`30` cases)
    - `dEQP-VK.multiview`: `14` Pass, `0` Fail, `11` NotSupported (`25` cases)
    - `dEQP-VK.pipeline`: `12` Pass, `0` Fail, `98` NotSupported (`110` cases)
    - `dEQP-VK.query_pool`: `1` Pass, `0` Fail, `19` NotSupported (`20` cases)
    - `dEQP-VK.rasterization`: `0` Pass, `0` Fail, `20` NotSupported (`20` cases)
    - `dEQP-VK.ray_query`: `15` Pass, `0` Fail, `25` NotSupported (`40` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `19` Pass, `0` Fail, `21` NotSupported (`40` cases)
    - `dEQP-VK.renderpass2`: `7` Pass, `0` Fail, `28` NotSupported (`35` cases)
    - `dEQP-VK.robustness`: `1` Pass, `0` Fail, `19` NotSupported (`20` cases)
    - `dEQP-VK.spirv_assembly`: `6` Pass, `0` Fail, `14` NotSupported (`20` cases)
    - `dEQP-VK.ssbo`: `12` Pass, `0` Fail, `3` NotSupported (`15` cases)
    - `dEQP-VK.subgroups`: `4` Pass, `0` Fail, `21` NotSupported (`25` cases)
    - `dEQP-VK.synchronization`: `0` Pass, `0` Fail, `20` NotSupported (`20` cases)
    - `dEQP-VK.synchronization2`: `0` Pass, `0` Fail, `20` NotSupported (`20` cases)
- **Hardware health:** `VM_FAULTS=0`, `IDLE_OK=1` (`IDLE_SAMPLE #3`: `holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=12`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`, `KEEP_VFIO=1`.
