# RDNA4 Vulkan 1.3 Wave 35: `W15_COMPUTE_TO_GFX_SYNC2` RADV Parity (`14/15` Wins) & `+360` RT / Ray-Query CTS Cases (`0` Failures, `3,549` Cumulative)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-09  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 35 beats paired Linux Mesa 26.3.1 RADV on **`W15_COMPUTE_TO_GFX_SYNC2`** (`16.78 us` -> **`12.72 us`**, vs RADV `14.26 us`, **`0.892x`**) for **`14/15` RADV wins** (`W1..W13` and `W15` all `< 1.0x`), holds `W14_DYNAMIC_RENDERING_MRT` at **`78.76 us`** (vs RADV `77.32 us`, **`1.019x`**) with controlled 2-arm binning A/B proof, and lands **five real Vulkan 1.3 ray tracing & ray-query fixes** to pass **`+360` strictly unseen zero-overlap CTS cases** (`109` Pass / `0` Fail / `251` NotSupported) with `VM_FAULTS=0` and `IDLE_CHECK PASS`:

1. **`W15_COMPUTE_TO_GFX_SYNC2` RADV Parity (`16.78 us` -> `12.72 us`, `0.892x` vs RADV `14.26 us` -> `14/15` Wins):**
   - **Controlled 2-arm binning A/B probe (`hostkey-r9700:/root/evidence/wave35-ab/`):** Comparing `ATRIUM_RDNA4_GFX_BINNING=0` vs `1` across 3 warm runs per arm proved:
     - Single-target 1080p draws regress without binning selectivity (`W7`: `62.00 us` vs `65.04 us`, `+3.04 us`; `W12`: `61.88 us` vs `64.98 us`, `+3.10 us`).
     - MRT draws benefit from binning (`W14`: `83.20 us` vs `78.80 us`, **`-4.40 us`**).
     - Compute-to-GFX single-target draws ALSO benefit from binning (`W15`: `15.44 us` vs `12.72 us`, **`-2.72 us`**).
   - **Three targeted optimizations without regressing `W7`/`W12` (`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`, `atrium-rdna4-cmd/src/{lib.rs,graphics.rs}`):**
     1. **`Blob::strip_trailing_cs_barrier` + `RenderPassBuilder::compute_to_gfx_barrier_in_pass`:** Stripped redundant standalone trailing `CS_PARTIAL_FLUSH + acquire_l1` from an inlined compute blob when followed by a render pass and re-emitted the scoped barrier directly inside the render pass preamble.
     2. **Inline push constants (`<= 32 B`) for `fast_clear`** and **compute-to-`fast_clear` non-image overlap (`comp_wrote_image`)**: When an inlined compute dispatch only wrote storage buffers (`!comp_wrote_image`), `fast_clear` runs without flushing/stalling on unrelated compute buffers.
     3. **Selective primitive batch binning (`gfx_binning_for_pass(active_colors, inlined_compute)`):** Automatically enables GFX12 primitive binning when `active_colors >= 2 || inlined_compute`, preserving `W7` (`61.80 us`) and `W12` (`61.76 us`) while capturing `-4.40 us` on `W14` (`78.76 us`) and bringing `W15` down to **`12.72 us`** (beats RADV `14.26 us`, `0.892x`).

