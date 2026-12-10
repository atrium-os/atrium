# RDNA4 Vulkan 1.3 Wave 39: `VK_EXT_multi_draw`, `VK_KHR_workgroup_memory_explicit_layout`, `VK_KHR/EXT_vertex_attribute_divisor`, `VK_EXT_dynamic_rendering_unused_attachments`, `15/15` RADV Sweep & `+400` Unseen CTS (`5,029` Cumulative, `0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 39 expands Vulkan 1.3 extension coverage across four widely used graphics and compute extensions while preserving the **full `15/15` RADV sweep** across every paired workload (`W1..W15`, `0` regressions), zero GPU VM faults, clean idle power-down (`IDLE_OK=1`), and zero failures across **`+400` strictly unseen zero-overlap CTS cases (`wave39-cts.txt` -> `5,029` cumulative unique CTS cases, `0` failures)**:

1. **`VK_EXT_multi_draw` (v1):**
   - Advertised device extension + `PhysicalDeviceMultiDrawFeaturesEXT` + `PhysicalDeviceMultiDrawPropertiesEXT` (`maxMultiDrawCount = 4096`) and resolved `vkCmdDrawMultiEXT` / `vkCmdDrawMultiIndexedEXT` entry points in `atrium-vk-icd`.
   - Added `FrameOp::DrawMulti` (`0x0046`), `FrameOp::DrawMultiIndexed` (`0x0047`), `MAX_MULTI_DRAW_COUNT`, `MultiDrawItem`, `MultiDrawIndexedItem`, `DrawMultiCmd`, and `DrawMultiIndexedCmd` in `aqueduct-gpu`, `draw_with_id` / `draw_indexed_with_id` with `last_draw_id` SGPR deduplication in `atrium-rdna4-cmd/src/graphics.rs`, and direct/software replay support in `aqueduct-gpu-host`.

2. **`VK_KHR_workgroup_memory_explicit_layout` (v1):**
   - Advertised device extension + `PhysicalDeviceWorkgroupMemoryExplicitLayoutFeaturesKHR` (`workgroupMemoryExplicitLayout`, `workgroupMemoryExplicitLayoutScalarBlockLayout`, `workgroupMemoryExplicitLayout8BitAccess`, `workgroupMemoryExplicitLayout16BitAccess`) in `atrium-vk-icd`.
   - Added `Capability::{WorkgroupMemoryExplicitLayoutKHR,WorkgroupMemoryExplicitLayout8BitAccessKHR,WorkgroupMemoryExplicitLayout16BitAccessKHR}`, aliased `Block`-decorated Workgroup variables at LDS offset `0` with explicit `Offset`/`MatrixStride` member sizing and deterministic `Block`-first variable sorting in `atrium-spv-frontend/src/{lib.rs,interface.rs}`, and 4B-safe `DS_LOAD`/`DS_STORE` chunking for unaligned/dynamic LDS offsets in `atrium-rdna4-compiler`.

3. **`VK_KHR_vertex_attribute_divisor` (v1) + `VK_EXT_vertex_attribute_divisor` (v3):**
   - Advertised both extensions and their feature/property structs (`maxVertexAttribDivisor = u32::MAX`, `supportsNonZeroFirstInstance = TRUE`) in `atrium-vk-icd`, propagated `binding_divisors` cleanly through `Tier2PipelineStateBlob` (`#[serde(default)]`) and `atrium-rdna4-compiler/src/vertex_fetch.rs` (`divisor` `0`, `1`, powers of 2, general integer division, non-zero `firstInstance`, and overflow bounds guards), and included divisors in `isa_cache.rs` keys.

4. **`VK_EXT_dynamic_rendering_unused_attachments` (v1):**
   - Advertised device extension and `PhysicalDeviceDynamicRenderingUnusedAttachmentsFeaturesEXT`, allowed `VK_FORMAT_UNDEFINED` masking in `VkPipelineRenderingCreateInfo` (`depth_attachment_unused`, `stencil_attachment_unused`), and guarded null `pStencilAttachment->imageView` in `atrium-vk-icd`.
   - Fixed GFX12 sparse attachment hole routing uncovered by CTS multiview tests: compacting active color attachments densely (`compute_mrt_remap`, `compact_blend_attachments`, `Options::mrt_remap: [u8; 4]` in `atrium-rdna4-compiler`, `graphics-fs-v12` FS variant cache key) prevents sparse `ColorFormat::Unused` holes from misrouting MRT exports onto earlier `CB_COLOR` slots while adding zero overhead on dense render passes (`W1..W15`).

