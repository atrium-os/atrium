//! What Scrinium shows and what the user did (scrinium.md §3): the places,
//! the folder open in one of them, the selection, the pending edit or
//! question, the clipboard of files, and, in a picker, what was picked.
//! No drawing and no Aqueduct here, so all of it is tested on any host.

use std::path::PathBuf;

use limen::picker::{Filter, Kind};

use crate::fs::{self, Entry};

/// Somewhere files live: a stick (`id` is its partition, `da0s1`) or a
/// folder Scrinium was given (`id` is `place:N`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub id: String,
    pub label: String,
    pub root: PathBuf,
    /// A USB stick: it can be ejected, and a folder on it can be handed to
    /// an app (a grant, device-assignment.md §4.8).
    pub stick: bool,
    pub read_only: bool,
    pub size: u64,
    pub free: u64,
    /// A network share (`stick` is set too: it is disconnected the way a
    /// stick is ejected).
    pub network: bool,
    /// A share whose server can't be reached just now (S4): its server
    /// keeps the mount and connects again on its own.
    pub offline: bool,
    /// A sealed stick (tessera-encryption.md §7): whose, and what it needs.
    pub seal: Seal,
}

/// A sealed stick's state, as dispensatord lists it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Seal {
    /// The persona whose key opened it (its chip); empty for a stick that
    /// isn't sealed, or one Locked with no owner known.
    pub persona: String,
    /// Sealed with a key this session doesn't hold: listed, not mounted,
    /// nothing on it read (§7.2 step 4).
    pub locked: bool,
    /// Locked, with a recovery slot: "Enter recovery code" opens it.
    pub recovery: bool,
    /// The person's, but older than the last time it was used here (§8):
    /// while Locked, "Open read-only?"; once open, "Use this copy as
    /// current".
    pub older: bool,
}

impl Place {
    /// The named persona whose folder this is (`persona:<p>:<folder>`,
    /// personas.md §4.1); the person's own folders are Personal's.
    pub fn persona_folder(&self) -> Option<&str> {
        let rest = self.id.strip_prefix("persona:")?;
        rest.split_once(':').map(|(p, _)| p)
    }

    /// Owner of this place, independent of the active window. An unbound
    /// stick, network share or configured grant has no persona.
    pub fn owner(&self) -> Option<&str> {
        self.persona_folder().or_else(|| self.id.starts_with("home:").then_some("personal"))
            .or_else(|| (!self.seal.persona.is_empty()).then_some(self.seal.persona.as_str()))
    }

    /// Whether a picker for an app in `persona` lists this place
    /// (personas.md §4.1): Personal's folders only for Personal, a named
    /// persona's only for it, a sealed stick only for its own persona.
    pub fn for_picker(&self, persona: &str) -> bool {
        if let Some(p) = self.persona_folder() {
            return p == persona;
        }
        if self.id.starts_with("home:") {
            return persona == "personal";
        }
        !self.stick || self.seal.persona.is_empty() || self.seal.persona == persona
    }

    /// A place whose files can be listed in this window: not a Locked
    /// stick, nor another persona's (its own windows get it).
    pub fn browsable(&self, persona: &str) -> bool {
        !self.seal.locked && (self.seal.persona.is_empty() || self.seal.persona == persona)
    }
}

/// The capitalised name of a persona, for words ("work" → "Work").
pub fn persona_name(p: &str) -> String {
    let mut c = p.chars();
    c.next().map(|f| f.to_uppercase().to_string() + c.as_str()).unwrap_or_default()
}

fn file_switch(from: &str, to: &str) -> (Option<String>, [Option<[u8; 3]>; 2]) {
    match crate::open::file_switch(from, to) {
        Ok(s) => ((!s.allowed).then(|| format!("Files from {} to {} are off in Settings › Personas.", persona_name(from), persona_name(to))), s.colours),
        Err(_) => (Some("Files could not check the switch in Settings › Personas.".into()), [None; 2]),
    }
}

/// A sheet about one stick (tessera-encryption.md §7, §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickSheet {
    pub part: String,
    /// What the sidebar calls it.
    pub label: String,
    pub ask: StickAsk,
    /// Asked of dispensatord; waiting for its answer.
    pub busy: bool,
    /// What went wrong last, shown on the sheet.
    pub error: Option<String>,
    /// Open was pressed before Arca's field gave its handle: the press
    /// itself takes the field's focus, and Arca holds what was typed then,
    /// so the handle follows it (as on "Connect to server").
    pub armed: Option<std::time::Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StickAsk {
    /// "Make this a Work stick" / "Encrypt this stick": erase it and seal
    /// it for `persona`, with a recovery code or not (§7.1, §7.4).
    Format { persona: String, recovery: bool },
    /// The recovery code it was made with, shown once.
    Code { code: String },
    /// A Locked stick: what it is, and what can be done with it.
    Locked,
    /// "Enter recovery code": typed into Arca's field, never Scrinium's.
    /// `keep` stores its key in this persona ("Keep on this machine").
    Recovery { keep: bool },
    /// "This stick is older than the last time it was used here. Open
    /// read-only?"
    Older,
    /// "Use this copy as current?"
    MakeCurrent,
    /// "Forget this stick's key?" (§9): `recovery` if its recovery code
    /// would still open it.
    Forget { recovery: bool },
    /// "Remove its recovery code?" (§7.4).
    RemoveCode,
}

/// What the app asks dispensatord for, off the window's thread (arcad
/// may wait on user verification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaAsk {
    Format(atrium_media::Format),
    /// The recovery code is the handle Arca's field gave; dispensatord has
    /// arcad redeem it.
    Adopt { part: String, persona: String, keep: bool, handle: [u8; 16] },
    OpenOlder(String),
    MakeCurrent(String),
    Forget(String),
    RemoveCode(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Manager,
    /// Serving the picker for an app (`app` is its registry id, for the
    /// heading).
    Picker { filter: Filter, app: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    NewFolder,
    Rename(String),
}

#[derive(Debug, Clone)]
pub struct Clip {
    pub cut: bool,
    folder: crate::transfer::Folder,
    path: Vec<String>,
    pub names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FileCrossing {
    pub from: String,
    pub to: String,
    pub refusal: Option<String>,
    pub colours: [Option<[u8; 3]>; 2],
    clip: Clip,
    destination: crate::transfer::Folder,
    selected_files: Vec<std::sync::Arc<std::fs::File>>,
}

impl FileCrossing {
    pub fn names(&self) -> &[String] { &self.clip.names }
    pub fn verb(&self) -> &'static str { if self.clip.cut { "Move" } else { "Copy" } }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub error: bool,
}

/// What a picker ends with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Files to hand over open: (name, full path in Scrinium's jail).
    Files(Vec<(String, PathBuf)>),
    /// A workbook for a new Sheets jail, with the picker's own press.
    Workbook { name: String, path: PathBuf, write: bool, activation: [u8; 16] },
    WorkbookVersion { generation: u64, activation: [u8; 16] },
    RecentWorkbook { id: crate::bookmarks::Id, activation: [u8; 16] },
    /// A folder of a stick to put into the app's jail: the stick's
    /// partition and the folder's path on it (`/` for all of it).
    Folder { part: String, path: String, name: String },
    /// A new file to make in `dir` (Scrinium's jail) named `name`, or
    /// "name (2)" when that is taken, recording `origin` (Kind::Save).
    Save { dir: PathBuf, name: String, origin: String },
    /// A new, empty folder to make in `dir` named `name` (numbered when
    /// taken), recording `origin`, handed over open (Kind::NewFolder).
    NewFolder { dir: PathBuf, name: String, origin: String },
    /// The person pressed Delete in an app's Remove sheet (photos.md §13).
    Remove,
    Cancelled,
}

/// What an app's Remove sheet shows: all of it from Files' own look at the
/// file ([`crate::remove::find`]), none from the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveAsk {
    pub app: String,
    pub name: String,
    pub folder: String,
    pub size: u64,
    pub mtime: i64,
    /// Why Files won't delete it: shown in the sheet with Close only. The
    /// app hears the same Cancelled as for the person's no, so it learns
    /// nothing of the person's files from the asking.
    pub refused: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
}

/// A press counts as the second of a double press this soon after the
/// first, on the same row.
pub const DOUBLE_MS: f64 = 450.0;

#[derive(Debug, Clone)]
pub struct Browser {
    pub mode: Mode,
    pub versions: Option<(String, Vec<u64>)>,
    pub recent_workbooks: Option<Vec<(crate::bookmarks::Id, String)>>,
    /// An app's ask to delete one file, waiting on the person.
    pub remove_ask: Option<RemoveAsk>,
    pub places: Vec<Place>,
    /// Index into `places`.
    pub at: Option<usize>,
    /// Folder names from the place's root.
    pub path: Vec<String>,
    pub entries: Vec<Entry>,
    /// Indexes into `entries`, ascending.
    pub selected: Vec<usize>,
    anchor: Option<usize>,
    /// The row the arrow keys move from.
    pub cursor: Option<usize>,
    pub edit: Option<Edit>,
    /// Names waiting on "Delete?".
    pub confirm_delete: Option<Vec<String>>,
    pub clip: Option<Clip>,
    pub file_crossing: Option<FileCrossing>,
    pub notice: Option<Notice>,
    pub show_hidden: bool,
    /// Why the folder could not be read (the stick went, not yet mounted).
    pub unreadable: Option<String>,
    back: Vec<(String, Vec<String>)>,
    last_press: Option<(usize, f64)>,
    pub outcome: Option<Outcome>,
    /// The sidebar asked to eject this stick: the app does it.
    pub want_eject: Option<String>,
    /// "Connect to server", while it is open.
    pub connect: Option<crate::connect::Form>,
    /// Shares saved in Arca that aren't connected now.
    pub saved: Vec<crate::shares::Saved>,
    /// The sidebar asked to connect this saved share (an index into
    /// `saved`): the app does it.
    pub want_reconnect: Option<usize>,
    /// A saved server now shows another key: the hard-stop sheet.
    pub key_changed: Option<KeyChanged>,
    /// The key-changed sheet asked to forget that server: the app does it.
    pub want_forget: Option<crate::shares::Saved>,
    /// Connected shares' "connect at login", by part, as dispensatord
    /// answered.
    pub at_login: std::collections::HashMap<String, bool>,
    /// The status line asked to set it: the app does it.
    pub want_at_login: Option<(String, bool)>,
    /// A file being opened (opening-files.md §6.1): each step runs off the
    /// window's thread (a share may be slow; portcullisd is a round trip),
    /// and its answer comes back to [`Browser::typed`], [`Browser::apps`]
    /// or [`Browser::handed`].
    pub want_open: Option<OpenStep>,
    pub open_sheet: Option<OpenSheet>,
    /// Quick look (opening-files.md §7): Space shows the file under the
    /// cursor in a pane; the app reads it off the window's thread and
    /// answers [`Browser::looked`].
    pub look: Option<Look>,
    pub want_look: Option<PathBuf>,
    /// The PDF named by the Quick Look Print button.
    pub want_look_print: Option<PathBuf>,
    /// Whose window this is (`SCRINIUM_PERSONA`, "personal" by default):
    /// the sticks it makes are this persona's, and another persona's
    /// sticks are shown, not opened.
    pub persona: String,
    pub stick_sheet: Option<StickSheet>,
    /// A stick sheet's button: the app asks dispensatord and answers
    /// [`Browser::media_done`].
    pub want_media: Option<MediaAsk>,
    /// "Restore from backup", while it is open (backup.md §14.3): the app
    /// carries out its wants.
    pub restore: Option<crate::restore::Restore>,
}

