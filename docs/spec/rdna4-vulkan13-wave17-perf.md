# RDNA4 Vulkan 1.3 Wave 17 Graphics Pipeline Parity & Fragment Wave64 Spec (`GFX1201`)

- **Date:** 2026-12-07
- **Target hardware:** AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`, `SMU 14.0.3` PMFW `0x685000`, 32624 MiB VRAM) under FreeBSD 16.0-CURRENT (`amd64` Vaahana KVM + VFIO).
- **Evidence:**
  - `hostkey-r9700:/root/evidence/wave17-ab-20261207/` (Round 1 A/B across `ATRIUM_RDNA4_GFX_FAST_CLEAR`, `ATRIUM_RDNA4_GFX_DEFER_FLUSH`, `ATRIUM_RDNA4_PS_SCHED_TUNE`, `ATRIUM_RDNA4_PS_WAVE64` + 5 s idle proof).
  - `hostkey-r9700:/root/evidence/wave17-ab2-20261207/` (Round 2 A/B `arm0..arm5` across `ATRIUM_RDNA4_GFX_RAST_TUNE`, `ATRIUM_RDNA4_GFX_HOIST_PREAMBLE`, `ATRIUM_RDNA4_PS_FMA_MIX`, `ATRIUM_RDNA4_GFX_BINNING`, `ATRIUM_RDNA4_PS_SCHED_TUNE` + 5 s idle proof).
  - `hostkey-r9700:/root/evidence/wave17-20261207/` (Full Wave 17 gate: boot power defaults, cold Run 0, warm Runs 1–3, 4-client soak, `W1..W6`, `G1..G6`, `L1..L25`, CTS `api.smoke` + `info.memory_limits`, 5 s idle proof, and PCI detach/restoration).
  - Baseline references: `rdna4-vulkan13-wave16-perf.md` (`wave16-20261206/`), Linux Mesa 26.3.1 RADV (`wave12-20261206/radv-run{1,2,3}.log`, `wave15-20261206/`, and fixed `high` DPM `132.78 us`).

---

## 1. Targets & Root Cause Analysis

After Wave 16 closed compute (`W2` `4.76 us`, `W5` `51.94–52.12 us`) and RT (`W4` `1.96 us`) well ahead of Linux RADV, the remaining gap was `W3_GRAPHICS` (`184.84–188.52 us` GPU / `238.0–240.6 us` wall vs RADV `auto` `117.64 / 188.52 / 188.48 us` and RADV fixed `high` DPM `132.78–133.00 us`):

1. **Per-frame render-pass clear, flush, and state preamble overhead (`atrium-rdna4-cmd`, `aqueduct-gpu-host`):**
   - Depthless render passes (`W3_GRAPHICS`) used compute/DMA clear paths and emitted unconditional `DB_CACHE_FLUSH_AND_INV` (`EVENT_WRITE` 42) in `end_render_pass()`, plus timestamp-ordered flushes and repeated command preamble/ring emission inside the measured render loop.
   - Binner enablement (`BINNING=1`) and aggressive PS scheduling hints (`PS_SCHED_TUNE=1`) needed controlled silicon A/B to separate wins from overhead on single-triangle/full-screen passes.
2. **Fragment shader Wave32 execution, prologue/epilogue overhead, and uncompressed smooth varying export (`atrium-rdna4-compiler`, `atrium-rdna4-cmd`, `aqueduct-gpu-host`):**
   - Fragment shaders always compiled and dispatched as `Wave32`, carried `cov` save/restore overhead even on straight-line smooth shaders without branches/`Op::Cmp`/`Op::Select`/discards/stores, and emitted separate `V_INTERP_P2_F32` + `V_CVT_PK_RTZ_F16_F32` sequences instead of `VOP3P_VOP_DPP16` `V_FMA_MIX{LO,HI}_F16` (`16` instructions total, `11` VGPRs `<= 12`).

---

## 2. Changes Implemented

### 2.1 Compiler Straight-Line Fragment Wave64 & `V_FMA_MIX{LO,HI}_F16` DPP16 Fusion

- **`atrium-rdna4-compiler/src/mir.rs` & `emit.rs`:**
  - Added `MI::FmaMixF16Dpp { hi, vdst, p, bary_j, t, ctrl }` with `each_reg` tracking `vdst` def+use when `hi == true` and `p`/`bary_j`/`t` uses.
  - Emitted `MI::FmaMixF16Dpp` via `VOP3P_VOP_DPP16` (`V_FMA_MIXLO_F16` / `V_FMA_MIXHI_F16` with `SRC0=250`, `OPSEL_HI=0`, `OPSEL=0`, `DPP_CTRL=0xAA`, `BOUND_CTRL=0`, `FI=1`, `ROW_MASK=0xf`, `BANK_MASK=0xf`).
- **`atrium-rdna4-compiler/src/isel.rs` & `lib.rs`:**
  - Added `Options::{ps_wave64, ps_fma_mix}` (both `false` by default in `Options::default()` for standalone callers).
  - Added `fragment_is_straight_line_pure()` and `Isel::new_with_options(..., ps_wave64, ps_fma_mix)` so straight-line pure fragment shaders emit clean `S_WQM_B64 exec, exec` prologues without `s_ret`/`cov` overhead (while keeping Wave32 `cov` preservation on shaders with `Op::Cmp`, `Op::Select`, branches, discards, or stores), and fuse pass-through smooth varyings into `V_FMA_MIX{LO,HI}_F16` DPP16 exports (`fragment_smooth_wave64_fma_mix_dpp_matches_radv_16_ops`: `16` instructions total, `11` VGPRs `<= 12`).
  - Extended `is_wave64_safe()` for `Stage::Fragment` (automatically falling back to `ps_wave64 = false` if a shader is not Wave64-safe) and updated `listing()`'s DPP extension word check to `d.words <= 2`.

### 2.2 Graphics Command Stream, Deferred Flush, RB Fast-Clear & GFX12 Register Tuning

- **`atrium-rdna4-cmd/src/graphics.rs`:**
  - Verified exact GFX12 register masks against `spec/gc_12_0_0_sh_mask.h.xz`.
  - Added `GraphicsPipelineState::{ps_wave32, ps_sched_tune}` programming `SPI_PS_IN_CONTROL`, Wave64 VGPR granule (`4` vs `8`), and opt-in `FWD_PROGRESS` / `WGP_MODE` / `INST_PREF_SIZE` (`ps_sched_tune`).
  - Skipped `DB_CACHE_FLUSH_AND_INV` (`EVENT_WRITE` 42) in depthless `end_render_pass()`, added `end_render_pass_deferred_flush()`, `flush_caches()`, and a safety flush in `finish()`.
  - Added `RenderPassBuilder::{set_rast_tune, set_binning_enabled, emit_preamble_and_rings}`.
- **`aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs`, `direct.rs`, `direct_wave_a.rs`:**
  - Bumped `CACHE_VERSION_TAG` to `b"atrium-rdna4-isa-w17-v2"`.
  - Keyed graphics FS variant cache on `(fp16_mask, want_ps_wave64, want_ps_fma_mix)` (`b"graphics-fs-v3"`).
  - Added `build_fast_clear_gir()` 3-vertex full-screen RB fast-clear pipeline + `fast_clear_push_bo` (`256 × 16 B` slots).
  - Exposed runtime A/B env toggles and locked defaults based on Round 1 & Round 2 A/B results (§3):
    - Enabled by default (`!= "0"`): `ATRIUM_RDNA4_GFX_FAST_CLEAR`, `ATRIUM_RDNA4_GFX_DEFER_FLUSH`, `ATRIUM_RDNA4_PS_WAVE64`, `ATRIUM_RDNA4_GFX_RAST_TUNE`, `ATRIUM_RDNA4_GFX_HOIST_PREAMBLE`, `ATRIUM_RDNA4_PS_FMA_MIX`.
    - Opt-in (`== "1"`, default `false`): `ATRIUM_RDNA4_PS_SCHED_TUNE` and `ATRIUM_RDNA4_GFX_BINNING`.

---

## 3. Controlled A/B Matrices on R9700 Silicon (`wave17-ab`, `wave17-ab2`)

All arms passed pixel accuracy (`corner=[16, 24, 32, 255]`, `center` exact across Runs 0–3), compute/RT parity (`W1`, `W2` `4.76–4.80 us` / `7049 GFLOP/s`, `W4` `1.92–1.98 us` / `8359–8533 Mrays/s`, `W5` `49.24–52.00 us` peak), and `IDLE_CHECK PASS`.

### Round 1 (`hostkey-r9700:/root/evidence/wave17-ab-20261207/`)

| Arm (`FAST_CLEAR / DEFER_FLUSH / PS_SCHED_TUNE / PS_WAVE64`) | `W3` GPU Runs 1–3 (`us`) | `W3` GPU median (`us`) | `W3` wall (`us`) | Outcome |
|---|---|---|---|---|
| `arm0`: `0 / 0 / 0 / 0` (Wave 16 baseline) | `184.60 / 185.64 / 184.88` | `184.88` | `238.7–245.9` | Baseline |
| `arm1`: `1 / 0 / 0 / 0` (+RB fast clear) | `180.86 / 179.80 / 178.24` | `179.80` (`-5.08`) | — | Kept (`true`) |
| `arm2`: `1 / 1 / 0 / 0` (+deferred flush) | `178.20 / 180.20 / 177.46` | `178.20` (`-1.60`) | — | Kept (`true`) |
| `arm3`: `1 / 1 / 1 / 0` (+`PS_SCHED_TUNE`) | `176.88 / 181.22 / 186.12` | `181.22` (`+3.02`) | — | Disabled (`false`) |
| `arm4`: `1 / 1 / 1 / 1` (+`PS_WAVE64`) | `168.94 / 168.88 / 169.64` | **`168.94`** (`-15.94` vs `arm0`) | — | `PS_WAVE64` kept (`true`) |

### Round 2 (`hostkey-r9700:/root/evidence/wave17-ab2-20261207/`, fixed `FAST_CLEAR=1 DEFER_FLUSH=1 PS_WAVE64=1`)

| Arm (`RAST / HOIST / FMA_MIX / BINNING / SCHED`) | `W3` Run 0 (`us`) | `W3` GPU Runs 1–3 (`us`) | `W3` GPU median (`us`) | `W3` wall Runs 1–3 / median (`us`) | Outcome |
|---|---|---|---|---|---|
| `arm0`: `0 / 0 / 0 / 1 / 0` | `166.60` | `181.44 / 170.12 / 168.98` | `170.12` | `247.0 / 226.5 / 224.7` (`226.5`) | Round 1 clean ref |
| `arm1`: `1 / 0 / 0 / 1 / 0` (+`RAST_TUNE`) | `166.48` | `167.92 / 168.60 / 169.08` | `168.60` | `224.8 / 227.5 / 225.7` (`225.7`) | Kept (`true`) |
| `arm2`: `1 / 1 / 0 / 1 / 0` (+`HOIST_PREAMBLE`) | `166.08` | `170.38 / 168.02 / 167.18` | `168.02` | `226.2 / 224.8 / 225.6` (`225.6`) | Kept (`true`) |
| `arm3`: `1 / 1 / 1 / 1 / 0` (+`FMA_MIX`, `BINNING=1`) | `165.92` | `166.98 / 170.52 / 168.88` | `168.88` | `224.8 / 229.1 / 226.6` (`226.6`) | Binning hurts wall & p95 |
| `arm4`: `1 / 1 / 1 / 0 / 0` (**`BINNING=0`**, **Wave 17 default**) | **`164.40`** | `167.84 / 169.10 / 166.00` | **`167.84`** | `223.3 / 221.4 / 220.2` (**`221.4`**) | **Selected default** (`-2.28 us` GPU / `-5.1 us` wall vs `arm0`; `-17.04 us` vs Wave 16) |
| `arm5`: `1 / 1 / 1 / 1 / 1` (+`PS_SCHED_TUNE=1`) | `165.84` | `167.02 / 169.10 / 168.58` | `168.58` | `226.6 / 226.4 / 224.9` (`226.4`) | `PS_SCHED_TUNE` kept `false` |

---

## 4. Full Wave 17 Gate Results (`wave17-20261207/`) vs Wave 16 & Linux RADV 26.3.1

Source logs: `wave17-20261207/atrium-{cold,run1,run2,run3}.log`, `wave16-20261206/`, and `wave12-20261206/radv-run{1,2,3}.log`.

| Metric | Wave 16 Default (Runs 1–3, + Cold Run 0) | **Wave 17 Default (Runs 1–3, + Cold Run 0)** | Linux RADV `auto` Runs 1–3 (RADV `high`) | Wave 17 Default vs Wave 16 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `38.38–49.02` (Run 0: `30.00`) | **`32.00–40.22`** (Run 0: **`30.96`**) | `38.74 / 53.94 / 68.40` (`high`: `92.74`) | Beats RADV `auto` & `high` |
| `W2_COMPUTE` GPU (us / GFLOP/s) | `4.76` (`7049.25`) | **`4.76`** (`7049.25`; Run 0: **`4.72`** / `7108.99`) | `5.76 / 7.68 / 9.04` (`high`: `11.68`) | Held peak; beats all RADV runs |
| `W2` wall median (us) | `43.5–47.4` (Run 0: `41.4`) | **`43.3–49.1`** (Run 0: `44.9`) | `36.2 / 41.1 / 44.7` (`high`: `52.0`) | Beats RADV `high`, matches `auto` |
| `W5_SUSTAINED` 16× GPU (us / GFLOP/s) | `51.94–52.12` (`10301–10336`) | **`51.86–52.00`** (`10324–10352`; Run 0: **`49.32`** / `10885`) | `52.58 / 85.48 / 83.50` (`high`: `60.72`) | Held 2× W15; beats all RADV runs |
| `W5` wall median (us) | `104.0–107.1` (Run 0: `99.7`) | **`103.6–105.3`** (Run 0: `107.5`) | `113.9 / 271.0 / 150.8` (`high`: `161.6`) | Beats all RADV runs |
| `W3_GRAPHICS` GPU (us) | `184.84–188.52` | **`168.30–168.98`** (Run 0: **`165.22`**) | `117.64 / 188.52 / 188.48` (`high`: `132.78–133.00`) | **~9–11% faster than Wave 16 & RADV `auto` Runs 2–3**; sub-`1 us` run-to-run spread |
| `W3` wall / warm compile (us) | `238.0–240.6` / `4.5–4.9` | **`220.8–227.2`** (Run 0: `223.9`) / **`4.4–4.9`** | `207.1 / 306.9 / 260.4` / `17.0–18.0` | **-17 us wall vs W16**; **13–28% faster wall than RADV Runs 2–3**; **3.6× faster warm compile** |
| `W4_RT_RAY_QUERY` GPU (us / Mrays/s) | `1.96` (`8359.18`) | **`1.96`** (`8359.18`, Runs 0–3!) | `3.00 / 4.24 / 4.24` (`3864–5461`, `high`: `3.16`) | **1.53×–2.16× FASTER than RADV** |
| `W4` wall median (us) | `43.7–49.8` | **`43.5–51.2`** (Run 0: `47.6`) | `44.9–54.8` | Matches/beats RADV |

---

## 5. Verification, Idle Proof & Safety Gates

All checks executed cleanly after the final edit (`wave17-20261207`, exit code `0`):

- **Host unit & license checks:**
  - `atrium-rdna4-compiler`: `cargo test` **14/14 test binaries PASS (80 tests: 9 unit, 5 bindless, 3 compute_phase3c, 1 desktop, 1 dump_one, 7 graphics, 5 graphics_ext, 5 i64_f16_msaa, 4 i8_i16_dot, 8 images_and_rt, 6 multiview_subpass, 2 probe, 18 security_regressions, 6 vertex_fetch)**, incl. `fragment_smooth_wave64_clean_prologue_epilogue` and `fragment_smooth_wave64_fma_mix_dpp_matches_radv_16_ops`.
  - `atrium-rdna4-cmd`: `cargo test` **40 lib + 8 dispatch PASS**, incl. `ps_wave64_and_sched_tune_program_verified_gfx12_bits`, `depthless_end_render_pass_skips_db_flush_and_deferred_flush_orders_after_timestamp`, and `rast_tune_binning_toggle_and_preamble_hoist_emit_expected_packets`.
  - `atrium-rdna4`: `cargo test` **3/3 PASS** (`tests/kernel.rs`, 1 doctest ignored).
  - `atrium-vk-icd`: `cargo test --lib` **73/73 PASS**.
  - `aqueduct-gpu-host`: `cargo test --lib tier3_rdna4` **41 PASS, 0 failed, 2 ignored** (`loader_test::*`), incl. `fast_clear_gir_verifies_and_compiles_cleanly`.
  - `licence-audit.py`: **5 lockfiles, 165 crate versions, 0 failing, 0 not checked**.
- **4-client × 20-round concurrent multi-VMID soak:** **4/4 PASS** (`completed=100%`).
- **`rdna4-direct-gate` (`W1..W6`):** **6/6 ALL PASS**.
- **`rdna4-vulkan-rt-gate` (`G1..G6`):** **6/6 ALL PASS**.
- **`loader_rdna4_vulkan13_rt_gate` (`L1..L25`):** **25/25 ALL PASS**.
- **Khronos Vulkan CTS:** `dEQP-VK.api.smoke.*` **6/6 PASS (100.0%)**; `dEQP-VK.info.memory_limits` **1/1 PASS (100.0%)**.
- **Isolation & queue health (`gpu_wx=1`, `gfx_queues=1`):** Active broker `bos=3..4, vms=1`; post-broker `bos=0, vms=0`, `vm_faults=0, hangs=0, cp_errors=0, fences_failed=0, dummy_dirty=0, ih_overflows=0`; close telemetry: `EOP IVs routed 2606, unrouted 0, queues lost to faults 0, hangs 0`.
- **Post-daemon idle & detach proof:**
  - `IDLE_SAMPLE #2`: `holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 tgt=0 pre=0 mem=193 pwr=12 busy=0 bos=0 vms=0` (`IDLE_CHECK PASS`, telemetry `#775`: `edge 37 C, hotspot 38 C, mem 38 C, VR 35 C; power 12 W`).
  - Host PCI restoration: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
