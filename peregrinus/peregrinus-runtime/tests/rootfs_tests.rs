use std::fs;
use std::os::unix::fs::PermissionsExt;

use peregrinus::rootfs::{
    create_private_dir, create_private_short_dir, extract_rootfs_tar,
    extract_rootfs_to_private_dir, resolve_entrypoint_in_rootfs, resolve_overlay_base,
    RootfsError, MAX_TAR_ENTRIES, MAX_TAR_FILE_BYTES,
};

fn build_ustar_header(
    name: &[u8],
    mode: u32,
    size: u64,
    typeflag: u8,
    linkname: &[u8],
    prefix: &[u8],
) -> [u8; 512] {
    let mut h = [0u8; 512];
    let n_len = name.len().min(100);
    h[..n_len].copy_from_slice(&name[..n_len]);
    let mode_s = format!("{mode:07o}\0");
    h[100..108].copy_from_slice(mode_s.as_bytes());
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    let size_s = format!("{size:011o}\0");
    h[124..136].copy_from_slice(size_s.as_bytes());
    h[136..148].copy_from_slice(b"00000000000\0");
    h[148..156].fill(b' ');
    h[156] = typeflag;
    let l_len = linkname.len().min(100);
    h[157..157 + l_len].copy_from_slice(&linkname[..l_len]);
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let p_len = prefix.len().min(155);
    h[345..345 + p_len].copy_from_slice(&prefix[..p_len]);

    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    let csum_s = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(csum_s.as_bytes());
    h
}

fn push_tar_entry(
    out: &mut Vec<u8>,
    name: &[u8],
    mode: u32,
    typeflag: u8,
    linkname: &[u8],
    prefix: &[u8],
    data: &[u8],
) {
    let h = build_ustar_header(name, mode, data.len() as u64, typeflag, linkname, prefix);
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    let rem = data.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
}

fn finish_tar(out: &mut Vec<u8>) {
    out.resize(out.len() + 1024, 0);
}

#[test]
fn valid_ustar_extraction_to_private_overlay_and_entrypoint_resolution() {
    let overlay_dir = tempfile::tempdir().unwrap();
    let mut tar = Vec::new();
    push_tar_entry(&mut tar, b"usr/", 0o755, b'5', b"", b"", b"");
    push_tar_entry(&mut tar, b"usr/bin/", 0o755, b'5', b"", b"", b"");
    push_tar_entry(&mut tar, b"bin/", 0o755, b'5', b"", b"", b"");
    push_tar_entry(
        &mut tar,
        b"tool",
        0o755,
        b'0',
        b"",
        b"usr/bin",
        b"#!/bin/sh\necho ok\n",
    );
    push_tar_entry(
        &mut tar,
        b"bin/sh",
        0o777,
        b'2',
        b"../usr/bin/tool",
        b"",
        b"",
    );
    push_tar_entry(
        &mut tar,
        b"bin/tool-hard",
        0o755,
        b'1',
        b"usr/bin/tool",
        b"",
        b"",
    );
    finish_tar(&mut tar);

    let tar_path = overlay_dir.path().join("rootfs.tar");
    fs::write(&tar_path, &tar).unwrap();

    let base = resolve_overlay_base(Some(overlay_dir.path()), None).unwrap();
    assert_eq!(base, overlay_dir.path());

    let (guard, report) = extract_rootfs_to_private_dir(&tar_path, &base).unwrap();
    assert_eq!(report.entries, 6);
    assert_eq!(report.total_bytes, 18);

    // Private extraction directory must be 0700 and located under overlay_dir, never /tmp.
    assert!(guard.path().starts_with(overlay_dir.path()));
    let mode = fs::symlink_metadata(guard.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700);

    let resolved = resolve_entrypoint_in_rootfs(guard.path(), "bin/sh").unwrap();
    assert_eq!(fs::read_to_string(&resolved).unwrap(), "#!/bin/sh\necho ok\n");
    assert_eq!(
        fs::read_to_string(guard.path().join("bin/tool-hard")).unwrap(),
        "#!/bin/sh\necho ok\n"
    );

    let extracted_path = guard.path().to_path_buf();
    drop(guard);
    assert!(!extracted_path.exists());
}

#[test]
fn rejects_dotdot_and_leading_slash_and_embedded_nul() {
    for bad_name in [
        b"../escape".as_slice(),
        b"bin/../../escape".as_slice(),
        b"./../escape".as_slice(),
        b"/etc/passwd".as_slice(),
        b"bin/app\0../evil".as_slice(),
        b"bin\\evil".as_slice(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "neg").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, bad_name, 0o644, b'0', b"", b"", b"x");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(
            matches!(err, RootfsError::InvalidPath(_)),
            "expected InvalidPath for {bad_name:?}, got {err:?}"
        );
    }
}

