# RDNA4 Vulkan 1.3 Performance & CTS Conformance (Wave 24)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 24 eliminates the remaining `W8_RT_HEAVY` hardware ray-traversal gap against Linux RADV (`24.48 -> 11.56 us` warm median, **`22,676.82 Mrays/s`** vs Arm 0 `10,708.50 Mrays/s` and RADV `21.16–21.72 us` / `12,069–12,389 Mrays/s` — **`2.12×` faster than Wave 23 Arm 0** and **`1.83×–1.89×` faster than RADV**) while expanding Vulkan 1.3 CTS coverage by 50 new cases (`extended_dynamic_state.before_draw` / `cmd_buffer_start` + `synchronization2` single-queue clear/copy/blit barriers). On bare-metal R9700 (`hostkey-r9700:/root/evidence/wave24-final`), cumulative CTS conformance reaches **`615 Pass / 0 Fail / 110 NotSupported`** across `725` cases (`100.0%` of all supported cases) with **`0` GPU VM faults**, **`0` hangs**, and **`0` regressions**.

---

## 1. Optimization Changes (`ATRIUM_RDNA4_WAVE24_RT_OPT`, default `1`)

1. **Pipelined `DS_STORE_B32` scheduling across labels/branches (`atrium-rdna4-compiler/src/emit.rs`):**
   - Split `drain_ds_loads()` (used at `MI::Label`/`MI::Branch` boundaries by `drain()`) from `drain_ds()` (used at `MI::Barrier`/`MI::MemoryBarrier`/`MI::Sopp` wait points), tracking `has_ds_store` and `any_ds_store` on `E`.
   - `MI::Ds` stores (`dregs.is_empty()`) no longer force `S_WAIT_DSCNT 0` at every branch/label when no `DS_LOAD` is outstanding, letting child stack `DS_STORE_B32` bursts issue back-to-back without false stalls.
2. **2× LDS occupancy via 16-entry SoA BVH stack (`atrium-rdna4-compiler/src/rt.rs`):**
   - Added `BVH_STACK_DEPTH_W24 = 16` (`stack_depth = 16` when `rt_wave24_opt && rq_array_scratch.is_empty() && wg_threads >= 64`), halving SoA LDS stack allocation for `64`-thread workgroups from `8192 B` to **`4096 B`**.
3. **Fast BVH-only dispatch & batched child stack pushes (`atrium-rdna4-compiler/src/rt.rs`):**
   - Added fast `is_bvh == EXEC` dispatch in `ray_query_proceed` to skip redundant `is_inst`/`is_proc` scalar comparisons and `S_WAIT_ALU(VA_SDST)` waits per traversal iteration when all active lanes traverse BVH internal nodes.
   - Added `push_bvh_stack_masked` with batched `V_CMP_NE_U32` comparisons across slots `[7, 6, 5, 4]` and `[3, 2, 1]` and lazy room checks, preserving the order-independent `and_lo`/`and_hi`/`and_all` child validity reduction required by GFX12 `IMAGE_BVH8_INTERSECT_RAY`.
4. **Skip private `RayQuery` LDS zero-init & barrier (`atrium-rdna4-compiler/src/isel.rs`):**
   - Updated `emit_lds_zero_init` when `self.rt_wave24_opt` is true to clear only `self.f.workgroup_bytes` (preserving `self.lds_bytes` allocated for private per-lane `RayQuery` BVH stacks).
   - For `RayQuery` compute shaders with `workgroup_bytes == 0` (`W4`/`W8`), this removes the startup LDS clear loop and `MI::Barrier`, setting `uses_barrier = false`.
