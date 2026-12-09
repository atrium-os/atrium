# RDNA4 Vulkan 1.3 Wave 33: 8 bpp `SW_MODE_64KB_2D` Tiling, MRT FP16 RB+ Export, `W15_COMPUTE_TO_GFX_SYNC2`, & +360 CTS Cases (`0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-09  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 33 closes the Wave 32 dynamic-rendering MRT gap (`116.38 us -> 84.42 us`), adds a new paired synchronization2 workload (`W15_COMPUTE_TO_GFX_SYNC2`), and sweeps **`+360`** strictly unseen CTS cases across `dynamic_rendering`, `synchronization2`, and `ray_tracing_pipeline` with **`0` failures**, uncapping and fixing 7 underlying compiler, register-encoding, and backend bugs along the way:

1. **8 bpp `SW_MODE_64KB_2D` Color Tiling & Per-Attachment MRT FP16 RB+ Export (`W14_DYNAMIC_RENDERING_MRT` `116.38 us -> 84.42 us`):**
   - Extended `atrium-vk-icd` (`is_color_8bpp` in `vkGetImageMemoryRequirements`: `R16G16B16A16_{UNORM,SNORM,UINT,SINT,SFLOAT}`, `R32G32_{UINT,SINT,SFLOAT}` using `128x64` tiles / `65,536` alignment) and `aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs` (`compute_image_footprint` `bpp == 4 || bpp == 8`, plus `build_detile_64kb_2d_8bpp_spv` / `build_retile_64kb_2d_8bpp_spv` compute kernels using `Rg32ui` + `StorageImageExtendedFormats`).
   - Enabled per-attachment FP16 RB+ export for `R16G16B16A16_SFLOAT` alongside `R8G8B8A8_UNORM` in MRT passes while keeping `R32_UINT` integer attachments unexported as FP16.
   - **Verified speedup:** Atrium `W14_DYNAMIC_RENDERING_MRT` drops from **`116.38 us`** (Wave 32) to **`84.42 us`** 3-run warm GPU median (`83.38 us` cold), cutting the gap to Mesa 26.3.1 RADV (`77.28 us`) from `~39 us` down to **`7.14 us`**.
2. **Paired `W15_COMPUTE_TO_GFX_SYNC2` Workload (`atrium-vk-icd/examples/rdna4_perf_parity_bench.rs`):**
   - Enabled `VkPhysicalDeviceVulkan13Features::synchronization2` in `VkCtx` and added **`W15_COMPUTE_TO_GFX_SYNC2`** (`--broaden` / `--broaden-only`): `64` compute quads writing vertex/color data to SSBOs followed by `vkCmdPipelineBarrier2` (`BufferMemoryBarrier2` + `ImageMemoryBarrier2`) consumed by a 1080p dynamic-rendering graphics draw with corner/center readback verification.
   - **Verified baseline:** `ALL_PASS` on both Mesa 26.3.1 RADV (**`14.16 us`** GPU median, `65.4 us` wall) and Atrium (**`52.39 us`** warm GPU median, `50.78 us` cold, `105.3 us` wall), establishing the Wave 34 compute-to-gfx synchronization optimization target.
