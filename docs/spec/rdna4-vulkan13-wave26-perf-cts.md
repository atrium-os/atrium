# RDNA4 Vulkan 1.3 Performance & CTS Conformance (Wave 26)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 26 eliminates the `1x1`-workgroup (`1`-thread-per-Wave32) bottleneck in hardware `VK_KHR_ray_tracing_pipeline` (`FrameOp::TraceRays`) by tiling `TraceRays` dispatches to `[8, 8, 1]` (with `[64, 1, 1]` / `[32, 1, 1]` 1D fallbacks), enabling `WGP_MODE = 1`, activating Wave 24's 16-entry SoA LDS stack (`4096 B`, 2× occupancy, zero barrier), pruning dead `HitAttribute` / `RayQueryField::Barycentrics` storage when hit groups do not read `Space::HitAttribute`, and keeping `WriteTimestamp(0) -> TraceRays -> WriteTimestamp(1)` in a single compute IB.

We also added **`W9_RT_PIPELINE`** (`VK_KHR_ray_tracing_pipeline` `vkCmdTraceRaysKHR` + SBT, `512x512` = `262,144` rays × `512` triangles, bit-exact `200,192/200,192` verification) to `rdna4_perf_parity_bench` and ran a paired comparison against Linux Mesa 26.3.1 RADV (`auto`) on bare-metal R9700 (`GFX1201`): **`W9_RT_PIPELINE` drops from `249.60–250.00 us` (`1,048.6–1,050.3 Mrays/s`, Arm 0) to `11.60–11.68 us` (`22,443.8–22,598.6 Mrays/s`, `21.5×` speedup)**, beating Linux Mesa RADV (**`24.04–24.12 us` / `10,868.3–10,904.5 Mrays/s`**) by **`2.06×–2.08×`**. Simultaneously, **`wave26-cts.txt`** (`162 Pass / 0 Fail / 3 NotSupported`, `100.0%` supported) pushes cumulative CTS execution past **1,000 cases** to **`908 Pass / 0 Fail / 107 NotSupported`** across **`1,015` cases** (`12` suites, `0` failures, `0` GPU VM faults, `0` hangs).

---

## 1. Optimization Changes (`ATRIUM_RDNA4_WAVE26_RT_PIPE_OPT`, default `1`)

1. **RT uber-kernel `local_size` override & dead `HitAttribute` pruning (`atrium-rdna4-compiler/src/rt.rs`, `src/lib.rs`):**
   - Added [`link_rt_uber_gir_with_local_size`](../../atrium-rdna4-compiler/src/rt.rs) and [`compile_rt_uber_kernel_with_local_size`](../../atrium-rdna4-compiler/src/rt.rs) (re-exported in `atrium-rdna4-compiler/src/lib.rs`) allowing explicit workgroup dimensions on linked `RayGeneration` compute uber-kernels so Wave 24's 64-thread 16-entry SoA LDS BVH stack (`4096 B`, zero barrier) engages automatically for `TraceRays`.
   - Added `region_uses_hit_attr` scanning `ClosestHit`, `AnyHit`, and `Intersection` GIR bodies for `Space::HitAttribute` accesses; when unused, `lower_trace_ray` skips allocating the 32-byte `hit_attr_priv` private slot and skips emitting candidate and committed `RayQueryField::Barycentrics` queries.
2. **Host `TraceRays` tiling, `WGP_MODE`, and single-IB timestamps (`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`, `direct.rs`):**
   - Added `rt_wave26_pipe_opt_enabled()` (`ATRIUM_RDNA4_WAVE26_RT_PIPE_OPT`, default `1`) and `choose_rt_trace_rays_local_size(width, height, enabled)` selecting `[8, 8, 1]` when `width % 8 == 0 && height % 8 == 0`, else `[64, 1, 1]` / `[32, 1, 1]` for divisible 1D grids, or `[1, 1, 1]` otherwise (so `NumWorkgroups * local_size == LaunchSize` with zero out-of-bounds helper invocations).
   - Added `PreparedRtPipeline::compile_variant_with_local_size` under ISA cache key `b"rt-uber-v3"`.
   - Added `uses_barrier: bool` to `CompiledRtVariant`, included `target_ls` in `RtVariantKey`, enabled `wgp_mode` on `FrameOp::TraceRays` dispatches under `wgp_mode_enabled() && !uses_barrier && (lds_bytes == 0 || (rt_wave24_opt_enabled() && lds_bytes <= 65_536))`, and deferred `WriteTimestamp(0)` across `BindPipeline`/`BindDescriptors`/`PushConstants`/`TraceRays` setup so `[WriteTimestamp(0), TraceRays, WriteTimestamp(1)]` executes inside a single `ENGINE_COMPUTE` IB.
