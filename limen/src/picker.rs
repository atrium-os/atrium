//! The `picker` role (limen.md §2.3, scrinium.md §4): the system's file
//! picker, drawn by Scrinium in a slot of the app's window. The app says
//! what it wants; the user picks in Scrinium's window, which the app can't
//! draw over or read; only what was picked reaches the app.
//!
//! - A **file** comes as an open descriptor with [`ToParent::File`]
//!   (`EMIT_FD`, checked and narrowed by limend): the app never learns
//!   where the file is, and gets no other file of the folder.
//! - A **folder** is mounted into the app's jail by dispensatord (a grant,
//!   device-assignment.md §4.8); [`ToParent::Folder`] says where. It lasts
//!   until the app's jail goes, the stick is ejected or unplugged, or the
//!   session locks.
//!
//! - A **save target** ([`Kind::Save`]): the user picks a folder; the
//!   picker makes a new file there named as the app asked (never over
//!   another: "q4 (2).csv"), records where it came from in its
//!   `atrium.origin` attribute, and hands it over open for writing, like a
//!   picked file. The app learns its name, never its folder.
//!
//! - A **new folder** ([`Kind::NewFolder`]): as a save target, but the
//!   picker makes an empty folder (numbered when the name is taken) and
//!   says [`ToParent::Filling`]. The folder stays the picker's: the app
//!   runs as its own uid, which may not write in the person's folders, so
//!   it asks the picker to make each folder and file inside
//!   ([`ToChild::Fill`], one step at a time) and only writes the bytes of
//!   the empty part files it is handed. Everything made is the person's,
//!   as a Save is (Archive's Extract, archive.md §16). [`ToChild::Finish`]
//!   ends it.
//!
//! The embed ends after [`ToParent::Done`] or [`ToParent::Cancelled`]: one
//! pick per embed.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// One file, or several with `multiple`.
    File,
    /// One folder.
    Folder,
    /// A new file in a folder the user picks (mail.md §8.2's Save).
    Save,
    /// Open a single workbook directly in a fresh Sheets jail.
    Workbook,
    /// A new, empty folder in a folder the user picks, handed over open.
    NewFolder,
}

/// What the app asks for. A hint about what to show, never a scope: the
/// app can't name a place or a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub kind: Kind,
    /// File name extensions to show, lower case, no dot (`["txt", "md"]`);
    /// empty shows every file. At most [`MAX_EXTENSIONS`], each at most
    /// [`MAX_EXTENSION`] bytes.
    pub extensions: Vec<String>,
    pub multiple: bool,
    /// The app wants to change what it gets: files open read-write, a
    /// folder mounted read-write. The picker says so on its button.
    pub write: bool,
    /// The picker's heading ("Open a document"); empty: the picker's own.
    /// At most [`MAX_TITLE`] bytes, no control characters.
    pub title: String,
    /// For [`Kind::Save`]: the new file's name (no folder), at most
    /// [`MAX_NAME`] bytes; empty otherwise.
    pub name: String,
    /// For [`Kind::Save`]: where it came from, written to the file's
    /// `atrium.origin` ("mail: from priya@example.com, 2026-11-15"); at
    /// most [`MAX_ORIGIN`] bytes. Empty otherwise.
    pub origin: String,
}

pub const MAX_ORIGIN: usize = 200;

pub const MAX_EXTENSIONS: usize = 16;
pub const MAX_EXTENSION: usize = 16;
pub const MAX_TITLE: usize = 80;
/// The most files one pick hands over.
pub const MAX_FILES: usize = 64;
pub const MAX_NAME: usize = 255;

impl Filter {
    pub fn file() -> Self {
        Self { kind: Kind::File, extensions: Vec::new(), multiple: false, write: false, title: String::new(), name: String::new(), origin: String::new() }
    }

    /// Save `name` in a folder the user picks; `origin` says where it came from.
    pub fn save(name: &str, origin: &str) -> Self {
        Self { kind: Kind::Save, write: true, name: name.into(), origin: origin.into(), ..Self::file() }
    }

