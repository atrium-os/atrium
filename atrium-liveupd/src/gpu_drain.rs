//! Protocol A GPU hot-swap drain/attach/resume client (`DrainOps`) speaking to
//! `aqueduct-gpu-host`'s bounded 4 KiB Unix-domain control socket.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::kmod_hotswap::{clamp_kmod_timeout, DrainOps, HotSwapError, KmodPolicy};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};

/// Maximum framed JSON payload accepted from `aqueduct-gpu-host` (matches
/// `aqueduct_gpu_host::hotswap::MAX_FRAME_BYTES`).
pub const MAX_HOTSWAP_FRAME_BYTES: usize = 4096;

/// Maximum Unix `sun_path` length on FreeBSD/macOS.
const MAX_UNIX_SUN_PATH_BYTES: usize = 104;

/// Polling cadence while waiting for in-flight Tier-3 GPU work to quiesce.
const QUIESCE_POLL_INTERVAL_MS: u64 = 10;

/// Per-RPC socket read/write timeout.
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuHotswapState {
    Active,
    Draining,
    Quiesced,
    Detached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuHotswapStatus {
    pub state: GpuHotswapState,
    pub active: bool,
    pub drained: bool,
    pub detached: bool,
    pub quiesced: bool,
    pub inflight_tier3: u64,
    pub certified_count: usize,
    pub failed_count: usize,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum HotswapCommand {
    Status,
    Drain,
    DetachTier3,
    AttachTier3,
    Resume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HotswapResponse {
    Ok { status: GpuHotswapStatus },
    Err { code: String, message: String },
}

/// [`DrainOps`] implementation driving GPU hot-swap Protocol A over
/// `aqueduct-gpu-host`'s bounded Unix control socket:
/// - `drain()`: sends `Drain`, polls `Status` until `quiesced == true` (bounded by
///   `timeout_ms`), then sends `DetachTier3` (fails closed before `kldunload`).
/// - `quiesce()`: verifies `Status` reports `detached && quiesced`.
/// - `certify()`: sends `AttachTier3` (returns `Err` on failure so `kmod_hotswap`
///   rolls back to the incumbent kmod automatically).
/// - `resume()`: sends `Resume`.
#[derive(Debug, Clone)]
pub struct GpuHotswapDrainOps {
    socket_path: PathBuf,
}

impl GpuHotswapDrainOps {
    /// Construct a [`GpuHotswapDrainOps`] for a validated Unix socket path.
    pub fn new(socket_path: impl Into<PathBuf>) -> Result<Self, HotSwapError> {
        let socket_path = socket_path.into();
        validate_socket_path_syntax(&socket_path)?;
        Ok(Self { socket_path })
    }

    /// Configured control socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Validate that the configured socket path exists, is a non-symlink Unix
    /// domain socket owned by root or the current euid, and has safe permissions.
    pub fn validate_socket(&self) -> Result<(), HotSwapError> {
        validate_socket_path_syntax(&self.socket_path)?;

        let meta = fs::symlink_metadata(&self.socket_path).map_err(|e| {
            HotSwapError::DrainFailed(format!(
                "stat gpu hotswap socket '{}': {e}",
                self.socket_path.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(HotSwapError::DrainFailed(format!(
                "refusing symlink gpu hotswap socket '{}'",
                self.socket_path.display()
            )));
        }

        #[cfg(unix)]
        {
            if !meta.file_type().is_socket() {
                return Err(HotSwapError::DrainFailed(format!(
                    "'{}' is not a Unix socket",
                    self.socket_path.display()
                )));
            }
            // SAFETY: `geteuid()` has no preconditions and cannot fail.
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != 0 && meta.uid() != euid {
                return Err(HotSwapError::DrainFailed(format!(
                    "gpu hotswap socket '{}' owned by untrusted uid {}",
                    self.socket_path.display(),
                    meta.uid()
                )));
            }
            if (meta.mode() & 0o002) != 0 {
                return Err(HotSwapError::DrainFailed(format!(
                    "gpu hotswap socket '{}' must not be world-writable",
                    self.socket_path.display()
                )));
            }
            if let Some(parent) = self.socket_path.parent() {
                let pmeta = fs::symlink_metadata(parent).map_err(|e| {
                    HotSwapError::DrainFailed(format!(
                        "stat socket parent '{}': {e}",
                        parent.display()
                    ))
                })?;
                if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
                    return Err(HotSwapError::DrainFailed(format!(
                        "socket parent '{}' is not a real directory",
                        parent.display()
                    )));
                }
                if pmeta.uid() != 0 && pmeta.uid() != euid {
                    return Err(HotSwapError::DrainFailed(format!(
                        "socket parent '{}' owned by untrusted uid {}",
                        parent.display(),
                        pmeta.uid()
                    )));
                }
                if (pmeta.mode() & 0o002) != 0 {
                    return Err(HotSwapError::DrainFailed(format!(
                        "socket parent '{}' must not be world-writable",
                        parent.display()
                    )));
                }
            }
        }

        Ok(())
    }

    fn connect(&self) -> Result<UnixStream, HotSwapError> {
        self.validate_socket()?;
        let stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            HotSwapError::DrainFailed(format!(
                "connect gpu hotswap socket '{}': {e}",
                self.socket_path.display()
            ))
        })?;
        stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT)).map_err(|e| {
            HotSwapError::DrainFailed(format!("set socket read timeout: {e}"))
        })?;
        stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT)).map_err(|e| {
            HotSwapError::DrainFailed(format!("set socket write timeout: {e}"))
        })?;
        Ok(stream)
    }
}

