//! notes: the `notes` command, in Notes' own console (src/cli.rs).

use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use atrium_notes::cli;
use atrium_notes::store::Store;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        eprintln!("notes: no HOME: this runs in Notes' console");
        std::process::exit(1);
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut store = match Store::open(&PathBuf::from(home).join("notes"), now) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("notes: {e}");
            std::process::exit(1);
        }
    };
    let tty = std::io::stdout().is_terminal();
    let done = cli::run(&args, &mut store, now, &mut std::io::stdin().lock(), &mut std::io::stdout().lock(), tty);
    if !done.said.is_empty() {
        eprintln!("notes: {}", cli::visible(done.said.trim_end()));
    }
    std::process::exit(done.status);
}