    /// Make a new folder named `name` in a folder the user picks.
    pub fn new_folder(name: &str, origin: &str) -> Self {
        Self { kind: Kind::NewFolder, ..Self::save(name, origin) }
    }

    pub fn folder() -> Self {
        Self { kind: Kind::Folder, ..Self::file() }
    }

    fn sane(&self) -> bool {
        self.extensions.len() <= MAX_EXTENSIONS
            && self.extensions.iter().all(|e| !e.is_empty() && e.len() <= MAX_EXTENSION && e.chars().all(|c| c.is_ascii_alphanumeric()))
            && self.title.len() <= MAX_TITLE
            && !self.title.chars().any(char::is_control)
            && !(matches!(self.kind, Kind::Folder | Kind::Workbook) && self.multiple)
            && match self.kind {
                Kind::Save | Kind::NewFolder => {
                    !self.multiple
                        && (self.kind == Kind::Save || self.extensions.is_empty())
                        && !self.name.is_empty()
                        && self.name.len() <= MAX_NAME
                        && !self.name.contains(['/', '\0'])
                        && self.name != "."
                        && self.name != ".."
                        && !self.name.chars().any(char::is_control)
                        && self.origin.len() <= MAX_ORIGIN
                        && !self.origin.chars().any(char::is_control)
                }
                _ => self.name.is_empty() && self.origin.is_empty(),
            }
    }

    /// Whether a file named `name` is shown.
    pub fn shows(&self, name: &str) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => self.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)),
            _ => false,
        }
    }
}

/// Parent to child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToChild {
    /// Show the picker. Sent once, first; a second is ignored.
    Open(Filter),
    /// Replace one previously granted workbook with the attached sealed snapshot.
    Commit([u8; 16]),
    /// Show retained versions of a workbook already granted to Sheets.
    BrowseVersions([u8; 16]),
    /// Show the Sheets launcher’s saved workbook bookmarks.
    RecentWorkbooks,
    /// Open one read-only file only if the broker delivered this parent persona.
    /// An older picker cannot interpret the request or expose its default place.
    OpenInPersona { filter: Filter, persona: String },
    /// Show the person the file `name` in their `folder`, in the asking
    /// app's persona, in a Files window of its own (navigator-ui.md §15.3,
    /// scrinium.md §4.5): "Show in Files". `press` is the person's press on
    /// the app's button, which Files spends (through limend) before it
    /// opens or moves a window. Nothing comes back but `Done { files: 0 }`
    /// once the window is asked for, or `Failed`: the app learns neither the
    /// folder's contents nor whether the file is there.
    Show { folder: Folder, name: String, press: [u8; 16] },
    /// One step of filling the new folder, once the picker said
    /// [`ToParent::Filling`]: answered by [`ToParent::Filled`] (with the
    /// part file's descriptor for [`Fill::Part`]) or
    /// [`ToParent::FillRefused`], both naming `id`. One step at a time.
    Fill { id: u32, step: Fill },
    /// The filling is over: parts not placed are removed, and the picker
    /// answers `Done`.
    Finish,
    /// As [`ToChild::Show`], for the file `name` in the folder `at` (part
    /// by part, each a [`fill_name`], at most [`MAX_FILL_DEPTH`]) below
    /// the person's `folder`. Files walks it one level at a time and never
    /// follows a link.
    ShowAt { folder: Folder, at: Vec<String>, name: String, press: [u8; 16] },
    /// Ask the person, in a sheet of Files' own, whether to delete the file
    /// `name` in `at` below their `folder` (photos.md §13). Files resolves
    /// it itself (beneath the folder, no link followed, a plain file only)
    /// and shows what it found, never the app's words; it deletes only on
    /// the person's press in that sheet, and only the file it showed.
    /// `Done { files: 0 }` once deleted, `Cancelled`, or `Failed`.
    Remove { folder: Folder, at: Vec<String>, name: String },
}

/// Whether `at` and `name` are a path [`ToChild::ShowAt`] and
/// [`ToChild::Remove`] take.
pub fn below_folder(at: &[String], name: &str) -> bool {
    at.len() < MAX_FILL_DEPTH && at.iter().all(|p| fill_name(p)) && fill_name(name)
}

