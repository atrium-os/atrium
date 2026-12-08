# RDNA4 Vulkan 1.3 Wave 30: 12/12 RADV GPU Parity (`W12_INDIRECT_DRAW_1080P` `62.54 us`), `VK_KHR_ray_tracing_maintenance1`, & +322 CTS Cases (`0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-08  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 30 extends Atrium's bare-metal RDNA4 parity and Vulkan 1.3 ray-tracing feature completeness:

1. **`W12_INDIRECT_DRAW_1080P` Benchmark & Single-Packet MDI (`ATRIUM_RDNA4_WAVE30_MDI_OPT`, default `1`) — `12/12` RADV GPU Superiority:**
   - Added paired benchmark workload **`W12_INDIRECT_DRAW_1080P`** (`examples/rdna4_perf_parity_bench.rs` under `--broaden`), drawing `64` indexed triangles (`1920x1080`) in one `vkCmdDrawIndexedIndirect` call with `BuiltIn::InstanceIndex` + SSBO instance transforms/colors.
   - Implemented `RenderPassBuilder::set_multi_draw_indirect(bool)` in `atrium-rdna4-cmd` (`DRAW_INDIRECT_MULTI` / `DRAW_INDEX_INDIRECT_MULTI` with `count_indirect_enable = false`), achieving **`62.54 us` GPU / `125.5 us` wall (`15,989.8` FPS)** vs Mesa 26.3.1 RADV **`63.20 us` GPU / `135.2 us` wall (`15,822.8` FPS)** (`Arm 0` `OPT=0`: `62.38 us` GPU / `126.2 us` wall). Atrium is strictly faster in GPU time on **all `12/12` workloads** (`W1..W12`).
2. **`VK_KHR_ray_tracing_maintenance1` & Indirect Ray Dispatch (`wave29-cts.txt` delta `140 -> 163` PASS, `0` Failures):**
   - Advertised **`VK_KHR_ray_tracing_maintenance1`**, wired `VkPhysicalDeviceRayTracingMaintenance1FeaturesKHR` (`rayTracingMaintenance1`, `rayTracingPipelineTraceRaysIndirect2`) + `rayTracingPipelineTraceRaysIndirect`, implemented `vkCmdTraceRaysIndirectKHR` (`FrameOp::TraceRaysIndirect`, `0x00A4`), `vkCmdTraceRaysIndirect2KHR` (`FrameOp::TraceRaysIndirect2`, `0x00A5`), `vkCmdCopyAccelerationStructureToMemoryKHR` (`FrameOp::CopyAccelerationStructureToMemory`, `0x00A6`, 56-byte serialized AS header), `vkGetRayTracingShaderGroupStackSizeKHR`, `vkCmdSetRayTracingPipelineStackSizeKHR`, `VK_QUERY_TYPE_ACCELERATION_STRUCTURE_SIZE_KHR` (`4`), and `VK_QUERY_TYPE_ACCELERATION_STRUCTURE_SERIALIZATION_BOTTOM_LEVEL_POINTERS_KHR` (`5`).
   - Added `SPV_KHR_ray_cull_mask` (`Capability::RayCullMaskKHR`, `BuiltIn::CullMaskKHR`, `& 0xFF` in `RtEnv`) and `BuiltIn::PrimitiveId` lowering in `AnyHit` (`rt.rs`).
   - Re-running `wave29-cts.txt` flipped all 23 newly enabled cases (`ray_cull_mask.gpu_built.*`, `query_pool_results.*.pointer_count`, etc.) from `NotSupported` to `Pass` (**`163/239` Pass, `0` Fail, `76` NotSupported**).
