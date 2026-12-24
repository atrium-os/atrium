//! The Backup page (backup.md §14.2): each attached backup disk, which of
//! the person's personas it backs up, each folder's newest version and its
//! versions, Back Up Now, and choosing or stopping a persona on a disk.
//!
//! Curia holds the restricted `backups` capability, so horreumd knows it by
//! the launch registry and dispensatord lets it adopt a persona on a
//! backup disk. Every change that matters is confirmed on Sigillum's sheet
//! by the daemon that makes it (arcad for a disk's copy of a persona's
//! key, horreumd for deleting a version): Curia never holds a press.
//! Restoring is not here; it is in Files, into a new folder (B2-H1).
//! `main.rs` runs [`work`] for each [`Want`] and hands back what it
//! [`Got`]; the drawing is [`CuriaView::backup`].

use std::path::PathBuf;
use std::sync::mpsc::Sender;

use horreum::cli::{persona_words, size, visible};
use horreum::daemon::when;
use horreum::wire::{Disk, DiskStatus, Folder, Persona, Reply, Request, Version};
use pergola::geom::Rect;
use pergola::layout::FlexStyle;
use pergola::node::Node;
use pergola::theme::{type_size, Weight};
use pergola::view::Ctx;
use pergola::widgets::{phosphor as ph, ScrollView};
use pergola::Mutable;

use crate::view::{button, em, icon, rect, text, CuriaView, Look};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    Refresh,
    /// Back the persona up to the disk (dispensatord `BACKUP_ADOPT` by its
    /// partition name), then ask for its first copy.
    Adopt { part: String, persona: Persona },
    Stop { part: String, persona: Persona },
    Now(Vec<Persona>),
    Versions { disk: Disk, persona: Persona, folder: Folder },
    Retire { disk: Disk, persona: Persona, folder: Folder, generation: u64 },
    /// A restored persona's files back from the disk (backup.md §15.10).
    RestoreHome { disk: Disk, persona: Persona },
    StartFresh { persona: Persona },
}

/// Which folder's versions are shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    pub disk: Disk,
    pub persona: Persona,
    pub folder: Folder,
}

#[derive(Clone, Debug)]
pub enum Got {
    Status(Result<Vec<DiskStatus>, String>),
    Versions(Open, Result<Vec<Version>, String>),
    /// A change: what to say, or why it failed.
    Done(Result<String, String>),
}

#[derive(Clone, Debug, Default)]
pub struct BackupPage {
    /// None until horreumd answers.
    pub disks: Option<Result<Vec<DiskStatus>, String>>,
    pub open: Option<Open>,
    /// The open folder's versions, newest first; None while asking.
    pub versions: Option<Result<Vec<Version>, String>>,
    /// A change on its way (nothing else is offered meanwhile).
    pub busy: bool,
    /// The last change's outcome: (failed, words).
    pub note: Option<(bool, String)>,
    /// "Stop…" pressed once on this (disk, persona): press again to stop.
    pub confirm_stop: Option<(Disk, Persona)>,
    wants: Vec<Want>,
}

impl BackupPage {
    pub fn refresh(&mut self) {
        if !self.wants.contains(&Want::Refresh) {
            self.wants.push(Want::Refresh);
        }
    }

    pub fn take_wants(&mut self) -> Vec<Want> {
        std::mem::take(&mut self.wants)
    }

