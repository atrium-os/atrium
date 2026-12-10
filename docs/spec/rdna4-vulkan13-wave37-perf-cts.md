# RDNA4 Vulkan 1.3 Wave 37: General `V_FMA_MIX` FP16 Export Fusion + VGPR Reclamation (`1.012x` RADV), 3 CTS Fixes (+`True16` VOP3 & `bvec*` Masks), & `+360` Cases (`0` Failures, `4,269` Cumulative)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 37 refines fragment shader codegen and GFX12 hardware state tuning on `W14_DYNAMIC_RENDERING_MRT` (`78.00 us -> 77.92 us`, **`1.012x`**, `+0.96 us` vs Mesa 26.3.1 RADV `76.96 us`) while maintaining **`14/15` RADV wins** (`W1..W13` and `W15` all `< 1.0x`, `0` regressions), identifies color-target DCC as the Wave 38 lever for the final `< 1 us` gap, and resolves every remaining conformance gap on **`wave37-cts.txt` (`+360` strictly unseen zero-overlap cases -> `76` Pass / `0` Fail / `284` NotSupported, `4,269` cumulative unique CTS cases)**:

1. **`W14_DYNAMIC_RENDERING_MRT` Codegen & Controlled A/B Sweeps (`78.00 us -> 77.92 us`, `1.012x` vs RADV, `14/15` Wins):**
   - **General `MI::FmaMixF16` FP16 Export Fusion & Dead-Input VGPR Reclamation (`atrium-rdna4-compiler/src/{mir.rs, emit.rs, lib.rs, isel.rs}`):** Generalizes direct FP16 export fusion (`V_FMA_MIXLO_F16` / `V_FMA_MIXHI_F16`) to single-use `Op::Fma`, `Op::Bin(FMul)`, `Op::Bin(FAdd)`, and `FAdd(FMul(...), ...)`, and reclaims dead `O::PV(_)` fragment-input VGPRs while reporting `hw_input_vgprs`. Tightens `ps4_mixed.vgprs <= 8` (`<= 2` Wave64 granules) in `aqueduct-gpu-host/src/tier3_rdna4/direct.rs`.
   - **GFX12 Binner & Shader Control Knobs (`atrium-rdna4-cmd/src/graphics.rs`, `aqueduct-gpu-host/src/tier3_rdna4/direct.rs`):** Added `binner_states`, `binner_cntl_2`, `fpovs_per_batch` (default `63`, `ATRIUM_RDNA4_FPOVS`), `ps_shader_control` (`ATRIUM_RDNA4_PS_SHADER_CTRL`), and `early_z_force` (`ATRIUM_RDNA4_EARLY_Z_FORCE`).
   - **Controlled Multi-Arm A/B Proof (`wave37-ab`, `wave37-ab2`):** Tested `PA_SC_BINNER_CNTL_0` `PERSISTENT_STATES_PER_BIN = 31` (`arm0_base` `77.92 us` vs `79.74..81.78 us` when forcing `PERSISTENT=31` / `BIN_EXTEND`), `FPOVS = 16 / 32`, `EARLY_Z_FORCE = 1`, `PS_SHADER_CTRL = 0 / 0x11`, and `BINNING = 0`. Default hardware settings (`77.92 us`) tied or beat all alternatives; with `W14`'s Wave64 PS already at `<= 8` VGPRs, the remaining `+0.96 us` gap vs RADV is attributed to uncompressed color targets (**Wave 38 lever: color-target DCC**).

