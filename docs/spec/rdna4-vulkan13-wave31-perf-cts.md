# RDNA4 Vulkan 1.3 Wave 31: RT Transform Builtins, Hybrid BVH Stack Spill, `W13_RT_INSTANCED_TRANSFORMS`, & +330 CTS Cases (`0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-08  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 31 expands Atrium's bare-metal RDNA4 ray-tracing and Vulkan 1.3 coverage without sacrificing compact SoA LDS BVH occupancy:

1. **Paired `W13_RT_INSTANCED_TRANSFORMS` Benchmark (`8x8 = 64` Transformed BLAS Instances, `262,144` Rays):**
   - Added paired benchmark workload **`W13_RT_INSTANCED_TRANSFORMS`** (`atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` under `--broaden`), tracing `512x512 = 262,144` primary rays against `64` TLAS instances referencing one shared BLAS with distinct world/object transforms, asserting bit-exact per-ray `ObjectToWorldKHR` / `WorldToObjectKHR` hit verification (`262144/262144`).
   - Atrium Arm 1 (default `ATRIUM_RDNA4_WAVE31_BVH_SPILL=1`) achieves **`16.08 us` GPU / `67.1 us` wall (`16,302.49 Mrays/s`)** vs Mesa 26.3.1 RADV **`33.70 us` GPU / `88.6 us` wall (`7,778.75 Mrays/s`)** — **`2.10x` faster** on GPU (`2.08x` vs RADV across warm runs), while beating RADV on **`12/13`** paired workloads (`W1..W11, W13`) and matching `W12_INDIRECT_DRAW_1080P` within run noise (`62.24 us` vs `62.08 us`, `0.26%`, tied at `62.08 us` on run 1).
2. **`ObjectToWorldKHR` / `WorldToObjectKHR` (`4x3` & `3x4`) & Candidate `ObjectRayOrigin` / `ObjectRayDirection`:**
   - Added `Type::Mat3x4`, `BuiltinKind::{ObjectToWorld, WorldToObject}`, and `Op::Transpose` (`atrium-spv-ir`, `atrium-spv-frontend`, `atrium-gir`, `atrium-rdna4-compiler/src/isel.rs`, `rt.rs`), supporting both `mat4x3` and `OpTranspose`-lowered `mat3x4` transforms across RayGen/ClosestHit/AnyHit/Intersection.
   - Fixed candidate-stage `ObjectRayOriginKHR` / `ObjectRayDirectionKHR` lowering in `atrium-rdna4-compiler/src/rt.rs` (`BuiltIn::ObjectRayOriginKHR` / `ObjectRayDirectionKHR` across `AnyHit` and `Intersection`).
3. **Deep-BVH Hybrid LDS + Per-Lane Scratch Stack Spill & Full Scratch Wave Occupancy:**
   - Added **`ATRIUM_RDNA4_WAVE31_BVH_SPILL`** (default `1`, `Options::rt_wave31_bvh_spill`): keeps Wave 24's compact `4096 B` SoA LDS traversal stack (`BVH_STACK_DEPTH = 16`) for `W8..W11` while spilling deeper stack entries (`BVH_SPILL_DEPTH = 64` dwords/lane/slot) to per-lane scratch memory when needed (`watertightness.nomiss.*` 65k-triangle subdivided meshes PASS).
   - Removed the `.min(64)` cap in `DirectRdna4::ensure_scratch` (`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`), sizing waves per SE up to `MAX_SCRATCH_WAVES_PER_SE` (`512`) capped by the `128 MiB` VRAM scratch budget so enabling scratch does not throttle wave occupancy (`+1.01%` to `+3.40%` Arm 1 vs Arm 0 across `W8..W11, W13`).
   - Bumped shader cache tags to invalidate stale code objects cleanly: `rt-uber-v6`, `compute-v5`, `graphics-fs-v5`, `graphics-vs-v3`.