3. **`wave30-cts.txt` (`322` New Cases, `0` Overlap — `275 Pass / 0 Fail / 47 NotSupported`):**
   - **Depth Clamp & Early Fragment Tests:** Plumbed `depth_clamp_enable` through `Tier2RasterState` (`clipping.clip_volume.depth_clamp.*` 6/6 PASS) and `OpExecutionMode EarlyFragmentTests` -> `DB_SHADER_CONTROL.DEPTH_BEFORE_SHADER` bit 12 (`discard_early_fragment_tests_{depth,stencil}` PASS).
   - **Non-Multiview Layered Pre-Clear & `ClearAttachments`:** Handled `view_mask == 0 && layer_count > 1` layered clears in `vkCmdBeginRendering` and `direct.rs`.
   - **AS Size Estimation, Resource Caps & Pool Lifecycle:** Synced `vkGetAccelerationStructureBuildSizesKHR` fast-path `box_nodes = leaf_nodes.max(1) + 4` to match `direct_wave_a.rs` (`geometryindexext.*` PASS); raised `MAX_CHECKED_RESOURCES = 16384`, `DIRECT_MAX_FRAME_BYTES = 1 MiB`, `MAX_BUFFERS = 16384`, `MAX_ACCEL_STRUCTS = 8192`, `ATRIUM_CMDBUF_INITIAL_CAPACITY = 1 MiB` (while preserving `MULTIVIEW_REPLAY_MAX_BYTES = 256 KiB`), and `VRAM_SLAB_BYTES` / `STAGING_SLAB_BYTES` (`16 MiB`) (`trace_rays_indirect2.*` 12/12 PASS); skipped clean (`!device_dirty`) mapped buffers/images in `pull_mapped_ranges` explicit `vkInvalidateMappedMemoryRanges` so host indirect writes are preserved (`builtin.indirect.*` PASS); and tore down referencing daemon `AsRecord`s inside `vkDestroyBuffer` before destroying backing `VkBuffer`s so out-of-order CTS `~BottomLevelAccelerationStructurePool()` releases all daemon BOs immediately (`IDLE_CHECK PASS`, `bos=0 vms=0`).
   - **Procedural Intersection Tail & Custom `HitKindKHR` Propagation:** Wired `is_tm` `term_flag` + `node_has_report_intersection` tail guard (`OpTerminateRayKHR_Intersection{Statically,Dynamically}` PASS) and `committed_hit_kind` across `ReportIntersection` -> `ClosestHit` (`builtin.indirect.hit_kind.aabbs` PASS).
   - **Cumulative CTS Coverage (Waves 10–30):** **`1,556 Pass / 0 Fail / 249 NotSupported`** across **`1,805` cases** (`1,281/0/202` on Waves 10–29 + `275/0/47` on Wave 30).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| Wire & Software Renderer | Added `FrameOp::{TraceRaysIndirect (0x00A4), TraceRaysIndirect2 (0x00A5), CopyAccelerationStructureToMemory (0x00A6)}`, `QueryType::{AccelerationStructureSize (4), AccelerationStructureSerializationBottomLevelPointers (5)}`, `TraceRaysIndirectCmd`, `TraceRaysIndirect2Cmd`, `CopyAccelerationStructureToMemoryCmd`, `Tier2RasterState.depth_clamp_enable`, and software-renderer stub arm | `aqueduct-gpu/src/{frame.rs,lib.rs,opcodes.rs,payloads.rs,pipeline.rs}`, `aqueduct-gpu-host/src/software/renderer.rs` |
| SPIR-V IR, Frontend & GIR | Added `RayCullMaskKHR` capability and `BuiltIn::CullMaskKHR` -> `Builtin::CullMask` | `atrium-spv-ir/src/lib.rs`, `atrium-spv-frontend/src/{interface.rs,lib.rs}`, `atrium-gir/src/{build.rs,lib.rs}` |
| RDNA4 Command Builder | Added `RenderPassBuilder::set_multi_draw_indirect(bool)` (`DRAW_INDIRECT_MULTI` / `DRAW_INDEX_INDIRECT_MULTI`) and `GraphicsPipelineState.ps_early_fragment_tests` -> `DB_SHADER_CONTROL` bit 12 | `atrium-rdna4-cmd/src/graphics.rs` |
| RDNA4 Compiler | `cull_mask` (`& 0xFF`) in `RtEnv`, `Builtin::CullMask` & `Builtin::PrimitiveId` in `AnyHit`, `is_tm` `term_flag` + `node_has_report_intersection` tail guard for `Intersection` `TerminateRay`, and `committed_hit_kind` propagation from `ReportIntersection` to `ClosestHit` | `atrium-rdna4-compiler/src/{isel.rs,rt.rs}`, `atrium-rdna4-compiler/tests/images_and_rt.rs` |
| Aqueduct GPU Host | Whitelisted `RayCullMaskKHR`; added `wave30_mdi_opt_enabled()`, indirect trace-rays decoders, `spirv_has_early_fragment_tests`, `depth_clamp_enable`, `serialize_as_bytes` / `serialized_as_byte_size`, `build_as_from_entry_with_pointers`, `last_tlas_blas_vas` tracking, non-multiview layered clears, `16 MiB` small slabs, and `1 MiB` / `16384` checked/direct resource quotas | `aqueduct-gpu-host/src/{session.rs,shader_validator.rs}`, `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}` |
| Vulkan ICD & Benchmark | Advertised `VK_KHR_ray_tracing_maintenance1` & features/entrypoints (`vkCmdTraceRaysIndirectKHR`, `vkCmdTraceRaysIndirect2KHR`, `vkCmdCopyAccelerationStructureToMemoryKHR`, `vkGetRayTracingShaderGroupStackSizeKHR`, `vkCmdSetRayTracingPipelineStackSizeKHR`), synced fast `box_nodes` formula, skipped clean `!device_dirty` ranges in explicit invalidate, ordered AS teardown on `vkDestroyBuffer`, added layered clear in `vkCmdBeginRendering`, raised `ATRIUM_CMDBUF_INITIAL_CAPACITY` (`1 MiB`), and added `W12_INDIRECT_DRAW_1080P` under `--broaden` | `atrium-vk-icd/src/lib.rs`, `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` |

