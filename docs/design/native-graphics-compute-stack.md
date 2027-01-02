# Native Atrium Graphics & Compute Stack

**Status:** **D1–D8 accepted (2026-12-28, Shankar)** after adversarial review close-out (`1dd2cf9`). Stage 1 teamwork execution plan: [`native-graphics-stage1-teamwork-plan.md`](native-graphics-stage1-teamwork-plan.md).
**Scope:** Atrium's long-term native (non-Vulkan) primary graphics architecture (`fresco-compute`, `fresco-3d` / Ludus), its strict security boundaries, and an isolated four-step Stage 1 measurement plan on today's GPU ABI. Four large subsystems referenced in the overview are explicitly carved out into their own dedicated follow-on specs (§7).

> **Terminology note:** This stack is **Native** (Atrium-first), not "cleanroom" in the legal sense — Atrium intentionally reuses MIT-licensed AMD machine-readable ISA XML and open hardware trap-handler definitions (`cwsr_trap_handler_gfx12.asm`, Linux MIT register headers) where permitted by [`docs/LICENSING-POLICY.md`](../LICENSING-POLICY.md).

**Companions:**
- Retained graphics & engine: [`../spec/ludus.md`](../spec/ludus.md), [`../spec/fresco-rendering-stack.md`](../spec/fresco-rendering-stack.md), [`../spec/fresco-video.md`](../spec/fresco-video.md), [`../spec/fenestra.md`](../spec/fenestra.md)
- GPU ABI, driver & security: [`../spec/atrium-gpu-abi-v2.md`](../spec/atrium-gpu-abi-v2.md), [`../spec/atrium-gpu-driver-architecture.md`](../spec/atrium-gpu-driver-architecture.md), [`../spec/gpu-security-model.md`](../spec/gpu-security-model.md), [`../spec/atrium-gpu-bo-export.md`](../spec/atrium-gpu-bo-export.md), [`../spec/tessera-encryption.md`](../spec/tessera-encryption.md), [`rdna2-shared-gfx-queue.md`](rdna2-shared-gfx-queue.md), [`igpu-frame-readback.md`](igpu-frame-readback.md)
- Compiler & Vulkan compat: [`../spec/atrium-gpu-ir.md`](../spec/atrium-gpu-ir.md), [`../spec/atrium-vulkan-delivery-plan.md`](../spec/atrium-vulkan-delivery-plan.md)
- Display & federations: [`../spec/atrium-display-architecture.md`](../spec/atrium-display-architecture.md), [`../spec/gpu-placement.md`](../spec/gpu-placement.md), [`../spec/gpu-arbitration.md`](../spec/gpu-arbitration.md), [`../spec/gpu-power-management.md`](../spec/gpu-power-management.md), [`../spec/atrium-scheduler-federation.md`](../spec/atrium-scheduler-federation.md), [`../spec/atrium-memory-pressure.md`](../spec/atrium-memory-pressure.md), [`../spec/game-mode.md`](../spec/game-mode.md)

---

## 0. Executive summary, honest timings & core direction

### 0.1 Why move native 3D off Vulkan (and what the timings actually say)

Atrium's 2D desktop (`fresco-compute`) already bypasses Vulkan completely on native hardware: a 152-line `Arch`/`Stream` trait drives `atrium-gir` → `atrium-rdna4-compiler` → PM4 directly over `'A'` ABI v2. By contrast, Atrium's native 3D path (Ludus) still routes a retained scene graph through **~74k LOC of Vulkan translation** (`ludus-render/src/vulkan.rs` → Khronos loader → `atrium-vk-icd` [44k LOC] → Unix socket `FrameOp`s → `aqueduct-gpu-direct-worker` [27k LOC]) to reach a kernel driver, compiler, and PM4 command builder that Atrium already owns.

