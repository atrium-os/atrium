# RDNA4 Vulkan 1.3 Wave 42: 13 Vulkan 1.1/1.2/1.3 & EXT Extensions (`66` Device Extensions), `CopyImage` Block-Compatible / `BlitImage` Mirror / Linear Multi-Mip Depth / `Capability::Matrix` `f16` / BDA (`GLOBAL_*` 64-bit) / `TraceRay` Recursion Cutoff, `15/15` RADV Sweep & `+400` Unseen CTS (`6,229` Cumulative, `0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 42 adds 13 Vulkan 1.1/1.2/1.3 and EXT device extensions (`53 -> 66` device extensions advertised under full RDNA4 capabilities), enables `VK_KHR_maintenance1` negative viewport height and `SPV_KHR_non_semantic_info` (`NonSemantic.*`), and resolves all six compiler/runtime root causes surfaced on the initial `wave42-cts.txt` run — while preserving the **full `15/15` RADV sweep** (`W1..W15`, `0` regressions), zero GPU VM faults, clean idle power-down (`IDLE_OK=1`), and zero failures across **`+400` strictly unseen zero-overlap CTS cases (`wave42-cts.txt` -> `6,229` cumulative unique CTS cases, `0` failures)**:

1. **13 Wave 42 Vulkan Device Extensions (`53 -> 66` under full RDNA4 caps):**
   - `VK_KHR_maintenance1` (v2): Advertised under `full_graphics` and enabled negative `VkViewport::height` in `atrium-rdna4-cmd/src/graphics.rs` (`viewport.height == 0.0` guard instead of `<= 0.0`).
   - `VK_KHR_maintenance2` (v1): Advertised under `full_graphics` and wired `VkPhysicalDevicePointClippingProperties` (`ALL_CLIP_PLANES`).
   - `VK_KHR_maintenance3` (v1): Advertised under `full_graphics` and wired `VkPhysicalDeviceMaintenance3Properties` (`maxPerSetDescriptors = 1024`).
   - `VK_KHR_copy_commands2` (v1) & `VK_KHR_format_feature_flags2` (v2): Advertised under `full_graphics`.
   - `VK_KHR_driver_properties` (v1): Advertised under `full_graphics`.
   - `VK_KHR_shader_non_semantic_info` (v1): Advertised under `full_graphics`; `atrium-spv-frontend` tracks `NonSemantic.` extended instruction set imports (`non_semantic_imports`) and skips `SpvOp::ExtInst` targeting them.
   - `VK_EXT_border_color_swizzle` (v1): Advertised under `full_graphics` and wired `VkPhysicalDeviceBorderColorSwizzleFeaturesEXT` (`borderColorSwizzle = VK_TRUE`, `borderColorSwizzleFromImage = VK_TRUE`).
   - `VK_KHR_shader_draw_parameters` (v1) & `VK_KHR_draw_indirect_count` (v1): Advertised under `draw_indirect_count`.
   - `VK_EXT_scalar_block_layout` (v1) & `VK_KHR_uniform_buffer_standard_layout` (v1): Advertised under `descriptor_indexing` and wired `VkPhysicalDeviceUniformBufferStandardLayoutFeatures` (`uniformBufferStandardLayout = VK_TRUE`).
   - `VK_KHR_shader_float16_int8` (v1): Advertised under `storage_16bit`.

