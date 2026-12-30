use std::ffi::{CString, OsString};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream, UnixStream as StdUnixStream};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::Duration;

use aqueduct::{classes::CLASS_DISPLAY, flag, Connection as AqConn};
use fresco_protocol::{
    control, encode, AppearancePayload, WindowCreateReply, APPEARANCE_DARK, APPEARANCE_LIGHT,
};
use libc::c_char;
use peregrinus::bridge_server::{
    serve_stream, serve_stream_with_forum_menu, serve_stream_with_options, BridgeServerOptions,
    FenestraBridgeServer,
};
use peregrinus::{
    build_windows_env, peregrinus_run_bundle, resolve_theme, theme_from_appearance_scheme,
    validate_theme_name,
};
use peregrinus_bridge::{ForumMenuClient, FrescoBridgeConfig};
use peregrinus_manifest::AppearancePolicy;
use peregrinus_wire::{
    appearance_scheme, op, tag, Ack, FrameBegin, GuestMessage, HostMessage, OpRecord, PixelFormat,
    SceneOp, WindowHeader, FEATURE_APPEARANCE, FEATURE_APP_MENU, FEATURE_GLYPH_RUN, FEATURE_POPUPS,
    FEATURE_SCENE_V2, FEATURE_TEXTURE_PERSP, MAX_RECORD_BYTES, WINDOW_MAGIC,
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
    let (fc_client2, fc_server2) = StdUnixStream::pair().unwrap();
    fc_client2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    fc_server2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let frescod2 = spawn_mock_frescod(fc_server2);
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
    let _ = frescod2.join().unwrap();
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
                    } else if msg.op == control::OP_APPEARANCE {
                        let reply = encode(&AppearancePayload {
                            scheme: APPEARANCE_LIGHT,
                            high_contrast: false,
                            accent: 0,
                            text_size_milli: 1000,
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
    let pixels = [0x10u8, 0x20, 0x30, 0x00].repeat(4);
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

    let initial_ap = HostMessage::read_from(&mut guest).unwrap().unwrap();
    match initial_ap {
        HostMessage::Appearance(ap) => {
            assert_eq!(ap.scheme, appearance_scheme::LIGHT);
            assert_eq!(
                ap.host_features,
                FEATURE_SCENE_V2
                    | FEATURE_APPEARANCE
                    | FEATURE_POPUPS
                    | FEATURE_TEXTURE_PERSP
                    | FEATURE_GLYPH_RUN
            );
        }
        other => panic!("expected initial HostMessage::Appearance before Ack, got {other:?}"),
    }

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

        guest.write_all(&bad_len.to_le_bytes()).unwrap();
        guest.flush().unwrap();

        let err = srv.join().unwrap().unwrap_err();
        drop(guest);
        let _ = frescod.join().unwrap();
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

#[derive(Clone, Copy)]
enum MockAppearanceReply {
    Scheme(u32),
    Corrupt,
    DropEof,
}

fn spawn_mock_frescod_appearance(
    stream: StdUnixStream,
    reply_mode: MockAppearanceReply,
) -> thread::JoinHandle<Vec<u16>> {
    thread::spawn(move || {
        let mut conn = AqConn::wrap(stream).expect("mock frescod wrap");
        conn.set_cache_cap(16 * 1024 * 1024);
        let mut ops = Vec::new();
        loop {
            match conn.recv_message() {
                Ok(msg) => {
                    ops.push(msg.op);
                    if msg.op == control::OP_APPEARANCE {
                        match reply_mode {
                            MockAppearanceReply::Scheme(scheme) => {
                                let reply = encode(&AppearancePayload {
                                    scheme,
                                    high_contrast: false,
                                    accent: 0,
                                    text_size_milli: 1000,
                                })
                                .unwrap();
                                let _ = conn.send_message(
                                    CLASS_DISPLAY,
                                    msg.op,
                                    flag::IS_RESPONSE,
                                    &reply,
                                );
                            }
                            MockAppearanceReply::Corrupt => {
                                // Truncated/invalid postcard payload for AppearancePayload.
                                let _ = conn.send_message(
                                    CLASS_DISPLAY,
                                    msg.op,
                                    flag::IS_RESPONSE,
                                    &[0xFF, 0xFF],
                                );
                            }
                            MockAppearanceReply::DropEof => break,
                        }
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

fn mock_fresco_pair(
    reply_mode: MockAppearanceReply,
) -> (fresco_client::Connection, thread::JoinHandle<Vec<u16>>) {
    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    fc_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let handle = spawn_mock_frescod_appearance(fc_server, reply_mode);
    let conn = fresco_client::Connection::wrap(fc_client).unwrap();
    (conn, handle)
}

#[test]
fn appearance_resolution_precedence_matrix_with_mock_frescod() {
    assert_eq!(theme_from_appearance_scheme(APPEARANCE_LIGHT), "atrium-light");
    assert_eq!(theme_from_appearance_scheme(APPEARANCE_DARK), "atrium-dark");
    assert_eq!(theme_from_appearance_scheme(2), "atrium-light");
    assert_eq!(theme_from_appearance_scheme(u32::MAX), "atrium-light");

    // 1. FollowSystem + no env + Dark frescod -> "atrium-dark" (queries OP_APPEARANCE).
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(APPEARANCE_DARK));
        let theme = resolve_theme(AppearancePolicy::FollowSystem, None, Some(&mut conn));
        assert_eq!(theme, "atrium-dark");
        drop(conn);
        assert_eq!(srv.join().unwrap(), vec![control::OP_APPEARANCE]);
    }

    // 2. FollowSystem + no env + Light frescod -> "atrium-light".
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(APPEARANCE_LIGHT));
        let theme = resolve_theme(AppearancePolicy::FollowSystem, None, Some(&mut conn));
        assert_eq!(theme, "atrium-light");
        drop(conn);
        assert_eq!(srv.join().unwrap(), vec![control::OP_APPEARANCE]);
    }

    // 3. FollowSystem + no env + unknown scheme -> safe fallback "atrium-light".
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(42));
        let theme = resolve_theme(AppearancePolicy::FollowSystem, None, Some(&mut conn));
        assert_eq!(theme, "atrium-light");
        drop(conn);
        assert_eq!(srv.join().unwrap(), vec![control::OP_APPEARANCE]);
    }

    // 4. FollowSystem + no env + frescod EOF -> safe fallback "atrium-light".
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::DropEof);
        let theme = resolve_theme(AppearancePolicy::FollowSystem, None, Some(&mut conn));
        assert_eq!(theme, "atrium-light");
        drop(conn);
        assert_eq!(srv.join().unwrap(), vec![control::OP_APPEARANCE]);
    }

    // 5. FollowSystem + no env + corrupt postcard reply -> safe fallback "atrium-light".
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Corrupt);
        let theme = resolve_theme(AppearancePolicy::FollowSystem, None, Some(&mut conn));
        assert_eq!(theme, "atrium-light");
        drop(conn);
        assert_eq!(srv.join().unwrap(), vec![control::OP_APPEARANCE]);
    }

    // 6. FollowSystem + valid env override ("atrium-light") overrides Dark frescod (no RPC).
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(APPEARANCE_DARK));
        let theme = resolve_theme(
            AppearancePolicy::FollowSystem,
            Some("atrium-light"),
            Some(&mut conn),
        );
        assert_eq!(theme, "atrium-light");
        drop(conn);
        assert!(srv.join().unwrap().is_empty());
    }

    // 7. FollowSystem + valid env override ("atrium-dark") overrides Light frescod (no RPC).
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(APPEARANCE_LIGHT));
        let theme = resolve_theme(
            AppearancePolicy::FollowSystem,
            Some("atrium-dark"),
            Some(&mut conn),
        );
        assert_eq!(theme, "atrium-dark");
        drop(conn);
        assert!(srv.join().unwrap().is_empty());
    }

    // 8. FollowSystem + invalid env override falls through to Dark frescod.
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(APPEARANCE_DARK));
        let theme = resolve_theme(
            AppearancePolicy::FollowSystem,
            Some("bogus-theme"),
            Some(&mut conn),
        );
        assert_eq!(theme, "atrium-dark");
        drop(conn);
        assert_eq!(srv.join().unwrap(), vec![control::OP_APPEARANCE]);
    }

    // 9. LightOnly overrides BOTH env ("atrium-dark") AND Dark frescod (no RPC).
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(APPEARANCE_DARK));
        let theme = resolve_theme(
            AppearancePolicy::LightOnly,
            Some("atrium-dark"),
            Some(&mut conn),
        );
        assert_eq!(theme, "atrium-light");
        drop(conn);
        assert!(srv.join().unwrap().is_empty());
    }

    // 10. LightOnly + no env + Dark frescod -> "atrium-light" (no RPC).
    {
        let (mut conn, srv) = mock_fresco_pair(MockAppearanceReply::Scheme(APPEARANCE_DARK));
        let theme = resolve_theme(AppearancePolicy::LightOnly, None, Some(&mut conn));
        assert_eq!(theme, "atrium-light");
        drop(conn);
        assert!(srv.join().unwrap().is_empty());
    }

    // 11. FollowSystem + no env + no fresco connection -> "atrium-light".
    assert_eq!(
        resolve_theme(AppearancePolicy::FollowSystem, None, None),
        "atrium-light"
    );
}

#[test]
fn bridge_server_attaches_forum_menu_client_and_handles_absent_socket() {
    let dir = tempfile::tempdir().unwrap();

    // Absent socket yields None and bridge operates cleanly with forum_menu = None.
    assert!(ForumMenuClient::try_connect_path(&dir.path().join("absent.sock")).is_none());
    {
        let (fc_client, _fc_server) = StdUnixStream::pair().unwrap();
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();
        let srv = FenestraBridgeServer::start_with_forum_menu(
            dir.path(),
            fresco,
            None,
            None,
            FrescoBridgeConfig::default(),
        )
        .unwrap();
        assert_eq!(srv.finish().unwrap(), 0);
    }

    // Connected mock forum-status.sock through FenestraBridgeServer::start_with_forum_menu.
    {
        let forum_sock = dir.path().join("fm1.sock");
        let listener = UnixListener::bind(&forum_sock).unwrap();
        let (tx_accepted, rx_accepted) = mpsc::channel::<()>();
        let forum_srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            tx_accepted.send(()).unwrap();
            let mut buf = [0u8; 16];
            // Wait until bridge drops ForumMenuClient on session end.
            use std::io::Read as _;
            s.read(&mut buf).unwrap()
        });

        let fm = ForumMenuClient::try_connect_path(&forum_sock).expect("connect mock forum");
        assert!(fm.is_available());
        rx_accepted
            .recv_timeout(Duration::from_secs(2))
            .expect("forum accepted");

        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        fc_server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let frescod = spawn_mock_frescod(fc_server);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let srv = FenestraBridgeServer::start_with_forum_menu(
            dir.path(),
            fresco,
            None,
            Some(fm),
            FrescoBridgeConfig::default(),
        )
        .unwrap();
        let mut guest = UnixStream::connect(srv.sock_path()).unwrap();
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

        assert_eq!(srv.finish().unwrap(), 1);
        assert_eq!(forum_srv.join().unwrap(), 0);
        let _ = frescod.join().unwrap();
    }

    // Connected mock forum-status.sock through serve_stream_with_forum_menu.
    {
        let forum_sock = dir.path().join("fm2.sock");
        let listener = UnixListener::bind(&forum_sock).unwrap();
        let forum_srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut buf = [0u8; 16];
            use std::io::Read as _;
            s.read(&mut buf).unwrap()
        });

        let fm = ForumMenuClient::try_connect_path(&forum_sock).expect("connect mock forum");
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
            serve_stream_with_forum_menu(
                server_stream,
                fresco,
                None,
                Some(fm),
                FrescoBridgeConfig::default(),
                &stop,
            )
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
        assert_eq!(forum_srv.join().unwrap(), 0);
        let _ = frescod.join().unwrap();
    }
}

fn spawn_mock_frescod_with_appearance_events(
    stream: StdUnixStream,
    initial: AppearancePayload,
    ev_rx: mpsc::Receiver<AppearancePayload>,
) -> thread::JoinHandle<Vec<u16>> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    thread::spawn(move || {
        let mut conn = AqConn::wrap(stream).expect("mock frescod wrap");
        conn.set_cache_cap(16 * 1024 * 1024);
        let mut ops = Vec::new();
        loop {
            while let Ok(ap) = ev_rx.try_recv() {
                let payload = encode(&ap).expect("encode EV_APPEARANCE_CHANGED");
                let _ = conn.send_message(
                    CLASS_DISPLAY,
                    control::EV_APPEARANCE_CHANGED,
                    flag::ASYNC_EVENT,
                    &payload,
                );
            }
            match conn.recv_message() {
                Ok(msg) => {
                    ops.push(msg.op);
                    if msg.op == control::OP_APPEARANCE {
                        let reply = encode(&initial).expect("encode OP_APPEARANCE");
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
fn fenestra_bridge_server_pushes_initial_appearance_and_host_features_on_connect() {
    let dir = tempfile::tempdir().unwrap();
    let dark_initial = AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: true,
        accent: 0x009E_6628,
        text_size_milli: 1250,
    };

    // Case A: Freshly connected guest (0 guest bytes sent) without ForumMenuClient immediately
    // receives TAG_APPEARANCE (0x84) with Dark scheme, exact fields, and no FEATURE_APP_MENU.
    {
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_ev_tx, ev_rx) = mpsc::channel();
        let frescod = spawn_mock_frescod_with_appearance_events(fc_server, dark_initial, ev_rx);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let srv = FenestraBridgeServer::start_with_options(
            dir.path(),
            fresco,
            FrescoBridgeConfig::default(),
            BridgeServerOptions::default(),
        )
        .unwrap();

        let mut guest = UnixStream::connect(srv.sock_path()).unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        match HostMessage::read_from(&mut guest).unwrap().unwrap() {
            HostMessage::Appearance(ap) => {
                assert_eq!(ap.scheme, appearance_scheme::DARK);
                assert!(ap.high_contrast);
                assert_eq!(ap.accent, 0x009E_6628);
                assert_eq!(ap.text_size_milli, 1250);
                assert_eq!(
                    ap.host_features,
                    FEATURE_SCENE_V2
                        | FEATURE_APPEARANCE
                        | FEATURE_POPUPS
                        | FEATURE_TEXTURE_PERSP
                        | FEATURE_GLYPH_RUN
                );
                assert_eq!(ap.host_features & FEATURE_APP_MENU, 0);
            }
            other => panic!("expected connect-time HostMessage::Appearance, got {other:?}"),
        }
        drop(guest);
        assert_eq!(srv.finish().unwrap(), 0);
        let ops = frescod.join().unwrap();
        assert!(ops.contains(&control::OP_APPEARANCE));
    }

    // Case B: Freshly connected guest (0 guest bytes sent) WITH live ForumMenuClient receives
    // TAG_APPEARANCE advertising FEATURE_APP_MENU.
    {
        let forum_sock = dir.path().join("fm_connect.sock");
        let listener = UnixListener::bind(&forum_sock).unwrap();
        let forum_srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut buf = [0u8; 16];
            use std::io::Read as _;
            s.read(&mut buf).unwrap()
        });
        let fm = ForumMenuClient::try_connect_path(&forum_sock).expect("connect mock forum");

        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_ev_tx, ev_rx) = mpsc::channel();
        let frescod = spawn_mock_frescod_with_appearance_events(fc_server, dark_initial, ev_rx);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let srv = FenestraBridgeServer::start_with_options(
            dir.path(),
            fresco,
            FrescoBridgeConfig::default(),
            BridgeServerOptions {
                forum_menu: Some(fm),
                ..BridgeServerOptions::default()
            },
        )
        .unwrap();

        let mut guest = UnixStream::connect(srv.sock_path()).unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        match HostMessage::read_from(&mut guest).unwrap().unwrap() {
            HostMessage::Appearance(ap) => {
                assert_eq!(ap.scheme, appearance_scheme::DARK);
                assert_ne!(
                    ap.host_features & FEATURE_APP_MENU,
                    0,
                    "live ForumMenuClient must advertise FEATURE_APP_MENU"
                );
            }
            other => panic!("expected connect-time HostMessage::Appearance, got {other:?}"),
        }
        drop(guest);
        assert_eq!(srv.finish().unwrap(), 0);
        assert_eq!(forum_srv.join().unwrap(), 0);
        let _ = frescod.join().unwrap();
    }
}

#[test]
fn fenestra_bridge_server_force_light_only_clamps_initial_and_live_dark_appearance() {
    let initial_dark = AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0x009E_6628,
        text_size_milli: 1100,
    };
    let live_dark = AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: true,
        accent: 0x0011_2233,
        text_size_milli: 1500,
    };

    // Clamped case: force_light_only = true clamps both initial Dark and live EV_APPEARANCE_CHANGED(DARK).
    {
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (ev_tx, ev_rx) = mpsc::channel();
        let frescod = spawn_mock_frescod_with_appearance_events(fc_server, initial_dark, ev_rx);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let stop = AtomicBool::new(false);
        let srv = thread::spawn(move || {
            serve_stream_with_options(
                server_stream,
                fresco,
                FrescoBridgeConfig::default(),
                BridgeServerOptions {
                    force_light_only: true,
                    push_initial_appearance: true,
                    ..BridgeServerOptions::default()
                },
                &stop,
            )
        });

        match HostMessage::read_from(&mut guest).unwrap().unwrap() {
            HostMessage::Appearance(ap) => {
                assert_eq!(ap.scheme, appearance_scheme::LIGHT);
                assert!(!ap.high_contrast);
                assert_eq!(ap.accent, 0x009E_6628);
                assert_eq!(ap.text_size_milli, 1100);
            }
            other => panic!("expected clamped initial Appearance, got {other:?}"),
        }

        // Inject live EV_APPEARANCE_CHANGED(DARK) while guest has sent 0 bytes (pre-preamble wait).
        ev_tx.send(live_dark).unwrap();
        match HostMessage::read_from(&mut guest).unwrap().unwrap() {
            HostMessage::Appearance(ap) => {
                assert_eq!(ap.scheme, appearance_scheme::LIGHT);
                assert!(ap.high_contrast);
                assert_eq!(ap.accent, 0x0011_2233);
                assert_eq!(ap.text_size_milli, 1500);
            }
            other => panic!("expected clamped live Appearance, got {other:?}"),
        }

        drop(guest);
        assert_eq!(srv.join().unwrap().unwrap(), 0);
        let _ = frescod.join().unwrap();
    }

    // Positive control: force_light_only = false forwards live EV_APPEARANCE_CHANGED(DARK) unclamped.
    {
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (ev_tx, ev_rx) = mpsc::channel();
        let initial_light = AppearancePayload {
            scheme: APPEARANCE_LIGHT,
            high_contrast: false,
            accent: 0,
            text_size_milli: 1000,
        };
        let frescod = spawn_mock_frescod_with_appearance_events(fc_server, initial_light, ev_rx);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let stop = AtomicBool::new(false);
        let srv = thread::spawn(move || {
            serve_stream_with_options(
                server_stream,
                fresco,
                FrescoBridgeConfig::default(),
                BridgeServerOptions {
                    force_light_only: false,
                    push_initial_appearance: true,
                    ..BridgeServerOptions::default()
                },
                &stop,
            )
        });

        match HostMessage::read_from(&mut guest).unwrap().unwrap() {
            HostMessage::Appearance(ap) => assert_eq!(ap.scheme, appearance_scheme::LIGHT),
            other => panic!("expected initial LIGHT Appearance, got {other:?}"),
        }

        ev_tx.send(live_dark).unwrap();
        match HostMessage::read_from(&mut guest).unwrap().unwrap() {
            HostMessage::Appearance(ap) => {
                assert_eq!(ap.scheme, appearance_scheme::DARK);
                assert!(ap.high_contrast);
                assert_eq!(ap.accent, 0x0011_2233);
                assert_eq!(ap.text_size_milli, 1500);
            }
            other => panic!("expected unclamped live DARK Appearance, got {other:?}"),
        }

        drop(guest);
        assert_eq!(srv.join().unwrap().unwrap(), 0);
        let _ = frescod.join().unwrap();
    }
}

fn wait_until_unread_record_queued(guest: &UnixStream, expected_tag: u8) {
    use std::os::fd::AsRawFd;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut peek = [0u8; 5];
    loop {
        let now = std::time::Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for unread host->guest record tag {expected_tag:#x}"
        );
        let remain_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(50) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: guest.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack-allocated `libc::pollfd` of length 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, remain_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("poll guest socket: {err}");
        }
        if rc == 0 {
            continue;
        }
        // SAFETY: `peek` is a valid 5-byte writable buffer; `MSG_PEEK | MSG_DONTWAIT`
        // verifies queued bytes without removing them from `guest`'s kernel recv queue.
        let n = unsafe {
            libc::recv(
                guest.as_raw_fd(),
                peek.as_mut_ptr().cast::<libc::c_void>(),
                peek.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            panic!("recv(MSG_PEEK) on guest socket: {err}");
        }
        if (n as usize) >= peek.len() {
            assert_eq!(
                peek[4], expected_tag,
                "expected queued host->guest tag {expected_tag:#x}, got {:#x}",
                peek[4]
            );
            return;
        }
    }
}

#[test]
fn bridge_server_handles_record_boundary_connreset_with_unread_host_records() {
    // Case 1: Pre-preamble ECONNRESET with unread TAG_APPEARANCE -> Ok(0).
    {
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let frescod = spawn_mock_frescod(fc_server);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let (guest, server_stream) = StdUnixStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        let srv = thread::spawn(move || {
            serve_stream(
                server_stream,
                fresco,
                None,
                FrescoBridgeConfig::default(),
                &stop,
            )
        });

        wait_until_unread_record_queued(&guest, tag::APPEARANCE);
        drop(guest);

        assert_eq!(srv.join().unwrap(), Ok(0));
        let _ = frescod.join().unwrap();
    }

    // Case 2: Post-WindowHeader + WindowClose ECONNRESET with unread TAG_APPEARANCE -> Ok(1).
    {
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let frescod = spawn_mock_frescod(fc_server);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        let srv = thread::spawn(move || {
            serve_stream(
                server_stream,
                fresco,
                None,
                FrescoBridgeConfig::default(),
                &stop,
            )
        });

        wait_until_unread_record_queued(&guest, tag::APPEARANCE);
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

        assert_eq!(srv.join().unwrap(), Ok(1));
        let _ = frescod.join().unwrap();
    }

    // Case 3: Clean app exit after Begin + End with unread ACK in guest recv buffer -> Ok(2).
    {
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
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
                FrescoBridgeConfig::default(),
                &stop,
            )
        });

        assert!(matches!(
            HostMessage::read_from(&mut guest).unwrap(),
            Some(HostMessage::Appearance(_))
        ));
        GuestMessage::Begin(FrameBegin {
            window: 1,
            epoch: 1,
            base: 0,
            version: 1,
            width: 2,
            height: 2,
            features: 0,
        })
        .write_to(&mut guest)
        .unwrap();
        GuestMessage::End { version: 1 }
            .write_to(&mut guest)
            .unwrap();
        guest.flush().unwrap();

        wait_until_unread_record_queued(&guest, tag::ACK);
        drop(guest);

        assert_eq!(srv.join().unwrap(), Ok(2));
        let _ = frescod.join().unwrap();
    }
}

#[test]
fn bridge_server_rejects_mid_record_truncation_even_with_unread_host_records() {
    let run_truncation_case = |payload: Vec<u8>, label: &str| {
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let frescod = spawn_mock_frescod(fc_server);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        let srv = thread::spawn(move || {
            serve_stream(
                server_stream,
                fresco,
                None,
                FrescoBridgeConfig::default(),
                &stop,
            )
        });

        wait_until_unread_record_queued(&guest, tag::APPEARANCE);
        guest.write_all(&payload).unwrap();
        guest.flush().unwrap();
        drop(guest);

        let res = srv.join().unwrap();
        assert!(
            res.is_err(),
            "truncation case '{label}' must fail closed, got {res:?}"
        );
        let _ = frescod.join().unwrap();
    };

    // 4a: Pre-preamble partial 2-byte prefix.
    run_truncation_case(vec![0x05u8, 0x00], "pre-preamble 2B prefix");

    // 4b: Pre-preamble valid 4-byte length + truncated body (missing 2 bytes).
    let mut case_4b = Vec::new();
    case_4b.extend_from_slice(&5u32.to_le_bytes());
    case_4b.extend_from_slice(&[tag::WINDOW_CLOSE, 0x01, 0x00]);
    run_truncation_case(case_4b, "pre-preamble truncated body");

    // 4c: Pre-preamble truncated WindowHeader (8 of 16 bytes).
    let mut case_4c = Vec::new();
    case_4c.extend_from_slice(&WINDOW_MAGIC.to_le_bytes());
    case_4c.extend_from_slice(&[0u8; 4]);
    run_truncation_case(case_4c, "pre-preamble truncated WindowHeader");

    // 4d: Main-loop partial 2-byte prefix after full WindowHeader.
    let mut case_4d = Vec::new();
    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut case_4d)
    .unwrap();
    case_4d.extend_from_slice(&[0x05u8, 0x00]);
    run_truncation_case(case_4d, "main-loop 2B prefix");

    // 4e: Main-loop valid 4-byte length + truncated body after full WindowHeader.
    let mut case_4e = Vec::new();
    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut case_4e)
    .unwrap();
    case_4e.extend_from_slice(&5u32.to_le_bytes());
    case_4e.extend_from_slice(&[tag::WINDOW_CLOSE, 0x01]);
    run_truncation_case(case_4e, "main-loop truncated body");
}

#[test]
fn t5_a_b1_bridge_server_defers_mid_frame_popup_dismissed_until_end() {
    use fresco_protocol::{FontOpenResponse, PopupDismissedEvent};
    use peregrinus_wire::{
        popup_align, popup_dismiss, popup_side, FontOpen, OpRecord, PopupEvent, PopupOpen, SceneOp,
        FEATURE_SCENE_V2,
    };

    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    fc_server
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();

    let (ev_tx, ev_rx) = mpsc::channel::<(u16, Vec<u8>)>();
    let (ev_sent_tx, ev_sent_rx) = mpsc::channel::<()>();
    let (popup_tx, popup_rx) = mpsc::channel::<u32>();
    let (node_set_tx, node_set_rx) = mpsc::channel::<()>();
    let frescod = thread::spawn(move || {
        let mut conn = AqConn::wrap(fc_server).unwrap();
        let mut next_win = 10u32;
        loop {
            while let Ok((op, payload)) = ev_rx.try_recv() {
                let _ = conn.send_message(CLASS_DISPLAY, op, flag::ASYNC_EVENT, &payload);
                let _ = ev_sent_tx.send(());
            }
            match conn.recv_message() {
                Ok(msg) => match msg.op {
                    control::OP_APPEARANCE => {
                        let reply = encode(&AppearancePayload {
                            scheme: APPEARANCE_LIGHT,
                            high_contrast: false,
                            accent: 0,
                            text_size_milli: 1000,
                        })
                        .unwrap();
                        let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                    }
                    control::OP_WINDOW_CREATE | control::OP_POPUP_CREATE => {
                        let id = next_win;
                        next_win += 1;
                        if msg.op == control::OP_POPUP_CREATE {
                            let _ = popup_tx.send(id);
                        }
                        let reply = encode(&WindowCreateReply {
                            window_id: id,
                            scale_milli: 1000,
                        })
                        .unwrap();
                        let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                    }
                    control::OP_FONT_OPEN => {
                        let reply = encode(&FontOpenResponse {
                            font_id: 100,
                            units_per_em: 1000,
                            ascent_units: 800,
                            descent_units: -200,
                            mono_advance_units: 0,
                        })
                        .unwrap();
                        let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                    }
                    control::OP_SCENE_NODE_SET => {
                        let _ = node_set_tx.send(());
                    }
                    _ => {}
                },
                Err(e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    });

    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();
    let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
    guest
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let stop = AtomicBool::new(false);

    let srv = thread::spawn(move || {
        serve_stream_with_options(
            server_stream,
            fresco,
            FrescoBridgeConfig::default(),
            BridgeServerOptions::default(),
            &stop,
        )
    });

    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::Appearance(_))
    ));

    // Create parent window 1 and popup 100.
    GuestMessage::Begin(FrameBegin {
        window: 1,
        epoch: 1,
        base: 0,
        version: 1,
        width: 640,
        height: 480,
        features: FEATURE_SCENE_V2,
    })
    .write_to(&mut guest)
    .unwrap();
    GuestMessage::End { version: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();
    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::Ack(Ack::Holds {
            window: 1,
            version: 1,
            ..
        }))
    ));

    GuestMessage::PopupOpen(PopupOpen {
        popup_id: 100,
        parent_window: 1,
        anchor: [10.0, 20.0, 40.0, 24.0],
        side: popup_side::BELOW,
        align: popup_align::START,
        width: 160,
        height: 120,
        grab: true,
    })
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();
    let popup_fresco_id = popup_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("expected OP_POPUP_CREATE");

    // Start popup frame, send first Op, and send a mid-frame FontOpen RPC (which uncorks
    // OP_SCENE_FRAME_BEGIN + OP_SCENE_NODE_SET to mock frescod while active_frame_window
    // stays Some(100), i.e., bridge.has_active_frame() == true).
    GuestMessage::Begin(FrameBegin {
        window: 100,
        epoch: 1,
        base: 0,
        version: 1,
        width: 160,
        height: 120,
        features: FEATURE_SCENE_V2,
    })
    .write_to(&mut guest)
    .unwrap();
    let op1 = SceneOp::NodeSetRectRounded {
        node_id: 1,
        z: 0,
        x: 0.0,
        y: 0.0,
        w: 160.0,
        h: 120.0,
        radius: 8.0,
        rgba: [255, 255, 255, 255],
    };
    let encoded1 = op1.encode().unwrap();
    GuestMessage::Op(OpRecord::decode(&encoded1).unwrap())
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: "Inter".to_owned(),
    })
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();

    // Deterministic mid-frame sync barrier: observing OP_SCENE_NODE_SET and FontReply proves
    // the server thread has processed Begin(100) + Op(1) + FontOpen and has
    // bridge.has_active_frame() == true.
    node_set_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("expected first OP_SCENE_NODE_SET while popup frame is active");
    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::FontReply(r)) if r.req_id == 1 && r.font_id == 100
    ));

    // Only now inject EV_POPUP_DISMISSED onto the Aqueduct socket, wait for mock frescod
    // to write it, and allow several POLL_SLICE_MS ticks while the frame stays open.
    let dismissed = encode(&PopupDismissedEvent {
        window_id: popup_fresco_id,
        reason: popup_dismiss::PRESS_OUTSIDE,
    })
    .unwrap();
    ev_tx
        .send((control::EV_POPUP_DISMISSED, dismissed))
        .unwrap();
    ev_sent_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("expected mock frescod to write EV_POPUP_DISMISSED");
    thread::sleep(Duration::from_millis(35));

    // Send a second Op + End(v=1) to complete the active popup frame.
    let op2 = SceneOp::NodeSetRectRounded {
        node_id: 2,
        z: 1,
        x: 4.0,
        y: 4.0,
        w: 152.0,
        h: 28.0,
        radius: 4.0,
        rgba: [240, 240, 240, 255],
    };
    let encoded2 = op2.encode().unwrap();
    GuestMessage::Op(OpRecord::decode(&encoded2).unwrap())
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::End { version: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();

    node_set_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("expected second OP_SCENE_NODE_SET on live popup frame before dismissal");

    // Ack must arrive first, followed by PopupEvent::Dismissed once the frame completes.
    let first = HostMessage::read_from(&mut guest)
        .unwrap()
        .expect("expected Ack");
    assert!(
        matches!(
            first,
            HostMessage::Ack(Ack::Holds {
                window: 100,
                version: 1,
                ..
            })
        ),
        "expected Ack(100, v=1) before PopupDismissed, got {first:?}"
    );
    let second = HostMessage::read_from(&mut guest)
        .unwrap()
        .expect("expected PopupEvent::Dismissed");
    assert!(
        matches!(
            second,
            HostMessage::PopupEvent(PopupEvent::Dismissed {
                popup_id: 100,
                reason: popup_dismiss::PRESS_OUTSIDE,
            })
        ),
        "expected PopupEvent::Dismissed(100), got {second:?}"
    );

    drop(guest);
    let res = srv.join().unwrap();
    assert_eq!(
        res,
        Ok(8),
        "serve_stream_with_options must complete cleanly despite mid-frame PopupDismissed"
    );
    let _ = frescod.join();
}

#[test]
fn t5_a_b4_bridge_server_fails_closed_on_frescod_poll_error() {
    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    fc_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // Mock frescod answers OP_APPEARANCE and then immediately disconnects while guest stays open.
    let frescod = thread::spawn(move || {
        let mut conn = AqConn::wrap(fc_server).unwrap();
        if let Ok(msg) = conn.recv_message() {
            if msg.op == control::OP_APPEARANCE {
                let reply = encode(&AppearancePayload {
                    scheme: APPEARANCE_LIGHT,
                    high_contrast: false,
                    accent: 0,
                    text_size_milli: 1000,
                })
                .unwrap();
                let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
            }
        }
        // Drop conn -> EOF on frescod socket.
    });

    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();
    let (mut guest, server_stream) = StdUnixStream::pair().unwrap();
    guest
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let stop = AtomicBool::new(false);

    let srv = thread::spawn(move || {
        serve_stream_with_options(
            server_stream,
            fresco,
            FrescoBridgeConfig::default(),
            BridgeServerOptions::default(),
            &stop,
        )
    });

    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::Appearance(_))
    ));
    let _ = frescod.join();
    // Send a WindowHeader so the server enters the main poll loop and detects the closed frescod.
    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();

    let err = srv
        .join()
        .unwrap()
        .expect_err("serve_stream_with_options must fail closed when frescod drops");
    assert!(
        err.contains("poll frescod events"),
        "expected poll frescod events error, got: {err}"
    );
    drop(guest);
}


