# RDNA4 Vulkan 1.3 Wave 36: `W14` Inline-Push + Direct-FP16 + Binning Tuning (`1.014x` RADV), 5 CTS Fixes, & `+360` Cases (`0` Failures, `3,909` Cumulative)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 36 narrows `W14_DYNAMIC_RENDERING_MRT` from `78.76 us` down to **`78.00 us`** (warm `[77.72, 78.00, 78.00]`, cold `78.08 us`, **`1.014x`** vs fresh paired Linux Mesa 26.3.1 RADV `76.96 us`) while preserving **`14/15` RADV wins** (`W1..W13` and `W15` all `< 1.0x`, `0` regressions) with controlled multi-arm A/B proof, and lands **five Vulkan 1.3 conformance fixes** across graphics, SPIR-V, compiler regalloc/codegen, and deferred host operations to pass **`+360` strictly unseen zero-overlap CTS cases** (`88` Pass / `0` Fail / `272` NotSupported, `0` Warnings, `0` Waived) with `VM_FAULTS=0` and `IDLE_CHECK PASS`:

1. **`W14_DYNAMIC_RENDERING_MRT` Optimization (`78.76 us` -> `78.00 us`, `1.014x` vs RADV `76.96 us`, `14/15` RADV Wins):**
   - **64 B Inline Push Constants (`<= 16` User SGPRs):** Expanded `MAX_INLINE_PUSH_DWORDS` from `8` (`32 B`) to **`16` (`64 B`)** in `atrium-rdna4-compiler/src/lib.rs`, keeping scalarized `f32`/`i32` push loads in VS/FS/CS user SGPRs up to the 16-SGPR ABI limit.
   - **Direct FP16 Export Packing & Constant-Pair Folding:** Extended `atrium-rdna4-compiler/src/isel.rs` with direct constant-pair folding into packed FP16 exports and a pre-packed `Ty::V(Scalar::I32, 2)` FP16 export path (`V_CVT_PK_RTZ_F16_F32` / `SPI_SHADER_FP16_ABGR`), used by a compact MRT/FP16 `fast_clear` GIR kernel in `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}`.
   - **256x256 Binning & Controlled A/B Proof (`hostkey-r9700:/root/evidence/wave36-ab/`, `/root/evidence/wave36-ab2/`):** Controlled 11-arm testing across inline push, `PA_SC_BINNER_CNTL_0` `BIN_SIZE_{X,Y}_EXTEND`, binning enablement, and `DB_RENDER_OVERRIDE` locked `(3, 3)` (`256x256`, `BIN_SIZE_X_EXTEND=3`, `BIN_SIZE_Y_EXTEND=3`) as the default in `atrium-rdna4-cmd/src/graphics.rs` (eliminating `-0.22 us` over `(2, 2)` and `-0.76..+4.84 us` vs smaller bins/no binning on MRT), alongside ISA cache bumps (`graphics-vs-v5`, `graphics-fs-v8`, `compute-v7`).

