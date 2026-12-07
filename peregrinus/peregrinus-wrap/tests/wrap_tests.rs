use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use miniz_oxide::deflate::compress_to_vec;
use peregrinus_manifest::{IsolationMode, Mode, PeregrinusManifest, Target};
use peregrinus_pack::DEFAULT_RUNTIME_ABI;
use peregrinus_wrap::inspect_report::ExtractedFile;
use peregrinus_wrap::keygen::ensure_local_wrap_key;
use peregrinus_wrap::pe_elf::{probe_bytes, ProbeKind};
use peregrinus_wrap::stage_io::copy_validated_stage_files;
use peregrinus_wrap::tar_pack::pack_stage_to_rootfs_tar;
use peregrinus_wrap::zip_safe::unpack_to_dirfd;
use peregrinus_wrap::{validate_wrap_app_id, wrap_artifact, WrapOptions};
use portcullis_sig::{new_key, sig_from_base64, verify_one, SigError};
use std::os::fd::AsRawFd;

fn minimal_aarch64_stub(soname: &str) -> Vec<u8> {
    let mut strtab = vec![0u8];
    let soname_off = strtab.len() as u64;
    strtab.extend_from_slice(soname.as_bytes());
    strtab.push(0);

    let ph_off = 64usize;
    let str_off = ph_off + 2 * 56;
    let dyn_off = str_off + strtab.len();
    let dynv: [(u64, u64); 3] = [(5, str_off as u64), (14, soname_off), (0, 0)];
    let total = dyn_off + dynv.len() * 16;
    let mut b = vec![0u8; total];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[6] = 1;
    b[16..18].copy_from_slice(&3u16.to_le_bytes());
    b[18..20].copy_from_slice(&183u16.to_le_bytes());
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
    phdr(0, 1, 0, total as u64);
    phdr(1, 2, dyn_off as u64, (dynv.len() * 16) as u64);
    b[str_off..dyn_off].copy_from_slice(&strtab);
    for (i, (tag, val)) in dynv.iter().enumerate() {
        let p = dyn_off + i * 16;
        b[p..p + 8].copy_from_slice(&tag.to_le_bytes());
        b[p + 8..p + 16].copy_from_slice(&val.to_le_bytes());
    }
    b
}

fn make_pe(machine: u16, opt_magic: u16, subsystem: u16, characteristics: u16) -> Vec<u8> {
    let pe_off = 0x80usize;
    let opt_size = 0xf0usize;
    let mut b = vec![0u8; pe_off + 4 + 20 + opt_size];
    b[0..2].copy_from_slice(b"MZ");
    b[0x3c..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
    b[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
    let coff = pe_off + 4;
    b[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
    b[coff + 16..coff + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
    b[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
    let opt = coff + 20;
    b[opt..opt + 2].copy_from_slice(&opt_magic.to_le_bytes());
    b[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
    b
}

fn make_pe32_plus_exe(gui: bool) -> Vec<u8> {
    make_pe(0x8664, 0x020b, if gui { 2 } else { 3 }, 0x0022)
}

fn make_pe32_plus_dll() -> Vec<u8> {
    make_pe(0x8664, 0x020b, 2, 0x2022)
}

fn make_elf64(e_type: u16, e_machine: u16, ei_osabi: u8) -> Vec<u8> {
    let mut b = vec![0u8; 128];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[6] = 1;
    b[7] = ei_osabi;
    b[16..18].copy_from_slice(&e_type.to_le_bytes());
    b[18..20].copy_from_slice(&e_machine.to_le_bytes());
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[52..54].copy_from_slice(&64u16.to_le_bytes());
    b
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

struct ZipInputEntry<'a> {
    name: &'a str,
    method: u16,
    flags: u16,
    ext_attr: u32,
    compressed: Vec<u8>,
    declared_uncomp: u32,
    crc: u32,
}

fn build_zip(entries: &[ZipInputEntry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for e in entries {
        let lfh_off = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&e.flags.to_le_bytes());
        out.extend_from_slice(&e.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&e.crc.to_le_bytes());
        out.extend_from_slice(&(e.compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&e.declared_uncomp.to_le_bytes());
        out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(e.name.as_bytes());
        out.extend_from_slice(&e.compressed);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // version made by: Unix
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&e.flags.to_le_bytes());
        cd.extend_from_slice(&e.method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&e.crc.to_le_bytes());
        cd.extend_from_slice(&(e.compressed.len() as u32).to_le_bytes());
        cd.extend_from_slice(&e.declared_uncomp.to_le_bytes());
        cd.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // int attr
        cd.extend_from_slice(&e.ext_attr.to_le_bytes());
        cd.extend_from_slice(&lfh_off.to_le_bytes());
        cd.extend_from_slice(e.name.as_bytes());
    }

    let cd_off = out.len() as u32;
    let cd_sz = cd.len() as u32;
    out.extend_from_slice(&cd);

    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_sz.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn inspector_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_peregrinus-wrap-inspect"))
}

fn wrapper_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_peregrinus-wrap"))
}

fn open_dirfd(path: &Path) -> fs::File {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .unwrap()
}

#[test]
fn pe32_plus_cli_and_gui_wrapping_and_key_separation() {
    let dir = tempfile::tempdir().unwrap();
    let launch = dir.path().join("launch");
    fs::write(&launch, minimal_aarch64_stub("launch")).unwrap();
    let key_dir = dir.path().join("local-keys");

    // 1. PE32+ CLI
    let cli_exe = dir.path().join("MyTool.exe");
    fs::write(&cli_exe, make_pe32_plus_exe(false)).unwrap();
    let cli_out = dir.path().join("cli-bundle");
    let cli_archive = dir.path().join("cli.insula");
    let res_cli = wrap_artifact(&WrapOptions {
        input_path: cli_exe,
        out_dir: cli_out.clone(),
        archive_out: Some(cli_archive.clone()),
        launch_bin: launch.clone(),
        worker_bin: None,
        isolation: IsolationMode::InProcess,
        app_id: None,
        app_name: None,
        app_version: "0.1.0".into(),
        mode: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        key_dir: Some(key_dir.clone()),
        inspector_bin: Some(inspector_path()),
    })
    .unwrap();

    assert_eq!(res_cli.app_id, "local.wrap.mytool");
    assert_eq!(res_cli.report.target, Target::WindowsX86_64);
    assert_eq!(res_cli.report.detected_mode, Mode::Cli);
    assert!(res_cli.manifest.capabilities.graphics.is_none());
    assert!(res_cli.manifest.capabilities.network.is_none());
    assert!(res_cli.manifest.capabilities.filesystem.is_none());
    assert!(cli_out.join("guest/MyTool.exe").is_file());
    assert!(cli_archive.is_file());

    let p_toml = PeregrinusManifest::parse(&fs::read_to_string(cli_out.join("peregrinus.toml")).unwrap()).unwrap();
    assert_eq!(p_toml.target, Target::WindowsX86_64);
    assert_eq!(p_toml.mode, Mode::Cli);
    assert_eq!(p_toml.entrypoint, "guest/MyTool.exe");
    assert!(p_toml.guest_image.is_none());

    // P-256 key separation verification: verifies under local_pub, fails under other_pub.
    let manifest_bytes = fs::read(cli_out.join("atrium.toml")).unwrap();
    let sig_b64 = fs::read_to_string(cli_out.join("atrium.toml.sig")).unwrap();
    let sig_der = sig_from_base64(&sig_b64).unwrap();
    assert_eq!(verify_one(&manifest_bytes, &sig_der, &res_cli.keys.public_pem), Ok(()));

    let (_other_priv, other_pub) = new_key([42u8; 32]).unwrap();
    assert_eq!(
        verify_one(&manifest_bytes, &sig_der, &other_pub),
        Err(SigError::Untrusted)
    );

    // Verify private key mode is 0600 and key dir mode is 0700.
    assert_eq!(
        fs::metadata(&res_cli.keys.key_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&res_cli.keys.key_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );

    // 2. PE32+ GUI via CLI binary
    let gui_exe = dir.path().join("PaintBox.exe");
    fs::write(&gui_exe, make_pe32_plus_exe(true)).unwrap();
    let gui_out = dir.path().join("gui-bundle");
    let status = Command::new(wrapper_bin())
        .args([
            gui_exe.to_str().unwrap(),
            "--launch",
            launch.to_str().unwrap(),
            "--out",
            gui_out.to_str().unwrap(),
            "--key-dir",
            key_dir.to_str().unwrap(),
            "--inspector",
            inspector_path().to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let atrium_gui = portcullis_toml::Manifest::from_str(
        &fs::read_to_string(gui_out.join("atrium.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(atrium_gui.capabilities.graphics.as_deref(), Some("fresco"));
    assert!(atrium_gui.capabilities.network.is_none());
    assert!(gui_out.join("guest/PaintBox.exe").is_file());
}

#[test]
fn linux_elf64_wraps_into_deterministic_guest_rootfs_tar() {
    let dir = tempfile::tempdir().unwrap();
    let launch = dir.path().join("launch");
    fs::write(&launch, minimal_aarch64_stub("launch")).unwrap();
    let worker = dir.path().join("vaahana-worker");
    fs::write(&worker, minimal_aarch64_stub("worker")).unwrap();

    let elf = dir.path().join("linux-tool");
    fs::write(&elf, make_elf64(2, 62, 3)).unwrap();
    let out = dir.path().join("linux-bundle");
    let key_dir = dir.path().join("keys");

    let res = wrap_artifact(&WrapOptions {
        input_path: elf,
        out_dir: out.clone(),
        archive_out: None,
        launch_bin: launch,
        worker_bin: Some(worker),
        isolation: IsolationMode::Worker,
        app_id: Some("local.wrap.linux-tool".into()),
        app_name: Some("Linux Tool".into()),
        app_version: "1.2.3".into(),
        mode: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        key_dir: Some(key_dir),
        inspector_bin: Some(inspector_path()),
    })
    .unwrap();

    assert_eq!(res.report.target, Target::LinuxX86_64);
    assert_eq!(res.report.detected_mode, Mode::Cli);
    assert!(out.join("guest/rootfs.tar").is_file());
    // Zero loose ELFs under guest/!
    assert!(!out.join("guest/linux-tool").exists());
    assert!(out.join("bin/vaahana-worker").is_file());
    assert_eq!(res.manifest.workers.len(), 1);
    assert_eq!(res.manifest.workers[0].name, "vaahana-worker");

    let p = PeregrinusManifest::parse(&fs::read_to_string(out.join("peregrinus.toml")).unwrap())
        .unwrap();
    assert_eq!(p.target, Target::LinuxX86_64);
    assert_eq!(p.isolation, IsolationMode::Worker);
    assert_eq!(p.entrypoint, "guest/linux-tool");
    assert_eq!(p.guest_image.as_deref(), Some("guest/rootfs.tar"));

    // Verify guest/rootfs.tar contains guest/linux-tool USTAR header.
    let tar_bytes = fs::read(out.join("guest/rootfs.tar")).unwrap();
    assert!(tar_bytes.windows(16).any(|w| w == b"guest/linux-tool"));
}

#[test]
fn valid_deflate_zip_wraps_windows_app_with_assets() {
    let dir = tempfile::tempdir().unwrap();
    let launch = dir.path().join("launch");
    fs::write(&launch, minimal_aarch64_stub("launch")).unwrap();

    let exe_raw = make_pe32_plus_exe(true);
    let dll_raw = make_pe32_plus_dll();
    let asset_raw = b"hello from asset\n".to_vec();

    let zip_bytes = build_zip(&[
        ZipInputEntry {
            name: "assets/",
            method: 0,
            flags: 0,
            ext_attr: 0o040755 << 16,
            compressed: vec![],
            declared_uncomp: 0,
            crc: 0,
        },
        ZipInputEntry {
            name: "assets/readme.txt",
            method: 8,
            flags: 0,
            ext_attr: 0o100644 << 16,
            compressed: compress_to_vec(&asset_raw, 6),
            declared_uncomp: asset_raw.len() as u32,
            crc: crc32_ieee(&asset_raw),
        },
        ZipInputEntry {
            name: "helper.dll",
            method: 8,
            flags: 0,
            ext_attr: 0o100644 << 16,
            compressed: compress_to_vec(&dll_raw, 6),
            declared_uncomp: dll_raw.len() as u32,
            crc: crc32_ieee(&dll_raw),
        },
        ZipInputEntry {
            name: "app.exe",
            method: 8,
            flags: 0,
            ext_attr: 0o100755 << 16,
            compressed: compress_to_vec(&exe_raw, 6),
            declared_uncomp: exe_raw.len() as u32,
            crc: crc32_ieee(&exe_raw),
        },
    ]);

    let zip_path = dir.path().join("bundle-download.zip");
    fs::write(&zip_path, &zip_bytes).unwrap();
    let out = dir.path().join("zip-wrapped");

    let res = wrap_artifact(&WrapOptions {
        input_path: zip_path,
        out_dir: out.clone(),
        archive_out: None,
        launch_bin: launch,
        worker_bin: None,
        isolation: IsolationMode::InProcess,
        app_id: None,
        app_name: None,
        app_version: "1.0.0".into(),
        mode: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        key_dir: Some(dir.path().join("keys")),
        inspector_bin: Some(inspector_path()),
    })
    .unwrap();

    assert_eq!(res.app_id, "local.wrap.bundle-download");
    assert_eq!(res.report.entrypoint, "app.exe");
    assert_eq!(res.report.target, Target::WindowsX86_64);
    assert_eq!(res.report.detected_mode, Mode::Gui);
    assert!(out.join("guest/app.exe").is_file());
    assert!(out.join("guest/helper.dll").is_file());
    assert_eq!(fs::read(out.join("guest/assets/readme.txt")).unwrap(), asset_raw);
}

#[test]
fn hostile_zip_traversal_symlink_bomb_and_duplicates_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let payload = make_pe32_plus_exe(false);

    // 1. Path traversal ../evil.exe
    let traversal_zip = build_zip(&[ZipInputEntry {
        name: "../evil.exe",
        method: 0,
        flags: 0,
        ext_attr: 0o100755 << 16,
        compressed: payload.clone(),
        declared_uncomp: payload.len() as u32,
        crc: crc32_ieee(&payload),
    }]);
    let stage1 = dir.path().join("s1");
    fs::create_dir(&stage1).unwrap();
    let d1 = open_dirfd(&stage1);
    let len1 = traversal_zip.len() as u64;
    assert!(unpack_to_dirfd(&mut Cursor::new(&traversal_zip), len1, d1.as_raw_fd()).is_err());

    // 2. Zip symlink
    let link_target = b"/etc/passwd".to_vec();
    let symlink_zip = build_zip(&[ZipInputEntry {
        name: "evil-link",
        method: 0,
        flags: 0,
        ext_attr: 0o120777 << 16,
        compressed: link_target.clone(),
        declared_uncomp: link_target.len() as u32,
        crc: crc32_ieee(&link_target),
    }]);
    let stage2 = dir.path().join("s2");
    fs::create_dir(&stage2).unwrap();
    let d2 = open_dirfd(&stage2);
    let len2 = symlink_zip.len() as u64;
    assert!(unpack_to_dirfd(&mut Cursor::new(symlink_zip), len2, d2.as_raw_fd()).is_err());

    // 3. Zip bomb (claims 64 bytes, inflates to 256 KiB)
    let bomb_raw = vec![b'A'; 256 * 1024];
    let bomb_comp = compress_to_vec(&bomb_raw, 9);
    let bomb_zip = build_zip(&[ZipInputEntry {
        name: "bomb.bin",
        method: 8,
        flags: 0,
        ext_attr: 0o100644 << 16,
        compressed: bomb_comp,
        declared_uncomp: 64,
        crc: crc32_ieee(&bomb_raw),
    }]);
    let stage3 = dir.path().join("s3");
    fs::create_dir(&stage3).unwrap();
    let d3 = open_dirfd(&stage3);
    let len3 = bomb_zip.len() as u64;
    assert!(unpack_to_dirfd(&mut Cursor::new(bomb_zip), len3, d3.as_raw_fd()).is_err());

    // 4. Case-normalized duplicate path
    let dup_zip = build_zip(&[
        ZipInputEntry {
            name: "Foo.txt",
            method: 0,
            flags: 0,
            ext_attr: 0,
            compressed: b"one".to_vec(),
            declared_uncomp: 3,
            crc: crc32_ieee(b"one"),
        },
        ZipInputEntry {
            name: "foo.txt",
            method: 0,
            flags: 0,
            ext_attr: 0,
            compressed: b"two".to_vec(),
            declared_uncomp: 3,
            crc: crc32_ieee(b"two"),
        },
    ]);
    let stage4 = dir.path().join("s4");
    fs::create_dir(&stage4).unwrap();
    let d4 = open_dirfd(&stage4);
    let len4 = dup_zip.len() as u64;
    assert!(unpack_to_dirfd(&mut Cursor::new(dup_zip), len4, d4.as_raw_fd()).is_err());

    // 5. Encrypted zip entry, unsupported compression method, special FIFO file, drive prefix
    for (name, method, flags, ext_attr) in [
        ("secret.exe", 0, 0x0001, 0o100755 << 16),
        ("lzma.exe", 14, 0, 0o100755 << 16),
        ("fifo", 0, 0, 0o010644 << 16),
        ("C:drive.exe", 0, 0, 0o100755 << 16),
    ] {
        let z = build_zip(&[ZipInputEntry {
            name,
            method,
            flags,
            ext_attr,
            compressed: payload.clone(),
            declared_uncomp: payload.len() as u32,
            crc: crc32_ieee(&payload),
        }]);
        let st = tempfile::tempdir().unwrap();
        let dfd = open_dirfd(st.path());
        let zlen = z.len() as u64;
        assert!(
            unpack_to_dirfd(&mut Cursor::new(z), zlen, dfd.as_raw_fd()).is_err(),
            "must reject zip entry {name:?}"
        );
    }

    // 6. End-to-end wrap_artifact rejection of hostile traversal zip and symlink input
    let launch = dir.path().join("launch");
    fs::write(&launch, minimal_aarch64_stub("launch")).unwrap();
    let bad_zip_path = dir.path().join("evil.zip");
    fs::write(&bad_zip_path, &traversal_zip).unwrap();
    assert!(wrap_artifact(&WrapOptions {
        input_path: bad_zip_path,
        out_dir: dir.path().join("evil-out"),
        archive_out: None,
        launch_bin: launch.clone(),
        worker_bin: None,
        isolation: IsolationMode::InProcess,
        app_id: None,
        app_name: None,
        app_version: "0.1.0".into(),
        mode: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        key_dir: Some(dir.path().join("keys")),
        inspector_bin: Some(inspector_path()),
    })
    .is_err());

    let real_exe = dir.path().join("real.exe");
    fs::write(&real_exe, &payload).unwrap();
    let sym_exe = dir.path().join("symlink.exe");
    std::os::unix::fs::symlink(&real_exe, &sym_exe).unwrap();
    assert!(wrap_artifact(&WrapOptions {
        input_path: sym_exe,
        out_dir: dir.path().join("sym-out"),
        archive_out: None,
        launch_bin: launch,
        worker_bin: None,
        isolation: IsolationMode::InProcess,
        app_id: None,
        app_name: None,
        app_version: "0.1.0".into(),
        mode: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        key_dir: Some(dir.path().join("keys")),
        inspector_bin: Some(inspector_path()),
    })
    .is_err());
}

#[test]
fn rejects_unsupported_binaries_protected_key_dirs_and_reserved_app_ids() {
    // 1. 32-bit PE32 (0x014c) & ARM64 PE & Mach-O & script & truncated
    let pe32 = make_pe(0x014c, 0x010b, 3, 0x0102);
    assert!(probe_bytes(&pe32).is_err());

    let pe_arm64 = make_pe(0xaa64, 0x020b, 3, 0x0022);
    assert!(probe_bytes(&pe_arm64).is_err());

    let elf_arm64 = make_elf64(2, 183, 0);
    assert!(probe_bytes(&elf_arm64).is_err());

    let macho = [0xcf, 0xfa, 0xed, 0xfe, 0, 0, 0, 0];
    assert!(probe_bytes(&macho).is_err());

    let script = b"#!/bin/sh\necho pwn\n";
    assert!(probe_bytes(script).is_err());

    let truncated_pe = b"MZ\x00\x00";
    assert!(probe_bytes(truncated_pe).is_err());

    // Sanity: valid PE32+ and x86_64 ELF64 succeed
    assert_eq!(probe_bytes(&make_pe32_plus_exe(false)).unwrap().kind, ProbeKind::Pe32Plus);
    assert_eq!(probe_bytes(&make_elf64(3, 62, 0)).unwrap().kind, ProbeKind::Elf64);

    // 2. Refuse /etc/atrium/publishers and variants in ensure_local_wrap_key
    for bad in [
        Path::new("/etc/atrium/publishers"),
        Path::new("/etc/atrium"),
        Path::new("/ETC/ATRIUM/publishers/local"),
        Path::new("/etc/atrium/../atrium/publishers"),
    ] {
        assert!(ensure_local_wrap_key(bad).is_err(), "must reject {bad:?}");
    }

    // 3. Refuse org.atrium.* and dev.* app IDs
    for bad_id in ["org.atrium.evil", "org.atrium", "dev.myworkspace.app", "dev"] {
        assert!(validate_wrap_app_id(bad_id).is_err(), "must reject {bad_id:?}");
    }
    assert!(validate_wrap_app_id("local.wrap.good-app").is_ok());

    // 4. End-to-end wrap_artifact refusal of 32-bit PE and org.atrium.* ID
    let dir = tempfile::tempdir().unwrap();
    let launch = dir.path().join("launch");
    fs::write(&launch, minimal_aarch64_stub("launch")).unwrap();
    let pe32_path = dir.path().join("old32.exe");
    fs::write(&pe32_path, &pe32).unwrap();
    assert!(wrap_artifact(&WrapOptions {
        input_path: pe32_path,
        out_dir: dir.path().join("out-32"),
        archive_out: None,
        launch_bin: launch.clone(),
        worker_bin: None,
        isolation: IsolationMode::InProcess,
        app_id: None,
        app_name: None,
        app_version: "0.1.0".into(),
        mode: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        key_dir: Some(dir.path().join("keys")),
        inspector_bin: Some(inspector_path()),
    })
    .is_err());

    let valid_pe = dir.path().join("ok.exe");
    fs::write(&valid_pe, make_pe32_plus_exe(false)).unwrap();
    assert!(wrap_artifact(&WrapOptions {
        input_path: valid_pe,
        out_dir: dir.path().join("out-org"),
        archive_out: None,
        launch_bin: launch,
        worker_bin: None,
        isolation: IsolationMode::InProcess,
        app_id: Some("org.atrium.spoof".into()),
        app_name: None,
        app_version: "0.1.0".into(),
        mode: None,
        runtime_abi: DEFAULT_RUNTIME_ABI.into(),
        key_dir: Some(dir.path().join("keys")),
        inspector_bin: Some(inspector_path()),
    })
    .is_err());
}

#[test]
fn refuses_stage_dir_intermediate_symlink_hardlink_and_lfh_cd_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let secret = outside.join("secret.txt");
    fs::write(&secret, b"top-secret").unwrap();

    // 1. Intermediate directory symlink inside stage_dir (stage/sub -> outside)
    let stage = dir.path().join("stage");
    fs::create_dir(&stage).unwrap();
    std::os::unix::fs::symlink(&outside, stage.join("sub")).unwrap();
    let files = vec![ExtractedFile {
        path: "sub/secret.txt".into(),
        size: 10,
        executable: false,
    }];
    let clean_dst = dir.path().join("clean");
    fs::create_dir(&clean_dst).unwrap();
    assert!(copy_validated_stage_files(&stage, &clean_dst, &files).is_err());
    assert!(pack_stage_to_rootfs_tar(&stage, &files, &dir.path().join("out.tar")).is_err());

    // 2. Hardlink (nlink > 1) inside stage_dir
    let hard_stage = dir.path().join("hard-stage");
    fs::create_dir(&hard_stage).unwrap();
    let hard_dst = hard_stage.join("linked.bin");
    fs::hard_link(&secret, &hard_dst).unwrap();
    let hard_files = vec![ExtractedFile {
        path: "linked.bin".into(),
        size: 10,
        executable: false,
    }];
    let clean_dst2 = dir.path().join("clean2");
    fs::create_dir(&clean_dst2).unwrap();
    assert!(copy_validated_stage_files(&hard_stage, &clean_dst2, &hard_files).is_err());
    assert!(pack_stage_to_rootfs_tar(&hard_stage, &hard_files, &dir.path().join("out2.tar")).is_err());

    // 3. Mismatched LFH vs CD filename in ZIP
    let payload = make_pe32_plus_exe(false);
    let mut bad_zip = build_zip(&[ZipInputEntry {
        name: "good.exe",
        method: 0,
        flags: 0,
        ext_attr: 0o100755 << 16,
        compressed: payload.clone(),
        declared_uncomp: payload.len() as u32,
        crc: crc32_ieee(&payload),
    }]);
    // Mutate LFH filename at offset 30..38 from "good.exe" to "evil.exe" while CD stays "good.exe".
    assert_eq!(&bad_zip[30..38], b"good.exe");
    bad_zip[30..38].copy_from_slice(b"evil.exe");
    let z_stage = dir.path().join("z-stage");
    fs::create_dir(&z_stage).unwrap();
    let z_fd = open_dirfd(&z_stage);
    let z_len = bad_zip.len() as u64;
    assert!(unpack_to_dirfd(&mut Cursor::new(&bad_zip), z_len, z_fd.as_raw_fd()).is_err());
}
