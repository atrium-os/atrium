//! KLP patch coordinator (`/dev/klp` ioctl driver) and Opifex `kind = "klp"`
//! receipt integration.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::mem::{align_of, size_of};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use atrium_ksig::{BootKey, SigKind, SignedEnvelope, MAX_SIG_SIZE};
use opifex_catalog::{boot::KlpCatalogEntry, Root};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::sig::{
    ensure_root_only_dir, read_file_bounded, validate_ident_token, verify_klp_candidate,
    SigVerifyError, MAX_ELF_PAYLOAD_BYTES,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub const DEV_KLP_PATH: &str = "/dev/klp";
pub const DEFAULT_RECEIPTS_DIR: &str = "/var/db/atrium/liveupd/receipts";
pub const KLP_PATCH_NAME_MAX: usize = 64;
pub const KLP_TIMEOUT_MIN_MS: u32 = 100;
pub const KLP_TIMEOUT_MAX_MS: u32 = 60_000;
pub const KLP_TIMEOUT_DEFAULT_MS: u32 = 15_000;
pub const MAX_RECEIPT_BYTES: usize = 16 * 1024;
pub const MAX_RECEIPTS_READ: usize = 64;

static RECEIPT_SEQ: AtomicU64 = AtomicU64::new(1);

// ── Frozen `/dev/klp` C ABI (`sys/sys/klp.h`) ───────────────────────────────

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KlpIocApply {
    pub elf_ptr: *const u8,
    pub elf_len: usize,
    pub sig_ptr: *const u8,
    pub sig_len: usize,
    pub timeout_ms: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KlpIocRevert {
    pub name: [u8; KLP_PATCH_NAME_MAX],
    pub timeout_ms: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KlpIocStatus {
    pub min_epoch: u64,
    pub active_epoch: u64,
    pub active_count: u32,
    pub transitions_ok: u32,
    pub transitions_timeout: u32,
    pub require_sig: u32,
    pub verifier_registered: u32,
    pub active_name: [u8; KLP_PATCH_NAME_MAX],
}

impl Default for KlpIocStatus {
    fn default() -> Self {
        // SAFETY: `KlpIocStatus` is a C POD struct; zeroing initializes all
        // integer fields, `active_name`, and the 4-byte trailing padding.
        unsafe { std::mem::zeroed() }
    }
}

pub const KLP_IOC_APPLY: libc::c_ulong = 0x8028_4b01;
pub const KLP_IOC_REVERT: libc::c_ulong = 0x8048_4b02;
pub const KLP_IOC_STATUS: libc::c_ulong = 0x4068_4b03;

const _: () = {
    assert!(size_of::<KlpIocRevert>() == 72);
    assert!(align_of::<KlpIocRevert>() == 4);
    assert!(size_of::<KlpIocStatus>() == 104);
    assert!(align_of::<KlpIocStatus>() == 8);
    #[cfg(target_pointer_width = "64")]
    assert!(size_of::<KlpIocApply>() == 40);
};

pub fn clamp_klp_timeout(ms: u32) -> u32 {
    if ms == 0 {
        KLP_TIMEOUT_DEFAULT_MS
    } else {
        ms.clamp(KLP_TIMEOUT_MIN_MS, KLP_TIMEOUT_MAX_MS)
    }
}

fn copy_cstr_padded<const N: usize>(s: &str) -> Result<[u8; N], KlpError> {
    if s.is_empty() || s.len() >= N {
        return Err(KlpError::InvalidInput(format!(
            "string length {} out of bounds (1..{})",
            s.len(),
            N
        )));
    }
    if s.bytes().any(|b| b == 0) {
        return Err(KlpError::InvalidInput("embedded NUL byte".into()));
    }
    let mut out = [0u8; N];
    out[..s.len()].copy_from_slice(s.as_bytes());
    Ok(out)
}

fn read_cstr(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KlpStatusSnapshot {
    pub min_epoch: u64,
    pub active_epoch: u64,
    pub active_count: u32,
    pub transitions_ok: u32,
    pub transitions_timeout: u32,
    pub require_sig: bool,
    pub verifier_registered: bool,
    pub active_name: String,
}

impl From<KlpIocStatus> for KlpStatusSnapshot {
    fn from(raw: KlpIocStatus) -> Self {
        Self {
            min_epoch: raw.min_epoch,
            active_epoch: raw.active_epoch,
            active_count: raw.active_count,
            transitions_ok: raw.transitions_ok,
            transitions_timeout: raw.transitions_timeout,
            require_sig: raw.require_sig != 0,
            verifier_registered: raw.verifier_registered != 0,
            active_name: read_cstr(&raw.active_name),
        }
    }
}

#[derive(Debug, Error)]
pub enum KlpError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("/dev/klp unavailable: {0}")]
    DeviceUnavailable(String),
    #[error("invalid KLP input: {0}")]
    InvalidInput(String),
    #[error("signature/verification failed: {0}")]
    Signature(#[from] SigVerifyError),
    #[error("kernel KLP ioctl rejected: {0}")]
    KernelRejected(String),
    #[error("Opifex kind='klp' catalog receipt rejected: {0}")]
    CatalogReceipt(String),
}

pub trait KlpBackend {
    fn status(&self) -> Result<KlpStatusSnapshot, KlpError>;
    fn apply(&self, elf: &[u8], sig: &[u8], timeout_ms: u32) -> Result<(), KlpError>;
    fn revert(&self, name: &str, timeout_ms: u32) -> Result<(), KlpError>;
}

/// Real FreeBSD `/dev/klp` ioctl backend.
#[derive(Debug, Default, Clone)]
pub struct DevKlpBackend;

impl DevKlpBackend {
    fn open(write: bool) -> Result<libc::c_int, KlpError> {
        let c_path = CString::new(DEV_KLP_PATH)
            .map_err(|_| KlpError::InvalidInput("NUL in /dev/klp path".into()))?;
        let flags = if write {
            libc::O_RDWR | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_CLOEXEC
        };
        // SAFETY: `c_path` is a valid NUL-terminated string across the syscall.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Err(KlpError::DeviceUnavailable(format!(
                    "{DEV_KLP_PATH} not found"
                ))),
                Some(libc::EPERM) | Some(libc::EACCES) => Err(KlpError::DeviceUnavailable(
                    format!("permission denied opening {DEV_KLP_PATH} (requires PRIV_KLD_LOAD)"),
                )),
                _ => Err(KlpError::DeviceUnavailable(format!(
                    "open {DEV_KLP_PATH}: {err}"
                ))),
            };
        }
        Ok(fd)
    }

    fn format_ioctl_err(op: &str, err: io::Error) -> KlpError {
        let detail = match err.raw_os_error() {
            Some(libc::EACCES) => "signature/epoch/build-id rejected or verifier missing",
            Some(libc::EPERM) => "PRIV_KLD_LOAD denied",
            Some(libc::EBUSY) => "consistency transition timed out (reverted)",
            Some(libc::EINVAL) => "malformed patch ELF, denylisted symbol, or invalid prologue",
            Some(libc::EEXIST) => "patch name already active",
            Some(libc::ENOENT) => "target patch or kernel object not found",
            _ => "",
        };
        if detail.is_empty() {
            KlpError::KernelRejected(format!("{op}: {err}"))
        } else {
            KlpError::KernelRejected(format!("{op}: {detail} ({err})"))
        }
    }
}

