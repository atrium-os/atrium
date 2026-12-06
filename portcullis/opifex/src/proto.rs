//! opifexd's wire: one JSON request per line, one JSON answer per line, on
//! `/atrium/sockets/opifex/opifex.sock`. Who may ask what is decided by the
//! caller's uid (opifex.md §6.6, §7.1): anyone may ask the read-only
//! questions; installs, removals, rollbacks and syncs are root's, except
//! that the install sheet's uid may install or rebuild from source a catalog
//! app a person approved on it (`InstallApproved`, `RebuildSourceApproved`, C3).

use serde::{Deserialize, Serialize};

pub const SOCKET: &str = "/atrium/sockets/opifex/opifex.sock";
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// What is installed.
    Installed,
    AppUpdates { #[serde(default)] after: String },
    CheckAppUpdates,
    ComponentUsers { project: String, #[serde(default)] after: String },
    Components { id: String, #[serde(default)] offset: usize, #[serde(default)] revision: String },
    /// What the catalog says about an id (no network). `for_uid`: from the
    /// sheet or root, describe it as that person sees the catalogs (their
    /// own added catalogs too); ignored from anyone else.
    Describe { id: String, #[serde(default)] for_uid: Option<u32> },
    /// Ids whose id, name or description contains `text`.
    Search { text: String },
    /// Install the newest release of `id` from the local catalog, downloading
    /// its archive through the fetcher unless it is in the download folder.
    Install { id: String },
    /// Install a local bundle folder or `.insula` file (side-load).
    InstallLocal { path: String },
    /// From the install sheet only (`opifex-sheet`, its own uid): install
    /// `id` for the person `for_uid`, who approved the release whose
    /// manifest hashes to `manifest_sha256` (what the sheet showed). A newer
    /// release synced meanwhile is refused, not installed (C3).
    InstallApproved { id: String, manifest_sha256: String, for_uid: u32 },
    /// From the install sheet only (`opifex-sheet`, its own uid) or root:
    /// rebuild `id` from its signed catalog `[release.source]` provenance via
    /// `fabrica rebuild-release` for `for_uid`, only if the release's approval
    /// digest still matches `manifest_sha256` (what the sheet showed) and the
    /// rebuild verifies bit-for-bit (`VerifiedMatch`) against the published
    /// release (opifex.md §10.5, fabrica.md §5.2).
    RebuildSourceApproved { id: String, manifest_sha256: String, for_uid: u32 },
    /// From the install sheet only, with the `.insula` file attached
    /// (fdpass): check it as a side-load (its signer on the side-load list)
    /// and hold it for `for_uid`; answered with `LocalPreview` (§7.4).
    PreviewLocal { for_uid: u32 },
    /// From the install sheet only: install the file held as `token` for
    /// `for_uid`, if its manifest is still the one shown.
    InstallLocalApproved { token: String, manifest_sha256: String, for_uid: u32 },
    Uninstall { id: String },
    Rollback { id: String },
    ConfirmRollback { id: String, current: String, target: String },
    /// Installed apps with a newer release, and what will happen to each.
    Updates,
    /// A person's care for one app's updates: `"notify"` (wait for me) or
    /// `"auto"` (the publisher's class). Root, or the person who installed it.
    SetUpdates { id: String, care: String },
    /// Sync over the network, install what may go in the background, and
    /// announce the rest (what the daily timer does). Root.
    Tick,
    /// After a base update: refresh every app's base files (root).
    RefreshBase,
    /// Check the catalog into the local copy: from the network (`from` empty:
    /// where the catalog says it lives; or an `https://` base) through the
    /// fetcher, or from a folder.
    Sync { from: String },
    /// The catalogs this person sees (C7).
    Catalogs,
    /// What adding the catalog at `url` would add: its name and its
    /// `root.toml`'s hash, for the sheet to show before the press. Anyone.
    PreviewCatalog { url: String },
    /// Follow the catalog at `url`, whose `root.toml` hashes to
    /// `root_sha256` (what the person pressed for). From the sheet for the
    /// person `for_uid`; `machine` (everyone's) only from an administrator.
    AddCatalog { url: String, root_sha256: String, machine: bool, for_uid: u32 },
    /// Stop following a catalog: an administrator, or the person who added it.
    RemoveCatalog { slug: String },
    /// List verified boot-key-signed `kind = "klp"` catalog patches for this host.
    KlpList,
    /// Download, verify, stage, and apply pending `kind = "klp"` patch(es) (root).
    KlpApply { #[serde(default)] id: Option<String> },
    /// List verified boot-key-signed `kind = "os"` releases in the Atrium catalog.
    OsList,
    /// Download, verify, and stage an OS release (`kind = "os"`) via CAS delta or bundle archive (root).
    OsApply {
        #[serde(default)]
        release: Option<String>,
        #[serde(default)]
        slot_a_root: Option<String>,
        #[serde(default)]
        slot_b_root: Option<String>,
    },
    /// Verify and stage a signed lockstep A/B kernel (+ optional rootfs) bundle via `atrium-liveupd` (root).
    StageOs {
        bundle_dir: String,
        manifest: String,
        sig: String,
        #[serde(default)]
        rootfs_image: Option<String>,
        #[serde(default)]
        rootfs_chunks_dir: Option<String>,
        #[serde(default)]
        rootfs_cas_index: Option<String>,
        #[serde(default)]
        rootfs_cas_store: Option<String>,
        #[serde(default)]
        rootfs_cas_url: Option<String>,
        #[serde(default)]
        rootfs_seed: Option<String>,
        #[serde(default)]
        slot_a_root: Option<String>,
        #[serde(default)]
        slot_b_root: Option<String>,
        #[serde(default)]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Described {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub description: String,
    pub latest: String,
    pub publisher: String,
    pub catalog: String,
    pub capabilities: Vec<String>,
    pub archive_size: u64,
    pub installed: Option<String>,
    /// Selected runtime releases shown by the sheet. Empty for ordinary app installs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_updates: Vec<String>,
    /// The installed app bytes are retained and only its runtime selection changes.
    #[serde(default)]
    pub runtime_only: bool,
    /// Approval digest binding the manifest and its selected runtime releases.
    #[serde(default)]
    pub manifest_sha256: String,
    /// On an update: the capabilities the new release asks for that the
    /// installed one doesn't (what the sheet shows).
    #[serde(default)]
    pub added: Vec<String>,
    /// The publisher's name and the domains it proved (C7; empty for the
    /// Atrium catalog's platform key).
    #[serde(default)]
    pub publisher_name: String,
    #[serde(default)]
    pub publisher_domains: Vec<String>,
    /// From a catalog someone added, not the Atrium catalog.
    #[serde(default)]
    pub third_party: bool,
    /// Its publisher's key was replaced by a recovery since it was installed.
    #[serde(default)]
    pub recovered: bool,
    /// From a file the person opened, not a catalog (side-load, §7.4).
    #[serde(default)]
    pub local: bool,
    /// Bounded, printable-ASCII summary of signed `[release.source]` provenance
    /// (`docs/spec/opifex.md` §10.5), e.g.
    /// `"Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)"`.
    /// `None` when the release did not publish source provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_summary: Option<String>,
}

/// Display label used when a catalog release has no signed `[release.source]` provenance.
pub const SOURCE_NOT_PUBLISHED: &str = "Source: not published";
/// Maximum byte/character length of a sanitized source provenance summary line.
pub const MAX_SOURCE_SUMMARY_LEN: usize = 96;
/// Maximum raw bytes scanned from an untrusted source summary string.
const MAX_RAW_SOURCE_SUMMARY_BYTES: usize = 1024;
const SOURCE_PREFIX: &str = "Source: ";

/// Format a validated catalog [`opifex_catalog::source::SourceProvenance`] into a
/// bounded, printable-ASCII summary line suitable for CLI output and `opifex-sheet`.
/// Returns `None` (fail closed) if the provenance fails validation.
pub fn format_source_provenance(prov: &opifex_catalog::source::SourceProvenance) -> Option<String> {
    if prov.validate().is_err() {
        return None;
    }
    let rest = prov.url.strip_prefix("https://")?;
    let no_query = rest.split('?').next().unwrap_or(rest);
    let trimmed = no_query.trim_end_matches('/');
    let repo = trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if repo.is_empty() {
        return None;
    }
    let short_commit = prov.commit.get(..12)?;
    let suffix = format!("@{short_commit} ({})", prov.build_kind);
    let max_repo = MAX_SOURCE_SUMMARY_LEN.saturating_sub(SOURCE_PREFIX.len() + suffix.len());
    if max_repo < 4 {
        return None;
    }
    let repo_display = if repo.len() <= max_repo {
        repo.to_string()
    } else {
        let keep = max_repo.saturating_sub(3);
        let head = repo.get(..keep)?;
        format!("{head}...")
    };
    sanitize_source_summary(&format!("{SOURCE_PREFIX}{repo_display}{suffix}"))
}

/// Sanitize and bound an untrusted source summary string to printable ASCII
/// (`0x20..=0x7e`), stripping ANSI CSI/OSC escape sequences, control characters,
/// and non-ASCII/bidirectional formatting characters.
/// Returns `None` if no printable content remains after sanitization.
pub fn sanitize_source_summary(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(MAX_SOURCE_SUMMARY_LEN);
    let mut bytes = raw.bytes().take(MAX_RAW_SOURCE_SUMMARY_BYTES).peekable();
    while let Some(b) = bytes.next() {
        match b {
            0x1b => match bytes.peek().copied() {
                // ANSI CSI: ESC [ <params 0x20..=0x3f>* <final 0x40..=0x7e>
                Some(b'[') => {
                    let _ = bytes.next();
                    while let Some(next) = bytes.peek().copied() {
                        if (0x20..=0x3f).contains(&next) {
                            let _ = bytes.next();
                        } else if (0x40..=0x7e).contains(&next) {
                            let _ = bytes.next();
                            break;
                        } else {
                            break;
                        }
                    }
                }
                // ANSI OSC: ESC ] ... (BEL | ESC \)
                Some(b']') => {
                    let _ = bytes.next();
                    while let Some(next) = bytes.next() {
                        if next == 0x07 {
                            break;
                        }
                        if next == 0x1b && bytes.peek().copied() == Some(b'\\') {
                            let _ = bytes.next();
                            break;
                        }
                    }
                }
                // 2-byte Fe escape sequence
                Some(next) if (0x40..=0x5f).contains(&next) => {
                    let _ = bytes.next();
                }
                _ => {}
            },
            b'\n' | b'\r' | b'\t' | b' ' => {
                if !cleaned.is_empty() && !cleaned.ends_with(' ') {
                    cleaned.push(' ');
                }
            }
            0x21..=0x7e => cleaned.push(b as char),
            _ => {}
        }
    }
    let trimmed = cleaned.trim();
    let body = trimmed
        .strip_prefix("Source:")
        .or_else(|| trimmed.strip_prefix("source:"))
        .unwrap_or(trimmed)
        .trim();
    if body.is_empty() {
        return None;
    }
    let mut out = format!("{SOURCE_PREFIX}{body}");
    if out.len() > MAX_SOURCE_SUMMARY_LEN {
        // `out` is guaranteed strictly printable ASCII, so byte indices are char boundaries.
        out.truncate(MAX_SOURCE_SUMMARY_LEN.saturating_sub(3));
        while out.ends_with(' ') {
            out.pop();
        }
        out.push_str("...");
    }
    Some(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Response {
    AppUpdates { rows: Vec<crate::health::AppStatus> },
    Components { revision: String, available: bool, rows: Vec<crate::inventory::Detail>, next: Option<usize> },
    Installed { apps: Vec<crate::installed::Record> },
    Described { app: Described },
    /// A side-load held for the sheet: what it is, and the token that installs it.
    LocalPreview { token: String, app: Described },
    Found { ids: Vec<String> },
    Done { id: String, version: String },
    Synced { entries: u64, releases: usize, #[serde(default)] others: Vec<String>, #[serde(default)] klp_releases: usize },
    Catalogs { items: Vec<crate::catalogs::Listed> },
    CatalogPreview { url: String, name: String, root_sha256: String, warning: String },
    CatalogAdded { slug: String, name: String, summary: String },
    Updates { items: Vec<crate::updates::Pending>, last_sync: u64, last_error: String, #[serde(default, skip_serializing_if = "Vec::is_empty")] klp: Vec<crate::updates::KlpUpdate> },
    KlpListed { items: Vec<crate::updates::KlpUpdate>, min_epoch: u64 },
    KlpApplied { applied: Vec<crate::updates::KlpUpdate>, min_epoch: u64 },
    OsUpdates { updates: Vec<crate::updates::OsUpdate>, running_release: String },
    OsStaged { release: String, summary: String },
    Ticked { installed: Vec<String>, waiting: usize },
    Refreshed { apps: Vec<String>, failed: Vec<String> },
    Ok,
    Error { message: String },
}

/// Ask opifexd (`OPIFEX_SOCKET`, else [`SOCKET`]) one thing.
pub fn ask(req: &Request) -> Result<Response, String> {
    use std::io::{BufRead, Read, Write};
    let sock = std::env::var("OPIFEX_SOCKET").unwrap_or_else(|_| SOCKET.into());
    let mut s = std::os::unix::net::UnixStream::connect(&sock).map_err(|e| format!("opifexd ({sock}): {e}"))?;
    let timeout_secs = match req {
        Request::RebuildSourceApproved { .. } => 1800,
        Request::StageOs { .. } | Request::OsApply { .. } | Request::Install { .. } | Request::Tick => 600,
        _ => 30,
    };
    s.set_read_timeout(Some(std::time::Duration::from_secs(timeout_secs))).map_err(|e| e.to_string())?;
    let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    line.push('\n');
    s.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let mut out = String::new();
    std::io::BufReader::new(s).take(16 * 1024 * 1024 + 1).read_line(&mut out).map_err(|e| e.to_string())?;
    if out.len() > 16 * 1024 * 1024 || !out.ends_with('\n') { return Err("incomplete or oversized Opifex reply".into()); }
    serde_json::from_str::<Response>(out.trim()).map_err(|e| format!("opifexd: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_prov(url: &str, build_kind: &str) -> opifex_catalog::source::SourceProvenance {
        opifex_catalog::source::SourceProvenance {
            url: url.into(),
            commit: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into(),
            archive_sha256: String::new(),
            lock_sha256: "ab".repeat(32),
            toolchains: vec!["rust@1.91.0".into()],
            build_kind: build_kind.into(),
            subdir: String::new(),
            vendor_url: String::new(),
            vendor_sha256: String::new(),
            source_date_epoch: 1_796_572_800,
        }
    }

    #[test]
    fn format_source_provenance_renders_compact_host_commit_and_kind() {
        let prov = valid_prov("https://github.com/atrium-os/atrium.git", "cargo");
        assert_eq!(
            format_source_provenance(&prov).as_deref(),
            Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)")
        );

        // Oversized URL still stays bounded and preserves host + short commit + build kind.
        let long_url = format!("https://code.example.org/{}repo.git", "nested-org/".repeat(20));
        let long_prov = valid_prov(&long_url, "cmake");
        let summary = format_source_provenance(&long_prov).expect("valid long provenance");
        assert!(summary.len() <= MAX_SOURCE_SUMMARY_LEN, "summary too long: {}", summary.len());
        assert!(summary.starts_with("Source: code.example.org/"));
        assert!(summary.ends_with("@a1b2c3d4e5f6 (cmake)"));

        // Invalid provenance fails closed to None.
        let mut bad = valid_prov("http://insecure.example.org/repo.git", "cargo");
        assert_eq!(format_source_provenance(&bad), None);
        bad.url = "https://example.org/repo.git".into();
        bad.commit = "short".into();
        assert_eq!(format_source_provenance(&bad), None);
    }

    #[test]
    fn sanitize_source_summary_strips_control_ansi_bidi_and_bounds_length() {
        let hostile = "Source: \x1b[31m\x1b]0;pwn\x07evil.example/app\u{202E}gpj\r\n\t\0@1234567890ab (meson)";
        let got = sanitize_source_summary(hostile).expect("sanitized");
        assert_eq!(got, "Source: evil.example/appgpj @1234567890ab (meson)");
        assert!(got.bytes().all(|b| (0x20..=0x7e).contains(&b)));
        assert!(got.len() <= MAX_SOURCE_SUMMARY_LEN);

        // Oversized string bounded cleanly.
        let huge = format!("Source: example.org/{}", "x".repeat(5000));
        let bounded = sanitize_source_summary(&huge).expect("bounded");
        assert!(bounded.len() <= MAX_SOURCE_SUMMARY_LEN);
        assert!(bounded.ends_with("..."));

        // Empty / control-only strings collapse to None.
        assert_eq!(sanitize_source_summary(""), None);
        assert_eq!(sanitize_source_summary("   \r\n\t\x00\x1b[31m  "), None);
        assert_eq!(sanitize_source_summary("Source: \x1b[0m   \u{202E}"), None);
    }

    #[test]
    fn rebuild_source_approved_wire_json_round_trips_and_preserves_install_approved() {
        let sha = "ab".repeat(32);
        let req = Request::RebuildSourceApproved {
            id: "org.atrium.hello".into(),
            manifest_sha256: sha.clone(),
            for_uid: 1001,
        };
        let wire = serde_json::to_string(&req).expect("serialize RebuildSourceApproved");
        assert_eq!(
            wire,
            format!(
                r#"{{"op":"rebuild_source_approved","id":"org.atrium.hello","manifest_sha256":"{sha}","for_uid":1001}}"#
            )
        );
        assert_eq!(serde_json::from_str::<Request>(&wire).expect("deserialize"), req);

        // Existing InstallApproved wire format stays 100% unchanged.
        let legacy = format!(
            r#"{{"op":"install_approved","id":"org.atrium.hello","manifest_sha256":"{sha}","for_uid":1001}}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(&legacy).expect("deserialize InstallApproved"),
            Request::InstallApproved {
                id: "org.atrium.hello".into(),
                manifest_sha256: sha,
                for_uid: 1001,
            }
        );
    }
}
