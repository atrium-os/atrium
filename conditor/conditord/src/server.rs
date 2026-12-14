//! Privileged `conditord` Unix-socket Aqueduct server (`CLASS_INSTALLER = 22`).
//!
//! Enforces:
//! - Live-media-only guard (`--dry-run` may override for host/CI tests).
//! - Socket permissions `0660` (and `root:_installer` ownership when running as root).
//! - Peer UID authentication via `getpeereid(3)` (`portcullis_peer::uid_gid`),
//!   accepting only `root` (`0`), `_installer`, or explicitly configured test UIDs.
//! - Two-phase destructive arming with 60-second single-use cryptographic `arm_token`
//!   and GEOM `DiskIdentity` re-verification.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aqueduct::Connection;
use conditor_proto::{
    recv_request, send_event, send_response, validate_plan_invariants, ArmGrant, CancelResult,
    DaemonStatus, ErrorCode, Event, HardwareReport, InstallPlan, InstallProgress, InstallStage,
    InstallState, PlanValidation, ProtoError, Request, Response, ARM_TTL_SECS,
};

use crate::disks::DiskProbe;
use crate::install::{execute_install_pipeline, fill_random_bytes, same_physical_disk, SystemOps};
use crate::probe::HardwareProbe;

const MAX_RECENT_LOGS: usize = 200;

/// Configuration for running `conditord`.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub socket_path: PathBuf,
    pub live_marker_path: PathBuf,
    pub dry_run: bool,
    pub allowed_uids: Vec<u32>,
    pub arm_ttl: Duration,
}

impl ServerConfig {
    pub fn default_production() -> Self {
        let mut allowed_uids = vec![0];
        if let Ok(Some(uid)) = portcullis_peer::account_uid("_installer") {
            allowed_uids.push(uid);
        }
        Self {
            socket_path: PathBuf::from(conditor_proto::DEFAULT_SOCKET_PATH),
            live_marker_path: PathBuf::from(conditor_proto::DEFAULT_LIVE_MARKER),
            dry_run: false,
            allowed_uids,
            arm_ttl: Duration::from_secs(ARM_TTL_SECS),
        }
    }
}

struct ArmedState {
    plan: InstallPlan,
    validation: PlanValidation,
    hw: HardwareReport,
    token: [u8; 32],
    expires_at: Instant,
}

struct DaemonInner {
    validated: Option<(InstallPlan, PlanValidation, HardwareReport)>,
    armed: Option<ArmedState>,
    state: InstallState,
    percent: u8,
    recent_logs: VecDeque<String>,
}

/// Shared daemon state across client connections.
pub struct DaemonContext {
    pub config: ServerConfig,
    pub hw_probe: Arc<dyn HardwareProbe>,
    pub disk_probe: Arc<dyn DiskProbe>,
    pub ops: Arc<dyn SystemOps>,
    generation: AtomicU64,
    cancel_flag: Arc<AtomicBool>,
    stage_tracker: Arc<Mutex<Option<InstallStage>>>,
    inner: Mutex<DaemonInner>,
}

