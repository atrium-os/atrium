//! Hardened pure-Rust ZIP unpacker using `miniz_oxide` and `openat`/`mkdirat`.
//!
//! Security invariants:
//! - Parses End-of-Central-Directory, Central Directory, and Local File Headers
//!   from a bounded `Read + Seek` (`<= MAX_ZIP_ARCHIVE_BYTES = 256 MiB`) with
//!   checked arithmetic and zero `.unwrap()`/`.expect()`/`as` casts on untrusted bytes.
//! - Enforces caps: `MAX_ZIP_ENTRIES = 4096`, `MAX_FILE_BYTES = 128 MiB`,
//!   `MAX_TOTAL_BYTES = 256 MiB`, `MAX_PATH_DEPTH = 32`, `MAX_PATH_BYTES = 256`.
//! - Rejects path traversal (`..`, `.`, leading `/`, `\`, NUL, `:` drive prefix),
//!   Unix symlinks (`(ext_attr >> 16) & 0o170000 == 0o120000`), special file types,
//!   setuid/setgid/sticky bits, case-normalized duplicate paths, encrypted entries,
//!   ZIP64/multi-disk archives, and compression methods other than Stored (`0`) or
//!   Deflate (`8`).
//! - Zip-bomb defense: streaming inflate stops the instant decompressed bytes
//!   exceed declared/per-file/total caps, and verifies CRC-32.
//! - Writes extracted regular files strictly into a caller-supplied staging
//!   `dirfd` using `mkdirat` and `openat(..., O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW)`
//!   with zero host-path string construction.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};
use thiserror::Error;

use crate::pe_elf::{self, ProbeResult, MAX_READ_HEADER};

pub const MAX_ZIP_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_ZIP_ENTRIES: usize = 4096;
pub const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PATH_DEPTH: usize = 32;
pub const MAX_PATH_BYTES: usize = 256;

const MAX_CENTRAL_DIR_BYTES: usize = 16 * 1024 * 1024;
const EOCD_SEARCH_TAIL: usize = 22 + 65_535;
const CHUNK_BYTES: usize = 32 * 1024;

const SIG_LFH: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const SIG_CD: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const SIG_EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];

