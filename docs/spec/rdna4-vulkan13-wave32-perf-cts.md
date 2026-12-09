# RDNA4 Vulkan 1.3 Wave 32: `EXPCNT` Hazard Fix, MRT Fast RB Clear, Pipeline RT Skip Flags, `W14_DYNAMIC_RENDERING_MRT`, & +360 CTS Cases (`0` Failures)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-09  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 32 eliminates all remaining Vulkan 1.3 dynamic-rendering and MRT correctness gaps from Wave 31, accelerates multi-target `ClearAttachments` by **`30.8x`** with a single-pass RB fullscreen clear, fixes `StorageImageExtendedFormats` (`r16ui`) and pipeline-level RT skip flags without corrupting `gl_IncomingRayFlagsEXT`, and sweeps **`+360`** unseen CTS cases with **`0` failures**:

1. **Finding A — Per-Attachment MRT `loadOp`/`clearValue` & `vkCmdExecuteCommands` Push-Constant Invalidation (`atrium-vk-icd/src/lib.rs`):**
   - Replaced scalar first-attachment `clear_value` forwarding in `vkCmdBeginRendering` with per-attachment `color_clears` forwarding so each MRT attachment (`0..3`) receives its exact `clear_value` and `loadOp` (`CLEAR` vs `LOAD` / `DONT_CARE`).
   - Reset `cb.last_emitted_push_constants = None` on `vkCmdExecuteCommands` so secondary command buffer execution never leaves stale cached push-constant state on the primary command buffer.
   - **Verified:** All 4 Wave 31 MRT attachment failures (`suballocation.attachment.{3.246,3.264,3.373,4.541}`) pass `4/4` on bare-metal R9700.
2. **Finding B — GFX12 `EXPCNT` Write-After-Read (`WAR`) Hazard Fix (`atrium-rdna4-compiler/src/emit.rs`):**
   - 5-way bare-metal VFIO bisection isolated `random.seed0` / `random.seed0_multiview` failures (`b0_pixels=0`, `13/13` occlusion = `0`) to vertex shaders (`rand.vert`) emitting `EXPORT pos0, v[10..13], done=1` immediately followed by `attr_ring_stores` overwriting `v10` without waiting on `EXPCNT`, collapsing exported vertex positions to degenerate primitives.
   - Added `exports: VecDeque<Vec<u16>>` + `wait_exp_for(&mut self, writes)` in `emit.rs` across all VGPR-writing `MI` arms (`MI::Valu`, `MI::Global`, `MI::Ds`, `MI::Scratch`, `MI::ParamLoad`, `MI::Interp`, `MI::MovDpp`, `MI::FmaMixF16Dpp`, `MI::Image`, `MI::Sample`) and `S_WAIT_EXPCNT 0` in `MI::Branch` while preserving pipelined fragment `WAIT_EXP` (`!dis.contains("S_WAIT_EXPCNT")` at `MI::Label` / `Endpgm`).
   - **Verified:** Both `random.seed0` and `random.seed0_multiview` pass on bare-metal R9700 (`6/6` Wave 31 failure recheck: **`100%` Pass, `0` Fail**).
3. **`W14_DYNAMIC_RENDERING_MRT` Workload & `30.8x` MRT Fast RB Clear (`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`):**
   - Added paired benchmark workload **`W14_DYNAMIC_RENDERING_MRT`** (`1920x1080`, `4` color attachments `[2x R8G8B8A8_UNORM, 1x R16G16B16A16_SFLOAT, 1x R32_UINT]` + `D32_SFLOAT` depth, `192` draws across 64×3 MRT stages).
   - Initial implementation executed `ClearAttachments` via synchronous `ENGINE_COMPUTE` DMA fills plus CPU BAR row-by-row 16.6 MB writes on linear `R16G16B16A16_SFLOAT` (**`3,587.79 us` GPU median** in `wave32-smoke` baseline).
   - Replaced eligible full-rect, single-layer, non-MSAA, non-sRGB MRT `FrameOp::ClearAttachments` calls with **`PendingMrtRbClear`** + **`build_fast_clear_mrt_gir(num_outputs)`** (`96`-byte push slots holding MRT0..3 raw `u32` clear words at offsets `0..64` + `z_clear` at `64..68`, `ps_fp16_export_mask = 0` via `SPI_SHADER_32_ABGR` for uniform float/unorm/uint handling and `CB_TARGET_MASK` partial-subset support), coalescing all 4 color clears + depth clear into one fullscreen RB draw inside the primary render pass IB.
   - **Verified speedup:** Atrium `W14_DYNAMIC_RENDERING_MRT` drops from `3,587.79 us` -> **`116.38 us`** GPU median (**`30.8x` faster**) vs Linux Mesa 26.3.1 RADV **`77.26 us`** (`ALL_PASS`), while Atrium continues beating RADV on **`13/13`** prior paired workloads (`W1..W13`).