fn lock_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl DaemonContext {
    pub fn new(
        config: ServerConfig,
        hw_probe: Arc<dyn HardwareProbe>,
        disk_probe: Arc<dyn DiskProbe>,
        ops: Arc<dyn SystemOps>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            hw_probe,
            disk_probe,
            ops,
            generation: AtomicU64::new(1),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            stage_tracker: Arc::new(Mutex::new(None)),
            inner: Mutex::new(DaemonInner {
                validated: None,
                armed: None,
                state: InstallState::Idle,
                percent: 0,
                recent_logs: VecDeque::new(),
            }),
        })
    }

    pub fn is_peer_allowed(&self, uid: u32) -> bool {
        self.config.allowed_uids.contains(&uid)
    }

    fn push_logs(&self, lines: &[String]) {
        let mut inner = lock_recover(&self.inner);
        for l in lines {
            if inner.recent_logs.len() >= MAX_RECENT_LOGS {
                inner.recent_logs.pop_front();
            }
            inner.recent_logs.push_back(l.clone());
        }
    }

    /// Dispatch a single request on an authenticated peer connection.
    pub fn handle_connection(&self, stream: UnixStream) -> io::Result<()> {
        let (peer_uid, _peer_gid) = portcullis_peer::uid_gid(stream.as_raw_fd())?;
        if !self.is_peer_allowed(peer_uid) {
            // Drop unauthorized peer cleanly without trusting any bytes from it.
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("peer uid {peer_uid} not authorized for conditord"),
            ));
        }

        let mut conn = Connection::wrap(stream)?;
        conn.set_cache_cap(0);

        loop {
            let req = match recv_request(&mut conn) {
                Ok(r) => r,
                Err(err) => {
                    if err.code == ErrorCode::IoError {
                        return Ok(());
                    }
                    let _ = send_response(&mut conn, 0, &Response::Error(err));
                    return Ok(());
                }
            };
            let req_op = req.opcode();

            match req {
                Request::ProbeHardware => {
                    let hw = self.hw_probe.probe();
                    send_response(&mut conn, req_op, &Response::Hardware(hw))?;
                }
                Request::ListDisks => {
                    let gen = self.generation.fetch_add(1, Ordering::SeqCst);
                    match self.disk_probe.list_disks(gen) {
                        Ok(list) => send_response(&mut conn, req_op, &Response::Disks(list))?,
                        Err(e) => send_response(
                            &mut conn,
                            req_op,
                            &Response::Error(ProtoError::new(ErrorCode::IoError, e)),
                        )?,
                    }
                }
                Request::ValidatePlan(plan) => {
                    let resp = self.handle_validate_plan(plan);
                    send_response(&mut conn, req_op, &resp)?;
                }
                Request::ArmInstall {
                    plan_hash,
                    confirmation_phrase,
                } => {
                    let resp = self.handle_arm_install(plan_hash, &confirmation_phrase);
                    send_response(&mut conn, req_op, &resp)?;
                }
                Request::ExecuteInstall { arm_token } => {
                    self.handle_execute_install(&mut conn, req_op, arm_token)?;
                }
                Request::CancelInstall => {
                    let res = self.handle_cancel();
                    send_response(&mut conn, req_op, &Response::Cancel(res))?;
                }
                Request::GetStatus => {
                    let st = self.handle_get_status();
                    send_response(&mut conn, req_op, &Response::Status(st))?;
                }
                Request::Reboot { eject_hint } => {
                    let resp = self.handle_reboot(eject_hint);
                    send_response(&mut conn, req_op, &resp)?;
                }
            }
        }
    }

    fn handle_validate_plan(&self, plan: InstallPlan) -> Response {
        let hw = self.hw_probe.probe();
        let gen = self.generation.load(Ordering::SeqCst);
        let disks = match self.disk_probe.list_disks(gen) {
            Ok(d) => d,
            Err(e) => return Response::Error(ProtoError::new(ErrorCode::IoError, e)),
        };
        let Some(disk) = disks
            .disks
            .iter()
            .find(|d| d.identity.dev_node == plan.target_disk.dev_node)
        else {
            return Response::Error(ProtoError::new(
                ErrorCode::InvalidPlan,
                format!("target disk '{}' not found", plan.target_disk.dev_node),
            ));
        };

        let mut plan_with_gen = plan.clone();
        // Keep caller's exact target_disk for identity comparison; validate_plan_invariants
        // checks exact equality including generation!
        let mut disk_for_check = disk.clone();
        if same_physical_disk(&plan.target_disk, &disk.identity) {
            // Preserve the caller's observed generation if physical identity is identical.
            disk_for_check.identity.generation = plan.target_disk.generation;
        }
        let validation = validate_plan_invariants(&plan_with_gen, &disk_for_check, &hw.firmware);
        plan_with_gen.target_disk = disk_for_check.identity;

        let mut inner = lock_recover(&self.inner);
        // Any ValidatePlan invalidates prior armed tokens per spec §3.2.
        inner.armed = None;
        if validation.valid {
            inner.validated = Some((plan_with_gen, validation.clone(), hw));
        } else {
            inner.validated = None;
        }
        Response::Plan(validation)
    }

    fn handle_arm_install(&self, plan_hash: [u8; 32], confirmation_phrase: &str) -> Response {
        let (plan, validation, hw) = {
            let mut inner = lock_recover(&self.inner);
            if matches!(inner.state, InstallState::Running) {
                return Response::Error(ProtoError::new(
                    ErrorCode::InstallInProgress,
                    "cannot arm while an installation is running",
                ));
            }
            // Any new ArmInstall invalidates prior tokens.
            inner.armed = None;
            match &inner.validated {
                Some((p, v, h)) if v.valid && v.plan_hash == plan_hash => {
                    (p.clone(), v.clone(), h.clone())
                }
                _ => {
                    return Response::Error(ProtoError::new(
                        ErrorCode::InvalidPlan,
                        "plan_hash does not match the last validated plan",
                    ));
                }
            }
        };

        if confirmation_phrase != validation.required_confirmation {
            return Response::Error(ProtoError::new(
                ErrorCode::ConfirmationMismatch,
                format!(
                    "confirmation phrase mismatch (expected '{}')",
                    validation.required_confirmation
                ),
            ));
        }

        // Re-read live GEOM disk topology to prove DiskIdentity has not changed.
        let gen = self.generation.fetch_add(1, Ordering::SeqCst);
        let disks = match self.disk_probe.list_disks(gen) {
            Ok(d) => d,
            Err(e) => return Response::Error(ProtoError::new(ErrorCode::IoError, e)),
        };
        let Some(live_disk) = disks
            .disks
            .iter()
            .find(|d| d.identity.dev_node == plan.target_disk.dev_node)
        else {
            return Response::Error(ProtoError::new(
                ErrorCode::DiskTopologyChanged,
                format!("target disk '{}' disappeared", plan.target_disk.dev_node),
            ));
        };
        if !same_physical_disk(&plan.target_disk, &live_disk.identity) {
            return Response::Error(ProtoError::new(
                ErrorCode::DiskTopologyChanged,
                "target disk identity changed before arming",
            ));
        }
        if let Some(reason) = &live_disk.blocked_reason {
            return Response::Error(ProtoError::new(
                ErrorCode::DiskBlocked,
                format!("target disk is blocked: {reason:?}"),
            ));
        }

        let mut token = [0u8; 32];
        if let Err(e) = fill_random_bytes(&mut token) {
            return Response::Error(ProtoError::new(ErrorCode::IoError, e));
        }

        let ttl = self.config.arm_ttl;
        let mut inner = lock_recover(&self.inner);
        inner.armed = Some(ArmedState {
            plan,
            validation,
            hw,
            token,
            expires_at: Instant::now() + ttl,
        });

        Response::Armed(ArmGrant {
            arm_token: token,
            expires_in_secs: ttl.as_secs(),
        })
    }

    fn handle_execute_install(
        &self,
        conn: &mut Connection,
        req_op: u16,
        arm_token: [u8; 32],
    ) -> io::Result<()> {
        let armed = {
            let mut inner = lock_recover(&self.inner);
            if matches!(inner.state, InstallState::Running) {
                return send_response(
                    conn,
                    req_op,
                    &Response::Error(ProtoError::new(
                        ErrorCode::InstallInProgress,
                        "installation already running",
                    )),
                );
            }
            let Some(a) = inner.armed.take() else {
                return send_response(
                    conn,
                    req_op,
                    &Response::Error(ProtoError::new(
                        ErrorCode::InvalidArmToken,
                        "no armed installation plan",
                    )),
                );
            };
            if Instant::now() > a.expires_at {
                return send_response(
                    conn,
                    req_op,
                    &Response::Error(ProtoError::new(
                        ErrorCode::ArmTokenExpired,
                        "arm token has expired; re-arm the plan",
                    )),
                );
            }
            if !constant_time_eq_32(&a.token, &arm_token) {
                // Single-use & fail-closed: wrong token invalidates the arm grant.
                return send_response(
                    conn,
                    req_op,
                    &Response::Error(ProtoError::new(
                        ErrorCode::InvalidArmToken,
                        "arm token mismatch",
                    )),
                );
            }
            inner.state = InstallState::Running;
            inner.percent = 0;
            self.cancel_flag.store(false, Ordering::SeqCst);
            a
        };

        send_response(conn, req_op, &Response::InstallStarted)?;

        let result = execute_install_pipeline(
            &armed.plan,
            &armed.validation,
            &armed.hw,
            self.disk_probe.as_ref(),
            self.ops.as_ref(),
            &self.cancel_flag,
            &self.stage_tracker,
            |progress| {
                self.push_logs(&progress.log_lines);
                {
                    let mut inner = lock_recover(&self.inner);
                    inner.percent = progress.percent;
                    inner.state = progress.state.clone();
                }
                let _ = send_event(conn, &Event::Progress(progress));
            },
        );

        if let Err(err) = result {
            let stage = lock_recover(&self.stage_tracker)
                .unwrap_or(InstallStage::PreflightVerify);
            let fail_msg = err.to_string();
            let final_state = if self.cancel_flag.load(Ordering::SeqCst) {
                InstallState::Cancelled
            } else {
                InstallState::Failed(fail_msg.clone())
            };
            let fail_ev = InstallProgress {
                stage,
                stage_index: stage.index(),
                total_stages: 6,
                percent: lock_recover(&self.inner).percent,
                state: final_state.clone(),
                message: fail_msg.clone(),
                log_lines: vec![fail_msg.clone()],
                error: Some(fail_msg),
                recovery_key: None,
            };
            self.push_logs(&fail_ev.log_lines);
            lock_recover(&self.inner).state = final_state;
            let _ = send_event(conn, &Event::Progress(fail_ev));
        }

        Ok(())
    }

    fn handle_cancel(&self) -> CancelResult {
        let inner = lock_recover(&self.inner);
        if !matches!(inner.state, InstallState::Running) {
            return CancelResult::NotRunning;
        }
        let stage = *lock_recover(&self.stage_tracker);
        match stage {
            Some(InstallStage::PartitionAndFormat) | Some(InstallStage::StageBootloader) => {
                CancelResult::CannotCancelInStage
            }
            Some(InstallStage::PreflightVerify) => {
                self.cancel_flag.store(true, Ordering::SeqCst);
                CancelResult::Cancelled
            }
            _ => {
                self.cancel_flag.store(true, Ordering::SeqCst);
                CancelResult::Deferred
            }
        }
    }

    fn handle_get_status(&self) -> DaemonStatus {
        let inner = lock_recover(&self.inner);
        DaemonStatus {
            state: inner.state.clone(),
            current_stage: *lock_recover(&self.stage_tracker),
            percent: inner.percent,
            armed_plan_hash: inner.armed.as_ref().map(|a| a.validation.plan_hash),
            dry_run: self.config.dry_run,
            recent_logs: inner.recent_logs.iter().cloned().collect(),
        }
    }

    fn handle_reboot(&self, eject_hint: bool) -> Response {
        {
            let inner = lock_recover(&self.inner);
            if matches!(inner.state, InstallState::Running) {
                return Response::Error(ProtoError::new(
                    ErrorCode::InstallInProgress,
                    "cannot reboot while installation is running",
                ));
            }
        }
        if self.config.dry_run {
            let _ = self.ops.reboot(eject_hint);
            return Response::Ack;
        }
        match self.ops.reboot(eject_hint) {
            Ok(()) => Response::Ack,
            Err(e) => Response::Error(ProtoError::new(ErrorCode::IoError, e)),
        }
    }
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Serializes temporary process `umask` tightening during socket `bind(2)` so the
/// listening socket is never momentarily created with world-accessible permissions.
static BIND_UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Bind the `conditord` Unix listener, enforcing live-media guard and `0660` permissions.
pub fn bind_listener(config: &ServerConfig) -> io::Result<UnixListener> {
    if !config.dry_run && !config.live_marker_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to start conditord: live-media marker '{}' not found",
                config.live_marker_path.display()
            ),
        ));
    }

    if let Some(parent) = config.socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    if config.socket_path.exists() {
        fs::remove_file(&config.socket_path)?;
    }

    let listener = {
        let _guard = lock_recover(&BIND_UMASK_LOCK);
        // SAFETY: `umask` is a simple process-wide mask syscall serialized by `BIND_UMASK_LOCK`.
        // Mask `0o117` ensures the socket inode is created at most `0660` (never world-accessible).
        let prev = unsafe { libc::umask(0o117) };
        let res = UnixListener::bind(&config.socket_path);
        // SAFETY: restoring the exact previous umask while still holding `BIND_UMASK_LOCK`.
        unsafe { libc::umask(prev) };
        res?
    };

    fs::set_permissions(&config.socket_path, fs::Permissions::from_mode(0o660))?;
    chown_socket_installer_if_root(&config.socket_path, config.dry_run)?;
    Ok(listener)
}

