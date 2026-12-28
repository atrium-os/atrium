# Cleanroom Atrium Graphics & Compute Stack

**Status:** draft architecture & roadmap for review (2026-12-28). No code changed yet.
**Scope:** Atrium's primary native 2D graphics, 3D retained graphics (`fresco-3d` / Ludus), pure GPU compute (`atrium-compute`), kernel GPU front-end (`atrium-gpu-fe`), unified control-plane broker (`gpu-brokerd`), compiler (`atrium-gir` / machine backends), and OS federations.

**Companions:**
- Retained graphics & engine: [`../spec/ludus.md`](../spec/ludus.md), [`../spec/fresco-rendering-stack.md`](../spec/fresco-rendering-stack.md), [`../spec/fresco-video.md`](../spec/fresco-video.md), [`../spec/fenestra.md`](../spec/fenestra.md)
- GPU ABI, driver & security: [`../spec/atrium-gpu-abi-v2.md`](../spec/atrium-gpu-abi-v2.md), [`../spec/atrium-gpu-driver-architecture.md`](../spec/atrium-gpu-driver-architecture.md), [`../spec/gpu-security-model.md`](../spec/gpu-security-model.md), [`../spec/atrium-gpu-bo-export.md`](../spec/atrium-gpu-bo-export.md), [`rdna2-shared-gfx-queue.md`](rdna2-shared-gfx-queue.md), [`igpu-frame-readback.md`](igpu-frame-readback.md)
- Compiler & Vulkan compat: [`../spec/atrium-gpu-ir.md`](../spec/atrium-gpu-ir.md), [`../spec/atrium-vulkan-delivery-plan.md`](../spec/atrium-vulkan-delivery-plan.md)
- Display & federations: [`../spec/atrium-display-architecture.md`](../spec/atrium-display-architecture.md), [`../spec/gpu-placement.md`](../spec/gpu-placement.md), [`../spec/gpu-arbitration.md`](../spec/gpu-arbitration.md), [`../spec/gpu-power-management.md`](../spec/gpu-power-management.md), [`../spec/atrium-scheduler-federation.md`](../spec/atrium-scheduler-federation.md), [`../spec/atrium-memory-pressure.md`](../spec/atrium-memory-pressure.md), [`../spec/game-mode.md`](../spec/game-mode.md)

---

## 0. Executive summary & core direction

Atrium's 2D desktop (`fresco-compute`) already bypassed Vulkan completely on native hardware: a 152-line `Arch`/`Stream` trait drives `atrium-gir` → `atrium-rdna4-compiler` → PM4 directly over `'A'` ABI v2.1. By contrast, Atrium's native 3D path (Ludus) still routes a clean retained scene graph through **~74k LOC of Vulkan translation** (`ludus-render/src/vulkan.rs` → Khronos loader → `atrium-vk-icd` [44k LOC] → Unix socket `FrameOp`s → `aqueduct-gpu-direct-worker` [27k LOC]) to reach a kernel driver, compiler, and PM4 command builder that **Atrium itself already wrote**.

At the same time, auditing the lower GPU backend shows that [`atrium-gpu-abi-v2.md`](../spec/atrium-gpu-abi-v2.md) was originally designed as a BSD-native **Mesa `winsys` / Vulkan ABI** modeled on Intel Xe and Asahi v2 POD-blob submission. That inherited model left split GPU control planes (`frescod` vs. `aqueduct-gpu-host`), drifted RDNA2 vs. RDNA4 kernel front-ends, untrusted opaque PM4 assumptions, missing Atrium-native primitives (`BO_SEAL`, CWSR yield, GPU timestamps, unified memory federation), and lowest-common-denominator Vulkan 1.0 constraints on Ludus (CPU draw loops, 26+ forward pipeline permutations, 112–126 VGPR fragment shaders, 560 ms startup compile stalls).

This document proposes a **cleanroom Atrium-first primary graphics & compute stack** with four governing decisions:

1. **Native retained Atrium graphics & compute becomes the primary stack; Vulkan becomes strictly a compatibility layer.** Native 2D (`fresco-compute`), native 3D (`fresco-3d` / Ludus), compute+RT visualizers, and pure compute (`atrium-compute`: AI inference, CFD, scientific/DSP) share one cleanroom Vulkan-free substrate directly over Atrium's `'A'` ABI. `atrium-vk-icd` + `aqueduct-gpu-direct-worker` remain cleanly isolated as a Road 2 compatibility sidecar (an ordinary minted client of the GPU broker) for external engines (Godot, Unreal, Peregrinus).
2. **Unified Compute + RT Core with a Minimal Fixed-Function Visibility Rasterizer (Option 2).** Every GPU still executes ISA shaders and command packets in silicon; "fully retained" means the scene database and simulation grids live permanently in GPU memory, mutated by a compact edit ring and executed by a fixed, scene-size-independent (`O(1)`) GPU-driven graph.
   - 2D desktop, pure compute (AI/CFD), and compute+RT workloads run **100% on compute + hardware RT queues** with zero raster pipelines.
   - Native 3D games (`fresco-3d`) share that exact core plus **~5–6 fixed raster states** (visibility buffer + shadow depth + water/blend) so titles scale seamlessly from 2-CU integrated GPUs up to discrete RT-capable GPUs with zero material pipeline explosion.
3. **Strict Atrium philosophy end to end.** Zero GPU fds in app jails; zero untrusted client PM4 on the native path; one minimal privileged GPU authority (`gpu-brokerd`); one shared Rust kernel front-end (`atrium-gpu-fe`) across GPU families; hardware descriptor bounds + VMID + W^X + CWSR + LeftoverLocals isolation; permissive-only core; no arbitrary vendor host `.so`/`dlopen` plugins.
4. **Contract-first execution order (not waterfall).** Lock the tiny Stage 0 contracts, run a **Stage 1 non-Vulkan retained 3D spike on the existing RDNA2 driver first** to measure real silicon performance against Ludus's 22.3 ms Vulkan baseline, and use those hard measurements to drive **Stage 2 backend/driver/broker/federation consolidation**.

---

## 1. Unified architecture

