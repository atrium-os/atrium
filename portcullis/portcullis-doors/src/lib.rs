//! Per-jail doors.
//!
//! A service that runs in a jail cannot read which jail a caller is in: the
//! kernel hides processes outside its own jail, and a pid can be reused
//! anyway. So a jail that may reach such a service gets a door of its own
//! when it starts: a listening socket in a directory only that jail mounts,
//! made here on the host by the launcher. The launcher keeps the listener
//! and hands a copy to the service with the jail's id and uid. The service
//! then knows its caller from the socket the call came in on.
//!
//! * A door is made before its jail ([`Doors::open`]), told the jail's id
//!   once jaild has made the jail ([`Doors::bound`]) and closed before the
//!   jail is removed ([`Doors::close`]).
//! * The service subscribes ([`Doors::subscribe`]). It gets every door at
//!   once and each change after that. A new subscription replaces the set:
//!   the service closes every door it is not sent again.
//! * If the launcher restarts, the doors of jails started before it stay
//!   with the service until the service restarts; they are then gone and a
//!   connect there is refused.

use std::collections::HashMap;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use portcullis_ipc::{send_fds, valid_wire_token, write_response, Response};

/// A service that is reached through doors.
#[derive(Debug, PartialEq, Eq)]
pub struct Service {
    /// The directory name under a jail's `/atrium/sockets`.
    pub name: &'static str,
    /// The socket's file name there.
    pub socket: &'static str,
    /// The account the service runs as: the only one given its doors.
    pub server_user: &'static str,
    /// The jail jaild makes for it: the only place they are given.
    pub server_jail: &'static str,
}

/// Every service reached through doors.
pub const SERVICES: &[Service] = &[Service {
    name: "aqueduct-gpu",
    socket: "aqueduct-gpu.sock",
    server_user: "_gpu-broker",
    server_jail: "atrium-gpu-broker",
}];

/// The service called `name`.
pub fn service(name: &str) -> Option<&'static Service> {
    SERVICES.iter().find(|s| s.name == name)
}

/// Where the doors are on the host: `ROOT/<service>/<jail>/<socket>`.
pub const ROOT: &str = "/var/run/atrium-doors";

/// Doors held at once, over every service.
pub const MAX_DOORS: usize = 1024;

/// How long a write to the subscriber may take before it is dropped; it
/// then subscribes again and is sent everything.
const SEND_WAIT: Duration = Duration::from_secs(2);

/// Authoritative per-jail metadata carried over `Response::Door`
/// (`docs/spec/gpu-brokerd.md` §2.2 & §3.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoorMeta {
    pub jail_gen: u64,
    pub owner_uid: u32,
    pub gpu_preference: Option<String>,
}

struct Door {
    service: &'static Service,
    jail: String,
    uid: u32,
    listener: UnixListener,
    dir: PathBuf,
    jid: Option<i32>,
    meta: DoorMeta,
    /// When the door was made: how long a launch has been under way while
    /// `jid` is `None`.
    made: std::time::Instant,
}

/// How long a door may stand unbound before the launch it was made for is
/// taken to have failed without closing it. Making a jail takes well under
/// a second; a launcher that is slower than this loses the door to the next
/// launch of that name and its jail starts without one.
pub const STARTING: std::time::Duration = std::time::Duration::from_secs(60);

struct Subscriber {
    id: u64,
    stream: UnixStream,
}

#[derive(Default)]
struct State {
    doors: Vec<Door>,
    subscribers: HashMap<&'static str, Subscriber>,
    next: u64,
}

/// The doors of one launcher.
pub struct Doors {
    root: PathBuf,
    /// The running jail of this name, as the kernel has it.
    running: fn(&str) -> Option<i32>,
    /// [`STARTING`], or a test's shorter limit.
    starting: std::time::Duration,
    state: Mutex<State>,
}

/// This machine's doors, under [`ROOT`]. `running` answers a jail's id by
/// its name from the kernel (`jaild::ffi::jail_id_by_name`); every caller in
/// one process passes the same one.
pub fn system(running: fn(&str) -> Option<i32>) -> &'static Doors {
    static DOORS: OnceLock<Doors> = OnceLock::new();
    DOORS.get_or_init(|| Doors::at(Path::new(ROOT), running))
}