/// The quick look pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    /// `None` while it is being read.
    pub body: Option<LookBody>,
}

impl Look {
    /// True only when file detection assigned this preview to the PDF viewer.
    pub fn is_pdf(&self) -> bool {
        matches!(&self.body, Some(LookBody::Embed { role, .. }) if *role == "pdf-viewer")
    }

    pub fn can_print(&self) -> bool {
        self.is_pdf() || self.is_printable_document() || matches!(self.body, Some(LookBody::Text { .. }))
    }

    pub fn is_printable_document(&self) -> bool {
        matches!(&self.body, Some(LookBody::Embed { role: "doc-viewer", mime, .. }) if mime.starts_with("image/") || mime == "text/html" || mime == "application/xhtml+xml")
    }
}

/// What the pane shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookBody {
    /// Text, drawn by Scrinium itself: the first [`LOOK_TEXT`] bytes,
    /// `cut` if there is more.
    Text { text: String, words: String, cut: bool },
    /// A viewer embedded through Limen in its own jail, given the file
    /// read-only. For a PDF, Scrinium also holds the descriptor for printing.
    Embed { role: &'static str, mime: String, words: String },
    /// No viewer: what it is, and why not when it says.
    Info { words: String, why: Option<String> },
}

/// How much text quick look reads and shows.
pub const LOOK_TEXT: usize = 64 * 1024;
pub const LOOK_LINES: usize = 400;

/// What quick look does with a file, from its name and first bytes (§7,
/// §8): text Scrinium draws; Web pages, audio and video go to a viewer;
/// programs and anything whose name lies get no viewer, only words.
/// The pictures the document worker decodes (navigator-image).
pub const PICTURES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp", "image/svg+xml"];

pub fn look_kind(name: &str, head: &[u8]) -> LookBody {
    use atrium_types::{Detected, Family};
    let d = atrium_types::detect(name, head);
    let text = atrium_types::is_text(head);
    match d {
        _ if d.is_program() => LookBody::Info { words: "Program".into(), why: d.question() },
        Detected::Known(t) if t.family == Family::WebPage => LookBody::Embed { role: "doc-viewer", mime: t.mime.into(), words: t.words.into() },
        // Pictures go to the same document worker (D5), which decodes them
        // in its jail; the kinds its decoders don't read say so.
        Detected::Known(t) if t.family == Family::Image && PICTURES.contains(&t.mime) => LookBody::Embed { role: "doc-viewer", mime: t.mime.into(), words: t.words.into() },
        Detected::Known(t) if t.family == Family::Image => LookBody::Info { words: t.words.into(), why: Some("No viewer shows these yet".into()) },
        // PDFs go to Atrium PDF's own viewer (folium.md §8, D4).
        Detected::Known(t) if t.mime == "application/pdf" => LookBody::Embed { role: "pdf-viewer", mime: t.mime.into(), words: t.words.into() },
        Detected::Known(t) if matches!(t.family, Family::Audio | Family::Video) => LookBody::Embed { role: "media-player", mime: t.mime.into(), words: t.words.into() },
        Detected::Known(t) if text && matches!(t.family, Family::Text | Family::Link) => LookBody::Text { text: String::new(), words: t.words.into(), cut: false },
        Detected::Known(t) => LookBody::Info { words: t.words.into(), why: None },
        // A name that lies is shown for what it is, and only as text.
        Detected::Mismatch { named, .. } if text => LookBody::Text { text: String::new(), words: format!("Text (named as {})", named.words), cut: false },
        Detected::Mismatch { named, .. } => LookBody::Info { words: named.words.into(), why: d.question() },
        Detected::Unknown { text: true } => LookBody::Text { text: String::new(), words: "Text".into(), cut: false },
        Detected::Unknown { text: false } => LookBody::Info { words: "Unknown kind of file".into(), why: None },
    }
}

/// Text for the pane: lossy UTF-8, control characters but tab and newline
/// dropped, at most [`LOOK_LINES`] lines.
pub fn look_text(bytes: &[u8], more: bool) -> (String, bool) {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(s.len());
    let mut lines = 0;
    let mut cut = more;
    for c in s.chars() {
        if c == '\n' {
            lines += 1;
            if lines >= LOOK_LINES {
                cut = true;
                break;
            }
        }
        if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    (out, cut)
}

/// A press's activation token (frescod's proof the user pressed).
pub type Token = [u8; 16];

/// A file being opened (opening-files.md §6): where it is, what it was
/// decided to be, the app, and the press that asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenReq {
    pub path: PathBuf,
    pub name: String,
    pub token: Token,
    /// "Open with…": show the apps even when there is a default.
    pub ask: bool,
    /// The type it opens as, once decided.
    pub mime: Option<String>,
    /// The app it goes to, once chosen.
    pub app: Option<String>,
    /// Open it for changes (the app edits the type, the place is writable).
    pub write: bool,
    /// Make the app the default for the type.
    pub always: bool,
}

/// An app that opens a type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub edit: bool,
    pub default: bool,
}

/// What the app's thread does next for a file being opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenStep {
    /// Read its first bytes, for its type.
    Type(OpenReq),
    /// Ask which apps open its type.
    Apps(OpenReq),
    /// Open it and hand it to `req.app`.
    Hand(OpenReq),
    /// An app bundle: open it and hand it to the install sheet.
    Install(OpenReq),
}

/// A sheet over the window while a file is being opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenSheet {
    /// Open with: the apps that open the type.
    Choose { req: OpenReq, words: String, apps: Vec<Choice>, always: bool },
    /// The name and the bytes disagree, or neither says (§4.3, D3): what
    /// it really is, and whether it can be opened as that or as text.
    Question { req: OpenReq, says: String, actual: Option<(String, String)>, text: bool },
}

/// A saved server whose key isn't the one the user accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChanged {
    pub saved: crate::shares::Saved,
    /// The fingerprint it shows now.
    pub now: String,
}

