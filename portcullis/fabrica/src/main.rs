//! `fabrica` CLI — Atrium's hermetic, reproducible source-build engine.
//!
//! Subcommands:
//! - `fabrica check <recipe.toml> [--enforce-license] [--allow-file-url]`
//! - `fabrica build <recipe.toml> (--source-dir <dir> | --source-archive <tar>)
//!      [--vendor-dir <dir> | --vendor-archive <tar>] [--manifest-dir <dir>]
//!      [--patch-dir <dir>] --out <dir> [--enforce-license] [--allow-file-url]`
//! - `fabrica repro-check <recipe.toml> (--source-dir <dir> | --source-archive <tar>)
//!      [--vendor-dir <dir> | --vendor-archive <tar>] [--manifest-dir <dir>]
//!      [--patch-dir <dir>] [--enforce-license] [--allow-file-url]`
//! - `fabrica provenance <recipe.toml> [--out <file>] [--enforce-license]`
//! - `fabrica rebuild-release <release.toml> --source-dir <dir>
//!      [--vendor-dir <dir> | --vendor-archive <tar>] [--expected-index <file>]
//!      --out <dir> [--dev-tag <tag>] [--enforce-license]`
//! - `fabrica jail-plan <recipe.toml> [--run-id <id>] [--root <path>] [--src <path>]
//!      [--vendor <path>] [--work <path>] [--toolchains <path>] [--fstab <path>]
//!      [--user <name>] [--allow-file-url]`

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fabrica::audit::AuditOpts;
use fabrica::build::{self, FreeBsdJailOpts, FreeBsdJailPlan};
use fabrica::fetch::{self, FetchLimits, SourceInput, StageOpts, VendorInput};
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
     \tfabrica build <recipe.toml> (--source-dir <dir> | --source-archive <tar>) [--vendor-dir <dir> | --vendor-archive <tar>] [--manifest-dir <dir>] [--patch-dir <dir>] --out <dir> [--enforce-license] [--allow-file-url]\n\
     \tfabrica repro-check <recipe.toml> (--source-dir <dir> | --source-archive <tar>) [--vendor-dir <dir> | --vendor-archive <tar>] [--manifest-dir <dir>] [--patch-dir <dir>] [--enforce-license] [--allow-file-url]\n\
     \tfabrica provenance <recipe.toml> [--out <file>] [--enforce-license]\n\
     \tfabrica rebuild-release <release.toml> --source-dir <dir> [--vendor-dir <dir> | --vendor-archive <tar>] [--expected-index <file>] --out <dir> [--dev-tag <tag>] [--enforce-license]\n\
     \tfabrica jail-plan <recipe.toml> [--run-id <id>] [--root <path>] [--src <path>] [--vendor <path>] [--work <path>] [--toolchains <path>] [--fstab <path>] [--user <name>] [--allow-file-url]"
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(usage().into());
    };
    let rest = &args[1..];
    match cmd {
        "check" => cmd_check(rest),
        "build" => cmd_build(rest),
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
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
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
    println!(
        "ok {} {} ({}, {}, arch={}, build={}, layers=[{}], bins=[{}])",
        recipe.package.id,
        recipe.package.version,
        recipe.package.kind,
        recipe.package.license,
        recipe.toolchain.arch,
        recipe.build.kind,
        recipe.toolchain.layers.join(","),
        recipe.build.bins.join(",")
    );
    Ok(())
}

struct CommonBuildFlags {
    recipe_path: PathBuf,
    source_dir: Option<PathBuf>,
    source_archive: Option<PathBuf>,
    vendor_dir: Option<PathBuf>,
    vendor_archive: Option<PathBuf>,
    manifest_dir: Option<PathBuf>,
    patch_dir: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    enforce_license: bool,
    allow_file_url: bool,
}

fn parse_build_flags(args: &[String], require_out: bool) -> Result<CommonBuildFlags, String> {
    let mut recipe_path: Option<PathBuf> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut source_archive: Option<PathBuf> = None;
    let mut vendor_dir: Option<PathBuf> = None;
    let mut vendor_archive: Option<PathBuf> = None;
    let mut manifest_dir: Option<PathBuf> = None;
    let mut patch_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut enforce_license = false;
    let mut allow_file_url = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--source-dir" => source_dir = Some(PathBuf::from(next_val(args, &mut i, "--source-dir")?)),
            "--source-archive" => {
                source_archive = Some(PathBuf::from(next_val(args, &mut i, "--source-archive")?))
            }
            "--vendor-dir" => vendor_dir = Some(PathBuf::from(next_val(args, &mut i, "--vendor-dir")?)),
            "--vendor-archive" => {
                vendor_archive = Some(PathBuf::from(next_val(args, &mut i, "--vendor-archive")?))
            }
            "--manifest-dir" => {
                manifest_dir = Some(PathBuf::from(next_val(args, &mut i, "--manifest-dir")?))
            }
            "--patch-dir" => patch_dir = Some(PathBuf::from(next_val(args, &mut i, "--patch-dir")?)),
            "--out" => out_dir = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
            "--enforce-license" => enforce_license = true,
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

    let recipe_path = recipe_path.ok_or_else(|| "missing <recipe.toml>".to_string())?;
    if source_dir.is_some() == source_archive.is_some() {
        return Err("specify exactly one of --source-dir or --source-archive".into());
    }
    if vendor_dir.is_some() && vendor_archive.is_some() {
        return Err("specify at most one of --vendor-dir or --vendor-archive".into());
    }
    if require_out && out_dir.is_none() {
        return Err("build requires --out <dir>".into());
    }
    if !require_out && out_dir.is_some() {
        return Err("repro-check does not take --out".into());
    }

    Ok(CommonBuildFlags {
        recipe_path,
        source_dir,
        source_archive,
        vendor_dir,
        vendor_archive,
        manifest_dir,
        patch_dir,
        out_dir,
        enforce_license,
        allow_file_url,
    })
}

fn make_stage_opts(flags: &CommonBuildFlags) -> Result<StageOpts<'_>, String> {
    let source = match (&flags.source_dir, &flags.source_archive) {
        (Some(d), None) => SourceInput::Dir(d.as_path()),
        (None, Some(a)) => SourceInput::Archive(a.as_path()),
        _ => return Err("invalid source input combination".into()),
    };
    let vendor = match (&flags.vendor_dir, &flags.vendor_archive) {
        (Some(d), None) => VendorInput::Dir(d.as_path()),
        (None, Some(a)) => VendorInput::Archive(a.as_path()),
        (None, None) => VendorInput::None,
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

fn cmd_build(args: &[String]) -> Result<(), String> {
    let flags = parse_build_flags(args, true)?;
    let recipe = Recipe::from_file(
        &flags.recipe_path,
        ValidateOpts {
            allow_local_file_url: flags.allow_file_url,
            enforce_permissive_license: flags.enforce_license,
        },
    )?;
    let out_dir = flags
        .out_dir
        .as_deref()
        .ok_or_else(|| "missing --out".to_string())?;
    ensure_out_dir_empty(out_dir)?;

    let stage_opts = make_stage_opts(&flags)?;
    let audit_opts = AuditOpts {
        enforce_permissive_license: flags.enforce_license,
        max_output_bytes: recipe.limits.max_output_bytes,
        allow_in_tree_symlinks: false,
    };
    let result = build::build_from_recipe(&recipe, stage_opts, out_dir, audit_opts)?;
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
    let stage_opts = make_stage_opts(&flags)?;
    let audit_opts = AuditOpts {
        enforce_permissive_license: flags.enforce_license,
        max_output_bytes: recipe.limits.max_output_bytes,
        allow_in_tree_symlinks: false,
    };
    let res = build::repro_check(&recipe, stage_opts, audit_opts)?;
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
            "--out" => out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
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
    let mut expected_index: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut dev_tag = String::from("local");
    let mut enforce_license = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--source-dir" => {
                source_dir = Some(PathBuf::from(next_val(args, &mut i, "--source-dir")?))
            }
            "--vendor-dir" => {
                vendor_dir = Some(PathBuf::from(next_val(args, &mut i, "--vendor-dir")?))
            }
            "--vendor-archive" => {
                vendor_archive = Some(PathBuf::from(next_val(args, &mut i, "--vendor-archive")?))
            }
            "--expected-index" => {
                expected_index = Some(PathBuf::from(next_val(args, &mut i, "--expected-index")?))
            }
            "--out" => out_dir = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
            "--dev-tag" => dev_tag = next_val(args, &mut i, "--dev-tag")?.into(),
            "--enforce-license" => enforce_license = true,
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
    let source_dir =
        source_dir.ok_or_else(|| "rebuild-release requires --source-dir <dir>".to_string())?;
    let out_dir = out_dir.ok_or_else(|| "rebuild-release requires --out <dir>".to_string())?;
    if vendor_dir.is_some() && vendor_archive.is_some() {
        return Err("specify at most one of --vendor-dir or --vendor-archive".into());
    }

    // Validate release.toml, provenance, signature, and dev_tag BEFORE creating
    // `--out`, so rejected inputs never leave an empty output directory behind.
    let release = rebuild::load_release_file(&release_path)?;
    rebuild::preflight_release(&release, &dev_tag)?;
    ensure_out_dir_empty(&out_dir)?;

    let vendor = match (&vendor_dir, &vendor_archive) {
        (Some(d), None) => VendorInput::Dir(d.as_path()),
        (None, Some(a)) => VendorInput::Archive(a.as_path()),
        (None, None) => VendorInput::None,
        _ => return Err("invalid vendor input combination".into()),
    };

    let opts = RebuildReleaseOpts {
        source_dir: &source_dir,
        vendor,
        expected_index_path: expected_index.as_deref(),
        dev_tag: &dev_tag,
        enforce_permissive_license: enforce_license,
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