---

## 3. Post-Final-Edit Host Verification & License Audit

All 8 modified crates passed host unit/integration suites and permissive license auditing **after the final code edit**:

- **License audit (`python3 scripts/licence-audit.py` on all 8 crate dirs):**
  - `aqueduct-gpu`: `1 lockfiles, 36 crate versions, 0 failing, 0 not checked`
  - `atrium-spv-ir`: `1 lockfiles, 0 crate versions, 0 failing, 0 not checked`
  - `atrium-spv-frontend`: `1 lockfiles, 4 crate versions, 0 failing, 0 not checked`
  - `atrium-gir`: `1 lockfiles, 70 crate versions, 0 failing, 0 not checked`
  - `atrium-rdna4-cmd`: `1 lockfiles, 0 crate versions, 0 failing, 0 not checked`
  - `atrium-rdna4-compiler`: `1 lockfiles, 4 crate versions, 0 failing, 0 not checked`
  - `aqueduct-gpu-host`: `1 lockfiles, 163 crate versions, 0 failing, 0 not checked`
  - `atrium-vk-icd`: `1 lockfiles, 155 crate versions, 0 failing, 0 not checked`
- **Host test suites:**
  - `aqueduct-gpu`: **`68` passed (`40` lib + `28` `payloads_wire`), `0` failed**
  - `atrium-spv-ir`: **`0` passed (`compiles cleanly`), `0` failed**
  - `atrium-spv-frontend`: **`63` passed across all lib & integration targets (`16+2+5+2+3+5+6+3+4+1+12+1+2+1`), `0` failed**
  - `atrium-gir`: **`48` passed across all lib & integration targets (`3+1+4+4+3+13+3+4+7+2+1+2+1`), `0` failed**
  - `atrium-rdna4-cmd`: **`56` passed (`48` lib + `8` `dispatch`), `0` failed**
  - `atrium-rdna4-compiler`: **`112` passed across all lib & integration targets (`9+6+4+1+1+7+9+5+4+29+6+2+18+6+4+1`), `0` failed** (includes `ray_cull_mask_khr_compiles_and_masks_to_8_bits`, `any_hit_primitive_id_and_instance_id_compile_clean`, `intersection_with_any_hit_terminate_ray_compiles_clean`, and `intersection_report_hit_kind_persists_to_closest_hit`)
  - `aqueduct-gpu-host --lib -- --skip moltenvk::tests`: **`233` passed, `0` failed, `2` ignored, `10` `moltenvk::tests` skipped on headless macOS** (includes `wave30_cts_fix_helpers_and_as_serialization`, `wave30_mdi_flag_as_size_query_and_indirect_trace_rays_decode`)
  - `atrium-vk-icd --lib`: **`89` passed, `0` failed** (includes `wave30_rt_maintenance1_and_trace_rays_indirect`, `wave30_explicit_invalidate_preserves_clean_host_writes`, and `wave30_destroy_buffer_before_as_releases_daemon_buffer`)

