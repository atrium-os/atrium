//! Installed renderer dependencies are pinned before the Opifex switch journal.
//! A revision link and an open worker/import descriptor are independent owners
//! of the same immutable inode. Collection never truncates a pinned object.
use crate::{content, installed::Record, revision};
use portcullis_toml::{
    schema::{RendererDependency, RendererMode},
    Manifest,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_ARTIFACT: usize = 135184;
type Result<T> = std::result::Result<T, String>;
fn msg(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    Release,
    Preview,
    Development,
}
impl Use {
    fn name(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Preview => "preview",
            Self::Development => "development",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authority {
    vendor: String,
    package_keys: Vec<String>,
    grant_keys: Vec<String>,
    expires: u64,
    #[serde(default)]
    withdrawn: BTreeSet<String>,
}

/// Fields use byte counts so publisher or catalog names cannot introduce fields.
fn statement(kind: &str, fields: &[&str]) -> Vec<u8> {
    let mut value = Vec::new();
    for field in std::iter::once(&kind).chain(fields.iter()) {
        value.extend_from_slice(field.len().to_string().as_bytes());
        value.push(b':');
        value.extend_from_slice(field.as_bytes());
    }
    value
}

pub fn package_statement(vendor: &str, dep: &RendererDependency) -> Result<Vec<u8>> {
    let mode = match dep.mode {
        RendererMode::Public => "public",
        RendererMode::Shared => "shared",
        RendererMode::TitlePrivate => return Err("private package has no vendor activation".into()),
    };
    Ok(statement(
        "Fresco package 1",
        &[vendor, &dep.namespace, &dep.digest, mode],
    ))
}

pub fn grant_statement(
    vendor: &str,
    dep: &RendererDependency,
    source: &str,
    publisher: &str,
    title: &str,
    purpose: Use,
) -> Result<Vec<u8>> {
    let expiry = dep.expires.ok_or("missing grant expiry")?.to_string();
    Ok(statement(
        "Fresco grant 1",
        &[
            vendor,
            &dep.namespace,
            &dep.digest,
            source,
            publisher,
            title,
            purpose.name(),
            &expiry,
        ],
    ))
}

fn opened(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("renderer input must be a regular file"));
    }
    Ok(file)
}

fn bounded(reader: impl Read, max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(msg)?;
    if bytes.len() > max {
        return Err("renderer input exceeds limit".into());
    }
    Ok(bytes)
}

fn signature(sig: Option<&String>, bytes: &[u8], keys: &[String]) -> Result<()> {
    let encoded = sig
        .filter(|s| s.len() <= 128)
        .ok_or("missing or oversized renderer signature")?;
    let der = portcullis_sig::sig_from_base64(encoded).map_err(|_| "invalid renderer signature")?;
    portcullis_sig::verify_trusted(bytes, &der, keys)
        .map_err(|_| "untrusted renderer signature".into())
}

fn authority(
    state: &Path,
    dep: &RendererDependency,
    source: &str,
    publisher: &str,
    title: &str,
    purpose: Use,
) -> Result<[u8; 32]> {
    match purpose {
        Use::Release if dep.project.is_some() || dep.purpose.is_some() => {
            return Err("project grant in release".into())
        }
        Use::Preview | Use::Development
            if dep.project.as_deref() != source.strip_prefix("project:")
                || dep.purpose.as_deref() != Some(purpose.name()) =>
        {
            return Err("project or launch purpose mismatch".into())
        }
        _ => (),
    }
    if dep.namespace.len() > 128
        || !portcullis_toml::validate::is_valid_app_id(&dep.namespace)
        || publisher.is_empty()
    {
        return Err("invalid namespace or unsigned renderer client".into());
    }
    let digest = portcullis_toml::layer::content_digest(&dep.digest)
        .ok_or("invalid immutable renderer digest")?;
    if dep.mode == RendererMode::TitlePrivate {
        if dep.package_signature.is_some() || dep.grant_signature.is_some() || dep.expires.is_some()
        {
            return Err("private renderer carries vendor activation fields".into());
        }
        return Ok(digest);
    }
    let raw = bounded(
        opened(
            &state
                .join("renderer-authorities")
                .join(format!("{}.toml", dep.namespace)),
        )
        .map_err(msg)?,
        65536,
    )?;
    let policy: Authority = toml::from_str(std::str::from_utf8(&raw).map_err(msg)?).map_err(msg)?;
    let withdrawals = policy
        .withdrawn
        .iter()
        .map(|entry| {
            opifex_catalog::unhex32(entry)
                .filter(|_| entry.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("invalid renderer withdrawal digest")
        })
        .collect::<std::result::Result<BTreeSet<_>, _>>()
        .map_err(msg)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(msg)?
        .as_secs();
    if now >= policy.expires
        || policy.vendor.is_empty()
        || policy.package_keys.len() > 8
        || policy.grant_keys.len() > 8
    {
        return Err("expired or invalid renderer authority snapshot".into());
    }
    signature(
        dep.package_signature.as_ref(),
        &package_statement(&policy.vendor, dep)?,
        &policy.package_keys,
    )?;
    match dep.mode {
        RendererMode::Shared => {
            if now >= dep.expires.ok_or("missing title grant expiry")? {
                return Err("expired renderer grant".into());
            }
            let grant = grant_statement(&policy.vendor, dep, source, publisher, title, purpose)?;
            if withdrawals.contains(&<[u8; 32]>::from(Sha256::digest(&grant))) {
                return Err("withdrawn renderer grant".into());
            }
            signature(dep.grant_signature.as_ref(), &grant, &policy.grant_keys)?;
        }
        RendererMode::Public if dep.grant_signature.is_some() || dep.expires.is_some() => {
            return Err("public package carries a title grant".into())
        }
        _ => (),
    }
    Ok(digest)
}

fn private_dir(dir: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => sync(dir.parent().ok_or("missing renderer store parent")?),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let m = fs::symlink_metadata(dir).map_err(msg)?;
            if !m.is_dir() || m.mode() & 0o077 != 0 {
                return Err("renderer store is not private".into());
            }
            Ok(())
        }
        Err(e) => Err(msg(e)),
    }
}
fn sync(dir: &Path) -> Result<()> {
    File::open(dir).and_then(|f| f.sync_all()).map_err(msg)
}
fn store(state: &Path) -> PathBuf {
    state.join("renderer-store")
}
fn artifact<'a>(m: &'a Manifest) -> Option<&'a RendererDependency> {
    m.bundle.as_ref()?.renderer.as_ref()
}

