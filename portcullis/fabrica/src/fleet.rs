//! Fleet orchestration: declarative `RecipeSet` manifests, `fabrica check-set`,
//! `fabrica vendor`, and `fabrica build-set` for building sets of Atrium
//! `kind = "system"` daemons/tools and `kind = "app"` bundles cleanly from a
//! monorepo checkout.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use flate2::{Compression, GzBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::audit::{self, AuditOpts};
use crate::build::{self, HostCrossConfig, HostIsolated};
use crate::fetch::{
    self, create_dir_strict, resolve_safe_rel_file, write_file_excl_nofollow, FetchLimits,
    SourceInput, StageOpts, VendorInput,
};
use crate::recipe::{is_safe_rel_path, Recipe, ValidateOpts, MAX_REL_PATH_BYTES};

/// Maximum `set.toml` size (256 KiB).
pub const MAX_SET_BYTES: u64 = 256 * 1024;
/// Maximum `[set].name` length in bytes.
pub const MAX_SET_NAME_BYTES: usize = 64;
/// Maximum `[set].description` length in bytes.
pub const MAX_SET_DESC_BYTES: usize = 512;
/// Maximum number of recipes referenced by a single `RecipeSet`.
pub const MAX_SET_RECIPES: usize = 128;
/// Default wall-clock timeout for `fabrica vendor` (10 minutes).
pub const DEFAULT_VENDOR_TIMEOUT_SECS: u64 = 600;
/// Filename written into `--out` by `fabrica build-set`.
pub const BUILD_MANIFEST_LIST: &str = "build-manifest.list";
/// Maximum captured log bytes from `cargo vendor` stderr/stdout (4 MiB).
const MAX_VENDOR_LOG_BYTES: usize = 4 * 1024 * 1024;
/// Maximum directory depth when archiving a vendor directory.
const MAX_ARCHIVE_DEPTH: usize = 64;

/// Declarative recipe-set manifest (`set.toml`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecipeSet {
    pub set: RecipeSetSection,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecipeSetSection {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub recipes: Vec<String>,
}

/// A validated recipe loaded from a [`RecipeSet`].
#[derive(Debug, Clone)]
pub struct LoadedRecipe {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub recipe: Recipe,
}

impl RecipeSet {
    /// Load and validate a `set.toml` via `read_regular_nofollow` capped at [`MAX_SET_BYTES`].
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let bytes = opifex::content::read_regular_nofollow(path, MAX_SET_BYTES)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| format!("{}: recipe set is not valid UTF-8", path.display()))?;
        Self::from_str(text)
    }

    /// Parse and strictly validate a `set.toml` string.
    pub fn from_str(text: &str) -> Result<Self, String> {
        if (text.len() as u64) > MAX_SET_BYTES {
            return Err(format!("recipe set exceeds {MAX_SET_BYTES} byte limit"));
        }
        let parsed: RecipeSet =
            toml::from_str(text).map_err(|e| format!("set.toml parse error: {e}"))?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Enforce strict fail-closed validation on every field of `[set]`.
    pub fn validate(&self) -> Result<(), String> {
        let s = &self.set;
        if !is_safe_set_name(&s.name) {
            return Err(format!(
                "[set].name {:?}: must be 1..={MAX_SET_NAME_BYTES} bytes of `[a-z0-9-]`, starting and ending with `[a-z0-9]`",
                s.name
            ));
        }
        if s.description.len() > MAX_SET_DESC_BYTES
            || s.description
                .bytes()
                .any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(format!(
                "[set].description: must be <= {MAX_SET_DESC_BYTES} printable ASCII/UTF-8 bytes without control characters"
            ));
        }
        if s.recipes.is_empty() || s.recipes.len() > MAX_SET_RECIPES {
            return Err(format!(
                "[set].recipes: must contain 1..={MAX_SET_RECIPES} entries (got {})",
                s.recipes.len()
            ));
        }
        let mut seen = BTreeSet::new();
        for (idx, rel) in s.recipes.iter().enumerate() {
            if !is_safe_rel_path(rel, MAX_REL_PATH_BYTES) {
                return Err(format!(
                    "[set].recipes #{}: unsafe relative path {:?}",
                    idx + 1,
                    rel
                ));
            }
            if !seen.insert(rel.as_str()) {
                return Err(format!(
                    "[set].recipes #{}: duplicate recipe path {:?}",
                    idx + 1,
                    rel
                ));
            }
        }
        Ok(())
    }
}

