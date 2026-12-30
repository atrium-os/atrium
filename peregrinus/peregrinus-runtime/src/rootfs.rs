//! Hardened USTAR `guest/rootfs.tar` extractor and private `0700` directory helper.
//!
//! Security invariants:
//! - Zero external crates (pure Rust ustar parser).
//! - Rejects `..`, `.` segments, leading `/`, NUL bytes (including post-NUL padding
//!   smuggling), control characters, backslashes, and non-regular/non-dir/non-link
//!   entry types (devices, FIFOs, PAX/GNU extensions).
//! - Rejects setuid/setgid/sticky mode bits (`mode & 0o7000 != 0`) and masks
//!   created permissions to `0o777`.
//! - Rejects symlinks and hardlinks targeting outside the extraction root, and
//!   never traverses through already-extracted symlinks when creating entries.
//! - Enforces bounded limits: per-file (`<= 64 MiB`), total extracted bytes
//!   (`<= 256 MiB`), entry count (`<= 4096`), path length (`<= 512`).
//! - Extracts only into a fresh private `0700` directory under the app's writable
//!   overlay (`$HOME/.peregrinus` or explicit overlay path, never `/tmp`).

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use peregrinus_manifest::validate_rel_path;

/// Maximum bytes allowed for a single regular file entry (64 MiB).
pub const MAX_TAR_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum total extracted regular-file bytes across the archive (256 MiB).
pub const MAX_TAR_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum number of entries in a `guest/rootfs.tar` archive.
pub const MAX_TAR_ENTRIES: usize = 4096;
/// Maximum relative path or link target byte length.
pub const MAX_TAR_PATH_BYTES: usize = 512;
/// Maximum path depth (segments) inside the archive.
pub const MAX_TAR_PATH_DEPTH: usize = 32;
/// Maximum total raw archive stream size accepted (320 MiB).
pub const MAX_TAR_ARCHIVE_BYTES: u64 = 320 * 1024 * 1024;

const TAR_BLOCK_SIZE: usize = 512;

#[derive(Debug)]
pub enum RootfsError {
    Io(io::Error),
    InvalidHeader(&'static str),
    InvalidPath(String),
    InvalidMode(u32),
    UnsupportedType(u8),
    LinkEscape(String),
    LimitExceeded(&'static str),
    OverlayUnavailable(&'static str),
}

impl fmt::Display for RootfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "rootfs I/O error: {e}"),
            Self::InvalidHeader(msg) => write!(f, "invalid ustar header: {msg}"),
            Self::InvalidPath(msg) => write!(f, "invalid tar path: {msg}"),
            Self::InvalidMode(m) => write!(f, "disallowed special mode bits: 0o{m:o}"),
            Self::UnsupportedType(t) => {
                write!(f, "unsupported tar entry typeflag 0x{t:02x}")
            }
            Self::LinkEscape(msg) => write!(f, "tar link escapes extraction root: {msg}"),
            Self::LimitExceeded(msg) => write!(f, "tar extraction limit exceeded: {msg}"),
            Self::OverlayUnavailable(msg) => write!(f, "writable overlay unavailable: {msg}"),
        }
    }
}