/// The host directory a jail mounts to reach `service`. `None` for an
/// unknown service or a jail name that is not one plain token.
pub fn dir(service: &str, jail: &str) -> Option<PathBuf> {
    dir_in(Path::new(ROOT), service, jail)
}

fn dir_in(root: &Path, service: &str, jail: &str) -> Option<PathBuf> {
    (self::service(service).is_some() && valid_wire_token(jail)).then(|| root.join(service).join(jail))
}

fn refused(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what)
}

impl Doors {
    /// Doors under `root`, with `running` to ask for a jail's id by name.
    pub fn at(root: &Path, running: fn(&str) -> Option<i32>) -> Doors {
        Doors { root: root.to_path_buf(), running, starting: STARTING, state: Mutex::default() }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make `jail`'s door to `service`, for the uid its program runs as,
    /// before the jail exists. Returns the directory to mount in the jail.
    /// Root gets no door: a service holds people apart by uid.
    pub fn open(&self, service: &str, jail: &str, uid: u32) -> io::Result<PathBuf> {
        self.open_with_meta(
            service,
            jail,
            uid,
            DoorMeta {
                jail_gen: 0,
                owner_uid: uid,
                gpu_preference: None,
            },
        )
    }

    /// Make `jail`'s door to `service` with authoritative [`DoorMeta`]
    /// (`jail_gen`, `owner_uid`, manifest `gpu_preference`).
    pub fn open_with_meta(
        &self,
        service: &str,
        jail: &str,
        uid: u32,
        meta: DoorMeta,
    ) -> io::Result<PathBuf> {
        let Some(svc) = self::service(service) else {
            return Err(refused(format!("no service {service:?} has doors")));
        };
        let Some(dir) = dir_in(&self.root, service, jail) else {
            return Err(refused(format!("{jail:?} is not a jail name a door can be made for")));
        };
        if uid == 0 {
            return Err(refused(format!("{jail}: no door to {service} for a jail that runs as root")));
        }
        let mut st = self.state();
        // A door is made before its jail. A jail of this name that runs
        // keeps the door it has, whether this launcher made it or an
        // earlier one did.
        if let Some(jid) = (self.running)(jail) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists,
                format!("{jail} is running (jail {jid}): no new door to {service}")));
        }
        if let Some(at) = st.doors.iter().position(|d| d.service == svc && d.jail == jail) {
            // A door not yet bound to a jail belongs to a launch of this
            // name that is still under way: closing it would leave that
            // jail without one.
            if st.doors[at].jid.is_none() && st.doors[at].made.elapsed() < self.starting {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists,
                    format!("{jail} is being started: no second door to {service}")));
            }
            let old = st.doors.remove(at);
            eprintln!("doors: {jail}: its earlier door to {service} was left behind; closing it");
            Self::shut(&mut st, old);
        }
        if st.doors.len() >= MAX_DOORS {
            return Err(refused(format!("{MAX_DOORS} doors are open already")));
        }
        let listener = fresh_listener(&self.root, svc, &dir, uid)?;
        st.doors.push(Door {
            service: svc,
            jail: jail.to_string(),
            uid,
            listener,
            dir: dir.clone(),
            jid: None,
            meta,
            made: std::time::Instant::now(),
        });
        Ok(dir)
    }

    /// Make every door a jail's configuration names (`JailConfig::doors`:
    /// the service and the directory mounted for it), or none. A directory
    /// that is not where the door is made is refused: the jail would mount
    /// something else.
    pub fn open_all(&self, jail: &str, uid: u32, doors: &[(String, PathBuf)]) -> io::Result<()> {
        self.open_all_with_meta(
            jail,
            uid,
            doors,
            DoorMeta {
                jail_gen: 0,
                owner_uid: uid,
                gpu_preference: None,
            },
        )
    }

    /// Make every door a jail's configuration names with authoritative [`DoorMeta`].
    pub fn open_all_with_meta(
        &self,
        jail: &str,
        uid: u32,
        doors: &[(String, PathBuf)],
        meta: DoorMeta,
    ) -> io::Result<()> {
        for (service, mounted) in doors {
            let made = self.open_with_meta(service, jail, uid, meta.clone()).and_then(|dir| {
                if dir == *mounted {
                    Ok(())
                } else {
                    Err(refused(format!("{jail}: its door to {service} is at {}, and it mounts {}",
                                        dir.display(), mounted.display())))
                }
            });
            if let Err(e) = made {
                self.close(jail);
                return Err(e);
            }
        }
        Ok(())
    }

    /// jaild made `jail` as `jid`: its doors go to their services.
    pub fn bound(&self, jail: &str, said: i32) {
        self.bound_with_gen(jail, said, 0);
    }

    /// jaild made `jail` as `(jid, jail_gen)`: update each door's authoritative
    /// `jail_gen` (when non-zero) and deliver `Response::Door` to subscribers.
    pub fn bound_with_gen(&self, jail: &str, said: i32, jail_gen: u64) {
        let mut st = self.state();
        // The id is the kernel's word for the jail of that name: jaild
        // answers 0 for a jail it started a program in. An id it did give
        // must be that one. A jail that has already gone again, or never
        // was, gets its doors closed.
        let jid = match (self.running)(jail) {
            Some(jid) if jid > 0 && (said == 0 || said == jid) => jid,
            found => {
                if st.doors.iter().any(|d| d.jail == jail) {
                    eprintln!("doors: {jail}: REFUSED, the running jail of that name is {found:?} and jaild said {said}; its doors are closed");
                }
                drop(st);
                self.close(jail);
                return;
            }
        };
        let State { doors, subscribers, .. } = &mut *st;
        for d in doors.iter_mut().filter(|d| d.jail == jail) {
            d.jid = Some(jid);
            if jail_gen != 0 {
                d.meta.jail_gen = jail_gen;
            }
            if let Some(sub) = subscribers.get(d.service.name) {
                if let Err(e) = send_door(&sub.stream, d, jid) {
                    eprintln!("doors: {} went away while sent {jail}'s door: {e}", d.service.name);
                    drop_subscriber(subscribers, d.service.name);
                }
            }
        }
    }

    /// `jail` is going: its doors are revoked and removed. Call before the
    /// jail is removed. Nothing to do for a jail without doors.
    pub fn close(&self, jail: &str) {
        let mut st = self.state();
        while let Some(at) = st.doors.iter().position(|d| d.jail == jail) {
            let door = st.doors.remove(at);
            Self::shut(&mut st, door);
        }
    }

    fn shut(st: &mut State, door: Door) {
        if let (Some(jid), Some(sub)) = (door.jid, st.subscribers.get(door.service.name)) {
            if let Err(e) = send(&sub.stream, &Response::DoorRevoked { jid }) {
                eprintln!("doors: {} went away while told {} is gone: {e}", door.service.name, door.jail);
                drop_subscriber(&mut st.subscribers, door.service.name);
            }
        }
        let socket = door.dir.join(door.service.socket);
        drop(door.listener);
        if let Err(e) = std::fs::remove_file(&socket).and_then(|()| std::fs::remove_dir(&door.dir)) {
            eprintln!("doors: {}: not removed: {e}", door.dir.display());
        }
    }

    /// Serve `stream` as `service`'s subscription until it goes. The caller
    /// has checked who it is. Refused while an earlier subscriber lives.
    pub fn subscribe(&self, service: &str, stream: UnixStream) -> Result<(), String> {
        let Some(svc) = self::service(service) else {
            return Err(format!("no service {service:?} has doors"));
        };
        let id = {
            let mut st = self.state();
            if let Some(sub) = st.subscribers.get(svc.name) {
                if !gone(&sub.stream) {
                    eprintln!("doors: REFUSED a second subscriber for {service} while the first lives");
                    return Err(format!("{service} already has its doors"));
                }
                drop_subscriber(&mut st.subscribers, svc.name);
            }
            // Jails that went without a word: their doors are not sent.
            let left: Vec<String> = st.doors.iter()
                .filter(|d| d.jid.is_some() && (self.running)(&d.jail) != d.jid)
                .map(|d| d.jail.clone()).collect();
            for jail in left {
                eprintln!("doors: {jail} is gone and its door was left behind; closing it");
                while let Some(at) = st.doors.iter().position(|d| d.jail == jail) {
                    let door = st.doors.remove(at);
                    Self::shut(&mut st, door);
                }
            }
            stream.set_write_timeout(Some(SEND_WAIT)).map_err(|e| e.to_string())?;
            let ready: Vec<&Door> = st.doors.iter().filter(|d| d.service == svc && d.jid.is_some()).collect();
            let count = u32::try_from(ready.len()).map_err(|e| e.to_string())?;
            send(&stream, &Response::Doors { count }).map_err(|e| e.to_string())?;
            for d in ready {
                let Some(jid) = d.jid else { continue };
                send_door(&stream, d, jid).map_err(|e| e.to_string())?;
            }
            st.next += 1;
            let id = st.next;
            let held = stream.try_clone().map_err(|e| e.to_string())?;
            st.subscribers.insert(svc.name, Subscriber { id, stream: held });
            eprintln!("doors: {service} has its doors ({count} now)");
            id
        };
        // The subscriber writes nothing: a byte or the end both end it.
        let mut byte = [0u8; 1];
        let got = io::Read::read(&mut &stream, &mut byte);
        let mut st = self.state();
        if st.subscribers.get(svc.name).is_some_and(|s| s.id == id) {
            drop_subscriber(&mut st.subscribers, svc.name);
        }
        match got {
            Ok(0) | Err(_) => eprintln!("doors: {service} let go of its doors"),
            Ok(_) => eprintln!("doors: {service} wrote on its doors' connection; dropped"),
        }
        Ok(())
    }

    /// The doors held now, as `(service, jail, uid, jail id)`.
    pub fn held(&self) -> Vec<(&'static str, String, u32, Option<i32>)> {
        self.state().doors.iter().map(|d| (d.service.name, d.jail.clone(), d.uid, d.jid)).collect()
    }
}

