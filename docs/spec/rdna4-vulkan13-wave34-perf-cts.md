# RDNA4 Vulkan 1.3 Wave 34: Unified Compute-to-GFX IB, Inline User-SGPR Push Constants, MRT Hoisting, & +360 CTS Cases (`0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-09  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 34 closes the compute-to-graphics synchronization2 bottleneck (`W15_COMPUTE_TO_GFX_SYNC2`: `52.39 us -> 16.78 us`, **3.12x faster**), narrows dynamic-rendering MRT overhead from `7.14 us` to **`1.50 us`** (`W14_DYNAMIC_RENDERING_MRT`: `84.42 us -> 78.90 us` vs Mesa 26.3.1 RADV `77.40 us`, **`1.019x`**), maintains **`13/15`** benchmark wins over RADV (`W1..W13` all `< 1.0x`), and validates **`+360`** strictly unseen CTS cases with **`0` failures**:

1. **Unified Compute-into-GFX IB + Scoped L1 Acquire (`W15_COMPUTE_TO_GFX_SYNC2` `52.39 us -> 16.78 us`):**
   - Added `RenderPassBuilder::append_compute_blob` and `RenderPassBuilder::compute_to_gfx_barrier(need_cs_flush, need_l1_acquire)` (`atrium-rdna4-cmd/src/graphics.rs`), plus `Blob::ends_with_acquire_l1` (`atrium-rdna4-cmd/src/lib.rs`).
   - Updated `aqueduct-gpu-host/src/tier3_rdna4/direct.rs` (`unified_comp_gfx_enabled()`, `ATRIUM_RDNA4_UNIFIED_COMP_GFX` default on) to keep pending `comp_blob` packets across `FrameOp::BeginRenderPass` and inline them directly ahead of `begin_render_pass` on `ENGINE_GFX` via `ensure_rp_builder_ready` with a single GPU-side `CS_PARTIAL_FLUSH` (when not already flushed by `PipelineBarrier`) + scoped per-WGP `acquire_l1()` (when `comp_blob` did not already end with `acquire_l1`), eliminating the synchronous `ENGINE_COMPUTE -> ENGINE_GFX` CPU fence wait and redundant `acquire_all` GL2 invalidation/writeback.
   - **Verified speedup:** `W15_COMPUTE_TO_GFX_SYNC2` drops **3.12x** from `52.39 us` (Wave 33) to **`16.78 us`** 3-run warm GPU median (`16.80 us` cold; `1.182x` vs RADV `14.20 us`), while all 54 supported unseen `synchronization2` CTS tests pass with `0` failures.

2. **Inline User-SGPR Push Constants (`<= 32 B` / `<= 8` Dwords):**
   - Extended `atrium-rdna4-compiler` (`Abi::inline_push_dwords`, `Abi::with_inline_push_dwords`, `Options::inline_push_constants`, `eligible_inline_push_dwords`, and `isel.rs` `Op::Load(Space::Push, off)` lowering directly to `V_MOV_B32` from user SGPRs `O::PS(...)` / scalar `smem_sgpr` instead of `push_ring` BAR writes and SMEM `S_LOAD`).
   - Wired inline push serialization and packing across `aqueduct-gpu-host/src/tier3_rdna4/{isa_cache.rs,direct_wave_a.rs,direct.rs}` (`SerAbi::inline_push_dwords`, `pack_inline_push_words`, `build_vs_user_sgprs_with_push`, `build_ps_user_sgprs_with_push`, `build_compute_user_sgprs_with_push`, `inline_push_enabled()`, bumped ISA cache keys `graphics-fs-v6` / `graphics-vs-v4` / `compute-v6`).

