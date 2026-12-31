# `gpu-brokerd` — Standalone GPU Control-Plane & Federation Broker (Stage 2a)

> **Status:** **ACCEPTED (2026-12-29, Shankar — Rev. 3; Q1–Q3 approved as recommended).** Adversarial review + re-review findings **B1–B5, H1–H6, M1–M4, L1–L2, R2-H1, R2-M1** all closed. Implementation in progress (Steps 2a.1–2a.4 + Gates B1–B5).
> **Decision lineage:** Implements Decision **D5** of [`docs/design/native-graphics-compute-stack.md`](../design/native-graphics-compute-stack.md) §2.1 & §7. Prerequisite **Stage 1.3** cleared on AMD RDNA2 silicon (`gfx1036`, `0ba4c75` / `d9cb4df`, `8/8 PASS`, native ratio `0.2785×`).
> **Normative companions:** [`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) (§4.1, §7, §10), [`gpu-security-model.md`](gpu-security-model.md), [`gpu-placement.md`](gpu-placement.md), [`game-mode.md`](game-mode.md) (§2, §6, §8), [`atrium-memory-pressure.md`](atrium-memory-pressure.md), [`atrium-power-posture.md`](atrium-power-posture.md), [`gpu-power-management.md`](gpu-power-management.md), [`gpu-arbitration.md`](gpu-arbitration.md), [`fresco-recovery.md`](fresco-recovery.md).

---

## 1. Purpose, Threat Model & Non-Goals

### 1.1 Why a single standalone broker

Today GPU control authority is split across two daemons:

- [`frescod`](../../frescod/etc/services.d/40-atrium-frescod.toml) (`40-atrium-frescod.toml`, uid `65010` `_frescod`, devfs ruleset `23`) opens `/dev/atrium-gpu0`, **`/dev/atrium-gpu0sched`**, and `/dev/atrium-display0` directly (`etc/atrium.devfs.rules:54-62`), rendering desktop surfaces, handling F6 contexts (`frescod/src/gpu_app.rs`), and driving Phase 3 Game Mode GPU arbitration (`SCHED_V2`, `RESP_LEASE`, `VRAM_EVICT` in `frescod/src/game_mode.rs`).
- [`aqueduct-gpu-host --transport broker`](../../aqueduct-gpu-host/etc/services.d/45-atrium-aqueduct-gpu.toml) (`45-atrium-aqueduct-gpu.toml`, uid `65014` `_aqueduct-gpu`, devfs ruleset `38`) holds `/dev/atrium-gpu0ctl`, mints per-app `device_fd`s for jailed executors (`org.atrium.aqueduct.gpu-native`, `org.atrium.aqueduct.gpu-direct`) and one-shot shader compilers (`org.atrium.shader-compile`), and lives inside the same binary that also carries the CPU/Vulkan executor code.

With Stage 1.3 proven on silicon and Atrium moving to the clean-room native stack as its primary 3D/compute path, splitting control authority between a display compositor (`frescod`) and a legacy Vulkan-era host binary (`aqueduct-gpu-host`) creates three concrete problems:

1. **Blast radius:** `frescod` parses window protocols, input routing, surface lifecycles, and display commits; giving it `/dev/atrium-gpu0sched` and cross-app GPU control (`SCHED_V2`, `RESP_LEASE`, `VRAM_EVICT`) violates single-responsibility isolation.
2. **Split brain:** GPU placement ([`gpu-placement.md`](gpu-placement.md)), `moderamend` Focus Leases ([`game-mode.md`](game-mode.md)), `memfed`/`memoryd` memory federation ([`atrium-memory-pressure.md`](atrium-memory-pressure.md)), and `opifexd` background AOT shader builds cannot coordinate cleanly when two unrelated daemons hold different halves of GPU authority.
3. **Hostile attack surface in the control binary:** `aqueduct-gpu-host` links Vulkan/CPU executor dependencies that have no business living in the address space holding `/dev/atrium-gpu*ctl`.

**`gpu-brokerd`** replaces both halves of GPU control authority (and retires `/dev/atrium-gpuNsched`) with **one minimal, non-root, jailed Rust daemon** (`atrium-gpu-broker`, binary `/usr/local/bin/atrium-gpu-brokerd`).

### 1.2 Hard Non-Goals (What `gpu-brokerd` NEVER Does)

- **Zero rendering, zero shaders, zero GPU submission:** `gpu-brokerd` never creates a GPU VM, never allocates or maps a client BO, never compiles SPIR-V/GIR/ISA, never links `atrium-rdna4-compiler`, `atrium-rdna4-cmd`, or `ludus-render`, and never opens `/dev/atrium-display*`.
- **Zero app payload parsing:** On app doors, `gpu-brokerd` peeks at most **4 bytes** (`MSG_PEEK | MSG_DONTWAIT`, never consuming them) to route between `AGNP` (native executor), `ASCC` (one-shot shader compiler), and Aqueduct (Road 2 compat / CPU fallback). Every protocol byte is parsed inside the per-app worker jail.
- **Zero display modesetting or scanout:** `/dev/atrium-display*` (and `/dev/atrium-bootfb0` emergency fallback) stays exclusively with `frescod` (devfs ruleset `23`, kernel display lease).
- **Zero `PRIV_DRIVER` / root privileges:** `gpu-brokerd` runs strictly non-root inside its own jail with `children_max = 0`, no network, no access to user files or `arcad` secrets, and no direct `rctl(4)`/`pf(4)` access.
- **Zero coupled cross-layer control loops:** Per [`energy-policy.md`](energy-policy.md) and [`game-mode.md`](game-mode.md) §6.4, `gpu-brokerd` forwards slow, one-directional policy leases (`FocusLease`, memory pressure watermarks, power posture) to the kernel driver's `cdevpriv` leases; it never runs a userspace SMU clock/frame-time feedback loop.

### 1.3 Threat Model (Hostile-Client Profile)

Every peer connecting to `gpu-brokerd` — app jails, worker jails, even a compromised `frescod` or compromised `moderamend` — is treated under one hostile wire profile:

| Compromised component | Must NOT be able to achieve | Enforced by |
|---|---|---|
| **App jail** | Open `/dev/atrium-gpu*`, read/write another app's or persona's shader cache, forge `jail_id`/`uid`, exhaust GPU queues/VRAM, spawn unbounded compile workers, impersonate `frescod` or `moderamend`. | Per-jail `portcullis-doors`, `LOCAL_PEERCRED` match against door metadata, per-uid worker & compile caps, kernel `CLIENT_OPEN` quota + reset-ban accounting, separate non-`/atrium/sockets/` control sockets. |
| **Native executor jail (`_aqueduct-gpu-app`, uid `65015`)** | Mint clients, change quotas/priorities, touch `/dev/atrium-gpu*ctl`, run unattested wire shaders, traverse out of its leaf cache dir into sibling apps/personas. | Zero `/dev` GPU nodes; receives only a minted `device_fd` (control ioctls fail with `EPERM` on client fds); per-persona cache parent `<persona apps dir>/.gpu-cache` is `0700` (`root:root`) while only the app's own `02770` (`65014:65014`) leaf dirfd inside the persona's open encrypted Tessera key group is passed post-attach via `jaild` `extra_dir_passes` (or omitted for memory-only fallback); per-(owner, persona, app) derived per-boot HMAC-SHA256 subkey verifies every wire `ShaderRef::Compiled`/`CompiledGen` before execution or caching. |
| **One-shot shader compiler (`org.atrium.shader-compile`)** | Touch any GPU fd, write/read shader cache, exfiltrate source over network, persist across compiles. | Spawned with `0` GPU fds, `0` cache dirfds, no network, tight `rctl` CPU/RAM/wall-clock caps; holds only the client socket and read-only sealed per-(owner, persona, app) derived HMAC `memfd`. |
| **Compromised `frescod`** | Issue `CLIENT_OPEN`, `SET_QUOTA`, `SCHED_JAIL`, `RESP_LEASE`, or `VRAM_EVICT` against any app; open `/dev/atrium-gpu*ctl`, `/dev/atrium-gpu*sched`, or raw `/dev/atrium-gpu*`. | `atrium_display=23` unhides **only** `/dev/atrium-display*` (and `/dev/atrium-bootfb0` fallback); **both** `atrium-gpu0` and `atrium-gpu0sched` are removed and `/dev/atrium-gpuNsched` is retired; `frescod` receives only its own minted compositor `device_fd` from `gpu-brokerd`. |
| **Compromised `gpu-brokerd`** | Grant `CRITICAL` compositor GPU priority to an arbitrary app; hijack `/dev/atrium-display*`; read user data or `arcad` secrets; disable hardware thermal/PPT limits; crash the kernel. | Kernel `compositor_lease` (§4) refuses `CRITICAL` queue creation/submit outside `atrium-frescod:65010`; `display.N.lease` blocks display open; jail rootfs contains zero user/Arca paths; kernel enforces all thermal/PPT/ioctl bounds (§10.5 of ABI v2). |
| **Compromised `moderamend`** | Suppress critical system alerts, starve `frescod` (`CRITICAL`) or Tier S1 daemons, lock GPU clocks permanently, exceed hardware thermal limits. | `gpu-brokerd` clamps every lease field to hard invariants, never lowers `frescod` below `CRITICAL`, binds all overrides to socket `EOF` + `5–10 s` kernel `cdevpriv` TTL, and kernel auto-reverts on close/expiry. |

---

## 2. Jail, Privilege, Devfs & Socket Architecture

### 2.1 Service Identity & Migration-Safe UID

| Property | Value | Notes |
|---|---|---|
| Service manifest | `/etc/atrium/services.d/34-atrium-gpu-brokerd.toml` | Replaces `45-atrium-aqueduct-gpu.toml` (`39-` is already `opifex-sheetd`; `34-` launches before `35-lyrad` and `40-frescod` within `class = "login"`). Startup racing is eliminated by supervisor pre-bound `[[sockets]]` + bounded `frescod` retry/BootFb fallback — **deliberately NO hard `after = ["atrium-gpu-broker"]`** on `frescod` so a broker boot failure never puts `frescod` into `State::Held` (§3). |
| Boot class | `class = "login"` | Same boot class as `frescod` (`fast-boot.md` §6.3) so login graphics can mint a compositor fd immediately. |
| Jail name | `atrium-gpu-broker` | Pinned in `etc/jaild.policy.toml` and `portcullis/portcullis-doors/src/lib.rs` `SERVICES` (migrated atomically with `passwd` and `scripts/aqueduct-gpu-bundle.sh`). |
| Binary | `/usr/local/bin/atrium-gpu-brokerd` | Pure-Rust, zero Vulkan/compiler/renderer dependencies. |
| UID / GID | `65014` (`_gpu-broker`, migrated atomically from `_aqueduct-gpu` on uid `65014`) | Preserves existing uid/gid `65014` in `etc/jaild.policy.toml`, `_aqueduct-gpu-app` (`65015`) primary gid `65014` membership, and `02770` (`65014:65014`) persona shader-cache leaf ownership. |
| `children_max` | `0` | Never spawns nested jails directly; all worker jails are launched via `portcullisd` `ExecInstance`. |
| `capabilities` | `instance_snapshot = true`, `persona_state_dir = ".gpu-cache"`, `persona_state_group_rw = true` | Grants read-only `InstanceSnapshot`/`ServiceSnapshot` lookup (§2.2, §4.2) and per-persona encrypted key-group leaf directory handoff via `Request::PersonaServiceDir` (§2.4). |
| Devfs ruleset | `38` (`atrium_gpu_broker`) | Unhides **only** `atrium-gpu[0-9]*ctl` (`mode 0600 user 65014`) + baseline (`null`, `zero`, `random`, `urandom`, `fd/*`). **Never** unhides `/dev/atrium-gpu[0-9]*` client nodes, `/dev/atrium-gpu[0-9]*sched`, or `/dev/atrium-display*`. |
| Kernel lease (pin `38`) | `dev.atrium_gpu_amd.{0..3}.broker_lease`, `dev.atrium_gpu_amd_rdna2.{0..3}.broker_lease` | Written by `jaild` as `"atrium-gpu-broker:65014"` before starting the jail (`jaild` skips OIDs for unloaded drivers cleanly). Note: `compositor_lease` is pinned on ruleset **`23`** (`atrium-frescod:65010`), NOT ruleset `38` (§2.3, §4.2). |
| `rctl` ceiling | `memoryuse = 64M`, `pcpu = 50` (and `GPU_MAX_DOORS = 256` inside the broker) | Minimal control-plane footprint; bounded door cap (`256`, below default FD limits and `portcullis-doors::MAX_DOORS = 1024`) prevents FD-exhaustion DoS. |
| Host `rw_paths` (`etc/jaild.policy.toml`) | `/var/run/atrium/gpu-broker-compositor`, `/var/run/atrium/gpu-broker-ctl`, `/var/run/atrium/gpu-broker-status` | Plus `ro_nullfs` mounts of `/var/lib/atrium/storage/jails/atrium-gpu-broker/shader-cache` (read-only system AOT archives only), `/var/db/atrium` (validated per-user Curia GPU policy files only, §6.3), and `/atrium/sockets/portcullis.sock`. Compiled app shaders are **never** written under `/var/lib`. |

### 2.2 Separated Control & Client Sockets

Following Atrium's least-privilege socket segregation rule (identical to `moderamend` in [`game-mode.md`](game-mode.md) §2.1), privileged endpoints **never** live inside `/atrium/sockets/` and are pre-bound by the `portcullisd` supervisor (`[[sockets]]`) so peers never race broker startup:

| Socket path | Mounted in | Owner / Mode | Peer authentication | Purpose |
|---|---|---|---|---|
| Per-app `portcullis-doors` (`/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock` inside each app jail's ro nullfs door mount) | Individual app jail (door created by `portcullisd` under `/var/run/atrium-doors/aqueduct-gpu/<jail>/`) | Per-app door created by `portcullisd` | `LOCAL_PEERCRED` `euid == door.uid`; authoritative `(jid, jail_gen, uid, owner_uid, gpu_preference)` delivered solely by `portcullisd` `Request::Doors` stream | App GPU sessions (`AGNP` native executor, `ASCC` one-shot shader compile, Aqueduct Road 2 compat). Preserves existing `/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock` client path with zero cross-mount symlink issues. |
| `/var/run/atrium/gpu-broker-compositor/compositor.sock` | **`atrium-frescod` ONLY** | `65014:65014`, `0666` inside `_gpu-broker`-owned dir mounted solely in `atrium-frescod` | `LOCAL_PEERCRED` `euid == 65010` (`_frescod`) + `portcullisd` `ServiceSnapshot` verifies live `(jail_name == "atrium-frescod", jid, jail_gen)` + kernel `compositor_lease` (§4) | Mints `frescod`'s compositor `device_fd` (`ATRIUM_GPU_CLIENT_COMPOSITOR`), reports display-reset/GPU-lost notices, exchanges scanout/placement topology. |
| `/var/run/atrium/gpu-broker-ctl/moderamen.sock` | **`atrium-moderamend` ONLY** | `65014:65014`, `0666` inside dir mounted solely in `atrium-moderamend` | `LOCAL_PEERCRED` `euid == 65059` (`_moderamen`) + `ServiceSnapshot` verifies `jail_name == "atrium-moderamend"` | One-way `FocusLease` directives (Tier U0/U1/U2 GPU priority/weights, CWSR suspend of occluded U2, GPU responsiveness lease, compile concurrency cap). |
| `/var/run/atrium/gpu-broker-ctl/memfed.sock` | **`atrium-memfed` and `atrium-memoryd` ONLY** | `65014:65014`, `0666` inside dir mounted solely in `atrium-memfed` & `atrium-memoryd` | `LOCAL_PEERCRED` `euid ∈ {50091 (_memfed), 50090 (_memoryd)}` + `ServiceSnapshot` verifies `jail_name ∈ {"atrium-memfed", "atrium-memoryd"}` | Reports per-jail GPU `system_bytes` (APU/GTT) & `vram_bytes` usage; accepts bounded `SET_QUOTA(system_bytes)` / `TRIM` / `VRAM_EVICT` pressure directives (§6.2). |
| `/var/run/atrium/gpu-broker-status/status.sock` | Read-only status consumers (`opifexd`, `curiad`, `forum-bar`, `artifex`) | `65014:65014`, `0666` | Read-only; returns non-sensitive aggregate state (no per-app internals across users) | Reports active GPU placement summary, thermal/budget state, and `compile_paused` signal for `opifexd` (§6.4). |

### 2.3 Kernel Control-Node Lease (`broker_lease`) & Required ABI Additions

[`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §4.1 allows the non-root broker uid opening `/dev/atrium-gpu0ctl` to invoke `CLIENT_OPEN`, while `SET_QUOTA`, `QUERY_USAGE`, `SCHED`, and `POWERGATE` currently check `PRIV_DRIVER` (and on RDNA2 `atrium-gpu-amd/rdna2/fe/ioctl.rs:197-205`, those control ioctls currently return `EOPNOTSUPP`). Meanwhile, `/dev/atrium-gpu0sched` (`atrium-gpu-amd/module.c:458-468`) exposes `SCHED_V2`/`RESP_LEASE`/`VRAM_EVICT` to `frescod` without `PRIV_DRIVER`.

Step 2a.1 unifies control authority cleanly in **both** `atrium-gpu-amd` (RDNA4) **and** `atrium-gpu-amd/rdna2` (RDNA2 `gfx1036`):

1. **Kernel-enforced `broker_lease` (per-call credential check — no `PRIV_DRIVER`):**
   - Before launching `atrium-gpu-broker`, `jaild` (host root, jid 0) writes the host-only (`!CTLFLAG_PRISON`) sysctl via pin `id = 38`:
     ```text
     dev.atrium_gpu_amd.<N>.broker_lease       = "atrium-gpu-broker:65014"
     dev.atrium_gpu_amd_rdna2.<N>.broker_lease = "atrium-gpu-broker:65014"
     ```
     (for units `N ∈ 0..=3`; `jaild` ignores `ENOENT` for absent units/drivers).
   - Because FreeBSD `cdevsw` devices do not have a fileops `!DFLAG_PASSABLE` flag (an opened devfs fd can be passed via `SCM_RIGHTS`), enforcement is **strictly per-ioctl** (matching `display_dev.c:1820-1841`): on `open("/dev/atrium-gpu<N>ctl", O_RDWR)` **and on every control ioctl**, the kernel checks:
     - `td->td_ucred->cr_prison->pr_name == lease.jail_name`, AND
     - `td->td_ucred->cr_uid == lease.uid && td->td_ucred->cr_ruid == lease.uid`.
   - Passing a `control_fd` over `SCM_RIGHTS` to any other jail or uid grants **zero** control authority (`EPERM` on every ioctl). Host root (`jid == 0`) is permitted **only** when `broker_lease` is unset (bring-up and standalone kernel tests).
   - **Never exposed to `gpu-brokerd`:** Raw register writes, overdrive/voltage/fan/PPT overrides, firmware loading, and unthrottled forced bus resets remain kernel-only.
2. **Three targeted control-fd ABI additions (implemented in both RDNA4 and RDNA2):**
   - **`ATRIUM_GPU_IOC_SCHED_JAIL` (`_IOW('A', 97, struct atrium_gpu_sched_jail)`):**
     - Existing `ATRIUM_GPU_IOC_SCHED_V2` (`'A', 91`) requires `int32_t target_fd` (a live client fd in the caller's FD table), which `gpu-brokerd` does **not** hold because it closes minted `device_fd`s immediately after `SCM_RIGHTS` (§5.1).
     - `SCHED_JAIL` addresses a client account by **`int32_t jail_id`** directly:
       ```c
       struct atrium_gpu_sched_jail {
           uint32_t struct_size;
           uint32_t flags;       /* 0 = apply/renew; 0x1 = release; 0x2 = suspend_occluded (CWSR) */
           int32_t  jail_id;     /* target client jail; kernel refuses compositor_lease jail */
           uint32_t priority;    /* ATRIUM_GPU_PRIORITY_LOW..HIGH (never CRITICAL) */
           uint32_t weight;      /* 1..=10000 (turn-slice weight on RDNA2; MES weight on RDNA4) */
           uint32_t ttl_ms;      /* 5000..=10000; 0 when releasing */
       };
       ```
     - Bound to `control_fd`'s **`cdevpriv`** AND `ttl_ms` (`5000..=10000 ms`): closing `control_fd` or missing a heartbeat refresh automatically reverts the jail's priority/weight and resumes any suspended queues. The kernel unconditionally refuses `SCHED_JAIL` targeting the `compositor_lease` jail (`EPERM`).
   - **`ATRIUM_GPU_IOC_ENUM_USAGE` (`_IOWR('A', 98, struct atrium_gpu_enum_usage)`):**
     - Existing `ATRIUM_GPU_IOC_QUERY_USAGE` (`'A', 67`) is a fixed 88-byte struct for one `jail_id` with no enumeration mode and no reset-ban timer.
     - `ENUM_USAGE` fills a caller-provided bounded array (max `256` entries) of live per-jail accounting records:
       ```c
       struct atrium_gpu_usage_entry {
           int32_t  jail_id;
           uint32_t owner_uid;
           uint64_t vram_bytes;
           uint64_t system_bytes;
           uint64_t pinned_bytes;        /* scanout / kernel-pinned, never evictable */
           uint64_t reclaimable_bytes;   /* evictable / non-pinned VRAM+GTT */
           uint32_t active_queues;
           uint32_t _pad;
           uint64_t ban_until_monotonic_ns; /* 0 if not banned; CLOCK_MONOTONIC ns */
       };
       struct atrium_gpu_enum_usage {
           uint32_t struct_size;
           uint32_t flags;       /* must be 0 */
           uint64_t entries_ptr; /* user pointer to atrium_gpu_usage_entry[capacity] */
           uint32_t capacity;    /* max 256 */
           uint32_t out_count;   /* entries written */
       };
       ```
   - **`ATRIUM_GPU_IOC_VRAM_EVICT_JAIL` (`_IOWR('A', 99, struct atrium_gpu_vram_evict_jail)`):**
     - Because FreeBSD `<sys/ioccom.h>` encodes `sizeof(struct)` inside the 32-bit `_IOWR` command code, growing `struct atrium_gpu_vram_evict` (`'A', 95`) in-place from 32 B to 40 B would mutate the command number and break legacy callers with `ENOTTY`.
     - `'A', 99` defines a 40-byte zero-padding struct (`struct_size`, `max_priority`, `target_bytes`, `out_freed_bytes`, `out_evicted_bos`, `out_suspended_queues`, `int32_t target_jail`, `uint32_t _pad2`): `target_jail == -1` evicts all eligible `<= max_priority` contexts; `target_jail >= 0` restricts eviction to that specific jail (never touching `compositor_lease` or pinned scanout BOs). Legacy `'A', 95` remains untouched.
   - **RDNA2 (`atrium-gpu-amd/rdna2/fe/ioctl.rs`) parity for Step 2a.1:** Implement `SET_QUOTA`, `QUERY_USAGE`, `ENUM_USAGE`, `SCHED_JAIL` (turn-slice weight), `RESP_LEASE` (SMU responsiveness lease), and `ATRIUM_GPU_CLIENT_COMPOSITOR` flag on RDNA2 so Gates B2–B5 run on `gfx1036` without `EOPNOTSUPP`.
   - **Retire `/dev/atrium-gpuNsched`:** Once Step 2a.3 completes, remove `/dev/atrium-gpuNsched` creation from `atrium-gpu-amd/module.c` and remove both `atrium-gpu0` and `atrium-gpu0sched` from `atrium_display=23`.

### 2.4 Per-Boot HMAC Key & Executor-Only Persona Key-Group Shader Cache

`gpu-brokerd` enforces strict separation between system-shipped read-only AOT archives and per-persona compiled app shaders (Decision 2026-12-31, Code Review 1 Finding #5):

- **Per-(owner, persona, app) derived HMAC-SHA256 subkeys:** At startup, `gpu-brokerd` generates one 32-byte CSPRNG boot root key in memory (never persisted to disk, never deposited in `portcullisd`, never passed to any app jail or `frescod`). For every worker spawn it derives an isolated subkey via the shared `atrium_gpu_native_proto::hmac_sha256` helper:
  `subkey = HMAC-SHA256(boot_key, "atrium-shader-attest-v2\0" || owner_uid_le || "\0" || canonical_app_scope)`
  where `canonical_app_scope` is `<persona>\0<app_id>` from `portcullisd`'s authoritative `InstanceSnapshot`. Each worker receives its own sealed read-only `memfd` (`F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`, 40 bytes for `org.atrium.shader-compile`, 48 bytes with `TargetBudget` for `org.atrium.aqueduct.gpu-native`). A compromised compiler jail for one app/persona can never forge signed ISA for another app or persona.
- **System AOT archives vs. persona encrypted key-group cache:**
  - **System-shipped AOT archives** live under `/var/lib/atrium/storage/jails/atrium-gpu-broker/shader-cache`, mounted **read-only (`ro_nullfs`)** inside `atrium-gpu-broker`. `gpu-brokerd` never writes app shaders under `/var/lib`.
  - **Compiled shaders for a person's apps** live strictly inside that persona's encrypted Tessera key group at `<persona apps dir>/.gpu-cache/<leaf>`, where `<persona apps dir>` is `~/.atrium/apps` (for `personal`) or `~/.atrium/persona-apps/<persona>` (for named personas), and `<leaf>` is `SHA-256(owner_uid_le || 0x00 || canonical_app_scope || 0x00 || gpu_target)`.
  - On executor spawn, `gpu-brokerd` asks `portcullisd` for `Request::PersonaServiceDir { of: owner_uid, persona, leaf }`. `portcullisd` verifies the broker's enabled manifest declares `persona_state_dir = ".gpu-cache"` and `persona_state_group_rw = true`, walks `<persona apps dir>` with `O_NOFOLLOW | O_DIRECTORY`, verifies `TESSERA_IOC_GROUP_INFO` reports an open, unlocked encrypted key group **both before and after** creating `.gpu-cache` (`0700`, `root:root`) and `<leaf>` (`02770`, `65014:65014`), and returns the open leaf `dirfd` over `SCM_RIGHTS`.
  - `gpu-brokerd` hands that single leaf `dirfd` to the executor via `portcullisd` post-attach `extra_dir_passes` (satisfying FreeBSD `chroot_refuse_vdir_fds`). Whenever `portcullisd` cannot provide an open encrypted persona directory (locked persona, unencrypted test volume, unknown persona identity), `gpu-brokerd` omits `cache_fd` and the executor keeps compiled shaders **in memory only** — failing closed with zero writes outside the persona's key group. Crypto-erasing the persona destroys its compiled shaders automatically.
- **Cross-boot disk cache trust boundary & build-derived compiler invalidation:**
  - Freshly compiled wire payloads (`ShaderRef::Compiled` / `ShaderRef::CompiledGen`) are always verified against the current boot's per-app HMAC-SHA256 subkey before execution or caching.
  - Before writing an `AGNC` record to the leaf `dirfd`, the executor strips `attestation_mac` to `[0; 32]` (`without_attestation()`) so warm launches across boots and broker restarts can load previously compiled ISA via `Request::LookupShader` + `ShaderRef::CachedSource` with `compiles = 0` and without persisting any HMAC secret.
  - **Trust boundary for cross-boot `CachedSource` loads:** Cross-boot integrity of cached GPU code rests on (1) the persona's encrypted Tessera key group (authenticated storage bound to the persona's key), (2) the `0700` (`root:root`) `.gpu-cache` parent and `02770` (`65014:65014`) leaf directory permissions, and (3) strict membership of gid `65014` (`_gpu-broker`). The **only** principals holding gid `65014` are `_gpu-broker` (uid `65014`, primary gid `65014`) and `_aqueduct-gpu-app` (uid `65015`, primary gid `65014`, which receives only one app/persona leaf `dirfd` and gets `EACCES` on any parent traversal or sibling lookup). No app jail, no `org.atrium.shader-compile` worker, and no sibling persona holds gid `65014` or any mount of `.gpu-cache`. Every loaded record still passes full structural, manifest, SHA-256 `code_sha256`, vertex-layout, MRT-remap, and cross-stage varying validation.
  - **Automatic compiler-build invalidation:** Cache keys mix both `SHADER_CACHE_COMPILER_VERSION: u32` and the full 256-bit `SHADER_CACHE_COMPILER_BUILD_HASH: [u8; 32]`, both derived automatically at build time (`atrium-gpu-native-proto/build.rs`) from the full shader compiler source tree (`atrium-shader-compile`, `atrium-rdna4-compiler`, `atrium-rdna4-isa`, `atrium-gir`, `atrium-spv-frontend`, `atrium-spv-ir`, and `atrium-gpu-native-proto/src/shader.rs`). The executor always keys `LookupShader` and `ShaderRef::CachedSource` strictly by its own build hash (ignoring the client's wire `compiler_version` hint) so apps built against another tree/SDK still get warm disk hits while any compiler bugfix in the OS build automatically invalidates stale on-disk ISA across every installed system without relying on a manual version bump.

---

## 3. Boot & Service Start Order

### 3.1 Non-Blocking Boot DAG (Pre-Bound Sockets + Safe-Mode Login)

In `portcullisd` (`portcullis/portcullisd/src/boot_graph.rs:150-209`), putting a hard `after = ["atrium-gpu-broker"]` on `40-atrium-frescod.toml` would permanently transition `frescod` to `State::Held` if `gpu-brokerd` failed at boot — breaking `/dev/atrium-bootfb0` safe-mode login! Therefore `40-atrium-frescod.toml` MUST **not** declare a hard `after` on `atrium-gpu-broker`; instead boot coordination relies on three existing `portcullisd` guarantees: (1) manifest launch order within `class = "login"` starts `34-atrium-gpu-brokerd` ahead of `40-atrium-frescod`, (2) supervisor pre-bound `[[sockets]]` (`compositor.sock`) eliminates `ENOENT`/`ECONNREFUSED` races during parallel start, and (3) `frescod`'s bounded `1,500 ms` retry falls back to `/dev/atrium-bootfb0` if `gpu-brokerd` fails to accept/mint:

```text
  [1] Host kernel boot: GPU kmod(s) attach (/dev/atrium-gpu<N>ctl, /dev/atrium-display<N>)
             │
  [2] atrium-jaild starts (jid 0, root):
        • loads etc/atrium.devfs.rules (rulesets 23, 38, ...)
        • enforces etc/jaild.policy.toml pins
             │
  [3] atrium-volumes + portcullisd start (jid 0):
        • creates /var/run/atrium/gpu-broker-{compositor,ctl,status} dirs
        • pre-binds [[sockets]] for 34-atrium-gpu-brokerd.toml (compositor.sock,
          moderamen.sock, memfed.sock, status.sock) so early connect() queues cleanly
        • exposes /atrium/sockets/portcullis.sock (ExecInstance, InstanceSnapshot/ServiceSnapshot, Doors)
             │
  [4] 34-atrium-gpu-brokerd.toml (class = "login", launched before 40-):
        • jaild pin id=38 writes dev.atrium_gpu_amd*.{0..3}.broker_lease = "atrium-gpu-broker:65014"
        • gpu-brokerd opens /dev/atrium-gpu<N>ctl, probes QUERY_CAPS + PROVEN_GPUS floor,
          mints per-boot HMAC memfd, subscribes to portcullis-doors (Request::Doors),
          begins accepting on supervisor-passed sockets
             │
  [5] 40-atrium-frescod.toml (class = "login", NO hard `after` on gpu-brokerd):
        • jaild pin id=23 writes:
            - dev.atrium_gpu_amd_display.{0..3}.lease = "atrium-frescod:65010"
            - dev.atrium_gpu_amd*.{0..3}.compositor_lease = "atrium-frescod:65010"
        • frescod opens /dev/atrium-display<N> directly (ruleset 23)
        • frescod connects to pre-bound /var/run/atrium/gpu-broker-compositor/compositor.sock
          and requests its minted compositor device_fd (bounded 1.5 s retry; BootFb fallback §3.2)
        • ostiarius probes frescod socket -> launches vestibulum (login screen)
             │
  [6] 50-atrium-memoryd / 51-atrium-memfed / 60-atrium-moderamend / opifexd:
        • connect to pre-bound memfed.sock / moderamen.sock / status.sock (bounded reconnect)
             │
  [7] User session & App jails (portcullisd):
        • portcullisd creates host-side door listener before app exec() and streams
          Response::Door { jid, jail_gen, uid, owner_uid, jail, gpu_preference } to gpu-brokerd
