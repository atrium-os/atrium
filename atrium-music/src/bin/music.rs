//! music: the `music` command, in Music's own console (src/cli.rs).

use std::path::PathBuf;

use atrium_music::cli;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        eprintln!("music: no HOME: this runs in Music's console");
        std::process::exit(1);
    };
    let data = PathBuf::from(home).join(".local/share/atrium-music");
    let done = cli::run(&args, &data, &mut std::io::stdout().lock());
    if !done.said.is_empty() {
        eprintln!("music: {}", done.said.trim_end());
    }
    std::process::exit(done.status);
}
