# RDNA4 Vulkan 1.3 Performance & CTS Conformance (Wave 23)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 23 closes the `W8_RT_HEAVY` acceleration-structure build gap against Linux RADV (`718.7 us` warm median vs RADV `738–1003 us`) and accelerates hardware `IMAGE_BVH8_INTERSECT_RAY` traversal (`25.48 -> 24.36 us`, `10,288 -> 10,761 Mrays/s`) while expanding Vulkan 1.3 CTS coverage by 50 new cases (`extended_dynamic_state.cmd_buffer_start.*` + `synchronization2` single-queue copy/blit barriers). On bare-metal R9700 (`hostkey-r9700:/root/evidence/wave23-final`), cumulative CTS conformance reaches **`575 Pass / 0 Fail / 100 NotSupported`** across `675` cases (`100.0%` of all supported cases) with **`0` GPU VM faults**, **`0` hangs**, and **`0` regressions**.

---

## 1. Optimization Changes

### 1.1 CPU BVH8 & Leaf Packing Speedups (`atrium-rdna4-rt`)

Implemented in [`atrium-rdna4-rt/src/nodes.rs`](../../atrium-rdna4-rt/src/nodes.rs) and [`atrium-rdna4-rt/src/builder.rs`](../../atrium-rdna4-rt/src/builder.rs) (always enabled):

1. **O(1) word-level bitfield writes/reads (`Bits1024::write_bits`, `Bits1024::read_bits`):**
   - Replaced per-bit loop branching with direct `u64` word shifts/masks across at most two consecutive `u64` words.
2. **Single-pass bounds & allocation-free leaf packing (`builder.rs`, `nodes.rs`):**
   - Combined `range_bounds` and `centroid_bounds` in `build_sah_recursive` into a single pass (`range_and_centroid_bounds`) over triangle primitives.
   - Added `PrimitiveStructure::pack_uncompressed_pair` and `LeafPacked::Single` in `build_blas` to write uncompressed triangle pairs without heap `Vec` allocations per leaf node.

### 1.2 Traversal Compiler & Host Lazy Flush (`ATRIUM_RDNA4_WAVE23_RT_OPT`, default `1`)

Implemented in [`atrium-rdna4-compiler/src/lib.rs`](../../atrium-rdna4-compiler/src/lib.rs), [`isel.rs`](../../atrium-rdna4-compiler/src/isel.rs), [`rt.rs`](../../atrium-rdna4-compiler/src/rt.rs), [`aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs`](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs), and [`direct.rs`](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs), gated by `Options::rt_wave23_opt` / `ATRIUM_RDNA4_WAVE23_RT_OPT` (enabled by default; `=0` reverts compiler + lazy flush while keeping Wave 22 `ATRIUM_RDNA4_FAST_AS_BUILD=1` active):

1. **Bank-conflict-free SoA LDS BVH stack (`rt.rs`):**
   - Previously `tid * BVH_STACK_STRIDE_BYTES` (`tid * 128`) placed `depth 0` of every wave32 lane in LDS Bank 0, causing a 32-way bank conflict on every `DS_STORE_B32` / `DS_LOAD_B32`.
   - With `stack_soa` (`!f.ray_query_arrays.is_empty()` uses AoS), `stack_base_v = lds + (tid << 2)` and `push_bvh_stack_ex` / `pop_bvh_stack` step by `stack_step_bytes = wg_threads * 4`, spread across distinct LDS banks per lane (`256 B` stride for 64-thread workgroups) with identical total `lds_bytes`.
2. **Dead `RayQuery` VGPR & copy pruning (`RqUsedFields`, `compute_rq_used_fields`, `rt.rs`):**
   - Scans GIR `Op::RayQueryGet`, `Op::RayQueryGenerateIntersection`, and `Op::RayQueryConfirmIntersection` uses per `RayQuery` slot to prune unused `cand_*` / `comm_*` / `cur_*` VGPRs, zero-init moves, instance `GLOBAL_LOAD_B32` metadata loads (`0x3c`, `0x70`), procedural AABB waterfall loads, and triangle-hit ALU/copies (`cand_t` stays allocated for `ray_query_proceed` termination comparisons).
   - For visibility-only queries (`IntersectionType(committed=true)` + `ConfirmIntersection`, as in `W4`/`W8`), this removes >= 15 permanent VGPRs per shader.
3. **Box-only skip in `ray_query_proceed` (`rt.rs`):**
   - Emits `S_CMP_EQ_U32 [is_box, O::Exec]; S_CBRANCH_SCC1 l_after_tri` right after `l_after_box` so waves where every active lane hit a box node bypass triangle setup/testing cleanly.
   - Note: Kept the order-independent `and_lo`/`and_hi`/`and_all` child validity reduction for `bvh_out[1..=7]`; silicon testing showed GFX12 `IMAGE_BVH8_INTERSECT_RAY` (`wide_sort_en=1 | box_sort_enable=1 | sort_triangles_first=1`) can leave valid child pointers in `bvh_out[2..=7]` even when `bvh_out[1] == INVALID_NODE`.
4. **Lazy GPU shadow flush (`direct.rs`):**
   - Tracks `shadow_dirty_for_gpu` / `dirty_gpu_shadow_bufs` on `DirectBuffer` / `DirectState`.
   - When `FrameOp::CopyBuffer` mirrors contiguous bytes into a `BufferShadow` without GPU mutation, it defers `comp_blob.dma_copy` (eliminating the synchronous 64 B instance staging submit in `W4`/`W8` `as_build_us` when TLAS builds consume the instance buffer via CPU shadow).
   - Flushes dirty shadows (`flush_dirty_gpu_shadows` in `submit_frame` with `cs_partial_flush() + acquire_l1()` and `last_compute_state` reset; `flush_dirty_shadow_sync` in `read_buffer_range`/`write_buffer_range`; `dirty_gpu_shadow_bufs.retain` in `buffer_destroyed`) before any GPU shader, graphics render pass, non-mirrored copy/fill/update, or VRAM readback.

---

## 2. Verification

### 2.1 Host Unit Tests & Licence Audit

- `cd atrium-rdna4-rt && cargo test`: lib + `bvh8_oracle` (`wave23_bits1024_word_ops_roundtrip`, `wave23_fast_blas_512_roundtrip`) pass cleanly.
- `cd atrium-rdna4-compiler && cargo test`: all 16 test binaries pass with **0 failures** (includes `wave23_rt_soa_lds_stack_and_dead_rq_vgpr_pruning` verifying >= 15 VGPR reduction, equal `lds_bytes`, SoA `V_LSHLREV_B32` / `256` step, and full-field compilation/decode).
- `cd aqueduct-gpu-host && cargo test --lib -- shader_validator tier3_rdna4::`: **99 passed, 0 failed, 2 ignored**.
- `python3 scripts/licence-audit.py atrium-rdna4-rt atrium-rdna4-compiler aqueduct-gpu-host`: **`3 lockfiles, 164 crate versions, 0 failing, 0 not checked`**.

### 2.2 Bare-Metal R9700 VFIO Controlled A/B (`hostkey-r9700:/root/evidence/wave23-final`)

Tested on bare-metal AMD Radeon AI PRO R9700 (`0000:03:00.0`, `GFX1201`) under FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG` (`gpu_wx=1`, `gfx_queues=1`), pairing `ATRIUM_RDNA4_WAVE23_RT_OPT=0` (Arm 0, retaining `atrium-rdna4-rt` CPU BVH improvements) vs default `=1` (Arm 1) across Cold Run 0 and Warm Runs 1–3 (`--broaden`):

| Workload & Metric | Arm 0 (`WAVE23_RT_OPT=0`, Cold / Runs 1–3) | **Arm 1 (`WAVE23_RT_OPT=1`, Cold / Runs 1–3)** | Paired Linux RADV `auto` Runs 1–3 (Wave 18A baseline) | Arm 1 vs Arm 0 / RADV |
|---|---|---|---|---|
| `W1` delta (`1024 - 256` us) | `30.06` / `31.80` / `31.72` / `30.38` | `32.82` / `39.56` / `32.46` / `32.30` | `70.08–93.20` | **`2.2×–2.9×` faster than RADV** |
| `W2_COMPUTE` GPU (`us` / GFLOP/s) | `4.76` / `4.72–4.76` (`7049.3–7109.0`) | `4.76` / `4.76–4.80` (`6990.5–7049.3`) | `9.04–11.88` | **`1.9×–2.5×` faster than RADV** |
| `W5_SUSTAINED` (`us` / GFLOP/s) | `49.32` / `51.86–51.96` (`10332.4–10352.3`) | `52.00` / `51.92–52.00` (`10324.4–10340.4`) | `83.50–84.86` | **`1.6×` faster than RADV** |
| `W3_GRAPHICS` GPU (`us`) | `164.46` / `164.14–166.40` | `165.54` / `165.12–167.22` | `184.52–186.64` | **`~10–11%` faster GPU than RADV** |
| **`W4_RT_RAY_QUERY` `as_build_us`** | `440.7` / `521.2 / 586.4 / 439.7` (med `521.2`) | `421.0` / **`417.3 / 409.6 / 418.8`** (med **`417.3`**) | — | **`-20.0%` vs Arm 0 warm median** (`-7.0%` vs Wave 22 `448.9 us`); GPU `1.96–2.00 us` (`8192–8359 Mrays/s`, `2.1×` RADV) |
| `W6_VRAM_BW` (`us` / GB/s) | `342.44` / `344.06–344.72` (`584.0–585.2`) | `344.38` / `342.88–345.36` (`583.0–587.2`) | `332.24–335.18` (`601–606`) | `97%` of RADV DRAM BW; faster wall (`402.2–431.5` vs `554–563 us`) |
| `W7_MULTI_DRAW_1080P` (`us` / FPS) | `64.20` / `64.02–64.38` (`15532.8–15620.1`) | `64.40` / `64.22–64.28` (`15556.9–15571.5`) | `62.54 / 85.80 / 85.88` | Beats RADV Runs 2–3 (`>15.5k` GPU FPS) |
| **`W8_RT_HEAVY` `as_build_us`** | `723.1` / `720.7 / 825.3 / 725.3` (med `725.3`) | `744.3` / **`718.7 / 829.2 / 709.2`** (med **`718.7`**) | `738–1003` (`0.74–1.00 ms`) | **Beats RADV** (`718.7 us` warm median, `-31.5%` vs Wave 22 `1049.4 us`) |
| **`W8_RT_HEAVY` GPU (`us` / Mrays/s)** | `25.48` / `25.48 / 25.48 / 25.48` (`10288.23`) | **`24.36` / `24.36 / 24.36 / 24.46`** (`10761.25 / 10761.25 / 10717.25`) | `21.16–21.72` (`12069–12389`) | **`+4.6%` faster traversal** (`-1.12 us`, `87–89%` of RADV), `200192/200192` exact hits |

### 2.3 Wave 23 CTS & Zero-Regression Gates (`hostkey-r9700:/root/evidence/wave23-final`)

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| **`wave23-cts.txt` (50 cases)** | **`46 / 0 / 4`** (`92.0%` total, **`100.0%`** supported) | `pipeline.monolithic.extended_dynamic_state.cmd_buffer_start.*` **`30/30 PASS`**; `synchronization2.op.single_queue.barrier.*` (`write_copy_buffer_to_image_read_blit_image.*`, `write_copy_image_read_copy_image_to_buffer.*`, `write_copy_buffer_to_image_read_copy_image_to_buffer.*`) **`16/16` supported PASS** (`4` `NotSupported` on 1D `r32_uint` and `s8_uint`) |
| `wave22-cts.txt` (50 cases) | **`48 / 0 / 2`** (`100.0%` supported) | `0` regressions |
| `wave21-cts.txt` (66 cases) | **`63 / 0 / 3`** (`100.0%` supported) | `0` regressions |
| `wave20b-cts.txt` (29 cases) | **`28 / 0 / 1`** (`100.0%` supported) | `0` regressions |
| `wave20a-cts.txt` (53 cases) | **`47 / 0 / 6`** (`100.0%` supported) | `0` regressions |
| `wave18-expanded.txt` (159 cases) | **`141 / 0 / 18`** (`100.0%` supported) | `0` regressions |
| `wave10-subset.txt` (261 cases) | **`195 / 0 / 66`** (`100.0%` supported) | `0` regressions |
| `dEQP-VK.api.smoke.*` / `info.memory_limits` | **`6 / 6`**, **`1 / 1`** | `0` failed |
| **Total CTS across 9 suites (675 cases)** | **`575 / 0 / 100`** (**`100.0%`** supported) | Zero failures across all 9 suites |
| `rdna4-direct-gate` / `rdna4-vulkan-rt-gate` / `loader_rdna4_vulkan13_rt_gate` | **`6 / 6`**, **`6 / 6`**, **`25 / 25`** | All direct, RT, and loader workloads PASS |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `vm_faults=0`, `hangs=0`, `cp_errors=0`, `ih_overflows=0`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |
