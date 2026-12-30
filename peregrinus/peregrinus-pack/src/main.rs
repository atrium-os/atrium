//! `peregrinus-pack` CLI for building `org.atrium.runtime.peregrinus` runtimes
//! and Peregrinus `.insula` app bundles.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::process::ExitCode;

use peregrinus_manifest::{IsolationMode, Mode, Target};
use peregrinus_pack::{
    pack_app_with_args, pack_runtime, AppPackSpec, Extras, RuntimeLink, RuntimePackSpec, DEFAULT_RUNTIME_ABI,
    DEFAULT_RUNTIME_VERSION,
};

fn usage() {
    eprintln!(
        "Usage:\n  \
         peregrinus-pack runtime --lib <libperegrinus.so.1> --out <dir> [--arch aarch64|amd64] [--version 0.1.0] [--abi peregrinus-1] [--archive <out.insula>] [--sign <key.pem>]\n  \
         peregrinus-pack app --id <app.id> --name <Name> --launch <bin/launch> --out <dir> [--version 0.1.0] [--target windows-x86_64|linux-x86_64] [--mode gui|cli] [--isolation in-process|worker] [--worker <bin/vaahana-worker>] [--entrypoint guest/app.exe] [--guest <file-or-dir>] [--guest-image <guest/rootfs.tar>] [--abi peregrinus-1] [--native-lane] [--system-fonts] [--bar-menu] [--arg <entry argument>]... [--network none|loopback|full] [--start-programs <memory limit, MiB>] [--archive <out.insula>] [--sign <key.pem>]"
    );
}

fn read_key(path: Option<String>) -> Result<Option<String>, String> {
    path.map(|p| std::fs::read_to_string(&p).map_err(|e| format!("{p}: {e}")))
        .transpose()
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first() else {
        usage();
        return Err("missing subcommand".into());
    };
    match cmd.as_str() {
        "runtime" => cmd_runtime(&args[1..]),
        "app" => cmd_app(&args[1..]),
        "-h" | "--help" | "help" => {
            usage();
            Ok(())
        }
        other => Err(format!("unknown subcommand {other:?}")),
    }
}

fn cmd_runtime(args: &[String]) -> Result<(), String> {
    let mut lib_path = None;
    let mut out_dir = None;
    let mut arch = "aarch64".to_owned();
    let mut version = DEFAULT_RUNTIME_VERSION.to_owned();
    let mut abi = DEFAULT_RUNTIME_ABI.to_owned();
    let mut archive_out = None;
    let mut sign_path = None;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--lib" => lib_path = it.next().map(PathBuf::from),
            "--out" => out_dir = it.next().map(PathBuf::from),
            "--arch" => arch = it.next().ok_or("--arch requires value")?.clone(),
            "--version" => version = it.next().ok_or("--version requires value")?.clone(),
            "--abi" => abi = it.next().ok_or("--abi requires value")?.clone(),
            "--archive" => archive_out = it.next().map(PathBuf::from),
            "--sign" => sign_path = it.next().cloned(),
            other => return Err(format!("unknown runtime flag {other:?}")),
        }
    }

    let spec = RuntimePackSpec {
        version,
        abi,
        arch,
        lib_path: lib_path.ok_or("--lib <libperegrinus.so.1> is required")?,
        out_dir: out_dir.ok_or("--out <dir> is required")?,
        archive_out,
        signing_key_pem: read_key(sign_path)?,
    };
    let info = pack_runtime(&spec).map_err(|e| e.to_string())?;
    println!(
        "peregrinus-pack: runtime {} {} ({}, {})",
        info.id, info.version, info.arch, info.content
    );
    Ok(())
}

