//! `peregrinus-runtime` — `libperegrinus.so.1` C-ABI runtime entry point for
//! Peregrinus foreign application bundles.

pub mod bridge_server;
pub mod rootfs;

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use libc::{c_char, c_int};
use peregrinus_manifest::{Mode, PeregrinusManifest, MAX_MANIFEST_BYTES};
#[cfg(feature = "vaahana-engine")]
use peregrinus_manifest::Target;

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
    bundle_root: &Path,
    extra_args: &[String],
) -> Result<i32, String> {
    if manifest.target != Target::LinuxX86_64 {
        return Err(format!(
            "vaahana-engine currently supports Target::LinuxX86_64 only, got {:?}",
            manifest.target
        ));
    }
    manifest
        .validate()
        .map_err(|e| format!("invalid peregrinus.toml: {e}"))?;

    let overlay_base =
        rootfs::resolve_overlay_base(None, Some(bundle_root)).map_err(|e| e.to_string())?;

    let (_rootfs_guard, entry) = if let Some(ref img) = manifest.guest_image {
        let tar_path = rootfs::resolve_entrypoint_in_rootfs(bundle_root, img)
            .map_err(|e| format!("resolve guest_image {img:?}: {e}"))?;
        let (guard, _report) = rootfs::extract_rootfs_to_private_dir(&tar_path, &overlay_base)
            .map_err(|e| format!("extract guest_image {img:?}: {e}"))?;
        let resolved = rootfs::resolve_entrypoint_in_rootfs(guard.path(), &manifest.entrypoint)
            .map_err(|e| format!("resolve entrypoint {:?}: {e}", manifest.entrypoint))?;
        (Some(guard), resolved)
    } else {
        let resolved = rootfs::resolve_entrypoint_in_rootfs(bundle_root, &manifest.entrypoint)
            .map_err(|e| format!("resolve entrypoint {:?}: {e}", manifest.entrypoint))?;
        (None, resolved)
    };

    let mut combined_args = manifest.args.clone();
    for arg in extra_args {
        if arg.contains('\0') {
            return Err("NUL byte in guest argument".into());
        }
        combined_args.push(arg.clone());
    }

    match manifest.mode {
        Mode::Cli => vaahana_x86_user::run_linux_elf(&entry, &combined_args, &[])
            .map_err(|e| format!("vaahana run_linux_elf: {e}")),
        Mode::Gui => {
            let fresco = fresco_client::Connection::connect_default()
                .map_err(|e| format!("connect frescod: {e}"))?;
            let tabula =
                peregrinus_bridge::TabulaClient::connect(&peregrinus_bridge::default_tabula_socket())
                    .ok();
            let config = peregrinus_bridge::FrescoBridgeConfig {
                title: manifest.entrypoint.clone(),
                client_decorations: manifest.display.client_decorations,
                hidpi_aware: manifest.display.hidpi_aware,
            };
            let bridge =
                bridge_server::FenestraBridgeServer::start(&overlay_base, fresco, tabula, config)?;
            let env = vec![(
                "VAAHANA_FENESTRA_SOCK".to_owned(),
                bridge.sock_path().to_string_lossy().into_owned(),
            )];
            let run_res = vaahana_x86_user::run_linux_elf(&entry, &combined_args, &env);
            let finish_res = bridge.finish();
            match (run_res, finish_res) {
                (Ok(code), Ok(_)) => Ok(code),
                (Err(e), _) => Err(format!("vaahana run_linux_elf: {e}")),
                (Ok(_), Err(e)) => Err(format!("FEN1 bridge error: {e}")),
            }
        }
    }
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
        let engine_env = std::env::var("PEREGRINUS_ENGINE").ok();
        let force_mock = engine_env.as_deref() == Some("mock");
        let force_vaahana = engine_env.as_deref() == Some("vaahana");
        if !force_mock && (manifest.target == Target::LinuxX86_64 || force_vaahana) {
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
