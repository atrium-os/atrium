//! Non-blocking control-plane reactor for `gpu-brokerd` (`docs/spec/gpu-brokerd.md`
//! §5.3, §6–§7).
//!
//! Multiplexes the four pre-bound control sockets (`compositor.sock`,
//! `moderamen.sock`, `memfed.sock`, `status.sock`) and live `portcullis-doors`
//! app listeners on one non-blocking thread. Blocking worker launches (`ExecInstance`,
//! `CLIENT_OPEN`, leaf cache `mkdir`) are dispatched to [`LaunchPool`] so the
//! reactor never stalls and always answers supervisor `OP_WATCHDOG_PING` frames
//! promptly.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{info, warn};

use crate::ctl::GpuManager;
use crate::doors::{peer_eid, AuthoritySnapshot, DoorInfo, LaunchJob, LaunchPool};
use crate::proto::{
    decode_focus_lease, decode_frame_slice, write_error, write_frame, write_json_frame,
    BrokerStatus, CompositorCapsReply, Frame, GpuFocusRelease, GpuMemUsageEntry, GpuMemUsageReply,
    MemPressureLevel, MemPressureReply, MemPressureReq, MintCompositorReq, MintF6ClientReq,
    MintOkReply, SetGpuQuotaReq, ThermalTier, ERR_BUSY, ERR_DENIED, ERR_INTERNAL, ERR_INVALID,
    HEADER_BYTES, MAX_FRAME_BYTES, MAX_STATUS_SUBSCRIBERS, MAX_USAGE_ENTRIES, OP_COMPOSITOR_CAPS,
    OP_COMPOSITOR_CAPS_REPLY, OP_FOCUS_LEASE, OP_FOCUS_RELEASE, OP_GET_GPU_MEM_USAGE,
    OP_GET_STATUS, OP_GPU_MEM_USAGE, OP_MEM_PRESSURE, OP_MINT_COMPOSITOR, OP_MINT_F6_CLIENT,
    OP_MINT_OK, OP_OK, OP_SET_GPU_QUOTA, OP_STATUS_EVENT, OP_SUBSCRIBE_STATUS, OP_WATCHDOG_PING,
    OP_WATCHDOG_PONG, WIRE_MAGIC, WIRE_VERSION,
};

/// Maximum concurrent `status.sock` connections allowed per non-root UID (H4).
const MAX_STATUS_PER_UID: usize = 4;
/// Upper bound on concurrent root/watchdog `status.sock` connections.
const MAX_WATCHDOG_CONNS: usize = 8;
/// Short TTL for caching `portcullisd` `AuthoritySnapshot` on the control reactor
/// so repeated control frames never stall 2 s per request (Finding 9).
const SNAPSHOT_CACHE_TTL: Duration = Duration::from_secs(2);

/// Peer UID allowlist policy for the control sockets (resolved at startup from
/// env/passwd; configurable for host unit tests).
#[derive(Debug, Clone)]
pub struct ControlAuthConfig {
    pub frescod_uid: u32,
    pub moderamen_uid: u32,
    pub memfed_uid: u32,
    pub memoryd_uid: u32,
    /// UID exempt from `MAX_STATUS_SUBSCRIBERS` for supervisor watchdog liveness pings
    /// (always `0` / root in production; overridable in unprivileged host unit tests).
    pub watchdog_uid: u32,
    /// When `true` (production), also verify peer against `portcullisd` `ServiceSnapshot`.
    pub require_service_snapshot: bool,
    /// Optional override for host unit tests without `portcullisd`.
    pub test_snapshot: Option<AuthoritySnapshot>,
}

impl Default for ControlAuthConfig {
    fn default() -> Self {
        Self {
            frescod_uid: 65010,   // _frescod
            moderamen_uid: 65059, // _moderamen (overridable via GPU_BROKER_MODERAMEN_UID)
            memfed_uid: 50091,    // _memfed
            memoryd_uid: 50090,   // _memoryd
            watchdog_uid: 0,      // root supervisor watchdog
            require_service_snapshot: true,
            test_snapshot: None,
        }
    }
}

/// Bound listener set passed into [`ControlReactor`].
pub struct ControlListeners {
    pub compositor: UnixListener,
    pub moderamen: UnixListener,
    pub memfed: UnixListener,
    pub status: UnixListener,
}

struct ActiveFocusLease {
    lease_id: u64,
    expires_at: Instant,
    u0_jails: Vec<String>,
    affected_jids: Vec<i32>,
    occluded_jids: Vec<i32>,
    posture_hint: u8,
}

/// Non-blocking incremental-rx connection shared by `compositor.sock`,
/// `moderamen.sock`, and `memfed.sock` so a stalled/hostile peer sending 1 byte
/// never blocks the single-threaded reactor (Finding 9).
struct BufferedConn {
    stream: UnixStream,
    rx_buf: Vec<u8>,
}

impl BufferedConn {
    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            rx_buf: Vec::new(),
        })
    }

    /// Drain all currently available bytes non-blockingly and decode any complete
    /// validated frames. Returns `Ok((frames, eof))` or `Err(reason)` on protocol
    /// or I/O violation (caller should drop the connection).
    fn drain_frames(&mut self) -> Result<(Vec<Frame>, bool), &'static str> {
        let mut eof = false;
        let mut scratch = [0u8; 4096];
        loop {
            match self.stream.read(&mut scratch) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    if self.rx_buf.len().saturating_add(n) > HEADER_BYTES + MAX_FRAME_BYTES {
                        return Err("control rx buffer exceeded");
                    }
                    self.rx_buf.extend_from_slice(&scratch[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return Err("control socket read error"),
            }
        }

        let mut frames = Vec::new();
        loop {
            if self.rx_buf.len() < HEADER_BYTES {
                break;
            }
            if self.rx_buf[0..4] != WIRE_MAGIC {
                return Err("bad control frame magic");
            }
            let version = u16::from_le_bytes([self.rx_buf[4], self.rx_buf[5]]);
            if version != WIRE_VERSION {
                return Err("unsupported control frame version");
            }
            let declared_len = u32::from_le_bytes([
                self.rx_buf[8],
                self.rx_buf[9],
                self.rx_buf[10],
                self.rx_buf[11],
            ]) as usize;
            if declared_len > MAX_FRAME_BYTES {
                return Err("control frame exceeds 16 KiB");
            }
            let total = HEADER_BYTES + declared_len;
            if self.rx_buf.len() < total {
                break;
            }
            let (frame, consumed) =
                decode_frame_slice(&self.rx_buf[..total]).map_err(|_| "invalid control frame")?;
            self.rx_buf.drain(..consumed);
            frames.push(frame);
        }

        Ok((frames, eof))
    }
}

/// Non-blocking incremental-rx connection on `status.sock` (H4).
struct StatusConn {
    stream: UnixStream,
    peer_uid: u32,
    subscribed: bool,
    rx_buf: Vec<u8>,
}

/// Non-blocking control-plane reactor state.
pub struct ControlReactor {
    listeners: ControlListeners,
    portcullis_sock: PathBuf,
    auth: ControlAuthConfig,
    gpu_mgr: Arc<GpuManager>,
    launch_pool: Option<Arc<LaunchPool>>,
    doors: Arc<Mutex<Vec<(UnixListener, DoorInfo)>>>,
    hmac_key_gen: u64,
    stop: Arc<AtomicBool>,

    compositor_conn: Option<BufferedConn>,
    moderamen_conn: Option<BufferedConn>,
    memfed_conns: Vec<BufferedConn>,
    status_conns: Vec<StatusConn>,
    active_focus: Option<ActiveFocusLease>,
    thermal_tier: ThermalTier,
    last_telemetry_poll: Option<Instant>,
    cached_snapshot: Option<(Instant, AuthoritySnapshot)>,
}