2. **Six Silicon-Verified CTS Fixes (`wave42-final`, `78/400` Pass, `0/400` Fail):**
   - **Block-size-compatible `CopyImage` & 2D-array <-> 3D slices (`direct_wave_a.rs`, `direct.rs`):** Implemented `copy_image_dst_extent` per Vulkan §19.3 (dividing or multiplying texel extents by block dimensions between compressed and uncompressed formats) and fixed `validate_copy_image_regions` so 2D-array <-> 3D copies validate array layers vs `extent.depth`.
   - **`BlitImage` negative/mirrored span orientation (`direct_wave_a.rs`):** Preserved signed `src_bounds`/`dst_bounds` deltas in `execute_blit_region_pixels_filtered` instead of sorting away `mirror_x`/`mirror_y` reflection.
   - **`D32_SFLOAT` / `D16_UNORM` multi-mip 2D array layout (`direct_wave_a.rs`, `direct.rs`, `atrium-vk-icd/src/lib.rs`):** Kept linear (`tiled_64kb = false`) memory requirements and upload/copy paths consistent for multi-mip sampled-only depth images and aligned `vkGetPhysicalDeviceImageFormatProperties` `maxMipLevels`.
   - **`Capability::Matrix` + `f16` matrix math (`shader_validator.rs`, `atrium-spv-frontend`, `atrium-gir`):** Permitted `Capability::Matrix`, generalized `F16`/`F32` matrix types and `emit_layout_load`/`emit_layout_store`, added `SpvOp::MatrixTimesMatrix` and `SpvOp::VectorTimesMatrix`, and lifted `atrium-gir/src/build.rs` matrix lowering (`Val::Mat` / `matrix_shape`) for `Scalar::F16`.
   - **`PhysicalStorageBufferAddresses` / BDA (`atrium-spv-ir`, `atrium-spv-frontend`, `atrium-gir`, `atrium-rdna4-compiler`):** Added `StorageClass::PhysicalStorageBuffer`, `Op::ConvertUToPtr`/`Op::ConvertPtrToU`, `Space::PhysicalGlobal` (`Ty::I64` pointer addresses + 64-bit `AccessChain`/`PtrOffsetDynamic`), and native GFX12 `GLOBAL_*` 64-bit `VADDR` encoding (`SADDR = crate::asm::NULL` / `0x7c`).
   - **`TraceRay` `maxRayRecursionDepth` cutoff (`atrium-rdna4-compiler/src/rt.rs`, `aqueduct-gpu-host`):** Plumbed `RtSbtConfig::max_ray_recursion_depth: Option<u32>` (`rt-uber-v7` cache key) and emitted a static leaf cutoff when `depth >= max_d` so recursive `chit`/`miss` shaders terminate within declared pipeline recursion depth.

---

## 2. Changes by Layer

