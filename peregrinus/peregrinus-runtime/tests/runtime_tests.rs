use std::ffi::CString;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixStream, UnixStream as StdUnixStream};

use libc::c_char;
use peregrinus::bridge_server::FenestraBridgeServer;
use peregrinus::peregrinus_run_bundle;
use peregrinus_bridge::FrescoBridgeConfig;
use peregrinus_wire::{GuestMessage, WindowHeader};

#[test]
fn ffi_rejects_null_and_invalid_inputs() {
    assert_ne!(peregrinus_run_bundle(std::ptr::null(), 0, std::ptr::null()), 0);
    let empty = CString::new("").unwrap();
    assert_ne!(peregrinus_run_bundle(empty.as_ptr(), 0, std::ptr::null()), 0);
    let valid = CString::new("/nonexistent/peregrinus.toml").unwrap();
    assert_ne!(peregrinus_run_bundle(valid.as_ptr(), -1, std::ptr::null()), 0);
    assert_ne!(peregrinus_run_bundle(valid.as_ptr(), 1, std::ptr::null()), 0);
    assert_ne!(peregrinus_run_bundle(valid.as_ptr(), 5000, std::ptr::null()), 0);

    // Misaligned non-null argv pointer must fail closed before slice::from_raw_parts.
    if std::mem::align_of::<*const c_char>() > 1 {
        let buf = [0u8; 32];
        // SAFETY: `buf.as_ptr().add(1)` is within `buf` and intentionally offset by 1 byte
        // so it is misaligned for `*const c_char`; `peregrinus_run_bundle` must reject it
        // without dereferencing.
        let misaligned = unsafe { buf.as_ptr().add(1) } as *const *const c_char;
        assert_ne!(peregrinus_run_bundle(valid.as_ptr(), 1, misaligned), 0);
    }
}

#[test]
fn ffi_runs_cli_bundle_with_overlay_write_and_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let toml_path = dir.path().join("peregrinus.toml");
    std::fs::write(
        &toml_path,
        r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/tool.exe"
args = ["--print=runtime-ok", "--write=overlay/out.txt"]
"#,
    )
    .unwrap();

    let c_toml = CString::new(toml_path.to_str().unwrap()).unwrap();
    let a0 = CString::new("launch").unwrap();
    let a1 = CString::new("--exit=7").unwrap();
    let ptrs: [*const c_char; 2] = [a0.as_ptr(), a1.as_ptr()];

    let rc = peregrinus_run_bundle(c_toml.as_ptr(), 2, ptrs.as_ptr());
    assert_eq!(rc, 7);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("overlay/out.txt")).unwrap(),
        "runtime-ok\n"
    );
}

#[test]
fn fenestra_bridge_server_uses_private_0700_dir_and_joins_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (fc_client, _fc_server) = StdUnixStream::pair().unwrap();
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

    // 1. Start and immediately finish without any client connecting (must not hang).
    let srv = FenestraBridgeServer::start(
        dir.path(),
        fresco,
        None,
        FrescoBridgeConfig::default(),
    )
    .unwrap();
    let sock_path = srv.sock_path().to_path_buf();
    let sock_dir = sock_path.parent().unwrap().to_path_buf();
    assert!(sock_path.starts_with(dir.path()));
    let dir_mode = std::fs::symlink_metadata(&sock_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    let sock_mode = std::fs::symlink_metadata(&sock_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sock_mode, 0o600);
    assert_eq!(srv.finish().unwrap(), 0);
    assert!(!sock_dir.exists());

    // 2. Start, connect a FEN1 client, send header + WindowClose, and verify clean join.
    let (fc_client2, _fc_server2) = StdUnixStream::pair().unwrap();
    let fresco2 = fresco_client::Connection::wrap(fc_client2).unwrap();
    let srv2 = FenestraBridgeServer::start(
        dir.path(),
        fresco2,
        None,
        FrescoBridgeConfig::default(),
    )
    .unwrap();
    let mut client = UnixStream::connect(srv2.sock_path()).unwrap();
    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut client)
    .unwrap();
    GuestMessage::WindowClose { window: 1 }
        .write_to(&mut client)
        .unwrap();
    client.flush().unwrap();
    drop(client);
    assert_eq!(srv2.finish().unwrap(), 1);
}

#[cfg(feature = "vaahana-engine")]
#[test]
fn vaahana_engine_extracts_rootfs_tar_and_enforces_target_gate() {
    let dir = tempfile::tempdir().unwrap();
    let overlay_home = dir.path().join("home");
    std::fs::create_dir_all(&overlay_home).unwrap();
    let prev_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &overlay_home);

    // Build a valid minimal ustar tar containing bin/hello.
    let mut tar = Vec::new();
    let mut h = [0u8; 512];
    h[..9].copy_from_slice(b"bin/hello");
    h[100..108].copy_from_slice(b"0000755\0");
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    h[124..136].copy_from_slice(b"00000000004\0");
    h[136..148].copy_from_slice(b"00000000000\0");
    h[148..156].fill(b' ');
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    tar.extend_from_slice(&h);
    let mut data = [0u8; 512];
    data[..4].copy_from_slice(b"\x7fELF");
    tar.extend_from_slice(&data);
    tar.resize(tar.len() + 1024, 0);

    std::fs::create_dir_all(dir.path().join("guest")).unwrap();
    std::fs::write(dir.path().join("guest/rootfs.tar"), &tar).unwrap();
    let toml_path = dir.path().join("peregrinus.toml");
    std::fs::write(
        &toml_path,
        r#"
schema = 1
target = "linux-x86_64"
mode = "cli"
entrypoint = "bin/hello"
guest_image = "guest/rootfs.tar"
"#,
    )
    .unwrap();

    // On macOS host, run_linux_elf returns unsupported-host error AFTER extracting & validating
    // guest/rootfs.tar and resolving bin/hello; temporary extraction dir is cleaned up on drop.
    let err = peregrinus::run_bundle_path(&toml_path, &[]).unwrap_err();
    assert!(
        err.contains("vaahana run_linux_elf") || err.contains("only supported on aarch64"),
        "unexpected error: {err}"
    );
    let peregrinus_dir = overlay_home.join(".peregrinus");
    if peregrinus_dir.exists() {
        assert_eq!(std::fs::read_dir(&peregrinus_dir).unwrap().count(), 0);
    }

    // Negative check: NUL in extra_args fails closed before invoking vaahana_x86_user.
    let err_nul = peregrinus::run_bundle_path(&toml_path, &["bad\0arg".into()]).unwrap_err();
    assert!(err_nul.contains("NUL"), "got {err_nul}");

    if let Some(h) = prev_home {
        std::env::set_var("HOME", h);
    } else {
        std::env::remove_var("HOME");
    }
}