/// Valid `[set].name`: 1..=64 bytes of `[a-z0-9-]`, starting and ending with `[a-z0-9]`.
pub fn is_safe_set_name(name: &str) -> bool {
    let b = name.as_bytes();
    let (Some(&first), Some(&last)) = (b.first(), b.last()) else {
        return false;
    };
    if b.len() > MAX_SET_NAME_BYTES {
        return false;
    }
    if !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !(last.is_ascii_lowercase() || last.is_ascii_digit())
    {
        return false;
    }
    b.iter()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Resolve a validated relative recipe path from a `RecipeSet` against
/// `base_dir` (when provided), the set file's parent directory (or up to 3
/// enclosing ancestors for layouts like `recipes/sets/bootstrap.toml`), or the
/// current working directory — strictly refusing symlinks on every component.
pub fn resolve_set_recipe_path(
    set_path: &Path,
    base_dir: Option<&Path>,
    rel: &str,
) -> Result<PathBuf, String> {
    if !is_safe_rel_path(rel, MAX_REL_PATH_BYTES) {
        return Err(format!("unsafe relative recipe path {:?}", rel));
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(base) = base_dir {
        roots.push(base.to_path_buf());
    }
    let set_parent = match set_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let canon_parent = fs::canonicalize(&set_parent).unwrap_or(set_parent);
    for anc in canon_parent.ancestors().take(4) {
        if !anc.as_os_str().is_empty() {
            let pb = anc.to_path_buf();
            if !roots.contains(&pb) {
                roots.push(pb);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if !roots.contains(&cwd) {
            roots.push(cwd);
        }
    }

    for root in &roots {
        let candidate = root.join(rel);
        // Use `symlink_metadata` (never `.exists()`) so a symlink triggers immediate refusal.
        if fs::symlink_metadata(&candidate).is_ok() {
            return resolve_safe_rel_file(root, rel);
        }
    }

    Err(format!(
        "recipe {:?} referenced by {} not found under base/set/cwd roots",
        rel,
        set_path.display()
    ))
}

/// Load a `RecipeSet` and validate every referenced `recipe.toml`, refusing
/// duplicate `[package].id` entries across the set.
pub fn load_and_validate_set(
    set_path: &Path,
    base_dir: Option<&Path>,
    opts: ValidateOpts,
) -> Result<(RecipeSet, Vec<LoadedRecipe>), String> {
    let set = RecipeSet::from_file(set_path)?;
    let mut loaded = Vec::with_capacity(set.set.recipes.len());
    let mut seen_ids: BTreeMap<String, String> = BTreeMap::new();

    for rel in &set.set.recipes {
        let abs_path = resolve_set_recipe_path(set_path, base_dir, rel)?;
        let recipe = Recipe::from_file(&abs_path, opts)
            .map_err(|e| format!("{rel}: {e}"))?;
        if let Some(prev) = seen_ids.insert(recipe.package.id.clone(), rel.clone()) {
            return Err(format!(
                "duplicate package id {:?} in set {:?} ({prev} and {rel})",
                recipe.package.id, set.set.name
            ));
        }
        loaded.push(LoadedRecipe {
            rel_path: rel.clone(),
            abs_path,
            recipe,
        });
    }

    Ok((set, loaded))
}

/// Filter a loaded set by `--only <id1,id2,...>`, preserving deterministic set
/// order and failing closed on empty, duplicate, or unknown package IDs.
pub fn filter_recipes_only(
    loaded: Vec<LoadedRecipe>,
    only_ids: &[String],
) -> Result<Vec<LoadedRecipe>, String> {
    if only_ids.is_empty() {
        return Err("--only requires at least one package id".into());
    }
    let available: BTreeSet<&str> = loaded.iter().map(|r| r.recipe.package.id.as_str()).collect();
    let mut wanted = BTreeSet::new();
    for id in only_ids {
        if id.is_empty() || id.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace()) {
            return Err(format!("--only contains invalid package id {:?}", id));
        }
        if !wanted.insert(id.as_str()) {
            return Err(format!("--only contains duplicate package id {:?}", id));
        }
        if !available.contains(id.as_str()) {
            return Err(format!(
                "--only package id {:?} is not present in this recipe set",
                id
            ));
        }
    }
    let filtered: Vec<LoadedRecipe> = loaded
        .into_iter()
        .filter(|r| wanted.contains(r.recipe.package.id.as_str()))
        .collect();
    Ok(filtered)
}

/// Options for Phase 1 prep helper `fabrica vendor`.
#[derive(Debug, Clone)]
pub struct VendorOpts<'a> {
    pub input_path: &'a Path,
    pub source_checkout: &'a Path,
    pub out_vendor_dir: &'a Path,
    pub archive_out: Option<&'a Path>,
    pub validate_opts: ValidateOpts,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct VendorResult {
    pub recipe_count: usize,
    pub manifest_count: usize,
    pub vendored_crate_count: usize,
    pub out_vendor_dir: PathBuf,
    pub archive_sha256: Option<String>,
}

/// Load either a `RecipeSet` (`[set]`) or a single `Recipe` (`[package]`) from `path`.
fn load_recipe_or_set(
    input_path: &Path,
    base_dir: Option<&Path>,
    opts: ValidateOpts,
) -> Result<Vec<Recipe>, String> {
    let bytes = opifex::content::read_regular_nofollow(input_path, MAX_SET_BYTES)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("{}: file is not valid UTF-8", input_path.display()))?;
    let val: toml::Value =
        toml::from_str(text).map_err(|e| format!("{}: TOML parse error: {e}", input_path.display()))?;
    let is_set = val
        .as_table()
        .is_some_and(|t| t.contains_key("set") && !t.contains_key("package"));
    if is_set {
        let (_set, loaded) = load_and_validate_set(input_path, base_dir, opts)?;
        Ok(loaded.into_iter().map(|l| l.recipe).collect())
    } else {
        let recipe = Recipe::from_str(text, opts)
            .map_err(|e| format!("{}: {e}", input_path.display()))?;
        Ok(vec![recipe])
    }
}

/// Execute Phase 1 prep helper `fabrica vendor`:
/// - Collects every Cargo `Cargo.toml` manifest (primary + `extra_crates`) from
///   a single `recipe.toml` or `set.toml` under `--source-checkout <repo>`.
/// - Runs `cargo vendor --locked --manifest-path <m0> [--sync <m1> ...] <out>`
///   via `Command::arg` (never `sh -c`).
/// - Verifies EVERY third-party crate listed in EVERY collected `Cargo.lock`
///   exists in `<out>` via parsed `(package.name, package.version)`.
/// - Optionally writes a deterministic `.tar.gz` archive via `O_EXCL | O_NOFOLLOW`
///   and returns its exact SHA-256 hex digest.
pub fn vendor_input(opts: VendorOpts<'_>) -> Result<VendorResult, String> {
    let repo_meta = fs::symlink_metadata(opts.source_checkout)
        .map_err(|e| format!("--source-checkout {}: {e}", opts.source_checkout.display()))?;
    if repo_meta.file_type().is_symlink() || !repo_meta.file_type().is_dir() {
        return Err(format!(
            "--source-checkout {}: must be a real directory (not a symlink)",
            opts.source_checkout.display()
        ));
    }

    let canon_repo = fs::canonicalize(opts.source_checkout).map_err(|e| {
        format!(
            "--source-checkout {}: canonicalize failed: {e}",
            opts.source_checkout.display()
        )
    })?;

    let recipes = load_recipe_or_set(opts.input_path, Some(&canon_repo), opts.validate_opts)?;

    // Collect every Cargo manifest + lockfile in deterministic order.
    let mut manifest_paths: Vec<PathBuf> = Vec::new();
    let mut lock_paths: Vec<PathBuf> = Vec::new();
    let mut seen_manifests: BTreeSet<PathBuf> = BTreeSet::new();

    for recipe in &recipes {
        if recipe.build.kind != "cargo" {
            continue;
        }
        let primary_rel_manifest = match &recipe.source.subdir {
            Some(sub) => format!("{sub}/Cargo.toml"),
            None => "Cargo.toml".to_string(),
        };
        let primary_rel_lock = match &recipe.source.subdir {
            Some(sub) => format!("{sub}/Cargo.lock"),
            None => "Cargo.lock".to_string(),
        };
        let mpath = resolve_safe_rel_file(&canon_repo, &primary_rel_manifest)?;
        let lpath = resolve_safe_rel_file(&canon_repo, &primary_rel_lock)?;
        if seen_manifests.insert(mpath.clone()) {
            manifest_paths.push(mpath);
            lock_paths.push(lpath);
        }

        for extra in &recipe.build.extra_crates {
            let ex_manifest = format!("{}/Cargo.toml", extra.subdir);
            let ex_lock = format!("{}/Cargo.lock", extra.subdir);
            let em = resolve_safe_rel_file(&canon_repo, &ex_manifest)?;
            let el = resolve_safe_rel_file(&canon_repo, &ex_lock)?;
            if seen_manifests.insert(em.clone()) {
                manifest_paths.push(em);
                lock_paths.push(el);
            }
        }
    }

    if manifest_paths.is_empty() {
        return Err("no cargo recipes found to vendor".into());
    }

    // Validate output vendor directory (must be non-symlink, empty if existing),
    // rejecting leading `-` before creating or canonicalizing.
    let _ = path_to_clean_arg(opts.out_vendor_dir, "--out vendor dir")?;
    ensure_empty_real_dir(opts.out_vendor_dir, "--out")?;
    let canon_out_vendor = fs::canonicalize(opts.out_vendor_dir).map_err(|e| {
        format!(
            "--out {}: canonicalize failed: {e}",
            opts.out_vendor_dir.display()
        )
    })?;
    if let Some(arc) = opts.archive_out {
        if fs::symlink_metadata(arc).is_ok() {
            return Err(format!(
                "--archive {}: destination already exists (refusing to overwrite)",
                arc.display()
            ));
        }
        if let Some(parent) = arc.parent() {
            if !parent.as_os_str().is_empty() {
                let pm = fs::symlink_metadata(parent)
                    .map_err(|e| format!("--archive parent {}: {e}", parent.display()))?;
                if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
                    return Err(format!(
                        "--archive parent {}: must be an existing real directory",
                        parent.display()
                    ));
                }
            }
        }
    }

    let (cargo_bin, _rustc_bin, _sysroot) = build::resolve_host_toolchain()?;

    let mut args: Vec<String> = vec![
        "vendor".to_string(),
        "--locked".to_string(),
        "--manifest-path".to_string(),
        path_to_clean_arg(&manifest_paths[0], "manifest path")?,
    ];
    for extra_manifest in &manifest_paths[1..] {
        args.push("--sync".to_string());
        args.push(path_to_clean_arg(extra_manifest, "sync manifest path")?);
    }
    args.push("--".to_string());
    args.push(path_to_clean_arg(&canon_out_vendor, "--out vendor dir")?);

    run_cargo_vendor_bounded(
        &cargo_bin,
        &canon_repo,
        &args,
        Duration::from_secs(opts.timeout_secs.max(1)),
    )?;

    // `cargo vendor` omits creating the directory when there are 0 external deps.
    if fs::symlink_metadata(&canon_out_vendor).is_err() {
        create_dir_strict(&canon_out_vendor, 0o755)?;
    }

    // Verify EVERY third-party crate in EVERY Cargo.lock exists in out_vendor_dir.
    let vidx = audit::index_vendor_manifests(&canon_out_vendor)?;
    let mut missing = Vec::new();
    for lp in &lock_paths {
        for (name, version, source) in audit::parse_cargo_lock_packages(lp)? {
            if let Some(src) = source.as_deref() {
                if (src.starts_with("registry+")
                    || src.starts_with("sparse+")
                    || src.starts_with("git+"))
                    && !vidx.contains_key(&(name.clone(), version.clone()))
                {
                    missing.push(format!("{name} {version} (from {})", lp.display()));
                }
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "vendor verification failed; missing crate(s) in {}:\n  {}",
            opts.out_vendor_dir.display(),
            missing.join("\n  ")
        ));
    }

    let archive_sha256 = match opts.archive_out {
        Some(arc_path) => Some(write_deterministic_tar_gz(opts.out_vendor_dir, arc_path)?),
        None => None,
    };

    Ok(VendorResult {
        recipe_count: recipes.len(),
        manifest_count: manifest_paths.len(),
        vendored_crate_count: vidx.len(),
        out_vendor_dir: opts.out_vendor_dir.to_path_buf(),
        archive_sha256,
    })
}

/// Options for `fabrica build-set`.
#[derive(Debug, Clone)]
pub struct BuildSetOpts<'a> {
    pub set_path: &'a Path,
    pub source_checkout: &'a Path,
    pub vendor_dir: Option<&'a Path>,
    pub vendor_archive: Option<&'a Path>,
    pub out_dir: &'a Path,
    pub stage_bin_dir: Option<&'a Path>,
    pub stage_lib_dir: Option<&'a Path>,
    pub cross: Option<&'a HostCrossConfig>,
    pub only: Option<&'a [String]>,
    pub validate_opts: ValidateOpts,
    pub enforce_license: bool,
}