4. **Finding C — `StorageImageExtendedFormats` (`r16ui`) Support (`aqueduct-gpu-host/src/shader_validator.rs`, `atrium-spv-frontend/src/lib.rs`):**
   - Allowlisted `StorageImageExtendedFormats` (SPIR-V capability `42`) in both the host SPIR-V validator (`is_allowed_capability`) and SPIR-V frontend (`translate`), unblocking `R16Uint` compute/fragment/vertex storage images cleanly (`19/19` `r16_uint` CTS cases pass).
5. **Finding D — Pipeline-Level `VK_PIPELINE_CREATE_RAY_TRACING_SKIP_{TRIANGLES,AABBS}_BIT_KHR` (`atrium-vk-icd`, `aqueduct-gpu-host`, `atrium-rdna4-compiler`):**
   - Mapped `VK_PIPELINE_CREATE_RAY_TRACING_SKIP_TRIANGLES_BIT_KHR` (`0x1000`) -> `0x100` and `SKIP_AABBS_BIT_KHR` (`0x2000`) -> `0x200` into `PreparedRtPipeline.pipeline_ray_flags` / `RtSbtConfig.pipeline_ray_flags` and included them in both `rt_pipeline_key_hash` (`atrium-pipe-rt-v2`) and `PreparedRtPipeline.pipeline_digest`.
   - Crucially, `LinkState::lower_trace_ray` (`atrium-rdna4-compiler/src/rt.rs`) ORs `pipeline_ray_flags` ONLY into `traversal_ray_flags` passed to `Op::RayQueryInitialize`, keeping the shader-visible `ray_flags` (`Builtin::IncomingRayFlags`) equal to the `OpTraceRayKHR` operand as required by `VK_KHR_ray_tracing_pipeline` / CTS `incomingrayflagsext` (`100/100` Pass).
6. **Zero-Overlap `wave32-cts.txt` (`+360` Unseen Cases, `0` Failures):**
   - Curated `360` strictly unseen CTS cases (`0` duplicates, `0` overlap with all `2,109` prior unique cases) across `dynamic_rendering.primary_cmd_buff.{suballocation, random}`, `synchronization2.op.single_queue`, and `ray_tracing_pipeline.builtin.incomingrayflagsext.{aabs, triangles}`: **`195/360` (`54.2%`) Pass, `0/360` (`0.0%`) Fail, `165/360` (`45.8%`) NotSupported**, plus **`6/6` Pass (`0` Fail)** on Wave 31 failure recheck.
   - **Cumulative CTS Coverage (Waves 10–32):** **`2,008` Pass / `0` Fail / `487` NotSupported** across **`2,469`** strictly deduplicated unique test names (`2,495` total tracked wave case-runs; the `6/6` Wave 31 recheck re-verified previously counted cases).

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| SPIR-V Frontend | Allowlisted `Capability::StorageImageExtendedFormats` + `storage_image_extended_formats_r16ui_translates` test | `atrium-spv-frontend/src/lib.rs`, `atrium-spv-frontend/tests/wave20b_texel_buffers.rs` |
| RDNA4 Compiler | Tracked `exports` (`EXPCNT`) WAR hazards in `emit.rs` + `export_wait_before_vgpr_overwrite_only` test; added `RtSbtConfig::pipeline_ray_flags` and isolated `traversal_ray_flags` from `Builtin::IncomingRayFlags` in `rt.rs` + skip-flags test | `atrium-rdna4-compiler/src/{emit.rs,rt.rs}`, `atrium-rdna4-compiler/tests/images_and_rt.rs` |
| Aqueduct GPU Host | Added `StorageImageExtendedFormats` capability + unit test in `shader_validator.rs`; implemented `PendingMrtRbClear` / `build_fast_clear_mrt_gir` (`FAST_CLEAR_PUSH_SLOT_BYTES=96`) + `fast_clear_mrt_gir_verifies_and_compiles_cleanly` in `direct.rs`; wired `pipeline_ray_flags` & digest in `direct_wave_a.rs` + test | `aqueduct-gpu-host/src/shader_validator.rs`, `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}`, `aqueduct-gpu-host/src/bin/rdna4_vulkan_rt_gate.rs` |
| Vulkan ICD & Benchmark | Per-attachment MRT `color_clears` + `vkCmdExecuteCommands` push reset (`wave32_mrt_per_attachment_clears_and_execute_commands_push_reset`), `rt_pipeline_key_hash` skip-flags hashing, and `W14_DYNAMIC_RENDERING_MRT` paired workload (`--broaden`) | `atrium-vk-icd/src/{lib.rs,residency.rs}`, `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` |