fn verified_reader(path: &Path, want: &[u8; 32]) -> Result<File> {
    let mut file = opened(path).map_err(msg)?;
    let bytes = bounded(&mut file, MAX_ARTIFACT)?;
    if Sha256::digest(&bytes)[..] != want[..] {
        return Err("renderer bytes differ from release pin".into());
    }
    file.rewind().map_err(msg)?;
    Ok(file)
}

fn declaration(tree: &Path, rec: &Record) -> Result<Option<(RendererDependency, [u8; 32])>> {
    let text = String::from_utf8(bounded(
        opened(&tree.join("atrium.toml")).map_err(msg)?,
        1024 * 1024,
    )?)
    .map_err(msg)?;
    let manifest = Manifest::from_str(&text).map_err(|e| format!("{e:?}"))?;
    let Some(dep) = artifact(&manifest) else {
        return Ok(None);
    };
    if rec.id != manifest.app.id
        || rec.manifest_sha256 != content::hex(&Sha256::digest(text.as_bytes()))
        || !matches!(
            manifest.capabilities.graphics.as_deref(),
            Some("fresco" | "fresco-socket" | "vulkan" | "vulkan-socket")
        )
        || manifest.bundle.as_ref().and_then(|b| b.content.as_ref()) != Some(&rec.content)
        || portcullis_toml::layer::content_digest(&rec.content).is_none()
        || rec.publisher.is_empty()
    {
        return Err("renderer requires a verified signed release and graphics grant".into());
    }
    let digest =
        portcullis_toml::layer::content_digest(&dep.digest).ok_or("invalid renderer digest")?;
    Ok(Some((dep.clone(), digest)))
}

