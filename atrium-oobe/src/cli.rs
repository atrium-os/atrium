//! Strict CLI argument parser for `atrium-oobe`.
//!
//! Six mutually exclusive modes (`docs/spec/conditor.md` §4.3 & §6.2):
//! - `--gpu-boot-decide [--state PATH]`
//! - `--gpu-trial [--driver NAME] [--state PATH] [--demo]`
//! - `--gpu-trial-arm --driver NAME [--state PATH]`
//! - `--first-boot [--oobe-file PATH] [--demo]`
//! - `--first-boot-cli --oobe-file PATH --passcode-file PATH [--recovery-out PATH] [--demo]`
//! - `--recover-cli --user NAME --recovery-file PATH --new-passcode-file PATH [--demo]`

use std::path::PathBuf;

use ostiarius::gpu_trial::{is_valid_driver_token, DEFAULT_STATE_PATH};

use crate::oobe_config::{is_valid_username, DEFAULT_OOBE_PENDING_PATH};

/// Parsed CLI command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Mode 1: rc-stage GPU boot decision CLI.
    GpuBootDecide {
        state_path: PathBuf,
    },
    /// Mode 2: 15-second trusted GPU trial confirmation sheet.
    GpuTrial {
        driver: Option<String>,
        state_path: PathBuf,
        demo: bool,
    },
    /// Mode 2b: Re-arm a native GPU driver trial latch on disk (`reverted`/`idle` -> `armed`).
    GpuTrialArm {
        driver: String,
        state_path: PathBuf,
    },
    /// Mode 3: First-boot encryption & recovery key OOBE (GUI).
    FirstBoot {
        oobe_file: PathBuf,
        demo: bool,
    },
    /// Mode 4: Headless first-boot encryption & recovery key sealing CLI.
    FirstBootCli {
        oobe_file: PathBuf,
        passcode_file: PathBuf,
        recovery_out: Option<PathBuf>,
        demo: bool,
    },
    /// Mode 5: Headless vault recovery CLI using a 6×5 Crockford recovery code.
    RecoverCli {
        user: String,
        recovery_file: PathBuf,
        new_passcode_file: PathBuf,
        demo: bool,
    },
    /// Print CLI usage and exit 0.
    Help,
}

/// Errors produced by CLI parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    MissingMode,
    ConflictingModes,
    MissingValue(&'static str),
    MissingRequiredFlag(&'static str),
    InvalidDriver(String),
    InvalidUser(String),
    UnknownFlag(String),
    FlagNotAllowedForMode(&'static str),
}

impl core::fmt::Display for CliError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CliError::MissingMode => write!(
                f,
                "expected one mode: --gpu-boot-decide, --gpu-trial, --gpu-trial-arm, --first-boot, --first-boot-cli, or --recover-cli"
            ),
            CliError::ConflictingModes => write!(
                f,
                "only one of --gpu-boot-decide, --gpu-trial, --gpu-trial-arm, --first-boot, --first-boot-cli, or --recover-cli may be specified"
            ),
            CliError::MissingValue(flag) => write!(f, "{flag} requires a value"),
            CliError::MissingRequiredFlag(flag) => {
                write!(f, "{flag} is required for the selected mode")
            }
            CliError::InvalidDriver(drv) => {
                write!(f, "invalid --driver token {drv:?} (must match ^[a-z0-9_]{{1,64}}$)")
            }
            CliError::InvalidUser(user) => {
                write!(f, "invalid --user token {user:?} (must match ^[a-z][a-z0-9_-]{{0,31}}$)")
            }
            CliError::UnknownFlag(flag) => write!(f, "unknown argument: {flag}"),
            CliError::FlagNotAllowedForMode(flag) => {
                write!(f, "{flag} is not valid for the selected mode")
            }
        }
    }
}

impl std::error::Error for CliError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    GpuBootDecide,
    GpuTrial,
    GpuTrialArm,
    FirstBoot,
    FirstBootCli,
    RecoverCli,
}

/// Usage text for `--help`.
pub const USAGE: &str = "\
atrium-oobe — Atrium first-boot OOBE, headless sealing/recovery CLI, GPU trial sheet & rc boot-decide CLI

USAGE:
  atrium-oobe --gpu-boot-decide [--state PATH]
  atrium-oobe --gpu-trial [--driver NAME] [--state PATH] [--demo]
  atrium-oobe --gpu-trial-arm --driver <NAME> [--state PATH]
  atrium-oobe --first-boot [--oobe-file PATH] [--demo]
  atrium-oobe --first-boot-cli --oobe-file PATH --passcode-file PATH [--recovery-out PATH] [--demo]
  atrium-oobe --recover-cli --user NAME --recovery-file PATH --new-passcode-file PATH [--demo]
  atrium-oobe --help

EXIT CODES:
  0  Success (or GPU trial confirmed in --gpu-trial)
  1  Operational / usage error
  2  GPU trial reverted, or invalid/missing --driver in --gpu-trial-arm
";

fn next_non_empty_path<I, S>(iter: &mut I, flag: &'static str) -> Result<PathBuf, CliError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let val = iter.next().ok_or(CliError::MissingValue(flag))?;
    if val.as_ref().is_empty() {
        return Err(CliError::MissingValue(flag));
    }
    Ok(PathBuf::from(val.as_ref()))
}

