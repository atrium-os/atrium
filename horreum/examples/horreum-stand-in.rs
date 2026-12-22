//! Stand-ins for horreumd's VM check (scripts/horreum-vm-check.sh): the
//! services horreumd asks, and the clients it answers, without the rest of
//! the session.
//!
//! - `setup DIR`: a launch registry naming Curia (uid 1101), Scrinium
//!   (1102) and a Personal app (1103), with Curia and Scrinium installed by
//!   the system (manifests and a root-owned system policy with their
//!   hashes).
//! - `serve DIR PERSON LOGIN_UID VOLUME GROUP DISK DOMAIN=NAME...`:
//!   portcullisd's BackupSources (for any uid), dispensatord's media LIST
//!   and SUBSCRIBE (one backup disk), and Sigillum's VerifyUser (each
//!   purpose logged to DIR/sheets.log, answered by DIR/sheet: `yes` or
//!   anything else).
//! - `as UID status|now|retire DISK FOLDER GEN|restore DISK FOLDER GEN
//!   PATH INTO`: one request to horreumd as UID (Personal), the folder sent
//!   with CAP_FSTAT only; prints the reply.

use std::fs;
use std::io::{self, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;

use atrium_media::server::{self, Host};
use atrium_media::*;
use horreum::wire::{self, Reply, Request};

const PUBLISHER: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const APPS: [(&str, u32); 3] = [("org.atrium.curia", 1101), ("org.atrium.scrinium", 1102), ("org.example.notes", 1103)];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("setup") if args.len() == 3 => setup(Path::new(&args[1]), &args[2]),
        Some("serve") if args.len() >= 8 => serve(&args[1..]),
        Some("as") if args.len() >= 3 => ask(&args[1..]),
        _ => Err("usage: setup DIR PERSON | serve ... | as UID ...".into()),
    };
    if let Err(e) = r {
        eprintln!("horreum-stand-in: {e}");
        std::process::exit(1);
    }
}

fn setup(dir: &Path, person: &str) -> Result<(), String> {
    let e = |e: io::Error| e.to_string();
    let mut reg = String::new();
    for (app, uid) in APPS {
        reg.push_str(&format!("{uid} {person} {app} {PUBLISHER}\n"));
    }
    fs::write(dir.join("registry"), reg).map_err(e)?;
    let mut policy = String::new();
    for (app, _) in APPS.iter().take(2) {
        let manifest = format!("[app]\nid = \"{app}\"\nname = \"stand-in\"\n");
        let d = dir.join("apps").join(app);
        fs::create_dir_all(&d).map_err(e)?;
        fs::write(d.join("atrium.toml"), &manifest).map_err(e)?;
        policy.push_str(&format!(
            "[grants.\"{app}\"]\ngrant_format = \"atrium-grant-v2\"\nmanifest_hash = \"{}\"\ngranted_at = \"2026-12-22T00:00:00Z\"\n\n[grants.\"{app}\".capabilities]\n\n",
            portcullis_policy::hash_manifest(manifest.as_bytes())
        ));
    }
    fs::create_dir_all(dir.join("etc")).map_err(e)?;
    fs::write(dir.join("etc/policy.toml"), policy).map_err(e)?;
    // The check that horreumd makes: say now if this setup doesn't pass it.
    for (app, _) in APPS.iter().take(2) {
        if !portcullis_policy::installed_by_system(&dir.join("etc/policy.toml"), &dir.join("apps"), app) {
            return Err(format!("{app} does not read as installed by the system"));
        }
    }
    println!("SETUP_OK");
    Ok(())
}

struct Media;
impl Host for Media {
    fn allowed(&self, _: u32) -> bool {
        false
    }
    fn watches(&self, _: u32) -> bool {
        true
    }
    fn eject(&self, _: &str) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn grant(&self, _: &Grant) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn revoke(&self, _: &str) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn attach_all(&self, _: u32) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn open(&self, _: &str, _: &Open) -> Result<fs::File, (u8, String)> {
        Err((status::NOT_ALLOWED, String::new()))
    }
    fn picked(&self, _: u32, _: &Picked) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn connect(&self, _: u32, _: &Connect) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn learn(&self, _: u32, _: &Learn) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn at_login(&self, _: u32, _: &AtLogin) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn format(&self, _: &Format) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn adopt(&self, _: &Adopt) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn open_older(&self, _: &str) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn make_current(&self, _: &str) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn forget(&self, _: &str) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn remove_code(&self, _: &str) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
    fn backup(&self, _: &Backup, _: bool) -> (u8, String) {
        (status::NOT_ALLOWED, String::new())
    }
}

fn bind(path: &Path) -> Result<UnixListener, String> {
    let _ = fs::remove_file(path);
    let l = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o666)).map_err(|e| e.to_string())?;
    Ok(l)
}