/// Authenticate the recorded publisher in the verified revision's own catalog.
/// The grant scope uses the approved initial root, independent of its display name.
fn release_source(
    tree: &Path,
    state: &Path,
    rec: &Record,
    trust: &portcullis_trust::Trust,
) -> Result<String> {
    let text = bounded(opened(&tree.join("atrium.toml")).map_err(msg)?, 1024 * 1024)?;
    let raw = bounded(opened(&tree.join("atrium.toml.sig")).map_err(msg)?, 4096)?;
    let der = std::str::from_utf8(&raw)
        .ok()
        .and_then(|s| portcullis_sig::sig_from_base64(s.trim()).ok())
        .unwrap_or(raw);
    if rec.source == "side-load" {
        let signer = trust.verify_local_publisher(&text, &der)?;
        if content::hex(&signer) != rec.publisher {
            return Err("local renderer publisher changed".into());
        }
        return Ok(rec.source.clone());
    }
    let cats = crate::catalogs::all(state);
    let cat = crate::catalogs::of_source(&cats, &rec.source)
        .ok_or("renderer catalog no longer trusted")?;
    let local = cat.client.local()?;
    let release = local
        .releases
        .iter()
        .find(|r| {
            r.id == rec.id
                && r.version == rec.version
                && r.arch == rec.arch
                && r.archive_sha256 == rec.archive_sha256
                && r.manifest.as_bytes() == text
        })
        .ok_or("renderer title missing from verified catalog")?;
    if local.is_revoked(&rec.id, &rec.version) || !cat.proven(&local, release) {
        return Err("renderer title no longer authorized by catalog".into());
    }
    let anchor = if let Some(source) = &cat.source {
        let publisher = local
            .publishers
            .iter()
            .find(|p| p.id == rec.publisher && p.id == release.publisher)
            .ok_or("unknown catalog publisher")?;
        let mut keys = publisher.past_keys.clone();
        keys.push(publisher.key.clone());
        let signer = portcullis_sig::verify_trusted_publisher(&text, &der, &keys)
            .map_err(|_| "untrusted catalog title signature")?;
        if content::hex(&signer) != release.signer {
            return Err("release signer differs from catalog".into());
        }
        source.root_sha256.clone()
    } else {
        let root = cat.client.root()?;
        let key = root
            .key(&rec.publisher)
            .filter(|_| rec.publisher == release.signer)
            .ok_or("renderer platform signer retired")?;
        portcullis_sig::verify_one(&text, &der, &key.pem)
            .map_err(|_| "untrusted platform title signature")?;
        let signer = trust.verify_local_publisher(&text, &der)?;
        if content::hex(&signer) != rec.publisher {
            return Err("platform renderer publisher changed".into());
        }
        String::from_utf8(bounded(
            opened(&cat.client.dir.join("origin.sha256")).map_err(msg)?,
            64,
        )?)
        .map_err(msg)?
    };
    let hash = opifex_catalog::unhex32(&anchor).ok_or("invalid renderer catalog anchor")?;
    Ok(format!("catalog:sha256:{}", content::hex(&hash)))
}

/// Called under the exclusive revision lock, before publishing the journal.
pub(crate) fn pin(
    root: &Path,
    state: &Path,
    tree: &Path,
    rec: &Record,
    revision: &str,
    trust: &portcullis_trust::Trust,
) -> Result<()> {
    let (dep, digest) = declaration(tree, rec)?.ok_or("staged renderer declaration disappeared")?;
    authority(
        state,
        &dep,
        &release_source(tree, state, rec, trust)?,
        &rec.publisher,
        &rec.id,
        Use::Release,
    )?;
    let base = store(state);
    private_dir(&base)?;
    let cas = base.join("objects");
    let pins = base.join("revisions");
    private_dir(&cas)?;
    private_dir(&pins)?;
    let object = cas.join(content::hex(&digest));
    // A private declaration must prove that these bytes shipped in this
    // title, even when another release has already interned the same digest.
    let source = if dep.mode == RendererMode::TitlePrivate {
        Some(verified_reader(&tree.join("renderer.f3x"), &digest)?)
    } else if object.try_exists().map_err(msg)? {
        None
    } else {
        Some(verified_reader(
            &root.join("apps").join(&dep.namespace).join("renderer.f3x"),
            &digest,
        )?)
    };
    if !object.try_exists().map_err(msg)? {
        let bytes = bounded(source.ok_or("missing renderer dependency")?, MAX_ARTIFACT)?;
        if Sha256::digest(&bytes)[..] != digest[..] {
            return Err("renderer changed while staging".into());
        }
        // The store is root-private and all mutations hold the switch lock.
        let tmp = cas.join(".writing");
        match fs::remove_file(&tmp) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(msg(e)),
        }
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o400)
            .open(&tmp)
            .map_err(msg)?;
        f.write_all(&bytes)
            .and_then(|_| f.sync_all())
            .map_err(msg)?;
        fs::rename(&tmp, &object).map_err(msg)?;
        sync(&cas)?;
    }
    verified_reader(&object, &digest)?;
    let link = pins.join(revision);
    match fs::hard_link(&object, &link) {
        Ok(()) => sync(&pins),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            verified_reader(&link, &digest).map(drop)
        }
        Err(e) => Err(msg(e)),
    }
}