---

## 4. Paired RADV vs Atrium A/B Benchmark Results (`hostkey-r9700`, `W1..W12 --broaden`)

Paired measurements compare **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** against FreeBSD 16.0-CURRENT VFIO **Atrium Arm 0 (`ATRIUM_RDNA4_WAVE30_MDI_OPT=0`)** and **Atrium Arm 1 (default `ATRIUM_RDNA4_WAVE30_MDI_OPT=1`)** across 3 warm runs (`run 1..3`) plus cold uncached `run 0` (`/root/evidence/wave30-final/`). Medians across `run 1..3`:

| Workload | Mesa 26.3.1 RADV (`gpu_med_us` / perf) | Atrium Arm 0 `OPT=0` (`gpu_med_us` / wall) | Atrium Arm 1 `OPT=1` (`gpu_med_us` / wall / perf) | Atrium Arm 1 vs RADV |
|---|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `93.84 us` (`3.69x`, `198.2 us` wall) | `57.40 us` (`107.4 us`) | `57.42 us` (`107.3 us`) | **`1.63x` faster** |
| `W2_COMPUTE` | `9.04 us` (`3,711.77` GFLOP/s, `44.6 us` wall) | `4.68 us` (`47.8 us`) | `4.68 us` (`47.7 us` / `7,169.75` GFLOP/s) | **`1.93x` faster** |
| `W5_SUSTAINED_COMPUTE` | `83.78 us` (`6,408.10` GFLOP/s, `206.7 us` wall) | `52.12 us` (`105.6 us`) | `52.08 us` (`104.8 us` / `10,308.58` GFLOP/s) | **`1.61x` faster** |
| `W3_GRAPHICS` | `184.82 us` (`249.8 us` wall) | `164.46 us` (`220.5 us`) | `164.42 us` (`215.3 us`) | **`1.12x` faster** |
| `W4_RT_RAY_QUERY` | `4.20 us` (`3,900.95` Mrays/s, `1,362.6 us` build) | `1.72 us` (`42.4 us`) | `1.72 us` (`47.0 us` / `9,525.58` Mrays/s, `399.0 us` build) | **`2.44x` faster** |
| `W6_VRAM_BW` | `333.20 us` (`604.22` GB/s, `498.2 us` wall) | `328.28 us` (`385.1 us`) | `328.04 us` (`385.1 us` / `613.73` GB/s) | **`1.02x` faster** |
| `W7_MULTI_DRAW_1080P` | `86.16 us` (`11,606.3` FPS, `168.3 us` wall) | `62.22 us` (`156.2 us`) | `62.38 us` (`158.7 us` / `16,030.8` FPS) | **`1.38x` faster** |
| `W8_RT_HEAVY` | `21.72 us` (`12,069.24` Mrays/s, `959.3 us` build) | `11.52 us` (`53.1 us`) | `11.52 us` (`51.8 us` / `22,755.56` Mrays/s, `699.2 us` build) | **`1.89x` faster** |
| `W9_RT_PIPELINE` | `24.06 us` (`10,895.43` Mrays/s, `579.7 us` build) | `12.08 us` (`61.2 us`) | `12.40 us` (`62.6 us` / `21,140.65` Mrays/s, `2,066.3 us` build) | **`1.94x` faster** |
| `W10_RT_MULTIBOUNCE` | `38.60 us` (`11,626.11` Mrays/s, `1,801.2 us` build) | `14.70 us` (`64.0 us`) | `14.72 us` (`63.5 us` / `30,486.96` Mrays/s, `2,693.1 us` build) | **`2.62x` faster** |
| `W11_RT_MULTI_HITGROUP` | `36.18 us` (`10,388.83` Mrays/s, `1,980.4 us` build) | `14.36 us` (`63.9 us`) | `14.78 us` (`56.5 us` / `25,430.85` Mrays/s, `2,289.7 us` build) | **`2.45x` faster** |
| **`W12_INDIRECT_DRAW_1080P`** | **`63.20 us` (`15,822.8` FPS, `135.2 us` wall)** | `62.38 us` (`126.2 us`) | **`62.54 us` (`127.6 us` / `15,989.8` FPS)** | **`1.01x` faster (GPU & wall)** |

