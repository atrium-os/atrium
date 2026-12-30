//! App door protocol peeking (`AGNP` / `ASCC` / Aqueduct), `portcullis-doors`
//! subscription (`GPU_MAX_DOORS = 256`), `InstanceSnapshot` / `ServiceSnapshot`
//! lookup, and bounded `<= 16`-thread blocking worker launch pool (spec §5.3, §7).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use log::{info, warn};
use portcullis_ipc::{
    read_response, read_response_bounded, recv_fds, round_trip, send_fds, write_request,
    InstanceSnapshotEntry, Request, Response, ServiceSnapshotEntry, PROTO_VERSION,
};

use crate::cache::{open_persona_cache_dir, AttestationKey};
use crate::ctl::GpuManager;
use crate::policy::{
    app_id_from_jail_name, is_valid_app_id, is_valid_username, load_user_target_budget_for_app,
    GpuPreference,
};
use crate::proto::{TargetBudget, ThermalTier};

/// Service name registered in `portcullis-doors` for app GPU doors.
pub const DOOR_SERVICE: &str = "aqueduct-gpu";

/// Worker bundle app IDs launched via `portcullisd` `ExecInstance`.
pub const WORKER_APP_CPU: &str = "org.atrium.aqueduct.gpu";
pub const WORKER_APP_DIRECT: &str = "org.atrium.aqueduct.gpu-direct";
pub const WORKER_APP_NATIVE: &str = "org.atrium.aqueduct.gpu-native";
pub const WORKER_APP_SHADER_COMPILE: &str = "org.atrium.shader-compile";

/// Hard concurrency and capacity bounds (spec §7).
pub const GPU_MAX_DOORS: usize = 256;
pub const MAX_GLOBAL_EXECUTORS: usize = 64;
pub const MAX_PER_UID_EXECUTORS: usize = 8;
pub const MAX_GLOBAL_COMPILES: usize = 8;
pub const MAX_PER_UID_COMPILES: usize = 2;
pub const MAX_BG_COMPILES_FOCUS: usize = 1;
pub const MAX_LAUNCH_THREADS: usize = 16;
pub const MAX_LAUNCH_QUEUE: usize = 32;
const MAX_DOOR_FRAME: usize = 4096;

/// 4-byte wire magic prefixes (disjoint from Aqueduct's version byte `0x01`).
pub const NATIVE_WIRE_MAGIC: [u8; 4] = *b"AGNP";
pub const SHADER_COMPILE_WIRE_MAGIC: [u8; 4] = *b"ASCC";
pub const PROTOCOL_PEEK_TIMEOUT: Duration = Duration::from_millis(250);

/// Wire protocol identified on an incoming app door connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientProtocol {
    Aqueduct,
    Native,
    ShaderCompile,
}

enum PeekStep {
    Protocol(ClientProtocol),
    Partial,
    Empty,
    Eof,
}

fn peek_magic_once(client: &UnixStream) -> io::Result<PeekStep> {
    loop {
        let mut buf = [0u8; 4];
        // SAFETY: `buf` is a valid 4-byte stack buffer; `MSG_PEEK | MSG_DONTWAIT`
        // inspects queued bytes without consuming them or allocating.
        let n = unsafe {
            libc::recv(
                client.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            return Ok(PeekStep::Eof);
        }
        if n > 0 {
            let got = usize::try_from(n).unwrap_or(0).min(4);
            let is_native = buf[..got] == NATIVE_WIRE_MAGIC[..got];
            let is_compile = buf[..got] == SHADER_COMPILE_WIRE_MAGIC[..got];
            if !is_native && !is_compile {
                return Ok(PeekStep::Protocol(ClientProtocol::Aqueduct));
            }
            if got == 4 {
                return Ok(PeekStep::Protocol(if is_native {
                    ClientProtocol::Native
                } else {
                    ClientProtocol::ShaderCompile
                }));
            }
            return Ok(PeekStep::Partial);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(PeekStep::Empty),
            _ => return Err(err),
        }
    }
}

/// Non-destructive 4-byte `MSG_PEEK | MSG_DONTWAIT` protocol sniffer (spec §7).
///
/// - 0 bytes sent within `timeout` -> `Ok(Aqueduct)` (compat with lazy clients).
/// - Non-matching first byte -> immediate `Ok(Aqueduct)`.
/// - Full `AGNP` / `ASCC` -> `Ok(Native)` / `Ok(ShaderCompile)`.
/// - Stalled 1..=3-byte partial `AGNP`/`ASCC` prefix past `timeout` or peer
///   hangup -> **fail closed** (`Err(TimedOut / UnexpectedEof)`).
pub fn peek_client_protocol(
    client: &UnixStream,
    timeout: Duration,
    stop: Option<&AtomicBool>,
) -> io::Result<ClientProtocol> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    const POLL_EVENTS: libc::c_short = libc::POLLIN | libc::POLLRDHUP;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    const POLL_EVENTS: libc::c_short = libc::POLLIN;

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    const POLL_PEER_CLOSED: libc::c_short = libc::POLLHUP | libc::POLLRDHUP;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    const POLL_PEER_CLOSED: libc::c_short = libc::POLLHUP;

    const PARTIAL_SLICE: Duration = Duration::from_millis(5);
    let started = Instant::now();
    let mut saw_partial = false;

    loop {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "door stopped while peeking",
            ));
        }
        match peek_magic_once(client)? {
            PeekStep::Protocol(p) => return Ok(p),
            PeekStep::Eof => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer closed before protocol header",
                ));
            }
            PeekStep::Partial => saw_partial = true,
            PeekStep::Empty => {}
        }

        let elapsed = started.elapsed();
        if elapsed >= timeout {
            if saw_partial {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "stalled partial AGNP/ASCC prefix (fail-closed)",
                ));
            }
            return Ok(ClientProtocol::Aqueduct);
        }

        if saw_partial {
            let mut pfd = libc::pollfd {
                fd: client.as_raw_fd(),
                events: POLL_EVENTS,
                revents: 0,
            };
            // SAFETY: single valid `pollfd` on open descriptor.
            let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
            if rc > 0 && (pfd.revents & (POLL_PEER_CLOSED | libc::POLLERR | libc::POLLNVAL)) != 0 {
                // Re-peek once in case peer sent 4 bytes and shutdown(SHUT_WR).
                if let PeekStep::Protocol(p) = peek_magic_once(client)? {
                    return Ok(p);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer hung up after partial AGNP/ASCC prefix",
                ));
            }
            std::thread::sleep(PARTIAL_SLICE.min(timeout.saturating_sub(elapsed)));
            continue;
        }

        let rem_ms = timeout
            .saturating_sub(elapsed)
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: client.as_raw_fd(),
            events: POLL_EVENTS,
            revents: 0,
        };
        // SAFETY: single valid `pollfd` on open descriptor.
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(ClientProtocol::Aqueduct);
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "poll error on door connection",
            ));
        }
    }
}

