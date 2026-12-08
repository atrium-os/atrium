# RDNA4 Vulkan 1.3 Wave 29: 11/11 RADV GPU Parity (`W7_MULTI_DRAW_1080P` `62.00 us`) & 239-Case RT / Ray-Query / Descriptor-Indexing CTS

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-08  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 29 achieves **11/11 workload GPU-time superiority over Linux Mesa 26.3.1 RADV** (`W1..W11 --broaden`), eliminates multi-draw PM4/host/DB-flush bottlenecks in `W7_MULTI_DRAW_1080P`, and passes **100% of runnable cases across 239 new Vulkan 1.3 & ray tracing CTS tests (`140 Pass / 0 Fail / 99 NotSupported`)**, expanding cumulative RDNA4 CTS coverage to **15 suites / 1,483 cases (`1,258 Pass / 0 Fail / 225 NotSupported`)**:

1. **`W7_MULTI_DRAW_1080P` Multi-Draw GPU & Wall Optimization (`ATRIUM_RDNA4_WAVE29_OPT`, default `1`):**
   - **PM4 Draw-State Deduplication (`atrium-rdna4-cmd`):** Tracks `last_index_type`, `last_instance_count`, `last_first_vertex`, `last_first_instance`, `last_draw_id_zeroed`, and `last_stencil_enable` per render pass so `draw`/`draw_indexed` elide redundant `VGT_INDEX_TYPE`, `NUM_INSTANCES`, and unchanged user-SGPR writes, and depth-only `set_pipeline` transitions skip redundant intra-pass `PS_PARTIAL_FLUSH` + `DB_CACHE_FLUSH_AND_INV` (`42`) while preserving intra-pass flushes whenever a depth+stencil attachment enables stencil testing.
   - **Deferred `DB_CACHE_FLUSH_AND_INV` (`atrium-rdna4-cmd`):** Moves end-of-pass `DB_CACHE_FLUSH_AND_INV` (`42`) out of `end_render_pass_common(true)` into `flush_caches()` after the trailing timestamp `RELEASE_MEM`.
   - **16 B Dense Push-Ring Packing & Stack Staging (`aqueduct-gpu-host`, `atrium-vk-icd`):** Packs push constants on a 16-byte-aligned dense cursor across consecutive draws, caches verified vertex-buffer bounds on `CachedDrawPipeline`, skips redundant `set_viewport_scissor` after `FastClearPipeline`, pre-warms large slabs in `DirectState::new()`, validates draw vertex bounds on stack `[sample; 16]`, and eliminates per-draw heap allocations in `vkCmdPushConstants` / `AtriumCommandBuffer`.
   - **Bare-Metal R9700 Result (`wave29-final`, 3-run median across `run 1..3`):** `W7_MULTI_DRAW_1080P` improves from **`64.06 us` GPU / `180.5 us` wall (`Arm 0`, `OPT=0`)** to **`62.00 us` GPU / `154.3 us` wall (`Arm 1`, `OPT=1`, `16,129.0` FPS)**, beating Mesa 26.3.1 RADV (**`63.56 us` GPU**, `15,733.2` FPS) so Atrium is now strictly faster in GPU time on **all `11/11` workloads** (`W1..W11`).
