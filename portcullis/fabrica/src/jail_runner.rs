//! Phase 2 on-device FreeBSD `jaild` execution runner (`FreeBsdJailRunner`).
//!
//! Speaks `jaild`'s exact length-prefixed JSON wire protocol
//! (`portcullis/jaild/src/protocol.rs`) over a Unix domain socket
//! (`--jaild-socket`, default `/var/run/atrium/jaild.sock`) using
//! `atrium-fdpass` for `SCM_RIGHTS` descriptor passing (`exec.stdio` pipes and
//! returned `procdesc` fd).
//!
//! Security & lifecycle invariants (aligned with `etc/jaild.policy.toml`
//! `[build_jails]`):
//! - Jail name: `system-fabrica-<build-id>` (`[a-z0-9-]`, len <= 64).
//! - Unprivileged build account: UID/GID `65058` (`_fabrica`), zero extra groups.
//! - Network: `NetworkConfig::Isolated` (`vnet = new`, empty stack, zero interfaces).
//! - Syscall filter: `syscall_profile = "develop"`, `devfs_ruleset = 22`.
//! - Mandatory `rctl` bounds: `{ memoryuse_mb, pcpu }` (plus policy-enforced
//!   `maxproc` and per-process `wallclock` in `jaild`).
//! - Mounts: read-only `ro_nullfs` (`noexec = true`) for staged `src`/`vendor`,
//!   read-only `ro_nullfs` for signed toolchain layers `/var/lib/atrium/layers/<name>@<version>`
//!   and minimal base system dirs, single writable `rw_nullfs` for
//!   `<base>/<build-id>/work` -> `/build/work`. Zero `tmpfs`, zero `/atrium/sockets`,
//!   zero `/var/db/arca`, zero `/etc/atrium`, zero `/usr/home`.
//! - RAII [`JailGuard`] guarantees `RemoveJail` is ALWAYS sent on success,
//!   failure, timeout, or panic, and removes `<base>/<build-id>/work` unless
//!   `--keep-work` is explicitly enabled.
//! - Compiles and tests cleanly on both Linux (mock Unix-socket `jaild`) and
//!   FreeBSD 16.0-CURRENT (live `jaild` + `pdwait(2)`).

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::build::{
    self, BuildOutput, FreeBsdJailOpts, FreeBsdJailPlan, SandboxBackend, BUILD_SYSFIL_CLASS,
    DEFAULT_DEVFS_RULESET, DEFAULT_JAIL_USER,
};
use crate::fetch::{
    copy_dir_nofollow, create_dir_strict, render_offline_cargo_config, write_file_excl_nofollow,
    FetchLimits, StagedInputs,
};
use crate::recipe::Recipe;

/// Default `jaild` Unix socket path on Atrium FreeBSD hosts.
pub const DEFAULT_JAILD_SOCKET: &str = "/var/run/atrium/jaild.sock";
/// Default host directory under which disposable Fabrica build jails live.
pub const DEFAULT_FABRICA_JAIL_BASE: &str = "/var/db/atrium/fabrica";
/// Default host directory holding signed read-only toolchain layers.
pub const DEFAULT_TOOLCHAINS_ROOT: &str = "/var/lib/atrium/layers";
/// Dedicated unprivileged `_fabrica` UID/GID reserved in `etc/jaild.policy.toml`.
pub const FABRICA_UID: u32 = 65058;
pub const FABRICA_GID: u32 = 65058;
/// Maximum wire frame size matching `jaild::protocol::MAX_FRAME_BYTES` (64 KiB).
pub const JAILD_MAX_FRAME_BYTES: u32 = 64 * 1024;
/// Maximum captured stdout/stderr bytes from a jailed build (4 MiB per stream).
const MAX_JAIL_LOG_BYTES: usize = 4 * 1024 * 1024;

/// Minimal base system directories mounted read-only (`dest == source`) per
/// `etc/jaild.policy.toml` `[build_jails]`.
pub const BASE_SYSTEM_RO_MOUNTS: &[&str] = &[
    "/lib",
    "/libexec",
    "/usr/lib",
    "/usr/bin",
    "/bin",
    "/usr/include",
    "/usr/libdata",
    "/usr/libexec",
];

