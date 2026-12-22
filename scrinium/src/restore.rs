//! "Restore from backup" (backup.md §14.3): a sheet over the window that
//! lists the folders of the open place's persona on the attached backup
//! disks, then one folder's versions, and restores the chosen version into
//! a new folder Files makes where the person is.
//!
//! Files holds the restricted `backups` capability, so horreumd knows it by
//! the launch registry and is the only caller that may RESTORE (B2-H1). The
//! new folder's descriptor goes to horreumd cut down to CAP_FSTAT, and
//! horreumd has the person confirm on Sigillum's sheet, which names the
//! folder, the version and where it goes. A version is only restored into
//! one of its own persona's places, never another persona's or a stick.
//! The sheet is a small state machine; the app carries out its [`Want`]s
//! and answers with what it [`Got`].

use std::path::PathBuf;

use horreum::cli::{persona_words, visible};
use horreum::daemon::when;
use horreum::wire::{into_ok, Disk, DiskStatus, Folder, Persona, Version};

/// The most folders and versions the sheet lists.
pub const MAX_ROWS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    Status,
    List { disk: Disk, persona: Persona, folder: Folder },
    /// Make the new folder `name` (or the next free name like it) in `dir`
    /// and restore into it.
    Restore { disk: Disk, persona: Persona, folder: Folder, generation: u64, name: String, dir: PathBuf },
}

#[derive(Clone, Debug)]
pub enum Got {
    Status(Result<Vec<DiskStatus>, String>),
    Versions(Disk, Folder, Result<Vec<Version>, String>),
    /// What was restored where, or why not.
    Restored(Result<String, String>),
}

/// One of the persona's backed-up folders, on one disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub disk: Disk,
    pub part: String,
    pub folder: Folder,
    pub name: String,
    pub newest: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Restore {
    pub persona: Persona,
    /// Where the new folder goes, and what the person calls it.
    pub dir: PathBuf,
    pub here: String,
    /// None until horreumd answers.
    pub rows: Option<Result<Vec<Row>, String>>,
    pub chosen: Option<Row>,
    /// The chosen folder's versions, newest first, at most [`MAX_ROWS`].
    pub versions: Option<Result<Vec<Version>, String>>,
    pub version: Option<u64>,
    pub busy: bool,
    pub error: Option<String>,
    pub done: Option<String>,
    wants: Vec<Want>,
}

/// The persona whose versions may go into a place: Personal's own folders
/// and each named persona's. Sticks, shares and workspaces take none.
pub fn persona_of(place_id: &str) -> Option<Persona> {
    if let Some(f) = place_id.strip_prefix("home:") {
        return (f != "workspaces").then_some(None);
    }
    let rest = place_id.strip_prefix("persona:")?;
    let (name, _) = rest.split_once(':')?;
    portcullis_peer::valid_persona(name).then(|| Some(name.to_string()))
}

/// The new folder's name: the folder's and "restored", in at most 58
/// bytes, so a " (NN)" Files may add still fits the sheet's 64.
pub fn restored_name(name: &str) -> String {
    let clean: String = visible(name).chars().map(|c| if c == '/' { '-' } else { c }).collect();
    let clean = clean.trim().trim_start_matches('.').to_string();
    let base = if clean.is_empty() { "Folder".to_string() } else { clean };
    let tail = " (restored)";
    let mut cut = base;
    while cut.len() + tail.len() > 58 {
        cut.pop();
    }
    let out = format!("{}{tail}", cut.trim_end());
    if into_ok(&out) {
        out
    } else {
        "Restored folder".into()
    }
}

impl Restore {
    pub fn new(persona: Persona, dir: PathBuf, here: String) -> Self {
        Restore { persona, dir, here, rows: None, chosen: None, versions: None, version: None, busy: false, error: None, done: None, wants: vec![Want::Status] }
    }

    pub fn take_wants(&mut self) -> Vec<Want> {
        std::mem::take(&mut self.wants)
    }

    pub fn who(&self) -> String {
        persona_words(&self.persona)
    }

    pub fn choose(&mut self, i: usize) {
        if self.busy || self.done.is_some() {
            return;
        }
        let Some(Ok(rows)) = &self.rows else { return };
        let Some(r) = rows.get(i).cloned() else { return };
        self.wants.push(Want::List { disk: r.disk.clone(), persona: self.persona.clone(), folder: r.folder });
        self.chosen = Some(r);
        self.versions = None;
        self.version = None;
        self.error = None;
    }

    pub fn back(&mut self) {
        if !self.busy {
            self.chosen = None;
            self.versions = None;
            self.version = None;
            self.error = None;
        }
    }

    pub fn pick(&mut self, generation: u64) {
        if !self.busy && matches!(&self.versions, Some(Ok(v)) if v.iter().any(|x| x.generation == generation)) {
            self.version = Some(generation);
        }
    }

    /// Restore the picked version: once, until its answer.
    pub fn go(&mut self) {
        if self.busy || self.done.is_some() {
            return;
        }
        let (Some(r), Some(generation)) = (&self.chosen, self.version) else { return };
        self.busy = true;
        self.error = None;
        self.wants.push(Want::Restore { disk: r.disk.clone(), persona: self.persona.clone(), folder: r.folder, generation, name: restored_name(&r.name), dir: self.dir.clone() });
    }

