# RDNA4 Vulkan 1.3 Delivery — Wave 12 (Compiler, GFX12 Tiling/Batching, ISA Cache & RADV Parity)

Status: As-built record of Wave 12 performance optimization passes on bare-metal AMD Radeon AI PRO R9700 (`1002:7551`, Navi 48 / `GFX1201`, 32 GiB GDDR6 VRAM) under FreeBSD 16 `amd64` Vaahana VFIO vs Linux Mesa `26.3.1` RADV.

## 1. Summary of Engineering Changes

### 1.1 GIR Optimization Passes (`atrium-gir`)
- **8x / 4x Counted Pure-ALU Loop Unroller (`atrium-gir/src/passes/unroll.rs`, `passes/mod.rs`)**: Splits single-exit `while (i < limit)` loops with pure arithmetic/ALU bodies and step `+1` into an unrolled main loop (`limit >= factor ? limit - (factor - 1) : 0`) followed by a `1x` remainder loop, using `factor = 8` for small bodies (`<= 6` ops, e.g. FMA throughput loops) and `factor = 4` for larger bodies (`7..=20` ops) while preserving IEEE floating-point order bit-for-bit.
- **IAdd Constant Reassociation (`atrium-gir/src/passes/fold.rs`)**: Reassociates `(IAdd (IAdd inner c1) c2)` into `(IAdd inner (c1 + c2))` to collapse chained loop induction increments.

### 1.2 RDNA4 Codegen & ISA Scheduling (`atrium-rdna4-compiler`)
- **Single-Use FMA Fusion (`src/isel.rs`)**: Fuses region-local single-use `FMul + FAdd / FSub` into `V_FMA_F32` (`neg = 0`, `0b100`, or `0b001`).
- **Rotated Bottom-Tested Uniform Scalar Loops (`src/isel.rs`)**: Matches uniform-exit loops in `Class::S`, lowers loop counters and `Op::Cmp` to `S_ADD_CO_U32` / `S_CMP_*_U32`, caches loop-invariant comparison operands in SGPRs pre-loop, emits a pre-loop zero-trip `S_CBRANCH_SCC0|SCC1` guard, and rotates single-condition headers to a bottom-tested `S_CBRANCH_SCC1` backedge (eliminating the unconditional `S_BRANCH`). Also preserves constant-bus legality across `valu_sdst`/`salu`/`sopc`.
- **Pre-Loop F32 Literal Hoisting (`src/isel.rs`)**: Hoists up to 8 non-inline loop-invariant `Ty::F32` literals into VGPRs outside top-level scalar loops.
- **Pipelined Fragment Interpolation (`src/mir.rs`, `src/isel.rs`, `src/emit.rs`)**: Batches all `V_INTERP_P10_F32` before all `V_INTERP_P2_F32`, sets `DS_PARAM_LOAD` `WAIT_VA_VDST = 15`, and when `<= 7` smooth/`noperspective` param loads occur without `ps_primitive_id`, replaces entry `S_WAIT_EXPCNT 0` with per-`P10` `WAIT_EXP = N - 1 - k` (`wait_exp: 3, 2, 1, 0` for RGBA).

