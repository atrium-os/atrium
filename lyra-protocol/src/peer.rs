//! The uid of the process at the other end of a Unix socket, from the kernel
//! (`getpeereid(2)` on FreeBSD and macOS, `SO_PEERCRED` on Linux). lyrad uses it
//! to accept only choragusd on its socket (lyra-v1.md §3).

use std::io;
use std::os::fd::RawFd;

#[cfg(target_os = "linux")]
pub fn peer_uid(fd: RawFd) -> io::Result<u32> {
    // SAFETY: `libc::ucred` is a plain C struct of integer fields; all-zero is valid.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` points to a valid writable `libc::ucred` of size `len`.
    let rc = unsafe {
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut _, &mut len)
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) < std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short SO_PEERCRED"));
    }
    Ok(cred.uid)
}

#[cfg(not(target_os = "linux"))]
pub fn peer_uid(fd: RawFd) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `uid` and `gid` are valid, aligned writable pointers.
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// The uid of a user name, from the password database.
pub fn uid_of(name: &str) -> Option<u32> {
    let c = std::ffi::CString::new(name).ok()?;
    // SAFETY: `sysconf(_SC_GETPW_R_SIZE_MAX)` is thread-safe and takes no pointers.
    let init = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if init > 0 { (init as usize).clamp(1024, 65536) } else { 4096 };
    loop {
        let mut buf = vec![0u8; buf_len];
        // SAFETY: `libc::passwd` is a C struct; zero-initialization before `getpwnam_r` overwrites it is valid.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `c` is NUL-terminated, `pwd`/`res` are valid out-params, and `buf` has `buf_len` writable bytes.
        let rc = unsafe {
            libc::getpwnam_r(
                c.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut res,
            )
        };
        if rc == libc::ERANGE {
            if buf_len >= 1024 * 1024 {
                return None;
            }
            buf_len *= 2;
            continue;
        }
        if rc != 0 || res.is_null() {
            return None;
        }
        return Some(pwd.pw_uid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn a_socketpair_peer_is_ourselves() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        // SAFETY: `getuid()` takes no pointers and cannot fail.
        assert_eq!(peer_uid(a.as_raw_fd()).unwrap(), unsafe { libc::getuid() });
    }

    #[test]
    fn uid_of_handles_invalid_and_missing_names() {
        assert_eq!(uid_of("bad\0name"), None);
        assert_eq!(uid_of("definitely_nonexistent_atrium_user_99999"), None);
        assert_eq!(uid_of("root"), Some(0));
    }
}