fn drop_subscriber(subscribers: &mut HashMap<&'static str, Subscriber>, service: &'static str) {
    if let Some(sub) = subscribers.remove(service) {
        let _ = sub.stream.shutdown(std::net::Shutdown::Both);
    }
}

fn send(stream: &UnixStream, frame: &Response) -> io::Result<()> {
    write_response(&mut &*stream, frame)
}

fn send_door(stream: &UnixStream, door: &Door, jid: i32) -> io::Result<()> {
    send(
        stream,
        &Response::Door {
            jid,
            uid: door.uid,
            jail: door.jail.clone(),
            jail_gen: door.meta.jail_gen,
            owner_uid: door.meta.owner_uid,
            gpu_preference: door.meta.gpu_preference.clone(),
        },
    )?;
    send_fds(stream, &[door.listener.as_raw_fd()])
}

/// Whether the peer of `stream` has closed it.
fn gone(stream: &UnixStream) -> bool {
    let mut byte = [0u8; 1];
    // SAFETY: `byte` is a valid one-byte buffer for the length given.
    let n = unsafe {
        libc::recv(stream.as_raw_fd(), byte.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT)
    };
    // 0: closed. A byte: it broke the rule of silence, and its reader ends
    // it. Would-block: alive and silent.
    n == 0 || (n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock)
}

