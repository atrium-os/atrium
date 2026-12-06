# RDNA4 Vulkan 1.3 Wave 14 Performance, Scoped Barriers & Active DPM Soft-Min Spec (`GFX1201`)

- **Date:** 2026-12-06
- **Target hardware:** AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`, `SMU 14.0.3` PMFW `0x685000`, driver interface `0x33`, 32624 MiB VRAM) under FreeBSD 16.0-CURRENT (`amd64` Vaahana KVM + VFIO).
- **Evidence:** `hostkey-r9700:/root/evidence/wave14-r2-20261206/` (full Wave 14 Round 2 suite: out-of-the-box active soft-min runs 0–3, controlled A/B `soft_min=0` runs 11–12, 4-client soak, `W1..W6`, `G1..G6`, `L1..L25`, CTS `api.smoke` + `info.memory_limits`, bounded idle convergence proof, and clean PCI detach).

---

## 1. Root Cause Targeted After Wave 13

Wave 13 (`0b163a28d`) cut `W1` delta to `72.4–72.9 us` and landed eager W^X `ExecSlab` + `SetWorkloadMask (0x20)`, yet warm runs still trailed RADV by ~`7.5%` on `W2` and `~18%` on `W3` due to three remaining bottlenecks:

1. **PMFW GFXCLK/UCLK down-clocking between short bursts (`atrium-gpu-amd/smu.c`):** With only `SetWorkloadMask (0x20)` active, `GFXCLK` and `UCLK` dropped back toward `500 MHz` / low DPM states between bursty Vulkan workloads.
2. **Coarse `acquire_all()` L2 flushes & host-side clones/allocations (`aqueduct-gpu-host`, `aqueduct-gpu-client`, `atrium-vk-icd`, `atrium-rdna4-cmd`):**
   - Intra-submit `FrameOp::PipelineBarrier` (and `DispatchBase`/`ResolveImage`) issued full L2 writeback/invalidate (`acquire_all()`) on GPU-local paths instead of L1/vector-cache invalidation (`acquire_l1()`), deferring L2 writeback cleanly to `flush_compute`.
   - `DirectState::last_compute_state` deduplication and `plan_direct_graphics` scanning did redundant work on compute-only frames, `submit_ib` allocated intermediate `Vec<u8>`, and `vkQueueSubmit`/`vkQueueSubmit2` cloned `cb.frame` per submit.
3. **32-bit FMA accumulator bloat (`atrium-rdna4-compiler/src/emit.rs`):** Accumulator forms `V_FMA_F32 d, s0, s1, d` always emitted 64-bit `ENC_VOP3` instead of compact 32-bit `ENC_VOP2` `V_FMAC_F32`. (A prototype `VOPDXY` dual-issue pairing pass hit `atrium_rdna4_isa::decode` gaps in compiler integration suites and was deferred to Wave 15 alongside decoder + simulator support.)

---

## 2. Changes Implemented

### 2.1 SMU 14.0.2/3 Bounded Active DPM Soft-Min Floor (`atrium-gpu-amd`)

Per [gpu-power-management.md](gpu-power-management.md) rules A3.1–A3.10:

- Promoted `GetMinDpmFreq (0x1D)`, `GetMaxDpmFreq (0x1E)`, and bounded `SetSoftMinByFreq (0x19)` into the SMU 14.0.2/3 active run-phase allowlist for `SMU14_PPCLK_GFXCLK (0)` and `SMU14_PPCLK_UCLK (2)`.
- `si_query_dpm_bounds_locked()` queries PMFW min/max DPM limits during `si_up()` before `AllowGfxOff` (observed R9700 bounds: **GFXCLK `[500, 3600] MHz`**, **UCLK `[96, 1258] MHz`**).
- Added pure policy helper `atrium_gpu_amd_power::clamp_soft_min_mhz(want, min_mhz, max_mhz)` in `atrium-gpu-amd/rs/power.rs` (tested in `rs-host-tests`: **19/19 PASS**), ensuring every programmed value stays strictly within `[min_mhz, max_mhz]` and `0` maps to `min_mhz`.
- While `si->gfx_holds > 0`, `si_set_soft_min_locked(si, true)` programs `clamp(cfg_soft_min, min, max)` (defaults: `3600` GFX / `1258` UCLK). On `AllowGfxOff` (`si_gfxoff_cb` or immediate release), `si_down()`, `amd_si_detach()`, `amd_si_reinit()`, or thermal fault (`hotspot_c >= SI_HOT_C`), `si_set_soft_min_locked(si, false)` unconditionally restores `[gfx_min_mhz, uclk_min_mhz]` (`500 / 96 MHz`) before `AllowGfxOff (0x28)`. If PMFW ever returns `0xFD` (`SMU_RESP_BAD_PREREQ`), `soft_min_unsupported` latches without breaking the SMU link.
- Added `dev.atrium_gpu_amd_pci.N.power.{gfx_min_mhz,gfx_max_mhz,uclk_min_mhz,uclk_max_mhz,active_soft_min_gfx_mhz,active_soft_min_uclk_mhz}` (read-only) and `PRIV_DRIVER` `soft_min_{gfx,uclk}_mhz` sysctls.

### 2.2 Scoped L0/L1 Barriers, Zero-Copy Submit Path & Compiler Compaction

- **`atrium-rdna4-cmd`:** Added `Blob::acquire_l1()` (`GLK_INV | GLV_INV | GL1_INV`) and `Blob::wb_l2()` (`GLM_WB | GL2_WB`) in `src/lib.rs` (**37 unit + 8 dispatch tests PASS**).
- **`aqueduct-gpu-host` (`src/tier3_rdna4/direct.rs`, `isa_cache.rs`):**
  - Switched GPU-local `FrameOp::PipelineBarrier`, `DispatchBase`, and `ResolveImage` on compute blobs to `comp_blob.acquire_l1()`, appending `cs_partial_flush(); wb_l2();` once in `flush_compute()`.
  - Fixed `last_compute_state` deduplication across barriers while clearing on non-fast-path compute dispatches.
  - Added `write_cmd_bo_dwords` in `submit_ib` (eliminating `Vec<u8>` copies) and guarded `plan_direct_graphics` behind an O(1) `BeginRenderPass` opcode scan in `submit_frame_checked`.
  - Bumped `CACHE_VERSION_TAG` to `b"atrium-rdna4-isa-w14-v1"`.
- **`aqueduct-gpu-client` & `atrium-vk-icd`:** Added `GpuClient::submit_frame_bytes(fence_id, &[u8], timeline)` (`SubmitFrameRef<'a>` matching postcard layout; **6 unit + 14 wire roundtrip tests PASS**) and switched `vkQueueSubmit` / `vkQueueSubmit2` live submission to borrow `cb.frame.as_bytes()` directly without cloning.
- **`atrium-rdna4-compiler` (`src/emit.rs`):** Compacted `V_FMA_F32 d, s0, s1, d` (`d == src2`, `sdst.is_none()`, `neg == 0`) into 32-bit `ENC_VOP2` `V_FMAC_F32` (**all compiler unit & integration tests PASS**).

