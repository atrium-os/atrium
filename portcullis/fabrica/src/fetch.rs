//! Phase 1: Fetch & Verify (zero code execution, hostile-input safe).
//!
//! Stages source trees or verified `.tar` / `.tar.gz` archives and optional
//! vendor trees/archives into a fresh staging directory, verifies `Cargo.lock`
//! and `[[patch]]` SHA-256 digests BEFORE any compiler runs, refuses upstream
//! `.cargo/` configuration injection, applies verified unified patches in pure
//! Rust, and writes Fabrica's authoritative offline `.cargo/config.toml`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::recipe::{is_safe_rel_path, Recipe, MAX_REL_PATH_BYTES};

/// Default hard bounds against archive bombs and hostile trees.
pub const DEFAULT_MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;
const MAX_PATH_DEPTH: usize = 64;
const MAX_TAR_PATH_LEN: usize = 512;
const MAX_PAX_BYTES: u64 = 64 * 1024;
const MAX_LOCKFILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PATCH_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PATCH_TARGET_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    pub max_archive_bytes: u64,
    pub max_unpacked_bytes: u64,
    pub max_file_bytes: u64,
    pub max_entries: usize,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: DEFAULT_MAX_ARCHIVE_BYTES,
            max_unpacked_bytes: DEFAULT_MAX_UNPACKED_BYTES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SourceInput<'a> {
    Dir(&'a Path),
    Archive(&'a Path),
}

#[derive(Debug, Clone, Copy)]
pub enum VendorInput<'a> {
    None,
    Dir(&'a Path),
    Archive(&'a Path),
}

#[derive(Debug, Clone, Copy)]
pub struct StageOpts<'a> {
    pub source: SourceInput<'a>,
    pub vendor: VendorInput<'a>,
    /// Directory containing `[[patch]]` files; required when `recipe.patches` is non-empty.
    pub patch_dir: Option<&'a Path>,
    /// Optional overlay directory containing `recipe.build.manifest` (`atrium.toml`).
    /// When `None`, `recipe.build.manifest` is read strictly from `crate_dir`.
    pub manifest_dir: Option<&'a Path>,
    pub limits: FetchLimits,
}

/// Verified, air-gap-ready inputs staged on disk before Phase 2 starts.
#[derive(Debug, Clone)]
pub struct StagedInputs {
    pub src_dir: PathBuf,
    pub crate_dir: PathBuf,
    pub vendor_dir: PathBuf,
    pub cargo_home: PathBuf,
    pub cargo_config_path: PathBuf,
    pub manifest_path: PathBuf,
    pub lock_sha256: String,
    pub has_vendor: bool,
}

/// Execute Phase 1 inside an empty `stage_root`:
/// 1. Stage source (verifying archive SHA-256 BEFORE unpacking if archive).
/// 2. Stage vendor (verifying archive SHA-256 BEFORE unpacking if archive).
/// 3. Verify `Cargo.lock` SHA-256 matches `recipe.source.lock_sha256`.
/// 4. Verify and apply every `[[patch]]` in order (pure Rust unified diff).
/// 5. Verify `atrium.toml` exists as a regular non-symlink file.
/// 6. Write Fabrica's offline `.cargo/config.toml` pointing `crates-io` to `vendor/`.
pub fn stage_inputs(
    recipe: &Recipe,
    stage_root: &Path,
    opts: StageOpts<'_>,
) -> Result<StagedInputs, String> {
    let root_meta = fs::symlink_metadata(stage_root)
        .map_err(|e| format!("{}: {e}", stage_root.display()))?;
    if !root_meta.file_type().is_dir() {
        return Err(format!(
            "{}: stage root must be a real directory",
            stage_root.display()
        ));
    }

    let src_dir = stage_root.join("src");
    let vendor_dir = stage_root.join("vendor");
    let cargo_home = stage_root.join("cargo_home");
    create_dir_strict(&src_dir, 0o755)?;
    create_dir_strict(&vendor_dir, 0o755)?;
    create_dir_strict(&cargo_home, 0o700)?;

    // 1. Stage source tree (forbidding upstream `.cargo/` config injection).
    match opts.source {
        SourceInput::Dir(dir) => {
            copy_tree_safe(dir, &src_dir, opts.limits, true)?;
        }
        SourceInput::Archive(archive_path) => {
            let expected = recipe.source.archive_sha256.as_deref().ok_or_else(|| {
                "staging a source archive requires [source].archive_sha256 in recipe.toml"
                    .to_string()
            })?;
            extract_verified_tar(archive_path, expected, &src_dir, opts.limits, true)?;
        }
    }

    // 2. Stage vendor tree (optional, fail-closed when pinned in recipe).
    let has_vendor = match opts.vendor {
        VendorInput::None => {
            if recipe.source.vendor_sha256.is_some() {
                return Err(
                    "recipe specifies [source].vendor_sha256 but no vendor input was supplied"
                        .into(),
                );
            }
            false
        }
        VendorInput::Dir(dir) => {
            copy_tree_safe(dir, &vendor_dir, opts.limits, false)?;
            true
        }
        VendorInput::Archive(archive_path) => {
            let expected = recipe.source.vendor_sha256.as_deref().ok_or_else(|| {
                "staging a vendor archive requires [source].vendor_sha256 in recipe.toml"
                    .to_string()
            })?;
            extract_verified_tar(archive_path, expected, &vendor_dir, opts.limits, false)?;
            true
        }
    };

    // Resolve optional subdir strictly without following symlinks.
    let crate_dir = match &recipe.source.subdir {
        Some(sub) => resolve_safe_subdir(&src_dir, sub)?,
        None => src_dir.clone(),
    };

    // 3. Verify Cargo.lock SHA-256 BEFORE applying patches or running cargo.
    let lock_path = crate_dir.join("Cargo.lock");
    let lock_bytes = opifex::content::read_regular_nofollow(&lock_path, MAX_LOCKFILE_BYTES)
        .map_err(|e| format!("failed to read Cargo.lock: {e}"))?;
    let actual_lock_sha = sha256_hex(&lock_bytes);
    if actual_lock_sha != recipe.source.lock_sha256 {
        return Err(format!(
            "Cargo.lock SHA-256 mismatch: expected {}, got {}",
            recipe.source.lock_sha256, actual_lock_sha
        ));
    }

    // 4. Verify every [[patch]] SHA-256 before applying.
    if !recipe.patches.is_empty() {
        let patch_base = opts.patch_dir.ok_or_else(|| {
            "recipe declares [[patch]] entries but no patch directory was supplied".to_string()
        })?;
        for patch in &recipe.patches {
            let patch_path = resolve_safe_rel_file(patch_base, &patch.path)?;
            let patch_bytes = opifex::content::read_regular_nofollow(&patch_path, MAX_PATCH_BYTES)
                .map_err(|e| format!("patch {:?}: {e}", patch.path))?;
            let actual = sha256_hex(&patch_bytes);
            if actual != patch.sha256 {
                return Err(format!(
                    "patch {:?} SHA-256 mismatch: expected {}, got {}",
                    patch.path, patch.sha256, actual
                ));
            }
            let patch_text = std::str::from_utf8(&patch_bytes)
                .map_err(|_| format!("patch {:?}: not valid UTF-8", patch.path))?;
            apply_unified_patch_safe(&crate_dir, patch_text)
                .map_err(|e| format!("patch {:?}: {e}", patch.path))?;
        }
        // Re-verify Cargo.lock was not altered by any patch.
        let lock_after = opifex::content::read_regular_nofollow(&lock_path, MAX_LOCKFILE_BYTES)?;
        if sha256_hex(&lock_after) != recipe.source.lock_sha256 {
            return Err("Cargo.lock changed after applying patches (refused)".into());
        }
    }

    // 5. Verify atrium.toml exists as a regular non-symlink file.
    let manifest_base = opts.manifest_dir.unwrap_or(&crate_dir);
    let manifest_path = resolve_safe_rel_file(manifest_base, &recipe.build.manifest)?;
    let _ = opifex::content::read_regular_nofollow(&manifest_path, opifex::content::MAX_MANIFEST)
        .map_err(|e| format!("build.manifest {:?}: {e}", recipe.build.manifest))?;

    // 6. Write authoritative offline Cargo configuration pointing crates-io
    // strictly to the verified vendor directory (even if empty, preventing any
    // network access).
    let config_text = render_offline_cargo_config(&vendor_dir)?;
    let cargo_config_path = cargo_home.join("config.toml");
    write_file_excl_nofollow(&cargo_config_path, config_text.as_bytes(), 0o444)?;

    // Also place Fabrica's offline config at `<src_dir>/.cargo/config.toml`
    // (safe because Phase 1 rejected any pre-existing upstream `.cargo/`).
    let src_dot_cargo = src_dir.join(".cargo");
    create_dir_strict(&src_dot_cargo, 0o755)?;
    write_file_excl_nofollow(
        &src_dot_cargo.join("config.toml"),
        config_text.as_bytes(),
        0o444,
    )?;

    Ok(StagedInputs {
        src_dir,
        crate_dir,
        vendor_dir,
        cargo_home,
        cargo_config_path,
        manifest_path,
        lock_sha256: actual_lock_sha,
        has_vendor,
    })
}

/// Render an offline `.cargo/config.toml` after validating that `vendor_dir`
/// contains no TOML-breaking or control characters (refuses rather than escapes).
pub fn render_offline_cargo_config(vendor_dir: &Path) -> Result<String, String> {
    let dir_str = vendor_dir
        .to_str()
        .ok_or_else(|| "vendor directory path is not valid UTF-8".to_string())?;
    if dir_str.is_empty()
        || dir_str.len() > 1024
        || !dir_str.starts_with('/')
        || dir_str
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || matches!(b, b'"' | b'\\' | b'\''))
    {
        return Err(format!(
            "vendor directory path {:?} contains characters refused by offline config renderer",
            dir_str
        ));
    }
    Ok(format!(
        "# Generated by Fabrica (air-gapped offline vendoring)\n\
         [net]\n\
         offline = true\n\
         \n\
         [source.crates-io]\n\
         replace-with = \"fabrica-vendor\"\n\
         \n\
         [source.fabrica-vendor]\n\
         directory = \"{dir_str}\"\n"
    ))
}

