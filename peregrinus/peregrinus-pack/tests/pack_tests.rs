use std::fs;

use opifex_catalog::runtime::Package;
use peregrinus_manifest::{Mode, PeregrinusManifest, Target};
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
        entrypoint: "guest/demo.exe".into(),
        launch_bin: fake_launch.clone(),
        guest_source: None,
        guest_image: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: gui_dir.clone(),
        archive_out: Some(gui_archive.clone()),
        signing_key_pem: None,
    })
    .unwrap();

    assert_eq!(gui_manifest.capabilities.graphics.as_deref(), Some("fresco"));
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
        entrypoint: "guest/tool".into(),
        launch_bin: fake_launch,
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
        entrypoint: "guest/ok".into(),
        launch_bin: dir.path().join("x"),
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
            entrypoint: "guest/ok".into(),
            launch_bin: dir.path().join("x"),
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
        entrypoint: "bin/app.elf".into(),
        launch_bin: fake_launch.clone(),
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
        entrypoint: "bin/app.elf".into(),
        launch_bin: fake_launch.clone(),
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
        entrypoint: "bin/app.elf".into(),
        launch_bin: fake_launch,
        guest_source: Some(src_tar),
        guest_image: Some("rootfs.tar".into()),
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        out_dir: dir.path().join("bad-img"),
        archive_out: None,
        signing_key_pem: None,
    });
    assert!(bad_img.is_err());
}

