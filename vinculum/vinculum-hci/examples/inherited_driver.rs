//! Root-side listener handoff helper for FreeBSD controller-isolation gates:
//! binds `<socket_path>` as root with group `<socket_gid>` (mode 0660), drops
//! privileges to `<driver_uid>:<driver_gid>`, places the listening socket at
//! fd 3 (as `jaild` does), and execs `<bin> [args...]`.

use std::ffi::CString;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;

fn die(msg: &str) -> ! {
    eprintln!("inherited_driver: {msg}");
    std::process::exit(2);
}

fn check_rc(rc: libc::c_int, what: &str) {
    if rc != 0 {
        die(&format!("{what}: {}", io::Error::last_os_error()));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some((sock_path, rest)) = args.get(1).zip(args.get(2..)) else {
        die("usage: inherited_driver SOCKET_PATH SOCKET_GID DRIVER_UID DRIVER_GID BIN [ARGS...]");
    };
    if rest.len() < 4 {
        die("usage: inherited_driver SOCKET_PATH SOCKET_GID DRIVER_UID DRIVER_GID BIN [ARGS...]");
    }
    let sock_gid: libc::gid_t = rest[0].parse().unwrap_or_else(|_| die("invalid SOCKET_GID"));
    let driver_uid: libc::uid_t = rest[1].parse().unwrap_or_else(|_| die("invalid DRIVER_UID"));
    let driver_gid: libc::gid_t = rest[2].parse().unwrap_or_else(|_| die("invalid DRIVER_GID"));
    let bin = &rest[3];
    let exec_args = &rest[3..];

    let _ = std::fs::remove_file(sock_path);
    // SAFETY: Create the socket node 0o600 (root-only) atomically at bind(2)
    // before setting group ownership and opening group permissions to 0o660.
    let old_umask = unsafe { libc::umask(0o177) };
    let bind_res = UnixListener::bind(sock_path);
    // SAFETY: Restores the process umask immediately after bind(2).
    unsafe {
        libc::umask(old_umask);
    }
    let listener = bind_res.unwrap_or_else(|e| die(&format!("bind {sock_path}: {e}")));
    let c_path = CString::new(Path::new(sock_path).as_os_str().as_bytes())
        .unwrap_or_else(|_| die("NUL in socket path"));
    // SAFETY: `c_path` is a valid NUL-terminated string; uid 0 owns the root-published socket.
    check_rc(unsafe { libc::chown(c_path.as_ptr(), 0, sock_gid) }, "chown");
    std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o660))
        .unwrap_or_else(|e| die(&format!("chmod {sock_path}: {e}")));

    let raw_fd = listener.as_raw_fd();
    if raw_fd != 3 {
        // SAFETY: `raw_fd` is an open listening Unix socket owned by `listener`.
        if unsafe { libc::dup2(raw_fd, 3) } < 0 {
            die(&format!("dup2: {}", io::Error::last_os_error()));
        }
        drop(listener);
    } else {
        std::mem::forget(listener);
    }
    // SAFETY: fd 3 is the listening socket we are handing across execve.
    if unsafe { libc::fcntl(3, libc::F_SETFD, 0) } < 0 {
        die(&format!("fcntl(FD_CLOEXEC): {}", io::Error::last_os_error()));
    }

    let groups = [driver_gid];
    // SAFETY: `groups` is a 1-element slice of valid `gid_t` values.
    check_rc(
        unsafe { libc::setgroups(groups.len() as _, groups.as_ptr()) },
        "setgroups",
    );
    // SAFETY: dropping supplementary, group, and user privileges in order as root.
    check_rc(unsafe { libc::setgid(driver_gid) }, "setgid");
    // SAFETY: dropping user privilege to `driver_uid`.
    check_rc(unsafe { libc::setuid(driver_uid) }, "setuid");

    // Verify privilege drop took effect.
    // SAFETY: `getuid`/`geteuid`/`getgid`/`getegid` have no preconditions.
    let (ruid, euid, rgid, egid) = unsafe {
        (
            libc::getuid(),
            libc::geteuid(),
            libc::getgid(),
            libc::getegid(),
        )
    };
    if ruid != driver_uid || euid != driver_uid || rgid != driver_gid || egid != driver_gid {
        die("privilege drop verification failed");
    }

    let c_bin = CString::new(bin.as_str()).unwrap_or_else(|_| die("NUL in binary path"));
    let c_args: Vec<CString> = exec_args
        .iter()
        .map(|s| CString::new(s.as_str()).unwrap_or_else(|_| die("NUL in arg")))
        .collect();
    let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null());

    // SAFETY: `c_bin` and `ptrs` are valid NUL-terminated strings ending with NULL.
    unsafe { libc::execv(c_bin.as_ptr(), ptrs.as_ptr()) };
    die(&format!("execv {bin}: {}", io::Error::last_os_error()));
}