impl std::error::Error for RootfsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for RootfsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Summary returned by [`extract_rootfs_tar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractReport {
    pub entries: usize,
    pub total_bytes: u64,
}

/// RAII guard for a freshly created private `0700` directory inside the app's
/// writable overlay. Removes the directory tree on drop.
#[derive(Debug)]
pub struct PrivateDirGuard {
    path: PathBuf,
}

impl PrivateDirGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Resolve the app's writable overlay directory (`explicit_overlay` -> `$HOME` ->
/// `bundle_root/overlay` if it exists). Never falls back to `/tmp`.
pub fn resolve_overlay_base(
    explicit_overlay: Option<&Path>,
    bundle_root: Option<&Path>,
) -> Result<PathBuf, RootfsError> {
    if let Some(p) = explicit_overlay {
        if p.as_os_str().is_empty() {
            return Err(RootfsError::OverlayUnavailable("empty overlay path"));
        }
        return Ok(p.to_path_buf());
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home).join(".peregrinus"));
        }
    }
    if let Some(root) = bundle_root {
        let candidate = root.join("overlay");
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }
    Err(RootfsError::OverlayUnavailable(
        "HOME is unset and no writable overlay directory was provided",
    ))
}

#[cfg(any(
    target_os = "freebsd",
    target_os = "macos",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn fill_random(dst: &mut [u8]) -> io::Result<()> {
    // SAFETY: `dst` is a valid mutable byte slice of length `dst.len()`;
    // `arc4random_buf` is infallible and writes exactly `dst.len()` bytes on BSD/macOS.
    unsafe {
        libc::arc4random_buf(dst.as_mut_ptr().cast(), dst.len());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn fill_random(dst: &mut [u8]) -> io::Result<()> {
    const MAX_GETRANDOM_ATTEMPTS: usize = 64;
    let mut filled = 0usize;
    let mut attempts = 0usize;
    while filled < dst.len() {
        if attempts >= MAX_GETRANDOM_ATTEMPTS {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "getrandom exceeded retry bound",
            ));
        }
        attempts += 1;
        let rem = &mut dst[filled..];
        // SAFETY: `rem` is a valid mutable byte slice of length `rem.len()`;
        // `libc::getrandom` writes at most `rem.len()` bytes into it and returns
        // the byte count written or -1 with errno set.
        let rc = unsafe { libc::getrandom(rem.as_mut_ptr().cast(), rem.len(), 0) };
        if rc > 0 {
            let n = usize::try_from(rc)
                .map_err(|_| io::Error::other("getrandom returned invalid count"))?;
            if n > rem.len() {
                return Err(io::Error::other(
                    "getrandom returned more bytes than requested",
                ));
            }
            filled += n;
        } else if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "getrandom returned 0 bytes",
            ));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ENOSYS) {
                File::open("/dev/urandom")?.read_exact(&mut dst[filled..])?;
                return Ok(());
            }
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "freebsd",
    target_os = "macos",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux",
)))]
fn fill_random(dst: &mut [u8]) -> io::Result<()> {
    File::open("/dev/urandom")?.read_exact(dst)
}

fn random_hex(n_bytes: usize) -> Result<String, RootfsError> {
    let mut buf = [0u8; 16];
    let len = n_bytes.min(buf.len());
    fill_random(&mut buf[..len])?;
    let mut out = String::with_capacity(len * 2);
    for &b in &buf[..len] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn create_private_dir_with_len(
    overlay_base: &Path,
    tag: &str,
    rand_bytes: usize,
    include_pid: bool,
) -> Result<PrivateDirGuard, RootfsError> {
    if !tag
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || tag.is_empty()
    {
        return Err(RootfsError::InvalidPath("invalid private dir tag".into()));
    }

    match fs::symlink_metadata(overlay_base) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(RootfsError::OverlayUnavailable(
                    "overlay base is not a real directory",
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(overlay_base)?;
            fs::set_permissions(overlay_base, Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(RootfsError::Io(e)),
    }

    let pid = std::process::id();
    for _ in 0..16 {
        let rnd = random_hex(rand_bytes)?;
        let name = if include_pid {
            format!("{tag}-{pid}-{rnd}")
        } else {
            format!("{tag}-{rnd}")
        };
        let candidate = overlay_base.join(name);
        match DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                fs::set_permissions(&candidate, Permissions::from_mode(0o700))?;
                return Ok(PrivateDirGuard { path: candidate });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(RootfsError::Io(e)),
        }
    }
    Err(RootfsError::OverlayUnavailable(
        "failed to allocate unique private directory",
    ))
}

/// Create a fresh unpredictable `0700` directory under `overlay_base`.
pub fn create_private_dir(
    overlay_base: &Path,
    tag: &str,
) -> Result<PrivateDirGuard, RootfsError> {
    create_private_dir_with_len(overlay_base, tag, 16, true)
}

/// Create a short unpredictable `0700` directory under `overlay_base` (for `AF_UNIX`
/// `sun_path` length limits).
pub fn create_private_short_dir(
    overlay_base: &Path,
    tag: &str,
) -> Result<PrivateDirGuard, RootfsError> {
    create_private_dir_with_len(overlay_base, tag, 8, false)
}

/// Extract `tar_path` into a freshly created `0700` directory under `overlay_base`.
pub fn extract_rootfs_to_private_dir(
    tar_path: &Path,
    overlay_base: &Path,
) -> Result<(PrivateDirGuard, ExtractReport), RootfsError> {
    let f = File::open(tar_path)?;
    let guard = create_private_dir(overlay_base, "rootfs")?;
    let report = extract_rootfs_tar(f, guard.path())?;
    Ok((guard, report))
}

/// Validate and resolve `entrypoint` strictly inside `extracted_root`.
pub fn resolve_entrypoint_in_rootfs(
    extracted_root: &Path,
    entrypoint: &str,
) -> Result<PathBuf, RootfsError> {
    validate_rel_path("entrypoint", entrypoint)
        .map_err(|e| RootfsError::InvalidPath(e.to_string()))?;

    let canon_root = fs::canonicalize(extracted_root)?;
    let candidate = canon_root.join(entrypoint);
    let canon_entry = fs::canonicalize(&candidate)?;
    if !canon_entry.starts_with(&canon_root) || canon_entry == canon_root {
        return Err(RootfsError::LinkEscape(format!(
            "entrypoint {entrypoint:?} resolves outside rootfs"
        )));
    }
    let meta = fs::metadata(&canon_entry)?;
    if !meta.is_file() {
        return Err(RootfsError::InvalidPath(format!(
            "entrypoint {entrypoint:?} is not a regular file"
        )));
    }
    Ok(canon_entry)
}

/// Extract a USTAR stream into an existing, empty `0700` directory `dest_root`.
pub fn extract_rootfs_tar<R: Read>(
    reader: R,
    dest_root: &Path,
) -> Result<ExtractReport, RootfsError> {
    let root_meta = fs::symlink_metadata(dest_root)?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(RootfsError::OverlayUnavailable(
            "extraction root must be a real directory",
        ));
    }

    let mut r = reader.take(MAX_TAR_ARCHIVE_BYTES + 1);
    let mut header = [0u8; TAR_BLOCK_SIZE];
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut saw_any_header = false;
    let mut symlinks: Vec<String> = Vec::new();

    loop {
        match read_exact_or_eof(&mut r, &mut header)? {
            ReadOutcome::EofClean => {
                if r.limit() == 0 {
                    return Err(RootfsError::LimitExceeded(
                        "raw tar stream exceeds maximum archive size",
                    ));
                }
                if !saw_any_header {
                    return Err(RootfsError::InvalidHeader("empty tar stream"));
                }
                break;
            }
            ReadOutcome::Truncated => {
                if r.limit() == 0 {
                    return Err(RootfsError::LimitExceeded(
                        "raw tar stream exceeds maximum archive size",
                    ));
                }
                return Err(RootfsError::InvalidHeader("truncated ustar header block"));
            }
            ReadOutcome::Full => {}
        }

        if header.iter().all(|&b| b == 0) {
            if !saw_any_header {
                return Err(RootfsError::InvalidHeader(
                    "leading zero block without entries",
                ));
            }
            // Consume optional second zero EOF block and verify stream did not hit cap.
            let mut next = [0u8; TAR_BLOCK_SIZE];
            if let ReadOutcome::Truncated = read_exact_or_eof(&mut r, &mut next)? {
                return Err(RootfsError::InvalidHeader("truncated tar trailer"));
            }
            break;
        }

        saw_any_header = true;
        entries = entries
            .checked_add(1)
            .ok_or(RootfsError::LimitExceeded("entry count overflow"))?;
        if entries > MAX_TAR_ENTRIES {
            return Err(RootfsError::LimitExceeded(
                "archive exceeds maximum entry count",
            ));
        }

        verify_ustar_header(&header)?;

        let magic = &header[257..263];
        let is_posix_ustar = magic == b"ustar\0";
        let is_gnu_ustar = magic == b"ustar ";
        if !is_posix_ustar && !is_gnu_ustar {
            return Err(RootfsError::InvalidHeader("missing ustar magic"));
        }

        let mode = parse_octal_u32(&header[100..108])?;
        if (mode & 0o7000) != 0 {
            return Err(RootfsError::InvalidMode(mode));
        }
        let perm = mode & 0o777;

        let size = parse_octal_u64(&header[124..136])?;
        let typeflag = header[156];

        let name = parse_tar_cstr(&header[0..100])?;
        let prefix = if is_posix_ustar {
            parse_tar_cstr(&header[345..500])?
        } else {
            ""
        };
        let raw_path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };

        let is_dir = typeflag == b'5';
        let rel_path_opt = normalize_and_validate_path(&raw_path, is_dir)?;

        match typeflag {
            b'0' | b'\0' => {
                let rel_path = rel_path_opt.ok_or_else(|| {
                    RootfsError::InvalidPath("regular file cannot have root '.' path".into())
                })?;
                if size > MAX_TAR_FILE_BYTES {
                    return Err(RootfsError::LimitExceeded(
                        "file exceeds 64 MiB per-file limit",
                    ));
                }
                total_bytes = total_bytes
                    .checked_add(size)
                    .ok_or(RootfsError::LimitExceeded("total size overflow"))?;
                if total_bytes > MAX_TAR_TOTAL_BYTES {
                    return Err(RootfsError::LimitExceeded(
                        "archive exceeds 256 MiB total extracted bytes",
                    ));
                }

                let dst = prepare_parent_and_target(dest_root, &rel_path)?;
                let mut out = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .mode(0o600)
                    .open(&dst)?;

                copy_exact_bounded(&mut r, &mut out, size)?;
                consume_padding(&mut r, size)?;
                out.flush()?;
                drop(out);
                fs::set_permissions(&dst, Permissions::from_mode(perm))?;
            }
            b'5' => {
                if size != 0 {
                    return Err(RootfsError::InvalidHeader(
                        "directory entry has non-zero size",
                    ));
                }
                if let Some(rel_path) = rel_path_opt {
                    let dst = prepare_parent_and_target(dest_root, &rel_path)?;
                    match fs::symlink_metadata(&dst) {
                        Ok(m) => {
                            if m.file_type().is_symlink() || !m.file_type().is_dir() {
                                return Err(RootfsError::InvalidPath(format!(
                                    "{rel_path}: collides with non-directory"
                                )));
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            DirBuilder::new().mode(perm | 0o700).create(&dst)?;
                        }
                        Err(e) => return Err(RootfsError::Io(e)),
                    }
                    fs::set_permissions(&dst, Permissions::from_mode(perm | 0o700))?;
                }
            }
            b'2' => {
                if size != 0 {
                    return Err(RootfsError::InvalidHeader(
                        "symlink entry has non-zero size",
                    ));
                }
                let rel_path = rel_path_opt.ok_or_else(|| {
                    RootfsError::InvalidPath("symlink cannot have root '.' path".into())
                })?;
                let linkname = parse_tar_cstr(&header[157..257])?;
                validate_symlink_target(&rel_path, linkname)?;
                let dst = prepare_parent_and_target(dest_root, &rel_path)?;
                std::os::unix::fs::symlink(linkname, &dst)?;
                symlinks.push(rel_path);
            }
            b'1' => {
                if size != 0 {
                    return Err(RootfsError::InvalidHeader(
                        "hardlink entry has non-zero size",
                    ));
                }
                let rel_path = rel_path_opt.ok_or_else(|| {
                    RootfsError::InvalidPath("hardlink cannot have root '.' path".into())
                })?;
                let linkname = parse_tar_cstr(&header[157..257])?;
                let target_rel = normalize_and_validate_path(linkname, false)?.ok_or_else(|| {
                    RootfsError::LinkEscape("hardlink target cannot be root '.'".into())
                })?;
                let target_disk = verify_existing_regular_target(dest_root, &target_rel)?;
                let dst = prepare_parent_and_target(dest_root, &rel_path)?;
                fs::hard_link(&target_disk, &dst)?;
            }
            other => return Err(RootfsError::UnsupportedType(other)),
        }
    }

    if r.limit() == 0 {
        return Err(RootfsError::LimitExceeded(
            "raw tar stream exceeds maximum archive size",
        ));
    }

    verify_symlink_chains_inside(dest_root, &symlinks)?;

    Ok(ExtractReport {
        entries,
        total_bytes,
    })
}

enum ReadOutcome {
    Full,
    EofClean,
    Truncated,
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<ReadOutcome, RootfsError> {
    let mut read = 0usize;
    while read < buf.len() {
        let n = r.read(&mut buf[read..])?;
        if n == 0 {
            return Ok(if read == 0 {
                ReadOutcome::EofClean
            } else {
                ReadOutcome::Truncated
            });
        }
        read += n;
    }
    Ok(ReadOutcome::Full)
}

fn verify_ustar_header(header: &[u8; TAR_BLOCK_SIZE]) -> Result<(), RootfsError> {
    let expected = parse_octal_u32(&header[148..156])?;
    let mut sum = 0u32;
    for (idx, &b) in header.iter().enumerate() {
        if (148..156).contains(&idx) {
            sum += u32::from(b' ');
        } else {
            sum += u32::from(b);
        }
    }
    if sum != expected {
        return Err(RootfsError::InvalidHeader("checksum mismatch"));
    }
    Ok(())
}

pub(crate) fn parse_octal_u64_bytes(field: &[u8]) -> Result<u64, &'static str> {
    // Reject base-256 GNU binary encoding (`0x80` high bit) so sizes/modes stay strict ustar octal.
    if !field.is_empty() && (field[0] & 0x80) != 0 {
        return Err("non-octal binary field");
    }
    let mut end = 0usize;
    while end < field.len() && field[end] != 0 {
        end += 1;
    }
    let mut start = 0usize;
    while start < end && matches!(field[start], b' ' | b'\t' | b'\n' | b'\r') {
        start += 1;
    }
    while end > start && matches!(field[end - 1], b' ' | b'\t' | b'\n' | b'\r') {
        end -= 1;
    }
    if start == end {
        return Ok(0);
    }
    let mut val = 0u64;
    let mut i = start;
    while i < end {
        let b = field[i];
        if !(b'0'..=b'7').contains(&b) {
            return Err("invalid octal digit");
        }
        val = val
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or("octal u64 overflow")?;
        i += 1;
    }
    Ok(val)
}

fn parse_octal_u32(field: &[u8]) -> Result<u32, RootfsError> {
    let v = parse_octal_u64(field)?;
    u32::try_from(v).map_err(|_| RootfsError::InvalidHeader("octal u32 overflow"))
}

fn parse_octal_u64(field: &[u8]) -> Result<u64, RootfsError> {
    parse_octal_u64_bytes(field).map_err(RootfsError::InvalidHeader)
}

fn parse_tar_cstr(field: &[u8]) -> Result<&str, RootfsError> {
    let end = match field.iter().position(|&b| b == 0) {
        Some(pos) => {
            if field[pos..].iter().any(|&b| b != 0) {
                return Err(RootfsError::InvalidPath(
                    "embedded NUL byte in tar header string".into(),
                ));
            }
            pos
        }
        None => field.len(),
    };
    std::str::from_utf8(&field[..end])
        .map_err(|_| RootfsError::InvalidPath("non-UTF8 tar path".into()))
}

pub(crate) fn validate_tar_path_bytes(
    raw: &[u8],
    is_dir: bool,
) -> Result<Option<(usize, usize)>, &'static str> {
    if raw.len() > MAX_TAR_PATH_BYTES {
        return Err("path exceeds 512 bytes");
    }
    if !raw.is_empty() && raw[0] == b'/' {
        return Err("leading '/' not allowed");
    }
    let mut end = raw.len();
    if is_dir && end > 0 && raw[end - 1] == b'/' {
        end -= 1;
    }
    let mut start = 0usize;
    if end >= 2 && raw[0] == b'.' && raw[1] == b'/' {
        start = 2;
    }
    if is_dir && (end == start || (end - start == 1 && raw[start] == b'.')) {
        let mut i = 0usize;
        while i < raw.len() {
            let b = raw[i];
            if b == 0 || b < 0x20 || b == 0x7f || b == b'\\' {
                return Err("control, NUL, or backslash in path");
            }
            i += 1;
        }
        return Ok(None);
    }
    if start >= end {
        return Err("empty path");
    }
    if raw[end - 1] == b'/' {
        return Err("trailing '/' not allowed");
    }
    if end - start >= 2 && raw[start + 1] == b':' {
        return Err("drive prefix not allowed");
    }

    let mut depth = 0usize;
    let mut seg_start = start;
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if b == 0 || b < 0x20 || b == 0x7f {
            return Err("control or NUL byte in path");
        }
        if b == b'\\' {
            return Err("backslash not allowed");
        }
        i += 1;
    }

    let mut j = start;
    while j <= end {
        if j == end || raw[j] == b'/' {
            let seg_len = j - seg_start;
            if seg_len == 0 {
                return Err("empty path component");
            }
            if (seg_len == 1 && raw[seg_start] == b'.')
                || (seg_len == 2 && raw[seg_start] == b'.' && raw[seg_start + 1] == b'.')
            {
                return Err("disallowed '.' or '..' segment");
            }
            depth += 1;
            if depth > MAX_TAR_PATH_DEPTH {
                return Err("path exceeds max depth");
            }
            seg_start = j + 1;
        }
        j += 1;
    }

    Ok(Some((start, end)))
}

fn normalize_and_validate_path(raw: &str, is_dir: bool) -> Result<Option<String>, RootfsError> {
    match validate_tar_path_bytes(raw.as_bytes(), is_dir) {
        Ok(None) => Ok(None),
        Ok(Some((start, end))) => Ok(Some(raw[start..end].to_owned())),
        Err(msg) if msg.contains("512 bytes") || msg.contains("max depth") => {
            Err(RootfsError::LimitExceeded(msg))
        }
        Err(msg) => Err(RootfsError::InvalidPath(format!("{msg}: {raw:?}"))),
    }
}

pub(crate) fn validate_symlink_target_bytes(
    link_rel_path: &[u8],
    target: &[u8],
) -> Result<(), &'static str> {
    if target.is_empty() {
        return Err("empty symlink target");
    }
    if target.len() > MAX_TAR_PATH_BYTES {
        return Err("symlink target exceeds 512 bytes");
    }
    if target[0] == b'/' {
        return Err("absolute symlink target rejected");
    }
    let mut k = 0usize;
    while k < target.len() {
        let b = target[k];
        if b == 0 || b < 0x20 || b == 0x7f {
            return Err("control or NUL byte in symlink target");
        }
        if b == b'\\' {
            return Err("backslash in symlink target");
        }
        k += 1;
    }

    let mut parent_depth = 0isize;
    let mut p_idx = 0usize;
    while p_idx < link_rel_path.len() {
        if link_rel_path[p_idx] == b'/' {
            parent_depth = parent_depth
                .checked_add(1)
                .ok_or("symlink parent depth overflow")?;
        }
        p_idx += 1;
    }

    let mut depth = parent_depth;
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i <= target.len() {
        if i == target.len() || target[i] == b'/' {
            let seg_len = i - seg_start;
            let is_dot = seg_len == 1 && target[seg_start] == b'.';
            let is_dotdot =
                seg_len == 2 && target[seg_start] == b'.' && target[seg_start + 1] == b'.';
            if seg_len > 0 && !is_dot {
                if is_dotdot {
                    depth -= 1;
                    if depth < 0 {
                        return Err("symlink target escapes extraction root");
                    }
                } else {
                    depth = depth
                        .checked_add(1)
                        .ok_or("symlink target depth overflow")?;
                }
            }
            seg_start = i + 1;
        }
        i += 1;
    }
    Ok(())
}

fn validate_symlink_target(link_rel_path: &str, target: &str) -> Result<(), RootfsError> {
    match validate_symlink_target_bytes(link_rel_path.as_bytes(), target.as_bytes()) {
        Ok(()) => Ok(()),
        Err(msg) if msg.contains("512 bytes") || msg.contains("overflow") => {
            Err(RootfsError::LimitExceeded(msg))
        }
        Err(msg) => Err(RootfsError::LinkEscape(format!(
            "{msg}: {link_rel_path} -> {target}"
        ))),
    }
}

/// Walk each parent component of `rel_path` under `dest_root`, rejecting any existing
/// symlink or non-directory along the way and creating missing directories with `0o700`.
fn prepare_parent_and_target(dest_root: &Path, rel_path: &str) -> Result<PathBuf, RootfsError> {
    let rel = Path::new(rel_path);
    let mut cur = dest_root.to_path_buf();
    let mut comps = rel.components().peekable();
    while let Some(comp) = comps.next() {
        let Component::Normal(part) = comp else {
            return Err(RootfsError::InvalidPath(format!(
                "non-normal component in {rel_path:?}"
            )));
        };
        cur.push(part);
        if comps.peek().is_some() {
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(RootfsError::LinkEscape(format!(
                            "parent {} is a symlink or non-directory",
                            cur.display()
                        )));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    DirBuilder::new().mode(0o700).create(&cur)?;
                }
                Err(e) => return Err(RootfsError::Io(e)),
            }
        }
    }
    Ok(cur)
}

fn verify_existing_regular_target(dest_root: &Path, rel_path: &str) -> Result<PathBuf, RootfsError> {
    let mut cur = dest_root.to_path_buf();
    let mut comps = Path::new(rel_path).components().peekable();
    while let Some(comp) = comps.next() {
        let Component::Normal(part) = comp else {
            return Err(RootfsError::InvalidPath(format!(
                "non-normal component in hardlink target {rel_path:?}"
            )));
        };
        cur.push(part);
        let meta = fs::symlink_metadata(&cur).map_err(|_| {
            RootfsError::LinkEscape(format!(
                "hardlink target {rel_path:?} does not exist inside root"
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(RootfsError::LinkEscape(format!(
                "hardlink target {rel_path:?} traverses or points to a symlink"
            )));
        }
        if comps.peek().is_some() {
            if !meta.file_type().is_dir() {
                return Err(RootfsError::LinkEscape(format!(
                    "hardlink target parent in {rel_path:?} is not a directory"
                )));
            }
        } else if !meta.file_type().is_file() {
            return Err(RootfsError::LinkEscape(format!(
                "hardlink target {rel_path:?} is not a regular file"
            )));
        }
    }
    Ok(cur)
}

fn copy_exact_bounded<R: Read, W: Write>(
    r: &mut R,
    w: &mut W,
    size: u64,
) -> Result<(), RootfsError> {
    let mut left = size;
    let mut buf = [0u8; 64 * 1024];
    while left > 0 {
        let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
        let n = r.read(&mut buf[..want])?;
        if n == 0 {
            return Err(RootfsError::InvalidHeader("truncated file payload"));
        }
        w.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

fn consume_padding<R: Read>(r: &mut R, size: u64) -> Result<(), RootfsError> {
    let rem = usize::try_from(size % (TAR_BLOCK_SIZE as u64)).unwrap_or(0);
    if rem == 0 {
        return Ok(());
    }
    let pad_len = TAR_BLOCK_SIZE - rem;
    let mut pad = [0u8; TAR_BLOCK_SIZE];
    match read_exact_or_eof(r, &mut pad[..pad_len])? {
        ReadOutcome::Full => Ok(()),
        ReadOutcome::EofClean | ReadOutcome::Truncated => {
            Err(RootfsError::InvalidHeader("truncated file block padding"))
        }
    }
}

/// Resolve every extracted symlink chain step-by-step (without calling host OS
/// resolution beyond `read_link` inside `dest_root`) to ensure chained symlinks
/// (even dangling ones) cannot escape `dest_root` or form unbounded loops.
fn verify_symlink_chains_inside(dest_root: &Path, symlinks: &[String]) -> Result<(), RootfsError> {
    const MAX_SYMLINK_HOPS: usize = 32;
    for link_rel in symlinks {
        let mut stack: Vec<String> = Vec::new();
        let mut pending: Vec<String> = link_rel
            .split('/')
            .map(str::to_owned)
            .collect();
        let mut hops = 0usize;
        let mut idx = 0usize;
        while idx < pending.len() {
            let seg = pending[idx].clone();
            idx += 1;
            match seg.as_str() {
                "" | "." => continue,
                ".." => {
                    if stack.pop().is_none() {
                        return Err(RootfsError::LinkEscape(format!(
                            "symlink chain from {link_rel:?} escapes extraction root"
                        )));
                    }
                    continue;
                }
                _ => {}
            }
            stack.push(seg);
            let mut disk_path = dest_root.to_path_buf();
            for s in &stack {
                disk_path.push(s);
            }
            if let Ok(meta) = fs::symlink_metadata(&disk_path) {
                if meta.file_type().is_symlink() {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return Err(RootfsError::LinkEscape(format!(
                            "symlink chain from {link_rel:?} exceeds max hops"
                        )));
                    }
                    let target = fs::read_link(&disk_path)?;
                    let target_str = target.to_str().ok_or_else(|| {
                        RootfsError::LinkEscape("non-UTF8 symlink target on disk".into())
                    })?;
                    if target_str.starts_with('/') {
                        return Err(RootfsError::LinkEscape(format!(
                            "absolute symlink target {target_str:?}"
                        )));
                    }
                    // Replace current symlink leaf with its parent + target + remaining segments.
                    stack.pop();
                    let mut next_pending: Vec<String> = target_str
                        .split('/')
                        .map(str::to_owned)
                        .collect();
                    next_pending.extend_from_slice(&pending[idx..]);
                    pending = next_pending;
                    idx = 0;
                }
            }
        }
    }
    Ok(())
}
