//! Tier 3 A/B kernel/base slot staging, one-shot `nextboot.conf` trial,
//! health-gated `commit-ab` promotion, and explicit/auto rollback.
//!
//! Design invariants (fail-closed):
//! - Exactly two validated slots: `A` (`/boot/kernel.A`) and `B` (`/boot/kernel.B`).
//! - `boot.manifest` (`atrium-boot-manifest/1`) and `boot.manifest.sig`
//!   (`SignedBootManifest` `<key_id> <base64_der_sig>` or `atrium-klp-sig/1`)
//!   are verified against pinned P-256 `"boot"` keys before touching any slot.
//! - Bundle files are opened via step-by-step `openat(..., O_NOFOLLOW)` so no
//!   symlink component inside `--bundle-dir` can ever be followed; setuid/setgid
//!   bits, non-regular files, `..` traversal, and oversized bundles are refused.
//! - Staging builds the full slot inside an `O_EXCL` `0755` temporary directory
//!   with `0555`/`0444` files, re-verifies SHA-256 after writing, and swaps
//!   atomically into `kernel.<slot>`.
//! - Private A/B state (`/var/db/atrium/liveupd/private/ab-state.json`) stays
//!   root-only `0700`/`0600`; `/boot/nextboot.conf` and
//!   `/boot/loader.conf.d/atrium-ab.conf` are written atomically (`0644`).

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use atrium_ksig::{
    verify_envelope, BootKey, SignedEnvelope, ENVELOPE_MAGIC, ENVELOPE_SIZE,
};
use opifex_catalog::boot::{BootManifest, SignedBootManifest, MAX_SIG_LINE_BYTES};
use opifex_catalog::Root;
use p256::ecdsa::{signature::Verifier, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::kexec::{
    enforce_tier_n_only, exec_kexec_reboot, parse_vm_phys_segs, stage_kexec_kernel_with_options,
    KexecError, KexecOutcome, SecurityTier,
};
use crate::klp_driver::KlpBackend;
use crate::sig::{
    ensure_owned_dir, ensure_root_only_dir, read_file_bounded, sha256_bytes, SigVerifyError,
    MAX_TOKEN_LEN,
};
use crate::status::{
    write_status_snapshot, LiveUpdateStatus, OrchestratorState, StatusError,
    MAX_REBOOT_REASON_LEN,
};
use crate::collect_live_update_status;

#[cfg(unix)]
use std::os::fd::{FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

pub const DEFAULT_BOOT_DIR: &str = "/boot";
pub const DEFAULT_AB_STATE_PATH: &str = "/var/db/atrium/liveupd/private/ab-state.json";
pub const DEFAULT_TPM_DEV_PATH: &str = "/dev/tpm0";
pub const AB_STATE_SCHEMA_VERSION: u32 = 1;
pub const MAX_AB_STATE_BYTES: usize = 16 * 1024;
pub const MAX_BOOT_MANIFEST_BYTES: usize = opifex_catalog::boot::MAX_BOOT_MANIFEST_BYTES;
pub const MAX_BOOT_SIG_BYTES: usize = 4096;
pub const MAX_BOOT_FILE_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_BUNDLE_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_HEALTH_CMD_TIMEOUT_MS: u64 = 30_000;

static AB_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum AbBootError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("signature/path verification failed: {0}")]
    Sig(#[from] SigVerifyError),
    #[error("status update failed: {0}")]
    Status(#[from] StatusError),
    #[error("invalid slot token '{0}' (expected 'A' or 'B')")]
    InvalidSlot(String),
    #[error("invalid TPM tier '{0}' (expected 'T', 'M', or 'N')")]
    InvalidTpmTier(String),
    #[error("boot manifest error: {0}")]
    Manifest(String),
    #[error("boot manifest signature error: {0}")]
    Signature(String),
    #[error("unsafe or invalid bundle path/file: {0}")]
    UnsafeBundle(String),
    #[error("bundle size limit exceeded: {0}")]
    BundleTooLarge(String),
    #[error("bundle SHA-256 verification failed for '{0}'")]
    HashMismatch(String),
    #[error("sysctl '{0}' failed: {1}")]
    Sysctl(String, String),
    #[error("trial slot health check failed: {0}")]
    HealthCheckFailed(String),
    #[error("fallback slot {0} is not eligible for rollback: {1}")]
    RollbackIneligible(Slot, String),
    #[error("kexec refused on TPM-enabled system (cold reboot required): {0}")]
    RefusedTpmRequiresColdReboot(String),
    #[error("kexec failed: {0}")]
    Kexec(#[from] KexecError),
    #[error("invalid A/B state: {0}")]
    InvalidState(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    pub fn parse(s: &str) -> Result<Self, AbBootError> {
        match s {
            "A" => Ok(Self::A),
            "B" => Ok(Self::B),
            _ => Err(AbBootError::InvalidSlot(s.to_owned())),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
        }
    }

    pub fn kernel_dir_name(&self) -> &'static str {
        match self {
            Self::A => "kernel.A",
            Self::B => "kernel.B",
        }
    }

    pub fn other(&self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

impl std::fmt::Display for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TpmTier {
    T,
    M,
    N,
}

impl TpmTier {
    pub fn parse(s: &str) -> Result<Self, AbBootError> {
        match s {
            "T" | "t" => Ok(Self::T),
            "M" | "m" => Ok(Self::M),
            "N" | "n" => Ok(Self::N),
            _ => Err(AbBootError::InvalidTpmTier(s.to_owned())),
        }
    }

    pub fn reboot_mode(&self) -> RebootMode {
        match self {
            Self::T | Self::M => RebootMode::ColdReboot,
            Self::N => RebootMode::KexecOptional,
        }
    }
}

impl From<TpmTier> for SecurityTier {
    fn from(t: TpmTier) -> Self {
        match t {
            TpmTier::T => SecurityTier::TierT,
            TpmTier::M => SecurityTier::TierM,
            TpmTier::N => SecurityTier::TierN,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RebootMode {
    #[default]
    ColdReboot,
    KexecOptional,
}

impl RebootMode {
    pub fn description(&self) -> &'static str {
        match self {
            Self::ColdReboot => "cold reboot required (TPM PCR 4/7/9)",
            Self::KexecOptional => "reboot required (kexec optional on Tier N)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotMetadata {
    pub release: String,
    pub manifest_sha256: String,
    pub pcr9_digest: String,
    pub signer_key_id: String,
    pub kernel_sha256: String,
    pub file_count: usize,
    pub staged_at_unix: u64,
}

impl SlotMetadata {
    fn validate(&self) -> Result<(), AbBootError> {
        if self.release.is_empty()
            || self.release.len() > opifex_catalog::boot::MAX_RELEASE_LEN
            || self.release.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(AbBootError::InvalidState("invalid slot release".into()));
        }
        if !is_lower_hex_64(&self.manifest_sha256)
            || !is_lower_hex_64(&self.pcr9_digest)
            || !is_lower_hex_64(&self.kernel_sha256)
        {
            return Err(AbBootError::InvalidState("invalid slot sha256/pcr9 hex".into()));
        }
        if self.signer_key_id != "baseline" && !is_lower_hex_64(&self.signer_key_id) {
            return Err(AbBootError::InvalidState("invalid slot signer_key_id".into()));
        }
        if self.file_count == 0 || self.file_count > opifex_catalog::boot::MAX_BOOT_FILES {
            return Err(AbBootError::InvalidState("invalid slot file_count".into()));
        }
        Ok(())
    }
}

/// Root-only persistent A/B boot state (`/var/db/atrium/liveupd/private/ab-state.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbBootState {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_slot: Option<Slot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_slot: Option<Slot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failed_slot: Option<Slot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failed_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fallback_from_slot: Option<Slot>,
    #[serde(default)]
    pub rollback_pending: bool,
    #[serde(default)]
    pub reboot_mode: RebootMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reboot_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_a: Option<SlotMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_b: Option<SlotMetadata>,
}

impl Default for AbBootState {
    fn default() -> Self {
        Self {
            schema_version: AB_STATE_SCHEMA_VERSION,
            active_slot: None,
            pending_slot: None,
            last_failed_slot: None,
            last_failed_reason: None,
            last_fallback_from_slot: None,
            rollback_pending: false,
            reboot_mode: RebootMode::ColdReboot,
            last_reboot_mode: None,
            slot_a: None,
            slot_b: None,
        }
    }
}

impl AbBootState {
    pub fn slot_meta(&self, slot: Slot) -> Option<&SlotMetadata> {
        match slot {
            Slot::A => self.slot_a.as_ref(),
            Slot::B => self.slot_b.as_ref(),
        }
    }

    pub fn set_slot_meta(&mut self, slot: Slot, meta: SlotMetadata) {
        match slot {
            Slot::A => self.slot_a = Some(meta),
            Slot::B => self.slot_b = Some(meta),
        }
    }

    pub fn validate(&self) -> Result<(), AbBootError> {
        if self.schema_version != AB_STATE_SCHEMA_VERSION {
            return Err(AbBootError::InvalidState(format!(
                "unsupported schema_version {}",
                self.schema_version
            )));
        }
        if let Some(reason) = &self.last_failed_reason {
            if reason.len() > MAX_REBOOT_REASON_LEN || reason.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(AbBootError::InvalidState(
                    "last_failed_reason exceeds bound or contains control chars".into(),
                ));
            }
        }
        if let Some(mode) = &self.last_reboot_mode {
            if mode != "cold_reboot" && mode != "kexec" {
                return Err(AbBootError::InvalidState(format!(
                    "invalid last_reboot_mode '{mode}'"
                )));
            }
        }
        if let Some(m) = &self.slot_a {
            m.validate()?;
        }
        if let Some(m) = &self.slot_b {
            m.validate()?;
        }
        Ok(())
    }

    pub fn load_bounded(path: &Path) -> Result<Self, AbBootError> {
        match read_file_bounded(path, 2, MAX_AB_STATE_BYTES, "ab-state") {
            Ok(bytes) => {
                let parsed: Self = serde_json::from_slice(&bytes)?;
                parsed.validate()?;
                Ok(parsed)
            }
            Err(SigVerifyError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                Ok(Self::default())
            }
            Err(SigVerifyError::BoundedRead(_, msg))
                if msg.contains("No such file") || msg.contains("NotFound") =>
            {
                Ok(Self::default())
            }
            Err(e) => {
                let text = e.to_string();
                if text.contains("No such file or directory") {
                    Ok(Self::default())
                } else {
                    Err(AbBootError::Sig(e))
                }
            }
        }
    }

    pub fn save_root_only(&self, path: &Path) -> Result<(), AbBootError> {
        self.validate()?;
        let dir = path
            .parent()
            .ok_or_else(|| AbBootError::InvalidState("ab-state path has no parent".into()))?;
        ensure_root_only_dir(dir)?;

        let mut encoded = serde_json::to_string_pretty(self)?;
        encoded.push('\n');
        if encoded.len() > MAX_AB_STATE_BYTES {
            return Err(AbBootError::InvalidState(format!(
                "ab-state exceeds {MAX_AB_STATE_BYTES} bytes"
            )));
        }

        let seq = AB_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".ab-state-{}-{seq}.tmp", std::process::id()));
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
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Public summary returned by `ab-status` / `ab-status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbStatusReport {
    pub schema_version: u32,
    pub booted_kernel: String,
    pub booted_slot: Option<Slot>,
    pub active_slot: Option<Slot>,
    pub pending_slot: Option<Slot>,
    pub last_failed_slot: Option<Slot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failed_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fallback_from_slot: Option<Slot>,
    pub reboot_mode: RebootMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reboot_mode: Option<String>,
    pub nextboot_present: bool,
    pub loader_ab_conf_present: bool,
    pub slot_a_present: bool,
    pub slot_b_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_a: Option<SlotMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_b: Option<SlotMetadata>,
}

/// Outcome of `stage_ab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageAbOutcome {
    pub staged_slot: Slot,
    pub release: String,
    pub signer_key_id: String,
    pub pcr9_digest: String,
    pub reboot_mode: RebootMode,
    pub file_count: usize,
    pub total_bytes: u64,
    pub status: LiveUpdateStatus,
}

/// Outcome of `commit_ab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitAbOutcome {
    Committed {
        slot: Slot,
        release: Option<String>,
    },
    FallbackDetected {
        active_slot: Option<Slot>,
        skipped_pending_slot: Slot,
    },
    NoPending,
}

/// Outcome of `rollback_ab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackAbOutcome {
    pub target_slot: Slot,
    pub previous_slot: Option<Slot>,
    pub cancelled_pending_only: bool,
    pub reboot_required: bool,
}

pub trait HealthChecker {
    fn check_klp_health(&self) -> Result<(), AbBootError>;
}

/// Production FreeBSD health checker probing `kern.klp.enabled == 1` and
/// `kern.klp.verifier_registered == 1` via `sysctlbyname(3)`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SysctlHealthChecker;

impl HealthChecker for SysctlHealthChecker {
    fn check_klp_health(&self) -> Result<(), AbBootError> {
        let enabled = read_sysctl_int("kern.klp.enabled")?;
        if enabled != 1 {
            return Err(AbBootError::HealthCheckFailed(format!(
                "kern.klp.enabled={enabled}, expected 1"
            )));
        }
        let verifier = read_sysctl_int("kern.klp.verifier_registered")?;
        if verifier != 1 {
            return Err(AbBootError::HealthCheckFailed(format!(
                "kern.klp.verifier_registered={verifier}, expected 1"
            )));
        }
        Ok(())
    }
}

pub struct StageAbRequest<'a> {
    pub bundle_dir: &'a Path,
    pub manifest_path: &'a Path,
    pub sig_path: &'a Path,
    pub boot_keys: &'a [BootKey],
    pub root: Option<&'a Root>,
    pub boot_dir: &'a Path,
    pub ab_state_path: &'a Path,
    pub state_path: &'a Path,
    pub snapshot_path: &'a Path,
    pub bootfile_override: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub tpm_tier: TpmTier,
    pub max_bundle_bytes: u64,
}

pub struct CommitAbRequest<'a> {
    pub boot_dir: &'a Path,
    pub ab_state_path: &'a Path,
    pub state_path: &'a Path,
    pub snapshot_path: &'a Path,
    pub bootfile_override: Option<&'a str>,
    pub health_cmd: Option<&'a Path>,
}

pub struct RollbackAbRequest<'a> {
    pub boot_dir: &'a Path,
    pub ab_state_path: &'a Path,
    pub state_path: &'a Path,
    pub snapshot_path: &'a Path,
    pub bootfile_override: Option<&'a str>,
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sanitize_reason(raw: &str) -> String {
    let mut cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    if cleaned.len() > MAX_REBOOT_REASON_LEN {
        cleaned.truncate(MAX_REBOOT_REASON_LEN);
    }
    cleaned
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Strict RFC 4648 standard base64 decoder bounded for DER ECDSA P-256 signatures.
fn decode_base64_bounded(input: &str, max_decoded: usize) -> Result<Vec<u8>, AbBootError> {
    if input.is_empty() || input.len() % 4 != 0 {
        return Err(AbBootError::Signature(
            "base64 signature has invalid length".into(),
        ));
    }
    let max_in = ((max_decoded + 2) / 3) * 4;
    if input.len() > max_in {
        return Err(AbBootError::Signature(
            "base64 signature exceeds size bound".into(),
        ));
    }

    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let chunks = bytes.chunks_exact(4);
    let total_chunks = chunks.len();
    for (idx, chunk) in chunks.enumerate() {
        let is_last = idx + 1 == total_chunks;
        let a = val(chunk[0])
            .ok_or_else(|| AbBootError::Signature("invalid base64 character".into()))?;
        let b = val(chunk[1])
            .ok_or_else(|| AbBootError::Signature("invalid base64 character".into()))?;

        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' || (b & 0x0f) != 0 {
                return Err(AbBootError::Signature("invalid base64 padding".into()));
            }
            out.push((a << 2) | (b >> 4));
        } else {
            let c = val(chunk[2])
                .ok_or_else(|| AbBootError::Signature("invalid base64 character".into()))?;
            if chunk[3] == b'=' {
                if !is_last || (c & 0x03) != 0 {
                    return Err(AbBootError::Signature("invalid base64 padding".into()));
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            } else {
                let d = val(chunk[3])
                    .ok_or_else(|| AbBootError::Signature("invalid base64 character".into()))?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    if out.len() > max_decoded {
        return Err(AbBootError::Signature(
            "decoded signature exceeds bound".into(),
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct VerifiedBootManifest {
    pub manifest: BootManifest,
    pub raw_bytes: Vec<u8>,
    pub manifest_sha256: [u8; 32],
    pub pcr9_digest: [u8; 32],
    pub signer_key_id: String,
}

/// Fail-closed parser & verifier for `atrium-boot-manifest/1` + signature
/// (`SignedBootManifest` `<key_id> <base64_der_sig>` OR `atrium-klp-sig/1`).
pub fn verify_boot_manifest_files(
    manifest_path: &Path,
    sig_path: &Path,
    boot_keys: &[BootKey],
    root: Option<&Root>,
) -> Result<VerifiedBootManifest, AbBootError> {
    if boot_keys.is_empty() && root.is_none() {
        return Err(AbBootError::Signature(
            "no trusted 'boot' keys supplied".into(),
        ));
    }

    let manifest_bytes =
        read_file_bounded(manifest_path, 1, MAX_BOOT_MANIFEST_BYTES, "boot.manifest")?;
    let sig_bytes = read_file_bounded(sig_path, 1, MAX_BOOT_SIG_BYTES, "boot.manifest.sig")?;

    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| AbBootError::Manifest("boot.manifest is not valid UTF-8".into()))?;
    let manifest = BootManifest::parse(manifest_text).map_err(AbBootError::Manifest)?;

    let signer_key_id = if sig_bytes.len() == ENVELOPE_SIZE && sig_bytes.starts_with(ENVELOPE_MAGIC)
    {
        if boot_keys.is_empty() {
            return Err(AbBootError::Signature(
                "atrium-klp-sig/1 boot manifest verification requires parsed boot keys".into(),
            ));
        }
        let env = SignedEnvelope::parse(&sig_bytes).map_err(SigVerifyError::from)?;
        if env.target_name != b"boot.manifest" && env.target_name != b"atrium-boot-manifest" {
            return Err(AbBootError::Signature(
                "atrium-klp-sig/1 target_name must be 'boot.manifest'".into(),
            ));
        }
        verify_envelope(
            &manifest_bytes,
            &sig_bytes,
            env.kind,
            env.target_name,
            env.target_build_id,
            0,
            boot_keys,
        )
        .map_err(SigVerifyError::from)?;
        std::str::from_utf8(env.key_id)
            .map_err(|_| AbBootError::Signature("non-UTF8 envelope key_id".into()))?
            .to_owned()
    } else {
        if sig_bytes.len() > MAX_SIG_LINE_BYTES {
            return Err(AbBootError::Signature(format!(
                "boot.manifest.sig exceeds {MAX_SIG_LINE_BYTES} bytes"
            )));
        }
        let sig_line = std::str::from_utf8(&sig_bytes)
            .map_err(|_| AbBootError::Signature("boot.manifest.sig is not valid UTF-8".into()))?;
        if sig_line.bytes().any(|b| b == 0) {
            return Err(AbBootError::Signature(
                "boot.manifest.sig contains NUL byte".into(),
            ));
        }
        let mut parts = sig_line.split_whitespace();
        let (Some(signer), Some(sig_b64), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(AbBootError::Signature(
                "boot.manifest.sig must be '<key_id> <base64_sig>'".into(),
            ));
        };
        if !is_lower_hex_64(signer) {
            return Err(AbBootError::Signature(
                "signer key_id must be 64 lowercase hex chars".into(),
            ));
        }

        if let Some(r) = root {
            let signed = SignedBootManifest::parse_and_verify(manifest_text, sig_line, r)
                .map_err(AbBootError::Signature)?;
            let key = r
                .key(&signed.signer)
                .ok_or_else(|| AbBootError::Signature("signer missing from root.toml".into()))?;
            if key.roles.as_slice() != ["boot"] {
                return Err(AbBootError::Signature(
                    "signer key must carry exclusively the 'boot' role".into(),
                ));
            }
            signed.signer
        } else {
            let bk = boot_keys
                .iter()
                .find(|k| k.key_id() == signer.as_bytes())
                .ok_or_else(|| {
                    AbBootError::Signature(format!("unknown boot signer key_id '{signer}'"))
                })?;
            let der = decode_base64_bounded(sig_b64, 128)?;
            let sig = Signature::from_der(&der)
                .map_err(|_| AbBootError::Signature("malformed DER ECDSA signature".into()))?;
            bk.verifying_key()
                .verify(manifest_text.as_bytes(), &sig)
                .map_err(|_| AbBootError::Signature("bad boot manifest ECDSA signature".into()))?;
            signer.to_owned()
        }
    };

    Ok(VerifiedBootManifest {
        pcr9_digest: manifest.pcr9_digest(),
        manifest,
        manifest_sha256: sha256_bytes(&manifest_bytes),
        raw_bytes: manifest_bytes,
        signer_key_id,
    })
}

#[cfg(target_os = "macos")]
const SYSCTL_NULL_NEWP: *mut libc::c_void = std::ptr::null_mut();
#[cfg(not(target_os = "macos"))]
const SYSCTL_NULL_NEWP: *const libc::c_void = std::ptr::null();

/// Read a string sysctl (e.g. `kern.bootfile`) safely without spawning a shell.
pub fn read_sysctl_string(name: &str) -> Result<String, AbBootError> {
    let c_name = CString::new(name)
        .map_err(|_| AbBootError::Sysctl(name.to_owned(), "NUL byte in name".into()))?;
    let mut len: libc::size_t = 0;
    // SAFETY: `c_name` is NUL-terminated and `len` is initialized; querying size with NULL `oldp`.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            SYSCTL_NULL_NEWP,
            0,
        )
    };
    if rc != 0 {
        return Err(AbBootError::Sysctl(
            name.to_owned(),
            io::Error::last_os_error().to_string(),
        ));
    }
    if len == 0 || len > 4096 {
        return Err(AbBootError::Sysctl(
            name.to_owned(),
            format!("unexpected length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has exact `len` writable bytes matching the queried `sysctlbyname` size.
    let rc2 = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            SYSCTL_NULL_NEWP,
            0,
        )
    };
    if rc2 != 0 {
        return Err(AbBootError::Sysctl(
            name.to_owned(),
            io::Error::last_os_error().to_string(),
        ));
    }
    buf.truncate(len);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf)
        .map_err(|_| AbBootError::Sysctl(name.to_owned(), "non-UTF8 sysctl string".into()))
}

/// Read an integer sysctl (e.g. `kern.klp.enabled`) safely.
pub fn read_sysctl_int(name: &str) -> Result<i32, AbBootError> {
    let c_name = CString::new(name)
        .map_err(|_| AbBootError::Sysctl(name.to_owned(), "NUL byte in name".into()))?;
    let mut val: libc::c_int = 0;
    let mut len: libc::size_t = std::mem::size_of::<libc::c_int>();
    // SAFETY: `c_name` is NUL-terminated and `val` has `len` writable bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            (&mut val as *mut libc::c_int).cast(),
            &mut len,
            SYSCTL_NULL_NEWP,
            0,
        )
    };
    if rc != 0 {
        return Err(AbBootError::Sysctl(
            name.to_owned(),
            io::Error::last_os_error().to_string(),
        ));
    }
    if len != std::mem::size_of::<libc::c_int>() {
        return Err(AbBootError::Sysctl(
            name.to_owned(),
            format!("unexpected integer size {len}"),
        ));
    }
    Ok(val)
}

fn resolve_bootfile(bootfile_override: Option<&str>) -> Result<String, AbBootError> {
    let raw = match bootfile_override {
        Some(s) => s.to_owned(),
        None => read_sysctl_string("kern.bootfile")?,
    };
    if raw.is_empty() || raw.len() > 1024 || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(AbBootError::InvalidState("invalid kern.bootfile value".into()));
    }
    Ok(raw)
}

/// Determine which A/B slot (`A` or `B`) owns `bootfile` (e.g. `/boot/kernel.A/kernel`).
pub fn detect_slot_from_bootfile(
    bootfile: &str,
    boot_dir: &Path,
) -> Result<Option<Slot>, AbBootError> {
    let p = Path::new(bootfile);
    for comp in p.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(AbBootError::InvalidState(
                "bootfile contains '..' traversal".into(),
            ));
        }
    }
    if let Ok(rel) = p.strip_prefix(boot_dir) {
        let mut comps = rel.components();
        if let Some(Component::Normal(first)) = comps.next() {
            if first == "kernel.A" && comps.next().is_some() {
                return Ok(Some(Slot::A));
            }
            if first == "kernel.B" && comps.next().is_some() {
                return Ok(Some(Slot::B));
            }
            return Ok(None);
        }
    }
    // Also match canonical `/boot/kernel.A/...` or `/boot/kernel.B/...` when `--boot-dir` differs.
    if let Ok(rel) = p.strip_prefix("/boot") {
        let mut comps = rel.components();
        if let Some(Component::Normal(first)) = comps.next() {
            if first == "kernel.A" && comps.next().is_some() {
                return Ok(Some(Slot::A));
            }
            if first == "kernel.B" && comps.next().is_some() {
                return Ok(Some(Slot::B));
            }
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BundleLayout {
    WithBootPrefix,
    WithKernelDirPrefix,
    SlotRoot,
}

fn validate_rel_segments(rel: &str) -> Result<Vec<&str>, AbBootError> {
    if rel.is_empty() || rel.starts_with('/') || rel.ends_with('/') || rel.contains("//") {
        return Err(AbBootError::UnsafeBundle(format!(
            "invalid relative path '{rel}'"
        )));
    }
    let mut out = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.len() > MAX_TOKEN_LEN * 2
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(AbBootError::UnsafeBundle(format!(
                "disallowed path segment '{seg}' in '{rel}'"
            )));
        }
        out.push(seg);
    }
    Ok(out)
}

#[cfg(unix)]
fn open_dir_nofollow(dir: &Path) -> Result<OwnedFd, AbBootError> {
    let meta = fs::symlink_metadata(dir).map_err(|e| {
        AbBootError::UnsafeBundle(format!("stat '{}': {e}", dir.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(AbBootError::UnsafeBundle(format!(
            "'{}' is not a real directory",
            dir.display()
        )));
    }
    let c_path = CString::new(dir.as_os_str().as_encoded_bytes()).map_err(|_| {
        AbBootError::UnsafeBundle("NUL byte in bundle_dir path".into())
    })?;
    // SAFETY: `c_path` is NUL-terminated; `O_NOFOLLOW | O_DIRECTORY` refuses symlink at leaf.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(AbBootError::UnsafeBundle(format!(
            "open dir '{}': {}",
            dir.display(),
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `fd` is a newly opened descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn open_bundle_file_nofollow(base_dir: &Path, segments: &[&str]) -> Result<File, AbBootError> {
    if segments.is_empty() {
        return Err(AbBootError::UnsafeBundle("empty relative segment list".into()));
    }
    let mut cur_dir = open_dir_nofollow(base_dir)?;
    for &seg in &segments[..segments.len() - 1] {
        let c_seg = CString::new(seg)
            .map_err(|_| AbBootError::UnsafeBundle("NUL byte in path segment".into()))?;
        // SAFETY: `cur_dir` is an open directory fd, `c_seg` is NUL-terminated, `O_NOFOLLOW` refuses symlinks.
        let next_fd = unsafe {
            libc::openat(
                cur_dir.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let err = io::Error::last_os_error();
            return Err(if err.raw_os_error() == Some(libc::ELOOP) {
                AbBootError::UnsafeBundle(format!(
                    "refusing symlink directory '{seg}' inside bundle"
                ))
            } else {
                AbBootError::UnsafeBundle(format!("open bundle dir '{seg}': {err}"))
            });
        }
        // SAFETY: `next_fd` is newly opened and exclusively owned.
        cur_dir = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    let last = segments[segments.len() - 1];
    let c_last = CString::new(last)
        .map_err(|_| AbBootError::UnsafeBundle("NUL byte in file segment".into()))?;
    // SAFETY: `cur_dir` is an open directory fd, `c_last` is NUL-terminated, `O_NOFOLLOW` refuses symlinks.
    let file_fd = unsafe {
        libc::openat(
            cur_dir.as_raw_fd(),
            c_last.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        let err = io::Error::last_os_error();
        return Err(if err.raw_os_error() == Some(libc::ELOOP) {
            AbBootError::UnsafeBundle(format!("refusing symlink file '{last}' inside bundle"))
        } else {
            AbBootError::UnsafeBundle(format!("open bundle file '{last}': {err}"))
        });
    }
    // SAFETY: `file_fd` is newly opened and exclusively owned; `File` takes ownership.
    Ok(unsafe { File::from_raw_fd(file_fd) })
}

fn determine_kernel_prefix_and_layout(
    manifest: &BootManifest,
    bundle_dir: &Path,
) -> Result<(String, BundleLayout), AbBootError> {
    let mut prefixes: Vec<String> = manifest
        .files
        .iter()
        .filter(|f| f.path.ends_with("/kernel"))
        .filter_map(|f| {
            let under_boot = f.path.strip_prefix("/boot/")?;
            let dir_part = under_boot.strip_suffix("/kernel")?;
            Some(format!("{dir_part}/"))
        })
        .collect();
    prefixes.dedup();
    if prefixes.len() != 1 {
        return Err(AbBootError::Manifest(
            "boot manifest must name exactly one kernel directory under /boot/".into(),
        ));
    }
    let kernel_prefix = prefixes.remove(0);
    let full_prefix = format!("/boot/{kernel_prefix}");

    for f in &manifest.files {
        if !f.path.starts_with(&full_prefix) {
            return Err(AbBootError::Manifest(format!(
                "manifest path '{}' escapes kernel slot prefix '{}'",
                f.path, full_prefix
            )));
        }
        let rel = &f.path[full_prefix.len()..];
        let _ = validate_rel_segments(rel)?;
    }

    // Probe the primary kernel file to pick one deterministic bundle layout.
    let kernel_under_boot = format!("{kernel_prefix}kernel");
    let mut with_boot_segs = vec!["boot"];
    let ub_segs = validate_rel_segments(&kernel_under_boot)?;
    with_boot_segs.extend(ub_segs.iter().copied());
    if open_bundle_file_nofollow(bundle_dir, &with_boot_segs).is_ok() {
        return Ok((kernel_prefix, BundleLayout::WithBootPrefix));
    }
    if open_bundle_file_nofollow(bundle_dir, &ub_segs).is_ok() {
        return Ok((kernel_prefix, BundleLayout::WithKernelDirPrefix));
    }
    if open_bundle_file_nofollow(bundle_dir, &["kernel"]).is_ok() {
        return Ok((kernel_prefix, BundleLayout::SlotRoot));
    }

    // If the kernel file exists as a symlink, ensure we emit an explicit symlink error.
    for candidate in [
        bundle_dir.join("boot").join(&kernel_under_boot),
        bundle_dir.join(&kernel_under_boot),
        bundle_dir.join("kernel"),
    ] {
        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            if meta.file_type().is_symlink() {
                return Err(AbBootError::UnsafeBundle(format!(
                    "refusing symlink '{}'",
                    candidate.display()
                )));
            }
        }
    }

    Err(AbBootError::UnsafeBundle(format!(
        "kernel file for '/boot/{kernel_under_boot}' not found in bundle '{}'",
        bundle_dir.display()
    )))
}

fn bundle_segments_for<'a>(
    layout: BundleLayout,
    under_boot_segs: &'a [&'a str],
    slot_rel_segs: &'a [&'a str],
) -> Vec<&'a str> {
    match layout {
        BundleLayout::WithBootPrefix => {
            let mut v = Vec::with_capacity(1 + under_boot_segs.len());
            v.push("boot");
            v.extend_from_slice(under_boot_segs);
            v
        }
        BundleLayout::WithKernelDirPrefix => under_boot_segs.to_vec(),
        BundleLayout::SlotRoot => slot_rel_segs.to_vec(),
    }
}

fn verify_and_copy_to_staged_file(
    mut src: File,
    manifest_path: &str,
    expected_sha256: &[u8; 32],
    staging_root: &Path,
    slot_rel_segs: &[&str],
    remaining_budget: u64,
) -> Result<u64, AbBootError> {
    let src_meta = src.metadata()?;
    if !src_meta.is_file() {
        return Err(AbBootError::UnsafeBundle(format!(
            "'{manifest_path}' is not a regular file"
        )));
    }
    #[cfg(unix)]
    {
        let mode = src_meta.mode();
        if (mode & 0o6000) != 0 {
            return Err(AbBootError::UnsafeBundle(format!(
                "refusing setuid/setgid bits ({mode:#o}) on '{manifest_path}'"
            )));
        }
    }
    let declared_len = src_meta.len();
    if declared_len == 0 || declared_len > MAX_BOOT_FILE_BYTES {
        return Err(AbBootError::BundleTooLarge(format!(
            "'{manifest_path}' size {declared_len} out of bounds (1..={MAX_BOOT_FILE_BYTES})"
        )));
    }
    if declared_len > remaining_budget {
        return Err(AbBootError::BundleTooLarge(format!(
            "bundle exceeds maximum allowed size while staging '{manifest_path}'"
        )));
    }

    // Build parent directories inside `staging_root` safely (`0755`).
    let mut cur = staging_root.to_path_buf();
    for &seg in &slot_rel_segs[..slot_rel_segs.len() - 1] {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(m) => {
                if m.file_type().is_symlink() || !m.is_dir() {
                    return Err(AbBootError::UnsafeBundle(format!(
                        "staging subdir '{}' is not a real directory",
                        cur.display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                #[cfg(unix)]
                fs::DirBuilder::new().mode(0o755).create(&cur)?;
                #[cfg(not(unix))]
                fs::create_dir(&cur)?;
                #[cfg(unix)]
                fs::set_permissions(&cur, fs::Permissions::from_mode(0o755))?;
            }
            Err(e) => return Err(e.into()),
        }
    }

    let file_name = slot_rel_segs[slot_rel_segs.len() - 1];
    let dest_path = cur.join(file_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

    let mut dest = opts.open(&dest_path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written = 0u64;

    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > MAX_BOOT_FILE_BYTES || written > remaining_budget {
            return Err(AbBootError::BundleTooLarge(format!(
                "bundle read exceeded size bound on '{manifest_path}'"
            )));
        }
        hasher.update(&buf[..n]);
        dest.write_all(&buf[..n])?;
    }

    if written == 0 {
        return Err(AbBootError::UnsafeBundle(format!(
            "'{manifest_path}' was empty"
        )));
    }

    let actual_sha: [u8; 32] = hasher.finalize().into();
    if &actual_sha != expected_sha256 {
        return Err(AbBootError::HashMismatch(manifest_path.to_owned()));
    }

    dest.sync_all()?;
    #[cfg(unix)]
    let final_mode: u32 = {
        let is_exec = file_name == "kernel"
            || file_name.ends_with(".ko")
            || (src_meta.mode() & 0o111) != 0;
        let mode = if is_exec { 0o555 } else { 0o444 };
        dest.set_permissions(fs::Permissions::from_mode(mode))?;
        mode
    };
    drop(dest);

    #[cfg(unix)]
    {
        let meta = fs::symlink_metadata(&dest_path)?;
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || (meta.mode() & 0o7777) != final_mode
        {
            return Err(AbBootError::UnsafeBundle(format!(
                "staged file '{}' failed mode/regularity invariant",
                dest_path.display()
            )));
        }
    }

    // Re-read bounded from the staged file (`O_NOFOLLOW`) and re-verify SHA-256.
    let mut check_opts = OpenOptions::new();
    check_opts.read(true);
    #[cfg(unix)]
    check_opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut reread = check_opts.open(&dest_path)?;
    let mut rehasher = Sha256::new();
    let mut reread_total = 0u64;
    loop {
        let n = reread.read(&mut buf)?;
        if n == 0 {
            break;
        }
        reread_total = reread_total.saturating_add(n as u64);
        if reread_total > MAX_BOOT_FILE_BYTES {
            return Err(AbBootError::BundleTooLarge(format!(
                "staged '{manifest_path}' exceeded bound on re-read"
            )));
        }
        rehasher.update(&buf[..n]);
    }
    let reread_sha: [u8; 32] = rehasher.finalize().into();
    if &reread_sha != expected_sha256 {
        return Err(AbBootError::HashMismatch(manifest_path.to_owned()));
    }

    Ok(written)
}

fn write_atomic_boot_file(
    path: &Path,
    dir_mode: u32,
    file_mode: u32,
    contents: &str,
) -> Result<(), AbBootError> {
    let dir = path
        .parent()
        .ok_or_else(|| AbBootError::InvalidState("boot config path has no parent".into()))?;
    ensure_owned_dir(dir, dir_mode)?;

    let seq = AB_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| AbBootError::InvalidState("invalid boot config filename".into()))?;
    let tmp = dir.join(format!(".{name}.{}-{seq}.tmp", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(file_mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

    let mut f = opts.open(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    #[cfg(unix)]
    f.set_permissions(fs::Permissions::from_mode(file_mode))?;
    drop(f);
    fs::rename(&tmp, path)?;

    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn remove_boot_file_if_present(path: &Path) -> Result<(), AbBootError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                return Err(AbBootError::InvalidState(format!(
                    "expected file at '{}', found directory",
                    path.display()
                )));
            }
            fs::remove_file(path)?;
            if let Some(dir) = path.parent() {
                if let Ok(d) = File::open(dir) {
                    let _ = d.sync_all();
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn write_nextboot_conf(boot_dir: &Path, slot: Slot) -> Result<(), AbBootError> {
    // Built strictly from validated `Slot` token (`A` or `B`).
    let content = format!("nextboot_enable=\"YES\"\nkernel=\"{}\"\n", slot.kernel_dir_name());
    write_atomic_boot_file(&boot_dir.join("nextboot.conf"), 0o755, 0o644, &content)
}

fn write_loader_ab_conf(boot_dir: &Path, slot: Slot) -> Result<(), AbBootError> {
    // Built strictly from validated `Slot` token (`A` or `B`).
    let content = format!("kernel=\"{}\"\n", slot.kernel_dir_name());
    let path = boot_dir.join("loader.conf.d").join("atrium-ab.conf");
    write_atomic_boot_file(&path, 0o755, 0o644, &content)
}

fn swap_staged_slot_into_place(
    boot_dir: &Path,
    staging_dir: &Path,
    target_slot: Slot,
) -> Result<(), AbBootError> {
    let target_dir = boot_dir.join(target_slot.kernel_dir_name());
    let seq = AB_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup_dir = boot_dir.join(format!(
        ".{}.old-{}-{seq}",
        target_slot.kernel_dir_name(),
        std::process::id()
    ));

    let had_existing = match fs::symlink_metadata(&target_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(AbBootError::UnsafeBundle(format!(
                    "target slot '{}' exists and is not a real directory",
                    target_dir.display()
                )));
            }
            fs::rename(&target_dir, &backup_dir)?;
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };

    if let Err(e) = fs::rename(staging_dir, &target_dir) {
        if had_existing {
            let _ = fs::rename(&backup_dir, &target_dir);
        }
        return Err(e.into());
    }

    if had_existing {
        let _ = fs::remove_dir_all(&backup_dir);
    }
    if let Ok(d) = File::open(boot_dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn hash_file_streaming(path: &Path) -> Result<[u8; 32], AbBootError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut f = opts.open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(AbBootError::UnsafeBundle(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    if (meta.mode() & 0o6000) != 0 {
        return Err(AbBootError::UnsafeBundle(format!(
            "'{}' has setuid/setgid bits",
            path.display()
        )));
    }
    if meta.len() == 0 || meta.len() > MAX_BOOT_FILE_BYTES {
        return Err(AbBootError::BundleTooLarge(format!(
            "'{}' size out of bounds",
            path.display()
        )));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_BOOT_FILE_BYTES {
            return Err(AbBootError::BundleTooLarge(format!(
                "'{}' exceeded bound while hashing",
                path.display()
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn slot_has_verified_kernel(boot_dir: &Path, slot: Slot, meta: Option<&SlotMetadata>) -> Result<(), AbBootError> {
    let kpath = boot_dir.join(slot.kernel_dir_name()).join("kernel");
    let kdir = boot_dir.join(slot.kernel_dir_name());
    let dir_meta = fs::symlink_metadata(&kdir).map_err(|e| {
        AbBootError::RollbackIneligible(slot, format!("slot dir missing: {e}"))
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(AbBootError::RollbackIneligible(
            slot,
            "slot directory is not a real directory".into(),
        ));
    }

    let expected_meta = meta.ok_or_else(|| {
        AbBootError::RollbackIneligible(
            slot,
            "no verified slot metadata recorded in ab-state.json".into(),
        )
    })?;
    let actual_sha = hash_file_streaming(&kpath).map_err(|e| {
        AbBootError::RollbackIneligible(slot, format!("kernel file invalid: {e}"))
    })?;
    let actual_hex = hex::encode(actual_sha);
    if actual_hex != expected_meta.kernel_sha256 {
        return Err(AbBootError::RollbackIneligible(
            slot,
            "kernel SHA-256 on disk does not match recorded verified metadata".into(),
        ));
    }
    Ok(())
}

fn choose_inactive_slot(
    boot_dir: &Path,
    booted_slot: Option<Slot>,
    ab_state: &AbBootState,
) -> Slot {
    if let Some(s) = booted_slot.or(ab_state.active_slot) {
        return s.other();
    }
    let a_exists = boot_dir.join(Slot::A.kernel_dir_name()).join("kernel").is_file();
    let b_exists = boot_dir.join(Slot::B.kernel_dir_name()).join("kernel").is_file();
    if a_exists && !b_exists {
        Slot::B
    } else {
        Slot::A
    }
}

fn maybe_record_baseline_slot(
    boot_dir: &Path,
    slot: Slot,
    ab_state: &mut AbBootState,
) {
    if ab_state.slot_meta(slot).is_some() {
        return;
    }
    let kpath = boot_dir.join(slot.kernel_dir_name()).join("kernel");
    if let Ok(sha) = hash_file_streaming(&kpath) {
        let hex_sha = hex::encode(sha);
        ab_state.set_slot_meta(
            slot,
            SlotMetadata {
                release: "baseline".to_owned(),
                manifest_sha256: hex_sha.clone(),
                pcr9_digest: hex_sha.clone(),
                signer_key_id: "baseline".to_owned(),
                kernel_sha256: hex_sha,
                file_count: 1,
                staged_at_unix: now_unix_secs(),
            },
        );
    }
}

/// Stage a signed OS/kernel bundle into the inactive A/B slot (`kernel.A` or `kernel.B`),
/// write `/boot/nextboot.conf` atomically, update `ab-state.json` (`0700`/`0600`), and
/// mark `reboot_required = true` in `status.json`.
pub fn stage_ab<B: KlpBackend>(
    req: &StageAbRequest<'_>,
    klp_backend: &B,
) -> Result<StageAbOutcome, AbBootError> {
    let verified =
        verify_boot_manifest_files(req.manifest_path, req.sig_path, req.boot_keys, req.root)?;
    let (kernel_prefix, layout) =
        determine_kernel_prefix_and_layout(&verified.manifest, req.bundle_dir)?;

    ensure_owned_dir(req.boot_dir, 0o755)?;
    let mut ab_state = AbBootState::load_bounded(req.ab_state_path)?;
    let mut orch_state = OrchestratorState::load_bounded(req.state_path)?;

    let bootfile = resolve_bootfile(req.bootfile_override)?;
    let booted_slot = detect_slot_from_bootfile(&bootfile, req.boot_dir)?;
    if let (Some(active), Some(booted)) = (ab_state.active_slot, booted_slot) {
        if booted != active {
            return Err(AbBootError::InvalidState(format!(
                "cannot stage A/B update while running uncommitted or failed slot {booted} (active fallback is {active}); commit or reboot to {active} first"
            )));
        }
    }
    if let Some(bs) = booted_slot {
        maybe_record_baseline_slot(req.boot_dir, bs, &mut ab_state);
    }
    if let Some(act) = ab_state.active_slot {
        maybe_record_baseline_slot(req.boot_dir, act, &mut ab_state);
    }

    let target_slot = choose_inactive_slot(req.boot_dir, booted_slot, &ab_state);
    if Some(target_slot) == booted_slot {
        return Err(AbBootError::InvalidState(format!(
            "refusing to stage into currently booted slot {target_slot}"
        )));
    }

    let seq = AB_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = req.boot_dir.join(format!(
        ".{}.stage-{}-{seq}",
        target_slot.kernel_dir_name(),
        std::process::id()
    ));
    #[cfg(unix)]
    fs::DirBuilder::new().mode(0o755).create(&staging_dir)?;
    #[cfg(not(unix))]
    fs::create_dir(&staging_dir)?;

    let stage_result = (|| -> Result<(u64, String), AbBootError> {
        ensure_owned_dir(&staging_dir, 0o755)?;
        let full_prefix = format!("/boot/{kernel_prefix}");
        let mut total_bytes = 0u64;
        let mut kernel_sha256_hex = None;

        for bf in &verified.manifest.files {
            let under_boot = bf
                .path
                .strip_prefix("/boot/")
                .ok_or_else(|| AbBootError::Manifest("missing /boot/ prefix".into()))?;
            let slot_rel = bf
                .path
                .strip_prefix(&full_prefix)
                .ok_or_else(|| AbBootError::Manifest("missing kernel slot prefix".into()))?;
            let under_boot_segs = validate_rel_segments(under_boot)?;
            let slot_rel_segs = validate_rel_segments(slot_rel)?;
            let bundle_segs = bundle_segments_for(layout, &under_boot_segs, &slot_rel_segs);

            let src_file = open_bundle_file_nofollow(req.bundle_dir, &bundle_segs)?;
            let budget = req.max_bundle_bytes.saturating_sub(total_bytes);
            let copied = verify_and_copy_to_staged_file(
                src_file,
                &bf.path,
                &bf.sha256,
                &staging_dir,
                &slot_rel_segs,
                budget,
            )?;
            total_bytes = total_bytes.saturating_add(copied);
            if slot_rel == "kernel" {
                kernel_sha256_hex = Some(hex::encode(bf.sha256));
            }
        }

        let ksha = kernel_sha256_hex.ok_or_else(|| {
            AbBootError::Manifest("boot manifest missing kernel file in slot".into())
        })?;
        Ok((total_bytes, ksha))
    })();

    let (total_bytes, kernel_sha256) = match stage_result {
        Ok(res) => res,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(e);
        }
    };

    if let Err(e) = swap_staged_slot_into_place(req.boot_dir, &staging_dir, target_slot) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(e);
    }

    write_nextboot_conf(req.boot_dir, target_slot)?;

    let reboot_mode = req.tpm_tier.reboot_mode();
    let pcr9_hex = hex::encode(verified.pcr9_digest);
    ab_state.active_slot = ab_state.active_slot.or(booted_slot);
    ab_state.pending_slot = Some(target_slot);
    ab_state.rollback_pending = false;
    ab_state.reboot_mode = reboot_mode;
    ab_state.set_slot_meta(
        target_slot,
        SlotMetadata {
            release: verified.manifest.release.clone(),
            manifest_sha256: hex::encode(verified.manifest_sha256),
            pcr9_digest: pcr9_hex.clone(),
            signer_key_id: verified.signer_key_id.clone(),
            kernel_sha256,
            file_count: verified.manifest.files.len(),
            staged_at_unix: now_unix_secs(),
        },
    );
    ab_state.save_root_only(req.ab_state_path)?;

    let reason_text = match req.reason {
        Some(r) if !r.trim().is_empty() => format!(
            "{} (slot {target_slot}, {})",
            sanitize_reason(r.trim()),
            reboot_mode.description()
        ),
        _ => format!(
            "A/B update '{}' staged in slot {target_slot} ({})",
            verified.manifest.release,
            reboot_mode.description()
        ),
    };
    orch_state.mark_reboot_required(reason_text);
    let status = save_and_publish_ab_status(
        &ab_state,
        &mut orch_state,
        req.state_path,
        req.snapshot_path,
        klp_backend,
    )?;

    Ok(StageAbOutcome {
        staged_slot: target_slot,
        release: verified.manifest.release,
        signer_key_id: verified.signer_key_id,
        pcr9_digest: pcr9_hex,
        reboot_mode,
        file_count: verified.manifest.files.len(),
        total_bytes,
        status,
    })
}

fn run_health_cmd(cmd_path: &Path) -> Result<(), AbBootError> {
    if !cmd_path.is_absolute() {
        return Err(AbBootError::HealthCheckFailed(
            "health-cmd must be an absolute path".into(),
        ));
    }
    let meta = fs::symlink_metadata(cmd_path).map_err(|e| {
        AbBootError::HealthCheckFailed(format!("stat health-cmd '{}': {e}", cmd_path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AbBootError::HealthCheckFailed(format!(
            "health-cmd '{}' must be a regular non-symlink executable",
            cmd_path.display()
        )));
    }
    #[cfg(unix)]
    {
        // SAFETY: `geteuid()` has no preconditions and always succeeds.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != 0 && meta.uid() != euid {
            return Err(AbBootError::HealthCheckFailed(format!(
                "health-cmd '{}' must be owned by root or current euid",
                cmd_path.display()
            )));
        }
        if (meta.mode() & 0o022) != 0 {
            return Err(AbBootError::HealthCheckFailed(format!(
                "health-cmd '{}' must not be group/world writable",
                cmd_path.display()
            )));
        }
    }
    let mut child = Command::new(cmd_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            AbBootError::HealthCheckFailed(format!("spawn '{}': {e}", cmd_path.display()))
        })?;

    let deadline = Instant::now() + Duration::from_millis(MAX_HEALTH_CMD_TIMEOUT_MS);
    loop {
        match child.try_wait()? {
            Some(status) => {
                if status.success() {
                    return Ok(());
                }
                return Err(AbBootError::HealthCheckFailed(format!(
                    "health-cmd '{}' exited with status {status}",
                    cmd_path.display()
                )));
            }
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AbBootError::HealthCheckFailed(format!(
                        "health-cmd '{}' timed out after {MAX_HEALTH_CMD_TIMEOUT_MS}ms",
                        cmd_path.display()
                    )));
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

/// Verify and commit (or reject) a pending one-shot `nextboot` trial at boot.
pub fn commit_ab<B: KlpBackend, H: HealthChecker>(
    req: &CommitAbRequest<'_>,
    klp_backend: &B,
    health: &H,
) -> Result<CommitAbOutcome, AbBootError> {
    ensure_owned_dir(req.boot_dir, 0o755)?;
    let mut ab_state = AbBootState::load_bounded(req.ab_state_path)?;
    let mut orch_state = OrchestratorState::load_bounded(req.state_path)?;

    let bootfile = resolve_bootfile(req.bootfile_override)?;
    let booted_slot = detect_slot_from_bootfile(&bootfile, req.boot_dir)?;

    let Some(pending) = ab_state.pending_slot else {
        if ab_state.rollback_pending && booted_slot == ab_state.active_slot {
            ab_state.rollback_pending = false;
            ab_state.save_root_only(req.ab_state_path)?;
            orch_state.clear_reboot_required();
            let _ = save_and_publish_ab_status(
                &ab_state,
                &mut orch_state,
                req.state_path,
                req.snapshot_path,
                klp_backend,
            )?;
        } else if ab_state.last_failed_slot.is_some()
            && booted_slot == ab_state.active_slot
            && orch_state.reboot_required
            && orch_state
                .reboot_reason
                .starts_with("Trial slot failed health check")
        {
            orch_state.clear_reboot_required();
            let _ = save_and_publish_ab_status(
                &ab_state,
                &mut orch_state,
                req.state_path,
                req.snapshot_path,
                klp_backend,
            )?;
        }
        return Ok(CommitAbOutcome::NoPending);
    };

    if booted_slot == Some(pending) {
        let check_res = (|| -> Result<(), AbBootError> {
            health.check_klp_health()?;
            if let Some(cmd) = req.health_cmd {
                run_health_cmd(cmd)?;
            }
            Ok(())
        })();

        match check_res {
            Ok(()) => {
                write_loader_ab_conf(req.boot_dir, pending)?;
                remove_boot_file_if_present(&req.boot_dir.join("nextboot.conf"))?;
                let release = ab_state.slot_meta(pending).map(|m| m.release.clone());
                ab_state.active_slot = Some(pending);
                ab_state.pending_slot = None;
                ab_state.rollback_pending = false;
                ab_state.save_root_only(req.ab_state_path)?;

                orch_state.clear_reboot_required();
                let _ = save_and_publish_ab_status(
                    &ab_state,
                    &mut orch_state,
                    req.state_path,
                    req.snapshot_path,
                    klp_backend,
                )?;

                Ok(CommitAbOutcome::Committed {
                    slot: pending,
                    release,
                })
            }
            Err(err) => {
                // Do NOT touch loader.conf.d/atrium-ab.conf: keep previous active_slot as default.
                remove_boot_file_if_present(&req.boot_dir.join("nextboot.conf"))?;
                ab_state.last_failed_slot = Some(pending);
                ab_state.last_failed_reason = Some(sanitize_reason(&err.to_string()));
                ab_state.pending_slot = None;
                ab_state.save_root_only(req.ab_state_path)?;

                orch_state.mark_reboot_required(
                    "Trial slot failed health check; reboot to restore fallback slot",
                );
                let _ = save_and_publish_ab_status(
                    &ab_state,
                    &mut orch_state,
                    req.state_path,
                    req.snapshot_path,
                    klp_backend,
                )?;

                Err(err)
            }
        }
    } else {
        // Trial reboot fell back (or never booted trial): clear stale pending_slot without touching active_slot.
        remove_boot_file_if_present(&req.boot_dir.join("nextboot.conf"))?;
        ab_state.pending_slot = None;
        ab_state.last_fallback_from_slot = Some(pending);
        ab_state.save_root_only(req.ab_state_path)?;

        if booted_slot == ab_state.active_slot || ab_state.active_slot.is_none() {
            orch_state.clear_reboot_required();
            let _ = save_and_publish_ab_status(
                &ab_state,
                &mut orch_state,
                req.state_path,
                req.snapshot_path,
                klp_backend,
            )?;
        }

        Ok(CommitAbOutcome::FallbackDetected {
            active_slot: ab_state.active_slot,
            skipped_pending_slot: pending,
        })
    }
}

/// Explicitly switch back to the other valid slot (requires a verified kernel
/// present in the fallback slot), or cancel an uncommitted pending trial.
pub fn rollback_ab<B: KlpBackend>(
    req: &RollbackAbRequest<'_>,
    klp_backend: &B,
) -> Result<RollbackAbOutcome, AbBootError> {
    ensure_owned_dir(req.boot_dir, 0o755)?;
    let mut ab_state = AbBootState::load_bounded(req.ab_state_path)?;
    let mut orch_state = OrchestratorState::load_bounded(req.state_path)?;

    let bootfile = resolve_bootfile(req.bootfile_override)?;
    let booted_slot = detect_slot_from_bootfile(&bootfile, req.boot_dir)?;

    if let Some(pending) = ab_state.pending_slot {
        // Pending trial exists: if we haven't booted into it yet, cancel it cleanly.
        if booted_slot != Some(pending) {
            remove_boot_file_if_present(&req.boot_dir.join("nextboot.conf"))?;
            let target = ab_state.active_slot.unwrap_or_else(|| pending.other());
            if ab_state.active_slot.is_some() {
                slot_has_verified_kernel(req.boot_dir, target, ab_state.slot_meta(target))?;
                write_loader_ab_conf(req.boot_dir, target)?;
            }
            ab_state.pending_slot = None;
            ab_state.last_fallback_from_slot = Some(pending);
            ab_state.save_root_only(req.ab_state_path)?;

            orch_state.clear_reboot_required();
            let _ = save_and_publish_ab_status(
                &ab_state,
                &mut orch_state,
                req.state_path,
                req.snapshot_path,
                klp_backend,
            )?;

            return Ok(RollbackAbOutcome {
                target_slot: target,
                previous_slot: Some(pending),
                cancelled_pending_only: true,
                reboot_required: false,
            });
        }
    }

    let current_slot = booted_slot.or(ab_state.active_slot).ok_or_else(|| {
        AbBootError::RollbackIneligible(
            Slot::A,
            "no active or booted A/B slot recorded".into(),
        )
    })?;
    let fallback_slot = current_slot.other();
    slot_has_verified_kernel(
        req.boot_dir,
        fallback_slot,
        ab_state.slot_meta(fallback_slot),
    )?;

    remove_boot_file_if_present(&req.boot_dir.join("nextboot.conf"))?;
    write_loader_ab_conf(req.boot_dir, fallback_slot)?;

    if ab_state.pending_slot == Some(current_slot) {
        ab_state.last_failed_slot = Some(current_slot);
        ab_state.last_failed_reason = Some("explicit operator rollback from trial slot".into());
    }
    ab_state.active_slot = Some(fallback_slot);
    ab_state.pending_slot = None;
    ab_state.rollback_pending = true;
    ab_state.save_root_only(req.ab_state_path)?;

    orch_state.mark_reboot_required(format!(
        "Rolled back boot slot to {fallback_slot}; reboot to activate"
    ));
    let _ = save_and_publish_ab_status(
        &ab_state,
        &mut orch_state,
        req.state_path,
        req.snapshot_path,
        klp_backend,
    )?;

    Ok(RollbackAbOutcome {
        target_slot: fallback_slot,
        previous_slot: Some(current_slot),
        cancelled_pending_only: false,
        reboot_required: true,
    })
}

/// Read-only A/B boot status report.
pub fn collect_ab_status(
    boot_dir: &Path,
    ab_state_path: &Path,
    bootfile_override: Option<&str>,
) -> Result<AbStatusReport, AbBootError> {
    let ab_state = AbBootState::load_bounded(ab_state_path)?;
    let booted_kernel = resolve_bootfile(bootfile_override).unwrap_or_default();
    let booted_slot = if booted_kernel.is_empty() {
        None
    } else {
        detect_slot_from_bootfile(&booted_kernel, boot_dir).unwrap_or(None)
    };
    Ok(AbStatusReport {
        schema_version: AB_STATE_SCHEMA_VERSION,
        booted_kernel,
        booted_slot,
        active_slot: ab_state.active_slot,
        pending_slot: ab_state.pending_slot,
        last_failed_slot: ab_state.last_failed_slot,
        last_failed_reason: ab_state.last_failed_reason,
        last_fallback_from_slot: ab_state.last_fallback_from_slot,
        reboot_mode: ab_state.reboot_mode,
        last_reboot_mode: ab_state.last_reboot_mode,
        nextboot_present: boot_dir.join("nextboot.conf").is_file(),
        loader_ab_conf_present: boot_dir
            .join("loader.conf.d")
            .join("atrium-ab.conf")
            .is_file(),
        slot_a_present: boot_dir.join(Slot::A.kernel_dir_name()).join("kernel").is_file(),
        slot_b_present: boot_dir.join(Slot::B.kernel_dir_name()).join("kernel").is_file(),
        slot_a: ab_state.slot_a,
        slot_b: ab_state.slot_b,
    })
}

fn save_and_publish_ab_status<B: KlpBackend>(
    ab_state: &AbBootState,
    orch_state: &mut OrchestratorState,
    state_path: &Path,
    snapshot_path: &Path,
    klp_backend: &B,
) -> Result<LiveUpdateStatus, AbBootError> {
    orch_state.sync_ab_slots(
        ab_state.active_slot.map(|s| s.as_str()),
        ab_state.pending_slot.map(|s| s.as_str()),
        ab_state.last_failed_slot.map(|s| s.as_str()),
    );
    orch_state.save_root_only(state_path)?;
    let status = collect_live_update_status(klp_backend, orch_state);
    write_status_snapshot(snapshot_path, &status)?;
    Ok(status)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RebootMethod {
    ColdReboot,
    Kexec,
}

impl RebootMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ColdReboot => "cold_reboot",
            Self::Kexec => "kexec",
        }
    }
}

pub struct RebootAbRequest<'a> {
    pub boot_dir: &'a Path,
    pub ab_state_path: &'a Path,
    pub state_path: &'a Path,
    pub snapshot_path: &'a Path,
    pub tpm_dev_path: &'a Path,
    pub tier_aware: bool,
    pub prefer_kexec: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebootAbOutcome {
    pub tpm_present: bool,
    pub effective_tier: TpmTier,
    pub reboot_mode: String,
    pub allowed_modes: Vec<String>,
    pub staged_slot: Option<Slot>,
    pub kernel_staged: bool,
    #[serde(default)]
    pub staged: bool,
    pub dry_run: bool,
    pub executed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kexec: Option<KexecOutcome>,
}

/// Fail-closed TPM device presence probe (`/dev/tpm0` or injectable test path).
/// Refuses symlinks, directories, `..` traversal, and unexpected stat errors
/// rather than silently downgrading a TPM machine to Tier N.
pub fn detect_tpm_present(tpm_dev: &Path) -> Result<bool, AbBootError> {
    if tpm_dev.as_os_str().is_empty() {
        return Err(AbBootError::InvalidState(
            "TPM device path must not be empty".into(),
        ));
    }
    for comp in tpm_dev.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(AbBootError::InvalidState(format!(
                "TPM device path '{}' must not contain '..'",
                tpm_dev.display()
            )));
        }
    }
    match fs::symlink_metadata(tpm_dev) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || meta.is_dir() {
                return Err(AbBootError::InvalidState(format!(
                    "unsafe TPM device path '{}'",
                    tpm_dev.display()
                )));
            }
            #[cfg(unix)]
            {
                if meta.file_type().is_char_device() || meta.is_file() {
                    return Ok(true);
                }
                return Err(AbBootError::InvalidState(format!(
                    "TPM device path '{}' has unexpected file type",
                    tpm_dev.display()
                )));
            }
            #[cfg(not(unix))]
            Ok(meta.is_file())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(AbBootError::Io(e)),
    }
}

fn slot_kernel_present(boot_dir: &Path, slot: Slot) -> bool {
    let kpath = boot_dir.join(slot.kernel_dir_name()).join("kernel");
    matches!(
        fs::symlink_metadata(&kpath),
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0
    )
}

/// Enforce Tier-aware A/B reboot policy (`atrium-liveupd reboot-ab --tier-aware`):
/// - When TPM is present (Tiers T/M) or `effective_tier != TierN`, enforces
///   `reboot_mode = "cold_reboot"` (mandatory cold reset to clear PCR 4/7/9 for
///   `arcad` `PolicyAuthorize`) and refuses `--kexec` with
///   `RefusedTpmRequiresColdReboot`.
/// - When TPM is absent (Tier N), allows `"cold_reboot"` or optional `"kexec"`
///   via FreeBSD `kexec_load(2)` + `reboot(RB_KEXEC)` when a staged A/B kernel
///   is present on disk.
pub fn reboot_ab<B: KlpBackend>(
    req: &RebootAbRequest<'_>,
    klp_backend: &B,
) -> Result<RebootAbOutcome, AbBootError> {
    reboot_ab_with_options(req, klp_backend, None, None)
}

/// Extended entry point for `reboot_ab` allowing explicit `SecurityTier` / `TpmTier`
/// and `vm.phys_segs` injection in deterministic tests or CLI overrides.
pub fn reboot_ab_with_options<B: KlpBackend>(
    req: &RebootAbRequest<'_>,
    klp_backend: &B,
    tier_override: Option<TpmTier>,
    phys_segs_override: Option<&str>,
) -> Result<RebootAbOutcome, AbBootError> {
    reboot_ab_with_kexec_options(req, klp_backend, tier_override, phys_segs_override, false)
}

/// Extended entry point for `reboot_ab` also supporting `--stage-only` (`kexec_load(2)`
/// verification + clean unload without rebooting, strictly Tier-N-only).
pub fn reboot_ab_with_kexec_options<B: KlpBackend>(
    req: &RebootAbRequest<'_>,
    klp_backend: &B,
    tier_override: Option<TpmTier>,
    phys_segs_override: Option<&str>,
    stage_only: bool,
) -> Result<RebootAbOutcome, AbBootError> {
    if stage_only && !req.prefer_kexec {
        return Err(AbBootError::InvalidState(
            "--stage-only requires --kexec".into(),
        ));
    }
    let mut ab_state = AbBootState::load_bounded(req.ab_state_path)?;
    let mut orch_state = OrchestratorState::load_bounded(req.state_path)?;

    let staged_slot = ab_state
        .pending_slot
        .or_else(|| if ab_state.rollback_pending { ab_state.active_slot } else { None });
    let kernel_staged = staged_slot.is_some_and(|slot| slot_kernel_present(req.boot_dir, slot));

    // Fail closed if `--tier-aware` is disabled: never assume Tier N without checking.
    let tpm_present = if req.tier_aware {
        match detect_tpm_present(req.tpm_dev_path) {
            Ok(v) => v,
            Err(e) => {
                if req.prefer_kexec {
                    return Err(AbBootError::RefusedTpmRequiresColdReboot(e.to_string()));
                }
                return Err(e);
            }
        }
    } else {
        true
    };

    let effective_tier = if tpm_present {
        match tier_override {
            Some(TpmTier::M) => TpmTier::M,
            _ => TpmTier::T,
        }
    } else {
        tier_override.unwrap_or(TpmTier::N)
    };

    let (selected_mode, allowed_modes) = if tpm_present || effective_tier != TpmTier::N {
        if req.prefer_kexec {
            if let Err(KexecError::RefusedTpmRequiresColdReboot(msg)) =
                enforce_tier_n_only(req.tpm_dev_path, SecurityTier::from(effective_tier))
            {
                return Err(AbBootError::RefusedTpmRequiresColdReboot(msg));
            }
            return Err(AbBootError::RefusedTpmRequiresColdReboot(
                "kexec is forbidden on TPM Tiers T/M or non-tier-aware mode: mandatory cold_reboot required".into(),
            ));
        }
        ab_state.reboot_mode = RebootMode::ColdReboot;
        (
            RebootMethod::ColdReboot,
            vec![RebootMethod::ColdReboot.as_str().to_owned()],
        )
    } else {
        ab_state.reboot_mode = RebootMode::KexecOptional;
        if kernel_staged {
            let modes = vec![
                RebootMethod::ColdReboot.as_str().to_owned(),
                RebootMethod::Kexec.as_str().to_owned(),
            ];
            let chosen = if req.prefer_kexec {
                RebootMethod::Kexec
            } else {
                RebootMethod::ColdReboot
            };
            (chosen, modes)
        } else {
            if req.prefer_kexec {
                return Err(AbBootError::InvalidState(
                    "kexec requested on Tier N, but no A/B kernel is staged".into(),
                ));
            }
            (
                RebootMethod::ColdReboot,
                vec![RebootMethod::ColdReboot.as_str().to_owned()],
            )
        }
    };

    let reboot_mode_str = selected_mode.as_str().to_owned();

    let (action, kexec_outcome, staged, executed) = match selected_mode {
        RebootMethod::ColdReboot => {
            ab_state.last_reboot_mode = Some(reboot_mode_str.clone());
            ab_state.save_root_only(req.ab_state_path)?;
            let _ = save_and_publish_ab_status(
                &ab_state,
                &mut orch_state,
                req.state_path,
                req.snapshot_path,
                klp_backend,
            )?;

            if req.dry_run {
                (Some("cold_reboot_dry_run".to_owned()), None, false, false)
            } else {
                let status = Command::new("/sbin/reboot")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map_err(|e| {
                        AbBootError::Io(io::Error::new(
                            e.kind(),
                            format!("exec /sbin/reboot: {e}"),
                        ))
                    })?;
                if !status.success() {
                    return Err(AbBootError::InvalidState(format!(
                        "/sbin/reboot exited with status {status}"
                    )));
                }
                (Some("cold_reboot".to_owned()), None, false, true)
            }
        }
        RebootMethod::Kexec => {
            let slot = staged_slot
                .ok_or_else(|| AbBootError::InvalidState("kexec requires a staged slot".into()))?;
            let kpath = req.boot_dir.join(slot.kernel_dir_name()).join("kernel");
            let parsed_phys = match phys_segs_override {
                Some(text) => Some(parse_vm_phys_segs(text)?),
                None => None,
            };
            let kout = stage_kexec_kernel_with_options(
                &kpath,
                req.tpm_dev_path,
                SecurityTier::from(effective_tier),
                parsed_phys.as_deref(),
                req.dry_run,
                stage_only,
            )
            .map_err(|e| match e {
                KexecError::RefusedTpmRequiresColdReboot(m) => {
                    AbBootError::RefusedTpmRequiresColdReboot(m)
                }
                other => AbBootError::Kexec(other),
            })?;

            ab_state.last_reboot_mode = Some(reboot_mode_str.clone());
            ab_state.save_root_only(req.ab_state_path)?;
            let _ = save_and_publish_ab_status(
                &ab_state,
                &mut orch_state,
                req.state_path,
                req.snapshot_path,
                klp_backend,
            )?;

            if req.dry_run || stage_only {
                let act = kout.action.clone();
                let stg = kout.staged;
                (Some(act), Some(kout), stg, false)
            } else {
                exec_kexec_reboot()?;
                (Some("kexec_executed".to_owned()), Some(kout), true, true)
            }
        }
    };

    Ok(RebootAbOutcome {
        tpm_present,
        effective_tier,
        reboot_mode: reboot_mode_str,
        allowed_modes,
        staged_slot,
        kernel_staged,
        staged,
        dry_run: req.dry_run,
        executed,
        action,
        kexec: kexec_outcome,
    })
}