2. **239-Case CTS Expansion (`wave29-cts.txt`: `descriptor_indexing`, `ray_query`, `ray_tracing_pipeline` — `140 Pass / 0 Fail / 99 NotSupported`):**
   - **Acceleration Structure Copy, Properties Queries & Out-of-Place Update:** Added `FrameOp::CopyAccelerationStructure` (`0x00A2`), `FrameOp::WriteAccelerationStructuresProperties` (`0x00A3`), and `QueryType::{AccelerationStructureCompactedSize (2), AccelerationStructureSerializationSize (3)}` across `aqueduct-gpu`, `atrium-vk-icd` (exported + `vkGetDeviceProcAddr`), and `aqueduct-gpu-host`, plus out-of-place `mode == 1` refit (`retarget_bvh_header_va` + automatic mode-0 rebuild fallback when `bvh_len > dst_size`).
   - **Inactive / Empty BLAS Triangles & TLAS Instances:** `push_active_tri` skips NaN-X triangles per Vulkan §37.3 while preserving original `prim_id`; `extract_tlas_instances` skips null AOP pointers and `blas_va == 0 || mask == 0` while preserving original `instance_id`.
   - **Callable Shaders, Multi-Record SBT & `RayFlags` Skip Bits:** Acyclic callable recursion checking (`active_callables`) in `atrium-rdna4-compiler`, multi-record callable SBT `size == handle_size` normalization (`effective_callable_sbt_size`), and `RAY_FLAG_SKIP_TRIANGLES` (`0x100`) / `RAY_FLAG_SKIP_AABBS` (`0x200`) masking in `ray_query_proceed`.
   - **Bare `OpTypeRayQueryKHR` Wrapper Calls (`atrium-gir`):** Lowered `S::Load` / `S::Store` on `Pointer(_, Type::RayQuery)` to alias the register-backed `Val::RayQuery(q)` slot.
   - **Descriptor Indexing Complete Support:** Implemented `OpImageQueryLevels` + `Op::ImageQueryLevelsIndexed` (`S_BFE_U32` on `WORD1[29:25]` / `WORD3[19:15]`) and indexed `OpImageTexelPointer` / image atomics end-to-end across SPIR-V IR, frontend, Tier-2 backends, GIR, and RDNA4 compiler; tolerated destroyed unused descriptor-array elements (`apply_array_write`, `pack_full_descriptor_table_with_arrays`, and `relaxed_lifetime_bindings` for `PARTIALLY_BOUND` / `UPDATE_UNUSED_WHILE_PENDING`); and implemented dynamic UBO/SSBO offsets in `vkCmdBindDescriptorSets` and `BoundSetPatch`.

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| Wire & Software Renderer | Added `FrameOp::CopyAccelerationStructure` (`0x00A2`), `FrameOp::WriteAccelerationStructuresProperties` (`0x00A3`), `QueryType::{AccelerationStructureCompactedSize, AccelerationStructureSerializationSize}`, `CopyAccelerationStructureCmd`, `WriteAccelerationStructuresPropertiesCmd`, and software-renderer stub arm | `aqueduct-gpu/src/{lib.rs,opcodes.rs,payloads.rs,frame.rs}`, `aqueduct-gpu-host/src/software/renderer.rs` |
| SPIR-V IR & Frontend | Added `Op::ImageQueryLevels` and lowering from `SpvOp::ImageQueryLevels`; indexed `OpImageTexelPointer` (`Op::ImageHandleIndexed`) | `atrium-spv-ir/src/lib.rs`, `atrium-spv-frontend/src/functions.rs`, `atrium-spv-backend-{bespoke/src/lib.rs,bespoke-x86/src/vcode.rs,cranelift/src/lib.rs}` |
| GIR Builder, Passes & Interp | Added `Op::ImageQueryLevels{,Indexed}` and `Op::ImageAtomic{,CompareExchange}Indexed`; updated `Val::ImageTexelPtr` to `DescriptorSource`; aliased bare `OpTypeRayQueryKHR` load/store in `build.rs` | `atrium-gir/src/{lib.rs,build.rs,verify.rs,interp.rs}`, `atrium-gir/src/passes/{dce.rs,uniformity.rs,combine.rs}`, `atrium-gir/tests/interp.rs` |
| RDNA4 Command Builder | Draw-state dedup cache (`draw_state_dedup`), deferred `DB_CACHE_FLUSH_AND_INV` (`42`) into `flush_caches()`, and depth-only `set_pipeline` intra-pass DB-flush skip preserving stencil coherence | `atrium-rdna4-cmd/src/graphics.rs` |
| RDNA4 Compiler | `active_callables` acyclic callable checking (`rt.rs`), `RAY_FLAG_SKIP_TRIANGLES` (`0x100`) & `RAY_FLAG_SKIP_AABBS` (`0x200`) masking in `ray_query_proceed`, `emit_image_query_levels{,_indexed}`, and indexed image atomics (`isel.rs`) | `atrium-rdna4-compiler/src/{rt.rs,isel.rs}`, `atrium-rdna4-compiler/tests/{bindless.rs,images_and_rt.rs}` |
| Aqueduct GPU Host | `ATRIUM_RDNA4_WAVE29_OPT` (dense 16B push ring, pre-warmed slabs, viewport/scissor elision, stack vertex bounds, `CachedDrawPipeline.last_verified_bounds`), AS copy/query/out-of-place update + mode-0 rebuild fallback, NaN/inactive triangle/instance pruning, `effective_callable_sbt_size`, and zero-slotted destroyed array elements | `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a.rs,direct.rs}` |
| Vulkan ICD | Stack push-constant buffers, `vkCmdCopyAccelerationStructureKHR`, `vkCmdWriteAccelerationStructuresPropertiesKHR`, AS query pool types, dynamic offsets in `vkCmdBindDescriptorSets` + `BoundSetPatch`, and `relaxed_lifetime_bindings` (`PARTIALLY_BOUND` / `UPDATE_UNUSED_WHILE_PENDING`) | `atrium-vk-icd/src/lib.rs` |

---

## 3. Host Verification & License Audit

All modified crates passed host unit/integration suites, Tier-2 compilation checks, and permissive license auditing **after the final code edit**:

