//! Phase 2: Hermetic offline reproducible Cargo builder and sandbox backends.
//!
//! Defines [`BuildEnv`], [`SandboxBackend`], and two backend implementations:
//! 1. [`HostIsolated`] — runs on Linux, macOS, and FreeBSD hosts/CI: fresh
//!    isolated workspace, `env_clear()` with strictly allowlisted variables,
//!    deterministic `--remap-path-prefix` + `-C debuginfo=0 -C codegen-units=1`,
//!    bounded log capture, wall-clock timeout, `--locked --offline`, never
//!    invoking a shell.
//! 2. [`FreeBsdJailPlan`] — pure validated FreeBSD `jail.conf`, `nullfs` fstab,
//!    and `rctl(8)` plan generator for Phase 2 on-device builds: empty
//!    `vnet = new` stack (zero attached interfaces, no `ip4`/`ip6` settings),
//!    read-only `nullfs` source/vendor/toolchain mounts, disk-bounded writable
//!    `/build/work`, and `rctl` resource limits.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::audit::{self, AuditOpts, AuditResult};
use crate::fetch::{
    self, create_dir_strict, ensure_dir_chain_safe, resolve_safe_rel_file,
    write_file_excl_nofollow, StageOpts, StagedInputs,
};
use crate::recipe::Recipe;

/// Maximum stdout / stderr captured from a child build process (4 MiB per stream).
const MAX_CAPTURED_LOG_BYTES: usize = 4 * 1024 * 1024;
/// Default unprivileged FreeBSD jail build user.
pub const DEFAULT_JAIL_USER: &str = "_fabrica";
/// Atrium baseline devfs ruleset (`atrium_app`, matching `portcullis_jail::APP_DEVFS_RULESET`).
pub const DEFAULT_DEVFS_RULESET: u32 = 22;
/// Policy class for jaild syscall filtering (`docs/spec/jail-sysfil.md`).
pub const BUILD_SYSFIL_CLASS: &str = "develop";

/// Strictly constructed, allowlisted build environment for `cargo`.
#[derive(Debug, Clone)]
pub struct BuildEnv {
    pub cargo_bin: PathBuf,
    pub rustc_bin: PathBuf,
    pub sysroot: Option<PathBuf>,
    pub target_dir: PathBuf,
    pub home_dir: PathBuf,
    pub tmp_dir: PathBuf,
    /// Exact `(key, value)` environment passed after `Command::env_clear()`.
    pub vars: Vec<(String, String)>,
}

impl BuildEnv {
    /// Construct a scrubbed, deterministic environment for [`HostIsolated`].
    ///
    /// Resolves the real toolchain binaries inside `rustc --print sysroot` when
    /// available so rustup proxies (and `RUSTUP_HOME` / user `$HOME`) are never
    /// exposed to the build.
    pub fn for_host_isolated(
        recipe: &Recipe,
        staged: &StagedInputs,
        work_root: &Path,
    ) -> Result<Self, String> {
        let home_dir = work_root.join("home");
        let tmp_dir = work_root.join("tmp");
        let target_dir = work_root.join("target");
        create_dir_strict(&home_dir, 0o700)?;
        create_dir_strict(&tmp_dir, 0o700)?;
        create_dir_strict(&target_dir, 0o755)?;

        let (cargo_bin, rustc_bin, sysroot) = resolve_host_toolchain()?;

        let cargo_dir = cargo_bin
            .parent()
            .ok_or_else(|| "resolved cargo binary has no parent directory".to_string())?;
        let cargo_dir_str = safe_env_path(cargo_dir, "cargo bin dir")?;
        let path_var = build_minimal_path(&cargo_dir_str);

        let home_str = safe_env_path(&home_dir, "HOME")?;
        let tmp_str = safe_env_path(&tmp_dir, "TMPDIR")?;
        let cargo_home_str = safe_env_path(&staged.cargo_home, "CARGO_HOME")?;
        let target_str = safe_env_path(&target_dir, "CARGO_TARGET_DIR")?;
        let rustc_str = safe_env_path(&rustc_bin, "RUSTC")?;

        let rustflags = build_rustflags(
            recipe,
            staged,
            work_root,
            &target_dir,
            sysroot.as_deref(),
        )?;

        let epoch = recipe.effective_source_date_epoch().to_string();

        let vars = vec![
            ("PATH".into(), path_var),
            ("HOME".into(), home_str),
            ("TMPDIR".into(), tmp_str),
            ("CARGO_HOME".into(), cargo_home_str),
            ("CARGO_TARGET_DIR".into(), target_str),
            ("RUSTC".into(), rustc_str),
            ("SOURCE_DATE_EPOCH".into(), epoch),
            ("CARGO_INCREMENTAL".into(), "0".into()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
            ("CARGO_TERM_COLOR".into(), "never".into()),
            ("TZ".into(), "UTC".into()),
            ("LC_ALL".into(), "C".into()),
            ("LANG".into(), "C".into()),
            ("RUSTFLAGS".into(), rustflags),
        ];

        Ok(Self {
            cargo_bin,
            rustc_bin,
            sysroot,
            target_dir,
            home_dir,
            tmp_dir,
            vars,
        })
    }
}

fn build_minimal_path(cargo_dir: &str) -> String {
    let mut dirs = vec![cargo_dir];
    for std_dir in ["/usr/bin", "/bin", "/usr/local/bin"] {
        if !dirs.contains(&std_dir) {
            dirs.push(std_dir);
        }
    }
    dirs.join(":")
}

fn build_rustflags(
    recipe: &Recipe,
    staged: &StagedInputs,
    work_root: &Path,
    target_dir: &Path,
    sysroot: Option<&Path>,
) -> Result<String, String> {
    let mut flags: Vec<String> = Vec::new();
    let mut add_remap = |path: &Path, to: &str, label: &str| -> Result<(), String> {
        let raw = safe_rustflag_path(path, label)?;
        flags.push(format!("--remap-path-prefix={raw}={to}"));
        if let Ok(canon) = fs::canonicalize(path) {
            let canon_str = safe_rustflag_path(&canon, label)?;
            if canon_str != raw {
                flags.push(format!("--remap-path-prefix={canon_str}={to}"));
            }
        }
        Ok(())
    };

    // Order matters: more specific prefixes first, then parent work_root.
    add_remap(&staged.crate_dir, "/src", "crate_dir")?;
    if staged.src_dir != staged.crate_dir {
        add_remap(&staged.src_dir, "/src", "src_dir")?;
    }
    add_remap(&staged.vendor_dir, "/vendor", "vendor_dir")?;
    add_remap(&staged.cargo_home, "/cargo", "cargo_home")?;
    add_remap(target_dir, "/target", "target_dir")?;
    add_remap(work_root, "/build", "work_root")?;
    if let Some(sr) = sysroot {
        add_remap(sr, "/rustc", "sysroot")?;
    }

    flags.push("-C".into());
    flags.push("debuginfo=0".into());
    flags.push("-C".into());
    flags.push("codegen-units=1".into());
    if recipe.output.strip {
        flags.push("-C".into());
        flags.push("strip=symbols".into());
    }

    Ok(flags.join(" "))
}

fn safe_env_path(p: &Path, label: &str) -> Result<String, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("{label}: path is not valid UTF-8"))?;
    if s.is_empty() || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("{label}: path contains control characters"));
    }
    Ok(s.to_string())
}

fn safe_rustflag_path(p: &Path, label: &str) -> Result<String, String> {
    let s = safe_env_path(p, label)?;
    if s.bytes().any(|b| b.is_ascii_whitespace() || b == b'=') {
        return Err(format!(
            "{label}: path {:?} contains whitespace or `=`, refused for RUSTFLAGS remap",
            s
        ));
    }
    Ok(s)
}

fn resolve_host_toolchain() -> Result<(PathBuf, PathBuf, Option<PathBuf>), String> {
    // Ask `rustc --print sysroot` so we can execute the real toolchain binaries
    // directly instead of going through rustup proxies that need RUSTUP_HOME.
    if let Ok(out) = Command::new("rustc").arg("--print").arg("sysroot").output() {
        if out.status.success() {
            if let Ok(sr_str) = std::str::from_utf8(&out.stdout) {
                let sr = PathBuf::from(sr_str.trim());
                let real_cargo = sr.join("bin").join("cargo");
                let real_rustc = sr.join("bin").join("rustc");
                if real_cargo.is_file() && real_rustc.is_file() {
                    return Ok((real_cargo, real_rustc, Some(sr)));
                }
            }
        }
    }

    // Fallback: locate cargo and rustc on host PATH.
    let cargo = find_in_path("cargo")
        .ok_or_else(|| "could not locate `cargo` binary on host PATH".to_string())?;
    let rustc = find_in_path("rustc")
        .ok_or_else(|| "could not locate `rustc` binary on host PATH".to_string())?;
    Ok((cargo, rustc, None))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Output produced by Phase 2 (`SandboxBackend::build_bundle`) before Phase 3 audit.
#[derive(Debug, Clone)]
pub struct BuildOutput {
    pub bundle_dir: PathBuf,
    pub built_bins: Vec<(String, PathBuf)>,
    pub stdout: String,
    pub stderr: String,
}

/// Build sandbox abstraction (Phase 2).
pub trait SandboxBackend {
    fn name(&self) -> &'static str;
    fn build_bundle(
        &self,
        recipe: &Recipe,
        staged: &StagedInputs,
        work_root: &Path,
        bundle_out: &Path,
    ) -> Result<BuildOutput, String>;
}

/// Host-isolated reproducible builder supporting Cargo, CMake, and Meson
/// (works on Linux, macOS, and FreeBSD).
#[derive(Debug, Clone, Default)]
pub struct HostIsolated;

impl SandboxBackend for HostIsolated {
    fn name(&self) -> &'static str {
        "host-isolated"
    }

    fn build_bundle(
        &self,
        recipe: &Recipe,
        staged: &StagedInputs,
        work_root: &Path,
        bundle_out: &Path,
    ) -> Result<BuildOutput, String> {
        let (manifest_bytes, _manifest, bin_destinations) =
            parse_and_check_bundle_manifest(recipe, staged)?;

        match recipe.build.kind.as_str() {
            "cargo" => {
                // Fail closed if any ancestor above staged.src_dir (e.g. /tmp/.cargo/config.toml)
                // contains a Cargo config that Cargo's hierarchical config loader would merge.
                check_no_ancestor_cargo_config(&staged.crate_dir, &staged.src_dir)?;

                let build_env = BuildEnv::for_host_isolated(recipe, staged, work_root)?;
                let args = cargo_build_args(recipe)?;

                let (stdout, stderr) = run_cargo_bounded(
                    &build_env,
                    &staged.crate_dir,
                    &args,
                    Duration::from_secs(recipe.limits.timeout_secs),
                )?;

                let profile_rel = match &recipe.build.target {
                    Some(triple) => PathBuf::from("target").join(triple).join("release"),
                    None => PathBuf::from("target").join("release"),
                };
                let built_bins = stage_bundle_outputs(
                    recipe,
                    staged,
                    work_root,
                    &[profile_rel],
                    &bin_destinations,
                    &manifest_bytes,
                    bundle_out,
                )?;

                Ok(BuildOutput {
                    bundle_dir: bundle_out.to_path_buf(),
                    built_bins,
                    stdout,
                    stderr,
                })
            }
            "cmake" => build_cmake_host_isolated(
                recipe,
                staged,
                work_root,
                bundle_out,
                &manifest_bytes,
                &bin_destinations,
            ),
            "meson" => build_meson_host_isolated(
                recipe,
                staged,
                work_root,
                bundle_out,
                &manifest_bytes,
                &bin_destinations,
            ),
            other => Err(format!(
                "unsupported build.kind {:?} (supported: \"cargo\", \"cmake\", \"meson\")",
                other
            )),
        }
    }
}