#[derive(Debug, Clone)]
pub struct BuildSetResult {
    pub set_name: String,
    pub built_packages: Vec<opifex::sign::Package>,
    pub staged_bins: Vec<(String, PathBuf)>,
    pub staged_libs: Vec<(String, PathBuf)>,
    pub manifest_list_path: PathBuf,
}

/// Full provenance key for a binary declared in a recipe, used by
/// `--stage-bin-dir` to distinguish genuine collisions from identical shared
/// `[[build.extra_crates]]` companion workers (e.g. `officina-convert`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct BinStageSpec {
    is_extra_crate: bool,
    build_kind: String,
    subdir: Option<String>,
    lock_sha256: String,
    package: Option<String>,
    features: Vec<String>,
    no_default_features: bool,
    profile: String,
    target: Option<String>,
    source_date_epoch: u64,
    no_std_static: bool,
    strip: bool,
    patches: Vec<crate::recipe::PatchSpec>,
}

fn recipe_bin_specs(recipe: &Recipe) -> Vec<(String, BinStageSpec)> {
    let mut out = Vec::new();
    let mut primary_feats = recipe.build.features.clone();
    primary_feats.sort();
    let primary_spec = BinStageSpec {
        is_extra_crate: false,
        build_kind: recipe.build.kind.clone(),
        subdir: recipe.source.subdir.clone(),
        lock_sha256: recipe.source.lock_sha256.clone(),
        package: recipe.build.package.clone(),
        features: primary_feats,
        no_default_features: recipe.build.no_default_features,
        profile: recipe.build.profile.clone(),
        target: recipe.build.target.clone(),
        source_date_epoch: recipe.effective_source_date_epoch(),
        no_std_static: recipe.build.no_std_static,
        strip: recipe.output.strip,
        patches: recipe.patches.clone(),
    };
    for bin in &recipe.build.bins {
        out.push((bin.clone(), primary_spec.clone()));
    }
    for ec in &recipe.build.extra_crates {
        let mut ec_feats = ec.features.clone();
        ec_feats.sort();
        let ec_spec = BinStageSpec {
            is_extra_crate: true,
            build_kind: recipe.build.kind.clone(),
            subdir: Some(ec.subdir.clone()),
            lock_sha256: ec.lock_sha256.clone(),
            package: ec.package.clone(),
            features: ec_feats,
            no_default_features: ec.no_default_features,
            profile: recipe.build.profile.clone(),
            target: recipe.build.target.clone(),
            source_date_epoch: recipe.effective_source_date_epoch(),
            no_std_static: recipe.build.no_std_static,
            strip: recipe.output.strip,
            patches: recipe.patches.clone(),
        };
        for bin in &ec.bins {
            out.push((bin.clone(), ec_spec.clone()));
        }
    }
    out
}

