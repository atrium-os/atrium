//! Phase 4: Match-vs-`dev.` Identity Gate (`docs/spec/fabrica.md` §4.4,
//! `docs/spec/opifex.md` §10.5).
//!
//! Compares a locally rebuilt bundle against an expected published catalog
//! release:
//! - **Exact match on BOTH `content` AND `manifest` (and `id`, `version`, and
//!   verbatim `atrium.toml` bytes)** -> [`RebuildVerdict::VerifiedMatch`], safe
//!   to attach the published `atrium.toml.sig` and keep publisher identity.
//! - **Any mismatch** (modified binary, altered manifest capabilities, changed
//!   permissions, different version/id) -> [`RebuildVerdict::Diverged`] with
//!   exact file-level diffs from both `content.index` files. Calling
//!   [`prepare_dev_bundle`] rewrites `[app].id` to `dev.<tag>.<id>` (default
//!   `dev.local.<id>`), updates `[ipc].provides` if present, strips any
//!   `atrium.toml.sig`, re-indexes cleanly, validates with
//!   `portcullis_toml::validate`, and leaves the bundle unsigned so ONLY the
//!   machine's local dev publisher key can sign it.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use base64::Engine;

use crate::fetch::{create_dir_strict, sha256_hex, write_file_excl_nofollow};

/// Expected published release metadata against which a rebuild is checked.
#[derive(Debug, Clone)]
pub struct ExpectedRelease {
    pub id: String,
    pub version: String,
    /// Expected `sha256:<64 lower hex>` of `content.index`.
    pub content: String,
    /// Expected `sha256:<64 lower hex>` of `atrium.toml`.
    pub manifest: String,
    /// Exact bytes of the published `atrium.toml`.
    pub published_manifest_bytes: Vec<u8>,
    /// Detached signature bytes (`atrium.toml.sig`, base64 or raw DER).
    pub published_sig_bytes: Vec<u8>,
    /// Optional published `content.index` bytes for computing file-level diffs.
    pub published_index_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffKind {
    Added,
    Removed,
    Changed {
        expected_sha256: String,
        actual_sha256: String,
        expected_mode: u32,
        actual_mode: u32,
        expected_size: u64,
        actual_size: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub kind: DiffKind,
}

impl fmt::Display for FileDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            DiffKind::Added => write!(f, "+ {}", self.path),
            DiffKind::Removed => write!(f, "- {}", self.path),
            DiffKind::Changed {
                expected_sha256,
                actual_sha256,
                expected_mode,
                actual_mode,
                expected_size,
                actual_size,
            } => write!(
                f,
                "~ {} (expected mode={:04o} size={} sha={}, actual mode={:04o} size={} sha={})",
                self.path,
                expected_mode,
                expected_size,
                expected_sha256,
                actual_mode,
                actual_size,
                actual_sha256
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebuildVerdict {
    /// Both `content` AND `manifest` SHA-256 (and verbatim `atrium.toml` bytes)
    /// matched the expected published release.
    VerifiedMatch { package: opifex::sign::Package },
    /// The rebuild diverged in content, manifest, or package identity. Must NOT
    /// inherit publisher identity or `atrium.toml.sig`; downgrade via
    /// [`prepare_dev_bundle`].
    Diverged {
        rebuilt: opifex::sign::Package,
        expected_content: String,
        expected_manifest: String,
        content_differs: bool,
        manifest_differs: bool,
        id_or_version_differs: bool,
        file_diffs: Vec<FileDiff>,
    },
}

/// Output of [`prepare_dev_bundle`]: an unsigned, validated `dev.` bundle ready
/// to be signed ONLY by the machine's local dev publisher key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevBundle {
    pub id: String,
    pub version: String,
    pub content: String,
    pub manifest: String,
    pub dir: PathBuf,
}

fn is_valid_sha256_digest(s: &str) -> bool {
    portcullis_toml::layer::content_digest(s).is_some()
}

/// Phase 4 verification gate: compare a packed unsigned rebuild against an
/// [`ExpectedRelease`]. Requires BOTH `content` AND `manifest` SHA-256 equality
/// (plus verbatim `atrium.toml` equality) to return [`RebuildVerdict::VerifiedMatch`].
pub fn verify_rebuild(
    rebuilt_bundle_dir: &Path,
    expected: &ExpectedRelease,
) -> Result<RebuildVerdict, String> {
    if !is_valid_sha256_digest(&expected.content) {
        return Err(format!(
            "expected.content {:?}: invalid sha256:<64 hex> digest",
            expected.content
        ));
    }
    if !is_valid_sha256_digest(&expected.manifest) {
        return Err(format!(
            "expected.manifest {:?}: invalid sha256:<64 hex> digest",
            expected.manifest
        ));
    }
    if expected.published_manifest_bytes.len() as u64 > opifex::content::MAX_MANIFEST {
        return Err("expected published_manifest_bytes exceeds MAX_MANIFEST".into());
    }
    let pub_manifest_digest = format!("sha256:{}", sha256_hex(&expected.published_manifest_bytes));
    if pub_manifest_digest != expected.manifest {
        return Err(format!(
            "expected.published_manifest_bytes hashes to {}, does not match expected.manifest {}",
            pub_manifest_digest, expected.manifest
        ));
    }

    let rebuilt = opifex::sign::read(rebuilt_bundle_dir)?;
    let rebuilt_manifest_bytes = opifex::content::read_regular_nofollow(
        &rebuilt_bundle_dir.join(opifex::content::MANIFEST),
        opifex::content::MAX_MANIFEST,
    )?;
    // opifex::sign::read treats content.index as optional (manifest-only signing);
    // Phase 4 rebuild verification MUST require content.index to exist as a
    // regular non-symlink file matching rebuilt.content before VerifiedMatch.
    let actual_idx = opifex::content::read_regular_nofollow(
        &rebuilt_bundle_dir.join(opifex::content::CONTENT_INDEX),
        opifex::content::MAX_INDEX,
    )?;
    let actual_idx_str = std::str::from_utf8(&actual_idx)
        .map_err(|_| "rebuilt content.index is not UTF-8".to_string())?;
    if opifex::content::digest_text(actual_idx_str) != rebuilt.content {
        return Err("rebuilt content.index does not match rebuilt.content digest".into());
    }
    let _ = opifex::content::parse_index(actual_idx_str)?;

    let id_or_version_differs =
        rebuilt.id != expected.id || rebuilt.version != expected.version;
    let content_differs = rebuilt.content != expected.content;
    let manifest_differs = rebuilt.manifest != expected.manifest
        || rebuilt_manifest_bytes != expected.published_manifest_bytes;

    if !id_or_version_differs && !content_differs && !manifest_differs {
        return Ok(RebuildVerdict::VerifiedMatch { package: rebuilt });
    }

    let file_diffs = match &expected.published_index_bytes {
        Some(exp_idx) => {
            if exp_idx.len() as u64 > opifex::content::MAX_INDEX {
                return Err("expected published_index_bytes exceeds MAX_INDEX".into());
            }
            let exp_idx_str = std::str::from_utf8(exp_idx)
                .map_err(|_| "expected published_index_bytes is not UTF-8".to_string())?;
            if opifex::content::digest_text(exp_idx_str) != expected.content {
                return Err(
                    "expected published_index_bytes does not match expected.content digest".into(),
                );
            }
            diff_index_bytes(exp_idx, &actual_idx)?
        }
        None => Vec::new(),
    };

    Ok(RebuildVerdict::Diverged {
        rebuilt,
        expected_content: expected.content.clone(),
        expected_manifest: expected.manifest.clone(),
        content_differs,
        manifest_differs,
        id_or_version_differs,
        file_diffs,
    })
}

/// Diff two `content.index` byte slices and return deterministic sorted file diffs.
pub fn diff_index_bytes(expected_idx: &[u8], actual_idx: &[u8]) -> Result<Vec<FileDiff>, String> {
    let exp_str = std::str::from_utf8(expected_idx)
        .map_err(|_| "expected content.index is not UTF-8".to_string())?;
    let act_str = std::str::from_utf8(actual_idx)
        .map_err(|_| "actual content.index is not UTF-8".to_string())?;
    let exp_entries = opifex::content::parse_index(exp_str)?;
    let act_entries = opifex::content::parse_index(act_str)?;

    let exp_map: BTreeMap<&str, &opifex::content::Entry> =
        exp_entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let act_map: BTreeMap<&str, &opifex::content::Entry> =
        act_entries.iter().map(|e| (e.path.as_str(), e)).collect();

    let mut diffs = Vec::new();
    for (path, exp) in &exp_map {
        match act_map.get(path) {
            None => diffs.push(FileDiff {
                path: (*path).to_string(),
                kind: DiffKind::Removed,
            }),
            Some(act) => {
                if exp.kind != act.kind
                    || exp.mode != act.mode
                    || exp.size != act.size
                    || exp.sha != act.sha
                    || exp.target != act.target
                {
                    diffs.push(FileDiff {
                        path: (*path).to_string(),
                        kind: DiffKind::Changed {
                            expected_sha256: opifex::content::hex(&exp.sha),
                            actual_sha256: opifex::content::hex(&act.sha),
                            expected_mode: exp.mode,
                            actual_mode: act.mode,
                            expected_size: exp.size,
                            actual_size: act.size,
                        },
                    });
                }
            }
        }
    }
    for path in act_map.keys() {
        if !exp_map.contains_key(path) {
            diffs.push(FileDiff {
                path: (*path).to_string(),
                kind: DiffKind::Added,
            });
        }
    }
    diffs.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(diffs)
}

/// Attach `expected.published_sig_bytes` to `bundle_dir/atrium.toml.sig` ONLY
/// when `verdict` is [`RebuildVerdict::VerifiedMatch`], re-checking that the
/// manifest on disk matches `expected.published_manifest_bytes` and optionally
/// verifying the signature against `publisher_public_pem`.
pub fn attach_verified_signature(
    bundle_dir: &Path,
    expected: &ExpectedRelease,
    verdict: &RebuildVerdict,
    publisher_public_pem: Option<&str>,
) -> Result<(), String> {
    if !matches!(verdict, RebuildVerdict::VerifiedMatch { .. }) {
        return Err(
            "refusing to attach published signature: rebuild verdict is not VerifiedMatch".into(),
        );
    }
    if expected.published_sig_bytes.is_empty()
        || expected.published_sig_bytes.len() as u64 > opifex::content::MAX_SIG
    {
        return Err("expected.published_sig_bytes is empty or exceeds MAX_SIG".into());
    }

    let on_disk_manifest = opifex::content::read_regular_nofollow(
        &bundle_dir.join(opifex::content::MANIFEST),
        opifex::content::MAX_MANIFEST,
    )?;
    if on_disk_manifest != expected.published_manifest_bytes {
        return Err(
            "bundle atrium.toml on disk no longer matches verified published_manifest_bytes".into(),
        );
    }

    if let Some(pem) = publisher_public_pem {
        let der = decode_sig_bytes(&expected.published_sig_bytes)?;
        portcullis_sig::verify_one(&on_disk_manifest, &der, pem)
            .map_err(|e| format!("published signature does not verify against publisher key: {e:?}"))?;
    }

    let sig_path = bundle_dir.join(opifex::content::SIG);
    write_file_excl_nofollow(&sig_path, &expected.published_sig_bytes, 0o444)
}

fn decode_sig_bytes(raw: &[u8]) -> Result<Vec<u8>, String> {
    if let Ok(text) = std::str::from_utf8(raw) {
        if let Ok(der) = portcullis_sig::sig_from_base64(text.trim()) {
            return Ok(der);
        }
        if let Ok(der) = base64::engine::general_purpose::STANDARD.decode(text.trim()) {
            return Ok(der);
        }
    }
    Ok(raw.to_vec())
}

/// Downgrade a diverged (or user-modified) rebuild into an isolated, unsigned
/// `dev.<tag>.<id>` bundle in `out_dev_dir` (default tag `"local"`):
/// - Rewrites `[app].id` to `dev.<tag>.<id>` (validating that the resulting id
///   is a valid `dev.` app id and NEVER under `org.atrium.*`).
/// - Rewrites matching `[ipc].provides` prefixes so `portcullis_toml::validate`
///   succeeds cleanly under the new `dev.` identity.
/// - Copies only verified non-TOP bundle files safely (`O_NOFOLLOW` / `O_EXCL`),
///   explicitly omitting any `atrium.toml.sig` or `components.index`.
/// - Recomputes `content.index` and updates `[bundle].content`, validates the
///   rewritten manifest via `portcullis_toml::validate`, and writes unsigned
///   `content.index` and `atrium.toml`.
pub fn prepare_dev_bundle(
    rebuilt_bundle_dir: &Path,
    out_dev_dir: &Path,
    workspace_tag: Option<&str>,
) -> Result<DevBundle, String> {
    let tag = workspace_tag.unwrap_or("local");
    validate_dev_tag(tag)?;

    let out_meta = fs::symlink_metadata(out_dev_dir)
        .map_err(|e| format!("{}: {e}", out_dev_dir.display()))?;
    if !out_meta.file_type().is_dir() {
        return Err(format!(
            "{}: out_dev_dir must be an existing real directory",
            out_dev_dir.display()
        ));
    }
    let mut out_entries =
        fs::read_dir(out_dev_dir).map_err(|e| format!("{}: {e}", out_dev_dir.display()))?;
    if out_entries.next().is_some() {
        return Err(format!(
            "{}: out_dev_dir must be empty",
            out_dev_dir.display()
        ));
    }

    let manifest_bytes = opifex::content::read_regular_nofollow(
        &rebuilt_bundle_dir.join(opifex::content::MANIFEST),
        opifex::content::MAX_MANIFEST,
    )?;
    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| "rebuilt atrium.toml is not valid UTF-8".to_string())?;
    let orig_manifest = portcullis_toml::Manifest::from_str(manifest_text)
        .map_err(|e| format!("rebuilt atrium.toml parse error: {e:?}"))?;
    let orig_report = portcullis_toml::validate(&orig_manifest);
    if !orig_report.is_ok() {
        return Err(format!(
            "rebuilt atrium.toml is invalid: {}",
            orig_report.errors.join("; ")
        ));
    }
    if portcullis_trust::is_dev(&orig_manifest.app.id) {
        return Err(format!(
            "rebuilt bundle already has dev. id {:?}",
            orig_manifest.app.id
        ));
    }

    let dev_id = format!("dev.{tag}.{}", orig_manifest.app.id);
    if dev_id.len() > 128
        || !portcullis_toml::validate::is_valid_app_id(&dev_id)
        || !portcullis_trust::is_dev(&dev_id)
        || dev_id.starts_with("org.atrium.")
    {
        return Err(format!("rewritten dev id {:?} failed validation", dev_id));
    }

    // Copy non-TOP payload files safely (NEVER copying atrium.toml.sig or components.index).
    copy_bundle_payload_safe(rebuilt_bundle_dir, out_dev_dir)?;

    // Index the copied dev bundle tree and compute its fresh content.index digest.
    let entries = opifex::content::index_tree(out_dev_dir)?;
    let idx_text = opifex::content::index_text(&entries);
    let content_digest = opifex::content::digest_text(&idx_text);

    // Rewrite manifest TOML safely using parsed toml::Table.
    let rewritten_text = rewrite_manifest_for_dev(
        manifest_text,
        &orig_manifest.app.id,
        &dev_id,
        &content_digest,
    )?;

    // Parse & validate the rewritten manifest strictly.
    let new_manifest = portcullis_toml::Manifest::from_str(&rewritten_text)
        .map_err(|e| format!("rewritten dev atrium.toml parse error: {e:?}"))?;
    let new_report = portcullis_toml::validate(&new_manifest);
    if !new_report.is_ok() {
        return Err(format!(
            "rewritten dev atrium.toml failed validation: {}",
            new_report.errors.join("; ")
        ));
    }
    if new_manifest.app.id != dev_id || !portcullis_trust::is_dev(&new_manifest.app.id) {
        return Err("rewritten dev atrium.toml did not preserve dev. id".into());
    }
    if new_manifest
        .bundle
        .as_ref()
        .and_then(|b| b.content.as_deref())
        != Some(content_digest.as_str())
    {
        return Err("rewritten dev atrium.toml [bundle].content mismatch".into());
    }

    write_file_excl_nofollow(
        &out_dev_dir.join(opifex::content::CONTENT_INDEX),
        idx_text.as_bytes(),
        0o444,
    )?;
    write_file_excl_nofollow(
        &out_dev_dir.join(opifex::content::MANIFEST),
        rewritten_text.as_bytes(),
        0o444,
    )?;

    // Guarantee zero publisher signature remains in the dev bundle.
    let sig_path = out_dev_dir.join(opifex::content::SIG);
    if fs::symlink_metadata(&sig_path).is_ok() {
        return Err("dev bundle unexpectedly contains atrium.toml.sig".into());
    }

    let manifest_digest = format!("sha256:{}", sha256_hex(rewritten_text.as_bytes()));
    Ok(DevBundle {
        id: dev_id,
        version: new_manifest.app.version,
        content: content_digest,
        manifest: manifest_digest,
        dir: out_dev_dir.to_path_buf(),
    })
}

fn validate_dev_tag(tag: &str) -> Result<(), String> {
    let b = tag.as_bytes();
    let Some(&first) = b.first() else {
        return Err("dev workspace tag must be non-empty".into());
    };
    if b.len() > 32
        || !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || tag.ends_with('-')
        || tag.contains("--")
        || !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    {
        return Err(format!("invalid dev workspace tag {:?}", tag));
    }
    Ok(())
}

fn rewrite_manifest_for_dev(
    orig_text: &str,
    old_id: &str,
    dev_id: &str,
    content_digest: &str,
) -> Result<String, String> {
    let mut table: toml::Table = orig_text
        .parse()
        .map_err(|e| format!("failed to parse atrium.toml as TOML table: {e}"))?;

    let app_tbl = table
        .get_mut("app")
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| "atrium.toml missing [app] table".to_string())?;
    app_tbl.insert("id".into(), toml::Value::String(dev_id.to_string()));

    // Update [ipc].provides prefixes so portcullis_toml::validate passes under dev_id.
    if let Some(ipc_tbl) = table.get_mut("ipc").and_then(toml::Value::as_table_mut) {
        if let Some(provides) = ipc_tbl
            .get_mut("provides")
            .and_then(toml::Value::as_array_mut)
        {
            let old_dot = format!("{old_id}.");
            for item in provides.iter_mut() {
                if let Some(s) = item.as_str() {
                    if let Some((svc_id, ver)) = s.split_once('/') {
                        if svc_id == old_id {
                            *item = toml::Value::String(format!("{dev_id}/{ver}"));
                        } else if let Some(rest) = svc_id.strip_prefix(&old_dot) {
                            *item = toml::Value::String(format!("{dev_id}.{rest}/{ver}"));
                        }
                    }
                }
            }
        }
    }

    // Set [bundle].content to the freshly computed content.index digest.
    let bundle_val = table
        .entry("bundle")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let bundle_tbl = bundle_val
        .as_table_mut()
        .ok_or_else(|| "atrium.toml [bundle] is not a table".to_string())?;
    bundle_tbl.insert(
        "content".into(),
        toml::Value::String(content_digest.to_string()),
    );

    toml::to_string(&table).map_err(|e| format!("failed to serialize dev atrium.toml: {e}"))
}

const MAX_DEV_BUNDLE_ENTRIES: usize = 50_000;
const MAX_DEV_BUNDLE_BYTES: u64 = crate::recipe::MAX_OUTPUT_BYTES_LIMIT;

fn copy_bundle_payload_safe(src: &Path, dst: &Path) -> Result<(), String> {
    let mut entry_count = 0usize;
    let mut total_bytes = 0u64;
    copy_payload_inner(src, dst, "", 0, &mut entry_count, &mut total_bytes)
}

fn copy_payload_inner(
    src_root: &Path,
    dst_root: &Path,
    rel: &str,
    depth: usize,
    entry_count: &mut usize,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if depth > 32 {
        return Err("bundle directory depth exceeds maximum".into());
    }
    let dir = if rel.is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: non-UTF-8 name {:?}", dir.display(), n))?;
        names.push(name);
    }
    names.sort();

    let mut buf = vec![0u8; 64 * 1024];
    for name in names {
        if rel.is_empty()
            && (opifex::content::TOP.contains(&name.as_str())
                || name == opifex::inventory::FILE
                || name == opifex::revision::MARKER)
        {
            continue;
        }
        *entry_count = entry_count
            .checked_add(1)
            .ok_or_else(|| "dev bundle entry count overflow".to_string())?;
        if *entry_count > MAX_DEV_BUNDLE_ENTRIES {
            return Err(format!(
                "dev bundle exceeds maximum of {MAX_DEV_BUNDLE_ENTRIES} entries"
            ));
        }

        let rel_path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let from = src_root.join(&rel_path);
        let to = dst_root.join(&rel_path);
        let meta =
            fs::symlink_metadata(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        let ft = meta.file_type();
        let mode = meta.mode() & 0o7777;
        if ft.is_symlink() {
            return Err(format!("{rel_path}: symlink refused in dev bundle copy"));
        }
        if mode & 0o7000 != 0 {
            return Err(format!("{rel_path}: setuid/setgid/sticky refused"));
        }
        if ft.is_dir() {
            create_dir_strict(&to, 0o755)?;
            copy_payload_inner(
                src_root,
                dst_root,
                &rel_path,
                depth + 1,
                entry_count,
                total_bytes,
            )?;
        } else if ft.is_file() {
            if meta.nlink() > 1 {
                return Err(format!("{rel_path}: hardlink refused"));
            }
            let mut r = opifex::content::open_nofollow(&from)?;
            let fmeta = r
                .metadata()
                .map_err(|e| format!("{rel_path}: fstat failed: {e}"))?;
            if !fmeta.is_file() {
                return Err(format!("{rel_path}: not a regular file after open"));
            }
            let final_mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            let mut w = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(final_mode)
                .open(&to)
                .map_err(|e| format!("{rel_path}: create failed: {e}"))?;
            loop {
                let n = r
                    .read(&mut buf)
                    .map_err(|e| format!("{rel_path}: read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                *total_bytes = total_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| "dev bundle total byte count overflow".to_string())?;
                if *total_bytes > MAX_DEV_BUNDLE_BYTES {
                    return Err(format!(
                        "dev bundle exceeds max byte ceiling ({MAX_DEV_BUNDLE_BYTES})"
                    ));
                }
                w.write_all(&buf[..n])
                    .map_err(|e| format!("{rel_path}: write failed: {e}"))?;
            }
            drop(w);
            fs::set_permissions(&to, fs::Permissions::from_mode(final_mode))
                .map_err(|e| format!("{rel_path}: chmod failed: {e}"))?;
        } else {
            return Err(format!("{rel_path}: special file refused"));
        }
    }
    Ok(())
}

/// Maximum serialized `opifex_catalog::Release` TOML size (512 KiB).
pub const MAX_RELEASE_BYTES: u64 = 512 * 1024;

/// Options for rebuilding a published catalog `Release` from its signed
/// `SourceProvenance` (`fabrica rebuild-release`).
#[derive(Clone, Copy)]
pub struct RebuildReleaseOpts<'a> {
    pub source: crate::fetch::SourceInput<'a>,
    pub vendor: crate::fetch::VendorInput<'a>,
    /// Optional published `content.index` path (verified against `[bundle].content`
    /// SHA-256 before diffing) to report exact per-file diffs on divergence.
    pub expected_index_path: Option<&'a Path>,
    /// Workspace tag for `dev.<tag>.<id>` downgrade on divergence (default `"local"`).
    pub dev_tag: &'a str,
    pub enforce_permissive_license: bool,
    /// Optional Phase 2 sandbox backend (`None` uses [`crate::build::HostIsolated`]).
    pub backend: Option<&'a dyn crate::build::SandboxBackend>,
    /// Keep the temporary rebuild work directory after completion (`--keep-work`).
    pub keep_work: bool,
}

/// Outcome of [`rebuild_release`].
#[derive(Debug, Clone)]
pub enum RebuildReleaseOutcome {
    /// Both `content` and `manifest` SHA-256 matched the signed `Release`; the
    /// verified bundle + published `atrium.toml.sig` have been written into `out_dir`.
    VerifiedMatch {
        package: opifex::sign::Package,
        out_dir: PathBuf,
    },
    /// Rebuild diverged from the signed `Release`; an unsigned `dev.<tag>.<id>`
    /// bundle (with all publisher signatures stripped) has been written into `out_dir`.
    Diverged {
        dev_bundle: DevBundle,
        expected_content: String,
        actual_content: String,
        expected_manifest: String,
        actual_manifest: String,
        content_differs: bool,
        manifest_differs: bool,
        id_or_version_differs: bool,
        file_diffs: Vec<FileDiff>,
        rebuilt_files: Vec<String>,
    },
}

/// Read and parse a serialized `opifex_catalog::Release` TOML without following
/// symlinks and bounded to [`MAX_RELEASE_BYTES`].
pub fn load_release_file(path: &Path) -> Result<opifex_catalog::Release, String> {
    let bytes = opifex::content::read_regular_nofollow(path, MAX_RELEASE_BYTES)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("{}: release TOML is not valid UTF-8", path.display()))?;
    toml::from_str::<opifex_catalog::Release>(text)
        .map_err(|e| format!("{}: release TOML parse error: {e}", path.display()))
}

/// Load `release_path` (`O_NOFOLLOW <= 512 KiB`) and execute [`rebuild_release`].
pub fn rebuild_release_from_file(
    release_path: &Path,
    opts: RebuildReleaseOpts<'_>,
    out_dir: &Path,
) -> Result<RebuildReleaseOutcome, String> {
    let release = load_release_file(release_path)?;
    rebuild_release(&release, opts, out_dir)
}

/// Validate `release` and `dev_tag` before creating any output directory or
/// running Phase 1–3 build steps.
pub fn preflight_release(release: &opifex_catalog::Release, dev_tag: &str) -> Result<(), String> {
    let _ = validate_release_preflight(release, dev_tag)?;
    Ok(())
}

struct ValidatedRelease {
    recipe: crate::recipe::Recipe,
    sig_file_bytes: Vec<u8>,
    expected_content: String,
    expected_manifest: String,
}

fn validate_release_preflight(
    release: &opifex_catalog::Release,
    dev_tag: &str,
) -> Result<ValidatedRelease, String> {
    validate_dev_tag(dev_tag)?;

    // Validate release.sig strictly as base64 DER BEFORE running any build.
    let sig_trimmed = release.sig.trim();
    if sig_trimmed.is_empty()
        || (sig_trimmed.len() + 1) as u64 > opifex::content::MAX_SIG
        || !sig_trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err("release.sig is empty, oversized, or contains non-base64 characters".into());
    }
    let _ = portcullis_sig::sig_from_base64(sig_trimmed)
        .map_err(|e| format!("release.sig is not valid base64 DER signature: {e:?}"))?;
    let sig_file_bytes = format!("{sig_trimmed}\n").into_bytes();

    // Synthesize build recipe strictly from signed Release + SourceProvenance.
    let recipe = crate::recipe::Recipe::from_release(release)?;

    // Extract expected [bundle].content digest from the already-validated manifest.
    let parsed_manifest = portcullis_toml::Manifest::from_str(&release.manifest)
        .map_err(|e| format!("release.manifest parse error: {e:?}"))?;
    let expected_content = parsed_manifest
        .bundle
        .as_ref()
        .and_then(|b| b.content.as_deref())
        .ok_or_else(|| {
            "release.manifest is missing [bundle].content hash; cannot verify rebuild".to_string()
        })?;
    if !is_valid_sha256_digest(expected_content) {
        return Err(format!(
            "release.manifest [bundle].content {:?} is not a valid sha256:<64 hex> digest",
            expected_content
        ));
    }
    let expected_manifest = format!("sha256:{}", sha256_hex(release.manifest.as_bytes()));

    Ok(ValidatedRelease {
        recipe,
        sig_file_bytes,
        expected_content: expected_content.to_string(),
        expected_manifest,
    })
}

/// Rebuild a signed catalog [`opifex_catalog::Release`] from its signed
/// `SourceProvenance` + signed `release.manifest` (NEVER trusting an unverified
/// `atrium.toml` inside `--source-dir`), compare against BOTH expected
/// `content` and `manifest` hashes, and emit either:
/// - the verified bundle + `release.sig` into `out_dir` (`VerifiedMatch`), or
/// - an unsigned `dev.<tag>.<id>` bundle with zero publisher signature into
///   `out_dir` (`Diverged`).
pub fn rebuild_release(
    release: &opifex_catalog::Release,
    opts: RebuildReleaseOpts<'_>,
    out_dir: &Path,
) -> Result<RebuildReleaseOutcome, String> {
    if matches!(
        opts.source,
        crate::fetch::SourceInput::Checkout(_) | crate::fetch::SourceInput::PreStagedReadOnly(_)
    ) {
        return Err(
            "rebuild-release strictly refuses workspace checkout and pre-staged source inputs".into(),
        );
    }
    if matches!(opts.vendor, crate::fetch::VendorInput::PreStagedReadOnly(_)) {
        return Err("rebuild-release strictly refuses pre-staged vendor inputs".into());
    }
    if let Some(backend) = opts.backend {
        if backend.has_host_cross_config() {
            return Err(
                "rebuild-release strictly refuses backends configured with host cross-build or cache options"
                    .into(),
            );
        }
    }

    let ValidatedRelease {
        recipe,
        sig_file_bytes,
        expected_content,
        expected_manifest,
    } = validate_release_preflight(release, opts.dev_tag)?;

    // Verify destination is an existing, empty, real directory (never a symlink).
    let out_meta = fs::symlink_metadata(out_dir)
        .map_err(|e| format!("{}: {e}", out_dir.display()))?;
    if !out_meta.file_type().is_dir() {
        return Err(format!(
            "{}: --out must be an existing real directory",
            out_dir.display()
        ));
    }
    let mut out_entries =
        fs::read_dir(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    if out_entries.next().is_some() {
        return Err(format!("{}: --out directory must be empty", out_dir.display()));
    }

    let published_index_bytes = match opts.expected_index_path {
        Some(idx_path) => {
            let bytes =
                opifex::content::read_regular_nofollow(idx_path, opifex::content::MAX_INDEX)?;
            Some(bytes)
        }
        None => None,
    };

    // Stage the signed release.manifest in a private 0700 temp dir so Phase 1/2
    // NEVER read any unverified atrium.toml from `--source-dir`.
    let work_tmp = tempfile::Builder::new()
        .prefix("fabrica-rebuild-")
        .tempdir()
        .map_err(|e| format!("failed to create rebuild temp dir: {e}"))?;
    let signed_manifest_dir = work_tmp.path().join("signed_manifest");
    let build_work = work_tmp.path().join("work");
    let rebuilt_dir = work_tmp.path().join("rebuilt");
    create_dir_strict(&signed_manifest_dir, 0o700)?;
    create_dir_strict(&build_work, 0o700)?;
    create_dir_strict(&rebuilt_dir, 0o755)?;

    write_file_excl_nofollow(
        &signed_manifest_dir.join(opifex::content::MANIFEST),
        release.manifest.as_bytes(),
        0o444,
    )?;

    let stage_opts = crate::fetch::StageOpts {
        source: opts.source,
        vendor: opts.vendor,
        patch_dir: None,
        manifest_dir: Some(&signed_manifest_dir),
        limits: crate::fetch::FetchLimits::default(),
    };
    let audit_opts = crate::audit::AuditOpts {
        enforce_permissive_license: opts.enforce_permissive_license,
        max_output_bytes: recipe.limits.max_output_bytes,
        allow_in_tree_symlinks: false,
    };

    let default_backend = crate::build::HostIsolated::default();
    let backend: &dyn crate::build::SandboxBackend = opts.backend.unwrap_or(&default_backend);

    let _ = crate::build::build_release_in_workdir_with_backend(
        &recipe,
        stage_opts,
        backend,
        &build_work,
        &rebuilt_dir,
        audit_opts,
    )?;

    let expected = ExpectedRelease {
        id: release.id.clone(),
        version: release.version.clone(),
        content: expected_content.to_string(),
        manifest: expected_manifest,
        published_manifest_bytes: release.manifest.as_bytes().to_vec(),
        published_sig_bytes: sig_file_bytes,
        published_index_bytes,
    };

    let verdict = verify_rebuild(&rebuilt_dir, &expected)?;
    let outcome = match &verdict {
        RebuildVerdict::VerifiedMatch { package } => {
            let rebuilt_manifest = opifex::content::read_regular_nofollow(
                &rebuilt_dir.join(opifex::content::MANIFEST),
                opifex::content::MAX_MANIFEST,
            )?;
            if rebuilt_manifest != release.manifest.as_bytes() {
                return Err(
                    "rebuilt atrium.toml does not match signed release.manifest bytes".into(),
                );
            }
            let rebuilt_idx = opifex::content::read_regular_nofollow(
                &rebuilt_dir.join(opifex::content::CONTENT_INDEX),
                opifex::content::MAX_INDEX,
            )?;
            let idx_str = std::str::from_utf8(&rebuilt_idx)
                .map_err(|_| "rebuilt content.index is not UTF-8".to_string())?;
            if opifex::content::digest_text(idx_str) != package.content {
                return Err("rebuilt content.index digest mismatch".into());
            }
            let entries = opifex::content::parse_index(idx_str)?;

            // Hash-verified copy of every indexed file into empty out_dir,
            // followed by O_EXCL top files and verified signature attachment.
            opifex::content::place(&rebuilt_dir, out_dir, &entries)?;
            opifex::content::write_top_verified(
                out_dir,
                &rebuilt_manifest,
                None,
                Some(&rebuilt_idx),
            )?;
            attach_verified_signature(out_dir, &expected, &verdict, None)?;

            RebuildReleaseOutcome::VerifiedMatch {
                package: package.clone(),
                out_dir: out_dir.to_path_buf(),
            }
        }
        RebuildVerdict::Diverged {
            rebuilt,
            expected_content,
            expected_manifest,
            content_differs,
            manifest_differs,
            id_or_version_differs,
            file_diffs,
        } => {
            let rebuilt_idx = opifex::content::read_regular_nofollow(
                &rebuilt_dir.join(opifex::content::CONTENT_INDEX),
                opifex::content::MAX_INDEX,
            )?;
            let rebuilt_idx_str = std::str::from_utf8(&rebuilt_idx)
                .map_err(|_| "rebuilt content.index is not UTF-8".to_string())?;
            let rebuilt_files = opifex::content::parse_index(rebuilt_idx_str)?
                .into_iter()
                .filter(|e| e.kind == opifex::content::Kind::File)
                .map(|e| format!("{} (sha256:{})", e.path, opifex::content::hex(&e.sha)))
                .collect();

            let dev_bundle = prepare_dev_bundle(&rebuilt_dir, out_dir, Some(opts.dev_tag))?;
            RebuildReleaseOutcome::Diverged {
                dev_bundle,
                expected_content: expected_content.clone(),
                actual_content: rebuilt.content.clone(),
                expected_manifest: expected_manifest.clone(),
                actual_manifest: rebuilt.manifest.clone(),
                content_differs: *content_differs,
                manifest_differs: *manifest_differs,
                id_or_version_differs: *id_or_version_differs,
                file_diffs: file_diffs.clone(),
                rebuilt_files,
            }
        }
    };

    if opts.keep_work {
        let kept = work_tmp.keep();
        eprintln!("fabrica: kept rebuild work directory at {}", kept.display());
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_packed_bundle(dir: &Path, id: &str, body: &[u8], extra_toml: &str) -> opifex::sign::Package {
        fs::create_dir_all(dir.join("bin")).unwrap();
        let bin = dir.join("bin/hello");
        fs::write(&bin, body).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let man = format!(
            "[app]\nid = \"{id}\"\nname = \"Hello\"\nversion = \"1.0.0\"\nentry = \"bin/hello\"\n{extra_toml}"
        );
        fs::write(dir.join(opifex::content::MANIFEST), man).unwrap();
        opifex::app::pack(dir, None).unwrap();
        opifex::sign::read(dir).unwrap()
    }

    #[test]
    fn exact_match_verifies_and_manifest_grafting_is_diverged() {
        let tmp = tempfile::tempdir().unwrap();
        let (sk, pk) = portcullis_sig::new_key([42; 32]).unwrap();

        let published_dir = tmp.path().join("pub");
        let pub_pkg = make_packed_bundle(&published_dir, "org.atrium.hello", b"bin-v1", "");
        let pub_manifest = fs::read(published_dir.join(opifex::content::MANIFEST)).unwrap();
        let pub_index = fs::read(published_dir.join(opifex::content::CONTENT_INDEX)).unwrap();
        let sig_der = portcullis_sig::sign(&pub_manifest, &sk).unwrap();
        let pub_sig = (base64::engine::general_purpose::STANDARD.encode(&sig_der) + "\n").into_bytes();

        let expected = ExpectedRelease {
            id: pub_pkg.id.clone(),
            version: pub_pkg.version.clone(),
            content: pub_pkg.content.clone(),
            manifest: pub_pkg.manifest.clone(),
            published_manifest_bytes: pub_manifest,
            published_sig_bytes: pub_sig,
            published_index_bytes: Some(pub_index),
        };

        // Exact match -> VerifiedMatch and signature attaches cleanly.
        let match_dir = tmp.path().join("rebuilt_match");
        make_packed_bundle(&match_dir, "org.atrium.hello", b"bin-v1", "");
        let v = verify_rebuild(&match_dir, &expected).unwrap();
        assert!(matches!(v, RebuildVerdict::VerifiedMatch { .. }));
        attach_verified_signature(&match_dir, &expected, &v, Some(&pk)).unwrap();
        assert!(match_dir.join(opifex::content::SIG).is_file());

        // Missing content.index MUST fail closed (never VerifiedMatch!).
        let no_idx_dir = tmp.path().join("rebuilt_no_idx");
        make_packed_bundle(&no_idx_dir, "org.atrium.hello", b"bin-v1", "");
        fs::remove_file(no_idx_dir.join(opifex::content::CONTENT_INDEX)).unwrap();
        assert!(
            verify_rebuild(&no_idx_dir, &expected).is_err(),
            "verify_rebuild must fail when content.index is missing"
        );

        // Same binary bytes but grafted extra capability in atrium.toml -> Diverged!
        let graft_dir = tmp.path().join("rebuilt_graft");
        make_packed_bundle(
            &graft_dir,
            "org.atrium.hello",
            b"bin-v1",
            "\n[capabilities]\nnetwork = \"full\"\n",
        );
        let vg = verify_rebuild(&graft_dir, &expected).unwrap();
        match &vg {
            RebuildVerdict::Diverged {
                content_differs,
                manifest_differs,
                ..
            } => {
                assert!(!content_differs);
                assert!(*manifest_differs);
            }
            _ => panic!("manifest grafting must NOT return VerifiedMatch"),
        }
        assert!(attach_verified_signature(&graft_dir, &expected, &vg, Some(&pk)).is_err());
        assert!(!graft_dir.join(opifex::content::SIG).exists());
    }
}