3. **`W9_RT_PIPELINE` paired benchmark (`atrium-vk-icd/examples/rdna4_perf_parity_bench.rs`):**
   - Added `VK_KHR_ray_tracing_pipeline` initialization, SPIR-V 1.5 RayGen/Miss/ClosestHit modules (`Location(0)` payload), aligned 3-region host-visible SBT, shared `RtGridScene` (`262,144` rays × `512` triangles, `200,192` hits verified bit-for-bit), and `--broaden` execution of `W9_RT_PIPELINE`.

---

## 2. Verification

### 2.1 Host Unit Tests & Licence Audit

- `cd atrium-rdna4-compiler && cargo test`: all 16 integration/unit test binaries passed (**0 failed**, incl. `images_and_rt` `16/16` with `wave26_rt_uber_local_size_override_and_hit_attribute_pruning` verifying `local_size == [8, 8, 1]`, `lds_bytes == 4096`, `uses_barrier == false`, and `HitAttribute` pruning/retention).
- `cd aqueduct-gpu-host && cargo test --lib tier3_rdna4`: **52 passed, 0 failed, 2 ignored** (incl. `choose_rt_trace_rays_local_size_tiles_cleanly` and `prepared_rt_pipeline_compiles_1x1_and_8x8_variants`).
- `cd atrium-vk-icd && cargo build --example rdna4_perf_parity_bench`: built cleanly with **0 errors, 0 warnings**.
- `python3 scripts/licence-audit.py atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd`: **`3 lockfiles, 165 crate versions, 0 failing, 0 not checked`**.

### 2.2 Bare-Metal R9700 Paired RADV vs Atrium A/B (`hostkey-r9700:/root/evidence/wave26-final`)