/// Authoritative door metadata delivered by `portcullis-doors`.
#[derive(Debug, Clone)]
pub struct DoorInfo {
    pub jid: i32,
    pub jail_gen: u64,
    pub uid: u32,
    pub owner_uid: u32,
    pub jail_name: String,
    pub gpu_preference: GpuPreference,
}

/// Authoritative snapshot of running app instances and system services from `portcullisd`.
#[derive(Debug, Default, Clone)]
pub struct AuthoritySnapshot {
    pub instances: Vec<InstanceSnapshotEntry>,
    pub services: Vec<ServiceSnapshotEntry>,
}

impl AuthoritySnapshot {
    /// Query `portcullisd` for the current `InstanceSnapshot` + `services`.
    pub fn fetch(portcullis_sock: &Path) -> io::Result<Self> {
        let mut s = UnixStream::connect(portcullis_sock)?;
        let timeout = Some(Duration::from_secs(2));
        s.set_read_timeout(timeout)?;
        s.set_write_timeout(timeout)?;
        match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION })? {
            Response::Hello { .. } => {}
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("portcullisd hello unexpected: {other:?}"),
                ));
            }
        }
        match round_trip(&mut s, &Request::InstanceSnapshot)? {
            Response::InstanceSnapshot {
                instances,
                services,
                ..
            } => Ok(Self {
                instances,
                services,
            }),
            Response::Error { message } => {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected InstanceSnapshot reply: {other:?}"),
            )),
        }
    }

    /// Resolve `(jail_name, jail_gen)` authoritatively to its live kernel `jid`.
    pub fn resolve_app_jid(&self, jail_name: &str, jail_gen: u64) -> Option<i32> {
        for inst in &self.instances {
            if inst.jail_name == jail_name && inst.jail_gen == jail_gen && inst.jid > 0 {
                return Some(inst.jid);
            }
        }
        None
    }

    /// Look up a live system service jail by exact `(jail_name, uid)`.
    pub fn verify_service(&self, jail_name: &str, uid: u32) -> Option<&ServiceSnapshotEntry> {
        self.services
            .iter()
            .find(|s| s.jail_name == jail_name && s.uid == uid && s.jid > 0)
    }

    /// Reverse lookup from `jid` to `(jail_name, jail_gen)` for `memfed.sock` export.
    pub fn lookup_by_jid(&self, jid: i32) -> Option<(String, u64)> {
        for inst in &self.instances {
            if inst.jid == jid {
                return Some((inst.jail_name.clone(), inst.jail_gen));
            }
        }
        for svc in &self.services {
            if svc.jid == jid {
                return Some((svc.jail_name.clone(), svc.jail_gen));
            }
        }
        None
    }

    /// Resolve a `portcullis-doors` [`DoorInfo`] to its authoritative human
    /// `owner` username and unsanitized `app_id` without needing `/etc/pwd.db`
    /// inside the `gpu-brokerd` jail (handles both primary app jails and helper
    /// `worker_jails` such as `ludus-worker`).
    pub fn resolve_owner_and_app_for_door(&self, door: &DoorInfo) -> Option<(&str, &str)> {
        for inst in &self.instances {
            let gen_ok = |g: u64| door.jail_gen == 0 || g == 0 || g == door.jail_gen;
            let jid_ok = door.jid <= 0 || inst.jid <= 0 || inst.jid == door.jid;
            let direct_match = inst.jail_name == door.jail_name
                && gen_ok(inst.jail_gen)
                && jid_ok
                && (inst.uid == 0 || inst.uid == door.uid);
            let worker_match = !direct_match
                && inst
                    .worker_jails
                    .iter()
                    .any(|w| w.jail_name == door.jail_name && gen_ok(w.jail_gen));
            if direct_match || worker_match {
                if is_valid_username(&inst.owner) && is_valid_app_id(&inst.app_id) {
                    return Some((inst.owner.as_str(), inst.app_id.as_str()));
                }
                return None;
            }
        }
        None
    }
}