2. **Five Vulkan 1.3 Conformance Fixes Across 7 Crates (`Failed: 0/360` on `wave36-cts.txt`):**
   1. **Indexed NGG Vertex Reuse Drop (`dEQP-VK.draw.*.instanced.draw_indexed*_point_list` / `triangle_list`):** Decoded QPA images (`/root/evidence/wave36-point-diag/point-img.qpa`) showed every 128-index NGG subgroup dropping vertices past per-subgroup unique rank `18` (`42/64` non-black pixels for `ic=1`) while non-indexed `draw` passed. Two bare-metal R9700 multi-arm diagnostic boots (`/root/evidence/wave36-ngg-diag`, `/root/evidence/wave36-ngg-diag2`) isolated **`VGT_REUSE_OFF = 1`** as the exact single-register fix passing `2/2` (`point_list` + `triangle_list`) with `0` regressions on `W1..W15`. Updated `Graphics::preamble()` in `atrium-rdna4-cmd/src/graphics.rs` to set `VGT_REUSE_OFF = 1` with unit test `wave36_vgt_reuse_off_enabled_in_preamble`.
   2. **`OpCompositeConstruct` / `Load` / `Store` on `SpvOp::TypeArray` (`multiple_interpolation`):** Extended `atrium-spv-frontend/src/functions.rs` (`CompositeConstruct`, `Load`, `load_struct_ssa`, `load_indexed_struct_ssa`, `compute_struct_member_layouts`, and recursive `store_composite_ssa_fields`) to support `SpvOp::TypeArray` (`1..=1024`), preventing `Malformed("type id ... not found")`.
   3. **`Null` Scalar Integer Index in `OpAccessChain` (`webgl_spirv_loop`):** Added `constant_access_chain_index_u32` in `atrium-spv-frontend/src/functions.rs` to lower `ConstantKind::Null` for scalar integer index types to `0` while rejecting non-integer `Null` constants.
   4. **64-Bit Integer Vectors `i64vec*` / `u64vec*` (`subgroupbroadcast_nonconst_i64vec4`):** Added `VecElement::{I64, U64}` (`atrium-spv-ir/src/lib.rs`), 8-byte layout/conversion support (`atrium-spv-frontend/src/{types.rs,interface.rs,functions.rs}`), `Scalar::I64` vec/null lowering (`atrium-gir/src/build.rs`), dword-scaled `Op::Extract`/`Op::Construct`, chunked `<= 4`-dword (`B32`..`B128`) SMEM/Workgroup/Global/Indexed loads & stores, and even-aligned multi-dword VGPR groups in `atrium-rdna4-compiler/src/{isel.rs,regalloc.rs}`.
   5. **`VK_KHR_deferred_host_operations` (`multithreaded_compilation_dho.s2_l23`):** Added bounded `deferred_ops` tracking (`MAX_DEFERRED_OPERATIONS = 4096`) on `AtriumDevice` and implemented all five entry points (`vkCreateDeferredOperationKHR`, `vkDestroyDeferredOperationKHR`, `vkGetDeferredOperationMaxConcurrencyKHR` returning `0`, `vkGetDeferredOperationResultKHR`, `vkDeferredOperationJoinKHR`), wiring `vkCreateRayTracingPipelinesKHR` to record completion status and registering all five in `vkGetDeviceProcAddr` (`caps.accel_struct()`) and `vk_icdGetInstanceProcAddr` (`atrium-vk-icd/src/lib.rs`).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V IR & Frontend | `VecElement::{I64, U64}`, `TypeArray` aggregate construct/load/store, `ConstantKind::Null` integer `AccessChain` indices, `SConvert`/`UConvert` & 8B element layouts, Wave 36 unit tests | `atrium-spv-ir/src/lib.rs`, `atrium-spv-frontend/src/{types.rs,interface.rs,functions.rs}`, `atrium-spv-frontend/tests/wave36_cts.rs` |
