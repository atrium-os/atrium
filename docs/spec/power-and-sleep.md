# Power Management, Idle Behavior, and System Sleep

**Status:** Phases 0–5 + Decisions D2 (persona lock) & D4 implemented & verified (2026-12-17)
**Target:** FreeBSD 16.0-CURRENT (`arm64` / `amd64`), `atrium_gpu_amd*`, `tessera_fs.ko`, `frescod`, `lyrad`, `moderamend`, `ostiarius`, `forum-*`

---

## 1. Purpose and Long-Uptime Invariants

With bootless kernel live patching (KLP) and lockstep A/B updates, an Atrium machine is expected to stay up for weeks or months without reboots. Long-lived sessions require robust runtime low-power modes and reliable suspend/resume across the full stack—from the kernel and device drivers up to Fresco and Forum.

### Target Invariants

1. **Idle desktop wakeup budget:** `< 5` wakeups/sec across kernel + userspace on an idle or locked desktop.
2. **CPU idle residency:** Tickless idle (`cpu_idle(0)`) active on `arm64` and `amd64`, reaching deep C-states (`C3`/`PC6`/`PC10` on x86, PSCI `CPU_SUSPEND` on arm64) when idle.
3. **GPU & display idle:** Discrete RDNA4 silicon (`atrium_gpu_amd`) enters GfxOff (`0 MHz`, `~7–12 W`) within `< 3 s` of desktop inactivity with `frescod` running; display lock/idle timeout uses real hardware CRTC-off (`COMMIT_OFF`) and backlight off, not periodic black-frame DMA.
4. **Long-uptime cleanliness:** Zero unbounded `dmesg` log spam, zero permanent KLP memory or stub-pool veneer leaks across patch/revert cycles, and bounded idle memory/thread state.
5. **Robust system sleep (S0ix / S3):** Clean quiesce → suspend → resume across `tessera_fs`, `atrium_gpu_amd*`, `frescod`, `kern_klp`, network/Wi-Fi/VPN, and audio without filesystem corruption, lost displays, or stalled KLP state.

---

## 2. Accepted Design Decisions (2026-12-17)

