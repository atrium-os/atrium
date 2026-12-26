//! Entry program of the Peregrinus raw-system-call gate bundle.
//!
//! Replaces itself with `bin/vaahana-x86 win/winrawsys.exe`, with
//! `VAAHANA_SYSCALL_TRAP=require` as a launcher in Atrium sets it: the
//! runtime must seal its allow table or refuse to start.
//!
//! Before that it answers one question for the record (peregrinus.md
//! §10.11): can a program the app wrote into its own overlay be run? It
//! copies itself to the app's home and tries to become the copy. The copy
//! prints `note overlay:` and carries on; a refusal prints the error.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn main() {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    if std::env::var_os("PGRAW_FROM_OVERLAY").is_some() {
        println!("note overlay: a program written to the app's own overlay runs (the overlay is not noexec)");
    } else {
        let me = std::env::current_exe().unwrap_or_default();
        let copy = home.join("pgraw-copy");
        let made = fs::copy(&me, &copy).is_ok()
            && fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).is_ok();
        if made {
            let e = Command::new(&copy).env("PGRAW_FROM_OVERLAY", "1").exec();
            println!("note overlay: running a program written to the overlay is refused ({e})");
        } else {
            println!("note overlay: could not write a program to the app's home");
        }
    }
    let bundle = Path::new("/");
    let e = Command::new(bundle.join("bin/vaahana-x86"))
        .arg(bundle.join("win/winrawsys.exe"))
        .env("VAAHANA_SYSCALL_TRAP", "require")
        .env_remove("PGRAW_FROM_OVERLAY")
        .stdin(Stdio::null())
        .exec();
    println!("FAIL exec of the runtime: {e}");
    std::process::exit(1);
}
