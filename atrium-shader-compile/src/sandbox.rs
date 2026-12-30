//! Sandbox confinement and zero-GPU-fd verification for `atrium-shader-compile`.
//!
//! Execution order before reading a single byte of untrusted SPIR-V:
//! 1. `assert_no_gpu_fds()` — verifies no `/dev/atrium-gpu*` (or `/dev/dri`,
//!    `/dev/kfd`, or unexpected character device) descriptor was inherited.
//! 2. `close_extra_fds()` — closes any inherited descriptor `>= 3`.
//! 3. `set_limits()` — `getrlimit`-clamped `RLIMIT_CPU` (30s/35s), `RLIMIT_AS`
//!    (2 GiB on non-macOS), and `RLIMIT_CORE` (0). Never sets `RLIMIT_FSIZE = 0`.
//! 4. `platform_enter()` — FreeBSD `cap_enter()` + `cap_getmode()` check;
//!    Linux `PR_SET_NO_NEW_PRIVS` + Landlock deny-all with seccomp-BPF fallback
//!    returning `EACCES` on open/socket/exec/fork/ioctl when Landlock is
//!    disabled in the kernel.

use std::fmt;

/// Level of kernel confinement achieved by `enter()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Kernel-enforced confinement (Capsicum on FreeBSD, Landlock or seccomp-BPF on Linux).
    Full,
    /// Resource limits only (e.g. macOS development host).
    #[cfg_attr(target_os = "freebsd", allow(dead_code))]
    LimitsOnly,
}

/// Errors returned while verifying descriptors or entering the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// A GPU or unexpected character-device descriptor was inherited by the compiler.
    GpuFdInherited { fd: i32, detail: String },
    /// Failed to query/apply resource limits or kernel confinement.
    System(String),
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SandboxError::GpuFdInherited { fd, detail } => {
                write!(f, "inherited forbidden GPU/device fd {fd}: {detail}")
            }
            SandboxError::System(msg) => write!(f, "sandbox error: {msg}"),
        }
    }
}

impl std::error::Error for SandboxError {}

const CPU_SOFT_SECONDS: u64 = 30;
const CPU_HARD_SECONDS: u64 = 35;
#[cfg(all(unix, not(target_os = "macos")))]
const ADDRESS_SPACE_BYTES: u64 = 2u64 << 30;

/// Full pre-stdin confinement sequence: verify 0 GPU fds, close extra fds,
/// apply clamped rlimits, and enter kernel sandbox.
pub fn enter_all() -> Result<Level, SandboxError> {
    assert_no_gpu_fds()?;
    close_extra_fds();
    set_limits()?;
    platform_enter()
}

/// Returns `true` if `path` names a GPU device node (`/dev/atrium-gpu*`,
/// jail-rooted `.../dev/atrium-gpu*`, `/dev/dri*`, `/dev/kfd*`, or a path
/// containing `atrium-gpu<digit>` such as positive-control test fixtures).
///
/// Regular log files whose filename merely contains `"atrium-gpu-broker"`
/// (such as `/var/log/atrium/atrium-gpu-broker.log` inherited as stderr from
/// `atrium-gpu-brokerd`) are NOT GPU devices; every unexpected `S_IFCHR`
/// descriptor is separately rejected by the `fstat` check regardless of path.
fn is_forbidden_gpu_device_path(path: &str) -> bool {
    if path.starts_with("/dev/atrium-gpu")
        || path.contains("/dev/atrium-gpu")
        || path.starts_with("/dev/dri")
        || path.starts_with("/dev/kfd")
    {
        return true;
    }
    path.match_indices("atrium-gpu")
        .any(|(idx, _)| path[idx + "atrium-gpu".len()..].starts_with(|c: char| c.is_ascii_digit()))
}

/// Verify that no `/dev/atrium-gpu*` or unexpected character-device descriptor is open.
#[cfg(target_os = "linux")]
pub fn assert_no_gpu_fds() -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;

    let dir = std::fs::File::open("/proc/self/fd")
        .map_err(|e| SandboxError::System(format!("open /proc/self/fd: {e}")))?;
    let self_fd = dir.as_raw_fd();
    drop(dir);

    let entries = std::fs::read_dir("/proc/self/fd")
        .map_err(|e| SandboxError::System(format!("read_dir /proc/self/fd: {e}")))?;
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(fd) = name.parse::<i32>() else {
            continue;
        };
        if fd == self_fd {
            continue;
        }
        let target_str = match std::fs::read_link(entry.path()) {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(_) => continue,
        };
        if target_str.ends_with("/fd") && target_str.starts_with("/proc/") {
            continue;
        }
        if is_forbidden_gpu_device_path(&target_str) {
            return Err(SandboxError::GpuFdInherited {
                fd,
                detail: target_str,
            });
        }
        let mut st: libc::stat = {
            // SAFETY: `libc::stat` is a plain C struct where all-zero is a valid initial state
            // immediately overwritten by `libc::fstat`.
            unsafe { std::mem::zeroed() }
        };
        // SAFETY: `fstat` writes into our valid stack `st` for an open fd.
        let rc = unsafe { libc::fstat(fd, &mut st) };
        if rc == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFCHR {
            let allowed = matches!(
                target_str.as_str(),
                "/dev/null" | "/dev/zero" | "/dev/urandom" | "/dev/tty"
            ) || target_str.starts_with("/dev/pts/");
            if !allowed {
                return Err(SandboxError::GpuFdInherited {
                    fd,
                    detail: format!("unexpected char device {target_str}"),
                });
            }
        }
    }
    Ok(())
}