    fn change(&mut self, w: Want) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.note = None;
        self.confirm_stop = None;
        self.wants.push(w);
    }

    fn disk(&self, disk: &str) -> Option<&DiskStatus> {
        match &self.disks {
            Some(Ok(v)) => v.iter().find(|d| d.disk == disk),
            _ => None,
        }
    }

    /// Only a writable disk that said it does not back the persona up.
    pub fn adopt(&mut self, disk: &str, persona: &Persona) {
        let Some(d) = self.disk(disk) else { return };
        if d.read_only || !d.personas.iter().any(|p| p.persona == *persona && p.adopted == Some(false)) {
            return;
        }
        let part = d.part.clone();
        self.change(Want::Adopt { part, persona: persona.clone() });
    }

    /// The first press asks; the second stops.
    pub fn stop(&mut self, disk: &str, persona: &Persona) {
        let Some(d) = self.disk(disk) else { return };
        if !d.personas.iter().any(|p| p.persona == *persona && p.adopted == Some(true)) {
            return;
        }
        let key = (disk.to_string(), persona.clone());
        if self.confirm_stop.as_ref() != Some(&key) {
            self.confirm_stop = Some(key);
            return;
        }
        let part = d.part.clone();
        self.change(Want::Stop { part, persona: persona.clone() });
    }

    /// The personas Back Up Now asks for: each one a writable disk backs up.
    pub fn backed_up(&self) -> Vec<Persona> {
        let mut out: Vec<Persona> = Vec::new();
        if let Some(Ok(v)) = &self.disks {
            for p in v.iter().filter(|d| !d.read_only).flat_map(|d| &d.personas).filter(|p| p.adopted == Some(true)) {
                if !out.contains(&p.persona) {
                    out.push(p.persona.clone());
                }
            }
        }
        out
    }

    pub fn now(&mut self) {
        let ps = self.backed_up();
        if !ps.is_empty() {
            self.change(Want::Now(ps));
        }
    }

    /// Show a folder's versions, or hide them if they show.
    pub fn toggle(&mut self, disk: &str, persona: &Persona, folder: Folder) {
        let o = Open { disk: disk.to_string(), persona: persona.clone(), folder };
        if self.open.as_ref() == Some(&o) {
            self.open = None;
            self.versions = None;
            return;
        }
        self.wants.push(Want::Versions { disk: o.disk.clone(), persona: o.persona.clone(), folder });
        self.open = Some(o);
        self.versions = None;
    }

    /// Delete a version of the open folder: horreumd asks on the sheet.
    pub fn retire(&mut self, generation: u64) {
        let Some(o) = self.open.clone() else { return };
        if !matches!(&self.versions, Some(Ok(v)) if v.iter().any(|x| x.generation == generation)) {
            return;
        }
        self.change(Want::Retire { disk: o.disk, persona: o.persona, folder: o.folder, generation });
    }

    /// "Bring back": only a persona waiting for its files, on a disk that
    /// has something to bring back for it.
    pub fn restore_home(&mut self, disk: &str, persona: &Persona) {
        let Some(d) = self.disk(disk) else { return };
        if !d.personas.iter().any(|p| p.persona == *persona && p.restore_pending && !p.restorable.is_empty()) {
            return;
        }
        self.change(Want::RestoreHome { disk: disk.to_string(), persona: persona.clone() });
    }

    /// "Start fresh": only a persona waiting for its files.
    pub fn start_fresh(&mut self, persona: &Persona) {
        let waiting = matches!(&self.disks, Some(Ok(v)) if v.iter().flat_map(|d| &d.personas).any(|p| p.persona == *persona && p.restore_pending));
        if waiting {
            self.change(Want::StartFresh { persona: persona.clone() });
        }
    }

    /// Whether any persona waits for its files (Settings opens on Backup
    /// at the first login while one does).
    pub fn waiting(&self) -> bool {
        matches!(&self.disks, Some(Ok(v)) if v.iter().flat_map(|d| &d.personas).any(|p| p.restore_pending))
    }

    pub fn apply(&mut self, g: Got) {
        match g {
            Got::Status(r) => {
                // A folder that is no longer listed closes.
                if let (Some(o), Ok(v)) = (&self.open, &r) {
                    let still = v.iter().filter(|d| d.disk == o.disk).flat_map(|d| &d.personas).filter(|p| p.persona == o.persona).any(|p| p.folders.iter().any(|f| f.folder == o.folder));
                    if !still {
                        self.open = None;
                        self.versions = None;
                    }
                }
                self.disks = Some(r);
            }
            Got::Versions(o, r) => {
                if self.open.as_ref() == Some(&o) {
                    self.versions = Some(r.map(|mut v| {
                        v.sort_by_key(|x| std::cmp::Reverse(x.generation));
                        v
                    }));
                }
            }
            Got::Done(r) => {
                self.busy = false;
                self.note = Some(match r {
                    Ok(m) => (false, m),
                    Err(m) => (true, m),
                });
                self.refresh();
                if let Some(o) = self.open.clone() {
                    self.versions = None;
                    self.wants.push(Want::Versions { disk: o.disk, persona: o.persona, folder: o.folder });
                }
            }
        }
    }
}