/// A new listening socket at `dir/<socket>`, 0600 and owned by `uid`, in a
/// directory made now. What an earlier jail of this name left is removed
/// first, and only if it is what a door leaves: a real directory holding
/// at most the socket.
fn fresh_listener(root: &Path, svc: &Service, dir: &Path, uid: u32) -> io::Result<UnixListener> {
    let parent = root.join(svc.name);
    our_directory(root)?;
    our_directory(&parent)?;
    let socket = dir.join(svc.socket);
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => {
            match std::fs::remove_file(&socket) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            std::fs::remove_dir(dir)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: something else is in it: {e}", dir.display())))?;
        }
        Ok(_) => return Err(refused(format!("{} is in the way and is not a directory", dir.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // Closed to everyone until the socket has its owner and mode.
    std::fs::DirBuilder::new().mode_0700().create(dir)?;
    let made = (|| {
        let listener = bind_in(dir, svc.socket, uid)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
        Ok(listener)
    })();
    if made.is_err() {
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_dir(dir);
    }
    made
}

/// A listening socket named `name` in `dir`, bound relative to the
/// directory, owned by `uid` and open to nobody else: a jail's name can
/// make the whole path longer than a socket address holds, and the
/// directory is opened without following a link. Owner and mode are set
/// through the same directory descriptor, on the name itself.
fn bind_in(dir: &Path, name: &str, uid: u32) -> io::Result<UnixListener> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let at = std::fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(dir)?;
    let listener = bound_in(&at, name)?;
    let c_name = std::ffi::CString::new(name).map_err(|_| refused(format!("{name:?}: not a socket's name")))?;
    // SAFETY: c_name is a NUL-terminated string that lives through the
    // call, and `at` is an open directory.
    if unsafe { libc::fchownat(at.as_raw_fd(), c_name.as_ptr(), uid, u32::MAX, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    if unsafe { libc::fchmodat(at.as_raw_fd(), c_name.as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(listener)
}

/// A socket bound to `name` in the open directory `at`, listening.
fn bound_in(at: &std::fs::File, name: &str) -> io::Result<UnixListener> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "freebsd")]
    {
        use std::os::fd::{FromRawFd, OwnedFd};
        extern "C" {
            // bindat(2), which the libc crate does not declare.
            fn bindat(fd: libc::c_int, s: libc::c_int, addr: *const libc::sockaddr, len: libc::socklen_t) -> libc::c_int;
        }
        // SAFETY: socket takes no pointers; a non-negative result is a
        // descriptor nobody else has, owned from here.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 { return Err(io::Error::last_os_error()) }
        // SAFETY: fd was just returned by socket and is owned by nothing else.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: sockaddr_un is plain data; all zeroes is a valid value.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if name.len() >= addr.sun_path.len() {
            return Err(refused(format!("{name}: too long for a socket's name")));
        }
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        addr.sun_len = std::mem::size_of::<libc::sockaddr_un>() as u8;
        for (to, from) in addr.sun_path.iter_mut().zip(name.bytes()) { *to = from as libc::c_char }
        // SAFETY: addr is a whole sockaddr_un that lives through the call,
        // its length is given, and both descriptors are open.
        let rc = unsafe {
            bindat(at.as_raw_fd(), sock.as_raw_fd(), std::ptr::addr_of!(addr).cast(),
                         std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t)
        };
        if rc != 0 { return Err(io::Error::last_os_error()) }
        // SAFETY: listen takes no pointers; sock is an open socket.
        if unsafe { libc::listen(sock.as_raw_fd(), 128) } != 0 { return Err(io::Error::last_os_error()) }
        Ok(UnixListener::from(sock))
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        // A build host's stand-in for bindat: the same directory, by its
        // descriptor.
        UnixListener::bind(format!("/proc/self/fd/{}/{name}", at.as_raw_fd()))
    }
}

/// `dir` as a directory nobody else can put anything in: made now, 0755,
/// or already there as a real directory that is this process's own and
/// not writable by group or others. Anything else is refused, not fixed.
fn our_directory(dir: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode_0755().create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display()))),
    }
    let m = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    if !m.file_type().is_dir() || std::os::unix::fs::MetadataExt::uid(&m) != me || m.permissions().mode() & 0o022 != 0 {
        return Err(refused(format!("{} is not a directory of this process's own that only it can write", dir.display())));
    }
    Ok(())
}

