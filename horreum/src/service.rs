//! horreumd's core (backup.md §13.3, §13.9): which disks are attached,
//! which folders each persona has, which copies are due, a copy of one
//! persona to one disk folder by folder with the versions kept by rule, and
//! the answers. The kernel is behind [`Kernel`], so all of it is
//! host-tested; the daemon adds sockets and the device.
//!
//! Nothing is kept on disk: the disks hold the versions, the adoption on a
//! disk says which persona goes there (BK_LIST answers EPERM otherwise),
//! and the sources come from portcullisd at each login.

use std::collections::BTreeMap;

use crate::dev;
use crate::retention::{self, Calendar};
use crate::schedule::Schedule;
use crate::wire::{self, DiskStatus, Folder, FolderStatus, Persona, PersonaStatus, Reply, Scope};

/// The most folders one persona may name, and the most personas and disks
/// held: every one is a kernel call per hour.
pub const MAX_FOLDERS: usize = 64;
pub const MAX_PERSONAS: usize = 64;
pub const MAX_DISKS: usize = 8;
/// A folder's name, in bytes.
pub const MAX_NAME: usize = 255;

/// One folder of a persona: a quota domain of its group on its volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFolder {
    pub domain: Folder,
    pub name: String,
    /// An empty root waiting for its one restore (backup.md §15.10).
    pub restore_root: bool,
}

/// A persona's folders, as portcullisd answers them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub persona: Persona,
    pub volume: [u8; 16],
    pub group: u64,
    pub folders: Vec<SourceFolder>,
    /// Restored from a backup disk, its files not back yet (§15.10).
    pub restore_pending: bool,
}

/// One folder a restored persona gets back: its name here, the old
/// folder on the disk it comes from (its quota domain there), and the
/// version (the newest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeItem {
    pub name: String,
    pub old: Folder,
    pub generation: u64,
    pub time_ns: u64,
}

/// What RESTOREHOME does on one disk: the folders it brings back, and
/// the names it can't, each with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomePlan {
    pub disk: [u8; 16],
    pub group: u64,
    pub items: Vec<HomeItem>,
    pub skipped: Vec<String>,
    /// Old folders' names with no folder of that name here.
    pub left: Vec<String>,
}

/// An attached backup disk, as dispensatord answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    pub uuid: [u8; 16],
    /// dispensatord's name for it, which Settings' "Back up <persona> to
    /// this disk" names (BACKUP_ADOPT).
    pub part: String,
    /// An older copy, mounted read-only for restore (§13.8): never copied
    /// to and never retired on.
    pub read_only: bool,
}

/// The kernel's backup calls. `copy` returns once the copy ended (the
/// device's EAGAIN is waited out inside).
pub trait Kernel {
    fn copy(&mut self, src: [u8; 16], domain: u64, dst: [u8; 16]) -> Result<dev::Copy, i32>;
    fn list(&mut self, vol: [u8; 16], group: u64, domain: u64) -> Result<dev::Listed, i32>;
    fn retire(&mut self, vol: [u8; 16], group: u64, domain: u64, generation: u64) -> Result<(), i32>;
}

/// A copy to run: the disk, the persona's folders, and whether the disk
/// is an older copy.
#[derive(Debug, Clone)]
pub struct Job {
    pub disk: [u8; 16],
    pub src: Source,
    pub read_only: bool,
}

/// What a copy found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub adopted: Option<bool>,
    pub space: Option<(u64, u64)>,
    pub locked: bool,
    pub error: Option<String>,
    /// Each folder listed: its newest version now (None: it has none).
    pub newest: Vec<(Folder, Option<wire::Version>)>,
}

