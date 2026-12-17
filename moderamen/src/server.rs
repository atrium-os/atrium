//! Event-loop server for `moderamend` (`docs/spec/game-mode.md` §§2, 11).
//!
//! Serves:
//! - `/var/run/atrium/moderamen-wm/moderamend-wm.sock` (`forum-wm` control socket)
//! - `/var/run/atrium/moderamen-status/moderamend-status.sock` (read-only status socket)
//!
//! Enforces peer authentication immediately on `accept` before reading any
//! untrusted byte, caps per-connection buffers at `4 + MAX_FRAME_BYTES`, and
//! ticks timers every `50–250 ms` so seat locks, heartbeat timeouts, focus-loss
//! debounces, and downstream TTL refreshes fire cleanly without blocking.

use std::io::{self, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use portcullis_peer::AppRegistry;

use crate::auth::{
    authenticate_power_connection, authenticate_wm_connection, PowerAccess, PowerPeer, WmPeer,
};
use crate::downstream::DownstreamSink;
use crate::identity::{
    apply_user_config_to_lease, resolve_keep_responsive_uids, IdentityProvider,
};
use crate::lease::{LeaseConfig, LeaseCoordinator};
use crate::power::{PowerAction, PowerCoordinator};
use crate::power_actuator::{NoopPowerActuator, PowerActuatorSink};
use crate::proto::{
    bound_reason, write_frame, AcpiSupplyState, FocusLease, IdleTimeouts, PowerFrame, PowerReply,
    StatusSnapshot, UserPowerAction, WmFrame, WmReply, MAX_FRAME_BYTES,
};
use crate::seat;
use crate::status::StatusHub;
use crate::user_config;

/// Maximum simultaneous authenticated `forum-wm` connections.
pub const MAX_WM_CONNECTIONS: usize = 16;

/// Maximum simultaneous authenticated `moderamend-power.sock` connections.
pub const MAX_POWER_CONNECTIONS: usize = 32;

/// Maximum frames drained from one connection in a single poll turn.
const MAX_FRAMES_PER_TURN: usize = 16;

/// Poll timeout while a lease is active (fast seat-lock & heartbeat check).
const ACTIVE_POLL_MS: libc::c_int = 50;

/// Poll timeout while idle.
const IDLE_POLL_MS: libc::c_int = 250;

/// Runtime configuration for the `moderamend` server loop.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub wm_socket: PathBuf,
    pub status_socket: PathBuf,
    pub registry_path: PathBuf,
    pub seat_path: PathBuf,
    pub lease: LeaseConfig,
}

/// Optional power-authority configuration passed to [`run_server_with_power`].
pub struct PowerServerOptions {
    pub power_listener: Option<UnixListener>,
    pub initial_supply: AcpiSupplyState,
    pub timeouts: IdleTimeouts,
    pub watch_acpi: bool,
}

impl Default for PowerServerOptions {
    fn default() -> Self {
        Self {
            power_listener: None,
            initial_supply: AcpiSupplyState::default(),
            timeouts: IdleTimeouts::default(),
            watch_acpi: false,
        }
    }
}

/// Non-blocking bounded frame accumulator for a single framed JSON connection.
///
/// Validates the 4-byte `[u32 LE]` length header *before* buffering a full body,
/// and never buffers more than `4 + MAX_FRAME_BYTES`.
pub struct BoundedFrameBuffer<T = WmFrame> {
    buf: Vec<u8>,
    max_frame: u32,
    _marker: std::marker::PhantomData<fn() -> T>,
}

enum ReadStep<T> {
    Frames(Vec<T>),
    Eof,
}

impl BoundedFrameBuffer<WmFrame> {
    pub fn new(max_frame: u32) -> Self {
        Self::new_for(max_frame)
    }
}

impl<T: serde::de::DeserializeOwned> BoundedFrameBuffer<T> {
    pub(crate) fn new_for(max_frame: u32) -> Self {
        Self {
            buf: Vec::new(),
            max_frame: max_frame.min(MAX_FRAME_BYTES),
            _marker: std::marker::PhantomData,
        }
    }

