# RDNA4 Vulkan 1.3 Performance & CTS Conformance (Wave 22)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 22 halves acceleration-structure build overhead via `ATRIUM_RDNA4_FAST_AS_BUILD`
(default on: tight triangle BLAS size estimates, pre-allocated 4 MiB VRAM / 1 MiB
staging slab sub-allocation, coherent CPU `BufferShadow` mirroring across
`CopyBuffer` transfers to avoid GPU DMA readback during AS builds, and local
`vkGetAccelerationStructureBuildSizesKHR` computation in the ICD), and lands full
`VK_EXT_extended_dynamic_state` support alongside 20 new `synchronization2`
barrier cases. On bare-metal R9700 (`hostkey-r9700:/root/evidence/wave22-final`),
warm AS build median drops from `1176.4 us` to **`448.9 us` (`2.62×` faster)**
on `W4_RT_RAY_QUERY` and from `1923.8 us` to **`1049.4 us` (`1.83×` faster)** on
`W8_RT_HEAVY`, while cumulative CTS conformance reaches **`529 Pass / 0 Fail / 96 NotSupported`**
across `625` cases (`100.0%` of all supported cases) with **`0` GPU VM faults**,
**`0` hangs**, and **`0` regressions**.

---

## 1. Optimization Changes (`ATRIUM_RDNA4_FAST_AS_BUILD`)

Implemented in
[`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
[`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs),
and [`atrium-vk-icd/src/lib.rs`](../../atrium-vk-icd/src/lib.rs), gated by
`ATRIUM_RDNA4_FAST_AS_BUILD` (enabled by default; `=0` disables all 4 pieces):

1. **Tighter triangle BLAS AS size estimation (`estimate_as_build_sizes`, `direct_wave_a.rs`):**
   - Replaced the conservative `1 leaf per primitive` estimate on pure-triangle
     BLAS builds (`kind != TopLevel && !has_aabb`) with GFX12 compressed pairs:
     `leaf_nodes = (total_prims.div_ceil(2) + req.geometries.len() as u64).max(1)`.
   - Keeps `total_prims.max(1)` for TLAS and AABB BLAS builds so worst-case leaf
     footprints remain bounded.

2. **Pre-allocated VRAM & staging slab sub-allocation (`SlabFreeList`, `direct_wave_a.rs` & `direct.rs`):**
   - Added a sorted coalescing `SlabFreeList` allocator and `BufferBacking` /
     `BufferSlab` tracking in `DirectState`.
   - `Rdna4DirectBackend::open_from_env()` pre-allocates a 4 MiB VRAM slab BO
     (`VRAM_SLAB_BYTES`) and a 1 MiB GTT staging slab BO (`STAGING_SLAB_BYTES`)
     upfront when `fast_as_build_enabled()` is active.
   - `buffer_create_checked_with_usage` sub-allocates aligned (`256 B`) buffers
     `<= slab_bytes` from the corresponding slab without per-buffer `drm_bo_create`
     kernel roundtrips; `buffer_destroyed` returns ranges cleanly to the free list.

3. **Coherent CPU `BufferShadow` mirroring (`direct.rs`):**
   - Buffers `<= 256 KiB` (`BUFFER_SHADOW_MAX_BYTES`) maintain an in-process
     `BufferShadow` cache on CPU writes (`write_buffer_range`), across pure
     buffer-to-buffer `FrameOp::CopyBuffer` copies (`copy_buffer_shadow` + lazy
     GPU DMA when source lacks a shadow), and serve `read_buffer_range` /
     `read_va_range` directly when `dirty_on_gpu == false`.
   - Invalidates shadows whenever the GPU may mutate buffer contents:
     `mark_gpu_shader_ran()` across `Draw`, `DrawIndexed`, `DrawIndirect`,
     `DrawIndexedIndirect`, `DrawIndirectCount`, `DrawIndexedIndirectCount`,
     `Dispatch`, `DispatchIndirect`, `DispatchBase`, `TraceRays`, plus explicit
     `shadow = None` invalidation on `FillBuffer`, `UpdateBuffer`,
     `CopyImageToBuffer`, `WriteTimestamp`, `CopyQueryPoolResults`, and
     `BuildAccelerationStructures`.

4. **Local `vkGetAccelerationStructureBuildSizesKHR` (`atrium-vk-icd/src/lib.rs`):**
   - Computes matching BVH8 build sizes locally in the ICD when
     `fast_as_build && geom_count > 0` (eliminating an Aqueduct IPC roundtrip per
     AS build while preserving mock wire RPC tests that pass `geom_count == 0`).

