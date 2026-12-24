//! `atrium-oobe` binary entrypoint (`docs/spec/conditor.md` §4.3 & §6.2).
//!
//! Modes:
//! - `--gpu-boot-decide [--state PATH]`
//! - `--gpu-trial [--driver NAME] [--state PATH] [--demo]`
//! - `--gpu-trial-arm --driver NAME [--state PATH]`
//! - `--first-boot [--oobe-file PATH] [--demo]`
//! - `--first-boot-cli --oobe-file PATH --passcode-file PATH [--recovery-out PATH] [--demo]`
//! - `--recover-cli --user NAME --recovery-file PATH --new-passcode-file PATH [--demo]`
//! - `--provision-account [--oobe-file PATH] [--policy-dir PATH] [--home-base PATH] [--handoff-dir PATH] [--handoff-user NAME] [--no-handoff]`

#![deny(clippy::undocumented_unsafe_blocks)]

use std::process::ExitCode;

use atrium_oobe::boot_decide::run_gpu_boot_decide;
use atrium_oobe::cli::{parse_args, CliError, Command, USAGE};
use atrium_oobe::first_boot::{
    run_first_boot_cli_with, run_first_boot_oobe, run_recover_cli, DemoEnrollmentBackend,
    OstiariusEnrollmentBackend,
};
use atrium_oobe::gpu_trial_sheet::{
    arm_gpu_trial, run_gpu_trial_sheet, GpuTrialArmError, EXIT_ERROR, EXIT_REVERTED,
};
use atrium_oobe::provision::{provision_account, ProvisionConfig, SystemProvisionOps};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_provision = args.iter().any(|a| a == "--provision-account");
    let cmd = match parse_args(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("atrium-oobe: {e}\n\n{USAGE}");
            let code = match e {
                CliError::InvalidDriver(_)
                | CliError::MissingRequiredFlag("--driver")
                | CliError::MissingValue("--driver")
                | CliError::InvalidHandoffUser(_)
                | CliError::ConflictingHandoffFlags
                | CliError::MissingValue(
                    "--policy-dir" | "--home-base" | "--handoff-dir" | "--handoff-user",
                ) => EXIT_REVERTED,
                CliError::MissingValue(_) if is_provision => EXIT_REVERTED,
                _ => EXIT_ERROR,
            };
            return ExitCode::from(code as u8);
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
        Command::GpuTrialArm { driver, state_path } => match arm_gpu_trial(&state_path, &driver) {
            Ok(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Err(GpuTrialArmError::InvalidDriver(msg)) => {
                eprintln!("atrium-oobe --gpu-trial-arm failed: {msg}");
                ExitCode::from(EXIT_REVERTED as u8)
            }
            Err(GpuTrialArmError::Io(msg)) => {
                eprintln!("atrium-oobe --gpu-trial-arm failed: {msg}");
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
        Command::FirstBootCli {
            oobe_file,
            passcode_file,
            recovery_out,
            recovery_in,
            demo,
        } => {
            let res = if demo {
                let backend = DemoEnrollmentBackend::new();
                run_first_boot_cli_with(
                    &oobe_file,
                    &passcode_file,
                    recovery_out.as_deref(),
                    recovery_in.as_deref(),
                    &backend,
                )
            } else {
                let backend = OstiariusEnrollmentBackend::from_env();
                run_first_boot_cli_with(
                    &oobe_file,
                    &passcode_file,
                    recovery_out.as_deref(),
                    recovery_in.as_deref(),
                    &backend,
                )
            };
            match res {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("atrium-oobe --first-boot-cli failed: {e}");
                    ExitCode::from(EXIT_ERROR as u8)
                }
            }
        }
        Command::RestoreBegin { disk, recovery_file, oobe_file } => {
            let link = arcad::client::SetupLink::new(
                std::env::var("ARCA_SETUP_SOCKET").unwrap_or_else(|_| arcad::client::SETUP_SOCKET.into()),
            );
            match atrium_oobe::restore::run_restore_begin_cli(&disk, &recovery_file, &oobe_file, &atrium_oobe::restore::System::default(), &link) {
                Ok(_) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("atrium-oobe --restore-begin failed: {e}");
                    ExitCode::from(EXIT_ERROR as u8)
                }
            }
        }
        Command::RestoreEnd => {
            let link = arcad::client::SetupLink::new(
                std::env::var("ARCA_SETUP_SOCKET").unwrap_or_else(|_| arcad::client::SETUP_SOCKET.into()),
            );
            match link.end() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("atrium-oobe --restore-end failed: {e:?}");
                    ExitCode::from(EXIT_ERROR as u8)
                }
            }
        }
        Command::RecoverCli {
            user,
            recovery_file,
            new_passcode_file,
            demo,
        } => {
            let res = if demo {
                let backend = DemoEnrollmentBackend::new();
                run_recover_cli(&user, &recovery_file, &new_passcode_file, &backend)
            } else {
                let backend = OstiariusEnrollmentBackend::from_env();
                run_recover_cli(&user, &recovery_file, &new_passcode_file, &backend)
            };
            match res {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("atrium-oobe --recover-cli failed: {e}");
                    ExitCode::from(EXIT_ERROR as u8)
                }
            }
        }
        Command::ProvisionAccount {
            oobe_file,
            policy_dir,
            home_base,
            handoff_dir,
            handoff_user,
        } => {
            let cfg = ProvisionConfig {
                oobe_file,
                policy_dir,
                home_base,
                handoff_dir,
                handoff_user,
            };
            match provision_account(&cfg, &SystemProvisionOps) {
                Ok(outcome) => {
                    println!("{}", outcome.format_summary());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("atrium-oobe --provision-account failed: {e}");
                    ExitCode::from(e.exit_code() as u8)
                }
            }
        }
    }
}