/// Execute `fabrica build-set`:
/// 1. Validates the set and all referenced recipes (plus optional `--only` filter).
/// 2. Stages the clean monorepo checkout ONCE (skipping `.git`, `target`, `scratch`,
///    `.cargo`, `freebsd-src`, and VM/archive artifacts) and optional vendor tree ONCE.
/// 3. Builds every selected recipe in deterministic order through Fabrica's real
///    offline `--locked` pipeline into `<out>/<pkg-id>/`.
/// 4. Optionally stages all verified binaries into `<stage-bin-dir>/` (mode 0755)
///    and verified shared/static libraries into `<stage-lib-dir>/` (mode 0644),
///    failing closed on collisions and verifying SHA-256 on every staged file.
/// 5. Writes `<out>/build-manifest.list` (`<id> <version> sha256:<content> sha256:<manifest>`).
pub fn build_recipe_set(opts: BuildSetOpts<'_>) -> Result<BuildSetResult, String> {
    if opts.vendor_dir.is_some() && opts.vendor_archive.is_some() {
        return Err("specify at most one of --vendor-dir or --vendor-archive".into());
    }
    let repo_meta = fs::symlink_metadata(opts.source_checkout)
        .map_err(|e| format!("--source-checkout {}: {e}", opts.source_checkout.display()))?;
    if repo_meta.file_type().is_symlink() || !repo_meta.file_type().is_dir() {
        return Err(format!(
            "--source-checkout {}: must be a real directory (not a symlink)",
            opts.source_checkout.display()
        ));
    }

    if let Some(c) = opts.cross {
        c.validate()?;
    }

    let (set, all_loaded) = load_and_validate_set(
        opts.set_path,
        Some(opts.source_checkout),
        opts.validate_opts,
    )?;
    let selected = match opts.only {
        Some(ids) => filter_recipes_only(all_loaded, ids)?,
        None => all_loaded,
    };

    let host_native = opts
        .cross
        .and_then(|c| c.target.as_deref())
        == Some(build::HOST_TARGET_SENTINEL);
    if host_native {
        for item in &selected {
            if item.recipe.build.no_std_static {
                return Err(format!(
                    "build-set recipe {} ({}): [build].no_std_static requires an explicit target triple (cannot use --target host)",
                    item.recipe.package.id, item.rel_path
                ));
            }
        }
    }

    // Pre-check binary collisions across ALL selected recipes BEFORE compiling when
    // `--stage-bin-dir` is requested. A duplicate bin name is permitted ONLY when
    // both recipes declare an identical `[[build.extra_crates]]` companion build
    // spec (and is later SHA-256 verified byte-identical without overwriting).
    let mut allowed_dedup_bins: BTreeSet<String> = BTreeSet::new();
    let stage_bin_dev_ino = if let Some(stage_dir) = opts.stage_bin_dir {
        let mut owner_by_bin: BTreeMap<String, (String, BinStageSpec)> = BTreeMap::new();
        for item in &selected {
            for (bin, spec) in recipe_bin_specs(&item.recipe) {
                if let Some((prev_pkg, prev_spec)) = owner_by_bin.get(&bin) {
                    if prev_spec.is_extra_crate && spec.is_extra_crate && *prev_spec == spec {
                        allowed_dedup_bins.insert(bin);
                    } else {
                        return Err(format!(
                            "--stage-bin-dir binary filename collision on {:?}: declared by both {} and {}",
                            bin, prev_pkg, item.recipe.package.id
                        ));
                    }
                } else {
                    owner_by_bin.insert(bin, (item.recipe.package.id.clone(), spec));
                }
            }
        }
        let dev_ino = ensure_creatable_real_dir(stage_dir, "--stage-bin-dir")?;
        for bin in owner_by_bin.keys() {
            if fs::symlink_metadata(stage_dir.join(bin)).is_ok() {
                return Err(format!(
                    "--stage-bin-dir {}: binary {:?} already exists (refusing to overwrite)",
                    stage_dir.display(),
                    bin
                ));
            }
        }
        Some(dev_ino)
    } else {
        None
    };

    // Pre-check library collisions across ALL selected recipes BEFORE compiling when
    // `--stage-lib-dir` is requested.
    let stage_lib_dev_ino = if let Some(stage_lib_dir) = opts.stage_lib_dir {
        let mut owner_by_lib: BTreeMap<String, String> = BTreeMap::new();
        for item in &selected {
            for lib in item
                .recipe
                .output
                .libs
                .iter()
                .chain(item.recipe.output.static_libs.iter())
            {
                if let Some(prev_pkg) =
                    owner_by_lib.insert(lib.clone(), item.recipe.package.id.clone())
                {
                    return Err(format!(
                        "--stage-lib-dir library filename collision on {:?}: declared by both {} and {}",
                        lib, prev_pkg, item.recipe.package.id
                    ));
                }
            }
        }
        let dev_ino = ensure_creatable_real_dir(stage_lib_dir, "--stage-lib-dir")?;
        for lib in owner_by_lib.keys() {
            if fs::symlink_metadata(stage_lib_dir.join(lib)).is_ok() {
                return Err(format!(
                    "--stage-lib-dir {}: library {:?} already exists (refusing to overwrite)",
                    stage_lib_dir.display(),
                    lib
                ));
            }
        }
        Some(dev_ino)
    } else {
        None
    };

    ensure_empty_real_dir(opts.out_dir, "--out")?;

    // Stage the clean workspace checkout ONCE into a private 0700 set staging dir.
    let set_tmp = tempfile::Builder::new()
        .prefix("fabrica-set-")
        .tempdir()
        .map_err(|e| format!("create set staging dir: {e}"))?;
    fs::set_permissions(set_tmp.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod set staging dir: {e}"))?;

    let shared_src = set_tmp.path().join("src");
    create_dir_strict(&shared_src, 0o755)?;
    fetch::stage_workspace_checkout(opts.source_checkout, &shared_src, FetchLimits::default())?;

    let shared_vendor: Option<PathBuf> = match (opts.vendor_dir, opts.vendor_archive) {
        (Some(vdir), None) => {
            let dst = set_tmp.path().join("vendor");
            create_dir_strict(&dst, 0o755)?;
            fetch::copy_dir_nofollow(vdir, &dst, FetchLimits::default(), false)?;
            Some(dst)
        }
        (None, Some(vtar)) => {
            let dst = set_tmp.path().join("vendor");
            create_dir_strict(&dst, 0o755)?;
            let pins: Vec<(&str, &str)> = selected
                .iter()
                .filter_map(|item| {
                    item.recipe
                        .source
                        .vendor_sha256
                        .as_deref()
                        .map(|sha| (item.recipe.package.id.as_str(), sha))
                })
                .collect();
            let _ = fetch::extract_local_tar_with_pins(
                vtar,
                &pins,
                &dst,
                FetchLimits::default(),
                false,
            )?;
            Some(dst)
        }
        (None, None) => None,
        (Some(_), Some(_)) => unreachable!(),
    };

    // Pre-build a single shared `build_std_vendor` inside `set_tmp` whenever
    // any selected Cargo recipe will use `-Z build-std` (including `no_std_static`),
    // avoiding both per-recipe vendor re-copying and per-recipe `RUSTFLAGS` drift.
    let (_cargo_bin, _rustc_bin, rustc_sysroot) = build::resolve_host_toolchain()?;
    let any_build_std = if host_native {
        false
    } else {
        selected.iter().any(|item| {
            if item.recipe.build.kind != "cargo" {
                return false;
            }
            if item.recipe.build.no_std_static {
                return true;
            }
            let eff_target = opts
                .cross
                .and_then(|c| c.target.as_deref())
                .or(item.recipe.build.target.as_deref());
            let explicit_bs = opts.cross.is_some_and(|c| c.build_std);
            build::effective_build_std(explicit_bs, eff_target, rustc_sysroot.as_deref())
        })
    };
    let shared_build_std_vendor = if any_build_std {
        if let Some(ref sr) = rustc_sysroot {
            let dst = set_tmp.path().join("build_std_vendor");
            build::create_merged_build_std_vendor(shared_vendor.as_deref(), &dst, sr)?
        } else {
            None
        }
    } else {
        None
    };

    // When `--cargo-target-cache` is enabled, also share a single `CARGO_HOME`
    // across recipes in this set so `CARGO_HOME` and `RUSTFLAGS` stay 100%
    // identical across recipes. Point `config.toml` strictly at the pure app
    // vendor tree (never `shared_build_std_vendor`!) so non-`build-std` recipes
    // never see `rust-src` crates; `build-std` recipes override via CLI
    // `--config` ONLY after `verify_recipe_lockfiles_vendored` passes.
    let shared_cargo_home = if opts
        .cross
        .and_then(|c| c.cargo_target_cache.as_ref())
        .is_some()
    {
        let ch = set_tmp.path().join("cargo_home");
        create_dir_strict(&ch, 0o700)?;
        let pure_vendor: PathBuf = if let Some(ref sv) = shared_vendor {
            sv.clone()
        } else {
            let empty_v = set_tmp.path().join("vendor_empty");
            create_dir_strict(&empty_v, 0o755)?;
            empty_v
        };
        let cfg_text = fetch::render_offline_cargo_config(&pure_vendor)?;
        write_file_excl_nofollow(&ch.join("config.toml"), cfg_text.as_bytes(), 0o444)?;
        Some(ch)
    } else {
        None
    };

    let host_backend = HostIsolated {
        cross: opts.cross.cloned(),
        shared_build_std_vendor,
        shared_cargo_home,
    };

    let mut built_packages = Vec::with_capacity(selected.len());
    let mut staged_bins = Vec::new();
    let mut staged_bin_hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut staged_libs = Vec::new();
    let mut seen_staged_libs = BTreeSet::new();
    let mut manifest_lines = String::new();

    for item in &selected {
        let recipe = &item.recipe;
        let pkg_out = opts.out_dir.join(&recipe.package.id);
        create_dir_strict(&pkg_out, 0o755)?;

        let recipe_dir = item.abs_path.parent();
        let patch_dir = (!recipe.patches.is_empty()).then_some(recipe_dir).flatten();
        let manifest_dir = if recipe.package.kind != "system" {
            recipe_dir.and_then(|rd| {
                fs::symlink_metadata(rd.join(&recipe.build.manifest))
                    .ok()
                    .and_then(|m| m.file_type().is_file().then_some(rd))
            })
        } else {
            None
        };

        let stage_opts = StageOpts {
            source: SourceInput::PreStagedReadOnly(&shared_src),
            vendor: match &shared_vendor {
                Some(v) => VendorInput::PreStagedReadOnly(v.as_path()),
                None => VendorInput::None,
            },
            patch_dir,
            manifest_dir,
            limits: FetchLimits::default(),
        };
        let audit_opts = AuditOpts {
            enforce_permissive_license: opts.enforce_license,
            max_output_bytes: recipe.limits.max_output_bytes,
            allow_in_tree_symlinks: false,
        };

        let res = build::build_from_recipe_with_backend(
            recipe,
            stage_opts,
            &host_backend,
            &pkg_out,
            audit_opts,
            false,
        )
        .map_err(|e| format!("build-set recipe {} ({}): {e}", recipe.package.id, item.rel_path))?;

        if let (Some(stage_dir), Some(ref pinned_dir)) = (opts.stage_bin_dir, &stage_bin_dev_ino) {
            verify_dir_dev_ino(stage_dir, pinned_dir, "--stage-bin-dir")?;
            let declared_bins: BTreeSet<&str> = recipe.all_bins().into_iter().collect();
            for (bin_name, built_path) in &res.built_bins {
                if !declared_bins.contains(bin_name.as_str()) {
                    // Skip `.so` / `.a` libraries listed in `built_bins`.
                    continue;
                }
                let dst = stage_dir.join(bin_name);
                if let Some(expected_sha) = staged_bin_hashes.get(bin_name) {
                    if !allowed_dedup_bins.contains(bin_name) {
                        return Err(format!(
                            "--stage-bin-dir collision on binary {:?}",
                            bin_name
                        ));
                    }
                    verify_identical_staged_bin(
                        built_path,
                        &dst,
                        bin_name,
                        expected_sha,
                        recipe.limits.max_output_bytes,
                    )?;
                } else {
                    let sha = copy_verified_file_excl(
                        built_path,
                        &dst,
                        0o755,
                        recipe.limits.max_output_bytes,
                        "bin",
                    )?;
                    staged_bin_hashes.insert(bin_name.clone(), sha);
                    staged_bins.push((bin_name.clone(), dst));
                }
            }
        }

        if let (Some(stage_lib_dir), Some(ref pinned_dir)) =
            (opts.stage_lib_dir, &stage_lib_dev_ino)
        {
            verify_dir_dev_ino(stage_lib_dir, pinned_dir, "--stage-lib-dir")?;
            let declared_libs: BTreeSet<&str> = recipe
                .output
                .libs
                .iter()
                .chain(recipe.output.static_libs.iter())
                .map(String::as_str)
                .collect();
            for (lib_name, built_path) in &res.built_bins {
                if !declared_libs.contains(lib_name.as_str()) {
                    continue;
                }
                let expected_rel = PathBuf::from("lib").join(lib_name);
                if built_path.strip_prefix(&pkg_out).ok() != Some(expected_rel.as_path()) {
                    continue;
                }
                if !seen_staged_libs.insert(lib_name.clone()) {
                    return Err(format!(
                        "--stage-lib-dir collision on library {:?}",
                        lib_name
                    ));
                }
                let dst = stage_lib_dir.join(lib_name);
                let _sha = copy_verified_file_excl(
                    built_path,
                    &dst,
                    0o644,
                    recipe.limits.max_output_bytes,
                    "lib",
                )?;
                staged_libs.push((lib_name.clone(), dst));
            }
        }

        manifest_lines.push_str(&res.audit.package.line());
        manifest_lines.push('\n');
        built_packages.push(res.audit.package);
    }

    let manifest_list_path = opts.out_dir.join(BUILD_MANIFEST_LIST);
    write_file_excl_nofollow(&manifest_list_path, manifest_lines.as_bytes(), 0o644)?;

    Ok(BuildSetResult {
        set_name: set.set.name,
        built_packages,
        staged_bins,
        staged_libs,
        manifest_list_path,
    })
}

fn hash_verified_regular_nofollow(path: &Path, max_bytes: u64, label: &str) -> Result<String, String> {
    let mut r = opifex::content::open_nofollow(path)?;
    let meta = r
        .metadata()
        .map_err(|e| format!("{}: stat failed: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.mode() & 0o7000 != 0 {
        return Err(format!(
            "{}: setuid/setgid/sticky {label} refused",
            path.display()
        ));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{}: {label} exceeds max_output_bytes ({} > {max_bytes})",
            path.display(),
            meta.len()
        ));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = r
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| format!("hashed {label} byte count overflow"))?;
        if total > max_bytes {
            return Err(format!(
                "{}: grew past max_output_bytes during SHA-256 verification",
                path.display()
            ));
        }
        hasher.update(&buf[..n]);
    }
    Ok(opifex::content::hex(&hasher.finalize()))
}

fn verify_identical_staged_bin(
    built_path: &Path,
    staged_dst: &Path,
    bin_name: &str,
    expected_sha: &str,
    max_bytes: u64,
) -> Result<(), String> {
    let src_sha = hash_verified_regular_nofollow(built_path, max_bytes, "bin")?;
    let dst_sha = hash_verified_regular_nofollow(staged_dst, max_bytes, "bin")?;
    if src_sha != expected_sha || dst_sha != expected_sha {
        return Err(format!(
            "--stage-bin-dir binary {:?} SHA-256 mismatch across recipes (expected {}, got built={}, staged={})",
            bin_name, expected_sha, src_sha, dst_sha
        ));
    }
    Ok(())
}

fn copy_verified_file_excl(
    src: &Path,
    dst: &Path,
    mode: u32,
    max_bytes: u64,
    label: &str,
) -> Result<String, String> {
    let mut r = opifex::content::open_nofollow(src)?;
    let meta = r
        .metadata()
        .map_err(|e| format!("{}: stat failed: {e}", src.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", src.display()));
    }
    if meta.mode() & 0o7000 != 0 {
        return Err(format!(
            "{}: setuid/setgid/sticky {label} refused",
            src.display()
        ));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{}: {label} exceeds max_output_bytes ({} > {max_bytes})",
            src.display(),
            meta.len()
        ));
    }
    let mut w = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(dst)
        .map_err(|e| format!("stage {label} {}: {e}", dst.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let write_res = (|| -> Result<String, String> {
        loop {
            let n = r
                .read(&mut buf)
                .map_err(|e| format!("read {}: {e}", src.display()))?;
            if n == 0 {
                break;
            }
            total = total
                .checked_add(n as u64)
                .ok_or_else(|| format!("staged {label} byte count overflow"))?;
            if total > max_bytes {
                return Err(format!(
                    "{}: grew past max_output_bytes during stage",
                    src.display()
                ));
            }
            hasher.update(&buf[..n]);
            w.write_all(&buf[..n])
                .map_err(|e| format!("write {}: {e}", dst.display()))?;
        }
        w.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| format!("fchmod {}: {e}", dst.display()))?;
        Ok(opifex::content::hex(&hasher.finalize()))
    })();
    drop(w);
    let src_sha = match write_res {
        Ok(sha) => sha,
        Err(err) => {
            let _ = fs::remove_file(dst);
            return Err(err);
        }
    };
    let dst_sha = match hash_verified_regular_nofollow(dst, max_bytes, label) {
        Ok(sha) => sha,
        Err(err) => {
            let _ = fs::remove_file(dst);
            return Err(err);
        }
    };
    if dst_sha != src_sha {
        let _ = fs::remove_file(dst);
        return Err(format!(
            "stage {label} {}: SHA-256 verification failed after copy (expected {src_sha}, got {dst_sha})",
            dst.display()
        ));
    }
    Ok(src_sha)
}

fn open_real_dir_pinned(dir: &Path, label: &str) -> Result<fs::File, String> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|e| format!("{label} {}: open directory failed: {e}", dir.display()))?;
    let m = f
        .metadata()
        .map_err(|e| format!("{label} {}: fstat failed: {e}", dir.display()))?;
    if !m.file_type().is_dir() {
        return Err(format!("{label} {}: not a real directory", dir.display()));
    }
    Ok(f)
}

fn ensure_creatable_real_dir(dir: &Path, label: &str) -> Result<fs::File, String> {
    if dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{label} {}: must not contain `..`", dir.display()));
    }
    match fs::symlink_metadata(dir) {
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_dir() => {
            open_real_dir_pinned(dir, label)
        }
        Ok(_) => Err(format!(
            "{label} {}: exists and is not a real directory (symlinks refused)",
            dir.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            for anc in dir.ancestors().skip(1) {
                if anc.as_os_str().is_empty() {
                    break;
                }
                match fs::symlink_metadata(anc) {
                    Ok(am) => {
                        if am.file_type().is_symlink() || !am.file_type().is_dir() {
                            return Err(format!(
                                "{label} ancestor {}: must be a real directory (not a symlink)",
                                anc.display()
                            ));
                        }
                        break;
                    }
                    Err(ae) if ae.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(ae) => return Err(format!("{label} ancestor {}: {ae}", anc.display())),
                }
            }
            fs::create_dir_all(dir)
                .map_err(|ce| format!("mkdir {label} {}: {ce}", dir.display()))?;
            open_real_dir_pinned(dir, label)
        }
        Err(e) => Err(format!("{label} {}: {e}", dir.display())),
    }
}

fn verify_dir_dev_ino(dir: &Path, pinned: &fs::File, label: &str) -> Result<(), String> {
    let expected = pinned
        .metadata()
        .map_err(|e| format!("{label} {}: fstat pinned dir failed: {e}", dir.display()))?;
    let m = fs::symlink_metadata(dir)
        .map_err(|e| format!("{label} {}: {e}", dir.display()))?;
    if m.file_type().is_symlink() || !m.file_type().is_dir() {
        return Err(format!(
            "{label} {}: replaced with non-directory or symlink (TOCTOU refused)",
            dir.display()
        ));
    }
    if (m.dev(), m.ino()) != (expected.dev(), expected.ino()) {
        return Err(format!(
            "{label} {}: directory identity (dev, ino) changed during build-set (TOCTOU refused)",
            dir.display()
        ));
    }
    Ok(())
}

fn ensure_empty_real_dir(dir: &Path, label: &str) -> Result<(), String> {
    let _ = ensure_creatable_real_dir(dir, label)?;
    if fs::read_dir(dir)
        .map_err(|e| format!("{label} {}: {e}", dir.display()))?
        .next()
        .is_some()
    {
        return Err(format!("{label} {}: directory must be empty", dir.display()));
    }
    Ok(())
}

fn path_to_clean_arg(p: &Path, label: &str) -> Result<String, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("{label}: path is not valid UTF-8"))?;
    if s.is_empty() || s.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("{label}: path contains control characters"));
    }
    if s.starts_with('-') {
        return Err(format!(
            "{label} {:?}: path must not start with `-` (flag injection refused)",
            s
        ));
    }
    Ok(s.to_string())
}

fn kill_vendor_pgrp(child: &mut std::process::Child) {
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

fn drain_bounded_text<R: Read>(pipe: Option<R>, max_bytes: usize) -> String {
    let Some(mut r) = pipe else {
        return String::new();
    };
    let mut captured = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = max_bytes.saturating_sub(captured.len());
                if room > 0 {
                    captured.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&captured).into_owned()
}

fn run_cargo_vendor_bounded(
    cargo_bin: &Path,
    cwd: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<(String, String), String> {
    let mut cmd = Command::new(cargo_bin);
    cmd.current_dir(cwd);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {} vendor: {e}", cargo_bin.display()))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_t = thread::spawn(move || drain_bounded_text(stdout_pipe, MAX_VENDOR_LOG_BYTES));
    let err_t = thread::spawn(move || drain_bounded_text(stderr_pipe, MAX_VENDOR_LOG_BYTES));

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    kill_vendor_pgrp(&mut child);
                    let _ = out_t.join();
                    let _ = err_t.join();
                    return Err(format!(
                        "cargo vendor exceeded wall-clock timeout ({}s)",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                kill_vendor_pgrp(&mut child);
                let _ = out_t.join();
                let _ = err_t.join();
                return Err(format!("wait on cargo vendor failed: {e}"));
            }
        }
    };

    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "cargo vendor failed (exit {:?}):\n{}",
            status.code(),
            stderr.trim()
        ));
    }
    Ok((stdout, stderr))
}

// ---------------------------------------------------------------------------
// Deterministic Pure-Rust POSIX USTAR + PAX `.tar.gz` Writer
// ---------------------------------------------------------------------------

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finalize_hex_and_inner(mut self) -> Result<(String, W), String> {
        self.inner.flush().map_err(|e| format!("flush archive: {e}"))?;
        Ok((opifex::content::hex(&self.hasher.finalize()), self.inner))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Write a bit-for-bit deterministic `.tar.gz` archive of `src_dir` to
/// `out_archive` via `O_EXCL | O_NOFOLLOW` (sorted paths, `mtime = 0`,
/// `uid = 0`, `gid = 0`, normalized modes, PAX headers for paths > 100 bytes,
/// refusing symlinks, hardlinks, setuid/setgid/sticky, and special files).
/// Returns the lowercase 64-char SHA-256 hex digest of the written `.tar.gz`.
pub fn write_deterministic_tar_gz(src_dir: &Path, out_archive: &Path) -> Result<String, String> {
    let root_meta = fs::symlink_metadata(src_dir)
        .map_err(|e| format!("{}: {e}", src_dir.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(format!(
            "{}: archive source must be a real directory (not a symlink)",
            src_dir.display()
        ));
    }

    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o644)
        .open(out_archive)
        .map_err(|e| format!("create archive {}: {e}", out_archive.display()))?;

    let limits = FetchLimits::default();
    let result = (|| -> Result<String, String> {
        let hw = HashingWriter::new(file);
        let mut gz = GzBuilder::new()
            .mtime(0)
            .write(hw, Compression::default());
        let mut entries = 0usize;
        let mut total_bytes = 0u64;
        write_tar_dir_recursive(
            src_dir,
            "",
            0,
            limits,
            &mut entries,
            &mut total_bytes,
            &mut gz,
        )?;
        // Two 512-byte zero blocks terminate a POSIX tar archive.
        gz.write_all(&[0u8; 1024])
            .map_err(|e| format!("write tar EOF blocks: {e}"))?;
        let hw = gz
            .finish()
            .map_err(|e| format!("finish gzip stream: {e}"))?;
        let (sha, file) = hw.finalize_hex_and_inner()?;
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("fchmod archive {}: {e}", out_archive.display()))?;
        Ok(sha)
    })();

    if result.is_err() {
        let _ = fs::remove_file(out_archive);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn write_tar_dir_recursive<W: Write>(
    root: &Path,
    rel: &str,
    depth: usize,
    limits: FetchLimits,
    entries: &mut usize,
    total_bytes: &mut u64,
    out: &mut W,
) -> Result<(), String> {
    if depth > MAX_ARCHIVE_DEPTH {
        return Err(format!(
            "directory exceeds max archive depth {MAX_ARCHIVE_DEPTH}"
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
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(format!("unsafe filename {:?} in archive source", name));
        }
        let rel_path = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let full = root.join(&rel_path);
        let meta =
            fs::symlink_metadata(&full).map_err(|e| format!("{}: {e}", full.display()))?;
        let ft = meta.file_type();
        let mode = meta.mode() & 0o7777;

        if ft.is_symlink() {
            return Err(format!("{rel_path}: symlink refused in deterministic archive"));
        }
        if mode & 0o7000 != 0 {
            return Err(format!(
                "{rel_path}: setuid/setgid/sticky mode ({mode:04o}) refused in deterministic archive"
            ));
        }
        *entries = entries
            .checked_add(1)
            .ok_or_else(|| "archive entry count overflow".to_string())?;
        if *entries > limits.max_entries {
            return Err(format!(
                "archive source exceeds max_entries ({})",
                limits.max_entries
            ));
        }

        if ft.is_dir() {
            let dir_path = format!("{rel_path}/");
            write_tar_entry_header(out, &dir_path, 0o755, 0, b'5')?;
            write_tar_dir_recursive(
                root,
                &rel_path,
                depth + 1,
                limits,
                entries,
                total_bytes,
                out,
            )?;
        } else if ft.is_file() {
            if meta.nlink() > 1 {
                return Err(format!(
                    "{rel_path}: hardlink (nlink={}) refused in deterministic archive",
                    meta.nlink()
                ));
            }
            let mut f = opifex::content::open_nofollow(&full)?;
            let fmeta = f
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
            let norm_mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            write_tar_entry_header(out, &rel_path, norm_mode, size, b'0')?;

            let mut buf = [0u8; 64 * 1024];
            let mut written = 0u64;
            loop {
                let n = f
                    .read(&mut buf)
                    .map_err(|e| format!("{rel_path}: read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                written = written
                    .checked_add(n as u64)
                    .ok_or_else(|| "archive byte overflow".to_string())?;
                if written > size {
                    return Err(format!("{rel_path}: file grew while archiving"));
                }
                *total_bytes = total_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| "archive total byte overflow".to_string())?;
                if *total_bytes > limits.max_unpacked_bytes {
                    return Err(format!(
                        "archive source exceeds max_unpacked_bytes ({})",
                        limits.max_unpacked_bytes
                    ));
                }
                out.write_all(&buf[..n])
                    .map_err(|e| format!("write tar body for {rel_path}: {e}"))?;
            }
            if written != size {
                return Err(format!("{rel_path}: file shrank while archiving"));
            }
            let pad = (512 - (size % 512)) % 512;
            if pad > 0 {
                out.write_all(&[0u8; 512][..pad as usize])
                    .map_err(|e| format!("write tar padding for {rel_path}: {e}"))?;
            }
        } else {
            return Err(format!(
                "{rel_path}: special file refused in deterministic archive"
            ));
        }
    }
    Ok(())
}

fn write_tar_entry_header<W: Write>(
    out: &mut W,
    path: &str,
    mode: u32,
    size: u64,
    typeflag: u8,
) -> Result<(), String> {
    // Emit a POSIX PAX extended header if path doesn't fit cleanly in ustar's 100-byte name.
    let needs_pax_path = path.len() > 100;
    let needs_pax_size = size > 0o77_777_777_777;
    if needs_pax_path || needs_pax_size {
        let mut pax_body = Vec::new();
        if needs_pax_path {
            pax_body.extend_from_slice(&format_pax_record("path", path));
        }
        if needs_pax_size {
            pax_body.extend_from_slice(&format_pax_record("size", &size.to_string()));
        }
        let pax_name = "PaxHeaders.0/entry";
        let pax_hdr = build_ustar_header(pax_name, 0o644, pax_body.len() as u64, b'x')?;
        out.write_all(&pax_hdr)
            .map_err(|e| format!("write PAX header: {e}"))?;
        out.write_all(&pax_body)
            .map_err(|e| format!("write PAX body: {e}"))?;
        let pad = (512 - (pax_body.len() % 512)) % 512;
        if pad > 0 {
            out.write_all(&[0u8; 512][..pad])
                .map_err(|e| format!("write PAX padding: {e}"))?;
        }
    }

    let ustar_name = if path.len() <= 100 {
        path
    } else {
        // PAX `path=` overrides this placeholder on extraction.
        &path[..path.floor_char_boundary(100)]
    };
    let ustar_size = if needs_pax_size { 0 } else { size };
    let hdr = build_ustar_header(ustar_name, mode, ustar_size, typeflag)?;
    out.write_all(&hdr)
        .map_err(|e| format!("write tar header for {path}: {e}"))
}

fn format_pax_record(key: &str, val: &str) -> Vec<u8> {
    let suffix = format!(" {key}={val}\n");
    let mut len = suffix.len() + 1;
    loop {
        let total = len.to_string().len() + suffix.len();
        if total == len {
            return format!("{len}{suffix}").into_bytes();
        }
        len = total;
    }
}

fn build_ustar_header(name: &str, mode: u32, size: u64, typeflag: u8) -> Result<[u8; 512], String> {
    if name.len() > 100 {
        return Err(format!("ustar name exceeds 100 bytes: {:?}", name));
    }
    let mut hdr = [0u8; 512];
    hdr[..name.len()].copy_from_slice(name.as_bytes());
    write_octal_field(&mut hdr[100..108], u64::from(mode))?;
    write_octal_field(&mut hdr[108..116], 0)?; // uid = 0
    write_octal_field(&mut hdr[116..124], 0)?; // gid = 0
    write_octal_field(&mut hdr[124..136], size)?;
    write_octal_field(&mut hdr[136..148], 0)?; // mtime = 0
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
    let chk = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk.as_bytes());
    Ok(hdr)
}

fn write_octal_field(slot: &mut [u8], val: u64) -> Result<(), String> {
    let width = slot.len().saturating_sub(1);
    let rendered = format!("{val:0width$o}");
    if rendered.len() > width {
        return Err(format!("tar octal field overflow for value {val}"));
    }
    slot[..rendered.len()].copy_from_slice(rendered.as_bytes());
    slot[rendered.len()] = 0;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_set_parsing_and_validation_rules() {
        let valid = r#"
[set]
name = "bootstrap-userspace"
description = "Core Atrium daemons and tools"
recipes = [
  "recipes/org.atrium.system.portcullis/recipe.toml",
  "recipes/org.atrium.curia/recipe.toml",
]
"#;
        let set = RecipeSet::from_str(valid).unwrap();
        assert_eq!(set.set.name, "bootstrap-userspace");
        assert_eq!(set.set.recipes.len(), 2);

        // Unknown field refused (`deny_unknown_fields`).
        let unknown = format!("{valid}\n[extra]\nfoo = 1\n");
        assert!(RecipeSet::from_str(&unknown).is_err());

        // Bad set names refused.
        for bad_name in ["", "-bad", "bad-", "UPPER", "bad_name", "bad/name", &"a".repeat(65)] {
            let s = valid.replace("bootstrap-userspace", bad_name);
            assert!(
                RecipeSet::from_str(&s).is_err(),
                "expected refusal for set name {bad_name:?}"
            );
        }

        // Unsafe recipe paths refused.
        for bad_path in [
            "/etc/passwd",
            "../escape/recipe.toml",
            "recipes//bad/recipe.toml",
            "recipes\\bad\\recipe.toml",
        ] {
            let s = valid.replace("recipes/org.atrium.curia/recipe.toml", bad_path);
            assert!(
                RecipeSet::from_str(&s).is_err(),
                "expected refusal for path {bad_path:?}"
            );
        }

        // Duplicate recipe path refused.
        let dup_path = valid.replace(
            "recipes/org.atrium.curia/recipe.toml",
            "recipes/org.atrium.system.portcullis/recipe.toml",
        );
        assert!(RecipeSet::from_str(&dup_path)
            .unwrap_err()
            .contains("duplicate"));

        // Empty recipes list refused.
        let empty = "[set]\nname = \"empty\"\nrecipes = []\n";
        assert!(RecipeSet::from_str(empty).is_err());
    }

    #[test]
    fn deterministic_tar_gz_is_reproducible_and_roundtrips_long_pax_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("vendor_src");
        let deep = src.join("some-very-long-crate-name-1.2.3/nested-directory-for-pax-testing/another-subdirectory-segment/src");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("very_long_source_filename_exceeding_one_hundred_bytes.rs"), b"pub fn ok() {}\n").unwrap();
        fs::write(src.join("root.txt"), b"hello\n").unwrap();

        let arc1 = tmp.path().join("v1.tar.gz");
        let arc2 = tmp.path().join("v2.tar.gz");
        let sha1 = write_deterministic_tar_gz(&src, &arc1).unwrap();
        let sha2 = write_deterministic_tar_gz(&src, &arc2).unwrap();
        assert_eq!(sha1, sha2, "deterministic tar.gz must be byte-identical");
        assert_eq!(fs::read(&arc1).unwrap(), fs::read(&arc2).unwrap());

        // Must extract cleanly via Fabrica's strict Phase 1 verifier.
        let extracted = tmp.path().join("extracted");
        fs::create_dir(&extracted).unwrap();
        let (entries, _) =
            fetch::extract_verified_tar(&arc1, &sha1, &extracted, FetchLimits::default(), false)
                .unwrap();
        assert!(entries >= 2);
        assert_eq!(fs::read(extracted.join("root.txt")).unwrap(), b"hello\n");
        assert_eq!(
            fs::read(extracted.join("some-very-long-crate-name-1.2.3/nested-directory-for-pax-testing/another-subdirectory-segment/src/very_long_source_filename_exceeding_one_hundred_bytes.rs")).unwrap(),
            b"pub fn ok() {}\n"
        );
    }

    #[test]
    fn stage_file_excl_and_identical_bin_sha256_verification() {
        let tmp = tempfile::tempdir().unwrap();
        let src1 = tmp.path().join("src1");
        let src2_same = tmp.path().join("src2_same");
        let src3_diff = tmp.path().join("src3_diff");
        let staged = tmp.path().join("staged_bin");
        fs::write(&src1, b"\x7fELFidentical-payload").unwrap();
        fs::write(&src2_same, b"\x7fELFidentical-payload").unwrap();
        fs::write(&src3_diff, b"\x7fELFd tampered-payload").unwrap();

        let sha = copy_verified_file_excl(&src1, &staged, 0o644, 1024 * 1024, "lib").unwrap();
        assert_eq!(fs::symlink_metadata(&staged).unwrap().mode() & 0o7777, 0o644);
        // O_EXCL refuses overwriting existing staged file.
        assert!(copy_verified_file_excl(&src2_same, &staged, 0o644, 1024 * 1024, "lib").is_err());

        // Identical SHA-256 passes verification without overwriting.
        verify_identical_staged_bin(&src2_same, &staged, "officina-convert", &sha, 1024 * 1024)
            .unwrap();
        // Different built file SHA-256 fails closed.
        let err =
            verify_identical_staged_bin(&src3_diff, &staged, "officina-convert", &sha, 1024 * 1024)
                .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        // Tampered on-disk staged file also fails closed.
        fs::write(&staged, b"\x7fELFcorrupted").unwrap();
        let err2 =
            verify_identical_staged_bin(&src2_same, &staged, "officina-convert", &sha, 1024 * 1024)
                .unwrap_err();
        assert!(err2.contains("SHA-256 mismatch"), "{err2}");

        // P2-10: verify_dir_dev_ino detects TOCTOU directory replacement (real dir or symlink).
        let sdir = tmp.path().join("stage_dir");
        let pinned = ensure_creatable_real_dir(&sdir, "--stage-bin-dir").unwrap();
        verify_dir_dev_ino(&sdir, &pinned, "--stage-bin-dir").unwrap();
        fs::remove_dir(&sdir).unwrap();
        fs::create_dir(&sdir).unwrap();
        assert!(verify_dir_dev_ino(&sdir, &pinned, "--stage-bin-dir")
            .unwrap_err()
            .contains("TOCTOU"));
        fs::remove_dir(&sdir).unwrap();
        let decoy = tmp.path().join("decoy_dir");
        fs::create_dir(&decoy).unwrap();
        std::os::unix::fs::symlink(&decoy, &sdir).unwrap();
        assert!(verify_dir_dev_ino(&sdir, &pinned, "--stage-bin-dir")
            .unwrap_err()
            .contains("TOCTOU"));
    }
}
