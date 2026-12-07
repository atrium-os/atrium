//! Separate local-wrap P-256 key store (`src/keygen.rs`).
//!
//! Security invariants:
//! - Strictly isolated from `/etc/atrium/` (catalog/platform trust roots) via
//!   lexical + ancestor-canonicalized + case-insensitive prefix refusal.
//! - Creates `key_dir` (`0700`) and `local-wrap.key.pem` atomically (`O_CREAT | O_EXCL | O_NOFOLLOW`, `0600`).
//! - Verifies a P-256 ECDSA sign/verify round-trip via `portcullis_sig::verify_one` before returning.

use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use p256::SecretKey;
use rand_core::OsRng;
use thiserror::Error;

const KEY_FILE_NAME: &str = "local-wrap.key.pem";
const PUB_FILE_NAME: &str = "local-wrap.pub.pem";
const MAX_PEM_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalWrapKeys {
    pub key_dir: PathBuf,
    pub key_path: PathBuf,
    pub pub_path: PathBuf,
    pub private_pem: String,
    pub public_pem: String,
}

#[derive(Debug, Error)]
pub enum KeygenError {
    #[error("refusing key_dir inside protected /etc/atrium trust store: {0}")]
    ProtectedPath(PathBuf),
    #[error("invalid key directory path: {0}")]
    InvalidPath(String),
    #[error("key store security violation: {0}")]
    Security(String),
    #[error("cryptographic key error: {0}")]
    Crypto(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn normalize_lexical(path: &Path) -> Result<PathBuf, KeygenError> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(KeygenError::InvalidPath(
                        "path traverses above root".to_owned(),
                    ));
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

fn canonicalize_deepest_ancestor(abs: &Path) -> Result<PathBuf, KeygenError> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.to_path_buf();
    loop {
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                let mut canon = fs::canonicalize(&cur)?;
                for seg in tail.into_iter().rev() {
                    canon.push(seg);
                }
                return Ok(canon);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                    return Ok(abs.to_path_buf());
                };
                tail.push(name);
                if !cur.pop() {
                    return Ok(abs.to_path_buf());
                }
            }
            Err(e) => return Err(KeygenError::Io(e)),
        }
    }
}

fn is_forbidden_atrium_etc(path: &Path) -> bool {
    let s = path.to_string_lossy().replace('\\', "/");
    let trimmed = s.trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    lower == "/etc/atrium"
        || lower.starts_with("/etc/atrium/")
        || lower == "/private/etc/atrium"
        || lower.starts_with("/private/etc/atrium/")
}

fn reject_protected_key_dir(key_dir: &Path) -> Result<PathBuf, KeygenError> {
    if key_dir.as_os_str().is_empty() {
        return Err(KeygenError::InvalidPath("empty key_dir".to_owned()));
    }
    let raw_bytes = key_dir.as_os_str().as_encoded_bytes();
    if raw_bytes.contains(&0) {
        return Err(KeygenError::InvalidPath("NUL byte in key_dir".to_owned()));
    }

    let abs = if key_dir.is_relative() {
        std::env::current_dir()?.join(key_dir)
    } else {
        key_dir.to_path_buf()
    };
    let lexical = normalize_lexical(&abs)?;
    if is_forbidden_atrium_etc(&lexical) {
        return Err(KeygenError::ProtectedPath(key_dir.to_path_buf()));
    }

    let canon = canonicalize_deepest_ancestor(&lexical)?;
    if is_forbidden_atrium_etc(&canon) {
        return Err(KeygenError::ProtectedPath(key_dir.to_path_buf()));
    }

    Ok(lexical)
}