/// What the app asks the picker to make in the new folder. `at` is the
/// folder's path inside the new folder, part by part (empty: the new
/// folder itself), at most [`MAX_FILL_DEPTH`] parts, each a
/// [`plain_name`]. The picker walks it one level at a time and never
/// follows a link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fill {
    /// Make the folder `name` in `at`. Refused with `taken` if the name is.
    Folder { at: Vec<String>, name: String },
    /// Make the empty, hidden part file `part` ([`is_part_name`]) in `at`
    /// and hand it over to write; `exec`: a program (0770, else 0660).
    Part { at: Vec<String>, part: String, exec: bool },
    /// Give the finished part `part` the name `name`, never replacing
    /// anything (refused with `taken` if the name is), and remove the part.
    Place { at: Vec<String>, part: String, name: String },
    /// Remove the unfinished part `part`.
    Discard { at: Vec<String>, part: String },
}

/// A character that changes how a name reads without being seen: Unicode
/// format characters (Cf: bidi overrides and isolates, zero-width marks,
/// the soft hyphen, tags) and the line and paragraph separators. A name
/// with one could show `invoice\u{202E}fdp.exe` as `invoiceexe.pdf` in the
/// person's folder (review AF-L1).
pub fn is_format_char(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}' | '\u{0890}'..='\u{0891}'
        | '\u{08E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}'
        | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// A name a [`Fill`] may make: a [`plain_name`] with no [`is_format_char`].
pub fn fill_name(name: &str) -> bool {
    plain_name(name) && !name.chars().any(is_format_char)
}

/// How deep a [`Fill`] may reach under the new folder.
pub const MAX_FILL_DEPTH: usize = 64;

/// A part file's name, as [`Fill::Part`] makes and [`Fill::Place`] and
/// [`Fill::Discard`] take: hidden, with `.part-` in it. A placed name may
/// not look like one.
pub fn is_part_name(name: &str) -> bool {
    fill_name(name) && name.starts_with('.') && name.contains(".part-")
}

impl Fill {
    fn sane(&self) -> bool {
        let at = match self {
            Fill::Folder { at, .. } | Fill::Part { at, .. } | Fill::Place { at, .. } | Fill::Discard { at, .. } => at,
        };
        at.len() < MAX_FILL_DEPTH
            && at.iter().all(|p| fill_name(p))
            && match self {
                Fill::Folder { name, .. } => fill_name(name) && !is_part_name(name),
                Fill::Part { part, .. } | Fill::Discard { part, .. } => is_part_name(part),
                Fill::Place { part, name, .. } => is_part_name(part) && fill_name(name) && !is_part_name(name),
            }
    }
}

/// One of the person's own folders, by name: the app never names a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Folder {
    Documents,
    Downloads,
    Pictures,
    Music,
    Videos,
}

impl Folder {
    /// Its name as the person sees it, which is also its folder's.
    pub fn label(self) -> &'static str {
        match self {
            Folder::Documents => "Documents",
            Folder::Downloads => "Downloads",
            Folder::Pictures => "Pictures",
            Folder::Music => "Music",
            Folder::Videos => "Videos",
        }
    }
}

/// A file's own name as [`ToChild::Show`] takes it: no folder, nothing a
/// path walk could use, no control characters, at most [`MAX_NAME`] bytes.
pub fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && clean(name, MAX_NAME)
}

impl ToChild {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("encodes")
    }

    /// Decode the parent's message, refusing anything out of shape.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let m: Self = postcard::from_bytes(b).ok()?;
        match &m {
            Self::Open(f) if !f.sane() => None,
            Self::OpenInPersona { filter, persona } if !filter.sane() || filter.kind != Kind::File
                || filter.write || filter.multiple || (persona != "personal" && !portcullis_peer::valid_person_persona(persona)) => None,
            Self::Show { name, .. } if !plain_name(name) => None,
            Self::ShowAt { at, name, .. } | Self::Remove { at, name, .. } if !below_folder(at, name) => None,
            Self::Fill { step, .. } if !step.sane() => None,
            _ => Some(m),
        }
    }
}

