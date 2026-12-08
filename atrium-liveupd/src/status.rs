//! Read-only `LiveUpdateStatus` schema, bounded snapshot persistence, and
//! bounded status socket server (`/atrium/sockets/liveupd/liveupd.sock`).

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::sig::{
    ensure_owned_dir, ensure_root_only_dir, read_file_bounded, validate_ident_token, MAX_TOKEN_LEN,
};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};

pub const STATUS_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_STATUS_SOCKET_PATH: &str = "/atrium/sockets/liveupd/liveupd.sock";
pub const DEFAULT_STATUS_SNAPSHOT_PATH: &str = "/var/db/atrium/liveupd/status.json";
pub const DEFAULT_STATE_PATH: &str = "/var/db/atrium/liveupd/private/state.json";

/// Bounded maximum status JSON payload (16 KiB, matched by Curia).
pub const MAX_STATUS_BYTES: usize = 16 * 1024;
pub const MAX_ACTIVE_PATCHES: usize = 64;
pub const MAX_HOTSWAPPED_KMODS: usize = 64;
pub const MAX_RELOADED_SERVICES: usize = 128;
pub const MAX_REBOOT_REASON_LEN: usize = 512;

static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum StatusError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("status payload exceeds {MAX_STATUS_BYTES} bytes")]
    PayloadTooLarge,
    #[error("invalid status payload: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePatchStatus {
    pub name: String,
    pub target: String,
    pub epoch: u64,
    pub key_id: String,
    pub key_role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotswappedKmodStatus {
    pub name: String,
    pub epoch: u64,
    pub key_id: String,
    pub key_role: String,
}

/// Canonical read-only JSON status emitted on `/atrium/sockets/liveupd/liveupd.sock`,
/// `/var/db/atrium/liveupd/status.json`, and `atrium-liveupd status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveUpdateStatus {
    pub schema_version: u32,
    pub klp_enabled: bool,
    pub verifier_registered: bool,
    pub require_sig: bool,
    pub klp_active: bool,
    pub active_count: u32,
    pub min_epoch: u64,
    pub active_epoch: u64,
    pub transitions_ok: u32,
    pub transitions_timeout: u32,
    #[serde(default)]
    pub active_patches: Vec<ActivePatchStatus>,
    #[serde(default)]
    pub hotswapped_kmods: Vec<HotswappedKmodStatus>,
    #[serde(default)]
    pub reloaded_services: Vec<String>,
    pub reboot_required: bool,
    #[serde(default)]
    pub reboot_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_active_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_pending_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_last_failed_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_staged_release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_delta_target_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_delta_reused_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_delta_wire_bytes: Option<u64>,
}

impl Default for LiveUpdateStatus {
    fn default() -> Self {
        Self {
            schema_version: STATUS_SCHEMA_VERSION,
            klp_enabled: false,
            verifier_registered: false,
            require_sig: true,
            klp_active: false,
            active_count: 0,
            min_epoch: 0,
            active_epoch: 0,
            transitions_ok: 0,
            transitions_timeout: 0,
            active_patches: Vec::new(),
            hotswapped_kmods: Vec::new(),
            reloaded_services: Vec::new(),
            reboot_required: false,
            reboot_reason: String::new(),
            ab_active_slot: None,
            ab_pending_slot: None,
            ab_last_failed_slot: None,
            ab_staged_release: None,
            cas_delta_target_bytes: None,
            cas_delta_reused_bytes: None,
            cas_delta_wire_bytes: None,
        }
    }
}