```

### 3.2 Readiness, Cold-Boot Fallback & F6 Disposition

1. **No circular dependencies:**
   - `gpu-brokerd` depends ONLY on `jaild`, `portcullisd`, and `/dev/atrium-gpu<N>ctl`. It **never** blocks startup waiting for `frescod`, `forum-wm`, `moderamend`, `memfed`, or `opifexd`.
   - Optional display-output placement queries to `forum-wm` ([`gpu-placement.md`](gpu-placement.md) §3.1) are non-blocking and default to the primary proven GPU if `forum-wm` is not yet reachable.
2. **`frescod` cold-boot resilience — two distinct cases (fixing `Display` vs. `BootFb` scanout):**
   - Even with `FRESCOD_RENDERER=compute` (Tier-2 CPU rendering), Display ABI v2 commits **GPU VRAM BO fds** (`System staging BO -> CP DMA -> VRAM BO -> /dev/atrium-display0`, `frescod/src/heads.rs:15-59`). Therefore `frescod` cannot drive `/dev/atrium-display0` without a `device_fd`. We split the two failure modes cleanly:
     - **Case (a) — Unattested GPU (broker is up, GPU fails `PROVEN_GPUS` isolation):** `gpu-brokerd` refuses untrusted **app** doors (routing apps to the CPU executor), **but still mints a compositor-only `device_fd`** for `frescod` on the display-driving GPU so `frescod` can allocate scanout BOs and render the desktop via Tier-2 CPU → VRAM blit → `/dev/atrium-display0`.
     - **Case (b) — Broker unavailable / crashed at boot / rung-3 GPU detach (Gate B2c):** `frescod` retries `compositor.sock` with bounded exponential backoff up to **`1,500 ms`** (`50, 100, 200, 400, 750 ms`). If minting still fails, `frescod` falls back to **`BootFb` (`/dev/atrium-bootfb0`)** — requiring two small changes in Step 2a.3: (1) unhide `atrium-bootfb0` (`mode 0666`) in `atrium_display=23`, and (2) update `frescod/src/bootfb_scanout/policy.rs:32-35` so `ScanoutMode::BootFb` is selected not only when `/dev/atrium-display0` is absent, but also when `compositor.sock` GPU minting fails and `/dev/atrium-bootfb0` is available. *(Hardware caveat: on bare metal after DCN takes over from EFI GOP, `/dev/atrium-bootfb0` may no longer be scanned out; true display-only dumb-buffer scanout without a GPU fd is tracked for Display ABI 3.x in `docs/spec/atrium-gpu-abi-v3.md`.)*
3. **Disposition of `frescod/src/gpu_app.rs` (`FRESCOD_GPU_SOCK`, F6):**
   - `frescod/src/gpu_app.rs:63-73` currently calls `Gpu::open()` on `/dev/atrium-gpu0` directly. Removing `/dev/atrium-gpu0` from `atrium_display=23` in Step 2a.3 requires migrating F6 cleanly:
   - **Rule:** `frescod` never calls `Gpu::open()`. Any legacy F6 session still served during transition requests a per-app non-`CRITICAL` `device_fd` from `gpu-brokerd` over `compositor.sock` (`OP_MINT_F6_CLIENT { app_uid, app_jid }`, audited against `InstanceSnapshot`, capped at `<= 4` contexts per uid, with **no** `ATRIUM_GPU_CLIENT_COMPOSITOR` flag), until remaining F6 callers complete migration onto native `gpu-brokerd` doors (`AGNP`).
4. **Zero race between app launch and door delivery:**
   - `portcullis-doors` (`portcullis/portcullis-doors/src/lib.rs:259-331`) creates the host-side `UnixListener` before the app jail enters `exec()` and streams `Response::Door` to the subscribed `gpu-brokerd`. If `gpu-brokerd` is briefly restarting (`~50–200 ms`), incoming app `connect()` calls sit harmlessly in the kernel socket listen backlog and are accepted immediately once `gpu-brokerd` re-subscribes to `Request::Doors` (which replays every live door automatically!).

---

## 4. Kernel Compositor Authentication for `frescod`

This settles how the kernel proves a client requesting `CRITICAL` compositor priority is genuinely `frescod`, even if `gpu-brokerd` itself is compromised, without trusting any self-asserted IPC field.

### 4.1 Three-Layer Kernel-Verified Compositor Authentication

We mirror `jaild`'s already-shipped display lease (`dev.atrium_gpu_amd_display.0.lease = "atrium-frescod:65010"` in [`etc/jaild.policy.toml`](../../etc/jaild.policy.toml#L374-L379)) with a matching **kernel GPU compositor lease** pinned on ruleset `23`:

1. **Layer 1 — Exclusive Socket Reachability:**
   - `/var/run/atrium/gpu-broker-compositor/compositor.sock` is pre-bound by `portcullisd` and mounted **only** inside `atrium-frescod` (never in `/atrium/sockets/` and never in any app, renderer, or other service jail).
2. **Layer 2 — Broker Peer & Service-Jail Verification (`ServiceSnapshot`):**
   - `portcullisd`'s read-only `InstanceSnapshot` currently skips system services (`portcullis/portcullisd/src/govern.rs:47`) and omits `jid: i32`. Step 2a.1 extends `portcullisd` with:
     - `jid: i32` on `InstanceSnapshotEntry` (needed for `moderamend` `(jail_name, jail_gen) -> jid` resolution), AND
     - `services: Vec<ServiceSnapshotEntry { jail_name, jid, jail_gen, uid }>` covering running system service jails (`atrium-frescod`, `atrium-moderamend`, `atrium-memfed`, `atrium-memoryd`), gated behind `allow_instance_snapshot = true`.
   - On `accept()` on `compositor.sock`, `gpu-brokerd` calls `getpeereid(fd)` (`LOCAL_PEERCRED`), requiring `euid == 65010` (`_frescod`), and verifies against `ServiceSnapshot` that `uid 65010` matches the live `atrium-frescod` jail, retrieving its authoritative `(jid, jail_gen)`.
   - `gpu-brokerd` allows at most **one** live compositor control connection at a time (a new connection replaces an old one only after the prior socket hits `EOF`).
3. **Layer 3 — Kernel-Enforced `compositor_lease` on Both `CLIENT_OPEN` AND `QUEUE_CREATE(CRITICAL)`:**
   - Before starting `atrium-frescod`, `jaild` pin **`id = 23`** writes (via `pin.leases`, host-only `!CTLFLAG_PRISON`):
     ```text
     dev.atrium_gpu_amd_display.{0..3}.lease    = "atrium-frescod:65010"
     dev.atrium_gpu_amd.{0..3}.compositor_lease = "atrium-frescod:65010"
     dev.atrium_gpu_amd_rdna2.{0..3}.compositor_lease = "atrium-frescod:65010"
     ```
   - When `gpu-brokerd` calls `ATRIUM_GPU_CLIENT_OPEN` with `flags |= ATRIUM_GPU_CLIENT_COMPOSITOR`:
     - The kernel checks the **caller** matches `broker_lease` (`atrium-gpu-broker:65014`, checking `pr_name`, `cr_uid`, and `cr_ruid`).
     - Under `allprison_lock`, the kernel calls `prison_find_child(&prison0, args.jail_id)`, verifies `pr != NULL && pr->pr_state == PRISON_STATE_ALIVE`, and checks `(pr->pr_name == compositor_lease.jail_name && args.owner_uid == compositor_lease.uid)`. Otherwise `CLIENT_OPEN` fails with **`EPERM`**.
     - The minted `ClientFile` is tagged in-kernel with `is_compositor = true`.
   - **Per-call enforcement on `QUEUE_CREATE(priority == CRITICAL)` and `SUBMIT` on a `CRITICAL` queue:**
     - `atrium-gpu-amd/rs/uqueue.rs:208-210` (which currently checks `PRIV_DRIVER` for `PRIO_CRITICAL`) and `rdna2/fe/ioctl.rs` are updated to authorize `PRIO_CRITICAL` iff **`client->is_compositor == true` AND `compositor_lease_matches(curthread->td_ucred)`** (`cr_prison->pr_name == "atrium-frescod" && cr_uid == 65010 && cr_ruid == 65010`).
     - Result: even if `gpu-brokerd` were fully compromised and passed a compositor `device_fd` over `SCM_RIGHTS` to an untrusted app jail, the kernel **refuses** `QUEUE_CREATE(CRITICAL)` and `SUBMIT` on `CRITICAL` queues with **`EPERM`** from any process outside `atrium-frescod:65010`!
   - **Scanout & multi-GPU alignment:**
     - `frescod` retains exclusive access to `/dev/atrium-display<N>` via `atrium_display=23` + `display.<N>.lease`. With both `atrium-gpu0` and `atrium-gpu0sched` removed from ruleset `23`, `frescod` composites using its broker-minted compositor `device_fd`, imports read-only app `share_fd`s (`BO_IMPORT_SHARE`), and commits scanout BOs by fd ([`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §7). On multi-GPU machines, `frescod` requests one compositor `device_fd` per display-attached GPU, each independently enforcing `compositor_lease`.