5. **Real CTS-Uncovered Compiler & Frontend Fixes (`wave39-final`, `0/400` Fail):**
   - **Large `Space::Private` slots & non-panicking branch patching (`subgroupbroadcast_u64vec3`):** Moved `Space::Private` slots exceeding `PRIV_VGPR_MAX_DWORDS = 64` dwords to per-lane hardware scratch (`priv_scratch`) with compact prologue zero-init loop, bounds-clamped `SCRATCH_LOAD_B32`/`SCRATCH_STORE_B32`, `has_dyn_scratch_store` hazard wait in `emit.rs`, and non-panicking `Asm::patch_branch` / `emit::emit -> Result`.
   - **Vector-width `GLSL.std.450` integer min/max/clamp compares (`subgroupmax_i64vec3`):** Added `push_bool_like(&result_ty, ...)` in `atrium-spv-frontend/src/functions.rs` returning `Type::Vec{2,3,4}(VecElement::U32)` (`bvecN` per `types.rs`) for `UMin(38)`, `SMin(39)`, `UMax(41)`, `SMax(42)`, `UClamp(44)`, and `SClamp(45)` instead of scalar `Type::Bool` (which previously compared only lane 0 `.x` across vector operands such as `i64vec3`), and bumped `CACHE_VERSION_TAG` to `b"atrium-rdna4-isa-w39-v3"`.

---

## 2. Changes by Layer

Wave 39 introduces zero kernel changes (reusing the silicon-verified Wave 38 `atrium_gpu_amd.ko` / `atrium_gpu_amd_pci.ko` kmods):