fn valid_hex_key_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_TOKEN_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn no_control_chars(s: &str) -> bool {
    !s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn validate_optional_slot(field: &str, slot: Option<&String>) -> Result<(), StatusError> {
    if let Some(s) = slot {
        if s != "A" && s != "B" {
            return Err(StatusError::Invalid(format!(
                "{field} must be 'A' or 'B', got {s:?}"
            )));
        }
    }
    Ok(())
}

impl LiveUpdateStatus {
    /// Validate every field and collection bound against hostile-input limits.
    pub fn validate(&self) -> Result<(), StatusError> {
        if self.schema_version != STATUS_SCHEMA_VERSION {
            return Err(StatusError::Invalid(format!(
                "unsupported schema_version {}",
                self.schema_version
            )));
        }
        if self.active_patches.len() > MAX_ACTIVE_PATCHES {
            return Err(StatusError::Invalid(format!(
                "active_patches len {} exceeds {MAX_ACTIVE_PATCHES}",
                self.active_patches.len()
            )));
        }
        if self.hotswapped_kmods.len() > MAX_HOTSWAPPED_KMODS {
            return Err(StatusError::Invalid(format!(
                "hotswapped_kmods len {} exceeds {MAX_HOTSWAPPED_KMODS}",
                self.hotswapped_kmods.len()
            )));
        }
        if self.reloaded_services.len() > MAX_RELOADED_SERVICES {
            return Err(StatusError::Invalid(format!(
                "reloaded_services len {} exceeds {MAX_RELOADED_SERVICES}",
                self.reloaded_services.len()
            )));
        }
        for p in &self.active_patches {
            validate_ident_token(&p.name, MAX_TOKEN_LEN)
                .map_err(|e| StatusError::Invalid(format!("active_patches.name: {e}")))?;
            validate_ident_token(&p.target, MAX_TOKEN_LEN)
                .map_err(|e| StatusError::Invalid(format!("active_patches.target: {e}")))?;
            if !p.key_id.is_empty() && !valid_hex_key_id(&p.key_id) {
                return Err(StatusError::Invalid("active_patches.key_id not hex".into()));
            }
            if !p.key_role.is_empty() && p.key_role != "boot" && p.key_role != "unknown" {
                return Err(StatusError::Invalid(format!(
                    "active_patches.key_role {:?} invalid",
                    p.key_role
                )));
            }
        }
        for k in &self.hotswapped_kmods {
            validate_ident_token(&k.name, MAX_TOKEN_LEN)
                .map_err(|e| StatusError::Invalid(format!("hotswapped_kmods.name: {e}")))?;
            if !valid_hex_key_id(&k.key_id) {
                return Err(StatusError::Invalid(
                    "hotswapped_kmods.key_id must be lowercase hex".into(),
                ));
            }
            if k.key_role != "boot" {
                return Err(StatusError::Invalid(format!(
                    "hotswapped_kmods.key_role {:?} must be 'boot'",
                    k.key_role
                )));
            }
        }
        for svc in &self.reloaded_services {
            validate_ident_token(svc, MAX_TOKEN_LEN)
                .map_err(|e| StatusError::Invalid(format!("reloaded_services: {e}")))?;
        }
        if self.reboot_reason.len() > MAX_REBOOT_REASON_LEN || !no_control_chars(&self.reboot_reason) {
            return Err(StatusError::Invalid(
                "reboot_reason exceeds bound or contains control chars".into(),
            ));
        }
        validate_optional_slot("ab_active_slot", self.ab_active_slot.as_ref())?;
        validate_optional_slot("ab_pending_slot", self.ab_pending_slot.as_ref())?;
        validate_optional_slot("ab_last_failed_slot", self.ab_last_failed_slot.as_ref())?;
        if let Some(ref rel) = self.ab_staged_release {
            if rel.is_empty() || rel.len() > 128 || !no_control_chars(rel) {
                return Err(StatusError::Invalid(
                    "ab_staged_release exceeds bound or contains control chars".into(),
                ));
            }
        }
        Ok(())
    }

    /// Bounded JSON deserialization + field validation.
    pub fn from_json_bounded(bytes: &[u8]) -> Result<Self, StatusError> {
        if bytes.len() > MAX_STATUS_BYTES {
            return Err(StatusError::PayloadTooLarge);
        }
        let parsed: Self = serde_json::from_slice(bytes)?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Bounded JSON encoding (`<= MAX_STATUS_BYTES`).
    pub fn to_json_line_bounded(&self) -> Result<String, StatusError> {
        self.validate()?;
        let mut s = serde_json::to_string(self)?;
        s.push('\n');
        if s.len() > MAX_STATUS_BYTES {
            return Err(StatusError::PayloadTooLarge);
        }
        Ok(s)
    }
}

/// Persistent orchestrator state stored in a root-only `0700`/`0600` file
/// (`/var/db/atrium/liveupd/state.json`), capturing metadata that `/dev/klp`
/// itself does not retain across userland invocations (signed `key_id` for
/// active patches, hot-swapped kmods, zero-drop reloaded services, reboot flags).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchestratorState {
    #[serde(default)]
    pub active_patches: Vec<ActivePatchStatus>,
    #[serde(default)]
    pub hotswapped_kmods: Vec<HotswappedKmodStatus>,
    #[serde(default)]
    pub reloaded_services: Vec<String>,
    #[serde(default)]
    pub reboot_required: bool,
    #[serde(default)]
    pub reboot_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_active_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_pending_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_last_failed_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab_staged_release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_delta_target_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_delta_reused_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_delta_wire_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended_deferred_since_unix_s: Option<u64>,
}

impl OrchestratorState {
    pub fn load_bounded(path: &Path) -> Result<Self, StatusError> {
        match read_file_bounded(path, 1, MAX_STATUS_BYTES, "liveupd state") {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(crate::sig::SigVerifyError::BoundedRead(_, msg))
                if msg.contains("No such file") || msg.contains("NotFound") =>
            {
                Ok(Self::default())
            }
            Err(crate::sig::SigVerifyError::Io(e))
                if e.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(Self::default())
            }
            Err(e) => {
                // Distinguish missing file wrapped inside BoundedRead IO display string.
                let text = e.to_string();
                if text.contains("No such file or directory") {
                    Ok(Self::default())
                } else {
                    Err(StatusError::Invalid(text))
                }
            }
        }
    }

    pub fn save_root_only(&self, path: &Path) -> Result<(), StatusError> {
        let dir = path
            .parent()
            .ok_or_else(|| StatusError::Invalid("state path has no parent".into()))?;
        ensure_root_only_dir(dir).map_err(|e| StatusError::Invalid(e.to_string()))?;

        let mut encoded = serde_json::to_string_pretty(self)?;
        encoded.push('\n');
        if encoded.len() > MAX_STATUS_BYTES {
            return Err(StatusError::PayloadTooLarge);
        }

        let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".state-{}-{seq}.tmp", std::process::id()));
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

    pub fn record_hotswapped_kmod(&mut self, entry: HotswappedKmodStatus) {
        self.hotswapped_kmods.retain(|k| k.name != entry.name);
        self.hotswapped_kmods.push(entry);
        if self.hotswapped_kmods.len() > MAX_HOTSWAPPED_KMODS {
            let overflow = self.hotswapped_kmods.len() - MAX_HOTSWAPPED_KMODS;
            self.hotswapped_kmods.drain(..overflow);
        }
    }

    pub fn record_reloaded_service(&mut self, name: &str) {
        self.reloaded_services.retain(|s| s != name);
        self.reloaded_services.push(name.to_owned());
        if self.reloaded_services.len() > MAX_RELOADED_SERVICES {
            let overflow = self.reloaded_services.len() - MAX_RELOADED_SERVICES;
            self.reloaded_services.drain(..overflow);
        }
    }

    pub fn record_active_patch(&mut self, entry: ActivePatchStatus) {
        self.active_patches.retain(|p| p.name != entry.name);
        self.active_patches.push(entry);
        if self.active_patches.len() > MAX_ACTIVE_PATCHES {
            let overflow = self.active_patches.len() - MAX_ACTIVE_PATCHES;
            self.active_patches.drain(..overflow);
        }
    }

    pub fn remove_active_patch(&mut self, name: &str) {
        self.active_patches.retain(|p| p.name != name);
    }

    pub fn mark_reboot_required(&mut self, reason: impl Into<String>) {
        let mut r: String = reason
            .into()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if r.len() > MAX_REBOOT_REASON_LEN {
            r.truncate(MAX_REBOOT_REASON_LEN);
        }
        self.reboot_required = true;
        self.reboot_reason = r;
    }

    pub fn clear_reboot_required(&mut self) {
        self.reboot_required = false;
        self.reboot_reason.clear();
        self.ab_staged_release = None;
        self.cas_delta_target_bytes = None;
        self.cas_delta_reused_bytes = None;
        self.cas_delta_wire_bytes = None;
    }

    pub fn sync_ab_slots(
        &mut self,
        active: Option<&str>,
        pending: Option<&str>,
        last_failed: Option<&str>,
    ) {
        self.ab_active_slot = active.map(str::to_owned);
        self.ab_pending_slot = pending.map(str::to_owned);
        self.ab_last_failed_slot = last_failed.map(str::to_owned);
    }

    pub fn set_staged_cas_metrics(
        &mut self,
        release: &str,
        target_bytes: Option<u64>,
        reused_bytes: Option<u64>,
        wire_bytes: Option<u64>,
    ) {
        self.ab_staged_release = (!release.is_empty()).then(|| release.to_owned());
        self.cas_delta_target_bytes = target_bytes;
        self.cas_delta_reused_bytes = reused_bytes;
        self.cas_delta_wire_bytes = wire_bytes;
    }
}