- **D1 — Power authority placement:** Extend `moderamend` (`_moderamen`, unprivileged) to own auto-posture calculation, the idle state machine, and blank/sleep inhibitor leases. Delegate privileged host actions (`Suspend`/`Reboot`/`Shutdown`, baseline `kern.sched.power_policy`/`energy_cap_mw` writes, `/dev/backlight/*`) to `ostiarius` (`portcullis/ostiarius`). Zero new code in `portcullisd`.
- **D2 — Sealed keys across sleep:**
  - **Baseline:** Enforce pre-sleep screen lock via `ostiarius::lock_screen` (which unmounts removable Capsa media via `dispensatord` and clears biometric state in `sigillumd`), flush and quiesce Tessera via `MNT_SUSPEND`, and purge decrypted CAS read caches (`cas_pack`/`cas_byte`) during `MNT_SUSPEND` so instant wake works for running persona apps while minimizing plaintext in RAM.
  - **Follow-up (implemented):** Optional per-persona *"Lock persona on sleep"* setting in Curia (closing that persona's apps and unmounting its overlays via `portcullisd`, dropping its Tessera key-group keys via `TKEY_DROP`, and locking its Arca partition/TPM wrapping secret before sleep, then unlocking it on re-authentication).
- **D3 — Display off on lock:** After locking, issue real `COMMIT_OFF` + backlight off following a short grace period (**15 s on battery / 30 s on AC**, immediate on lid close with no external monitor). On any `tactus` wake event, `frescod` re-modesets and paints **only** the `vestibulum --lock` surface before exposing unlocked content.
- **D4 — Tier-2/3 `RoutingBackend` dynamic energy surface:** Implemented in `aqueduct-gpu-host` using a read-only kernel energy surface (`kern.sched.effective_power_policy`, `dev.atrium_gpu_amd_pci.0.power.*`) and host CPU/GPU capability auto-probing, avoiding hardcoded Apple M4 Max or static `Perf` assumptions.

---

## 3. Phased Plan

### Phase 0 — Immediate Correctness & Idle-Power Bug Fixes
Fix the five concrete bugs actively preventing idle low-power and clean long uptimes:
1. **`frescod` idle heartbeat (`frescod/src/main.rs`, `redraw.rs`, `bootfb_scanout/mod.rs`):** Remove the unconditional 1 s `IDLE_HEARTBEAT` render+flip that kept `SI_SUBMIT_INACTIVITY_MS` (`2000 ms`) from expiring and blocked GPU GfxOff/CGCG. Allow diagnostic opt-in via `FRESCOD_IDLE_HEARTBEAT_MS`; while idle-blanked, absorb repeated client damage so black-frame DMA happens only on transition.
2. **Idle user-mode GPU queue (`atrium-gpu-amd/si_client.c`):** Fix `si_uq_hang_check()` so an idle user queue (`!amd_mes12_uq_user_busy()` with unchanged `rptr`/`fence`) does not set `power_progress = true` at 20 Hz, and back off `si_uq_poll` from 50 ms to 500 ms when only idle queues exist.
3. **SMU watch spam & idle backoff (`atrium-gpu-amd/smu.c`):** Pass `log` (instead of hardcoded `true`) to `smu_metrics()` in `si_watch()`, log only on `SI_LOG_EVERY` when active or on anomalies (`!ok || hot || busy`), and back off idle polling from `SI_WATCH_SECS` (`5 s`) to `SI_WATCH_IDLE_SECS` (`30 s`).
4. **Tessera `power_policy` polarity (`atrium-tessera/kmod/tessera_fs.c`):** Read `kern.sched.effective_power_policy` (fallback `kern.sched.power_policy`) and fix the inverted scale (`0–2` powersave → serial `0` workers, `3–4` → max `2`, `5–10` balanced/performance → full pool).
5. **KLP retired-patch & veneer reaper (`freebsd-src/usr/src/sys/kern/kern_klp.c`):** Add an on-demand `klp_reap_task` (`KLP_REAP_INTERVAL_SEC = 5`, self-disarming when empty) to re-drain and free `klp_retired_patches` and `klp_retired_veneers` (fixing the revert-timeout `veneer_revert` slot leak and lifting stale `kld_unload_try` `EBUSY` vetoes), plus `kern.klp.retired_{count,reaped}` sysctls.

### Phase 1 — Event-Driven Idle Across Audio, Storage, Shell & Fresco
Eliminate the high-rate periodic polling floor:
- Close/pause OSS `/dev/dsp` (and BT AVDTP) in `lyrad` after a short silence tail; replace `choragusd` 200 ms seat polling with `EVFILT_VNODE`.
- Arm `tessera_fs` `journal_log_co` on mutation/backlog instead of unconditional 20 Hz polling when clean; gate `atrium_zram` writeback callout on dirty/configured backing.
- Replace `forum-wm` 16 ms sleep, `frescod-lock` 100 ms sleep, `frescod-split-hup` 1 s threads, `forum-bar` 1 s×4 IPC polling, `forum-dock` 100 ms loops, and fixed-interval daemon `poll`/`sleep` loops (`praecod`, `fastid`, `moderamend`, `aura-mlme`, `crypta-engine`) with `kqueue`/deadline waits.
- Propagate `VisibilityChanged { visible: bool }` from `frescod` to `_fresco-render` and `pergola` so locked/occluded windows pause animations and do not wake the compositor.

### Phase 2 — Laminar Tickless Idle, Deep C-States & Silicon GPU/Display Federation
- Diagnose and fix the Laminar waker-callout latency root cause so `sched_laminar_idletd` can run `cpu_idle(0)` (tickless idle + x86 `acpi_cpu_idle()` deep C-states); make `balance`/`ctrl` callouts tickless when all CPUs are idle.
- Enable `kern.sched.phaseh_enable=1` on real `cpufreq(4)` and wire silicon `atrium_gpu_amd` into `energy_member_register("gpu0")` with `SetPptLimit`, `SetSoftMaxByFreq`, `PrepareMp1ForUnload`, and MP1 thermal IH interrupts.
- Wire real silicon display `COMMIT_OFF`, DPMS, and `/dev/backlight/*` control.

### Phase 3 — Power Policy Authority, Idle Pipeline, Peripherals & Desktop UX
- Extend `atrium-devevents` for `devd` ACPI events (`ACAD`, `CMBAT`, `Lid`, `Button`, `Thermal`).
- Implement auto-posture, idle→dim→lock→`COMMIT_OFF`→suspend state machine, and inhibitor tracking in `moderamend`; add `Suspend`/`Reboot`/`Shutdown` + backlight/sysctl actuation in `ostiarius`.
- Enable `aura` 802.11 `SetPowerSave` and `vinculum` HCI Sniff Mode.
- Add Curia Power & Battery page and `forum-bar` live battery + Power Menu.

### Phase 4 — System Sleep (S0ix / S3 / arm64 PSCI) & Kmod Suspend/Resume
- Implement `tessera_fs` `.vfs_susp_clean` / `MNT_SUSPEND` quiesce + decrypted CAS cache purge.
- Serialize KLP transitions against `power_suspend_early` / `power_resume` and clean arm64 patched instructions/veneers to PoC on suspend.
- Implement `device_suspend` / `device_resume` across Atrium kmods (`atrium_gpu_amd*`, `atrium_virtio_gpu`, `aura`, `carillon`, `fresco-kmod`, `atrium_zram`), `frescod` resume recovery, and arm64 PSCI `SYSTEM_SUSPEND` / `CPU_SUSPEND`.

### Phase 5 — Combined Long-Uptime Soak Gate
- Automated multi-cycle KLP + idle-wakeup + suspend/resume + Tessera scrub soak gate.

---

## 4. Phase 0 As-Built (2026-12-17)

### Modified Files
- **`frescod/src/redraw.rs`:** Added `RedrawSignal::wait_past_opt(&self, last, Option<Duration>)` so idle wait loops sleep indefinitely (`None`) unless an explicit deadline or diagnostic heartbeat is active (`wait_past` delegates to `wait_past_opt`). Added 3 host unit tests (`wait_past_opt_returns_immediately_when_generation_advanced`, `wait_past_opt_none_wakes_on_signal`, `wait_past_opt_some_times_out_when_idle`).
- **`frescod/src/main.rs` & `frescod/src/bootfb_scanout/mod.rs`:** Removed the unconditional 1 s `IDLE_HEARTBEAT`, added opt-in `FRESCOD_IDLE_HEARTBEAT_MS` (`parse_idle_heartbeat_ms` / `idle_heartbeat_from_env`), switched idle waits to `wait_past_opt(last_gen, until_beat)`, and absorbed background client damage (`last_gen = cur`) when `game_mode::should_blank()` is already active so blanking uploads a black frame once per transition rather than repeating full-screen DMA.
- **`atrium-gpu-amd/si_client.c`:** Fixed `si_uq_hang_check()` (normal and `long_running` paths) to set `c->power_progress = true` only when `rptr != prog_rptr || fence != prog_fence`, resetting `prog_tick` cleanly when `!busy`; added `si_uq_any_busy()` so `si_uq_poll()` backs off from `hz / 20` (50 ms) to `hz / 2` (500 ms) when only idle user-mode queues remain.
- **`atrium-gpu-amd/smu.c`:** Passed `log` (instead of hardcoded `true`) to `smu_metrics()` in `si_watch()`, gated periodic `SI_LOG_EVERY` logging on active GPU state (`gfx_holds > 0 || resp_gfxoff_held || submit_active`) while always logging failures/hot/idle-suspicious anomalies, backed off idle watch cadence to `SI_WATCH_IDLE_SECS = 30` s, and updated the detach selftest message to report sample count.
- **`atrium-tessera/kmod/tessera_fs.c`:** Fixed inverted `power_policy` polarity in `tessera_fs_dirty_content_drain_all_locked()` (`0–2` powersave → serial `0` workers, `3–4` → max `2`, `5–10` balanced/performance → full pool) and added `kern.sched.effective_power_policy` lookup with fallback to `kern.sched.power_policy`.
- **`freebsd-src/usr/src/sys/kern/kern_klp.c`:** Added `klp_retired_veneers`, on-demand `klp_reap_task` (`KLP_REAP_INTERVAL_SEC = 5` s, self-disarming when empty), revert-timeout `veneer_revert` tracking, `klp_kld_unload_try_cb` check on `klp_retired_veneers`, and read-only `kern.klp.retired_count` / `kern.klp.retired_reaped` sysctls.

### Host & Cross-Compile Verification
- `atrium-gpu-amd/rs-host-tests`: **27 passed, 0 failed** (`cargo test`).
- `scripts/core-host-tests.sh`: **48 passed, 0 failed** (plain + ASan/UBSan + fuzz replays).
- `frescod`: standalone `rustc --test` on `src/redraw.rs` (**3/3**), `src/frame_stats.rs` (**2/2**), `parse_idle_heartbeat_ms` (**1/1**); `scripts/licence-audit.py frescod` (**205 crate versions, 0 failing**); `cargo build --offline --release --target aarch64-unknown-freebsd --bin frescod` clean; `cargo test --no-run --offline --target aarch64-unknown-freebsd --bin frescod` clean.
- `aarch64` kernel/kmod C compilation (`clang -target aarch64-unknown-freebsd16.0` against `ATRIUM-NODEBUG` `klp-obj` with `-Wall -Werror`): `kern_klp.c`, `smu.c`, `si_client.c`, and `tessera_fs.c` (with `-Wno-error=unused-function` for 4 pre-existing static helpers) all compiled with **0 errors and 0 warnings in modified code**.
- Live VM / bare-metal R9700 idle-power gate remains to be executed against rebuilt kernel/kmod artifacts.

---

## 5. Phase 1A As-Built (2026-12-17)

### Modified Files
- **`portcullis/portcullis-peer/src/lib.rs` (`pub mod seat::SeatWatch`):** Added a shared `kqueue` `EVFILT_VNODE` watcher tracking both the containing directory and the open `active-session` and `session-locked` file vnodes (`(dev, ino)` tracking + unlink cleanup on `NOTE_DELETE | NOTE_RENAME | NOTE_REVOKE`, plus zero-initialized `kevent` for FreeBSD ABI portability). Watching the opened files in addition to the parent directory is required because `set_active_at`/`set_locked_at` overwrite existing files in place via `O_TRUNC`. Added unit test `seat_watch_wakes_on_create_overwrite_rename_and_delete`.
- **`frescod/src/lock.rs` & `choragus/src/daemon.rs`:** Replaced the 100 ms `frescod-lock` polling sleep and 200 ms `choragus` seat polling sleep with `portcullis_peer::seat::SeatWatch` (`refresh()` before reading/applying seat state, then `wait(None)`), and replaced `choragusd`'s 500 ms Game Mode TTL sweep sleep with a `Condvar` blocking until the earliest lease expiry (notified on `Reply::LeaseOk`).
- **`lyra/src/server.rs`:** Added `Engine::has_active_streams()`, suspended the OSS `/dev/dsp` sink (`drop(hw)`, `drop(sink)`, `drop(lane)`) after a 2 s idle tail with zero playing/draining streams and zero sounding samples—blocking on `rx.recv()` and re-acquiring the deadline lane when audio/output demand resumes—and backed off `run_external()` to a 100 ms idle receive wait when no streams or taps are active. Added unit test `engine_has_active_streams_tracks_play_pause_drain_close`.
- **`fresco-client/src/lib.rs` & `forum-wm/src/{lib,main}.rs`:** Added `Connection::has_pending_events()`, `Wm::next_poll_timeout()` (unit-tested in `poll_timeout_tests::next_poll_timeout_backs_off_when_locked_or_unfocused`), and a non-blocking self-pipe `WakePipe` so `forum-wm`'s input loop sleeps in `libc::poll` over `[raw_fd, wake_r]` (up to 5 s when locked/unfocused, 250 ms while Game Mode polling is active, or dock-preview expiry) instead of a fixed 16 ms sleep.
- **`atrium-tessera/kmod/tessera_fs.c`, `tessera_keyring.c`, `core/include/tessera/keyring.h`:** Replaced unconditional 20 Hz `journal_log_co` re-arming on clean mounts with on-demand `tessera_fs_journal_log_arm_locked()` at mutation push sites, backlog retry/error paths, mount/remount-rw (only when pending/backlog is non-empty), `tessera_fs_journal_log_drain` tail checks, and `tessera_fs_group_loaded()` invoked from `TKEY_LOAD`.
- **`fresco-kmod/fresco.c`:** Gated the 1 kHz `fresco_poll_cb` callout so it runs only while `sc->slot_in_use != 0` (arm on first open, disarm on last close).
- **`atrium-zram/atrium_zram.c`:** Gated `zram_wb_callout` so `zram_wb_tick` backs off to `30 * hz` (or stops if backing is not usable) when `zram_pages_comp == 0 && zram_pages_raw == 0`.

### Host & Cross-Compile Verification
- `portcullis-peer`: **17 passed, 0 failed** unit + **3 passed, 0 failed** integration (`cargo test --offline`, incl. `seat_watch_wakes_on_create_overwrite_rename_and_delete`).
- `lyra`: **106 passed, 0 failed** library tests (`cargo test --offline --lib`).
- `choragus`: **41 passed, 0 failed** library tests + **2 passed, 0 failed** `--test gamemode` (**43/43** total).
- `forum-wm`: **90 passed, 0 failed** library + **11 passed, 0 failed** bin tests (**101/101** total, incl. `next_poll_timeout_backs_off_when_locked_or_unfocused`).
- `scripts/core-host-tests.sh`: **48 passed, 0 failed** (plain + ASan/UBSan + fuzz replays).
- `aarch64-unknown-freebsd` release cross-builds: `portcullis-peer`, `lyra`, `choragus`, `forum-wm`, `frescod --bin frescod` all succeeded (`cargo test --no-run --offline --target aarch64-unknown-freebsd --bin frescod` also succeeded).
- `aarch64` C kmod compilation (`clang -target aarch64-unknown-freebsd16.0` against `ATRIUM-NODEBUG` `klp-obj` with `-Wall -Werror`): `tessera_keyring.c`, `fresco.c`, and `atrium_zram.c` compiled with **0 errors, 0 warnings**; `tessera_fs.c` compiled cleanly with `-Wno-error=unused-function` for the 4 pre-existing unused static functions.
- Live VM wakeup-rate & Phase 1B (`forum-bar`, `forum-dock`, `forum-shelf`, `frescod-split-hup`, `praecod`/`fastid`/`moderamend`/`aura-mlme`/`crypta-engine`, and `VisibilityChanged` occlusion throttling) remain next.

---

## 6. Phase 1B-1 As-Built (2026-12-17)

### Modified Files
- **`portcullis/portcullis-peer/src/lib.rs`:** Extended `SeatWatch` with `as_raw_fd()`, `has_dir_watch()`, `drain_ready()`, and zero-timeout fast path in `wait()` so `poll(2)`-based loops can multiplex seat/lock vnode events directly; added unit test `seat_watch_kq_is_pollable_and_drain_ready_clears_it`.
- **`frescod/src/split.rs`:** Replaced the per-client 1 Hz `frescod-split-hup-{client_id}` polling threads with a single shared `HupWatcher` thread (`"frescod-split-hup"`) multiplexing all client hang-up fds plus a self-pipe in `libc::poll(..., -1)`.
- **`moderamen/src/{lease,server}.rs`:** Added `LeaseCoordinator::next_deadline()` (+ unit test) and updated `run_server_on_listeners` to multiplex `SeatWatch` + exact lease deadlines (sleeping `-1` when idle in `moderamend`, and using `ACTIVE_POLL_MS`/`IDLE_POLL_MS` bounds when `SeatWatch` is unavailable or tests share `stop`).
- **`praeco/src/{lib.rs,bin/praecod.rs}`:** Replaced `praecod`'s 500 ms `sweep_expired` loop with `Shared::lease_cv` (`Condvar`) + `run_expiry_sweeper()` + `next_lease_expiry()` (+ unit test).
- **`atrium-calendar/src/{store/reminders.rs,bin/fastid.rs}`:** Added `Store::next_reminder_wait()` across single alarms, snoozes, graduations, and `series_reminders` (+ unit test), and replaced `fastid`'s fixed 1000 ms `libc::poll` timeout with exact reminder deadlines (`60 s` installed upper bound for device-zone changes, `-1` when uninstalled and idle).
- **`aura/aura-mlme/src/{sta,main}.rs` & `aura/aura-keys/src/main.rs`:** Added `Station::next_tick_ms()` (+ unit test) and combined `keys_retry` into exact `poll_read` timeouts (`-1` when idle); `aura-keys` now compacts trailing `None` connections eagerly and sleeps `-1` unless waiting to reclaim a closed join slot.
- **`crypta/crypta-wg/src/tunnel.rs`, `crypta/crypta-engine/src/main.rs`, `crypta/cryptad/src/main.rs`:** Added `Tunnel::next_tick()` (+ unit test), replaced `crypta-engine`'s 100 ms `TICK` loop with exact WireGuard timer deadlines + stats reporting only when counters change (`-1` when idle without persistent keepalive), and added `D::next_poll_ms()` to `cryptad` (`-1` when idle/steady).
- **`pergola/src/window.rs`, `forum-shelf/src/{lib,main}.rs`, `forum-dock/src/main.rs`, `forum-bar/src/{main,background,network,vpn,bluetooth,game_mode}.rs`:** Added cross-thread `pergola::window::Waker` (`WakePipe` + `Window::next_event()` + `wake_pipe_signals_poll_and_drain_clears_it` unit test); wired `Waker` + exact deadlines into `forum-shelf` (`Shelf::next_wake_ms()` + FreeBSD `SeatWatch` thread, 0 Hz idle without quiet hours), `forum-dock` (`overlay_thread` at `None` timeout, `render_dock` `RUNNING_POLL = 3 s` + `Waker`), and `forum-bar` (`next_minute_delay()` aligned clock + `STATUS_POLL = 5 s`, `background.rs` 10 s change-gated push, blocking subscriber reads in `game_mode.rs`).

### Host & Cross-Compile Verification
- **Host tests passed:** `portcullis-peer` **18/18** lib, `moderamen` **37/37** (18 lib + 6 `e2e_phase1` + 10 `security_and_lease` + 3 `state_machine`), `praeco` **37/37** (14 lib + 1 `praecod` + 3 `state_machine` + 19 `wire`), `atrium-calendar` **3/3** lib, `aura-mlme` **15/15** lib, `aura-keys` **2/2** bin, `crypta-wg` **12/12** lib, `crypta-engine` **1/1** `--test engine`, `pergola` **277/277** lib (`--skip print::tests`), `forum-shelf` **9/9** lib, `forum-dock` **27/27** lib, `forum-bar` **41/41** (4 lib + 37 bin).
- **`aarch64-unknown-freebsd` release cross-builds:** `portcullis-peer`, `moderamen`, `praeco`, `forum-shelf`, `forum-dock`, `forum-bar`, `atrium-calendar --bin fastid`, `aura-mlme`, `aura-keys`, `crypta-engine`, `cryptad`, and `frescod --bin frescod` (plus `frescod` `test --no-run`) all succeeded.

---

## 7. Phase 1B-2 As-Built (2026-12-17)

### Modified Files
- **`fresco-protocol/src/lib.rs`:** Added `control::EV_WINDOW_VISIBILITY_CHANGED` (`0x0591`) and `WindowVisibilityChangedEvent { window_id: u32, visible: bool }`, added `EV_WINDOW_VISIBILITY_CHANGED` to `control_ops_distinct`, and added `window_visibility_changed_roundtrip`.
- **`fresco-scene-server/src/{window/mod.rs,window/lock.rs,command/envelope_frontend.rs}`:** Added `DisplayEvent::WindowVisibilityChanged { window_id, visible }` and wired `encode_event_with`; added `Window::effectively_visible()` (`self.rendering && !self.hidden`) and `Compositor::set_rendering()`, routing `handle_wm_set_rendering` through it; emitted `WindowVisibilityChanged` on actual effective-visibility transitions in `Compositor::set_rendering`, `apply_lock`, and `set_lock(None)` so already-occluded windows stay invisible across lock/unlock and already-hidden windows emit no spurious events. Added `encodes_window_visibility_changed` and `visibility_events_track_occlusion_and_lock_transitions`.
- **`fresco-split/src/lib.rs` & `tests/protocol.rs`:** Added broker→renderer `Msg::Visibility { window: u32, visible: bool }` (`kind::VISIBILITY = 0x108`), wired `Msg::window`/`encode`/`decode` (leaving `from_renderer() == false`), and added `visible: false`/`true` samples to `tests/protocol.rs`.
- **`frescod/src/{socket_server.rs,split.rs,bin/fresco_renderer.rs}`:** Routed `DisplayEvent::WindowVisibilityChanged` owner-only in `socket_server::route`; mapped it to `Msg::Visibility` in `split::event_record` and sent initial `Msg::Visibility { visible: false }` if a newly declared window opens while locked out; replaced `Win`'s derived `Default` in `fresco_renderer.rs` with `visible: true`, skipped rastering/packing in `draw()` when `!w.visible`, paused declarative animation ticks (`tick_animations`) and sprite `WARM_POLL` waits when `!any_visible`, forwarded `DisplayEvent::WindowVisibilityChanged` to the client frontend, and on `false -> true` invalidated (`w.forget()`) and woke `redraw`.
- **`fresco-client/src/lib.rs` & `pergola/src/{input.rs,window.rs}`:** Added `fresco_client::Event::VisibilityChanged { window_id, visible }` and decoding for `EV_WINDOW_VISIBILITY_CHANGED` (+ test cases); ignored it in `pergola::input::translate`, tracked `Window::visible` (`is_visible()`) and invalidated on `false -> true` in `Window::window_event`, and extracted `wait_duration()` so `!visible` pauses both 120 Hz client animation ticks and UI timers (`wait_duration_pauses_animations_and_timers_when_hidden`).

### Host & Cross-Compile Verification
- **Host tests passed:** `fresco-protocol` **28/28**, `fresco-scene-server` **125 passed, 0 failed** (2 ignored), `fresco-split` (**14/14** lib + **12/12** `protocol` = **26/26**, skipping FreeBSD/Linux-only `tests/chan.rs`), `fresco-client` **4/4**, `pergola` **278/278** lib (`--skip print::tests`).
- **`aarch64-unknown-freebsd` release cross-builds:** `frescod` (`--bin frescod --bin fresco-renderer`), `frescod` `test --no-run`, `fresco-split` `test --no-run` (all 4 integration test targets incl. `chan`), and `forum-bar` all succeeded.

---

## 8. Phase 2A As-Built (2026-12-17)

### Modified Files
- **`freebsd-src/usr/src/sys/sys/pressure.h` & `freebsd-src/usr/src/sys/kern/kern_pressure.c`:** Added `pressure_has_stallers()`, and initialized `pressure_full_last = pressure_some_since` when `pressure_nstalled` transitions `0 -> 1` so pausing `pressure_sample_cpus()` while idle never charges idle wall time to `pressure_full_ns` when a stall later begins.
- **`freebsd-src/usr/src/sys/kern/sched_laminar.c`:**
  - **Tickless idle & wakeup ordering:** Added `ltdq_cpu_idle` to `struct laminar_tdq` and sysctls `kern.sched.tickless_idle` (default `1`), `kern.sched.idlespinthresh` (default `16`), `idle_tickless_entries`, and `idle_busy_entries`. Fixed `ltdq_switchcnt` rotation in `sched_laminar_clock()` (matching ULE rather than incrementing indefinitely), clamped `ltdq_switchcnt` in `sched_laminar_switch()` and cleared `ltdq_owepreempt` under `tdq_lock` when switching to an idle thread, prevented `ltdq_owepreempt` in `tdq_notify()` from suppressing idle-CPU wakeups and wired `ltdq_cpu_idle` + `cpu_idle_wakeup(cpu)` before sending `IPI_PREEMPT`, and updated `sched_laminar_idletd()` to enter tickless `cpu_idle(0)` (unlocking deep C-states on x86 and tickless WFI on arm64) once `switchcnt * 4 <= idlespinthresh`.
  - **Idle-quiescent `balance`/`ctrl` callouts:** Added `kern.sched.tickless_callouts` (default `1`) and `balance_idle_{stops,wakes}` / `ctrl_idle_{stops,wakes}` sysctls. `laminar_balance_cb()` and `laminar_ctrl_cb()` pause without re-arming once all CPUs are idle, EWMA/lead state has decayed, parking/bands/DVFS (`f*`) are at floor, energy federation has no active cap/pending posture change, and `!pressure_has_stallers()`. Added `laminar_callouts_wake()` on idle exit/preempt, posture updates (`lam_ctl_recompute_locked`), `energy_member_register`, and `energy_cap_mw`/`ctrl_enable`/`phaseh_enable`/`tickless_callouts` sysctl writes.
  - **Default-on Phase H DVFS:** Set `laminar_phaseh_enable = 1` by default (still gated by `laminar_phaseh_present` for real `cpufreq(4)` hardware, with loader tunable support and non-CPU0 `cf_dev` fallback in `laminar_dvfs_apply()`).

### Compile Verification
- `clang -target aarch64-unknown-freebsd16.0` against `ATRIUM-NODEBUG` `klp-obj` (`-Wall -Werror -Wno-pointer-sign -Wno-error=unused-but-set-variable -Wno-error=unused-function`): `kern_pressure.c` and `sched_laminar.c` compiled with **0 errors and 0 warnings in modified code**.

---

## 9. Phase 2B As-Built (2026-12-17)

### Modified Files
- **`atrium-gpu-amd/rs/power.rs`, `base/base_rs.rs`, `atrium_gpu_amd.h`, `rs-host-tests/src/tests.rs`:** Marked `power::Limits` (`#[repr(C)]`) and `power::Levers` (`#[repr(C)]`), exported `atrium_gpu_power_plan()` and `atrium_gpu_power_cap_change()`, declared `struct atrium_gpu_power_limits`, `struct atrium_gpu_power_levers`, and silicon federation/thermal C entry points in `atrium_gpu_amd.h`, and added `silicon_power_plan_clamps_downward_and_debounces_caps` host test.
- **`atrium-gpu-amd/smu.c`:**
  - Added `SMU_SET_SOFT_MAX_BY_FREQ` (`0x1a`), `SMU_PREPARE_MP1_FOR_UNLOAD` (`0x2e`), `SMU_SET_PPT_LIMIT` (`0x32`), and `SMU_GET_PPT_LIMIT` (`0x33`) to `enum amd_smu_msg` and `smu_gens[]` for SMU 14.0.2/3 (`CTASSERT`-verified `Limits`/`Levers` sizes).
  - Queried `SMU_GET_PPT_LIMIT` in `si_up()` (`ppt_default_w` + `ppt_min_w` floor), added `si_set_soft_max_gfx_locked()`, `si_set_ppt_limit_locked()` (strictly clamped downward via `power::cap_change` hysteresis, bypassed when restoring default), and `si_restore_power_defaults_locked()` (called in `si_down()`, `si_watch()` teardown, and thermal IH recovery); used `SMU14_WL_POWER_SAVING` when idle on powersave posture (`<= 2`).
  - Added sleepable `si->energy_task` (`si_energy_cb`), callout/IH-safe `amd_si_energy_demand_mw()`, `amd_si_energy_actuate()`, and `amd_si_power_thermal_alert()`, cached package power (`cached_power_mw`) across `smu_metrics()` refreshes, sent `SMU_PREPARE_MP1_FOR_UNLOAD` as the final SMU message in `amd_si_detach()` after `si_down()` and the detach idle proof, and added read-only `power.*` sysctls (`ppt_default_w`, `ppt_cur_w`, `soft_max_gfx_mhz`, `fed_budget_mw`, `fed_posture`, `thermal_ih_count`).
- **`atrium-gpu-amd/module.c`, `si_client.c`, `display/display_dev.c`:**
  - Registered silicon `gpu0` with `energy_member_register("gpu0", ...)` in `atrium_amd_attach_si()` and routed `amd_energy_demand_mw`/`amd_energy_actuate` to `amd_si_energy_*` when `amd_is_si(sc)` (avoiding gpusim MMIO reads/writes on silicon); guarded `amd_display_energy_{demand_mw,actuate}` on `amd_is_si(sc)` in `display_dev.c`.
  - Wired `IH_CLIENT_THM` (`0x0b`) and non-`SWINT` `IH_CLIENT_MP1` (`0x1f`) interrupts in `si_client.c` to log and dispatch `amd_si_power_thermal_alert()`.
- **`frescod/src/heads.rs` & `frescod/src/main.rs`:** Tracked `Head::powered_off`, added `heads::power_off()` (`ATRIUM_DISPLAY_COMMIT_OFF`) and `heads::power_on()` (re-modeset + HDR + `dirty.forget()`), powered off multi-output displays on `game_mode::should_blank()` transitions (with fallback to single blank frame if `COMMIT_OFF` is refused), excluded powered-off heads from vblank/flip-done waits, and re-lit them cleanly on wake.

### Host, Kmod Compile & Cross-Build Verification
- `atrium-gpu-amd/rs-host-tests`: **28 passed, 0 failed** (`cargo test --offline`).
- `rustc --edition 2024 --emit=metadata` on `atrium-gpu-amd/base/base_rs.rs`: clean.
- `clang -target aarch64-unknown-freebsd16.0` against `ATRIUM-NODEBUG` `klp-obj` (`-Wall -Werror -Wno-pointer-sign -Wno-format -Wno-error=unused-but-set-variable`): `smu.c`, `module.c`, `si_client.c`, and `display/display_dev.c` all compiled cleanly (**0 errors**).
- `aarch64-unknown-freebsd` release cross-build & test link (`frescod`): `cargo build --release --target aarch64-unknown-freebsd --bin frescod` and `cargo test --no-run --target aarch64-unknown-freebsd --bin frescod` both succeeded.
- **Next:** Rebuild kernel/kmods + userspace image and run live VM/R9700 verification for Phases 0–2, or proceed to **Phase 3** (`atrium-devevents`, `moderamend` auto-posture & idle pipeline, `ostiarius` sleep/backlight/sysctl actuation, `aura`/`vinculum` link PS, Curia/`forum-bar` UX). Note: silicon backlight control on DCN will join `/dev/backlight/*` when `display/display_hw` adds panel backlight ops alongside Phase 3 `ostiarius` wiring.

---

## 10. Phase 3A As-Built (2026-12-17)

### Modified Files
- **`atrium-devevents/src/{acpi.rs,lib.rs,freebsd.rs}`, `examples/dump.rs`:** Added structured `AcpiEvent` (`AcAdapter`, `Battery`, `Lid`, `PowerButton`, `SleepButton`, `Thermal`, `Suspend`, `Resume`) parsed strictly via `devctl::parse_line` from FreeBSD `acpi_UserNotify` (`!system=ACPI subsystem=... notify=0x%02x`) lines; surfaced as `Event::Acpi(AcpiEvent)` on `DeviceWatcher`.
- **`portcullis/ostiarius/src/{power.rs,lib.rs}`:**
  - Added `PowerActuator` seam + `SystemPowerActuator` (FreeBSD `sysctlbyname` writes for `kern.sched.power_policy` `0..=10` and `kern.sched.energy_cap_mw`, `/dev/backlight/backlight0` `BACKLIGHTGETSTATUS`/`BACKLIGHTUPDATESTATUS` ioctls, `acpiconf -s 3` / `zzz`, and `shutdown -r`/`-p now`).
  - Added `Access::Power` for `_moderamen` (`uid 65059` / `$OSTIARIUS_MODERAMEN_UID`) and `root`, permitting `Lock`, `Suspend`, `Reboot`, `Shutdown`, `SetPowerPolicy`, `SetEnergyCapMw`, and `SetBacklight` while refusing login/unlock/enrol; added `MAX_CONTROL_LINE` (4 KiB) bounded line reading in `serve()`.
  - Enforced **D2** in `Ostiarius::suspend()`: when a human session is active and unlocked, calls `lock_screen()` first and refuses suspend if locking fails. Zero changes to `portcullisd`.
- **`frescod/src/game_mode.rs`:** Added `FrescodRequest::{SetDisplayBlank,QueryIdleMs}`, `FrescodReply::{DisplayBlankOk,IdleMs}`, `KeepScreenOnState::forced_blank` (cleared on `tactus` user input), and `idle_ms()`, wired cleanly into `handle_request`.
- **`moderamen/` (`Cargo.toml`, `src/{proto,downstream,auth,power,acpi_probe,power_actuator,server,status,lib}.rs`, `src/bin/moderamend.rs`, `tests/power_policy.rs`, `tests/e2e_phase1.rs`, `examples/gm_e2e_probe.rs`):**
  - Added `PowerCoordinator` (`moderamen/src/power.rs`) owning **D1** auto-posture calculation (AC `5`, battery `3`, low-battery `<= 20%` `0`, manual `0..=10` override, thermal-critical `0`), AC/battery idle pipeline (`Active -> Dimmed -> Locked -> DisplayOff -> Suspended`), **D3** lock→`COMMIT_OFF` grace (`15 s` battery / `30 s` AC; immediate on lid close without external monitors; user input on `DisplayOff` repaints lock screen & restarts grace), Game Mode blank/sleep inhibition, and bounded TTL- & EOF-scoped client inhibitor leases (`MAX_INHIBITORS = 64`, `MIN_INHIBIT_TTL_MS = 1000`, `MAX_INHIBIT_TTL_MS = 3600000`).
  - Added `DEFAULT_POWER_SOCKET` (`/var/run/atrium/moderamen-power/moderamend-power.sock`) with per-UID capability gating in `auth::authenticate_power_connection` (`InhibitOnly` for active unlocked apps vs `Control` for `forum-bar`/`forum-wm`/`curia`/`vestibulum`/`root`), mirrored `PowerStatusSnapshot` in `StatusSnapshot.power`, added `acpi_probe::read_supply_state` (`hw.acpi.*`, `dev.acpi_lid.0.state`) + FreeBSD `DeviceWatcher` ACPI multiplexing in `server.rs`, single-shot `QueryIdleMs` sync before idle transitions (zero periodic idle polling), and `HostPowerActuator` (`ostiarius.sock` + `fresco-gamemode.sock`).

### Host, Licence & Cross-Build Verification
- `atrium-devevents`: **15 passed, 0 failed** (`cargo test --offline`).
- `portcullis/ostiarius`: **44 passed, 0 failed** (`cargo test --offline -p ostiarius`).
- `frescod/src/game_mode.rs`: **18 passed, 0 failed** (standalone `rustc --edition 2021 --test`).
- `moderamen`: **44 passed, 0 failed** (**22** lib + **6** `e2e_phase1` + **3** `power_policy` + **10** `security_and_lease` + **3** `state_machine`).
- `scripts/licence-audit.py`: `atrium-devevents` (**13 crate versions, 0 failing**) and `moderamen` (**39 crate versions, 0 failing**).
- `aarch64-unknown-freebsd` release cross-builds: `atrium-devevents --all-targets`, `ostiarius`, `moderamen --bin moderamend`, `frescod` (release + `--no-run` tests), and `tactus --bin tactusd` all clean (**0 errors**).
- **Next:** Phase 3B (`aura` 802.11 `SetPowerSave`, `vinculum` HCI Sniff Mode, Curia Power & Battery page, `forum-bar` battery status + Power Menu, `jaild.policy.toml`/`45-atrium-ostiarius.toml`/`60-atrium-moderamend.toml` socket/devfs wiring) followed by Phase 4 (`tessera_fs` `MNT_SUSPEND` + CAS cache purge, `kern_klp` suspend/resume + arm64 PoC cache clean, kmod `device_suspend`/`device_resume`, `frescod` resume recovery, arm64 PSCI).

---

## 11. Phase 3B As-Built (2026-12-17)

### Modified Files
- **`aura/aura-mlme/src/{sta.rs,main.rs,tests.rs}`:** Added `Req::SetPowerSave(PowerSave)` and `Station` power-save tracking (`power_save_enabled` default `true`, `power_save_active`), enabling 802.11 power save once `State::Up` completes, disabling around scans (`start_scan`, `begin_roam_scan`) and restoring in `roam_done`, resetting on `leave`/`kernel_disassociated`, and exposing `power-save [on|off]` and `status` control reporting.
- **`vinculum/vinculum-host/src/{lib.rs,classic.rs}`, `vinculum/vinculum-host/tests/host.rs`, `vinculum/vinculum-hci/src/allow.rs`:** Added BR/EDR HCI Sniff Mode policy (`SNIFF_IDLE_MS = 5_000`, `SNIFF_{MIN,MAX}_INTERVAL`, `SNIFF_{ATTEMPT,TIMEOUT}`) keyed off post-encryption `last_acl_ms`, `ModeChange` event tracking, `Tag::Sniff` failure backoff (`UnsupportedRemoteOrLmpFeature` disables retries for that link), automatic `ExitSniffMode` before outbound L2CAP ACL transmission, `deadline()` integration, and allowlist verification for `0x0803` (`SniffMode`) and `0x0804` (`ExitSniffMode`).
- **`forum-bar/src/{power.rs,game_mode.rs,main.rs}`, `forum-bar/examples/gm_bar_probe.rs`:** Added `PowerShown` (`PowerPosture`, `PowerAction`, `PowerMenuAction`) fed by a single shared `moderamend-status.sock` subscriber (`follow_status_and_power_with_waker`), replaced the static `BATTERY_CHARGING` placeholder with a live `MenuButton` + optional `%` readout (`PLUGS_CONNECTED`, `BATTERY_CHARGING`, `BATTERY_HIGH`), added `"Sleep"` to the narrow overflow menu, and dispatched bounded `[u32 LE len][JSON]` requests to `/var/run/atrium/moderamen-power/moderamend-power.sock` with zero `accent_fill` CTAs.
- **`curia/src/{power.rs,lib.rs,view.rs,main.rs}`, `curia/tests/{chrome,details_label_wire}.rs`:** Added `Which::Power` (`ph::LIGHTNING`) with Status, Performance Posture (`Auto`/`Low Power`/`Balanced`/`Performance`), AC & Battery idle presets (including **D3** `15 s` battery / `30 s` AC lock-to-display-off grace), dim/normal backlight % presets, and Lock/Sleep actions, backed by a bounded `moderamend-power.sock` client and worker thread within the `<= 1` `accent_fill` CTA budget.
- **`etc/atrium.devfs.rules`, `etc/jaild.policy.toml`, `moderamen/etc/services.d/60-atrium-moderamend.toml`, `portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml`, `portcullis/ostiarius/etc/session.d/org.atrium.{forum-bar,forum-wm,vestibulum}.toml`, `portcullis/portcullisd/src/system_services.rs`, `portcullis/portcullisd/tests/shipped_manifests.rs`:** Added `[atrium_ostiarius=35]` (`/dev/backlight*` unhide) pinned to `atrium-ostiarius` (`uid 50093`), `moderamen-power` socket pre-bind (`65059:65059`, `0666`) and `rw_nullfs`/`ro_nullfs` mounts, and session `ro_nullfs` mounts for `moderamen-power` (zero production code changes in `portcullisd`).

### Host, Licence & Cross-Build Verification
- `aura-mlme`: **16 passed, 0 failed** (`cargo test --offline -p aura-mlme`).
- `vinculum`: `vinculum-host` **39 passed, 0 failed** (**9** unit + **14** `host` + **3** `l2cap` + **13** `security`) and `vinculum-hci` `--lib` **21 passed, 0 failed**.
- `forum-bar`: **47 passed, 0 failed** (**4** lib + **43** bin).
- `curia`: **96 passed, 0 failed** (**89** lib + **6** `chrome` + **1** `details_label_wire`).
- `portcullis`: `jaild-policy` **20 passed, 0 failed** (**16** unit + **4** `deploy_merge`), `portcullisd --lib -- system_services` **25 passed, 0 failed** (including `shipped_power_manifests_pass_the_shipped_policy`), `jaild --lib exec_accepts_every_gid_the_shipped_manifests_use` **1 passed**, and `portcullisd --target aarch64-unknown-freebsd --no-run --test shipped_manifests` compiled clean.
- `scripts/licence-audit.py --offline`: `forum-bar curia` (**293 crate versions, 0 failing, 0 not checked**); `aura vinculum forum-bar curia` (**358 crate versions, 0 failing, 2 pre-existing unchecked** `ccm 0.5.0`, `md4 0.10.2`).
- `aarch64-unknown-freebsd` release cross-builds: `aura-mlme`, `vinculumd`, `forum-bar`, and `curia` all clean (**0 errors**).
- **Next:** Phase 4 (`tessera_fs` `MNT_SUSPEND` + CAS cache purge, `kern_klp` suspend/resume + arm64 PoC cache clean, kmod `device_suspend`/`device_resume`, `frescod` resume recovery, arm64 PSCI) and live VM/R9700 verification.

---

## 12. Phase 4A As-Built (2026-12-17)

### Modified Files
- **`atrium-tessera/kmod/tessera_fs.c`:** Added `MNT_SUSPEND` quiesce handling to `tessera_sync_impl()` (`tmp_->suspending` callout/taskqueue gating across `flush_co`/`journal_log_co`/pressure triggers without destroying taskqueues, draining `flush_tq`, `journal_tq`, `gc_tq` via `gc_abort`, and `repack_tq` outside `flush_mtx`, forcing final `tessera_fs_flush()`, rotating/checkpointing the journal, and flushing `devvp`), split `tessera_cas_cache_purge()` (`zfree` zeroing of decrypted `be->bytes` and pack/loc eviction while keeping mutexes intact) out of `tessera_cas_cache_drain()`, implemented `.vfs_susp_clean` (`tessera_susp_clean_impl`), registered `power_suspend` (`tessera_power_suspend_cb`) to purge decrypted CAS read caches on `MNT_RDONLY` mounts skipped by `suspend_all_fs()`, and added `kern.tessera.suspend_count` / `kern.tessera.suspend_cas_purges`.
- **`freebsd-src/usr/src/sys/kern/kern_klp.c` & `freebsd-src/usr/src/sys/{arm64,amd64}/{include,arm64,amd64}/klp_machdep.{h,c}`:** Added `klp_md_clean_text_poc()` (arm64 `cpu_dcache_wb_range` + `dsb(sy)`) and `klp_md_sync_text()` (arm64 `cpu_icache_sync_range`), serialized KLP mutations & `klp_reap_task` against `power_suspend_early` (`klp_power_suspend_cb` waits on `klp_busy`, cancels `klp_reap_task`, and cleans patched text/veneers to PoC) and `power_resume` (`klp_power_resume_cb` re-syncs I-cache, runs `klp_md_sync_cpus()`, clears `klp_busy`, and re-arms the reaper when retired patches/veneers remain), and added `kern.klp.suspend_count`.
- **`freebsd-src/usr/src/sys/dev/psci/psci.{h,c}`, `arm64/arm64/machdep.c`, `dev/acpica/acpi.c`, `arm64/acpica/acpi_wakeup.c`:** Added `PSCI_FNID_SYSTEM_SUSPEND` (`0xc400000e`), `psci_cpu_suspend()`, `psci_system_suspend_supported()`, and `psci_system_suspend()`; implemented `cpu_flush_dcache()` via `cpu_dcache_wb_range()`; enabled `PSCI CPU_SUSPEND` idle retention in `arm64` `cpu_idle()` (`machdep.psci_idle` tunable + `machdep.psci_idle_entries` counter, auto-disabling on firmware error); enabled `POWER_STYPE_SUSPEND_TO_IDLE` and `do_idle()` on `arm64` in `dev/acpica/acpi.c`; and added `bootverbose` PSCI suspend diagnostics in `arm64/acpica/acpi_wakeup.c`.

### Host & Cross-Compile Verification
- `sh scripts/core-host-tests.sh`: **48 passed, 0 failed** (`24` plain + `24` ASan/UBSan + fuzz replays).
- `clang -target aarch64-unknown-freebsd16.0 -D_KERNEL -Wall -Werror` against `ATRIUM-NODEBUG`: `kern_klp.c`, `arm64/klp_machdep.c`, `dev/psci/psci.c`, `arm64/machdep.c`, `dev/acpica/acpi.c` (`-Wno-pointer-sign`), `arm64/acpi_wakeup.c`, and `tessera_fs.c` (`-DKLD_MODULE -DTESSERA_KERNEL=1 -DTESSERA_RUST_DECODE -D__printf__=__freebsd_kprintf__ -Wno-pointer-sign -Wno-error=unused-function`) all compiled with **0 errors and 0 warnings in modified code**.
- `clang -target x86_64-unknown-freebsd16.0 -D_KERNEL -Wall -Werror` against `amd64` `ATRIUM-NODEBUG`: `kern_klp.c`, `amd64/klp_machdep.c`, and `dev/acpica/acpi.c` (`-Wno-pointer-sign`) all compiled with **0 errors and 0 warnings**.
- **Next:** Phase 4B (Atrium kmods `device_suspend`/`device_resume` across `atrium_gpu_amd*`, `aura`, `carillon-kmod`, `fresco-kmod`, `atrium_zram`, and `frescod` resume recovery), then Phase 5 soak & live VM/R9700 verification.

---

## 13. Phase 4B As-Built (2026-12-17)

### Modified Files
- **`atrium-gpu-amd/{atrium_gpu_amd.h,smu.c,si_client.c,pci.c,module.c}`, `atrium-gpu-amd/display/display_dev.c`:** Added `device_suspend`/`device_resume` across the PCI base (`atrium_gpu_amd_pci`), GPU child (`atrium_gpu_amd`, branching `amd_is_si()` between `amd_si_client_{suspend,resume}` on silicon and `amd_gpu_reset_{prepare,restore}` on gpusim), and display child (`atrium_gpu_amd_display` draining `fence_task`, ACKing HPD/DCN IRQs, and re-applying `amd_display_reset_restore`), plus `amd_si_{suspend,resume}` (draining `watch`/`gfxoff`/`lease`/`submit_idle`/`energy` tasks, calling `si_down` + `SMU_PREPARE_MP1_FOR_UNLOAD`, disabling IH7 & PCI bus mastering, re-initializing PSP/SMU/MES on resume without burning `si->reinits` fault budget) and `si_uq_poll` `suspending` guard.
- **`atrium-kmod/atrium_virtio_gpu.c`:** Added `atrium_virtio_gpu_{suspend,resume}` saving/restoring `vblank_active[]` under `vblank_mtx`, draining `vblank_co[]`/`vblank_tq`, toggling `virtqueue_{disable,enable}_intr(ctrl_vq)`, and waking `vblank_cv[]` waiters on resume.
- **`carillon-kmod/carillon.c` & `fresco-kmod/fresco.c`:** Added `carillon_{suspend,resume}` (mask/clear BAR0 interrupts, set `sc->suspended`, disable/enable PCI bus mastering, wake `db_seq` waiters) and `fresco_{suspend,resume}` (`callout_drain(&sc->poll_co)`, mask/unmask `IVSHMEM_REG_INTRMASK`, toggle PCI bus mastering, re-arm `fresco_poll_cb` & wake kqueue/select listeners when `slot_in_use != 0`).
- **`atrium-zram/atrium_zram.c`:** Registered `power_suspend`/`power_resume` (`zram_power_{suspend,resume}` draining `zram_wb_callout`/`zram_wb_tq`/`zram_refill_task`, guarding `zram_wb_tick`/`zram_wb_kick` on `zram_suspending`, re-arming writeback if `zram_bk_usable()`), plus read-only `kern.zram.suspends` sysctl.
- **`aura/kmod/wlan/aura_wlan.c`:** Registered `power_suspend`/`power_resume` across `aura_radios`, setting `w->suspended` under `AURA_LOCK` (returning `ENETDOWN` cleanly on `aura_transmit`) and waking control nodes on resume.
- **`frescod/src/{game_mode.rs,main.rs,bootfb_scanout/mod.rs}`:** Added monotonic `KeepScreenOnState::resume_gen` bumped on every `SetDisplayBlank { blank: false }` wake/resume transition so `frescod` both re-lights `COMMIT_OFF` heads (or forces full-frame BootFb repaint via `presented_first = false`) and repaints the lock screen immediately on wake even if blanking had not toggled.

### Host & Cross-Compile Verification
- `atrium-gpu-amd/rs-host-tests`: **28 passed, 0 failed** (`cargo test --offline`).
- `frescod/src/game_mode.rs`: **19 passed, 0 failed** (standalone `rustc --edition 2021 --test`).
- `clang -target aarch64-unknown-freebsd16.0 -D_KERNEL -DKLD_MODULE -Wall -Werror` against `ATRIUM-NODEBUG`: `pci.c`, `module.c`, `smu.c`, `si_client.c`, `display_dev.c`, `atrium_virtio_gpu.c`, `carillon.c`, `fresco.c`, `atrium_zram.c`, and `aura_wlan.c` all compiled with **0 errors and 0 warnings**.
- `frescod`: `cargo build --offline --release --target aarch64-unknown-freebsd --bin frescod` clean (**0 errors**).
- **Next:** Phase 5 (automated multi-cycle KLP + idle-wakeup + suspend/resume + Tessera scrub soak gate) and live VM/R9700 verification against rebuilt kernel/kmod images.

---

## 14. Phase 5 Soak Gate & FDT PSCI s2idle As-Built (2026-12-17)

### Additional Kernel & Devfs Plumbing
- **`freebsd-src/usr/src/sys/sys/power.h`:** Defined `POWER_PM_TYPE_PSCI` (`0x02`) alongside `POWER_PM_TYPE_ACPI`.
- **`freebsd-src/usr/src/sys/dev/psci/psci.c`:** Implemented `psci_pm_func(POWER_CMD_SUSPEND, POWER_STYPE_SUSPEND_TO_IDLE)` with atomic re-entry guard (`psci_suspending`), full FreeBSD suspend/resume sequence (`power_suspend_early` -> `stop_all_proc()` -> `suspend_all_fs()` -> `power_suspend` -> `sched_bind(CPU 0)` -> `bus_topo_lock()` -> `DEVICE_SUSPEND(root_bus)` -> `suspendclock()`/`cpu_idle(0)`/`resumeclock()` when `debug.psci.suspend_bounce == 0` -> `DEVICE_RESUME(root_bus)` -> `resume_all_fs()` -> `resume_all_proc()` -> `power_resume`), `debug.psci.suspend_bounce` (`CTLFLAG_RW`), `kern.psci.suspend_count` (`CTLFLAG_RD`), and `SYSINIT(psci_pm_reg, SI_SUB_KICK_SCHEDULER, ...)` registering `POWER_PM_TYPE_PSCI` only when `power_pm_get_type() == POWER_PM_TYPE_NONE` (preserving `POWER_PM_TYPE_ACPI` on ACPI arm64 boots).
- **`etc/atrium.devfs.rules`:** Added `add path 'power' unhide` and `add path 'power' mode 0660 user 0 group 50093` under `[atrium_ostiarius=35]` so jailed `ostiarius` can invoke `PIOTRANSITION` on `/dev/power` without root.

### Automated Phase 5 Gate (`scripts/power-sleep-soak-gate.sh`)
- **`sh scripts/power-sleep-soak-gate.sh --host-only`:** **10 ok, 0 failed** (`core_host_tests` 48/48, `moderamen_tests` 44/44, `ostiarius_tests` 44/44, `policy_and_manifests` `20+25+1`, `aura_mlme_tests` 16/16, `vinculum_tests` `39+21`, `frescod_game_mode_tests` 19/19, `forum_bar_tests` 47/47, `curia_tests` 96/96, `licence_audit` 0 failing).
- **`sh scripts/power-sleep-soak-gate.sh` (live Vaahana `arm64` HVF, Mac load `3.63 -> 3.65`, evidence in `scratch/power-sleep-soak/`):** **17 ok, 0 failed**:
  - Cross-built & booted modified `ATRIUM-NODEBUG` kernel (`Laminar` scheduler, object tree cloned to `~/atrium-vm/power-soak-obj`) and loaded `tessera_fs.ko` + `atrium_zram.ko`.
  - Verified live sysctls (`kern.power.supported_stype=suspend_to_idle`, `debug.psci.suspend_bounce`, `kern.psci.suspend_count`, `machdep.psci_idle`, `machdep.psci_idle_entries`, `kern.klp.{suspend_count,retired_count,retired_reaped}`, `kern.sched.{power_policy,energy_cap_mw}`, `kern.tessera.suspend_{count,cas_purges}`, `kern.zram.suspends`) and `atrium-jaild check-policy` + rulesets 34/35.
  - Formatted & mounted a 32 MiB Tessera image (`mkfs-tessera`), seeded `seed.dat`, warmed reads, and applied live KLP patch `power_soak_v1.klp.ko` (`kern.supported_archs`: `'aarch64'` -> `'aarch64 power_soak_v1'`).
  - Measured 3 separate 3-second quiet `vmstat -i` windows (`40/s`, `23/s`, `19/s` on 4-vCPU HVF with no cpufreq backend).
  - Started `atrium-moderamend` as `_moderamen` (uid `65059`) and ran `power-ipc-probe` verifying live `SetPosture` (`5 -> 0 -> 5`) and `AcquireInhibit` + automatic `EOF` release (`0 -> 1 -> 0`) both before and after all sleep cycles.
  - Executed **3 consecutive suspend/resume bounce cycles** via `/usr/local/bin/zzz` (`PIOTRANSITION` with `debug.psci.suspend_bounce=1`): all 5 kernel/kmod suspend counters stepped deterministically `0 -> 1 -> 2 -> 3` (`kern.psci.suspend_count`, `kern.klp.suspend_count`, `kern.tessera.suspend_count`, `kern.tessera.suspend_cas_purges`, `kern.zram.suspends`), `power_soak_v1` remained active across every wake, and every Tessera file SHA-256 matched.
  - Reverted `kern-mib-power-soak-v1` (`active_count=0`, `transitions_ok=2`, `retired_count=0`, `kern.supported_archs='aarch64'`), unmounted & verified offline `tessera-fsck` (`generation: 9`, `inodes: 5`, `packs: 8`, **`result: CLEAN — no inconsistencies found`**), confirmed zero kernel/daemon panics, clean PSCI `SYSTEM_OFF` poweroff (`rc=0`), and automatic disposable `.raw`/`.tar` cleanup.

### Remaining Deferred Follow-Up
- **Physical silicon/display validation:** Bare-metal R9700 suspend/resume (`atrium_gpu_amd*` + physical CRTC wake repaint + GfxOff wattage + `< 5` wakeups/s on real `cpufreq` hardware) awaits physical hardware slot.

---

## 15. D4 Dynamic `RoutingBackend` & Energy Surface As-Built (2026-12-17)

### Modified / Added Files
- **`aqueduct-gpu-host/src/energy_surface.rs` & `lib.rs`:** Added pure kernel-to-router mappers (`route_mode_from_power_policy`: `0..=2 -> Battery`, `3..=7 -> Balanced`, `8.. -> Perf`; `gpu_state_from_telemetry` from `gfx_holds`/`gfx_busy_pct`/`gfx_mhz`), the `EnergySurface` trait + `SysctlEnergySurface` (reading `kern.sched.effective_power_policy` fallback `kern.sched.power_policy` and `dev.atrium_gpu_amd_pci.0.power.*` on `target_os = "freebsd"`, returning `None` elsewhere), and auto-probed `detect_cpu_profile()` / `detect_device_profile(t3_identity)` (`cpu_profile_from_probe`, `device_profile_from_probe`, `gpu_power_model_from_probe`) with safe generic fallbacks when silicon telemetry is absent.
- **`aqueduct-gpu-host/src/router.rs`:** Added live `Router::{mode, set_mode}`, `GpuPowerModel::{with_idle_timeout_s, idle_timeout_s, sync_observed_state}`, and `FrameRouter::{mode, set_mode, sync_gpu_state}` setters, and updated `SurfaceRouter::record` to reset `stable_streak` on dissenting verdicts (`verdict != s.tier`) so a live posture transition immediately wakes settled Tier-2 surfaces.
- **`aqueduct-gpu-host/src/routing_backend.rs`:** Wired optional `EnergySurface` with slow 250 ms polling (`ENERGY_REFRESH_INTERVAL`, never per-frame syscalls), `with_energy_surface()`, `route_mode()`, `set_route_mode()`, `energy_refreshes()`, `refresh_energy_surface()`, and immediate decimation bypass (`energy_dirty`) on policy/residency transitions while preserving `drain_to_home()` override precedence.
- **`aqueduct-gpu-host/src/bin/main.rs`:** Selected native `Rdna4DirectBackend`/`Rdna4Backend` on FreeBSD (or `MoltenVkBackend` off-FreeBSD) with `SoftwareBackend` fallback for `BackendKind::Routing`, replaced hardcoded Apple M4 Max / `RouteMode::Perf` defaults with auto-probed CPU/GPU profiles and live `SysctlEnergySurface` (default `--route auto`), and added `--device-profile auto` + `--route auto`.

### Verification (`aqueduct-gpu-host`)
- `python3 scripts/licence-audit.py --offline aqueduct-gpu-host`: **1 lockfile, 163 crate versions, 0 failing, 0 not checked**.
- `cargo test --locked --lib -- --skip moltenvk::tests`: **255 passed, 0 failed** (2 ignored, 11 `moltenvk::tests` filtered; includes 4 `energy_surface::tests`, `frame_router_dynamic_mode_and_live_gpu_state_shift_verdict`, and `dynamic_energy_surface_migrates_between_tier2_and_tier3`).
- `cargo test --locked --test gpu_hotswap --test routing_live`: **7 passed, 0 failed** (`gpu_hotswap`) + **3 passed, 0 failed** (`routing_live`).
- `cargo check --locked --target aarch64-unknown-freebsd --lib --bins` and `cargo check --locked --lib --bins`: clean (`0` errors).

---

## 16. D2 Per-Persona "Lock persona on sleep" Toggle As-Built (2026-12-17)

### Modified Files
- **`arca/arca-store/src/store.rs` & `arca/arca-store/tests/gates.rs`:** Added per-persona lock/unlock state (`locked_personas: HashMap<String, Vec<[u8; 16]>>`), `Store::{is_persona_locked, lock_persona, unlock_persona}`, shared `insert_loaded_group` helper, and `Error::Locked` guards across `add`, `locate` (`meta`/`release`/`update`/`set_flags`/`set_scope`/`delete`), `list`, `forget`, `forget_persona`, and `rotate_persona_secret`; cleared `locked_personas` on full `Store::lock` / `install_unlocked_keys`. Added 3 gates verifying isolated persona eviction, TPM wrapping-secret eviction/verification on unlock even while another persona remains locked, and full-store lock clearing (`27/27`).
- **`arca/arcad/src/{proto.rs,tpm.rs,handles.rs,server/mail_refresh.rs,client.rs,server.rs}` & `arca/arcad/tests/volume.rs`:** Added Vestibulum ops `op::V_LOCK_PERSONA` (`0x48`) and `op::V_UNLOCK_PERSONA` (`0x49`), `TpmRuntime::unseal_persona_secret` (sharing `unseal_persona_blob`), `Handles::lock_persona`, `Lease::belongs_to_persona`, per-persona `group_keys: HashMap<String, Vec<(String, [u8; 16])>>`, `volume_store` locked check, `VestibulumLink::{lock_persona, unlock_persona}`, fail-closed `TKEY_DROP` before locking, and `TKEY_LOAD` reload on unlock (`19/19` lib + `17/17` `volume`).
- **`portcullis/{portcullis-overlay/src/lib.rs,portcullis-ipc/src/lib.rs,portcullisd/src/{background.rs,background_run.rs,main.rs}}`:** Added generic per-persona overlay teardown (`persona_places`, `teardown_persona`, `teardown_persona_forced`), optional `persona: Option<String>` on `Request::SessionEnded`, `background::Registry::stop_persona` (+ `State::Stopped` handling in `on_exit`), and `persona_ended` sharing `unmount_with_retries` in `portcullisd` with zero sleep/power/Curia logic (`portcullis-ipc` `10/10`, `portcullis-overlay` `8/8`, `portcullisd` `--lib` `123/123`).
- **`portcullis/ostiarius/src/{lib.rs,main.rs}`:** Added `Launcher::persona_ended`, `SecretVault` seam + `with_secret_vault`, in-memory `lock_personas_on_sleep` / `sleep_locked_personas` maps, `set_lock_personas_on_sleep` (`MAX_LOCK_PERSONAS = 8`, `valid_person_persona`), `Request::SetLockPersonasOnSleep` (`Access::Full` and `Access::Power`, denied on `Access::LockOnly`), fail-closed `suspend()` sequence (`lock_screen` -> `persona_ended` -> `arca.lock_persona` -> `power.suspend`), post-unlock `unlock_sleep_personas` on `Request::Unlock` and `unlock_with_sigillum(&mut self)`, `logout()` cleanup, and daemon `.with_arca(...)` wiring via `$ARCA_SOCKET` (`47/47`).
- **`moderamen/src/{proto.rs,power.rs,power_actuator.rs,server.rs}` & `moderamen/tests/power_policy.rs`:** Added `MAX_LOCK_PERSONAS = 8`, `valid_persona_name`, `PowerStatusSnapshot::lock_personas_on_sleep`, `PowerFrame::SetPersonaLockOnSleep`, per-owner `lock_personas_on_sleep` policy in `PowerCoordinator`, `OstiariusPowerReq::SetLockPersonasOnSleep` with `15 s` suspend timeout in `HostPowerActuator`, and fail-closed pre-suspend sync on both `UserPowerAction::Suspend` and idle/lid `SuspendSystem` (`46/46`).
- **`curia/src/{power.rs,view.rs}` & `curia/tests/chrome.rs`:** Added `lock_personas_on_sleep` parsing, `PowerWant::SetPersonaLockOnSleep`, `15 s` suspend timeout, validated JSON framing, and **"Persona sleep security"** section card on `Which::Power` (`Look::Active` `"Lock on sleep"` / `Look::Secondary` `"Keep open"`, `0` `accent_fill` CTAs) (`98/98`).

### Verification
- `arca-store`: **27/27** (`3` lib + `23` `gates` + `1` `state_machine`).
- `arcad`: **19/19** lib + **17/17** `tests/volume.rs`.
- `portcullis`: `ostiarius` **47/47**, `portcullis-ipc` **10/10**, `portcullis-overlay` **8/8**, `portcullisd --lib` **123/123**.
- `moderamen`: **46/46** (`23` lib + `6` `e2e_phase1` + `4` `power_policy` + `10` `security_and_lease` + `3` `state_machine`).
- `curia`: **98/98** (`90` lib + `7` `chrome` + `1` `details_label_wire`).
- `python3 scripts/licence-audit.py --offline arca/arca-store arca/arcad portcullis moderamen curia`: **7 lockfiles, 365 crate versions, 0 failing, 0 not checked**.
- `aarch64-unknown-freebsd` release cross-builds: `arcad`, `portcullisd`, `ostiarius`, `moderamend`, and `curia` all clean (**0 errors**).
- `sh scripts/power-sleep-soak-gate.sh --host-only`: **10 ok, 0 failed**.
- `sh scripts/power-d2-persona-lock-vm-check.sh` (**live FreeBSD 16 `arm64` HVF Vaahana VM gate**, evidence in `scratch/power-d2-persona-lock/`): **14 ok, 0 failed**:
  - Booted `ATRIUM-NODEBUG` (`Laminar`) + `tessera_fs.ko` (`/dev/tesserakeys`, `/dev/power`, `debug.psci.suspend_bounce=1`).
  - Launched real guest `atrium-jaild`, `portcullisd` (PAM `/etc/pam.d/atrium-login`), `arcad` (`ARCA_VESTIBULUM_UID=50093`, `ARCA_SERVICES=atrium-volumes=65060`), `ostiarius --serve-prod` (`_ostiarius` uid `50093`, real `vestibulum_gate`), and `moderamend` (`_moderamen` uid `65059`).
  - Authenticated `alice` via `org.atrium.vestibulum` (uid `50002`), minted and loaded live Tessera sealed key groups `personal` (`101`), `work` (`102`), `school` (`103`) via `arcad` (`VK_MINT` -> `TKEY_LOAD`), and mounted real `work`/`school` per-app Tessera overlays alongside live `work` (`50011`) and `school` (`50012`) processes.
  - Verified `moderamend-power.sock` denies `SetPersonaLockOnSleep` from `InhibitOnly` (`uid 50011`), accepts from `org.atrium.curia` (`uid 50010`), reports `lock_personas_on_sleep: ["work"]`, and drives full `RequestAction::Suspend` (`moderamend -> ostiarius -> lock_screen + portcullisd::SessionEnded(alice, Some("work")) + arcad::V_LOCK_PERSONA -> TKEY_DROP + /usr/sbin/zzz` PSCI bounce `kern.psci.suspend_count +1`, `kern.tessera.suspend_count +2`).
  - Verified post-wake (locked): `work` process killed & overlay unmounted while `school` process & overlay remained live; `work/secret.txt` returned `open_errno=13 (Permission denied)` (`EACCES`, key group `102` `locked`) while `personal`/`school` SHA-256 matched; `arcad` `VK_LOAD` rejected `work` with `status::LOCKED (2)` and accepted `school` with `status::OK (0)`.
  - Verified `ostiarius` `Unlock` cleared `session-locked` and drove `V_UNLOCK_PERSONA` (`TKEY_LOAD`), immediately restoring `group 102 ... volume-groups open` and exact matching `work/secret.txt` SHA-256, followed by clean unmounts, `tessera-fsck` `CLEAN`, zero kernel/daemon panics, clean `shutdown -p now`, and disposable disk cleanup.