/// Active concurrency counters shared across launch worker threads.
#[derive(Default)]
pub struct SessionCounters {
    pub global_executors: usize,
    pub per_uid_executors: HashMap<u32, usize>,
    pub global_compiles: usize,
    pub per_uid_compiles: HashMap<u32, usize>,
}

#[derive(Debug, Clone, Copy)]
enum SlotKind {
    Compile,
    Executor,
}

struct LiveWorker {
    sock: UnixStream,
    kind: SlotKind,
    owner_uid: u32,
    label: String,
}

static INSTANCE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Job dispatched from the non-blocking reactor to the bounded launch pool.
pub struct LaunchJob {
    pub stream: UnixStream,
    pub door: DoorInfo,
    pub focus_active: bool,
    pub focus_u0: bool,
    pub thermal: ThermalTier,
}

/// Bounded `<= 16`-thread, `<= 32`-queued worker launch pool (spec §5.3.2, §7).
/// Keeps blocking `ExecInstance`, `CLIENT_OPEN`, and `mkdir`/`openat` completely
/// off the accept/control reactor thread, while a single `poll`-based reaper
/// holds `portcullisd` `ExecInstance` supervision sockets open for each live
/// worker so concurrency slots track actual worker lifetimes.
pub struct LaunchPool {
    queue: Arc<(Mutex<VecDeque<LaunchJob>>, Condvar)>,
    counters: Arc<Mutex<SessionCounters>>,
    stop: Arc<AtomicBool>,
}

impl LaunchPool {
    pub fn start(
        portcullis_sock: PathBuf,
        cache_root: PathBuf,
        db_root: PathBuf,
        gpu_mgr: Arc<GpuManager>,
        attestation: Arc<AttestationKey>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let queue = Arc::new((
            Mutex::new(VecDeque::<LaunchJob>::with_capacity(MAX_LAUNCH_QUEUE)),
            Condvar::new(),
        ));
        let counters = Arc::new(Mutex::new(SessionCounters::default()));
        let live_workers: Arc<Mutex<Vec<LiveWorker>>> = Arc::new(Mutex::new(Vec::new()));

        // Single poll-based reaper for all live `ExecInstance` supervision sockets.
        {
            let lw = Arc::clone(&live_workers);
            let c = Arc::clone(&counters);
            let s = Arc::clone(&stop);
            let _ = std::thread::Builder::new()
                .name("gpu-worker-reaper".into())
                .spawn(move || worker_reaper_loop(lw, c, s));
        }

        for idx in 0..MAX_LAUNCH_THREADS {
            let q = Arc::clone(&queue);
            let c = Arc::clone(&counters);
            let lw = Arc::clone(&live_workers);
            let sock = portcullis_sock.clone();
            let root = cache_root.clone();
            let db = db_root.clone();
            let g = Arc::clone(&gpu_mgr);
            let a = Arc::clone(&attestation);
            let s = Arc::clone(&stop);
            let _ = std::thread::Builder::new()
                .name(format!("gpu-launch-{idx}"))
                .spawn(move || loop {
                    let job = {
                        let (lock, cv) = &*q;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.is_empty() && !s.load(Ordering::Acquire) {
                            let (g2, _) = cv
                                .wait_timeout(guard, Duration::from_millis(250))
                                .unwrap_or_else(|e| e.into_inner());
                            guard = g2;
                        }
                        if s.load(Ordering::Acquire) && guard.is_empty() {
                            return;
                        }
                        guard.pop_front()
                    };
                    if let Some(job) = job {
                        handle_launch_job(job, &sock, &root, &db, &g, &a, &c, &lw, &s);
                    }
                });
        }

        Self {
            queue,
            counters,
            stop,
        }
    }

    /// Enqueue a door connection non-blockingly. Returns `Err(WouldBlock)` when
    /// all `MAX_LAUNCH_QUEUE` (32) slots are full so the reactor never stalls.
    pub fn try_enqueue(&self, job: LaunchJob) -> io::Result<()> {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_LAUNCH_QUEUE {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "launch worker pool saturated (32 queued)",
            ));
        }
        guard.push_back(job);
        cv.notify_one();
        Ok(())
    }

    pub fn active_executors(&self) -> u32 {
        let guard = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        guard.global_executors as u32
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        self.queue.1.notify_all();
    }
}

fn worker_reaper_loop(
    live_workers: Arc<Mutex<Vec<LiveWorker>>>,
    counters: Arc<Mutex<SessionCounters>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let mut pfds: Vec<libc::pollfd> = {
            let guard = live_workers.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|w| libc::pollfd {
                    fd: w.sock.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect()
        };
        if pfds.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        // SAFETY: `pfds` is a valid contiguous buffer of `pollfd` descriptors
        // borrowed for this call; fds are only removed by this thread.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 250) };
        if rc <= 0 {
            continue;
        }
        let mut exited_fds: Vec<RawFd> = Vec::new();
        for p in &pfds {
            if (p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                exited_fds.push(p.fd);
            }
        }
        if exited_fds.is_empty() {
            continue;
        }
        let mut finished: Vec<LiveWorker> = Vec::new();
        {
            let mut guard = live_workers.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < guard.len() {
                if exited_fds.contains(&guard[i].sock.as_raw_fd()) {
                    finished.push(guard.swap_remove(i));
                } else {
                    i += 1;
                }
            }
        }
        for mut w in finished {
            let _ = w.sock.set_read_timeout(Some(Duration::from_millis(200)));
            match read_response(&mut w.sock) {
                Ok(Response::LaunchExit { code }) => {
                    info!("gpu-brokerd: worker {} exited ({code:?})", w.label);
                }
                Ok(Response::LaunchFailed { stage, message }) => {
                    warn!("gpu-brokerd: worker {} failed: {stage}: {message}", w.label);
                }
                Ok(other) => {
                    warn!("gpu-brokerd: worker {} unexpected exit reply: {other:?}", w.label);
                }
                Err(e) => {
                    info!("gpu-brokerd: worker {} supervision closed: {e}", w.label);
                }
            }
            match w.kind {
                SlotKind::Compile => release_compile_slot(&counters, w.owner_uid),
                SlotKind::Executor => release_executor_slot(&counters, w.owner_uid),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_launch_job(
    job: LaunchJob,
    portcullis_sock: &Path,
    cache_root: &Path,
    db_root: &Path,
    gpu_mgr: &GpuManager,
    attestation: &AttestationKey,
    counters: &Mutex<SessionCounters>,
    live_workers: &Mutex<Vec<LiveWorker>>,
    stop: &AtomicBool,
) {
    // Verify peer credentials match the door's authoritative uid; refuse uid 0.
    let Ok((peer_uid, _peer_gid)) = peer_eid(&job.stream) else {
        warn!("gpu-brokerd: door peer cred lookup failed; dropping");
        return;
    };
    if peer_uid == 0 || peer_uid != job.door.uid {
        warn!(
            "gpu-brokerd: door uid mismatch (peer={peer_uid}, door={}); dropping",
            job.door.uid
        );
        return;
    }

    let proto = match peek_client_protocol(&job.stream, PROTOCOL_PEEK_TIMEOUT, Some(stop)) {
        Ok(p) => p,
        Err(e) => {
            warn!("gpu-brokerd: protocol peek failed on {}: {e}", job.door.jail_name);
            return;
        }
    };

    match proto {
        ClientProtocol::ShaderCompile => {
            // Bounded shader compile concurrency (spec §6.1, §7).
            {
                let mut c = counters.lock().unwrap_or_else(|e| e.into_inner());
                let max_global = if job.focus_active && !job.focus_u0 {
                    MAX_BG_COMPILES_FOCUS
                } else {
                    MAX_GLOBAL_COMPILES
                };
                let uid_cnt = c.per_uid_compiles.get(&job.door.owner_uid).copied().unwrap_or(0);
                if c.global_compiles >= max_global || uid_cnt >= MAX_PER_UID_COMPILES {
                    warn!("gpu-brokerd: shader-compile concurrency cap hit for uid {}", job.door.owner_uid);
                    return;
                }
                c.global_compiles += 1;
                *c.per_uid_compiles.entry(job.door.owner_uid).or_insert(0) += 1;
            }
            let key_fd = match attestation.dup_for_worker() {
                Ok(fd) => fd,
                Err(e) => {
                    warn!("gpu-brokerd: attestation memfd dup failed: {e}");
                    release_compile_slot(counters, job.door.owner_uid);
                    return;
                }
            };
            // Shader compiler gets stdin=client, stdout=client, stderr=2, fd3=sealed_hmac_memfd
            // (ZERO GPU device fd, ZERO shader cache directory).
            let fds: [RawFd; 4] = [
                job.stream.as_raw_fd(),
                job.stream.as_raw_fd(),
                2,
                key_fd.as_raw_fd(),
            ];
            match exec_worker_jail(portcullis_sock, WORKER_APP_SHADER_COMPILE, &fds) {
                Ok((sock, label)) => {
                    let mut guard = live_workers.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(LiveWorker {
                        sock,
                        kind: SlotKind::Compile,
                        owner_uid: job.door.owner_uid,
                        label,
                    });
                }
                Err(e) => {
                    warn!("gpu-brokerd: ExecInstance({WORKER_APP_SHADER_COMPILE}) failed: {e}");
                    release_compile_slot(counters, job.door.owner_uid);
                }
            }
        }
        ClientProtocol::Native | ClientProtocol::Aqueduct => {
            {
                let mut c = counters.lock().unwrap_or_else(|e| e.into_inner());
                let uid_cnt = c.per_uid_executors.get(&job.door.owner_uid).copied().unwrap_or(0);
                if c.global_executors >= MAX_GLOBAL_EXECUTORS || uid_cnt >= MAX_PER_UID_EXECUTORS {
                    warn!("gpu-brokerd: executor concurrency cap hit for uid {}", job.door.owner_uid);
                    return;
                }
                c.global_executors += 1;
                *c.per_uid_executors.entry(job.door.owner_uid).or_insert(0) += 1;
            }

            let chosen = gpu_mgr.choose_for_app(job.door.gpu_preference, false, job.thermal);
            let res = match (proto, chosen) {
                (ClientProtocol::Native, Some(gpu_idx)) => {
                    let target = gpu_mgr.isa_name(gpu_idx).unwrap_or("gfx1036");
                    let snapshot = AuthoritySnapshot::fetch(portcullis_sock).ok();
                    let fallback_user = if snapshot
                        .as_ref()
                        .and_then(|s| s.resolve_owner_and_app_for_door(&job.door))
                        .is_some()
                    {
                        None
                    } else {
                        username_for_uid(job.door.owner_uid)
                    };
                    let budget = resolve_budget_for_door(
                        db_root,
                        snapshot.as_ref(),
                        fallback_user.as_deref(),
                        &job.door,
                        job.thermal,
                    );
                    match (
                        gpu_mgr.mint_app_client(gpu_idx, job.door.jid, job.door.owner_uid, true),
                        attestation.dup_for_native_worker(budget),
                        open_persona_cache_dir(cache_root, job.door.owner_uid, &job.door.jail_name, target),
                    ) {
                        (Ok(dev_fd), Ok(key_fd), Ok(cache_fd)) => {
                            // Native executor fd layout: 0=client, 1=stderr, 2=stderr,
                            // 3=device_fd, 4=cache_dir_fd, 5=sealed_hmac_budget_memfd (48 B).
                            // Broker's copy of `dev_fd` drops immediately when scope exits!
                            let fds: [RawFd; 6] = [
                                job.stream.as_raw_fd(),
                                2,
                                2,
                                dev_fd.as_raw_fd(),
                                cache_fd.as_raw_fd(),
                                key_fd.as_raw_fd(),
                            ];
                            exec_worker_jail(portcullis_sock, WORKER_APP_NATIVE, &fds)
                        }
                        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Err(e),
                    }
                }
                (ClientProtocol::Aqueduct, Some(gpu_idx)) => {
                    let target = gpu_mgr.isa_name(gpu_idx).unwrap_or("gfx1036");
                    match (
                        gpu_mgr.mint_app_client(gpu_idx, job.door.jid, job.door.owner_uid, false),
                        open_persona_cache_dir(cache_root, job.door.owner_uid, &job.door.jail_name, target),
                    ) {
                        (Ok(dev_fd), Ok(cache_fd)) => {
                            // Direct Vulkan executor fd layout: 0=client, 1=stderr, 2=stderr,
                            // 3=device_fd, 4=cache_dir_fd (descriptors = 2).
                            let fds: [RawFd; 5] = [
                                job.stream.as_raw_fd(),
                                2,
                                2,
                                dev_fd.as_raw_fd(),
                                cache_fd.as_raw_fd(),
                            ];
                            exec_worker_jail(portcullis_sock, WORKER_APP_DIRECT, &fds)
                        }
                        (Err(e), _) | (_, Err(e)) => Err(e),
                    }
                }
                (ClientProtocol::Aqueduct, None) => {
                    // Unattested GPU or no GPU -> Road 2 Aqueduct CPU fallback executor (no device fd).
                    let fds: [RawFd; 3] = [job.stream.as_raw_fd(), 2, 2];
                    exec_worker_jail(portcullis_sock, WORKER_APP_CPU, &fds)
                }
                (ClientProtocol::Native, None) => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no isolation-proven GPU available for AGNP native executor",
                )),
                (ClientProtocol::ShaderCompile, Some(_)) | (ClientProtocol::ShaderCompile, None) => {
                    unreachable!("ShaderCompile handled above")
                }
            };
            match res {
                Ok((sock, label)) => {
                    let mut guard = live_workers.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(LiveWorker {
                        sock,
                        kind: SlotKind::Executor,
                        owner_uid: job.door.owner_uid,
                        label,
                    });
                }
                Err(e) => {
                    warn!("gpu-brokerd: worker launch failed for {}: {e}", job.door.jail_name);
                    release_executor_slot(counters, job.door.owner_uid);
                }
            }
        }
    }
}

fn release_compile_slot(counters: &Mutex<SessionCounters>, owner_uid: u32) {
    let mut c = counters.lock().unwrap_or_else(|e| e.into_inner());
    c.global_compiles = c.global_compiles.saturating_sub(1);
    if let Some(n) = c.per_uid_compiles.get_mut(&owner_uid) {
        *n = n.saturating_sub(1);
    }
}

fn release_executor_slot(counters: &Mutex<SessionCounters>, owner_uid: u32) {
    let mut c = counters.lock().unwrap_or_else(|e| e.into_inner());
    c.global_executors = c.global_executors.saturating_sub(1);
    if let Some(n) = c.per_uid_executors.get_mut(&owner_uid) {
        *n = n.saturating_sub(1);
    }
}

fn exec_worker_jail(
    portcullis_sock: &Path,
    app_id: &str,
    fds: &[RawFd],
) -> io::Result<(UnixStream, String)> {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let instance = format!("gpu-w-{seq}");
    let mut s = UnixStream::connect(portcullis_sock)?;
    let timeout = Some(Duration::from_secs(10));
    s.set_read_timeout(timeout)?;
    s.set_write_timeout(timeout)?;
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION })? {
        Response::Hello { .. } => {}
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("portcullisd hello unexpected: {other:?}"),
            ));
        }
    }
    write_request(
        &mut s,
        &Request::ExecInstance {
            app_id: app_id.to_string(),
            instance: Some(instance.clone()),
            tmpfs_mb: 64,
            memory_mb: None,
            cpu_pct: None,
            require_memory_limit: true,
            serves: None,
            persona: None,
            workspace: None,
        },
    )?;
    match read_response(&mut s)? {
        Response::ReadyForFds => {}
        Response::LaunchFailed { stage, message } => {
            return Err(io::Error::other(format!("{stage}: {message}")));
        }
        Response::Error { message } => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected ReadyForFds, got {other:?}"),
            ));
        }
    }
    send_fds(&s, fds)?;
    // Keep the supervision stream open without read timeout; `portcullisd`
    // sends `Response::LaunchExit` when the worker terminates, and dropping
    // the stream early would terminate the worker jail.
    s.set_read_timeout(None)?;
    Ok((s, format!("{app_id}/{instance}")))
}

