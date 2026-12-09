//! Phase 3: Hostile-output audit, permissive SPDX license audit, and unsigned pack.
//!
//! Treats every byte produced by Phase 2 as hostile:
//! - Walks the staged bundle using `symlink_metadata` / `O_NOFOLLOW`, rejecting
//!   symlinks (all symlinks by default; escaping symlinks always), setuid/setgid/
//!   sticky bits, hardlinks, FIFOs/sockets/devices, reserved top-level files
//!   (`atrium.toml.sig`, `content.index`, `components.index`, `revision.marker`),
//!   and oversized files.
//! - Validates `atrium.toml` via `portcullis_toml::Manifest::from_str` +
//!   `portcullis_toml::validate`, checking package id/version consistency and
//!   verifying every declared entry/worker binary exists.
//! - Audits `Cargo.lock` + ALL vendored crate `Cargo.toml` manifests (indexed by
//!   exact parsed `(package.name, package.version)`, never trusting folder names,
//!   rejecting duplicate decoys) + ALL local workspace/path-dep `Cargo.toml`
//!   manifests (for `source == None` entries) + `[package].license`, using a real
//!   recursive-descent SPDX expression evaluator (`WITH` > `AND` > `OR`).
//! - Calls `opifex::app::pack(&bundle_dir, None)` (NEVER signs during build) and
//!   returns the 4-field `opifex::sign::Package`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::recipe::Recipe;

/// Top-level manifest filename for `kind = "system"` packages.
pub const SYSTEM_MANIFEST: &str = "system.toml";
/// Detached signature filename refused inside build outputs for `kind = "system"`.
pub const SYSTEM_MANIFEST_SIG: &str = "system.toml.sig";
/// Schema identifier for `system.toml`.
pub const SYSTEM_PKG_SCHEMA: &str = "atrium-system-pkg/1";

/// Deterministic manifest written for `kind = "system"` packages.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SystemManifest {
    pub schema: String,
    pub system: SystemSection,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SystemSection {
    pub id: String,
    pub version: String,
    pub arch: String,
    pub content: String,
    pub bins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub static_libs: Vec<String>,
}

/// Maximum SPDX expression length accepted.
pub const MAX_SPDX_BYTES: usize = 256;
/// Maximum parenthesis nesting depth in an SPDX expression.
const MAX_SPDX_DEPTH: usize = 16;
/// Maximum `Cargo.lock` size read during license audit (16 MiB).
pub const MAX_LOCKFILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum crate `Cargo.toml` size read during license audit (256 KiB).
pub const MAX_CARGO_TOML_BYTES: u64 = 256 * 1024;
/// Maximum directory depth allowed in an output bundle tree or local crate walk.
const MAX_AUDIT_DEPTH: usize = 32;
/// Maximum entries allowed in an output bundle tree or local crate walk.
const MAX_AUDIT_ENTRIES: usize = 50_000;
/// Maximum direct subdirectories scanned under `vendor/`.
const MAX_VENDOR_CRATES: usize = 10_000;

/// Atrium permissive license allowlist (`docs/LICENSING-POLICY.md`,
/// `scripts/licence-audit.py`, `docs/spec/fabrica.md` §4.3).
/// MPL-2.0 is NOT auto-allowed; copyleft licenses (GPL, LGPL, AGPL, SSPL, BUSL,
/// CDDL, EPL) are forbidden.
pub const PERMISSIVE_ALLOWLIST: &[&str] = &[
    "MIT",
    "MIT-0",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "0BSD",
    "ISC",
    "Zlib",
    "CC0-1.0",
    "Unlicense",
    "BSL-1.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "bzip2-1.0.6",
    "IJG",
];

/// Options controlling Phase 3 hostile-output audit.
#[derive(Debug, Clone, Copy)]
pub struct AuditOpts {
    /// Fail closed if any crate (recipe, root, local path/workspace dep, or
    /// transitive vendored dep) has a non-permissive, malformed, or missing
    /// SPDX license expression.
    pub enforce_permissive_license: bool,
    /// Maximum total bytes allowed across all regular files in the output bundle.
    pub max_output_bytes: u64,
    /// Whether strictly in-tree relative symlinks are permitted in non-top,
    /// non-entry paths. Defaults to `false` (all symlinks refused in Rust app bundles).
    pub allow_in_tree_symlinks: bool,
}

impl Default for AuditOpts {
    fn default() -> Self {
        Self {
            enforce_permissive_license: true,
            max_output_bytes: crate::recipe::DEFAULT_MAX_OUTPUT_BYTES,
            allow_in_tree_symlinks: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateLicense {
    pub name: String,
    pub version: String,
    pub license: Option<String>,
    pub permissive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LicenseViolation {
    pub name: String,
    pub version: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LicenseAuditReport {
    pub checked: Vec<CrateLicense>,
    pub violations: Vec<LicenseViolation>,
}

impl LicenseAuditReport {
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }
}

/// Output of Phase 3 (`audit_and_pack`).
#[derive(Debug, Clone)]
pub struct AuditResult {
    pub package: opifex::sign::Package,
    pub file_count: usize,
    pub total_bytes: u64,
    pub licenses: LicenseAuditReport,
}

/// Strictly parse an SPDX license expression and return whether it can be
/// satisfied using ONLY licenses in [`PERMISSIVE_ALLOWLIST`].
///
/// Returns `Err` if the expression is empty, exceeds [`MAX_SPDX_BYTES`],
/// contains control/illegal characters, exceeds [`MAX_SPDX_DEPTH`], or is
/// syntactically malformed. Returns `Ok(true)` if satisfiable by the permissive
/// allowlist, or `Ok(false)` if syntactically valid but not permissively
/// satisfiable (e.g. `GPL-3.0`, `MIT AND GPL-3.0`, `MPL-2.0`).
///
/// Grammar & precedence (per SPDX specification and `scripts/licence-audit.py`):
/// - Legacy `/` is normalized to ` OR `.
/// - `WITH` binds tightest (`A WITH X` must match an exact allowlisted entry).
/// - `AND` binds tighter than `OR`: `A AND B` requires BOTH sides to pass.
/// - `OR` requires AT LEAST ONE side to pass.
pub fn validate_spdx_syntax(expr: &str) -> Result<bool, String> {
    if expr.is_empty() || expr.len() > MAX_SPDX_BYTES {
        return Err(format!("SPDX expression length must be 1..={MAX_SPDX_BYTES}"));
    }
    if expr.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("SPDX expression contains control characters".into());
    }
    let tokens = tokenize_spdx(expr)?;
    if tokens.is_empty() {
        return Err("empty SPDX expression".into());
    }
    let mut parser = SpdxParser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let permissive = parser.parse_or()?;
    if parser.pos != parser.tokens.len() {
        return Err(format!(
            "unexpected trailing SPDX token {:?}",
            parser
                .tokens
                .get(parser.pos)
                .map(String::as_str)
                .unwrap_or("")
        ));
    }
    Ok(permissive)
}

/// Validate that `expr` is both syntactically valid SPDX AND satisfiable using
/// ONLY licenses in [`PERMISSIVE_ALLOWLIST`].
pub fn validate_permissive_spdx(expr: &str) -> Result<(), String> {
    if validate_spdx_syntax(expr)? {
        Ok(())
    } else {
        Err(format!(
            "SPDX expression {:?} cannot be satisfied by Atrium's permissive allowlist",
            expr
        ))
    }
}

fn tokenize_spdx(expr: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in expr.chars() {
        if ch.is_ascii_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else if ch == '(' || ch == ')' {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            out.push(ch.to_string());
        } else if ch == '/' {
            // Legacy Cargo/SPDX separator meaning OR.
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            out.push("OR".into());
        } else if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '+' | '_') {
            cur.push(ch);
        } else {
            return Err(format!("invalid character {:?} in SPDX expression", ch));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

struct SpdxParser<'a> {
    tokens: &'a [String],
    pos: usize,
    depth: usize,
}

impl<'a> SpdxParser<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.tokens.get(self.pos).map(String::as_str)
    }

    fn parse_or(&mut self) -> Result<bool, String> {
        let mut lhs = self.parse_and()?;
        while self.peek() == Some("OR") {
            self.pos += 1;
            let rhs = self.parse_and()?;
            lhs = lhs || rhs;
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<bool, String> {
        let mut lhs = self.parse_atom()?;
        while self.peek() == Some("AND") {
            self.pos += 1;
            let rhs = self.parse_atom()?;
            lhs = lhs && rhs;
        }
        Ok(lhs)
    }

    fn parse_atom(&mut self) -> Result<bool, String> {
        match self.peek() {
            Some("(") => {
                self.depth += 1;
                if self.depth > MAX_SPDX_DEPTH {
                    return Err("SPDX expression exceeds maximum nesting depth".into());
                }
                self.pos += 1;
                let v = self.parse_or()?;
                if self.peek() != Some(")") {
                    return Err("unclosed `(` in SPDX expression".into());
                }
                self.pos += 1;
                self.depth -= 1;
                Ok(v)
            }
            Some(tok) if matches!(tok, "AND" | "OR" | "WITH" | ")") => {
                Err(format!("unexpected SPDX operator {:?}", tok))
            }
            Some(id) => {
                self.pos += 1;
                if self.peek() == Some("WITH") {
                    self.pos += 1;
                    let Some(exc) = self.peek() else {
                        return Err("expected exception identifier after `WITH`".into());
                    };
                    if matches!(exc, "(" | ")" | "AND" | "OR" | "WITH") {
                        return Err(format!("invalid SPDX exception {:?}", exc));
                    }
                    self.pos += 1;
                    let combined = format!("{id} WITH {exc}");
                    Ok(PERMISSIVE_ALLOWLIST.contains(&combined.as_str()))
                } else {
                    Ok(PERMISSIVE_ALLOWLIST.contains(&id))
                }
            }
            None => Err("unexpected end of SPDX expression".into()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct CargoLock {
    #[serde(default, rename = "package")]
    packages: Vec<CargoLockPackage>,
}

#[derive(Debug, Deserialize)]
struct CargoLockPackage {
    name: String,
    version: String,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CrateCargoToml {
    #[serde(default)]
    package: Option<CratePackageMeta>,
    #[serde(default)]
    workspace: Option<WorkspaceMeta>,
}

#[derive(Debug, Deserialize)]
struct WorkspaceMeta {
    #[serde(default)]
    package: Option<WorkspacePackageMeta>,
}

#[derive(Debug, Deserialize)]
struct WorkspacePackageMeta {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    license: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CratePackageMeta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    version: Option<toml::Value>,
    #[serde(default)]
    license: Option<toml::Value>,
}

/// Audit all local (root + workspace/path) and transitive (vendored) crate
/// licenses from `Cargo.lock` + `crate_dir` + `vendor_dir`.
///
/// Anti-spoofing invariants:
/// - Indexes ALL direct subdirectories under `vendor_dir` by the exact parsed
///   `(package.name, package.version)` inside each vendored `Cargo.toml`, never
///   trusting directory names, and rejecting duplicate `(name, version)` entries
///   or symlinked vendor dirs/manifests.
/// - Scans `crate_dir` recursively (`O_NOFOLLOW`, bounded) for local `Cargo.toml`
///   manifests so every `source == None` lockfile entry (root crate, workspace
///   members, local `path = "..."` deps) is matched by `(name, version)` and
///   audited.
/// Audit all local (root + workspace/path) and transitive (vendored) crate
/// licenses from `Cargo.lock` + `crate_dir` + `vendor_dir`.
pub fn audit_cargo_licenses(
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    enforce_permissive_license: bool,
) -> Result<LicenseAuditReport, String> {
    audit_cargo_licenses_in_tree(crate_dir, crate_dir, vendor_dir, enforce_permissive_license)
}

/// Parse `Cargo.lock` via `read_regular_nofollow` and return `(name, version, source)` tuples.
pub(crate) fn parse_cargo_lock_packages(
    lock_path: &Path,
) -> Result<Vec<(String, String, Option<String>)>, String> {
    let lock_bytes = opifex::content::read_regular_nofollow(lock_path, MAX_LOCKFILE_BYTES)?;
    let lock_text = std::str::from_utf8(&lock_bytes)
        .map_err(|_| format!("{}: not valid UTF-8", lock_path.display()))?;
    let lock: CargoLock = toml::from_str(lock_text)
        .map_err(|e| format!("{}: parse error: {e}", lock_path.display()))?;
    Ok(lock
        .packages
        .into_iter()
        .map(|p| (p.name, p.version, p.source))
        .collect())
}

/// Audit all local and transitive crate licenses, reading `Cargo.lock` from
/// `crate_dir` while walking all of `src_dir` (`O_NOFOLLOW`, bounded) for local
/// workspace/path-dependency `Cargo.toml` manifests (supporting monorepo
/// `[source].subdir` crates referencing sibling `path = "../..."` crates).
pub fn audit_cargo_licenses_in_tree(
    src_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    enforce_permissive_license: bool,
) -> Result<LicenseAuditReport, String> {
    audit_cargo_licenses_lockfiles(
        src_dir,
        &[crate_dir.join("Cargo.lock")],
        vendor_dir,
        enforce_permissive_license,
    )
}

/// Audit all local and transitive crate licenses for a [`Recipe`], covering
/// the primary `crate_dir/Cargo.lock` AND EVERY `[[build.extra_crates]]`
/// `Cargo.lock` (failing closed if ANY crate in primary or extra crates has a
/// disallowed, missing, or malformed license).
pub fn audit_cargo_licenses_for_recipe(
    recipe: &Recipe,
    src_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    enforce_permissive_license: bool,
) -> Result<LicenseAuditReport, String> {
    let mut lock_paths = vec![crate_dir.join("Cargo.lock")];
    for extra in &recipe.build.extra_crates {
        let extra_dir = crate::fetch::resolve_safe_subdir(src_dir, &extra.subdir)?;
        let lp = extra_dir.join("Cargo.lock");
        if !lock_paths.contains(&lp) {
            lock_paths.push(lp);
        }
    }
    audit_cargo_licenses_lockfiles(src_dir, &lock_paths, vendor_dir, enforce_permissive_license)
}

fn audit_cargo_licenses_lockfiles(
    src_dir: &Path,
    lock_paths: &[std::path::PathBuf],
    vendor_dir: Option<&Path>,
    enforce_permissive_license: bool,
) -> Result<LicenseAuditReport, String> {
    let mut all_packages: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen_pkgs: BTreeSet<(String, String, Option<String>)> = BTreeSet::new();
    for lp in lock_paths {
        for pkg in parse_cargo_lock_packages(lp)? {
            if seen_pkgs.insert(pkg.clone()) {
                all_packages.push(pkg);
            }
        }
    }

    let mut report = LicenseAuditReport::default();

    // 1. Index all local Cargo.toml manifests under src_dir (inheriting
    //    [workspace.package] per directory for nested workspaces and sibling path deps).
    let local_index = index_local_manifests(src_dir)?;

    // 2. Index all vendored Cargo.toml manifests under vendor_dir by exact
    //    parsed `(package.name, package.version)` (never trusting dir names).
    let vendor_index = match vendor_dir {
        Some(vdir) => Some(index_vendor_manifests(vdir)?),
        None => None,
    };

    // 3. Audit every package across all lockfiles.
    for (name, version, source) in &all_packages {
        if !is_safe_crate_component(name) || !is_safe_crate_component(version) {
            report.violations.push(LicenseViolation {
                name: name.clone(),
                version: version.clone(),
                reason: "unsafe crate name or version in Cargo.lock".into(),
            });
            continue;
        }
        let key = (name.clone(), version.clone());

        match source.as_deref() {
            None => {
                // Local root crate, workspace member, or sibling path dependency.
                match local_index.get(&key) {
                    Some(lic) => {
                        check_crate_license_str(&mut report, name, version, lic.as_deref());
                    }
                    None => {
                        report.violations.push(LicenseViolation {
                            name: name.clone(),
                            version: version.clone(),
                            reason: format!(
                                "local Cargo.lock package {name} {version} has no matching Cargo.toml under source tree"
                            ),
                        });
                    }
                }
            }
            Some(src)
                if src.starts_with("registry+")
                    || src.starts_with("sparse+")
                    || src.starts_with("git+") =>
            {
                let Some(vidx) = &vendor_index else {
                    report.violations.push(LicenseViolation {
                        name: name.clone(),
                        version: version.clone(),
                        reason:
                            "third-party crate in Cargo.lock but no vendor directory was provided"
                                .into(),
                    });
                    continue;
                };
                match vidx.get(&key) {
                    Some(lic) => {
                        check_crate_license_str(&mut report, name, version, lic.as_deref());
                    }
                    None => {
                        report.violations.push(LicenseViolation {
                            name: name.clone(),
                            version: version.clone(),
                            reason: format!(
                                "missing vendored Cargo.toml declaring {name} {version}"
                            ),
                        });
                    }
                }
            }
            Some(other) => {
                report.violations.push(LicenseViolation {
                    name: name.clone(),
                    version: version.clone(),
                    reason: format!("unsupported/unknown Cargo.lock source scheme {:?}", other),
                });
            }
        }
    }

    if enforce_permissive_license && !report.violations.is_empty() {
        let summary: Vec<String> = report
            .violations
            .iter()
            .map(|v| format!("{} {}: {}", v.name, v.version, v.reason))
            .collect();
        return Err(format!(
            "license audit failed ({} violation(s)):\n  {}",
            report.violations.len(),
            summary.join("\n  ")
        ));
    }

    Ok(report)
}

fn is_safe_crate_component(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
}

pub(crate) fn index_vendor_manifests(
    vendor_dir: &Path,
) -> Result<BTreeMap<(String, String), Option<String>>, String> {
    let root_meta = fs::symlink_metadata(vendor_dir)
        .map_err(|e| format!("{}: {e}", vendor_dir.display()))?;
    if !root_meta.file_type().is_dir() {
        return Err(format!(
            "{}: vendor directory must be a real directory (not a symlink)",
            vendor_dir.display()
        ));
    }

    let mut names = Vec::new();
    for entry in fs::read_dir(vendor_dir).map_err(|e| format!("{}: {e}", vendor_dir.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", vendor_dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: non-UTF-8 entry {:?}", vendor_dir.display(), n))?;
        names.push(name);
        if names.len() > MAX_VENDOR_CRATES {
            return Err(format!(
                "vendor directory exceeds maximum of {MAX_VENDOR_CRATES} entries"
            ));
        }
    }
    names.sort();

    let mut index: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
    for name in names {
        let sub = vendor_dir.join(&name);
        let meta = fs::symlink_metadata(&sub).map_err(|e| format!("{}: {e}", sub.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{}: symlinked entry in vendor directory refused",
                sub.display()
            ));
        }
        if !meta.file_type().is_dir() {
            continue;
        }
        let manifest_path = sub.join("Cargo.toml");
        let bytes = opifex::content::read_regular_nofollow(&manifest_path, MAX_CARGO_TOML_BYTES)
            .map_err(|e| format!("vendored crate {name:?}: {e}"))?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| format!("{}: not valid UTF-8", manifest_path.display()))?;
        let parsed: CrateCargoToml = toml::from_str(text)
            .map_err(|e| format!("{}: parse error: {e}", manifest_path.display()))?;
        let pkg = parsed.package.ok_or_else(|| {
            format!(
                "{}: vendored Cargo.toml missing [package] section",
                manifest_path.display()
            )
        })?;
        let pkg_name = pkg.name.ok_or_else(|| {
            format!(
                "{}: vendored Cargo.toml missing [package].name",
                manifest_path.display()
            )
        })?;
        let pkg_version = pkg
            .version
            .and_then(|v| v.as_str().map(str::to_string))
            .ok_or_else(|| {
                format!(
                    "{}: vendored Cargo.toml missing string [package].version",
                    manifest_path.display()
                )
            })?;
        let lic = pkg.license.and_then(|v| v.as_str().map(str::to_string));
        if index.insert((pkg_name.clone(), pkg_version.clone()), lic).is_some() {
            return Err(format!(
                "vendor directory contains duplicate crate declarations for {} {} (decoy/spoofing refused)",
                pkg_name, pkg_version
            ));
        }
    }
    Ok(index)
}

fn index_local_manifests(
    src_dir: &Path,
) -> Result<BTreeMap<(String, String), Option<String>>, String> {
    let src_meta = fs::symlink_metadata(src_dir)
        .map_err(|e| format!("{}: {e}", src_dir.display()))?;
    if !src_meta.file_type().is_dir() {
        return Err(format!(
            "{}: source tree root must be a real directory (not a symlink)",
            src_dir.display()
        ));
    }

    let mut index: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
    let mut visited = 0usize;
    walk_local_manifests(src_dir, src_dir, 0, None, None, &mut visited, &mut index)?;
    Ok(index)
}

fn walk_local_manifests(
    root: &Path,
    dir: &Path,
    depth: usize,
    ws_version: Option<&str>,
    ws_license: Option<&str>,
    visited: &mut usize,
    index: &mut BTreeMap<(String, String), Option<String>>,
) -> Result<(), String> {
    if depth > MAX_AUDIT_DEPTH {
        return Err(format!(
            "source tree depth exceeds maximum of {MAX_AUDIT_DEPTH} during license audit"
        ));
    }

    // Inherit [workspace.package] from this directory's Cargo.toml (if any)
    // before visiting child directories so intermediate nested workspaces apply
    // cleanly to their descendants.
    let mut cur_ws_version: Option<String> = ws_version.map(str::to_string);
    let mut cur_ws_license: Option<String> = ws_license.map(str::to_string);
    let here_toml = dir.join("Cargo.toml");
    if let Ok(meta) = fs::symlink_metadata(&here_toml) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{}: symlink refused during source tree license audit",
                here_toml.display()
            ));
        }
        if meta.file_type().is_file() {
            let bytes = opifex::content::read_regular_nofollow(&here_toml, MAX_CARGO_TOML_BYTES)?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| format!("{}: not valid UTF-8", here_toml.display()))?;
            let parsed: CrateCargoToml = toml::from_str(text)
                .map_err(|e| format!("{}: parse error: {e}", here_toml.display()))?;
            if let Some(ws_pkg) = parsed.workspace.and_then(|w| w.package) {
                if ws_pkg.version.is_some() {
                    cur_ws_version = ws_pkg.version;
                }
                if ws_pkg.license.is_some() {
                    cur_ws_license = ws_pkg.license;
                }
            }
            if let Some(pkg) = parsed.package {
                if let Some(pkg_name) = pkg.name {
                    if let Some(pkg_version) =
                        resolve_workspace_str(pkg.version.as_ref(), cur_ws_version.as_deref())
                    {
                        let pkg_license =
                            resolve_workspace_str(pkg.license.as_ref(), cur_ws_license.as_deref());
                        if index
                            .insert((pkg_name.clone(), pkg_version.clone()), pkg_license)
                            .is_some()
                        {
                            return Err(format!(
                                "source tree contains duplicate local Cargo.toml declarations for {} {}",
                                pkg_name, pkg_version
                            ));
                        }
                    }
                }
            }
        }
    }

    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: non-UTF-8 name {:?}", dir.display(), n))?;
        names.push(name);
    }
    names.sort();

