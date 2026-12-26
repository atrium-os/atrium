//! `bin/launch` with the runtime linked in (see Cargo.toml for why). Same contract as
//! `peregrinus-launch`: run the bundle described by `/peregrinus.toml` with this process's
//! arguments and exit with the guest's code.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CString;
use std::process::ExitCode;

/// As `peregrinus_launch::MAX_ARGS` and `MAX_ARG_BYTES`.
const MAX_ARGS: usize = 4096;
const MAX_ARG_BYTES: usize = 32 * 1024;

fn main() -> ExitCode {
    // The engine must trap the program's own system calls or not run it (peregrinus.md §10.11).
    // Set before any thread exists.
    std::env::set_var("VAAHANA_SYSCALL_TRAP", "require");
    let mut args = Vec::new();
    for a in std::env::args_os().skip(1) {
        let bytes = a.into_encoded_bytes();
        if args.len() >= MAX_ARGS || bytes.len() > MAX_ARG_BYTES {
            eprintln!("launch: too many arguments or one too long");
            return ExitCode::from(1);
        }
        match CString::new(bytes) {
            Ok(c) => args.push(c),
            Err(_) => { eprintln!("launch: an argument holds a NUL"); return ExitCode::from(1); }
        }
    }
    let ptrs: Vec<*const libc::c_char> = args.iter().map(|c| c.as_ptr()).collect();
    let Ok(argc) = libc::c_int::try_from(ptrs.len()) else { return ExitCode::from(1) };
    let rc = peregrinus::peregrinus_run_bundle(c"/peregrinus.toml".as_ptr(), argc, ptrs.as_ptr());
    ExitCode::from(if rc < 0 { 1 } else { u8::try_from(rc).unwrap_or(255) })
}