/// SHA-256 lowercase hex of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    opifex::content::hex(&Sha256::digest(bytes))
}

/// Stream-hash a regular non-symlink file and verify its SHA-256 matches
/// `expected_sha256` BEFORE extracting it as `.tar` or `.tar.gz`.
pub fn extract_verified_tar(
    archive_path: &Path,
    expected_sha256: &str,
    dest: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    let mut file = opifex::content::open_nofollow(archive_path)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", archive_path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", archive_path.display()));
    }
    if meta.len() > limits.max_archive_bytes {
        return Err(format!(
            "{}: archive exceeds max_archive_bytes ({} > {})",
            archive_path.display(),
            meta.len(),
            limits.max_archive_bytes
        ));
    }

    // Hash the already-opened file descriptor before parsing any byte.
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total_read = 0u64;
    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", archive_path.display()))?;
        if n == 0 {
            break;
        }
        if magic_len < 2 {
            let take = (2 - magic_len).min(n);
            magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
            magic_len += take;
        }
        total_read = total_read
            .checked_add(n as u64)
            .ok_or_else(|| "archive byte count overflow".to_string())?;
        if total_read > limits.max_archive_bytes {
            return Err(format!(
                "{}: archive exceeds max_archive_bytes ({})",
                archive_path.display(),
                limits.max_archive_bytes
            ));
        }
        hasher.update(&buf[..n]);
    }

    let got_sha = opifex::content::hex(&hasher.finalize());
    if got_sha != expected_sha256 {
        return Err(format!(
            "{}: SHA-256 mismatch before extraction (expected {expected_sha256}, got {got_sha})",
            archive_path.display()
        ));
    }

    // Rewind the same file descriptor (eliminates TOCTOU between verify and extract).
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("{}: seek failed: {e}", archive_path.display()))?;

    let is_gzip = magic_len == 2 && magic == [0x1f, 0x8b];
    if is_gzip {
        // Bound the decompressed tar stream itself against gzip bombs.
        let header_slack = (limits.max_entries as u64)
            .saturating_mul(1024)
            .saturating_add(1024 * 1024);
        let max_stream = limits.max_unpacked_bytes.saturating_add(header_slack);
        let limited_in = file.take(limits.max_archive_bytes);
        let gz = GzDecoder::new(limited_in);
        let mut bounded_stream = gz.take(max_stream.saturating_add(1));
        let res = extract_tar_stream(&mut bounded_stream, dest, limits, forbid_dot_cargo)?;
        if bounded_stream.limit() == 0 {
            return Err("tar.gz stream exceeded decompressed byte ceiling (bomb protection)".into());
        }
        Ok(res)
    } else {
        let mut bounded_stream = file.take(limits.max_archive_bytes);
        extract_tar_stream(&mut bounded_stream, dest, limits, forbid_dot_cargo)
    }
}

