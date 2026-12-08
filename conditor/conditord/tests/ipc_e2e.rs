use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aqueduct::Connection;
use conditor_proto::{
    recv_event_or_response, recv_response, send_request, BootLayout, DetectedOs, DiskInfo,
    ErrorCode, Event, FreeRegion, IncomingFrame, InstallPlan, InstallState, PartitionInfo,
    PartitionStrategy, PartitionTableKind, Request, Response, UserAccountConfig, ALIGNMENT_BYTES,
};
use conditord::disks::{DiskProbe, MockDiskProbe};
use conditord::install::{MockSystemOps, RecordedOp};
use conditord::probe::MockHardwareProbe;
use conditord::server::{bind_listener, serve_forever, DaemonContext, ServerConfig};

fn current_uid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

fn temp_sock(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "conditor-test-{}-{}-{}.sock",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ))
}

fn spawn_test_daemon(
    sock: PathBuf,
    allowed_uids: Vec<u32>,
    arm_ttl: Duration,
    disks: Arc<dyn DiskProbe>,
    ops: Arc<MockSystemOps>,
) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let cfg = ServerConfig {
        socket_path: sock,
        live_marker_path: PathBuf::from("/nonexistent-marker"),
        dry_run: true,
        allowed_uids,
        arm_ttl,
    };
    let listener = bind_listener(&cfg).unwrap();
    let ctx = DaemonContext::new(
        cfg,
        Arc::new(MockHardwareProbe::default_uefi()),
        disks,
        ops,
    );
    let shutdown = Arc::new(AtomicBool::new(false));
    let sd = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        let _ = serve_forever(listener, ctx, sd);
    });
    (shutdown, handle)
}

fn sample_account() -> UserAccountConfig {
    UserAccountConfig {
        username: "alice".into(),
        full_name: "Alice".into(),
        hostname: "atrium-vm".into(),
        timezone: "UTC".into(),
        keymap: "us".into(),
        use_24h_clock: true,
        work_persona: None,
        enable_scratch_workspace: true,
    }
}

#[test]
fn non_dry_run_refuses_to_start_without_live_media_marker() {
    let sock = temp_sock("nomarker");
    let cfg = ServerConfig {
        socket_path: sock.clone(),
        live_marker_path: PathBuf::from("/definitely/missing/live-media.marker"),
        dry_run: false,
        allowed_uids: vec![current_uid()],
        arm_ttl: Duration::from_secs(60),
    };
    let err = bind_listener(&cfg).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn unauthorized_peer_uid_is_rejected_on_connect() {
    let sock = temp_sock("unauth");
    let ops = Arc::new(MockSystemOps::new());
    // Allow only a different UID than our own
    let other_uid = current_uid().wrapping_add(12345);
    let (shutdown, handle) = spawn_test_daemon(
        sock.clone(),
        vec![other_uid],
        Duration::from_secs(60),
        Arc::new(MockDiskProbe::default_dual_disk()),
        ops,
    );

    let mut conn = Connection::connect(&sock).unwrap();
    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = send_request(&mut conn, &Request::ProbeHardware);
    assert!(
        recv_response(&mut conn).is_err(),
        "unauthorized peer must be dropped"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn arm_install_enforces_confirmation_wrong_token_expiry_and_single_use() {
    let sock = temp_sock("arm-checks");
    let ops = Arc::new(MockSystemOps::new());
    let (shutdown, handle) = spawn_test_daemon(
        sock.clone(),
        vec![current_uid()],
        Duration::from_millis(80),
        Arc::new(MockDiskProbe::default_dual_disk()),
        Arc::clone(&ops),
    );

    let mut conn = Connection::connect(&sock).unwrap();

    // List disks
    send_request(&mut conn, &Request::ListDisks).unwrap();
    let Response::Disks(disk_list) = recv_response(&mut conn).unwrap() else {
        panic!("expected Disks");
    };
    let target = disk_list
        .disks
        .iter()
        .find(|d| d.identity.dev_node == "nda0")
        .unwrap();

    let plan = InstallPlan {
        target_disk: target.identity.clone(),
        strategy: PartitionStrategy::GuidedErase {
            boot_layout: BootLayout::UefiGpt,
        },
        account: sample_account(),
        enable_gpu_trial: true,
        zram_geli_backing_bytes: None,
        payload_source: None,
        enable_ab_roots: false,
        fde: None,
    };
    send_request(&mut conn, &Request::ValidatePlan(plan)).unwrap();
    let Response::Plan(pv) = recv_response(&mut conn).unwrap() else {
        panic!("expected Plan");
    };
    assert!(pv.valid);

    // 1. Wrong confirmation phrase refused
    send_request(
        &mut conn,
        &Request::ArmInstall {
            plan_hash: pv.plan_hash,
            confirmation_phrase: "WRONG PHRASE".into(),
        },
    )
    .unwrap();
    let Response::Error(err) = recv_response(&mut conn).unwrap() else {
        panic!("expected ConfirmationMismatch error");
    };
    assert_eq!(err.code, ErrorCode::ConfirmationMismatch);

    // 2. Valid arm -> wrong execute token refused (and invalidates grant)
    send_request(
        &mut conn,
        &Request::ArmInstall {
            plan_hash: pv.plan_hash,
            confirmation_phrase: pv.required_confirmation.clone(),
        },
    )
    .unwrap();
    let Response::Armed(grant) = recv_response(&mut conn).unwrap() else {
        panic!("expected Armed");
    };
    let mut wrong_token = grant.arm_token;
    wrong_token[0] ^= 0xFF;
    send_request(
        &mut conn,
        &Request::ExecuteInstall {
            arm_token: wrong_token,
        },
    )
    .unwrap();
    let Response::Error(err) = recv_response(&mut conn).unwrap() else {
        panic!("expected InvalidArmToken error");
    };
    assert_eq!(err.code, ErrorCode::InvalidArmToken);

    // 3. Re-arm -> wait for expiry -> expired token refused
    send_request(
        &mut conn,
        &Request::ArmInstall {
            plan_hash: pv.plan_hash,
            confirmation_phrase: pv.required_confirmation.clone(),
        },
    )
    .unwrap();
    let Response::Armed(expiring) = recv_response(&mut conn).unwrap() else {
        panic!("expected Armed");
    };
    std::thread::sleep(Duration::from_millis(120));
    send_request(
        &mut conn,
        &Request::ExecuteInstall {
            arm_token: expiring.arm_token,
        },
    )
    .unwrap();
    let Response::Error(err) = recv_response(&mut conn).unwrap() else {
        panic!("expected ArmTokenExpired error");
    };
    assert_eq!(err.code, ErrorCode::ArmTokenExpired);
    assert!(ops.recorded_ops().is_empty(), "no disk writes may happen");

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn ipc_fsck_failure_streams_error_and_leaves_esp_untouched() {
    let sock = temp_sock("fsck-abort");
    let ops = Arc::new(MockSystemOps::new().with_fail_fsck());
    let (shutdown, handle) = spawn_test_daemon(
        sock.clone(),
        vec![current_uid()],
        Duration::from_secs(60),
        Arc::new(MockDiskProbe::default_dual_disk()),
        Arc::clone(&ops),
    );

    let mut conn = Connection::connect(&sock).unwrap();
    send_request(&mut conn, &Request::ListDisks).unwrap();
    let Response::Disks(disks) = recv_response(&mut conn).unwrap() else {
        panic!("expected Disks");
    };
    let target = disks
        .disks
        .iter()
        .find(|d| d.identity.dev_node == "nda0")
        .unwrap();

    let plan = InstallPlan {
        target_disk: target.identity.clone(),
        strategy: PartitionStrategy::GuidedErase {
            boot_layout: BootLayout::UefiGpt,
        },
        account: sample_account(),
        enable_gpu_trial: false,
        zram_geli_backing_bytes: None,
        payload_source: None,
        enable_ab_roots: false,
        fde: None,
    };
    send_request(&mut conn, &Request::ValidatePlan(plan)).unwrap();
    let Response::Plan(pv) = recv_response(&mut conn).unwrap() else {
        panic!("expected Plan");
    };
    send_request(
        &mut conn,
        &Request::ArmInstall {
            plan_hash: pv.plan_hash,
            confirmation_phrase: pv.required_confirmation,
        },
    )
    .unwrap();
    let Response::Armed(grant) = recv_response(&mut conn).unwrap() else {
        panic!("expected Armed");
    };

    send_request(
        &mut conn,
        &Request::ExecuteInstall {
            arm_token: grant.arm_token,
        },
    )
    .unwrap();
    assert_eq!(recv_response(&mut conn).unwrap(), Response::InstallStarted);

    let saw_failed = loop {
        match recv_event_or_response(&mut conn).unwrap() {
            IncomingFrame::Event(Event::Progress(p)) => {
                if let InstallState::Failed(msg) = p.state {
                    assert!(msg.contains("ESP/NVRAM untouched"));
                    break true;
                }
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    };
    assert!(saw_failed);
    assert!(!ops.touched_esp_or_nvram());

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn dual_boot_ipc_reuses_windows_esp_without_formatting_or_overwriting_fallback() {
    let gib = 1024 * 1024 * 1024u64;
    let base_mock = MockDiskProbe::default_dual_disk();
    let mut nvme = base_mock.disks[1].clone();
    nvme.identity.size_bytes = 128 * gib;
    nvme.table_kind = PartitionTableKind::Gpt;
    nvme.partitions = vec![
        PartitionInfo {
            index: 1,
            dev_node: "nda0p1".into(),
            label: Some("EFI".into()),
            part_type: "efi".into(),
            offset_bytes: ALIGNMENT_BYTES,
            size_bytes: 260 * 1024 * 1024,
            detected_os: DetectedOs::EfiSystemPartition {
                has_microsoft_boot: true,
                has_atrium_boot: false,
                has_freebsd_boot: false,
                free_bytes: Some(180 * 1024 * 1024),
            },
            mounted_at: None,
            active_swap: false,
        },
        PartitionInfo {
            index: 2,
            dev_node: "nda0p2".into(),
            label: Some("Windows".into()),
            part_type: "ms-basic-data".into(),
            offset_bytes: 512 * 1024 * 1024,
            size_bytes: 60 * gib,
            detected_os: DetectedOs::Windows {
                bitlocker: true,
                fast_startup_dirty: false,
            },
            mounted_at: None,
            active_swap: false,
        },
    ];
    nvme.free_regions = vec![FreeRegion {
        offset_bytes: 61 * gib,
        size_bytes: 66 * gib,
    }];

    let custom_probe = MockDiskProbe {
        disks: vec![base_mock.disks[0].clone(), nvme],
    };
    // Simulate existing \EFI\BOOT\BOOTX64.EFI and BOOTAA64.EFI on shared Windows ESP.
    let ops = Arc::new(
        MockSystemOps::new()
            .with_existing_path("EFI/BOOT/BOOTX64.EFI")
            .with_existing_path("EFI/BOOT/BOOTAA64.EFI"),
    );

    let sock = temp_sock("dualboot");
    let (shutdown, handle) = spawn_test_daemon(
        sock.clone(),
        vec![current_uid()],
        Duration::from_secs(60),
        Arc::new(custom_probe),
        Arc::clone(&ops),
    );

    let mut conn = Connection::connect(&sock).unwrap();
    send_request(&mut conn, &Request::ListDisks).unwrap();
    let Response::Disks(disks) = recv_response(&mut conn).unwrap() else {
        panic!("expected Disks");
    };
    let target: &DiskInfo = disks
        .disks
        .iter()
        .find(|d| d.identity.dev_node == "nda0")
        .unwrap();

    let plan = InstallPlan {
        target_disk: target.identity.clone(),
        strategy: PartitionStrategy::DualBootAlongside {
            existing_esp_dev: "nda0p1".into(),
            offset_bytes: 61 * gib,
            size_bytes: 64 * gib,
            preserve_boot_order: true,
            boot_next_once: false,
        },
        account: sample_account(),
        enable_gpu_trial: true,
        zram_geli_backing_bytes: None,
        payload_source: None,
        enable_ab_roots: false,
        fde: None,
    };

    send_request(&mut conn, &Request::ValidatePlan(plan)).unwrap();
    let Response::Plan(pv) = recv_response(&mut conn).unwrap() else {
        panic!("expected Plan");
    };
    assert!(pv.valid, "errors: {:?}", pv.errors);
    assert!(pv.preserves_microsoft_efi);

    send_request(
        &mut conn,
        &Request::ArmInstall {
            plan_hash: pv.plan_hash,
            confirmation_phrase: pv.required_confirmation,
        },
    )
    .unwrap();
    let Response::Armed(grant) = recv_response(&mut conn).unwrap() else {
        panic!("expected Armed");
    };

    send_request(
        &mut conn,
        &Request::ExecuteInstall {
            arm_token: grant.arm_token,
        },
    )
    .unwrap();
    assert_eq!(recv_response(&mut conn).unwrap(), Response::InstallStarted);

    loop {
        match recv_event_or_response(&mut conn).unwrap() {
            IncomingFrame::Event(Event::Progress(p)) => {
                if p.state == InstallState::Completed {
                    break;
                }
                if let InstallState::Failed(msg) = p.state {
                    panic!("dual-boot install failed: {msg}");
                }
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    let recorded = ops.recorded_ops();
    // MUST NEVER run newfs_msdos or gpart destroy on dual-boot!
    assert!(!recorded
        .iter()
        .any(|op| matches!(op, RecordedOp::Cmd(p, _) if p.contains("newfs_msdos"))));
    assert!(!recorded
        .iter()
        .any(|op| matches!(op, RecordedOp::Cmd(p, a) if p.contains("gpart") && a.first().map(String::as_str) == Some("destroy"))));
    // MUST stage \EFI\atrium\loader.efi and NOT overwrite existing fallback BOOT*.EFI or Microsoft!
    assert!(recorded.iter().any(
        |op| matches!(op, RecordedOp::CopyFile(_, dst, _) if dst.to_string_lossy().ends_with("EFI/atrium/loader.efi"))
    ));
    assert!(!recorded.iter().any(
        |op| matches!(op, RecordedOp::CopyFile(_, dst, _) if dst.to_string_lossy().contains("EFI/BOOT/"))
    ));
    assert!(!recorded.iter().any(
        |op| matches!(op, RecordedOp::CopyFile(_, dst, _) if dst.to_string_lossy().contains("Microsoft"))
    ));

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}
