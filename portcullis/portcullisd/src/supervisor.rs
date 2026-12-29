//! Phase 4 v2: long-running supervisor + zero-drop service live reload.
//!
//! Built on top of `system_services::ServiceManifest` +
//! `jaild_client::Client`. Holds a kqueue, registers each
//! launched exec'd service's procdesc fd with `EVFILT_PROCDESC` +
//! `NOTE_EXIT`, and on event re-launches per the manifest's
//! `[supervision].restart` policy.
//!
//! Also serves an optional root/authorized-admin Unix control socket
//! (`reload_protocol::SUPERVISOR_SOCKET_PATH`) for zero-drop `ReloadService`:
//! keeps supervisor-bound `[[sockets]]` descriptors (`listeners.rs`) open
//! across stop -> manifest reload -> replacement launch -> readiness check,
//! and automatically rolls back to the prior working revision on failure.
//!
//! Restart-burst policy: each service tracks the timestamp of
//! every restart in the last 60 s. If the count exceeds
//! `max_restarts_per_minute`, the supervisor pauses restarts on
//! that service for `cooldown_after_burst_secs`. After that
//! cooldown the burst-counter resets.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufReader};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Set by the SIGTERM/SIGINT handler installed by
/// `install_shutdown_handlers`. Polled at the top of every
/// `run()` iteration; when set, the supervisor enters its
/// graceful-shutdown path (close procdescs, RemoveJail, unmount,
/// then exit cleanly).
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Install SIGTERM + SIGINT handlers that flip the shutdown flag.
/// Call once at process start. Idempotent across re-installs.
pub fn install_shutdown_handlers() -> io::Result<()> {
    extern "C" fn handler(_sig: libc::c_int) {
        SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    }
    // SAFETY: `handler` performs only a single atomic store, which is
    // async-signal-safe.
    #[allow(unsafe_code)]
    unsafe {
        for sig in [libc::SIGTERM, libc::SIGINT] {
            let rc = libc::signal(sig, handler as *const () as libc::sighandler_t);
            if rc == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

use jaild::protocol::{CreateJailRequest, Request, Response};
use log::{debug, error, info, warn};

use crate::boot_graph::{BootGraph, State as BootState};
use crate::host_mount;
use crate::jaild_client::Client;
use crate::reload_protocol::{
    self, ReloadOutcome, Request as AdminRequest, Response as AdminResponse,
};
use crate::system_services::{self, ManifestVolumeKind, RestartPolicy, ServiceManifest};

/// Sentinel `udata` for the supervisor admin control `UnixListener` on `kq`.
const ADMIN_LISTENER_UDATA: usize = usize::MAX;
const READ_FILTER: i16 = libc::EVFILT_READ;
#[cfg(all(test, target_os = "freebsd"))]
const EXIT_FILTER: i16 = libc::EVFILT_PROCDESC;
#[cfg(all(test, not(target_os = "freebsd")))]
const EXIT_FILTER: i16 = libc::EVFILT_PROC;

/// Peer authorization policy for the supervisor admin socket.
#[derive(Debug, Clone)]
pub struct AdminPolicy {
    pub allow_root: bool,
    pub allowed_uids: Vec<u32>,
}

impl Default for AdminPolicy {
    fn default() -> Self {
        Self {
            allow_root: true,
            allowed_uids: Vec::new(),
        }
    }
}

impl AdminPolicy {
    pub fn is_allowed(&self, uid: u32) -> bool {
        (uid == 0 && self.allow_root) || self.allowed_uids.contains(&uid)
    }
}

/// One supervised service. Persistent jails (no exec) are not
/// supervised — they live until manually removed via jaild.
pub struct ServiceState {
    pub manifest: ServiceManifest,
    pub procdesc_fd: i32,
    pub pid: i32,
    pub alive: bool,
    /// Time the current process was launched.
    pub launched_at: Instant,
    /// Restart-times in the last minute (sliding window).
    pub recent_restarts: VecDeque<Instant>,
    /// If Some(deadline), restarts are suppressed until that time
    /// (reached the burst cap).
    pub burst_pause_until: Option<Instant>,
    /// Remaining "unhealthy-lifetime deficit" before giving up.
    pub failure_budget_remaining: f64,
    /// The exact CreateJailRequest used at the initial launch,
    /// including dynamically-resolved [[volumes]] mounts.
    pub create_req: CreateJailRequest,
    /// The service's supervisor-bound listening sockets (fast-boot.md §5),
    /// held for its whole life and sent again with every relaunch and live
    /// reload, so clients never see the socket vanish across a restart/reload.
    pub listeners: Vec<OwnedFd>,
    /// The read end of the readiness pipe (fast-boot.md §6.1) while the
    /// supervisor waits for "READY"; registered with EVFILT_READ.
    pub ready_rd: Option<OwnedFd>,
    /// When to stop waiting for "READY" and count it failed for its
    /// dependents (boot path).
    pub ready_deadline: Option<Instant>,
    /// Next scheduled watchdog probe time (None when watchdog is disabled).
    pub watchdog_next: Option<Instant>,
    /// Consecutive failed watchdog probes for the current live instance.
    pub watchdog_missed: u32,
    /// Tombstone flag. Set by `retire()` instead of removing the
    /// entry, keeping Vec indices stable for kqueue udata.
    pub retired: bool,
}

/// Send a CreateJail, with the service's listening sockets riding on it
/// when it has any (ExecSpec::listen), then its readiness pipe's write end
/// (ExecSpec::ready). Same reply shape as `Client::send`: the response and
/// the procdesc, if one came back.
pub fn send_create(
    c: &mut Client,
    req: &Request,
    listeners: &[OwnedFd],
    ready: Option<&OwnedFd>,
) -> io::Result<(Response, Option<i32>)> {
    if listeners.is_empty() && ready.is_none() {
        return c.send(req);
    }
    use std::os::fd::AsFd;
    let mut fds: Vec<_> = listeners.iter().map(|f| f.as_fd()).collect();
    if let Some(r) = ready {
        fds.push(r.as_fd());
    }
    let (resp, mut got) = c.send_with_fds(req, &fds, 1)?;
    let procdesc = if got.is_empty() {
        None
    } else {
        Some(got.remove(0))
    };
    for extra in got {
        let _ = crate::host_mount::close_fd(extra);
    }
    Ok((resp, procdesc))
}

/// A service prepared for launch (mounts and volumes resolved) that the boot
/// order has not started yet (fast-boot.md §6).
pub struct Pending {
    pub manifest: ServiceManifest,
    pub create_req: CreateJailRequest,
    pub listeners: Vec<OwnedFd>,
}

/// Test-only child-process spawner seam so host unit tests on macOS and
/// FreeBSD can run real processes inheriting supervisor-bound `listeners`
/// and readiness pipes without requiring root or a live `jaild`.
#[cfg(test)]
type TestSpawner = Box<
    dyn FnMut(&ServiceManifest, &CreateJailRequest, &[OwnedFd], Option<&OwnedFd>)
            -> Result<i32, String>
        + Send,
>;

mod ffi {
    #![allow(unsafe_code)]
    use std::io;
    use std::ptr;
    use std::time::Duration;

    pub struct KqEvent {
        pub udata: usize,
        pub filter: i16,
        pub fflags: u32,
        pub data: isize,
    }

    pub fn set_cloexec(fd: i32) -> io::Result<()> {
        // SAFETY: `fd` is an open descriptor owned/borrowed by the caller.
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFD);
            if fl < 0 {
                return Err(io::Error::last_os_error());
            }
            if (fl & libc::FD_CLOEXEC) == 0
                && libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC) < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Wrap libc::kqueue(2) and ensure `FD_CLOEXEC`.
    pub fn kqueue() -> io::Result<i32> {
        // SAFETY: leaf syscall, no pointer inputs.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        if let Err(e) = set_cloexec(fd) {
            let _ = close_fd(fd);
            return Err(e);
        }
        Ok(fd)
    }

    #[cfg(target_os = "freebsd")]
    pub fn register_procdesc_exit(kq: i32, procdesc_fd: i32, udata: usize) -> io::Result<()> {
        let mut ev = libc::kevent {
            ident: procdesc_fd as libc::uintptr_t,
            filter: libc::EVFILT_PROCDESC,
            flags: libc::EV_ADD | libc::EV_CLEAR | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: udata as *mut libc::c_void,
            ext: [0; 4],
        };
        // SAFETY: `ev` is initialized; kevent reads 1 changelist entry.
        let rc = unsafe { libc::kevent(kq, &mut ev as *mut _, 1, ptr::null_mut(), 0, ptr::null()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(target_os = "freebsd"))]
    pub fn register_procdesc_exit(_kq: i32, _procdesc_fd: i32, _udata: usize) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "EVFILT_PROCDESC: FreeBSD only",
        ))
    }

    /// Register `pid` with `EVFILT_PROC | NOTE_EXIT` (used by host tests).
    #[cfg(test)]
    pub fn register_proc_exit(kq: i32, pid: i32, udata: usize) -> io::Result<()> {
        #[cfg(target_os = "freebsd")]
        let mut ev = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: udata as *mut libc::c_void,
            ext: [0; 4],
        };
        #[cfg(not(target_os = "freebsd"))]
        let mut ev = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: udata as *mut libc::c_void,
        };
        // SAFETY: `ev` is initialized; kevent reads 1 changelist entry.
        let rc = unsafe { libc::kevent(kq, &mut ev as *mut _, 1, ptr::null_mut(), 0, ptr::null()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(target_os = "freebsd")]
    pub fn pdkill(procdesc_fd: i32, sig: i32) -> io::Result<()> {
        // SAFETY: `procdesc_fd` is a valid process descriptor owned by Supervisor.
        let rc = unsafe { libc::pdkill(procdesc_fd, sig) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(target_os = "freebsd"))]
    pub fn pdkill(_procdesc_fd: i32, _sig: i32) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "pdkill: FreeBSD only"))
    }

    #[cfg(test)]
    pub fn kill_pid(pid: i32, sig: i32) -> io::Result<()> {
        if pid <= 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
        }
        // SAFETY: `pid > 0` targets a specific child pid owned by this test.
        let rc = unsafe { libc::kill(pid, sig) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn waitpid_nohang(pid: i32) -> io::Result<Option<i32>> {
        if pid <= 0 {
            return Ok(None);
        }
        let mut status: libc::c_int = 0;
        // SAFETY: `status` is stack-allocated; WNOHANG never blocks.
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc == 0 {
            Ok(None)
        } else {
            Ok(Some(status))
        }
    }

    pub fn wait_for_event(kq: i32, timeout: Option<Duration>) -> io::Result<Vec<KqEvent>> {
        let mut ts_buf = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let ts_ptr = match timeout {
            None => ptr::null(),
            Some(d) => {
                ts_buf.tv_sec = d.as_secs() as libc::time_t;
                ts_buf.tv_nsec = d.subsec_nanos() as libc::c_long;
                &ts_buf as *const _
            }
        };
        // SAFETY: `kevent` is POD C struct; zeroed buffer is valid output array.
        let mut out: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
        // SAFETY: `out` is stack-allocated; kevent fills at most `out.len()`.
        let n = unsafe {
            libc::kevent(
                kq,
                ptr::null_mut(),
                0,
                out.as_mut_ptr(),
                out.len() as i32,
                ts_ptr,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut events = Vec::with_capacity(n as usize);
        for item in out.iter().take(n as usize) {
            events.push(KqEvent {
                udata: item.udata as usize,
                filter: item.filter,
                fflags: item.fflags,
                data: item.data as isize,
            });
        }
        Ok(events)
    }

    /// A readiness pipe: (read end, non-blocking; write end). Both CLOEXEC.
    pub fn pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        #[cfg(target_os = "freebsd")]
        {
            // SAFETY: `fds` is a valid 2-int array.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            // SAFETY: `fds` is a valid 2-int array.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: `pipe`/`pipe2` returned two newly-opened owned descriptors.
        let (rd, wr) = unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            )
        };
        set_cloexec(fds[0])?;
        set_cloexec(fds[1])?;
        // SAFETY: `fds[0]` is open; sets O_NONBLOCK for non-blocking readiness reads.
        unsafe {
            let fl = libc::fcntl(fds[0], libc::F_GETFL);
            if fl < 0 || libc::fcntl(fds[0], libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((rd, wr))
    }

    pub fn register_read(kq: i32, fd: i32, udata: usize) -> io::Result<()> {
        #[cfg(target_os = "freebsd")]
        let mut ev = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: udata as *mut libc::c_void,
            ext: [0; 4],
        };
        #[cfg(not(target_os = "freebsd"))]
        let mut ev = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: udata as *mut libc::c_void,
        };
        // SAFETY: `ev` is initialized; kevent reads 1 changelist entry.
        if unsafe { libc::kevent(kq, &mut ev, 1, ptr::null_mut(), 0, ptr::null()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn set_read_enabled(kq: i32, fd: i32, udata: usize, enabled: bool) -> io::Result<()> {
        let flag = if enabled { libc::EV_ENABLE } else { libc::EV_DISABLE };
        #[cfg(target_os = "freebsd")]
        let mut ev = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_READ,
            flags: flag,
            fflags: 0,
            data: 0,
            udata: udata as *mut libc::c_void,
            ext: [0; 4],
        };
        #[cfg(not(target_os = "freebsd"))]
        let mut ev = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_READ,
            flags: flag,
            fflags: 0,
            data: 0,
            udata: udata as *mut libc::c_void,
        };
        // SAFETY: `ev` is initialized; kevent updates filter state.
        if unsafe { libc::kevent(kq, &mut ev, 1, ptr::null_mut(), 0, ptr::null()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn read_nb(fd: i32) -> io::Result<Vec<u8>> {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid writable memory of `buf.len()` bytes.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(buf[..n as usize].to_vec())
    }

    pub fn peer_eid(fd: i32) -> io::Result<(u32, u32)> {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `uid` and `gid` are valid out-pointers on the stack.
        let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok((uid, gid))
        }
    }

    pub fn close_fd(fd: i32) -> io::Result<()> {
        if fd < 0 {
            return Ok(());
        }
        // SAFETY: caller passes an open fd it owns.
        let rc = unsafe { libc::close(fd) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub struct Supervisor {
    kq: i32,
    /// All services ever supervised in this Supervisor's lifetime.
    /// Tombstoned (`ServiceState.retired = true`) instead of removed,
    /// keeping Vec indices stable for kqueue udata.
    services: Vec<ServiceState>,
    /// Optional persistent jaild connection.
    client: Option<Client>,
    /// Where to reconnect if `client` was released.
    jaild_socket_path: PathBuf,
    /// Boot order (fast-boot.md §6) and what it has not launched yet.
    graph: Option<BootGraph>,
    pending: HashMap<String, Pending>,
    /// Where the boot status is written.
    status_path: Option<PathBuf>,
    boot_started: Instant,
    settled_logged: bool,
    /// Directory of `/etc/atrium/services.d/*.toml` for `ReloadService`.
    services_dir: Option<PathBuf>,
    /// Optional atrium-volumes socket for persistent volume resolution during reload.
    volumes_socket: Option<PathBuf>,
    /// Admin control socket listener + policy for `ReloadService`.
    admin_listener: Option<UnixListener>,
    admin_socket_path: Option<PathBuf>,
    admin_policy: AdminPolicy,
    /// Suppresses nested `launch_ready()` while inside `reload_service`.
    in_reload: bool,
    /// Synthetic exits produced if a test child exited before `EVFILT_PROC` registration.
    #[cfg(test)]
    pending_synthetic_exits: VecDeque<(usize, i32)>,
    #[cfg(test)]
    test_spawner: Option<TestSpawner>,
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = ffi::close_fd(self.kq);
    }
}

impl Supervisor {
    pub fn new(client: Client, jaild_socket_path: PathBuf) -> io::Result<Self> {
        let kq = ffi::kqueue()?;
        Ok(Self {
            kq,
            services: Vec::new(),
            client: Some(client),
            jaild_socket_path,
            graph: None,
            pending: HashMap::new(),
            status_path: None,
            boot_started: Instant::now(),
            settled_logged: false,
            services_dir: None,
            volumes_socket: None,
            admin_listener: None,
            admin_socket_path: None,
            admin_policy: AdminPolicy::default(),
            in_reload: false,
            #[cfg(test)]
            pending_synthetic_exits: VecDeque::new(),
            #[cfg(test)]
            test_spawner: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        services_dir: PathBuf,
        test_spawner: TestSpawner,
    ) -> io::Result<Self> {
        let kq = ffi::kqueue()?;
        Ok(Self {
            kq,
            services: Vec::new(),
            client: None,
            jaild_socket_path: PathBuf::new(),
            graph: None,
            pending: HashMap::new(),
            status_path: None,
            boot_started: Instant::now(),
            settled_logged: false,
            services_dir: Some(services_dir),
            volumes_socket: None,
            admin_listener: None,
            admin_socket_path: None,
            admin_policy: AdminPolicy::default(),
            in_reload: false,
            pending_synthetic_exits: VecDeque::new(),
            test_spawner: Some(test_spawner),
        })
    }

    pub fn set_reload_context(
        &mut self,
        services_dir: PathBuf,
        volumes_socket: Option<PathBuf>,
    ) {
        self.services_dir = Some(services_dir);
        self.volumes_socket = volumes_socket;
    }

    /// Bind the admin control Unix socket for `ReloadService` and register it
    /// on the supervisor kqueue (`EVFILT_READ`).
    pub fn bind_admin_socket(&mut self, path: &Path, policy: AdminPolicy) -> io::Result<()> {
        use std::os::unix::fs::FileTypeExt;
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: admin socket path must be absolute", path.display()),
            ));
        }
        if let Some(parent) = path.parent() {
            match std::fs::symlink_metadata(parent) {
                Ok(md) => {
                    if md.file_type().is_symlink() || !md.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "{}: parent is not a real directory",
                                parent.display()
                            ),
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    std::fs::create_dir_all(parent)?;
                    let md = std::fs::symlink_metadata(parent)?;
                    if md.file_type().is_symlink() || !md.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "{}: created parent is not a real directory",
                                parent.display()
                            ),
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        match std::fs::symlink_metadata(path) {
            Ok(md) => {
                if !md.file_type().is_symlink() && md.file_type().is_socket() {
                    std::fs::remove_file(path)?;
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{}: exists and is not a socket", path.display()),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        ffi::set_cloexec(listener.as_raw_fd())?;
        listener.set_nonblocking(true)?;
        let sock_md = std::fs::symlink_metadata(path)?;
        if sock_md.file_type().is_symlink() || !sock_md.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: bound path is not a socket", path.display()),
            ));
        }
        // Root-only 0600 when only root is allowed. For a single explicit
        // non-root service uid (`atrium-liveupd`), chown to that uid + 0600
        // (root still has access as uid 0, blocking all other local users at
        // both VFS and getpeereid). Only if multiple non-root uids exist does
        // the socket use 0666 + mandatory getpeereid check.
        let mode = if policy.allowed_uids.is_empty() {
            0o600
        } else if policy.allowed_uids.len() == 1 {
            #[allow(unsafe_code)]
            // SAFETY: `geteuid()` has no preconditions and cannot fail.
            let is_root = unsafe { libc::geteuid() } == 0;
            if is_root {
                std::os::unix::fs::chown(path, Some(policy.allowed_uids[0]), None)?;
                0o600
            } else {
                0o600
            }
        } else {
            0o666
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        ffi::register_read(self.kq, listener.as_raw_fd(), ADMIN_LISTENER_UDATA)?;
        self.admin_listener = Some(listener);
        self.admin_socket_path = Some(path.to_path_buf());
        self.admin_policy = policy;
        Ok(())
    }

    fn is_test_mode(&self) -> bool {
        #[cfg(test)]
        {
            self.test_spawner.is_some()
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn register_instance_exit(&mut self, idx: usize, procdesc_fd: i32, pid: i32) -> io::Result<()> {
        #[cfg(test)]
        if self.test_spawner.is_some() {
            match ffi::register_proc_exit(self.kq, pid, idx) {
                Ok(()) => return Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                    let st = ffi::waitpid_nohang(pid).ok().flatten().unwrap_or(1);
                    self.pending_synthetic_exits.push_back((idx, st));
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        let _ = pid;
        ffi::register_procdesc_exit(self.kq, procdesc_fd, idx)
    }

    /// Add a freshly-launched exec'd service to the watch set.
    pub fn watch(
        &mut self,
        manifest: ServiceManifest,
        procdesc_fd: i32,
        pid: i32,
        create_req: CreateJailRequest,
        listeners: Vec<OwnedFd>,
    ) -> io::Result<()> {
        let idx = self.services.len();
        if let Err(e) = self.register_instance_exit(idx, procdesc_fd, pid) {
            let _ = ffi::close_fd(procdesc_fd);
            return Err(e);
        }
        info!(
            "supervising {}: pid={pid} procdesc={procdesc_fd}",
            manifest.name
        );
        let initial_budget = manifest.supervision.failure_budget_secs as f64;
        let watchdog_next = (manifest.supervision.watchdog_interval_secs > 0
            && manifest.supervision.watchdog_socket.is_some())
        .then(|| Instant::now() + Duration::from_secs(manifest.supervision.watchdog_interval_secs));
        self.services.push(ServiceState {
            manifest,
            procdesc_fd,
            pid,
            alive: true,
            launched_at: Instant::now(),
            recent_restarts: VecDeque::new(),
            burst_pause_until: None,
            failure_budget_remaining: initial_budget,
            create_req,
            listeners,
            ready_rd: None,
            ready_deadline: None,
            watchdog_next,
            watchdog_missed: 0,
            retired: false,
        });
        Ok(())
    }

    /// Hand the boot order and the prepared services to the supervisor and
    /// launch whatever may start now (fast-boot.md §6).
    pub fn start(
        &mut self,
        graph: BootGraph,
        pending: Vec<Pending>,
        status_path: Option<PathBuf>,
    ) {
        for c in &graph.cycles {
            error!("{c}: none of these services is started");
        }
        for (svc, dep) in &graph.unknown {
            warn!("{svc}: after = {dep:?} is not an enabled service; ignored");
        }
        self.graph = Some(graph);
        self.pending = pending
            .into_iter()
            .map(|p| (p.manifest.name.clone(), p))
            .collect();
        self.status_path = status_path;
        self.boot_started = Instant::now();
        self.launch_ready();
    }

    fn launch_ready(&mut self) {
        let mut any = false;
        loop {
            let names = match &self.graph {
                Some(g) => g.launchable(),
                None => return,
            };
            if names.is_empty() {
                break;
            }
            any = true;
            for name in names {
                let Some(p) = self.pending.remove(&name) else {
                    self.fail(&name, "not prepared");
                    continue;
                };
                if let Err(why) = self.launch(p) {
                    error!("{name}: {why}");
                    self.fail(&name, &why);
                }
            }
        }
        if any {
            self.release_client();
            self.write_status();
        }
    }

    /// Start a service owned by a login session with the same restart budget
    /// and socket handoff used at boot.
    pub fn start_session_service(&mut self, p: Pending) -> Result<(), String> {
        let result = self.launch(p);
        self.release_client();
        result
    }

    fn spawn_instance(
        &mut self,
        manifest: &ServiceManifest,
        create_req: &CreateJailRequest,
        listeners: &[OwnedFd],
    ) -> Result<(i32, i32, Option<OwnedFd>), String> {
        let notify = create_req.exec.as_ref().is_some_and(|e| e.ready);
        let (rd, wr) = if notify {
            let (r, w) = ffi::pipe().map_err(|e| format!("readiness pipe: {e}"))?;
            (Some(r), Some(w))
        } else {
            (None, None)
        };

        #[cfg(test)]
        if let Some(spawner) = self.test_spawner.as_mut() {
            let pid = spawner(manifest, create_req, listeners, wr.as_ref())?;
            drop(wr);
            return Ok((-1, pid, rd));
        }

        let _ = manifest;
        let req = Request::CreateJail(create_req.clone());
        let c = self
            .ensure_client()
            .map_err(|e| format!("connect jaild: {e}"))?;
        let res = send_create(c, &req, listeners, wr.as_ref());
        drop(wr);
        match res {
            Ok((Response::JailCreated(r), Some(fd))) => Ok((fd, r.pid, rd)),
            Ok((Response::JailCreated(_), None)) => Err("launched without a procdesc".into()),
            Ok((Response::PolicyDenied { rule, detail }, _)) => {
                Err(format!("policy denied: {rule}: {detail}"))
            }
            Ok((
                Response::SyscallFailed {
                    name: sc,
                    errno,
                    msg,
                },
                _,
            )) => Err(format!("syscall {sc} failed: errno={errno} {msg}")),
            Ok((other, _)) => Err(format!("unexpected response: {other:?}")),
            Err(e) => Err(format!("rpc to jaild: {e}")),
        }
    }

    fn launch(&mut self, p: Pending) -> Result<(), String> {
        let name = p.manifest.name.clone();
        let (fd, pid, rd) = self.spawn_instance(&p.manifest, &p.create_req, &p.listeners)?;
        info!(
            "launched {name}: pid={pid} ({:.0} ms into boot)",
            self.boot_started.elapsed().as_secs_f64() * 1000.0
        );
        let timeout = Duration::from_secs(p.manifest.ready.as_ref().map_or(30, |r| r.timeout_secs));
        self.watch(p.manifest, fd, pid, p.create_req, p.listeners)
            .map_err(|e| format!("watch register failed: {e}"))?;
        let idx = self.services.len() - 1;
        if let Some(g) = &mut self.graph {
            g.launched(&name);
        }
        match rd {
            Some(rd) => {
                ffi::register_read(self.kq, rd.as_raw_fd(), idx)
                    .map_err(|e| format!("watch readiness pipe: {e}"))?;
                self.services[idx].ready_rd = Some(rd);
                self.services[idx].ready_deadline = Some(Instant::now() + timeout);
            }
            None => {
                if let Some(g) = &mut self.graph {
                    g.ready(&name);
                }
            }
        }
        Ok(())
    }

    /// Count a service failed for the boot order and hold what waits for it.
    fn fail(&mut self, name: &str, why: &str) {
        let Some(g) = &mut self.graph else { return };
        for h in g.failed(name, why) {
            if let Some(BootState::Held { because }) = g.state(&h) {
                warn!("{h}: held, {because}");
            }
            self.pending.remove(&h);
        }
        self.write_status();
    }

    /// A readiness pipe has something: "READY" marks the service ready;
    /// end of file (it exited before saying so) just closes our end.
    /// Returns `Some(true)` if `"READY"` was observed, `Some(false)` on EOF/error.
    fn handle_ready_event(&mut self, idx: usize) -> Option<bool> {
        let rd = self.services[idx].ready_rd.as_ref()?;
        let got = ffi::read_nb(rd.as_raw_fd());
        let name = self.services[idx].manifest.name.clone();
        match got {
            Ok(b) if b.windows(5).any(|w| w == b"READY") => {
                let t = self.services[idx].launched_at.elapsed().as_secs_f64();
                self.services[idx].ready_rd = None;
                self.services[idx].ready_deadline = None;
                let first = self
                    .graph
                    .as_ref()
                    .is_some_and(|g| g.state(&name) == Some(&BootState::Starting));
                if first {
                    info!("{name}: ready {:.0} ms after launch", t * 1000.0);
                } else {
                    debug!("{name}: ready again {:.0} ms after relaunch", t * 1000.0);
                }
                if let Some(g) = &mut self.graph {
                    g.ready(&name);
                }
                if !self.in_reload {
                    self.launch_ready();
                }
                Some(true)
            }
            Ok(b) if b.is_empty() => {
                self.services[idx].ready_rd = None;
                Some(false)
            }
            Ok(_) => None,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            Err(e) => {
                warn!("{name}: readiness pipe: {e}");
                self.services[idx].ready_rd = None;
                Some(false)
            }
        }
    }

    fn check_ready_deadlines(&mut self) {
        let now = Instant::now();
        let late: Vec<usize> = (0..self.services.len())
            .filter(|&i| {
                let s = &self.services[i];
                !s.retired && s.ready_deadline.is_some_and(|d| now >= d)
            })
            .collect();
        for i in late {
            self.services[i].ready_deadline = None;
            let name = self.services[i].manifest.name.clone();
            let starting = self
                .graph
                .as_ref()
                .is_some_and(|g| g.state(&name) == Some(&BootState::Starting));
            if starting {
                let t = self.services[i]
                    .manifest
                    .ready
                    .as_ref()
                    .map_or(30, |r| r.timeout_secs);
                warn!("{name}: not ready after {t} s; counting it failed for the services after it");
                self.fail(&name, &format!("not ready after {t} s"));
            }
        }
    }

    /// Bounded liveness ping over the service's status socket (`AGBP` v1
    /// `OP_WATCHDOG_PING = 0xFFFF` -> `OP_WATCHDOG_PONG = 0xFFFE`).
    fn probe_watchdog_socket(path: &str) -> bool {
        use std::io::{Read, Write};
        const PING_FRAME: [u8; 12] = [
            b'A', b'G', b'B', b'P', // magic
            1, 0, // version = 1 LE
            0xFF, 0xFF, // op = OP_WATCHDOG_PING LE
            0, 0, 0, 0, // len = 0
        ];
        const PONG_FRAME: [u8; 12] = [
            b'A', b'G', b'B', b'P', // magic
            1, 0, // version = 1 LE
            0xFE, 0xFF, // op = OP_WATCHDOG_PONG LE
            0, 0, 0, 0, // len = 0
        ];
        let Ok(mut stream) = UnixStream::connect(path) else {
            return false;
        };
        let timeout = Some(Duration::from_millis(500));
        if stream.set_write_timeout(timeout).is_err() || stream.set_read_timeout(timeout).is_err() {
            return false;
        }
        if stream.write_all(&PING_FRAME).is_err() {
            return false;
        }
        let mut resp = [0u8; 12];
        if stream.read_exact(&mut resp).is_err() {
            return false;
        }
        resp == PONG_FRAME
    }

    /// Probe live services that opted into `[supervision].watchdog_interval_secs`.
    /// After `watchdog_misses` consecutive failed probes, send `SIGKILL` so the
    /// existing exit handler restarts the wedged service without dropping live
    /// client descriptors held by peers.
    fn check_watchdogs(&mut self) {
        let now = Instant::now();
        let due: Vec<(usize, String, String, u64, u32)> = (0..self.services.len())
            .filter_map(|i| {
                let s = &self.services[i];
                if s.retired || !s.alive {
                    return None;
                }
                let interval = s.manifest.supervision.watchdog_interval_secs;
                if interval == 0 {
                    return None;
                }
                let sock = s.manifest.supervision.watchdog_socket.as_ref()?;
                let next = s.watchdog_next?;
                if now < next {
                    return None;
                }
                let misses = s.manifest.supervision.watchdog_misses.max(1);
                Some((i, s.manifest.name.clone(), sock.clone(), interval, misses))
            })
            .collect();

        for (idx, name, sock, interval, max_misses) in due {
            self.services[idx].watchdog_next = Some(now + Duration::from_secs(interval));
            if Self::probe_watchdog_socket(&sock) {
                self.services[idx].watchdog_missed = 0;
            } else {
                self.services[idx].watchdog_missed =
                    self.services[idx].watchdog_missed.saturating_add(1);
                let missed = self.services[idx].watchdog_missed;
                warn!("{name}: watchdog probe failed ({missed}/{max_misses}) on {sock}");
                if missed >= max_misses {
                    error!(
                        "{name}: missed {missed} consecutive watchdog probes; sending SIGKILL for recovery"
                    );
                    self.services[idx].watchdog_missed = 0;
                    if let Err(e) = self.signal_instance(idx, libc::SIGKILL) {
                        warn!("{name}: watchdog SIGKILL failed: {e}");
                    }
                }
            }
        }
    }

    fn write_status(&mut self) {
        let Some(g) = &self.graph else { return };
        let mut text = String::new();
        for n in g.ready_names() {
            text.push_str(&format!("{n}: ready\n"));
        }
        for l in g.not_ready() {
            text.push_str(&l);
            text.push('\n');
        }
        if let Some(p) = &self.status_path {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, &text)
                .and_then(|_| std::fs::rename(&tmp, p))
                .is_err()
            {
                debug!("boot status: could not write {}", p.display());
            }
        }
        if !self.settled_logged && g.settled() {
            self.settled_logged = true;
            let not_ready = g.not_ready();
            info!(
                "boot settled {:.0} ms after the first launch: {} ready{}",
                self.boot_started.elapsed().as_secs_f64() * 1000.0,
                g.ready_names().len(),
                if not_ready.is_empty() {
                    String::new()
                } else {
                    format!("; {}", not_ready.join("; "))
                }
            );
        }
    }

    pub fn watched_count(&self) -> usize {
        self.services.iter().filter(|s| !s.retired).count()
    }

    pub fn client_mut(&mut self) -> &mut Client {
        self.ensure_client().expect("jaild reconnect failed")
    }

    pub fn release_client(&mut self) {
        self.client = None;
    }

    fn ensure_client(&mut self) -> io::Result<&mut Client> {
        if self.client.is_none() {
            let c = Client::connect(&self.jaild_socket_path)?;
            self.client = Some(c);
        }
        Ok(self.client.as_mut().expect("just inserted"))
    }

    pub fn run(&mut self) -> io::Result<()> {
        self.run_until(&SHUTDOWN_REQUESTED)
    }

    pub fn run_until(&mut self, stopping: &AtomicBool) -> io::Result<()> {
        self.run_until_with_tick(stopping, || {})
    }

    fn poll_events(&mut self, timeout: Option<Duration>) -> io::Result<Vec<ffi::KqEvent>> {
        #[cfg(test)]
        if !self.pending_synthetic_exits.is_empty() {
            let mut out = Vec::new();
            while let Some((udata, data)) = self.pending_synthetic_exits.pop_front() {
                out.push(ffi::KqEvent {
                    udata,
                    filter: EXIT_FILTER,
                    fflags: libc::NOTE_EXIT,
                    data: data as isize,
                });
            }
            return Ok(out);
        }
        ffi::wait_for_event(self.kq, timeout)
    }

    pub fn run_until_with_tick(
        &mut self,
        stopping: &AtomicBool,
        mut tick: impl FnMut(),
    ) -> io::Result<()> {
        while self.services.iter().any(|s| !s.retired)
            || self
                .graph
                .as_ref()
                .is_some_and(|g| !g.launchable().is_empty())
            || self.admin_listener.is_some()
        {
            if stopping.load(Ordering::SeqCst) {
                info!(
                    "supervisor: shutdown requested; tearing down {} live service(s)",
                    self.watched_count()
                );
                self.graceful_shutdown();
                return Ok(());
            }
            tick();
            let evs = match self.poll_events(Some(Duration::from_secs(1))) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.graceful_shutdown();
                    return Err(e);
                }
            };
            let mut admin_ready = false;
            for ev in evs {
                if ev.udata == ADMIN_LISTENER_UDATA && ev.filter == READ_FILTER {
                    admin_ready = true;
                    continue;
                }
                if ev.filter == READ_FILTER {
                    if ev.udata < self.services.len() && !self.services[ev.udata].retired {
                        self.handle_ready_event(ev.udata);
                    }
                    continue;
                }
                if ev.fflags & libc::NOTE_EXIT == 0 {
                    debug!(
                        "kevent fflags={:#x} data={} udata={}",
                        ev.fflags, ev.data, ev.udata
                    );
                    continue;
                }
                let exit_status = ev.data as i32;
                let idx = ev.udata;
                if idx >= self.services.len() {
                    warn!("kevent for unknown service index {idx}");
                    continue;
                }
                if self.services[idx].retired {
                    debug!("kevent for already-retired service idx={idx}");
                    continue;
                }
                self.handle_exit(idx, exit_status);
            }
            if admin_ready {
                self.handle_admin_connections();
            }
            self.check_ready_deadlines();
            self.check_watchdogs();
            self.process_pending_restarts();
            self.launch_ready();
            self.release_client();
        }
        info!("supervisor: all services retired; exit");
        Ok(())
    }

    fn set_admin_events_enabled(&self, enabled: bool) {
        if let Some(l) = &self.admin_listener {
            let _ = ffi::set_read_enabled(self.kq, l.as_raw_fd(), ADMIN_LISTENER_UDATA, enabled);
        }
    }

    fn handle_admin_connections(&mut self) {
        const MAX_ACCEPTS_PER_TICK: usize = 16;
        for _ in 0..MAX_ACCEPTS_PER_TICK {
            let stream = match self.admin_listener.as_ref() {
                Some(l) => match l.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        warn!("admin accept: {e}");
                        break;
                    }
                },
                None => break,
            };
            self.serve_admin_stream(stream);
        }
    }

    fn serve_admin_stream(&mut self, stream: UnixStream) {
        if let Err(e) = ffi::set_cloexec(stream.as_raw_fd()) {
            warn!("admin conn cloexec: {e}");
            return;
        }
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let peer_uid = match ffi::peer_eid(stream.as_raw_fd()) {
            Ok((uid, _gid)) => uid,
            Err(e) => {
                warn!("admin conn peer cred failed: {e}");
                return;
            }
        };

        let mut writer = match stream.try_clone() {
            Ok(w) => w,
            Err(e) => {
                warn!("admin conn clone: {e}");
                return;
            }
        };
        if !self.admin_policy.is_allowed(peer_uid) {
            warn!("supervisor: refused unauthorized ReloadService peer uid={peer_uid}");
            let _ = reload_protocol::write_response(
                &mut writer,
                &AdminResponse::Error {
                    message: format!(
                        "permission denied: uid {peer_uid} is not authorized for supervisor control"
                    ),
                },
            );
            return;
        }

        let mut reader = BufReader::new(stream);
        match reload_protocol::read_request(&mut reader) {
            Ok(AdminRequest::Hello { version }) => {
                if version != reload_protocol::PROTO_VERSION {
                    let _ = reload_protocol::write_response(
                        &mut writer,
                        &AdminResponse::ProtoMismatch {
                            server_version: reload_protocol::PROTO_VERSION,
                        },
                    );
                    return;
                }
                if reload_protocol::write_response(
                    &mut writer,
                    &AdminResponse::Hello {
                        version: reload_protocol::PROTO_VERSION,
                    },
                )
                .is_err()
                {
                    return;
                }
            }
            Ok(_) => {
                let _ = reload_protocol::write_response(
                    &mut writer,
                    &AdminResponse::Error {
                        message: "expected hello as first message".into(),
                    },
                );
                return;
            }
            Err(e) => {
                let _ = reload_protocol::write_response(
                    &mut writer,
                    &AdminResponse::Error {
                        message: format!("handshake failed: {e}"),
                    },
                );
                return;
            }
        }

        const MAX_REQS_PER_CONN: usize = 8;
        for _ in 0..MAX_REQS_PER_CONN {
            let req = match reload_protocol::read_request(&mut reader) {
                Ok(r) => r,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return,
                Err(e) => {
                    let _ = reload_protocol::write_response(
                        &mut writer,
                        &AdminResponse::Error {
                            message: format!("invalid request: {e}"),
                        },
                    );
                    return;
                }
            };
            let resp = match req {
                AdminRequest::Hello { version } => {
                    if version == reload_protocol::PROTO_VERSION {
                        AdminResponse::Hello { version }
                    } else {
                        AdminResponse::ProtoMismatch {
                            server_version: reload_protocol::PROTO_VERSION,
                        }
                    }
                }
                AdminRequest::Ping => AdminResponse::Pong,
                AdminRequest::ReloadService { name, timeout_ms } => {
                    match self.reload_service(&name, timeout_ms) {
                        Ok(out) => AdminResponse::ServiceReloaded {
                            name: out.name,
                            rolled_back: out.rolled_back,
                            pid: out.pid,
                            reason: out.reason,
                        },
                        Err(e) => AdminResponse::Error { message: e },
                    }
                }
            };
            if reload_protocol::write_response(&mut writer, &resp).is_err() {
                return;
            }
        }
    }

    /// Perform a zero-drop live reload of supervised service `name` within
    /// `timeout_ms` (clamped/validated strictly in `500..=30000`).
    ///
    /// Keeps the supervisor-bound `[[sockets]]` listening fds open across the
    /// entire reload window (never closing or unlinking them), gracefully stops
    /// the running instance (`SIGTERM`, bounded wait, `SIGKILL` only on grace
    /// timeout), re-reads the updated manifest from `services_dir`, launches the
    /// replacement with the exact held listening fds, waits for readiness, and
    /// automatically rolls back to the previous working manifest/request if the
    /// replacement exits early or misses its deadline.
    pub fn reload_service(&mut self, name: &str, timeout_ms: u64) -> Result<ReloadOutcome, String> {
        reload_protocol::validate_service_name(name)?;
        let total_timeout = reload_protocol::validate_timeout_ms(timeout_ms)?;

        let idx = self
            .services
            .iter()
            .position(|s| !s.retired && s.manifest.name == name)
            .ok_or_else(|| format!("unknown or inactive supervised service {name:?}"))?;

        let services_dir = self
            .services_dir
            .clone()
            .ok_or_else(|| "supervisor services_dir not configured for live reload".to_string())?;

        // Snapshot prior working revision before touching the running process.
        let old_manifest = self.services[idx].manifest.clone();
        let old_create_req = self.services[idx].create_req.clone();

        // Re-read updated manifest & validate before stopping old instance.
        let new_manifest = system_services::load_enabled_manifest(&services_dir, name)
            .map_err(|e| format!("reload manifest {name:?}: {e}"))?;
        let new_create_req =
            self.build_reload_create_request(&old_manifest, &old_create_req, &new_manifest, idx)?;

        // Disable admin socket kevent during nested kqueue waits to prevent
        // busy-spinning while a second client connects.
        self.set_admin_events_enabled(false);
        self.in_reload = true;
        let res = self.execute_reload(
            idx,
            name,
            total_timeout,
            old_manifest,
            old_create_req,
            new_manifest,
            new_create_req,
        );
        self.in_reload = false;
        self.launch_ready();
        self.set_admin_events_enabled(true);
        self.release_client();
        res
    }

    fn build_reload_create_request(
        &self,
        old_manifest: &ServiceManifest,
        old_create_req: &CreateJailRequest,
        new_manifest: &ServiceManifest,
        idx: usize,
    ) -> Result<CreateJailRequest, String> {
        if new_manifest.exec.is_none() {
            return Err(format!(
                "service {0:?} updated manifest has no [exec] block",
                new_manifest.name
            ));
        }
        let old_sockets: Vec<&str> = old_manifest
            .sockets
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        let new_sockets: Vec<&str> = new_manifest
            .sockets
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        if old_sockets != new_sockets {
            return Err(format!(
                "service {:?}: [[sockets]] changed across reload; full service restart required",
                new_manifest.name
            ));
        }

        let mut req = new_manifest
            .to_create_request()
            .map_err(|e| format!("build CreateJailRequest: {e}"))?;
        if self.services[idx].listeners.is_empty() {
            if let Some(e) = &mut req.exec {
                e.listen.clear();
            }
        }

        if !new_manifest.volumes.is_empty() {
            if let Some(vsock) = &self.volumes_socket {
                let mut vclient = crate::volumes_client::Client::connect(vsock).ok();
                let (vmounts, _) = system_services::resolve_volumes(new_manifest, &mut vclient)?;
                req.mounts.extend(vmounts);
            } else {
                let has_persistent = new_manifest
                    .volumes
                    .iter()
                    .any(|v| v.kind == ManifestVolumeKind::Persistent);
                if !has_persistent {
                    let (vmounts, _) = system_services::resolve_volumes(new_manifest, &mut None)?;
                    req.mounts.extend(vmounts);
                } else {
                    for v in &new_manifest.volumes {
                        match v.kind {
                            ManifestVolumeKind::Tmpfs => {
                                let tmp = ServiceManifest {
                                    volumes: vec![v.clone()],
                                    ..new_manifest.clone()
                                };
                                let (vmounts, _) =
                                    system_services::resolve_volumes(&tmp, &mut None)?;
                                req.mounts.extend(vmounts);
                            }
                            ManifestVolumeKind::Persistent => {
                                let reused = old_create_req.mounts.iter().find(|m| {
                                    m.dest == v.mount_at
                                        && m.kind == jaild::protocol::MountKind::RwNullfs
                                });
                                if let Some(m) = reused {
                                    req.mounts.push(m.clone());
                                } else {
                                    return Err(format!(
                                        "volume {:?}: persistent volume allocator unavailable for new volume",
                                        v.name
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }

        req.mounts
            .extend(system_services::capability_mounts(new_manifest));
        Ok(req)
    }

    fn restore_snapshot(
        &mut self,
        idx: usize,
        old_manifest: ServiceManifest,
        old_create_req: CreateJailRequest,
    ) {
        let s = &mut self.services[idx];
        s.manifest = old_manifest;
        s.create_req = old_create_req;
        s.ready_rd = None;
        s.ready_deadline = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_reload(
        &mut self,
        idx: usize,
        name: &str,
        total_timeout: Duration,
        old_manifest: ServiceManifest,
        old_create_req: CreateJailRequest,
        new_manifest: ServiceManifest,
        new_create_req: CreateJailRequest,
    ) -> Result<ReloadOutcome, String> {
        let overall_deadline = Instant::now() + total_timeout;
        let stop_grace = total_timeout
            .div_f64(2.0)
            .clamp(Duration::from_millis(200), Duration::from_secs(5));
        let stop_deadline = (Instant::now() + stop_grace).min(overall_deadline);

        info!("reload_service({name}): stopping old instance gracefully");
        self.stop_instance_gracefully(idx, stop_deadline)?;
        self.cleanup_stopped_instance(idx, &old_create_req);

        // Borrow the exact pre-bound listening fds without moving or closing them.
        let listeners = std::mem::take(&mut self.services[idx].listeners);
        let spawn_res = self.spawn_instance(&new_manifest, &new_create_req, &listeners);
        self.services[idx].listeners = listeners;

        let failure_reason = match spawn_res {
            Ok((fd, pid, rd)) => {
                if let Err(e) = self.register_instance_exit(idx, fd, pid) {
                    let _ = ffi::close_fd(fd);
                    self.restore_snapshot(idx, old_manifest.clone(), old_create_req.clone());
                    format!("register exit watcher: {e}")
                } else {
                    {
                        let s = &mut self.services[idx];
                        s.manifest = new_manifest.clone();
                        s.create_req = new_create_req.clone();
                        s.procdesc_fd = fd;
                        s.pid = pid;
                        s.alive = true;
                        s.launched_at = Instant::now();
                        s.burst_pause_until = None;
                        s.ready_rd = None;
                        s.ready_deadline = None;
                        s.watchdog_missed = 0;
                        s.watchdog_next = (s.manifest.supervision.watchdog_interval_secs > 0
                            && s.manifest.supervision.watchdog_socket.is_some())
                        .then(|| {
                            Instant::now()
                                + Duration::from_secs(s.manifest.supervision.watchdog_interval_secs)
                        });
                    }
                    match self.wait_replacement_ready(idx, rd, overall_deadline) {
                        Ok(()) => {
                            let budget =
                                self.services[idx].manifest.supervision.failure_budget_secs as f64;
                            self.services[idx].failure_budget_remaining = budget;
                            info!("reload_service({name}): replacement pid={pid} ready");
                            return Ok(ReloadOutcome {
                                name: name.to_string(),
                                rolled_back: false,
                                pid: Some(pid),
                                reason: None,
                            });
                        }
                        Err(reason) => {
                            warn!("reload_service({name}): replacement failed ({reason}); initiating rollback");
                            if self.services[idx].alive {
                                let kill_deadline = Instant::now() + Duration::from_millis(400);
                                if let Err(stop_err) =
                                    self.stop_instance_gracefully(idx, kill_deadline)
                                {
                                    self.restore_snapshot(idx, old_manifest, old_create_req);
                                    return Err(format!(
                                        "reload failed ({reason}); replacement failed to stop before rollback ({stop_err})"
                                    ));
                                }
                            }
                            self.cleanup_stopped_instance(idx, &new_create_req);
                            reason
                        }
                    }
                }
            }
            Err(e) => {
                warn!("reload_service({name}): launch replacement failed ({e}); initiating rollback");
                e
            }
        };

        // Automatic rollback to previous working manifest + request while
        // keeping `self.services[idx].listeners` open.
        let listeners = std::mem::take(&mut self.services[idx].listeners);
        let rb_spawn = self.spawn_instance(&old_manifest, &old_create_req, &listeners);
        self.services[idx].listeners = listeners;

        let (rb_fd, rb_pid, rb_rd) = match rb_spawn {
            Ok(v) => v,
            Err(e) => {
                self.restore_snapshot(idx, old_manifest, old_create_req);
                return Err(format!(
                    "reload failed ({failure_reason}); rollback launch failed ({e})"
                ));
            }
        };
        if let Err(e) = self.register_instance_exit(idx, rb_fd, rb_pid) {
            let _ = ffi::close_fd(rb_fd);
            self.restore_snapshot(idx, old_manifest, old_create_req);
            return Err(format!(
                "reload failed ({failure_reason}); rollback exit watcher failed ({e})"
            ));
        }
        {
            let s = &mut self.services[idx];
            s.manifest = old_manifest.clone();
            s.create_req = old_create_req.clone();
            s.procdesc_fd = rb_fd;
            s.pid = rb_pid;
            s.alive = true;
            s.launched_at = Instant::now();
            s.burst_pause_until = None;
            s.ready_rd = None;
            s.ready_deadline = None;
            s.failure_budget_remaining = s.manifest.supervision.failure_budget_secs as f64;
            s.watchdog_missed = 0;
            s.watchdog_next = (s.manifest.supervision.watchdog_interval_secs > 0
                && s.manifest.supervision.watchdog_socket.is_some())
            .then(|| {
                Instant::now() + Duration::from_secs(s.manifest.supervision.watchdog_interval_secs)
            });
        }
        let rb_deadline = Instant::now() + total_timeout.max(Duration::from_secs(2));
        if let Err(rb_err) = self.wait_replacement_ready(idx, rb_rd, rb_deadline) {
            if self.services[idx].alive {
                if let Err(stop_err) =
                    self.stop_instance_gracefully(idx, Instant::now() + Duration::from_millis(400))
                {
                    self.restore_snapshot(idx, old_manifest, old_create_req);
                    return Err(format!(
                        "reload failed ({failure_reason}); rollback failed ({rb_err}); rollback stop failed ({stop_err})"
                    ));
                }
            }
            self.cleanup_stopped_instance(idx, &old_create_req);
            self.restore_snapshot(idx, old_manifest, old_create_req);
            return Err(format!(
                "reload failed ({failure_reason}); rollback failed ({rb_err})"
            ));
        }

        info!("reload_service({name}): rolled back cleanly to prior revision pid={rb_pid}");
        Ok(ReloadOutcome {
            name: name.to_string(),
            rolled_back: true,
            pid: Some(rb_pid),
            reason: Some(failure_reason),
        })
    }

    fn signal_instance(&self, idx: usize, sig: i32) -> io::Result<()> {
        let s = &self.services[idx];
        #[cfg(test)]
        if self.test_spawner.is_some() {
            return ffi::kill_pid(s.pid, sig);
        }
        ffi::pdkill(s.procdesc_fd, sig)
    }

    fn stop_instance_gracefully(&mut self, idx: usize, stop_deadline: Instant) -> Result<(), String> {
        self.services[idx].ready_rd = None;
        self.services[idx].ready_deadline = None;
        if !self.services[idx].alive {
            return Ok(());
        }

        match self.signal_instance(idx, libc::SIGTERM) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                #[cfg(test)]
                if self.test_spawner.is_some() {
                    if !matches!(ffi::waitpid_nohang(self.services[idx].pid), Ok(None)) {
                        self.services[idx].alive = false;
                        return Ok(());
                    }
                }
            }
            Err(e) => warn!(
                "{}: SIGTERM failed during reload: {e}",
                self.services[idx].manifest.name
            ),
        }

        if self.wait_target_exit(idx, stop_deadline)? {
            return Ok(());
        }

        warn!(
            "{}: did not exit within SIGTERM grace; sending SIGKILL",
            self.services[idx].manifest.name
        );
        match self.signal_instance(idx, libc::SIGKILL) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                #[cfg(test)]
                if self.test_spawner.is_some() {
                    if !matches!(ffi::waitpid_nohang(self.services[idx].pid), Ok(None)) {
                        self.services[idx].alive = false;
                        return Ok(());
                    }
                }
            }
            Err(e) => {
                return Err(format!("SIGKILL failed: {e}"));
            }
        }
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        if self.wait_target_exit(idx, kill_deadline)? {
            Ok(())
        } else {
            Err("service failed to exit after SIGKILL".into())
        }
    }

    fn wait_target_exit(&mut self, target_idx: usize, deadline: Instant) -> Result<bool, String> {
        while self.services[target_idx].alive {
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            let evs = match self.poll_events(Some(wait)) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("kqueue wait for exit: {e}")),
            };
            for ev in evs {
                self.dispatch_nested_event(ev, target_idx);
            }
        }
        Ok(true)
    }

    fn wait_replacement_ready(
        &mut self,
        target_idx: usize,
        rd: Option<OwnedFd>,
        deadline: Instant,
    ) -> Result<(), String> {
        match rd {
            Some(rd) => {
                ffi::register_read(self.kq, rd.as_raw_fd(), target_idx)
                    .map_err(|e| format!("register readiness pipe: {e}"))?;
                self.services[target_idx].ready_rd = Some(rd);
                loop {
                    if !self.services[target_idx].alive {
                        self.services[target_idx].ready_rd = None;
                        return Err("service exited before reporting READY".into());
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        self.services[target_idx].ready_rd = None;
                        return Err("timed out waiting for READY".into());
                    }
                    let wait = (deadline - now).min(Duration::from_millis(100));
                    let evs = match self.poll_events(Some(wait)) {
                        Ok(e) => e,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            self.services[target_idx].ready_rd = None;
                            return Err(format!("kqueue wait for READY: {e}"));
                        }
                    };
                    let mut outcome: Option<Result<(), String>> = None;
                    for ev in evs {
                        if ev.udata == target_idx && ev.filter == READ_FILTER {
                            match self.handle_ready_event(target_idx) {
                                Some(true) => {
                                    outcome = Some(Ok(()));
                                }
                                Some(false) => {
                                    if outcome.is_none() {
                                        outcome = Some(Err(
                                            "readiness pipe closed before READY".into(),
                                        ));
                                    }
                                }
                                None => {}
                            }
                        } else {
                            self.dispatch_nested_event(ev, target_idx);
                        }
                    }
                    match outcome {
                        Some(Ok(())) => return Ok(()),
                        Some(Err(err)) => {
                            if !self.services[target_idx].alive {
                                return Err("service exited before reporting READY".into());
                            }
                            let _ = self.wait_target_exit(
                                target_idx,
                                (Instant::now() + Duration::from_millis(150)).min(deadline),
                            );
                            return Err(err);
                        }
                        None => {}
                    }
                }
            }
            None => {
                let health_deadline = (Instant::now() + Duration::from_millis(200)).min(deadline);
                while Instant::now() < health_deadline {
                    if !self.services[target_idx].alive {
                        return Err("service exited immediately after launch".into());
                    }
                    let wait = (health_deadline - Instant::now()).min(Duration::from_millis(50));
                    let evs = match self.poll_events(Some(wait)) {
                        Ok(e) => e,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(format!("kqueue wait for health: {e}")),
                    };
                    for ev in evs {
                        self.dispatch_nested_event(ev, target_idx);
                    }
                }
                if !self.services[target_idx].alive {
                    return Err("service exited during startup health check".into());
                }
                Ok(())
            }
        }
    }

    /// Dispatch kqueue events while waiting inside `reload_service`.
    /// For `target_idx`, marks `alive = false` without running auto-restart/retire;
    /// for all other services, dispatches normally.
    fn dispatch_nested_event(&mut self, ev: ffi::KqEvent, target_idx: usize) {
        if ev.udata == ADMIN_LISTENER_UDATA {
            return;
        }
        if ev.filter == READ_FILTER {
            if ev.udata < self.services.len()
                && ev.udata != target_idx
                && !self.services[ev.udata].retired
            {
                self.handle_ready_event(ev.udata);
            }
            return;
        }
        if ev.fflags & libc::NOTE_EXIT == 0 {
            return;
        }
        let idx = ev.udata;
        if idx == target_idx {
            self.services[idx].alive = false;
            #[cfg(test)]
            if self.test_spawner.is_some() {
                let _ = ffi::waitpid_nohang(self.services[idx].pid);
            }
            return;
        }
        if idx < self.services.len() && !self.services[idx].retired {
            self.handle_exit(idx, ev.data as i32);
        }
    }

    fn cleanup_stopped_instance(&mut self, idx: usize, create_req: &CreateJailRequest) {
        let pdfd = self.services[idx].procdesc_fd;
        self.services[idx].procdesc_fd = -1;
        #[cfg(test)]
        if self.test_spawner.is_some() {
            let pid = self.services[idx].pid;
            let _ = ffi::waitpid_nohang(pid);
            self.services[idx].pid = -1;
            self.services[idx].alive = false;
            return;
        }
        let _ = ffi::close_fd(pdfd);
        self.services[idx].pid = -1;
        self.services[idx].alive = false;

        let name = create_req.name.clone();
        let cleanup_req = Request::RemoveJail {
            jid: None,
            name: Some(name.clone()),
        };
        if let Ok(c) = self.ensure_client() {
            let _ = c.send(&cleanup_req);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        for m in &create_req.mounts {
            loop {
                match host_mount::unmount_jail_dest(&create_req.path, &m.dest) {
                    Ok(()) => break,
                    Err(e)
                        if e.raw_os_error() == Some(libc::EBUSY) && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        warn!("{name}: reload unmount {:?} {}: {e}", m.kind, m.dest);
                        break;
                    }
                }
            }
        }
    }

    fn graceful_shutdown(&mut self) {
        let live_indices: Vec<usize> = (0..self.services.len())
            .filter(|&i| !self.services[i].retired)
            .collect();

        for &idx in &live_indices {
            info!(
                "supervisor: shutting down {}",
                self.services[idx].manifest.name
            );
            let pdfd = self.services[idx].procdesc_fd;
            if pdfd >= 0 {
                let _ = ffi::close_fd(pdfd);
                self.services[idx].procdesc_fd = -1;
            }
            #[cfg(test)]
            if self.test_spawner.is_some() && self.services[idx].alive {
                let _ = ffi::kill_pid(self.services[idx].pid, libc::SIGKILL);
                let _ = ffi::waitpid_nohang(self.services[idx].pid);
            }
            self.services[idx].alive = false;
        }

        if !self.is_test_mode() {
            let deadline = Instant::now() + Duration::from_secs(2);
            for idx in live_indices {
                let name = self.services[idx].manifest.name.clone();
                let jail_path = self.services[idx].create_req.path.clone();
                let mounts = self.services[idx].create_req.mounts.clone();
                for m in &mounts {
                    loop {
                        match host_mount::unmount_jail_dest(&jail_path, &m.dest) {
                            Ok(()) => break,
                            Err(e)
                                if e.raw_os_error() == Some(libc::EBUSY)
                                    && Instant::now() < deadline =>
                            {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            Err(e) => {
                                warn!("{}: shutdown unmount {:?} {}: {e}", name, m.kind, m.dest);
                                break;
                            }
                        }
                    }
                }

                let req = Request::RemoveJail {
                    jid: None,
                    name: Some(name.clone()),
                };
                match self.ensure_client() {
                    Ok(c) => match c.send(&req) {
                        Ok(_) => {}
                        Err(e) => warn!("{}: shutdown RemoveJail rpc: {e}", name),
                    },
                    Err(e) => warn!("{}: shutdown reconnect to jaild: {e}", name),
                }

                self.services[idx].retired = true;
            }
        } else {
            for idx in live_indices {
                self.services[idx].retired = true;
            }
        }
        if let Some(p) = self.admin_socket_path.take() {
            let _ = std::fs::remove_file(p);
        }
        self.admin_listener = None;
        info!("supervisor: graceful shutdown complete");
    }

    fn handle_exit(&mut self, idx: usize, exit_status: i32) {
        let now = Instant::now();
        let (lifetime, svc_name, procdesc_fd) = {
            let svc = &mut self.services[idx];
            let lifetime = now.duration_since(svc.launched_at);
            info!(
                "{}: pid={} exited after {:.2}s (status={exit_status})",
                svc.manifest.name,
                svc.pid,
                lifetime.as_secs_f64()
            );
            let pdfd = svc.procdesc_fd;
            svc.procdesc_fd = -1;
            svc.alive = false;
            (lifetime, svc.manifest.name.clone(), pdfd)
        };
        let _ = ffi::close_fd(procdesc_fd);
        #[cfg(test)]
        if self.test_spawner.is_some() {
            let _ = ffi::waitpid_nohang(self.services[idx].pid);
        }

        if !self.is_test_mode() {
            let cleanup_req = Request::RemoveJail {
                jid: None,
                name: Some(svc_name.clone()),
            };
            let send_result = match self.ensure_client() {
                Ok(c) => c.send(&cleanup_req),
                Err(e) => {
                    warn!("{}: cleanup reconnect to jaild: {e}", svc_name);
                    return;
                }
            };
            match send_result {
                Ok((Response::Ok, _)) => {}
                Ok((other, _)) => {
                    warn!(
                        "{}: post-exit cleanup unexpected response: {other:?}",
                        svc_name
                    );
                }
                Err(e) => {
                    warn!("{}: post-exit cleanup rpc error: {e}", svc_name);
                }
            }

            let svc = &self.services[idx];
            for m in &svc.create_req.mounts {
                if let Err(e) = host_mount::unmount_jail_dest(&svc.create_req.path, &m.dest) {
                    warn!(
                        "{}: post-exit unmount {:?} {}: {e}",
                        svc.manifest.name, m.kind, m.dest
                    );
                }
            }
        }
        let svc = &mut self.services[idx];

        let min_lifetime =
            Duration::from_secs(svc.manifest.supervision.min_lifetime_for_success_secs);
        let budget_max = svc.manifest.supervision.failure_budget_secs as f64;
        if lifetime >= min_lifetime {
            if svc.failure_budget_remaining < budget_max {
                debug!(
                    "{}: survived {:.2}s ≥ min_lifetime ({:.2}s); refilling budget {:.2} → {:.2}",
                    svc.manifest.name,
                    lifetime.as_secs_f64(),
                    min_lifetime.as_secs_f64(),
                    svc.failure_budget_remaining,
                    budget_max
                );
            }
            svc.failure_budget_remaining = budget_max;
        } else {
            let deficit = min_lifetime.as_secs_f64() - lifetime.as_secs_f64();
            svc.failure_budget_remaining -= deficit;
            warn!(
                "{}: fast-fail (alive {:.2}s, deficit {:.2}s, budget {:.2}/{:.2}s left)",
                svc.manifest.name,
                lifetime.as_secs_f64(),
                deficit,
                svc.failure_budget_remaining.max(0.0),
                budget_max
            );
        }

        let policy = svc.manifest.supervision.restart;
        let ok = exit_status == 0;
        let want_restart = match policy {
            RestartPolicy::Always => true,
            RestartPolicy::OnFailure => !ok,
            RestartPolicy::Never => false,
        };
        if !want_restart {
            info!(
                "{}: not restarting (policy={policy:?}, status={exit_status})",
                svc.manifest.name
            );
            self.retire(idx);
            return;
        }

        if budget_max > 0.0 && svc.failure_budget_remaining <= 0.0 {
            error!(
                "{}: PERMANENTLY FAILED — failure budget exhausted ({:.2}s of \
                 {:.2}s consumed across fast-failures); not restarting.",
                svc.manifest.name,
                budget_max - svc.failure_budget_remaining,
                budget_max
            );
            self.retire(idx);
            return;
        }

        let s = &mut self.services[idx];
        s.recent_restarts.push_back(now);
        let one_min_ago = now - Duration::from_secs(60);
        while s
            .recent_restarts
            .front()
            .map(|t| *t < one_min_ago)
            .unwrap_or(false)
        {
            s.recent_restarts.pop_front();
        }
        if s.recent_restarts.len() as u32 > s.manifest.supervision.max_restarts_per_minute {
            let until = now + Duration::from_secs(s.manifest.supervision.cooldown_after_burst_secs);
            s.burst_pause_until = Some(until);
            warn!(
                "{}: hit restart-burst cap ({} in last 60s); pausing restarts for {}s",
                s.manifest.name,
                s.recent_restarts.len(),
                s.manifest.supervision.cooldown_after_burst_secs
            );
        }
    }

    fn retire(&mut self, idx: usize) {
        self.services[idx].retired = true;
        self.services[idx].alive = false;
        self.services[idx].ready_rd = None;
        self.services[idx].ready_deadline = None;
        let name = self.services[idx].manifest.name.clone();
        self.fail(&name, "stopped for good (see its exits above)");
    }

    fn process_pending_restarts(&mut self) {
        let now = Instant::now();
        let mut to_relaunch: Vec<usize> = Vec::new();
        for (i, s) in self.services.iter().enumerate() {
            if s.retired || s.alive {
                continue;
            }
            if let Some(deadline) = s.burst_pause_until {
                if now < deadline {
                    continue;
                }
            }
            to_relaunch.push(i);
        }
        for i in to_relaunch {
            self.relaunch(i);
        }
    }

    fn relaunch(&mut self, idx: usize) {
        let s = &self.services[idx];
        let after = Duration::from_secs(s.manifest.supervision.restart_after_secs);
        let name = s.manifest.name.clone();
        if after > Duration::ZERO {
            std::thread::sleep(after);
        }
        let req = match s.manifest.relaunch_request(&s.create_req) {
            Ok(request) => request,
            Err(e) => {
                error!("{name}: restart refused: {e}");
                self.services[idx].listeners.clear();
                self.retire(idx);
                return;
            }
        };
        info!("{}: restarting", name);

        let manifest_snapshot = self.services[idx].manifest.clone();
        let listeners = std::mem::take(&mut self.services[idx].listeners);
        let spawn_result = self.spawn_instance(&manifest_snapshot, &req, &listeners);
        self.services[idx].listeners = listeners;
        match spawn_result {
            Ok((fd, pid, rd)) => {
                if let Err(e) = self.register_instance_exit(idx, fd, pid) {
                    error!("{}: re-register kevent: {e}", name);
                    let _ = ffi::close_fd(fd);
                    self.retire(idx);
                    return;
                }
                let s = &mut self.services[idx];
                s.procdesc_fd = fd;
                s.pid = pid;
                s.alive = true;
                s.launched_at = Instant::now();
                s.burst_pause_until = None;
                s.watchdog_missed = 0;
                s.watchdog_next = (s.manifest.supervision.watchdog_interval_secs > 0
                    && s.manifest.supervision.watchdog_socket.is_some())
                .then(|| {
                    Instant::now()
                        + Duration::from_secs(s.manifest.supervision.watchdog_interval_secs)
                });
                if let Some(rd) = rd {
                    if ffi::register_read(self.kq, rd.as_raw_fd(), idx).is_ok() {
                        self.services[idx].ready_rd = Some(rd);
                    }
                }
            }
            Err(e) => {
                error!("{}: relaunch failed: {e}", name);
                self.services[idx].alive = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_services::{ManifestExec, ManifestNetwork, RestartPolicy};

    fn never_restart_manifest() -> ServiceManifest {
        ServiceManifest {
            app_id: None,
            enabled: true,
            name: "atrium-test".into(),
            path: "/".into(),
            children_max: 0,
            devfs_ruleset: 0,
            mounts: vec![],
            volumes: vec![],
            network: ManifestNetwork::Disable,
            allow_mlock: false,
            allow_tessera_keys: false,
            allow_tessera_backup: false,
            exec: Some(ManifestExec {
                path: "/usr/local/bin/atrium-jaild".into(),
                argv: vec!["atrium-jaild".into()],
                uid: 1001,
                gid: 1001,
                env: vec![],
                person_option: None,
            }),
            sockets: vec![],
            after: vec![],
            class: Default::default(),
            ready: None,
            supervision: crate::system_services::Supervision {
                restart: RestartPolicy::Never,
                ..Default::default()
            },
            capabilities: crate::system_services::Capabilities::default(),
        }
    }

    #[test]
    fn restart_policy_decisions() {
        let mut m = never_restart_manifest();

        let want = match m.supervision.restart {
            RestartPolicy::Never => false,
            _ => panic!(),
        };
        assert!(!want);

        m.supervision.restart = RestartPolicy::OnFailure;
        let exit_status = 0i32;
        let want = match m.supervision.restart {
            RestartPolicy::OnFailure => exit_status != 0,
            _ => panic!(),
        };
        assert!(!want);

        let exit_status = 1i32;
        let want = match m.supervision.restart {
            RestartPolicy::OnFailure => exit_status != 0,
            _ => panic!(),
        };
        assert!(want);

        m.supervision.restart = RestartPolicy::Always;
        let want = match m.supervision.restart {
            RestartPolicy::Always => true,
            _ => panic!(),
        };
        assert!(want);
    }
}

#[cfg(test)]
mod reload_tests {
    #![allow(unsafe_code)]
    use super::*;
    use crate::listeners;
    use crate::reload_protocol::{
        self, MAX_FRAME_BYTES, PROTO_VERSION, Request as AdminRequest, Response as AdminResponse,
    };
    use crate::system_services::{ManifestExec, ManifestNetwork, ManifestReady, ManifestSocket, RestartPolicy};
    use std::io::{BufRead, Write};
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    const ROLE_ENV: &str = "PORTCULLISD_RELOAD_TEST_ROLE";
    const STOP_MARKER_ENV: &str = "PORTCULLISD_RELOAD_STOP_MARKER";

    static CHILD_STOP: AtomicBool = AtomicBool::new(false);

    extern "C" fn child_sigterm(_sig: libc::c_int) {
        CHILD_STOP.store(true, Ordering::SeqCst);
    }

    fn current_uid() -> u32 {
        // SAFETY: getuid() is always safe.
        unsafe { libc::getuid() }
    }

    #[test]
    fn reload_test_child_entrypoint() {
        let Ok(role) = std::env::var(ROLE_ENV) else {
            return;
        };
        let stop_marker = std::env::var_os(STOP_MARKER_ENV).map(PathBuf::from);
        let listen_fds: usize = std::env::var("ATRIUM_LISTEN_FDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let ready_fd: Option<i32> = std::env::var("ATRIUM_READY_FD")
            .ok()
            .and_then(|v| v.parse().ok());

        if role == "crash" {
            std::process::exit(1);
        }

        if role == "hang" {
            // Ignore SIGTERM and never write READY so timeout + SIGKILL + rollback fire.
            // SAFETY: SIG_IGN is async-signal-safe.
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            }
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }

        // SAFETY: `child_sigterm` sets an AtomicBool only.
        unsafe {
            libc::signal(libc::SIGTERM, child_sigterm as *const () as libc::sighandler_t);
        }

        assert!(listen_fds >= 1, "expected inherited listener fd");
        // SAFETY: fd 3 was explicitly placed at 3 for this child by the spawner.
        let listener = unsafe { UnixListener::from_raw_fd(3) };
        let _ = listener.set_nonblocking(true);

        if let Some(rfd) = ready_fd {
            // SAFETY: `rfd` was explicitly placed at `ATRIUM_READY_FD` for this child.
            let mut pipe_w = unsafe { std::fs::File::from_raw_fd(rfd) };
            let _ = pipe_w.write_all(b"READY\n");
            let _ = pipe_w.flush();
        }

        while !CHILD_STOP.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let _ = conn.set_nonblocking(false);
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut br = BufReader::new(conn.try_clone().unwrap());
                    let mut line = String::new();
                    if br.read_line(&mut line).is_ok() && !line.is_empty() {
                        let reply = format!("{role}:{}", line);
                        let _ = conn.write_all(reply.as_bytes());
                        let _ = conn.flush();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }

        if let Some(marker) = stop_marker {
            let _ = std::fs::write(&marker, b"stopping");
        }
        // Hold briefly after stopping accept so queued connects pile in the backlog
        // while old instance exits and replacement starts.
        std::thread::sleep(Duration::from_millis(120));
        std::process::exit(0);
    }

    fn spawn_child_runtime(stop_marker: Option<PathBuf>) -> TestSpawner {
        let exe = std::env::current_exe().expect("current_exe");
        Box::new(move |manifest, req, listeners, ready_wr| {
            let exec = req
                .exec
                .as_ref()
                .ok_or_else(|| "missing exec".to_string())?;
            let role = exec
                .env
                .iter()
                .find(|p| p.key == "TEST_ROLE")
                .map(|p| p.value.clone())
                .unwrap_or_else(|| "v1".into());
            let listener_raws: Vec<i32> = listeners.iter().map(|f| f.as_raw_fd()).collect();
            let ready_raw = ready_wr.map(|f| f.as_raw_fd());

            let mut cmd = Command::new(&exe);
            cmd.arg("--exact")
                .arg("supervisor::reload_tests::reload_test_child_entrypoint")
                .env(ROLE_ENV, &role)
                .env("ATRIUM_LISTEN_FDS", listener_raws.len().to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if !exec.listen.is_empty() {
                cmd.env("ATRIUM_LISTEN_PATHS", exec.listen.join(":"));
            }
            if ready_raw.is_some() {
                cmd.env("ATRIUM_READY_FD", (3 + listener_raws.len()).to_string());
            }
            if let Some(m) = &stop_marker {
                if role == "v1" {
                    cmd.env(STOP_MARKER_ENV, m);
                }
            }
            let _ = manifest;

            // SAFETY: pre_exec runs between fork and exec; only async-signal-safe
            // fcntl/dup2/close calls are executed.
            unsafe {
                cmd.pre_exec(move || {
                    let mut staged = Vec::with_capacity(listener_raws.len() + 1);
                    for &src in &listener_raws {
                        let tmp = libc::fcntl(src, libc::F_DUPFD_CLOEXEC, 32);
                        if tmp < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        staged.push(tmp);
                    }
                    if let Some(rsrc) = ready_raw {
                        let tmp = libc::fcntl(rsrc, libc::F_DUPFD_CLOEXEC, 32);
                        if tmp < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        staged.push(tmp);
                    }
                    for (i, tmp) in staged.into_iter().enumerate() {
                        let target = 3 + i as i32;
                        if libc::dup2(tmp, target) < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        let _ = libc::close(tmp);
                    }
                    Ok(())
                });
            }

            let child = cmd.spawn().map_err(|e| format!("spawn child: {e}"))?;
            let pid = child.id() as i32;
            std::mem::forget(child);
            Ok(pid)
        })
    }

    fn test_manifest(name: &str, jail_root: &Path, sock_path: &Path, role: &str, notify: bool) -> ServiceManifest {
        ServiceManifest {
            app_id: None,
            enabled: true,
            name: name.into(),
            path: jail_root.to_string_lossy().into_owned(),
            children_max: 0,
            devfs_ruleset: 0,
            mounts: vec![],
            volumes: vec![],
            network: ManifestNetwork::Disable,
            allow_mlock: false,
            allow_tessera_keys: false,
            allow_tessera_backup: false,
            exec: Some(ManifestExec {
                path: format!("/usr/local/bin/{name}"),
                argv: vec![name.into()],
                uid: current_uid(),
                gid: 0,
                env: vec![crate::system_services::ManifestEnv::Literal {
                    key: "TEST_ROLE".into(),
                    value: role.into(),
                }],
                person_option: None,
            }),
            sockets: vec![ManifestSocket {
                path: sock_path.to_string_lossy().into_owned(),
                owner: current_uid(),
                // SAFETY: `getgid()` has no preconditions and cannot fail.
                group: unsafe { libc::getgid() },
                mode: "0660".into(),
            }],
            after: vec![],
            class: Default::default(),
            ready: notify.then_some(ManifestReady {
                notify: true,
                timeout_secs: 5,
            }),
            supervision: crate::system_services::Supervision {
                restart: RestartPolicy::OnFailure,
                restart_after_secs: 0,
                ..Default::default()
            },
            capabilities: Default::default(),
        }
    }

    fn write_manifest_toml(dir: &Path, filename: &str, m: &ServiceManifest) {
        let s = toml::to_string(m).unwrap();
        std::fs::write(dir.join(filename), s).unwrap();
    }

    fn send_and_expect(sock: &Path, msg: &str) -> io::Result<String> {
        let mut s = UnixStream::connect(sock)?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(msg.as_bytes())?;
        s.flush()?;
        let mut br = BufReader::new(s);
        let mut out = String::new();
        br.read_line(&mut out)?;
        Ok(out)
    }

    #[test]
    fn zero_drop_reload_preserves_queued_connections_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let svc_dir = dir.path().join("services.d");
        let jail_root = dir.path().join("jail");
        std::fs::create_dir_all(&svc_dir).unwrap();
        std::fs::create_dir_all(&jail_root).unwrap();

        let svc_sock = dir.path().join("svc.sock");
        let admin_sock = dir.path().join("admin.sock");
        let stop_marker = dir.path().join("v1.stopping");

        let m1 = test_manifest("echo-svc", &jail_root, &svc_sock, "v1", true);
        write_manifest_toml(&svc_dir, "10-echo-svc.toml", &m1);
        let listen_fds = listeners::bind_all(&m1.sockets).unwrap();
        let orig_ino = std::fs::symlink_metadata(&svc_sock).unwrap().ino();
        let create_req = m1.to_create_request().unwrap();

        let mut sup = Supervisor::new_for_test(
            svc_dir.clone(),
            spawn_child_runtime(Some(stop_marker.clone())),
        )
        .unwrap();
        sup.bind_admin_socket(
            &admin_sock,
            AdminPolicy {
                allow_root: true,
                allowed_uids: vec![current_uid()],
            },
        )
        .unwrap();
        sup.start_session_service(Pending {
            manifest: m1,
            create_req,
            listeners: listen_fds,
        })
        .unwrap();

        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        let handle = std::thread::spawn(move || {
            let _ = sup.run_until(&stop_flag);
        });

        // Wait until v1 is serving.
        assert_eq!(send_and_expect(&svc_sock, "before\n").unwrap(), "v1:before\n");

        // Stage v2 manifest.
        let m2 = test_manifest("echo-svc", &jail_root, &svc_sock, "v2", true);
        write_manifest_toml(&svc_dir, "10-echo-svc.toml", &m2);

        // Background probe continuously connects across the reload window to
        // verify ZERO ECONNREFUSED and ZERO dropped connections.
        let probing = Arc::new(AtomicBool::new(true));
        let probing_flag = Arc::clone(&probing);
        let probe_sock = svc_sock.clone();
        let probe_thread = std::thread::spawn(move || {
            let mut saw_v2 = false;
            let mut count = 0usize;
            while probing_flag.load(Ordering::SeqCst) {
                let mut s = UnixStream::connect(&probe_sock)
                    .expect("connect during reload must never fail with ECONNREFUSED");
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                s.write_all(b"probe\n").unwrap();
                s.flush().unwrap();
                let mut br = BufReader::new(s);
                let mut resp = String::new();
                br.read_line(&mut resp).unwrap();
                assert!(
                    resp == "v1:probe\n" || resp == "v2:probe\n",
                    "unexpected probe reply: {resp:?}"
                );
                if resp == "v2:probe\n" {
                    saw_v2 = true;
                }
                count += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            (count, saw_v2)
        });

        // Wait for v1 to receive SIGTERM and stop accepting, then open a queued
        // connection in the kernel listen backlog while v1 exits and v2 starts.
        let svc_sock_q = svc_sock.clone();
        let marker_q = stop_marker.clone();
        let queued_thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !marker_q.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(marker_q.exists(), "v1 never reached stopping state");
            let mut s = UnixStream::connect(&svc_sock_q)
                .expect("queued connect during transition must succeed");
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(b"queued\n").unwrap();
            s.flush().unwrap();
            let mut br = BufReader::new(s);
            let mut resp = String::new();
            br.read_line(&mut resp).unwrap();
            resp
        });

        let outcome = reload_protocol::reload_service(&admin_sock, "echo-svc", 3000).unwrap();
        assert!(!outcome.rolled_back);
        assert_eq!(outcome.name, "echo-svc");
        assert!(outcome.pid.is_some());

        let queued_resp = queued_thread.join().unwrap();
        assert_eq!(queued_resp, "v2:queued\n");

        std::thread::sleep(Duration::from_millis(50));
        probing.store(false, Ordering::SeqCst);
        let (probe_count, saw_v2) = probe_thread.join().unwrap();
        assert!(probe_count >= 2 && saw_v2);

        assert_eq!(
            std::fs::symlink_metadata(&svc_sock).unwrap().ino(),
            orig_ino,
            "supervisor must keep the exact same socket inode"
        );
        assert_eq!(send_and_expect(&svc_sock, "after\n").unwrap(), "v2:after\n");

        stopping.store(true, Ordering::SeqCst);
        handle.join().unwrap();
    }

    #[test]
    fn failed_and_timed_out_reload_automatically_roll_back_on_same_socket() {
        let dir = tempfile::tempdir().unwrap();
        let svc_dir = dir.path().join("services.d");
        let jail_root = dir.path().join("jail");
        std::fs::create_dir_all(&svc_dir).unwrap();
        std::fs::create_dir_all(&jail_root).unwrap();

        let svc_sock = dir.path().join("svc.sock");
        let admin_sock = dir.path().join("admin.sock");

        let m1 = test_manifest("echo-svc", &jail_root, &svc_sock, "v1", true);
        write_manifest_toml(&svc_dir, "10-echo-svc.toml", &m1);
        let listen_fds = listeners::bind_all(&m1.sockets).unwrap();
        let orig_ino = std::fs::symlink_metadata(&svc_sock).unwrap().ino();
        let create_req = m1.to_create_request().unwrap();

        let mut sup = Supervisor::new_for_test(svc_dir.clone(), spawn_child_runtime(None)).unwrap();
        sup.bind_admin_socket(
            &admin_sock,
            AdminPolicy {
                allow_root: true,
                allowed_uids: vec![current_uid()],
            },
        )
        .unwrap();
        sup.start_session_service(Pending {
            manifest: m1,
            create_req,
            listeners: listen_fds,
        })
        .unwrap();

        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        let handle = std::thread::spawn(move || {
            let _ = sup.run_until(&stop_flag);
        });

        assert_eq!(send_and_expect(&svc_sock, "hello\n").unwrap(), "v1:hello\n");

        // 1. Corrupt manifest fails closed before stopping v1.
        std::fs::write(svc_dir.join("10-echo-svc.toml"), "not valid = = =").unwrap();
        let err = reload_protocol::reload_service(&admin_sock, "echo-svc", 2000).unwrap_err();
        assert!(err.to_string().contains("reload manifest"), "{err}");
        assert_eq!(send_and_expect(&svc_sock, "still-up\n").unwrap(), "v1:still-up\n");

        // 2. Broken new service exits immediately before READY -> auto-rollback to v1.
        let m_crash = test_manifest("echo-svc", &jail_root, &svc_sock, "crash", true);
        write_manifest_toml(&svc_dir, "10-echo-svc.toml", &m_crash);
        let outcome = reload_protocol::reload_service(&admin_sock, "echo-svc", 2000).unwrap();
        assert!(outcome.rolled_back, "crash must trigger rollback");
        assert!(outcome.reason.is_some());
        assert_eq!(
            std::fs::symlink_metadata(&svc_sock).unwrap().ino(),
            orig_ino
        );
        assert_eq!(
            send_and_expect(&svc_sock, "after-crash\n").unwrap(),
            "v1:after-crash\n"
        );

        // 3. Hung new service ignores SIGTERM & misses timeout -> SIGKILL + auto-rollback to v1.
        let m_hang = test_manifest("echo-svc", &jail_root, &svc_sock, "hang", true);
        write_manifest_toml(&svc_dir, "10-echo-svc.toml", &m_hang);
        let outcome = reload_protocol::reload_service(&admin_sock, "echo-svc", 600).unwrap();
        assert!(outcome.rolled_back, "timeout must trigger rollback");
        assert!(outcome.reason.as_deref().unwrap_or("").contains("timed out"));
        assert_eq!(
            std::fs::symlink_metadata(&svc_sock).unwrap().ino(),
            orig_ino
        );
        assert_eq!(
            send_and_expect(&svc_sock, "after-hang\n").unwrap(),
            "v1:after-hang\n"
        );

        stopping.store(true, Ordering::SeqCst);
        handle.join().unwrap();
    }

    #[test]
    fn reload_rejects_unauthorized_callers_and_invalid_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let svc_dir = dir.path().join("services.d");
        std::fs::create_dir_all(&svc_dir).unwrap();
        let admin_sock = dir.path().join("admin.sock");

        // First test: unauthorized peer uid (policy allows neither root nor current_uid).
        let mut sup = Supervisor::new_for_test(svc_dir.clone(), spawn_child_runtime(None)).unwrap();
        let denied_uid = current_uid().wrapping_add(100);
        sup.bind_admin_socket(
            &admin_sock,
            AdminPolicy {
                allow_root: false,
                allowed_uids: vec![denied_uid],
            },
        )
        .unwrap();

        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        let handle = std::thread::spawn(move || {
            let _ = sup.run_until(&stop_flag);
        });

        let err = reload_protocol::reload_service(&admin_sock, "echo-svc", 1000).unwrap_err();
        assert!(err.to_string().contains("permission denied"), "{err}");

        stopping.store(true, Ordering::SeqCst);
        handle.join().unwrap();

        // Second test: authorized caller sending bad inputs & oversized frames.
        let admin_sock2 = dir.path().join("admin2.sock");
        let mut sup2 = Supervisor::new_for_test(svc_dir, spawn_child_runtime(None)).unwrap();
        sup2.bind_admin_socket(
            &admin_sock2,
            AdminPolicy {
                allow_root: true,
                allowed_uids: vec![current_uid()],
            },
        )
        .unwrap();

        let stopping2 = Arc::new(AtomicBool::new(false));
        let stop_flag2 = Arc::clone(&stopping2);
        let handle2 = std::thread::spawn(move || {
            let _ = sup2.run_until(&stop_flag2);
        });

        // Helper for raw server-side validation bypass check.
        let raw_reload = |name: &str, timeout_ms: u64| -> AdminResponse {
            let mut s = UnixStream::connect(&admin_sock2).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            reload_protocol::write_request(&mut s, &AdminRequest::Hello {
                version: PROTO_VERSION,
            })
            .unwrap();
            let mut br = BufReader::new(s.try_clone().unwrap());
            assert!(matches!(
                reload_protocol::read_response(&mut br).unwrap(),
                AdminResponse::Hello { .. }
            ));
            reload_protocol::write_request(&mut s, &AdminRequest::ReloadService {
                name: name.into(),
                timeout_ms,
            })
            .unwrap();
            reload_protocol::read_response(&mut br).unwrap()
        };

        for bad_name in ["", ".", "..", "../etc/passwd", "a/b", "-bad", "a..b"] {
            assert!(
                matches!(raw_reload(bad_name, 1000), AdminResponse::Error { .. }),
                "server must reject invalid name {bad_name:?}"
            );
        }
        for bad_timeout in [0, 499, 30_001, 999_999] {
            assert!(
                matches!(raw_reload("echo-svc", bad_timeout), AdminResponse::Error { .. }),
                "server must reject out-of-range timeout {bad_timeout}"
            );
        }
        assert!(matches!(
            raw_reload("unknown-svc", 1000),
            AdminResponse::Error { .. }
        ));

        // Oversized frame must be rejected cleanly without breaking the server.
        {
            let mut s = UnixStream::connect(&admin_sock2).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            reload_protocol::write_request(&mut s, &AdminRequest::Hello {
                version: PROTO_VERSION,
            })
            .unwrap();
            let mut br = BufReader::new(s.try_clone().unwrap());
            let _ = reload_protocol::read_response(&mut br).unwrap();
            let junk = vec![b'x'; MAX_FRAME_BYTES + 128];
            let _ = s.write_all(&junk);
            let _ = s.write_all(b"\n");
            let resp = reload_protocol::read_response(&mut br).unwrap();
            assert!(matches!(resp, AdminResponse::Error { .. }));
        }

        // Server remains healthy after hostile inputs.
        assert!(reload_protocol::ping(&admin_sock2).is_ok());

        stopping2.store(true, Ordering::SeqCst);
        handle2.join().unwrap();
    }

    #[test]
    fn rollback_failure_preserves_old_manifest_in_service_state() {
        let dir = tempfile::tempdir().unwrap();
        let svc_dir = dir.path().join("services.d");
        let jail_root = dir.path().join("jail");
        std::fs::create_dir_all(&svc_dir).unwrap();
        std::fs::create_dir_all(&jail_root).unwrap();

        let svc_sock = dir.path().join("svc.sock");
        let m1 = test_manifest("echo-svc", &jail_root, &svc_sock, "v1", true);
        write_manifest_toml(&svc_dir, "10-echo-svc.toml", &m1);
        let listen_fds = listeners::bind_all(&m1.sockets).unwrap();
        let create_req = m1.to_create_request().unwrap();

        let mut base_spawner = spawn_child_runtime(None);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let spawner: TestSpawner = Box::new(move |manifest, req, listeners, ready_wr| {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            // Call 0: initial v1 launch (succeeds)
            // Call 1: broken v2 ("crash") launch (succeeds, then crashes)
            // Call 2: rollback v1 launch (fails transiently!)
            // Call 3: subsequent process_pending_restarts() launch (must use v1, not crash!)
            if n == 2 {
                return Err("injected rollback spawn failure".into());
            }
            base_spawner(manifest, req, listeners, ready_wr)
        });

        let mut sup = Supervisor::new_for_test(svc_dir.clone(), spawner).unwrap();
        sup.start_session_service(Pending {
            manifest: m1,
            create_req,
            listeners: listen_fds,
        })
        .unwrap();

        assert_eq!(send_and_expect(&svc_sock, "initial\n").unwrap(), "v1:initial\n");

        let m_crash = test_manifest("echo-svc", &jail_root, &svc_sock, "crash", true);
        write_manifest_toml(&svc_dir, "10-echo-svc.toml", &m_crash);

        let err = sup.reload_service("echo-svc", 1500).unwrap_err();
        assert!(err.contains("rollback launch failed"), "{err}");

        // Must have restored `old_manifest` ("v1") into ServiceState, NOT left "crash"!
        let role_env = sup.services[0]
            .create_req
            .exec
            .as_ref()
            .unwrap()
            .env
            .iter()
            .find(|p| p.key == "TEST_ROLE")
            .unwrap()
            .value
            .clone();
        assert_eq!(role_env, "v1");

        // Next supervisor restart tick must relaunch "v1" on the same socket.
        sup.process_pending_restarts();
        assert_eq!(send_and_expect(&svc_sock, "recovered\n").unwrap(), "v1:recovered\n");
        sup.graceful_shutdown();
    }
}
