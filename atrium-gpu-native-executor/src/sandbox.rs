//! Pre-Capsicum startup, descriptor hygiene, bounded AOT archive loading,
//! FreeBSD Capsicum confinement, and read-only share fd creation.
//!
//! All filesystem path opens happen strictly single-threaded before kernel
//! confinement is entered. Every `unsafe` block carries a `// SAFETY:` comment.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use atrium_gpu_native_proto::{AotArchive, MAX_AOT_ARCHIVE_BYTES};

/// Return `true` iff `fd` is open and refers to a character device (`S_IFCHR`).
pub fn is_char_device(fd: RawFd) -> bool {
    if fd < 0 {
        return false;
    }
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is a plain-old-data C struct valid when zeroed.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `fstat` writes to the valid stack-allocated `st` pointer and
    // safely returns `-1` (`EBADF`) if `fd` is not currently open.
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return false;
    }
    (st.st_mode & libc::S_IFMT) == libc::S_IFCHR
}

/// Return `true` iff `fd` is open and refers to a Unix socket (`S_IFSOCK`).
pub fn is_unix_socket(fd: RawFd) -> bool {
    if fd < 0 {
        return false;
    }
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is a plain-old-data C struct valid when zeroed.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `fstat` writes to the valid stack-allocated `st` pointer.
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return false;
    }
    (st.st_mode & libc::S_IFMT) == libc::S_IFSOCK
}

/// Return `true` iff `fd` is currently an open file descriptor (`fstat(fd) == 0`).
pub fn fd_is_open(fd: RawFd) -> bool {
    if fd < 0 {
        return false;
    }
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is a plain-old-data C struct valid when zeroed.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `fstat` writes to the valid stack-allocated `st` pointer.
    unsafe { libc::fstat(fd, &mut st) == 0 }
}

/// Open, bound-check, read, and verify a read-only `AotArchive` file.
///
/// Enforces `O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK`, `fstat(S_IFREG)`,
/// and `size <= MAX_AOT_ARCHIVE_BYTES` before reading so FIFOs never block.
pub fn load_aot_archive(path: &Path) -> Result<AotArchive, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open AOT archive {}: {e}", path.display()))?;

    let meta = file
        .metadata()
        .map_err(|e| format!("fstat AOT archive {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "AOT archive {} is not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_AOT_ARCHIVE_BYTES as u64 {
        return Err(format!(
            "AOT archive {} size {} exceeds cap {}",
            path.display(),
            meta.len(),
            MAX_AOT_ARCHIVE_BYTES
        ));
    }

    let mut bytes = Vec::with_capacity(meta.len() as usize);
    let mut limited = (&mut file).take((MAX_AOT_ARCHIVE_BYTES as u64) + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read AOT archive {}: {e}", path.display()))?;
    if bytes.len() > MAX_AOT_ARCHIVE_BYTES {
        return Err(format!(
            "AOT archive {} grew beyond cap {}",
            path.display(),
            MAX_AOT_ARCHIVE_BYTES
        ));
    }
    drop(file);

    AotArchive::decode(&bytes)
        .map_err(|e| format!("decode AOT archive {}: {e}", path.display()))
}

/// Safely unlink a stale Unix socket path before `UnixListener::bind`.
///
/// Refuses to unlink regular files, directories, symlinks, sockets owned by a
/// different effective uid, or actively listening sockets. Opens the parent
/// directory with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and uses `fstatat` +
/// `unlinkat` to narrow TOCTOU races.
pub fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path {} has no file name", path.display()),
        )
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let cparent = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "parent path contains NUL"))?;
    let cname = CString::new(file_name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket name contains NUL"))?;

    // SAFETY: `cparent` is a valid NUL-terminated C string; `open` returns a
    // fresh directory descriptor or `-1` on error.
    let dir_raw = unsafe {
        libc::open(
            cparent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `dir_raw >= 0` is a freshly opened owned directory descriptor.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };

    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and valid when zeroed.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `dir_fd` is open, `cname` is NUL-terminated, and `&mut st` is valid.
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            cname.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to unlink non-socket path {}", path.display()),
        ));
    }
    // SAFETY: `geteuid` has no preconditions or failure modes.
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to unlink socket {} owned by uid {} (euid {})",
                path.display(),
                st.st_uid,
                euid
            ),
        ));
    }

    // Never unlink an actively listening socket: require `ConnectionRefused`.
    match UnixStream::connect(path) {
        Ok(_stream) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "refusing to unlink active listening socket {}",
                    path.display()
                ),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }

    // Re-check `(st_dev, st_ino)` and ownership on `dir_fd` immediately before `unlinkat`.
    let mut st2: libc::stat = {
        // SAFETY: `libc::stat` is POD and valid when zeroed.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `dir_fd` is open, `cname` is NUL-terminated, and `&mut st2` is valid.
    let rc2 = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            cname.as_ptr(),
            &mut st2,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc2 != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }
    if (st2.st_mode & libc::S_IFMT) != libc::S_IFSOCK
        || st2.st_uid != euid
        || st2.st_dev != st.st_dev
        || st2.st_ino != st.st_ino
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "socket path {} changed concurrently before unlink",
                path.display()
            ),
        ));
    }

    // SAFETY: `dir_fd` is an open directory descriptor and `cname` is NUL-terminated.
    let urc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), cname.as_ptr(), 0) };
    if urc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