impl KlpBackend for DevKlpBackend {
    fn status(&self) -> Result<KlpStatusSnapshot, KlpError> {
        let fd = Self::open(false)?;
        let mut st = KlpIocStatus::default();
        // SAFETY: `fd` is an open descriptor to `/dev/klp` and `st` matches `struct klp_ioc_status`.
        let rc = unsafe { libc::ioctl(fd, KLP_IOC_STATUS, &mut st as *mut KlpIocStatus) };
        let err = io::Error::last_os_error();
        // SAFETY: `fd` is exclusively owned here.
        unsafe { libc::close(fd) };
        if rc < 0 {
            return Err(Self::format_ioctl_err("KLP_IOC_STATUS", err));
        }
        Ok(KlpStatusSnapshot::from(st))
    }

    fn apply(&self, elf: &[u8], sig: &[u8], timeout_ms: u32) -> Result<(), KlpError> {
        if elf.is_empty() || elf.len() > MAX_ELF_PAYLOAD_BYTES {
            return Err(KlpError::InvalidInput("ELF length out of bounds".into()));
        }
        if sig.is_empty() || sig.len() > MAX_SIG_SIZE {
            return Err(KlpError::InvalidInput("signature length out of bounds".into()));
        }
        let req = KlpIocApply {
            elf_ptr: elf.as_ptr(),
            elf_len: elf.len(),
            sig_ptr: sig.as_ptr(),
            sig_len: sig.len(),
            timeout_ms: clamp_klp_timeout(timeout_ms),
            flags: 0,
        };
        let fd = Self::open(true)?;
        // SAFETY: `fd` is `/dev/klp` and `elf`/`sig` slices stay valid throughout `ioctl`.
        let rc = unsafe { libc::ioctl(fd, KLP_IOC_APPLY, &req as *const KlpIocApply) };
        let err = io::Error::last_os_error();
        // SAFETY: `fd` is exclusively owned here.
        unsafe { libc::close(fd) };
        if rc < 0 {
            return Err(Self::format_ioctl_err("KLP_IOC_APPLY", err));
        }
        Ok(())
    }

