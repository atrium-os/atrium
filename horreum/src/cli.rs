//! The `backup` command (backup.md §13.13): what horreumd says, in words,
//! for the person's shell or a persona's console. It shows the disks and
//! each persona's folders, lists a folder's versions and asks for a copy
//! now. Deleting a version and restoring one stay in Settings and Files,
//! where the person confirms on Sigillum's sheet (B2-H1): the command
//! says so rather than offering them.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use aqueduct::envelope;

use crate::daemon::when;
use crate::wire::{self, DiskStatus, Folder, Persona, Reply, Request};

pub const SOCKET: &str = "/atrium/sockets/horreum/horreum.sock";

pub const USAGE: &str = "\
usage: backup status
       backup list [--persona NAME] [--disk ID] FOLDER
       backup now [--persona NAME]

NAME is a persona, or `personal`. FOLDER is a folder's name as status
shows it. A version is deleted in Settings and restored in Files.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    List { persona: Persona, disk: Option<String>, folder: String },
    Now { persona: Persona },
}

fn persona_arg(s: &str) -> Result<Persona, String> {
    let p = if s == "personal" { None } else { Some(s.to_string()) };
    if !wire::persona_ok(&p) {
        return Err(format!("not a persona: {}", visible(s)));
    }
    Ok(p)
}

/// The command line, without the program's name.
pub fn parse(args: &[String]) -> Result<Command, String> {
    let (verb, rest) = args.split_first().ok_or(USAGE)?;
    let mut persona = None;
    let mut disk = None;
    let mut words = Vec::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--persona" => persona = Some(persona_arg(it.next().ok_or("--persona needs a name")?)?),
            "--disk" => {
                let d = it.next().ok_or("--disk needs an id")?;
                if !wire::disk_ok(d) {
                    return Err(format!("not a disk id: {}", visible(d)));
                }
                disk = Some(d.clone());
            }
            s if s.starts_with("--") => return Err(format!("unknown option {}\n{USAGE}", visible(s))),
            _ => words.push(a.clone()),
        }
    }
    let persona = persona.unwrap_or(None);
    match (verb.as_str(), words.as_slice()) {
        ("status", []) if disk.is_none() && persona.is_none() => Ok(Command::Status),
        ("list", [folder]) => Ok(Command::List { persona, disk, folder: folder.clone() }),
        ("now", []) if disk.is_none() => Ok(Command::Now { persona }),
        ("delete" | "retire" | "restore", _) => {
            Err("a version is deleted in Settings and restored in Files, where you confirm it".into())
        }
        _ => Err(USAGE.into()),
    }
}

/// Text from horreumd, safe to print: controls and direction marks become
/// U+FFFD (names are checked there too; this doesn't trust that).
pub fn visible(s: &str) -> String {
    s.chars()
        .map(|c| {
            let bidi = matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || bidi {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

pub fn persona_words(p: &Persona) -> String {
    p.as_deref().map(visible).unwrap_or_else(|| "Personal".into())
}

pub fn size(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1000.0 && u + 1 < UNITS.len() {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// STATUS in words.
pub fn render_status(disks: &[DiskStatus]) -> String {
    if disks.is_empty() {
        return "No backup disk is attached.\n".into();
    }
    let mut out = String::new();
    for d in disks {
        let older = if d.read_only { " (an older copy, kept for restore)" } else { "" };
        if d.bytes == 0 {
            // Known from the first copy's listing on.
            let _ = writeln!(out, "Disk {}{older}", d.disk);
        } else {
            let _ = writeln!(out, "Disk {}{older}: {} free of {}", d.disk, size(d.free), size(d.bytes));
        }
        let (backed, not): (Vec<_>, Vec<_>) = d.personas.iter().partition(|p| p.adopted != Some(false));
        if backed.is_empty() {
            let _ = writeln!(out, "  Backs up none of your personas.");
        }
        if !not.is_empty() {
            let names: Vec<String> = not.iter().map(|p| persona_words(&p.persona)).collect();
            let _ = writeln!(out, "  Not backed up here: {} (choose in Settings, Backup)", names.join(", "));
        }
        for p in backed {
            let next = p.next_ns.map(|n| format!(", next copy {}", when(n))).unwrap_or_default();
            let _ = writeln!(out, "  {}{next}", persona_words(&p.persona));
            if let Some(e) = &p.error {
                let _ = writeln!(out, "    Last copy failed: {}", visible(e));
            }
            for f in &p.folders {
                let name = f.name.as_deref().map(visible).unwrap_or_else(|| format!("folder {}", f.folder));
                let newest = f.newest.as_ref().map(|v| format!("newest {}", when(v.time_ns))).unwrap_or_else(|| "no version yet".into());
                let _ = writeln!(out, "    {name}: {newest}");
            }
        }
    }
    out
}

/// A folder by its name: the disk and the folder's id. With no disk given,
/// the one disk that backs the persona up.
pub fn resolve(disks: &[DiskStatus], persona: &Persona, disk: Option<&str>, name: &str) -> Result<(String, Folder), String> {
    let mut found = Vec::new();
    for d in disks.iter().filter(|d| disk.is_none_or(|x| x == d.disk)) {
        for p in d.personas.iter().filter(|p| p.persona == *persona && p.adopted != Some(false)) {
            if let Some(f) = p.folders.iter().find(|f| f.name.as_deref() == Some(name)) {
                found.push((d.disk.clone(), f.folder));
            }
        }
    }
    match found.len() {
        0 => Err(format!("{} has no folder {} on an attached backup disk", persona_words(persona), visible(name))),
        1 => Ok(found.remove(0)),
        _ => Err("more than one backup disk has it: name one with --disk".into()),
    }
}

/// LIST in words, newest first.
pub fn render_versions(vs: &[wire::Version]) -> String {
    if vs.is_empty() {
        return "No versions.\n".into();
    }
    let mut vs = vs.to_vec();
    vs.sort_by_key(|v| std::cmp::Reverse(v.generation));
    vs.iter().map(|v| format!("{}  version {}\n", when(v.time_ns), v.generation)).collect()
}

/// One request and its reply on `conn`.
pub fn exchange(conn: &mut UnixStream, req: &Request) -> Result<Reply, String> {
    let frame = wire::encode(req, wire::REQUEST_FLAGS, wire::MAX_REQUEST)?;
    conn.write_all(&frame).map_err(|e| e.to_string())?;
    reply(conn)
}

/// The reply on `conn`, refused by its header past the bound.
fn reply(conn: &mut UnixStream) -> Result<Reply, String> {
    let mut head = [0u8; envelope::HEADER_LEN];
    conn.read_exact(&mut head).map_err(|e| e.to_string())?;
    let len = wire::header(&head, wire::REPLY_FLAGS, wire::MAX_REPLY)?;
    let mut frame = head.to_vec();
    frame.resize(envelope::HEADER_LEN + len, 0);
    conn.read_exact(&mut frame[envelope::HEADER_LEN..]).map_err(|e| e.to_string())?;
    wire::decode(&frame, wire::REPLY_FLAGS, wire::MAX_REPLY)
}

/// One request to horreumd at `path`.
pub fn call(path: &Path, req: &Request) -> Result<Reply, String> {
    let mut c = UnixStream::connect(path).map_err(|e| format!("Backup isn't running here ({e})"))?;
    let t = Some(Duration::from_secs(30));
    c.set_read_timeout(t).and_then(|()| c.set_write_timeout(t)).map_err(|e: io::Error| e.to_string())?;
    exchange(&mut c, req)
}

/// How long a restore may take, the person's confirmation on the sheet
/// included: horreumd answers when the kernel's restore ended.
pub const RESTORE_WAIT: Duration = Duration::from_secs(4 * 3600);

/// RESTORE into `dir`, a new empty folder Files just made: the descriptor
/// is cut down to CAP_FSTAT before it goes (horreumd and the kernel need
/// nothing more, B1-M3, RS-L3), and is gone from this process after.
/// `on_sent` gets the connection once the request is on it: shutting it
/// down is Cancel (horreumd starts nothing after a yes on the sheet if the
/// asker is gone).
pub fn restore(path: &Path, req: &Request, dir: std::fs::File, on_sent: &dyn Fn(&UnixStream)) -> Result<Reply, String> {
    restore_with(path, req, dir, &|d| limit_to_fstat(d), on_sent)
}

/// [`restore`] with the descriptor cut by `limit` (a test's stand-in off
/// FreeBSD).
pub fn restore_with(
    path: &Path,
    req: &Request,
    dir: std::fs::File,
    limit: &dyn Fn(&std::fs::File) -> Result<(), String>,
    on_sent: &dyn Fn(&UnixStream),
) -> Result<Reply, String> {
    use std::os::fd::AsRawFd;
    if !wire::takes_descriptor(req) {
        return Err("only a restore carries a folder".into());
    }
    limit(&dir)?;
    let mut c = UnixStream::connect(path).map_err(|e| format!("Backup isn't running here ({e})"))?;
    c.set_write_timeout(Some(Duration::from_secs(30))).and_then(|()| c.set_read_timeout(Some(RESTORE_WAIT))).map_err(|e| e.to_string())?;
    let frame = wire::encode(req, wire::REQUEST_FLAGS, wire::MAX_REQUEST)?;
    atrium_fdpass::send(c.as_raw_fd(), &frame, &[dir.as_raw_fd()]).map_err(|e| e.to_string())?;
    drop(dir);
    on_sent(&c);
    reply(&mut c)
}

/// Cut `d` down to CAP_FSTAT (FreeBSD Capsicum). Elsewhere it fails: a
/// restore descriptor must never go with more.
#[cfg(target_os = "freebsd")]
pub fn limit_to_fstat(d: &impl std::os::fd::AsRawFd) -> Result<(), String> {
    use libc::{__cap_rights_init, cap_rights_limit, cap_rights_t, CAP_FSTAT, CAP_RIGHTS_VERSION};
    // SAFETY: `r` is zeroed stack memory, initialised with a 0-terminated
    // list, and applied to a live descriptor.
    unsafe {
        let mut r: cap_rights_t = std::mem::zeroed();
        __cap_rights_init(CAP_RIGHTS_VERSION, &mut r, CAP_FSTAT, 0u64);
        if cap_rights_limit(d.as_raw_fd(), &r) != 0 {
            return Err(format!("cap_rights_limit: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
pub fn limit_to_fstat(_: &impl std::os::fd::AsRawFd) -> Result<(), String> {
    Err("Capsicum is FreeBSD's".into())
}

/// The command, start to end: what to print, or the error to print.
pub fn run(args: &[String], ask: &mut dyn FnMut(&Request) -> Result<Reply, String>) -> Result<String, String> {
    let status = |ask: &mut dyn FnMut(&Request) -> Result<Reply, String>| match ask(&Request::Status)? {
        Reply::Status(d) => Ok(d),
        other => Err(words(other)),
    };
    match parse(args)? {
        Command::Status => Ok(render_status(&status(ask)?)),
        Command::List { persona, disk, folder } => {
            let disks = status(ask)?;
            let (disk, folder) = resolve(&disks, &persona, disk.as_deref(), &folder)?;
            match ask(&Request::List { disk, persona, folder })? {
                Reply::Versions(vs) => Ok(render_versions(&vs)),
                other => Err(words(other)),
            }
        }
        Command::Now { persona } => match ask(&Request::Now { persona: persona.clone() })? {
            Reply::Queued { at_ns } => Ok(format!("{}'s copy starts by {}.\n", persona_words(&persona), when(at_ns))),
            other => Err(words(other)),
        },
    }
}

fn words(r: Reply) -> String {
    match r {
        Reply::Refused(e) => format!("Refused: {}", visible(&e)),
        Reply::Failed(e) => format!("Failed: {}", visible(&e)),
        _ => "horreumd answered something else".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{FolderStatus, PersonaStatus};

    const D1: &str = "dddddddddddddddddddddddddddddddd";
    const D2: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(Into::into).collect()
    }

    fn disk(id: &str, persona: Persona) -> DiskStatus {
        DiskStatus {
            disk: id.into(),
            part: "da1".into(),
            read_only: false,
            bytes: 2_000_000_000,
            free: 500_000_000,
            passwords: None,
            personas: vec![PersonaStatus {
                persona,
                adopted: Some(true),
                folders: vec![FolderStatus { folder: 3, name: Some("Documents".into()), newest: None }],
                error: Some("disk full\u{202e}".into()),
                next_ns: None,
                restore_pending: false,
                restorable: Vec::new(),
                left: Vec::new(),
            }],
        }
    }

    #[test]
    fn parses_what_it_offers_and_refuses_the_rest() {
        assert_eq!(parse(&args("status")), Ok(Command::Status));
        assert_eq!(
            parse(&args("list --persona work Documents")),
            Ok(Command::List { persona: Some("work".into()), disk: None, folder: "Documents".into() })
        );
        assert_eq!(parse(&args("now --persona personal")), Ok(Command::Now { persona: None }));
        assert!(parse(&args("restore Documents")).unwrap_err().contains("Files"));
        assert!(parse(&args("list --disk nothex Documents")).is_err());
        assert!(parse(&args("now --persona Bad/Name")).is_err());
        assert!(parse(&args("status extra")).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn status_reads_as_words_and_prints_no_controls() {
        let t = render_status(&[disk(D1, Some("work".into()))]);
        assert!(t.contains("500.0 MB free of 2.0 GB"), "{t}");
        assert!(t.contains("  work\n") && t.contains("Documents: no version yet"), "{t}");
        assert!(t.contains("disk full\u{fffd}") && !t.contains('\u{202e}'), "{t}");
        assert_eq!(render_status(&[]), "No backup disk is attached.\n");
        let mut not = disk(D2, Some("work".into()));
        not.personas[0].adopted = Some(false);
        not.read_only = true;
        let t = render_status(&[not.clone()]);
        assert!(t.contains("older copy") && t.contains("Not backed up here: work") && t.contains("none of your personas"), "{t}");
        assert!(!t.contains("Documents"), "{t}");
        assert!(resolve(&[not], &Some("work".into()), None, "Documents").is_err(), "not on that disk");
    }

    #[test]
    fn a_folder_is_found_by_name_on_its_one_disk() {
        let disks = [disk(D1, None), disk(D2, Some("work".into()))];
        assert_eq!(resolve(&disks, &None, None, "Documents"), Ok((D1.into(), 3)));
        assert!(resolve(&disks, &None, Some(D2), "Documents").is_err(), "D2 doesn't back Personal up");
        assert!(resolve(&disks, &None, None, "Music").is_err());
        let both = [disk(D1, None), disk(D2, None)];
        assert!(resolve(&both, &None, None, "Documents").unwrap_err().contains("--disk"));
        assert_eq!(resolve(&both, &None, Some(D2), "Documents"), Ok((D2.into(), 3)));
    }

    #[test]
    fn list_asks_status_then_the_folder() {
        let mut asked = Vec::new();
        let out = run(&args("list Documents"), &mut |r: &Request| {
            asked.push(r.clone());
            Ok(match r {
                Request::Status => Reply::Status(vec![disk(D1, None)]),
                _ => Reply::Versions(vec![wire::Version { generation: 1, time_ns: 0 }, wire::Version { generation: 2, time_ns: 0 }]),
            })
        })
        .unwrap();
        assert_eq!(asked[1], Request::List { disk: D1.into(), persona: None, folder: 3 });
        let first = out.lines().next().unwrap();
        assert!(first.ends_with("version 2"), "newest first: {out}");
        let err = run(&args("now"), &mut |_| Ok(Reply::Refused("no backup disk\u{1b}[2J".into()))).unwrap_err();
        assert!(!err.contains('\u{1b}'), "{err}");
    }

    #[test]
    fn exchange_reads_a_bounded_reply() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let (req, _) = crate::daemon::read_request(&mut b).unwrap();
            assert_eq!(req, Request::Status);
            crate::daemon::write_reply(&mut b, &Reply::Status(vec![])).unwrap();
            // A second reply announcing more than MAX_REPLY (and less than
            // Aqueduct's own bound, so only horreum's bound refuses it).
            let mut big = wire::encode(&Reply::Done, wire::REPLY_FLAGS, wire::MAX_REPLY).unwrap();
            let len = u32::try_from(wire::MAX_REPLY + 1).unwrap();
            big[envelope::HEADER_LEN - 4..envelope::HEADER_LEN].copy_from_slice(&len.to_le_bytes());
            let _ = crate::daemon::read_request(&mut b);
            b.write_all(&big).unwrap();
            // Held open, so a reader that trusts the header waits.
            std::thread::sleep(std::time::Duration::from_secs(1));
        });
        assert_eq!(exchange(&mut a, &Request::Status), Ok(Reply::Status(vec![])));
        // Refused from the header alone, not after reading (or waiting
        // for) the body.
        a.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let err = exchange(&mut a, &Request::Status).unwrap_err();
        assert!(err.contains("not a backup frame"), "{err}");
        t.join().unwrap();
    }
}