Tested on bare-metal AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`):
- **Linux Mesa 26.3.1 RADV (`auto`)**: Runs 1–3 (`radv-run{1,2,3}.log`, same `rdna4_perf_parity_bench --broaden` source) before VFIO bind.
- **Atrium FreeBSD `16.0-CURRENT` (`ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`)**: Arm 0 (`ATRIUM_RDNA4_WAVE26_RT_PIPE_OPT=0`, Runs 1–3 `arm0-run{1,2,3}.log`) vs Arm 1 (`=1`, default, Runs 1–3 `atrium-run{1,2,3}.log`).

| Workload & Metric | Arm 0 (`RT_PIPE_OPT=0`, Runs 1–3) | **Arm 1 (`RT_PIPE_OPT=1`, Runs 1–3)** | Paired Linux RADV `auto` Runs 1–3 | Arm 1 vs Arm 0 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `40.60 / 32.34 / 32.14` | `32.26 / 32.12 / 30.46` | `94.14 / 92.64 / 94.52` | **`2.9×–3.1×` faster than RADV** |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.68 / 4.68 / 4.68` (`7169.75`) | **`4.68 / 4.68 / 4.72`** (`7109–7170`) | `11.76 / 11.88 / 11.88` (`2824–2853`) | **`2.5×` faster than RADV** |
| `W5_SUSTAINED` (`us` / GFLOP/s) | `52.16 / 52.08 / 52.12` (`10293–10309`) | `52.04 / 52.08 / 52.14` (`10297–10317`) | `84.52 / 85.04 / 85.08` (`6310–6352`) | **`1.6×` faster than RADV** |
| `W3_GRAPHICS` GPU (`us`) | `166.88 / 165.98 / 166.72` | `164.80 / 165.20 / 166.74` | `185.98 / 187.00 / 186.52` | **`~10.6–11.7%` faster GPU than RADV** |
| `W4_RT_RAY_QUERY` `as_build_us` / GPU (`us`) | `399.8–444.1` / `1.72 / 1.76 / 1.72` | `403.9–417.6` / **`1.72 / 1.72 / 1.76`** (`9309–9526 Mrays/s`) | `1348.8–1418.3` / `4.16 / 4.28 / 4.24` (`3828–3938`) | **`2.41×–2.49×` faster traversal** |
| `W6_VRAM_BW` (`us` / GB/s / wall) | `328.08 / 328.12 / 327.92` (`613.58–613.95 GB/s`) | **`327.96 / 327.68 / 327.84`** (**`613.88–614.40 GB/s`**, wall `414.4–419.9`) | `332.36 / 334.90 / 335.48` (`600.12–605.75 GB/s`, wall `552.4–560.7`) | **Beats RADV (`+8–14 GB/s`, faster wall)** |
| `W7_MULTI_DRAW_1080P` (`us` / FPS) | `64.16 / 64.32 / 64.42` (`15523–15586`) | `64.40 / 64.22 / 64.52` (`15499–15572`) | `62.88 / 86.24 / 86.22` | Beats RADV Runs 2–3 (`~15.6k` GPU FPS) |
| `W8_RT_HEAVY` GPU (`us` / Mrays/s) | `11.40 / 11.44 / 11.42` (`22915–22995`) | **`11.48 / 11.48 / 11.48`** (`22835`) | `21.74 / 21.72 / 21.72` (`12058–12069`) | **`1.89×` faster than RADV** |
| **`W9_RT_PIPELINE` GPU (`us` / Mrays/s / wall)** | `249.60 / 250.00 / 249.68` (`1048.6–1050.3`, wall `307.7–335.5`) | **`11.68 / 11.60 / 11.64`** (**`22443.8–22598.6 Mrays/s`**, wall **`53.8–54.3`**, `200192/200192` hits) | `24.08 / 24.12 / 24.04` (`10868.3–10904.5`, wall `61.1–61.4`) | **`21.5×` speedup vs Arm 0; `2.06×–2.08×` faster than RADV** |

### 2.3 Wave 26 CTS (`1,015` Cumulative Cases) & Gates (`hostkey-r9700:/root/evidence/wave26-final`)

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| **`wave26-cts.txt` (165 cases)** | **`162 / 0 / 3`** (**`98.2%` total**, `100.0%` supported) | `125` non-overlapping `extended_dynamic_state` (`before_good_static`, `two_draws_static`, `three_draws_dynamic`, `after_pipelines`, `between_pipelines`, `two_draws_dynamic`) + `40` `synchronization2` (`basic.*` + `op.single_queue.barrier.*`); the 3 `NotSupported` are `multi_queue*` (single queue exposed) |
| Prior 11 CTS suites (850 cases) | **`746 / 0 / 104`** (`100.0%` supported) | `smoke` `6/6`, `memory` `1/1`, `wave10` `195/0/66`, `wave18-expanded` `141/0/18`, `wave20a` `47/0/6`, `wave20b` `28/0/1`, `wave21` `63/0/3`, `wave22` `48/0/2`, `wave23` `46/0/4`, `wave24` `46/0/4`, `wave25` `125/0/0`; `0` regressions |
| **Total CTS across 12 suites (1,015 cases)** | **`908 / 0 / 107`** (**`100.0%` supported**) | **Passed 1,000+ cumulative Vulkan 1.3 CTS cases with `0` failures** |
| `rdna4-direct-gate` / `rdna4-vulkan-rt-gate` / `loader_rdna4_vulkan13_rt_gate` | **`6 / 6`**, **`6 / 6`**, **`25 / 25`** | All direct, RT (`G5` TraceRays+SBT), and loader workloads PASS |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `vm_faults=0`, `hangs=0`, `cp_errors=0`, `ih_overflows=0`, `preempted for frees 8017 (failed 0)`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |
