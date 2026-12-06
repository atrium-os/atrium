//! opifexd's wire: one JSON request per line, one JSON answer per line, on
//! `/atrium/sockets/opifex/opifex.sock`. Who may ask what is decided by the
//! caller's uid (opifex.md §6.6, §7.1): anyone may ask the read-only
//! questions; installs, removals, rollbacks and syncs are root's, except
//! that the install sheet's uid may install a catalog app a person approved
//! on it (`InstallApproved`, C3).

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
