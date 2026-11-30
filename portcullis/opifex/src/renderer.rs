//! Installed renderer dependencies are pinned before the Opifex switch journal.
//! A revision link, a running worker generation lease, and a held GPU/output
//! lease are independent owners of the same immutable inode. Collection never
//! truncates or unlinks a referenced object.
use crate::{content, installed::Record, revision};
use portcullis_toml::{
    schema::{RendererDependency, RendererMode},
    Manifest,
};
use serde::{Deserialize, Serialize};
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
const MAX_AUTHORITY_BYTES: usize = 65536;
const MAX_KEYS: usize = 8;
const MAX_WITHDRAWN_GRANTS: usize = 4096;
const MAX_WITHDRAWN_PACKAGES: usize = 1024;
const MAX_ACTIVE_LEASES: usize = 4096;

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

/// Effective point of a vendor withdrawal or key retirement for generations
/// already admitted before the authority snapshot changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActiveWorkerPolicy {
    /// Already-admitted generations may finish until closed; new launches and
    /// rollbacks are refused immediately.
    #[default]
    FinishCurrent,
    /// Already-running generations must be terminated when authority is re-evaluated.
    TerminateRunning,
}

/// Decision returned when re-evaluating current authority for a running worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveWorkerDecision {
    /// Still authorized under the current authority snapshot.
    Continue,
    /// No longer authorized for new launches, but the current authority declares
    /// `finish-current` for already-admitted generations.
    FinishCurrent { reason: String },
    /// Must be terminated immediately (`terminate-running`, or snapshot cannot be trusted).
    Terminate { reason: String },
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authority {
    #[serde(default)]
    namespace: Option<String>,
    vendor: String,
    package_keys: Vec<String>,
    grant_keys: Vec<String>,
    expires: u64,
    #[serde(default)]
    key_epoch: u64,
    #[serde(default)]
    active_workers: ActiveWorkerPolicy,
    /// Whether the vendor permits editor `preview` launches under this authority.
    #[serde(default = "default_true")]
    allow_preview: bool,
    /// Whether the vendor permits `development` (Play/debug) launches under this authority.
    #[serde(default = "default_true")]
    allow_development: bool,
    #[serde(default)]
    withdrawn: BTreeSet<String>,
    /// Withdrawn extension package digests (`sha256:<64 hex>` or `<64 hex>`),
    /// blocking both `public` and `shared` releases referencing those bytes.
    #[serde(default)]
    withdrawn_packages: BTreeSet<String>,
}

struct ParsedAuthority {
    vendor: String,
    package_keys: Vec<String>,
    grant_keys: Vec<String>,
    expires: u64,
    key_epoch: u64,
    active_workers: ActiveWorkerPolicy,
    allow_preview: bool,
    allow_development: bool,
    withdrawn_grants: BTreeSet<[u8; 32]>,
    withdrawn_packages: BTreeSet<[u8; 32]>,
}

fn parse_digest32(entry: &str) -> Option<[u8; 32]> {
    let hex = entry.strip_prefix("sha256:").unwrap_or(entry);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    opifex_catalog::unhex32(hex)
}

fn parse_authority(raw: &[u8], namespace: &str) -> Result<ParsedAuthority> {
    let text = std::str::from_utf8(raw).map_err(msg)?;
    let policy: Authority = toml::from_str(text).map_err(msg)?;
    if let Some(ns) = &policy.namespace {
        if ns != namespace {
            return Err("renderer authority namespace mismatch".into());
        }
    }
    if policy.vendor.is_empty()
        || policy.package_keys.is_empty()
        || policy.package_keys.len() > MAX_KEYS
        || policy.grant_keys.len() > MAX_KEYS
        || policy.withdrawn.len() > MAX_WITHDRAWN_GRANTS
        || policy.withdrawn_packages.len() > MAX_WITHDRAWN_PACKAGES
    {
        return Err("expired or invalid renderer authority snapshot".into());
    }
    let withdrawn_grants = policy
        .withdrawn
        .iter()
        .map(|entry| {
            opifex_catalog::unhex32(entry)
                .filter(|_| entry.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("invalid renderer withdrawal digest")
        })
        .collect::<std::result::Result<BTreeSet<_>, _>>()
        .map_err(msg)?;
    let withdrawn_packages = policy
        .withdrawn_packages
        .iter()
        .map(|entry| parse_digest32(entry).ok_or("invalid renderer package withdrawal digest"))
        .collect::<std::result::Result<BTreeSet<_>, _>>()
        .map_err(msg)?;
    Ok(ParsedAuthority {
        vendor: policy.vendor,
        package_keys: policy.package_keys,
        grant_keys: policy.grant_keys,
        expires: policy.expires,
        key_epoch: policy.key_epoch,
        active_workers: policy.active_workers,
        allow_preview: policy.allow_preview,
        allow_development: policy.allow_development,
        withdrawn_grants,
        withdrawn_packages,
    })
}

fn load_authority(state: &Path, namespace: &str) -> Result<ParsedAuthority> {
    if namespace.len() > 128 || !portcullis_toml::validate::is_valid_app_id(namespace) {
        return Err("invalid renderer namespace".into());
    }
    let raw = bounded(
        opened(
            &state
                .join("renderer-authorities")
                .join(format!("{namespace}.toml")),
        )
        .map_err(msg)?,
        MAX_AUTHORITY_BYTES,
    )?;
    let parsed = parse_authority(&raw, namespace)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(msg)?
        .as_secs();
    if now >= parsed.expires {
        return Err("expired or invalid renderer authority snapshot".into());
    }
    Ok(parsed)
}

/// Atomically install or rotate an operator-provisioned authority snapshot for
/// `namespace`. Preserves the stable vendor identity and enforces monotonic
/// `key_epoch` against any previously installed snapshot so rollback to an
/// older pre-withdrawal or pre-recovery snapshot is refused.
pub fn install_authority(state: &Path, namespace: &str, raw_toml: &[u8]) -> Result<u64> {
    if namespace.len() > 128 || !portcullis_toml::validate::is_valid_app_id(namespace) {
        return Err("invalid renderer namespace".into());
    }
    if raw_toml.len() > MAX_AUTHORITY_BYTES {
        return Err("renderer authority snapshot exceeds limit".into());
    }
    let next = parse_authority(raw_toml, namespace)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(msg)?
        .as_secs();
    if now >= next.expires {
        return Err("expired renderer authority snapshot".into());
    }
    fs::create_dir_all(state).map_err(msg)?;
    let dir = state.join("renderer-authorities");
    private_dir(&dir)?;
    let dest = dir.join(format!("{namespace}.toml"));
    if dest.try_exists().map_err(msg)? {
        let prev_raw = bounded(opened(&dest).map_err(msg)?, MAX_AUTHORITY_BYTES)?;
        let prev = parse_authority(&prev_raw, namespace)?;
        if next.vendor != prev.vendor {
            return Err("renderer authority vendor identity changed".into());
        }
        if next.key_epoch < prev.key_epoch {
            return Err("renderer authority key_epoch regressed".into());
        }
    }
    let tmp = dir.join(format!(".{namespace}.{}.tmp", random_hex16()?));
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(msg)?;
    if let Err(e) = f.write_all(raw_toml).and_then(|_| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(msg(e));
    }
    if let Err(e) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(msg(e));
    }
    sync(&dir)?;
    Ok(next.key_epoch)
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

fn random_hex16() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(msg)?;
    Ok(content::hex(&bytes))
}

fn signature(sig: Option<&String>, bytes: &[u8], keys: &[String]) -> Result<()> {
    let encoded = sig
        .filter(|s| s.len() <= 128)
        .ok_or("missing or oversized renderer signature")?;
    let der = portcullis_sig::sig_from_base64(encoded).map_err(|_| "invalid renderer signature")?;
    portcullis_sig::verify_trusted(bytes, &der, keys)
        .map_err(|_| "untrusted renderer signature".into())
}

struct EvaluatedAuthority {
    digest: [u8; 32],
    vendor: Option<String>,
    active_workers: ActiveWorkerPolicy,
    key_epoch: u64,
}

fn verify_against_policy(
    policy: &ParsedAuthority,
    dep: &RendererDependency,
    digest: &[u8; 32],
    source: &str,
    publisher: &str,
    title: &str,
    purpose: Use,
    now: u64,
) -> Result<()> {
    if policy.withdrawn_packages.contains(digest) {
        return Err("withdrawn renderer package".into());
    }
    match purpose {
        Use::Preview if !policy.allow_preview => {
            return Err("preview use not permitted by vendor authority".into());
        }
        Use::Development if !policy.allow_development => {
            return Err("development use not permitted by vendor authority".into());
        }
        _ => (),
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
            if policy
                .withdrawn_grants
                .contains(&<[u8; 32]>::from(Sha256::digest(&grant)))
            {
                return Err("withdrawn renderer grant".into());
            }
            signature(dep.grant_signature.as_ref(), &grant, &policy.grant_keys)?;
        }
        RendererMode::Public if dep.grant_signature.is_some() || dep.expires.is_some() => {
            return Err("public package carries a title grant".into())
        }
        _ => (),
    }
    Ok(())
}

fn authority(
    state: &Path,
    dep: &RendererDependency,
    source: &str,
    publisher: &str,
    title: &str,
    purpose: Use,
) -> Result<EvaluatedAuthority> {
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
        return Ok(EvaluatedAuthority {
            digest,
            vendor: None,
            active_workers: ActiveWorkerPolicy::FinishCurrent,
            key_epoch: 0,
        });
    }
    let policy = load_authority(state, &dep.namespace)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(msg)?
        .as_secs();
    verify_against_policy(&policy, dep, &digest, source, publisher, title, purpose, now)?;
    Ok(EvaluatedAuthority {
        digest,
        vendor: Some(policy.vendor),
        active_workers: policy.active_workers,
        key_epoch: policy.key_epoch,
    })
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
    let eval = authority(
        state,
        &dep,
        &release_source(tree, state, rec, trust)?,
        &rec.publisher,
        &rec.id,
        Use::Release,
    )?;
    if eval.digest != digest {
        return Err("renderer digest mismatch".into());
    }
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

/// Immutable facts recorded when a renderer generation is admitted, enabling
/// live re-evaluation against updated authority snapshots while the worker runs.
#[derive(Clone, Debug)]
pub struct GenerationReceipt {
    pub revision: Option<String>,
    pub namespace: String,
    pub digest: [u8; 32],
    pub mode: RendererMode,
    pub vendor: Option<String>,
    pub source: String,
    pub publisher: String,
    pub title: String,
    pub purpose: Use,
    pub dep: RendererDependency,
    pub active_workers: ActiveWorkerPolicy,
    pub key_epoch: u64,
}

/// Re-evaluate current vendor authority for an already-admitted running worker.
pub fn evaluate_active_worker(state: &Path, receipt: &GenerationReceipt) -> ActiveWorkerDecision {
    if receipt.mode == RendererMode::TitlePrivate {
        return ActiveWorkerDecision::Continue;
    }
    let policy = match load_authority(state, &receipt.namespace) {
        Ok(p) => p,
        Err(reason) => return ActiveWorkerDecision::Terminate { reason },
    };
    let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs(),
        Err(e) => {
            return ActiveWorkerDecision::Terminate {
                reason: e.to_string(),
            }
        }
    };
    let verdict = if receipt.vendor.as_deref() != Some(policy.vendor.as_str()) {
        Err("renderer authority vendor identity changed".into())
    } else {
        verify_against_policy(
            &policy,
            &receipt.dep,
            &receipt.digest,
            &receipt.source,
            &receipt.publisher,
            &receipt.title,
            receipt.purpose,
            now,
        )
    };
    match verdict {
        Ok(()) => ActiveWorkerDecision::Continue,
        Err(reason) => match policy.active_workers {
            ActiveWorkerPolicy::FinishCurrent => ActiveWorkerDecision::FinishCurrent { reason },
            ActiveWorkerPolicy::TerminateRunning => ActiveWorkerDecision::Terminate { reason },
        },
    }
}

/// Lifetime domain of an independent artifact lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseKind {
    /// A running renderer worker generation.
    Generation,
    /// A pending GPU job or compositor output import that may outlive the worker
    /// and outlive installed/rollback revisions across successive upgrades.
    Output,
}

impl LeaseKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Generation => "gen",
            Self::Output => "out",
        }
    }
}

/// Independent, durable reference to a verified immutable renderer object in
/// `renderer-store/objects/`. Holds both a hard link in `renderer-store/leases/`
/// (preventing GC from unlinking the object until retired) and a verified
/// read-only descriptor.
pub struct ArtifactLease {
    pub file: File,
    pub digest: [u8; 32],
    pub namespace: String,
    pub kind: LeaseKind,
    root: PathBuf,
    state: PathBuf,
    link_path: Option<PathBuf>,
}

impl ArtifactLease {
    /// Derive an independent output/device lease from an active generation (or
    /// existing lease) so compositor imports and pending GPU jobs track their
    /// lifetimes separately from the worker generation and installed revisions.
    pub fn derive_output_lease(&self) -> Result<ArtifactLease> {
        create_lease(
            &self.root,
            &self.state,
            &self.digest,
            &self.namespace,
            LeaseKind::Output,
        )
    }

    /// Explicitly retire this lease, removing its store link so GC may collect
    /// the underlying object once no other installed, rollback, generation, or
    /// output references remain.
    pub fn retire(mut self) -> Result<()> {
        self.remove_link()
    }

    fn remove_link(&mut self) -> Result<()> {
        let Some(path) = self.link_path.take() else {
            return Ok(());
        };
        let _lock = portcullis_mounts::revision_lock(&self.root, true).map_err(msg)?;
        match fs::remove_file(&path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(msg(e)),
        }
        if let Some(dir) = path.parent() {
            sync(dir)?;
        }
        Ok(())
    }
}

impl Drop for ArtifactLease {
    fn drop(&mut self) {
        let _ = self.remove_link();
    }
}

fn create_lease(
    root: &Path,
    state: &Path,
    digest: &[u8; 32],
    namespace: &str,
    kind: LeaseKind,
) -> Result<ArtifactLease> {
    let _lock = portcullis_mounts::revision_lock(root, true).map_err(msg)?;
    let base = store(state);
    private_dir(&base)?;
    let cas = base.join("objects");
    let leases = base.join("leases");
    private_dir(&cas)?;
    private_dir(&leases)?;
    let count = fs::read_dir(&leases).map_err(msg)?.count();
    if count >= MAX_ACTIVE_LEASES {
        return Err("too many active renderer artifact leases".into());
    }
    let object = cas.join(content::hex(digest));
    let file = verified_reader(&object, digest)?;
    let link_path = leases.join(format!("{}-{}", kind.prefix(), random_hex16()?));
    fs::hard_link(&object, &link_path).map_err(msg)?;
    sync(&leases)?;
    Ok(ArtifactLease {
        file,
        digest: *digest,
        namespace: namespace.to_string(),
        kind,
        root: root.to_path_buf(),
        state: state.to_path_buf(),
        link_path: Some(link_path),
    })
}

/// Capability handed to one renderer generation by its supervisor.
#[derive(Debug)]
pub struct Pinned {
    pub file: File,
    pub digest: [u8; 32],
    pub namespace: String,
    pub receipt: GenerationReceipt,
}

impl Pinned {
    /// Acquire a durable running-generation lease retaining the verified
    /// immutable object across subsequent title upgrades and rollbacks.
    pub fn acquire_generation_lease(&self, root: &Path, state: &Path) -> Result<ArtifactLease> {
        create_lease(root, state, &self.digest, &self.namespace, LeaseKind::Generation)
    }

    /// Acquire a durable device/output lease whose lifetime is tracked
    /// independently from the worker generation and installed revisions.
    pub fn acquire_output_lease(&self, root: &Path, state: &Path) -> Result<ArtifactLease> {
        create_lease(root, state, &self.digest, &self.namespace, LeaseKind::Output)
    }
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
    let source = release_source(&tree, state, &rec, trust)?;
    let eval = authority(state, &dep, &source, &rec.publisher, app_id, Use::Release)?;
    if eval.digest != digest {
        return Err("renderer digest mismatch".into());
    }
    let namespace = dep.namespace.clone();
    let mode = dep.mode;
    Ok(Pinned {
        file: verified_reader(
            &store(state).join("revisions").join(expected_revision),
            &digest,
        )?,
        digest,
        namespace: namespace.clone(),
        receipt: GenerationReceipt {
            revision: Some(expected_revision.to_string()),
            namespace,
            digest,
            mode,
            vendor: eval.vendor,
            source,
            publisher: rec.publisher,
            title: app_id.to_string(),
            purpose: Use::Release,
            dep,
            active_workers: eval.active_workers,
            key_epoch: eval.key_epoch,
        },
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
    let publisher_hex = content::hex(&publisher);
    let dep = artifact(&m).ok_or("project has no renderer declaration")?;
    let source = format!("project:{}", content::hex(&project));
    let eval = authority(state, dep, &source, &publisher_hex, app_id, purpose)?;
    let digest = eval.digest;
    let file = match dep.mode {
        RendererMode::TitlePrivate => verified_reader(&tree.join("renderer.f3x"), &digest)?,
        _ => {
            let pkg_path = root.join("apps").join(&dep.namespace).join("renderer.f3x");
            match verified_reader(&pkg_path, &digest) {
                Ok(f) => f,
                Err(_) => {
                    let cached = store(state).join("objects").join(content::hex(&digest));
                    verified_reader(&cached, &digest)?
                }
            }
        }
    };
    Ok(Pinned {
        file,
        digest,
        namespace: dep.namespace.clone(),
        receipt: GenerationReceipt {
            revision: None,
            namespace: dep.namespace.clone(),
            digest,
            mode: dep.mode,
            vendor: eval.vendor,
            source,
            publisher: publisher_hex,
            title: app_id.to_string(),
            purpose,
            dep: dep.clone(),
            active_workers: eval.active_workers,
            key_epoch: eval.key_epoch,
        },
    })
}

/// Structured outcome for project preview / development launch resolution.
/// Distinguishes explicit unsupported preview/development from hard verification
/// failures so callers record unsupported preview as a valid outcome instead of
/// silently falling back or leaking another project's grant.
#[derive(Debug)]
pub enum ProjectLaunchOutcome {
    /// Project is explicitly authorized for this purpose and holds the verified
    /// read-only artifact capability.
    Authorized(Pinned),
    /// Preview or development use of this extension is explicitly unsupported
    /// (for example: no launcher-attested project binding, vendor authority
    /// disallows preview/development, or the manifest carries no grant for this
    /// non-release purpose).
    Unsupported { reason: String },
}

/// Resolve a project preview or development launch, recording unsupported
/// preview as an explicit valid outcome while failing closed (`Err`) on
/// tampering, cross-project token mismatch, unsigned dev builds, expired or
/// withdrawn authority, or forged vendor signatures.
pub fn resolve_project_launch(
    root: &Path,
    state: &Path,
    app_id: &str,
    project: Option<[u8; 32]>,
    purpose: Use,
    trust: &portcullis_trust::Trust,
) -> Result<ProjectLaunchOutcome> {
    if purpose == Use::Release
        || !portcullis_trust::is_dev(app_id)
        || !portcullis_toml::validate::is_valid_app_id(app_id)
        || app_id.len() > 128
    {
        return Err("invalid dev launch identity".into());
    }
    let Some(project) = project else {
        return Ok(ProjectLaunchOutcome::Unsupported {
            reason: format!(
                "{} launch requires a launcher-attested project identity binding",
                purpose.name()
            ),
        });
    };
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
    let publisher_hex = content::hex(&publisher);
    let dep = artifact(&m).ok_or("project has no renderer declaration")?;
    let expected_project = content::hex(&project);

    // If a shared/public vendor authority explicitly disallows this purpose,
    // record it as an explicit unsupported outcome rather than a silent fallback.
    if dep.mode != RendererMode::TitlePrivate {
        let policy = load_authority(state, &dep.namespace)?;
        if purpose == Use::Preview && !policy.allow_preview {
            return Ok(ProjectLaunchOutcome::Unsupported {
                reason: "preview use not permitted by vendor authority".into(),
            });
        }
        if purpose == Use::Development && !policy.allow_development {
            return Ok(ProjectLaunchOutcome::Unsupported {
                reason: "development use not permitted by vendor authority".into(),
            });
        }
    }

    // A manifest that carries no project/purpose preview grant yet (e.g., an
    // ungranted shared preview or a release-only manifest) is an explicit
    // unsupported preview outcome, provided it does not claim another project's token.
    if dep.project.is_none() && dep.purpose.is_none() && dep.grant_signature.is_none() && dep.mode == RendererMode::Shared {
        return Ok(ProjectLaunchOutcome::Unsupported {
            reason: format!("no vendor {} grant provisioned for this project", purpose.name()),
        });
    }
    if dep.project.as_deref() == Some(expected_project.as_str())
        && dep.purpose.is_some()
        && dep.purpose.as_deref() != Some(purpose.name())
    {
        return Ok(ProjectLaunchOutcome::Unsupported {
            reason: format!(
                "project grant is scoped to {:?}, not {:?}",
                dep.purpose.as_deref().unwrap_or(""),
                purpose.name()
            ),
        });
    }

    let source = format!("project:{expected_project}");
    let eval = authority(state, dep, &source, &publisher_hex, app_id, purpose)?;
    let digest = eval.digest;
    let file = match dep.mode {
        RendererMode::TitlePrivate => verified_reader(&tree.join("renderer.f3x"), &digest)?,
        _ => {
            let pkg_path = root.join("apps").join(&dep.namespace).join("renderer.f3x");
            match verified_reader(&pkg_path, &digest) {
                Ok(f) => f,
                Err(_) => {
                    let cached = store(state).join("objects").join(content::hex(&digest));
                    verified_reader(&cached, &digest)?
                }
            }
        }
    };
    Ok(ProjectLaunchOutcome::Authorized(Pinned {
        file,
        digest,
        namespace: dep.namespace.clone(),
        receipt: GenerationReceipt {
            revision: None,
            namespace: dep.namespace.clone(),
            digest,
            mode: dep.mode,
            vendor: eval.vendor,
            source,
            publisher: publisher_hex,
            title: app_id.to_string(),
            purpose,
            dep: dep.clone(),
            active_workers: eval.active_workers,
            key_epoch: eval.key_epoch,
        },
    }))
}

/// Record the exact verified `[bundle.renderer]` declaration (and private
/// `renderer.f3x` payload for `TitlePrivate` releases) into an un-signed export
/// staging tree before external signing and packing (`opifex::app::pack`).
///
/// Signing authority stays strictly outside project scripts and the exporter:
/// this function never accepts or uses any signing key, refuses `dev.` app IDs
/// and non-release project/preview fields, verifies artifact bytes against the
/// immutable digest, and validates the resulting manifest schema.
pub fn write_export_declaration(
    tree: &Path,
    dep: &RendererDependency,
    artifact_source: Option<&Path>,
) -> Result<[u8; 32]> {
    if dep.project.is_some() || dep.purpose.is_some() {
        return Err("exported release cannot carry project preview or development fields".into());
    }
    if dep.namespace.len() > 128 || !portcullis_toml::validate::is_valid_app_id(&dep.namespace) {
        return Err("invalid renderer namespace".into());
    }
    let digest = portcullis_toml::layer::content_digest(&dep.digest)
        .ok_or("invalid immutable renderer digest")?;
    let manifest_path = tree.join("atrium.toml");
    let raw_manifest = bounded(opened(&manifest_path).map_err(msg)?, 1024 * 1024)?;
    let text = std::str::from_utf8(&raw_manifest).map_err(msg)?;
    let existing = Manifest::from_str(text).map_err(|e| format!("{e:?}"))?;
    if portcullis_trust::is_dev(&existing.app.id) {
        return Err("exported release cannot use a dev.* app identity".into());
    }
    if !matches!(
        existing.capabilities.graphics.as_deref(),
        Some("fresco" | "fresco-socket" | "vulkan" | "vulkan-socket")
    ) {
        return Err("exported renderer release requires a graphics grant".into());
    }

    match dep.mode {
        RendererMode::TitlePrivate => {
            if dep.package_signature.is_some()
                || dep.grant_signature.is_some()
                || dep.expires.is_some()
            {
                return Err("private renderer carries vendor activation fields".into());
            }
            let src = artifact_source.ok_or("title-private export requires renderer.f3x bytes")?;
            let bytes = bounded(opened(src).map_err(msg)?, MAX_ARTIFACT)?;
            if Sha256::digest(&bytes)[..] != digest[..] {
                return Err("exported renderer bytes differ from declared digest".into());
            }
            let dst = tree.join("renderer.f3x");
            let tmp = tree.join(format!(".renderer.{}.tmp", random_hex16()?));
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o644)
                .open(&tmp)
                .map_err(msg)?;
            if let Err(e) = f.write_all(&bytes).and_then(|_| f.sync_all()) {
                let _ = fs::remove_file(&tmp);
                return Err(msg(e));
            }
            if let Err(e) = fs::rename(&tmp, &dst) {
                let _ = fs::remove_file(&tmp);
                return Err(msg(e));
            }
        }
        RendererMode::Shared => {
            if dep.package_signature.is_none()
                || dep.grant_signature.is_none()
                || dep.expires.is_none()
            {
                return Err("shared renderer export requires package signature, grant signature, and expiry".into());
            }
            if let Some(src) = artifact_source {
                verified_reader(src, &digest)?;
            }
            if tree.join("renderer.f3x").try_exists().map_err(msg)? {
                return Err("shared renderer export must not bundle a private renderer.f3x".into());
            }
        }
        RendererMode::Public => {
            if dep.package_signature.is_none() {
                return Err("public renderer export requires vendor package signature".into());
            }
            if dep.grant_signature.is_some() || dep.expires.is_some() {
                return Err("public renderer export cannot carry a title grant".into());
            }
            if let Some(src) = artifact_source {
                verified_reader(src, &digest)?;
            }
            if tree.join("renderer.f3x").try_exists().map_err(msg)? {
                return Err("public renderer export must not bundle a private renderer.f3x".into());
            }
        }
    }

    let mut doc: toml::Table = toml::from_str(text).map_err(msg)?;
    let bundle = doc
        .entry("bundle")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or("manifest [bundle] is not a table")?;
    let dep_val = toml::Value::try_from(dep).map_err(msg)?;
    bundle.insert("renderer".into(), dep_val);
    let updated = toml::to_string(&doc).map_err(msg)?;
    // Re-validate against the real Portcullis manifest schema before replacing atrium.toml.
    Manifest::from_str(&updated).map_err(|e| format!("{e:?}"))?;
    let tmp = tree.join(format!(".atrium.toml.{}.tmp", random_hex16()?));
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o644)
        .open(&tmp)
        .map_err(msg)?;
    if let Err(e) = f.write_all(updated.as_bytes()).and_then(|_| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(msg(e));
    }
    if let Err(e) = fs::rename(&tmp, &manifest_path) {
        let _ = fs::remove_file(&tmp);
        return Err(msg(e));
    }
    sync(tree)?;
    Ok(digest)
}

/// Collect unreferenced revision links while the caller holds the switch lock.
/// Objects still linked by an installed revision, rollback revision, mounted/
/// retired jail revision, active generation lease, or held GPU/output lease
/// have `nlink() > 1` and are retained until the last applicable reference retires.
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
