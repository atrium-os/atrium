//! horreumd, the backup service (backup.md §13.11). It runs as _horreum in
//! its own jail, the only one shown /dev/tessera_backup. It asks
//! portcullisd for each persona's folders, hears from dispensatord which
//! backup disks are attached, copies each persona to each disk that
//! adopted it once an hour, keeps versions by rule, and answers Settings,
//! Files and the `backup` command on its socket.
//!
//! Nothing is kept on disk. The disks hold the versions, and the rest
//! comes back from portcullisd and dispensatord after a restart.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use horreum::caller;
use horreum::daemon::{self, Confirm, Device, Home, Seat, Slots};
use horreum::retention::Local;
use horreum::service::{Kernel, Service};
use horreum::wire::{Persona, Reply, Request};
use portcullis_peer::AppRegistry;
use sigillum_proto::client::{Purpose, Reply as SReply, Request as SRequest, Strength, VerifyUser, MAX_MESSAGE};

const SOCKET: &str = "/atrium/sockets/horreum/horreum.sock";
const MEDIA_SOCKET: &str = "/atrium/sockets/removable-media/removable-media.sock";

struct Paths {
    socket: String,
    registry: String,
    portcullis: PathBuf,
    media: PathBuf,
    sigillum: PathBuf,
    policy: PathBuf,
    apps: PathBuf,
}

impl Paths {
    /// The installed paths; a test points any of them elsewhere with
    /// HORREUM_* variables.
    fn from_env() -> Paths {
        let var = |k: &str, d: &str| std::env::var(k).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| d.into());
        Paths {
            socket: var("HORREUM_SOCKET", SOCKET),
            registry: var("HORREUM_REGISTRY", portcullis_peer::DEFAULT_REGISTRY),
            portcullis: var("HORREUM_PORTCULLIS", portcullis_ipc::SERVICE_SOCKET_PATH).into(),
            media: var("HORREUM_MEDIA", MEDIA_SOCKET).into(),
            sigillum: var("HORREUM_SIGILLUM", sigillum_proto::client::SOCKET).into(),
            policy: var("HORREUM_POLICY", portcullis_policy::SYSTEM_PATH).into(),
            apps: var("HORREUM_APPS", portcullis_policy::APPS_DIR).into(),
        }
    }
}

struct Shared {
    paths: Paths,
    svc: Mutex<Service>,
    seat: Mutex<Option<Seat>>,
    /// Set by NOW, an unlock or a disk change: the worker looks again.
    kick: Mutex<bool>,
    kicked: Condvar,
    slots: Arc<Slots>,
    registry: Mutex<Option<(Stamp, Arc<AppRegistry>)>>,
}

type Stamp = (u64, u64, i64, i64, i64, i64);

impl Shared {
    fn wake(&self) {
        if let Ok(mut k) = self.kick.lock() {
            *k = true;
            self.kicked.notify_all();
        }
    }

    /// The launch registry, read again only when it changed (same inode,
    /// size and times: the last reading stands).
    fn registry(&self) -> Option<Arc<AppRegistry>> {
        use std::os::unix::fs::MetadataExt;
        let stamp = std::fs::metadata(&self.paths.registry)
            .ok()
            .map(|m| (m.ino(), m.len(), m.ctime(), m.ctime_nsec(), m.mtime(), m.mtime_nsec()));
        let mut known = self.registry.lock().ok()?;
        if stamp.is_none() || stamp != known.as_ref().map(|k| k.0) {
            *known = match (stamp, AppRegistry::load(&self.paths.registry)) {
                (Some(s), Ok(r)) => Some((s, Arc::new(r))),
                _ => {
                    eprintln!("horreumd: the launch registry is unavailable");
                    None
                }
            };
        }
        known.as_ref().map(|k| k.1.clone())
    }
}

fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)).unwrap_or(0)
}