    fn read_available(&mut self, stream: &mut UnixStream) -> io::Result<ReadStep<T>> {
        let max_buf = 4usize.saturating_add(usize::try_from(self.max_frame).unwrap_or(0));
        let mut chunk = [0u8; 4096];
        let mut eof = false;

        loop {
            if self.buf.len() >= 4 {
                let len = self.check_header_len()?;
                let total = 4usize.saturating_add(len);
                if self.buf.len() >= total {
                    break;
                }
            }
            let room = max_buf.saturating_sub(self.buf.len());
            if room == 0 {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "frame buffer exhausted",
                ));
            }
            let want = chunk.len().min(room);
            let slice = chunk
                .get_mut(..want)
                .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunk slice error"))?;
            match stream.read(slice) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    if let Some(data) = slice.get(..n) {
                        self.buf.extend_from_slice(data);
                    }
                    if self.buf.len() >= 4 {
                        let _ = self.check_header_len()?;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        let mut frames = Vec::new();
        while frames.len() < MAX_FRAMES_PER_TURN && self.buf.len() >= 4 {
            let len = self.check_header_len()?;
            let total = 4usize.saturating_add(len);
            if self.buf.len() < total {
                break;
            }
            let payload = self
                .buf
                .get(4..total)
                .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "frame bounds error"))?;
            let frame = serde_json::from_slice::<T>(payload).map_err(|e| {
                io::Error::new(ErrorKind::InvalidData, format!("malformed frame json: {e}"))
            })?;
            frames.push(frame);
            self.buf.drain(..total);
        }

        if eof && frames.is_empty() {
            Ok(ReadStep::Eof)
        } else {
            Ok(ReadStep::Frames(frames))
        }
    }

    fn check_header_len(&self) -> io::Result<usize> {
        let hdr = self
            .buf
            .get(..4)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing header"))?;
        let raw = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        if raw == 0 || raw > self.max_frame {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("frame length {raw} outside 1..={}", self.max_frame),
            ));
        }
        usize::try_from(raw)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "frame length exceeds usize"))
    }
}

struct WmConn {
    id: u64,
    peer: WmPeer,
    stream: UnixStream,
    buf: BoundedFrameBuffer<WmFrame>,
}

struct PowerConn {
    id: u64,
    peer: PowerPeer,
    stream: UnixStream,
    buf: BoundedFrameBuffer<PowerFrame>,
}

/// Serve `moderamend` until `stop` becomes `true`.
///
/// Uses `atrium_listen::listener` so supervisor-inherited sockets (`ATRIUM_LISTEN_FDS`)
/// and standalone/test binds work identically.
pub fn run_server(
    cfg: ServerConfig,
    identity: &dyn IdentityProvider,
    downstream: &mut dyn DownstreamSink,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (wm_listener, wm_origin) = atrium_listen::listener(&cfg.wm_socket)?;
    if wm_origin == atrium_listen::Origin::Bound {
        std::fs::set_permissions(&cfg.wm_socket, std::fs::Permissions::from_mode(0o666))?;
    }
    let (status_listener, status_origin) = atrium_listen::listener(&cfg.status_socket)?;
    if status_origin == atrium_listen::Origin::Bound {
        std::fs::set_permissions(&cfg.status_socket, std::fs::Permissions::from_mode(0o666))?;
    }
    run_server_on_listeners(cfg, wm_listener, status_listener, identity, downstream, stop)
}

/// Serve `moderamend` on already-bound listeners (useful for tests with ephemeral sockets).
pub fn run_server_on_listeners(
    cfg: ServerConfig,
    wm_listener: UnixListener,
    status_listener: UnixListener,
    identity: &dyn IdentityProvider,
    downstream: &mut dyn DownstreamSink,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let mut noop = NoopPowerActuator;
    run_server_with_power(
        cfg,
        wm_listener,
        status_listener,
        PowerServerOptions::default(),
        identity,
        downstream,
        &mut noop,
        stop,
    )
}

fn current_snapshot(
    cfg: &ServerConfig,
    coordinator: &LeaseCoordinator,
    power_coord: &PowerCoordinator,
    power_enabled: bool,
    now: Instant,
) -> StatusSnapshot {
    let base = coordinator.status_snapshot();
    if power_enabled {
        let owner = active_seat_owner(&cfg.seat_path);
        base.with_power(power_coord.status_snapshot_for(now, owner.as_deref()))
    } else {
        base
    }
}

fn active_seat_owner(seat_path: &std::path::Path) -> Option<String> {
    seat_path.to_str().and_then(portcullis_peer::seat::active_at)
}

fn is_seat_locked(seat_path: &std::path::Path) -> bool {
    seat_path
        .to_str()
        .is_some_and(portcullis_peer::seat::is_locked_at)
}

fn execute_suspend_with_persona_sync(
    seat_path: &std::path::Path,
    power_coord: &PowerCoordinator,
    power_actuator: &mut dyn PowerActuatorSink,
) -> io::Result<()> {
    if let Some(owner) = active_seat_owner(seat_path) {
        let personas = power_coord.lock_personas_for(Some(&owner));
        if !personas.is_empty() {
            power_actuator.execute(&PowerAction::SetLockPersonasOnSleep { owner, personas })?;
        }
    }
    power_actuator.execute(&PowerAction::SuspendSystem)
}

fn dispatch_power_actions(
    actions: &[PowerAction],
    power_actuator: &mut dyn PowerActuatorSink,
) {
    for action in actions {
        if let Err(e) = power_actuator.execute(action) {
            eprintln!("moderamend: power action {action:?} failed: {e}");
        }
    }
}

