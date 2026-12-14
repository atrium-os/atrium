//! `atrium-install-tui` — serial/console Conditor installer client.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs;
use std::io;
use std::path::PathBuf;

use atrium_install_tui::{
    format_disk_list, format_hardware_report, read_secret_from_fd, run_interactive_with_fde,
    run_unattended, InstallerClient, UnattendedPlanFile,
};
use conditor_proto::{FdeMode, FdePlan};

enum Mode {
    Interactive,
    Probe,
    ListDisks,
    Status,
    Unattended(PathBuf),
}

struct Cli {
    socket: PathBuf,
    json: bool,
    mode: Mode,
    fde_mode: Option<FdeMode>,
    fde_suite: Option<u8>,
    fde_passphrase_fd: Option<i32>,
    fde_pin_fd: Option<i32>,
}

fn usage() {
    eprintln!(
        "Usage: atrium-install-tui [OPTIONS]\n\
         \n\
         Options:\n\
         \x20 --socket <PATH>           conditord socket (default: {})\n\
         \x20 --probe                   Probe hardware and print summary\n\
         \x20 --list-disks              List disks and detected OSes\n\
         \x20 --status                  Query conditord daemon status\n\
         \x20 --unattended <plan.json>  Run non-interactive install from JSON plan\n\
         \x20 --fde <mode>              Encryption mode: none | tpm | tpm-pin | passphrase\n\
         \x20 --fde-suite <suite>       Cipher suite: xaes | xchacha (default: xaes)\n\
         \x20 --fde-passphrase-fd <fd>  Inherited fd containing disk passphrase\n\
         \x20 --fde-pin-fd <fd>         Inherited fd containing TPM Boot PIN\n\
         \x20 --json                    Emit JSON output for --probe/--list-disks/--status\n\
         \x20 -h, --help                Show this help",
        conditor_proto::DEFAULT_SOCKET_PATH
    );
}

fn parse_cli() -> Result<Cli, String> {
    let mut socket = PathBuf::from(conditor_proto::DEFAULT_SOCKET_PATH);
    let mut json = false;
    let mut mode = Mode::Interactive;
    let mut fde_mode = None;
    let mut fde_suite = None;
    let mut fde_passphrase_fd = None;
    let mut fde_pin_fd = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                let val = args.next().ok_or("--socket requires a path")?;
                socket = PathBuf::from(val);
            }
            "--probe" => mode = Mode::Probe,
            "--list-disks" => mode = Mode::ListDisks,
            "--status" => mode = Mode::Status,
            "--unattended" => {
                let val = args.next().ok_or("--unattended requires a JSON file path")?;
                mode = Mode::Unattended(PathBuf::from(val));
            }
            "--fde" => {
                let val = args.next().ok_or("--fde requires a mode")?;
                fde_mode = Some(match val.as_str() {
                    "none" => FdeMode::None,
                    "tpm" => FdeMode::TpmUnattended,
                    "tpm-pin" => FdeMode::TpmPin,
                    "passphrase" => FdeMode::Passphrase,
                    other => return Err(format!("unknown --fde mode '{other}'")),
                });
            }
            "--fde-suite" => {
                let val = args.next().ok_or("--fde-suite requires a cipher suite")?;
                fde_suite = Some(match val.as_str() {
                    "xaes" => 1u8,
                    "xchacha" => 2u8,
                    other => return Err(format!("unknown --fde-suite '{other}'")),
                });
            }
            "--fde-passphrase-fd" => {
                let val = args.next().ok_or("--fde-passphrase-fd requires an integer fd")?;
                fde_passphrase_fd = Some(
                    val.parse::<i32>()
                        .map_err(|_| format!("invalid --fde-passphrase-fd '{val}'"))?,
                );
            }
            "--fde-pin-fd" => {
                let val = args.next().ok_or("--fde-pin-fd requires an integer fd")?;
                fde_pin_fd = Some(
                    val.parse::<i32>()
                        .map_err(|_| format!("invalid --fde-pin-fd '{val}'"))?,
                );
            }
            "--json" => json = true,
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Cli {
        socket,
        json,
        mode,
        fde_mode,
        fde_suite,
        fde_passphrase_fd,
        fde_pin_fd,
    })
}

fn build_cli_fde(
    mode: Option<FdeMode>,
    suite: Option<u8>,
    pass_fd: Option<i32>,
    pin_fd: Option<i32>,
) -> Result<Option<FdePlan>, String> {
    let Some(mode) = mode else {
        if suite.is_some() || pass_fd.is_some() || pin_fd.is_some() {
            return Err("--fde-suite/--fde-passphrase-fd/--fde-pin-fd requires --fde".into());
        }
        return Ok(None);
    };
    let passphrase = match pass_fd {
        Some(fd) => Some(read_secret_from_fd(fd, 256)?.to_string()),
        None => None,
    };
    let pin = match pin_fd {
        Some(fd) => Some(read_secret_from_fd(fd, 64)?.to_string()),
        None => None,
    };
    Ok(Some(FdePlan {
        mode,
        enc_suite: suite.unwrap_or(1),
        passphrase,
        pin,
        require_root_fde: true,
        enable_data_fde: true,
    }))
}

fn main() {
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("atrium-install-tui: {e}");
            usage();
            std::process::exit(2);
        }
    };

    let mut client = match InstallerClient::connect(&cli.socket) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "atrium-install-tui: failed to connect to {}: {e}",
                cli.socket.display()
            );
            std::process::exit(1);
        }
    };

    let result: Result<(), String> = match cli.mode {
        Mode::Probe => client.probe_hardware().and_then(|hw| {
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&hw).map_err(|e| e.to_string())?
                );
            } else {
                print!("{}", format_hardware_report(&hw));
            }
            Ok(())
        }),
        Mode::ListDisks => client.list_disks().and_then(|list| {
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?
                );
            } else {
                print!("{}", format_disk_list(&list));
            }
            Ok(())
        }),
        Mode::Status => client.get_status().and_then(|st| {
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&st).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "State: {:?} | Stage: {:?} | Progress: {}% | DryRun: {}",
                    st.state, st.current_stage, st.percent, st.dry_run
                );
            }
            Ok(())
        }),
        Mode::Unattended(plan_path) => {
            let cli_fde = build_cli_fde(
                cli.fde_mode,
                cli.fde_suite,
                cli.fde_passphrase_fd,
                cli.fde_pin_fd,
            );
            let text = fs::read_to_string(&plan_path)
                .map_err(|e| format!("read '{}': {e}", plan_path.display()));
            cli_fde.and_then(|fde_override| {
                text.and_then(|t| {
                    let mut spec: UnattendedPlanFile =
                        serde_json::from_str(&t).map_err(|e| format!("parse JSON plan: {e}"))?;
                    if fde_override.is_some() {
                        spec.fde = fde_override;
                    }
                    let mut stdout = io::stdout();
                    run_unattended(&mut client, spec, &mut stdout).map(|_| ())
                })
            })
        }
        Mode::Interactive => build_cli_fde(
            cli.fde_mode,
            cli.fde_suite,
            cli.fde_passphrase_fd,
            cli.fde_pin_fd,
        )
        .and_then(|cli_fde| {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut stdout = io::stdout();
            run_interactive_with_fde(&mut client, &mut reader, &mut stdout, cli_fde)
        }),
    };

    if let Err(e) = result {
        eprintln!("atrium-install-tui: {e}");
        std::process::exit(1);
    }
}