---

## 3. Bare-Metal Controlled A/B & Out-of-Box Results vs Wave 13 & Linux RADV 26.3.1

Source logs: `wave14-r2-20261206/atrium-{cold,run1,run2,run3}.log`, `wave14-r2-20261206/ab-nosoftmin-r{1,2}.log`, `wave13-r2-20261206/`, and `wave12-20261206/radv-run{1,2,3}.log`.

| Metric | Wave 13 Runs 1–3 | Wave 14 A/B (`soft_min=0`, Runs 11–12) | **Wave 14 Default (`SetSoftMinByFreq`, Runs 1–3)** | Linux Mesa 26.3.1 RADV Runs 1–3 | Wave 14 Default vs RADV |
|---|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `72.44–72.92` | `72.16–73.30` | **`61.10–62.14`** (`27.36->89.50`, Run 0: `59.40`) | `38.74 / 53.94 / 68.40` | **Faster than RADV Run 3** |
| `W2_COMPUTE` GPU (us / GFLOP/s) | `9.72–9.76` (3438–3452) | `8.72` (3848) | **`7.28–7.32` (4584–4609)** | `5.76 / 7.68 / 9.04` | **Beats RADV Runs 2–3 cleanly** (`-25%` vs W13) |
| `W5_SUSTAINED` 16x GPU (us / GFLOP/s) | `121.88–135.48` (3963–4405) | `120.32–134.62` (3988–4462) | **`100.42–100.62` (5336–5346)** (Run 0: **`95.80`**, 5604) | `52.58 / 85.48 / 83.50` | **+21%–35% vs W13**; within 17%–20% of RADV Runs 2–3 |
| `W5` wall median (us) | `212.1–226.9` | `216.6–224.7` | **`195.1–196.1`** (Run 0: `189.2`) | — | ~`95 us` fixed host+wait overhead |
| `W3_GRAPHICS` GPU (us) | `223.12–224.56` | `221.56–222.28` | **`184.20–185.58`** (`wall 278.6–280.4`) | `117.64 / 188.52 / 188.48` | **Beats RADV Runs 2–3** (`-17.5%` vs W13) |
| `W3` cold / warm compile (us) | `189.3–196.7` / `4.4–4.5` | `191.3–191.7` / `4.5–4.6` | **`190.7–191.5` / `4.5–4.6`** | `76.0–80.9` / `17.0–18.0` | **3.8x faster warm** vs RADV |
| `W4_RT_RAY_QUERY` GPU (us / Mrays/s) | `2.34–2.52` (6502–7002) | `2.56–2.60` (6302–6400) | **`2.16–2.20` (7447–7585)** (Run 0: `2.18`, 7516) | `3.00 / 4.24 / 4.24` (3864–5461) | **1.36x–1.96x FASTER than RADV** |
| `W4` cold / warm compile (us) | `168.1–182.6` / `1.3–2.0` | `169.7–172.4` / `1.3` | **`166.8–172.6` / `1.3–1.5`** | `49.2–51.4` / `0.9–1.1` | Cross-proc IPC + disk cache |

