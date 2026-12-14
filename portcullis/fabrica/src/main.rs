//! `fabrica` CLI — Atrium's hermetic, reproducible source-build engine.
//!
//! Subcommands:
//! - `fabrica check <recipe.toml> [--enforce-license] [--allow-file-url]`
//! - `fabrica check-set <set.toml> [--enforce-license] [--allow-file-url]`
//! - `fabrica vendor <recipe.toml | set.toml> --source-checkout <repo> --out <vendor-dir>
//!      [--archive <out.tar.gz>] [--allow-file-url]`
//! - `fabrica build <recipe.toml> [--source-dir <dir> | --source-archive <tar> | --source-checkout <repo>]
//!      [--vendor-dir <dir> | --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>]
//!      [--manifest-dir <dir>] [--patch-dir <dir>] --out <dir>
//!      [--sysroot <dir>] [--target <triple|host>] [--build-std] [--tessera-core-lib <dir>]
//!      [--cargo-target-cache <dir>] [--enforce-license] [--allow-file-url] [--keep-work]
//!      [--jail] [--jaild-socket <path>]`
//! - `fabrica build-set <set.toml> --source-checkout <repo>
//!      [--vendor-dir <dir> | --vendor-archive <tar>] --out <dir> [--stage-bin-dir <dir>]
//!      [--stage-lib-dir <dir>] [--sysroot <dir>] [--target <triple|host>] [--build-std]
//!      [--tessera-core-lib <dir>] [--cargo-target-cache <dir>] [--only <id1,id2>]
//!      [--enforce-license] [--allow-file-url]`
//! - `fabrica repro-check <recipe.toml> [--source-dir <dir> | --source-archive <tar> | --source-checkout <repo>]
//!      [--vendor-dir <dir> | --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>]
//!      [--manifest-dir <dir>] [--patch-dir <dir>] [--sysroot <dir>] [--target <triple|host>]
//!      [--build-std] [--tessera-core-lib <dir>] [--enforce-license] [--allow-file-url]`
//! - `fabrica provenance <recipe.toml> [--out <file>] [--enforce-license]`
//! - `fabrica rebuild-release <release.toml> [--source-dir <dir>]
//!      [--vendor-dir <dir> | --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>]
//!      [--expected-index <file>] --out <dir> [--dev-tag <tag>]
//!      [--enforce-license] [--keep-work] [--jail] [--jaild-socket <path>]`
//! - `fabrica jail-plan <recipe.toml> [--run-id <id>] [--root <path>] [--src <path>]
//!      [--vendor <path>] [--work <path>] [--toolchains <path>] [--fstab <path>]
//!      [--user <name>] [--allow-file-url]`

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fabrica::audit::AuditOpts;
use fabrica::build::{
    self, FreeBsdJailOpts, FreeBsdJailPlan, HostCrossConfig, HostIsolated, SandboxBackend,
};
use fabrica::fetch::{self, FetchLimits, OpifexFetchConfig, SourceInput, StageOpts, VendorInput};
use fabrica::fleet::{self, BuildSetOpts, VendorOpts};
use fabrica::jail_runner::{self, FreeBsdJailRunner};
use fabrica::rebuild::{self, RebuildReleaseOpts, RebuildReleaseOutcome};
use fabrica::recipe::{Recipe, ValidateOpts};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("fabrica: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> &'static str {
    "usage:\n\
     \tfabrica check <recipe.toml> [--enforce-license] [--allow-file-url]\n\
     \tfabrica check-set <set.toml> [--enforce-license] [--allow-file-url]\n\
     \tfabrica vendor <recipe.toml | set.toml> --source-checkout <repo> --out <vendor-dir> [--archive <out.tar.gz>] [--allow-file-url]\n\
     \tfabrica build <recipe.toml> [--source-dir <dir> | --source-archive <tar> | --source-checkout <repo>] [--vendor-dir <dir> | --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>] [--manifest-dir <dir>] [--patch-dir <dir>] --out <dir> [--sysroot <dir>] [--target <triple|host>] [--build-std] [--tessera-core-lib <dir>] [--cargo-target-cache <dir>] [--enforce-license] [--allow-file-url] [--keep-work] [--jail] [--jaild-socket <path>]\n\
     \tfabrica build-set <set.toml> --source-checkout <repo> [--vendor-dir <dir> | --vendor-archive <tar>] --out <dir> [--stage-bin-dir <dir>] [--stage-lib-dir <dir>] [--sysroot <dir>] [--target <triple|host>] [--build-std] [--tessera-core-lib <dir>] [--cargo-target-cache <dir>] [--only <id1,id2>] [--enforce-license] [--allow-file-url]\n\
     \tfabrica repro-check <recipe.toml> [--source-dir <dir> | --source-archive <tar> | --source-checkout <repo>] [--vendor-dir <dir> | --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>] [--manifest-dir <dir>] [--patch-dir <dir>] [--sysroot <dir>] [--target <triple|host>] [--build-std] [--tessera-core-lib <dir>] [--enforce-license] [--allow-file-url]\n\
     \tfabrica provenance <recipe.toml> [--out <file>] [--enforce-license]\n\
     \tfabrica rebuild-release <release.toml> [--source-dir <dir>] [--vendor-dir <dir> | --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>] [--expected-index <file>] --out <dir> [--dev-tag <tag>] [--enforce-license] [--keep-work] [--jail] [--jaild-socket <path>]\n\
     \tfabrica jail-plan <recipe.toml> [--run-id <id>] [--root <path>] [--src <path>] [--vendor <path>] [--work <path>] [--toolchains <path>] [--fstab <path>] [--user <name>] [--allow-file-url]"
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(usage().into());
    };
    let rest = &args[1..];
    match cmd {
        "check" => cmd_check(rest),
        "check-set" => cmd_check_set(rest),
        "vendor" => cmd_vendor(rest),
        "build" => cmd_build(rest),
        "build-set" => cmd_build_set(rest),
        "repro-check" => cmd_repro_check(rest),
        "provenance" => cmd_provenance(rest),
        "rebuild-release" => cmd_rebuild_release(rest),
        "jail-plan" => cmd_jail_plan(rest),
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown subcommand {other:?}\n{}", usage())),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    let val = args
        .get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))?;
    if val.is_empty() || val.contains('\0') {
        return Err(format!("{flag} value must be non-empty without NUL"));
    }
    Ok(val)
}