trait Mode0700 {
    fn mode_0700(&mut self) -> &mut Self;
    fn mode_0755(&mut self) -> &mut Self;
}

impl Mode0700 for std::fs::DirBuilder {
    fn mode_0700(&mut self) -> &mut Self {
        std::os::unix::fs::DirBuilderExt::mode(self, 0o700)
    }
    fn mode_0755(&mut self) -> &mut Self {
        std::os::unix::fs::DirBuilderExt::mode(self, 0o755)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use portcullis_ipc::{read_response_bounded, recv_fds};
    use std::os::unix::fs::MetadataExt;

    const GPU: &str = "aqueduct-gpu";

    fn me() -> u32 {
        // SAFETY: getuid has no failure mode.
        let uid = unsafe { libc::getuid() };
        // A door is never root's; under root the tests use another uid.
        if uid == 0 { 12345 } else { uid }
    }

    fn root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("doors-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Whatever the umask: a doors' root is not group-writable.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    fn none(_: &str) -> Option<i32> { None }

    /// The tests' kernel: the jails that run, by name. Each test uses its
    /// own names.
    fn kernel() -> std::sync::MutexGuard<'static, HashMap<String, i32>> {
        static JAILS: OnceLock<Mutex<HashMap<String, i32>>> = OnceLock::new();
        JAILS.get_or_init(Default::default).lock().unwrap()
    }
    fn running(name: &str) -> Option<i32> { kernel().get(name).copied() }
    /// jaild made the jail: the kernel has it, and its doors are bound.
    fn start(doors: &Doors, name: &str, jid: i32) {
        kernel().insert(name.to_string(), jid);
        doors.bound(name, jid);
    }

    fn next(stream: &UnixStream) -> Response {
        read_response_bounded(&mut &*stream, 512).expect("a frame")
    }

    /// A subscriber on one end; the serving thread holds the other.
    fn subscribe(doors: &'static Doors) -> (UnixStream, std::thread::JoinHandle<Result<(), String>>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (ours, std::thread::spawn(move || doors.subscribe(GPU, theirs)))
    }

    fn leak(d: Doors) -> &'static Doors { Box::leak(Box::new(d)) }

    #[test]
    fn a_door_is_a_fresh_socket_of_the_jails_uid_and_goes_with_the_jail() {
        let root = root("fresh");
        let doors = Doors::at(&root, none);
        let dir = doors.open(GPU, "app-one", me()).unwrap();
        assert_eq!(dir, root.join(GPU).join("app-one"));
        let socket = dir.join("aqueduct-gpu.sock");
        let m = std::fs::metadata(&socket).unwrap();
        assert_eq!((m.mode() & 0o777, m.uid()), (0o600, me()));
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o755);
        UnixStream::connect(&socket).expect("the door listens before its jail exists");
        doors.close("app-one");
        assert!(!dir.exists(), "the directory stayed after the jail went");
        assert!(doors.held().is_empty());
    }