---

## 2. `VK_EXT_extended_dynamic_state` & Dynamic State Persistence

1. **Extension, features & static restore (`atrium-vk-icd/src/lib.rs`):**
   - Advertises `VK_EXT_extended_dynamic_state` (spec version `1`) and
     `PhysicalDeviceExtendedDynamicStateFeaturesEXT { extended_dynamic_state: VK_TRUE }`
     when `caps.full_graphics` is true; validates `DeviceCreateInfo::pNext`
     feature requests against backend capabilities.
   - Updates `extract_static_pipeline_viewport` to recognize
     `VK_DYNAMIC_STATE_VIEWPORT_WITH_COUNT` and
     `VK_DYNAMIC_STATE_SCISSOR_WITH_COUNT` alongside `VIEWPORT`/`SCISSOR` so
     static dummy viewports/scissors do not overwrite dynamic ones.
   - Tracks `AtriumCommandBuffer::has_ext_dyn_state` across extended/dynamic state
     commands and stores `StaticPipelineDynState` per graphics pipeline; on
     `vkCmdBindPipeline`, re-emits any non-dynamic static state back onto the
     command stream when switching pipelines after dynamic overrides.
   - Updates `build_tier2_pipeline_blob` to ship `Tier2DepthState` unconditionally
     whenever `p_depth_stencil_state` is non-null (matching `Tier2StencilState`),
     so pipelines that disable `depthTestEnable` statically still preserve static
     `depthCompareOp` (e.g., `VK_COMPARE_OP_NEVER`), `depthWriteEnable`, and
     depth-bounds fields when `vkCmdSetDepthTestEnable(VK_TRUE)` toggles depth
     testing before draw.

2. **Cross-render-pass dynamic state persistence (`direct.rs`):**
   - Replaced `last_blend_constants` in `execute_frame` with `last_dyn_state: DynamicGraphicsOverrides`
     updated across all dynamic state `FrameOp`s (`CullMode`, `FrontFace`,
     `PrimitiveTopology`, `DepthTestEnable`, `DepthWriteEnable`, `DepthCompareOp`,
     `DepthBoundsTestEnable`, `DepthBounds`, `StencilTestEnable`, `StencilOp`,
     `StencilCompareMask`, `StencilWriteMask`, `StencilReference`,
     `DepthBiasEnable`, `DepthBias`, `PrimitiveRestartEnable`, `BlendConstants`),
     initializing each new render pass from `last_dyn_state`.

---

## 3. Verification

### 3.1 Host unit tests & licence audit

- `cd aqueduct-gpu-host && cargo test --lib -- shader_validator tier3_rdna4::`:
  **99 passed, 0 failed, 2 ignored** (scope: `shader_validator` and
  `tier3_rdna4::` lib tests; includes new
  `wave22_slab_freelist_and_triangle_as_size_estimate`).
- `cd atrium-vk-icd && cargo test`:
  All unit (**82 passed, 0 failed**, including new
  `wave22_extended_dynamic_state_features_viewport_count_and_static_restore`) and
  integration suites (`end_to_end` 33, `phase1_capability_audit` 5,
  `phase2_residency` 5, `phase3c_compute` 5, `phase3g_desktop` 3,
  `rdna4_loader_wire` 6, `tier2_compute` 23, `tier2_pipeline_wire` 2,
  `tier2_present` 2, `tier2_render_pixels` 2) passed with **0 failures**.
- `python3 scripts/licence-audit.py aqueduct-gpu-host atrium-vk-icd`:
  **`2 lockfiles, 164 crate versions, 0 failing, 0 not checked`**.

### 3.2 Bare-metal R9700 VFIO Controlled A/B (`hostkey-r9700:/root/evidence/wave22-final`)

Tested on bare-metal AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`) under
FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG` (`gpu_wx=1`, `gfx_queues=1`), pairing
`ATRIUM_RDNA4_FAST_AS_BUILD=0` on both broker & bench (Arm 0) vs default `=1`
(Arm 1) across Cold Run 0 and Warm Runs 1–3 (`--broaden`):

