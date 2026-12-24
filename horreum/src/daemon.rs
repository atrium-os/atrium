//! horreumd's glue (backup.md §13.11): portcullisd's and dispensatord's
//! answers turned into the service's sources and disks, one request read
//! and answered, and the person's confirmation on Sigillum's sheet before
//! a version is deleted or restored. The sockets and the device are
//! behind traits so this is host-tested; `bin/horreumd.rs` adds them.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;

use atrium_media::Volume;
use portcullis_ipc::BackupPersona;
use sigillum_proto::client::Purpose;

use crate::service::{Attached, Kernel, Service, Source, SourceFolder};
use crate::wire::{self, Caller, Folder, Persona, Reply, Request};

/// Connections served at once, and from one uid. A restore or a delete
/// waits on the person's sheet for minutes, so these bound threads, not
/// work.
pub const MAX_CONNECTIONS: usize = 16;
pub const MAX_PER_UID: usize = 4;
/// How long a peer may take to send its request.
pub const READ_SECS: u64 = 10;
/// How often the sources and the disks are asked for again.
pub const REFRESH_NS: u64 = 60 * 1_000_000_000;

/// Who is at the seat, as portcullisd says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub person: String,
    pub login_uid: u32,
}

/// portcullisd's answer as the service's sources, and which personas are
/// open now. A persona whose volume isn't a uuid, or a folder name with a
/// control in it, refuses the whole answer, as the service does.
pub fn sources(personas: &[BackupPersona]) -> Result<(Vec<Source>, BTreeMap<Persona, bool>), String> {
    let mut out = Vec::with_capacity(personas.len().min(crate::service::MAX_PERSONAS));
    let mut open = BTreeMap::new();
    for p in personas {
        let volume = wire::disk_uuid(&p.volume_uuid).ok_or("a persona's volume is not a uuid")?;
        out.push(Source {
            persona: p.persona.clone(),
            volume,
            group: p.group,
            folders: p.folders.iter().map(|f| SourceFolder { domain: f.domain, name: f.name.clone(), restore_root: f.restore_root }).collect(),
            restore_pending: p.restore_pending,
        });
        open.insert(p.persona.clone(), p.open);
    }
    Ok((out, open))
}

/// The personas that went from locked to open: each one's copy that met a
/// lock is due at its unlock (§13.3). A persona first seen open is not an
/// unlock: the schedule already has it due.
pub fn unlocks(before: &BTreeMap<Persona, bool>, now: &BTreeMap<Persona, bool>) -> Vec<Persona> {
    now.iter().filter(|(p, &o)| o && before.get(*p) == Some(&false)).map(|(p, _)| p.clone()).collect()
}

/// dispensatord's volumes as the attached backup disks. Anything else, or
/// a backup disk without a uuid, is not one.
pub fn attached(volumes: &[Volume]) -> Vec<Attached> {
    volumes
        .iter()
        .filter(|v| v.backup)
        .filter_map(|v| wire::disk_uuid(&v.uuid).map(|uuid| Attached { uuid, part: v.part.clone(), read_only: v.read_only }))
        .collect()
}

/// A version's time in the person's words for the sheet: "22 Dec 2026,
/// 14:05" in local time.
pub fn when(ns: u64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = libc::time_t::try_from(ns / 1_000_000_000).unwrap_or(libc::time_t::MAX);
    // SAFETY: tm is plain data that localtime_r fills.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return "an unknown time".into();
    }
    let month = usize::try_from(tm.tm_mon).ok().and_then(|m| MONTHS.get(m)).unwrap_or(&"?");
    format!("{} {} {}, {:02}:{:02}", tm.tm_mday, month, i64::from(tm.tm_year) + 1900, tm.tm_hour, tm.tm_min)
}

/// The person confirms on Sigillum's sheet.
pub trait Confirm {
    fn confirm(&mut self, user: &str, purpose: Purpose) -> Result<(), String>;
}

/// The sheet, then a look at whether the caller still waits: a person who
/// pressed Cancel in Files while the sheet showed closed the connection, so
/// a yes on the sheet starts nothing (backup.md §14.3, B3 review).
pub struct WhileAsked<'a> {
    pub inner: &'a mut dyn Confirm,
    pub gone: &'a dyn Fn() -> bool,
}