---

## 5. Broker Crash, Live-Hang & Recovery Protocol

### 5.1 Minted Client FDs Survive Broker Death

Verified against `atrium-gpu-amd/rdna2/fe/ioctl.rs:129-143` and `atrium-gpu-amd/rs/ioctl.rs:212`: `ClientFile` refcounts its `Account` independently of `control_fd`. Once `gpu-brokerd` mints a `device_fd` via `CLIENT_OPEN` and passes it over `SCM_RIGHTS` to `frescod` or an app's executor jail, `gpu-brokerd` **immediately closes its own copy of `device_fd`**.

**Consequence of a `gpu-brokerd` crash (`SIGSEGV` / `SIGKILL` / `panic`):**

| Component | Behavior during `gpu-brokerd` crash & restart (`~50–200 ms`) |
|---|---|
| **Display & `frescod`** | **Zero black screen, zero modeset, zero frame drop.** `frescod`'s minted compositor `device_fd` and `/dev/atrium-display<N>` lease stay open and functional. |
| **Running 3D games / native executors** | **Keep rendering uninterrupted.** Their minted `device_fd`, VMs, queues, BOs, AOT shaders, and already-loaded pipelines stay alive under their kernel quotas and reset-ban accounting. |
| **Kernel `cdevpriv` federation leases** | Closing `control_fd` on broker death automatically releases `gpu-brokerd`'s transient `cdevpriv` `SCHED_JAIL` and `RESP_LEASE` overrides, restoring baseline weights/clocks (`< 100 ms`, fail-closed). |
| **New app connections / shader compiles** | Queue briefly in the pre-bound `[[sockets]]` / `portcullis-doors` kernel listen backlog and are accepted immediately once the restarted broker re-subscribes. |

