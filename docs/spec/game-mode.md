# Atrium Game Mode — Focus-Driven Contention Shielding

Status: proposed design specification (2026-12-08; rev. 3 — adversarial review + re-review findings closed; Ready for Phase 1)

Companions:
- Scheduling & energy federation: [`atrium-scheduler-federation.md`](atrium-scheduler-federation.md), [`atrium-scheduler-implementation-plan.md`](atrium-scheduler-implementation-plan.md), [`atrium-scheduler-results.md`](atrium-scheduler-results.md), [`atrium-power-posture.md`](atrium-power-posture.md), [`energy-policy.md`](energy-policy.md)
- GPU & display: [`atrium-gpu-scheduler.md`](atrium-gpu-scheduler.md), [`gpu-arbitration.md`](gpu-arbitration.md), [`gpu-power-management.md`](gpu-power-management.md), [`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md), [`atrium-display-architecture.md`](atrium-display-architecture.md), [`fresco-surfaces.md`](fresco-surfaces.md), [`fresco-capabilities.md`](fresco-capabilities.md)
- Shell, input, audio & memory: [`forum.md`](forum.md), [`atrium-input.md`](atrium-input.md), [`atrium-lyra-architecture.md`](atrium-lyra-architecture.md), [`atrium-memory-pressure.md`](atrium-memory-pressure.md), [`curia.md`](curia.md), [`tabula.md`](tabula.md)
- Jails, background & game runtimes: [`portcullis.md`](portcullis.md), [`background-apps.md`](background-apps.md), [`opifex.md`](opifex.md), [`network.md`](network.md), [`atrium-net.md`](atrium-net.md), [`hospes.md`](hospes.md), [`peregrinus.md`](peregrinus.md), [`godot-pergola-port.md`](godot-pergola-port.md), [`bluetooth.md`](bluetooth.md), [`atrium-player.md`](atrium-player.md)

---

## 1. Scope, Non-Goals, and Governing Invariants

Atrium Game Mode eliminates **preventable contention stutters** while a game is active — frame-time spikes, missed vblanks, input jitter, audio underruns/crackles, asset-streaming hitches, and multiplayer network bufferbloat caused by competing CPU, GPU, memory, storage I/O, network, display, or power-management activity on the machine.

Atrium is structurally suited for this because every application already runs inside an isolated Portcullis jail (`cr_prison` + dedicated UID + GPU VMID + Tessera overlay + per-app `vnet`), and the OS owns the full latency chain (`tactusd` -> `frescod` -> `atrium-gpu-amd` / `lyrad` / `SCHED_LAMINAR`).

### Explicit Non-Goals

- **Unpreventable hardware overload:** Game Mode does not attempt to fix frame drops caused purely by the game itself exceeding the GPU's or CPU's physical throughput at the chosen resolution/quality settings.
- **Overclocking or bypassing hardware limits:** Never disables SMU thermal, current, VR, or fan protections, never writes overdrive/voltage offsets, and never overrides hard power caps (`kern.sched.energy_cap_mw` or firmware PPT limits; see [`gpu-power-management.md`](gpu-power-management.md) §A3).
- **Game-specific branches in `portcullisd` or `sched_laminar.c`:** `portcullisd` gains zero game-specific policy code (only generic read-only instance/worker snapshot metadata); Laminar gains only generic, upstream-clean scheduling primitives (never `if (is_game)`).
- **Hard starvation of the system or background apps:** System control-plane services are never deprioritized; background user jails are throttled and shielded *only* while keeping a nonzero progress floor and full work conservation when the game leaves slack.

### Governing Invariants

1. **Coordinated, not coupled ([`energy-policy.md`](energy-policy.md)):** One slow, one-directional Focus Lease signal informs owning subsystems; each subsystem runs its own fast local loop with zero cross-layer feedback loops (never feeding `frame_stats` or SMU telemetry back across userspace into `PRIV_DRIVER` sysctls).
2. **Upstream-clean Laminar:** All kernel scheduler additions are generic mechanisms (per-jail WFQ weights, lag-gated wake preemption, placement bias, audio headroom, live deadline updates, posture lease), sysctl-gated per Laminar's phase discipline and clean-room BSD-licensed.
3. **Hostile-client safe, zero privilege escalation:** Games may only supply manifest hints. Focus + authoritative unlocked seat + user consent (via `forum-wm`) is the sole authority. Game Mode never grants `rtprio`, raw device nodes, or extra Portcullis capabilities, and never lets a client forge `jail_id`, `worker_jails[]`, or `companion_uids[]`.
4. **Hardware safety limits remain inviolable:** Thermal/PPT caps (`hotspot_c >= SI_HOT_C`, `energy_cap_mw`, `water_fill`) and explicit user Battery Saver (`kern.sched.power_policy <= 2`) strictly constrain posture and DPM floors.
5. **Work-conserving, demand-adaptive & fail-closed (crash AND live-hang safe):** When GPU or CPU demand is light, hardware sleeps/downclocks cleanly and background slack is immediately usable; if the game, `forum-wm`, `moderamend`, or any downstream daemon crashes **or hangs** (`SIGSTOP`/deadlock), every override reverts automatically via fd/`cdevpriv` lifetime + bounded heartbeat TTLs.

---

## 2. Control Plane: Focus Lease & `moderamend`

Rather than a monolithic Linux-style `gamemoded` poking arbitrary root knobs, Game Mode is driven by a **revocable, session-scoped Focus Lease** coordinated by a dedicated thin policy daemon: **Moderamen (`moderamend`)**.

### 2.1 Privilege Model, Sockets & Authority Verification

[`atrium-power-posture.md`](atrium-power-posture.md) §9 and [`energy-policy.md`](energy-policy.md) already reserved space for a thin policy authority decoupled from kernel mechanism and `portcullisd`. **Moderamen (`moderamend`)** fills that role strictly unprivileged:

```text
  [User intent / Curia per-app policy / manifest hint]
                         │
                         ▼
                ┌─────────────────┐
                │    forum-wm     │  (sole authority on focus, true fullscreen,
                └────────┬────────┘   Space, and output_id)
                         │ /var/run/atrium/moderamen-wm/moderamend-wm.sock
                         │   (mounted ONLY in forum-wm; 0666 in _moderamen
                         │   dir; getpeereid + AppRegistry::is_session +
                         │   app_id == "org.atrium.forum-wm" + unlocked seat;
                         │   2–3 s heartbeat)
                         ▼
                ┌─────────────────┐  reads immutable jail_gen snapshot
                │   moderamend    │◄──── portcullisd / jaild (read-only)
                │   (_moderamen)  │◄──── choragusd (same-owner companion_uids)
                └──┬──┬──┬──┬──┬──┘
                   │  │  │  │  │   (one-way lease directives + 5–10 s TTLs)
       ┌───────────┘  │  │  │  └──────────────┐
       ▼              ▼  ▼  ▼                 ▼
  /dev/laminar-ctl  frescod  choragusd     jaild & memfed    praecod +
  (cdevpriv leases) (GPU +   (stream ring  (rctl overlay +   moderamen-status/
   + posture lease   scanout  targets;      dummynet(4) on    moderamend-status.sock
   + energy fed)     + keep   never direct  existing anchors) (RO status for opifexd,
                     screen)  to lyrad)                       Tessera, atrium-mail)
```

- **Strict least-privilege (`_moderamen`):** `moderamend` runs unprivileged as `_moderamen` with **zero** direct `rctl(4)` or `pf(4)` privileges, no access to user files, no `arca` secrets, and no app pixels. `jaild` remains the sole actuator of `rctl` and `pf`/`dummynet(4)`, and `choragusd` remains the sole controller of `lyrad`.
- **Two separated sockets (outside `/atrium/sockets/`):**
  1. **`/var/run/atrium/moderamen-wm/moderamend-wm.sock` (`0666` inside a supervisor-created `_moderamen`-owned directory outside `/atrium/sockets/`, mounted exclusively into `forum-wm`'s jail):** Placing the socket in its own `_moderamen`-owned directory ensures dynamic `50000+` session UIDs running `forum-wm` can connect without `EACCES` while keeping `/atrium/sockets/` ro-mounted apps (`forum-bar`, `forum-dock`, `vestibulum`) from seeing it (matching `frescod`; backed by `etc/jaild.policy.toml` + `etc/atrium.devfs.rules`). Reachability-gated to `forum-wm`, **and** `moderamend` checks on every connection: `getpeereid` -> `AppRegistry::is_session(uid)` + `app_id == "org.atrium.forum-wm"` + authoritative unlocked seat (`portcullis_peer::seat::ACTIVE_SESSION` via `state_for(..., owner).is_unlocked()`, matching [`praeco/src/seat.rs`](../../praeco/src/seat.rs#L136-L160)). Any unprivileged local peer or non-active-seat `forum-wm` (e.g., signed-in Person B in the background) is refused.
  2. **`/var/run/atrium/moderamen-status/moderamend-status.sock` (`0666` inside a supervisor-created `_moderamen`-owned directory):** Read-only status endpoint for cooperative batch daemons (`opifexd`, Tessera background GC/scrub, `atrium-mail`, and `memoryd`). Returns `{ active: bool, owner: Option<String>, game_jail: Option<(String, u64)> }` on connect/subscribe; never uses a flag file in `/var/run/atrium/`.
- **Dedicated kernel policy capability (distinct from `deadline_brokers`):**
  - Cross-jail `LAMIOC_SET_JAIL_WEIGHT`, `LAMIOC_SET_JAIL_CPUBIAS`, and `LAMIOC_POSTURE_LEASE` are machine-global controls, distinct from per-thread `kern.sched.deadline_brokers` ([`atrium-scheduler-results.md`](atrium-scheduler-results.md#L30-L33)).
  - Exposed on a dedicated capability-gated cdev (`/dev/laminar-ctl`, `root:_moderamen 0660` or `moderamen_policy` priv/jail grant, holding `cdevpriv` lease state).
  - **In-kernel guard:** The kernel unconditionally refuses `jid == 0` (Prison 0) and any jail marked as Tier S1 from being lowered or fenced by `LAMIOC_SET_JAIL_WEIGHT` / `LAMIOC_SET_JAIL_CPUBIAS`.

### 2.2 The `FocusLease` Wire Message & Authoritative Identity Resolution

`forum-wm` has no direct knowledge of kernel `jid`s, `worker_jails[]`, or other users' audio streams. On focus/toggle, `forum-wm` sends only:

```rust
pub enum LeaseProfile {
    InteractiveRealtime, // Game Mode
    MediaPlayback,       // Future lighter profile for fullscreen video (atrium-player)
}

pub enum ActivationSource {
    Auto,   // True fullscreen + consented eligibility rule
    Manual, // Super+G, bar toggle, forum-ctl, or Curia "Always"
}