/// Hostile-safe USTAR/PAX tar stream extractor (pure Rust, zero external tar crate).
///
/// Refuses:
/// - invalid header checksums or malformed octal numbers
/// - absolute paths, `..`, backslashes, control chars, excessive depth
/// - hardlinks (type `'1'`), devices (`'3'`, `'4'`), FIFOs (`'6'`), unknown types
/// - symlinks escaping `dest`
/// - setuid/setgid/sticky mode bits (`0o7000`)
/// - pre-existing `.cargo/` entries when `forbid_dot_cargo` is true
/// - duplicate files, writing through symlinks, entry-count bombs, and size bombs
pub fn extract_tar_stream<R: Read>(
    reader: &mut R,
    dest: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut seen_paths = BTreeSet::new();
    let mut pax_path: Option<String> = None;
    let mut pax_linkpath: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_longname: Option<String> = None;
    let mut gnu_longlink: Option<String> = None;
    let mut zero_blocks = 0u8;
    let mut header_count = 0usize;
    let max_headers = limits
        .max_entries
        .saturating_mul(4)
        .saturating_add(64);
    let mut header = [0u8; 512];
    let mut copy_buf = vec![0u8; 64 * 1024];

    loop {
        match read_full_or_eof(reader, &mut header)? {
            0 => break,
            512 => {}
            n => return Err(format!("tar truncated inside header ({n} bytes)")),
        }

        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;

        header_count = header_count
            .checked_add(1)
            .ok_or_else(|| "tar header count overflow".to_string())?;
        if header_count > max_headers {
            return Err(format!(
                "tar header count exceeds bound ({max_headers})"
            ));
        }

        verify_tar_checksum(&header)?;

        let typeflag = header[156];
        let raw_mode = parse_tar_octal(&header[100..108], "mode")?;
        let raw_size = parse_tar_octal(&header[124..136], "size")?;
        let raw_pad = (512 - (raw_size % 512)) % 512;

        match typeflag {
            b'x' => {
                if raw_size > MAX_PAX_BYTES {
                    return Err(format!(
                        "tar PAX header exceeds {MAX_PAX_BYTES} byte limit"
                    ));
                }
                let n = usize::try_from(raw_size)
                    .map_err(|_| "tar PAX header length overflow".to_string())?;
                let mut data = vec![0u8; n];
                reader
                    .read_exact(&mut data)
                    .map_err(|e| format!("tar PAX read error: {e}"))?;
                skip_exact(reader, raw_pad)?;
                parse_pax_records(&data, &mut pax_path, &mut pax_linkpath, &mut pax_size)?;
                continue;
            }
            b'g' => {
                if raw_size > MAX_PAX_BYTES {
                    return Err(format!(
                        "tar global PAX header exceeds {MAX_PAX_BYTES} byte limit"
                    ));
                }
                skip_exact(
                    reader,
                    raw_size.checked_add(raw_pad).ok_or("tar size overflow")?,
                )?;
                continue;
            }
            b'L' => {
                if raw_size == 0 || raw_size > MAX_TAR_PATH_LEN as u64 {
                    return Err(format!(
                        "tar GNU longname exceeds {MAX_TAR_PATH_LEN} bytes"
                    ));
                }
                let n = usize::try_from(raw_size)
                    .map_err(|_| "tar GNU longname length overflow".to_string())?;
                let mut data = vec![0u8; n];
                reader
                    .read_exact(&mut data)
                    .map_err(|e| format!("tar GNU longname read error: {e}"))?;
                skip_exact(reader, raw_pad)?;
                while data.last() == Some(&0) {
                    data.pop();
                }
                let s = String::from_utf8(data)
                    .map_err(|_| "tar GNU longname is not valid UTF-8".to_string())?;
                gnu_longname = Some(s);
                continue;
            }
            b'K' => {
                if raw_size == 0 || raw_size > MAX_TAR_PATH_LEN as u64 {
                    return Err(format!(
                        "tar GNU longlink exceeds {MAX_TAR_PATH_LEN} bytes"
                    ));
                }
                let n = usize::try_from(raw_size)
                    .map_err(|_| "tar GNU longlink length overflow".to_string())?;
                let mut data = vec![0u8; n];
                reader
                    .read_exact(&mut data)
                    .map_err(|e| format!("tar GNU longlink read error: {e}"))?;
                skip_exact(reader, raw_pad)?;
                while data.last() == Some(&0) {
                    data.pop();
                }
                let s = String::from_utf8(data)
                    .map_err(|_| "tar GNU longlink is not valid UTF-8".to_string())?;
                gnu_longlink = Some(s);
                continue;
            }
            _ => {}
        }

        let size = pax_size.take().unwrap_or(raw_size);
        let pad = (512 - (size % 512)) % 512;

        entries = entries
            .checked_add(1)
            .ok_or_else(|| "tar entry count overflow".to_string())?;
        if entries > limits.max_entries {
            return Err(format!(
                "tar entry count exceeds max_entries ({})",
                limits.max_entries
            ));
        }

        let raw_name = if let Some(p) = pax_path.take() {
            p
        } else if let Some(p) = gnu_longname.take() {
            p
        } else {
            extract_ustar_path(&header)?
        };
        let raw_link = if let Some(l) = pax_linkpath.take() {
            l
        } else if let Some(l) = gnu_longlink.take() {
            l
        } else {
            extract_cstr(&header[157..257], "linkname")?
        };

        let is_dir = typeflag == b'5';
        let clean_path = sanitize_tar_path(&raw_name, is_dir)?;

        // A top-level `./` directory entry is benign in tarballs created with `tar -cf x.tar .`.
        if is_dir && clean_path.is_empty() {
            if size != 0 {
                return Err("tar directory entry has non-zero payload".into());
            }
            continue;
        }

        if forbid_dot_cargo && is_dot_cargo_path(&clean_path) {
            return Err(format!(
                "tar entry {:?}: upstream .cargo/ configuration is refused",
                clean_path
            ));
        }

        let mode_low12 = u32::try_from(raw_mode & 0o7777).unwrap_or(0);
        if mode_low12 & 0o7000 != 0 && typeflag != b'2' {
            return Err(format!(
                "tar entry {:?}: setuid/setgid/sticky mode bits ({mode_low12:04o}) refused",
                clean_path
            ));
        }

        match typeflag {
            b'5' => {
                if size != 0 {
                    return Err(format!(
                        "tar directory {:?} has non-zero payload",
                        clean_path
                    ));
                }
                ensure_dir_chain_safe(dest, &clean_path)?;
                seen_paths.insert(clean_path);
            }
            b'0' | 0 => {
                if size > limits.max_file_bytes {
                    return Err(format!(
                        "tar file {:?} exceeds max_file_bytes ({size} > {})",
                        clean_path, limits.max_file_bytes
                    ));
                }
                total_bytes = total_bytes
                    .checked_add(size)
                    .ok_or_else(|| "tar total byte count overflow".to_string())?;
                if total_bytes > limits.max_unpacked_bytes {
                    return Err(format!(
                        "tar unpacked bytes exceed max_unpacked_bytes ({total_bytes} > {})",
                        limits.max_unpacked_bytes
                    ));
                }
                if !seen_paths.insert(clean_path.clone()) {
                    return Err(format!("tar duplicate path {:?}", clean_path));
                }
                if let Some((parent, _)) = clean_path.rsplit_once('/') {
                    ensure_dir_chain_safe(dest, parent)?;
                }
                let out_path = dest.join(&clean_path);
                let safe_mode = (mode_low12 & 0o755) | 0o600;
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .mode(safe_mode)
                    .open(&out_path)
                    .map_err(|e| format!("tar extract {:?}: {e}", clean_path))?;

                let mut remaining = size;
                while remaining > 0 {
                    let want = usize::try_from(remaining.min(copy_buf.len() as u64))
                        .unwrap_or(copy_buf.len());
                    reader
                        .read_exact(&mut copy_buf[..want])
                        .map_err(|e| format!("tar truncated inside {:?}: {e}", clean_path))?;
                    out.write_all(&copy_buf[..want])
                        .map_err(|e| format!("tar write {:?}: {e}", clean_path))?;
                    remaining -= want as u64;
                }
                drop(out);
                let final_mode = if mode_low12 & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                fs::set_permissions(&out_path, fs::Permissions::from_mode(final_mode))
                    .map_err(|e| format!("chmod {:?}: {e}", clean_path))?;
                skip_exact(reader, pad)?;
            }
            b'2' => {
                return Err(format!(
                    "tar entry {:?} -> {:?}: symlinks are refused in Phase 1 source/vendor archives",
                    clean_path, raw_link
                ));
            }
            b'1' => {
                return Err(format!(
                    "tar entry {:?}: hardlinks are refused",
                    clean_path
                ));
            }
            b'3' | b'4' | b'6' => {
                return Err(format!(
                    "tar entry {:?}: device/FIFO entries are refused",
                    clean_path
                ));
            }
            other => {
                return Err(format!(
                    "tar entry {:?}: unsupported/unsafe typeflag 0x{other:02x}",
                    clean_path
                ));
            }
        }
    }

    Ok((entries, total_bytes))
}

/// Safe recursive copy of a local directory into `dst` (hostile-input safe).
pub fn copy_tree_safe(
    src: &Path,
    dst: &Path,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
) -> Result<(usize, u64), String> {
    let meta =
        fs::symlink_metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "{}: source must be a real directory (not a symlink)",
            src.display()
        ));
    }
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut copy_buf = vec![0u8; 64 * 1024];
    copy_dir_inner(
        src,
        dst,
        "",
        0,
        limits,
        forbid_dot_cargo,
        &mut entries,
        &mut total_bytes,
        &mut copy_buf,
    )?;
    Ok((entries, total_bytes))
}

#[allow(clippy::too_many_arguments)]
fn copy_dir_inner(
    src_root: &Path,
    dst_root: &Path,
    rel: &str,
    depth: usize,
    limits: FetchLimits,
    forbid_dot_cargo: bool,
    entries: &mut usize,
    total_bytes: &mut u64,
    copy_buf: &mut [u8],
) -> Result<(), String> {
    if depth > MAX_PATH_DEPTH {
        return Err(format!("source tree exceeds max depth {MAX_PATH_DEPTH}"));
    }
    let cur_src = if rel.is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(&cur_src).map_err(|e| format!("{}: {e}", cur_src.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", cur_src.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: non-UTF-8 filename {:?}", cur_src.display(), n))?;
        names.push(name);
    }
    names.sort();

    for name in names {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(format!("source contains unsafe filename {:?}", name));
        }
        let rel_path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if forbid_dot_cargo && is_dot_cargo_path(&rel_path) {
            return Err(format!(
                "source entry {:?}: upstream .cargo/ configuration is refused",
                rel_path
            ));
        }
        *entries = entries
            .checked_add(1)
            .ok_or_else(|| "source entry count overflow".to_string())?;
        if *entries > limits.max_entries {
            return Err(format!(
                "source tree exceeds max_entries ({})",
                limits.max_entries
            ));
        }

        let from = src_root.join(&rel_path);
        let to = dst_root.join(&rel_path);
        let meta =
            fs::symlink_metadata(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        let ft = meta.file_type();
        let mode = meta.mode() & 0o7777;

        if ft.is_symlink() {
            return Err(format!(
                "{rel_path}: symlinks are refused in Phase 1 source/vendor trees"
            ));
        } else if ft.is_dir() {
            if mode & 0o7000 != 0 {
                return Err(format!(
                    "{rel_path}: setuid/setgid/sticky directory mode ({mode:04o}) refused"
                ));
            }
            create_dir_strict(&to, 0o755)?;
            copy_dir_inner(
                src_root,
                dst_root,
                &rel_path,
                depth + 1,
                limits,
                forbid_dot_cargo,
                entries,
                total_bytes,
                copy_buf,
            )?;
        } else if ft.is_file() {
            if mode & 0o7000 != 0 {
                return Err(format!(
                    "{rel_path}: setuid/setgid/sticky file mode ({mode:04o}) refused"
                ));
            }
            if meta.nlink() > 1 {
                return Err(format!(
                    "{rel_path}: hardlink (nlink={}) refused in source tree",
                    meta.nlink()
                ));
            }
            let mut r = opifex::content::open_nofollow(&from)?;
            let fmeta = r
                .metadata()
                .map_err(|e| format!("{rel_path}: fstat failed: {e}"))?;
            if !fmeta.is_file() {
                return Err(format!("{rel_path}: not a regular file"));
            }
            let size = fmeta.len();
            if size > limits.max_file_bytes {
                return Err(format!(
                    "{rel_path}: file exceeds max_file_bytes ({size} > {})",
                    limits.max_file_bytes
                ));
            }
            let final_mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            let mut w = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(final_mode)
                .open(&to)
                .map_err(|e| format!("{rel_path}: create failed: {e}"))?;

            let mut copied = 0u64;
            loop {
                let n = r
                    .read(copy_buf)
                    .map_err(|e| format!("{rel_path}: read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                copied = copied
                    .checked_add(n as u64)
                    .ok_or_else(|| "copied byte overflow".to_string())?;
                if copied > limits.max_file_bytes {
                    return Err(format!("{rel_path}: grew past max_file_bytes during copy"));
                }
                *total_bytes = total_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| "total byte overflow".to_string())?;
                if *total_bytes > limits.max_unpacked_bytes {
                    return Err(format!(
                        "source tree exceeds max_unpacked_bytes ({})",
                        limits.max_unpacked_bytes
                    ));
                }
                w.write_all(&copy_buf[..n])
                    .map_err(|e| format!("{rel_path}: write failed: {e}"))?;
            }
            drop(w);
            fs::set_permissions(&to, fs::Permissions::from_mode(final_mode))
                .map_err(|e| format!("{rel_path}: chmod failed: {e}"))?;
        } else {
            return Err(format!(
                "{rel_path}: special file (FIFO, socket, or device) refused in source tree"
            ));
        }
    }
    Ok(())
}