// ---------------------------------------------------------------------------
// Wire protocol structs matching `portcullis/jaild/src/protocol.rs` verbatim
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JaildRequest {
    CreateJail(JaildCreateJailRequest),
    RemoveJail {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        jid: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Reap(JaildReapRequest),
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JaildReapRequest {
    pub jail_name: String,
    pub signal: JaildReapSignal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JaildReapSignal {
    Trim,
    Exit,
    Kill,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JaildRctlLimits {
    #[serde(default)]
    pub memoryuse_mb: Option<u64>,
    #[serde(default)]
    pub pcpu: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JaildMountKind {
    RoNullfs,
    RwNullfs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JaildMountSpec {
    pub source: String,
    pub dest: String,
    pub kind: JaildMountKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub noexec: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JaildEnvPair {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JaildExecSpec {
    pub path: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<JaildEnvPair>,
    pub uid: u32,
    pub gid: u32,
    #[serde(default)]
    pub stdio: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum JaildNetworkConfig {
    Isolated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JaildCreateJailRequest {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub children_max: u32,
    #[serde(default)]
    pub mounts: Vec<JaildMountSpec>,
    #[serde(default)]
    pub devfs_ruleset: u32,
    pub network: JaildNetworkConfig,
    #[serde(default)]
    pub exec: Option<JaildExecSpec>,
    #[serde(default)]
    pub rctl: Option<JaildRctlLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostuuid: Option<String>,
    #[serde(default)]
    pub allow_mlock: bool,
    #[serde(default)]
    pub allow_tessera_keys: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syscall_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devfs_grant: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devfs_grants: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuse: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JaildResponse {
    Ok,
    JailCreated {
        jid: i32,
        #[serde(default)]
        pid: i32,
        #[serde(default)]
        procdesc_attached: bool,
    },
    PolicyDenied {
        rule: String,
        detail: String,
    },
    SyscallFailed {
        name: String,
        errno: i32,
        msg: String,
    },
    Error {
        detail: String,
    },
}

// ---------------------------------------------------------------------------
// Length-prefixed framing + SCM_RIGHTS helpers (bounded to 64 KiB)
// ---------------------------------------------------------------------------

/// Write a length-prefixed JSON frame (4-byte LE u32 + body) without ancillary fds.
pub fn write_jaild_frame<W: Write>(mut w: W, body: &[u8]) -> Result<(), String> {
    if body.len() as u64 > u64::from(JAILD_MAX_FRAME_BYTES) {
        return Err(format!(
            "jaild outbound frame too large: {} > {JAILD_MAX_FRAME_BYTES}",
            body.len()
        ));
    }
    let len = u32::try_from(body.len())
        .map_err(|_| "jaild outbound frame length overflow".to_string())?
        .to_le_bytes();
    w.write_all(&len)
        .and_then(|_| w.write_all(body))
        .map_err(|e| format!("jaild write frame: {e}"))
}

/// Bounded conversion of a `jaild` frame length prefix against [`JAILD_MAX_FRAME_BYTES`].
pub(crate) fn checked_jaild_frame_len(len: u32) -> Option<usize> {
    if len > JAILD_MAX_FRAME_BYTES {
        None
    } else {
        usize::try_from(len).ok()
    }
}

/// Read a bounded length-prefixed frame (4-byte LE u32 + body) without ancillary fds.
pub fn read_jaild_frame<R: Read>(mut r: R) -> Result<Vec<u8>, String> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)
        .map_err(|e| format!("jaild read frame length: {e}"))?;
    let len = u32::from_le_bytes(len_buf);
    let body_len = checked_jaild_frame_len(len).ok_or_else(|| {
        format!("jaild inbound frame too large: {len} > {JAILD_MAX_FRAME_BYTES}")
    })?;
    let mut body = vec![0u8; body_len];
    r.read_exact(&mut body)
        .map_err(|e| format!("jaild read frame body: {e}"))?;
    Ok(body)
}

/// Send a framed request over `stream`, optionally attaching `SCM_RIGHTS` fds
/// on the first `sendmsg` via `atrium_fdpass::send` (matching `jaild::client`),
/// then receive the framed [`JaildResponse`] and up to `max_recv_fds` fds.
pub fn jaild_roundtrip(
    stream: &mut UnixStream,
    req: &JaildRequest,
    send_fds: &[i32],
    max_recv_fds: usize,
) -> Result<(JaildResponse, Vec<OwnedFd>), String> {
    let body = serde_json::to_vec(req).map_err(|e| format!("serialize jaild request: {e}"))?;
    if body.len() as u64 > u64::from(JAILD_MAX_FRAME_BYTES) {
        return Err(format!(
            "jaild outbound frame too large: {} > {JAILD_MAX_FRAME_BYTES}",
            body.len()
        ));
    }
    let len_bytes = u32::try_from(body.len())
        .map_err(|_| "jaild outbound frame length overflow".to_string())?
        .to_le_bytes();

    if send_fds.is_empty() {
        stream
            .write_all(&len_bytes)
            .and_then(|_| stream.write_all(&body))
            .and_then(|_| stream.flush())
            .map_err(|e| format!("jaild send: {e}"))?;
    } else {
        // Send length prefix + body together with SCM_RIGHTS fds on the first byte.
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&len_bytes);
        frame.extend_from_slice(&body);
        let mut sent = atrium_fdpass::send(stream.as_raw_fd(), &frame, send_fds)
            .map_err(|e| format!("jaild sendmsg with fds: {e}"))?;
        if sent == 0 {
            return Err("jaild sendmsg returned 0 bytes".into());
        }
        while sent < frame.len() {
            let n = stream
                .write(&frame[sent..])
                .map_err(|e| format!("jaild send remainder: {e}"))?;
            if n == 0 {
                return Err("jaild stream closed during send".into());
            }
            sent += n;
        }
        stream
            .flush()
            .map_err(|e| format!("jaild flush: {e}"))?;
    }

    // Receive response length prefix + any SCM_RIGHTS fds via `atrium_fdpass::recv`.
    let mut prefix = [0u8; 4];
    let rec = atrium_fdpass::recv(stream.as_raw_fd(), &mut prefix, max_recv_fds)
        .map_err(|e| format!("jaild recv response header: {e}"))?;
    if rec.n == 0 {
        return Err("jaild closed socket before sending response".into());
    }
    if rec.n < 4 {
        stream
            .read_exact(&mut prefix[rec.n..])
            .map_err(|e| format!("jaild read remaining header bytes: {e}"))?;
    }
    let resp_len = u32::from_le_bytes(prefix);
    let body_len = checked_jaild_frame_len(resp_len).ok_or_else(|| {
        format!("jaild response frame too large: {resp_len} > {JAILD_MAX_FRAME_BYTES}")
    })?;
    let mut resp_body = vec![0u8; body_len];
    stream
        .read_exact(&mut resp_body)
        .map_err(|e| format!("jaild read response body: {e}"))?;
    let resp: JaildResponse = serde_json::from_slice(&resp_body)
        .map_err(|e| format!("jaild parse response JSON: {e}"))?;
    Ok((resp, rec.fds))
}

/// Strictly validate a `--jaild-socket` path before connecting:
/// - absolute path `<= 104` bytes (FreeBSD `sun_path` limit), no `..` or control bytes;
/// - real Unix domain socket (never symlink), never world-writable;
/// - when `euid == 0`, socket must be root-owned and non-group-writable;
/// - canonicalizes parent and verifies `(dev, ino)` match (TOCTOU check);
/// - enforces [`crate::fetch::check_safe_ancestors`] on every ancestor.
pub fn validate_jaild_socket_path(p: &Path) -> Result<PathBuf, String> {
    let s = p
        .to_str()
        .ok_or_else(|| "jaild socket path is not valid UTF-8".to_string())?;
    // FreeBSD `sockaddr_un.sun_path` holds at most 104 bytes.
    if !s.starts_with('/') || s.len() < 2 || s.len() > 104 {
        return Err(format!(
            "jaild socket path {:?}: must be an absolute path (2..=104 bytes)",
            s
        ));
    }
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) || s.split('/').any(|c| c == "..") {
        return Err(format!(
            "jaild socket path {:?}: contains control bytes or `..`",
            s
        ));
    }
    let meta = fs::symlink_metadata(p)
        .map_err(|e| format!("jaild socket {}: {e}", p.display()))?;
    check_socket_meta(p, &meta)?;

    let parent = p
        .parent()
        .ok_or_else(|| format!("jaild socket {}: missing parent directory", p.display()))?;
    let leaf = p
        .file_name()
        .ok_or_else(|| format!("jaild socket {}: missing socket filename", p.display()))?;
    let canon_parent = fs::canonicalize(parent)
        .map_err(|e| format!("jaild socket parent {}: {e}", parent.display()))?;
    let canon = canon_parent.join(leaf);
    let canon_str = canon
        .to_str()
        .ok_or_else(|| "canonical jaild socket path is not UTF-8".to_string())?;
    if canon_str.len() > 104 {
        return Err(format!(
            "jaild socket path {:?}: canonical path exceeds 104-byte sun_path limit",
            canon_str
        ));
    }
    let canon_meta = fs::symlink_metadata(&canon)
        .map_err(|e| format!("jaild socket {}: {e}", canon.display()))?;
    check_socket_meta(&canon, &canon_meta)?;
    if (canon_meta.dev(), canon_meta.ino()) != (meta.dev(), meta.ino()) {
        return Err(format!(
            "jaild socket {} changed during verification",
            p.display()
        ));
    }
    // Also reject if any non-canonical component in `p` was a symlink.
    for anc in p.ancestors().skip(1) {
        let pm = fs::symlink_metadata(anc)
            .map_err(|e| format!("jaild socket ancestor {}: {e}", anc.display()))?;
        if pm.file_type().is_symlink() {
            return Err(format!(
                "jaild socket ancestor {}: symlinks are refused",
                anc.display()
            ));
        }
    }
    crate::fetch::check_safe_ancestors(&canon, "jaild socket")?;
    Ok(canon)
}

fn check_socket_meta(p: &Path, meta: &fs::Metadata) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!(
            "jaild socket {}: symlinks are refused",
            p.display()
        ));
    }
    if !meta.file_type().is_socket() {
        return Err(format!(
            "jaild socket {}: not a Unix domain socket",
            p.display()
        ));
    }
    let mode = meta.mode();
    if mode & 0o002 != 0 {
        return Err(format!(
            "jaild socket {}: refusing world-writable socket (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        if meta.uid() != 0 {
            return Err(format!(
                "jaild socket {}: must be root-owned when invoked as root (uid={})",
                p.display(),
                meta.uid()
            ));
        }
        if mode & 0o020 != 0 {
            return Err(format!(
                "jaild socket {}: refusing group-writable socket when invoked as root (mode {:04o})",
                p.display(),
                mode & 0o7777
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// FreeBsdJailRunner + RAII JailGuard
// ---------------------------------------------------------------------------

/// Phase 2 `SandboxBackend` executing builds inside a disposable air-gapped
/// FreeBSD jail created and torn down via `jaild`.
#[derive(Debug, Clone)]
pub struct FreeBsdJailRunner {
    pub socket_path: PathBuf,
    pub fabrica_base_dir: PathBuf,
    pub toolchains_root: PathBuf,
    pub keep_work: bool,
    pub use_stdio: bool,
}

impl Default for FreeBsdJailRunner {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from(DEFAULT_JAILD_SOCKET),
            fabrica_base_dir: PathBuf::from(DEFAULT_FABRICA_JAIL_BASE),
            toolchains_root: PathBuf::from(DEFAULT_TOOLCHAINS_ROOT),
            keep_work: false,
            use_stdio: true,
        }
    }
}

/// RAII teardown guard: ALWAYS sends `RemoveJail` (idempotent in `jaild`) and
/// cleans up host workspace directories ONLY when `RemoveJail` succeeded (so
/// live `nullfs` mounts under `root/build/work` are never traversed if teardown
/// failed). Preserves `<build_dir>/work` ONLY when `keep_work` is true.
struct JailGuard {
    socket_path: PathBuf,
    jail_name: String,
    jail_created: bool,
    remove_failed: bool,
    build_dir: PathBuf,
    work_dir: PathBuf,
    keep_work: bool,
}

impl JailGuard {
    fn remove_jail_now(&mut self) -> Result<(), String> {
        if !self.jail_created {
            return Ok(());
        }
        self.jail_created = false;
        if let Err(e) = send_remove_jail(&self.socket_path, &self.jail_name) {
            self.remove_failed = true;
            return Err(e);
        }
        Ok(())
    }

    fn disarm_remove_and_cleanup(&mut self) {
        if self.jail_created {
            if let Err(e) = self.remove_jail_now() {
                eprintln!(
                    "fabrica: warning: RemoveJail failed for {}: {e}",
                    self.jail_name
                );
            }
        }
        if self.remove_failed {
            eprintln!(
                "fabrica: warning: skipping host dir cleanup under {} because RemoveJail failed (live nullfs mounts may remain)",
                self.build_dir.display()
            );
            return;
        }
        if self.keep_work {
            // Remove jail root, staged src, and vendor while keeping `work/` for debugging.
            for sub in ["root", "src", "vendor"] {
                let p = self.build_dir.join(sub);
                let _ = fs::remove_dir_all(&p);
            }
        } else {
            let _ = fs::remove_dir_all(&self.work_dir);
            let _ = fs::remove_dir_all(&self.build_dir);
        }
    }
}

impl Drop for JailGuard {
    fn drop(&mut self) {
        self.disarm_remove_and_cleanup();
    }
}

fn send_remove_jail(socket_path: &Path, jail_name: &str) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("connect jaild for RemoveJail: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let req = JaildRequest::RemoveJail {
        jid: None,
        name: Some(jail_name.to_string()),
    };
    let (resp, _fds) = jaild_roundtrip(&mut stream, &req, &[], 0)?;
    match resp {
        JaildResponse::Ok => Ok(()),
        other => Err(format!("jaild RemoveJail unexpected response: {other:?}")),
    }
}

fn send_reap_kill(socket_path: &Path, jail_name: &str) {
    if let Ok(mut stream) = UnixStream::connect(socket_path) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let req = JaildRequest::Reap(JaildReapRequest {
            jail_name: jail_name.to_string(),
            signal: JaildReapSignal::Kill,
        });
        let _ = jaild_roundtrip(&mut stream, &req, &[], 0);
    }
}

fn generate_build_id() -> Result<String, String> {
    let mut buf = [0u8; 8];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("read /dev/urandom for build id: {e}"))?;
    Ok(opifex::content::hex(&buf))
}

fn make_cloexec_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element i32 array on the stack.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(format!("pipe() failed: {}", io::Error::last_os_error()));
    }
    // SAFETY: `pipe()` succeeded and returned `fds[0]` as a freshly created read fd.
    let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `pipe()` succeeded and returned `fds[1]` as a freshly created write fd.
    let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [r.as_raw_fd(), w.as_raw_fd()] {
        // SAFETY: `fd` is a valid live pipe descriptor owned above.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(format!(
                "fcntl(FD_CLOEXEC) failed: {}",
                io::Error::last_os_error()
            ));
        }
    }
    Ok((r, w))
}