3. **Automatic GFX12 MRT Primitive Batch Binning & MRT Fast-Clear Preamble Hoisting (`W14_DYNAMIC_RENDERING_MRT` `84.42 us -> 78.90 us`):**
   - Enabled automatic GFX12 primitive batch binning (`PA_SC_BINNER_CNTL_0.BINNING_MODE = 0`) for MRT passes (`gfx_binning_for_pass(active_colors >= 2)` in `direct.rs`, overridable via `ATRIUM_RDNA4_GFX_BINNING=0|1`) while keeping the non-binning fast path for single-target passes.
   - Fixed MRT fast-clear preamble hoisting in `ensure_rp_builder_ready` (`direct.rs`): when `try_queue_mrt_fast_clear` set `rp.pre_clears_applied = true` ahead of first draw, `apply_rp_pre_clears` previously returned early and skipped hoisting `emit_preamble_and_rings` ahead of `leading_timestamps`, billing the GFX12 context preamble and NGG ring registers inside `TS0..TS1`. Hoisting `emit_preamble_and_rings(rings_va)` right before `rp.leading_timestamps.drain(..)` closed another `0.70 us` (`79.60 us -> 78.90 us`).

4. **Zero-Overlap `wave34-cts.txt` (`+360` Unseen Cases, `0` Failures):**
   - Curated `360` strictly unseen CTS cases (`0` overlap with `2,829` prior unique cases) across `dynamic_rendering`, `synchronization2`, `ray_tracing_pipeline`, and `ray_query`: **`154/360` (`42.8%`) Pass, `0/360` (`0.0%`) Fail, `206/360` (`57.2%`) NotSupported**, bringing cumulative coverage to **`2,357` Pass / `0` Fail / `858` NotSupported** across **`3,189` unique CTS cases** (`3,215` case-runs).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| RDNA4 Compiler | Added `Abi::inline_push_dwords`, `Options::inline_push_constants`, `eligible_inline_push_dwords` (`lib.rs`); direct user-SGPR `Op::Load(Space::Push, off)` lowering (`isel.rs`); unit test `inline_push_constants_vs_uses_user_sgprs_without_smem_load` (`tests/graphics_ext.rs`) | `atrium-rdna4-compiler/src/{lib.rs,isel.rs}`, `atrium-rdna4-compiler/tests/graphics_ext.rs` |
| RDNA4 Cmd | Added `Blob::ends_with_acquire_l1` (`lib.rs`); `RenderPassBuilder::append_compute_blob`, `compute_to_gfx_barrier(need_cs_flush, need_l1_acquire)`, and unit test `wave34_append_compute_blob_and_barrier_before_render_pass` (`graphics.rs`) | `atrium-rdna4-cmd/src/{lib.rs,graphics.rs}` |
| Aqueduct GPU Host | Added `SerAbi::inline_push_dwords` (`isa_cache.rs`); `pack_inline_push_words` and `build_{vs,ps}_user_sgprs_with_push` (`direct_wave_a.rs`); `build_compute_user_sgprs_with_push`, `PendingQueryWrites::take_all`, `gfx_binning_for_pass`, `unified_comp_gfx_enabled`, inline push fast/miss paths, unified compute-into-GFX submission + leading preamble hoisting in `ensure_rp_builder_ready`, bumped ISA cache keys, and `wave34_inline_push_user_sgprs_pack_layout_and_offsets` (`direct.rs`) | `aqueduct-gpu-host/src/tier3_rdna4/{isa_cache.rs,direct_wave_a.rs,direct.rs}` |
| Docs | Recorded Wave 34 results, CTS totals, and Wave 35 handoff | `docs/spec/rdna4-vulkan13-wave34-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification & License Audit

All modified crates passed host tests and permissive license auditing cleanly (`0` failing):

- **License audit (`python3 scripts/licence-audit.py atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host`):**
  - **`3 lockfiles, 164 crate versions, 0 failing, 0 not checked`**
- **Host test suites (after final edits per crate):**
  - `atrium-rdna4-compiler`: **`120` passed across all lib & integration targets (`10+6+4+1+1+7+11+5+4+34+6+2+18+6+4+1`), `0` failed**
  - `atrium-rdna4-cmd`: **`59` passed (`51` lib + `8` `dispatch`), `0` failed**
  - `aqueduct-gpu-host --lib -- --skip moltenvk::tests`: **`235` passed, `0` failed, `2` ignored (`retained::loader_test::*`), `10` `moltenvk::tests` filtered out**

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700`, `W1..W15 --broaden`)

