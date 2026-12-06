# RDNA4 Vulkan 1.3 Delivery — Wave 11 (VRAM/GTT Heap Split, RADV Parity & Multi-Client Soak)

Status: As-built record of Wave 11 — final delivery wave on bare-metal AMD Radeon AI PRO R9700 (`1002:7551`, Navi 48 / `GFX1201`, 32 GiB GDDR6 VRAM).

## 1. VRAM vs System/GTT Memory Heap Split

### 1.1 Wire & Host Backend Routing (`aqueduct-gpu-host`)
- Added `Backend::buffer_create_checked_with_usage(id, size, memory_usage)` in `aqueduct-gpu-host/src/backend.rs` (default forwarding to `buffer_create_checked`).
- `Session::handle_mutating` (`OP_GPU_BUFFER_CREATE` in `aqueduct-gpu-host/src/session.rs`) forwards the backing memory region's `MemoryUsage` hint from `MemoryRecord.usage` to `buffer_create_checked_with_usage`.
- `Rdna4DirectBackend::buffer_create_checked_with_usage` (`aqueduct-gpu-host/src/tier3_rdna4/direct.rs`) allocates:
  - `MemoryUsage::Staging` -> `vm.alloc(alloc_size, 0)` (cached System/GTT wired `sys_pages` in `atrium_gpu_amd.ko`).
  - `MemoryUsage::BufferBacking` / `ImageBacking` / `Scanout` -> `vm.alloc(alloc_size, BO_VRAM | BO_CPU_ACCESS)` with `BO_VRAM` fallback (dedicated GDDR6 VRAM).

### 1.2 Discrete-GPU 2-Heap / 3-Type Model (`atrium-vk-icd`)
- When `full_graphics` (`CAPS_FULL_GRAPHICS`) is negotiated:
  - `vkGetPhysicalDeviceMemoryProperties` (`vkGetPhysicalDeviceMemoryProperties2`) advertises **2 heaps** and **3 memory types** (preserving strict Vulkan 1.3 subset ordering and index `0` compatibility for callers hardcoding `memoryTypeIndex = 0`):
    - **Heap 0**: 24 GiB (`VK_MEMORY_HEAP_DEVICE_LOCAL_BIT`) — dedicated VRAM.
    - **Heap 1**: 4 GiB (`flags = 0`) — System / GTT host memory.
    - **Type 0** (Heap 1): `HOST_VISIBLE | HOST_COHERENT` (`MemoryUsage::Staging`, System/GTT).
    - **Type 1** (Heap 0): `DEVICE_LOCAL` (`MemoryUsage::BufferBacking`, dedicated VRAM, zero client shadow allocation, `vkMapMemory` returns `VK_ERROR_MEMORY_MAP_FAILED = -5`, skipped during `flush_host_buffers_to_daemon` / `pull_mapped_ranges`).
    - **Type 2** (Heap 0): `DEVICE_LOCAL | HOST_VISIBLE | HOST_COHERENT` (`MemoryUsage::BufferBacking`, ReBAR CPU-visible VRAM).
  - `vkGetBufferMemoryRequirements`, `vkGetImageMemoryRequirements`, `vkGetDeviceBufferMemoryRequirements`, and `vkGetDeviceImageMemoryRequirements` report `memory_type_bits = 0b111` on `CAPS_FULL_GRAPHICS` (and preserve the single-heap `0b1` layout on Software / Tier-2 backends).

## 2. Paired Linux RADV vs FreeBSD 16 VFIO Atrium Benchmark (GPU Timestamps)

Both arms ran the exact same standard Vulkan 1.3 benchmark binary built from `atrium-vk-icd/examples/rdna4_perf_parity_bench.rs` via `ash` + `libvulkan.so.1`, using pure `DEVICE_LOCAL` VRAM working buffers/images (`memory_type_index = 1` on Atrium, `0` on RADV) and `HOST_VISIBLE | HOST_COHERENT` System/GTT staging (`memory_type_index = 0` on Atrium, `2` on RADV):

- **Host / GPU**: `hostkey-r9700` (`AMD Radeon AI PRO R9700`, `1002:7551`, Navi 48 / GFX12, `timestampPeriod = 10 ns` = 100 MHz GPU timestamp clock, `timestampValidBits = 64`).
- **Linux Arm**: Ubuntu `7.0.0-44-generic` x86\_64, native `amdgpu`, Mesa `26.3.1` RADV (`RADV GFX1201`, driver `0x06803001`), `--run-id 1..3`.
- **Atrium Arm**: FreeBSD `16.0-CURRENT` `amd64` (`ATRIUM-NODEBUG`) under Vaahana KVM (`--vfio 0000:03:00.0`), `atrium_gpu_amd.ko` (`gpu_wx=1`, `gfx_queues=1`), `aqueduct-gpu-host --transport broker --backend rdna4-direct`, Khronos `libvulkan.so.1` `v1.3.296` + `libatrium_vk_icd.so`, `--run-id 1..3`.
- **Evidence directory on `hostkey-r9700`**: `/root/evidence/wave11-20261206T113024Z/` (`radv-run{1,2,3}.log`, `atrium-run{1,2,3}.log`).

### 2.1 Verification & Timestamp Calibration Positive Control (`W1`)

Every run on both stacks passed:
- `HEAP_CHECK pure_device_local_map=VK_ERROR_MEMORY_MAP_FAILED PASS`
- `W1_CALIBRATION` (`65,536` threads running `K = 256` vs `K = 1024` runtime-UBO FMA loop iterations, `4x` ALU work):
  - **Mesa RADV** scaling ratios: `3.60x`, `3.64x`, `3.69x` (GPU `15.30->55.10`, `21.04->76.50`, `25.16->92.78` us).
  - **Atrium VFIO** scaling ratios: `3.88x`, `3.89x`, `3.82x` (GPU `69.02->267.96`, `120.12->467.36`, `122.36->467.40` us).
  - Positive scaling ~`3.6x`–`3.9x` confirms `timestampPeriod = 10 ns` measures real GFX12 shader execution ticks on both drivers.

### 2.2 Paired Performance Results (3 Controlled Runs per Arm)

| Workload & Metric | RADV Runs (1 / 2 / 3) | RADV Median | Atrium Runs (1 / 2 / 3) | Atrium Median | Ratio (Atrium / RADV) | Correctness Check |
|---|---:|---:|---:|---:|---:|---|
| **W2 Compute (1 MiB, 64 FMA/elem, 50 warm iters)** GPU time (us) | `5.84` / `7.64` / `8.92` | **`7.64`** | `25.48` / `39.50` / `41.56` | **`39.50`** | `5.17x` | `max_err = 0.000000` (Atrium), `<= 0.000003` (RADV) |
| W2 Compute GPU throughput (GFLOP/s) | `5745.6` / `4391.9` / `3761.7` | **`4391.9`** | `1316.9` / `849.5` / `807.4` | **`849.5`** | `0.19x` | 262,144 `f32` exact |
| W2 Compute wall submit+wait (us) | `34.6` / `40.9` / `44.2` | **`40.9`** | `75.0` / `98.9` / `102.3` | **`98.9`** | `2.42x` | (+`~35–60 us` Unix IPC round-trip) |
| W2 Compute cold pipeline compile (us) | `46.7` / `42.9` / `43.2` | **`43.2`** | `908.6` / `953.2` / `1005.3` | **`953.2`** | `22.1x` | |
| **W3 Graphics (512x512 RGBA8, 1024 tris, 50 warm)** GPU time (us) | `116.74` / `186.28` / `186.26` | **`186.26`** | `625.18` / `739.75` / `738.45` | **`738.45`** | `3.96x` | Corner `[16,24,32,255]`, center exact on all runs |
| W3 Graphics wall submit+wait (us) | `213.1` / `285.5` / `281.4` | **`281.4`** | `664.6` / `799.0` / `795.7` | **`795.7`** | `2.83x` | |
| W3 Graphics cold pipeline compile (us) | `104.3` / `78.3` / `75.1` | **`78.3`** | `939.6` / `1033.8` / `1093.8` | **`1033.8`** | `13.2x` | |
| **W4 Hardware RT (`VK_KHR_ray_query`, 128x128 rays, 30 warm)** GPU time (us) | `3.00` / `4.20` / `4.16` | **`4.16`** | `3.80` / `3.60` / `3.50` | **`3.60`** | **`0.87x`** | **`12544 / 12544` exact hits** on all 6 runs |
| W4 RT throughput (Mrays/s) | `5461.3` / `3901.0` / `3938.5` | **`3938.5`** | `4311.6` / `4551.1` / `4681.1` | **`4551.1`** | **`1.16x`** | |
| W4 RT wall submit+wait (us) | `33.9` / `39.0` / `118.4` | **`39.0`** | `71.5` / `71.4` / `80.3` | **`71.5`** | `1.83x` | |
| W4 RT AS build wall (BLAS+TLAS, us) | `1556.2` / `1236.7` / `10554.7` | **`1556.2`** | `1392.9` / `1666.8` / `1720.3` | **`1666.8`** | **`1.07x`** | |
| W4 RT cold pipeline compile (us) | `131.0` / `51.1` / `264.4` | **`131.0`** | `3851.7` / `3858.1` / `3848.8` | **`3851.7`** | `29.4x` | |