fn drain_fd_bounded(fd: OwnedFd, max_bytes: usize, deadline: Instant) -> (String, bool) {
    let raw = fd.as_raw_fd();
    let mut f = fs::File::from(fd);
    let mut captured = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let mut timed_out = false;
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            timed_out = true;
            break;
        };
        let timeout_ms = i32::try_from(rem.as_millis().min(100)).unwrap_or(100);
        let mut pfd = libc::pollfd {
            fd: raw,
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid stack-allocated `pollfd` referencing a
        // live pipe descriptor owned by `f`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = max_bytes.saturating_sub(captured.len());
                if room > 0 {
                    captured.extend_from_slice(&buf[..n.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&captured).into_owned(), timed_out)
}

fn wait_procdesc_bounded(procdesc: &OwnedFd, deadline: Instant) -> Result<bool, String> {
    let fd = procdesc.as_raw_fd();
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(false); // Timed out
        };
        let timeout_ms = i32::try_from(rem.as_millis().min(100)).unwrap_or(100);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid stack-allocated `pollfd` referencing a
        // live owned descriptor.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            continue;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("poll on jail procdesc failed: {err}"));
    }
}

#[cfg(target_os = "freebsd")]
fn wait_procdesc_exit_status(procdesc: &OwnedFd, deadline: Instant) -> Result<Option<i32>, String> {
    extern "C" {
        fn pdwait(
            fd: libc::c_int,
            status: *mut libc::c_int,
            options: libc::c_int,
            wrusage: *mut libc::c_void,
            info: *mut libc::siginfo_t,
        ) -> libc::c_int;
    }
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: `siginfo_t` is a C POD struct; zero-initialization is valid
        // and lets us distinguish `WNOHANG` no-status (`si_pid == 0`) from exit.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `procdesc` is a valid FreeBSD procdesc fd owned by this function,
        // `status` and `info` are valid stack pointers, and `wrusage` may be NULL.
        let rc = unsafe {
            pdwait(
                procdesc.as_raw_fd(),
                &mut status,
                libc::WEXITED | libc::WNOHANG,
                std::ptr::null_mut(),
                &mut info,
            )
        };
        if rc == 0 {
            if info.si_pid != 0 {
                if libc::WIFEXITED(status) {
                    return Ok(Some(libc::WEXITSTATUS(status)));
                } else if libc::WIFSIGNALED(status) {
                    return Ok(Some(128 + libc::WTERMSIG(status)));
                } else {
                    return Ok(Some(1));
                }
            }
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("pdwait failed: {err}"));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(target_os = "freebsd"))]
fn wait_procdesc_exit_status(procdesc: &OwnedFd, _deadline: Instant) -> Result<Option<i32>, String> {
    // On non-FreeBSD hosts (Linux mock-jaild tests), `procdesc` is a mock pipe:
    // clean EOF (0 bytes) represents exit status 0; a single written byte carries
    // an explicit exit status so tests can exercise non-zero exit refusals.
    let mut byte = [0u8; 1];
    // SAFETY: `procdesc` is a live owned readable pipe fd and `byte` is a 1-byte buffer.
    let n = unsafe {
        libc::read(
            procdesc.as_raw_fd(),
            byte.as_mut_ptr().cast::<libc::c_void>(),
            1,
        )
    };
    if n < 0 {
        return Err(format!(
            "read mock procdesc status failed: {}",
            io::Error::last_os_error()
        ));
    }
    if n == 0 {
        Ok(Some(0))
    } else {
        Ok(Some(i32::from(byte[0])))
    }
}

