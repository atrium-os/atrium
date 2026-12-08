use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use atrium_install_tui::{run_interactive, run_unattended, InstallerClient, UnattendedPlanFile};
use conditor_proto::InstallState;
use conditord::disks::MockDiskProbe;
use conditord::install::{MockSystemOps, RecordedOp};
use conditord::probe::MockHardwareProbe;
use conditord::server::{bind_listener, serve_forever, DaemonContext, ServerConfig};

fn current_uid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

fn spawn_live_daemon(name: &str) -> (PathBuf, Arc<MockSystemOps>, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let sock = std::env::temp_dir().join(format!(
        "conditor-tui-test-{}-{}-{}.sock",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let cfg = ServerConfig {
        socket_path: sock.clone(),
        live_marker_path: PathBuf::from("/unused"),
        dry_run: true,
        allowed_uids: vec![current_uid()],
        arm_ttl: Duration::from_secs(60),
    };
    let listener = bind_listener(&cfg).unwrap();
    let ops = Arc::new(MockSystemOps::new());
    let ctx = DaemonContext::new(
        cfg,
        Arc::new(MockHardwareProbe::default_uefi()),
        Arc::new(MockDiskProbe::default_dual_disk()),
        Arc::clone(&ops) as Arc<dyn conditord::install::SystemOps>,
    );
    let shutdown = Arc::new(AtomicBool::new(false));
    let sd = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        let _ = serve_forever(listener, ctx, sd);
    });
    (sock, ops, shutdown, handle)
}

#[test]
fn tui_cli_binary_probes_lists_and_runs_unattended_against_live_conditord() {
    let (sock, ops, shutdown, handle) = spawn_live_daemon("cli-unattended");
    let bin = env!("CARGO_BIN_EXE_atrium-install-tui");

    // 1. --probe --json
    let probe_out = Command::new(bin)
        .args(["--socket", sock.to_str().unwrap(), "--probe", "--json"])
        .output()
        .unwrap();
    assert!(
        probe_out.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&probe_out.stderr)
    );
    let probe_stdout = String::from_utf8(probe_out.stdout).unwrap();
    assert!(probe_stdout.contains("Atrium Mock CPU"));
    assert!(probe_stdout.contains("AtriumVirtioGpu"));

    // 2. --list-disks
    let disks_out = Command::new(bin)
        .args(["--socket", sock.to_str().unwrap(), "--list-disks"])
        .output()
        .unwrap();
    assert!(disks_out.status.success());
    let disks_stdout = String::from_utf8(disks_out.stdout).unwrap();
    assert!(disks_stdout.contains("da0"));
    assert!(disks_stdout.contains("BLOCKED (LiveMedia)"));
    assert!(disks_stdout.contains("nda0"));
    assert!(disks_stdout.contains("AVAILABLE"));

    // 3. --unattended <plan.json>
    let plan_path = sock.with_extension("plan.json");
    let plan_json = r#"{
        "target_disk": "nda0",
        "strategy": { "mode": "guided-uefi" },
        "username": "alice",
        "full_name": "Alice Example",
        "hostname": "atrium-ci",
        "timezone": "UTC",
        "keymap": "us",
        "enable_gpu_trial": true,
        "confirmation_phrase": "ERASE nda0",
        "auto_reboot": true
    }"#;
    std::fs::write(&plan_path, plan_json).unwrap();

    let inst_out = Command::new(bin)
        .args([
            "--socket",
            sock.to_str().unwrap(),
            "--unattended",
            plan_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        inst_out.status.success(),
        "unattended install failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&inst_out.stdout),
        String::from_utf8_lossy(&inst_out.stderr)
    );
    let inst_stdout = String::from_utf8(inst_out.stdout).unwrap();
    assert!(inst_stdout.contains("Atrium OS installation completed successfully"));
    assert!(ops.touched_esp_or_nvram());
    let ab_conf = ops
        .written_file("atrium-ab.conf")
        .expect("default UEFI GuidedErase on 64GiB disk should write atrium-ab.conf");
    assert!(ab_conf.contains("kernel=\"kernel.A\"\n"), "ab_conf={ab_conf}");
    assert!(
        ab_conf.contains("vfs.root.mountfrom=\"tessera:/dev/gpt/atrium-root-a-"),
        "ab_conf={ab_conf}"
    );
    assert!(
        ab_conf.contains("vfs.root.mountfrom.options=\"rw\"\n"),
        "ab_conf={ab_conf}"
    );
    let rec = ops.recorded_ops();
    assert!(rec.iter().any(
        |op| matches!(op, RecordedOp::Cmd(p, a) if p.contains("tessera-fsck") && a == &vec!["/dev/nda0p3".to_string()])
    ));
    assert!(rec.iter().any(
        |op| matches!(op, RecordedOp::Cmd(p, a) if p.contains("tessera-fsck") && a == &vec!["/dev/nda0p5".to_string()])
    ));

    // 4. --status confirms Completed state
    let st_out = Command::new(bin)
        .args(["--socket", sock.to_str().unwrap(), "--status"])
        .output()
        .unwrap();
    assert!(st_out.status.success());
    assert!(String::from_utf8_lossy(&st_out.stdout).contains("Completed"));

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&plan_path);
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn tui_interactive_and_unattended_reject_live_usb_and_complete_valid_install() {
    let (sock, _ops, shutdown, handle) = spawn_live_daemon("interactive");

    // Unattended targeting live USB `da0` must fail cleanly
    let mut client = InstallerClient::connect(&sock).unwrap();
    let bad_spec: UnattendedPlanFile = serde_json::from_str(
        r#"{
            "target_disk": "da0",
            "username": "alice",
            "hostname": "atrium",
            "confirmation_phrase": "ERASE da0"
        }"#,
    )
    .unwrap();
    let mut log = Vec::new();
    let err = run_unattended(&mut client, bad_spec, &mut log).unwrap_err();
    assert!(err.contains("blocked"));

    // Interactive prompt session completing full install on `nda0`
    let scripted_input = "nda0\nuefi\nbob\nBob Test\natrium-tty\nUTC\nus\nnone\nERASE nda0\n";
    let mut reader = Cursor::new(scripted_input.as_bytes());
    let mut output = Vec::new();
    run_interactive(&mut client, &mut reader, &mut output).unwrap();
    let out_text = String::from_utf8(output).unwrap();
    assert!(out_text.contains("Installation complete!"));

    let st = client.get_status().unwrap();
    assert_eq!(st.state, InstallState::Completed);

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn tui_interactive_passphrase_fde_prints_recovery_key_and_requires_ack() {
    let (sock, _ops, shutdown, handle) = spawn_live_daemon("fde-passphrase");
    let mut client = InstallerClient::connect(&sock).unwrap();

    // Prompts: disk, layout, user, full name, host, tz, keymap, fde mode,
    // passphrase, confirm passphrase, confirmation phrase, Enter recovery ack.
    let scripted_input = "nda0\nuefi\nbob\nBob Test\natrium-fde\nUTC\nus\npassphrase\ncorrect-horse-battery\ncorrect-horse-battery\nERASE nda0\n\n";
    let mut reader = Cursor::new(scripted_input.as_bytes());
    let mut output = Vec::new();
    run_interactive(&mut client, &mut reader, &mut output).unwrap();
    let out_text = String::from_utf8(output).unwrap();
    assert!(
        out_text.contains("Tessera FDE Recovery Key"),
        "expected recovery key banner in output: {out_text}"
    );
    assert!(out_text.contains("Installation complete!"));

    let st = client.get_status().unwrap();
    assert_eq!(st.state, InstallState::Completed);

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}