/// Close every open file descriptor `>= 3` not present in `keep`.
///
/// Never calls `closefrom(3)` blindly so explicitly kept descriptors
/// (`gpu_fd`, `cache_dirfd`, `listener_fd`) stay intact.
pub fn close_unexpected_fds(keep: &[RawFd]) {
    #[cfg(target_os = "freebsd")]
    {
        let max_keep = keep.iter().copied().filter(|&fd| fd >= 3).max().unwrap_or(2);
        for fd in 3..=max_keep {
            if keep.contains(&fd) {
                continue;
            }
            if fd_is_open(fd) {
                // SAFETY: `fd >= 3` is open and not in the caller's keep-set, so no
                // Rust owner holds it; closing it drops leaked inherited descriptors.
                let _ = unsafe { libc::close(fd) };
            }
        }
        if let Some(start) = max_keep.checked_add(1) {
            // SAFETY: Every kept descriptor is `<= max_keep < start`, so no Rust
            // owner holds any fd `>= start`.
            unsafe { libc::closefrom(start) };
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
            let mut to_close = Vec::new();
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Ok(fd) = name.parse::<RawFd>() {
                        if fd >= 3 && !keep.contains(&fd) {
                            to_close.push(fd);
                        }
                    }
                }
            }
            // `entries.flatten()` has dropped `/proc/self/fd`'s own dirfd here.
            for fd in to_close {
                if fd_is_open(fd) {
                    // SAFETY: `fd >= 3` is open and not in the caller's keep-set, so no
                    // Rust owner holds it; closing it drops leaked inherited descriptors.
                    let _ = unsafe { libc::close(fd) };
                }
            }
            return;
        }
        close_unexpected_fds_scan(keep);
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        close_unexpected_fds_scan(keep);
    }
}

#[cfg(not(target_os = "freebsd"))]
fn close_unexpected_fds_scan(keep: &[RawFd]) {
    let max_fd = query_max_fd().min(65_536);
    for fd in 3..max_fd {
        if keep.contains(&fd) {
            continue;
        }
        if fd_is_open(fd) {
            // SAFETY: `fd >= 3` is open and not in the caller's keep-set, so no
            // Rust owner holds it; closing it drops leaked inherited descriptors.
            let _ = unsafe { libc::close(fd) };
        }
    }
}

#[cfg(not(target_os = "freebsd"))]
fn query_max_fd() -> RawFd {
    // SAFETY: `sysconf(_SC_OPEN_MAX)` has no preconditions and returns -1 on error.
    let lim = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    if lim <= 3 {
        1024
    } else if lim > i32::MAX as libc::c_long {
        65_536
    } else {
        lim as RawFd
    }
}

/// Enter FreeBSD Capsicum confinement for `--backend gpu`.
///
/// Restricts `gpu_fd` to `CLIENT_DEVICE_IOCTLS` via `atrium_gpu::amd::enter_capsicum`,
/// enters capability mode, and verifies `cap_getmode` confirms confinement.
#[cfg(target_os = "freebsd")]
pub fn enter_confinement_gpu(gpu_fd: RawFd) -> Result<(), String> {
    atrium_gpu::amd::enter_capsicum(gpu_fd)
        .map_err(|e| format!("enter_capsicum(gpu_fd={gpu_fd}) failed: {e}"))?;
    verify_freebsd_cap_mode()
}

/// Enter FreeBSD Capsicum confinement for `--backend cpu --transport stdin`.
#[cfg(target_os = "freebsd")]
pub fn enter_confinement_cpu() -> Result<(), String> {
    // SAFETY: `cap_enter()` takes no arguments and irreversibly places the
    // process into Capsicum capability mode.
    let rc = unsafe { libc::cap_enter() };
    if rc != 0 {
        return Err(format!("cap_enter failed: {}", io::Error::last_os_error()));
    }
    verify_freebsd_cap_mode()
}

/// Non-FreeBSD stub for `--backend cpu` confinement (host CI mode).
#[cfg(not(target_os = "freebsd"))]
pub fn enter_confinement_cpu() -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn verify_freebsd_cap_mode() -> Result<(), String> {
    let mut mode: libc::c_uint = 0;
    // SAFETY: `cap_getmode` writes a `c_uint` to the valid stack reference `&mut mode`.
    let rc = unsafe { libc::cap_getmode(&mut mode) };
    if rc != 0 {
        return Err(format!(
            "cap_getmode verification failed: {}",
            io::Error::last_os_error()
        ));
    }
    if mode == 0 {
        return Err("cap_getmode reported process is NOT in capability mode".into());
    }
    Ok(())
}

/// Create a read-only sealed anonymous memory-backed file descriptor containing
/// `bytes` for `ExportShare` in `--backend cpu` over Unix sockets (`SCM_RIGHTS`).
///
/// On both Linux and FreeBSD this uses `memfd_create(MFD_CLOEXEC | MFD_ALLOW_SEALING)`
/// and seals the descriptor (`F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`).
/// Fails closed on any error or unsupported platform — never returns an unsealed
/// writable descriptor to a peer.
pub fn create_readonly_share_fd(bytes: &[u8]) -> io::Result<OwnedFd> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let name = CString::new("atrium-gpu-native-share")
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid memfd name"))?;
        // SAFETY: `name` is a valid NUL-terminated C string; `memfd_create`
        // returns a fresh owned file descriptor or `-1` on error.
        let raw = unsafe {
            libc::memfd_create(
                name.as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw >= 0` is a freshly created fd owned exclusively here.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut file = File::from(owned);
        file.write_all(bytes)?;
        file.seek(SeekFrom::Start(0))?;
        let seals = libc::F_SEAL_WRITE
            | libc::F_SEAL_SHRINK
            | libc::F_SEAL_GROW
            | libc::F_SEAL_SEAL;
        // SAFETY: `file.as_raw_fd()` is valid and open; `F_ADD_SEALS` seals the memfd
        // against all future writes, truncations, growths, and seal changes.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from(file))
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let _ = bytes;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "sealed read-only share fd is unsupported on this platform",
        ))
    }
}
