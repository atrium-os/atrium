//! Album (contacts.md §2): one contacts store per person and persona, in
//! its own jail as `_album`, with only that persona's store directory
//! mounted (review CT-M2). Contacts' jail sees one socket, at
//! /atrium/sockets/contacts/contacts.sock; its console reaches the same
//! socket as the same uid, which is how the `contacts` command works.
//! The listener is bound here and handed over, so it outlives restarts.
use crate::calendar::directory;
use jaild::client::Client;
use portcullisd::{
    listeners,
    supervisor::{Pending, Supervisor},
    system_services::{ManifestMount, ManifestSocket, MountKindStr, ServiceManifest},
};
use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
    thread,
};

pub const APP: &str = "org.atrium.contacts";
const TEMPLATE: &str = include_str!("../../../album/album-service.toml");
const ENDPOINTS: &str = "/var/run/atrium/album";
/// The installed Contacts publisher, written by contacts-bundle.sh.
const PIN: &str = "/etc/atrium/contacts-publisher";

struct SessionService {
    owner: String,
    persona: Option<String>,
    stop: Arc<AtomicBool>,
    worker: thread::JoinHandle<()>,
}

static SERVICES: LazyLock<Mutex<HashMap<u32, SessionService>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The publisher of the Contacts being launched, if it is the one the
/// system installed; Album serves no other.
pub fn signer(publisher: Option<&[u8; 32]>) -> io::Result<String> {
    let signer = hex::encode(publisher.ok_or_else(|| io::Error::other("Contacts must be signed"))?);
    let expected = fs::read_to_string(PIN)?;
    if expected.trim() != signer {
        return Err(io::Error::other("Contacts' publisher differs from the installed Album grant"));
    }
    Ok(signer)
}

/// `<persona's app data>/.album/<signer>`, owned by `_album`, 0700: the
/// persona's key group, never a system directory (AGENTS.md at rest).
fn store_dir(owner: &str, persona: Option<&str>, signer: &str, service_uid: u32) -> io::Result<PathBuf> {
    let home = portcullis_overlay::home_of(owner).ok_or_else(|| io::Error::other("Contacts' owner has no home"))?;
    let home = fs::canonicalize(home)?;
    let parent = match persona {
        None => portcullis_overlay::apps_root(&home).map_err(io::Error::other)?,
        Some(p) if portcullis_peer::valid_person_persona(p) => portcullis_overlay::persona_apps_dir(&home, p),
        Some(_) => return Err(io::Error::other("invalid Contacts persona")),
    };
    let m = fs::symlink_metadata(&parent)?;
    if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
        return Err(io::Error::other("insecure Contacts persona directory"));
    }
    let stores = parent.join(".album");
    directory(&stores, 0, 0o700)?;
    let store = stores.join(signer);
    directory(&store, service_uid, 0o700)?;
    Ok(store)
}

/// The mount point in Contacts' persistent overlay, refusing links in
/// every component.
pub fn socket_mountpoint(root: &Path) -> io::Result<PathBuf> {
    let mut path = root.to_owned();
    for part in ["atrium", "sockets", "contacts"] {
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(io::Error::other("Contacts' mount point is not a directory"));
        }
    }
    Ok(path)
}

/// Start (or find) the Album for Contacts instance `app_uid`; returns the
/// directory holding its socket, and its `read/` the read-only one.
pub fn endpoint(owner: &str, persona: Option<&str>, signer: &str, app_uid: u32) -> io::Result<PathBuf> {
    let mut services = SERVICES.lock().map_err(|_| io::Error::other("Album services poisoned"))?;
    directory(Path::new(ENDPOINTS), 0, 0o700)?;
    let endpoint = Path::new(ENDPOINTS).join(app_uid.to_string());
    if let Some(service) = services.get(&app_uid) {
        if !service.worker.is_finished() {
            return Ok(endpoint);
        }
    }
    let mut manifest: ServiceManifest = toml::from_str(TEMPLATE).map_err(io::Error::other)?;
    // A doubled hyphen cannot occur in an app id: no clash with an app.
    manifest.name = format!("system-album--{app_uid}");
    let root = Path::new(crate::launch::JAILS_DIR).join(&manifest.name);
    manifest.path = root.to_string_lossy().into_owned();
    directory(&root, 0, 0o755)?;
    let lease = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(root.join(".supervisor"))?;
    lease.try_lock()?;
    if !portcullis_mounts::converge(&[&root], portcullis_mounts::Force::No).is_empty() {
        return Err(io::Error::other("Album's previous jail is busy"));
    }
    fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.join("registry"))?;
    let exec = manifest.exec.as_mut().ok_or_else(|| io::Error::other("Album's template has no exec"))?;
    let store = store_dir(owner, persona, signer, exec.uid)?;
    exec.argv.extend([owner.into(), persona.unwrap_or("personal").into(), signer.into()]);
    directory(&endpoint, 0, 0o755)?;
    // The read-only socket's own directory, so a pinned role's provider
    // mounts that and nothing else (contacts.md §14).
    directory(&endpoint.join("read"), 0, 0o755)?;
    for (source, dest) in [(&store, "store"), (&endpoint, "endpoint")] {
        manifest.mounts.push(ManifestMount {
            source: source.to_string_lossy().into_owned(),
            dest: dest.into(),
            kind: MountKindStr::RwNullfs,
        });
    }
    manifest.sockets.push(ManifestSocket {
        path: endpoint.join("contacts.sock").to_string_lossy().into_owned(),
        owner: app_uid,
        group: app_uid,
        mode: "0600".into(),
    });
    manifest.sockets.push(ManifestSocket {
        path: endpoint.join("read").join("contacts-read.sock").to_string_lossy().into_owned(),
        owner: app_uid,
        group: app_uid,
        mode: "0600".into(),
    });
    let fds = listeners::bind_all(&manifest.sockets)?;
    let mut create_req = manifest.to_create_request()?;
    create_req.syscall_profile = Some("album-store".into());
    let broker = Path::new(crate::JAILD_SOCK);
    let mut supervisor = Supervisor::new(Client::connect(broker)?, broker.to_owned())?;
    supervisor
        .start_session_service(Pending { manifest, create_req, listeners: fds })
        .map_err(io::Error::other)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        if let Err(e) = supervisor.run_until(&stopping) {
            eprintln!("portcullisd: Album supervisor: {e}");
        }
        drop(lease);
    });
    services.insert(app_uid, SessionService { owner: owner.into(), persona: persona.map(str::to_owned), stop, worker });
    Ok(endpoint)
}

/// Stop this person's Albums at logout, or the one of a removed persona.
pub fn stop(owner: &str, persona: Option<&str>) {
    let Ok(mut services) = SERVICES.lock() else { return };
    let uids: Vec<_> = services
        .iter()
        .filter(|(_, s)| s.owner == owner && persona.is_none_or(|p| s.persona.as_deref() == Some(p)))
        .map(|(&uid, s)| {
            s.stop.store(true, Ordering::SeqCst);
            uid
        })
        .collect();
    for uid in uids {
        if let Some(s) = services.remove(&uid) {
            if s.worker.join().is_err() {
                eprintln!("portcullisd: Album supervisor for uid {uid} exited unexpectedly");
            }
        }
    }
}