    pub fn apply(&mut self, g: Got) {
        match g {
            Got::Status(r) => {
                self.rows = Some(r.map(|disks| {
                    let mut rows = Vec::new();
                    for d in &disks {
                        for p in d.personas.iter().filter(|p| p.persona == self.persona && p.adopted != Some(false)) {
                            for f in p.folders.iter().filter(|f| f.newest.is_some()) {
                                let name = f.name.as_deref().map(visible).unwrap_or_else(|| format!("Folder {}", f.folder));
                                rows.push(Row { disk: d.disk.clone(), part: d.part.clone(), folder: f.folder, name, newest: f.newest.as_ref().map(|v| v.time_ns) });
                            }
                        }
                    }
                    rows.truncate(MAX_ROWS);
                    rows
                }));
            }
            Got::Versions(disk, folder, r) => {
                if self.chosen.as_ref().is_some_and(|c| c.disk == disk && c.folder == folder) {
                    self.versions = Some(r.map(|mut v| {
                        v.sort_by_key(|x| std::cmp::Reverse(x.generation));
                        v.truncate(MAX_ROWS);
                        v
                    }));
                    self.version = match &self.versions {
                        Some(Ok(v)) => v.first().map(|x| x.generation),
                        _ => None,
                    };
                }
            }
            Got::Restored(r) => {
                self.busy = false;
                match r {
                    Ok(m) => self.done = Some(m),
                    Err(e) => self.error = Some(e),
                }
            }
        }
    }

    /// A row's second line.
    pub fn row_line(r: &Row) -> String {
        let newest = r.newest.map(|t| format!("newest {}", when(t))).unwrap_or_else(|| "no version yet".into());
        format!("{newest} \u{b7} backup disk {}", visible(&r.part))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horreum::wire::{FolderStatus, PersonaStatus};

    fn status(persona: Persona, adopted: Option<bool>) -> Vec<DiskStatus> {
        let f = |id: u64, newest: bool| FolderStatus { folder: id, name: Some(format!("Docs/{id}")), newest: newest.then(|| Version { generation: 1, time_ns: 0 }) };
        vec![DiskStatus {
            disk: "aa".into(),
            part: "da1".into(),
            read_only: true,
            bytes: 0,
            free: 0,
            personas: vec![
                PersonaStatus { persona: persona.clone(), adopted, folders: vec![f(3, true), f(4, false)], error: None, next_ns: None },
                PersonaStatus { persona: Some("other".into()), adopted: Some(true), folders: vec![f(9, true)], error: None, next_ns: None },
            ],
        }]
    }

    #[test]
    fn places_take_only_their_own_personas_versions() {
        assert_eq!(persona_of("home:documents"), Some(None));
        assert_eq!(persona_of("persona:work:pictures"), Some(Some("work".into())));
        assert_eq!(persona_of("home:workspaces"), None);
        assert_eq!(persona_of("stick:da2"), None);
        assert_eq!(persona_of("persona:Bad Name:x"), None);
        let mut r = Restore::new(Some("work".into()), "/atrium/home/Documents".into(), "Documents".into());
        assert_eq!(r.take_wants(), vec![Want::Status]);
        r.apply(Got::Status(Ok(status(Some("work".into()), Some(true)))));
        let rows = r.rows.clone().unwrap().unwrap();
        assert_eq!(rows.iter().map(|x| x.folder).collect::<Vec<_>>(), vec![3], "only work's, and only with a version");
        r.apply(Got::Status(Ok(status(Some("work".into()), Some(false)))));
        assert!(r.rows.clone().unwrap().unwrap().is_empty(), "a disk that doesn't back it up");
    }

    #[test]
    fn restores_the_picked_version_once_into_a_new_folder_here() {
        let mut r = Restore::new(None, "/h/Documents".into(), "Documents".into());
        r.take_wants();
        r.go();
        assert!(r.take_wants().is_empty(), "nothing chosen");
        r.apply(Got::Status(Ok(status(None, None))));
        r.choose(5);
        assert!(r.take_wants().is_empty(), "no such row");
        r.choose(0);
        assert_eq!(r.take_wants(), vec![Want::List { disk: "aa".into(), persona: None, folder: 3 }]);
        r.apply(Got::Versions("aa".into(), 4, Ok(vec![Version { generation: 8, time_ns: 0 }])));
        assert!(r.versions.is_none(), "another folder's answer");
        r.apply(Got::Versions("aa".into(), 3, Ok(vec![Version { generation: 2, time_ns: 0 }, Version { generation: 7, time_ns: 5 }])));
        assert_eq!(r.version, Some(7), "the newest is picked first");
        r.pick(99);
        assert_eq!(r.version, Some(7), "not a listed version");
        r.pick(2);
        r.go();
        r.go();
        assert_eq!(
            r.take_wants(),
            vec![Want::Restore { disk: "aa".into(), persona: None, folder: 3, generation: 2, name: "Docs-3 (restored)".into(), dir: "/h/Documents".into() }],
            "once"
        );
        r.back();
        assert!(r.chosen.is_some(), "not while it runs");
        r.apply(Got::Restored(Err("not confirmed".into())));
        assert_eq!(r.error.as_deref(), Some("not confirmed"));
        r.go();
        assert_eq!(r.take_wants().len(), 1, "again after a failure");
        r.apply(Got::Restored(Ok("restored".into())));
        r.go();
        r.choose(0);
        assert!(r.take_wants().is_empty(), "done");
    }

    #[test]
    fn new_folder_names_fit_the_sheet() {
        assert_eq!(restored_name("Documents"), "Documents (restored)");
        assert_eq!(restored_name(""), "Folder (restored)");
        assert_eq!(restored_name("..hidden"), "hidden (restored)");
        let long = "é".repeat(60);
        let n = restored_name(&long);
        assert!(n.len() <= 58 && into_ok(&n), "{n}");
        assert!(into_ok(&restored_name("a\u{202e}b\nc")));
        assert!(!restored_name("x\u{202e}y").contains('\u{202e}'));
    }
}