/// Pure-Rust strict unified diff patch applier.
///
/// Refuses path traversal, symlinks, patches targeting `Cargo.lock` or `.cargo/`,
/// fuzzy offsets, and binary patches. Zero external `patch`/`git` invocation.
pub fn apply_unified_patch_safe(crate_dir: &Path, patch_text: &str) -> Result<(), String> {
    let lines: Vec<&str> = patch_text.lines().collect();
    let mut i = 0usize;
    let mut applied_files = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("GIT binary patch") || line.starts_with("Binary files ") {
            return Err("binary patches are refused".into());
        }
        if !line.starts_with("--- ") {
            i += 1;
            continue;
        }
        let Some(next_line) = lines.get(i + 1) else {
            return Err("truncated unified diff header (missing `+++`)".into());
        };
        if !next_line.starts_with("+++ ") {
            i += 1;
            continue;
        }
        let old_raw = strip_diff_header_path(&line[4..]);
        let new_raw = strip_diff_header_path(&next_line[4..]);
        let rel_path = if new_raw == "/dev/null" {
            return Err("file deletion patches are not supported".into());
        } else {
            clean_patch_path(new_raw)?
        };
        let is_new_file = old_raw == "/dev/null";
        if !is_new_file {
            let old_clean = clean_patch_path(old_raw)?;
            if old_clean != rel_path {
                return Err(format!(
                    "patch rename {:?} -> {:?} is not supported",
                    old_clean, rel_path
                ));
            }
        }
        if rel_path == "Cargo.lock" || is_dot_cargo_path(&rel_path) {
            return Err(format!(
                "patch targeting protected path {:?} is refused",
                rel_path
            ));
        }

        i += 2;
        let mut hunks = Vec::new();
        while i < lines.len() && lines[i].starts_with("@@ ") {
            let hdr = parse_hunk_header(lines[i])?;
            i += 1;
            let mut hunk_lines = Vec::new();
            let mut old_seen = 0usize;
            let mut new_seen = 0usize;
            while i < lines.len() && (old_seen < hdr.old_count || new_seen < hdr.new_count) {
                let l = lines[i];
                if l == "\\ No newline at end of file" {
                    i += 1;
                    continue;
                }
                let mut chars = l.chars();
                match chars.next() {
                    Some(' ') => {
                        hunk_lines.push((' ', &l[1..]));
                        old_seen += 1;
                        new_seen += 1;
                    }
                    Some('-') => {
                        hunk_lines.push(('-', &l[1..]));
                        old_seen += 1;
                    }
                    Some('+') => {
                        hunk_lines.push(('+', &l[1..]));
                        new_seen += 1;
                    }
                    _ => {
                        return Err(format!(
                            "malformed unified diff hunk line in {:?}: {:?}",
                            rel_path, l
                        ));
                    }
                }
                i += 1;
            }
            if old_seen != hdr.old_count || new_seen != hdr.new_count {
                return Err(format!(
                    "truncated unified diff hunk in {:?}",
                    rel_path
                ));
            }
            hunks.push((hdr, hunk_lines));
        }
        if hunks.is_empty() {
            return Err(format!("patch for {:?} contains no hunks", rel_path));
        }

        let target_path = if is_new_file {
            if let Some((parent, _)) = rel_path.rsplit_once('/') {
                ensure_dir_chain_safe(crate_dir, parent)?;
            }
            let p = crate_dir.join(&rel_path);
            if fs::symlink_metadata(&p).is_ok() {
                return Err(format!("patch creates {:?} which already exists", rel_path));
            }
            p
        } else {
            resolve_safe_rel_file(crate_dir, &rel_path)?
        };

        let (orig_lines, target_mode): (Vec<String>, u32) = if is_new_file {
            (Vec::new(), 0o644)
        } else {
            let meta = fs::symlink_metadata(&target_path)
                .map_err(|e| format!("{rel_path}: stat failed: {e}"))?;
            let final_mode = if meta.mode() & 0o111 != 0 { 0o755 } else { 0o644 };
            let bytes =
                opifex::content::read_regular_nofollow(&target_path, MAX_PATCH_TARGET_BYTES)?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| format!("{rel_path}: target file is not UTF-8"))?;
            (text.lines().map(str::to_string).collect(), final_mode)
        };

        let mut out_lines: Vec<String> = Vec::with_capacity(orig_lines.len());
        let mut cursor = 0usize;
        for (hdr, hlines) in hunks {
            let start_idx = if hdr.old_count == 0 {
                hdr.old_start
            } else {
                hdr.old_start
                    .checked_sub(1)
                    .ok_or_else(|| format!("{rel_path}: invalid hunk start line 0"))?
            };
            if start_idx < cursor || start_idx > orig_lines.len() {
                return Err(format!(
                    "{rel_path}: hunk start {} out of bounds (cursor={cursor}, lines={})",
                    hdr.old_start,
                    orig_lines.len()
                ));
            }
            out_lines.extend_from_slice(&orig_lines[cursor..start_idx]);
            cursor = start_idx;
            for (op, content) in hlines {
                match op {
                    ' ' => {
                        let Some(actual) = orig_lines.get(cursor) else {
                            return Err(format!("{rel_path}: context line past EOF"));
                        };
                        if actual != content {
                            return Err(format!(
                                "{rel_path}: context mismatch at line {} (expected {:?}, got {:?})",
                                cursor + 1,
                                content,
                                actual
                            ));
                        }
                        out_lines.push(actual.clone());
                        cursor += 1;
                    }
                    '-' => {
                        let Some(actual) = orig_lines.get(cursor) else {
                            return Err(format!("{rel_path}: removal line past EOF"));
                        };
                        if actual != content {
                            return Err(format!(
                                "{rel_path}: removal mismatch at line {} (expected {:?}, got {:?})",
                                cursor + 1,
                                content,
                                actual
                            ));
                        }
                        cursor += 1;
                    }
                    '+' => {
                        out_lines.push(content.to_string());
                    }
                    _ => unreachable!(),
                }
            }
        }
        out_lines.extend_from_slice(&orig_lines[cursor..]);
        let mut rendered = out_lines.join("\n");
        if !rendered.is_empty() {
            rendered.push('\n');
        }

        if is_new_file {
            write_file_excl_nofollow(&target_path, rendered.as_bytes(), target_mode)?;
        } else {
            let tmp_name = format!(
                ".fabrica.patch.{}.{}",
                std::process::id(),
                applied_files
            );
            let tmp_path = target_path
                .parent()
                .unwrap_or(crate_dir)
                .join(tmp_name);
            write_file_excl_nofollow(&tmp_path, rendered.as_bytes(), 0o600)?;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(target_mode))
                .map_err(|e| {
                    let _ = fs::remove_file(&tmp_path);
                    format!("{rel_path}: chmod failed: {e}")
                })?;
            // Verify target is still a regular non-symlink before replacing.
            let m = fs::symlink_metadata(&target_path)
                .map_err(|e| format!("{rel_path}: stat failed: {e}"))?;
            if !m.file_type().is_file() {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("{rel_path}: target is no longer a regular file"));
            }
            fs::rename(&tmp_path, &target_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                format!("{rel_path}: atomic replace failed: {e}")
            })?;
        }
        applied_files += 1;
    }

    if applied_files == 0 {
        return Err("patch contained no valid unified diff entries".into());
    }
    Ok(())
}