fn validate_exec_in_jail_path(p: &str) -> Result<(), String> {
    if p.is_empty()
        || p.len() > 512
        || p.contains('\0')
        || p.split('/').any(|c| c == "..")
        || (!p.starts_with("/atrium/toolchains/") && !p.starts_with("/usr/bin/"))
    {
        return Err(format!(
            "jail exec path {:?}: must start with /atrium/toolchains/ or /usr/bin/ with no `..`",
            p
        ));
    }
    Ok(())
}

impl FreeBsdJailRunner {
    /// Build a strictly validated [`JaildCreateJailRequest`] from a [`Recipe`]
    /// and [`FreeBsdJailPlan`] matching `etc/jaild.policy.toml` `[build_jails]`
    /// verbatim.
    pub fn build_create_request(
        &self,
        recipe: &Recipe,
        build_id: &str,
        has_vendor: bool,
        exec_path: &str,
        argv: Vec<String>,
        cwd: &str,
        extra_env: &[(String, String)],
    ) -> Result<(FreeBsdJailPlan, JaildCreateJailRequest), String> {
        let base_str = self
            .fabrica_base_dir
            .to_str()
            .ok_or_else(|| "fabrica_base_dir is not valid UTF-8".to_string())?
            .trim_end_matches('/');
        let tc_str = self
            .toolchains_root
            .to_str()
            .ok_or_else(|| "toolchains_root is not valid UTF-8".to_string())?
            .trim_end_matches('/');

        let jail_root = format!("{base_str}/{build_id}/root");
        let host_src = format!("{base_str}/{build_id}/src");
        let host_vendor = has_vendor.then(|| format!("{base_str}/{build_id}/vendor"));
        let host_work = format!("{base_str}/{build_id}/work");
        let fstab_path = format!("{base_str}/{build_id}/jail.fstab");

        let plan_opts = FreeBsdJailOpts {
            run_id: build_id.to_string(),
            jail_root: jail_root.clone(),
            host_src: host_src.clone(),
            host_vendor: host_vendor.clone(),
            host_work: host_work.clone(),
            host_toolchains_root: tc_str.to_string(),
            fstab_path,
            jail_user: DEFAULT_JAIL_USER.into(),
            devfs_ruleset: DEFAULT_DEVFS_RULESET,
        };
        let plan = FreeBsdJailPlan::from_recipe(recipe, &plan_opts)?;
        // Validate rendered conf/fstab/rctl as defense in depth.
        let _ = plan.render_jail_conf()?;
        let _ = plan.render_fstab()?;
        let _ = plan.render_rctl_rules()?;

        let jail_name = format!("system-fabrica-{build_id}");
        if jail_name.len() > 64
            || !jail_name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!("invalid build jail name {:?}", jail_name));
        }

        validate_exec_in_jail_path(exec_path)?;
        if argv.is_empty() {
            return Err("jail exec argv must contain at least argv[0]".into());
        }
        let path_base = exec_path.rsplit('/').next().unwrap_or(exec_path);
        let argv0_base = argv[0].rsplit('/').next().unwrap_or(&argv[0]);
        if path_base != argv0_base {
            return Err(format!(
                "jail exec argv[0] basename {:?} != exec.path basename {:?}",
                argv0_base, path_base
            ));
        }
        if !(cwd == "/build/src"
            || cwd.starts_with("/build/src/")
            || cwd == "/build/work"
            || cwd.starts_with("/build/work/"))
            || cwd.contains('\0')
            || cwd.split('/').any(|c| c == "..")
        {
            return Err(format!(
                "jail exec cwd {:?}: must live under /build/src or /build/work",
                cwd
            ));
        }

        // Construct mounts matching `[build_jails]` allowlist verbatim.
        let mut mounts = Vec::new();
        mounts.push(JaildMountSpec {
            source: host_src,
            dest: "/build/src".into(),
            kind: JaildMountKind::RoNullfs,
            size_mb: None,
            owner: None,
            noexec: true,
        });
        if let Some(v) = host_vendor {
            mounts.push(JaildMountSpec {
                source: v,
                dest: "/build/vendor".into(),
                kind: JaildMountKind::RoNullfs,
                size_mb: None,
                owner: None,
                noexec: true,
            });
        }
        for layer_ref in &recipe.toolchain.layers {
            let Some((name, _ver)) = portcullis_toml::layer::parse_ref(layer_ref) else {
                return Err(format!("invalid toolchain layer reference {:?}", layer_ref));
            };
            mounts.push(JaildMountSpec {
                source: format!("{tc_str}/{layer_ref}"),
                dest: format!("/atrium/toolchains/{name}"),
                kind: JaildMountKind::RoNullfs,
                size_mb: None,
                owner: None,
                noexec: false,
            });
        }
        for base_dir in BASE_SYSTEM_RO_MOUNTS {
            mounts.push(JaildMountSpec {
                source: (*base_dir).into(),
                dest: (*base_dir).into(),
                kind: JaildMountKind::RoNullfs,
                size_mb: None,
                owner: None,
                noexec: false,
            });
        }
        mounts.push(JaildMountSpec {
            source: host_work,
            dest: "/build/work".into(),
            kind: JaildMountKind::RwNullfs,
            size_mb: None,
            owner: None,
            noexec: false,
        });

        let mut env_pairs: Vec<JaildEnvPair> = plan
            .env
            .iter()
            .map(|(k, v)| JaildEnvPair {
                key: k.clone(),
                value: v.clone(),
            })
            .collect();
        for (k, v) in extra_env {
            if let Some(slot) = env_pairs.iter_mut().find(|p| p.key == *k) {
                slot.value = v.clone();
            } else {
                env_pairs.push(JaildEnvPair {
                    key: k.clone(),
                    value: v.clone(),
                });
            }
        }

        let req = JaildCreateJailRequest {
            name: jail_name,
            path: jail_root,
            children_max: 0,
            mounts,
            devfs_ruleset: DEFAULT_DEVFS_RULESET,
            network: JaildNetworkConfig::Isolated,
            exec: Some(JaildExecSpec {
                path: exec_path.to_string(),
                argv,
                env: env_pairs,
                uid: FABRICA_UID,
                gid: FABRICA_GID,
                stdio: self.use_stdio,
                listen: Vec::new(),
                ready: false,
                groups: Vec::new(),
                cwd: Some(cwd.to_string()),
            }),
            rctl: Some(JaildRctlLimits {
                memoryuse_mb: Some(recipe.limits.max_ram_mb),
                pcpu: Some(recipe.limits.pcpu),
            }),
            hostname: Some(plan.hostname.clone()),
            hostid: None,
            hostuuid: None,
            allow_mlock: false,
            allow_tessera_keys: false,
            syscall_profile: Some(BUILD_SYSFIL_CLASS.into()),
            devfs_grant: None,
            devfs_grants: Vec::new(),
            fuse: None,
            class: None,
            devices: Vec::new(),
        };

        Ok((plan, req))
    }

    fn execute_one_jail_step(
        &self,
        socket_path: &Path,
        create_req: JaildCreateJailRequest,
        overall_deadline: Instant,
        timeout_secs: u64,
        guard: &mut JailGuard,
    ) -> Result<(String, String), String> {
        if Instant::now() >= overall_deadline {
            return Err(format!(
                "jaild build exceeded wall-clock timeout ({timeout_secs}s)"
            ));
        }

        let mut stream = UnixStream::connect(socket_path)
            .map_err(|e| format!("connect jaild {}: {e}", socket_path.display()))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

        let drain_deadline = overall_deadline + Duration::from_secs(2);
        let want_stdio = create_req.exec.as_ref().is_some_and(|e| e.stdio);
        let mut stdout_thread = None;
        let mut stderr_thread = None;
        let mut send_owned: Vec<OwnedFd> = Vec::new();
        if want_stdio {
            let devnull = fs::File::open("/dev/null")
                .map_err(|e| format!("open /dev/null for jail stdin: {e}"))?;
            let (out_r, out_w) = make_cloexec_pipe()?;
            let (err_r, err_w) = make_cloexec_pipe()?;
            stdout_thread = Some(thread::spawn(move || {
                drain_fd_bounded(out_r, MAX_JAIL_LOG_BYTES, drain_deadline)
            }));
            stderr_thread = Some(thread::spawn(move || {
                drain_fd_bounded(err_r, MAX_JAIL_LOG_BYTES, drain_deadline)
            }));
            send_owned.push(OwnedFd::from(devnull));
            send_owned.push(out_w);
            send_owned.push(err_w);
        }
        let send_raw: Vec<i32> = send_owned.iter().map(AsRawFd::as_raw_fd).collect();

        // Arm RAII guard BEFORE sending CreateJail so any partial creation or
        // timeout still triggers idempotent `RemoveJail`.
        guard.jail_name = create_req.name.clone();
        guard.jail_created = true;

        let req = JaildRequest::CreateJail(create_req);
        let (resp, recv_fds) = jaild_roundtrip(&mut stream, &req, &send_raw, 1)?;
        // Drop our write-ends of stdout/stderr pipes immediately after sendmsg
        // so reader threads hit EOF as soon as the jailed child exits.
        drop(send_owned);

        // Exec'd build jails MUST return a procdesc fd so exit status can never be swallowed.
        let pd = match resp {
            JaildResponse::JailCreated {
                procdesc_attached: true,
                ..
            } => recv_fds.into_iter().next().ok_or_else(|| {
                "jaild claimed procdesc_attached=true but sent no procdesc fd".to_string()
            })?,
            JaildResponse::JailCreated {
                procdesc_attached: false,
                ..
            } => {
                send_reap_kill(socket_path, &guard.jail_name);
                let _ = guard.remove_jail_now();
                return Err(
                    "jaild CreateJail did not attach required procdesc fd for build jail".into(),
                );
            }
            JaildResponse::PolicyDenied { rule, detail } => {
                return Err(format!("jaild PolicyDenied ({rule}): {detail}"));
            }
            JaildResponse::SyscallFailed { name, errno, msg } => {
                return Err(format!("jaild SyscallFailed ({name}, errno={errno}): {msg}"));
            }
            JaildResponse::Error { detail } => {
                return Err(format!("jaild Error: {detail}"));
            }
            JaildResponse::Ok => {
                return Err("jaild returned unexpected Ok for CreateJail".into());
            }
        };

        let finished = wait_procdesc_bounded(&pd, overall_deadline)?;
        if !finished {
            send_reap_kill(socket_path, &guard.jail_name);
            let _ = guard.remove_jail_now();
            if let Some(t) = stdout_thread {
                let _ = t.join();
            }
            if let Some(t) = stderr_thread {
                let _ = t.join();
            }
            return Err(format!(
                "jaild build exceeded wall-clock timeout ({timeout_secs}s)"
            ));
        }

        let Some(code) = wait_procdesc_exit_status(&pd, overall_deadline)? else {
            send_reap_kill(socket_path, &guard.jail_name);
            let _ = guard.remove_jail_now();
            if let Some(t) = stdout_thread {
                let _ = t.join();
            }
            if let Some(t) = stderr_thread {
                let _ = t.join();
            }
            return Err(format!(
                "jaild build exceeded wall-clock timeout awaiting exit status ({timeout_secs}s)"
            ));
        };

        let (stdout, _) = stdout_thread
            .map(|t| t.join().unwrap_or_default())
            .unwrap_or_default();
        let (stderr, _) = stderr_thread
            .map(|t| t.join().unwrap_or_default())
            .unwrap_or_default();

        // Tear down jail cleanly after step completes; propagate RemoveJail error
        // so `JailGuard` skips host dir cleanup if mounts might remain live.
        guard
            .remove_jail_now()
            .map_err(|e| format!("jaild RemoveJail failed after build step: {e}"))?;

        if code != 0 {
            return Err(format!(
                "jaild build process exited with status {code}:\n{}",
                stderr.trim()
            ));
        }

        Ok((stdout, stderr))
    }
}

