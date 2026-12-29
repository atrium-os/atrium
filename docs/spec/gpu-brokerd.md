# `gpu-brokerd` — Standalone GPU Control-Plane & Federation Broker (Stage 2a)

> **Status:** Proposed specification (2026-12-29, Stage 2a — ready for adversarial review and sign-off).
> **Decision lineage:** Implements Decision **D5** of [`docs/design/native-graphics-compute-stack.md`](../design/native-graphics-compute-stack.md) §2.1 & §7. Prerequisite **Stage 1.3** cleared on AMD RDNA2 silicon (`gfx1036`, `0ba4c75` / `d9cb4df`, `8/8 PASS`, native ratio `0.2785×`).
> **Normative companions:** [`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) (§4.1, §7, §10), [`gpu-security-model.md`](gpu-security-model.md), [`gpu-placement.md`](gpu-placement.md), [`game-mode.md`](game-mode.md) (§2, §6, §8), [`atrium-memory-pressure.md`](atrium-memory-pressure.md), [`atrium-power-posture.md`](atrium-power-posture.md), [`gpu-power-management.md`](gpu-power-management.md), [`gpu-arbitration.md`](gpu-arbitration.md), [`fresco-recovery.md`](fresco-recovery.md).
> **Implementation guard:** Do not create `gpu-brokerd/` or change `etc/services.d/` / `etc/jaild.policy.toml` / kernel control-node leases until this spec passes adversarial review and explicit sign-off.

---

## 1. Purpose, Threat Model & Non-Goals

### 1.1 Why a single standalone broker

Today GPU control authority is split awkwardly across two daemons:

- [`frescod`](../../frescod/etc/services.d/40-atrium-frescod.toml) (`40-atrium-frescod.toml`, uid `65010` `_frescod`, devfs ruleset `23`) opens `/dev/atrium-gpu0` directly alongside `/dev/atrium-display0`, rendering desktop surfaces and (in [`game-mode.md`](game-mode.md) §6) acting as the target for GPU queue scheduling, eviction, and responsiveness leases.
- [`aqueduct-gpu-host --transport broker`](../../aqueduct-gpu-host/etc/services.d/45-atrium-aqueduct-gpu.toml) (`45-atrium-aqueduct-gpu.toml`, uid `65014` `_aqueduct-gpu`, devfs ruleset `38`) holds `/dev/atrium-gpu0ctl`, mints per-app `device_fd`s for jailed executors (`org.atrium.aqueduct.gpu-native`, `org.atrium.aqueduct.gpu-direct`) and one-shot shader compilers (`org.atrium.shader-compile`), and lives inside the same binary that also contains the CPU/Vulkan executor code.

With Stage 1.3 proven on silicon and Atrium moving to the clean-room native stack as its primary 3D/compute path, splitting control authority between a display compositor (`frescod`) and a legacy Vulkan-era host binary (`aqueduct-gpu-host`) creates three concrete problems:

1. **Blast radius:** `frescod` parses window protocols, input routing, surface lifecycles, and display commits; giving it cross-app GPU control (`SCHED`, `SET_QUOTA`, `VRAM_EVICT`, `POWERGATE`) violates single-responsibility isolation.
2. **Split brain:** GPU placement ([`gpu-placement.md`](gpu-placement.md)), `moderamend` Focus Leases ([`game-mode.md`](game-mode.md)), `memfed`/`memoryd` memory federation ([`atrium-memory-pressure.md`](atrium-memory-pressure.md)), and `opifexd` background AOT shader builds cannot coordinate cleanly when two unrelated daemons hold different halves of GPU authority.
3. **Hostile attack surface in the control binary:** `aqueduct-gpu-host` links Vulkan/CPU executor dependencies that have no business living in the address space holding `/dev/atrium-gpu*ctl`.

**`gpu-brokerd`** replaces both halves of GPU control authority with **one minimal, non-root, jailed Rust daemon** (`atrium-gpu-broker`, binary `/usr/local/bin/atrium-gpu-brokerd`).

### 1.2 Hard Non-Goals (What `gpu-brokerd` NEVER Does)

- **Zero rendering, zero shaders, zero GPU submission:** `gpu-brokerd` never creates a GPU VM, never allocates or maps a client BO, never compiles SPIR-V/GIR/ISA, never links `atrium-rdna4-compiler`, `atrium-rdna4-cmd`, or `ludus-render`, and never opens `/dev/atrium-display*`.
- **Zero app payload parsing:** On app doors, `gpu-brokerd` peeks at most **4 bytes** (`MSG_PEEK | MSG_DONTWAIT`, never consuming them) to route between `AGNP` (native executor), `ASCC` (one-shot shader compiler), and Aqueduct (Road 2 compat / CPU fallback). Every protocol byte is parsed inside the per-app worker jail.
- **Zero display modesetting or scanout:** `/dev/atrium-display*` stays exclusively with `frescod` (devfs ruleset `23`, kernel display lease).
- **Zero `PRIV_DRIVER` / root privileges:** `gpu-brokerd` runs strictly non-root inside its own jail with `children_max = 0`, no network, no access to user files or `arcad` secrets, and no direct `rctl(4)`/`pf(4)` access.
- **Zero coupled cross-layer control loops:** Per [`energy-policy.md`](energy-policy.md) and [`game-mode.md`](game-mode.md) §6.4, `gpu-brokerd` forwards slow, one-directional policy leases (`FocusLease`, memory pressure watermarks, power posture) to the kernel driver's `cdevpriv` leases; it never runs a userspace SMU clock/frame-time feedback loop.

### 1.3 Threat Model (Hostile-Client Profile)

Every peer connecting to `gpu-brokerd` — app jails, worker jails, even a compromised `frescod` or compromised `moderamend` — is treated under one hostile wire profile:

| Compromised component | Must NOT be able to achieve | Enforced by |
|---|---|---|
| **App jail** | Open `/dev/atrium-gpu*`, read/write another app's shader cache, forge `jail_id`/`uid`, exhaust GPU queues/VRAM, spawn unbounded compile workers, impersonate `frescod` or `moderamend`. | Per-jail `portcullis-doors`, `LOCAL_PEERCRED` match against door metadata, per-uid worker & compile caps, kernel `CLIENT_OPEN` quota + reset-ban accounting, separate non-`/atrium/sockets/` control sockets. |
| **Native executor jail (`_aqueduct-gpu-app`)** | Mint clients, change quotas/priorities, touch `/dev/atrium-gpu*ctl`, run unattested shader ISA, read another persona/app's cache. | Zero `/dev` GPU nodes; receives only a minted `device_fd` (`control_fd` is never passable); kernel rejects control ioctls on client fds with `EPERM`; executor-only `0700` dirfd passed post-attach via `jaild` `extra_dir_passes`; sealed per-boot HMAC-SHA256 key verifies every compiled `.bin`. |
| **One-shot shader compiler (`org.atrium.shader-compile`)** | Touch any GPU fd, write/read shader cache, exfiltrate source over network, persist across compiles. | Spawned with `0` GPU fds, `0` cache dirfds, no network, tight `rctl` CPU/RAM/wall-clock caps; holds only the client socket and read-only sealed HMAC `memfd`. |
| **Compromised `frescod`** | Issue `CLIENT_OPEN`, `SET_QUOTA`, `SCHED`, `VRAM_EVICT`, or `POWERGATE` against any app; open `/dev/atrium-gpu*ctl` or raw `/dev/atrium-gpu*`. | `atrium_display=23` unhides **only** `/dev/atrium-display*` (no `/dev/atrium-gpu*`); `frescod` receives only its own minted compositor `device_fd` from `gpu-brokerd`. |
| **Compromised `gpu-brokerd`** | Grant `CRITICAL` compositor GPU priority to an arbitrary app; hijack `/dev/atrium-display*`; read user data or `arcad` secrets; disable hardware thermal/PPT limits; crash the kernel. | Kernel `compositor_lease` (§4) refuses `CRITICAL` queue creation outside `atrium-frescod:65010`; `display.N.lease` blocks display open; jail rootfs contains zero user/Arca paths; kernel enforces all thermal/PPT/ioctl bounds (§10.5 of ABI v2). |
| **Compromised `moderamend`** | Suppress critical system alerts, starve `frescod` (`CRITICAL`) or Tier S1 daemons, lock GPU clocks permanently, exceed hardware thermal limits. | `gpu-brokerd` clamps every lease field to hard invariants, never lowers `frescod` below `CRITICAL`, binds all overrides to socket `EOF` + `5–10 s` TTL, and kernel `cdevpriv` leases auto-revert on close/expiry. |

---

## 2. Jail, Privilege, Devfs & Socket Architecture

### 2.1 Service Identity & Migration-Safe UID

| Property | Value | Notes |
|---|---|---|
| Service manifest | `/etc/atrium/services.d/39-atrium-gpu-brokerd.toml` | Replaces `45-atrium-aqueduct-gpu.toml`; numbered `39` so it starts **before** `40-atrium-frescod.toml` (§3). |
| Boot class | `class = "login"` | Same boot class as `frescod` (`fast-boot.md` §6.3) so login graphics can mint a compositor fd immediately. |
| Jail name | `atrium-gpu-broker` | Pinned in `etc/jaild.policy.toml`. |
| Binary | `/usr/local/bin/atrium-gpu-brokerd` | Pure-Rust, zero Vulkan/compiler/renderer dependencies. |
| UID / GID | `65014` (`_gpu-broker`, retaining `_aqueduct-gpu` alias during migration) | Preserves existing uid `65014` in `etc/jaild.policy.toml` `allowed_system_uids` and existing `/var/cache/shaders` ownership. |
| `children_max` | `0` | Never spawns nested jails directly; all worker jails are launched via `portcullisd` `ExecInstance`. |
| Devfs ruleset | `38` (`atrium_gpu_broker`) | Unhides **only** `atrium-gpu[0-9]*ctl` (`mode 0600 user 65014`) + baseline (`null`, `zero`, `random`, `urandom`, `fd/*`). **Never** unhides `/dev/atrium-gpu[0-9]*` client nodes or `/dev/atrium-display*`. |
| Kernel lease | `dev.atrium_gpu.<unit>.broker_lease = "atrium-gpu-broker:65014"` | Written by `jaild` before starting the jail (exact analog of `dev.atrium_gpu_amd_display.N.lease`, unwritable from any jail). See §2.3 & §4. |
| `rctl` ceiling | `memoryuse = 64M`, `pcpu = 50`, `openfiles = 512` | Minimal control-plane footprint; bounded FD table prevents FD-exhaustion DoS. |

### 2.2 Separated Control & Client Sockets

Following Atrium's least-privilege socket segregation rule (identical to `moderamend` in [`game-mode.md`](game-mode.md) §2.1), privileged endpoints **never** live inside the shared `/atrium/sockets/` directory:

| Socket path | Mounted in | Owner / Mode | Peer authentication | Purpose |
|---|---|---|---|---|
| Per-app `portcullis-doors` (`DOOR_ADD` over `portcullisd` control channel) | Individual app jail (`/atrium/sockets/gpu-door.sock`, compat symlink `/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock`) | Per-app door created by `portcullisd` | `LOCAL_PEERCRED` uid == door's authoritative `uid`; `jail_id`/`jail_gen`/`owner_uid`/`preference` supplied solely by `portcullisd` | App GPU sessions (`AGNP` native executor, `ASCC` one-shot shader compile, Aqueduct Road 2 compat). |
| `/var/run/atrium/gpu-broker-compositor/compositor.sock` | **`atrium-frescod` ONLY** | `65014:65014`, `0666` inside `_gpu-broker`-owned dir mounted solely in `atrium-frescod` | `LOCAL_PEERCRED` `uid == 65010` + `portcullisd` `InstanceSnapshot` verifies `(jail_name == "atrium-frescod", jail_gen)` + kernel `compositor_lease` (§4) | Mints `frescod`'s compositor `device_fd` (`ATRIUM_GPU_CLIENT_COMPOSITOR`), reports display-reset/GPU-lost notices, exchanges scanout/placement topology. |
| `/var/run/atrium/gpu-broker-ctl/moderamen.sock` | **`atrium-moderamend` ONLY** | `65014:65014`, `0666` inside dir mounted solely in `atrium-moderamend` | `LOCAL_PEERCRED` `uid == 65059` (`_moderamen`) + `InstanceSnapshot` `jail_name == "atrium-moderamend"` | One-way `FocusLease` directives (Tier U0/U1/U2 GPU priority, CWSR suspend of occluded U2, GPU responsiveness lease, compile concurrency cap). |
| `/var/run/atrium/gpu-broker-ctl/memfed.sock` | **`atrium-memfed` and `atrium-memoryd` ONLY** | `65014:65014`, `0666` inside dir mounted solely in `atrium-memfed` & `atrium-memoryd` | `LOCAL_PEERCRED` `uid ∈ {50091 (_memfed), _memoryd}` + `InstanceSnapshot` | Reports per-jail GPU `system_bytes` (APU/GTT) & `vram_bytes` usage; accepts bounded `TRIM` / `VRAM_EVICT` pressure directives (§6.2). |
| `/var/run/atrium/gpu-broker-status/status.sock` | Read-only status consumers (`opifexd`, `curiad`, `forum-bar`, `artifex`) | `65014:65014`, `0666` | Read-only; returns non-sensitive aggregate state (no per-app internals across users) | Reports active GPU placement summary, thermal/budget state, and `compile_paused` signal for `opifexd` (§6.4). |

### 2.3 Kernel Control-Node Lease (`broker_lease`) — Eliminating `PRIV_DRIVER` from the Broker

[`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §4.1 already established that the non-root uid opening `/dev/atrium-gpu0ctl` may invoke `CLIENT_OPEN` without `PRIV_DRIVER`, while `SET_QUOTA`, `QUERY_USAGE`, `SCHED`, and `POWERGATE` still check `PRIV_DRIVER`. Under `gpu-brokerd` (non-root uid `65014`), we close that gap cleanly using the exact same kernel-lease pattern proven for `/dev/atrium-display0`:

1. Before launching `atrium-gpu-broker`, `jaild` (host root, jid 0) writes the host-only sysctl:
   ```text
   dev.atrium_gpu.<unit>.broker_lease = "atrium-gpu-broker:65014"
   ```
   (For existing `atrium-gpu-amd` / `atrium_gpu_amd_rdna2`, exposed under the driver's sysctl tree and pinned in `etc/jaild.policy.toml` `leases = [...]` alongside `id = 38`.)
2. On `open("/dev/atrium-gpu<N>ctl", O_RDWR)` **and** on every control ioctl (`CLIENT_OPEN`, `SET_QUOTA`, `QUERY_USAGE`, `SCHED`, `VRAM_EVICT`, `RESPONSIVENESS_LEASE`), the kernel verifies:
   - `td->td_ucred->cr_prison->pr_name == lease.jail_name` **and** `td->td_ucred->cr_ruid == lease.uid` (matching [`atrium-gpu-amd/ISOLATION.md`](../../atrium-gpu-amd/ISOLATION.md) "Display lease").
   - Host root (`jid == 0`) is permitted **only** when `broker_lease` is unset (bring-up / standalone kernel tests); once `jaild` sets `broker_lease`, **no other jail and no passed fd** can invoke control ioctls — `control_fd` remains non-passable (`!DFLAG_PASSABLE`) and per-call credential-checked.
3. **Never exposed to `gpu-brokerd`:** Raw register writes, overdrive/voltage/fan/PPT overrides, firmware loading, and unthrottled forced bus resets remain kernel-only. `DEVICE_RESET` is either refused to userspace or strictly gated behind kernel watchdog/escalation rules ([`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §10.1).

### 2.4 Per-Boot HMAC Key & Executor-Only Shader Cache Handoff

`gpu-brokerd` inherits and preserves Stage 1.2's hardened attestation and cache-isolation invariants:

- **Per-boot HMAC-SHA256 key (`32` CSPRNG bytes from `getrandom(2)` / `arc4random_buf(3)`):** Created once in memory on startup inside a `memfd` sealed with `F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` (never written to disk, never passed to any app jail or `frescod`). Passed read-only **only** to `org.atrium.shader-compile` (to sign compiled `.bin` blobs) and `org.atrium.aqueduct.gpu-native` / `org.atrium.aqueduct.gpu-direct` (to verify `.bin` blobs before mapping `READONLY | EXEC`).
- **Executor-only shader cache directory:** `/var/cache/shaders/<app_key_hash>` is `0700` owned by `65014:65014` (`_gpu-broker`) with no mount inside any app or compiler jail. For each GPU executor spawn, `gpu-brokerd` opens the app's cache subdirectory (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW`, rejecting symlinks) and hands that single dirfd to `portcullisd` via post-attach `extra_dir_passes` (satisfying FreeBSD `chroot_refuse_vdir_fds`, proven in Stage 1.2 `d9cb4df`).

---

## 3. Boot & Service Start Order

### 3.1 Strict Boot DAG

Because `frescod` no longer opens `/dev/atrium-gpu0` directly and instead acquires its compositor `device_fd` from `gpu-brokerd`, **`gpu-brokerd` MUST start before `frescod`** (moving from `45-atrium-aqueduct-gpu.toml` to `39-atrium-gpu-brokerd.toml`):

```text
  [1] Host kernel boot: GPU kmod(s) attach (/dev/atrium-gpu<N>ctl, /dev/atrium-display<N>)
             │
  [2] atrium-jaild starts (jid 0, root):
        • loads etc/atrium.devfs.rules (rulesets 23, 38, ...)
        • enforces etc/jaild.policy.toml pins
             │
  [3] atrium-volumes + portcullisd start (jid 0):
        • creates /var/run/atrium/gpu-broker-{compositor,ctl,status} dirs
        • exposes /atrium/sockets/portcullis.sock (ExecInstance, InstanceSnapshot, Doors)
             │
  [4] 39-atrium-gpu-brokerd.toml (class = "login"):
        • jaild writes dev.atrium_gpu.<N>.broker_lease = "atrium-gpu-broker:65014"
        • jaild writes dev.atrium_gpu.<N>.compositor_lease = "atrium-frescod:65010"
        • gpu-brokerd opens /dev/atrium-gpu<N>ctl, probes QUERY_CAPS + isolation floor,
          mints per-boot HMAC memfd, registers with portcullisd doors,
          binds compositor.sock / moderamen.sock / memfed.sock / status.sock,
          signals readiness (socket bound & listening)
             │
  [5] 40-atrium-frescod.toml (class = "login"):
        • jaild writes dev.atrium_gpu_amd_display.<N>.lease = "atrium-frescod:65010"
        • frescod opens /dev/atrium-display<N> directly (ruleset 23)
        • frescod connects to /var/run/atrium/gpu-broker-compositor/compositor.sock
          and requests its minted compositor device_fd (bounded retry; Tier-2 CPU fallback)
        • ostiarius probes frescod socket -> launches vestibulum (login screen)
             │
  [6] 50-atrium-memoryd / 51-atrium-memfed / 60-atrium-moderamend / opifexd:
        • connect to memfed.sock / moderamen.sock / status.sock (bounded reconnect)
             │
  [7] User session & App jails (portcullisd):
        • portcullisd delivers per-app door fd + (jail_id, jail_gen, uid, owner_uid, preference)
          to gpu-brokerd before app process enters exec()
```

### 3.2 Readiness & Cold-Boot Resilience Rules

1. **No circular dependencies:**
   - `gpu-brokerd` depends ONLY on `jaild`, `portcullisd`, and the kernel GPU cdev(s). It **never** blocks startup waiting for `frescod`, `forum-wm`, `moderamend`, `memfed`, or `opifexd`.
   - When `gpu-brokerd` later wants display-output placement hints from `forum-wm` ([`gpu-placement.md`](gpu-placement.md) §3.1), that query is optional and non-blocking (defaults to primary GPU if `forum-wm` is not yet running).
2. **`frescod` cold-boot tolerance (no black screen if `gpu-brokerd` is slow or absent):**
   - On startup, `frescod` attempts to connect to `compositor.sock` with bounded exponential backoff up to **`1,500 ms`** (`50, 100, 200, 400, 750 ms`).
   - If `gpu-brokerd` is not reachable or reports zero proven GPUs (e.g., headless VM, unattested GPU, or rung-3 detach), `frescod` **never blocks login**: it boots immediately onto its **Tier-2 CPU renderer** (`atrium-display` scanout via CPU framebuffer / bootfb) and keeps a slow background retry (`2 s` interval, capped backoff) to adopt a minted GPU `device_fd` when `gpu-brokerd` becomes available.
3. **Zero race between app launch and door registration:**
   - `portcullisd` completes `DOOR_ADD` acknowledgement with `gpu-brokerd` before signaling the app jail's `exec` barrier (preserving existing `portcullis-doors` semantics). If `gpu-brokerd` is temporarily restarting during app launch, `portcullisd` retries `DOOR_ADD` for up to `2 s` before failing closed (`EAGAIN` / app falls back to CPU or reports GPU unavailable).

---

## 4. Kernel Compositor Authentication for `frescod`

This section settles the critical open design question from [`docs/design/native-graphics-compute-stack.md`](../design/native-graphics-compute-stack.md) §7: **once `/dev/atrium-gpu*ctl` and GPU scheduling/eviction rights leave `frescod`, how does the kernel prove that a client requesting `CRITICAL` compositor priority and display-scanout buffer sharing is genuinely `frescod`, without trusting any self-asserted IPC field?**

### 4.1 The Threat Without Kernel Enforcement

If `ATRIUM_GPU_CLIENT_COMPOSITOR` were merely a flag that `gpu-brokerd` could attach to any `CLIENT_OPEN` call without kernel cross-checking:

- A bug or compromise inside `gpu-brokerd` could hand a `CRITICAL`-priority `device_fd` to an untrusted app jail, allowing that app to preempt the real compositor indefinitely and freeze the desktop.
- Conversely, if `frescod` retained raw `/dev/atrium-gpu0` in `atrium_display=23`, `frescod` would bypass `gpu-brokerd`'s accounting, placement, and multi-GPU control completely.

### 4.2 Three-Layer Kernel-Verified Compositor Authentication

We mirror `jaild`'s already-shipped display lease (`dev.atrium_gpu_amd_display.0.lease = "atrium-frescod:65010"` in [`etc/jaild.policy.toml`](../../etc/jaild.policy.toml#L374-L379)) with a matching **kernel GPU compositor lease**:

1. **Layer 1 — Exclusive Socket Reachability:**
   - `/var/run/atrium/gpu-broker-compositor/compositor.sock` is mounted **only** inside `atrium-frescod` (never in `/atrium/sockets/` and never in any app, renderer, or service jail).
2. **Layer 2 — Broker Peer & Jail Verification:**
   - On `accept()`, `gpu-brokerd` calls `getpeereid(fd)` (`LOCAL_PEERCRED`), requiring `euid == 65010` (`_frescod`).
   - `gpu-brokerd` queries `portcullisd`'s read-only `InstanceSnapshot` to confirm `uid 65010` is currently running inside jail `atrium-frescod` and obtains its authoritative `(jid, jail_gen)`.
   - `gpu-brokerd` enforces at most **one** live compositor session per GPU device (`COMPOSITOR_MINT` replaces any stale disconnected record only after the prior socket hits `EOF`).
3. **Layer 3 — Kernel-Enforced `compositor_lease` on Both Mint AND Queue Creation:**
   - Before starting `gpu-brokerd` and `frescod`, `jaild` (host root, jid 0) pins two host-only sysctls per GPU unit `<N>`:
     ```text
     dev.atrium_gpu.<N>.broker_lease     = "atrium-gpu-broker:65014"
     dev.atrium_gpu.<N>.compositor_lease = "atrium-frescod:65010"
     ```
     (Both are unwritable from any jail — `CTLFLAG_PRISON` absent — and checked against `etc/jaild.policy.toml`'s pinned entries for rulesets `38` and `23`.)
   - When `gpu-brokerd` calls `ATRIUM_GPU_CLIENT_OPEN` with `flags |= ATRIUM_GPU_CLIENT_COMPOSITOR`:
     - The kernel checks the **caller** matches `broker_lease` (`atrium-gpu-broker:65014`).
     - The kernel resolves `jail_id` to its live `struct prison *` and checks `(pr->pr_name, owner_uid)` equals `compositor_lease` (`atrium-frescod:65010`). If not, `CLIENT_OPEN` fails with **`EPERM`**.
     - The minted `device_fd` is tagged in-kernel with `client->is_compositor = true` and `client->bound_compositor_jid = pr->pr_id`, `client->bound_compositor_uid = 65010`.
   - **Per-call enforcement on `QUEUE_CREATE(priority == CRITICAL)` and `SUBMIT` on a `CRITICAL` queue:**
     - The kernel verifies **both** `client->is_compositor == true` **and** that the **calling thread** (`curthread->td_ucred`) has `(cr_prison->pr_name == "atrium-frescod" && cr_ruid == 65010)`.
     - Result: even if `gpu-brokerd` were compromised and passed a compositor `device_fd` to an app jail over `SCM_RIGHTS`, the app jail **cannot create or submit to a `CRITICAL` queue** (`EPERM`).
   - **Scanout & `BO_IMPORT_SHARE` alignment:**
     - `frescod` retains exclusive access to `/dev/atrium-display<N>` via `atrium_display=23` + `dev.atrium_gpu_amd_display.<N>.lease = "atrium-frescod:65010"`.
     - Removing `/dev/atrium-gpu<N>` from `atrium_display=23` leaves `frescod` with zero direct GPU node access: it composites using its broker-minted `device_fd`, imports read-only app `share_fd`s (`BO_IMPORT_SHARE`) into its own VM, and commits scanout buffers to `/dev/atrium-display<N>` by fd ([`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §7).
   - **Multi-GPU & Direct Scanout:**
     - On a two-GPU machine (iGPU + dGPU), `frescod` requests one compositor `device_fd` per display-attached GPU it drives; each GPU independently enforces `compositor_lease`. Cross-device scanout copies use read-only system-memory `share_fd`s as specified in [`gpu-placement.md`](gpu-placement.md) §4.

---

## 5. Broker Crash, Live-Hang & Recovery Protocol

This section settles the second hard design question from [`docs/design/native-graphics-compute-stack.md`](../design/native-graphics-compute-stack.md) §7.

### 5.1 Crucial Property: Minted Client FDs Survive Broker Death

Unlike the legacy monolithic broker described in [`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §10.2 (where `frescod` itself held every app's GPU context, so a broker crash tore down every context at once), **`gpu-brokerd` does NOT hold client VMs, queues, or BOs**:

- Once `gpu-brokerd` mints a `device_fd` via `ATRIUM_GPU_CLIENT_OPEN` and passes it over `SCM_RIGHTS` to `frescod` or an app's executor jail (`org.atrium.aqueduct.gpu-native` / `gpu-direct`), `gpu-brokerd` **immediately closes its own copy of `device_fd`**.
- The kernel's client context is refcounted by the receiver's `device_fd` (and its derived `vm_fd` / `bo_fd` / `queue_fd`s, per ABI v2 §4), **not** by `control_fd`!

**Consequence of a `gpu-brokerd` crash (`SIGSEGV` / `SIGKILL` / `panic`):**

| Component | Behavior during `gpu-brokerd` crash & restart (`~50–200 ms`) |
|---|---|
| **Display & `frescod`** | **Zero black screen, zero modeset, zero frame drop.** `frescod`'s already-minted compositor `device_fd` and `/dev/atrium-display<N>` lease stay 100% open and functional! |
| **Running 3D games / native executors** | **Keep rendering uninterrupted.** Their minted `device_fd`, VMs, queues, and BOs stay alive under their already-minted kernel quotas and reset-ban accounting! |
| **Kernel `cdevpriv` federation leases** | Closing `control_fd` on broker death automatically releases `gpu-brokerd`'s transient `cdevpriv` responsiveness/clock-floor leases and restores default scheduler weights (fail-closed, zero stuck clocks or stuck throttles!). |
| **New app launches / new shader compiles** | Temporarily paused during the brief restart window; `portcullisd` retries `DOOR_ADD` (up to `2 s`), and running apps' `ASCC` compile calls see `EOF` and retry cleanly once the door re-registers. |

### 5.2 Deterministic Recovery Sequence on Restart

`portcullisd` supervises `39-atrium-gpu-brokerd.toml` (`restart = "always"`, bounded crash-loop budget: max **5 restarts in 60 s**, then enter degraded CPU-only mode and raise a `HIGH` system alert via `praecod`):

1. **Re-open control nodes:** `gpu-brokerd` re-opens `/dev/atrium-gpu<N>ctl` (still authorized by `jaild`'s persistent `broker_lease`, which survives restarts).
2. **Reconcile live kernel accounting (no amnesia across restart):**
   - `gpu-brokerd` calls `ATRIUM_GPU_QUERY_USAGE` (control-fd enumeration mode: `jail_id = -1` iterates active accounting records in the kernel) to rebuild its in-memory table of live client jails, active `vram_bytes` / `system_bytes` / `queues`, and active reset-ban timers (`ban_until_monotonic_ns`).
   - Result: a hostile app **cannot** bypass a 60-second GPU reset ban or per-uid worker limit by triggering a broker restart!
3. **Mint a fresh generation HMAC-SHA256 key (`key_gen += 1`):**
   - The restarted `gpu-brokerd` generates a brand-new 32-byte CSPRNG key in a sealed `memfd`.
   - Already-running executors keep verifying/running shaders they loaded before the crash; any **new** shader compiled after the restart is signed with the new key.
   - **Cache-key handling across broker restart:** If an already-running executor asks the restarted broker for a *new* `ASCC` compile (rare mid-game pipeline creation), its HMAC tag will not match the old executor's old `memfd` key → the executor cleanly logs `hmac-generation-mismatch`, requests a fresh executor handoff or falls back to recompiling on reconnect. Previously persisted on-disk `.bin` blobs from the prior broker incarnation fail HMAC verification cleanly (`hmac-mismatch`, never trusted), triggering a clean one-shot recompile and atomic overwrite with the new key. (No secret key is ever persisted to disk or deposited in a supervisor fd store.)
4. **Re-sync `portcullis-doors`:**
   - `gpu-brokerd` reconnects to `portcullisd` and invokes `DOOR_RESYNC` (returning the live set of `(door_fd, jail_id, jail_gen, uid, owner_uid, gpu_preference)` for all currently running app jails that hold the GPU door capability).
   - Existing app doors resume accepting new `AGNP`/`ASCC`/Aqueduct connections without restarting any app!
5. **Reconnect federation peers:**
   - `frescod`, `moderamend`, `memfed`, `memoryd`, and `opifexd` observe `EOF` on their respective broker sockets, keep operating cleanly with baseline defaults, and reconnect with bounded backoff (`100 ms → 2 s`).
   - Upon reconnect, `moderamend` immediately replays any active `FocusLease` (if still live and valid), and `frescod` re-attaches its control notification stream (keeping its existing live `device_fd` unless the GPU reset generation advanced).

### 5.3 Live-Hang (`SIGSTOP` / Deadlock) Protection

A crash closes fds immediately (`< 100 ms`), but a hung/deadlocked broker keeps fds open. Three independent bounds handle live hangs:

1. **Kernel `cdevpriv` TTL (`5–10 s`):** Every transient priority override, CWSR suspend directive, and GPU responsiveness lease set via `control_fd` carries a kernel-enforced monotonic expiry (`<= 10 s`); if `gpu-brokerd` stops refreshing it, the kernel automatically reverts to baseline.
2. **Supervisor watchdog ping:** `portcullisd`'s service supervisor sends a periodic lightweight health ping (every `5 s`, `2 s` timeout) over the supervisor control pipe; 3 consecutive missed pings trigger `SIGKILL` + restart (§5.2), preserving live `frescod` and app contexts.
3. **Bounded non-blocking broker event loop:** `gpu-brokerd` is a single-threaded `kqueue(2)` event loop with strictly non-blocking sockets, bounded per-connection peek timers (`250 ms`), bounded in-flight `ExecInstance` queues (max `16` concurrent launches), and zero blocking disk I/O on the accept loop.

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
       │ FocusLease (5-10s TTL)     │        │ Telemetry / usage       │ compile_paused
       │ (moderamen.sock)           │        │ & TRIM/EVICT            │ (status.sock)
       │                            │        │ (memfed.sock)           ▼
┌──────┴───────┐            ┌───────┴────┐  ┌┴──────────────┐    ┌──────────┐
│  moderamend  │            │  frescod   │  │ memfed /      │    │ opifexd  │
│  (_moderamen)│            │ (_frescod) │  │ memoryd       │    │ (AOT bg  │
└──────────────┘            └────────────┘  └───────────────┘    │ compiles)│
                                                                 └──────────┘
```

### 6.1 `moderamend` Focus Leases (`moderamen.sock`)

Replaces the provisional direct `moderamend -> frescod` GPU scheduling/eviction wiring in [`game-mode.md`](game-mode.md) §6 (while keeping `moderamend -> frescod` strictly for **display** concerns: direct scanout, `KEEP_SCREEN_ON`, and vblank pacing!):

- **Wire message (`GpuFocusLease`, length-prefixed POD, max 4 KiB, `5–10 s` TTL):**
  - `lease_id: u64`
  - `ttl_ms: u32` (clamped by broker to `[2_000, 10_000]`)
  - `active_u0: [(jail_name, jail_gen); <= 16]` (focused game jail + its `worker_jails[]` + its Ludus render worker)
  - `companions_u1: [(jail_name, jail_gen); <= 32]` (same-owner active companions)
  - `occluded_u2: [(jail_name, jail_gen); <= 64]` (occluded background GPU jails)
  - `posture_hint: u8` (`0..=10`, matching `kern.sched.effective_power_policy`)
  - `target_period_us: u64` (display refresh / Curia Target FPS period)
- **Actions taken by `gpu-brokerd` on `/dev/atrium-gpu<N>ctl`:**
  1. **Queue tiers (on GPUs reporting `CAP_HW_PREEMPT` / MES priorities):**
     - `frescod` remains unconditionally **`CRITICAL`** (broker refuses any directive attempting to alter `frescod` or Tier S1).
     - `active_u0` jails → **`HIGH`** priority + generous quantum (`16–20 ms`).
     - `companions_u1` jails → **`NORMAL`** (`10 ms`).
     - `occluded_u2` jails → **`LOW`** (`1–2 ms`) + `MES SUSPEND` where hardware supports CWSR.
     - On non-preemptible turn-managed GPUs (RDNA2 `gfx1036`), `gpu-brokerd` sets turn-slice weights (`U0 = 4096`, `U1 = 1024`, `U2 = 64`) and refuses to offload background compute onto the active iGPU.
  2. **Shader compile concurrency cap:** While `FocusLease` is active, caps background `org.atrium.shader-compile` concurrency to `1` low-priority slot (on housekeeping cores) while reserving compile slots for `active_u0` so mid-game pipeline compiles never stall behind background apps.
  3. **Driver-internal responsiveness lease:** Acquires/refreshes a `cdevpriv` responsiveness lease (`ttl_ms`) on `/dev/atrium-gpu<N>ctl` for `active_u0`. Per [`game-mode.md`](game-mode.md) §6.4, the kernel driver alone decides SMU clock floors from local submission activity and strictly enforces thermal/PPT/energy caps.
  4. **Fail-closed expiry:** On `moderamen.sock` `EOF` or `ttl_ms` expiry without heartbeat refresh, `gpu-brokerd` immediately reverts all jail priorities/weights to `NORMAL`, resumes suspended queues, drops the responsiveness lease, and lifts the compile pause.

### 6.2 `memfed` / `memoryd` Unified APU & Discrete VRAM Federation (`memfed.sock`)

Closes a real gap on unified-memory APUs (Ryzen `gfx1036`) and hybrid laptops: GPU `system_bytes` (GTT / unified APU allocations) consume the **exact same physical RAM** as CPU RSS, yet today `memfed` only sees CPU RSS via `/dev/pressure`!

1. **Unified APU & GTT accounting export (Broker → `memfed`):**
   - `memfed` polls (or subscribes at `1–2 Hz`, bounded) `GET_GPU_MEM_USAGE` over `memfed.sock`.
   - `gpu-brokerd` aggregates `ATRIUM_GPU_QUERY_USAGE` across all attached GPUs and returns per-jail `{ jail_name, jail_gen, vram_bytes, system_bytes, pinned_bytes, reclaimable_bytes }` (strictly bounded list, max `256` entries).
   - **`memfed` accounting rule:** For every jail `J`, `effective_ram(J) = cpu_rss(J) + gpu_system_bytes(J)`. On an APU (where GPU allocations are `system_bytes`), an app cannot evade its `memfed` RAM budget by stashing 2 GiB of textures in GPU buffers!
2. **VRAM & GTT pressure actuation (`memfed`/`memoryd` → Broker):**
   - When system RAM PSI rises (or when discrete VRAM occupancy exceeds high-watermark `85%` during a `FocusLease`), `memfed`/`memoryd` sends a bounded `MEM_PRESSURE { target_jail, level: Trim | EvictOccluded, target_reclaim_bytes }`.
   - `gpu-brokerd`:
     - On **`Trim`**: forwards a non-blocking `EVENT_MEMORY_TRIM(level)` notification to the target app's native executor / `fresco-3d` worker (instructing the residency cache in [`native-graphics-compute-stack.md`](../design/native-graphics-compute-stack.md) §4.1 to LRU-evict cold texture mips / meshlet pages down to 64×64 tails).
     - On **`EvictOccluded`** (discrete VRAM GPUs with `CAP_VRAM_EVICT`): issues `ATRIUM_GPU_VRAM_EVICT` on `/dev/atrium-gpu<N>ctl` for occluded Tier U2 jails first (`MES SUSPEND` → migrate non-pinned VRAM BOs to GTT), protecting `frescod` and Tier U0 VRAM floors.
     - **Inviolable rule:** `gpu-brokerd` never evicts `frescod` scanout buffers or pinned Tier S0/S1 resources, and never drops a jail's `SET_QUOTA` below its currently resident bytes in a way that corrupts live mappings (`EDQUOT` applies to new allocations only).

### 6.3 Laminar Deadlines & Curia Target FPS Coordination

- **No double-sponsoring:** `frescod` continues to sponsor display-anchored CPU frame deadlines on `/dev/laminar` (`LAMIOC_SPONSOR_FOR` / `LAMIOC_UPDATE_FOR`), and `moderamend` continues to own `/dev/laminar-ctl` WFQ weights and CPU placement bias. `gpu-brokerd` does **not** open `/dev/laminar*`.
- **Target FPS & Dynamic Resolution Scaling (DRS) budget handoff:**
  - Curia writes per-app and global **Target Smoothness** (`Match Display / VRR`, `60`, `120`, `Battery`) and **Quality Bias** (`Fidelity`, `Balanced`, `Responsive`, `Fixed`) policy to its read-only config store (`/var/db/atrium/curia-gpu-policy.toml`, validated on reload).
  - When minting an app's native executor session (and whenever Curia policy or display mode/VRR period changes), `gpu-brokerd` delivers a small immutable `TargetBudget { target_frame_us, quality_bias, thermal_headroom_tier }` hint to the app's `fresco-3d` worker — keeping the fast per-frame DRS loop local inside `fresco-3d` (reading hardware GPU timestamps + read-only thermal tier) with zero per-frame broker IPC!
- **Coarse thermal headroom tier (side-channel safe):** `gpu-brokerd` reads device-wide thermal/throttle state from `/dev/atrium-gpu<N>ctl` and quantizes it to a coarse 2-bit enum (`Nominal | Warm | Throttling | Critical`, updated at `<= 1 Hz`) before forwarding to active sessions, preventing cross-tenant power/thermal side channels ([`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §5.15).

### 6.4 `opifexd` Background AOT Shader Compile Pause (`status.sock`)

When `opifexd` installs or updates a GPU-capable Insula bundle (or updates the GPU driver/compiler), it can pre-warm AOT shader caches in the background via `org.atrium.shader-compile`:

- `opifexd` connects to `/var/run/atrium/gpu-broker-status/status.sock` (read-only) and watches `{ compile_paused: bool, active_high_perf_sessions: u32, thermal_tier: u8 }`.
- Whenever a `FocusLease` is active, or `thermal_tier >= Throttling`, or the system is in `powersave`/battery posture, `gpu-brokerd` sets `compile_paused = true` and additionally **enforces** the pause on its own side by refusing `opifexd`-originated low-priority `ASCC` compile requests with `EAGAIN` (`retry_after_ms`), so even a buggy batch scheduler cannot steal CPU/GPU headroom during gameplay.
- Consistent with [`game-mode.md`](game-mode.md) §8.3, security-critical updates bypass only after the `24 h` max-deferral cap (and never run shader AOT compiles during active fullscreen play).

### 6.5 Multi-GPU Placement ([`gpu-placement.md`](gpu-placement.md))

`gpu-brokerd` is the single implementation home for [`gpu-placement.md`](gpu-placement.md):

- Maintains the `PROVEN_GPUS` isolation allowlist (verifying `FEAT_RESET_CHARGED`, `FEAT_ACCOUNT_PER_JAIL`, `FEAT_CACHE_ISOLATED` from `QUERY_CAPS` on startup; refusing any unattested GPU).
- Places each app session once at door open based on: (1) proven isolation, (2) display output ownership, (3) dGPU sleep state, (4) power posture / AC vs. battery, (5) manifest `[gpu] preference` hint delivered by `portcullisd`, and (6) coarse thermal headroom.
- Exposes **one** physical GPU per standard app session (never PCI IDs or hardware fingerprints) so apps cannot bypass OS placement; logs every placement decision and reason to `/var/run/atrium/gpu-broker-status/drawing` (`0644` atomic rename inside broker-owned dir).

---

## 7. Wire Protocols & Hard Security Bounds

Every IPC socket served by `gpu-brokerd` uses little-endian length-prefixed frames (`[u32 magic][u16 version][u16 op][u32 len][payload]`, optional `SCM_RIGHTS` via `atrium-fdpass`):

| Limit | Hard bound | On violation |
|---|---|---|
| Max control frame size (`compositor.sock`, `moderamen.sock`, `memfed.sock`) | **`16 KiB`** | Reject, log, close peer immediately |
| Max `status.sock` concurrent subscribers | **`32`** | Reject new connections (`EAGAIN`) |
| Max protocol peek on app door | **`4 bytes`**, `250 ms` timeout, zero heap allocation | Default to Aqueduct on timeout; drop on error |
| Max concurrent GPU executors (global / per-uid) | **`64` global / `8` per-uid** | Refuse mint (`EAGAIN` / `EBUSY`) |
| Max concurrent `org.atrium.shader-compile` jails (global / per-uid) | **`8` global / `2` per-uid** (`1` bg during `FocusLease`) | Queue-bounded (`<= 16`) then refuse `EAGAIN` |
| Max `FocusLease` TTL | **`10,000 ms`** (clamped to `[2_000, 10_000]`) | Clamp or reject `EINVAL` |
| Max `FocusLease` jail entries (`U0` / `U1` / `U2`) | **`16` / `32` / `64`** | Reject `EINVAL`, drop peer |
| Max `ExecInstance` in-flight launches | **`16`** | Bounded backpressure |
| Per-app GPU quota defaults (configurable per manifest cap, never exceed host cap) | VRAM/GTT `min(manifest, 50% device)`, `max_vms = 4`, `max_queues = 8`, `max_syncobjs = 256`, `max_inflight = 64` | Kernel enforces `EDQUOT` |
| Reset-ban policy | **`3` charged resets in `60 s` → `60 s` ban** (tracked in kernel + reconciled on broker restart) | Refuse `CLIENT_OPEN` with `EACCES` until ban expires |

**Mandatory coding invariants (checked in review & CI):**
- Zero `unwrap()`, `expect()`, unchecked slicing, or unchecked `as` casts on any peer-controlled byte or length.
- Every authority check (`getpeereid`, `InstanceSnapshot`, `broker_lease`, `compositor_lease`, `O_NOFOLLOW` cache dir open, `F_SEAL_*` memfd sealing) fails **closed** on any error.
- Zero `unsafe` blocks outside audited FFI wrappers (`libc::recv(MSG_PEEK)`, `ioctl`, `getpeereid`, `memfd`/`F_ADD_SEALS`), each carrying an explicit `SAFETY:` invariant comment.
- Every control-protocol parser has a dedicated fuzz/adversarial corpus test (truncated frames, oversized lengths, bogus fds, unknown ops, duplicate/stale `jail_gen`, forged UIDs).

---

## 8. Migration Plan from `aqueduct-gpu-host --transport broker`

Migration happens in **four incremental, reversible commits** (never breaking existing Stage 1 or `frescod` gates):

1. **Step 2a.1 — Kernel `broker_lease` & `compositor_lease` (`atrium-gpu-amd` / `rdna2` + `jaild`):**
   - Add `dev.atrium_gpu.<N>.broker_lease` and `dev.atrium_gpu.<N>.compositor_lease` sysctls (host-only, unwritable from jails) plus `ATRIUM_GPU_CLIENT_COMPOSITOR` flag validation on `CLIENT_OPEN` and `QUEUE_CREATE(CRITICAL)`.
   - Add control-fd `QUERY_USAGE` enumeration (`jail_id = -1`) for crash reconciliation.
   - Keep legacy `atrium_display=23` `/dev/atrium-gpu0` working behind a policy flag until Step 2a.3 passes on silicon.
2. **Step 2a.2 — Standalone `gpu-brokerd` crate (`gpu-brokerd/`):**
   - Extract the ~1.2 KLoC pure control-plane logic out of `aqueduct-gpu-host/src/broker.rs` (door routing, `AGNP`/`ASCC`/Aqueduct 4-byte peek, `CLIENT_OPEN`, per-boot sealed HMAC `memfd`, `extra_dir_passes` shader cache, `PROVEN_GPUS` placement).
   - Add `compositor.sock`, `moderamen.sock`, `memfed.sock`, and `status.sock` servers with full `LOCAL_PEERCRED` + `InstanceSnapshot` verification, TTL timers, and crash-reconciliation state machine.
   - Zero dependency on `ludus-render`, `atrium-rdna4-compiler`, `atrium-rdna4-cmd`, or `atrium-vk-icd`.
3. **Step 2a.3 — `frescod`, `moderamend`, `memfed`, `opifexd` Cutover & Boot Order Flip:**
   - Install `39-atrium-gpu-brokerd.toml` (replacing `45-atrium-aqueduct-gpu.toml`), update `etc/jaild.policy.toml` pin `id = 38` to `atrium-gpu-broker` + `/usr/local/bin/atrium-gpu-brokerd` + `broker_lease`/`compositor_lease`.
   - Switch `frescod` to request its compositor `device_fd` over `compositor.sock` (with `1.5 s` bounded retry + Tier-2 CPU boot fallback) and remove `/dev/atrium-gpu0` from `atrium_display=23` in `etc/atrium.devfs.rules`.
   - Wire `moderamend` GPU directives to `moderamen.sock`, `memfed` APU `system_bytes` accounting to `memfed.sock`, and `opifexd` compile pause to `status.sock`.
4. **Step 2a.4 — Retire `aqueduct-gpu-host --transport broker`:**
   - Keep `aqueduct-gpu-host --transport stdin` solely as the Road 2 Aqueduct/CPU executor worker (`org.atrium.aqueduct.gpu` / `gpu-direct`); delete the duplicated broker mode from `aqueduct-gpu-host`.

---

## 9. Verification Gates (B1–B5)

Every gate sources `scripts/lib/gate.sh` (`gate_begin` / `gate_end`) and must pass with **0 failures** before `gpu-brokerd` becomes the default production broker:

| Gate | Environment | What it proves (must fail on unfixed code) |
|---|---|---|
| **B1 · Host Unit, Fuzz & Boundary Audit** | Host (`cargo test` + `scripts/gpu-brokerd-host-check.sh`) | Wire parser fuzz tests on all 4 sockets (truncated, oversized, forged UID/jail, bad TTL); binary dependency audit proving `atrium-gpu-brokerd` links **zero** compiler/Vulkan/renderer crates; `scripts/licence-audit.py` 0 failing; `x86_64-unknown-freebsd` + `aarch64-unknown-freebsd` cross-builds clean. |
| **B2 · Boot Order & Compositor Auth Gate** | FreeBSD guest VM (`scripts/gpu-brokerd-boot-vm-check.sh`) | `39-atrium-gpu-brokerd` starts before `40-atrium-frescod`; `frescod` has **no** `/dev/atrium-gpu*` in `/dev` yet successfully receives its minted `ATRIUM_GPU_CLIENT_COMPOSITOR` fd and renders; negative tests prove: (a) non-`frescod` jail connecting/impersonating `compositor.sock` gets `EACCES`/`EPERM`, (b) a compositor `device_fd` passed to another jail is **refused** `QUEUE_CREATE(CRITICAL)` by the kernel with `EPERM`, (c) `frescod` boots cleanly to Tier-2 CPU login if `gpu-brokerd` is stopped. |
| **B3 · Crash & Live-Hang Recovery Gate** | FreeBSD guest + iGPU (`scripts/gpu-brokerd-crash-vm-check.sh`) | With `frescod` AND a live native Ludus 3D session rendering frames: (a) `SIGKILL` `gpu-brokerd` → `frescod` suffers **0 dropped frames / 0 black screens**, Ludus keeps rendering uninterrupted, supervisor restarts `gpu-brokerd`, `DOOR_RESYNC` restores new launches, prior 60 s reset-ban survives restart, stale `.bin` fails new HMAC key and cleanly recompiles; (b) `SIGSTOP` `gpu-brokerd` while a `FocusLease` is active → kernel `cdevpriv` TTL reverts priority/clock lease within `<= 10 s`, supervisor detects missed health pings and restarts broker cleanly. |
| **B4 · OS Federation Gate** | FreeBSD guest + iGPU (`scripts/gpu-brokerd-federation-vm-check.sh`) | (a) `moderamend` `FocusLease` raises U0 / lowers U2 GPU weights & pauses `opifexd` background compiles, then reverts on lease drop or `SIGKILL` of `moderamend`; (b) `memfed` sees `effective_ram = cpu_rss + gpu_system_bytes` for an APU native executor allocating a 128 MiB GPU buffer, triggering `TRIM` at the right threshold; (c) Curia Target FPS change propagates `TargetBudget` to a live worker without restarting it. |
| **B5 · Full Stage 1 Regression Parity** | AMD RDNA2 iGPU (`girivs-ubuntu`) | Re-run Stage 1 Gates 1.2 (`ludus-jails` 57/57) and 1.3 (native `atrium-native-gfx1036` vs. Vulkan alternating 3×600 frames + `si_quota` + `si_leftover` + `si_privreg`) through `gpu-brokerd`: zero regression in frame time, RSS, or isolation guarantees. |

---

## 10. Open Questions for Review & Sign-Off

1. **UID migration (`65014`):** Reuse uid `65014` (renaming `_aqueduct-gpu` → `_gpu-broker` with compatibility alias during migration) vs. allocating a fresh system uid (`65066`)? *Recommendation:* reuse `65014` to avoid `/var/cache/shaders` ownership migration churn and keep `etc/jaild.policy.toml` / `etc/atrium.devfs.rules` diffs minimal.
2. **Broker-restart shader HMAC rotation:** When `gpu-brokerd` crashes and restarts with a fresh in-memory HMAC key, previously persisted `.bin` cache files fail HMAC verification and recompile cleanly on next launch (strongest security: zero key persistence anywhere). Acceptable, or should a future revision consider sealing the per-boot key in `portcullisd`? *Recommendation:* keep fresh key on restart — broker crashes should be rare, recompiling 7 shaders takes ~0.5 s, and zero key-sharing across processes keeps the key strictly confined to broker + compiler + executor.
3. **`frescod` legacy `/dev/atrium-gpu0` removal timing:** Remove `/dev/atrium-gpu0` from `atrium_display=23` in the same PR as Step 2a.3 (once B2–B5 pass on RDNA2 silicon), or gate behind a one-release transitional flag? *Recommendation:* remove in Step 2a.3 once B2–B5 pass on RDNA2 silicon so no dual-authority window lingers on `main`.