Paired measurements compare **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** against **FreeBSD 16.0-CURRENT VFIO Atrium (`guest-cmd.log`)** across 3 warm runs (`run 1..3`) stored in `hostkey-r9700:/root/evidence/wave34-final/`. All 15 workloads printed `PASS` across cold (`run_id=0`) and all 3 warm runs:

| Workload | Mesa 26.3.1 RADV 3-run median (`gpu_med_us` / `[r1, r2, r3]`) | Atrium 3-run median (`gpu_med_us` / `[r1, r2, r3]` / cold) | Atrium vs RADV (`gpu_med_us`) |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `93.52 us` (`[54.96, 93.52, 94.44]`) | `65.00 us` (`[65.06, 64.98, 65.00]`; cold `48.42 us`) | **`0.695x`** (`1.44x` faster) |
| `W2_COMPUTE` | `9.00 us` (`[5.64, 9.00, 9.16]`) | `4.68 us` (`[4.68, 4.72, 4.68]`; cold `4.68 us`, `7,169.75` GFLOP/s) | **`0.520x`** (`1.92x` faster) |
| `W5_SUSTAINED_COMPUTE` | `85.00 us` (`[55.62, 85.00, 85.42]`) | `65.44 us` (`[65.44, 65.44, 65.46]`; cold `49.36 us`, `10,876.64` GFLOP/s) | **`0.770x`** (`1.30x` faster) |
| `W3_GRAPHICS` | `187.22 us` (`[125.38, 187.44, 187.22]`) | `164.30 us` (`[164.24, 164.30, 164.76]`; cold `167.64 us`) | **`0.878x`** (`1.14x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` (`[3.16, 4.20, 4.24]`) | `1.72 us` (`[1.72, 1.72, 1.76]`; cold `1.76 us`, `9,309.09` Mrays/s) | **`0.410x`** (`2.44x` faster) |
| `W6_VRAM_BW` | `333.10 us` (`[333.10, 332.56, 334.80]`) | `328.16 us` (`[328.16, 328.64, 327.96]`; cold `327.32 us`, `615.08` GB/s) | **`0.985x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `86.20 us` (`[63.60, 86.20, 86.24]`) | `62.56 us` (`[62.46, 62.58, 62.56]`; cold `62.40 us`, `16,025.6` FPS) | **`0.726x`** (`1.38x` faster) |
| `W8_RT_HEAVY` | `21.80 us` (`[21.08, 21.82, 21.80]`) | `13.44 us` (`[13.52, 13.40, 13.44]`; cold `13.52 us`, `19,389.35` Mrays/s) | **`0.617x`** (`1.62x` faster) |
| `W9_RT_PIPELINE` | `24.12 us` (`[23.92, 24.12, 24.20]`) | `13.08 us` (`[13.04, 13.08, 13.16]`; cold `13.06 us`, `20,072.28` Mrays/s) | **`0.542x`** (`1.84x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.80 us` (`[38.04, 38.80, 38.90]`) | `16.20 us` (`[16.16, 16.20, 16.22]`; cold `16.12 us`, `27,839.21` Mrays/s) | **`0.418x`** (`2.40x` faster) |
| `W11_RT_MULTI_HITGROUP` | `36.28 us` (`[35.56, 36.28, 36.36]`) | `16.36 us` (`[16.32, 16.36, 16.36]`; cold `16.34 us`, `23,002.94` Mrays/s) | **`0.451x`** (`2.22x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `63.44 us` (`[63.30, 63.44, 63.44]`) | `62.36 us` (`[62.36, 62.54, 62.32]`; cold `62.36 us`, `16,035.9` FPS) | **`0.983x`** (`1.02x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.64 us` (`[33.42, 33.64, 33.80]`) | `16.08 us` (`[16.00, 16.08, 16.12]`; cold `16.08 us`, `16,302.49` Mrays/s) | **`0.478x`** (`2.09x` faster) |
| **`W14_DYNAMIC_RENDERING_MRT`** | `77.40 us` (`[77.42, 77.34, 77.40]`) | **`78.90 us`** (`[78.76, 78.90, 79.04]`; cold `78.88 us`) | **`1.019x`** (`+1.50 us`, down from `84.42 us`) |
| **`W15_COMPUTE_TO_GFX_SYNC2`** | `14.20 us` (`[10.48, 14.24, 14.20]`) | **`16.78 us`** (`[16.80, 16.78, 16.76]`; cold `16.80 us`) | **`1.182x`** (`+2.58 us`, **3.12x** faster than `52.39 us`) |

---

## 5. Vulkan CTS Coverage (`wave34-final`, `0` Failures)

- **`wave34-cts.txt` (`360` unique unseen cases, `0` duplicates, `0` overlap against `2,829` prior unique cases):**
  - **Total:** **`Passed: 154/360 (42.8%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 206/360 (57.2%)`**, `Warnings: 0/360 (0.0%)`, `Waived: 0/360 (0.0%)`.
  - **Per-suite breakdown (`cts-wave34.log`):**
    - `dEQP-VK.dynamic_rendering`: `10` Pass, `110` NotSupported (`120` cases)
    - `dEQP-VK.synchronization2`: `54` Pass, `66` NotSupported (`120` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `60` Pass, `0` NotSupported (`60` cases)
    - `dEQP-VK.ray_query`: `30` Pass, `30` NotSupported (`60` cases)
  - **Cumulative unique CTS coverage (Waves 10–34):** **`2,357` Pass / `0` Fail / `858` NotSupported** across **`3,189` unique CTS cases** (`3,215` case-runs).

---

## 6. Gates, Soak, UQ Telemetry, & GPU Idle Check

All gates, soak, and kernel health checks passed in `hostkey-r9700:/root/evidence/wave34-final/`:

- **4-client concurrent multi-VMID soak (`20` rounds):** `4/4` `SOAK_PASS` (`completed=100%`)
- **`rdna4-direct-gate`:** `6/6 ALL PASS` (`W1..W6`)
- **`rdna4-vulkan-rt-gate`:** `6/6 ALL PASS` (`G1..G6`)
- **`loader_rdna4_vulkan13_rt_gate`:** `ALL 25 WORKLOADS PASSED` (`L1..L25`)
- **`BENCH_UQ_STATS`:** `358` submits per tracked queue (`EOP IVs routed 692` / `1790`, `unrouted 0`, `MES own 0`, `queues lost to faults 0, hangs 0`, `preempted for frees 80` / `236` `failed 0`)
- **Tail idle & PCI restore:** `VM_FAULTS=0`, `IDLE_CHECK PASS` (`holds=0 cgcg_disabled=0 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), `03:00.0` restored to `amdgpu`.

---

## 7. Next Steps (Wave 35)

1. Close the remaining **`+1.50 us` on `W14_DYNAMIC_RENDERING_MRT`** (`78.90 us` vs `77.40 us`) and **`+2.58 us` on `W15_COMPUTE_TO_GFX_SYNC2`** (`16.78 us` vs `14.20 us`) via GFX12 DCC/HiZ fast-clear and `ATRIUM_RDNA4_GFX_BINNING=0` vs `1` A/B profiling on MRT passes for a full `15/15` RADV sweep.
2. Curate and pass the next `360` strictly unseen CTS cases (`3,549+` cumulative unique cases, `0` failures).