impl SandboxBackend for FreeBsdJailRunner {
    fn name(&self) -> &'static str {
        "freebsd-jaild"
    }

    fn build_bundle(
        &self,
        recipe: &Recipe,
        staged: &StagedInputs,
        work_root: &Path,
        bundle_out: &Path,
    ) -> Result<BuildOutput, String> {
        let socket_path = validate_jaild_socket_path(&self.socket_path)?;
        let (manifest_bytes, bin_destinations) = build::resolve_build_targets(recipe, staged)?;

        let build_id = generate_build_id()?;
        let build_dir = self.fabrica_base_dir.join(&build_id);
        let jail_root = build_dir.join("root");
        let host_src = build_dir.join("src");
        let host_vendor = build_dir.join("vendor");
        let host_work = build_dir.join("work");

        fs::create_dir_all(&self.fabrica_base_dir)
            .map_err(|e| format!("mkdir {}: {e}", self.fabrica_base_dir.display()))?;
        let base_meta = fs::symlink_metadata(&self.fabrica_base_dir)
            .map_err(|e| format!("{}: {e}", self.fabrica_base_dir.display()))?;
        if !base_meta.file_type().is_dir() {
            return Err(format!(
                "{}: fabrica_base_dir must be a real directory (not a symlink)",
                self.fabrica_base_dir.display()
            ));
        }
        create_dir_strict(&build_dir, 0o755)?;
        create_dir_strict(&jail_root, 0o755)?;
        create_dir_strict(&host_src, 0o755)?;
        create_dir_strict(&host_work, 0o755)?;
        create_dir_strict(&host_work.join("home"), 0o755)?;
        create_dir_strict(&host_work.join("tmp"), 0o755)?;
        create_dir_strict(&host_work.join("cargo_home"), 0o755)?;
        create_dir_strict(&host_work.join("target"), 0o755)?;
        create_dir_strict(&host_work.join("out"), 0o755)?;
        create_dir_strict(&host_work.join("destdir"), 0o755)?;

        // Arm RAII cleanup guard immediately so any setup/build failure cleans up.
        let mut guard = JailGuard {
            socket_path: socket_path.clone(),
            jail_name: format!("system-fabrica-{build_id}"),
            jail_created: false,
            remove_failed: false,
            build_dir: build_dir.clone(),
            work_dir: host_work.clone(),
            keep_work: self.keep_work,
        };

        // Populate mountpoint stub directories inside `jail_root`.
        for rel in [
            "dev",
            "build/src",
            "build/vendor",
            "build/work",
            "lib",
            "libexec",
            "usr/lib",
            "usr/bin",
            "bin",
            "usr/include",
            "usr/libdata",
            "usr/libexec",
        ] {
            fs::create_dir_all(jail_root.join(rel))
                .map_err(|e| format!("mkdir jail mountpoint {rel}: {e}"))?;
        }
        for layer_ref in &recipe.toolchain.layers {
            let Some((name, _)) = portcullis_toml::layer::parse_ref(layer_ref) else {
                return Err(format!("invalid toolchain layer reference {:?}", layer_ref));
            };
            fs::create_dir_all(jail_root.join("atrium/toolchains").join(name))
                .map_err(|e| format!("mkdir toolchain mountpoint {name}: {e}"))?;
        }

        // Copy verified source (without host-path .cargo/config.toml) and vendor into jail mounts.
        copy_staged_src_for_jail(&staged.src_dir, &host_src)?;
        if staged.has_vendor {
            create_dir_strict(&host_vendor, 0o755)?;
            copy_dir_nofollow(&staged.vendor_dir, &host_vendor, FetchLimits::default(), false)?;
        }

        // For Cargo builds, write in-jail offline Cargo config pointing strictly to `/build/vendor`.
        if recipe.build.kind == "cargo" {
            let jail_cargo_cfg = render_offline_cargo_config(Path::new("/build/vendor"))?;
            write_file_excl_nofollow(
                &host_work.join("cargo_home/config.toml"),
                jail_cargo_cfg.as_bytes(),
                0o444,
            )?;
            let src_dot_cargo = host_src.join(".cargo");
            create_dir_strict(&src_dot_cargo, 0o755)?;
            write_file_excl_nofollow(
                &src_dot_cargo.join("config.toml"),
                jail_cargo_cfg.as_bytes(),
                0o444,
            )?;
        }

        // Ensure `_fabrica` (65058:65058) owns writable `/build/work` when running as root.
        #[cfg(target_os = "freebsd")]
        chown_work_for_fabrica(&host_work)?;

        let in_jail_cwd = match &recipe.source.subdir {
            Some(sub) => format!("/build/src/{sub}"),
            None => "/build/src".to_string(),
        };

        // Single shared wall-clock budget across all build/install/strip steps.
        let timeout_secs = recipe.limits.timeout_secs;
        let overall_deadline = Instant::now() + Duration::from_secs(timeout_secs);

        let (stdout, stderr, search_rel_dirs, needs_c_strip) = match recipe.build.kind.as_str() {
            "cargo" => {
                let rust_layer = first_layer_name(recipe, "rust")?;
                let exec_path = format!("/atrium/toolchains/{rust_layer}/bin/cargo");
                let mut argv = vec!["cargo".to_string()];
                argv.extend(build::cargo_build_args(recipe)?);
                let extra_env = vec![(
                    "RUSTC".to_string(),
                    format!("/atrium/toolchains/{rust_layer}/bin/rustc"),
                )];
                let (_plan, req) = self.build_create_request(
                    recipe,
                    &build_id,
                    staged.has_vendor,
                    &exec_path,
                    argv,
                    &in_jail_cwd,
                    &extra_env,
                )?;
                let (mut out, mut err) = self.execute_one_jail_step(
                    &socket_path,
                    req,
                    overall_deadline,
                    timeout_secs,
                    &mut guard,
                )?;
                for extra in &recipe.build.extra_crates {
                    let extra_cwd = format!("/build/src/{}", extra.subdir);
                    let mut extra_argv = vec!["cargo".to_string()];
                    extra_argv.extend(build::cargo_extra_build_args(recipe, extra, None, false)?);
                    let (_plan, extra_req) = self.build_create_request(
                        recipe,
                        &build_id,
                        staged.has_vendor,
                        &exec_path,
                        extra_argv,
                        &extra_cwd,
                        &extra_env,
                    )?;
                    let (out2, err2) = self.execute_one_jail_step(
                        &socket_path,
                        extra_req,
                        overall_deadline,
                        timeout_secs,
                        &mut guard,
                    )?;
                    out.push_str(&out2);
                    err.push_str(&err2);
                }
                let profile_rel = match &recipe.build.target {
                    Some(triple) => PathBuf::from("target").join(triple).join("release"),
                    None => PathBuf::from("target").join("release"),
                };
                (out, err, vec![profile_rel], false)
            }
            "cmake" => {
                let tc_layer = first_layer_name(recipe, "c-dev")?;
                let cmake_path = format!("/atrium/toolchains/{tc_layer}/bin/cmake");
                let cflags = build::in_jail_c_flags(recipe.source.subdir.as_deref());
                let ldflags = build::c_ldflags(recipe);
                let extra_env = vec![
                    ("CFLAGS".into(), cflags.clone()),
                    ("CXXFLAGS".into(), cflags),
                    ("LDFLAGS".into(), ldflags),
                    ("ZERO_AR_DATE".into(), "1".into()),
                ];
                let mut cfg_argv = vec!["cmake".to_string()];
                cfg_argv.extend(build::cmake_configure_args(
                    recipe,
                    &in_jail_cwd,
                    "/build/work/build",
                    None,
                    None,
                    &extra_env[0].1,
                    &extra_env[1].1,
                    &extra_env[2].1,
                )?);
                let (_plan, cfg_req) = self.build_create_request(
                    recipe,
                    &build_id,
                    staged.has_vendor,
                    &cmake_path,
                    cfg_argv,
                    "/build/work",
                    &extra_env,
                )?;
                let (mut out, mut err) = self.execute_one_jail_step(
                    &socket_path,
                    cfg_req,
                    overall_deadline,
                    timeout_secs,
                    &mut guard,
                )?;

                let bld_argv = vec![
                    "cmake".into(),
                    "--build".into(),
                    "/build/work/build".into(),
                    "--parallel".into(),
                    "1".into(),
                ];
                let (_plan, bld_req) = self.build_create_request(
                    recipe,
                    &build_id,
                    staged.has_vendor,
                    &cmake_path,
                    bld_argv,
                    "/build/work",
                    &extra_env,
                )?;
                let (out2, err2) = self.execute_one_jail_step(
                    &socket_path,
                    bld_req,
                    overall_deadline,
                    timeout_secs,
                    &mut guard,
                )?;
                out.push_str(&out2);
                err.push_str(&err2);

                if build::verify_regular_file_under_root(
                    &host_work,
                    Path::new("build/cmake_install.cmake"),
                )?
                .is_some()
                {
                    let inst_argv = vec![
                        "cmake".into(),
                        "--install".into(),
                        "/build/work/build".into(),
                        "--prefix".into(),
                        "/build/work/destdir/atrium".into(),
                    ];
                    let (_plan, inst_req) = self.build_create_request(
                        recipe,
                        &build_id,
                        staged.has_vendor,
                        &cmake_path,
                        inst_argv,
                        "/build/work",
                        &extra_env,
                    )?;
                    let (out3, err3) = self.execute_one_jail_step(
                        &socket_path,
                        inst_req,
                        overall_deadline,
                        timeout_secs,
                        &mut guard,
                    )?;
                    out.push_str(&out3);
                    err.push_str(&err3);
                }

                (
                    out,
                    err,
                    vec![
                        PathBuf::from("destdir/atrium/bin"),
                        PathBuf::from("destdir/atrium/lib"),
                        PathBuf::from("destdir/atrium"),
                        PathBuf::from("out"),
                        PathBuf::from("build"),
                    ],
                    true,
                )
            }
            "meson" => {
                let tc_layer = first_layer_name(recipe, "c-dev")?;
                let meson_path = format!("/atrium/toolchains/{tc_layer}/bin/meson");
                let cflags = build::in_jail_c_flags(recipe.source.subdir.as_deref());
                let ldflags = build::c_ldflags(recipe);
                let extra_env = vec![
                    ("CFLAGS".into(), cflags.clone()),
                    ("CXXFLAGS".into(), cflags),
                    ("LDFLAGS".into(), ldflags),
                    ("ZERO_AR_DATE".into(), "1".into()),
                ];
                let mut setup_argv = vec!["meson".to_string()];
                setup_argv.extend(build::meson_setup_args(
                    recipe,
                    &in_jail_cwd,
                    "/build/work/build",
                )?);
                let (_plan, setup_req) = self.build_create_request(
                    recipe,
                    &build_id,
                    staged.has_vendor,
                    &meson_path,
                    setup_argv,
                    "/build/work",
                    &extra_env,
                )?;
                let (mut out, mut err) = self.execute_one_jail_step(
                    &socket_path,
                    setup_req,
                    overall_deadline,
                    timeout_secs,
                    &mut guard,
                )?;

                let compile_argv = vec![
                    "meson".into(),
                    "compile".into(),
                    "-C".into(),
                    "/build/work/build".into(),
                    "-j".into(),
                    "1".into(),
                ];
                let (_plan, compile_req) = self.build_create_request(
                    recipe,
                    &build_id,
                    staged.has_vendor,
                    &meson_path,
                    compile_argv,
                    "/build/work",
                    &extra_env,
                )?;
                let (out2, err2) = self.execute_one_jail_step(
                    &socket_path,
                    compile_req,
                    overall_deadline,
                    timeout_secs,
                    &mut guard,
                )?;
                out.push_str(&out2);
                err.push_str(&err2);

                let install_argv = vec![
                    "meson".into(),
                    "install".into(),
                    "-C".into(),
                    "/build/work/build".into(),
                    "--destdir".into(),
                    "/build/work/destdir".into(),
                    "--no-rebuild".into(),
                    "--quiet".into(),
                ];
                let (_plan, install_req) = self.build_create_request(
                    recipe,
                    &build_id,
                    staged.has_vendor,
                    &meson_path,
                    install_argv,
                    "/build/work",
                    &extra_env,
                )?;
                let (out3, err3) = self.execute_one_jail_step(
                    &socket_path,
                    install_req,
                    overall_deadline,
                    timeout_secs,
                    &mut guard,
                )?;
                out.push_str(&out3);
                err.push_str(&err3);

                (
                    out,
                    err,
                    vec![
                        PathBuf::from("destdir/atrium/bin"),
                        PathBuf::from("destdir/atrium/lib"),
                        PathBuf::from("destdir/atrium"),
                        PathBuf::from("out"),
                        PathBuf::from("build"),
                    ],
                    true,
                )
            }
            other => return Err(format!("unsupported build.kind {:?}", other)),
        };

        let built_bins = if needs_c_strip {
            let strip_env = vec![
                ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
                ("TZ".into(), "UTC".into()),
                ("LC_ALL".into(), "C".into()),
                ("LANG".into(), "C".into()),
            ];
            build::stage_bundle_outputs_with_strip(
                recipe,
                staged,
                &host_work,
                &search_rel_dirs,
                &bin_destinations,
                manifest_bytes.as_deref(),
                bundle_out,
                work_root,
                &strip_env,
                overall_deadline,
            )?
        } else {
            build::stage_bundle_outputs(
                recipe,
                staged,
                &host_work,
                &search_rel_dirs,
                &bin_destinations,
                manifest_bytes.as_deref(),
                bundle_out,
            )?
        };

        // Explicitly run cleanup before returning (`guard.drop` is idempotent).
        guard.disarm_remove_and_cleanup();

        Ok(BuildOutput {
            bundle_dir: bundle_out.to_path_buf(),
            built_bins,
            stdout,
            stderr,
        })
    }
}