4. **Nested `RayQuery` in `AnyHit`/`Callable`, Full Culling Flags & NGG Vertex Wave32 Clamp:**
   - Merged nested callee `descriptor_arrays` in `link_function` (`isel.rs`), tracked `cur_inst_flags` (`HwInstanceNode` `0x3c >> 24`, `RQ_STATE_DWORDS = 64`), hoisted all 7 `RAY_FLAG_*` masks (`OPAQUE`, `NO_OPAQUE`, `TERMINATE_ON_FIRST_HIT`, `CULL_BACK_FACING`, `CULL_FRONT_FACING`, `CULL_OPAQUE`, `CULL_NO_OPAQUE`), and wired `INST_FLAG_{CULL_DISABLE, FLIP_FACING, FORCE_OPAQUE, FORCE_NO_OPAQUE}` + AABB `eff_opaque` handling (`rt.rs`).
   - Clamped NGG `GE_MAX_OUTPUT_PER_SUBGROUP` and `GE_CNTL` subgroup size to `32` in `atrium-rdna4-cmd/src/graphics.rs` whenever `vs_lds_bytes > 0` (`128` otherwise), fixing `RayQuery` inside vertex shaders (`watertightness.*.vert.*` PASS).
5. **Multiview Dynamic Rendering Query Offsetting & Zero-Overlap `wave31-cts.txt` (`+330` Cases, `0` Failures):**
   - Offset `BeginQuery`, `EndQuery`, and `WriteTimestamp` query indices by `view_ordinal` inside `replay_multiview_capture` (`atrium-vk-icd/src/lib.rs`).
   - **`wave30-cts.txt` recheck:** **`275/322` (`85.4%`) Pass, `0/322` Fail, `47/322` NotSupported**.
   - **`wave31-cts.txt` (`330` unique unseen cases, `0` overlap with `1,779` prior unique cases):** **`257/330` (`77.9%`) Pass, `0/330` Fail, `73/330` NotSupported**.
   - **Cumulative CTS Coverage (Waves 10–31):** **`1,813` Pass / `0` Fail / `322` NotSupported** across **`2,135`** tracked wave case-runs (**`2,109`** strictly deduplicated unique test names).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V IR, Frontend & GIR | Added `Type::Mat3x4` / `Val::Mat3x4`, `BuiltinKind::{ObjectToWorld, WorldToObject}` / `Builtin::{ObjectToWorldCol, WorldToObjectCol}`, dynamic `extract_builtin_step` indexing, and `SpvOp::Transpose` -> `Op::Transpose` -> `S::Transpose` | `atrium-spv-ir/src/lib.rs`, `atrium-spv-frontend/src/{types.rs,interface.rs,functions.rs}`, `atrium-gir/src/{lib.rs,verify.rs,build.rs}` |
| RDNA4 Command Builder | Clamped NGG `GE_MAX_OUTPUT_PER_SUBGROUP` and `GE_CNTL` subgroup size to `32` when `vs_lds_bytes > 0` (`ngg_subgroup_clamps_to_wave32_when_vs_uses_lds`) | `atrium-rdna4-cmd/src/graphics.rs` |
| RDNA4 Compiler | Added `Options::rt_wave31_bvh_spill` (default `true`), hybrid LDS + scratch spill (`BVH_SPILL_DEPTH = 64`), `ObjectToWorldCol`/`WorldToObjectCol`, candidate `ObjectRayOrigin`/`ObjectRayDirection`, `link_function` `descriptor_arrays` merge, `cur_inst_flags` (`RQ_STATE_DWORDS = 64`), 7 hoisted `RAY_FLAG_*` masks, and full `INST_FLAG_*` + AABB `eff_opaque` culling + 4 RT unit tests | `atrium-rdna4-compiler/src/{lib.rs,isel.rs,rt.rs}`, `atrium-rdna4-compiler/tests/images_and_rt.rs` |
| Aqueduct GPU Host | Plumbed `ATRIUM_RDNA4_WAVE31_BVH_SPILL`, raised `ensure_scratch` occupancy to `MAX_SCRATCH_WAVES_PER_SE` (`512`, 128 MiB cap), and bumped shader cache tags (`rt-uber-v6`, `compute-v5`, `graphics-fs-v5`, `graphics-vs-v3`) | `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a.rs,direct.rs}` |
| Vulkan ICD & Benchmark | Offset `BeginQuery`/`EndQuery`/`WriteTimestamp` by `view_ordinal` in `replay_multiview_capture` (`wave31_multiview_replay_offsets_query_indices`) and added `W13_RT_INSTANCED_TRANSFORMS` (`64` instances, `512x512` rays) | `atrium-vk-icd/src/lib.rs`, `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` |