/// Write a public read-only JSON snapshot atomically (`0644` inside a `0755` dir).
pub fn write_status_snapshot(path: &Path, status: &LiveUpdateStatus) -> Result<(), StatusError> {
    let encoded = status.to_json_line_bounded()?;
    let dir = path
        .parent()
        .ok_or_else(|| StatusError::Invalid("snapshot path has no parent".into()))?;
    ensure_owned_dir(dir, 0o755).map_err(|e| StatusError::Invalid(e.to_string()))?;

    let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".status-{}-{seq}.tmp", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o644).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

    let mut f = opts.open(&tmp)?;
    f.write_all(encoded.as_bytes())?;
    f.sync_all()?;
    #[cfg(unix)]
    f.set_permissions(fs::Permissions::from_mode(0o644))?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Bounded read of a JSON status snapshot file (`<= 16 KiB`).
pub fn read_status_snapshot_bounded(path: &Path) -> Result<LiveUpdateStatus, StatusError> {
    let bytes = read_file_bounded(path, 2, MAX_STATUS_BYTES, "status snapshot")
        .map_err(|e| StatusError::Invalid(e.to_string()))?;
    LiveUpdateStatus::from_json_bounded(&bytes)
}

/// Bounded read of `LiveUpdateStatus` from the read-only Unix socket.
pub fn read_status_socket_bounded(socket_path: &Path) -> Result<LiveUpdateStatus, StatusError> {
    let stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut buf = Vec::new();
    stream
        .take((MAX_STATUS_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_STATUS_BYTES {
        return Err(StatusError::PayloadTooLarge);
    }
    LiveUpdateStatus::from_json_bounded(&buf)
}

/// Serve read-only `LiveUpdateStatus` JSON snapshots on `socket_path`.
///
/// On every accepted connection, writes one newline-terminated `LiveUpdateStatus`
/// JSON object (`<= 16 KiB`) and closes immediately without reading untrusted
/// client input. When `max_accepts` is `Some(n)`, exits cleanly after serving
/// `n` connections (used for deterministic tests).
pub fn serve_status_socket<F>(
    socket_path: &Path,
    max_accepts: Option<usize>,
    provider: F,
) -> Result<PathBuf, StatusError>
where
    F: Fn() -> LiveUpdateStatus,
{
    let parent = socket_path
        .parent()
        .ok_or_else(|| StatusError::Invalid("socket path has no parent".into()))?;
    ensure_owned_dir(parent, 0o755).map_err(|e| StatusError::Invalid(e.to_string()))?;

    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            #[cfg(unix)]
            if meta.file_type().is_socket() {
                fs::remove_file(socket_path)?;
            } else {
                return Err(StatusError::Invalid(format!(
                    "socket path '{}' exists and is not a socket",
                    socket_path.display()
                )));
            }
            #[cfg(not(unix))]
            let _ = meta;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let listener = UnixListener::bind(socket_path)?;
    #[cfg(unix)]
    {
        let smeta = fs::symlink_metadata(socket_path)?;
        if smeta.file_type().is_symlink() || !smeta.file_type().is_socket() {
            return Err(StatusError::Invalid(format!(
                "socket path '{}' is not a real unix socket",
                socket_path.display()
            )));
        }
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o666))?;
    }

    let mut served = 0usize;
    for conn in listener.incoming() {
        match conn {
            Ok(mut stream) => {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                let status = provider();
                if let Ok(line) = status.to_json_line_bounded() {
                    let _ = stream.write_all(line.as_bytes());
                    let _ = stream.flush();
                }
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            Err(_) => continue,
        }
        served += 1;
        if let Some(limit) = max_accepts {
            if served >= limit {
                break;
            }
        }
    }
    Ok(socket_path.to_path_buf())
}