/// The kernel's part of a copy, folder by folder, then the versions kept
/// by rule (§5). A disk that has not adopted the persona answers EPERM to
/// the first LIST, and nothing is copied. A locked persona stops the copy
/// until its unlock. A read-only disk is only listed.
pub fn execute(k: &mut dyn Kernel, job: &Job, now: u64, cal: &dyn Calendar) -> Outcome {
    let (disk, src) = (job.disk, &job.src);
    let mut out = Outcome::default();
    for f in &src.folders {
        // Adoption first: LIST answers EPERM for a group the disk doesn't
        // hold, and copying would answer the same.
        match k.list(disk, src.group, f.domain) {
            Err(e) if e == libc::EPERM => {
                return Outcome { adopted: Some(false), ..Outcome::default() };
            }
            Err(e) => {
                out.error = Some(format!("{}: {}", f.name, words(e)));
                continue;
            }
            Ok(l) => {
                out.adopted = Some(true);
                out.space = Some((l.bytes, l.free));
            }
        }
        if !job.read_only {
            match k.copy(src.volume, f.domain, disk) {
                Ok(_) => {}
                // A commit no newer than the newest version: nothing new.
                Err(e) if e == libc::EALREADY => {}
                Err(e) if e == libc::EACCES => {
                    out.locked = true;
                    out.error = Some(words(e));
                    break;
                }
                Err(e) => {
                    out.error = Some(format!("{}: {}", f.name, words(e)));
                    // A full disk is not made room for by retiring a
                    // version that isn't due (§13.3), so go on to the
                    // rule; any other failure leaves the folder alone.
                    if e != libc::ENOSPC {
                        continue;
                    }
                }
            }
        }
        match k.list(disk, src.group, f.domain) {
            Ok(l) => {
                out.space = Some((l.bytes, l.free));
                let vs: Vec<retention::Version> = l
                    .versions
                    .iter()
                    .map(|v| retention::Version { generation: v.generation, time_ns: v.time_ns })
                    .collect();
                if !job.read_only {
                    let full = retention::full(l.bytes, l.free);
                    for g in retention::due(&vs, now, full, cal) {
                        if let Err(e) = k.retire(disk, src.group, f.domain, g) {
                            out.error = Some(format!("{}: retiring a version: {}", f.name, words(e)));
                        }
                    }
                }
                let newest = vs
                    .iter()
                    .max_by_key(|v| v.generation)
                    .map(|v| wire::Version { generation: v.generation, time_ns: v.time_ns });
                out.newest.push((f.domain, newest));
            }
            Err(e) => out.error = Some(format!("{}: {}", f.name, words(e))),
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
struct Kept {
    /// Some(false): the disk answered EPERM (not adopted). None: not asked.
    adopted: Option<bool>,
    error: Option<String>,
    /// The last copy met a locked persona: due again at its unlock.
    locked: bool,
    newest: BTreeMap<Folder, wire::Version>,
}

#[derive(Debug, Default)]
struct Disk {
    part: String,
    read_only: bool,
    bytes: u64,
    free: u64,
    kept: BTreeMap<Persona, Kept>,
    schedule: Schedule,
    /// Each group's folder names as the disk keeps them (`.horreum/<group>.names`,
    /// via dispensatord), once read or written: old domain → name.
    names: BTreeMap<u64, Vec<(Folder, String)>>,
    /// A restored persona's offer on this disk, for the status.
    offers: BTreeMap<Persona, (Vec<FolderStatus>, Vec<String>)>,
    /// Why the store copy wasn't kept at the last try.
    passwords: Option<String>,
}

/// horreumd's state, all in memory.
#[derive(Debug, Default)]
pub struct Service {
    disks: BTreeMap<[u8; 16], Disk>,
    sources: Vec<Source>,
    /// The personas a RESTOREHOME or STARTFRESH runs for.
    homing: Vec<Persona>,
}

/// A disk's uuid as the wire spells it.
pub fn disk_name(u: &[u8; 16]) -> String {
    u.iter().map(|b| format!("{b:02x}")).collect()
}

/// FreeBSD's EINTEGRITY (libc has it only for FreeBSD targets).
pub const EINTEGRITY: i32 = 97;

/// An errno in words, for the status and the log.
/// What a kernel call answers when horreumd has no backup device (not an
/// errno, so it can't be mistaken for one the kernel gave).
pub const NO_DEVICE: i32 = -1;

/// A restore's errno in words: EPERM there is the folder or the disk.
pub fn restore_words(e: i32) -> String {
    match e {
        libc::EPERM => "the kernel refused this restore: the folder isn't the person's, or this disk doesn't back up this persona".into(),
        libc::ENOTEMPTY => "the folder isn't empty any more".into(),
        e => words(e),
    }
}

pub fn words(e: i32) -> String {
    match e {
        NO_DEVICE => "the backup device is unavailable (see horreumd's log)".into(),
        libc::EACCES => "the persona is locked".into(),
        libc::ENOSPC => "the backup disk is full".into(),
        libc::EPERM => "this disk does not back up this persona".into(),
        libc::ENOENT => "nothing to copy yet".into(),
        libc::EBUSY => "the computer was too busy to take a copy".into(),
        EINTEGRITY => "a check failed (see the system log)".into(),
        libc::EINVAL => "the kernel refused the copy (see the system log)".into(),
        // Past the copy's byte cap, or more than 256 other folders in the
        // persona's group (an inode set's boundaries).
        libc::E2BIG => "too much to copy at once, or too many folders (see the system log)".into(),
        libc::ENXIO | libc::ENODEV => "the disk is gone".into(),
        e => format!("error {e}"),
    }
}

impl Service {
    /// The disks attached now. A new one's personas are due at once; a
    /// gone one is forgotten. More than [`MAX_DISKS`] are refused.
    pub fn set_disks(&mut self, attached: &[Attached]) -> Result<(), String> {
        if attached.len() > MAX_DISKS {
            return Err(format!("more than {MAX_DISKS} backup disks"));
        }
        self.disks.retain(|u, _| attached.iter().any(|a| a.uuid == *u));
        for a in attached {
            let d = self.disks.entry(a.uuid).or_default();
            d.read_only = a.read_only;
            d.part.clone_from(&a.part);
            for s in &self.sources {
                d.schedule.attach(&s.persona);
            }
        }
        Ok(())
    }

    /// The person's personas and their folders. A persona that is new is
    /// due on every disk; one that is gone is dropped. Malformed sources
    /// (too many, a folder 0, a name too long or with a control) are
    /// refused whole: they come from portcullisd, but a bad answer is
    /// still an error.
    pub fn set_sources(&mut self, sources: Vec<Source>) -> Result<(), String> {
        if sources.len() > MAX_PERSONAS {
            return Err(format!("more than {MAX_PERSONAS} personas"));
        }
        for (i, s) in sources.iter().enumerate() {
            if !wire::persona_ok(&s.persona) || sources[..i].iter().any(|o| o.persona == s.persona) {
                return Err("a persona twice, or not a persona".into());
            }
            if s.group == 0 || s.folders.len() > MAX_FOLDERS {
                return Err(format!("{}: no group, or too many folders", label(&s.persona)));
            }
            for (j, f) in s.folders.iter().enumerate() {
                if f.domain == 0
                    || f.name.is_empty()
                    || f.name.len() > MAX_NAME
                    || f.name.chars().any(char::is_control)
                    || s.folders[..j].iter().any(|o| o.domain == f.domain)
                {
                    return Err(format!("{}: a folder that is no folder", label(&s.persona)));
                }
            }
        }
        for d in self.disks.values_mut() {
            for old in &self.sources {
                if !sources.iter().any(|s| s.persona == old.persona) {
                    d.schedule.detach(&old.persona);
                    d.kept.remove(&old.persona);
                }
            }
            for s in &sources {
                d.schedule.attach(&s.persona);
            }
        }
        self.sources = sources;
        Ok(())
    }

    /// A persona was unlocked: a copy that met it locked is due, as an ask
    /// (spaced from the try that met it).
    pub fn unlocked(&mut self, p: &Persona, now: u64) {
        for d in self.disks.values_mut() {
            if d.kept.get(p).is_some_and(|k| k.locked) {
                d.schedule.ask(p, now);
            }
        }
    }

    /// The copies due at `now`, disk by disk.
    pub fn due(&self, now: u64) -> Vec<([u8; 16], Persona)> {
        let mut out = Vec::new();
        for (u, d) in &self.disks {
            for p in d.schedule.due(now) {
                out.push((*u, p));
            }
        }
        out
    }

    /// When the next copy is due on any disk, for the daemon's sleep.
    pub fn next(&self) -> Option<u64> {
        self.disks
            .values()
            .flat_map(|d| self.sources.iter().filter_map(|s| d.schedule.next(&s.persona)))
            .min()
    }

    fn source(&self, p: &Persona) -> Option<&Source> {
        self.sources.iter().find(|s| s.persona == *p)
    }

    /// What the person calls one of a persona's folders.
    pub fn folder_name(&self, p: &Persona, folder: Folder) -> Option<String> {
        self.source(p)?.folders.iter().find(|f| f.domain == folder).map(|f| f.name.clone())
    }

    /// One persona's copy to one disk: [`Service::begin`], [`execute`]
    /// and [`Service::finish`] in turn. The daemon runs `execute` with the
    /// state unlocked, since a copy can take minutes.
    pub fn run(&mut self, k: &mut dyn Kernel, disk: [u8; 16], p: &Persona, now: u64, cal: &dyn Calendar) {
        if let Some(job) = self.begin(disk, p, now) {
            let out = execute(k, &job, now, cal);
            self.finish(&job, out);
        }
    }

    /// A copy starts: what it needs, and the schedule told.
    pub fn begin(&mut self, disk: [u8; 16], p: &Persona, now: u64) -> Option<Job> {
        let src = self.source(p)?.clone();
        let d = self.disks.get_mut(&disk)?;
        d.schedule.started(p, now);
        Some(Job { disk, src, read_only: d.read_only })
    }

    /// A copy ended: its outcome kept for the status (a disk ejected
    /// meanwhile is forgotten).
    pub fn finish(&mut self, job: &Job, out: Outcome) {
        let Some(d) = self.disks.get_mut(&job.disk) else { return };
        if let Some((bytes, free)) = out.space {
            d.bytes = bytes;
            d.free = free;
        }
        let kept = d.kept.entry(job.src.persona.clone()).or_default();
        kept.locked = out.locked;
        kept.error = out.error;
        if out.adopted == Some(false) {
            kept.adopted = Some(false);
            kept.newest.clear();
            return;
        }
        if out.adopted.is_some() {
            kept.adopted = out.adopted;
        }
        for (f, v) in out.newest {
            match v {
                Some(v) => {
                    kept.newest.insert(f, v);
                }
                None => {
                    kept.newest.remove(&f);
                }
            }
        }
    }

    /// STATUS: every disk, with the personas `scope` shows that the disk
    /// backs up (or hasn't been asked about yet).
    pub fn status(&self, scope: &Scope) -> Vec<DiskStatus> {
        self.disks
            .iter()
            .map(|(u, d)| DiskStatus {
                disk: disk_name(u),
                part: d.part.clone(),
                read_only: d.read_only,
                bytes: d.bytes,
                free: d.free,
                passwords: d.passwords.clone(),
                personas: self
                    .sources
                    .iter()
                    .filter(|s| scope.shows(&s.persona))
                    .map(|s| {
                        let k = d.kept.get(&s.persona);
                        PersonaStatus {
                            persona: s.persona.clone(),
                            adopted: k.and_then(|k| k.adopted),
                            folders: s
                                .folders
                                .iter()
                                .map(|f| FolderStatus {
                                    folder: f.domain,
                                    name: Some(f.name.clone()),
                                    newest: k.and_then(|k| k.newest.get(&f.domain).cloned()),
                                })
                                .collect(),
                            error: k.and_then(|k| k.error.clone()),
                            next_ns: if d.read_only { None } else { d.schedule.next(&s.persona) },
                            restore_pending: s.restore_pending,
                            restorable: if s.restore_pending { d.offers.get(&s.persona).map(|o| o.0.clone()).unwrap_or_default() } else { Vec::new() },
                            left: if s.restore_pending { d.offers.get(&s.persona).map(|o| o.1.clone()).unwrap_or_default() } else { Vec::new() },
                        }
                    })
                    .collect(),
            })
            .collect()
    }

    /// A group's folder names on `disk` as read from or written to it.
    pub fn set_names(&mut self, disk: [u8; 16], group: u64, names: Vec<(Folder, String)>) {
        if let Some(d) = self.disks.get_mut(&disk) {
            d.names.insert(group, names);
        }
    }

    /// Whether `disk`'s names of `group` are known here.
    pub fn has_names(&self, disk: &[u8; 16], group: u64) -> bool {
        self.disks.get(disk).is_some_and(|d| d.names.contains_key(&group))
    }

    /// The names to keep on `disk` for persona `p` after a copy, if they
    /// differ from what it holds: the persona's folders now, then the
    /// disk's other (older) folders of other names, up to MAX_FOLDERS. A
    /// persona still waiting for its restore writes none: the old names
    /// are how its folders are found (§15.10).
    pub fn names_to_keep(&self, disk: &[u8; 16], p: &Persona) -> Option<(u64, Vec<(Folder, String)>)> {
        let s = self.source(p).filter(|s| !s.restore_pending)?;
        let d = self.disks.get(disk).filter(|d| !d.read_only)?;
        let old = d.names.get(&s.group)?;
        let mut out: Vec<(Folder, String)> = s.folders.iter().map(|f| (f.domain, f.name.clone())).collect();
        for (dom, name) in old {
            if out.len() >= MAX_FOLDERS {
                break;
            }
            if !out.iter().any(|(d, n)| d == dom || n == name) {
                out.push((*dom, name.clone()));
            }
        }
        (out != *old).then_some((s.group, out))
    }

    /// RESTOREHOME's plan on `disk` for the restored persona `p`: each
    /// waiting folder matched by name to the one old folder of that name
    /// (not one of the persona's folders here), with its newest version.
    /// Two old folders of one name, or one with no version, are skipped,
    /// as are old names with no folder here ("restore them from Files").
    pub fn home_plan(&self, k: &mut dyn Kernel, disk: &str, p: &Persona) -> Result<HomePlan, String> {
        let uuid = wire::disk_uuid(disk).ok_or("not a disk")?;
        let d = self.disks.get(&uuid).ok_or("that disk is not attached")?;
        let s = self.source(p).ok_or("no such persona")?;
        if !s.restore_pending {
            return Err(format!("{} isn't waiting for its files", label(p)));
        }
        let names = d.names.get(&s.group).ok_or("the disk's folder names aren't read yet")?;
        let here: Vec<Folder> = s.folders.iter().map(|f| f.domain).collect();
        let old: Vec<&(Folder, String)> = names.iter().filter(|(dom, _)| !here.contains(dom)).collect();
        let mut plan = HomePlan { disk: uuid, group: s.group, items: Vec::new(), skipped: Vec::new(), left: Vec::new() };
        for f in s.folders.iter().filter(|f| f.restore_root) {
            let same: Vec<Folder> = old.iter().filter(|(_, n)| *n == f.name).map(|(dom, _)| *dom).collect();
            let [dom] = same[..] else {
                if same.len() > 1 {
                    plan.skipped.push(format!("{}: two old folders have this name; restore it from Files", f.name));
                }
                continue;
            };
            match k.list(uuid, s.group, dom) {
                Ok(l) => match l.versions.iter().max_by_key(|v| v.generation) {
                    Some(v) => plan.items.push(HomeItem { name: f.name.clone(), old: dom, generation: v.generation, time_ns: v.time_ns }),
                    None => plan.skipped.push(format!("{}: no version on the disk", f.name)),
                },
                Err(e) => plan.skipped.push(format!("{}: {}", f.name, words(e))),
            }
        }
        for (_, n) in &old {
            if !s.folders.iter().any(|f| f.name == *n) && !plan.skipped.iter().any(|x| x.starts_with(&format!("{n}:"))) {
                plan.skipped.push(format!("{n}: no folder of that name here; restore it from Files"));
                plan.left.push(n.clone());
            }
        }
        Ok(plan)
    }

    /// A restored persona's offer on `disk`, for the status.
    pub fn set_offer(&mut self, disk: [u8; 16], p: &Persona, plan: &HomePlan) {
        if let Some(d) = self.disks.get_mut(&disk) {
            let f = plan.items.iter().map(|i| FolderStatus {
                folder: i.old,
                name: Some(i.name.clone()),
                newest: Some(wire::Version { generation: i.generation, time_ns: i.time_ns }),
            });
            d.offers.insert(p.clone(), (f.collect(), plan.left.clone()));
        }
    }

    /// RESTOREHOME or STARTFRESH begins for `p`: false if one already runs
    /// (one at a time per persona, backup.md §15.12).
    pub fn begin_home(&mut self, p: &Persona) -> bool {
        if self.homing.contains(p) {
            return false;
        }
        self.homing.push(p.clone());
        true
    }

    /// It ended, however it ended.
    pub fn end_home(&mut self, p: &Persona) {
        self.homing.retain(|x| x != p);
    }

    /// The store copy's outcome on `disk` (None: kept).
    pub fn set_passwords(&mut self, disk: [u8; 16], note: Option<String>) {
        if let Some(d) = self.disks.get_mut(&disk) {
            d.passwords = note;
        }
    }

    /// The personas waiting for their files.
    pub fn pending(&self) -> Vec<Persona> {
        self.sources.iter().filter(|s| s.restore_pending).map(|s| s.persona.clone()).collect()
    }

    /// The attached disks and each persona's group, for the names to read.
    pub fn groups(&self) -> Vec<([u8; 16], u64)> {
        let mut v = Vec::new();
        for u in self.disks.keys() {
            for s in &self.sources {
                if !v.contains(&(*u, s.group)) {
                    v.push((*u, s.group));
                }
            }
        }
        v
    }

    /// The (volume group, folder) a request names, if the persona has it.
    /// A client's folder is checked against the persona's own, so no
    /// caller reaches another persona's domain through a domain id.
    pub fn target(&self, disk: &str, p: &Persona, folder: Folder) -> Result<([u8; 16], u64), String> {
        let uuid = wire::disk_uuid(disk).ok_or("not a disk")?;
        if !self.disks.contains_key(&uuid) {
            return Err("that disk is not attached".into());
        }
        let s = self.source(p).ok_or("no such persona")?;
        if !s.folders.iter().any(|f| f.domain == folder) {
            return Err("not one of the persona's folders".into());
        }
        Ok((uuid, s.group))
    }

    /// dispensatord's name for an attached disk.
    pub fn part(&self, disk: &str) -> Option<String> {
        self.disks.get(&wire::disk_uuid(disk)?).map(|d| d.part.clone())
    }

    /// Whether a disk is an older copy (read-only).
    pub fn read_only(&self, uuid: &[u8; 16]) -> bool {
        self.disks.get(uuid).is_some_and(|d| d.read_only)
    }

    /// LIST.
    pub fn versions(&self, k: &mut dyn Kernel, disk: &str, p: &Persona, folder: Folder) -> Reply {
        let (uuid, group) = match self.target(disk, p, folder) {
            Ok(t) => t,
            Err(e) => return Reply::Refused(e),
        };
        match k.list(uuid, group, folder) {
            Ok(l) => Reply::Versions(
                l.versions.iter().map(|v| wire::Version { generation: v.generation, time_ns: v.time_ns }).collect(),
            ),
            Err(e) => Reply::Failed(words(e)),
        }
    }

    /// NOW: queued on every disk that may be copied to; the earliest time
    /// it runs. A disk that didn't back the persona up is asked again (it
    /// may have adopted it since: Settings asks NOW after an adoption).
    pub fn now(&mut self, p: &Persona, now: u64) -> Reply {
        if self.source(p).is_none() {
            return Reply::Refused("no such persona".into());
        }
        let at = self
            .disks
            .values_mut()
            .filter(|d| !d.read_only)
            .filter_map(|d| {
                if let Some(k) = d.kept.get_mut(p).filter(|k| k.adopted == Some(false)) {
                    k.adopted = None;
                }
                d.schedule.ask(p, now)
            })
            .min();
        match at {
            Some(at_ns) => Reply::Queued { at_ns },
            None => Reply::Refused("no backup disk for this persona is attached".into()),
        }
    }

    /// RETIRE (the press is checked by the caller): never on an older copy.
    pub fn retire(&mut self, k: &mut dyn Kernel, disk: &str, p: &Persona, folder: Folder, generation: u64) -> Reply {
        let (uuid, group) = match self.target(disk, p, folder) {
            Ok(t) => t,
            Err(e) => return Reply::Refused(e),
        };
        if self.read_only(&uuid) {
            return Reply::Refused("this is an older copy, kept for restore".into());
        }
        match k.retire(uuid, group, folder, generation) {
            Ok(()) => Reply::Done,
            Err(e) if e == libc::EBUSY => Reply::Refused("the newest version is always kept".into()),
            Err(e) => Reply::Failed(words(e)),
        }
    }
}

fn label(p: &Persona) -> &str {
    p.as_deref().unwrap_or("Personal")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retention::{Utc, DAY_NS, HOUR_NS};

    const DISK: [u8; 16] = [0xd; 16];
    const OLD: [u8; 16] = [0xe; 16];
    const VOL: [u8; 16] = [0x5; 16];

    /// A kernel with per-(disk, domain) versions, adoption per (disk,
    /// group), and failures to plant.
    #[derive(Default)]
    struct Fake {
        adopted: Vec<([u8; 16], u64)>,
        gen: u64,
        vs: BTreeMap<([u8; 16], u64), Vec<dev::Version>>,
        locked: bool,
        fail_copy: Option<i32>,
        calls: Vec<String>,
        now: u64,
        free: u64,
    }

    impl Kernel for Fake {
        fn copy(&mut self, src: [u8; 16], domain: u64, dst: [u8; 16]) -> Result<dev::Copy, i32> {
            self.calls.push(format!("copy {domain}"));
            if self.locked {
                return Err(libc::EACCES);
            }
            if let Some(e) = self.fail_copy {
                return Err(e);
            }
            self.gen += 1;
            self.vs.entry((dst, domain)).or_default().insert(0, dev::Version { generation: self.gen, time_ns: self.now, set: [0; 32] });
            Ok(dev::Copy { src_uuid: src, domain, dst_uuid: dst, generation: self.gen, blobs: 1, bytes: 1 })
        }
        fn list(&mut self, vol: [u8; 16], group: u64, domain: u64) -> Result<dev::Listed, i32> {
            self.calls.push(format!("list {domain}"));
            if !self.adopted.contains(&(vol, group)) {
                return Err(libc::EPERM);
            }
            Ok(dev::Listed { versions: self.vs.get(&(vol, domain)).cloned().unwrap_or_default(), bytes: 100, free: self.free })
        }
        fn retire(&mut self, vol: [u8; 16], _group: u64, domain: u64, generation: u64) -> Result<(), i32> {
            self.calls.push(format!("retire {domain} {generation}"));
            let v = self.vs.get_mut(&(vol, domain)).ok_or(libc::ENOENT)?;
            if v.first().map(|x| x.generation) == Some(generation) {
                return Err(libc::EBUSY);
            }
            v.retain(|x| x.generation != generation);
            Ok(())
        }
    }

    fn src(p: Persona, group: u64, domains: &[u64]) -> Source {
        Source {
            persona: p,
            volume: VOL,
            group,
            folders: domains.iter().map(|&d| SourceFolder { domain: d, name: format!("f{d}"), restore_root: false }).collect(),
            restore_pending: false,
        }
    }
    fn work() -> Persona {
        Some("work".into())
    }

    #[test]
    fn folder_names_on_a_disk_follow_the_folders_but_wait_for_a_restore() {
        let mut s = Service::default();
        let disk = [9u8; 16];
        s.set_disks(&[Attached { uuid: disk, part: "da0p1".into(), read_only: false }]).unwrap();
        let mut w = src(work(), 7, &[30, 31]);
        w.folders[0].name = "Documents".into();
        w.restore_pending = true;
        s.set_sources(vec![w.clone()]).unwrap();
        // Not read yet: nothing to write. Waiting: never written.
        assert_eq!(s.names_to_keep(&disk, &work()), None);
        s.set_names(disk, 7, vec![(3, "Documents".into()), (5, "Projects".into())]);
        assert_eq!(s.names_to_keep(&disk, &work()), None, "the old names are how a restore finds its folders");
        // Restored: this machine's folders, then old folders of other names.
        w.restore_pending = false;
        s.set_sources(vec![w]).unwrap();
        let (g, names) = s.names_to_keep(&disk, &work()).unwrap();
        assert_eq!(g, 7);
        assert_eq!(names, vec![(30, "Documents".to_string()), (31, "f31".into()), (5, "Projects".into())]);
        s.set_names(disk, 7, names);
        assert_eq!(s.names_to_keep(&disk, &work()), None, "unchanged: not written again");
    }

    fn setup() -> (Service, Fake) {
        let mut s = Service::default();
        s.set_sources(vec![src(None, 101, &[3, 4]), src(work(), 102, &[7])]).unwrap();
        s.set_disks(&[Attached { uuid: DISK, part: "da1".into(), read_only: false }]).unwrap();
        let k = Fake { adopted: vec![(DISK, 101)], free: 50, ..Default::default() };
        (s, k)
    }

    #[test]
    fn copies_each_folder_of_an_adopted_persona_only() {
        let (mut s, mut k) = setup();
        assert_eq!(s.due(0), vec![(DISK, None), (DISK, work())]);
        for (d, p) in s.due(0) {
            s.run(&mut k, d, &p, 0, &Utc);
        }
        // Personal: both folders, each its own version; Work isn't adopted.
        assert_eq!(k.vs[&(DISK, 3)].len(), 1);
        assert_eq!(k.vs[&(DISK, 4)].len(), 1);
        assert!(!k.calls.iter().any(|c| c == "copy 7"));
        let st = s.status(&Scope::All);
        assert_eq!(st.len(), 1);
        assert_eq!(st[0].personas.len(), 2);
        assert_eq!(st[0].personas[1].adopted, Some(false), "Work is not on this disk");
        assert_eq!(st[0].part, "da1");
        let pst = &st[0].personas[0];
        assert_eq!(pst.adopted, Some(true));
        assert_eq!(pst.folders.len(), 2);
        assert!(pst.folders.iter().all(|f| f.newest.is_some()));
        assert_eq!(pst.error, None);
        assert_eq!(pst.next_ns, Some(HOUR_NS));
        // A persona's own scope.
        let own = s.status(&Scope::Only(work()));
        assert_eq!(own[0].personas.len(), 1);
        assert_eq!(own[0].personas[0].persona, work());
        // Hourly.
        assert!(s.due(HOUR_NS - 1).iter().all(|(_, p)| p.is_some()));
        assert!(s.due(HOUR_NS).contains(&(DISK, None)));
    }

    #[test]
    fn locked_waits_for_the_unlock() {
        let (mut s, mut k) = setup();
        k.locked = true;
        s.run(&mut k, DISK, &None, 0, &Utc);
        let st = s.status(&Scope::All);
        assert_eq!(st[0].personas[0].error.as_deref(), Some("the persona is locked"));
        // Stopped at the first folder.
        assert!(!k.calls.iter().any(|c| c == "copy 4"));
        assert!(s.due(60).iter().all(|(_, p)| p.is_some()));
        k.locked = false;
        // Due at the unlock, spaced from the try that met it locked.
        let at = wire::NOW_SPACING_NS;
        s.unlocked(&None, 60);
        assert!(s.due(at - 1).iter().all(|(_, p)| p.is_some()));
        assert!(s.due(at).contains(&(DISK, None)));
        s.run(&mut k, DISK, &None, at, &Utc);
        assert_eq!(s.status(&Scope::All)[0].personas[0].error, None);
        // An unlock of a persona that wasn't locked asks for nothing.
        s.unlocked(&None, 2 * at);
        assert!(s.due(2 * at).iter().all(|(_, p)| p.is_some()));
    }

    #[test]
    fn versions_kept_by_rule_per_folder() {
        let (mut s, mut k) = setup();
        // A copy every hour for three days.
        let mut t = 0;
        while t <= 3 * DAY_NS {
            k.now = t;
            s.run(&mut k, DISK, &None, t, &Utc);
            t += HOUR_NS;
        }
        for dom in [3, 4] {
            let v = &k.vs[&(DISK, dom)];
            // The last day's 24 + this hour's + one per older day.
            assert!(v.len() <= 28 && v.len() >= 26, "folder {dom}: {}", v.len());
        }
        assert!(k.calls.iter().any(|c| c.starts_with("retire 3 ")));
        assert!(k.calls.iter().any(|c| c.starts_with("retire 4 ")));
    }

    #[test]
    fn an_older_copy_is_never_copied_to_or_retired_on() {
        let (mut s, mut k) = setup();
        s.set_disks(&[Attached { uuid: DISK, part: "da1".into(), read_only: false }, Attached { uuid: OLD, part: "da2".into(), read_only: true }]).unwrap();
        k.adopted.push((OLD, 101));
        // Three of one day, ten days ago: the rule would retire 8.
        let v = |generation, h| dev::Version { generation, time_ns: h * HOUR_NS, set: [0; 32] };
        k.vs.insert((OLD, 3), vec![v(10, 3), v(9, 2), v(8, 1)]);
        let vs: Vec<_> = k.vs[&(OLD, 3)].iter().map(|x| retention::Version { generation: x.generation, time_ns: x.time_ns }).collect();
        assert_eq!(retention::due(&vs, 10 * DAY_NS, false, &Utc), vec![8], "the fault this test is for");
        k.calls.clear();
        s.run(&mut k, OLD, &None, 10 * DAY_NS, &Utc);
        assert!(k.calls.iter().all(|c| c.starts_with("list")), "{:?}", k.calls);
        let st = s.status(&Scope::All);
        let old = st.iter().find(|d| d.disk == disk_name(&OLD)).unwrap();
        assert_eq!(old.personas[0].folders[0].newest.as_ref().map(|v| v.generation), Some(10));
        assert_eq!(old.personas[0].next_ns, None);
        let d = disk_name(&OLD);
        assert!(matches!(s.retire(&mut k, &d, &None, 3, 8), Reply::Refused(_)));
        assert!(k.calls.iter().all(|c| c.starts_with("list")));
        // NOW skips it.
        s.set_disks(&[Attached { uuid: OLD, part: "da2".into(), read_only: true }]).unwrap();
        assert!(matches!(s.now(&None, 0), Reply::Refused(_)));
    }

    #[test]
    fn full_disk_retires_only_what_is_due() {
        let (mut s, mut k) = setup();
        k.fail_copy = Some(libc::ENOSPC);
        k.vs.insert((DISK, 3), vec![dev::Version { generation: 2, time_ns: 0, set: [0; 32] }, dev::Version { generation: 1, time_ns: 0, set: [0; 32] }]);
        s.run(&mut k, DISK, &None, HOUR_NS, &Utc);
        // Both within the last day: nothing retired to make room.
        assert!(!k.calls.iter().any(|c| c.starts_with("retire")));
        assert_eq!(s.status(&Scope::All)[0].personas[0].error.as_deref(), Some("f4: the backup disk is full"));
    }

    #[test]
    fn requests_name_only_the_personas_own_folders() {
        let (mut s, mut k) = setup();
        let d = disk_name(&DISK);
        s.run(&mut k, DISK, &None, 0, &Utc);
        assert!(matches!(s.versions(&mut k, &d, &None, 3), Reply::Versions(v) if v.len() == 1));
        // Work's folder through Personal, a folder of nobody, another disk.
        assert!(matches!(s.versions(&mut k, &d, &None, 7), Reply::Refused(_)));
        assert!(matches!(s.versions(&mut k, &d, &None, 99), Reply::Refused(_)));
        assert!(matches!(s.versions(&mut k, &disk_name(&OLD), &None, 3), Reply::Refused(_)));
        // Retire: the newest is refused in words.
        assert!(matches!(s.retire(&mut k, &d, &None, 3, 1), Reply::Refused(m) if m.contains("newest")));
        // NOW coalesces and spaces.
        assert_eq!(s.now(&None, 60), Reply::Queued { at_ns: wire::NOW_SPACING_NS });
        assert_eq!(s.now(&None, 120), Reply::Queued { at_ns: wire::NOW_SPACING_NS });
        assert!(matches!(s.now(&Some("nope".into()), 0), Reply::Refused(_)));
    }

    #[test]
    fn now_asks_a_disk_again_after_an_adoption() {
        let (mut s, mut k) = setup();
        s.run(&mut k, DISK, &work(), 0, &Utc);
        assert_eq!(s.status(&Scope::All)[0].personas[1].adopted, Some(false));
        // Settings adopted Work on the disk, then asks NOW.
        k.adopted.push((DISK, 102));
        assert!(matches!(s.now(&work(), 1), Reply::Queued { .. }));
        assert_eq!(s.status(&Scope::All)[0].personas[1].adopted, None, "checking again");
        let at = wire::NOW_SPACING_NS;
        assert!(s.due(at).contains(&(DISK, work())));
        for (d, p) in s.due(at) {
            s.run(&mut k, d, &p, at, &Utc);
        }
        assert_eq!(s.status(&Scope::All)[0].personas[1].adopted, Some(true));
        assert!(k.calls.iter().any(|c| c == "copy 7"), "{:?}", k.calls);
        // Only an older copy attached: nothing to queue on.
        s.set_disks(&[Attached { uuid: OLD, part: "da2".into(), read_only: true }]).unwrap();
        assert!(matches!(s.now(&work(), at + 1), Reply::Refused(_)));
    }

    #[test]
    fn sources_and_disks_are_bounded_and_checked() {
        let mut s = Service::default();
        assert!(s.set_sources(vec![src(None, 0, &[3])]).is_err(), "no group");
        assert!(s.set_sources(vec![src(None, 1, &[0])]).is_err(), "folder 0");
        assert!(s.set_sources(vec![src(None, 1, &[3, 3])]).is_err(), "a folder twice");
        assert!(s.set_sources(vec![src(None, 1, &[3]), src(None, 2, &[4])]).is_err(), "a persona twice");
        assert!(s.set_sources(vec![src(Some("../x".into()), 1, &[3])]).is_err());
        let mut bad = src(None, 1, &[3]);
        bad.folders[0].name = "a\u{1b}[2J".into();
        assert!(s.set_sources(vec![bad]).is_err(), "a control in a name");
        let many: Vec<u64> = (1..=(MAX_FOLDERS as u64 + 1)).collect();
        assert!(s.set_sources(vec![src(None, 1, &many)]).is_err());
        let disks: Vec<Attached> = (0..=MAX_DISKS as u8).map(|i| Attached { uuid: [i; 16], part: format!("da{i}"), read_only: false }).collect();
        assert!(s.set_disks(&disks).is_err());
        // A persona gone: no longer due, no longer shown.
        let (mut s, mut k) = setup();
        s.run(&mut k, DISK, &work(), 0, &Utc);
        s.set_sources(vec![src(None, 101, &[3, 4])]).unwrap();
        assert!(s.due(u64::MAX).iter().all(|(_, p)| *p != work()));
        // A disk gone: forgotten.
        s.set_disks(&[]).unwrap();
        assert!(s.status(&Scope::All).is_empty() && s.due(u64::MAX).is_empty());
    }
}