/// Subscribe to `portcullis-doors` (`Request::Doors { service: "aqueduct-gpu" }`)
/// in a dedicated reconnect thread, pushing new door listeners into `doors_out`.
pub fn spawn_door_subscriber(
    portcullis_sock: PathBuf,
    doors_out: Arc<Mutex<Vec<(UnixListener, DoorInfo)>>>,
    stop: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("gpu-doors-sub".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match subscribe_doors_once(&portcullis_sock, &doors_out, &stop) {
                    Ok(()) => {}
                    Err(e) => warn!("gpu-brokerd: portcullis-doors stream ended: {e}"),
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
}

fn subscribe_doors_once(
    portcullis_sock: &Path,
    doors_out: &Mutex<Vec<(UnixListener, DoorInfo)>>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut s = UnixStream::connect(portcullis_sock)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION })? {
        Response::Hello { .. } => {}
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("doors hello unexpected: {other:?}"),
            ));
        }
    }
    write_request(
        &mut s,
        &Request::Doors {
            service: DOOR_SERVICE.to_string(),
        },
    )?;
    let count = match read_response_bounded(&mut s, MAX_DOOR_FRAME)? {
        Response::Doors { count } => usize::try_from(count).map_err(io::Error::other)?,
        Response::Error { message } => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected Doors reply: {other:?}"),
            ));
        }
    };
    if count > GPU_MAX_DOORS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{count} doors announced; hard bound is {GPU_MAX_DOORS}"),
        ));
    }
    info!("gpu-brokerd: subscribed to portcullis-doors ({DOOR_SERVICE}, {count} replay doors)");
    {
        let mut guard = doors_out.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
    let mut left = count;

    while !stop.load(Ordering::Acquire) {
        if left == 0 && s.read_timeout()?.is_some() {
            s.set_read_timeout(None)?;
        }
        match read_response_bounded(&mut s, MAX_DOOR_FRAME)? {
            Response::Door {
                jid,
                jail_gen,
                uid,
                owner_uid,
                jail,
                gpu_preference,
            } => {
                let Some(owned_fd) = recv_fds(&s, 1)?.pop() else {
                    warn!("gpu-brokerd: Response::Door missing listener fd for {jail}");
                    continue;
                };
                let listener = UnixListener::from(owned_fd);
                let _ = listener.set_nonblocking(true);
                let info = DoorInfo {
                    jid,
                    jail_gen,
                    uid,
                    owner_uid: if owner_uid != 0 { owner_uid } else { uid },
                    jail_name: jail,
                    gpu_preference: GpuPreference::parse(gpu_preference.as_deref()),
                };
                let mut guard = doors_out.lock().unwrap_or_else(|e| e.into_inner());
                if guard.len() >= GPU_MAX_DOORS {
                    warn!(
                        "gpu-brokerd: GPU_MAX_DOORS ({GPU_MAX_DOORS}) reached; rejecting door {}",
                        info.jail_name
                    );
                } else {
                    guard.push((listener, info));
                }
                left = left.saturating_sub(1);
            }
            Response::DoorRevoked { jid } if left == 0 => {
                let mut guard = doors_out.lock().unwrap_or_else(|e| e.into_inner());
                guard.retain(|(_, d)| d.jid != jid);
            }
            Response::Error { message } => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected door frame: {other:?}"),
                ));
            }
        }
    }
    Ok(())
}

