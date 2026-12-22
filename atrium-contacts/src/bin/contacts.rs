//! contacts: the `contacts` command, in Contacts' own console (src/cli.rs).

use std::io::IsTerminal;
use std::path::Path;
use std::time::Duration;

use atrium_contacts::cli::{self, Decoded, Env};
use atrium_contacts::SOCKET;
use atrium_contacts_decode::{Answer, Ask, MAX_ANSWER};

struct Real;

impl Env for Real {
    fn album(&mut self, r: &album::wire::Request) -> Result<album::wire::Reply, String> {
        album::wire::call(Path::new(SOCKET), r)
    }

    fn decode(&mut self, file: std::fs::File) -> Result<Decoded, String> {
        atrium_contacts::decode_with(|| {
            let mut s = atrium_worker::system("contacts", Duration::from_secs(60))
                .map_err(|e| format!("the vCard decoder didn't start: {e}"))?;
            s.set_max_answer(MAX_ANSWER);
            Ok(move |ask: &Ask, f: Option<std::fs::File>| -> Result<Answer, String> {
                s.call(ask, f).map_err(|e| format!("the vCard decoder: {e}"))
            })
        }, file)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let tty = std::io::stdout().is_terminal();
    let done = cli::run(&args, &mut Real, &mut std::io::stdout().lock(), tty);
    if !done.said.is_empty() {
        eprintln!("contacts: {}", atrium_chrome::visible(done.said.trim_end()));
    }
    std::process::exit(done.status);
}
