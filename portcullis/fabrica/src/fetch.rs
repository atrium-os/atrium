//! Phase 1: Fetch & Verify (zero code execution, hostile-input safe).
//!
//! Stages source trees or verified `.tar` / `.tar.gz` archives and optional
//! vendor trees/archives into a fresh staging directory, verifies `Cargo.lock`
//! and `[[patch]]` SHA-256 digests BEFORE any compiler runs, refuses upstream
//! `.cargo/` configuration injection, applies verified unified patches in pure
//! Rust, and writes Fabrica's authoritative offline `.cargo/config.toml`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::recipe::{
    backend_lockfile_name, is_lower_hex, is_safe_rel_path, validate_url, Recipe, MAX_REL_PATH_BYTES,
};

/// Default hard bounds against archive bombs and hostile trees.
pub const DEFAULT_MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;
/// Default wall-clock timeout for a Phase 1 network fetch (git or `opifex-fetch`).
pub const DEFAULT_FETCH_TIMEOUT_SECS: u64 = 300;
const MAX_PATH_DEPTH: usize = 64;
const MAX_TAR_PATH_LEN: usize = 512;
const MAX_PAX_BYTES: u64 = 64 * 1024;
const MAX_LOCKFILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PATCH_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PATCH_TARGET_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GOT_LINE_BYTES: usize = 4096;
const MAX_FETCH_LOG_BYTES: usize = 256 * 1024;
const MAX_LS_TREE_BYTES: usize = 16 * 1024 * 1024;
const SYSTEM_OPIFEX_FETCH_BIN: &str = "/usr/local/bin/opifex-fetch";
const SYSTEM_PORTCULLIS_BIN: &str = "/usr/local/bin/portcullis";

#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    pub max_archive_bytes: u64,
    pub max_unpacked_bytes: u64,
    pub max_file_bytes: u64,
    pub max_entries: usize,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: DEFAULT_MAX_ARCHIVE_BYTES,
            max_unpacked_bytes: DEFAULT_MAX_UNPACKED_BYTES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

/// Configuration for Phase 1 networked fetching via jailed `opifex-fetch`
/// (or offline mirror `opifex-fetch --dir <mirror>`) and hardened `git`.
#[derive(Debug, Clone)]
pub struct OpifexFetchConfig {
    /// Explicit path to `opifex-fetch` (or a launcher speaking the exact
    /// `opifex::fetch` JSON-line stdin/stdout protocol). Validated strictly
    /// (regular file, executable, no symlinks, not world-writable, no setuid)
    /// before execution.
    pub fetch_cmd: Option<PathBuf>,
    /// Optional local mirror directory passed to `opifex-fetch --dir <mirror>`
    /// for offline/CI tests.
    pub fetch_dir: Option<PathBuf>,
    /// Allow `file://` URLs for local `git` fixture tests ONLY (default `false`;
    /// `opifex-fetch` always requires plain `https://`).
    pub allow_local_file_url: bool,
    /// Wall-clock timeout for a single Phase 1 fetch operation.
    pub timeout: Duration,
}

impl Default for OpifexFetchConfig {
    fn default() -> Self {
        Self {
            fetch_cmd: None,
            fetch_dir: None,
            allow_local_file_url: false,
            timeout: Duration::from_secs(DEFAULT_FETCH_TIMEOUT_SECS),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SourceInput<'a> {
    Dir(&'a Path),
    /// Clean host workspace checkout (skips `.git`, `target`, `scratch`,
    /// `.cargo`, `freebsd-src`, and disk/archive artifacts). Strictly refused
    /// under `--jail` and `rebuild-release`.
    Checkout(&'a Path),
    /// Pre-staged clean read-only source tree (used by `fabrica build-set` so
    /// the monorepo is staged once instead of per recipe). Strictly refused
    /// under `--jail` and `rebuild-release`; copied before patching if the
    /// recipe declares `[[patch]]` entries.
    PreStagedReadOnly(&'a Path),
    Archive(&'a Path),
    /// Fetch pinned archive (`archive_sha256`) via `opifex-fetch` or pinned git
    /// commit (`commit`) via hardened `git`.
    Fetch(&'a OpifexFetchConfig),
}

#[derive(Debug, Clone, Copy)]
pub enum VendorInput<'a> {
    None,
    Dir(&'a Path),
    /// Pre-staged read-only vendor directory (shared across `fabrica build-set`).
    /// Strictly refused under `--jail` and `rebuild-release`.
    PreStagedReadOnly(&'a Path),
    Archive(&'a Path),
    /// Fetch pinned vendor tarball (`vendor_url` + `vendor_sha256`) via `opifex-fetch`.
    Fetch(&'a OpifexFetchConfig),
}

#[derive(Debug, Clone, Copy)]
pub struct StageOpts<'a> {
    pub source: SourceInput<'a>,
    pub vendor: VendorInput<'a>,
    /// Directory containing `[[patch]]` files; required when `recipe.patches` is non-empty.
    pub patch_dir: Option<&'a Path>,
    /// Optional overlay directory containing `recipe.build.manifest` (`atrium.toml`).
    /// When `None`, `recipe.build.manifest` is read strictly from `crate_dir`.
    pub manifest_dir: Option<&'a Path>,
    pub limits: FetchLimits,
}

/// Verified, air-gap-ready inputs staged on disk before Phase 2 starts.
#[derive(Debug, Clone)]
pub struct StagedInputs {
    pub src_dir: PathBuf,
    pub crate_dir: PathBuf,
    pub vendor_dir: PathBuf,
    pub cargo_home: PathBuf,
    pub cargo_config_path: PathBuf,
    /// Path to `atrium.toml` for app/layer/etc. bundles; empty for `kind = "system"`.
    pub manifest_path: PathBuf,
    pub lock_sha256: String,
    pub has_vendor: bool,
    /// True when Phase 1 wrote `<src_dir>/.cargo/config.toml` into a per-recipe
    /// staging directory; false when `src_dir` is a shared read-only checkout.
    pub wrote_src_dot_cargo: bool,
}

/// Execute Phase 1 inside an empty `stage_root`:
/// 1. Stage source (local dir, workspace checkout, pre-staged tree, verified tar, hardened `git` commit, or `opifex-fetch` verified tar).
/// 2. Stage vendor (optional local dir, pre-staged tree, verified tar, or `opifex-fetch` verified tar).
/// 3. Verify primary backend lockfile AND every `[[build.extra_crates]]` `Cargo.lock` SHA-256.
/// 4. Verify and apply every `[[patch]]` in order (pure Rust unified diff) and re-verify lockfiles.
/// 5. For non-`system` packages, verify `atrium.toml` exists as a regular non-symlink file; for `kind = "system"`, verify `manifest` is empty.
/// 6. For Cargo builds, write Fabrica's offline `.cargo/config.toml` pointing `crates-io` to `vendor/`.
pub fn stage_inputs(
    recipe: &Recipe,
    stage_root: &Path,
    opts: StageOpts<'_>,
) -> Result<StagedInputs, String> {
    let root_meta = fs::symlink_metadata(stage_root)
        .map_err(|e| format!("{}: {e}", stage_root.display()))?;
    if !root_meta.file_type().is_dir() {
        return Err(format!(
            "{}: stage root must be a real directory",
            stage_root.display()
        ));
    }

    let cargo_home = stage_root.join("cargo_home");
    create_dir_strict(&cargo_home, 0o700)?;

    // 1. Stage source tree (forbidding upstream `.cargo/` config injection).
    let (src_dir, src_is_shared_ro) = match opts.source {
        SourceInput::Dir(dir) => {
            let dst = stage_root.join("src");
            create_dir_strict(&dst, 0o755)?;
            copy_dir_nofollow(dir, &dst, opts.limits, true)?;
            (dst, false)
        }
        SourceInput::Checkout(repo_root) => {
            let dst = stage_root.join("src");
            create_dir_strict(&dst, 0o755)?;
            stage_workspace_checkout(repo_root, &dst, opts.limits)?;
            (dst, false)
        }
        SourceInput::PreStagedReadOnly(shared_src) => {
            let sm = fs::symlink_metadata(shared_src)
                .map_err(|e| format!("{}: {e}", shared_src.display()))?;
            if sm.file_type().is_symlink() || !sm.file_type().is_dir() {
                return Err(format!(
                    "{}: pre-staged source must be a real directory (not a symlink)",
                    shared_src.display()
                ));
            }
            if fs::symlink_metadata(shared_src.join(".cargo")).is_ok() {
                return Err(format!(
                    "{}: pre-staged source contains forbidden .cargo/ directory",
                    shared_src.display()
                ));
            }
            if !recipe.patches.is_empty() {
                // Recipes with patches need an isolated writable copy so patching
                // never mutates the shared tree.
                let dst = stage_root.join("src");
                create_dir_strict(&dst, 0o755)?;
                copy_dir_nofollow(shared_src, &dst, opts.limits, true)?;
                (dst, false)
            } else {
                (shared_src.to_path_buf(), true)
            }
        }
        SourceInput::Archive(archive_path) => {
            let dst = stage_root.join("src");
            create_dir_strict(&dst, 0o755)?;
            let expected = recipe.source.archive_sha256.as_deref().ok_or_else(|| {
                "staging a source archive requires [source].archive_sha256 in recipe.toml"
                    .to_string()
            })?;
            extract_verified_tar(archive_path, expected, &dst, opts.limits, true)?;
            (dst, false)
        }
        SourceInput::Fetch(cfg) => {
            let dst = stage_root.join("src");
            create_dir_strict(&dst, 0o755)?;
            if let Some(expected_sha) = recipe.source.archive_sha256.as_deref() {
                fetch_via_opifex_fetch(
                    &recipe.source.url,
                    expected_sha,
                    &dst,
                    opts.limits,
                    true,
                    cfg,
                )?;
            } else if let Some(commit) = recipe.source.commit.as_deref() {
                fetch_git_commit(
                    &recipe.source.url,
                    commit,
                    &dst,
                    opts.limits,
                    cfg.allow_local_file_url,
                    cfg.timeout,
                )?;
            } else {
                return Err(
                    "Phase 1 fetch requires [source].archive_sha256 or [source].commit".into(),
                );
            }
            (dst, false)
        }
    };

    // 2. Stage vendor tree (optional, fail-closed when pinned in recipe).
    let (vendor_dir, has_vendor) = match opts.vendor {
        VendorInput::None => {
            if recipe.source.vendor_sha256.is_some() {
                return Err(
                    "recipe specifies [source].vendor_sha256 but no vendor input was supplied"
                        .into(),
                );
            }
            let dst = stage_root.join("vendor");
            create_dir_strict(&dst, 0o755)?;
            (dst, false)
        }
        VendorInput::Dir(dir) => {
            let dst = stage_root.join("vendor");
            create_dir_strict(&dst, 0o755)?;
            copy_dir_nofollow(dir, &dst, opts.limits, false)?;
            (dst, true)
        }
        VendorInput::PreStagedReadOnly(shared_vendor) => {
            let vm = fs::symlink_metadata(shared_vendor)
                .map_err(|e| format!("{}: {e}", shared_vendor.display()))?;
            if vm.file_type().is_symlink() || !vm.file_type().is_dir() {
                return Err(format!(
                    "{}: pre-staged vendor must be a real directory (not a symlink)",
                    shared_vendor.display()
                ));
            }
            (shared_vendor.to_path_buf(), true)
        }
        VendorInput::Archive(archive_path) => {
            let dst = stage_root.join("vendor");
            create_dir_strict(&dst, 0o755)?;
            let expected = recipe.source.vendor_sha256.as_deref().ok_or_else(|| {
                "staging a vendor archive requires [source].vendor_sha256 in recipe.toml"
                    .to_string()
            })?;
            extract_verified_tar(archive_path, expected, &dst, opts.limits, false)?;
            (dst, true)
        }
        VendorInput::Fetch(cfg) => {
            let dst = stage_root.join("vendor");
            create_dir_strict(&dst, 0o755)?;
            let has = match (&recipe.source.vendor_url, &recipe.source.vendor_sha256) {
                (Some(url), Some(sha)) => {
                    fetch_via_opifex_fetch(url, sha, &dst, opts.limits, false, cfg)?;
                    true
                }
                (None, None) => false,
                _ => {
                    return Err(
                        "recipe [source].vendor_url and vendor_sha256 must be paired".into(),
                    );
                }
            };
            (dst, has)
        }
    };

    // Resolve optional subdir strictly without following symlinks.
    let crate_dir = match &recipe.source.subdir {
        Some(sub) => resolve_safe_subdir(&src_dir, sub)?,
        None => src_dir.clone(),
    };

    // 3. Verify primary backend lockfile (`Cargo.lock`, `CMakeLists.txt`, or `meson.build`)
    //    AND every `[[build.extra_crates]]` `Cargo.lock` SHA-256 BEFORE applying
    //    patches or running any compiler.
    let lockfile_name = backend_lockfile_name(&recipe.build.kind)?;
    let lock_path = crate_dir.join(lockfile_name);
    let lock_bytes = opifex::content::read_regular_nofollow(&lock_path, MAX_LOCKFILE_BYTES)
        .map_err(|e| format!("failed to read {lockfile_name}: {e}"))?;
    let actual_lock_sha = sha256_hex(&lock_bytes);
    if actual_lock_sha != recipe.source.lock_sha256 {
        return Err(format!(
            "{lockfile_name} SHA-256 mismatch: expected {}, got {}",
            recipe.source.lock_sha256, actual_lock_sha
        ));
    }

    let mut extra_lock_paths: Vec<(PathBuf, &str, &str)> =
        Vec::with_capacity(recipe.build.extra_crates.len());
    for extra in &recipe.build.extra_crates {
        let extra_dir = resolve_safe_subdir(&src_dir, &extra.subdir)?;
        let extra_lock = extra_dir.join("Cargo.lock");
        let extra_bytes = opifex::content::read_regular_nofollow(&extra_lock, MAX_LOCKFILE_BYTES)
            .map_err(|e| {
                format!(
                    "failed to read extra_crates {:?} Cargo.lock: {e}",
                    extra.subdir
                )
            })?;
        let actual_extra_sha = sha256_hex(&extra_bytes);
        if actual_extra_sha != extra.lock_sha256 {
            return Err(format!(
                "extra_crates {:?} Cargo.lock SHA-256 mismatch: expected {}, got {}",
                extra.subdir, extra.lock_sha256, actual_extra_sha
            ));
        }
        extra_lock_paths.push((extra_lock, extra.subdir.as_str(), extra.lock_sha256.as_str()));
    }

    // 4. Verify every [[patch]] SHA-256 before applying.
    if !recipe.patches.is_empty() {
        let patch_base = opts.patch_dir.ok_or_else(|| {
            "recipe declares [[patch]] entries but no patch directory was supplied".to_string()
        })?;
        for patch in &recipe.patches {
            let patch_path = resolve_safe_rel_file(patch_base, &patch.path)?;
            let patch_bytes = opifex::content::read_regular_nofollow(&patch_path, MAX_PATCH_BYTES)
                .map_err(|e| format!("patch {:?}: {e}", patch.path))?;
            let actual = sha256_hex(&patch_bytes);
            if actual != patch.sha256 {
                return Err(format!(
                    "patch {:?} SHA-256 mismatch: expected {}, got {}",
                    patch.path, patch.sha256, actual
                ));
            }
            let patch_text = std::str::from_utf8(&patch_bytes)
                .map_err(|_| format!("patch {:?}: not valid UTF-8", patch.path))?;
            apply_unified_patch_safe(&crate_dir, patch_text)
                .map_err(|e| format!("patch {:?}: {e}", patch.path))?;
        }
        // Re-verify primary and extra Cargo.lock files were not altered by any patch.
        if recipe.build.kind == "cargo" {
            let lock_after = opifex::content::read_regular_nofollow(&lock_path, MAX_LOCKFILE_BYTES)?;
            if sha256_hex(&lock_after) != recipe.source.lock_sha256 {
                return Err("Cargo.lock changed after applying patches (refused)".into());
            }
            for (extra_lock, subdir, expected_sha) in &extra_lock_paths {
                let after =
                    opifex::content::read_regular_nofollow(extra_lock, MAX_LOCKFILE_BYTES)?;
                if sha256_hex(&after) != *expected_sha {
                    return Err(format!(
                        "extra_crates {:?} Cargo.lock changed after applying patches (refused)",
                        subdir
                    ));
                }
            }
        }
    }

    // 5. For `kind == "system"`, enforce empty manifest and skip `atrium.toml`.
    //    For all other kinds, verify `atrium.toml` exists as a regular non-symlink file.
    let manifest_path = if recipe.package.kind == "system" {
        if !recipe.build.manifest.is_empty() {
            return Err(format!(
                "[build].manifest {:?} must be empty for kind = \"system\"",
                recipe.build.manifest
            ));
        }
        PathBuf::new()
    } else {
        let manifest_base = opts.manifest_dir.unwrap_or(&crate_dir);
        let mp = resolve_safe_rel_file(manifest_base, &recipe.build.manifest)?;
        let _ = opifex::content::read_regular_nofollow(&mp, opifex::content::MAX_MANIFEST)
            .map_err(|e| format!("build.manifest {:?}: {e}", recipe.build.manifest))?;
        mp
    };

    // 6. For Cargo builds, write authoritative offline Cargo configuration
    //    pointing crates-io strictly to the verified vendor directory (even if
    //    empty, preventing any network access).
    let cargo_config_path = cargo_home.join("config.toml");
    let mut wrote_src_dot_cargo = false;
    if recipe.build.kind == "cargo" {
        let config_text = render_offline_cargo_config(&vendor_dir)?;
        write_file_excl_nofollow(&cargo_config_path, config_text.as_bytes(), 0o444)?;

        // Also place Fabrica's offline config at `<src_dir>/.cargo/config.toml`
        // when staging into an isolated per-recipe `src_dir` (safe because Phase 1
        // rejected/skipped any upstream `.cargo/`). For shared read-only checkouts,
        // `CARGO_HOME/config.toml` is authoritative and `src_dir/.cargo` stays absent.
        if !src_is_shared_ro {
            let src_dot_cargo = src_dir.join(".cargo");
            create_dir_strict(&src_dot_cargo, 0o755)?;
            write_file_excl_nofollow(
                &src_dot_cargo.join("config.toml"),
                config_text.as_bytes(),
                0o444,
            )?;
            wrote_src_dot_cargo = true;
        }
    }

    Ok(StagedInputs {
        src_dir,
        crate_dir,
        vendor_dir,
        cargo_home,
        cargo_config_path,
        manifest_path,
        lock_sha256: actual_lock_sha,
        has_vendor,
        wrote_src_dot_cargo,
    })
}

/// Render an offline `.cargo/config.toml` after validating that `vendor_dir`
/// contains no TOML-breaking or control characters (refuses rather than escapes).
pub fn render_offline_cargo_config(vendor_dir: &Path) -> Result<String, String> {
    let dir_str = vendor_dir
        .to_str()
        .ok_or_else(|| "vendor directory path is not valid UTF-8".to_string())?;
    if dir_str.is_empty()
        || dir_str.len() > 1024
        || !dir_str.starts_with('/')
        || dir_str
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || matches!(b, b'"' | b'\\' | b'\''))
    {
        return Err(format!(
            "vendor directory path {:?} contains characters refused by offline config renderer",
            dir_str
        ));
    }
    Ok(format!(
        "# Generated by Fabrica (air-gapped offline vendoring)\n\
         [net]\n\
         offline = true\n\
         \n\
         [source.crates-io]\n\
         replace-with = \"fabrica-vendor\"\n\
         \n\
         [source.fabrica-vendor]\n\
         directory = \"{dir_str}\"\n"
    ))
}

/// SHA-256 lowercase hex of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    opifex::content::hex(&Sha256::digest(bytes))
}

fn open_and_hash_tar(
    archive_path: &Path,
    limits: FetchLimits,
) -> Result<(fs::File, String, [u8; 2], usize), String> {
    let mut file = opifex::content::open_nofollow(archive_path)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", archive_path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", archive_path.display()));
    }
    if meta.len() > limits.max_archive_bytes {
        return Err(format!(
            "{}: archive exceeds max_archive_bytes ({} > {})",
            archive_path.display(),
            meta.len(),
            limits.max_archive_bytes
        ));
    }

    // Hash the already-opened file descriptor before parsing any byte.
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total_read = 0u64;
    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", archive_path.display()))?;
        if n == 0 {
            break;
        }
        if magic_len < 2 {
            let take = (2 - magic_len).min(n);
            magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
            magic_len += take;
        }
        total_read = total_read
            .checked_add(n as u64)
            .ok_or_else(|| "archive byte count overflow".to_string())?;
        if total_read > limits.max_archive_bytes {
            return Err(format!(
                "{}: archive exceeds max_archive_bytes ({})",
                archive_path.display(),
                limits.max_archive_bytes
            ));
        }
        hasher.update(&buf[..n]);
    }

    let got_sha = opifex::content::hex(&hasher.finalize());
    Ok((file, got_sha, magic, magic_len))
}

/// Stream-hash a regular non-symlink file and verify its SHA-256 matches
/// `expected_sha256` BEFORE extracting it as `.tar` or `.tar.gz`.
pub fn extract_verified_tar(
    archive_path: &Path,
    expected_sha256: &str,
    dest: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    let (file, got_sha, magic, magic_len) = open_and_hash_tar(archive_path, limits)?;
    if got_sha != expected_sha256 {
        return Err(format!(
            "{}: SHA-256 mismatch before extraction (expected {expected_sha256}, got {got_sha})",
            archive_path.display()
        ));
    }

    // Rewind the same file descriptor (eliminates TOCTOU between verify and extract).
    extract_tar_from_verified_fd(
        file,
        &archive_path.display().to_string(),
        magic,
        magic_len,
        dest,
        limits,
        forbid_dot_cargo,
    )
}

/// Stream-hash a local `.tar`/`.tar.gz` via `open_nofollow`, verify every
/// optional pinned `expected_shas` digest BEFORE extracting, and extract from
/// the exact same file descriptor (zero TOCTOU). Used for host `build-set`
/// shared vendor archives.
pub(crate) fn extract_local_tar_with_pins(
    archive_path: &Path,
    expected_shas: &[(&str, &str)],
    dest: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(String, usize, u64), String> {
    let (file, got_sha, magic, magic_len) = open_and_hash_tar(archive_path, limits)?;
    for (recipe_id, expected) in expected_shas {
        if got_sha != *expected {
            return Err(format!(
                "{}: vendor archive SHA-256 mismatch for {recipe_id} (expected {expected}, got {got_sha})",
                archive_path.display()
            ));
        }
    }
    let (entries, bytes) = extract_tar_from_verified_fd(
        file,
        &archive_path.display().to_string(),
        magic,
        magic_len,
        dest,
        limits,
        forbid_dot_cargo,
    )?;
    Ok((got_sha, entries, bytes))
}

/// Extract a `.tar` or `.tar.gz` from an ALREADY SHA-256-verified, open regular
/// file descriptor by rewinding that exact fd (zero TOCTOU).
fn extract_tar_from_verified_fd(
    mut file: fs::File,
    label: &str,
    magic: [u8; 2],
    magic_len: usize,
    dest: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("{label}: seek failed: {e}"))?;

    let is_gzip = magic_len == 2 && magic == [0x1f, 0x8b];
    if is_gzip {
        // Bound the decompressed tar stream itself against gzip bombs.
        let header_slack = (limits.max_entries as u64)
            .saturating_mul(1024)
            .saturating_add(1024 * 1024);
        let max_stream = limits.max_unpacked_bytes.saturating_add(header_slack);
        let limited_in = file.take(limits.max_archive_bytes);
        let gz = GzDecoder::new(limited_in);
        let mut bounded_stream = gz.take(max_stream.saturating_add(1));
        let res = extract_tar_stream(&mut bounded_stream, dest, limits, forbid_dot_cargo)?;
        if bounded_stream.limit() == 0 {
            return Err("tar.gz stream exceeded decompressed byte ceiling (bomb protection)".into());
        }
        Ok(res)
    } else {
        let mut bounded_stream = file.take(limits.max_archive_bytes);
        extract_tar_stream(&mut bounded_stream, dest, limits, forbid_dot_cargo)
    }
}

/// Enforce safe ancestor directory invariants on a canonicalized path `canon`:
/// - refuses symlink ancestors;
/// - refuses ANY world-writable immediate parent (`depth == 0`, even sticky `/tmp`);
/// - refuses world-writable non-sticky higher ancestors (`depth >= 1`);
/// - when `euid == 0`, enforces root ownership (`uid == 0`) and non-group-writable
///   (`mode & 0o020 == 0`) on EVERY ancestor (`depth >= 0`).
pub(crate) fn check_safe_ancestors(canon: &Path, label: &str) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    for (depth, anc) in canon.ancestors().skip(1).enumerate() {
        let pm = fs::symlink_metadata(anc)
            .map_err(|e| format!("{label} ancestor {}: {e}", anc.display()))?;
        if pm.file_type().is_symlink() {
            return Err(format!(
                "{label} {}: refusing symlinked ancestor {}",
                canon.display(),
                anc.display()
            ));
        }
        let pmode = pm.mode();
        if depth == 0 && pmode & 0o002 != 0 {
            return Err(format!(
                "{label} {}: refusing world-writable immediate parent {} (mode {:04o})",
                canon.display(),
                anc.display(),
                pmode & 0o7777
            ));
        }
        if depth >= 1 && (pmode & 0o002 != 0) && (pmode & 0o1000 == 0) {
            return Err(format!(
                "{label} {}: refusing world-writable non-sticky ancestor {} (mode {:04o})",
                canon.display(),
                anc.display(),
                pmode & 0o7777
            ));
        }
        if euid == 0 {
            if pm.uid() != 0 {
                return Err(format!(
                    "{label} {}: ancestor {} must be root-owned when invoked as root (uid={})",
                    canon.display(),
                    anc.display(),
                    pm.uid()
                ));
            }
            if (pmode & 0o020 != 0) && (pmode & 0o1000 == 0 || depth == 0) {
                return Err(format!(
                    "{label} {}: refusing group-writable ancestor {} when invoked as root (mode {:04o})",
                    canon.display(),
                    anc.display(),
                    pmode & 0o7777
                ));
            }
        }
    }
    Ok(())
}

/// Strictly validate an external helper binary path (`opifex-fetch`, `git`, `portcullis`)
/// before executing it: refuses bare names without `/`, symlinks, non-regular files,
/// world-writable files, setuid/setgid binaries, non-executable files, world-writable
/// immediate parent (even sticky), world-writable non-sticky ancestors, and
/// non-root-owned or group-writable binaries/ancestors when invoked as root.
pub fn validate_exec_binary(p: &Path, label: &str) -> Result<PathBuf, String> {
    let raw = p
        .to_str()
        .ok_or_else(|| format!("{label}: binary path is not valid UTF-8"))?;
    if raw.is_empty() {
        return Err(format!("{label}: binary path must not be empty"));
    }
    if !raw.contains('/') {
        return Err(format!(
            "{label} {raw:?}: explicit path containing `/` is required (refusing $PATH lookup)"
        ));
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("{label}: binary path contains control characters"));
    }
    let meta = fs::symlink_metadata(p)
        .map_err(|e| format!("{label} {}: {e}", p.display()))?;
    check_exec_binary_meta(p, &meta, label)?;

    let canon = fs::canonicalize(p)
        .map_err(|e| format!("{label} {}: {e}", p.display()))?;
    if !canon.is_absolute() {
        return Err(format!(
            "{label} {} did not resolve to an absolute path",
            p.display()
        ));
    }
    let canon_meta = fs::symlink_metadata(&canon)
        .map_err(|e| format!("{label} {}: {e}", canon.display()))?;
    check_exec_binary_meta(&canon, &canon_meta, label)?;
    if (canon_meta.dev(), canon_meta.ino()) != (meta.dev(), meta.ino()) {
        return Err(format!(
            "{label} {} changed during verification",
            p.display()
        ));
    }
    check_safe_ancestors(&canon, label)?;
    Ok(canon)
}

fn check_exec_binary_meta(p: &Path, meta: &fs::Metadata, label: &str) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!("{label} {}: symlinks are refused", p.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("{label} {}: not a regular file", p.display()));
    }
    let mode = meta.mode();
    if mode & 0o002 != 0 {
        return Err(format!(
            "{label} {}: refusing world-writable binary (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    if mode & 0o6000 != 0 {
        return Err(format!(
            "{label} {}: refusing setuid/setgid binary (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    if mode & 0o111 == 0 {
        return Err(format!(
            "{label} {}: binary is not executable (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        if meta.uid() != 0 {
            return Err(format!(
                "{label} {}: must be root-owned when invoked as root",
                p.display()
            ));
        }
        if mode & 0o020 != 0 {
            return Err(format!(
                "{label} {}: refusing group-writable binary when invoked as root",
                p.display()
            ));
        }
    }
    Ok(())
}

/// Hardened `-c key=val` config flags passed to EVERY Phase 1 `git` invocation
/// using a fail-closed protocol allowlist (`protocol.allow=never` +
/// `protocol.https.allow=always`, plus `protocol.file.allow=always` ONLY when
/// explicit local-test opt-in `allow_local_file_url` is enabled).
pub fn git_hardened_config_args(allow_local_file_url: bool) -> Vec<String> {
    let mut pairs: Vec<&str> = vec![
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "core.symlinks=false",
        "core.autocrlf=false",
        "core.attributesfile=/dev/null",
        "core.sshCommand=/usr/bin/false",
        "core.protectHFS=true",
        "core.protectNTFS=true",
        "protocol.allow=never",
        "protocol.https.allow=always",
        "http.followRedirects=initial",
        "http.sslVerify=true",
        "credential.helper=",
        "submodule.recurse=false",
        "transfer.fsckObjects=true",
        "fetch.fsckObjects=true",
        "gc.auto=0",
        "maintenance.auto=false",
        "filter.lfs.smudge=",
        "filter.lfs.clean=",
        "filter.lfs.process=",
        "filter.lfs.required=false",
    ];
    if allow_local_file_url {
        pairs.push("protocol.file.allow=always");
    }
    let mut args = Vec::with_capacity(pairs.len() * 2);
    for kv in pairs {
        args.push("-c".into());
        args.push(kv.into());
    }
    args
}

fn resolve_system_git() -> Result<PathBuf, String> {
    for cand in ["/usr/bin/git", "/usr/local/bin/git", "/bin/git"] {
        let p = Path::new(cand);
        match fs::symlink_metadata(p) {
            Ok(_) => return validate_exec_binary(p, "git"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("git {cand}: {e}")),
        }
    }
    Err("git binary not found in /usr/bin, /usr/local/bin, or /bin".into())
}

fn kill_child_process_group(child: &mut std::process::Child) {
    if let Ok(pgid) = i32::try_from(child.id()) {
        if pgid > 0 {
            // SAFETY: `process_group(0)` placed `child` in its own process group
            // with PGID == child.id() (`pgid > 0`), and we have not yet waited
            // on `child` so the PID/PGID cannot be recycled.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn drain_bounded_bytes<R: Read>(pipe: Option<R>, max_bytes: usize) -> (Vec<u8>, bool) {
    let Some(mut r) = pipe else {
        return (Vec::new(), false);
    };
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = max_bytes.saturating_sub(out.len());
                if room > 0 {
                    let take = n.min(room);
                    out.extend_from_slice(&buf[..take]);
                }
                if n > room {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (out, truncated)
}

fn run_git_bounded(
    git_bin: &Path,
    home_dir: &Path,
    tmp_dir: &Path,
    args: &[String],
    deadline: Instant,
    max_stdout: usize,
) -> Result<(Vec<u8>, String), String> {
    let rem = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| "Phase 1 git fetch exceeded wall-clock timeout".to_string())?;
    let mut cmd = Command::new(git_bin);
    cmd.env_clear();
    cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    cmd.env("HOME", home_dir);
    cmd.env("TMPDIR", tmp_dir);
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_LFS_SKIP_SMUDGE", "1");
    cmd.env("GIT_ASKPASS", "/usr/bin/false");
    cmd.env("LC_ALL", "C");
    cmd.env("TZ", "UTC");
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", git_bin.display()))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_t = thread::spawn(move || drain_bounded_bytes(stdout_pipe, max_stdout));
    let stderr_t = thread::spawn(move || drain_bounded_bytes(stderr_pipe, MAX_FETCH_LOG_BYTES));

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= rem || Instant::now() >= deadline {
                    kill_child_process_group(&mut child);
                    let _ = stdout_t.join();
                    let _ = stderr_t.join();
                    return Err("Phase 1 git fetch exceeded wall-clock timeout".into());
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                kill_child_process_group(&mut child);
                let _ = stdout_t.join();
                let _ = stderr_t.join();
                return Err(format!("wait on git failed: {e}"));
            }
        }
    };

    let (stdout_bytes, stdout_trunc) = stdout_t.join().unwrap_or_default();
    let (stderr_bytes, _) = stderr_t.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    if !status.success() {
        return Err(format!(
            "git failed (exit {:?}): {}",
            status.code(),
            stderr.trim()
        ));
    }
    if stdout_trunc {
        return Err(format!("git stdout exceeded {max_stdout} byte bound"));
    }
    Ok((stdout_bytes, stderr))
}

/// Phase 1 hardened pinned-commit git fetch.
///
/// Invokes `git` via `Command::arg` (NEVER `sh -c`) with scrubbed env,
/// `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.symlinks=false`,
/// `protocol.file.allow=never` (unless explicit local-test opt-in
/// `allow_local_file_url`), `submodule.recurse=false`, disabled smudge/process
/// filters, `--` terminators, and a separate `--git-dir` so `.git` never enters
/// the staged tree. Verifies `HEAD` equals exact 40-hex `commit`, rejects git
/// symlinks (`120000`) and submodules (`160000`), and copies into immutable
/// `dest` via [`copy_dir_nofollow`].
pub fn fetch_git_commit(
    url: &str,
    commit: &str,
    dest: &Path,
    limits: FetchLimits,
    allow_local_file_url: bool,
    timeout: Duration,
) -> Result<(usize, u64), String> {
    validate_url(url, allow_local_file_url).map_err(|e| format!("git source URL: {e}"))?;
    if url.starts_with('-') {
        return Err("git source URL must not start with `-`".into());
    }
    if !is_lower_hex(commit, 40) {
        return Err(format!(
            "git commit {:?}: must be exact 40 lowercase hex characters",
            commit
        ));
    }
    let dest_meta =
        fs::symlink_metadata(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    if !dest_meta.file_type().is_dir() {
        return Err(format!(
            "{}: destination must be an existing real directory",
            dest.display()
        ));
    }

    let git_bin = resolve_system_git()?;
    let tmp = tempfile::Builder::new()
        .prefix("fabrica-git-")
        .tempdir()
        .map_err(|e| format!("create git temp dir: {e}"))?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod git temp dir: {e}"))?;

    let home_dir = tmp.path().join("home");
    let tmp_dir = tmp.path().join("tmp");
    let git_dir = tmp.path().join("repo.git");
    let work_tree = tmp.path().join("tree");
    create_dir_strict(&home_dir, 0o700)?;
    create_dir_strict(&tmp_dir, 0o700)?;
    create_dir_strict(&git_dir, 0o700)?;
    create_dir_strict(&work_tree, 0o755)?;

    let git_dir_str = git_dir
        .to_str()
        .ok_or_else(|| "git temp dir is not UTF-8".to_string())?
        .to_string();
    let work_tree_str = work_tree
        .to_str()
        .ok_or_else(|| "git worktree dir is not UTF-8".to_string())?
        .to_string();

    let hardened = git_hardened_config_args(allow_local_file_url);
    let deadline = Instant::now() + timeout;

    // 1. Initialize an empty bare git-dir with empty template (zero hooks).
    let mut init_args = hardened.clone();
    init_args.extend([
        "init".into(),
        "--bare".into(),
        "--template=".into(),
        "--".into(),
        git_dir_str.clone(),
    ]);
    let _ = run_git_bounded(
        &git_bin,
        &home_dir,
        &tmp_dir,
        &init_args,
        deadline,
        MAX_FETCH_LOG_BYTES,
    )?;

    // 2. Fetch pinned commit with `--` terminator (fall back to fetching refs
    //    when a server/local bare repo does not allow unadvertised SHA wants).
    let mut fetch_exact = hardened.clone();
    fetch_exact.extend([
        format!("--git-dir={git_dir_str}"),
        "fetch".into(),
        "--no-tags".into(),
        "--no-recurse-submodules".into(),
        "--depth=1".into(),
        "--".into(),
        url.to_string(),
        commit.to_string(),
    ]);
    if run_git_bounded(
        &git_bin,
        &home_dir,
        &tmp_dir,
        &fetch_exact,
        deadline,
        MAX_FETCH_LOG_BYTES,
    )
    .is_err()
    {
        let mut fetch_refs = hardened.clone();
        fetch_refs.extend([
            format!("--git-dir={git_dir_str}"),
            "fetch".into(),
            "--no-tags".into(),
            "--no-recurse-submodules".into(),
            "--".into(),
            url.to_string(),
            "+refs/heads/*:refs/remotes/origin/*".into(),
            "+refs/tags/*:refs/tags/*".into(),
        ]);
        let _ = run_git_bounded(
            &git_bin,
            &home_dir,
            &tmp_dir,
            &fetch_refs,
            deadline,
            MAX_FETCH_LOG_BYTES,
        )
        .map_err(|e| format!("git fetch {url} ({commit}) failed: {e}"))?;
    }

    // 3. Verify the requested commit object exists and resolves to the exact 40-hex SHA.
    let mut verify_obj = hardened.clone();
    verify_obj.extend([
        format!("--git-dir={git_dir_str}"),
        "rev-parse".into(),
        "--verify".into(),
        format!("{commit}^{{commit}}"),
    ]);
    let (obj_out, _) = run_git_bounded(
        &git_bin,
        &home_dir,
        &tmp_dir,
        &verify_obj,
        deadline,
        MAX_FETCH_LOG_BYTES,
    )
    .map_err(|e| format!("git commit {commit} not found in fetched repository: {e}"))?;
    let resolved_obj = std::str::from_utf8(&obj_out)
        .map_err(|_| "git rev-parse output is not valid UTF-8".to_string())?
        .trim();
    if resolved_obj != commit {
        return Err(format!(
            "git commit verification failed: expected {commit}, resolved {resolved_obj}"
        ));
    }

    // 4. Inspect git tree before checkout: refuse committed symlinks (`120000`)
    //    and submodules (`160000`) even with core.symlinks=false.
    let mut ls_args = hardened.clone();
    ls_args.extend([
        format!("--git-dir={git_dir_str}"),
        "ls-tree".into(),
        "-r".into(),
        "-z".into(),
        commit.to_string(),
        "--".into(),
    ]);
    let (tree_bytes, _) = run_git_bounded(
        &git_bin,
        &home_dir,
        &tmp_dir,
        &ls_args,
        deadline,
        MAX_LS_TREE_BYTES,
    )?;
    for rec in tree_bytes.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let rec_str = std::str::from_utf8(rec)
            .map_err(|_| "git ls-tree contains non-UTF-8 path".to_string())?;
        let Some((meta_part, path_part)) = rec_str.split_once('\t') else {
            return Err(format!(
                "git ls-tree returned malformed record without tab separator: {:?}",
                rec_str.chars().take(128).collect::<String>()
            ));
        };
        let mode = meta_part.split(' ').next().unwrap_or("");
        match mode {
            "100644" | "100755" => {}
            "120000" => {
                return Err(format!(
                    "git commit {commit} contains symlink entry {path_part:?} (refused)"
                ));
            }
            "160000" => {
                return Err(format!(
                    "git commit {commit} contains git submodule entry {path_part:?} (refused)"
                ));
            }
            other => {
                return Err(format!(
                    "git commit {commit} contains non-regular tree entry {path_part:?} with mode {other:?} (refused)"
                ));
            }
        }
    }

    // 5. Checkout into the clean worktree (`--git-dir` stays outside `work_tree`).
    let mut checkout_args = hardened.clone();
    checkout_args.extend([
        format!("--git-dir={git_dir_str}"),
        format!("--work-tree={work_tree_str}"),
        "checkout".into(),
        "--detach".into(),
        "--force".into(),
        commit.to_string(),
    ]);
    let _ = run_git_bounded(
        &git_bin,
        &home_dir,
        &tmp_dir,
        &checkout_args,
        deadline,
        MAX_FETCH_LOG_BYTES,
    )?;

    // 6. Verify checked-out HEAD equals exact 40-hex commit.
    let mut head_args = hardened;
    head_args.extend([
        format!("--git-dir={git_dir_str}"),
        "rev-parse".into(),
        "--verify".into(),
        "HEAD^{commit}".into(),
    ]);
    let (head_out, _) = run_git_bounded(
        &git_bin,
        &home_dir,
        &tmp_dir,
        &head_args,
        deadline,
        MAX_FETCH_LOG_BYTES,
    )?;
    let head_sha = std::str::from_utf8(&head_out)
        .map_err(|_| "git rev-parse HEAD is not UTF-8".to_string())?
        .trim();
    if head_sha != commit {
        return Err(format!(
            "git checked-out HEAD mismatch: expected {commit}, got {head_sha}"
        ));
    }

    // 7. Copy clean worktree into immutable staging via symlink-refusing,
    //    upstream-.cargo/-refusing copier.
    copy_dir_nofollow(&work_tree, dest, limits, true)
}

/// Strictly validate a `--fetch-dir <mirror>` directory path: rejects leading `-`,
/// `..` traversal, control characters, symlinks, non-directories, world-writable
/// directories, and unsafe ancestors (including non-root-owned when `euid == 0`).
pub fn validate_fetch_dir(dir: &Path) -> Result<PathBuf, String> {
    let dir_str = dir
        .to_str()
        .ok_or_else(|| "fetch-dir path is not valid UTF-8".to_string())?;
    if dir_str.is_empty()
        || dir_str.starts_with('-')
        || dir_str.bytes().any(|b| b < 0x20 || b == 0x7f)
        || dir_str.split('/').any(|c| c == "..")
    {
        return Err(format!(
            "fetch-dir {dir_str:?}: must be a clean directory path without leading `-`, `..`, or control characters"
        ));
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("fetch-dir {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "fetch-dir {}: symlinks are refused",
            dir.display()
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "fetch-dir {}: must be a real directory",
            dir.display()
        ));
    }
    let mode = meta.mode();
    if mode & 0o002 != 0 {
        return Err(format!(
            "fetch-dir {}: refusing world-writable directory (mode {:04o})",
            dir.display(),
            mode & 0o7777
        ));
    }
    let canon = fs::canonicalize(dir)
        .map_err(|e| format!("fetch-dir {}: {e}", dir.display()))?;
    let canon_meta = fs::symlink_metadata(&canon)
        .map_err(|e| format!("fetch-dir {}: {e}", canon.display()))?;
    if !canon_meta.file_type().is_dir()
        || (canon_meta.dev(), canon_meta.ino()) != (meta.dev(), meta.ino())
    {
        return Err(format!(
            "fetch-dir {} changed during verification",
            dir.display()
        ));
    }
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        if canon_meta.uid() != 0 {
            return Err(format!(
                "fetch-dir {}: must be root-owned when invoked as root",
                canon.display()
            ));
        }
        if canon_meta.mode() & 0o020 != 0 {
            return Err(format!(
                "fetch-dir {}: refusing group-writable directory when invoked as root",
                canon.display()
            ));
        }
    }
    check_safe_ancestors(&canon, "fetch-dir")?;
    Ok(canon)
}

fn resolve_opifex_fetch_command(cfg: &OpifexFetchConfig) -> Result<(PathBuf, Vec<String>), String> {
    if let Some(dir) = &cfg.fetch_dir {
        let canon_dir = validate_fetch_dir(dir)?;
        let dir_str = canon_dir
            .to_str()
            .ok_or_else(|| "fetch-dir path is not valid UTF-8".to_string())?;
        let bin = match &cfg.fetch_cmd {
            Some(explicit) => validate_exec_binary(explicit, "opifex-fetch")?,
            None => resolve_default_opifex_fetch_bin()?,
        };
        return Ok((bin, vec!["--dir".into(), dir_str.to_string()]));
    }

    if let Some(explicit) = &cfg.fetch_cmd {
        let bin = validate_exec_binary(explicit, "opifex-fetch")?;
        return Ok((bin, Vec::new()));
    }

    // Default live Atrium path: launch jailed `org.atrium.opifex.fetch-any` via `portcullis`.
    let portcullis = validate_exec_binary(Path::new(SYSTEM_PORTCULLIS_BIN), "portcullis")?;
    Ok((
        portcullis,
        vec![
            "launch".into(),
            "--no-prompt".into(),
            opifex::fetch::FETCH_ANY_APP.into(),
        ],
    ))
}

fn resolve_default_opifex_fetch_bin() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("opifex-fetch"));
        }
    }
    candidates.push(PathBuf::from(SYSTEM_OPIFEX_FETCH_BIN));
    for cand in candidates {
        match fs::symlink_metadata(&cand) {
            Ok(_) => return validate_exec_binary(&cand, "opifex-fetch"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("opifex-fetch {}: {e}", cand.display())),
        }
    }
    Err(format!(
        "opifex-fetch binary not found (checked sibling of fabrica and {SYSTEM_OPIFEX_FETCH_BIN}; pass --fetch-cmd <path>)"
    ))
}

fn poll_fd_readable(fd: i32, deadline: Instant) -> Result<(), String> {
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err("opifex-fetch timed out waiting for response".into());
        };
        let timeout_ms = i32::try_from(rem.as_millis().min(250)).unwrap_or(250);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack-allocated `pollfd` referencing a live
        // open pipe descriptor owned by the caller.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(());
        }
        if rc == 0 {
            continue;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("poll on opifex-fetch stdout failed: {err}"));
    }
}

fn read_header_line_bounded(
    stdout: &mut std::process::ChildStdout,
    deadline: Instant,
) -> Result<String, String> {
    let fd = stdout.as_raw_fd();
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        poll_fd_readable(fd, deadline)?;
        let n = stdout
            .read(&mut byte)
            .map_err(|e| format!("opifex-fetch read header: {e}"))?;
        if n == 0 {
            return Err("opifex-fetch closed stdout before sending response header".into());
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if line.len() >= MAX_GOT_LINE_BYTES {
            return Err(format!(
                "opifex-fetch response header exceeded {MAX_GOT_LINE_BYTES} bytes"
            ));
        }
    }
    String::from_utf8(line)
        .map_err(|_| "opifex-fetch response header is not valid UTF-8".to_string())
}

/// Phase 1 verified tarball fetch through `opifex-fetch` (speaking `opifex::fetch`'s
/// exact JSON-line `Ask::Get` / `Got` protocol over stdin/stdout).
///
/// Works with BOTH live jailed `opifex-fetch`/Nuntius AND `opifex-fetch --dir <mirror>`
/// offline mirrors. Bounds declared length BEFORE reading, streams into a private
/// `0600` `O_EXCL | O_NOFOLLOW` temp file while computing SHA-256, verifies
/// `expected_sha256` BEFORE unpacking, and extracts from the same open fd (zero TOCTOU).
pub fn fetch_via_opifex_fetch(
    url: &str,
    expected_sha256: &str,
    dest: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
    cfg: &OpifexFetchConfig,
) -> Result<(usize, u64), String> {
    validate_url(url, false).map_err(|e| format!("opifex-fetch URL: {e}"))?;
    if !opifex::fetch::plain_https(url) {
        return Err(format!("opifex-fetch refuses non-https URL {:?}", url));
    }
    if !is_lower_hex(expected_sha256, 64) {
        return Err(format!(
            "opifex-fetch expected_sha256 {:?}: must be 64 lowercase hex characters",
            expected_sha256
        ));
    }
    let dest_meta =
        fs::symlink_metadata(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    if !dest_meta.file_type().is_dir() {
        return Err(format!(
            "{}: destination must be an existing real directory",
            dest.display()
        ));
    }

    let max_bytes = limits
        .max_archive_bytes
        .min(opifex::fetch::MAX_SINGLE_GET_BYTES);
    if max_bytes == 0 {
        return Err("opifex-fetch max_archive_bytes must be > 0".into());
    }

    let (bin, args) = resolve_opifex_fetch_command(cfg)?;
    let dl_tmp = tempfile::Builder::new()
        .prefix("fabrica-dl-")
        .tempdir()
        .map_err(|e| format!("create fetch temp dir: {e}"))?;
    fs::set_permissions(dl_tmp.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod fetch temp dir: {e}"))?;

    let mut cmd = Command::new(&bin);
    cmd.env_clear();
    cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    cmd.env("LC_ALL", "C");
    cmd.env("TZ", "UTC");
    cmd.args(&args);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "opifex-fetch stdin missing".to_string())?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "opifex-fetch stdout missing".to_string())?;
    let stderr_pipe = child.stderr.take();
    let stderr_t = thread::spawn(move || drain_bounded_bytes(stderr_pipe, MAX_FETCH_LOG_BYTES));

    let deadline = Instant::now() + cfg.timeout;

    // Send one `opifex::fetch::Ask::Get` JSON line, then close stdin so fetcher exits cleanly.
    let ask = opifex::fetch::Ask::Get {
        url: url.to_string(),
        max: max_bytes,
    };
    let mut req_line =
        serde_json::to_vec(&ask).map_err(|e| format!("serialize opifex-fetch Ask: {e}"))?;
    req_line.push(b'\n');
    if let Err(e) = stdin.write_all(&req_line).and_then(|_| stdin.flush()) {
        kill_child_process_group(&mut child);
        let _ = stderr_t.join();
        return Err(format!("write request to opifex-fetch failed: {e}"));
    }
    drop(stdin);

    let stream_res = (|| -> Result<(fs::File, [u8; 2], usize, String), String> {
        let header_line = read_header_line_bounded(&mut stdout, deadline)?;
        let got: opifex::fetch::Got = serde_json::from_str(header_line.trim_end())
            .map_err(|e| format!("opifex-fetch invalid response header: {e}"))?;
        let declared_len = match got {
            opifex::fetch::Got::Err { why } => {
                let bounded_why: String = why.chars().take(256).collect();
                return Err(format!("opifex-fetch refused {url}: {bounded_why}"));
            }
            opifex::fetch::Got::Ok { len } if len > max_bytes => {
                return Err(format!(
                    "opifex-fetch declared {len} bytes for {url}, exceeding bound {max_bytes}"
                ));
            }
            opifex::fetch::Got::Ok { len } => len,
        };

        let archive_path = dl_tmp.path().join("archive.bin");
        let mut out_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&archive_path)
            .map_err(|e| format!("create temp archive: {e}"))?;

        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut magic = [0u8; 2];
        let mut magic_len = 0usize;
        let mut remaining = declared_len;
        let fd = stdout.as_raw_fd();

        while remaining > 0 {
            poll_fd_readable(fd, deadline)?;
            let want = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
            let n = stdout
                .read(&mut buf[..want])
                .map_err(|e| format!("opifex-fetch body read: {e}"))?;
            if n == 0 {
                return Err(format!(
                    "opifex-fetch sent truncated body for {url} ({} bytes missing)",
                    remaining
                ));
            }
            if magic_len < 2 {
                let take = (2 - magic_len).min(n);
                magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
                magic_len += take;
            }
            hasher.update(&buf[..n]);
            out_file
                .write_all(&buf[..n])
                .map_err(|e| format!("write fetched archive: {e}"))?;
            remaining -= n as u64;
        }
        out_file
            .flush()
            .map_err(|e| format!("flush fetched archive: {e}"))?;
        let got_sha = opifex::content::hex(&hasher.finalize());
        Ok((out_file, magic, magic_len, got_sha))
    })();

    // Always clean up child process cleanly before returning or unpacking.
    drop(stdout);
    let wait_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= wait_deadline {
                    kill_child_process_group(&mut child);
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                kill_child_process_group(&mut child);
                break None;
            }
        }
    };
    let (stderr_bytes, _) = stderr_t.join().unwrap_or_default();

    let (file, magic, magic_len, got_sha) = match stream_res {
        Ok(v) => v,
        Err(e) => {
            let stderr_s = String::from_utf8_lossy(&stderr_bytes);
            if stderr_s.trim().is_empty() {
                return Err(e);
            }
            return Err(format!("{e} (stderr: {})", stderr_s.trim()));
        }
    };

    match exit_status {
        Some(st) if st.success() => {}
        Some(st) => {
            let stderr_s = String::from_utf8_lossy(&stderr_bytes);
            return Err(format!(
                "opifex-fetch exited with {:?}: {}",
                st.code(),
                stderr_s.trim()
            ));
        }
        None => {
            return Err("opifex-fetch did not exit cleanly after sending response".into());
        }
    }

    // Verify SHA-256 BEFORE unpacking a single byte!
    if got_sha != expected_sha256 {
        return Err(format!(
            "{url}: SHA-256 mismatch before extraction (expected {expected_sha256}, got {got_sha})"
        ));
    }

    extract_tar_from_verified_fd(file, url, magic, magic_len, dest, limits, forbid_dot_cargo)
}

/// Hostile-safe USTAR/PAX tar stream extractor (pure Rust, zero external tar crate).
///
/// Refuses:
/// - invalid header checksums or malformed octal numbers
/// - absolute paths, `..`, backslashes, control chars, excessive depth
/// - hardlinks (type `'1'`), devices (`'3'`, `'4'`), FIFOs (`'6'`), unknown types
/// - symlinks escaping `dest`
/// - setuid/setgid/sticky mode bits (`0o7000`)
/// - pre-existing `.cargo/` entries when `forbid_dot_cargo` is true
/// - duplicate files, writing through symlinks, entry-count bombs, and size bombs
pub fn extract_tar_stream<R: Read>(
    reader: &mut R,
    dest: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut seen_paths = BTreeSet::new();
    let mut pax_path: Option<String> = None;
    let mut pax_linkpath: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_longname: Option<String> = None;
    let mut gnu_longlink: Option<String> = None;
    let mut zero_blocks = 0u8;
    let mut header_count = 0usize;
    let max_headers = limits
        .max_entries
        .saturating_mul(4)
        .saturating_add(64);
    let mut header = [0u8; 512];
    let mut copy_buf = vec![0u8; 64 * 1024];

    loop {
        match read_full_or_eof(reader, &mut header)? {
            0 => break,
            512 => {}
            n => return Err(format!("tar truncated inside header ({n} bytes)")),
        }

        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;

        header_count = header_count
            .checked_add(1)
            .ok_or_else(|| "tar header count overflow".to_string())?;
        if header_count > max_headers {
            return Err(format!(
                "tar header count exceeds bound ({max_headers})"
            ));
        }

        verify_tar_checksum(&header)?;

        let typeflag = header[156];
        let raw_mode = parse_tar_octal(&header[100..108], "mode")?;
        let raw_size = parse_tar_octal(&header[124..136], "size")?;
        let (raw_pad, padded_raw_size) =
            checked_tar_padding(raw_size).ok_or_else(|| "tar size overflow".to_string())?;

        match typeflag {
            b'x' => {
                if raw_size > MAX_PAX_BYTES {
                    return Err(format!(
                        "tar PAX header exceeds {MAX_PAX_BYTES} byte limit"
                    ));
                }
                let n = usize::try_from(raw_size)
                    .map_err(|_| "tar PAX header length overflow".to_string())?;
                let mut data = vec![0u8; n];
                reader
                    .read_exact(&mut data)
                    .map_err(|e| format!("tar PAX read error: {e}"))?;
                skip_exact(reader, raw_pad)?;
                parse_pax_records(&data, &mut pax_path, &mut pax_linkpath, &mut pax_size)?;
                continue;
            }
            b'g' => {
                if raw_size > MAX_PAX_BYTES {
                    return Err(format!(
                        "tar global PAX header exceeds {MAX_PAX_BYTES} byte limit"
                    ));
                }
                skip_exact(reader, padded_raw_size)?;
                continue;
            }
            b'L' => {
                if raw_size == 0 || raw_size > MAX_TAR_PATH_LEN as u64 {
                    return Err(format!(
                        "tar GNU longname exceeds {MAX_TAR_PATH_LEN} bytes"
                    ));
                }
                let n = usize::try_from(raw_size)
                    .map_err(|_| "tar GNU longname length overflow".to_string())?;
                let mut data = vec![0u8; n];
                reader
                    .read_exact(&mut data)
                    .map_err(|e| format!("tar GNU longname read error: {e}"))?;
                skip_exact(reader, raw_pad)?;
                while data.last() == Some(&0) {
                    data.pop();
                }
                let s = String::from_utf8(data)
                    .map_err(|_| "tar GNU longname is not valid UTF-8".to_string())?;
                gnu_longname = Some(s);
                continue;
            }
            b'K' => {
                if raw_size == 0 || raw_size > MAX_TAR_PATH_LEN as u64 {
                    return Err(format!(
                        "tar GNU longlink exceeds {MAX_TAR_PATH_LEN} bytes"
                    ));
                }
                let n = usize::try_from(raw_size)
                    .map_err(|_| "tar GNU longlink length overflow".to_string())?;
                let mut data = vec![0u8; n];
                reader
                    .read_exact(&mut data)
                    .map_err(|e| format!("tar GNU longlink read error: {e}"))?;
                skip_exact(reader, raw_pad)?;
                while data.last() == Some(&0) {
                    data.pop();
                }
                let s = String::from_utf8(data)
                    .map_err(|_| "tar GNU longlink is not valid UTF-8".to_string())?;
                gnu_longlink = Some(s);
                continue;
            }
            _ => {}
        }

        let size = pax_size.take().unwrap_or(raw_size);
        let pad = (512 - (size % 512)) % 512;

        entries = entries
            .checked_add(1)
            .ok_or_else(|| "tar entry count overflow".to_string())?;
        if entries > limits.max_entries {
            return Err(format!(
                "tar entry count exceeds max_entries ({})",
                limits.max_entries
            ));
        }

        let raw_name = if let Some(p) = pax_path.take() {
            p
        } else if let Some(p) = gnu_longname.take() {
            p
        } else {
            extract_ustar_path(&header)?
        };
        let raw_link = if let Some(l) = pax_linkpath.take() {
            l
        } else if let Some(l) = gnu_longlink.take() {
            l
        } else {
            extract_cstr(&header[157..257], "linkname")?
        };

        let is_dir = typeflag == b'5';
        let clean_path = sanitize_tar_path(&raw_name, is_dir)?;

        // A top-level `./` directory entry is benign in tarballs created with `tar -cf x.tar .`.
        if is_dir && clean_path.is_empty() {
            if size != 0 {
                return Err("tar directory entry has non-zero payload".into());
            }
            continue;
        }

        if forbid_dot_cargo && is_dot_cargo_path(&clean_path) {
            return Err(format!(
                "tar entry {:?}: upstream .cargo/ configuration is refused",
                clean_path
            ));
        }

        let mode_low12 = u32::try_from(raw_mode & 0o7777).unwrap_or(0);
        if mode_low12 & 0o7000 != 0 && typeflag != b'2' {
            return Err(format!(
                "tar entry {:?}: setuid/setgid/sticky mode bits ({mode_low12:04o}) refused",
                clean_path
            ));
        }

        match typeflag {
            b'5' => {
                if size != 0 {
                    return Err(format!(
                        "tar directory {:?} has non-zero payload",
                        clean_path
                    ));
                }
                ensure_dir_chain_safe(dest, &clean_path)?;
                seen_paths.insert(clean_path);
            }
            b'0' | 0 => {
                if size > limits.max_file_bytes {
                    return Err(format!(
                        "tar file {:?} exceeds max_file_bytes ({size} > {})",
                        clean_path, limits.max_file_bytes
                    ));
                }
                total_bytes = total_bytes
                    .checked_add(size)
                    .ok_or_else(|| "tar total byte count overflow".to_string())?;
                if total_bytes > limits.max_unpacked_bytes {
                    return Err(format!(
                        "tar unpacked bytes exceed max_unpacked_bytes ({total_bytes} > {})",
                        limits.max_unpacked_bytes
                    ));
                }
                if !seen_paths.insert(clean_path.clone()) {
                    return Err(format!("tar duplicate path {:?}", clean_path));
                }
                if let Some((parent, _)) = clean_path.rsplit_once('/') {
                    ensure_dir_chain_safe(dest, parent)?;
                }
                let out_path = dest.join(&clean_path);
                let safe_mode = (mode_low12 & 0o755) | 0o600;
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .mode(safe_mode)
                    .open(&out_path)
                    .map_err(|e| format!("tar extract {:?}: {e}", clean_path))?;

                let mut remaining = size;
                while remaining > 0 {
                    let want = usize::try_from(remaining.min(copy_buf.len() as u64))
                        .unwrap_or(copy_buf.len());
                    reader
                        .read_exact(&mut copy_buf[..want])
                        .map_err(|e| format!("tar truncated inside {:?}: {e}", clean_path))?;
                    out.write_all(&copy_buf[..want])
                        .map_err(|e| format!("tar write {:?}: {e}", clean_path))?;
                    remaining -= want as u64;
                }
                drop(out);
                let final_mode = if mode_low12 & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                fs::set_permissions(&out_path, fs::Permissions::from_mode(final_mode))
                    .map_err(|e| format!("chmod {:?}: {e}", clean_path))?;
                skip_exact(reader, pad)?;
            }
            b'2' => {
                return Err(format!(
                    "tar entry {:?} -> {:?}: symlinks are refused in Phase 1 source/vendor archives",
                    clean_path, raw_link
                ));
            }
            b'1' => {
                return Err(format!(
                    "tar entry {:?}: hardlinks are refused",
                    clean_path
                ));
            }
            b'3' | b'4' | b'6' => {
                return Err(format!(
                    "tar entry {:?}: device/FIFO entries are refused",
                    clean_path
                ));
            }
            other => {
                return Err(format!(
                    "tar entry {:?}: unsupported/unsafe typeflag 0x{other:02x}",
                    clean_path
                ));
            }
        }
    }

    Ok((entries, total_bytes))
}

/// Symlink-refusing, hardlink-refusing, upstream-`.cargo/`-refusing recursive
/// directory copier (`O_NOFOLLOW` + `O_EXCL`, bounded depth/entries/bytes).
pub fn copy_dir_nofollow(
    src: &Path,
    dst: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    let meta =
        fs::symlink_metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "{}: source must be a real directory (not a symlink)",
            src.display()
        ));
    }
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut copy_buf = vec![0u8; 64 * 1024];
    copy_dir_inner(
        src,
        dst,
        "",
        0,
        limits,
        forbid_dot_cargo,
        &mut entries,
        &mut total_bytes,
        &mut copy_buf,
    )?;
    Ok((entries, total_bytes))
}

/// Safe recursive copy of a local directory into `dst` (alias for [`copy_dir_nofollow`]).
pub fn copy_tree_safe(
    src: &Path,
    dst: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    copy_dir_nofollow(src, dst, limits, forbid_dot_cargo)
}

#[allow(clippy::too_many_arguments)]
fn copy_dir_inner(
    src_root: &Path,
    dst_root: &Path,
    rel: &str,
    depth: usize,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
    entries: &mut usize,
    total_bytes: &mut u64,
    copy_buf: &mut [u8],
) -> Result<(), String> {
    if depth > MAX_PATH_DEPTH {
        return Err(format!("source tree exceeds max depth {MAX_PATH_DEPTH}"));
    }
    let cur_src = if rel.is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(&cur_src).map_err(|e| format!("{}: {e}", cur_src.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", cur_src.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: non-UTF-8 filename {:?}", cur_src.display(), n))?;
        names.push(name);
    }
    names.sort();

    for name in names {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(format!("source contains unsafe filename {:?}", name));
        }
        let rel_path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if forbid_dot_cargo && is_dot_cargo_path(&rel_path) {
            return Err(format!(
                "source entry {:?}: upstream .cargo/ configuration is refused",
                rel_path
            ));
        }
        *entries = entries
            .checked_add(1)
            .ok_or_else(|| "source entry count overflow".to_string())?;
        if *entries > limits.max_entries {
            return Err(format!(
                "source tree exceeds max_entries ({})",
                limits.max_entries
            ));
        }

        let from = src_root.join(&rel_path);
        let to = dst_root.join(&rel_path);
        let meta =
            fs::symlink_metadata(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        let ft = meta.file_type();
        let mode = meta.mode() & 0o7777;

        if ft.is_symlink() {
            return Err(format!(
                "{rel_path}: symlinks are refused in Phase 1 source/vendor trees"
            ));
        } else if ft.is_dir() {
            if mode & 0o7000 != 0 {
                return Err(format!(
                    "{rel_path}: setuid/setgid/sticky directory mode ({mode:04o}) refused"
                ));
            }
            create_dir_strict(&to, 0o755)?;
            copy_dir_inner(
                src_root,
                dst_root,
                &rel_path,
                depth + 1,
                limits,
                forbid_dot_cargo,
                entries,
                total_bytes,
                copy_buf,
            )?;
        } else if ft.is_file() {
            if mode & 0o7000 != 0 {
                return Err(format!(
                    "{rel_path}: setuid/setgid/sticky file mode ({mode:04o}) refused"
                ));
            }
            if meta.nlink() > 1 {
                return Err(format!(
                    "{rel_path}: hardlink (nlink={}) refused in source tree",
                    meta.nlink()
                ));
            }
            let mut r = opifex::content::open_nofollow(&from)?;
            let fmeta = r
                .metadata()
                .map_err(|e| format!("{rel_path}: fstat failed: {e}"))?;
            if !fmeta.is_file() {
                return Err(format!("{rel_path}: not a regular file"));
            }
            let size = fmeta.len();
            if size > limits.max_file_bytes {
                return Err(format!(
                    "{rel_path}: file exceeds max_file_bytes ({size} > {})",
                    limits.max_file_bytes
                ));
            }
            let final_mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            let mut w = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(final_mode)
                .open(&to)
                .map_err(|e| format!("{rel_path}: create failed: {e}"))?;

            let mut copied = 0u64;
            loop {
                let n = r
                    .read(copy_buf)
                    .map_err(|e| format!("{rel_path}: read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                copied = copied
                    .checked_add(n as u64)
                    .ok_or_else(|| "copied byte overflow".to_string())?;
                if copied > limits.max_file_bytes {
                    return Err(format!("{rel_path}: grew past max_file_bytes during copy"));
                }
                *total_bytes = total_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| "total byte overflow".to_string())?;
                if *total_bytes > limits.max_unpacked_bytes {
                    return Err(format!(
                        "source tree exceeds max_unpacked_bytes ({})",
                        limits.max_unpacked_bytes
                    ));
                }
                w.write_all(&copy_buf[..n])
                    .map_err(|e| format!("{rel_path}: write failed: {e}"))?;
            }
            drop(w);
            fs::set_permissions(&to, fs::Permissions::from_mode(final_mode))
                .map_err(|e| format!("{rel_path}: chmod failed: {e}"))?;
        } else {
            return Err(format!(
                "{rel_path}: special file (FIFO, socket, or device) refused in source tree"
            ));
        }
    }
    Ok(())
}

fn is_skipped_checkout_rel_dir(rel_path: &str, name: &str) -> bool {
    if matches!(name, ".git" | "target" | "scratch" | "freebsd-src")
        || name.eq_ignore_ascii_case(".cargo")
    {
        return true;
    }
    // Top-level generated/bootstrap directories populated by `bootstrap-atrium.sh`
    // and host VM harnesses (never referenced by any first-party recipe).
    if !rel_path.contains('/')
        && matches!(
            name,
            ".bootstrap-state"
                | "sysroot"
                | "sysroot-amd64"
                | "tarballs"
                | "external"
                | "dist"
                | "vm"
        )
    {
        return true;
    }
    // Generated FreeBSD kmod (`bsd.kmod.mk` `@`/`machine` symlinks) and C core
    // host/cross build directories (never referenced by userspace recipes).
    matches!(
        rel_path,
        "atrium-tessera/kmod" | "atrium-ksig/kmod" | "atrium-kmod" | "fresco-kmod"
    ) || rel_path.starts_with("atrium-tessera/core/build-")
}

fn is_skipped_checkout_artifact(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".raw")
        || lower.ends_with(".img")
        || lower.ends_with(".qcow2")
        || lower.ends_with(".iso")
        || lower.ends_with(".tar")
        || lower.ends_with(".tgz")
        || lower.ends_with(".txz")
        || lower.ends_with(".tbz2")
        || lower.contains(".tar.")
}

/// Cleanly stage a local host workspace checkout (`--source-checkout <repo>`)
/// into empty `dst_src` via `O_NOFOLLOW` + `O_EXCL`.
///
/// Explicitly skips VCS/build/developer/bootstrap directories (`.git`,
/// `target`, `scratch`, `.cargo` top-level or nested, `freebsd-src`, top-level
/// `.bootstrap-state`/`sysroot`/`sysroot-amd64`/`tarballs`/`external`/`dist`/
/// `vm`, and generated kmod/`atrium-tessera/core/build-*` outputs), large
/// VM/archive artifacts (`*.raw`, `*.img`, `*.qcow2`, `*.tar*`, `*.iso`), and
/// strictly in-tree symlinks so `dst_src` remains symlink-free for downstream
/// audits. Still fails closed on escaping symlinks, hardlinks, setuid/setgid/
/// sticky bits, devices/FIFOs/sockets, and `FetchLimits` bounds.
///
/// Strictly for explicit host `--source-checkout` builds; refused under
/// `--jail` and `rebuild-release`.
pub fn stage_workspace_checkout(
    repo_root: &Path,
    dst_src: &Path,
    limits: FetchLimits,
) -> Result<(), String> {
    let src_meta = fs::symlink_metadata(repo_root)
        .map_err(|e| format!("{}: {e}", repo_root.display()))?;
    if src_meta.file_type().is_symlink() || !src_meta.file_type().is_dir() {
        return Err(format!(
            "{}: workspace checkout root must be a real directory (not a symlink)",
            repo_root.display()
        ));
    }
    let dst_meta = fs::symlink_metadata(dst_src)
        .map_err(|e| format!("{}: {e}", dst_src.display()))?;
    if dst_meta.file_type().is_symlink() || !dst_meta.file_type().is_dir() {
        return Err(format!(
            "{}: workspace staging destination must be a real directory (not a symlink)",
            dst_src.display()
        ));
    }
    if fs::read_dir(dst_src)
        .map_err(|e| format!("{}: {e}", dst_src.display()))?
        .next()
        .is_some()
    {
        return Err(format!(
            "{}: workspace staging destination must be empty",
            dst_src.display()
        ));
    }

    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut copy_buf = vec![0u8; 64 * 1024];
    stage_workspace_checkout_inner(
        repo_root,
        dst_src,
        "",
        0,
        limits,
        &mut entries,
        &mut total_bytes,
        &mut copy_buf,
    )
}

#[allow(clippy::too_many_arguments)]
fn stage_workspace_checkout_inner(
    src_root: &Path,
    dst_root: &Path,
    rel: &str,
    depth: usize,
    limits: FetchLimits,
    entries: &mut usize,
    total_bytes: &mut u64,
    copy_buf: &mut [u8],
) -> Result<(), String> {
    if depth > MAX_PATH_DEPTH {
        return Err(format!(
            "workspace checkout exceeds max depth {MAX_PATH_DEPTH}"
        ));
    }
    let cur_src = if rel.is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(&cur_src).map_err(|e| format!("{}: {e}", cur_src.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", cur_src.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: non-UTF-8 filename {:?}", cur_src.display(), n))?;
        names.push(name);
    }
    names.sort();

    for name in names {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(format!(
                "workspace checkout contains unsafe filename {:?}",
                name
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
            let target = fs::read_link(&from)
                .map_err(|e| format!("{rel_path}: readlink failed: {e}"))?;
            let target_str = target
                .to_str()
                .ok_or_else(|| format!("{rel_path}: non-UTF-8 symlink target"))?;
            if !opifex::content::link_stays_inside(&rel_path, target_str) {
                return Err(format!(
                    "{rel_path} -> {target_str}: escaping symlink refused in workspace checkout"
                ));
            }
            // Strictly in-tree symlinks are skipped so the staged tree stays
            // completely symlink-free for Phase 1/2/3 O_NOFOLLOW audits.
            continue;
        }

        if ft.is_dir() {
            if is_skipped_checkout_rel_dir(&rel_path, &name) {
                continue;
            }
            if mode & 0o7000 != 0 {
                return Err(format!(
                    "{rel_path}: setuid/setgid/sticky directory mode ({mode:04o}) refused"
                ));
            }
            *entries = entries
                .checked_add(1)
                .ok_or_else(|| "workspace entry count overflow".to_string())?;
            if *entries > limits.max_entries {
                return Err(format!(
                    "workspace checkout exceeds max_entries ({})",
                    limits.max_entries
                ));
            }
            create_dir_strict(&to, 0o755)?;
            stage_workspace_checkout_inner(
                src_root,
                dst_root,
                &rel_path,
                depth + 1,
                limits,
                entries,
                total_bytes,
                copy_buf,
            )?;
        } else if ft.is_file() {
            if name.eq_ignore_ascii_case(".cargo") || is_skipped_checkout_artifact(&name) {
                continue;
            }
            if mode & 0o7000 != 0 {
                return Err(format!(
                    "{rel_path}: setuid/setgid/sticky file mode ({mode:04o}) refused"
                ));
            }
            if meta.nlink() > 1 {
                return Err(format!(
                    "{rel_path}: hardlink (nlink={}) refused in workspace checkout",
                    meta.nlink()
                ));
            }
            *entries = entries
                .checked_add(1)
                .ok_or_else(|| "workspace entry count overflow".to_string())?;
            if *entries > limits.max_entries {
                return Err(format!(
                    "workspace checkout exceeds max_entries ({})",
                    limits.max_entries
                ));
            }
            let mut r = opifex::content::open_nofollow(&from)?;
            let fmeta = r
                .metadata()
                .map_err(|e| format!("{rel_path}: fstat failed: {e}"))?;
            if !fmeta.is_file() {
                return Err(format!("{rel_path}: not a regular file"));
            }
            let size = fmeta.len();
            if size > limits.max_file_bytes {
                return Err(format!(
                    "{rel_path}: file exceeds max_file_bytes ({size} > {})",
                    limits.max_file_bytes
                ));
            }
            let final_mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            let mut w = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(final_mode)
                .open(&to)
                .map_err(|e| format!("{rel_path}: create failed: {e}"))?;

            let mut copied = 0u64;
            loop {
                let n = r
                    .read(copy_buf)
                    .map_err(|e| format!("{rel_path}: read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                copied = copied
                    .checked_add(n as u64)
                    .ok_or_else(|| "copied byte overflow".to_string())?;
                if copied > limits.max_file_bytes {
                    return Err(format!("{rel_path}: grew past max_file_bytes during copy"));
                }
                *total_bytes = total_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| "total byte overflow".to_string())?;
                if *total_bytes > limits.max_unpacked_bytes {
                    return Err(format!(
                        "workspace checkout exceeds max_unpacked_bytes ({})",
                        limits.max_unpacked_bytes
                    ));
                }
                w.write_all(&copy_buf[..n])
                    .map_err(|e| format!("{rel_path}: write failed: {e}"))?;
            }
            drop(w);
            fs::set_permissions(&to, fs::Permissions::from_mode(final_mode))
                .map_err(|e| format!("{rel_path}: chmod failed: {e}"))?;
        } else {
            return Err(format!(
                "{rel_path}: special file (FIFO, socket, or device) refused in workspace checkout"
            ));
        }
    }
    Ok(())
}

/// Pure-Rust strict unified diff patch applier.
///
/// Refuses path traversal, symlinks, patches targeting `Cargo.lock` or `.cargo/`,
/// fuzzy offsets, and binary patches. Zero external `patch`/`git` invocation.
pub fn apply_unified_patch_safe(crate_dir: &Path, patch_text: &str) -> Result<(), String> {
    let lines: Vec<&str> = patch_text.lines().collect();
    let mut i = 0usize;
    let mut applied_files = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("GIT binary patch") || line.starts_with("Binary files ") {
            return Err("binary patches are refused".into());
        }
        if !line.starts_with("--- ") {
            i += 1;
            continue;
        }
        let Some(next_line) = lines.get(i + 1) else {
            return Err("truncated unified diff header (missing `+++`)".into());
        };
        if !next_line.starts_with("+++ ") {
            i += 1;
            continue;
        }
        let old_raw = strip_diff_header_path(&line[4..]);
        let new_raw = strip_diff_header_path(&next_line[4..]);
        let rel_path = if new_raw == "/dev/null" {
            return Err("file deletion patches are not supported".into());
        } else {
            clean_patch_path(new_raw)?
        };
        let is_new_file = old_raw == "/dev/null";
        if !is_new_file {
            let old_clean = clean_patch_path(old_raw)?;
            if old_clean != rel_path {
                return Err(format!(
                    "patch rename {:?} -> {:?} is not supported",
                    old_clean, rel_path
                ));
            }
        }
        if rel_path == "Cargo.lock" || is_dot_cargo_path(&rel_path) {
            return Err(format!(
                "patch targeting protected path {:?} is refused",
                rel_path
            ));
        }

        i += 2;
        let mut hunks = Vec::new();
        while i < lines.len() && lines[i].starts_with("@@ ") {
            let hdr = parse_hunk_header(lines[i])?;
            i += 1;
            let mut hunk_lines = Vec::new();
            let mut old_seen = 0usize;
            let mut new_seen = 0usize;
            while i < lines.len() && (old_seen < hdr.old_count || new_seen < hdr.new_count) {
                let l = lines[i];
                if l == "\\ No newline at end of file" {
                    i += 1;
                    continue;
                }
                let mut chars = l.chars();
                match chars.next() {
                    Some(' ') => {
                        hunk_lines.push((' ', &l[1..]));
                        old_seen += 1;
                        new_seen += 1;
                    }
                    Some('-') => {
                        hunk_lines.push(('-', &l[1..]));
                        old_seen += 1;
                    }
                    Some('+') => {
                        hunk_lines.push(('+', &l[1..]));
                        new_seen += 1;
                    }
                    _ => {
                        return Err(format!(
                            "malformed unified diff hunk line in {:?}: {:?}",
                            rel_path, l
                        ));
                    }
                }
                i += 1;
            }
            if old_seen != hdr.old_count || new_seen != hdr.new_count {
                return Err(format!(
                    "truncated unified diff hunk in {:?}",
                    rel_path
                ));
            }
            hunks.push((hdr, hunk_lines));
        }
        if hunks.is_empty() {
            return Err(format!("patch for {:?} contains no hunks", rel_path));
        }

        let target_path = if is_new_file {
            if let Some((parent, _)) = rel_path.rsplit_once('/') {
                ensure_dir_chain_safe(crate_dir, parent)?;
            }
            let p = crate_dir.join(&rel_path);
            if fs::symlink_metadata(&p).is_ok() {
                return Err(format!("patch creates {:?} which already exists", rel_path));
            }
            p
        } else {
            resolve_safe_rel_file(crate_dir, &rel_path)?
        };

        let (orig_lines, target_mode): (Vec<String>, u32) = if is_new_file {
            (Vec::new(), 0o644)
        } else {
            let meta = fs::symlink_metadata(&target_path)
                .map_err(|e| format!("{rel_path}: stat failed: {e}"))?;
            let final_mode = if meta.mode() & 0o111 != 0 { 0o755 } else { 0o644 };
            let bytes =
                opifex::content::read_regular_nofollow(&target_path, MAX_PATCH_TARGET_BYTES)?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| format!("{rel_path}: target file is not UTF-8"))?;
            (text.lines().map(str::to_string).collect(), final_mode)
        };

        let mut out_lines: Vec<String> = Vec::with_capacity(orig_lines.len());
        let mut cursor = 0usize;
        for (hdr, hlines) in hunks {
            let start_idx = if hdr.old_count == 0 {
                hdr.old_start
            } else {
                hdr.old_start
                    .checked_sub(1)
                    .ok_or_else(|| format!("{rel_path}: invalid hunk start line 0"))?
            };
            if start_idx < cursor || start_idx > orig_lines.len() {
                return Err(format!(
                    "{rel_path}: hunk start {} out of bounds (cursor={cursor}, lines={})",
                    hdr.old_start,
                    orig_lines.len()
                ));
            }
            out_lines.extend_from_slice(&orig_lines[cursor..start_idx]);
            cursor = start_idx;
            for (op, content) in hlines {
                match op {
                    ' ' => {
                        let Some(actual) = orig_lines.get(cursor) else {
                            return Err(format!("{rel_path}: context line past EOF"));
                        };
                        if actual != content {
                            return Err(format!(
                                "{rel_path}: context mismatch at line {} (expected {:?}, got {:?})",
                                cursor + 1,
                                content,
                                actual
                            ));
                        }
                        out_lines.push(actual.clone());
                        cursor += 1;
                    }
                    '-' => {
                        let Some(actual) = orig_lines.get(cursor) else {
                            return Err(format!("{rel_path}: removal line past EOF"));
                        };
                        if actual != content {
                            return Err(format!(
                                "{rel_path}: removal mismatch at line {} (expected {:?}, got {:?})",
                                cursor + 1,
                                content,
                                actual
                            ));
                        }
                        cursor += 1;
                    }
                    '+' => {
                        out_lines.push(content.to_string());
                    }
                    _ => unreachable!(),
                }
            }
        }
        out_lines.extend_from_slice(&orig_lines[cursor..]);
        let mut rendered = out_lines.join("\n");
        if !rendered.is_empty() {
            rendered.push('\n');
        }

        if is_new_file {
            write_file_excl_nofollow(&target_path, rendered.as_bytes(), target_mode)?;
        } else {
            let tmp_name = format!(
                ".fabrica.patch.{}.{}",
                std::process::id(),
                applied_files
            );
            let tmp_path = target_path
                .parent()
                .unwrap_or(crate_dir)
                .join(tmp_name);
            write_file_excl_nofollow(&tmp_path, rendered.as_bytes(), 0o600)?;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(target_mode))
                .map_err(|e| {
                    let _ = fs::remove_file(&tmp_path);
                    format!("{rel_path}: chmod failed: {e}")
                })?;
            // Verify target is still a regular non-symlink before replacing.
            let m = fs::symlink_metadata(&target_path)
                .map_err(|e| format!("{rel_path}: stat failed: {e}"))?;
            if !m.file_type().is_file() {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("{rel_path}: target is no longer a regular file"));
            }
            fs::rename(&tmp_path, &target_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                format!("{rel_path}: atomic replace failed: {e}")
            })?;
        }
        applied_files += 1;
    }

    if applied_files == 0 {
        return Err("patch contained no valid unified diff entries".into());
    }
    Ok(())
}

struct HunkHeader {
    old_start: usize,
    old_count: usize,
    new_count: usize,
}

fn parse_hunk_header(line: &str) -> Result<HunkHeader, String> {
    let rest = line
        .strip_prefix("@@ ")
        .ok_or_else(|| "invalid hunk header".to_string())?;
    let (range_part, _) = rest
        .split_once(" @@")
        .ok_or_else(|| format!("unterminated hunk header {:?}", line))?;
    let mut parts = range_part.split_whitespace();
    let old_tok = parts
        .next()
        .and_then(|s| s.strip_prefix('-'))
        .ok_or_else(|| format!("missing old range in {:?}", line))?;
    let new_tok = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .ok_or_else(|| format!("missing new range in {:?}", line))?;
    let (old_start, old_count) = parse_hunk_range(old_tok)?;
    let (_new_start, new_count) = parse_hunk_range(new_tok)?;
    Ok(HunkHeader {
        old_start,
        old_count,
        new_count,
    })
}

fn parse_hunk_range(tok: &str) -> Result<(usize, usize), String> {
    match tok.split_once(',') {
        Some((s, c)) => {
            let start = s
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk line number {:?}", tok))?;
            let count = c
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk line count {:?}", tok))?;
            Ok((start, count))
        }
        None => {
            let start = tok
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk line number {:?}", tok))?;
            Ok((start, 1))
        }
    }
}

fn strip_diff_header_path(raw: &str) -> &str {
    raw.split('\t').next().unwrap_or(raw).trim()
}

fn clean_patch_path(raw: &str) -> Result<String, String> {
    let stripped = raw
        .strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(raw);
    if !is_safe_rel_path(stripped, MAX_REL_PATH_BYTES) {
        return Err(format!("unsafe path {:?} in unified patch", raw));
    }
    Ok(stripped.to_string())
}

fn is_dot_cargo_path(rel_path: &str) -> bool {
    rel_path
        .split('/')
        .any(|c| c == ".cargo" || c.eq_ignore_ascii_case(".cargo"))
}

fn sanitize_tar_path(raw: &str, is_dir: bool) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_TAR_PATH_LEN {
        return Err(format!("tar path length invalid ({} bytes)", raw.len()));
    }
    if raw.contains('\\') || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("tar path {:?} contains unsafe characters", raw));
    }
    if raw.starts_with('/') {
        return Err(format!("tar absolute path {:?} refused", raw));
    }
    let mut s = raw;
    if let Some(rest) = s.strip_prefix("./") {
        s = rest;
    } else if s == "." {
        s = "";
    }
    if is_dir {
        s = s.trim_end_matches('/');
    } else if s.ends_with('/') {
        return Err(format!("tar non-directory path {:?} ends with `/`", raw));
    }
    if s.is_empty() {
        return if is_dir {
            Ok(String::new())
        } else {
            Err("tar empty file path".into())
        };
    }
    let mut depth = 0usize;
    for comp in s.split('/') {
        depth += 1;
        if depth > MAX_PATH_DEPTH {
            return Err(format!("tar path {:?} exceeds max depth {MAX_PATH_DEPTH}", raw));
        }
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!(
                "tar path {:?} contains disallowed component {:?}",
                raw, comp
            ));
        }
    }
    Ok(s.to_string())
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<(), String> {
    let want = parse_tar_octal(&header[148..156], "checksum")?;
    let mut sum = 0u64;
    for (idx, &b) in header.iter().enumerate() {
        if (148..156).contains(&idx) {
            sum += u64::from(b' ');
        } else {
            sum += u64::from(b);
        }
    }
    if sum != want {
        return Err(format!(
            "tar header checksum mismatch (expected {want:o}, got {sum:o})"
        ));
    }
    Ok(())
}

/// Checked zero-alloc tar octal field parser.
pub(crate) fn parse_tar_octal_bytes(field: &[u8]) -> Result<u64, &'static str> {
    let mut start = 0usize;
    while start < field.len() && matches!(field[start], b' ' | 0) {
        start += 1;
    }
    let mut end = start;
    while end < field.len() && !matches!(field[end], b' ' | 0) {
        end += 1;
    }
    if start == end {
        return Ok(0);
    }
    let mut val = 0u64;
    let mut i = start;
    while i < end {
        let b = field[i];
        if !(b'0'..=b'7').contains(&b) {
            return Err("invalid octal byte");
        }
        val = val
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or("integer overflow")?;
        i += 1;
    }
    Ok(val)
}

/// Checked 512-byte tar padding and total padded skip length `(pad, total)`.
pub(crate) fn checked_tar_padding(raw_size: u64) -> Option<(u64, u64)> {
    let rem = raw_size % 512;
    let pad = if rem == 0 { 0 } else { 512 - rem };
    raw_size.checked_add(pad).map(|total| (pad, total))
}

fn parse_tar_octal(field: &[u8], what: &str) -> Result<u64, String> {
    parse_tar_octal_bytes(field).map_err(|why| format!("tar {what}: {why}"))
}

fn extract_cstr(field: &[u8], what: &str) -> Result<String, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end])
        .map(str::to_string)
        .map_err(|_| format!("tar {what}: not valid UTF-8"))
}

fn extract_ustar_path(header: &[u8; 512]) -> Result<String, String> {
    let name = extract_cstr(&header[0..100], "name")?;
    let is_ustar = &header[257..263] == b"ustar\0" || &header[257..263] == b"ustar ";
    if is_ustar {
        let prefix = extract_cstr(&header[345..500], "prefix")?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name)
}

fn parse_pax_records(
    data: &[u8],
    path: &mut Option<String>,
    linkpath: &mut Option<String>,
    size: &mut Option<u64>,
) -> Result<(), String> {
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(sp_rel) = data[pos..].iter().position(|&b| b == b' ') else {
            return Err("malformed PAX record (missing length space)".into());
        };
        let len_str = std::str::from_utf8(&data[pos..pos + sp_rel])
            .map_err(|_| "malformed PAX record length".to_string())?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| format!("invalid PAX record length {:?}", len_str))?;
        if rec_len == 0 || rec_len > data.len() - pos || sp_rel + 1 >= rec_len {
            return Err("PAX record length out of bounds".into());
        }
        let rec = &data[pos + sp_rel + 1..pos + rec_len];
        let body = rec.strip_suffix(b"\n").unwrap_or(rec);
        let body_str =
            std::str::from_utf8(body).map_err(|_| "PAX record is not valid UTF-8".to_string())?;
        if let Some((k, v)) = body_str.split_once('=') {
            match k {
                "path" => {
                    if v.len() > MAX_TAR_PATH_LEN {
                        return Err("PAX path exceeds maximum length".into());
                    }
                    *path = Some(v.to_string());
                }
                "linkpath" => {
                    if v.len() > MAX_TAR_PATH_LEN {
                        return Err("PAX linkpath exceeds maximum length".into());
                    }
                    *linkpath = Some(v.to_string());
                }
                "size" => {
                    let parsed: u64 = v
                        .parse()
                        .map_err(|_| format!("invalid PAX size {:?}", v))?;
                    *size = Some(parsed);
                }
                _ => {}
            }
        }
        pos += rec_len;
    }
    Ok(())
}

fn read_full_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<usize, String> {
    let mut got = 0usize;
    while got < buf.len() {
        let n = r
            .read(&mut buf[got..])
            .map_err(|e| format!("tar read error: {e}"))?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

fn skip_exact<R: Read>(r: &mut R, mut n: u64) -> Result<(), String> {
    let mut sink = [0u8; 4096];
    while n > 0 {
        let want = usize::try_from(n.min(sink.len() as u64)).unwrap_or(sink.len());
        r.read_exact(&mut sink[..want])
            .map_err(|e| format!("tar skip error: {e}"))?;
        n -= want as u64;
    }
    Ok(())
}

/// Ensure every directory component along `rel_dir` inside `root` exists as a
/// real directory (NEVER following a symlink).
pub fn ensure_dir_chain_safe(root: &Path, rel_dir: &str) -> Result<(), String> {
    let mut cur = root.to_path_buf();
    for comp in rel_dir.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!("unsafe directory component in {:?}", rel_dir));
        }
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{}: path component exists and is not a real directory",
                    cur.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                create_dir_strict(&cur, 0o755)?;
            }
            Err(e) => return Err(format!("{}: {e}", cur.display())),
        }
    }
    Ok(())
}

/// Resolve a validated relative subdirectory inside `root`, verifying every
/// component is a real directory (not a symlink).
pub fn resolve_safe_subdir(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if !is_safe_rel_path(rel, MAX_REL_PATH_BYTES) {
        return Err(format!("unsafe relative subdirectory {:?}", rel));
    }
    let mut cur = root.to_path_buf();
    for comp in rel.split('/') {
        cur.push(comp);
        let m = fs::symlink_metadata(&cur)
            .map_err(|e| format!("{}: {e}", cur.display()))?;
        if !m.file_type().is_dir() {
            return Err(format!(
                "{}: path component is not a real directory",
                cur.display()
            ));
        }
    }
    Ok(cur)
}

/// Resolve a validated relative regular file inside `root`, verifying every
/// intermediate directory is a real directory and the leaf is a regular file.
pub fn resolve_safe_rel_file(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if !is_safe_rel_path(rel, MAX_REL_PATH_BYTES) {
        return Err(format!("unsafe relative file path {:?}", rel));
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cur = root.to_path_buf();
    for (idx, comp) in parts.iter().enumerate() {
        cur.push(comp);
        let m = fs::symlink_metadata(&cur)
            .map_err(|e| format!("{}: {e}", cur.display()))?;
        if idx + 1 < parts.len() {
            if !m.file_type().is_dir() {
                return Err(format!(
                    "{}: intermediate component is not a real directory",
                    cur.display()
                ));
            }
        } else if !m.file_type().is_file() {
            return Err(format!(
                "{}: target is not a regular file (symlinks refused)",
                cur.display()
            ));
        }
    }
    Ok(cur)
}

pub fn create_dir_strict(path: &Path, mode: u32) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

pub fn write_file_excl_nofollow(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    drop(f);
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tar_header(name: &str, mode: u32, size: u64, typeflag: u8, linkname: &str) -> [u8; 512] {
        let mut h = [0u8; 512];
        let nb = name.as_bytes();
        h[..nb.len()].copy_from_slice(nb);
        let m = format!("{mode:07o}\0");
        h[100..108].copy_from_slice(m.as_bytes());
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        let s = format!("{size:011o}\0");
        h[124..136].copy_from_slice(s.as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].copy_from_slice(b"        ");
        h[156] = typeflag;
        let lb = linkname.as_bytes();
        h[157..157 + lb.len()].copy_from_slice(lb);
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
        let csum = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(csum.as_bytes());
        h
    }

    fn build_tar(entries: &[(&str, u32, u8, &str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, mode, tf, link, data) in entries {
            out.extend_from_slice(&make_tar_header(name, mode, data.len() as u64, tf, link));
            out.extend_from_slice(data);
            let pad = (512 - (data.len() % 512)) % 512;
            out.resize(out.len() + pad, 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    #[test]
    fn tar_extractor_refuses_hostile_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let chained_symlink_tar = build_tar(&[
            ("sub/", 0o755, b'5', "", b""),
            ("sub/l1", 0o777, b'2', "..", b""),
            ("sub/l2", 0o777, b'2', "l1/..", b""),
            ("sub/secret", 0o777, b'2', "l2/etc/passwd", b""),
        ]);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("disallowed component", build_tar(&[("../escape.txt", 0o644, b'0', "", b"x")])),
            ("absolute path", build_tar(&[("/etc/evil", 0o644, b'0', "", b"x")])),
            ("symlinks are refused", build_tar(&[("link", 0o777, b'2', "../../etc/passwd", b"")])),
            ("symlinks are refused", build_tar(&[("sub/in_tree", 0o777, b'2', "..", b"")])),
            ("symlinks are refused", chained_symlink_tar),
            ("hardlinks are refused", build_tar(&[("a", 0o644, b'0', "", b"x"), ("b", 0o644, b'1', "a", b"")])),
            ("setuid", build_tar(&[("suid", 0o4755, b'0', "", b"x")])),
            ("device/FIFO", build_tar(&[("pipe", 0o644, b'6', "", b"")])),
            ("upstream .cargo/", build_tar(&[(".cargo/config.toml", 0o644, b'0', "", b"[build]\n")])),
        ];
        for (idx, (want, tar_bytes)) in cases.iter().enumerate() {
            let dst = tmp.path().join(format!("case-{idx}"));
            fs::create_dir(&dst).unwrap();
            let err = extract_tar_stream(
                &mut tar_bytes.as_slice(),
                &dst,
                FetchLimits::default(),
                true,
            )
            .unwrap_err();
            assert!(err.contains(want), "case {idx}: want {want:?}, got {err:?}");
        }

        // Chained symlinks in a local source directory are also refused unconditionally.
        let src_dir = tmp.path().join("chained_src");
        let dst_dir = tmp.path().join("chained_dst");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::create_dir(&dst_dir).unwrap();
        std::os::unix::fs::symlink("..", src_dir.join("sub/l1")).unwrap();
        std::os::unix::fs::symlink("l1/..", src_dir.join("sub/l2")).unwrap();
        let err = copy_tree_safe(&src_dir, &dst_dir, FetchLimits::default(), true).unwrap_err();
        assert!(err.contains("symlinks are refused"), "{err}");
    }

    #[test]
    fn tar_extractor_enforces_size_and_entry_bombs() {
        let tmp = tempfile::tempdir().unwrap();
        let tar_bytes = build_tar(&[("big.bin", 0o644, b'0', "", &[b'A'; 4096])]);
        let dst = tmp.path().join("bomb");
        fs::create_dir(&dst).unwrap();
        let small = FetchLimits {
            max_unpacked_bytes: 1024,
            ..FetchLimits::default()
        };
        let err = extract_tar_stream(&mut tar_bytes.as_slice(), &dst, small, true).unwrap_err();
        assert!(err.contains("max_unpacked_bytes"), "{err}");
    }

    #[test]
    fn unified_patch_applies_and_refuses_cargo_lock_and_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("src")).unwrap();
        fs::write(tmp.path().join("src/main.rs"), "fn main() {\n    println!(\"old\");\n}\n").unwrap();
        let patch = "\
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@
 fn main() {
-    println!(\"old\");
+    println!(\"patched\");
 }
";
        apply_unified_patch_safe(tmp.path(), patch).unwrap();
        assert!(fs::read_to_string(tmp.path().join("src/main.rs"))
            .unwrap()
            .contains("patched"));

        let evil_lock = "\
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,1 +1,1 @@
-a
+b
";
        assert!(apply_unified_patch_safe(tmp.path(), evil_lock)
            .unwrap_err()
            .contains("protected path"));

        let evil_trav = "\
--- a/../outside.txt
+++ b/../outside.txt
@@ -1,1 +1,1 @@
-a
+b
";
        assert!(apply_unified_patch_safe(tmp.path(), evil_trav)
            .unwrap_err()
            .contains("unsafe path"));
    }
}