### 1.3 Command Submission, Tiling & State Deduplication (`atrium-rdna4-cmd`, `aqueduct-gpu-host`, `atrium-vk-icd`)
- **`SW_MODE_64KB_2D` 1x Color Tiling (`graphics.rs`, `direct_wave_a.rs`, `direct.rs`, `atrium-vk-icd/src/lib.rs`)**: Enables GFX12 `DB_SW_MODE_64KB_2D` on 1x single-mip/single-layer 4 bpp color attachments `>= 64x64` (`> 64x64`), aligned to 64 KiB tiles (`128x128`), backed by GPU compute `detile_64kb_2d` / `retile_64kb_2d` kernels and full-surface `dma_fill` across image reads/writes/clears/`ClearAttachments` (`fill_target_layer_rect_bytes`) and `ResolveImage`.
- **Single-Queue GFX Batching & Primitive Batch Binning (`graphics.rs`, `direct.rs`)**: Tracks `trailing_gfx` and `deferred_ts` in `execute_wave_a_frame` so `dma_fill` pre-clears, render passes, and timestamps share GFX IBs without spurious `ENGINE_COMPUTE` <-> `ENGINE_GFX` ping-pongs; enables GFX12 `PA_SC_BINNER_CNTL_0` `BINNING_MODE = 0` (`BINNING_ALLOWED`).
- **Compute Dispatch SH State Deduplication (`atrium-rdna4-cmd/src/lib.rs`, `direct.rs`)**: Adds `emit_dispatch_direct_only` and tracks `(comp_blob.dw.len(), code_va, vgprs, user_sgprs, local_size, lds_bytes, scratch)` in `execute_wave_a_frame` so consecutive unchanged `FrameOp::Dispatch` launches emit only a 5-dword `DISPATCH_DIRECT` packet.
- **Zero-Map ICD Fast Submit (`atrium-vk-icd/src/lib.rs`)**: Uses `AtriumDevice::active_host_maps: AtomicUsize` to skip `host_allocs` mutex scans when zero buffers are currently host-mapped.

### 1.4 Capsicum-Safe Cross-Process Compiled-ISA Cache (`aqueduct-gpu-host`)
- **In-Memory + Atomic `*at()` Disk Cache (`src/tier3_rdna4/isa_cache.rs`, `direct.rs`)**: Keyed by SHA-256 of SPIR-V + pipeline specialization/vertex/FP16/SBT state, wired for compute, graphics VS/FS (+ FP16 variants), and RT uber pipelines. Bounded to 256 in-memory entries and 256 disk entries (<= 1 MiB each). Calls `isa_cache::init_dirfd()` before `enter_capsicum()` (`ATRIUM_GPU_CAPSICUM=1`) so workers in FreeBSD Capsicum capability mode persist and load `/tmp/atrium-rdna4-isa-cache/*.bin` via `openat`/`fstat`/`renameat`/`unlinkat` (`0o700` dir, `0o600` `O_CREAT|O_EXCL|O_NOFOLLOW`). Disabled cleanly with `ATRIUM_RDNA4_DISABLE_ISA_CACHE=1`.

## 2. Bare-Metal R9700 Benchmarks vs Linux Mesa 26.3.1 RADV

- **Host / GPU**: `hostkey-r9700` (`AMD Radeon AI PRO R9700`, `1002:7551`, `GFX1201`, `timestampPeriod = 10 ns`).
- **Linux Arm**: Ubuntu `7.0.0-44-generic`, native `amdgpu`, Mesa `26.3.1` RADV (`RADV GFX1201`), evidence `/root/evidence/wave12-20261206/radv-run{1,2,3}.log`.
- **Atrium Arm (Wave 12 Round 3)**: FreeBSD `16.0-CURRENT` `amd64` under Vaahana KVM (`--vfio 0000:03:00.0`), `atrium_gpu_amd.ko` (`gpu_wx=1`, `gfx_queues=1`), `aqueduct-gpu-host --transport broker --backend rdna4-direct`, Khronos `libvulkan.so.1` `v1.3.296`, evidence `/root/evidence/wave12-r3-20261206/guest-cmd.log`.
  - Cold Run 0 starts with an empty `/tmp/atrium-rdna4-isa-cache` directory; Runs 1–3 each spawn a fresh Capsicum-confined worker process reading the populated disk cache (`5` `.bin` entries verified).

### 2.1 GPU Clock & SMU Context (`W1_CALIBRATION`)