impl Confirm for WhileAsked<'_> {
    fn confirm(&mut self, user: &str, purpose: Purpose) -> Result<(), String> {
        self.inner.confirm(user, purpose)?;
        if (self.gone)() {
            return Err("cancelled where it was asked".into());
        }
        Ok(())
    }
}

/// Has the peer on `c` closed its end? Nothing more may come on it after
/// the request, so anything readable is a hang-up or a misbehaving peer:
/// both are gone.
pub fn peer_gone(c: &UnixStream) -> bool {
    let mut p = libc::pollfd { fd: c.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd on the stack, for a descriptor `c` keeps open.
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    n != 0
}

/// The kernel, with the restore (which takes the new folder's descriptor).
pub trait Device: Kernel {
    /// Restore one version into `dir`; ends when the restore ended. The
    /// descriptor is the kernel's from the first call on.
    fn restore(&mut self, vol: [u8; 16], group: u64, domain: u64, generation: u64, dir: OwnedFd) -> Result<u64, i32>;
}

/// portcullisd's side of a restored persona's restore (backup.md §15.10):
/// a waiting folder's root by its name, and the end of the restore.
pub trait Home {
    /// The root and its domain here; the descriptor is CAP_FSTAT.
    fn target(&mut self, persona: &Persona, name: &str) -> Result<OwnedFd, String>;
    fn finished(&mut self, persona: &Persona) -> Result<(), String>;
}

/// The folders' names for the sheet: "Documents, Pictures", at most 160
/// bytes ("and N more" past that).
pub fn folder_words(names: &[String]) -> String {
    let mut out = String::new();
    for (i, n) in names.iter().enumerate() {
        let next = if out.is_empty() { n.clone() } else { format!("{out}, {n}") };
        let more = names.len() - i - 1;
        let tail = if more > 0 { format!(" and {more} more") } else { String::new() };
        if next.len() + tail.len() > 160 - 16 {
            return format!("{out} and {} more", names.len() - i);
        }
        out = next;
    }
    out
}

/// RESTOREHOME: the plan, the sheet, then each folder restored into its
/// waiting root; the restore ends (portcullisd told) when nothing failed,
/// so a failure can be tried again.
fn restore_home(
    svc: &Mutex<Service>,
    dev: &mut dyn Device,
    confirm: &mut dyn Confirm,
    home: &mut dyn Home,
    seat: &Seat,
    disk: &str,
    persona: &Persona,
) -> Reply {
    let (plan, part) = {
        let Ok(s) = svc.lock() else { return Reply::Failed("horreumd is stopping".into()) };
        let plan = match s.home_plan(dev, disk, persona) {
            Ok(p) => p,
            Err(e) => return Reply::Refused(e),
        };
        (plan, s.part(disk).unwrap_or_default())
    };
    if plan.items.is_empty() {
        return Reply::Refused(format!("nothing on this disk to bring back here{}", if plan.skipped.is_empty() { String::new() } else { format!(" ({})", plan.skipped.join("; ")) }));
    }
    let names: Vec<String> = plan.items.iter().map(|i| i.name.clone()).collect();
    let newest = plan.items.iter().map(|i| i.time_ns).max().unwrap_or(0);
    let purpose = Purpose::BackupHome {
        persona: sigillum_persona(persona),
        folders: folder_words(&names),
        disk: if part.is_empty() { "the backup disk".into() } else { part },
        when: when(newest),
    };
    if let Err(e) = confirm.confirm(&seat.person, purpose) {
        return Reply::Refused(e);
    }
    let (mut restored, mut skipped, mut failed) = (Vec::new(), plan.skipped.clone(), false);
    for i in &plan.items {
        let fd = match home.target(persona, &i.name) {
            Ok(fd) => fd,
            Err(e) => {
                skipped.push(format!("{}: {e}", i.name));
                failed = true;
                continue;
            }
        };
        match dev.restore(plan.disk, plan.group, i.old, i.generation, fd) {
            Ok(_) => restored.push(i.name.clone()),
            Err(e) => {
                skipped.push(format!("{}: {}", i.name, crate::service::restore_words(e)));
                failed = true;
            }
        }
    }
    if !failed {
        if let Err(e) = home.finished(persona) {
            skipped.push(format!("the restore stays open: {e}"));
        }
    }
    Reply::HomeRestored { restored, skipped }
}

/// The version's time on `disk`, for the sheet's words.
fn version_time(k: &mut dyn Kernel, uuid: [u8; 16], group: u64, folder: Folder, generation: u64) -> Result<u64, Reply> {
    match k.list(uuid, group, folder) {
        Ok(l) => l
            .versions
            .iter()
            .find(|v| v.generation == generation)
            .map(|v| v.time_ns)
            .ok_or_else(|| Reply::Refused("no such version".into())),
        Err(e) => Err(Reply::Failed(crate::service::words(e))),
    }
}

/// What the sheet shows: the persona as Sigillum takes it, the folder's
/// name, and the version's time; or the refusal to answer with.
fn sheet(
    svc: &Mutex<Service>,
    k: &mut dyn Kernel,
    disk: &str,
    persona: &Persona,
    folder: Folder,
    generation: u64,
) -> Result<([u8; 16], u64, String, String), Reply> {
    let (uuid, group, name) = {
        let s = svc.lock().map_err(|_| Reply::Failed("horreumd is stopping".into()))?;
        let (uuid, group) = s.target(disk, persona, folder).map_err(Reply::Refused)?;
        (uuid, group, s.folder_name(persona, folder).unwrap_or_default())
    };
    let t = version_time(k, uuid, group, folder, generation)?;
    Ok((uuid, group, name, when(t)))
}

/// One request: `caller` already told from the peer's uid, `fd` the
/// message's descriptor if it carried one. Only RESTORE keeps it.
#[allow(clippy::too_many_arguments)]
pub fn answer(
    svc: &Mutex<Service>,
    dev: &mut dyn Device,
    confirm: &mut dyn Confirm,
    home: &mut dyn Home,
    seat: &Seat,
    caller: &Caller,
    req: Request,
    fd: Option<OwnedFd>,
    now: u64,
    wake: &dyn Fn(),
) -> Reply {
    let scope = match wire::allowed(caller, &req) {
        Ok(s) => s,
        Err(e) => return Reply::Refused(e),
    };
    if fd.is_some() != wire::takes_descriptor(&req) {
        return Reply::Refused(if fd.is_some() { "a descriptor this request doesn't take" } else { "no folder came" }.into());
    }
    let Ok(mut s) = svc.lock() else { return Reply::Failed("horreumd is stopping".into()) };
    match req {
        Request::Status => Reply::Status(s.status(&scope)),
        Request::List { disk, persona, folder } => s.versions(dev, &disk, &persona, folder),
        Request::Now { persona } => {
            let r = s.now(&persona, now);
            drop(s);
            if matches!(r, Reply::Queued { .. }) {
                wake();
            }
            r
        }
        Request::Retire { disk, persona, folder, generation } => {
            drop(s);
            let (_, _, name, at) = match sheet(svc, dev, &disk, &persona, folder, generation) {
                Ok(v) => v,
                Err(r) => return r,
            };
            let purpose = Purpose::Backup { restore: false, persona: sigillum_persona(&persona), folder: name, when: at, into: String::new() };
            if let Err(e) = confirm.confirm(&seat.person, purpose) {
                return Reply::Refused(e);
            }
            let Ok(mut s) = svc.lock() else { return Reply::Failed("horreumd is stopping".into()) };
            s.retire(dev, &disk, &persona, folder, generation)
        }
        Request::RestoreHome { disk, persona } => {
            if !s.begin_home(&persona) {
                return Reply::Refused(format!("{} is already being brought back", sigillum_persona(&persona)));
            }
            drop(s);
            let r = restore_home(svc, dev, confirm, home, seat, &disk, &persona);
            if let Ok(mut s) = svc.lock() {
                s.end_home(&persona);
            }
            r
        }
        Request::StartFresh { persona } => {
            if !s.pending().contains(&persona) {
                return Reply::Refused(format!("{} isn't waiting for its files", sigillum_persona(&persona)));
            }
            if !s.begin_home(&persona) {
                return Reply::Refused(format!("{} is being brought back; wait for it to end", sigillum_persona(&persona)));
            }
            drop(s);
            let r = match home.finished(&persona) {
                Ok(()) => Reply::Done,
                Err(e) => Reply::Failed(e),
            };
            if let Ok(mut s) = svc.lock() {
                s.end_home(&persona);
            }
            r
        }
        Request::Restore { disk, persona, folder, generation, into } => {
            drop(s);
            let Some(fd) = fd else { return Reply::Refused("no folder came".into()) };
            let (uuid, group, name, at) = match sheet(svc, dev, &disk, &persona, folder, generation) {
                Ok(v) => v,
                Err(r) => return r,
            };
            let purpose = Purpose::Backup { restore: true, persona: sigillum_persona(&persona), folder: name, when: at, into };
            if let Err(e) = confirm.confirm(&seat.person, purpose) {
                return Reply::Refused(e);
            }
            match dev.restore(uuid, group, folder, generation, fd) {
                Ok(inodes) => Reply::Restored { inodes },
                Err(e) => Reply::Failed(crate::service::restore_words(e)),
            }
        }
    }
}

/// A persona as Sigillum's Backup purpose names it.
fn sigillum_persona(p: &Persona) -> String {
    p.clone().unwrap_or_else(|| "personal".into())
}

/// Read one request frame, with at most one descriptor (taken only from
/// the frame's first bytes, where a sender puts it).
pub fn read_request(conn: &mut UnixStream) -> Result<(Request, Option<OwnedFd>), String> {
    let head_len = aqueduct::envelope::HEADER_LEN;
    let mut head = [0u8; aqueduct::envelope::HEADER_LEN];
    let got = atrium_fdpass::recv(conn.as_raw_fd(), &mut head, 1).map_err(|e| e.to_string())?;
    let mut fds = got.fds;
    if fds.len() > 1 {
        return Err("more than one descriptor".into());
    }
    if got.n < head_len {
        conn.read_exact(&mut head[got.n..]).map_err(|e| e.to_string())?;
    }
    let len = wire::header(&head, wire::REQUEST_FLAGS, wire::MAX_REQUEST)?;
    let mut frame = Vec::with_capacity(head_len + len);
    frame.extend_from_slice(&head);
    frame.resize(head_len + len, 0);
    conn.read_exact(&mut frame[head_len..]).map_err(|e| e.to_string())?;
    let req: Request = wire::decode(&frame, wire::REQUEST_FLAGS, wire::MAX_REQUEST)?;
    Ok((req, fds.pop()))
}

/// Write the reply frame.
pub fn write_reply(conn: &mut UnixStream, reply: &Reply) -> io::Result<()> {
    let frame = wire::encode(reply, wire::REPLY_FLAGS, wire::MAX_REPLY).map_err(io::Error::other)?;
    conn.write_all(&frame)
}

/// A count of live connections, in all and per uid, that refuses past the
/// bounds; a [`Slot`] gives its place back when dropped.
/// It is taken before a thread is made for the connection, so a flood of
/// connections makes no threads (HD-L1).
#[derive(Default)]
pub struct Slots(Mutex<BTreeMap<u32, usize>>);

pub struct Slot {
    slots: std::sync::Arc<Slots>,
    uid: u32,
}

impl Slots {
    pub fn take(self: &std::sync::Arc<Self>, uid: u32) -> Option<Slot> {
        let mut m = self.0.lock().ok()?;
        let total: usize = m.values().sum();
        let mine = m.get(&uid).copied().unwrap_or(0);
        if total >= MAX_CONNECTIONS || mine >= MAX_PER_UID {
            return None;
        }
        m.insert(uid, mine + 1);
        Some(Slot { slots: self.clone(), uid })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Ok(mut m) = self.slots.0.lock() {
            if let Some(n) = m.get_mut(&self.uid) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    m.remove(&self.uid);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev;
    use crate::retention::Utc;
    use portcullis_ipc::BackupFolder;

    const DISK: &str = "dddddddddddddddddddddddddddddddd";
    const VOL: &str = "05050505050505050505050505050505";

    fn persona(name: Option<&str>, open: bool) -> BackupPersona {
        BackupPersona {
            persona: name.map(Into::into),
            volume_uuid: VOL.into(),
            group: 7,
            open,
            folders: vec![BackupFolder { domain: 3, name: "Documents".into(), restore_root: false }],
            restore_pending: false,
        }
    }

    fn vol(backup: bool, uuid: &str, read_only: bool) -> Volume {
        Volume {
            part: "da0p1".into(),
            mountpoint: String::new(),
            size_bytes: 1,
            free_bytes: 1,
            read_only,
            label: String::new(),
            persona: String::new(),
            locked: false,
            recovery: false,
            older: read_only,
            backup,
            uuid: uuid.into(),
        }
    }

    #[derive(Default)]
    struct K {
        calls: Vec<String>,
        restored: Option<i32>,
    }
    impl Kernel for K {
        fn copy(&mut self, _: [u8; 16], _: u64, _: [u8; 16]) -> Result<dev::Copy, i32> {
            self.calls.push("copy".into());
            Ok(dev::Copy::default())
        }
        fn list(&mut self, _: [u8; 16], _: u64, d: u64) -> Result<dev::Listed, i32> {
            self.calls.push(format!("list {d}"));
            Ok(dev::Listed {
                versions: vec![dev::Version { generation: 9, time_ns: 1_766_400_000_000_000_000, ..Default::default() }],
                bytes: 100,
                free: 50,
            })
        }
        fn retire(&mut self, _: [u8; 16], _: u64, d: u64, g: u64) -> Result<(), i32> {
            self.calls.push(format!("retire {d} {g}"));
            Ok(())
        }
    }
    impl Device for K {
        fn restore(&mut self, _: [u8; 16], _: u64, d: u64, g: u64, dir: OwnedFd) -> Result<u64, i32> {
            self.calls.push(format!("restore {d} {g}"));
            self.restored = Some(dir.as_raw_fd());
            Ok(5)
        }
    }

    struct C {
        asked: Vec<(String, Purpose)>,
        yes: bool,
    }
    impl Confirm for C {
        fn confirm(&mut self, user: &str, p: Purpose) -> Result<(), String> {
            self.asked.push((user.into(), p));
            if self.yes {
                Ok(())
            } else {
                Err("not confirmed".into())
            }
        }
    }

    #[derive(Default)]
    struct H {
        calls: Vec<String>,
        refuse: Option<String>,
    }
    impl Home for H {
        fn target(&mut self, p: &Persona, name: &str) -> Result<OwnedFd, String> {
            self.calls.push(format!("target {} {name}", sigillum_persona(p)));
            match &self.refuse {
                Some(n) if n == name => Err("not waiting".into()),
                _ => Ok(fd()),
            }
        }
        fn finished(&mut self, p: &Persona) -> Result<(), String> {
            self.calls.push(format!("finished {}", sigillum_persona(p)));
            Ok(())
        }
    }

    /// Work restored from the disk: Documents (domain 30 here) and
    /// Pictures (31) wait; the disk's names say Documents was 3, Pictures
    /// 4, Projects 5 (no folder here), and Music twice (6, 7).
    fn restored_work() -> Mutex<Service> {
        let mut s = Service::default();
        let mut w = persona(Some("work"), true);
        w.restore_pending = true;
        w.folders = vec![
            BackupFolder { domain: 30, name: "Documents".into(), restore_root: true },
            BackupFolder { domain: 31, name: "Pictures".into(), restore_root: true },
            BackupFolder { domain: 32, name: "Music".into(), restore_root: true },
            BackupFolder { domain: 33, name: ".atrium/apps".into(), restore_root: false },
        ];
        let (src, _) = sources(&[persona(None, true), w]).unwrap();
        s.set_sources(src).unwrap();
        s.set_disks(&attached(&[vol(true, DISK, false)])).unwrap();
        let names = [(3, "Documents"), (4, "Pictures"), (5, "Projects"), (6, "Music"), (7, "Music")];
        s.set_names(wire::disk_uuid(DISK).unwrap(), 7, names.iter().map(|(d, n)| (*d, n.to_string())).collect());
        Mutex::new(s)
    }

    #[test]
    fn a_restored_persona_gets_its_folders_back_by_name_after_the_sheet() {
        let w = Some("work".to_string());
        let ask = || Request::RestoreHome { disk: DISK.into(), persona: Some("work".into()) };
        // Refused on the sheet: nothing restored, nothing asked of portcullisd.
        let svc = restored_work();
        let (mut k, mut c, mut h) = (K::default(), C { asked: vec![], yes: false }, H::default());
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Curia, ask(), None, 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)), "{r:?}");
        assert!(h.calls.is_empty() && !k.calls.iter().any(|c| c.starts_with("restore")));
        match &c.asked[0].1 {
            Purpose::BackupHome { persona, folders, disk, .. } => {
                assert_eq!((persona.as_str(), folders.as_str(), disk.as_str()), ("work", "Documents, Pictures", "da0p1"));
            }
            p => panic!("{p:?}"),
        }
        // Yes: each folder into its own root from its old domain, then the end.
        c.yes = true;
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Curia, ask(), None, 0, &|| {});
        let Reply::HomeRestored { restored, skipped } = r else { panic!("{r:?}") };
        assert_eq!(restored, ["Documents", "Pictures"]);
        assert!(skipped.iter().any(|x| x.starts_with("Music: two old folders")), "{skipped:?}");
        assert!(skipped.iter().any(|x| x.starts_with("Projects: no folder")), "{skipped:?}");
        let plan = svc.lock().unwrap().home_plan(&mut k, DISK, &w).unwrap();
        assert_eq!(plan.left, ["Projects"], "said on the banner");
        assert!(k.calls.contains(&"restore 3 9".to_string()) && k.calls.contains(&"restore 4 9".to_string()), "{:?}", k.calls);
        assert_eq!(h.calls, ["target work Documents", "target work Pictures", "finished work"]);
        // A folder that fails stays open: no end of the restore.
        let svc = restored_work();
        let mut h = H { refuse: Some("Pictures".into()), ..H::default() };
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Curia, ask(), None, 0, &|| {});
        assert!(matches!(&r, Reply::HomeRestored { restored, .. } if restored == &["Documents"]), "{r:?}");
        assert!(!h.calls.iter().any(|c| c.starts_with("finished")));
        // Start fresh: no sheet, the end told; and only for a waiting persona.
        let mut c = C { asked: vec![], yes: true };
        let mut h = H::default();
        // One at a time per persona: not while a bring-back runs.
        assert!(svc.lock().unwrap().begin_home(&w));
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Curia, Request::StartFresh { persona: w.clone() }, None, 0, &|| {});
        assert!(matches!(&r, Reply::Refused(e) if e.contains("being brought back")), "{r:?}");
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Curia, ask(), None, 0, &|| {});
        assert!(matches!(&r, Reply::Refused(e) if e.contains("already")), "{r:?}");
        assert!(h.calls.is_empty() && c.asked.is_empty());
        svc.lock().unwrap().end_home(&w);
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Curia, Request::StartFresh { persona: w }, None, 0, &|| {});
        assert_eq!(r, Reply::Done);
        assert!(c.asked.is_empty());
        assert_eq!(h.calls, ["finished work"]);
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Curia, Request::StartFresh { persona: None }, None, 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)));
        // Only Settings asks.
        let r = answer(&svc, &mut k, &mut c, &mut h, &seat(), &Caller::Login, ask(), None, 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)));
    }

    #[test]
    fn folder_words_stay_short() {
        assert_eq!(folder_words(&["Documents".into(), "Pictures".into()]), "Documents, Pictures");
        let many: Vec<String> = (0..40).map(|i| format!("Folder number {i}")).collect();
        let w = folder_words(&many);
        assert!(w.len() <= 160 && w.ends_with("more"), "{w}");
    }

    fn service() -> Mutex<Service> {
        let mut s = Service::default();
        let (src, _) = sources(&[persona(None, true), persona(Some("work"), true)]).unwrap();
        s.set_sources(src).unwrap();
        s.set_disks(&attached(&[vol(true, DISK, false)])).unwrap();
        // One run so the disk knows both personas are adopted.
        let mut k = K::default();
        for p in [None, Some("work".to_string())] {
            s.run(&mut k, wire::disk_uuid(DISK).unwrap(), &p, 0, &Utc);
        }
        Mutex::new(s)
    }

    fn seat() -> Seat {
        Seat { person: "alice".into(), login_uid: 1001 }
    }

    fn fd() -> OwnedFd {
        OwnedFd::from(std::fs::File::open("/dev/null").unwrap())
    }

    #[test]
    fn sources_and_disks_come_from_their_answers() {
        let (src, open) = sources(&[persona(None, true), persona(Some("work"), false)]).unwrap();
        assert_eq!(src.len(), 2);
        assert_eq!(src[1].folders, vec![SourceFolder { domain: 3, name: "Documents".into(), restore_root: false }]);
        assert_eq!(open.get(&Some("work".into())), Some(&false));
        let mut bad = persona(None, true);
        bad.volume_uuid = "not a uuid".into();
        assert!(sources(&[bad]).is_err());

        let disks = attached(&[vol(true, DISK, false), vol(false, DISK, false), vol(true, "", false), vol(true, DISK, true)]);
        assert_eq!(disks.len(), 2, "a stick and a backup disk without a uuid are not disks");
        assert!(!disks[0].read_only && disks[1].read_only);
    }

    #[test]
    fn an_unlock_is_locked_then_open() {
        let w = Some("work".to_string());
        let before = BTreeMap::from([(None, true), (w.clone(), false)]);
        let after = BTreeMap::from([(None, true), (w.clone(), true), (Some("new".into()), true)]);
        assert_eq!(unlocks(&before, &after), vec![w]);
        assert!(unlocks(&after, &after).is_empty());
    }

    #[test]
    fn retire_asks_the_person_in_words_then_retires() {
        let svc = service();
        let mut k = K::default();
        let mut c = C { asked: vec![], yes: false };
        let req = Request::Retire { disk: DISK.into(), persona: Some("work".into()), folder: 3, generation: 9 };
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Curia, req.clone(), None, 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)), "{r:?}");
        assert!(!k.calls.iter().any(|c| c.starts_with("retire")), "refused on the sheet: nothing retired");
        let (user, p) = &c.asked[0];
        assert_eq!(user, "alice");
        match p {
            Purpose::Backup { restore, persona, folder, when: w, into } => {
                assert!(!restore);
                assert!(into.is_empty(), "a delete names nowhere");
                assert_eq!((persona.as_str(), folder.as_str()), ("work", "Documents"));
                assert_eq!(w, &when(1_766_400_000_000_000_000));
            }
            other => panic!("{other:?}"),
        }
        c.yes = true;
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Curia, req, None, 0, &|| {});
        assert_eq!(r, Reply::Done);
        assert!(k.calls.iter().any(|c| c == "retire 3 9"));
    }

    #[test]
    fn no_sheet_for_a_version_that_isnt_there_or_a_caller_that_may_not() {
        let svc = service();
        let mut k = K::default();
        let mut c = C { asked: vec![], yes: true };
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Curia,
            Request::Retire { disk: DISK.into(), persona: None, folder: 3, generation: 8 }, None, 0, &|| {});
        assert_eq!(r, Reply::Refused("no such version".into()));
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Persona(None),
            Request::Retire { disk: DISK.into(), persona: None, folder: 3, generation: 9 }, None, 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)));
        // A folder that isn't the persona's own is refused before any sheet.
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Curia,
            Request::Retire { disk: DISK.into(), persona: None, folder: 4, generation: 9 }, None, 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)));
        assert!(c.asked.is_empty(), "{:?}", c.asked);
    }

    #[test]
    fn restore_needs_its_folder_and_the_sheet() {
        let svc = service();
        let mut k = K::default();
        let mut c = C { asked: vec![], yes: true };
        let req = Request::Restore { disk: DISK.into(), persona: None, folder: 3, generation: 9, into: "Documents 2".into() };
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Scrinium, req.clone(), None, 0, &|| {});
        assert_eq!(r, Reply::Refused("no folder came".into()));
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Scrinium, Request::Status, Some(fd()), 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)), "a descriptor on another request");
        assert!(c.asked.is_empty());
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Scrinium, req.clone(), Some(fd()), 0, &|| {});
        assert_eq!(r, Reply::Restored { inodes: 5 });
        assert!(matches!(&c.asked[0].1, Purpose::Backup { restore: true, persona, into, .. } if persona == "personal" && into == "Documents 2"));
        c.yes = false;
        k.restored = None;
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Scrinium, req, Some(fd()), 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)));
        assert_eq!(k.restored, None, "refused on the sheet: nothing restored");
    }

    #[test]
    fn a_caller_gone_by_the_time_of_the_yes_starts_nothing() {
        let svc = service();
        let mut k = K::default();
        let mut c = C { asked: vec![], yes: true };
        let (mine, theirs) = UnixStream::pair().unwrap();
        assert!(!peer_gone(&mine), "still waiting");
        drop(theirs);
        assert!(peer_gone(&mine), "Cancel closed it");
        let gone = || peer_gone(&mine);
        let mut w = WhileAsked { inner: &mut c, gone: &gone };
        let req = Request::Restore { disk: DISK.into(), persona: None, folder: 3, generation: 9, into: "Documents 2".into() };
        let r = answer(&svc, &mut k, &mut w, &mut H::default(), &seat(), &Caller::Scrinium, req, Some(fd()), 0, &|| {});
        assert!(matches!(&r, Reply::Refused(m) if m.contains("cancelled")), "{r:?}");
        assert_eq!(k.restored, None, "nothing restored");
        assert_eq!(c.asked.len(), 1, "the sheet was asked");
    }

    #[test]
    fn now_wakes_the_worker_only_when_queued() {
        let svc = service();
        let mut k = K::default();
        let mut c = C { asked: vec![], yes: true };
        let woke = std::cell::Cell::new(0);
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Login, Request::Now { persona: None }, None, 1, &|| woke.set(woke.get() + 1));
        assert!(matches!(r, Reply::Queued { .. }), "{r:?}");
        assert_eq!(woke.get(), 1);
        let r = answer(&svc, &mut k, &mut c, &mut H::default(), &seat(), &Caller::Login, Request::Now { persona: Some("gone".into()) }, None, 1, &|| woke.set(woke.get() + 1));
        assert!(matches!(r, Reply::Refused(_)));
        assert_eq!(woke.get(), 1);
    }

    #[test]
    fn a_request_frame_round_trips_with_its_descriptor() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let req = Request::Restore { disk: DISK.into(), persona: None, folder: 3, generation: 9, into: "Documents 2".into() };
        let frame = wire::encode(&req, wire::REQUEST_FLAGS, wire::MAX_REQUEST).unwrap();
        let null = fd();
        atrium_fdpass::send(a.as_raw_fd(), &frame, &[null.as_raw_fd()]).unwrap();
        let (got, fd) = read_request(&mut b).unwrap();
        assert_eq!(got, req);
        assert!(fd.is_some());
        // A header announcing more than a request may be is refused unread.
        let mut big = wire::encode(&Request::Status, wire::REQUEST_FLAGS, wire::MAX_REQUEST).unwrap();
        big[aqueduct::envelope::HEADER_LEN - 4..aqueduct::envelope::HEADER_LEN].copy_from_slice(&u32::MAX.to_le_bytes());
        a.write_all(&big).unwrap();
        assert!(read_request(&mut b).is_err());
    }

    #[test]
    fn slots_are_bounded_in_all_and_per_uid() {
        let s = std::sync::Arc::new(Slots::default());
        let mine: Vec<_> = (0..MAX_PER_UID).map(|_| s.take(5).unwrap()).collect();
        assert!(s.take(5).is_none());
        let others: Vec<_> = (0..MAX_CONNECTIONS - MAX_PER_UID).map(|i| s.take(100 + i as u32).unwrap()).collect();
        assert!(s.take(6).is_none(), "all taken");
        drop(mine);
        assert!(s.take(5).is_some());
        drop(others);
    }
}
