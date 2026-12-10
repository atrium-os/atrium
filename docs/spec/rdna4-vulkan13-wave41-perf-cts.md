# RDNA4 Vulkan 1.3 Wave 41: 8 Vulkan 1.3/1.4 & Rasterizer Extensions (`53` Device Extensions), `ShaderRecordBuffer` `I64` / Integer `ImageSampleLod` / `Op::ImageGather` (`IMAGE_GATHER4_LZ`), Sampler Border Color / View Swizzle Plumbing, `15/15` RADV Sweep & `+400` Unseen CTS (`5,829` Cumulative, `0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 41 adds eight Vulkan 1.3/1.4 and rasterizer device extensions (`45 -> 53` device extensions advertised under `full_graphics`) and resolves three real CTS compiler/descriptor bugs surfaced on silicon, while preserving the **full `15/15` RADV sweep** (`W1..W15`, `0` regressions), zero GPU VM faults, clean idle power-down (`IDLE_OK=1`), and zero failures across **`+400` strictly unseen zero-overlap CTS cases (`wave41-cts.txt` -> `5,829` cumulative unique CTS cases, `0` failures)**:

1. **8 Wave 41 Vulkan Extensions (`45 -> 53` under `full_graphics`):**
   - `VK_EXT_primitive_topology_list_restart` (v1): Advertised and wired `PhysicalDevicePrimitiveTopologyListRestartFeaturesEXT` (`primitiveTopologyListRestart = VK_TRUE`, `primitiveTopologyPatchListRestart = VK_FALSE`; `vkCreateDevice` rejects `primitiveTopologyPatchListRestart`).
   - `VK_KHR_maintenance4` (v2): Advertised device extension (`PhysicalDeviceMaintenance4Features` + `vkGetDevice{Buffer,Image,ImageSparse}MemoryRequirements{,KHR}` already wired).
   - `VK_KHR_maintenance5` (v1): Advertised extension, wired `PhysicalDeviceMaintenance5FeaturesKHR` and `PhysicalDeviceMaintenance5PropertiesKHR`, added inline `VkShaderModuleCreateInfo` stage resolution (`resolve_stage_shader_module`), `VkPipelineCreateFlags2CreateInfoKHR` (`extract_pipeline_create_flags2`), `VkBufferUsageFlags2CreateInfoKHR` in `vkCreateBuffer`, and `vkCmdBindIndexBuffer2KHR`, `vkGetImageSubresourceLayout2KHR`, `vkGetDeviceImageSubresourceLayoutKHR`, `vkGetRenderingAreaGranularityKHR` (plus Vulkan 1.4 un-suffixed / EXT aliases in `vkGetDeviceProcAddr`).
   - `VK_EXT_depth_clip_enable` (v1): Advertised extension, wired `PhysicalDeviceDepthClipEnableFeaturesEXT`, extracted `VkPipelineRasterizationDepthClipStateCreateInfoEXT::depthClipEnable` into `Tier2RasterState::depth_clip_enable`, encoded GFX12 `PA_CL_CLIP_CNTL` `ZCLIP_NEAR/FAR_DISABLE` bits (`26`/`27`), and widened `PA_SC_VPORT_ZMIN_0`/`ZMAX_0` (`[0, 1]` for D16 / `[-f32::MAX, f32::MAX]` otherwise) when depth clipping is explicitly disabled with `depthClampEnable = false`.
   - `VK_EXT_depth_clip_control` (v1): Advertised extension, wired `PhysicalDeviceDepthClipControlFeaturesEXT`, extracted `VkPipelineViewportDepthClipControlCreateInfoEXT::negativeOneToOne` into `Tier2PipelineStateBlob::negative_one_to_one`, encoded `PA_CL_CLIP_CNTL.DX_CLIP_SPACE_DEF` (bit `19 = 0` for `[-1, 1]`), and computed viewport depth `zscale = (max-min)*0.5`, `zoffset = (max+min)*0.5` across `set_viewport_scissor` and `set_pipeline`.
   - `VK_EXT_provoking_vertex` (v1): Advertised extension, wired `PhysicalDeviceProvokingVertexFeaturesEXT` (rejecting unsupported `transformFeedbackPreservesProvokingVertex`) and `PhysicalDeviceProvokingVertexPropertiesEXT`, and extracted `VkPipelineRasterizationProvokingVertexStateCreateInfoEXT::provokingVertexMode` into `Tier2RasterState::provoking_vertex_last`.
   - `VK_KHR_map_memory2` (v1): Advertised extension and implemented `vkMapMemory2KHR` / `vkUnmapMemory2KHR` (+ `vkMapMemory2` / `vkUnmapMemory2` aliases).
   - `VK_EXT_host_query_reset` (v1): Advertised device extension (`PhysicalDeviceHostQueryResetFeatures` + `vkResetQueryPool{,EXT}` already wired).

