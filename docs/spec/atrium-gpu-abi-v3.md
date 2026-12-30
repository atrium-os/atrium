# Atrium GPU ABI v3 & Shared Kernel Front-End (`atrium-gpu-fe`)

**Status:** **ACCEPTED** (Rev. 2, 2026-12-29 — approved by Shankar on Q1–Q4; Steps 2b.1–2b.2 implemented & Gate V1 PASS; Steps 2b.3–2b.5 gated on RDNA2/R9700 silicon).  
**Roadmap Context:** Stage 2b of the Atrium Clean-Room Native Graphics & Compute Stack ([`docs/design/native-graphics-compute-stack.md`](../design/native-graphics-compute-stack.md) §§2.2, 5, 7, 8 D2/D4/D6).  
**Supersedes / Reconciles:** [`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md), [`include/atrium/gpu_abi_v2.h`](../../include/atrium/gpu_abi_v2.h), [`atrium-gpu-amd/atrium_gpu_amd_abi.h`](../../atrium-gpu-amd/atrium_gpu_amd_abi.h), and extends Display ABI 3.1 ([`include/atrium/display_abi_v2.h`](../../include/atrium/display_abi_v2.h)) to **Display ABI 3.2**.  
**Companions:** [`gpu-brokerd.md`](gpu-brokerd.md) (Stage 2a broker & control leases), [`gpu-isolation.md`](gpu-isolation.md), [`gpu-power-management.md`](gpu-power-management.md), [`fresco-video.md`](fresco-video.md), [`rdna2-shared-gfx-queue.md`](../design/rdna2-shared-gfx-queue.md).

---

## 1. Problem Statement & Goals

### 1.1 Why ABI v3 and `atrium-gpu-fe` Exist Now

Stage 1 (`2f8c9a0`) proved the native direct backend on RDNA2 silicon (`0.2785×` median frame time and `-53.5%` RSS vs. Vulkan) and flipped Atrium's FreeBSD default backend to `native`. Stage 2a (`gpu-brokerd` on `main`) established the standalone [`gpu-brokerd`](gpu-brokerd.md) daemon, kernel-enforced `broker_lease`/`compositor_lease`, and control ioctls `'A', 97–99`.

Auditing the live kernel modules today exposes three structural debts that block clean multi-GPU scaling (RDNA2 iGPU + RDNA4 dGPU + future Xe2/Apple/virtio backends), native compute/AI, and zero-copy media/display:

1. **Header split between spec and silicon:** `include/atrium/gpu_abi_v2.h` and `atrium-gpu-amd/atrium_gpu_amd_abi.h` diverged on live wire layouts (`ENGINE_*`, `heap_info`, `BO_CPU_ACCESS`, `HEAP_DEVICE`, `QUERY_CAPS`, `vm_create`, `bo_xfer`, `syncobj_*`, `queue_map`, `BIND_READONLY` vs `BIND_READ_ONLY`, plus Stage 2a `'A', 94..99` and `client_open.owner_uid`; see full **Convergence Table** in §4.1).
2. **Duplicated kernel front-ends across AMD generations:** `atrium-gpu-amd/rs/` (~6,600 LoC across `ioctl.rs`, `bo.rs`, `vm.rs`, `syncobj.rs`, `quota.rs`, `queue.rs`, `uqueue.rs`, `defer.rs`, `sched_policy.rs`) and `atrium-gpu-amd/rdna2/fe/` (~3,150 LoC across `ioctl.rs`, `vm.rs`, `queue.rs`, `syncobj.rs`, `account.rs`, `mod.rs`) re-implement the same security-critical state machines — drifting on fixes (e.g., `BO_SEAL` and `BO_MMAP_INFO` exist on RDNA4 but return `EOPNOTSUPP` on RDNA2, while `BO_QUERY` already exists on RDNA2's BO fd at `rdna2/fe/vm.rs:414-427`; `BO_EXPORT_MAP`, SDMA `COPY` queues, and `FEAT_RESET_CHARGED`/`FEAT_CACHE_ISOLATED` exist on RDNA2 but are missing or partial on RDNA4).
3. **Missing native stack primitives:** Neither driver yet exposes `QUERY_TELEMETRY` (`'A', 88`) for Curia Target-FPS & `gpu-brokerd` thermal tiering, `CLOCK_CALIBRATE` (`'A', 89`) for synchronized CPU/GPU timeline profiling, hardware-gated `CWSR` + `LONG_RUNNING` queues on RDNA4, typed kernel-validated `VCN` video decode/encode queues (`VIDEO_DEC`/`VIDEO_ENC`), or Display ABI 3.2 multi-plane YUV/HDR overlays and sealed `share_fd` direct scanout bypass.

### 1.2 Goals & Non-Goals

**Goals:**
- **One normative header (`include/atrium/gpu_abi_v3.h`)** compiled directly by every kernel module (`atrium_gpu_amd.ko`, `atrium_gpu_amd_rdna2.ko`, future backends) and userspace consumer (`atrium-gpu-rs`, `gpu-brokerd`, `atrium-gpu-native-executor`, `frescod`). Zero shadow per-driver ABI headers.
- **One shared `#![no_std]` Rust front-end (`atrium-gpu-fe`)** compiled statically into each FreeBSD `.ko` via `kmod.rust.mk` **and** host-testable under `cargo test` with a deterministic `MockHwBackend` — unifying ioctl parsing, `struct_size` validation, `broker_lease`/`compositor_lease` enforcement, per-jail `Account`/`Charge` quotas, reset-ban escalation, `SCHED_JAIL` lease expiry, `BO_SEAL`/`BO_EXPORT_SHARE`/`BO_EXPORT_MAP`, syncobj timelines/kqueue, and `QUERY_CAPS` TLV encoding.
- **Mandatory security floor + capability-gated feature matrix (D4):** Every GPU that runs app workloads must satisfy the same non-negotiable isolation floor **and** pass `gpu-brokerd`'s operator policy (`PROVEN_GPUS` / `gpu-policy.toml`); hardware differences are reported honestly via typed `QUERY_CAPS` TLVs.
- **Clean evolution with zero flag-day breakage:** Preserve all active legacy ioctls in `'A', 0..28` and `'A', 65..99` during migration, retire only the unused v2 `atrium_gpu_telemetry` draft layout on `'A', 88`, and assign new v3 ioctls in `'A', 100..101` (and Display 3.2 in `'D', 73..74`).

**Non-Goals:**
- No Linux DRM/KMS/linuxkpi concepts, no `dma_resv` implicit sync, no shared kernel module linking (`atrium_drm.ko`) that breaks independent kmod hot-swap (`atrium-liveupd` Protocol A/B).
- No Vulkan-specific kernel concepts (`ATRIUM_GPU_CAP_VULKAN_EXTENSIONS` is retired in v3; Road 2 `atrium-vk-icd` derives Vulkan features from hardware capabilities).
- No multi-GPU peer-to-peer DMA or iGPU+dGPU sub-DAG offloading policy (deferred to `docs/spec/gpu-multi-offload.md`).

### 1.3 Hardware & Merge Prerequisites (from `native-graphics-compute-stack.md` §7 & D4)

Per accepted decisions D2 and D4:
- **Host work (Steps 2b.1–2b.2, Gate V1):** `include/atrium/gpu_abi_v3.h`, `include/atrium/display_abi_v3.h`, `atrium-gpu-fe` crate + `MockHwBackend` host test suite, and `atrium-gpu-rs`/`gpu-brokerd` v3 support can be built and verified on the host immediately upon sign-off.
- **RDNA2 silicon work (Step 2b.3, Gate V2):** Requires Stage 2a Gates B2–B5 green and `rdna2-vgq` (`rdna2-shared-gfx-queue.md`) resolved/merged on `girivs-ubuntu` before switching `atrium_gpu_amd_rdna2.ko` onto `atrium-gpu-fe`.
- **RDNA4 silicon work (Steps 2b.4–2b.5, Gates V3–V5):** Requires a **dedicated non-display R9700 test machine** (`docs/HANDOFF.md` rules out the host-display R9700 on `girivs-ubuntu`).

---

## 2. Shared Rust Kernel Front-End (`atrium-gpu-fe`)

### 2.1 Build & Module Layout (FreeBSD `kmod.rust.mk` Compatible)

FreeBSD's `kmod.rust.mk` invokes `rustc` directly (not Cargo) on a single `#![no_std]` crate root per `.ko` (`atrium-gpu-amd/gpu/amd_frontend.rs`, `atrium-gpu-amd/rdna2/rdna2_rs.rs`) with `RUST_BINDGEN_HDR` generating `modsys.rs` and `--check-cfg 'cfg(kasan)'`.

To guarantee identical compilation under both `kmod.rust.mk` and host `cargo test` (zero `feature = "kmod"` or `crate::` mismatches):

1. **Relative-path rule inside `atrium-gpu-fe/src/*.rs`:** Because `amd_frontend.rs` and `rdna2_rs.rs` include `atrium-gpu-fe` as a submodule (`#[path = "../../atrium-gpu-fe/src/lib.rs"] pub mod fe;`), **zero files inside `atrium-gpu-fe/src/` may use `crate::` paths** — all internal imports use `super::` or `self::` exclusively (enforced by a Gate V1 static grep check).
2. **Explicit `cfg(atrium_kmod)` gate:** Both kmod Makefiles (`atrium-gpu-amd/gpu/Makefile` and `atrium-gpu-amd/rdna2/Makefile`) add:
   ```makefile
   RUSTFLAGS+= --cfg atrium_kmod --check-cfg 'cfg(atrium_kmod)'
   modsys.rs: ${.CURDIR}/../../include/atrium/gpu_abi_v3.h
   ```
   Under `#[cfg(atrium_kmod)]`, `atrium-gpu-fe` binds FreeBSD kernel primitives (`kpi::sync::{Arc, MtxLock, SxLock}`, `kpi::errno::Errno`, `copyin`/`copyout`); under `#[cfg(not(atrium_kmod))]`, it compiles as a normal Cargo crate using `std` mocks for deterministic host testing and fuzzing.
3. **Zero `.ko`-to-`.ko` link dependency:** Each `.ko` compiles `atrium-gpu-fe` statically, keeping `atrium_gpu_amd.ko` and `atrium_gpu_amd_rdna2.ko` independently loadable and live-patchable under `atrium-liveupd` Protocol A.

```
atrium-gpu-fe/                  # Standalone #![no_std] crate (BSD-2-Clause / MIT OR Apache-2.0)
├── Cargo.toml                  # Host `cargo test` harness (zero external runtime deps)
├── src/
│   ├── lib.rs                  # Public entry; uses super::/self:: only (never crate::)
│   ├── abi.rs                  # Exact #[repr(C)] mirrors of include/atrium/gpu_abi_v3.h + size asserts
│   ├── backend.rs              # `GpuHwBackend` trait + capability/security-floor descriptors
│   ├── account.rs              # Per-jail Account, Charge (RAII refund), reset-ban ladder, ENUM_USAGE
│   ├── lease.rs                # broker_lease, compositor_lease, device-scoped SCHED_JAIL & RESP_LEASE
│   ├── bo.rs                   # BO lifecycle, 3-state BO_SEAL, BO_EXPORT_SHARE, BO_EXPORT_MAP, BO_QUERY
│   ├── vm.rs                   # Per-VM VA allocator, VM_BIND2 (W^X: EXEC requires READ_ONLY), VM_UNBIND
│   ├── syncobj.rs              # 64-bit monotonic timeline + error word + kqueue EVFILT_READ knote
│   ├── queue.rs                # GFX/COMPUTE/COPY/VCN queues + optional USER_MODE queues + ISR upcalls
│   ├── caps.rs                 # Bounded 8-byte-aligned TLV builder (QUERY_CAPS & QUERY_CAPS_V3)
│   ├── telemetry.rs            # QUERY_TELEMETRY rate-limiter (<= 1 Hz non-broker) & CLOCK_CALIBRATE
│   └── ioctl.rs                # Control-node vs. client-node vs. object-fd dispatch & fail-closed auth
└── tests/
    └── mock_backend.rs         # Deterministic MockHwBackend covering every ioctl, fault, ban, and race
```

- **C glue surface:** Each hardware module provides a thin `impl GpuHwBackend` adapter wrapping its C hardware driver:
  - **RDNA4 (`atrium-gpu-amd/`):** existing `gmc.c`, `vm.c`, `bo.c`, `cp.c`, `mes12.c`, `si_client.c`, `queue.c` + **new** `sdma.c` (Step 2b.4) and `vcn.c` (Step 2b.5).
  - **RDNA2 (`atrium-gpu-amd/rdna2/`):** existing `rdna2_vm.c`, `rdna2_hq.c`, `rdna2_gq.c`, `rdna2_sdma.c`, `rdna2_clean.c`, `rdna2_turn.c`, `rdna2_recover.c`, `rdna2_smu.c` + **new** `rdna2_vcn.c` (Step 2b.5, optional).

### 2.2 `GpuHwBackend` Trait Boundary & Upcalls

All policy, quota, lease, fd-table, and ABI parsing lives in `atrium-gpu-fe`. Hardware drivers implement the minimal trait below (optional hardware capabilities default to `Err(EOPNOTSUPP)`):

```rust
pub trait GpuHwBackend: Send + Sync + 'static {
    type HwVm: Send + Sync;
    type HwBo: Send + Sync;
    type HwQueue: Send + Sync;
    type HwUQueue: Send + Sync;

    // ── Required hardware primitives ─────────────────────────────────────────
    /// Static immutable hardware identity, heaps, queue families, and proven security floor.
    fn describe(&self) -> DeviceDesc;

    /// Monotonic kernel clock in nanoseconds (`nanouptime`).
    fn monotonic_ns(&self) -> u64;

    /// Lease authorization hooks (backed by host-only sysctls under `sc->lock`).
    fn check_broker_lease(&self, cred: &CallerCred) -> Result<(), Errno>;
    fn check_compositor_lease(&self, cred: &CallerCred) -> Result<(), Errno>;
    fn verify_compositor_jail(&self, jail_id: i32, owner_uid: u32) -> Result<(), Errno>;

    /// VM & page-table operations (`fe` validates VA bounds, alignment, and W^X first).
    fn vm_create(&self, account_blame: i32) -> Result<Self::HwVm, Errno>;
    fn vm_map(
        &self,
        vm: &Self::HwVm,
        bo: &Self::HwBo,
        bo_offset: u64,
        va: u64,
        len: u64,
        prot: VmProt,
    ) -> Result<(), Errno>;
    fn vm_unmap(&self, vm: &Self::HwVm, va: u64, len: u64) -> Result<(), Errno>;

    /// Backing storage allocation, lock-free user copy, and BO_SEAL write revocation.
    fn bo_alloc(&self, size: u64, heap: HeapKind, flags: BoFlags) -> Result<Self::HwBo, Errno>;
    /// Called by `fe` with ZERO locks held (pinning only `Arc<Bo>`) because copyin/copyout may sleep.
    fn bo_xfer(&self, bo: &Self::HwBo, off: u64, user_ptr: u64, len: u64, write: bool) -> Result<(), Errno>;
    /// Called by `fe` under `bo.seal_sx` (no `mtx` held): revoke CPU pager write mappings,
    /// downgrade all GPU PTEs in bound VMs to `!WRITE`, flush TLBs, and GL2 writeback/invalidate.
    fn bo_seal_revoke_writes(&self, bo: &Self::HwBo, bound_vms: &[&Self::HwVm]) -> Result<(), Errno>;

    /// Kernel-mediated queue creation, submission, and teardown.
    fn queue_create(&self, vm: &Self::HwVm, spec: &QueueSpec) -> Result<Self::HwQueue, Errno>;
    fn queue_submit_ib(&self, q: &Self::HwQueue, ib_va: u64, ib_bytes: u64, seqno: u64) -> Result<(), Errno>;
    fn queue_stop(&self, q: &Self::HwQueue) -> QueueStopOutcome;

    /// Scheduling, responsiveness lease, device reset, and watchdog arming.
    fn apply_jail_sched(&self, jail_id: i32, prio: u32, weight: u32, suspend_occluded: bool) -> Result<(), Errno>;
    fn set_resp_lease(&self, active: bool) -> Result<(), Errno>;
    fn gpu_reset(&self) -> Result<u64, Errno>;
    fn arm_watchdog(&self);

    // ── Optional capability-gated hardware hooks (default EOPNOTSUPP) ────────
    fn bo_mmap_info(&self, _bo: &Self::HwBo) -> Result<BoMmapInfo, Errno> { Err(EOPNOTSUPP) }
    fn bo_export_map_object(&self, _bo: &Self::HwBo) -> Result<VmObjHandle, Errno> { Err(EOPNOTSUPP) }
    fn bo_pin_scanout(&self, _bo: &Self::HwBo) -> Result<ScanoutPin, Errno> { Err(EOPNOTSUPP) }
    fn bo_migrate_to_system(&self, _bo: &Self::HwBo) -> Result<u64, Errno> { Err(EOPNOTSUPP) }
    fn uqueue_create(&self, _vm: &Self::HwVm, _spec: &QueueSpec) -> Result<Self::HwUQueue, Errno> { Err(EOPNOTSUPP) }
    fn uqueue_map(&self, _uq: &Self::HwUQueue) -> Result<UQueueMapLayout, Errno> { Err(EOPNOTSUPP) }
    fn queue_submit_copy(&self, _q: &Self::HwQueue, _ops: &[CopyOp], _seqno: u64) -> Result<(), Errno> { Err(EOPNOTSUPP) }
    fn queue_submit_vcn(&self, _q: &Self::HwQueue, _cmd: &VcnCheckedCmd, _seqno: u64) -> Result<(), Errno> { Err(EOPNOTSUPP) }
    fn read_telemetry(&self) -> Result<HwTelemetry, Errno> { Err(EOPNOTSUPP) }
    fn calibrate_clock(&self) -> Result<ClockSample, Errno> { Err(EOPNOTSUPP) }
}
```

**Hardware → Front-end completion & fault upcalls (ISR / taskqueue safe):**
- `fe.on_fence_complete(queue_id: u64, seqno: u64)`: signals associated `syncobj` timelines, wakes kqueue waiters, and retires deferred-free BO references.
- `fe.on_queue_fault(queue_id: u64, seqno: u64, err: GpuErr, fault_va: u64, fault_flags: u32)`: records fault metadata for `QUEUE_QUERY_FAULT`, marks dependent syncobjs with `ATRIUM_GPU_NOTE_ERROR`, and triggers reset-charge accounting on the owning `Account`.
- `fe.on_watchdog_tick() -> bool`: sweeps expired `SCHED_JAIL` leases, `RESP_LEASE` inactivity/TTL expiry, `LONG_RUNNING` preemption deadlines, and deferred-free lists; returns `true` iff the hardware driver must re-arm the timer.

### 2.3 Unified Locking, Usercopy & Lifetime Rules

`atrium-gpu-fe` enforces one strict lock hierarchy across all drivers (`WITNESS`-clean — never sleep while holding a `mtx`, never call `copyin`/`copyout` while holding any lock):

1. `fe.accounts_sx` (sleepable `sx` lock for jail account table & `ENUM_USAGE` snapshots) →
2. `fe.leases_sx` (sleepable `sx` lock for `SCHED_JAIL` and `RESP_LEASE` tables) →
3. `bo.seal_sx` (sleepable `sx` lock serializing `BO_SEAL` PTE/pager write revocation) →
4. `vm.bind_sx` (sleepable `sx` lock for per-VM VA & binding tables) →
5. `bo.state_mtx` (non-sleepable `mtx` for `Mutable`/`Sealing`/`Sealed`, `lost`, `active_map_fds`) →
6. `syncobj.mtx` (non-sleepable `mtx` for timeline counter, error word, and `knlist`) →
7. `hw.sc_lock` (hardware softc `mtx` — **never** acquires any `fe` lock; never sleeps; watchdog task clears `watchdog_armed = 0` under `sc_lock` *before* calling `fe.on_watchdog_tick()` and re-arms via `arm_watchdog()` if `true`, preserving the Stage 2a Nit 2 fix).

**Lock-free usercopy invariant:** Every `copyin`/`copyout` (`bo_xfer`, `QUERY_CAPS` buffer fill, `ENUM_USAGE` 16-entry batched copyout, `VCN_SUBMIT` `params_ptr` & `ref_bo_fds_ptr`, `COPY` ops) is performed with **zero kernel locks held** (holding only refcounted `Arc`s or stack-buffered snapshots).

**Deferred-free invariant (unchanged from ABI v2.1 §5.11):** A BO's pages and its `Account` `Charge` are released **only** after (a) all `bo_fd`, `share_fd`, `map_fd`, and display scanout pins drop to zero, **and** (b) every queue submission referencing any VM where the BO was bound has retired (or been cleared by reset + GL2 cache flush).

---

## 3. Mandatory Per-GPU Security Floor vs. Capability-Gated Feature Matrix (D4)

### 3.1 `ATRIUM_GPU_CAP_SECURITY_FLOOR` (`cap_id = 19`, `uint64_t` bitmask)

A GPU is eligible to host app executors (`gpu-brokerd` `proven_isolation == true`) **if and only if BOTH conditions hold (defense in depth):**
1. **Kernel self-attestation:** `(cap_security_floor & ATRIUM_GPU_SEC_FLOOR_REQUIRED) == ATRIUM_GPU_SEC_FLOOR_REQUIRED`, **AND**
2. **Broker policy & build attestation:** The GPU is allowed (not quarantined) by `gpu-brokerd`'s operator policy (`PROVEN_GPUS` / `/var/db/atrium/gpu-policy.toml`) and its `ATRIUM_BUILD_ID` matches the attested driver policy ([`gpu-isolation.md`](gpu-isolation.md)). A driver kmod can never unilaterally bypass operator quarantine.

| Bit | Flag | Mandatory invariant enforced by kernel | RDNA2 (`gfx1036`) | RDNA4 (`gfx1201`) |
|---|---|---|---|---|
| `0` | `SEC_VM_ISOLATION` | Per-VM GPUVM page tables + non-overlapping VMIDs; cross-VM DMA impossible. | Proven (`si_client_test`) | Proven (`si_client_test`) |
| `1` | `SEC_GPU_WX` | `VM_BIND2` enforces W^X (`BIND_EXEC` requires `BIND_READ_ONLY`; data PTEs non-exec). | Proven | Proven |
| `2` | `SEC_PRIVREG_FILTER` | Client IBs cannot write privileged registers (`CP` / `GRBM` / `MMHUB` / `SRBM`). | Proven (`si_privreg`) | Proven (`si_privreg`) |
| `3` | `SEC_ACCOUNT_PER_JAIL` | All `CLIENT_OPEN` fds for one `jail_id` share one `Account`; quotas bound the app (`EDQUOT`). | Proven (`si_quota`) | Step 2b.4 (`atrium-gpu-fe`) |
| `4` | `SEC_RESET_CHARGED` | Hang/fault resets charge culprit `(jail_id, owner_uid)` (3 resets/60 s → 60 s ban; never wedges host). | Proven (`si_contain`) | Step 2b.4 (`atrium-gpu-fe`) |
| `5` | `SEC_CACHE_ISOLATED` | GL2 invalidate before client IB + writeback/invalidate before page return; NC/coherent maps. | Proven (`si_cache`) | Step 2b.4 (R9700 verify) |
| `6` | `SEC_LEFTOVER_CLEAN` | Cross-owner LDS, VGPR, SGPR, and parameter-cache confinement (turn cleaner or proven HW CU mask; D6). | Proven (`si_leftover`) | Step 2b.4 (`si_leftover` on R9700) |
| `7` | `SEC_DUMMY_PAGE_FAULT` | Faulting client addresses redirect to zeroed/isolated fault sink (no shared leak across owners). | Proven (`next26` + 8c) | Step 2b.4 |
| `8` | `SEC_BROKER_LEASE` | Control node enforces `broker_lease` + `compositor_lease` per ioctl (`(pr_name, cr_uid, cr_ruid)`). | Proven (Stage 2a) | Proven (Stage 2a) |

```c
#define ATRIUM_GPU_SEC_VM_ISOLATION     (1ull << 0)
#define ATRIUM_GPU_SEC_GPU_WX           (1ull << 1)
#define ATRIUM_GPU_SEC_PRIVREG_FILTER   (1ull << 2)
#define ATRIUM_GPU_SEC_ACCOUNT_PER_JAIL (1ull << 3)
#define ATRIUM_GPU_SEC_RESET_CHARGED    (1ull << 4)
#define ATRIUM_GPU_SEC_CACHE_ISOLATED   (1ull << 5)
#define ATRIUM_GPU_SEC_LEFTOVER_CLEAN   (1ull << 6)
#define ATRIUM_GPU_SEC_DUMMY_PAGE_FAULT (1ull << 7)
#define ATRIUM_GPU_SEC_BROKER_LEASE     (1ull << 8)

#define ATRIUM_GPU_SEC_FLOOR_REQUIRED ( \
    ATRIUM_GPU_SEC_VM_ISOLATION   | ATRIUM_GPU_SEC_GPU_WX        | \
    ATRIUM_GPU_SEC_PRIVREG_FILTER | ATRIUM_GPU_SEC_ACCOUNT_PER_JAIL | \
    ATRIUM_GPU_SEC_RESET_CHARGED  | ATRIUM_GPU_SEC_CACHE_ISOLATED | \
    ATRIUM_GPU_SEC_LEFTOVER_CLEAN | ATRIUM_GPU_SEC_DUMMY_PAGE_FAULT | \
    ATRIUM_GPU_SEC_BROKER_LEASE )
```

Any GPU failing either check remains usable for `frescod`'s compositor-only scanout (`gpu-brokerd.md` §3.2.2), but `gpu-brokerd` **must refuse** to mint app executors on it.

### 3.2 Capability-Gated Feature Matrix (Varies by Hardware)

| Capability / Queue Family | TLV / Flag | RDNA2 iGPU (`gfx1036`, APU) | RDNA4 dGPU (`gfx1201`, R9700) |
|---|---|---|---|
| **Device-local VRAM heap** | `CAP_HEAPS` (`HEAP_DEVICE = 0`) | No (System/GTT only; `VRAM_EVICT` → `EOPNOTSUPP`) | Yes (32 GiB VRAM + BAR0 + `VRAM_EVICT_JAIL`) |
| **Inline DCC** | `CAP_BIND_FEATURES` (`BIND_FEAT_DCC`) | No | Yes (`BO_DCC`, PTE.D, 256 KiB align) |
| **Graphics & Compute queues** | `CAP_QUEUE_FAMILIES` (`GFX`, `COMPUTE`) | Yes (KIQ / turn-managed shared GFX) | Yes (MES 12 hardware queues) |
| **SDMA `COPY` queue** | `CAP_QUEUE_FAMILIES` (`COPY`) | Yes (`rdna2_sdma.c`, kernel-written packets) | **Added in Step 2b.4** (`sdma.c` SDMA0/1) |
| **User-mode doorbell queues** | `QFAM_USER_MODE` | **No** (no MES; `EOPNOTSUPP`) | Yes (trusted compositor/broker `ALLOW_USER_QUEUES`) |
| **Hardware preemption (`CWSR`)** | `CAP_PREEMPTION` + `QFAM_PREEMPT_MID` | **No** (`PREEMPT_NONE`; `LONG_RUNNING` → `EOPNOTSUPP`) | **Added in Step 2b.4** (`PREEMPT_WAVE` once TBA loaded) |
| **`BO_SEAL` immutable sharing** | `CAP_BIND_FEATURES` (`BIND_FEAT_BO_SEAL`) | **Added in Step 2b.3** (`atrium-gpu-fe` + `rdna2_vm`) | Yes (unified in `atrium-gpu-fe` + GPU PTE downgrade) |
| **`BO_EXPORT_MAP` direct CPU map** | `CAP_BIND_FEATURES` (`BIND_FEAT_EXPORT_MAP`) | Yes (unified in `atrium-gpu-fe`) | **Added in Step 2b.4** (coherence-verified) |
| **Hardware compute features** | `CAP_HW_COMPUTE` (`cap_id = 20`) | `FP16`, `WAVE32`, `WAVE64`, `SUBGROUP` | `FP16`, `BF16`, `FP8`, `WMMA`, `RT_BVH8`, `WAVE32/64`, `SUBGROUP` |
| **SMU telemetry (`QUERY_TELEMETRY`)** | `CAP_TELEMETRY` (`cap_id = 12`) | **Added in Step 2b.3** (`rdna2_smu.c` SMU 13.0.5) | **Added in Step 2b.4** (`smu_metrics.rs` SMU 14.0.2/3) |
| **VCN Video Decode / Encode** | `CAP_QUEUE_FAMILIES` (`VIDEO_DEC`, `VIDEO_ENC`) + `CAP_VCN_CODECS` (`cap_id = 21`) | Optional (VCN 3.1.1; Step 2b.5) | Step 2b.5 (VCN 5.0; H.264/HEVC/AV1/VP9) |
| **Display ABI 3.2 (multi-plane/YUV/share_fd)** | `/dev/atrium-display<N>` `PLANES` (`'D', 73`) | Step 2b.5 (DCN 3.1.5) | Step 2b.5 (DCN 4.0.1) |

---

## 4. Canonical `include/atrium/gpu_abi_v3.h` Specification

### 4.1 Versioning, Alignment & v2.x → v3 Convergence Table

1. **ABI Version:** `ATRIUM_GPU_ABI_MAJOR = 3`, `ATRIUM_GPU_ABI_MINOR = 0` (emitted in `ATRIUM_GPU_CAP_ABI_VERSION`).
2. **Struct layout invariants (compile-checked with C11 `_Static_assert` in the header and Rust `const` asserts in `atrium-gpu-fe/src/abi.rs`):**
   - Every new v3 GPU ioctl argument struct starts with `uint32_t struct_size; uint32_t flags;` (or `_reserved` when no flags exist).
   - Total size is an exact multiple of 8 bytes with **zero implicit padding**.
   - Every unknown flag bit or non-zero `_pad`/`_reserved` field returns `EINVAL`.
   - Every fd field is `int32_t` with `-1` meaning "none".
   - Every pointer field is a `uint64_t` user address paired with an explicit `uint32_t count` checked against a hard ABI cap before allocation or `copyin()`.
3. **Convergence Table (`atrium_gpu_amd_abi.h` vs. `include/atrium/gpu_abi_v2.h` → canonical `gpu_abi_v3.h`):**

   Because `atrium_gpu_amd_abi.h` is the live wire contract already shipped in both kernel modules and `atrium-gpu-rs`, `include/atrium/gpu_abi_v3.h` freezes the **live silicon layouts** for all existing ioctls so `atrium_gpu_amd_abi.h` becomes a zero-breakage `#include "../../include/atrium/gpu_abi_v3.h"` shim:

   | Symbol / Ioctl | Live `atrium_gpu_amd_abi.h` | Stale `gpu_abi_v2.h` | Canonical `gpu_abi_v3.h` resolution |
   |---|---|---|---|
   | `ATRIUM_GPU_ENGINE_*` | `GFX=0, COMPUTE=1, COPY=3` | `GFX=1, COMPUTE=2, COPY=3` | **Keep live (`0, 1, 3`)**; add `VIDEO_DEC=4, VIDEO_ENC=5` |
   | `atrium_gpu_heap_info` | 16 B (`kind, flags, size`; `DEVICE=0, SYSTEM=1`) | 24 B (`heap_index, flags, size, min_align`; bitmask) | **Keep live 16 B** (`HEAP_DEVICE=0, HEAP_SYSTEM=1`); add `HEAP_FLAG_LOST_ON_RESET=0x1` in `flags` |
   | `ATRIUM_GPU_BO_*` | `VRAM=0x1, CPU_ACCESS=0x2, DCC=0x4, EXPORTABLE=0x8` | `CPU_ACCESS=0x1, SCANOUT=0x2` | **Keep live (`0x1..0x8`)**; add `BO_SCANOUT=0x10` |
   | `ATRIUM_GPU_BIND_READ_ONLY` | `ATRIUM_GPU_BIND_READONLY = 0x1` | `ATRIUM_GPU_BIND_READ_ONLY = 0x1` | Canonical `ATRIUM_GPU_BIND_READ_ONLY = 0x1` + `#define ATRIUM_GPU_BIND_READONLY ATRIUM_GPU_BIND_READ_ONLY` alias |
   | `VM_CREATE` / `BO_XFER` / `SYNCOBJ_*` / `QUEUE_MAP` | `'A', 0..2, 8..14` on `device_fd` (live sizes) | `'A', 68, 73..74, 84..87` on object fds (unused) | **Keep active live `'A', 0..2, 6, 8..16, 25..28`** (`3..5, 7, 17..24` remain retired/reserved); unused v2 numbers `68..70, 73..74, 84..87` stay reserved |
   | `QUERY_CAPS` | `'A', 15` (16 B `atrium_gpu_caps_query`) | `'A', 64` (24 B) | Keep `'A', 15` compat + add `'A', 100` `QUERY_CAPS_V3` (`struct atrium_gpu_caps_query_v3`, 24 B) |
   | `QUERY_TELEMETRY` | *(not yet implemented)* | `'A', 88` (40 B `atrium_gpu_telemetry`, 0 callers) | **Retire unused 40 B v2 draft**; `'A', 88` exclusively owns 48 B `struct atrium_gpu_telemetry_v3` |
   | `CLIENT_OPEN` (`'A', 65`) | Includes `owner_uid` + `CLIENT_OWNER_UID (0x4)` + `CLIENT_COMPOSITOR (0x8)` | `_pad` at trailing u32 | **Keep live Stage 2a layout** (`owner_uid` + `0x4` + `0x8`) |
   | Stage 2a control ioctls | `'A', 91, 94..99` (`SCHED_V2`, `RESP_LEASE`, `VRAM_EVICT`, `BO_EXPORT_MAP`, `SCHED_JAIL`, `ENUM_USAGE`, `VRAM_EVICT_JAIL`) | Missing `94..99` | **Include `'A', 91, 94..99` normatively** in `gpu_abi_v3.h` |

### 4.2 `QUERY_CAPS` (`'A', 15`) & `QUERY_CAPS_V3` (`'A', 100`)

`atrium-gpu-fe/src/caps.rs` emits **one** TLV stream where every record's `cap_data` is zero-padded to an **8-byte multiple** (`(cap_size + 7) & ~7`, which is also 4-byte aligned for legacy `'A', 15` readers). Both `'A', 15` and `'A', 100` serve the exact same TLV stream:

```c
struct atrium_gpu_caps_query_v3 {		/* 24 bytes, 0 implicit padding; 'A', 100 */
	uint32_t struct_size;
	uint32_t flags;				/* must be 0 */
	uint64_t out_caps_ptr;			/* user buffer of 8-byte-aligned TLV records */
	uint64_t out_caps_size;			/* in: buffer bytes (<= 64 KiB); out: bytes needed */
};
_Static_assert(sizeof(struct atrium_gpu_caps_query_v3) == 24, "caps_query_v3 size");
#define ATRIUM_GPU_IOC_QUERY_CAPS_V3	_IOWR('A', 100, struct atrium_gpu_caps_query_v3)

/* CAP_HW_COMPUTE (cap_id = 20) payload: native compute/AI capability descriptor. */
#define ATRIUM_GPU_COMPUTE_FP16		(1ull << 0)
#define ATRIUM_GPU_COMPUTE_BF16		(1ull << 1)
#define ATRIUM_GPU_COMPUTE_FP8		(1ull << 2)
#define ATRIUM_GPU_COMPUTE_FP64		(1ull << 3)
#define ATRIUM_GPU_COMPUTE_WMMA		(1ull << 4)
#define ATRIUM_GPU_COMPUTE_RT_BVH8	(1ull << 5)
#define ATRIUM_GPU_COMPUTE_WAVE32	(1ull << 6)
#define ATRIUM_GPU_COMPUTE_WAVE64	(1ull << 7)
#define ATRIUM_GPU_COMPUTE_SUBGROUP	(1ull << 8)

struct atrium_gpu_cap_hw_compute {		/* 32 bytes, 0 implicit padding */
	uint64_t feature_flags;			/* ATRIUM_GPU_COMPUTE_* */
	uint32_t cu_count;			/* active compute units / WGPs*2 */
	uint32_t lds_bytes_per_cu;		/* local data share bytes per CU */
	uint32_t max_workgroup_size;		/* max threads per workgroup */
	uint32_t max_vgprs_per_thread;		/* architectural VGPR limit */
	uint32_t preferred_wave_size;		/* 32 or 64 */
	uint32_t _pad;
};
_Static_assert(sizeof(struct atrium_gpu_cap_hw_compute) == 32, "cap_hw_compute size");
```

**Normative TLV Table (v3):**

| `cap_id` | Constant | Payload | Notes |
|---|---|---|---|
| `1` | `CAP_ABI_VERSION` | `{ u32 major, u32 minor }` (8 B) | `{ 3, 0 }` |
| `2` | `CAP_VENDOR` | NUL-terminated UTF-8 string (8 B padded) | Informational only; never used for routing/policy |
| `3` | `CAP_HEAPS` | `atrium_gpu_heap_info[]` (16 B each) | Live 16 B layout (`kind, flags, size`) |
| `4` | `CAP_QUEUE_FAMILIES` | `atrium_gpu_queue_family_info[]` (16 B each) | `COMPUTE(0)`, `GFX(1)`, `COPY(2)`, `VIDEO_DEC(3)`, `VIDEO_ENC(4)` |
| `5` | `CAP_ADDRESS_SPACE` | `{ u64 va_base, va_size, va_align }` (24 B) | Validated VA window |
| `9` | `CAP_BIND_FEATURES` | `u64` bitmask | `SPARSE (0x1)`, `READ_ONLY (0x2)`, `EXEC (0x4)`, `UNBIND (0x8)`, `DCC (0x10)`, **`BO_SEAL (0x20)`**, **`EXPORT_MAP (0x40)`** |
| `10` | `CAP_SUBMIT_FEATURES` | `u64` bitmask | `USER_QUEUE (0x1)`, `GPU_WAIT (0x2)`, **`LONG_RUNNING (0x4)`**, **`TIMELINE_ERROR (0x8)`** |
| `11` | *(retired)* | — | **`CAP_VULKAN_EXTENSIONS` retired in v3** (never emitted) |
| `12` | `CAP_TELEMETRY` | `u64` bitmask | `SMU_THERMAL (0x1)`, `SMU_CLOCKS (0x2)`, `SMU_POWER (0x4)`, `GPU_BUSY (0x8)` |
| `13` | `CAP_LOST_GENERATION` | `u64` | Incremented on every device-wide reset |
| `14` | `CAP_LIMITS` | `atrium_gpu_limits` (56 B) | `max_blob`, `max_bind_ops`, `max_deps`, default `atrium_gpu_quota` |
| `15` | `CAP_CLOCK` | `{ u64 timestamp_hz, u32 valid_bits, u32 _pad }` (16 B) | Constant-rate always-on GPU refclk frequency (invariant across DPM P-states) |
| `16` | `CAP_PREEMPTION` | `atrium_gpu_preemption_info[]` (16 B each) | Per-family `PREEMPT_{NONE,DRAW,WAVE,INSTRUCTION}` + `worst_case_ns` |
| `18` | `CAP_ISA` | `{ u32 family, u32 revision, char name[24] }` (32 B) | Compiler/command-builder target selector |
| **`19`** | **`CAP_SECURITY_FLOOR`** | `u64` bitmask | **Mandatory isolation attestation bits (§3.1)** |
| **`20`** | **`CAP_HW_COMPUTE`** | `struct atrium_gpu_cap_hw_compute` (32 B) | Native compute/AI hardware capabilities |
| **`21`** | **`CAP_VCN_CODECS`** | `struct atrium_gpu_vcn_codec_info[]` (16 B each) | Supported decode/encode codecs, max dimensions, 10-bit flags |
| `0x100` | `CAP_FEATURES_V1` | `u32` bitmask (padded to 8 B) | Retained for Stage 1/2a compat |

### 4.3 `BO_SEAL` Parity on RDNA2 & RDNA4 (`'A', 75`) — Race-Free 3-State Protocol

`ATRIUM_GPU_IOC_BO_SEAL` (`'A', 75`, 24 bytes: `struct_size, flags, wait_syncobj_fd, _pad, wait_value`) is unified in `atrium-gpu-fe/src/bo.rs` and **mandatory on both RDNA2 and RDNA4** (`ATRIUM_GPU_BIND_FEAT_BO_SEAL`).

To prevent both FreeBSD `WITNESS` sleep-under-`mtx` panics and concurrent-mutation TOCTOU races, `BO_SEAL` uses a **3-state machine (`Mutable -> Sealing -> Sealed`)** guarded by `bo.state_mtx` (non-sleepable) and `bo.seal_sx` (sleepable, ranked above `vm.bind_sx`):

1. **Enter `Sealing` under `bo.state_mtx`:**
   - If `bo.imported` → return `EPERM`.
   - If `bo.seal_state == Sealed` → return `0` (idempotent).
   - If `bo.seal_state == Sealing` or `bo.active_map_fds > 0` → return `EBUSY`.
   - Transition `bo.seal_state = Sealing` and **drop `bo.state_mtx`**.
   - **Invariant while `Sealing` or `Sealed`:** Any concurrent `BO_WRITE`, `BO_EXPORT_MAP`, `mmap(PROT_WRITE)`, RW `VM_BIND`, or `VM_BIND2` without `ATRIUM_GPU_BIND_READ_ONLY` fails immediately (`EBUSY` while `Sealing`, `EACCES` once `Sealed`).
2. **Wait-before-seal (zero locks held):**
   - If `wait_syncobj_fd >= 0`, wait (interruptible, bounded) until `wait_value`.
   - If the wait fails or the syncobj carries an error (hung/faulted producer), re-acquire `bo.state_mtx`, revert `Sealing -> Mutable`, drop `bo.state_mtx`, and return the error — never sealing unwritten/corrupt bytes.
3. **Revoke all writes under `bo.seal_sx` (sleepable, NO `mtx` held):**
   - Acquire `bo.seal_sx` (lock order: `bo.seal_sx -> vm.bind_sx`, `WITNESS`-clean).
   - Call `hw.bo_seal_revoke_writes(bo, &bound_vms)`:
     - Revokes all CPU writable mappings (`cdev_mgtdev_pager_free_pages` / `VM_OBJECT_WLOCK` safe under `sx`).
     - Walks every bound VM (`vm.bind_sx`) and downgrades all existing GPU PTEs for `bo` to **read-only (`!WRITE`)** — closing the live RDNA4 gap where `amd_bo_seal_revoke_writes` previously only revoked CPU mappings — and flushes GPU TLBs synchronously.
     - Issues a GL2 writeback/invalidate so every importing VM, CPU reader, and Display 3.2 plane sees the producer's final writes deterministically (required on RDNA2 NC mappings).
4. **Commit `Sealed`:**
   - Acquire `bo.state_mtx`, set `bo.seal_state = Sealed`, drop `bo.state_mtx`, drop `bo.seal_sx`.
   - `BO_QUERY` henceforth sets `ATRIUM_GPU_BOQ_SEALED`.

### 4.4 SDMA `COPY` Queue Parity on RDNA4 (`ATRIUM_GPU_QUEUE_FAMILY_COPY = 2`)

RDNA2 (`atrium-gpu-amd/rdna2/rdna2_sdma.c`) already implements kernel-written checked SDMA copy/fill queues (`ATRIUM_GPU_QUEUE_FAMILY_COPY = 2`, `struct atrium_gpu_copy_op` 32 B, `MAX_OPS = 64`, `MAX_BYTES = 256 MiB`). ABI v3 moves copy-op validation into `atrium-gpu-fe/src/queue.rs` and adds RDNA4 parity (`atrium-gpu-amd/sdma.c`, Step 2b.4):
- **Shared validation (zero locks held during `copyin`):** Copy at most `64` `atrium_gpu_copy_op` records (`<= 2,048 B` bounded stack array); reject unknown `op`, `size == 0`, cumulative bytes `> 256 MiB`, unaligned `FILL` (`dst_va % 4 != 0 || size % 4 != 0`), or any range outside `[va_base, va_base + va_size)` (using checked addition). Clients never write raw SDMA packets.
- **RDNA4 hardware path:** Emits checked SDMA 7.0 linear copy/constant-fill packets on SDMA0/SDMA1 tagged with the queue's VMID, bracketed by GL2/GCR cache acquire and release fence + GL2 coherence flush so `SEC_CACHE_ISOLATED` holds with copy queues enabled.
- **Containment:** An SDMA page fault or hang resets only the offending SDMA engine/queue, fails its out-syncobj with `ATRIUM_GPU_ERR_FAULT` / `ATRIUM_GPU_ERR_HANG`, and charges the culprit `Account` without disturbing GFX/COMPUTE queues.

### 4.5 `QUERY_TELEMETRY` (`'A', 88`) & `CLOCK_CALIBRATE` (`'A', 89`)

`'A', 88` exclusively owns the 48-byte `struct atrium_gpu_telemetry_v3` (retiring the unused 40-byte `gpu_abi_v2.h` draft layout):

```c
#define ATRIUM_GPU_THERMAL_NOMINAL	0u
#define ATRIUM_GPU_THERMAL_WARM		1u
#define ATRIUM_GPU_THERMAL_THROTTLING	2u
#define ATRIUM_GPU_THERMAL_CRITICAL	3u

#define ATRIUM_GPU_THROTTLE_THERMAL	0x1u
#define ATRIUM_GPU_THROTTLE_POWER	0x2u
#define ATRIUM_GPU_THROTTLE_CURRENT	0x4u
#define ATRIUM_GPU_THROTTLE_OTHER	0x8u

struct atrium_gpu_telemetry_v3 {		/* 48 bytes, 0 implicit padding; 'A', 88 */
	uint32_t struct_size;
	uint32_t flags;				/* must be 0 */
	uint64_t out_sample_ns;			/* CLOCK_MONOTONIC of cached SMU sample */
	uint64_t out_busy_ns;			/* device_fd: own jail; control_fd: device-wide */
	uint32_t out_thermal_tier;		/* ATRIUM_GPU_THERMAL_* (2-bit coarse tier) */
	uint32_t out_throttle_mask;		/* control_fd / ALLOW_PERF only; 0 on app fds */
	uint32_t out_gfx_mhz;			/* control_fd / ALLOW_PERF only; 0 on app fds */
	uint32_t out_mem_mhz;			/* control_fd / ALLOW_PERF only; 0 on app fds */
	uint32_t out_power_mw;			/* control_fd / ALLOW_PERF only; 0 on app fds */
	uint32_t out_temp_edge_mc;		/* milli-Celsius; control_fd / ALLOW_PERF only */
};
_Static_assert(sizeof(struct atrium_gpu_telemetry_v3) == 48, "telemetry_v3 size");
#define ATRIUM_GPU_IOC_QUERY_TELEMETRY	_IOWR('A', 88, struct atrium_gpu_telemetry_v3)
```

**Side-channel & rate-limiting rules (enforced in `atrium-gpu-fe/src/telemetry.rs`):**
- **App `device_fd` (without `ALLOW_PERF`):** Receives **only** `out_thermal_tier` (2-bit coarse enum), own-jail `out_busy_ns`, and `out_sample_ns` — **both `out_busy_ns` and `out_sample_ns` are quantized/cached at `>= 1 s` (`<= 1 Hz`)**. All clock, power, temperature, and throttler fields are zeroed.
- **Control `control_fd` (`gpu-brokerd`) or `ALLOW_PERF` dev fd:** Receives validated SMU telemetry from `smu_metrics.rs` (RDNA4 SMU 14.0.2/3) or `rdna2_smu.c` (RDNA2 SMU 13.0.5), cached at `>= 100 ms`.
- **`CLOCK_CALIBRATE` (`'A', 89`, 32 bytes):** Matches `gpu_abi_v2.h:425-431` (`struct_size, flags, out_gpu_timestamp, out_cpu_ns, out_max_deviation_ns`). Reads the **always-on constant-rate GPU refclk counter** (`CAP_CLOCK.timestamp_hz`, invariant across DPM P-states and readable without waking GFXOFF) bracketed by two `nanouptime()` calls.

### 4.6 Hardware-Gated `CWSR` & `LONG_RUNNING` Queues (Preemptible GPUs Only)

`ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING` (`0x4u` on `QUEUE_CREATE`) is accepted **only** when:
1. `family_id == ATRIUM_GPU_QUEUE_FAMILY_COMPUTE`, **and**
2. `CAP_PREEMPTION` reports `granularity >= ATRIUM_GPU_PREEMPT_WAVE` (MIT/BSD-licensed CWSR trap-handler binary `TBA` loaded and verified at attach), **and**
3. The jail has fewer than `ATRIUM_GPU_MAX_LONG_RUNNING_PER_JAIL` (**`2`**) active `LONG_RUNNING` queues (preventing MES HQD / save-area exhaustion), **and**
4. The jail's `Account` has VRAM quota headroom for the per-queue CWSR save area (`ATRIUM_AMD_CWSR_SAVE_BYTES = 256 KiB` or hardware-queried save size, charged via `Charge` and refunded on close).

- **RDNA2 (`gfx1036`, non-preemptible):** `CAP_PREEMPTION` reports `ATRIUM_GPU_PREEMPT_NONE`, and `QUEUE_CREATE(LONG_RUNNING)` **always fails closed with `EOPNOTSUPP`**.
- **Preemption watchdog & `FocusLease` interaction:** Under contention or higher-priority submission, MES issues a `SUSPEND` (CWSR wave save); if the queue fails to preempt within `worst_case_ns` (default `50 ms`), it is killed and charged to its `Account`. When `gpu-brokerd` applies `ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED` to a U2 jail during a `FocusLease`, that jail's `LONG_RUNNING` queues remain **suspended for the lease duration** (never auto-resuming to burn 50 ms CWSR slices against U0).

### 4.7 Typed Kernel-Validated `VCN` Video Queues (`VIDEO_DEC = 3`, `VIDEO_ENC = 4`)

`VIDEO_DEC` (`family_id = 3`) and `VIDEO_ENC` (`family_id = 4`) queues **refuse** raw `QUEUE_SUBMIT` (`'A', 83` → `EOPNOTSUPP`) and accept only typed, kernel-validated `ATRIUM_GPU_IOC_VCN_SUBMIT` (`'A', 101`):

```c
#define ATRIUM_GPU_VCN_CODEC_H264	1u
#define ATRIUM_GPU_VCN_CODEC_HEVC	2u
#define ATRIUM_GPU_VCN_CODEC_VP9	3u
#define ATRIUM_GPU_VCN_CODEC_AV1	4u

#define ATRIUM_GPU_VCN_FLAG_10BIT	0x1u
#define ATRIUM_GPU_VCN_FLAG_ENCODE	0x2u	/* else decode */

struct atrium_gpu_vcn_codec_info {		/* 16 bytes; CAP_VCN_CODECS element */
	uint32_t codec;				/* ATRIUM_GPU_VCN_CODEC_* */
	uint32_t flags;				/* ATRIUM_GPU_VCN_FLAG_* */
	uint32_t max_width;
	uint32_t max_height;
};
_Static_assert(sizeof(struct atrium_gpu_vcn_codec_info) == 16, "vcn_codec_info size");

/* Written by VCN into feedback_bo_fd at feedback_offset on VIDEO_ENC completion. */
struct atrium_gpu_vcn_enc_feedback {		/* 16 bytes */
	uint32_t status;			/* 0 = ok, non-zero = encoder error */
	uint32_t encoded_bytes;			/* compressed bytes written to bitstream_bo_fd */
	uint64_t reserved;
};
_Static_assert(sizeof(struct atrium_gpu_vcn_enc_feedback) == 16, "vcn_enc_feedback size");

#define ATRIUM_GPU_VCN_MAX_REFS		16u
#define ATRIUM_GPU_VCN_MAX_PARAMS_BYTES	(16u * 1024u)

struct atrium_gpu_vcn_submit {			/* 120 bytes, 0 implicit padding; on queue_fd; 'A', 101 */
	uint32_t struct_size;
	uint32_t flags;				/* must be 0 */
	uint32_t codec;				/* ATRIUM_GPU_VCN_CODEC_* */
	uint32_t profile;			/* codec-specific profile enum */
	uint32_t width;				/* 16..=max_width */
	uint32_t height;			/* 16..=max_height */
	int32_t  bitstream_bo_fd;		/* input bitstream (DEC) or output bitstream (ENC) */
	uint32_t bitstream_offset;
	uint32_t bitstream_size;
	int32_t  surface_bo_fd;			/* NV12/P010 output (DEC) or input (ENC) */
	uint32_t surface_luma_offset;
	uint32_t surface_chroma_offset;
	uint32_t surface_pitch;
	uint32_t ref_count;			/* <= ATRIUM_GPU_VCN_MAX_REFS (16) */
	uint64_t ref_bo_fds_ptr;		/* int32_t[ref_count] DPB reference BO fds */
	uint64_t params_ptr;			/* user ptr copied ONCE by kernel (<= 16 KiB; eliminates TOCTOU) */
	uint32_t params_size;			/* <= ATRIUM_GPU_VCN_MAX_PARAMS_BYTES */
	int32_t  feedback_bo_fd;		/* VIDEO_ENC: writable feedback BO; VIDEO_DEC: -1 */
	uint32_t feedback_offset;		/* 8-byte aligned; feedback_offset + 16 <= bo.size */
	int32_t  in_fence_fd;			/* syncobj_fd or -1 */
	int32_t  out_fence_fd;			/* syncobj_fd or -1 */
	uint32_t _pad;				/* must be 0 */
	uint64_t in_fence_value;
	uint64_t out_fence_value;
	uint64_t out_seqno;
};
_Static_assert(sizeof(struct atrium_gpu_vcn_submit) == 120, "vcn_submit size");
#define ATRIUM_GPU_IOC_VCN_SUBMIT	_IOWR('A', 101, struct atrium_gpu_vcn_submit)
```

**Security invariants enforced in `atrium-gpu-fe` before touching VCN hardware:**
- **Zero double-fetch TOCTOU:** `params_ptr` (`<= 16 KiB`) and `ref_bo_fds_ptr` (`<= 16 × 4 B`) are copied **once** (lock-free `copyin`) into kernel-private memory before validation and packet emission.
- **Full NV12 / P010 bounds & write-target enforcement:**
  - `bytes_per_sample = (profile_10bit) ? 2 : 1`; require `surface_pitch >= checked_mul(width, bytes_per_sample)` and hardware pitch alignment (`256 B`).
  - Require `checked_add(surface_luma_offset, checked_mul(surface_pitch, height)) <= surface_bo.size` **and** `checked_add(surface_chroma_offset, checked_mul(surface_pitch, (height + 1) / 2)) <= surface_bo.size`.
  - Require `checked_add(bitstream_offset, bitstream_size) <= bitstream_bo.size`.
  - All write targets (`surface_bo_fd` on `VIDEO_DEC`; `bitstream_bo_fd` and `feedback_bo_fd` on `VIDEO_ENC`) must be **neither `BOQ_SEALED` nor `BOQ_IMPORTED`** (`EACCES` otherwise).
  - Every referenced BO must belong to this device and be bound inside the queue's **own isolated VMID** (VCN hub enforces GPUVM translation).
- **Fault containment:** Dedicated VCN watchdog resets VCN alone on bitstream/firmware hang, fails `out_fence_fd`, and charges the media jail's `Account` without disturbing GFX/COMPUTE/Display.

---

## 5. Display ABI 3.2 Extensions (`include/atrium/display_abi_v3.h`)

`include/atrium/display_abi_v2.h` already implements **Display ABI 3.1** (`'D', 64..72`). Display ABI **3.2** extends it compatibly with `'D', 73..74`:

### 5.1 New Formats, Modifiers & Fault Codes

```c
#define ATRIUM_DISPLAY_ABI_MAJOR	3
#define ATRIUM_DISPLAY_ABI_MINOR	2

/* Existing 3.1 formats: XRGB8888 (0), XRGB2101010 (1). */
#define ATRIUM_DISPLAY_FORMAT_RGBA16F	2  /* 64 bpp linear FP16 HDR */
#define ATRIUM_DISPLAY_FORMAT_NV12	3  /* 8-bit 4:2:0 semi-planar Y + interleaved UV */
#define ATRIUM_DISPLAY_FORMAT_P010	4  /* 10-bit-in-16-bit 4:2:0 semi-planar Y + UV */

/* Layout modifiers (existing: LINEAR = 0). */
#define ATRIUM_DISPLAY_MODIFIER_AMD_GFX10_64K_R_X	1ull /* RDNA2 SW_64KB_R_X */
#define ATRIUM_DISPLAY_MODIFIER_AMD_GFX12_64K_R_X	2ull /* RDNA4 tiled colour */
#define ATRIUM_DISPLAY_MODIFIER_AMD_GFX12_DCC		3ull /* RDNA4 tiled + inline DCC */

/* New Display 3.2 referee faults (3.1 uses 0..11). */
#define ATRIUM_DISPLAY_FAULT_BAD_MODIFIER		12
#define ATRIUM_DISPLAY_FAULT_BAD_PLANE			13
#define ATRIUM_DISPLAY_FAULT_BAD_CROP			14
#define ATRIUM_DISPLAY_FAULT_UNSEALED_SHARE		15 /* SHARE_FD direct scanout requires BO_SEAL */
```

### 5.2 Multi-Plane Discovery (`PLANES`, `'D', 73`) & Atomic Multi-Plane Commit (`COMMIT_PLANES`, `'D', 74`)

```c
#define ATRIUM_DISPLAY_MAX_PLANES_PER_OUTPUT	4u  /* 1 primary + up to 2 overlay + 1 cursor */

#define ATRIUM_DISPLAY_PLANE_PRIMARY		0u
#define ATRIUM_DISPLAY_PLANE_OVERLAY		1u
#define ATRIUM_DISPLAY_PLANE_CURSOR		2u

#define ATRIUM_DISPLAY_PLANE_DISABLE		0x1u /* turn plane off (fd must be -1) */
#define ATRIUM_DISPLAY_PLANE_SHARE_FD		0x2u /* `fd` is a sealed read-only GPU `share_fd` */
#define ATRIUM_DISPLAY_PLANE_PREMULTIPLIED	0x4u /* premultiplied alpha blending */

#define ATRIUM_DISPLAY_CS_BT601_LIMITED		0u
#define ATRIUM_DISPLAY_CS_BT709_LIMITED		1u
#define ATRIUM_DISPLAY_CS_BT2020_LIMITED	2u
#define ATRIUM_DISPLAY_CS_BT709_FULL		3u
#define ATRIUM_DISPLAY_CS_BT2020_FULL		4u

struct atrium_display_plane_info {		/* 40 bytes, 0 implicit padding */
	uint32_t plane_id;
	uint32_t output;
	uint32_t kind;				/* ATRIUM_DISPLAY_PLANE_{PRIMARY,OVERLAY,CURSOR} */
	uint32_t format_mask;			/* bit n = ATRIUM_DISPLAY_FORMAT_n supported */
	uint64_t modifier_mask;			/* bit n = ATRIUM_DISPLAY_MODIFIER_n supported */
	uint32_t max_width;
	uint32_t max_height;
	uint32_t flags;				/* bit 0 = supports sealed SHARE_FD direct scanout */
	uint32_t _pad;
};
_Static_assert(sizeof(struct atrium_display_plane_info) == 40, "plane_info size");

struct atrium_display_planes {			/* 32 bytes, 0 implicit padding; 'D', 73 */
	uint32_t struct_size;
	uint32_t flags;				/* must be 0 */
	uint32_t output;			/* output index */
	uint32_t capacity;			/* elements in out_planes_ptr (<= 4) */
	uint32_t out_count;
	uint32_t _pad;
	uint64_t out_planes_ptr;		/* atrium_display_plane_info[capacity] */
};
_Static_assert(sizeof(struct atrium_display_planes) == 32, "display_planes size");

struct atrium_display_plane_commit {		/* 104 bytes, 0 implicit padding */
	uint32_t plane_id;
	uint32_t flags;				/* ATRIUM_DISPLAY_PLANE_* */
	uint32_t format;			/* ATRIUM_DISPLAY_FORMAT_* */
	uint32_t color_space;			/* ATRIUM_DISPLAY_CS_* (YUV planes) */
	int32_t  fd;				/* bo_fd, or sealed share_fd when PLANE_SHARE_FD set, or -1 */
	uint32_t pitch;				/* primary / luma pitch in bytes */
	uint32_t chroma_pitch;			/* NV12/P010 UV plane pitch (0 for RGB) */
	uint32_t alpha_u16;			/* 0..=65535 (65535 = opaque; > 65535 -> EINVAL) */
	uint64_t luma_offset;			/* byte offset (0 for RGB) */
	uint64_t chroma_offset;			/* UV plane byte offset (0 for RGB) */
	uint64_t modifier;			/* ATRIUM_DISPLAY_MODIFIER_* */
	/* Source crop (16.16 fixed-point pixels) and destination CRTC rect (integer pixels). */
	uint32_t src_x_fp16, src_y_fp16, src_w_fp16, src_h_fp16;
	int32_t  dst_x, dst_y;
	uint32_t dst_w, dst_h;
	int32_t  in_fence_fd;			/* per-plane syncobj_fd or -1 */
	uint32_t _pad;				/* must be 0 */
	uint64_t in_fence_value;
};
_Static_assert(sizeof(struct atrium_display_plane_commit) == 104, "plane_commit size");

struct atrium_display_commit_planes {		/* 48 bytes, 0 implicit padding; 'D', 74 */
	uint32_t struct_size;
	uint32_t flags;				/* COMMIT_ASYNC | COMMIT_TEST_ONLY */
	uint32_t output;
	uint32_t plane_count;			/* 1..=ATRIUM_DISPLAY_MAX_PLANES_PER_OUTPUT */
	uint64_t planes_ptr;			/* atrium_display_plane_commit[plane_count] */
	int32_t  out_fence_fd;			/* signalled when all planes latch at vblank, or -1 */
	uint32_t out_failed_plane;		/* index or ATRIUM_DISPLAY_MULTI_NONE */
	uint64_t out_fence_value;
	uint32_t out_fault;			/* ATRIUM_DISPLAY_FAULT_* */
	uint32_t _pad;				/* must be 0 */
};
_Static_assert(sizeof(struct atrium_display_commit_planes) == 48, "commit_planes size");
#define ATRIUM_DISPLAY_IOC_PLANES		_IOWR('D', 73, struct atrium_display_planes)
#define ATRIUM_DISPLAY_IOC_COMMIT_PLANES	_IOWR('D', 74, struct atrium_display_commit_planes)
```

### 5.3 Zero-Copy Direct Scanout, Atomicity & Cross-GPU Rules

1. **Sealed `SHARE_FD` requirement:** Every plane with `ATRIUM_DISPLAY_PLANE_SHARE_FD` **must** reference a **`BO_SEAL`ed** BO (`ATRIUM_DISPLAY_FAULT_UNSEALED_SHARE` otherwise). This guarantees that a client cannot mutate pixel or `GFX12_DCC` compression metadata mid-scanout.
2. **Same-GPU enforcement (`EXDEV`):** `display_dev.c` resolves `fd` (via `ops->bo_fget` / `ops->share_fget` + `ops->bo_pin_scanout`) and every `in_fence_fd`/`out_fence_fd`, verifying all objects belong to the **same GPU device** as `/dev/atrium-display<N>`; cross-GPU fds fail with `EXDEV`.
3. **Multi-plane `in_fence_fd` atomicity:** All enabled planes' `in_fence_fd`s must signal before **any** plane latches. If **any** plane's `in_fence_fd` fails (hang/fault/reset), the entire `COMMIT_PLANES` drops atomically, holds the previous scanout buffers on all planes, and fails `out_fence_fd` so `frescod` falls back to composited rendering with zero black screen.
4. **`COMMIT_SYNC_GROUP` interaction:** Single-output `COMMIT_PLANES` returns `EINVAL` if `output` is currently a flip-locked member of a `COMMIT_SYNC_GROUP` (preserving Display 3.1's flip-lock invariant).
5. **Input validation:** Reject with `EINVAL` on duplicate `plane_id`s in `planes_ptr`, `alpha_u16 > 65535`, `PLANE_DISABLE` with `fd != -1`, or enabled plane with zero `src_w_fp16`/`src_h_fp16`/`dst_w`/`dst_h` or out-of-bounds crop (`ATRIUM_DISPLAY_FAULT_BAD_CROP`).
6. **Lifetime safety:** Pinning a scanout BO holds a reference on the BO (and its owner's `Account` charge) until the next vblank releases it — an app exiting mid-frame can never cause display DMA use-after-free.

---

## 6. Complete ABI v3 Ioctl Number Allocation Table

| Range | Group | Status | Commands |
|---|---|---|---|
| `0..28` *(active)* | `'A'` | Legacy v1/v2 compat (frozen; `3–5, 7, 17–24` retired) | `BO_ALLOC (0)`, `BO_WRITE (1)`, `BO_READ (2)`, `GET_IRQS (6)`, `SYNCOBJ_* (8..11)`, `VM_CREATE (12)`, `VM_BIND (13)`, `QUEUE_MAP (14)`, `QUERY_CAPS (15)`, `GPU_RESET (16)`, `SCHED (25)`, `POWERGATE (26)`, `VM_BIND2 (27)`, `VM_UNBIND (28)` |
| `65..83` *(active)* | `'A'` | ABI v2.3 core (frozen) | `CLIENT_OPEN (65)`, `SET_QUOTA (66)`, `QUERY_USAGE (67)`, `BO_MMAP_INFO (71)`, `BO_QUERY (72)`, `BO_SEAL (75)`, `BO_EXPORT_SHARE (76)`, `BO_IMPORT_SHARE (77)`, `QUEUE_CREATE (79)`, `QUEUE_RESET (80)`, `QUEUE_QUERY_FAULT (81)`, `QUEUE_MAP2 (82)`, `QUEUE_SUBMIT (83)` |
| **`88..89`** | `'A'` | **New in v3** | **`QUERY_TELEMETRY (88, 48 B)`**, **`CLOCK_CALIBRATE (89, 32 B)`** |
| `91, 94..99` | `'A'` | Stage 2a broker/sched (frozen) | `SCHED_V2 (91)`, `RESP_LEASE (94)`, `VRAM_EVICT (95)`, `BO_EXPORT_MAP (96)`, `SCHED_JAIL (97)`, `ENUM_USAGE (98)`, `VRAM_EVICT_JAIL (99)` |
| **`100..101`** | `'A'` | **New in v3** | **`QUERY_CAPS_V3 (100, 24 B)`**, **`VCN_SUBMIT (101, 120 B)`** |
| `64..72` | `'D'` | Display ABI 3.1 (frozen) | `COMMIT (64)`, `STATUS_V2 (65)`, `CONNECTOR (66)`, `HDR (67)`, `OUTPUTS (68)`, `CONNECTOR_AT (69)`, `STATUS_AT (70)`, `COMMIT_MULTI (71)`, `COMMIT_SYNC_GROUP (72)` |
| **`73..74`** | `'D'` | **New in Display ABI 3.2** | **`PLANES (73, 32 B)`**, **`COMMIT_PLANES (74, 48 B)`** |

---

## 7. Security & Hostile-Input Invariants

Every ioctl handler in `atrium-gpu-fe` and `display_dev.c` obeys the hostile-profile rules from `AGENTS.md`:

1. **Pre-allocation bounds:** Every user array count (`copy_ops <= 64`, `ref_bo_fds <= 16`, `in_deps <= 16`, `out_deps <= 16`, `enum_usage <= 256`, `plane_count <= 4`, `caps_size <= 64 KiB`, `vcn params_size <= 16 KiB`) is checked **before** allocating or calling `copyin()`.
2. **Fail-closed authority:** Every control ioctl checks `hw.check_broker_lease(cred)` on every call; `CLIENT_OPEN(COMPOSITOR)` verifies `PRISON_STATE_ALIVE` under `allprison_lock`; `QUEUE_CREATE(CRITICAL)` verifies both `account.is_compositor` and active `compositor_lease`.
3. **Zero `unwrap`/`expect`/unchecked casts on user bytes:** All struct fields, offsets, sizes, and sums use checked arithmetic (`checked_add`, `checked_mul`).
4. **No cross-jail leaks on BO reuse or fault:** Newly allocated pages are zeroed before first map; `SEC_CACHE_ISOLATED` flushes GL2 before page return; `SEC_LEFTOVER_CLEAN` wipes LDS/VGPR/SGPR on owner handoff; `SEC_DUMMY_PAGE_FAULT` isolates fault sinks.
5. **No telemetry side channels:** Non-broker/non-`ALLOW_PERF` clients receive only `>= 1 s` quantized coarse 2-bit `ThermalTier` and own-jail `busy_ns`.
6. **Permissive licensing only:** `atrium-gpu-fe` is `#![no_std]` with zero non-permissive crates (`licence-audit.py` 0 failing). Any imported RDNA4 CWSR `TBA` trap-handler binary or VCN firmware header must be MIT/BSD-licensed per `docs/LICENSING-POLICY.md`.

---

## 8. Phased Implementation & Migration Plan (Steps 2b.1–2b.5)

| Step | Scope | Deliverable & Exit Criteria | Hardware Needed |
|---|---|---|---|
| **2b.1 — Canonical Headers & `atrium-gpu-fe` Crate** | Create `include/atrium/gpu_abi_v3.h` and `include/atrium/display_abi_v3.h` (converting `atrium_gpu_amd_abi.h` into `#include "../../include/atrium/gpu_abi_v3.h"`); implement `#![no_std]` `atrium-gpu-fe/` (zero `crate::` paths, `cfg(atrium_kmod)`) with full `MockHwBackend` unit/fuzz suite + `atrium-gpu-rs` v3 wrappers. | **Gate V1 PASS** on host: C11 `_Static_assert` header check, `atrium-gpu-fe` host tests (`0` fail, hostile corpus + 3-state `BO_SEAL`/lock/ban/lease/telemetry/VCN validation), `licence-audit.py` `0` failing, `atrium-gpu-rs` host + FreeBSD cross-check clean. | None (host only) |
| **2b.2 — `gpu-brokerd` & Userspace v3 Adoption** | Teach `gpu-brokerd` to require `CAP_SECURITY_FLOOR` (`SEC_FLOOR_REQUIRED`) **conjuncted with** `PROVEN_GPUS` / `gpu-policy.toml`, poll `QUERY_TELEMETRY` (`'A', 88`) for live `ThermalTier`, and teach `atrium-gpu-native-executor` / `ludus-render` to consume `CAP_CLOCK` + `CLOCK_CALIBRATE` (`'A', 89`) + `CAP_HW_COMPUTE`. | **Gate V1 + Gate B1 PASS** on host; `gpu-brokerd` unit tests verify `SEC_FLOOR_REQUIRED` + policy conjunction and live `ThermalTier` on `status.sock`. | None (host only) |
| **2b.3 — RDNA2 (`atrium_gpu_amd_rdna2.ko`) Migration to `atrium-gpu-fe`** | Replace `atrium-gpu-amd/rdna2/fe/{ioctl,account,syncobj,vm,queue}.rs` boilerplate with `atrium-gpu-fe` + thin `Rdna2HwBackend`; wire 3-state `BO_SEAL` (with GPU PTE downgrade + GL2 flush), `QUERY_TELEMETRY` (SMU 13.0.5), `CLOCK_CALIBRATE`, and `CAP_SECURITY_FLOOR` / `CAP_HW_COMPUTE`; consume `Fe::sched_leases` in `rdna2-shared-gfx-queue` turns. | **Gate V2 PASS** on RDNA2 iGPU (`girivs-ubuntu`): Stage 1 Gates 1.2/1.3 parity + Stage 2a Gates B2–B5 + new `si_seal_rdna2`, `si_telemetry`, `si_clock_cal` silicon checks (`0` regressions). | `girivs-ubuntu` RDNA2 iGPU (after `rdna2-vgq` merge) |
| **2b.4 — RDNA4 (`atrium_gpu_amd.ko`) Migration + Security Floor + SDMA `COPY` + CWSR** | Replace `atrium-gpu-amd/rs/{ioctl,bo,vm,syncobj,quota,queue,defer}.rs` boilerplate with `atrium-gpu-fe` + `Rdna4HwBackend`; achieve full `SEC_FLOOR_REQUIRED` (`ACCOUNT_PER_JAIL`, `RESET_CHARGED`, `CACHE_ISOLATED`, `si_leftover` RDNA4 cleaner/confinement per D6, `DUMMY_PAGE_FAULT`); add `atrium-gpu-amd/sdma.c` (`COPY` queues), GPU PTE downgrade in `amd_bo_seal_revoke_writes`, `BO_EXPORT_MAP` coherence, `QUERY_TELEMETRY` (`smu_metrics.rs`), `CLOCK_CALIBRATE`, and MIT-licensed RDNA4 CWSR `TBA` + `LONG_RUNNING` compute preemption (`<= 2`/jail + FocusLease suspend). | **Gate V3 + V4 PASS** on dedicated non-display R9700: `si_quota`, `si_privreg`, `si_contain`, `si_leftover` (D6), `si_copy_rdna4`, `si_cwsr_preempt`, `si_seal`, `si_telemetry`, plus full native & Vulkan (`W1..W15`) parity. | Dedicated non-display R9700 |
| **2b.5 — VCN Typed Queues & Display ABI 3.2** | Add `atrium-gpu-amd/vcn.c` (and optional `rdna2_vcn.c`) implementing `VCN_SUBMIT` (`'A', 101`) for H.264/HEVC/AV1 decode + encode (`feedback_bo_fd`); add Display ABI 3.2 (`PLANES` `'D', 73`, `COMMIT_PLANES` `'D', 74`, `RGBA16F`/`NV12`/`P010`, tiled modifiers, sealed `SHARE_FD` direct scanout + `EXDEV` check) in `atrium-gpu-amd/display/display_dev.c` and `frescod`. | **Gate V5 PASS** on silicon with monitor: zero-copy VCN decode → `BO_SEAL` → Display 3.2 NV12/P010 overlay scanout, fullscreen native game sealed `share_fd` direct scanout, and atomic fault-resilient fallback on killed producer. | R9700 / RDNA2 + physical display |

---

## 9. Verification Gates (V1–V5)

Every gate sources `scripts/lib/gate.sh` (`gate_begin` / `gate_end`) and uses strict `sh -eu -c`:

| Gate | Script | Environment | What it proves (must fail on unfixed code) |
|---|---|---|---|
| **V1 · Host ABI, `atrium-gpu-fe` & License Gate** | `scripts/gpu-abi-v3-host-check.sh` | Host (no VM) | C11 `_Static_assert` checks on `gpu_abi_v3.h` & `display_abi_v3.h` (every struct size, zero implicit padding, zero ioctl collisions); static check verifying zero `crate::` paths inside `atrium-gpu-fe/src/`; `atrium-gpu-fe` host unit + adversarial fuzz suite on `MockHwBackend` (3-state `BO_SEAL` write revocation & concurrent-write rejection, `EDQUOT`, 3-reset ban, `SCHED_JAIL` TTL expiry, `VCN_SUBMIT` `params_ptr` & NV12/P010 bounds, `QUERY_TELEMETRY` 1 Hz app scrubbing, `LONG_RUNNING` cap & `PREEMPT_NONE` refusal); `licence-audit.py` 0 failing; FreeBSD `x86_64` + `aarch64` checks on `atrium-gpu-rs` & `gpu-brokerd`. |
| **V2 · RDNA2 Front-End Convergence Gate** | `scripts/gpu-abi-v3-rdna2-vm-check.sh` | RDNA2 iGPU (`girivs-ubuntu`) | `atrium_gpu_amd_rdna2.ko` running on `atrium-gpu-fe`: `CAP_SECURITY_FLOOR == SEC_FLOOR_REQUIRED`, `BO_SEAL` GPU write-fault + read-only cross-VM import + GL2 coherence (`si_seal`), `QUERY_TELEMETRY` (SMU 13.0.5) 1 Hz app scrubbing vs. broker full read, `CLOCK_CALIBRATE` monotonicity, `LONG_RUNNING` refused `EOPNOTSUPP`, plus full Stage 1 Gates 1.2/1.3 & Stage 2a Gates B2–B5 parity. |
| **V3 · RDNA4 Security Floor & SDMA `COPY` Gate** | `scripts/gpu-abi-v3-rdna4-sec-check.sh` | Dedicated R9700 | `atrium_gpu_amd.ko` running on `atrium-gpu-fe`: `si_quota`, `si_privreg`, `si_contain` (reset charging + 60 s ban), `si_leftover` (D6 zero cross-owner LDS/VGPR/SGPR leak), `si_cache`, `si_copy` (SDMA0/1 copy/fill + isolated SDMA fault recovery), `BO_EXPORT_MAP` coherence, `QUERY_TELEMETRY` (`smu_metrics.rs`), and `W1..W15` zero perf regression. |
| **V4 · RDNA4 `CWSR` & `LONG_RUNNING` Preemption Gate** | `scripts/gpu-abi-v3-cwsr-check.sh` | Dedicated R9700 | Infinite-loop compute shader on `LONG_RUNNING` queue preempts cleanly within `< 50 ms` when a `CRITICAL` compositor or `HIGH` game draw submits, stays suspended under U2 `SCHED_JAIL_SUSPEND_OCCLUDED`, resumes without data corruption after interactive burst, and is killed + charged if forced non-preemptible. |
| **V5 · VCN Zero-Copy & Display ABI 3.2 Gate** | `scripts/gpu-abi-v3-media-display-check.sh` | Silicon + monitor | Jailed decoder decodes H.264/HEVC/AV1 frame via `VCN_SUBMIT` → `BO_SEAL` → `share_fd` → `frescod` `COMMIT_PLANES` NV12/P010 overlay (`0` CPU copies); unsealed `SHARE_FD` rejected `FAULT_UNSEALED_SHARE`; cross-GPU `SHARE_FD` rejected `EXDEV`; fullscreen native Ludus sealed `share_fd` direct scanout (`0` blit); killing producer mid-frame drops commit atomically without black screen or DMA UAF; bogus `VCN_SUBMIT` offsets/fds rejected `EINVAL`/`EACCES`. |

---

## 10. Accepted Decisions (Q1–Q4, Approved 2026-12-29 by Shankar)

1. **Q1 — Header unification (`include/atrium/gpu_abi_v3.h` vs. `atrium_gpu_amd_abi.h`):**
   - **Accepted:** Make `include/atrium/gpu_abi_v3.h` the single canonical header (reconciling all live layouts per §4.1's Convergence Table) and replace `atrium-gpu-amd/atrium_gpu_amd_abi.h` with a thin `#include "../include/atrium/gpu_abi_v3.h"` compatibility shim.
2. **Q2 — `atrium-gpu-fe` integration with FreeBSD `kmod.rust.mk`:**
   - **Accepted:** Compile `atrium-gpu-fe` statically into each `.ko` (`#[path = "../../atrium-gpu-fe/src/lib.rs"]` with zero `crate::` paths and `--cfg atrium_kmod --check-cfg 'cfg(atrium_kmod)'` in both Makefiles, plus a standalone `Cargo.toml` for host `cargo test` against `MockHwBackend`), keeping `atrium_gpu_amd.ko` and `atrium_gpu_amd_rdna2.ko` independently hot-swappable under `atrium-liveupd` Protocol A.
3. **Q3 — `BO_SEAL` + `BO_EXPORT_MAP` & Display `SHARE_FD` interaction:**
   - **Accepted:** Enforce the 3-state `Mutable -> Sealing -> Sealed` transition (§4.3), refuse `BO_SEAL` with `EBUSY` while any writable `BO_EXPORT_MAP` `map_fd` is open (and refuse `BO_EXPORT_MAP` with `EACCES` on `Sealing`/`Sealed` BOs), and require `BOQ_SEALED` universally for Display 3.2 `ATRIUM_DISPLAY_PLANE_SHARE_FD` direct scanout.
4. **Q4 — Scope of Step 2b.1 + 2b.2 host implementation immediately after sign-off:**
   - **Accepted:** Execute **Steps 2b.1–2b.2** on the host immediately (`include/atrium/gpu_abi_v3.h`, `include/atrium/display_abi_v3.h`, `#![no_std]` `atrium-gpu-fe/` + `MockHwBackend`, `atrium-gpu-rs` v3 bindings, `gpu-brokerd` `SEC_FLOOR_REQUIRED` + `QUERY_TELEMETRY`, executor `CAP_CLOCK`/`CLOCK_CALIBRATE`, and Gate V1) while Steps 2b.3–2b.5 wait on `girivs-ubuntu` / dedicated R9700 silicon.

---

## 11. Adversarial Review Closure Log (Rev. 2, 2026-12-29)

All 16 findings from the adversarial review of Rev. 1 against live repo sources are closed in Rev. 2:

- **B1 (`_Static_assert` sizes):** Fixed `struct atrium_display_plane_commit` (`104 B`) and `struct atrium_gpu_vcn_submit` (`120 B` after adding `params_ptr` + `VIDEO_ENC` feedback fields), verified 0 implicit padding on every struct.
- **B2 (`'A', 88` & phantom `BO_IMPORT_SHARE_V3`):** Explicitly retired the unused 40 B `gpu_abi_v2.h` `atrium_gpu_telemetry` draft so `'A', 88` exclusively owns 48 B `atrium_gpu_telemetry_v3`, and removed the phantom `BO_IMPORT_SHARE_V3` / `'A', 102..103` reference.
- **B3 (`BO_SEAL` lock order, TOCTOU, unsealed `SHARE_FD`):** Replaced sleep-under-`mtx` with a 3-state `Mutable -> Sealing -> Sealed` protocol using sleepable `bo.seal_sx` ranked above `vm.bind_sx` (closing RDNA4's missing GPU PTE downgrade too), and mandated `BOQ_SEALED` universally for Display 3.2 `SHARE_FD` direct scanout (`ATRIUM_DISPLAY_FAULT_UNSEALED_SHARE`).
- **B4 (Missing C structs & TLV alignment):** Added exact C definitions + `_Static_assert`s for `struct atrium_gpu_caps_query_v3` (`24 B`) and `struct atrium_gpu_cap_hw_compute` (`32 B`), and mandated 8-byte-aligned TLV records for both `'A', 15` and `'A', 100`.
- **H1 (`kmod.rust.mk`):** Forbade `crate::` inside `atrium-gpu-fe/src/`, switched to `--cfg atrium_kmod --check-cfg 'cfg(atrium_kmod)'`, and added `include/atrium/gpu_abi_v3.h` to `modsys.rs` prerequisites.
- **H2 (`GpuHwBackend` completeness & lock-free usercopy):** Added `bo_offset`/`len` on `vm_map`, `bo_mmap_info`, `bo_export_map_object`, `bo_pin_scanout`, `uqueue_create`/`uqueue_map`, ISR/watchdog upcalls, and the zero-locks-held usercopy invariant.
- **H3 (`VCN_SUBMIT` hardening):** Replaced `params_bo_fd` with single-copyin `params_ptr` (`<= 16 KiB`), added `feedback_bo_fd`/`feedback_offset` + `atrium_gpu_vcn_enc_feedback` (`16 B`) for `VIDEO_ENC`, and spelled out full NV12/P010 bounds + `!BOQ_SEALED && !BOQ_IMPORTED` write-target checks.
- **H4 (Display 3.2 atomicity, sync group, `EXDEV`, faults):** Added flip-locked `COMMIT_SYNC_GROUP` `EINVAL` rule, all-or-nothing multi-plane `in_fence_fd` atomicity, same-GPU `EXDEV` enforcement, input validation rules, and fault codes `12..15`.
- **H5 (`CAP_SECURITY_FLOOR` + policy):** Defined app-executor eligibility as the conjunction of `SEC_FLOOR_REQUIRED` AND `gpu-brokerd`'s `PROVEN_GPUS` / `gpu-policy.toml` / `ATRIUM_BUILD_ID` policy.
- **M1–M5 & L1–L2:** Marked `sdma.c`/`vcn.c` as new in Steps 2b.4/2b.5; corrected RDNA2 `BO_QUERY` note; added canonical `BIND_READ_ONLY` + `BIND_READONLY` alias; added full v2→v3 Convergence Table (§4.1); quantized `out_busy_ns` at `>= 1 s` on app fds and documented constant-rate refclk for `CAP_CLOCK`/`CLOCK_CALIBRATE`; capped `LONG_RUNNING` at `<= 2`/jail + FocusLease suspend; unified `atrium_display_planes` header (`32 B` with `flags`).

---

## 12. Stage 2b Host As-Built Status (Steps 2b.1–2b.2, 2026-12-29)

- **Step 2b.1 (Canonical Headers & `#![no_std]` `atrium-gpu-fe`):**
  - `include/atrium/gpu_abi_v3.h` (41 unique `'A'` ioctls, zero implicit padding under `cc -std=c11 -Wall -Wextra -Wpadded -Werror` against Linux & FreeBSD sysroot) and `include/atrium/display_abi_v3.h` (Display ABI 3.2 `'D', 73..74`, zero overlap with `display_abi_v2.h`).
  - `atrium-gpu-amd/atrium_gpu_amd_abi.h` converted to `#include "../include/atrium/gpu_abi_v3.h"`, with `modsys.rs` prerequisites added after `.include <bsd.kmod.mk>` in both `atrium-gpu-amd/gpu/Makefile` and `atrium-gpu-amd/rdna2/Makefile`.
  - `atrium-gpu-fe/` implemented (`abi`, `backend`, `account`, `lease`, `bo`, `vm`, `syncobj`, `queue`, `caps`, `telemetry`, `ioctl`, `sync`), zero external runtime deps (`licence-audit.py` 0 failing), zero `crate::` paths, compiling cleanly under both `cargo test --locked` (9/9 `MockHwBackend` unit + adversarial fuzz suites) and `rustc --edition=2024 --cfg atrium_kmod -D warnings` via `#[path = "..."] pub mod fe;`.
  - Lock-order & concurrency invariants verified: `bo.seal_sx -> vm.bind_sx -> bo.state_mtx` (zero `BO_SEAL` vs. `VM_BIND` TOCTOU, shared `Arc<BoShared>` propagating `BOQ_SEALED`/`BOQ_LOST` live across `BO_IMPORT_SHARE`, zero heap allocations inside `FeMtx`, `cap_size % 8 == 0` keeping legacy 4-byte `'A', 15` readers in lockstep, `VCN_SUBMIT` BO pinning until retirement, `GPU_RESET` failing innocent pending queues with `ATRIUM_GPU_ERR_RESET`).
- **Step 2b.2 (`atrium-gpu-rs`, `gpu-brokerd`, `atrium-gpu-native-executor`):**
  - `atrium-gpu-rs/src/amd.rs`: ABI v3 + Display 3.2 structs/constants, bounds-checked `parse_caps_tlv` with >4 KiB retry (`<= 64 KiB`), `caps_v3()`, `query_telemetry()`, `clock_calibrate()`, `vcn_submit()` (5/5 tests, dual-arch FreeBSD cross-checks clean).
  - `gpu-brokerd`: enforces `(security_floor & SEC_FLOOR_REQUIRED) == SEC_FLOOR_REQUIRED` (failing closed if `abi_major >= 3` omits `CAP_SECURITY_FLOOR`) **conjuncted with** `PROVEN_GPUS` (with pre-v3 `REQUIRED_ISOLATION_FEATURES` fallback), polls `QUERY_TELEMETRY` (`'A', 88`) at `<= 1 Hz` in `ControlReactor` to broadcast live `ThermalTier` over `status.sock` and pause shader compilation at `Throttling`/`Critical` (17/17 tests, dual-arch FreeBSD checks clean).
  - `atrium-gpu-native-executor`: uses `caps_v3()` + `CAP_CLOCK` (`timestamp_hz`, `timestamp_valid_bits`) and prefers `CLOCK_CALIBRATE` (`'A', 89`, masked to `valid_bits` with `<= 5 ms` deviation bound) with automatic fallback to PM4 calibration on pre-v3 kernels.
- **Verification & Adversarial Diff Review:**
  - **Gate V1 (`scripts/gpu-abi-v3-host-check.sh`):** **9/9 PASS** (0 failed).
  - **Gate B1 (`scripts/gpu-brokerd-host-check.sh`):** **11/11 PASS** (0 failed).
  - Adversarial diff review closed all 13 findings (2 BLOCKER, 5 HIGH, 4 MEDIUM, 2 LOW) and returned **APPROVE (0 open)**.
- **Waiting on Silicon:** Steps **2b.3** (RDNA2 `atrium_gpu_amd_rdna2.ko` migration + `kpi::sync` binding, Gate V2 on `girivs-ubuntu` after Stage 2a Gates B2–B5 & `rdna2-vgq` merge) and **2b.4–2b.5** (RDNA4 security floor, SDMA `COPY`, CWSR `LONG_RUNNING`, VCN, Display 3.2, Gates V3–V5 on dedicated non-display R9700).