fn dispatch_power_actions_for_seat(
    seat_path: &std::path::Path,
    power_coord: &PowerCoordinator,
    actions: &[PowerAction],
    power_actuator: &mut dyn PowerActuatorSink,
) {
    for action in actions {
        let res = match action {
            PowerAction::SuspendSystem => {
                execute_suspend_with_persona_sync(seat_path, power_coord, power_actuator)
            }
            other => power_actuator.execute(other),
        };
        if let Err(e) = res {
            eprintln!("moderamend: power action {action:?} failed: {e}");
        }
    }
}

/// Serve `moderamend` on already-bound listeners with optional power authority
/// (`moderamend-power.sock`, ACPI devd notifications, idle state machine, and
/// `ostiarius`/`frescod` actuation).
#[allow(clippy::too_many_arguments)]
pub fn run_server_with_power(
    cfg: ServerConfig,
    wm_listener: UnixListener,
    status_listener: UnixListener,
    power_opts: PowerServerOptions,
    identity: &dyn IdentityProvider,
    downstream: &mut dyn DownstreamSink,
    power_actuator: &mut dyn PowerActuatorSink,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    wm_listener.set_nonblocking(true)?;
    status_listener.set_nonblocking(true)?;
    let power_enabled = power_opts.power_listener.is_some();
    let power_listener = power_opts.power_listener;
    if let Some(ref pl) = power_listener {
        pl.set_nonblocking(true)?;
    }

    let mut coordinator = LeaseCoordinator::new(cfg.lease.clone());
    let start_now = Instant::now();
    let mut power_coord = PowerCoordinator::new(start_now, power_opts.timeouts, power_opts.initial_supply);
    let mut status_hub = StatusHub::new();
    let mut wm_conns: Vec<WmConn> = Vec::new();
    let mut power_conns: Vec<PowerConn> = Vec::new();
    let mut next_peer_id: u64 = 1;
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    let mut seat_watch = portcullis_peer::seat::SeatWatch::new(&cfg.seat_path).ok();
    #[cfg(target_os = "freebsd")]
    let mut acpi_watch = if power_opts.watch_acpi {
        atrium_devevents::DeviceWatcher::open().ok()
    } else {
        None
    };

    if power_enabled {
        let locked = is_seat_locked(&cfg.seat_path);
        let init_actions = power_coord.tick(start_now, locked);
        dispatch_power_actions(&init_actions, power_actuator);
        status_hub.publish(current_snapshot(&cfg, &coordinator, &power_coord, true, start_now));
    }

    while !stop.load(Ordering::Relaxed) {
        let loop_now = Instant::now();
        let seat_locked = is_seat_locked(&cfg.seat_path);
        #[cfg(any(target_os = "freebsd", target_os = "macos"))]
        let seat_watch_fd = match seat_watch.as_mut() {
            Some(sw) => {
                sw.refresh();
                sw.has_dir_watch().then(|| sw.as_raw_fd())
            }
            None => {
                seat_watch = portcullis_peer::seat::SeatWatch::new(&cfg.seat_path).ok();
                seat_watch
                    .as_ref()
                    .and_then(|sw| sw.has_dir_watch().then(|| sw.as_raw_fd()))
            }
        };
        #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
        let seat_watch_fd: Option<std::os::fd::RawFd> = None;
        #[cfg(target_os = "freebsd")]
        let acpi_watch_fd = acpi_watch.as_ref().map(|w| w.as_raw_fd());
        #[cfg(not(target_os = "freebsd"))]
        let acpi_watch_fd: Option<std::os::fd::RawFd> = None;

        let extra_fds = usize::from(power_listener.is_some())
            + power_conns.len()
            + usize::from(seat_watch_fd.is_some())
            + usize::from(acpi_watch_fd.is_some());
        let mut pollfds = Vec::with_capacity(2 + wm_conns.len() + extra_fds);
        pollfds.push(libc::pollfd {
            fd: wm_listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        pollfds.push(libc::pollfd {
            fd: status_listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for conn in &wm_conns {
            pollfds.push(libc::pollfd {
                fd: conn.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let power_listener_idx = power_listener.as_ref().map(|pl| {
            let idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd: pl.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });
        let power_conns_start = pollfds.len();
        for conn in &power_conns {
            pollfds.push(libc::pollfd {
                fd: conn.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let seat_idx = seat_watch_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });
        let acpi_idx = acpi_watch_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });

        let external_stop = Arc::strong_count(&stop) > 1;
        let next_dl = match (
            coordinator.next_deadline(),
            power_enabled.then(|| power_coord.next_deadline(loop_now, seat_locked)).flatten(),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let timeout_ms = if let Some(deadline) = next_dl {
            let mut ms = deadline
                .saturating_duration_since(loop_now)
                .as_millis()
                .clamp(1, i32::MAX as u128) as libc::c_int;
            if seat_watch_fd.is_none() {
                ms = ms.min(ACTIVE_POLL_MS);
            }
            if external_stop {
                ms = ms.min(IDLE_POLL_MS);
            }
            ms
        } else if external_stop {
            IDLE_POLL_MS
        } else {
            -1
        };
        let nfds = libc::nfds_t::try_from(pollfds.len()).unwrap_or(libc::nfds_t::MAX);
        // SAFETY: `pollfds` points to a contiguous array of `nfds` valid `pollfd`
        // entries whose descriptors remain open for the duration of `poll`.
        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), nfds, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }

        #[cfg(any(target_os = "freebsd", target_os = "macos"))]
        if let Some(idx) = seat_idx {
            if pollfds.get(idx).is_some_and(|p| p.revents & libc::POLLIN != 0) {
                if let Some(ref mut sw) = seat_watch {
                    if sw.drain_ready().is_err() {
                        seat_watch = None;
                    }
                }
            }
        }

        #[cfg(target_os = "freebsd")]
        if let Some(idx) = acpi_idx {
            if pollfds.get(idx).is_some_and(|p| p.revents & libc::POLLIN != 0) {
                if let Some(ref watcher) = acpi_watch {
                    let ev_now = Instant::now();
                    let ev_locked = is_seat_locked(&cfg.seat_path);
                    let mut acpi_err = false;
                    loop {
                        match watcher.try_recv() {
                            Ok(Some(atrium_devevents::Event::Acpi(acpi_ev))) => {
                                let acts = if matches!(
                                    acpi_ev,
                                    atrium_devevents::AcpiEvent::Battery { .. }
                                ) {
                                    let supply = crate::acpi_probe::read_supply_state(
                                        power_coord.supply().external_displays,
                                        power_coord.supply().thermal_critical,
                                    );
                                    power_coord.update_supply(supply, ev_now, ev_locked)
                                } else {
                                    power_coord.on_acpi_event(&acpi_ev, ev_now, ev_locked)
                                };
                                dispatch_power_actions_for_seat(&cfg.seat_path, &power_coord, &acts, power_actuator);
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(_) => {
                                acpi_err = true;
                                break;
                            }
                        }
                    }
                    if acpi_err {
                        acpi_watch = None;
                    }
                }
            }
        }
        #[cfg(not(target_os = "freebsd"))]
        let _ = acpi_idx;

        // 1. Accept new read-only status subscribers.
        if pollfds.get(1).is_some_and(|p| p.revents & libc::POLLIN != 0) {
            while let Ok((stream, _)) = status_listener.accept() {
                status_hub.accept(stream);
            }
        }

        // 2. Accept and immediately authenticate new `forum-wm` connections.
        if pollfds.first().is_some_and(|p| p.revents & libc::POLLIN != 0) {
            while let Ok((mut stream, _)) = wm_listener.accept() {
                if wm_conns.len() >= MAX_WM_CONNECTIONS {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(20)));
                    let _ = write_frame(
                        &mut stream,
                        &WmReply::Denied {
                            reason: "too many wm connections".into(),
                        },
                    );
                    continue;
                }
                match authenticate_wm_connection(
                    stream.as_raw_fd(),
                    &cfg.registry_path,
                    &cfg.seat_path,
                ) {
                    Ok(peer) => {
                        if stream.set_nonblocking(true).is_ok() {
                            let id = next_peer_id;
                            next_peer_id = next_peer_id.saturating_add(1);
                            wm_conns.push(WmConn {
                                id,
                                peer,
                                stream,
                                buf: BoundedFrameBuffer::new(MAX_FRAME_BYTES),
                            });
                        }
                    }
                    Err(err) => {
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(20)));
                        let _ = write_frame(
                            &mut stream,
                            &WmReply::Denied {
                                reason: bound_reason(&err.to_string()),
                            },
                        );
                    }
                }
            }
        }

        // 2b. Accept and authenticate new `moderamend-power.sock` connections.
        if let (Some(ref pl), Some(pl_idx)) = (&power_listener, power_listener_idx) {
            if pollfds.get(pl_idx).is_some_and(|p| p.revents & libc::POLLIN != 0) {
                while let Ok((mut stream, _)) = pl.accept() {
                    if power_conns.len() >= MAX_POWER_CONNECTIONS {
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(20)));
                        let _ = write_frame(
                            &mut stream,
                            &PowerReply::Denied {
                                reason: "too many power connections".into(),
                            },
                        );
                        continue;
                    }
                    match authenticate_power_connection(
                        stream.as_raw_fd(),
                        &cfg.registry_path,
                        &cfg.seat_path,
                    ) {
                        Ok(peer) => {
                            if stream.set_nonblocking(true).is_ok() {
                                let id = next_peer_id;
                                next_peer_id = next_peer_id.saturating_add(1);
                                power_conns.push(PowerConn {
                                    id,
                                    peer,
                                    stream,
                                    buf: BoundedFrameBuffer::new_for(MAX_FRAME_BYTES),
                                });
                            }
                        }
                        Err(err) => {
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(20)));
                            let _ = write_frame(
                                &mut stream,
                                &PowerReply::Denied {
                                    reason: bound_reason(&err.to_string()),
                                },
                            );
                        }
                    }
                }
            }
        }

        // 3. Process inbound frames on authenticated `forum-wm` sockets.
        let now = Instant::now();
        let mut to_drop = Vec::new();
        for (idx, conn) in wm_conns.iter_mut().enumerate() {
            let revents = pollfds.get(2 + idx).map_or(0, |p| p.revents);
            if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
                continue;
            }
            match conn.buf.read_available(&mut conn.stream) {
                Ok(ReadStep::Frames(frames)) => {
                    for frame in frames {
                        let reply = handle_wm_frame(
                            now,
                            conn.id,
                            &conn.peer,
                            frame,
                            &cfg,
                            identity,
                            &mut coordinator,
                            downstream,
                            &mut status_hub,
                            power_enabled.then_some(&mut power_coord),
                        );
                        let _ = conn.stream.set_nonblocking(false);
                        let _ = conn.stream.set_write_timeout(Some(Duration::from_millis(50)));
                        let write_res = write_frame(&mut conn.stream, &reply);
                        let _ = conn.stream.set_nonblocking(true);
                        if write_res.is_err() {
                            to_drop.push(conn.id);
                            break;
                        }
                    }
                }
                Ok(ReadStep::Eof) | Err(_) => {
                    to_drop.push(conn.id);
                }
            }
        }

        // 3b. Process inbound frames on authenticated `moderamend-power.sock` connections.
        let mut to_drop_power = Vec::new();
        let frame_locked = is_seat_locked(&cfg.seat_path);
        for (idx, conn) in power_conns.iter_mut().enumerate() {
            let revents = pollfds.get(power_conns_start + idx).map_or(0, |p| p.revents);
            if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
                continue;
            }
            match conn.buf.read_available(&mut conn.stream) {
                Ok(ReadStep::Frames(frames)) => {
                    for frame in frames {
                        let reply = handle_power_frame(
                            now,
                            conn.id,
                            &conn.peer,
                            frame,
                            &cfg.seat_path,
                            frame_locked,
                            &mut power_coord,
                            power_actuator,
                        );
                        let _ = conn.stream.set_nonblocking(false);
                        let _ = conn.stream.set_write_timeout(Some(Duration::from_millis(50)));
                        let write_res = write_frame(&mut conn.stream, &reply);
                        let _ = conn.stream.set_nonblocking(true);
                        if write_res.is_err() {
                            to_drop_power.push(conn.id);
                            break;
                        }
                    }
                }
                Ok(ReadStep::Eof) | Err(_) => {
                    to_drop_power.push(conn.id);
                }
            }
        }

        // 4. Clean up disconnected/errored WM peers (fail-closed EOF revoke).
        if !to_drop.is_empty() {
            wm_conns.retain(|c| !to_drop.contains(&c.id));
            for id in to_drop {
                if let Some(dropped) = coordinator.peer_disconnected(id) {
                    downstream.revoke(&dropped);
                    power_coord.set_game_mode_active(coordinator.active().is_some());
                    status_hub.publish(current_snapshot(
                        &cfg,
                        &coordinator,
                        &power_coord,
                        power_enabled,
                        now,
                    ));
                }
            }
        }
        if !to_drop_power.is_empty() {
            power_conns.retain(|c| !to_drop_power.contains(&c.id));
            for id in to_drop_power {
                power_coord.on_peer_disconnect(id);
            }
        }

        // 5. Advance lease timers: seat lock/change, heartbeat timeout, focus debounce, TTL refresh.
        let tick_now = Instant::now();
        let outcome = coordinator.tick(tick_now, |owner| seat::state_for(&cfg.seat_path, owner));
        if let Some((revoked, _reason)) = outcome.revoked {
            downstream.revoke(&revoked);
            power_coord.set_game_mode_active(coordinator.active().is_some());
            status_hub.publish(current_snapshot(
                &cfg,
                &coordinator,
                &power_coord,
                power_enabled,
                tick_now,
            ));
        } else if let Some(lease) = outcome.refresh_due {
            downstream.refresh(&lease);
        }

        // 6. Advance power posture & idle state machine.
        if power_enabled {
            let tick_locked = is_seat_locked(&cfg.seat_path);
            if power_coord.needs_idle_sync(tick_now, tick_locked) {
                if let Some((idle_ms, _blanked)) = power_actuator.query_idle_ms() {
                    let sync_acts =
                        power_coord.sync_external_idle_ms(idle_ms, tick_now, tick_locked);
                    dispatch_power_actions(&sync_acts, power_actuator);
                }
            }
            let power_acts = power_coord.tick(tick_now, tick_locked);
            dispatch_power_actions_for_seat(&cfg.seat_path, &power_coord, &power_acts, power_actuator);
            status_hub.publish(current_snapshot(&cfg, &coordinator, &power_coord, true, tick_now));
        }
    }

    // Fail-closed teardown on graceful shutdown.
    if let Some(active) = coordinator.active() {
        let lease = active.lease.clone();
        downstream.revoke(&lease);
    }
    status_hub.publish(StatusSnapshot::inactive());
    Ok(())
}