---

## 3. Post-Final-Edit Host Verification & License Audit

All 7 modified crates passed host test suites (`607` passed, `0` failed) and permissive license auditing **after the final code edit**:

- **License audit (`python3 scripts/licence-audit.py` across all 7 crate dirs):**
  - `atrium-spv-ir`: `1 lockfiles, 0 crate versions, 0 failing, 0 not checked`
  - `atrium-spv-frontend`: `1 lockfiles, 4 crate versions, 0 failing, 0 not checked`
  - `atrium-gir`: `1 lockfiles, 70 crate versions, 0 failing, 0 not checked`
  - `atrium-rdna4-cmd`: `1 lockfiles, 0 crate versions, 0 failing, 0 not checked`
  - `atrium-rdna4-compiler`: `1 lockfiles, 4 crate versions, 0 failing, 0 not checked`
  - `aqueduct-gpu-host`: `1 lockfiles, 163 crate versions, 0 failing, 0 not checked`
  - `atrium-vk-icd`: `1 lockfiles, 155 crate versions, 0 failing, 0 not checked`
- **Host test suites:**
  - `atrium-spv-ir`: **`0` passed (compiles cleanly), `0` failed**
  - `atrium-spv-frontend`: **`63` passed across all lib & integration targets (`16+2+5+2+3+5+6+3+4+1+12+1+2+1`), `0` failed**
  - `atrium-gir`: **`48` passed across all lib & integration targets (`3+1+4+4+3+13+3+4+7+2+1+2+1`), `0` failed**
  - `atrium-rdna4-cmd`: **`57` passed (`49` lib + `8` `dispatch`), `0` failed**
  - `atrium-rdna4-compiler`: **`116` passed across all lib & integration targets (`9+6+4+1+1+7+9+5+4+33+6+2+18+6+4+1`), `0` failed** (includes `object_to_world_and_world_to_object_4x3_and_3x4_compile_clean`, `deep_bvh_hybrid_lds_scratch_spill_preserves_compact_lds`, `nested_ray_query_in_any_hit_and_callable_compiles_with_distinct_slots`, and `spv_transpose_object_to_world_3x4_and_ray_flags_cull_compile_clean`)
  - `aqueduct-gpu-host --lib -- --skip moltenvk::tests`: **`233` passed, `0` failed, `2` ignored, `10` `moltenvk::tests` filtered out on headless macOS**
  - `atrium-vk-icd --lib`: **`90` passed, `0` failed** (includes `wave31_multiview_replay_offsets_query_indices`)

---

## 4. Paired RADV vs Atrium A/B Benchmark Results (`hostkey-r9700`, `W1..W13 --broaden`)

Paired measurements compare **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** against FreeBSD 16.0-CURRENT VFIO **Atrium Arm 0 (`ATRIUM_RDNA4_WAVE31_BVH_SPILL=0`)** and **Atrium Arm 1 (default `ATRIUM_RDNA4_WAVE31_BVH_SPILL=1`)** across 3 warm runs (`run 1..3`) in `hostkey-r9700:/root/evidence/wave31-final/`. All 13 workloads printed `PASS` across all cold and warm runs:

| Workload | Mesa 26.3.1 RADV (`gpu_med_us` / perf) | Atrium Arm 0 `BVH_SPILL=0` (`gpu_med_us` / perf) | Atrium Arm 1 `BVH_SPILL=1` (`gpu_med_us` / wall / perf) | Arm 1 vs RADV (`gpu_med_us`) |
|---|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `90.78 us` (`3.63x`, `194.4 us` wall) | `65.12 us` (`3.81x`, `106.2 us` wall) | `55.12 us` (`85.7 us` wall, `3.35x`) | **`1.65x` faster** |
| `W2_COMPUTE` | `8.92 us` (`3,761.71` GFLOP/s, `44.1 us` wall) | `4.68 us` (`7,169.75` GFLOP/s, `49.7 us` wall) | `4.68 us` (`51.4 us` wall, `7,169.75` GFLOP/s) | **`1.91x` faster** |
| `W5_SUSTAINED_COMPUTE` | `82.16 us` (`6,534.46` GFLOP/s, `258.7 us` wall) | `51.88 us` (`10,348.32` GFLOP/s, `104.4 us` wall) | `65.30 us` (`123.0 us` wall, `8,221.61` GFLOP/s) | **`1.26x` faster** |
| `W3_GRAPHICS` | `183.16 us` (`365.9 us` wall) | `164.10 us` (`217.8 us` wall) | `164.12 us` (`223.5 us` wall) | **`1.12x` faster** |
| `W4_RT_RAY_QUERY` | `4.16 us` (`3,938.46` Mrays/s, `1,215.9 us` build) | `1.72 us` (`9,525.58` Mrays/s, `393.8 us` build) | `1.72 us` (`44.9 us` wall, `9,525.58` Mrays/s, `387.5 us` build) | **`2.42x` faster** |
| `W6_VRAM_BW` | `333.62 us` (`603.46` GB/s, `538.4 us` wall) | `327.56 us` (`614.63` GB/s, `385.9 us` wall) | `328.26 us` (`384.3 us` wall, `613.31` GB/s) | **`1.02x` faster** |
| `W7_MULTI_DRAW_1080P` | `62.80 us` (`15,923.6` FPS, `129.9 us` wall) | `62.00 us` (`16,129.0` FPS, `161.5 us` wall) | `62.24 us` (`161.3 us` wall, `16,066.8` FPS) | **`1.01x` faster** |
| `W8_RT_HEAVY` | `21.40 us` (`12,249.72` Mrays/s, `911.1 us` build) | `12.96 us` (`20,227.16` Mrays/s, `618.6 us` build) | `13.40 us` (`61.9 us` wall, `19,562.99` Mrays/s, `647.5 us` build) | **`1.60x` faster** |
| `W9_RT_PIPELINE` | `23.72 us` (`11,051.60` Mrays/s, `615.9 us` build) | `12.62 us` (`20,772.11` Mrays/s, `1,928.1 us` build) | `13.02 us` (`54.7 us` wall, `20,133.95` Mrays/s, `2,101.4 us` build) | **`1.82x` faster** |
| `W10_RT_MULTIBOUNCE` | `38.12 us` (`11,772.51` Mrays/s, `2,357.5 us` build) | `15.60 us` (`28,767.18` Mrays/s, `2,188.4 us` build) | `16.10 us` (`58.0 us` wall, `27,873.79` Mrays/s, `2,394.5 us` build) | **`2.37x` faster** |
| `W11_RT_MULTI_HITGROUP` | `35.24 us` (`10,665.95` Mrays/s, `1,681.5 us` build) | `15.80 us` (`23,789.11` Mrays/s, `2,447.5 us` build) | `16.28 us` (`58.1 us` wall, `23,087.71` Mrays/s, `2,415.8 us` build) | **`2.16x` faster** |
| `W12_INDIRECT_DRAW_1080P` | `62.08 us` (`16,108.2` FPS, `100.9 us` wall) | `62.32 us` (`16,046.2` FPS, `117.3 us` wall) | `62.24 us` (`126.2 us` wall, `16,066.8` FPS) | **Parity (`1.00x`, `-0.16 us`)** |
| **`W13_RT_INSTANCED_TRANSFORMS`** | **`33.70 us` (`7,778.75` Mrays/s, `731.1 us` build)** | `15.92 us` (`16,466.33` Mrays/s, `495.3 us` build) | **`16.08 us` (`67.1 us` wall, `16,302.49` Mrays/s, `519.8 us` build)** | **`2.10x` faster (`262144/262144` hits)** |