/// Verify that no `/dev/atrium-gpu*` or unexpected character-device descriptor is open on FreeBSD.
#[cfg(target_os = "freebsd")]
pub fn assert_no_gpu_fds() -> Result<(), SandboxError> {
    fn stat_dev_ino(path: &std::ffi::CStr) -> Option<(libc::dev_t, libc::ino_t)> {
        // SAFETY: `libc::stat` is a plain C struct overwritten by `libc::stat()`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is a valid NUL-terminated C string and `st` is valid for writes.
        if unsafe { libc::stat(path.as_ptr(), &mut st) } == 0 {
            Some((st.st_dev, st.st_ino))
        } else {
            None
        }
    }

    let null_id = stat_dev_ino(c"/dev/null");
    let zero_id = stat_dev_ino(c"/dev/zero");

    // Scan up to 65,536 descriptors (clamped to the process's actual descriptor
    // table size) so high-numbered inherited GPU fds above 4096 are still caught.
    // SAFETY: `getdtablesize` takes no arguments and returns the descriptor table limit.
    let scan_end = unsafe { libc::getdtablesize() }.clamp(64, 65_536);

    for fd in 0..scan_end {
        // SAFETY: `fcntl(fd, F_GETFD)` probes whether `fd` is open without side effects.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            continue;
        }
        // Query path via F_KINFO (works with zero /proc or fdescfs mount).
        // SAFETY: `kinfo_file` is a plain C struct; `kf_structsize` is initialized below.
        let mut kf: libc::kinfo_file = unsafe { std::mem::zeroed() };
        kf.kf_structsize = std::mem::size_of::<libc::kinfo_file>() as libc::c_int;
        // SAFETY: `kf` is valid for writes of `kf_structsize` bytes by `F_KINFO`.
        if unsafe { libc::fcntl(fd, libc::F_KINFO, &mut kf) } == 0 {
            // SAFETY: `kf_path` is a fixed-size `[c_char; PATH_MAX]` array in `kf`; every
            // `c_char` is a single byte regardless of arch signedness (`i8` amd64 / `u8` arm64).
            let raw = unsafe {
                std::slice::from_raw_parts(kf.kf_path.as_ptr().cast::<u8>(), kf.kf_path.len())
            };
            let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let path_str = String::from_utf8_lossy(&raw[..nul]);
            if is_forbidden_gpu_device_path(&path_str) {
                return Err(SandboxError::GpuFdInherited {
                    fd,
                    detail: path_str.into_owned(),
                });
            }
        }

        // Fail closed on any unexpected character device (every /dev/atrium-gpu* node is S_IFCHR).
        // SAFETY: `libc::stat` is a plain C struct overwritten by `libc::fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `st` is valid for writes by `fstat`.
        let rc = unsafe { libc::fstat(fd, &mut st) };
        if rc == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFCHR {
            // SAFETY: `isatty` takes an open fd and returns 1 for terminals, 0 otherwise.
            let is_tty = unsafe { libc::isatty(fd) } == 1;
            let id = (st.st_dev, st.st_ino);
            let allowed = is_tty || Some(id) == null_id || Some(id) == zero_id;
            if !allowed {
                return Err(SandboxError::GpuFdInherited {
                    fd,
                    detail: "unexpected character device descriptor".to_string(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
pub fn assert_no_gpu_fds() -> Result<(), SandboxError> {
    Ok(())
}

/// Close every inherited file descriptor `>= 3` after GPU-fd verification.
#[cfg(target_os = "freebsd")]
pub fn close_extra_fds() {
    // SAFETY: `closefrom(3)` closes all fds >= 3, preserving stdin/stdout/stderr.
    unsafe {
        libc::closefrom(3);
    }
}

#[cfg(target_os = "linux")]
pub fn close_extra_fds() {
    let mut to_close = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            if let Some(fd) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            {
                if fd >= 3 {
                    to_close.push(fd);
                }
            }
        }
    }
    for fd in to_close {
        // SAFETY: closing extra fds >= 3; EBADF (e.g. closed dir_fd) is harmless.
        unsafe {
            libc::close(fd);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
pub fn close_extra_fds() {}

/// Apply `getrlimit`-clamped CPU, address-space, and core-dump limits.
#[cfg(unix)]
pub fn set_limits() -> Result<(), SandboxError> {
    fn clamp_set(res: libc::c_int, soft: u64, hard: u64, name: &str) -> Result<(), SandboxError> {
        let mut cur = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` writes into our stack `cur` struct.
        if unsafe { libc::getrlimit(res as _, &mut cur) } != 0 {
            return Err(SandboxError::System(format!(
                "getrlimit({name}): {}",
                std::io::Error::last_os_error()
            )));
        }
        let new_max = (hard as libc::rlim_t).min(cur.rlim_max);
        let new_cur = (soft as libc::rlim_t).min(new_max);
        let lim = libc::rlimit {
            rlim_cur: new_cur,
            rlim_max: new_max,
        };
        // SAFETY: `setrlimit` reads our stack `lim` struct; clamped <= cur.rlim_max.
        if unsafe { libc::setrlimit(res as _, &lim) } != 0 {
            return Err(SandboxError::System(format!(
                "setrlimit({name}): {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    clamp_set(
        libc::RLIMIT_CPU as _,
        CPU_SOFT_SECONDS,
        CPU_HARD_SECONDS,
        "RLIMIT_CPU",
    )?;
    #[cfg(not(target_os = "macos"))]
    clamp_set(
        libc::RLIMIT_AS as _,
        ADDRESS_SPACE_BYTES,
        ADDRESS_SPACE_BYTES,
        "RLIMIT_AS",
    )?;
    clamp_set(libc::RLIMIT_CORE as _, 0, 0, "RLIMIT_CORE")?;
    Ok(())
}

#[cfg(not(unix))]
pub fn set_limits() -> Result<(), SandboxError> {
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn platform_enter() -> Result<Level, SandboxError> {
    // SAFETY: `cap_enter` takes no arguments and irreversibly enters Capsicum capability mode.
    if unsafe { libc::cap_enter() } != 0 {
        return Err(SandboxError::System(format!(
            "cap_enter: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut mode: libc::c_uint = 0;
    // SAFETY: `cap_getmode` writes the current capability mode flag into `mode`.
    if unsafe { libc::cap_getmode(&mut mode) } != 0 || mode == 0 {
        return Err(SandboxError::System(
            "cap_getmode verification failed after cap_enter".to_string(),
        ));
    }
    Ok(Level::Full)
}

#[cfg(target_os = "linux")]
fn platform_enter() -> Result<Level, SandboxError> {
    // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` takes integer arguments only.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(SandboxError::System(format!(
            "PR_SET_NO_NEW_PRIVS: {}",
            std::io::Error::last_os_error()
        )));
    }
    // Always layer both Landlock (FS/net) and seccomp-BPF (ioctl/socket/exec/clone/open)
    // so Landlock success never skips the syscall denylist.
    let ll = landlock_deny_all()?;
    let sc = seccomp_deny_escape()?;
    if sc == Level::Full {
        Ok(Level::Full)
    } else {
        Ok(ll)
    }
}

#[cfg(target_os = "linux")]
fn landlock_deny_all() -> Result<Level, SandboxError> {
    const CREATE_RULESET_VERSION: u32 = 1;
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    // SAFETY: version query (null attr, size 0) is the documented Landlock ABI probe.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if abi < 1 {
        return Ok(Level::LimitsOnly);
    }
    let mut fs: u64 = (1 << 13) - 1;
    if abi >= 2 {
        fs |= 1 << 13;
    }
    if abi >= 3 {
        fs |= 1 << 14;
    }
    if abi >= 5 {
        fs |= 1 << 15;
    }
    let attr = RulesetAttr {
        handled_access_fs: fs,
        handled_access_net: if abi >= 4 { 0b11 } else { 0 },
    };
    let size = if abi >= 4 { 16usize } else { 8usize };
    // SAFETY: `attr` outlives the syscall and `size` covers only valid fields of `RulesetAttr`.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            size,
            0u32,
        )
    };
    if fd < 0 {
        return Err(SandboxError::System(format!(
            "landlock_create_ruleset: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `fd` is the valid ruleset descriptor created above.
    let r = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd as libc::c_int, 0u32) };
    let err = std::io::Error::last_os_error();
    // SAFETY: `fd` is owned locally and closed immediately after restrict_self.
    unsafe { libc::close(fd as libc::c_int) };
    if r != 0 {
        return Err(SandboxError::System(format!(
            "landlock_restrict_self: {err}"
        )));
    }
    Ok(Level::Full)
}

/// Seccomp-BPF fallback for Linux kernels without Landlock enabled.
///
/// Returns `EACCES` on filesystem opens, socket creation/binding/connect,
/// process execution/fork/clone, `ioctl`, `ptrace`, `mount`, and `unshare`.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn seccomp_deny_escape() -> Result<Level, SandboxError> {
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const DENY_EACCES: u32 = SECCOMP_RET_ERRNO | (libc::EACCES as u32);

    #[cfg(target_arch = "x86_64")]
    const EXPECTED_AUDIT_ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const EXPECTED_AUDIT_ARCH: u32 = 0xc000_00b7;

    // Canonical Linux syscall numbers for openat2 (437) and clone3 (435) on x86_64/aarch64.
    const SYS_OPENAT2: i64 = 437;
    const SYS_CLONE3: i64 = 435;

    let mut denied: Vec<u32> = vec![
        libc::SYS_openat as u32,
        SYS_OPENAT2 as u32,
        libc::SYS_socket as u32,
        libc::SYS_socketpair as u32,
        libc::SYS_connect as u32,
        libc::SYS_bind as u32,
        libc::SYS_listen as u32,
        libc::SYS_accept as u32,
        libc::SYS_accept4 as u32,
        libc::SYS_execve as u32,
        libc::SYS_execveat as u32,
        libc::SYS_ioctl as u32,
        libc::SYS_ptrace as u32,
        libc::SYS_mount as u32,
        libc::SYS_unshare as u32,
        libc::SYS_clone as u32,
        SYS_CLONE3 as u32,
    ];
    #[cfg(target_arch = "x86_64")]
    {
        denied.push(libc::SYS_open as u32);
        denied.push(libc::SYS_creat as u32);
        denied.push(libc::SYS_fork as u32);
        denied.push(libc::SYS_vfork as u32);
    }

    #[repr(C)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    let k = denied.len();
    let mut filter = Vec::with_capacity(6 + k);
    // 0: load seccomp_data.arch (offset 4)
    filter.push(SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: 4,
    });
    // 1: if arch == EXPECTED_AUDIT_ARCH skip deny at 2 -> jump to 3
    filter.push(SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 1,
        jf: 0,
        k: EXPECTED_AUDIT_ARCH,
    });
    // 2: arch mismatch -> EACCES
    filter.push(SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: DENY_EACCES,
    });
    // 3: load seccomp_data.nr (offset 0)
    filter.push(SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: 0,
    });
    // 4..4+k: compare against each denied syscall; on match jump to DENY at 4+k+1
    for (i, &nr) in denied.iter().enumerate() {
        let jt = (k - i) as u8;
        filter.push(SockFilter {
            code: BPF_JMP_JEQ_K,
            jt,
            jf: 0,
            k: nr,
        });
    }
    // 4+k: allow stdio / memory / exit syscalls
    filter.push(SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });
    // 4+k+1: deny with EACCES
    filter.push(SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: DENY_EACCES,
    });

    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    // SAFETY: `prog` points to our valid, bounded `filter` BPF program and
    // `PR_SET_NO_NEW_PRIVS` was already enabled above.
    let rc = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &prog as *const SockFprog,
            0,
            0,
        )
    };
    if rc == 0 {
        return Ok(Level::Full);
    }
    let err = std::io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EINVAL)) {
        return Ok(Level::LimitsOnly);
    }
    Err(SandboxError::System(format!("PR_SET_SECCOMP: {err}")))
}

#[cfg(all(target_os = "linux", not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
fn seccomp_deny_escape() -> Result<Level, SandboxError> {
    Ok(Level::LimitsOnly)
}

#[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
fn platform_enter() -> Result<Level, SandboxError> {
    Ok(Level::LimitsOnly)
}

#[cfg(test)]
mod tests {
    use super::is_forbidden_gpu_device_path;

    #[test]
    fn broker_stderr_log_is_not_mistaken_for_gpu_device() {
        assert!(!is_forbidden_gpu_device_path(
            "/var/log/atrium/atrium-gpu-broker.log"
        ));
        assert!(is_forbidden_gpu_device_path("/dev/atrium-gpu0"));
        assert!(is_forbidden_gpu_device_path("/dev/atrium-gpu0ctl"));
        assert!(is_forbidden_gpu_device_path(
            "/var/lib/atrium/jails/atrium-gpu-broker/dev/atrium-gpu0"
        ));
        assert!(is_forbidden_gpu_device_path("/dev/dri/renderD128"));
        assert!(is_forbidden_gpu_device_path("/dev/kfd"));
    }
}
