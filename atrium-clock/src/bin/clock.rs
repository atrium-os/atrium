//! clock: the `clock` command, in Clock's own console (src/cli.rs).

use std::path::PathBuf;

use atrium_clock::cli;
use atrium_clock::file::Folder;
use atrium_clock::ui::device_zone;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        eprintln!("clock: no HOME: this runs in Clock's console");
        std::process::exit(1);
    };
    let folder = match Folder::open(&PathBuf::from(home)) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("clock: {e}");
            std::process::exit(1);
        }
    };
    let done = cli::run(&args, &folder, chrono::Utc::now(), device_zone(), &mut std::io::stdout().lock());
    if !done.said.is_empty() {
        eprintln!("clock: {}", done.said.trim_end());
    }
    std::process::exit(done.status);
}
