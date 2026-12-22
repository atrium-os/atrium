//! `backup`: the backup service from a shell or a persona's console
//! (backup.md §13.13). See `horreum::cli`.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = std::env::var("HORREUM_SOCKET").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| horreum::cli::SOCKET.into());
    match horreum::cli::run(&args, &mut |r| horreum::cli::call(Path::new(&path), r)) {
        Ok(out) => {
            print!("{out}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("backup: {e}");
            ExitCode::FAILURE
        }
    }
}