/// Capability handed to one renderer generation by its supervisor.
pub struct Pinned {
    pub file: File,
    pub digest: [u8; 32],
    pub namespace: String,
}

/// Resolve the kernel's read-only lower mount for an already attested jail.
/// Older built-in-only packages may have no Opifex revision receipt.
pub fn for_mounted_title(app_id: &str, jail: &Path) -> Result<Option<Pinned>> {
    let root = Path::new("/var/lib/atrium");
    let tree = root.join("apps").join(app_id);
    let _lock = portcullis_mounts::revision_lock(root, false).map_err(msg)?;
    // Read the host-owned installed tree, never a file in the live jail.
    let state = Path::new(portcullis_trust::OPIFEX_STATE);
    let text = bounded(opened(&tree.join("atrium.toml")).map_err(msg)?, 1024 * 1024)?;
    let m = Manifest::from_str(std::str::from_utf8(&text).map_err(msg)?)
        .map_err(|e| format!("{e:?}"))?;
    if m.app.id != app_id {
        return Err("title mount identity mismatch".into());
    }
    if artifact(&m).is_none() {
        return Ok(None);
    }
    let mounts = portcullis_mounts::sys::mounts().ok_or("missing kernel mount census")?;
    let mut lower = mounts
        .iter()
        .filter(|m| m.at == jail && m.from == tree && m.kind == Path::new("nullfs"));
    let mount = lower.next().ok_or("missing title lower mount")?;
    if lower.next().is_some() || !mount.read_only {
        return Err("ambiguous or writable title lower mount".into());
    }
    let receipt = portcullis_mounts::mounted_revision(mount);
    let current = revision::at(&tree, state)?
        .map(|r| revision::key(&r))
        .transpose()?;
    if receipt != current {
        return Err("mounted revision differs from installed title".into());
    }
    let expected = receipt.ok_or("extension requires a stamped lower mount")?;
    open_locked(
        root,
        state,
        app_id,
        &expected,
        &portcullis_trust::Trust::load(),
    )
    .map(Some)
}

/// Only the trusted launcher calls this with the selected installed app.
/// The returned read-only descriptor survives later rollback and collection.
pub fn open_release(
    root: &Path,
    state: &Path,
    app_id: &str,
    expected_revision: &str,
    trust: &portcullis_trust::Trust,
) -> Result<Pinned> {
    if !portcullis_toml::validate::is_valid_app_id(app_id) || app_id.len() > 128 {
        return Err("invalid title".into());
    }
    let _lock = portcullis_mounts::revision_lock(root, false).map_err(msg)?;
    open_locked(root, state, app_id, expected_revision, trust)
}

