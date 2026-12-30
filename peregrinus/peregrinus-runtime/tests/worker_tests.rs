use std::ffi::{CString, OsString};
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream as StdUnixStream};
use std::path::PathBuf;
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::Duration;

use aqueduct::{classes::CLASS_DISPLAY, flag, Connection as AqConn};
use fresco_protocol::{
    control, encode, AppearancePayload, WindowCreateReply, APPEARANCE_DARK, APPEARANCE_LIGHT,
};
use libc::c_char;
use peregrinus::worker::{
    encode_worker_init, read_worker_init, run_worker_bridge_parent_gui_with_clients,
    run_worker_bridge_parent_gui_with_fresco, run_worker_entry, write_worker_init,
    WorkerEngineMode, WorkerInit, MAX_WORKER_INIT_ARGS, MAX_WORKER_INIT_ARG_BYTES,
    MAX_WORKER_INIT_BYTES, WORKER_INIT_MAGIC, WORKER_INIT_VERSION,
};
use peregrinus::{peregrinus_run_worker, run_bundle_path};
use peregrinus_bridge::ForumMenuClient;
use peregrinus_manifest::PeregrinusManifest;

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

fn locate_vaahana_worker_bin() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let launch_dir = manifest_dir.parent()?.join("peregrinus-launch");
    for profile in ["debug", "release"] {
        let candidate = launch_dir.join("target").join(profile).join("vaahana-worker");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[test]
fn pgw1_validation_accepts_valid_and_rejects_hostile_frames() {
    // Valid round-trips.
    for (engine, theme, args) in [
        (
            WorkerEngineMode::Mock,
            Some("atrium-light".to_owned()),
            vec!["--flag".to_owned(), "val".to_owned()],
        ),
        (
            WorkerEngineMode::Engine,
            Some("atrium-dark".to_owned()),
            Vec::new(),
        ),
        (WorkerEngineMode::Mock, None, vec!["--ok".to_owned()]),
    ] {
        let init = WorkerInit {
            engine,
            theme,
            args,
        };
        let encoded = encode_worker_init(&init).unwrap();
        let decoded = read_worker_init(&mut Cursor::new(&encoded)).unwrap();
        assert_eq!(decoded, init);
    }

    // Bad magic.
    let mut bad_magic = encode_worker_init(&WorkerInit {
        engine: WorkerEngineMode::Mock,
        theme: None,
        args: Vec::new(),
    })
    .unwrap();
    bad_magic[0..4].copy_from_slice(b"BAD1");
    assert!(read_worker_init(&mut Cursor::new(&bad_magic))
        .unwrap_err()
        .contains("magic"));

    // Unsupported version.
    let mut bad_ver = encode_worker_init(&WorkerInit {
        engine: WorkerEngineMode::Mock,
        theme: None,
        args: Vec::new(),
    })
    .unwrap();
    bad_ver[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert!(read_worker_init(&mut Cursor::new(&bad_ver))
        .unwrap_err()
        .contains("version"));

    // Zero-length and oversized declared lengths (rejected before allocation).
    for bad_len in [0u32, (MAX_WORKER_INIT_BYTES as u32) + 1, 0xDEAD_BEEF] {
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&WORKER_INIT_MAGIC);
        hdr.extend_from_slice(&WORKER_INIT_VERSION.to_le_bytes());
        hdr.extend_from_slice(&bad_len.to_le_bytes());
        assert!(
            read_worker_init(&mut Cursor::new(&hdr)).is_err(),
            "must reject len {bad_len:#x}"
        );
    }

    // Truncated payload.
    let mut trunc = Vec::new();
    trunc.extend_from_slice(&WORKER_INIT_MAGIC);
    trunc.extend_from_slice(&WORKER_INIT_VERSION.to_le_bytes());
    trunc.extend_from_slice(&100u32.to_le_bytes());
    trunc.extend_from_slice(b"{\"engine\":\"mock\"}");
    assert!(read_worker_init(&mut Cursor::new(&trunc)).is_err());

    // Unknown JSON key rejected by deny_unknown_fields.
    let unknown_json = br#"{"engine":"mock","sneaky":true}"#;
    let mut unknown_frame = Vec::new();
    unknown_frame.extend_from_slice(&WORKER_INIT_MAGIC);
    unknown_frame.extend_from_slice(&WORKER_INIT_VERSION.to_le_bytes());
    unknown_frame.extend_from_slice(&(unknown_json.len() as u32).to_le_bytes());
    unknown_frame.extend_from_slice(unknown_json);
    assert!(read_worker_init(&mut Cursor::new(&unknown_frame)).is_err());

    // Invalid theme allowlist rejections (both encode and decode).
    for bad_theme in ["dark", "atrium-blue", "ATRIUM-DARK", "atrium-light\0", ""] {
        let bad_init = WorkerInit {
            engine: WorkerEngineMode::Mock,
            theme: Some(bad_theme.to_owned()),
            args: Vec::new(),
        };
        assert!(encode_worker_init(&bad_init).is_err());

        let json = serde_json::to_vec(&bad_init).unwrap();
        let mut frame = Vec::new();
        frame.extend_from_slice(&WORKER_INIT_MAGIC);
        frame.extend_from_slice(&WORKER_INIT_VERSION.to_le_bytes());
        frame.extend_from_slice(&(json.len() as u32).to_le_bytes());
        frame.extend_from_slice(&json);
        assert!(read_worker_init(&mut Cursor::new(&frame)).is_err());
    }

    // NUL byte in arg rejected.
    let nul_init = WorkerInit {
        engine: WorkerEngineMode::Mock,
        theme: None,
        args: vec!["bad\0arg".to_owned()],
    };
    assert!(encode_worker_init(&nul_init).is_err());
    let nul_json = serde_json::to_vec(&nul_init).unwrap();
    let mut nul_frame = Vec::new();
    nul_frame.extend_from_slice(&WORKER_INIT_MAGIC);
    nul_frame.extend_from_slice(&WORKER_INIT_VERSION.to_le_bytes());
    nul_frame.extend_from_slice(&(nul_json.len() as u32).to_le_bytes());
    nul_frame.extend_from_slice(&nul_json);
    assert!(read_worker_init(&mut Cursor::new(&nul_frame)).is_err());

    // Single arg > 32 KiB rejected.
    let long_arg = WorkerInit {
        engine: WorkerEngineMode::Mock,
        theme: None,
        args: vec!["a".repeat(MAX_WORKER_INIT_ARG_BYTES + 1)],
    };
    assert!(encode_worker_init(&long_arg).is_err());

    // > 4096 args rejected.
    let many_args = WorkerInit {
        engine: WorkerEngineMode::Mock,
        theme: None,
        args: vec!["x".to_owned(); MAX_WORKER_INIT_ARGS + 1],
    };
    assert!(encode_worker_init(&many_args).is_err());
}

#[test]
fn worker_ffi_and_entry_fail_closed_on_invalid_inputs() {
    assert_ne!(peregrinus_run_worker(std::ptr::null(), 0, std::ptr::null()), 0);
    let empty = CString::new("").unwrap();
    assert_ne!(peregrinus_run_worker(empty.as_ptr(), 0, std::ptr::null()), 0);
    let valid = CString::new("/nonexistent/peregrinus.toml").unwrap();
    assert_ne!(peregrinus_run_worker(valid.as_ptr(), -1, std::ptr::null()), 0);
    assert_ne!(peregrinus_run_worker(valid.as_ptr(), 1, std::ptr::null()), 0);
    assert_ne!(peregrinus_run_worker(valid.as_ptr(), 5000, std::ptr::null()), 0);

    if std::mem::align_of::<*const c_char>() > 1 {
        let buf = [0u8; 32];
        // SAFETY: intentionally unaligned pointer inside `buf` must be rejected before deref.
        let misaligned = unsafe { buf.as_ptr().add(1) } as *const *const c_char;
        assert_ne!(peregrinus_run_worker(valid.as_ptr(), 1, misaligned), 0);
    }

    // Worker entry must refuse manifests whose isolation is in-process.
    let dir = tempfile::tempdir().unwrap();
    let p_toml = dir.path().join("peregrinus.toml");
    fs::write(
        &p_toml,
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nisolation = \"in-process\"\nentrypoint = \"guest/app.exe\"\n",
    )
    .unwrap();
    let err = run_worker_entry(&p_toml).unwrap_err();
    assert!(err.contains("isolation = \"worker\""), "got {err}");
}

#[test]
fn local_spawn_socket_two_process_distinct_pid_and_exit_propagation() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("bin")).unwrap();
    fs::write(
        dir.path().join("atrium.toml"),
        r#"
[app]
id = "org.example.local-split"
name = "Local Split"
version = "0.1.0"
entry = "bin/launch"

[[workers]]
name = "vaahana-worker"
entry = "bin/vaahana-worker"
input = "message"
lifetime = "session"
memory = "512M"
isolation = "jail"
"#,
    )
    .unwrap();

    // Portable POSIX /bin/sh mock child: records its own OS PID, consumes PGW1
    // frame on stdin (fd 0), and echoes a PGD1 exit-code=19 frame back on fd 0.
    let pid_file = dir.path().join("child.pid");
    let worker_script = dir.path().join("bin/vaahana-worker");
    fs::write(
        &worker_script,
        format!(
            "#!/bin/sh\nexec 2>/dev/null\nprintf '%s' \"$$\" > '{}'\ndd bs=1 count=12 >/dev/null 2>&1\nprintf 'PGD1\\023\\000\\000\\000' >&0\nexit 19\n",
            pid_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&worker_script, fs::Permissions::from_mode(0o755)).unwrap();

    let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();
    let mut w = workers.spawn_socket("vaahana-worker", &[]).unwrap();

    write_worker_init(
        &mut w.sock,
        &WorkerInit {
            engine: WorkerEngineMode::Mock,
            theme: Some("atrium-dark".to_owned()),
            args: vec!["--hello".to_owned()],
        },
    )
    .unwrap();
    let _ = w.sock.shutdown(std::net::Shutdown::Write);

    let mut status = [0u8; 8];
    use std::io::Read as _;
    w.sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    w.sock.read_exact(&mut status).unwrap();
    assert_eq!(&status[0..4], b"PGD1");
    assert_eq!(i32::from_le_bytes([status[4], status[5], status[6], status[7]]), 19);
    assert_eq!(w.wait(), Some(19));

    let child_pid: u32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert_ne!(child_pid, std::process::id(), "worker must run in a separate PID");
}

