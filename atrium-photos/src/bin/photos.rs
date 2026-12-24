//! photos: the `photos` command, in Photos' own console (src/cli.rs).

use std::path::PathBuf;

use atrium_photos::cli;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        eprintln!("photos: no HOME: this runs in Photos' console");
        std::process::exit(1);
    };
    let data = PathBuf::from(home).join(".local/share/atrium-photos");
    let done = cli::run(&args, &data, &mut std::io::stdout().lock());
    if !done.said.is_empty() {
        eprintln!("photos: {}", done.said.trim_end());
    }
    std::process::exit(done.status);
}