impl ControlReactor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        listeners: ControlListeners,
        portcullis_sock: PathBuf,
        auth: ControlAuthConfig,
        gpu_mgr: Arc<GpuManager>,
        launch_pool: Option<Arc<LaunchPool>>,
        doors: Arc<Mutex<Vec<(UnixListener, DoorInfo)>>>,
        hmac_key_gen: u64,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        listeners.compositor.set_nonblocking(true)?;
        listeners.moderamen.set_nonblocking(true)?;
        listeners.memfed.set_nonblocking(true)?;
        listeners.status.set_nonblocking(true)?;
        Ok(Self {
            listeners,
            portcullis_sock,
            auth,
            gpu_mgr,
            launch_pool,
            doors,
            hmac_key_gen,
            stop,
            compositor_conn: None,
            moderamen_conn: None,
            memfed_conns: Vec::new(),
            status_conns: Vec::new(),
            active_focus: None,
            thermal_tier: ThermalTier::Nominal,
            last_telemetry_poll: None,
            cached_snapshot: None,
        })
    }

    pub fn current_status(&self) -> BrokerStatus {
        let focus_active = self.active_focus.is_some();
        let powersave = self
            .active_focus
            .as_ref()
            .is_some_and(|f| f.posture_hint <= 2);
        let compile_paused =
            focus_active || self.thermal_tier >= ThermalTier::Throttling || powersave;
        let active_executors = self
            .launch_pool
            .as_ref()
            .map_or(0, |p| p.active_executors());
        BrokerStatus {
            compile_paused,
            active_high_perf_sessions: u32::from(focus_active),
            thermal_tier: self.thermal_tier as u8,
            proven_gpus: self.gpu_mgr.proven_gpu_count(),
            active_executors,
            hmac_key_gen: self.hmac_key_gen,
        }
    }

    /// Update live thermal tier (from ABI v3 `QUERY_TELEMETRY`) and notify all
    /// subscribed `status.sock` listeners whenever the tier changes.
    pub fn update_thermal_tier(&mut self, tier: ThermalTier) {
        if self.thermal_tier != tier {
            self.thermal_tier = tier;
            self.broadcast_status();
        }
    }

    fn poll_telemetry_if_due(&mut self) {
        let now = Instant::now();
        let due = match self.last_telemetry_poll {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= Duration::from_secs(1),
        };
        if !due {
            return;
        }
        self.last_telemetry_poll = Some(now);
        if let Some(tier) = self.gpu_mgr.poll_thermal_tier() {
            self.update_thermal_tier(tier);
        }
    }

    /// Run the reactor loop until `stop` is asserted.
    pub fn run(&mut self) {
        while !self.stop.load(Ordering::Acquire) {
            self.step(50);
        }
        // Fail-closed cleanup on graceful shutdown: release any active FocusLease.
        self.clear_focus_lease("broker shutdown");
    }

    /// Execute one bounded non-blocking poll cycle (`timeout_ms`).
    pub fn step(&mut self, timeout_ms: i32) {
        self.expire_focus_if_due();
        self.poll_telemetry_if_due();

        // Build flat pollfd table:
        //   0 = compositor listener
        //   1 = moderamen listener
        //   2 = memfed listener
        //   3 = status listener
        //   then active connections + app doors.
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(64);
        let push_fd = |pfds: &mut Vec<libc::pollfd>, fd: i32| {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        };
        push_fd(&mut pfds, self.listeners.compositor.as_raw_fd());
        push_fd(&mut pfds, self.listeners.moderamen.as_raw_fd());
        push_fd(&mut pfds, self.listeners.memfed.as_raw_fd());
        push_fd(&mut pfds, self.listeners.status.as_raw_fd());

        let comp_idx = self.compositor_conn.as_ref().map(|c| {
            let idx = pfds.len();
            push_fd(&mut pfds, c.stream.as_raw_fd());
            idx
        });
        let mod_idx = self.moderamen_conn.as_ref().map(|c| {
            let idx = pfds.len();
            push_fd(&mut pfds, c.stream.as_raw_fd());
            idx
        });
        let mem_start = pfds.len();
        for c in &self.memfed_conns {
            push_fd(&mut pfds, c.stream.as_raw_fd());
        }
        let status_start = pfds.len();
        for c in &self.status_conns {
            push_fd(&mut pfds, c.stream.as_raw_fd());
        }
        let door_start = pfds.len();
        let door_fds: Vec<i32> = {
            let guard = self.doors.lock().unwrap_or_else(|e| e.into_inner());
            guard.iter().map(|(l, _)| l.as_raw_fd()).collect()
        };
        for &dfd in &door_fds {
            push_fd(&mut pfds, dfd);
        }

        // SAFETY: `pfds` is a valid contiguous array of `pollfd` entries.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc <= 0 {
            return;
        }

        // 1. Service active control connections BEFORE accepting on listeners (M1)
        //    so a fast daemon restart (e.g. frescod crash + immediate reconnect)
        //    drains EOF on the dead socket before the replacement accept checks
        //    `compositor_conn.is_some()`.
        if let Some(idx) = comp_idx {
            if pfds[idx].revents != 0 {
                self.service_compositor();
            }
        }
        if let Some(idx) = mod_idx {
            if pfds[idx].revents != 0 {
                self.service_moderamen();
            }
        }
        let mut drop_mem = Vec::new();
        for (offset, pfd) in pfds[mem_start..status_start].iter().enumerate() {
            if pfd.revents != 0 && !self.service_memfed(offset) {
                drop_mem.push(offset);
            }
        }
        for idx in drop_mem.into_iter().rev() {
            self.memfed_conns.remove(idx);
        }

        let mut drop_status = Vec::new();
        for (offset, pfd) in pfds[status_start..door_start].iter().enumerate() {
            if pfd.revents != 0 && !self.service_status(offset) {
                drop_status.push(offset);
            }
        }
        for idx in drop_status.into_iter().rev() {
            self.status_conns.remove(idx);
        }

        // 2. Accept on control listeners.
        if pfds[0].revents & libc::POLLIN != 0 {
            self.accept_compositor();
        }
        if pfds[1].revents & libc::POLLIN != 0 {
            self.accept_moderamen();
        }
        if pfds[2].revents & libc::POLLIN != 0 {
            self.accept_memfed();
        }
        if pfds[3].revents & libc::POLLIN != 0 {
            self.accept_status();
        }

        // 3. Accept on ready app doors and dispatch to bounded LaunchPool.
        for (offset, pfd) in pfds[door_start..].iter().enumerate() {
            if pfd.revents & libc::POLLIN != 0 {
                self.accept_door(offset);
            }
        }
    }

    fn fetch_snapshot(&mut self) -> io::Result<AuthoritySnapshot> {
        if let Some(ref snap) = self.auth.test_snapshot {
            return Ok(snap.clone());
        }
        let now = Instant::now();
        if let Some((at, ref snap)) = self.cached_snapshot {
            if now.saturating_duration_since(at) < SNAPSHOT_CACHE_TTL {
                return Ok(snap.clone());
            }
        }
        let fresh = AuthoritySnapshot::fetch(&self.portcullis_sock)?;
        self.cached_snapshot = Some((now, fresh.clone()));
        Ok(fresh)
    }

    fn accept_compositor(&mut self) {
        let Ok((mut stream, _)) = self.listeners.compositor.accept() else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let Ok((uid, _)) = peer_eid(&stream) else {
            return;
        };
        if uid != self.auth.frescod_uid {
            warn!("gpu-brokerd: refused compositor.sock peer uid={uid}");
            let _ = write_error(&mut stream, ERR_DENIED, "unauthorized compositor uid");
            return;
        }
        if self.auth.require_service_snapshot {
            match self.fetch_snapshot() {
                Ok(snap) if snap.verify_service("atrium-frescod", uid).is_some() => {}
                Ok(_) => {
                    warn!("gpu-brokerd: ServiceSnapshot rejected compositor uid={uid}");
                    let _ = write_error(&mut stream, ERR_DENIED, "service snapshot mismatch");
                    return;
                }
                Err(e) => {
                    warn!("gpu-brokerd: ServiceSnapshot error verifying compositor: {e}");
                    let _ = write_error(&mut stream, ERR_DENIED, "service snapshot unavailable");
                    return;
                }
            }
        }
        // Spec §4.1.2: at most one live compositor connection at a time; a new
        // connection replaces an old one only after the prior socket hits EOF.
        if self.compositor_conn.is_some() {
            warn!("gpu-brokerd: rejecting second concurrent compositor.sock connection");
            let _ = write_error(&mut stream, ERR_BUSY, "compositor already connected");
            return;
        }
        let Ok(conn) = BufferedConn::new(stream) else {
            return;
        };
        info!("gpu-brokerd: accepted verified compositor connection (uid={uid})");
        self.compositor_conn = Some(conn);
    }

    fn service_compositor(&mut self) {
        let Some(mut conn) = self.compositor_conn.take() else {
            return;
        };
        let (frames, eof) = match conn.drain_frames() {
            Ok(pair) => pair,
            Err(msg) => {
                let _ = write_error(&mut conn.stream, ERR_INVALID, msg);
                info!("gpu-brokerd: compositor.sock disconnected ({msg})");
                return;
            }
        };
        let mut keep = !eof;
        for frame in frames {
            let ok = match frame.op {
                OP_COMPOSITOR_CAPS => {
                    let reply = CompositorCapsReply {
                        gpus: self.gpu_mgr.compositor_caps(),
                    };
                    write_json_frame(&mut conn.stream, OP_COMPOSITOR_CAPS_REPLY, &reply).is_ok()
                }
                OP_MINT_COMPOSITOR => {
                    match serde_json::from_slice::<MintCompositorReq>(&frame.payload) {
                        Ok(req) => self.handle_mint_compositor(&mut conn.stream, req),
                        Err(_) => {
                            let _ =
                                write_error(&mut conn.stream, ERR_INVALID, "bad MintCompositorReq");
                            false
                        }
                    }
                }
                OP_MINT_F6_CLIENT => {
                    match serde_json::from_slice::<MintF6ClientReq>(&frame.payload) {
                        Ok(req) => self.handle_mint_f6_client(&mut conn.stream, req),
                        Err(_) => {
                            let _ =
                                write_error(&mut conn.stream, ERR_INVALID, "bad MintF6ClientReq");
                            false
                        }
                    }
                }
                _ => {
                    let _ = write_error(&mut conn.stream, ERR_INVALID, "unknown compositor op");
                    false
                }
            };
            if !ok {
                keep = false;
                break;
            }
        }
        if keep {
            self.compositor_conn = Some(conn);
        } else {
            info!("gpu-brokerd: compositor.sock disconnected");
        }
    }

    fn handle_mint_compositor(&mut self, stream: &mut UnixStream, req: MintCompositorReq) -> bool {
        let frescod_jid = match self.fetch_snapshot() {
            Ok(snap) => match snap.verify_service("atrium-frescod", self.auth.frescod_uid) {
                Some(svc) => svc.jid,
                None => {
                    let _ = write_error(stream, ERR_DENIED, "atrium-frescod not in ServiceSnapshot");
                    return true;
                }
            },
            Err(e) => {
                warn!("gpu-brokerd: mint_compositor authority snapshot failed: {e}");
                let _ = write_error(stream, ERR_INTERNAL, &format!("snapshot failed: {e}"));
                return true;
            }
        };
        match self
            .gpu_mgr
            .mint_compositor(req.gpu_index, frescod_jid, self.auth.frescod_uid)
        {
            Ok((dev_fd, proven_isolation, isa_name)) => {
                let reply = MintOkReply {
                    gpu_index: req.gpu_index,
                    proven_isolation,
                    isa_name,
                };
                if write_json_frame(stream, OP_MINT_OK, &reply).is_err() {
                    return false;
                }
                // Pass `dev_fd` over SCM_RIGHTS and drop broker's copy immediately!
                send_single_fd(stream, dev_fd).is_ok()
            }
            Err(e) => {
                let _ = write_error(stream, ERR_DENIED, &format!("mint_compositor failed: {e}"));
                true
            }
        }
    }

    fn handle_mint_f6_client(&mut self, stream: &mut UnixStream, req: MintF6ClientReq) -> bool {
        if req.app_uid == 0 || req.app_jid < 0 {
            let _ = write_error(stream, ERR_INVALID, "invalid F6 app_uid/app_jid");
            return true;
        }
        // Audit `(app_uid, app_jid)` against live `InstanceSnapshot` (spec §3.2.3).
        // When `req.app_jid == 0` (frescod passes app_uid from peer cred), resolve
        // the authoritative kernel jid from `InstanceSnapshot`; fail closed if absent.
        let resolved_jid = if self.auth.require_service_snapshot || req.app_jid == 0 {
            match self.fetch_snapshot() {
                Ok(snap) => {
                    let found = if req.app_jid > 0 {
                        snap.instances
                            .iter()
                            .find(|i| i.jid == req.app_jid && i.uid == req.app_uid)
                            .map(|i| i.jid)
                    } else {
                        snap.instances
                            .iter()
                            .find(|i| i.uid == req.app_uid && i.jid > 0)
                            .map(|i| i.jid)
                    };
                    match found {
                        Some(jid) => jid,
                        None => {
                            let _ =
                                write_error(stream, ERR_DENIED, "F6 client not in InstanceSnapshot");
                            return true;
                        }
                    }
                }
                Err(e) => {
                    warn!("gpu-brokerd: mint_f6_client authority snapshot failed: {e}");
                    let _ = write_error(stream, ERR_DENIED, &format!("snapshot unavailable: {e}"));
                    return true;
                }
            }
        } else {
            req.app_jid
        };
        match self.gpu_mgr.mint_f6_client(resolved_jid, req.app_uid) {
            Ok((dev_fd, gpu_index, isa_name)) => {
                let reply = MintOkReply {
                    gpu_index,
                    proven_isolation: true,
                    isa_name,
                };
                if write_json_frame(stream, OP_MINT_OK, &reply).is_err() {
                    return false;
                }
                send_single_fd(stream, dev_fd).is_ok()
            }
            Err(e) => {
                let _ = write_error(stream, ERR_BUSY, &format!("mint_f6_client failed: {e}"));
                true
            }
        }
    }

    fn accept_moderamen(&mut self) {
        let Ok((mut stream, _)) = self.listeners.moderamen.accept() else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let Ok((uid, _)) = peer_eid(&stream) else {
            return;
        };
        if uid != self.auth.moderamen_uid {
            warn!("gpu-brokerd: refused moderamen.sock peer uid={uid}");
            let _ = write_error(&mut stream, ERR_DENIED, "unauthorized moderamen uid");
            return;
        }
        if self.auth.require_service_snapshot {
            match self.fetch_snapshot() {
                Ok(snap) if snap.verify_service("atrium-moderamend", uid).is_some() => {}
                Ok(_) => {
                    let _ = write_error(&mut stream, ERR_DENIED, "moderamen snapshot mismatch");
                    return;
                }
                Err(e) => {
                    warn!("gpu-brokerd: ServiceSnapshot error verifying moderamen: {e}");
                    let _ = write_error(&mut stream, ERR_DENIED, "service snapshot unavailable");
                    return;
                }
            }
        }
        let Ok(conn) = BufferedConn::new(stream) else {
            return;
        };
        self.moderamen_conn = Some(conn);
    }

    fn service_moderamen(&mut self) {
        let Some(mut conn) = self.moderamen_conn.take() else {
            return;
        };
        let (frames, eof) = match conn.drain_frames() {
            Ok(pair) => pair,
            Err(msg) => {
                let _ = write_error(&mut conn.stream, ERR_INVALID, msg);
                // Spec §6.1.5: fail-closed revert immediately on moderamen.sock error/EOF.
                self.clear_focus_lease("moderamen.sock error");
                return;
            }
        };
        let mut keep = !eof;
        for frame in frames {
            let ok = match frame.op {
                OP_FOCUS_LEASE => match decode_focus_lease(&frame.payload) {
                    Ok(lease) => match self.apply_focus_lease(lease) {
                        Ok(()) => write_frame(&mut conn.stream, OP_OK, &[]).is_ok(),
                        Err(e) => {
                            warn!("gpu-brokerd: FocusLease refused (authority failure): {e}");
                            write_error(
                                &mut conn.stream,
                                ERR_INTERNAL,
                                &format!("authority snapshot unavailable: {e}"),
                            )
                            .is_ok()
                        }
                    },
                    Err(e) => {
                        let _ = write_error(&mut conn.stream, ERR_INVALID, &format!("{e}"));
                        false
                    }
                },
                OP_FOCUS_RELEASE => {
                    match serde_json::from_slice::<GpuFocusRelease>(&frame.payload) {
                        Ok(rel) => {
                            if self
                                .active_focus
                                .as_ref()
                                .is_some_and(|f| f.lease_id == rel.lease_id || rel.lease_id == 0)
                            {
                                self.clear_focus_lease("explicit release");
                            }
                            write_frame(&mut conn.stream, OP_OK, &[]).is_ok()
                        }
                        Err(_) => {
                            let _ = write_error(&mut conn.stream, ERR_INVALID, "bad FocusRelease");
                            false
                        }
                    }
                }
                _ => {
                    let _ = write_error(&mut conn.stream, ERR_INVALID, "unknown moderamen op");
                    false
                }
            };
            if !ok {
                keep = false;
                break;
            }
        }
        if keep {
            self.moderamen_conn = Some(conn);
        } else {
            // Spec §6.1.5: fail-closed revert immediately on moderamen.sock EOF/disconnect.
            self.clear_focus_lease("moderamen.sock EOF");
        }
    }

    fn apply_focus_lease(&mut self, lease: crate::proto::GpuFocusLease) -> io::Result<()> {
        // Fail closed on authority lookup failure (Finding 10): never record an
        // active focus lease with an empty fallback snapshot.
        let snap = self.fetch_snapshot()?;
        let frescod_jid = snap
            .verify_service("atrium-frescod", self.auth.frescod_uid)
            .map(|s| s.jid);

        let resolve_list = |refs: &[crate::proto::JailRef]| -> Vec<i32> {
            refs.iter()
                .filter(|r| r.jail_name != "atrium-frescod")
                .filter_map(|r| snap.resolve_app_jid(&r.jail_name, r.jail_gen))
                .collect()
        };
        let u0 = resolve_list(&lease.active_u0);
        let u1 = resolve_list(&lease.companions_u1);
        let u2 = resolve_list(&lease.occluded_u2);

        self.gpu_mgr
            .apply_focus_tiers(frescod_jid, &u0, &u1, &u2, lease.ttl_ms);

        if lease.evict_background_vram_bytes > 0 {
            for &jid in &u2 {
                let _ = self
                    .gpu_mgr
                    .evict_jail_vram(jid, lease.evict_background_vram_bytes);
            }
        }

        let mut affected = Vec::with_capacity(u0.len() + u1.len() + u2.len());
        affected.extend_from_slice(&u0);
        affected.extend_from_slice(&u1);
        affected.extend_from_slice(&u2);

        let u0_jails = lease
            .active_u0
            .into_iter()
            .map(|r| r.jail_name)
            .collect();
        self.active_focus = Some(ActiveFocusLease {
            lease_id: lease.lease_id,
            expires_at: Instant::now() + Duration::from_millis(lease.ttl_ms as u64),
            u0_jails,
            affected_jids: affected,
            occluded_jids: u2,
            posture_hint: lease.posture_hint,
        });
        self.broadcast_status();
        Ok(())
    }

    fn clear_focus_lease(&mut self, why: &str) {
        if let Some(prev) = self.active_focus.take() {
            info!(
                "gpu-brokerd: releasing FocusLease {} ({why})",
                prev.lease_id
            );
            self.gpu_mgr.release_focus_tiers(&prev.affected_jids);
            self.broadcast_status();
        }
    }

    fn expire_focus_if_due(&mut self) {
        if self
            .active_focus
            .as_ref()
            .is_some_and(|f| Instant::now() >= f.expires_at)
        {
            self.clear_focus_lease("TTL expired");
        }
    }

    fn accept_memfed(&mut self) {
        let Ok((mut stream, _)) = self.listeners.memfed.accept() else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let Ok((uid, _)) = peer_eid(&stream) else {
            return;
        };
        if uid != self.auth.memfed_uid && uid != self.auth.memoryd_uid {
            warn!("gpu-brokerd: refused memfed.sock peer uid={uid}");
            let _ = write_error(&mut stream, ERR_DENIED, "unauthorized memfed/memoryd uid");
            return;
        }
        if self.auth.require_service_snapshot {
            let expected_jail = if uid == self.auth.memfed_uid {
                "atrium-memfed"
            } else {
                "atrium-memoryd"
            };
            match self.fetch_snapshot() {
                Ok(snap) if snap.verify_service(expected_jail, uid).is_some() => {}
                Ok(_) => {
                    let _ = write_error(&mut stream, ERR_DENIED, "memfed snapshot mismatch");
                    return;
                }
                Err(e) => {
                    warn!("gpu-brokerd: ServiceSnapshot error verifying memfed: {e}");
                    let _ = write_error(&mut stream, ERR_DENIED, "service snapshot unavailable");
                    return;
                }
            }
        }
        if self.memfed_conns.len() >= 8 {
            let _ = write_error(&mut stream, ERR_BUSY, "too many memfed connections");
            return;
        }
        let Ok(conn) = BufferedConn::new(stream) else {
            return;
        };
        self.memfed_conns.push(conn);
    }

    fn service_memfed(&mut self, idx: usize) -> bool {
        let (frames, eof) = match self.memfed_conns[idx].drain_frames() {
            Ok(pair) => pair,
            Err(msg) => {
                let _ = write_error(&mut self.memfed_conns[idx].stream, ERR_INVALID, msg);
                return false;
            }
        };
        for frame in frames {
            let ok = match frame.op {
                OP_GET_GPU_MEM_USAGE => {
                    let snap = match self.fetch_snapshot() {
                        Ok(s) => s,
                        Err(e) => {
                            warn!("gpu-brokerd: GET_GPU_MEM_USAGE authority snapshot failed: {e}");
                            let _ = write_error(
                                &mut self.memfed_conns[idx].stream,
                                ERR_INTERNAL,
                                &format!("authority snapshot unavailable: {e}"),
                            );
                            continue;
                        }
                    };
                    let raw = self.gpu_mgr.enum_all_usage();
                    let mut total_sys = 0u64;
                    let mut total_vram = 0u64;
                    let mut entries = Vec::with_capacity(raw.len().min(MAX_USAGE_ENTRIES));
                    for u in raw.into_iter().take(MAX_USAGE_ENTRIES) {
                        total_sys = total_sys.saturating_add(u.system_bytes);
                        total_vram = total_vram.saturating_add(u.vram_bytes);
                        let (jail_name, jail_gen) = snap
                            .lookup_by_jid(u.jail_id)
                            .unwrap_or_else(|| (format!("jid-{}", u.jail_id), 0));
                        entries.push(GpuMemUsageEntry {
                            jail_name,
                            jail_gen,
                            vram_bytes: u.vram_bytes,
                            system_bytes: u.system_bytes,
                            pinned_bytes: u.pinned_bytes,
                            reclaimable_bytes: u.reclaimable_bytes,
                            active_queues: u.active_queues,
                        });
                    }
                    let reply = GpuMemUsageReply {
                        total_gpu_system_bytes: total_sys,
                        total_gpu_vram_bytes: total_vram,
                        entries,
                    };
                    write_json_frame(
                        &mut self.memfed_conns[idx].stream,
                        OP_GPU_MEM_USAGE,
                        &reply,
                    )
                    .is_ok()
                }
                OP_SET_GPU_QUOTA => {
                    let Ok(req) = serde_json::from_slice::<SetGpuQuotaReq>(&frame.payload) else {
                        let _ = write_error(
                            &mut self.memfed_conns[idx].stream,
                            ERR_INVALID,
                            "bad SetGpuQuotaReq",
                        );
                        return false;
                    };
                    if req.validate().is_err() || req.jail_name == "atrium-frescod" {
                        let _ = write_error(
                            &mut self.memfed_conns[idx].stream,
                            ERR_DENIED,
                            "invalid/protected jail",
                        );
                        continue;
                    }
                    let snap = match self.fetch_snapshot() {
                        Ok(s) => s,
                        Err(e) => {
                            warn!("gpu-brokerd: SET_GPU_QUOTA authority snapshot failed: {e}");
                            let _ = write_error(
                                &mut self.memfed_conns[idx].stream,
                                ERR_INTERNAL,
                                &format!("authority snapshot unavailable: {e}"),
                            );
                            continue;
                        }
                    };
                    let Some(jid) = snap.resolve_app_jid(&req.jail_name, req.jail_gen) else {
                        let _ = write_error(
                            &mut self.memfed_conns[idx].stream,
                            ERR_INVALID,
                            "stale jail_gen",
                        );
                        continue;
                    };
                    match self
                        .gpu_mgr
                        .set_jail_quota(jid, req.system_bytes_cap, req.vram_bytes_cap)
                    {
                        Ok(()) => {
                            write_frame(&mut self.memfed_conns[idx].stream, OP_OK, &[]).is_ok()
                        }
                        Err(e) => {
                            let _ = write_error(
                                &mut self.memfed_conns[idx].stream,
                                ERR_INTERNAL,
                                &format!("set_quota failed: {e}"),
                            );
                            true
                        }
                    }
                }
                OP_MEM_PRESSURE => {
                    let Ok(req) = serde_json::from_slice::<MemPressureReq>(&frame.payload) else {
                        let _ = write_error(
                            &mut self.memfed_conns[idx].stream,
                            ERR_INVALID,
                            "bad MemPressureReq",
                        );
                        return false;
                    };
                    if req.validate().is_err() || req.jail_name == "atrium-frescod" {
                        let _ = write_error(
                            &mut self.memfed_conns[idx].stream,
                            ERR_DENIED,
                            "invalid/protected jail",
                        );
                        continue;
                    }
                    if req.jail_name.is_empty() {
                        // System-wide background pressure from memfed / memoryd.
                        let mut total_freed = 0u64;
                        let mut any_supported = false;
                        let mut any_evict_attempted = false;
                        let mut any_error = false;
                        if req.level == MemPressureLevel::EvictOccluded {
                            if let Some(ref focus) = self.active_focus {
                                for &jid in &focus.occluded_jids {
                                    any_evict_attempted = true;
                                    let out = self
                                        .gpu_mgr
                                        .evict_jail_vram(jid, req.target_reclaim_bytes);
                                    total_freed = total_freed.saturating_add(out.freed_bytes);
                                    if !out.unsupported {
                                        any_supported = true;
                                    }
                                    if out.had_error {
                                        any_error = true;
                                    }
                                }
                            }
                        }
                        if any_error && total_freed == 0 {
                            write_error(
                                &mut self.memfed_conns[idx].stream,
                                ERR_INTERNAL,
                                "vram eviction failed",
                            )
                            .is_ok()
                        } else {
                            let reply = MemPressureReply {
                                freed_bytes: total_freed,
                                unsupported: any_evict_attempted && !any_supported,
                            };
                            write_json_frame(&mut self.memfed_conns[idx].stream, OP_OK, &reply)
                                .is_ok()
                        }
                    } else {
                        let snap = match self.fetch_snapshot() {
                            Ok(s) => s,
                            Err(e) => {
                                warn!("gpu-brokerd: MEM_PRESSURE authority snapshot failed: {e}");
                                let _ = write_error(
                                    &mut self.memfed_conns[idx].stream,
                                    ERR_INTERNAL,
                                    &format!("authority snapshot unavailable: {e}"),
                                );
                                continue;
                            }
                        };
                        let Some(jid) = snap.resolve_app_jid(&req.jail_name, req.jail_gen) else {
                            let _ = write_error(
                                &mut self.memfed_conns[idx].stream,
                                ERR_INVALID,
                                "stale jail_gen",
                            );
                            continue;
                        };
                        match req.level {
                            MemPressureLevel::Trim => {
                                let reply = MemPressureReply {
                                    freed_bytes: 0,
                                    unsupported: false,
                                };
                                write_json_frame(
                                    &mut self.memfed_conns[idx].stream,
                                    OP_OK,
                                    &reply,
                                )
                                .is_ok()
                            }
                            MemPressureLevel::EvictOccluded => {
                                let out = self
                                    .gpu_mgr
                                    .evict_jail_vram(jid, req.target_reclaim_bytes);
                                if out.had_error && out.freed_bytes == 0 {
                                    write_error(
                                        &mut self.memfed_conns[idx].stream,
                                        ERR_INTERNAL,
                                        "vram eviction failed",
                                    )
                                    .is_ok()
                                } else {
                                    let reply = MemPressureReply {
                                        freed_bytes: out.freed_bytes,
                                        unsupported: out.unsupported,
                                    };
                                    write_json_frame(
                                        &mut self.memfed_conns[idx].stream,
                                        OP_OK,
                                        &reply,
                                    )
                                    .is_ok()
                                }
                            }
                        }
                    }
                }
                _ => {
                    let _ = write_error(
                        &mut self.memfed_conns[idx].stream,
                        ERR_INVALID,
                        "unknown memfed op",
                    );
                    false
                }
            };
            if !ok {
                return false;
            }
        }
        !eof
    }

    fn is_watchdog_uid(&self, uid: u32) -> bool {
        uid == 0 || uid == self.auth.watchdog_uid
    }

    fn accept_status(&mut self) {
        let Ok((mut stream, _)) = self.listeners.status.accept() else {
            return;
        };
        let Ok((uid, _)) = peer_eid(&stream) else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        if self.is_watchdog_uid(uid) {
            let wd_count = self
                .status_conns
                .iter()
                .filter(|c| self.is_watchdog_uid(c.peer_uid))
                .count();
            if wd_count >= MAX_WATCHDOG_CONNS {
                let _ = write_error(&mut stream, ERR_BUSY, "too many watchdog connections");
                return;
            }
        } else {
            let non_root_count = self
                .status_conns
                .iter()
                .filter(|c| !self.is_watchdog_uid(c.peer_uid))
                .count();
            if non_root_count >= MAX_STATUS_SUBSCRIBERS {
                let _ = write_error(&mut stream, ERR_BUSY, "max status subscribers (32) reached");
                return;
            }
            let same_uid_count = self
                .status_conns
                .iter()
                .filter(|c| c.peer_uid == uid)
                .count();
            if same_uid_count >= MAX_STATUS_PER_UID {
                let _ = write_error(&mut stream, ERR_BUSY, "per-uid status connection limit (4) reached");
                return;
            }
        }
        self.status_conns.push(StatusConn {
            stream,
            peer_uid: uid,
            subscribed: false,
            rx_buf: Vec::new(),
        });
    }

    fn service_status(&mut self, idx: usize) -> bool {
        let status = self.current_status();
        let conn = &mut self.status_conns[idx];
        let mut eof = false;
        let mut scratch = [0u8; 4096];
        loop {
            match conn.stream.read(&mut scratch) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    if conn.rx_buf.len().saturating_add(n) > HEADER_BYTES + MAX_FRAME_BYTES {
                        let _ = write_error(&mut conn.stream, ERR_INVALID, "status rx buffer exceeded");
                        return false;
                    }
                    conn.rx_buf.extend_from_slice(&scratch[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            }
        }

        loop {
            if conn.rx_buf.len() < HEADER_BYTES {
                break;
            }
            // Validate header eagerly before waiting on remaining payload bytes.
            if conn.rx_buf[0..4] != WIRE_MAGIC {
                let _ = write_error(&mut conn.stream, ERR_INVALID, "bad control frame magic");
                return false;
            }
            let version = u16::from_le_bytes([conn.rx_buf[4], conn.rx_buf[5]]);
            if version != WIRE_VERSION {
                let _ = write_error(&mut conn.stream, ERR_INVALID, "unsupported control frame version");
                return false;
            }
            let declared_len = u32::from_le_bytes([
                conn.rx_buf[8],
                conn.rx_buf[9],
                conn.rx_buf[10],
                conn.rx_buf[11],
            ]) as usize;
            if declared_len > MAX_FRAME_BYTES {
                let _ = write_error(&mut conn.stream, ERR_INVALID, "control frame exceeds 16 KiB");
                return false;
            }
            let total = HEADER_BYTES + declared_len;
            if conn.rx_buf.len() < total {
                break;
            }
            let (frame, consumed) = match decode_frame_slice(&conn.rx_buf[..total]) {
                Ok(pair) => pair,
                Err(_) => {
                    let _ = write_error(&mut conn.stream, ERR_INVALID, "invalid status frame");
                    return false;
                }
            };
            conn.rx_buf.drain(..consumed);

            let ok = match frame.op {
                OP_WATCHDOG_PING => {
                    // Supervisor watchdog liveness ping: reply immediately on reactor thread.
                    write_frame(&mut conn.stream, OP_WATCHDOG_PONG, &[]).is_ok()
                }
                OP_GET_STATUS => {
                    write_json_frame(&mut conn.stream, OP_STATUS_EVENT, &status).is_ok()
                }
                OP_SUBSCRIBE_STATUS => {
                    conn.subscribed = true;
                    write_json_frame(&mut conn.stream, OP_STATUS_EVENT, &status).is_ok()
                }
                _ => {
                    let _ = write_error(&mut conn.stream, ERR_INVALID, "unknown status op");
                    false
                }
            };
            if !ok {
                return false;
            }
        }

        !eof
    }

    fn broadcast_status(&mut self) {
        let status = self.current_status();
        self.status_conns.retain_mut(|conn| {
            if !conn.subscribed {
                return true;
            }
            write_json_frame(&mut conn.stream, OP_STATUS_EVENT, &status).is_ok()
        });
    }

    fn accept_door(&mut self, door_idx: usize) {
        let accepted = {
            let guard = self.doors.lock().unwrap_or_else(|e| e.into_inner());
            let Some((listener, info)) = guard.get(door_idx) else {
                return;
            };
            match listener.accept() {
                Ok((stream, _)) => Some((stream, info.clone())),
                Err(_) => None,
            }
        };
        let Some((stream, door)) = accepted else {
            return;
        };
        let Some(ref pool) = self.launch_pool else {
            return;
        };
        let focus_active = self.active_focus.is_some();
        let focus_u0 = self
            .active_focus
            .as_ref()
            .is_some_and(|f| f.u0_jails.iter().any(|j| j == &door.jail_name));
        let job = LaunchJob {
            stream,
            door,
            focus_active,
            focus_u0,
            thermal: self.thermal_tier,
        };
        if let Err(e) = pool.try_enqueue(job) {
            warn!("gpu-brokerd: launch pool backpressure: {e}");
        }
    }
}