    #[test]
    fn a_jails_doors_are_all_made_where_it_mounts_them_or_none_is() {
        let root = root("all");
        let doors = Doors::at(&root, none);
        let right = root.join(GPU).join("app");
        doors.open_all("app", me(), &[(GPU.to_string(), right.clone())]).unwrap();
        assert!(right.join("aqueduct-gpu.sock").exists());
        doors.close("app");
        let wrong = [(GPU.to_string(), PathBuf::from("/atrium/sockets/aqueduct-gpu"))];
        assert!(doors.open_all("app", me(), &wrong).is_err(), "a jail that mounts another directory got a door");
        // A one-shot instance whose door was left under its configuration's
        // name, not its jail's: refused, never moved to fit.
        let other = [(GPU.to_string(), root.join(GPU).join("app_cfg"))];
        assert!(doors.open_all("app--1", me(), &other).is_err(), "a door under another name than the jail's was made");
        assert!(!root.join(GPU).join("app_cfg").exists() && !root.join(GPU).join("app--1").exists());
        // Two launches of one name at once: the second is refused and the
        // first keeps its door.
        doors.open(GPU, "twice", me()).unwrap();
        assert!(doors.open(GPU, "twice", me()).is_err(), "a launch under way lost its door to a second");
        assert!(root.join(GPU).join("twice").join("aqueduct-gpu.sock").exists());
        doors.close("twice");
        // A launch that failed without closing its door does not hold the
        // name for ever: past the limit the door counts as left behind.
        let mut quick = Doors::at(&root, none);
        quick.starting = std::time::Duration::from_millis(20);
        quick.open(GPU, "stuck", me()).unwrap();
        assert!(quick.open(GPU, "stuck", me()).is_err());
        std::thread::sleep(std::time::Duration::from_millis(40));
        quick.open(GPU, "stuck", me()).expect("an unbound door past its limit is replaced");
        quick.close("stuck");
        assert!(doors.held().is_empty() && !right.exists());
        doors.open_all("plain", me(), &[]).unwrap();
        assert!(doors.held().is_empty());
    }