/// Child to parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToParent {
    /// One picked file; its descriptor comes with this message. `name` is
    /// the file's own name (no folder), for the app's title bar.
    File { name: String, size: u64, write: bool },
    /// The picked folder, mounted in the app's jail at `at` (`/media/da0s1`).
    Folder { at: String, name: String, read_only: bool },
    /// The pick is complete: `files` descriptors came before it.
    Done { files: u32 },
    Cancelled,
    /// The pick could not be handed over (the stick went, a grant failed).
    Failed { why: String },
    Published { name: String, size: u64, commit: [u8; 16] },
    Committed,
    /// No longer sent: the new folder stays the picker's ([`ToParent::Filling`]).
    /// Kept so later variants keep their wire numbers; limend refuses it.
    NewFolder { name: String },
    /// The new folder ([`Kind::NewFolder`]) is made, named `name` as made
    /// ("photos 2"), with `free` bytes free on its disk of `size` bytes:
    /// ask for what goes in it with [`ToChild::Fill`].
    Filling { name: String, free: u64, size: u64 },
    /// Step `id` is done; for [`Fill::Part`], the part file's descriptor
    /// (empty, open to write) comes with it.
    Filled { id: u32 },
    /// Step `id` was refused; `taken`: the name is already there.
    FillRefused { id: u32, why: String, taken: bool },
}

pub const MAX_WHY: usize = 200;

fn clean(s: &str, max: usize) -> bool {
    s.len() <= max && !s.chars().any(char::is_control)
}

impl ToParent {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("encodes")
    }

    /// Decode the picker's message, refusing anything out of shape.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let m: Self = postcard::from_bytes(b).ok()?;
        let ok = match &m {
            ToParent::Committed => true,
            ToParent::File { name, .. } | ToParent::Published { name, .. } | ToParent::NewFolder { name } | ToParent::Filling { name, .. } => !name.is_empty() && clean(name, MAX_NAME) && !name.contains('/'),
            ToParent::Filled { .. } => true,
            ToParent::FillRefused { why, .. } => clean(why, MAX_WHY),
            ToParent::Folder { at, name, .. } => at.starts_with("/media/") && clean(at, 64) && !at.split('/').any(|c| c == "..") && clean(name, MAX_NAME),
            ToParent::Done { files } => (*files as usize) <= MAX_FILES,
            ToParent::Cancelled => true,
            ToParent::Failed { why } => clean(why, MAX_WHY),
        };
        ok.then_some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_round_trip_and_odd_ones_are_refused() {
        let f = Filter { extensions: vec!["txt".into(), "md".into()], multiple: true, title: "Open notes".into(), ..Filter::file() };
        let m = ToChild::Open(f.clone());
        assert_eq!(ToChild::decode(&m.encode()), Some(m));
        let m = ToChild::Open(Filter::save("q4.csv", "mail: from priya@example.com, 2026-11-15"));
        assert_eq!(ToChild::decode(&m.encode()), Some(m));
        let m = ToChild::Open(Filter::new_folder("photos", "Archive: photos.zip"));
        assert_eq!(ToChild::decode(&m.encode()), Some(m));
        for bad in ["", "..", "a/b", "x\n"] {
            assert_eq!(ToChild::decode(&ToChild::Open(Filter::new_folder(bad, "")).encode()), None, "{bad:?}");
        }
        let odd = Filter { extensions: vec!["zip".into()], ..Filter::new_folder("p", "") };
        assert_eq!(ToChild::decode(&ToChild::Open(odd).encode()), None, "a folder shows no file kinds");
        let m = ToParent::Filling { name: "photos 2".into(), free: 9, size: 90 };
        assert_eq!(ToParent::decode(&m.encode()), Some(m));
        assert_eq!(ToParent::decode(&ToParent::Filling { name: "a/b".into(), free: 9, size: 90 }.encode()), None);
        for bad in [
            Filter { extensions: vec!["t.xt".into()], ..Filter::file() },
            Filter { extensions: vec!["".into()], ..Filter::file() },
            Filter { extensions: vec!["x".into(); MAX_EXTENSIONS + 1], ..Filter::file() },
            Filter { title: "a\u{1b}[2J".into(), ..Filter::file() },
            Filter { multiple: true, ..Filter::folder() },
            Filter { kind: Kind::Workbook, multiple: true, ..Filter::file() },
            Filter::save("../x", ""),
            Filter::save("", ""),
            Filter::save("a\nb", ""),
            Filter::save("ok.txt", "mail\u{7}"),
            Filter { name: "x".into(), ..Filter::file() },
        ] {
            assert_eq!(ToChild::decode(&ToChild::Open(bad.clone()).encode()), None, "{bad:?}");
        }
    }

    #[test]
    fn what_a_filter_shows() {
        let f = Filter { extensions: vec!["txt".into()], ..Filter::file() };
        assert!(f.shows("a.txt") && f.shows("B.TXT"));
        assert!(!f.shows("a.md") && !f.shows(".txt") && !f.shows("txt"));
        assert!(Filter::file().shows("anything"));
    }

    #[test]
    fn picks_round_trip_and_odd_ones_are_refused() {
        for m in [
            ToParent::File { name: "notes.txt".into(), size: 12, write: false },
            ToParent::Folder { at: "/media/da0s1".into(), name: "Photos".into(), read_only: true },
            ToParent::Done { files: 2 },
            ToParent::Cancelled,
            ToParent::Failed { why: "the stick went".into() },
        ] {
            assert_eq!(ToParent::decode(&m.encode()), Some(m));
        }
        for bad in [
            ToParent::File { name: "a/b".into(), size: 1, write: false },
            ToParent::File { name: "".into(), size: 1, write: false },
            ToParent::Folder { at: "/etc".into(), name: "x".into(), read_only: true },
            ToParent::Folder { at: "/media/../etc".into(), name: "x".into(), read_only: true },
            ToParent::Done { files: MAX_FILES as u32 + 1 },
            ToParent::Failed { why: "\u{7}".into() },
        ] {
            assert_eq!(ToParent::decode(&bad.encode()), None, "{bad:?}");
        }
    }
}