Wave 42 introduces zero kernel changes (reusing the silicon-verified Wave 38 `atrium_gpu_amd.ko` / `atrium_gpu_amd_pci.ko` kmods):

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V IR (`atrium-spv-ir`) | `StorageClass::PhysicalStorageBuffer`, `Op::ConvertUToPtr`, `Op::ConvertPtrToU` | `atrium-spv-ir/src/lib.rs` |
| SPIR-V Frontend (`atrium-spv-frontend`) | `NonSemantic.*` `ExtInst` skip, `Capability::Matrix` + `F16` matrices, `SpvOp::MatrixTimesMatrix`/`VectorTimesMatrix`, `PhysicalStorageBufferAddresses` + `PtrAccessChain`/`InBoundsPtrAccessChain`/`Convert*` | `atrium-spv-frontend/src/{lib.rs,types.rs,interface.rs,functions.rs}` |
| GIR (`atrium-gir`) | `Scalar::F16` matrix lowering (`Val::Mat`, `matrix_shape`), `Space::PhysicalGlobal` (`Ty::I64`), 64-bit `AccessChain`/`PtrOffsetDynamic`/`ConstNull`/`Select`/`Bitcast`/`Load`/`Phi`/uniformity | `atrium-gir/src/{lib.rs,verify.rs,interp.rs,build.rs,passes/uniformity.rs}` |
| RDNA4 Compiler (`atrium-rdna4-compiler`) | GFX12 `GLOBAL_*` 64-bit `VADDR` with `SADDR = crate::asm::NULL`, `RtSbtConfig::max_ray_recursion_depth` leaf cutoff + Wave 42 tests | `atrium-rdna4-compiler/src/{mir.rs,emit.rs,isel.rs,rt.rs}`, `atrium-rdna4-compiler/tests/{i64_f16_msaa.rs,images_and_rt.rs}` |
| RDNA4 Cmd (`atrium-rdna4-cmd`) | Negative `VkViewport::height` support (`VK_KHR_maintenance1`) + test | `atrium-rdna4-cmd/src/graphics.rs` |
| Aqueduct GPU Host (`aqueduct-gpu-host`) | `Capability::Matrix` validator allow, `CopyImage` block-compatible & 2D-array<->3D fixes, `BlitImage` signed span preservation, multi-mip depth `!tiled_64kb` guards, `max_ray_recursion_depth` (`rt-uber-v7`) + tests | `aqueduct-gpu-host/src/shader_validator.rs`, `aqueduct-gpu-host/src/bin/rdna4_vulkan_rt_gate.rs`, `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a.rs,direct.rs}` |
| Vulkan ICD (`atrium-vk-icd`) | 13 device extensions (`53 -> 66`), Wave 42 feature/property structs & validation, multi-mip depth `maxMipLevels`/linear layout alignment + tests | `atrium-vk-icd/src/lib.rs` |
| Docs | Wave 42 spec & `HANDOFF.md` Row 38 closeout | `docs/spec/rdna4-vulkan13-wave42-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification, Cross-Build & License Audit

All seven modified crates passed host tests and permissive license verification after final edits:

- **License audit (`python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host atrium-vk-icd`):**
  - **`7 lockfiles, 219 crate versions, 0 failing, 0 not checked`**
- **Host tests (after final edits, `0` failures):**
  - `atrium-spv-ir`: `0` lib = **`0 passed, 0 failed`**
  - `atrium-spv-frontend`: `19` lib + `54` across 15 integration suites = **`73 passed, 0 failed`** (incl. `wave42_spv_khr_non_semantic_info_ext_inst_is_ignored`)
  - `atrium-gir`: `0` lib + `50` across 13 integration suites = **`50 passed, 0 failed`**
  - `atrium-rdna4-compiler`: `14` lib + `123` across 15 integration suites = **`137 passed, 0 failed`** (incl. `wave42_capability_matrix_f16_matmul_transpose_and_sqrt`, `wave42_physical_storage_buffer_scalar_f16_array`, and Wave 42 capped recursive RT test)
  - `atrium-rdna4-cmd`: `63` lib + `8` (`dispatch`) = **`71 passed, 0 failed`** (incl. `wave42_negative_viewport_height_maintenance1`)
  - `aqueduct-gpu-host` (`cargo test --lib -- --skip moltenvk::tests`): **`242 passed, 0 failed`**, `2` ignored, `10` filtered (`moltenvk::tests`)
  - `atrium-vk-icd` (`cargo test --lib`): **`97 passed, 0 failed`** (incl. `wave42_extensions_maintenance123_copy2_ff2_non_semantic_draw_params_f16i8_scalar_ubo_and_border_swizzle`)
- **Staged binary & reused Wave 38 kmod SHA-256s (`hostkey-r9700` `wave42-final`):**
  - `atrium_gpu_amd_pci.ko`: `b87a0f6fee3264aa7bfc8975001102a1a6495600f780b3e47c0a40ad53f88987`
  - `atrium_gpu_amd.ko`: `e256e427dc344f26961d31ac902225afabbdcc8bfb58bd937be2cdab8ed2a3bd`
  - `aqueduct-gpu-host`: `9aa63404a991c284cb541990e0011609041de2a0c8c0a26ec47ed5e1bba8d74b`
  - `libatrium_vk_icd.so`: `9632e2c6a34757e636d16c93d1cfb9b8c4240aa0e28492783f0f505feb37d220`
  - `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`
  - `deqp-vk`: `d8886cf8dc9d48cff73203a1390a0cd4aaee7d358c8504b90c0cf9b62fe76453`

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave42-final/`)