2. **Vulkan 1.3 Conformance Fixes & GFX12 Compiler Bug Fixes (`Failed: 0/360` on `wave37-cts.txt`):**
   1. **`dEQP-VK.subgroups.ballot_broadcast.compute.subgroupbroadcast_f16vec2` (3 interacting bugs resolved):**
      - **`V_READLANE_B32` Non-Inline Lanes (`isel.rs`):** Masked constant `SubgroupOp::Broadcast` lane `O::Imm(k)` to `k & wave_mask` and routed non-inline SGPR/immediate lane selectors safely through `emit_v_readlane`.
      - **`Ty::V(Scalar::Bool, N)` (`bvec*`) & `Builtin::FrontFacing` `Class::S` Lowering (`isel.rs`, `emit.rs`):** Kept all `bvec*` values (`Op::Construct`, `Op::Select`, `Op::Load`/`Store(Space::Private)`, `def_slot`, `parallel_copy`, `copy_into`, loop result aliasing) and `Builtin::FrontFacing` in Wave32 `Class::S` SGPR masks rather than VGPRs, preventing illegal `V_CNDMASK_B32` `SRC2 = v*` encodings (`OPR_SREG` required). Added `debug_assert!` legality guards in `emit.rs` for `V_CNDMASK_B32` and `V_READLANE_B32`/`V_WRITELANE_B32`.
      - **GFX12 True16 `ENC_VOP1` Half-Select Aliasing (`emit.rs`):** On GFX12 True16, 32-bit `ENC_VOP1`/`ENC_VOP2` encodings with 16-bit operands (`size == 16`) use bit 7 (`0x80`) of the VGPR field as the `.h`/`.l` half selector, aliasing `v128..v255` onto `v0.h..v127.h`. `subgroupbroadcast_float16_t` (`~75` VGPRs) stayed below `v128`, whereas `subgroupbroadcast_f16vec2` (`~142` VGPRs) placed `ops[]`/`data[]` in `v134..v141`, causing compacted `V_CVT_F32_F16` (`ENC_VOP1`) to read `v6.h..v13.h`. Updated `compact()` in `emit.rs` to keep instructions with any 16-bit operand in 64-bit `ENC_VOP3` (full 8-bit `v0..v255`, `OPSEL=0`), while preserving 1-dword `ENC_VOP2` compaction for `V_CVT_PK_RTZ_F16_F32`.
   2. **`dEQP-VK.ray_tracing_pipeline.acceleration_structures.device_compability_khr.gpu_built.bottom` (`atrium-vk-icd/src/lib.rs`):** Wired `vkGetDeviceAccelerationStructureCompatibilityKHR` so bottom-level/top-level AS compatibility queries report `VK_ACCELERATION_STRUCTURE_COMPATIBILITY_COMPATIBLE_KHR` cleanly.
   3. **`dEQP-VK.ray_query.acceleration_structures.format.*.r16g16b16a16_{sfloat,snorm}.nopadding.index_uint32` (`atrium-vk-icd/src/lib.rs`, `aqueduct-gpu-host/src/{tier2_backend.rs, tier3_rdna4/direct_wave_a.rs}`):** Advertised `VK_FORMAT_FEATURE_ACCELERATION_STRUCTURE_VERTEX_BUFFER_BIT_KHR` for `R32G32_SFLOAT`, `R32G32B32_SFLOAT`, `R32G32B32A32_SFLOAT`, `R16G16_SFLOAT`, `R16G16B16A16_SFLOAT`, `R16G16_SNORM`, and `R16G16B16A16_SNORM` when RT/RQ is enabled, exposed `pub(crate) fn half_to_f32`, and added `BlasVertexFormat` (`VkFormat` `103, 106, 109, 83, 97, 78, 92`) across all indexed and non-indexed BLAS extraction paths.