    fn revert(&self, name: &str, timeout_ms: u32) -> Result<(), KlpError> {
        let name_buf = copy_cstr_padded::<KLP_PATCH_NAME_MAX>(name)?;
        let req = KlpIocRevert {
            name: name_buf,
            timeout_ms: clamp_klp_timeout(timeout_ms),
            flags: 0,
        };
        let fd = Self::open(true)?;
        // SAFETY: `fd` is `/dev/klp` and `req` matches `struct klp_ioc_revert`.
        let rc = unsafe { libc::ioctl(fd, KLP_IOC_REVERT, &req as *const KlpIocRevert) };
        let err = io::Error::last_os_error();
        // SAFETY: `fd` is exclusively owned here.
        unsafe { libc::close(fd) };
        if rc < 0 {
            return Err(Self::format_ioctl_err("KLP_IOC_REVERT", err));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KlpApplyOutcome {
    pub patch_name: String,
    pub target_name: String,
    pub patch_epoch: u64,
    pub key_id: String,
    pub status: KlpStatusSnapshot,
}

/// High-level KLP patch coordinator wrapping `KlpBackend`.
pub struct KlpCoordinator<B: KlpBackend> {
    pub backend: B,
}

impl<B: KlpBackend> KlpCoordinator<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn status(&self) -> Result<KlpStatusSnapshot, KlpError> {
        self.backend.status()
    }

    /// Read bounded `.klp.ko` and `.sig`, enforce envelope `kind = KLP (1)`
    /// (plus optional host P-256 verification if `boot_keys` are supplied),
    /// apply via `/dev/klp`, and return post-apply status.
    pub fn apply_files(
        &self,
        elf_path: &Path,
        sig_path: &Path,
        boot_keys: Option<&[BootKey]>,
        timeout_ms: u32,
    ) -> Result<KlpApplyOutcome, KlpError> {
        let elf = read_file_bounded(elf_path, 1, MAX_ELF_PAYLOAD_BYTES, "klp patch")?;
        let sig = read_file_bounded(sig_path, 1, MAX_SIG_SIZE, "klp signature")?;

        let env = SignedEnvelope::parse(&sig).map_err(SigVerifyError::from)?;
        if env.kind != SigKind::Klp {
            return Err(KlpError::InvalidInput(
                "signature envelope kind must be KLP (1)".into(),
            ));
        }

        let target_name = std::str::from_utf8(env.target_name)
            .map_err(|_| KlpError::InvalidInput("non-UTF8 target_name".into()))?
            .to_owned();
        let key_id = std::str::from_utf8(env.key_id)
            .map_err(|_| KlpError::InvalidInput("non-UTF8 key_id".into()))?
            .to_owned();
        let patch_epoch = env.patch_epoch;

        if let Some(keys) = boot_keys {
            let cur = self.backend.status()?;
            let _ = verify_klp_candidate(&elf, &sig, None, cur.min_epoch, keys)?;
        }

        self.backend.apply(&elf, &sig, clamp_klp_timeout(timeout_ms))?;
        let status = self.backend.status()?;
        let patch_name = if !status.active_name.is_empty() {
            status.active_name.clone()
        } else {
            target_name.clone()
        };

        Ok(KlpApplyOutcome {
            patch_name,
            target_name,
            patch_epoch,
            key_id,
            status,
        })
    }

    pub fn revert(&self, patch_name: &str, timeout_ms: u32) -> Result<KlpStatusSnapshot, KlpError> {
        validate_ident_token(patch_name, KLP_PATCH_NAME_MAX - 1)?;
        self.backend
            .revert(patch_name, clamp_klp_timeout(timeout_ms))?;
        self.backend.status()
    }
}

/// Verified Opifex `kind = "klp"` receipt persisted in a root-only directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KlpReceipt {
    pub schema_version: u32,
    pub id: String,
    pub arch: String,
    pub target_name: String,
    pub target_build_id: String,
    pub patch_epoch: u64,
    pub payload_sha256: String,
    pub payload_size: u64,
    pub signer: String,
    pub key_role: String,
    pub applied_at_unix: u64,
}

/// Verify an Opifex `KlpCatalogEntry` against a trusted `Root` (`"boot"` role
/// exclusively, rejecting `"platform"` and third-party `"publisher"` keys) and
/// persist its receipt in root-only `0700`/`0600` storage.
pub fn verify_and_record_klp_receipt(
    entry: &KlpCatalogEntry,
    root: &Root,
    min_epoch: u64,
    receipts_dir: &Path,
) -> Result<KlpReceipt, KlpError> {
    entry
        .verify_with_root(root, min_epoch)
        .map_err(KlpError::CatalogReceipt)?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let receipt = KlpReceipt {
        schema_version: 1,
        id: entry.id.clone(),
        arch: entry.arch.clone(),
        target_name: entry.target_name.clone(),
        target_build_id: entry.target_build_id.clone(),
        patch_epoch: entry.patch_epoch,
        payload_sha256: entry.payload_sha256.clone(),
        payload_size: entry.payload_size,
        signer: entry.signer.clone(),
        key_role: "boot".to_owned(),
        applied_at_unix: now,
    };

    ensure_root_only_dir(receipts_dir)?;
    validate_ident_token(&receipt.id, 64)?;

    let mut encoded = serde_json::to_string_pretty(&receipt)
        .map_err(|e| KlpError::CatalogReceipt(e.to_string()))?;
    encoded.push('\n');
    if encoded.len() > MAX_RECEIPT_BYTES {
        return Err(KlpError::CatalogReceipt("receipt exceeds 16 KiB".into()));
    }

    let seq = RECEIPT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = receipts_dir.join(format!(".receipt-{}-{seq}.tmp", std::process::id()));
    let final_path = receipts_dir.join(format!("{}-{}.json", receipt.id, receipt.patch_epoch));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

    let mut f = opts.open(&tmp)?;
    f.write_all(encoded.as_bytes())?;
    f.sync_all()?;
    #[cfg(unix)]
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    drop(f);
    fs::rename(&tmp, &final_path)?;

    Ok(receipt)
}

/// Read persisted Opifex `kind = "klp"` receipts with strict count & size bounds.
pub fn list_klp_receipts_bounded(receipts_dir: &Path) -> Result<Vec<KlpReceipt>, KlpError> {
    let entries = match fs::read_dir(receipts_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for item in entries {
        let entry = item?;
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) == Some("json") {
            paths.push(p);
        }
        if paths.len() >= MAX_RECEIPTS_READ {
            break;
        }
    }
    paths.sort();

    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let bytes = read_file_bounded(&p, 2, MAX_RECEIPT_BYTES, "klp receipt")?;
        let r: KlpReceipt = serde_json::from_slice(&bytes)
            .map_err(|e| KlpError::CatalogReceipt(format!("parse '{}': {e}", p.display())))?;
        if r.key_role != "boot" {
            return Err(KlpError::CatalogReceipt(format!(
                "receipt '{}' has non-boot key_role {:?}",
                p.display(),
                r.key_role
            )));
        }
        out.push(r);
    }
    Ok(out)
}