| Arm & Run | `W1` `gpu_256_us` | `W1` `gpu_1024_us` | `W1` `delta` (`1024 - 256`) | Scaling Ratio |
|---|---:|---:|---:|---:|
| **RADV Runs 1 / 2 / 3** | `15.10` / `20.94` / `25.46` | `53.84` / `74.88` / `93.86` | `38.74` / `53.94` / `68.40` | `3.57x` / `3.58x` / `3.69x` |
| **Atrium Wave 11 (baseline 1 / 2 / 3)** | `69.02` / `120.12` / `122.36` | `267.96` / `467.36` / `467.40` | `198.94` / `347.24` / `345.04` | `3.88x` / `3.89x` / `3.82x` |
| **Atrium Wave 12 R3 Run 0 (empty cache)** | **`29.00`** | **`89.68`** | **`60.68`** | `3.09x` |
| **Atrium Wave 12 R3 Runs 1 / 2 / 3** | `44.96` / `45.92` / `46.08` | `149.62` / `148.40` / `148.48` | `104.66` / `102.48` / `102.40` | `3.33x` / `3.23x` / `3.22x` |

Note on `atrium_gpu_amd` SMU clocks: `serial.log` shows telemetry samples during short-burst runs at `gfx 265–628 MHz, mem 193–414 MHz` (`15–24 W` of `300 W`) while GC toggles `AllowGfxOff`/`DisallowGfxOff`, explaining the ~`1.7x` clock ratio between Run 0 and Runs 1–3 (`60.68 us` vs `~102.5 us`) and between Atrium and native Linux RADV (`38.74 us` peak Run 1, `68.40 us` Run 3).

### 2.2 Paired Workload Results (Wave 11 vs Wave 12 Round 3 vs RADV)

| Workload & Metric | RADV Runs (1 / 2 / 3) | Atrium Wave 11 Median | Atrium W12 R3 Run 0 | Atrium W12 R3 Runs (1 / 2 / 3) | W11 -> W12 Speedup |
|---|---:|---:|---:|---:|---:|
| **W2 Compute (1 MiB, 64 FMA)** GPU time (us) | `5.76` / `7.68` / `9.04` | `39.50` | **`8.28`** | `14.68` / `14.60` / `14.68` | **4.77x** (Run 0), **2.69x** (Runs 1–3) |
| W2 Compute throughput (GFLOP/s) | `5825.4` / `4369.1` / `3711.8` | `849.5` | **`4052.5`** | `2285.7` / `2298.3` / `2285.7` | **+377%** (Run 0), **+169%** (warm) |
| W2 Clock-normalized (`W2 / W1_delta`) | `0.1487` / `0.1424` / `0.1322` | `0.114` | **`0.1365`** | `0.1403` / `0.1425` / `0.1434` | Beats RADV Runs 1–2 per clock |
| W2 Cross-process cold compile (us) | `49.6` / `42.2` / `41.9` | `953.2` | `1543.3` | **`439.7` / `442.6` / `494.9`** | **2.17x** (Capsicum disk cache) |
| W2 Same-process warm compile (us) | `0.9` / `0.9` / `0.8` | n/a | `1.9` | `1.4` / `1.6` / `2.0` | In-memory hit |
| **W5 Sustained Compute (16x dispatches)** GPU (us) | `52.58` / `85.48` / `83.50` | n/a | **`98.30`** | `169.68` / `169.60` / `169.68` | (`169.60` vs `173.62` pre-dedup) |
| W5 Sustained throughput (GFLOP/s) | `10210.6` / `6280.7` / `6429.6` | n/a | **`5461.6`** | `3164.0` / `3165.5` / `3164.0` | |
| W5 Sustained wall submit+wait (us) | `113.9` / `271.0` / `150.8` | n/a | **`191.3`** | `271.9` / `273.4` / `275.0` | **-26%** wall vs Round 2 (`259.3 / 343.3`) |
| **W3 Graphics (512x512 RGBA8, 1024 tris)** GPU (us) | `117.64` / `188.52` / `188.48` | `738.45` | **`234.56`** | `314.10` / `317.06` / `316.72` | **3.15x** (Run 0), **2.33x** (Runs 1–3) |
| W3 Graphics wall submit+wait (us) | `207.1` / `306.9` / `256.5` | `795.7` | **`328.1`** | `423.1` / `424.0` / `423.0` | **2.43x** (Run 0), **1.88x** (warm) |
| W3 Cross-process cold compile (us) | `76.0` / `80.9` / `80.0` | `1033.8` | `1080.1` | **`538.7` / `600.2` / `546.2`** | **1.92x** |
| W3 Same-process warm compile (us) | `17.0` / `18.0` / `17.0` | n/a | **`4.7`** | **`4.5` / `4.6` / `4.6`** | **3.7–3.9x faster than RADV** |
| **W4 Hardware RT (`ray_query`, 128x128)** GPU (us) | `3.00` / `4.24` / `4.24` | `3.60` | **`3.36`** | **`3.42` / `3.42` / `3.42`** | **1.07x**; **beats RADV Runs 2–3 by 19.3%** |
| W4 RT throughput (Mrays/s) | `5461.3` / `3864.2` / `3864.2` | `4551.1` | **`4876.2`** | **`4790.6` / `4790.6` / `4790.6`** | **`12544/12544` hits on all runs** |
| W4 Cross-process cold compile (us) | `49.9` / `49.2` / `51.4` | `3851.7` | `3973.5` | **`412.3` / `429.6` / `402.1`** | **9.6x** cross-process speedup |
| W4 Same-process warm compile (us) | `0.9` / `1.1` / `1.1` | n/a | `1.9` | `1.7` / `1.5` / `1.5` | In-memory hit |

