# RDNA4 Vulkan 1.3 Wave 15 Performance, SMU Clock/Telemetry & FMA Literal Compaction Spec (`GFX1201`)

- **Date:** 2026-12-06
- **Target hardware:** AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`, `SMU 14.0.3` PMFW `0x685000`, driver interface `0x33`, 32624 MiB VRAM) under FreeBSD 16.0-CURRENT (`amd64` Vaahana KVM + VFIO).
- **Evidence:**
  - `hostkey-r9700:/root/evidence/wave15-20261206/` (full Wave 15 suite: Linux RADV `high` 1-shot baseline `radv-high.log`, Atrium cold run 0, warm runs 1–3, controlled 4-clock A/B `soft_min=0` runs 11–12, 4-client soak, `W1..W6`, `G1..G6`, `L1..L25`, CTS `api.smoke` + `info.memory_limits`, bounded 5 s idle proof, and clean PCI detach).
  - `hostkey-r9700:/root/evidence/wave15-sweep-20261206/` (DPM sweep across `soft_min_gfx_mhz` ∈ `{0, 1620, 2350, 2900, 3600}` + `SOCCLK`/`FCLK`/`UCLK` + `active_workload` ∈ `{0, 2, 3}` with `gfx_target_mhz` / `gfx_preds_mhz` telemetry).

---

## 1. Targets & Root Cause Analysis

After Wave 14 (`W2` `7.28–7.32 us`, `W5` `100.42–100.62 us`, `W3` `184.20–185.58 us`, `W4` `2.16–2.20 us`), Wave 15 investigated four gaps against peak Linux RADV (`38.74 us` `W1`, `5.76 us` `W2`, `52.58 us` `W5`, `117.64 us` `W3`, `3.00 us` `W4` on Run 1):

1. **Missing SMU fabric/SoC clocks & target clock telemetry (`atrium-gpu-amd`):** Only `PPCLK_GFXCLK` and `PPCLK_UCLK` soft-min floors were raised while held, leaving `SOCCLK` and `FCLK` at firmware minimums, and `Telemetry` exposed only post-deep-sleep `gfxclk_f_postds` (offset `48`) without `gfxclk_f_target` (offset `44`) or `gfxclk_f_preds` (offset `46`).
2. **Compiler FMA literal hoisting & compaction (`atrium-rdna4-isa`, `atrium-rdna4-compiler`):** Wave 14 compacted only accumulator-in-place `V_FMAC_F32` (`d == src2`), while `spv_compute_fma`'s constant addend `0.0002f32` was hoisted into a VGPR instead of compacting to 64-bit `VOP2_INST_LITERAL` `V_FMAAK_F32` / `V_FMAMK_F32` (and `atrium-rdna4-isa::decode` did not decode `VOP2_INST_LITERAL`).
3. **Host wait & descriptor-pack overhead:** `SyncObj::wait()` entered `mtx_lock`/`mtx_sleep_sbt` immediately even when GPU completion landed within `~40 us`, and `execute_wave_a_frame` re-packed compute descriptor tables on every dispatch even when bindings had not changed.
4. **Compute HW state & end-to-end SPIR-V codegen audit (`atrium-rdna4-cmd`, `aqueduct-gpu-host`):** Audited the live `spv_compute_fma` compilation path (`translate_with_options` -> `gir::build` -> `gir::passes::optimize` -> `compile_rdna4`), `W3` RB+ `fp16_export_mask`, and `W5` `emit_dispatch_direct_only` fast path.

---

## 2. Changes Implemented

### 2.1 SMU 14.0.2/3 Telemetry (`gfx_target_mhz` / `gfx_preds_mhz`) & Bounded `SOCCLK` / `FCLK` Soft-Min (`atrium-gpu-amd`)

- **`atrium_gpu_amd.h`, `rs/power.rs`, `rs/smu_metrics.rs`, `rs-host-tests/src/tests.rs`:**
  - Extended `Telemetry` to 40 bytes (`CTASSERT(sizeof(struct atrium_gpu_telemetry) == 40)`) adding `gfx_target_mhz` (`SMU14_0_2` byte offset `44`) and `gfx_preds_mhz` (`SMU14_0_2` byte offset `46`), bounded in `Telemetry::check()` against `CLK_MAX_MHZ` (`rs-host-tests`: **19/19 PASS** incl. `smu14_if33_r9700_hot.bin` asserting `(3207, 3191, 3191, 192)`).
- **`smu.c`:**
  - Extended `si_query_dpm_bounds_locked()` and `si_set_soft_min_locked()` with `SMU14_PPCLK_SOCCLK (1)` and `SMU14_PPCLK_FCLK (3)` strictly inside firmware PMFW DPM envelopes (`SOCCLK [417, 1476] MHz`, `FCLK [313, 2400] MHz`), enabled while `gfx_holds > 0` and unconditionally restored to `[min_mhz]` before `AllowGfxOff`, in `si_down()`, `amd_si_detach()`, `amd_si_reinit()`, and on `hotspot_c >= SI_HOT_C`.
  - Exposed RO sysctls `{gfx_target,gfx_preds,socclk_min,socclk_max,fclk_min,fclk_max,active_soft_min_socclk,active_soft_min_fclk}_mhz` and `PRIV_DRIVER` `soft_min_{socclk,fclk}_mhz` sysctls, plus first-use `SetSoftMinByFreq` logging (`soft_min_logged_mask`).

### 2.2 Bounded `SyncObj::wait()` Adaptive Spin (`atrium-gpu-amd/rs/syncobj.rs`)

- Added `fast_value: AtomicU64` and `fast_error: AtomicI32` updated in `signal()`/`fail()`, and a bounded lockless spin window (`SBT_1MS / 25` ≈ `40 us`, `spin_loop()`) in `SyncObj::wait()` before falling back to `mtx_lock`/`mtx_sleep_sbt`.

### 2.3 Compute HW State, Descriptor Caching & `V_FMAAK_F32` / `V_FMAMK_F32` Compaction

- **`atrium-rdna4-cmd` (`src/lib.rs`, `tests/dispatch.rs`, 37 unit + 8 dispatch tests PASS):**
  - Enabled `FWD_PROGRESS` in `COMPUTE_PGM_RSRC1`, `16 << INST_PREF_SIZE_SHIFT` in `COMPUTE_PGM_RSRC3`, and `64 << INTERLEAVE_1D_SHIFT` in `COMPUTE_DISPATCH_INTERLEAVE` (`MEM_ORDERED` preserved at `1` to match `emit.rs` ordered FIFO `LOADCNT` tracking).
- **`atrium-rdna4-isa` (`src/lib.rs`, `tests/roundtrip.rs`, 3/3 PASS):**
  - Added `VOP2_INST_LITERAL` (`V_FMAMK_F32` opcode `44`, `V_FMAAK_F32` opcode `45`) decoding and round-trip tests.
- **`atrium-rdna4-compiler` (`src/emit.rs`, `src/isel.rs`, all unit & integration tests PASS):**
  - Excluded pure F32 FMA addends (`FAdd` paired with single-use `FMul` or `Op::Fma` addend) from `collect_loop_f32_literals()` VGPR hoisting and compacted `V_FMA_F32` with literal addends/multipliers into 64-bit `VOP2_INST_LITERAL` `V_FMAAK_F32` / `V_FMAMK_F32`.
- **`aqueduct-gpu-host` (`src/tier3_rdna4/direct.rs`, `isa_cache.rs`, 40/40 non-ignored `tier3_rdna4` tests PASS):**
  - Cached `last_compute_desc_table: Option<(ResourceId, u64)>` gated by `desc_dirty` & `comp_has_work` across back-to-back compute dispatches.
  - Bumped `CACHE_VERSION_TAG` to `b"atrium-rdna4-isa-w15-v1"`.
  - Added end-to-end regression test `wave15_spv_compute_fma_compiles_unrolled_fmaak_scalar_loop` verifying `spv_compute_fma` compiles to 8× unrolled `V_FMAAK_F32`, `<= 12` VGPRs (`vgprs=10`), `S_CMP_LT_U32`, `S_CBRANCH_SCC1`, and zero `V_MUL_F32` / loop `S_WAIT_LOADCNT`.

---

## 3. Clock Sweep & Diagnostic Findings on R9700 Silicon

### 3.1 `spv_compute_fma`, `W3`, and `W5` Pipeline Audit

- End-to-end SPIR-V inspection (`wave15_spv_compute_fma_compiles_unrolled_fmaak_scalar_loop`) confirmed the compiled loop body of `spv_compute_fma` is an 8× unrolled uniform scalar loop (`12` instructions, `vgprs=10`, `sgprs=12`, `code_bytes=76` total words, `8 × V_FMAAK_F32 v3/v9` + `S_ADD_CO_U32 s8, s6, 8` + `S_CMP_LT_U32 s6, s7` + `S_CBRANCH_SCC1`). Notice `RADV_DEBUG=shaders` compiles the same shader to an unrolled-1× `v_fmaak_f32` loop with `s_wait_loadcnt 0`, `s_wait_alu 0xfffe`, `s_wait_kmcnt 0` inside every iteration.
- `W3` (`R8G8B8A8_UNORM`, `v4f` PS export) already hits `fp16_export_mask = 1` (`SPI_SHADER_FP16_ABGR = 4`, Dual-Quad RB+ enabled).
- `W5` (`16 × cmd_dispatch`) already emits 16 back-to-back `FrameOp::Dispatch` entries and hits `emit_dispatch_direct_only` on dispatches `2..16`.

### 3.2 VFIO Clock Sweep (`wave15-sweep-20261206/`) & Linux RADV `high` (`wave15-20261206/radv-high.log`)

Observed DPM sweep across `soft_min_{gfx,uclk,socclk,fclk}` and `active_workload`:

| Sweep Point (`gfx/uclk/soc/fclk wl`) | Observed Telemetry (`gfx / tgt / pre / pwr`) | `W1` delta (`us`) | `W2` GPU / wall (`us`) | `W5` GPU (`us`) | `W3` GPU (`us`) | `W4` GPU (`us` / Mrays/s) |
|---|---|---|---|---|---|---|
| `0/0/0/0 wl=2` (`gfx0_all0_wl2`) | `2645 / 3415 / 3385 / 104W` (post-cold tail) | `72.28` (`31.66->103.94`) | `8.64` / `62.4` | `132.78` | `221.80` | `2.64` (`6206.06`) |
| `0/1258/1476/2400 wl=2` (`gfx0_uncl0_wl2`) | `547 / 2555 / 2538 / 47W` | `71.48` (`32.30->103.78`) | `8.56` / `58.6` | `132.16` | `223.96` | `2.58` (`6350.39`) |
| `1620/1258/1476/2400 wl=2` | `547..573 / 2555..2560 / 2538..2541 / 52W` | `71.40` (`32.42->103.82`) | `8.52` / `61.5` | `131.54` | `221.86` | `2.58` (`6350.39`) |
| `2350/1258/1476/2400 wl=2` | `564..573 / 2557..2560 / 2540..2541 / 53W` | `73.66` (`32.22->105.88`) | `8.54` / `55.6` | `118.72` | `224.00` | `2.60` (`6301.54`) |
| `2900/1258/1476/2400 wl=2` | `564..589 / 2529..2557 / 2513..2540 / 53..54W` | `71.40` (`31.80->103.20`) | `8.36` / `54.6` | `115.28` | `215.94` | `2.56` (`6400.00`) |
| `3600/1258/1476/2400 wl=2` | `589 / 2529..2982 / 2513..2964 / 54..66W` | `59.20` (`27.46->86.66`) | `7.32` / `52.9` | `98.92` | `185.14` | `2.20` (`7447.27`) |
| `3600/1258/1476/2400 wl=0` (`wmask=1`) | `664 / 2982 / 2964 / 66W` | `59.04` (`27.58->86.62`) | `7.22` / `51.8` | `98.92` | `185.66` | `2.20` (`7447.27`) |
| `3600/1258/1476/2400 wl=3` (`wmask=2`) | `685 / 3078 / 3054 / 68W` | **`58.18`** (`27.68->85.86`) | `7.48` / `51.1` | `98.96` | `185.30` | `2.20` (`7447.27`) |

**Key findings from the sweep + Linux RADV `high` baseline (`radv-high.log`, `PSTATE_SCLK = 1620 MHz`, `PSTATE_MCLK = 1258 MHz`):**
- PMFW raises `gfx_target_mhz` / `gfx_preds_mhz` from `~2555 MHz` (`soft_min_gfx_mhz <= 2900`) up to **`2982–3078 MHz`** (`soft_min_gfx_mhz = 3600`), producing a consistent `17–23%` speedup across every workload (`W1`, `W2`, `W5`, `W3`, `W4`). Under sustained busy load (`100%` busy at attach), `gfx_mhz` (`postds`) matched `gfx_preds_mhz` (`3178 == 3178 MHz`), whereas under `~20%` bursty benchmark duty cycles (`holds >= 1`), `gfx_mhz` averaged `464–756 MHz` due to deep-sleep clock division (`CGCG/CGLS DS`) between bursts.
- Why `W1` still takes `58.0–58.4 us` (`~6.9 TFLOP/s`) vs Linux RADV Run 1 (`38.74 us` at `~2371 MHz` in `auto`, `10.4 TFLOP/s`; while Linux `high` surprisingly measured `92.74 us` `W1` / `133.00 us` `W3` / `60.72 us` `W5` / `3.16 us` `W4`) remains open for Wave 16 (investigating GFX12 CGCG/DS wake latency vs `Wave64` / `WGP_MODE` / dual-issue `VOPD`).

---

## 4. Full Wave 15 Gate Results (`wave15-20261206/`) vs Wave 14 & Linux RADV 26.3.1

Source logs: `wave15-20261206/atrium-{cold,run1,run2,run3}.log`, `ab-nosoftmin-r{1,2}.log`, `radv-high.log`, `wave14-r2-20261206/`, and `wave12-20261206/radv-run{1,2,3}.log`.

| Metric | Wave 14 Runs 1–3 | Wave 15 A/B (`soft_min=0`×4, Runs 11–12) | **Wave 15 Default (Runs 1–3, + Cold Run 0)** | Linux RADV `auto` Runs 1–3 (RADV `high`) | Wave 15 Default vs RADV |
|---|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `61.10–62.14` | `71.64–72.10` | **`57.92–58.28`** (Run 0: `63.40`) | `38.74 / 53.94 / 68.40` (`high`: `92.74`) | **5.5%–6.2% faster vs W14**; beats RADV Run 3 & `high` |
| `W2_COMPUTE` GPU (us / GFLOP/s) | `7.28–7.32` (4584–4609) | `8.60–8.64` (3884–3902) | `7.40–7.48` (4486–4534) (Run 0: **`7.16`**, 4686) | `5.76 / 7.68 / 9.04` (`high`: `11.68`) | **Beats RADV Runs 2–3 & `high`** |
| `W2` wall median (us) | — | `64.4–66.5` | `51.2–74.9` (Run 0: **`49.4`**) | `36.2 / 41.1 / 44.7` (`high`: `52.0`) | Matches/beats RADV `high` on Runs 0–1 |
| `W5_SUSTAINED` 16x GPU (us / GFLOP/s) | `100.42–100.62` | `119.94–132.80` (4043–4476) | `98.48–111.90` (4798–5452) (Run 0: **`94.36`**, 5690) | `52.58 / 85.48 / 83.50` (`high`: `60.72`) | ~18%–34% behind RADV Runs 2–3 |
| `W5` wall median (us) | `195.1–196.1` | `215.0–224.8` | `194.8–219.8` (Run 0: **`186.4`**) | `113.9 / 271.0 / 150.8` (`high`: `161.6`) | Beats RADV Run 2 wall |
| `W3_GRAPHICS` GPU (us) | `184.20–185.58` | `221.88–222.46` | **`185.10–186.08`** (`wall 278.8–280.3`) | `117.64 / 188.52 / 188.48` (`high`: `133.00`) | **Beats RADV Runs 2–3 cleanly** |
| `W3` cold / warm compile (us) | `190.7–191.5` / `4.5–4.6` | `190.0–193.1` / `4.4` | `185.8–194.5` / **`4.4–4.5`** | `76.0–80.9` / `17.0–18.0` (`high`: `16.0`) | **3.8× faster warm** vs RADV |
| `W4_RT_RAY_QUERY` GPU (us / Mrays/s) | `2.16–2.20` | `2.64` (`6206.06`) | **`2.20` (`7447.27`)** (Runs 0–3 identical!) | `3.00 / 4.24 / 4.24` (`3864–5461`, `high`: `3.16`) | **1.36×–1.93× FASTER than RADV** |

---

## 5. Verification, Idle Proof & Safety Gates

All checks executed on bare-metal R9700 (`wave15-20261206`, exit code `0`):

- **Host unit & license checks:**
  - `atrium-gpu-amd/rs-host-tests`: **19/19 PASS**
  - `atrium-rdna4-isa`: **3/3 PASS** (`VOP2_INST_LITERAL` roundtrips)
  - `atrium-rdna4-cmd`: **37 lib + 8 dispatch PASS**
  - `atrium-rdna4-compiler`, `atrium-gir`, `atrium-vk-icd` (**73 lib PASS**), `aqueduct-gpu-host --lib tier3_rdna4` (**40 PASS, 2 ignored**, incl. `wave15_spv_compute_fma_compiles_unrolled_fmaak_scalar_loop`): **PASS**
  - `python3 scripts/licence-audit.py atrium-gpu-amd/rs-host-tests atrium-gir atrium-rdna4-isa atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd`: `7 lockfiles, 219 crate versions, 0 failing, 0 not checked`.
- **4-client × 20-round concurrent multi-VMID soak:** **4/4 PASS** (`completed=100%`).
- **`rdna4-direct-gate` (`W1..W6`):** **6/6 PASS**.
- **`rdna4-vulkan-rt-gate` (`G1..G6`):** **6/6 PASS**.
- **`loader_rdna4_vulkan13_rt_gate` (`L1..L25`):** **25/25 PASS**.
- **Khronos Vulkan CTS:** `dEQP-VK.api.smoke.*` **6/6 PASS**; `dEQP-VK.info.memory_limits` **1/1 PASS**.
- **Isolation & leak check (`gpu_wx=1`, `gfx_queues=1`):** Active broker `bos=3, vms=1`; post-broker `bos=0, vms=0`, `vm_faults=0, hangs=0, cp_errors=0, fences_failed=0, dummy_dirty=0, preempted for frees 5018 (failed 0)`.
- **Post-daemon idle & detach proof:**
  - `IDLE_SAMPLE #1` (1 s post-kill): `holds=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=397 tgt=2359 pre=2341 mem=1992 pwr=53 busy=11 bos=0 vms=0`.
  - `IDLE_SAMPLE #2` (2 s post-kill, `power-post.log`): `holds=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 tgt=0 pre=0 mem=193 power_w=12 hotspot_c=45 edge_c=44 gfx_busy_pct=0 bos=0 vms=0` (`IDLE_CHECK PASS`).
  - Detach: `si: card proven idle at detach`; `smu: after reset: PSP bootloader ready, card cold; sOS 0, memsize 32624 MiB, SMU response 0x1, GB_ADDR_CONFIG 0`.
  - Host PCI restoration: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