/// Parse & validate `staged.manifest_path` against `recipe` and resolve every
/// `[build].bins` target to its manifest entry path.
pub(crate) fn parse_and_check_bundle_manifest(
    recipe: &Recipe,
    staged: &StagedInputs,
) -> Result<(Vec<u8>, portcullis_toml::Manifest, Vec<(String, String)>), String> {
    let manifest_bytes = opifex::content::read_regular_nofollow(
        &staged.manifest_path,
        opifex::content::MAX_MANIFEST,
    )?;
    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| "atrium.toml is not valid UTF-8".to_string())?;
    let manifest = portcullis_toml::Manifest::from_str(manifest_text)
        .map_err(|e| format!("atrium.toml parse error: {e:?}"))?;
    let report = portcullis_toml::validate(&manifest);
    if !report.is_ok() {
        return Err(format!(
            "atrium.toml validation failed: {}",
            report.errors.join("; ")
        ));
    }
    if manifest.app.id != recipe.package.id {
        return Err(format!(
            "atrium.toml [app].id {:?} does not match recipe [package].id {:?}",
            manifest.app.id, recipe.package.id
        ));
    }
    if manifest.app.version != recipe.package.version {
        return Err(format!(
            "atrium.toml [app].version {:?} does not match recipe [package].version {:?}",
            manifest.app.version, recipe.package.version
        ));
    }
    let bin_destinations = resolve_bin_destinations(&recipe.build.bins, &manifest)?;
    Ok((manifest_bytes, manifest, bin_destinations))
}

/// Authoritative in-jail C/C++ reproducibility `CFLAGS`/`CXXFLAGS`, including
/// Meson's in-jail relative path remap (`../../src[/<subdir>]=/src`).
pub fn in_jail_c_flags(subdir: Option<&str>) -> String {
    let mut flags = Vec::new();
    if let Some(sub) = subdir {
        let abs_sub = format!("/build/src/{sub}");
        let rel_sub = format!("../../src/{sub}");
        for from in [abs_sub, rel_sub] {
            flags.push(format!("-ffile-prefix-map={from}=/src"));
            flags.push(format!("-fdebug-prefix-map={from}=/src"));
            flags.push(format!("-fmacro-prefix-map={from}=/src"));
        }
    }
    for (from, to) in [
        ("/build/src", "/src"),
        ("../../src", "/src"),
        ("/build/work", "/build"),
    ] {
        flags.push(format!("-ffile-prefix-map={from}={to}"));
        flags.push(format!("-fdebug-prefix-map={from}={to}"));
        flags.push(format!("-fmacro-prefix-map={from}={to}"));
    }
    flags.push("-O2".into());
    flags.push("-g0".into());
    flags.join(" ")
}

/// Authoritative C/C++ reproducibility `CFLAGS`/`CXXFLAGS` for `HostIsolated`.
pub fn build_c_flags(staged: &StagedInputs, work_root: &Path) -> Result<String, String> {
    let mut flags: Vec<String> = Vec::new();
    let mut seen_prefixes: Vec<String> = Vec::new();
    let mut add_remap = |path: &Path, to: &str, label: &str| -> Result<(), String> {
        let mut variants = vec![safe_rustflag_path(path, label)?];
        if let Ok(canon) = fs::canonicalize(path) {
            let cs = safe_rustflag_path(&canon, label)?;
            if !variants.contains(&cs) {
                variants.push(cs);
            }
        }
        for raw in variants {
            let key = format!("{raw}={to}");
            if seen_prefixes.contains(&key) {
                continue;
            }
            seen_prefixes.push(key.clone());
            flags.push(format!("-ffile-prefix-map={key}"));
            flags.push(format!("-fdebug-prefix-map={key}"));
            flags.push(format!("-fmacro-prefix-map={key}"));
        }
        Ok(())
    };

    add_remap(&staged.crate_dir, "/src", "crate_dir")?;
    if staged.src_dir != staged.crate_dir {
        add_remap(&staged.src_dir, "/src", "src_dir")?;
    }
    add_remap(&staged.vendor_dir, "/vendor", "vendor_dir")?;
    add_remap(work_root, "/build", "work_root")?;

    // Meson invokes the compiler from `<work_root>/meson_build` using relative
    // paths to `<parent>/stage/src[/<subdir>]`; remap that relative prefix too
    // so `__FILE__` resolves cleanly to `/src/...`.
    if let Some(rel_src) = relative_path_between(&work_root.join("meson_build"), &staged.crate_dir) {
        if !rel_src.is_empty()
            && !rel_src.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace() || b == b'=')
        {
            let key = format!("{rel_src}=/src");
            if !seen_prefixes.contains(&key) {
                seen_prefixes.push(key.clone());
                flags.push(format!("-ffile-prefix-map={key}"));
                flags.push(format!("-fdebug-prefix-map={key}"));
                flags.push(format!("-fmacro-prefix-map={key}"));
            }
        }
    }

    flags.push("-O2".into());
    flags.push("-g0".into());
    Ok(flags.join(" "))
}

fn relative_path_between(from_dir: &Path, to_dir: &Path) -> Option<String> {
    let from_comps: Vec<_> = from_dir.components().collect();
    let to_comps: Vec<_> = to_dir.components().collect();
    let mut common = 0usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }
    if common == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_comps.len() {
        parts.push("..".into());
    }
    for c in &to_comps[common..] {
        parts.push(c.as_os_str().to_str()?.to_string());
    }
    Some(parts.join("/"))
}

/// Authoritative C/C++ deterministic `LDFLAGS`.
pub fn c_ldflags(_recipe: &Recipe) -> String {
    "-Wl,--build-id=none".to_string()
}

/// Construct strictly validated `cmake` configure arguments (NEVER via shell).
#[allow(clippy::too_many_arguments)]
pub fn cmake_configure_args(
    recipe: &Recipe,
    src_dir: &str,
    build_dir: &str,
    cc: Option<&str>,
    cxx: Option<&str>,
    cflags: &str,
    cxxflags: &str,
    ldflags: &str,
) -> Result<Vec<String>, String> {
    if recipe.build.kind != "cmake" {
        return Err(format!(
            "cmake_configure_args called for non-cmake build.kind {:?}",
            recipe.build.kind
        ));
    }
    for (k, v) in &recipe.build.configure {
        crate::recipe::validate_configure_entry("cmake", k, v)?;
    }

    let mut args = vec![
        "-G".into(),
        "Ninja".into(),
        "-S".into(),
        src_dir.to_string(),
        "-B".into(),
        build_dir.to_string(),
        "-DCMAKE_BUILD_TYPE=Release".into(),
        "-DFETCHCONTENT_FULLY_DISCONNECTED=ON".into(),
        "-DFETCHCONTENT_UPDATES_DISCONNECTED=ON".into(),
        "-DCMAKE_EXPORT_COMPILE_COMMANDS=OFF".into(),
        "-DCMAKE_INSTALL_PREFIX=/atrium".into(),
        "-DCMAKE_SKIP_BUILD_RPATH=ON".into(),
        "-DCMAKE_BUILD_WITH_INSTALL_RPATH=ON".into(),
    ];
    if !recipe.output.libs.is_empty() {
        args.push("-DCMAKE_INSTALL_RPATH=$ORIGIN/../lib".into());
    } else {
        args.push("-DCMAKE_SKIP_RPATH=ON".into());
    }
    if let Some(c) = cc {
        args.push(format!("-DCMAKE_C_COMPILER={c}"));
    }
    if let Some(cx) = cxx {
        args.push(format!("-DCMAKE_CXX_COMPILER={cx}"));
    }
    args.push(format!("-DCMAKE_C_FLAGS={cflags}"));
    args.push(format!("-DCMAKE_CXX_FLAGS={cxxflags}"));
    args.push(format!("-DCMAKE_EXE_LINKER_FLAGS={ldflags}"));
    args.push(format!("-DCMAKE_SHARED_LINKER_FLAGS={ldflags}"));
    args.push(format!("-DCMAKE_MODULE_LINKER_FLAGS={ldflags}"));

    for (k, v) in &recipe.build.configure {
        args.push(format!("-D{k}={v}"));
    }
    Ok(args)
}

/// Construct strictly validated `meson setup` arguments (NEVER via shell).
pub fn meson_setup_args(
    recipe: &Recipe,
    src_dir: &str,
    build_dir: &str,
) -> Result<Vec<String>, String> {
    if recipe.build.kind != "meson" {
        return Err(format!(
            "meson_setup_args called for non-meson build.kind {:?}",
            recipe.build.kind
        ));
    }
    for (k, v) in &recipe.build.configure {
        crate::recipe::validate_configure_entry("meson", k, v)?;
    }
    let mut args = vec![
        "setup".into(),
        "--wrap-mode=nodownload".into(),
        "--buildtype=release".into(),
        "--prefix=/atrium".into(),
        "--bindir=bin".into(),
        "--libdir=lib".into(),
    ];
    for (k, v) in &recipe.build.configure {
        args.push(format!("-D{k}={v}"));
    }
    args.push(build_dir.to_string());
    args.push(src_dir.to_string());
    Ok(args)
}

fn resolve_c_tool(candidates: &[&str]) -> Option<PathBuf> {
    for name in candidates {
        for dir in ["/usr/bin", "/usr/local/bin", "/bin"] {
            let p = Path::new(dir).join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Some(p) = find_in_path(name) {
            return Some(p);
        }
    }
    None
}

fn build_c_host_env(
    recipe: &Recipe,
    staged: &StagedInputs,
    work_root: &Path,
) -> Result<(Vec<(String, String)>, PathBuf, Option<PathBuf>, String, String), String> {
    let home_dir = work_root.join("home");
    let tmp_dir = work_root.join("tmp");
    create_dir_strict(&home_dir, 0o700)?;
    create_dir_strict(&tmp_dir, 0o700)?;

    let cc = resolve_c_tool(&["clang", "cc"])
        .ok_or_else(|| "could not locate C compiler (`clang` or `cc`)".to_string())?;
    let cxx = resolve_c_tool(&["clang++", "c++"]);
    let ar = resolve_c_tool(&["llvm-ar", "ar"]);

    let cc_str = safe_env_path(&cc, "CC")?;
    let cflags = build_c_flags(staged, work_root)?;
    let ldflags = c_ldflags(recipe);
    let epoch = recipe.effective_source_date_epoch().to_string();

    let mut vars = vec![
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ("HOME".into(), safe_env_path(&home_dir, "HOME")?),
        ("TMPDIR".into(), safe_env_path(&tmp_dir, "TMPDIR")?),
        ("SOURCE_DATE_EPOCH".into(), epoch),
        ("TZ".into(), "UTC".into()),
        ("LC_ALL".into(), "C".into()),
        ("LANG".into(), "C".into()),
        ("ZERO_AR_DATE".into(), "1".into()),
        ("CC".into(), cc_str),
        ("CFLAGS".into(), cflags.clone()),
        ("CXXFLAGS".into(), cflags.clone()),
        ("LDFLAGS".into(), ldflags.clone()),
    ];
    if let Some(ref cx) = cxx {
        vars.push(("CXX".into(), safe_env_path(cx, "CXX")?));
    }
    if let Some(ref a) = ar {
        vars.push(("AR".into(), safe_env_path(a, "AR")?));
    }
    Ok((vars, cc, cxx, cflags, ldflags))
}

fn run_command_bounded(
    bin: &Path,
    cwd: &Path,
    args: &[String],
    env_vars: &[(String, String)],
    deadline: Instant,
    label: &str,
) -> Result<(String, String), String> {
    let rem = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| format!("{label} exceeded wall-clock timeout"))?;
    let mut cmd = Command::new(bin);
    cmd.env_clear();
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    cmd.current_dir(cwd);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {} ({label}): {e}", bin.display()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = thread::spawn(move || read_bounded_stream(stdout_pipe));
    let stderr_thread = thread::spawn(move || read_bounded_stream(stderr_pipe));

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= rem || Instant::now() >= deadline {
                    kill_process_group(&mut child);
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(format!("{label} exceeded wall-clock timeout"));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                kill_process_group(&mut child);
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(format!("wait on {label} failed: {e}"));
            }
        }
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "{label} failed (exit {:?}):\n{}\n{}",
            status.code(),
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok((stdout, stderr))
}

