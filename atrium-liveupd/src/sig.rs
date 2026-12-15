//! Fail-closed `atrium-klp-sig/1` verification, bounded file I/O, token
//! validation, and root-only artifact staging.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use atrium_ksig::{
    verify_klp, verify_kmod, BootKey, SigKind, SignedEnvelope, VerifyError, ENVELOPE_SIZE,
    MAX_BOOT_KEYS, MAX_PAYLOAD_LEN, MAX_SIG_SIZE,
};
use object::{Object, ObjectSection};
use p256::ecdsa::VerifyingKey;
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

/// Maximum size of a `.klp.ko` or `.ko` binary payload (16 MiB).
pub const MAX_ELF_PAYLOAD_BYTES: usize = MAX_PAYLOAD_LEN as usize;
/// Maximum size of a boot-key PEM or `root.toml` file (128 KiB).
pub const MAX_KEY_FILE_BYTES: usize = 128 * 1024;
/// Maximum allowed kmod/service/patch token length.
pub const MAX_TOKEN_LEN: usize = 64;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum SigVerifyError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid identifier token '{0}': {1}")]
    InvalidToken(String, String),
    #[error("bounded read rejected ({0}): {1}")]
    BoundedRead(String, String),
    #[error("invalid boot key material: {0}")]
    InvalidKey(String),
    #[error("ELF parse or NT_GNU_BUILD_ID error: {0}")]
    BuildId(String),
    #[error("signature verification failed: {0:?}")]
    Verify(VerifyError),
    #[error("unsafe staging path '{0}': {1}")]
    UnsafeStagingPath(PathBuf, String),
    #[error("staged payload SHA-256 verification mismatch")]
    StagingHashMismatch,
}

impl From<VerifyError> for SigVerifyError {
    fn from(v: VerifyError) -> Self {
        Self::Verify(v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedArtifactMeta {
    pub kind: SigKind,
    pub patch_epoch: u64,
    pub target_name: String,
    pub target_build_id: Vec<u8>,
    pub payload_sha256: [u8; 32],
    pub key_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenRejection {
    Length,
    FirstChar,
    ParentDir,
    DisallowedChar,
}

fn check_kmod_token(bytes: &[u8]) -> Result<(), TokenRejection> {
    if bytes.is_empty() || bytes.len() > MAX_TOKEN_LEN {
        return Err(TokenRejection::Length);
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(TokenRejection::FirstChar);
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(TokenRejection::DisallowedChar);
    }
    Ok(())
}

fn check_ident_token(bytes: &[u8], max_len: usize) -> Result<(), TokenRejection> {
    if bytes.is_empty() || bytes.len() > max_len {
        return Err(TokenRejection::Length);
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(TokenRejection::FirstChar);
    }
    if bytes.windows(2).any(|w| w == b"..") {
        return Err(TokenRejection::ParentDir);
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(TokenRejection::DisallowedChar);
    }
    Ok(())
}

/// Zero-allocation byte-slice predicate matching [`validate_kmod_token`].
pub fn is_valid_kmod_token_bytes(bytes: &[u8]) -> bool {
    check_kmod_token(bytes).is_ok()
}

/// Zero-allocation byte-slice predicate matching [`validate_ident_token`].
pub fn is_valid_ident_token_bytes(bytes: &[u8], max_len: usize) -> bool {
    check_ident_token(bytes, max_len).is_ok()
}

/// Zero-allocation predicate matching [`validate_kmod_token`].
pub fn is_valid_kmod_token(name: &str) -> bool {
    is_valid_kmod_token_bytes(name.as_bytes())
}

/// Zero-allocation predicate matching [`validate_ident_token`].
pub fn is_valid_ident_token(name: &str, max_len: usize) -> bool {
    is_valid_ident_token_bytes(name.as_bytes(), max_len)
}

/// Validate a kernel module token (`1..=64` ASCII `[a-zA-Z0-9_-]`, must start
/// with ASCII alphanumeric so it can never be parsed as a CLI option).
pub fn validate_kmod_token(name: &str) -> Result<(), SigVerifyError> {
    match check_kmod_token(name.as_bytes()) {
        Ok(()) => Ok(()),
        Err(TokenRejection::Length) => Err(SigVerifyError::InvalidToken(
            name.to_owned(),
            format!("length {} out of range 1..={MAX_TOKEN_LEN}", name.len()),
        )),
        Err(TokenRejection::FirstChar) => Err(SigVerifyError::InvalidToken(
            name.to_owned(),
            "must start with ASCII alphanumeric".into(),
        )),
        Err(TokenRejection::DisallowedChar | TokenRejection::ParentDir) => {
            Err(SigVerifyError::InvalidToken(
                name.to_owned(),
                "disallowed characters (expected [a-zA-Z0-9_-])".into(),
            ))
        }
    }
}

/// Validate an Atrium identifier token (`[a-zA-Z0-9._-]`, starts with
/// alphanumeric, no `..` traversal). Used for service names, patch names, and
/// `target_name`.
pub fn validate_ident_token(name: &str, max_len: usize) -> Result<(), SigVerifyError> {
    match check_ident_token(name.as_bytes(), max_len) {
        Ok(()) => Ok(()),
        Err(TokenRejection::Length) => Err(SigVerifyError::InvalidToken(
            name.to_owned(),
            format!("length {} out of range 1..={max_len}", name.len()),
        )),
        Err(TokenRejection::FirstChar) => Err(SigVerifyError::InvalidToken(
            name.to_owned(),
            "must start with ASCII alphanumeric".into(),
        )),
        Err(TokenRejection::ParentDir) => Err(SigVerifyError::InvalidToken(
            name.to_owned(),
            "must not contain '..'".into(),
        )),
        Err(TokenRejection::DisallowedChar) => Err(SigVerifyError::InvalidToken(
            name.to_owned(),
            "disallowed characters (expected [a-zA-Z0-9._-])".into(),
        )),
    }
}

/// Open and read a regular, non-symlink file strictly bounded to
/// `[min_bytes, max_bytes]`.
pub fn read_file_bounded(
    path: &Path,
    min_bytes: usize,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, SigVerifyError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

    let file = opts.open(path).map_err(|e| {
        SigVerifyError::BoundedRead(
            label.to_owned(),
            format!("open '{}': {e}", path.display()),
        )
    })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(SigVerifyError::BoundedRead(
            label.to_owned(),
            format!("'{}' is not a regular file", path.display()),
        ));
    }
    if meta.len() < min_bytes as u64 || meta.len() > max_bytes as u64 {
        return Err(SigVerifyError::BoundedRead(
            label.to_owned(),
            format!(
                "'{}' size {} out of bounds ({min_bytes}..={max_bytes})",
                path.display(),
                meta.len()
            ),
        ));
    }
    let cap = usize::try_from(meta.len()).unwrap_or(max_bytes).min(max_bytes);
    let mut buf = Vec::with_capacity(cap);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() < min_bytes || buf.len() > max_bytes {
        return Err(SigVerifyError::BoundedRead(
            label.to_owned(),
            format!(
                "'{}' read {} bytes outside ({min_bytes}..={max_bytes})",
                path.display(),
                buf.len()
            ),
        ));
    }
    Ok(buf)
}

/// Compute SHA-256 of `bytes`.
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Derive canonical lowercase-hex `key_id` = `SHA256(SPKI_DER)`.
pub fn derive_spki_key_id(vk: &VerifyingKey) -> Result<String, SigVerifyError> {
    let der = vk
        .to_public_key_der()
        .map_err(|e| SigVerifyError::InvalidKey(format!("SPKI encode failed: {e}")))?;
    Ok(hex::encode(Sha256::digest(der.as_bytes())))
}

/// Parse one or more SPKI PEM public keys (`-----BEGIN PUBLIC KEY-----`) into
/// `atrium_ksig::BootKey`s bound to their canonical SPKI SHA-256 `key_id`.
pub fn parse_spki_pem_keys(pem_text: &str) -> Result<Vec<BootKey>, SigVerifyError> {
    if pem_text.len() > MAX_KEY_FILE_BYTES {
        return Err(SigVerifyError::InvalidKey(
            "PEM key file exceeds size bound".into(),
        ));
    }
    let mut keys = Vec::new();
    let mut rest = pem_text;
    let begin_marker = "-----BEGIN PUBLIC KEY-----";
    let end_marker = "-----END PUBLIC KEY-----";

    while let Some(start) = rest.find(begin_marker) {
        let after_begin = &rest[start..];
        let Some(end_rel) = after_begin.find(end_marker) else {
            return Err(SigVerifyError::InvalidKey(
                "unterminated PEM public key block".into(),
            ));
        };
        let block_end = end_rel + end_marker.len();
        let block = &after_begin[..block_end];
        let vk = VerifyingKey::from_public_key_pem(block)
            .map_err(|e| SigVerifyError::InvalidKey(format!("invalid P-256 SPKI PEM: {e}")))?;
        let key_id = derive_spki_key_id(&vk)?;
        let sec1 = vk.to_encoded_point(false);
        let bk = BootKey::from_sec1(key_id.as_bytes(), sec1.as_bytes())?;
        if !keys.iter().any(|existing: &BootKey| existing.key_id() == bk.key_id()) {
            if keys.len() >= MAX_BOOT_KEYS {
                return Err(SigVerifyError::InvalidKey(format!(
                    "more than {MAX_BOOT_KEYS} boot keys"
                )));
            }
            keys.push(bk);
        }
        rest = &after_begin[block_end..];
    }

    if keys.is_empty() {
        return Err(SigVerifyError::InvalidKey(
            "no P-256 SPKI PUBLIC KEY blocks found".into(),
        ));
    }
    Ok(keys)
}

/// Load `"boot"`-role P-256 public keys from an Opifex `root.toml` document.
/// Keys without the `"boot"` role (such as `"platform"` or `"catalog"`) are
/// unconditionally skipped/refused.
pub fn parse_root_toml_boot_keys(toml_text: &str) -> Result<Vec<BootKey>, SigVerifyError> {
    if toml_text.len() > MAX_KEY_FILE_BYTES {
        return Err(SigVerifyError::InvalidKey(
            "root.toml exceeds size bound".into(),
        ));
    }
    let root = opifex_catalog::Root::parse(toml_text)
        .map_err(|e| SigVerifyError::InvalidKey(format!("invalid root.toml: {e}")))?;
    let mut keys = Vec::new();
    for k in root.boot_keys() {
        if k.roles.as_slice() != ["boot"] {
            continue;
        }
        let parsed = parse_spki_pem_keys(&k.pem)?;
        for bk in parsed {
            if !keys.iter().any(|existing: &BootKey| existing.key_id() == bk.key_id()) {
                if keys.len() >= MAX_BOOT_KEYS {
                    return Err(SigVerifyError::InvalidKey(format!(
                        "more than {MAX_BOOT_KEYS} boot keys"
                    )));
                }
                keys.push(bk);
            }
        }
    }
    if keys.is_empty() {
        return Err(SigVerifyError::InvalidKey(
            "root.toml contains no exclusive 'boot' role keys".into(),
        ));
    }
    Ok(keys)
}

/// Extract `NT_GNU_BUILD_ID` (20-byte SHA-1 or 32-byte SHA-256) from an ELF.
pub fn extract_elf_build_id(elf_bytes: &[u8]) -> Result<Vec<u8>, SigVerifyError> {
    let obj = object::File::parse(elf_bytes)
        .map_err(|e| SigVerifyError::BuildId(format!("ELF parse failed: {e}")))?;
    if let Ok(Some(id)) = obj.build_id() {
        if id.len() == 20 || id.len() == 32 {
            return Ok(id.to_vec());
        }
        return Err(SigVerifyError::BuildId(format!(
            "unsupported NT_GNU_BUILD_ID length {}",
            id.len()
        )));
    }
    for sec in obj.sections() {
        if sec.name() == Ok(".note.gnu.build-id") {
            if let Ok(data) = sec.data() {
                if let Some(id) = parse_gnu_build_id_note(data) {
                    if id.len() == 20 || id.len() == 32 {
                        return Ok(id);
                    }
                }
            }
        }
    }
    Err(SigVerifyError::BuildId(
        "ELF lacks NT_GNU_BUILD_ID".into(),
    ))
}

pub fn parse_gnu_build_id_note_slice(data: &[u8]) -> Option<&[u8]> {
    let mut off = 0usize;
    while off.checked_add(12).is_some_and(|hdr_end| hdr_end <= data.len()) {
        let namesz = u32::from_le_bytes(data.get(off..off + 4)?.try_into().ok()?) as usize;
        let descsz = u32::from_le_bytes(data.get(off + 4..off + 8)?.try_into().ok()?) as usize;
        let ntype = u32::from_le_bytes(data.get(off + 8..off + 12)?.try_into().ok()?);
        off += 12;
        let name_aligned = namesz.checked_add(3)? & !3;
        let desc_aligned = descsz.checked_add(3)? & !3;
        let total = name_aligned.checked_add(desc_aligned)?;
        if off.checked_add(total)? > data.len() {
            return None;
        }
        let desc_off = off.checked_add(name_aligned)?;
        let desc_end = desc_off.checked_add(descsz)?;
        let name = data.get(off..off.checked_add(namesz)?)?;
        let desc = data.get(desc_off..desc_end)?;
        if ntype == 3 && name == b"GNU\0" {
            return Some(desc);
        }
        off = off.checked_add(total)?;
    }
    None
}

fn parse_gnu_build_id_note(data: &[u8]) -> Option<Vec<u8>> {
    parse_gnu_build_id_note_slice(data).map(|desc| desc.to_vec())
}

/// Fail-closed pre-load verification for a candidate kernel module `.ko`
/// (`kind = KMOD (2)`, `patch_epoch >= min_epoch`).
pub fn verify_kmod_candidate(
    kmod_bytes: &[u8],
    sig_bytes: &[u8],
    expected_target_name: &str,
    min_epoch: u64,
    keys: &[BootKey],
) -> Result<VerifiedArtifactMeta, SigVerifyError> {
    validate_ident_token(expected_target_name, MAX_TOKEN_LEN)?;
    if sig_bytes.len() != ENVELOPE_SIZE || sig_bytes.len() > MAX_SIG_SIZE {
        return Err(SigVerifyError::Verify(VerifyError::InvalidLength));
    }
    let build_id = extract_elf_build_id(kmod_bytes)?;
    let env = SignedEnvelope::parse(sig_bytes)?;
    let epoch = verify_kmod(
        kmod_bytes,
        sig_bytes,
        expected_target_name.as_bytes(),
        &build_id,
        min_epoch,
        keys,
    )?;
    let key_id = std::str::from_utf8(env.key_id)
        .map_err(|_| SigVerifyError::Verify(VerifyError::InvalidKeyId))?
        .to_owned();
    Ok(VerifiedArtifactMeta {
        kind: SigKind::Kmod,
        patch_epoch: epoch,
        target_name: expected_target_name.to_owned(),
        target_build_id: build_id,
        payload_sha256: env.payload_sha256,
        key_id,
    })
}

/// Fail-closed host-side verification for a `.klp.ko` live patch
/// (`kind = KLP (1)`, `patch_epoch > min_epoch`).
pub fn verify_klp_candidate(
    elf_bytes: &[u8],
    sig_bytes: &[u8],
    target_build_id: Option<&[u8]>,
    min_epoch: u64,
    keys: &[BootKey],
) -> Result<VerifiedArtifactMeta, SigVerifyError> {
    if sig_bytes.len() != ENVELOPE_SIZE || sig_bytes.len() > MAX_SIG_SIZE {
        return Err(SigVerifyError::Verify(VerifyError::InvalidLength));
    }
    let env = SignedEnvelope::parse(sig_bytes)?;
    let build_id = match target_build_id {
        Some(bid) => bid,
        None => env.target_build_id,
    };
    let epoch = verify_klp(
        elf_bytes,
        sig_bytes,
        env.target_name,
        build_id,
        min_epoch,
        keys,
    )?;
    let target_name = std::str::from_utf8(env.target_name)
        .map_err(|_| SigVerifyError::Verify(VerifyError::InvalidTargetName))?
        .to_owned();
    let key_id = std::str::from_utf8(env.key_id)
        .map_err(|_| SigVerifyError::Verify(VerifyError::InvalidKeyId))?
        .to_owned();
    Ok(VerifiedArtifactMeta {
        kind: SigKind::Klp,
        patch_epoch: epoch,
        target_name,
        target_build_id: env.target_build_id.to_vec(),
        payload_sha256: env.payload_sha256,
        key_id,
    })
}

/// Ensure `dir` exists as a real directory (not a symlink), owned by current
/// euid, with exact `mode` permissions (`0o700` or `0o755`). Checks ownership
/// and non-symlink status *before* and *after* `set_permissions`.
pub fn ensure_owned_dir(dir: &Path, expected_mode: u32) -> Result<(), SigVerifyError> {
    if !dir.is_absolute() {
        return Err(SigVerifyError::UnsafeStagingPath(
            dir.to_path_buf(),
            "directory must be an absolute path".into(),
        ));
    }
    if let Some(parent) = dir.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    #[cfg(unix)]
    // SAFETY: `geteuid()` has no preconditions and always succeeds.
    let euid = unsafe { libc::geteuid() };

    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(SigVerifyError::UnsafeStagingPath(
                    dir.to_path_buf(),
                    "exists and is not a real directory".into(),
                ));
            }
            #[cfg(unix)]
            if meta.uid() != euid {
                return Err(SigVerifyError::UnsafeStagingPath(
                    dir.to_path_buf(),
                    format!("directory owned by uid {}, expected {euid}", meta.uid()),
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(expected_mode).create(dir)?;
            }
            #[cfg(not(unix))]
            fs::create_dir(dir)?;
        }
        Err(e) => return Err(e.into()),
    }

    #[cfg(unix)]
    {
        let pre = fs::symlink_metadata(dir)?;
        if pre.file_type().is_symlink() || !pre.is_dir() || pre.uid() != euid {
            return Err(SigVerifyError::UnsafeStagingPath(
                dir.to_path_buf(),
                "directory failed pre-chmod ownership/symlink check".into(),
            ));
        }
        // Avoid chmod(2) when mode already matches so read-only /boot (0755 root:wheel)
        // passes verification without EROFS while non-matching modes are still corrected.
        if (pre.mode() & 0o7777) != expected_mode {
            fs::set_permissions(dir, fs::Permissions::from_mode(expected_mode))?;
        }
        let post = fs::symlink_metadata(dir)?;
        if post.file_type().is_symlink() || !post.is_dir() || post.uid() != euid {
            return Err(SigVerifyError::UnsafeStagingPath(
                dir.to_path_buf(),
                "directory replaced during setup".into(),
            ));
        }
        if (post.mode() & 0o777) != expected_mode {
            return Err(SigVerifyError::UnsafeStagingPath(
                dir.to_path_buf(),
                format!(
                    "directory mode {:o} is not {:o}",
                    post.mode() & 0o777,
                    expected_mode
                ),
            ));
        }
    }
    Ok(())
}

/// Ensure `dir` exists as a real directory (not a symlink), owned by current
/// euid, with strict `0700` permissions.
pub fn ensure_root_only_dir(dir: &Path) -> Result<(), SigVerifyError> {
    ensure_owned_dir(dir, 0o700)
}

pub fn companion_sig_path(ko_path: &Path) -> PathBuf {
    let mut os = ko_path.as_os_str().to_os_string();
    os.push(".sig");
    PathBuf::from(os)
}

fn stage_single_file(
    file_path: &Path,
    bytes: &[u8],
    expected_sha256: &[u8; 32],
    max_bytes: usize,
    label: &str,
) -> Result<(), SigVerifyError> {
    use std::io::Write;

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

    let mut file: File = opts.open(file_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    drop(file);

    #[cfg(unix)]
    {
        // SAFETY: `geteuid()` has no preconditions and always succeeds.
        let euid = unsafe { libc::geteuid() };
        let meta = fs::symlink_metadata(file_path)?;
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || meta.uid() != euid
            || (meta.mode() & 0o777) != 0o600
        {
            return Err(SigVerifyError::UnsafeStagingPath(
                file_path.to_path_buf(),
                "staged file failed 0600 regular-file ownership invariant".into(),
            ));
        }
    }

    let reread = read_file_bounded(file_path, 1, max_bytes, label)?;
    if &sha256_bytes(&reread) != expected_sha256 {
        return Err(SigVerifyError::StagingHashMismatch);
    }
    Ok(())
}

/// Write verified bytes to `<module>.ko` (`O_EXCL`, `0600`) inside a fresh
/// per-transaction `0700` subdirectory under `staging_root`, optionally co-stage
/// `<module>.ko.sig` (`O_EXCL`, `0600`), sync, then re-read and verify SHA-256
/// before returning the staged `.ko` path.
///
/// Keeping the basename `<module>.ko` preserves FreeBSD `kldstat(2)` /
/// `kldunload(2)` `lf->filename` matching while still guaranteeing an
/// unpredictable, root-only, `O_EXCL` staging location and companion `.ko.sig`
/// visibility when `kern.kld.require_sig=1`.
pub fn stage_verified_kmod(
    staging_root: &Path,
    tx_prefix: &str,
    module_name: &str,
    verified_bytes: &[u8],
    expected_sha256: &[u8; 32],
    sig_bytes: Option<&[u8]>,
) -> Result<PathBuf, SigVerifyError> {
    validate_ident_token(tx_prefix, 32)?;
    validate_kmod_token(module_name)?;
    if verified_bytes.is_empty() || verified_bytes.len() > MAX_ELF_PAYLOAD_BYTES {
        return Err(SigVerifyError::BoundedRead(
            "staged kmod".into(),
            format!(
                "size {} out of bounds (1..={MAX_ELF_PAYLOAD_BYTES})",
                verified_bytes.len()
            ),
        ));
    }
    if let Some(sig) = sig_bytes {
        if sig.is_empty() || sig.len() > MAX_SIG_SIZE {
            return Err(SigVerifyError::BoundedRead(
                "staged kmod signature".into(),
                format!("size {} out of bounds (1..={MAX_SIG_SIZE})", sig.len()),
            ));
        }
    }
    ensure_root_only_dir(staging_root)?;

    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let tx_dir = staging_root.join(format!("{tx_prefix}-{pid}-{seq}-{nanos}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&tx_dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(&tx_dir)?;

    if let Err(e) = ensure_root_only_dir(&tx_dir) {
        let _ = fs::remove_dir(&tx_dir);
        return Err(e);
    }

    let ko_path = tx_dir.join(format!("{module_name}.ko"));
    if let Err(e) = stage_single_file(
        &ko_path,
        verified_bytes,
        expected_sha256,
        MAX_ELF_PAYLOAD_BYTES,
        "staged kmod",
    ) {
        cleanup_staged_tx(&ko_path);
        return Err(e);
    }

    if let Some(sig) = sig_bytes {
        let sig_path = companion_sig_path(&ko_path);
        let sig_sha = sha256_bytes(sig);
        if let Err(e) = stage_single_file(
            &sig_path,
            sig,
            &sig_sha,
            MAX_SIG_SIZE,
            "staged kmod signature",
        ) {
            cleanup_staged_tx(&ko_path);
            return Err(e);
        }
    }

    if let Err(e) = ensure_root_only_dir(staging_root).and_then(|()| ensure_root_only_dir(&tx_dir)) {
        cleanup_staged_tx(&ko_path);
        return Err(e);
    }

    Ok(ko_path)
}

/// Backward-compatible wrapper around [`stage_verified_kmod`] without a
/// companion `.ko.sig` file.
pub fn stage_verified_file(
    staging_root: &Path,
    tx_prefix: &str,
    module_name: &str,
    verified_bytes: &[u8],
    expected_sha256: &[u8; 32],
) -> Result<PathBuf, SigVerifyError> {
    stage_verified_kmod(
        staging_root,
        tx_prefix,
        module_name,
        verified_bytes,
        expected_sha256,
        None,
    )
}

/// Remove a staged `<staging_root>/<tx_dir>/<module>.ko` file, any companion
/// `<module>.ko.sig` file, and the empty per-transaction subdirectory.
pub fn cleanup_staged_tx(staged_ko_path: &Path) {
    let _ = fs::remove_file(staged_ko_path);
    let sig_path = companion_sig_path(staged_ko_path);
    let _ = fs::remove_file(&sig_path);
    if let Some(tx_dir) = staged_ko_path.parent() {
        let _ = fs::remove_dir(tx_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn ensure_owned_dir_handles_exact_repair_and_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = tempfile::tempdir().expect("tempdir");
        let existing = root.path().join("boot_exact");
        fs::create_dir(&existing).expect("mkdir");
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        ensure_owned_dir(&existing, 0o755).expect("0755 dir must pass");

        let repair = root.path().join("boot_repair");
        fs::create_dir(&repair).expect("mkdir");
        fs::set_permissions(&repair, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
        ensure_owned_dir(&repair, 0o755).expect("0775 dir should repair to 0755");
        let mode = fs::symlink_metadata(&repair).expect("meta").mode() & 0o7777;
        assert_eq!(mode, 0o755);

        let link = root.path().join("boot_link");
        symlink(&existing, &link).expect("symlink");
        assert!(matches!(
            ensure_owned_dir(&link, 0o755),
            Err(SigVerifyError::UnsafeStagingPath(_, _))
        ));
    }

    #[test]
    fn gnu_build_id_note_slice_handles_valid_truncated_and_huge_sizes() {
        let mut note = Vec::new();
        note.extend_from_slice(&4u32.to_le_bytes()); // namesz = 4 ("GNU\0")
        note.extend_from_slice(&4u32.to_le_bytes()); // descsz = 4
        note.extend_from_slice(&3u32.to_le_bytes()); // NT_GNU_BUILD_ID = 3
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(
            parse_gnu_build_id_note_slice(&note),
            Some(&[0xde, 0xad, 0xbe, 0xef][..])
        );

        let mut huge = Vec::new();
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        huge.extend_from_slice(&3u32.to_le_bytes());
        huge.extend_from_slice(b"GNU\0abcd");
        assert_eq!(parse_gnu_build_id_note_slice(&huge), None);
        assert_eq!(parse_gnu_build_id_note_slice(&note[..10]), None);
    }

    #[test]
    fn token_validators_agree_and_reject_traversal() {
        assert!(is_valid_kmod_token("virtio_gpu-1"));
        assert!(validate_kmod_token("virtio_gpu-1").is_ok());
        assert!(!is_valid_kmod_token("-bad"));
        assert!(validate_kmod_token("-bad").is_err());

        assert!(is_valid_ident_token("curia.service_1", MAX_TOKEN_LEN));
        assert!(validate_ident_token("curia.service_1", MAX_TOKEN_LEN).is_ok());
        assert!(!is_valid_ident_token("bad..name", MAX_TOKEN_LEN));
        assert!(validate_ident_token("bad..name", MAX_TOKEN_LEN).is_err());
        assert!(!is_valid_ident_token("ok", 0));
    }
}