**Key Observations**:
1. **Hardware RT parity (`0.87x`–`1.07x`)**: On `VK_KHR_ray_query` traversal (`W4`, hardware `image_bvh8_intersect_ray` bound) and BLAS/TLAS construction (`1.67 ms` vs `1.56 ms`), bare-metal Atrium RDNA4 matches Mesa RADV (`3.50–3.80 us` GPU vs `3.00–4.20 us`).
2. **DPM ramp sensitivity**: Both RADV and Atrium run fast on Run 1 then warm into steady-state DPM behavior across Runs 2–3.
3. **Where Atrium trails RADV**: Pure ALU/raster shader codegen (`W2` ~`5.2x`, `W3` ~`4.0x` GPU time), cold SPIR-V -> RDNA4 compile latency (`~0.95–3.85 ms` vs RADV warm disk/ACO cache `~43–131 us`), and synchronous Unix socket submit+fence IPC overhead (`~35–60 us` per submit on W2/W4 wall clock).

## 3. Multi-Client Isolation Soak, Full Regression & Teardown Counters

In the same VFIO session (`/root/evidence/wave11-20261206T113024Z/`):

- **4-Client Concurrent Multi-VMID Soak** (`rdna4_perf_parity_bench --soak-client {0,1,2,3} --rounds 20`, interleaved compute + 512x512 graphics + RT ray query + GPU timestamps + VRAM/GTT heaps across 4 concurrent client sessions / VMIDs):
  - `soak-client0`..`soak-client3`: **4 / 4 `SOAK_PASS client={0,1,2,3} rounds=20 completed=100%`** (80 total multi-workload rounds, zero cross-client corruption, zero timeouts).
- **Direct & Loader Regression Gates**:
  - `rdna4-direct-gate` (`W1`–`W6`): **6 / 6 ALL PASS** (`gate-direct.log`).
  - `rdna4-vulkan-rt-gate` (`G1`–`G6`): **6 / 6 ALL PASS** (`gate-rt.log`).
  - `loader_rdna4_vulkan13_rt_gate` (`L1`–`L25`): **25 / 25 ALL PASS** (`gate-loader.log`).
- **Khronos VK-GL-CTS (`deqp-vk` `nullws` via Khronos `libvulkan.so.1`)**:
  - `dEQP-VK.api.smoke.*`: **6 / 6 (100.0%) PASS** (`cts-smoke.log`).
  - `dEQP-VK.info.memory_limits`: **1 / 1 (100.0%) PASS** (`cts-memory.log`).
- **`sysctl dev.atrium_gpu_amd.0.isolation`**:
  - Pre-run (`isolation-pre.log`): `bos=0, vms=0, ih_overflows=0, resets_blamed=0, cp_errors=0, vm_faults=0, hangs=0`.
  - Post-broker teardown (`isolation-post.log`): **`bos=0, vms=0, grants_live=0, ih_overflows=0, lockout_refused=0, resets_blamed=0, cp_errors=0, quota_refused=0, fences_failed=0, vm_faults=0, hangs=0, revokes=0, queue_refused=0`**. Kernel `dmesg` reported `queues lost to faults 0, hangs 0; preempted for frees 5877 (failed 0)`.
- **Host PCI restoration**: `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel` verified cleanly via `lspci -nnk -s 03:00`.