fn set_unique_path(slot: &mut Option<PathBuf>, val: &str, flag: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate flag {flag}"));
    }
    *slot = Some(PathBuf::from(val));
    Ok(())
}

fn set_unique_string(slot: &mut Option<String>, val: &str, flag: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate flag {flag}"));
    }
    *slot = Some(val.to_string());
    Ok(())
}

fn cmd_check(args: &[String]) -> Result<(), String> {
    let mut recipe_path: Option<PathBuf> = None;
    let mut allow_file_url = false;
    let mut enforce_license = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--allow-file-url" => allow_file_url = true,
            "--enforce-license" => enforce_license = true,
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if recipe_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                recipe_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }
    let recipe_path = recipe_path.ok_or_else(|| "check requires <recipe.toml>".to_string())?;
    let recipe = Recipe::from_file(
        &recipe_path,
        ValidateOpts {
            allow_local_file_url: allow_file_url,
            enforce_permissive_license: enforce_license,
        },
    )?;
    let all_bins = recipe.all_bins();
    println!(
        "ok {} {} ({}, {}, arch={}, build={}, layers=[{}], bins=[{}])",
        recipe.package.id,
        recipe.package.version,
        recipe.package.kind,
        recipe.package.license,
        recipe.toolchain.arch,
        recipe.build.kind,
        recipe.toolchain.layers.join(","),
        all_bins.join(",")
    );
    Ok(())
}

fn cmd_check_set(args: &[String]) -> Result<(), String> {
    let mut set_path: Option<PathBuf> = None;
    let mut allow_file_url = false;
    let mut enforce_license = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--allow-file-url" => allow_file_url = true,
            "--enforce-license" => enforce_license = true,
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if set_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                set_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }
    let set_path = set_path.ok_or_else(|| "check-set requires <set.toml>".to_string())?;
    let (set, loaded) = fleet::load_and_validate_set(
        &set_path,
        None,
        ValidateOpts {
            allow_local_file_url: allow_file_url,
            enforce_permissive_license: enforce_license,
        },
    )?;
    println!("ok set {} ({} recipes)", set.set.name, loaded.len());
    for item in &loaded {
        let bins = item.recipe.all_bins();
        println!(
            "  {} {} ({}, bins=[{}])",
            item.recipe.package.id,
            item.recipe.package.version,
            item.recipe.package.kind,
            bins.join(",")
        );
    }
    Ok(())
}

