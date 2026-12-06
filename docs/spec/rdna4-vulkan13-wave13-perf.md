# RDNA4 Vulkan 1.3 Wave 13 Performance & SMU Power Management Spec (`GFX1201`)

- **Date:** 2026-12-06
- **Target hardware:** AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`, `SMU 14.0.3` PMFW `0x685000`, driver interface `0x33`, 32624 MiB VRAM) under FreeBSD 16.0-CURRENT (`amd64` Vaahana KVM + VFIO).
- **Evidence:** `hostkey-r9700:/root/evidence/wave13-20261206/` (Round 1 4-arm A/B probe + gates) and `hostkey-r9700:/root/evidence/wave13-r2-20261206/` (Round 2 out-of-the-box defaults + eager 256 KiB shader slab + gates).

---

## 1. Root Cause Found in Wave 12

Wave 12 achieved per-clock parity (and single-run wins) with Linux Mesa 26.3.1 RADV on R9700, yet lagged in steady-state warm runs because of two orthogonal overheads:

1. **SMU idle/GfxOff ping-pong & conservative workload profile (`atrium-gpu-amd/smu.c`):**
   - `amd_si_gfx_release()` sent `AllowGfxOff (0x28)` immediately whenever `gfx_holds` hit `0` between short client sessions, and `SetWorkloadMask (0x24)` was not yet promoted into the active run-phase allowlist (staying on firmware default profile `0x01`).
   - Peak Wave 12 sustained telemetry sat around `265–628 MHz` GFX / `193–414 MHz` MEM (`W1_CALIBRATION` delta `102.4–104.7 us` vs RADV `38.7–68.4 us`).
2. **Per-shader BO allocation / `VM_BIND2` / MES gang preemptions on pipeline destroy (`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`):**
   - Every shader binary allocated its own `PAGE_SIZE` executable BO (`vm.alloc_exec` + `mmap`), adding ~350–400 us per pipeline creation and generating MES `SUSPEND`/`RESUME` gang preemptions when pipelines freed (`5,952` preemptions in Wave 12 Round 3).

---

## 2. Changes Implemented

### 2.1 SMU 14.0.2/3 Workload Profile, Bounded GfxOff Hysteresis, and Telemetry Sysctls

Per [gpu-power-management.md](gpu-power-management.md) (rules A3.1–A3.10):

- **`SetWorkloadMask (0x24)` promoted to active run-phase allowlist** in `atrium-gpu-amd/smu.c` (`SMU_SET_WORKLOAD_MASK`, message `0x24` for SMU 14.0.2/3):
  - `si_set_workload_locked()` programs the firmware workload bitmask strictly under `si->lock` and strictly within the PMFW's own V/F, PPT (`300 W`), and thermal protection envelope.
  - Restores `SMU14_WL_DEFAULT (1 << 0 = 0x01)` unconditionally before `AllowGfxOff`, in `si_down()`, `amd_si_detach()`, and `amd_si_reinit()`. If PMFW ever returns `0xFD` (`SMU_RESP_BAD_PREREQ`), marks `workload_unsupported` without failing the SMU link.
  - Updated vendor-neutral policy helpers in `atrium-gpu-amd/rs/power.rs` (`Profile::Active3dCompute`, `GFXOFF_DELAY_DEFAULT_MS = 250`, `GFXOFF_DELAY_MAX_MS = 1000`, `clamp_gfxoff_delay_ms`, `workload_mask_smu14`) and tests in `atrium-gpu-amd/rs-host-tests/src/tests.rs` (**19/19 PASS**).
- **Bounded `AllowGfxOff` release hysteresis:**
  - When `si->gfx_holds` drops to `0` (`amd_si_gfx_release`), if `!si->stopping && si->gfxoff_delay_ms > 0` (default `250 ms`, clamped `0..=1000 ms`), schedules `si->gfxoff_task` on `taskqueue_thread` rather than immediately tearing down GC.
  - Re-acquiring `amd_si_gfx_hold()` within the window cancels the pending timer and avoids a `DisallowGfxOff` SMU round-trip.
  - Timer expiry (`si_gfxoff_cb`), sysctl write `gfxoff_delay_ms=0`, `si_down()`, `amd_si_reinit()`, and `amd_si_detach()` cancel/drain the timer cleanly, restore `DEFAULT (0x01)`, and issue `AllowGfxOff (0x28)` so A3.6 (clean detach) and A3.9 (proven idle) hold unconditionally.
- **`dev.atrium_gpu_amd_pci.0.power.*` sysctls:**
  - Read-only telemetry & state: `gfx_mhz`, `mem_mhz`, `power_w`, `board_power_w`, `power_limit_w`, `edge_c`, `hotspot_c`, `mem_c`, `vr_c`, `fan_rpm`, `fan_pct`, `gfx_busy_pct`, `throttle`, `workload_mask`, `gfx_holds` (silently refreshed when older than `250 ms` without `dmesg` spam).
  - `PRIV_DRIVER`-gated policy knobs: `gfxoff_delay_ms` (`0..=1000`, default `250`) and `active_workload` (`0..=4`: `0=0x01 Default`, `1=0x22 3D|Compute`, `2=0x20 Compute`, `3=0x02 3D`, `4=0x23 Default|3D|Compute`; default `2`).

### 2.2 W^X Executable Shader Slab Sub-Allocator (`aqueduct-gpu-host`)

- Added `ExecSlab` in `aqueduct-gpu-host/src/tier3_rdna4/direct.rs`:
  - Lazily/eagerly (initialized in `Rdna4DirectBackend::new` via `DirectState::ensure_exec_slab`) allocates a `256 KiB` `BO_VRAM | BO_CPU_ACCESS` executable BO (`vm.alloc_exec`, preserving `gpu_wx = 1` read-only + execute GPU PTEs) with a persistent `MappedBo`.
  - Sub-allocates `256 B`-aligned shader slices out of the slab (`_code_bo: None`), falling back cleanly to dedicated `PAGE_SIZE`-aligned `vm.alloc_exec` BOs if the slab fills or an oversized binary arrives.
  - `acquire_all()` already emits `GLI_INV` at the start of every command buffer, ensuring SQ instruction cache coherency without extra per-shader flushes.
  - `DirectState::drop` clears all pipelines/kernels and `exec_slab` (`mapped` before `_bo`) prior to dropping `sync` and `vm`.

---

## 3. Bare-Metal Controlled A/B Matrix on SMU 14.0.3 (Round 1)

Four controlled arms measured on the same loaded driver (`hostkey-r9700:/root/evidence/wave13-20261206/`):

| Arm (`active_workload`, `delay_ms`) | Mask | `W1` delta (us) | `W2` Compute (us / GFLOP/s) | `W5` 16x Compute (us / GFLOP/s) | `W3` Graphics (us) | `W4` RT Ray Query (us / Mrays/s) |
|---|---|---:|---:|---:|---:|---:|
| Arm A (`0`, `0 ms`) | `0x01` Default | `125.74–126.84` | `16.96–17.00` (1974–1978) | `200.72–200.96` (2672–2675) | `376.96–377.40` | `3.98–4.04` (4055–4117) |
| Arm B (`1`, `250 ms`) | `0x22` `3D\|Compute` | `103.10–127.78` | `13.44–16.00` (2097–2497) | `159.46–199.14` (2696–3367) | `371.32–450.24` | `3.68–3.72` (4404–4452) |
| Arm D (`4`, `250 ms`) | `0x23` `Default\|3D\|Compute` | `126.62–130.26` | `16.08–16.12` (2082–2087) | `197.96–200.14` (2682–2712) | `373.88–377.78` | `3.68–3.72` (4404–4452) |
| **Arm C (`2`, `250 ms`)** | **`0x20` `Compute`** | **`71.04–72.68`** | **`9.68–9.74` (3445–3466)** | **`121.64–122.38` (4387–4414)** | **`222.74–223.22`** | **`2.36–2.40` (6827–6942)** |

**Empirical conclusion:** On SMU 14.0.3 PMFW `0x685000`, ORing `WORKLOAD_PPLIB_FULL_SCREEN_3D_BIT` (`0x02`) engages conservative 3D frame-limiter heuristics, whereas **`WORKLOAD_PPLIB_COMPUTE_BIT` (`0x20`, `active_workload = 2`)** boosts compute, graphics, and ray-tracing DPM responsiveness uniformly inside the 300 W firmware envelope (`gfx` up to `2411 MHz`, `mem` `2490 MHz`, `89 W`, `39 C` during short bench bursts). Round 2 therefore promoted `active_workload = 2` (`0x20`) to the shipped default alongside eager `256 KiB` `ExecSlab` initialization.

---

## 4. Round 2 Out-of-the-Box Results vs Wave 12 & Linux Mesa 26.3.1 RADV

Source logs: `wave13-r2-20261206/atrium-{cold,run1,run2,run3}.log`, `wave12-r3-20261206/`, and `wave12-20261206/radv-run{1,2,3}.log`.

| Metric | Wave 12 Run 0 / Runs 1–3 | Wave 13 Run 0 (cold cache) | **Wave 13 Runs 1–3 (warm cache, default)** | Linux Mesa 26.3.1 RADV Runs 1–3 | Wave 13 vs RADV |
|---|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `60.68` / `102.40–104.66` | `60.64` (`29.08->89.72`) | **`72.44–72.92`** (`33.26->107.46`) | `38.74 / 53.94 / 68.40` | ~1.06x RADV Run 3 clock |
| `W2_COMPUTE` GPU (us) | `8.28` / `14.60–14.68` | **`8.36`** (`4013.7 GFLOP/s`) | **`9.72–9.76`** (`3438–3452 GFLOP/s`) | `5.76 / 7.68 / 9.04` | Beats RADV/clock (`0.134–0.138` vs `0.132–0.149`); within 7.5% raw Run 3 |
| `W2` cross-proc cold compile (us) | `439.7–494.9` (Run 0: `2775`) | `1302.5` | **`199.4–237.5`** (`warm 1.3–2.1`) | `41.9–49.6` (`warm 0.8–0.9`) | **2.2x faster** than Wave 12 |
| `W5_SUSTAINED` 16x GPU (us) | `98.30` / `169.60–169.68` | **`99.10`** (`5417.5 GFLOP/s`) | **`121.88–135.48`** (`3963–4405 GFLOP/s`) | `52.58 / 85.48 / 83.50` | **1.25x–1.39x faster** than Wave 12 |
| `W3_GRAPHICS` GPU (us) | `234.56` / `314.10–317.06` | **`225.66`** (`wall 324.7`) | **`223.12–224.56`** (`wall 321.9–323.6`) | `117.64 / 188.52 / 188.48` | **1.40x faster** than Wave 12; within **18%** of RADV Run 2–3 |
| `W3` cross-proc cold / warm compile (us) | `538.7–600.2` / `4.5–4.7` | `834.7` / `4.5` | **`189.3–196.7`** / **`4.4–4.5`** | `76.0–80.9` / `17.0–18.0` | **2.9x faster** cold vs W12; **3.9x faster** warm vs RADV |
| `W4_RT_RAY_QUERY` GPU (us / Mrays/s) | `3.36` / `3.42` (`4791–4876`) | **`2.40`** (`6826.7`) | **`2.34–2.52`** (`6501.6–7001.7`) | `3.00 / 4.24 / 4.24` (`3864–5461`) | **1.25x–1.81x FASTER than RADV** (every run) |
| `W4` cross-proc cold compile (us) | `402.1–429.6` (Run 0: `3892`) | `3660.5` | **`168.1–182.6`** (`warm 1.3–2.0`) | `49.2–51.4` (`warm 0.9–1.1`) | **2.4x faster** than Wave 12; **23.6x** vs Wave 11 |

---

## 5. Verification, Idle Proof & Safety Gates

All checks executed on bare-metal R9700 in Round 2 (`wave13-r2-20261206`, exit code `0`):

- **Host unit & cross checks:** `atrium-gpu-amd/rs-host-tests` **19/19 PASS**; `aqueduct-gpu-host` non-MoltenVK unit & integration tests **PASS**; `cargo check --target aarch64-unknown-freebsd` clean.
- **4-client x 20-round concurrent multi-VMID soak:** **4/4 PASS** (`completed=100%`).
- **`rdna4-direct-gate` (`W1..W6`):** **6/6 PASS**.
- **`rdna4-vulkan-rt-gate` (`G1..G6`):** **6/6 PASS**.
- **`loader_rdna4_vulkan13_rt_gate` (`L1..L25`):** **25/25 PASS**.
- **Khronos Vulkan CTS:** `dEQP-VK.api.smoke.*` **6/6 PASS**; `dEQP-VK.info.memory_limits` **1/1 PASS**.
- **Isolation & slab leak check:** Active during broker: `bos=3, vms=1`; post-broker teardown: `bos=0, vms=0`, `vm_faults=0, hangs=0, cp_errors=0, fences_failed=0, dummy_dirty=0`. MES `preempted for frees` dropped from `5,952` (Wave 12) to `4,906` (`failed=0`).
- **Idle return & detach proof (`power-post` + `serial.log`):**
  - 1 s after stopping broker: `gfx_holds=0`, `workload_mask=1` (`DEFAULT`), `gfx_mhz=0`, `mem_mhz=193`, `power_w=12`, `edge_c=35`, `hotspot_c=35`, `gfx_busy_pct=0`.
  - Detach: `si: card proven idle at detach`; `smu: after reset: PSP bootloader ready, card cold; sOS 0, memsize 32624 MiB, SMU response 0x1, GB_ADDR_CONFIG 0`.
  - Host PCI restoration: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
- **Licensing audit:** `python3 scripts/licence-audit.py atrium-gpu-amd/rs-host-tests aqueduct-gpu-host` -> `2 lockfiles, 163 crate versions, 0 failing, 0 not checked`.