fn resolve_power_owner(peer: &PowerPeer, seat_path: &std::path::Path) -> Option<String> {
    if peer.owner != "root" && peer.owner != "_login" {
        Some(peer.owner.clone())
    } else {
        active_seat_owner(seat_path)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_power_frame(
    now: Instant,
    peer_id: u64,
    peer: &PowerPeer,
    frame: PowerFrame,
    seat_path: &std::path::Path,
    seat_locked: bool,
    power_coord: &mut PowerCoordinator,
    power_actuator: &mut dyn PowerActuatorSink,
) -> PowerReply {
    match frame {
        PowerFrame::QueryPower => {
            power_coord.prune_expired(now);
            let owner = resolve_power_owner(peer, seat_path);
            PowerReply::Status(power_coord.status_snapshot_for(now, owner.as_deref()))
        }
        PowerFrame::AcquireInhibit {
            kind,
            ttl_ms,
            reason,
        } => match power_coord.acquire_inhibit(peer_id, kind, ttl_ms, &reason, now) {
            Ok((inhibit_id, expires_in_ms)) => {
                let acts = power_coord.tick(now, seat_locked);
                dispatch_power_actions(&acts, power_actuator);
                PowerReply::InhibitOk {
                    inhibit_id,
                    expires_in_ms,
                }
            }
            Err(reason) => PowerReply::Denied {
                reason: reason.into(),
            },
        },
        PowerFrame::ReleaseInhibit { inhibit_id } => {
            let _ = power_coord.release_inhibit(peer_id, inhibit_id);
            let acts = power_coord.tick(now, seat_locked);
            dispatch_power_actions(&acts, power_actuator);
            PowerReply::Released { inhibit_id }
        }
        PowerFrame::NoteActivity => {
            let acts = power_coord.note_user_activity(now, seat_locked);
            dispatch_power_actions(&acts, power_actuator);
            PowerReply::Ok
        }
        PowerFrame::SetPosture { mode } => {
            if peer.access != PowerAccess::Control {
                return PowerReply::Denied {
                    reason: "set_posture requires control privilege".into(),
                };
            }
            match power_coord.set_posture_mode(mode) {
                Ok(acts) => {
                    dispatch_power_actions(&acts, power_actuator);
                    PowerReply::Ok
                }
                Err(msg) => PowerReply::Denied { reason: msg.into() },
            }
        }
        PowerFrame::SetTimeouts { timeouts } => {
            if peer.access != PowerAccess::Control {
                return PowerReply::Denied {
                    reason: "set_timeouts requires control privilege".into(),
                };
            }
            match power_coord.set_timeouts(timeouts) {
                Ok(()) => PowerReply::Ok,
                Err(msg) => PowerReply::Denied { reason: msg.into() },
            }
        }
        PowerFrame::SetExternalDisplays { count } => {
            if peer.access != PowerAccess::Control {
                return PowerReply::Denied {
                    reason: "set_external_displays requires control privilege".into(),
                };
            }
            let acts = power_coord.set_external_displays(count, now, seat_locked);
            dispatch_power_actions(&acts, power_actuator);
            PowerReply::Ok
        }
        PowerFrame::SetPersonaLockOnSleep { persona, lock } => {
            if peer.access != PowerAccess::Control {
                return PowerReply::Denied {
                    reason: "set_persona_lock_on_sleep requires control privilege".into(),
                };
            }
            let Some(owner) = resolve_power_owner(peer, seat_path) else {
                return PowerReply::Denied {
                    reason: "no active session owner for persona sleep lock".into(),
                };
            };
            match power_coord.set_persona_lock_on_sleep(&owner, &persona, lock) {
                Ok(acts) => {
                    for action in &acts {
                        if let Err(e) = power_actuator.execute(action) {
                            return PowerReply::Denied {
                                reason: bound_reason(&e.to_string()),
                            };
                        }
                    }
                    PowerReply::Ok
                }
                Err(msg) => PowerReply::Denied { reason: msg.into() },
            }
        }
        PowerFrame::RequestAction { action } => {
            if peer.access != PowerAccess::Control {
                return PowerReply::Denied {
                    reason: "request_action requires control privilege".into(),
                };
            }
            let res = match action {
                UserPowerAction::Lock => power_actuator.execute(&PowerAction::LockSession),
                UserPowerAction::Suspend => {
                    execute_suspend_with_persona_sync(seat_path, power_coord, power_actuator)
                }
                UserPowerAction::Reboot => power_actuator.request_reboot(),
                UserPowerAction::Shutdown => power_actuator.request_shutdown(),
            };
            match res {
                Ok(()) => PowerReply::Ok,
                Err(e) => PowerReply::Denied {
                    reason: bound_reason(&e.to_string()),
                },
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_wm_frame(
    now: Instant,
    peer_id: u64,
    peer: &WmPeer,
    frame: WmFrame,
    cfg: &ServerConfig,
    identity: &dyn IdentityProvider,
    coordinator: &mut LeaseCoordinator,
    downstream: &mut dyn DownstreamSink,
    status_hub: &mut StatusHub,
    mut power_coord: Option<&mut PowerCoordinator>,
) -> WmReply {
    let seat_state = seat::state_for(&cfg.seat_path, &peer.owner);

    match frame {
        WmFrame::Acquire(req) => {
            let reg_str = match cfg.registry_path.to_str() {
                Some(s) => s,
                None => {
                    return WmReply::Denied {
                        reason: "invalid registry path".into(),
                    }
                }
            };
            let registry = match AppRegistry::load(reg_str) {
                Ok(r) => r,
                Err(e) => {
                    return WmReply::Denied {
                        reason: bound_reason(&format!("registry load: {e}")),
                    }
                }
            };
            let snapshot = match identity.snapshot() {
                Ok(s) => s,
                Err(e) => {
                    return WmReply::Denied {
                        reason: bound_reason(&format!("identity snapshot: {e}")),
                    }
                }
            };
            let choragus_uids = identity.active_audio_uids(&peer.owner).unwrap_or_default();
            let user_cfg = user_config::load_for_owner(&peer.owner);
            let keep_apps = user_cfg.keep_responsive_app_ids();
            let curia_companions = resolve_keep_responsive_uids(
                &peer.owner,
                &keep_apps,
                &snapshot,
                &registry,
                req.focused_uid,
            );

            match coordinator.acquire(
                now,
                peer_id,
                peer,
                &req,
                &snapshot,
                &choragus_uids,
                &curia_companions,
                &registry,
                seat_state,
            ) {
                Ok(mut outcome) => {
                    apply_user_config_to_lease(&mut outcome.lease, &user_cfg);
                    coordinator.set_active_user_config(
                        outcome.lease.tier2_allow.clone(),
                        outcome.lease.background_io_shaping,
                        outcome.lease.background_net_shaping,
                    );
                    if let Some(old) = outcome.superseded {
                        downstream.revoke(&old);
                    }
                    downstream.apply(&outcome.lease);
                    if let Some(pc) = power_coord.as_mut() {
                        pc.set_game_mode_active(true);
                    }
                    status_hub.publish(match power_coord {
                        Some(pc) => coordinator.status_snapshot().with_power(pc.status_snapshot(now)),
                        None => coordinator.status_snapshot(),
                    });
                    WmReply::Granted {
                        lease_id: outcome.lease.lease_id,
                        owner: outcome.lease.owner,
                        jail_name: outcome.lease.game_jail.0,
                        jail_gen: outcome.lease.game_jail.1,
                    }
                }
                Err((reason, dropped)) => deny_with_optional_revoke(
                    now,
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                    power_coord,
                ),
            }
        }
        WmFrame::Heartbeat { lease_id } => {
            match coordinator.heartbeat(now, peer_id, lease_id, seat_state) {
                Ok(()) => WmReply::HeartbeatOk { lease_id },
                Err((reason, dropped)) => deny_with_optional_revoke(
                    now,
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                    power_coord,
                ),
            }
        }
        WmFrame::FocusLost { lease_id } => {
            match coordinator.focus_lost(now, peer_id, lease_id, seat_state) {
                Ok(()) => WmReply::FocusDebounce { lease_id },
                Err((reason, dropped)) => deny_with_optional_revoke(
                    now,
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                    power_coord,
                ),
            }
        }
        WmFrame::FocusRegained { lease_id } => {
            match coordinator.focus_regained(now, peer_id, lease_id, seat_state) {
                Ok(()) => WmReply::HeartbeatOk { lease_id },
                Err((reason, dropped)) => deny_with_optional_revoke(
                    now,
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                    power_coord,
                ),
            }
        }
        WmFrame::Revoke { lease_id } => {
            if let Some(revoked) = coordinator.revoke(peer_id, lease_id) {
                downstream.revoke(&revoked);
                let snap = match power_coord.as_mut() {
                    Some(pc) => {
                        pc.set_game_mode_active(false);
                        coordinator.status_snapshot().with_power(pc.status_snapshot(now))
                    }
                    None => coordinator.status_snapshot(),
                };
                status_hub.publish(snap);
                WmReply::Revoked { lease_id }
            } else {
                WmReply::Denied {
                    reason: "no matching active lease".into(),
                }
            }
        }
    }
}

fn deny_with_optional_revoke(
    now: Instant,
    reason: &str,
    dropped: Option<FocusLease>,
    coordinator: &LeaseCoordinator,
    downstream: &mut dyn DownstreamSink,
    status_hub: &mut StatusHub,
    mut power_coord: Option<&mut PowerCoordinator>,
) -> WmReply {
    if let Some(old) = dropped {
        downstream.revoke(&old);
        let snap = match power_coord.as_mut() {
            Some(pc) => {
                pc.set_game_mode_active(false);
                coordinator.status_snapshot().with_power(pc.status_snapshot(now))
            }
            None => coordinator.status_snapshot(),
        };
        status_hub.publish(snap);
    }
    WmReply::Denied {
        reason: bound_reason(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::identity::{JailInstanceInfo, SystemSnapshot};
    use crate::proto::{ActivationSource, LeaseProfile, WmLeaseRequest, FORUM_WM_APP_ID};

    struct StaticIdentity {
        snapshot: SystemSnapshot,
    }

    impl IdentityProvider for StaticIdentity {
        fn snapshot(&self) -> io::Result<SystemSnapshot> {
            Ok(self.snapshot.clone())
        }

        fn active_audio_uids(&self, _owner: &str) -> io::Result<Vec<u32>> {
            Ok(Vec::new())
        }
    }

    #[derive(Default)]
    struct SpyDownstream {
        revoked: Vec<u64>,
    }

    impl DownstreamSink for SpyDownstream {
        fn apply(&mut self, _lease: &FocusLease) {}

        fn refresh(&mut self, _lease: &FocusLease) {}

        fn revoke(&mut self, lease: &FocusLease) {
            self.revoked.push(lease.lease_id);
        }
    }

    #[test]
    fn handle_wm_frame_focus_lost_while_seat_locked_revokes_downstream_and_denies() {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let base = option_env!("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!(
            "moderamen-srv-focus-lost-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let reg_path = dir.join("app-registry");
        let seat_path = dir.join("active-session");
        let lock_path = dir.join("session-locked");
        fs::write(&reg_path, "50010 alice org.atrium.game\n").unwrap();
        fs::write(&seat_path, "alice\n").unwrap();
        fs::write(&lock_path, "").unwrap();

        let cfg = ServerConfig {
            wm_socket: dir.join("wm.sock"),
            status_socket: dir.join("st.sock"),
            registry_path: reg_path,
            seat_path,
            lease: LeaseConfig::default(),
        };
        let peer = WmPeer {
            uid: 50_001,
            owner: "alice".into(),
            app_id: FORUM_WM_APP_ID.into(),
        };
        let id = StaticIdentity {
            snapshot: SystemSnapshot {
                instances: vec![JailInstanceInfo {
                    uid: 50_010,
                    owner: "alice".into(),
                    app_id: "org.atrium.game".into(),
                    persona: None,
                    jail_name: "app-org-atrium-game".into(),
                    jail_gen: 101,
                    worker_jails: vec![],
                    tier_s1: false,
                    batch_worker: false,
                    interactive_realtime: true,
                }],
            },
        };
        let mut coord = LeaseCoordinator::new(LeaseConfig::default());
        let mut downstream = SpyDownstream::default();
        let mut hub = StatusHub::new();

        let t0 = Instant::now();
        let acq = handle_wm_frame(
            t0,
            1,
            &peer,
            WmFrame::Acquire(WmLeaseRequest {
                lease_id: 42,
                focused_uid: 50_010,
                surface_id: 7,
                output_id: 1,
                profile: LeaseProfile::InteractiveRealtime,
                target_period_us: 8_333,
                activated_by: ActivationSource::Auto,
            }),
            &cfg,
            &id,
            &mut coord,
            &mut downstream,
            &mut hub,
            None,
        );
        assert!(matches!(acq, WmReply::Granted { lease_id: 42, .. }));
        assert!(hub.current().active);

        // Lock seat, then send FocusLost -> must fail closed and revoke immediately.
        fs::write(&lock_path, "alice\n").unwrap();
        let reply = handle_wm_frame(
            t0 + Duration::from_millis(50),
            1,
            &peer,
            WmFrame::FocusLost { lease_id: 42 },
            &cfg,
            &id,
            &mut coord,
            &mut downstream,
            &mut hub,
            None,
        );
        assert!(matches!(reply, WmReply::Denied { .. }), "expected Denied, got {reply:?}");
        assert_eq!(downstream.revoked, vec![42]);
        assert!(coord.active().is_none());
        assert!(!hub.current().active);

        let _ = fs::remove_dir_all(&dir);
    }
}
