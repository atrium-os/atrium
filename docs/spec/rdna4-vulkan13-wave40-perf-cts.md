# RDNA4 Vulkan 1.3 Wave 40: `VK_KHR/EXT_load_store_op_none`, `VK_KHR/EXT_index_type_uint8`, `VK_EXT_color_write_enable`, `VK_EXT_vertex_input_dynamic_state`, Graphics Spec Constants, Mandatory Vertex Formats & Matrix Inputs, `15/15` RADV Sweep & `+400` Unseen CTS (`5,429` Cumulative, `0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 40 adds six high-leverage Vulkan 1.3 device extensions and resolves three real CTS gaps exposed on silicon, while preserving the **full `15/15` RADV sweep** (`W1..W15`, `0` regressions), zero GPU VM faults, clean idle power-down (`IDLE_OK=1`), and zero failures across **`+400` strictly unseen zero-overlap CTS cases (`wave40-cts.txt` -> `5,429` cumulative unique CTS cases, `0` failures)**:

1. **`VK_KHR_load_store_op_none` (v1) + `VK_EXT_load_store_op_none` (v1):**
   - Advertised both device extensions in `atrium-vk-icd` and updated `load_op_preserves` across all 7 color/depth/stencil load-op checks in `vkCmdBeginRenderPass`, `vkCmdBeginRenderPass2`, `vkCmdBeginRenderPass2KHR`, and `vkCmdBeginRendering` so `VK_ATTACHMENT_LOAD_OP_NONE` (`1_000_400_000`) sets `BEGIN_RP_FLAG_NO_CLEAR` and preserves existing contents identically to `LOAD_OP_LOAD`.
   - Passed `28` `load_store_op_none` CTS cases (`0` Fail) across `renderpass`, `renderpass2`, and `dynamic_rendering`.

2. **`VK_KHR_index_type_uint8` (v1) + `VK_EXT_index_type_uint8` (v1):**
   - Advertised both device extensions, wired `PhysicalDeviceIndexTypeUint8FeaturesKHR` (`indexTypeUint8`) in `vkGetPhysicalDeviceFeatures2` and `vkCreateDevice`, and mapped `VK_INDEX_TYPE_UINT8` (`1_000_265_000`) to `IndexType::Uint8 = 2` in `aqueduct-gpu/src/frame.rs`.
   - Added GFX12 `IndexType::U8 = 2` (`VGT_INDEX_8`) with 1-byte address/offset checks across direct, indirect, and multi-draw indexed submission in `atrium-rdna4-cmd/src/graphics.rs` and `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}`, plus `0xFF` primitive-restart sentinel support in `tier2_backend.rs` and `direct.rs`.

3. **`VK_EXT_color_write_enable` (v1):**
   - Advertised `VK_EXT_color_write_enable`, wired `PhysicalDeviceColorWriteEnableFeaturesEXT` (`colorWriteEnable`), extracted static `VkPipelineColorWriteCreateInfoEXT` bitmasks in `Tier2PipelineStateBlob::color_write_enable_mask` (`#[serde(default = "default_color_write_enable_mask")]`), added `FrameOp::SetColorWriteEnable` (`0x0048`) and `vkCmdSetColorWriteEnableEXT`, and restored static state on pipeline bind when `DYNAMIC_STATE::COLOR_WRITE_ENABLE_EXT` is off.
   - Ordered `apply_color_write_enable_mask` *before* `compact_blend_attachments` in `aqueduct-gpu-host/src/tier3_rdna4/direct.rs` so logical Vulkan color attachment indices remain exact even on sparse dynamic-rendering passes (`VK_EXT_dynamic_rendering_unused_attachments`).
   - Passed all `7` supported `color_write_enable` CTS tests (`0` Fail).

4. **`VK_EXT_vertex_input_dynamic_state` (v2):**
   - Advertised `VK_EXT_vertex_input_dynamic_state`, wired `PhysicalDeviceVertexInputDynamicStateFeaturesEXT`, allowed null `pVertexInputState` in `build_tier2_pipeline_blob` when `VK_DYNAMIC_STATE_VERTEX_INPUT_EXT` is enabled (`Tier2PipelineStateBlob::dynamic_vertex_input`), added `SetVertexInputCmd` (`FrameOp::SetVertexInput = 0x0049`, bounded `<= 16` bindings and `<= 32` attributes) and `vkCmdSetVertexInputEXT`, and added lazy `vs_variants` compilation + fast-path `CachedDrawPipeline.vertex_attrs` draw-range checks in `aqueduct-gpu-host`.