- **License audit:** `python3 scripts/licence-audit.py aqueduct-gpu atrium-spv-ir atrium-spv-frontend atrium-spv-backend-bespoke atrium-spv-backend-bespoke-x86 atrium-spv-backend-cranelift atrium-gir atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd` -> **`11 lockfiles, 249 crate versions, 0 failing, 0 not checked`**.
- **Host test suites & checks:**
  - `aqueduct-gpu`: **`67` passed (`39` lib + `28` `payloads_wire`), `0` failed**.
  - `atrium-spv-ir`: **`0` tests, compiles cleanly**.
  - `atrium-spv-frontend`: **`63` passed across all lib & integration targets (`16 + 2 + 5 + 2 + 3 + 5 + 6 + 3 + 4 + 1 + 12 + 1 + 2 + 1`), `0` failed**.
  - `atrium-gir`: **`48` passed across all lib & integration targets (`3 + 1 + 4 + 4 + 3 + 13 + 3 + 4 + 7 + 2 + 1 + 2 + 1`), `0` failed** (includes `bare_ray_query_load_store_aliases_slot_for_wrapper_calls`).
  - `atrium-rdna4-cmd`: **`54` passed (`46` lib + `8` `dispatch`), `0` failed** (includes `draw_state_dedup_elides_redundant_index_type_instances_and_sgprs`, `deferred_flush_defers_db_cache_flush_until_after_trailing_timestamp`, and `dedup_skips_intra_pass_db_flush_on_depth_only_but_keeps_for_stencil`).
  - `atrium-rdna4-compiler`: **`108` passed across all lib & integration targets (`9 + 6 + 4 + 1 + 1 + 7 + 9 + 5 + 4 + 25 + 6 + 2 + 18 + 6 + 4 + 1`), `0` failed** (includes `image_query_levels_and_indexed_image_atomics_compile_and_decode`, `nested_acyclic_callable_rgen_call_call_compiles_and_executes`, and `ray_query_skip_triangles_and_skip_aabbs_emit_flag_masks`).
  - `atrium-spv-backend-{bespoke,bespoke-x86,cranelift}`: **`cargo check` clean**.
  - `aqueduct-gpu-host --lib tier3_rdna4`: **`59` passed, `0` failed, `2` ignored** (includes `wave29_env_flag_push_copy_len_and_stack_vertex_bounds`, `wave29_inactive_triangles_and_instances_build_empty_bvh`, and `wave29_descriptor_array_destroyed_unused_slots_leave_slab_zeroed`).
  - `atrium-vk-icd --lib`: **`86` passed, `0` failed** (includes `wave29_dynamic_descriptor_offsets_and_relaxed_array_lifetime`).

---

## 4. Paired RADV vs Atrium A/B Benchmark Results (`hostkey-r9700`, `W1..W11 --broaden`)

Paired measurements compare **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** against FreeBSD 16.0-CURRENT VFIO **Atrium Arm 0 (`ATRIUM_RDNA4_WAVE29_OPT=0`)** and **Atrium Arm 1 (default `ATRIUM_RDNA4_WAVE29_OPT=1`)** across 3 warm steady-state runs (`run 1..3`) plus cold uncached `run 0` (`/root/evidence/wave29-final/`). Medians across `run 1..3`:

| Workload | Mesa 26.3.1 RADV (`gpu_med_us` / perf) | Atrium Arm 0 `OPT=0` (`gpu_med_us` / wall) | Atrium Arm 1 `OPT=1` (`gpu_med_us` / wall / perf) | Atrium Arm 1 vs RADV |
|---|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `94.40 us` (`3.38x`) | `49.18 us` (`91.2 us`) | `57.32 us` (`105.3 us`) | **`1.65x` faster** |
| `W2_COMPUTE` | `8.96 us` (`3,744.91` GFLOP/s) | `4.64 us` (`46.4 us`) | `4.68 us` (`48.8 us` / `7,169.75` GFLOP/s) | **`1.91x` faster** |
| `W5_SUSTAINED_COMPUTE` | `83.28 us` (`6,446.58` GFLOP/s) | `65.28 us` (`117.8 us`) | `61.42 us` (`116.8 us` / `8,740.98` GFLOP/s) | **`1.36x` faster** |
| `W3_GRAPHICS` | `185.70 us` | `164.34 us` (`217.5 us`) | `164.58 us` (`221.5 us`) | **`1.13x` faster** |
| `W4_RT_RAY_QUERY` | `4.20 us` (`3,900.95` Mrays/s) | `1.72 us` (`48.6 us`) | `1.72 us` (`42.9 us` / `9,525.58` Mrays/s) | **`2.44x` faster** |
| `W6_VRAM_BW` | `333.00 us` (`604.58` GB/s) | `327.36 us` (`425.9 us`) | `327.70 us` (`425.7 us` / `614.36` GB/s) | **`1.02x` faster** |
| **`W7_MULTI_DRAW_1080P`** | **`63.56 us` (`15,733.2` FPS)** | `64.06 us` (`180.5 us`) | **`62.00 us` (`154.3 us` / `16,129.0` FPS)** | **`1.03x` faster (`-2.5%`)** |
| `W8_RT_HEAVY` | `21.68 us` (`12,091.51` Mrays/s) | `11.44 us` (`52.6 us`) | `11.48 us` (`52.8 us` / `22,834.84` Mrays/s) | **`1.89x` faster** |
| `W9_RT_PIPELINE` | `23.90 us` (`10,968.37` Mrays/s) | `11.66 us` (`55.1 us`, `2,047.6 us` build) | `12.34 us` (`53.7 us` / `21,243.44` Mrays/s, `1,981.3 us` build) | **`1.94x` faster** |
| `W10_RT_MULTIBOUNCE` | `38.52 us` (`11,650.26` Mrays/s) | `14.72 us` (`57.8 us`, `2,605.6 us` build) | `14.34 us` (`56.1 us` / `31,294.84` Mrays/s, `2,554.3 us` build) | **`2.69x` faster** |
| `W11_RT_MULTI_HITGROUP` | `35.96 us` (`10,452.39` Mrays/s) | `14.68 us` (`57.5 us`, `2,659.5 us` build) | `14.40 us` (`56.6 us` / `26,101.94` Mrays/s, `2,617.6 us` build) | **`2.50x` faster** |

**`W7_MULTI_DRAW_1080P` per-run breakdown:**
- Arm 0 (`OPT=0`): cold `run 0` = `63.92 us` (`170.4 us` wall); warm `run 1..3` = `64.06 / 63.96 / 64.12 us` GPU (`168.1 / 183.7 / 180.5 us` wall).
- Arm 1 (`OPT=1`): cold `run 0` = `62.32 us` (`158.8 us` wall); warm `run 1..3` = `61.96 / 62.00 / 62.24 us` GPU (`154.3 / 158.9 / 146.8 us` wall).

---

## 5. Vulkan CTS Coverage (`15` Suites, `1,483` Cumulative Cases)

**Wave 29 list (`wave29-cts.txt`, `239` new cases, `0` overlap with Waves 10–28):**
- `dEQP-VK.descriptor_indexing.*` (`79` cases across `combined_image_sampler*`, `input_attachment*`, `sampled_image*`, `sampler*`, `storage_buffer*`, `storage_image*`, `uniform_buffer*`, including `*_with_lod*`, `*_lifetime*`, `*_dynamic*`, `*_after_bind*`, `*_in_loop*`)
- `dEQP-VK.ray_query.acceleration_structures.*` (`6`) and `dEQP-VK.ray_query.advanced.*` (`26`, including `using_wrapper_function.comp.{triangles,aabbs}`)
- `dEQP-VK.ray_tracing_pipeline.acceleration_structures.*` (`90`, including `copy_within_pipeline`, `update`, `instance_update`, `empty_*`), `callable_shader.*` (`12`), `memguarantee.*` (`10`), `non_uniform_args.*` (`16`)

**Wave 29 bare-metal R9700 result (`wave29-final/cts-wave29.log`, `DONE!`):**
- **Passed:** **`140/239` (`58.6%`)** — **`100.0%` of supported cases**
- **Failed:** **`0/239` (`0.0%`)**
- **Not supported:** **`99/239` (`41.4%`)** (cleanly reported via `NotSupported`, e.g., `VK_EXT_robustness2` null-AS / descriptor-indexing sub-features not advertised)
- **Warnings / Waived:** **`0/239` / `0/239`**

**Cumulative Waves 10–29 CTS total across `15` suites:** **`1,258 Pass / 0 Fail / 225 NotSupported`** across **`1,483` cases**.

---

## 6. Bare-Metal Gates, Soak & Hardware Health (`/root/evidence/wave29-final/`)

- **Regression gates (VFIO FreeBSD guest):**
  - `rdna4-direct-gate`: **`6/6 ALL PASS`**
  - `rdna4-vulkan-rt-gate`: **`6/6 ALL PASS`**
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**
- **Multi-VMID stress soak:** `4`-client concurrent `x20` rounds -> **`4/4 SOAK_PASS`** (`completed=100%`).
- **Kernel & GPU health:** `queues lost to faults 0, hangs 0`, `unrouted 0`, `failed 0`, **`VM_FAULTS=0`**, **`IDLE_CHECK PASS`** (`holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).