#[test]
fn two_process_atrium_workers_local_cli_and_gui_fen1_with_vaahana_worker() {
    let Some(worker_bin) = locate_vaahana_worker_bin() else {
        // Only skipped if peregrinus-launch has not been built yet on a fresh checkout.
        return;
    };

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _local = EnvRestore::set("ATRIUM_WORKERS", Some("local"));
    let _engine = EnvRestore::set("PEREGRINUS_ENGINE", Some("mock"));
    let _theme = EnvRestore::set("PEREGRINUS_THEME", Some("atrium-dark"));

    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("bin")).unwrap();
    fs::create_dir_all(dir.path().join("guest")).unwrap();
    let staged_worker = dir.path().join("bin/vaahana-worker");
    fs::copy(&worker_bin, &staged_worker).unwrap();
    fs::set_permissions(&staged_worker, fs::Permissions::from_mode(0o755)).unwrap();

    let atrium_toml = r#"
[app]
id = "org.example.worker-e2e"
name = "Worker E2E"
version = "0.1.0"
entry = "bin/launch"

[capabilities]
syscalls = "app"
graphics = "fresco"

[[workers]]
name = "vaahana-worker"
entry = "bin/vaahana-worker"
input = "message"
lifetime = "session"
memory = "512M"
isolation = "jail"
"#;
    fs::write(dir.path().join("atrium.toml"), atrium_toml).unwrap();

    // 1. Mode::Cli two-process split: exit code + overlay file write propagation.
    let cli_toml = dir.path().join("peregrinus.toml");
    fs::write(
        &cli_toml,
        r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
isolation = "worker"
entrypoint = "guest/tool.exe"
args = ["--print=two-process-cli", "--write=overlay/worker-out.txt"]
"#,
    )
    .unwrap();
    let rc = run_bundle_path(&cli_toml, &["--exit=7".to_owned()]).unwrap();
    assert_eq!(rc, 7);
    assert_eq!(
        fs::read_to_string(dir.path().join("overlay/worker-out.txt")).unwrap(),
        "two-process-cli\n"
    );

    // 2. Mode::Gui two-process split: PGW1 + FEN1 handshake over socketpair against mock frescod.
    let gui_toml = dir.path().join("peregrinus.toml");
    fs::write(
        &gui_toml,
        r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
isolation = "worker"
entrypoint = "guest/app.exe"
"#,
    )
    .unwrap();
    let manifest = PeregrinusManifest::parse(&fs::read_to_string(&gui_toml).unwrap()).unwrap();
    let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();

    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    fc_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    fc_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let frescod = spawn_mock_frescod(fc_server);
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

    let code = run_worker_bridge_parent_gui_with_fresco(
        &manifest,
        &workers,
        &WorkerInit {
            engine: WorkerEngineMode::Mock,
            theme: Some("atrium-dark".to_owned()),
            args: Vec::new(),
        },
        fresco,
        None,
    )
    .unwrap();
    assert_eq!(code, 0);

    let ops = frescod.join().unwrap();
    assert!(ops.contains(&control::OP_WINDOW_CREATE));
    assert!(ops.contains(&control::OP_SLOT_SET));
    assert!(ops.contains(&control::OP_WINDOW_PRESENT_DAMAGE));

    // 3. PEREGRINUS_WORKER_IN_CHILD=1 guard runs in-process instead of re-spawning worker.
    {
        let _in_child = EnvRestore::set("PEREGRINUS_WORKER_IN_CHILD", Some("1"));
        fs::write(
            &cli_toml,
            r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
isolation = "worker"
entrypoint = "guest/tool.exe"
args = ["--print=in-child-guard", "--exit=9"]
"#,
        )
        .unwrap();
        let guard_rc = run_bundle_path(&cli_toml, &[]).unwrap();
        assert_eq!(guard_rc, 9);
    }

    // 4. Parent fails closed when worker exits non-zero without reporting CLI status.
    let bad_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(bad_dir.path().join("bin")).unwrap();
    fs::write(bad_dir.path().join("atrium.toml"), atrium_toml).unwrap();
    fs::write(
        bad_dir.path().join("peregrinus.toml"),
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nisolation = \"worker\"\nentrypoint = \"guest/tool.exe\"\n",
    )
    .unwrap();
    let crash_worker = bad_dir.path().join("bin/vaahana-worker");
    fs::write(&crash_worker, "#!/bin/sh\nexit 42\n").unwrap();
    fs::set_permissions(&crash_worker, fs::Permissions::from_mode(0o755)).unwrap();
    let err = run_bundle_path(&bad_dir.path().join("peregrinus.toml"), &[]).unwrap_err();
    assert!(err.contains("42") || err.contains("failed before reporting"), "got {err}");
}

