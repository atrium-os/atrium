use std::fs;
use std::os::unix::fs::PermissionsExt;

use opifex_catalog::runtime::Package;
use peregrinus_manifest::{IsolationMode, Mode, PeregrinusManifest, Target};
use peregrinus_pack::{
    pack_app, pack_runtime, render_app_atrium_toml, AppPackSpec, RuntimePackSpec,
    DEFAULT_RUNTIME_ABI, RUNTIME_ID, RUNTIME_SONAME,
};

/// Construct a minimal valid ELF64 LE shared library (`ET_DYN`, `aarch64`,
/// `DT_SONAME == soname`, no `PT_INTERP`) for host-only `opifex::shared_runtime::pack` tests.
fn minimal_aarch64_cdylib(soname: &str) -> Vec<u8> {
    let mut strtab = vec![0u8];
    let soname_off = strtab.len() as u64;
    strtab.extend_from_slice(soname.as_bytes());
    strtab.push(0);

    let ph_off = 64usize;
    let str_off = ph_off + 2 * 56;
    let dyn_off = str_off + strtab.len();
    let dynv: [(u64, u64); 3] = [
        (5, str_off as u64), // DT_STRTAB
        (14, soname_off),    // DT_SONAME
        (0, 0),              // DT_NULL
    ];
    let total = dyn_off + dynv.len() * 16;
    let mut b = vec![0u8; total];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 2; // ELF64
    b[5] = 1; // little-endian
    b[6] = 1; // EV_CURRENT
    b[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    b[18..20].copy_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
    b[0x20..0x28].copy_from_slice(&(ph_off as u64).to_le_bytes());
    b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
    b[0x38..0x3a].copy_from_slice(&2u16.to_le_bytes());

    let mut phdr = |idx: usize, p_type: u32, off: u64, sz: u64| {
        let p = ph_off + idx * 56;
        b[p..p + 4].copy_from_slice(&p_type.to_le_bytes());
        b[p + 8..p + 16].copy_from_slice(&off.to_le_bytes());
        b[p + 16..p + 24].copy_from_slice(&off.to_le_bytes());
        b[p + 32..p + 40].copy_from_slice(&sz.to_le_bytes());
    };
    phdr(0, 1, 0, total as u64); // PT_LOAD
    phdr(1, 2, dyn_off as u64, (dynv.len() * 16) as u64); // PT_DYNAMIC
    b[str_off..dyn_off].copy_from_slice(&strtab);
    for (i, (tag, val)) in dynv.iter().enumerate() {
        let p = dyn_off + i * 16;
        b[p..p + 8].copy_from_slice(&tag.to_le_bytes());
        b[p + 8..p + 16].copy_from_slice(&val.to_le_bytes());
    }
    b
}

#[test]
fn pack_runtime_produces_valid_opifex_runtime_package_and_archive() {
    let dir = tempfile::tempdir().unwrap();
    let lib_file = dir.path().join(RUNTIME_SONAME);
    fs::write(&lib_file, minimal_aarch64_cdylib(RUNTIME_SONAME)).unwrap();

    let rt_dir = dir.path().join("runtime-pkg");
    let archive_path = dir.path().join("org.atrium.runtime.peregrinus.insula");
    let info = pack_runtime(&RuntimePackSpec {
        version: "0.1.0".into(),
        abi: DEFAULT_RUNTIME_ABI.into(),
        arch: "aarch64".into(),
        lib_path: lib_file,
        out_dir: rt_dir.clone(),
        archive_out: Some(archive_path.clone()),
        signing_key_pem: None,
    })
    .unwrap();

    assert_eq!(info.id, RUNTIME_ID);
    assert_eq!(info.libraries, vec![RUNTIME_SONAME]);
    assert!(rt_dir.join("content.index").is_file());
    let manifest_txt = fs::read_to_string(rt_dir.join("atrium.toml")).unwrap();
    let parsed = Package::parse(&manifest_txt).unwrap();
    assert_eq!(parsed.kind, "runtime");
    assert_eq!(parsed.runtime.id, RUNTIME_ID);

    // Verify archive unpacks cleanly.
    let unpack_dir = dir.path().join("unpacked-rt");
    fs::create_dir_all(&unpack_dir).unwrap();
    let f = fs::File::open(&archive_path).unwrap();
    let sz = f.metadata().unwrap().len();
    opifex::archive::unpack(f, sz, &unpack_dir).unwrap();
    assert!(unpack_dir.join(RUNTIME_SONAME).is_file());
}

#[test]
fn pack_app_creates_least_privilege_bundle_for_gui_and_cli() {
    let dir = tempfile::tempdir().unwrap();
    let fake_launch = dir.path().join("launch-stub");
    fs::write(&fake_launch, minimal_aarch64_cdylib("launch")).unwrap();

    // GUI bundle: has graphics = "fresco" + [[shared-runtime]], no net/audio/files.
    let gui_dir = dir.path().join("gui-bundle");
    let gui_archive = dir.path().join("gui.insula");
    let gui_manifest = pack_app(&AppPackSpec {
        app_id: "org.example.peregrinus-gui".into(),
        app_name: "Peregrinus Demo".into(),
        app_version: "0.1.0".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Gui,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/demo.exe".into(),
        launch_bin: fake_launch.clone(),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: gui_dir.clone(),
        archive_out: Some(gui_archive.clone()),
        signing_key_pem: None,
    })
    .unwrap();

    assert_eq!(gui_manifest.capabilities.graphics.as_deref(), Some("fresco"));
    assert!(gui_manifest.capabilities.status_item.is_none(), "a menu in the bar is asked for (--bar-menu)");
    assert!(gui_manifest.capabilities.network.is_none());
    assert!(gui_manifest.capabilities.filesystem.is_none());
    assert_eq!(gui_manifest.shared_runtimes.len(), 1);
    assert_eq!(gui_manifest.shared_runtimes[0].id, RUNTIME_ID);
    assert!(gui_dir.join("bin/launch").is_file());
    assert!(gui_dir.join("guest/demo.exe").is_file());
    assert!(gui_dir.join("content.index").is_file());
    assert!(gui_archive.is_file());

    let p_toml = fs::read_to_string(gui_dir.join("peregrinus.toml")).unwrap();
    let parsed_p = PeregrinusManifest::parse(&p_toml).unwrap();
    assert_eq!(parsed_p.mode, Mode::Gui);
    assert_eq!(parsed_p.entrypoint, "guest/demo.exe");

    // CLI bundle: no graphics capability at all.
    let cli_dir = dir.path().join("cli-bundle");
    let cli_manifest = pack_app(&AppPackSpec {
        app_id: "org.example.peregrinus-cli".into(),
        app_name: "Peregrinus CLI".into(),
        app_version: "0.1.0".into(),
        target: Target::LinuxX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/tool".into(),
        launch_bin: fake_launch,
        worker_bin: None,
        guest_source: None,
        guest_image: Some("guest/rootfs.tar".into()),
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: cli_dir,
        archive_out: None,
        signing_key_pem: None,
    })
    .unwrap();
    assert!(cli_manifest.capabilities.graphics.is_none());
    assert_eq!(cli_manifest.shared_runtimes[0].id, RUNTIME_ID);

    // Reject path traversal in entrypoint.
    let bad = render_app_atrium_toml(&AppPackSpec {
        app_id: "INVALID_ID".into(),
        app_name: "Bad".into(),
        app_version: "1".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/ok".into(),
        launch_bin: dir.path().join("x"),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("x"),
        archive_out: None,
        signing_key_pem: None,
    });
    assert!(bad.is_err());

    // Reject control characters, quotes, backslashes, and oversized names in app_name.
    let long_name = "A".repeat(129);
    for bad_name in [
        "Bad\rName",
        "Bad\0Name",
        "Bad\tName",
        "Bad\x1bName",
        "Bad\"Name",
        "Bad\\Name",
        long_name.as_str(),
    ] {
        let res = render_app_atrium_toml(&AppPackSpec {
            app_id: "org.example.ok".into(),
            app_name: bad_name.into(),
            app_version: "0.1.0".into(),
            target: Target::WindowsX86_64,
            mode: Mode::Cli,
            isolation: IsolationMode::InProcess,
            entrypoint: "guest/ok".into(),
            launch_bin: dir.path().join("x"),
            worker_bin: None,
            guest_source: None,
            guest_image: None,
            runtime_abi: DEFAULT_RUNTIME_ABI.into(),
            out_dir: dir.path().join("x"),
            archive_out: None,
            signing_key_pem: None,
        });
        assert!(res.is_err(), "must reject app_name {bad_name:?}");
    }
}

#[test]
fn pack_linux_rootfs_tar_bundle_and_cli() {
    let dir = tempfile::tempdir().unwrap();
    let fake_launch = dir.path().join("launch-stub");
    fs::write(&fake_launch, minimal_aarch64_cdylib("launch")).unwrap();

    // Create a minimal guest/rootfs.tar file on disk (content is opaque tar bytes to Opifex).
    let src_tar = dir.path().join("my-rootfs.tar");
    let mut tar_bytes = vec![0u8; 1024];
    tar_bytes[..8].copy_from_slice(b"ustar-ex");
    fs::write(&src_tar, &tar_bytes).unwrap();

    // 1. Library API: target = linux-x86_64, guest_image = guest/rootfs.tar, entrypoint = bin/app.elf
    let out_lib = dir.path().join("linux-lib-bundle");
    let archive = dir.path().join("linux-lib.insula");
    let m = pack_app(&AppPackSpec {
        app_id: "org.example.linux-cli".into(),
        app_name: "Linux CLI".into(),
        app_version: "0.1.0".into(),
        target: Target::LinuxX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "bin/app.elf".into(),
        launch_bin: fake_launch.clone(),
        worker_bin: None,
        guest_source: Some(src_tar.clone()),
        guest_image: Some("guest/rootfs.tar".into()),
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: out_lib.clone(),
        archive_out: Some(archive.clone()),
        signing_key_pem: None,
    })
    .unwrap();
    assert!(m.capabilities.graphics.is_none());
    assert!(out_lib.join("guest/rootfs.tar").is_file());
    assert!(!out_lib.join("bin/app.elf").exists());
    assert_eq!(fs::read(out_lib.join("guest/rootfs.tar")).unwrap(), tar_bytes);
    assert!(archive.is_file());

    let p_toml = fs::read_to_string(out_lib.join("peregrinus.toml")).unwrap();
    let parsed_p = PeregrinusManifest::parse(&p_toml).unwrap();
    assert_eq!(parsed_p.target, Target::LinuxX86_64);
    assert_eq!(parsed_p.mode, Mode::Cli);
    assert_eq!(parsed_p.entrypoint, "bin/app.elf");
    assert_eq!(parsed_p.guest_image.as_deref(), Some("guest/rootfs.tar"));

    // 2. CLI invocation for linux-x86_64 GUI bundle with guest/rootfs.tar.
    let out_cli = dir.path().join("linux-gui-bundle");
    let cli_archive = dir.path().join("linux-gui.insula");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_peregrinus-pack"))
        .args([
            "app",
            "--id",
            "org.example.linux-gui",
            "--name",
            "Linux GUI",
            "--target",
            "linux-x86_64",
            "--mode",
            "gui",
            "--entrypoint",
            "usr/bin/gui.elf",
            "--launch",
            fake_launch.to_str().unwrap(),
            "--guest",
            src_tar.to_str().unwrap(),
            "--guest-image",
            "guest/rootfs.tar",
            "--out",
            out_cli.to_str().unwrap(),
            "--archive",
            cli_archive.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(out_cli.join("guest/rootfs.tar").is_file());
    assert!(cli_archive.is_file());
    let parsed_gui =
        PeregrinusManifest::parse(&fs::read_to_string(out_cli.join("peregrinus.toml")).unwrap())
            .unwrap();
    assert_eq!(parsed_gui.target, Target::LinuxX86_64);
    assert_eq!(parsed_gui.mode, Mode::Gui);
    assert_eq!(parsed_gui.entrypoint, "usr/bin/gui.elf");
    assert_eq!(parsed_gui.guest_image.as_deref(), Some("guest/rootfs.tar"));

    // 3. Reject entrypoint outside guest/ when guest_image is None.
    let bad_entry = pack_app(&AppPackSpec {
        app_id: "org.example.bad-entry".into(),
        app_name: "Bad Entry".into(),
        app_version: "0.1.0".into(),
        target: Target::LinuxX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "bin/app.elf".into(),
        launch_bin: fake_launch.clone(),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("bad-entry"),
        archive_out: None,
        signing_key_pem: None,
    });
    assert!(bad_entry.is_err());

    // 4. Reject guest_image outside guest/.
    let bad_img = pack_app(&AppPackSpec {
        app_id: "org.example.bad-img".into(),
        app_name: "Bad Img".into(),
        app_version: "0.1.0".into(),
        target: Target::LinuxX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "bin/app.elf".into(),
        launch_bin: fake_launch,
        worker_bin: None,
        guest_source: Some(src_tar),
        guest_image: Some("rootfs.tar".into()),
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("bad-img"),
        archive_out: None,
        signing_key_pem: None,
    });
    assert!(bad_img.is_err());
}

#[test]
fn pack_app_worker_isolation_stages_worker_and_rejects_missing_worker_bin() {
    let dir = tempfile::tempdir().unwrap();
    let fake_launch = dir.path().join("launch-stub");
    let fake_worker = dir.path().join("vaahana-worker-stub");
    fs::write(&fake_launch, minimal_aarch64_cdylib("launch")).unwrap();
    fs::write(&fake_worker, minimal_aarch64_cdylib("vaahana-worker")).unwrap();

    // 1. Refuses missing worker_bin (None) when isolation = Worker.
    let err_none = pack_app(&AppPackSpec {
        app_id: "org.example.worker-missing".into(),
        app_name: "Worker Missing".into(),
        app_version: "0.1.0".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Gui,
        isolation: IsolationMode::Worker,
        entrypoint: "guest/app.exe".into(),
        launch_bin: fake_launch.clone(),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("worker-none"),
        archive_out: None,
        signing_key_pem: None,
    });
    assert!(err_none.is_err());

    // 2. Refuses nonexistent worker_bin path when isolation = Worker.
    let err_nonexistent = pack_app(&AppPackSpec {
        app_id: "org.example.worker-nofile".into(),
        app_name: "Worker Nofile".into(),
        app_version: "0.1.0".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Gui,
        isolation: IsolationMode::Worker,
        entrypoint: "guest/app.exe".into(),
        launch_bin: fake_launch.clone(),
        worker_bin: Some(dir.path().join("does-not-exist")),
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("worker-nofile"),
        archive_out: None,
        signing_key_pem: None,
    });
    assert!(err_nonexistent.is_err());

    // 3. Valid worker bundle via CLI (--isolation worker --worker <path>).
    let out_worker = dir.path().join("worker-bundle");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_peregrinus-pack"))
        .args([
            "app",
            "--id",
            "org.example.worker-gui",
            "--name",
            "Worker GUI",
            "--target",
            "windows-x86_64",
            "--mode",
            "gui",
            "--isolation",
            "worker",
            "--launch",
            fake_launch.to_str().unwrap(),
            "--worker",
            fake_worker.to_str().unwrap(),
            "--out",
            out_worker.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let worker_dst = out_worker.join("bin/vaahana-worker");
    assert!(worker_dst.is_file());
    let mode = fs::metadata(&worker_dst).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);

    let atrium_toml = fs::read_to_string(out_worker.join("atrium.toml")).unwrap();
    let parsed_atrium = portcullis_toml::Manifest::from_str(&atrium_toml).unwrap();
    assert!(portcullis_toml::validate(&parsed_atrium).is_ok());
    let w = parsed_atrium.worker("vaahana-worker").unwrap();
    assert_eq!(w.entry, "bin/vaahana-worker");
    assert_eq!(w.input, portcullis_toml::WorkerInput::Message);
    assert_eq!(w.lifetime, portcullis_toml::WorkerLifetime::Session);
    assert_eq!(w.memory.as_deref(), Some("512M"));
    assert_eq!(w.isolation, portcullis_toml::WorkerIsolation::Jail);

    let p_toml = fs::read_to_string(out_worker.join("peregrinus.toml")).unwrap();
    let parsed_p = PeregrinusManifest::parse(&p_toml).unwrap();
    assert_eq!(parsed_p.isolation, IsolationMode::Worker);
}

#[test]
fn pack_app_hardens_guest_dir_copy_against_symlinks_hardlinks_and_special_modes() {
    let dir = tempfile::tempdir().unwrap();
    let fake_launch = dir.path().join("launch-stub");
    fs::write(&fake_launch, minimal_aarch64_cdylib("launch")).unwrap();

    // 1. Permission clamping: 0o4777 source file in guest dir becomes <= 0o755.
    let guest_ok = dir.path().join("guest-ok");
    fs::create_dir_all(&guest_ok).unwrap();
    let exe = guest_ok.join("app.exe");
    fs::write(&exe, b"MZ").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o4777)).unwrap();
    let out_ok = dir.path().join("out-ok");
    pack_app(&AppPackSpec {
        app_id: "org.example.perm-clamp".into(),
        app_name: "Perm Clamp".into(),
        app_version: "0.1.0".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/app.exe".into(),
        launch_bin: fake_launch.clone(),
        worker_bin: None,
        guest_source: Some(guest_ok),
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: out_ok.clone(),
        archive_out: None,
        signing_key_pem: None,
    })
    .unwrap();
    let staged_mode = fs::metadata(out_ok.join("guest/app.exe"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(staged_mode, 0o755);

    // 2. Reject symlink inside guest_source dir.
    let guest_sym = dir.path().join("guest-sym");
    fs::create_dir_all(&guest_sym).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", guest_sym.join("app.exe")).unwrap();
    assert!(pack_app(&AppPackSpec {
        app_id: "org.example.sym-reject".into(),
        app_name: "Sym Reject".into(),
        app_version: "0.1.0".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/app.exe".into(),
        launch_bin: fake_launch.clone(),
        worker_bin: None,
        guest_source: Some(guest_sym),
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("out-sym"),
        archive_out: None,
        signing_key_pem: None,
    })
    .is_err());

    // 3. Reject hardlink (nlink > 1) inside guest_source dir.
    let guest_hl = dir.path().join("guest-hl");
    fs::create_dir_all(&guest_hl).unwrap();
    let orig = dir.path().join("orig.exe");
    fs::write(&orig, b"MZ").unwrap();
    fs::hard_link(&orig, guest_hl.join("app.exe")).unwrap();
    assert!(pack_app(&AppPackSpec {
        app_id: "org.example.hl-reject".into(),
        app_name: "HL Reject".into(),
        app_version: "0.1.0".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/app.exe".into(),
        launch_bin: fake_launch,
        worker_bin: None,
        guest_source: Some(guest_hl),
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("out-hl"),
        archive_out: None,
        signing_key_pem: None,
    })
    .is_err());
}


#[test]
fn a_native_lane_bundle_asks_for_the_windows_class_and_keeps_the_shared_runtime() {
    use peregrinus_pack::{render_app_atrium_toml_with, Extras, RuntimeLink};
    let dir = tempfile::tempdir().unwrap();
    let spec = |target, isolation| AppPackSpec {
        app_id: "org.example.linked".into(),
        app_name: "Linked".into(),
        app_version: "1".into(),
        target,
        mode: Mode::Gui,
        isolation,
        entrypoint: "guest/app.exe".into(),
        launch_bin: dir.path().join("x"),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("x"),
        archive_out: None,
        signing_key_pem: None,
    };
    let win = spec(Target::WindowsX86_64, IsolationMode::InProcess);
    // The shared form is what it was.
    let shared = render_app_atrium_toml_with(&win, &Extras::default()).unwrap();
    assert!(shared.contains("syscalls = \"app\"") && shared.contains("[[shared-runtime]]"));
    assert_eq!(shared, peregrinus_pack::render_app_atrium_toml(&win).unwrap());
    // The native lane: the windows class, and the shared runtime as usual.
    let native = render_app_atrium_toml_with(&win, &Extras { link: RuntimeLink::SharedNative, ..Extras::default() }).unwrap();
    assert!(native.contains("syscalls = \"windows\"") && native.contains("[[shared-runtime]]"), "{native}");
    assert_eq!(native.replace("syscalls = \"windows\"", "syscalls = \"app\""), shared);
    assert!(render_app_atrium_toml_with(&spec(Target::LinuxX86_64, IsolationMode::InProcess), &Extras { link: RuntimeLink::SharedNative, ..Extras::default() }).is_err());
}

#[test]
fn system_fonts_adds_the_read_only_font_library_and_nothing_else() {
    use peregrinus_pack::{render_app_atrium_toml_with, Extras, RuntimeLink, SYSTEM_FONTS_DIR};
    let dir = tempfile::tempdir().unwrap();
    let spec = |mode| AppPackSpec {
        app_id: "org.example.text".into(),
        app_name: "Text".into(),
        app_version: "1".into(),
        target: Target::WindowsX86_64,
        mode,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/app.exe".into(),
        launch_bin: dir.path().join("x"),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("x"),
        archive_out: None,
        signing_key_pem: None,
    };
    let plain = Extras { link: RuntimeLink::SharedNative, ..Extras::default() };
    // The network capability is written as asked, next to the Windows class the manifest names.
    let win_spec = spec(Mode::Gui);
    let net = render_app_atrium_toml_with(&win_spec, &Extras { network: peregrinus_pack::Network::Loopback, ..plain }).unwrap();
    assert!(net.contains("syscalls = \"windows\"\nnetwork = \"loopback\"\n"), "{net}");
    assert!(!render_app_atrium_toml_with(&win_spec, &plain).unwrap().contains("network"));
    let bar = render_app_atrium_toml_with(&win_spec, &Extras { bar_menu: true, ..plain }).unwrap();
    assert!(bar.contains("\nstatus-item = true\n"), "{bar}");
    let fonts = Extras { system_fonts: true, ..plain };
    let without = render_app_atrium_toml_with(&spec(Mode::Gui), &plain).unwrap();
    let with = render_app_atrium_toml_with(&spec(Mode::Gui), &fonts).unwrap();
    assert!(!without.contains("fonts"), "{without}");
    // The manifest parses to exactly one read-only path, the font library.
    let m = portcullis_toml::Manifest::from_str(&with).unwrap();
    let f = m.capabilities.fonts.as_ref().expect("a fonts capability");
    assert_eq!((f.mode.as_str(), f.paths.as_slice()), ("read-only", &[SYSTEM_FONTS_DIR.to_string()][..]));
    assert!(m.capabilities.filesystem.is_none() && m.capabilities.network.is_none());
    // Taking the section out gives the manifest without it: nothing else changed.
    let section = format!("\n[capabilities.fonts]\nmode = \"read-only\"\npaths = [\"{SYSTEM_FONTS_DIR}\"]\n");
    assert_eq!(with.replace(&section, ""), without);
    // A program with no window draws no text.
    assert!(render_app_atrium_toml_with(&spec(Mode::Cli), &fonts).is_err());
}

#[test]
fn starting_programs_asks_for_the_spawn_class_with_a_memory_limit() {
    use peregrinus_pack::{render_app_atrium_toml_with, Extras, RuntimeLink};
    let dir = tempfile::tempdir().unwrap();
    let spec = AppPackSpec {
        app_id: "org.example.spawn".into(),
        app_name: "Spawn".into(),
        app_version: "1".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Gui,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/app.exe".into(),
        launch_bin: dir.path().join("x"),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("x"),
        archive_out: None,
        signing_key_pem: None,
    };
    let native = Extras { link: RuntimeLink::SharedNative, ..Extras::default() };
    let plain = render_app_atrium_toml_with(&spec, &native).unwrap();
    assert!(plain.contains("syscalls = \"windows\"\n") && !plain.contains("[resources]"), "{plain}");
    let text = render_app_atrium_toml_with(&spec, &Extras { start_programs_mb: Some(1024), ..native }).unwrap();
    assert!(text.contains("syscalls = \"windows-spawn\"\n"), "{text}");
    let m = portcullis_toml::Manifest::from_str(&text).unwrap();
    assert_eq!(m.resources.as_ref().and_then(|r| r.memory.as_deref()), Some("1024M"));
    // Taking the two changes out gives the manifest without the option: nothing else changed.
    assert_eq!(text.replace("windows-spawn", "windows").replace("\n[resources]\nmemory = \"1024M\"\n", ""), plain);
    assert!(render_app_atrium_toml_with(&spec, &Extras { start_programs_mb: Some(0), ..native }).is_err());
    assert!(render_app_atrium_toml_with(&spec, &Extras { start_programs_mb: Some(512), ..Extras::default() }).is_err(),
        "not without the native lane");
}

#[test]
fn fixed_entry_arguments_land_in_the_peregrinus_manifest_and_are_bounded() {
    use peregrinus_pack::render_peregrinus_toml_with_args;
    let dir = tempfile::tempdir().unwrap();
    let spec = AppPackSpec {
        app_id: "org.example.args".into(),
        app_name: "Args".into(),
        app_version: "1".into(),
        target: Target::WindowsX86_64,
        mode: Mode::Cli,
        isolation: IsolationMode::InProcess,
        entrypoint: "guest/app.exe".into(),
        launch_bin: dir.path().join("x"),
        worker_bin: None,
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("x"),
        archive_out: None,
        signing_key_pem: None,
    };
    let none = render_peregrinus_toml_with_args(&spec, &[]).unwrap();
    assert_eq!(none, peregrinus_pack::render_peregrinus_toml(&spec).unwrap());
    let text = render_peregrinus_toml_with_args(&spec, &["run".into(), "a b".into(), "c\"d".into()]).unwrap();
    let m = peregrinus_manifest::PeregrinusManifest::parse(&text).unwrap();
    assert_eq!(m.args, ["run", "a b", "c\"d"]);
    assert!(render_peregrinus_toml_with_args(&spec, &["a\0b".into()]).is_err(), "the manifest's own checks apply");
}