```text
  Untrusted App Jails (NO GPU fd, NO shader compiler, NO PM4, NO Vulkan on native road)
  ┌─────────────────────┐  ┌──────────────────────────┐  ┌─────────────────────────┐
  │ 2D Pergola Apps     │  │ Native 3D Games / World  │  │ Pure Compute Apps       │
  │ (CLASS_DISPLAY)     │  │ Simulators (ludus-scene) │  │ (atrium-compute: AI/CFD)│
  └──────────┬──────────┘  └─────────────┬────────────┘  └────────────┬────────────┘
             │ Aqueduct                  │ Aqueduct + sealed shm      │ Aqueduct + sealed shm
             │                           │ edit/streaming rings       │ data rings
             ▼                           ▼                            ▼
  ┌─────────────────────┐  ┌──────────────────────────┐  ┌─────────────────────────┐
  │ frescod (CRITICAL)  │  │ fresco-3d worker jail    │  │ atrium-compute worker   │
  │ • 2D fresco-compute │◄─┤   (1 per app/generation) │◄─┤   (1 per job/app)       │
  │ • Display lease     │  │ • GPU scene DB + edit    │  │ • Retained ComputeGraph │
  │ • Direct scanout &  │  │   ring + f64 Anchors     │  │ • BO_SEAL CAS weights   │
  │   overlays          │  │ • ~5–6 vis/shadow states │  │ • LONG_RUNNING + CWSR   │
  │ • Never blocks on   │  │ • Tile compute shading + │  │ • Zero-copy share_fd    │
  │   client fences     │  │   GIR custom shaders     │  │   live viz to fresco-3d │
  │                     │  │ • Inline BVH8 RT (RDNA4+)│  └────────────┬────────────┘
  └──────────┬──────────┘  │ • ComputeGraph FSI/sims  │               │
             │             │ • Read-only share_fd out │               │
             │             └─────────────┬────────────┘               │
             │                           │                            │
             │     [Road 2 Sidecar: atrium-vk-icd → aqueduct-gpu-direct-worker]
             │                           │            │               │
             └───────────────────────────┼────────────┼───────────────┘
                                         ▼            ▼
  ┌─────────────────────────────────────────────────────────────────────────────────┐
  │                 Shared Cleanroom Userspace Substrate (Rust)                     │
  │  • atrium-gir (SSA + regions + subgroups + CoopMatMulAdd/f16/bf16/fp8/f64 + RT  │
  │    + GIR linking + wave32 CPU interpreter)                                      │
  │  • AOT compilers (atrium-rdna4-compiler [RDNA2/4], future atrium-xe-compiler)   │
  │  • Native HAL (ComputeArch + Gpu3dArch, TBDR-clean logical passes)              │
  │  • GPU BVH8 BLAS/TLAS async builder + refit, slab arenas, auto-barrier planner  │
  └──────────────────────────────────────┬──────────────────────────────────────────┘
                                         │ minted device_fd ('A' ABI v3, Capsicum-clean)
  ┌──────────────────────────────────────▼──────────────────────────────────────────┐
  │       gpu-brokerd (control plane ONLY — holds /dev/atrium-gpu*ctl)              │
  │  • Portcullis Doors minting (jail_id + owner_uid + quotas)                      │
  │  • GPU placement, multi-GPU pooling, live relocation                            │
  │  • Federations: Moderamen Focus Lease, memfed unified RAM/VRAM, energy surface  │
  │  • Never parses scenes, never compiles shaders, never runs Vulkan               │
  └──────────────────────────────────────┬──────────────────────────────────────────┘
                                         ▼
  ┌─────────────────────────────────────────────────────────────────────────────────┐
  │   Kernel: unified atrium-gpu-fe (Rust) + per-vendor HW backends + Display 3.x   │
  │   • /dev/atrium-gpuNctl, minted device_fd, vm_fd, bo_fd, queue_fd, syncobj_fd   │
  │   • BO_SEAL, ShareFile (same & cross-device), MapFile, GPU W^X, VRAM scrub      │
  │   • Engines: GFX, MEC Compute (CWSR + LONG_RUNNING), typed COPY (SDMA),         │
  │              typed VIDEO_DEC / VIDEO_ENC (VCN)                                  │
  │   • /dev/atrium-displayN: atomic multi-plane, VRR, 10-bit HDR, YUV overlays     │
  └─────────────────────────────────────────────────────────────────────────────────┘
```

### Explicit non-goals

- **Deleting Road 2 (Vulkan compatibility):** External engines (Godot, Unreal) and foreign binaries (Peregrinus) still require `atrium-vk-icd`. We decouple native Atrium from it, not break it.
- **CUDA binary compatibility or porting Linux ROCm/KFD:** Proprietary NVIDIA libraries (`cuBLAS`/`cuDNN`/`NCCL`) and Linux `/dev/kfd` HSA stacks are out of scope. Native `atrium-compute` + curated permissive kernels + framework backends (`ggml`, ONNX Runtime, Burn/Candle) + offline SPIR-V/HIP kernel compilation replace them.
- **Inventing a new shading language:** Slang/GLSL → SPIR-V (or declarative Material Node Graphs) remains the authoring frontend feeding `atrium-gir`. Dropping the Vulkan runtime API does not discard standard offline shader tooling.
- **Splitting one 3D raster frame across an asymmetric 2-CU iGPU and 64-CU dGPU:** Hybrid offloading operates strictly at the compositor/VCN/eligible-sub-DAG level (§7).

---

## 2. Kernel ABI & driver clean-rooming (`atrium-gpu-fe` & `'A'` ABI v3)

### 2.1 Fixing the Mesa/Xe/Asahi legacy in the current backend

Today [`atrium-gpu-amd/`](../../atrium-gpu-amd/) carries ~38k LOC split across two drifted implementations (`rs/` for RDNA4, `rdna2/fe/` for RDNA2) and two divergent ABI headers (`include/atrium/gpu_abi_v2.h` vs. `atrium-gpu-amd/atrium_gpu_amd_abi.h`). RDNA2 has `FEAT_RESET_CHARGED`, `FEAT_ACCOUNT_PER_JAIL`, `FEAT_CACHE_ISOLATED`, `BO_EXPORT_MAP`, read-only `BO_IMPORT_SHARE`, `COPY` queues, and the LeftoverLocals cleaner — which RDNA4 partially lacks. Conversely, RDNA4 has `SCHED_V2`, `RESP_LEASE`, `VRAM_EVICT`, `POWERGATE`, `USER_MODE`, and `BIND_EXEC` — all returning `EOPNOTSUPP` on RDNA2.

Clean-rooming applies four structural fixes:

1. **One shared Rust kernel front-end crate (`atrium-gpu-fe`) + one canonical `'A'` ABI header.**
   - Retiring ABI v2 Principle 1's "zero shared kernel code" for *Atrium's own* drivers eliminates security drift: `control_fd`, minted `device_fd`, `vm_fd`, `bo_fd`, `queue_fd`, device-neutral `syncobj_fd`, `ShareFile`, `MapFile`, quota accounting, deferred frees, ioctl validation, and kqueue wiring are implemented **once** in `atrium-gpu-fe` over a minimal hardware backend trait (`amd-rdna4`, `amd-rdna2`, future `intel-xe2`, `gpusim`).
   - Retire legacy `'A',0..28` numbers once migrated; standardize on one canonical header (`include/atrium/gpu_abi_v3.h`).
2. **Native path eliminates untrusted PM4.**
   - Copy (`COPY`/SDMA) and media (`VIDEO_DEC`/`VIDEO_ENC`) queues accept only **typed kernel-validated job structs**; the kernel writes the hardware packets.
   - For native 2D, 3D, and compute, only system-signed Atrium workers (`frescod`, `fresco-3d`, `atrium-compute`) hold minted `device_fd`s and build PM4 packets; untrusted app code never generates PM4 or graphics register state.
   - Opaque PM4 `QUEUE_SUBMIT` remains available to minted system workers and the isolated Road 2 Vulkan executor, bounded by VMID, unprivileged queues, register protection, and the watchdog.