struct HunkHeader {
    old_start: usize,
    old_count: usize,
    new_count: usize,
}

fn parse_hunk_header(line: &str) -> Result<HunkHeader, String> {
    let rest = line
        .strip_prefix("@@ ")
        .ok_or_else(|| "invalid hunk header".to_string())?;
    let (range_part, _) = rest
        .split_once(" @@")
        .ok_or_else(|| format!("unterminated hunk header {:?}", line))?;
    let mut parts = range_part.split_whitespace();
    let old_tok = parts
        .next()
        .and_then(|s| s.strip_prefix('-'))
        .ok_or_else(|| format!("missing old range in {:?}", line))?;
    let new_tok = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .ok_or_else(|| format!("missing new range in {:?}", line))?;
    let (old_start, old_count) = parse_hunk_range(old_tok)?;
    let (_new_start, new_count) = parse_hunk_range(new_tok)?;
    Ok(HunkHeader {
        old_start,
        old_count,
        new_count,
    })
}

fn parse_hunk_range(tok: &str) -> Result<(usize, usize), String> {
    match tok.split_once(',') {
        Some((s, c)) => {
            let start = s
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk line number {:?}", tok))?;
            let count = c
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk line count {:?}", tok))?;
            Ok((start, count))
        }
        None => {
            let start = tok
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk line number {:?}", tok))?;
            Ok((start, 1))
        }
    }
}

fn strip_diff_header_path(raw: &str) -> &str {
    raw.split('\t').next().unwrap_or(raw).trim()
}

fn clean_patch_path(raw: &str) -> Result<String, String> {
    let stripped = raw
        .strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(raw);
    if !is_safe_rel_path(stripped, MAX_REL_PATH_BYTES) {
        return Err(format!("unsafe path {:?} in unified patch", raw));
    }
    Ok(stripped.to_string())
}

fn is_dot_cargo_path(rel_path: &str) -> bool {
    rel_path
        .split('/')
        .any(|c| c == ".cargo" || c.eq_ignore_ascii_case(".cargo"))
}