/// Read peer effective `(uid, gid)` via `LOCAL_PEERCRED` (FreeBSD) or `SO_PEERCRED` (Linux).
pub fn peer_eid(stream: &UnixStream) -> io::Result<(u32, u32)> {
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "freebsd")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: valid pointers for `getpeereid(3)` on open Unix socket `fd`.
        if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((uid, gid))
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: valid `ucred` buffer and length for `SO_PEERCRED`.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((cred.uid, cred.gid))
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    {
        let _ = fd;
        Err(io::Error::new(io::ErrorKind::Unsupported, "peer_eid unsupported"))
    }
}

/// Resolve a non-root numeric uid to a validated Atrium username via bounded
/// `getpwuid_r(3)`. Returns `None` for uid 0, unknown uids, or invalid usernames.
pub fn username_for_uid(uid: u32) -> Option<String> {
    if uid == 0 {
        return None;
    }
    const MAX_PW_BUF: usize = 16 * 1024;
    const MAX_EINTR_RETRIES: usize = 8;
    let mut cap = 4096usize;
    let mut eintr_retries = 0usize;
    loop {
        let mut buf = vec![0u8; cap];
        let mut pwd: libc::passwd = {
            // SAFETY: `libc::passwd` is POD and populated by `getpwuid_r`.
            unsafe { std::mem::zeroed() }
        };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd`, `buf`, and `result` are valid writable buffers for `getpwuid_r`.
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::EINTR && eintr_retries < MAX_EINTR_RETRIES {
            eintr_retries += 1;
            continue;
        }
        if rc == libc::ERANGE && cap < MAX_PW_BUF {
            cap = (cap * 2).min(MAX_PW_BUF);
            continue;
        }
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        // SAFETY: `getpwuid_r` succeeded with non-null `result` and NUL-terminated `pw_name` inside `buf`.
        let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_str().ok()?;
        return is_valid_username(name).then(|| name.to_string());
    }
}

/// Resolve the initial §5 `TargetBudget` for a native executor door connection
/// from `<db_root>/<owner>/gpu-policy.toml` (global + per-app override).
///
/// Prefers the authoritative `(owner, app_id)` from `portcullisd`'s
/// [`AuthoritySnapshot`] (which works inside `gpu-brokerd`'s `/etc/pwd.db`-free
/// jail for synthetic per-app UIDs and helper `worker_jails`). Falls back to
/// `fallback_username` + `app_id_from_jail_name` for standalone dev/test runs,
/// and safely defaults to `(Match Display / VRR = 0 us, Balanced = 1, thermal)`.
pub fn resolve_budget_for_door(
    db_root: &Path,
    snapshot: Option<&AuthoritySnapshot>,
    fallback_username: Option<&str>,
    door: &DoorInfo,
    thermal: ThermalTier,
) -> TargetBudget {
    if let Some((owner, app_id)) = snapshot.and_then(|s| s.resolve_owner_and_app_for_door(door)) {
        return load_user_target_budget_for_app(db_root, owner, Some(app_id), thermal);
    }
    let Some(user) = fallback_username else {
        return TargetBudget {
            target_frame_us: 0,
            quality_bias: 1,
            thermal_headroom_tier: thermal as u8,
        };
    };
    let app_id = app_id_from_jail_name(&door.jail_name);
    load_user_target_budget_for_app(db_root, user, app_id, thermal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use portcullis_ipc::WorkerJailRef;
    use std::io::Write;

    fn mk_door(jid: i32, jail_gen: u64, uid: u32, jail_name: &str) -> DoorInfo {
        DoorInfo {
            jid,
            jail_gen,
            uid,
            owner_uid: uid,
            jail_name: jail_name.to_string(),
            gpu_preference: GpuPreference::Auto,
        }
    }

    #[test]
    fn resolve_budget_for_door_uses_authority_snapshot_for_synthetic_uid_and_worker_jails() {
        assert_eq!(username_for_uid(0), None, "uid 0 must never resolve to a user policy");

        let base =
            std::env::temp_dir().join(format!("gpu-brokerd-doors-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let user_dir = base.join("alice");
        std::fs::create_dir_all(&user_dir).expect("mkdir");
        std::fs::write(
            user_dir.join("gpu-policy.toml"),
            r#"target_smoothness = "60"
quality_bias = "balanced"

[apps."org.atrium.ludus"]
target_smoothness = "120"
quality_bias = "responsive"

[apps."org.atrium.cad"]
quality_bias = "fixed"
"#,
        )
        .expect("write gpu-policy.toml");

        let snapshot = AuthoritySnapshot {
            instances: vec![
                InstanceSnapshotEntry {
                    uid: 50010,
                    owner: "alice".to_string(),
                    app_id: "org.atrium.ludus".to_string(),
                    persona: Some("work".to_string()),
                    jail_name: "app-org-atrium-ludus__p-work--run4".to_string(),
                    jid: 17,
                    jail_gen: 101,
                    worker_jails: vec![WorkerJailRef {
                        jail_name: "app-org-atrium-ludus-worker--w1".to_string(),
                        jail_gen: 102,
                    }],
                    interactive_realtime: true,
                },
                InstanceSnapshotEntry {
                    uid: 50020,
                    owner: "alice".to_string(),
                    app_id: "org.atrium.cad".to_string(),
                    persona: None,
                    jail_name: "app-org-atrium-cad--0".to_string(),
                    jid: 18,
                    jail_gen: 103,
                    worker_jails: vec![],
                    interactive_realtime: false,
                },
            ],
            services: vec![],
        };

        // 1. Primary app jail with synthetic per-app UID (50010) and NO getpwuid_r fallback:
        //    AuthoritySnapshot resolves ("alice", "org.atrium.ludus") -> 120 FPS + Responsive!
        let ludus_door = mk_door(17, 101, 50010, "app-org-atrium-ludus__p-work--run4");
        assert_eq!(
            resolve_budget_for_door(&base, Some(&snapshot), None, &ludus_door, ThermalTier::Nominal),
            TargetBudget {
                target_frame_us: 8_333,
                quality_bias: 2,
                thermal_headroom_tier: ThermalTier::Nominal as u8,
            }
        );

        // 2. Helper worker jail (`ludus-worker`, own synthetic UID 50011) matched via `worker_jails`:
        //    resolves parent app's ("alice", "org.atrium.ludus") override without /etc/pwd.db!
        let worker_door = mk_door(19, 102, 50011, "app-org-atrium-ludus-worker--w1");
        assert_eq!(
            resolve_budget_for_door(&base, Some(&snapshot), None, &worker_door, ThermalTier::Warm),
            TargetBudget {
                target_frame_us: 8_333,
                quality_bias: 2,
                thermal_headroom_tier: ThermalTier::Warm as u8,
            }
        );

        // 3. Partial override on CAD app inherits global 60 FPS and locks Fixed.
        let cad_door = mk_door(18, 103, 50020, "app-org-atrium-cad--0");
        assert_eq!(
            resolve_budget_for_door(
                &base,
                Some(&snapshot),
                None,
                &cad_door,
                ThermalTier::Throttling
            ),
            TargetBudget {
                target_frame_us: 16_667,
                quality_bias: 3,
                thermal_headroom_tier: ThermalTier::Throttling as u8,
            }
        );

        // 4. Mismatched generation in snapshot fails closed (does not borrow another instance's policy).
        let stale_door = mk_door(17, 999, 50010, "app-org-atrium-ludus__p-work--run4");
        assert_eq!(
            resolve_budget_for_door(&base, Some(&snapshot), None, &stale_door, ThermalTier::Warm),
            TargetBudget {
                target_frame_us: 0,
                quality_bias: 1,
                thermal_headroom_tier: ThermalTier::Warm as u8,
            }
        );

        // 5. Standalone fallback when snapshot is unavailable still resolves via fallback_username.
        let notes_door = mk_door(0, 0, 1001, "app-org-atrium-notes--0");
        assert_eq!(
            resolve_budget_for_door(
                &base,
                None,
                Some("alice"),
                &notes_door,
                ThermalTier::Nominal
            ),
            TargetBudget {
                target_frame_us: 16_667,
                quality_bias: 1,
                thermal_headroom_tier: ThermalTier::Nominal as u8,
            }
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn peek_identifies_agnp_ascc_aqueduct_and_fails_closed_on_stalled_partial() {
        // 1. AGNP -> Native without consuming bytes.
        let (mut tx, rx) = UnixStream::pair().expect("pair");
        tx.write_all(b"AGNPrest").expect("write");
        assert_eq!(
            peek_client_protocol(&rx, Duration::from_millis(50), None).expect("peek AGNP"),
            ClientProtocol::Native
        );

        // 2. ASCC -> ShaderCompile (even after shutdown(SHUT_WR)).
        let (mut tx, rx) = UnixStream::pair().expect("pair");
        tx.write_all(b"ASCC").expect("write");
        let _ = tx.shutdown(std::net::Shutdown::Write);
        assert_eq!(
            peek_client_protocol(&rx, Duration::from_millis(50), None).expect("peek ASCC"),
            ClientProtocol::ShaderCompile
        );

        // 3. Aqueduct envelope (byte 0 = 0x01) -> immediate Aqueduct.
        let (mut tx, rx) = UnixStream::pair().expect("pair");
        tx.write_all(&[0x01]).expect("write");
        assert_eq!(
            peek_client_protocol(&rx, Duration::from_millis(50), None).expect("peek AQ"),
            ClientProtocol::Aqueduct
        );

        // 4. Lazy client (0 bytes within timeout) -> Aqueduct compat.
        let (_tx, rx) = UnixStream::pair().expect("pair");
        assert_eq!(
            peek_client_protocol(&rx, Duration::from_millis(20), None).expect("peek lazy"),
            ClientProtocol::Aqueduct
        );

        // 5. Hostile stalled 2-byte partial prefix "AG" -> FAIL CLOSED (TimedOut).
        let (_tx, rx) = UnixStream::pair().expect("pair");
        let mut tx = _tx;
        tx.write_all(b"AG").expect("write partial");
        let err = peek_client_protocol(&rx, Duration::from_millis(25), None)
            .expect_err("stalled partial AGNP must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // 6. Peer hangup after 1-byte partial "A" -> FAIL CLOSED (UnexpectedEof).
        let (mut tx, rx) = UnixStream::pair().expect("pair");
        tx.write_all(b"A").expect("write partial");
        drop(tx);
        let err = peek_client_protocol(&rx, Duration::from_millis(50), None)
            .expect_err("EOF after partial prefix must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