#[derive(Debug, Error)]
pub enum ZipError {
    #[error("zip archive exceeds {MAX_ZIP_ARCHIVE_BYTES} byte cap")]
    ArchiveTooLarge,
    #[error("corrupt or unsupported zip archive: {0}")]
    Corrupt(&'static str),
    #[error("unsupported zip feature: {0}")]
    Unsupported(&'static str),
    #[error("encrypted zip entries are not supported")]
    EncryptedEntry,
    #[error("invalid zip entry path {path:?}: {reason}")]
    InvalidPath {
        path: String,
        reason: &'static str,
    },
    #[error("duplicate zip entry path (case-normalized): {0}")]
    DuplicatePath(String),
    #[error("zip symlink entry refused: {0}")]
    SymlinkRejected(String),
    #[error("zip special/device entry refused: {0}")]
    SpecialFileRejected(String),
    #[error("zip limit exceeded: {0}")]
    LimitExceeded(&'static str),
    #[error("zip bomb detected: {0}")]
    ZipBomb(&'static str),
    #[error("CRC-32 mismatch for {0}")]
    CrcMismatch(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone)]
pub struct ExtractedZipEntry {
    pub path: String,
    pub size: u64,
    pub executable: bool,
    pub probe: Option<ProbeResult>,
}

#[derive(Debug, Clone)]
struct CdEntry {
    raw_name: String,
    path: String,
    is_dir: bool,
    executable: bool,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    lfh_offset: u64,
}

fn u16_le(b: &[u8], off: usize) -> Result<u16, ZipError> {
    let end = off.checked_add(2).ok_or(ZipError::Corrupt("u16 overflow"))?;
    let s = b.get(off..end).ok_or(ZipError::Corrupt("truncated u16"))?;
    let arr: [u8; 2] = s.try_into().map_err(|_| ZipError::Corrupt("u16 slice"))?;
    Ok(u16::from_le_bytes(arr))
}

fn u32_le(b: &[u8], off: usize) -> Result<u32, ZipError> {
    let end = off.checked_add(4).ok_or(ZipError::Corrupt("u32 overflow"))?;
    let s = b.get(off..end).ok_or(ZipError::Corrupt("truncated u32"))?;
    let arr: [u8; 4] = s.try_into().map_err(|_| ZipError::Corrupt("u32 slice"))?;
    Ok(u32::from_le_bytes(arr))
}

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = make_crc32_table();

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &byte in data {
        let idx = usize::try_from((crc ^ u32::from(byte)) & 0xff).unwrap_or(0);
        if let Some(&entry) = CRC32_TABLE.get(idx) {
            crc = (crc >> 8) ^ entry;
        }
    }
    !crc
}

pub(crate) fn valid_zip_path_bytes(raw: &[u8]) -> Result<(usize, bool), &'static str> {
    if raw.is_empty() {
        return Err("empty path");
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err("path exceeds 256 bytes");
    }
    if raw[0] == b'/' {
        return Err("leading slash not allowed");
    }
    if raw[0] == b':' || (raw.len() > 1 && raw[1] == b':') {
        return Err("drive prefix not allowed");
    }
    let (clean_len, is_dir) = if raw[raw.len() - 1] == b'/' {
        (raw.len() - 1, true)
    } else {
        (raw.len(), false)
    };
    if clean_len == 0 || raw[clean_len - 1] == b'/' {
        return Err("empty path or double trailing slash");
    }
    let mut depth = 0usize;
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i <= clean_len {
        let is_sep = i == clean_len || raw[i] == b'/';
        if i < clean_len {
            let b = raw[i];
            if b == 0 || b < 0x20 || b == 0x7f {
                return Err("control or NUL byte in path");
            }
            if b == b'\\' {
                return Err("backslash not allowed");
            }
        }
        if is_sep {
            let seg_len = i - seg_start;
            if seg_len == 0 {
                return Err("empty path segment");
            }
            if (seg_len == 1 && raw[seg_start] == b'.')
                || (seg_len == 2 && raw[seg_start] == b'.' && raw[seg_start + 1] == b'.')
            {
                return Err("'.' and '..' segments are not allowed");
            }
            depth = depth.saturating_add(1);
            if depth > MAX_PATH_DEPTH {
                return Err("path depth exceeds 32 segments");
            }
            seg_start = i + 1;
        }
        i += 1;
    }
    Ok((clean_len, is_dir))
}

/// Validate a ZIP entry path and normalize trailing `/` for directories.
fn validate_zip_path(raw: &str) -> Result<(String, bool), ZipError> {
    let (clean_len, is_dir) = valid_zip_path_bytes(raw.as_bytes()).map_err(|reason| {
        ZipError::InvalidPath {
            path: raw.to_owned(),
            reason,
        }
    })?;
    Ok((raw[..clean_len].to_owned(), is_dir))
}

pub(crate) struct Eocd {
    pub(crate) entries: usize,
    pub(crate) cd_size: usize,
    pub(crate) cd_offset: u64,
}

pub(crate) fn validate_eocd_record(rec: &[u8; 22], eocd_offset: u64) -> Result<Eocd, ZipError> {
    if rec[0..4] != SIG_EOCD {
        return Err(ZipError::Corrupt("missing EOCD signature"));
    }
    let disk_num = u16_le(rec, 4)?;
    let cd_disk = u16_le(rec, 6)?;
    let disk_entries = u16_le(rec, 8)?;
    let total_entries = u16_le(rec, 10)?;
    let cd_size_u32 = u32_le(rec, 12)?;
    let cd_offset_u32 = u32_le(rec, 16)?;

    if disk_num != 0 || cd_disk != 0 || disk_entries != total_entries {
        return Err(ZipError::Unsupported("multi-disk zip archives are unsupported"));
    }
    if total_entries == u16::MAX || cd_size_u32 == u32::MAX || cd_offset_u32 == u32::MAX {
        return Err(ZipError::Unsupported("ZIP64 archives are unsupported"));
    }

    let entries = usize::from(total_entries);
    if entries > MAX_ZIP_ENTRIES {
        return Err(ZipError::LimitExceeded("zip entry count exceeds 4096"));
    }
    let cd_size = usize::try_from(cd_size_u32)
        .map_err(|_| ZipError::LimitExceeded("central directory size overflow"))?;
    if cd_size > MAX_CENTRAL_DIR_BYTES {
        return Err(ZipError::LimitExceeded("central directory exceeds 16 MiB"));
    }
    let cd_offset = u64::from(cd_offset_u32);
    let cd_end = cd_offset
        .checked_add(u64::from(cd_size_u32))
        .ok_or(ZipError::Corrupt("central directory end overflow"))?;
    if cd_end > eocd_offset {
        return Err(ZipError::Corrupt("central directory overlaps EOCD"));
    }
    Ok(Eocd {
        entries,
        cd_size,
        cd_offset,
    })
}

fn parse_eocd<R: Read + Seek>(r: &mut R, archive_len: u64) -> Result<Eocd, ZipError> {
    if archive_len < 22 {
        return Err(ZipError::Corrupt("file too small for EOCD"));
    }
    let tail_len_u64 = archive_len.min(u64::try_from(EOCD_SEARCH_TAIL).unwrap_or(65_557));
    let tail_len = usize::try_from(tail_len_u64).map_err(|_| ZipError::Corrupt("tail len"))?;
    let tail_start = archive_len
        .checked_sub(tail_len_u64)
        .ok_or(ZipError::Corrupt("tail start underflow"))?;

    r.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    r.read_exact(&mut tail)?;

    let mut pos = tail.len().saturating_sub(22);
    loop {
        if tail.get(pos..pos + 4) == Some(&SIG_EOCD) {
            let comment_len = usize::from(u16_le(&tail, pos + 20)?);
            if pos.checked_add(22).and_then(|v| v.checked_add(comment_len)) == Some(tail.len()) {
                let rec: [u8; 22] = tail
                    .get(pos..pos + 22)
                    .and_then(|s| s.try_into().ok())
                    .ok_or(ZipError::Corrupt("truncated EOCD record"))?;
                let eocd_offset = tail_start
                    .checked_add(u64::try_from(pos).map_err(|_| ZipError::Corrupt("eocd pos"))?)
                    .ok_or(ZipError::Corrupt("eocd offset overflow"))?;
                return validate_eocd_record(&rec, eocd_offset);
            }
        }
        if pos == 0 {
            break;
        }
        pos -= 1;
    }

    Err(ZipError::Corrupt("missing End-of-Central-Directory record"))
}

fn parse_central_directory<R: Read + Seek>(
    r: &mut R,
    eocd: &Eocd,
) -> Result<Vec<CdEntry>, ZipError> {
    r.seek(SeekFrom::Start(eocd.cd_offset))?;
    let mut buf = vec![0u8; eocd.cd_size];
    r.read_exact(&mut buf)?;

    let mut entries = Vec::with_capacity(eocd.entries);
    let mut seen_ci: HashMap<String, bool> = HashMap::with_capacity(eocd.entries);
    let mut declared_total: u64 = 0;
    let mut pos: usize = 0;

    for _ in 0..eocd.entries {
        let hdr_end = pos
            .checked_add(46)
            .ok_or(ZipError::Corrupt("cd header offset overflow"))?;
        let hdr = buf
            .get(pos..hdr_end)
            .ok_or(ZipError::Corrupt("truncated central directory entry"))?;
        if hdr.get(0..4) != Some(&SIG_CD) {
            return Err(ZipError::Corrupt("invalid central directory signature"));
        }

        let flags = u16_le(hdr, 8)?;
        if (flags & 0x0001) != 0 || (flags & 0x0040) != 0 || (flags & 0x2000) != 0 {
            return Err(ZipError::EncryptedEntry);
        }

        let method = u16_le(hdr, 10)?;
        if method != 0 && method != 8 {
            return Err(ZipError::Unsupported(
                "only Stored (0) and Deflate (8) compression methods are supported",
            ));
        }

        let crc32 = u32_le(hdr, 16)?;
        let compressed_size = u64::from(u32_le(hdr, 20)?);
        let uncompressed_size = u64::from(u32_le(hdr, 24)?);
        let name_len = usize::from(u16_le(hdr, 28)?);
        let extra_len = usize::from(u16_le(hdr, 30)?);
        let comment_len = usize::from(u16_le(hdr, 32)?);
        let ext_attr = u32_le(hdr, 38)?;
        let lfh_offset = u64::from(u32_le(hdr, 42)?);

        let name_start = hdr_end;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or(ZipError::Corrupt("cd name offset overflow"))?;
        let next_pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or(ZipError::Corrupt("cd extra/comment overflow"))?;
        if next_pos > buf.len() {
            return Err(ZipError::Corrupt("truncated central directory variable fields"));
        }

        let name_bytes = buf
            .get(name_start..name_end)
            .ok_or(ZipError::Corrupt("missing cd entry name"))?;
        let raw_name = std::str::from_utf8(name_bytes).map_err(|_| ZipError::InvalidPath {
            path: String::from_utf8_lossy(name_bytes).into_owned(),
            reason: "non-UTF-8 path",
        })?;
        let (clean_path, is_dir_name) = validate_zip_path(raw_name)?;

        let unix_mode = u16::try_from(ext_attr >> 16)
            .map_err(|_| ZipError::Corrupt("unix mode out of range"))?;
        let file_type = unix_mode & 0o170000;
        let is_dir = match file_type {
            0o120000 => return Err(ZipError::SymlinkRejected(clean_path)),
            0o040000 => {
                if !is_dir_name {
                    return Err(ZipError::SpecialFileRejected(clean_path));
                }
                true
            }
            0o100000 => {
                if is_dir_name {
                    return Err(ZipError::SpecialFileRejected(clean_path));
                }
                false
            }
            0 => is_dir_name,
            _ => return Err(ZipError::SpecialFileRejected(clean_path)),
        };

        if (unix_mode & 0o7000) != 0 {
            return Err(ZipError::SpecialFileRejected(clean_path));
        }

        let ci = clean_path.to_ascii_lowercase();
        if seen_ci.insert(ci, is_dir).is_some() {
            return Err(ZipError::DuplicatePath(clean_path));
        }

        if is_dir {
            if uncompressed_size != 0 || compressed_size != 0 {
                return Err(ZipError::Corrupt("directory entry has non-zero payload"));
            }
        } else {
            if uncompressed_size > MAX_FILE_BYTES {
                return Err(ZipError::LimitExceeded(
                    "entry uncompressed size exceeds 128 MiB",
                ));
            }
            declared_total = declared_total
                .checked_add(uncompressed_size)
                .ok_or(ZipError::LimitExceeded("total uncompressed size overflow"))?;
            if declared_total > MAX_TOTAL_BYTES {
                return Err(ZipError::LimitExceeded(
                    "total uncompressed size exceeds 256 MiB",
                ));
            }
        }

        if lfh_offset >= eocd.cd_offset {
            return Err(ZipError::Corrupt("local file header offset past central dir"));
        }

        entries.push(CdEntry {
            raw_name: raw_name.to_owned(),
            path: clean_path,
            is_dir,
            executable: !is_dir && (unix_mode & 0o111) != 0,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            lfh_offset,
        });
        pos = next_pos;
    }

    if pos != buf.len() {
        return Err(ZipError::Corrupt("central directory trailing garbage"));
    }

    // Reject path conflicts where a prefix of a file/dir is itself a file (case-normalized).
    for entry in &entries {
        let mut cursor = entry.path.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if let Some(&parent_is_dir) = seen_ci.get(&parent.to_ascii_lowercase()) {
                if !parent_is_dir {
                    return Err(ZipError::DuplicatePath(parent.to_owned()));
                }
            }
            cursor = parent;
        }
    }

    Ok(entries)
}

fn dir_open_flags() -> libc::c_int {
    #[cfg(target_os = "freebsd")]
    {
        // On FreeBSD Capsicum, O_PATH requires only CAP_LOOKUP (not CAP_READ).
        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }
}

fn dup_dirfd(dirfd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `dirfd` is borrowed from caller; `F_DUPFD_CLOEXEC` creates a new
    // independent descriptor owned by the returned `OwnedFd`.
    let new_fd = unsafe { libc::fcntl(dirfd, libc::F_DUPFD_CLOEXEC, 0) };
    if new_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `new_fd` is a newly allocated open fd >= 0.
    Ok(unsafe { OwnedFd::from_raw_fd(new_fd) })
}

fn ensure_subdir_fd(root_dirfd: RawFd, dirs: &[&str]) -> Result<OwnedFd, ZipError> {
    let mut cur = dup_dirfd(root_dirfd)?;
    for &seg in dirs {
        let c_seg = CString::new(seg).map_err(|_| ZipError::InvalidPath {
            path: seg.to_owned(),
            reason: "NUL byte in segment",
        })?;
        // SAFETY: `cur` is a valid open directory fd and `c_seg` is a NUL-terminated single segment.
        let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o755) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(ZipError::Io(err));
            }
        }
        // SAFETY: `cur` is a valid open directory fd and `c_seg` is NUL-terminated; O_NOFOLLOW | O_DIRECTORY prevents symlink traversal.
        let next = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), dir_open_flags()) };
        if next < 0 {
            return Err(ZipError::Io(io::Error::last_os_error()));
        }
        // SAFETY: `next` is a freshly opened fd >= 0.
        cur = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(cur)
}