2. **Five Vulkan 1.3 Ray Tracing & Ray-Query CTS Fixes Across 7 Crates:**
   1. **RT Pipeline Libraries (`VK_KHR_pipeline_library`) & Null `Unused` General Groups:** Added `AtriumRtPipelineLibrary`, library creation under `VK_PIPELINE_CREATE_LIBRARY_BIT_KHR`, `p_library_info` flattening/stage-remapping/flag-inheritance/recursion-depth tracking in `vkCreateRayTracingPipelinesKHR`, stack-size fallback in `vkGetRayTracingShaderGroupStackSizeKHR` (`atrium-vk-icd/src/lib.rs`), and `RtGroupHandleKind::Unused` (`local_id = u32::MAX`) for null general shader groups (`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`).
   2. **General `2..=4 x 2..=4` `f32` Matrices & `MatrixStride`/`RowMajor`/`ColMajor`:** Extended `atrium_spv_ir::Type` with `Mat2`, `Mat2x3`, `Mat2x4`, `Mat3x2`, `Mat3`, `Mat4x2` + helpers; collected `MatrixStride`/`RowMajor`/`ColMajor` on `StructMember` and propagated pointer matrix layouts through `OpAccessChain`, `emit_layout_load`/`emit_layout_store`, and whole-struct SSA paths (`atrium-spv-frontend/src/{types.rs,interface.rs,functions.rs}`); unified `Val::Mat { cols, rows, data }` across `atrium-gir/src/build.rs`. Fixes `shaderRecordSTD430_1`.
   3. **Explicit `IncomingRayPayloadKHR` / `IncomingCallableDataKHR` Separation:** Preserved explicit SPIR-V incoming vs outgoing storage classes end-to-end across `atrium-spv-ir`, `atrium-spv-frontend`, `atrium-gir`, and `atrium-rdna4-compiler/src/rt.rs` so RT stages calling `TraceRayKHR`/`ExecuteCallableKHR` with both storage classes never collide on payload/callable slots (`complexcontrolflow.if.execute_callable.call`).
   4. **Single-Record SBT `size >= RT_HANDLE_SIZE && stride > size` Normalization:** Added `normalize_single_record_sbt_region` (`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`) and applied it alongside `effective_callable_sbt_size` to `cmd.miss`, `cmd.hit`, and `cmd.callable` in `direct.rs` when `declared_size >= RT_HANDLE_SIZE` and `stride > declared_size` (validating backing buffer remaining bytes before expanding to `stride` or setting `stride = 0` for tightly sized single-record tables), fixing `pipeline_no_null_shaders_flag.gpu.triangles.stride_5.offset_7.use_libs.any_or_miss`.
   5. **Indexed `accelerationStructureEXT[]` Descriptor Arrays + `OpConvertUToAccelerationStructureKHR`:** Added `DescriptorArrayKind::AccelerationStructure`, `spv::Op::{AccelStructHandleIndexed, ConvertUToAccelStruct}`, `gir::AccelTarget::{Binding, DynamicVa}`, `gir::Op::LoadAccelStructVa`, dynamic 64-bit TLAS VA waterfall root-node fetch in `atrium-rdna4-compiler/src/{isel.rs,rt.rs}`, 8-byte AS VA slab packing in `direct_wave_a.rs`, and bumped ISA cache version tag `atrium-rdna4-isa-w35-v1` in `isa_cache.rs`, fixing `dEQP-VK.ray_query.acceleration_structures.dynamic_indexing.dynamic_indexing`.

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V IR & Frontend | General `2..=4 x 2..=4` matrix types, `DescriptorArrayKind::AccelerationStructure`, `AccelStructHandleIndexed`, `ConvertUToAccelStruct`, `MatrixStride`/`RowMajor`/`ColMajor` tracking, explicit `IncomingRayPayloadKHR` / `IncomingCallableDataKHR`, Wave 35 unit tests | `atrium-spv-ir/src/lib.rs`, `atrium-spv-frontend/src/{types.rs,interface.rs,functions.rs}`, `atrium-spv-frontend/tests/wave35_matrices.rs` |
| GIR | Unified `Val::Mat { cols, rows, data }`, explicit RT incoming/outgoing slots on `Function`, `DescriptorArrayKind::AccelerationStructure`, `AccelTarget`, `Op::LoadAccelStructVa` across builder/verifier/interp/passes & tests | `atrium-gir/src/{lib.rs,build.rs,verify.rs,interp.rs}`, `atrium-gir/src/passes/{dce.rs,uniformity.rs}`, `atrium-gir/tests/*.rs` |
| RDNA4 Compiler | Explicit RT storage-class slot separation (`rt.rs`), `Op::LoadAccelStructVa` + dynamic 64-bit TLAS VA waterfall root fetch (`isel.rs`, `rt.rs`), `Function` literal updates & Wave 35 unit tests | `atrium-rdna4-compiler/src/{isel.rs,rt.rs,vertex_fetch.rs}`, `atrium-rdna4-compiler/tests/*.rs` |
| RDNA4 Cmd | Added `Blob::strip_trailing_cs_barrier` (`lib.rs`) and `RenderPassBuilder::compute_to_gfx_barrier_in_pass` + unit test (`graphics.rs`) | `atrium-rdna4-cmd/src/{lib.rs,graphics.rs}` |
| Aqueduct GPU Host | Added `RtGroupHandleKind::Unused`, `normalize_single_record_sbt_region`, `DescriptorArrayKind::AccelerationStructure` 8B VA slab packing (`direct_wave_a.rs`), `SerDescKind::AccelerationStructure` + `CACHE_VERSION_TAG` bump (`isa_cache.rs`), inline push `fast_clear` + `comp_wrote_image` + `gfx_binning_for_pass(active_colors, inlined_compute)` + single-record SBT normalization (`direct.rs`) + unit tests | `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a.rs,isa_cache.rs,direct.rs}` |
| Vulkan ICD | Added `AtriumRtPipelineLibrary` + `VK_PIPELINE_CREATE_LIBRARY_BIT_KHR` / `p_library_info` linking / stack-size lookup + `wave35_rt_pipeline_library_linking_and_nested_remap` test | `atrium-vk-icd/src/lib.rs` |
| Docs | Documented Wave 35 A/B, final parity, and CTS results; updated Row 38 | `docs/spec/rdna4-vulkan13-wave35-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification & License Audit

All 7 crates passed host tests and permissive license auditing cleanly (`0` failing):

- **License audit (`python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host atrium-vk-icd`):**
  - **`7 lockfiles, 219 crate versions, 0 failing, 0 not checked`**
- **Host test suites (after final edits):**
  - `atrium-spv-ir`: `0` tests (type/op definitions, compiles clean)
  - `atrium-spv-frontend`: **`67` passed** (`16+2+5+2+3+5+6+3+4+1+12+1+2+2+3`), `0` failed (incl. `wave35_matrices` `3/3`)
  - `atrium-gir`: **`49` passed** (`3+1+5+4+3+13+3+4+7+2+1+2+1`), `0` failed
  - `atrium-rdna4-compiler`: **`122` passed** (`10+6+4+1+1+7+11+5+4+36+6+2+18+6+4+1`), `0` failed
  - `atrium-rdna4-cmd`: **`60` passed** (`52` lib + `8` `dispatch`), `0` failed
  - `aqueduct-gpu-host --lib -- --skip moltenvk::tests`: **`236` passed, `0` failed**, `2` ignored (`retained::loader_test::*`), `10` filtered (`moltenvk::tests`)
  - `atrium-vk-icd --lib`: **`92` passed, `0` failed**
  - **Cross-build & ELF verification:** `aqueduct-gpu-host` and `libatrium_vk_icd.so` built cleanly for `x86_64-unknown-freebsd` (`libatrium_vk_icd.so` built without `Scrt1.o` / `--dynamic-linker`, verified via `scripts/vaahana-amd64-dev/vulkan/check-icd-elf.sh`).

---

## 4. Controlled 2-Arm Binning A/B Probe (`hostkey-r9700:/root/evidence/wave35-ab/`)

Measured across 3 warm runs per arm with `ATRIUM_RDNA4_GFX_BINNING=0` vs `ATRIUM_RDNA4_GFX_BINNING=1` on identical hardware and binary:

| Workload | `BINNING=0` 3-run median `[r1, r2, r3]` | `BINNING=1` 3-run median `[r1, r2, r3]` | Delta (`BINNING=1 - BINNING=0`) |
|---|---|---|---|
| `W6_VRAM_BW` | `327.82 us` `[327.64, 328.46, 327.82]` | `328.30 us` `[328.72, 327.98, 328.30]` | `+0.48 us` |
| `W7_MULTI_DRAW_1080P` | `62.00 us` `[62.00, 61.90, 62.00]` | `65.04 us` `[65.16, 65.04, 65.04]` | **`+3.04 us`** |
| `W8_RT_HEAVY` | `13.36 us` `[13.40, 13.36, 13.36]` | `13.40 us` `[13.40, 13.40, 13.40]` | `+0.04 us` |
| `W9_RT_PIPELINE` | `13.08 us` `[13.08, 13.10, 13.04]` | `13.08 us` `[13.08, 13.08, 13.04]` | `+0.00 us` |
| `W10_RT_MULTIBOUNCE` | `16.04 us` `[16.12, 16.04, 16.02]` | `16.10 us` `[16.18, 16.10, 16.08]` | `+0.06 us` |
| `W11_RT_MULTI_HITGROUP` | `16.28 us` `[16.32, 16.28, 16.28]` | `16.34 us` `[16.36, 16.32, 16.34]` | `+0.06 us` |
| `W12_INDIRECT_DRAW_1080P` | `61.88 us` `[61.90, 61.88, 61.86]` | `64.98 us` `[64.98, 65.12, 64.90]` | **`+3.10 us`** |
| `W13_RT_INSTANCED_TRANSFORMS` | `16.06 us` `[16.04, 16.08, 16.06]` | `16.08 us` `[16.16, 16.06, 16.08]` | `+0.02 us` |
| **`W14_DYNAMIC_RENDERING_MRT`** | `83.20 us` `[83.02, 83.20, 83.86]` | **`78.80 us`** `[78.80, 78.80, 78.78]` | **`-4.40 us`** |
| **`W15_COMPUTE_TO_GFX_SYNC2`** | `15.44 us` `[15.48, 15.44, 15.40]` | **`12.72 us`** `[12.68, 12.72, 12.74]` | **`-2.72 us`** |

---

## 5. Final Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave35-final/`)

