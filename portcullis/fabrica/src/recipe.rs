//! Phase 0: Declarative `recipe.toml` parser and strict validator.
//!
//! Every struct uses `#[serde(deny_unknown_fields)]` so arbitrary shell strings,
//! `RUSTFLAGS`, environment overrides, or unrecognised keys are refused at parse
//! time. Files are read through [`opifex::content::read_regular_nofollow`] with
//! a strict [`MAX_RECIPE_BYTES`] cap.

use std::collections::{BTreeMap, BTreeSet};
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
/// Maximum number of binaries in `[build].bins` (or a single `[[build.extra_crates]]`).
pub const MAX_BINS: usize = 16;
/// Maximum number of `[[build.extra_crates]]` entries.
pub const MAX_EXTRA_CRATES: usize = 8;
/// Maximum total number of binaries across primary `[build].bins` + all `[[build.extra_crates]]`.
pub const MAX_TOTAL_BINS: usize = 32;
/// Maximum number of Cargo feature flags in `[build].features`.
pub const MAX_FEATURES: usize = 64;
/// Maximum number of typed configure options in `[build].configure` (CMake/Meson).
pub const MAX_CONFIGURE_OPTS: usize = 64;
/// Maximum length of a `[build].configure` key in bytes.
pub const MAX_CONFIGURE_KEY_BYTES: usize = 128;
/// Maximum length of a `[build].configure` value in bytes.
pub const MAX_CONFIGURE_VAL_BYTES: usize = 256;
/// Maximum number of static asset copies in `[output].assets`.
pub const MAX_ASSETS: usize = 64;
/// Maximum number of private shared libraries in `[output].libs`.
pub const MAX_LIBS: usize = 32;
/// Maximum length of a single private shared library filename in `[output].libs`.
pub const MAX_LIB_NAME_BYTES: usize = 128;
/// Maximum number of static libraries in `[output].static_libs`.
pub const MAX_STATIC_LIBS: usize = 8;
/// Maximum length of a single static library filename in `[output].static_libs`.
pub const MAX_STATIC_LIB_NAME_BYTES: usize = 64;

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
    #[serde(default)]
    pub manifest: String,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub bins: Vec<String>,
    #[serde(default)]
    pub lib: bool,
    #[serde(default)]
    pub soname: Option<String>,
    #[serde(default)]
    pub no_std_static: bool,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub configure: BTreeMap<String, String>,
    #[serde(default)]
    pub extra_crates: Vec<ExtraCrateBuild>,
}

/// Companion crate built in the same Cargo pipeline to produce worker/helper
/// binaries packaged alongside the primary crate (Cargo builds only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExtraCrateBuild {
    /// Safe relative path inside source root (no `..`, no leading `/`).
    pub subdir: String,
    /// Exact 64 lowercase hex SHA-256 of `<subdir>/Cargo.lock`.
    pub lock_sha256: String,
    /// Optional validated Cargo workspace package (`-p <pkg>`).
    #[serde(default)]
    pub package: Option<String>,
    /// 1..=16 validated binary names, globally unique across the recipe.
    pub bins: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OutputSection {
    #[serde(default = "default_true")]
    pub strip: bool,
    #[serde(default)]
    pub assets: Vec<AssetCopy>,
    #[serde(default)]
    pub libs: Vec<String>,
    #[serde(default)]
    pub static_libs: Vec<String>,
}

impl Default for OutputSection {
    fn default() -> Self {
        Self {
            strip: true,
            assets: Vec::new(),
            libs: Vec::new(),
            static_libs: Vec::new(),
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

    /// All declared binary names across primary `[build].bins` and every
    /// `[[build.extra_crates]]` in deterministic order.
    pub fn all_bins(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.build.bins.iter().map(String::as_str).collect();
        for ec in &self.build.extra_crates {
            out.extend(ec.bins.iter().map(String::as_str));
        }
        out
    }

    /// Convert this recipe into a validated `opifex_catalog::SourceProvenance`
    /// suitable for `opifex catalog add --source`.
    ///
    /// Fails closed if `[package].kind == "system"`, if `[source].commit` is
    /// absent, if URLs are not `https://`, or if any `SourceProvenance`
    /// invariant fails validation.
    pub fn to_source_provenance(&self) -> Result<opifex_catalog::SourceProvenance, String> {
        if self.package.kind == "system" {
            return Err(
                "to_source_provenance is not supported for package kind \"system\"".to_string(),
            );
        }
        let commit = self.source.commit.as_ref().ok_or_else(|| {
            "[source].commit is required to emit catalog SourceProvenance".to_string()
        })?;
        let prov = opifex_catalog::SourceProvenance {
            url: self.source.url.clone(),
            commit: commit.clone(),
            archive_sha256: self.source.archive_sha256.clone().unwrap_or_default(),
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
        if !matches!(prov.build_kind.as_str(), "cargo" | "cmake" | "meson") {
            return Err(format!(
                "unsupported source.build_kind {:?} (supported: \"cargo\", \"cmake\", \"meson\")",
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
                archive_sha256: (!prov.archive_sha256.is_empty()).then(|| prov.archive_sha256.clone()),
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
                package: None,
                bins,
                lib: false,
                soname: None,
                no_std_static: false,
                features: Vec::new(),
                no_default_features: false,
                profile: "release".into(),
                target: None,
                configure: BTreeMap::new(),
                extra_crates: Vec::new(),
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
            "app" | "runtime" | "font" | "driver" | "layer" | "system"
        ) {
            return Err(format!(
                "[package].kind {:?}: must be one of \"app\", \"runtime\", \"font\", \"driver\", \"layer\", \"system\"",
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
        if self.package.kind == "system" {
            if !b.manifest.is_empty() {
                return Err(format!(
                    "[build].manifest {:?}: must be omitted or empty when [package].kind = \"system\"",
                    b.manifest
                ));
            }
        } else if !is_safe_rel_path(&b.manifest, MAX_REL_PATH_BYTES) {
            return Err(format!(
                "[build].manifest {:?}: must be a safe relative path",
                b.manifest
            ));
        }
        if let Some(pkg) = &b.package {
            if b.kind != "cargo" {
                return Err(
                    "[build].package is only allowed for \"cargo\" builds".into(),
                );
            }
            if !is_safe_package_name(pkg) {
                return Err(format!(
                    "[build].package {:?}: must be 1..=64 bytes of `[A-Za-z0-9_-]`, not starting with `-`",
                    pkg
                ));
            }
        }
        if b.lib {
            if self.package.kind != "system" {
                return Err(
                    "[build].lib = true is only allowed when [package].kind = \"system\"".into(),
                );
            }
            if b.kind != "cargo" {
                return Err("[build].lib = true is only allowed for \"cargo\" builds".into());
            }
        }
        if b.no_std_static {
            if self.package.kind != "system" {
                return Err(
                    "[build].no_std_static = true is only allowed when [package].kind = \"system\""
                        .into(),
                );
            }
            if b.kind != "cargo" {
                return Err(
                    "[build].no_std_static = true is only allowed for \"cargo\" builds".into(),
                );
            }
        }
        if b.lib && b.no_std_static {
            return Err("[build].lib and [build].no_std_static are mutually exclusive".into());
        }
        if let Some(soname) = &b.soname {
            if !b.lib {
                return Err("[build].soname is only allowed when [build].lib = true".into());
            }
            if !is_safe_private_lib_name(soname) {
                return Err(format!(
                    "[build].soname {:?}: must be a safe private shared library filename (e.g. libatrium.so.0)",
                    soname
                ));
            }
            if is_forbidden_base_system_lib(soname) {
                return Err(format!(
                    "[build].soname {:?}: base system libraries must never be used as soname",
                    soname
                ));
            }
        }
        if b.lib {
            if !b.bins.is_empty() {
                return Err(format!(
                    "[build].lib = true requires empty [build].bins (got {} entries; library recipes must not mix executable binaries and shared libraries)",
                    b.bins.len()
                ));
            }
            if self.output.libs.is_empty() && self.output.static_libs.is_empty() {
                return Err(
                    "[build].lib = true requires at least one entry in [output].libs or [output].static_libs"
                        .into(),
                );
            }
        } else if b.bins.is_empty() || b.bins.len() > MAX_BINS {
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
        if !b.configure.is_empty() {
            if b.kind == "cargo" {
                return Err(
                    "[build].configure is only allowed for \"cmake\" and \"meson\" builds".into(),
                );
            }
            if b.configure.len() > MAX_CONFIGURE_OPTS {
                return Err(format!(
                    "[build].configure: {} entries exceeds maximum of {MAX_CONFIGURE_OPTS}",
                    b.configure.len()
                ));
            }
            for (k, v) in &b.configure {
                validate_configure_entry(&b.kind, k, v)?;
            }
        }
        if !b.extra_crates.is_empty() {
            if b.kind != "cargo" {
                return Err(
                    "[[build.extra_crates]] is only allowed for \"cargo\" builds".into(),
                );
            }
            if b.lib {
                return Err(
                    "[[build.extra_crates]] is not allowed when [build].lib = true".into(),
                );
            }
            if b.extra_crates.len() > MAX_EXTRA_CRATES {
                return Err(format!(
                    "[[build.extra_crates]]: {} entries exceeds maximum of {MAX_EXTRA_CRATES}",
                    b.extra_crates.len()
                ));
            }
            let mut total_bins = b.bins.len();
            let mut subdir_locks: BTreeMap<&str, &str> = BTreeMap::new();
            if let Some(primary_sub) = self.source.subdir.as_deref() {
                subdir_locks.insert(primary_sub, self.source.lock_sha256.as_str());
            }
            for (idx, ec) in b.extra_crates.iter().enumerate() {
                let n = idx + 1;
                if !is_safe_rel_path(&ec.subdir, MAX_REL_PATH_BYTES) {
                    return Err(format!(
                        "[[build.extra_crates]] #{n}: invalid subdir {:?}",
                        ec.subdir
                    ));
                }
                if !is_lower_hex(&ec.lock_sha256, 64) {
                    return Err(format!(
                        "[[build.extra_crates]] #{n}: lock_sha256 {:?} must be 64 lowercase hex characters",
                        ec.lock_sha256
                    ));
                }
                if let Some(&prev_lock) = subdir_locks.get(ec.subdir.as_str()) {
                    if prev_lock != ec.lock_sha256 {
                        return Err(format!(
                            "[[build.extra_crates]] #{n}: conflicting lock_sha256 for shared subdir {:?}",
                            ec.subdir
                        ));
                    }
                } else {
                    subdir_locks.insert(ec.subdir.as_str(), ec.lock_sha256.as_str());
                }
                if let Some(pkg) = &ec.package {
                    if !is_safe_package_name(pkg) {
                        return Err(format!(
                            "[[build.extra_crates]] #{n}: package {:?} must be 1..=64 bytes of `[A-Za-z0-9_-]`, not starting with `-`",
                            pkg
                        ));
                    }
                }
                if ec.bins.is_empty() || ec.bins.len() > MAX_BINS {
                    return Err(format!(
                        "[[build.extra_crates]] #{n}: bins must contain 1..={MAX_BINS} entries (got {})",
                        ec.bins.len()
                    ));
                }
                for bin in &ec.bins {
                    if !is_safe_bin_name(bin) {
                        return Err(format!(
                            "[[build.extra_crates]] #{n}: bin {:?} must be 1..=64 bytes of `[A-Za-z0-9_-]`, not starting with `-`",
                            bin
                        ));
                    }
                    if !seen_bins.insert(bin.as_str()) {
                        return Err(format!(
                            "[[build.extra_crates]] #{n}: duplicate binary name {:?} collides with another crate in this recipe",
                            bin
                        ));
                    }
                }
                total_bins = total_bins
                    .checked_add(ec.bins.len())
                    .ok_or_else(|| "total binary count overflow".to_string())?;
                if total_bins > MAX_TOTAL_BINS {
                    return Err(format!(
                        "total binary count across [build].bins and [[build.extra_crates]] ({total_bins}) exceeds maximum of {MAX_TOTAL_BINS}"
                    ));
                }
                if ec.features.len() > MAX_FEATURES {
                    return Err(format!(
                        "[[build.extra_crates]] #{n}: {} features exceeds maximum of {MAX_FEATURES}",
                        ec.features.len()
                    ));
                }
                let mut seen_ec_feats = BTreeSet::new();
                for feat in &ec.features {
                    if !is_safe_feature_token(feat) {
                        return Err(format!(
                            "[[build.extra_crates]] #{n}: invalid Cargo feature token {:?}",
                            feat
                        ));
                    }
                    if !seen_ec_feats.insert(feat.as_str()) {
                        return Err(format!(
                            "[[build.extra_crates]] #{n}: duplicate feature {:?}",
                            feat
                        ));
                    }
                }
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
        if self.output.libs.len() > MAX_LIBS {
            return Err(format!(
                "[output].libs: {} entries exceeds maximum of {MAX_LIBS}",
                self.output.libs.len()
            ));
        }
        let mut seen_libs = BTreeSet::new();
        for lib in &self.output.libs {
            if !is_safe_private_lib_name(lib) {
                return Err(format!(
                    "[output].libs {:?}: must be a safe private shared library filename (e.g. libfoo.so.1)",
                    lib
                ));
            }
            if is_forbidden_base_system_lib(lib) {
                return Err(format!(
                    "[output].libs {:?}: base system libraries must never be bundled",
                    lib
                ));
            }
            if !seen_libs.insert(lib.as_str()) {
                return Err(format!("[output].libs: duplicate library {:?}", lib));
            }
        }
        let mut seen_static_libs = BTreeSet::new();
        if !self.output.static_libs.is_empty() {
            if self.package.kind != "system" {
                return Err(
                    "[output].static_libs is only allowed when [package].kind = \"system\"".into(),
                );
            }
            if self.build.kind == "cargo" && !self.build.lib {
                return Err(
                    "[output].static_libs requires [build].lib = true for \"cargo\" builds".into(),
                );
            }
            if self.output.static_libs.len() > MAX_STATIC_LIBS {
                return Err(format!(
                    "[output].static_libs: {} entries exceeds maximum of {MAX_STATIC_LIBS}",
                    self.output.static_libs.len()
                ));
            }
            for slib in &self.output.static_libs {
                if !is_safe_static_lib_name(slib) {
                    return Err(format!(
                        "[output].static_libs {:?}: must match `lib[A-Za-z0-9._-]+.a` (<= {MAX_STATIC_LIB_NAME_BYTES} bytes, no `/`, no `..`, no leading `-`)",
                        slib
                    ));
                }
                if is_forbidden_base_system_static_lib(slib) {
                    return Err(format!(
                        "[output].static_libs {:?}: base system static libraries must never be bundled",
                        slib
                    ));
                }
                if !seen_static_libs.insert(slib.as_str()) {
                    return Err(format!(
                        "[output].static_libs: duplicate static library {:?}",
                        slib
                    ));
                }
                if seen_libs.contains(slib.as_str()) {
                    return Err(format!(
                        "[output].static_libs {:?}: collides with [output].libs entry",
                        slib
                    ));
                }
            }
        }
        let system_bins: BTreeSet<&str> = if self.package.kind == "system" {
            self.all_bins().into_iter().collect()
        } else {
            BTreeSet::new()
        };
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
                || a.dst == "system.toml"
                || a.dst == "system.toml.sig"
            {
                return Err(format!(
                    "[output].assets #{}: dst {:?} is reserved",
                    i + 1,
                    a.dst
                ));
            }
            if let Some(bin_name) = a.dst.strip_prefix("bin/") {
                if system_bins.contains(bin_name) {
                    return Err(format!(
                        "[output].assets #{}: dst {:?} collides with built system binary {:?}",
                        i + 1,
                        a.dst,
                        bin_name
                    ));
                }
            }
            if let Some(lib_name) = a.dst.strip_prefix("lib/") {
                if seen_libs.contains(lib_name) {
                    return Err(format!(
                        "[output].assets #{}: dst {:?} collides with [output].libs entry {:?}",
                        i + 1,
                        a.dst,
                        lib_name
                    ));
                }
                if seen_static_libs.contains(lib_name) {
                    return Err(format!(
                        "[output].assets #{}: dst {:?} collides with [output].static_libs entry {:?}",
                        i + 1,
                        a.dst,
                        lib_name
                    ));
                }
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
    is_safe_rel_path_bytes(p.as_bytes(), max_len)
}

/// Zero-allocation byte-level validator for [`is_safe_rel_path`].
pub(crate) fn is_safe_rel_path_bytes(bytes: &[u8], max_len: usize) -> bool {
    if bytes.is_empty() || bytes.len() > max_len {
        return false;
    }
    if bytes[0] == b'/' || bytes[bytes.len() - 1] == b'/' {
        return false;
    }
    let mut seg_len = 0usize;
    let mut all_dots = true;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            return false;
        }
        if b == b'/' {
            if seg_len == 0 || (all_dots && (seg_len == 1 || seg_len == 2)) {
                return false;
            }
            seg_len = 0;
            all_dots = true;
        } else {
            if !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'@')) {
                return false;
            }
            if b != b'.' {
                all_dots = false;
            }
            seg_len += 1;
        }
        i += 1;
    }
    !(all_dots && (seg_len == 1 || seg_len == 2))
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

/// Safe Cargo workspace package name (`-p <pkg>`): 1..=64 bytes of
/// `[A-Za-z0-9_-]`, never starting with `-`.
pub fn is_safe_package_name(s: &str) -> bool {
    is_safe_bin_name(s)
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

/// Authoritative pinned lockfile / build definition filename for each supported
/// `[build].kind` (`Cargo.lock`, `CMakeLists.txt`, `meson.build`).
pub fn backend_lockfile_name(build_kind: &str) -> Result<&'static str, String> {
    match build_kind {
        "cargo" => Ok("Cargo.lock"),
        "cmake" => Ok("CMakeLists.txt"),
        "meson" => Ok("meson.build"),
        other => Err(format!("unsupported [build].kind {:?}", other)),
    }
}

/// Strictly validate a single `[build].configure` key/value pair for `cmake` or `meson`.
///
/// Blocks shell metacharacters, whitespace, control bytes, flag smuggling (`-` prefix),
/// path traversal (`..`), and compiler/linker/toolchain/hook/network overrides
/// (case-insensitively and across `-`/`_` normalizations for Meson).
pub fn validate_configure_entry(build_kind: &str, key: &str, val: &str) -> Result<(), String> {
    let kb = key.as_bytes();
    let Some(&kfirst) = kb.first() else {
        return Err("[build].configure: empty key is refused".into());
    };
    if kb.len() > MAX_CONFIGURE_KEY_BYTES
        || kfirst == b'-'
        || !(kfirst.is_ascii_alphabetic() || kfirst == b'_')
        || key.contains("..")
        || !kb
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(format!(
            "[build].configure key {:?}: must be 1..={MAX_CONFIGURE_KEY_BYTES} safe ASCII bytes starting with `[A-Za-z_]` (no `-` prefix, whitespace, `:`, `.`, or shell metachars)",
            key
        ));
    }

    let vb = val.as_bytes();
    let Some(&vfirst) = vb.first() else {
        return Err(format!(
            "[build].configure[{key:?}]: empty value is refused"
        ));
    };
    if vb.len() > MAX_CONFIGURE_VAL_BYTES
        || vfirst == b'-'
        || val.contains("..")
        || !vb
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b','))
    {
        return Err(format!(
            "[build].configure[{key:?}] value {:?}: must be 1..={MAX_CONFIGURE_VAL_BYTES} safe ASCII token bytes (no `-` prefix, `..`, whitespace, or shell metachars)",
            val
        ));
    }

    match build_kind {
        "cmake" => {
            if is_forbidden_cmake_var(key) {
                return Err(format!(
                    "[build].configure key {:?}: forbidden CMake compiler/toolchain/hook/network override",
                    key
                ));
            }
            Ok(())
        }
        "meson" => {
            if is_forbidden_meson_opt(key) {
                return Err(format!(
                    "[build].configure key {:?}: forbidden Meson compiler/linker/wrap/file override",
                    key
                ));
            }
            Ok(())
        }
        other => Err(format!(
            "[build].configure is not supported for build.kind {:?}",
            other
        )),
    }
}

/// Case-insensitive fail-closed blocklist of CMake cache variables: blocks all
/// CMake-reserved (`CMAKE_*`), FetchContent (`FETCHCONTENT_*`), CPack/CTest,
/// and compiler override variables so recipes can only pass project-defined options.
pub fn is_forbidden_cmake_var(key: &str) -> bool {
    let u = key.to_ascii_uppercase();
    u.starts_with("CMAKE_")
        || u.starts_with("FETCHCONTENT_")
        || u.starts_with("CPACK_")
        || u.starts_with("CTEST_")
        || u.starts_with("CPM_")
        || u.starts_with("VCPKG_")
        || u.starts_with("CONAN_")
        || u.contains("COMPILER")
        || u.contains("_TOOLCHAIN")
}

/// Case-insensitive (`-`/`_` normalized) fail-closed blocklist of Meson built-in
/// options that override compiler/linker flags, wrap download mode, native/cross
/// files, sanitizer/LTO base options, or install layout.
pub fn is_forbidden_meson_opt(key: &str) -> bool {
    let norm = key.to_ascii_lowercase().replace('-', "_");
    if matches!(
        norm.as_str(),
        "native_file"
            | "cross_file"
            | "wrap_mode"
            | "force_fallback_for"
            | "layout"
            | "prefix"
            | "bindir"
            | "sbindir"
            | "libdir"
            | "libexecdir"
            | "datadir"
            | "sysconfdir"
            | "localstatedir"
            | "sharedstatedir"
            | "includedir"
            | "infodir"
            | "mandir"
            | "licensedir"
            | "buildtype"
            | "debug"
            | "optimization"
            | "strip"
            | "backend"
            | "reconfigure"
            | "wipe"
            | "vsenv"
            | "c_compiler"
            | "cpp_compiler"
            | "cc"
            | "cxx"
            | "ar"
            | "ld"
    ) {
        return true;
    }
    norm.ends_with("_args")
        || norm.ends_with("_link_args")
        || norm.starts_with("b_")
        || norm.starts_with("wrap_")
        || norm.starts_with("native_file")
        || norm.starts_with("cross_file")
        || norm.starts_with("cmake_")
        || norm.starts_with("pkg_config")
}

/// Safe private shared library filename: 1..=128 ASCII bytes, no slashes or `..`,
/// starts with an ASCII letter, ends with `.so` or contains `.so.<ver>`.
pub fn is_safe_private_lib_name(name: &str) -> bool {
    let b = name.as_bytes();
    let Some(&first) = b.first() else {
        return false;
    };
    if b.len() > MAX_LIB_NAME_BYTES
        || !first.is_ascii_alphabetic()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.ends_with('.')
        || !b
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'+'))
    {
        return false;
    }
    name.ends_with(".so")
        || name
            .split_once(".so.")
            .is_some_and(|(stem, ver)| !stem.is_empty() && !ver.is_empty())
}

/// Safe static archive library filename: matches `lib[A-Za-z0-9._-]+\.a`,
/// max 64 bytes, no `/`, `\`, `..`, or leading `-`.
pub fn is_safe_static_lib_name(name: &str) -> bool {
    if name.len() > MAX_STATIC_LIB_NAME_BYTES
        || name.starts_with('-')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return false;
    }
    let Some(rest) = name.strip_prefix("lib") else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(".a") else {
        return false;
    };
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

const BASE_SYSTEM_LIB_STEMS: &[&str] = &[
    "libc",
    "libm",
    "libthr",
    "libpthread",
    "librt",
    "libdl",
    "libutil",
    "libkvm",
    "libgcc_s",
    "libcompiler_rt",
    "libsys",
    "libc++",
    "libcxxrt",
    "libstdc++",
    "libresolv",
    "libnsl",
    "libanl",
    "libcrypt",
];

/// Return true if `name` (basename or path) refers to a base system shared
/// library or dynamic linker that bundles must NEVER ship (`opifex.md` §7.5).
pub fn is_forbidden_base_system_lib(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    if base.starts_with("ld-elf")
        || base.starts_with("ld-linux")
        || base.starts_with("ld-musl")
        || base.starts_with("libsystem")
    {
        return true;
    }
    for stem in BASE_SYSTEM_LIB_STEMS {
        let exact = format!("{stem}.so");
        let prefixed = format!("{stem}.so.");
        if base == exact || base.starts_with(&prefixed) {
            return true;
        }
    }
    false
}

/// Return true if `name` (basename or path) refers to a base system static
/// archive (`libc.a`, `libm.a`, `libthr.a`, `libgcc.a`, `libcompiler_rt.a`,
/// `libsys.a`, etc.) that recipes must NEVER bundle or stage.
pub fn is_forbidden_base_system_static_lib(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    if matches!(
        base.as_str(),
        "libsystem.a" | "libgcc.a" | "libgcc_eh.a"
    ) {
        return true;
    }
    for stem in BASE_SYSTEM_LIB_STEMS {
        if base == format!("{stem}.a") {
            return true;
        }
    }
    false
}

/// Library-level defense-in-depth validation of system-only build/output fields
/// (`lib`, `soname`, `no_std_static`, `static_libs`) so callers constructing a
/// [`Recipe`] struct directly cannot bypass `Recipe::from_str` validation.
pub(crate) fn validate_system_only_build_fields(recipe: &Recipe) -> Result<(), String> {
    let b = &recipe.build;
    if b.lib {
        if recipe.package.kind != "system" {
            return Err(
                "[build].lib = true is only allowed when [package].kind = \"system\"".into(),
            );
        }
        if b.kind != "cargo" {
            return Err("[build].lib = true is only allowed for \"cargo\" builds".into());
        }
        if !b.bins.is_empty() {
            return Err(
                "[build].lib = true requires empty [build].bins".into(),
            );
        }
        if b.no_std_static {
            return Err("[build].lib and [build].no_std_static are mutually exclusive".into());
        }
        if recipe.output.libs.is_empty() && recipe.output.static_libs.is_empty() {
            return Err(
                "[build].lib = true requires at least one entry in [output].libs or [output].static_libs"
                    .into(),
            );
        }
    }
    if let Some(soname) = &b.soname {
        if recipe.package.kind != "system" || !b.lib {
            return Err(
                "[build].soname is only allowed when [package].kind = \"system\" and [build].lib = true"
                    .into(),
            );
        }
        if !is_safe_private_lib_name(soname) || is_forbidden_base_system_lib(soname) {
            return Err(format!("unsafe or base-system [build].soname {:?}", soname));
        }
    }
    if b.no_std_static {
        if recipe.package.kind != "system" {
            return Err(
                "[build].no_std_static = true is only allowed when [package].kind = \"system\""
                    .into(),
            );
        }
        if b.kind != "cargo" {
            return Err(
                "[build].no_std_static = true is only allowed for \"cargo\" builds".into(),
            );
        }
        if b.lib {
            return Err("[build].lib and [build].no_std_static are mutually exclusive".into());
        }
    }
    if !recipe.output.static_libs.is_empty() {
        if recipe.package.kind != "system" {
            return Err(
                "[output].static_libs is only allowed when [package].kind = \"system\"".into(),
            );
        }
        if b.kind == "cargo" && !b.lib {
            return Err(
                "[output].static_libs requires [build].lib = true for \"cargo\" builds".into(),
            );
        }
        for slib in &recipe.output.static_libs {
            if !is_safe_static_lib_name(slib) || is_forbidden_base_system_static_lib(slib) {
                return Err(format!(
                    "[output].static_libs {:?}: unsafe or base-system static library refused",
                    slib
                ));
            }
        }
    }
    Ok(())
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
        assert_eq!(synth.source.archive_sha256, None);

        // Optional archive_sha256 round-trips through Recipe -> SourceProvenance -> Release -> Recipe.
        let mut with_arch = r.clone();
        let arch_hex = "f".repeat(64);
        with_arch.source.archive_sha256 = Some(arch_hex.clone());
        let prov_arch = with_arch.to_source_provenance().unwrap();
        assert_eq!(prov_arch.archive_sha256, arch_hex);
        let parsed_arch =
            opifex_catalog::SourceProvenance::parse(&prov_arch.canonical_toml().unwrap()).unwrap();
        assert_eq!(parsed_arch.archive_sha256, arch_hex);
        let mut arch_rel = rel.clone();
        arch_rel.source = Some(prov_arch);
        let synth_arch = Recipe::from_release(&arch_rel).unwrap();
        assert_eq!(synth_arch.source.archive_sha256.as_deref(), Some(arch_hex.as_str()));
        assert_eq!(synth_arch.source.commit.as_deref(), Some(prov.commit.as_str()));

        // Malformed archive_sha256 on Release fails closed in Recipe::from_release.
        let mut bad_arch_rel = arch_rel.clone();
        bad_arch_rel.source.as_mut().unwrap().archive_sha256 = "NOTHEX".into();
        assert!(Recipe::from_release(&bad_arch_rel)
            .unwrap_err()
            .contains("archive_sha256"));

        // Missing source fails closed with "source not published".
        let mut no_src = rel.clone();
        no_src.source = None;
        assert!(Recipe::from_release(&no_src)
            .unwrap_err()
            .contains("source not published"));

        // CMake and Meson build_kinds are supported in M3; unknown build_kind fails closed.
        let mut cmake_rel = rel.clone();
        cmake_rel.source.as_mut().unwrap().build_kind = "cmake".into();
        let cmake_synth = Recipe::from_release(&cmake_rel).unwrap();
        assert_eq!(cmake_synth.build.kind, "cmake");

        let mut meson_rel = rel.clone();
        meson_rel.source.as_mut().unwrap().build_kind = "meson".into();
        let meson_synth = Recipe::from_release(&meson_rel).unwrap();
        assert_eq!(meson_synth.build.kind, "meson");

        let mut bad_kind_rel = rel.clone();
        bad_kind_rel.source.as_mut().unwrap().build_kind = "bazel".into();
        assert!(Recipe::from_release(&bad_kind_rel).is_err());
    }

    #[test]
    fn configure_blocklist_and_private_libs_validation() {
        let base_cmake = valid_recipe_toml()
            .replace("kind = \"cargo\"", "kind = \"cmake\"")
            .replace("features = [\"default-ui\"]", "configure = { ENABLE_FOO = \"ON\", MAX_ITEMS = \"42\" }");
        let r = Recipe::from_str(&base_cmake, ValidateOpts::default()).unwrap();
        assert_eq!(r.build.configure.get("ENABLE_FOO").map(String::as_str), Some("ON"));

        for bad_key in [
            "CMAKE_C_COMPILER",
            "cmake_c_compiler",
            "CMAKE_CXX_COMPILER",
            "CMAKE_ASM_COMPILER",
            "CMAKE_C_COMPILER_LAUNCHER",
            "CMAKE_LINKER",
            "CMAKE_AR",
            "CMAKE_RANLIB",
            "CMAKE_TOOLCHAIN_FILE",
            "cmake_toolchain_file",
            "CMAKE_PROJECT_INCLUDE",
            "CMAKE_PROJECT_INCLUDE_BEFORE",
            "CMAKE_PROJECT_FOO_INCLUDE",
            "CMAKE_MAKE_PROGRAM",
            "CMAKE_C_FLAGS",
            "CMAKE_C_FLAGS_RELEASE",
            "CMAKE_CXX_FLAGS",
            "CMAKE_EXE_LINKER_FLAGS",
            "CMAKE_SHARED_LINKER_FLAGS",
            "CMAKE_MODULE_LINKER_FLAGS",
            "FETCHCONTENT_FULLY_DISCONNECTED",
            "fetchcontent_source_dir_foo",
            "CMAKE_FIND_ROOT_PATH",
            "CMAKE_FIND_ROOT_PATH_MODE_PROGRAM",
            "CPM_SOURCE_CACHE",
            "VCPKG_TARGET_TRIPLET",
            "CONAN_USER_HOME",
            "FOO_TOOLCHAIN_FILE",
            "-DHIJACK",
            "BAD;KEY",
        ] {
            assert!(
                validate_configure_entry("cmake", bad_key, "ON").is_err(),
                "expected cmake configure refusal for key {bad_key:?}"
            );
        }

        for bad_meson in [
            "c_args",
            "C_ARGS",
            "c-args",
            "cpp_args",
            "c_link_args",
            "cpp_link_args",
            "native-file",
            "native_file",
            "cross-file",
            "cross_file",
            "wrap_mode",
            "wrap-mode",
            "WRAP_MODE",
            "layout",
            "sbindir",
            "infodir",
            "mandir",
            "licensedir",
            "sharedstatedir",
            "b_sanitize",
            "build.c_args",
            "sub:c_args",
            "-Dwrap_mode",
        ] {
            assert!(
                validate_configure_entry("meson", bad_meson, "default").is_err(),
                "expected meson configure refusal for key {bad_meson:?}"
            );
        }
        assert!(validate_configure_entry("meson", "enable_foo", "true").is_ok());
        assert!(validate_configure_entry("meson", "enable_foo", "-O0").is_err());
        assert!(validate_configure_entry("meson", "enable_foo", "a;id").is_err());

        // Private libs vs forbidden base system libs
        assert!(is_safe_private_lib_name("libdemo.so"));
        assert!(is_safe_private_lib_name("libdemo.so.1.2"));
        assert!(!is_safe_private_lib_name("../libdemo.so"));
        assert!(!is_safe_private_lib_name("lib/libdemo.so"));
        assert!(!is_safe_private_lib_name("notalib.txt"));
        for sys in [
            "libc.so.7",
            "libc.so.6",
            "libm.so.5",
            "libthr.so.3",
            "libpthread.so.0",
            "ld-elf.so.1",
            "ld-linux-x86-64.so.2",
        ] {
            assert!(is_forbidden_base_system_lib(sys), "expected base lib refusal for {sys:?}");
        }
        assert!(!is_forbidden_base_system_lib("libmyhelper.so.1"));
    }

    #[test]
    fn system_kind_package_and_extra_crates_validation() {
        let hex40 = "a".repeat(40);
        let hex64 = "b".repeat(64);
        let hex64_c = "c".repeat(64);

        // Valid `kind = "system"` omits `[build].manifest`, supports `package` & `extra_crates`.
        let sys_toml = format!(
            r#"
[package]
id = "org.atrium.system.portcullis"
kind = "system"
version = "0.1.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://github.com/atrium-os/atrium.git"
commit = "{hex40}"
lock_sha256 = "{hex64}"
subdir = "portcullis"

[toolchain]
layers = ["rust@1.100.0"]
arch = "amd64"

[build]
kind = "cargo"
package = "portcullisd"
bins = ["portcullisd"]

[[build.extra_crates]]
subdir = "portcullis"
lock_sha256 = "{hex64}"
package = "jaild"
bins = ["atrium-jaild"]
features = ["sysfil"]
no_default_features = false

[[build.extra_crates]]
subdir = "helper"
lock_sha256 = "{hex64_c}"
bins = ["helper-cli"]
"#
        );
        let r = Recipe::from_str(&sys_toml, ValidateOpts::default()).unwrap();
        assert_eq!(r.package.kind, "system");
        assert!(r.build.manifest.is_empty());
        assert_eq!(r.build.package.as_deref(), Some("portcullisd"));
        assert_eq!(r.all_bins(), vec!["portcullisd", "atrium-jaild", "helper-cli"]);

        // `to_source_provenance` fails closed on `kind = "system"`.
        assert!(r.to_source_provenance().unwrap_err().contains("system"));

        // `kind = "system"` with non-empty `[build].manifest` fails closed.
        let sys_with_manifest = sys_toml.replace(
            "package = \"portcullisd\"",
            "manifest = \"atrium.toml\"\npackage = \"portcullisd\"",
        );
        assert!(Recipe::from_str(&sys_with_manifest, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].manifest"));

        // `kind = "app"` omitting `[build].manifest` still fails closed.
        let app_missing_manifest = valid_recipe_toml().replace("manifest = \"atrium.toml\"\n", "");
        assert!(Recipe::from_str(&app_missing_manifest, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].manifest"));

        // Flag-like `[build].package` and non-cargo `[build].package` fail closed.
        let bad_pkg = sys_toml.replace("package = \"portcullisd\"", "package = \"--all\"");
        assert!(Recipe::from_str(&bad_pkg, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].package"));
        let cmake_pkg = valid_recipe_toml()
            .replace("kind = \"cargo\"", "kind = \"cmake\"")
            .replace("bins = [\"hello\"]", "package = \"foo\"\nbins = [\"hello\"]");
        assert!(Recipe::from_str(&cmake_pkg, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].package"));

        // Duplicate bin across primary and `extra_crates` fails closed.
        let dup_bin = sys_toml.replace("\"helper-cli\"", "\"portcullisd\"");
        assert!(Recipe::from_str(&dup_bin, ValidateOpts::default())
            .unwrap_err()
            .contains("duplicate binary name"));

        // Conflicting `lock_sha256` on shared `subdir` fails closed.
        let conflict_lock = sys_toml.replacen(&hex64, &"d".repeat(64), 2);
        // First replacement changed primary lock_sha256, second changed extra #1 — restore primary.
        let conflict_lock = conflict_lock.replacen(&"d".repeat(64), &hex64, 1);
        assert!(Recipe::from_str(&conflict_lock, ValidateOpts::default())
            .unwrap_err()
            .contains("conflicting lock_sha256"));

        // `extra_crates` refused on non-cargo builds.
        let cmake_extra = format!(
            "{}\n[[build.extra_crates]]\nsubdir = \"aux\"\nlock_sha256 = \"{hex64_c}\"\nbins = [\"auxbin\"]\n",
            valid_recipe_toml().replace("kind = \"cargo\"", "kind = \"cmake\"")
        );
        assert!(Recipe::from_str(&cmake_extra, ValidateOpts::default())
            .unwrap_err()
            .contains("extra_crates"));

        // More than MAX_EXTRA_CRATES (8) entries fails closed.
        let mut too_many = valid_recipe_toml();
        for idx in 0..=MAX_EXTRA_CRATES {
            too_many.push_str(&format!(
                "\n[[build.extra_crates]]\nsubdir = \"c{idx}\"\nlock_sha256 = \"{hex64_c}\"\nbins = [\"b{idx}\"]\n"
            ));
        }
        assert!(Recipe::from_str(&too_many, ValidateOpts::default())
            .unwrap_err()
            .contains("exceeds maximum"));

        // More than MAX_TOTAL_BINS (32) total bins fails closed.
        let mut too_many_bins = valid_recipe_toml();
        for idx in 0..3 {
            let bins: Vec<String> = (0..12).map(|j| format!("\"e{idx}_{j}\"")).collect();
            too_many_bins.push_str(&format!(
                "\n[[build.extra_crates]]\nsubdir = \"c{idx}\"\nlock_sha256 = \"{hex64_c}\"\nbins = [{}]\n",
                bins.join(", ")
            ));
        }
        assert!(Recipe::from_str(&too_many_bins, ValidateOpts::default())
            .unwrap_err()
            .contains("total binary count"));

        // System recipe refuses `system.toml` asset and colliding `bin/<bin>` asset.
        let bad_sys_asset = format!(
            "{sys_toml}\n[output]\nassets = [{{ src = \"README.md\", dst = \"system.toml\" }}]\n"
        );
        assert!(Recipe::from_str(&bad_sys_asset, ValidateOpts::default())
            .unwrap_err()
            .contains("reserved"));
        let bad_bin_asset = format!(
            "{sys_toml}\n[output]\nassets = [{{ src = \"README.md\", dst = \"bin/portcullisd\" }}]\n"
        );
        assert!(Recipe::from_str(&bad_bin_asset, ValidateOpts::default())
            .unwrap_err()
            .contains("collides"));
    }

    #[test]
    fn library_and_no_std_static_recipe_validation_and_refusals() {
        let hex40 = "a".repeat(40);
        let hex64 = "b".repeat(64);

        // Valid pure library system recipe (`libatrium` shape).
        let lib_toml = format!(
            r#"
[package]
id = "org.atrium.system.libatrium"
kind = "system"
version = "0.1.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://github.com/atrium-os/atrium.git"
commit = "{hex40}"
lock_sha256 = "{hex64}"
subdir = "libatrium"

[toolchain]
layers = ["rust@1.100.0", "c-dev@2026.11"]
arch = "aarch64"

[build]
kind = "cargo"
lib = true
soname = "libatrium.so.0"
bins = []
target = "aarch64-unknown-freebsd"

[output]
strip = true
libs = ["libatrium.so"]
static_libs = ["libatrium.a"]
"#
        );
        let r = Recipe::from_str(&lib_toml, ValidateOpts::default()).unwrap();
        assert!(r.build.lib);
        assert_eq!(r.build.soname.as_deref(), Some("libatrium.so.0"));
        assert!(r.build.bins.is_empty());
        assert_eq!(r.output.libs, vec!["libatrium.so"]);
        assert_eq!(r.output.static_libs, vec!["libatrium.a"]);

        // Omitting `bins` completely also works when `lib = true`.
        let lib_no_bins_key = lib_toml.replace("bins = []\n", "");
        assert!(Recipe::from_str(&lib_no_bins_key, ValidateOpts::default()).is_ok());

        // Refusal: `lib = true` on `kind = "app"`.
        let app_lib = lib_toml
            .replace("kind = \"system\"", "kind = \"app\"")
            .replace("lib = true", "manifest = \"atrium.toml\"\nlib = true");
        assert!(Recipe::from_str(&app_lib, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].lib"));

        // Refusal: `lib = true` on non-cargo (`cmake`).
        let cmake_lib = lib_toml.replace("kind = \"cargo\"", "kind = \"cmake\"");
        assert!(Recipe::from_str(&cmake_lib, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].lib"));

        // Refusal: `lib = true` with empty `bins`, `libs`, and `static_libs`.
        let empty_lib = lib_toml
            .replace("libs = [\"libatrium.so\"]\n", "")
            .replace("static_libs = [\"libatrium.a\"]\n", "");
        assert!(Recipe::from_str(&empty_lib, ValidateOpts::default())
            .unwrap_err()
            .contains("[output].libs or [output].static_libs"));

        // Refusal: `soname` when `lib = false`.
        let soname_no_lib = lib_toml
            .replace("lib = true\n", "")
            .replace("bins = []", "bins = [\"foo\"]");
        assert!(Recipe::from_str(&soname_no_lib, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].soname"));

        // Refusal: base system lib or unsafe path as `soname`.
        for bad_so in ["libc.so.7", "ld-elf.so.1", "../libevil.so", "notalib.txt"] {
            let s = lib_toml.replace("libatrium.so.0", bad_so);
            assert!(
                Recipe::from_str(&s, ValidateOpts::default()).is_err(),
                "expected refusal for soname={bad_so:?}"
            );
        }

        // Refusal: invalid `static_libs` names, duplicates, >8 entries, asset collision, non-system.
        for bad_slib in [
            "atrium.a",
            "lib.a",
            "libfoo.so",
            "../libfoo.a",
            "lib/foo.a",
            "libfoo..bar.a",
            "-libfoo.a",
            &format!("lib{}.a", "a".repeat(60)),
        ] {
            let s = lib_toml.replace("libatrium.a", bad_slib);
            assert!(
                Recipe::from_str(&s, ValidateOpts::default()).is_err(),
                "expected refusal for static_lib={bad_slib:?}"
            );
        }
        let dup_slib = lib_toml.replace(
            "static_libs = [\"libatrium.a\"]",
            "static_libs = [\"libatrium.a\", \"libatrium.a\"]",
        );
        assert!(Recipe::from_str(&dup_slib, ValidateOpts::default())
            .unwrap_err()
            .contains("duplicate static library"));
        let too_many_slibs = lib_toml.replace(
            "static_libs = [\"libatrium.a\"]",
            "static_libs = [\"lib1.a\", \"lib2.a\", \"lib3.a\", \"lib4.a\", \"lib5.a\", \"lib6.a\", \"lib7.a\", \"lib8.a\", \"lib9.a\"]",
        );
        assert!(Recipe::from_str(&too_many_slibs, ValidateOpts::default())
            .unwrap_err()
            .contains("exceeds maximum"));
        let collide_asset = format!(
            "{lib_toml}assets = [{{ src = \"README.md\", dst = \"lib/libatrium.a\" }}]\n"
        );
        assert!(Recipe::from_str(&collide_asset, ValidateOpts::default())
            .unwrap_err()
            .contains("collides with [output].static_libs"));
        let app_slib = format!(
            "{}\n[output]\nstatic_libs = [\"libdemo.a\"]\n",
            valid_recipe_toml()
        );
        assert!(Recipe::from_str(&app_slib, ValidateOpts::default())
            .unwrap_err()
            .contains("[output].static_libs"));

        // Valid `no_std_static = true` with `extra_crates` (`hospes` shape).
        let hospes_toml = format!(
            r#"
[package]
id = "org.atrium.system.hospes"
kind = "system"
version = "0.1.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://github.com/atrium-os/atrium.git"
commit = "{hex40}"
lock_sha256 = "{hex64}"
subdir = "hospes"

[toolchain]
layers = ["rust@1.100.0"]
arch = "aarch64"

[build]
kind = "cargo"
no_std_static = true
package = "hospes-codec"
bins = ["hospes-codec"]
target = "aarch64-unknown-freebsd"

[[build.extra_crates]]
subdir = "hospes"
lock_sha256 = "{hex64}"
package = "hospes-cdm"
bins = ["hospes-cdm"]

[[build.extra_crates]]
subdir = "hospes"
lock_sha256 = "{hex64}"
package = "sigillum-p11"
bins = ["sigillum-p11"]
"#
        );
        let hr = Recipe::from_str(&hospes_toml, ValidateOpts::default()).unwrap();
        assert!(hr.build.no_std_static);
        assert_eq!(hr.all_bins(), vec!["hospes-codec", "hospes-cdm", "sigillum-p11"]);

        // Refusal: `no_std_static` + `lib = true` mutually exclusive.
        let both = lib_toml.replace("lib = true", "lib = true\nno_std_static = true");
        assert!(Recipe::from_str(&both, ValidateOpts::default())
            .unwrap_err()
            .contains("mutually exclusive"));

        // Refusal: `no_std_static` on `kind = "app"` or `cmake`.
        let app_ns = valid_recipe_toml().replace("bins = [\"hello\"]", "no_std_static = true\nbins = [\"hello\"]");
        assert!(Recipe::from_str(&app_ns, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].no_std_static"));
        let cmake_ns = hospes_toml
            .replace("kind = \"cargo\"", "kind = \"cmake\"")
            .replace("package = \"hospes-codec\"\n", "");
        assert!(Recipe::from_str(&cmake_ns, ValidateOpts::default())
            .unwrap_err()
            .contains("[build].no_std_static"));

        // P1-3: `lib = true` with non-empty `bins` MUST fail closed.
        let lib_with_bins = lib_toml.replace("bins = []", "bins = [\"helper\"]");
        assert!(Recipe::from_str(&lib_with_bins, ValidateOpts::default())
            .unwrap_err()
            .contains("requires empty [build].bins"));

        // P0-2: `libsys.so.7` and `libcompiler_rt.so` blocked in libs/soname.
        for bad_so in ["libsys.so.7", "libcompiler_rt.so"] {
            let s1 = lib_toml.replace("libatrium.so.0", bad_so);
            assert!(
                Recipe::from_str(&s1, ValidateOpts::default()).is_err(),
                "expected base-system soname refusal for {bad_so:?}"
            );
            let s2 = lib_toml.replace("libs = [\"libatrium.so\"]", &format!("libs = [\"{bad_so}\"]"));
            assert!(
                Recipe::from_str(&s2, ValidateOpts::default()).is_err(),
                "expected base-system lib refusal for {bad_so:?}"
            );
        }

        // P0-2: base-system static archives refused in `[output].static_libs`.
        for bad_a in [
            "libc.a",
            "libm.a",
            "libthr.a",
            "libgcc.a",
            "libgcc_s.a",
            "libcompiler_rt.a",
            "libsys.a",
        ] {
            let s = lib_toml.replace("libatrium.a", bad_a);
            assert!(
                Recipe::from_str(&s, ValidateOpts::default())
                    .unwrap_err()
                    .contains("base system static libraries"),
                "expected base-system static lib refusal for {bad_a:?}"
            );
        }

        // P0-2: `[output].static_libs` on Cargo recipe with `lib = false` refused.
        let cargo_no_lib_slib = lib_toml
            .replace("lib = true\n", "")
            .replace("soname = \"libatrium.so.0\"\n", "")
            .replace("bins = []", "bins = [\"tool\"]");
        assert!(Recipe::from_str(&cargo_no_lib_slib, ValidateOpts::default())
            .unwrap_err()
            .contains("requires [build].lib = true"));
    }
}