5. **LDS `WGP_MODE` dispatch & env wiring (`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`, `direct.rs`):**
   - Added `Options::rt_wave24_opt` (`atrium-rdna4-compiler/src/lib.rs`, default `true`) and `rt_wave24_opt_enabled()` (`ATRIUM_RDNA4_WAVE24_RT_OPT`, default `1`), folded into `rt-uber-v2` and `compute-v2` ISA cache keys.
   - Allowed `use_wgp` (`WGP_MODE = 1`) on compute dispatches with `!uses_barrier && (lds_bytes == 0 || (rt_wave24_opt_enabled() && lds_bytes <= 65_536))`.

---

## 2. Verification

### 2.1 Host Unit Tests & Licence Audit

- `cd atrium-rdna4-compiler && cargo test`: all 16 test binaries passed with **0 failed, 0 warnings** (incl. `images_and_rt` `15/15` with `wave24_rt_lds_occupancy_fast_bvh_dispatch_and_pipelined_ds_stores` verifying `bin_w23.lds_bytes == 8192`, `bin_w24.lds_bytes == 4096`, `bin_w23.uses_barrier`, `!bin_w24.uses_barrier`, zero `S_BARRIER_SIGNAL`, zero `S_WAIT_DSCNT` on `>= 7` `DS_STORE_B32`s, and full-field compilation/decode; plus `i8_i16_dot` `4/4` and `lib` `9/9`).
- `cd aqueduct-gpu-host && cargo test --lib -- shader_validator tier3_rdna4::`: **99 passed, 0 failed, 2 ignored** (loader/signed fixture tests requiring guest VM).
- `python3 scripts/licence-audit.py atrium-rdna4-compiler aqueduct-gpu-host`: **`2 lockfiles, 164 crate versions, 0 failing, 0 not checked`**.

### 2.2 Bare-Metal R9700 VFIO Controlled A/B (`hostkey-r9700:/root/evidence/wave24-final`)

Tested on bare-metal AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`) under FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG` (`gpu_wx=1`, `gfx_queues=1`), comparing `ATRIUM_RDNA4_WAVE24_RT_OPT=0` (Arm 0, Wave 23 baseline) vs default `=1` (Arm 1, Wave 24) across Cold Run 0 and Warm Runs 1–3 (`--broaden`):