3. **`scripts/r9700/vfio-run.sh` Hostkey Stability Fix:**
   - Removed nonexistent `/sys/module/vfio_pci_core/parameters/disable_idle_d3` sysfs write, added `echo on > /sys/bus/pci/devices/$bdf/power/control` around bind/unbind, and added `KEEP_VFIO=1` option to keep `0000:03:00.{0,1}` bound to `vfio-pci` across runs and avoid Ubuntu Linux `7.0.0-44-generic`'s `vfio_pci_core_sriov_configure` NULL-dereference oops during `vfio-pci/unbind`.

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| RDNA4 Compiler | General `MI::FmaMixF16` FP16 export fusion, dead `O::PV(_)` VGPR reclamation, `V_READLANE_B32` lane masking, `bvec*` & `FrontFacing` `Class::S` lowering, True16 `ENC_VOP3` guard for 16-bit operands (`v0..v255`), `V_CNDMASK_B32`/`V_READLANE_B32` `debug_assert!` guards, regression tests | `atrium-rdna4-compiler/src/{lib.rs,mir.rs,isel.rs,emit.rs}`, `atrium-rdna4-compiler/tests/{graphics_ext.rs,wave20a_subgroups_vmm.rs}` |
| RDNA4 Cmd | `binner_states`, `binner_cntl_2`, `fpovs_per_batch` (default `63`), `ps_shader_control`, `early_z_force` + unit tests | `atrium-rdna4-cmd/src/graphics.rs` |
| Aqueduct GPU Host | `ATRIUM_RDNA4_{BIN_STATES,BIN_CNTL2,FPOVS,PS_SHADER_CTRL,EARLY_Z_FORCE}`, `ps4_mixed.vgprs <= 8`, ISA cache bumps (`graphics-fs-v11`, `graphics-vs-v7`, `compute-v10`), `pub(crate) fn half_to_f32`, `BlasVertexFormat` (7 formats incl. `78`/`92`/`97`) + `wave37_blas_extract_supports_f16_snorm_and_vec2_vertex_formats` | `aqueduct-gpu-host/src/tier2_backend.rs`, `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}` |
| Vulkan ICD | `vkGetDeviceAccelerationStructureCompatibilityKHR`, `ACCELERATION_STRUCTURE_VERTEX_BUFFER_KHR` format advertising + tests | `atrium-vk-icd/src/lib.rs` |
| VFIO Runner | `power/control=on` PM guard and `KEEP_VFIO=1` teardown mode for Linux `7.0.0-44-generic` | `scripts/r9700/vfio-run.sh` |
| Docs | Wave 37 spec & `HANDOFF.md` Row 38 closeout | `docs/spec/rdna4-vulkan13-wave37-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification & License Audit

All modified crates passed host tests and permissive license verification after final edits:

- **License audit (`python3 scripts/licence-audit.py atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host atrium-vk-icd`):**
  - **`4 lockfiles, 165 crate versions, 0 failing, 0 not checked`**
- **Host test suites (after final edits):**
  - `atrium-rdna4-compiler` (`cargo test`): **`129 passed, 0 failed`** (`11+6+4+1+1+8+14+5+4+36+6+2+18+6+6+1`)
  - `atrium-rdna4-cmd` (`cargo test`): **`64 passed, 0 failed`** (`56` lib + `8` `dispatch`)
  - `aqueduct-gpu-host` (`cargo test --lib -- --skip moltenvk::tests::`): **`237 passed, 0 failed`**, `2` ignored, `10` filtered (`moltenvk::tests`)
  - `atrium-vk-icd` (`cargo test --lib`): **`93 passed, 0 failed`**
- **Cross-build verification (`x86_64-unknown-freebsd`):**
  - `aqueduct-gpu-host` built cleanly (`aa8a306d4beb22f2720d00b605b29c564426a645410737b485db557082b7c02b`)
  - `libatrium_vk_icd.so` built cleanly (`9a41a84e256ddf666eb6f630d7d1cb60601c83b25419d080e8c0a0303d2c4792`; `scripts/vaahana-amd64-dev/vulkan/check-icd-elf.sh` PASS)

---

## 4. Controlled `W14` A/B Tuning Results (`hostkey-r9700:/root/evidence/wave37-ab`, `wave37-ab2`)

Measured across 3 warm runs per arm on bare-metal R9700 VFIO (`--broaden-only --skip-rt` unless noted):

### Round 1 (`/root/evidence/wave37-ab`)
| Arm | `W14_DYNAMIC_RENDERING_MRT` med `[r1, r2, r3]` | `W7` med | `W12` med | `W15` med |
|---|---|---|---|---|
| **`arm0_base` (defaults)** | **`77.92 us`** `[77.88, 77.92, 77.92]` | `61.84 us` | `61.92 us` | `12.72 us` |
| `arm1_p31_b33` (`PERSISTENT=31`, `BIN=33`) | `79.74 us` `[79.74, 79.18, 79.74]` | `61.88 us` | `61.94 us` | `12.72 us` |
| `arm2_p31_b22` (`PERSISTENT=31`, `BIN=22`) | `81.78 us` `[81.82, 81.18, 81.78]` | `62.08 us` | `62.02 us` | `12.72 us` |

### Round 2 (`/root/evidence/wave37-ab2`)
| Arm | `W14_DYNAMIC_RENDERING_MRT` med `[r1, r2, r3]` | Notes |
|---|---|---|
| `arm1_fpovs16` (`ATRIUM_RDNA4_FPOVS=16`) | `77.92 us` `[77.92, 77.86, 77.96]` | Tied default (`63`) |
| `arm2_fpovs32` (`ATRIUM_RDNA4_FPOVS=32`) | `77.98 us` `[77.98, 77.92, 78.00]` | Slightly slower (`+0.06 us`) |
| `arm3_earlyz` (`ATRIUM_RDNA4_EARLY_Z_FORCE=1`) | `77.88 us` `[77.88, 77.90, 77.80]` | Within noise (`-0.04 us`) |
| `arm4_psctrl0` (`ATRIUM_RDNA4_PS_SHADER_CTRL=0`) | `77.88 us` `[77.88, 77.88, 78.02]` | Within noise (`-0.04 us`) |
| `arm5_psctrl11` (`ATRIUM_RDNA4_PS_SHADER_CTRL=0x11`) | `78.00 us` `[78.00, 78.00, 78.04]` | Slightly slower (`+0.08 us`) |
| `arm6_nobin` (`ATRIUM_RDNA4_BINNING=0`) | `78.10 us` `[78.10, 78.20, 78.00]` | Binning helps (`-0.18 us`) |

All default HW binner/FPOVS/early-Z/`PS_SHADER_CTRL` settings were retained.

---

## 5. Final Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave37-final-v2/`)

