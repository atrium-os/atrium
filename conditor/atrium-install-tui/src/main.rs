//! `atrium-install-tui` — serial/console Conditor installer client.

use std::fs;
use std::io;
use std::path::PathBuf;

use atrium_install_tui::{
    format_disk_list, format_hardware_report, run_interactive, run_unattended, InstallerClient,
    UnattendedPlanFile,
};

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
         \x20 --json                    Emit JSON output for --probe/--list-disks/--status\n\
         \x20 -h, --help                Show this help",
        conditor_proto::DEFAULT_SOCKET_PATH
    );
}

fn parse_cli() -> Result<Cli, String> {
    let mut socket = PathBuf::from(conditor_proto::DEFAULT_SOCKET_PATH);
    let mut json = false;
    let mut mode = Mode::Interactive;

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
            "--json" => json = true,
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Cli { socket, json, mode })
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
            let text = fs::read_to_string(&plan_path)
                .map_err(|e| format!("read '{}': {e}", plan_path.display()));
            text.and_then(|t| {
                let spec: UnattendedPlanFile =
                    serde_json::from_str(&t).map_err(|e| format!("parse JSON plan: {e}"))?;
                let mut stdout = io::stdout();
                run_unattended(&mut client, spec, &mut stdout).map(|_| ())
            })
        }
        Mode::Interactive => {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut stdout = io::stdout();
            run_interactive(&mut client, &mut reader, &mut stdout)
        }
    };

    if let Err(e) = result {
        eprintln!("atrium-install-tui: {e}");
        std::process::exit(1);
    }
}