| Workload & Metric | Arm 0 (`FAST_AS_BUILD=0`, Runs 0–3) | **Arm 1 (`FAST_AS_BUILD=1`, Runs 0–3)** | Paired Linux RADV `auto` Runs 1–3 (Wave 18A baseline) | Arm 1 vs Arm 0 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `30.40` / `49.12` / `32.10` / `31.32` | **`31.74` / `32.04` / `32.08` / `32.04`** | `70.08–93.20` | **`2.2×–2.9×` faster than RADV** |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.72–4.76` (`7049.3–7109.0`) | **`4.76–4.80`** (`6990.5–7049.3`) | `9.04–11.88` | **`1.9×–2.5×` faster than RADV** |
| `W5_SUSTAINED` (`us` / GFLOP/s) | `49.32–52.00` (`10324.4–10885.5`) | **`51.90–51.98`** (`10328.4–10344.3`) | `83.50–84.86` | **`1.6×` faster than RADV** |
| `W3_GRAPHICS` GPU (`us`) | `164.06–166.62` | **`164.74–166.16`** | `184.52–186.64` | **`~11%` faster GPU than RADV** |
| **`W4_RT_RAY_QUERY` `as_build_us`** | `1211.0 / 1176.4 / 1172.0 / 1196.1` | **`450.2 / 448.9 / 449.1 / 441.9`** | — | **`2.62×` faster warm median** (`-727.5 us`); GPU `1.96–2.00 us` (`8192–8359 Mrays/s`, `2.1×` RADV `4.20–4.28 us`) |
| `W6_VRAM_BW` (`us` / GB/s) | `343.22–344.76` (`584.0–586.6`) | **`342.90–344.64`** (`584.2–587.1`) | `332.24–335.18` (`601–606`) | `97%` of RADV DRAM BW; faster wall (`400.3–447.7` vs `554–563 us`) |
| `W7_MULTI_DRAW_1080P` (`us` / FPS) | `64.14–64.28` (`15556.9–15590.9`) | **`64.00–64.48`** (`15508.7–15625.0`) | `62.54 / 85.80 / 85.88` | Beats RADV Runs 2–3 cleanly (`>15.5k` GPU FPS) |
| **`W8_RT_HEAVY` `as_build_us`** | `2136.0 / 1908.5 / 1923.8 / 2086.7` | **`1109.1 / 1029.9 / 1049.4 / 1051.0`** | `738–1003` (`0.74–1.00 ms`) | **`1.83×` faster warm median** (`-874.4 us`, Cold `-1026.9 us`); within **`~1.05×`** of RADV Warm median! |
| `W8_RT_HEAVY` GPU (`us` / Mrays/s) | `25.48–25.56` (`10256.0–10288.2`) | **`25.48–25.52`** (`10272.1–10288.2`) | `21.16–21.72` (`12069–12389`) | Peak `10288.23 Mrays/s` (~83–85% of RADV), `200192/200192` exact hits |

### 3.3 Wave 22 CTS & Zero-Regression Gates (`hostkey-r9700:/root/evidence/wave22-final`)

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| **`wave22-cts.txt` (50 cases)** | **`48 / 0 / 2`** (`96.0%` total, **`100.0%`** supported) | `pipeline.monolithic.extended_dynamic_state.before_draw.*` **`30/30 PASS`**; `synchronization2.op.single_queue.barrier.*` **`18/18` supported PASS** (all `write_update_buffer_read_*` + `write_copy_buffer_to_image_read_copy_image.*`; 2 `NotSupported` on 1D `r32_uint` and `s8_uint`) |
| `wave21-cts.txt` (66 cases) | **`63 / 0 / 3`** (`100.0%` supported) | `0` regressions |
| `wave20b-cts.txt` (29 cases) | **`28 / 0 / 1`** (`100.0%` supported) | `0` regressions |
| `wave20a-cts.txt` (53 cases) | **`47 / 0 / 6`** (`100.0%` supported) | `0` regressions |
| `wave18-expanded.txt` (159 cases) | **`141 / 0 / 18`** (`100.0%` supported) | `0` regressions |
| `wave10-subset.txt` (261 cases) | **`195 / 0 / 66`** (`100.0%` supported) | `dEQP-VK.info.device_mandatory_features` **PASS**; `0` regressions |
| `dEQP-VK.api.smoke.*` / `info.memory_limits` | **`6 / 6`**, **`1 / 1`** | `0` failed |
| **Total CTS across 8 suites (625 cases)** | **`529 / 0 / 96`** (**`100.0%`** supported) | Zero failures across all 8 suites |
| `rdna4-direct-gate` / `rdna4-vulkan-rt-gate` / `loader_rdna4_vulkan13_rt_gate` | **`6 / 6`**, **`6 / 6`**, **`25 / 25`** | All direct, RT, and loader workloads PASS |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `vm_faults=0`, `hangs=0`, `cp_errors=0`, `ih_overflows=0`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |
