//! The installed record, `/var/db/atrium/opifex/installed.toml` (opifex.md
//! §7.5): per app, what was installed, from where, signed by whom.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT: &str = "/var/db/atrium/opifex/installed.toml";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub id: String,
    pub version: String,
    pub kind: String,
    /// SHA-256 of the signing key (portcullis-sig's publisher id), hex; empty
    /// when trust is unconfigured and an unsigned bundle was allowed.
    pub publisher: String,
    /// `catalog:<name>` or `side-load`.
    pub source: String,
    /// The archive's SHA-256 (catalog installs).
    #[serde(default)]
    pub archive_sha256: String,
    /// `[bundle] content`: the signed content index's hash.
    #[serde(default)]
    pub content: String,
    pub installed_by: u32,
    pub time: u64,
    /// WebAuthn RP ids verified at install (sigillum.md; C7).
    #[serde(default)]
    pub verified_rps: Vec<String>,
    /// Key recoveries its publisher had when it was installed (C7): a later
    /// recovery makes the next update ask again (opifex.md §7.7).
    #[serde(default)]
    pub recoveries: u64,
    /// The base-system files in its tree (rtld, libc, …): path in the tree and
    /// sha256 of the base's copy they came from. Not covered by the
    /// publisher's signature; refreshed after every base update
    /// (opifex.md §7.5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub arch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub manifest_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<crate::inventory::Inventory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<crate::shared_runtime::Receipt>,
}

impl Record {
    /// Keep the v1 list wire shape. Full component details are paged by revision.
    pub fn list_entry(mut self) -> Self {
        self.inventory = None;
        self.runtimes.clear();
        self.arch.clear();
        self.manifest_sha256.clear();
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Installed {
    #[serde(default, rename = "app")]
    pub apps: Vec<Record>,
}

pub struct Store { pub path: PathBuf }

impl Store {
    pub fn new(path: &Path) -> Store { Store { path: path.to_path_buf() } }

    pub fn load(&self) -> Result<Installed, String> {
        match fs::read_to_string(&self.path) {
            Ok(t) => toml::from_str(&t).map_err(|e| format!("{}: {e}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Installed::default()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    fn save(&self, i: &Installed) -> Result<(), String> {
        if let Some(d) = self.path.parent() {
            fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        crate::revision::write(&self.path, toml::to_string(i).map_err(|e| e.to_string())?.as_bytes())
    }

    /// Record an install, replacing the app's previous record; returns that one.
    pub fn put(&self, r: Record) -> Result<Option<Record>, String> {
        let mut i = self.load()?;
        let old = i.apps.iter().position(|a| a.id == r.id).map(|p| i.apps.remove(p));
        i.apps.push(r);
        i.apps.sort_by(|a, b| a.id.cmp(&b.id));
        self.save(&i)?;
        Ok(old)
    }

    pub fn remove(&self, id: &str) -> Result<Option<Record>, String> {
        let mut i = self.load()?;
        let old = i.apps.iter().position(|a| a.id == id).map(|p| i.apps.remove(p));
        self.save(&i)?;
        Ok(old)
    }

    pub fn get(&self, id: &str) -> Result<Option<Record>, String> {
        Ok(self.load()?.apps.into_iter().find(|a| a.id == id))
    }
}
