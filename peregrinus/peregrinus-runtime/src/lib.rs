//! `peregrinus-runtime` — `libperegrinus.so.1` C-ABI runtime entry point for
//! Peregrinus foreign application bundles.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod bridge_server;
pub mod rootfs;
pub mod worker;

// One name for the engine on every host (see Cargo.toml for why there are two dependencies).
#[cfg(all(feature = "vaahana-engine", target_arch = "x86_64"))]
extern crate vaahana_x86_user_native as vaahana_x86_user;

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
#[cfg(feature = "vaahana-engine")]
use std::path::PathBuf;

use libc::{c_char, c_int};
#[cfg(feature = "vaahana-engine")]
use peregrinus_manifest::Target;
use peregrinus_manifest::{IsolationMode, Mode, PeregrinusManifest, MAX_MANIFEST_BYTES};

const MAX_FFI_PATH_BYTES: usize = 4096;
const MAX_FFI_ARGC: usize = 4096;
const MAX_FFI_ARG_BYTES: usize = 32 * 1024;

pub(crate) fn read_bounded_manifest(path: &Path) -> Result<String, String> {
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

/// Validate a theme name against the strict Atrium theme allowlist.
pub fn validate_theme_name(raw: &str) -> Option<&'static str> {
    match raw {
        "atrium-light" => Some("atrium-light"),
        "atrium-dark" => Some("atrium-dark"),
        _ => None,
    }
}

pub(crate) fn theme_from_env() -> Option<&'static str> {
    std::env::var("PEREGRINUS_THEME")
        .ok()
        .and_then(|v| validate_theme_name(&v))
        .or_else(|| {
            std::env::var("ATRIUM_THEME")
                .ok()
                .and_then(|v| validate_theme_name(&v))
        })
}

pub(crate) fn build_windows_env_with_theme(
    sock_path: Option<&Path>,
    theme: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = vec![(
        "VAAHANA_FONT_DIR".to_owned(),
        "/usr/share/fonts".to_owned(),
    )];
    if let Some(t) = theme.and_then(validate_theme_name) {
        env.push(("VAAHANA_THEME".to_owned(), t.to_owned()));
    }
    if let Some(sock) = sock_path {
        env.push((
            "VAAHANA_FENESTRA_SOCK".to_owned(),
            sock.to_string_lossy().into_owned(),
        ));
    }
    env
}

/// Build environment overrides passed to `vaahana_x86_user::run_windows_pe`.
pub fn build_windows_env(sock_path: Option<&Path>) -> Vec<(String, String)> {
    build_windows_env_with_theme(sock_path, theme_from_env())
}

#[cfg(feature = "vaahana-engine")]
pub(crate) fn build_vaahana_env_with_theme(
    target: Target,
    sock_path: Option<&Path>,
    theme: Option<&str>,
) -> Vec<(String, String)> {
    match target {
        Target::WindowsX86_64 => build_windows_env_with_theme(sock_path, theme),
        Target::LinuxX86_64 => match sock_path {
            Some(sock) => vec![(
                "VAAHANA_FENESTRA_SOCK".to_owned(),
                sock.to_string_lossy().into_owned(),
            )],
            None => Vec::new(),
        },
    }
}

#[cfg(feature = "vaahana-engine")]
pub(crate) fn run_vaahana_target(
    target: Target,
    entry: &Path,
    args: &[String],
    env: &[(String, String)],
) -> Result<i32, String> {
    match target {
        Target::LinuxX86_64 => vaahana_x86_user::run_linux_elf(entry, args, env)
            .map_err(|e| format!("vaahana run_linux_elf: {e}")),
        Target::WindowsX86_64 => {
            // The native lane runs the program's own instructions: no trap, no program
            // (peregrinus.md §10.11). Elsewhere the engine translates and this does nothing.
            #[cfg(target_arch = "x86_64")]
            vaahana_x86_user::require_syscall_trap();
            // An app jail's system call class has no extended attributes, and each refused
            // call is logged: the engine keeps no hidden or system bit and asks for none.
            #[cfg(target_arch = "x86_64")]
            let env = &[env, &[("VAAHANA_NO_FILE_XATTR".to_owned(), "1".to_owned())]].concat();
            vaahana_x86_user::run_windows_pe(entry, args, env)
                .map_err(|e| format!("vaahana run_windows_pe: {e}"))
        }
    }
}

#[cfg(feature = "vaahana-engine")]
pub(crate) fn prepare_vaahana_execution(
    manifest: &PeregrinusManifest,
    bundle_root: &Path,
    overlay_base: &Path,
    extra_args: &[String],
) -> Result<(Option<rootfs::PrivateDirGuard>, PathBuf, Vec<String>), String> {
    manifest
        .validate()
        .map_err(|e| format!("invalid peregrinus.toml: {e}"))?;

    let (rootfs_guard, entry) = if let Some(ref img) = manifest.guest_image {
        let tar_path = rootfs::resolve_entrypoint_in_rootfs(bundle_root, img)
            .map_err(|e| format!("resolve guest_image {img:?}: {e}"))?;
        let (guard, _report) = rootfs::extract_rootfs_to_private_dir(&tar_path, overlay_base)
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

    Ok((rootfs_guard, entry, combined_args))
}

#[cfg(feature = "vaahana-engine")]
pub(crate) fn run_vaahana_engine_cli(
    manifest: &PeregrinusManifest,
    bundle_root: &Path,
    extra_args: &[String],
    theme: Option<&str>,
) -> Result<i32, String> {
    let overlay_base =
        rootfs::resolve_overlay_base(None, Some(bundle_root)).map_err(|e| e.to_string())?;
    let (_rootfs_guard, entry, combined_args) =
        prepare_vaahana_execution(manifest, bundle_root, &overlay_base, extra_args)?;
    let env = build_vaahana_env_with_theme(manifest.target, None, theme);
    run_vaahana_target(manifest.target, &entry, &combined_args, &env)
}

#[cfg(feature = "vaahana-engine")]
fn run_vaahana_engine(
    manifest: &PeregrinusManifest,
    bundle_root: &Path,
    extra_args: &[String],
) -> Result<i32, String> {
    let theme = theme_from_env();
    match manifest.mode {
        Mode::Cli => run_vaahana_engine_cli(manifest, bundle_root, extra_args, theme),
        Mode::Gui => {
            let overlay_base =
                rootfs::resolve_overlay_base(None, Some(bundle_root)).map_err(|e| e.to_string())?;
            let (_rootfs_guard, entry, combined_args) =
                prepare_vaahana_execution(manifest, bundle_root, &overlay_base, extra_args)?;
            let fresco = fresco_client::Connection::connect_default()
                .map_err(|e| format!("connect frescod: {e}"))?;
            let tabula = peregrinus_bridge::TabulaClient::connect(
                &peregrinus_bridge::default_tabula_socket(),
            )
            .ok();
            let config = peregrinus_bridge::FrescoBridgeConfig {
                title: manifest.entrypoint.clone(),
                client_decorations: manifest.display.client_decorations,
                hidpi_aware: manifest.display.hidpi_aware,
                translate_hid_to_evdev: manifest.target == Target::WindowsX86_64,
            };
            let bridge =
                bridge_server::FenestraBridgeServer::start(&overlay_base, fresco, tabula, config)?;
            let env = build_vaahana_env_with_theme(manifest.target, Some(bridge.sock_path()), theme);
            let run_res = run_vaahana_target(manifest.target, &entry, &combined_args, &env);
            let finish_res = bridge.finish();
            match (run_res, finish_res) {
                (Ok(code), Ok(_)) => Ok(code),
                (Err(e), _) => Err(e),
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

    if manifest.isolation == IsolationMode::Worker
        && std::env::var_os("PEREGRINUS_WORKER_IN_CHILD").is_none()
    {
        return worker::run_worker_bridge_parent(&manifest, bundle_root, extra_args);
    }

    #[cfg(feature = "vaahana-engine")]
    {
        let engine_env = std::env::var("PEREGRINUS_ENGINE").ok();
        let force_mock = engine_env.as_deref() == Some("mock");
        let force_vaahana = engine_env.as_deref() == Some("vaahana");
        if !force_mock
            && (matches!(manifest.target, Target::LinuxX86_64 | Target::WindowsX86_64)
                || force_vaahana)
        {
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

pub(crate) fn validate_ffi_argc(argc: c_int) -> Result<usize, &'static str> {
    let argc_usize = usize::try_from(argc).map_err(|_| "argc: negative count")?;
    if argc_usize > MAX_FFI_ARGC {
        return Err("argc: exceeds MAX_FFI_ARGC");
    }
    Ok(argc_usize)
}

fn run_c_entry<F>(
    toml_path: *const c_char,
    argc: c_int,
    argv: *const *const c_char,
    f: F,
) -> c_int
where
    F: FnOnce(&Path, &[String]) -> Result<i32, String> + std::panic::UnwindSafe,
{
    let result = std::panic::catch_unwind(|| -> Result<i32, String> {
        let path_str = cstr_to_bounded_string(toml_path, MAX_FFI_PATH_BYTES, "toml_path")?;
        if path_str.is_empty() {
            return Err("toml_path: empty path".into());
        }
        let argc_usize = validate_ffi_argc(argc).map_err(str::to_owned)?;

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

        f(Path::new(&path_str), &extra_args)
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
    run_c_entry(toml_path, argc, argv, run_bundle_path)
}

/// C-ABI entry point exported by `libperegrinus.so.1` and called by `bin/vaahana-worker`.
///
/// # Safety
///
/// Same pointer, `argc`, and lifetime invariants as [`peregrinus_run_bundle`].
#[no_mangle]
pub extern "C" fn peregrinus_run_worker(
    toml_path: *const c_char,
    argc: c_int,
    argv: *const *const c_char,
) -> c_int {
    run_c_entry(toml_path, argc, argv, |path, _args| {
        worker::run_worker_entry(path)
    })
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn ustar_octal_tar_paths_symlink_containment_and_argc_guards() {
        assert_eq!(rootfs::parse_octal_u64_bytes(b" 0755 \0"), Ok(0o755));
        assert_eq!(rootfs::parse_octal_u64_bytes(b"0000\0"), Ok(0));
        assert!(rootfs::parse_octal_u64_bytes(b"\x80\x00\x00").is_err());
        assert!(rootfs::parse_octal_u64_bytes(b"089\0").is_err());

        assert_eq!(
            rootfs::validate_tar_path_bytes(b"./bin/app", false),
            Ok(Some((2, 9)))
        );
        assert_eq!(rootfs::validate_tar_path_bytes(b"./", true), Ok(None));
        assert!(rootfs::validate_tar_path_bytes(b"../escape", false).is_err());
        assert!(rootfs::validate_tar_path_bytes(b"a//b", false).is_err());
        assert!(rootfs::validate_tar_path_bytes(b"C:drive", false).is_err());

        assert!(rootfs::validate_symlink_target_bytes(b"a/b/link", b"../sibling").is_ok());
        assert!(rootfs::validate_symlink_target_bytes(b"a/link", b"../../escape").is_err());
        assert!(rootfs::validate_symlink_target_bytes(b"a/link", b"/abs").is_err());

        assert_eq!(validate_ffi_argc(0), Ok(0));
        assert_eq!(validate_ffi_argc(MAX_FFI_ARGC as c_int), Ok(MAX_FFI_ARGC));
        assert!(validate_ffi_argc(-1).is_err());
        assert!(validate_ffi_argc((MAX_FFI_ARGC as c_int) + 1).is_err());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_parse_octal_u64_bytes_strict_octal_no_binary() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let field = &buf[..len];
        if let Ok(val) = rootfs::parse_octal_u64_bytes(field) {
            if !field.is_empty() {
                assert_eq!(field[0] & 0x80, 0);
            }
            if len <= 4 {
                assert!(val <= 0o7777);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_validate_tar_path_bytes_prevents_traversal() {
        let oversized = [b'a'; rootfs::MAX_TAR_PATH_BYTES + 1];
        assert!(rootfs::validate_tar_path_bytes(&oversized, false).is_err());

        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let raw = &buf[..len];
        let is_dir: bool = kani::any();
        if let Ok(Some((start, end))) = rootfs::validate_tar_path_bytes(raw, is_dir) {
            assert!(start < end && end <= len);
            assert_ne!(raw[0], b'/');
            assert_ne!(raw[end - 1], b'/');
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_validate_symlink_target_bytes_never_escapes_root() {
        let link_len: usize = kani::any();
        let tgt_len: usize = kani::any();
        kani::assume(link_len <= 6 && tgt_len <= 6);
        let link_buf: [u8; 6] = kani::any();
        let tgt_buf: [u8; 6] = kani::any();
        let link = &link_buf[..link_len];
        let tgt = &tgt_buf[..tgt_len];
        if rootfs::validate_symlink_target_bytes(link, tgt).is_ok() {
            assert!(!tgt.is_empty());
            assert_ne!(tgt[0], b'/');
            // Top-level symlink (no '/' in link) can never point to "..".
            if !link.contains(&b'/') {
                assert!(!(tgt.len() >= 2 && tgt[0] == b'.' && tgt[1] == b'.' && (tgt.len() == 2 || tgt[2] == b'/')));
            }
        }
    }
}