| GIR | Mapped `VecElement::{I64, U64}` to `Scalar::I64` and `ConstNull` `i64` vectors via `konst64(0)` | `atrium-gir/src/build.rs` |
| RDNA4 Compiler | `64 B` inline push cap (`MAX_INLINE_PUSH_DWORDS = 16`), FP16 export constant-pair folding & pre-packed `i32x2` exports, `64`-bit vector `Extract`/`Construct` + chunked `<= 4`-dword mem ops + even-aligned VGPR groups, regression tests | `atrium-rdna4-compiler/src/{lib.rs,isel.rs,regalloc.rs}`, `atrium-rdna4-compiler/tests/{graphics.rs,graphics_ext.rs}` |
| RDNA4 Cmd | Added `set_bin_size_extend`, `set_depth_render_override`, default `(3, 3)` binning extents, `VGT_REUSE_OFF = 1` in `Graphics::preamble()`, plus `wave36_vgt_reuse_off_enabled_in_preamble` | `atrium-rdna4-cmd/src/graphics.rs` |
| Aqueduct GPU Host | Compact MRT/FP16 `fast_clear` GIR with inline push & pre-packed FP16, ISA cache key bumps (`graphics-vs-v5`, `graphics-fs-v8`, `compute-v7`), `ATRIUM_RDNA4_BIN_EXTEND` & `ATRIUM_RDNA4_DB_OVERRIDE` | `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}` |
| Vulkan ICD | `VK_KHR_deferred_host_operations` (5 entry points + `vkCreateRayTracingPipelinesKHR` result tracking + proc lookup + unit tests) | `atrium-vk-icd/src/lib.rs` |
| Docs | Documented Wave 36 A/B tables, final parity, CTS fixes, and gate results; updated Row 38 | `docs/spec/rdna4-vulkan13-wave36-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification & License Audit

All 7 Wave 36 crates passed permissive license auditing and targeted host test verification (`0` failing in checked suites):

- **License audit (`python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host atrium-vk-icd`):**
  - **`7 lockfiles, 396 lock-checked entries` (`0+4+70+4+0+163+155`), `0 failing, 0 not checked`**
- **Host test suites (after final edits):**
  - `atrium-spv-ir`: `0 passed, 0 failed` (type/op definitions compile cleanly across 2 targets)
  - `atrium-spv-frontend`: **`70 passed, 0 failed`** (17 suites, incl. `wave36_cts` `3/3`)
  - `atrium-gir`: **`49 passed, 0 failed`** (15 suites)
  - `atrium-rdna4-compiler`: **`125 passed, 0 failed`** (17 suites, incl. `graphics` `8/8` and `graphics_ext` `13/13`)
  - `atrium-rdna4-cmd`: **`62 passed, 0 failed`** (`54` lib + `8` `dispatch`)
  - `aqueduct-gpu-host --lib -- --skip moltenvk::tests::`: **`236 passed, 0 failed`**, `2` ignored (`retained::loader_test::*`), `10` filtered (`moltenvk::tests` require local MoltenVK ICD on macOS)
  - `atrium-vk-icd --lib`: **`92 passed, 0 failed`** (incl. `VK_KHR_deferred_host_operations` lookup + lifecycle tests). *(Note: running `atrium-vk-icd` full integration targets on macOS hits pre-existing failures in `end_to_end::checked_map_returns_the_read_error_without_publishing_a_pointer` [`0 != -4` from prior `device_dirty` skip] and `atrium-spv-compile`-dependent tier2 suites when `atrium-spv-compile` is not built locally.)*
  - **Cross-build verification:** `aqueduct-gpu-host` built cleanly for `x86_64-unknown-freebsd`; `libatrium_vk_icd.so` built cleanly for `x86_64-unknown-freebsd` (`scripts/vaahana-amd64-dev/vulkan/check-icd-elf.sh` PASS).

---

## 4. Controlled `W14` A/B Matrix (`hostkey-r9700:/root/evidence/wave36-ab`, `wave36-ab2`)

Measured across 3 warm runs per arm on bare-metal R9700 VFIO before locking `(3, 3)` binning + `64 B` inline push as defaults (`r1, r2, r3` in `us`):

### Round 1 (`/root/evidence/wave36-ab`)
| Arm | `W14_DYNAMIC_RENDERING_MRT` med `[r1, r2, r3]` | `W7` med | `W12` med | `W15` med |
|---|---|---|---|---|
| `arm0_inline0` | `78.84 us` `[78.72, 78.84, 78.96]` | `62.60 us` | `62.66 us` | `13.04 us` |
| **`arm1_default` (`inline64`, `(2,2)`, `db=1<<12`)** | **`78.38 us`** `[78.42, 78.34, 78.38]` | `61.90 us` | `61.96 us` | `12.76 us` |
| `arm3_bin11` (`BIN_EXTEND=11`) | `78.92 us` `[78.80, 78.92, 79.20]` | `61.98 us` | `61.90 us` | `12.76 us` |
| `arm4_bin12` (`BIN_EXTEND=12`) | `78.54 us` `[78.58, 78.42, 78.54]` | `61.98 us` | `62.12 us` | `12.78 us` |
| `arm5_bin01` (`BIN_EXTEND=01`) | `79.74 us` `[79.74, 79.60, 79.78]` | `62.24 us` | `62.02 us` | `12.76 us` |
| `arm6_nobin` (`BINNING=0`) | `83.00 us` `[83.00, 82.72, 83.42]` | `62.02 us` | `62.06 us` | `15.48 us` |
| `arm7_db0` (`DB_OVERRIDE=0`) | `78.58 us` `[78.52, 78.58, 78.60]` | `61.96 us` | `62.02 us` | `12.76 us` |
| `arm8_combo` (`BIN_EXTEND=11`, `DB_OVERRIDE=0`) | `79.20 us` `[79.20, 79.06, 79.34]` | `62.22 us` | `62.24 us` | `12.76 us` |

### Round 2 (`/root/evidence/wave36-ab2`)
| Arm | `W14_DYNAMIC_RENDERING_MRT` med `[r1, r2, r3]` | `W7` med | `W12` med | `W15` med |
|---|---|---|---|---|
| `arm_bin22` (`BIN_EXTEND=22`) | `78.38 us` `[78.38, 78.36, 78.40]` | `62.04 us` | `61.88 us` | `12.72 us` |
| `arm_bin32` (`BIN_EXTEND=32`) | `78.40 us` `[78.40, 78.46, 78.40]` | `61.98 us` | `62.08 us` | `12.72 us` |
| **`arm_bin33` (`BIN_EXTEND=33`, `256x256`)** | **`78.16 us`** `[78.20, 78.16, 78.12]` | `62.08 us` | `61.98 us` | `12.72 us` |

---

## 5. Final Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave36-final/`)