#[cfg(feature = "vaahana-engine")]
#[test]
fn vaahana_engine_worker_gui_relay_joins_cleanly_on_early_exit() {
    let Some(worker_bin) = locate_vaahana_worker_bin() else {
        return;
    };

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _local = EnvRestore::set("ATRIUM_WORKERS", Some("local"));
    let _engine = EnvRestore::set("PEREGRINUS_ENGINE", Some("vaahana"));

    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("bin")).unwrap();
    fs::create_dir_all(dir.path().join("guest")).unwrap();
    fs::create_dir_all(dir.path().join("overlay")).unwrap();
    fs::write(dir.path().join("guest/app.exe"), b"MZ").unwrap();
    let staged_worker = dir.path().join("bin/vaahana-worker");
    fs::copy(&worker_bin, &staged_worker).unwrap();
    fs::set_permissions(&staged_worker, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        dir.path().join("atrium.toml"),
        r#"
[app]
id = "org.example.vaahana-worker-gui"
name = "Vaahana Worker GUI"
version = "0.1.0"
entry = "bin/launch"

[capabilities]
syscalls = "app"
graphics = "fresco"

[[workers]]
name = "vaahana-worker"
entry = "bin/vaahana-worker"
input = "message"
lifetime = "session"
memory = "512M"
isolation = "jail"
"#,
    )
    .unwrap();
    let toml_path = dir.path().join("peregrinus.toml");
    fs::write(
        &toml_path,
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nisolation = \"worker\"\nentrypoint = \"guest/app.exe\"\n",
    )
    .unwrap();
    let manifest = PeregrinusManifest::parse(&fs::read_to_string(&toml_path).unwrap()).unwrap();
    let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();

    let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
    let frescod = spawn_mock_frescod(fc_server);
    let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

    // On macOS host, vaahana_x86_user::run_windows_pe returns unsupported-host after the
    // relay thread is spawned; worker must exit non-zero cleanly and relay must not hang.
    let code = run_worker_bridge_parent_gui_with_fresco(
        &manifest,
        &workers,
        &WorkerInit {
            engine: WorkerEngineMode::Engine,
            theme: Some("atrium-light".to_owned()),
            args: Vec::new(),
        },
        fresco,
        None,
    )
    .unwrap();
    assert_ne!(code, 0);
    let _ = frescod.join().unwrap();
}

fn spawn_mock_frescod_with_appearance(
    stream: StdUnixStream,
    scheme: Option<u32>,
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
                        let Some(s) = scheme else { break };
                        let reply = encode(&AppearancePayload {
                            scheme: s,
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

/// Set up a temp bundle whose `bin/vaahana-worker` is a portable `/bin/sh` script that reads
/// the exact `PGW1` frame (12-byte header + LE payload length) from stdin (fd 0), dumps it
/// verbatim to `pgw1.bin`, and exits 0 cleanly without needing `peregrinus-launch` built.
fn make_pgw1_capture_bundle(appearance_line: &str) -> (tempfile::TempDir, PeregrinusManifest, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("bin")).unwrap();
    fs::write(
        dir.path().join("atrium.toml"),
        r#"
[app]
id = "org.example.pgw1-theme"
name = "PGW1 Theme"
version = "0.1.0"
entry = "bin/launch"

[[workers]]
name = "vaahana-worker"
entry = "bin/vaahana-worker"
input = "message"
lifetime = "session"
memory = "512M"
isolation = "jail"
"#,
    )
    .unwrap();

    let pgw1_out = dir.path().join("pgw1.bin");
    let worker_script = dir.path().join("bin/vaahana-worker");
    fs::write(
        &worker_script,
        format!(
            "#!/bin/sh\nset -e\nout='{}'\ndd bs=1 count=12 of=\"$out\" 2>/dev/null\nlen=$(od -An -j8 -N4 -tu1 \"$out\" | awk '{{print $1 + $2*256 + $3*65536 + $4*16777216}}')\ndd bs=1 count=\"$len\" >> \"$out\" 2>/dev/null\nexit 0\n",
            pgw1_out.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&worker_script, fs::Permissions::from_mode(0o755)).unwrap();

    let toml_text = format!(
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nisolation = \"worker\"\n{appearance_line}\nentrypoint = \"guest/app.exe\"\n"
    );
    let manifest = PeregrinusManifest::parse(&toml_text).unwrap();
    (dir, manifest, pgw1_out)
}

#[test]
fn worker_gui_pgw1_propagates_live_appearance_and_forum_menu() {
    // Case A: follow-system + None init.theme + Dark frescod -> worker gets "atrium-dark".
    {
        let (dir, manifest, pgw1_out) = make_pgw1_capture_bundle(r#"appearance = "follow-system""#);
        let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        fc_server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let frescod = spawn_mock_frescod_with_appearance(fc_server, Some(APPEARANCE_DARK));
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let code = run_worker_bridge_parent_gui_with_fresco(
            &manifest,
            &workers,
            &WorkerInit {
                engine: WorkerEngineMode::Mock,
                theme: None,
                args: vec!["--dark".into()],
            },
            fresco,
            None,
        )
        .unwrap();
        assert_eq!(code, 0);
        let captured = read_worker_init(&mut Cursor::new(fs::read(&pgw1_out).unwrap())).unwrap();
        assert_eq!(captured.theme.as_deref(), Some("atrium-dark"));
        assert_eq!(captured.args, vec!["--dark"]);
        assert!(frescod.join().unwrap().contains(&control::OP_APPEARANCE));
    }

    // Case B: follow-system + None init.theme + Light frescod -> worker gets "atrium-light".
    {
        let (dir, manifest, pgw1_out) = make_pgw1_capture_bundle(r#"appearance = "follow-system""#);
        let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        fc_server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let frescod = spawn_mock_frescod_with_appearance(fc_server, Some(APPEARANCE_LIGHT));
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let code = run_worker_bridge_parent_gui_with_fresco(
            &manifest,
            &workers,
            &WorkerInit {
                engine: WorkerEngineMode::Mock,
                theme: None,
                args: Vec::new(),
            },
            fresco,
            None,
        )
        .unwrap();
        assert_eq!(code, 0);
        let captured = read_worker_init(&mut Cursor::new(fs::read(&pgw1_out).unwrap())).unwrap();
        assert_eq!(captured.theme.as_deref(), Some("atrium-light"));
        assert!(frescod.join().unwrap().contains(&control::OP_APPEARANCE));
    }

    // Case C: light-only overrides BOTH init.theme ("atrium-dark") AND Dark frescod.
    {
        let (dir, manifest, pgw1_out) = make_pgw1_capture_bundle(r#"appearance = "light-only""#);
        let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        fc_server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let frescod = spawn_mock_frescod_with_appearance(fc_server, Some(APPEARANCE_DARK));
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let code = run_worker_bridge_parent_gui_with_fresco(
            &manifest,
            &workers,
            &WorkerInit {
                engine: WorkerEngineMode::Mock,
                theme: Some("atrium-dark".into()),
                args: Vec::new(),
            },
            fresco,
            None,
        )
        .unwrap();
        assert_eq!(code, 0);
        let captured = read_worker_init(&mut Cursor::new(fs::read(&pgw1_out).unwrap())).unwrap();
        assert_eq!(captured.theme.as_deref(), Some("atrium-light"));
        assert!(frescod.join().unwrap().is_empty());
    }

    // Case D: follow-system + frescod EOF -> graceful fallback "atrium-light".
    {
        let (dir, manifest, pgw1_out) = make_pgw1_capture_bundle("");
        let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();
        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        fc_server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let frescod = spawn_mock_frescod_with_appearance(fc_server, None);
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let code = run_worker_bridge_parent_gui_with_fresco(
            &manifest,
            &workers,
            &WorkerInit {
                engine: WorkerEngineMode::Mock,
                theme: None,
                args: Vec::new(),
            },
            fresco,
            None,
        )
        .unwrap();
        assert_eq!(code, 0);
        let captured = read_worker_init(&mut Cursor::new(fs::read(&pgw1_out).unwrap())).unwrap();
        assert_eq!(captured.theme.as_deref(), Some("atrium-light"));
        let _ = frescod.join().unwrap();
    }

    // Case E: invalid init.theme fails closed BEFORE spawning worker.
    {
        let (dir, manifest, pgw1_out) = make_pgw1_capture_bundle("");
        let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();
        let (fc_client, _fc_server) = StdUnixStream::pair().unwrap();
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let err = run_worker_bridge_parent_gui_with_fresco(
            &manifest,
            &workers,
            &WorkerInit {
                engine: WorkerEngineMode::Mock,
                theme: Some("invalid-theme".into()),
                args: Vec::new(),
            },
            fresco,
            None,
        )
        .unwrap_err();
        assert!(err.contains("invalid PGW1 theme"), "got {err}");
        assert!(!pgw1_out.exists(), "worker must not be spawned on invalid init");
    }

    // Case F: run_worker_bridge_parent_gui_with_clients attaches connected mock ForumMenuClient.
    {
        let (dir, manifest, pgw1_out) = make_pgw1_capture_bundle(r#"appearance = "follow-system""#);
        let workers = atrium_worker::Workers::from_root(dir.path(), true).unwrap();

        let forum_sock = dir.path().join("fm.sock");
        let listener = UnixListener::bind(&forum_sock).unwrap();
        let (tx_accepted, rx_accepted) = mpsc::channel::<()>();
        let forum_srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            tx_accepted.send(()).unwrap();
            let mut buf = [0u8; 16];
            use std::io::Read as _;
            s.read(&mut buf).unwrap()
        });

        let fm = ForumMenuClient::try_connect_path(&forum_sock).expect("connect mock forum");
        assert!(fm.is_available());
        rx_accepted
            .recv_timeout(Duration::from_secs(2))
            .expect("forum accepted");

        let (fc_client, fc_server) = StdUnixStream::pair().unwrap();
        fc_client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        fc_server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let frescod = spawn_mock_frescod_with_appearance(fc_server, Some(APPEARANCE_DARK));
        let fresco = fresco_client::Connection::wrap(fc_client).unwrap();

        let code = run_worker_bridge_parent_gui_with_clients(
            &manifest,
            &workers,
            &WorkerInit {
                engine: WorkerEngineMode::Mock,
                theme: None,
                args: Vec::new(),
            },
            fresco,
            None,
            Some(fm),
        )
        .unwrap();
        assert_eq!(code, 0);
        let captured = read_worker_init(&mut Cursor::new(fs::read(&pgw1_out).unwrap())).unwrap();
        assert_eq!(captured.theme.as_deref(), Some("atrium-dark"));
        assert_eq!(forum_srv.join().unwrap(), 0);
        let _ = frescod.join().unwrap();
    }
}