fn build_cmake_host_isolated(
    recipe: &Recipe,
    staged: &StagedInputs,
    work_root: &Path,
    bundle_out: &Path,
    manifest_bytes: &[u8],
    bin_destinations: &[(String, String)],
) -> Result<BuildOutput, String> {
    let cmake_bin = resolve_c_tool(&["cmake"])
        .ok_or_else(|| "could not locate `cmake` binary".to_string())?;
    let _ninja_bin = resolve_c_tool(&["ninja"])
        .ok_or_else(|| "could not locate `ninja` binary required for CMake Ninja builds".to_string())?;

    let (env_vars, cc, cxx, cflags, ldflags) = build_c_host_env(recipe, staged, work_root)?;
    let build_dir = work_root.join("cmake_build");
    let destdir = work_root.join("destdir");
    create_dir_strict(&build_dir, 0o755)?;
    create_dir_strict(&destdir, 0o755)?;

    let src_str = safe_env_path(&staged.crate_dir, "cmake src_dir")?;
    let bld_str = safe_env_path(&build_dir, "cmake build_dir")?;
    let cc_str = safe_env_path(&cc, "cmake CC")?;
    let cxx_str = cxx.as_ref().map(|p| safe_env_path(p, "cmake CXX")).transpose()?;

    let cfg_args = cmake_configure_args(
        recipe,
        &src_str,
        &bld_str,
        Some(&cc_str),
        cxx_str.as_deref(),
        &cflags,
        &cflags,
        &ldflags,
    )?;

    let deadline = Instant::now() + Duration::from_secs(recipe.limits.timeout_secs);
    let (mut stdout, mut stderr) = run_command_bounded(
        &cmake_bin,
        work_root,
        &cfg_args,
        &env_vars,
        deadline,
        "cmake configure",
    )?;

    let bld_args = vec![
        "--build".into(),
        bld_str.clone(),
        "--parallel".into(),
        "1".into(),
    ];
    let (out2, err2) = run_command_bounded(
        &cmake_bin,
        work_root,
        &bld_args,
        &env_vars,
        deadline,
        "cmake build",
    )?;
    stdout.push_str(&out2);
    stderr.push_str(&err2);

    if verify_regular_file_under_root(work_root, Path::new("cmake_build/cmake_install.cmake"))?
        .is_some()
    {
        let mut inst_env = env_vars.clone();
        inst_env.push(("DESTDIR".into(), safe_env_path(&destdir, "DESTDIR")?));
        let inst_args = vec!["--install".into(), bld_str, "--prefix".into(), "/atrium".into()];
        let (out3, err3) = run_command_bounded(
            &cmake_bin,
            work_root,
            &inst_args,
            &inst_env,
            deadline,
            "cmake install",
        )?;
        stdout.push_str(&out3);
        stderr.push_str(&err3);
    }

    let search_rel_dirs = vec![
        PathBuf::from("destdir/atrium/bin"),
        PathBuf::from("destdir/atrium/lib"),
        PathBuf::from("destdir/atrium"),
        PathBuf::from("cmake_build"),
    ];
    let built_bins = stage_bundle_outputs_with_strip(
        recipe,
        staged,
        work_root,
        &search_rel_dirs,
        bin_destinations,
        manifest_bytes,
        bundle_out,
        work_root,
        &env_vars,
        deadline,
    )?;

    Ok(BuildOutput {
        bundle_dir: bundle_out.to_path_buf(),
        built_bins,
        stdout,
        stderr,
    })
}

fn build_meson_host_isolated(
    recipe: &Recipe,
    staged: &StagedInputs,
    work_root: &Path,
    bundle_out: &Path,
    manifest_bytes: &[u8],
    bin_destinations: &[(String, String)],
) -> Result<BuildOutput, String> {
    let meson_bin = resolve_c_tool(&["meson"])
        .ok_or_else(|| "could not locate `meson` binary".to_string())?;
    let _ninja_bin = resolve_c_tool(&["ninja"])
        .ok_or_else(|| "could not locate `ninja` binary required for Meson builds".to_string())?;

    let (env_vars, _cc, _cxx, _cflags, _ldflags) = build_c_host_env(recipe, staged, work_root)?;
    let build_dir = work_root.join("meson_build");
    let destdir = work_root.join("destdir");
    create_dir_strict(&destdir, 0o755)?;

    let src_str = safe_env_path(&staged.crate_dir, "meson src_dir")?;
    let bld_str = safe_env_path(&build_dir, "meson build_dir")?;
    let destdir_str = safe_env_path(&destdir, "meson destdir")?;

    let setup_args = meson_setup_args(recipe, &src_str, &bld_str)?;
    let deadline = Instant::now() + Duration::from_secs(recipe.limits.timeout_secs);
    let (mut stdout, mut stderr) = run_command_bounded(
        &meson_bin,
        work_root,
        &setup_args,
        &env_vars,
        deadline,
        "meson setup",
    )?;

    let compile_args = vec![
        "compile".into(),
        "-C".into(),
        bld_str.clone(),
        "-j".into(),
        "1".into(),
    ];
    let (out2, err2) = run_command_bounded(
        &meson_bin,
        work_root,
        &compile_args,
        &env_vars,
        deadline,
        "meson compile",
    )?;
    stdout.push_str(&out2);
    stderr.push_str(&err2);

    let install_args = vec![
        "install".into(),
        "-C".into(),
        bld_str,
        "--destdir".into(),
        destdir_str,
        "--no-rebuild".into(),
        "--quiet".into(),
    ];
    let (out3, err3) = run_command_bounded(
        &meson_bin,
        work_root,
        &install_args,
        &env_vars,
        deadline,
        "meson install",
    )?;
    stdout.push_str(&out3);
    stderr.push_str(&err3);

    let search_rel_dirs = vec![
        PathBuf::from("destdir/atrium/bin"),
        PathBuf::from("destdir/atrium/lib"),
        PathBuf::from("destdir/atrium"),
        PathBuf::from("meson_build"),
    ];
    let built_bins = stage_bundle_outputs_with_strip(
        recipe,
        staged,
        work_root,
        &search_rel_dirs,
        bin_destinations,
        manifest_bytes,
        bundle_out,
        work_root,
        &env_vars,
        deadline,
    )?;

    Ok(BuildOutput {
        bundle_dir: bundle_out.to_path_buf(),
        built_bins,
        stdout,
        stderr,
    })
}

/// Walk every path component from `trusted_root` through `rel_path` using
/// `symlink_metadata`, refusing ANY intermediate symlink, leaf symlink,
/// `..` traversal, or escape outside `trusted_root`.
///
/// Returns `Ok(None)` if an intermediate directory or leaf does not exist,
/// `Ok(Some(path))` if every intermediate component is a real directory and
/// the leaf is a real regular file strictly inside `trusted_root`, or `Err`
/// immediately if ANY component is a symlink or invalid.
pub(crate) fn verify_regular_file_under_root(
    trusted_root: &Path,
    rel_path: &Path,
) -> Result<Option<PathBuf>, String> {
    use std::path::Component;

    let root_meta = fs::symlink_metadata(trusted_root)
        .map_err(|e| format!("{}: {e}", trusted_root.display()))?;
    if !root_meta.file_type().is_dir() {
        return Err(format!(
            "{}: build work root must be a real directory (not a symlink)",
            trusted_root.display()
        ));
    }

    let comps: Vec<_> = rel_path.components().collect();
    if comps.is_empty() {
        return Err("artifact relative path must not be empty".into());
    }

    let mut cur = trusted_root.to_path_buf();
    for (idx, comp) in comps.iter().enumerate() {
        let seg = match comp {
            Component::Normal(s) => s,
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "artifact path {:?} contains forbidden traversal or root component",
                    rel_path
                ));
            }
        };
        cur.push(seg);
        let is_last = idx + 1 == comps.len();
        let meta = match fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", cur.display())),
        };
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{}: symlink component inside build work tree refused (host-escape protection)",
                cur.display()
            ));
        }
        if is_last {
            if !meta.file_type().is_file() {
                return Err(format!(
                    "{}: built artifact is not a regular file",
                    cur.display()
                ));
            }
        } else if !meta.file_type().is_dir() {
            return Err(format!(
                "{}: intermediate build output path is not a real directory",
                cur.display()
            ));
        }
    }

    // Defense in depth: confirm canonicalized artifact stays strictly under canonical root.
    let canon_root = fs::canonicalize(trusted_root)
        .map_err(|e| format!("{}: canonicalize failed: {e}", trusted_root.display()))?;
    let canon_cur = fs::canonicalize(&cur)
        .map_err(|e| format!("{}: canonicalize failed: {e}", cur.display()))?;
    if !canon_cur.starts_with(&canon_root) {
        return Err(format!(
            "{}: resolved artifact escapes trusted build root {}",
            cur.display(),
            canon_root.display()
        ));
    }
    Ok(Some(cur))
}

/// Locate a single built artifact `name` inside `search_rel_dirs` (each relative
/// to `trusted_root`), verifying EVERY intermediate directory and leaf component
/// via `symlink_metadata` so a hostile build script cannot plant an intermediate
/// symlink to exfiltrate host files.
pub fn find_built_artifact(
    trusted_root: &Path,
    search_rel_dirs: &[PathBuf],
    name: &str,
) -> Result<PathBuf, String> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        return Err(format!("invalid build artifact filename {:?}", name));
    }
    for rel_dir in search_rel_dirs {
        let rel = rel_dir.join(name);
        if let Some(found) = verify_regular_file_under_root(trusted_root, &rel)? {
            return Ok(found);
        }
    }
    Err(format!(
        "declared build artifact {:?} not found in build output directories",
        name
    ))
}

