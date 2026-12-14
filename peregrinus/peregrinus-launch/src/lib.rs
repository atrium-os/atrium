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
            if storage.len() >= MAX_ARGS {
                return Err(format!("{label}: argument count exceeds {MAX_ARGS}"));
            }
            let Some(s) = arg.as_ref().to_str() else {
                return Err(format!("{label}: non-UTF-8 argument rejected"));
            };
            if s.len() > MAX_ARG_BYTES {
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
        let argc = c_int::try_from(self.ptrs.len())
            .map_err(|_| "argument count overflows c_int".to_owned())?;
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
    ExitCode::from(u8::try_from(rc.clamp(0, 255)).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::{CArgv, MAX_ARGS, MAX_ARG_BYTES};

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
}