**Be honest about performance:** Today's RDNA2 iGPU measurements ([`ludus.md` §9.30–§9.33](../spec/ludus.md#L3272-L3539)) show that **Vulkan is NOT the dominant frame-time bottleneck on the current lit 1080p yard**:
- Total lit 1080p frame: **`22.3 ms` median** (`igpu-63`; the lit runs `igpu-56..64` range from `21.8` to `23.6 ms`, so one run is not a baseline).
- Scene pass (CPU-timed from recording through fence wait): **`16.3 ms`**; shadow passes: **`~2.3 ms`**; fragment VGPRs after §9.31 are **84 / 100 / 112** (down from 108 / 124 / 126).
- Everything outside the scene + shadow passes (copy, readback, renderer CPU, and Vulkan) totals **`≤ 3.7 ms`** (`< 17%`). A `320×180` frame on the exact same Vulkan path takes `1.74 ms`, showing fixed per-frame Vulkan overhead is small on simple scenes.
- The `0.53–0.56 s` startup (`0.35–0.47 s` on small levels) is two full startup frames of the large test level including shadow-map creation — not solely a cold pipeline compile stall, and install-time shader caching ([`gpu-placement.md` §7](../spec/gpu-placement.md#L347-L360)) benefits *both* Vulkan and native paths.
- Finally, the ~74k LOC Vulkan stack **does not disappear** — Godot, Unreal, and Peregrinus (Road 2) still need it.

**Therefore, the motivation is architectural soundness and Atrium-native purity — not an unproven claim that removing Vulkan will dramatically speed up today's fragment-bound yard.** This explicitly supersedes [`ludus.md` §6](../spec/ludus.md)'s earlier "build a direct backend only if Vulkan costs frame time or memory that matters" rule:
1. **Native primary stack, Vulkan as Road 2 compatibility:** Native 2D (`fresco-compute`), native 3D (`fresco-3d` / Ludus), and future pure compute (`atrium-compute`) share one native non-Vulkan HAL directly over Atrium's `'A'` ABI, eliminating the Vulkan state-machine detour from Atrium's own native stack while keeping `atrium-vk-icd` cleanly isolated as a Road 2 compatibility client.
2. **Preserve strict Atrium privilege separation:** Removing Vulkan must **never** weaken isolation. The process that parses untrusted game scene edits (`fresco-3d`) stays separate from the jailed executor that holds the minted `device_fd` (§1.1).
3. **Measure before changing algorithms or freezing ABI v3:** Stage 1 runs on **today's existing GPU ABI** and changes **one variable at a time** — (1) GPU timestamps + depth pre-pass overdraw check, (2) precompiled shader cache at launch, (3) direct native backend behind [`ludus-render/src/device.rs`](../../ludus-render/src/device.rs), (4) visibility-buffer + compute shading *only if* Step 1.1 finds that hidden fragments cost `≥ 25%` of the scene pass. ABI v3 is frozen *after* Stage 1 tells us what native 3D actually needs.
4. **Honest, falsifiable go/no-go bars:**
   - The native direct backend (Step 1.3) is justified on architectural soundness and must show **no measurable regression** (median frame time at most `3%` slower than Vulkan, measured as D8 says, because equal builds already differ by more than that between boots; matching the CPU reference within tolerance, with identical isolation guarantees).
   - Visibility-buffer + compute shading (Step 1.4) adds real renderer complexity and must earn its keep on silicon with a hard performance bar (**`≥ 25%` faster scene pass**).

---

## 1. Unified architecture & strict security boundaries

```text
  Untrusted App Jails (NO GPU fd, NO shader compiler, NO PM4, NO Vulkan on native road)
  ┌─────────────────────┐  ┌──────────────────────────┐  ┌─────────────────────────┐
  │ 2D Pergola Apps     │  │ Native 3D Games / World  │  │ Pure Compute Apps       │
  │ (CLASS_DISPLAY)     │  │ Simulators (ludus-scene) │  │ (future atrium-compute) │
  └──────────┬──────────┘  └─────────────┬────────────┘  └────────────┬────────────┘
             │ Aqueduct                  │ Aqueduct + shm ring        │ Aqueduct + shm ring
             │                           │ (COPY FIRST, then validate)│ (COPY FIRST, then validate)
             ▼                           ▼                            ▼
  ┌─────────────────────┐  ┌──────────────────────────┐  ┌─────────────────────────┐
  │ frescod (CRITICAL)  │  │ fresco-3d scene worker   │  │ atrium-compute worker   │
  │ • 2D fresco-compute │◄─┤   jail (NO GPU fd!)      │  │   jail (NO GPU fd!)     │
  │ • Display lease     │  │ • Copies & validates     │  │ • Validates DAG/bounds  │
  │ • Direct scanout &  │  │   hostile game edits     │  │ • Orchestrates jobs     │
  │   overlays          │  │ • f64 Anchors, scene DB  │  └────────────┬────────────┘
  │ • Never blocks on   │  │   state, DRS policy      │               │
  │   client fences     │  └─────────────┬────────────┘               │
  │                     │                │ typed ComputeArch /        │ typed ComputeArch ops
  │                     │                │ Gpu3dArch ops (no Vulkan)  │
  │                     │                ▼                            ▼
  │                     │  ┌───────────────────────────────────────────────────────┐
  │                     │  │ Native GPU Executor Jail (1 per app/generation)       │
  │                     │  │ • Holds minted device_fd charged to app (jail, uid)   │
  │                     │  │ • Loads compiled kernels; never compiles them (§1.1)  │
  │                     │  │ • Checks every worker op as hostile, then emits PM4   │
  │                     │  │ • Exports read-only share_fd frames to frescod        │
  │                     │  └──────────────────────────┬────────────────────────────┘
  │                     │                             │
  │                     │  [Road 2 Sidecar: atrium-vk-icd → aqueduct-gpu-direct-worker]
  │                     │                             │               │
  └──────────┬──────────┘                             │               │
             └────────────────────────────┬───────────┴───────────────┘
                                          │ minted device_fd ('A' ABI, Capsicum-clean)
  ┌───────────────────────────────────────▼────────────────────────────────────────┐
  │  Control Plane: today aqueduct-gpu-host (+ frescod sched);                     │
  │                 future dedicated gpu-brokerd (separate spec §7)                │
  │  • Portcullis Doors minting (jail_id + owner_uid + quotas)                     │
  │  • GPU placement & OS federations (Moderamen, memfed, Laminar)                 │
  └───────────────────────────────────────┬────────────────────────────────────────┘
                                          ▼
  ┌────────────────────────────────────────────────────────────────────────────────┐
  │   Kernel: Atrium GPU drivers (future shared atrium-gpu-fe crate, §7) + Display │
  │   • /dev/atrium-gpuNctl, minted device_fd, vm_fd, bo_fd, queue_fd, syncobj_fd  │
  │   • Mandatory security floor: GPU W^X, per-jail quotas, reset charging,        │
  │     LeftoverLocals isolation, VRAM zero-scrub, read-only BO_IMPORT_SHARE       │
  │   • Engines: GFX, MEC Compute, typed COPY (SDMA), future typed VIDEO (VCN)     │
  └────────────────────────────────────────────────────────────────────────────────┘
```

### 1.1 Non-negotiable security invariants

1. **Keep the parser / GPU-executor privilege split:** `fresco-3d` parses untrusted game scene edits and streaming metadata; it **never** holds a GPU `device_fd`. A separate minimal native GPU executor jail (one per app/generation, charged to the app's `(jail_id, owner_uid)`) holds the minted `device_fd` and translates compact typed `ComputeArch`/`Gpu3dArch` commands into PM4. A parsing bug in `fresco-3d` therefore cannot reach raw GPU command submission or kernel ioctls.
   - **The executor treats the worker as hostile.** The split only helps if a compromised `fresco-3d` gains nothing, so the executor copies each worker message into its own memory first and then checks it: op codes, handles, counts, offsets, sizes, resource states and shader identity. A bad message ends that worker's session. This protocol gets its own fuzz test (Step 1.3).
   - **No shader is compiled in the process that holds the `device_fd`.** An app's own shaders are untrusted compiler input. A one-shot jail (`org.atrium.shader-compile`, spawned by the broker over `ASCC` on the app's door with no GPU fd and no network) compiles them and signs the bounded binary plus its manifest with a per-boot 32-byte HMAC-SHA256 key held exclusively in broker memory and passed via sealed read-only `memfd` only to `org.atrium.shader-compile` and `org.atrium.aqueduct.gpu-native` (never to `fresco-3d` / `ludus-worker`); the executor verifies the HMAC and manifest before loading the binary under GPU W^X and persists verified entries in its own `0700` on-disk cache across reboots. System kernels are compiled at build time into read-only verified AOT archives (`ShaderRef::SystemAot`).
2. **Copy-first, validate-second on all shared memory rings (no TOCTOU):** Whenever a game jail writes to a shared-memory edit ring or `memfd`/`MapFile` asset streaming ring, `fresco-3d` **must copy** the bounded slice into worker-private memory *before* validating headers, counts, bounds, or indices and *before* forwarding validated buffers to the executor for SDMA upload. Validating shared memory in place while the game can still mutate it is forbidden.
3. **No cross-app / cross-persona content-hash deduplication oracle:** Per [`tessera-encryption.md`](../spec/tessera-encryption.md), deduplicating GPU assets across unrelated apps or personas by content hash leaks what other apps/personas have loaded. Immutable `BO_SEAL` / `BIND_READONLY` sharing is strictly restricted to:
   - **Signed system or Opifex catalog blobs** (public verified content, with explicit quota attribution to the system/catalog cache), or
   - **Apps within the same persona's key group** (charged to that persona's quota domain).
4. **No user-mode doorbells on turn-managed GPUs:** On GPUs where isolation depends on kernel-serialized turns (e.g., RDNA2 `rdna2-vgq`), clients must never ring hardware doorbells directly. User-mode doorbells remain out of scope until a dedicated spec covers hardware/firmware-scheduled queues without breaking turn isolation.
5. **Conservative LeftoverLocals isolation until proven on silicon:** Compute-unit masks (`COMPUTE_STATIC_THREAD_MGMT_SE*`) are writable by userspace command streams unless hardware/firmware overrides them, and do not cover graphics queues. Until `si_leftover` proves otherwise on R9700 silicon (including graphics queues), RDNA4 must use the same conservative model as RDNA2: **serialized per-jail turns + kernel cleaner** between accounts. RDNA4 has neither today, so untrusted apps stay off it until they are built and proven.

### 1.2 Explicit non-goals & target scope

- **Hardware targets (aligned with [`atrium-gpu-ir.md` §2](../spec/atrium-gpu-ir.md#L45-L53)):** AMD RDNA4 (`GFX12`) and AMD RDNA2 (`GFX10.3`) are the primary targets; Intel Xe/Xe2 is a possible future target (public PRMs). **NVIDIA, Apple AGX, Arm Mali, and Qualcomm Adreno are out of scope** (no public ISA). Keeping render passes logically structured is good hygiene, not an out-of-scope mobile TBDR port.
- **Keep Road 2 (Vulkan compatibility):** Godot, Unreal, and Peregrinus continue using `atrium-vk-icd` → `aqueduct-gpu-direct-worker` as an ordinary minted client.
- **No CUDA binary compatibility and no Linux ROCm/KFD port:** Proprietary NVIDIA runtime libraries and Linux `/dev/kfd` HSA stacks are permanently out of scope.
- **No new shading language:** Slang/GLSL → SPIR-V (or declarative Material Node Graphs) remain the offline authoring frontends feeding `atrium-gir`.

---

## 2. Kernel ABI & driver status (verified against `main`)

### 2.1 Accurate baseline of today's RDNA2 vs. RDNA4 drivers

Today [`atrium-gpu-amd/`](../../atrium-gpu-amd/) carries two separate Rust front-ends (`rs/` for RDNA4, `rdna2/fe/` for RDNA2) and two ABI headers (`include/atrium/gpu_abi_v2.h` and `atrium-gpu-amd/atrium_gpu_amd_abi.h`). Their actual feature state on `main` is:

| Capability / Control | RDNA4 (`rs/`) | RDNA2 (`rdna2/fe/`) | Classification |
|---|---|---|---|
| GPU W^X (`BIND_EXEC` requires `BIND_READONLY`) | Implemented (`rs/bo.rs:348`) | Implemented (`rdna2/fe/vm.rs:767`) | **Mandatory security floor** |
| `FEAT_ACCOUNT_PER_JAIL`, `FEAT_RESET_CHARGED` | Partial (needs R9700 silicon proof) | Implemented & tested | **Mandatory security floor** |
| `FEAT_CACHE_ISOLATED` (`si_leftover` cleaner) | Unproven on R9700 silicon | Implemented & tested (`rdna2_clean.c`) | **Mandatory security floor** |
| Read-only `BO_IMPORT_SHARE` | Partial (`rs/bo.rs` refuses a writable bind only for sealed BOs, not for every import) | Implemented & tested | **Mandatory security floor** |
| Memory zero-scrub before reuse | Implemented & run on the R9700 ([`gpu-security-model.md`](../spec/gpu-security-model.md) §4) | Implemented & tested | **Mandatory security floor** |
| `BO_SEAL` (immutable read-only BO) | Implemented & tested (`rs/bo.rs:566`, `si_client_test.c:4237`) | Missing (`EOPNOTSUPP`) | Shared ABI feature (add to RDNA2) |
| GPU hardware timestamps (`CAPS_GPU_QUERIES`) | Implemented in executor/ICD (`timestamp_valid_bits = 64`) | Offered by executor/ICD (`target.rs`); **unverified on iGPU silicon** | Verify in Stage 1.1 |
| `COPY` (SDMA) typed queue | Missing on RDNA4 | Implemented (`rdna2_sdma.c`, off by default on APU) | Capability-gated |
| `SCHED_V2`, `RESP_LEASE`, `POWERGATE` | Implemented (MES firmware) | `EOPNOTSUPP` (no MES firmware) | Capability-gated |
| `VRAM_EVICT` | Implemented (discrete VRAM) | `EOPNOTSUPP` (unified system RAM APU) | Capability-gated (dGPU only) |
| CWSR wave preemption + `LONG_RUNNING` | Plumbing compiled out (`ATRIUM_MES12_CWSR_HW`) | Not available (turns cap jobs at 100/250 ms) | Capability-gated (preemptible GPUs only) |
| Hardware Ray Tracing | BVH8 (`IMAGE_BVH8_INTERSECT_RAY` in `rt.rs`) | Hardware has BVH4; compiler declines (`emit10.rs:799`) | Capability-gated |
| Cross-device System-RAM `BO_IMPORT_SHARE` + device-neutral `syncobj_fd` | `EXDEV` across devices | `EXDEV` across devices | Future ABI v3 (multi-GPU) |
| `QUERY_TELEMETRY` ioctl | Sysctl-only today | SMU metrics readable | Future ABI v3 |

### 2.2 Per-GPU security floor instead of blanket parity

Full 1:1 ioctl parity between RDNA2 and RDNA4 is the wrong gate: RDNA2 does not use MES firmware scheduling and has unified system RAM (where `VRAM_EVICT` is meaningless). Instead:
- **Every production GPU must pass the mandatory security floor:** GPU W^X, per-jail accounting & quotas, reset charging & 60 s ban, read-only share import, memory zero-scrubbing, and silicon-proven `si_leftover` isolation.
- **Hardware-dependent controls are capability-gated** via `QUERY_CAPS` TLVs (firmware scheduling, discrete `VRAM_EVICT`, CWSR/`LONG_RUNNING`, SDMA `COPY`, BVH8/BVH4 RT, VCN video).
- **Consolidation timing (D4):** Extracting a shared `atrium-gpu-fe` crate and freezing `'A'` ABI v3 happens *after* Stage 1 completes, RDNA2 `rdna2-vgq` (turns + `gfxoff=1` fix) merges, and a dedicated R9700 test card is available — specified in its own follow-on spec (`docs/spec/atrium-gpu-abi-v3.md`).
- **`LONG_RUNNING` vs. turns:** On GPUs with hardware wave preemption (RDNA4 CWSR), `LONG_RUNNING` compute queues run at low priority with heartbeat liveness and yield cleanly to `frescod`. This conflicts with §1.1's turns, so the ABI v3 spec must say how leftover registers, LDS and caches are cleaned when a job is preempted mid-run. On non-preemptible turn-managed GPUs (RDNA2, where jobs are stopped after 250 ms for another account or 100 ms for the compositor), `LONG_RUNNING` is **refused**; long compute workloads must execute as bounded sub-steps yielding at pass boundaries.

---

## 3. Compiler & native HAL (`atrium-gir`, `atrium-rdna4-compiler`, `Gpu3dArch`)

### 3.1 Compiler upgrades (shared by native 2D, 3D, compute, and Road 2)

1. **Install-time / on-disk AOT shader cache ([`gpu-placement.md` §7](../spec/gpu-placement.md#L347-L360)):** Persist compiled binaries keyed by `(ir_hash, target_isa, compiler_version)` in executor/root-owned directories (never app-writable) so warm launches skip recompilation on *both* Vulkan and native paths.
2. **Occupancy-aware register allocation:** Upgrade [`atrium-rdna4-compiler/src/regalloc.rs`](../../atrium-rdna4-compiler/src/regalloc.rs) from bring-up linear scan to liveness-driven VGPR/SGPR allocation and aggressive uniform scalarization (targeting today's 84–112 VGPR fragment/compute shaders).
3. **`atrium-gir` extensions for native 3D & compute:**
   - **GIR-level shader linking:** Generalize `link_rt_uber_gir` ([`rt.rs`](../../atrium-rdna4-compiler/src/rt.rs)) into a standard `atrium-gir` pass that links validated custom user shader functions into system wrapper IR without source text splicing.
   - **Bounded descriptors for user shaders:** User-supplied GIR kernels never receive unchecked 64-bit pointers; they address `Buffer(slot)` and `Grid(slot)` lowered to hardware bounds-checked descriptors (`SQ_BUF_RSRC` / `SQ_IMG_RSRC`).
   - **2×2 quad-shuffle derivatives (`quad_dx` / `quad_dy`):** Support explicit 2×2 pixel-quad compute thread ordering with subgroup/DPP quad shuffles so custom compute material shaders with procedural UVs get accurate texture gradients alongside analytic barycentric gradients for mesh UVs (§4.3).
   - **Native numeric types (for future `atrium-compute`):** Stop widening `F16` to `F32` in [`atrium-gir/src/build.rs:969`](../../atrium-gir/src/build.rs#L969); add native `f16x2`, `bf16`, `fp8`, `f64`, and `Op::CoopMatMulAdd` (`WMMA` on RDNA4 / `DPAS` on future Intel Xe2) when `atrium-compute` starts.
   - **Per-kernel precision metadata:** Carry `-ffast-math` per kernel manifest rather than device-globally so physics/oracle kernels remain deterministic.

### 3.2 Native HAL (`ComputeArch` + `Gpu3dArch`)

Modeled on 2D's 152-line [`fresco-compute/src/gpu.rs`](../../fresco-compute/src/gpu.rs), the native HAL sits between the scene worker and the native GPU executor with **zero Vulkan types**:

- **`ComputeArch` (core substrate — 2D Fresco, compute+RT visualizers, future `atrium-compute`):**
  - Named AOT `Kernel`s with reflection manifests (bindings by name, not Vulkan set/binding numbers).
  - Usage-typed `Buffer`s & `Grid`s (`Static`, `Upload`, `Gpu`, `Readback`, `Sealed`) with slab arenas for large resource counts (lifting prototype 64–256 MiB / 4096-object limits).
  - Retained RT `Scene` (capability-gated on RDNA4+): async BLAS slab allocation, instance table with 24-bit `user_id` + 8-bit `mask`, async refit/rebuild queue.
  - Declarative `Frame` / `Pass` submission with automatic barrier derivation from read/write resource edges, per-pass hardware GPU timestamps (`FrameToken::timings()`), and read-only `BO_EXPORT_SHARE` handoff.
- **`Gpu3dArch: ComputeArch` (small raster extension for 3D games):**
  - Initially implements the exact small set of raster operations behind [`ludus-render/src/device.rs`](../../ludus-render/src/device.rs) (Step 1.3), using GFX10/GFX12 direct & indirect draws (`draw_indexed_indirect` added to GFX10 in `atrium-rdna4-cmd/src/graphics/gfx10.rs`) and unified vertex pulling.
  - If Step 1.4 passes its performance gate, narrows the raster surface to ~5–6 fixed passes (`vis_opaque`, `vis_cutout`, `shadow_opaque`, `shadow_cutout`, `water_refractive`, `blend_forward`) over logical transient attachments.
- **Deterministic host CI without Vulkan:** Compute passes run via `atrium-gir`'s wave32 CPU interpreter, Tier-2 CPU backend, and `gpusim`; if Step 1.4 is adopted, a ~300-line deterministic CPU visibility/depth rasterizer covers host CI without `llvmpipe`.
- **Ludus's Vulkan backend stays, for development only:** `ludus-render/src/vulkan.rs` remains the backend for Linux and macOS development hosts and for the software test gates. Once Step 1.3 passes, Atrium itself runs only the native backend and the Vulkan one gets no feature of its own. Both sit behind `device.rs` and must pass the same reference tests, so a new renderer feature lands in both. It is retired only when the native backend can run those gates without a GPU.

---

## 4. Native retained 3D pipeline (`fresco-3d` / Ludus)

### 4.1 GPU-resident scene database, planetary precision & safe streaming

- **Persistent GPU tables (per app VMID in the native executor):**
  - Immutable `BO_SEAL` / `BIND_READONLY` meshlet/geometry pools and texture mip-page pools (shared strictly within signed system/Opifex catalog blobs or the same persona's key group — §1.1).
  - Mutable instance table (curr + prev transforms, bounds, material ID, shader ID, flags), material table, bindless texture descriptor table, light table, 2-level spatial chunk hierarchy, and optional TLAS/BLAS structures.
- **Large-world / planetary precision (`Anchor` nodes):**
  - Instances, terrain/ocean patches, and simulation domains attach to an `Anchor` carrying `[f64; 3]` world origin and arbitrary local up-vector.
  - Scene Update subtracts `camera_origin` in `f64` once per anchor to emit camera-relative `f32` transforms; combined with reversed-Z `D32_SFLOAT`, one frustum covers millimeter foreground detail to orbital horizons without depth fighting.
- **Safe Game-Jail ↔ `fresco-3d` ↔ Executor dataflow (copy-then-validate):**
  - Game jail and `fresco-3d` both `mmap` signed cooked bundles `O_RDONLY`.
  - Per-frame edits arrive via a bounded shared-memory ring (`COMMIT_RING(tail, version)`): `fresco-3d` **copies** new records into worker-private memory first, validates every index/bound/type, and emits validated patches to the native executor.
  - Dynamic external streams (terrain/GIS/weather tiles beyond static bundles) flow from the app's jailed decoder → `fresco-3d` private copy + validation → executor async SDMA upload under the app's quota.
- **GPU-driven residency feedback:** Culling/shading writes missing `(meshlet_cluster)` and `(texture_id, mip, tile_xy)` IDs into a bounded Residency Feedback Ring; `fresco-3d` streams missing pages asynchronously and LRU-evicts cold pages while keeping 64×64 mip tails resident.

### 4.2 Forward path (Step 1.3) vs. gated visibility-buffer experiment (Step 1.4)

- **Step 1.3 (Forward path on native `'A'` ABI):** Keeps Ludus's current validated rendering model (shadow passes + forward PBR/clustered-light scene pass + blended/particle pass) unchanged so we isolate Vulkan's real cost cleanly.
- **Step 1.4 (Visibility-buffer + tile-classified compute shading — conditional on Step 1.1 overdraw measurements and D8):**
  - *Stage 0 (Compute):* Drain validated edits, evaluate `f64` anchors, skinning/deformers, optional BLAS/TLAS refit, Hi-Z/frustum cull, indirect draw generation, light clustering.
  - *Stage 1 (Shadow & Opaque Visibility):* Fixed `shadow_opaque`/`shadow_cutout` (retired on RT tiers) and `vis_opaque`/`vis_cutout` writing packed `(instance_id, prim_id)` + reversed-Z depth.
  - *Stage 2 (Tile-Classified Opaque Compute Shading):* Classify 8×8/16×16 tiles by `material_shader_id` and `DISPATCH_INDIRECT` one lean AOT compute kernel per active material.
    - *Honest trade-off:* This eliminates opaque fragment quad overdraw and removes raster PSO permutations per material, **but** a tile touching $k$ distinct materials dispatches $k$ times, and the compute kernel still carries lighting plus vertex fetch and barycentric interpolation. Step 1.4 must prove on silicon (`≥ 25%` faster scene pass) that the net win outweighs that cost.
    - *Exact derivatives:* Analytic barycentric differentials feed hardware `IMAGE_SAMPLE_D` for mesh UVs; custom procedural UVs use 2×2 quad-ordered compute dispatch with GIR `quad_dx`/`quad_dy` or explicit `sample_grad`/`sample_lod` (§3.1).
    - *Free motion vectors & RT tiering:* `prev` + `curr` transforms yield exact analytic motion vectors; on RDNA4+, shading dispatches invoke inline `IMAGE_BVH8_INTERSECT_RAY` for RT shadows/reflections.
  - *Stage 3–5:* Refractive water & sorted translucent/particle forward pass → bounded compute atmosphere/volumetrics/SDF/splat render layers → reconstruction/post-process → read-only `BO_EXPORT_SHARE` ring (3 buffers) to `frescod`.
- **Pre-allocated transient VRAM arena:** Allocated at `SETTLE` for 100% max view extent (aliased across non-overlapping pass lifetimes) so DRS changes or shadow cascades never allocate mid-frame.
- **Artistic Stability Contract:** Look-preserving OS improvements apply automatically within the CPU reference oracle tolerance; look-changing upgrades (new GI/tone-mapper/AA) are pinned by declared scene profile version.

### 4.3 Custom shaders & retained `ComputeGraph`s

Custom shaders are **standalone GIR-linked functions** (retiring [`ludus.md` §9.20](../spec/ludus.md#L2172-L2226)'s text-splicing into `scene.frag`):
- **Material / Surface (`SurfaceInput -> SurfaceParams` for PBR, or `LitSurfaceInput -> linear RGB` for NPR):** Linked at GIR level into the shading kernel; supports analytic mesh-UV derivatives and either 2×2 quad-shuffle derivatives (`quad_dx`/`quad_dy`) or explicit `sample_grad`/`sample_lod` for procedural UVs; runnable directly in `fresco-3d`'s CPU reference oracle via `atrium-gir`'s interpreter.
- **Geometry Deformer (`(Vertex, own, time) -> (pos, normal, tangent)`):** Runs in Stage 0 compute so shadows, visibility, motion vectors, and RT BLAS refit see deformed geometry automatically.
- **Compute Render Layer (Stage 4) & View Post-Process (Stage 5):** Bounded compute passes for volumetrics, SDFs, Gaussian splats, or object-ID outlines/grading.
- **Retained `ComputeGraph` (simulations & FSI):** Declarative DAG of `ComputeKernel` dispatches over `DataBuffer`/`DataGrid` + bounded `Repeat` loops (`SimClock::PerFrame` or `SimClock::FixedStep`), supporting both bounded async CPU `SIM_RESULT` readbacks and in-GPU two-way fluid-structure interaction (e.g., stiff rigid-body integration inside a wave CFD step) plus clamped GPU-generated indirect geometry. On non-preemptible GPUs, `FixedStep` graphs are bounded per pass to respect turn time caps (§2.2).
- **Two-tier trust & reset resilience:** Signed Insula titles may ship bounded `ComputeGraph`s and GIR stages (compiled in the one-shot compile jail of §1.1 into `READONLY|EXEC` code inside the title's executor VMID); untrusted runtime UGC/mods are restricted to statically loop-free declarative Material Node Graphs and bounded Deformers. Mutable sim buffers declare `Persistence::Transient` or `Persistence::Checkpointed` (`SIM_STATE_LOST(gen)` on VRAM loss).

---

## 5. System quality control (Curia Target FPS), capabilities, Display/VCN, Fenestra & Artifex

- **Curia Target FPS & Quality Controller:** Replaces per-game "Advanced Graphics" menus with two Curia controls (global default + per-game override): **Target Smoothness** (`Match Display / VRR`, `60`, `120`, `Battery`) and **Quality Bias** (`Fidelity`, `Balanced`, `Responsive`, or `Fixed / Exact` for CAD/QA). Pergola 2D HUD/UI stays at 100% native resolution. Inside `fresco-3d`, a two-speed controller reads GPU hardware timestamps + read-only SMU clock/throttle telemetry to adjust continuous levers per frame (DRS `100% → 65%` over the pre-allocated arena, RT ray budget, LOD error) with asymmetric hysteresis and coarse discrete tiers only on load/sustained posture shifts.
- **Two-tier capability discovery (no hardware fingerprinting):** Kernel → executor via `QUERY_CAPS` TLVs (adding `CAP_HW_COMPUTE`, retiring `CAP_VULKAN_EXTENSIONS`); worker → app via versioned `QUERY_CAPS` TLV reporting budgets, visual profiles, custom hooks, numeric tiers, and coarse performance tier — **never PCI IDs or microarchitecture quirks**, preserving relocatability ([`gpu-placement.md` §6.3](../spec/gpu-placement.md#L223-L293)).
- **Vendor & engine extensions:** Signed pure GIR + sealed Tessera weights for upscalers/denoisers and `Public`/`TitlePrivate`/`VendorShared` declarative scene ops; **zero arbitrary host `.so`/`dlopen`** in `frescod`, `fresco-3d`, executors, or the broker.
- **Display ABI 3.x & VCN:** Multi-plane atomic commits, YUV (`NV12`/`P010`) overlay scanout, linear `RGBA16F` / 10-bit PQ HDR output, fullscreen direct scanout bypass of read-only `share_fd` + `syncobj_fd`, and typed kernel-written `VIDEO_DEC`/`VIDEO_ENC` VCN queues inside zero-capability decoder/encoder jails.
- **Fenestra remote 3D ([`fenestra.md` §7.2a](../spec/fenestra.md#L639-L706)):** Automatic selection between scene-graph forwarding (low-bandwidth CAD/maps), host-rendered hardware AV1 stream (heavy games/RT), and hybrid local HUD + remote 3D stream.
- **Artifex GPU Inspector:** Per-pass hardware timestamps (`FrameToken::timings()`), pass buffer viewer, pixel picker `(instance_id, prim_id, material_id, VGPRs)`, and CPU wave32 step-debugging of any pixel's custom GIR shader via `atrium-gir`'s interpreter.

---

## 6. Stage 1 — Isolated measurement & validation plan (runs on today's ABI)

**Hardware prerequisite:** iGPU steps (1.1–1.4) require **`girivs-ubuntu` recovery** (currently on hold after hang). All Stage 2/3 R9700 silicon gates require a **dedicated non-display R9700 test machine** (`docs/HANDOFF.md` rules out the host-display R9700 on `girivs-ubuntu`).

Stage 1 runs entirely on **today's existing `'A'` ABI** (no kernel ABI v3 freeze first) and changes **one variable per step**, with ≥ 3 controlled runs per arm on a quiet host (`scripts/lib/gate.sh`, `AGENTS.md`):

| Step | What changes (one variable) | What we measure & exit condition |
|---|---|---|
| **1.1 Measure current renderer** | Add hardware GPU timestamp queries to `ludus-render` (verifying `CAPS_GPU_QUERIES` on the iGPU) + run an A/B depth pre-pass experiment on the 1080p lit yard. | Separates true GPU execution time from CPU/Vulkan/IPC submission time in the `22.3 ms` frame, and measures what hidden fragments cost: the scene pass without a pre-pass, against the colour pass alone when depth is already filled in. **Step 1.4 runs only if that difference is `≥ 25%` of the scene pass.** If the pre-pass pays for itself, it joins the forward renderer. |
| **1.2 Precompiled shader cache at launch** | Persist compiled AOT shader binaries on disk per [`gpu-placement.md` §7](../spec/gpu-placement.md#L347-L360) inside executor-owned storage (helps both Vulkan and native roads). | Measures exact warm-launch reduction vs. the `0.53–0.56 s` two-frame startup (`0.35–0.47 s` small levels) without changing the renderer. |
| **1.3 Native direct backend behind `ludus-render/src/device.rs`** | Swap **only** the backend: keep the two-process parser/executor split (`fresco-3d` holds no GPU fd; minimal native executor jail holds minted `device_fd`) and keep Ludus's exact forward rendering passes. Replace `vulkan.rs` → `atrium-vk-icd` → Vulkan wire with compact native `ComputeArch`/`Gpu3dArch` ops on today's `'A'` ABI. | **Go/no-go (D8, architecture-led bar):**<br>• Matches `fresco-3d` CPU reference within published tolerance.<br>• Preserves parser/executor split; `si_quota`/`si_privreg`/`si_leftover` pass.<br>• The worker-to-executor protocol passes its own fuzz test (those three test the driver, not this protocol).<br>• **Median frame time at most `3%` slower** than Vulkan on the 1080p lit yard, both arms alternating in one boot, ≥ 3 runs/arm; p95 and p99 reported. Records exact frame time, CPU time, and memory delta honestly. |
| **1.4 Visibility buffer + tile compute shading (conditional)** | Run **only if** Step 1.1 finds hidden fragments cost `≥ 25%` of the scene pass, on whichever backend won Step 1.3. Add GFX10 `draw_indexed_indirect` (`atrium-rdna4-cmd/src/graphics/gfx10.rs`) and test the 2-pass visibility + tile-classified compute shading path against the best forward pass (with the depth pre-pass, if 1.1 kept it). | **Go/no-go (D8, strict perf bar):**<br>• Matches CPU reference within published tolerance.<br>• **≥ 25% faster scene pass** on silicon (≥ 3 runs/arm). Otherwise Ludus stays on forward rendering (on the native backend if 1.3 passed). |

### 6.1 Stage 1 As-Built & RDNA2 Silicon Results (2026-12-29)

All three Stage 1 silicon gates passed on the AMD RDNA2 iGPU (`gfx1036`, `girivs-ubuntu`, `ATRIUM-NODEBUG`, `atrium_gpu_amd_rdna2.ko` md5 `e00b947687c52c1250b1f02e9c9aa55d`):

- **Gate 1.1 (Overdraw & GPU Hardware Timestamps — `5/5 PASS`, `ludus-stage1-igpu` `9/9`):**
  - Adapter: `atrium-vk-icd (amd:4150)`, GPU timestamp calibration median **`0.9301`** (within `[0.5, 2.0]`), A/B depth pre-pass pixel parity **`1/1`**.
  - Scene pass GPU median: **`10,412 µs`** (single-pass forward) → **`124 µs` (depth pre-pass) + `8,779 µs` (colour) = `8,903 µs`** (**`+14.5%` net faster**).
  - Hidden-fragment share on the baseline lit yard: **`15.7%`** (`< 25%` D3 threshold).
  - **Outcome:** reverse-Z depth pre-pass is **enabled by default** in `ludus-render` (`Renderer::new` and `ludus-worker`); Step 1.4 visibility buffer remains deferred on this simple scene and will be revisited against dense multi-layer overdraw workloads (`benchmarks/atrium-bevy-bench`).
- **Gate 1.2 (Jailed Persistent Shader Cache — `ludus-guest` `12/12`, `ludus-jails` `57/57 PASS`):**
  - Executor adopts broker-opened `0700` dirfd at fd 4 via `portcullis/jaild` post-attach `extra_dir_passes` (satisfying FreeBSD `chroot_refuse_vdir_fds`).
  - Cold Play 1: **7 compiles, 0 disk hits, 0 rejects, 7 `.bin` persisted**; Warm Play 2: **0 compiles, 7 disk hits, 0 rejects**; app/worker jails have no cache mount and get `EACCES` on `ls`/`read`/`write`/`symlink`.
- **Gate 1.3 (Alternating Vulkan vs. Native, 3×600 frames `1920×1080` lit yard — `8/8 PASS`):**
  - **Vulkan (`atrium-vk-icd`):** median **`218,373 µs`** (GPU `10,403 µs`, CPU `21,267 µs`, Peak RSS **`210.8 MiB`**).
  - **Native (`atrium-native-gfx1036`):** median **`60,811 µs`** (GPU `9,503 µs`, CPU `10,728 µs`, Peak RSS **`98.0 MiB`**).
  - **D8 ratio (readback-dominated caveat):** total frame ratio was `0.2785×` (`-72.15%`, bar `≤ 1.03×`), **caveated** because headless `ludus-yard` defaulted to `Readback::Check` without `ATRIUM_VK_DIRECT_MAP=1` on the Vulkan arm (making total frame time readback-dominated). The readback-independent signals still clearly favor native: **pure GPU `-8.7%`**, **CPU `-49.6%`**, and **Peak RSS `-53.5%`**. `ludus-worker` now supports `--readback none|shown|check` / `LUDUS_READBACK` and `scripts/ludus-stage1-guest-vm.sh` defaults to symmetric `STAGE1_READBACK=none` (and sets `ATRIUM_VK_DIRECT_MAP=1` on Vulkan when reading back) for the next RDNA2 silicon rerun.
  - Hardware `pixel-reference` **`4/4`** (using read-only `MAP_SHARED` `mmap` for FreeBSD RDNA2 `ShareFile` fds), `si_quota` PASS, `si_leftover` (`excl`/`dummy`/`slots`, 3 `GATE PASS`) PASS, `si_privreg` PASS (guest survived `286 ms` mode-2 reset and detached cleanly), `fuzz_wire` PASS, `gpu-fds = 0`, `cleans 7→13 (longest-ms 0→0)`.
  - **Outcome (D1):** Atrium (`#[cfg(target_os = "freebsd")]`) default backend in `ludus-worker` is flipped to **`native`**; Linux/macOS dev hosts keep **`vulkan`** by default (with `--backend vulkan` / `LUDUS_BACKEND=vulkan` retained for Road 2 compat and software test gates).

### 6.2 Stage 3A + 3B As-Built — System Quality Control & Zero-Allocation DRS (2026-12-29)

Implemented §5 System Quality Control host-verifiable end-to-end across Curia, `gpu-brokerd`, `atrium-gpu-native-proto`, `atrium-gpu-native-executor`, `ludus-render`, and `ludus-worker` (**Gate 3A/3B `scripts/native-quality-host-check.sh`: 7/7 PASS**):

- **AGNP Wire, Validator & Sealed 48-Byte Attestation Tail (`atrium-gpu-native-proto`):** Added `CAP_DYNAMIC_RENDER_SCALE`, `Opcode::GetTargetBudget = 0x0015`, `Opcode::SetRenderScale = 0x0016`, `Opcode::ReplyTargetBudget = 0x8015`, `QualityBias` (`Fidelity | Balanced | Responsive | Fixed`), `ThermalTier` (`Nominal | Warm | Throttling | Critical`), `TargetBudget` (`target_frame_us <= 1_000_000`), and `ATTESTATION_KEY_GEN_BUDGET_BYTES = 48` (`key[32] || key_gen_le[8] || target_frame_us_le[4] || quality_bias[1] || thermal_tier[1] || reserved[2]`) with validated `TargetBudget::{encode_sealed_tail, decode_sealed_tail}`. `SessionValidator` bounds `SetRenderScale` strictly to `1..=surface` and poisons the session on violation.
- **Zero-Allocation DRS Executor (`atrium-gpu-native-executor`):** Both `CpuBackend` and FreeBSD `GpuBackend` accept the 32-, 40-, or 48-byte sealed startup memfd (`ATRIUM_SHADER_ATTEST_KEY_FD` / `ATRIUM_SHADER_ATTEST_KEY_FILE` / jailed fd 5), failing closed on invalid sizes/tags/reserved bytes and applying the broker-supplied `TargetBudget` before Capsicum confinement. `depth_prepass` and `scene_colour` emit dynamic `(render_width, render_height)` viewports/scissors via `SubpassPm4Spec::viewport` with zero BO reallocation, `Show` upscales `[0..rw, 0..rh]` to full `(w, h)` (bilinear sampler on scaled frames, 1:1 bit-exact nearest at native scale), and `pass.show == None` performs zero-allocation reverse-order in-place upscaling. `GpuBackend::get_target_budget()` polls ABI v3 `QUERY_TELEMETRY` `out_thermal_tier` with a 250 ms cache.
- **Broker Policy Resolution & Sealed Delivery (`gpu-brokerd`):** Extended `/var/db/atrium/<user>/gpu-policy.toml` with bounded `[apps."<app_id>"]` overrides (`MAX_POLICY_APPS = 256`, `O_NOFOLLOW`, `<= 16 KiB`), authoritative `AuthoritySnapshot::resolve_owner_and_app_for_door` lookup over `portcullis-ipc` (mapping both primary app jails and `worker_jails` with synthetic per-app UIDs to their human `owner` and unsanitized `app_id` without mounting `/etc/pwd.db` into the broker jail, with `getpwuid_r` + unambiguous sanitized jail-slug fallback for standalone tests), and `AttestationKey::dup_for_native_worker(budget)` minting a fresh sealed read-only 48-byte `memfd` on existing fd 5 (`descriptors = 3`, zero `portcullisd` policy changes, volatile stack zeroization) while `org.atrium.shader-compile` stays on 40 bytes.
- **Two-Speed Quality Controller & Live Worker Sync (`ludus-render`, `ludus-worker`):** Implemented `QualityController` (fast asymmetric hysteresis DRS with `[78%, 90%]` deadband, slow outer loop for `shadow_scale`/`lod_bias` with full `Critical -> Warm -> Nominal` recovery, even-pixel quantization, and `QualityBias::Fixed` lock), `Renderer::set_live_quality_sync(bool)` (immediate sync + 1-second periodic `GetTargetBudget` refresh for live ABI v3 thermal transitions), and `--quality auto|fixed` / `LUDUS_QUALITY` in `ludus-worker` (defaulting to `auto` on interactive displayed runs and `fixed` on headless/`--dump-last`/benchmark/probe runs so golden pixel checks and fixed-resolution benchmarks stay bit-exact).
- **Curia Settings UI (`curia`):** Added **Target smoothness** (`Match Display`, `60 FPS`, `120 FPS`, `Battery`) and **Quality bias** (`Fidelity`, `Balanced`, `Responsive`, `Fixed`) segmented controls to `GameModePage` (`<= 1` `accent_fill` CTA per window), persisted in `game-mode.toml` and atomically mirrored (`O_CREAT | O_EXCL`, `0644`, rename, canonically re-rendering validated `[apps.*]` stanzas) to `/var/db/atrium/<user>/gpu-policy.toml`.
- **Live RDNA2 Silicon DRS Verification (2026-12-30, `girivs-ubuntu`, `atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6`):** With `/var/db/atrium/atriumdev/gpu-policy.toml` set to `target_smoothness = "120"`, `quality_bias = "responsive"`, `atrium-gpu-brokerd` delivered the sealed 48-byte memfd on fd 5 to `org.atrium.aqueduct.gpu-native`; `ludus-worker --quality auto` logged `quality: auto target_frame_us=8333 bias=Responsive thermal=Nominal`, rendered 182 frames (`1920×1080`, median `61.45 ms` vs. `63.53 ms` on `--quality fixed`), and kept identical BO footprint (`device-bytes-at-open 183140`, `device-bytes-at-end 1161380` on both arms — zero BO reallocation). Live ABI v3 `QUERY_TELEMETRY` thermal-tier transitions await Step 2b.3 (`atrium-gpu-fe` on RDNA2) and R9700.

### 6.3 Engine Adapter As-Built — `bevy-atrium` & `atrium-bevy-bench --features atrium-native` (2026-12-29)

Built the clean-room Bevy 0.20 retained 3D scenegraph adapter crate (`bevy-atrium`) and wired `--features atrium-native` into the cross-platform heavy 3D stress benchmark (`benchmarks/atrium-bevy-bench`), verified on the host with zero `wgpu`, zero `winit`, and zero Vulkan (**`scripts/bevy-atrium-host-check.sh`: 6/6 PASS**):

- **Clean-room ECS → Retained 3D Adapter (`bevy-atrium`, `#![forbid(unsafe_code)]`):** Translates Bevy `0.20.1` (`default-features = false`, `features = ["std", "3d_api"]`) worlds directly into content-addressed `fresco_3d::Snapshot` values and submits them through `ludus_render::Renderer<NativeDevice>` to `atrium-gpu-native-executor` (AGNP). Uses pure-Rust `blake3` (`features = ["pure"]`) so `bevy_asset` cross-compiles cleanly to both `x86_64-unknown-freebsd` and `aarch64-unknown-freebsd` with zero C cross-compiler requirement.
  - **Bounded, Content-Addressed Asset Cache (`RetainedAssetCache`):** Deduplicates Bevy `Mesh` (`Geometry`, indexed `U16`/`U32` + non-indexed + `f64` smooth auto-normals) and `Image` (`Texture`, RGBA8 + BGRA8 swizzle) assets via SHA-256 into `Arc<Geometry>` / `Arc<Texture>` shared across frames with zero per-frame re-upload, invalidating modified/removed assets via `AssetEvent` cursors and bounded by `MAX_CACHED_MESHES = 1_536`, `MAX_CACHED_TEXTURES = 1_024`, `MAX_MESH_VERTICES = 1 << 20`, `MAX_FRAME_PLACEMENTS = 8_192`, and `MAX_FRAME_TRIANGLES = 1 << 20`.
  - **Fail-Closed Extraction & Lighting:** Extracts `Affine3A` transforms directly (preserving shear without calling `GlobalTransform::compute_transform()`), rejects singular/NaN/`> 1e6` transforms and degenerate cameras, respects `Visibility`/`InheritedVisibility`, maps linear `AtriumMaterial` (`AtriumMaterial::srgba_to_linear`, `AtriumAlpha::Opaque | Cutout(f32) | Blended`) to clamped finite `fresco_3d::Finish`, and translates `Camera3d`, `GlobalAmbientLight`, `DirectionalLight`, `PointLight`, and `SpotLight` (clamped finite radiance/irradiance, bounded by `fresco_3d::MAX_LIGHTS` and `MAX_SHADOWED`).
  - **System Quality Control & Atomic Output:** `AtriumNativePlugin` orders `AtriumRenderSet` strictly `.after(TransformSystems::Propagate)`, drives `Renderer::set_live_quality_sync` (`QualityMode::Auto` / `QualityMode::Fixed`), supports both brokered socket and spawned CPU executor transports, and writes `P6` PPMs atomically via `O_CREAT | O_EXCL` (`0600`) sibling temp files + `rename`.
  - **E2E Verification (`bevy-atrium/tests/retained_pipeline.rs` — 4/4 PASS):** Verifies camera/shear/singular `Affine3A` math, mesh/texture cache identity and atomic PPM symlink safety, same-frame `TransformSystems::Propagate` + `Visibility::Hidden` + untextured extraction + `AssetEvent::Modified` invalidation + HDR clamping, and live Bevy 0.20 PBR + textured wall + alpha-cutout foliage + translucent geometry + sun/point/shadowed-spot lights + `ThermalTier::Throttling` DRS rendering through live `atrium-gpu-native-executor --backend cpu` with `compiles = 0`.
- **Heavy 3D Stress Benchmark Wiring (`benchmarks/atrium-bevy-bench`):** Added `--no-default-features --features atrium-native` (`AtriumMaterialBank` with 1:1 linear-space PBR/cutout/translucent parity to `DesktopMaterialBank`, `--dump-ppm`, `--shaders`, `--shadow-side`, `--quality auto|fixed`, `--depth-prepass on|off`, and fail-closed rejection of desktop-only `--gltf`/`--mode interactive`), keeping `--features desktop` (Linux/macOS wgpu comparison arm) and `--features atrium-core` intact. Live gate run (`preset=low`, `160×90`, 84 opaque + 16 cutout + 8 translucent meshes, 17,048 tris, 15 PBR materials, 7 point + 1 shadowed spot light) rendered cleanly through `atrium-native-cpu` (`compiles = 0`, 3,901 distinct RGB colors, 14,400/14,400 lit pixels) with `0` license failures across `443` (`bevy-atrium`) and `552` (`atrium-bevy-bench`) crate versions.
- **RDNA2 Native Silicon vs. Linux Desktop `wgpu` Benchmark & Decision D3 (2026-12-30, `1920×1080`, 300 frames + 30 warmup, 3 runs/preset, `--quality fixed`):**

  | Preset (meshes / tris / lights) | Linux `wgpu` RADV (`R9700 GFX1201`, 64 CU, headless) | Atrium Native AGNP (`RDNA2 gfx1036`, 2 CU, jailed `gpu-brokerd`, `--depth-prepass on`) | Notes |
  |---|---:|---:|---|
  | `low` (108 / 17,048 / 8) | **1.56 ms** (p95 2.40 ms, 592.8 fps) | **44.19 ms** (p95 52.98 ms, p99 68.99 ms, 23.4 fps) | `100%` non-black, 24,511 sampled RGB |
  | `med` (365 / 52,480 / 24) | **2.58 ms** (p95 4.51 ms, 348.7 fps) | **70.93 ms** (p95 100.96 ms, p99 110.59 ms, 13.5 fps) | `100%` non-black |
  | `high` (779 / 110,328 / 48) | **3.11 ms** (p95 6.30 ms, 283.5 fps) | **85.45 ms** (p95 105.30 ms, p99 108.98 ms, 11.6 fps) | `100%` non-black, 29,393 sampled RGB |
  | `extreme` (1,831 / 252,424 / 96) | **3.62 ms** (p95 7.26 ms, 256.0 fps) | **101.25 ms** (p95 114.56 ms, p99 118.24 ms, 10.1 fps) | `100%` non-black, 26,250 sampled RGB |
  | `high --depth-prepass off` (Decision D3 A/B) | — | **337.94 ms** (p95 399.00 ms, p99 432.64 ms, 2.9 fps) | **3.95× slower** (`+295.5%` / `-74.7%` saved by pre-pass) |

  - Hardware difference note: Track 1 ran on the discrete 64-CU RDNA4 Radeon AI PRO R9700 (`GFX1201`) while Track 3.4 ran on the 2-CU integrated Granite Ridge RDNA2 iGPU (`gfx1036`, 32× fewer CUs, shared system DDR5, and per-frame CPU `Readback::Shown` enabled during that initial bring-up run); matched-hardware RDNA4 comparison runs in Track 5 on a dedicated non-display R9700.
  - **Decision D3 outcome:** On dense multi-layer Bevy `high`, reverse-Z depth pre-pass cuts total frame time by **`74.7%` (`3.95×` faster: `337.94 ms -> 85.45 ms`)**, easily clearing the `>= 25%` overdraw threshold and confirming both that reverse-Z depth pre-pass stays on by default and that dense scenes warrant future Step 1.4 visibility-buffer evaluation.
- **Readback-Free Timed Benchmarking, Pass Telemetry & Live `frescod` SHM Presentation (2026-12-30):**
  - **`Readback::None` + on-demand `Renderer::read_shown_last()` (`ludus-render`):** Added `Readback::None` across `device.rs`/`scene.rs`/`native.rs`/`vulkan.rs` with zero AGNP wire changes, eliminating the unconditional 8.3 MiB/frame synchronous GPU→CPU copy during headless timed runs while allowing `bevy_atrium::capture_last_frame()` to read the final already-rendered shown surface once for `--dump-ppm`.
  - **CPU/GPU Pass & Present Telemetry (`bevy-atrium`, `atrium-bevy-bench`):** Enabled `time_parts = true` and deferred report emission until `PostUpdate.after(AtriumRenderSet)`, emitting `depth_prepass`, `per_frame_readback`, `cpu_parts_us` (`shadow`, `scene`, `copy`, `read`), `gpu_parts_us` (`shadow`, `depth_prepass`, `scene_colour`, `show`), and `present_hand_over_us` (`copy`, `messages`, `wait`) via hardened `O_CREAT | O_EXCL` (`0600`) atomic JSON writes.
  - **Live `frescod` SHM Top-Level Window (`ludus-render/src/display.rs`, `bevy-atrium`, `atrium-bevy-bench`):** Added `Display::open_toplevel` / `connect_toplevel` / `open_default_toplevel` reusing the double-buffered sealed-`memfd` `Ring` (`OP_SLOT_SET_SHM` + sanitized window title) and wired `AtriumPresentTarget` + `--present` / `--fresco-socket <PATH>` (failing closed on non-`atrium-native` builds and exiting cleanly on `CloseRequested`), keeping `bevy-atrium` `#![forbid(unsafe_code)]`.
  - **Verification:** `ludus-render` lib **32/32 PASS** (incl. mock-`frescod` SHM, HiDPI 2× scale, fail-closed bounds/`window_id==0`, `CloseRequested`, and pre-render `read_shown_last` refusal) + dual-arch FreeBSD checks, `scripts/bevy-atrium-host-check.sh` **6/6 PASS** (`bevy-atrium` **6/6** incl. positive-controlled `cpu_parts[3] == 0 -> 1 -> 2` readback/invalidation test and mock-`frescod` SHM close/telemetry preservation, `atrium-bevy-bench` **9/9** on `atrium-native`/`atrium-core`/`desktop`, live `readback_count=0` + PPM verification, license audit `0` failing), and `scripts/native-quality-host-check.sh` **7/7 PASS**.
  - **RDNA2 Readback-Free Re-Measure (`Readback::None`, `cpu_parts_us.read.count == 0`, 2026-12-30, `atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6`, `1920×1080`, 3×300 frames, `--quality fixed`, quiet `loadavg 0.11`):**

    | Preset (`Readback::None`) | Total Frame Median (p95 / p99, FPS) | GPU `shadow` | GPU `depth` | GPU `scene` | GPU `depth+scene` | GPU `show` |
    |---|---:|---:|---:|---:|---:|---:|
    | `low` | **37.01 ms** (44.76 / 61.19, 28.4 fps) | 0.05 ms | 0.56 ms | 28.93 ms | **29.49 ms** | 1.44 ms |
    | `med` | **63.48 ms** (92.17 / 103.70, 15.1 fps) | 0.35 ms | 1.11 ms | 47.09 ms | **48.20 ms** | 1.44 ms |
    | `high` | **78.11 ms** (97.39 / 102.65, 12.7 fps) | 0.53 ms | 1.81 ms | 52.95 ms | **54.77 ms** | 1.44 ms |
    | `extreme` | **93.66 ms** (106.59 / 110.54, 10.9 fps) | 0.90 ms | 2.93 ms | 50.67 ms | **53.60 ms** | 1.44 ms |
    | `high --depth-prepass off` (D3) | **330.61 ms** (391.51 / 425.98, 3.0 fps) | 0.53 ms | 0.00 ms | 303.14 ms | **303.14 ms** | 1.45 ms |

    - Removing per-frame CPU readback trimmed `~7.0–7.6 ms/frame` across every preset; pure GPU reverse-Z pre-pass speedup on `high` is **`5.54×` (`-81.9%`: `303.14 ms -> 54.77 ms`)**. Live `--present` smoke against headless split-mode `frescod` confirmed socket connection (`org.atrium.fresco.renderer` bundle required in guest for full split window creation).

### 6.4 Step 1.4 As-Built — Visibility Buffer + Tile-Classified Compute Shading (2026-12-30)

Following Decision D3 (`74.7%` overdraw savings on Bevy `high`, §6.3), implemented the full two-pass **Visibility Buffer + 8×8 Tile-Classified Compute Shading** pipeline end-to-end across `atrium-rdna4-cmd`, `ludus-render/shaders`, `atrium-shader-compile`, `atrium-gpu-native-proto`, `atrium-gpu-native-executor`, `ludus-render`, `bevy-atrium`, and `benchmarks/atrium-bevy-bench`, kept **OFF by default** per Decision D8 until RDNA2 silicon measurements clear the `>= 25%` faster scene-pass bar:

- **GFX10.3 & GFX12 Indirect Draw / Indirect Dispatch (`atrium-rdna4-cmd`):** Enabled GFX10.3 (`gfx1036`) indirect draws (`draw_indirect`, `draw_indexed_indirect`) and added GFX10.3 + GFX12 `dispatch_indirect` / `emit_dispatch_indirect_gfx` (tagging `COMPUTE_*` `SET_SH_REG`, `SET_BASE(1, indirect_va)`, and `DISPATCH_INDIRECT` with `shader_type = 1` on graphics-ring streams so the CP updates the compute indirect base register, plus `PFP_SYNC_ME` after `CS_PARTIAL_FLUSH` + `ACQUIRE_MEM`).
- **58-Entry AOT VisBuf Shaders (`ludus-render/shaders/vis*.{vert,frag,comp}`, `atrium-shader-compile`):** Added `SystemShaderId(49..=58)` (`vis.vert`, `vis.rows.vert`, `vis.cut.vert`, `vis.cut.rows.vert`, `vis.frag`, `vis.cut.frag`, `vis_classify.comp`, and specialized `vis_shade.{plain,bare,finish}.comp`), validated with `spirv-val --target-env vulkan1.2` and compiled to **0 register spills** on both `Target::Gfx1036` and `Target::Gfx12`.
  - Uses **homogeneous clip-space perspective-correct barycentrics** (`h_i = vec3(c_i.x, c_i.y, c_i.w)`, `e_0 = cross(h_1, h_2)`, `lam = u / sum(u)`) and analytic screen-space derivatives `(dlam_dx, dlam_dy)` so near-plane-clipped triangles (`c.w <= 0`) shade accurately with zero `c.w` division and analytic mip LOD / tangent-frame normal mapping.
  - Enforces flat structured SSBO bounds guards (`max_verts`, `max_rows`, `max_tiles`) before all vertex-pulling and instance-row loads so peer-controlled index buffers cannot trigger OOB GPU VA reads or `u32` multiply overflow.
- **AGNP Wire & Fail-Closed Native Executor (`atrium-gpu-native-proto`, `atrium-gpu-native-executor`):**
  - Added `CAP_VISBUF = 1 << 5`, `Opcode::SetVisbuf = 0x0017`, and `Request::SetVisbuf { enabled: bool }` (strict 1-byte boolean decoding; fail-closed when `CAP_VISBUF` is absent or the AOT archive lacks IDs `49..=58`).
  - Added `SubpassKind::VisBuf`, `EncodedDraw::non_indexed`, bindless descriptor array emission (`build_descriptor_table_with_arrays`), `pack_cs_user_sgprs`, and `emit_visbuf_compute_pm4` (`pm4.rs`).
  - **`GpuBackend` (`gpu_backend.rs`):** Pre-allocates all VisBuf BOs inside `GpuSurface` (`GpuVisBufSurface`, zero per-frame allocations, torn down before `sync`/`vm`/`gpu` in `Drop`/`reset_session`), partitions opaque/cutout eligible draws (`stride <= 1020`, validated UV/normal/cutout offsets and VB/IB/Rows bounds) vs. trailing forward draws (skinned, custom `Stage`, translucent `Sheer`, particles, wide-stride), packs 256-byte `VisDrawMeta[]` + bindless VB/IB/Rows/Tex tables, emits Stage 1 (`DRAW_INDEX_AUTO` vertex-pulling -> `Rg32Uint` + reverse-Z `D32Sfloat`) → Stage 2 (`vis_classify.comp` over full `(w, h)` clearing DRS margins and binning active 8×8 tiles per class) → Stage 3 (`3× DISPATCH_INDIRECT` `vis_shade.{plain,bare,finish}.comp`) → Stage 4 (trailing forward draws over the same depth/colour targets). Fails closed on incompatible `depth_prepass` or `depth_equal` trailing pipelines.
  - **`CpuBackend` (`cpu_backend.rs`):** Validates live VisBuf raster + compute PM4 packets and executes a bit-for-bit aligned software VisBuf rasterizer + 8×8 tile classifier + homogeneous clip-space shading pass reusing `shade_scene_fragment`, plus trailing forward draws and fail-closed `depth_prepass`/`depth_equal` guards.
- **A/B Controls & Host Verification (`ludus-render`, `bevy-atrium`, `benchmarks/atrium-bevy-bench`):** Wired `Device::set_visbuf`, `Renderer::set_visbuf` (automatically suppressing forward `depth_prepass` / `use_depth_equal` while VisBuf is active), `AtriumNativeConfig::visbuf`, and `--visbuf on|off` / `LUDUS_VISBUF` (CLI takes precedence; invalid values fail closed; default `off`).
  - **`scripts/ludus-visbuf-host-check.sh` (8/8 PASS):** `atrium-rdna4-cmd`, `atrium-shader-compile` 58-entry AOT (`0` spills `gfx1036`/`gfx12`), `atrium-gpu-native-proto`, `atrium-gpu-native-executor` (all 3 tile classes active, exact `ReadVisibility` placement ID parity, `<= 1 LSB` sRGB, `<= 1e-3` linear colour, fail-closed `depth_prepass`/`depth_equal` sessions), `ludus-render` parity + `ludus-worker --visbuf` CLI rejection, `bevy-atrium` PBR/cutout/translucent/lights parity, live `atrium-bevy-bench` A/B (`160×90`, 17,048 tris: `"visbuf": false` vs `true`, `readback=0`, **`max_diff=1`, `0/14400` pixels `> 1 LSB`**), dual-arch FreeBSD cross-checks, and `licence-audit.py` (`0` failing across all 7 crates).
  - Adversarial diff review: **`APPROVE` (0 open findings)**. Combined single-boot RDNA2 re-measure + `--present` + Step 1.4 silicon A/B runbook added in [`native-graphics-linux-box-runbook.md` §4.5](native-graphics-linux-box-runbook.md#45-combined-single-boot-rdna2-re-measure----present--step-14-visbuf-silicon-ab-decision-d8).
- **RDNA2 Silicon A/B & Decision D8 Verdict (2026-12-30, `girivs-ubuntu`, `atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6`, 58-entry AOT `compiles = 0`, alternating `off`/`on` `3×300` @ `1920×1080`, `Readback::None`, quiet `loadavg 0.28`, `0` VM faults / `0` resets, `cleans 0 -> 7 (longest-ms 0)`):**
  - **Silicon bring-up fix:** Initial `--visbuf on` run faulted at `page 0` (`ME header 0xc0011602` = `PKT3_DISPATCH_INDIRECT | shader_type=1`) because `emit_dispatch_indirect_gfx` emitted `PKT3_SET_BASE` with `shader_type = 0` (graphics) instead of `shader_type = 1` (compute). Switching `SET_BASE` to `Blob::compute()` (`shader_type = 1`) on both GFX10.3 and GFX12 plus adding `PFP_SYNC_ME` (`0x42`) before indirect launches resolved the fault cleanly on the first retry.

  | Preset (alternating `3×300`) | Arm | Total Frame Median (p95 / p99) | GPU `depth`/`vis_raster` | GPU `scene`/`shade` | GPU Scene Pass Total | PPM Parity vs. Forward (`1920×1080`) |
  |---|---|---:|---:|---:|---:|---|
  | `high` | `--visbuf off` | **77.54 ms** (96.88 / 101.01) | 1.78 ms | 52.71 ms | **54.52 ms** | reference (`100%` non-black) |
  | `high` | `--visbuf on` | **103.17 ms** (126.46 / 131.14, **+33.1%**) | 4.88 ms | 74.39 ms | **79.28 ms** (**1.454× / +45.4%**) | **`mean_max_ch=0.002`**, `7/2,073,600` (`0.0003%`) `> 2` |
  | `extreme` | `--visbuf off` | **93.22 ms** (106.87 / 110.77) | 2.92 ms | 50.53 ms | **53.46 ms** | reference (`100%` non-black) |
  | `extreme` | `--visbuf on` | **114.98 ms** (128.50 / 131.79, **+23.3%**) | 7.37 ms | 72.79 ms | **80.18 ms** (**1.500× / +50.0%**) | **`mean_max_ch=0.003`**, `14/2,073,600` (`0.0007%`) `> 2` |

  - **Decision D8 Outcome — STAY ON FORWARD + REVERSE-Z DEPTH PRE-PASS (`visbuf` OFF by default):** Pixel parity on real RDNA2 silicon is near bit-exact (`0.0003%–0.0007%` edge-pixel differences across 2.07M pixels, visually indistinguishable), proving the entire VisBuf + tile-classify + indirect compute shading stack works cleanly on hardware. However, because reverse-Z depth pre-pass already eliminates `81.9%` of overdraw via fixed-function early-Z/HTILE (`303.14 ms -> 54.52 ms`), forward rendering already shades 1× visible pixels using hardware interpolators; on the 2-CU RDNA2 iGPU, full-res `R32G32_UINT` VisBuf writes plus software barycentric + bindless vertex/texture pulls in `vis_shade.comp` cost `+45.4%..+50.0%` more GPU time (failing the `<= 0.75×` / `-25%` D8 bar). Per D8, **Atrium stays on forward rendering + reverse-Z depth pre-pass by default** and retains `--visbuf on` as an opt-in path for future RDNA4 / dense sub-pixel mesh re-evaluation.

### 6.5 CPU/IPC/PM4 Overhead Optimization Pass (As-Built, 2026-12-30)

The clean readback-free RDNA2 silicon re-measure (§6.3) revealed a `~6.0–37.7 ms/frame` non-GPU overhead (`low 37.01 vs 29.49 ms`, `high 78.11 vs 54.77 ms`, `extreme 93.66 vs 53.60 ms` across 1,831 meshes / ~5,400 draws/frame). Four root causes were eliminated with zero new wire opcodes, zero AOT archive format changes (100% compatible with both 48- and 58-entry AOT archives), and zero new dependencies:

1. **GPU-side `RGBA32F` `colour` pre-clear (`atrium-rdna4-cmd`, `atrium-gpu-native-executor`):** Replaced the `1920×1080×16 = 33.18 MB/frame` scalar CPU mmap clear loop in `gpu_backend.rs` with a `<= 4 KiB` CPU pixel seed (`256` pixels) + `Release` fence + `PreClearOp::DmaRepeatSeed` (`RenderPassBuilder::dma_repeat_seed`), which executes 13 non-overlapping CP `DMA_DATA` (`CP_SYNC | L2->L2`) doubling copies bracketed by `acquire_all()`.
2. **Automatic opaque/cutout instancing & per-frame material deduplication (`bevy-atrium`, `atrium-bevy-bench`):** Added `MaterialBatchKey` (canonical clamped finite bits with `-0.0` normalization + 5 texture `Option<AssetId<Image>>`) and `extract_snapshot_with_options(..., auto_batch)` (default `true`; opt-out `--auto-batch off`). Opaque and cutout entities sharing `(AssetId<Mesh>, MaterialBatchKey)` (`count >= 2`, capped at `MAX_AUTO_BATCHES = 512`, `MAX_BATCH_ROWS = 0xFFFF`) collapse into retained `fresco_3d::InBatch` groups with persistent per-frame-pruned `node` IDs (uploading `0` bytes/frame on steady frames and never exhausting on animated materials); `Blended` surfaces remain unbatched for back-to-front sorting. Textures and `Finish` structs resolve at most once per unique `MaterialBatchKey` per frame without cloning `AtriumMaterial` or `Handle<Image>`.
3. **PM4 state deduplication & `SubpassEncodeCache` (`atrium-rdna4-cmd`, `atrium-gpu-native-executor`):** Added `RenderPassBuilder::update_user_sgprs` (invalidating `base_vertex`/`base_instance`/`draw_id` dedup caches cleanly on both GFX10 and GFX12), enabled `rp.set_draw_state_dedup(true)` and exhaustive `pipeline_static_eq` in `emit_subpass_pm4` (`> 3×` smaller IBs on consecutive same-pipeline draws across both `Gfx1036` and `Gfx12`), and added per-subpass `SubpassEncodeCache` in `gpu_backend.rs` eliminating per-draw shader-binary (`CompiledShader`) clones, static `GraphicsPipelineState` rebuilds, and duplicate descriptor-table uploads.
4. **`ludus-render/src/scene.rs` hot loops:** Added SIMD whole-slice equality fast path in `hold()`, single 52-byte stack pack in `row_bytes()`, pre-sized `placed`/`textured` vectors, and single `self.held.get_mut` lookup per placement in `draw()`.

- **Host verification & parity:** `atrium-rdna4-cmd` **108/108**, `atrium-gpu-native-executor` **5/5 + 15/15**, `ludus-render --lib` **32/32**, `bevy-atrium` **9/9** (including `auto_batching_reduces_draws_uploads_zero_on_steady_frames_and_matches_unbatched` and 2,200-frame `animated_material_batch_nodes_do_not_leak_or_exhaust`), `atrium-bevy-bench` **9/9**; all host gates green (`bevy-atrium-host-check.sh`, `ludus-visbuf-host-check.sh`, `native-quality-host-check.sh`), dual-arch FreeBSD (`x86_64` + `aarch64`) cross-checks clean (`0` errors/warnings), `licence-audit.py` `0` failing across all 5 crates.
- **Controlled `atrium-bevy-bench --preset extreme` (`128×72`, `3` runs/arm, `compiles=0`):** `--auto-batch off` (`1,739` draw units/pass, `0` batches) vs `--auto-batch on` (**`290` draw units/pass**, `161` batches folding `1,610` instances — **6.0× draw-unit reduction**), PPM parity **`max_diff = 1`**, `2/9,216` (`0.022%`) at 1 LSB, **`0/9,216` (`0.000%`) `> 1 LSB`**.
- **Adversarial diff review:** **`APPROVE` (0 open findings)**.
- **RDNA2 Silicon Re-Measure (§4.6, 2026-12-30, `girivs-ubuntu`, `atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6`, `atrium-gpu-native-executor` md5 `501f4b39e89903b8a9c1c145a62a82d0`, `atrium-bevy-bench` md5 `64a180c89730409e7b9e56c6f87c9189`, 58-entry AOT `compiles = 0`, `1920×1080`, `3×300`, `Readback::None` `read = 0`, quiet `loadavg 0.34`, `0` VM faults / `0` resets, `cleans 0 -> 13 (longest-ms 0)`):**

  **Part A — Full 1080p Sweep (`--auto-batch on` default) vs. §4.5 Baseline:**

  | Preset | §4.5 Frame (Ovh) | §6.5 Frame (p95 / p99, FPS) | Frame Delta | §6.5 GPU Sum (`sh/dp/sc/sw`) | §6.5 CPU/IPC Ovh (Delta) | Batches / Inst / Units |
  |---|---:|---:|---:|---:|---:|---|
  | `low` | 37.01 ms (6.03 ms) | **37.03 ms** (44.67 / 60.66, 28.3 fps) | +0.1% | 32.58 ms (`0.04/0.52/30.59/1.46`) | **4.45 ms (-26.2%)** | 33 / 90 / 44 |
  | `med` | 63.48 ms (13.49 ms) | **62.59 ms** (89.88 / 100.98, 15.5 fps) | **-1.4%** | 52.51 ms (`0.40/0.95/49.73/1.44`) | **10.08 ms (-25.3%)** | 69 / 324 / 90 |
  | `high` | 78.11 ms (21.38 ms) | **72.53 ms** (92.94 / 97.59, 13.6 fps) | **-7.1%** | 59.44 ms (`0.58/1.37/56.05/1.44`) | **13.09 ms (-38.8%)** | 101 / 666 / 170 |
  | `extreme` | 93.66 ms (37.72 ms) | **74.16 ms** (88.61 / 93.53, 13.9 fps) | **-20.8%** | 58.31 ms (`0.90/2.17/53.79/1.44`) | **15.85 ms (-58.0%)** | 161 / 1,610 / 290 |

  **Part B — Alternating Auto-Batch A/B (`off` vs. `on`) & 1080p Silicon Pixel Parity:**

  | Preset | Arm (`3×300` alternating) | Frame Median (p95 / p99, FPS) | GPU Sum | CPU/IPC Ovh | Draw Units | 1080p PPM Parity (`off` vs. `on`) |
  |---|---|---:|---:|---:|---:|---|
  | `high` | `--auto-batch off` | **73.29 ms** (92.91 / 98.40, 13.6 fps) | 56.99 ms | 16.30 ms | 735 | reference |
  | `high` | `--auto-batch on` | **72.36 ms** (92.49 / 96.73, 13.7 fps) | 59.28 ms | **13.09 ms** | **170 (4.3×)** | **`mean_max_ch=0.0004`**, `10/2,073,600` (`0.0005%`) `> 1 LSB` |
  | `extreme` | `--auto-batch off` | **82.60 ms** (95.71 / 100.35, 12.5 fps) | 55.97 ms | 26.64 ms | 1,739 | reference |
  | `extreme` | `--auto-batch on` | **74.35 ms** (88.25 / 92.69, 13.8 fps) | 58.28 ms | **16.07 ms** | **290 (6.0×)** | **`mean_max_ch=0.0004`**, `7/2,073,600` (`0.0003%`) `> 1 LSB` |

  - **Takeaway:** GPU `DmaRepeatSeed` clear + PM4 dedup + `SubpassEncodeCache` alone cut `high` by `-4.82 ms` (`78.11 -> 73.29 ms`) and `extreme` by `-11.06 ms` (`93.66 -> 82.60 ms`); adding `bevy-atrium` 6.0× auto-instancing saved another `-8.25 ms` on `extreme` (`82.60 -> 74.35 ms`, `-20.8%` total frame time / **`-58.0%`** non-GPU overhead, `depth_prepass` `-26%`, visually indistinguishable `0.0003%–0.0005%` edge-pixel parity). Remaining frame time on RDNA2 `gfx1036` is now overwhelmingly GPU-bound (`58.31 / 74.16 ms = 78.6%` pure GPU on the 2-CU iGPU).

### 6.6 Follow-Up Overhead Pass: Flat Light Clustering, Texture BO Recycle Pool & Combined Subpass IB (As-Built, 2026-12-30)

Targeting the remaining `4.45–15.85 ms/frame` non-GPU overhead left after §6.5 without touching `atrium-gpu-amd/rdna2/`, wire opcodes, or AOT archives:

1. **Zero-per-cell-allocation light clustering (`fresco-3d/src/lib.rs`, `ludus-render/src/scene.rs`, `ludus-render/src/native.rs`):** Replaced `3,456` per-cell heap `Vec<u8>` allocations and inner-loop `powf` calls in `fresco_3d::clusters` with a flat contiguous `clusters_flat()` buffer + hoisted frustum slopes/depths and `clusters_into_texels()` writing packed `36`-byte (`CLUSTER_TEXEL_ROW_BYTES`) RGBA8 cluster rows directly into `ludus-render`'s upload buffer (bit-exact parity verified by `clusters_into_texels_matches_clusters_on_crowded_96_light_scene`). Packed 48-byte light entries on the stack in `light_table()` and avoided double-copying single-mip `CreateTexture` payloads in `ludus-render/src/native.rs`.
2. **Bounded transient texture BO recycle pool & zero-staging scatter (`atrium-gpu-native-executor/src/gpu_backend.rs`):** Added a bounded single-mip BO recycle pool (`recycled_tex_bos`, capped at `4` BOs, `<= 2 MiB` each, `<= 4 MiB` total; gated on `!self.device_lost` and cleared strictly before `sync`/`vm`/`gpu` in `Drop` and `reset_session`) eliminating per-frame `885 KiB` `BO_CREATE`/`VM_MAP`/`mmap`/`munmap`/`VM_UNMAP`/`BO_DESTROY` + GPU TLB flushes on the per-frame cluster cells texture. Single-chunk `create_texture` calls now scatter directly into mapped VRAM without a `packed_staging` heap buffer (with `Release` fences and pre-allocation `data.len()` / checked alignment validation).
3. **Combined forward subpass IB with hardware EOP barriers (`atrium-rdna4-cmd/src/lib.rs`, `atrium-gpu-native-executor/src/gpu_backend.rs`):** Added `op::WAIT_REG_MEM` (`0x3c`) and `Blob::eop_flush_and_wait(scratch_va, seq)` (`RELEASE_MEM` `CACHE_FLUSH_AND_INV_TS_EVENT` + `EVENT_INDEX=5` + `GL2_INV|GL2_WB|GCR_SEQ|CACHE_POLICY=3` + `DATA_SEL=1`, `WAIT_REG_MEM` `EQUAL|MEM|ME`, `ACQUIRE_MEM` `acquire_all`, padded to `24` dwords for 8-dword IB alignment) using monotonic non-zero `eop_barrier_seq` on `ts_bo` slot `9`. Forward mode now submits `depth_prepass + scene_colour + show` in a single `submit_ib` + `sync.wait` round-trip (falling back cleanly to separate submits above `MAX_COMBINED_IB_DWORDS = 262_144` dwords), with vectorized 4-byte chunk copies in `submit_ib` and shared `encode_show_subpass`.
- **Verification:** `atrium-rdna4-cmd` **109/109**, `atrium-gpu-native-executor` **20/20**, `fresco-3d` (including crowded 96-light clustering parity), `ludus-render --lib`, `bevy-atrium` **9/9**, `atrium-bevy-bench` **9/9**; all 3 host gates (`bevy-atrium-host-check.sh`, `ludus-visbuf-host-check.sh` 8/8, `native-quality-host-check.sh` 7/7); dual-arch FreeBSD cross-checks (`x86_64-unknown-freebsd`, `aarch64-unknown-freebsd`, `0` warnings); `licence-audit.py` **6 lockfiles, 623 crate versions, 0 failing**; adversarial diff review **`APPROVE` (0 open findings)**. Ready for RDNA2 silicon re-measure once the active `rdna2-vgq` thread completes.

### 6.7 Code Review 1 Security & Correctness Hardening (As-Built, 2026-12-31)

Addressed all host-implementable findings from external Code Review 1 (Pass 1 `#1–#7`, Pass 2 `#8–#13`) without touching `atrium-gpu-amd/rdna2/` (reserved for the active `rdna2-vgq` / Track 4 work):

- **Finding #1 (Gate 1.3 readback asymmetry prep & caveat):** Caveated the initial `0.2785×` / `-72.15%` Gate 1.3 headline in §6.1 as readback-dominated (`Readback::Check` without `ATRIUM_VK_DIRECT_MAP=1` on Vulkan); added `--readback check|shown|none` / `LUDUS_READBACK` to `ludus-worker` (failing closed with display/`--dump-last`) and updated `scripts/ludus-stage1-guest-vm.sh` to default to symmetric `STAGE1_READBACK=none` (and set `ATRIUM_VK_DIRECT_MAP=1` on Vulkan when reading back) for the next RDNA2 silicon rerun.
- **Finding #2 (Compile DoS & slow-loris hardening):** Added `TimeoutReader` (`poll(POLLIN)` 15 s total deadline) + `alarm(30)` before Capsicum entry in `atrium-shader-compile`, and per-app caps (`MAX_PER_APP_COMPILES = 1`, `MAX_PER_APP_EXECUTORS = 4`) + 30 s wall-clock compile reaper in `gpu-brokerd`.
- **Finding #3 (Warm disk shader cache lookup before compiling & build-derived invalidation):** Added `CAP_SHADER_SOURCE_CACHE = 1 << 6`, `ERR_SHADER_CACHE_MISS = 6`, `Request::LookupShader` (`0x0018`) / `Response::LookupShader` (`0x8018`), and `ShaderRef::CachedSource` (`atrium-gpu-native-proto`, `atrium-gpu-native-executor`, `ludus-render`). `SHADER_CACHE_COMPILER_BUILD_HASH` (`[u8; 32]`) and `SHADER_CACHE_COMPILER_VERSION` (`u32`) are derived automatically at build time (`atrium-gpu-native-proto/build.rs`) from the full shader compiler source tree (`atrium-shader-compile`, `atrium-rdna4-compiler`, `atrium-rdna4-isa`, `atrium-gir`, `atrium-spv-frontend`, `atrium-spv-ir`, `atrium-gpu-native-proto/src/shader.rs`) so any compiler fix automatically invalidates stale on-disk ISA. `ExecutorShaderCache` keys non-zero source hashes by `(target, stage, source_spirv_sha256, vertex_layout_hash, mrt_remap, compiler_version, compiler_build_hash)` so warm sessions hit disk with `compiles = 0`, verify record integrity + vertex layout + cross-stage varyings, and fall back non-fatally to compiling once on `ERR_SHADER_CACHE_MISS` or tamper rejection.
- **Finding #4 (Stateful multi-message fuzzing & host PM4 backend harness):** Added host-compiled `Pm4HostBackend` (exercising `pm4::*` mip layout/scatter, descriptor tables, user SGPR packing, graphics pipeline state, and 8-dword-aligned `Gfx1036`/`Gfx12` PM4 emission), `stateful_multi_message_wire_fuzz_both_cpu_and_pm4_gpu_backends` (`ATRIUM_FUZZ_SEED` / `ATRIUM_FUZZ_ITERS` configurable), a standalone `cargo-fuzz` target in `atrium-gpu-native-proto/fuzz/fuzz_targets/wire_stateful.rs`, and the host fuzz gate `scripts/native-gpu-fuzz-host-check.sh` (fresh printed seed, high round count, plus optional `cargo-fuzz` smoke).
- **Finding #5 (Persona key-group shader cache & cross-boot trust boundary — Shankar decision 2026-12-31):** System-shipped AOT archives stay read-only (`ro_nullfs`) in broker storage. Compiled shaders for a person's apps live strictly in that persona's encrypted Tessera key group (`<persona apps dir>/.gpu-cache/<leaf>`) via generic `portcullis-ipc` `Request::PersonaServiceDir` (`persona_state_dir = ".gpu-cache"`, `persona_state_group_rw = true` in `34-atrium-gpu-brokerd.toml`, verified open encrypted key group via `TESSERA_IOC_GROUP_INFO` before and after creation); whenever `portcullisd` cannot provide an open encrypted persona directory, `gpu-brokerd` omits `cache_fd` so compiled app shaders remain **in memory only** (never written to `/var/lib`). Cross-boot integrity of disk-cached `CachedSource` GPU code rests on the persona's encrypted Tessera key group, the `0700` (`root:root`) `.gpu-cache` parent + `02770` (`65014:65014`) leaf permissions, and gid `65014` membership restricted strictly to `_gpu-broker` (`65014`) and `_aqueduct-gpu-app` (`65015`, receiving only one leaf `dirfd` post-attach; see [`docs/spec/gpu-brokerd.md`](../spec/gpu-brokerd.md) §2.4).
- **Finding #6 (GPU vertex & UBO/SSBO bounds checking):** Enabled `robust_buffer_access: true` in `atrium-shader-compile` (enabling `abi.vertex_buffer_sizes = true` and `abi.buffer_sizes = true` across all compiled and AOT shaders) and clamped joints/own UBO descriptor bounds in `gpu_backend.rs` to exact BO byte sizes.
- **Finding #7 (Per-app derived HMAC shader attestation keys):** Replaced shared per-boot shader attestation keys in `gpu-brokerd` with per-(owner, persona, app) derived subkeys using the shared `atrium_gpu_native_proto::hmac_sha256` helper (`HMAC-SHA256(boot_key, "atrium-shader-attest-v2\0" || owner_uid || "\0" || canonical_app_scope)`, with volatile stack zeroization and RFC 4231 / KAT coverage) so one app/persona cannot replay a shader compiled for another.
- **Findings #8b, #9, #10 (Non-blocking `gpu-brokerd` reactor & fail-closed authority):** Converted `compositor_conn`, `moderamen_conn`, and `memfed_conns` to non-blocking `BufferedConn` (eager header validation, zero blocking reads), added a 2 s TTL cached `AuthoritySnapshot` failing closed with `warn!` + `ERR_INTERNAL` on every authority error (zero `unwrap_or_default()`), logged `apply_focus_tiers`/`release_focus_tiers` errors, and surfaced `MemPressureReply { freed_bytes, unsupported }` on `OP_MEM_PRESSURE`.
- **Finding #12 (`atrium-gpu-fe` Track 4 parity):** Added `GpuHwBackend::is_compositor_jail`, pre-mint compositor authorization checks on `SCHED_JAIL` and `VRAM_EVICT_JAIL`, `MAX_JAIL_SCHED_LEASES = 128` (`ENOSPC` with expired-slot reclamation), host-jail `jail_id <= 0` refusal (`EINVAL`), and `open_control()` / `on_control_close(owner_id)` lease ownership tracking and revert.
- **Finding #13 (Real display refresh Hz & full-frame DRS timing):** Wired `Display::query_refresh_hz()` (`frescod` `DisplayInfoResponse::refresh_mhz`) and `LUDUS_DISPLAY_HZ` / `AtriumNativeConfig::display_refresh_hz` into `Renderer::set_display_refresh_hz`, and switched `Renderer::draw` DRS observation to full-frame elapsed time floored by `device.last_scene()` so shadow-heavy or CPU-heavy frames are never under-reported.
- **Deferred to Track 4 / `girivs-ubuntu` (waiting on `rdna2-vgq`):** Finding #1 symmetric `STAGE1_READBACK=none` silicon rerun, Finding #8 RDNA2 kernel half (`VRAM_EVICT_JAIL` / `SCHED_JAIL` hardware implementation), and Finding #11 (`atrium-gpu-amd/rdna2/fe/ioctl.rs:301` unleased bring-up fallback).

---

## 7. Follow-on specs & Stage 2/3 roadmap (deferred until prerequisites clear)

Rather than signing off five large subsystems as one monolith, each major backend/ecosystem workstream gets its own focused spec once Stage 1 completes and its hardware prerequisite is ready:

| Follow-on Spec | Scope & hard design questions it must answer | Prerequisite |
|---|---|---|
| **[`docs/spec/gpu-brokerd.md`](../spec/gpu-brokerd.md)** (D5 — **drafted**) | Single minimal `_gpu-broker` daemon holding `/dev/atrium-gpu*ctl` and all federation wiring (`moderamend` Focus Leases, `memfed`/`memoryd` unified APU `system_bytes` + discrete VRAM `TRIM`/`VRAM_EVICT`, Laminar deadlines, `opifexd` compile pause). Explicitly specifies: **boot/start order**, **broker crash & recovery**, and **how the kernel authenticates `frescod` as the compositor** once scheduling/eviction rights leave `frescod`. | Stage 1.3 green (**cleared 2026-12-29**); review sign-off. |
| **`docs/spec/atrium-gpu-abi-v3.md`** (D2, D4) | Shared Rust `atrium-gpu-fe` crate unifying Atrium's AMD drivers, canonical `include/atrium/gpu_abi_v3.h`, per-GPU security floor + capability-gated matrix (§2.2), `BO_SEAL` on RDNA2, SDMA `COPY` on RDNA4, `QUERY_TELEMETRY` ioctl, CWSR + `LONG_RUNNING` (on preemptible GPUs only), VCN typed queues, and Display ABI 3.x direct scanout. | Stage 1 finished; `rdna2-vgq` merged; dedicated R9700 test machine named. |
| **`docs/spec/atrium-compute.md`** (D7) | Standalone headless `atrium-compute` worker jail (keeping parser/executor split), `BO_SEAL` system/persona-scoped model weight sharing, curated permissive Math/AI kernel library (`WMMA`/quantized GEMV/FlashAttention/FFT), `atrium-gir` native `f16`/`bf16`/`fp8`/`f64`/`CoopMatMulAdd`, and thin `ggml`/ONNX/Burn backends — **paired with a concrete first user**. | Dedicated R9700 test machine + concrete first user named. |
| **`docs/spec/gpu-multi-offload.md`** | Matched multi-dGPU scaling (functional split, tile SFR, multi-GPU compute via cross-device `BO_IMPORT_SHARE` + device-neutral `syncobj_fd`) and **preemption-gated** closed-loop iGPU+dGPU sub-DAG offloading (strictly forbidden on non-preemptible turn-managed iGPUs where offloaded work would stall `frescod`). | ABI v3 cross-device share + hardware queue preemption proven on silicon. |

---

## 8. Decisions (D1–D8 — Accepted 2026-12-28, Shankar)

| # | Subject | Accepted Decision |
|---|---|---|
| **D1** | Native stack as primary, Vulkan as Road 2 compat | **Adopt as architectural north star** (replacing [`ludus.md` §6](../spec/ludus.md)'s earlier perf-only rule); keep `atrium-vk-icd` strictly as Road 2 compat. Flip Ludus's default backend only after Step 1.3 passes D8; its Vulkan backend then stays for development hosts and software test gates only (§3.2). |
| **D2** | Order of work | **Run Stage 1 (Steps 1.1–1.4) on today's existing ABI first**; freeze `'A'` ABI v3 and write `atrium-gpu-abi-v3.md` *after* Stage 1 measurements are in. |
| **D3** | Visibility buffer & compute shading | **Treat as a gated experiment (Step 1.4)** contingent on hidden fragments costing `≥ 25%` of the scene pass in Step 1.1, and Step 1.4's silicon performance bar. |
| **D4** | Shared kernel front-end (`atrium-gpu-fe`) | **Accept, start after `rdna2-vgq` merges and a dedicated R9700 test card is named.** Govern by a mandatory per-GPU security floor + capability-gated feature matrix (not blanket RDNA2/RDNA4 parity). |
| **D5** | Single `gpu-brokerd` daemon | **Accept, via its own spec (`docs/spec/gpu-brokerd.md`)** covering start order, broker crash/recovery, kernel compositor authentication, and OS federation wiring. |
| **D6** | LeftoverLocals on RDNA4 | **Measure `si_leftover` on R9700 first; default to serialized per-jail turns + kernel cleaner** until hardware/firmware CU-mask confinement (for both compute and graphics) is proven. |
| **D7** | Pure compute & AI | **Accept the exclusions now** (no CUDA binary translation, no Linux ROCm/KFD port); defer the `atrium-compute` runtime & kernel library to its own spec paired with a concrete first user. |
| **D8** | Stage 1 go/no-go bars (≥ 3 runs/arm, quiet host, same scene) | **Hard falsifiable bars (no escape hatch):**<br>• **Step 1.3 (native direct backend):** matches CPU reference within tolerance, preserves parser/executor split & isolation gates, passes the executor protocol fuzz test, and has a **median frame time at most `3%` slower** than Vulkan on the 1080p lit yard, with both arms alternating in one boot.<br>• **Step 1.4 (visibility buffer):** matches CPU reference within tolerance and **≥ 25% faster scene pass** on silicon than the best forward renderer (otherwise stay on forward rendering). |
