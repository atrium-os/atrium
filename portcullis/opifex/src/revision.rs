//! The journal is written before any tree rename. Recovery can finish the same
//! switch after either rename or after replacing the installed-record snapshot.
use crate::{
    app,
    installed::{Record, Store},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

pub use portcullis_mounts::REVISION_MARKER as MARKER;
pub const JOURNAL: &str = "activating.json";

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn sync_dir(path: &Path) -> Result<(), String> {
    fs::File::open(path).and_then(|f| f.sync_all()).map_err(io)
}

pub fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("missing parent")?;
    fs::create_dir_all(dir).map_err(io)?;
    let tmp = path.with_extension("writing");
    let mut f = fs::File::create(&tmp).map_err(io)?;
    f.write_all(bytes).and_then(|_| f.sync_all()).map_err(io)?;
    fs::rename(&tmp, path).map_err(io)?;
    sync_dir(dir)
}

fn sync_tree(dir: &Path) -> Result<(), String> {
    for e in fs::read_dir(dir).map_err(io)? {
        let e = e.map_err(io)?;
        let kind = e.file_type().map_err(io)?;
        if kind.is_dir() {
            sync_tree(&e.path())?;
        } else if kind.is_file() {
            sync_dir(&e.path())?;
        }
    }
    sync_dir(dir)
}

fn remove_tree(p: &Path) -> Result<(), String> {
    match fs::remove_dir_all(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(e)),
    }
}

pub fn key(rec: &Record) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    Ok(opifex_catalog::hex(&Sha256::digest(
        serde_json::to_vec(rec).map_err(|e| e.to_string())?,
    )))
}

pub fn lookup(state: &Path, revision: &str) -> Result<Record, String> {
    if opifex_catalog::unhex32(revision).is_none() {
        return Err("invalid revision".into());
    }
    let data = fs::read(state.join("revisions").join(revision)).map_err(io)?;
    let r = serde_json::from_slice(&data).map_err(|e| format!("revision record: {e}"))?;
    if key(&r)? != revision {
        return Err("revision record digest mismatch".into());
    }
    Ok(r)
}

pub fn at(tree: &Path, state: &Path) -> Result<Option<Record>, String> {
    let p = tree.join(MARKER);
    match fs::symlink_metadata(&p) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Ok(m) if m.is_file() && m.len() == 64 => (),
        _ => return Err("unreadable revision marker".into()),
    }
    let rec = lookup(state, &fs::read_to_string(p).map_err(io)?)?;
    let (manifest, _) = crate::content::hash_file(&tree.join("atrium.toml"))?;
    if crate::content::hex(&manifest) != rec.manifest_sha256 {
        return Err("tree manifest differs from its revision record".into());
    }
    Ok(Some(rec))
}

/// An unlinked directory can still back a nullfs root. Keep its files until
/// every such mount of this app is known to refer to a different revision.
pub(crate) fn retire(root: &Path, path: &Path, id: &str) -> Result<(), String> {
    if !path.try_exists().map_err(io)? {
        return Ok(());
    }
    let dir = app::state(root).join("retired").join(id);
    fs::create_dir_all(&dir).map_err(io)?;
    for slot in 0..65536 {
        let to = dir.join(slot.to_string());
        if !to.try_exists().map_err(io)? {
            fs::rename(path, to).map_err(io)?;
            sync_dir(&dir)?;
            sync_dir(dir.parent().ok_or("retired directory has no parent")?)?;
            sync_dir(path.parent().ok_or("source has no parent")?)?;
            return Ok(());
        }
    }
    Err(format!("{id}: too many retained trees"))
}

pub fn collect(root: &Path, state: &Path, id: &str) -> Result<(), String> {
    let dir = app::state(root).join("retired").join(id);
    if !dir.try_exists().map_err(io)? {
        return Ok(());
    }
    let source = root.join("apps").join(id);
    let mut live = std::collections::BTreeSet::new();
    if cfg!(target_os = "freebsd") {
        let Some(mounts) = portcullis_mounts::sys::mounts() else {
            return Ok(());
        };
        for m in mounts
            .iter()
            .filter(|m| m.from == source && m.kind == Path::new("nullfs"))
        {
            let Some(k) = portcullis_mounts::mounted_revision(m) else {
                return Ok(());
            };
            live.insert(k);
        }
    }
    for entry in fs::read_dir(&dir).map_err(io)? {
        let path = entry.map_err(io)?.path();
        let revision = at(&path, state)?.as_ref().map(key).transpose()?;
        if live.is_empty() || revision.is_some_and(|k| !live.contains(&k)) {
            remove_tree(&path)?;
        }
    }
    Ok(())
}