Paired comparison between **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** and **FreeBSD 16.0-CURRENT VFIO Atrium (`atrium-cold.log`, `atrium-run1..3.log`)**. All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `14/15`**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`48.82 us`** `[48.78, 48.82, 49.02]` (cold `48.74 us`) | **`0.506x`** (`1.98x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.68 us`** `[4.68, 4.72, 4.68]` (cold `4.68 us`, `7,108.99` GFLOP/s) | **`0.518x`** (`1.93x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`52.02 us`** `[51.94, 52.02, 65.36]` (cold `52.04 us`, `10,320.47` GFLOP/s) | **`0.627x`** (`1.59x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`163.76 us`** `[163.64, 163.76, 163.88]` (cold `164.82 us`) | **`0.895x`** (`1.12x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.76 us`** `[1.76, 1.76, 1.76]` (cold `1.74 us`, `9,309.09` Mrays/s) | **`0.419x`** (`2.39x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.48 us`** `[328.18, 328.48, 328.60]` (cold `327.32 us`, `612.90` GB/s) | **`0.980x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`62.14 us`** `[62.12, 62.14, 62.16]` (cold `61.94 us`, `16,092.7` FPS) | **`0.723x`** (`1.38x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.42 us`** `[13.42, 13.40, 13.70]` (cold `13.40 us`, `19,562.99` Mrays/s) | **`0.621x`** (`1.61x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.12 us`** `[13.12, 13.12, 13.12]` (cold `13.12 us`, `19,980.49` Mrays/s) | **`0.547x`** (`1.83x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.20 us`** `[16.20, 16.10, 16.24]` (cold `16.16 us`, `27,873.79` Mrays/s) | **`0.421x`** (`2.38x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.32 us`** `[16.36, 16.32, 16.28]` (cold `16.32 us`, `23,031.13` Mrays/s) | **`0.454x`** (`2.20x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.92 us`** `[61.92, 61.86, 62.00]` (cold `61.78 us`, `16,165.5` FPS) | **`0.985x`** (`1.01x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.10 us`** `[16.10, 16.12, 16.10]` (cold `16.12 us`, `16,262.03` Mrays/s) | **`0.480x`** (`2.08x` faster) |
| `W14_DYNAMIC_RENDERING_MRT` | **`76.96 us`** `[77.04, 76.96, 76.88]` | `78.00 us` `[77.72, 78.00, 78.00]` (cold `78.08 us`) | **`1.014x`** (`+1.04 us`) |
| **`W15_COMPUTE_TO_GFX_SYNC2`** | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.72 us`** `[12.68, 12.72, 12.76]` (cold `12.76 us`) | **`0.898x`** (`1.11x` faster) |

---

## 6. Vulkan CTS Coverage (`wave36-final`, `0` Failures)

- **`wave36-cts.txt` (`360` strictly unseen zero-overlap unique cases against `3,549` prior unique cases):**
  - **Total:** **`Passed: 88/360 (24.4%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 272/360 (75.6%)`**, `Warnings: 0/360 (0.0%)`, `Waived: 0/360 (0.0%)`.
  - **Per-suite breakdown (`cts-wave36.log`):**
    - `dEQP-VK.compute`: `5` Pass, `0` Fail, `35` NotSupported (`40` cases)
    - `dEQP-VK.draw`: `5` Pass, `0` Fail, `35` NotSupported (`40` cases)
    - `dEQP-VK.dynamic_rendering`: `5` Pass, `0` Fail, `55` NotSupported (`60` cases)
    - `dEQP-VK.ray_query`: `27` Pass, `0` Fail, `33` NotSupported (`60` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `32` Pass, `0` Fail, `28` NotSupported (`60` cases)
    - `dEQP-VK.subgroups`: `9` Pass, `0` Fail, `31` NotSupported (`40` cases)
    - `dEQP-VK.synchronization2`: `5` Pass, `0` Fail, `55` NotSupported (`60` cases)
  - **Cumulative unique CTS coverage (Waves 10–36):** **`2,554` Pass / `0` Fail / `1,381` NotSupported** across **`3,909` unique CTS cases** (`3,935` case-runs).

---

## 7. Gates, Soak, UQ Telemetry, & GPU Idle Check

All gates, soak, and kernel health checks passed in `hostkey-r9700:/root/evidence/wave36-final/`:

- **4-client concurrent multi-VMID soak (`20` rounds):** `4/4` `SOAK_PASS` (`completed=100%`)
- **`rdna4-direct-gate`:** `6/6 ALL PASS` (`W1..W6`)
- **`rdna4-vulkan-rt-gate`:** `6/6 ALL PASS` (`G1..G6`)
- **`loader_rdna4_vulkan13_rt_gate`:** `ALL 25 WORKLOADS PASSED` (`L1..L25`)
- **`BENCH_UQ_STATS`:** `358` submits per tracked queue (`EOP IVs routed 690` / `1788` / `3825`, `unrouted 0`, `MES own 0`, `preempted for frees 76` / `228` / `754`, `queues lost to faults 0, hangs 0`, `failed 0`)
- **Tail idle & PCI restore:** `VM_FAULTS=0`, `IDLE_CHECK PASS` (`holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), `03:00.0` cleanly restored to `amdgpu`, `0` leftover `/root/run-r9700-*` disposable VM dirs.
