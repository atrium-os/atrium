use std::ffi::{CString, OsString};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixStream, UnixStream as StdUnixStream};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use aqueduct::{classes::CLASS_DISPLAY, flag, Connection as AqConn};
use fresco_protocol::{control, encode, WindowCreateReply};
use libc::c_char;
use peregrinus::bridge_server::{serve_stream, FenestraBridgeServer};
use peregrinus::{build_windows_env, peregrinus_run_bundle, validate_theme_name};
use peregrinus_bridge::FrescoBridgeConfig;
use peregrinus_wire::{
    op, tag, Ack, FrameBegin, GuestMessage, HostMessage, OpRecord, PixelFormat, SceneOp,
    WindowHeader, MAX_RECORD_BYTES,
};
use sha2::{Digest, Sha256};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvRestore {
    key: &'static str,
    prev: Option<OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, val: Option<&str>) -> Self {
        let prev = std::env::var_os(key);
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, prev }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        if let Some(ref p) = self.prev {
            std::env::set_var(self.key, p);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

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
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _engine = EnvRestore::set("PEREGRINUS_ENGINE", Some("mock"));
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
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _engine = EnvRestore::set("PEREGRINUS_ENGINE", None);
    let dir = tempfile::tempdir().unwrap();
    let overlay_home = dir.path().join("home");
    std::fs::create_dir_all(&overlay_home).unwrap();
    let _home = EnvRestore::set("HOME", Some(overlay_home.to_str().unwrap()));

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

    // Target::WindowsX86_64 also routes into vaahana-engine (run_windows_pe) and validates entrypoint + NUL args.
    std::fs::write(dir.path().join("guest/hello.exe"), b"MZ").unwrap();
    let win_toml = dir.path().join("win.toml");
    std::fs::write(
        &win_toml,
        r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/hello.exe"
"#,
    )
    .unwrap();
    let win_err = peregrinus::run_bundle_path(&win_toml, &[]).unwrap_err();
    assert!(
        win_err.contains("vaahana run_windows_pe") || win_err.contains("only supported on aarch64"),
        "unexpected win error: {win_err}"
    );
    let win_err_nul = peregrinus::run_bundle_path(&win_toml, &["bad\0arg".into()]).unwrap_err();
    assert!(win_err_nul.contains("NUL"), "got {win_err_nul}");
}

#[test]
fn windows_env_sets_font_dir_and_validates_theme() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(validate_theme_name("atrium-light"), Some("atrium-light"));
    assert_eq!(validate_theme_name("atrium-dark"), Some("atrium-dark"));
    for bad in ["", "dark", "atrium-blue", "ATRIUM-LIGHT", "atrium-dark\0", "atrium-dark;rm"] {
        assert_eq!(validate_theme_name(bad), None, "must reject {bad:?}");
    }

    let _p = EnvRestore::set("PEREGRINUS_THEME", Some("invalid-theme"));
    let _a = EnvRestore::set("ATRIUM_THEME", Some("atrium-dark"));
    let env = build_windows_env(Some(Path::new("/tmp/fen.sock")));
    assert_eq!(
        env,
        vec![
            ("VAAHANA_FONT_DIR".to_owned(), "/usr/share/fonts".to_owned()),
            ("VAAHANA_THEME".to_owned(), "atrium-dark".to_owned()),
            ("VAAHANA_FENESTRA_SOCK".to_owned(), "/tmp/fen.sock".to_owned()),
        ]
    );

    let _p2 = EnvRestore::set("PEREGRINUS_THEME", Some("atrium-light"));
    let env2 = build_windows_env(None);
    assert_eq!(
        env2,
        vec![
            ("VAAHANA_FONT_DIR".to_owned(), "/usr/share/fonts".to_owned()),
            ("VAAHANA_THEME".to_owned(), "atrium-light".to_owned()),
        ]
    );

    let _p3 = EnvRestore::set("PEREGRINUS_THEME", Some("bogus"));
    let _a3 = EnvRestore::set("ATRIUM_THEME", Some("also-bogus"));
    let env3 = build_windows_env(None);
    assert_eq!(
        env3,
        vec![("VAAHANA_FONT_DIR".to_owned(), "/usr/share/fonts".to_owned())]
    );
}

fn spawn_mock_frescod(stream: StdUnixStream) -> thread::JoinHandle<Vec<u16>> {
    thread::spawn(move || {
        let mut conn = AqConn::wrap(stream).expect("mock frescod wrap");
        conn.set_cache_cap(16 * 1024 * 1024);
        let mut ops = Vec::new();
        let mut next_win = 10u32;
        loop {
            match conn.recv_message() {
                Ok(msg) => {
                    ops.push(msg.op);
                    if msg.op == control::OP_WINDOW_CREATE || msg.op == control::OP_POPUP_CREATE {
                        let id = next_win;
                        next_win += 1;
                        let reply = encode(&WindowCreateReply {
                            window_id: id,
                            scale_milli: 1000,
                        })
                        .unwrap();
                        let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        ops
    })
}

#[test]
fn bridge_server_accepts_window_header_stream_over_socketpair() {
    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    fc_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let frescod = spawn_mock_frescod(fc_server);
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

    let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
    let stop = AtomicBool::new(false);
    let srv = thread::spawn(move || {
        serve_stream(server_stream, fresco, None, FrescoBridgeConfig::default(), &stop)
    });

    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut guest)
    .unwrap();
    GuestMessage::WindowClose { window: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();
    drop(guest);

    assert_eq!(srv.join().unwrap().unwrap(), 1);
    let _ = frescod.join().unwrap();
}

#[test]
fn bridge_server_accepts_raw_win_fenestra_stream_and_replies_with_ack() {
    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    fc_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let frescod = spawn_mock_frescod(fc_server);
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

    let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
    guest
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let stop = AtomicBool::new(false);
    let srv = thread::spawn(move || {
        serve_stream(
            server_stream,
            fresco,
            None,
            FrescoBridgeConfig {
                translate_hid_to_evdev: true,
                ..Default::default()
            },
            &stop,
        )
    });

    // Build exact wire bytes matching vaahana's rt/win/fenestra.rs::present():
    // BEGIN + BLOB + OP_SLOT_SET_BLOB(FMT_XRGB8=3) + OP_NODE_SET_SURFACE + END (no WindowHeader).
    let w = 2u32;
    let h = 2u32;
    // 2x2 BGRX pixels
    let pixels = vec![0x10u8, 0x20, 0x30, 0x00].repeat(4);
    let digest: [u8; 32] = Sha256::digest(&pixels).into();

    let begin = FrameBegin {
        window: 1,
        epoch: 1,
        base: 0,
        version: 1,
        width: w,
        height: h,
        features: 0,
    };
    let mut slot_payload = Vec::with_capacity(45);
    slot_payload.extend_from_slice(&1u32.to_le_bytes()); // slot_id = window
    slot_payload.extend_from_slice(&w.to_le_bytes());
    slot_payload.extend_from_slice(&h.to_le_bytes());
    slot_payload.push(PixelFormat::Xrgb8 as u8); // FMT_XRGB8 = 3
    slot_payload.extend_from_slice(&digest);

    let mut node_payload = Vec::with_capacity(28);
    node_payload.extend_from_slice(&1u32.to_le_bytes()); // node_id
    node_payload.extend_from_slice(&0i32.to_le_bytes()); // z
    node_payload.extend_from_slice(&0i32.to_le_bytes()); // x
    node_payload.extend_from_slice(&0i32.to_le_bytes()); // y
    node_payload.extend_from_slice(&w.to_le_bytes());
    node_payload.extend_from_slice(&h.to_le_bytes());
    node_payload.extend_from_slice(&1u32.to_le_bytes()); // slot_id = window

    let mut wire_bytes = Vec::new();
    let push_rec = |buf: &mut Vec<u8>, rtag: u8, body: &[u8]| {
        buf.extend_from_slice(&((1 + body.len()) as u32).to_le_bytes());
        buf.push(rtag);
        buf.extend_from_slice(body);
    };
    push_rec(&mut wire_bytes, tag::BEGIN, &begin.encode());
    push_rec(&mut wire_bytes, tag::BLOB, &pixels);
    let mut slot_rec = Vec::with_capacity(47);
    slot_rec.extend_from_slice(&op::SLOT_SET_BLOB.to_le_bytes());
    slot_rec.extend_from_slice(&slot_payload);
    push_rec(&mut wire_bytes, tag::OP, &slot_rec);
    let mut node_rec = Vec::with_capacity(30);
    node_rec.extend_from_slice(&op::NODE_SET_SURFACE.to_le_bytes());
    node_rec.extend_from_slice(&node_payload);
    push_rec(&mut wire_bytes, tag::OP, &node_rec);
    push_rec(&mut wire_bytes, tag::END, &1u64.to_le_bytes());

    // Confirm raw OpRecord bytes decode identically via SceneOp.
    assert!(matches!(
        OpRecord::decode(&slot_rec).unwrap().decode_scene_op().unwrap(),
        SceneOp::SlotSetBlob {
            slot_id: 1,
            width: 2,
            height: 2,
            format: PixelFormat::Xrgb8,
            ..
        }
    ));
    assert!(matches!(
        OpRecord::decode(&node_rec).unwrap().decode_scene_op().unwrap(),
        SceneOp::NodeSetSurface {
            node_id: 1,
            width: 2,
            height: 2,
            slot_id: 1,
            ..
        }
    ));

    guest.write_all(&wire_bytes).unwrap();
    guest.flush().unwrap();

    let ack = HostMessage::read_from(&mut guest).unwrap().unwrap();
    assert_eq!(
        ack,
        HostMessage::Ack(Ack::Holds {
            window: 1,
            epoch: 1,
            version: 1,
        })
    );

    GuestMessage::WindowClose { window: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();
    drop(guest);

    assert_eq!(srv.join().unwrap().unwrap(), 6);
    let ops = frescod.join().unwrap();
    assert!(ops.contains(&control::OP_WINDOW_CREATE));
    assert!(ops.contains(&control::OP_SLOT_SET));
    assert!(ops.contains(&control::OP_WINDOW_PRESENT_DAMAGE));
}

#[test]
fn bridge_server_rejects_oversized_or_corrupt_first_4_bytes() {
    for bad_len in [0u32, (MAX_RECORD_BYTES as u32) + 1, 0xDEAD_BEEF] {
        let (fc_client, _fc_server) = StdUnixStream::pair().unwrap();
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();
        let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        let srv = thread::spawn(move || {
            serve_stream(server_stream, fresco, None, FrescoBridgeConfig::default(), &stop)
        });

        guest.write_all(&bad_len.to_le_bytes()).unwrap();
        guest.flush().unwrap();

        let err = srv.join().unwrap().unwrap_err();
        drop(guest);
        assert!(
            err.contains("invalid FEN1 first record length"),
            "unexpected error for {bad_len:#x}: {err}"
        );
    }
}

/// A program that exits right after its last frame closes its end before the bridge has
/// acknowledged that frame. That is the program going away, not a bridge failure: the launcher
/// must hand back the program's own exit code.
#[test]
fn bridge_server_treats_a_guest_that_left_before_its_ack_as_gone() {
    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    fc_server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let frescod = spawn_mock_frescod(fc_server);
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

    let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
    GuestMessage::Begin(FrameBegin { window: 1, epoch: 1, base: 0, version: 1, width: 2, height: 2, features: 0 })
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::End { version: 1 }.write_to(&mut guest).unwrap();
    guest.flush().unwrap();
    // Gone before the bridge reads a byte: its ACK for END meets a closed socket.
    drop(guest);

    let stop = AtomicBool::new(false);
    let served = serve_stream(server_stream, fresco, None, FrescoBridgeConfig::default(), &stop);
    assert_eq!(served, Ok(2), "both records handled, and the closed socket is not an error");
    let _ = frescod.join().unwrap();
}

/// The other side of the same rule: only the guest's socket closing counts as the program
/// going away. If frescod's connection is gone when a frame is presented, that is a failure
/// and the launcher must say so, whatever the guest's socket is doing.
#[test]
fn bridge_server_still_fails_when_frescod_is_gone() {
    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();
    // frescod is gone before the first frame.
    drop(fc_server);

    let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
    GuestMessage::Begin(FrameBegin { window: 1, epoch: 1, base: 0, version: 1, width: 2, height: 2, features: 0 })
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::End { version: 1 }.write_to(&mut guest).unwrap();
    guest.flush().unwrap();

    // Both ways the guest's socket can be at that moment: still open, and already closed.
    let stop = AtomicBool::new(false);
    let served = serve_stream(server_stream, fresco, None, FrescoBridgeConfig::default(), &stop);
    assert!(served.is_err(), "frescod gone must be an error, got {served:?}");
    drop(guest);

    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();
    drop(fc_server);
    let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
    GuestMessage::Begin(FrameBegin { window: 1, epoch: 1, base: 0, version: 1, width: 2, height: 2, features: 0 })
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::End { version: 1 }.write_to(&mut guest).unwrap();
    guest.flush().unwrap();
    drop(guest);
    let served = serve_stream(server_stream, fresco, None, FrescoBridgeConfig::default(), &stop);
    assert!(served.is_err(), "frescod gone and the guest gone must still be an error, got {served:?}");
}