fn sanitize_tar_path(raw: &str, is_dir: bool) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_TAR_PATH_LEN {
        return Err(format!("tar path length invalid ({} bytes)", raw.len()));
    }
    if raw.contains('\\') || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("tar path {:?} contains unsafe characters", raw));
    }
    if raw.starts_with('/') {
        return Err(format!("tar absolute path {:?} refused", raw));
    }
    let mut s = raw;
    if let Some(rest) = s.strip_prefix("./") {
        s = rest;
    } else if s == "." {
        s = "";
    }
    if is_dir {
        s = s.trim_end_matches('/');
    } else if s.ends_with('/') {
        return Err(format!("tar non-directory path {:?} ends with `/`", raw));
    }
    if s.is_empty() {
        return if is_dir {
            Ok(String::new())
        } else {
            Err("tar empty file path".into())
        };
    }
    let mut depth = 0usize;
    for comp in s.split('/') {
        depth += 1;
        if depth > MAX_PATH_DEPTH {
            return Err(format!("tar path {:?} exceeds max depth {MAX_PATH_DEPTH}", raw));
        }
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!(
                "tar path {:?} contains disallowed component {:?}",
                raw, comp
            ));
        }
    }
    Ok(s.to_string())
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<(), String> {
    let want = parse_tar_octal(&header[148..156], "checksum")?;
    let mut sum = 0u64;
    for (idx, &b) in header.iter().enumerate() {
        if (148..156).contains(&idx) {
            sum += u64::from(b' ');
        } else {
            sum += u64::from(b);
        }
    }
    if sum != want {
        return Err(format!(
            "tar header checksum mismatch (expected {want:o}, got {sum:o})"
        ));
    }
    Ok(())
}

fn parse_tar_octal(field: &[u8], what: &str) -> Result<u64, String> {
    let mut start = 0usize;
    while start < field.len() && matches!(field[start], b' ' | 0) {
        start += 1;
    }
    let mut end = start;
    while end < field.len() && !matches!(field[end], b' ' | 0) {
        end += 1;
    }
    if start == end {
        return Ok(0);
    }
    let mut val = 0u64;
    for &b in &field[start..end] {
        if !(b'0'..=b'7').contains(&b) {
            return Err(format!("tar {what}: invalid octal byte 0x{b:02x}"));
        }
        val = val
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or_else(|| format!("tar {what}: integer overflow"))?;
    }
    Ok(val)
}

fn extract_cstr(field: &[u8], what: &str) -> Result<String, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end])
        .map(str::to_string)
        .map_err(|_| format!("tar {what}: not valid UTF-8"))
}

fn extract_ustar_path(header: &[u8; 512]) -> Result<String, String> {
    let name = extract_cstr(&header[0..100], "name")?;
    let is_ustar = &header[257..263] == b"ustar\0" || &header[257..263] == b"ustar ";
    if is_ustar {
        let prefix = extract_cstr(&header[345..500], "prefix")?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name)
}

fn parse_pax_records(
    data: &[u8],
    path: &mut Option<String>,
    linkpath: &mut Option<String>,
    size: &mut Option<u64>,
) -> Result<(), String> {
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(sp_rel) = data[pos..].iter().position(|&b| b == b' ') else {
            return Err("malformed PAX record (missing length space)".into());
        };
        let len_str = std::str::from_utf8(&data[pos..pos + sp_rel])
            .map_err(|_| "malformed PAX record length".to_string())?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| format!("invalid PAX record length {:?}", len_str))?;
        if rec_len == 0 || rec_len > data.len() - pos || sp_rel + 1 >= rec_len {
            return Err("PAX record length out of bounds".into());
        }
        let rec = &data[pos + sp_rel + 1..pos + rec_len];
        let body = rec.strip_suffix(b"\n").unwrap_or(rec);
        let body_str =
            std::str::from_utf8(body).map_err(|_| "PAX record is not valid UTF-8".to_string())?;
        if let Some((k, v)) = body_str.split_once('=') {
            match k {
                "path" => {
                    if v.len() > MAX_TAR_PATH_LEN {
                        return Err("PAX path exceeds maximum length".into());
                    }
                    *path = Some(v.to_string());
                }
                "linkpath" => {
                    if v.len() > MAX_TAR_PATH_LEN {
                        return Err("PAX linkpath exceeds maximum length".into());
                    }
                    *linkpath = Some(v.to_string());
                }
                "size" => {
                    let parsed: u64 = v
                        .parse()
                        .map_err(|_| format!("invalid PAX size {:?}", v))?;
                    *size = Some(parsed);
                }
                _ => {}
            }
        }
        pos += rec_len;
    }
    Ok(())
}

fn read_full_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<usize, String> {
    let mut got = 0usize;
    while got < buf.len() {
        let n = r
            .read(&mut buf[got..])
            .map_err(|e| format!("tar read error: {e}"))?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

fn skip_exact<R: Read>(r: &mut R, mut n: u64) -> Result<(), String> {
    let mut sink = [0u8; 4096];
    while n > 0 {
        let want = usize::try_from(n.min(sink.len() as u64)).unwrap_or(sink.len());
        r.read_exact(&mut sink[..want])
            .map_err(|e| format!("tar skip error: {e}"))?;
        n -= want as u64;
    }
    Ok(())
}

/// Ensure every directory component along `rel_dir` inside `root` exists as a
/// real directory (NEVER following a symlink).
pub fn ensure_dir_chain_safe(root: &Path, rel_dir: &str) -> Result<(), String> {
    let mut cur = root.to_path_buf();
    for comp in rel_dir.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(format!("unsafe directory component in {:?}", rel_dir));
        }
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{}: path component exists and is not a real directory",
                    cur.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                create_dir_strict(&cur, 0o755)?;
            }
            Err(e) => return Err(format!("{}: {e}", cur.display())),
        }
    }
    Ok(())
}

/// Resolve a validated relative subdirectory inside `root`, verifying every
/// component is a real directory (not a symlink).
pub fn resolve_safe_subdir(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if !is_safe_rel_path(rel, MAX_REL_PATH_BYTES) {
        return Err(format!("unsafe relative subdirectory {:?}", rel));
    }
    let mut cur = root.to_path_buf();
    for comp in rel.split('/') {
        cur.push(comp);
        let m = fs::symlink_metadata(&cur)
            .map_err(|e| format!("{}: {e}", cur.display()))?;
        if !m.file_type().is_dir() {
            return Err(format!(
                "{}: path component is not a real directory",
                cur.display()
            ));
        }
    }
    Ok(cur)
}

