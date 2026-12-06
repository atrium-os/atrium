//! Phase 0: Declarative `recipe.toml` parser and strict validator.
//!
//! Every struct uses `#[serde(deny_unknown_fields)]` so arbitrary shell strings,
//! `RUSTFLAGS`, environment overrides, or unrecognised keys are refused at parse
//! time. Files are read through [`opifex::content::read_regular_nofollow`] with
//! a strict [`MAX_RECIPE_BYTES`] cap.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Maximum `recipe.toml` size (256 KiB).
pub const MAX_RECIPE_BYTES: u64 = 256 * 1024;
/// Maximum URL length in bytes.
pub const MAX_URL_BYTES: usize = 512;
/// Maximum relative path length in bytes (`subdir`, `manifest`, patch/asset paths).
pub const MAX_REL_PATH_BYTES: usize = 256;
/// Maximum number of `[[patch]]` entries.
pub const MAX_PATCHES: usize = 32;
/// Maximum number of toolchain layer references.
pub const MAX_LAYERS: usize = 8;
/// Maximum length of a single `<name>@<version>` layer reference.
pub const MAX_LAYER_REF_BYTES: usize = 128;
/// Maximum number of binaries in `[build].bins`.
pub const MAX_BINS: usize = 16;
/// Maximum number of Cargo feature flags in `[build].features`.
pub const MAX_FEATURES: usize = 64;
/// Maximum number of static asset copies in `[output].assets`.
pub const MAX_ASSETS: usize = 64;

/// Default deterministic `SOURCE_DATE_EPOCH` when a recipe omits it (2023-11-14T22:13:20Z).
pub const DEFAULT_SOURCE_DATE_EPOCH: u64 = 1_700_000_000;
/// Upper bound on `source_date_epoch` (2100-01-01T00:00:00Z).
pub const MAX_SOURCE_DATE_EPOCH: u64 = 4_102_444_800;

/// Limits defaults and hard ceilings.
pub const DEFAULT_TIMEOUT_SECS: u64 = 1_800;
pub const MAX_TIMEOUT_SECS: u64 = 7_200;
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_OUTPUT_BYTES_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
pub const DEFAULT_MAX_RAM_MB: u64 = 4_096;
pub const MIN_RAM_MB: u64 = 64;
pub const MAX_RAM_MB_LIMIT: u64 = 65_536;
pub const DEFAULT_MAX_PROCS: u32 = 256;
pub const MAX_PROCS_LIMIT: u32 = 4_096;
pub const DEFAULT_PCPU: u32 = 400;
pub const MAX_PCPU_LIMIT: u32 = 1_600;
pub const DEFAULT_WORK_DISK_MB: u64 = 4_096;
pub const MIN_WORK_DISK_MB: u64 = 64;
pub const MAX_WORK_DISK_MB_LIMIT: u64 = 65_536;

/// Validation options for `recipe.toml`.
///
/// - `allow_local_file_url`: permits `file://` URLs for offline/test fixtures
///   (default `false`; production recipes require `https://`).
/// - `enforce_permissive_license`: requires `[package].license` to satisfy
///   Atrium's permissive SPDX allowlist (mandatory for Atrium-published builds
///   and when `--enforce-license` is passed; SPDX syntax is ALWAYS validated).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ValidateOpts {
    pub allow_local_file_url: bool,
    pub enforce_permissive_license: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub package: PackageSection,
    pub source: SourceSection,
    #[serde(default, rename = "patch")]
    pub patches: Vec<PatchSpec>,
    pub toolchain: ToolchainSection,
    pub build: BuildSection,
    #[serde(default)]
    pub output: OutputSection,
    #[serde(default)]
    pub limits: LimitsSection,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PackageSection {
    pub id: String,
    pub kind: String,
    pub version: String,
    pub license: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceSection {
    pub url: String,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub archive_sha256: Option<String>,
    pub lock_sha256: String,
    #[serde(default)]
    pub subdir: Option<String>,
    #[serde(default)]
    pub vendor_url: Option<String>,
    #[serde(default)]
    pub vendor_sha256: Option<String>,
    #[serde(default)]
    pub source_date_epoch: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PatchSpec {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolchainSection {
    pub layers: Vec<String>,
    pub arch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildSection {
    pub kind: String,
    pub manifest: String,
    pub bins: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OutputSection {
    #[serde(default = "default_true")]
    pub strip: bool,
    #[serde(default)]
    pub assets: Vec<AssetCopy>,
}

impl Default for OutputSection {
    fn default() -> Self {
        Self {
            strip: true,
            assets: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AssetCopy {
    pub src: String,
    pub dst: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LimitsSection {
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: u64,
    #[serde(default = "default_max_ram_mb")]
    pub max_ram_mb: u64,
    #[serde(default = "default_max_procs")]
    pub max_procs: u32,
    #[serde(default = "default_pcpu")]
    pub pcpu: u32,
    #[serde(default = "default_work_disk_mb")]
    pub work_disk_mb: u64,
}

impl Default for LimitsSection {
    fn default() -> Self {
        Self {
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_ram_mb: DEFAULT_MAX_RAM_MB,
            max_procs: DEFAULT_MAX_PROCS,
            pcpu: DEFAULT_PCPU,
            work_disk_mb: DEFAULT_WORK_DISK_MB,
        }
    }
}

fn default_profile() -> String {
    "release".into()
}
fn default_true() -> bool {
    true
}
fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}
fn default_max_output_bytes() -> u64 {
    DEFAULT_MAX_OUTPUT_BYTES
}
fn default_max_ram_mb() -> u64 {
    DEFAULT_MAX_RAM_MB
}
fn default_max_procs() -> u32 {
    DEFAULT_MAX_PROCS
}
fn default_pcpu() -> u32 {
    DEFAULT_PCPU
}
fn default_work_disk_mb() -> u64 {
    DEFAULT_WORK_DISK_MB
}

impl Recipe {
    /// Load and validate a `recipe.toml` from disk without following symlinks
    /// and enforcing [`MAX_RECIPE_BYTES`].
    pub fn from_file(path: &Path, opts: ValidateOpts) -> Result<Self, String> {
        let bytes = opifex::content::read_regular_nofollow(path, MAX_RECIPE_BYTES)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| format!("{}: recipe is not valid UTF-8", path.display()))?;
        Self::from_str(text, opts)
    }

    /// Parse and strictly validate a `recipe.toml` string.
    pub fn from_str(text: &str, opts: ValidateOpts) -> Result<Self, String> {
        if (text.len() as u64) > MAX_RECIPE_BYTES {
            return Err(format!("recipe exceeds {} byte limit", MAX_RECIPE_BYTES));
        }
        let recipe: Recipe =
            toml::from_str(text).map_err(|e| format!("recipe.toml parse error: {e}"))?;
        recipe.validate(opts)?;
        Ok(recipe)
    }

    /// Deterministic `SOURCE_DATE_EPOCH` used for builds.
    pub fn effective_source_date_epoch(&self) -> u64 {
        self.source
            .source_date_epoch
            .unwrap_or(DEFAULT_SOURCE_DATE_EPOCH)
    }

    /// Convert this recipe into a validated `opifex_catalog::SourceProvenance`
    /// suitable for `opifex catalog add --source`.
    ///
    /// Fails closed if `[source].commit` is absent, if URLs are not `https://`,
    /// or if any `SourceProvenance` invariant fails validation.
    pub fn to_source_provenance(&self) -> Result<opifex_catalog::SourceProvenance, String> {
        let commit = self.source.commit.as_ref().ok_or_else(|| {
            "[source].commit is required to emit catalog SourceProvenance".to_string()
        })?;
        let prov = opifex_catalog::SourceProvenance {
            url: self.source.url.clone(),
            commit: commit.clone(),
            lock_sha256: self.source.lock_sha256.clone(),
            toolchains: self.toolchain.layers.clone(),
            build_kind: self.build.kind.clone(),
            subdir: self.source.subdir.clone().unwrap_or_default(),
            vendor_url: self.source.vendor_url.clone().unwrap_or_default(),
            vendor_sha256: self.source.vendor_sha256.clone().unwrap_or_default(),
            source_date_epoch: self.source.source_date_epoch.unwrap_or(0),
        };
        prov.validate()?;
        Ok(prov)
    }

    /// Synthesize a validated build [`Recipe`] strictly from a signed
    /// `opifex_catalog::Release` and its `SourceProvenance`.
    ///
    /// Binary targets (`[build].bins`) are derived strictly from the signed
    /// `release.manifest` (`Manifest::entry()`, `[[workers]].entry`, and
    /// `[roles.app-settings].entry`) — never from any unverified `atrium.toml`
    /// in `--source-dir`.
    pub fn from_release(release: &opifex_catalog::Release) -> Result<Self, String> {
        let prov = release
            .source
            .as_ref()
            .ok_or_else(|| format!("{}: source not published", release.id))?;
        prov.validate()?;

        if release.kind != "app" {
            return Err(format!(
                "rebuild-release supports package kind \"app\" (got {:?})",
                release.kind
            ));
        }
        if prov.build_kind != "cargo" {
            return Err(format!(
                "unsupported source.build_kind {:?} (Phase 1/2 supports \"cargo\")",
                prov.build_kind
            ));
        }
        if (release.manifest.len() as u64) > opifex::content::MAX_MANIFEST {
            return Err(format!(
                "release.manifest exceeds {} byte limit",
                opifex::content::MAX_MANIFEST
            ));
        }
        if release.manifest.contains('\0') {
            return Err("release.manifest contains NUL byte".into());
        }
        let manifest = portcullis_toml::Manifest::from_str(&release.manifest)
            .map_err(|e| format!("release.manifest parse error: {e:?}"))?;
        let report = portcullis_toml::validate(&manifest);
        if !report.is_ok() {
            return Err(format!(
                "release.manifest validation failed: {}",
                report.errors.join("; ")
            ));
        }
        if portcullis_trust::is_dev(&manifest.app.id) {
            return Err(format!(
                "release.manifest has dev. id {:?}; catalog releases must not use dev. ids",
                manifest.app.id
            ));
        }
        if manifest.app.id != release.id {
            return Err(format!(
                "release.id {:?} does not match release.manifest [app].id {:?}",
                release.id, manifest.app.id
            ));
        }
        if manifest.app.version != release.version {
            return Err(format!(
                "release.version {:?} does not match release.manifest [app].version {:?}",
                release.version, manifest.app.version
            ));
        }

        // Derive [build].bins strictly from the signed manifest's executable entries.
        let mut bins = Vec::new();
        let mut seen_bins = BTreeSet::new();
        let mut push_entry = |entry: &str| -> Result<(), String> {
            let name = entry.rsplit('/').next().unwrap_or(entry);
            if !is_safe_bin_name(name) {
                return Err(format!(
                    "signed release.manifest entry {:?} yields unsafe binary name {:?}",
                    entry, name
                ));
            }
            if !seen_bins.insert(name.to_string()) {
                return Err(format!(
                    "signed release.manifest declares duplicate binary basename {:?}",
                    name
                ));
            }
            bins.push(name.to_string());
            Ok(())
        };
        push_entry(manifest.entry())?;
        for w in &manifest.workers {
            push_entry(&w.entry)?;
        }
        if let Some(pane) = manifest
            .roles
            .as_ref()
            .and_then(|r| r.app_settings.as_ref())
        {
            push_entry(&pane.entry)?;
        }

        let recipe = Recipe {
            package: PackageSection {
                id: release.id.clone(),
                kind: release.kind.clone(),
                version: release.version.clone(),
                // Release metadata carries no separate license field; crate
                // licenses are audited directly from Cargo.lock + source/vendor
                // Cargo.toml manifests in Phase 3 when `--enforce-license` is set.
                license: "NOASSERTION".into(),
            },
            source: SourceSection {
                url: prov.url.clone(),
                commit: Some(prov.commit.clone()),
                archive_sha256: None,
                lock_sha256: prov.lock_sha256.clone(),
                subdir: (!prov.subdir.is_empty()).then(|| prov.subdir.clone()),
                vendor_url: (!prov.vendor_url.is_empty()).then(|| prov.vendor_url.clone()),
                vendor_sha256: (!prov.vendor_sha256.is_empty()).then(|| prov.vendor_sha256.clone()),
                source_date_epoch: (prov.source_date_epoch != 0).then_some(prov.source_date_epoch),
            },
            patches: Vec::new(),
            toolchain: ToolchainSection {
                layers: prov.toolchains.clone(),
                arch: release.arch.clone(),
            },
            build: BuildSection {
                kind: prov.build_kind.clone(),
                manifest: opifex::content::MANIFEST.into(),
                bins,
                features: Vec::new(),
                no_default_features: false,
                profile: "release".into(),
                target: None,
            },
            output: OutputSection::default(),
            limits: LimitsSection::default(),
        };
        recipe.validate(ValidateOpts {
            allow_local_file_url: false,
            enforce_permissive_license: false,
        })?;
        Ok(recipe)
    }

    /// Validate all sections and fail closed on any violation.
    pub fn validate(&self, opts: ValidateOpts) -> Result<(), String> {
        self.validate_package(opts)?;
        self.validate_source(opts)?;
        self.validate_patches()?;
        self.validate_toolchain()?;
        self.validate_build()?;
        self.validate_output()?;
        self.validate_limits()?;
        Ok(())
    }

    fn validate_package(&self, opts: ValidateOpts) -> Result<(), String> {
        let p = &self.package;
        if p.id.len() > 128 || !portcullis_toml::validate::is_valid_app_id(&p.id) {
            return Err(format!(
                "[package].id {:?}: invalid package/app id (reverse-DNS, <= 128 bytes)",
                p.id
            ));
        }
        if portcullis_trust::is_dev(&p.id) {
            return Err(format!(
                "[package].id {:?}: dev. ids are refused in release recipes",
                p.id
            ));
        }
        if !matches!(
            p.kind.as_str(),
            "app" | "runtime" | "font" | "driver" | "layer"
        ) {
            return Err(format!(
                "[package].kind {:?}: must be one of \"app\", \"runtime\", \"font\", \"driver\", \"layer\"",
                p.kind
            ));
        }
        if p.version.is_empty()
            || p.version.len() > 64
            || !p.version.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(format!(
                "[package].version {:?}: must be 1..=64 ASCII graphic bytes",
                p.version
            ));
        }
        // Always enforce valid SPDX expression syntax; gate permissive allowlist
        // on `opts.enforce_permissive_license` (fabrica.md §3.2, opifex.md §10.3).
        let permissive = crate::audit::validate_spdx_syntax(&p.license)
            .map_err(|e| format!("[package].license {:?}: {e}", p.license))?;
        if opts.enforce_permissive_license && !permissive {
            return Err(format!(
                "[package].license {:?}: cannot be satisfied by Atrium's permissive allowlist",
                p.license
            ));
        }
        Ok(())
    }

    fn validate_source(&self, opts: ValidateOpts) -> Result<(), String> {
        let s = &self.source;
        validate_url(&s.url, opts.allow_local_file_url)
            .map_err(|e| format!("[source].url: {e}"))?;

        if s.commit.is_none() && s.archive_sha256.is_none() {
            return Err(
                "[source]: must specify at least one of `commit` (40 hex) or `archive_sha256` (64 hex)"
                    .into(),
            );
        }
        if let Some(c) = &s.commit {
            if !is_lower_hex(c, 40) {
                return Err(format!(
                    "[source].commit {:?}: must be 40 lowercase hex characters",
                    c
                ));
            }
        }
        if let Some(a) = &s.archive_sha256 {
            if !is_lower_hex(a, 64) {
                return Err(format!(
                    "[source].archive_sha256 {:?}: must be 64 lowercase hex characters",
                    a
                ));
            }
        }
        if !is_lower_hex(&s.lock_sha256, 64) {
            return Err(format!(
                "[source].lock_sha256 {:?}: must be 64 lowercase hex characters",
                s.lock_sha256
            ));
        }
        if let Some(sub) = &s.subdir {
            if !is_safe_rel_path(sub, MAX_REL_PATH_BYTES) {
                return Err(format!(
                    "[source].subdir {:?}: must be a safe relative path (<= {} bytes, no `..`, no leading `/`)",
                    sub, MAX_REL_PATH_BYTES
                ));
            }
        }
        match (&s.vendor_url, &s.vendor_sha256) {
            (None, None) => {}
            (Some(vu), Some(vh)) => {
                validate_url(vu, opts.allow_local_file_url)
                    .map_err(|e| format!("[source].vendor_url: {e}"))?;
                if !is_lower_hex(vh, 64) {
                    return Err(format!(
                        "[source].vendor_sha256 {:?}: must be 64 lowercase hex characters",
                        vh
                    ));
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(
                    "[source]: `vendor_url` and `vendor_sha256` must be paired (both set or both omitted)"
                        .into(),
                );
            }
        }
        if let Some(ts) = s.source_date_epoch {
            if ts == 0 || ts > MAX_SOURCE_DATE_EPOCH {
                return Err(format!(
                    "[source].source_date_epoch {ts}: must be in 1..={MAX_SOURCE_DATE_EPOCH}"
                ));
            }
        }
        Ok(())
    }

    fn validate_patches(&self) -> Result<(), String> {
        if self.patches.len() > MAX_PATCHES {
            return Err(format!(
                "[[patch]]: {} entries exceeds maximum of {MAX_PATCHES}",
                self.patches.len()
            ));
        }
        let mut seen = BTreeSet::new();
        for (i, p) in self.patches.iter().enumerate() {
            if !is_safe_rel_path(&p.path, MAX_REL_PATH_BYTES) {
                return Err(format!(
                    "[[patch]] #{}: invalid relative path {:?}",
                    i + 1,
                    p.path
                ));
            }
            if !seen.insert(p.path.as_str()) {
                return Err(format!(
                    "[[patch]] #{}: duplicate patch path {:?}",
                    i + 1,
                    p.path
                ));
            }
            if !is_lower_hex(&p.sha256, 64) {
                return Err(format!(
                    "[[patch]] #{}: sha256 {:?} must be 64 lowercase hex characters",
                    i + 1,
                    p.sha256
                ));
            }
        }
        Ok(())
    }

    fn validate_toolchain(&self) -> Result<(), String> {
        let t = &self.toolchain;
        if t.layers.is_empty() || t.layers.len() > MAX_LAYERS {
            return Err(format!(
                "[toolchain].layers: must contain 1..={MAX_LAYERS} entries (got {})",
                t.layers.len()
            ));
        }
        let mut seen_refs = BTreeSet::new();
        let mut seen_names = BTreeSet::new();
        for layer in &t.layers {
            if layer.len() > MAX_LAYER_REF_BYTES {
                return Err(format!(
                    "[toolchain].layers {:?}: exceeds {MAX_LAYER_REF_BYTES} bytes",
                    layer
                ));
            }
            let Some((name, _ver)) = portcullis_toml::layer::parse_ref(layer) else {
                return Err(format!(
                    "[toolchain].layers {:?}: must be a valid `<name>@<version>` layer reference",
                    layer
                ));
            };
            if !seen_refs.insert(layer.as_str()) {
                return Err(format!(
                    "[toolchain].layers: duplicate layer reference {:?}",
                    layer
                ));
            }
            if !seen_names.insert(name) {
                return Err(format!(
                    "[toolchain].layers: duplicate layer name {:?} (only one version per layer name may mount at /atrium/toolchains/{})",
                    name, name
                ));
            }
        }
        if !matches!(t.arch.as_str(), "aarch64" | "amd64") {
            return Err(format!(
                "[toolchain].arch {:?}: must be \"aarch64\" or \"amd64\"",
                t.arch
            ));
        }
        Ok(())
    }

    fn validate_build(&self) -> Result<(), String> {
        let b = &self.build;
        if !matches!(b.kind.as_str(), "cargo" | "cmake" | "meson") {
            return Err(format!(
                "[build].kind {:?}: must be one of \"cargo\", \"cmake\", \"meson\"",
                b.kind
            ));
        }
        if !is_safe_rel_path(&b.manifest, MAX_REL_PATH_BYTES) {
            return Err(format!(
                "[build].manifest {:?}: must be a safe relative path",
                b.manifest
            ));
        }
        if b.bins.is_empty() || b.bins.len() > MAX_BINS {
            return Err(format!(
                "[build].bins: must contain 1..={MAX_BINS} entries (got {})",
                b.bins.len()
            ));
        }
        let mut seen_bins = BTreeSet::new();
        for bin in &b.bins {
            if !is_safe_bin_name(bin) {
                return Err(format!(
                    "[build].bins {:?}: must be 1..=64 bytes of `[A-Za-z0-9_-]`, not starting with `-`",
                    bin
                ));
            }
            if !seen_bins.insert(bin.as_str()) {
                return Err(format!("[build].bins: duplicate binary name {:?}", bin));
            }
        }
        if b.features.len() > MAX_FEATURES {
            return Err(format!(
                "[build].features: {} entries exceeds maximum of {MAX_FEATURES}",
                b.features.len()
            ));
        }
        let mut seen_feats = BTreeSet::new();
        for feat in &b.features {
            if !is_safe_feature_token(feat) {
                return Err(format!(
                    "[build].features {:?}: invalid Cargo feature token",
                    feat
                ));
            }
            if !seen_feats.insert(feat.as_str()) {
                return Err(format!("[build].features: duplicate feature {:?}", feat));
            }
        }
        if b.profile != "release" {
            return Err(format!(
                "[build].profile {:?}: Phase 1 supports only \"release\"",
                b.profile
            ));
        }
        if let Some(target) = &b.target {
            if !is_safe_target_triple(target) {
                return Err(format!(
                    "[build].target {:?}: invalid Rust target triple",
                    target
                ));
            }
        }
        Ok(())
    }

    fn validate_output(&self) -> Result<(), String> {
        if self.output.assets.len() > MAX_ASSETS {
            return Err(format!(
                "[output].assets: {} entries exceeds maximum of {MAX_ASSETS}",
                self.output.assets.len()
            ));
        }
        let mut seen_dst = BTreeSet::new();
        for (i, a) in self.output.assets.iter().enumerate() {
            if !is_safe_rel_path(&a.src, MAX_REL_PATH_BYTES) {
                return Err(format!(
                    "[output].assets #{}: invalid src path {:?}",
                    i + 1,
                    a.src
                ));
            }
            if !is_safe_rel_path(&a.dst, MAX_REL_PATH_BYTES) {
                return Err(format!(
                    "[output].assets #{}: invalid dst path {:?}",
                    i + 1,
                    a.dst
                ));
            }
            if opifex::content::TOP.contains(&a.dst.as_str())
                || a.dst == opifex::inventory::FILE
                || a.dst == opifex::revision::MARKER
            {
                return Err(format!(
                    "[output].assets #{}: dst {:?} is reserved",
                    i + 1,
                    a.dst
                ));
            }
            if !seen_dst.insert(a.dst.as_str()) {
                return Err(format!(
                    "[output].assets #{}: duplicate dst {:?}",
                    i + 1,
                    a.dst
                ));
            }
        }
        Ok(())
    }

    fn validate_limits(&self) -> Result<(), String> {
        let l = &self.limits;
        if l.timeout_secs == 0 || l.timeout_secs > MAX_TIMEOUT_SECS {
            return Err(format!(
                "[limits].timeout_secs {}: must be in 1..={MAX_TIMEOUT_SECS}",
                l.timeout_secs
            ));
        }
        if l.max_output_bytes == 0 || l.max_output_bytes > MAX_OUTPUT_BYTES_LIMIT {
            return Err(format!(
                "[limits].max_output_bytes {}: must be in 1..={MAX_OUTPUT_BYTES_LIMIT}",
                l.max_output_bytes
            ));
        }
        if l.max_ram_mb < MIN_RAM_MB || l.max_ram_mb > MAX_RAM_MB_LIMIT {
            return Err(format!(
                "[limits].max_ram_mb {}: must be in {MIN_RAM_MB}..={MAX_RAM_MB_LIMIT}",
                l.max_ram_mb
            ));
        }
        if l.max_procs == 0 || l.max_procs > MAX_PROCS_LIMIT {
            return Err(format!(
                "[limits].max_procs {}: must be in 1..={MAX_PROCS_LIMIT}",
                l.max_procs
            ));
        }
        if l.pcpu == 0 || l.pcpu > MAX_PCPU_LIMIT {
            return Err(format!(
                "[limits].pcpu {}: must be in 1..={MAX_PCPU_LIMIT}",
                l.pcpu
            ));
        }
        if l.work_disk_mb < MIN_WORK_DISK_MB || l.work_disk_mb > MAX_WORK_DISK_MB_LIMIT {
            return Err(format!(
                "[limits].work_disk_mb {}: must be in {MIN_WORK_DISK_MB}..={MAX_WORK_DISK_MB_LIMIT}",
                l.work_disk_mb
            ));
        }
        Ok(())
    }
}

/// Exact lowercase hexadecimal check (`0-9a-f`).
pub fn is_lower_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Safe relative path: non-empty, bounded, no leading/trailing `/`, no `\`,
/// no `.` or `..` segments, no empty segments, only plain safe ASCII bytes.
pub fn is_safe_rel_path(p: &str, max_len: usize) -> bool {
    if p.is_empty() || p.len() > max_len || p.starts_with('/') || p.ends_with('/') {
        return false;
    }
    if p.contains('\\') {
        return false;
    }
    p.split('/').all(|c| {
        !c.is_empty()
            && c != "."
            && c != ".."
            && c.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'@')
            })
    })
}

/// Safe Cargo binary name: 1..=64 bytes of `[A-Za-z0-9_-]`, never starting with `-`.
pub fn is_safe_bin_name(s: &str) -> bool {
    let b = s.as_bytes();
    let Some(&first) = b.first() else {
        return false;
    };
    if b.len() > 64 || first == b'-' {
        return false;
    }
    b.iter()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

/// Safe Cargo feature token (including `dep/feat` or `dep?/feat` syntax):
/// 1..=64 bytes, never starting with `-`, no `..`, no leading/trailing `/` or `//`.
pub fn is_safe_feature_token(s: &str) -> bool {
    let b = s.as_bytes();
    let Some(&first) = b.first() else {
        return false;
    };
    if b.len() > 64 || first == b'-' || s.starts_with('/') || s.ends_with('/') || s.contains("..")
    {
        return false;
    }
    s.split('/').all(|seg| {
        !seg.is_empty()
            && seg.bytes().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'+' | b'?')
            })
    })
}

/// Safe Rust target triple: e.g. `aarch64-unknown-freebsd`, `x86_64-unknown-linux-gnu`.
pub fn is_safe_target_triple(s: &str) -> bool {
    let b = s.as_bytes();
    let Some(&first) = b.first() else {
        return false;
    };
    if b.len() < 3 || b.len() > 64 || !first.is_ascii_lowercase() || s.ends_with('-') {
        return false;
    }
    let parts: Vec<&str> = s.split('-').collect();
    if !(2..=4).contains(&parts.len()) {
        return false;
    }
    parts.iter().all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    })
}

/// Strict URL validator aligned with `opifex_catalog::source::SourceProvenance`:
/// `https://` always allowed; `file://` allowed ONLY when `allow_local_file` is true.
///
/// Rejects whitespace, control chars, backslashes, `#` fragments, RFC 3986
/// forbidden characters, `@` userinfo, malformed/octal IPv4 or invalid IPv6,
/// malformed host labels, `//`, raw or percent-encoded `.`/`..`/path separators/
/// control bytes (including `%0d%0a`, `.%2e`, `%2e.`, `%2f`).
pub fn validate_url(url: &str, allow_local_file: bool) -> Result<(), String> {
    if url.is_empty() || url.len() > MAX_URL_BYTES {
        return Err(format!("URL length must be 1..={MAX_URL_BYTES} bytes"));
    }
    if !url.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(
            "URL must contain only ASCII graphic characters (no whitespace or controls)".into(),
        );
    }
    if url.contains('\\') {
        return Err("URL must not contain backslashes".into());
    }
    if url.contains('#') {
        return Err("URL fragment '#' is forbidden".into());
    }
    if url
        .bytes()
        .any(|b| matches!(b, b'"' | b'<' | b'>' | b'^' | b'`' | b'{' | b'|' | b'}'))
    {
        return Err("URL contains forbidden RFC 3986 character".into());
    }

    if let Some(rest) = url.strip_prefix("https://") {
        let (authority, suffix) = match rest.find(|c| matches!(c, '/' | '?')) {
            Some(idx) => {
                let auth = rest
                    .get(..idx)
                    .ok_or_else(|| "invalid URL authority boundary".to_string())?;
                let tail = rest
                    .get(idx..)
                    .ok_or_else(|| "invalid URL path boundary".to_string())?;
                (auth, tail)
            }
            None => (rest, ""),
        };
        validate_authority(authority)?;

        let (path, query) = match suffix.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (suffix, None),
        };
        if !path.is_empty() {
            if path.contains("//") {
                return Err("https URL path must not contain empty '//' segments".into());
            }
            for seg in path.trim_start_matches('/').split('/') {
                if !seg.is_empty() {
                    validate_url_path_segment(seg)?;
                }
            }
        }
        if let Some(q) = query {
            let _ = decode_and_check_percent(q, false)?;
        }
        return Ok(());
    }

    if let Some(rest) = url.strip_prefix("file://") {
        if !allow_local_file {
            return Err(
                "file:// URLs are forbidden unless offline/test mode is explicitly enabled".into(),
            );
        }
        if !rest.starts_with('/') || rest.len() < 2 {
            return Err("file:// URL must specify an absolute path (file:///...)".into());
        }
        if rest.contains('@') || rest.contains('?') {
            return Err("file:// URL must not contain `@` or `?`".into());
        }
        if rest.contains("//") {
            return Err("file:// URL path must not contain empty '//' segments".into());
        }
        for seg in rest.trim_start_matches('/').split('/') {
            if !seg.is_empty() {
                validate_url_path_segment(seg)?;
            }
        }
        return Ok(());
    }

    Err(format!(
        "URL scheme must be `https://` (got {:?})",
        url.split("://").next().unwrap_or(url)
    ))
}

fn validate_authority(authority: &str) -> Result<(), String> {
    if authority.is_empty() {
        return Err("https URL must have a non-empty host".into());
    }
    if authority.contains('@') {
        return Err("https URL must not contain userinfo credentials (`@`)".into());
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, port_part)) = after_bracket.split_once(']') else {
            return Err("https URL has unterminated IPv6 host literal".into());
        };
        if ipv6.parse::<Ipv6Addr>().is_err() {
            return Err("https URL has invalid IPv6 host literal".into());
        }
        if !port_part.is_empty() {
            let Some(port_str) = port_part.strip_prefix(':') else {
                return Err("https URL has invalid suffix after IPv6 host".into());
            };
            validate_port(port_str)?;
        }
    } else {
        let (host, port_opt) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        validate_url_host(host)?;
        if let Some(port_str) = port_opt {
            validate_port(port_str)?;
        }
    }
    Ok(())
}

fn validate_url_host(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err("https URL has invalid host length".into());
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(format!("https URL has malformed host {:?}", host));
    }
    let mut all_numeric = true;
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!("https URL has invalid host label {:?}", label));
        }
        if !label.bytes().all(|b| b.is_ascii_digit()) {
            all_numeric = false;
        }
    }
    if all_numeric && host.parse::<Ipv4Addr>().is_err() {
        return Err(format!("https URL has invalid numeric IPv4 host {:?}", host));
    }
    Ok(())
}

fn validate_url_path_segment(seg: &str) -> Result<(), String> {
    if seg == "." || seg == ".." {
        return Err("URL path must not contain '.' or '..' segments".into());
    }
    let decoded = decode_and_check_percent(seg, true)?;
    if decoded.as_slice() == b"." || decoded.as_slice() == b".." {
        return Err("URL path must not contain percent-encoded '.' or '..' segments".into());
    }
    Ok(())
}

fn decode_and_check_percent(part: &str, forbid_slashes: bool) -> Result<Vec<u8>, String> {
    let mut decoded = Vec::with_capacity(part.len());
    let mut bytes = part.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let Some(hi) = bytes.next().and_then(hex_nibble) else {
                return Err("URL has malformed percent-encoding".into());
            };
            let Some(lo) = bytes.next().and_then(hex_nibble) else {
                return Err("URL has malformed percent-encoding".into());
            };
            let val = (hi << 4) | lo;
            if val < 0x20 || val == 0x7f {
                return Err("URL contains percent-encoded control character".into());
            }
            if forbid_slashes && (val == b'/' || val == b'\\') {
                return Err("URL contains percent-encoded path separator".into());
            }
            decoded.push(val);
        } else {
            decoded.push(b);
        }
    }
    Ok(decoded)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn validate_port(port: &str) -> Result<(), String> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid URL port {:?}", port));
    }
    let n: u16 = port
        .parse()
        .map_err(|_| format!("URL port out of range {:?}", port))?;
    if n == 0 {
        return Err("URL port must be >= 1".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_recipe_toml() -> String {
        let hex40 = "a".repeat(40);
        let hex64 = "b".repeat(64);
        format!(
            r#"
[package]
id = "org.example.hello"
kind = "app"
version = "1.2.3"
license = "MIT OR Apache-2.0"

[source]
url = "https://github.com/example/hello.git"
commit = "{hex40}"
lock_sha256 = "{hex64}"
source_date_epoch = 1700000000

[toolchain]
layers = ["rust@1.91.0"]
arch = "aarch64"

[build]
kind = "cargo"
manifest = "atrium.toml"
bins = ["hello"]
features = ["default-ui"]
no_default_features = false
profile = "release"
"#
        )
    }

    #[test]
    fn valid_recipe_parses_and_validates() {
        let r = Recipe::from_str(&valid_recipe_toml(), ValidateOpts::default()).unwrap();
        assert_eq!(r.package.id, "org.example.hello");
        assert_eq!(r.limits.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert!(r.output.strip);
    }

    #[test]
    fn refuses_dev_id_unknown_fields_and_flag_injection() {
        let base = valid_recipe_toml();
        let dev = base.replace("org.example.hello", "dev.alice.hello");
        assert!(Recipe::from_str(&dev, ValidateOpts::default())
            .unwrap_err()
            .contains("dev."));

        let extra = format!("{base}\nrustflags = \"-C opt-level=0\"\n");
        assert!(Recipe::from_str(&extra, ValidateOpts::default()).is_err());

        let flag_bin = base.replace("\"hello\"", "\"--manifest-path=/etc/passwd\"");
        assert!(Recipe::from_str(&flag_bin, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].bins"));

        let flag_feat = base.replace("\"default-ui\"", "\"--all-features\"");
        assert!(Recipe::from_str(&flag_feat, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].features"));
    }

    #[test]
    fn license_syntax_always_checked_and_permissive_allowlist_gated() {
        let base = valid_recipe_toml();
        let gpl = base.replace("MIT OR Apache-2.0", "MIT AND GPL-3.0");

        // Without enforce_permissive_license, valid SPDX syntax parses cleanly (third-party ports).
        assert!(Recipe::from_str(&gpl, ValidateOpts::default()).is_ok());

        // With enforce_permissive_license, copyleft fails closed.
        let strict = ValidateOpts {
            allow_local_file_url: false,
            enforce_permissive_license: true,
        };
        assert!(Recipe::from_str(&gpl, strict)
            .unwrap_err()
            .contains("permissive allowlist"));

        // Malformed SPDX ALWAYS fails even without enforce_permissive_license.
        let malformed = base.replace("MIT OR Apache-2.0", "MIT OR");
        assert!(Recipe::from_str(&malformed, ValidateOpts::default()).is_err());
    }

    #[test]
    fn url_validator_matches_source_provenance_strictness() {
        let base = valid_recipe_toml();
        let file_url = base.replace("https://github.com/example/hello.git", "file:///tmp/repo");
        assert!(Recipe::from_str(&file_url, ValidateOpts::default())
            .unwrap_err()
            .contains("file://"));
        assert!(Recipe::from_str(
            &file_url,
            ValidateOpts {
                allow_local_file_url: true,
                enforce_permissive_license: false,
            }
        )
        .is_ok());

        let bad_https = [
            "https://user:pass@github.com/example/hello.git",
            "https://github.com/example/.%2e/hello.git",
            "https://github.com/example/%2e./hello.git",
            "https://github.com/example/%2e/hello.git",
            "https://github.com/example/a%2fb/hello.git",
            "https://github.com/example/hello%0d%0a.git",
            "https://github.com/example/hello.git#frag",
            "https://github.com/example/hello\"bad.git",
            "https://github.com/example/hello|bad.git",
            "https://github.com/example/hello`bad`.git",
            "https://[:::::]/repo.git",
            "https://127.0.0.999/repo.git",
            "https://0177.0.0.1/repo.git",
            "https://a.-b.com/repo.git",
            "https://github.com/a//b/repo.git",
            "https://github.com/a/./b/repo.git",
            "https://github.com/a/%ZZ/repo.git",
        ];
        for bad in bad_https {
            assert!(
                validate_url(bad, false).is_err(),
                "expected refusal for {bad:?}"
            );
        }

        for bad_file in [
            "file:///tmp/.%2e/etc/passwd",
            "file:///tmp/%2e./etc/passwd",
            "file:///tmp/a//b",
            "file:///tmp/a/./b",
            "file:///tmp/a#frag",
        ] {
            assert!(
                validate_url(bad_file, true).is_err(),
                "expected refusal for {bad_file:?}"
            );
        }

        // Valid IPv6 and IPv4 URLs still pass.
        assert!(validate_url("https://[::1]:8443/org/repo.git", false).is_ok());
        assert!(validate_url("https://192.0.2.1:443/org/repo.git", false).is_ok());
    }

    #[test]
    fn refuses_unpaired_vendor() {
        let base = valid_recipe_toml();
        let unpaired = base.replace(
            "source_date_epoch = 1700000000",
            "vendor_url = \"https://example.com/vendor.tar.gz\"",
        );
        assert!(Recipe::from_str(&unpaired, ValidateOpts::default())
            .unwrap_err()
            .contains("paired"));
    }

    #[test]
    fn to_source_provenance_and_from_release_roundtrip_and_refusals() {
        let r = Recipe::from_str(&valid_recipe_toml(), ValidateOpts::default()).unwrap();
        let prov = r.to_source_provenance().unwrap();
        assert_eq!(prov.url, "https://github.com/example/hello.git");
        assert_eq!(prov.commit, "a".repeat(40));
        assert_eq!(prov.lock_sha256, "b".repeat(64));
        assert_eq!(prov.toolchains, vec!["rust@1.91.0"]);
        assert_eq!(prov.build_kind, "cargo");
        assert_eq!(prov.source_date_epoch, 1_700_000_000);
        let parsed_back = opifex_catalog::SourceProvenance::parse(&prov.canonical_toml().unwrap()).unwrap();
        assert_eq!(prov, parsed_back);

        // Recipe without commit (archive-only) cannot produce git SourceProvenance.
        let mut no_commit = r.clone();
        no_commit.source.commit = None;
        no_commit.source.archive_sha256 = Some("c".repeat(64));
        assert!(no_commit.to_source_provenance().unwrap_err().contains("commit"));

        // Release -> Recipe synthesis extracts [app].entry AND [[workers]].entry!
        let manifest = format!(
            "[app]\nid = \"org.example.hello\"\nname = \"Hello\"\nversion = \"1.2.3\"\nentry = \"bin/hello\"\n\n\
             [[workers]]\nname = \"parse\"\nentry = \"bin/hello-parse\"\n\n\
             [bundle]\ncontent = \"sha256:{}\"\n",
            "d".repeat(64)
        );
        let rel = opifex_catalog::Release {
            id: "org.example.hello".into(),
            version: "1.2.3".into(),
            arch: "aarch64".into(),
            kind: "app".into(),
            signer: "0123456789abcdef".into(),
            manifest,
            sig: "AAAA".into(),
            archive_sha256: "e".repeat(64),
            archive_size: 100,
            urls: vec!["https://example.com/a.insula".into()],
            publisher: String::new(),
            cas_index_sha256: String::new(),
            cas_index_size: 0,
            cas_urls: Vec::new(),
            source: Some(prov.clone()),
        };
        let synth = Recipe::from_release(&rel).unwrap();
        assert_eq!(synth.build.bins, vec!["hello", "hello-parse"]);
        assert_eq!(synth.source.lock_sha256, prov.lock_sha256);

        // Missing source fails closed with "source not published".
        let mut no_src = rel.clone();
        no_src.source = None;
        assert!(Recipe::from_release(&no_src)
            .unwrap_err()
            .contains("source not published"));

        // Unsupported build_kind fails closed.
        let mut cmake_rel = rel.clone();
        cmake_rel.source.as_mut().unwrap().build_kind = "cmake".into();
        assert!(Recipe::from_release(&cmake_rel)
            .unwrap_err()
            .contains("unsupported source.build_kind"));
    }
}
