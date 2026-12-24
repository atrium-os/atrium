//! horreumd's wire (backup.md §13.4, §13.7): one bounded request and one
//! reply per connection, an Aqueduct envelope (`CLASS_BACKUP`) around JSON.
//! Who may ask what is decided here, from the caller's class, so the rule
//! is host-tested apart from the daemon.

use aqueduct::{classes::CLASS_BACKUP, envelope, flag, Header};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub const OP_V1: u16 = 1;
/// A request: no list or text in it is long.
pub const MAX_REQUEST: usize = 4 << 10;
/// A reply: up to 4096 versions of one persona, or every disk's status.
pub const MAX_REPLY: usize = 1 << 20;
/// The shortest time between two copies of one persona asked by NOW.
pub const NOW_SPACING_NS: u64 = 10 * 60 * 1_000_000_000;

/// A disk, by its volume uuid in hex (32 digits).
pub type Disk = String;
/// A persona: None is Personal.
pub type Persona = Option<String>;
/// One of a persona's folders (its app data, its files), by its quota
/// domain's id on the volume it was copied from; each has its own
/// versions. Never 0.
pub type Folder = u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    Status,
    List { disk: Disk, persona: Persona, folder: Folder },
    Now { persona: Persona },
    /// Curia only; horreumd then has the person confirm on Sigillum's
    /// sheet, in words naming the folder and the version (B2-H1).
    Retire { disk: Disk, persona: Persona, folder: Folder, generation: u64 },
    /// Scrinium only, with the new folder's CAP_FSTAT descriptor as the
    /// message's one descriptor and `into` the name Files gave it, and
    /// confirmed on Sigillum's sheet as RETIRE is, the sheet naming where
    /// it goes (B2-H1, HD-L2).
    Restore { disk: Disk, persona: Persona, folder: Folder, generation: u64, into: String },
    /// Curia only (backup.md §15.10): a persona restored from a backup
    /// disk gets its files back from `disk`, each waiting folder the newest
    /// version of the old folder of its name, confirmed on Sigillum's sheet
    /// naming the persona, the disk, the time and the folders.
    RestoreHome { disk: Disk, persona: Persona },
    /// Curia only, no sheet (nothing is lost: the disk keeps its copies):
    /// "Start fresh", the restored persona's folders stay as they are.
    StartFresh { persona: Persona },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub generation: u64,
    pub time_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderStatus {
    pub folder: Folder,
    /// What the person calls it (from where it is), if known here.
    pub name: Option<String>,
    pub newest: Option<Version>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaStatus {
    pub persona: Persona,
    /// Whether the disk backs this persona up: None until its first copy
    /// asked the disk (and again after NOW, until the copy asks).
    pub adopted: Option<bool>,
    pub folders: Vec<FolderStatus>,
    /// The last copy's failure, in words.
    pub error: Option<String>,
    /// When the next copy is due (Unix ns), if one is.
    pub next_ns: Option<u64>,
    /// The persona came from a backup disk and its files aren't back yet
    /// (§15.10): Settings offers "Bring back" and "Start fresh".
    #[serde(default)]
    pub restore_pending: bool,
    /// While pending: the folders this disk can bring back, each the old
    /// folder of a waiting folder's name, with its newest version.
    #[serde(default)]
    pub restorable: Vec<FolderStatus>,
    /// While pending: the names of old folders with no folder of that name
    /// here, which stay on the disk (restore them from Files).
    #[serde(default)]
    pub left: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskStatus {
    pub disk: Disk,
    /// dispensatord's name for the disk (for BACKUP_ADOPT and Eject).
    pub part: String,
    /// An older copy, kept for restore: nothing is copied to it.
    pub read_only: bool,
    pub bytes: u64,
    pub free: u64,
    pub personas: Vec<PersonaStatus>,
    /// Why the person's passwords and keys weren't copied to this disk at
    /// the last copy (backup.md §15.13), if they weren't.
    #[serde(default)]
    pub passwords: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Reply {
    Status(Vec<DiskStatus>),
    Versions(Vec<Version>),
    /// NOW: queued, or the time it will run (spacing).
    Queued { at_ns: u64 },
    Done,
    /// A restore: records written.
    Restored { inodes: u64 },
    /// RESTOREHOME: the folders brought back, and those not, each with why.
    HomeRestored { restored: Vec<String>, skipped: Vec<String> },
    Refused(String),
    Failed(String),
}

/// Who is asking, as horreumd tells from the peer's uid and the launch
/// registry. Only the login uid and system components are not personas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// The person's own login uid (their session).
    Login,
    /// Curia (settings), system-installed.
    Curia,
    /// Scrinium (Files), system-installed.
    Scrinium,
    /// An app instance or console of one persona.
    Persona(Persona),
    /// A workspace, another person, anything else.
    Other,
}

/// Which personas a caller's answer may show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    All,
    Only(Persona),
}

impl Scope {
    pub fn shows(&self, p: &Persona) -> bool {
        match self {
            Scope::All => true,
            Scope::Only(q) => q == p,
        }
    }
}

/// A persona name the wire accepts: Personal (None) or a valid persona.
pub fn persona_ok(p: &Persona) -> bool {
    p.as_deref().is_none_or(portcullis_peer::valid_persona)
}

/// A disk name: 32 lowercase hex digits.
pub fn disk_ok(d: &str) -> bool {
    d.len() == 32 && d.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The 16 bytes a disk name stands for.
pub fn disk_uuid(d: &str) -> Option<[u8; 16]> {
    if !disk_ok(d) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(d.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Whether `caller` may make `req`, and what its answer may show. The
/// login uid sees every persona because no app code runs as it; horreumd
/// refuses a login uid the launch registry also lists as an instance or a
/// workspace, so that stays true. A
/// refusal is the words to answer with. Fields are checked here too, so
/// the daemon only ever sees well-formed names.
pub fn allowed(caller: &Caller, req: &Request) -> Result<Scope, String> {
    let scope = match caller {
        Caller::Login | Caller::Curia => Scope::All,
        Caller::Scrinium => Scope::All,
        Caller::Persona(p) => Scope::Only(p.clone()),
        Caller::Other => return Err("backups answer only the person and their personas".into()),
    };
    let names = |disk: Option<(&str, Folder)>, persona: &Persona| -> Result<(), String> {
        if disk.is_some_and(|(d, f)| !disk_ok(d) || f == 0) {
            return Err("not a disk and folder".into());
        }
        if !persona_ok(persona) {
            return Err("not a persona".into());
        }
        if !scope.shows(persona) {
            return Err("another persona's backups".into());
        }
        Ok(())
    };
    match req {
        Request::Status => {}
        Request::List { disk, persona, folder } => names(Some((disk, *folder)), persona)?,
        Request::Now { persona } => names(None, persona)?,
        Request::Retire { disk, persona, folder, .. } => {
            if *caller != Caller::Curia {
                return Err("a version is retired only from Settings".into());
            }
            names(Some((disk, *folder)), persona)?;
        }
        Request::RestoreHome { disk, persona } => {
            if *caller != Caller::Curia {
                return Err("files come back only from Settings".into());
            }
            if !disk_ok(disk) {
                return Err("not a disk".into());
            }
            names(None, persona)?;
        }
        Request::StartFresh { persona } => {
            if *caller != Caller::Curia {
                return Err("only Settings starts fresh".into());
            }
            names(None, persona)?;
        }
        Request::Restore { disk, persona, folder, into, .. } => {
            // B2-H1: the folder comes from Scrinium, never an app.
            if *caller != Caller::Scrinium {
                return Err("a restore is started only from Files".into());
            }
            names(Some((disk, *folder)), persona)?;
            if !into_ok(into) {
                return Err("not a folder name".into());
            }
        }
    }
    Ok(scope)
}

/// The new folder's name as the sheet shows it: words of at most 64
/// bytes, no controls and no direction marks (Sigillum refuses the same).
pub fn into_ok(s: &str) -> bool {
    let bidi = |c: char| matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    !s.is_empty() && s.len() <= 64 && !s.chars().any(|c| c.is_control() || bidi(c))
}

/// Whether a request carries the message's descriptor (only RESTORE).
pub fn takes_descriptor(req: &Request) -> bool {
    matches!(req, Request::Restore { .. })
}

/// One frame: the envelope and the JSON, refused past `limit`.
pub fn encode<T: Serialize>(value: &T, flags: u16, limit: usize) -> Result<Vec<u8>, String> {
    let payload = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if payload.len() > limit {
        return Err("too big for horreumd's wire".into());
    }
    let len = u32::try_from(payload.len()).map_err(|_| "too big".to_string())?;
    let mut frame = Vec::with_capacity(envelope::HEADER_LEN + payload.len());
    envelope::write_message(&mut frame, Header::new(CLASS_BACKUP, OP_V1, flags, len), &payload)
        .map_err(|e| e.to_string())?;
    Ok(frame)
}

/// The payload length a header announces, refused past `limit` before
/// anything is read or allocated for it.
pub fn header(head: &[u8; envelope::HEADER_LEN], flags: u16, limit: usize) -> Result<usize, String> {
    let h = Header::decode(head).map_err(|e| e.to_string())?;
    let len = usize::try_from(h.length).unwrap_or(usize::MAX);
    if h.opcode_class != CLASS_BACKUP || h.op != OP_V1 || h.flags != flags || len > limit {
        return Err("not a backup frame".into());
    }
    Ok(len)
}

/// A whole frame back to its value.
pub fn decode<T: DeserializeOwned>(frame: &[u8], flags: u16, limit: usize) -> Result<T, String> {
    let head: &[u8; envelope::HEADER_LEN] = frame
        .get(..envelope::HEADER_LEN)
        .and_then(|h| h.try_into().ok())
        .ok_or("a short frame")?;
    let len = header(head, flags, limit)?;
    let body = frame.get(envelope::HEADER_LEN..).ok_or("a short frame")?;
    if body.len() != len {
        return Err("a frame of another length".into());
    }
    serde_json::from_slice(body).map_err(|e| e.to_string())
}

pub const REQUEST_FLAGS: u16 = flag::RESPONSE_EXPECTED;
pub const REPLY_FLAGS: u16 = flag::IS_RESPONSE;

#[cfg(test)]
mod tests {
    use super::*;

    const D: &str = "00112233445566778899aabbccddeeff";
    fn work() -> Persona {
        Some("work".into())
    }

    #[test]
    fn a_restored_persona_comes_back_or_starts_fresh_only_from_settings() {
        let home = Request::RestoreHome { disk: D.into(), persona: work() };
        let fresh = Request::StartFresh { persona: work() };
        for r in [&home, &fresh] {
            assert_eq!(allowed(&Caller::Curia, r), Ok(Scope::All));
            for c in [Caller::Login, Caller::Scrinium, Caller::Persona(work()), Caller::Other] {
                assert!(allowed(&c, r).is_err(), "{c:?} {r:?}");
            }
        }
        assert!(allowed(&Caller::Curia, &Request::RestoreHome { disk: D[..30].into(), persona: None }).is_err());
        assert!(allowed(&Caller::Curia, &Request::StartFresh { persona: Some("../x".into()) }).is_err());
        assert!(!takes_descriptor(&home) && !takes_descriptor(&fresh));
    }

    #[test]
    fn restore_only_from_scrinium() {
        let r = Request::Restore { disk: D.into(), persona: None, folder: 4, generation: 3, into: "Documents 2".into() };
        assert_eq!(allowed(&Caller::Scrinium, &r), Ok(Scope::All));
        for c in [Caller::Login, Caller::Curia, Caller::Persona(None), Caller::Other] {
            assert!(allowed(&c, &r).is_err(), "{c:?}");
        }
        assert!(takes_descriptor(&r));
        assert!(!takes_descriptor(&Request::Status));
        let bad = Request::Restore { disk: D.into(), persona: None, folder: 0, generation: 3, into: "x".into() };
        assert!(allowed(&Caller::Scrinium, &bad).is_err());
        for into in ["", "a\u{202e}b", "a\nb", &"x".repeat(65)] {
            let bad = Request::Restore { disk: D.into(), persona: None, folder: 4, generation: 3, into: into.into() };
            assert!(allowed(&Caller::Scrinium, &bad).is_err(), "{into:?}");
        }
    }

    #[test]
    fn retire_only_from_curia() {
        let r = Request::Retire { disk: D.into(), persona: work(), folder: 4, generation: 3 };
        assert_eq!(allowed(&Caller::Curia, &r), Ok(Scope::All));
        for c in [Caller::Login, Caller::Scrinium, Caller::Persona(work()), Caller::Other] {
            assert!(allowed(&c, &r).is_err(), "{c:?}");
        }
    }

    #[test]
    fn a_persona_sees_only_itself() {
        let me = Caller::Persona(work());
        assert_eq!(allowed(&me, &Request::Status), Ok(Scope::Only(work())));
        assert!(allowed(&me, &Request::List { disk: D.into(), persona: work(), folder: 4 }).is_ok());
        assert!(allowed(&me, &Request::List { disk: D.into(), persona: None, folder: 4 }).is_err());
        assert!(allowed(&me, &Request::Now { persona: None }).is_err());
        assert!(allowed(&Caller::Persona(None), &Request::Now { persona: None }).is_ok());
        assert!(allowed(&Caller::Login, &Request::Now { persona: work() }).is_ok());
        assert!(allowed(&Caller::Other, &Request::Status).is_err());
        assert!(Scope::Only(work()).shows(&work()));
        assert!(!Scope::Only(work()).shows(&None));
    }

    #[test]
    fn names_are_checked() {
        let l = |disk: &str, persona: Persona| allowed(&Caller::Login, &Request::List { disk: disk.into(), persona, folder: 4 });
        assert!(l(D, None).is_ok());
        assert!(allowed(&Caller::Login, &Request::List { disk: D.into(), persona: None, folder: 0 }).is_err(), "folder 0 names none");
        assert!(l(&D.to_uppercase(), None).is_err());
        assert!(l(&D[..30], None).is_err());
        assert!(l(D, Some("personal".into())).is_err());
        assert!(l(D, Some("../x".into())).is_err());
        assert_eq!(disk_uuid(D).unwrap()[15], 0xff);
        assert_eq!(disk_uuid("zz"), None);
    }

    #[test]
    fn frames_are_bounded() {
        let f = encode(&Request::Status, REQUEST_FLAGS, MAX_REQUEST).unwrap();
        assert_eq!(decode::<Request>(&f, REQUEST_FLAGS, MAX_REQUEST).unwrap(), Request::Status);
        // Wrong flags, a cut frame, a longer one.
        assert!(decode::<Request>(&f, REPLY_FLAGS, MAX_REQUEST).is_err());
        assert!(decode::<Request>(&f[..f.len() - 1], REQUEST_FLAGS, MAX_REQUEST).is_err());
        let mut g = f.clone();
        g.push(b' ');
        assert!(decode::<Request>(&g, REQUEST_FLAGS, MAX_REQUEST).is_err());
        // A header announcing more than the limit is refused from the header.
        let big = Request::List { disk: "a".repeat(5000), persona: None, folder: 4 };
        assert!(encode(&big, REQUEST_FLAGS, MAX_REQUEST).is_err());
        let f = encode(&big, REQUEST_FLAGS, usize::MAX).unwrap();
        let head: [u8; envelope::HEADER_LEN] = f[..envelope::HEADER_LEN].try_into().unwrap();
        assert!(header(&head, REQUEST_FLAGS, MAX_REQUEST).is_err());
        // Unknown fields are refused.
        let j = br#"{"Now":{"persona":null,"x":1}}"#;
        let mut fr = Vec::new();
        envelope::write_message(&mut fr, Header::new(CLASS_BACKUP, OP_V1, REQUEST_FLAGS, j.len() as u32), j).unwrap();
        assert!(decode::<Request>(&fr, REQUEST_FLAGS, MAX_REQUEST).is_err());
    }
}