fn serve(a: &[String]) -> Result<(), String> {
    let dir = Path::new(&a[0]).to_path_buf();
    let (person, login_uid) = (a[1].clone(), a[2].parse::<u32>().map_err(|e| e.to_string())?);
    let (volume, group, disk) = (a[3].clone(), a[4].parse::<u64>().map_err(|e| e.to_string())?, a[5].clone());
    let mut folders = Vec::new();
    for f in &a[6..] {
        let (d, n) = f.split_once('=').ok_or("DOMAIN=NAME")?;
        folders.push(portcullis_ipc::BackupFolder { domain: d.parse().map_err(|_| "a domain")?, name: n.into() });
    }
    let answer = portcullis_ipc::Response::BackupSources {
        person,
        login_uid,
        personas: vec![portcullis_ipc::BackupPersona { persona: None, volume_uuid: volume, group, open: true, folders }],
    };

    let pl = bind(&dir.join("portcullis.sock"))?;
    thread::spawn(move || {
        for c in pl.incoming().flatten() {
            let mut w = match c.try_clone() {
                Ok(w) => w,
                Err(_) => continue,
            };
            if portcullis_ipc::read_request(&mut BufReader::new(c)).is_ok() {
                let _ = portcullis_ipc::write_response(&mut w, &answer);
            }
        }
    });

    let shared = server::Shared::new(Box::new(Media));
    shared.update(
        vec![Volume {
            part: "md1".into(),
            mountpoint: String::new(),
            size_bytes: 256 << 20,
            free_bytes: 200 << 20,
            read_only: false,
            label: String::new(),
            persona: String::new(),
            locked: false,
            recovery: true,
            older: false,
            backup: true,
            uuid: disk,
        }],
        &[],
    );
    let ml = bind(&dir.join("media.sock"))?;
    {
        let shared = shared.clone();
        thread::spawn(move || {
            for c in ml.incoming().flatten() {
                let Ok((uid, _)) = portcullis_peer::uid_gid(c.as_raw_fd()) else { continue };
                let shared: Arc<server::Shared> = shared.clone();
                thread::spawn(move || {
                    if let Ok(conn) = aqueduct::Connection::wrap(c) {
                        let _ = server::serve(conn, uid, shared);
                    }
                });
            }
        });
    }

    let sl = bind(&dir.join("sigillum.sock"))?;
    println!("SERVING");
    let _ = io::stdout().flush();
    for mut c in sl.incoming().flatten() {
        use sigillum_proto::client::{Method, Reply as S, Request as Q, Strength, MAX_MESSAGE};
        let Ok(Some(Q::VerifyUser(v))) = sigillum_proto::read_msg::<Q>(&mut c, MAX_MESSAGE) else { continue };
        if let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(dir.join("sheets.log")) {
            let _ = writeln!(log, "{} {:?}", v.user, v.purpose);
        }
        let yes = fs::read_to_string(dir.join("sheet")).map(|s| s.trim() == "yes").unwrap_or(false);
        let reply = if yes {
            S::Verified { ceremony: v.ceremony, method: Method::Passcode, strength: Strength::Passcode }
        } else {
            S::Refused { ceremony: v.ceremony, reason: sigillum_proto::client::Refusal::NotAllowed }
        };
        let _ = sigillum_proto::write_msg(&mut c, &reply, MAX_MESSAGE);
    }
    Ok(())
}

fn ask(a: &[String]) -> Result<(), String> {
    let uid: u32 = a[0].parse().map_err(|_| "a uid")?;
    let sock = std::env::var("HORREUM_SOCKET").map_err(|_| "HORREUM_SOCKET")?;
    let num = |s: &String| s.parse::<u64>().map_err(|_| format!("not a number: {s}"));
    let (req, dir) = match &a[1..] {
        [v] if v == "status" => (Request::Status, None),
        [v] if v == "now" => (Request::Now { persona: None }, None),
        [v, d, f, g] if v == "retire" => {
            (Request::Retire { disk: d.clone(), persona: None, folder: num(f)?, generation: num(g)? }, None)
        }
        [v, d, f, g, path, into] if v == "restore" => (
            Request::Restore { disk: d.clone(), persona: None, folder: num(f)?, generation: num(g)?, into: into.clone() },
            Some(fs::File::open(path).map_err(|e| format!("{path}: {e}"))?),
        ),
        _ => return Err("as UID status|now|retire D F G|restore D F G PATH INTO".into()),
    };
    if let Some(d) = &dir {
        limit_to_fstat(d)?;
    }
    // SAFETY: setgid/setuid take plain numbers; a failure is checked.
    if unsafe { libc::setgid(uid) } != 0 || unsafe { libc::setuid(uid) } != 0 {
        return Err(format!("setuid {uid}: {}", io::Error::last_os_error()));
    }
    let mut c = UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    let frame = wire::encode(&req, wire::REQUEST_FLAGS, wire::MAX_REQUEST)?;
    let fds: Vec<i32> = dir.iter().map(|d| d.as_raw_fd()).collect();
    atrium_fdpass::send(c.as_raw_fd(), &frame, &fds).map_err(|e| e.to_string())?;
    drop(dir);
    let mut head = [0u8; aqueduct::envelope::HEADER_LEN];
    io::Read::read_exact(&mut c, &mut head).map_err(|e| e.to_string())?;
    let len = wire::header(&head, wire::REPLY_FLAGS, wire::MAX_REPLY)?;
    let mut frame = head.to_vec();
    frame.resize(head.len() + len, 0);
    io::Read::read_exact(&mut c, &mut frame[head.len()..]).map_err(|e| e.to_string())?;
    let reply: Reply = wire::decode(&frame, wire::REPLY_FLAGS, wire::MAX_REPLY)?;
    println!("REPLY {reply:?}");
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn limit_to_fstat(d: &fs::File) -> Result<(), String> {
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
fn limit_to_fstat(_: &fs::File) -> Result<(), String> {
    Err("Capsicum is FreeBSD's".into())
}