/// Called under the daemon's mutation lock. Only unreferenced immutable
/// receipts can be discarded, after recovery and a successful mount census.
pub fn collect_unused(root: &Path, state: &Path) -> Result<(), String> {
    use std::collections::BTreeSet;
    let revisions = state.join("revisions");
    if !revisions.try_exists().map_err(io)? {
        return Ok(());
    }
    let _switch = portcullis_mounts::revision_lock(root, true).map_err(io)?;
    let mut keep = BTreeSet::new();
    let mounts = portcullis_mounts::sys::mounts();
    if cfg!(target_os = "freebsd") && mounts.is_none() {
        return Ok(());
    }
    for mount in mounts.iter().flatten().filter(|m| {
        m.kind == Path::new("nullfs") && m.from.parent() == Some(root.join("apps").as_path())
    }) {
        if let Some(k) = portcullis_mounts::mounted_revision(mount) {
            keep.insert(k);
        }
    }
    let package_dir = app::state(root);
    let retired = package_dir.join("retired");
    if retired.try_exists().map_err(io)? {
        for e in fs::read_dir(&retired).map_err(io)? {
            let dir = e.map_err(io)?;
            let id = dir
                .file_name()
                .into_string()
                .map_err(|_| "invalid retired app id")?;
            collect(root, state, &id)?;
            for e in fs::read_dir(dir.path()).map_err(io)? {
                if let Some(r) = at(&e.map_err(io)?.path(), state)? {
                    keep.insert(key(&r)?);
                }
            }
        }
    }
    for dir in [root.join("apps"), package_dir.join("prev")] {
        if !dir.try_exists().map_err(io)? {
            continue;
        }
        for e in fs::read_dir(dir).map_err(io)? {
            let entry = e.map_err(io)?;
            if entry.file_type().map_err(io)?.is_dir() {
                if let Some(r) = at(&entry.path(), state)? {
                    keep.insert(key(&r)?);
                }
            }
        }
    }
    crate::renderer::collect(state,&keep)?;
    for entry in fs::read_dir(revisions).map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry.file_name();
        if let Some(k) = name
            .to_str()
            .filter(|s| opifex_catalog::unhex32(s).is_some())
        {
            if !keep.contains(k) {
                fs::remove_file(entry.path()).map_err(io)?;
            }
        }
    }
    if let Some(mounts) = mounts {
        portcullis_mounts::prune_revision_receipts(&mounts).map_err(io)?;
    }
    Ok(())
}

fn save_record(state: &Path, rec: &Record) -> Result<String, String> {
    let revision = key(rec)?;
    write(
        &state.join("revisions").join(&revision),
        &serde_json::to_vec(rec).map_err(|e| e.to_string())?,
    )?;
    Ok(revision)
}