fn chown_socket_installer_if_root(path: &Path, dry_run: bool) -> io::Result<()> {
    // SAFETY: geteuid takes no arguments.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let gname = std::ffi::CString::new("_installer")
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `libc::group` is a plain C struct initialized before `getgrnam_r` populates it.
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut gbuf = vec![0 as libc::c_char; 4096];
    let mut out: *mut libc::group = std::ptr::null_mut();
    // SAFETY: `gname` is NUL-terminated; `grp`, `gbuf`, and `out` remain valid across `getgrnam_r`.
    let grc = unsafe {
        libc::getgrnam_r(gname.as_ptr(), &mut grp, gbuf.as_mut_ptr(), gbuf.len(), &mut out)
    };
    if grc != 0 || out.is_null() {
        if dry_run {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "required group '_installer' not found for conditord socket access control",
        ));
    }
    let gid = grp.gr_gid;
    // SAFETY: cpath is NUL-terminated; sets root:_installer ownership on the socket.
    let rc = unsafe { libc::chown(cpath.as_ptr(), 0, gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Run the accept loop until the listener fails or `shutdown` flips true.
pub fn serve_forever(
    listener: UnixListener,
    ctx: Arc<DaemonContext>,
    shutdown: Arc<AtomicBool>,
) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                let ctx_clone = Arc::clone(&ctx);
                std::thread::spawn(move || {
                    let _ = ctx_clone.handle_connection(stream);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