fn main() -> io::Result<()> {
    let paths = Paths::from_env();
    let (listener, origin) = atrium_listen::listener(&paths.socket)?;
    if origin != atrium_listen::Origin::Inherited && std::env::var_os("HORREUM_SOCKET").is_none() {
        return Err(io::Error::other("horreumd needs its supervisor's socket"));
    }
    if let Err(e) = kernel::open() {
        // Said once; each copy says it again in its status.
        eprintln!("horreumd: the backup device is unavailable ({e})");
    }
    let shared = Arc::new(Shared {
        paths,
        svc: Mutex::new(Service::default()),
        seat: Mutex::new(None),
        kick: Mutex::new(true),
        kicked: Condvar::new(),
        slots: Arc::new(Slots::default()),
        registry: Mutex::new(None),
    });
    {
        let s = shared.clone();
        thread::Builder::new().name("disks".into()).spawn(move || disks(&s))?;
    }
    {
        let s = shared.clone();
        thread::Builder::new().name("worker".into()).spawn(move || worker(&s))?;
    }
    serve(&shared, &listener)
}

/// The attached backup disks: listed again at every change dispensatord
/// tells of. A lost stream is opened again after a pause.
fn disks(s: &Shared) {
    loop {
        match atrium_media::client::Events::open(&s.paths.media) {
            Ok(mut ev) => loop {
                match atrium_media::client::list(&s.paths.media) {
                    Ok(vols) => {
                        let res = s.svc.lock().map(|mut svc| svc.set_disks(&daemon::attached(&vols)));
                        if let Ok(Err(e)) = res {
                            eprintln!("horreumd: disks refused: {e}");
                        }
                        s.wake();
                    }
                    Err(e) => eprintln!("horreumd: dispensatord's list: {e}"),
                }
                if let Err(e) = ev.next() {
                    eprintln!("horreumd: dispensatord's changes stopped ({e})");
                    break;
                }
            },
            Err(e) => eprintln!("horreumd: dispensatord's changes: {e}"),
        }
        thread::sleep(Duration::from_secs(10));
    }
}

/// portcullisd's answer for the seat: the person and their personas'
/// folders, or None when no one is logged in.
fn ask_sources(path: &Path) -> io::Result<Option<(Seat, Vec<portcullis_ipc::BackupPersona>)>> {
    let mut c = UnixStream::connect(path)?;
    c.set_read_timeout(Some(Duration::from_secs(10)))?;
    c.set_write_timeout(Some(Duration::from_secs(10)))?;
    match portcullis_ipc::round_trip(&mut c, &portcullis_ipc::Request::BackupSources)? {
        portcullis_ipc::Response::BackupSources { person, login_uid, personas } => {
            Ok(Some((Seat { person, login_uid }, personas)))
        }
        _ => Ok(None),
    }
}