Atrium results from `hostkey-r9700:/root/evidence/wave37-final-v2/` (`bench-wave37-final-r{0..3}.log`, FreeBSD 16.0-CURRENT VFIO) compared against the paired Linux Mesa 26.3.1 RADV baseline (`wave36-final/radv-run1..3.log`). All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `14/15`, `0` regressions**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`57.36 us`** `[57.36, 65.74, 47.04]` (cold `54.10 us`) | **`0.594x`** (`1.68x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.68 us`** `[4.68, 4.68, 4.68]` (cold `4.72 us`, `7,169.75` GFLOP/s) | **`0.518x`** (`1.93x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`52.12 us`** `[52.12, 65.40, 52.12]` (cold `52.16 us`, `10,300.67` GFLOP/s) | **`0.629x`** (`1.59x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`164.32 us`** `[163.80, 164.32, 164.44]` (cold `166.92 us`) | **`0.898x`** (`1.11x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.72 us`** `[1.68, 1.72, 1.76]` (cold `1.76 us`, `9,525.58` Mrays/s) | **`0.410x`** (`2.44x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.52 us`** `[328.14, 328.52, 328.58]` (cold `327.24 us`, `612.83` GB/s) | **`0.981x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`62.00 us`** `[62.06, 62.00, 61.94]` (cold `61.92 us`, `16,129.0` FPS) | **`0.721x`** (`1.39x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.40 us`** `[13.40, 13.40, 13.44]` (cold `13.50 us`, `19,562.99` Mrays/s) | **`0.620x`** (`1.61x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.08 us`** `[13.08, 13.08, 13.06]` (cold `13.12 us`, `20,041.59` Mrays/s) | **`0.545x`** (`1.83x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.12 us`** `[16.24, 16.12, 16.08]` (cold `16.12 us`, `27,839.21` Mrays/s) | **`0.418x`** (`2.39x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.32 us`** `[16.34, 16.32, 16.32]` (cold `16.36 us`, `23,031.13` Mrays/s) | **`0.454x`** (`2.20x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.96 us`** `[61.96, 62.02, 61.92]` (cold `61.82 us`, `16,139.4` FPS) | **`0.986x`** (`1.01x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.12 us`** `[16.20, 16.12, 16.08]` (cold `16.18 us`, `16,262.03` Mrays/s) | **`0.480x`** (`2.08x` faster) |
| `W14_DYNAMIC_RENDERING_MRT` | **`76.96 us`** `[77.04, 76.96, 76.88]` | `77.92 us` `[77.92, 77.84, 77.92]` (cold `77.96 us`) | **`1.012x`** (`+0.96 us`) |
| **`W15_COMPUTE_TO_GFX_SYNC2`** | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.76 us`** `[12.68, 12.78, 12.76]` (cold `12.76 us`) | **`0.901x`** (`1.11x` faster) |

---

## 6. Vulkan CTS Coverage (`wave37-final-v2`, `0` Failures)

- **`wave37-cts.txt` (`360` strictly unseen zero-overlap unique cases against `3,909` prior unique cases):**
  - **Total:** **`Passed: 76/360 (21.1%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 284/360 (78.9%)`**, `Warnings: 0/360 (0.0%)`, `Waived: 0/360 (0.0%)`.
  - **Per-suite breakdown (`cts-wave37-final.log`):**
    - `dEQP-VK.compute`: `2` Pass, `0` Fail, `38` NotSupported (`40` cases)
    - `dEQP-VK.draw`: `2` Pass, `0` Fail, `38` NotSupported (`40` cases)
    - `dEQP-VK.dynamic_rendering`: `3` Pass, `0` Fail, `57` NotSupported (`60` cases)
    - `dEQP-VK.ray_query`: `23` Pass, `0` Fail, `27` NotSupported (`50` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `26` Pass, `0` Fail, `24` NotSupported (`50` cases)
    - `dEQP-VK.renderpass2`: `7` Pass, `0` Fail, `33` NotSupported (`40` cases)
    - `dEQP-VK.subgroups`: `8` Pass, `0` Fail, `32` NotSupported (`40` cases)
    - `dEQP-VK.synchronization`: `5` Pass, `0` Fail, `35` NotSupported (`40` cases)
  - **Cumulative unique CTS coverage (Waves 10–37):** **`2,630` Pass / `0` Fail / `1,665` NotSupported** across **`4,269` unique CTS cases** (`4,295` case-runs).
- **Health & Teardown (`wave37-final-v2`):**
  - `VM_FAULTS=0`, `IDLE_OK=1` (`holds=0 cgcg_disabled=0 wmask=1 gfx=0 pwr=12 busy=0 bos=0 vms=0`), `FINAL_RC=0`.
  - Clean `KEEP_VFIO=1` shutdown in `1m29s` (`0` kernel oopses).