**Controlled A/B separation:** Disabling only `SetSoftMinByFreq` (`soft_min_gfx_mhz=0, soft_min_uclk_mhz=0`, Runs 11–12) on the exact same loaded driver slowed every benchmark back down (`W2` `7.32 -> 8.72 us`, `W5` `100.5 -> 120.3–134.6 us`, `W3` `184.4 -> 221.6 us`, `W4` `2.16 -> 2.58 us`), while `W2` (`8.72` vs Wave 13 `9.74 us`) still retained the non-SMU scoped-barrier/compaction win.

---

## 4. Verification, Idle Proof & Safety Gates

All checks executed on bare-metal R9700 (`wave14-r2-20261206`, exit code `0`):

- **Host unit, cross-compile & license checks:**
  - `atrium-gpu-amd/rs-host-tests`: **19/19 PASS**
  - `atrium-rdna4-cmd`: **37 unit + 8 dispatch PASS**
  - `aqueduct-gpu-client`: **6 unit + 14 wire roundtrip PASS**
  - `atrium-rdna4-compiler`, `aqueduct-gpu-host` (non-MoltenVK), and `atrium-vk-icd` (73 lib tests) + `cargo check --target aarch64-unknown-freebsd`: **PASS**
  - `python3 scripts/licence-audit.py atrium-gpu-amd/rs-host-tests atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu-client aqueduct-gpu-host atrium-vk-icd`: `6 lockfiles, 165 crate versions, 0 failing, 0 not checked`.
- **4-client x 20-round concurrent multi-VMID soak:** **4/4 PASS** (`completed=100%`).
- **`rdna4-direct-gate` (`W1..W6`):** **6/6 PASS**.
- **`rdna4-vulkan-rt-gate` (`G1..G6`):** **6/6 PASS**.
- **`loader_rdna4_vulkan13_rt_gate` (`L1..L25`):** **25/25 PASS**.
- **Khronos Vulkan CTS:** `dEQP-VK.api.smoke.*` **6/6 PASS**; `dEQP-VK.info.memory_limits` **1/1 PASS**.
- **Isolation & leak check (`gpu_wx=1`, `gfx_queues=1`):** Active broker `bos=3, vms=1`; post-broker `bos=0, vms=0`, `vm_faults=0, hangs=0, cp_errors=0, fences_failed=0, dummy_dirty=0, preempted for frees 5018 (failed 0)`.
- **Post-daemon idle & detach proof:**
  - `IDLE_SAMPLE #1` (1 s post-kill): `holds=0 wmask=1 active_smin=500/96 min=500/96 gfx=364 mem=1994 pwr=48 busy=10 bos=0 vms=0` (PMFW moving average still decaying from `1258 MHz` UCLK).
  - `IDLE_SAMPLE #2` (2 s post-kill, `power-post.log`): `holds=0 wmask=1 active_smin=500/96 min=500/96 gfx=0 mem=193 power_w=12 hotspot_c=39 edge_c=38 gfx_busy_pct=0 bos=0 vms=0` (`IDLE_CHECK PASS`).
  - Detach: `si: card proven idle at detach`; `smu: after reset: PSP bootloader ready, card cold; sOS 0, memsize 32624 MiB, SMU response 0x1, GB_ADDR_CONFIG 0`.
  - Host PCI restoration: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