impl Browser {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            versions: None,
            recent_workbooks: None,
            remove_ask: None,
            places: Vec::new(),
            at: None,
            path: Vec::new(),
            entries: Vec::new(),
            selected: Vec::new(),
            anchor: None,
            cursor: None,
            edit: None,
            confirm_delete: None,
            clip: None,
            file_crossing: None,
            notice: None,
            show_hidden: false,
            unreadable: None,
            back: Vec::new(),
            last_press: None,
            outcome: None,
            want_eject: None,
            connect: None,
            saved: Vec::new(),
            want_reconnect: None,
            key_changed: None,
            want_forget: None,
            at_login: Default::default(),
            want_at_login: None,
            want_open: None,
            open_sheet: None,
            look: None,
            want_look: None,
            want_look_print: None,
            persona: "personal".into(),
            stick_sheet: None,
            restore: None,
            want_media: None,
        }
    }

    pub fn picker(&self) -> Option<&Filter> {
        match &self.mode {
            Mode::Picker { filter, .. } => Some(filter),
            Mode::Manager => None,
        }
    }

    pub fn place(&self) -> Option<&Place> {
        self.at.and_then(|i| self.places.get(i))
    }

    /// The open folder's path in Scrinium's jail.
    pub fn dir(&self) -> Option<PathBuf> {
        let p = self.place().filter(|p| p.browsable(&self.persona))?;
        fs::join(&p.root, &self.path).ok()
    }

    fn read_only(&self) -> bool {
        self.place().is_some_and(|p| p.read_only)
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some(Notice { text: text.into(), error });
    }

    /// The places changed (a stick came or went). The open one stays open
    /// if it is still there; a picker never jumps away from what the user
    /// is looking at otherwise.
    pub fn set_places(&mut self, places: Vec<Place>) {
        let cur = self.place().map(|p| p.id.clone());
        // A picker lists only the asking app's persona's places (§4.1).
        let places = match &self.mode {
            Mode::Picker { .. } => places.into_iter().filter(|p| p.for_picker(&self.persona)).collect(),
            Mode::Manager => places,
        };
        self.places = places;
        self.at = cur.as_ref().and_then(|id| self.places.iter().position(|p| &p.id == id));
        if self.at.is_none() {
            if cur.is_some() {
                self.path.clear();
                self.back.clear();
            }
            self.at = (!self.places.is_empty()).then_some(0);
        }
        if self.clip.as_ref().is_some_and(|c| self.check_source(c).is_err()) {
            self.clip = None;
            self.file_crossing = None;
        }
        self.reload();
    }

    /// Read the open folder again, keeping the selection by name.
    pub fn reload(&mut self) {
        let keep: Vec<String> = self.selected.iter().filter_map(|&i| self.entries.get(i)).map(|e| e.name.clone()).collect();
        let Some(dir) = self.dir() else {
            self.entries.clear();
            self.selected.clear();
            self.cursor = None;
            self.unreadable = None;
            self.look = None;
            return;
        };
        match fs::list(&dir, self.show_hidden) {
            Ok(mut v) => {
                if let Some(f) = self.picker() {
                    let f = f.clone();
                    v.retain(|e| e.dir && !e.link || (matches!(f.kind, Kind::File | Kind::Save | Kind::Workbook) && !e.link && f.shows(&e.name)));
                }
                self.entries = v;
                self.unreadable = None;
            }
            Err(e) => {
                self.entries.clear();
                let net = self.place().is_some_and(|p| p.network);
                self.unreadable = Some(if e.kind() == std::io::ErrorKind::NotFound {
                    "This folder is gone".into()
                } else if net && e.raw_os_error().is_some_and(|n| n == libc::EIO || n == libc::ETIMEDOUT) {
                    "The server can't be reached. Trying again…".into()
                } else {
                    format!("Can't read this folder ({e})")
                });
            }
        }
        self.selected = self.entries.iter().enumerate().filter(|(_, e)| keep.contains(&e.name)).map(|(i, _)| i).collect();
        self.cursor = self.cursor.filter(|&c| c < self.entries.len());
        self.anchor = self.anchor.filter(|&c| c < self.entries.len());
        self.keep_look();
    }

    fn go(&mut self, place: usize, path: Vec<String>, remember: bool) {
        if remember {
            if let Some(p) = self.place() {
                self.back.push((p.id.clone(), self.path.clone()));
                if self.back.len() > 64 {
                    self.back.remove(0);
                }
            }
        }
        self.file_crossing = None;
        self.at = Some(place);
        self.path = path;
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.edit = None;
        self.confirm_delete = None;
        // A press in the last folder is no first half of a double press here.
        self.last_press = None;
        self.reload();
    }

    /// The place an app's "Show in Files" means: `folder` of the person's
    /// (Personal) or of the named persona's.
    pub fn shown_place(persona: &str, folder: limen::picker::Folder) -> String {
        let f = folder.label().to_ascii_lowercase();
        if persona == "personal" { format!("home:{f}") } else { format!("persona:{persona}:{f}") }
    }

    /// "Show in Files" (§4.5): open the place `place_id` and select the file
    /// `name` at its top, or say it isn't there. `false` when the place isn't
    /// (yet) one of ours.
    pub fn show(&mut self, place_id: &str, name: &str) -> bool {
        self.show_at(place_id, &[], name)
    }

    /// As [`Browser::show`], for `name` in the folder `at` below the place
    /// (limen `ShowAt`): each part a name, walked as the person would.
    pub fn show_at(&mut self, place_id: &str, at: &[String], name: &str) -> bool {
        let Some(i) = self.places.iter().position(|p| p.id == place_id) else { return false };
        if !at.iter().all(|p| fs::valid_name(p)) {
            self.say("That folder can't be shown", true);
            return true;
        }
        self.go(i, at.to_vec(), true);
        let label = self.places[i].label.clone();
        match self.entries.iter().position(|e| e.name == name) {
            Some(j) => {
                self.select_only(j);
                self.notice = None;
            }
            None => self.say(format!("“{name}” is not in {label} any more"), true),
        }
        true
    }

    pub fn open_place(&mut self, i: usize) {
        if i < self.places.len() {
            self.go(i, Vec::new(), true);
        }
    }

    /// Into the folder `name` of the open one.
    pub fn enter(&mut self, name: &str) {
        let Some(at) = self.at else { return };
        if !fs::valid_name(name) {
            return;
        }
        let mut p = self.path.clone();
        p.push(name.to_string());
        self.go(at, p, true);
    }

    /// Up to the folder `depth` names deep (0: the place's root): the path
    /// bar's crumbs.
    pub fn up_to(&mut self, depth: usize) {
        let Some(at) = self.at else { return };
        if depth < self.path.len() {
            let p = self.path[..depth].to_vec();
            self.go(at, p, true);
        }
    }

    pub fn up(&mut self) {
        if !self.path.is_empty() {
            let from = self.path.last().cloned();
            self.up_to(self.path.len() - 1);
            // Land on the folder we came out of.
            if let Some(i) = from.and_then(|n| self.entries.iter().position(|e| e.name == n)) {
                self.select_only(i);
            }
        }
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn go_back(&mut self) {
        while let Some((id, path)) = self.back.pop() {
            if let Some(i) = self.places.iter().position(|p| p.id == id) {
                self.go(i, path, false);
                return;
            }
        }
    }

    fn select_only(&mut self, i: usize) {
        self.selected = vec![i];
        self.anchor = Some(i);
        self.cursor = Some(i);
    }

    /// A press on row `i` at `now` (ms): select it (with Shift a range,
    /// with Ctrl add or remove it); a second press soon after opens it.
    pub fn press(&mut self, i: usize, m: Mods, now: f64) {
        if i >= self.entries.len() {
            return;
        }
        self.notice = None;
        let double = !m.shift && !m.ctrl && self.last_press.is_some_and(|(j, t)| j == i && now - t <= DOUBLE_MS);
        self.last_press = Some((i, now));
        if double {
            self.last_press = None;
            self.activate(i);
            return;
        }
        let multi = self.picker().map_or(true, |f| f.multiple);
        if m.shift && multi {
            let a = self.anchor.unwrap_or(i);
            self.selected = (a.min(i)..=a.max(i)).collect();
            self.cursor = Some(i);
        } else if m.ctrl && multi {
            match self.selected.binary_search(&i) {
                Ok(k) => {
                    self.selected.remove(k);
                }
                Err(k) => self.selected.insert(k, i),
            }
            self.anchor = Some(i);
            self.cursor = Some(i);
        } else {
            self.select_only(i);
        }
        // An open quick look follows a click, as it follows the arrows.
        if self.look.is_some() {
            self.look_at_cursor();
        }
    }

    /// A press on the empty space below the rows.
    pub fn press_empty(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    /// Open row `i`: into a folder; in a picker a file is picked.
    pub fn activate(&mut self, i: usize) {
        let Some(e) = self.entries.get(i).cloned() else { return };
        if e.link {
            self.say(format!("“{}” is a link; Scrinium doesn't follow links", e.name), true);
            return;
        }
        if e.dir {
            self.enter(&e.name);
            return;
        }
        match &self.mode {
            // Saving: a file shows what is there; it isn't a place to save.
            Mode::Picker { filter, .. } if matches!(filter.kind, Kind::Save | Kind::NewFolder) => self.select_only(i),
            Mode::Picker { .. } => {
                self.select_only(i);
                self.choose();
            }
            Mode::Manager => self.open_file(i, false),
        }
    }

    /// Open file `i` in its app (`ask`: Open with…), for the press now
    /// being handled.
    pub fn open_file(&mut self, i: usize, ask: bool) {
        let Some(e) = self.entries.get(i).cloned() else { return };
        if e.dir || e.link || !matches!(self.mode, Mode::Manager) {
            return;
        }
        let Some(d) = self.dir() else { return };
        let token = pergola::clipboard::current_activation().unwrap_or([0; 16]);
        self.open_sheet = None;
        self.want_open = Some(OpenStep::Type(OpenReq { path: d.join(&e.name), name: e.name, token, ask, mime: None, app: None, write: false, always: false }));
    }

    /// The toolbar's Open and Open with…: the one selected file.
    pub fn open_selected(&mut self, ask: bool) {
        if let [i] = self.selected[..] {
            self.open_file(i, ask);
        }
    }

    /// What a file to open turned out to be (opening-files.md §4.2, §8):
    /// on to its apps, or the question, or why it doesn't open. `text`:
    /// its first bytes are text.
    pub fn typed(&mut self, req: OpenReq, r: std::io::Result<(atrium_types::Detected, bool)>) {
        use atrium_types::{Detected, Family};
        let name = req.name.clone();
        let (d, text) = match r {
            Err(e) => return self.say(format!("Couldn't open “{name}”: {}", err_text(&e)), true),
            Ok(v) => v,
        };
        match d {
            _ if d.is_program() => self.say(format!("“{name}”: {}", d.question().unwrap_or_default()), true),
            Detected::Known(t) if t.family == Family::Link => self.say(format!("“{name}”: {}", d.question().unwrap_or_default()), true),
            Detected::Known(t) if t.family == Family::Bundle => {
                self.say(format!("“{name}” is an app: the installer shows what it is"), false);
                self.want_open = Some(OpenStep::Install(req));
            }
            Detected::Known(t) => self.want_open = Some(OpenStep::Apps(OpenReq { mime: Some(t.mime.into()), ..req })),
            Detected::Mismatch { actual, .. } => {
                let actual = actual.filter(|a| a.family.declarable()).map(|a| (a.mime.to_string(), a.words.to_string()));
                let text = text && actual.as_ref().map_or(true, |(m, _)| m != "text/plain");
                self.open_sheet = Some(OpenSheet::Question { req, says: d.question().unwrap_or_default(), actual, text });
            }
            Detected::Unknown { text: true } => {
                self.open_sheet = Some(OpenSheet::Question { req, says: "Atrium doesn't know what kind of file this is, but it is text.".into(), actual: None, text: true })
            }
            Detected::Unknown { .. } => self.say(format!("“{name}”: {}", d.question().unwrap_or_default()), true),
        }
    }

    /// The question sheet's "Open as …": `mime` is what the bytes show,
    /// or `text/plain`.
    pub fn open_as(&mut self, mime: &str) {
        let Some(OpenSheet::Question { req, .. }) = self.open_sheet.take() else { return };
        let token = pergola::clipboard::current_activation().unwrap_or([0; 16]);
        self.want_open = Some(OpenStep::Apps(OpenReq { mime: Some(mime.into()), token, ..req }));
    }

    /// The apps that open the file's type: straight to the default, or
    /// the Open with sheet.
    pub fn apps(&mut self, req: OpenReq, r: Result<Vec<Choice>, String>) {
        let name = req.name.clone();
        let mime = req.mime.clone().unwrap_or_default();
        let words = atrium_types::by_mime(&mime).map_or("files of this kind", |t| t.words).to_string();
        let apps = match r {
            Err(e) => return self.say(format!("Couldn't open “{name}”: {e}"), true),
            Ok(a) => a,
        };
        if apps.is_empty() {
            return self.say(format!("“{name}”: no app installed opens {words}"), true);
        }
        match apps.iter().find(|c| c.default) {
            Some(c) if !req.ask => {
                let c = c.clone();
                self.hand(req, &c);
            }
            _ => self.open_sheet = Some(OpenSheet::Choose { req, words, apps, always: false }),
        }
    }

    fn hand(&mut self, req: OpenReq, c: &Choice) {
        let writable = !self.place().is_some_and(|p| p.read_only);
        self.say(format!("Opening “{}” in {}…", req.name, c.name), false);
        self.want_open = Some(OpenStep::Hand(OpenReq { app: Some(c.id.clone()), write: c.edit && writable, ..req }));
    }

    /// The Open with sheet: app `i` was pressed.
    pub fn choose_app(&mut self, i: usize) {
        let Some(OpenSheet::Choose { req, apps, always, .. }) = self.open_sheet.take() else { return };
        let Some(c) = apps.get(i) else { return };
        let token = pergola::clipboard::current_activation().unwrap_or([0; 16]);
        self.hand(OpenReq { token, always, ..req }, c);
    }

    /// The Open with sheet's "Always use this app".
    pub fn toggle_always(&mut self) {
        if let Some(OpenSheet::Choose { always, .. }) = &mut self.open_sheet {
            *always = !*always;
        }
    }

    pub fn close_open_sheet(&mut self) {
        self.open_sheet = None;
    }

    /// How the hand-over went: the app's name, or why not.
    /// What the install sheet said about a bundle.
    pub fn installed(&mut self, req: &OpenReq, r: Result<crate::install::Outcome, String>) {
        match r {
            Ok(crate::install::Outcome::Installed) => self.say(format!("Installed the app in “{}”", req.name), false),
            Ok(crate::install::Outcome::Declined) => self.say(format!("Didn't install “{}”", req.name), false),
            Err(e) => self.say(format!("Couldn't install “{}”: {e}", req.name), true),
        }
    }

    pub fn handed(&mut self, req: &OpenReq, r: Result<String, String>) {
        match r {
            Ok(app) => self.say(format!("Opened “{}” in {app}{}", req.name, if req.always { ", which now opens these files" } else { "" }), false),
            Err(e) => self.say(format!("Couldn't open “{}”: {e}", req.name), true),
        }
    }

    /// Space: show the file under the cursor in the quick look pane, or
    /// close the pane.
    pub fn toggle_look(&mut self) {
        if self.look.is_some() {
            self.look = None;
            self.want_look = None;
        } else {
            self.look_at_cursor();
        }
    }

    fn look_at_cursor(&mut self) {
        let Some(i) = self.cursor.or(self.selected.first().copied()) else { return };
        let Some(e) = self.entries.get(i).cloned() else { return };
        let Some(d) = self.dir() else { return };
        if !matches!(self.mode, Mode::Manager) {
            return;
        }
        let path = d.join(&e.name);
        if self.look.as_ref().is_some_and(|l| l.path == path) {
            return;
        }
        if e.dir || e.link {
            let words = if e.dir { "Folder" } else { "Link" };
            self.look = Some(Look { path, name: e.name, size: e.size, body: Some(LookBody::Info { words: words.into(), why: None }) });
            self.want_look = None;
            return;
        }
        self.look = Some(Look { path: path.clone(), name: e.name, size: e.size, body: None });
        self.want_look = Some(path);
    }

    /// What the app read for the pane (dropped if the pane moved on).
    pub fn looked(&mut self, path: &std::path::Path, r: std::io::Result<LookBody>) {
        let Some(l) = self.look.as_mut().filter(|l| l.path == path) else { return };
        l.body = Some(match r {
            Ok(b) => b,
            Err(e) => LookBody::Info { words: "Can't be read".into(), why: Some(err_text(&e)) },
        });
    }

    /// The pane's file is no longer listed: close it.
    fn keep_look(&mut self) {
        let Some(d) = self.dir() else {
            self.look = None;
            return;
        };
        if let Some(l) = &self.look {
            if !self.entries.iter().any(|e| d.join(&e.name) == l.path) {
                self.look = None;
                self.want_look = None;
            }
        }
    }

    /// The arrow keys: move the cursor `by` rows; with Shift, extend.
    pub fn step(&mut self, by: isize, shift: bool) {
        if self.entries.is_empty() {
            return;
        }
        self.step_cursor(by, shift);
        if self.look.is_some() {
            self.look_at_cursor();
        }
    }

    fn step_cursor(&mut self, by: isize, shift: bool) {
        let n = self.entries.len() as isize;
        let to = match self.cursor {
            Some(c) => (c as isize + by).clamp(0, n - 1),
            None if by < 0 => n - 1,
            None => 0,
        } as usize;
        if shift && self.picker().map_or(true, |f| f.multiple) {
            let a = self.anchor.unwrap_or(to);
            self.selected = (a.min(to)..=a.max(to)).collect();
            self.cursor = Some(to);
        } else {
            self.select_only(to);
        }
    }

    pub fn select_all(&mut self) {
        if self.picker().map_or(true, |f| f.multiple) {
            self.selected = (0..self.entries.len()).collect();
        }
    }

    pub fn selected_names(&self) -> Vec<String> {
        self.selected.iter().filter_map(|&i| self.entries.get(i)).map(|e| e.name.clone()).collect()
    }

    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.reload();
    }

    // -- changes (the file manager only) ------------------------------------

    fn may_change(&mut self) -> bool {
        if self.picker().is_some() {
            return false;
        }
        if self.read_only() {
            self.say("This stick is read-only", true);
            return false;
        }
        self.dir().is_some()
    }

    pub fn start_new_folder(&mut self) {
        if self.may_change() {
            self.confirm_delete = None;
            self.edit = Some(Edit::NewFolder);
        }
    }

    pub fn start_rename(&mut self) {
        if !self.may_change() {
            return;
        }
        match self.selected_names().as_slice() {
            [one] => {
                self.confirm_delete = None;
                self.edit = Some(Edit::Rename(one.clone()));
            }
            _ => self.say("Select one item to rename", false),
        }
    }

    /// The name typed for the pending edit.
    pub fn commit_edit(&mut self, text: &str) {
        let Some(edit) = self.edit.clone() else { return };
        let Some(dir) = self.dir() else { return };
        let name = text.trim();
        if !fs::valid_name(name) {
            self.say("A name can't be empty, “.” or “..”, or have a “/” in it", true);
            return;
        }
        let r = match &edit {
            Edit::NewFolder => fs::mkdir(&dir, name),
            Edit::Rename(from) => fs::rename(&dir, from, name),
        };
        match r {
            Ok(()) => {
                self.edit = None;
                self.reload();
                if let Some(i) = self.entries.iter().position(|e| e.name == name) {
                    self.select_only(i);
                }
                self.notice = None;
            }
            Err(e) => self.say(err_text(&e), true),
        }
    }

    pub fn cancel_edit(&mut self) {
        self.edit = None;
    }

    pub fn ask_delete(&mut self) {
        if !self.may_change() {
            return;
        }
        let names = self.selected_names();
        if names.is_empty() {
            self.say("Select what to delete", false);
            return;
        }
        self.edit = None;
        self.confirm_delete = Some(names);
    }

    pub fn delete_confirmed(&mut self) {
        let (Some(names), Some(dir)) = (self.confirm_delete.take(), self.dir()) else { return };
        let mut gone = 0;
        for n in &names {
            match fs::remove(&dir, n) {
                Ok(()) => gone += 1,
                Err(e) => {
                    self.say(format!("Couldn't delete “{n}”: {}", err_text(&e)), true);
                    break;
                }
            }
        }
        self.selected.clear();
        self.reload();
        if gone == names.len() {
            self.say(if gone == 1 { format!("Deleted “{}”", names[0]) } else { format!("Deleted {gone} items") }, false);
        }
    }

    pub fn copy(&mut self, cut: bool) {
        if self.picker().is_some() {
            return;
        }
        if cut && self.read_only() {
            self.say("This stick is read-only", true);
            return;
        }
        if self.selected.len() > 1024 {
            self.say("Select up to 1024 items to copy at once", true);
            return;
        }
        let names = self.selected_names();
        if names.is_empty() { return; }
        let folder = match self.current_folder() {
            Ok(f) => f,
            Err(e) => { self.say(e, true); return; }
        };
        let n = names.len();
        self.file_crossing = None;
        self.clip = Some(Clip { cut, folder, path: self.path.clone(), names });
        self.say(format!("{} {n} item{}: paste it where it goes", if cut { "Moving" } else { "Copied" }, if n == 1 { "" } else { "s" }), false);
    }

    fn current_folder(&self) -> Result<crate::transfer::Folder, String> {
        let place = self.place().filter(|p| p.browsable(&self.persona)).ok_or("Place is unavailable")?;
        crate::transfer::Folder::open(place, &self.path).map_err(|e| e.to_string())
    }

    fn check_source(&self, c: &Clip) -> Result<(), String> {
        let place = self.places.iter().find(|p| p.id == c.folder.place && p.browsable(&self.persona) && !(p.read_only && c.cut))
            .ok_or("The source place is unavailable")?;
        let folder = crate::transfer::Folder::open(place, &c.path).map_err(|e| e.to_string())?;
        if !c.folder.matches(&folder).map_err(|e| e.to_string())? { return Err("The source folder changed".into()); }
        Ok(())
    }

    pub fn paste(&mut self) {
        let Some(c) = self.clip.clone() else { return };
        if !self.may_change() || self.file_crossing.is_some() { return; }
        if let Err(e) = self.check_source(&c) { self.say(e, true); return; }
        let dst = match self.current_folder() {
            Ok(f) => f,
            Err(e) => { self.say(e, true); return; }
        };
        if let Some(from) = &c.folder.owner {
            if dst.owner.as_ref() != Some(from) && !(from == "personal" && dst.owner.is_none()) {
                let to = dst.owner.clone().unwrap_or_else(|| "Unassigned place".into());
                let (refusal, colours) = if dst.owner.is_none() {
                    (Some("Choose a destination that belongs to a persona.".into()), [None; 2])
                } else {
                    file_switch(from, &to)
                };
                let selected_files = if refusal.is_none() {
                    match c.folder.selection(&c.names) {
                        Ok(files) => files,
                        Err(e) => { self.say(e.to_string(), true); return; }
                    }
                } else { Vec::new() };
                self.file_crossing = Some(FileCrossing { selected_files, from: from.clone(), to, refusal, colours, clip: c, destination: dst });
                return;
            }
        }
        self.finish_paste(c, &dst, &[]);
    }

    pub fn confirm_file_crossing(&mut self) {
        let Some(ask) = self.file_crossing.take() else { return };
        if ask.refusal.is_some() || !self.may_change() { return; }
        if let Err(e) = self.check_source(&ask.clip) { self.say(e, true); return; }
        if !self.current_folder().is_ok_and(|d| d.matches(&ask.destination).unwrap_or(false)) {
            self.say("The destination changed. Choose it again.", true);
            return;
        }
        if let (Some(reason), _) = file_switch(&ask.from, &ask.to) {
            self.file_crossing = Some(FileCrossing { refusal: Some(reason), ..ask });
            return;
        }
        self.finish_paste(ask.clip, &ask.destination, &ask.selected_files);
    }

    fn finish_paste(&mut self, c: Clip, dst: &crate::transfer::Folder, shown: &[std::sync::Arc<std::fs::File>]) {
        let mut done = Vec::new();
        for (i, n) in c.names.iter().enumerate() {
            let r = crate::transfer::transfer(&c.folder, n, dst, c.cut, shown.get(i).map(AsRef::as_ref));
            match r {
                Ok(name) => done.push(name),
                Err(e) => {
                    self.say(format!("Couldn't {} “{n}”: {}", if c.cut { "move" } else { "copy" }, err_text(&e)), true);
                    break;
                }
            }
        }
        if c.cut {
            self.clip = None;
        }
        self.reload();
        self.selected = self.entries.iter().enumerate().filter(|(_, e)| done.contains(&e.name)).map(|(i, _)| i).collect();
        if done.len() == c.names.len() {
            self.say(format!("{} {} item{}", if c.cut { "Moved" } else { "Copied" }, done.len(), if done.len() == 1 { "" } else { "s" }), false);
        }
    }

    pub fn open_connect(&mut self) {
        if self.picker().is_none() && self.connect.is_none() {
            self.connect = Some(crate::connect::Form::default());
        }
    }

    /// The persona whose versions may be restored into the open folder,
    /// if it takes any: a writable folder of the person's or a persona's.
    pub fn restore_persona(&self) -> Option<horreum::wire::Persona> {
        let p = self.place().filter(|p| !p.read_only && !p.stick && self.unreadable.is_none())?;
        self.dir()?;
        crate::restore::persona_of(&p.id)
    }

    pub fn open_restore(&mut self) {
        if self.picker().is_some() || self.restore.is_some() {
            return;
        }
        let (Some(persona), Some(dir)) = (self.restore_persona(), self.dir()) else { return };
        let here = self.path.last().cloned().or_else(|| self.place().map(|p| p.label.clone())).unwrap_or_default();
        self.restore = Some(crate::restore::Restore::new(persona, dir, here));
    }

    pub fn close_restore(&mut self) {
        let done = self.restore.as_ref().is_some_and(|r| r.done.is_some());
        if !self.restore.as_ref().is_some_and(|r| r.busy) {
            self.restore = None;
            if done {
                self.reload();
            }
        }
    }

    pub fn close_connect(&mut self) {
        self.connect = None;
    }

    pub fn close_key_changed(&mut self) {
        self.key_changed = None;
    }

    /// Forget the server whose key changed. Connecting to it again is a new
    /// "Connect to server", with the new key shown to accept: never a way
    /// around the stop.
    pub fn forget_changed(&mut self) {
        if let Some(k) = self.key_changed.take() {
            self.want_forget = Some(k.saved);
        }
    }

    pub fn reconnect(&mut self, i: usize) {
        if i < self.saved.len() && self.key_changed.is_none() {
            self.want_reconnect = Some(i);
        }
    }

    pub fn eject(&mut self, i: usize) {
        if let Some(p) = self.places.get(i).filter(|p| p.stick) {
            self.want_eject = Some(p.id.clone());
        }
    }

    // -- sealed sticks (tessera-encryption.md §7, §8) -----------------------

    fn sheet_for(&self, i: usize, ask: StickAsk) -> Option<StickSheet> {
        let p = self.places.get(i).filter(|p| p.stick && !p.network)?;
        (self.picker().is_none()).then(|| StickSheet { part: p.id.clone(), label: p.label.clone(), ask, busy: false, error: None, armed: None })
    }

    /// "Make this a Work stick" (or "Encrypt this stick" for Personal):
    /// the sheet that says what will be erased. A recovery code is on by
    /// default for Personal only (§7.4).
    pub fn ask_format(&mut self, i: usize) {
        let persona = self.persona.clone();
        let recovery = persona == "personal";
        self.stick_sheet = self.sheet_for(i, StickAsk::Format { persona, recovery });
    }

    /// The words for the format action in this window.
    pub fn format_words(&self) -> String {
        if self.persona == "personal" { "Encrypt this stick".into() } else { format!("Make this a {} stick", persona_name(&self.persona)) }
    }

    pub fn toggle_recovery(&mut self) {
        if let Some(StickSheet { ask: StickAsk::Format { recovery, .. }, busy: false, .. }) = &mut self.stick_sheet {
            *recovery = !*recovery;
        }
    }

    /// The Locked sheet, the older-copy question, or "Use this copy as
    /// current": what a press on a sealed stick that can't be browsed (or
    /// on the banner of an older copy) asks.
    pub fn ask_about(&mut self, i: usize) {
        let Some(p) = self.places.get(i) else { return };
        let ask = match (&p.seal, p.read_only) {
            (s, _) if s.locked && s.older => StickAsk::Older,
            (s, _) if s.locked => StickAsk::Locked,
            (s, true) if s.older => StickAsk::MakeCurrent,
            _ => return,
        };
        self.stick_sheet = self.sheet_for(i, ask);
    }

    /// "Forget this stick's key": for an open sealed stick of this
    /// window's persona (§9).
    pub fn ask_forget(&mut self, i: usize) {
        let Some(p) = self.places.get(i).filter(|p| Self::forgettable(p, &self.persona)) else { return };
        let ask = StickAsk::Forget { recovery: p.seal.recovery };
        self.stick_sheet = self.sheet_for(i, ask);
    }

    /// "Remove recovery code": for such a stick, open writable, with one.
    pub fn ask_remove_code(&mut self, i: usize) {
        if self.places.get(i).is_some_and(|p| Self::code_removable(p, &self.persona)) {
            self.stick_sheet = self.sheet_for(i, StickAsk::RemoveCode);
        }
    }

    pub fn code_removable(p: &Place, persona: &str) -> bool {
        Self::forgettable(p, persona) && p.seal.recovery && !p.read_only
    }

    /// Whether "Forget this stick's key" applies to `p` in `persona`'s window.
    pub fn forgettable(p: &Place, persona: &str) -> bool {
        p.stick && !p.network && !p.seal.locked && !p.seal.persona.is_empty() && p.seal.persona == persona
    }

    /// From the Locked sheet: type the recovery code.
    pub fn ask_recovery(&mut self) {
        let Some(sh) = &mut self.stick_sheet else { return };
        let has = self.places.iter().any(|p| p.id == sh.part && p.seal.locked && p.seal.recovery);
        if has && !sh.busy {
            sh.ask = StickAsk::Recovery { keep: true };
            sh.error = None;
        }
    }

    /// From the Locked sheet: "Erase and format".
    pub fn ask_erase(&mut self) {
        let Some(i) = self.stick_sheet.as_ref().filter(|s| !s.busy).and_then(|s| self.places.iter().position(|p| p.id == s.part)) else { return };
        self.ask_format(i);
    }

    pub fn toggle_keep(&mut self) {
        if let Some(StickSheet { ask: StickAsk::Recovery { keep }, busy: false, .. }) = &mut self.stick_sheet {
            *keep = !*keep;
        }
    }

    /// The sheet's main button. For the recovery code, `handle` is what
    /// Arca's field gave for what was typed (`None`: nothing typed yet).
    pub fn confirm_stick(&mut self, handle: Option<[u8; 16]>) {
        let persona = self.persona.clone();
        let Some(sh) = self.stick_sheet.as_mut().filter(|s| !s.busy) else { return };
        let ask = match &sh.ask {
            StickAsk::Format { persona, recovery } => MediaAsk::Format(atrium_media::Format { part: sh.part.clone(), persona: persona.clone(), label: sh.label.clone(), recovery: *recovery, backup: false }),
            StickAsk::Recovery { keep } => match handle {
                Some(h) => MediaAsk::Adopt { part: sh.part.clone(), persona, keep: *keep, handle: h },
                None => {
                    sh.armed = Some(std::time::Instant::now());
                    sh.error = None;
                    return;
                }
            },
            StickAsk::Older => MediaAsk::OpenOlder(sh.part.clone()),
            StickAsk::MakeCurrent => MediaAsk::MakeCurrent(sh.part.clone()),
            StickAsk::Forget { .. } => MediaAsk::Forget(sh.part.clone()),
            StickAsk::RemoveCode => MediaAsk::RemoveCode(sh.part.clone()),
            StickAsk::Code { .. } | StickAsk::Locked => {
                self.stick_sheet = None;
                return;
            }
        };
        sh.busy = true;
        sh.error = None;
        sh.armed = None;
        self.want_media = Some(ask);
    }

    /// Arca's recovery-code field gave a handle: a press on Open that was
    /// waiting for it goes ahead.
    pub fn code_handle(&mut self, h: [u8; 16]) {
        if self.stick_sheet.as_ref().is_some_and(|s| s.armed.is_some()) {
            self.confirm_stick(Some(h));
        }
    }

    /// No handle came after a press on Open: nothing was typed. `true` if
    /// that changed the sheet.
    pub fn stick_tick(&mut self, now: std::time::Instant) -> bool {
        match self.stick_sheet.as_mut() {
            Some(sh) if sh.armed.is_some_and(|t| now.duration_since(t) >= crate::connect::ARMED_WAIT) => {
                sh.armed = None;
                sh.error = Some("Type the recovery code in Arca's field first".into());
                true
            }
            _ => false,
        }
    }

    pub fn close_stick_sheet(&mut self) {
        if !self.stick_sheet.as_ref().is_some_and(|s| s.busy) {
            self.stick_sheet = None;
        }
    }

    /// dispensatord's answer to [`Browser::want_media`]. A format that
    /// made a recovery code shows it, once.
    pub fn media_done(&mut self, r: Result<String, String>) {
        let Some(sh) = self.stick_sheet.as_mut().filter(|s| s.busy) else { return };
        sh.busy = false;
        match r {
            Err(e) => sh.error = Some(e),
            Ok(m) => {
                let code = m.split_once("recovery code ").map(|(_, c)| c.trim().to_string()).filter(|c| !c.is_empty());
                // A stick opened with its code may answer the name it was
                // given at format, before the places list catches up.
                let label = m.split_once("; named ").map(|(_, n)| n.trim().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| sh.label.clone());
                let ask = sh.ask.clone();
                match (ask, code) {
                    (StickAsk::Format { .. }, Some(code)) => {
                        sh.ask = StickAsk::Code { code };
                        sh.error = None;
                    }
                    (ask, _) => {
                        self.stick_sheet = None;
                        let words = match ask {
                            StickAsk::Format { persona, .. } if persona == "personal" => format!("{label} is encrypted"),
                            StickAsk::Format { persona, .. } => format!("{label} is now a {} stick", persona_name(&persona)),
                            StickAsk::Recovery { .. } => format!("{label} is open"),
                            StickAsk::Older => format!("{label} is open read-only"),
                            StickAsk::MakeCurrent => format!("{label} is now the current copy"),
                            StickAsk::Forget { recovery: true } => format!("This machine forgot the key of {label}: only its recovery code opens it now"),
                            StickAsk::Forget { .. } => format!("This machine forgot the key of {label}"),
                            StickAsk::RemoveCode => format!("{label} no longer has a recovery code"),
                            _ => String::new(),
                        };
                        self.say(words, false);
                    }
                }
            }
        }
    }

    // -- the picker ----------------------------------------------------------

    /// The pick the Choose button would make now, if any.
    pub fn pick(&self) -> Result<Outcome, String> {
        let Some(f) = self.picker() else { return Err("not a picker".into()) };
        let place = self.place().ok_or("No place is open")?;
        let dir = self.dir().ok_or("No folder is open")?;
        let sel: Vec<&Entry> = self.selected.iter().filter_map(|&i| self.entries.get(i)).collect();
        match f.kind {
            Kind::File | Kind::Workbook => {
                if sel.is_empty() || sel.iter().any(|e| e.dir || e.link) {
                    return Err(if f.multiple { "Select files" } else { "Select a file" }.into());
                }
                if sel.len() > if f.multiple { limen::picker::MAX_FILES } else { 1 } {
                    return Err("Too many files".into());
                }
                if f.kind == Kind::Workbook {
                    let entry = sel[0];
                    return Ok(Outcome::Workbook {
                        name: entry.name.clone(), path: dir.join(&entry.name),
                        write: f.write && !place.read_only, activation: [0; 16],
                    });
                }
                if f.write && place.read_only {
                    return Err("This stick is read-only, and the app wants to change the file".into());
                }
                Ok(Outcome::Files(sel.iter().map(|e| (e.name.clone(), dir.join(&e.name))).collect()))
            }
            Kind::Folder => {
                if !place.stick {
                    return Err("Only a folder on a USB stick can be handed to an app for now".into());
                }
                if f.write && place.read_only {
                    return Err("This stick is read-only, and the app wants to change the folder".into());
                }
                let mut path = self.path.clone();
                match sel.as_slice() {
                    [] => {}
                    [e] if e.dir && !e.link => path.push(e.name.clone()),
                    _ => return Err("Select one folder, or none to choose this one".into()),
                }
                let name = path.last().cloned().unwrap_or_else(|| place.label.clone());
                Ok(Outcome::Folder { part: place.id.clone(), path: format!("/{}", path.join("/")), name })
            }
            Kind::Save | Kind::NewFolder => {
                if place.read_only {
                    return Err("This place is read-only; choose another".into());
                }
                let mut d = dir.to_path_buf();
                match sel.as_slice() {
                    [] => {}
                    [e] if e.dir && !e.link => d.push(&e.name),
                    // A file selected: beside it.
                    [e] if !e.dir => {}
                    _ => return Err("Select one folder, or none to save here".into()),
                }
                let (name, origin) = (f.name.clone(), f.origin.clone());
                Ok(if f.kind == Kind::Save { Outcome::Save { dir: d, name, origin } } else { Outcome::NewFolder { dir: d, name, origin } })
            }
        }
    }

    pub fn choose(&mut self) {
        match self.pick() {
            Ok(mut o) => {
                if let Outcome::Workbook { activation, .. } = &mut o {
                    *activation = pergola::clipboard::current_activation().unwrap_or_default();
                }
                self.outcome = Some(o);
            }
            Err(e) => self.say(e, true),
        }
    }

    pub fn cancel(&mut self) {
        if self.picker().is_some() {
            self.outcome = Some(Outcome::Cancelled);
        }
    }

    /// The pick went wrong after it left the browser (a grant refused).
    pub fn pick_failed(&mut self, why: &str) {
        self.outcome = None;
        self.say(why.to_string(), true);
    }
}

