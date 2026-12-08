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
use std::io::Read;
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
    let (file_count, total_bytes, _seen) =
        audit_bundle_tree_detailed(bundle_dir, opts, required_entries, declared_libs)?;
    Ok((file_count, total_bytes))
}

fn audit_bundle_tree_detailed(
    bundle_dir: &Path,
    opts: AuditOpts,
    required_entries: &BTreeSet<String>,
    declared_libs: &BTreeSet<String>,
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

    // Audit every shared library in the bundle (`lib/*`, `usr/lib/*`, or `*.so*`).
    for rel in &seen_regular_files {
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
        let mut f = opifex::content::open_nofollow(&full)?;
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
        let mut magic = [0u8; 4];
        f.read_exact(&mut magic)
            .map_err(|_| format!("{rel}: shared library too short for ELF header"))?;
        if &magic != b"\x7fELF" {
            return Err(format!(
                "{rel}: shared library missing ELF magic (\\x7fELF)"
            ));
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
    if all_bins.is_empty() {
        return Err("system recipe declares zero binaries".into());
    }
    let primary_entry = format!("bin/{}", all_bins[0]);
    let mut required_entries = BTreeSet::new();
    for bin in &all_bins {
        required_entries.insert(format!("bin/{bin}"));
    }
    let mut declared_libs = BTreeSet::new();
    for lib in &recipe.output.libs {
        declared_libs.insert(format!("lib/{lib}"));
    }
    let mut declared_assets = BTreeSet::new();
    for asset in &recipe.output.assets {
        declared_assets.insert(asset.dst.clone());
    }

    // 2. Hostile output tree audit, returning the exact set of regular files present.
    let (file_count, total_bytes, seen_regular_files) =
        audit_bundle_tree_detailed(bundle_dir, opts, &required_entries, &declared_libs)?;

    // Verify every declared asset exists AND fail closed on ANY undeclared file
    // outside `required_entries ∪ declared_libs ∪ declared_assets`.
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
            && !declared_assets.contains(seen)
        {
            return Err(format!(
                "system package output contains undeclared file {:?} (refused)",
                seen
            ));
        }
    }

    // Verify every declared system binary is executable (via O_NOFOLLOW fstat).
    for req in &required_entries {
        let f = opifex::content::open_nofollow(&bundle_dir.join(req))?;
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
    let effective_arch = arch_override.unwrap_or(recipe.toolchain.arch.as_str());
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
    if bins.is_empty() {
        return Err("system.toml bins must not be empty".into());
    }
    let mut quoted_bins = Vec::with_capacity(bins.len());
    for bin in &bins {
        if !crate::recipe::is_safe_bin_name(bin) {
            return Err(format!("system.toml bin {:?}: unsafe binary name", bin));
        }
        quoted_bins.push(format!("\"{bin}\""));
    }

    let rendered = format!(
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

    // Round-trip verify with strict `deny_unknown_fields` parser.
    let parsed: SystemManifest = toml::from_str(&rendered)
        .map_err(|e| format!("internal error: rendered system.toml failed parse: {e}"))?;
    if parsed.schema != SYSTEM_PKG_SCHEMA
        || parsed.system.id != recipe.package.id
        || parsed.system.version != recipe.package.version
        || parsed.system.arch != arch
        || parsed.system.content != content_digest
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

    let mut target_paths: BTreeSet<&str> = BTreeSet::new();
    for e in required_entries {
        target_paths.insert(e.as_str());
    }
    for l in declared_libs {
        target_paths.insert(l.as_str());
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
}