---

## 3. Post-Final-Edit Host Verification & License Audit

All 4 modified crates passed host tests (**`506` passed, `0` failed**, with `2` loader integration tests ignored and `10` Metal `moltenvk::tests` skipped via `--skip moltenvk::tests` in headless macOS) and permissive license auditing **after the final code edit**:

- **License audit (`python3 scripts/licence-audit.py atrium-spv-frontend atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd`):**
  - **`4 lockfiles, 165 crate versions, 0 failing, 0 not checked`**
- **Host test suites:**
  - `atrium-spv-frontend`: **`64` passed across all lib & integration targets (`16+2+5+2+3+5+6+3+4+1+12+1+2+2`), `0` failed**
  - `atrium-rdna4-compiler`: **`117` passed across all lib & integration targets (`10+6+4+1+1+7+9+5+4+33+6+2+18+6+4+1`), `0` failed**
  - `atrium-vk-icd --lib`: **`91` passed, `0` failed**
  - `aqueduct-gpu-host --lib -- --skip moltenvk::tests`: **`234` passed, `0` failed, `2` ignored (`retained::loader_test::*`), `10` `moltenvk::tests` filtered out**

---

## 4. Paired RADV vs Atrium Benchmark Results (`hostkey-r9700`, `W1..W14 --broaden`)

Paired measurements compare **Linux Mesa 26.3.1 RADV (`radv-run1..3.log`)** against **FreeBSD 16.0-CURRENT VFIO Atrium (`atrium-run1..3.log`)** across 3 warm runs (`run 1..3`) stored in `hostkey-r9700:/root/evidence/wave32-final/`. All 14 workloads printed `PASS` across cold (`atrium-cold.log`) and all 3 warm runs:

| Workload | Mesa 26.3.1 RADV (`gpu_med_us` / wall / perf) | Atrium (`gpu_med_us` / wall / perf) | Atrium vs RADV (`gpu_med_us`) |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `92.74 us` (`137.5 us` wall, `3.63x`) | `55.58 us` (`106.9 us` wall, `3.34x`) | **`1.67x` faster** |
| `W2_COMPUTE` | `8.92 us` (`44.9 us` wall, `3,761.71` GFLOP/s) | `4.68 us` (`44.3 us` wall, `7,169.75` GFLOP/s) | **`1.91x` faster** |
| `W5_SUSTAINED_COMPUTE` | `84.78 us` (`186.9 us` wall, `6,332.52` GFLOP/s) | `65.52 us` (`118.7 us` wall, `8,194.00` GFLOP/s) | **`1.29x` faster** |
| `W3_GRAPHICS` | `186.32 us` (`259.1 us` wall) | `166.08 us` (`217.7 us` wall) | **`1.12x` faster** |
| `W4_RT_RAY_QUERY` | `4.16 us` (`38.7 us` wall, `3,938.46` Mrays/s) | `1.72 us` (`46.9 us` wall, `9,525.58` Mrays/s) | **`2.42x` faster** |
| `W6_VRAM_BW` | `333.08 us` (`542.9 us` wall, `604.44` GB/s) | `328.04 us` (`416.5 us` wall, `613.73` GB/s) | **`1.02x` faster** |
| `W7_MULTI_DRAW_1080P` | `86.24 us` (`182.3 us` wall, `11,595.5` FPS) | `62.72 us` (`153.3 us` wall, `15,943.9` FPS) | **`1.38x` faster** |
| `W8_RT_HEAVY` | `21.72 us` (`58.6 us` wall, `12,069.24` Mrays/s) | `13.40 us` (`54.1 us` wall, `19,562.99` Mrays/s) | **`1.62x` faster** |
| `W9_RT_PIPELINE` | `24.08 us` (`61.1 us` wall, `10,886.38` Mrays/s) | `13.12 us` (`57.8 us` wall, `19,980.49` Mrays/s) | **`1.84x` faster** |
| `W10_RT_MULTIBOUNCE` | `38.64 us` (`97.6 us` wall, `11,614.08` Mrays/s) | `16.18 us` (`59.1 us` wall, `27,735.97` Mrays/s) | **`2.39x` faster** |
| `W11_RT_MULTI_HITGROUP` | `36.12 us` (`74.5 us` wall, `10,406.09` Mrays/s) | `16.36 us` (`59.2 us` wall, `22,974.82` Mrays/s) | **`2.21x` faster** |
| `W12_INDIRECT_DRAW_1080P` | `63.20 us` (`126.8 us` wall, `15,822.8` FPS) | `62.70 us` (`118.0 us` wall, `15,949.0` FPS) | **`1.01x` faster** |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.42 us` (`74.9 us` wall, `7,843.93` Mrays/s) | `16.10 us` (`58.2 us` wall, `16,282.24` Mrays/s) | **`2.08x` faster** |
| **`W14_DYNAMIC_RENDERING_MRT`** | **`77.26 us` (`126.7 us` wall)** | **`116.38 us` (`266.0 us` wall)** | **`0.66x` (`30.8x` speedup vs pre-opt `3,587.79 us`)** |

Per-run `W14_DYNAMIC_RENDERING_MRT` warm GPU medians were `[77.32, 56.28, 77.26]` on RADV vs `[116.38, 116.36, 116.52]` on Atrium (cold run `0`: `114.84 us`). Remaining `~39 us` gap on W14 is primarily per-draw dynamic-rendering / push overhead across `192` MRT draws rather than clear cost.

---

## 5. Vulkan CTS Coverage (`wave32-final`, `0` Failures)

- **Wave 31 Failure Recheck (`wave31-recheck.txt`, `6` cases):**
  - **`Passed: 6/6 (100.0%)`**, **`Failed: 0/6 (0.0%)`**, `Not supported: 0/6`:
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff.suballocation.attachment.{3.246, 3.264, 3.373, 4.541}` (`4/4` Pass)
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff.random.{seed0, seed0_multiview}` (`2/2` Pass)
- **`wave32-cts.txt` (`360` unique unseen cases, `0` duplicates, `0` overlap against `2,109` unique prior cases):**
  - **Total:** **`Passed: 195/360 (54.2%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 165/360 (45.8%)`**, `Warnings: 0/360`, `Waived: 0/360`.
  - **Per-family breakdown (`TOTAL_EXECUTED = 360`):**
    - `dEQP-VK.ray_tracing_pipeline.builtin.incomingrayflagsext.aabs.*`: **`50/50` Pass (`0` Fail)**
    - `dEQP-VK.ray_tracing_pipeline.builtin.incomingrayflagsext.triangles.*`: **`50/50` Pass (`0` Fail)**
    - `dEQP-VK.synchronization2.op.single_queue.*`: **`58` Pass / `62` NotSupported / `0` Fail** (`120` cases, including all `19` `image_128x128_r16_uint*` cases)
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff.random.*`: **`24` Pass / `72` NotSupported / `0` Fail** (`96` cases)
    - `dEQP-VK.dynamic_rendering.primary_cmd_buff.suballocation.*`: **`13` Pass / `31` NotSupported / `0` Fail** (`44` cases across `.attachment.{2,3,4}.*`)
- **Cumulative tracked CTS (Waves 10–32):** **`2,008` Pass / `0` Fail / `487` NotSupported** across **`2,469`** strictly deduplicated unique test names (`2,495` total wave case-runs).

---

## 6. Bare-Metal Gates, Soak & Hardware Health (`/root/evidence/wave32-final/`)

- **Regression gates (VFIO FreeBSD guest):**
  - `rdna4-direct-gate` (`W1..W6`): **`6/6 ALL PASS`**
  - `rdna4-vulkan-rt-gate` (`G1..G6`): **`6/6 ALL PASS`**
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**
- **Multi-VMID stress soak:** `4`-client concurrent `x20` rounds -> **`4/4 SOAK_PASS (completed=100%)`**.
- **Kernel, teardown & GPU health:** **`VM_FAULTS=0`**, **`IDLE_CHECK PASS`** (`holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).