fn cmd_app(args: &[String]) -> Result<(), String> {
    let mut app_id = None;
    let mut app_name = None;
    let mut app_version = "0.1.0".to_owned();
    let mut target = Target::WindowsX86_64;
    let mut mode = Mode::Gui;
    let mut isolation = IsolationMode::InProcess;
    let mut entrypoint = "guest/sample.exe".to_owned();
    let mut launch_bin = None;
    let mut worker_bin = None;
    let mut guest_source = None;
    let mut guest_image = None;
    let mut runtime_abi = DEFAULT_RUNTIME_ABI.to_owned();
    let mut extras = Extras::default();
    let mut entry_args: Vec<String> = Vec::new();
    let mut out_dir = None;
    let mut archive_out = None;
    let mut sign_path = None;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--id" => app_id = it.next().cloned(),
            "--name" => app_name = it.next().cloned(),
            "--version" => app_version = it.next().ok_or("--version requires value")?.clone(),
            "--target" => {
                target = match it.next().ok_or("--target requires value")?.as_str() {
                    "windows-x86_64" => Target::WindowsX86_64,
                    "linux-x86_64" => Target::LinuxX86_64,
                    other => return Err(format!("invalid --target {other:?}")),
                };
            }
            "--mode" => {
                mode = match it.next().ok_or("--mode requires value")?.as_str() {
                    "gui" => Mode::Gui,
                    "cli" => Mode::Cli,
                    other => return Err(format!("invalid --mode {other:?}")),
                };
            }
            "--isolation" => {
                isolation = match it.next().ok_or("--isolation requires value")?.as_str() {
                    "in-process" => IsolationMode::InProcess,
                    "worker" => IsolationMode::Worker,
                    other => return Err(format!("invalid --isolation {other:?}")),
                };
            }
            "--entrypoint" => entrypoint = it.next().ok_or("--entrypoint requires value")?.clone(),
            "--launch" => launch_bin = it.next().map(PathBuf::from),
            "--worker" => worker_bin = it.next().map(PathBuf::from),
            "--guest" => guest_source = it.next().map(PathBuf::from),
            "--guest-image" => guest_image = it.next().cloned(),
            "--abi" => runtime_abi = it.next().ok_or("--abi requires value")?.clone(),
            "--native-lane" => extras.link = RuntimeLink::SharedNative,
            "--system-fonts" => extras.system_fonts = true,
            "--bar-menu" => extras.bar_menu = true,
            "--arg" => entry_args.push(it.next().ok_or("--arg requires a value")?.clone()),
            "--start-programs" => {
                let v = it.next().ok_or("--start-programs requires a memory limit in MiB")?;
                extras.start_programs_mb =
                    Some(v.parse().map_err(|_| format!("--start-programs {v:?}: not a number of MiB"))?);
            }
            "--network" => {
                extras.network = match it.next().map(String::as_str) {
                    Some("none") => peregrinus_pack::Network::None,
                    Some("loopback") => peregrinus_pack::Network::Loopback,
                    Some("full") => peregrinus_pack::Network::Full,
                    other => return Err(format!("--network {other:?}: none, loopback or full").into()),
                }
            }
            "--out" => out_dir = it.next().map(PathBuf::from),
            "--archive" => archive_out = it.next().map(PathBuf::from),
            "--sign" => sign_path = it.next().cloned(),
            other => return Err(format!("unknown app flag {other:?}")),
        }
    }

    let spec = AppPackSpec {
        app_id: app_id.ok_or("--id <app.id> is required")?,
        app_name: app_name.ok_or("--name <Name> is required")?,
        app_version,
        target,
        mode,
        isolation,
        entrypoint,
        launch_bin: launch_bin.ok_or("--launch <bin/launch> is required")?,
        worker_bin,
        guest_source,
        guest_image,
        runtime_abi,
        out_dir: out_dir.ok_or("--out <dir> is required")?,
        archive_out,
        signing_key_pem: read_key(sign_path)?,
    };
    let m = pack_app_with_args(&spec, &extras, &entry_args).map_err(|e| e.to_string())?;
    println!(
        "peregrinus-pack: app {} {}",
        m.app.id,
        m.bundle.and_then(|b| b.content).unwrap_or_default()
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args[1..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("peregrinus-pack: {e}");
            ExitCode::FAILURE
        }
    }
}