fn verify_elf_magic_nofollow(path: &Path) -> Result<(), String> {
    let mut f = opifex::content::open_nofollow(path)?;
    let meta = f
        .metadata()
        .map_err(|e| format!("{}: stat failed: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.mode() & 0o7000 != 0 {
        return Err(format!(
            "{}: setuid/setgid/sticky bits refused",
            path.display()
        ));
    }
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)
        .map_err(|_| format!("{}: file too short to be an ELF object", path.display()))?;
    if &magic != b"\x7fELF" {
        return Err(format!(
            "{}: missing ELF magic (refusing non-ELF shared library)",
            path.display()
        ));
    }
    Ok(())
}

/// Stage declared binaries, private shared libraries (`[output].libs`), static
/// assets, and `atrium.toml` into `bundle_out` using `O_NOFOLLOW` + `O_EXCL`.
pub(crate) fn stage_bundle_outputs(
    recipe: &Recipe,
    staged: &StagedInputs,
    trusted_root: &Path,
    search_rel_dirs: &[PathBuf],
    bin_destinations: &[(String, String)],
    manifest_bytes: &[u8],
    bundle_out: &Path,
) -> Result<Vec<(String, PathBuf)>, String> {
    stage_bundle_outputs_inner(
        recipe,
        staged,
        trusted_root,
        search_rel_dirs,
        bin_destinations,
        manifest_bytes,
        bundle_out,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_bundle_outputs_with_strip(
    recipe: &Recipe,
    staged: &StagedInputs,
    trusted_root: &Path,
    search_rel_dirs: &[PathBuf],
    bin_destinations: &[(String, String)],
    manifest_bytes: &[u8],
    bundle_out: &Path,
    strip_work_root: &Path,
    env_vars: &[(String, String)],
    deadline: Instant,
) -> Result<Vec<(String, PathBuf)>, String> {
    let strip_ctx = if recipe.output.strip {
        resolve_c_tool(&["llvm-strip", "strip"]).map(|strip_bin| StripContext {
            strip_bin,
            work_root: strip_work_root,
            env_vars,
            deadline,
        })
    } else {
        None
    };
    stage_bundle_outputs_inner(
        recipe,
        staged,
        trusted_root,
        search_rel_dirs,
        bin_destinations,
        manifest_bytes,
        bundle_out,
        strip_ctx,
    )
}

struct StripContext<'a> {
    strip_bin: PathBuf,
    work_root: &'a Path,
    env_vars: &'a [(String, String)],
    deadline: Instant,
}

#[allow(clippy::too_many_arguments)]
fn stage_bundle_outputs_inner(
    recipe: &Recipe,
    staged: &StagedInputs,
    trusted_root: &Path,
    search_rel_dirs: &[PathBuf],
    bin_destinations: &[(String, String)],
    manifest_bytes: &[u8],
    bundle_out: &Path,
    strip_ctx: Option<StripContext<'_>>,
) -> Result<Vec<(String, PathBuf)>, String> {
    let out_meta = fs::symlink_metadata(bundle_out)
        .map_err(|e| format!("{}: {e}", bundle_out.display()))?;
    if !out_meta.file_type().is_dir() {
        return Err(format!(
            "{}: bundle output path must be an existing real directory",
            bundle_out.display()
        ));
    }

    let strip_scratch = if let Some(ref ctx) = strip_ctx {
        let dir = ctx.work_root.join("strip_stage");
        create_dir_strict(&dir, 0o700)?;
        Some(dir)
    } else {
        None
    };

    let mut total_staged: u64 = 0;
    let mut built_bins = Vec::with_capacity(bin_destinations.len());
    for (idx, (bin_name, rel_dst)) in bin_destinations.iter().enumerate() {
        let compiled = find_built_artifact(trusted_root, search_rel_dirs, bin_name)?;
        let src_to_stage = if let (Some(ref ctx), Some(ref sdir)) = (&strip_ctx, &strip_scratch) {
            let tmp_bin = sdir.join(format!("bin-{idx}-{bin_name}"));
            let mut dummy_bytes = 0u64;
            stage_regular_file(
                &compiled,
                sdir,
                &format!("bin-{idx}-{bin_name}"),
                0o755,
                recipe.limits.max_output_bytes,
                &mut dummy_bytes,
                true,
            )?;
            let tmp_str = safe_env_path(&tmp_bin, "strip target")?;
            let _ = run_command_bounded(
                &ctx.strip_bin,
                sdir,
                &["--strip-all".into(), tmp_str],
                ctx.env_vars,
                ctx.deadline,
                "strip binary",
            )?;
            tmp_bin
        } else {
            compiled
        };

        let dst_path = stage_regular_file(
            &src_to_stage,
            bundle_out,
            rel_dst,
            0o755,
            recipe.limits.max_output_bytes,
            &mut total_staged,
            true,
        )?;
        built_bins.push((bin_name.clone(), dst_path));
    }

    // Stage optional private shared libraries under `lib/<name>`, verifying
    // non-base-system-lib, O_NOFOLLOW, non-setuid, and ELF magic.
    for (idx, lib_name) in recipe.output.libs.iter().enumerate() {
        if !crate::recipe::is_safe_private_lib_name(lib_name) {
            return Err(format!("[output].libs {:?}: invalid library name", lib_name));
        }
        if crate::recipe::is_forbidden_base_system_lib(lib_name) {
            return Err(format!(
                "[output].libs {:?}: base system library refused",
                lib_name
            ));
        }
        let compiled_lib = find_built_artifact(trusted_root, search_rel_dirs, lib_name)?;
        verify_elf_magic_nofollow(&compiled_lib)?;
        let src_to_stage = if let (Some(ref ctx), Some(ref sdir)) = (&strip_ctx, &strip_scratch) {
            let tmp_name = format!("lib-{idx}-{lib_name}");
            let tmp_lib = sdir.join(&tmp_name);
            let mut dummy_bytes = 0u64;
            stage_regular_file(
                &compiled_lib,
                sdir,
                &tmp_name,
                0o755,
                recipe.limits.max_output_bytes,
                &mut dummy_bytes,
                true,
            )?;
            let tmp_str = safe_env_path(&tmp_lib, "strip lib target")?;
            let _ = run_command_bounded(
                &ctx.strip_bin,
                sdir,
                &["--strip-unneeded".into(), tmp_str],
                ctx.env_vars,
                ctx.deadline,
                "strip shared library",
            )?;
            tmp_lib
        } else {
            compiled_lib
        };
        let rel_dst = format!("lib/{lib_name}");
        let dst_path = stage_regular_file(
            &src_to_stage,
            bundle_out,
            &rel_dst,
            0o755,
            recipe.limits.max_output_bytes,
            &mut total_staged,
            true,
        )?;
        built_bins.push((lib_name.clone(), dst_path));
    }

    for asset in &recipe.output.assets {
        let src_asset = resolve_safe_rel_file(&staged.crate_dir, &asset.src)?;
        stage_regular_file(
            &src_asset,
            bundle_out,
            &asset.dst,
            0o644,
            recipe.limits.max_output_bytes,
            &mut total_staged,
            false,
        )?;
    }

    // Write verified atrium.toml into bundle root via O_EXCL | O_NOFOLLOW.
    write_file_excl_nofollow(
        &bundle_out.join(opifex::content::MANIFEST),
        manifest_bytes,
        0o644,
    )?;

    Ok(built_bins)
}

/// Refuse any `.cargo/config.toml`, `.cargo/config`, or symlinked `.cargo`
/// in any ancestor directory strictly above `src_dir` (and any subdir between
/// `crate_dir` and `src_dir`), blocking `/tmp/.cargo/config.toml` hijacking on
/// shared hosts.
pub fn check_no_ancestor_cargo_config(crate_dir: &Path, src_dir: &Path) -> Result<(), String> {
    let mut dirs_to_check: Vec<PathBuf> = Vec::new();

    // Check intermediate subdirs between crate_dir and src_dir (if subdir is set).
    let mut cur = crate_dir;
    while cur != src_dir {
        dirs_to_check.push(cur.to_path_buf());
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }

    // Check every ancestor strictly above src_dir up to `/`.
    for anc in src_dir.ancestors().skip(1) {
        dirs_to_check.push(anc.to_path_buf());
    }
    if let Ok(canon_src) = fs::canonicalize(src_dir) {
        for anc in canon_src.ancestors().skip(1) {
            let pb = anc.to_path_buf();
            if !dirs_to_check.contains(&pb) {
                dirs_to_check.push(pb);
            }
        }
    }

    for dir in dirs_to_check {
        let dot_cargo = dir.join(".cargo");
        match fs::symlink_metadata(&dot_cargo) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!(
                    "ancestor Cargo config hijack refused: {} is a symlink",
                    dot_cargo.display()
                ));
            }
            Ok(_) => {
                for cfg_name in ["config.toml", "config"] {
                    let cfg_path = dot_cargo.join(cfg_name);
                    if fs::symlink_metadata(&cfg_path).is_ok() {
                        return Err(format!(
                            "ancestor Cargo config detected at {} (refusing to run cargo: config-hijack protection)",
                            cfg_path.display()
                        ));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                // Unreadable system parent dir cannot expose a config readable by us.
            }
            Err(e) => {
                return Err(format!(
                    "failed checking ancestor {}: {e}",
                    dot_cargo.display()
                ));
            }
        }
    }
    Ok(())
}

/// Build the argv list for `cargo build` (never passes through a shell).
pub fn cargo_build_args(recipe: &Recipe) -> Result<Vec<String>, String> {
    if recipe.build.kind != "cargo" {
        return Err(format!(
            "cargo_build_args called for non-cargo build.kind {:?}",
            recipe.build.kind
        ));
    }
    let mut args = vec![
        "build".to_string(),
        "--locked".to_string(),
        "--offline".to_string(),
        "--release".to_string(),
        // Defense-in-depth CLI config overrides clearing any wrapper settings.
        "--config".to_string(),
        "build.rustc-wrapper=\"\"".to_string(),
        "--config".to_string(),
        "build.rustc-workspace-wrapper=\"\"".to_string(),
        "--config".to_string(),
        "net.offline=true".to_string(),
    ];
    if recipe.build.no_default_features {
        args.push("--no-default-features".to_string());
    }
    if !recipe.build.features.is_empty() {
        args.push("--features".to_string());
        args.push(recipe.build.features.join(","));
    }
    if let Some(target) = &recipe.build.target {
        args.push("--target".to_string());
        args.push(target.clone());
    }
    for bin in &recipe.build.bins {
        args.push("--bin".to_string());
        args.push(bin.clone());
    }
    Ok(args)
}

/// Map each `[build].bins` target name to its declared destination path in `atrium.toml`
/// (`entry`, `[[workers]]`, `[roles.app-settings]`), failing closed on any mismatch.
fn resolve_bin_destinations(
    bins: &[String],
    manifest: &portcullis_toml::Manifest,
) -> Result<Vec<(String, String)>, String> {
    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    let mut register = |rel: &str| -> Result<(), String> {
        let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        if declared.insert(name.clone(), rel.to_string()).is_some() {
            return Err(format!(
                "atrium.toml declares two executable entries with the same basename {:?}",
                name
            ));
        }
        Ok(())
    };
    register(manifest.entry())?;
    for w in &manifest.workers {
        register(&w.entry)?;
    }
    if let Some(pane) = manifest
        .roles
        .as_ref()
        .and_then(|r| r.app_settings.as_ref())
    {
        register(&pane.entry)?;
    }

    let mut out = Vec::with_capacity(bins.len());
    for bin in bins {
        let Some(dst) = declared.remove(bin) else {
            return Err(format!(
                "[build].bins {:?} does not match any entry/worker declared in atrium.toml",
                bin
            ));
        };
        out.push((bin.clone(), dst));
    }
    if !declared.is_empty() {
        let missing: Vec<String> = declared.into_values().collect();
        return Err(format!(
            "atrium.toml declares executable entries not listed in [build].bins: {}",
            missing.join(", ")
        ));
    }
    Ok(out)
}