3. **Seven Root-Cause CTS Fixes Uncovered by `wave33-cts.txt`:**
   - **Fix 1 (`ray_tracing_pipeline.builtin.raytmaxext.miss_triangles`):** Set `override_ray_tmax: Some(t_max)` only inside `dispatch_miss` (`atrium-rdna4-compiler/src/rt.rs`) so miss shaders read `OpTraceRayKHR`'s `Tmax` parameter as `gl_RayTmaxEXT`.
   - **Fix 2 (`synchronization2.op.single_queue.barrier.write_ssbo_compute_read_copy_buffer.buffer_262144`):** In `FrameOp::CopyBuffer`'s non-deferred DMA branch (`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`), set `dst_buf.gpu_touched = true`, flush pending compute when needed (`cs_partial_flush`), and emit `comp_blob.acquire_all()` before `dma_copy`; mark `cb.has_device_write_work = true` in `vkCmdCopyBuffer` / `vkCmdCopyBuffer2` (`atrium-vk-icd/src/lib.rs`).
   - **Fix 3 (`unused_clear_attachments.colorunused_colorused...`):** Added `ColorFormat::Unused` in `atrium-rdna4-cmd/src/graphics.rs` with sparse slot validation/emission/blend-disable, converted `ActiveRenderPass.color_ids` to `Vec<Option<ResourceId>>` (`direct.rs`), and skipped FP16 export packing on `Unused` attachments.
   - **Fix 4 (`gl_SampleMask[0]` fragment output):** Wired `BuiltIn SampleMask` output across `atrium-spv-ir`, `atrium-spv-frontend`, `atrium-gir`, and `atrium-rdna4-compiler/src/isel.rs` (merged `TGT_MRTZ` `[depth, None, sample_mask, None]`), plus `DB_SHADER_CONTROL.MASK_EXPORT_ENABLE` (bit `8`) in `atrium-rdna4-cmd/src/graphics.rs`.
   - **Fix 5 (`Tex2DArray` views in `ResolveImage`):** Accepted `Tex2D | Tex2DArray` views with `src_layer` offset validation in `FrameOp::ResolveImage` (`direct.rs`).
   - **Fix 6 (`resolve_level_4` subresource mip descriptor alignment):** Updated `ResolveImage` `dst_desc` in `direct.rs` to pass the backing image's full mip chain (`va: layer_va`, `width: t.width`, `height: t.height`, full `pitch_bytes`, `base_level/last_level: dst_mip`, `mip_levels: t.mip_levels`) so `descriptors.rs` applies `is_128b_linear = true` instead of rejecting mip-4's 128B-aligned `sub_pitch` under 256B mip0 rules.
   - **Fix 7 (`SPI_SHADER_Z_FORMAT` encoding for MRTZ channel 2):** Corrected `SPI_SHADER_Z_FORMAT` when `ps_writes_sample_mask` is set (`atrium-rdna4-cmd/src/graphics.rs`) from `3` (`SPI_SHADER_32_AR`, 2-channel, drops channel 2) to **`9`** (`SPI_SHADER_32_ABGR`, matching Mesa 26.3.1 RADV `amdgfxregs.json`), fixing `dEQP-VK.dynamic_rendering.primary_cmd_buff.suballocation.multisample_resolve.r16g16_sfloat.samples_4_resolve_level_4` (`Empty sample mask`).
4. **Zero-Overlap `wave33-cts.txt` (`+360` Unseen Cases, `0` Failures):**
   - Curated `360` strictly unseen CTS cases (`0` overlap with `2,469` prior unique cases) across `dynamic_rendering.primary_cmd_buff`, `synchronization2.op`, and `ray_tracing_pipeline`: **`195/360` (`54.2%`) Pass, `0/360` (`0.0%`) Fail, `165/360` (`45.8%`) NotSupported**, bringing cumulative coverage to **`2,203` Pass / `0` Fail / `652` NotSupported** across **`2,829` unique CTS cases** (`2,855` case-runs).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V IR & Frontend | Added `Function::sample_mask_output` / `sample_mask_var` for fragment `Output` `BuiltIn SampleMask` | `atrium-spv-ir/src/lib.rs`, `atrium-spv-frontend/src/{functions.rs,interface.rs}` |
| GIR Builder | Added `OutputKind::SampleMask` + updated test fixture `spv::Function` structs | `atrium-gir/src/{lib.rs,build.rs}`, `atrium-gir/tests/{bindless,interp,multiview_subpass,security_regressions,wave20a_subgroups,wave20b_texel_buffers}.rs` |
| RDNA4 Compiler | Merged `TGT_MRTZ` `[depth, None, mask, None]` + test (`isel.rs`); set `override_ray_tmax` in `dispatch_miss` only + test (`rt.rs`) | `atrium-rdna4-compiler/src/{isel.rs,rt.rs}`, `atrium-rdna4-compiler/tests/{graphics_ext,images_and_rt}.rs` |
| RDNA4 Cmd | Added `ColorFormat::Unused` sparse MRT support, `MASK_EXPORT_ENABLE` (bit 8), and `SPI_SHADER_Z_FORMAT = 9` (`SPI_SHADER_32_ABGR`) + unit test (`wave33_unused_mrt_slots_and_sample_mask_regs`) | `atrium-rdna4-cmd/src/graphics.rs` |
| Aqueduct GPU Host | Fixed `CopyBuffer` compute flush/acquire, `ActiveRenderPass` sparse `Option<ResourceId>` colors, `Tex2DArray` + full-mip `ResolveImage` descriptors (`direct.rs`), and 8 bpp `64KB_2D` detile/retile + `ps_writes_sample_mask` bit (`direct_wave_a.rs`) | `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}` |
| Vulkan ICD & Bench | Added `is_color_8bpp` `64KB_2D` memory requirements, `has_device_write_work` in `vkCmdCopyBuffer{,2}`, and `W15_COMPUTE_TO_GFX_SYNC2` (`synchronization2` enabled in `VkCtx`) | `atrium-vk-icd/src/lib.rs`, `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` |