### 5.2 Deterministic Recovery Sequence on Restart

`portcullisd` supervises `34-atrium-gpu-brokerd.toml` using Atrium's existing `restart = "always"` policy with `failure_budget_secs` and `min_lifetime_for_success_secs` (`portcullis/portcullisd/src/system_services.rs:248-352`). If the failure budget is exhausted (crash loop), `portcullisd` stops restarting, leaves already-minted sessions running, and emits a `HIGH` system alert via `praecod`.

On each clean restart:

1. **Re-open control nodes:** `gpu-brokerd` re-opens `/dev/atrium-gpu<N>ctl` (authorized by `jaild`'s persistent `broker_lease`).
2. **Reconcile live kernel accounting & reset-bans (no amnesia):**
   - `gpu-brokerd` calls **`ATRIUM_GPU_IOC_ENUM_USAGE`** (§2.3) on each `control_fd` to rebuild its in-memory table of live client jails, active `vram_bytes` / `system_bytes` / `active_queues`, and active reset-ban timestamps (`ban_until_monotonic_ns`).
   - Result: a hostile app **cannot** bypass a 60 s GPU reset ban or per-uid quota by crashing/restarting the broker.
3. **Mint a fresh generation HMAC-SHA256 key (`key_gen += 1`) — wire vs. disk semantics:**
   - The restarted `gpu-brokerd` generates a fresh 32-byte CSPRNG key in a sealed `memfd` (never persisted to disk or deposited in `portcullisd`).
   - **On-disk shader cache survives untouched:** Because executor-only cached `.bin` blobs strip `attestation_mac` to `[0; 32]` (`without_attestation()`, §2.4), warm launches after a broker restart still get **100% cache hits** with zero recompiles!
   - **Pre-crash live executors needing a *new* mid-game `ASCC` compile:** An executor started before the broker crash holds the old `key_gen` `memfd`, while a newly spawned `org.atrium.shader-compile` worker signs with `key_gen + 1`. To avoid poisoning a live game (`atrium-gpu-native-executor/src/session.rs:528-542`), `atrium-gpu-native-proto` adds a clean non-fatal `ERR_HMAC_GENERATION_STALE` reply (checked by comparing the 8-byte `key_gen` header on `ShaderRef::Compiled` *before* failing HMAC verification): `ludus-worker` catches `ERR_HMAC_GENERATION_STALE` and performs a transparent executor session reconnect (inheriting the new `key_gen` `memfd` and existing on-disk shader cache) rather than aborting the game.
4. **Re-subscribe to `portcullis-doors`:**
   - `gpu-brokerd` reconnects to `portcullisd` and sends `Request::Doors { service: "aqueduct-gpu" }`. `portcullis-doors` automatically streams every currently live door (`Response::Door`) with its authoritative `(jid, jail_gen, uid, owner_uid, jail, gpu_preference)` — no new `DOOR_RESYNC` verb is needed.
5. **Reconnect federation peers:**
   - `frescod`, `moderamend`, `memfed`, `memoryd`, and `opifexd` observe `EOF`, revert cleanly to baseline defaults, and reconnect to the pre-bound `[[sockets]]` with bounded backoff (`100 ms → 2 s`).
   - Upon reconnect, `moderamend` replays any still-active `FocusLease`, and `frescod` re-attaches its control notification stream while keeping its existing live compositor `device_fd` (unless the GPU reset generation advanced).

### 5.3 Live-Hang (`SIGSTOP` / Deadlock) & Reactor Concurrency Protection

A crash closes fds immediately (`< 100 ms`), whereas a hung broker keeps fds open. Three independent mechanisms cover live hangs and blocking stalls:

1. **Kernel `cdevpriv` TTL (`5–10 s`):** Both `ATRIUM_GPU_IOC_SCHED_JAIL` and `ATRIUM_GPU_IOC_RESP_LEASE` enforce monotonic kernel expiry (`5000..=10000 ms`); if `gpu-brokerd` freezes, the kernel automatically reverts priorities, resumes suspended queues, and drops clock-floor leases within `<= 10 s`.
2. **Non-blocking `kqueue` reactor + bounded launch worker pool (`<= 16` threads):**
   - `ExecInstance` (`portcullisd` `round_trip`, `10–100 ms`), `CLIENT_OPEN` (can block briefly during GPU reset), and leaf cache `mkdir`/`openat` MUST NOT run inline on the accept/control `kqueue` reactor.
   - The `kqueue` reactor thread handles strictly non-blocking `accept()`, 4-byte `MSG_PEEK | MSG_DONTWAIT`, timers, and control sockets (`compositor.sock`, `moderamen.sock`, `memfed.sock`, `status.sock`), dispatching blocking worker-launch jobs to a bounded thread pool (`<= 16` workers, bounded queue depth `<= 32`, backpressuring with `EAGAIN` when saturated).
3. **Supervisor watchdog ping (explicit new `portcullisd` work in Step 2a.2):**
   - Extend `portcullisd`'s service supervisor (`portcullis/portcullisd/src/supervisor.rs`) with an optional opt-in `watchdog_interval_secs = 5` / `watchdog_misses = 3` liveness probe over a supervisor-provided control pipe (or `status.sock` ping). Three consecutive missed responses (`15 s`) trigger `SIGKILL` + restart (§5.2), preserving all live `frescod` and app GPU contexts.

---

## 6. OS Federation Wiring

`gpu-brokerd` is the **sole GPU federation actuator** for Atrium, unifying four OS subsystems under one clean, one-directional control plane:

```text
                       ┌────────────────────────────────┐
                       │         gpu-brokerd            │
                       │  (atrium-gpu-broker, uid 65014)│
                       │   holds /dev/atrium-gpu*ctl    │
                       └───▲────────▲────────┬──────┬───┘
                           │        │        │      │
       ┌───────────────────┘        │        │      └──────────────────┐
       │ FocusLease (5-10s TTL)     │        │ ENUM_USAGE /            │ compile_paused
       │ (moderamen.sock)           │        │ SET_QUOTA + TRIM/EVICT  │ (status.sock)
       │                            │        │ (memfed.sock)           ▼
┌──────┴───────┐            ┌───────┴────┐  ┌┴──────────────┐    ┌──────────┐
│  moderamend  │            │  frescod   │  │ memfed /      │    │ opifexd  │
│ (_moderamen) │            │ (_frescod) │  │ memoryd       │    │ (AOT bg  │
└──────────────┘            └────────────┘  └───────────────┘    │ compiles)│
                                                                 └──────────┘
```

### 6.1 `moderamend` Focus Leases (`moderamen.sock`)

Moves GPU scheduling, CWSR suspend, VRAM floor eviction, and `RESP_LEASE` out of `frescod/src/game_mode.rs` into `gpu-brokerd` (keeping `moderamend -> frescod` `fresco-gamemode.sock` strictly for **display** concerns: direct scanout, `KEEP_SCREEN_ON`, and vblank pacing):

- **Wire message (`GpuFocusLease`, length-prefixed POD, max 4 KiB, `5–10 s` TTL):**
  - `lease_id: u64`
  - `ttl_ms: u32` (clamped by broker to **`[5_000, 10_000]`**, matching `ATRIUM_GPU_RESP_LEASE_{MIN,MAX}_MS` in `atrium_gpu_amd_abi.h:628-629`)
  - `active_u0: [(jail_name, jail_gen); <= 16]` (focused game jail + its `worker_jails[]` + its Ludus render worker)
  - `companions_u1: [(jail_name, jail_gen); <= 32]` (same-owner active companions)
  - `occluded_u2: [(jail_name, jail_gen); <= 64]` (occluded background GPU jails)
  - `posture_hint: u8` (`0..=10`, matching `kern.sched.effective_power_policy`)
  - `target_period_us: u64` (display refresh / Curia Target FPS period)
- **Authoritative resolution & kernel actuation (`/dev/atrium-gpu<N>ctl`):**
  1. `gpu-brokerd` resolves each `(jail_name, jail_gen)` to its live `jid` via `portcullisd` `InstanceSnapshot` (discarding any stale `jail_gen`, never accepting raw `jid`s from the wire, and unconditionally ignoring any entry matching `atrium-frescod` or Tier S1).
  2. **Queue tiers via `ATRIUM_GPU_IOC_SCHED_JAIL`:**
     - `frescod` remains unconditionally **`CRITICAL`** (kernel enforces this too).
     - `active_u0` → **`HIGH`** priority + weight `4096`.
     - `companions_u1` → **`NORMAL`** + weight `1024`.
     - `occluded_u2` → **`LOW`** + weight `64` + `suspend_occluded` (`MES SUSPEND` where `CAP_HW_PREEMPT` / CWSR is supported).
     - On non-preemptible turn-managed GPUs (RDNA2 `gfx1036`), `SCHED_JAIL` applies turn-slice weights (`4096 / 1024 / 64`) and refuses background compute offloading onto the active iGPU.
  3. **Shader compile concurrency cap:** Caps background `org.atrium.shader-compile` concurrency to `1` slot while reserving compile slots for `active_u0`.
  4. **Driver-internal responsiveness lease:** Acquires/refreshes `ATRIUM_GPU_IOC_RESP_LEASE` (`ttl_ms ∈ [5_000, 10_000]`) on `/dev/atrium-gpu<N>ctl`. Per [`game-mode.md`](game-mode.md) §6.4, the kernel driver alone governs SMU clock floors from local submission activity and strictly enforces thermal/PPT/energy caps.
  5. **Fail-closed expiry:** On `moderamen.sock` `EOF` or `ttl_ms` expiry without heartbeat refresh, `gpu-brokerd` releases all `SCHED_JAIL` overrides and `RESP_LEASE` immediately (and the kernel's `cdevpriv` TTL independently enforces the same revert).

### 6.2 `memfed` / `memoryd` Unified APU & Discrete VRAM Federation (`memfed.sock`)

Fixes unified-memory APU (Ryzen `gfx1036`) RAM accounting **without** creating an `rctl memoryuse:sigkill` false-OOM or oscillation trap:

1. **Unified APU & GTT usage export (Broker → `memfed` / `memoryd`):**
   - `memfed` (uid `50091`) and `memoryd` (uid `50090`) poll `GET_GPU_MEM_USAGE` at `<= 2 Hz` over `memfed.sock`.
   - `gpu-brokerd` calls `ATRIUM_GPU_IOC_ENUM_USAGE` across attached GPUs, maps each `jid` to `(jail_name, jail_gen)` via `InstanceSnapshot`, and returns a bounded list (`<= 256` entries) of `{ jail_name, jail_gen, vram_bytes, system_bytes, pinned_bytes, reclaimable_bytes }`.
2. **Decoupled CPU vs. GPU enforcement (preventing false `SIGKILL`s):**
   - FreeBSD `rctl jail:<name>:memoryuse:sigkill` counts **only CPU RSS** inside the app jail, NOT kernel-wired GPU `system_bytes` allocated inside the separate executor jail (`memfed/src/main.rs:268-285`).
   - **Rule:** `memfed` MUST **never** add `gpu_system_bytes(J)` to `cpu_rss(J)` and then shrink `J`'s CPU `rctl memoryuse:sigkill` cap below `cpu_rss(J) + floor_headroom` (which would immediately `SIGKILL` an app that is merely holding GPU textures!).
   - Instead:
     - **Global pool subtraction:** `memfed` subtracts `total_gpu_system_bytes` from the system's remaining global CPU RAM headroom so CPU budgeters see the true free physical RAM on an APU.
     - **GPU-side quota & trim actuation (`memfed` / `memoryd` → Broker):** When physical RAM PSI rises or a jail's `gpu_system_bytes` exceeds its GPU budget share (or discrete VRAM exceeds `85%` during a `FocusLease`), `memfed`/`memoryd` sends a bounded directive over `memfed.sock`:
       - **`SET_GPU_QUOTA { jail_name, jail_gen, system_bytes_cap }`:** `gpu-brokerd` applies `ATRIUM_GPU_IOC_SET_QUOTA` on `/dev/atrium-gpu<N>ctl` (soft-bounded: applies only to *new* allocations via `EDQUOT`, never corrupting live mappings or killing the process).
       - **`MEM_PRESSURE { target_jail, level: Trim | EvictOccluded, target_reclaim_bytes }`:**
         - On **`Trim`**: forwards a non-blocking `EVENT_MEMORY_TRIM(level)` notification to the target app's native executor / `fresco-3d` worker (instructing the residency cache in [`native-graphics-compute-stack.md`](../design/native-graphics-compute-stack.md) §4.1 to LRU-evict cold texture mips / meshlet pages down to 64×64 tails).
         - On **`EvictOccluded`** (discrete VRAM GPUs with `CAP_VRAM_EVICT`): issues `ATRIUM_GPU_IOC_VRAM_EVICT_JAIL` (`'A', 99`) with `target_jail` for occluded Tier U2 jails first (`MES SUSPEND` → migrate non-pinned VRAM BOs to GTT), protecting `frescod` and Tier U0 VRAM floors.
     - **Inviolable rule:** `gpu-brokerd` never evicts `frescod` scanout buffers or pinned Tier S0/S1 resources.

### 6.3 Laminar Deadlines & Curia Target FPS Coordination

- **No double-sponsoring:** `frescod` continues to sponsor display-anchored CPU frame deadlines on `/dev/laminar` (`LAMIOC_SPONSOR_FOR` / `LAMIOC_UPDATE_FOR`), and `moderamend` continues to own `/dev/laminar-ctl` WFQ weights and CPU placement bias. `gpu-brokerd` does **not** open `/dev/laminar*`.
- **Per-user Curia GPU policy (never cross-user, bounded reads):**
  - Matching `curia/src/game_mode.rs:468` (`/var/db/atrium/<user>/game-mode.toml`), Curia stores per-user **Target Smoothness** (`Match Display / VRR`, `60`, `120`, `Battery`) and **Quality Bias** (`Fidelity`, `Balanced`, `Responsive`, `Fixed`) in **`/var/db/atrium/<user>/gpu-policy.toml`** (mounted `ro_nullfs` into `atrium-gpu-broker`).
  - `gpu-brokerd` reads only the connecting app's own `owner` directory using `O_NOFOLLOW`, verifying `is_file()` and `size <= 16 KiB`, defaulting safely to `(Match Display, Balanced)` on missing/malformed files — never reading another user's policy.
  - When minting an app's native executor session (and on Curia policy or display VRR cadence change), `gpu-brokerd` passes a compact `TargetBudget { target_frame_us, quality_bias, thermal_headroom_tier }` hint to the app's `fresco-3d` worker, keeping the fast per-frame DRS loop local inside `fresco-3d` with zero per-frame broker IPC.
- **Coarse thermal headroom tier (side-channel safe):** `gpu-brokerd` reads device-wide thermal/throttle state from `/dev/atrium-gpu<N>ctl` and quantizes it to a coarse 2-bit enum (`Nominal | Warm | Throttling | Critical`, updated at `<= 1 Hz`), preventing cross-tenant power/thermal side channels ([`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §5.15).

### 6.4 `opifexd` Background AOT Shader Compile Pause (`status.sock`)

When `opifexd` installs or updates a GPU-capable Insula bundle (or updates the GPU compiler), it can pre-warm AOT shader caches in the background:

- `opifexd` (`portcullis/opifex/src/daemon.rs`, host root) subscribes read-only to `/var/run/atrium/gpu-broker-status/status.sock`, receiving `{ compile_paused: bool, active_high_perf_sessions: u32, thermal_tier: u8 }`.
- Whenever a `FocusLease` is active, or `thermal_tier >= Throttling`, or the system is in `powersave`/battery posture, `gpu-brokerd` sets `compile_paused = true`.
- **Enforcement without violating `uid == 0` door refusal:** `opifexd` never connects as root to an app door (consistent with `broker.rs:993`, which refuses `uid == 0` and `Came::Shared`). Instead:
  1. `opifexd` cooperatively defers launching background AOT shader builds whenever `compile_paused == true` (bounded by [`game-mode.md`](game-mode.md) §8.3's `24 h` max-deferral cap for security updates; `EOF`/`ECONNREFUSED` fails open to avoid blocking package installs when the broker is stopped).
  2. When `opifexd` later delegates AOT compiles through a dedicated non-root `atrium-opifex-aot` worker door, `gpu-brokerd` additionally enforces `compile_paused` directly on that door by returning `EAGAIN` (`retry_after_ms`) during active gameplay.

### 6.5 Multi-GPU Placement ([`gpu-placement.md`](gpu-placement.md))

`gpu-brokerd` is the single implementation home for [`gpu-placement.md`](gpu-placement.md):

- Maintains the `PROVEN_GPUS` isolation allowlist (verifying `FEAT_RESET_CHARGED`, `FEAT_ACCOUNT_PER_JAIL`, `FEAT_CACHE_ISOLATED` from `QUERY_CAPS` on startup; refusing any unattested GPU for untrusted app sessions while still allowing compositor-only scanout minting per §3.2.2a).
- Places each app session once at door open based on: (1) proven isolation, (2) display output ownership, (3) dGPU sleep state, (4) power posture / AC vs. battery, (5) manifest `[gpu] preference` hint delivered on `Response::Door`, and (6) coarse thermal headroom.
- Exposes **one** physical GPU per standard app session (never PCI IDs or hardware fingerprints) and logs placement decisions via atomic rename to `/var/run/atrium/gpu-broker-status/drawing` (`0644`).

---

## 7. Wire Protocols & Hard Security Bounds

Every control IPC socket served by `gpu-brokerd` uses little-endian length-prefixed frames (`[u32 magic][u16 version][u16 op][u32 len][payload]`, optional `SCM_RIGHTS` via `atrium-fdpass`):

| Limit | Hard bound | On violation |
|---|---|---|
| Max control frame size (`compositor.sock`, `moderamen.sock`, `memfed.sock`) | **`16 KiB`** | Reject, log, close peer immediately |
| Max `status.sock` concurrent subscribers | **`32`** | Reject new connections (`EAGAIN`) |
| Max live `portcullis-doors` held by broker | **`256`** | Reject excess doors cleanly (well below FD limits & `MAX_DOORS = 1024`) |
| Max protocol peek on app door | **`4 bytes`**, `250 ms` timeout, zero heap allocation | **0 bytes** on timeout → Aqueduct (compat); **stalled 1..=3-byte partial `AGNP`/`ASCC` prefix** on timeout → **fail closed** (`TimedOut`, drop peer, matching `broker.rs:163-165`); non-matching first byte → immediate Aqueduct |
| Max concurrent GPU executors (global / per-uid) | **`64` global / `8` per-uid** | Refuse mint (`EAGAIN` / `EBUSY`) |
| Max concurrent `org.atrium.shader-compile` jails (global / per-uid) | **`8` global / `2` per-uid** (`1` bg during `FocusLease`) | Queue-bounded (`<= 16`) then refuse `EAGAIN` |
| Max `FocusLease` TTL | **`5,000..=10,000 ms`** (matches `ATRIUM_GPU_RESP_LEASE_{MIN,MAX}_MS`) | Reject `< 5_000` or `> 10_000` with `EINVAL` |
| Max `FocusLease` jail entries (`U0` / `U1` / `U2`) | **`16` / `32` / `64`** | Reject `EINVAL`, drop peer |
| Max blocking launch worker threads / queued launches | **`16` threads / `32` queued** | Bounded backpressure (`EAGAIN`), reactor never stalls |
| Per-app GPU quota defaults (clamped by manifest & host cap) | VRAM/GTT `min(manifest, 50% device)`, `max_vms = 4`, `max_queues = 8`, `max_syncobjs = 256`, `max_inflight = 64` | Kernel enforces `EDQUOT` |
| Reset-ban policy | **`3` charged resets in `60 s` → `60 s` ban** (tracked in kernel + reconciled via `ENUM_USAGE` on broker restart) | Refuse `CLIENT_OPEN` with `EACCES` until `ban_until_monotonic_ns` expires |

**Mandatory coding invariants (checked in review & CI):**
- Zero `unwrap()`, `expect()`, unchecked slicing, or unchecked `as` casts on any peer-controlled byte or length.
- Every authority check (`getpeereid`, `InstanceSnapshot`/`ServiceSnapshot`, `broker_lease`, `compositor_lease`, `O_NOFOLLOW` cache dir & policy reads, `F_SEAL_*` memfd sealing) fails **closed** on any error.
- Zero `unsafe` blocks outside audited FFI wrappers (`libc::recv(MSG_PEEK)`, `ioctl`, `getpeereid`, `memfd`/`F_ADD_SEALS`), each carrying an explicit `SAFETY:` invariant comment.
- Every control-protocol parser has a dedicated fuzz/adversarial corpus test (truncated frames, oversized lengths, bogus fds, unknown ops, duplicate/stale `jail_gen`, forged UIDs).

---

## 8. Migration Plan from `aqueduct-gpu-host --transport broker`

Migration proceeds in **four incremental, reversible steps** (never breaking existing Stage 1 or `frescod` gates):

1. **Step 2a.1 — Kernel Leases, Control ABI Additions & `portcullisd` Plumbing:**
   - **Kernel (`atrium-gpu-amd` RDNA4 + `atrium-gpu-amd/rdna2` RDNA2):**
     - Add host-only `broker_lease` and `compositor_lease` sysctls (`dev.atrium_gpu_amd.<N>.*`, `dev.atrium_gpu_amd_rdna2.<N>.*`) with per-ioctl `(pr_name, cr_uid, cr_ruid)` checks.
     - Add `ATRIUM_GPU_CLIENT_COMPOSITOR` flag validation under `allprison_lock` (`PRISON_STATE_ALIVE`) and update `uqueue.rs` + `rdna2` so `PRIO_CRITICAL` requires `client->is_compositor && compositor_lease_matches(td_ucred)` (dropping `PRIV_DRIVER`).
     - Implement `ATRIUM_GPU_IOC_SCHED_JAIL` (`'A', 97`), `ATRIUM_GPU_IOC_ENUM_USAGE` (`'A', 98`), `ATRIUM_GPU_IOC_VRAM_EVICT_JAIL` (`'A', 99`), and RDNA2 parity for `SET_QUOTA`/`QUERY_USAGE`/`ENUM_USAGE`/`SCHED_JAIL`/`RESP_LEASE`.
   - **`portcullisd` & `portcullis-doors`:**
     - Add `jid: i32` to `InstanceSnapshotEntry` and `services: Vec<ServiceSnapshotEntry>` to `InstanceSnapshot`.
     - Extend `portcullis-doors` `Response::Door` with `{ jail_gen, owner_uid, gpu_preference }`.
     - Add non-fatal `ERR_HMAC_GENERATION_STALE` + `key_gen` check in `atrium-gpu-native-proto` / `atrium-gpu-native-executor` / `ludus-render`.
   - Keep legacy `atrium_display=23` (`atrium-gpu0` + `atrium-gpu0sched`) intact until Step 2a.3 passes on silicon.
2. **Step 2a.2 — Standalone `gpu-brokerd` Crate & Supervisor Watchdog (`gpu-brokerd/`):**
   - Extract the pure control-plane logic out of `aqueduct-gpu-host/src/broker.rs` (door subscription, 4-byte `AGNP`/`ASCC`/Aqueduct peek with fail-closed partial-prefix timeout, `CLIENT_OPEN`, per-boot sealed HMAC `memfd`, `02770` persona-isolated cache leaf dirfd via `extra_dir_passes`, `PROVEN_GPUS` placement).
   - Build non-blocking `kqueue` reactor + `<= 16`-thread blocking launch pool + `compositor.sock`, `moderamen.sock`, `memfed.sock`, `status.sock` servers + `ENUM_USAGE` crash reconciliation.
   - Add opt-in `watchdog_interval_secs` / `watchdog_misses` health-ping supervision in `portcullisd/src/supervisor.rs`.
   - Zero dependency on `ludus-render`, `atrium-rdna4-compiler`, `atrium-rdna4-cmd`, or `atrium-vk-icd`.
3. **Step 2a.3 — Atomic Cutover (`frescod`, `moderamend`, `memfed`, `opifexd`, Devfs & Leases):**
   - Install `34-atrium-gpu-brokerd.toml` with supervisor pre-bound `[[sockets]]` (replacing `45-atrium-aqueduct-gpu.toml`; **no** hard `after` on `40-atrium-frescod.toml` so BootFb fallback always runs if the broker fails), and atomically update `passwd` (`65014` `_gpu-broker`), `portcullis-doors` `SERVICES`, `etc/jaild.policy.toml` (pin `38` → `broker_lease`, pin `23` → `display.lease` + `compositor_lease`, `rw_paths`), and `scripts/aqueduct-gpu-bundle.sh`.
   - Switch `frescod` to request its compositor `device_fd` over `compositor.sock` (with `1.5 s` bounded retry + `/dev/atrium-bootfb0` fallback), route/retire F6 `gpu_app.rs` (`OP_MINT_F6_CLIENT`), strip `/dev/atrium-gpu0sched` code from `frescod/src/game_mode.rs`, and update `etc/atrium.devfs.rules` `atrium_display=23` to **remove BOTH `atrium-gpu0` AND `atrium-gpu0sched`** (and unhide `atrium-bootfb0`).
   - Retire `/dev/atrium-gpuNsched` in `atrium-gpu-amd/module.c`.
   - Wire `moderamend` GPU directives to `moderamen.sock`, `memfed`/`memoryd` APU accounting + `SET_GPU_QUOTA`/`TRIM` to `memfed.sock`, and `opifexd` compile pause to `status.sock`.
4. **Step 2a.4 — Retire `aqueduct-gpu-host --transport broker`:**
   - Keep `aqueduct-gpu-host --transport stdin` solely as the Road 2 Aqueduct/CPU executor worker (`org.atrium.aqueduct.gpu` / `gpu-direct`); delete the duplicated broker mode from `aqueduct-gpu-host`.

---

## 9. Verification Gates (B1–B5)

Every gate sources `scripts/lib/gate.sh` (`gate_begin` / `gate_end`) and must pass with **0 failures** before `gpu-brokerd` becomes the default production broker:

| Gate | Environment | What it proves (must fail on unfixed code) |
|---|---|---|
| **B1 · Host Unit, Fuzz & Boundary Audit** | Host (`cargo test` + `scripts/gpu-brokerd-host-check.sh`) | Wire parser fuzz tests on all 4 sockets (truncated, oversized, forged UID/jail, bad TTL `< 5000` / `> 10000`, stalled 1..3-byte `AGNP`/`ASCC` prefix fail-closed); binary dependency audit proving `atrium-gpu-brokerd` links **zero** compiler/Vulkan/renderer crates; `scripts/licence-audit.py` 0 failing; `x86_64-unknown-freebsd` + `aarch64-unknown-freebsd` cross-builds clean. |
| **B2 · Boot Order, Devfs Strip & Compositor Auth Gate** | FreeBSD guest VM (`scripts/gpu-brokerd-boot-vm-check.sh`) | `34-atrium-gpu-brokerd` starts before `40-atrium-frescod`; `frescod` has **neither** `/dev/atrium-gpu*` **nor** `/dev/atrium-gpu*sched` in `/dev` yet receives its minted `ATRIUM_GPU_CLIENT_COMPOSITOR` fd and renders; negative tests prove: (a) non-`frescod` jail connecting to `compositor.sock` gets `EACCES`/`EPERM`, (b) a compositor `device_fd` passed to another jail is **refused** `QUEUE_CREATE(CRITICAL)` by the kernel with `EPERM`, (c) a `control_fd` passed to another jail is refused control ioctls (`EPERM`), (d) `frescod` falls back cleanly to `/dev/atrium-bootfb0` if `gpu-brokerd` is stopped (and still renders via Tier-2 on `/dev/atrium-display0` when an unattested GPU is rejected for apps). |
| **B3 · Crash & Live-Hang Recovery Gate** | FreeBSD guest + RDNA2 iGPU (`scripts/gpu-brokerd-crash-vm-check.sh`) | With `frescod` AND a live native Ludus 3D session rendering frames: (a) `SIGKILL` `gpu-brokerd` → `frescod` suffers **0 dropped frames / 0 black screens**, Ludus keeps rendering uninterrupted, supervisor restarts `gpu-brokerd`, `Request::Doors` re-sync restores new launches, prior 60 s reset-ban survives via `ENUM_USAGE`, warm `.bin` cache still hits on restart, and a mid-game custom compile on a pre-crash executor triggers clean `ERR_HMAC_GENERATION_STALE` reconnect (not session poison); (b) `SIGSTOP` `gpu-brokerd` while a `FocusLease` is active → kernel `cdevpriv` TTL reverts priority/clock lease within `<= 10 s`, supervisor watchdog detects 3 missed pings and restarts broker cleanly. |
| **B4 · OS Federation Gate** | FreeBSD guest + RDNA2 iGPU (`scripts/gpu-brokerd-federation-vm-check.sh`) | (a) `moderamend` `FocusLease` applies `SCHED_JAIL` weights & pauses `opifexd` background compiles, then reverts on lease drop or `SIGKILL` of `moderamend`; (b) `memfed` reads `gpu_system_bytes` for an APU native executor allocating a 128 MiB GPU buffer, adjusts global RAM headroom + sends `SET_GPU_QUOTA`/`TRIM` **without** false-`SIGKILL`ing the app's CPU `rctl memoryuse`; (c) per-user Curia `gpu-policy.toml` change propagates `TargetBudget` without restarting the worker and never leaks across users. |
| **B5 · Full Stage 1 Regression Parity** | AMD RDNA2 iGPU (`girivs-ubuntu`) | Re-run Stage 1 Gates 1.2 (`scripts/ludus-jail-gate.sh`, full check set, 0 failed) and 1.3 (native `atrium-native-gfx1036` vs. Vulkan alternating 3×600 frames + `si_quota` + `si_leftover` + `si_privreg`) through `gpu-brokerd`: zero regression in frame time, RSS, or isolation guarantees. |

---

## 10. Decisions & Sign-Off Items (Recommended Answers Pre-Filled)

1. **Q1 — UID `65014` reuse vs. fresh UID `65066`:** **Recommendation: Reuse `65014`**, updating `passwd`, `portcullis-doors/src/lib.rs` `SERVICES`, `etc/jaild.policy.toml`, and `scripts/aqueduct-gpu-bundle.sh` atomically in Step 2a.3 (avoids `/var/cache/shaders` ownership migration and keeps `_aqueduct-gpu-app` (`65015`) group `65014` intact).
2. **Q2 — HMAC rotation on broker restart:** **Recommendation: Fresh in-memory CSPRNG key on every restart (never persisted or deposited in `portcullisd`).** Because on-disk executor cache files store zeroed MACs (`without_attestation()`, §2.4), warm shader caches survive restarts with zero recompiles, while `ERR_HMAC_GENERATION_STALE` (§5.2.3) lets pre-crash live sessions reconnect cleanly if they ever request a new mid-game custom compile.
3. **Q3 — `atrium_display=23` cutover timing:** **Recommendation: Remove BOTH `/dev/atrium-gpu0` AND `/dev/atrium-gpu0sched` (and retire `/dev/atrium-gpuNsched`) together in Step 2a.3** once Gates B2–B5 pass on RDNA2 silicon — leaving zero lingering dual-authority window on `main`.

---

## 11. Adversarial Review Closure Log (2026-12-29)

All findings from the adversarial spec audit and re-review against live repository sources (`2f8c9a0`) are closed in Rev. 3:

- **B1** (`/dev/atrium-gpu0sched` in `atrium_display=23` & `frescod/src/game_mode.rs`): Explicitly removed alongside `atrium-gpu0` and `/dev/atrium-gpuNsched` retired (§1.1, §1.3, §2.3, §4.1, §8 Step 2a.3, Gate B2, §10 Q3).
- **B2** (`frescod` Tier-2 CPU Display BO requirement, missing `atrium-bootfb0` in ruleset `23`, F6 `gpu_app.rs`): Split unattested-GPU compositor-only minting from broker-down `BootFb` fallback (`atrium-bootfb0` unhidden + `bootfb_scanout/policy.rs` update) and explicitly specified F6 `OP_MINT_F6_CLIENT` / retirement (§3.2.2–§3.2.3, §8 Step 2a.3, Gate B2).
- **B3** (ABI gaps on RDNA4 + RDNA2 `EOPNOTSUPP`): Specified `ATRIUM_GPU_IOC_SCHED_JAIL` (`'A', 97`), `ATRIUM_GPU_IOC_ENUM_USAGE` (`'A', 98`), `ATRIUM_GPU_IOC_VRAM_EVICT_JAIL` (`'A', 99`), and full RDNA2 `rdna2/fe/ioctl.rs` parity (§2.3, §5.2, §6.1–§6.2, §8 Step 2a.1).
- **B4** (`InstanceSnapshot` excludes system services & omits `jid`): Specified `jid: i32` on `InstanceSnapshotEntry` + `ServiceSnapshotEntry` in `portcullisd` + `instance_snapshot = true` capability (§2.1, §2.2, §4.1, §8 Step 2a.1).
- **B5** (`02770` leaf cache perms for uid `65015` gid `65014`, `pin.leases` placement, real driver sysctl OIDs): Fixed root `0700` / leaf `02770` permissions (§1.3, §2.4), placed `compositor_lease` on pin `id = 23` and `broker_lease` on pin `id = 38` (§2.1, §2.3, §3.1, §4.1), and used real `dev.atrium_gpu_amd*` OIDs.
- **H1–H6:** Aligned wire-vs-disk HMAC semantics + `ERR_HMAC_GENERATION_STALE` reconnect (§2.4, §5.2.3, §10 Q2); fixed `!DFLAG_PASSABLE` → per-ioctl `(pr_name, cr_uid, cr_ruid)` + `uqueue.rs` `PRIO_CRITICAL` + `allprison_lock`/`PRISON_STATE_ALIVE` (§2.3, §4.1); replaced invented `DOOR_ADD`/`DOOR_RESYNC` with real `portcullis-doors` `Request::Doors`, pre-bound `[[sockets]]`, `failure_budget_secs`, and scoped watchdog ping (§3.1, §5.2, §5.3); fixed `memfed` APU decoupling to prevent `rctl memoryuse:sigkill` false OOM + added `_memoryd` uid `50090` (§2.2, §6.2); separated non-blocking `kqueue` reactor from `<= 16`-thread launch pool (§5.3, §7); fixed per-user `/var/db/atrium/<user>/gpu-policy.toml` + `opifexd` root-refusal alignment + persona cache hash + fail-closed partial 1..3-byte peek timeout (§2.4, §6.3, §6.4, §7).
- **M1–M4 & L1–L2:** Clamped `FocusLease.ttl_ms` to `[5_000, 10_000]` (§6.1, §7); kept canonical `/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock` door path & listed `rw_paths` (§2.1, §2.2); generalized `atrium-gpu[0-9]*ctl` & units `0..=3` (§2.1, §2.3); moved manifest to unallocated `34-atrium-gpu-brokerd.toml` (§2.1, §3.1); added `GPU_MAX_DOORS = 256` (§2.1, §7) and removed hardcoded `57/57` count in Gate B5 (§9).
- **Re-review R2-H1 & R2-M1:** Removed hard `after = ["atrium-gpu-broker"]` from `40-atrium-frescod.toml` so `boot_graph.rs` never places `frescod` into `State::Held` if `gpu-brokerd` fails at boot (§2.1, §3.1, §8 Step 2a.3); allocated dedicated `ATRIUM_GPU_IOC_VRAM_EVICT_JAIL` (`'A', 99`, 40 B) instead of mutating FreeBSD's `_IOWR('A', 95)` command number (§2.3, §6.2, §8 Step 2a.1). All 19 findings closed; reviewer verdict: **APPROVE**.

---

## 12. Stage 2a As-Built Status (2026-12-29)

All four implementation steps (2a.1–2a.4) are built and host-verified under **Gate B1 (`scripts/gpu-brokerd-host-check.sh`: 11/11 PASS, 0 failures)**:

- **Kernel (`atrium-gpu-amd/` RDNA4 + `atrium-gpu-amd/rdna2/` RDNA2):**
  - Host-only `broker_lease` and `compositor_lease` sysctls (`dev.atrium_gpu_amd.<N>.*`, `dev.atrium_gpu_amd_rdna2.<N>.*`) enforced fail-closed per ioctl against `(pr_name, cr_uid, cr_ruid)` (no `may_mint` bypass once `broker_lease` is configured).
  - `ATRIUM_GPU_CLIENT_COMPOSITOR` (`0x8`) validated under `allprison_lock` (`PRISON_STATE_ALIVE`); `QUEUE_CREATE(CRITICAL)` and `QUEUE_SUBMIT` require compositor ownership + active `compositor_lease`.
  - New control ioctls `'A', 97` (`SCHED_JAIL`, 24 B), `'A', 98` (`ENUM_USAGE`, 24 B + 56 B batched 16-entry stack copyout), and `'A', 99` (`VRAM_EVICT_JAIL`, 40 B) added alongside preserved `'A', 95` (`VRAM_EVICT`, 32 B); `/dev/atrium-gpuNsched` retired (`Q3`).
  - Device-scoped `SCHED_JAIL` leases (`DevState::sched_leases` swept by `amd_rs_watchdog` on RDNA4; `Fe::sched_leases` swept every 100 ms by `rdna2_rs_fe_service` on RDNA2) auto-revert on TTL expiry even if `gpu-brokerd` is `SIGSTOP`-hung.
  - **RDNA2 scheduler dispatch hook-up note (M4):** On RDNA2 (`atrium-gpu-amd/rdna2/`), `SCHED_JAIL` and `RESP_LEASE` persist per-jail `sched_weight` / `sched_prio` and `resp_lease_until_ns` in `Fe` state with automatic 100 ms TTL expiry, ready for the shared graphics-queue turn scheduler (`rdna2-shared-gfx-queue.md`) to consume once multi-account graphics turns are enabled on silicon.
- **Control-plane daemon (`gpu-brokerd/` + `portcullis/`):**
  - Standalone `atrium-gpu-brokerd` (`gpu-brokerd/etc/services.d/34-atrium-gpu-brokerd.toml`, UID `65014` `_gpu-broker`, `0` compiler/Vulkan/renderer crates, `licence-audit.py` `86` crate versions / `0` failing, `x86_64-unknown-freebsd` + `aarch64-unknown-freebsd` cross-checks clean, `14/14` unit/fuzz/reactor tests PASS).
  - Non-blocking `poll` control reactor (`compositor.sock`, `moderamen.sock`, `memfed.sock`, `status.sock`) servicing existing sockets before listener accepts (rapid compositor reconnect safe), non-blocking incremental rx framing on `status.sock` with root/watchdog exemption from `MAX_STATUS_SUBSCRIBERS = 32` and per-UID cap `4`, bounded `<= 16`-thread `LaunchPool`, independent sealed 40-byte CSPRNG `memfd` per worker (`Q2`), canonical `02770` persona-isolated cache directories, and `ENUM_USAGE` crash/ban reconciliation.
  - `portcullisd` `ServiceSnapshotEntry` + `jid` on `InstanceSnapshotEntry`, `portcullis-doors` `open_all_with_meta`, and supervisor `watchdog_interval_secs`/`watchdog_misses`/`watchdog_socket` (`OP_WATCHDOG_PING = 0xFFFF` -> `OP_WATCHDOG_PONG = 0xFFFE`).
- **Cutover & OS federation (`frescod`, `moderamen`, `memfed`, `memoryd`, `opifex`, `aqueduct-gpu-host`):**
  - All five clients and Gate B2–B4 scripts speak canonical `AGBP` v1 (`0x0101`/`0x0102`/`0x0104`, `0x0201`/`0x0202`, `0x0301`/`0x0302`/`0x0304`, `0x0401`/`0x0403`, `0x0001`/`0x0002`, `0xFFFF`/`0xFFFE`).
  - `[atrium_display=23]` stripped of both `atrium-gpu0` and `atrium-gpu0sched` with `atrium-bootfb0` unhidden; `[atrium_gpu_broker=38]` exposes `atrium-gpu[0-9]*ctl`; `40-atrium-frescod.toml` retains no hard `after = ["atrium-gpu-broker"]` (R2-H1); `frescod` retries `compositor.sock` over a bounded 1.5 s backoff before falling back to `BootFb`.
  - `aqueduct-gpu-host --transport broker` retired (`--transport stdin` retained for Road 2 workers); `atrium-shader-compile` / `atrium-gpu-native-proto` / `atrium-gpu-native-executor` / `ludus-render` implement 40-byte `(key || key_gen)` and non-fatal `ERR_HMAC_GENERATION_STALE = 5`.
- **RDNA2 Silicon Verification (2026-12-30, `girivs-ubuntu`, `ATRIUM-NODEBUG`, `atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6`, VFIO Granite Ridge `0000:7c:00.0`):**
  - **Gate B2 (`scripts/gpu-brokerd-boot-vm-check.sh`):** **6/6 PASS** (`atrium-gpu-broker` + `atrium-frescod` booted under `portcullisd-bootstrap`, `frescod` jail devfs stripped of `/dev/atrium-gpu*` and `/dev/atrium-gpu*sched`, `compositor_lease` + `broker_lease` active).
  - **Gate B3 (`scripts/gpu-brokerd-crash-vm-check.sh`):** **5/5 PASS** (`SIGKILL` restarted within `< 5 s` and `SIGSTOP` watchdog restarted while `atrium-frescod` stayed alive uninterrupted; `hmac_key_gen` strictly rotated across restart).
  - **Gate B4 & B5.1 (`scripts/gpu-brokerd-federation-vm-check.sh`):** **5/5 PASS** (`moderamen.sock`, `status.sock`, `memfed.sock`, atomic `drawing` status file with `gpu:` entries, `broker_lease`).
  - **Additional Live Silicon Controls:** host root `open(/dev/atrium-gpu0ctl)` denied with `EPERM` while `broker_lease` active; live `OP_MINT_COMPOSITOR` as `_frescod` (UID `65010`) minted `fd=4` (`{"gpu_index":0,"proven_isolation":true,"isa_name":"gfx1036"}`). (On Vaahana `x86-sys` without UEFI GOP linear framebuffer, `atrium_bootfb.ko` returns `ENXIO` and `BootFb` fallback remains covered by Gate B1 unit tests.)
  - **Gate B5-A (Jailed Shader Cache via `atrium-gpu-brokerd`):** **PASS** — `0700 _gpu-broker` cache root, cold Vulkan Play 1 through `org.atrium.aqueduct.gpu-direct` populated 14 `.bin` entries (`compiles=1 stores=1`), warm Play 2 hit disk cache (`hits_disk=2 misses=0 compiles=0`).
  - **Gate B5-B (Stage 1 Parity Through `atrium-gpu-brokerd`, alternating `V1/N1/V2/N2/V3/N3` `3×600` frames @ `1920×1080` lit yard, quiet `loadavg 0.25`):** **PASS**
    - **Vulkan (`atrium-vk-icd (amd:4150)` via `org.atrium.aqueduct.gpu-direct`):** median **`218,207 µs`** (`219,234 / 218,019 / 218,207 µs`, p95 `221.47 ms`, p99 `226.60 ms`, GPU scene-colour `9,027 µs`, Peak RSS **`207.0 MiB`**).
    - **Native AGNP (`atrium-native-gfx1036` via `org.atrium.aqueduct.gpu-native` + `org.atrium.shader-compile`):** median **`58,486 µs`** (`58,884 / 58,044 / 58,486 µs`, p95 `59.92 ms`, p99 `61.43 ms`, GPU scene-colour `8,066 µs`, Peak RSS **`96.1 MiB`**).
    - **D8 ratio through `atrium-gpu-brokerd`: `0.2680×` (`-73.20%`, 3.73× faster than Vulkan, Peak RSS `-53.6%`, pure GPU scene-colour `-10.6%`)** — exceeds Stage 1 baseline (`0.2785×`, `60.81 ms`, `98.0 MiB`).
    - **`fuzz_wire`:** `14/14 PASS` (`100k` mutations, `0` panics); `big-play-cleans: 1 -> 4 (longest-ms 0 -> 0)`.
    - **Hardware `pixel-reference` via `atrium-gpu-brokerd` (`ludus-stage1-native-test`, `LUDUS_NATIVE_REQUIRE_HW=1`):** **4/4 PASS** (`0.95 s`) — `native_aot_zero_compiles_and_pixel_parity_against_vulkan_and_cpu_oracle` (`atrium-native-gfx1036`), `native_depth_prepass_and_custom_stage_asset_via_one_shot_compiler` (proving brokered `ASCC` `CompileResponse::OkGen` + `atrium-shader-compile` stderr-log fd fix #7 on live silicon), `native_large_chunked_uploads_row_striped_readback_and_export_share_over_unix_socket`, and `native_timing_calibration_and_invalid_call_resilience`.
    - **Kernel isolation probes (`si_quota`, `si_leftover`, `si_privreg`):** `si_quota` **PASS** (`VMs 2`, `queues 4`, `64 MiB BOs 16`, then `EDQUOT`); `si_leftover` (`excl`, `dummy`, `slots`) **3/3 PASS** (`GATE d8-control/d8-none/slots PASS`, `d8-written 0`, `gpu_resets +0`); `si_privreg` **PASS** on direct `WRITE_DATA` (`canary 0xc0f0000 -> 0`, mode-2 reset recovered in `286 ms`, guest stayed responsive and shut down cleanly, and `FEAT_RESET_CHARGED` immediately enforced the 60 s `EBUSY` ban on case 1 while sibling `atrium-frescod` held a queue).
  - **Seven Silicon Bugs Fixed During Bring-Up:** (1) `box_none_array` heap allocation in `atrium-gpu-amd/rdna2/fe/mod.rs` + `atrium-gpu-amd/rs/defer.rs` eliminating a `14.7 KiB` kernel stack overflow double fault in `rdna2_rs_fe_new()` (`0x39a0 -> 0x80` B); (2) added `GPU_BROKER_{FRESCOD,MODERAMEN,MEMFED,MEMORYD}_UID` to `etc/jaild.policy.toml`; (3) resolved live kernel `jid` via `ffi::jail_id_by_name` in `portcullis/jaild/src/server.rs` `handle_jail_snapshot()` for `persist=0` exec'd jails; (4) `default_app_quota()` in `gpu-brokerd/src/ctl.rs` (`max_inflight: 0`, `max_syncobjs: 0`) + `gpu:` lines in atomic `drawing` + fd 4 `cache_dir_fd` for `ClientProtocol::Aqueduct`; (5) added ABI v3 client ioctls (`QUERY_TELEMETRY`, `CLOCK_CALIBRATE`, `QUERY_CAPS_V3`) to `etc/jaild.policy.toml` and `atrium-gpu-rs/src/amd.rs`; (6) `CompileResponse::OkGen { key_gen, shader }` across `atrium-gpu-native-proto`/`atrium-shader-compile`/`ludus-render` so brokered `ASCC` compiles return `key_gen` (`ShaderRef::CompiledGen`); (7) narrowed `atrium-shader-compile/src/sandbox.rs` path filter so inherited broker stderr `/var/log/atrium/atrium-gpu-broker.log` is not falsely flagged as a GPU device (keeping fail-closed `S_IFCHR` + `atrium-gpu<digit>` checks).
  - **Stage 2a Verdict:** **ALL GATES B1–B5 CLOSED ON RDNA2 SILICON.**