fn open_locked(
    root: &Path,
    state: &Path,
    app_id: &str,
    expected_revision: &str,
    trust: &portcullis_trust::Trust,
) -> Result<Pinned> {
    if state.join(revision::JOURNAL).try_exists().map_err(msg)? {
        return Err("package activation in progress".into());
    }
    let tree = root.join("apps").join(app_id);
    let rec = revision::at(&tree, state)?.ok_or("no verified title revision")?;
    if rec.id != app_id
        || portcullis_trust::is_dev(app_id)
        || revision::key(&rec)? != expected_revision
    {
        return Err("release identity mismatch".into());
    }
    let (dep, digest) = declaration(&tree, &rec)?.ok_or("title has no renderer dependency")?;
    authority(
        state,
        &dep,
        &release_source(&tree, state, &rec, trust)?,
        &rec.publisher,
        app_id,
        Use::Release,
    )?;
    Ok(Pinned {
        file: verified_reader(
            &store(state).join("revisions").join(expected_revision),
            &digest,
        )?,
        digest,
        namespace: dep.namespace,
    })
}

/// Resolve a signed dev build for a project identity supplied by the trusted
/// workspace launcher. An editor publisher or a release grant cannot supply
/// that identity. Production Play and preview require this broker binding.
pub fn open_project(
    root: &Path,
    state: &Path,
    app_id: &str,
    project: [u8; 32],
    purpose: Use,
    trust: &portcullis_trust::Trust,
) -> Result<(File, [u8; 32])> {
    pin_project(root, state, app_id, project, purpose, trust).map(|p| (p.file, p.digest))
}

/// The namespace, digest and descriptor all come from the same authorized
/// machine-signed project manifest while the revision lock is held.
pub fn pin_project(
    root: &Path,
    state: &Path,
    app_id: &str,
    project: [u8; 32],
    purpose: Use,
    trust: &portcullis_trust::Trust,
) -> Result<Pinned> {
    if purpose == Use::Release
        || !portcullis_trust::is_dev(app_id)
        || !portcullis_toml::validate::is_valid_app_id(app_id)
        || app_id.len() > 128
    {
        return Err("invalid dev launch identity".into());
    }
    let _lock = portcullis_mounts::revision_lock(root, false).map_err(msg)?;
    let tree = root.join("apps").join(app_id);
    let bytes = bounded(opened(&tree.join("atrium.toml")).map_err(msg)?, 1024 * 1024)?;
    let text = std::str::from_utf8(&bytes).map_err(msg)?;
    let m = Manifest::from_str(text).map_err(|e| format!("{e:?}"))?;
    if m.app.id != app_id
        || !matches!(
            m.capabilities.graphics.as_deref(),
            Some("fresco" | "fresco-socket" | "vulkan" | "vulkan-socket")
        )
    {
        return Err("dev manifest identity or graphics grant mismatch".into());
    }
    let publisher = trust
        .verify_publisher(&tree, text, portcullis_trust::Demand::Required)?
        .ok_or("unsigned dev launch")?;
    let dep = artifact(&m).ok_or("project has no renderer declaration")?;
    let source = format!("project:{}", content::hex(&project));
    let digest = authority(
        state,
        dep,
        &source,
        &content::hex(&publisher),
        app_id,
        purpose,
    )?;
    let path = match dep.mode {
        RendererMode::TitlePrivate => tree.join("renderer.f3x"),
        _ => root.join("apps").join(&dep.namespace).join("renderer.f3x"),
    };
    Ok(Pinned {
        file: verified_reader(&path, &digest)?,
        digest,
        namespace: dep.namespace.clone(),
    })
}

/// Collect unreferenced revision links while the caller holds the switch lock.
/// Open worker, device or presentation descriptors retain the unlinked inode.
pub(crate) fn collect(state: &Path, keep: &BTreeSet<String>) -> Result<()> {
    let base = store(state);
    if !base.try_exists().map_err(msg)? {
        return Ok(());
    }
    let pins = base.join("revisions");
    private_dir(&pins)?;
    for e in fs::read_dir(&pins).map_err(msg)? {
        let e = e.map_err(msg)?;
        if !keep.contains(
            e.file_name()
                .to_str()
                .ok_or("invalid renderer revision link")?,
        ) {
            fs::remove_file(e.path()).map_err(msg)?;
        }
    }
    sync(&pins)?;
    let cas = base.join("objects");
    private_dir(&cas)?;
    for e in fs::read_dir(&cas).map_err(msg)? {
        let e = e.map_err(msg)?;
        if e.metadata().map_err(msg)?.nlink() == 1 {
            fs::remove_file(e.path()).map_err(msg)?;
        }
    }
    sync(&cas)
}