/// The sources every minute, then the copies that are due, each copy run
/// with the state unlocked.
fn worker(s: &Shared) {
    let mut refreshed = 0u64;
    let mut open: BTreeMap<Persona, bool> = BTreeMap::new();
    loop {
        let now = now_ns();
        if now.saturating_sub(refreshed) >= daemon::REFRESH_NS || refreshed == 0 {
            refreshed = now.max(1);
            match ask_sources(&s.paths.portcullis) {
                Ok(Some((seat, personas))) => match daemon::sources(&personas) {
                    Ok((src, now_open)) => {
                        let unlocked = daemon::unlocks(&open, &now_open);
                        open = now_open;
                        if let Ok(mut svc) = s.svc.lock() {
                            if let Err(e) = svc.set_sources(src) {
                                eprintln!("horreumd: portcullisd's folders refused: {e}");
                            }
                            for p in &unlocked {
                                svc.unlocked(p, now);
                            }
                        }
                        if let Ok(mut st) = s.seat.lock() {
                            *st = Some(seat);
                        }
                    }
                    Err(e) => eprintln!("horreumd: portcullisd's folders refused: {e}"),
                },
                Ok(None) => {
                    // No one is here: nothing is copied and no one is
                    // answered until someone logs in.
                    open.clear();
                    if let Ok(mut svc) = s.svc.lock() {
                        let _ = svc.set_sources(Vec::new());
                    }
                    if let Ok(mut st) = s.seat.lock() {
                        *st = None;
                    }
                }
                Err(e) => eprintln!("horreumd: portcullisd's folders: {e}"),
            }
        }
        let due = s.svc.lock().map(|svc| svc.due(now)).unwrap_or_default();
        let mut copied = std::collections::BTreeSet::new();
        for (disk, p) in due {
            let Some(job) = s.svc.lock().ok().and_then(|mut svc| svc.begin(disk, &p, now)) else { continue };
            let out = match kernel::open() {
                Ok(mut k) => horreum::service::execute(&mut k, &job, now, &Local),
                Err(e) => horreum::service::Outcome {
                    error: Some(format!("the backup device is unavailable ({e})")),
                    ..Default::default()
                },
            };
            if out.error.is_none() {
                copied.insert(disk);
            }
            if let Ok(mut svc) = s.svc.lock() {
                svc.finish(&job, out);
            }
            keep_names(s, disk, &p);
        }
        for disk in copied {
            keep_store(s, disk);
        }
        read_names(s);
        // Until the next copy, the next look at the sources, or a kick.
        let next = s.svc.lock().ok().and_then(|svc| svc.next());
        let until = refreshed.saturating_add(daemon::REFRESH_NS).min(next.unwrap_or(u64::MAX));
        let wait = Duration::from_nanos(until.saturating_sub(now_ns()).clamp(1_000_000_000, daemon::REFRESH_NS));
        if let Ok(k) = s.kick.lock() {
            if let Ok((mut k, _)) = s.kicked.wait_timeout_while(k, wait, |k| !*k) {
                *k = false;
            }
        }
    }
}

/// Each attached disk's folder names for each persona's group, read once
/// (backup.md §15.10), then each restored persona's offer on each disk.
fn read_names(s: &Shared) {
    let groups = s.svc.lock().map(|svc| svc.groups()).unwrap_or_default();
    for (disk, group) in groups {
        if s.svc.lock().map(|svc| svc.has_names(&disk, group)).unwrap_or(true) {
            continue;
        }
        let ask = atrium_media::BackupNames { disk: horreum::service::disk_name(&disk), group, names: None };
        match atrium_media::client::backup_names(&s.paths.media, &ask) {
            Ok(names) => {
                if let Ok(mut svc) = s.svc.lock() {
                    svc.set_names(disk, group, names.into_iter().map(|f| (f.domain, f.name)).collect());
                }
            }
            Err((_, e)) => eprintln!("horreumd: folder names of group {group} on {}: {e}", horreum::service::disk_name(&disk)),
        }
    }
    let Ok(pending) = s.svc.lock().map(|svc| svc.pending()) else { return };
    if pending.is_empty() {
        return;
    }
    let Ok(mut k) = kernel::open() else { return };
    let disks = s.svc.lock().map(|svc| svc.groups().into_iter().map(|(d, _)| d).collect::<std::collections::BTreeSet<_>>()).unwrap_or_default();
    for disk in disks {
        for p in &pending {
            let Ok(mut svc) = s.svc.lock() else { return };
            if let Ok(plan) = svc.home_plan(&mut k, &horreum::service::disk_name(&disk), p) {
                svc.set_offer(disk, p, &plan);
            }
        }
    }
}

/// After a copy pass that copied to `disk`, the person's passwords and
/// keys kept on it (dispensatord asks arcad, backup.md §15.13). Not while a
/// persona waits for its restore: the store here is still the new one.
fn keep_store(s: &Shared, disk: [u8; 16]) {
    if s.svc.lock().map(|svc| !svc.pending().is_empty()).unwrap_or(true) {
        return;
    }
    let ask = atrium_media::BackupStore { disk: horreum::service::disk_name(&disk) };
    let note = match atrium_media::client::backup_store(&s.paths.media, &ask) {
        Ok(_) => None,
        Err((_, e)) => {
            eprintln!("horreumd: passwords and keys not copied to {}: {e}", ask.disk);
            Some(e)
        }
    };
    if let Ok(mut svc) = s.svc.lock() {
        svc.set_passwords(disk, note);
    }
}