| Workload & Metric | Arm 0 (`WAVE24_RT_OPT=0`, Cold / Runs 1–3) | **Arm 1 (`WAVE24_RT_OPT=1`, Cold / Runs 1–3)** | Paired Linux RADV `auto` Runs 1–3 (Wave 18A baseline) | Arm 1 vs Arm 0 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `30.24` / `32.22` / `32.26` / `32.28` | `32.18` / `33.42` / `33.50` / `39.16` | `70.08–93.20` | **`1.8×–2.8×` faster than RADV** |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.80` / `4.80 / 4.76 / 4.80` (`6990.5–7049.3`) | `4.80` / `4.80 / 4.80 / 4.80` (`6990.5`) | `9.04–11.88` | **`1.9×–2.5×` faster than RADV** |
| `W5_SUSTAINED` (`us` / GFLOP/s) | `49.68` / `65.72 / 52.20 / 52.32` (`8169.1–10806.6`) | `52.30` / `52.24 / 52.24 / 52.26` (`10265.2–10277.0`) | `83.50–84.86` | **`1.6×` faster than RADV** |
| `W3_GRAPHICS` GPU (`us`) | `164.92` / `166.10 / 164.96 / 164.88` | `165.54` / `167.02 / 165.52 / 165.16` | `184.52–186.64` | **`~10–11%` faster GPU than RADV** |
| `W4_RT_RAY_QUERY` `as_build_us` / GPU (`us`) | `422.3` / `429.3 / 417.1 / 441.3` (`2.00 us`, `8192.00 Mrays/s`) | `418.1` / `415.1 / 393.4 / 417.1` (`2.00 us`, **`8192.00 Mrays/s`**, `12544/12544` hits) | — | **`2.1×` RADV** GPU (`4.24 us`), warm median `415.1 us` |
| `W6_VRAM_BW` (`us` / GB/s) | `343.06` / `344.18–344.34` (`584.7–585.0`) | `344.66` / `343.46–344.94` (`583.7–586.2`) | `332.24–335.18` (`601–606`) | `97%` of RADV DRAM BW; faster wall (`445.6–454.4` vs `554–563 us`) |
| `W7_MULTI_DRAW_1080P` (`us` / FPS) | `64.42` / `64.52–64.72` (`15451.2–15499.1`) | `64.46` / `64.60–64.76` (`15441.6–15479.9`) | `62.54 / 85.80 / 85.88` | Beats RADV Runs 2–3 (`>15.4k` GPU FPS) |
| `W8_RT_HEAVY` `as_build_us` | `764.0` / `726.7 / 675.3 / 755.5` (med `726.7`) | `689.1` / **`676.0 / 725.2 / 730.7`** (med **`725.2`**) | `738–1003` (`0.74–1.00 ms`) | **Beats RADV** (`725.2 us` warm median) |
| **`W8_RT_HEAVY` GPU (`us` / Mrays/s)** | `24.48` / `24.48 / 24.48 / 24.56` (`10708.50 / 10673.62`) | **`11.52` / `11.56 / 11.52 / 11.56`** (**`22755.56 / 22676.82 / 22755.56 / 22676.82`**) | `21.16–21.72` (`12069–12389`) | **`2.12×` faster than Arm 0 (`-52.8%`), `1.83×–1.89×` faster than RADV**, `200192/200192` exact hits |

### 2.3 Wave 24 CTS & Zero-Regression Gates (`hostkey-r9700:/root/evidence/wave24-final`)

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| **`wave24-cts.txt` (50 cases)** | **`40 / 0 / 10`** (`80.0%` total, **`100.0%`** supported) | `pipeline.monolithic.extended_dynamic_state.{before_draw,cmd_buffer_start}.*` **`20/20`** supported `PASS` (`6` `depth_bias*` `NotSupported` — requires `extendedDynamicState2`); `synchronization2.op.single_queue.barrier.*` (`write_copy_buffer_to_image_read_copy_image_to_buffer`, `write_copy_image_to_buffer_read_copy_buffer`, `write_clear_color_image_read_copy_image`, `write_clear_color_image_read_blit_image`, `write_clear_depth_stencil_image_read_copy_image`) **`20/20`** supported `PASS` (`4` `NotSupported` on 1D `r32_uint` and `s8_uint`) |
| `wave23-cts.txt` (50 cases) | **`46 / 0 / 4`** (`100.0%` supported) | `0` regressions |
| `wave22-cts.txt` (50 cases) | **`48 / 0 / 2`** (`100.0%` supported) | `0` regressions |
| `wave21-cts.txt` (66 cases) | **`63 / 0 / 3`** (`100.0%` supported) | `0` regressions |
| `wave20b-cts.txt` (29 cases) | **`28 / 0 / 1`** (`100.0%` supported) | `0` regressions |
| `wave20a-cts.txt` (53 cases) | **`47 / 0 / 6`** (`100.0%` supported) | `0` regressions |
| `wave18-expanded.txt` (159 cases) | **`141 / 0 / 18`** (`100.0%` supported) | `0` regressions |
| `wave10-subset.txt` (261 cases) | **`195 / 0 / 66`** (`100.0%` supported) | `0` regressions |
| `dEQP-VK.api.smoke.*` / `info.memory_limits` | **`6 / 6`**, **`1 / 1`** | `0` failed |
| **Total CTS across 10 suites (725 cases)** | **`615 / 0 / 110`** (**`100.0%`** supported) | Zero failures across all 10 suites |
| `rdna4-direct-gate` / `rdna4-vulkan-rt-gate` / `loader_rdna4_vulkan13_rt_gate` | **`6 / 6`**, **`6 / 6`**, **`25 / 25`** | All direct, RT, and loader workloads PASS |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `vm_faults=0`, `hangs=0`, `cp_errors=0`, `ih_overflows=0`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |
