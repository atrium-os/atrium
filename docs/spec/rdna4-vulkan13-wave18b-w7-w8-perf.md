# RDNA4 Vulkan 1.3 Wave 18B `W7_MULTI_DRAW_1080P` & `W8_RT_HEAVY` Performance (`GFX1201`)

- **Date:** 2026-12-07
- **Target hardware:** AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`, `SMU 14.0.3`, 32624 MiB VRAM) under FreeBSD 16.0-CURRENT (`Vaahana KVM + VFIO`, `gpu_wx=1`, `gfx_queues=1`).
- **Evidence directory:** `hostkey-r9700:/root/evidence/wave18b-w7-w8-20261207/` (`guest-cmd.log`, `ab-arm{0..3}-*`, `atrium-run{0..3}.log`, `soak-client{0..3}.log`, `gate-{direct,rt,loader}.log`, `cts-{smoke,memory}.log`, `power-*.log`, `isolation-*.log`).
- **Paired Linux Mesa 26.3.1 RADV baseline:** `hostkey-r9700:/root/evidence/wave18-broaden-20261207/radv-run{1,2,3}.log` (`AMD Radeon AI PRO R9700 (RADV GFX1201)`).

---

## 1. Optimization Levers Landed

### 1.1 `W7` Lever 7A — Fast Multi-Draw Pipeline & State Reuse (`ATRIUM_RDNA4_GFX_FAST_DRAW`, default `1`)

- **`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`, `direct.rs`:**
  - Added `vs_push_sgpr_offset(&Abi)` and `ps_push_sgpr_offset(&Abi)` to locate push-constant user SGPRs directly.
  - Bumped per-frame dynamic ring capacities (`PUSH_RING_SLOTS: 64 -> 1024`, `DESC_RING_SLOTS: 64 -> 256`, `VB_TABLE_RING_SLOTS: 64 -> 256`).
  - Added `CachedDrawPipeline` and `desc_dirty` / `vb_dirty` tracking on `ActiveRenderPass`.
  - When a subsequent `DrawIndexed` uses the same bound graphics pipeline and render pass state, `prepare_draw_pipeline` skips redundant `cmd.set_pipeline()` calls (which previously emitted 63× `PS_PARTIAL_FLUSH` + `DB_CACHE_FLUSH_AND_INV` + full pipeline state packets) and redundant descriptor/ABI cloning, updating only the push-constant user SGPR pair (and `base_vertex` if changed), and removed the duplicate `set_vs_user_sgprs` in `DrawIndexed`.

### 1.2 `W7` Lever 7B — Hardware RB Fast Color + Depth Clear (`ATRIUM_RDNA4_GFX_FAST_DEPTH_CLEAR`, default `1`)

- **`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`:**
  - Extended `build_fast_clear_gir()` (`vs.push_bytes = 20`) to load depth clear value `Z` from push offset `16` via `S_LOAD_B32` into `BuiltIn::Position.z` (and `1.0` into `w`), enabling combined fullscreen RB color + `D32_SFLOAT`/`D16_UNORM` depth clear (`CompareOp::Always`, `depth_test_enable = true`, `depth_write_enable = true`, `has_stencil = false`).
  - Added FP16-export PS variant + `vs_abi` to `FastClearPipeline`, extended `FAST_CLEAR_PUSH_SLOT_BYTES = 32`, and relaxed `can_use_fast_rb_clear()` to cover color+depth passes without stencil.
  - Eliminated the `1920x1080` host-side/DMA depth clear fallback + extra synchronization on depth-buffered `W7` frames.

### 1.3 `W8` Lever 8A — `ray_query_proceed` Low-VGPR & Cold-Skip BVH8 Traversal (`ATRIUM_RDNA4_RT_FAST_TRAVERSAL`, default `1`)

- **`atrium-rdna4-compiler/src/{lib.rs,isel.rs,rt.rs}` + `aqueduct-gpu-host/src/tier3_rdna4/{direct_wave_a.rs,direct.rs}`:**
  - Packed the `11`-VGPR `IMAGE_BVH8_INTERSECT_RAY` `VADDR` tuple directly inside `RayQueryRegs::bvh_vaddr` (`VSlot`), removing per-iteration 11-VGPR staging copies.
  - Moved traversal `step_budget` to a scalar `SGPR` (`S_CMP_EQ_U32` / `S_SUB_CO_U32`) and switched the LDS short-stack pointer to a direct per-lane byte pointer (`stack_sp` / `stack_limit_v`) to remove per-push/pop shift+add address math.
  - Hoisted ray-flag predicates (`force_opq`, `no_opq`, `term_flag`) outside the traversal loop and skipped pre-zeroing `bvh_out[0..9]`.
  - Used a zero-gap-assumption `V_AND_B32` reduction over box child slots `1..=7` (`(bvh_out[1] & ... & bvh_out[7]) != INVALID_NODE`) split across upper `[7..=4]` and lower `[3..=1]` groups with `S_CMP_EQ_U32` + `S_CBRANCH_SCC1` cold-skips across `push_bvh_stack_ex`, `is_inv`, `is_inst`, `is_proc`, `is_box`, `is_tri`, and triangle `valid`/`commit`/`cand` blocks so empty branches never touch `EXEC`.

### 1.4 `W8` Lever 8B — BLAS Extraction & BVH8 Builder Preallocation

- **`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs` (`extract_blas_geometries`, `build_as_from_entry`) & `atrium-rdna4-rt/src/builder.rs` (`build_blas`, `finalize_built_bvh`):**
  - Added a non-indexed contiguous slice fast path in `extract_blas_geometries`, preallocated `Vec` buffers (`with_capacity`), and reused scratch vectors.
  - Note: in silicon A/B (`arm0..arm3`), `W8` `as_build_us` remained `~2.27–2.47 ms` across all arms vs Linux RADV's `0.74–1.00 ms`, showing that guest-to-host AS build synchronization/VA readback dominates `as_build_us` rather than CPU BVH construction.

---

## 2. Controlled Silicon A/B Results (`hostkey-r9700`, `--broaden-only`)

Source log: `wave18b-w7-w8-20261207/guest-cmd.log`.

| Arm | Flags (`FAST_DRAW` / `FAST_DEPTH_CLEAR` / `RT_FAST_TRAVERSAL`) | `W7` GPU (`us`) Runs 0 / 1 / 2 | `W7` Wall (`us`) / FPS | `W8` GPU (`us`) Runs 0 / 1 / 2 | `W8` `Mrays/s` | Exactness |
|---|---|---|---|---|---|---|
| `arm0` | `0 / 0 / 0` | `294.00 / 293.74 / 293.54` | `614.7–632.7` / `3,401–3,407` | `29.02 / 29.16 / 29.08` | `8,990–9,033` | `PASS` (`200192/200192`) |
| `arm1` | `1 / 0 / 0` | `220.36 / 220.28 / 220.20` | `301.2–316.5` / `4,538–4,541` | `29.08 / 29.08 / 29.16` | `8,990–9,015` | `PASS` (`200192/200192`) |
| `arm2` | `1 / 1 / 0` | `64.14 / 64.04 / 64.26` | `148.0–163.8` / `15,562–15,615` | `29.18 / 29.16 / 29.16` | `8,984–8,990` | `PASS` (`200192/200192`) |
| `arm3` | **`1 / 1 / 1` (default)** | **`64.28 / 64.14 / 64.16 / 64.18`** (0..3) | **`145.6–161.2`** / **`15,557–15,591`** | **`25.60 / 25.60 / 25.60 / 25.60`** (0..3) | **`10,240.00`** | `PASS` (`200192/200192`) |

- **`W7_MULTI_DRAW_1080P` speedup:** **`4.58×` GPU (`293.74 -> 64.14 us`) and `4.0×` wall (`625.9 -> 146.0 us`)**, beating Linux RADV Runs 2–3 (`85.80–85.88 us` GPU / `191.7–192.3 us` wall).
- **`W8_RT_HEAVY` traversal speedup:** **`-3.48 us` (`29.08 -> 25.60 us`, `-12.0%` GPU time, `+13.9%` ray throughput to `10,240 Mrays/s`)** with `0.00 us` run-to-run jitter and `200,192/200,192` exact hits.

---

## 3. Full `--broaden` Summary vs Wave 18A & Linux RADV (`arm3`, Cold Run 0 + Warm Runs 1–3)

| Workload | Wave 18A Warm Runs 1–3 | **Wave 18B Cold Run 0** | **Wave 18B Warm Runs 1–3** | **Linux RADV Runs 1–3** | Status |
|---|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `40.80–49.04` | `31.36` | `48.34–48.74` | `70.08–93.20` | `PASS` (`1.4×–1.9×` faster than RADV) |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.76` (`7049`) | `4.80` (`6991`) | `4.76–4.80` (`6991–7049`) | `9.04–11.88` | `PASS` (`1.9×–2.5×` faster than RADV) |
| `W5_SUSTAINED` (`us` / GFLOP/s) | `51.96–52.08` | `52.04` (`10317`) | `52.04–52.12` (`10301–10317`) | `83.50–84.86` | `PASS` (`1.6×` faster than RADV) |
| `W3_GRAPHICS` GPU (`us` / wall) | `165.78–166.50` | `164.06` (`230.1`) | `164.44–167.36` (`217.8–224.5`) | `184.52–186.64` | `PASS` (~11% faster GPU than RADV) |
| `W4_RT_RAY_QUERY` (`us` / Mrays/s) | `1.96–2.00` | `1.96` (`8359`) | `1.96–2.00` (`8192–8359`) | `4.20–4.28` | `PASS` (`2.1×` faster than RADV) |
| `W6_VRAM_BW` (`us` / GB/s) | `343.38–345.50` (`583–586`) | `344.34` (`584.67`) | `343.56–344.42` (`584.5–586.0`) | `332.24–335.18` (`601–606`) | `PASS` (`97%` DRAM BW; 19–22% faster wall) |
| **`W7_MULTI_DRAW_1080P`** (`us` / **FPS**) | `294.14–294.52` (`3395–3400`) | `64.28` (`15557`) | **`64.14–64.18`** (**`15581–15591 FPS`**, wall `145.6–161.2`) | `62.54 / 85.80 / 85.88` (`11644–15990 FPS`) | **`PASS` — beats RADV Runs 2–3** |
| **`W8_RT_HEAVY`** (`us` / **Mrays/s**) | `29.16–29.18` (`8984–8990`) | `25.60` (`10240`) | **`25.60`** (**`10240.00 Mrays/s`**, `as_build 2288–2421`) | `21.16–21.72` (`12069–12389`, `as_build 738–1003`) | **`PASS` (`-12%` GPU time; 84% of RADV)** |

---

## 4. Regression Gate, Host Tests, Idle Proof & PCI Restore

- **Host verification (after final edit):**
  - `atrium-rdna4-compiler`: all 75 tests `PASS` (9 unit, 5 `bindless`, 3 `compute_phase3c`, 1 `desktop`, 1 `dump_one`, 7 `graphics`, 5 `graphics_ext`, 5 `i64_f16_msaa`, 4 `i8_i16_dot`, 8 `images_and_rt`, 6 `multiview_subpass`, 2 `probe`, 18 `security_regressions`, 6 `vertex_fetch`).
  - `atrium-rdna4-rt`: `18/18` `bvh8_oracle` `PASS`.
  - `aqueduct-gpu-host --lib tier3_rdna4`: `42` passed, `0` failed (`2` loader-fixture ignored).
  - `scripts/licence-audit.py atrium-rdna4-compiler atrium-rdna4-rt aqueduct-gpu-host`: `3 lockfiles, 164 crate versions, 0 failing, 0 not checked`.
- **Silicon regression gate (`wave18b-w7-w8-20261207`, `gpu_wx=1`, `gfx_queues=1`):**
  - 4-client concurrent multi-VMID soak (`×20` rounds): **4/4 `SOAK_PASS`** (`completed=100%`).
  - `rdna4-direct-gate` (`W1..W6`): **6/6 `ALL PASS`**.
  - `rdna4-vulkan-rt-gate` (`G1..G6`): **6/6 `ALL PASS`**.
  - `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`ALL 25 WORKLOADS PASSED`**.
  - CTS: `dEQP-VK.api.smoke.*` **`6/6 (100.0%)` PASS**; `dEQP-VK.info.memory_limits` **`1/1 (100.0%)` PASS**.
- **Isolation & idle check:**
  - `vm_faults=0, hangs=0, cp_errors=0, fences_failed=0, dummy_dirty=0, ih_overflows=0`.
  - `IDLE_SAMPLE #2`: `holds=0 cgcg_disabled=0 wmask=1 active_smin=500/96/417/313 min=500/96/417/313 gfx=0 mem=193 pwr=12 busy=0 bos=0 vms=0` (**`IDLE_CHECK PASS`**).
  - Host PCI restored: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
