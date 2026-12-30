//! `atrium-install` binary entry point: CLI flags, `conditord` IPC or `--demo`
//! mock backend, and Pergola `Window` + `App::new_with_flag` + `win.step_with` loop.

#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use atrium_install::{
    HostAction, InstallerBackend, IpcBackend, MockBackend, WizardState, WizardStep, WizardView,
};
use conditor_proto::DEFAULT_SOCKET_PATH;
use fresco_protocol::{AppearancePayload, APPEARANCE_DARK, APPEARANCE_LIGHT};
use pergola::app::App;
use pergola::input::translate;
use pergola::theme::{Mode, Semantic};
use pergola::window::{SizeSpec, StepResult, Window, WindowDesc};

/// Parsed CLI options for `atrium-install`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    socket: PathBuf,
    demo: bool,
    bios_demo: bool,
    initial_step: Option<WizardStep>,
    try_live_mode: bool,
    installer_only: bool,
    show_help: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            socket: PathBuf::from(DEFAULT_SOCKET_PATH),
            demo: false,
            bios_demo: false,
            initial_step: None,
            try_live_mode: false,
            installer_only: false,
            show_help: false,
        }
    }
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut cfg = CliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                cfg.show_help = true;
                return Ok(cfg);
            }
            "--demo" => {
                cfg.demo = true;
            }
            "--bios" => {
                cfg.bios_demo = true;
            }
            "--try-live-mode" => {
                cfg.try_live_mode = true;
            }
            "--installer-only" => {
                cfg.installer_only = true;
            }
            "--socket" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--socket requires a path argument".into());
                };
                if val.is_empty() {
                    return Err("--socket path must not be empty".into());
                }
                cfg.socket = PathBuf::from(val);
            }
            "--step" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--step requires a step number (1..7)".into());
                };
                let n: usize = val
                    .parse()
                    .map_err(|_| format!("invalid --step value '{val}' (expected 1..7)"))?;
                let Some(step) = WizardStep::from_one_based(n) else {
                    return Err(format!("--step must be in 1..=7, got {n}"));
                };
                cfg.initial_step = Some(step);
            }
            other => {
                return Err(format!("unknown argument: '{other}' (see --help)"));
            }
        }
        i += 1;
    }
    Ok(cfg)
}

fn print_usage() {
    eprintln!(
        "Usage: atrium-install [OPTIONS]\n\
         \n\
         Options:\n\
           --socket <PATH>   Path to conditord Unix socket (default: {DEFAULT_SOCKET_PATH})\n\
           --demo            Run with realistic in-process mock hardware, disks, and install stream\n\
           --bios            Use Legacy BIOS mock fixture (with --demo)\n\
           --step <1..7>     Start directly on wizard step 1..7 (demo/visual verification)\n\
           --try-live-mode   Floating 1024x700 window for Forum live session (hides Theme toggle)\n\
           --installer-only  Nothing runs behind the installer: offer no way out of it but a restart\n\
           -h, --help        Show this help message"
    );
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&raw_args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("atrium-install: {e}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };
    if args.show_help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let backend: Arc<dyn InstallerBackend> = if args.demo {
        if args.bios_demo {
            Arc::new(MockBackend::demo_bios())
        } else {
            Arc::new(MockBackend::demo_uefi())
        }
    } else {
        match IpcBackend::connect(&args.socket) {
            Ok(ipc) => Arc::new(ipc),
            Err(e) => {
                eprintln!(
                    "atrium-install: failed to connect to conditord at {}: {e}",
                    args.socket.display()
                );
                return ExitCode::FAILURE;
            }
        }
    };

    let dirty = Arc::new(AtomicBool::new(true));
    let state = WizardState::new(backend, dirty.clone(), args.try_live_mode);
    state.installer_only.set(args.installer_only);
    if let Some(step) = args.initial_step {
        state.jump_to_demo_step(step);
    }

    let size_spec = if args.try_live_mode {
        SizeSpec::Fixed(1024, 700)
    } else {
        SizeSpec::FullScreen
    };
    let desc = WindowDesc::new("Install Atrium", size_spec);
    // On the stick everything starts at once: frescod answers before what starts
    // its renderers does, and drops who asks until then.
    let give_up = Instant::now() + Duration::from_secs(90);
    let opened = loop {
        match Window::open(&desc) {
            Err(_) if Instant::now() < give_up => std::thread::sleep(Duration::from_millis(500)),
            r => break r,
        }
    };
    let mut win = match opened {
        Ok(w) => w,
        Err(e) => {
            eprintln!("atrium-install: failed to open Fresco window: {e}");
            return ExitCode::FAILURE;
        }
    };

    state.set_viewport(win.width, win.height);
    let view = WizardView::new(state.clone());
    let mut app = App::new_with_flag(view.clone(), dirty);
    let win_id = win.id();

    let mut failed = false;
    loop {
        let view_keys = view.clone();
        match win.step_with(&mut app, Some(Duration::from_millis(50)), |ev| match ev {
            fresco_client::Event::Key { window_id, .. } if *window_id == win_id => {
                translate(ev).is_some_and(|pev| view_keys.handle_global_key(&pev))
            }
            _ => false,
        }) {
            Ok(StepResult::Closed) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("atrium-install: frescod error: {e}");
                failed = true;
                break;
            }
        }

        // Track dynamic Resized events cleanly.
        if state.viewport.get() != (win.width, win.height) {
            state.set_viewport(win.width, win.height);
        }

        // Poll background 6-stage install progress stream.
        let _ = state.poll_install_progress();

        // Dispatch UI host actions.
        let mut should_exit = false;
        for action in state.drain_actions() {
            match action {
                HostAction::ToggleTheme => {
                    let mode = state.theme_mode.get();
                    let next_theme = match mode {
                        Mode::Light => Semantic::LIGHT,
                        Mode::Dark => Semantic::DARK,
                    };
                    app.set_theme(next_theme);
                    let scheme = match mode {
                        Mode::Light => APPEARANCE_LIGHT,
                        Mode::Dark => APPEARANCE_DARK,
                    };
                    let _ = win.connection().wm_set_appearance(AppearancePayload {
                        scheme,
                        high_contrast: false,
                        accent: 0,
                        text_size_milli: 1000,
                    });
                }
                HostAction::TryAtriumLive => {
                    eprintln!("atrium-install: transitioning to Try Atrium Live floating mode");
                }
                HostAction::SwitchToTextMode => {
                    eprintln!("atrium-install: switching to atrium-install-tui text mode");
                    should_exit = true;
                }
                HostAction::RebootRequested { eject_hint } => {
                    eprintln!(
                        "atrium-install: reboot requested via conditord (eject_hint={eject_hint})"
                    );
                }
                HostAction::ContinueLiveSession => {
                    should_exit = true;
                }
                HostAction::DiagnosticsSaved(report) => {
                    eprintln!("{report}");
                }
            }
        }
        if should_exit {
            break;
        }
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parser_handles_all_supported_flags_and_rejects_bad_step() {
        let parsed = parse_args(&[
            "--socket".into(),
            "/tmp/custom.sock".into(),
            "--demo".into(),
            "--step".into(),
            "5".into(),
            "--try-live-mode".into(),
            "--installer-only".into(),
        ])
        .unwrap();
        assert_eq!(parsed.socket, PathBuf::from("/tmp/custom.sock"));
        assert!(parsed.demo);
        assert_eq!(parsed.initial_step, Some(WizardStep::Review));
        assert!(parsed.try_live_mode);
        assert!(parsed.installer_only);

        assert!(parse_args(&["--step".into(), "0".into()]).is_err());
        assert!(parse_args(&["--step".into(), "8".into()]).is_err());
        assert!(parse_args(&["--socket".into()]).is_err());
        assert!(parse_args(&["--unknown".into()]).is_err());
    }
}
