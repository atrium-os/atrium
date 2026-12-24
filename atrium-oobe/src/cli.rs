//! Strict CLI argument parser for `atrium-oobe`.
//!
//! Seven mutually exclusive modes (`docs/spec/conditor.md` §4.3 & §6.2):
//! - `--gpu-boot-decide [--state PATH]`
//! - `--gpu-trial [--driver NAME] [--state PATH] [--demo]`
//! - `--gpu-trial-arm --driver NAME [--state PATH]`
//! - `--first-boot [--oobe-file PATH] [--demo]`
//! - `--first-boot-cli --oobe-file PATH --passcode-file PATH [--recovery-out PATH] [--demo]`
//! - `--recover-cli --user NAME --recovery-file PATH --new-passcode-file PATH [--demo]`
//! - `--restore-begin --disk DEV --recovery-file PATH [--oobe-file PATH]`
//! - `--restore-end`
//! - `--first-boot-cli` takes `--recovery-file PATH` too: seal with that
//!   existing recovery key (a restore) instead of a new one.
//! - `--provision-account [--oobe-file PATH] [--policy-dir PATH] [--home-base PATH] [--handoff-dir PATH] [--handoff-user NAME] [--no-handoff]`

use std::path::PathBuf;

use ostiarius::gpu_trial::{is_valid_driver_token, DEFAULT_STATE_PATH};