fn read_regular_nofollow_pem(path: &Path) -> Result<String, KeygenError> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(KeygenError::Security(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    let limit = u64::try_from(MAX_PEM_BYTES + 1).unwrap_or(65_537);
    f.take(limit).read_to_end(&mut buf)?;
    if buf.len() > MAX_PEM_BYTES {
        return Err(KeygenError::Security(format!(
            "{} exceeds {MAX_PEM_BYTES} bytes",
            path.display()
        )));
    }
    String::from_utf8(buf)
        .map_err(|_| KeygenError::Security(format!("{} is not valid UTF-8", path.display())))
}

/// Ensure a machine-local P-256 wrapping keypair exists in `key_dir`,
/// refusing any path inside `/etc/atrium/`.
pub fn ensure_local_wrap_key(key_dir: &Path) -> Result<LocalWrapKeys, KeygenError> {
    let checked_dir = reject_protected_key_dir(key_dir)?;

    match fs::symlink_metadata(&checked_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(KeygenError::Security(format!(
                    "key_dir {} must be a real directory",
                    checked_dir.display()
                )));
            }
            fs::set_permissions(&checked_dir, Permissions::from_mode(0o700))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&checked_dir)?;
            fs::set_permissions(&checked_dir, Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(KeygenError::Io(e)),
    }

    // Re-check canonicalized directory after creation in case of race.
    let canon_dir = fs::canonicalize(&checked_dir)?;
    if is_forbidden_atrium_etc(&canon_dir) {
        return Err(KeygenError::ProtectedPath(checked_dir));
    }

    let key_path = checked_dir.join(KEY_FILE_NAME);
    let pub_path = checked_dir.join(PUB_FILE_NAME);

    if let Ok(meta) = fs::symlink_metadata(&key_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(KeygenError::Security(format!(
                "{} must be a regular file",
                key_path.display()
            )));
        }
    }
    if let Ok(meta) = fs::symlink_metadata(&pub_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(KeygenError::Security(format!(
                "{} must be a regular file",
                pub_path.display()
            )));
        }
    }

    let (private_pem, public_pem) = if key_path.exists() {
        let priv_meta = fs::symlink_metadata(&key_path)?;
        if (priv_meta.permissions().mode() & 0o077) != 0 {
            return Err(KeygenError::Security(format!(
                "{} has overly permissive mode {:o} (expected 0600)",
                key_path.display(),
                priv_meta.permissions().mode() & 0o777
            )));
        }
        let priv_pem = read_regular_nofollow_pem(&key_path)?;
        let derived_pub = portcullis_sig::public_pem(&priv_pem)
            .map_err(|e| KeygenError::Crypto(format!("derive public key: {e:?}")))?;
        if pub_path.exists() {
            let disk_pub = read_regular_nofollow_pem(&pub_path)?;
            let derived_id = portcullis_sig::publisher_id(&derived_pub)
                .map_err(|e| KeygenError::Crypto(format!("publisher_id(derived): {e:?}")))?;
            let disk_id = portcullis_sig::publisher_id(&disk_pub)
                .map_err(|e| KeygenError::Crypto(format!("publisher_id(disk): {e:?}")))?;
            if derived_id != disk_id {
                return Err(KeygenError::Security(
                    "local-wrap.pub.pem does not match local-wrap.key.pem".to_owned(),
                ));
            }
            (priv_pem, disk_pub)
        } else {
            let mut pub_f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o644)
                .open(&pub_path)?;
            use std::io::Write;
            pub_f.write_all(derived_pub.as_bytes())?;
            pub_f.flush()?;
            (priv_pem, derived_pub)
        }
    } else {
        if pub_path.exists() {
            return Err(KeygenError::Security(
                "local-wrap.pub.pem exists without local-wrap.key.pem".to_owned(),
            ));
        }
        let secret = SecretKey::random(&mut OsRng);
        let priv_pem = secret
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|e| KeygenError::Crypto(format!("encode PKCS#8 PEM: {e}")))?
            .to_string();
        let pub_pem = secret
            .public_key()
            .to_public_key_pem(LineEnding::LF)
            .map_err(|e| KeygenError::Crypto(format!("encode SPKI PEM: {e}")))?;

        {
            use std::io::Write;
            let mut key_f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(&key_path)?;
            key_f.write_all(priv_pem.as_bytes())?;
            key_f.flush()?;
        }

        let write_pub_res = (|| -> Result<(), KeygenError> {
            use std::io::Write;
            let mut pub_f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o644)
                .open(&pub_path)?;
            pub_f.write_all(pub_pem.as_bytes())?;
            pub_f.flush()?;
            Ok(())
        })();
        if let Err(e) = write_pub_res {
            let _ = fs::remove_file(&key_path);
            return Err(e);
        }

        (priv_pem, pub_pem)
    };

    // Positive verification: sign + verify_one round-trip.
    let probe = b"peregrinus-local-wrap-key-roundtrip-v1";
    let sig = portcullis_sig::sign(probe, &private_pem)
        .map_err(|e| KeygenError::Crypto(format!("sign probe failed: {e:?}")))?;
    portcullis_sig::verify_one(probe, &sig, &public_pem)
        .map_err(|e| KeygenError::Crypto(format!("verify_one round-trip failed: {e:?}")))?;

    Ok(LocalWrapKeys {
        key_dir: checked_dir,
        key_path,
        pub_path,
        private_pem,
        public_pem,
    })
}