fn cmd_vendor(args: &[String]) -> Result<(), String> {
    let mut input_path: Option<PathBuf> = None;
    let mut source_checkout: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut archive_out: Option<PathBuf> = None;
    let mut allow_file_url = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--source-checkout" => {
                let v = next_val(args, &mut i, "--source-checkout")?;
                set_unique_path(&mut source_checkout, v, "--source-checkout")?;
            }
            "--out" => {
                let v = next_val(args, &mut i, "--out")?;
                set_unique_path(&mut out_dir, v, "--out")?;
            }
            "--archive" => {
                let v = next_val(args, &mut i, "--archive")?;
                set_unique_path(&mut archive_out, v, "--archive")?;
            }
            "--allow-file-url" => allow_file_url = true,
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if input_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                input_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let input_path =
        input_path.ok_or_else(|| "vendor requires <recipe.toml | set.toml>".to_string())?;
    let source_checkout = source_checkout
        .ok_or_else(|| "vendor requires --source-checkout <repo>".to_string())?;
    let out_dir = out_dir.ok_or_else(|| "vendor requires --out <vendor-dir>".to_string())?;

    let res = fleet::vendor_input(VendorOpts {
        input_path: &input_path,
        source_checkout: &source_checkout,
        out_vendor_dir: &out_dir,
        archive_out: archive_out.as_deref(),
        validate_opts: ValidateOpts {
            allow_local_file_url: allow_file_url,
            enforce_permissive_license: false,
        },
        timeout_secs: fleet::DEFAULT_VENDOR_TIMEOUT_SECS,
    })?;
    println!(
        "vendor ok: {} crate(s) across {} manifest(s) ({} recipe(s)) -> {}",
        res.vendored_crate_count,
        res.manifest_count,
        res.recipe_count,
        res.out_vendor_dir.display()
    );
    if let (Some(sha), Some(arc)) = (&res.archive_sha256, &archive_out) {
        println!("sha256:{sha}  {}", arc.display());
    }
    Ok(())
}

fn cmd_build_set(args: &[String]) -> Result<(), String> {
    let mut set_path: Option<PathBuf> = None;
    let mut source_checkout: Option<PathBuf> = None;
    let mut vendor_dir: Option<PathBuf> = None;
    let mut vendor_archive: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut stage_bin_dir: Option<PathBuf> = None;
    let mut stage_lib_dir: Option<PathBuf> = None;
    let mut sysroot: Option<PathBuf> = None;
    let mut target: Option<String> = None;
    let mut build_std = false;
    let mut tessera_core_lib: Option<PathBuf> = None;
    let mut cargo_target_cache: Option<PathBuf> = None;
    let mut only_raw: Option<String> = None;
    let mut enforce_license = false;
    let mut allow_file_url = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--source-checkout" => {
                let v = next_val(args, &mut i, "--source-checkout")?;
                set_unique_path(&mut source_checkout, v, "--source-checkout")?;
            }
            "--vendor-dir" => {
                let v = next_val(args, &mut i, "--vendor-dir")?;
                set_unique_path(&mut vendor_dir, v, "--vendor-dir")?;
            }
            "--vendor-archive" => {
                let v = next_val(args, &mut i, "--vendor-archive")?;
                set_unique_path(&mut vendor_archive, v, "--vendor-archive")?;
            }
            "--out" => {
                let v = next_val(args, &mut i, "--out")?;
                set_unique_path(&mut out_dir, v, "--out")?;
            }
            "--stage-bin-dir" => {
                let v = next_val(args, &mut i, "--stage-bin-dir")?;
                set_unique_path(&mut stage_bin_dir, v, "--stage-bin-dir")?;
            }
            "--stage-lib-dir" => {
                let v = next_val(args, &mut i, "--stage-lib-dir")?;
                set_unique_path(&mut stage_lib_dir, v, "--stage-lib-dir")?;
            }
            "--sysroot" => {
                let v = next_val(args, &mut i, "--sysroot")?;
                set_unique_path(&mut sysroot, v, "--sysroot")?;
            }
            "--target" => {
                let v = next_val(args, &mut i, "--target")?;
                set_unique_string(&mut target, v, "--target")?;
            }
            "--build-std" => build_std = true,
            "--tessera-core-lib" => {
                let v = next_val(args, &mut i, "--tessera-core-lib")?;
                set_unique_path(&mut tessera_core_lib, v, "--tessera-core-lib")?;
            }
            "--cargo-target-cache" => {
                let v = next_val(args, &mut i, "--cargo-target-cache")?;
                set_unique_path(&mut cargo_target_cache, v, "--cargo-target-cache")?;
            }
            "--only" => {
                let v = next_val(args, &mut i, "--only")?;
                set_unique_string(&mut only_raw, v, "--only")?;
            }
            "--enforce-license" => enforce_license = true,
            "--allow-file-url" => allow_file_url = true,
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if set_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                set_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let set_path = set_path.ok_or_else(|| "build-set requires <set.toml>".to_string())?;
    let source_checkout = source_checkout
        .ok_or_else(|| "build-set requires --source-checkout <repo>".to_string())?;
    let out_dir = out_dir.ok_or_else(|| "build-set requires --out <dir>".to_string())?;
    if vendor_dir.is_some() && vendor_archive.is_some() {
        return Err("specify at most one of --vendor-dir or --vendor-archive".into());
    }

    let only_vec: Option<Vec<String>> = only_raw.map(|raw| {
        raw.split(',').map(str::to_string).collect()
    });
    let cross = HostCrossConfig {
        sysroot,
        target,
        build_std,
        tessera_core_lib,
        cargo_target_cache,
    };
    let cross_opt = (!cross.is_empty()).then_some(&cross);

    let res = fleet::build_recipe_set(BuildSetOpts {
        set_path: &set_path,
        source_checkout: &source_checkout,
        vendor_dir: vendor_dir.as_deref(),
        vendor_archive: vendor_archive.as_deref(),
        out_dir: &out_dir,
        stage_bin_dir: stage_bin_dir.as_deref(),
        stage_lib_dir: stage_lib_dir.as_deref(),
        cross: cross_opt,
        only: only_vec.as_deref(),
        validate_opts: ValidateOpts {
            allow_local_file_url: allow_file_url,
            enforce_permissive_license: enforce_license,
        },
        enforce_license,
    })?;

    for pkg in &res.built_packages {
        println!("{}", pkg.line());
    }
    Ok(())
}