pub struct WmLeaseRequest {
    pub lease_id: u64,
    pub focused_uid: u32,
    pub surface_id: u32,
    pub output_id: u32,              // Active monitor for multi-monitor HUD & scanout
    pub profile: LeaseProfile,
    pub target_period_us: u64,       // e.g. 16_667 or 8_333 from frescod mode
    pub activated_by: ActivationSource,
}
```

`moderamend` resolves everything else from authoritative system sources (never trusting client claims):
1. **Immutable jail + generation (`jail_gen`), never raw `jid`:** [`portcullis/portcullis-peer/src/lib.rs`](../../portcullis/portcullis-peer/src/lib.rs#L147-L164) currently records `<uid> <user> <app-id> [publisher|session] [persona=<name>] [document=<slot>]`. `portcullisd`/`jaild` expose a minimal read-only instance snapshot (available only to `_moderamen`/`_memfed`) mapping `uid -> { owner, persona, jail_name, jail_gen, worker_jails: Vec<(jail_name, jail_gen)> }`. Keying every lease and downstream directive by `(jail_name, jail_gen)` eliminates FreeBSD integer `jid`-recycling TOCTOU races if a jail exits and its `jid` is reused.
2. **Same-owner `companion_uids[]`:** `moderamend` queries `choragusd` directly for UIDs holding active audio streams, **filtered strictly to the same `owner`** (`uid -> owner == lease.owner`, preventing cross-user privacy leakage per [`background-apps.md`](background-apps.md) §4.3), merged with Curia's per-`owner` companion allowlist.
3. **Multi-user / multi-persona isolation:** Praeco notification holds, `deferred_summary`, and `companion_uids[]` are strictly scoped to the active seat's `owner` (never suppressing or leaking another signed-in user's alerts/streams). By default, Tier U2 throttling applies to unfocused user jails of the active `owner` (plus host batch workers like `opifexd` unattended sync/AOT); throttling another signed-in user's background jails is opt-in host-administrator policy only.

### 2.3 Activation, Deactivation & Fail-Closed Recovery

1. **Manual toggle (always works):**
   - `Super+G` hotkey in `forum-wm`, Forum bar quick toggle, `forum-ctl game-mode`, or Curia › Apps per-app override (`Auto | Always | Never`).
   - Works uniformly for native Pergola/Fresco games, Godot dev Play jails ([`godot-pergola-port.md`](godot-pergola-port.md)), Peregrinus Windows/Linux titles ([`peregrinus.md`](peregrinus.md)), and windowed games.
2. **Automatic activation (true fullscreen + consent, never self-granted by manifest alone):**
   - `forum-wm` auto-issues a `WmLeaseRequest` **only** when the currently focused window is in **true fullscreen** (`zoomed` / `full_screen_on` in [`forum-wm/src/lib.rs`](../../forum-wm/src/lib.rs#L989-L992) — explicitly distinct from Forum's default stacked work-area layout which fills the work area without fullscreening) **and** satisfies one of:
     - App has a user-consented Game Mode grant (`Auto` + user-confirmed on install/first fullscreen, or Curia `Always`) paired with a signed `atrium.toml` hint (`[app] category = "game"` or `[performance] profile = "interactive-realtime"`, added to `portcullis-toml` schema), **or**
     - Active fullscreen GPU rendering (active F6 GPU context in [`frescod/src/gpu_app.rs`](../../frescod/src/gpu_app.rs), high-cadence slot frame activity, or planned `ExternalSurface`) **paired with** active `OP_PAD_CLAIM` or future `input.pointer_lock` ([`atrium-input.md`](atrium-input.md)), when the user has auto-detect enabled in Curia (default on). Note: `OP_WM_SET_RENDERING` is `forum-wm`'s occlusion-gating command sent for every visible window, not a signal of GPU game rendering.
   - Windowed games do not auto-trigger Game Mode unless the user sets `Always` in Curia or presses `Super+G`.
3. **Deactivation & Fail-Closed Recovery (Crash AND Live-Hang Safe):**
   - **Immediate:** Space switch, lock screen (`vestibulum --lock` / Ostiarius `ACTIVE_SESSION` change), game window destroyed/exited, or manual toggle off.
   - **Short debounce (2–3 s):** transient focus loss holds the lease briefly so clocks, `rctl`, and scanout do not thrash; if focus does not return within the debounce window, the lease releases cleanly.
   - **Crash & live-hang safety by construction:**
     - `forum-wm -> moderamend` sends a **`2–3 s` heartbeat**; `moderamend` also watches `ACTIVE_SESSION` directly so if `forum-wm` crashes (`EOF`) or deadlocks (`SIGSTOP`/missed heartbeat) or the seat locks, `moderamend` immediately revokes the `FocusLease`.
     - Every kernel and daemon override (`cdevpriv` leases on `/dev/laminar-ctl`, `atrium-gpu-amd` clock-floor lease, `jaild` transient `rctl` and `dummynet(4)` overrides, `frescod` `KEEP_SCREEN_ON`/GPU overrides, `choragusd`, `praecod`) is bound **both** to live socket/fd lifetime (`EOF`/`cdevpriv` dtor) **and** a **`5–10 s` refreshable lease TTL** — so even if `moderamend` deadlocks (`SIGSTOP`) with all fds still open, every subsystem independently expires and reverts to baseline within `<= 10 s` (and `< 100 ms` on `SIGKILL`).

---

## 3. Five-Tier Priority Hierarchy (Protecting the System Control Plane)

Key subsystems (`jaild`, `portcullisd`, `ostiarius`, `dispensatord`, `arcad`, `vinculumd`, etc.) **must never be starved** during gameplay. Even while playing, the user and the game actively rely on the control plane to spawn child `[[workers]]`, hotplug USB/Bluetooth controllers, open Scrinium file/save pickers, handle lock-screen transitions, and clean up crashed jails.

Because Tier S1 control-plane daemons are event-driven and sleep ~99.9% of the time, placing **Tier S1 strictly above Tier U0** in WFQ weight costs the game virtually zero throughput while guaranteeing `< 5 ms` control-plane wakeup latency even under a 16-thread game worker flood:

| Tier | Who Is In It | CPU (Laminar) | GPU / Memory / I/O / Network |
|---|---|---|---|
| **S0 · Media & Input Deadlines** | `lyrad` (2.7–5.3 ms), `frescod` critical path, sponsored game A/V threads | Declared real-deadline lane (`U_lane <= 0.75`, guaranteeing `>= 25%` non-lane CPU floor) | Compositor final pass = MES `CRITICAL` |
| **S1 · System Control Plane (NEVER Deprioritized)** | Prison 0 (host) + core `services.d` daemons: **`jaild`, `portcullisd`, `ostiarius`, `castellumd`, `dispensatord`, `arcad`, `sigillumd`, `atrium-net`, `aura-*`, `cryptad`, `vinculumd`, `choragusd`, `curiad`, `praecod`, `memoryd`, `memfed`, `scriniumd`, `tabulad`, `tactusd`, `forum-wm`, `moderamend`** | WFQ weight **`8192`** (strictly above U0); exempt from background core-fencing and SMT shielding; in-kernel refusal against lowering S1 | **Completely exempt** from Game Mode RCTL memory/I/O throttles and `dummynet(4)` bulk shaping |
| **U0 · Active Game Jail** | Focused game jail + its child `[[workers]]` + its Fresco-3D render worker (keyed by `(jail_name, jail_gen)`) | WFQ weight **`4096`** + soft P-core / primary-CCD bias | GPU MES `HIGH`, protected VRAM/RAM floor, low-latency `dummynet(4)` queue |
| **U1 · Active Companions** | Same-owner jails with an active Choragus audio stream (voice chat, music), visible non-occluded 2nd-monitor apps, and Curia user-pinned companions | WFQ weight **`1024`** (normal); active audio stays in `lyrad` deadline lane | GPU MES `NORMAL`; exempt from aggressive bulk shaping |
| **U2 · Background User Jails & Batch Workers** | Unfocused owner apps (`Navigator`, `atrium-mail`), `Stoa` builds, `fabrica`, `[background.resident]` apps, `opifexd` unattended batch workers, Tessera scrub | WFQ weight **`64`** (`64:1` vs. U0, bounded floor `>= 16`); soft E-core / housekeeping bias | GPU MES `LOW` + CWSR (`SUSPEND` if occluded); `memfed` freeze-not-kill cap; `jaild` transient RCTL I/O cap; `dummynet(4)` bulk pipe |

- Explicit heavy background *batch* workers (`opifexd` unattended catalog sync, delta fetches, AOT/source rebuilds; Tessera background GC/scrub) are separated from S1 control daemons and defer or drop to Tier U2 while a lease is active.

---

## 4. CPU & Laminar Generic Primitives (`sched_laminar.c`)

Currently (`atrium-scheduler-federation.md` §1.1), `frescod` sponsors only a client's declared frame thread (`frescod/src/laminar.rs`). A game's worker pool (physics, culling, AI, asset decompression, Peregrinus/Vaahana JIT threads) has bursty, variable work without fixed `(Q, T)` and therefore sits in undeclared WFQ — where it shares cores and slices equally (`p99 ≈ 2.8–15.4 ms`) with background `rustc` builds or Navigator tabs.

Game Mode closes this gap with **four generic, sysctl-gated Laminar mechanisms** (clean-room BSD-licensed, no game awareness in the kernel):

### 4.1 Per-Jail WFQ Weight & Lag-Gated Wake Preemption

- **Per-jail weight (`LAMIOC_SET_JAIL_WEIGHT`, `pr_laminar_weight`):**
  - Range `[16, 8192]`, default `1024`. Keyed by `(jail_name, jail_gen)` and bound to a `cdevpriv` lease + `5–10 s` TTL on `/dev/laminar-ctl`, so fd close or TTL expiry automatically restores `1024`. Kernel refuses `jid == 0` and Tier S1 jails from being lowered.
  - Effective thread weight = `thread_nice_weight * prison_weight / 1024`.
  - Tier S1 (`8192`) > Tier U0 (`4096`) > Tier U1 (`1024`) > Tier U2 (`64`) gives game workers a `64:1` share over background jobs while keeping control-plane daemons (`S1`) fastest and background work (`U2`) strictly non-zero and work-conserving.
- **Lag-gated high-over-low wake preemption (no dependency on deferred Phase P5 `modulate-L`):**
  - Phase P5 (`modulate-L` on CPU) is currently deferred ([`atrium-scheduler-implementation-plan.md`](atrium-scheduler-implementation-plan.md#L155)). Instead, Laminar uses a **lag-gated** wake-preemption rule in the WFQ tier:
  - When a thread wakes on a CPU whose incumbent belongs to a jail with `<= 1/4` the waker's `pr_laminar_weight` (e.g., S1 or U0 waking against U2), it immediately preempts the U2 incumbent **only if** the waker has eligible virtual lag (`v_waker < v_incumbent`, using Laminar's existing bounded-lag clamp) **and** has not exceeded a per-window preemption burst cap (preventing a futex/condvar spin-waking U0 pool from livelocking U2 or starving turnstile PI holders).

### 4.2 Soft Core Partitioning & SMT Anti-Colocation (Not Hard `cpuset`)

- Hard `cpuset` pinning wastes cores during light gameplay or pause menus. Instead, Laminar accepts a per-jail **placement bias** (`LAMIOC_SET_JAIL_CPUBIAS`, `pr_laminar_cpubias`: `Default | PreferPerformance | PreferHousekeeping`, `cdevpriv` + TTL scoped) inside its existing RLC placement cost function:
  - **Hybrid CPUs (P+E cores) or multi-CCD / `>= 6`-core CPUs:** Tier U2 (`PreferHousekeeping`) receives a placement cost penalty for running on P-cores / the game's active L3 domain, steering background compiles and daemons onto E-cores or 1–2 designated housekeeping cores.
  - **SMT anti-colocation:** penalize placing a Tier U2 thread on the SMT sibling of a CPU currently running a Tier S0, S1, or U0 thread.
  - **Work-conserving spill:** if all housekeeping cores are saturated and game cores are idle, background work still runs there and yields via §4.1 when the game wakes.

### 4.3 Declared Deadline Lane Refinements & Input Path

- **Live period updates (`LAMIOC_UPDATE_FOR`):** Allows `frescod` to update `(Q, T, anchor_ns)` in place when VRR cadence or display mode changes, avoiding withdraw/re-admit gaps.
- **Audio/Video admission isolation (single audio-preferred CPU + capacity scaling):**
  - `lyrad` (`2.7–5.3 ms`) and `frescod` (`8.3–16.7 ms`) share `U_lane <= 0.75`. Reserving `0.20` on *every* CPU would shrink frame-thread capacity on 1–2 CPU VMs, and capacity-blind `U_lane` on ARM big.LITTLE could strand `lyrad` on a LITTLE core.
  - **Rule:** When `ncpu >= 2`, Laminar designates **one audio-preferred performance CPU** where `0.20` of `U_lane` is reserved exclusively for short-period (`T <= 10 ms`) reservations (migrating non-audio frame entities off that CPU at replenishment if audio arrives); frame threads admit across the remaining CPUs with full `0.75` `U_lane`. On `ncpu == 1`, audio and frame share `U_lane` directly under EDF (shorter audio period wins). On heterogeneous big.LITTLE CPUs, `U_lane` utilization is scaled by core capacity so `lyrad` never lands on a LITTLE core unable to meet `Q`.
- **Graceful CBS overrun fallback:** If a game's sponsored frame thread overruns `Q`, CBS demotes it for the remainder of the period to WFQ — where its Tier U0 `4096` weight still beats Tier U2 (`64`) by `64:1`, preserving `lyrad` and `frescod` stability.
- **Input path (`tactusd` + `frescod`):** `tactusd` has no periodic hardware clock and does not hold `deadline_broker` (per [`atrium-scheduler-federation.md`](atrium-scheduler-federation.md#L119-L121), deadlines are never inferred). `tactusd` sits in **Tier S1 (`weight = 8192`)** with lag-gated wake preemption (§4.1), while `frescod`'s input-dispatch leg can sponsor/adopt display-anchored deadlines when needed — keeping mouse/gamepad-to-app wake latency `< 1 ms` without violating the deadline-lane admission rule.

### 4.4 Per-Session Power Posture & `water_fill` Federation

- Implements the deferred per-session posture override from [`atrium-power-posture.md`](atrium-power-posture.md) §9 **without** mutating the baseline **`kern.sched.power_policy`** scalar sysctl ([`memoryd/src/main.rs`](../../memoryd/src/main.rs#L91)) directly:
  - **Overlay lease (`LAMIOC_POSTURE_LEASE`):** `moderamend` acquires a `cdevpriv`-scoped posture lease (with `5–10 s` TTL) on `/dev/laminar-ctl` requesting `Game` posture (`9` on `0..10`), layered above `kern.sched.power_policy`.
  - **Battery Saver safety guard (H1):** If the user explicitly set Battery Saver (`kern.sched.power_policy <= 2`) or DC critical-battery policy applies, **automatic** fullscreen Game Mode refuses to boost posture above the battery cap (only an explicit manual `Super+G` / Curia override may elevate posture, still hard-clamped by `kern.sched.energy_cap_mw`).
  - **Read-only effective posture:** Kernel exposes read-only `kern.sched.effective_power_policy` so `memoryd` and telemetry observe the exact active posture without diverging from CPU/GPU/Display.
  - **Automatic revert:** Closing the `/dev/laminar-ctl` fd (e.g., `SIGKILL` of `moderamend`) or TTL expiry immediately drops the posture lease so the next federation tick restores `kern.sched.power_policy` across CPU, GPU, and Display.
  - **Work-conserving watt split:** Because `water_fill` ([`atrium-scheduler-federation.md`](atrium-scheduler-federation.md) §4) is work-conserving under `kern.sched.energy_cap_mw`, unused GPU watts on CPU-heavy games automatically flow to the CPU, and vice versa on GPU-bound games.

---

## 5. Coupled Audio + Video Pipeline (`frescod` + `choragusd`/`lyrad` + `[[workers]]`)

In games, audio and video move in lockstep (interactive sound cues, cutscene A/V sync, voice chat alongside gameplay). Both [`frescod/src/laminar.rs`](../../frescod/src/laminar.rs) and [`lyra/src/lane.rs`](../../lyra/src/lane.rs) already share the `/dev/laminar` broker ABI (`LAMIOC_SPONSOR_FOR`, `LAMIOC_ADOPT`). One `FocusLease` coordinates both together — strictly through **`choragusd`** for audio (never direct `moderamend -> lyrad`, matching [`lyra/src/server.rs`](../../lyra/src/server.rs#L3-L6)):

1. **Synchronized A/V lease without `/dev/dsp` reopen glitches:**
   - `frescod` enables low-latency vblank pacing, direct scanout (§7), and `HIGH` GPU queue priority for the game's UID.
   - `lyrad` opens `/dev/dsp` with a single device-global OSS fragment buffer ([`lyra/src/oss.rs`](../../lyra/src/oss.rs#L201-L228)), and FreeBSD `SNDCTL_DSP_SETFRAGMENT` cannot be changed mid-stream without closing/reopening `/dev/dsp` (which would cause audible pops/dropouts across all active streams including voice chat). Therefore, `lyrad` keeps its deadline-sponsored OSS feed at a steady low-latency depth (proven at `5.3 ms` with `0` underruns in [`atrium-scheduler-results.md`](atrium-scheduler-results.md#L48-L55)) while **`choragusd`** dynamically switches only **per-stream client ring fill targets** (tightening the game's client mix-ahead without touching `/dev/dsp`), protects the stream from accidental background ducking, and preserves spatial/HRTF output.
2. **Bluetooth & USB audio transport protection:**
   - `vinculumd` / `vinculum-audio` ([`bluetooth.md`](bluetooth.md)) and USB isochronous audio helpers stay in **Tier S1** so wireless A2DP/LE-Audio headsets and USB DACs do not underrun or drift under game CPU load.
3. **Child `[[workers]]` & cutscene decoder inheritance:**
   - In-game FMV/cutscene decoders (`Hospes` per [`hospes.md`](hospes.md) or hardware decode queues) and physics/streaming workers run in `worker_jails[]`. `FocusLease` propagates Tier U0 weights, GPU priority, and memory protection to all `worker_jails[]`, preventing cutscene hitches and lip-sync drift.
   - *Peregrinus note:* Foreign apps routing audio through `vaahana-audio -> peregrinus-bridge -> choragus/lyra` (Peregrinus Track E, [`peregrinus.md`](peregrinus.md)) will use the same `choragusd` low-latency ring target and `LAMIOC_ADOPT` hop once wired.
4. **Companion audio preservation:**
   - `choragusd` reports same-`owner` active playback/capture UIDs (e.g., voice chat, music) to `moderamend`, keeping them in **Tier U1** (`weight = 1024`) with deadline-sponsored audio in `lyrad`.

---

## 6. GPU Arbitration, Preemption & Demand-Adaptive Power (`atrium-gpu-amd` + `frescod` + `aqueduct-gpu-host`)

On R9700 silicon today ([`gpu-arbitration.md`](gpu-arbitration.md) §2), all MES user queues run at `NORMAL` priority with a 10 ms process quantum, `uqueue.rs` rejects `a.priority != 0` with `EINVAL` ([`atrium-gpu-amd/rs/uqueue.rs`](../../atrium-gpu-amd/rs/uqueue.rs#L194)), `SCHED` returns `EOPNOTSUPP`, and CWSR is unconfigured. Closing **Gaps 1–5, 7, and 8** of [`gpu-arbitration.md`](gpu-arbitration.md) §4 is essential for Game Mode.

### 6.1 Four-Tier MES Priorities, Dynamic `SCHED` & Context Isolation (Gaps 1, 2, 4, 7, 8)

- Wire `ATRIUM_GPU_IOC_SCHED` (`SET_PRIORITY`, `SET_WEIGHT`, `DEADLINE_WINDOW`) in [`atrium-gpu-amd/mes12.c`](../../atrium-gpu-amd/mes12.c) and `uqueue.rs`, and confirm/enforce the per-queue in-flight submit cap on silicon MES queues (**Gap 8**).
- Note on devfs control visibility: `etc/atrium.devfs.rules` (`atrium_display=23`) currently unhides `/dev/atrium-gpu0` and `/dev/atrium-display0` for `frescod` (not `atrium-gpu0ctl`). Phase 3 exposes `ATRIUM_GPU_IOC_SCHED` and the `cdevpriv` responsiveness lease either via a scoped control node unhidden in `atrium_display=23` (preferred, matching [`atrium-gpu-abi-v2.md`](atrium-gpu-abi-v2.md) §4.1 control/client split) or broker-capability-checked on `/dev/atrium-gpu0`.
- Add a shared `uid -> QueueHandles` registry inside `frescod/src/gpu_app.rs` (currently it only tracks per-UID context *counts*) so `frescod` can dynamically apply `ATRIUM_GPU_IOC_SCHED` to live app contexts on `FocusLease` acquire/release.
- Enforce **Gap 7** ([`gpu-arbitration.md`](gpu-arbitration.md#L70-L76)): `frescod` renders each app's scene-graph work inside that app's own GPU context/priority (`U0`/`U1`/`U2`), reserving `CRITICAL` strictly for `frescod`'s final composite pass so background UI can never inherit top priority.

| GPU Queue Tier | Owner | MES Priority & Quantum | Preemptible By |
|---|---|---|---|
| **Tier 3 (`CRITICAL`)** | `frescod` final composite / cursor queue | Highest / Realtime | None |
| **Tier 2 (`HIGH`)** | Active Game Mode jail (`U0`) 3D, compute, and video-decode queues | High, generous quantum (16–20 ms) | Tier 3 only |
| **Tier 1 (`NORMAL`)** | Visible non-game interactive apps (`U1`, e.g., 2nd-monitor video/UI) | Normal (10 ms) | Tier 2, Tier 3 |
| **Tier 0 (`LOW`)** | Deprioritized / occluded background GPU clients (`U2`) | Low, short quantum (1–2 ms) + `MES SUSPEND` when occluded | Tier 1, Tier 2, Tier 3 |

### 6.2 Wave-Boundary Preemption (CWSR — Gap 3)

- Enable per-queue CWSR save areas in VRAM (charged to the owning jail's VRAM quota per [`atrium-gpu-scheduler.md`](atrium-gpu-scheduler.md) §4) for `LOW` and `NORMAL` queues.
- Guarantees that a long-running background shader or compute dispatch yields to the game's `HIGH` queue at a wavefront boundary within ~1 ms rather than blocking the CU array for 10–50 ms.

### 6.3 VRAM Floor Protection & Proactive Background Eviction (Gap 5)

- When Game Mode is active and VRAM pressure rises, `frescod` / `atrium-gpu-amd` prioritizes evicting occluded `LOW` (`Tier U2`) contexts first (`MES SUSPEND` -> migrate non-pinned VRAM BOs to GTT -> `RESUME` only when visible/needed) before `Tier U0` game allocations spill to GTT across PCIe.
- Visible non-game desktop chrome (`forum-bar`, background widgets) stays either occlusion-gated or routed to the **Tier-2 CPU renderer** (`aqueduct-gpu-host`) on a housekeeping core ([`energy-policy.md`](energy-policy.md)) so desktop UI never wakes or contends with the game's GPU queues.

### 6.4 Driver-Internal Demand-Adaptive SMU Clocks (Fail-Closed, No Coupled Loop)

Two codebase invariants govern GPU clocks:
- [`atrium-gpu-amd/smu.c`](../../atrium-gpu-amd/smu.c#L1615-L1685) persists `si->cfg_soft_min_*_mhz` across hold releases, and [`atrium-gpu-amd/si_client.c`](../../atrium-gpu-amd/si_client.c#L46-L48) holds `amd_si_gfx_hold` for the **entire lifetime of every open VM** (not per submission) — so writing `PRIV_DRIVER` sysctls from userspace would stick forever on `SIGKILL` or hung VMs, and feeding `frame_stats`/SMU telemetry back across userspace violates [`gpu-power-management.md`](gpu-power-management.md) §A3.8 and [`energy-policy.md`](energy-policy.md).
- [`atrium-power-posture.md`](atrium-power-posture.md) §6 Invariant #2 mandates a single controller per device (`actuate_fn(grant, posture)`).

**Design:**
1. **`cdevpriv` GPU responsiveness lease + submission-activity tracking (inside `atrium-gpu-amd`):**
   - `frescod` (via the scoped control node unhidden in `atrium_display=23` or broker-gated `/dev/atrium-gpu0`) holds a `cdevpriv`-scoped GPU responsiveness lease (with `5–10 s` TTL) for `U0` without touching persistent `cfg_soft_min_*_mhz` sysctls.
   - Inside `atrium-gpu-amd`, active clock-floor and `DisallowGfxOff` gating are driven strictly by **active/recent queue submission fences** (with a `~2 s` submission-inactivity timer), decoupled from open-VM `gfx_holds` — so an idle `frescod` VM or a **hung game** drops clocks and enters `GfxOff` within `<= 2 s`.
2. **Demand-adaptive inside `actuate_fn(grant, posture)` (reconciled with Game posture `9`):**
   - **Light GPU demand** (driver-local submission duty/busy low, e.g., 2D game, menu, CPU-bound simulation): keep `soft_min_gfx_mhz`/`soft_min_uclk_mhz` at firmware minimum while using **`COMPUTE (0x20)` workload mask** (do **not** OR `FULL_SCREEN_3D (0x02)` on RDNA4 SMU 14.0.x, per empirical A/B regression in [`gpu-power-management.md`](gpu-power-management.md#L206)) + **deadline-aware pre-wake** ([`atrium-power-posture.md`](atrium-power-posture.md) §4).
   - **Demanding GPU load** (driver-local submission busy/queue depth sustained above threshold): step up a bounded `SetSoftMinByFreq` floor (`GFXCLK`/`UCLK`/`SOCCLK`/`FCLK` strictly within `[min_mhz, max_mhz]`) and hold `DisallowGfxOff` while submissions remain active; smoothly relax after `1–2 s` of light demand or idle pause.
3. **Thermal & power ceiling always wins:** On `hotspot_c >= SI_HOT_C`, PPT throttling, or binding `energy_cap_mw`, `atrium-gpu-amd` unconditionally drops soft-min floors back to firmware `min_mhz` and restores `DEFAULT` workload mask ([`gpu-power-management.md`](gpu-power-management.md) §A3/§B1).
4. **Work-conserving GPU sharing:** If a 2D game uses 10% of the GPU per frame, visible Tier U1 work (e.g., video on Monitor 1) uses the remaining 90% and preempts cleanly via CWSR on each game submit. Only fully occluded Tier U2 surfaces are suspended.

---

## 7. Display, Direct Scanout, VRR, Multi-Monitor & Peregrinus Path

1. **Fullscreen Direct Scanout (today vs. planned surfaces):**
   - *Current `frescod` path:* `OP_WM_SET_RENDERING` and F6 contexts ([`gpu-app-path-f6.md`](gpu-app-path-f6.md)). *Planned surfaces:* `ExternalSurface` / `SURFACE_FRAME_REQ` ([`fresco-surfaces.md`](fresco-surfaces.md)), `input.pointer_lock` ([`fresco-capabilities.md`](fresco-capabilities.md)), and `KEEP_SCREEN_ON` ([`godot-pergola-port.md`](godot-pergola-port.md)).
   - When the game presents an opaque fullscreen swapchain BO (`ExternalSurface` or F6) in a scanout-compatible format with no composited UI above it, `frescod` hands the `bo_fd` directly to `/dev/atrium-display0` atomic commit — cutting the compositor GPU pass and one frame of latency, with transparent fallback to compositing on allowed overlays.
2. **VRR & No-Modeset Invariant:**
   - `COMMIT_VRR` ([`atrium-display-architecture.md`](atrium-display-architecture.md) §7.3; [`frescod/src/heads.rs`](../../frescod/src/heads.rs#L463-L466)) requires a `MODESET` and is already enabled by default (`FRESCOD_VRR != 0`). Game Mode **must never** trigger a `MODESET` on lease acquire/release (avoiding black-screen blanks and `COMMIT_MULTI` conflicts). It only inhibits PSR via posture/display lease while VRR remains active.
3. **Multi-Monitor Rules:**
   - **Per-monitor occlusion render-gating:** `forum-wm` / `frescod` gates rendering **per output** (`OP_WM_SET_RENDERING`), so windows occluded on Monitor 0 stop rendering while visible Tier U1 windows on Monitor 1 (voice chat, OBS, video) stay live.
   - **Per-output scanout & HUD placement:** Primary-plane direct scanout applies to `output_id` (the game's monitor) even when Monitor 1 uses composited/Tier-2 output ([`atrium-display-architecture.md`](atrium-display-architecture.md#L325-L326)). Forum `WmRole::Hud` pills and allowed Tier 1/2 toasts target `output_id` (extending `mons.first()` pinning in [`forum-wm/src/lib.rs`](../../forum-wm/src/lib.rs#L1090)).
4. **Peregrinus Zero-Copy Path ([`peregrinus.md`](peregrinus.md) §3.1):**
   - Prioritize `OP_SLOT_SET_SHM` (double/triple-buffered sealed `memfd` slots with `EV_SLOT_RELEASED`) for Peregrinus GUI/game surfaces, avoiding per-frame `upload_blob` copies and 16 MiB chunking, followed by gated F6/Vulkan forwarding in Peregrinus Phase 3.

---

## 8. Memory, Storage I/O & Maintenance Deferral

1. **Memory Protection & Phase 1 Prerequisites (`jaild` + `memfed` + `memoryd`):**
   - *Actual codebase baseline:* [`memfed/src/main.rs`](../../memfed/src/main.rs#L177-L195) is currently a static-argv CLI poller (jailed `memfed` calls `portcullisd -> jaild` `SetRctlRequest`, [`jaild/src/protocol.rs`](../../portcullis/jaild/src/protocol.rs#L857-L861)), `/dev/pressure` caps at `PRESSURE_MAX_JAILS = 16` without slot reclamation (`memfed/src/main.rs:99`), and [`memoryd/src/main.rs`](../../memoryd/src/main.rs#L12-L16) reads a static file and reacts only to global PSI (`SIGINFO` advisory trim only; FreeBSD has no per-jail proactive zram push syscall).
   - *Phase 1 prerequisites:* (a) reclaim exited jail slots and raise/remove the 16-jail cap in `/dev/pressure`, and (b) add an authenticated IPC endpoint on `memfed` accepting `moderamend` tier weight/floor updates.
   - *Behavior on `FocusLease` acquire:* `memfed` raises Tier U0 (`(jail_name, jail_gen)` + `worker_jails[]`) lifecycle weight/protected floor (`min`) and sets Tier U2 freeze-not-kill `memoryuse` caps via `jaild`. `memoryd` learns active lease entry and Tier U0 `(jail_name, jail_gen)` exemption by subscribing to `moderamend-status.sock` (or receiving them from `memfed`'s IPC) rather than relying on its static config file; if free RAM at lease entry is below watermark (`< 15%` or `< 1 GiB`), `memoryd` may issue **one** advisory `SIGINFO` cooperative trim to opt-in Tier U2 apps up front while leaving Tier U0 exempt unless physical OOM threatens.
2. **Background Storage I/O Throttling via `jaild` (Never Wipe Manifest Ceilings):**
   - FreeBSD `rctl(4)` rules have **no tags** (`subject:id:resource:action=amount`). Removing `rctl -r jail:<name>:writebps` blindly would **delete permanent `[resources]` manifest ceilings** ([`portcullis/jaild/src/server.rs`](../../portcullis/jaild/src/server.rs#L519-L521)).
   - **Rule:** `jaild` remains the sole `rctl` actuator (`moderamend` and `memfed` never invoke `rctl` directly). `jaild` tracks immutable manifest `[resources]` ceilings (extending its stored ceilings with static I/O fields) separately from a transient **`gamemode_rctl_overrides`** table (keyed by `(jail_name, jail_gen)` with a `5–10 s` heartbeat TTL).
   - Applying a Game Mode I/O cap (`readbps`, `writebps`, `readiops`, `writeiops`) to Tier U2 sets `min(manifest_ceiling, gamemode_cap)`. On lease end, `moderamend` `EOF`, TTL expiry, or `jaild` startup, `jaild` **restores the stored manifest ceiling** (never deleting permanent rules). Extend `jaild`'s `SetRctlRequest` to allow transient Tier U2 I/O/CPU tightening on build jails (`fabrica`) while preserving their manifest ceilings.
3. **Cooperative Maintenance Deferral (No Flag Files, Bounded Max Deferral):**
   - `opifexd` unattended sync/delta/AOT rebuilds ([`opifex.md`](opifex.md)), Tessera background GC/scrub, and `atrium-mail` periodic fetch query `/var/run/atrium/moderamen-status/moderamend-status.sock` (`EOF` / `ECONNREFUSED` = inactive, fail-open). Security/critical updates enforce a hard **`24 h` max deferral cap** so a permanently open game cannot block security patching indefinitely.

---

## 9. Input, Network QoS & Notifications (`Tactus`, `jaild`/`pf`/`dummynet`, `Praeco`)

### 9.1 Input (`tactusd` + `frescod`)

- `tactusd` runs in **Tier S1 (`weight = 8192`)** with lag-gated wake preemption (§4.1, §4.3); `frescod`'s input-dispatch leg optionally sponsors/adopts display-anchored deadlines.
- Supports `OP_PAD_CLAIM` gamepad routing and planned `input.pointer_lock` ([`atrium-input.md`](atrium-input.md)).
- `KEEP_SCREEN_ON` ([`godot-pergola-port.md`](godot-pergola-port.md)) is held as a socket/TTL-scoped lease on `moderamend -> frescod` (plus `forum-wm` `EOF`), automatically reverting idle blanking on crash or hang. Suppresses shell hot-corners/edge-swipes while reserving unconditional WM escape chords (`Super+G`, `Super+Tab`, lock).

### 9.2 Network QoS (`jaild` + `pf` + `dummynet(4)`)

- [`etc/atrium.pf`](../../etc/atrium.pf#L44-L49) evaluates `anchor "atrium/*"` alphabetically, and each app anchor (`atrium/app-*`) uses `quick` rules (`atrium-net` handles network status, [`atrium-net/atrium-net/src/main.rs`](../../atrium-net/atrium-net/src/main.rs), while `jaild` owns `pf` anchors). Placing a separate `atrium/gamemode` sub-anchor after `atrium/app-*` would be dead code, and placing it before `atrium/*` with `pass quick` would **bypass every jail's firewall allowlist**. Furthermore, FreeBSD `fq_codel` lives in **`dummynet(4)`** (`dnpipe`/`dnqueue`), not `pf` sub-anchors.
- **Design:** `jaild` (sole `pf` owner) attaches FreeBSD **`dummynet(4)`** (`dnpipe` / `dnqueue` with `fq_codel`) directly inside each jail's **existing** `atrium/<jail>` anchor rules — strictly preserving every per-jail `outbound`/peer firewall rule — giving Tier U0 low-latency priority queueing and soft-capping Tier U2 bulk bandwidth while leaving Tier S1 and Tier U1 (voice chat) unthrottled.
- Bound to `moderamend`'s socket `EOF`, a **`5 s` heartbeat TTL**, and `jaild` startup cleanup: on any of these, `jaild` flushes/unthrottles the transient `dummynet` pipes and restores baseline `atrium/<jail>` anchor rules.

### 9.3 Notifications (`praecod` + `forum-shelf`) — Three-Tier Policy

Game Mode **must not** block notifications blindly and **must not** let untrusted apps self-declare "urgent" to break through. In [`praeco/src/lib.rs`](../../praeco/src/lib.rs#L413-L441), `Shared::add` currently broadcasts `op::POST`/`POST_ACTIONS` without checking `quiet.rs`, while `quiet_override` in [`praeco/src/reminders.rs`](../../praeco/src/reminders.rs#L116) *replaces* `PRAECO_QUIET_POLICY` (and `POST_REMINDER*` returns `status::QUIET` and drops live reminders rather than queuing them). Meanwhile, `PRAECO_SYSTEM_POSTERS` ([`praeco/src/bin/praecod.rs`](../../praeco/src/bin/praecod.rs#L25-L59)) maps system posters (`0:Updates` for `opifexd`, battery, thermal) to `SYSTEM_USER = "*"` with no urgency split.

| Notification Tier | Source & Condition | Behavior During Game Mode |
|---|---|---|
| **1 · Critical System Alerts (Unconditionally Allowed in `praecod`)** | `user == SYSTEM_USER && urgency == HIGH` (battery critical `< 5%`, thermal/PPT emergency, controller disconnect/low battery, GPU reset, security/auth prompts). `0:Updates` / non-critical system notices use `NORMAL`/`LOW`. | **Delivered immediately.** Enforced directly inside `praecod` so neither untrusted apps nor a compromised `moderamend` can suppress critical alerts. |
| **2 · User-Allowlisted Exceptions (Opt-in)** | Active-`owner` apps or categories explicitly allowlisted in Curia › Game Mode (default: Alarms / Incoming Calls only; messaging/calendar opt-in) | **Delivered immediately** (optional *chime-only / no visual overlay* setting keeps direct scanout untouched; **`op::RAISE` focus-raise is blocked** on chime-only Tier 2 alerts). |
| **3 · Everything Else (Deferred, Never Lost)** | All other active-`owner` `POST`/`POST_ACTIONS` notifications & `NORMAL`/`LOW` system notices | **Held silently** in Praeco with chime suppressed; a bounded per-`owner` **`deferred_summary`** buffer in `praecod` surfaces a quiet shelf summary on lease release. |

- **Calendar reminders (`POST_REMINDER*`):** Because `reminders.rs` separates live reminders from notification history, `POST_REMINDER*` returns `status::QUIET` during Game Mode by default (retained in Calendar's own private review per `reminders.rs` contract) unless the user opts Calendar/Reminders into Tier 2 in Curia.
- **Additive, per-`owner` lease overlay & `SUBSCRIBE` replay hygiene (`praeco/src/lib.rs`):**
  - Add `game_mode_leases: HashMap<String, GameModeHold>` (keyed by `owner`, with `5–10 s` TTL + socket `EOF`) inside `praeco/src/lib.rs` (`Shared::add` and `reminders.rs`), **ORed** with (never replacing) `PRAECO_QUIET_POLICY` so an existing persona DND can never be un-muted.
  - While `game_mode_leases` is active for `owner`, deferred Tier 3 posts are held out of `st.history` `SUBSCRIBE` replay (preventing an immediate toast burst on reconnect), honor `op::WITHDRAW` while deferred, and move cleanly into `st.history` / `deferred_summary` on lease release.
- **Presentation & direct-scanout preservation:** Allowed Tier 1/2 toasts draw on Forum's non-focusable `hud` layer on `output_id` (zero focus/`pointer_lock` steal), using a hardware DCN overlay plane where available ([`atrium-display-architecture.md`](atrium-display-architecture.md) §7.1) or brief ~4 s composite fallback.

---

## 10. User Experience, Curia Settings & Stutter-Attribution Observability

- **Forum HUD Pill:** A brief (~2 s), non-focusable pill on `output_id` on activation/deactivation (`"Game Mode active · Super+G"`).
- **Curia Settings (`curia`):**
  - **Curia › Game Mode:** Auto-activate on fullscreen games (default on), Notification breakthrough allowlist (Calls/Alarms default; per-app opt-in; visual vs. chime-only), background I/O & network shaping toggles, optional lightweight performance HUD toggle.
  - **Curia › Apps (per-app):**
    - `Game Mode`: `Auto` (default) | `Always` | `Never` (and consent confirmation on `[app] category = "game"`).
    - `Keep responsive during Game Mode`: opt-in Tier U1 companion toggle (e.g., for OBS/recorders, chat overlays).
- **Stutter-Attribution Telemetry (`frame_stats` + `atrium-inspect`):**
  - Lightweight optional overlay and CLI dump combining [`frescod/src/frame_stats.rs`](../../frescod/src/frame_stats.rs) (frame-time p50/p95/p99.9, missed vblanks), Laminar `LAMIOC_STATS` (deadline misses & CBS overruns), `kern.pressure.memory`, read-only `dev.atrium_gpu_amd_pci.N.power.*` (`gfx_busy_pct`, `gfx_mhz`, `throttle`), `kern.sched.effective_power_policy`, and RCTL I/O waits.
  - Explicitly distinguishes **preventable contention** (CPU runqueue wait, GPU preemption wait, memory reclaim, I/O wait) from **GPU-bound workload saturation** (`gfx_busy_pct ~ 100%` with zero preemption/reclaim stalls).

---

## 11. Security & Fail-Closed Recovery Matrix

### Threat Mitigations

| Threat | Mitigation |
|---|---|
| **Unprivileged app or background Person B spoofs `FocusLease` on `moderamend`** | `moderamend-wm.sock` mounted only in `forum-wm`; `getpeereid` + `AppRegistry::is_session()` + `org.atrium.forum-wm` + unlocked `ACTIVE_SESSION` check; `forum-wm` passes only `focused_uid` while `moderamend` resolves `(owner, persona, jail_name, jail_gen, worker_jails[])` and same-`owner` `companion_uids[]` authoritatively. |
| **JID reuse TOCTOU or Tier S1 / Prison 0 starvation** | Leases/overrides key on immutable `(jail_name, jail_gen)`, never bare integer `jid`; kernel `/dev/laminar-ctl` refuses `jid == 0` and Tier S1 jails; `S1 = 8192 > U0 = 4096`, `U_lane <= 0.75`, and `U2 = 64 >= 16`. |
| **Hostile app games `[app] category = "game"` or triggers stacked fullscreen** | Auto-trigger requires true `zoomed`/`full_screen_on` (not stacked layout) **plus** user consent/Curia grant or active GPU+input (`OP_PAD_CLAIM`/`pointer_lock`); manifest hint alone grants nothing. |
| **Hostile game spoofs critical alert or compromised `moderamend` silences alerts** | `praecod` authenticates `SYSTEM_USER` via `LOCAL_PEERCRED` and **unconditionally** passes `SYSTEM_USER && urgency == HIGH` regardless of Game Mode state; untrusted apps cannot spoof `SYSTEM_USER`. |
| **Hostile background app bypasses `pf` via `gamemode` rules or wipes manifest `rctl`** | `jaild` attaches `dummynet(4)` strictly inside each jail's existing `atrium/<jail>` anchor (zero firewall bypass) and layers `gamemode_rctl_overrides` over stored manifest ceilings (revert restores baseline ceiling, never deleting `[resources]`). |
| **Hostile background app hogs GPU / VRAM / RAM / NVMe** | `frescod` isolates per-app scene rendering (`Gap 7`) and sets `MES LOW` + CWSR + in-flight cap (`Gap 8`); `memfed` applies freeze-not-kill `memoryuse` cap; `jaild` caps Tier U2 RCTL I/O. |

### Fail-Closed Crash & Live-Hang Recovery Matrix

| Failure Mode | Automatic Recovery Path | Maximum Revert Latency |
|---|---|---|
| **Game crashes (`kill -9`, segfault, GPU fault)** | Fresco socket & GPU context close -> `frescod` withdraws `/dev/laminar` sponsorship (`client_gone`), tears down GPU VM, releases `KEEP_SCREEN_ON`, notifies `forum-wm` -> `forum-wm` revokes `WmLeaseRequest`. | Immediate (`< 50 ms`) |
| **Game hangs (`SIGSTOP` / deadlock, VM open)** | GPU submissions stop -> `atrium-gpu-amd` submission-activity timer releases `DisallowGfxOff` and soft-min floor independently of open-VM `gfx_holds`; `forum-wm` (`Super+G` / `Super+Tab`) remains in Tier S1/S0 and kills/exits immediately. | `<= 2 s` (GPU clocks) / instant on `Super+G` |
| **`forum-wm` crashes OR hangs (`SIGSTOP`) / seat locks** | Socket `EOF`, missed `2–3 s` heartbeat, or direct Ostiarius `ACTIVE_SESSION` lock event -> `moderamend` revokes active `FocusLease` and reverts all subsystems. | `< 50 ms` (crash/lock) / `<= 3 s` (hang) |
| **`moderamend` crashes (`kill -9`) OR hangs (`SIGSTOP`)** | On crash: kernel `cdevpriv` dtor reverts Laminar weights/`cpubias`/`LAMIOC_POSTURE_LEASE` and GPU responsiveness lease; all sockets deliver `EOF` (`jaild` restores manifest `rctl` & clears `dummynet`, `praecod` clears `game_mode_leases`, `choragusd` restores rings, `frescod` clears `KEEP_SCREEN_ON` & `SCHED`, `moderamend-status.sock` disconnects). On hang: `5–10 s` lease TTL expires independently across every kernel cdev and downstream daemon. | `< 100 ms` (crash) / `<= 10 s` (hang TTL) |
| **Downstream daemon (`jaild`, `memfed`, `frescod`, `praecod`, `choragusd`) crashes & restarts** | Boots clean with zero Game Mode overrides (`jaild` flushes `dummynet` pipes and restores manifest `rctl` ceilings on startup; `praecod` starts with empty `game_mode_leases`). `moderamend` re-syncs only if `forum-wm` holds a live lease. | Immediate on restart |

---

## 12. Phased Delivery Plan & Adversarial Verification Gates

Each phase ships behind an independent feature flag / sysctl and is gated by host unit tests, functional in-VM checks (Vaahana `arm64` HVF), and — for timing/GPU claims — bare-metal R9700 silicon / deterministic `gpusim` (per `AGENTS.md`, VM timings are functional only, never product performance numbers):

1. **Phase 1 — Prerequisites, Focus Lease, `moderamend` & Service Coordination (Zero Laminar Kernel Changes):**
   - Prerequisites: fix `/dev/pressure` 16-jail cap & slot reclamation; add authenticated IPC to `memfed`; add `(jail_name, jail_gen)` read-only snapshot in `portcullisd`/`jaild`; add `jaild` transient `gamemode_rctl_overrides` (preserving manifest ceilings, allowing Tier U2 I/O caps incl. build jails) + `dummynet(4)` per-anchor shaping; add additive `game_mode_leases`, `SYSTEM_USER && urgency == HIGH` invariant, and `deferred_summary` in `praecod`.
   - Implement `moderamend` (`moderamen-wm/moderamend-wm.sock` auth + `moderamen-status/moderamend-status.sock` + `etc/jaild.policy.toml`/`etc/atrium.devfs.rules` plumbing), `forum-wm` true-fullscreen + `Super+G` lease issuance + `2–3 s` heartbeat, `frescod` per-monitor occlusion gating + fd-scoped `KEEP_SCREEN_ON`, `choragusd` ring-fill tuning (zero `/dev/dsp` reopen), `memoryd` lease-entry subscription, and `opifexd`/Tessera 24 h-bounded maintenance deferral.
   - *Gate (`scripts/game-mode-p1-vm-check.sh` on Vaahana `arm64` HVF):* verifies `moderamend-wm.sock` auth/seat refusals, lease acquire/revert on exit, `kill -9` AND `SIGSTOP` on `moderamend` and `forum-wm` (zero stuck `rctl` overrides, manifest ceilings intact, `dummynet` flushed, `praecod` summary flushed, `KEEP_SCREEN_ON` released), Praeco `SYSTEM_USER HIGH` breakthrough + `op::RAISE` suppression, and Tier S1 `portcullisd`/`jaild` responsiveness.
2. **Phase 2 — Laminar Generic Primitives & A/V Admission Separation:**
   - Implement `/dev/laminar-ctl`, `LAMIOC_SET_JAIL_WEIGHT` (`pr_laminar_weight`, refusing Prison 0 and Tier S1), lag-gated high-over-low wake preemption + burst cap, `LAMIOC_SET_JAIL_CPUBIAS` (`pr_laminar_cpubias`), `LAMIOC_POSTURE_LEASE` (Battery Saver safe + `kern.sched.effective_power_policy`), `LAMIOC_UPDATE_FOR`, single audio-preferred CPU headroom + capacity-scaled big.LITTLE admission, and `5–10 s` kernel TTLs.
   - *Gate:* Deterministic scheduler sim proofs + in-VM `sched_laminar` A/B check (Tier S1 `8192` + Tier U0 `4096` + `lyrad` audio + `frescod` vs. 16 Tier U2 spinners, including `kill -9` and `SIGSTOP` TTL revert on `moderamend`, Battery Saver negative control, and `1`/`2`/`4`-vCPU admission tests).
3. **Phase 3 — GPU Arbitration, Driver-Local Adaptive Clocks & Direct Scanout:**
   - Close [`gpu-arbitration.md`](gpu-arbitration.md) §4 Gaps 1–5, 7, and 8 (4-tier MES priority, dynamic `SCHED`, CWSR on `LOW`/`NORMAL`, VRAM eviction priority, per-app scene contexts, silicon in-flight cap) + `uid -> QueueHandles` registry in `frescod/src/gpu_app.rs`.
   - Implement driver-internal `cdevpriv` GPU responsiveness lease + submission-activity timer (`<= 2 s` idle/hang release) + demand-adaptive `COMPUTE (0x20)` clock policy inside `atrium-gpu-amd`, `frescod` per-output primary-plane direct scanout (+ DCN overlay plane for Tier 1/2 toasts, zero modeset on VRR), and Peregrinus `OP_SLOT_SET_SHM`.
   - *Gate:* Deterministic `gpusim` + bare-metal R9700 silicon contention suite (`mes_contention` extended with 30 ms compute hog + hung-VM `GfxOff` release test + light-vs-heavy GPU adaptive clock check + `SI_HOT_C`/PPT safety override + per-monitor 2nd-output direct-scanout check).
4. **Phase 4 — Curia UI & Stutter-Attribution HUD:**
   - Wire Curia › Game Mode & Curia › Apps settings panes (consent, companion opt-in, notification allowlist) and the stutter-attribution HUD / `atrium-inspect` view.

### Adversarial Acceptance Benchmark (Bare-Metal R9700 + Host Reference Proof)

Run a realistic 60/120 fps game-shaped workload (deadline-sponsored render thread + 4-thread worker pool + 8–10 ms GPU frame + asset streaming + `lyrad` audio + UDP latency probe) simultaneously alongside Tier U1 companions (2nd-monitor video + voice chat) and heavy Tier U2 contention (parallel `rustc`-style CPU build + 30 ms background GPU compute hog + background memory grower + NVMe bulk writer + bulk HTTP download), measured across `>= 3` runs per arm (Game Mode **ON** vs **OFF**):

- **Frame pacing:** Missed vblanks / dropped frames `<= 1%` (vs. severe drops when OFF); `p99.9` frame-time jitter `<= 1.25×` idle-machine baseline and `<= target_period_us + 2 ms`.
- **Audio & companions:** `0` `lyrad` or Tier U1 companion audio/2nd-monitor underruns.
- **Input & control plane:** `tactusd` -> game input wake latency `p99 < 1 ms`; Tier S1 probe (`jaild` / `portcullisd` launch/stat) completes within `< 5 ms` scheduling delay.
- **No starvation:** Tier U2 CPU build, GPU hog, and disk writer all record strictly positive progress while Game Mode is ON and immediately resume full throughput on exit.
- **Negative, security & fail-closed controls:**
  - Light 2D fixture (`< 20%` GPU load) keeps GPU clocks at baseline without pinning max DPM.
  - Battery Saver (`kern.sched.power_policy = 0`) blocks automatic posture elevation; `energy_cap_mw` / `SI_HOT_C` caps override clocks downward within `<= 1 s`.
  - Unprivileged `moderamend-wm.sock` spoofing, JID-reuse race, and `urgency = HIGH` Praeco spam are rejected/contained.
  - Both `kill -9` and `SIGSTOP` on `moderamend`, `forum-wm`, and the game revert all kernel/daemon overrides within `<= 100 ms` (`kill -9`) / `<= 10 s` (`SIGSTOP` TTL), leaving manifest `rctl` ceilings intact.

---

## 13. As-Built Implementation & Verification Status

Status snapshot as of Wave 19 (Waves 1–19 implemented — all Atrium Game Mode software, kernel, manifest, host-commissioning, supervisor-inherited listener adoption, downstream crash-restart recovery, DoS/symlink/FIFO/TOCTOU hardening, clean main-tree `atrium-gpu-app`/`frescod` FreeBSD builds, `forum-wm` zero-churn `HudOverlaySlot` caching + `apply_hud_output_after_game_mode` fresh HUD enumeration & locked-seat `move_focused_to_space`/`SAFETY:`/heartbeat/EOF fail-closed hardening, `moderamen` locked-seat `FocusLost` fail-closed revocation, `praeco` `O_NOFOLLOW | O_NONBLOCK` + `is_file()` hardening & `lease_id == 0` refusal, `choragus` `MAX_GAMEMODE_CONNECTIONS = 16` + pre-auth timeout & `lease_id == 0 || game_uid == 0` refusal, live `Super+G`/`Super+F` fullscreen auto-trigger + `forum.toml` `Never`/`Always` hot-reload + multi-window `FocusLost`/`FocusRegained` debounce + `Super+2`/window-exit immediate revoke + live `praecod` Tier 1/3 deferral + `session-locked` revocation + `forum-bar` `GAME_CONTROLLER` chip, and 17 live Vaahana `arm64` HVF & `amd64` `vaahana x86-sys` VM gates complete; unified 47-check host suite passing with 1,025 passed tests; normative requirements in §§1–12 unchanged).

### Shipped Crates, Daemons & ABIs

- **Control broker & identity (`moderamen/`, `etc/jaild.policy.toml`, `etc/atrium.devfs.rules`):**
  - Unprivileged `atrium-moderamend` (`uid=65059`, `_moderamen`, [`60-atrium-moderamend.toml`](../../moderamen/etc/services.d/60-atrium-moderamend.toml)) binds `/var/run/atrium/moderamen-wm/moderamend-wm.sock` (mounted solely in `forum-wm`, devfs ruleset `atrium_moderamen=34`, `0666` with `authenticate_wm_connection` enforcing `getpeereid`, `org.atrium.forum-wm`, session flag, and unlocked `ACTIVE_SESSION`, and unified `active_for_peer_unlocked` + `deny_with_optional_revoke` fail-closed revocation across `Acquire`, `Heartbeat`, `FocusLost`, and `FocusRegained`) and `/var/run/atrium/moderamen-status/moderamend-status.sock` (`StatusHub`, strictly non-blocking subscribers dropped on `WouldBlock`/error to prevent main-loop slow-reader DoS).
  - `seat.rs` (`read_bounded`) and `user_config.rs` (`load_from_path`) open seat-state files and per-owner Curia `game-mode.toml` via `O_NOFOLLOW | O_NONBLOCK` + regular-file verification (`16 KiB` / `256`-entry caps, failing closed on symlinks/FIFOs without blocking), and `downstream.rs` drives `PraecodClient` (`tier2_allow`), `PortcullisLeaseClient` (`background_io_shaping`, `background_net_shaping`), `ChoragusdClient` (`companion_uids[]` merged with `keep_responsive = true` same-owner apps), `FrescodClient` (`SetGpuPriority`, `EvictBackgroundVram`, `ClearGpuPriority`), `MemfedClient`, and `LaminarCtlClient` with bounded single-retry stale-socket reconnect on transport error (never retrying structured policy refusals).
  - Host commissioning & documentation (`scripts/moderamen-service.sh`, `scripts/lyra-service.sh`, `RUNBOOK.md` §14): `moderamen-service.sh` idempotently provisions `_moderamen` (`65059:65059`, fail-closed `id -u`/`id -g` checks), enforces `_moderamen:_moderamen 0755` on `/var/run/atrium/moderamen-{wm,status}` without clobbering partner dirs, installs `/usr/local/bin/atrium-moderamend` (and optional `atrium-stutter`) + `60-atrium-moderamend.toml`, provisions all 15 `[[mounts]]` + `dev` + `var/run/atrium` + `app-registry` under `/var/lib/atrium/jails/moderamend`, and checks in-kernel `devfs rule -s 34`; `lyra-service.sh` provisions `/atrium/sockets/audio-gamemode` (`_choragus:_choragus 0755`) and `choragusd` jail mountpoint; `RUNBOOK.md` §14 documents commissioning, `game-mode-host-suite.sh`, and all 17 VM gates.
- **Policy, storage, network, updates & memory (`portcullis/`, `portcullis/opifex/`, `memfed/`, `memoryd/`):**
  - `portcullis-toml` validates optional `[app] category = "game"` and `[performance] profile = "interactive-realtime"` manifest hints; `portcullisd`/`jaild` expose read-only `(owner, persona, jail_name, jail_gen, worker_jails[])` snapshots.
  - `jaild` maintains transient `gamemode_rctl_overrides` (`readbps`/`writebps`/`readiops`/`writeiops`, applying `min(manifest_ceiling, gamemode_cap)` and restoring stored `[resources]` ceilings on release/TTL/EOF/startup) and per-anchor `dummynet(4)` (`fq_codel`) shaping inside `atrium/<jail>` (never pre-anchor `pass quick`).
  - `memfed` (`memfed/etc/services.d/51-atrium-memfed.toml` `[[sockets]] /var/run/atrium/memfed/memfed-ctl.sock` `50091:50091 0666` + `atrium_listen::listener` `Origin::{Inherited,Bound}`) and `praecod` (`atrium_listen::listener` `Origin::{Inherited,Bound}`, `praeco/src/seat.rs::read_bounded` `O_NOFOLLOW | O_NONBLOCK` + fd `is_file()` hardening for `active-session`/`session-locked`/`PRAECO_QUIET_POLICY`, and `praeco/src/lib.rs` `game_mode_lease` `lease_id == 0` `status::MALFORMED` refusal) adopt supervisor-held sockets without overwriting pre-bound modes/inodes; `memfed` exposes authenticated tier weight/floor IPC, `memoryd` subscribes to `moderamend-status.sock` with Tier U0 exemption and one-shot `SIGINFO` pre-trim on Tier U2, and `opifexd` (`portcullis/opifex/src/{moderamen,daemon,bin/opifexd}.rs`) enforces the 24 h max security deferral cap against `moderamend-status.sock`.
  - `choragus` (`choragus/src/daemon.rs`): enforces `MAX_GAMEMODE_CONNECTIONS = 16` via CAS `try_acquire_gamemode_slot` / RAII `GameModeConnSlot` (`200 ms` bounded `Reply::Denied`), sets `1 s` pre-auth write timeout in `serve_gamemode` before `moderamen_uid` checks, and rejects `lease_id == 0 || game_uid == 0` on `AcquireLease`/`RefreshLease`.
- **Scheduler & GPU/display ABIs (`include/atrium/laminar_ctl_abi.h`, `atrium-gpu-amd/`, `atrium-gpu-rs/`, `frescod/`, `peregrinus-bridge/`, `forum-wm/`):**
  - `freebsd-src/usr/src/sys/kern/sched_laminar.c` implements `/dev/laminar` `LAMIOC_UPDATE_FOR`, `/dev/laminar-ctl` (`0660`, `UID_ROOT`, gid `65059` `_moderamen`, `cdevpriv` dtor + `5–10 s` `lam_ctl_callout` TTL sweep) with `LAMIOC_SET_JAIL_WEIGHT` / `LAMIOC_SET_JAIL_CPUBIAS` / `LAMIOC_POSTURE_LEASE` (`LAMINAR_MAX_PRISONS = 64`, Prison 0 & Tier S1 `EPERM`, non-S1 `4096` cap, Battery Saver `power_policy <= 2 && AUTO -> EPERM`, `kern.sched.effective_power_policy`), lag-gated wake preemption (`kern.sched.laminar.preempt_burst_cap`, `wake_preemptions`), and capacity-scaled `U_lane` + `audio_preferred_cpu` (`_Static_assert` parity with `include/atrium/laminar_ctl_abi.h`).
  - `freebsd-src/usr/src/sys/sys/pressure.h` & `kern/kern_pressure.c` raise `PRESSURE_MAX_JAILS = 64` (`6704 B`, `_Static_assert` `<= IOCPARM_MAX`) with `PRESSURE_GET_V1` (`16`, legacy fallback used by `memfed/src/main.rs`), `allprison_lock -> pr_mtx / pressure_mtx` lock-safe `pressure_reclaim_dead_jails` (`kern.pressure.memory.jail_slots_reclaimed`), and `!racct_enable` / dying-prison `pr_prison_racct` NULL guards.
  - `include/atrium/laminar_ctl_abi.h` defines `/dev/laminar` `LAMIOC_UPDATE_FOR` (`_IOW('L', 9, struct lam_lane_req_for)`) and `/dev/laminar-ctl` `cdevpriv` leases `LAMIOC_SET_JAIL_WEIGHT` (`'L', 10`), `LAMIOC_SET_JAIL_CPUBIAS` (`'L', 11`), and `LAMIOC_POSTURE_LEASE` (`'L', 12`) with `[5000, 10000] ms` TTL, Prison 0 / Tier S1 refusal, and Battery Saver `Auto` clamp.
  - `atrium-gpu-amd/` & `atrium-gpu-rs/` implement `/dev/atrium-gpuNsched` (`atrium_display=23`), 4-tier MES priority (`LOW=0..CRITICAL=3`), `ATRIUM_GPU_IOC_SCHED_V2` (`'A', 91`), `ATRIUM_GPU_IOC_RESP_LEASE` (`'A', 94`), `ATRIUM_GPU_IOC_VRAM_EVICT` (`'A', 95`, capped strictly at `PRIO_LOW`), Gap 8 in-flight submit cap, compile-gated HW CWSR (`amd_rs_cwsr_ready`), and `COMPUTE (0x20)` demand-adaptive SMU with `2 s` submission inactivity drop + `SI_HOT_C`/PPT/energy-cap overrides.
  - `frescod/`, `atrium-gpu-app/`, `forum-wm/`, `forum-bar/`, `forum-shelf/`, `fresco-protocol/`, `fresco-client/`, `pergola/`, and `peregrinus-bridge/` implement per-output VRR-preserving direct scanout, `Uid -> QueueHandles` (`CRITICAL` compositor-only guard), `adopt_or_bind_listener` (`ATRIUM_LISTEN_FDS`/`ATRIUM_LISTEN_PATHS` supervisor listener adoption preserving pre-bound socket inode/mode across restarts) + `serve_with_state` + `aarch64` `c_char` `open()` parity, `atrium-gpu-app/src/session/graphics.rs` `E0063` repair (`descriptor_arrays`/`ray_query_arrays`), `frescod/src/{main,socket_server,split,drag}.rs` (`run_headless` `redraw2.clone()` + `frame_stats::record_present_timing(...)` -> `$FRESCOD_FRAME_STATS_JSON`, `handle_slot_set_shm` `uid`, `Msg::OutputRetire`, `wm_game_activity`), `StutterAttributionSnapshot` (`frame_stats.rs` + bounded `O_EXCL` `1 s` throttled atomic JSON export to `/var/run/atrium/fresco-stats/stutter.json`), `OP_SLOT_SET_SHM` (`0x0023`) / `EV_SLOT_RELEASED` (`0x0029`) sealed `memfd` `ShmSlotRing`, bounded `16 KiB` `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `fstat` regular-file hardening in `ForumConfigWatcher` (`forum-wm/src/config.rs`) and `read_bounded_regular_telemetry` (`forum-wm/src/game_mode.rs`), `ModeramenSocketSink::send_once` `UnexpectedEof` + `send_frame_result` / `should_drop_active` failing closed on transport errors across `Acquire`, `FocusLost`, focused/focus-lost `Heartbeat`, and `FocusRegained` (preserving `NullModeramenSink` `Ok(None)`), `apply_hud_output_after_game_mode(..., seat_unlocked)` fresh `conn.enumerate()` layout placement & locked-seat HUD cleanup + immediate `move_focused_to_space` revocation for the leased surface (`forum-wm/src/lib.rs`), `HudOverlaySlot` + `hud_overlay_needs_repaint` zero-churn HUD caching in `forum-wm/src/main.rs` (4 `SAFETY:` invariants documented), brief `2 s` non-focusable `WmRole::Hud` pills, opt-in `game_mode_hud` telemetry HUD line (cleared immediately on exit/lock/off for direct scanout), `forum-bar` `GAME_CONTROLLER` indicator/toggle chip, `Event::ChimeOnly(Notification)` no-overlay audible-only delivery gated on `SeatState::is_unlocked()` + quiet hours, and fail-open `moderamend-status.sock` maintenance deferral in `mail/atrium-mail` (periodic polling only), `atrium-liveupd` (`24 h` max deferral cap), and `atrium-tessera/rs/tessera-tools` (`src/game_mode.rs` zero-dep `16 KiB`/`100 ms` reader wired behind `--background` / `--defer-game-mode` in `tessera-{repack,defrag,fsck}`, interactive never deferred).
  - Wave 7 live guest verification harnesses & unified host gate: `choragus/examples/gm_{av,frescod}_probe.rs`, `peregrinus/peregrinus-bridge/examples/gm_shm_probe.rs`, and `scripts/game-mode-host-suite.sh`.
- **Curia settings & observability (`curia/`, `atrium-inspect/`):**
  - `curia/src/game_mode.rs` (`read_bounded_regular` `O_NOFOLLOW | O_NONBLOCK` + fd `is_file()` + bounded `take` eliminating symlink/FIFO/TOCTOU + `atomic_write_config` `O_EXCL` + symlink refusal + checked `0o644` so unprivileged `uid=65059`/`uid=50001` daemons read non-secret prefs over `ro_nullfs`) + `view.rs` provide `Curia › Game Mode` & `Curia › Apps` controls (`Auto | Always | Never`, consent confirmation on `[app] category = "game"`, Tier U1 `Keep responsive`, Calls/Alarms allowlist, `game-mode.toml` persistence, and `forum.toml` `game_mode_hud`/`game_mode_auto_detect`/`game_mode_consented_hints`/`[game_mode_apps]` sync).
  - `forum-bar/src/game_mode.rs` parses `StatusSnapshot` (including `["<name>", <gen>]` tuple JSON) fail-open over `moderamend-status.sock` (`80 ms` query / `1 s` follow).
  - `portcullis/opifex/src/moderamen.rs` (`should_defer_unattended_tick` w/ `86_400 s` security cap) mirrors `atrium-liveupd` & `mail/atrium-mail` fail-open cooperative deferral.
  - `atrium-inspect/src/stutter.rs` & `src/bin/atrium-stutter.rs` distinguish `PreventableContention` vs `GpuWorkloadBound` (`gfx_busy_pct >= 95%` without contention stalls), enforce atomic `OpenOptions` `O_NOFOLLOW | O_NONBLOCK` + fd `is_file()` + bounded `take` in `read_bounded_regular_file`, and inspect FreeBSD `kern.pressure.memory.*`, `dev.atrium_gpu_amd_pci.0.power.*`, `kern.sched.*`, `moderamend-status.sock`, and bounded `--frame-stats` inputs.

### Verification Evidence (Directly Observed)

- **Unified host gate (`scripts/game-mode-host-suite.sh`):** **47 ok, 0 failed** (`sh -n` across all `17` `scripts/game-mode-*-vm-check.sh` scripts plus `scripts/moderamen-service.sh` and `scripts/lyra-service.sh`, `21` `cargo test --offline` crate runs + `2` standalone `rustc --edition 2021 --test` `frescod` modules totaling **1,025 passed, 0 failed, 2 ignored** with `choragus --lib` run on macOS because `choragus/tests/e2e.rs` requires FreeBSD/Linux `Ring::create_anon` and is covered live on FreeBSD 16 by `game-mode-av-shm-vm-check.sh` and standalone `frescod` tests run because `frescod` split bins are FreeBSD/Linux-only while clean main-tree FreeBSD `--bin frescod` cross-builds pass, `python3 scripts/licence-audit.py --offline` `21 lockfiles, 574 crate versions, 0 failing, 0 not checked`, static `AGENTS.md` `SAFETY:`/wire-unwrap audit `checked_files=62 missing_safety=0 wire_unwraps=0`, static manifest/`moderamen-wm` exclusivity audit `checked_manifests=7 scanned_manifests=36 moderamen_wm_mounters=2 errors=0`, and `tomllib` commissioning-consistency audit `checked_mounts=15 errors=0`).
- **Host & model suites:**
  - `atrium-gpu-amd/rs-host-tests`: **26 passed, 0 failed** (`game_mode_sched_v2_ordering_boost_demote_and_inflight_cap`, `game_mode_adaptive_smu_hung_vm_and_safety_override_proofs`, `game_mode_vram_evict_atomicity_and_cdevpriv_lease_drop`, `sched_policy_*`, `adaptive_power_*`, `smu_metrics_*`, `r9700_*`), `licence-audit.py --offline` **0 failing**.
  - `atrium-gpu-app`: **9 passed, 0 failed** (`cargo check --offline --all-targets` exit 0), `licence-audit.py --offline` **0 failing**.
  - `atrium-inspect`: **12 passed, 0 failed** (`6` lib stutter incl. `bounded_regular_file_rejects_symlinks_and_fifo_without_blocking` + `2` `atrium-stutter` CLI + `4` deterministic `laminar_phase2_model` proofs with negative controls), `aarch64` & `x86_64-unknown-freebsd --all-targets` `cargo check` exit 0.
  - `curia`: **92 passed, 0 failed** (`85` lib incl. `symlink_and_fifo_configs_are_rejected_without_blocking` + `6` `chrome` + `1` `details_label_wire`), `aarch64` & `x86_64-unknown-freebsd --all-targets` exit 0.
  - `moderamen`: **27 passed, 0 failed** (`12` lib incl. non-blocking `StatusHub` slow-subscriber drop, `seat`/`user_config` symlink/FIFO tests, `downstream` reconnect, `focus_lost_while_seat_locked_immediately_revokes_active_lease`, and `handle_wm_frame_focus_lost_while_seat_locked_revokes_downstream_and_denies` + `6` `e2e_phase1` + `9` `security_and_lease`), `aarch64` release `--bin moderamend` & `aarch64`/`x86_64` FreeBSD `--all-targets` `cargo check` exit 0, `licence-audit.py --offline` **38 crate versions, 0 failing**.
  - `forum-wm` (**94/94**: `83` lib incl. `toggle_and_set_game_mode_while_seat_locked_keeps_perf_hud_hidden`, `move_focused_to_space_revokes_leased_surface_immediately`, `first_activation_declares_newly_created_hud_surface_after_sync`, `heartbeat_transport_error_fails_closed_when_moderamend_dies`, `acquire_transport_error_fails_closed`, `moderamen_socket_sink_treats_eof_as_error_and_controller_fails_closed` + `11` bin `src/main.rs` incl. `HudOverlaySlot`/`hud_overlay_needs_repaint` zero-churn caching & 4 `SAFETY:` annotations; `aarch64` release `--bin forum-wm` & `aarch64`/`x86_64` checks exit 0, `licence-audit.py` `97 crate versions, 0 failing`), `forum-bar` (**38/38** unfiltered), `forum-shelf` (**11/11**), `portcullis` (`-p jaild -p jaild-policy -p opifex -p portcullis-toml`: **325 passed, 0 failed, 2 pre-existing ignored**; `-p portcullisd --lib`: **120 passed, 0 failed**, `aarch64-unknown-freebsd -p portcullisd --tests` `cargo check` exit 0), `atrium-tessera/rs` (`-p tessera-tools`: **5 passed, 0 failed**, `aarch64` & `x86_64-unknown-freebsd` `cargo check` exit 0, `licence-audit.py --offline` `34 crate versions, 0 failing`), `memfed` (**17/17**, `aarch64`/`x86_64` exit 0), `memoryd` (**4/4**), `praeco` (**32/32**: `12` lib incl. `symlink_and_fifo_fail_closed_without_blocking` & `game_mode_lease_rejects_zero_lease_id` + `1` bin + `19` `wire`, `aarch64` release `--bin praecod` & `aarch64`/`x86_64` checks exit 0, `licence-audit.py` `76 crate versions, 0 failing`), `choragus --lib` (**40/40** incl. `acquire_and_refresh_reject_zero_lease_id_or_game_uid` & `gamemode_connection_slot_caps_at_max_and_releases_on_drop`, `aarch64`/`x86_64` `--all-targets` checks exit 0, `licence-audit.py` `79 crate versions, 0 failing`), `mail/atrium-mail` (**68/68**), `atrium-liveupd` (**40/40**), `frescod` (`game_mode` **14/14**, `frame_stats` **2/2**; clean main-tree cross-build of `--bin frescod` passed `aarch64-unknown-freebsd --release` and `x86_64-unknown-freebsd` exit `0`, `2 lockfiles, 215 crate versions, 0 failing`), `atrium-gpu-rs` (**8/8** `--lib --bin game_mode_contention` + `--dry-run --json`), `fresco-protocol` (**26/26**), `fresco-client` (**3/3**), `peregrinus-bridge` (**12/12**).
  - **`amd64` Parity:** FreeBSD 16 `TARGET=amd64 KERNCONF=ATRIUM-NODEBUG` kernel (`sched_laminar.o`, `kern_pressure.o`) + `atrium_gpu_amd{,_pci,_display}.ko` cross-builds (`KMOD_SYMBOLS_OK`) + `x86_64-unknown-freebsd --locked` checks across `atrium-gpu-rs --all-targets`, `moderamen --all-targets`, `memfed`, `praeco`, `forum-wm`, `curia`, `atrium-inspect --all-targets`, `frescod --bin frescod`, and `portcullis -p jaild` all exit 0.
- **Live Vaahana FreeBSD 16.0-CURRENT `arm64` HVF & `x86-64` (`vaahana x86-sys`) VM gates (`17/17` passing):**
  - `scripts/game-mode-p1-vm-check.sh`: **20 ok, 0 failed** (`scratch/game-mode-p1-gate/gate-results.tsv` 18 guest/teardown rows `rc=0`, real `_moderamen` `uid=65059`, `atrium-jaild`, `portcullisd`, `memfed`, `choragusd`, `praecod`, unregistered/non-session/locked-seat/Person-B socket refusals, `Praeco` `SYSTEM_USER HIGH` breakthrough + Tier 3 defer/flush, `SIGKILL` EOF & `SIGSTOP` `<= 10 s` TTL reverts, `SIGSTOP`/`SIGKILL` WM heartbeat/EOF revocations, `zero_daemon_panics`, clean `PSCI SYSTEM_OFF` and disk cleanup).
  - `scripts/game-mode-e2e-vm-check.sh`: **16 ok, 0 failed** (`scratch/game-mode-e2e-gate/gate-results.tsv` all 15 guest/teardown rows `rc=0` + prerequisites, driving real `uid=65059` `moderamend`, `atrium-jaild`, `portcullisd`, `memfed`, `memoryd`, `choragusd`, `praecod`, `atrium-stutter`, and `gm-e2e-probe` + mock `frescod`: verifies Curia `game-mode.toml` -> `praecod` Tier 2 visual `Posted`, Tier 2 `chime_only` `Event::ChimeOnly` w/ `op::RAISE` blocked `5`, Tier 3 deferral + `WITHDRAW` + clean `deferred_summary`, `keep_responsive` Tier U1 companion GPU priority + `SetGpuPriority`/`EvictBackgroundVram`/`ClearGpuPriority`, `background_{io,net}_shaping = false`, symlink & `> 16 KiB` adversarial `game-mode.toml` fallback, `memoryd` Tier U0 exemption & fail-open `REAP` on `SIGKILL`, live `atrium-stutter --live --json`, `zero_daemon_panics`, `PSCI SYSTEM_OFF`, and disposable cleanup).
  - `scripts/game-mode-p2-kernel-vm-check.sh`: **18 ok, 0 failed** (`scratch/game-mode-p2-kernel-gate/gate-results.tsv` all 16 guest/teardown rows `rc=0` + build/prerequisites; cross-built & booted real WITNESS-enabled `ATRIUM` `#2` `arm64` kernel `sched=Laminar` via `nextboot`, verifying `/dev/laminar-ctl` `0660 root:_moderamen`, ioctl bounds & Prison 0 / Tier S1 `EPERM`, Battery Saver `AUTO -> EPERM` + `MANUAL`, `SIGKILL` `cdevpriv` dtor & `SIGSTOP` TTL reverts, `LAMIOC_UPDATE_FOR` + capacity-scaled `U_lane` & `audio_preferred_cpu=1`, `wake_preemptions 0->32` w/ `preempt_burst_cap=4`, `/dev/pressure` `PRESSURE_GET` `64` (`nj=21`) + `V1` (`nj=16`) + `jail_slots_reclaimed 0->1`, real `uid=65059` `moderamend`, zero kernel/WITNESS panics, `PSCI SYSTEM_OFF`, and clean teardown).
  - `scripts/game-mode-rctl-dummynet-vm-check.sh`: **17 ok, 0 failed** (`scratch/game-mode-rctl-dn-gate/gate-results.tsv` all 17 rows `rc=0`; real `kern.racct.enable=1` + `pf` + `dummynet` + `atrium-jaild` w/o `--dry-run`, proving `min(manifest, gamemode)` clamping on `app-gm-u2` + `fabrica-build`, `U0`/`S1` untouched, `dnqueue 101`/`dnpipe 102` strictly behind `block drop` inside `atrium/<jail>` anchors, and full `rctl`/`pf`/`dnctl` restore/flush on `moderamend` `SIGKILL` (EOF), `SIGSTOP` TTL, and `jaild` `SIGKILL` + startup recovery).
  - `scripts/game-mode-p2-ab-vm-check.sh`: **16 ok, 0 failed** (`scratch/game-mode-p2-ab-gate/gate-results.tsv` all 14 guest/teardown rows `rc=0` + build/prerequisites on `ATRIUM` `#2` + `Laminar`; relative VM A/B sanity check across `3` paired OFF vs ON arms on 4-vCPU (`wake_preemptions` `143` ON, `u0_p99_us 25->11`, `s1_p99_us 23->11`, audio `66` periods/`0` misses, all `16` Tier U2 spinners positive progress `min_iters=316055` + `SIGKILL` revert), asymmetric `cpu0=50` `cpubias` (`16/16` placement) + capacity `ENOSPC`/`fit`, `--smp 2` (`audio_preferred_cpu=1`, `0` misses), `--smp 1` (`audio_preferred_cpu=-1`, EDF `0` misses), zero kernel/WITNESS panics, 3x `PSCI SYSTEM_OFF`, clean teardown).
  - `scripts/game-mode-shell-vm-check.sh`: **13 ok, 0 failed** (`scratch/game-mode-shell-gate/gate-results.tsv` 12 guest/teardown rows `rc=0` + prerequisites; Curia `game-mode.toml`/`forum.toml` `0o644` round-trip, `ForumConfigWatcher` hot-reload + symlink/`> 16 KiB` refusal, `uid=65059` `moderamend` -> `praecod`, `forum_shelf` Tier 1/Tier 2 `ChimeOnly` zero toast + locked silent/Tier 3 `deferred_summary`, `frescod::frame_stats` -> `PerfHudState` (`"GM · 120 fps · p99 8.3 ms · contention"`, hidden on off/exit/lock) + live `atrium-stutter`, `forum-bar` `follow()` + `SIGKILL` fail-open, zero panics, clean teardown).
  - `scripts/game-mode-deferral-vm-check.sh`: **17 ok, 0 failed** (`scratch/game-mode-deferral-gate/gate-results.tsv` all 17 rows `rc=0`; live `opifex` + `atrium-mail` + `atrium-liveupd` + `tessera-{repack,defrag,fsck}` vs `uid=65059` `moderamend`: baseline proceed, active deferral, `atrium-mail` `PeriodicTimer`-only deferral w/ `UserNow` immediate, `opifex` & `liveupd` hard `24 h` (`86_400 s`) cap, `tessera-{repack,defrag,fsck} --background`/`--defer-game-mode` deferring with bit-identical image SHA-256 while interactive runs never defer, immediate fail-open across all 6 consumers on revoke, `moderamend` `SIGKILL`, `> 16 KiB` frame, and malformed JSON, zero panics, `PSCI SYSTEM_OFF rc=0`, clean teardown).
  - `scripts/game-mode-p2-amd64-vm-check.sh` (`vaahana x86-sys` `x86-64`): **19 ok, 0 failed** (`scratch/game-mode-p2-amd64-gate/gate-results.tsv` 17/17 TSV rows `rc=0` + 2 host `ok`s; booted `ATRIUM-NODEBUG` + `Laminar` via `nextboot`, `/dev/laminar-ctl` `0660 root:65059`, ioctl validation/Prison 0 & S1 `EPERM`, Battery Saver `AUTO -> EPERM` + `MANUAL` (`pp=2, eff=9`), `4096` cap, `SIGKILL` `cdevpriv` dtor + `SIGSTOP` TTL reverts, `LAMIOC_UPDATE_FOR`, capacity-scaled `ENOSPC`, `audio_cpu=1`, `preempt_burst_cap=4`, `wake_preemptions 0->31`, `/dev/pressure` `PRESSURE_GET` (`64`, `nj=21`) + `V1` (`16`, `nj=16`) + `jail_slots_reclaimed 0->1`, real `uid=65059` `atrium-moderamend`, zero panics/LORs, 2x `ACPI S5 poweroff`, clean teardown).
  - `scripts/game-mode-gpu-kmod-amd64-vm-check.sh` (`vaahana x86-sys` `x86-64`): **11 ok, 0 failed** (`scratch/game-mode-gpu-kmod-amd64-gate/gate-results.tsv`; cross-built & verified `x86-64` `.ko` symbols, live `kldload` -> `kldstat` -> reverse `kldunload` of `atrium_gpu_amd_pci.ko`, `atrium_gpu_amd.ko`, `atrium_gpu_amd_display.ko`, `game_mode_contention --dry-run --json` `rc=0`, `atrium-stutter --live --json` `rc=0 class=smooth effective_power_policy=5`, zero kernel panics/symbol errors, 2x `ACPI S5 poweroff`, clean teardown).
  - `scripts/game-mode-av-shm-vm-check.sh` (`arm64` HVF): **11 ok, 0 failed** (`scratch/game-mode-av-shm-gate/gate-results.tsv`; real `choragusd` `getpeereid` rejection + owner-scoped `QueryCompanions`, `target_fill_frames: 2400->256` & `duck_protected` (`-18.0->0.0 dB`) with zero reopens (`opens=3->3`), `SIGKILL` EOF & `SIGSTOP` `5 s` TTL reverts; real FreeBSD `memfd_create` + `F_ADD_SEALS` (`SHRINK|GROW|SEAL`) + `SCM_RIGHTS` `OP_SLOT_SET_SHM` (`0x0023`)/`EV_SLOT_RELEASED` (`0x0029`) + unsealed/`> 96 MiB` slot rejections; real `frescod::game_mode` `getpeereid`, `KeepScreenOn`/Release, Gap-7 `SetGpuPriority`, `EvictBackgroundVram`, `ClearGpuPriority`, EOF/`250 ms` TTL auto-reverts; zero panics, `PSCI SYSTEM_OFF rc=0`, clean teardown).
  - `scripts/game-mode-commission-vm-check.sh` (`arm64` HVF): **12 ok, 0 failed** (`scratch/game-mode-commission-gate/gate-results.tsv`; fresh-host commissioning proving `devfs` ruleset `34` active in-kernel, idempotent 2x `scripts/moderamen-service.sh`, `65059:65059` `_moderamen`, `755`/`644` binaries/manifest, `moderamen-{wm,status}` modes, 16 jail mountpoints + partner dirs, `atrium-jaild check-policy`, `atrium-portcullisd-bootstrap --dry-run` loading `60-atrium-moderamend.toml`, real `uid/gid 65059` `atrium-moderamend` binding both sockets and answering `atrium-stutter --status-sock` (`reachable=true, active=false`) + clean `SIGTERM`, `atrium-stutter` `--help`/`--live --json`, zero panics, `PSCI SYSTEM_OFF`, clean teardown).
  - `scripts/game-mode-jailed-boot-vm-check.sh` (`arm64` HVF): **17 ok, 0 failed** (`scratch/game-mode-jailed-boot-gate/gate-results.tsv`; Phase 2 `ATRIUM` + `Laminar` + `kern.racct.enable=1` kernel running REAL `atrium-jaild`, `portcullisd`, and `atrium-portcullisd-bootstrap` supervising jailed `atrium-moderamend` with no `--dry-run`: `ip4=disable`/`ip6=disable`/`children.max=0`/`devfs_ruleset=34`, `65059:65059`, `/dev/laminar-ctl` `660:0:65059` exposed while `mem`/`kmem`/`pf`/`pci`/`dsp0` hidden, `ro_nullfs` `EROFS` enforcement, pre-bound socket adoption `wm_ino=160642 st_ino=160643`, Game Mode lease elevating `effective_power_policy` `5->9` while preserving `power_policy=5` and applying real transient `rctl` `min(manifest, gamemode)` on `app-gm-u2` + `active=true`, `kill -9` reverting `effective_power_policy=5` + `app-gm-u2` manifest ceiling and auto-restarting a new `atrium-moderamend` PID with identical socket inodes `160642`/`160643` + `reachable=true active=false`, zero panics/LORs, `PSCI SYSTEM_OFF rc=0`, clean teardown).
  - `scripts/game-mode-downstream-restart-vm-check.sh` (`arm64` HVF): **14 ok, 0 failed** (`scratch/game-mode-downstream-restart-gate/gate-results.tsv`; active Game Mode lease across real `uid=65059` `moderamend`, `praecod`, `memfed`, `choragusd --gamemode --moderamen-uid 65059`, `frescod::game_mode`, `atrium-jaild --dry-run` + `portcullisd`, `atrium-stutter`: mid-lease `kill -9` + restart of `praecod`, `memfed`, `choragusd`, and `frescod::game_mode` proves clean baseline startup before refresh, immediate single-retry reconnect & full lease re-sync across all 4 daemons within `<= 6 s` (`frescod` `keep=true prio=2/1/0 resp_lease=true`, `memfed` `w=10/0.25`, `choragusd` `SetGain stream=2 db=0.00`, `praecod` resuming Tier 3 deferral), clean revert & `deferred_summary` flush on lease release, zero panics, `PSCI SYSTEM_OFF rc=0`, clean teardown).
  - `scripts/game-mode-adversarial-vm-check.sh` (`arm64` HVF): **14 ok, 0 failed** (`scratch/game-mode-adversarial-gate/gate-results.tsv`; dual jailed `atrium-moderamend` (`uid=65059`) + `atrium-memfed` (`uid=50091`, `memfed-ctl.sock` `(Inherited)`) supervised by real `atrium-jaild` + `portcullisd` + `atrium-portcullisd-bootstrap` on `ATRIUM` + `Laminar` + `racct=1`: cross-jail `memfed-ctl.sock` tier-weight update, 32 slow `moderamend-status.sock` subscribers dropped without stalling `atrium-stutter` (`2 ms < 500 ms`), `session-locked` seat lock (`54 ms`), Person-B takeover (`54 ms`), symlink on `session-locked` (`55 ms`), `mkfifo` FIFO on `session-locked` fail-closed non-blockingly (`55 ms`, `atrium-stutter=2 ms`), recreated `app-gm-reused` rejecting stale `jail_gen=7` (`rctl.stale_generation`) and accepting fresh `jail_gen=8`, zero panics/WITNESS issues, `PSCI SYSTEM_OFF rc=0`, clean teardown).
  - `scripts/game-mode-jailed-boot-amd64-vm-check.sh` (`vaahana x86-sys` `x86-64`): **16 ok, 0 failed** (`scratch/game-mode-jailed-boot-amd64-gate/gate-results.tsv`; two-boot `ATRIUM-NODEBUG` + `Laminar` + `kern.racct.enable=1` + `/dev/laminar-ctl` + `/dev/pressure` running REAL `atrium-jaild`, `portcullisd`, and `atrium-portcullisd-bootstrap` supervising dual jails `atrium-moderamend` (`jid=6 pid=1995`, `65059:65059`, `ip4=disable`, `children.max=0`, `devfs_ruleset=34`) and `atrium-memfed` (`jid=5 pid=1993`, `50091:50091`, `devfs_ruleset=20`, `memfed-ctl.sock` `(Inherited)`): `ro_nullfs EROFS`, pre-bound socket inodes `wm_ino=160659 st_ino=160660 mem_ino=321035`, Game Mode lease elevating `effective_power_policy` `5->9` while preserving `power_policy=5` + applying `min(manifest, gamemode)` `rctl` on `app-gm-u2` + cross-jail `memfed` `w=10/0.25` + `active=true`, `kill -9` reverting `effective_power_policy=5` & `app-gm-u2` manifest ceiling and auto-restarting `pid=2161` preserving identical socket inodes `160659`/`160660`, zero panics/WITNESS LORs, `[vaahana: x86 ACPI S5 poweroff]` `rc=0`, clean teardown).
  - `scripts/game-mode-frescod-live-vm-check.sh` (`arm64` HVF): **12 ok, 0 failed** (`scratch/game-mode-frescod-live-gate/gate-results.tsv`; real compiled `/usr/local/bin/atrium-frescod` `pid=1642` headless compute adopting pre-bound `/var/run/atrium/fresco-gamemode/fresco-gamemode.sock` via `ATRIUM_LISTEN_FDS=1` / `ATRIUM_LISTEN_PATHS` `(inherited)` with unchanged `inode=321026`, `getpeereid` rejecting unauthorized UIDs `50010`/`50001`, real `atrium-moderamend` `uid=65059` lease + `active=true` with `0` skipped applies, real `MOVE` input ticks triggering `$FRESCOD_FRAME_STATS_JSON` export (`total_vblanks=3`) consumed by `atrium-stutter --frame-stats ... --status-sock ... --json`, `kill -9` `moderamend` leaving `atrium-frescod` healthy on `EOF` + direct `uid=65059` probe + restarted `moderamend` re-sync & clean release `active=false`, zero kernel/daemon panics, `PSCI SYSTEM_OFF`, clean teardown).
  - `scripts/game-mode-desktop-e2e-vm-check.sh` (`arm64` HVF): **20 ok, 0 failed** (`scratch/game-mode-desktop-e2e-gate/gate-results.tsv` `19` guest/teardown rows `rc=0` + `prerequisites`; full clean main-tree build without `--skip-build` driving `atrium-frescod` + `atrium-moderamend` `uid=65059` + `forum-wm` `uid=50001` + `forum-bar` + `praecod` + `atrium-jaild --dry-run` + `portcullisd` + `gm-praeco-probe` + two test apps `fresco-client` `uid=50010` (`surface 1`) & `uid=50012` (`surface 10`, `game_jail_gen=102`): `forum-ctl game-mode on/off` -> `'game-mode active (manual) surface 1 output 0'` + `atrium-stutter` `active=true` w/ `stutter.json` + non-empty `screen.png` + zero `frescod apply ... skipped`, live `Super+G` hotkey toggle ON->OFF via `KEY 0x0a 1 0x08` + `KEY 0x0a 0 0x08` on `FRESCOD_INPUT_SOCK`, live `forum-bar::game_mode` `GAME_CONTROLLER` chip `BAR_CHIP_OK on=(true,owner=Some("alice"),jail=Some("app-org-atrium-gm-u0")) off=(true,active=false)`, `auto_trigger_super_f_fullscreen_and_unzoom_revoke` (`Super+F` `KEY 0x09 1 0x08` / `KEY 0x09 0 0x08` -> `game-mode active (auto)` + `atrium-stutter active=true` -> unzoom -> `game-mode inactive` + `active=false`), `forum_toml_hot_reload_never_and_always_policies` (`ForumConfigWatcher` hot-reload: `"never"` blocks `Super+F` fullscreen -> `game-mode inactive`, `"always"` triggers `game-mode active (auto)` in stacked layout, `Super+G` manual suppression -> `game-mode inactive`), `multi_window_focus_lost_regained_within_debounce` (`Super+Tab` -> `surface 10` holds `1.0 s`, `Super+Tab` back -> `surface 1` holds past `3.0 s`), `multi_window_focus_lost_debounce_expires` (`Super+Tab` -> `surface 10` holds at `+0.5 s`, auto-revokes after `2.5 s`), `space_switch_and_window_exit_revoke_immediately` (`Super+2` `inactive_ms=20`, `Super+1` -> `surface 10` `SIGTERM` `inactive_ms=0`), `live_praecod_tier1_tier3_deferral_and_summary` (`gm-praeco-probe` subscriber receives Tier 1 `POSTED app=sys urgency=2 title=Battery critical` immediately while Tier 3 `uid=50012` `"Build finished"` stays deferred, then flushes `POSTED app=org.atrium.praeco urgency=0 title=1 notification held during Game Mode body=org.atrium.gm-u2: Build finished` on `game-mode off`), `live_seat_lock_revokes_and_refuses_acquire` (atomic `session-locked` write immediately revokes active lease to `game-mode inactive`/`active=false` and refuses subsequent `game-mode on` until unlocked), `kill -9 forum-wm` -> `moderamend` `EOF` revocation `0 ms`, restarted `forum-wm` re-enable + `kill -9 moderamend` -> `forum-wm` fails closed within `<= 4 s` to `'game-mode inactive'` and `atrium-stutter` `reachable=false active=false`, zero kernel/daemon panics, `PSCI SYSTEM_OFF`, clean `~/atrium-vm/vaahana-arm64/`).

### Remaining Integration & Hardware Work Items

All Atrium Game Mode software, kernel, manifest, host-commissioning, supervisor-inherited listener adoption, downstream crash-restart recovery, adversarial DoS/symlink/FIFO/TOCTOU hardening, clean main-tree `atrium-gpu-app`/`frescod` FreeBSD builds, `forum-wm` zero-churn `HudOverlaySlot` caching + `apply_hud_output_after_game_mode` fresh HUD enumeration & locked-seat `move_focused_to_space`/`SAFETY:`/heartbeat/EOF fail-closed hardening, `moderamen` locked-seat `FocusLost` fail-closed revocation, `praeco` `O_NOFOLLOW | O_NONBLOCK` + `is_file()` hardening & `lease_id == 0` refusal, `choragus` `MAX_GAMEMODE_CONNECTIONS = 16` + pre-auth timeout & `lease_id == 0 || game_uid == 0` refusal, live `Super+G`/`Super+F` fullscreen auto-trigger + `forum.toml` `Never`/`Always` hot-reload + multi-window `FocusLost`/`FocusRegained` debounce + `Super+2`/window-exit immediate revoke + live `praecod` Tier 1/3 deferral + `session-locked` revocation + `forum-bar` `GAME_CONTROLLER` chip, and **17** live Vaahana (`arm64` HVF & `amd64` `vaahana x86-sys`) VM gates are complete; only bare-metal R9700 silicon + `gpusim` acceptance remains:

1. **Bare-metal R9700 & `gpusim` acceptance:** Execute `atrium-gpu-rs/src/bin/game_mode_contention` (`>= 3` runs per arm) on R9700 silicon + `gpusim`, wire RDNA4 CWSR `TBA`/`TMA` shader (`ATRIUM_MES12_CWSR_HW`), and capture physical-display `p99.9` / `direct_scanout` metrics.
