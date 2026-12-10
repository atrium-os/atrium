# RDNA4 Vulkan 1.3 Wave 38: `15/15` RADV Sweep (`W14` `77.92 -> 67.24 us`, GFX12 Color+Depth DCC, `SPI_SHADER_32_R`, `DB_RENDER_OVERRIDE=0`) & `+360` Unseen CTS (`0` Failures, `4,629` Cumulative)

**Status:** COMPLETE & silicon-verified on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`, FreeBSD 16.0-CURRENT VFIO vs Linux Mesa 26.3.1 RADV).  
**Date:** 2026-12-10  
**Hardware:** AMD Radeon AI PRO R9700 (`03:00.0`, `GFX1201` RDNA 4, `1002:7551`) on `hostkey-r9700`.

---

## 1. Executive Summary

Wave 38 closes the final `+0.96 us` gap on `W14_DYNAMIC_RENDERING_MRT` (`77.92 us -> 67.24 us`, **`0.874x`** vs Mesa 26.3.1 RADV `76.96 us`, **`-9.72 us` / `1.145x` faster**) to achieve a **full `15/15` RADV sweep** across every paired workload (`W1..W15`, `0` regressions) with zero failing pixels, zero GPU VM faults, clean idle power-down (`IDLE_OK=1`), and zero failures across **`+360` strictly unseen zero-overlap CTS cases (`wave38-cts.txt` -> `4,629` cumulative unique cases)**:

1. **GFX12 Hardware Delta Color Compression (`PTE_DCC` + 256 KiB Alignment + Descriptor/CB Controls):**
   - **Kernel Driver (`atrium-gpu-amd`, `atrium-gpu-rs`):** Added `ATRIUM_GPU_BO_DCC = 0x4u` (`ATRIUM_GPU_BIND_FEAT_DCC = 0x10u`, `AMD_VM_DCC = 0x10u`), 256 KiB VRAM allocation & size alignment (`vram.c`, `bo.c`, `rs/bo.rs`), dedicated top-`16 GiB` 256 KiB-aligned GPU-VA arena in `rs/vm.rs` (`DCC_VA_ALIGN = 256 KiB`), `PTE_DCC = 1ULL << 58` in `gmc12.c` / `si_client.c`, and non-lease active-submission SMU DPM clock restoration (`smu.c` — fixing Game Mode Wave 2's regression when standalone Vulkan clients do not hold a `RESP_LEASE`).
   - **Command Encoder (`atrium-rdna4-cmd`):** Added `dcc: bool` to `ColorAttachment` (`CB_COLOR*_FDCC_CONTROL` `MAX_UNCOMPRESSED_BLOCK_SIZE=256B`, `MAX_COMPRESSED_BLOCK_SIZE=256B`, `ENABLE_MAX_COMP_FRAG_OVERRIDE=1`) and `ImageDescParams` (`SQ_IMG_RSRC_WORD6` `COMPRESSION_EN`, `MAX_COMPRESSED_BLOCK_SIZE=256B`, `WRITE_COMPRESS_ENABLE`), rejecting linear DCC targets at validation time.
   - **Userspace Host (`aqueduct-gpu-host`):** Enabled color-target (`ATRIUM_RDNA4_DCC`, default `true`) and pure attachment-only `D32_SFLOAT` / `D16_UNORM` depth-target (`ATRIUM_RDNA4_DEPTH_DCC`, default `true`) `BO_VRAM | BO_DCC` allocations with `EINVAL`/`EOPNOTSUPP` fallback, guarded CPU mmap & raw `CP_DMA` paths (`write/read/fill_target_subresource_rect_bytes`, `ClearColorImage`, render-pass pre-clears) for unmappable `BO_DCC` surfaces.
   - **Positive-Control Proof (`hostkey-r9700:/root/evidence/wave38-ab2`):** With `ATRIUM_RDNA4_DCC_LOG=1` and `ATRIUM_RDNA4_DCC_READ_UNCOMPRESSED=1` (forcing `detile` reads with `COMPRESSION_EN=0` on `BO_DCC` surfaces), `WAVE38_DCC_ALLOC` confirmed `dcc=true`, `va_off=0`, `mod256k=0` (`0` fallbacks), and `W3_GRAPHICS` failed pixel verification (`got=[0, 0, 0, 0]`) while normal `ATRIUM_RDNA4_DCC=1` runs passed pixel-exact — proving GFX12 DCC hardware compression activated in VRAM/L2.

2. **`W14_DYNAMIC_RENDERING_MRT` Root-Cause Fixes (`77.97 us -> 67.24 us`, `-10.73 us`):**
   - **`SPI_SHADER_32_R` & `SPI_SHADER_32_GR` Export Compaction (`atrium-rdna4-cmd/src/graphics.rs`):** Updated `ColorFormat::spi_shader_col_format()` to emit `1` (`SPI_SHADER_32_R`) for `R32*` formats (including `W14` MRT3 `R32_UINT` across the 2.07M-pixel fast clear and all 192 quads) and `2` (`SPI_SHADER_32_GR`) for `Rg32*` instead of 4-channel `SPI_SHADER_32_ABGR (9)`.
   - **`DB_RENDER_OVERRIDE = 0` on Depth Targets (`atrium-rdna4-cmd/src/graphics.rs`):** Replaced `self.depth_render_override.unwrap_or(1 << 12)` (`FORCE_STENCIL_READ = 1` on GFX12) with `self.depth_render_override.unwrap_or(0)`, eliminating spurious stencil reads on depth-only passes.
   - **Attachment-Only `D32_SFLOAT` / `D16_UNORM` Depth `BO_DCC` (`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`):** Measured in `wave38-ab3` as saving `-1.46 us` on `W14` (`68.66 -> 67.20 us`) and `-0.64 us` on `W7` (`61.82 -> 61.18 us`) / `-0.70 us` on `W12` (`61.92 -> 61.22 us`).

3. **Unseen CTS Coverage (`wave38-cts.txt`, `0` Failures):**
   - Executed **`360` strictly unseen zero-overlap CTS cases** (`overlap == 0` against all `21` prior `wave*.txt` caselists / `4,269` prior unique cases) -> **`Passed: 61/360 (16.9%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 299/360 (83.1%)`**, bringing cumulative R9700 coverage to **`4,629` unique CTS cases (`2,691` Pass, `0` Fail, `1,964` NotSupported across `4,655` case-runs)**.

---

## 2. Changes by Layer

| Layer | Key Changes | Files |
|---|---|---|
| Kernel Driver (`atrium-gpu-amd`) | `ATRIUM_GPU_BO_DCC`, `ATRIUM_GPU_BIND_FEAT_DCC`, `AMD_VM_DCC`, 256 KiB VRAM alignment (`vram.c`/`bo.c`/`rs/bo.rs`), top-`16 GiB` 256 KiB-aligned GPU-VA arena (`rs/vm.rs`), `PTE_DCC = 1ULL << 58` (`gmc12.c`/`si_client.c`), `smu.c` non-lease active submission clock boost fix | `atrium-gpu-amd/{atrium_gpu_amd.h,atrium_gpu_amd_abi.h,bo.c,gmc12.c,si_client.c,smu.c,vram.c,gpu/Makefile}`, `atrium-gpu-amd/rs/{bo.rs,vm.rs}` |
| Userspace GPU Wrapper | Added `pub const BO_DCC: u32 = 0x4;` | `atrium-gpu-rs/src/amd.rs` |
| RDNA4 Cmd | Color attachment + image descriptor GFX12 DCC (`CB_COLOR*_FDCC_CONTROL`, `SQ_IMG_RSRC_WORD6`), `SPI_SHADER_32_R` / `SPI_SHADER_32_GR` exports, clean `DB_RENDER_OVERRIDE = 0` depth default, updated & new unit tests | `atrium-rdna4-cmd/src/{descriptors.rs,graphics.rs}` |
| Aqueduct GPU Host | `ATRIUM_RDNA4_DCC`, `ATRIUM_RDNA4_DEPTH_DCC`, `BO_VRAM \| BO_DCC` allocation + fallback + `va_offset = 0`, `CP_DMA` bypass & tiled helper propagation + unit test | `aqueduct-gpu-host/src/tier3_rdna4/{direct.rs,direct_wave_a.rs}` |
| Docs | Wave 38 spec & `HANDOFF.md` Row 38 closeout | `docs/spec/rdna4-vulkan13-wave38-perf-cts.md`, `docs/HANDOFF.md` |

---

## 3. Host Verification, Cross-Build & License Audit

All modified crates passed host tests and permissive license verification after final edits:

- **License audit (`python3 scripts/licence-audit.py atrium-gpu-rs atrium-rdna4-cmd aqueduct-gpu-host`):**
  - **`3 lockfiles, 163 crate versions, 0 failing, 0 not checked`**
- **Host tests & FreeBSD checks (after final edits):**
  - `atrium-gpu-amd/rs-host-tests` (`cargo test`): **`26 passed, 0 failed`**
  - `atrium-gpu-rs` (`cargo check --target x86_64-unknown-freebsd --lib`): exit `0`
  - `atrium-rdna4-cmd` (`cargo test`): **`59` unit + `8` integration (`dispatch`) = `67 passed, 0 failed`**
  - `aqueduct-gpu-host` (`cargo test --lib -- --skip moltenvk::tests::`): **`238 passed, 0 failed`**, `2` ignored, `10` filtered (`moltenvk::tests`)
- **Staged binary & kmod SHA-256s (`hostkey-r9700` `wave38-final`):**
  - `atrium_gpu_amd_pci.ko`: `b87a0f6fee3264aa7bfc8975001102a1a6495600f780b3e47c0a40ad53f88987`
  - `atrium_gpu_amd.ko`: `e256e427dc344f26961d31ac902225afabbdcc8bfb58bd937be2cdab8ed2a3bd`
  - `aqueduct-gpu-host`: `1f5a1f8dc3618daf6b93761f473adbcde4a349dc0180c2d60fb4714db09eb5e6`
  - `libatrium_vk_icd.so`: `9a41a84e256ddf666eb6f630d7d1cb60601c83b25419d080e8c0a0303d2c4792`
  - `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`

---

## 4. Controlled A/B Evidence (`wave38-ab2`, `wave38-ab3`)

### `wave38-ab2` (`hostkey-r9700:/root/evidence/wave38-ab2`, SMU fix + positive-control proof)
- Positive-control (`ATRIUM_RDNA4_DCC=1 ATRIUM_RDNA4_DCC_LOG=1 ATRIUM_RDNA4_DCC_READ_UNCOMPRESSED=1`): `WAVE38_DCC_ALLOC id=4026531863 512x512 dcc=true va=0xc10000000 va_off=0 mod256k=0`, `W3 failed: W3 corner pixel mismatch: got=[0, 0, 0, 0]`.
- `dcc0` vs `dcc1` (`r=0..3` `--broaden`, `15/15 ALL_PASS` in both arms, `mem 2505 MHz`, `IDLE_OK=1`, `VM_FAULTS=0`):
  - `W7`: `62.08 us` (`dcc0`) vs `61.88 us` (`dcc1`); `W14`: `77.93 us` (`dcc0`) vs `77.97 us` (`dcc1`).

### `wave38-ab3` (`hostkey-r9700:/root/evidence/wave38-ab3`, 3-warm-run medians `r=1..3`, `--broaden-only --skip-rt`)
| Arm | `W7` med | `W12` med | `W14` med `[r1, r2, r3]` | `W15` med | Notes |
|---|---|---|---|---|---|
| **`arm0_new` (`DCC=1`, `DEPTH_DCC=1`, default `BIN_CNTL2`)** | **`61.18 us`** | **`61.22 us`** | **`67.20 us`** `[67.32, 67.20, 67.12]` | **`12.72 us`** | Chosen default (`SPI_SHADER_32_R` + `DB_RENDER_OVERRIDE=0` + Color & Depth DCC) |
| `arm1_nodepthdcc` (`DEPTH_DCC=0`) | `61.82 us` | `61.92 us` | `68.66 us` `[68.66, 67.74, 69.00]` | `12.72 us` | Proves depth `BO_DCC` contributes `-1.46 us` on `W14` and `-0.64..-0.70 us` on `W7`/`W12` |
| `arm2_sbb` (`BIN_CNTL2=0x00400000`) | `61.24 us` | `61.26 us` | `67.04 us` `[67.00, 67.08, 67.04]` | `12.72 us` | Small `SBB_ENABLE` delta on `W14` (`-0.16 us`), slightly slower `W7`/`W12`; default retained |
| `arm3_sbb_pp` (`BIN_CNTL2=0x00C00000`) | `61.32 us` | `61.32 us` | `67.20 us` `[67.18, 67.20, 67.24]` | `12.76 us` | Default retained |
| `arm4_sbb_zpp` (`BIN_CNTL2=0x00C01800`) | `61.38 us` | `61.28 us` | `67.24 us` `[67.24, 67.28, 67.20]` | `12.76 us` | Default retained |

---

## 5. Final Paired RADV vs Atrium Benchmark Results (`hostkey-r9700:/root/evidence/wave38-final/`)

Atrium results from `hostkey-r9700:/root/evidence/wave38-final/` (`bench-wave38-final-r{0..3}.log`, FreeBSD 16.0-CURRENT VFIO) compared against the paired Linux Mesa 26.3.1 RADV baseline (`wave36-final/radv-run1..3.log`). All 15 workloads passed on cold (`run_id=0`) and all 3 warm runs (**Atrium wins: `15/15`, `0` regressions**):

| Workload | Mesa 26.3.1 RADV 3-run median `[r1, r2, r3]` | Atrium 3-run median `[r1, r2, r3]` (cold) | Atrium vs RADV |
|---|---|---|---|
| `W1_CALIBRATION` (`1024^2`) | `96.56 us` `[96.56, 92.32, 97.96]` | **`57.24 us`** `[57.26, 49.46, 57.24]` (cold `47.78 us`) | **`0.593x`** (`1.69x` faster) |
| `W2_COMPUTE` | `9.04 us` `[8.92, 9.04, 9.08]` | **`4.72 us`** `[4.72, 4.72, 4.64]` (cold `4.68 us`, `7,108.99` GFLOP/s) | **`0.522x`** (`1.92x` faster) |
| `W5_SUSTAINED_COMPUTE` | `82.92 us` `[82.92, 83.22, 82.88]` | **`65.36 us`** `[65.36, 58.80, 65.52]` (cold `52.04 us`, `9,130.46` GFLOP/s) | **`0.788x`** (`1.27x` faster) |
| `W3_GRAPHICS` | `182.96 us` `[181.24, 183.12, 182.96]` | **`164.24 us`** `[164.34, 164.22, 164.24]` (cold `163.96 us`) | **`0.898x`** (`1.11x` faster) |
| `W4_RT_RAY_QUERY` | `4.20 us` `[4.12, 4.24, 4.20]` | **`1.76 us`** `[1.76, 1.76, 1.72]` (cold `1.76 us`, `9,309.09` Mrays/s) | **`0.419x`** (`2.39x` faster) |
| `W6_VRAM_BW` | `335.02 us` `[332.20, 335.22, 335.02]` | **`328.52 us`** `[328.36, 328.70, 328.52]` (cold `327.22 us`, `612.49` GB/s) | **`0.981x`** (`1.02x` faster) |
| `W7_MULTI_DRAW_1080P` | `85.94 us` `[85.94, 86.08, 85.92]` | **`61.32 us`** `[61.32, 61.34, 61.24]` (cold `61.24 us`, `16,302.6` FPS) | **`0.714x`** (`1.40x` faster) |
| `W8_RT_HEAVY` | `21.60 us` `[21.60, 21.68, 21.60]` | **`13.40 us`** `[13.40, 13.44, 13.40]` (cold `13.52 us`, `19,504.76` Mrays/s) | **`0.620x`** (`1.61x` faster) |
| `W9_RT_PIPELINE` | `24.00 us` `[24.00, 23.96, 24.08]` | **`13.14 us`** `[13.08, 13.16, 13.14]` (cold `13.12 us`, `19,919.76` Mrays/s) | **`0.548x`** (`1.83x` faster) |
| `W10_RT_MULTIBOUNCE` | `38.52 us` `[38.44, 38.56, 38.52]` | **`16.16 us`** `[16.08, 16.16, 16.20]` (cold `16.12 us`, `27,770.30` Mrays/s) | **`0.420x`** (`2.38x` faster) |
| `W11_RT_MULTI_HITGROUP` | `35.98 us` `[35.98, 36.02, 35.92]` | **`16.36 us`** `[16.36, 16.40, 16.32]` (cold `16.36 us`, `22,918.78` Mrays/s) | **`0.455x`** (`2.20x` faster) |
| `W12_INDIRECT_DRAW_1080P` | `62.84 us` `[62.84, 62.92, 62.80]` | **`61.32 us`** `[61.28, 61.36, 61.32]` (cold `61.36 us`, `16,297.3` FPS) | **`0.976x`** (`1.02x` faster) |
| `W13_RT_INSTANCED_TRANSFORMS` | `33.56 us` `[33.60, 33.56, 33.56]` | **`16.12 us`** `[16.08, 16.12, 16.12]` (cold `16.12 us`, `16,262.03` Mrays/s) | **`0.480x`** (`2.08x` faster) |
| **`W14_DYNAMIC_RENDERING_MRT`** | `76.96 us` `[77.04, 76.96, 76.88]` | **`67.24 us`** `[67.28, 67.20, 67.24]` (cold `67.24 us`) | **`0.874x`** (`1.145x` / `-9.72 us` faster) |
| `W15_COMPUTE_TO_GFX_SYNC2` | `14.16 us` `[14.20, 14.16, 14.16]` | **`12.76 us`** `[12.76, 12.76, 12.76]` (cold `12.76 us`) | **`0.901x`** (`1.11x` faster) |

---

## 6. Vulkan CTS Coverage (`wave38-final`, `0` Failures)

- **`wave38-cts.txt` (`360` strictly unseen zero-overlap unique cases against `4,269` prior unique cases across all `21` prior `wave*.txt` files -> `4,629` cumulative unique cases):**
  - **Total:** **`Passed: 61/360 (16.9%)`**, **`Failed: 0/360 (0.0%)`**, **`Not supported: 299/360 (83.1%)`**, `Warnings: 0/360 (0.0%)`, `Waived: 0/360 (0.0%)` (executed count reconciled = `360`).
  - **Per-suite breakdown (`cts-wave38-final.log`):**
    - `dEQP-VK.compute`: `1` Pass, `0` Fail, `39` NotSupported (`40` cases)
    - `dEQP-VK.draw`: `3` Pass, `0` Fail, `37` NotSupported (`40` cases)
    - `dEQP-VK.dynamic_rendering`: `3` Pass, `0` Fail, `57` NotSupported (`60` cases)
    - `dEQP-VK.ray_query`: `17` Pass, `0` Fail, `33` NotSupported (`50` cases)
    - `dEQP-VK.ray_tracing_pipeline`: `23` Pass, `0` Fail, `27` NotSupported (`50` cases)
    - `dEQP-VK.renderpass2`: `6` Pass, `0` Fail, `34` NotSupported (`40` cases)
    - `dEQP-VK.subgroups`: `7` Pass, `0` Fail, `33` NotSupported (`40` cases)
    - `dEQP-VK.synchronization`: `1` Pass, `0` Fail, `39` NotSupported (`40` cases)
- **Safety:** `VM_FAULTS=0`, `IDLE_OK=1` (`holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=12`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`.