#[cfg(test)]
mod show_tests {
    use super::*;

    #[test]
    fn show_at_and_remove_take_a_path_of_plain_names_below_a_folder() {
        let ok = ToChild::Remove { folder: Folder::Pictures, at: vec!["2024".into(), "July".into()], name: "a.jpg".into() };
        assert_eq!(ToChild::decode(&ok.encode()), Some(ok));
        let show = ToChild::ShowAt { folder: Folder::Pictures, at: vec![], name: "a.jpg".into(), press: [1; 16] };
        assert_eq!(ToChild::decode(&show.encode()), Some(show));
        for (at, name) in [(vec![".."], "a.jpg"), (vec!["a/b"], "a.jpg"), (vec!["x"], ".."), (vec!["x"], ""), (vec!["x"], "a\u{202e}gpj.exe"), (vec![""], "a.jpg")] {
            let m = ToChild::Remove { folder: Folder::Pictures, at: at.iter().map(|s| s.to_string()).collect(), name: name.into() };
            assert_eq!(ToChild::decode(&m.encode()), None, "{at:?} {name:?}");
        }
        let deep = ToChild::Remove { folder: Folder::Pictures, at: vec!["d".into(); MAX_FILL_DEPTH], name: "a.jpg".into() };
        assert_eq!(ToChild::decode(&deep.encode()), None);
    }

    #[test]
    fn show_takes_a_plain_name_in_one_of_the_persons_folders() {
        let m = ToChild::Show { folder: Folder::Downloads, name: "report (2).pdf".into(), press: [3; 16] };
        assert_eq!(ToChild::decode(&m.encode()), Some(m));
        for bad in ["", ".", "..", "../etc/passwd", "a/b", "a\u{0}b", "a\nb", &"x".repeat(MAX_NAME + 1)] {
            let m = ToChild::Show { folder: Folder::Downloads, name: bad.into(), press: [3; 16] };
            assert_eq!(ToChild::decode(&m.encode()), None, "{bad:?}");
        }
        assert_eq!(Folder::Downloads.label(), "Downloads");
    }
}

