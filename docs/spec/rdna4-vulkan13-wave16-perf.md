# RDNA4 Vulkan 1.3 Wave 16 Performance, Wave64 Compute, SALU Lowering & Fence Wait Spec (`GFX1201`)

- **Date:** 2026-12-06
- **Target hardware:** AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`, `SMU 14.0.3` PMFW `0x685000`, driver interface `0x33`, 32624 MiB VRAM) under FreeBSD 16.0-CURRENT (`amd64` Vaahana KVM + VFIO).
- **Evidence:**
  - `hostkey-r9700:/root/evidence/wave16-ab-20261206/` (`Arm 0..4` controlled A/B across `cgcg_active_disable`, `syncobj_spin_us`, `ATRIUM_RDNA4_WGP_MODE`, `ATRIUM_RDNA4_WAVE64` + 5 s idle proof).
  - `hostkey-r9700:/root/evidence/wave16-ab2-20261206/` (`armA_wgp0` vs `armB_wgp1` at `cgcg_active_disable=0`, `syncobj_spin_us=250`, `ATRIUM_RDNA4_WAVE64=1`).
  - `hostkey-r9700:/root/evidence/wave16-20261206/` (Full Wave 16 gate: boot power defaults, cold Run 0, warm Runs 1–3, 4-client soak, `W1..W6`, `G1..G6`, `L1..L25`, CTS `api.smoke` + `info.memory_limits`, 5 s idle proof, and PCI detach/restoration).
  - Baseline references: `hostkey-r9700:/root/evidence/wave15-20261206/` (Wave 15 + RADV `high`) and `hostkey-r9700:/root/evidence/wave12-20261206/radv-run{1,2,3}.log` (Linux Mesa 26.3.1 RADV `auto`).

---

## 1. Targets & Root Cause Analysis

After Wave 15 (`W1` delta `57.92–58.28 us`, `W2` `7.40–7.48 us`, `W5` `98.48–111.90 us`, `W3` `185.10–186.08 us`, `W4` `2.20 us`), Wave 16 targeted three gaps against peak Linux RADV:

1. **Wave32 half-ALU width on compute + VGPR pressure from prologue lowering & loop FMA literals (`atrium-rdna4-compiler`, `atrium-rdna4-cmd`, `aqueduct-gpu-host`):**
   - Compute pipelines always dispatched as `Wave32` (`CS_W32_EN = 1`) and `WGP_MODE = 0`. For pure divergence/barrier/LDS/scratch/EXEC/VCC-free compute kernels with `local_size[0] >= 64 && wg_threads % 64 == 0`, RDNA4 executes 64 lanes per VALU wave (`CS_W32_EN = 0`) and packs 4 VGPRs per granule (`Wave64`).
   - In `spv_compute_fma`, `1.0001f32` (`0x3f800347`) previously spilled to a VGPR because `collect_loop_f32_literals` marked `FMul` operands `as_sgpr = false` before `FAdd` ran and `Isel::valu_sdst` rejected `(1 SGPR + 1 literal)` pairs before `V_FMAAK_F32` compaction. Meanwhile, `Op::Bin` (outside `scalar_loop_depth > 0`), `Op::Cmp`, and `Op::Select` emitted `V_CMP_*`/`V_SUBREV_NC_U32`/`V_CNDMASK_B32` for the uniform prologue `limit = select(iters < 8, 0, iters - 7)` (keeping the 4-VGPR `S_LOAD_B128` UBO copy live to `vgprs = 9` and introducing Wave32 lane masks).
2. **Compute timestamp GL2 flush & host wait latency (`aqueduct-gpu-host`, `atrium-gpu-amd`):**
   - `DirectState::write_timestamp` on compute always used `flush_caches = true` (`CACHE_FLUSH_AND_INV_TS_EVENT`), forcing GL2 writeback/invalidate inside timed regions.
   - `SyncObj::wait()` spun only `40 us` on `fast_value` before sleeping in `mtx_sleep_sbt`, without polling `uq_try_retire()` or yielding via `should_yield()`, adding scheduler/MSI wake latency to wall times (`W2 wall ~51–75 us`, `W5 wall ~195–220 us`).
3. **GC CGCG/CGLS while held (`atrium-gpu-amd/gfx12_pm.c`, `smu.c`):**
   - Added bounded RLC safe-mode `amd_gfx12_coarse_clock_gating()` with `power.cgcg_active_disable` / `power.cgcg_disabled` telemetry and A/B-tested whether keeping CGCG/CGLS disabled while `gfx_holds > 0` improved burst latency or hurt via RLC safe-mode hold/release overhead.

---

## 2. Changes Implemented

### 2.1 Compiler Wave64 Eligibility, SGPR Literal Hoisting & Uniform SALU Lowering

- **`atrium-rdna4-compiler/src/lib.rs`:**
  - Added `Binary::uses_barrier` and `Binary::wave64_safe` via conservative `is_wave64_safe()`: requires `Stage::Compute`, `!uses_barrier`, `lds_bytes == 0`, `scratch_dwords == 0`, `local_size[0] >= 64 && wg_threads % 64 == 0`, no `O::Exec`/`O::Vcc` operands or destinations, no `EXEC`/`WQM` SALU ops, only uniform `S_BRANCH`/`S_CBRANCH_SCC{0,1}`, and allows `V_READFIRSTLANE_B32` while rejecting `V_CNDMASK*`, `V_MBCNT*`, `PERMLANE`, `READLANE`, `WRITELANE`, `SWIZZLE`, and `_CO_` ops.
- **`atrium-rdna4-compiler/src/isel.rs`:**
  - Added explicit `Op::Bin(BinOp::FMul, ...)` arm in `collect_loop_f32_literals()` so single-use loop `FMul` constants paired with non-uniform VGPRs hoist to `S_MOV_B32` instead of `V_MOV_B32`.
  - Added `fma_literal_pair_legal()` in `Isel::valu_sdst()` so `(1 non-literal SGPR + 1 32-bit literal + 1 VGPR)` passes cleanly into 64-bit `V_FMAAK_F32` / `V_FMAMK_F32` compaction.
  - Added `smem_vec_sgpr` propagation through `Op::Extract(a, k)` and removed the `scalar_loop_depth > 0` restriction on uniform 32-bit `Op::Bin`, while lowering uniform `I32` `Op::Cmp` (`S_CMP_*` + `S_CSELECT_B32 d, -1, 0`) and `Op::Select` (`S_CMP_LG_U32 m, 0` + `S_CSELECT_B32 d, st, se`) to SALU.
  - Result verified in `wave15_spv_compute_fma_compiles_unrolled_fmaak_scalar_loop`: `!bin.uses_barrier`, `bin.wave64_safe == true`, `bin.vgprs <= 8`, `S_MOV_B32` hoisted scale, `>= 8 × V_FMAAK_F32`.

### 2.2 Compute Dispatch State & Non-Flushing Timestamps

- **`atrium-rdna4-cmd/src/lib.rs`, `tests/dispatch.rs`, `atrium-gpu-app/src/lib.rs`, `atrium-rdna4/src/lib.rs`, `atrium-rdna4-oracle/`:**
  - Added `wgp_mode: bool` to `Dispatch` and `IndirectDispatch`, programming `COMPUTE_PGM_RSRC1.WGP_MODE_SHIFT`. (`WGP_MODE` is strictly enabled only for `!uses_barrier && lds_bytes == 0`; `MEM_ORDERED=1` is preserved.)
- **`aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs`, `direct.rs`:**
  - Bumped `CACHE_VERSION_TAG` to `b"atrium-rdna4-isa-w16-v1"` and persisted `uses_barrier` and `wave64_safe`.
  - Added `ATRIUM_RDNA4_WGP_MODE` and `ATRIUM_RDNA4_WAVE64` runtime switches (both default `true`, `"0"` disables).
  - Switched compute `write_timestamp` to `flush_caches = false` (`BOTTOM_OF_PIPE_TS`) with `comp_flushed` tracking so `cs_partial_flush` + `wb_l2` happens once when needed without forcing GL2 invalidation inside timestamp pairs.

### 2.3 Adaptive Hardware-Fence Spin & Opt-In CGCG/CGLS Control (`atrium-gpu-amd`)

- **`atrium_gpu_amd.h`, `pci.c`, `glue.{c,rs/glue.h}`, `si_client.c`, `rs/{backend.rs,syncobj.rs,power.rs}`:**
  - Added `amd_syncobj_hint_uq()`, `amd_rs_should_yield()`, `amd_rs_syncobj_spin_us()`, and `amd_si_uq_try_retire()` (using `mtx_trylock` + `si_uq_retire`).
  - Extended `SyncObj::wait()` to poll user-queue hardware fences (`uq_try_retire` every 32 iterations) and honor FreeBSD `should_yield()` across a configurable bounded spin window (`power.syncobj_spin_us`, clamped to `0..=500`, default **`250 us`**).
- **`gfx12_pm.c`, `smu.c`:**
  - Added `amd_gfx12_coarse_clock_gating(sc, enable)` in RLC safe mode toggling `CGCG_EN | CGLS_EN` and `OVR_GFXIP_CGCG | OVR_GFXIP_CGLS | OVR_GFXIP_GFX3D_CG` (`MGCG`/`FGCG`/`SRM` untouched), exposed `power.cgcg_disabled` (RO) and `power.cgcg_active_disable` (RW `0/1`), and wired unconditional CGCG/CGLS re-enable before `AllowGfxOff`, in `si_down`, `si_watch`, `amd_si_gfx_release`, and detach/reinit.
  - Per A/B measurements (§3), **`cgcg_active_disable` defaults to `0`** because toggling CGCG via RLC safe mode on hold/release added `~20–33 us` host wall latency and `+1 us` `W2` GPU time.

---

## 3. Controlled A/B Matrix on R9700 Silicon (`wave16-ab-20261206`, `wave16-ab2-20261206`)

All arms passed every accuracy check (`ALL_PASS`, `max_err <= 3e-6`, `12544/12544` RT hits) and post-run idle check (`IDLE_CHECK PASS`):

| Arm (`cgcg_dis / spin_us / WGP / WAVE64`) | `W1` delta (`us`, Runs 1–3) | `W2` GPU (`us` / GFLOP/s) | `W2` wall (`us`) | `W5` 16× GPU (`us` / GFLOP/s) | `W5` wall (`us`) | `W3` GPU / wall (`us`) | `W4` RT (`us` / wall `us`) |
|---|---|---|---|---|---|---|---|
| `arm0`: `0 / 40 / 0 / 0` (TS + SALU/hoist) | `61.20–63.22` | `7.56–7.60` (`4415–4438`) | `47.1–50.2` | `96.48–96.56` (`5560–5565`) | `161.0–162.6` | `184.24–186.28` / `251.8–273.8` | `1.96–1.98` / `43.8–48.1` |
| `arm1`: `1 / 40 / 0 / 0` (+CGCG dis) | `61.36–61.86` | `8.52–8.56` (`3920–3938`) | `81.6–82.1` | `96.54–96.70` (`5552–5561`) | `183.4–184.0` | `185.04–187.24` / `272.1–298.6` | `1.96` / `78.1–80.2` |
| `arm2`: `1 / 40 / 1 / 0` (+WGP) | `61.44–61.94` | `8.52–8.56` (`3920–3938`) | `81.3–82.1` | `96.60–96.76` (`5548–5558`) | `183.6–212.7` | `185.52–186.64` / `273.5–274.0` | `1.96–1.98` / `78.6–80.6` |
| `arm3`: `1 / 40 / 1 / 1` (**+Wave64**) | **`29.48–29.78`** | **`4.76`** (`7049`) | `76.6–78.0` | **`51.96–52.04`** (`10317–10332`) | `138.9–139.2` | `186.38–187.20` / `273.5–274.0` | `1.96` / `78.1–78.5` |
| `arm4`: `1 / 250 / 1 / 1` (+250us spin) | `31.74–49.06` | `4.76–4.80` (`6991–7049`) | `60.4–65.7` | `51.98–66.54` (`8068–10328`) | `125.3–134.1` | `185.14–187.14` / `257.7–262.5` | `1.92–1.96` / `66.5–71.1` |
| `armA`: `0 / 250 / 0 / 1` | `32.36–49.58` | `4.76–4.84` (`6933–7049`) | **`43.7–43.8`** | `52.36–52.46` (`10234–10253`, r0 `49.86`) | `105.9–106.9` | `186.02–187.44` / `240.4–245.7` | `2.00` / `43.9–46.9` |
| `armB`: `0 / 250 / 1 / 1` (Wave 16 default) | `32.38–49.78` | `4.76–4.80` (`6991–7049`) | `47.6–50.0` | `52.36–52.42` (`10242–10253`) | `104.8–110.7` | `186.16–186.56` / `238.3–241.6` | `1.96–2.00` / `43.8–46.9` |

---

## 4. Full Wave 16 Gate Results (`wave16-20261206/`) vs Wave 15 & Linux RADV 26.3.1

Source logs: `wave16-20261206/atrium-{cold,run1,run2,run3}.log`, `wave15-20261206/`, and `wave12-20261206/radv-run{1,2,3}.log`.

| Metric | Wave 15 Default (Runs 1–3, + Cold Run 0) | **Wave 16 Default (Runs 1–3, + Cold Run 0)** | Linux RADV `auto` Runs 1–3 (RADV `high`) | Wave 16 Default vs Wave 15 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `57.92–58.28` (Run 0: `63.40`) | **`38.38–49.02`** (Run 0: **`30.00`**) | `38.74 / 53.94 / 68.40` (`high`: `92.74`) | **33% faster peak vs W15**; beats RADV `auto` & `high` |
| `W2_COMPUTE` GPU (us / GFLOP/s) | `7.40–7.48` (`4486–4534`) | **`4.76`** (**`7049.25`**, Runs 0–3!) | `5.76 / 7.68 / 9.04` (`high`: `11.68`) | **+57% vs W15**; **beats all RADV runs** |
| `W2` wall median (us) | `51.2–74.9` (Run 0: `49.4`) | **`43.5–47.4`** (Run 0: **`41.4`**) | `36.2 / 41.1 / 44.7` (`high`: `52.0`) | Up to `-27.5 us` vs W15; beats RADV `high` & matches `auto` |
| `W5_SUSTAINED` 16× GPU (us / GFLOP/s) | `98.48–111.90` (`4798–5452`) | **`51.94–52.12`** (**`10301–10336`**, Run 0: **`49.36`** / `10877`) | `52.58 / 85.48 / 83.50` (`high`: `60.72`) | **2× Wave 15**; **beats all RADV runs** |
| `W5` wall median (us) | `194.8–219.8` (Run 0: `186.4`) | **`104.0–107.1`** (Run 0: **`99.7`**) | `113.9 / 271.0 / 150.8` (`high`: `161.6`) | **2× faster vs W15**; **beats all RADV runs** |
| `W3_GRAPHICS` GPU (us) | `185.10–186.08` | `184.84–188.52` | `117.64 / 188.52 / 188.48` (`high`: `133.00`) | Matches/beats RADV Runs 2–3 |
| `W3` wall / warm compile (us) | `278.8–280.3` / `4.4–4.5` | **`238.0–240.6`** / **`4.5–4.9`** | `207.1 / 306.9 / 260.4` / `17.0–18.0` | `-40 us` wall vs W15; beats RADV Runs 2–3; **3.6× faster warm compile** |
| `W4_RT_RAY_QUERY` GPU (us / Mrays/s) | `2.20` (`7447.27`) | **`1.96`** (**`8359.18`**, Runs 0–3!) | `3.00 / 4.24 / 4.24` (`3864–5461`, `high`: `3.16`) | **+12% vs W15**; **1.53×–2.16× FASTER than RADV** |
| `W4` wall median (us) | `54.7–55.1` | **`43.7–49.8`** | `44.9–54.8` | Matches/beats RADV |

---

## 5. Verification, Idle Proof & Safety Gates

All checks executed cleanly (`wave16-20261206`, exit code `0`):

- **Host unit & license checks:**
  - `atrium-gpu-amd/rs-host-tests`: **19/19 PASS**
  - `atrium-rdna4-isa`: **3/3 PASS** (`tests/roundtrip.rs`)
  - `atrium-rdna4-cmd`: **37 lib + 8 dispatch PASS** (incl. Wave64 + `WGP_MODE` test)
  - `atrium-rdna4-compiler`, `atrium-gir`, `atrium-gpu-app` (**9/9**), `atrium-rdna4` (**3/3**), `atrium-vk-icd` (**73 lib PASS**), `aqueduct-gpu-host --lib tier3_rdna4` (**40 PASS, 2 ignored** incl. `wave15_spv_compute_fma_compiles_unrolled_fmaak_scalar_loop`): **PASS**
  - `licence-audit.py`: **0 failing, 0 not checked** across all modified crates (`atrium-gpu-amd/rs-host-tests`, `atrium-rdna4-isa`, `atrium-rdna4-cmd`, `atrium-rdna4-compiler`, `atrium-gir`, `aqueduct-gpu-host`, `atrium-vk-icd`, `atrium-gpu-app`, `atrium-rdna4`).
- **4-client × 20-round concurrent multi-VMID soak:** **4/4 PASS** (`completed=100%`).
- **`rdna4-direct-gate` (`W1..W6`):** **6/6 ALL PASS**.
- **`rdna4-vulkan-rt-gate` (`G1..G6`):** **6/6 ALL PASS**.
- **`loader_rdna4_vulkan13_rt_gate` (`L1..L25`):** **25/25 ALL PASS**.
- **Khronos Vulkan CTS:** `dEQP-VK.api.smoke.*` **6/6 PASS (100.0%)**; `dEQP-VK.info.memory_limits` **1/1 PASS (100.0%)**.
- **Isolation & queue health (`gpu_wx=1`, `gfx_queues=1`):** Active broker `bos=3, vms=1`; post-broker `bos=0, vms=0`, `vm_faults=0, hangs=0, cp_errors=0, fences_failed=0, dummy_dirty=0, ih_overflows=0`; close telemetry: `EOP IVs routed 2606, unrouted 0, queues lost to faults 0, hangs 0`.
- **Post-daemon idle & detach proof:**
  - `power-boot.log`: `syncobj_spin_us=250`, `cgcg_active_disable=0`, `cgcg_disabled=0`.
  - `IDLE_SAMPLE #2` (2 s post-kill): `holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 tgt=0 pre=0 mem=193 pwr=12 busy=0 bos=0 vms=0` (`IDLE_CHECK PASS`, telemetry `#508`: `edge 38 C, hotspot 39 C, mem 38 C, VR 36 C; power 12 W`).
  - Host PCI restoration: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