3. **Uniform isolation parity (required for `production` attestation on every GPU family):**
   - **Mandatory GPU W^X:** `BIND_EXEC` allowed *only* with `BIND_READONLY`; writable data BOs and writeback/EOP pages are never executable on silicon ([`gpu-security-model.md` §7.2](../spec/gpu-security-model.md#L203-L224)).
   - **LeftoverLocals isolation on all GPUs:**
     - Small iGPUs (e.g., 2-CU `gfx1036`): serialized per-jail turns + kernel cleaner shader (`rdna2_clean.c`) between accounts + `rdna2-vgq` permanent virtual GFX ring with clean switch sequence and resolved `gfxoff=1` fence drop.
     - Discrete GPUs (e.g., 64-CU R9700): either **spatial CU-mask partitioning** (dedicated compositor CUs + disjoint tenant CU partitions + cleaner on partition reassignment) or serialized tenant turns + cleaner, **proven on silicon by `si_leftover`**.
   - **Full feature parity:** `FEAT_ACCOUNT_PER_JAIL`, `FEAT_RESET_CHARGED`, `FEAT_CACHE_ISOLATED`, VRAM zero-scrubbing in VMID 0, and read-only `BO_IMPORT_SHARE` enforced identically on RDNA2 and RDNA4.
4. **Retire Vulkan leakage from the kernel ABI:**
   - Remove `ATRIUM_GPU_CAP_VULKAN_EXTENSIONS` from `QUERY_CAPS` and add **`ATRIUM_GPU_CAP_HW_COMPUTE`** (§8.1).

### 2.2 Required `'A'` ABI v3 primitives (delta over current v2.3)

| Primitive | Purpose | Status today |
|---|---|---|
| `BO_SEAL` (immutable read-only BO) | Zero-copy sharing of Tessera CAS meshes/textures and multi-GB AI model weights across VMIDs (`BIND_READONLY`, single VRAM copy) | Spec'd (§5.13), `EOPNOTSUPP` on RDNA2, unbuilt on RDNA4 |
| Cross-device System-RAM `BO_IMPORT_SHARE` | Multi-GPU output/tensor sharing (iGPU ↔ dGPU, dGPU ↔ dGPU) without `EXDEV`; optional P2P VRAM DMA on workstations | Returns `EXDEV` across devices |
| Device-neutral `syncobj_fd` | Explicit GPU0 → GPU1 timeline wait/signal in `atrium-gpu-fe` without CPU polling | Per-driver instance |
| Multi-GB BOs + slab arenas | Support 2+ GB terrain/texture atlases, 16–24 GB AI weights, and 6,700+ BLASes pooled in slab BOs (lift 64 MiB/256 MiB/4096-object prototype limits) | Prototype limits in F6/ICD/broker |
| `COPY` (SDMA) queue on RDNA4 | Fast async asset streaming, model loading, and cross-device staging copies | Done on RDNA2; missing on RDNA4 |
| `VIDEO_DEC` / `VIDEO_ENC` typed queues | Hardware VCN decode/encode (AV1/VP9 first) with kernel-written ring packets inside the decoder/encoder jail's VMID | New |
| CWSR + `LONG_RUNNING` + shader-yield IRQ | Wave-boundary preemption, long AI/CFD runs exempt from 5 s watchdog (bounded by heartbeat + low priority), and Stage 2 resident scene kernel sleep (`s_sendmsg(MSG_INTERRUPT)` → suspend → GfxOff → doorbell wake) | Save-area/MQD plumbing compiled out; yield IRQ new |
| Capability-scoped `USER_MODE` doorbells | Zero-syscall submission for minted system workers (`ALLOW_USER_QUEUES`) | Locked to host root (`PRIV_DRIVER`) |
| Hardware GPU timestamps + `PERF_OPEN` | Per-pass `FrameToken::timings()` for DRS, heterogeneous scheduler, and Artifex profiler | `timestampValidBits = 0` today |
| `QUERY_TELEMETRY` ioctl + per-jail GPU busy time | Fd-scoped read-only power/thermal/clock/throttle/busy telemetry for `gpu-brokerd` and Energy Router | Sysctl-only on RDNA4; missing ioctl |
| `SCHED_V2`, `RESP_LEASE`, `VRAM_EVICT` parity | Uniform priority/weight/deadline/clock-floor/eviction control across RDNA2 and RDNA4 | RDNA4 only (`EOPNOTSUPP` on RDNA2) |

---

## 3. Single control plane (`gpu-brokerd`) & OS federations

### 3.1 Consolidating the split GPU control plane

Today GPU authority is split across two daemons: `frescod` (`_frescod`, ruleset 23) holds `/dev/atrium-gpu0` + `/dev/atrium-gpu0sched` (`SCHED_V2`/`RESP_LEASE`/`VRAM_EVICT`), while `aqueduct-gpu-host` (`_aqueduct-gpu`, ruleset 38) holds `/dev/atrium-gpu0ctl` and Portcullis Doors.

Under strict Atrium privilege separation (*one small daemon, one job*):

- **`gpu-brokerd`** (non-root `_gpu-broker`, pinned devfs ruleset showing `/dev/atrium-gpu*ctl` only):
  - Sole holder of control-plane authority across all GPUs on the machine.
  - Subscribes to Portcullis `Request::Doors`, mints per-jail `device_fd`s (`CLIENT_OPEN`) carrying `(jail_id, owner_uid, quota, sched_weight, flags)`, enforces global memory admission, runs GPU placement & multi-GPU pooling, and receives `moderamend` Focus Leases and `memfed` pressure signals.
  - **Never** parses 2D/3D scenes, never compiles shaders, never holds a display lease, never runs Vulkan.
- **Minted system workers (all ordinary clients of `gpu-brokerd`):**
  - `frescod`: `ATRIUM_GPU_PRIORITY_CRITICAL` minted `device_fd` + exclusive `/dev/atrium-display*` lease.
  - `fresco-3d` (1 jail per app/generation): `HIGH`/`NORMAL` minted `device_fd` charged to the game's `(jail_id, owner_uid)`.
  - `atrium-compute` (1 jail per app/job): `NORMAL`/`LOW` (+ `LONG_RUNNING`) minted `device_fd`.
  - `aqueduct-gpu-direct-worker` (Road 2 Vulkan compat): `NORMAL`/`LOW` minted `device_fd`.

### 3.2 Closing all four OS federations ("coordinated, not coupled")

Every federation obeys [`game-mode.md` Invariant #1](../spec/game-mode.md#L28) and [`gpu-power-management.md` Rule A3.8](../spec/gpu-power-management.md#L69-L72): slow, one-directional intent (posture, Focus Lease, memory tier, energy budget) flows downward; read-only telemetry flows upward; **never** cross-daemon feedback loops poking clocks from userspace frame stats.

1. **Power / Energy Federation:** `moderamend` sends Focus Leases directly to `gpu-brokerd`, which uniformly applies `SCHED_V2` priorities/weights, `RESP_LEASE` (5–10 s auto-expiring cdevpriv TTL), and `VRAM_EVICT` across all GPU workers. `gpu-brokerd` publishes slow read-only SMU telemetry (`QUERY_TELEMETRY`) upward to the Energy Router and posture policy.
2. **Memory Federation (`memfed` / `memoryd`):**
   - *Unified memory / System-heap BOs (APUs & GTT):* `gpu-brokerd` reports per-jail pinned `system_bytes` into `memfed` so unified physical RAM is budgeted **once** (closing today's blind spot where pinned GPU System BOs are invisible to `memfed`/`memoryd`).
   - *Discrete VRAM:* `gpu-brokerd` applies [`atrium-memory-pressure.md` §3](../spec/atrium-memory-pressure.md#L90-L114)'s exact `{ min, current, reclaimable }` ladder to VRAM:
     1. **Tier 1 (Cooperative `TRIM`):** notify `fresco-3d` / `atrium-compute` to evict cold streamed meshlet/mip pages or idle AI weights.
     2. **Tier 2 (`VRAM_EVICT`):** MES-suspend occluded `LOW`-priority contexts and migrate non-pinned VRAM BOs to System RAM.
     3. **Tier 3 (`EDQUOT`):** refuse over-quota allocations cleanly without poisoning live siblings.
3. **Scheduler Federation (`SCHED_LAMINAR` + `SCHED_V2`):** `frescod` stamps real vblank deadlines (`deadline_ns`) via `gpu-brokerd`; CWSR bounds worst-case compositor preemption wait under heavy compute; `frescod` never blocks on any client fence (`SYNCOBJ_QUERY` only).
4. **Storage & Batch Shielding (`opifexd`):** Background multi-ISA AOT shader compilation ([`gpu-placement.md` §7](../spec/gpu-placement.md#L347-L392)) subscribes to `moderamend-status.sock` and pauses automatically during active Focus Leases or on battery/`powersave`.

---

## 4. Compiler & vendor-neutral native HAL (`atrium-gir`, `atrium-rdna4-compiler`, `Gpu3dArch`)

### 4.1 `atrium-gir` upgrades

[`atrium-gir`](../../atrium-gir/) already provides SSA, structured regions, uniformity analysis, subgroup ops, and a wave32 CPU interpreter. Four additions make it serve 2D, 3D, RT, AI, and CFD uniformly:

1. **Native AI & scientific numerics:** Stop widening `F16` to `F32` in [`atrium-gir/src/build.rs:969`](../../atrium-gir/src/build.rs#L969); add native packed `f16x2`, `bf16`, `fp8`, `int8`/`int4` dot products, vendor-neutral **`Op::CoopMatMulAdd`** (lowering to RDNA4 `WMMA` / Intel Xe2 `DPAS`), and verified `f64` codegen for scientific CFD.
2. **GIR-level shader linking:** Generalize [`atrium-rdna4-compiler/src/rt.rs`](../../atrium-rdna4-compiler/src/rt.rs)'s `link_rt_uber_gir` into a standard `atrium-gir` pass that links validated standalone user shader functions (materials, deformers, post-process) directly into system compute wrapper IR, optimizing across the call boundary with zero source text splicing.
3. **Bounded resource handles for user code:** User-supplied GIR kernels never receive raw unchecked 64-bit pointers; they access `Buffer(slot)` and `Grid(slot)` lowered to hardware bounds-checked descriptors (`SQ_BUF_RSRC` / `SQ_IMG_RSRC` on AMD, surface states on Intel Xe, length-checked descriptors on AGX). Trusted system shaders may use direct 64-bit root table VAs in user SGPRs (`s[0:1]`).
4. **Per-kernel precision & fast-math metadata:** Per-kernel `-ffast-math` flag carried in the kernel manifest (never device-global), preserving bit-exact determinism for physics/QA kernels while allowing aggressive math on shading/post passes.

### 4.2 AOT machine compiler upgrades (`atrium-rdna4-compiler`)

- **Occupancy-aware register allocation & offline list scheduling:** Replace the bring-up first-fit linear scan ([`regalloc.rs`](../../atrium-rdna4-compiler/src/regalloc.rs)) with liveness-driven VGPR/SGPR allocation and aggressive scalarization of uniform values (directly targeting the 112–126 VGPR pressure measured in [`ludus.md` §9.31](../spec/ludus.md#L3305-L3314)).
- **Binary archives at install time:** Opifex compiles system shaders and signed app bundles ahead of time for every proven GPU ISA on the machine, storing AOT binary archives keyed by `(ir_hash, target_isa, compiler_version)` in per-app root/executor-owned directories (never app-writable, per [`gpu-placement.md` §7](../spec/gpu-placement.md#L375-L389)). Warm launches compile **zero** shaders.
- **Full non-opaque RT query lowering:** Complete and verify candidate-loop `ray_query_proceed` + `CommitNonOpaqueTriangleHit` in `rt.rs` alongside hardware `IMAGE_BVH8_INTERSECT_RAY`.

### 4.3 Vendor-neutral native HAL (`ComputeArch` + `Gpu3dArch`, TBDR-clean)

Modeled on 2D's 152-line [`fresco-compute/src/gpu.rs`](../../fresco-compute/src/gpu.rs), the native HAL has two layered traits with **zero Vulkan/Metal/PM4 types above the boundary**:

- **`ComputeArch` (core substrate — used by 2D Fresco, `atrium-compute`, and compute+RT workloads):**
  - **Named `Kernel`s:** loaded from AOT archive + reflection manifest (`bindings` by resource name, not descriptor set numbers).
  - **Usage-typed `Buffer`s & `Grid`s:** `Static`, `Upload`, `Gpu`, `Readback`, `Sealed` (slab-pooled for large resource counts).
  - **Retained RT `Scene`:** async BLAS creation (`add_geometry_async` / `free_geometry` inside slab arenas), instance table (`transform`, 24-bit `user_id`, 8-bit `mask`, `opaque`, `patch_instance`), multiple `View`s over shared BLAS geometry, `commit(Update::Auto | Refit | RebuildAsync)` on a dedicated async build queue, and `scene_poll()`.
  - **Declarative `Frame` / `Pass`:** compute dispatches (direct or indirect), **automatic hardware barrier derivation** from declared read/write resource edges, per-pass hardware GPU timestamps (`FrameToken::timings()`), and `BO_EXPORT_SHARE` surface handoff.
- **`Gpu3dArch: ComputeArch` (small extension for hybrid 3D games on non-RT / iGPU hardware):**
  - Adds only **~5–6 fixed raster passes** (`vis_opaque`, `vis_cutout`, `shadow_opaque`, `shadow_cutout`, `water_refractive`, `blend_forward`) driven by indirect multi-draw (`draw_indexed_indirect` added to GFX10 in `atrium-rdna4-cmd/src/graphics/gfx10.rs`) and unified vertex pulling (no arbitrary `VkVertexInput` layouts).
  - **TBDR neutrality rule (Apple AGX / Arm Mali / Qualcomm Adreno):** Expresses `VisibilityPass → ShadeVisiblePixels` as **logical passes over transient attachments** rather than hardcoding DRAM visibility spills. Immediate-mode GPUs (AMD RDNA2/4, Intel Xe2) materialize the transient visibility buffer in VRAM/L2 + tile-classify + indirect compute shading; TBDR GPUs can fuse visibility + GIR shading inside on-chip tile memory before storing final color to DRAM.
- **Deterministic host CI without Vulkan:** Compute passes run natively on any Linux/macOS/FreeBSD host via `atrium-gir`'s wave32 interpreter, Tier-2 CPU, and `gpusim`. The ~2 fixed visibility/shadow raster passes take a ~300-line deterministic CPU visibility rasterizer — giving fast, deterministic CI with zero `llvmpipe`/MoltenVK quirks.

---

## 5. Native retained 3D pipeline (`fresco-3d` / Ludus)

### 5.1 GPU-resident scene database, planetary precision & streaming

- **Authoritative persistent GPU tables (per app VMID):**
  - Immutable `BO_SEAL` / `BIND_READONLY` geometry/meshlet pools and texture mip-page pools (deduplicated across titles by Tessera SHA-256 hash).
  - Mutable instance table (curr + prev transforms, bounds, material ID, shader ID, flags), material table, bindless texture descriptor table, light table, 2-level spatial chunk hierarchy, and TLAS/BLAS acceleration structures.
- **Planetary-scale precision (`Anchor` nodes):**
  - Every instance, terrain/ocean patch, and simulation domain attaches to an `Anchor` carrying `[f64; 3]` world origin (ECEF / geocentric or large-world coordinates) and an arbitrary local up-vector (no flat-$Y$-only world assumption).
  - The GPU Scene Update compute kernel subtracts `camera_origin` in `f64` (once per anchor, not per vertex) to emit camera-relative `f32` transforms; combined with reversed-Z `D32_SFLOAT` (`0.1 m` to `>100,000 km`), a single frustum spans boat-deck millimeter detail to orbital horizons without depth fighting.
- **High-throughput Game-Jail ↔ `fresco-3d` IPC (zero duplication):**
  - Both the Game Jail (for physics trimesh/heightfield collision) and `fresco-3d` `mmap` the same read-only Tessera cooked bundle (`O_RDONLY`, shared kernel page cache).
  - Bulk per-frame scene edits write into a **sealed shared-memory edit ring** (~10 GB/s, validated once on read by `fresco-3d`), triggered by a single 32-byte `COMMIT_RING(tail, version)` Aqueduct message.
  - Dynamic petabyte-scale external data (satellite/GIS/weather streams beyond static signed bundles) flows through a **sealed `memfd` / `MapFile` staging ring** from the app's jailed decoder → header-validated once → **async SDMA copy** into VRAM under the jail's quota.
- **GPU-driven residency streaming:** Culling and shading passes emit missing `(meshlet_cluster)` and `(texture_id, mip, tile_xy)` IDs into a compact **Residency Feedback Ring**; `fresco-3d` asynchronously loads missing pages from Tessera (or notifies the app's streamer), uploads via SDMA, updates the indirection table, and LRU-evicts cold pages (keeping tiny 64×64 mip tails always resident).

### 5.2 Visibility buffer, ordered 5-stage `View` pipeline & zero-stutter memory

1. **Zero mid-frame allocations:** At `SETTLE`, `fresco-3d` pre-allocates a **statically aliased transient VRAM arena** (overlapping non-overlapping pass lifetimes: shadow maps, visibility buffer, compute scratch, post-process) sized for 100% max extent. Changing resolution (DRS) or activating cascades never allocates mid-frame.
2. **Ordered 5-stage `View` pipeline (plus acyclic Render-to-Texture `View` DAG for portals/mirrors/probes):**
   - **Stage 0 — Scene & Sim Update (Compute):** Drain edit ring, evaluate `f64` anchors, skinning & deformers, refit BLAS/TLAS, coarse sector + fine Hi-Z/frustum culling, clamped GPU-generated indirect geometry streams (adaptive terrain/ocean subdivision, procedural city buildings), light clustering.
   - **Stage 1 — Shadow & Opaque Visibility:** Minimal fixed raster (`shadow_opaque`/`shadow_cutout` on non-RT tiers; `vis_opaque`/`vis_cutout` writing packed `(instance_id, prim_id)` + reversed-Z depth; or primary ray-query visibility on RT-only tiers).
   - **Stage 2 — Tile-Classified Opaque Compute Shading:** A tiny classify pass bins visible 8×8/16×16 tiles by `material_shader_id` and dispatches each lean AOT shading kernel via `DISPATCH_INDIRECT` *only* over tiles where its material is visible — **zero overdraw, zero VGPR bloat across materials, zero graphics pipeline permutations**.
     - *Exact mipmaps/anisotropy:* Analytic barycentric differentials (~12 ALU ops from the 3 fetched vertices) feed hardware `IMAGE_SAMPLE_D` directly — avoiding 2×2 quad edge seams and eliminating up to 75% helper-lane waste on small triangles.
     - *Free motion vectors:* `prev` + `curr` transforms/deformations yield exact per-pixel analytic motion vectors for temporal AA, upscaling, and RT denoising.
     - *Seamless RT tiering:* On RDNA4+, shading dispatches shoot inline hardware `IMAGE_BVH8_INTERSECT_RAY` queries against the retained TLAS/BLAS for RT soft shadows (retiring ~200 MB of shadow atlases), glossy reflections, and ReSTIR/1-bounce GI.
   - **Stage 3 — Refractive/Water & Transparent Layers:** Refractive water layer reads Stage 2's opaque `HDR_Color` + `Depth` (seabed refraction, Beer-Lambert absorption, foam, caustics) and updates depth; sorted translucent objects & particles run in one shared bindless forward-blended pass (`blend_over`/`blend_add`).
   - **Stage 4 — Atmosphere & Custom Compute Render Layers:** Bounded compute passes reading depth and compositing spherical Rayleigh/Mie atmosphere, volumetric clouds, 3D Gaussian splats, or raymarched SDF worlds into the HDR buffer.
   - **Stage 5 — Reconstruction, Post-Process & Presentation:** Temporal upscaling (TSR / vendor GIR upscaler), optional bounded View Post-Process stage, HDR/SDR output encoding, and zero-copy read-only `BO_EXPORT_SHARE` ring (3 buffers) to `frescod`.
3. **Artistic Stability Contract:** Look-preserving OS improvements (faster culling, visibility buffer, AOT regalloc, zero-copy scanout) apply automatically and are held to `fresco-3d`'s physical reference oracle tolerance. Look-changing visual upgrades (new GI model, tone mapper, AA curve) are pinned by declared scene profile version so OS updates never silently alter a shipped title's look.

### 5.3 User-generated custom shaders & retained `ComputeGraph`s

Custom shaders are **standalone pure GIR-linked node behaviors** — never whole Vulkan pipelines and never text-spliced into `scene.frag` (retiring [`ludus.md` §9.20](../spec/ludus.md#L2172-L2226)'s fragile `STAGE_INTERFACE` splicing and allowing every geometry type — rigid, batched, skinned, deformed — to use any custom shader):

| Hook | Author writes | Where it executes | Notes |
|---|---|---|---|
| **Material / Surface** | *PBR default:* `SurfaceInput -> SurfaceParams` (albedo, metallic, roughness, normal, emission, opacity).<br>*NPR / custom-lit:* `LitSurfaceInput -> linear RGB` | Linked at GIR level into a tile-shading compute kernel; dispatched via tile classification | PBR custom materials inherit all OS lighting, shadows, RT, GI, HDR, and path-tracing forever without recooking. Directly runnable in `fresco-3d`'s CPU reference oracle via `atrium-gir`'s interpreter. |
| **Geometry Deformer** | `(Vertex, instance_own, time) -> (pos, normal, tangent)` | Stage 0 Scene Update compute pass | Shadows, visibility, motion vectors, and RT BLAS refit all see the deformed mesh automatically. |
| **Compute Render Layer** | Bounded compute pass reading depth/scene tables, compositing into HDR view | Stage 4 | Unlocks non-triangle paradigms (3D Gaussian Splatting, SDF raymarching, volumetric clouds/fluids) without freezing the scenegraph. |
| **View Post-Process** | Bounded compute pass reading `(linear_color, depth, vis_id, motion_vectors, own)` | Stage 5 (before OS HDR/accessibility pass) | Makes object-ID outlines, grading, and stylized effects trivial. |
| **Retained `ComputeGraph`** | Declarative DAG of `ComputeKernel` dispatches over `DataBuffer`/`DataGrid` + bounded `Repeat` loops | `SimClock::PerFrame` (pre-render) or `SimClock::FixedStep` (async MEC queue) | Covers flight dynamics, ocean FFT + local 3D wave CFD, cloth, traffic/crowds, procedural buildings. Supports **both** tiny bounded async CPU `SIM_RESULT` readbacks (24 B–64 KiB) **and** monolithic in-GPU two-way FSI (e.g., stiff boat rigid-body integration inside the wave CFD step, zero round-trip lag), plus clamped **GPU-generated indirect geometry** into Stage 1. |

**Two-tier trust & reset resilience:**
- *Signed Insula title bundles:* May ship bounded `ComputeGraph`s and custom GIR stages, validated and compiled in a Capsicum compiler sandbox into `READONLY|EXEC` code inside the title's own VMID (confined by hardware `SQ_BUF_RSRC` bounds, VMID, W^X, MEC watchdog, reset charging, and LeftoverLocals cleaning).
- *Untrusted runtime UGC / mods / shared scenes:* Restricted to statically loop-free **Material Node Graphs** (declarative data DAG of math/noise/texture/BRDF nodes) and bounded Deformers compiled in a one-shot Capsicum compiler jail — never arbitrary Turing-complete `ComputeGraph`s.
- *Reset persistence:* Scene databases self-heal automatically from immutable Tessera CAS hashes + `fresco-3d`'s compact shadow state. Mutable `ComputeGraph` buffers declare **`Persistence::Transient`** (silently re-initialized after VRAM loss) or **`Persistence::Checkpointed`** (System/GTT-backed to survive VRAM reset, or delivering `SIM_STATE_LOST(gen)` for checkpoint reload).

---

## 6. Pure compute runtime (`atrium-compute`)

Headless compute workloads use the exact same `ComputeArch` + `ComputeGraph` + `Scene` substrate directly as a standalone jailed worker (`atrium-compute`), with **zero dependency on `frescod` or `fresco-3d`**:

- **Local AI inference (LLMs, VLMs, diffusion, audio):**
  - Immutable quantized weights (4–24 GB) live once in Tessera CAS and once in VRAM via `BO_SEAL` + `BIND_READONLY`, shared zero-copy across apps/personas, while KV caches remain strictly private per jail VMID and persona key group.
  - Decode steps execute as **one static pre-recorded PM4 compute graph** (Atrium's native equivalent of CUDA Graphs) patched with a 64-byte `(token_id, kv_pos)` header per token.
  - Backed by a small, curated, permissive-licensed **Atrium Math/AI Kernel Library** (`WMMA` GEMM, quantized GEMV `Q4_K`/`Q8_0`/`FP8`, FlashAttention, FFT, sparse solve) compiled AOT via `atrium-gir`, plus thin (~500 LOC) runtime backends for `llama.cpp` (`ggml`), ONNX Runtime, and Rust ML (`burn`/`candle`).
- **Standalone CFD / scientific & DSP jobs:**
  - Persistent `DataBuffer`/`DataGrid` + `Repeat` solver loops on **`LONG_RUNNING` MEC compute queues** with CWSR wave preemption, verified `f64` support, and SDMA checkpoint transfers.
  - **Zero-copy live visualization:** Any `ATRIUM_GPU_BO_EXPORTABLE` field exports a read-only `share_fd` directly to a `fresco-3d` viewer window at 60 fps with zero CPU copy.
  - Existing HIP / SYCL / OpenCL-C / Slang / Triton kernels can compile offline → SPIR-V → `atrium-gir` without porting Linux KFD/ROCm.

---

## 7. Multi-GPU, heterogeneous iGPU+dGPU scheduling & system quality control

### 7.1 Multi-GPU strategies

- **Asymmetric hybrid (iGPU + dGPU, e.g., 2-CU APU + 64-CU discrete GPU):**
  - *Primary win:* Keep `frescod` (compositor), 2D desktop apps, Pergola HUD/instrument UI, and VCN video decode/encode on the iGPU so **100% of the dGPU's CUs, VRAM, and caches** serve the foreground 3D/AI/CFD job (zero compositor preemption, zero LeftoverLocals cleaner handovers on the dGPU).
  - *Live GPU migration ([`gpu-placement.md` §6.5](../spec/gpu-placement.md#L327-L345)):* Because native scenes are declarative CAS graphs (not stateful Vulkan device-address heaps), `fresco-3d` can relocate live sessions between iGPU ↔ dGPU cleanly to let the dGPU enter BACO/D3 deep sleep.
- **Matched multi-dGPU (e.g., 2× R9700 workstation):**
  - *Functional / view split:* GPU0 renders 3D visuals while GPU1 runs heavy `SimClock::FixedStep` CFD/weather/traffic `ComputeGraph`s or local AI; stereo VR (left eye GPU0, right eye GPU1); multi-monitor split.
  - *Tile-split SFR (automatic inside `fresco-3d` for heavy RT/4K/path-tracing):* Broadcast the ~64 B edit ring to both GPUs (both hold identical sealed CAS assets), split screen tiles, copy half-frame (~4–8 MB, <0.3 ms over PCIe 4/5) via cross-device `share_fd`. *(Skip AFR, which breaks temporal history and adds latency; skip SFR on cheap <5 ms raster frames.)*
  - *Multi-GPU pure compute (`gpu.multi = true`):* Pipeline-Parallel and Tensor-Parallel LLM inference (64 GB+ combined VRAM) and CFD spatial domain decomposition exchanging only halo slices over cross-device `share_fd` / P2P DMA + device-neutral `syncobj_fd`.

### 7.2 Automatic stack-managed iGPU+dGPU sub-DAG offloading

Apps never split work manually across GPUs, and individual wavefronts are never synchronized across PCIe. Synchronization happens strictly at the **DAG-node / buffer-generation boundary** inside `fresco-3d` / `atrium-compute`:

1. **Structural filter (automatic from the declarative DAG):** Only System-RAM-native tasks (Tessera asset decompression/mip-gen, small CPU-fed `FixedStep` sim grids), loose-deadline/amortized side-DAGs (irradiance/reflection probes, background BLAS refits, small background AI helpers), or same-frame parallel branches with large slack and small output are eligible. VRAM-heavy critical-path passes stay pinned to the dGPU.
2. **Two zero-stall sync patterns:**
   - *Pattern A — Non-blocking latched (default for `FixedStep`/amortized):* iGPU double-buffers an exportable System BO and signals device-neutral `syncobj_fd = N`; dGPU performs a non-blocking `SYNCOBJ_QUERY` and consumes `slot[(N-1)%2]` without stalling if the iGPU ran late.
   - *Pattern B — Same-frame parallel join:* Kicked off at $t=0$ alongside dGPU shadow/vis passes; dGPU join pass takes `in_dep = (syncobj_fd, N)` and measures exact join stall $W_{\text{stall}}$ via hardware timestamps.
3. **4-gate admission rule (all must hold, else fail-closed to dGPU):**
   - Slack safety: $Q_{\text{iGPU}} + T_{\text{iGPU}}^{\text{p95}}(u) + T_{\text{xfer}}(u) \le S(u) - M_{\text{guard}}$ (measured EWMA + p95 hardware timestamps).
   - dGPU pressured: dGPU busy > 75% or approaching frame budget.
   - APU PPT/thermal headroom: CPU is *not* CPU-bound and APU package power/thermals have ≥ 10% headroom (never steal PPT from the CPU game loop).
   - Compositor immunity: offloaded iGPU tasks run strictly at `ATRIUM_GPU_PRIORITY_LOW` below `frescod`'s `CRITICAL` priority.
4. **Explore → Measure → Pin / Snap-Back:** Start 100% on dGPU → probe top eligible node on iGPU for 3 frames → keep pinned only if end-to-end frame time drops, $W_{\text{stall}} < 0.2\text{ ms}$, CPU frame time does not regress, and `frescod` misses 0 deadlines; otherwise snap back to dGPU on the very next frame (**0 ms shader recompile** thanks to Opifex multi-ISA AOT caches) with a 30–60 s hysteresis cooldown.

### 7.3 System-owned Target FPS & Quality Controller (Curia)

Replaces 35-knob per-game "Advanced Graphics" menus with two plain controls in Curia (global default + per-game override):
- **Target Smoothness:** `Match Display / VRR` *(default)* · `60 fps` · `120 fps` · `Battery (30–40 fps)`
- **Quality Bias:** `Fidelity` · `Balanced` · `Responsive` (or `1–10` quality number, plus `Fixed / Exact` for CAD/Artifex/QA).
- **Pergola 2D HUD, text, menus, and cockpit gauges always render at 100% native resolution.**

Inside `fresco-3d`, a **two-speed closed loop** runs over the pre-allocated transient VRAM arena (zero allocation/rebuild stutter):
- **Fast loop (per frame, continuous levers):** Reads pure GPU hardware timestamp $T_{\text{GPU}}$ (ignores CPU-bound frames and median-filters 1-frame outlier spikes) **and** checks read-only SMU clock headroom (`gfx_mhz` vs. `gfx_max_mhz` / throttle bits) to avoid DVFS death spirals. Uses asymmetric hysteresis (down in 1–2 frames above 88% budget, up over ~0.5 s below 75% budget) across: (1) smooth DRS internal resolution (`100% → 65%` + temporal upscale), (2) RT reflection/GI ray budget, (3) meshlet LOD error & far shadow-cascade cadence.
- **Slow loop (launch, level load, or sustained >5 s posture/thermal shift):** Adjusts coarse discrete tiers (shadow atlas size, RT GI on/off, texture streaming cache ceiling) cleanly without mid-action popping.

---

## 8. Capabilities, extensions, Display/VCN, Fenestra & diagnostics

### 8.1 Two-tier capability discovery (no hardware fingerprinting)

1. **Kernel → OS Workers (`ATRIUM_GPU_QUERY_CAPS` TLV):** Adds **`CAP_HW_COMPUTE`** (CU/WGP count, wave sizes, LDS size, native `f16`/`bf16`/`fp8`/`f64` rates, `WMMA`/`DPAS` matrix shapes, hardware RT version, max grid/texture dims) alongside existing `CAP_ISA`, heaps, queues, preemption, clock, and isolation bits. Retires `CAP_VULKAN_EXTENSIONS`.
2. **OS Workers → Apps (`QUERY_CAPS` TLV on `ludus-scene` & `atrium-compute`):** Extends `fresco-3d`'s fixed 28-byte `LIMITS` (op 4) with a versioned capability TLV reporting granted budgets, supported visual profiles (`pbr_v1`, `hdr`, `rt_lighting`), supported custom hooks (`surface_pbr`, `surface_npr`, `deformer`, `compute_graph`, `compute_render_layer`, `render_texture_view`), numeric/matrix tiers (`f16`/`bf16`/`fp8`/`coop_matmul`/`f64`), coarse performance tier (`cpu`/`low-power`/`high-performance`), and live headroom (`frame_budget_us`, `vram_used`). **Never exposes PCI IDs or microarchitecture quirks**, preserving anti-fingerprinting and live GPU relocatability (`gpu-placement` advertises only the capability intersection for relocatable sessions).

### 8.2 Vendor & engine extensions

80–90% of Vulkan's ~400 extensions disappear (built into the cleanroom core or consumed internally inside `fresco-3d`/`atrium-compute` via `CAP_HW_COMPUTE` / vendor TLVs `>= 0x100`). For the remainder:
- **Vendor upscalers / denoisers:** Signed pure **GIR/SPIR-V + sealed Tessera weights** plugging into `fresco-3d`'s standard `Upscaler`/`Denoiser` policy slots (zero app code).
- **Novel declarative scene/compute ops:** Signed pure data+GIR bundles using `fresco-3d`'s proven `Public` / `TitlePrivate` / `VendorShared` activation scopes and `vendor.<org>.*` opt-in namespace (promoted to the closed canonical registry once standardized).
- **Hard guardrails:** **Zero arbitrary host `.so`/`dlopen`** inside `frescod`, `fresco-3d`, `atrium-compute`, or `gpu-brokerd`; every extension runs strictly inside the calling app's worker jail and GPU VMID under full `gpu-isolation.md` attestation.

### 8.3 Display, HDR, VRR, VCN video & Fenestra remote 3D

- **Display ABI 3.x ([`include/atrium/display_abi_v2.h`](../../include/atrium/display_abi_v2.h)):** Add multi-plane atomic commits (primary + DCN overlay/cursor planes), YUV scanout (`NV12`/`P010`), tiled scanout modifiers, and **fullscreen direct scanout bypass** (handing a fullscreen game's read-only imported `share_fd` + `syncobj_fd` straight to DCN scanout — eliminating compositor copy overhead, which on comparable RT/compute workloads saves ~30% frame time). `fresco-3d` renders natively in scene-referred linear `RGBA16F` and outputs sRGB or 10-bit PQ/BT.2020 directly to `frescod` / DCN, retiring manual sRGB fragment hacks.
- **VCN hardware video (`VIDEO_DEC`/`VIDEO_ENC`):** Untrusted bitstream headers parse in a zero-capability jailed worker; kernel writes VCN ring packets inside the worker's VMID. Decoded `NV12`/`P010` BOs pass zero-copy via read-only `share_fd` to DCN YUV overlay planes, `fresco-3d` in-scene video textures, or jailed `fenestra-enc` hardware AV1 encoders.
- **Fenestra remote 3D ([`fenestra.md` §7.2a](../spec/fenestra.md#L639-L706)):** Gains three automatic modes:
  1. *Scene-Stream Mode* (CAD, Artifex, viewers, headless hosts): forwards `ludus-scene` deltas + lazy Tessera CAS blobs to a sandboxed viewer `fresco-3d` jail (local 4K/120Hz/HDR rendering, 0 ms local orbit; built-in PBR / loop-free Material Graphs only — never untrusted remote `ComputeGraph`s).
  2. *Hybrid Host-Render + VCN Stream + Crisp 2D HUD* (heavy games/sims): host VCN-encodes only the 3D viewport rectangle from its read-only `share_fd` over QUIC while all Pergola HUD/text/gauges travel as lossless 2D vector scenes.
  3. *Future WAN Late Reprojection:* viewer warps incoming VCN frames using host depth + camera pose + motion vectors.

### 8.4 Built-in diagnostics (replacing RenderDoc on the native path)

1. **Deterministic Aqueduct time-travel capture:** Every edit is compact + immutable CAS hashes, enabling tiny, bit-exact offline replay on CPU oracle, `atrium-gir` interpreter, `gpusim`, or silicon.
2. **Artifex GPU Inspector:** Inspect any pass output (vis-buffer, depth, motion vectors, shadows, `ComputeGraph` grids), click any pixel to read `(instance_id, prim_id, material_id, VGPRs)`, and **step-debug that pixel's custom shader or compute invocation on CPU in `atrium-gir`'s wave32 interpreter** with exact lane masks and `NaN`/OOB traps.
3. **Backend-neutral kernel capture & replay:** Manifest + before/after buffers + scene instances for single-kernel bit-exact regression testing across backends.
4. **Per-pass hardware GPU timestamps** (`FrameToken::timings()`) built into every frame.

---

## 9. Staged execution roadmap & verification gates

Every stage ends in a `scripts/lib/gate.sh` gate with at least 3 controlled runs per arm on a quiet host (`AGENTS.md`).

| Stage | Deliverable | Concrete exit gate |
|---|---|---|
| **Stage 0: Contracts** | Freeze `'A'` ABI v3 delta (`include/atrium/gpu_abi_v3.h`), `ComputeArch` + `Gpu3dArch` traits, `QUERY_CAPS` TLV schemas, GPU scene-table / `f64` Anchor / visibility-buffer / edit-ring layouts, and GIR custom-shader linking interface. | Spec & header review signed off; `atrium-gpu-rs` compiles cleanly against v3 structs; zero Vulkan types above the HAL boundary. |
| **Stage 1: Non-Vulkan Retained 3D Spike (on existing RDNA2 driver)** | 1. Add GFX10 `draw_indexed_indirect` in `atrium-rdna4-cmd/src/graphics/gfx10.rs`.<br>2. Build ~300-line deterministic CPU visibility/depth rasterizer for host CI.<br>3. Build direct `'A'`-ABI `fresco-3d` prototype (edit ring → compute cull/cluster → 2 fixed shadow/vis raster passes → tile-classified AOT compute PBR shading → `BO_EXPORT_SHARE` to `frescod`), zero Vulkan / zero `atrium-vk-icd` / zero `aqueduct-gpu-direct-worker`. | **A/B on 1080p lit yard on RDNA2 iGPU** (≥3 runs/arm, quiet host) vs. Ludus Vulkan baseline (**22.3 ms median, 16.3 ms scene pass, 560 ms cold start, 112–126 VGPRs**):<br>• Matches `fresco-3d` CPU oracle within published visibility/lighting tolerances.<br>• Cold start < 50 ms (AOT).<br>• Measurable reduction in VGPRs, scene pass time, and total frame time (or exact bottleneck attribution for Stage 2 compiler work).<br>• Host CI passes bit-exact without Vulkan/`llvmpipe`. |
| **Stage 2A: Unified Kernel Front-End & Broker** | 1. Extract shared Rust `atrium-gpu-fe` crate unifying RDNA2 & RDNA4 (`BO_SEAL`, GPU W^X, read-only & cross-device `BO_IMPORT_SHARE`, device-neutral `syncobj_fd`, multi-GB BOs, `SCHED_V2`, `RESP_LEASE`, `VRAM_EVICT`, `QUERY_TELEMETRY`, hardware timestamps, SDMA on RDNA4).<br>2. Land `rdna2-vgq` + `gfxoff=1` fix + RDNA4 `si_leftover` isolation proof.<br>3. Split out single **`gpu-brokerd`** and wire `moderamend` + `memfed`/`memoryd` (unified APU `system_bytes` + discrete VRAM `TRIM`/`VRAM_EVICT`). | Both RDNA2 and RDNA4 pass `si_quota`, `si_privreg`, `si_share` (incl. cross-device), `si_leftover`, W^X fault test, and `moderamend`/`memfed` GPU federation gates; zero `EOPNOTSUPP` parity gaps. |
| **Stage 2B: Compiler, RT BVH8 & Display** | 1. `atrium-gir`: native `f16`/`bf16`/`fp8`/`f64`, `Op::CoopMatMulAdd` (`WMMA`), GIR shader linking, bounded `Buffer`/`Grid` descriptors.<br>2. `atrium-rdna4-compiler`: AOT occupancy-aware regalloc + list scheduling + per-kernel fast-math + Opifex binary archives.<br>3. Native GPU BVH8 BLAS/TLAS async builder + refit (slab-pooled for multi-thousand BLAS workloads).<br>4. CWSR + `LONG_RUNNING` + shader-yield IRQ.<br>5. Display ABI multi-plane overlays + fullscreen direct scanout bypass + linear `RGBA16F`/HDR path. | R9700 silicon gates: AOT regalloc VGPR/speedup measured on yard + desktop shaders; BVH8 builder + inline RT shadows/reflections match path-tracer oracle; `WMMA` GEMM throughput gate; fullscreen direct scanout latency A/B; CWSR wave preemption protects `frescod` under a 5 s compute hog. |
| **Stage 3: Production Cutover & Ecosystem** | 1. Flip Ludus default worker to cleanroom direct `fresco-3d` (with GIR custom shaders, `ComputeGraph`s, `f64` Anchors, 5-stage `View`, Curia Target-FPS DRS controller, Artifex GPU Inspector).<br>2. Ship standalone **`atrium-compute`** + curated Math/AI kernel library + first `ggml`/CFD gates.<br>3. Add VCN typed `VIDEO_DEC`/`VIDEO_ENC` queues, Fenestra 3D modes, and closed-loop iGPU+dGPU sub-DAG offloader.<br>4. Keep `atrium-vk-icd` strictly as Road 2 compat client of `gpu-brokerd`. | Jailed multi-game isolation + Game Mode + Curia Target-FPS gates green on RDNA2 and RDNA4; standalone local LLM inference (`BO_SEAL` shared weights across 2 jails) and CFD + zero-copy live 3D viewer gates green; Road 2 Vulkan regression gates stay green. |

---

## 10. Open decisions for sign-off

| # | Question | Recommendation |
|---|---|---|
| **D1** | Primary graphics stack vs. Vulkan | Adopt this cleanroom retained graphics & compute stack as Atrium's primary stack; keep `atrium-vk-icd` strictly as a Road 2 compatibility sidecar. |
| **D2** | Execution order | **Stage 0 contract → Stage 1 non-Vulkan RDNA2 3D spike first** (before kernel refactor), then Stage 2 backend consolidation driven by real silicon measurements. |
| **D3** | Hybrid 3D rasterization strategy | **Option 2** (minimal ~5–6 fixed visibility/shadow/water/blend raster states + tile-classified compute shading, TBDR-clean logical passes), with inline BVH8 RT on RDNA4+. |
| **D4** | Shared kernel front-end (`atrium-gpu-fe`) | Share one Rust front-end crate across Atrium's own GPU drivers (RDNA2, RDNA4, future Xe2) to eliminate ABI/security drift, while keeping the cdev ABI vendor-neutral for external drivers. |
| **D5** | Single `gpu-brokerd` daemon | Extract GPU control-plane authority out of `frescod` and `aqueduct-gpu-host` into one minimal `gpu-brokerd` holding `/dev/atrium-gpu*ctl` and owning all federation wiring. |
| **D6** | RDNA4 LeftoverLocals policy | Measure `si_leftover` on R9700 first; if concurrent compute leaks across VMIDs, enforce **spatial CU-mask partitioning** (reserved compositor CUs + isolated tenant partitions + cleaner on reassignment) on multi-WGP dGPUs, keeping serialized turns + cleaner on small iGPUs. |
| **D7** | Pure compute & AI scope | Ship standalone `atrium-compute` + curated permissive Math/AI kernels (`WMMA`/quantized GEMV/FlashAttention) + thin framework backends (`ggml`/ONNX/Burn); explicitly decline CUDA binary translation and Linux ROCm/KFD porting. |
| **D8** | Stage 1 spike go/no-go bar | Stage 1 proceeds to full Stage 2 cutover if the non-Vulkan RDNA2 visibility-buffer prototype matches the reference oracle within published tolerances, eliminates the 560 ms cold pipeline stall, and matches or beats the 22.3 ms Vulkan median frame time (or clearly attributes any gap to `regalloc.rs` improvements queued in Stage 2B). |