2. **Three Real CTS Compiler & Descriptor Fixes Verified on R9700 (`wave41-final`, `53/400` Pass, `0/400` Fail):**
   - **RT `ShaderRecordBuffer` `I64` fallback (`dEQP-VK.ray_tracing_pipeline.misc.shaderRecordSTD430_5`):** Fixed `RtLinker::zero_of_ty` in `atrium-rdna4-compiler/src/rt.rs` to emit `Op::ConstI64(0)` (instead of `Op::Const(0)`) for `Ty::S(Scalar::I64)` and `Ty::V(Scalar::I64, _)` fallback constants in OOB/missing `ShaderRecordBuffer` branches.
   - **Integer `ImageSampleLod` + `Op::ImageGather` (`dEQP-VK.pipeline.monolithic.sampler...r8_uint...select_bias_3_1` & `...r8g8b8a8_sint...gather_1...`):**
     - Allowed `Ty::V(Scalar::F32 | Scalar::I32, 4)` in `atrium-gir/src/verify.rs` for `Op::ImageSample`, `Op::ImageSampleBias`, `Op::ImageSampleLod`, and `Op::ImageSampleIndexed` (`dref.is_none()`).
     - Added `Op::ImageGather` across `atrium-gir` (`lib.rs`, `verify.rs`, `build.rs`, `interp.rs`, `passes/dce.rs`, `passes/uniformity.rs`), lowered it in `atrium-rdna4-compiler/src/isel.rs` to GFX12 `IMAGE_GATHER4_LZ` (`dmask = 1 << comp`), and updated `mir.rs` + `emit.rs` so `IMAGE_GATHER4*` always reserves and wait-tracks 4 destination VGPRs regardless of single-bit `DMASK`.
   - **Sampler `lod_bias`, `border_color`, `unnormalized_coords`, `SQ_TEX_CLAMP_BORDER = 6`, and ImageView `components` swizzle (`...border_swizzle...0gba.opaque_white.gather_1...`):**
     - Fixed `SamplerAddressMode::ClampToBorder = 6` (`SQ_TEX_CLAMP_BORDER`), added `border_color_type` (`SQ_IMG_SAMP_WORD3[31:30]`) to `SamplerDescParams`, added `swizzle_override` to `ImageDescParams`, plumbed `lod_bias`/`border_color`/`unnormalized_coords` in `SamplerCreatePayload` and `components: [u8; 4]` in `ImageViewCreatePayload` across `aqueduct-gpu`, `atrium-vk-icd`, and `aqueduct-gpu-host` (`compose_view_swizzle`).

---

## 2. Changes by Layer

Wave 41 introduces zero kernel changes (reusing the silicon-verified Wave 38 `atrium_gpu_amd.ko` / `atrium_gpu_amd_pci.ko` kmods):

| Layer | Key Changes | Files |
|---|---|---|
| IPC Wire (`aqueduct-gpu`) | `Tier2RasterState::{depth_clip_enable, provoking_vertex_last}`, `Tier2PipelineStateBlob::negative_one_to_one`, `ImageViewCreatePayload::components`, `SamplerCreatePayload::{lod_bias, border_color, unnormalized_coords}` + wire/pipeline tests | `aqueduct-gpu/src/{pipeline.rs,payloads.rs}`, `aqueduct-gpu/tests/payloads_wire.rs` |
| GIR (`atrium-gir`) | `Op::ImageGather`, `Scalar::F32 \| Scalar::I32` sample verification, SPV->GIR lowering, interpreter, DCE & uniformity passes + test | `atrium-gir/src/{lib.rs,verify.rs,build.rs,interp.rs}`, `atrium-gir/src/passes/{dce.rs,uniformity.rs}`, `atrium-gir/tests/graphics.rs` |
| RDNA4 Cmd (`atrium-rdna4-cmd`) | `PA_CL_CLIP_CNTL` bits `19`/`26`/`27`, `negative_one_to_one` viewport Z scaling/offset & widening, `SamplerAddressMode::ClampToBorder = 6`, `border_color_type`, `swizzle_override` + tests | `atrium-rdna4-cmd/src/{graphics.rs,descriptors.rs}` |
| RDNA4 Compiler (`atrium-rdna4-compiler`) | `RtLinker::zero_of_ty` `Op::ConstI64(0)`, `IMAGE_GATHER4_LZ` lowering & 4-VGPR regalloc/waitcnt handling + tests | `atrium-rdna4-compiler/src/{rt.rs,isel.rs,mir.rs,emit.rs}`, `atrium-rdna4-compiler/tests/images_and_rt.rs` |
| Aqueduct GPU Host (`aqueduct-gpu-host`) | Wave 41 pipeline state forwarding, `build_sampler_desc_from_payload` `lod_bias`/`border_color`/`unnormalized_coords`, `compose_view_swizzle` on `ImageViewRecord` (`ImageDescSource::swizzle_override`) + test updates | `aqueduct-gpu-host/src/{resources.rs,session.rs,bin/rdna4_vulkan_rt_gate.rs}`, `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}`, `aqueduct-gpu-host/tests/end_to_end.rs` |
| Vulkan ICD (`atrium-vk-icd`) | 8 device extensions (`45 -> 53`), feature/property/device-create validation, inline `VkShaderModuleCreateInfo`, `PipelineCreateFlags2`/`BufferUsageFlags2`, `vkMapMemory2KHR`/`vkUnmapMemory2KHR`, `vkCmdBindIndexBuffer2KHR`, `vkGetImageSubresourceLayout2KHR`, `vkGetDeviceImageSubresourceLayoutKHR`, `vkGetRenderingAreaGranularityKHR`, `components`/`lod_bias`/`border_color`/`unnormalized_coords` plumbing + unit test | `atrium-vk-icd/src/lib.rs` |
| Docs | Wave 41 spec & `HANDOFF.md` Row 38 closeout | `docs/spec/rdna4-vulkan13-wave41-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification, Cross-Build & License Audit

All six modified crates passed host tests and permissive license verification after final edits:

- **License audit (`python3 scripts/licence-audit.py atrium-gir atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu aqueduct-gpu-host atrium-vk-icd`):**
  - **`6 lockfiles, 219 crate versions, 0 failing, 0 not checked`**
- **Host tests (after final edits, `0` failures):**
  - `atrium-gir`: `0` lib + `51` across 13 integration suites = **`51 passed, 0 failed`** (incl. `wave41_int_sample_lod_and_image_gather_lower_and_verify`)
  - `atrium-rdna4-compiler`: `14` lib + `122` across 15 integration suites = **`136 passed, 0 failed`** (incl. `wave41_rt_shader_record_i64_and_int_sample_gather_compile`)
  - `atrium-rdna4-cmd`: `62` lib + `8` (`dispatch`) = **`70 passed, 0 failed`** (incl. `wave41_depth_clip_enable_control_and_provoking_vertex_packets`)
  - `aqueduct-gpu`: `43` lib + `28` (`payloads_wire`) = **`71 passed, 0 failed`** (incl. `tier2_wave41_fields_roundtrip_and_default`)
  - `aqueduct-gpu-host` (`cargo test --lib -- --skip moltenvk::tests`): **`242 passed, 0 failed`**, `2` ignored, `10` filtered (`moltenvk::tests`)
  - `atrium-vk-icd` (`cargo test --lib`): **`96 passed, 0 failed`** (incl. `wave41_extensions_list_restart_maint4_maint5_depth_clip_provoking_vertex_and_map_memory2`)
- **Staged binary & reused Wave 38 kmod SHA-256s (`hostkey-r9700` `wave41-final`, `check-icd-elf.sh` exit `0`):**
  - `atrium_gpu_amd_pci.ko`: `b87a0f6fee3264aa7bfc8975001102a1a6495600f780b3e47c0a40ad53f88987`
  - `atrium_gpu_amd.ko`: `e256e427dc344f26961d31ac902225afabbdcc8bfb58bd937be2cdab8ed2a3bd`
  - `aqueduct-gpu-host`: `05cc0c7d10ebecf842f415696731db96f4fef9363004fe0562aed297730522da`
  - `libatrium_vk_icd.so`: `917d4939a62c0f078c88f9880c2b3159cb6c72c9a666abacf0429a5f3d9605ab`
  - `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`
  - `deqp-vk`: `d8886cf8dc9d48cff73203a1390a0cd4aaee7d358c8504b90c0cf9b62fe76453`

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave41-final/`)

