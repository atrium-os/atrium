//! contacts: the `contacts` command, in Contacts' own console (src/cli.rs).

use std::io::IsTerminal;
use std::path::Path;

use atrium_contacts::{cli, SOCKET};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let tty = std::io::stdout().is_terminal();
    let mut ask = |r: &album::wire::Request| album::wire::call(Path::new(SOCKET), r);
    let done = cli::run(&args, &mut ask, &mut std::io::stdout().lock(), tty);
    if !done.said.is_empty() {
        eprintln!("contacts: {}", atrium_chrome::visible(done.said.trim_end()));
    }
    std::process::exit(done.status);
}