---

## 3. Post-Final-Edit Host Verification & License Audit

All 7 modified crates passed host tests (**`614` passed, `0` failed** across `--lib` and clean integration targets, with `2` loader integration tests ignored, `10` Metal `moltenvk::tests` skipped via `--skip moltenvk::tests` on headless macOS, and `1` pre-existing unrelated failure in `atrium-vk-icd` `tests/end_to_end.rs::checked_map_returns_the_read_error_without_publishing_a_pointer`) and permissive license auditing **after the final code edit**:

- **License audit (`python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host atrium-vk-icd`):**
  - **`7 lockfiles, 219 crate versions, 0 failing, 0 not checked`**
- **Host test suites:**
  - `atrium-spv-ir`: builds cleanly (`0` unit tests)
  - `atrium-spv-frontend`: **`64` passed across all lib & integration targets (`16+2+5+2+3+5+6+3+4+1+12+1+2+2`), `0` failed**
  - `atrium-gir`: **`48` passed across all lib & integration targets (`3+1+4+4+3+13+3+4+7+2+1+2+1`), `0` failed**
  - `atrium-rdna4-compiler`: **`119` passed across all lib & integration targets (`10+6+4+1+1+7+10+5+4+34+6+2+18+6+4+1`), `0` failed**
  - `atrium-rdna4-cmd`: **`58` passed (`50` lib + `8` `dispatch`), `0` failed**
  - `atrium-vk-icd --lib`: **`91` passed, `0` failed** (`tests/end_to_end.rs`: `32` passed including `cmd_pipeline_barrier2_records_frame_op_with_extracted_masks`; `1` pre-existing failure in `checked_map_returns_the_read_error_without_publishing_a_pointer`)
  - `aqueduct-gpu-host --lib -- --skip moltenvk::tests`: **`234` passed, `0` failed, `2` ignored (`retained::loader_test::*`), `10` `moltenvk::tests` filtered out**

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700`, `W1..W15 --broaden`)

Paired measurements compare **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** against **FreeBSD 16.0-CURRENT VFIO Atrium (`guest-cmd.log`)** across 3 warm runs (`run 1..3`) stored in `hostkey-r9700:/root/evidence/wave33-final/`. All 15 workloads printed `PASS` across cold (`run_id=0`) and all 3 warm runs:

| Workload | Mesa 26.3.1 RADV (`gpu_med_us` / wall / perf) | Atrium (`gpu_med_us` / wall / perf) | Atrium vs RADV (`gpu_med_us`) |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `91.58 us` (`173.2 us` wall, `3.54x`) | `64.92 us` (`116.6 us` wall, `3.81x`; cold `45.82 us`) | **`1.41x` faster** (`0.71x`) |
| `W2_COMPUTE` | `8.68 us` (`44.2 us` wall, `3,865.72` GFLOP/s) | `4.68 us` (`44.1 us` wall, `7,169.75` GFLOP/s; cold `4.68 us`) | **`1.85x` faster** (`0.54x`) |
| `W5_SUSTAINED_COMPUTE` | `80.22 us` (`178.6 us` wall, `6,692.48` GFLOP/s) | `65.34 us` (`118.5 us` wall, `8,216.57` GFLOP/s; cold `49.28 us`) | **`1.23x` faster** (`0.81x`) |
| `W3_GRAPHICS` | `176.36 us` (`244.4 us` wall) | `164.84 us` (`215.9 us` wall; cold `166.24 us`) | **`1.07x` faster** (`0.93x`) |
| `W4_RT_RAY_QUERY` | `4.08 us` (`37.9 us` wall, `4,015.69` Mrays/s) | `1.74 us` (`44.4 us` wall, `9,416.09` Mrays/s; cold `1.74 us`) | **`2.34x` faster** (`0.43x`) |
| `W6_VRAM_BW` | `333.16 us` (`554.8 us` wall, `604.29` GB/s) | `328.46 us` (`431.9 us` wall, `612.94` GB/s; cold `327.28 us`) | **`1.01x` faster** (`0.99x`) |
| `W7_MULTI_DRAW_1080P` | `85.96 us` (`172.1 us` wall, `11,633.3` FPS) | `62.32 us` (`158.6 us` wall, `16,046.2` FPS; cold `62.18 us`) | **`1.38x` faster** (`0.72x`) |
| `W8_RT_HEAVY` | `21.12 us` (`58.3 us` wall, `12,412.12` Mrays/s) | `13.40 us` (`54.8 us` wall, `19,562.99` Mrays/s; cold `13.40 us`) | **`1.58x` faster** (`0.63x`) |
| `W9_RT_PIPELINE` | `23.40 us` (`59.6 us` wall, `11,202.74` Mrays/s) | `13.12 us` (`56.2 us` wall, `19,980.49` Mrays/s; cold `13.04 us`) | **`1.78x` faster** (`0.56x`) |
| `W10_RT_MULTIBOUNCE` | `37.60 us` (`73.9 us` wall, `11,935.32` Mrays/s) | `16.14 us` (`59.3 us` wall, `27,804.71` Mrays/s; cold `16.12 us`) | **`2.33x` faster** (`0.43x`) |
| `W11_RT_MULTI_HITGROUP` | `35.08 us` (`71.7 us` wall, `10,714.60` Mrays/s) | `16.32 us` (`59.4 us` wall, `23,031.13` Mrays/s; cold `16.32 us`) | **`2.15x` faster** (`0.47x`) |
| `W12_INDIRECT_DRAW_1080P` | `61.26 us` (`101.8 us` wall, `16,323.9` FPS) | `62.40 us` (`121.1 us` wall, `16,025.6` FPS; cold `62.20 us`) | **`0.98x`** (`1.02x`, within `1.14 us`) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.66 us` (`76.5 us` wall, `7,788.00` Mrays/s) | `16.06 us` (`58.9 us` wall, `16,322.79` Mrays/s; cold `16.08 us`) | **`2.10x` faster** (`0.48x`) |
| `W14_DYNAMIC_RENDERING_MRT` | `77.28 us` (`190.5 us` wall) | **`84.42 us`** (`240.3 us` wall; cold `83.38 us`) | **`0.92x`** (`1.09x`, down from `116.38 us` -> `7.14 us` gap) |
| **`W15_COMPUTE_TO_GFX_SYNC2`** | **`14.16 us` (`65.4 us` wall)** | **`52.39 us`** (`105.3 us` wall; cold `50.78 us`) | **`0.27x`** (`3.70x`, Wave 34 target) |