/// After a copy, the persona's folder names kept on the disk if they
/// changed (dispensatord writes them).
fn keep_names(s: &Shared, disk: [u8; 16], p: &Persona) {
    let Some((group, names)) = s.svc.lock().ok().and_then(|svc| svc.names_to_keep(&disk, p)) else { return };
    let ask = atrium_media::BackupNames {
        disk: horreum::service::disk_name(&disk),
        group,
        names: Some(names.iter().map(|(d, n)| atrium_media::FolderName { domain: *d, name: n.clone() }).collect()),
    };
    match atrium_media::client::backup_names(&s.paths.media, &ask) {
        Ok(_) => {
            if let Ok(mut svc) = s.svc.lock() {
                svc.set_names(disk, group, names);
            }
        }
        Err((_, e)) => eprintln!("horreumd: folder names of group {group} not kept: {e}"),
    }
}

/// portcullisd's side of a restored persona's restore, asked on a
/// connection of horreumd's own.
struct Portcullis<'a> {
    path: &'a Path,
}

impl Portcullis<'_> {
    fn connect(&self) -> Result<UnixStream, String> {
        let c = UnixStream::connect(self.path).map_err(|e| format!("portcullisd: {e}"))?;
        let t = Some(Duration::from_secs(10));
        c.set_read_timeout(t).and_then(|()| c.set_write_timeout(t)).map_err(|e| e.to_string())?;
        Ok(c)
    }
}

