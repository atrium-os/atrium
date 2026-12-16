//! Deterministic POSIX USTAR writer for Linux `guest/rootfs.tar` bundles.
//!
//! Outputs standard `ustar\0` headers compatible with
//! `peregrinus_runtime::rootfs::extract_rootfs_tar`, placing all staged files
//! under `guest/<relpath>` with deterministic ordering, uid/gid 0, and mtime 0.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use peregrinus_manifest::validate_rel_path;

use crate::inspect_report::ExtractedFile;
use crate::stage_io::{open_stage_root_dir, open_staged_file_nofollow};
use crate::zip_safe::{MAX_FILE_BYTES, MAX_TOTAL_BYTES, MAX_ZIP_ENTRIES};

const TAR_BLOCK: usize = 512;

fn write_octal(dst: &mut [u8], val: u64) -> Result<(), String> {
    if dst.is_empty() {
        return Err("empty octal field".into());
    }
    let width = dst.len() - 1;
    let formatted = format!("{val:0width$o}", width = width);
    if formatted.len() > width {
        return Err(format!("value {val} overflows {width}-digit octal field"));
    }
    dst[..width].copy_from_slice(formatted.as_bytes());
    dst[width] = 0;
    Ok(())
}

fn split_ustar_name(path: &str) -> Result<(&str, &str), String> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    // Split on '/' so prefix <= 155 and name <= 100.
    for (idx, b) in path.bytes().enumerate() {
        if b == b'/' {
            let prefix = &path[..idx];
            let name = &path[idx + 1..];
            if !prefix.is_empty() && !name.is_empty() && prefix.len() <= 155 && name.len() <= 100 {
                return Ok((prefix, name));
            }
        }
    }
    Err(format!("tar path {path:?} cannot fit in POSIX USTAR name/prefix"))
}

fn build_ustar_header(
    tar_path: &str,
    mode: u32,
    size: u64,
    typeflag: u8,
) -> Result<[u8; TAR_BLOCK], String> {
    let (prefix, name) = split_ustar_name(tar_path)?;
    let mut hdr = [0u8; TAR_BLOCK];

    hdr[0..name.len()].copy_from_slice(name.as_bytes());
    write_octal(&mut hdr[100..108], u64::from(mode & 0o777))?;
    write_octal(&mut hdr[108..116], 0)?; // uid
    write_octal(&mut hdr[116..124], 0)?; // gid
    write_octal(&mut hdr[124..136], size)?;
    write_octal(&mut hdr[136..148], 0)?; // mtime
    hdr[148..156].fill(b' '); // checksum placeholder
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    if !prefix.is_empty() {
        hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }

    let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let csum_str = format!("{csum:06o}\0 ");
    hdr[148..156].copy_from_slice(csum_str.as_bytes());
    Ok(hdr)
}

/// Pack staged Linux files into a deterministic USTAR archive at `tar_out`,
/// prefixing every entry with `guest/`.
pub fn pack_stage_to_rootfs_tar(
    stage_dir: &Path,
    files: &[ExtractedFile],
    tar_out: &Path,
) -> Result<(), String> {
    if files.len() > MAX_ZIP_ENTRIES {
        return Err("staged file count exceeds MAX_ZIP_ENTRIES".into());
    }
    let stage_root = open_stage_root_dir(stage_dir)?;

    let mut sorted_files: Vec<&ExtractedFile> = files.iter().collect();
    sorted_files.sort_by(|a, b| a.path.cmp(&b.path));

    let mut dirs = BTreeSet::new();
    dirs.insert("guest".to_owned());
    let mut total_bytes: u64 = 0;
    for f in &sorted_files {
        validate_rel_path("extracted_file", &f.path).map_err(|e| e.to_string())?;
        if f.size > MAX_FILE_BYTES {
            return Err(format!("staged {:?} exceeds MAX_FILE_BYTES", f.path));
        }
        total_bytes = total_bytes
            .checked_add(f.size)
            .ok_or_else(|| "staged tar total overflow".to_owned())?;
        if total_bytes > MAX_TOTAL_BYTES {
            return Err("staged files exceed MAX_TOTAL_BYTES".into());
        }
        let full = format!("guest/{}", f.path);
        let mut cursor = full.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            dirs.insert(parent.to_owned());
            cursor = parent;
        }
    }

    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o644)
        .open(tar_out)
        .map_err(|e| format!("create {}: {e}", tar_out.display()))?;

    for dir in &dirs {
        let dir_name = format!("{dir}/");
        let hdr = build_ustar_header(&dir_name, 0o755, 0, b'5')?;
        out.write_all(&hdr).map_err(|e| format!("write tar dir: {e}"))?;
    }

    let mut buf = [0u8; 32 * 1024];
    for f in sorted_files {
        let src = open_staged_file_nofollow(stage_root.as_raw_fd(), &f.path, f.size)?;

        let tar_path = format!("guest/{}", f.path);
        let mode = if f.executable { 0o755 } else { 0o644 };
        let hdr = build_ustar_header(&tar_path, mode, f.size, b'0')?;
        out.write_all(&hdr).map_err(|e| format!("write tar hdr: {e}"))?;

        let mut reader = src.take(f.size.saturating_add(1));
        let mut copied: u64 = 0;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("read staged {:?}: {e}", f.path))?;
            if n == 0 {
                break;
            }
            let n_u64 = u64::try_from(n).map_err(|_| "read len overflow".to_owned())?;
            copied = copied
                .checked_add(n_u64)
                .ok_or_else(|| "copied len overflow".to_owned())?;
            if copied > f.size {
                return Err(format!("staged {:?} grew during tar pack", f.path));
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("write tar payload: {e}"))?;
        }
        if copied != f.size {
            return Err(format!(
                "staged {:?} shrank during tar pack ({copied} != {})",
                f.path, f.size
            ));
        }

        let rem = usize::try_from(f.size % u64::try_from(TAR_BLOCK).unwrap_or(512)).unwrap_or(0);
        if rem != 0 {
            let pad = [0u8; TAR_BLOCK];
            out.write_all(&pad[..TAR_BLOCK - rem])
                .map_err(|e| format!("write tar padding: {e}"))?;
        }
    }

    // Two 512-byte zero blocks terminate a POSIX USTAR stream.
    let trailer = [0u8; TAR_BLOCK * 2];
    out.write_all(&trailer)
        .map_err(|e| format!("write tar trailer: {e}"))?;
    out.flush().map_err(|e| format!("flush tar: {e}"))?;
    Ok(())
}