struct CommonBuildFlags {
    recipe_path: PathBuf,
    source_dir: Option<PathBuf>,
    source_archive: Option<PathBuf>,
    source_checkout: Option<PathBuf>,
    vendor_dir: Option<PathBuf>,
    vendor_archive: Option<PathBuf>,
    fetch_cmd: Option<PathBuf>,
    fetch_dir: Option<PathBuf>,
    manifest_dir: Option<PathBuf>,
    patch_dir: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    cross: HostCrossConfig,
    enforce_license: bool,
    allow_file_url: bool,
    keep_work: bool,
    use_jail: bool,
    jaild_socket: Option<PathBuf>,
}

fn parse_build_flags(args: &[String], require_out: bool) -> Result<CommonBuildFlags, String> {
    let mut recipe_path: Option<PathBuf> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut source_archive: Option<PathBuf> = None;
    let mut source_checkout: Option<PathBuf> = None;
    let mut vendor_dir: Option<PathBuf> = None;
    let mut vendor_archive: Option<PathBuf> = None;
    let mut fetch_cmd: Option<PathBuf> = None;
    let mut fetch_dir: Option<PathBuf> = None;
    let mut manifest_dir: Option<PathBuf> = None;
    let mut patch_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut sysroot: Option<PathBuf> = None;
    let mut target: Option<String> = None;
    let mut build_std = false;
    let mut tessera_core_lib: Option<PathBuf> = None;
    let mut cargo_target_cache: Option<PathBuf> = None;
    let mut enforce_license = false;
    let mut allow_file_url = false;
    let mut keep_work = false;
    let mut use_jail = false;
    let mut jaild_socket: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--source-dir" => {
                let v = next_val(args, &mut i, "--source-dir")?;
                set_unique_path(&mut source_dir, v, "--source-dir")?;
            }
            "--source-archive" => {
                let v = next_val(args, &mut i, "--source-archive")?;
                set_unique_path(&mut source_archive, v, "--source-archive")?;
            }
            "--source-checkout" => {
                let v = next_val(args, &mut i, "--source-checkout")?;
                set_unique_path(&mut source_checkout, v, "--source-checkout")?;
            }
            "--vendor-dir" => {
                let v = next_val(args, &mut i, "--vendor-dir")?;
                set_unique_path(&mut vendor_dir, v, "--vendor-dir")?;
            }
            "--vendor-archive" => {
                let v = next_val(args, &mut i, "--vendor-archive")?;
                set_unique_path(&mut vendor_archive, v, "--vendor-archive")?;
            }
            "--fetch-cmd" => {
                let v = next_val(args, &mut i, "--fetch-cmd")?;
                set_unique_path(&mut fetch_cmd, v, "--fetch-cmd")?;
            }
            "--fetch-dir" => {
                let v = next_val(args, &mut i, "--fetch-dir")?;
                set_unique_path(&mut fetch_dir, v, "--fetch-dir")?;
            }
            "--manifest-dir" => {
                let v = next_val(args, &mut i, "--manifest-dir")?;
                set_unique_path(&mut manifest_dir, v, "--manifest-dir")?;
            }
            "--patch-dir" => {
                let v = next_val(args, &mut i, "--patch-dir")?;
                set_unique_path(&mut patch_dir, v, "--patch-dir")?;
            }
            "--out" => {
                let v = next_val(args, &mut i, "--out")?;
                set_unique_path(&mut out_dir, v, "--out")?;
            }
            "--sysroot" => {
                let v = next_val(args, &mut i, "--sysroot")?;
                set_unique_path(&mut sysroot, v, "--sysroot")?;
            }
            "--target" => {
                let v = next_val(args, &mut i, "--target")?;
                set_unique_string(&mut target, v, "--target")?;
            }
            "--build-std" => build_std = true,
            "--tessera-core-lib" => {
                let v = next_val(args, &mut i, "--tessera-core-lib")?;
                set_unique_path(&mut tessera_core_lib, v, "--tessera-core-lib")?;
            }
            "--cargo-target-cache" => {
                let v = next_val(args, &mut i, "--cargo-target-cache")?;
                set_unique_path(&mut cargo_target_cache, v, "--cargo-target-cache")?;
            }
            "--enforce-license" => enforce_license = true,
            "--allow-file-url" => allow_file_url = true,
            "--keep-work" => keep_work = true,
            "--jail" => use_jail = true,
            "--jaild-socket" => {
                let v = next_val(args, &mut i, "--jaild-socket")?;
                set_unique_path(&mut jaild_socket, v, "--jaild-socket")?;
            }
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if recipe_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                recipe_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let recipe_path = recipe_path.ok_or_else(|| "missing <recipe.toml>".to_string())?;
    let local_source_count = usize::from(source_dir.is_some())
        + usize::from(source_archive.is_some())
        + usize::from(source_checkout.is_some());
    if local_source_count > 1 {
        return Err(
            "specify at most one of --source-dir, --source-archive, or --source-checkout".into(),
        );
    }
    let has_fetch = fetch_cmd.is_some() || fetch_dir.is_some();
    if local_source_count == 0 && !has_fetch {
        return Err(
            "specify --source-dir <dir>, --source-archive <tar>, --source-checkout <repo>, or --fetch-cmd/--fetch-dir"
                .into(),
        );
    }
    if vendor_dir.is_some() && vendor_archive.is_some() {
        return Err("specify at most one of --vendor-dir or --vendor-archive".into());
    }
    if jaild_socket.is_some() && !use_jail {
        return Err("--jaild-socket requires --jail".into());
    }

    let cross = HostCrossConfig {
        sysroot,
        target,
        build_std,
        tessera_core_lib,
        cargo_target_cache,
    };
    if use_jail {
        if source_checkout.is_some() {
            return Err("--source-checkout is strictly refused under --jail".into());
        }
        if !cross.is_empty() {
            return Err(
                "host cross-build options (--sysroot, --target, --build-std, --tessera-core-lib, --cargo-target-cache) are strictly refused under --jail"
                    .into(),
            );
        }
    }
    if require_out && out_dir.is_none() {
        return Err("build requires --out <dir>".into());
    }
    if !require_out {
        if out_dir.is_some() {
            return Err("repro-check does not take --out".into());
        }
        if keep_work {
            return Err("repro-check does not take --keep-work".into());
        }
        if use_jail {
            return Err("repro-check does not take --jail".into());
        }
        if cross.cargo_target_cache.is_some() {
            return Err("repro-check strictly refuses --cargo-target-cache".into());
        }
    }

    Ok(CommonBuildFlags {
        recipe_path,
        source_dir,
        source_archive,
        source_checkout,
        vendor_dir,
        vendor_archive,
        fetch_cmd,
        fetch_dir,
        manifest_dir,
        patch_dir,
        out_dir,
        cross,
        enforce_license,
        allow_file_url,
        keep_work,
        use_jail,
        jaild_socket,
    })
}

fn build_fetch_config(
    fetch_cmd: &Option<PathBuf>,
    fetch_dir: &Option<PathBuf>,
    allow_local_file_url: bool,
) -> Result<Option<OpifexFetchConfig>, String> {
    if fetch_cmd.is_none() && fetch_dir.is_none() {
        return Ok(None);
    }
    if let Some(cmd) = fetch_cmd {
        let _ = fetch::validate_exec_binary(cmd, "opifex-fetch")?;
    }
    if let Some(dir) = fetch_dir {
        let _ = fetch::validate_fetch_dir(dir)?;
    }
    Ok(Some(OpifexFetchConfig {
        fetch_cmd: fetch_cmd.clone(),
        fetch_dir: fetch_dir.clone(),
        allow_local_file_url,
        ..OpifexFetchConfig::default()
    }))
}

fn make_stage_opts<'a>(
    flags: &'a CommonBuildFlags,
    fetch_cfg: Option<&'a OpifexFetchConfig>,
) -> Result<StageOpts<'a>, String> {
    let source = match (
        &flags.source_dir,
        &flags.source_archive,
        &flags.source_checkout,
        fetch_cfg,
    ) {
        (Some(d), None, None, _) => SourceInput::Dir(d.as_path()),
        (None, Some(a), None, _) => SourceInput::Archive(a.as_path()),
        (None, None, Some(c), _) => SourceInput::Checkout(c.as_path()),
        (None, None, None, Some(cfg)) => SourceInput::Fetch(cfg),
        _ => return Err("invalid source input combination".into()),
    };
    let vendor = match (&flags.vendor_dir, &flags.vendor_archive, fetch_cfg) {
        (Some(d), None, _) => VendorInput::Dir(d.as_path()),
        (None, Some(a), _) => VendorInput::Archive(a.as_path()),
        (None, None, Some(cfg)) => VendorInput::Fetch(cfg),
        (None, None, None) => VendorInput::None,
        _ => return Err("invalid vendor input combination".into()),
    };
    Ok(StageOpts {
        source,
        vendor,
        patch_dir: flags.patch_dir.as_deref(),
        manifest_dir: flags.manifest_dir.as_deref(),
        limits: FetchLimits::default(),
    })
}

fn ensure_out_dir_empty(out: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(out) {
        Ok(m) if m.file_type().is_dir() => {
            let mut it = std::fs::read_dir(out).map_err(|e| format!("{}: {e}", out.display()))?;
            if it.next().is_some() {
                return Err(format!(
                    "{}: --out directory must be empty",
                    out.display()
                ));
            }
            Ok(())
        }
        Ok(_) => Err(format!(
            "{}: --out exists and is not a real directory",
            out.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(out).map_err(|e| format!("mkdir {}: {e}", out.display()))
        }
        Err(e) => Err(format!("{}: {e}", out.display())),
    }
}

fn make_jail_runner(
    use_jail: bool,
    jaild_socket: Option<&Path>,
    keep_work: bool,
) -> Result<Option<FreeBsdJailRunner>, String> {
    if !use_jail {
        return Ok(None);
    }
    let sock = jaild_socket
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(jail_runner::DEFAULT_JAILD_SOCKET));
    let validated = jail_runner::validate_jaild_socket_path(&sock)?;
    Ok(Some(FreeBsdJailRunner {
        socket_path: validated,
        keep_work,
        ..FreeBsdJailRunner::default()
    }))
}

fn cmd_build(args: &[String]) -> Result<(), String> {
    let flags = parse_build_flags(args, true)?;
    let recipe = Recipe::from_file(
        &flags.recipe_path,
        ValidateOpts {
            allow_local_file_url: flags.allow_file_url,
            enforce_permissive_license: flags.enforce_license,
        },
    )?;
    if !flags.cross.is_empty() {
        flags.cross.validate()?;
    }
    let fetch_cfg = build_fetch_config(&flags.fetch_cmd, &flags.fetch_dir, flags.allow_file_url)?;
    let jail_runner = make_jail_runner(
        flags.use_jail,
        flags.jaild_socket.as_deref(),
        flags.keep_work,
    )?;
    let out_dir = flags
        .out_dir
        .as_deref()
        .ok_or_else(|| "missing --out".to_string())?;
    ensure_out_dir_empty(out_dir)?;

    let stage_opts = make_stage_opts(&flags, fetch_cfg.as_ref())?;
    let audit_opts = AuditOpts {
        enforce_permissive_license: flags.enforce_license,
        max_output_bytes: recipe.limits.max_output_bytes,
        allow_in_tree_symlinks: false,
    };
    let host_backend = HostIsolated::with_optional_cross(
        (!flags.cross.is_empty()).then(|| flags.cross.clone()),
    );
    let backend: &dyn SandboxBackend = match &jail_runner {
        Some(jr) => jr,
        None => &host_backend,
    };
    let result = build::build_from_recipe_with_backend(
        &recipe,
        stage_opts,
        backend,
        out_dir,
        audit_opts,
        flags.keep_work,
    )?;
    if let Some(kept) = &result.kept_work_dir {
        eprintln!("fabrica: kept build work directory at {}", kept.display());
    }
    println!("{}", result.audit.package.line());
    Ok(())
}

fn cmd_repro_check(args: &[String]) -> Result<(), String> {
    let flags = parse_build_flags(args, false)?;
    let recipe = Recipe::from_file(
        &flags.recipe_path,
        ValidateOpts {
            allow_local_file_url: flags.allow_file_url,
            enforce_permissive_license: flags.enforce_license,
        },
    )?;
    let fetch_cfg = build_fetch_config(&flags.fetch_cmd, &flags.fetch_dir, flags.allow_file_url)?;
    let stage_opts = make_stage_opts(&flags, fetch_cfg.as_ref())?;
    let audit_opts = AuditOpts {
        enforce_permissive_license: flags.enforce_license,
        max_output_bytes: recipe.limits.max_output_bytes,
        allow_in_tree_symlinks: false,
    };
    let cross_opt = (!flags.cross.is_empty()).then_some(&flags.cross);
    let res = build::repro_check_with_cross(&recipe, stage_opts, cross_opt, audit_opts)?;
    println!("{}", res.package.line());
    Ok(())
}

fn cmd_jail_plan(args: &[String]) -> Result<(), String> {
    let mut recipe_path: Option<PathBuf> = None;
    let mut allow_file_url = false;
    let mut opts = FreeBsdJailOpts::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-id" => opts.run_id = next_val(args, &mut i, "--run-id")?.into(),
            "--root" => opts.jail_root = next_val(args, &mut i, "--root")?.into(),
            "--src" => opts.host_src = next_val(args, &mut i, "--src")?.into(),
            "--vendor" => opts.host_vendor = Some(next_val(args, &mut i, "--vendor")?.into()),
            "--work" => opts.host_work = next_val(args, &mut i, "--work")?.into(),
            "--toolchains" => {
                opts.host_toolchains_root = next_val(args, &mut i, "--toolchains")?.into()
            }
            "--fstab" => opts.fstab_path = next_val(args, &mut i, "--fstab")?.into(),
            "--user" => opts.jail_user = next_val(args, &mut i, "--user")?.into(),
            "--allow-file-url" => allow_file_url = true,
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if recipe_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                recipe_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let recipe_path = recipe_path.ok_or_else(|| "jail-plan requires <recipe.toml>".to_string())?;
    let recipe = Recipe::from_file(
        &recipe_path,
        ValidateOpts {
            allow_local_file_url: allow_file_url,
            enforce_permissive_license: false,
        },
    )?;
    let plan = FreeBsdJailPlan::from_recipe(&recipe, &opts)?;
    let conf = plan.render_jail_conf()?;
    let fstab = plan.render_fstab()?;
    let rctl = plan.render_rctl_rules()?;

    println!("# --- jail.conf ---\n{conf}");
    println!("# --- fstab (nullfs) ---\n{fstab}");
    println!("# --- rctl rules ---");
    for rule in rctl {
        println!("{rule}");
    }
    Ok(())
}

fn cmd_provenance(args: &[String]) -> Result<(), String> {
    let mut recipe_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut enforce_license = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                let v = next_val(args, &mut i, "--out")?;
                set_unique_path(&mut out_path, v, "--out")?;
            }
            "--enforce-license" => enforce_license = true,
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if recipe_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                recipe_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let recipe_path =
        recipe_path.ok_or_else(|| "provenance requires <recipe.toml>".to_string())?;
    let recipe = Recipe::from_file(
        &recipe_path,
        ValidateOpts {
            allow_local_file_url: false,
            enforce_permissive_license: enforce_license,
        },
    )?;
    let prov = recipe.to_source_provenance()?;
    let canonical = prov.canonical_toml()?;

    match out_path {
        Some(out) => fetch::write_file_excl_nofollow(&out, canonical.as_bytes(), 0o644),
        None => {
            print!("{canonical}");
            Ok(())
        }
    }
}

fn cmd_rebuild_release(args: &[String]) -> Result<(), String> {
    let mut release_path: Option<PathBuf> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut vendor_dir: Option<PathBuf> = None;
    let mut vendor_archive: Option<PathBuf> = None;
    let mut fetch_cmd: Option<PathBuf> = None;
    let mut fetch_dir: Option<PathBuf> = None;
    let mut expected_index: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut dev_tag: Option<String> = None;
    let mut enforce_license = false;
    let mut keep_work = false;
    let mut use_jail = false;
    let mut jaild_socket: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--source-dir" => {
                let v = next_val(args, &mut i, "--source-dir")?;
                set_unique_path(&mut source_dir, v, "--source-dir")?;
            }
            "--vendor-dir" => {
                let v = next_val(args, &mut i, "--vendor-dir")?;
                set_unique_path(&mut vendor_dir, v, "--vendor-dir")?;
            }
            "--vendor-archive" => {
                let v = next_val(args, &mut i, "--vendor-archive")?;
                set_unique_path(&mut vendor_archive, v, "--vendor-archive")?;
            }
            "--fetch-cmd" => {
                let v = next_val(args, &mut i, "--fetch-cmd")?;
                set_unique_path(&mut fetch_cmd, v, "--fetch-cmd")?;
            }
            "--fetch-dir" => {
                let v = next_val(args, &mut i, "--fetch-dir")?;
                set_unique_path(&mut fetch_dir, v, "--fetch-dir")?;
            }
            "--expected-index" => {
                let v = next_val(args, &mut i, "--expected-index")?;
                set_unique_path(&mut expected_index, v, "--expected-index")?;
            }
            "--out" => {
                let v = next_val(args, &mut i, "--out")?;
                set_unique_path(&mut out_dir, v, "--out")?;
            }
            "--dev-tag" => {
                if dev_tag.is_some() {
                    return Err("duplicate flag --dev-tag".into());
                }
                dev_tag = Some(next_val(args, &mut i, "--dev-tag")?.into());
            }
            "--enforce-license" => enforce_license = true,
            "--keep-work" => keep_work = true,
            "--jail" => use_jail = true,
            "--jaild-socket" => {
                let v = next_val(args, &mut i, "--jaild-socket")?;
                set_unique_path(&mut jaild_socket, v, "--jaild-socket")?;
            }
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg:?}")),
            path => {
                if release_path.is_some() {
                    return Err(format!("unexpected extra argument {path:?}"));
                }
                release_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let release_path =
        release_path.ok_or_else(|| "rebuild-release requires <release.toml>".to_string())?;
    let has_fetch = fetch_cmd.is_some() || fetch_dir.is_some();
    if source_dir.is_none() && !has_fetch {
        return Err(
            "rebuild-release requires --source-dir <dir> or --fetch-cmd/--fetch-dir".into(),
        );
    }
    let out_dir = out_dir.ok_or_else(|| "rebuild-release requires --out <dir>".to_string())?;
    if vendor_dir.is_some() && vendor_archive.is_some() {
        return Err("specify at most one of --vendor-dir or --vendor-archive".into());
    }
    if jaild_socket.is_some() && !use_jail {
        return Err("--jaild-socket requires --jail".into());
    }

    let dev_tag = dev_tag.unwrap_or_else(|| "local".into());

    // Validate release.toml, provenance, signature, dev_tag, fetch-cmd, and
    // jaild-socket BEFORE creating `--out`, so rejected inputs leave zero state.
    let release = rebuild::load_release_file(&release_path)?;
    rebuild::preflight_release(&release, &dev_tag)?;
    let fetch_cfg = build_fetch_config(&fetch_cmd, &fetch_dir, false)?;
    let jail_runner = make_jail_runner(use_jail, jaild_socket.as_deref(), keep_work)?;
    ensure_out_dir_empty(&out_dir)?;

    let source = match (&source_dir, fetch_cfg.as_ref()) {
        (Some(d), _) => SourceInput::Dir(d.as_path()),
        (None, Some(cfg)) => SourceInput::Fetch(cfg),
        (None, None) => return Err("missing source input".into()),
    };
    let vendor = match (&vendor_dir, &vendor_archive, fetch_cfg.as_ref()) {
        (Some(d), None, _) => VendorInput::Dir(d.as_path()),
        (None, Some(a), _) => VendorInput::Archive(a.as_path()),
        (None, None, Some(cfg)) => VendorInput::Fetch(cfg),
        (None, None, None) => VendorInput::None,
        _ => return Err("invalid vendor input combination".into()),
    };

    let opts = RebuildReleaseOpts {
        source,
        vendor,
        expected_index_path: expected_index.as_deref(),
        dev_tag: &dev_tag,
        enforce_permissive_license: enforce_license,
        backend: jail_runner.as_ref().map(|jr| jr as &dyn SandboxBackend),
        keep_work,
    };

    match rebuild::rebuild_release(&release, opts, &out_dir)? {
        RebuildReleaseOutcome::VerifiedMatch { package, .. } => {
            println!(
                "fabrica: verified match {} {} ({})",
                package.id, package.version, package.content
            );
            Ok(())
        }
        RebuildReleaseOutcome::Diverged {
            dev_bundle,
            expected_content,
            actual_content,
            expected_manifest,
            actual_manifest,
            content_differs,
            manifest_differs,
            file_diffs,
            rebuilt_files,
            ..
        } => {
            if content_differs {
                println!("  content:  expected {expected_content}, actual {actual_content}");
            }
            if manifest_differs {
                println!("  manifest: expected {expected_manifest}, actual {actual_manifest}");
            }
            if !file_diffs.is_empty() {
                for diff in &file_diffs {
                    println!("  {diff}");
                }
            } else if content_differs {
                for f in &rebuilt_files {
                    println!("  rebuilt: {f}");
                }
            }
            println!(
                "fabrica: diverged -> dev bundle {} (unsigned, sign with dev key)",
                dev_bundle.id
            );
            Ok(())
        }
    }
}