fn kill_process_group(child: &mut std::process::Child) {
    if let Ok(pgid) = i32::try_from(child.id()) {
        if pgid > 0 {
            // SAFETY: `process_group(0)` placed the spawned child in its own
            // process group with PGID == child.id() (`pgid > 0`), and we have
            // not yet waited on `child` so the PID/PGID cannot be recycled.
            // Sending SIGKILL to `-pgid` kills cargo and all descendants
            // (rustc, build.rs, spawned helpers) atomically so pipe readers hit EOF.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_cargo_bounded(
    build_env: &BuildEnv,
    crate_dir: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<(String, String), String> {
    let mut cmd = Command::new(&build_env.cargo_bin);
    cmd.env_clear();
    for (k, v) in &build_env.vars {
        cmd.env(k, v);
    }
    cmd.current_dir(crate_dir);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Place cargo + all rustc/build.rs descendants in an isolated process group
    // so timeout termination kills the entire tree and prevents join() deadlocks.
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", build_env.cargo_bin.display()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = thread::spawn(move || read_bounded_stream(stdout_pipe));
    let stderr_thread = thread::spawn(move || read_bounded_stream(stderr_pipe));

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    kill_process_group(&mut child);
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(format!(
                        "cargo build exceeded wall-clock timeout ({}s)",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                kill_process_group(&mut child);
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(format!("wait on cargo build failed: {e}"));
            }
        }
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();

    if !status.success() {
        return Err(format!(
            "cargo build failed (exit {:?}):\n{}",
            status.code(),
            stderr.trim()
        ));
    }
    Ok((stdout, stderr))
}

fn read_bounded_stream<R: Read>(pipe: Option<R>) -> String {
    let Some(mut r) = pipe else {
        return String::new();
    };
    let mut captured = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = MAX_CAPTURED_LOG_BYTES.saturating_sub(captured.len());
                if room > 0 {
                    let take = n.min(room);
                    captured.extend_from_slice(&chunk[..take]);
                }
                // Keep draining to EOF past MAX_CAPTURED_LOG_BYTES without
                // retaining excess bytes so verbose builds never hit SIGPIPE.
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&captured).into_owned()
}

fn stage_regular_file(
    src: &Path,
    bundle_root: &Path,
    rel_dst: &str,
    mode: u32,
    max_total_bytes: u64,
    total_bytes: &mut u64,
    allow_src_hardlink: bool,
) -> Result<PathBuf, String> {
    if let Some((parent, _)) = rel_dst.rsplit_once('/') {
        ensure_dir_chain_safe(bundle_root, parent)?;
    }
    let mut r = opifex::content::open_nofollow(src)?;
    let meta = r
        .metadata()
        .map_err(|e| format!("{}: stat failed: {e}", src.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", src.display()));
    }
    if !allow_src_hardlink && meta.nlink() > 1 {
        return Err(format!("{}: hardlink refused", src.display()));
    }
    if meta.mode() & 0o7000 != 0 {
        return Err(format!("{}: setuid/setgid/sticky refused", src.display()));
    }

    let dst = bundle_root.join(rel_dst);
    let mut w = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(&dst)
        .map_err(|e| format!("stage {}: {e}", dst.display()))?;

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = r
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", src.display()))?;
        if n == 0 {
            break;
        }
        *total_bytes = total_bytes
            .checked_add(n as u64)
            .ok_or_else(|| "staged bundle size overflow".to_string())?;
        if *total_bytes > max_total_bytes {
            return Err(format!(
                "staged output exceeds [limits].max_output_bytes ({} > {max_total_bytes})",
                *total_bytes
            ));
        }
        w.write_all(&buf[..n])
            .map_err(|e| format!("write {}: {e}", dst.display()))?;
    }
    drop(w);
    fs::set_permissions(&dst, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", dst.display()))?;
    Ok(dst)
}

// ---------------------------------------------------------------------------
// Phase 2 FreeBSD Jail Plan (`FreeBsdJailPlan`)
// ---------------------------------------------------------------------------

/// A single validated `nullfs` mount line for FreeBSD `jail.conf` `mount.fstab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NullfsMount {
    pub host_src: String,
    pub jail_dst: String,
    pub opts: Vec<String>,
}

/// Caller inputs for generating a Phase 2 on-device FreeBSD build jail plan.
#[derive(Debug, Clone)]
pub struct FreeBsdJailOpts {
    /// Short unique build run tag (`[a-z0-9-]`, 1..=16 bytes).
    pub run_id: String,
    /// Host path to the disposable jail root directory (e.g. `/var/db/fabrica/jails/<run>`).
    pub jail_root: String,
    /// Host path to verified Phase 1 source directory.
    pub host_src: String,
    /// Optional host path to verified Phase 1 vendor directory.
    pub host_vendor: Option<String>,
    /// Host path to disk-quota-bounded writable build workspace (NEVER unbounded tmpfs).
    pub host_work: String,
    /// Host path containing signed read-only toolchain layers (`<root>/<name>@<version>`).
    pub host_toolchains_root: String,
    /// Host path where the rendered fstab will live.
    pub fstab_path: String,
    /// Unprivileged build user inside the jail (default `_fabrica`).
    pub jail_user: String,
    /// Baseline devfs ruleset id (default `22`, Atrium's `atrium_app`).
    pub devfs_ruleset: u32,
}

impl Default for FreeBsdJailOpts {
    fn default() -> Self {
        Self {
            run_id: "r1".into(),
            jail_root: "/var/db/fabrica/jails/r1".into(),
            host_src: "/var/db/fabrica/stage/r1/src".into(),
            host_vendor: None,
            host_work: "/var/db/fabrica/work/r1".into(),
            host_toolchains_root: "/var/lib/atrium/layers".into(),
            fstab_path: "/var/db/fabrica/jails/r1.fstab".into(),
            jail_user: DEFAULT_JAIL_USER.into(),
            devfs_ruleset: DEFAULT_DEVFS_RULESET,
        }
    }
}

/// Pure, validated Phase 2 FreeBSD jail + `nullfs` + `rctl(8)` build plan.
///
/// Every token is validated strictly before rendering — renderers refuse any
/// unsafe character (`;`, `\n`, `"`, `'`, `$`, whitespace, `..`, etc.) rather
/// than attempting shell or `jail.conf` escaping (`AGENTS.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeBsdJailPlan {
    pub jail_name: String,
    pub hostname: String,
    pub jail_root: String,
    pub jail_user: String,
    pub devfs_ruleset: u32,
    /// Policy class resolved by `jaild` (`docs/spec/jail-sysfil.md`), not a raw `jail.conf` key.
    pub sysfil_class: String,
    pub fstab_path: String,
    pub mounts: Vec<NullfsMount>,
    pub rctl_rules: Vec<String>,
    pub work_disk_mb: u64,
    pub timeout_secs: u64,
    pub env: Vec<(String, String)>,
    pub cargo_args: Vec<String>,
}

impl FreeBsdJailPlan {
    /// Construct and validate a complete FreeBSD jail build plan from `recipe` and `opts`.
    pub fn from_recipe(recipe: &Recipe, opts: &FreeBsdJailOpts) -> Result<Self, String> {
        validate_run_id(&opts.run_id)?;
        validate_abs_token_path(&opts.jail_root, "jail_root")?;
        validate_abs_token_path(&opts.host_src, "host_src")?;
        if let Some(v) = &opts.host_vendor {
            validate_abs_token_path(v, "host_vendor")?;
        }
        validate_abs_token_path(&opts.host_work, "host_work")?;
        validate_abs_token_path(&opts.host_toolchains_root, "host_toolchains_root")?;
        validate_abs_token_path(&opts.fstab_path, "fstab_path")?;
        validate_unix_user(&opts.jail_user)?;
        if opts.devfs_ruleset == 0 {
            return Err("devfs_ruleset must be non-zero (baseline atrium_app is 22)".into());
        }

        // Validate package id again (defense in depth against mutated structs).
        if recipe.package.id.len() > 128
            || !portcullis_toml::validate::is_valid_app_id(&recipe.package.id)
        {
            return Err(format!(
                "invalid package id {:?} for FreeBsdJailPlan",
                recipe.package.id
            ));
        }

        let jail_name = build_jail_name(&recipe.package.id, &opts.run_id)?;
        let hostname = format!("fabrica-{}", recipe.package.id);
        validate_hostname(&hostname)?;

        let root_trimmed = opts.jail_root.trim_end_matches('/');
        let mut mounts = Vec::new();
        // Read-only, non-executable source mount.
        mounts.push(NullfsMount {
            host_src: opts.host_src.clone(),
            jail_dst: format!("{root_trimmed}/build/src"),
            opts: vec!["ro".into(), "nosuid".into(), "noexec".into()],
        });
        // Optional read-only, non-executable vendor mount.
        if let Some(v) = &opts.host_vendor {
            mounts.push(NullfsMount {
                host_src: v.clone(),
                jail_dst: format!("{root_trimmed}/build/vendor"),
                opts: vec!["ro".into(), "nosuid".into(), "noexec".into()],
            });
        }
        // Signed read-only toolchain layers mounted at `/atrium/toolchains/<name>`.
        let tc_root = opts.host_toolchains_root.trim_end_matches('/');
        let mut path_entries = Vec::new();
        for layer_ref in &recipe.toolchain.layers {
            let Some((name, _ver)) = portcullis_toml::layer::parse_ref(layer_ref) else {
                return Err(format!(
                    "invalid toolchain layer reference {:?} in FreeBsdJailPlan",
                    layer_ref
                ));
            };
            let src = format!("{tc_root}/{layer_ref}");
            validate_abs_token_path(&src, "toolchain layer source")?;
            let dst = format!("{root_trimmed}/atrium/toolchains/{name}");
            validate_abs_token_path(&dst, "toolchain layer mountpoint")?;
            mounts.push(NullfsMount {
                host_src: src,
                jail_dst: dst,
                opts: vec!["ro".into(), "nosuid".into()],
            });
            path_entries.push(format!("/atrium/toolchains/{name}/bin"));
        }
        path_entries.push("/usr/bin".into());
        path_entries.push("/bin".into());

        // Single writable directory: backing-quota-bounded `/build/work`
        // (enforced via backing dataset/volume quota, never unbounded tmpfs).
        mounts.push(NullfsMount {
            host_src: opts.host_work.clone(),
            jail_dst: format!("{root_trimmed}/build/work"),
            opts: vec!["rw".into(), "nosuid".into()],
        });

        // Per-process `wallclock:sigkill=.../process` prevents `/jail` summation
        // across concurrent rustc workers; overall jail deadline is enforced by
        // the host supervisor watchdog.
        let rctl_rules = vec![
            format!(
                "jail:{jail_name}:memoryuse:sigkill={}M",
                recipe.limits.max_ram_mb
            ),
            format!(
                "jail:{jail_name}:maxproc:deny={}",
                recipe.limits.max_procs
            ),
            format!("jail:{jail_name}:pcpu:deny={}", recipe.limits.pcpu),
            format!(
                "jail:{jail_name}:wallclock:sigkill={}/process",
                recipe.limits.timeout_secs
            ),
        ];

        let mut rustflags = String::from(
            "--remap-path-prefix=/build/src=/src \
             --remap-path-prefix=/build/vendor=/vendor \
             --remap-path-prefix=/build/work/cargo_home=/cargo \
             --remap-path-prefix=/build/work/target=/target \
             -C debuginfo=0 -C codegen-units=1",
        );
        if recipe.output.strip {
            rustflags.push_str(" -C strip=symbols");
        }

        let env = vec![
            ("PATH".into(), path_entries.join(":")),
            ("HOME".into(), "/build/work/home".into()),
            ("TMPDIR".into(), "/build/work/tmp".into()),
            ("CARGO_HOME".into(), "/build/work/cargo_home".into()),
            ("CARGO_TARGET_DIR".into(), "/build/work/target".into()),
            (
                "SOURCE_DATE_EPOCH".into(),
                recipe.effective_source_date_epoch().to_string(),
            ),
            ("CARGO_INCREMENTAL".into(), "0".into()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
            ("CARGO_TERM_COLOR".into(), "never".into()),
            ("TZ".into(), "UTC".into()),
            ("LC_ALL".into(), "C".into()),
            ("LANG".into(), "C".into()),
            ("RUSTFLAGS".into(), rustflags),
        ];

        let cargo_args = if recipe.build.kind == "cargo" {
            cargo_build_args(recipe)?
        } else {
            Vec::new()
        };

        Ok(Self {
            jail_name,
            hostname,
            jail_root: opts.jail_root.clone(),
            jail_user: opts.jail_user.clone(),
            devfs_ruleset: opts.devfs_ruleset,
            sysfil_class: BUILD_SYSFIL_CLASS.into(),
            fstab_path: opts.fstab_path.clone(),
            mounts,
            rctl_rules,
            work_disk_mb: recipe.limits.work_disk_mb,
            timeout_secs: recipe.limits.timeout_secs,
            env,
            cargo_args,
        })
    }

    /// Render a validated FreeBSD `jail.conf(5)` block.
    ///
    /// Uses `vnet = new;` with zero attached interfaces and NO `ip4`/`ip6`
    /// settings (matching `portcullis-jail`: on FreeBSD `ip4=disable` leaks host
    /// NICs/MACs and conflicts with `vnet=new`).
    pub fn render_jail_conf(&self) -> Result<String, String> {
        validate_jail_name(&self.jail_name)?;
        validate_hostname(&self.hostname)?;
        validate_abs_token_path(&self.jail_root, "jail_root")?;
        validate_abs_token_path(&self.fstab_path, "fstab_path")?;
        validate_unix_user(&self.jail_user)?;
        validate_sysfil_class(&self.sysfil_class)?;
        if self.devfs_ruleset == 0 {
            return Err("devfs_ruleset must be non-zero".into());
        }

        Ok(format!(
            "# Fabrica hermetic build jail (sysfil_class = {}, work_disk_mb = {}M)\n\
             {} {{\n\
             \tpath = \"{}\";\n\
             \thost.hostname = \"{}\";\n\
             \tpersist = false;\n\
             \tvnet = new;\n\
             \tallow.raw_sockets = false;\n\
             \tallow.mount = false;\n\
             \tallow.set_hostname = false;\n\
             \tallow.chflags = false;\n\
             \tenforce_statfs = 2;\n\
             \tchildren.max = 0;\n\
             \tmount.devfs = true;\n\
             \tdevfs_ruleset = {};\n\
             \tmount.fstab = \"{}\";\n\
             \texec.clean = true;\n\
             \texec.system_jail_user = true;\n\
             \texec.jail_user = \"{}\";\n\
             }}\n",
            self.sysfil_class,
            self.work_disk_mb,
            self.jail_name,
            self.jail_root,
            self.hostname,
            self.devfs_ruleset,
            self.fstab_path,
            self.jail_user,
        ))
    }

    /// Render validated `nullfs` `fstab(5)` lines for `mount.fstab`.
    pub fn render_fstab(&self) -> Result<String, String> {
        let mut out = String::new();
        for m in &self.mounts {
            validate_abs_token_path(&m.host_src, "mount host_src")?;
            validate_abs_token_path(&m.jail_dst, "mount jail_dst")?;
            if m.opts.is_empty() {
                return Err("mount options must be non-empty".into());
            }
            for opt in &m.opts {
                if !matches!(opt.as_str(), "ro" | "rw" | "nosuid" | "noexec") {
                    return Err(format!("disallowed nullfs mount option {:?}", opt));
                }
            }
            out.push_str(&format!(
                "{}\t{}\tnullfs\t{}\t0\t0\n",
                m.host_src,
                m.jail_dst,
                m.opts.join(",")
            ));
        }
        Ok(out)
    }

    /// Return validated FreeBSD `rctl(8)` rules, strictly verifying exact
    /// `jail:<name>:<resource>:<action>=<amount>[/<per>]` grammar.
    pub fn render_rctl_rules(&self) -> Result<Vec<String>, String> {
        validate_jail_name(&self.jail_name)?;
        let prefix = format!("jail:{}:", self.jail_name);
        for rule in &self.rctl_rules {
            let Some(rest) = rule.strip_prefix(&prefix) else {
                return Err(format!("unsafe rctl rule prefix {:?}", rule));
            };
            let Some((resource, action_and_val)) = rest.split_once(':') else {
                return Err(format!("malformed rctl rule {:?}", rule));
            };
            let Some((action, val_and_per)) = action_and_val.split_once('=') else {
                return Err(format!("malformed rctl rule {:?}", rule));
            };
            let (amount, per) = match val_and_per.split_once('/') {
                Some((a, p)) => (a, Some(p)),
                None => (val_and_per, None),
            };
            let valid = match (resource, action, per) {
                ("memoryuse", "sigkill", None) => amount
                    .strip_suffix('M')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
                ("maxproc", "deny", None) | ("pcpu", "deny", None) => {
                    !amount.is_empty() && amount.bytes().all(|b| b.is_ascii_digit())
                }
                ("wallclock", "sigkill", Some("process")) => {
                    !amount.is_empty() && amount.bytes().all(|b| b.is_ascii_digit())
                }
                _ => false,
            };
            if !valid {
                return Err(format!("unsafe rctl rule {:?}", rule));
            }
        }
        Ok(self.rctl_rules.clone())
    }
}

impl SandboxBackend for FreeBsdJailPlan {
    fn name(&self) -> &'static str {
        "freebsd-jail-plan"
    }

    fn build_bundle(
        &self,
        _recipe: &Recipe,
        _staged: &StagedInputs,
        _work_root: &Path,
        _bundle_out: &Path,
    ) -> Result<BuildOutput, String> {
        // Validate the plan first so malformed plans fail for the right reason.
        let _ = self.render_jail_conf()?;
        let _ = self.render_fstab()?;
        let _ = self.render_rctl_rules()?;
        Err(
            "FreeBsdJailPlan is a validated jaild execution plan; live FreeBSD jail execution is Phase 2 on-device (use HostIsolated for host/CI builds)"
                .into(),
        )
    }
}

fn build_jail_name(app_id: &str, run_id: &str) -> Result<String, String> {
    let mut sanitized = String::with_capacity(app_id.len());
    for b in app_id.bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() {
            sanitized.push(b as char);
        } else if matches!(b, b'.' | b'-') {
            sanitized.push('-');
        } else {
            return Err(format!(
                "package id {:?} contains unsafe byte for jail name",
                app_id
            ));
        }
    }
    let name = format!("fabrica-{sanitized}--{run_id}");
    if name.len() > 64 {
        // Use a deterministic SHA-256 prefix rather than silently truncating
        // (avoids collisions between long app ids).
        let digest = fetch::sha256_hex(app_id.as_bytes());
        let short = digest
            .get(..16)
            .ok_or_else(|| "internal sha256 digest length error".to_string())?;
        let hashed = format!("fabrica-{short}--{run_id}");
        validate_jail_name(&hashed)?;
        return Ok(hashed);
    }
    validate_jail_name(&name)?;
    Ok(name)
}