Atrium results from `hostkey-r9700:/root/evidence/wave41-final/` (`bench-wave41-final-r{0..3}.log`, FreeBSD 16.0-CURRENT VFIO) compared against the paired Linux Mesa 26.3.1 RADV baseline (`wave36-final/radv-run1..3.log`). All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `15/15`, `0` regressions**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium Wave 41 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`57.12 us`** `[57.12, 57.84, 46.98]` (cold `48.62 us`) | **`0.592x`** (`1.69x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.68 us`** `[4.72, 4.68, 4.68]` (cold `4.68 us`, `7,169.75` GFLOP/s) | **`0.518x`** (`1.93x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`52.28 us`** `[52.04, 65.52, 52.28]` (cold `52.12 us`, `10,269.15` GFLOP/s) | **`0.630x`** (`1.59x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`164.16 us`** `[163.92, 164.16, 164.86]` (cold `164.88 us`) | **`0.897x`** (`1.11x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.76 us`** `[1.74, 1.76, 1.76]` (cold `1.76 us`, `9,309.09` Mrays/s) | **`0.419x`** (`2.39x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.32 us`** `[328.32, 328.14, 328.50]` (cold `327.18 us`, `615.34` GB/s cold) | **`0.980x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`61.24 us`** `[61.20, 61.24, 61.24]` (cold `61.20 us`, `16,329.2` FPS) | **`0.713x`** (`1.40x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.40 us`** `[13.40, 13.40, 13.40]` (cold `13.40 us`, `19,562.99` Mrays/s) | **`0.620x`** (`1.61x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.14 us`** `[13.12, 13.16, 13.14]` (cold `13.04 us`, `19,950.08` Mrays/s) | **`0.547x`** (`1.83x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.16 us`** `[16.16, 16.30, 16.16]` (cold `16.16 us`, `27,770.30` Mrays/s) | **`0.420x`** (`2.38x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.36 us`** `[16.36, 16.40, 16.28]` (cold `16.32 us`, `23,087.71` Mrays/s) | **`0.455x`** (`2.20x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.20 us`** `[61.20, 61.20, 61.28]` (cold `61.24 us`, `16,318.5` FPS `r3`) | **`0.974x`** (`1.03x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.14 us`** `[16.14, 16.04, 16.16]` (cold `16.08 us`, `16,221.78` Mrays/s `r3`) | **`0.481x`** (`2.08x` faster) |
| `W14_DYNAMIC_RENDERING_MRT` | `76.96 us` `[77.04, 76.96, 76.88]` | **`67.32 us`** `[67.34, 67.22, 67.32]` (cold `67.16 us`) | **`0.875x`** (`1.14x` faster) |
| `W15_COMPUTE_TO_GFX_SYNC2` | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.76 us`** `[12.76, 12.76, 12.76]` (cold `12.72 us`) | **`0.901x`** (`1.11x` faster) |

---

## 5. Vulkan CTS Coverage (`wave41-final`, `0` Failures)

- **`wave41-cts.txt` (`400` strictly unseen zero-overlap unique cases against `5,429` prior unique cases across `24` prior files -> `5,829` cumulative unique cases):**
  - **Total:** **`Passed: 53/400 (13.2%)`**, **`Failed: 0/400 (0.0%)`**, **`Not supported: 347/400 (86.8%)`**, `Warnings: 0/400 (0.0%)`, `Waived: 0/400 (0.0%)` (executed count reconciled = `400`).
  - **Cumulative R9700 total (`Waves 5–41`, `25` `wave*.txt` files):** **`5,829` unique CTS cases** — **`2,910` Pass / `0` Fail / `2,945` NotSupported** across `5,855` case-runs.
  - **Per-suite breakdown (`cts-wave41-final.qpa`):**
    - `dEQP-VK.api`: `2` Pass, `0` Fail, `0` NotSupported (`2` cases)
    - `dEQP-VK.compute`: `0` Pass, `0` Fail, `25` NotSupported (`25` cases)
    - `dEQP-VK.draw`: `7` Pass, `0` Fail, `18` NotSupported (`25` cases)
    - `dEQP-VK.dynamic_rendering`: `2` Pass, `0` Fail, `23` NotSupported (`25` cases)
    - `dEQP-VK.mesh_shader`: `0` Pass, `0` Fail, `2` NotSupported (`2` cases)
    - `dEQP-VK.pipeline`: `9` Pass, `0` Fail, `140` NotSupported (`149` cases)
    - `dEQP-VK.query_pool`: `0` Pass, `0` Fail, `30` NotSupported (`30` cases)
    - `dEQP-VK.rasterization`: `3` Pass, `0` Fail, `6` NotSupported (`9` cases)
    - `dEQP-VK.ray_query`: `12` Pass, `0` Fail, `13` NotSupported (`25` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `13` Pass, `0` Fail, `12` NotSupported (`25` cases)
    - `dEQP-VK.renderpass2`: `3` Pass, `0` Fail, `22` NotSupported (`25` cases)
    - `dEQP-VK.shader_object`: `1` Pass, `0` Fail, `6` NotSupported (`7` cases)
    - `dEQP-VK.subgroups`: `1` Pass, `0` Fail, `24` NotSupported (`25` cases)
    - `dEQP-VK.transform_feedback`: `0` Pass, `0` Fail, `26` NotSupported (`26` cases)
- **Hardware health:** `VM_FAULTS=0`, `IDLE_OK=1` (`IDLE_SAMPLE #3`: `holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=12`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`, `KEEP_VFIO=1`.
