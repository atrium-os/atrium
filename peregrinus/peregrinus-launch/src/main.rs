//! Minimal native stub ELF (`bin/launch`) dynamically linked against `libperegrinus.so.1`.

use std::ffi::{CStr, CString};
use std::process::ExitCode;

use libc::{c_char, c_int};

const DEFAULT_TOML: &CStr = c"/peregrinus.toml";

extern "C" {
    fn peregrinus_run_bundle(
        toml_path: *const c_char,
        argc: c_int,
        argv: *const *const c_char,
    ) -> c_int;
}

fn main() -> ExitCode {
    let mut c_args: Vec<CString> = Vec::new();
    for arg in std::env::args_os() {
        let Some(s) = arg.to_str() else {
            eprintln!("launch: non-UTF-8 argument rejected");
            return ExitCode::from(2);
        };
        match CString::new(s) {
            Ok(cs) => c_args.push(cs),
            Err(_) => {
                eprintln!("launch: NUL byte in argument rejected");
                return ExitCode::from(2);
            }
        }
    }

    let ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    let argc = match c_int::try_from(ptrs.len()) {
        Ok(n) => n,
        Err(_) => {
            eprintln!("launch: argument count overflows c_int");
            return ExitCode::from(2);
        }
    };
    let argv_ptr = if ptrs.is_empty() {
        std::ptr::null()
    } else {
        ptrs.as_ptr()
    };

    // SAFETY:
    // - `DEFAULT_TOML.as_ptr()` is a static, NUL-terminated UTF-8 string (`"/peregrinus.toml"`).
    // - `ptrs` holds `argc` valid pointers into `c_args`, which stay alive and unmutated
    //   for the entire synchronous `peregrinus_run_bundle` call.
    let rc = unsafe { peregrinus_run_bundle(DEFAULT_TOML.as_ptr(), argc, argv_ptr) };
    ExitCode::from(u8::try_from(rc.clamp(0, 255)).unwrap_or(1))
}