Arm 1 (`BVH_SPILL=1`) vs Arm 0 (`BVH_SPILL=0`) overhead on RT workloads stays `0.00%` (`W4`), `+3.40%` (`W8`), `+3.17%` (`W9`), `+3.21%` (`W10`), `+3.04%` (`W11`), and `+1.01%` (`W13`). Per-run `W12` warm GPU medians were `[62.08, 61.88, 62.16]` on RADV vs `[62.08, 62.24, 62.24]` on Atrium Arm 1; `W13` warm GPU medians were `[33.44, 33.70, 33.72]` on RADV vs `[16.08, 16.08, 16.12]` on Atrium Arm 1.

---

## 5. Vulkan CTS Coverage (`wave31-final`, `0` Failures)

- **`wave30-cts.txt` recheck (`322` cases):** **`Passed: 275/322 (85.4%)`**, **`Failed: 0/322 (0.0%)`**, **`Not supported: 47/322 (14.6%)`**, `Warnings: 0/322`, `Waived: 0/322`.
- **`wave31-cts.txt` (`330` unique new cases, `0` duplicates, `0` overlap against `1,779` unique prior cases):**
  - **Total:** **`Passed: 257/330 (77.9%)`**, **`Failed: 0/330 (0.0%)`**, **`Not supported: 73/330 (22.1%)`**, `Warnings: 0/330`, `Waived: 0/330`.
  - **Per-family breakdown:**
    - `dEQP-VK.ray_tracing_pipeline.builtin.indirect.transforms.*`: **`2/2` Pass**
    - `dEQP-VK.ray_tracing_pipeline.builtin.{objecttoworldext,objecttoworld3x4ext,worldtoobjectext,worldtoobject3x4ext,objectrayoriginext,objectraydirectionext}.*`: **`30/30` Pass** (`5/5` each across `{ahit_aabs, ahit_triangles, chit_aabs, chit_triangles, sect_aabs}`)
    - `dEQP-VK.ray_query.ray_flags.{ahit_shader,call_shader,chit_shader,compute_shader,fragment_shader,isect_shader,miss_shader,rgen_shader,vertex_shader}.*`: **`162/162` Pass** (`18/18` across all 9 shader stages)
    - `dEQP-VK.ray_query.traversal_control.*`: **`8` Pass / `12` NotSupported / `0` Fail** (`20` cases)
    - `dEQP-VK.ray_query.watertightness.{nomiss,singlehit}.*`: **`23` Pass / `9` NotSupported / `0` Fail** (`32` cases)
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff.no_draws.*`: **`1/1` Pass**
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff.suballocation.attachment.1.*`: **`31` Pass / `16` NotSupported / `0` Fail** (`47` cases)
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff.unused_attachments.{bad_formats,extra_att}.*`: **`36` NotSupported / `0` Fail** (`36` cases)
- **Cumulative tracked CTS (Waves 10–31):** **`1,813` Pass / `0` Fail / `322` NotSupported** across **`2,135`** case-runs (`2,109` strictly deduplicated unique test names).

---

## 6. Bare-Metal Gates, Soak & Hardware Health (`/root/evidence/wave31-final/`)

- **Regression gates (VFIO FreeBSD guest):**
  - `rdna4-direct-gate`: **`6/6 ALL PASS`**
  - `rdna4-vulkan-rt-gate`: **`6/6 ALL PASS`**
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**
- **Multi-VMID stress soak:** `4`-client concurrent `x20` rounds -> **`4/4 SOAK_PASS (completed=100%)`**.
- **Kernel, teardown & GPU health:** `queues lost to faults 0, hangs 0`, `unrouted 0`, `failed 0`, **`VM_FAULTS=0`**, **`IDLE_CHECK PASS`** (`holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).

---

## 7. Follow-Ups Scoped for Wave 32

1. **`dEQP-VK.dynamic_rendering.primary_cmd_buff.suballocation.attachment.{3,4}.*` / `random.*`:** Investigate the `suballocation.attachment.4.541` result-verification mismatch and remaining `random.*` suspending/resuming dynamic-rendering combinations.
2. **Additional unseen CTS families:** Cover remaining `dEQP-VK.ray_tracing_pipeline.builtin.{hitkindext,hittext,raytminext,raytmaxext,worldrayoriginext,worldraydirectionext,incomingrayflagsext}.*` and `dEQP-VK.dynamic_rendering.primary_cmd_buff.unused_attachments.comb.*`.
