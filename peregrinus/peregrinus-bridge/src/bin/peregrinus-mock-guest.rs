//! `peregrinus-mock-guest` — standalone mock guest binary speaking `FEN1` or headless CLI.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use fresco_client::Connection as FrescoConn;
use peregrinus_bridge::{run_cli_bundle, run_mock_gui_bundle, MockCliGuestBackend};
use peregrinus_manifest::{Mode, PeregrinusManifest};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let toml_path = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/peregrinus.toml"));
    let extra_args: Vec<String> = args.into_iter().skip(2).collect();

    let text = match std::fs::read_to_string(&toml_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("peregrinus-mock-guest: read {}: {e}", toml_path.display());
            return ExitCode::FAILURE;
        }
    };
    let manifest = match PeregrinusManifest::parse(&text) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("peregrinus-mock-guest: parse {}: {e}", toml_path.display());
            return ExitCode::FAILURE;
        }
    };
    let bundle_root = toml_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("/"));

    match manifest.mode {
        Mode::Cli => {
            let mut backend = MockCliGuestBackend;
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            match run_cli_bundle(
                &manifest,
                bundle_root,
                &extra_args,
                &mut backend,
                &mut stdout,
                &mut stderr,
            ) {
                Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
                Err(e) => {
                    eprintln!("peregrinus-mock-guest: cli error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Mode::Gui => {
            let conn = match FrescoConn::connect_default() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("peregrinus-mock-guest: connect fresco: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match run_mock_gui_bundle(conn, &manifest, None) {
                Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(0)),
                Err(e) => {
                    eprintln!("peregrinus-mock-guest: gui error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
