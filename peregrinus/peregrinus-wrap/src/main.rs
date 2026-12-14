//! `peregrinus-wrap` CLI — wrap downloaded PE32+, ELF64, or `.zip` artifacts
//! inside a Capsicum-confined child inspector and pack a locally signed `.insula` bundle.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::process::ExitCode;

use peregrinus_manifest::{IsolationMode, Mode};
use peregrinus_pack::DEFAULT_RUNTIME_ABI;
use peregrinus_wrap::{wrap_artifact, WrapOptions};

fn usage() {
    eprintln!(
        "Usage:\n  \
         peregrinus-wrap <input> --launch <bin/launch> --out <dir> \
         [--id <app.id>] [--name <Name>] [--version 0.1.0] [--mode gui|cli] \
         [--isolation in-process|worker] [--worker <bin/vaahana-worker>] \
         [--abi peregrinus-1] [--archive <out.insula>] [--key-dir <dir>] \
         [--inspector <peregrinus-wrap-inspect>]"
    );
}

fn run(args: &[String]) -> Result<(), String> {
    let mut input_path: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut archive_out: Option<PathBuf> = None;
    let mut launch_bin: Option<PathBuf> = None;
    let mut worker_bin: Option<PathBuf> = None;
    let mut isolation = IsolationMode::InProcess;
    let mut app_id: Option<String> = None;
    let mut app_name: Option<String> = None;
    let mut app_version = "0.1.0".to_owned();
    let mut mode: Option<Mode> = None;
    let mut runtime_abi = DEFAULT_RUNTIME_ABI.to_owned();
    let mut key_dir: Option<PathBuf> = None;
    let mut inspector_bin: Option<PathBuf> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                usage();
                return Ok(());
            }
            "--input" => {
                let v = it.next().ok_or("--input requires a path")?;
                input_path = Some(PathBuf::from(v));
            }
            "--out" => {
                let v = it.next().ok_or("--out requires a path")?;
                out_dir = Some(PathBuf::from(v));
            }
            "--archive" => {
                let v = it.next().ok_or("--archive requires a path")?;
                archive_out = Some(PathBuf::from(v));
            }
            "--launch" => {
                let v = it.next().ok_or("--launch requires a path")?;
                launch_bin = Some(PathBuf::from(v));
            }
            "--worker" => {
                let v = it.next().ok_or("--worker requires a path")?;
                worker_bin = Some(PathBuf::from(v));
            }
            "--isolation" => {
                let v = it.next().ok_or("--isolation requires a value")?;
                isolation = match v.as_str() {
                    "in-process" => IsolationMode::InProcess,
                    "worker" => IsolationMode::Worker,
                    other => return Err(format!("invalid --isolation {other:?}")),
                };
            }
            "--id" => {
                app_id = Some(it.next().ok_or("--id requires a value")?.clone());
            }
            "--name" => {
                app_name = Some(it.next().ok_or("--name requires a value")?.clone());
            }
            "--version" => {
                app_version = it.next().ok_or("--version requires a value")?.clone();
            }
            "--mode" => {
                let v = it.next().ok_or("--mode requires a value")?;
                mode = Some(match v.as_str() {
                    "gui" => Mode::Gui,
                    "cli" => Mode::Cli,
                    other => return Err(format!("invalid --mode {other:?}")),
                });
            }
            "--abi" => {
                runtime_abi = it.next().ok_or("--abi requires a value")?.clone();
            }
            "--key-dir" => {
                let v = it.next().ok_or("--key-dir requires a path")?;
                key_dir = Some(PathBuf::from(v));
            }
            "--inspector" => {
                let v = it.next().ok_or("--inspector requires a path")?;
                inspector_bin = Some(PathBuf::from(v));
            }
            other if !other.starts_with('-') && input_path.is_none() => {
                input_path = Some(PathBuf::from(other));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }

    let opts = WrapOptions {
        input_path: input_path.ok_or("input file path is required")?,
        out_dir: out_dir.ok_or("--out <dir> is required")?,
        archive_out,
        launch_bin: launch_bin.ok_or("--launch <bin/launch> is required")?,
        worker_bin,
        isolation,
        app_id,
        app_name,
        app_version,
        mode,
        runtime_abi,
        key_dir,
        inspector_bin,
    };

    let res = wrap_artifact(&opts).map_err(|e| e.to_string())?;
    println!(
        "peregrinus-wrap: {} ({:?}, {:?}, entry=guest/{}, cap_entered={})",
        res.app_id,
        res.report.target,
        opts.mode.unwrap_or(res.report.detected_mode),
        res.report.entrypoint,
        res.report.cap_entered
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args[1..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("peregrinus-wrap: {e}");
            ExitCode::FAILURE
        }
    }
}