pub fn with_backup(page: &Mutable<BackupPage>, f: impl FnOnce(&mut BackupPage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

fn horreum_sock() -> PathBuf {
    std::env::var_os("CURIA_HORREUM_SOCK").map(PathBuf::from).unwrap_or_else(|| horreum::cli::SOCKET.into())
}

fn media_sock() -> PathBuf {
    std::env::var_os("CURIA_MEDIA_SOCK").map(PathBuf::from).unwrap_or_else(|| "/atrium/sockets/removable-media/removable-media.sock".into())
}

/// Arca's name for a persona: Personal is `personal`.
pub fn arca_persona(p: &Persona) -> String {
    p.clone().unwrap_or_else(|| "personal".into())
}

/// A change's reply in words: Ok for what it did, Err for why not.
pub fn reply_words(r: Result<Reply, String>, done: &str) -> Result<String, String> {
    match r? {
        Reply::Done | Reply::Restored { .. } => Ok(done.to_string()),
        Reply::Queued { at_ns } => Ok(format!("{done}: the copy starts {}", when(at_ns))),
        Reply::Refused(m) | Reply::Failed(m) => Err(visible(&m)),
        other => Err(format!("an answer Backup didn't expect: {}", reply_kind(&other))),
    }
}

fn reply_kind(r: &Reply) -> &'static str {
    match r {
        Reply::Status(_) => "status",
        Reply::Versions(_) => "versions",
        _ => "other",
    }
}

/// One ask, on a thread of its own. What it did is logged as
/// `curia: backup: …` (the VM check reads it).
pub fn work(w: Want, tx: Sender<Got>) {
    std::thread::spawn(move || {
        let ask = |req: &Request| horreum::cli::call(&horreum_sock(), req);
        let done = |r: Result<String, String>| {
            match &r {
                Ok(m) => eprintln!("curia: backup: {m}"),
                Err(e) => eprintln!("curia: backup: failed: {e}"),
            }
            let _ = tx.send(Got::Done(r));
        };
        match w {
            Want::Refresh => {
                let r = match ask(&Request::Status) {
                    Ok(Reply::Status(v)) => Ok(v),
                    Ok(Reply::Refused(m) | Reply::Failed(m)) => Err(visible(&m)),
                    Ok(other) => Err(format!("an answer Backup didn't expect: {}", reply_kind(&other))),
                    Err(e) => Err(e),
                };
                let _ = tx.send(Got::Status(r));
            }
            Want::Versions { disk, persona, folder } => {
                let r = match ask(&Request::List { disk: disk.clone(), persona: persona.clone(), folder }) {
                    Ok(Reply::Versions(v)) => Ok(v),
                    Ok(Reply::Refused(m) | Reply::Failed(m)) => Err(visible(&m)),
                    Ok(other) => Err(format!("an answer Backup didn't expect: {}", reply_kind(&other))),
                    Err(e) => Err(e),
                };
                let _ = tx.send(Got::Versions(Open { disk, persona, folder }, r));
            }
            Want::Adopt { part, persona } => {
                let b = atrium_media::Backup { part, persona: arca_persona(&persona) };
                match atrium_media::client::backup(&media_sock(), &b, false) {
                    Ok(m) => {
                        // The disk adopted it: its first copy now, not at
                        // the next hourly look.
                        let first = reply_words(ask(&Request::Now { persona }), "first copy asked");
                        done(Ok(match first {
                            Ok(f) => format!("{}; {f}", visible(&m)),
                            Err(e) => format!("{}; the first copy waits: {e}", visible(&m)),
                        }))
                    }
                    Err((_, m)) => done(Err(visible(&m))),
                }
            }
            Want::Stop { part, persona } => {
                let b = atrium_media::Backup { part, persona: arca_persona(&persona) };
                done(atrium_media::client::backup(&media_sock(), &b, true).map(|m| visible(&m)).map_err(|(_, m)| visible(&m)))
            }
            Want::Now(ps) => {
                let mut said = Vec::new();
                let mut failed = false;
                for p in ps {
                    let r = reply_words(ask(&Request::Now { persona: p.clone() }), &persona_words(&p));
                    failed |= r.is_err();
                    said.push(r.unwrap_or_else(|e| format!("{}: {e}", persona_words(&p))));
                }
                let words = said.join("; ");
                done(if failed { Err(words) } else { Ok(words) })
            }
            Want::Retire { disk, persona, folder, generation } => {
                done(reply_words(ask(&Request::Retire { disk, persona, folder, generation }), "version deleted"))
            }
            Want::RestoreHome { disk, persona } => {
                done(match ask(&Request::RestoreHome { disk, persona: persona.clone() }) {
                    Ok(Reply::HomeRestored { restored, skipped }) => home_words(&persona, &restored, &skipped),
                    other => reply_words(other, "files brought back"),
                })
            }
            Want::StartFresh { persona } => {
                done(reply_words(ask(&Request::StartFresh { persona: persona.clone() }), &format!("{} starts fresh", persona_words(&persona))))
            }
        }
    });
}

/// RESTOREHOME's answer in words: Err when a folder didn't come back.
pub fn home_words(persona: &Persona, restored: &[String], skipped: &[String]) -> Result<String, String> {
    let who = persona_words(persona);
    let back = if restored.is_empty() { format!("Nothing of {who}'s came back") } else {
        format!("{who}'s {} came back", restored.iter().map(|n| visible(n)).collect::<Vec<_>>().join(", "))
    };
    if skipped.is_empty() {
        return Ok(back);
    }
    let not = skipped.iter().map(|n| visible(n)).collect::<Vec<_>>().join("; ");
    let failed = skipped.iter().any(|s| !s.contains("restore it from Files") && !s.contains("restore them from Files"));
    if failed { Err(format!("{back}; not: {not}")) } else { Ok(format!("{back}; {not}")) }
}

/// A persona's line on a disk.
pub fn persona_line(read_only: bool, adopted: Option<bool>, next_ns: Option<u64>) -> String {
    match (adopted, read_only) {
        (Some(true), true) => "Older copies only; nothing new is copied here".into(),
        (Some(true), false) => match next_ns {
            Some(n) => format!("Backed up here \u{b7} next copy {}", when(n)),
            None => "Backed up here".into(),
        },
        (Some(false), _) => "Not backed up here".into(),
        (None, _) => "Checking this disk…".into(),
    }
}

/// A disk's second line.
pub fn disk_line(d: &DiskStatus) -> String {
    let room = if d.bytes == 0 { "Size known after the first copy".to_string() } else { format!("{} free of {}", size(d.free), size(d.bytes)) };
    let room = match &d.passwords {
        // backup.md §15.13: said, not left silent.
        Some(why) => format!("{room} \u{b7} Passwords and keys weren\u{2019}t copied: {}", visible(why)),
        None => room,
    };
    if d.read_only {
        format!("An older copy, kept for restore \u{b7} {room}")
    } else {
        room
    }
}

/// The row buttons' slot.
const SLOT: f32 = 150.0;

impl CuriaView {
    /// The Backup page. One card per disk; in it, one block per persona:
    /// its state, Back up here or Stop, and its folders with Versions. At
    /// most 1 `accent_fill` CTA: Back Up Now.
    pub(crate) fn backup(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let p = self.backup.get_cloned();
        let t = ctx.theme;
        let y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Backup", type_size::MD, Weight::Semibold, t.text_primary());
        let page = self.backup.clone();
        let backed = p.backed_up();
        let pg = page.clone();
        button(ctx, x0 + pw - em(140.0), y - em(3.0), "Back Up Now", Look::Primary, !p.busy && !backed.is_empty(), move || with_backup(&pg, |a| a.now()));
        let top = y + em(36.0);
        let content = pergola::view::Draw(move |ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let mut y = 0.0;
            match (&p.note, p.busy) {
                (_, true) => {
                    text(ctx, 0.0, y + em(12.0), "Working… (confirm on the sheet if one shows)", type_size::SM, Weight::Regular, t.text_tertiary());
                    y += em(28.0);
                }
                (Some((failed, m)), _) => {
                    text(ctx, 0.0, y + em(12.0), m, type_size::SM, Weight::Regular, if *failed { t.danger_fg() } else { t.text_secondary() });
                    y += em(28.0);
                }
                _ => {}
            }
            let disks = match &p.disks {
                None => {
                    text(ctx, 0.0, y + em(10.0), "Asking Backup…", type_size::SM, Weight::Regular, t.text_tertiary());
                    Vec::new()
                }
                Some(Err(why)) => {
                    text(ctx, 0.0, y + em(10.0), &format!("Backup is not available: {why}"), type_size::SM, Weight::Regular, t.text_secondary());
                    Vec::new()
                }
                Some(Ok(v)) if v.is_empty() => {
                    text(ctx, 0.0, y + em(10.0), "No backup disk is attached. Attach one, or format a disk as a backup disk.", type_size::SM, Weight::Regular, t.text_secondary());
                    Vec::new()
                }
                Some(Ok(v)) => v.clone(),
            };
            if disks.is_empty() {
                y += em(28.0);
            }
            for d in &disks {
                let start = y;
                // The card is drawn first, then sized when its rows are known.
                let edge = rect(ctx, 0.0, y, pw, 0.0, t.border_default(), 8.0);
                let face = rect(ctx, 1.0, y + 1.0, pw - 2.0, 0.0, t.bg_elevated(), 7.0);
                icon(ctx, em(16.0), y + em(16.0), ph::HARD_DRIVES, 16.0, t.text_secondary());
                text(ctx, em(44.0), y + em(24.0), &format!("Backup disk {}", visible(&d.part)), type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, em(44.0), y + em(44.0), &disk_line(d), type_size::SM, Weight::Regular, t.text_secondary());
                y += em(64.0);
                for ps in &d.personas {
                    let who = persona_words(&ps.persona);
                    text(ctx, em(16.0), y + em(14.0), &who, type_size::SM, Weight::Semibold, t.text_primary());
                    let line = persona_line(d.read_only, ps.adopted, ps.next_ns);
                    text(ctx, em(16.0), y + em(32.0), &line, type_size::XS, Weight::Regular, t.text_secondary());
                    let (disk, persona) = (d.disk.clone(), ps.persona.clone());
                    let bx = pw - em(16.0 + SLOT);
                    match ps.adopted {
                        Some(false) if !d.read_only => {
                            let pg = page.clone();
                            button(ctx, bx, y + em(8.0), "Back up here…", Look::Secondary, !p.busy, move || with_backup(&pg, |a| a.adopt(&disk, &persona)));
                        }
                        Some(true) => {
                            let confirm = p.confirm_stop.as_ref() == Some(&(d.disk.clone(), ps.persona.clone()));
                            let pg = page.clone();
                            button(ctx, bx, y + em(8.0), if confirm { "Stop backing up" } else { "Stop…" }, if confirm { Look::Danger } else { Look::Ghost }, !p.busy, move || with_backup(&pg, |a| a.stop(&disk, &persona)));
                            if confirm {
                                text(ctx, em(16.0), y + em(50.0), "Nothing new is copied here; its versions stay on the disk, sealed.", type_size::XS, Weight::Regular, t.danger_fg());
                                y += em(18.0);
                            }
                        }
                        _ => {}
                    }
                    y += em(46.0);
                    // A persona restored from a backup disk, its files not
                    // back yet (§15.10): this before anything else.
                    if ps.restore_pending {
                        let newest = ps.restorable.iter().filter_map(|f| f.newest.as_ref()).map(|v| v.time_ns).max();
                        let names: Vec<String> = ps.restorable.iter().filter_map(|f| f.name.as_deref().map(visible)).collect();
                        let words = match newest {
                            Some(n) if !names.is_empty() => format!("Bring back {}, as of {}, from this disk: {}", who, when(n), names.join(", ")),
                            _ => format!("{who} came from a backup; this disk has nothing to bring back here"),
                        };
                        text(ctx, em(16.0), y + em(8.0), &words, type_size::SM, Weight::Regular, t.text_primary());
                        let (pg, disk, persona) = (page.clone(), d.disk.clone(), ps.persona.clone());
                        button(ctx, em(16.0), y + em(20.0), "Bring back…", Look::Secondary, !p.busy && !ps.restorable.is_empty(), move || with_backup(&pg, |a| a.restore_home(&disk, &persona)));
                        let (pg, persona) = (page.clone(), ps.persona.clone());
                        button(ctx, em(16.0 + 160.0), y + em(20.0), "Start fresh", Look::Ghost, !p.busy, move || with_backup(&pg, |a| a.start_fresh(&persona)));
                        y += em(60.0);
                        if let Some(w) = left_words(&ps.left) {
                            text(ctx, em(16.0), y, &w, type_size::XS, Weight::Regular, t.text_secondary());
                            y += em(18.0);
                        }
                    }
                    if let Some(e) = &ps.error {
                        text(ctx, em(16.0), y + em(8.0), &format!("Last copy failed: {}", visible(e)), type_size::XS, Weight::Regular, t.danger_fg());
                        y += em(22.0);
                    }
                    if ps.adopted == Some(false) {
                        continue;
                    }
                    for f in &ps.folders {
                        let name = f.name.as_deref().map(visible).unwrap_or_else(|| format!("Folder {}", f.folder));
                        let newest = f.newest.as_ref().map(|v| format!("newest {}", when(v.time_ns))).unwrap_or_else(|| "no version yet".into());
                        text(ctx, em(32.0), y + em(12.0), &name, type_size::SM, Weight::Regular, t.text_primary());
                        text(ctx, em(32.0), y + em(28.0), &newest, type_size::XS, Weight::Regular, t.text_tertiary());
                        let open = p.open.as_ref().is_some_and(|o| o.disk == d.disk && o.persona == ps.persona && o.folder == f.folder);
                        let (pg, disk, persona, folder) = (page.clone(), d.disk.clone(), ps.persona.clone(), f.folder);
                        button(ctx, pw - em(16.0 + SLOT), y + em(4.0), if open { "Hide versions" } else { "Versions" }, if open { Look::Active } else { Look::Secondary }, f.newest.is_some(), move || with_backup(&pg, |a| a.toggle(&disk, &persona, folder)));
                        y += em(42.0);
                        if !open {
                            continue;
                        }
                        match &p.versions {
                            None => {
                                text(ctx, em(48.0), y + em(10.0), "Asking…", type_size::XS, Weight::Regular, t.text_tertiary());
                                y += em(24.0);
                            }
                            Some(Err(why)) => {
                                text(ctx, em(48.0), y + em(10.0), why, type_size::XS, Weight::Regular, t.danger_fg());
                                y += em(24.0);
                            }
                            Some(Ok(vs)) => {
                                text(ctx, em(48.0), y + em(10.0), "To restore a version, open Files and choose Restore from backup.", type_size::XS, Weight::Regular, t.text_tertiary());
                                y += em(26.0);
                                for (i, v) in vs.iter().enumerate() {
                                    let label = if i == 0 { format!("{} (newest)", when(v.time_ns)) } else { when(v.time_ns) };
                                    text(ctx, em(48.0), y + em(14.0), &label, type_size::SM, Weight::Regular, t.text_secondary());
                                    let (pg, gen) = (page.clone(), v.generation);
                                    // The newest stays: retention keeps it (§13.5).
                                    button(ctx, pw - em(16.0 + SLOT), y, "Delete…", Look::Ghost, !p.busy && i > 0, move || with_backup(&pg, |a| a.retire(gen)));
                                    y += em(34.0);
                                }
                            }
                        }
                    }
                    y += em(6.0);
                }
                y += em(8.0);
                for (id, h) in [(edge, y - start), (face, y - start - 2.0)] {
                    if let Some(Node::Rect { rect, .. }) = ctx.tree.get_mut(id) {
                        rect.size.h = h.max(0.0);
                    }
                }
                y += em(10.0);
            }
            y += em(8.0);
            text(ctx, 0.0, y + em(8.0), "Copies are sealed with your personas' keys: the disk alone shows nothing.", type_size::XS, Weight::Regular, t.text_tertiary());
            y += em(28.0);
            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.backup_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(98)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }
}

/// What a restore leaves on the disk (old folders with no folder of that
/// name here), said rather than left silent: "Projects stays on the disk;
/// restore it from Files".
pub fn left_words(left: &[String]) -> Option<String> {
    let n: Vec<String> = left.iter().map(|s| visible(s)).collect();
    let list = match n.len() {
        0 => return None,
        1 => return Some(format!("{} stays on the disk; restore it from Files", n[0])),
        2 => format!("{} and {}", n[0], n[1]),
        3 => format!("{}, {} and {}", n[0], n[1], n[2]),
        k => format!("{}, {} and {} more", n[0], n[1], k - 2),
    };
    Some(format!("{list} stay on the disk; restore them from Files"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use horreum::wire::{FolderStatus, PersonaStatus};

    fn ps(persona: Persona, adopted: Option<bool>, folders: &[u64]) -> PersonaStatus {
        PersonaStatus {
            persona,
            adopted,
            folders: folders.iter().map(|&f| FolderStatus { folder: f, name: Some(format!("f{f}")), newest: Some(Version { generation: 1, time_ns: 0 }) }).collect(),
            error: None,
            next_ns: None,
            restore_pending: false,
            restorable: Vec::new(),
            left: Vec::new(),
        }
    }

    #[test]
    fn what_stays_on_the_disk_is_said() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(left_words(&[]), None);
        assert_eq!(left_words(&v(&["Projects"])).unwrap(), "Projects stays on the disk; restore it from Files");
        assert_eq!(left_words(&v(&["A", "B"])).unwrap(), "A and B stay on the disk; restore them from Files");
        assert_eq!(left_words(&v(&["A", "B", "C", "D"])).unwrap(), "A, B and 2 more stay on the disk; restore them from Files");
    }

    #[test]
    fn a_restored_persona_is_offered_its_files_back_or_a_fresh_start() {
        let work = Some("work".to_string());
        let mut p = page();
        p.restore_home("aa", &work);
        p.start_fresh(&work);
        assert!(p.take_wants().is_empty() && !p.waiting(), "nothing waits");
        if let Some(Ok(v)) = &mut p.disks {
            let w = v[0].personas.iter_mut().find(|x| x.persona == work).unwrap();
            w.restore_pending = true;
        }
        assert!(p.waiting());
        p.restore_home("aa", &work);
        assert!(p.take_wants().is_empty(), "nothing on this disk to bring back");
        if let Some(Ok(v)) = &mut p.disks {
            let w = v[0].personas.iter_mut().find(|x| x.persona == work).unwrap();
            w.restorable = vec![FolderStatus { folder: 3, name: Some("Documents".into()), newest: Some(Version { generation: 9, time_ns: 0 }) }];
        }
        p.restore_home("aa", &work);
        assert_eq!(p.take_wants(), vec![Want::RestoreHome { disk: "aa".into(), persona: work.clone() }]);
        p.apply(Got::Done(Ok("x".into())));
        p.take_wants();
        p.start_fresh(&work);
        assert_eq!(p.take_wants(), vec![Want::StartFresh { persona: work.clone() }]);
        assert_eq!(home_words(&work, &["Documents".into()], &[]), Ok("work's Documents came back".into()));
        assert!(home_words(&work, &["Documents".into()], &["Projects: no folder of that name here; restore it from Files".into()]).is_ok());
        assert!(home_words(&work, &[], &["Pictures: the disk is busy".into()]).is_err());
    }

    fn page() -> BackupPage {
        let work = Some("work".to_string());
        let mut p = BackupPage::default();
        p.apply(Got::Status(Ok(vec![
            DiskStatus { disk: "aa".into(), part: "da1".into(), read_only: false, bytes: 0, free: 0, passwords: None, personas: vec![ps(None, Some(true), &[3, 4]), ps(work.clone(), Some(false), &[])] },
            DiskStatus { disk: "bb".into(), part: "da2".into(), read_only: true, bytes: 0, free: 0, passwords: None, personas: vec![ps(work, Some(true), &[7]), ps(None, Some(false), &[])] },
        ])));
        p
    }

    #[test]
    fn adopting_names_the_disks_partition_and_only_where_it_can() {
        let work = Some("work".to_string());
        let mut p = page();
        p.adopt("aa", &None);
        assert!(p.take_wants().is_empty(), "Personal is already backed up there");
        p.adopt("bb", &None);
        assert!(p.take_wants().is_empty(), "an older copy takes nothing new");
        p.adopt("zz", &work);
        assert!(p.take_wants().is_empty(), "no such disk");
        p.adopt("aa", &work);
        assert_eq!(p.take_wants(), vec![Want::Adopt { part: "da1".into(), persona: work.clone() }]);
        p.adopt("aa", &work);
        assert!(p.take_wants().is_empty(), "one change at a time");
        p.apply(Got::Done(Ok("backed up".into())));
        assert_eq!(p.take_wants(), vec![Want::Refresh]);
        assert_eq!(arca_persona(&None), "personal");
        assert_eq!(arca_persona(&work), "work");
    }

    #[test]
    fn stop_asks_twice_and_only_for_a_backed_up_persona() {
        let work = Some("work".to_string());
        let mut p = page();
        p.stop("aa", &work);
        assert_eq!(p.confirm_stop, None, "work isn't backed up on aa");
        p.stop("aa", &None);
        assert!(p.take_wants().is_empty());
        assert_eq!(p.confirm_stop, Some(("aa".into(), None)));
        p.stop("bb", &work);
        assert_eq!(p.confirm_stop, Some(("bb".into(), work.clone())), "a press elsewhere asks there");
        assert!(p.take_wants().is_empty());
        p.stop("bb", &work);
        assert_eq!(p.take_wants(), vec![Want::Stop { part: "da2".into(), persona: work }]);
        assert_eq!(p.confirm_stop, None);
    }

    #[test]
    fn back_up_now_asks_for_each_persona_a_writable_disk_backs_up() {
        let mut p = page();
        assert_eq!(p.backed_up(), vec![None], "work is only on the older copy");
        p.now();
        assert_eq!(p.take_wants(), vec![Want::Now(vec![None])]);
        let mut none = BackupPage::default();
        none.now();
        assert!(none.take_wants().is_empty());
    }

    #[test]
    fn versions_open_one_folder_and_delete_only_a_listed_version() {
        let mut p = page();
        p.retire(1);
        assert!(p.take_wants().is_empty(), "nothing open");
        p.toggle("aa", &None, 3);
        assert_eq!(p.take_wants(), vec![Want::Versions { disk: "aa".into(), persona: None, folder: 3 }]);
        p.retire(1);
        assert!(p.take_wants().is_empty(), "versions not yet known");
        let o = Open { disk: "aa".into(), persona: None, folder: 3 };
        // A late answer for another folder is dropped.
        p.apply(Got::Versions(Open { folder: 4, ..o.clone() }, Ok(vec![Version { generation: 9, time_ns: 0 }])));
        assert!(p.versions.is_none());
        p.apply(Got::Versions(o.clone(), Ok(vec![Version { generation: 1, time_ns: 0 }, Version { generation: 5, time_ns: 9 }])));
        assert_eq!(p.versions.as_ref().unwrap().as_ref().unwrap()[0].generation, 5, "newest first");
        p.retire(9);
        assert!(p.take_wants().is_empty(), "not a listed version");
        p.retire(1);
        assert_eq!(p.take_wants(), vec![Want::Retire { disk: "aa".into(), persona: None, folder: 3, generation: 1 }]);
        p.apply(Got::Done(Err("not confirmed".into())));
        assert_eq!(p.take_wants(), vec![Want::Refresh, Want::Versions { disk: "aa".into(), persona: None, folder: 3 }]);
        assert_eq!(p.note, Some((true, "not confirmed".into())));
        // The folder goes from the status: it closes.
        p.apply(Got::Status(Ok(Vec::new())));
        assert!(p.open.is_none());
        p.toggle("aa", &None, 3);
        p.toggle("aa", &None, 3);
        assert!(p.open.is_none(), "a second press hides");
    }

    #[test]
    fn words() {
        assert_eq!(persona_line(false, Some(false), None), "Not backed up here");
        assert_eq!(persona_line(true, Some(true), Some(5)), "Older copies only; nothing new is copied here");
        assert_eq!(persona_line(false, None, None), "Checking this disk…");
        assert_eq!(reply_words(Ok(Reply::Refused("no\u{202e}x".into())), "x"), Err(visible("no\u{202e}x")));
        assert_ne!(visible("no\u{202e}x"), "no\u{202e}x", "direction marks never reach the page");
        assert_eq!(reply_words(Ok(Reply::Done), "version deleted"), Ok("version deleted".into()));
        assert!(reply_words(Ok(Reply::Status(Vec::new())), "x").is_err(), "an unexpected answer is not success");
        let mut w = DiskStatus { disk: "aa".into(), part: "da1".into(), read_only: false, bytes: 0, free: 0, passwords: Some("too large".into()), personas: Vec::new() };
        assert!(disk_line(&w).ends_with("Passwords and keys weren\u{2019}t copied: too large"), "{}", disk_line(&w));
        w.passwords = None;
        assert!(!disk_line(&w).contains("Passwords"));
        let d = DiskStatus { disk: "aa".into(), part: "da1".into(), read_only: true, bytes: 2000, free: 1000, passwords: None, personas: Vec::new() };
        assert_eq!(disk_line(&d), "An older copy, kept for restore \u{b7} 1.0 KB free of 2.0 KB");
    }
}
