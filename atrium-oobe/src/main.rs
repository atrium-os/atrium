//! `atrium-oobe` binary entrypoint (`docs/spec/conditor.md` §4.3 & §6.2).
//!
//! Modes:
//! - `--gpu-boot-decide [--state PATH]`
//! - `--gpu-trial [--driver NAME] [--state PATH] [--demo]`
//! - `--first-boot [--oobe-file PATH] [--demo]`

use std::process::ExitCode;

use atrium_oobe::boot_decide::run_gpu_boot_decide;
use atrium_oobe::cli::{parse_args, Command, USAGE};
use atrium_oobe::first_boot::run_first_boot_oobe;
use atrium_oobe::gpu_trial_sheet::{run_gpu_trial_sheet, EXIT_ERROR};

fn main() -> ExitCode {
    let cmd = match parse_args(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("atrium-oobe: {e}\n\n{USAGE}");
            return ExitCode::from(EXIT_ERROR as u8);
        }
    };

    match cmd {
        Command::Help => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Command::GpuBootDecide { state_path } => {
            let (_decision, line) = run_gpu_boot_decide(&state_path);
            println!("{line}");
            ExitCode::SUCCESS
        }
        Command::GpuTrial {
            driver,
            state_path,
            demo,
        } => match run_gpu_trial_sheet(driver.as_deref(), &state_path, demo) {
            Ok(outcome) => ExitCode::from(outcome.exit_code() as u8),
            Err(e) => {
                eprintln!("atrium-oobe --gpu-trial failed: {e}");
                ExitCode::from(EXIT_ERROR as u8)
            }
        },
        Command::FirstBoot { oobe_file, demo } => match run_first_boot_oobe(&oobe_file, demo) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("atrium-oobe --first-boot failed: {e}");
                ExitCode::from(EXIT_ERROR as u8)
            }
        },
    }
}