impl DrainOps for GpuHotswapDrainOps {
    fn drain(&self, _policy: &KmodPolicy, timeout_ms: u32) -> Result<(), HotSwapError> {
        let bounded_ms = clamp_kmod_timeout(timeout_ms);
        let deadline = Instant::now() + Duration::from_millis(u64::from(bounded_ms));

        let mut stream = self.connect()?;
        let mut status = rpc(&mut stream, HotswapCommand::Drain).map_err(HotSwapError::DrainFailed)?;

        while !status.quiesced {
            let now = Instant::now();
            if now >= deadline {
                return Err(HotSwapError::DrainTimedOut(bounded_ms));
            }
            let remaining = deadline.saturating_duration_since(now);
            let step = remaining.min(Duration::from_millis(QUIESCE_POLL_INTERVAL_MS));
            if !step.is_zero() {
                thread::sleep(step);
            }
            status = rpc(&mut stream, HotswapCommand::Status).map_err(HotSwapError::DrainFailed)?;
        }

        let detached =
            rpc(&mut stream, HotswapCommand::DetachTier3).map_err(HotSwapError::DrainFailed)?;
        if !detached.detached {
            return Err(HotSwapError::DrainFailed(
                "detach_tier3 returned ok but status.detached is false".into(),
            ));
        }
        Ok(())
    }

    fn quiesce(&self, _policy: &KmodPolicy) -> Result<(), HotSwapError> {
        let mut stream = self.connect()?;
        let status = rpc(&mut stream, HotswapCommand::Status).map_err(HotSwapError::DrainFailed)?;
        if !status.detached || !status.quiesced || status.inflight_tier3 != 0 {
            return Err(HotSwapError::DrainFailed(format!(
                "gpu backend not detached/quiesced before unload (detached={}, quiesced={}, inflight={})",
                status.detached, status.quiesced, status.inflight_tier3
            )));
        }
        Ok(())
    }

    fn certify(&self, _policy: &KmodPolicy) -> Result<(), HotSwapError> {
        let mut stream = self.connect().map_err(|e| HotSwapError::Command(e.to_string()))?;
        let status =
            rpc(&mut stream, HotswapCommand::AttachTier3).map_err(HotSwapError::Command)?;
        if status.detached {
            return Err(HotSwapError::Command(
                "attach_tier3 left Tier-3 backend detached".into(),
            ));
        }
        Ok(())
    }

    fn resume(&self, _policy: &KmodPolicy) -> Result<(), HotSwapError> {
        let mut stream = self.connect().map_err(|e| HotSwapError::Command(e.to_string()))?;
        let status = rpc(&mut stream, HotswapCommand::Resume).map_err(HotSwapError::Command)?;
        if status.drained || !status.active {
            return Err(HotSwapError::Command(
                "resume did not restore active Tier-3 routing".into(),
            ));
        }
        Ok(())
    }
}

fn validate_socket_path_syntax(path: &Path) -> Result<(), HotSwapError> {
    if path.as_os_str().is_empty() {
        return Err(HotSwapError::DrainFailed(
            "gpu hotswap socket path must not be empty".into(),
        ));
    }
    if !path.is_absolute() {
        return Err(HotSwapError::DrainFailed(format!(
            "gpu hotswap socket path '{}' must be absolute",
            path.display()
        )));
    }
    let s = path.to_str().ok_or_else(|| {
        HotSwapError::DrainFailed("gpu hotswap socket path must be valid UTF-8".into())
    })?;
    if s.bytes().any(|b| b == 0) {
        return Err(HotSwapError::DrainFailed(
            "gpu hotswap socket path contains NUL byte".into(),
        ));
    }
    if s.len() >= MAX_UNIX_SUN_PATH_BYTES {
        return Err(HotSwapError::DrainFailed(format!(
            "gpu hotswap socket path exceeds {MAX_UNIX_SUN_PATH_BYTES} bytes"
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(HotSwapError::DrainFailed(format!(
                "gpu hotswap socket path '{}' must not contain '..'",
                path.display()
            )));
        }
    }
    Ok(())
}

fn rpc(stream: &mut UnixStream, cmd: HotswapCommand) -> Result<GpuHotswapStatus, String> {
    write_framed_json(stream, &cmd).map_err(|e| format!("send gpu hotswap frame: {e}"))?;
    match read_framed_json::<HotswapResponse>(stream)
        .map_err(|e| format!("read gpu hotswap frame: {e}"))?
    {
        HotswapResponse::Ok { status } => Ok(status),
        HotswapResponse::Err { code, message } => {
            let safe_code = sanitize_text(&code, 64);
            let safe_msg = sanitize_text(&message, 512);
            Err(format!("gpu hotswap rejected ({safe_code}): {safe_msg}"))
        }
    }
}

fn sanitize_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for ch in raw.chars() {
        let safe = if ch.is_control() { ' ' } else { ch };
        if out.len() + safe.len_utf8() > max_bytes {
            break;
        }
        out.push(safe);
    }
    out
}

fn write_framed_json<T: Serialize>(w: &mut impl Write, value: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("serialize frame: {e}")))?;
    if payload.is_empty() || payload.len() > MAX_HOTSWAP_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "outgoing frame length {} outside 1..={MAX_HOTSWAP_FRAME_BYTES}",
                payload.len()
            ),
        ));
    }
    let hdr = (payload.len() as u32).to_le_bytes();
    w.write_all(&hdr)?;
    w.write_all(&payload)?;
    w.flush()
}

fn read_framed_json<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<T> {
    let mut hdr = [0u8; 4];
    r.read_exact(&mut hdr)?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_HOTSWAP_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("incoming frame length {len} outside 1..={MAX_HOTSWAP_FRAME_BYTES}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid json frame: {e}")))
}