pub fn err_text(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::InvalidInput => e.to_string(),
        std::io::ErrorKind::PermissionDenied => "not allowed".into(),
        std::io::ErrorKind::NotFound => "it is gone".into(),
        _ => match e.raw_os_error() {
            Some(libc::ENOSPC) => "the stick is full".into(),
            Some(libc::EROFS) => "the stick is read-only".into(),
            Some(libc::ENOTEMPTY) => "the folder isn't empty".into(),
            _ => e.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn stick(tag: &str) -> (PathBuf, Place) {
        let d = std::env::temp_dir().join(format!("scrinium-browser-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Docs/Old")).unwrap();
        std::fs::create_dir_all(d.join("Photos")).unwrap();
        std::fs::write(d.join("Docs/note.txt"), "a note").unwrap();
        std::fs::write(d.join("Docs/plan.md"), "a plan").unwrap();
        std::fs::write(d.join("hello.txt"), "hello").unwrap();
        let p = Place { id: "da0s1".into(), label: "USB stick".into(), root: d.clone(), stick: true, read_only: false, size: 1 << 30, free: 1 << 29, network: false, offline: false, seal: Default::default() };
        (d, p)
    }

    fn names(b: &Browser) -> Vec<&str> {
        b.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn a_double_click_reads_what_the_file_is() {
        let (d, p) = stick("open");
        std::fs::write(d.join("invoice.pdf"), "<!DOCTYPE html><script>steal()</script>").unwrap();
        std::fs::write(d.join("setup.jpg"), b"\x7fELF\x02\x01\x01").unwrap();
        std::fs::write(d.join("README"), b"plain words\n").unwrap();
        std::fs::write(d.join("hello.insula"), b"INSB\x02\0\0\0").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![p]);
        let at = |b: &Browser, n: &str| b.entries.iter().position(|e| e.name == n).unwrap();
        let typed = |b: &mut Browser, n: &str| {
            let i = at(b, n);
            b.activate(i);
            let Some(OpenStep::Type(req)) = b.want_open.take() else { panic!("asked to read its type") };
            let r = fs::head(&req.path).map(|h| (atrium_types::detect(&req.name, &h), atrium_types::is_text(&h)));
            b.typed(req, r);
        };
        // The name lies: the question, offering what it really is.
        typed(&mut b, "invoice.pdf");
        let Some(OpenSheet::Question { says, actual, text, .. }) = b.open_sheet.clone() else { panic!("{:?}", b.open_sheet) };
        assert!(says.contains("says it is a PDF document but is really a Web page"), "{says}");
        assert_eq!(actual.map(|a| a.0), Some("text/html".to_string()));
        assert!(text);
        b.open_as("text/plain");
        let Some(OpenStep::Apps(req)) = b.want_open.take() else { panic!() };
        assert_eq!(req.mime.as_deref(), Some("text/plain"));
        // An app bundle: to the install sheet.
        typed(&mut b, "hello.insula");
        let Some(OpenStep::Install(req)) = b.want_open.take() else { panic!("to the installer") };
        assert_eq!(req.name, "hello.insula");
        b.installed(&req, Ok(crate::install::Outcome::Installed));
        assert_eq!(b.notice.clone().unwrap().text, "Installed the app in “hello.insula”");
        b.installed(&req, Err("not signed".into()));
        assert!(b.notice.clone().unwrap().error);
        // A program: never.
        typed(&mut b, "setup.jpg");
        let n = b.notice.clone().unwrap();
        assert!(n.error && n.text.contains("doesn't run programs"), "{n:?}");
        assert!(b.want_open.is_none());
        // Plain text: on to its apps.
        typed(&mut b, "hello.txt");
        let Some(OpenStep::Apps(req)) = b.want_open.take() else { panic!() };
        assert_eq!(req.mime.as_deref(), Some("text/plain"));
        // No name, but text: plain text.
        typed(&mut b, "README");
        let Some(OpenStep::Apps(req)) = b.want_open.take() else { panic!("{:?}", b.open_sheet) };
        assert_eq!(req.mime.as_deref(), Some("text/plain"));
        // A folder is entered, not opened.
        let i = at(&b, "Docs");
        b.activate(i);
        assert!(b.want_open.is_none());
        assert_eq!(b.path, vec!["Docs".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_default_opens_at_once_and_open_with_asks() {
        let (d, p) = stick("openwith");
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![p]);
        let req = OpenReq { path: d.join("hello.txt"), name: "hello.txt".into(), token: [7; 16], ask: false, mime: Some("text/plain".into()), app: None, write: false, always: false };
        let apps = vec![
            Choice { id: "org.atrium.write".into(), name: "Write".into(), edit: true, default: true },
            Choice { id: "org.test.viewer".into(), name: "Viewer".into(), edit: false, default: false },
        ];
        b.apps(req.clone(), Ok(apps.clone()));
        let Some(OpenStep::Hand(h)) = b.want_open.take() else { panic!("straight to the default") };
        assert_eq!((h.app.as_deref(), h.write, h.token), (Some("org.atrium.write"), true, [7; 16]));
        // Open with…: the sheet, even with a default.
        b.apps(OpenReq { ask: true, ..req.clone() }, Ok(apps.clone()));
        assert!(b.want_open.is_none());
        b.toggle_always();
        b.choose_app(1);
        let Some(OpenStep::Hand(h)) = b.want_open.take() else { panic!() };
        assert_eq!((h.app.as_deref(), h.write, h.always), (Some("org.test.viewer"), false, true), "a viewer never gets write");
        assert_eq!(h.token, [0; 16], "the sheet's own press (none in a test)");
        // No default: the sheet.
        let none: Vec<Choice> = apps.iter().cloned().map(|c| Choice { default: false, ..c }).collect();
        b.apps(req.clone(), Ok(none));
        assert!(matches!(b.open_sheet, Some(OpenSheet::Choose { .. })));
        // No app at all, or an answer that says no.
        b.apps(req.clone(), Ok(vec![]));
        assert!(b.notice.as_ref().unwrap().text.contains("no app installed opens Plain text"));
        b.handed(&h, Err("the press was too long ago; open it again".into()));
        assert!(b.notice.as_ref().unwrap().error);
        b.handed(&h, Ok("Viewer".into()));
        assert_eq!(b.notice.as_ref().unwrap().text, "Opened “hello.txt” in Viewer, which now opens these files");
        // A read-only place: never write.
        b.places[0].read_only = true;
        b.apps(req, Ok(apps));
        let Some(OpenStep::Hand(h)) = b.want_open.take() else { panic!() };
        assert!(!h.write);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn browse_into_and_out_of_folders() {
        let (d, p) = stick("browse");
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![p]);
        assert_eq!(names(&b), ["Docs", "Photos", "hello.txt"]);
        b.press(0, Mods::default(), 0.0);
        b.press(0, Mods::default(), 100.0);
        assert_eq!(b.path, ["Docs"], "a double press opens the folder");
        assert_eq!(names(&b), ["Old", "note.txt", "plan.md"]);
        b.up();
        assert_eq!(b.path, Vec::<String>::new());
        assert_eq!(b.selected_names(), ["Docs"], "lands on the folder it came out of");
        b.go_back();
        assert_eq!(b.path, ["Docs"]);
        b.enter("../../etc");
        assert_eq!(b.path, ["Docs"], "no way out of the place");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn selection_by_press_shift_ctrl_and_keys() {
        let (d, p) = stick("select");
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![p]);
        b.press(0, Mods::default(), 0.0);
        b.press(2, Mods { shift: true, ..Default::default() }, 1000.0);
        assert_eq!(b.selected, [0, 1, 2]);
        b.press(1, Mods { ctrl: true, ..Default::default() }, 2000.0);
        assert_eq!(b.selected, [0, 2]);
        b.press(1, Mods::default(), 3000.0);
        b.step(1, false);
        assert_eq!(b.selected, [2]);
        b.step(-1, true);
        assert_eq!(b.selected, [1, 2]);
        b.press(1, Mods::default(), 5000.0);
        b.press(1, Mods::default(), 6000.0);
        assert!(b.path.is_empty(), "two presses far apart are not a double press");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn make_rename_delete_copy_and_move() {
        let (d, p) = stick("change");
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![p]);
        b.start_new_folder();
        b.commit_edit("../x");
        assert!(b.notice.as_ref().unwrap().error && b.edit.is_some(), "a bad name keeps the field open");
        b.commit_edit("Music");
        assert!(d.join("Music").is_dir() && b.edit.is_none());
        assert_eq!(b.selected_names(), ["Music"]);
        b.start_rename();
        b.commit_edit("Photos");
        assert!(b.notice.as_ref().unwrap().error, "never over another");
        b.commit_edit("Songs");
        assert!(d.join("Songs").is_dir());
        // Copy hello.txt into Docs, then move it into Songs.
        b.press(b.entries.iter().position(|e| e.name == "hello.txt").unwrap(), Mods::default(), 0.0);
        b.copy(false);
        b.enter("Docs");
        b.paste();
        assert_eq!(std::fs::read_to_string(d.join("Docs/hello.txt")).unwrap(), "hello");
        b.paste();
        assert!(d.join("Docs/hello copy.txt").exists(), "a second paste gets a free name");
        b.press(b.entries.iter().position(|e| e.name == "note.txt").unwrap(), Mods::default(), 0.0);
        b.copy(true);
        b.up();
        b.enter("Songs");
        b.paste();
        assert!(d.join("Songs/note.txt").exists() && !d.join("Docs/note.txt").exists());
        assert!(b.clip.is_none(), "a move pastes once");
        // Delete asks first.
        b.up();
        b.press(b.entries.iter().position(|e| e.name == "Songs").unwrap(), Mods::default(), 0.0);
        b.ask_delete();
        assert!(d.join("Songs").exists() && b.confirm_delete.is_some());
        b.delete_confirmed();
        assert!(!d.join("Songs").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_read_only_stick_takes_no_changes() {
        let (d, mut p) = stick("ro");
        p.read_only = true;
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![p]);
        b.start_new_folder();
        assert!(b.edit.is_none() && b.notice.as_ref().unwrap().error);
        b.press(0, Mods::default(), 0.0);
        b.ask_delete();
        assert!(b.confirm_delete.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_stick_going_leaves_its_folder() {
        let (d, p) = stick("gone");
        let mut b = Browser::new(Mode::Manager);
        let other = Place { id: "da1s1".into(), label: "Other".into(), root: d.join("Photos"), ..p.clone() };
        b.set_places(vec![p.clone(), other.clone()]);
        b.enter("Docs");
        b.set_places(vec![other.clone(), p.clone()]);
        assert_eq!((b.place().unwrap().id.as_str(), b.path.len()), ("da0s1", 1), "still open when the list reorders");
        b.set_places(vec![other]);
        assert_eq!((b.place().unwrap().id.as_str(), b.path.len()), ("da1s1", 0));
        b.set_places(vec![]);
        assert!(b.place().is_none() && b.entries.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_picker_lists_only_its_apps_personas_folders() {
        let d = std::env::temp_dir().join(format!("scrinium-personas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["home/Documents", "home/Downloads", "personas/work/Documents", "personas/work/Downloads", "personas/side-project/Documents", "personas/Bad/Documents"] {
            std::fs::create_dir_all(d.join(f)).unwrap();
        }
        let mut all = crate::places::home_in(&d.join("home"));
        let named = crate::places::personas_in(&d.join("personas"));
        assert_eq!(named.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["persona:side-project:documents", "persona:work:documents", "persona:work:downloads"]);
        all.extend(named);
        let sealed = Place { id: "da1s1".into(), label: "stick".into(), root: d.clone(), stick: true, read_only: false, size: 0, free: 0, network: false, offline: false, seal: Seal { persona: "work".into(), ..Default::default() } };
        let plain = Place { id: "da2s1".into(), seal: Default::default(), ..sealed.clone() };
        all.extend([sealed, plain]);
        let ids = |b: &Browser| b.places.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        // The file manager spans the personas, labelled.
        let mut m = Browser::new(Mode::Manager);
        m.set_places(all.clone());
        assert_eq!(m.places.len(), 7);
        // A Personal app's picker: the person's own folders, no Work ones.
        let mut b = picker(Filter::file());
        b.set_places(all.clone());
        assert_eq!(ids(&b), ["home:documents", "home:downloads", "da2s1"]);
        // A Work app's: Work's folders, Work's stick and the neutral one.
        let mut b = picker(Filter::file());
        b.persona = "work".into();
        b.set_places(all);
        assert_eq!(ids(&b), ["persona:work:documents", "persona:work:downloads", "da1s1", "da2s1"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn show_in_files_opens_the_personas_folder_on_the_file() {
        use limen::picker::Folder;
        let d = std::env::temp_dir().join(format!("scrinium-show-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["home/Downloads", "personas/work/Downloads"] {
            std::fs::create_dir_all(d.join(f)).unwrap();
        }
        std::fs::write(d.join("home/Downloads/a.pdf"), "a").unwrap();
        std::fs::write(d.join("home/Downloads/report.pdf"), "r").unwrap();
        std::fs::write(d.join("personas/work/Downloads/report.pdf"), "w").unwrap();
        let mut all = crate::places::home_in(&d.join("home"));
        all.extend(crate::places::personas_in(&d.join("personas")));
        let mut b = Browser::new(Mode::Manager);
        b.set_places(all);
        assert_eq!(Browser::shown_place("personal", Folder::Downloads), "home:downloads");
        assert!(b.show(&Browser::shown_place("work", Folder::Downloads), "report.pdf"));
        assert_eq!(b.dir().unwrap(), d.join("personas/work/Downloads"), "Work's own Downloads");
        assert_eq!(b.selected_names(), ["report.pdf"]);
        assert!(b.show("home:downloads", "report.pdf"));
        assert_eq!((b.dir().unwrap(), b.selected_names()), (d.join("home/Downloads"), vec!["report.pdf".to_string()]));
        assert!(b.show("home:downloads", "gone.pdf"));
        assert!(b.selected.is_empty() && b.notice.as_ref().is_some_and(|n| n.text.contains("not in Downloads")));
        assert!(!b.show("persona:school:downloads", "x"), "not a place of ours");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn picker(filter: Filter) -> Browser {
        Browser::new(Mode::Picker { filter, app: "org.example.notes".into() })
    }

    #[test]
    fn a_file_picker_shows_folders_and_matching_files_and_picks_one() {
        let (d, p) = stick("pick-file");
        let mut b = picker(Filter { extensions: vec!["txt".into()], ..Filter::file() });
        b.set_places(vec![p]);
        b.enter("Docs");
        assert_eq!(names(&b), ["Old", "note.txt"], "plan.md is filtered out");
        assert!(b.pick().is_err(), "nothing selected");
        b.start_new_folder();
        assert!(b.edit.is_none(), "a picker changes nothing");
        b.press(0, Mods::default(), 0.0);
        assert!(b.pick().is_err(), "a folder is not a file");
        b.press(1, Mods::default(), 1000.0);
        b.press(0, Mods { shift: true, ..Default::default() }, 2000.0);
        assert_eq!(b.selected, [0], "no range in a single pick: shift is a plain press");
        b.press(1, Mods::default(), 3000.0);
        b.press(1, Mods::default(), 3100.0);
        assert_eq!(b.outcome, Some(Outcome::Files(vec![("note.txt".into(), d.join("Docs/note.txt"))])), "a double press picks");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn workbook_picker_routes_one_selection_without_returning_a_file_outcome() {
        let (dir, mut place) = stick("pick-workbook");
        place.read_only = true;
        let mut browser = picker(Filter { kind: Kind::Workbook, write: true, ..Filter::file() });
        browser.set_places(vec![place]);
        browser.enter("Docs");
        let index = browser.entries.iter().position(|entry| entry.name == "note.txt").unwrap();
        browser.activate(index);
        assert_eq!(browser.outcome, Some(Outcome::Workbook {
            name: "note.txt".into(),
            path: dir.join("Docs/note.txt"),
            write: false,
            activation: [0; 16],
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_folder_picker_picks_the_open_folder_or_the_selected_one() {
        let (d, p) = stick("pick-folder");
        let mut b = picker(Filter::folder());
        b.set_places(vec![p.clone()]);
        assert_eq!(names(&b), ["Docs", "Photos"], "folders only");
        assert_eq!(b.pick().unwrap(), Outcome::Folder { part: "da0s1".into(), path: "/".into(), name: "USB stick".into() });
        b.press(0, Mods::default(), 0.0);
        assert_eq!(b.pick().unwrap(), Outcome::Folder { part: "da0s1".into(), path: "/Docs".into(), name: "Docs".into() });
        b.enter("Docs");
        b.press(0, Mods::default(), 0.0);
        assert_eq!(b.pick().unwrap(), Outcome::Folder { part: "da0s1".into(), path: "/Docs/Old".into(), name: "Old".into() });
        // Not a stick: no grant to make.
        let home = Place { id: "place:0".into(), stick: false, ..p };
        let mut b = picker(Filter::folder());
        b.set_places(vec![home]);
        assert!(b.pick().is_err());
        b.cancel();
        assert_eq!(b.outcome, Some(Outcome::Cancelled));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_save_target_is_the_open_folder_or_the_selected_one() {
        let (d, p) = stick("pick-save");
        let mut b = picker(Filter::save("q4.csv", "mail: from priya@example.com, 2026-11-15"));
        b.set_places(vec![p.clone()]);
        assert_eq!(names(&b), ["Docs", "Photos", "hello.txt"], "files shown for orientation");
        assert_eq!(b.pick().unwrap(), Outcome::Save { dir: d.clone(), name: "q4.csv".into(), origin: "mail: from priya@example.com, 2026-11-15".into() });
        b.press(0, Mods::default(), 0.0);
        assert!(matches!(b.pick().unwrap(), Outcome::Save { dir, .. } if dir == d.join("Docs")));
        // A double press on a file only selects it: it isn't a place.
        b.activate(2);
        assert!(b.outcome.is_none());
        let ro = Place { read_only: true, ..p };
        let mut b = picker(Filter::save("q4.csv", ""));
        b.set_places(vec![ro]);
        assert!(b.pick().is_err(), "read-only");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_new_folder_goes_where_a_save_would() {
        let (d, p) = stick("pick-newfolder");
        let mut b = picker(Filter::new_folder("photos", "Archive: photos.zip"));
        b.set_places(vec![p.clone()]);
        assert_eq!(names(&b), ["Docs", "Photos"], "only folders: there's no file to orient by");
        assert_eq!(b.pick().unwrap(), Outcome::NewFolder { dir: d.clone(), name: "photos".into(), origin: "Archive: photos.zip".into() });
        b.press(0, Mods::default(), 0.0);
        assert!(matches!(b.pick().unwrap(), Outcome::NewFolder { dir, .. } if dir == d.join("Docs")));
        let mut b = picker(Filter::new_folder("photos", ""));
        b.set_places(vec![Place { read_only: true, ..p }]);
        assert!(b.pick().is_err(), "read-only");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_writer_cant_pick_from_a_read_only_stick() {
        let (d, mut p) = stick("pick-ro");
        p.read_only = true;
        let mut b = picker(Filter { write: true, ..Filter::file() });
        b.set_places(vec![p]);
        b.press(2, Mods::default(), 0.0);
        assert!(b.pick().is_err());
        assert!(Path::new(&d).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn quick_look_prints_html_and_images_through_the_document_viewer() {
        let printable = |name: &str, head: &[u8]| {
            let look = Look { path: name.into(), name: name.into(), size: head.len() as u64, body: Some(look_kind(name, head)) };
            look.is_printable_document()
        };
        assert!(printable("page.html", b"<!doctype html><html><p>Hello</p>"));
        assert!(printable("image.png", b"\x89PNG\r\n\x1a\n"));
        assert!(!printable("invoice.pdf", b"<!doctype html><html><p>Hello</p>"));
        assert!(!printable("script.sh", b"#!/bin/sh\necho hello"));
    }

    #[test]
    fn quick_look_shows_text_itself_and_hands_media_to_a_viewer() {
        assert!(matches!(look_kind("song.flac", b"fLaC\0\0\0\x22"), LookBody::Embed { role: "media-player", .. }));
        assert!(matches!(look_kind("page.html", b"<!DOCTYPE html><p>hi"), LookBody::Embed { role: "doc-viewer", .. }));
        assert!(matches!(look_kind("notes.txt", b"plain words\n"), LookBody::Text { .. }));
        assert!(matches!(look_kind("cat.png", b"\x89PNG\r\n\x1a\n"), LookBody::Embed { role: "doc-viewer", .. }));
        assert!(matches!(look_kind("logo.svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\">"), LookBody::Embed { role: "doc-viewer", .. }));
        assert!(matches!(look_kind("scan.tiff", b"II*\x00"), LookBody::Info { why: Some(_), .. }));
        assert!(matches!(look_kind("guide.pdf", b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n"), LookBody::Embed { role: "pdf-viewer", .. }));
        // A Web page named as a PDF: no viewer, only its text.
        let LookBody::Text { words, .. } = look_kind("invoice.pdf", b"<!DOCTYPE html><script>steal()</script>") else { panic!() };
        assert!(words.contains("PDF"), "{words}");
        // Programs never reach a viewer, whatever they are called.
        assert!(matches!(look_kind("setup.mp3", b"\x7fELF\x02\x01\x01"), LookBody::Info { .. }));
        assert!(matches!(look_kind("run.sh", b"#!/bin/sh\necho hi\n"), LookBody::Info { .. }));
        // Text is cleaned and cut.
        let (t, cut) = look_text(b"a\x1b[31mred\tb\n", false);
        assert_eq!((t.as_str(), cut), ("a[31mred\tb\n", false));
        let many = "x\n".repeat(LOOK_LINES + 5);
        let (t, cut) = look_text(many.as_bytes(), false);
        assert!(cut && t.lines().count() <= LOOK_LINES);

        let (d, p) = stick("look");
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![p]);
        let at = |b: &Browser, n: &str| b.entries.iter().position(|e| e.name == n).unwrap();
        let i = at(&b, "hello.txt");
        b.select_only(i);
        b.toggle_look();
        assert_eq!(b.want_look.take(), Some(d.join("hello.txt")));
        assert!(b.look.as_ref().unwrap().body.is_none(), "reading");
        b.looked(&d.join("hello.txt"), Ok(LookBody::Text { text: "hello".into(), words: "Plain text".into(), cut: false }));
        assert!(matches!(b.look.as_ref().unwrap().body, Some(LookBody::Text { .. })));
        // The cursor moves: the pane follows; an old answer is dropped.
        b.step(-1, false);
        let l = b.look.clone().unwrap();
        assert_eq!((l.name.as_str(), l.body), ("Photos", Some(LookBody::Info { words: "Folder".into(), why: None })), "a folder is only named");
        assert!(b.want_look.is_none());
        b.looked(&d.join("hello.txt"), Ok(LookBody::Info { words: "late".into(), why: None }));
        assert_ne!(b.look.as_ref().unwrap().body, Some(LookBody::Info { words: "late".into(), why: None }));
        // A click on another row: it follows too.
        b.press(at(&b, "hello.txt"), Mods::default(), 10_000.0);
        assert_eq!(b.look.as_ref().unwrap().name, "hello.txt", "the pane follows a click");
        assert_eq!(b.want_look.take(), Some(d.join("hello.txt")));
        // Space again closes it; a file that goes closes it too.
        b.toggle_look();
        assert!(b.look.is_none());
        b.select_only(at(&b, "hello.txt"));
        b.toggle_look();
        std::fs::remove_file(d.join("hello.txt")).unwrap();
        b.reload();
        assert!(b.look.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sealed_sticks_ask_dispensatord_only_through_their_sheets() {
        let (d, p) = stick("sealed");
        let mut b = Browser::new(Mode::Manager);
        let locked = Place { seal: Seal { locked: true, recovery: true, ..Default::default() }, ..p.clone() };
        let older = Place { id: "da1s1".into(), seal: Seal { persona: "personal".into(), locked: true, older: true, ..Default::default() }, ..p.clone() };
        let theirs = Place { id: "da2s1".into(), seal: Seal { persona: "work".into(), ..Default::default() }, ..p.clone() };
        b.set_places(vec![locked, older, theirs, p.clone()]);
        // Nothing on a Locked stick is read, nor on another persona's.
        assert!(b.entries.is_empty() && b.dir().is_none());
        b.open_place(2);
        assert!(b.entries.is_empty() && b.dir().is_none());
        b.persona = "work".into();
        b.reload();
        assert!(!b.entries.is_empty(), "its own persona's window lists it");
        b.persona = "personal".into();

        // The recovery code: only a handle from Arca's field, never text.
        b.ask_about(0);
        assert_eq!(b.stick_sheet.as_ref().map(|s| s.ask.clone()), Some(StickAsk::Locked));
        b.ask_recovery();
        b.confirm_stick(None);
        assert!(b.want_media.is_none());
        // The press waits for the field's handle; none comes: nothing typed.
        let t = b.stick_sheet.as_ref().unwrap().armed.unwrap();
        assert!(!b.stick_tick(t));
        assert!(b.stick_tick(t + crate::connect::ARMED_WAIT));
        assert!(b.stick_sheet.as_ref().unwrap().error.is_some());
        // One that comes in time completes the press.
        b.confirm_stick(None);
        b.code_handle([4; 16]);
        assert!(matches!(b.want_media.take(), Some(MediaAsk::Adopt { handle: [4, ..], .. })));
        b.media_done(Err("x".into()));
        b.toggle_keep();
        b.confirm_stick(Some([5; 16]));
        assert_eq!(b.want_media.take(), Some(MediaAsk::Adopt { part: "da0s1".into(), persona: "personal".into(), keep: false, handle: [5; 16] }));
        b.close_stick_sheet();
        assert!(b.stick_sheet.is_some(), "not while dispensatord is asked");
        b.media_done(Err("that isn't this stick's recovery code".into()));
        assert_eq!(b.stick_sheet.as_ref().unwrap().error.as_deref(), Some("that isn't this stick's recovery code"));
        b.confirm_stick(Some([6; 16]));
        b.media_done(Ok("da0s1 opened for personal".into()));
        assert!(b.stick_sheet.is_none());
        assert_eq!(b.notice.as_ref().map(|n| n.text.as_str()), Some("USB stick is open"));
        b.ask_about(0);
        b.ask_recovery();
        b.confirm_stick(Some([7; 16]));
        b.media_done(Ok("da0s1 opened for personal; named Holiday".into()));
        assert_eq!(b.notice.as_ref().map(|n| n.text.as_str()), Some("Holiday is open"));

        // An older copy: open read-only, then make it current.
        b.ask_about(1);
        b.confirm_stick(None);
        assert_eq!(b.want_media.take(), Some(MediaAsk::OpenOlder("da1s1".into())));
        b.media_done(Ok(String::new()));
        let opened = Place { id: "da1s1".into(), read_only: true, seal: Seal { persona: "personal".into(), older: true, ..Default::default() }, ..p.clone() };
        b.set_places(vec![opened]);
        b.ask_about(0);
        b.confirm_stick(None);
        assert_eq!(b.want_media.take(), Some(MediaAsk::MakeCurrent("da1s1".into())));

        b.media_done(Ok(String::new()));

        // Forget its key: only an open stick of this window's persona.
        let mine = Place { id: "da2s1".into(), label: "Holiday".into(), seal: Seal { persona: "personal".into(), recovery: true, ..Default::default() }, ..p.clone() };
        let work = Place { id: "da3s1".into(), seal: Seal { persona: "work".into(), ..Default::default() }, ..p.clone() };
        let locked = Place { id: "da4s1".into(), seal: Seal { persona: "personal".into(), locked: true, ..Default::default() }, ..p.clone() };
        b.set_places(vec![mine, work, locked, p.clone()]);
        for i in 1..4 {
            b.ask_forget(i);
            assert!(b.stick_sheet.is_none(), "not for place {i}");
        }
        b.ask_forget(0);
        assert_eq!(b.stick_sheet.as_ref().map(|s| s.ask.clone()), Some(StickAsk::Forget { recovery: true }));
        b.confirm_stick(None);
        assert_eq!(b.want_media.take(), Some(MediaAsk::Forget("da2s1".into())));
        b.media_done(Ok("da2s1's key is forgotten".into()));
        assert_eq!(b.notice.as_ref().map(|n| n.text.as_str()), Some("This machine forgot the key of Holiday: only its recovery code opens it now"));

        // Its recovery code can be removed, while it's open writable.
        let mine = Place { id: "da2s1".into(), label: "Holiday".into(), seal: Seal { persona: "personal".into(), recovery: true, ..Default::default() }, ..p.clone() };
        let ro = Place { id: "da3s1".into(), read_only: true, ..mine.clone() };
        let none = Place { id: "da4s1".into(), seal: Seal { persona: "personal".into(), ..Default::default() }, ..p.clone() };
        b.set_places(vec![mine, ro, none]);
        b.ask_remove_code(1);
        b.ask_remove_code(2);
        assert!(b.stick_sheet.is_none());
        b.ask_remove_code(0);
        b.confirm_stick(None);
        assert_eq!(b.want_media.take(), Some(MediaAsk::RemoveCode("da2s1".into())));
        b.media_done(Ok(String::new()));
        assert_eq!(b.notice.as_ref().map(|n| n.text.as_str()), Some("Holiday no longer has a recovery code"));

        // Format: this window's persona; a recovery code by default only for Personal.
        let older = Place { id: "da1s1".into(), read_only: true, seal: Seal { persona: "personal".into(), older: true, ..Default::default() }, ..p.clone() };
        b.set_places(vec![older]);
        b.ask_format(0);
        assert_eq!(b.format_words(), "Encrypt this stick");
        b.confirm_stick(None);
        assert_eq!(b.want_media.take(), Some(MediaAsk::Format(atrium_media::Format { part: "da1s1".into(), persona: "personal".into(), label: "USB stick".into(), recovery: true, backup: false })));
        b.media_done(Ok("da1s1 is now personal's sealed stick; recovery code AAAAA-BBBBB".into()));
        assert_eq!(b.stick_sheet.as_ref().map(|s| s.ask.clone()), Some(StickAsk::Code { code: "AAAAA-BBBBB".into() }));
        b.confirm_stick(None);
        assert!(b.stick_sheet.is_none() && b.want_media.is_none(), "the code's sheet only closes");
        b.persona = "work".into();
        assert_eq!(b.format_words(), "Make this a Work stick");
        b.ask_format(0);
        assert_eq!(b.stick_sheet.as_ref().map(|s| s.ask.clone()), Some(StickAsk::Format { persona: "work".into(), recovery: false }));

        // A picker offers none of it.
        let mut pk = picker(Filter { kind: Kind::Folder, ..Filter::file() });
        pk.set_places(vec![Place { seal: Seal { locked: true, recovery: true, ..Default::default() }, ..p.clone() }]);
        pk.ask_format(0);
        pk.ask_about(0);
        assert!(pk.stick_sheet.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
