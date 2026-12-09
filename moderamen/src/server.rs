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

use crate::auth::{authenticate_wm_connection, WmPeer};
use crate::downstream::DownstreamSink;
use crate::identity::{
    apply_user_config_to_lease, resolve_keep_responsive_uids, IdentityProvider,
};
use crate::lease::{LeaseConfig, LeaseCoordinator};
use crate::proto::{bound_reason, write_frame, FocusLease, WmFrame, WmReply, MAX_FRAME_BYTES};
use crate::seat;
use crate::status::StatusHub;
use crate::user_config;

/// Maximum simultaneous authenticated `forum-wm` connections.
pub const MAX_WM_CONNECTIONS: usize = 16;

/// Maximum frames drained from one `forum-wm` connection in a single poll turn.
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

/// Non-blocking bounded frame accumulator for a single `forum-wm` connection.
///
/// Validates the 4-byte `[u32 LE]` length header *before* buffering a full body,
/// and never buffers more than `4 + MAX_FRAME_BYTES`.
pub struct BoundedFrameBuffer {
    buf: Vec<u8>,
    max_frame: u32,
}

enum ReadStep {
    Frames(Vec<WmFrame>),
    Eof,
}

impl BoundedFrameBuffer {
    pub fn new(max_frame: u32) -> Self {
        Self {
            buf: Vec::new(),
            max_frame: max_frame.min(MAX_FRAME_BYTES),
        }
    }

    fn read_available(&mut self, stream: &mut UnixStream) -> io::Result<ReadStep> {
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
            let frame = serde_json::from_slice::<WmFrame>(payload).map_err(|e| {
                io::Error::new(ErrorKind::InvalidData, format!("malformed WmFrame: {e}"))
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
    buf: BoundedFrameBuffer,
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
    wm_listener.set_nonblocking(true)?;
    status_listener.set_nonblocking(true)?;

    let mut coordinator = LeaseCoordinator::new(cfg.lease.clone());
    let mut status_hub = StatusHub::new();
    let mut wm_conns: Vec<WmConn> = Vec::new();
    let mut next_peer_id: u64 = 1;

    while !stop.load(Ordering::Relaxed) {
        let mut pollfds = Vec::with_capacity(2 + wm_conns.len());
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

        let timeout_ms = if coordinator.active().is_some() {
            ACTIVE_POLL_MS
        } else {
            IDLE_POLL_MS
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

        // 4. Clean up disconnected/errored WM peers (fail-closed EOF revoke).
        if !to_drop.is_empty() {
            wm_conns.retain(|c| !to_drop.contains(&c.id));
            for id in to_drop {
                if let Some(dropped) = coordinator.peer_disconnected(id) {
                    downstream.revoke(&dropped);
                    status_hub.publish(coordinator.status_snapshot());
                }
            }
        }

        // 5. Advance lease timers: seat lock/change, heartbeat timeout, focus debounce, TTL refresh.
        let tick_now = Instant::now();
        let outcome = coordinator.tick(tick_now, |owner| seat::state_for(&cfg.seat_path, owner));
        if let Some((revoked, _reason)) = outcome.revoked {
            downstream.revoke(&revoked);
            status_hub.publish(coordinator.status_snapshot());
        } else if let Some(lease) = outcome.refresh_due {
            downstream.refresh(&lease);
        }
    }

    // Fail-closed teardown on graceful shutdown.
    if let Some(active) = coordinator.active() {
        let lease = active.lease.clone();
        downstream.revoke(&lease);
    }
    status_hub.publish(crate::proto::StatusSnapshot::inactive());
    Ok(())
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
                    status_hub.publish(coordinator.status_snapshot());
                    WmReply::Granted {
                        lease_id: outcome.lease.lease_id,
                        owner: outcome.lease.owner,
                        jail_name: outcome.lease.game_jail.0,
                        jail_gen: outcome.lease.game_jail.1,
                    }
                }
                Err((reason, dropped)) => deny_with_optional_revoke(
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                ),
            }
        }
        WmFrame::Heartbeat { lease_id } => {
            match coordinator.heartbeat(now, peer_id, lease_id, seat_state) {
                Ok(()) => WmReply::HeartbeatOk { lease_id },
                Err((reason, dropped)) => deny_with_optional_revoke(
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                ),
            }
        }
        WmFrame::FocusLost { lease_id } => {
            match coordinator.focus_lost(now, peer_id, lease_id, seat_state) {
                Ok(()) => WmReply::FocusDebounce { lease_id },
                Err((reason, dropped)) => deny_with_optional_revoke(
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                ),
            }
        }
        WmFrame::FocusRegained { lease_id } => {
            match coordinator.focus_regained(now, peer_id, lease_id, seat_state) {
                Ok(()) => WmReply::HeartbeatOk { lease_id },
                Err((reason, dropped)) => deny_with_optional_revoke(
                    &reason,
                    dropped,
                    coordinator,
                    downstream,
                    status_hub,
                ),
            }
        }
        WmFrame::Revoke { lease_id } => {
            if let Some(revoked) = coordinator.revoke(peer_id, lease_id) {
                downstream.revoke(&revoked);
                status_hub.publish(coordinator.status_snapshot());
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
    reason: &str,
    dropped: Option<FocusLease>,
    coordinator: &LeaseCoordinator,
    downstream: &mut dyn DownstreamSink,
    status_hub: &mut StatusHub,
) -> WmReply {
    if let Some(old) = dropped {
        downstream.revoke(&old);
        status_hub.publish(coordinator.status_snapshot());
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
        );
        assert!(matches!(reply, WmReply::Denied { .. }), "expected Denied, got {reply:?}");
        assert_eq!(downstream.revoked, vec![42]);
        assert!(coord.active().is_none());
        assert!(!hub.current().active);

        let _ = fs::remove_dir_all(&dir);
    }
}