/// Resolve a validated relative regular file inside `root`, verifying every
/// intermediate directory is a real directory and the leaf is a regular file.
pub fn resolve_safe_rel_file(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if !is_safe_rel_path(rel, MAX_REL_PATH_BYTES) {
        return Err(format!("unsafe relative file path {:?}", rel));
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cur = root.to_path_buf();
    for (idx, comp) in parts.iter().enumerate() {
        cur.push(comp);
        let m = fs::symlink_metadata(&cur)
            .map_err(|e| format!("{}: {e}", cur.display()))?;
        if idx + 1 < parts.len() {
            if !m.file_type().is_dir() {
                return Err(format!(
                    "{}: intermediate component is not a real directory",
                    cur.display()
                ));
            }
        } else if !m.file_type().is_file() {
            return Err(format!(
                "{}: target is not a regular file (symlinks refused)",
                cur.display()
            ));
        }
    }
    Ok(cur)
}

pub fn create_dir_strict(path: &Path, mode: u32) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

pub fn write_file_excl_nofollow(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    drop(f);
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tar_header(name: &str, mode: u32, size: u64, typeflag: u8, linkname: &str) -> [u8; 512] {
        let mut h = [0u8; 512];
        let nb = name.as_bytes();
        h[..nb.len()].copy_from_slice(nb);
        let m = format!("{mode:07o}\0");
        h[100..108].copy_from_slice(m.as_bytes());
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        let s = format!("{size:011o}\0");
        h[124..136].copy_from_slice(s.as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].copy_from_slice(b"        ");
        h[156] = typeflag;
        let lb = linkname.as_bytes();
        h[157..157 + lb.len()].copy_from_slice(lb);
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
        let csum = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(csum.as_bytes());
        h
    }

    fn build_tar(entries: &[(&str, u32, u8, &str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, mode, tf, link, data) in entries {
            out.extend_from_slice(&make_tar_header(name, mode, data.len() as u64, tf, link));
            out.extend_from_slice(data);
            let pad = (512 - (data.len() % 512)) % 512;
            out.resize(out.len() + pad, 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    #[test]
    fn tar_extractor_refuses_hostile_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let chained_symlink_tar = build_tar(&[
            ("sub/", 0o755, b'5', "", b""),
            ("sub/l1", 0o777, b'2', "..", b""),
            ("sub/l2", 0o777, b'2', "l1/..", b""),
            ("sub/secret", 0o777, b'2', "l2/etc/passwd", b""),
        ]);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("disallowed component", build_tar(&[("../escape.txt", 0o644, b'0', "", b"x")])),
            ("absolute path", build_tar(&[("/etc/evil", 0o644, b'0', "", b"x")])),
            ("symlinks are refused", build_tar(&[("link", 0o777, b'2', "../../etc/passwd", b"")])),
            ("symlinks are refused", build_tar(&[("sub/in_tree", 0o777, b'2', "..", b"")])),
            ("symlinks are refused", chained_symlink_tar),
            ("hardlinks are refused", build_tar(&[("a", 0o644, b'0', "", b"x"), ("b", 0o644, b'1', "a", b"")])),
            ("setuid", build_tar(&[("suid", 0o4755, b'0', "", b"x")])),
            ("device/FIFO", build_tar(&[("pipe", 0o644, b'6', "", b"")])),
            ("upstream .cargo/", build_tar(&[(".cargo/config.toml", 0o644, b'0', "", b"[build]\n")])),
        ];
        for (idx, (want, tar_bytes)) in cases.iter().enumerate() {
            let dst = tmp.path().join(format!("case-{idx}"));
            fs::create_dir(&dst).unwrap();
            let err = extract_tar_stream(
                &mut tar_bytes.as_slice(),
                &dst,
                FetchLimits::default(),
                true,
            )
            .unwrap_err();
            assert!(err.contains(want), "case {idx}: want {want:?}, got {err:?}");
        }

        // Chained symlinks in a local source directory are also refused unconditionally.
        let src_dir = tmp.path().join("chained_src");
        let dst_dir = tmp.path().join("chained_dst");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::create_dir(&dst_dir).unwrap();
        std::os::unix::fs::symlink("..", src_dir.join("sub/l1")).unwrap();
        std::os::unix::fs::symlink("l1/..", src_dir.join("sub/l2")).unwrap();
        let err = copy_tree_safe(&src_dir, &dst_dir, FetchLimits::default(), true).unwrap_err();
        assert!(err.contains("symlinks are refused"), "{err}");
    }

    #[test]
    fn tar_extractor_enforces_size_and_entry_bombs() {
        let tmp = tempfile::tempdir().unwrap();
        let tar_bytes = build_tar(&[("big.bin", 0o644, b'0', "", &[b'A'; 4096])]);
        let dst = tmp.path().join("bomb");
        fs::create_dir(&dst).unwrap();
        let small = FetchLimits {
            max_unpacked_bytes: 1024,
            ..FetchLimits::default()
        };
        let err = extract_tar_stream(&mut tar_bytes.as_slice(), &dst, small, true).unwrap_err();
        assert!(err.contains("max_unpacked_bytes"), "{err}");
    }

    #[test]
    fn unified_patch_applies_and_refuses_cargo_lock_and_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("src")).unwrap();
        fs::write(tmp.path().join("src/main.rs"), "fn main() {\n    println!(\"old\");\n}\n").unwrap();
        let patch = "\
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@
 fn main() {
-    println!(\"old\");
+    println!(\"patched\");
 }
";
        apply_unified_patch_safe(tmp.path(), patch).unwrap();
        assert!(fs::read_to_string(tmp.path().join("src/main.rs"))
            .unwrap()
            .contains("patched"));

        let evil_lock = "\
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,1 +1,1 @@
-a
+b
";
        assert!(apply_unified_patch_safe(tmp.path(), evil_lock)
            .unwrap_err()
            .contains("protected path"));

        let evil_trav = "\
--- a/../outside.txt
+++ b/../outside.txt
@@ -1,1 +1,1 @@
-a
+b
";
        assert!(apply_unified_patch_safe(tmp.path(), evil_trav)
            .unwrap_err()
            .contains("unsafe path"));
    }
}