5. **Real CTS-Uncovered Fixes Verified on R9700 (`wave40-final`, `87/400` Pass, `0/400` Fail):**
   - **Graphics pipeline `VkSpecializationInfo` (`dEQP-VK.pipeline.monolithic.spec_constant.graphics.vertex.basic.uint8_packed`):** Added `vs_spec_overrides` and `fs_spec_overrides` (`#[serde(default)]`) to `Tier2PipelineStateBlob`, extracted Vertex/Fragment stage specialization entries (including 1-byte `uint8` overrides) in `build_tier2_pipeline_blob`, and compiled graphics VS (`graphics-vs-v8`), dynamic-VS, and FS/MRT variants (`graphics-fs-v13`) with `compile_spirv_to_gir_with_spec` and spec-keyed ISA cache keys.
   - **Full Vulkan 1.0 mandatory `VertexFormat` set & component alignment (`...vertex_input...ivec2.float.vec4`):** Fixed `FORMAT_R16G16_SFLOAT = 83` (vs `FORMAT_R16_SFLOAT = 76`), added 30 `VertexFormat` variants (`17..=46` covering `R8_*`, `R8G8_*`, `R8G8B8A8_{SNORM,UINT,SINT}`, `B8G8R8A8_UNORM`, `R16_*`, `R16G16_*`, `R16G16B16_*`, `R16G16B16A16_{UNORM,SNORM,UINT,SINT}`) across `aqueduct-gpu`, `atrium-vk-icd`, `atrium-rdna4-compiler`, and `aqueduct-gpu-host`, updated `vertex_fetch::min_align()` (`1`/`2`/`4` bytes), and added GFX12 `GLOBAL_LOAD_{U8,U16,B32,B64}` + `decode_vertex_comp` lowering in `atrium-rdna4-compiler/src/isel.rs`.
   - **Matrix vertex inputs in GIR (`...vertex_input...uvec3.vec2.mat3`):** Added `Val::InputMat` in `atrium-gir/src/build.rs` (`stage_io`, `AccessChain`, `Load`, `val`) lowering matrix stage inputs (`Mat2..Mat4(F32)`) at `@location L` to `cols` consecutive `vec<rows>` `Space::Input` slots at `L .. L + cols - 1`.

---

## 2. Changes by Layer

Wave 40 introduces zero kernel changes (reusing the silicon-verified Wave 38 `atrium_gpu_amd.ko` / `atrium_gpu_amd_pci.ko` kmods):