fn send_single_fd(stream: &UnixStream, fd: OwnedFd) -> io::Result<()> {
    atrium_fdpass::send_fd(stream.as_raw_fd(), fd.as_raw_fd())?;
    // `fd` drops here, closing broker's copy immediately after SCM_RIGHTS send.
    drop(fd);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{read_frame, BrokerStatus, GpuFocusLease, JailRef, OP_ERROR};
    use portcullis_ipc::{InstanceSnapshotEntry, ServiceSnapshotEntry};

    fn my_uid() -> u32 {
        // SAFETY: `geteuid(2)` is always safe.
        unsafe { libc::geteuid() }
    }

    fn setup_test_reactor(
        dir: &std::path::Path,
        auth: ControlAuthConfig,
    ) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>, PathBuf, PathBuf, PathBuf, PathBuf) {
        std::fs::create_dir_all(dir).expect("mkdir");
        let comp_p = dir.join("compositor.sock");
        let mod_p = dir.join("moderamen.sock");
        let mem_p = dir.join("memfed.sock");
        let stat_p = dir.join("status.sock");

        let listeners = ControlListeners {
            compositor: UnixListener::bind(&comp_p).expect("bind comp"),
            moderamen: UnixListener::bind(&mod_p).expect("bind mod"),
            memfed: UnixListener::bind(&mem_p).expect("bind mem"),
            status: UnixListener::bind(&stat_p).expect("bind stat"),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let mut reactor = ControlReactor::new(
            listeners,
            dir.join("portcullis.sock"),
            auth,
            Arc::new(GpuManager::empty_for_test()),
            None,
            Arc::new(Mutex::new(Vec::new())),
            1,
            stop_clone,
        )
        .expect("new reactor");

        let handle = std::thread::spawn(move || reactor.run());
        (stop, handle, comp_p, mod_p, mem_p, stat_p)
    }

    #[test]
    fn watchdog_focus_lease_status_and_peer_auth_e2e() {
        let uid = my_uid();
        let dir = std::env::temp_dir().join(format!("gpu-brokerd-reactor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let snap = AuthoritySnapshot {
            instances: vec![InstanceSnapshotEntry {
                jail_name: "app-game-1".into(),
                jid: 42,
                jail_gen: 7,
                app_id: "org.example.game".into(),
                owner: "alice".into(),
                uid,
                persona: Some("default".into()),
                interactive_realtime: true,
                worker_jails: vec![],
            }],
            services: vec![
                ServiceSnapshotEntry {
                    jail_name: "atrium-frescod".into(),
                    jid: 10,
                    jail_gen: 1,
                    uid: uid + 999, // intentionally mismatched to test compositor denial
                },
                ServiceSnapshotEntry {
                    jail_name: "atrium-moderamend".into(),
                    jid: 11,
                    jail_gen: 2,
                    uid,
                },
                ServiceSnapshotEntry {
                    jail_name: "atrium-memfed".into(),
                    jid: 12,
                    jail_gen: 3,
                    uid,
                },
            ],
        };

        let auth = ControlAuthConfig {
            frescod_uid: uid + 999,
            moderamen_uid: uid,
            memfed_uid: uid,
            memoryd_uid: uid + 1000,
            watchdog_uid: 0,
            require_service_snapshot: true,
            test_snapshot: Some(snap),
        };
        let (stop, handle, comp_p, mod_p, mem_p, stat_p) = setup_test_reactor(&dir, auth);

        // 1. Watchdog ping on status.sock returns exact 12-byte OP_WATCHDOG_PONG.
        {
            let mut s = UnixStream::connect(&stat_p).expect("connect status");
            write_frame(&mut s, OP_WATCHDOG_PING, &[]).expect("send ping");
            let pong = read_frame(&mut s).expect("read pong");
            assert_eq!(pong.op, OP_WATCHDOG_PONG);
            assert!(pong.payload.is_empty());
        }

        // 2. Unauthorized compositor peer receives ERR_DENIED.
        {
            let mut s = UnixStream::connect(&comp_p).expect("connect comp");
            let reply = read_frame(&mut s).expect("read denied");
            assert_eq!(reply.op, OP_ERROR);
        }

        // 3. Subscribe on status.sock, apply FocusLease via moderamen.sock ->
        //    compile_paused flips true, then reverts to false on moderamen EOF!
        let mut sub = UnixStream::connect(&stat_p).expect("connect sub");
        sub.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write_frame(&mut sub, OP_SUBSCRIBE_STATUS, &[]).expect("subscribe");
        let f0 = read_frame(&mut sub).expect("initial status");
        assert_eq!(f0.op, OP_STATUS_EVENT);
        let st0: BrokerStatus = serde_json::from_slice(&f0.payload).expect("parse st0");
        assert!(!st0.compile_paused);

        let mut mod_s = UnixStream::connect(&mod_p).expect("connect moderamen");
        let lease = GpuFocusLease {
            lease_id: 99,
            ttl_ms: 8_000,
            active_u0: vec![JailRef {
                jail_name: "app-game-1".into(),
                jail_gen: 7,
            }],
            companions_u1: vec![],
            occluded_u2: vec![],
            posture_hint: 9,
            target_period_us: 16_666,
            evict_background_vram_bytes: 0,
        };
        write_json_frame(&mut mod_s, OP_FOCUS_LEASE, &lease).expect("send focus");
        let ack = read_frame(&mut mod_s).expect("focus ack");
        assert_eq!(ack.op, OP_OK);

        let f1 = read_frame(&mut sub).expect("paused status");
        let st1: BrokerStatus = serde_json::from_slice(&f1.payload).expect("parse st1");
        assert!(st1.compile_paused);
        assert_eq!(st1.active_high_perf_sessions, 1);

        // OP_GET_STATUS with empty payload returns OP_STATUS_EVENT reflecting compile_paused=true.
        {
            let mut gs = UnixStream::connect(&stat_p).expect("connect get_status");
            gs.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write_frame(&mut gs, OP_GET_STATUS, &[]).expect("send get_status");
            let ev = read_frame(&mut gs).expect("read status");
            assert_eq!(ev.op, OP_STATUS_EVENT);
            let parsed: BrokerStatus = serde_json::from_slice(&ev.payload).expect("parse status");
            assert!(parsed.compile_paused);
        }

        // Drop moderamen socket (EOF) -> fail-closed revert -> compile_paused = false!
        drop(mod_s);
        let f2 = read_frame(&mut sub).expect("reverted status");
        let st2: BrokerStatus = serde_json::from_slice(&f2.payload).expect("parse st2");
        assert!(!st2.compile_paused);
        assert_eq!(st2.active_high_perf_sessions, 0);

        // 4. memfed.sock GET_GPU_MEM_USAGE + system-wide OP_MEM_PRESSURE both succeed.
        {
            let mut ms = UnixStream::connect(&mem_p).expect("connect memfed");
            write_frame(&mut ms, OP_GET_GPU_MEM_USAGE, &[]).expect("send usage req");
            let ur = read_frame(&mut ms).expect("read usage reply");
            assert_eq!(ur.op, OP_GPU_MEM_USAGE);
            let parsed: GpuMemUsageReply = serde_json::from_slice(&ur.payload).expect("parse");
            assert_eq!(parsed.total_gpu_system_bytes, 0);

            let pressure = MemPressureReq {
                jail_name: String::new(),
                jail_gen: 0,
                level: MemPressureLevel::EvictOccluded,
                target_reclaim_bytes: 64 * 1024 * 1024,
            };
            write_json_frame(&mut ms, OP_MEM_PRESSURE, &pressure).expect("send global pressure");
            let pr = read_frame(&mut ms).expect("read pressure ack");
            assert_eq!(pr.op, OP_OK);
        }

        stop.store(true, Ordering::Release);
        handle.join().expect("reactor join");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_sock_h4_per_uid_cap_nonblocking_partial_and_watchdog_exemption() {
        use std::io::Write;
        let uid = my_uid();
        let dir = std::env::temp_dir().join(format!("gpu-brokerd-h4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Part A: Non-root per-UID cap (MAX_STATUS_PER_UID = 4) and stalled partial-header
        // client must not block concurrent pings on another connection.
        let auth_nonroot = ControlAuthConfig {
            frescod_uid: uid,
            moderamen_uid: uid,
            memfed_uid: uid,
            memoryd_uid: uid,
            watchdog_uid: 0, // current test uid is non-root
            require_service_snapshot: false,
            test_snapshot: Some(AuthoritySnapshot::default()),
        };
        let (stop, handle, comp_p, _mod_p, _mem_p, stat_p) =
            setup_test_reactor(&dir, auth_nonroot);

        // Open 1 stalled partial-header client (writes only 3 bytes "AGB" and stalls).
        let mut stalled = UnixStream::connect(&stat_p).expect("connect stalled");
        stalled.write_all(b"AGB").expect("write partial");

        // Open 3 more connections (total 4 == MAX_STATUS_PER_UID) and verify ping works immediately!
        let mut conns = Vec::new();
        for _ in 0..3 {
            let mut c = UnixStream::connect(&stat_p).expect("connect status");
            c.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            write_frame(&mut c, OP_WATCHDOG_PING, &[]).expect("ping");
            let pong = read_frame(&mut c).expect("pong despite stalled peer");
            assert_eq!(pong.op, OP_WATCHDOG_PONG);
            conns.push(c);
        }

        // 5th connection from same non-root UID must be rejected with ERR_BUSY.
        if uid != 0 {
            let mut fifth = UnixStream::connect(&stat_p).expect("connect 5th");
            fifth.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let reply = read_frame(&mut fifth).expect("read ERR_BUSY");
            assert_eq!(reply.op, OP_ERROR);
        }

        // M1: rapid compositor disconnect + reconnect succeeds without spurious ERR_BUSY.
        {
            let mut c1 = UnixStream::connect(&comp_p).expect("comp 1");
            c1.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            write_frame(&mut c1, OP_COMPOSITOR_CAPS, &[]).expect("caps 1");
            let r1 = read_frame(&mut c1).expect("caps reply 1");
            assert_eq!(r1.op, OP_COMPOSITOR_CAPS_REPLY);
            drop(c1);

            let mut c2 = UnixStream::connect(&comp_p).expect("comp 2");
            c2.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            write_frame(&mut c2, OP_COMPOSITOR_CAPS, &[]).expect("caps 2");
            let r2 = read_frame(&mut c2).expect("caps reply 2");
            assert_eq!(r2.op, OP_COMPOSITOR_CAPS_REPLY);
        }

        drop(stalled);
        drop(conns);
        stop.store(true, Ordering::Release);
        handle.join().expect("reactor join");

        // Part B: Watchdog UID is exempt from MAX_STATUS_SUBSCRIBERS (32) cap!
        let dir2 = std::env::temp_dir().join(format!("gpu-brokerd-h4-wd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(&dir2).expect("mkdir2");
        let stat_p2 = dir2.join("status.sock");
        let listeners = ControlListeners {
            compositor: UnixListener::bind(dir2.join("compositor.sock")).unwrap(),
            moderamen: UnixListener::bind(dir2.join("moderamen.sock")).unwrap(),
            memfed: UnixListener::bind(dir2.join("memfed.sock")).unwrap(),
            status: UnixListener::bind(&stat_p2).unwrap(),
        };
        let stop2 = Arc::new(AtomicBool::new(false));
        let auth_wd = ControlAuthConfig {
            watchdog_uid: uid,
            require_service_snapshot: false,
            test_snapshot: Some(AuthoritySnapshot::default()),
            ..ControlAuthConfig::default()
        };
        let mut reactor = ControlReactor::new(
            listeners,
            dir2.join("portcullis.sock"),
            auth_wd,
            Arc::new(GpuManager::empty_for_test()),
            None,
            Arc::new(Mutex::new(Vec::new())),
            1,
            Arc::clone(&stop2),
        )
        .expect("new reactor 2");
        // Pre-fill all 32 non-root subscriber slots with distinct fake non-root UIDs.
        let mut held_peers = Vec::new();
        for i in 0..MAX_STATUS_SUBSCRIBERS {
            let (a, b) = UnixStream::pair().expect("pair");
            a.set_nonblocking(true).unwrap();
            reactor.status_conns.push(StatusConn {
                stream: a,
                peer_uid: uid.wrapping_add(1000 + i as u32),
                subscribed: true,
                rx_buf: Vec::new(),
            });
            held_peers.push(b);
        }
        let handle2 = std::thread::spawn(move || reactor.run());

        // Watchdog ping MUST still succeed when all 32 non-root subscriber slots are full!
        let mut wd = UnixStream::connect(&stat_p2).expect("connect watchdog");
        wd.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        write_frame(&mut wd, OP_WATCHDOG_PING, &[]).expect("wd ping");
        let pong = read_frame(&mut wd).expect("wd pong under full subscriber table");
        assert_eq!(pong.op, OP_WATCHDOG_PONG);

        drop(held_peers);
        stop2.store(true, Ordering::Release);
        handle2.join().expect("reactor2 join");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn thermal_tier_change_broadcasts_status_and_pauses_compile() {
        let dir = std::env::temp_dir().join(format!("gpu-brokerd-therm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let listeners = ControlListeners {
            compositor: UnixListener::bind(dir.join("compositor.sock")).unwrap(),
            moderamen: UnixListener::bind(dir.join("moderamen.sock")).unwrap(),
            memfed: UnixListener::bind(dir.join("memfed.sock")).unwrap(),
            status: UnixListener::bind(dir.join("status.sock")).unwrap(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let mut reactor = ControlReactor::new(
            listeners,
            dir.join("portcullis.sock"),
            ControlAuthConfig {
                require_service_snapshot: false,
                test_snapshot: Some(AuthoritySnapshot::default()),
                ..ControlAuthConfig::default()
            },
            Arc::new(GpuManager::empty_for_test()),
            None,
            Arc::new(Mutex::new(Vec::new())),
            7,
            Arc::clone(&stop),
        )
        .expect("new reactor");

        let (srv, mut cli) = UnixStream::pair().expect("pair");
        srv.set_nonblocking(true).unwrap();
        cli.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        reactor.status_conns.push(StatusConn {
            stream: srv,
            peer_uid: 1000,
            subscribed: true,
            rx_buf: Vec::new(),
        });

        assert!(!reactor.current_status().compile_paused);
        reactor.update_thermal_tier(ThermalTier::Throttling);
        assert!(reactor.current_status().compile_paused);

        let frame = read_frame(&mut cli).expect("OP_STATUS_EVENT on thermal transition");
        assert_eq!(frame.op, OP_STATUS_EVENT);
        let status: BrokerStatus = serde_json::from_slice(&frame.payload).expect("json");
        assert!(status.compile_paused);
        assert_eq!(status.thermal_tier, ThermalTier::Throttling as u8);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stalled_control_peers_never_block_and_authority_errors_fail_closed() {
        use std::io::Write;
        let uid = my_uid();
        let dir = std::env::temp_dir().join(format!("gpu-brokerd-f8910-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let comp_p = dir.join("compositor.sock");
        let mod_p = dir.join("moderamen.sock");
        let mem_p = dir.join("memfed.sock");
        let stat_p = dir.join("status.sock");

        let listeners = ControlListeners {
            compositor: UnixListener::bind(&comp_p).unwrap(),
            moderamen: UnixListener::bind(&mod_p).unwrap(),
            memfed: UnixListener::bind(&mem_p).unwrap(),
            status: UnixListener::bind(&stat_p).unwrap(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        // No test_snapshot AND nonexistent portcullis.sock -> authority lookups MUST fail closed!
        let auth = ControlAuthConfig {
            frescod_uid: uid,
            moderamen_uid: uid,
            memfed_uid: uid,
            memoryd_uid: uid,
            watchdog_uid: uid,
            require_service_snapshot: false,
            test_snapshot: None,
        };
        let mut reactor = ControlReactor::new(
            listeners,
            dir.join("missing-portcullis.sock"),
            auth,
            Arc::new(GpuManager::empty_for_test()),
            None,
            Arc::new(Mutex::new(Vec::new())),
            11,
            Arc::clone(&stop),
        )
        .expect("new reactor");
        let handle = std::thread::spawn(move || reactor.run());

        // Finding 9: stalled 1-byte peers on compositor.sock, moderamen.sock, and memfed.sock
        // must NOT block a watchdog ping on status.sock (must finish well under 500 ms).
        let mut comp_stall = UnixStream::connect(&comp_p).expect("comp stall");
        let mut mod_stall = UnixStream::connect(&mod_p).expect("mod stall");
        let mut mem_stall = UnixStream::connect(&mem_p).expect("mem stall");
        comp_stall.write_all(&WIRE_MAGIC[..1]).unwrap();
        mod_stall.write_all(&WIRE_MAGIC[..1]).unwrap();
        mem_stall.write_all(&WIRE_MAGIC[..1]).unwrap();
        std::thread::sleep(Duration::from_millis(30));

        let t0 = Instant::now();
        let mut wd = UnixStream::connect(&stat_p).expect("wd connect");
        wd.set_read_timeout(Some(Duration::from_millis(350))).unwrap();
        write_frame(&mut wd, OP_WATCHDOG_PING, &[]).expect("wd ping");
        let pong = read_frame(&mut wd).expect("wd pong despite stalled control sockets");
        assert_eq!(pong.op, OP_WATCHDOG_PONG);
        assert!(
            t0.elapsed() < Duration::from_millis(350),
            "stalled control peers blocked reactor for {:?}",
            t0.elapsed()
        );

        drop(comp_stall);
        drop(mod_stall);
        drop(mem_stall);

        // Finding 10: authority lookup failure fails closed (OP_ERROR, never recording FocusLease
        // or faking stale jail_gen).
        {
            let mut ms = UnixStream::connect(&mod_p).expect("moderamen");
            ms.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let lease = crate::proto::GpuFocusLease {
                lease_id: 99,
                ttl_ms: 6000,
                active_u0: vec![crate::proto::JailRef {
                    jail_name: "app-game".into(),
                    jail_gen: 1,
                }],
                companions_u1: vec![],
                occluded_u2: vec![],
                posture_hint: 8,
                target_period_us: 16_667,
                evict_background_vram_bytes: 0,
            };
            write_json_frame(&mut ms, OP_FOCUS_LEASE, &lease).unwrap();
            let reply = read_frame(&mut ms).expect("focus reply");
            assert_eq!(reply.op, OP_ERROR, "authority failure must reject FocusLease");

            write_frame(&mut wd, OP_GET_STATUS, &[]).unwrap();
            let st_f = read_frame(&mut wd).unwrap();
            let st: BrokerStatus = serde_json::from_slice(&st_f.payload).unwrap();
            assert_eq!(
                st.active_high_perf_sessions, 0,
                "failed FocusLease must not record active focus"
            );
        }

        // Finding 8 & 10 on memfed.sock: missing authority returns ERR_INTERNAL (not stale jail_gen),
        // and global OP_MEM_PRESSURE returns structured MemPressureReply.
        {
            let mut mf = UnixStream::connect(&mem_p).expect("memfed");
            mf.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

            let q = SetGpuQuotaReq {
                jail_name: "app-game".into(),
                jail_gen: 1,
                system_bytes_cap: 1 << 20,
                vram_bytes_cap: 0,
            };
            write_json_frame(&mut mf, OP_SET_GPU_QUOTA, &q).unwrap();
            let qr = read_frame(&mut mf).unwrap();
            assert_eq!(qr.op, OP_ERROR);
            let qerr = String::from_utf8_lossy(&qr.payload);
            assert!(
                qerr.contains("authority snapshot unavailable"),
                "expected authority error, got {qerr:?}"
            );

            let p = MemPressureReq {
                jail_name: String::new(),
                jail_gen: 0,
                level: MemPressureLevel::EvictOccluded,
                target_reclaim_bytes: 4096,
            };
            write_json_frame(&mut mf, OP_MEM_PRESSURE, &p).unwrap();
            let pr = read_frame(&mut mf).unwrap();
            assert_eq!(pr.op, OP_OK);
            let mpr: MemPressureReply =
                serde_json::from_slice(&pr.payload).expect("MemPressureReply json");
            assert_eq!(mpr.freed_bytes, 0);
        }

        stop.store(true, Ordering::Release);
        handle.join().expect("reactor join");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