/// Parse argv slice (excluding argv[0]).
pub fn parse_args<I, S>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut mode: Option<Mode> = None;
    let mut state_path: Option<PathBuf> = None;
    let mut driver: Option<String> = None;
    let mut oobe_file: Option<PathBuf> = None;
    let mut passcode_file: Option<PathBuf> = None;
    let mut recovery_out: Option<PathBuf> = None;
    let mut user: Option<String> = None;
    let mut recovery_file: Option<PathBuf> = None;
    let mut new_passcode_file: Option<PathBuf> = None;
    let mut demo = false;

    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        match arg {
            "-h" | "--help" => return Ok(Command::Help),
            "--gpu-boot-decide" => {
                if mode.replace(Mode::GpuBootDecide).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--gpu-trial" => {
                if mode.replace(Mode::GpuTrial).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--gpu-trial-arm" => {
                if mode.replace(Mode::GpuTrialArm).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--first-boot" => {
                if mode.replace(Mode::FirstBoot).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--first-boot-cli" => {
                if mode.replace(Mode::FirstBootCli).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--recover-cli" => {
                if mode.replace(Mode::RecoverCli).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--state" => {
                state_path = Some(next_non_empty_path(&mut iter, "--state")?);
            }
            "--driver" => {
                let val = iter.next().ok_or(CliError::MissingValue("--driver"))?;
                let tok = val.as_ref();
                if !is_valid_driver_token(tok) {
                    return Err(CliError::InvalidDriver(tok.to_string()));
                }
                driver = Some(tok.to_string());
            }
            "--oobe-file" => {
                oobe_file = Some(next_non_empty_path(&mut iter, "--oobe-file")?);
            }
            "--passcode-file" => {
                passcode_file = Some(next_non_empty_path(&mut iter, "--passcode-file")?);
            }
            "--recovery-out" => {
                recovery_out = Some(next_non_empty_path(&mut iter, "--recovery-out")?);
            }
            "--user" => {
                let val = iter.next().ok_or(CliError::MissingValue("--user"))?;
                let tok = val.as_ref();
                if !is_valid_username(tok) {
                    return Err(CliError::InvalidUser(tok.to_string()));
                }
                user = Some(tok.to_string());
            }
            "--recovery-file" => {
                recovery_file = Some(next_non_empty_path(&mut iter, "--recovery-file")?);
            }
            "--new-passcode-file" => {
                new_passcode_file = Some(next_non_empty_path(&mut iter, "--new-passcode-file")?);
            }
            "--demo" => {
                demo = true;
            }
            other => return Err(CliError::UnknownFlag(other.to_string())),
        }
    }

    match mode {
        None => Err(CliError::MissingMode),
        Some(Mode::GpuBootDecide) => {
            if driver.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--driver"));
            }
            if oobe_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--oobe-file"));
            }
            if passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--passcode-file"));
            }
            if recovery_out.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-out"));
            }
            if user.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--user"));
            }
            if recovery_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-file"));
            }
            if new_passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--new-passcode-file"));
            }
            if demo {
                return Err(CliError::FlagNotAllowedForMode("--demo"));
            }
            Ok(Command::GpuBootDecide {
                state_path: state_path.unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_PATH)),
            })
        }
        Some(Mode::GpuTrial) => {
            if oobe_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--oobe-file"));
            }
            if passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--passcode-file"));
            }
            if recovery_out.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-out"));
            }
            if user.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--user"));
            }
            if recovery_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-file"));
            }
            if new_passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--new-passcode-file"));
            }
            Ok(Command::GpuTrial {
                driver,
                state_path: state_path.unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_PATH)),
                demo,
            })
        }
        Some(Mode::GpuTrialArm) => {
            if oobe_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--oobe-file"));
            }
            if passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--passcode-file"));
            }
            if recovery_out.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-out"));
            }
            if user.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--user"));
            }
            if recovery_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-file"));
            }
            if new_passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--new-passcode-file"));
            }
            if demo {
                return Err(CliError::FlagNotAllowedForMode("--demo"));
            }
            let driver = driver.ok_or(CliError::MissingRequiredFlag("--driver"))?;
            if driver == "none" || !is_valid_driver_token(&driver) {
                return Err(CliError::InvalidDriver(driver));
            }
            Ok(Command::GpuTrialArm {
                driver,
                state_path: state_path.unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_PATH)),
            })
        }
        Some(Mode::FirstBoot) => {
            if state_path.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--state"));
            }
            if driver.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--driver"));
            }
            if passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--passcode-file"));
            }
            if recovery_out.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-out"));
            }
            if user.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--user"));
            }
            if recovery_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-file"));
            }
            if new_passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--new-passcode-file"));
            }
            Ok(Command::FirstBoot {
                oobe_file: oobe_file.unwrap_or_else(|| PathBuf::from(DEFAULT_OOBE_PENDING_PATH)),
                demo,
            })
        }
        Some(Mode::FirstBootCli) => {
            if state_path.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--state"));
            }
            if driver.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--driver"));
            }
            if user.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--user"));
            }
            if recovery_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-file"));
            }
            if new_passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--new-passcode-file"));
            }
            let oobe_file =
                oobe_file.ok_or(CliError::MissingRequiredFlag("--oobe-file"))?;
            let passcode_file =
                passcode_file.ok_or(CliError::MissingRequiredFlag("--passcode-file"))?;
            Ok(Command::FirstBootCli {
                oobe_file,
                passcode_file,
                recovery_out,
                demo,
            })
        }
        Some(Mode::RecoverCli) => {
            if state_path.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--state"));
            }
            if driver.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--driver"));
            }
            if oobe_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--oobe-file"));
            }
            if passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--passcode-file"));
            }
            if recovery_out.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-out"));
            }
            let user = user.ok_or(CliError::MissingRequiredFlag("--user"))?;
            let recovery_file =
                recovery_file.ok_or(CliError::MissingRequiredFlag("--recovery-file"))?;
            let new_passcode_file =
                new_passcode_file.ok_or(CliError::MissingRequiredFlag("--new-passcode-file"))?;
            Ok(Command::RecoverCli {
                user,
                recovery_file,
                new_passcode_file,
                demo,
            })
        }
    }
}