Atrium results from `hostkey-r9700:/root/evidence/wave42-final/` (`bench-wave42-final-r{0..3}.log`, FreeBSD 16.0-CURRENT VFIO) compared against the paired Linux Mesa 26.3.1 RADV baseline (`wave36-final/radv-run1..3.log`). All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `15/15`, `0` regressions**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium Wave 42 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`57.10 us`** `[57.10, 57.40, 52.06]` (cold `48.74 us`) | **`0.591x`** (`1.69x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.68 us`** `[4.72, 4.68, 4.64]` (cold `4.72 us`, `7,169.75` GFLOP/s `r2`) | **`0.518x`** (`1.93x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`52.04 us`** `[52.04, 52.02, 65.44]` (cold `52.16 us`, `10,316.50` GFLOP/s `r1`) | **`0.628x`** (`1.59x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`164.18 us`** `[164.26, 164.18, 163.72]` (cold `163.98 us`) | **`0.897x`** (`1.11x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.76 us`** `[1.76, 1.76, 1.76]` (cold `1.76 us`, `9,309.09` Mrays/s) | **`0.419x`** (`2.39x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.26 us`** `[328.26, 328.68, 327.90]` (cold `327.24 us`, `613.31` GB/s `r1`) | **`0.980x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`61.24 us`** `[61.24, 61.28, 61.24]` (cold `61.24 us`, `16,329.2` FPS) | **`0.713x`** (`1.40x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.40 us`** `[13.40, 13.40, 13.40]` (cold `13.44 us`, `19,562.99` Mrays/s) | **`0.620x`** (`1.61x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.12 us`** `[13.12, 13.12, 13.16]` (cold `13.12 us`, `19,980.49` Mrays/s) | **`0.547x`** (`1.83x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.16 us`** `[16.14, 16.20, 16.16]` (cold `16.12 us`, `27,770.30` Mrays/s `r3`) | **`0.420x`** (`2.38x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.34 us`** `[16.34, 16.32, 16.36]` (cold `16.44 us`, `22,974.82` Mrays/s `r3`) | **`0.454x`** (`2.20x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.32 us`** `[61.32, 61.32, 61.24]` (cold `61.28 us`, `16,307.9` FPS `r1`) | **`0.976x`** (`1.02x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.08 us`** `[16.08, 16.08, 16.10]` (cold `16.08 us`, `16,302.49` Mrays/s) | **`0.479x`** (`2.09x` faster) |
| `W14_DYNAMIC_RENDERING_MRT` | `76.96 us` `[77.04, 76.96, 76.88]` | **`67.24 us`** `[67.24, 67.22, 67.28]` (cold `67.28 us`) | **`0.874x`** (`1.14x` faster) |
| `W15_COMPUTE_TO_GFX_SYNC2` | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.76 us`** `[12.76, 12.76, 12.80]` (cold `12.76 us`) | **`0.901x`** (`1.11x` faster) |

---

## 5. Vulkan CTS Coverage (`wave42-final`, `0` Failures)

- **`wave42-cts.txt` (`400` strictly unseen zero-overlap unique cases against `5,829` prior unique cases across `25` prior files -> `6,229` cumulative unique cases):**
  - **Total:** **`Passed: 78/400 (19.5%)`**, **`Failed: 0/400 (0.0%)`**, **`Not supported: 322/400 (80.5%)`**, `Warnings: 0/400 (0.0%)`, `Waived: 0/400 (0.0%)` (executed count reconciled = `400`).
  - **Cumulative R9700 total (`Waves 5–42`, `26` `wave*.txt` files):** **`6,229` unique CTS cases** — **`2,988` Pass / `0` Fail / `3,267` NotSupported** across `6,255` case-runs.
  - **Per-suite breakdown (`cts-wave42-final.log`):**
    - `dEQP-VK.api`: `5` Pass, `0` Fail, `35` NotSupported (`40` cases)
    - `dEQP-VK.compute`: `2` Pass, `0` Fail, `42` NotSupported (`44` cases)
    - `dEQP-VK.draw`: `17` Pass, `0` Fail, `14` NotSupported (`31` cases)
    - `dEQP-VK.dynamic_rendering`: `0` Pass, `0` Fail, `30` NotSupported (`30` cases)
    - `dEQP-VK.mesh_shader`: `0` Pass, `0` Fail, `2` NotSupported (`2` cases)
    - `dEQP-VK.pipeline`: `11` Pass, `0` Fail, `71` NotSupported (`82` cases)
    - `dEQP-VK.ray_query`: `14` Pass, `0` Fail, `16` NotSupported (`30` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `14` Pass, `0` Fail, `16` NotSupported (`30` cases)
    - `dEQP-VK.renderpass2`: `7` Pass, `0` Fail, `23` NotSupported (`30` cases)
    - `dEQP-VK.spirv_assembly`: `4` Pass, `0` Fail, `3` NotSupported (`7` cases)
    - `dEQP-VK.ssbo`: `1` Pass, `0` Fail, `0` NotSupported (`1` case)
    - `dEQP-VK.subgroups`: `3` Pass, `0` Fail, `30` NotSupported (`33` cases)
    - `dEQP-VK.wsi`: `0` Pass, `0` Fail, `40` NotSupported (`40` cases)
- **Hardware health:** `VM_FAULTS=0`, `IDLE_OK=1` (`IDLE_SAMPLE #3`: `holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=12`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`, `KEEP_VFIO=1`.