fn mark(tree: &Path, revision: &str) -> Result<(), String> {
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(tree.join(MARKER))
        .map_err(io)?;
    f.write_all(revision.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(io)?;
    sync_dir(tree)
}

#[derive(Serialize, Deserialize)]
struct Switch {
    id: String,
    staged: String,
    revision: String,
    keep_previous: bool,
}

/// Only called on a verified, unpublished stage under opifex/staging.
pub fn activate(
    root: &Path,
    state: &Path,
    stage: &Path,
    rec: &Record,
    manifest: &portcullis_toml::Manifest,
    trust: &portcullis_trust::Trust,
    keep_previous: bool,
) -> Result<(), String> {
    let staging = app::state(root).join("staging");
    if stage.parent() != Some(staging.as_path()) {
        return Err("revision outside staging".into());
    }
    let revision = save_record(state, rec)?;
    // A refresh starts with hard links into the old tree. Always unlink the
    // marker before making the new one, even when the old bytes look equal.
    let marker = stage.join(MARKER);
    match fs::remove_file(&marker) {
        Ok(()) => (),
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(io(e)),
    }
    // Persist newly copied payloads and directory entries before the commit decision.
    sync_tree(stage)?;
    mark(stage, &revision)?;
    sync_dir(&staging)?;
    let _switch = portcullis_mounts::revision_lock(root, true).map_err(io)?;
    if manifest.bundle.as_ref().is_some_and(|b| b.renderer.is_some()) {
        if let Err(e) = crate::renderer::pin(root, state, stage, rec, &revision, trust) {
            remove_tree(stage)?;
            sync_dir(&staging)?;
            return Err(e);
        }
    }
    let current = root.join("apps").join(&rec.id);
    // Preserve the last pre-inventory install for rollback on the first upgrade.
    if current.try_exists().map_err(io)? && at(&current, state)?.is_none() {
        if let Some(mut old) = Store::new(&state.join("installed.toml")).get(&rec.id)? {
            let text = fs::read_to_string(current.join("atrium.toml")).map_err(io)?;
            let m = portcullis_toml::Manifest::from_str(&text).map_err(|e| format!("{e:?}"))?;
            if m.app.id != old.id
                || m.app.version != old.version
                || m.bundle.and_then(|b| b.content).unwrap_or_default() != old.content
            {
                return Err("legacy tree differs from its installed record".into());
            }
            old.manifest_sha256 =
                opifex_catalog::hex(&<sha2::Sha256 as sha2::Digest>::digest(text));
            old.arch = portcullis_toml::layer::host_arch().into();
            mark(&current, &save_record(state, &old)?)?;
        }
    }
    let staged = stage
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid stage name")?
        .into();
    let intent = Switch {
        id: rec.id.clone(),
        staged,
        revision,
        keep_previous,
    };
    write(
        &state.join(JOURNAL),
        &serde_json::to_vec(&intent).map_err(|e| e.to_string())?,
    )?;
    recover_locked(root, state)
}

pub fn recover(root: &Path, state: &Path) -> Result<(), String> {
    if !state.join(JOURNAL).try_exists().map_err(io)? {
        return Ok(());
    }
    let _switch = portcullis_mounts::revision_lock(root, true).map_err(io)?;
    recover_locked(root, state)
}

fn recover_locked(root: &Path, state: &Path) -> Result<(), String> {
    let journal = state.join(JOURNAL);
    let bytes = match fs::read(&journal) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io(e)),
    };
    let s: Switch = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let name = |n: &str| !n.is_empty() && !n.starts_with('.') && !n.contains('/');
    if !name(&s.id) || !name(&s.staged) {
        return Err("invalid activation journal".into());
    }
    let rec = lookup(state, &s.revision)?;
    if rec.id != s.id {
        return Err("journal names another app".into());
    }
    let staging = app::state(root).join("staging");
    let stage = staging.join(s.staged);
    let apps = root.join("apps");
    fs::create_dir_all(&apps).map_err(io)?;
    let dest = apps.join(&s.id);
    let retired: PathBuf = if s.keep_previous {
        app::state(root).join("prev").join(&s.id)
    } else {
        staging.join(format!(".retired-{}", s.id))
    };
    let parent = retired.parent().ok_or("missing parent")?;
    fs::create_dir_all(parent).map_err(io)?;
    if stage.try_exists().map_err(io)? {
        if dest.try_exists().map_err(io)? {
            retire(root, &retired, &s.id)?;
            fs::rename(&dest, &retired).map_err(io)?;
            sync_dir(parent)?;
            sync_dir(&apps)?;
        }
        fs::rename(stage, &dest).map_err(io)?;
        sync_dir(&apps)?;
        sync_dir(&staging)?;
    } else if dest.try_exists().map_err(io)? {
        let current = at(&dest, state)?;
        if current != Some(rec.clone())
            && current.is_some()
            && current == Store::new(&state.join("installed.toml")).get(&s.id)?
        {
            // Interrupted before `dest` was replaced and the staged tree is gone:
            // discard the unapplied journal and preserve the previous usable pair.
            fs::remove_file(journal).map_err(io)?;
            sync_dir(state)?;
            return Ok(());
        }
    }
    if at(&dest, state)? != Some(rec.clone()) {
        return Err("active tree differs from journal".into());
    }
    Store::new(&state.join("installed.toml")).put(rec)?;
    if !s.keep_previous {
        retire(root, &retired, &s.id)?;
    }
    fs::remove_file(journal).map_err(io)?;
    sync_dir(state)?;
    collect(root, state, &s.id)
}