| Layer | Key Changes | Files |
|---|---|---|
| IPC Wire (`aqueduct-gpu`) | `FrameOp::{SetColorWriteEnable,SetVertexInput}` (`0x0048`, `0x0049`), `IndexType::Uint8 = 2`, `SetVertexInputCmd`, 30 new `VertexFormat` variants (`17..=46`), `Tier2PipelineStateBlob::{color_write_enable_mask,dynamic_vertex_input,vs_spec_overrides,fs_spec_overrides}` | `aqueduct-gpu/src/{opcodes.rs,frame.rs,pipeline.rs,lib.rs}` |
| GIR (`atrium-gir`) | `Val::InputMat` lowering for float matrix stage inputs (`stage_io`, `AccessChain`, `Load`, `val`) | `atrium-gir/src/build.rs` |
| RDNA4 Cmd (`atrium-rdna4-cmd`) | `IndexType::U8 = 2` (`VGT_INDEX_8`) with 1-byte VA alignment + unit test | `atrium-rdna4-cmd/src/graphics.rs` |
| RDNA4 Compiler (`atrium-rdna4-compiler`) | Full Vulkan 1.0 `VertexFormat` table (`FORMAT_R16G16_SFLOAT = 83`, 8/16-bit formats), `min_align()`, `decode_vertex_comp` GFX12 lowering, `Hash` on `VertexAttribute`, `mat3` & 8/16-bit vertex fetch tests | `atrium-rdna4-compiler/src/{vertex_fetch.rs,isel.rs}`, `atrium-rdna4-compiler/tests/vertex_fetch.rs` |
| Aqueduct GPU Host (`aqueduct-gpu-host`) | `IndexType::U8` + `0xff` restart, `SetColorWriteEnable` ordered before MRT compaction, lazy `vs_variants` for `SetVertexInput`, `vs_spec_overrides`/`fs_spec_overrides` (`graphics-vs-v8`/`graphics-fs-v13`), software decoder updates + unit tests | `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}`, `aqueduct-gpu-host/src/{tier2_backend.rs,software/renderer.rs}` |
| Vulkan ICD (`atrium-vk-icd`) | 6 extensions + feature checks, `VK_ATTACHMENT_LOAD_OP_NONE`, `VK_INDEX_TYPE_UINT8`, `vkCmdSetColorWriteEnableEXT`, `vkCmdSetVertexInputEXT`, VS/FS `VkSpecializationInfo`, 30 `VertexFormat` mappings + unit tests | `atrium-vk-icd/src/lib.rs` |
| Docs | Wave 40 spec & `HANDOFF.md` Row 38 closeout | `docs/spec/rdna4-vulkan13-wave40-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification, Cross-Build & License Audit

All six modified crates passed host tests and permissive license verification after final edits:

- **License audit (`python3 scripts/licence-audit.py atrium-gir aqueduct-gpu atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd`):**
  - **`6 lockfiles, 219 crate versions, 0 failing, 0 not checked`**
- **Host tests (after final edits, `0` failures):**
  - `atrium-gir`: `0` lib + `49` across 13 integration suites = **`49 passed, 0 failed`**
  - `aqueduct-gpu`: `42` lib + `28` (`payloads_wire`) = **`70 passed, 0 failed`** (incl. `set_vertex_input_cmd_roundtrip_and_rejects_bad_inputs`)
  - `atrium-rdna4-cmd`: `61` lib + `8` (`dispatch`) = **`69 passed, 0 failed`** (incl. `draw_indexed_u8_emits_vgt_index_type_2_and_accepts_1b_va`)
  - `atrium-rdna4-compiler`: `14` lib + `120` across 15 integration suites = **`134 passed, 0 failed`** (incl. `wave40_matrix_vertex_input_and_mandatory_vertex_formats`)
  - `aqueduct-gpu-host` (`cargo test --lib -- --skip moltenvk::tests`): **`242 passed, 0 failed`**, `2` ignored, `10` filtered (`moltenvk::tests`) (incl. `wave40_color_write_enable_mask_and_dynamic_vertex_input_conversion` and `wave40_color_write_enable_before_sparse_mrt_compaction`)
  - `atrium-vk-icd` (`cargo test --lib`): **`95 passed, 0 failed`** (incl. `wave40_extensions_load_store_op_none_uint8_color_write_enable_and_dynamic_vertex_input` with graphics `uint8` `VkSpecializationInfo`)
- **Staged binary & reused Wave 38 kmod SHA-256s (`hostkey-r9700` `wave40-final`, `check-icd-elf.sh` exit `0`):**
  - `atrium_gpu_amd_pci.ko`: `b87a0f6fee3264aa7bfc8975001102a1a6495600f780b3e47c0a40ad53f88987`
  - `atrium_gpu_amd.ko`: `e256e427dc344f26961d31ac902225afabbdcc8bfb58bd937be2cdab8ed2a3bd`
  - `aqueduct-gpu-host`: `c9cdda4b6df0ae95390d16edf5de26638d6c56c26675cba464f0569774b9d9ce`
  - `libatrium_vk_icd.so`: `aec7463faba9da8f00355e651457d74fab42af68baa42f33778dd2d9963d3533`
  - `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`
  - `deqp-vk`: `d8886cf8dc9d48cff73203a1390a0cd4aaee7d358c8504b90c0cf9b62fe76453`

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave40-final/`)