use crate::oobe_config::{is_valid_username, DEFAULT_OOBE_PENDING_PATH};
use crate::provision::{
    is_valid_handoff_user, resolve_default_oobe_pending_path, DEFAULT_HANDOFF_DIR,
    DEFAULT_HANDOFF_USER, DEFAULT_HOME_BASE, DEFAULT_POLICY_DIR,
};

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
        /// A restore (backup.md §15.7): seal with this recovery key.
        recovery_in: Option<PathBuf>,
        demo: bool,
    },
    /// Mode 7: setup's half of a restore from a backup disk (root).
    RestoreBegin {
        disk: PathBuf,
        recovery_file: PathBuf,
        oobe_file: PathBuf,
    },
    /// Mode 7b: end a begun restore (arcad zeroes what it holds).
    RestoreEnd,
    /// Mode 5: Headless vault recovery CLI using a 6×5 Crockford recovery code.
    RecoverCli {
        user: String,
        recovery_file: PathBuf,
        new_passcode_file: PathBuf,
        demo: bool,
    },
    /// Mode 6: Headless first-boot Unix account, persona, policy & scratch provisioning CLI.
    ProvisionAccount {
        oobe_file: PathBuf,
        policy_dir: PathBuf,
        home_base: PathBuf,
        handoff_dir: Option<PathBuf>,
        handoff_user: Option<String>,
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
    InvalidHandoffUser(String),
    ConflictingHandoffFlags,
    UnknownFlag(String),
    FlagNotAllowedForMode(&'static str),
}

impl core::fmt::Display for CliError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CliError::MissingMode => write!(
                f,
                "expected one mode: --gpu-boot-decide, --gpu-trial, --gpu-trial-arm, --first-boot, --first-boot-cli, --recover-cli, or --provision-account"
            ),
            CliError::ConflictingModes => write!(
                f,
                "only one of --gpu-boot-decide, --gpu-trial, --gpu-trial-arm, --first-boot, --first-boot-cli, --recover-cli, or --provision-account may be specified"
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
            CliError::InvalidHandoffUser(user) => {
                write!(
                    f,
                    "invalid --handoff-user token {user:?} (must match ^[a-z_][a-z0-9_-]{{0,31}}$ and not be root)"
                )
            }
            CliError::ConflictingHandoffFlags => {
                write!(f, "--no-handoff cannot be combined with --handoff-dir or --handoff-user")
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
    ProvisionAccount,
    RestoreBegin,
    RestoreEnd,
}

/// Usage text for `--help`.
pub const USAGE: &str = "\
atrium-oobe — Atrium first-boot OOBE, headless sealing/recovery/provisioning CLI, GPU trial sheet & rc boot-decide CLI

USAGE:
  atrium-oobe --gpu-boot-decide [--state PATH]
  atrium-oobe --gpu-trial [--driver NAME] [--state PATH] [--demo]
  atrium-oobe --gpu-trial-arm --driver <NAME> [--state PATH]
  atrium-oobe --first-boot [--oobe-file PATH] [--demo]
  atrium-oobe --first-boot-cli --oobe-file PATH --passcode-file PATH [--recovery-out PATH | --recovery-file PATH] [--demo]
  atrium-oobe --recover-cli --user NAME --recovery-file PATH --new-passcode-file PATH [--demo]
  atrium-oobe --restore-begin --disk DEV --recovery-file PATH [--oobe-file PATH]
  atrium-oobe --restore-end
  atrium-oobe --provision-account [--oobe-file PATH] [--policy-dir PATH] [--home-base PATH] [--handoff-dir PATH] [--handoff-user NAME] [--no-handoff]
  atrium-oobe --help

EXIT CODES:
  0  Success (or GPU trial confirmed in --gpu-trial)
  1  Operational / usage error
  2  GPU trial reverted, invalid/missing --driver in --gpu-trial-arm, or config/validation error in --provision-account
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

fn reject_provision_flags(
    policy_dir: &Option<PathBuf>,
    home_base: &Option<PathBuf>,
    handoff_dir: &Option<PathBuf>,
    handoff_user: &Option<String>,
    no_handoff: bool,
) -> Result<(), CliError> {
    if policy_dir.is_some() {
        return Err(CliError::FlagNotAllowedForMode("--policy-dir"));
    }
    if home_base.is_some() {
        return Err(CliError::FlagNotAllowedForMode("--home-base"));
    }
    if handoff_dir.is_some() {
        return Err(CliError::FlagNotAllowedForMode("--handoff-dir"));
    }
    if handoff_user.is_some() {
        return Err(CliError::FlagNotAllowedForMode("--handoff-user"));
    }
    if no_handoff {
        return Err(CliError::FlagNotAllowedForMode("--no-handoff"));
    }
    Ok(())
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
    let mut policy_dir: Option<PathBuf> = None;
    let mut home_base: Option<PathBuf> = None;
    let mut handoff_dir: Option<PathBuf> = None;
    let mut handoff_user: Option<String> = None;
    let mut no_handoff = false;
    let mut demo = false;
    let mut disk: Option<PathBuf> = None;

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
            "--provision-account" => {
                if mode.replace(Mode::ProvisionAccount).is_some() {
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
            "--policy-dir" => {
                policy_dir = Some(next_non_empty_path(&mut iter, "--policy-dir")?);
            }
            "--home-base" => {
                home_base = Some(next_non_empty_path(&mut iter, "--home-base")?);
            }
            "--handoff-dir" => {
                handoff_dir = Some(next_non_empty_path(&mut iter, "--handoff-dir")?);
            }
            "--handoff-user" => {
                let val = iter.next().ok_or(CliError::MissingValue("--handoff-user"))?;
                let tok = val.as_ref();
                if tok.is_empty() {
                    return Err(CliError::MissingValue("--handoff-user"));
                }
                if !is_valid_handoff_user(tok) {
                    return Err(CliError::InvalidHandoffUser(tok.to_string()));
                }
                handoff_user = Some(tok.to_string());
            }
            "--no-handoff" => {
                no_handoff = true;
            }
            "--demo" => {
                demo = true;
            }
            "--restore-begin" => {
                if mode.replace(Mode::RestoreBegin).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--restore-end" => {
                if mode.replace(Mode::RestoreEnd).is_some() {
                    return Err(CliError::ConflictingModes);
                }
            }
            "--disk" => {
                disk = Some(next_non_empty_path(&mut iter, "--disk")?);
            }
            other => return Err(CliError::UnknownFlag(other.to_string())),
        }
    }

    if disk.is_some() && mode != Some(Mode::RestoreBegin) {
        return Err(CliError::FlagNotAllowedForMode("--disk"));
    }
    if matches!(mode, Some(Mode::RestoreBegin | Mode::RestoreEnd)) {
        let none = state_path.is_none() && driver.is_none() && passcode_file.is_none() && recovery_out.is_none()
            && user.is_none() && new_passcode_file.is_none() && !demo;
        if !none {
            return Err(CliError::FlagNotAllowedForMode("--restore-begin/--restore-end"));
        }
        reject_provision_flags(&policy_dir, &home_base, &handoff_dir, &handoff_user, no_handoff)?;
        if mode == Some(Mode::RestoreEnd) {
            if disk.is_some() || recovery_file.is_some() || oobe_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--restore-end"));
            }
            return Ok(Command::RestoreEnd);
        }
        return Ok(Command::RestoreBegin {
            disk: disk.ok_or(CliError::MissingRequiredFlag("--disk"))?,
            recovery_file: recovery_file.ok_or(CliError::MissingRequiredFlag("--recovery-file"))?,
            oobe_file: oobe_file.unwrap_or_else(resolve_default_oobe_pending_path),
        });
    }

    match mode {
        None => Err(CliError::MissingMode),
        Some(Mode::RestoreBegin | Mode::RestoreEnd) => unreachable!("answered above"),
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
            reject_provision_flags(&policy_dir, &home_base, &handoff_dir, &handoff_user, no_handoff)?;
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
            reject_provision_flags(&policy_dir, &home_base, &handoff_dir, &handoff_user, no_handoff)?;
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
            reject_provision_flags(&policy_dir, &home_base, &handoff_dir, &handoff_user, no_handoff)?;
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
            reject_provision_flags(&policy_dir, &home_base, &handoff_dir, &handoff_user, no_handoff)?;
            let oobe_file = match oobe_file {
                Some(p) => p,
                None if demo => PathBuf::from(DEFAULT_OOBE_PENDING_PATH),
                None => resolve_default_oobe_pending_path(),
            };
            Ok(Command::FirstBoot { oobe_file, demo })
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
            if recovery_file.is_some() && recovery_out.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--recovery-out"));
            }
            if new_passcode_file.is_some() {
                return Err(CliError::FlagNotAllowedForMode("--new-passcode-file"));
            }
            reject_provision_flags(&policy_dir, &home_base, &handoff_dir, &handoff_user, no_handoff)?;
            let oobe_file =
                oobe_file.ok_or(CliError::MissingRequiredFlag("--oobe-file"))?;
            let passcode_file =
                passcode_file.ok_or(CliError::MissingRequiredFlag("--passcode-file"))?;
            Ok(Command::FirstBootCli {
                oobe_file,
                passcode_file,
                recovery_out,
                recovery_in: recovery_file,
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
            reject_provision_flags(&policy_dir, &home_base, &handoff_dir, &handoff_user, no_handoff)?;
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
        Some(Mode::ProvisionAccount) => {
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
            if demo {
                return Err(CliError::FlagNotAllowedForMode("--demo"));
            }
            if no_handoff && (handoff_dir.is_some() || handoff_user.is_some()) {
                return Err(CliError::ConflictingHandoffFlags);
            }
            let (handoff_dir, handoff_user) = if no_handoff {
                (None, None)
            } else {
                (
                    Some(handoff_dir.unwrap_or_else(|| PathBuf::from(DEFAULT_HANDOFF_DIR))),
                    Some(handoff_user.unwrap_or_else(|| DEFAULT_HANDOFF_USER.to_string())),
                )
            };
            Ok(Command::ProvisionAccount {
                oobe_file: oobe_file.unwrap_or_else(|| PathBuf::from(DEFAULT_OOBE_PENDING_PATH)),
                policy_dir: policy_dir.unwrap_or_else(|| PathBuf::from(DEFAULT_POLICY_DIR)),
                home_base: home_base.unwrap_or_else(|| PathBuf::from(DEFAULT_HOME_BASE)),
                handoff_dir,
                handoff_user,
            })
        }
    }
}