    for name in names {
        *visited = visited
            .checked_add(1)
            .ok_or_else(|| "source walk entry count overflow".to_string())?;
        if *visited > MAX_AUDIT_ENTRIES {
            return Err(format!(
                "source tree exceeds {MAX_AUDIT_ENTRIES} entries during license audit"
            ));
        }
        let path = dir.join(&name);
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{}: symlink refused during source tree license audit",
                path.display()
            ));
        }
        if meta.file_type().is_dir() {
            if matches!(name.as_str(), "target" | ".cargo" | ".git")
                || (dir == root && name == "vendor")
            {
                continue;
            }
            walk_local_manifests(
                root,
                &path,
                depth + 1,
                cur_ws_version.as_deref(),
                cur_ws_license.as_deref(),
                visited,
                index,
            )?;
        }
    }
    Ok(())
}

fn resolve_workspace_str(val: Option<&toml::Value>, ws_default: Option<&str>) -> Option<String> {
    match val {
        Some(toml::Value::String(s)) => Some(s.clone()),
        Some(toml::Value::Table(t))
            if t.get("workspace").and_then(toml::Value::as_bool) == Some(true) =>
        {
            ws_default.map(str::to_string)
        }
        _ => None,
    }
}

fn check_crate_license_str(
    report: &mut LicenseAuditReport,
    name: &str,
    version: &str,
    lic: Option<&str>,
) {
    match lic {
        Some(expr) => match validate_permissive_spdx(expr) {
            Ok(()) => report.checked.push(CrateLicense {
                name: name.into(),
                version: version.into(),
                license: Some(expr.into()),
                permissive: true,
            }),
            Err(reason) => {
                report.checked.push(CrateLicense {
                    name: name.into(),
                    version: version.into(),
                    license: Some(expr.into()),
                    permissive: false,
                });
                report.violations.push(LicenseViolation {
                    name: name.into(),
                    version: version.into(),
                    reason,
                });
            }
        },
        None => {
            report.checked.push(CrateLicense {
                name: name.into(),
                version: version.into(),
                license: None,
                permissive: false,
            });
            report.violations.push(LicenseViolation {
                name: name.into(),
                version: version.into(),
                reason: "missing string SPDX `license` field in Cargo.toml".into(),
            });
        }
    }
}

/// ELF64 `e_type` for relocatable object file (`ET_REL`).
pub const ELF_TYPE_REL: u16 = 1;
/// ELF64 `e_type` for non-PIE executable (`ET_EXEC`).
pub const ELF_TYPE_EXEC: u16 = 2;
/// ELF64 `e_type` for PIE executable or shared object (`ET_DYN`).
pub const ELF_TYPE_DYN: u16 = 3;
/// ELF64 `e_machine` for x86-64 / `amd64` (`EM_X86_64`).
pub const ELF_MACHINE_X86_64: u16 = 62;
/// ELF64 `e_machine` for AArch64 / `aarch64` (`EM_AARCH64`).
pub const ELF_MACHINE_AARCH64: u16 = 183;
/// Maximum archive members accepted by [`audit_ar_archive`].
const MAX_AR_MEMBERS: usize = 65_536;

/// Parsed summary of a little-endian ELF64 object (bounds-checked, zero external deps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfInfo {
    pub e_type: u16,
    pub e_machine: u16,
    pub load_count: usize,
    pub has_interp: bool,
    pub has_dynamic: bool,
    pub has_gnu_stack: bool,
    pub stack_executable: bool,
    pub has_symtab: bool,
    pub soname: Option<String>,
    pub runpath: Option<String>,
    pub needed: Vec<String>,
}

impl ElfInfo {
    /// Map `e_machine` to Atrium's canonical architecture token (`"amd64"` / `"aarch64"`).
    pub fn machine_arch(&self) -> Option<&'static str> {
        match self.e_machine {
            ELF_MACHINE_X86_64 => Some("amd64"),
            ELF_MACHINE_AARCH64 => Some("aarch64"),
            _ => None,
        }
    }
}

fn elf_rd_u16(b: &[u8], off: usize) -> Option<u16> {
    let slice = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes(slice.try_into().ok()?))
}

fn elf_rd_u32(b: &[u8], off: usize) -> Option<u32> {
    let slice = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn elf_rd_u64(b: &[u8], off: usize) -> Option<u64> {
    let slice = b.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

/// Strictly parse an ELF64 little-endian binary, shared object, or relocatable
/// object without panics or unchecked indexing on untrusted bytes.
///
/// Fails closed on:
/// - Duplicate `PT_DYNAMIC`, `PT_GNU_STACK`, `DT_STRTAB`, `DT_STRSZ`, `DT_SONAME`,
///   or `DT_RUNPATH` entries.
/// - Overlapping `PT_LOAD` virtual-address ranges or segments extending past EOF.
/// - Extended section header counts (`SHN_XINDEX`: `e_shoff != 0 && e_shnum == 0`,
///   or `e_shnum >= 0xff00`).
/// - Forbidden dynamic loader hijacking tags (`DT_RPATH`, `DT_AUXILIARY`,
///   `DT_FILTER`, `DT_AUDIT`, `DT_DEPAUDIT`).
/// - Dynamic strings missing `DT_STRSZ` or crossing outside a single `PT_LOAD`
///   segment's file-backed `DT_STRTAB..DT_STRTAB+DT_STRSZ` slice.
pub fn parse_elf64_le(bytes: &[u8], label: &str) -> Result<ElfInfo, String> {
    let bad = |msg: &str| format!("{label}: {msg}");
    if bytes.len() < 4 || bytes.get(0..4) != Some(b"\x7fELF") {
        return Err(bad("missing ELF magic (\\x7fELF)"));
    }
    if bytes.len() < 64 {
        return Err(format!(
            "{label}: truncated ELF64 header ({} < 64 bytes)",
            bytes.len()
        ));
    }
    if bytes.get(4) != Some(&2) || bytes.get(5) != Some(&1) {
        return Err(bad("expected ELF64 little-endian object"));
    }

    let e_type = elf_rd_u16(bytes, 16).ok_or_else(|| bad("bad e_type"))?;
    let e_machine = elf_rd_u16(bytes, 18).ok_or_else(|| bad("bad e_machine"))?;
    let e_phoff = usize::try_from(elf_rd_u64(bytes, 32).ok_or_else(|| bad("bad e_phoff"))?)
        .map_err(|_| bad("e_phoff overflow"))?;
    let e_shoff = usize::try_from(elf_rd_u64(bytes, 40).ok_or_else(|| bad("bad e_shoff"))?)
        .map_err(|_| bad("e_shoff overflow"))?;
    let e_phentsize = usize::from(elf_rd_u16(bytes, 54).ok_or_else(|| bad("bad e_phentsize"))?);
    let e_phnum = usize::from(elf_rd_u16(bytes, 56).ok_or_else(|| bad("bad e_phnum"))?);
    let e_shentsize = usize::from(elf_rd_u16(bytes, 58).ok_or_else(|| bad("bad e_shentsize"))?);
    let e_shnum = usize::from(elf_rd_u16(bytes, 60).ok_or_else(|| bad("bad e_shnum"))?);

    // `(p_vaddr, p_filesz, p_memsz, p_offset)` for every PT_LOAD segment.
    let mut loads: Vec<(u64, u64, u64, u64)> = Vec::new();
    let mut dynamic: Option<(usize, usize)> = None;
    let mut has_interp = false;
    let mut has_gnu_stack = false;
    let mut stack_executable = false;

    if e_phnum > 0 {
        if e_phentsize < 56 || e_phnum > 4096 {
            return Err(bad("invalid ELF program header table"));
        }
        let ph_table_len = e_phnum
            .checked_mul(e_phentsize)
            .ok_or_else(|| bad("program header table size overflow"))?;
        let ph_end = e_phoff
            .checked_add(ph_table_len)
            .ok_or_else(|| bad("program header table offset overflow"))?;
        let ph_bytes = bytes
            .get(e_phoff..ph_end)
            .ok_or_else(|| bad("program header table extends beyond file"))?;

        for ph in ph_bytes.chunks_exact(e_phentsize) {
            let p_type = elf_rd_u32(ph, 0).ok_or_else(|| bad("truncated p_type"))?;
            let p_flags = elf_rd_u32(ph, 4).ok_or_else(|| bad("truncated p_flags"))?;
            let p_offset = elf_rd_u64(ph, 8).ok_or_else(|| bad("truncated p_offset"))?;
            let p_vaddr = elf_rd_u64(ph, 16).ok_or_else(|| bad("truncated p_vaddr"))?;
            let p_filesz = elf_rd_u64(ph, 32).ok_or_else(|| bad("truncated p_filesz"))?;
            let p_memsz = elf_rd_u64(ph, 40).ok_or_else(|| bad("truncated p_memsz"))?;

            match p_type {
                1 => {
                    // PT_LOAD
                    if p_filesz > p_memsz {
                        return Err(bad("PT_LOAD segment has p_filesz > p_memsz"));
                    }
                    if p_offset
                        .checked_add(p_filesz)
                        .is_none_or(|end| end > bytes.len() as u64)
                    {
                        return Err(bad("PT_LOAD segment extends beyond file"));
                    }
                    let v_end = p_vaddr
                        .checked_add(p_memsz)
                        .ok_or_else(|| bad("PT_LOAD virtual address range overflow"))?;
                    if p_memsz > 0 {
                        for &(prev_vaddr, _, prev_memsz, _) in &loads {
                            if prev_memsz == 0 {
                                continue;
                            }
                            let prev_end = prev_vaddr
                                .checked_add(prev_memsz)
                                .ok_or_else(|| bad("PT_LOAD virtual address range overflow"))?;
                            if v_end > prev_vaddr && prev_end > p_vaddr {
                                return Err(bad("overlapping PT_LOAD virtual address ranges"));
                            }
                        }
                    }
                    loads.push((p_vaddr, p_filesz, p_memsz, p_offset));
                }
                2 => {
                    // PT_DYNAMIC
                    if dynamic.is_some() {
                        return Err(bad("duplicate PT_DYNAMIC program header"));
                    }
                    if p_offset
                        .checked_add(p_filesz)
                        .is_none_or(|end| end > bytes.len() as u64)
                    {
                        return Err(bad("PT_DYNAMIC segment extends beyond file"));
                    }
                    let off = usize::try_from(p_offset).map_err(|_| bad("PT_DYNAMIC offset"))?;
                    let sz = usize::try_from(p_filesz).map_err(|_| bad("PT_DYNAMIC size"))?;
                    dynamic = Some((off, sz));
                }
                3 => {
                    // PT_INTERP
                    has_interp = true;
                }
                0x6474_e551 => {
                    // PT_GNU_STACK
                    if has_gnu_stack {
                        return Err(bad("duplicate PT_GNU_STACK program header"));
                    }
                    has_gnu_stack = true;
                    if (p_flags & 1) != 0 {
                        stack_executable = true;
                    }
                }
                _ => {}
            }
        }
    }

    let mut has_symtab = false;
    if e_shoff != 0 && e_shnum == 0 {
        return Err(bad(
            "extended section header table (SHN_XINDEX: e_shoff != 0 with e_shnum == 0) is refused",
        ));
    }
    if e_shnum >= 0xff00 {
        return Err(bad("reserved/extended ELF section header count is refused"));
    }
    if e_shoff != 0 && e_shnum != 0 {
        if e_shentsize < 64 {
            return Err(bad("invalid ELF section header table"));
        }
        let sh_table_len = e_shnum
            .checked_mul(e_shentsize)
            .ok_or_else(|| bad("section header table size overflow"))?;
        let sh_end = e_shoff
            .checked_add(sh_table_len)
            .ok_or_else(|| bad("section header table offset overflow"))?;
        let sh_bytes = bytes
            .get(e_shoff..sh_end)
            .ok_or_else(|| bad("section header table extends beyond file"))?;
        for sh in sh_bytes.chunks_exact(e_shentsize) {
            let sh_type = elf_rd_u32(sh, 4).ok_or_else(|| bad("truncated sh_type"))?;
            if sh_type == 2 {
                // SHT_SYMTAB
                has_symtab = true;
            }
        }
    }

    let has_dynamic = dynamic.is_some();
    let mut soname = None;
    let mut runpath = None;
    let mut needed = Vec::new();

    if let Some((dyn_off, dyn_sz)) = dynamic {
        let dyn_end = dyn_off
            .checked_add(dyn_sz)
            .ok_or_else(|| bad("PT_DYNAMIC end overflow"))?;
        let dyn_bytes = bytes
            .get(dyn_off..dyn_end)
            .ok_or_else(|| bad("PT_DYNAMIC table out of bounds"))?;

        let mut strtab_vaddr: Option<u64> = None;
        let mut strtab_size: Option<u64> = None;
        let mut needed_offs: Vec<u64> = Vec::new();
        let mut soname_off: Option<u64> = None;
        let mut runpath_off: Option<u64> = None;
        let mut entries_seen = 0usize;

        for entry in dyn_bytes.chunks_exact(16) {
            entries_seen += 1;
            if entries_seen > 4096 {
                return Err(bad("PT_DYNAMIC exceeds 4096 entries"));
            }
            let d_tag = elf_rd_u64(entry, 0).ok_or_else(|| bad("truncated Elf64_Dyn tag"))?;
            let d_val = elf_rd_u64(entry, 8).ok_or_else(|| bad("truncated Elf64_Dyn val"))?;
            match d_tag {
                0 => break, // DT_NULL
                1 => {
                    // DT_NEEDED
                    if needed_offs.len() >= 1024 {
                        return Err(bad("too many DT_NEEDED entries"));
                    }
                    needed_offs.push(d_val);
                }
                5 => {
                    // DT_STRTAB
                    if strtab_vaddr.replace(d_val).is_some() {
                        return Err(bad("duplicate DT_STRTAB entry"));
                    }
                }
                10 => {
                    // DT_STRSZ
                    if strtab_size.replace(d_val).is_some() {
                        return Err(bad("duplicate DT_STRSZ entry"));
                    }
                }
                14 => {
                    // DT_SONAME
                    if soname_off.replace(d_val).is_some() {
                        return Err(bad("duplicate DT_SONAME entry"));
                    }
                }
                15 => {
                    // DT_RPATH
                    return Err(bad("forbidden DT_RPATH dynamic entry"));
                }
                29 => {
                    // DT_RUNPATH
                    if runpath_off.replace(d_val).is_some() {
                        return Err(bad("duplicate DT_RUNPATH entry"));
                    }
                }
                0x6fff_fefb | 0x6fff_fefc | 0x7fff_fffd | 0x7fff_ffff => {
                    // DT_DEPAUDIT, DT_AUDIT, DT_AUXILIARY, DT_FILTER
                    return Err(format!(
                        "{label}: forbidden dynamic loader tag 0x{d_tag:x}"
                    ));
                }
                _ => {}
            }
        }

        if !needed_offs.is_empty() || soname_off.is_some() || runpath_off.is_some() {
            let st_vaddr = strtab_vaddr
                .ok_or_else(|| bad("dynamic strings present without DT_STRTAB"))?;
            let st_sz = strtab_size
                .ok_or_else(|| bad("dynamic strings present without DT_STRSZ"))?;
            if st_sz == 0 {
                return Err(bad("DT_STRSZ is zero while dynamic strings are referenced"));
            }
            let st_vaddr_end = st_vaddr
                .checked_add(st_sz)
                .ok_or_else(|| bad("DT_STRTAB + DT_STRSZ overflow"))?;

            // Map the ENTIRE `[DT_STRTAB, DT_STRTAB + DT_STRSZ)` strictly inside a
            // single `PT_LOAD` segment's file-backed range so `read_cstr` can never
            // read across segment or string-table boundaries.
            let mut resolved_strtab: Option<&[u8]> = None;
            for &(vaddr, filesz, _memsz, offset) in &loads {
                let Some(seg_file_vend) = vaddr.checked_add(filesz) else {
                    continue;
                };
                if st_vaddr >= vaddr && st_vaddr_end <= seg_file_vend {
                    let delta = st_vaddr - vaddr;
                    let file_start = offset
                        .checked_add(delta)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or_else(|| bad("DT_STRTAB file offset overflow"))?;
                    let len = usize::try_from(st_sz)
                        .map_err(|_| bad("DT_STRSZ exceeds addressable memory"))?;
                    let file_end = file_start
                        .checked_add(len)
                        .ok_or_else(|| bad("DT_STRTAB file end overflow"))?;
                    let slice = bytes
                        .get(file_start..file_end)
                        .ok_or_else(|| bad("DT_STRTAB extends beyond file"))?;
                    if resolved_strtab.replace(slice).is_some() {
                        return Err(bad("DT_STRTAB matched multiple PT_LOAD segments"));
                    }
                }
            }
            let strtab_slice = resolved_strtab.ok_or_else(|| {
                bad("DT_STRTAB..DT_STRTAB+DT_STRSZ does not fit within a single PT_LOAD segment")
            })?;

            let read_cstr = |off: u64, what: &str| -> Result<String, String> {
                let start =
                    usize::try_from(off).map_err(|_| bad("dynamic string offset overflow"))?;
                let rest = strtab_slice
                    .get(start..)
                    .ok_or_else(|| format!("{label}: {what} offset out of DT_STRTAB bounds"))?;
                let end = rest
                    .iter()
                    .take(256)
                    .position(|&b| b == 0)
                    .ok_or_else(|| {
                        format!("{label}: unterminated or overlong {what} string inside DT_STRTAB")
                    })?;
                let s = std::str::from_utf8(
                    rest.get(..end)
                        .ok_or_else(|| format!("{label}: {what} slice out of bounds"))?,
                )
                .map_err(|_| format!("{label}: non-UTF-8 {what} string"))?;
                if s.is_empty() || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return Err(format!(
                        "{label}: invalid control/empty {what} string {s:?}"
                    ));
                }
                Ok(s.to_string())
            };

            if let Some(so) = soname_off {
                soname = Some(read_cstr(so, "DT_SONAME")?);
            }
            if let Some(rp) = runpath_off {
                runpath = Some(read_cstr(rp, "DT_RUNPATH")?);
            }
            for noff in needed_offs {
                needed.push(read_cstr(noff, "DT_NEEDED")?);
            }
        }
    }

    Ok(ElfInfo {
        e_type,
        e_machine,
        load_count: loads.len(),
        has_interp,
        has_dynamic,
        has_gnu_stack,
        stack_executable,
        has_symtab,
        soname,
        runpath,
        needed,
    })
}

/// Return true if `name` is an allowlisted FreeBSD or Linux base-system runtime
/// library permitted in `DT_NEEDED` of audited Atrium binaries and shared libs.
pub fn is_allowed_system_needed_lib(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 128
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || !name.bytes().all(|b| b.is_ascii_graphic())
    {
        return false;
    }
    if crate::recipe::is_forbidden_base_system_lib(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    const EXTRA_BASE_STEMS: &[&str] = &[
        "libexecinfo",
        "libelf",
        "libz",
        "libmd",
        "libpam",
        "libcrypto",
        "libssl",
        "libcasper",
        "libcap_net",
        "libcap_dns",
        "libcap_grp",
        "libcap_pwd",
        "libcap_sysctl",
        "libnv",
        "libusb",
        "libjail",
        "libbsm",
        "libgeom",
        "libcam",
        "libdevinfo",
        "libprocstat",
        "libpcap",
    ];
    for stem in EXTRA_BASE_STEMS {
        let exact = format!("{stem}.so");
        let prefixed = format!("{stem}.so.");
        if lower == exact || lower.starts_with(&prefixed) {
            return true;
        }
    }
    false
}

fn check_allowed_runpath(
    runpath: Option<&str>,
    rel: &str,
    declared_libs: &BTreeSet<String>,
) -> Result<(), String> {
    if let Some(rp) = runpath {
        if declared_libs.is_empty() || rp != "$ORIGIN/../lib" {
            return Err(format!(
                "{rel}: forbidden DT_RUNPATH {rp:?} (only \"$ORIGIN/../lib\" is permitted when [output].libs is non-empty)"
            ));
        }
    }
    Ok(())
}

/// Audit a shared library (`lib/*.so*`): must be ELF64 LE `ET_DYN` with
/// `>= 1` `PT_LOAD`, no `PT_INTERP`, non-executable `PT_GNU_STACK`, matching
/// `expected_arch` (when specified), matching `expected_soname` (when specified),
/// safe `DT_RUNPATH`, and only allowlisted base-system or declared private
/// `DT_NEEDED` libraries.
pub fn audit_shared_lib_elf(
    bytes: &[u8],
    rel: &str,
    expected_arch: Option<&str>,
    expected_soname: Option<&str>,
    declared_libs: &BTreeSet<String>,
) -> Result<ElfInfo, String> {
    let info = parse_elf64_le(bytes, rel)?;
    if info.load_count == 0 {
        return Err(format!(
            "{rel}: shared library has zero PT_LOAD segments (refused)"
        ));
    }
    if info.e_type != ELF_TYPE_DYN {
        return Err(format!(
            "{rel}: shared library must be ELF ET_DYN (got e_type={})",
            info.e_type
        ));
    }
    if info.has_interp {
        return Err(format!(
            "{rel}: shared library must not declare PT_INTERP"
        ));
    }
    if info.stack_executable {
        return Err(format!(
            "{rel}: shared library has executable PT_GNU_STACK (refused)"
        ));
    }
    check_allowed_runpath(info.runpath.as_deref(), rel, declared_libs)?;
    if let Some(arch) = expected_arch {
        if info.machine_arch() != Some(arch) {
            return Err(format!(
                "{rel}: shared library ELF arch {:?} (e_machine={}) does not match expected target arch {arch:?}",
                info.machine_arch(),
                info.e_machine
            ));
        }
    }
    if let Some(want_soname) = expected_soname {
        if info.soname.as_deref() != Some(want_soname) {
            return Err(format!(
                "{rel}: shared library DT_SONAME {:?} does not match declared [build].soname {want_soname:?}",
                info.soname
            ));
        }
    }
    for needed in &info.needed {
        if needed.contains('/') || needed.contains('\\') || needed.contains("..") {
            return Err(format!(
                "{rel}: forbidden path-bearing DT_NEEDED entry {needed:?}"
            ));
        }
        let is_declared = declared_libs.contains(&format!("lib/{needed}"))
            || expected_soname == Some(needed.as_str());
        if !is_allowed_system_needed_lib(needed) && !is_declared {
            return Err(format!(
                "{rel}: forbidden or undeclared DT_NEEDED library {needed:?}"
            ));
        }
    }
    Ok(info)
}

/// Audit a static `#![no_std]` binary (`[build].no_std_static = true`): permits
/// static `ET_EXEC` or `ET_DYN` with `>= 1` `PT_LOAD` and no `PT_INTERP`,
/// requires zero `DT_NEEDED`, no `DT_SONAME`, no `DT_RUNPATH`, non-executable
/// `PT_GNU_STACK`, matching `expected_arch`, and stripped symbol table
/// (`!has_symtab`) when `require_stripped` is true.
pub fn audit_no_std_static_elf(
    bytes: &[u8],
    rel: &str,
    expected_arch: Option<&str>,
    require_stripped: bool,
) -> Result<ElfInfo, String> {
    let info = parse_elf64_le(bytes, rel)?;
    if info.load_count == 0 {
        return Err(format!(
            "{rel}: no_std_static binary has zero PT_LOAD segments (refused)"
        ));
    }
    if info.e_type != ELF_TYPE_EXEC && info.e_type != ELF_TYPE_DYN {
        return Err(format!(
            "{rel}: no_std_static binary must be ET_EXEC or ET_DYN (got e_type={})",
            info.e_type
        ));
    }
    if info.has_interp {
        return Err(format!(
            "{rel}: no_std_static binary must not declare PT_INTERP (dynamic binary refused)"
        ));
    }
    if !info.needed.is_empty() {
        return Err(format!(
            "{rel}: no_std_static binary must have zero DT_NEEDED dependencies (got {:?})",
            info.needed
        ));
    }
    if info.soname.is_some() {
        return Err(format!(
            "{rel}: no_std_static binary must not declare DT_SONAME"
        ));
    }
    if info.runpath.is_some() {
        return Err(format!(
            "{rel}: no_std_static binary must not declare DT_RUNPATH"
        ));
    }
    if !info.has_gnu_stack {
        return Err(format!(
            "{rel}: no_std_static binary missing non-executable PT_GNU_STACK header"
        ));
    }
    if info.stack_executable {
        return Err(format!(
            "{rel}: no_std_static binary has executable PT_GNU_STACK (refused)"
        ));
    }
    if let Some(arch) = expected_arch {
        if info.machine_arch() != Some(arch) {
            return Err(format!(
                "{rel}: no_std_static binary ELF arch {:?} (e_machine={}) does not match expected target arch {arch:?}",
                info.machine_arch(),
                info.e_machine
            ));
        }
    }
    if require_stripped && info.has_symtab {
        return Err(format!(
            "{rel}: no_std_static binary is not stripped (unexpected SHT_SYMTAB while [output].strip = true)"
        ));
    }
    Ok(info)
}

/// Audit a standard (`no_std_static == false`) dynamic PIE system binary:
/// requires ELF64 LE `ET_DYN` (PIE) with `>= 1` `PT_LOAD`, no `DT_SONAME`,
/// safe `DT_RUNPATH`, non-executable `PT_GNU_STACK`, matching `expected_arch`,
/// and allowlisted base-system or declared private `DT_NEEDED`.
pub fn audit_dynamic_bin_elf(
    bytes: &[u8],
    rel: &str,
    expected_arch: Option<&str>,
    declared_libs: &BTreeSet<String>,
) -> Result<ElfInfo, String> {
    let info = parse_elf64_le(bytes, rel)?;
    if info.load_count == 0 {
        return Err(format!(
            "{rel}: system binary has zero PT_LOAD segments (refused)"
        ));
    }
    if info.e_type != ELF_TYPE_DYN {
        return Err(format!(
            "{rel}: standard system binary must be PIE (ET_DYN, got e_type={}); non-PIE binaries require [build].no_std_static = true",
            info.e_type
        ));
    }
    if info.soname.is_some() {
        return Err(format!(
            "{rel}: standard system binary must not declare DT_SONAME ({:?})",
            info.soname
        ));
    }
    if info.stack_executable {
        return Err(format!(
            "{rel}: system binary has executable PT_GNU_STACK (refused)"
        ));
    }
    check_allowed_runpath(info.runpath.as_deref(), rel, declared_libs)?;
    if let Some(arch) = expected_arch {
        if info.machine_arch() != Some(arch) {
            return Err(format!(
                "{rel}: system binary ELF arch {:?} (e_machine={}) does not match expected target arch {arch:?}",
                info.machine_arch(),
                info.e_machine
            ));
        }
    }
    for needed in &info.needed {
        if needed.contains('/') || needed.contains('\\') || needed.contains("..") {
            return Err(format!(
                "{rel}: forbidden path-bearing DT_NEEDED entry {needed:?}"
            ));
        }
        let is_declared = declared_libs.contains(&format!("lib/{needed}"));
        if !is_allowed_system_needed_lib(needed) && !is_declared {
            return Err(format!(
                "{rel}: forbidden or undeclared DT_NEEDED library {needed:?}"
            ));
        }
    }
    Ok(info)
}

/// Strictly parse and audit a POSIX/GNU/BSD `ar` static archive to exact EOF:
/// - Exact 8-byte `"!<arch>\n"` global magic.
/// - Every 60-byte member header ends with `` "`\n" ``, with valid decimal size
///   and 2-byte even alignment padding (`'\n'` when odd).
/// - Safely skips GNU symbol/string tables (`/`, `/SYM64/`, `//`) and BSD
///   `__.SYMDEF*` symbol tables (including BSD `#1/<len>` extended names).
/// - Requires `>= 1` object member, and verifies every ELF object member is
///   ELF64 LE `ET_REL` matching `expected_arch` (rejecting non-ELF members when
///   `expect_elf_members` is true).
pub fn audit_ar_archive(
    bytes: &[u8],
    rel: &str,
    expected_arch: Option<&str>,
    expect_elf_members: bool,
) -> Result<usize, String> {
    if bytes.len() < 8 || bytes.get(0..8) != Some(b"!<arch>\n") {
        return Err(format!(
            "{rel}: static library missing ar archive magic (!<arch>\\n)"
        ));
    }
    let mut pos: usize = 8;
    let mut total_members: usize = 0;
    let mut object_members: usize = 0;
    let mut elf_members: usize = 0;

    while pos < bytes.len() {
        total_members += 1;
        if total_members > MAX_AR_MEMBERS {
            return Err(format!(
                "{rel}: ar archive exceeds maximum of {MAX_AR_MEMBERS} members"
            ));
        }
        let hdr_end = pos
            .checked_add(60)
            .ok_or_else(|| format!("{rel}: ar header offset overflow"))?;
        let hdr = bytes.get(pos..hdr_end).ok_or_else(|| {
            format!(
                "{rel}: truncated ar member header at byte {pos} (remaining {} < 60)",
                bytes.len().saturating_sub(pos)
            )
        })?;
        if hdr.get(58..60) != Some(b"`\n") {
            return Err(format!(
                "{rel}: malformed ar member #{total_members} header terminator (expected `\\n)"
            ));
        }
        let raw_name = std::str::from_utf8(
            hdr.get(0..16)
                .ok_or_else(|| format!("{rel}: ar name slice error"))?,
        )
        .map_err(|_| format!("{rel}: non-UTF-8 ar member #{total_members} name"))?
        .trim_end_matches(' ');

        let raw_size = std::str::from_utf8(
            hdr.get(48..58)
                .ok_or_else(|| format!("{rel}: ar size slice error"))?,
        )
        .map_err(|_| format!("{rel}: non-UTF-8 ar member #{total_members} size"))?
        .trim();
        if raw_size.is_empty() || !raw_size.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "{rel}: invalid ar member #{total_members} size {raw_size:?}"
            ));
        }
        let member_size: usize = raw_size
            .parse::<u64>()
            .ok()
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| format!("{rel}: ar member #{total_members} size overflow"))?;

        let data_start = hdr_end;
        let data_end = data_start
            .checked_add(member_size)
            .ok_or_else(|| format!("{rel}: ar member #{total_members} end overflow"))?;
        let member_data = bytes.get(data_start..data_end).ok_or_else(|| {
            format!(
                "{rel}: ar member #{total_members} ({raw_name:?}) extends beyond EOF ({data_end} > {})",
                bytes.len()
            )
        })?;

        pos = if member_size % 2 == 1 {
            let pad = bytes.get(data_end).ok_or_else(|| {
                format!(
                    "{rel}: missing 2-byte alignment padding byte after odd-sized ar member #{total_members}"
                )
            })?;
            if *pad != b'\n' {
                return Err(format!(
                    "{rel}: invalid ar alignment pad byte 0x{pad:02x} after member #{total_members}"
                ));
            }
            data_end
                .checked_add(1)
                .ok_or_else(|| format!("{rel}: ar pad offset overflow"))?
        } else {
            data_end
        };

        // Resolve BSD `#1/<len>` extended member names safely within `member_data`.
        let (effective_name, payload) = if let Some(len_str) = raw_name.strip_prefix("#1/") {
            if len_str.is_empty() || !len_str.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!(
                    "{rel}: invalid BSD extended ar name {raw_name:?}"
                ));
            }
            let name_len: usize = len_str
                .parse::<usize>()
                .map_err(|_| format!("{rel}: BSD extended ar name length overflow"))?;
            if name_len > member_data.len() || name_len > 4096 {
                return Err(format!(
                    "{rel}: BSD extended ar name length {name_len} exceeds bounds"
                ));
            }
            let ext_bytes = member_data
                .get(..name_len)
                .ok_or_else(|| format!("{rel}: BSD extended ar name out of bounds"))?;
            let ext_name = std::str::from_utf8(ext_bytes)
                .map_err(|_| format!("{rel}: non-UTF-8 BSD extended ar member name"))?
                .trim_end_matches(['\0', ' ']);
            let body = member_data
                .get(name_len..)
                .ok_or_else(|| format!("{rel}: BSD extended ar payload out of bounds"))?;
            (ext_name, body)
        } else {
            (raw_name, member_data)
        };

        let is_metadata_member = matches!(
            effective_name,
            "/" | "/SYM64/"
                | "//"
                | "__.SYMDEF"
                | "__.SYMDEF SORTED"
                | "__.SYMDEF_64"
                | "__.SYMDEF_64 SORTED"
        );
        if is_metadata_member {
            continue;
        }

        object_members += 1;
        if payload.len() >= 4 && payload.get(0..4) == Some(b"\x7fELF") {
            let member_label = format!("{rel}[{effective_name}]");
            let info = parse_elf64_le(payload, &member_label)?;
            if info.e_type != ELF_TYPE_REL {
                return Err(format!(
                    "{member_label}: static archive ELF member must be ET_REL (got e_type={})",
                    info.e_type
                ));
            }
            if let Some(arch) = expected_arch {
                if info.machine_arch() != Some(arch) {
                    return Err(format!(
                        "{member_label}: static archive ELF member arch {:?} (e_machine={}) does not match expected target arch {arch:?}",
                        info.machine_arch(),
                        info.e_machine
                    ));
                }
            }
            elf_members += 1;
        } else if expect_elf_members {
            return Err(format!(
                "{rel}: non-ELF object member {effective_name:?} refused in static library"
            ));
        }
    }

    if object_members == 0 {
        return Err(format!("{rel}: static archive contains zero object members"));
    }
    if expect_elf_members && elf_members == 0 {
        return Err(format!(
            "{rel}: static archive contains zero ELF64 ET_REL object members"
        ));
    }
    Ok(object_members)
}

fn verify_ar_archive_nofollow(
    full: &Path,
    rel: &str,
    max_bytes: u64,
    expected_arch: Option<&str>,
    expect_elf_members: bool,
) -> Result<(), String> {
    if crate::recipe::is_forbidden_base_system_static_lib(rel) {
        return Err(format!(
            "{rel}: base system static library is refused inside package output"
        ));
    }
    let f = opifex::content::open_nofollow(full)?;
    let fmeta = f
        .metadata()
        .map_err(|e| format!("{rel}: fstat failed: {e}"))?;
    if !fmeta.is_file() {
        return Err(format!("{rel}: static library is not a regular file"));
    }
    if fmeta.mode() & 0o7000 != 0 {
        return Err(format!("{rel}: setuid/setgid/sticky static library refused"));
    }
    if fmeta.nlink() > 1 {
        return Err(format!("{rel}: hardlinked static library refused"));
    }
    drop(f);
    let bytes = opifex::content::read_regular_nofollow(full, max_bytes)?;
    let _ = audit_ar_archive(&bytes, rel, expected_arch, expect_elf_members)?;
    Ok(())
}

/// Walk a staged bundle directory via `symlink_metadata` + `O_NOFOLLOW` and
/// refuse hostile artifacts before packing.
pub fn audit_bundle_tree(
    bundle_dir: &Path,
    opts: AuditOpts,
    required_entries: &BTreeSet<String>,
) -> Result<(usize, u64), String> {
    let no_libs = BTreeSet::new();
    audit_bundle_tree_with_libs(bundle_dir, opts, required_entries, &no_libs)
}

/// Walk a staged bundle directory via `symlink_metadata` + `O_NOFOLLOW`,
/// verify every declared executable entry and private shared library (`lib/<name>`),
/// and refuse base system libraries, non-ELF `.so` files, undeclared `.so` files,
/// symlinks, hardlinks, setuid/setgid/sticky bits, and special files.
pub fn audit_bundle_tree_with_libs(
    bundle_dir: &Path,
    opts: AuditOpts,
    required_entries: &BTreeSet<String>,
    declared_libs: &BTreeSet<String>,
) -> Result<(usize, u64), String> {
    let no_static_libs = BTreeSet::new();
    let (file_count, total_bytes, _seen) = audit_bundle_tree_detailed(
        bundle_dir,
        opts,
        required_entries,
        declared_libs,
        &no_static_libs,
        true,
        None,
        None,
    )?;
    Ok((file_count, total_bytes))
}

#[allow(clippy::too_many_arguments)]
fn audit_bundle_tree_detailed(
    bundle_dir: &Path,
    opts: AuditOpts,
    required_entries: &BTreeSet<String>,
    declared_libs: &BTreeSet<String>,
    declared_static_libs: &BTreeSet<String>,
    expect_elf: bool,
    expected_arch: Option<&str>,
    expected_soname: Option<&str>,
) -> Result<(usize, u64, BTreeSet<String>), String> {
    let root_meta = fs::symlink_metadata(bundle_dir)
        .map_err(|e| format!("{}: {e}", bundle_dir.display()))?;
    if !root_meta.file_type().is_dir() {
        return Err(format!(
            "{}: bundle root must be a real directory (not a symlink)",
            bundle_dir.display()
        ));
    }

    let mut file_count = 0usize;
    let mut entry_count = 0usize;
    let mut total_bytes = 0u64;
    let mut seen_regular_files = BTreeSet::new();

    walk_audit(
        bundle_dir,
        "",
        0,
        opts,
        &mut entry_count,
        &mut file_count,
        &mut total_bytes,
        &mut seen_regular_files,
    )?;

    for req in required_entries {
        if !seen_regular_files.contains(req) {
            return Err(format!(
                "bundle output is missing declared executable entry {:?}",
                req
            ));
        }
    }

    for lib_rel in declared_libs {
        if !seen_regular_files.contains(lib_rel) {
            return Err(format!(
                "bundle output is missing declared private shared library {:?}",
                lib_rel
            ));
        }
    }

    for slib_rel in declared_static_libs {
        if !seen_regular_files.contains(slib_rel) {
            return Err(format!(
                "bundle output is missing declared static library {:?}",
                slib_rel
            ));
        }
    }

    // Audit every shared and static library in the bundle (`lib/*`, `usr/lib/*`, or `*.so*`).
    for rel in &seen_regular_files {
        if declared_static_libs.contains(rel) {
            verify_ar_archive_nofollow(
                &bundle_dir.join(rel),
                rel,
                opts.max_output_bytes,
                expected_arch,
                expect_elf,
            )?;
            continue;
        }
        if (rel.starts_with("lib/") || rel.starts_with("usr/lib/")) && rel.ends_with(".a") {
            return Err(format!(
                "{rel}: undeclared static library is refused (declare static libs in [output].static_libs)"
            ));
        }
        let is_lib_path = rel.starts_with("lib/")
            || rel.starts_with("usr/lib/")
            || rel.ends_with(".so")
            || rel.contains(".so.");
        if !is_lib_path {
            continue;
        }
        if crate::recipe::is_forbidden_base_system_lib(rel) {
            return Err(format!(
                "{rel}: base system shared library is refused inside app bundle"
            ));
        }
        if !declared_libs.contains(rel) {
            return Err(format!(
                "{rel}: undeclared shared library is refused (declare private libs in [output].libs)"
            ));
        }
        let full = bundle_dir.join(rel);
        let f = opifex::content::open_nofollow(&full)?;
        let fmeta = f
            .metadata()
            .map_err(|e| format!("{rel}: fstat failed: {e}"))?;
        if !fmeta.is_file() {
            return Err(format!("{rel}: shared library is not a regular file"));
        }
        if fmeta.mode() & 0o7000 != 0 {
            return Err(format!("{rel}: setuid/setgid/sticky shared library refused"));
        }
        if fmeta.nlink() > 1 {
            return Err(format!("{rel}: hardlinked shared library refused"));
        }
        drop(f);
        if expect_elf {
            let bytes = opifex::content::read_regular_nofollow(&full, opts.max_output_bytes)?;
            let _ = audit_shared_lib_elf(
                &bytes,
                rel,
                expected_arch,
                expected_soname,
                declared_libs,
            )?;
        }
    }

    Ok((file_count, total_bytes, seen_regular_files))
}

#[allow(clippy::too_many_arguments)]
fn walk_audit(
    root: &Path,
    rel: &str,
    depth: usize,
    opts: AuditOpts,
    entry_count: &mut usize,
    file_count: &mut usize,
    total_bytes: &mut u64,
    seen_regular_files: &mut BTreeSet<String>,
) -> Result<(), String> {
    if depth > MAX_AUDIT_DEPTH {
        return Err(format!(
            "bundle directory depth exceeds maximum of {MAX_AUDIT_DEPTH}"
        ));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: non-UTF-8 filename {:?}", dir.display(), n))?;
        names.push(name);
    }
    names.sort();

    for name in names {
        *entry_count = entry_count
            .checked_add(1)
            .ok_or_else(|| "bundle entry count overflow".to_string())?;
        if *entry_count > MAX_AUDIT_ENTRIES {
            return Err(format!(
                "bundle entry count exceeds maximum of {MAX_AUDIT_ENTRIES}"
            ));
        }

        let rel_path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(format!("bundle contains unsafe path {:?}", rel_path));
        }
        if rel.is_empty() && (name == opifex::content::SIG || name == SYSTEM_MANIFEST_SIG) {
            return Err(format!(
                "bundle output contains pre-existing {name} (builds must never sign)"
            ));
        }
        if rel.is_empty()
            && (name == opifex::content::CONTENT_INDEX || name == opifex::inventory::FILE)
        {
            return Err(format!(
                "bundle output contains pre-existing {name} (generated only by Phase 3 pack)"
            ));
        }
        if rel_path == opifex::revision::MARKER {
            return Err(format!(
                "bundle output contains reserved marker {:?}",
                opifex::revision::MARKER
            ));
        }

        let full = root.join(&rel_path);
        let meta =
            fs::symlink_metadata(&full).map_err(|e| format!("{}: {e}", full.display()))?;
        let ft = meta.file_type();
        let mode = meta.mode() & 0o7777;

        if ft.is_symlink() {
            let target = fs::read_link(&full)
                .map_err(|e| format!("{rel_path}: readlink failed: {e}"))?;
            let target_str = target
                .to_str()
                .ok_or_else(|| format!("{rel_path}: non-UTF-8 symlink target"))?;
            if rel.is_empty() && opifex::content::TOP.contains(&name.as_str()) {
                return Err(format!(
                    "{rel_path}: symlinked top-level bundle file refused"
                ));
            }
            if !opifex::content::link_stays_inside(&rel_path, target_str) {
                return Err(format!(
                    "{rel_path} -> {target_str}: symlink escapes bundle root"
                ));
            }
            if !opts.allow_in_tree_symlinks {
                return Err(format!(
                    "{rel_path} -> {target_str}: symlinks are refused in audited bundle output"
                ));
            }
            continue;
        }

        if mode & 0o7000 != 0 {
            return Err(format!(
                "{rel_path}: setuid/setgid/sticky mode bits ({mode:04o}) refused"
            ));
        }

        if ft.is_dir() {
            walk_audit(
                root,
                &rel_path,
                depth + 1,
                opts,
                entry_count,
                file_count,
                total_bytes,
                seen_regular_files,
            )?;
        } else if ft.is_file() {
            if meta.nlink() > 1 {
                return Err(format!(
                    "{rel_path}: hardlink (nlink={}) refused in bundle output",
                    meta.nlink()
                ));
            }
            let opened = opifex::content::open_nofollow(&full)?;
            let fmeta = opened
                .metadata()
                .map_err(|e| format!("{rel_path}: fstat failed: {e}"))?;
            if !fmeta.is_file() {
                return Err(format!("{rel_path}: not a regular file"));
            }
            let size = fmeta.len();
            *total_bytes = total_bytes
                .checked_add(size)
                .ok_or_else(|| "bundle total size overflow".to_string())?;
            if *total_bytes > opts.max_output_bytes {
                return Err(format!(
                    "bundle output exceeds max_output_bytes limit ({} > {})",
                    *total_bytes, opts.max_output_bytes
                ));
            }
            *file_count += 1;
            seen_regular_files.insert(rel_path);
        } else {
            return Err(format!(
                "{rel_path}: special file (FIFO, socket, or device) refused in bundle output"
            ));
        }
    }
    Ok(())
}

/// Phase 3 entry point: audit staged output bundle, validate `atrium.toml`,
/// audit recipe & Cargo dependency licenses, run unsigned `opifex::app::pack`,
/// and return the 4-field `opifex::sign::Package`.
pub fn audit_and_pack(
    recipe: &Recipe,
    bundle_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    opts: AuditOpts,
) -> Result<AuditResult, String> {
    audit_and_pack_in_tree(recipe, bundle_dir, crate_dir, crate_dir, vendor_dir, opts, true)
}

/// Phase 3 entry point supporting monorepo `[source].subdir` trees (walks all
/// of `src_dir` for local workspace/path-dep `Cargo.toml` manifests while
/// reading `Cargo.lock` from `crate_dir` and any `[[build.extra_crates]]`) and
/// toggling `[package].license` checks (enabled for `recipe.toml` builds;
/// disabled for `Release` rebuilds where crate licenses come strictly from
/// `Cargo.lock` + source/vendor trees).
pub fn audit_and_pack_in_tree(
    recipe: &Recipe,
    bundle_dir: &Path,
    src_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    opts: AuditOpts,
    check_recipe_license: bool,
) -> Result<AuditResult, String> {
    if recipe.package.kind == "system" {
        return Err(
            "audit_and_pack_in_tree is for desktop/layer bundles; use audit_and_pack_system_in_tree for kind = \"system\""
                .into(),
        );
    }
    crate::recipe::validate_system_only_build_fields(recipe)?;

    // 1. Read and validate atrium.toml before walking / packing.
    let manifest_path = bundle_dir.join(opifex::content::MANIFEST);
    let manifest_bytes =
        opifex::content::read_regular_nofollow(&manifest_path, opifex::content::MAX_MANIFEST)?;
    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| "bundle atrium.toml is not valid UTF-8".to_string())?;
    let manifest = portcullis_toml::Manifest::from_str(manifest_text)
        .map_err(|e| format!("bundle atrium.toml parse error: {e:?}"))?;
    let report = portcullis_toml::validate(&manifest);
    if !report.is_ok() {
        return Err(format!(
            "bundle atrium.toml validation failed: {}",
            report.errors.join("; ")
        ));
    }
    if portcullis_trust::is_dev(&manifest.app.id) {
        return Err(format!(
            "bundle atrium.toml has dev. id {:?}; release builds must not use dev. ids",
            manifest.app.id
        ));
    }
    if manifest.app.id != recipe.package.id {
        return Err(format!(
            "bundle atrium.toml [app].id {:?} does not match recipe [package].id {:?}",
            manifest.app.id, recipe.package.id
        ));
    }
    if manifest.app.version != recipe.package.version {
        return Err(format!(
            "bundle atrium.toml [app].version {:?} does not match recipe [package].version {:?}",
            manifest.app.version, recipe.package.version
        ));
    }

    // Collect every executable entry declared in atrium.toml and every declared private lib.
    let mut required_entries = BTreeSet::new();
    required_entries.insert(manifest.entry().to_string());
    for w in &manifest.workers {
        required_entries.insert(w.entry.clone());
    }
    if let Some(pane) = manifest
        .roles
        .as_ref()
        .and_then(|r| r.app_settings.as_ref())
    {
        required_entries.insert(pane.entry.clone());
    }
    let mut declared_libs = BTreeSet::new();
    for lib in &recipe.output.libs {
        declared_libs.insert(format!("lib/{lib}"));
    }

    // 2. Hostile output tree audit (including private shared-library ELF + base-lib checks).
    let (file_count, total_bytes) =
        audit_bundle_tree_with_libs(bundle_dir, opts, &required_entries, &declared_libs)?;

    // 3. Enforce recipe.package.license (for recipe builds) + transitive license audit
    //    across primary AND every `[[build.extra_crates]]` lockfile.
    let licenses = run_recipe_license_audit(
        recipe,
        src_dir,
        crate_dir,
        vendor_dir,
        opts.enforce_permissive_license,
        check_recipe_license,
    )?;

    // 4. Render deterministic `components.index` matching `opifex::inventory`
    //    and pack unsigned via `opifex::app::pack_with_components` (NEVER signs!).
    let inv_text = render_components_index_in_tree(
        recipe,
        src_dir,
        crate_dir,
        manifest.entry(),
        &required_entries,
        &declared_libs,
    )?;
    let inv_tmp = tempfile::Builder::new()
        .prefix("fabrica-inv-")
        .tempdir()
        .map_err(|e| format!("create temp inventory dir: {e}"))?;
    fs::set_permissions(inv_tmp.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod temp inventory dir: {e}"))?;
    let inv_file = inv_tmp.path().join(opifex::inventory::FILE);
    crate::fetch::write_file_excl_nofollow(&inv_file, inv_text.as_bytes(), 0o600)?;

    opifex::app::pack_with_components(bundle_dir, None, Some(&inv_file))?;
    drop(inv_tmp);

    // Verify no signature file was produced.
    if fs::symlink_metadata(bundle_dir.join(opifex::content::SIG)).is_ok() {
        return Err("atrium.toml.sig unexpectedly present after unsigned pack".into());
    }

    // Verify `components.index` is bound inside `content.index` and passes
    // `opifex::inventory::verified(...)`.
    let idx_bytes = opifex::content::read_regular_nofollow(
        &bundle_dir.join(opifex::content::CONTENT_INDEX),
        opifex::content::MAX_INDEX,
    )?;
    let idx_str = std::str::from_utf8(&idx_bytes)
        .map_err(|_| "packed content.index is not UTF-8".to_string())?;
    let entries = opifex::content::parse_index(idx_str)?;
    let verified_inv = opifex::inventory::verified(bundle_dir, &entries, manifest.entry())?
        .ok_or_else(|| "components.index missing after pack_with_components".to_string())?;
    if verified_inv.components.is_empty() {
        return Err("components.index contains zero verified components".into());
    }

    // 5. Read back the verified 4-field Package record.
    let package = opifex::sign::read(bundle_dir)?;

    Ok(AuditResult {
        package,
        file_count,
        total_bytes,
        licenses,
    })
}

/// Phase 3 entry point for `kind = "system"` daemons and system tools.
///
/// Audits `bundle_dir` with the exact same hostile-output rules as desktop app
/// bundles (`O_NOFOLLOW`, no symlinks/hardlinks/setuid/devices/FIFOs, bounded
/// `max_output_bytes`), refuses stray `atrium.toml` or `.sig` files, verifies
/// every declared binary (`bin/<name>`) is present and executable, runs full
/// multi-crate permissive SPDX license auditing, writes deterministic
/// `components.index`, `content.index`, and `system.toml`
/// (`schema = "atrium-system-pkg/1"`), and returns a `Package`-equivalent
/// digest record (`<id> <version> sha256:<content> sha256:<system_toml>`).
pub fn audit_and_pack_system_in_tree(
    recipe: &Recipe,
    bundle_dir: &Path,
    src_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    opts: AuditOpts,
    check_recipe_license: bool,
) -> Result<AuditResult, String> {
    audit_and_pack_system_in_tree_for_arch(
        recipe,
        bundle_dir,
        src_dir,
        crate_dir,
        vendor_dir,
        None,
        opts,
        check_recipe_license,
    )
}

/// Phase 3 entry point for `kind = "system"` daemons and system tools with an
/// optional effective target `arch_override` (`"amd64"` / `"aarch64"` when
/// cross-building via `--target`).
#[allow(clippy::too_many_arguments)]
pub fn audit_and_pack_system_in_tree_for_arch(
    recipe: &Recipe,
    bundle_dir: &Path,
    src_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    arch_override: Option<&str>,
    opts: AuditOpts,
    check_recipe_license: bool,
) -> Result<AuditResult, String> {
    audit_and_pack_system_in_tree_with_options(
        recipe,
        bundle_dir,
        src_dir,
        crate_dir,
        vendor_dir,
        arch_override,
        opts,
        check_recipe_license,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn audit_and_pack_system_in_tree_with_options(
    recipe: &Recipe,
    bundle_dir: &Path,
    src_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    arch_override: Option<&str>,
    opts: AuditOpts,
    check_recipe_license: bool,
    expect_elf: bool,
) -> Result<AuditResult, String> {
    if recipe.package.kind != "system" {
        return Err(format!(
            "audit_and_pack_system_in_tree requires package kind \"system\" (got {:?})",
            recipe.package.kind
        ));
    }
    if !recipe.build.manifest.is_empty() {
        return Err(format!(
            "kind = \"system\" recipe must have empty [build].manifest (got {:?})",
            recipe.build.manifest
        ));
    }
    crate::recipe::validate_system_only_build_fields(recipe)?;

    // 1. Refuse stray desktop manifest, pre-existing system.toml, signatures, or indexes.
    for forbidden in [
        opifex::content::MANIFEST,
        opifex::content::SIG,
        SYSTEM_MANIFEST,
        SYSTEM_MANIFEST_SIG,
        opifex::content::CONTENT_INDEX,
        opifex::inventory::FILE,
    ] {
        if fs::symlink_metadata(bundle_dir.join(forbidden)).is_ok() {
            return Err(format!(
                "system package output contains forbidden pre-existing top-level file {forbidden:?}"
            ));
        }
    }

    let all_bins = recipe.all_bins();
    let has_libs = !recipe.output.libs.is_empty() || !recipe.output.static_libs.is_empty();
    if all_bins.is_empty() && !(recipe.build.lib && has_libs) {
        return Err("system recipe declares zero binaries".into());
    }
    let primary_entry = if let Some(first_bin) = all_bins.first() {
        format!("bin/{first_bin}")
    } else if let Some(first_lib) = recipe.output.libs.first() {
        format!("lib/{first_lib}")
    } else if let Some(first_slib) = recipe.output.static_libs.first() {
        format!("lib/{first_slib}")
    } else {
        return Err("system recipe declares zero binaries or libraries".into());
    };
    let mut required_entries = BTreeSet::new();
    for bin in &all_bins {
        required_entries.insert(format!("bin/{bin}"));
    }
    let mut declared_libs = BTreeSet::new();
    for lib in &recipe.output.libs {
        declared_libs.insert(format!("lib/{lib}"));
    }
    let mut declared_static_libs = BTreeSet::new();
    for slib in &recipe.output.static_libs {
        declared_static_libs.insert(format!("lib/{slib}"));
    }
    let mut declared_assets = BTreeSet::new();
    for asset in &recipe.output.assets {
        declared_assets.insert(asset.dst.clone());
    }

    let effective_arch = arch_override.unwrap_or(recipe.toolchain.arch.as_str());
    let expected_soname = if recipe.build.lib {
        recipe.build.soname.as_deref()
    } else {
        None
    };

    // 2. Hostile output tree audit, returning the exact set of regular files present.
    let (file_count, total_bytes, seen_regular_files) = audit_bundle_tree_detailed(
        bundle_dir,
        opts,
        &required_entries,
        &declared_libs,
        &declared_static_libs,
        expect_elf,
        Some(effective_arch),
        expected_soname,
    )?;

    // Verify every declared asset exists AND fail closed on ANY undeclared file
    // outside `required_entries ∪ declared_libs ∪ declared_static_libs ∪ declared_assets`.
    for asset_dst in &declared_assets {
        if !seen_regular_files.contains(asset_dst) {
            return Err(format!(
                "system package output is missing declared asset {:?}",
                asset_dst
            ));
        }
    }
    for seen in &seen_regular_files {
        if !required_entries.contains(seen)
            && !declared_libs.contains(seen)
            && !declared_static_libs.contains(seen)
            && !declared_assets.contains(seen)
        {
            return Err(format!(
                "system package output contains undeclared file {:?} (refused)",
                seen
            ));
        }
    }

    // Verify every declared system binary is executable and passes strict ELF64 audit.
    for req in &required_entries {
        let full = bundle_dir.join(req);
        let f = opifex::content::open_nofollow(&full)?;
        let fmeta = f
            .metadata()
            .map_err(|e| format!("{req}: fstat failed: {e}"))?;
        if !fmeta.is_file() {
            return Err(format!("{req}: not a regular file"));
        }
        if fmeta.mode() & 0o111 == 0 {
            return Err(format!(
                "{req}: declared system binary is not executable (mode {:04o})",
                fmeta.mode() & 0o7777
            ));
        }
        drop(f);
        if expect_elf {
            let bytes = opifex::content::read_regular_nofollow(&full, opts.max_output_bytes)?;
            if recipe.build.no_std_static {
                let _ = audit_no_std_static_elf(
                    &bytes,
                    req,
                    Some(effective_arch),
                    recipe.output.strip,
                )?;
            } else {
                let _ = audit_dynamic_bin_elf(
                    &bytes,
                    req,
                    Some(effective_arch),
                    &declared_libs,
                )?;
            }
        }
    }

    // 3. Enforce recipe + transitive multi-crate license audit.
    let licenses = run_recipe_license_audit(
        recipe,
        src_dir,
        crate_dir,
        vendor_dir,
        opts.enforce_permissive_license,
        check_recipe_license,
    )?;

    // 4. Write deterministic `components.index` before indexing so it is bound
    //    inside `content.index`.
    let inv_text = render_components_index_in_tree(
        recipe,
        src_dir,
        crate_dir,
        &primary_entry,
        &required_entries,
        &declared_libs,
    )?;
    crate::fetch::write_file_excl_nofollow(
        &bundle_dir.join(opifex::inventory::FILE),
        inv_text.as_bytes(),
        0o444,
    )?;

    // 5. Index tree deterministically, verify `components.index`, and write `content.index`.
    let entries = opifex::content::index_tree(bundle_dir)?;
    let verified_inv = opifex::inventory::verified(bundle_dir, &entries, &primary_entry)?
        .ok_or_else(|| "components.index missing after writing".to_string())?;
    if verified_inv.components.is_empty() {
        return Err("components.index contains zero verified components".into());
    }
    let idx_text = opifex::content::index_text(&entries);
    let content_digest = opifex::content::digest_text(&idx_text);
    crate::fetch::write_file_excl_nofollow(
        &bundle_dir.join(opifex::content::CONTENT_INDEX),
        idx_text.as_bytes(),
        0o444,
    )?;

    // 6. Render deterministic `system.toml` with the effective build arch and write
    //    via O_EXCL | O_NOFOLLOW.
    let sys_toml = render_system_manifest_for_arch(recipe, effective_arch, &content_digest)?;
    crate::fetch::write_file_excl_nofollow(
        &bundle_dir.join(SYSTEM_MANIFEST),
        sys_toml.as_bytes(),
        0o444,
    )?;

    // Defense in depth: confirm no desktop manifest or signature exists.
    for forbidden in [
        opifex::content::MANIFEST,
        opifex::content::SIG,
        SYSTEM_MANIFEST_SIG,
    ] {
        if fs::symlink_metadata(bundle_dir.join(forbidden)).is_ok() {
            return Err(format!(
                "{forbidden} unexpectedly present after system package pack"
            ));
        }
    }

    let manifest_digest = format!("sha256:{}", crate::fetch::sha256_hex(sys_toml.as_bytes()));
    let package = opifex::sign::Package {
        id: recipe.package.id.clone(),
        version: recipe.package.version.clone(),
        content: content_digest,
        manifest: manifest_digest,
    };

    Ok(AuditResult {
        package,
        file_count,
        total_bytes,
        licenses,
    })
}

fn validate_toml_plain_token(s: &str, what: &str) -> Result<(), String> {
    if s.is_empty()
        || s.len() > 128
        || !s.bytes().all(|b| {
            b.is_ascii_graphic() && !matches!(b, b'"' | b'\\' | b'\'')
        })
    {
        return Err(format!(
            "system.toml {what} {:?}: contains disallowed characters (refused rather than escaped)",
            s
        ));
    }
    Ok(())
}

/// Render a deterministic `system.toml` (`schema = "atrium-system-pkg/1"`)
/// strictly from validated tokens (refuses unsafe tokens rather than escaping).
pub fn render_system_manifest(recipe: &Recipe, content_digest: &str) -> Result<String, String> {
    render_system_manifest_for_arch(recipe, &recipe.toolchain.arch, content_digest)
}

/// Render a deterministic `system.toml` for an explicit target `arch`
/// (`"aarch64"` or `"amd64"`), reflecting cross-build `--target` overrides.
pub fn render_system_manifest_for_arch(
    recipe: &Recipe,
    arch: &str,
    content_digest: &str,
) -> Result<String, String> {
    if recipe.package.kind != "system" {
        return Err(format!(
            "render_system_manifest requires package kind \"system\" (got {:?})",
            recipe.package.kind
        ));
    }
    validate_toml_plain_token(&recipe.package.id, "id")?;
    validate_toml_plain_token(&recipe.package.version, "version")?;
    if !matches!(arch, "aarch64" | "amd64") {
        return Err(format!(
            "system.toml arch {:?}: must be \"aarch64\" or \"amd64\"",
            arch
        ));
    }
    if portcullis_toml::layer::content_digest(content_digest).is_none() {
        return Err(format!(
            "system.toml content {:?}: invalid sha256:<64 lower hex> digest",
            content_digest
        ));
    }
    let bins = recipe.all_bins();
    let has_libs = !recipe.output.libs.is_empty() || !recipe.output.static_libs.is_empty();
    if bins.is_empty() && !(recipe.build.lib && has_libs) {
        return Err("system.toml bins must not be empty".into());
    }
    let mut quoted_bins = Vec::with_capacity(bins.len());
    for bin in &bins {
        if !crate::recipe::is_safe_bin_name(bin) {
            return Err(format!("system.toml bin {:?}: unsafe binary name", bin));
        }
        quoted_bins.push(format!("\"{bin}\""));
    }

    let mut quoted_libs = Vec::with_capacity(recipe.output.libs.len());
    for lib in &recipe.output.libs {
        if !crate::recipe::is_safe_private_lib_name(lib)
            || crate::recipe::is_forbidden_base_system_lib(lib)
        {
            return Err(format!("system.toml lib {:?}: unsafe library name", lib));
        }
        quoted_libs.push(format!("\"{lib}\""));
    }

    let mut quoted_static_libs = Vec::with_capacity(recipe.output.static_libs.len());
    for slib in &recipe.output.static_libs {
        if !crate::recipe::is_safe_static_lib_name(slib)
            || crate::recipe::is_forbidden_base_system_static_lib(slib)
        {
            return Err(format!(
                "system.toml static_lib {:?}: unsafe or base-system static library name",
                slib
            ));
        }
        quoted_static_libs.push(format!("\"{slib}\""));
    }

    let mut rendered = format!(
        "schema = \"{SYSTEM_PKG_SCHEMA}\"\n\
         \n\
         [system]\n\
         id = \"{}\"\n\
         version = \"{}\"\n\
         arch = \"{arch}\"\n\
         content = \"{content_digest}\"\n\
         bins = [{}]\n",
        recipe.package.id,
        recipe.package.version,
        quoted_bins.join(", "),
    );
    if !quoted_libs.is_empty() {
        rendered.push_str(&format!("libs = [{}]\n", quoted_libs.join(", ")));
    }
    if !quoted_static_libs.is_empty() {
        rendered.push_str(&format!(
            "static_libs = [{}]\n",
            quoted_static_libs.join(", ")
        ));
    }

    // Round-trip verify with strict `deny_unknown_fields` parser.
    let parsed: SystemManifest = toml::from_str(&rendered)
        .map_err(|e| format!("internal error: rendered system.toml failed parse: {e}"))?;
    if parsed.schema != SYSTEM_PKG_SCHEMA
        || parsed.system.id != recipe.package.id
        || parsed.system.version != recipe.package.version
        || parsed.system.arch != arch
        || parsed.system.content != content_digest
        || parsed.system.libs != recipe.output.libs
        || parsed.system.static_libs != recipe.output.static_libs
    {
        return Err("internal error: rendered system.toml round-trip mismatch".into());
    }
    Ok(rendered)
}

fn run_recipe_license_audit(
    recipe: &Recipe,
    src_dir: &Path,
    crate_dir: &Path,
    vendor_dir: Option<&Path>,
    enforce_permissive_license: bool,
    check_recipe_license: bool,
) -> Result<LicenseAuditReport, String> {
    if enforce_permissive_license && check_recipe_license {
        validate_permissive_spdx(&recipe.package.license)
            .map_err(|e| format!("[package].license {:?}: {e}", recipe.package.license))?;
    }
    if recipe.build.kind == "cargo" {
        audit_cargo_licenses_for_recipe(
            recipe,
            src_dir,
            crate_dir,
            vendor_dir,
            enforce_permissive_license,
        )
    } else {
        let mut r = LicenseAuditReport::default();
        if check_recipe_license {
            check_crate_license_str(
                &mut r,
                &recipe.package.id,
                &recipe.package.version,
                Some(&recipe.package.license),
            );
            if enforce_permissive_license && !r.violations.is_empty() {
                return Err(format!(
                    "license audit failed for {} {}: {}",
                    recipe.package.id,
                    recipe.package.version,
                    r.violations[0].reason
                ));
            }
        }
        Ok(r)
    }
}

/// Render a deterministic `atrium-components-v1` inventory matching
/// `portcullis/opifex/src/inventory.rs` (`FILE = "components.index"`), staying
/// strictly within `opifex::inventory` row (4096) and byte (256 KiB) bounds.
pub fn render_components_index(
    recipe: &Recipe,
    crate_dir: &Path,
    primary_entry: &str,
    required_entries: &BTreeSet<String>,
    declared_libs: &BTreeSet<String>,
) -> Result<String, String> {
    render_components_index_in_tree(
        recipe,
        crate_dir,
        crate_dir,
        primary_entry,
        required_entries,
        declared_libs,
    )
}

/// Render a deterministic `atrium-components-v1` inventory covering the primary
/// crate AND every `[[build.extra_crates]]` lockfile under `src_dir`.
pub fn render_components_index_in_tree(
    recipe: &Recipe,
    src_dir: &Path,
    crate_dir: &Path,
    primary_entry: &str,
    required_entries: &BTreeSet<String>,
    declared_libs: &BTreeSet<String>,
) -> Result<String, String> {
    const MAX_INV_BYTES: usize = 256 * 1024;
    const MAX_INV_ROWS: usize = 4096;

    let patch_field = if recipe.patches.is_empty() {
        "-".to_string()
    } else {
        let mut shas: Vec<&str> = recipe.patches.iter().map(|p| p.sha256.as_str()).collect();
        shas.sort();
        let joined = shas.join("\n");
        let digest = crate::fetch::sha256_hex(joined.as_bytes());
        let short = digest.get(..16).unwrap_or(&digest);
        format!("sha256:{short}")
    };

    let mut target_paths: BTreeSet<String> = BTreeSet::new();
    for e in required_entries {
        target_paths.insert(e.clone());
    }
    for l in declared_libs {
        target_paths.insert(l.clone());
    }
    for slib in &recipe.output.static_libs {
        target_paths.insert(format!("lib/{slib}"));
    }

    let project_ns = if recipe.package.kind == "system" {
        "system"
    } else {
        "app"
    };
    let mut base_rows: BTreeSet<String> = BTreeSet::new();
    for path in &target_paths {
        let project = format!("{project_ns}:{}", recipe.package.id);
        validate_inv_field(&project, "project")?;
        validate_inv_field(&recipe.package.version, "revision")?;
        base_rows.insert(format!(
            "component\t{project}\t{}\t{patch_field}\t{path}",
            recipe.package.version
        ));
    }

    let mut extra_rows: BTreeSet<String> = BTreeSet::new();
    if recipe.build.kind == "cargo" {
        let mut add_lock_rows = |lock_path: &Path, target_bin: &str| -> Result<(), String> {
            for (name, version, _) in parse_cargo_lock_packages(lock_path)? {
                if !is_safe_crate_component(&name) || !is_safe_crate_component(&version) {
                    return Err(format!(
                        "unsafe crate name/version in Cargo.lock for components.index: {name} {version}"
                    ));
                }
                let project = format!("cargo:{name}");
                validate_inv_field(&project, "cargo project")?;
                validate_inv_field(&version, "cargo version")?;
                extra_rows.insert(format!(
                    "component\t{project}\t{version}\t{patch_field}\t{target_bin}"
                ));
            }
            Ok(())
        };

        add_lock_rows(&crate_dir.join("Cargo.lock"), primary_entry)?;
        for extra in &recipe.build.extra_crates {
            let extra_dir = crate::fetch::resolve_safe_subdir(src_dir, &extra.subdir)?;
            let target_bin = extra
                .bins
                .first()
                .and_then(|b| {
                    required_entries
                        .iter()
                        .find(|e| e.rsplit('/').next() == Some(b.as_str()))
                        .map(String::as_str)
                })
                .unwrap_or(primary_entry);
            add_lock_rows(&extra_dir.join("Cargo.lock"), target_bin)?;
        }
    } else {
        let source_rev = if let Some(commit) = &recipe.source.commit {
            let short = commit.get(..12).unwrap_or(commit);
            format!("{}@{short}", recipe.package.version)
        } else if let Some(arch) = &recipe.source.archive_sha256 {
            let short = arch.get(..12).unwrap_or(arch);
            format!("{}@{short}", recipe.package.version)
        } else {
            recipe.package.version.clone()
        };
        let project = format!("{}:{}", recipe.build.kind, recipe.package.id);
        validate_inv_field(&project, "source project")?;
        validate_inv_field(&source_rev, "source revision")?;
        for path in &target_paths {
            extra_rows.insert(format!(
                "component\t{project}\t{source_rev}\t{patch_field}\t{path}"
            ));
        }
    }

    let mut out = String::from("atrium-components-v1\n");
    let mut row_count = 0usize;
    let partial_reserve = format!("partial\t{primary_entry}\n").len();

    for row in &base_rows {
        let line_len = row.len() + 1;
        if row_count + 1 > MAX_INV_ROWS || out.len() + line_len > MAX_INV_BYTES {
            return Err("components.index base rows exceed inventory limits".into());
        }
        out.push_str(row);
        out.push('\n');
        row_count += 1;
    }

    let mut truncated = false;
    for row in &extra_rows {
        if base_rows.contains(row) {
            continue;
        }
        let line_len = row.len() + 1;
        if row_count + 2 > MAX_INV_ROWS || out.len() + line_len + partial_reserve > MAX_INV_BYTES {
            truncated = true;
            break;
        }
        out.push_str(row);
        out.push('\n');
        row_count += 1;
    }
    if truncated {
        out.push_str(&format!("partial\t{primary_entry}\n"));
    }

    Ok(out)
}

fn validate_inv_field(s: &str, what: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 256 || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "components.index {what} {:?}: must be 1..=256 ASCII graphic bytes",
            s
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spdx_evaluator_enforces_and_vs_or_and_with_semantics() {
        assert!(validate_permissive_spdx("MIT").is_ok());
        assert!(validate_permissive_spdx("MIT OR Apache-2.0").is_ok());
        assert!(validate_permissive_spdx("MIT/Apache-2.0").is_ok());
        assert!(validate_permissive_spdx("MIT OR GPL-3.0").is_ok());
        assert!(validate_permissive_spdx("Apache-2.0 WITH LLVM-exception").is_ok());
        assert!(validate_permissive_spdx("(MIT OR GPL-3.0) AND BSD-3-Clause").is_ok());
        assert!(validate_permissive_spdx("bzip2-1.0.6").is_ok());
        assert!(validate_permissive_spdx("IJG").is_ok());

        // Syntax check accepts valid non-permissive SPDX with Ok(false).
        assert_eq!(validate_spdx_syntax("GPL-3.0"), Ok(false));
        assert_eq!(validate_spdx_syntax("MIT AND GPL-3.0"), Ok(false));

        // Compound AND with copyleft MUST fail permissive allowlist!
        assert!(validate_permissive_spdx("MIT AND GPL-3.0").is_err());
        assert!(validate_permissive_spdx("(MIT OR Apache-2.0) AND GPL-3.0-only").is_err());
        assert!(validate_permissive_spdx("GPL-3.0 OR LGPL-2.1").is_err());
        assert!(validate_permissive_spdx("MPL-2.0").is_err());
        assert!(validate_permissive_spdx("AGPL-3.0").is_err());
        assert!(validate_permissive_spdx("SSPL-1.0").is_err());
        assert!(validate_permissive_spdx("BUSL-1.1").is_err());
        assert!(validate_permissive_spdx("CDDL-1.0").is_err());
        assert!(validate_permissive_spdx("EPL-2.0").is_err());
        assert!(validate_permissive_spdx("Apache-2.0 WITH Unknown-Exception").is_err());
        // Malformed expressions fail closed on syntax too.
        for bad in ["", "()", "MIT OR", "AND MIT", "MIT Apache-2.0", "(MIT", "MIT WITH"] {
            assert!(validate_spdx_syntax(bad).is_err(), "{bad:?}");
            assert!(validate_permissive_spdx(bad).is_err(), "{bad:?}");
        }
    }

    /// Build a synthetic valid ELF64 LE object with configurable `e_type`,
    /// `e_machine`, `PT_INTERP`, `PT_GNU_STACK`, `SHT_SYMTAB`, `DT_SONAME`, and `DT_NEEDED`.
    fn make_synthetic_elf(
        e_type: u16,
        e_machine: u16,
        with_interp: bool,
        gnu_stack_flags: Option<u32>,
        with_symtab: bool,
        soname: Option<&str>,
        needed: &[&str],
    ) -> Vec<u8> {
        make_synthetic_elf_ext(
            e_type,
            e_machine,
            with_interp,
            gnu_stack_flags,
            with_symtab,
            soname,
            None,
            needed,
            &[],
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn make_synthetic_elf_ext(
        e_type: u16,
        e_machine: u16,
        with_interp: bool,
        gnu_stack_flags: Option<u32>,
        with_symtab: bool,
        soname: Option<&str>,
        runpath: Option<&str>,
        needed: &[&str],
        extra_dyn: &[(u64, u64)],
        emit_strsz: bool,
    ) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let soname_off = soname.map(|s| {
            let off = strtab.len() as u64;
            strtab.extend_from_slice(s.as_bytes());
            strtab.push(0);
            off
        });
        let runpath_off = runpath.map(|s| {
            let off = strtab.len() as u64;
            strtab.extend_from_slice(s.as_bytes());
            strtab.push(0);
            off
        });
        let needed_offs: Vec<u64> = needed
            .iter()
            .map(|n| {
                let off = strtab.len() as u64;
                strtab.extend_from_slice(n.as_bytes());
                strtab.push(0);
                off
            })
            .collect();

        let has_dynamic = soname_off.is_some()
            || runpath_off.is_some()
            || !needed_offs.is_empty()
            || !extra_dyn.is_empty();
        let mut ph_count: u16 = 1; // PT_LOAD
        if has_dynamic {
            ph_count += 1;
        }
        if with_interp {
            ph_count += 1;
        }
        if gnu_stack_flags.is_some() {
            ph_count += 1;
        }

        let ph_off: usize = 64;
        let dyn_off: usize = ph_off + usize::from(ph_count) * 56;
        let mut dyn_bytes = Vec::new();
        let strtab_off: usize;
        if has_dynamic {
            let dyn_entries = needed_offs.len()
                + usize::from(soname_off.is_some())
                + usize::from(runpath_off.is_some())
                + extra_dyn.len()
                + usize::from(emit_strsz)
                + 2; // STRTAB + NULL
            strtab_off = dyn_off + dyn_entries * 16;
            for &no in &needed_offs {
                dyn_bytes.extend_from_slice(&1u64.to_le_bytes()); // DT_NEEDED
                dyn_bytes.extend_from_slice(&no.to_le_bytes());
            }
            if let Some(so) = soname_off {
                dyn_bytes.extend_from_slice(&14u64.to_le_bytes()); // DT_SONAME
                dyn_bytes.extend_from_slice(&so.to_le_bytes());
            }
            if let Some(rp) = runpath_off {
                dyn_bytes.extend_from_slice(&29u64.to_le_bytes()); // DT_RUNPATH
                dyn_bytes.extend_from_slice(&rp.to_le_bytes());
            }
            for &(tag, val) in extra_dyn {
                dyn_bytes.extend_from_slice(&tag.to_le_bytes());
                dyn_bytes.extend_from_slice(&val.to_le_bytes());
            }
            dyn_bytes.extend_from_slice(&5u64.to_le_bytes()); // DT_STRTAB
            dyn_bytes.extend_from_slice(&(strtab_off as u64).to_le_bytes());
            if emit_strsz {
                dyn_bytes.extend_from_slice(&10u64.to_le_bytes()); // DT_STRSZ
                dyn_bytes.extend_from_slice(&(strtab.len() as u64).to_le_bytes());
            }
            dyn_bytes.extend_from_slice(&0u64.to_le_bytes()); // DT_NULL
            dyn_bytes.extend_from_slice(&0u64.to_le_bytes());
        } else {
            strtab_off = dyn_off;
        }
        let body_end = strtab_off + strtab.len();
        let sh_off = if with_symtab { body_end } else { 0 };
        let sh_num: u16 = if with_symtab { 1 } else { 0 };
        let total_len = if with_symtab { body_end + 64 } else { body_end };

        let mut b = vec![0u8; total_len];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2; // ELFCLASS64
        b[5] = 1; // ELFDATA2LSB
        b[6] = 1; // EV_CURRENT
        b[16..18].copy_from_slice(&e_type.to_le_bytes());
        b[18..20].copy_from_slice(&e_machine.to_le_bytes());
        b[32..40].copy_from_slice(&(ph_off as u64).to_le_bytes());
        b[40..48].copy_from_slice(&(sh_off as u64).to_le_bytes());
        b[52..54].copy_from_slice(&64u16.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&ph_count.to_le_bytes());
        b[58..60].copy_from_slice(&64u16.to_le_bytes());
        b[60..62].copy_from_slice(&sh_num.to_le_bytes());

        let mut cursor = ph_off;
        // PT_LOAD covering the entire file at vaddr 0 (p_filesz == p_memsz == total_len)
        b[cursor..cursor + 4].copy_from_slice(&1u32.to_le_bytes());
        b[cursor + 4..cursor + 8].copy_from_slice(&5u32.to_le_bytes());
        b[cursor + 8..cursor + 16].copy_from_slice(&0u64.to_le_bytes());
        b[cursor + 16..cursor + 24].copy_from_slice(&0u64.to_le_bytes());
        b[cursor + 32..cursor + 40].copy_from_slice(&(total_len as u64).to_le_bytes());
        b[cursor + 40..cursor + 48].copy_from_slice(&(total_len as u64).to_le_bytes());
        cursor += 56;

        if has_dynamic {
            b[cursor..cursor + 4].copy_from_slice(&2u32.to_le_bytes()); // PT_DYNAMIC
            b[cursor + 8..cursor + 16].copy_from_slice(&(dyn_off as u64).to_le_bytes());
            b[cursor + 32..cursor + 40].copy_from_slice(&(dyn_bytes.len() as u64).to_le_bytes());
            cursor += 56;
        }
        if with_interp {
            b[cursor..cursor + 4].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
            cursor += 56;
        }
        if let Some(flags) = gnu_stack_flags {
            b[cursor..cursor + 4].copy_from_slice(&0x6474_e551u32.to_le_bytes()); // PT_GNU_STACK
            b[cursor + 4..cursor + 8].copy_from_slice(&flags.to_le_bytes());
        }

        if has_dynamic {
            b[dyn_off..dyn_off + dyn_bytes.len()].copy_from_slice(&dyn_bytes);
            b[strtab_off..strtab_off + strtab.len()].copy_from_slice(&strtab);
        }
        if with_symtab {
            b[sh_off + 4..sh_off + 8].copy_from_slice(&2u32.to_le_bytes()); // SHT_SYMTAB
        }
        b
    }

    fn make_ar_member(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(60 + data.len() + 1);
        let hdr = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            name,
            "0",
            "0",
            "0",
            "100644",
            data.len()
        );
        assert_eq!(hdr.len(), 60);
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
        out
    }

    fn make_minimal_et_rel(e_machine: u16) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[16..18].copy_from_slice(&ELF_TYPE_REL.to_le_bytes());
        b[18..20].copy_from_slice(&e_machine.to_le_bytes());
        b[52..54].copy_from_slice(&64u16.to_le_bytes());
        b
    }

    #[test]
    fn elf64_auditor_enforces_shared_lib_no_std_static_and_pie_invariants() {
        let mut declared = BTreeSet::new();
        declared.insert("lib/libatrium.so".to_string());
        let empty_libs = BTreeSet::new();

        // 1. Valid shared library (ET_DYN, aarch64, soname, base DT_NEEDED, NX stack).
        let good_so = make_synthetic_elf(
            ELF_TYPE_DYN,
            ELF_MACHINE_AARCH64,
            false,
            Some(0x6),
            false,
            Some("libatrium.so.0"),
            &["libc.so.7", "libthr.so.3"],
        );
        let info = audit_shared_lib_elf(
            &good_so,
            "lib/libatrium.so",
            Some("aarch64"),
            Some("libatrium.so.0"),
            &declared,
        )
        .unwrap();
        assert_eq!(info.soname.as_deref(), Some("libatrium.so.0"));

        // Wrong arch, wrong soname, ET_EXEC, PT_INTERP, exec stack, forbidden NEEDED all fail closed.
        assert!(audit_shared_lib_elf(
            &good_so,
            "lib/libatrium.so",
            Some("amd64"),
            Some("libatrium.so.0"),
            &declared,
        )
        .unwrap_err()
        .contains("target arch"));
        assert!(audit_shared_lib_elf(
            &good_so,
            "lib/libatrium.so",
            Some("aarch64"),
            Some("libatrium.so.1"),
            &declared,
        )
        .unwrap_err()
        .contains("DT_SONAME"));
        let exec_so = make_synthetic_elf(ELF_TYPE_EXEC, ELF_MACHINE_AARCH64, false, Some(0x6), false, None, &[]);
        assert!(audit_shared_lib_elf(&exec_so, "lib/x.so", Some("aarch64"), None, &declared)
            .unwrap_err()
            .contains("ET_DYN"));
        let interp_so = make_synthetic_elf(ELF_TYPE_DYN, ELF_MACHINE_AARCH64, true, Some(0x6), false, None, &[]);
        assert!(audit_shared_lib_elf(&interp_so, "lib/x.so", Some("aarch64"), None, &declared)
            .unwrap_err()
            .contains("PT_INTERP"));
        let evil_needed_so = make_synthetic_elf(
            ELF_TYPE_DYN,
            ELF_MACHINE_AARCH64,
            false,
            Some(0x6),
            false,
            None,
            &["libevil_undeclared.so.1"],
        );
        assert!(audit_shared_lib_elf(&evil_needed_so, "lib/x.so", Some("aarch64"), None, &declared)
            .unwrap_err()
            .contains("DT_NEEDED"));

        // 2. Valid static no_std binary (ET_EXEC, 0 DT_NEEDED, NX PT_GNU_STACK, stripped).
        let good_static = make_synthetic_elf(
            ELF_TYPE_EXEC,
            ELF_MACHINE_X86_64,
            false,
            Some(0x6),
            false,
            None,
            &[],
        );
        audit_no_std_static_elf(&good_static, "bin/hospes-codec", Some("amd64"), true).unwrap();

        // Standard dynamic PIE auditor MUST still reject ET_EXEC!
        assert!(audit_dynamic_bin_elf(&good_static, "bin/normal", Some("amd64"), &declared)
            .unwrap_err()
            .contains("PIE"));

        // Standard dynamic PIE auditor MUST reject DT_SONAME on binaries!
        let bin_with_soname = make_synthetic_elf(
            ELF_TYPE_DYN,
            ELF_MACHINE_X86_64,
            true,
            Some(0x6),
            false,
            Some("libfake.so.0"),
            &["libc.so.7"],
        );
        assert!(audit_dynamic_bin_elf(&bin_with_soname, "bin/normal", Some("amd64"), &empty_libs)
            .unwrap_err()
            .contains("DT_SONAME"));

        // no_std_static refuses PT_INTERP, DT_NEEDED, executable stack, missing PT_GNU_STACK, and unstripped symtab.
        let static_interp = make_synthetic_elf(ELF_TYPE_EXEC, ELF_MACHINE_X86_64, true, Some(0x6), false, None, &[]);
        assert!(audit_no_std_static_elf(&static_interp, "bin/h", Some("amd64"), true)
            .unwrap_err()
            .contains("PT_INTERP"));
        let static_needed = make_synthetic_elf(ELF_TYPE_EXEC, ELF_MACHINE_X86_64, false, Some(0x6), false, None, &["libc.so.7"]);
        assert!(audit_no_std_static_elf(&static_needed, "bin/h", Some("amd64"), true)
            .unwrap_err()
            .contains("DT_NEEDED"));
        let static_execstack = make_synthetic_elf(ELF_TYPE_EXEC, ELF_MACHINE_X86_64, false, Some(0x7), false, None, &[]);
        assert!(audit_no_std_static_elf(&static_execstack, "bin/h", Some("amd64"), true)
            .unwrap_err()
            .contains("executable PT_GNU_STACK"));
        let static_nostack = make_synthetic_elf(ELF_TYPE_EXEC, ELF_MACHINE_X86_64, false, None, false, None, &[]);
        assert!(audit_no_std_static_elf(&static_nostack, "bin/h", Some("amd64"), true)
            .unwrap_err()
            .contains("missing non-executable PT_GNU_STACK"));
        let static_unstripped = make_synthetic_elf(ELF_TYPE_EXEC, ELF_MACHINE_X86_64, false, Some(0x6), true, None, &[]);
        assert!(audit_no_std_static_elf(&static_unstripped, "bin/h", Some("amd64"), true)
            .unwrap_err()
            .contains("not stripped"));
        audit_no_std_static_elf(&static_unstripped, "bin/h", Some("amd64"), false).unwrap();

        // 3. P0-1 adversarial ELF bypass checks:
        //    a) e_phnum == 0 (0 PT_LOAD segments) refused by ALL 3 auditors.
        let mut zero_ph = vec![0u8; 64];
        zero_ph[0..4].copy_from_slice(b"\x7fELF");
        zero_ph[4] = 2;
        zero_ph[5] = 1;
        zero_ph[16..18].copy_from_slice(&ELF_TYPE_DYN.to_le_bytes());
        zero_ph[18..20].copy_from_slice(&ELF_MACHINE_X86_64.to_le_bytes());
        assert!(audit_dynamic_bin_elf(&zero_ph, "bin/z", Some("amd64"), &empty_libs)
            .unwrap_err()
            .contains("zero PT_LOAD"));
        assert!(audit_shared_lib_elf(&zero_ph, "lib/z.so", Some("amd64"), None, &declared)
            .unwrap_err()
            .contains("zero PT_LOAD"));
        assert!(audit_no_std_static_elf(&zero_ph, "bin/z", Some("amd64"), false)
            .unwrap_err()
            .contains("zero PT_LOAD"));

        //    b) SHN_XINDEX (e_shoff != 0 && e_shnum == 0) refused.
        let mut xindex = good_static.clone();
        xindex[40..48].copy_from_slice(&64u64.to_le_bytes());
        xindex[60..62].copy_from_slice(&0u16.to_le_bytes());
        assert!(parse_elf64_le(&xindex, "bin/xindex")
            .unwrap_err()
            .contains("SHN_XINDEX"));

        //    c) Missing DT_STRSZ refused.
        let no_strsz = make_synthetic_elf_ext(
            ELF_TYPE_DYN,
            ELF_MACHINE_X86_64,
            false,
            Some(0x6),
            false,
            None,
            None,
            &["libc.so.7"],
            &[],
            false,
        );
        assert!(parse_elf64_le(&no_strsz, "lib/nostrsz.so")
            .unwrap_err()
            .contains("DT_STRSZ"));

        //    d) Duplicate DT_STRTAB / DT_STRSZ refused.
        let dup_strtab = make_synthetic_elf_ext(
            ELF_TYPE_DYN,
            ELF_MACHINE_X86_64,
            false,
            Some(0x6),
            false,
            None,
            None,
            &["libc.so.7"],
            &[(5, 0)],
            true,
        );
        assert!(parse_elf64_le(&dup_strtab, "lib/dup_st.so")
            .unwrap_err()
            .contains("duplicate DT_STRTAB"));
        let dup_strsz = make_synthetic_elf_ext(
            ELF_TYPE_DYN,
            ELF_MACHINE_X86_64,
            false,
            Some(0x6),
            false,
            None,
            None,
            &["libc.so.7"],
            &[(10, 8)],
            true,
        );
        assert!(parse_elf64_le(&dup_strsz, "lib/dup_sz.so")
            .unwrap_err()
            .contains("duplicate DT_STRSZ"));

        //    e) Forbidden loader tags: DT_RPATH, DT_AUXILIARY, DT_FILTER, DT_AUDIT, DT_DEPAUDIT.
        for tag in [15u64, 0x7fff_fffd, 0x7fff_ffff, 0x6fff_fefc, 0x6fff_fefb] {
            let bad_tag = make_synthetic_elf_ext(
                ELF_TYPE_DYN,
                ELF_MACHINE_X86_64,
                false,
                Some(0x6),
                false,
                None,
                None,
                &["libc.so.7"],
                &[(tag, 1)],
                true,
            );
            assert!(
                parse_elf64_le(&bad_tag, "lib/badtag.so").is_err(),
                "expected refusal for dynamic tag 0x{tag:x}"
            );
        }

        //    f) DT_RUNPATH: "$ORIGIN/../lib" allowed ONLY when declared_libs non-empty & !no_std_static;
        //       any other RUNPATH (e.g. "/tmp/evil") always refused!
        let rp_ok = make_synthetic_elf_ext(
            ELF_TYPE_DYN,
            ELF_MACHINE_X86_64,
            true,
            Some(0x6),
            false,
            None,
            Some("$ORIGIN/../lib"),
            &["libc.so.7"],
            &[],
            true,
        );
        audit_dynamic_bin_elf(&rp_ok, "bin/ok", Some("amd64"), &declared).unwrap();
        assert!(audit_dynamic_bin_elf(&rp_ok, "bin/ok", Some("amd64"), &empty_libs)
            .unwrap_err()
            .contains("DT_RUNPATH"));
        let rp_evil = make_synthetic_elf_ext(
            ELF_TYPE_DYN,
            ELF_MACHINE_X86_64,
            true,
            Some(0x6),
            false,
            None,
            Some("/tmp/evil"),
            &["libc.so.7"],
            &[],
            true,
        );
        assert!(audit_dynamic_bin_elf(&rp_evil, "bin/evil", Some("amd64"), &declared)
            .unwrap_err()
            .contains("DT_RUNPATH"));
        let rp_static = make_synthetic_elf_ext(
            ELF_TYPE_EXEC,
            ELF_MACHINE_X86_64,
            false,
            Some(0x6),
            false,
            None,
            Some("$ORIGIN/../lib"),
            &[],
            &[],
            true,
        );
        assert!(audit_no_std_static_elf(&rp_static, "bin/s", Some("amd64"), true)
            .unwrap_err()
            .contains("DT_RUNPATH"));

        //    g) Duplicate PT_DYNAMIC (decoy after real) and duplicate PT_GNU_STACK refused.
        let mut dup_dyn = vec![0u8; 64 + 3 * 56];
        dup_dyn[0..4].copy_from_slice(b"\x7fELF");
        dup_dyn[4] = 2;
        dup_dyn[5] = 1;
        dup_dyn[16..18].copy_from_slice(&ELF_TYPE_DYN.to_le_bytes());
        dup_dyn[18..20].copy_from_slice(&ELF_MACHINE_X86_64.to_le_bytes());
        dup_dyn[32..40].copy_from_slice(&64u64.to_le_bytes());
        dup_dyn[54..56].copy_from_slice(&56u16.to_le_bytes());
        dup_dyn[56..58].copy_from_slice(&3u16.to_le_bytes());
        let len_u64 = dup_dyn.len() as u64;
        // PT_LOAD
        dup_dyn[64..68].copy_from_slice(&1u32.to_le_bytes());
        dup_dyn[64 + 32..64 + 40].copy_from_slice(&len_u64.to_le_bytes());
        dup_dyn[64 + 40..64 + 48].copy_from_slice(&len_u64.to_le_bytes());
        // PT_DYNAMIC #1 + PT_DYNAMIC #2
        dup_dyn[64 + 56..64 + 60].copy_from_slice(&2u32.to_le_bytes());
        dup_dyn[64 + 112..64 + 116].copy_from_slice(&2u32.to_le_bytes());
        assert!(parse_elf64_le(&dup_dyn, "bin/dupdyn")
            .unwrap_err()
            .contains("duplicate PT_DYNAMIC"));

        //    h) Overlapping PT_LOAD virtual-address ranges refused.
        let mut overlap = dup_dyn.clone();
        overlap[64 + 56..64 + 60].copy_from_slice(&1u32.to_le_bytes()); // second PT_LOAD at vaddr 0
        overlap[64 + 56 + 32..64 + 56 + 40].copy_from_slice(&64u64.to_le_bytes());
        overlap[64 + 56 + 40..64 + 56 + 48].copy_from_slice(&64u64.to_le_bytes());
        overlap[64 + 112..64 + 116].copy_from_slice(&0x6474_e551u32.to_le_bytes());
        assert!(parse_elf64_le(&overlap, "bin/overlap")
            .unwrap_err()
            .contains("overlapping PT_LOAD"));

        //    i) Cross-segment DT_STRTAB differential (DT_STRTAB + DT_STRSZ crossing PT_LOAD end) refused.
        let mut cross_seg = good_so.clone();
        // Shrink PT_LOAD filesz to stop before end of strtab so DT_STRTAB+DT_STRSZ exceeds PT_LOAD!
        let smaller = (cross_seg.len() - 4) as u64;
        cross_seg[64 + 32..64 + 40].copy_from_slice(&smaller.to_le_bytes());
        assert!(parse_elf64_le(&cross_seg, "lib/cross_seg.so")
            .unwrap_err()
            .contains("single PT_LOAD"));

        // 4. P0-2 full POSIX/BSD ar archive auditor tests:
        //    9-byte fake, header-only, symbol-table-only, non-ELF member, ET_DYN member, wrong-arch ET_REL all refused.
        assert!(audit_ar_archive(b"!<arch>\nX", "lib/fake.a", Some("amd64"), true)
            .unwrap_err()
            .contains("truncated ar member header"));
        assert!(audit_ar_archive(b"!<arch>\n", "lib/empty.a", Some("amd64"), true)
            .unwrap_err()
            .contains("zero object members"));

        let mut sym_only = b"!<arch>\n".to_vec();
        sym_only.extend_from_slice(&make_ar_member("/", b"\x00\x00\x00\x00"));
        assert!(audit_ar_archive(&sym_only, "lib/symonly.a", Some("amd64"), true)
            .unwrap_err()
            .contains("zero object members"));

        let mut non_elf_ar = b"!<arch>\n".to_vec();
        non_elf_ar.extend_from_slice(&make_ar_member("readme.txt/", b"hello"));
        assert!(audit_ar_archive(&non_elf_ar, "lib/text.a", Some("amd64"), true)
            .unwrap_err()
            .contains("non-ELF object member"));

        let mut wrong_arch_ar = b"!<arch>\n".to_vec();
        wrong_arch_ar.extend_from_slice(&make_ar_member("arm.o/", &make_minimal_et_rel(ELF_MACHINE_AARCH64)));
        assert!(audit_ar_archive(&wrong_arch_ar, "lib/arm.a", Some("amd64"), true)
            .unwrap_err()
            .contains("target arch"));

        let mut dyn_in_ar = b"!<arch>\n".to_vec();
        dyn_in_ar.extend_from_slice(&make_ar_member("bad.o/", &good_so));
        assert!(audit_ar_archive(&dyn_in_ar, "lib/dyn.a", Some("aarch64"), true)
            .unwrap_err()
            .contains("ET_REL"));

        // Valid GNU archive (`/` + `//` + ET_REL) and valid BSD archive (`#1/16` + odd-byte aligned ET_REL) pass!
        let mut gnu_ar = b"!<arch>\n".to_vec();
        gnu_ar.extend_from_slice(&make_ar_member("/", b"\x00\x00\x00\x00"));
        gnu_ar.extend_from_slice(&make_ar_member("//", b"long_object_name.o/\n"));
        gnu_ar.extend_from_slice(&make_ar_member("/0", &make_minimal_et_rel(ELF_MACHINE_X86_64)));
        assert_eq!(audit_ar_archive(&gnu_ar, "lib/gnu.a", Some("amd64"), true).unwrap(), 1);

        let mut bsd_ar = b"!<arch>\n".to_vec();
        let mut symdef_body = b"__.SYMDEF\0\0\0\0\0\0\0".to_vec();
        symdef_body.extend_from_slice(&[0u8; 8]);
        bsd_ar.extend_from_slice(&make_ar_member("#1/16", &symdef_body));
        let mut bsd_obj_body = b"my_long_bsd_obj.o\0\0\0".to_vec();
        assert_eq!(bsd_obj_body.len(), 20);
        let mut odd_rel = make_minimal_et_rel(ELF_MACHINE_X86_64);
        odd_rel.push(0); // odd payload length to exercise 2-byte alignment pad
        bsd_obj_body.extend_from_slice(&odd_rel);
        bsd_ar.extend_from_slice(&make_ar_member("#1/20", &bsd_obj_body));
        assert_eq!(audit_ar_archive(&bsd_ar, "lib/bsd.a", Some("amd64"), true).unwrap(), 1);

        // 5. SystemManifest renders and round-trips pure library system recipes and refuses base-system static_libs.
        let mut lib_recipe = Recipe::from_str(
            &format!(
                r#"[package]
id = "org.atrium.system.libatrium"
kind = "system"
version = "0.1.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://github.com/atrium-os/atrium.git"
commit = "{}"
lock_sha256 = "{}"

[toolchain]
layers = ["rust@1.100.0"]
arch = "amd64"

[build]
kind = "cargo"
lib = true
soname = "libatrium.so.0"
bins = []

[output]
libs = ["libatrium.so"]
static_libs = ["libatrium.a"]
"#,
                "a".repeat(40),
                "b".repeat(64),
            ),
            crate::recipe::ValidateOpts::default(),
        )
        .unwrap();
        let digest = format!("sha256:{}", "c".repeat(64));
        let rendered = render_system_manifest_for_arch(&lib_recipe, "amd64", &digest).unwrap();
        let parsed: SystemManifest = toml::from_str(&rendered).unwrap();
        assert!(parsed.system.bins.is_empty());
        assert_eq!(parsed.system.libs, vec!["libatrium.so"]);
        assert_eq!(parsed.system.static_libs, vec!["libatrium.a"]);

        lib_recipe.output.static_libs = vec!["libc.a".into()];
        assert!(render_system_manifest_for_arch(&lib_recipe, "amd64", &digest)
            .unwrap_err()
            .contains("base-system"));

        // 6. P1-8 library-level check: `audit_and_pack_in_tree` refuses mutated `kind = "app"` Recipe with system-only fields.
        let tmp = tempfile::tempdir().unwrap();
        let mut app_recipe = lib_recipe.clone();
        app_recipe.package.kind = "app".into();
        app_recipe.output.static_libs = vec!["libatrium.a".into()];
        assert!(audit_and_pack_in_tree(
            &app_recipe,
            tmp.path(),
            tmp.path(),
            tmp.path(),
            None,
            AuditOpts::default(),
            false,
        )
        .unwrap_err()
        .contains("only allowed when [package].kind = \"system\""));
    }
}