    #[test]
    fn doors_are_made_only_under_directories_nobody_else_can_write() {
        let root = root("ours");
        let open_under = |r: &Path| Doors::at(r, none).open(GPU, "app", me());
        // Writable by others: refused, not fixed.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(open_under(&root).is_err(), "a door was made under a directory anyone can write");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The service's directory is a link to somewhere else.
        std::os::unix::fs::symlink(std::env::temp_dir(), root.join(GPU)).unwrap();
        assert!(open_under(&root).is_err(), "a door was made through a link");
        std::fs::remove_file(root.join(GPU)).unwrap();
        open_under(&root).expect("a door under directories of our own");
    }

    #[test]
    fn a_door_is_refused_for_root_an_unknown_service_and_a_name_that_is_not_one_token() {
        let root = root("refused");
        let doors = Doors::at(&root, none);
        assert!(doors.open(GPU, "app", 0).is_err(), "root got a door");
        assert!(doors.open("fresco", "app", me()).is_err(), "a service without doors got one");
        for name in ["", ".", "..", "a/b", "../x", "a b", "a..b"] {
            assert!(doors.open(GPU, name, me()).is_err(), "{name:?} got a door");
        }
        assert!(doors.held().is_empty());
        assert!(!root.join("x").exists());
    }

    #[test]
    fn what_an_earlier_jail_left_is_removed_only_if_a_door_left_it() {
        let root = root("stale");
        let doors = Doors::at(&root, none);
        let dir = root.join(GPU).join("app");
        std::fs::create_dir_all(&dir).unwrap();
        // As the launcher would have left it, whatever this test's umask.
        std::fs::set_permissions(root.join(GPU), std::fs::Permissions::from_mode(0o755)).unwrap();
        let stale = UnixListener::bind(dir.join("aqueduct-gpu.sock")).unwrap();
        doors.open(GPU, "app", me()).expect("a stale socket alone is replaced");
        drop(stale);
        doors.close("app");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("other"), b"x").unwrap();
        assert!(doors.open(GPU, "app", me()).is_err(), "bound in a directory holding something else");
        assert!(dir.join("other").exists());
        std::fs::remove_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&root, &dir).unwrap();
        assert!(doors.open(GPU, "app", me()).is_err(), "followed a link");
    }

    #[test]
    fn a_running_jail_keeps_its_door_and_one_that_went_gives_it_up() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static RUNS: AtomicBool = AtomicBool::new(false);
        fn running(_: &str) -> Option<i32> { RUNS.load(Ordering::SeqCst).then_some(7) }
        let root = root("running");
        let doors = Doors::at(&root, running);
        let dir = doors.open(GPU, "app", me()).unwrap();
        RUNS.store(true, Ordering::SeqCst);
        // jaild answers 0 for a jail it started a program in: the id is
        // the kernel's. An id that is another jail's closes the door.
        doors.bound("app", 0);
        assert!(doors.open(GPU, "app", me()).is_err(), "a running jail's door was replaced");
        assert_eq!(doors.held(), [(GPU, "app".to_string(), me(), Some(7))]);
        // A launcher that started later knows nothing of the door and still leaves it.
        assert!(Doors::at(&root, running).open(GPU, "app", me()).is_err());
        UnixStream::connect(dir.join("aqueduct-gpu.sock")).expect("the running jail's door still listens");
        RUNS.store(false, Ordering::SeqCst);
        doors.open(GPU, "app", me()).expect("a door whose jail is gone is replaced");
        assert_eq!(doors.held(), [(GPU, "app".to_string(), me(), None)]);
    }

    #[test]
    fn a_jail_with_the_longest_name_gets_a_door_and_a_wrong_id_closes_it() {
        fn running(_: &str) -> Option<i32> { None }
        fn seven(_: &str) -> Option<i32> { Some(7) }
        let root = root("long");
        let name = "n".repeat(64);
        let doors = Doors::at(&root, running);
        let dir = doors.open(GPU, &name, me()).unwrap();
        assert!(dir.join("aqueduct-gpu.sock").as_os_str().len() > 104, "the path fits a socket address: nothing tested");
        assert!(std::os::unix::fs::FileTypeExt::is_socket(&std::fs::symlink_metadata(dir.join("aqueduct-gpu.sock")).unwrap().file_type()));
        let doors = Doors::at(&root, seven);
        // Not this launcher's door to open again, but its to bind and lose.
        doors.bound(&name, 8);
        assert!(doors.held().is_empty());
    }

    #[test]
    fn the_service_gets_every_door_then_each_change_and_a_door_without_a_jail_is_not_sent() {
        let root = root("stream");
        let doors = leak(Doors::at(&root, running));
        doors
            .open_with_meta(
                GPU,
                "early",
                me(),
                DoorMeta {
                    jail_gen: 77,
                    owner_uid: 50001,
                    gpu_preference: Some("high-performance".into()),
                },
            )
            .unwrap();
        start(doors, "early", 7);
        doors.open(GPU, "unborn", me()).unwrap();
        let (sub, serving) = subscribe(doors);
        assert!(matches!(next(&sub), Response::Doors { count: 1 }));
        match next(&sub) {
            Response::Door {
                jid: 7,
                uid,
                jail,
                jail_gen,
                owner_uid,
                gpu_preference,
            } => {
                assert_eq!((uid, jail.as_str()), (me(), "early"));
                assert_eq!(jail_gen, 77);
                assert_eq!(owner_uid, 50001);
                assert_eq!(gpu_preference.as_deref(), Some("high-performance"));
            }
            other => panic!("{other:?}"),
        }
        let listener: UnixListener = recv_fds(&sub, 1).unwrap().pop().unwrap().into();
        // The descriptor is the jail's own door: a connect there arrives here.
        let _c = UnixStream::connect(root.join(GPU).join("early").join("aqueduct-gpu.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener.accept().expect("the passed listener is the door");

        kernel().insert("unborn".into(), 8);
        doors.bound_with_gen("unborn", 8, 99);
        assert!(matches!(next(&sub), Response::Door { jid: 8, jail_gen: 99, .. }));
        recv_fds(&sub, 1).unwrap();
        doors.close("early");
        assert!(matches!(next(&sub), Response::DoorRevoked { jid: 7 }));
        // An id that is not the running jail of that name closes the door.
        doors.bound("unborn", 9);
        assert!(matches!(next(&sub), Response::DoorRevoked { jid: 8 }), "a jail id the kernel does not have kept its door");
        assert!(doors.held().is_empty());
        drop(sub);
        assert_eq!(serving.join().unwrap(), Ok(()));
    }

    #[test]
    fn one_subscriber_at_a_time_and_the_next_gets_the_whole_set_without_jails_that_went() {
        let root = root("second");
        let doors = leak(Doors::at(&root, running));
        doors.open(GPU, "stays", me()).unwrap();
        start(doors, "stays", 3);
        doors.open(GPU, "went", me()).unwrap();
        start(doors, "went", 4);
        kernel().remove("went");
        let (first, serving) = subscribe(doors);
        // "went" is not what the kernel has under that name: closed, unsent.
        assert!(matches!(next(&first), Response::Doors { count: 1 }));
        assert!(matches!(next(&first), Response::Door { jid: 3, .. }));
        recv_fds(&first, 1).unwrap();
        assert!(!root.join(GPU).join("went").exists());

        let (second, refused) = subscribe(doors);
        assert!(refused.join().unwrap().is_err(), "a second subscriber was served while the first lives");
        drop(second);

        drop(first);
        serving.join().unwrap().unwrap();
        let (again, serving) = subscribe(doors);
        assert!(matches!(next(&again), Response::Doors { count: 1 }));
        assert!(matches!(next(&again), Response::Door { jid: 3, .. }));
        recv_fds(&again, 1).unwrap();

        // A subscriber that writes is dropped.
        io::Write::write_all(&mut &again, b"x").unwrap();
        serving.join().unwrap().unwrap();
        doors.open(GPU, "later", me()).unwrap();
        start(doors, "later", 5);
        let mut byte = [0u8; 1];
        assert_eq!(io::Read::read(&mut &again, &mut byte).unwrap_or(0), 0, "a dropped subscriber was sent a door");
    }
}
