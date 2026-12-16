//! Shared bounded `argv -> CString` FFI invocation helper for `bin/launch` and
//! `bin/vaahana-worker`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::{CStr, CString};
use std::process::ExitCode;

use libc::{c_char, c_int};

/// Default in-jail path to the Peregrinus guest execution descriptor.
pub const DEFAULT_TOML: &CStr = c"/peregrinus.toml";
/// Maximum number of OS arguments forwarded over the C ABI.
pub const MAX_ARGS: usize = 4096;
/// Maximum byte length of a single OS argument forwarded over the C ABI.
pub const MAX_ARG_BYTES: usize = 32 * 1024;

/// Map an FFI `c_int` return code to a POSIX exit status (`u8`).
///
/// Only `0` maps to success (`0`); any negative FFI error fails closed to `1`,
/// and positive values above `255` saturate to `255`.
pub fn exit_code_from_ffi(rc: c_int) -> u8 {
    if rc < 0 {
        1
    } else if rc > 255 {
        255
    } else {
        rc as u8
    }
}

/// Checked argument-count and byte-length bounds prior to pushing another `CString`.
pub(crate) fn checked_arg_bounds(existing_args: usize, byte_len: usize) -> Result<(), &'static str> {
    if existing_args >= MAX_ARGS {
        return Err("argument count exceeds MAX_ARGS");
    }
    if byte_len > MAX_ARG_BYTES {
        return Err("argument exceeds MAX_ARG_BYTES");
    }
    Ok(())
}

/// Checked `usize -> c_int` conversion enforcing [`MAX_ARGS`].
pub(crate) fn checked_ffi_argc(len: usize) -> Option<c_int> {
    if len > MAX_ARGS {
        return None;
    }
    c_int::try_from(len).ok()
}

/// Owned NUL-terminated argument vector keeping C strings alive across an FFI call.
pub struct CArgv {
    _storage: Vec<CString>,
    ptrs: Vec<*const c_char>,
}

impl CArgv {
    /// Convert an arbitrary iterator of OS arguments into bounded, UTF-8, NUL-free C strings.
    pub fn from_iter<I, S>(label: &str, args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut storage = Vec::new();
        for arg in args {
            if let Err(err) = checked_arg_bounds(storage.len(), 0) {
                let _ = err;
                return Err(format!("{label}: argument count exceeds {MAX_ARGS}"));
            }
            let Some(s) = arg.as_ref().to_str() else {
                return Err(format!("{label}: non-UTF-8 argument rejected"));
            };
            if let Err(err) = checked_arg_bounds(0, s.len()) {
                let _ = err;
                return Err(format!("{label}: argument exceeds {MAX_ARG_BYTES} bytes"));
            }
            let cs =
                CString::new(s).map_err(|_| format!("{label}: NUL byte in argument rejected"))?;
            storage.push(cs);
        }
        let ptrs = storage.iter().map(|s| s.as_ptr()).collect();
        Ok(Self {
            _storage: storage,
            ptrs,
        })
    }

    /// Return `(argc, argv)` pointers valid for the lifetime of `self`.
    pub fn as_ffi(&self) -> Result<(c_int, *const *const c_char), String> {
        let argc = checked_ffi_argc(self.ptrs.len())
            .ok_or_else(|| "argument count overflows c_int".to_owned())?;
        let argv_ptr = if self.ptrs.is_empty() {
            std::ptr::null()
        } else {
            self.ptrs.as_ptr()
        };
        Ok((argc, argv_ptr))
    }
}

/// Convert process `argv` into bounded C strings and invoke `entry(DEFAULT_TOML, argc, argv)`.
///
/// # Safety
///
/// `entry` must accept `(toml_path, argc, argv)` without retaining pointers after returning.
pub unsafe fn run_ffi_entry(
    label: &str,
    entry: unsafe extern "C" fn(*const c_char, c_int, *const *const c_char) -> c_int,
) -> ExitCode {
    let c_argv = match CArgv::from_iter(label, std::env::args_os()) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let (argc, argv_ptr) = match c_argv.as_ffi() {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("{label}: {msg}");
            return ExitCode::from(2);
        }
    };

    // SAFETY:
    // - `DEFAULT_TOML.as_ptr()` is a static NUL-terminated UTF-8 string (`"/peregrinus.toml"`).
    // - `c_argv` owns the backing `CString` allocations and keeps all pointers valid and
    //   unmutated for the entire synchronous `entry` call.
    let rc = unsafe { entry(DEFAULT_TOML.as_ptr(), argc, argv_ptr) };
    ExitCode::from(exit_code_from_ffi(rc))
}

#[cfg(test)]
mod tests {
    use super::{
        checked_arg_bounds, checked_ffi_argc, exit_code_from_ffi, CArgv, MAX_ARGS, MAX_ARG_BYTES,
    };

    #[test]
    fn c_argv_enforces_bounds_and_nul_hygiene() {
        let ok = CArgv::from_iter("test", ["prog", "--flag"]).unwrap();
        let (argc, ptr) = ok.as_ffi().unwrap();
        assert_eq!(argc, 2);
        assert!(!ptr.is_null());

        let too_many = (0..=MAX_ARGS).map(|_| "a");
        assert!(CArgv::from_iter("test", too_many).is_err());

        let too_long = ["x".repeat(MAX_ARG_BYTES + 1)];
        assert!(CArgv::from_iter("test", too_long).is_err());

        assert!(CArgv::from_iter("test", ["bad\0arg"]).is_err());
    }

    #[test]
    fn exit_code_and_ffi_argc_fail_closed() {
        assert_eq!(exit_code_from_ffi(0), 0);
        assert_eq!(exit_code_from_ffi(-1), 1);
        assert_eq!(exit_code_from_ffi(i32::MIN), 1);
        assert_eq!(exit_code_from_ffi(42), 42);
        assert_eq!(exit_code_from_ffi(255), 255);
        assert_eq!(exit_code_from_ffi(256), 255);
        assert_eq!(exit_code_from_ffi(i32::MAX), 255);

        assert!(checked_arg_bounds(MAX_ARGS - 1, MAX_ARG_BYTES).is_ok());
        assert!(checked_arg_bounds(MAX_ARGS, 0).is_err());
        assert!(checked_arg_bounds(0, MAX_ARG_BYTES + 1).is_err());

        assert_eq!(checked_ffi_argc(MAX_ARGS), Some(MAX_ARGS as libc::c_int));
        assert_eq!(checked_ffi_argc(MAX_ARGS + 1), None);
        assert_eq!(checked_ffi_argc(usize::MAX), None);
    }
}

#[cfg(kani)]
mod verification {
    use super::{
        checked_arg_bounds, checked_ffi_argc, exit_code_from_ffi, MAX_ARGS, MAX_ARG_BYTES,
    };
    use libc::c_int;

    #[kani::proof]
    fn prove_exit_code_from_ffi_zero_iff_zero_and_fail_closed() {
        let rc: c_int = kani::any();
        let code = exit_code_from_ffi(rc);
        assert_eq!(code == 0, rc == 0);
        if rc < 0 {
            assert_eq!(code, 1);
        }
        if rc > 255 {
            assert_eq!(code, 255);
        }
    }

    #[kani::proof]
    fn prove_checked_arg_bounds_enforces_max_args_and_bytes() {
        let n: usize = kani::any();
        let bytes: usize = kani::any();
        assert_eq!(
            checked_arg_bounds(n, bytes).is_ok(),
            n < MAX_ARGS && bytes <= MAX_ARG_BYTES
        );
    }

    #[kani::proof]
    fn prove_checked_ffi_argc_nonnegative_and_bounded() {
        let len: usize = kani::any();
        match checked_ffi_argc(len) {
            Some(argc) => {
                assert!(argc >= 0 && (argc as usize) == len && len <= MAX_ARGS);
            }
            None => {
                assert!(len > MAX_ARGS);
            }
        }
    }
}
