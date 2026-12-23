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
            folders: p.folders.iter().map(|f| SourceFolder { domain: f.domain, name: f.name.clone() }).collect(),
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
            folders: vec![BackupFolder { domain: 3, name: "Documents".into() }],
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
        assert_eq!(src[1].folders, vec![SourceFolder { domain: 3, name: "Documents".into() }]);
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
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Curia, req.clone(), None, 0, &|| {});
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
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Curia, req, None, 0, &|| {});
        assert_eq!(r, Reply::Done);
        assert!(k.calls.iter().any(|c| c == "retire 3 9"));
    }

    #[test]
    fn no_sheet_for_a_version_that_isnt_there_or_a_caller_that_may_not() {
        let svc = service();
        let mut k = K::default();
        let mut c = C { asked: vec![], yes: true };
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Curia,
            Request::Retire { disk: DISK.into(), persona: None, folder: 3, generation: 8 }, None, 0, &|| {});
        assert_eq!(r, Reply::Refused("no such version".into()));
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Persona(None),
            Request::Retire { disk: DISK.into(), persona: None, folder: 3, generation: 9 }, None, 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)));
        // A folder that isn't the persona's own is refused before any sheet.
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Curia,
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
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Scrinium, req.clone(), None, 0, &|| {});
        assert_eq!(r, Reply::Refused("no folder came".into()));
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Scrinium, Request::Status, Some(fd()), 0, &|| {});
        assert!(matches!(r, Reply::Refused(_)), "a descriptor on another request");
        assert!(c.asked.is_empty());
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Scrinium, req.clone(), Some(fd()), 0, &|| {});
        assert_eq!(r, Reply::Restored { inodes: 5 });
        assert!(matches!(&c.asked[0].1, Purpose::Backup { restore: true, persona, into, .. } if persona == "personal" && into == "Documents 2"));
        c.yes = false;
        k.restored = None;
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Scrinium, req, Some(fd()), 0, &|| {});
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
        let r = answer(&svc, &mut k, &mut w, &seat(), &Caller::Scrinium, req, Some(fd()), 0, &|| {});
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
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Login, Request::Now { persona: None }, None, 1, &|| woke.set(woke.get() + 1));
        assert!(matches!(r, Reply::Queued { .. }), "{r:?}");
        assert_eq!(woke.get(), 1);
        let r = answer(&svc, &mut k, &mut c, &seat(), &Caller::Login, Request::Now { persona: Some("gone".into()) }, None, 1, &|| woke.set(woke.get() + 1));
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
