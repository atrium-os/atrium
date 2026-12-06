//! `peregrinus-runtime` — `libperegrinus.so.1` C-ABI runtime entry point for
//! Peregrinus foreign application bundles.

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use libc::{c_char, c_int};
use peregrinus_manifest::{Mode, PeregrinusManifest, MAX_MANIFEST_BYTES};

const MAX_FFI_PATH_BYTES: usize = 4096;
const MAX_FFI_ARGC: usize = 4096;
const MAX_FFI_ARG_BYTES: usize = 32 * 1024;

fn read_bounded_manifest(path: &Path) -> Result<String, String> {
    let f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    let limit = (MAX_MANIFEST_BYTES as u64) + 1;
    f.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "{}: exceeds {MAX_MANIFEST_BYTES} bytes",
            path.display()
        ));
    }
    String::from_utf8(buf).map_err(|_| format!("{}: manifest is not valid UTF-8", path.display()))
}

#[cfg(feature = "vaahana-engine")]
fn run_vaahana_engine(
    manifest: &PeregrinusManifest,
    _bundle_root: &Path,
    _extra_args: &[String],
) -> Result<i32, String> {
    Err(format!(
        "vaahana-engine Track B backend hook reached for {:?} ({:?}), but Track B guest translator is not yet linked",
        manifest.target, manifest.entrypoint
    ))
}

/// Safe Rust entry point underlying [`peregrinus_run_bundle`].
pub fn run_bundle_path(toml_path: &Path, extra_args: &[String]) -> Result<i32, String> {
    let text = read_bounded_manifest(toml_path)?;
    let manifest =
        PeregrinusManifest::parse(&text).map_err(|e| format!("parse peregrinus.toml: {e}"))?;
    let bundle_root = toml_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));

    #[cfg(feature = "vaahana-engine")]
    {
        if std::env::var("PEREGRINUS_ENGINE").ok().as_deref() == Some("vaahana") {
            return run_vaahana_engine(&manifest, bundle_root, extra_args);
        }
    }

    #[cfg(feature = "mock-guest")]
    {
        return match manifest.mode {
            Mode::Cli => {
                let mut backend = peregrinus_bridge::MockCliGuestBackend;
                let mut stdout = io::stdout();
                let mut stderr = io::stderr();
                peregrinus_bridge::run_cli_bundle(
                    &manifest,
                    bundle_root,
                    extra_args,
                    &mut backend,
                    &mut stdout,
                    &mut stderr,
                )
                .map_err(|e| e.to_string())
            }
            Mode::Gui => {
                let fresco = fresco_client::Connection::connect_default()
                    .map_err(|e| format!("connect frescod: {e}"))?;
                peregrinus_bridge::run_mock_gui_bundle(fresco, &manifest, None)
                    .map_err(|e| e.to_string())
            }
        };
    }

    #[cfg(not(feature = "mock-guest"))]
    {
        let _ = (manifest, bundle_root, extra_args);
        Err("no Peregrinus execution backend feature enabled".into())
    }
}

fn cstr_to_bounded_string(
    ptr: *const c_char,
    max_len: usize,
    label: &str,
) -> Result<String, String> {
    if ptr.is_null() {
        return Err(format!("{label}: null pointer"));
    }
    // SAFETY: `ptr` was verified non-null above; the C caller guarantees it points to
    // a valid NUL-terminated C string that remains immutable for this call.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    let bytes = cstr.to_bytes();
    if bytes.len() > max_len {
        return Err(format!("{label}: exceeds {max_len} bytes"));
    }
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| format!("{label}: invalid UTF-8"))
}

/// C-ABI entry point exported by `libperegrinus.so.1` and called by `bin/launch`.
///
/// # Safety
///
/// - `toml_path` must be non-null and point to a valid NUL-terminated UTF-8 C string.
/// - `argc` must be `>= 0` and `<= 4096`.
/// - When `argc > 0`, `argv` must be non-null, properly aligned for `*const c_char`,
///   and point to `argc` valid pointers to NUL-terminated UTF-8 C strings.
/// - All pointers must remain valid and unmutated for the duration of the call.
#[no_mangle]
pub extern "C" fn peregrinus_run_bundle(
    toml_path: *const c_char,
    argc: c_int,
    argv: *const *const c_char,
) -> c_int {
    let result = std::panic::catch_unwind(|| -> Result<i32, String> {
        let path_str = cstr_to_bounded_string(toml_path, MAX_FFI_PATH_BYTES, "toml_path")?;
        if path_str.is_empty() {
            return Err("toml_path: empty path".into());
        }
        if argc < 0 {
            return Err("argc: negative count".into());
        }
        let argc_usize = argc as usize;
        if argc_usize > MAX_FFI_ARGC {
            return Err(format!("argc: exceeds {MAX_FFI_ARGC}"));
        }

        let mut extra_args = Vec::new();
        if argc_usize > 0 {
            if argv.is_null() {
                return Err("argv: null pointer with argc > 0".into());
            }
            if !argv.is_aligned() {
                return Err("argv: misaligned pointer".into());
            }
            // SAFETY: `argv` was checked non-null and aligned for `*const c_char`, and
            // `argc_usize` is within `1..=MAX_FFI_ARGC`; caller guarantees `argv` is an
            // array of `argc_usize` C-string pointers.
            let ptrs = unsafe { std::slice::from_raw_parts(argv, argc_usize) };
            // Validate argv[0] too for pointer hygiene, then pass argv[1..] as guest args.
            for (idx, &arg_ptr) in ptrs.iter().enumerate() {
                let s = cstr_to_bounded_string(arg_ptr, MAX_FFI_ARG_BYTES, "argv")?;
                if idx > 0 {
                    extra_args.push(s);
                }
            }
        }

        run_bundle_path(Path::new(&path_str), &extra_args)
    });

    match result {
        Ok(Ok(code)) => code,
        Ok(Err(e)) => {
            eprintln!("peregrinus-runtime: {e}");
            1
        }
        Err(_) => {
            eprintln!("peregrinus-runtime: caught panic at FFI boundary");
            1
        }
    }
}