impl Home for Portcullis<'_> {
    fn target(&mut self, persona: &Persona, name: &str) -> Result<OwnedFd, String> {
        let mut c = self.connect()?;
        let req = portcullis_ipc::Request::RestoreTarget { persona: persona.clone(), name: name.into() };
        portcullis_ipc::write_request(&mut c, &req).map_err(|e| e.to_string())?;
        // Unbuffered: the descriptor rides on the byte after the line.
        match portcullis_ipc::read_response_unbuffered(&mut c).map_err(|e| e.to_string())? {
            portcullis_ipc::Response::RestoreTarget { .. } => {
                let mut fds = portcullis_ipc::recv_fds(&c, 1).map_err(|e| e.to_string())?;
                fds.pop().ok_or_else(|| "no folder came".to_string())
            }
            portcullis_ipc::Response::Error { message } => Err(message),
            _ => Err("portcullisd answered something else".into()),
        }
    }

    fn finished(&mut self, persona: &Persona) -> Result<(), String> {
        let mut c = self.connect()?;
        match portcullis_ipc::round_trip(&mut c, &portcullis_ipc::Request::RestoreFinished { persona: persona.clone() }) {
            Ok(portcullis_ipc::Response::RestoreFinished { .. }) => Ok(()),
            Ok(portcullis_ipc::Response::Error { message }) => Err(message),
            Ok(_) => Err("portcullisd answered something else".into()),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn serve(s: &Arc<Shared>, listener: &UnixListener) -> io::Result<()> {
    loop {
        let (conn, _) = match listener.accept() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("horreumd: accept: {e}");
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let Ok((uid, _)) = portcullis_peer::uid_gid(conn.as_raw_fd()) else { continue };
        // Past the bounds the connection is closed unanswered, and no
        // thread is made for it.
        let Some(slot) = s.slots.take(uid) else { continue };
        let s = s.clone();
        let spawned = thread::Builder::new().name("conn".into()).spawn(move || {
            let _slot = slot;
            connection(&s, conn, uid);
        });
        if let Err(e) = spawned {
            eprintln!("horreumd: no thread for a connection: {e}");
        }
    }
}

fn connection(s: &Shared, mut conn: UnixStream, uid: u32) {
    let timeout = Some(Duration::from_secs(daemon::READ_SECS));
    if conn.set_read_timeout(timeout).is_err() || conn.set_write_timeout(timeout).is_err() {
        return;
    }
    let (req, fd) = match daemon::read_request(&mut conn) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("horreumd: uid {uid}: {e}");
            return;
        }
    };
    let Some(seat) = s.seat.lock().ok().and_then(|st| st.clone()) else {
        let _ = daemon::write_reply(&mut conn, &Reply::Refused("no one is logged in".into()));
        return;
    };
    let Some(reg) = s.registry() else {
        let _ = daemon::write_reply(&mut conn, &Reply::Failed("the launch registry is unavailable".into()));
        return;
    };
    let paths = &s.paths;
    let installed = |app: &str| portcullis_policy::installed_by_system(&paths.policy, &paths.apps, app);
    let who = caller::classify(&reg, uid, Some(&seat.person), Some(seat.login_uid), &installed);
    // STATUS and NOW need no device; the rest say so without it.
    let mut dev = kernel::open().unwrap_or_else(|_| kernel::missing());
    let mut sheet = Sheet { path: &paths.sigillum };
    let gone = || daemon::peer_gone(&conn);
    let mut asked = daemon::WhileAsked { inner: &mut sheet, gone: &gone };
    // Each change asked, and how it went (STATUS and LIST are asked every
    // few seconds by a page that shows: not logged).
    let asked_for = match &req {
        Request::Status | Request::List { .. } => None,
        Request::Now { .. } => Some("now"),
        Request::Retire { .. } => Some("delete a version"),
        Request::Restore { .. } => Some("restore"),
        Request::RestoreHome { .. } => Some("bring a persona's files back"),
        Request::StartFresh { .. } => Some("start fresh"),
    };
    let mut home = Portcullis { path: &paths.portcullis };
    let reply = daemon::answer(&s.svc, &mut dev, &mut asked, &mut home, &seat, &who, req, fd, now_ns(), &|| s.wake());
    // The status shows the offer again as it is now.
    if matches!(&reply, Reply::HomeRestored { .. } | Reply::Done) {
        s.wake();
    }
    if let Some(what) = asked_for {
        let how = match &reply {
            Reply::Queued { .. } => "queued".to_string(),
            Reply::Done => "done".to_string(),
            Reply::Restored { inodes } => format!("restored {inodes} items"),
            Reply::HomeRestored { restored, skipped } => format!("brought back {restored:?}, not {skipped:?}"),
            Reply::Refused(w) => format!("refused: {w}"),
            Reply::Failed(w) => format!("failed: {w}"),
            Reply::Status(_) | Reply::Versions(_) => "answered".to_string(),
        };
        eprintln!("horreumd: uid {uid} ({who:?}) asked to {what}: {how}");
    }
    if let Err(e) = daemon::write_reply(&mut conn, &reply) {
        eprintln!("horreumd: uid {uid}: reply not sent ({:?})", e.kind());
    }
}

/// Sigillum's sheet, asked on horreumd's own connection (the answer can't
/// be replayed by the client).
struct Sheet<'a> {
    path: &'a Path,
}

impl Confirm for Sheet<'_> {
    fn confirm(&mut self, user: &str, purpose: Purpose) -> Result<(), String> {
        let mut c = UnixStream::connect(self.path).map_err(|e| format!("the confirmation sheet is unavailable ({e})"))?;
        // Sigillum's ceremony has its own timeout; bound the wait anyway.
        c.set_read_timeout(Some(Duration::from_secs(11 * 60))).map_err(|e| e.to_string())?;
        c.set_write_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
        let ceremony = ceremony().map_err(|e| e.to_string())?;
        let min = Strength::BiometricSecure;
        let req = SRequest::VerifyUser(VerifyUser { ceremony, user: user.into(), purpose, min_strength: min });
        sigillum_proto::write_msg(&mut c, &req, MAX_MESSAGE).map_err(|e| format!("could not ask for confirmation ({e})"))?;
        match sigillum_proto::read_msg::<SReply>(&mut c, MAX_MESSAGE) {
            Ok(Some(SReply::Verified { ceremony: id, strength, .. })) if id == ceremony && strength >= min => Ok(()),
            Ok(Some(SReply::Refused { ceremony: id, reason })) if id == ceremony => Err(format!("not confirmed ({reason:?})")),
            Ok(_) => Err("not confirmed".into()),
            Err(e) => Err(format!("not confirmed ({e})")),
        }
    }
}

