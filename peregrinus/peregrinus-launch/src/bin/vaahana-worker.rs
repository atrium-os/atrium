//! Minimal native FreeBSD worker stub ELF (`bin/vaahana-worker`) dynamically
//! linked against `libperegrinus.so.1` for §7.5 `[[workers]]` two-process isolation.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::process::ExitCode;

use libc::{c_char, c_int};

extern "C" {
    fn peregrinus_run_worker(
        toml_path: *const c_char,
        argc: c_int,
        argv: *const *const c_char,
    ) -> c_int;
}

fn main() -> ExitCode {
    // SAFETY: `peregrinus_run_worker` obeys the C-ABI `(toml_path, argc, argv)` contract.
    unsafe { peregrinus_launch::run_ffi_entry("vaahana-worker", peregrinus_run_worker) }
}