fn first_layer_name(recipe: &Recipe, preferred: &str) -> Result<String, String> {
    let mut fallback: Option<String> = None;
    for layer_ref in &recipe.toolchain.layers {
        let Some((name, _ver)) = portcullis_toml::layer::parse_ref(layer_ref) else {
            return Err(format!("invalid toolchain layer reference {:?}", layer_ref));
        };
        if name == preferred {
            return Ok(name.to_string());
        }
        if fallback.is_none() {
            fallback = Some(name.to_string());
        }
    }
    fallback.ok_or_else(|| "recipe [toolchain].layers must not be empty".to_string())
}

/// Copy `staged.src_dir` into `host_src`, omitting only the host-path `.cargo`
/// directory created by Phase 1 so the jail gets an in-jail `/build/vendor` config.
fn copy_staged_src_for_jail(staged_src: &Path, dst: &Path) -> Result<(), String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(staged_src).map_err(|e| format!("{}: {e}", staged_src.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", staged_src.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("non-UTF-8 entry {:?}", n))?;
        if name == ".cargo" {
            continue;
        }
        names.push(name);
    }
    names.sort();
    for name in names {
        let from = staged_src.join(&name);
        let to = dst.join(&name);
        let meta = fs::symlink_metadata(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{name}: symlink refused copying staged src to jail"));
        } else if meta.file_type().is_dir() {
            create_dir_strict(&to, 0o755)?;
            copy_dir_nofollow(&from, &to, FetchLimits::default(), true)?;
        } else if meta.file_type().is_file() {
            use std::os::unix::fs::OpenOptionsExt;
            if meta.nlink() > 1 {
                return Err(format!("{name}: hardlink refused copying staged src to jail"));
            }
            if meta.mode() & 0o7000 != 0 {
                return Err(format!("{name}: setuid/setgid/sticky file refused"));
            }
            let max_bytes = FetchLimits::default().max_file_bytes;
            let mut src_f = opifex::content::open_nofollow(&from)?;
            let src_meta = src_f
                .metadata()
                .map_err(|e| format!("{name}: fstat failed: {e}"))?;
            if !src_meta.is_file() || src_meta.len() > max_bytes {
                return Err(format!("{name}: invalid or oversized file"));
            }
            let mode = if src_meta.mode() & 0o111 != 0 { 0o755 } else { 0o644 };
            let mut dst_f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(mode)
                .open(&to)
                .map_err(|e| format!("{}: {e}", to.display()))?;
            let mut buf = [0u8; 64 * 1024];
            let mut copied = 0u64;
            loop {
                let n = src_f
                    .read(&mut buf)
                    .map_err(|e| format!("{name}: read error: {e}"))?;
                if n == 0 {
                    break;
                }
                copied = copied.saturating_add(n as u64);
                if copied > max_bytes {
                    return Err(format!("{name}: exceeds max_file_bytes ({max_bytes})"));
                }
                dst_f
                    .write_all(&buf[..n])
                    .map_err(|e| format!("{}: write error: {e}", to.display()))?;
            }
        } else {
            return Err(format!("{name}: special file refused"));
        }
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn chown_work_for_fabrica(work_dir: &Path) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    fn chown_rec(p: &Path) -> Result<(), String> {
        std::os::unix::fs::lchown(p, Some(FABRICA_UID), Some(FABRICA_GID))
            .map_err(|e| format!("chown {} to _fabrica: {e}", p.display()))?;
        let m = fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
        if m.file_type().is_dir() {
            for e in fs::read_dir(p).map_err(|e| format!("{}: {e}", p.display()))? {
                let e = e.map_err(|e| format!("{}: {e}", p.display()))?;
                chown_rec(&e.path())?;
            }
        }
        Ok(())
    }
    chown_rec(work_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::ValidateOpts;
    use std::io::Cursor;

    #[test]
    fn wire_framing_roundtrip_and_oversize_refusal() {
        let req = JaildRequest::RemoveJail {
            jid: None,
            name: Some("system-fabrica-deadbeef".into()),
        };
        let bytes = serde_json::to_vec(&req).unwrap();
        let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["kind"], "remove_jail");
        assert_eq!(val["name"], "system-fabrica-deadbeef");

        let mut wire = Vec::new();
        write_jaild_frame(&mut wire, &bytes).unwrap();
        let back = read_jaild_frame(Cursor::new(&wire)).unwrap();
        assert_eq!(back, bytes);

        // Oversize inbound frame rejected before allocation.
        let bad_len = (JAILD_MAX_FRAME_BYTES + 1).to_le_bytes();
        let err = read_jaild_frame(Cursor::new(&bad_len[..])).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn create_request_matches_build_jails_policy_contract() {
        let hex40 = "a".repeat(40);
        let hex64 = "b".repeat(64);
        let recipe = Recipe::from_str(
            &format!(
                r#"
[package]
id = "org.atrium.demo"
kind = "app"
version = "0.1.0"
license = "MIT"

[source]
url = "https://github.com/atrium-os/demo.git"
commit = "{hex40}"
lock_sha256 = "{hex64}"

[toolchain]
layers = ["rust@1.91.0"]
arch = "aarch64"

[build]
kind = "cargo"
manifest = "atrium.toml"
bins = ["demo"]
"#
            ),
            ValidateOpts::default(),
        )
        .unwrap();

        let runner = FreeBsdJailRunner::default();
        let (_plan, req) = runner
            .build_create_request(
                &recipe,
                "0123456789abcdef",
                true,
                "/atrium/toolchains/rust/bin/cargo",
                vec!["cargo".into(), "build".into()],
                "/build/src",
                &[],
            )
            .unwrap();

        assert_eq!(req.name, "system-fabrica-0123456789abcdef");
        assert_eq!(req.path, "/var/db/atrium/fabrica/0123456789abcdef/root");
        assert_eq!(req.network, JaildNetworkConfig::Isolated);
        assert_eq!(req.devfs_ruleset, 22);
        assert_eq!(req.syscall_profile.as_deref(), Some("develop"));
        assert_eq!(req.children_max, 0);
        assert!(!req.allow_mlock);
        assert!(!req.allow_tessera_keys);
        assert_eq!(
            req.rctl,
            Some(JaildRctlLimits {
                memoryuse_mb: Some(4096),
                pcpu: Some(400),
            })
        );
        let exec = req.exec.as_ref().unwrap();
        assert_eq!(exec.uid, FABRICA_UID);
        assert_eq!(exec.gid, FABRICA_GID);
        assert!(exec.groups.is_empty());
        assert!(exec.listen.is_empty());
        assert!(!exec.ready);

        // Verify JSON wire shape matches `portcullis/jaild/src/protocol.rs`.
        let wrapped = JaildRequest::CreateJail(req);
        let json: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&wrapped).unwrap()).unwrap();
        assert_eq!(json["kind"], "create_jail");
        assert_eq!(json["network"]["mode"], "isolated");
        assert_eq!(json["exec"]["uid"], 65058);
        assert_eq!(json["exec"]["gid"], 65058);
        assert_eq!(json["rctl"]["memoryuse_mb"], 4096);
        assert_eq!(json["rctl"]["pcpu"], 400);
        // Zero forbidden paths in mounts.
        for m in json["mounts"].as_array().unwrap() {
            let src = m["source"].as_str().unwrap();
            assert!(!src.starts_with("/atrium/sockets"), "{src}");
            assert!(!src.starts_with("/var/db/arca"), "{src}");
            assert!(!src.starts_with("/etc/atrium"), "{src}");
            assert!(!src.starts_with("/usr/home"), "{src}");
        }
    }
}