Atrium results from `hostkey-r9700:/root/evidence/wave40-final/` (`bench-wave40-final-r{0..3}.log`, FreeBSD 16.0-CURRENT VFIO) compared against the paired Linux Mesa 26.3.1 RADV baseline (`wave36-final/radv-run1..3.log`). All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `15/15`, `0` regressions**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium Wave 40 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`60.60 us`** `[60.60, 66.08, 49.02]` (cold `49.32 us`) | **`0.628x`** (`1.59x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.68 us`** `[4.68, 4.68, 4.72]` (cold `4.72 us`, `7,169.75` GFLOP/s) | **`0.518x`** (`1.93x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`65.64 us`** `[52.32, 65.64, 65.76]` (cold `52.28 us`, `8,179.02` GFLOP/s) | **`0.792x`** (`1.26x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`164.72 us`** `[164.60, 164.90, 164.72]` (cold `164.38 us`) | **`0.900x`** (`1.11x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.76 us`** `[1.76, 1.74, 1.76]` (cold `1.76 us`, `9,309.09` Mrays/s) | **`0.419x`** (`2.39x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.52 us`** `[328.36, 328.68, 328.52]` (cold `327.24 us`, `612.83` GB/s) | **`0.981x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`61.48 us`** `[61.40, 61.52, 61.48]` (cold `61.44 us`, `16,265.5` FPS) | **`0.715x`** (`1.40x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.50 us`** `[13.40, 13.52, 13.50]` (cold `13.52 us`, `19,418.07` Mrays/s) | **`0.625x`** (`1.60x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.20 us`** `[13.10, 13.24, 13.20]` (cold `13.24 us`, `19,859.39` Mrays/s) | **`0.550x`** (`1.82x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.24 us`** `[16.20, 16.24, 16.26]` (cold `16.24 us`, `27,633.50` Mrays/s) | **`0.422x`** (`2.37x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.44 us`** `[16.44, 16.46, 16.44]` (cold `16.44 us`, `22,863.02` Mrays/s) | **`0.457x`** (`2.19x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.52 us`** `[61.40, 61.56, 61.52]` (cold `61.44 us`, `16,254.9` FPS) | **`0.979x`** (`1.02x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.20 us`** `[16.20, 16.20, 16.18]` (cold `16.12 us`, `16,181.73` Mrays/s) | **`0.483x`** (`2.07x` faster) |
| `W14_DYNAMIC_RENDERING_MRT` | `76.96 us` `[77.04, 76.96, 76.88]` | **`67.50 us`** `[67.38, 67.50, 67.56]` (cold `67.40 us`) | **`0.877x`** (`1.14x` faster) |
| `W15_COMPUTE_TO_GFX_SYNC2` | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.80 us`** `[12.80, 12.84, 12.80]` (cold `12.80 us`) | **`0.904x`** (`1.11x` faster) |

---

## 5. Vulkan CTS Coverage (`wave40-final`, `0` Failures)

- **`wave40-cts.txt` (`400` strictly unseen zero-overlap unique cases against `5,029` prior unique cases -> `5,429` cumulative unique cases):**
  - **Total:** **`Passed: 87/400 (21.8%)`**, **`Failed: 0/400 (0.0%)`**, **`Not supported: 313/400 (78.2%)`**, `Warnings: 0/400 (0.0%)`, `Waived: 0/400 (0.0%)` (executed count reconciled = `400`).
  - **Cumulative R9700 total (`Waves 5–40`):** **`5,429` unique CTS cases** — **`2,857` Pass / `0` Fail / `2,598` NotSupported** across `5,455` case-runs.
  - **Per-suite breakdown (`cts-wave40-final.qpa`):**
    - `dEQP-VK.api`: `1` Pass, `0` Fail, `0` NotSupported (`1` case)
    - `dEQP-VK.compute`: `0` Pass, `0` Fail, `25` NotSupported (`25` cases)
    - `dEQP-VK.draw`: `5` Pass, `0` Fail, `20` NotSupported (`25` cases)
    - `dEQP-VK.dynamic_rendering`: `15` Pass, `0` Fail, `44` NotSupported (`59` cases)
    - `dEQP-VK.dynamic_state`: `6` Pass, `0` Fail, `14` NotSupported (`20` cases)
    - `dEQP-VK.pipeline`: `12` Pass, `0` Fail, `107` NotSupported (`119` cases)
    - `dEQP-VK.ray_query`: `10` Pass, `0` Fail, `15` NotSupported (`25` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `15` Pass, `0` Fail, `10` NotSupported (`25` cases)
    - `dEQP-VK.renderpass`: `6` Pass, `0` Fail, `7` NotSupported (`13` cases)
    - `dEQP-VK.renderpass2`: `12` Pass, `0` Fail, `26` NotSupported (`38` cases)
    - `dEQP-VK.subgroups`: `5` Pass, `0` Fail, `20` NotSupported (`25` cases)
    - `dEQP-VK.synchronization`: `0` Pass, `0` Fail, `11` NotSupported (`11` cases)
    - `dEQP-VK.synchronization2`: `0` Pass, `0` Fail, `14` NotSupported (`14` cases)
- **Hardware health:** `VM_FAULTS=0`, `IDLE_OK=1` (`holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=12`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`, `KEEP_VFIO=1`.