| Layer | Key Changes | Files |
|---|---|---|
| IPC Wire (`aqueduct-gpu`) | `FrameOp::DrawMulti` (`0x0046`), `FrameOp::DrawMultiIndexed` (`0x0047`), `MAX_MULTI_DRAW_COUNT`, `MultiDraw*Item`, `DrawMulti*Cmd`, `Tier2PipelineStateBlob` divisor & unused-depth/stencil fields | `aqueduct-gpu/src/{opcodes.rs,frame.rs,pipeline.rs,lib.rs}` |
| RDNA4 Cmd (`atrium-rdna4-cmd`) | `last_draw_id: Option<u32>`, `draw_with_id` / `draw_indexed_with_id` (`gl_DrawID` SGPR update & dedup) + unit test | `atrium-rdna4-cmd/src/graphics.rs` |
| SPIR-V Frontend (`atrium-spv-frontend`) | `WorkgroupMemoryExplicitLayout*KHR` caps, aliased `Block` LDS offset `0`, deterministic `Block`-first sorting, `push_bool_like` vector `bvecN` compares for `UMin/SMin/UMax/SMax/UClamp/SClamp` + unit tests | `atrium-spv-frontend/src/{lib.rs,interface.rs,functions.rs}` |
| RDNA4 Compiler (`atrium-rdna4-compiler`) | 4B-safe LDS chunking, vertex `divisor`, `priv_scratch` (`PRIV_VGPR_MAX_DWORDS = 64`), `has_dyn_scratch_store`, non-panicking `patch_branch`/`emit`, `Options::mrt_remap` + `i64vec3` `SMax` & divisor/LDS/MRT regression tests | `atrium-rdna4-compiler/src/{asm.rs,emit.rs,lib.rs,isel.rs,vertex_fetch.rs}`, `atrium-rdna4-compiler/tests/{graphics_ext.rs,security_regressions.rs,vertex_fetch.rs}` |
| Aqueduct GPU Host (`aqueduct-gpu-host`) | `CACHE_VERSION_TAG = "atrium-rdna4-isa-w39-v3"`, divisor ABI/cache keys, `DrawMulti`/`DrawMultiIndexed` replay, dense active-MRT compaction (`compute_mrt_remap`, `compact_blend_attachments`, `graphics-fs-v12`), software renderer `multi_draw` | `aqueduct-gpu-host/src/tier3_rdna4/{isa_cache.rs,direct_wave_a.rs,direct.rs}`, `aqueduct-gpu-host/src/software/renderer.rs`, `aqueduct-gpu-host/src/bin/rdna4_vulkan_rt_gate.rs` |
| Vulkan ICD (`atrium-vk-icd`) | Advertised 4 extensions + features/properties/entrypoints, `vkCmdDrawMulti{,Indexed}EXT`, PRCI `VK_FORMAT_UNDEFINED` masking, null `pStencilAttachment->imageView` guard, divisor validation + unit tests | `atrium-vk-icd/src/lib.rs` |
| Docs | Wave 39 spec & `HANDOFF.md` Row 38 closeout | `docs/spec/rdna4-vulkan13-wave39-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification, Cross-Build & License Audit

All six modified crates passed host tests and permissive license verification after final edits:

- **License audit (`python3 scripts/licence-audit.py aqueduct-gpu atrium-spv-frontend atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host atrium-vk-icd`):**
  - **`6 lockfiles, 165 crate versions, 0 failing, 0 not checked`**
- **Host tests (after final edits, `0` failures):**
  - `aqueduct-gpu`: `41` lib + `28` (`payloads_wire`) = **`69 passed, 0 failed`**
  - `atrium-rdna4-cmd`: `60` lib + `8` (`dispatch`) = **`68 passed, 0 failed`**
  - `atrium-spv-frontend`: `18` lib + `54` across 15 integration suites = **`72 passed, 0 failed`** (incl. `explicit_workgroup_block_vars_alias_at_zero_with_explicit_offsets` and `glsl_vector_smax_and_sclamp_emit_vector_bool_select_cond`)
  - `atrium-rdna4-compiler`: `14` lib + `119` across 15 integration suites = **`133 passed, 0 failed`** (incl. `wave39_lds_scalar_block_unaligned_and_vertex_divisors`, `large_private_array_uses_scratch_and_compacts_sparse_mrt_exports`, `branch_out_of_range_returns_err_instead_of_panicking`, and `wave39_i64vec3_smax_compares_all_three_lanes`)
  - `aqueduct-gpu-host` (`cargo test --lib -- --skip moltenvk::tests`): **`240 passed, 0 failed`**, `2` ignored, `10` filtered (`moltenvk::tests`)
  - `atrium-vk-icd` (`cargo test --lib`): **`94 passed, 0 failed`** (incl. `wave39_extensions_features_properties_multi_draw_divisor_and_unused_attachments`)
- **Staged binary & reused Wave 38 kmod SHA-256s (`hostkey-r9700` `wave39-final`, `check-icd-elf.sh` exit `0`):**
  - `atrium_gpu_amd_pci.ko`: `b87a0f6fee3264aa7bfc8975001102a1a6495600f780b3e47c0a40ad53f88987`
  - `atrium_gpu_amd.ko`: `e256e427dc344f26961d31ac902225afabbdcc8bfb58bd937be2cdab8ed2a3bd`
  - `aqueduct-gpu-host`: `71d5f1e772b6f36149726bef3bea692d5581b61a9d47956ef60f2014eb9f05fc`
  - `libatrium_vk_icd.so`: `c20390c5dded15dbeec76d0100722343b5c4298a999307ffdc0159c6b27fb98f`
  - `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave39-final/`)

Atrium results from `hostkey-r9700:/root/evidence/wave39-final/` (`bench-wave39-final-r{0..3}.log`, FreeBSD 16.0-CURRENT VFIO) compared against the paired Linux Mesa 26.3.1 RADV baseline (`wave36-final/radv-run1..3.log`). All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `15/15`, `0` regressions**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium Wave 39 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`57.22 us`** `[60.22, 57.06, 57.22]` (cold `47.54 us`) | **`0.593x`** (`1.69x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.68 us`** `[4.68, 4.64, 4.72]` (cold `4.68 us`, `7,169.75` GFLOP/s) | **`0.518x`** (`1.93x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`65.34 us`** `[52.36, 65.36, 65.34]` (cold `52.04 us`, `8,216.57` GFLOP/s) | **`0.788x`** (`1.27x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`164.76 us`** `[164.76, 164.82, 164.12]` (cold `164.40 us`) | **`0.901x`** (`1.11x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.76 us`** `[1.76, 1.76, 1.76]` (cold `1.76 us`, `9,309.09` Mrays/s) | **`0.419x`** (`2.39x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.58 us`** `[328.34, 328.76, 328.58]` (cold `327.24 us`, `612.72` GB/s) | **`0.981x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`61.28 us`** `[61.28, 61.32, 61.24]` (cold `61.22 us`, `16,318.5` FPS) | **`0.713x`** (`1.40x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.40 us`** `[13.40, 13.52, 13.40]` (cold `13.52 us`, `19,562.99` Mrays/s) | **`0.620x`** (`1.61x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.12 us`** `[13.10, 13.16, 13.12]` (cold `13.08 us`, `19,980.49` Mrays/s) | **`0.547x`** (`1.83x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.12 us`** `[16.10, 16.12, 16.24]` (cold `16.24 us`, `27,839.21` Mrays/s) | **`0.418x`** (`2.39x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.36 us`** `[16.36, 16.36, 16.36]` (cold `16.36 us`, `22,974.82` Mrays/s) | **`0.455x`** (`2.20x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.32 us`** `[61.32, 61.28, 61.32]` (cold `61.24 us`, `16,307.9` FPS) | **`0.976x`** (`1.02x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.10 us`** `[16.10, 16.12, 16.08]` (cold `16.12 us`, `16,282.24` Mrays/s) | **`0.480x`** (`2.08x` faster) |
| **`W14_DYNAMIC_RENDERING_MRT`** | `76.96 us` `[77.04, 76.96, 76.88]` | **`67.24 us`** `[67.24, 67.24, 67.24]` (cold `67.32 us`) | **`0.874x`** (`1.145x` / `-9.72 us` faster) |
| `W15_COMPUTE_TO_GFX_SYNC2` | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.76 us`** `[12.76, 12.76, 12.72]` (cold `12.72 us`) | **`0.901x`** (`1.11x` faster) |

---

## 5. Vulkan CTS Coverage (`wave39-final`, `0` Failures)

- **`wave39-cts.txt` (`400` strictly unseen zero-overlap unique cases against `4,629` prior unique cases -> `5,029` cumulative unique cases):**
  - **Total:** **`Passed: 79/400 (19.8%)`**, **`Failed: 0/400 (0.0%)`**, **`Not supported: 321/400 (80.2%)`**, `Warnings: 0/400 (0.0%)`, `Waived: 0/400 (0.0%)` (executed count reconciled = `400`).
  - **Cumulative R9700 total (`Waves 5–39`):** **`5,029` unique CTS cases** — **`2,770` Pass / `0` Fail / `2,285` NotSupported** across `5,055` case-runs.
  - **Per-suite breakdown (`cts-wave39-final.qpa`):**
    - `dEQP-VK.api`: `4` Pass, `0` Fail, `0` NotSupported (`4` cases)
    - `dEQP-VK.compute`: `1` Pass, `0` Fail, `88` NotSupported (`89` cases)
    - `dEQP-VK.draw`: `34` Pass, `0` Fail, `87` NotSupported (`121` cases)
    - `dEQP-VK.dynamic_rendering`: `13` Pass, `0` Fail, `50` NotSupported (`63` cases)
    - `dEQP-VK.pipeline`: `0` Pass, `0` Fail, `5` NotSupported (`5` cases)
    - `dEQP-VK.rasterization`: `0` Pass, `0` Fail, `7` NotSupported (`7` cases)
    - `dEQP-VK.ray_query`: `8` Pass, `0` Fail, `12` NotSupported (`20` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `7` Pass, `0` Fail, `8` NotSupported (`15` cases)
    - `dEQP-VK.renderpass`: `1` Pass, `0` Fail, `0` NotSupported (`1` case)
    - `dEQP-VK.renderpass2`: `5` Pass, `0` Fail, `20` NotSupported (`25` cases)
    - `dEQP-VK.subgroups`: `5` Pass, `0` Fail, `25` NotSupported (`30` cases)
    - `dEQP-VK.synchronization`: `1` Pass, `0` Fail, `19` NotSupported (`20` cases)
- **Hardware health:** `VM_FAULTS=0`, `IDLE_OK=1` (`holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=13`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`, `KEEP_VFIO=1`.
