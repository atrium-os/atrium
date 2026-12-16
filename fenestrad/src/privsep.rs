//! fenestrad as `_fenestra` (fenestra.md §11.3).
//!
//! What needs root is done first, as root: the mint socket is bound in
//! root's directory. Then fenestrad drops to its own user ([`drop_to`]),
//! connects to frescod as that user (frescod takes its uid, not root's),
//! and everything that reads a peer's bytes (mint requests, frescod's
//! records, sessions' records) runs there.
//!
//! Session jails need jaild, which takes only root callers. With `--jaild`,
//! fenestrad first forks, before it opens anything else, ([`jailer::split`]): the root side keeps nothing
//! but jaild and a socket to the unprivileged side, and answers two fixed
//! 32-byte requests on it, `START` (with the session's link and mint
//! sockets attached) and `STOP PORT`. The session's arguments, its jail's
//! network and its uid are the root side's own; the unprivileged side can
//! ask for a jail but not say what goes in it, and it may hold at most
//! [`jailer::MAX_RUNNING`] at once. The root side ends with the other.

use std::ffi::CString;

/// A system user to run as.
#[derive(Clone, Debug)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

/// Look up `(uid, gid)` for `name` using reentrant `getpwnam_r`.
fn getpwnam_uid_gid(name: &str) -> Result<(u32, u32), String> {
    let c = CString::new(name).map_err(|_| format!("{name}: not a user name"))?;
    // SAFETY: an all-zero passwd struct is valid to pass as an out-parameter to getpwnam_r.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `c` is NUL-terminated, and `pwd`, `buf`, and `result` are valid
        // exclusive buffers of the given length for the reentrant `getpwnam_r` call.
        let rc = unsafe {
            libc::getpwnam_r(
                c.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 {
            return Err(format!("no user {name}: {}", std::io::Error::from_raw_os_error(rc)));
        }
        if result.is_null() {
            return Err(format!("no user {name}"));
        }
        return Ok((pwd.pw_uid, pwd.pw_gid));
    }
}

/// `name` from the password database (non-root uid/gid required).
pub fn lookup(name: &str) -> Result<User, String> {
    let (uid, gid) = getpwnam_uid_gid(name)?;
    if !is_non_root_uid_gid(uid, gid) {
        return Err(format!("{name} is root"));
    }
    Ok(User { name: name.into(), uid, gid })
}

/// Become `u` for good: only its own group, then its gid, then its uid,
/// and check from the kernel that every id took and root is out of reach.
pub fn drop_to(u: &User) -> Result<(), String> {
    let g = u.gid as libc::gid_t;
    // SAFETY: plain syscalls on this process's credentials; setgroups reads
    // one gid from `g`.
    unsafe {
        if libc::setgroups(1, &g) != 0 {
            return Err(format!("setgroups: {}", std::io::Error::last_os_error()));
        }
        if libc::setgid(g) != 0 {
            return Err(format!("setgid: {}", std::io::Error::last_os_error()));
        }
        if libc::setuid(u.uid) != 0 {
            return Err(format!("setuid: {}", std::io::Error::last_os_error()));
        }
    }
    // SAFETY: getters of this process's credentials.
    let (ruid, euid, rgid, egid) = unsafe { (libc::getuid(), libc::geteuid(), libc::getgid(), libc::getegid()) };
    if (ruid, euid, rgid, egid) != (u.uid, u.uid, g, g) {
        return Err(format!("still uid {ruid}/{euid} gid {rgid}/{egid} after the drop"));
    }
    let mut groups = [0 as libc::gid_t; 64];
    // SAFETY: getgroups writes at most groups.len() gids.
    let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
    let Ok(n) = usize::try_from(n) else {
        return Err("supplementary groups left after the drop".into());
    };
    if !groups_match_single_gid(&groups[..n], g) {
        return Err("supplementary groups left after the drop".into());
    }
    // SAFETY: an attempt that must fail.
    if unsafe { libc::setuid(0) } == 0 {
        return Err("root came back after the drop".into());
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
pub mod jailer {
    use std::collections::HashMap;
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::sync::Mutex;

    use crate::jail::{Jails, Running};

    /// Every request and answer is exactly this long, NUL-padded (room for
    /// `OK <uid> <user name>`).
    const MSG: usize = 64;
    /// Session jails the unprivileged side may hold at once: one with
    /// control, and one more while a take-over replaces it.
    pub const MAX_RUNNING: usize = 2;

    fn message(text: &str) -> [u8; MSG] {
        let mut m = [0u8; MSG];
        let b = text.as_bytes();
        m[..b.len().min(MSG)].copy_from_slice(&b[..b.len().min(MSG)]);
        m
    }

    fn text(m: &[u8]) -> Option<&str> {
        let end = crate::privsep::validate_privsep_msg_bytes(m)?;
        std::str::from_utf8(&m[..end]).ok()
    }

    /// The unprivileged side's handle on the root side.
    pub struct Jailer {
        sock: Mutex<OwnedFd>,
    }

    impl Jailer {
        fn ask(&self, req: &str, fds: &[BorrowedFd<'_>]) -> io::Result<String> {
            let s = self.sock.lock().unwrap_or_else(|e| e.into_inner());
            let raw: Vec<i32> = fds.iter().map(|f| f.as_raw_fd()).collect();
            atrium_fdpass::send(s.as_raw_fd(), &message(req), &raw)?;
            let mut buf = [0u8; MSG];
            let r = atrium_fdpass::recv(s.as_raw_fd(), &mut buf, 0)?;
            if r.n != MSG {
                return Err(io::Error::other("the jailer went"));
            }
            text(&buf).map(str::to_string).ok_or_else(|| io::Error::other("a garbled answer from the jailer"))
        }

        /// A session in a new jail; its port.
        pub fn start(&self, link: BorrowedFd<'_>, mint: BorrowedFd<'_>) -> io::Result<u16> {
            let a = self.ask("START", &[link, mint])?;
            match a.strip_prefix("OK ").and_then(|p| p.parse().ok()) {
                Some(port) => Ok(port),
                None => Err(io::Error::other(format!("jailer: {a}"))),
            }
        }

        pub fn stop(&self, port: u16) {
            let _ = self.ask(&format!("STOP {port}"), &[]);
        }

        /// The seat session's user, `(uid, name)`, as the root side reads
        /// it; None when no one is signed in at the seat or it can't say.
        pub fn seat(&self) -> Option<(u32, String)> {
            let a = self.ask("SEAT", &[]).ok()?;
            let (uid, name) = a.strip_prefix("OK ")?.split_once(' ')?;
            Some((uid.parse().ok()?, name.to_string()))
        }

        /// The jailed side's handle: the root side's socket is its stdin.
        pub fn from_stdin() -> Jailer {
            // SAFETY: fd 0 is the socket jaild gave this process, owned once.
            Jailer { sock: Mutex::new(unsafe { OwnedFd::from_raw_fd(0) }) }
        }
    }

    /// Fork. The child returns, as the side that will drop to `_fenestra`;
    /// the parent stays root, serves it with `jails` (made after the fork,
    /// so its threads are the parent's alone) and exits when it goes.
    /// Call before any thread starts.
    pub fn split(make: impl FnOnce() -> Jails, args: Vec<String>, seat: String) -> Jailer {
        let mut sv = [0i32; 2];
        // SAFETY: socketpair writes two descriptors into `sv`.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } != 0 {
            crate::die(format!("socketpair: {}", io::Error::last_os_error()));
        }
        // SAFETY: both are fresh descriptors of ours, each owned once.
        let (parent, child) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
        // SAFETY: getpid has no preconditions.
        let root_side = unsafe { libc::getpid() };
        // Both sides ignore SIGHUP (inherited across the fork): a stray
        // "reload" must not end every session.
        // SAFETY: SIG_IGN; no handler runs.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
        // SAFETY: no thread has started (the caller's promise), so the
        // child may run ordinary code after fork.
        let pid = unsafe { libc::fork() };
        match pid {
            -1 => crate::die(format!("fork: {}", io::Error::last_os_error())),
            0 => {
                drop(parent);
                // This side ends with the root side, even one killed
                // outright: no orphan holding the mint socket and frescod's
                // link. A root side already gone before this was set
                // leaves us adopted (by init or a reaper such as
                // daemon(8)): end now.
                let mut sig: libc::c_int = libc::SIGKILL;
                // SAFETY: procctl on our own pid with a pointer to a live int.
                let set = unsafe { libc::procctl(libc::P_PID, 0, libc::PROC_PDEATHSIG_CTL, (&mut sig as *mut libc::c_int).cast()) };
                // SAFETY: getppid has no preconditions.
                if set != 0 || unsafe { libc::getppid() } != root_side {
                    crate::die("the root side is gone");
                }
                Jailer { sock: Mutex::new(child) }
            }
            _ => {
                drop(child);
                // A stop (SIGTERM, SIGINT from rc or daemon(8)) goes to the
                // unprivileged side; its going ends `serve`, which takes
                // down every session jail before this exits.
                CHILD.store(pid, std::sync::atomic::Ordering::Relaxed);
                for s in [libc::SIGTERM, libc::SIGINT] {
                    // SAFETY: an all-zero sigaction is valid to fill; the
                    // handler only calls kill(2), which is
                    // async-signal-safe, and SA_RESTART resumes the recv
                    // the signal interrupts.
                    unsafe {
                        let mut sa: libc::sigaction = std::mem::zeroed();
                        sa.sa_sigaction = pass_on as extern "C" fn(libc::c_int) as usize as libc::sighandler_t;
                        sa.sa_flags = libc::SA_RESTART;
                        libc::sigemptyset(&mut sa.sa_mask);
                        libc::sigaction(s, &sa, std::ptr::null_mut());
                    }
                }
                serve(parent.as_fd(), &make(), &args, &seat);
                let mut st = 0;
                // SAFETY: reaps our own child.
                unsafe { libc::waitpid(pid, &mut st, 0) };
                std::process::exit(0)
            }
        }
    }

    /// The root side of a jailed fenestrad (fenestra.md §19b), for good:
    /// connects to frescod at `frescod` as `user` (in a child that drops to
    /// it first, so frescod sees `user`'s uid), then asks jaild for the
    /// unprivileged side's own jail ([`crate::jail::start_daemon`]): this
    /// side's socket as its stdio, `mint` (the bound mint socket) at fd 3
    /// and the frescod link at fd 4, `worker_args` after `--worker`. Then
    /// it serves that side as [`split`]'s root side does, and answers
    /// `SEAT` from `seat`. When either side goes, so does the other, and
    /// every session jail and the daemon's jail with them. Call before any
    /// thread starts.
    pub fn run_jailed(jaild: &str, make: impl FnOnce() -> Jails, args: Vec<String>, seat: String, user: &super::User, mint: OwnedFd, frescod: &str, worker_args: Vec<String>) -> ! {
        // SAFETY: SIG_IGN; no handler runs.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
        let link = connect_as(user, frescod).unwrap_or_else(|e| crate::die(format!("{frescod} as {}: {e}", user.name)));
        let mut sv = [0i32; 2];
        // SAFETY: socketpair writes two descriptors into `sv`.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } != 0 {
            crate::die(format!("socketpair: {}", io::Error::last_os_error()));
        }
        // SAFETY: both are fresh descriptors of ours, each owned once.
        let (mine, theirs) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
        let mut argv = vec!["--worker".to_string()];
        argv.extend(worker_args);
        let pd = crate::jail::start_daemon(jaild, user.uid, user.gid, theirs.as_fd(), &[mint.as_fd(), link.as_fd()], &argv)
            .unwrap_or_else(|e| crate::die(format!("fenestrad's jail: {e}")));
        // What it was given is its own now.
        drop((theirs, mint, link));
        eprintln!("fenestrad: the unprivileged side runs in jail {} as {}", crate::jail::DAEMON_NAME, user.name);
        WORKER_PD.store(pd.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
        for s in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: as in `split`: the handler only calls pdkill(2).
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = pass_on_pd as extern "C" fn(libc::c_int) as usize as libc::sighandler_t;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(s, &sa, std::ptr::null_mut());
            }
        }
        serve(mine.as_fd(), &make(), &args, &seat);
        // SAFETY: a procdesc we own; SIGKILL to the process it names.
        unsafe { libc::pdkill(pd.as_raw_fd(), libc::SIGKILL) };
        let _ = crate::jail::wait(&pd);
        if !crate::jail::end_daemon(jaild) {
            eprintln!("fenestrad: {} did not come apart; the next start takes it", crate::jail::DAEMON_NAME);
        }
        std::process::exit(0)
    }

    /// A socket to `path`, connected as `user`: a child drops to it,
    /// connects and passes the socket back, so the peer's credentials are
    /// `user`'s.
    fn connect_as(user: &super::User, path: &str) -> io::Result<OwnedFd> {
        let mut sv = [0i32; 2];
        // SAFETY: socketpair writes two descriptors into `sv`.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both are fresh descriptors of ours, each owned once.
        let (mine, theirs) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
        // SAFETY: no thread has started (the caller's promise); the child
        // drops, connects, sends and _exits.
        let pid = unsafe { libc::fork() };
        match pid {
            -1 => return Err(io::Error::last_os_error()),
            0 => {
                drop(mine);
                let code = match super::drop_to(user).map_err(io::Error::other).and_then(|()| std::os::unix::net::UnixStream::connect(path)) {
                    Ok(s) => i32::from(atrium_fdpass::send(theirs.as_raw_fd(), &message("LINK"), &[s.as_raw_fd()]).is_err()),
                    Err(e) => {
                        let _ = atrium_fdpass::send(theirs.as_raw_fd(), &message(&format!("ERR {e}")), &[]);
                        1
                    }
                };
                // SAFETY: ends the child without running the parent's
                // destructors or atexit handlers.
                unsafe { libc::_exit(code) }
            }
            _ => {}
        }
        drop(theirs);
        let mut buf = [0u8; MSG];
        let got = atrium_fdpass::recv(mine.as_raw_fd(), &mut buf, 1);
        let mut st = 0;
        // SAFETY: reaps our own child.
        unsafe { libc::waitpid(pid, &mut st, 0) };
        let got = got?;
        match (text(&buf), got.fds.into_iter().next()) {
            (Some("LINK"), Some(fd)) => Ok(fd),
            (Some(t), _) => Err(io::Error::other(t.to_string())),
            _ => Err(io::Error::other("no answer")),
        }
    }

    /// The jailed side's process descriptor, for [`pass_on_pd`].
    static WORKER_PD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

    /// The jailed root side's stop handler: the stop goes to the jail.
    extern "C" fn pass_on_pd(_: libc::c_int) {
        let pd = WORKER_PD.load(std::sync::atomic::Ordering::Relaxed);
        if pd >= 0 {
            // SAFETY: pdkill(2) is a plain syscall, async-signal-safe; `pd`
            // is our own procdesc.
            unsafe { libc::pdkill(pd, libc::SIGTERM) };
        }
    }

    /// The unprivileged side's pid, for [`pass_on`].
    static CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

    /// The root side's stop handler: the stop goes to the other side.
    extern "C" fn pass_on(_: libc::c_int) {
        let pid = CHILD.load(std::sync::atomic::Ordering::Relaxed);
        if pid > 0 {
            // SAFETY: kill(2) is async-signal-safe; `pid` is our own child.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }

    /// `OK <uid> <name>` for the seat session's user, read here as root.
    fn seat_user(seat: &str) -> String {
        let Some(name) = portcullis_peer::seat::active_at(seat) else { return "ERR no one at the seat".into() };
        if name.len() + 16 >= MSG || name.contains(' ') {
            return "ERR a name that does not fit".into();
        }
        // Whoever is at the seat, root too, as the unjailed check takes it.
        let Ok((uid, _)) = super::getpwnam_uid_gid(&name) else {
            return "ERR no such user".into();
        };
        format!("OK {uid} {name}")
    }

    /// Whether `fd` is a local (AF_UNIX) socket: all a session is given.
    fn unix_socket(fd: BorrowedFd<'_>) -> bool {
        // SAFETY: an all-zero sockaddr_storage is valid for getsockname to
        // fill; it writes at most `len` bytes.
        let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: getsockname on a descriptor we hold, into our buffer.
        let r = unsafe { libc::getsockname(fd.as_raw_fd(), (&mut ss as *mut libc::sockaddr_storage).cast(), &mut len) };
        r == 0 && i32::from(ss.ss_family) == libc::AF_UNIX
    }

    /// The root side: one request at a time until the other side goes.
    fn serve(sock: BorrowedFd<'_>, jails: &Jails, args: &[String], seat: &str) {
        let mut running: HashMap<u16, Running> = HashMap::new();
        loop {
            let mut buf = [0u8; MSG];
            let got = match atrium_fdpass::recv(sock.as_raw_fd(), &mut buf, 2) {
                Ok(r) if r.n == MSG => r,
                Ok(r) if r.n == 0 => break,
                Ok(_) => {
                    eprintln!("fenestrad[jailer]: a short request; ending");
                    break;
                }
                Err(e) => {
                    eprintln!("fenestrad[jailer]: {e}; ending");
                    break;
                }
            };
            running.retain(|_, r| r.alive());
            let answer = match (text(&buf), got.fds.as_slice()) {
                (Some("START"), [link, mint]) if !unix_socket(link.as_fd()) || !unix_socket(mint.as_fd()) => "ERR not local sockets".into(),
                (Some("START"), [link, mint]) if running.len() < MAX_RUNNING => match jails.start(link.as_fd(), mint.as_fd(), args) {
                    Ok(r) => {
                        let port = r.port;
                        running.insert(port, r);
                        format!("OK {port}")
                    }
                    Err(e) => {
                        eprintln!("fenestrad[jailer]: {e}");
                        "ERR the jail did not start".into()
                    }
                },
                (Some("START"), [_, _]) => "ERR too many sessions".into(),
                (Some("SEAT"), []) => seat_user(seat),
                (Some(t), []) if t.starts_with("STOP ") => match t[5..].parse::<u16>().ok().and_then(|p| running.remove(&p)) {
                    Some(r) => {
                        r.kill();
                        "OK".into()
                    }
                    None => "ERR no such session".into(),
                },
                _ => {
                    eprintln!("fenestrad[jailer]: a malformed request; ending");
                    break;
                }
            };
            drop(got);
            if atrium_fdpass::send(sock.as_raw_fd(), &message(&answer), &[]).is_err() {
                break;
            }
        }
        for r in running.values() {
            r.kill();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn messages_are_fixed_and_padded() {
            let m = message("STOP 24300");
            assert_eq!(text(&m), Some("STOP 24300"));
            let mut bad = m;
            bad[MSG - 1] = b'x';
            assert_eq!(text(&bad), None, "bytes after the NUL");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_and_unknown_users_are_refused() {
        assert!(lookup("root").is_err());
        assert!(lookup("no-such-user-here").is_err());
        assert!(lookup("bad\0name").is_err());
    }

    #[test]
    fn reentrant_pwnam_lookup_works_concurrently() {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let (uid, _gid) = getpwnam_uid_gid("nobody").expect("nobody user exists");
                    assert_ne!(uid, 0);
                    assert!(getpwnam_uid_gid("no-such-user-atrium-test").is_err());
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    /// The drop in a forked child (it is for good): every id is the
    /// user's, and setuid(0) fails after it. Needs root; skipped without.
    #[test]
    fn the_drop_takes_and_holds() {
        // SAFETY: a getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: not root");
            return;
        }
        let u = lookup("nobody").expect("a nobody user");
        // SAFETY: the child only makes syscalls and exits; the test
        // harness's other threads are not touched in it.
        match unsafe { libc::fork() } {
            0 => {
                let code = match drop_to(&u) {
                    // SAFETY: getters.
                    Ok(()) if unsafe { libc::getuid() } == u.uid && unsafe { libc::setgid(0) } != 0 => 0,
                    _ => 1,
                };
                // SAFETY: leave the child without running the harness's
                // destructors.
                unsafe { libc::_exit(code) }
            }
            pid => {
                let mut st = 0;
                // SAFETY: reaps our own child.
                unsafe { libc::waitpid(pid, &mut st, 0) };
                assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0, "the drop did not hold");
            }
        }
    }
}

/// Ensures dropped credentials carry neither root UID nor root GID.
#[inline]
pub(crate) const fn is_non_root_uid_gid(uid: u32, gid: u32) -> bool {
    uid != 0 && gid != 0
}

/// Checks a fixed NUL-padded privsep message and returns its payload length before the first NUL.
#[inline]
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
pub(crate) const fn validate_privsep_msg_bytes(m: &[u8]) -> Option<usize> {
    let mut i = 0;
    let mut end = m.len();
    let mut saw_nul = false;
    while i < m.len() {
        let b = m[i];
        if !saw_nul {
            if b == 0 {
                end = i;
                saw_nul = true;
            }
        } else if b != 0 {
            return None;
        }
        i += 1;
    }
    Some(end)
}

/// Verifies every supplementary group equals `expected_gid`.
#[inline]
pub(crate) const fn groups_match_single_gid(groups: &[u32], expected_gid: u32) -> bool {
    let mut i = 0;
    while i < groups.len() {
        if groups[i] != expected_gid {
            return false;
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod w22_tests {
    use super::*;

    #[test]
    fn privsep_cred_and_message_guards() {
        assert!(!is_non_root_uid_gid(0, 1000));
        assert!(!is_non_root_uid_gid(1000, 0));
        assert!(is_non_root_uid_gid(1000, 1000));
        assert_eq!(validate_privsep_msg_bytes(b"OK 1\0\0"), Some(4));
        assert_eq!(validate_privsep_msg_bytes(b"OK 1\0x"), None);
        assert_eq!(validate_privsep_msg_bytes(b"ABCD"), Some(4));
        assert!(groups_match_single_gid(&[], 100));
        assert!(groups_match_single_gid(&[100, 100], 100));
        assert!(!groups_match_single_gid(&[100, 0], 100));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_is_non_root_uid_gid() {
        let uid: u32 = kani::any();
        let gid: u32 = kani::any();
        assert_eq!(is_non_root_uid_gid(uid, gid), uid != 0 && gid != 0);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn verify_validate_privsep_msg_bytes() {
        let buf: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 16);
        match validate_privsep_msg_bytes(&buf[..len]) {
            None => {}
            Some(end) => {
                assert!(end <= len);
                let i: usize = kani::any();
                kani::assume(i < len);
                if i < end {
                    assert_ne!(buf[i], 0);
                } else {
                    assert_eq!(buf[i], 0);
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_groups_match_single_gid() {
        let g: [u32; 8] = kani::any();
        let len: usize = kani::any();
        let expected: u32 = kani::any();
        kani::assume(len <= 8);
        let ok = groups_match_single_gid(&g[..len], expected);
        if ok && len > 0 {
            let idx: usize = kani::any();
            kani::assume(idx < len);
            assert_eq!(g[idx], expected);
        }
    }
}
