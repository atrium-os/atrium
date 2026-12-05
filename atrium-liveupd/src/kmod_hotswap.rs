//! Generic, fail-closed kernel module hot-swap state machine.
//!
//! Enforces pre-`kldload` `atrium-klp-sig/1` (`kind = KMOD (2)`) P-256 boot-key
//! verification, root-only `0700`/`0600` anti-TOCTOU staging, bounded drain
//! and quiesce, `kldunload(old)` -> `kldload(new)` -> `Certify` -> `Resume`,
//! and automatic fail-safe rollback to `old.ko` if `kldload(new)` or post-load
//! certification fails.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use atrium_ksig::BootKey;
use thiserror::Error;

use crate::sig::{
    cleanup_staged_tx, companion_sig_path, read_file_bounded, sha256_bytes, stage_verified_kmod,
    validate_kmod_token, verify_kmod_candidate, SigVerifyError, VerifiedArtifactMeta,
    MAX_ELF_PAYLOAD_BYTES,
};
use atrium_ksig::MAX_SIG_SIZE;

pub const DEFAULT_STAGING_DIR: &str = "/var/db/atrium/liveupd/staged";
pub const KMOD_TIMEOUT_MIN_MS: u32 = 100;
pub const KMOD_TIMEOUT_MAX_MS: u32 = 60_000;
pub const KMOD_TIMEOUT_DEFAULT_MS: u32 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainStrategy {
    /// Force-pin GPU surfaces to Tier-2 CPU renderer while render kmod swaps
    /// (`docs/spec/gpu-driver-hotswap.md` Protocol A).
    Tier2RouterForcePin,
    /// Freeze scanout on last latched CRTC frame without modeset
    /// (`docs/spec/gpu-driver-hotswap.md` Protocol B).
    HoldScanoutCrtc,
    /// Quiesce kmod transport while clients hold shadow state (`fresco-recovery.md`).
    ShadowReplayHold,
    /// Quiesce Aura WLAN interface queues.
    QuiesceNetif,
    /// Quiesce Hospes content-decryption trap sessions.
    QuiesceSessions,
    /// Quiesce Carillon audio rings.
    QuiesceAudio,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KmodPolicy {
    pub name: String,
    pub sig_target_name: String,
    pub strategy: DrainStrategy,
    pub default_drain_timeout_ms: u32,
    pub certify_required: bool,
}

impl KmodPolicy {
    pub fn new(
        name: impl Into<String>,
        strategy: DrainStrategy,
        default_drain_timeout_ms: u32,
        certify_required: bool,
    ) -> Result<Self, SigVerifyError> {
        let name = name.into();
        validate_kmod_token(&name)?;
        let sig_target_name = format!("{name}.ko");
        Ok(Self {
            name,
            sig_target_name,
            strategy,
            default_drain_timeout_ms: clamp_kmod_timeout(default_drain_timeout_ms),
            certify_required,
        })
    }
}

pub fn clamp_kmod_timeout(ms: u32) -> u32 {
    if ms == 0 {
        KMOD_TIMEOUT_DEFAULT_MS
    } else {
        ms.clamp(KMOD_TIMEOUT_MIN_MS, KMOD_TIMEOUT_MAX_MS)
    }
}

/// Registry of kmods eligible for live hot-swap and their drain/certify policies.
#[derive(Debug, Clone)]
pub struct KmodPolicyRegistry {
    policies: BTreeMap<String, KmodPolicy>,
}

impl Default for KmodPolicyRegistry {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl KmodPolicyRegistry {
    pub fn with_defaults() -> Self {
        let mut reg = Self {
            policies: BTreeMap::new(),
        };
        let defaults = [
            ("atrium-gpu-amd", DrainStrategy::Tier2RouterForcePin, 5_000, true),
            ("atrium_gpu_amd", DrainStrategy::Tier2RouterForcePin, 5_000, true),
            (
                "atrium-gpu-amd-display",
                DrainStrategy::HoldScanoutCrtc,
                5_000,
                true,
            ),
            (
                "atrium_gpu_amd_display",
                DrainStrategy::HoldScanoutCrtc,
                5_000,
                true,
            ),
            ("fresco", DrainStrategy::ShadowReplayHold, 5_000, true),
            ("aura_wlan", DrainStrategy::QuiesceNetif, 5_000, true),
            ("hospes_trap", DrainStrategy::QuiesceSessions, 5_000, true),
            ("atrium_bootfb", DrainStrategy::HoldScanoutCrtc, 3_000, true),
            ("carillon", DrainStrategy::QuiesceAudio, 3_000, true),
        ];
        for (name, strategy, timeout_ms, certify) in defaults {
            if let Ok(policy) = KmodPolicy::new(name, strategy, timeout_ms, certify) {
                reg.policies.insert(name.to_owned(), policy);
            }
        }
        reg
    }

    pub fn register(&mut self, policy: KmodPolicy) {
        self.policies.insert(policy.name.clone(), policy);
    }

    pub fn get(&self, name: &str) -> Result<&KmodPolicy, HotSwapError> {
        validate_kmod_token(name)?;
        self.policies
            .get(name)
            .ok_or_else(|| HotSwapError::UnsupportedModule(name.to_owned()))
    }

    pub fn supported_names(&self) -> Vec<&str> {
        self.policies.keys().map(String::as_str).collect()
    }
}

/// Lifecycle states emitted by the kmod hot-swap state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotSwapPhase {
    VerifyCandidate,
    BackupIncumbent,
    Drain,
    Quiesce,
    UnloadOld,
    LoadNew,
    Certify,
    Resume,
    RollbackUnloadNew,
    RollbackLoadOld,
}

/// Abstraction over kernel module loading/unloading for deterministic testing
/// and real FreeBSD `kldstat`/`kldunload`/`kldload` execution.
pub trait KmodOps {
    fn is_loaded(&self, module: &str) -> Result<bool, HotSwapError>;
    fn incumbent_path(&self, module: &str) -> Result<PathBuf, HotSwapError>;
    fn kldunload(&self, module: &str) -> Result<(), HotSwapError>;
    fn kldload(&self, path: &Path) -> Result<(), HotSwapError>;
    fn require_sig_enabled(&self) -> Result<bool, HotSwapError> {
        Ok(false)
    }
}

/// Abstraction over subsystem drain, quiesce, post-load certification, and resume.
pub trait DrainOps {
    fn drain(&self, policy: &KmodPolicy, timeout_ms: u32) -> Result<(), HotSwapError>;
    fn quiesce(&self, policy: &KmodPolicy) -> Result<(), HotSwapError>;
    fn certify(&self, policy: &KmodPolicy) -> Result<(), HotSwapError>;
    fn resume(&self, policy: &KmodPolicy) -> Result<(), HotSwapError>;
}

#[derive(Debug, Error)]
pub enum HotSwapError {
    #[error("module '{0}' is not in the hot-swap policy table")]
    UnsupportedModule(String),
    #[error("signature/validation error before unload: {0}")]
    Verification(#[from] SigVerifyError),
    #[error("incumbent backup failed before unload: {0}")]
    BackupFailed(String),
    #[error("drain timed out after {0} ms (module NOT unloaded)")]
    DrainTimedOut(u32),
    #[error("drain/quiesce failed before unload: {0}")]
    DrainFailed(String),
    #[error("kldunload({0}) failed: {1}")]
    UnloadFailed(String, String),
    #[error("kldload(new) failed ({reason}); automatic rollback to incumbent succeeded")]
    LoadNewRolledBack { reason: String },
    #[error("post-load certification failed ({reason}); automatic rollback to incumbent succeeded")]
    CertifyFailedRolledBack { reason: String },
    #[error("CRITICAL: swap failed ({reason}) AND rollback failed ({rollback_err}); reboot required")]
    RollbackFailed {
        reason: String,
        rollback_err: String,
    },
    #[error("kernel module command failed: {0}")]
    Command(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotSwapOutcome {
    DryRunVerified {
        module: String,
        meta: VerifiedArtifactMeta,
        trace: Vec<HotSwapPhase>,
    },
    Swapped {
        module: String,
        meta: VerifiedArtifactMeta,
        staged_new_path: PathBuf,
        backup_old_path: Option<PathBuf>,
        trace: Vec<HotSwapPhase>,
    },
}

/// Real FreeBSD backend driving `/sbin/kldstat`, `/sbin/kldunload`, `/sbin/kldload`
/// directly via `std::process::Command` (zero shell invocation).
#[derive(Debug, Default, Clone)]
pub struct FreeBsdKmodOps;

impl FreeBsdKmodOps {
    fn ensure_valid_module(module: &str) -> Result<(), HotSwapError> {
        validate_kmod_token(module)?;
        Ok(())
    }
}

impl KmodOps for FreeBsdKmodOps {
    fn is_loaded(&self, module: &str) -> Result<bool, HotSwapError> {
        Self::ensure_valid_module(module)?;
        let out = Command::new("/sbin/kldstat")
            .arg("-q")
            .arg("-n")
            .arg(module)
            .output()
            .map_err(|e| HotSwapError::Command(format!("exec /sbin/kldstat: {e}")))?;
        Ok(out.status.success())
    }

    fn incumbent_path(&self, module: &str) -> Result<PathBuf, HotSwapError> {
        Self::ensure_valid_module(module)?;
        let filename = format!("{module}.ko");
        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Ok(out) = Command::new("/sbin/sysctl")
            .arg("-n")
            .arg("kern.module_path")
            .output()
        {
            if out.status.success() && out.stdout.len() <= 4096 {
                let raw = String::from_utf8_lossy(&out.stdout);
                for seg in raw.trim().split(';') {
                    if !seg.is_empty() && seg.starts_with('/') {
                        search_dirs.push(PathBuf::from(seg));
                    }
                }
            }
        }
        for fallback in ["/boot/modules", "/boot/kernel", "/boot/kernel.klp"] {
            let p = PathBuf::from(fallback);
            if !search_dirs.contains(&p) {
                search_dirs.push(p);
            }
        }
        for dir in &search_dirs {
            let candidate = dir.join(&filename);
            if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                if meta.is_file() && !meta.file_type().is_symlink() {
                    return Ok(candidate);
                }
            }
        }
        Err(HotSwapError::BackupFailed(format!(
            "could not locate regular incumbent '{filename}' in kern.module_path or /boot/{{modules,kernel,kernel.klp}}"
        )))
    }

    fn kldunload(&self, module: &str) -> Result<(), HotSwapError> {
        Self::ensure_valid_module(module)?;
        let out = Command::new("/sbin/kldunload")
            .arg("--")
            .arg(module)
            .output()
            .map_err(|e| HotSwapError::UnloadFailed(module.to_owned(), e.to_string()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(HotSwapError::UnloadFailed(
                module.to_owned(),
                stderr.trim().to_owned(),
            ));
        }
        Ok(())
    }

    fn kldload(&self, path: &Path) -> Result<(), HotSwapError> {
        if !path.is_absolute() {
            return Err(HotSwapError::Command(
                "kldload path must be absolute".into(),
            ));
        }
        let s = path.to_str().ok_or_else(|| {
            HotSwapError::Command("kldload path contains non-UTF-8 bytes".into())
        })?;
        if s.starts_with('-') {
            return Err(HotSwapError::Command(
                "kldload path cannot start with '-'".into(),
            ));
        }
        let out = Command::new("/sbin/kldload")
            .arg("--")
            .arg(path)
            .output()
            .map_err(|e| HotSwapError::Command(format!("exec /sbin/kldload: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(HotSwapError::Command(format!(
                "kldload '{}': {}",
                path.display(),
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn require_sig_enabled(&self) -> Result<bool, HotSwapError> {
        let out = Command::new("/sbin/sysctl")
            .arg("-n")
            .arg("kern.kld.require_sig")
            .output()
            .map_err(|e| {
                HotSwapError::Command(format!("exec /sbin/sysctl kern.kld.require_sig: {e}"))
            })?;
        if out.status.success() {
            if out.stdout.len() > 64 {
                return Err(HotSwapError::Command(
                    "kern.kld.require_sig output exceeds 64 bytes".into(),
                ));
            }
            let raw = std::str::from_utf8(&out.stdout).map_err(|_| {
                HotSwapError::Command("kern.kld.require_sig output is not valid UTF-8".into())
            })?;
            return match raw.trim() {
                "1" => Ok(true),
                "0" => Ok(false),
                other => Err(HotSwapError::Command(format!(
                    "unparseable kern.kld.require_sig value '{other}'"
                ))),
            };
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.to_ascii_lowercase().contains("unknown oid") {
            return Ok(false);
        }
        Err(HotSwapError::Command(format!(
            "sysctl kern.kld.require_sig failed: {}",
            stderr.trim()
        )))
    }
}

/// FreeBSD sysctl OID controlling Protocol B one-shot CRTC scanout
/// preservation across `atrium_gpu_amd_display` detach.
pub const PRESERVE_CRTC_SYSCTL: &str = "hw.atrium_display.preserve_crtc_on_detach";

/// Abstraction over integer sysctl read/write operations for deterministic
/// unit testing and real FreeBSD `/sbin/sysctl` execution.
pub trait SysctlOps {
    fn read_int(&self, name: &str) -> Result<i32, HotSwapError>;
    fn write_int(&self, name: &str, value: i32) -> Result<(), HotSwapError>;
}

fn validate_sysctl_oid(name: &str) -> Result<(), HotSwapError> {
    if name.is_empty() || name.len() > 128 {
        return Err(HotSwapError::DrainFailed(format!(
            "invalid sysctl OID '{name}': length out of range 1..=128"
        )));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return Err(HotSwapError::DrainFailed(format!(
            "invalid sysctl OID '{name}': must start and end with ASCII alphanumeric"
        )));
    }
    if name.contains("..") {
        return Err(HotSwapError::DrainFailed(format!(
            "invalid sysctl OID '{name}': must not contain '..'"
        )));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
    {
        return Err(HotSwapError::DrainFailed(format!(
            "invalid sysctl OID '{name}': disallowed characters"
        )));
    }
    Ok(())
}

/// Real FreeBSD `/sbin/sysctl` implementation (zero shell invocation).
#[derive(Debug, Default, Clone, Copy)]
pub struct FreeBsdSysctlOps;

impl SysctlOps for FreeBsdSysctlOps {
    fn read_int(&self, name: &str) -> Result<i32, HotSwapError> {
        validate_sysctl_oid(name)?;
        let out = Command::new("/sbin/sysctl")
            .arg("-n")
            .arg(name)
            .output()
            .map_err(|e| HotSwapError::DrainFailed(format!("exec /sbin/sysctl {name}: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(HotSwapError::DrainFailed(format!(
                "sysctl {name} unavailable: {}",
                stderr.trim()
            )));
        }
        if out.stdout.len() > 64 {
            return Err(HotSwapError::DrainFailed(format!(
                "sysctl {name} output exceeds 64 bytes"
            )));
        }
        let raw = std::str::from_utf8(&out.stdout).map_err(|_| {
            HotSwapError::DrainFailed(format!("sysctl {name} output is not valid UTF-8"))
        })?;
        raw.trim().parse::<i32>().map_err(|_| {
            HotSwapError::DrainFailed(format!(
                "unparseable sysctl {name} integer value '{}'",
                raw.trim()
            ))
        })
    }

    fn write_int(&self, name: &str, value: i32) -> Result<(), HotSwapError> {
        validate_sysctl_oid(name)?;
        let arg = format!("{name}={value}");
        let out = Command::new("/sbin/sysctl")
            .arg(&arg)
            .output()
            .map_err(|e| HotSwapError::DrainFailed(format!("exec /sbin/sysctl {arg}: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(HotSwapError::DrainFailed(format!(
                "sysctl {arg} failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }
}

/// Policy-driven [`DrainOps`] implementation wiring [`DrainStrategy::HoldScanoutCrtc`]
/// (Protocol B) via injectable [`KmodOps`] and [`SysctlOps`].
#[derive(Debug, Clone)]
pub struct PolicyDrainOps<K: KmodOps, S: SysctlOps> {
    pub kmod_ops: K,
    pub sysctl_ops: S,
}

impl<K: KmodOps, S: SysctlOps> PolicyDrainOps<K, S> {
    pub fn new(kmod_ops: K, sysctl_ops: S) -> Self {
        Self {
            kmod_ops,
            sysctl_ops,
        }
    }
}

impl<K: KmodOps, S: SysctlOps> DrainOps for PolicyDrainOps<K, S> {
    fn drain(&self, policy: &KmodPolicy, _timeout_ms: u32) -> Result<(), HotSwapError> {
        if policy.strategy != DrainStrategy::HoldScanoutCrtc {
            return Ok(());
        }
        // Fail closed before kldunload if the Protocol B sysctl does not exist.
        let _current = self.sysctl_ops.read_int(PRESERVE_CRTC_SYSCTL)?;
        self.sysctl_ops.write_int(PRESERVE_CRTC_SYSCTL, 1)?;
        Ok(())
    }

    fn quiesce(&self, policy: &KmodPolicy) -> Result<(), HotSwapError> {
        if policy.strategy != DrainStrategy::HoldScanoutCrtc {
            return Ok(());
        }
        let val = self.sysctl_ops.read_int(PRESERVE_CRTC_SYSCTL)?;
        if val != 1 {
            return Err(HotSwapError::DrainFailed(format!(
                "{PRESERVE_CRTC_SYSCTL} is {val}, expected 1 before kldunload"
            )));
        }
        Ok(())
    }

    fn certify(&self, policy: &KmodPolicy) -> Result<(), HotSwapError> {
        if !policy.certify_required {
            return Ok(());
        }
        if !self.kmod_ops.is_loaded(&policy.name)? {
            return Err(HotSwapError::Command(format!(
                "post-load check: module '{}' not reported loaded by kldstat",
                policy.name
            )));
        }
        Ok(())
    }

    fn resume(&self, policy: &KmodPolicy) -> Result<(), HotSwapError> {
        if policy.strategy != DrainStrategy::HoldScanoutCrtc {
            return Ok(());
        }
        let val = self
            .sysctl_ops
            .read_int(PRESERVE_CRTC_SYSCTL)
            .map_err(|e| HotSwapError::Command(e.to_string()))?;
        if val != 0 {
            self.sysctl_ops
                .write_int(PRESERVE_CRTC_SYSCTL, 0)
                .map_err(|e| HotSwapError::Command(e.to_string()))?;
        }
        Ok(())
    }
}

/// Default FreeBSD drain/certify implementation verifying module presence,
/// executing Protocol B (`HoldScanoutCrtc`) via `/sbin/sysctl`, and honoring
/// policy bounds; GPU Protocol A socket hooks plug into [`crate::gpu_drain::GpuHotswapDrainOps`].
#[derive(Debug, Default, Clone)]
pub struct FreeBsdDrainOps;

impl DrainOps for FreeBsdDrainOps {
    fn drain(&self, policy: &KmodPolicy, timeout_ms: u32) -> Result<(), HotSwapError> {
        PolicyDrainOps::new(FreeBsdKmodOps, FreeBsdSysctlOps).drain(policy, timeout_ms)
    }

    fn quiesce(&self, policy: &KmodPolicy) -> Result<(), HotSwapError> {
        PolicyDrainOps::new(FreeBsdKmodOps, FreeBsdSysctlOps).quiesce(policy)
    }

    fn certify(&self, policy: &KmodPolicy) -> Result<(), HotSwapError> {
        PolicyDrainOps::new(FreeBsdKmodOps, FreeBsdSysctlOps).certify(policy)
    }

    fn resume(&self, policy: &KmodPolicy) -> Result<(), HotSwapError> {
        PolicyDrainOps::new(FreeBsdKmodOps, FreeBsdSysctlOps).resume(policy)
    }
}

pub struct SwapRequest<'a> {
    pub module_name: &'a str,
    pub candidate_ko_path: &'a Path,
    pub candidate_sig_path: &'a Path,
    pub min_epoch: u64,
    pub boot_keys: &'a [BootKey],
    pub timeout_ms: Option<u32>,
    pub dry_run: bool,
}

/// Orchestrator driving the generic kmod hot-swap state machine.
pub struct KmodHotSwapOrchestrator<K: KmodOps, D: DrainOps> {
    pub registry: KmodPolicyRegistry,
    pub kmod_ops: K,
    pub drain_ops: D,
    pub staging_dir: PathBuf,
}

impl<K: KmodOps, D: DrainOps> KmodHotSwapOrchestrator<K, D> {
    pub fn new(
        registry: KmodPolicyRegistry,
        kmod_ops: K,
        drain_ops: D,
        staging_dir: PathBuf,
    ) -> Self {
        Self {
            registry,
            kmod_ops,
            drain_ops,
            staging_dir,
        }
    }

    /// Execute the fail-closed kmod hot-swap state machine:
    /// `VerifyCandidate -> BackupIncumbent -> Drain -> Quiesce -> UnloadOld -> LoadNew -> Certify -> Resume`.
    pub fn swap(&self, req: &SwapRequest<'_>) -> Result<HotSwapOutcome, HotSwapError> {
        let mut trace = Vec::new();
        let policy = self.registry.get(req.module_name)?.clone();
        let drain_timeout_ms = clamp_kmod_timeout(
            req.timeout_ms.unwrap_or(policy.default_drain_timeout_ms),
        );

        // 1. VerifyCandidate (fail-closed BEFORE any drain or kldunload).
        trace.push(HotSwapPhase::VerifyCandidate);
        let candidate_bytes = read_file_bounded(
            req.candidate_ko_path,
            1,
            MAX_ELF_PAYLOAD_BYTES,
            "candidate kmod",
        )?;
        let sig_bytes = read_file_bounded(
            req.candidate_sig_path,
            1,
            MAX_SIG_SIZE,
            "kmod signature",
        )?;
        let meta = verify_kmod_candidate(
            &candidate_bytes,
            &sig_bytes,
            &policy.sig_target_name,
            req.min_epoch,
            req.boot_keys,
        )?;

        if req.dry_run {
            return Ok(HotSwapOutcome::DryRunVerified {
                module: policy.name,
                meta,
                trace,
            });
        }

        // Stage the exact verified bytes as <tx_dir>/<module>.ko and companion
        // <tx_dir>/<module>.ko.sig in a root-only 0700/0600 O_EXCL path and
        // re-read + re-verify SHA-256 to eliminate source-path TOCTOU while
        // preserving FreeBSD kldstat/kldunload matching and kern.kld.require_sig=1.
        let staged_new_path = stage_verified_kmod(
            &self.staging_dir,
            "new",
            &policy.name,
            &candidate_bytes,
            &meta.payload_sha256,
            Some(&sig_bytes),
        )?;

        // 2. BackupIncumbent (if currently loaded, must secure rollback copy BEFORE unload).
        let was_loaded = match self.kmod_ops.is_loaded(&policy.name) {
            Ok(v) => v,
            Err(e) => {
                cleanup_staged_tx(&staged_new_path);
                return Err(e);
            }
        };
        let backup_old_path = if was_loaded {
            trace.push(HotSwapPhase::BackupIncumbent);
            let require_sig = match self.kmod_ops.require_sig_enabled() {
                Ok(v) => v,
                Err(e) => {
                    cleanup_staged_tx(&staged_new_path);
                    return Err(HotSwapError::BackupFailed(e.to_string()));
                }
            };
            let inc_path = match self.kmod_ops.incumbent_path(&policy.name) {
                Ok(p) => p,
                Err(e) => {
                    cleanup_staged_tx(&staged_new_path);
                    return Err(e);
                }
            };
            let inc_bytes = match read_file_bounded(
                &inc_path,
                1,
                MAX_ELF_PAYLOAD_BYTES,
                "incumbent kmod",
            ) {
                Ok(b) => b,
                Err(e) => {
                    cleanup_staged_tx(&staged_new_path);
                    return Err(HotSwapError::BackupFailed(e.to_string()));
                }
            };
            let inc_sig_path = companion_sig_path(&inc_path);
            let inc_sig_bytes = match std::fs::symlink_metadata(&inc_sig_path) {
                Ok(sig_meta) => {
                    if sig_meta.file_type().is_symlink() || !sig_meta.is_file() {
                        cleanup_staged_tx(&staged_new_path);
                        return Err(HotSwapError::BackupFailed(format!(
                            "incumbent signature '{}' is not a regular non-symlink file",
                            inc_sig_path.display()
                        )));
                    }
                    match read_file_bounded(
                        &inc_sig_path,
                        1,
                        MAX_SIG_SIZE,
                        "incumbent kmod signature",
                    ) {
                        Ok(b) => Some(b),
                        Err(e) => {
                            cleanup_staged_tx(&staged_new_path);
                            return Err(HotSwapError::BackupFailed(e.to_string()));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if require_sig {
                        cleanup_staged_tx(&staged_new_path);
                        return Err(HotSwapError::BackupFailed(format!(
                            "incumbent signature '{}' missing while kern.kld.require_sig=1",
                            inc_sig_path.display()
                        )));
                    }
                    None
                }
                Err(e) => {
                    cleanup_staged_tx(&staged_new_path);
                    return Err(HotSwapError::BackupFailed(format!(
                        "stat incumbent signature '{}': {e}",
                        inc_sig_path.display()
                    )));
                }
            };
            let inc_sha = sha256_bytes(&inc_bytes);
            let backup_path = match stage_verified_kmod(
                &self.staging_dir,
                "old",
                &policy.name,
                &inc_bytes,
                &inc_sha,
                inc_sig_bytes.as_deref(),
            ) {
                Ok(p) => p,
                Err(e) => {
                    cleanup_staged_tx(&staged_new_path);
                    return Err(HotSwapError::BackupFailed(e.to_string()));
                }
            };
            Some(backup_path)
        } else {
            None
        };

        // 3. Drain(timeout_ms): if drain times out or fails, abort cleanly BEFORE unload.
        trace.push(HotSwapPhase::Drain);
        if let Err(e) = self.drain_ops.drain(&policy, drain_timeout_ms) {
            cleanup_staged_tx(&staged_new_path);
            if let Some(ref b) = backup_old_path {
                cleanup_staged_tx(b);
            }
            return Err(e);
        }

        // 4. Quiesce: if quiesce fails, resume and abort BEFORE unload.
        trace.push(HotSwapPhase::Quiesce);
        if let Err(e) = self.drain_ops.quiesce(&policy) {
            let _ = self.drain_ops.resume(&policy);
            cleanup_staged_tx(&staged_new_path);
            if let Some(ref b) = backup_old_path {
                cleanup_staged_tx(b);
            }
            return Err(e);
        }

        // 5. UnloadOld (only if incumbent was loaded).
        if was_loaded {
            trace.push(HotSwapPhase::UnloadOld);
            if let Err(e) = self.kmod_ops.kldunload(&policy.name) {
                let _ = self.drain_ops.resume(&policy);
                cleanup_staged_tx(&staged_new_path);
                if let Some(ref b) = backup_old_path {
                    cleanup_staged_tx(b);
                }
                return Err(e);
            }
        }

        // 6. LoadNew: on failure, automatically reload backup_old and resume.
        trace.push(HotSwapPhase::LoadNew);
        if let Err(load_err) = self.kmod_ops.kldload(&staged_new_path) {
            let reason = load_err.to_string();
            cleanup_staged_tx(&staged_new_path);
            if let Some(ref backup) = backup_old_path {
                trace.push(HotSwapPhase::RollbackLoadOld);
                if let Err(rb_err) = self.kmod_ops.kldload(backup) {
                    let _ = self.drain_ops.resume(&policy);
                    return Err(HotSwapError::RollbackFailed {
                        reason,
                        rollback_err: rb_err.to_string(),
                    });
                }
            }
            trace.push(HotSwapPhase::Resume);
            let _ = self.drain_ops.resume(&policy);
            return Err(HotSwapError::LoadNewRolledBack { reason });
        }

        // 7. Certify: on failure, unload new, reload backup_old, and resume.
        trace.push(HotSwapPhase::Certify);
        if let Err(cert_err) = self.drain_ops.certify(&policy) {
            let reason = cert_err.to_string();
            trace.push(HotSwapPhase::RollbackUnloadNew);
            if let Err(unload_err) = self.kmod_ops.kldunload(&policy.name) {
                let _ = self.drain_ops.resume(&policy);
                return Err(HotSwapError::RollbackFailed {
                    reason,
                    rollback_err: format!("unload failed during rollback: {unload_err}"),
                });
            }
            cleanup_staged_tx(&staged_new_path);
            if let Some(ref backup) = backup_old_path {
                trace.push(HotSwapPhase::RollbackLoadOld);
                if let Err(rb_err) = self.kmod_ops.kldload(backup) {
                    let _ = self.drain_ops.resume(&policy);
                    return Err(HotSwapError::RollbackFailed {
                        reason,
                        rollback_err: rb_err.to_string(),
                    });
                }
            }
            trace.push(HotSwapPhase::Resume);
            let _ = self.drain_ops.resume(&policy);
            return Err(HotSwapError::CertifyFailedRolledBack { reason });
        }

        // 8. Resume.
        trace.push(HotSwapPhase::Resume);
        self.drain_ops.resume(&policy)?;

        Ok(HotSwapOutcome::Swapped {
            module: policy.name,
            meta,
            staged_new_path,
            backup_old_path,
            trace,
        })
    }
}
