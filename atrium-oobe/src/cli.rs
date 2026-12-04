//! Strict CLI argument parser for `atrium-oobe`.
//!
//! Three mutually exclusive modes (`docs/spec/conditor.md` §4.3 & §6.2):
//! - `--gpu-boot-decide [--state PATH]`
//! - `--gpu-trial [--driver NAME] [--state PATH] [--demo]`
//! - `--first-boot [--oobe-file PATH] [--demo]`

use std::path::PathBuf;

use ostiarius::gpu_trial::{is_valid_driver_token, DEFAULT_STATE_PATH};

use crate::oobe_config::DEFAULT_OOBE_PENDING_PATH;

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
    /// Mode 3: First-boot encryption & recovery key OOBE.
    FirstBoot {
        oobe_file: PathBuf,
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
    InvalidDriver(String),
    UnknownFlag(String),
    FlagNotAllowedForMode(&'static str),
}

impl core::fmt::Display for CliError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CliError::MissingMode => write!(
                f,
                "expected one mode: --gpu-boot-decide, --gpu-trial, or --first-boot"
            ),
            CliError::ConflictingModes => write!(
                f,
                "only one of --gpu-boot-decide, --gpu-trial, or --first-boot may be specified"
            ),
            CliError::MissingValue(flag) => write!(f, "{flag} requires a value"),
            CliError::InvalidDriver(drv) => {
                write!(f, "invalid --driver token {drv:?} (must match ^[a-z0-9_]{{1,64}}$)")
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
    FirstBoot,
}

/// Usage text for `--help`.
pub const USAGE: &str = "\
atrium-oobe — Atrium first-boot OOBE, GPU trial sheet & rc boot-decide CLI

USAGE:
  atrium-oobe --gpu-boot-decide [--state PATH]
  atrium-oobe --gpu-trial [--driver NAME] [--state PATH] [--demo]
  atrium-oobe --first-boot [--oobe-file PATH] [--demo]
  atrium-oobe --help

EXIT CODES:
  0  Success (or GPU trial confirmed in --gpu-trial)
  1  Operational / usage error
  2  GPU trial reverted (user clicked Revert, pressed Esc, or 15 s timed out)
";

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
            "--first-boot" => {
                if mode.replace(Mode::FirstBoot).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--state" => {
                let val = iter.next().ok_or(CliError::MissingValue("--state"))?;
                if val.as_ref().is_empty() {
                    return Err(CliError::MissingValue("--state"));
                }
                state_path = Some(PathBuf::from(val.as_ref()));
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
                let val = iter.next().ok_or(CliError::MissingValue("--oobe-file"))?;
                if val.as_ref().is_empty() {
                    return Err(CliError::MissingValue("--oobe-file"));
                }
                oobe_file = Some(PathBuf::from(val.as_ref()));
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
            Ok(Command::GpuTrial {
                driver,
                state_path: state_path.unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_PATH)),
                demo,
            })
        }
        Some(Mode::FirstBoot) => {
            if state_path.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--state"));
            }
            if driver.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--driver"));
            }
            Ok(Command::FirstBoot {
                oobe_file: oobe_file.unwrap_or_else(|| PathBuf::from(DEFAULT_OOBE_PENDING_PATH)),
                demo,
            })
        }
    }
}