fn ceremony() -> io::Result<u64> {
    let mut b = [0u8; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

#[cfg(target_os = "freebsd")]
mod kernel {
    use super::*;
    use horreum::dev::{self, Step};
    use std::os::fd::IntoRawFd;

    /// A copy or a restore is polled once a second, for at most a day.
    const POLL: Duration = Duration::from_secs(1);
    const MAX_POLLS: u32 = 24 * 3600;

    /// None: the node couldn't be opened, and every call says ENODEV.
    pub struct Dev(Option<dev::Device>);

    pub fn open() -> io::Result<Dev> {
        dev::Device::open().map(|d| Dev(Some(d)))
    }

    pub fn missing() -> Dev {
        Dev(None)
    }

    impl Dev {
        fn dev(&self) -> Result<&dev::Device, i32> {
            self.0.as_ref().ok_or(horreum::service::NO_DEVICE)
        }
    }

    fn wait<T>(mut f: impl FnMut() -> Step<T>) -> Result<T, i32> {
        for _ in 0..MAX_POLLS {
            match f() {
                Step::Done(v) => return Ok(v),
                Step::Failed(e) => return Err(e),
                Step::Running => thread::sleep(POLL),
            }
        }
        Err(libc::ETIMEDOUT)
    }

    impl Kernel for Dev {
        fn copy(&mut self, src: [u8; 16], domain: u64, dst: [u8; 16]) -> Result<dev::Copy, i32> {
            let d = self.dev()?;
            wait(|| d.copy(src, domain, dst))
        }
        fn list(&mut self, vol: [u8; 16], group: u64, domain: u64) -> Result<dev::Listed, i32> {
            self.dev()?.list(vol, group, domain)
        }
        fn retire(&mut self, vol: [u8; 16], group: u64, domain: u64, generation: u64) -> Result<(), i32> {
            self.dev()?.retire(vol, group, domain, generation)
        }
    }

    impl Device for Dev {
        fn restore(&mut self, vol: [u8; 16], group: u64, domain: u64, generation: u64, dir: OwnedFd) -> Result<u64, i32> {
            // The kernel takes the descriptor out of this process's table
            // on the first call; after that the restore is polled.
            let d = self.dev()?;
            let mut fd = dir.into_raw_fd();
            wait(|| {
                let r = d.restore(vol, group, domain, generation, fd);
                fd = -1;
                r
            })
        }
    }
}

/// Elsewhere there is no backup device: every call says so.
#[cfg(not(target_os = "freebsd"))]
mod kernel {
    use super::*;
    use horreum::dev;

    pub struct Dev;

    pub fn open() -> io::Result<Dev> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub fn missing() -> Dev {
        Dev
    }

    impl Kernel for Dev {
        fn copy(&mut self, _: [u8; 16], _: u64, _: [u8; 16]) -> Result<dev::Copy, i32> {
            Err(horreum::service::NO_DEVICE)
        }
        fn list(&mut self, _: [u8; 16], _: u64, _: u64) -> Result<dev::Listed, i32> {
            Err(horreum::service::NO_DEVICE)
        }
        fn retire(&mut self, _: [u8; 16], _: u64, _: u64, _: u64) -> Result<(), i32> {
            Err(horreum::service::NO_DEVICE)
        }
    }

    impl Device for Dev {
        fn restore(&mut self, _: [u8; 16], _: u64, _: u64, _: u64, _: OwnedFd) -> Result<u64, i32> {
            Err(horreum::service::NO_DEVICE)
        }
    }
}