---

## 5. Vulkan CTS Coverage (`wave33-final`, `0` Failures)

- **`wave33-cts.txt` (`360` unique unseen cases, `0` duplicates, `0` overlap against `2,469` unique prior cases):**
  - **Total:** **`Passed: 195/360 (54.2%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 165/360 (45.8%)`**, `Warnings: 0/360`, `Waived: 0/360`.
  - **Per-suite breakdown (`360` cases):**
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff`: **`32` Pass / `88` NotSupported / `0` Fail** (`120` cases)
    - `dEQP-VK.ray_tracing_pipeline`: **`115` Pass / `5` NotSupported / `0` Fail** (`120` cases — `.barrier` `46/46`, `.builtin` `36` Pass / `5` NS, `.shader_binding_table` `27/27`, `.trace_rays_cmds` `3/3`, `.trace_rays_cmds_maintenance_1` `2/2`, `.trace_rays_indirect2` `1/1`)
    - `dEQP-VK.synchronization2.op`: **`48` Pass / `72` NotSupported / `0` Fail** (`120` cases)
- **Cumulative tracked CTS (Waves 10–33):** **`2,203` Pass / `0` Fail / `652` NotSupported** across **`2,829`** strictly deduplicated unique test names (`2,855` total tracked wave case-runs).

---

## 6. Bare-Metal Gates, Soak & Hardware Health (`/root/evidence/wave33-final/`)

- **Regression gates (VFIO FreeBSD guest):**
  - `rdna4-direct-gate` (`W1..W6`): **`6/6 ALL PASS`**
  - `rdna4-vulkan-rt-gate` (`G1..G6`): **`6/6 ALL PASS`**
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**
- **Multi-VMID stress soak:** `4`-client concurrent `x20` rounds -> **`4/4 SOAK_PASS (completed=100%)`**.
- **Kernel, teardown & GPU health:** **`VM_FAULTS=0`**, **`IDLE_CHECK PASS`** (`holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), PCI restored cleanly (`03:00.0` `amdgpu`, `03:00.1` `snd_hda_intel`).