#[test]
fn rejects_symlink_escapes_and_chains_and_parent_traversal() {
    // 1. Direct relative escape
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "sym1").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(
            &mut tar,
            b"bin/escape",
            0o777,
            b'2',
            b"../../etc/passwd",
            b"",
            b"",
        );
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LinkEscape(_)), "got {err:?}");
    }

    // 2. Absolute symlink target
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "sym2").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"bin/abs", 0o777, b'2', b"/etc/passwd", b"", b"");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LinkEscape(_)), "got {err:?}");
    }

    // 3. Chained symlink escape (a/b -> .., a/c -> b/..)
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "sym3").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"a/", 0o755, b'5', b"", b"", b"");
        push_tar_entry(&mut tar, b"a/b", 0o777, b'2', b"..", b"", b"");
        push_tar_entry(&mut tar, b"a/c", 0o777, b'2', b"b/..", b"", b"");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LinkEscape(_)), "got {err:?}");
    }

    // 4. Writing a file through an extracted symlink directory
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "sym4").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"a/", 0o755, b'5', b"", b"", b"");
        push_tar_entry(&mut tar, b"a/sub", 0o777, b'2', b"..", b"", b"");
        push_tar_entry(&mut tar, b"a/sub/pwn", 0o644, b'0', b"", b"", b"evil");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LinkEscape(_)), "got {err:?}");
    }
}

#[test]
fn rejects_hardlink_escapes_and_symlink_targets() {
    let dir = tempfile::tempdir().unwrap();
    let guard = create_private_dir(dir.path(), "hl").unwrap();
    let mut tar = Vec::new();
    push_tar_entry(&mut tar, b"bin/hl", 0o644, b'1', b"../etc/passwd", b"", b"");
    finish_tar(&mut tar);
    let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
    assert!(matches!(err, RootfsError::InvalidPath(_)), "got {err:?}");

    let dir2 = tempfile::tempdir().unwrap();
    let guard2 = create_private_dir(dir2.path(), "hl2").unwrap();
    let mut tar2 = Vec::new();
    push_tar_entry(&mut tar2, b"real", 0o644, b'0', b"", b"", b"ok");
    push_tar_entry(&mut tar2, b"sym", 0o777, b'2', b"real", b"", b"");
    push_tar_entry(&mut tar2, b"hl", 0o644, b'1', b"sym", b"", b"");
    finish_tar(&mut tar2);
    let err2 = extract_rootfs_tar(&tar2[..], guard2.path()).unwrap_err();
    assert!(matches!(err2, RootfsError::LinkEscape(_)), "got {err2:?}");
}

#[test]
fn rejects_device_nodes_fifos_and_special_mode_bits() {
    for tf in *b"346xL" {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "dev").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"dev/node", 0o644, tf, b"", b"", b"");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(
            matches!(err, RootfsError::UnsupportedType(t) if t == tf),
            "expected UnsupportedType({tf}) got {err:?}"
        );
    }

    for bad_mode in [0o4755u32, 0o2755u32, 0o1777u32] {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "mode").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"bin/suid", bad_mode, b'0', b"", b"", b"x");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(
            matches!(err, RootfsError::InvalidMode(m) if m == bad_mode),
            "expected InvalidMode(0o{bad_mode:o}), got {err:?}"
        );
    }
}

#[test]
fn rejects_tar_bombs_over_file_total_and_entry_limits() {
    // 1. Single file > 64 MiB rejected immediately from header without reading payload.
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "bomb1").unwrap();
        let mut tar = Vec::new();
        let h = build_ustar_header(b"huge", 0o644, MAX_TAR_FILE_BYTES + 1, b'0', b"", b"");
        tar.extend_from_slice(&h);
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LimitExceeded(_)), "got {err:?}");
    }

    // 2. Cumulative declared file sizes > 256 MiB (e.g. five 60 MiB headers, truncated before body)
    //Wait: test exact total check using 4x64MiB + 1 byte? Let's test 4 empty headers? No, 5 entries of 60 MiB would need payload to advance to next header, so use a tiny 5-entry header-only or 64 MiB zero-bytes reader!
    // Even simpler: use std::io::Chain to feed 4 x 64 MiB zero files + 1 x 1 MiB file without allocating 256 MiB in RAM!
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "bomb2").unwrap();
        let chunk_sz = MAX_TAR_FILE_BYTES; // 64 MiB
        let h1 = build_ustar_header(b"f1", 0o644, chunk_sz, b'0', b"", b"");
        let h2 = build_ustar_header(b"f2", 0o644, chunk_sz, b'0', b"", b"");
        let h3 = build_ustar_header(b"f3", 0o644, chunk_sz, b'0', b"", b"");
        let h4 = build_ustar_header(b"f4", 0o644, chunk_sz, b'0', b"", b"");
        let h5 = build_ustar_header(b"f5", 0o644, 1, b'0', b"", b"");

        use std::io::Read;
        let stream = h1
            .chain(std::io::repeat(0u8).take(chunk_sz))
            .chain(h2.as_slice())
            .chain(std::io::repeat(0u8).take(chunk_sz))
            .chain(h3.as_slice())
            .chain(std::io::repeat(0u8).take(chunk_sz))
            .chain(h4.as_slice())
            .chain(std::io::repeat(0u8).take(chunk_sz))
            .chain(h5.as_slice())
            .chain(std::io::repeat(0u8).take(1536));
        let err = extract_rootfs_tar(stream, guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LimitExceeded(_)), "got {err:?}");
    }

    // 3. Entry count > MAX_TAR_ENTRIES (4096)
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "bomb3").unwrap();
        let mut tar = Vec::with_capacity((MAX_TAR_ENTRIES + 3) * 512);
        for i in 0..=MAX_TAR_ENTRIES {
            let name = format!("f_{i}");
            push_tar_entry(&mut tar, name.as_bytes(), 0o644, b'0', b"", b"", b"");
        }
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LimitExceeded(_)), "got {err:?}");
    }
}

#[test]
fn rejects_bad_checksum_and_empty_or_truncated_tar() {
    let dir = tempfile::tempdir().unwrap();
    let guard = create_private_dir(dir.path(), "badhdr").unwrap();

    // Empty tar
    let err = extract_rootfs_tar(&[][..], guard.path()).unwrap_err();
    assert!(matches!(err, RootfsError::InvalidHeader(_)));

    // Corrupted checksum
    let mut h = build_ustar_header(b"a", 0o644, 0, b'0', b"", b"");
    h[0] = b'b';
    let mut bad = h.to_vec();
    finish_tar(&mut bad);
    let err = extract_rootfs_tar(&bad[..], guard.path()).unwrap_err();
    assert!(matches!(err, RootfsError::InvalidHeader(_)));

    // Truncated payload
    let h2 = build_ustar_header(b"a", 0o644, 100, b'0', b"", b"");
    let err = extract_rootfs_tar(&h2[..], guard.path()).unwrap_err();
    assert!(matches!(err, RootfsError::InvalidHeader(_)));
}

#[test]
fn rejects_duplicate_files_and_non_dir_parents_and_checks_overlay_resolution() {
    // 1. Duplicate file entry fails closed (O_EXCL / create_new)
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "dup").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"app", 0o755, b'0', b"", b"", b"v1");
        push_tar_entry(&mut tar, b"app", 0o755, b'0', b"", b"", b"v2");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::Io(_)), "got {err:?}");
    }

    // 2. Entry under existing regular file fails closed
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "nondir").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"bin", 0o644, b'0', b"", b"", b"not-a-dir");
        push_tar_entry(&mut tar, b"bin/app", 0o755, b'0', b"", b"", b"elf");
        finish_tar(&mut tar);
        let err = extract_rootfs_tar(&tar[..], guard.path()).unwrap_err();
        assert!(matches!(err, RootfsError::LinkEscape(_)), "got {err:?}");
    }

    // 3. resolve_entrypoint_in_rootfs rejects directories and missing paths
    {
        let dir = tempfile::tempdir().unwrap();
        let guard = create_private_dir(dir.path(), "entry").unwrap();
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, b"bin/", 0o755, b'5', b"", b"", b"");
        finish_tar(&mut tar);
        extract_rootfs_tar(&tar[..], guard.path()).unwrap();
        assert!(resolve_entrypoint_in_rootfs(guard.path(), "bin").is_err());
        assert!(resolve_entrypoint_in_rootfs(guard.path(), "../etc/passwd").is_err());
    }

    // 4. Overlay resolution falls back to bundle_root/overlay if present, never /tmp
    {
        let dir = tempfile::tempdir().unwrap();
        let overlay = dir.path().join("overlay");
        fs::create_dir_all(&overlay).unwrap();
        let prev = std::env::var_os("HOME");
        std::env::remove_var("HOME");
        let resolved = resolve_overlay_base(None, Some(dir.path())).unwrap();
        assert_eq!(resolved, overlay);
        assert!(resolve_overlay_base(None, None).is_err());
        if let Some(h) = prev {
            std::env::set_var("HOME", h);
        }
    }
}

#[test]
fn create_private_dirs_produce_distinct_non_zero_0700_names() {
    let dir = tempfile::tempdir().unwrap();
    let g1 = create_private_dir(dir.path(), "rng").unwrap();
    let g2 = create_private_dir(dir.path(), "rng").unwrap();
    assert_ne!(g1.path(), g2.path());

    for g in [&g1, &g2] {
        let mode = fs::symlink_metadata(g.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        let name = g.path().file_name().unwrap().to_str().unwrap();
        let hex_suffix = name.rsplit('-').next().unwrap();
        assert_eq!(hex_suffix.len(), 32);
        assert!(hex_suffix.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(
            hex_suffix.chars().any(|c| c != '0'),
            "random suffix must not be all zeros: {hex_suffix}"
        );
    }

    let s1 = create_private_short_dir(dir.path(), "pg").unwrap();
    let s2 = create_private_short_dir(dir.path(), "pg").unwrap();
    assert_ne!(s1.path(), s2.path());
    for s in [&s1, &s2] {
        let mode = fs::symlink_metadata(s.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        let name = s.path().file_name().unwrap().to_str().unwrap();
        let hex_suffix = name.rsplit('-').next().unwrap();
        assert_eq!(hex_suffix.len(), 16);
        assert!(hex_suffix.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(
            hex_suffix.chars().any(|c| c != '0'),
            "short random suffix must not be all zeros: {hex_suffix}"
        );
    }
}