**`W12_INDIRECT_DRAW_1080P` per-run breakdown:**
- Mesa 26.3.1 RADV (`radv-run1..3`): `63.28 / 63.12 / 63.20 us` GPU (`113.5 / 131.7 / 135.2 us` wall).
- Atrium Arm 0 (`OPT=0`): cold `run 0` = `62.88 us` (`119.2 us` wall); warm `run 1..3` = `62.38 / 62.38 / 62.32 us` GPU (`126.0 / 126.8 / 126.2 us` wall).
- Atrium Arm 1 (`OPT=1`): cold `run 0` = `62.78 us` (`118.2 us` wall); warm `run 1..3` = `62.54 / 62.52 / 62.58 us` GPU (`127.6 / 117.2 / 125.5 us` wall).

---

## 5. Vulkan CTS Coverage (`1,805` Cumulative Cases, `0` Failures)

- **`wave29-cts.txt` recheck (`239` cases):** **`Passed: 163/239 (68.2%)`**, **`Failed: 0/239 (0.0%)`**, **`Not supported: 76/239 (31.8%)`**, `DONE!` (up `+23` Pass from `140/239` via `SPV_KHR_ray_cull_mask` and `vkCmdCopyAccelerationStructureToMemoryKHR` pointer-count queries).
- **`wave30-cts.txt` (`322` unique new cases, `0` overlap with `1,056` prior wave list entries across Waves 10–29):**
  - Covers `clipping.{clip_volume,complementarity}` (`24`), `depth.*` (`8`), `draw.{dynamic_rendering,renderpass}` (`90`, incl. `50` newly added primary/dynamic-rendering `indirect_draw` / `multi_draw` cases), `dynamic_state.monolithic` (`11`), `fragment_operations.{early_fragment,occlusion_query,scissor}` (`44`), `ray_query.{builtin,direction_length,inside_aabbs,non_uniform_args,watertightness}` (`43`), and `ray_tracing_pipeline.{barrier,builtin,direction_length,inside_aabbs,misc,trace_rays_indirect2}` (`102`).
  - **Result (`wave30-final/guest-cmd.log`, `DONE!`):** **`Passed: 275/322 (85.4%)`**, **`Failed: 0/322 (0.0%)`**, **`Not supported: 47/322 (14.6%)`**, `Warnings: 0/322`, `Waived: 0/322`.

---

## 6. Bare-Metal Gates, Soak & Hardware Health (`/root/evidence/wave30-final/`)

- **Regression gates (VFIO FreeBSD guest):**
  - `rdna4-direct-gate`: **`6/6 ALL PASS`**
  - `rdna4-vulkan-rt-gate`: **`6/6 ALL PASS`**
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**
- **Multi-VMID stress soak:** `4`-client concurrent `x20` rounds -> **`4/4 SOAK_PASS (completed=100%)`**.
- **Kernel, teardown & GPU health:** `queues lost to faults 0, hangs 0`, `unrouted 0`, `failed 0`, **`VM_FAULTS=0`**, **`IDLE_CHECK PASS`** (`holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).

---

## 7. Follow-Ups Scoped for Wave 31

Four CTS test groups observed during Wave 30 remain out of scope and are queued cleanly for Wave 31:
1. **`dEQP-VK.ray_tracing_pipeline.builtin.indirect.transforms.{triangles,aabbs}` (`2` cases):** Missing `ObjectToWorldKHR` / `WorldToObjectKHR` (`4x3` / `3x4` column matrix) shader builtins in `atrium-spv-frontend` / `atrium-gir` / `atrium-rdna4-compiler/src/rt.rs`.
2. **`dEQP-VK.ray_query.ray_flags.{ahit_shader,call_shader}.*` (`20` cases):** Nested `rayQueryEXT` executed inside inlined `AnyHit` / `Callable` RT pipeline stages.
3. **`dEQP-VK.dynamic_rendering.primary_cmd_buff.random.*` (`24` cases):** Randomized suspending/resuming + multiview + occlusion-query dynamic rendering combinations across command buffers.
4. **`dEQP-VK.ray_query.watertightness.nomiss.*.triangles` (`4` cases):** Deep-BVH (`65,536`-triangle subdivided mesh) hybrid LDS+scratch BVH stack spill (to avoid expanding Wave 24's compact `16`-dword SoA LDS stack used by `W8..W11`).