fn validate_jail_name(name: &str) -> Result<(), String> {
    let b = name.as_bytes();
    let Some(&first) = b.first() else {
        return Err("jail name must be non-empty".into());
    };
    if b.len() > 64
        || !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
    {
        return Err(format!(
            "unsafe jail name {:?}: must match ^[a-z0-9][a-z0-9_-]{{0,63}}$",
            name
        ));
    }
    Ok(())
}

fn validate_run_id(id: &str) -> Result<(), String> {
    let b = id.as_bytes();
    let Some(&first) = b.first() else {
        return Err("run_id must be non-empty".into());
    };
    if b.len() > 16
        || !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    {
        return Err(format!(
            "unsafe run_id {:?}: must be 1..=16 lowercase alphanumeric/dash chars",
            id
        ));
    }
    Ok(())
}

fn validate_hostname(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return Err(format!("unsafe jail hostname {:?}", host));
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(format!("unsafe jail hostname {:?}", host));
        }
    }
    Ok(())
}

fn validate_unix_user(user: &str) -> Result<(), String> {
    let b = user.as_bytes();
    let Some(&first) = b.first() else {
        return Err("jail_user must be non-empty".into());
    };
    if b.len() > 32
        || !(first.is_ascii_lowercase() || first == b'_')
        || !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    {
        return Err(format!("unsafe jail_user {:?}", user));
    }
    Ok(())
}

fn validate_sysfil_class(class: &str) -> Result<(), String> {
    if class.is_empty()
        || class.len() > 32
        || !class
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(format!("unsafe sysfil_class {:?}", class));
    }
    Ok(())
}