#[cfg(test)]
mod scoped_open_tests {
    use super::*;

    #[test]
    fn scoped_open_only_accepts_one_read_only_file_and_a_person_persona() {
        for (persona, filter, allowed) in [
            ("work", Filter::file(), true),
            ("personal", Filter::file(), true),
            ("../work", Filter::file(), false),
            ("work", Filter::folder(), false),
            ("work", Filter { write: true, ..Filter::file() }, false),
            ("work", Filter { multiple: true, ..Filter::file() }, false),
        ] {
            let msg = ToChild::OpenInPersona { persona: persona.into(), filter };
            assert_eq!(ToChild::decode(&msg.encode()).is_some(), allowed);
        }
    }
}

#[cfg(test)]
mod fill_tests {
    use super::*;

    fn ok(step: Fill) -> bool {
        ToChild::decode(&ToChild::Fill { id: 1, step }.encode()).is_some()
    }

    #[test]
    fn fill_steps_name_plain_parts_and_parts_look_like_parts() {
        let at = || vec!["docs".to_string(), "2024".to_string()];
        assert!(ok(Fill::Folder { at: at(), name: "notes".into() }));
        assert!(ok(Fill::Part { at: Vec::new(), part: ".a.txt.part-00ff".into(), exec: false }));
        assert!(ok(Fill::Place { at: at(), part: ".a.txt.part-00ff".into(), name: ".bashrc".into() }));
        assert!(ok(Fill::Discard { at: at(), part: ".a.part-1".into() }));
        // Nothing that walks out, no part that isn't one, no name that is one.
        assert!(!ok(Fill::Folder { at: vec!["..".into()], name: "x".into() }));
        assert!(!ok(Fill::Folder { at: vec!["a/b".into()], name: "x".into() }));
        assert!(!ok(Fill::Folder { at: Vec::new(), name: "".into() }));
        assert!(!ok(Fill::Folder { at: Vec::new(), name: ".x.part-1".into() }));
        assert!(!ok(Fill::Part { at: Vec::new(), part: "a.txt".into(), exec: false }));
        assert!(!ok(Fill::Part { at: Vec::new(), part: "../.a.part-1".into(), exec: false }));
        assert!(!ok(Fill::Place { at: Vec::new(), part: "victim.txt".into(), name: "b".into() }));
        assert!(!ok(Fill::Place { at: Vec::new(), part: ".a.part-1".into(), name: ".b.part-2".into() }));
        assert!(!ok(Fill::Discard { at: Vec::new(), part: "victim.txt".into() }));
        assert!(!ok(Fill::Folder { at: vec!["a".into(); MAX_FILL_DEPTH], name: "x".into() }));
        assert!(ok(Fill::Folder { at: vec!["a".into(); MAX_FILL_DEPTH - 1], name: "x".into() }));
        for m in [ToParent::Filled { id: 3 }, ToParent::FillRefused { id: 3, why: "taken".into(), taken: true }] {
            assert_eq!(ToParent::decode(&m.encode()), Some(m));
        }
        assert_eq!(ToParent::decode(&ToParent::FillRefused { id: 3, why: "\u{7}".into(), taken: false }.encode()), None);
        assert!(ToChild::decode(&ToChild::Finish.encode()).is_some());
        // Nothing that reads otherwise than it is (review AF-L1).
        for odd in ["invoice\u{202E}fdp.exe", "a\u{2066}b", "a\u{200B}b", "soft\u{00AD}hyphen", "a\u{2028}b", "a\u{FEFF}"] {
            assert!(!ok(Fill::Place { at: Vec::new(), part: ".a.part-1".into(), name: odd.into() }), "{odd:?}");
            assert!(!ok(Fill::Folder { at: vec![odd.into()], name: "x".into() }), "{odd:?}");
            assert!(!ok(Fill::Folder { at: Vec::new(), name: odd.into() }), "{odd:?}");
        }
        assert!(ok(Fill::Place { at: Vec::new(), part: ".a.part-1".into(), name: "Jürgen – notes 東京.txt".into() }));
    }
}