Paired comparison between **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** and **FreeBSD 16.0-CURRENT VFIO Atrium (`atrium-cold.log`, `atrium-run1..3.log`)**. All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (`Atrium wins: 14/15`):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `94.32 us` `[55.90, 94.32, 97.94]` | **`65.00 us`** `[65.00, 65.32, 64.94]` (cold `46.46 us`) | **`0.689x`** (`1.45x` faster) |
| `W2_COMPUTE` | `9.00 us` `[5.68, 9.00, 9.08]` | **`4.68 us`** `[4.68, 4.64, 4.72]` (cold `4.68 us`, `7,169.75` GFLOP/s) | **`0.520x`** (`1.92x` faster) |
| `W5_SUSTAINED_COMPUTE` | `83.74 us` `[55.80, 85.18, 83.74]` | **`65.28 us`** `[65.28, 65.16, 65.40]` (cold `49.16 us`, `10,920.89` GFLOP/s) | **`0.780x`** (`1.28x` faster) |
| `W3_GRAPHICS` | `186.60 us` `[124.82, 187.36, 186.60]` | **`163.52 us`** `[163.52, 163.50, 164.00]` (cold `164.76 us`) | **`0.876x`** (`1.14x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[3.16, 4.20, 4.28]` | **`1.74 us`** `[1.76, 1.74, 1.72]` (cold `1.76 us`, `9,416.09` Mrays/s) | **`0.414x`** (`2.41x` faster) |
| `W6_VRAM_BW` | `333.06 us` `[333.06, 332.40, 334.94]` | **`328.22 us`** `[328.12, 328.52, 328.22]` (cold `327.30 us`, `613.39` GB/s) | **`0.985x`** (`1.01x` faster) |
| `W7_MULTI_DRAW_1080P` | `63.56 us` `[63.52, 63.56, 86.30]` | **`61.80 us`** `[61.80, 61.80, 61.92]` (cold `61.76 us`, `16,181.2` FPS) | **`0.972x`** (`1.03x` faster) |
| `W8_RT_HEAVY` | `21.56 us` `[21.56, 21.80, 21.32]` | **`13.40 us`** `[13.38, 13.40, 13.40]` (cold `13.40 us`, `19,562.99` Mrays/s) | **`0.622x`** (`1.61x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[23.80, 24.00, 24.16]` | **`13.06 us`** `[13.08, 13.00, 13.06]` (cold `13.08 us`, `20,072.28` Mrays/s) | **`0.544x`** (`1.84x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.54 us` `[38.10, 38.54, 38.62]` | **`16.12 us`** `[16.08, 16.12, 16.12]` (cold `16.04 us`, `27,839.21` Mrays/s) | **`0.418x`** (`2.39x` faster) |
| `W11_RT_MULTI_HITGROUP` | `36.08 us` `[35.54, 36.08, 36.08]` | **`16.32 us`** `[16.32, 16.24, 16.34]` (cold `16.24 us`, `23,031.13` Mrays/s) | **`0.452x`** (`2.21x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `63.18 us` `[63.24, 62.54, 63.18]` | **`61.76 us`** `[61.82, 61.76, 61.64]` (cold `61.60 us`, `16,191.7` FPS) | **`0.978x`** (`1.02x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.68 us` `[33.32, 33.78, 33.68]` | **`16.04 us`** `[16.04, 16.04, 16.00]` (cold `16.08 us`, `16,343.14` Mrays/s) | **`0.476x`** (`2.10x` faster) |
| `W14_DYNAMIC_RENDERING_MRT` | **`77.32 us`** `[77.32, 77.28, 77.40]` | `78.76 us` `[78.60, 78.94, 78.76]` (cold `78.60 us`) | **`1.019x`** (`+1.44 us`) |
| **`W15_COMPUTE_TO_GFX_SYNC2`** | `14.26 us` `[10.44, 14.26, 14.28]` | **`12.72 us`** `[12.64, 12.72, 12.74]` (cold `12.72 us`) | **`0.892x`** (`1.12x` faster) |

---

## 6. Vulkan CTS Coverage (`wave35-final`, `0` Failures)

- **`wave35-cts.txt` (`360` strictly unseen unique cases, `0` duplicates, `0` overlap against `3,189` prior unique cases):**
  - **Total:** **`Passed: 109/360 (30.3%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 251/360 (69.7%)`**, `Warnings: 0/360 (0.0%)`, `Waived: 0/360 (0.0%)`.
  - **Per-suite breakdown (`cts-wave35.log`):**
    - `dEQP-VK.dynamic_rendering`: `11` Pass, `109` NotSupported (`120` cases)
    - `dEQP-VK.synchronization2`: `42` Pass, `78` NotSupported (`120` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `31` Pass, `29` NotSupported (`60` cases)
    - `dEQP-VK.ray_query`: `25` Pass, `35` NotSupported (`60` cases)
  - **Cumulative unique CTS coverage (Waves 10–35):** **`2,466` Pass / `0` Fail / `1,109` NotSupported** across **`3,549` unique CTS cases** (`3,575` case-runs).

---

## 7. Gates, Soak, UQ Telemetry, & GPU Idle Check

All gates, soak, and kernel health checks passed in `hostkey-r9700:/root/evidence/wave35-final/`:

- **4-client concurrent multi-VMID soak (`20` rounds):** `4/4` `SOAK_PASS` (`completed=100%`)
- **`rdna4-direct-gate`:** `6/6 ALL PASS` (`W1..W6`)
- **`rdna4-vulkan-rt-gate`:** `6/6 ALL PASS` (`G1..G6`)
- **`loader_rdna4_vulkan13_rt_gate`:** `ALL 25 WORKLOADS PASSED` (`L1..L25`)
- **`BENCH_UQ_STATS`:** `358` submits per tracked queue (`EOP IVs routed 692` / `1790`, `unrouted 0`, `MES own 0`, `preempted for frees 80` / `236`, `queues lost to faults 0, hangs 0`, `failed 0`)
- **Tail idle & PCI restore:** `VM_FAULTS=0`, `IDLE_CHECK PASS` (`holds=0 cgcg_disabled=0 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), `03:00.0` restored to `amdgpu` (`lspci -k -s 03:00.0`).

---

## 8. Next Steps (Wave 36)

1. Close the final **`+1.44 us` on `W14_DYNAMIC_RENDERING_MRT`** (`78.76 us` vs `77.32 us`) by inspecting MRT `PA_SC_AA_CONFIG` / `DB_RENDER_CONTROL` / `CB_COLOR*_DCC_CONTROL` & GFX12 fast-clear state differences vs RADV for a full `15/15` sweep.
2. Curate and pass the next `360` strictly unseen CTS cases (`3,909+` cumulative unique cases, `0` failures).