fn create_stage_file(parent_dirfd: RawFd, name: &str) -> Result<File, ZipError> {
    let c_name = CString::new(name).map_err(|_| ZipError::InvalidPath {
        path: name.to_owned(),
        reason: "NUL byte in filename",
    })?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_dirfd` is a valid directory fd, `c_name` is a single validated segment, and `O_CREAT | O_EXCL | O_NOFOLLOW` fails on existing files or symlinks.
    let fd = unsafe {
        libc::openat(
            parent_dirfd,
            c_name.as_ptr(),
            flags,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(ZipError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `fd` is a newly opened regular file descriptor owned by us.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn fchmod_stage_file(file: &File, mode: libc::mode_t) -> Result<(), ZipError> {
    // SAFETY: `file` is a valid open file descriptor owned by us.
    if unsafe { libc::fchmod(file.as_raw_fd(), mode) } != 0 {
        return Err(ZipError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

/// Unpack a ZIP archive from `reader` (`archive_len` bytes) strictly into `stage_dirfd`
/// using `mkdirat` and `openat` (zero host-path construction).
pub fn unpack_to_dirfd<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    stage_dirfd: RawFd,
) -> Result<Vec<ExtractedZipEntry>, ZipError> {
    if archive_len > MAX_ZIP_ARCHIVE_BYTES {
        return Err(ZipError::ArchiveTooLarge);
    }

    let eocd = parse_eocd(reader, archive_len)?;
    let cd_entries = parse_central_directory(reader, &eocd)?;

    let mut extracted = Vec::with_capacity(cd_entries.len());
    let mut grand_total: u64 = 0;

    for entry in cd_entries {
        let segments: Vec<&str> = entry.path.split('/').collect();
        if entry.is_dir {
            let _ = ensure_subdir_fd(stage_dirfd, &segments)?;
            continue;
        }

        let (filename, parent_segs) = match segments.split_last() {
            Some((last, rest)) => (*last, rest),
            None => {
                return Err(ZipError::InvalidPath {
                    path: entry.path,
                    reason: "missing filename",
                })
            }
        };

        // Read and validate Local File Header before creating any output file.
        reader.seek(SeekFrom::Start(entry.lfh_offset))?;
        let mut lfh = [0u8; 30];
        reader.read_exact(&mut lfh)?;
        if lfh.get(0..4) != Some(&SIG_LFH) {
            return Err(ZipError::Corrupt("invalid local file header signature"));
        }
        let lfh_flags = u16_le(&lfh, 6)?;
        if (lfh_flags & 0x0001) != 0 || (lfh_flags & 0x0040) != 0 || (lfh_flags & 0x2000) != 0 {
            return Err(ZipError::EncryptedEntry);
        }
        let lfh_method = u16_le(&lfh, 8)?;
        if lfh_method != entry.method {
            return Err(ZipError::Corrupt(
                "local file header method mismatches central directory",
            ));
        }
        if (lfh_flags & 0x0008) == 0 {
            let lfh_crc = u32_le(&lfh, 14)?;
            let lfh_comp = u64::from(u32_le(&lfh, 18)?);
            let lfh_uncomp = u64::from(u32_le(&lfh, 22)?);
            if lfh_crc != entry.crc32
                || lfh_comp != entry.compressed_size
                || lfh_uncomp != entry.uncompressed_size
            {
                return Err(ZipError::Corrupt(
                    "local file header metadata mismatches central directory",
                ));
            }
        }
        let lfh_name_len_usize = usize::from(u16_le(&lfh, 26)?);
        let lfh_name_len = u64::from(u16_le(&lfh, 26)?);
        if lfh_name_len_usize != entry.raw_name.len() {
            return Err(ZipError::Corrupt(
                "local file header filename length mismatches central directory",
            ));
        }
        let mut lfh_name_buf = vec![0u8; lfh_name_len_usize];
        reader.read_exact(&mut lfh_name_buf)?;
        if lfh_name_buf.as_slice() != entry.raw_name.as_bytes() {
            return Err(ZipError::Corrupt(
                "local file header filename mismatches central directory",
            ));
        }

        let lfh_extra_len = u64::from(u16_le(&lfh, 28)?);
        let data_offset = entry
            .lfh_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lfh_name_len))
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or(ZipError::Corrupt("local file data offset overflow"))?;
        let data_end = data_offset
            .checked_add(entry.compressed_size)
            .ok_or(ZipError::Corrupt("local file data end overflow"))?;
        if data_end > eocd.cd_offset {
            return Err(ZipError::Corrupt("compressed entry extends past central directory"));
        }

        reader.seek(SeekFrom::Start(data_offset))?;

        let parent_fd = ensure_subdir_fd(stage_dirfd, parent_segs)?;
        let mut out_file = create_stage_file(parent_fd.as_raw_fd(), filename)?;

        let mut header_sample = Vec::with_capacity(MAX_READ_HEADER.min(4096));
        let (written, crc) = match entry.method {
            0 => extract_stored(
                reader,
                &mut out_file,
                &entry,
                grand_total,
                &mut header_sample,
            )?,
            8 => extract_deflate(
                reader,
                &mut out_file,
                &entry,
                grand_total,
                &mut header_sample,
            )?,
            _ => return Err(ZipError::Unsupported("unsupported compression method")),
        };

        if written != entry.uncompressed_size {
            return Err(ZipError::ZipBomb(
                "actual decompressed byte count does not match declared size",
            ));
        }
        if crc != entry.crc32 {
            return Err(ZipError::CrcMismatch(entry.path));
        }

        grand_total = grand_total
            .checked_add(written)
            .ok_or(ZipError::LimitExceeded("total extracted bytes overflow"))?;
        if grand_total > MAX_TOTAL_BYTES {
            return Err(ZipError::ZipBomb("total extracted bytes exceed 256 MiB"));
        }

        let probe = pe_elf::probe_bytes(&header_sample).ok();
        let is_exec = entry.executable || probe.as_ref().is_some_and(|p| !p.is_dll);
        let mode: libc::mode_t = if is_exec { 0o755 } else { 0o644 };
        fchmod_stage_file(&out_file, mode)?;
        out_file.flush()?;

        extracted.push(ExtractedZipEntry {
            path: entry.path,
            size: written,
            executable: is_exec,
            probe,
        });
    }

    Ok(extracted)
}

fn push_header_sample(sample: &mut Vec<u8>, chunk: &[u8]) {
    if sample.len() < MAX_READ_HEADER {
        let rem = MAX_READ_HEADER - sample.len();
        let take = rem.min(chunk.len());
        if let Some(s) = chunk.get(..take) {
            sample.extend_from_slice(s);
        }
    }
}

fn check_write_bounds(
    written: u64,
    declared_uncomp: u64,
    grand_total: u64,
) -> Result<(), ZipError> {
    if written > declared_uncomp {
        return Err(ZipError::ZipBomb(
            "decompressed stream exceeded declared entry size",
        ));
    }
    if written > MAX_FILE_BYTES {
        return Err(ZipError::ZipBomb("entry exceeded 128 MiB cap"));
    }
    let next_total = grand_total
        .checked_add(written)
        .ok_or(ZipError::LimitExceeded("total extracted size overflow"))?;
    if next_total > MAX_TOTAL_BYTES {
        return Err(ZipError::ZipBomb("total extracted size exceeded 256 MiB"));
    }
    Ok(())
}

fn extract_stored<R: Read>(
    reader: &mut R,
    out_file: &mut File,
    entry: &CdEntry,
    grand_total: u64,
    header_sample: &mut Vec<u8>,
) -> Result<(u64, u32), ZipError> {
    if entry.compressed_size != entry.uncompressed_size {
        return Err(ZipError::Corrupt(
            "stored entry compressed_size != uncompressed_size",
        ));
    }
    let mut left = entry.compressed_size;
    let mut written: u64 = 0;
    let mut crc: u32 = 0;
    let mut buf = [0u8; CHUNK_BYTES];

    while left > 0 {
        let want = usize::try_from(left.min(u64::try_from(buf.len()).unwrap_or(CHUNK_BYTES as u64)))
            .unwrap_or(CHUNK_BYTES);
        let chunk = buf
            .get_mut(..want)
            .ok_or(ZipError::Corrupt("stored read buffer slice"))?;
        let n = reader.read(chunk)?;
        if n == 0 {
            return Err(ZipError::Corrupt("unexpected EOF in stored zip entry"));
        }
        let data = chunk
            .get(..n)
            .ok_or(ZipError::Corrupt("stored read length"))?;
        written = written
            .checked_add(u64::try_from(n).map_err(|_| ZipError::Corrupt("written overflow"))?)
            .ok_or(ZipError::Corrupt("written overflow"))?;
        check_write_bounds(written, entry.uncompressed_size, grand_total)?;
        crc = crc32_update(crc, data);
        push_header_sample(header_sample, data);
        out_file.write_all(data)?;
        left -= u64::try_from(n).unwrap_or(0);
    }
    Ok((written, crc))
}

fn extract_deflate<R: Read>(
    reader: &mut R,
    out_file: &mut File,
    entry: &CdEntry,
    grand_total: u64,
    header_sample: &mut Vec<u8>,
) -> Result<(u64, u32), ZipError> {
    let mut state = InflateState::new(DataFormat::Raw);
    let mut in_buf = [0u8; CHUNK_BYTES];
    let mut out_buf = [0u8; CHUNK_BYTES];
    let mut in_start: usize = 0;
    let mut in_end: usize = 0;
    let mut comp_left = entry.compressed_size;
    let mut written: u64 = 0;
    let mut crc: u32 = 0;

    loop {
        if in_start == in_end && comp_left > 0 {
            let want = usize::try_from(
                comp_left.min(u64::try_from(in_buf.len()).unwrap_or(CHUNK_BYTES as u64)),
            )
            .unwrap_or(CHUNK_BYTES);
            let dst = in_buf
                .get_mut(..want)
                .ok_or(ZipError::Corrupt("deflate read buffer slice"))?;
            let n = reader.read(dst)?;
            if n == 0 {
                return Err(ZipError::Corrupt("unexpected EOF in deflate stream"));
            }
            in_start = 0;
            in_end = n;
            comp_left -= u64::try_from(n).unwrap_or(0);
        }

        let input = in_buf
            .get(in_start..in_end)
            .ok_or(ZipError::Corrupt("deflate input cursor"))?;
        let flush = if comp_left == 0 {
            MZFlush::Finish
        } else {
            MZFlush::None
        };
        let res = inflate(&mut state, input, &mut out_buf, flush);

        in_start = in_start
            .checked_add(res.bytes_consumed)
            .ok_or(ZipError::Corrupt("deflate consumed overflow"))?;

        if res.bytes_written > 0 {
            let data = out_buf
                .get(..res.bytes_written)
                .ok_or(ZipError::Corrupt("deflate output length"))?;
            written = written
                .checked_add(
                    u64::try_from(res.bytes_written)
                        .map_err(|_| ZipError::ZipBomb("decompressed length overflow"))?,
                )
                .ok_or(ZipError::ZipBomb("decompressed length overflow"))?;
            check_write_bounds(written, entry.uncompressed_size, grand_total)?;
            crc = crc32_update(crc, data);
            push_header_sample(header_sample, data);
            out_file.write_all(data)?;
        }

        match res.status {
            Ok(MZStatus::StreamEnd) => return Ok((written, crc)),
            Ok(MZStatus::Ok) | Ok(MZStatus::NeedDict) => {
                if res.status == Ok(MZStatus::NeedDict) {
                    return Err(ZipError::Unsupported("deflate preset dictionary unsupported"));
                }
                if res.bytes_consumed == 0 && res.bytes_written == 0 {
                    return Err(ZipError::Corrupt("deflate stream stalled without progress"));
                }
                if in_start == in_end && comp_left == 0 && res.bytes_written == 0 {
                    return Err(ZipError::Corrupt("truncated deflate stream"));
                }
            }
            Err(_) => return Err(ZipError::Corrupt("invalid deflate stream")),
        }
    }
}