Round 1 and Round 2 intermediate runs are preserved on `hostkey-r9700` under `/root/evidence/wave12-20261206/` and `/root/evidence/wave12-r2-20261206/` (Round 2 caught a `ClearAttachments` bug on `SW_MODE_64KB_2D` targets in `fill_target_layer_rect_bytes`, a `WGP_MODE|FWD_PROGRESS` compute regression, and Capsicum `ECAPMODE` on ambient cache opens — all resolved and re-verified in Round 3).

## 3. Correctness, Soak, CTS, Isolation & Licensing

Verified in Round 3 (`/root/evidence/wave12-r3-20261206/guest-cmd.log`) plus local host suites:
- **4-Client Concurrent Multi-VMID Soak** (`rdna4_perf_parity_bench --soak-client {0,1,2,3} --rounds 20`): **4 / 4 `SOAK_PASS`** (`completed=100%`).
- **Direct & Loader Regression Gates**: `rdna4-direct-gate` `W1..W6` **6/6 PASS**; `rdna4-vulkan-rt-gate` `G1..G6` **6/6 PASS**; `loader_rdna4_vulkan13_rt_gate` `L1..L25` **25/25 PASS**.
- **Khronos VK-GL-CTS (`deqp-vk`)**: `dEQP-VK.api.smoke.*` **6/6 (100.0%) PASS**; `dEQP-VK.info.memory_limits` **1/1 PASS**.
- **Isolation & Teardown (`sysctl dev.atrium_gpu_amd.0.isolation`)**: Post-broker `bos=0, vms=0, ih_overflows=0, cp_errors=0, vm_faults=0, hangs=0, fences_failed=0`; kernel `dmesg`: `queues lost to faults 0, hangs 0; preempted for frees 5952 (failed 0)`; host PCI cleanly restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).
- **Host Suites & Cross-Checks**: `atrium-gir` (0 failed), `atrium-spv-frontend` (0 failed), `atrium-rdna4-compiler` (0 failed), `atrium-rdna4-cmd` (37 lib + 8 `dispatch`), `atrium-vk-icd` (73 lib + 33 `end_to_end`), `aqueduct-gpu-host` (non-MoltenVK lib + all integration suites), and `cargo check --target aarch64-unknown-freebsd` (`aqueduct-gpu-host`, `atrium-vk-icd`) all passed.
- **Licence Audit (`python3 scripts/licence-audit.py atrium-gir atrium-rdna4-compiler atrium-rdna4-cmd aqueduct-gpu-host atrium-vk-icd`)**: **5 lockfiles, 219 crate versions, 0 failing, 0 not checked**.