fn validate_abs_token_path(p: &str, label: &str) -> Result<(), String> {
    if !p.starts_with('/') || p.len() < 2 || p.len() > 512 {
        return Err(format!(
            "{label} {:?}: must be an absolute path (2..=512 bytes)",
            p
        ));
    }
    if p.ends_with('/') {
        return Err(format!("{label} {:?}: must not have a trailing `/`", p));
    }
    for comp in p[1..].split('/') {
        if comp.is_empty()
            || comp == "."
            || comp == ".."
            || !comp.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'@')
            })
        {
            return Err(format!(
                "{label} {:?}: contains disallowed path component {:?}",
                p, comp
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// End-to-End Build & Repro-Check Orchestrators
// ---------------------------------------------------------------------------

/// Result of a complete Phase 1 -> Phase 2 -> Phase 3 build.
#[derive(Debug, Clone)]
pub struct FullBuildResult {
    pub audit: AuditResult,
    pub built_bins: Vec<(String, PathBuf)>,
    pub lock_sha256: String,
    pub kept_work_dir: Option<PathBuf>,
}

/// Run the full 3-phase build pipeline (Phase 1 Fetch & Verify -> Phase 2
/// `HostIsolated` Build -> Phase 3 Hostile-Output Audit & unsigned Pack)
/// placing the packed unsigned bundle into `bundle_out`.
pub fn build_from_recipe(
    recipe: &Recipe,
    stage_opts: StageOpts<'_>,
    bundle_out: &Path,
    audit_opts: AuditOpts,
) -> Result<FullBuildResult, String> {
    build_from_recipe_with_backend(recipe, stage_opts, &HostIsolated, bundle_out, audit_opts, false)
}

/// Run the full 3-phase build pipeline using an explicit [`SandboxBackend`]
/// (`HostIsolated` or `FreeBsdJailRunner`), optionally preserving the build
/// workspace directory (`keep_work`) for local debugging.
pub fn build_from_recipe_with_backend(
    recipe: &Recipe,
    stage_opts: StageOpts<'_>,
    backend: &dyn SandboxBackend,
    bundle_out: &Path,
    audit_opts: AuditOpts,
    keep_work: bool,
) -> Result<FullBuildResult, String> {
    let work_tmp = tempfile::Builder::new()
        .prefix("fabrica-work-")
        .tempdir()
        .map_err(|e| format!("failed to create isolated temp work dir: {e}"))?;
    let mut res = build_in_workdir_inner(
        recipe,
        stage_opts,
        backend,
        work_tmp.path(),
        bundle_out,
        audit_opts,
        true,
    )?;
    if keep_work {
        let kept = work_tmp.keep();
        res.kept_work_dir = Some(kept);
    }
    Ok(res)
}

/// Same as [`build_from_recipe`], using an explicit isolated workspace root
/// (used by [`repro_check`] to force distinct path lengths across two builds).
pub fn build_in_workdir(
    recipe: &Recipe,
    stage_opts: StageOpts<'_>,
    work_root: &Path,
    bundle_out: &Path,
    audit_opts: AuditOpts,
) -> Result<FullBuildResult, String> {
    build_in_workdir_inner(
        recipe,
        stage_opts,
        &HostIsolated,
        work_root,
        bundle_out,
        audit_opts,
        true,
    )
}

/// Build a synthesized catalog `Release` recipe in an explicit isolated
/// workspace root using the supplied [`SandboxBackend`].
pub(crate) fn build_release_in_workdir_with_backend(
    recipe: &Recipe,
    stage_opts: StageOpts<'_>,
    backend: &dyn SandboxBackend,
    work_root: &Path,
    bundle_out: &Path,
    audit_opts: AuditOpts,
) -> Result<FullBuildResult, String> {
    build_in_workdir_inner(
        recipe,
        stage_opts,
        backend,
        work_root,
        bundle_out,
        audit_opts,
        false,
    )
}

fn validate_empty_bundle_out(bundle_out: &Path) -> Result<(u64, u64), String> {
    let meta = fs::symlink_metadata(bundle_out)
        .map_err(|e| format!("{}: {e}", bundle_out.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!(
            "{}: bundle output path must be an existing real directory (not a symlink)",
            bundle_out.display()
        ));
    }
    if fs::read_dir(bundle_out)
        .map_err(|e| format!("{}: {e}", bundle_out.display()))?
        .next()
        .is_some()
    {
        return Err(format!(
            "{}: bundle output directory must be empty",
            bundle_out.display()
        ));
    }
    Ok((meta.dev(), meta.ino()))
}

fn map_staged_bins_for_commit(
    built_bins: &[(String, PathBuf)],
    out_stage: &Path,
    bundle_out: &Path,
) -> Result<Vec<(String, PathBuf)>, String> {
    use std::path::Component;

    let mut committed = Vec::with_capacity(built_bins.len());
    for (name, staged_path) in built_bins {
        let rel = staged_path
            .strip_prefix(out_stage)
            .map_err(|_| format!("staged bin {} outside out_stage", staged_path.display()))?;
        let mut comp_count = 0usize;
        for comp in rel.components() {
            match comp {
                Component::Normal(_) => comp_count += 1,
                _ => {
                    return Err(format!(
                        "staged bin relative path {:?} contains disallowed path component",
                        rel
                    ));
                }
            }
        }
        if comp_count == 0 {
            return Err(format!(
                "staged bin {} resolves to empty relative path",
                staged_path.display()
            ));
        }
        committed.push((name.clone(), bundle_out.join(rel)));
    }
    Ok(committed)
}

fn rollback_committed_bundle(
    bundle_out: &Path,
    expected_dev_ino: (u64, u64),
    entries: &[opifex::content::Entry],
) {
    let Ok(meta) = fs::symlink_metadata(bundle_out) else {
        return;
    };
    if meta.file_type().is_symlink()
        || !meta.file_type().is_dir()
        || (meta.dev(), meta.ino()) != expected_dev_ino
    {
        return;
    }
    // Ensure created subdirectories are owner-writable before unlinking files.
    for e in entries {
        if e.kind == opifex::content::Kind::Dir {
            let p = bundle_out.join(&e.path);
            if let Ok(dm) = fs::symlink_metadata(&p) {
                if !dm.file_type().is_symlink() && dm.file_type().is_dir() {
                    let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
                }
            }
        }
    }
    for top in opifex::content::TOP {
        let p = bundle_out.join(top);
        if let Ok(tm) = fs::symlink_metadata(&p) {
            if !tm.file_type().is_dir() {
                let _ = fs::remove_file(&p);
            }
        }
    }
    // `entries` is topologically ordered (parent dirs precede children), so
    // reverse order unlinks files/links before their enclosing directories.
    for e in entries.iter().rev() {
        let p = bundle_out.join(&e.path);
        let Ok(em) = fs::symlink_metadata(&p) else {
            continue;
        };
        if e.kind == opifex::content::Kind::Dir {
            if !em.file_type().is_symlink() && em.file_type().is_dir() {
                let _ = fs::remove_dir(&p);
            }
        } else if !em.file_type().is_dir() {
            let _ = fs::remove_file(&p);
        }
    }
}

fn commit_staged_bundle(
    out_stage: &Path,
    bundle_out: &Path,
    expected_dev_ino: (u64, u64),
    expected_content: &str,
    expected_manifest: &str,
) -> Result<(), String> {
    let staged_manifest = opifex::content::read_regular_nofollow(
        &out_stage.join(opifex::content::MANIFEST),
        opifex::content::MAX_MANIFEST,
    )?;
    let actual_manifest_digest = format!("sha256:{}", fetch::sha256_hex(&staged_manifest));
    if actual_manifest_digest != expected_manifest {
        return Err(format!(
            "staged atrium.toml digest mismatch before commit (expected {expected_manifest}, got {actual_manifest_digest})"
        ));
    }

    let staged_idx = opifex::content::read_regular_nofollow(
        &out_stage.join(opifex::content::CONTENT_INDEX),
        opifex::content::MAX_INDEX,
    )?;
    let staged_idx_str = std::str::from_utf8(&staged_idx)
        .map_err(|_| "staged content.index is not UTF-8".to_string())?;
    if opifex::content::digest_text(staged_idx_str) != expected_content {
        return Err("staged content.index digest mismatch before commit".into());
    }
    let entries = opifex::content::parse_index(staged_idx_str)?;

    // Re-validate `bundle_out` immediately before writing to close TOCTOU
    // symlink-swap and dirty-directory races across Phase 1/2.
    let cur_dev_ino = validate_empty_bundle_out(bundle_out)?;
    if cur_dev_ino != expected_dev_ino {
        return Err(format!(
            "{}: bundle output directory identity changed before commit (TOCTOU refusal)",
            bundle_out.display()
        ));
    }

    let commit_res = opifex::content::place(out_stage, bundle_out, &entries).and_then(|()| {
        opifex::content::write_top_verified(bundle_out, &staged_manifest, None, Some(&staged_idx))
    });
    if let Err(err) = commit_res {
        rollback_committed_bundle(bundle_out, expected_dev_ino, &entries);
        return Err(err);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_in_workdir_inner(
    recipe: &Recipe,
    stage_opts: StageOpts<'_>,
    backend: &dyn SandboxBackend,
    work_root: &Path,
    bundle_out: &Path,
    audit_opts: AuditOpts,
    check_recipe_license: bool,
) -> Result<FullBuildResult, String> {
    let out_dev_ino = validate_empty_bundle_out(bundle_out)?;

    let stage_root = work_root.join("stage");
    let build_root = work_root.join("build");
    let out_stage = work_root.join("out_stage");
    create_dir_strict(&stage_root, 0o700)?;
    create_dir_strict(&build_root, 0o700)?;
    create_dir_strict(&out_stage, 0o700)?;

    let staged = fetch::stage_inputs(recipe, &stage_root, stage_opts)?;

    let effective_audit = AuditOpts {
        max_output_bytes: audit_opts.max_output_bytes.min(recipe.limits.max_output_bytes),
        ..audit_opts
    };
    let vendor_arg = staged.has_vendor.then_some(staged.vendor_dir.as_path());

    // Fail closed on non-permissive SPDX licenses BEFORE invoking Phase 2
    // compilers/build.rs (Phase 3 repeats the check as defense in depth).
    if effective_audit.enforce_permissive_license {
        if check_recipe_license {
            audit::validate_permissive_spdx(&recipe.package.license)
                .map_err(|e| format!("[package].license {:?}: {e}", recipe.package.license))?;
        }
        if recipe.build.kind == "cargo" {
            let _ = audit::audit_cargo_licenses_in_tree(
                &staged.src_dir,
                &staged.crate_dir,
                vendor_arg,
                true,
            )?;
        }
    }

    // Run Phase 2 and Phase 3 inside a private staging directory so any build
    // or audit refusal leaves `bundle_out` completely empty.
    let built = backend.build_bundle(recipe, &staged, &build_root, &out_stage)?;
    let audit_res = audit::audit_and_pack_in_tree(
        recipe,
        &out_stage,
        &staged.src_dir,
        &staged.crate_dir,
        vendor_arg,
        effective_audit,
        check_recipe_license,
    )?;

    // Validate and map built_bins BEFORE touching `bundle_out`.
    let committed_bins = map_staged_bins_for_commit(&built.built_bins, &out_stage, bundle_out)?;

    commit_staged_bundle(
        &out_stage,
        bundle_out,
        out_dev_ino,
        &audit_res.package.content,
        &audit_res.package.manifest,
    )?;

    Ok(FullBuildResult {
        audit: audit_res,
        built_bins: committed_bins,
        lock_sha256: staged.lock_sha256,
        kept_work_dir: None,
    })
}

/// Result of running two independent builds in differently-named directories.
#[derive(Debug, Clone)]
pub struct ReproCheckResult {
    pub package: opifex::sign::Package,
    pub build1: opifex::sign::Package,
    pub build2: opifex::sign::Package,
}

/// Run two independent builds in two fresh temp directories with deliberately
/// different path lengths and assert byte-identical 4-field `opifex::sign::Package`
/// output AND zero leaked build-directory paths inside the compiled binaries.
pub fn repro_check(
    recipe: &Recipe,
    stage_opts: StageOpts<'_>,
    audit_opts: AuditOpts,
) -> Result<ReproCheckResult, String> {
    let dir1 = tempfile::Builder::new()
        .prefix("fab-a-")
        .tempdir()
        .map_err(|e| format!("create repro dir 1: {e}"))?;
    let dir2 = tempfile::Builder::new()
        .prefix("fabrica-independent-repro-check-directory-two-")
        .tempdir()
        .map_err(|e| format!("create repro dir 2: {e}"))?;

    let out1 = dir1.path().join("bundle");
    let out2 = dir2.path().join("bundle");
    create_dir_strict(&out1, 0o755)?;
    create_dir_strict(&out2, 0o755)?;

    let work1 = dir1.path().join("w");
    let work2 = dir2.path().join("workspace_long_path_arm");
    create_dir_strict(&work1, 0o700)?;
    create_dir_strict(&work2, 0o700)?;

    let res1 = build_in_workdir(recipe, stage_opts, &work1, &out1, audit_opts)?;
    let res2 = build_in_workdir(recipe, stage_opts, &work2, &out2, audit_opts)?;

    // Check that neither build's host temp directory leaked into any built binary.
    for (label, work_dir, bins) in [
        ("build1", dir1.path(), &res1.built_bins),
        ("build2", dir2.path(), &res2.built_bins),
    ] {
        if let Some(needle) = work_dir.file_name().and_then(|n| n.to_str()) {
            let needle_bytes = needle.as_bytes();
            for (bin_name, bin_path) in bins {
                let bytes = opifex::content::read_regular_nofollow(
                    bin_path,
                    recipe.limits.max_output_bytes,
                )?;
                if bytes
                    .windows(needle_bytes.len())
                    .any(|w| w == needle_bytes)
                {
                    return Err(format!(
                        "repro-check failed: {label} binary {:?} leaked host build directory {:?}",
                        bin_name, needle
                    ));
                }
            }
        }
    }

    let p1 = res1.audit.package;
    let p2 = res2.audit.package;
    if p1 != p2 {
        // Compute file-level diff for diagnostic clarity.
        let idx1 = opifex::content::read_regular_nofollow(
            &out1.join(opifex::content::CONTENT_INDEX),
            opifex::content::MAX_INDEX,
        )?;
        let idx2 = opifex::content::read_regular_nofollow(
            &out2.join(opifex::content::CONTENT_INDEX),
            opifex::content::MAX_INDEX,
        )?;
        let diffs = crate::rebuild::diff_index_bytes(&idx1, &idx2).unwrap_or_default();
        let diff_lines: Vec<String> = diffs.iter().map(|d| format!("  {d}")).collect();
        return Err(format!(
            "repro-check failed: builds differ!\n  build1: {}\n  build2: {}\n{}",
            p1.line(),
            p2.line(),
            diff_lines.join("\n")
        ));
    }

    Ok(ReproCheckResult {
        package: p1.clone(),
        build1: p1,
        build2: p2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::ValidateOpts;

    fn sample_recipe() -> Recipe {
        let hex40 = "a".repeat(40);
        let hex64 = "b".repeat(64);
        Recipe::from_str(
            &format!(
                r#"
[package]
id = "org.atrium.demo"
kind = "app"
version = "0.1.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://github.com/atrium-os/demo.git"
commit = "{hex40}"
lock_sha256 = "{hex64}"
source_date_epoch = 1700000000

[toolchain]
layers = ["rust@1.91.0"]
arch = "aarch64"

[build]
kind = "cargo"
manifest = "atrium.toml"
bins = ["demo"]
"#
            ),
            ValidateOpts::default(),
        )
        .unwrap()
    }

    #[test]
    fn freebsd_jail_plan_renders_valid_vnet_nullfs_and_rctl() {
        let r = sample_recipe();
        let mut opts = FreeBsdJailOpts::default();
        opts.host_vendor = Some("/var/db/fabrica/stage/r1/vendor".into());
        let plan = FreeBsdJailPlan::from_recipe(&r, &opts).unwrap();

        let conf = plan.render_jail_conf().unwrap();
        assert!(conf.contains("vnet = new;"), "{conf}");
        assert!(conf.contains("allow.raw_sockets = false;"), "{conf}");
        assert!(conf.contains("persist = false;"), "{conf}");
        assert!(conf.contains("exec.clean = true;"), "{conf}");
        assert!(conf.contains("devfs_ruleset = 22;"), "{conf}");
        assert!(!conf.contains("ip4"), "vnet jail must not set ip4: {conf}");
        assert!(!conf.contains("ip6"), "vnet jail must not set ip6: {conf}");

        let fstab = plan.render_fstab().unwrap();
        assert!(fstab.contains("/build/src\tnullfs\tro,nosuid,noexec"), "{fstab}");
        assert!(fstab.contains("/build/vendor\tnullfs\tro,nosuid,noexec"), "{fstab}");
        assert!(
            fstab.contains("/var/lib/atrium/layers/rust@1.91.0\t/var/db/fabrica/jails/r1/atrium/toolchains/rust\tnullfs\tro,nosuid"),
            "{fstab}"
        );
        assert!(fstab.contains("/build/work\tnullfs\trw,nosuid"), "{fstab}");

        let rctl = plan.render_rctl_rules().unwrap();
        assert_eq!(rctl.len(), 4);
        assert!(rctl[0].ends_with(":memoryuse:sigkill=4096M"), "{:?}", rctl[0]);
        assert!(rctl[1].ends_with(":maxproc:deny=256"), "{:?}", rctl[1]);
        assert!(rctl[2].ends_with(":pcpu:deny=400"), "{:?}", rctl[2]);
        assert!(rctl[3].ends_with(":wallclock:sigkill=1800/process"), "{:?}", rctl[3]);

        // RFC 1123 per-label hostname rejection
        assert!(validate_hostname("fabrica.a.-bad.com").is_err());
        assert!(validate_hostname("fabrica.a.bad-.com").is_err());
        // Strict rctl validator rejects tampered /jail scope
        let mut tampered = plan.clone();
        tampered.rctl_rules[3] = format!("jail:{}:wallclock:sigkill=1800", tampered.jail_name);
        assert!(tampered.render_rctl_rules().is_err());
    }

    #[test]
    fn freebsd_jail_plan_refuses_injection_characters() {
        let r = sample_recipe();
        for bad in [
            "/var/db/fabrica/r1\"; exec.prestart = \"/bin/sh",
            "/var/db/fabrica/r1\nexec.prestart = \"/bin/sh\"",
            "/var/db/fabrica/r1;id",
            "/var/db/fabrica/../etc",
            "relative/path",
        ] {
            let mut opts = FreeBsdJailOpts::default();
            opts.jail_root = bad.into();
            assert!(
                FreeBsdJailPlan::from_recipe(&r, &opts).is_err(),
                "expected refusal for jail_root={bad:?}"
            );
        }

        for bad_run in ["a;b", "a\nb", "a\"b", "a b", "../x", "UPPER"] {
            let mut opts = FreeBsdJailOpts::default();
            opts.run_id = bad_run.into();
            assert!(
                FreeBsdJailPlan::from_recipe(&r, &opts).is_err(),
                "expected refusal for run_id={bad_run:?}"
            );
        }
    }

    #[test]
    fn commit_staged_bundle_rolls_back_partial_writes_on_error() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("out_stage");
        let out = tmp.path().join("bundle_out");
        fs::create_dir_all(stage.join("bin")).unwrap();
        fs::create_dir_all(stage.join("share")).unwrap();
        fs::create_dir(&out).unwrap();

        let bin = stage.join("bin/demo");
        fs::write(&bin, b"\x7fELFdemo").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(stage.join("share/data.txt"), b"original-data\n").unwrap();
        fs::write(
            stage.join(opifex::content::MANIFEST),
            "[app]\nid = \"org.atrium.demo\"\nname = \"Demo\"\nversion = \"0.1.0\"\nentry = \"bin/demo\"\n",
        )
        .unwrap();
        opifex::app::pack(&stage, None).unwrap();
        let pkg = opifex::sign::read(&stage).unwrap();

        // Corrupt `share/data.txt` AFTER packing so `opifex::content::place`
        // writes `bin/demo` and `share/` into `out`, then fails midway on hash check.
        fs::write(stage.join("share/data.txt"), b"tampered-data\n").unwrap();

        let dev_ino = validate_empty_bundle_out(&out).unwrap();
        let err = commit_staged_bundle(&stage, &out, dev_ino, &pkg.content, &pkg.manifest)
            .unwrap_err();
        assert!(err.contains("share/data.txt"), "{err}");
        assert!(
            fs::read_dir(&out).unwrap().next().is_none(),
            "partial commit failure must roll back all created entries in bundle_out"
        );
    }

    #[test]
    fn commit_staged_bundle_refuses_toctou_swap_dirty_dir_and_bad_bins() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("out_stage");
        let target = tmp.path().join("real_target");
        fs::create_dir_all(stage.join("bin")).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"untouched").unwrap();

        let bin = stage.join("bin/demo");
        fs::write(&bin, b"\x7fELFdemo").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            stage.join(opifex::content::MANIFEST),
            "[app]\nid = \"org.atrium.demo\"\nname = \"Demo\"\nversion = \"0.1.0\"\nentry = \"bin/demo\"\n",
        )
        .unwrap();
        opifex::app::pack(&stage, None).unwrap();
        let pkg = opifex::sign::read(&stage).unwrap();

        // 1. Symlink bundle_out is refused.
        let sym_out = tmp.path().join("sym_out");
        std::os::unix::fs::symlink(&target, &sym_out).unwrap();
        assert!(validate_empty_bundle_out(&sym_out).is_err());

        // 2. Non-empty bundle_out is refused and existing files stay untouched.
        assert!(validate_empty_bundle_out(&target).is_err());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"untouched");

        // 3. TOCTOU directory replacement (different inode) is refused before write.
        let swap_out = tmp.path().join("swap_out");
        fs::create_dir(&swap_out).unwrap();
        let orig_dev_ino = validate_empty_bundle_out(&swap_out).unwrap();
        // Hold original inode via backup dir so OS assigns a fresh inode to replacement.
        let holder = tmp.path().join("orig_holder");
        fs::rename(&swap_out, &holder).unwrap();
        fs::create_dir(&swap_out).unwrap();
        let err = commit_staged_bundle(&stage, &swap_out, orig_dev_ino, &pkg.content, &pkg.manifest)
            .unwrap_err();
        assert!(err.contains("TOCTOU"), "{err}");
        assert!(fs::read_dir(&swap_out).unwrap().next().is_none());

        // 4. Manifest digest mismatch is refused before touching bundle_out.
        let clean_out = tmp.path().join("clean_out");
        fs::create_dir(&clean_out).unwrap();
        let clean_dev_ino = validate_empty_bundle_out(&clean_out).unwrap();
        let wrong_manifest = format!("sha256:{}", "0".repeat(64));
        let err = commit_staged_bundle(&stage, &clean_out, clean_dev_ino, &pkg.content, &wrong_manifest)
            .unwrap_err();
        assert!(err.contains("atrium.toml digest mismatch"), "{err}");
        assert!(fs::read_dir(&clean_out).unwrap().next().is_none());

        // 5. `map_staged_bins_for_commit` rejects traversal and out-of-stage paths.
        assert!(map_staged_bins_for_commit(
            &[("demo".into(), stage.join("../escape/demo"))],
            &stage,
            &clean_out,
        )
        .is_err());
        assert!(map_staged_bins_for_commit(
            &[("demo".into(), tmp.path().join("outside"))],
            &stage,
            &clean_out,
        )
        .is_err());
        let mapped = map_staged_bins_for_commit(
            &[("demo".into(), stage.join("bin/demo"))],
            &stage,
            &clean_out,
        )
        .unwrap();
        assert_eq!(mapped, vec![("demo".into(), clean_out.join("bin/demo"))]);
    }
}
