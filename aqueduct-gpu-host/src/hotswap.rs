//! GPU hot-swap Protocol A (`Drain -> Quiesce -> Detach -> Attach -> Re-Certify -> Resume`)
//! and its bounded Unix-domain control endpoint (`docs/spec/gpu-driver-hotswap.md`).
//!
//! The control server accepts framed JSON commands (capped at [`MAX_FRAME_BYTES`])
//! from authorized local peers (`uid == 0` or same `euid`) and drives Protocol A
//! transitions on a [`RoutingBackend`].

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::backend::Backend;
use crate::routing_backend::RoutingBackend;

/// Maximum wire frame size (in bytes) accepted by the hot-swap control socket.
/// Frames declaring a larger or zero length are rejected before allocation.
pub const MAX_FRAME_BYTES: usize = 4096;

/// Read/write timeout applied to each accepted control client connection so a
/// stalled peer cannot wedge the control thread.
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of concurrent control-socket client threads.
const MAX_CONCURRENT_CLIENTS: usize = 16;

/// Coarse Protocol A lifecycle state of [`RoutingBackend`]'s Tier-3 slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotswapState {
    /// Normal operation: Tier-3 is attached and eligible surfaces may migrate to Tier-3.
    Active,
    /// Drain override is active, waiting for in-flight Tier-3 work to retire.
    Draining,
    /// Drain override is active, zero Tier-3 ops are in flight, and all active
    /// surfaces are pinned to Tier-2; safe to call `detach_tier3`.
    Quiesced,
    /// Tier-3 backend has been detached; Tier-2 serves all surfaces seamlessly.
    Detached,
}

/// Observable snapshot of [`RoutingBackend`]'s Protocol A hot-swap state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotswapStatus {
    /// Coarse lifecycle state.
    pub state: HotswapState,
    /// `true` when Tier-3 is attached and the drain override is lifted.
    pub active: bool,
    /// `true` when the drain override is active (all surfaces forced to Tier-2).
    pub drained: bool,
    /// `true` when no Tier-3 backend handle is currently attached.
    pub detached: bool,
    /// `true` iff drain override is active, zero Tier-3 work is in flight, and
    /// all active surfaces are pinned to Tier-2.
    pub quiesced: bool,
    /// Number of Tier-3 submissions, probes, or readbacks currently in flight.
    pub inflight_tier3: u64,
    /// Number of tracked pipelines currently [`Certification::Certified`](crate::certify::Certification::Certified).
    pub certified_count: usize,
    /// Number of tracked pipelines currently [`Certification::Failed`](crate::certify::Certification::Failed).
    pub failed_count: usize,
    /// Monotonic Tier-3 attachment generation (`0` for the initial backend, `+1` per `attach_tier3`).
    pub generation: u64,
}

/// Errors returned by Protocol A hot-swap state transitions.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HotswapError {
    /// Cannot detach Tier-3 because drain is not active or Tier-3 work is still in flight.
    #[error("Tier-3 backend is not quiesced")]
    NotQuiesced,
    /// Cannot detach Tier-3 because no Tier-3 backend is currently attached.
    #[error("Tier-3 backend is already detached")]
    AlreadyDetached,
    /// Cannot attach a fresh Tier-3 backend before detaching the incumbent one.
    #[error("Tier-3 backend is still attached; detach before re-attaching")]
    AlreadyAttached,
    /// Cannot resume Tier-3 routing while no Tier-3 backend is attached.
    #[error("no Tier-3 backend is attached")]
    NoTier3Attached,
}

impl HotswapError {
    /// Stable machine-readable error code for control-socket responses.
    pub fn code(&self) -> &'static str {
        match self {
            HotswapError::NotQuiesced => "not_quiesced",
            HotswapError::AlreadyDetached => "already_detached",
            HotswapError::AlreadyAttached => "already_attached",
            HotswapError::NoTier3Attached => "no_tier3_attached",
        }
    }
}

/// Validated commands accepted by the hot-swap Unix control socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HotswapCommand {
    /// Query current [`HotswapStatus`].
    Status,
    /// Force all active surfaces to Tier-2 and avoid new Tier-3 submissions.
    Drain,
    /// Fail-closed detach of the Tier-3 backend (requires quiesced state).
    DetachTier3,
    /// Re-attach a fresh Tier-3 backend via the server's registered factory hook.
    AttachTier3,
    /// Lift the drain override so newly re-certified pipelines can migrate back to Tier-3.
    Resume,
}

/// Response returned by the hot-swap Unix control socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HotswapResponse {
    /// Command succeeded; carries the post-command [`HotswapStatus`].
    Ok {
        /// Updated hot-swap status.
        status: HotswapStatus,
    },
    /// Command rejected or invalid.
    Err {
        /// Machine-readable error code.
        code: String,
        /// Human-readable error detail.
        message: String,
    },
}

/// Factory hook invoked by the control server's `attach_tier3` command to open
/// a fresh Tier-3 backend after `kldload` / driver reload.
pub type Tier3AttachHook = Arc<dyn Fn() -> Result<Arc<dyn Backend>, String> + Send + Sync>;

/// Box-returning factory hook accepted by [`HotswapControlServer::with_attach_factory`].
pub type Tier3BackendFactory = Arc<dyn Fn() -> Result<Box<dyn Backend>, String> + Send + Sync>;

/// Bounded Unix-domain control server for [`RoutingBackend`] Protocol A operations.
///
/// Each incoming frame is length-prefixed (`u32` LE) and rejected before
/// allocation if `len == 0 || len > MAX_FRAME_BYTES`. Connections are gated by
/// `getpeereid`/`SO_PEERCRED` (`uid == 0 || uid == geteuid()`).
pub struct HotswapControlServer {
    socket_path: PathBuf,
    listener: UnixListener,
    routing: Arc<RoutingBackend>,
    attach_hook: Option<Tier3AttachHook>,
}

impl HotswapControlServer {
    /// Bind a control listener at `socket_path` with mode `0o600`.
    /// Fails if a file already exists at `socket_path` (no blind unlink in shared dirs).
    pub fn bind(socket_path: impl AsRef<Path>, routing: Arc<RoutingBackend>) -> io::Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        let listener = UnixListener::bind(&socket_path)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            socket_path,
            listener,
            routing,
            attach_hook: None,
        })
    }

    /// Attach a Tier-3 backend re-open hook used when [`HotswapCommand::AttachTier3`]
    /// arrives on the control socket.
    pub fn with_attach_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn Backend>, String> + Send + Sync + 'static,
    {
        self.attach_hook = Some(Arc::new(hook));
        self
    }

    /// Register an injectable Tier-3 backend factory (`Box<dyn Backend>`) used when
    /// [`HotswapCommand::AttachTier3`] arrives on the control socket.
    pub fn with_attach_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<Box<dyn Backend>, String> + Send + Sync + 'static,
    {
        self.attach_hook = Some(Arc::new(move || factory().map(Arc::from)));
        self
    }

    /// Socket path this control server is bound to.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Spawn the control loop on a dedicated background thread and return an
    /// owning handle that shuts the server down cleanly on [`Drop`].
    pub fn spawn(self) -> io::Result<HotswapControlHandle> {
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let socket_path = self.socket_path.clone();

        let ctx = Arc::new(ControlContext {
            routing: Arc::clone(&self.routing),
            attach_hook: self.attach_hook.clone(),
            shutdown: Arc::clone(&shutdown),
            wake_rx,
        });

        let thread = thread::Builder::new()
            .name("aqueduct-gpu-hotswap-ctl".to_string())
            .spawn(move || {
                self.run_loop(ctx);
            })?;

        Ok(HotswapControlHandle {
            socket_path,
            shutdown,
            wake_tx: Some(wake_tx),
            thread: Some(thread),
        })
    }

    fn run_loop(self, ctx: Arc<ControlContext>) {
        let owner_uid = geteuid();
        let listener_fd = self.listener.as_raw_fd();
        let wake_fd = ctx.wake_rx.as_raw_fd();
        let mut workers: Vec<JoinHandle<()>> = Vec::new();

        while !ctx.shutdown.load(Ordering::Acquire) {
            let mut fds = [
                libc::pollfd {
                    fd: listener_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` points to a valid 2-element array for the call duration.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("hotswap control poll error: {err}");
                break;
            }
            if ctx.shutdown.load(Ordering::Acquire)
                || (fds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0
            {
                break;
            }
            if (fds[0].revents & libc::POLLIN) != 0 {
                loop {
                    if ctx.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    match self.listener.accept() {
                        Ok((stream, _)) => {
                            if let Err(e) = stream.set_nonblocking(false) {
                                log::warn!("hotswap control set_nonblocking: {e}");
                                continue;
                            }
                            if !is_authorized_peer(&stream, owner_uid) {
                                continue;
                            }
                            workers.retain(|h| !h.is_finished());
                            if workers.len() >= MAX_CONCURRENT_CLIENTS {
                                log::warn!(
                                    "hotswap control: too many concurrent clients ({}); dropping peer",
                                    workers.len()
                                );
                                continue;
                            }
                            let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
                            let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));
                            let c = Arc::clone(&ctx);
                            if let Ok(h) = thread::Builder::new()
                                .name("aqueduct-gpu-hotswap-cli".to_string())
                                .spawn(move || handle_client(stream, &c))
                            {
                                workers.push(h);
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => {
                            log::warn!("hotswap control accept error: {e}");
                            ctx.shutdown.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            }
        }
        for w in workers {
            let _ = w.join();
        }
        // `self` is dropped here, unlinking `self.socket_path`.
    }
}

struct ControlContext {
    routing: Arc<RoutingBackend>,
    attach_hook: Option<Tier3AttachHook>,
    shutdown: Arc<AtomicBool>,
    wake_rx: UnixStream,
}

fn handle_client(mut stream: UnixStream, ctx: &ControlContext) {
    let stream_fd = stream.as_raw_fd();
    let wake_fd = ctx.wake_rx.as_raw_fd();

    while !ctx.shutdown.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd {
                fd: stream_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to a valid 2-element array for the call duration.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, CLIENT_IO_TIMEOUT.as_millis() as i32) };
        if rc <= 0 {
            break;
        }
        if ctx.shutdown.load(Ordering::Acquire)
            || (fds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0
        {
            break;
        }
        let cmd = match read_framed_json::<HotswapCommand>(&mut stream) {
            Ok(Some(cmd)) => cmd,
            Ok(None) => break, // clean EOF
            Err(e) => {
                if e.kind() == ErrorKind::InvalidData {
                    let _ = write_framed_json(
                        &mut stream,
                        &HotswapResponse::Err {
                            code: "invalid_frame".to_string(),
                            message: e.to_string(),
                        },
                    );
                }
                break;
            }
        };
        let resp = dispatch_command(ctx, cmd);
        if write_framed_json(&mut stream, &resp).is_err() {
            break;
        }
    }
}

fn dispatch_command(ctx: &ControlContext, cmd: HotswapCommand) -> HotswapResponse {
    match cmd {
        HotswapCommand::Status => HotswapResponse::Ok {
            status: ctx.routing.hotswap_status(),
        },
        HotswapCommand::Drain => {
            let _ = ctx.routing.drain_to_home();
            HotswapResponse::Ok {
                status: ctx.routing.hotswap_status(),
            }
        }
        HotswapCommand::DetachTier3 => match ctx.routing.detach_tier3() {
            Ok(()) => HotswapResponse::Ok {
                status: ctx.routing.hotswap_status(),
            },
            Err(e) => HotswapResponse::Err {
                code: e.code().to_string(),
                message: e.to_string(),
            },
        },
        HotswapCommand::AttachTier3 => {
            let Some(ref hook) = ctx.attach_hook else {
                return HotswapResponse::Err {
                    code: "no_attach_hook".to_string(),
                    message: "no tier-3 factory configured".to_string(),
                };
            };
            match hook() {
                Ok(new_t3) => match ctx.routing.attach_tier3_arc(new_t3) {
                    Ok(()) => HotswapResponse::Ok {
                        status: ctx.routing.hotswap_status(),
                    },
                    Err(e) => HotswapResponse::Err {
                        code: e.code().to_string(),
                        message: bound_error_message(&e.to_string()),
                    },
                },
                Err(msg) => HotswapResponse::Err {
                    code: "attach_failed".to_string(),
                    message: bound_error_message(&msg),
                },
            }
        }
        HotswapCommand::Resume => match ctx.routing.resume_routing() {
            Ok(()) => HotswapResponse::Ok {
                status: ctx.routing.hotswap_status(),
            },
            Err(e) => HotswapResponse::Err {
                code: e.code().to_string(),
                message: e.to_string(),
            },
        },
    }
}

impl Drop for HotswapControlServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Handle to a running [`HotswapControlServer`] background thread.
///
/// Signals shutdown, wakes the poll loop, joins the worker thread, and removes
/// the bound socket file when dropped (or explicitly via [`Self::shutdown`]).
pub struct HotswapControlHandle {
    socket_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    wake_tx: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl HotswapControlHandle {
    /// Path of the bound Unix control socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Stop the control server and wait for the background thread to exit.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(mut tx) = self.wake_tx.take() {
            let _ = tx.write_all(&[1]);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for HotswapControlHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Synchronous client for the bounded hot-swap Unix control socket.
pub struct HotswapClient {
    stream: UnixStream,
}

impl HotswapClient {
    /// Connect to a running [`HotswapControlServer`] at `socket_path`.
    pub fn connect(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        let stream = UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT))?;
        stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT))?;
        Ok(Self { stream })
    }

    /// Send a validated [`HotswapCommand`] and read the bounded [`HotswapResponse`].
    pub fn send(&mut self, cmd: HotswapCommand) -> io::Result<HotswapResponse> {
        write_framed_json(&mut self.stream, &cmd)?;
        read_framed_json(&mut self.stream)?.ok_or_else(|| {
            io::Error::new(ErrorKind::UnexpectedEof, "control server closed connection")
        })
    }

    /// Query [`HotswapCommand::Status`].
    pub fn status(&mut self) -> io::Result<HotswapResponse> {
        self.send(HotswapCommand::Status)
    }

    /// Request [`HotswapCommand::Drain`].
    pub fn drain(&mut self) -> io::Result<HotswapResponse> {
        self.send(HotswapCommand::Drain)
    }

    /// Request [`HotswapCommand::DetachTier3`].
    pub fn detach_tier3(&mut self) -> io::Result<HotswapResponse> {
        self.send(HotswapCommand::DetachTier3)
    }

    /// Request [`HotswapCommand::AttachTier3`].
    pub fn attach_tier3(&mut self) -> io::Result<HotswapResponse> {
        self.send(HotswapCommand::AttachTier3)
    }

    /// Request [`HotswapCommand::Resume`].
    pub fn resume(&mut self) -> io::Result<HotswapResponse> {
        self.send(HotswapCommand::Resume)
    }
}

fn bound_error_message(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(1024));
    for ch in raw.chars() {
        let safe = if ch.is_control() { ' ' } else { ch };
        if out.len() + safe.len_utf8() > 1024 {
            break;
        }
        out.push(safe);
    }
    out
}

fn geteuid() -> u32 {
    // SAFETY: `geteuid()` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

fn is_authorized_peer(stream: &UnixStream, owner_uid: u32) -> bool {
    match crate::broker::peer_uid(stream) {
        Some(uid) if uid == 0 || uid == owner_uid => true,
        other => {
            log::warn!(
                "hotswap: refused unauthorized control peer uid {other:?} (owner={owner_uid})"
            );
            false
        }
    }
}

/// Read one length-prefixed JSON frame (`<= MAX_FRAME_BYTES`).
/// Returns `Ok(None)` on clean EOF before the 4-byte header.
fn read_framed_json<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<Option<T>> {
    let mut hdr = [0u8; 4];
    match r.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame length {len} outside 1..={MAX_FRAME_BYTES}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("invalid json frame: {e}")))
}

/// Write one length-prefixed JSON frame (`<= MAX_FRAME_BYTES`).
fn write_framed_json<T: Serialize>(w: &mut impl Write, value: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("serialize frame: {e}")))?;
    if payload.is_empty() || payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "outgoing frame length {} outside 1..={MAX_FRAME_BYTES}",
                payload.len()
            ),
        ));
    }
    let hdr = (payload.len() as u32).to_le_bytes();
    w.write_all(&hdr)?;
    w.write_all(&payload)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn oversized_frame_is_rejected_before_allocation() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        wire.extend_from_slice(&[b'x'; 16]);
        let mut cur = Cursor::new(wire);
        let err = read_framed_json::<HotswapCommand>(&mut cur).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn zero_length_frame_is_rejected() {
        let mut cur = Cursor::new(0u32.to_le_bytes());
        let err = read_framed_json::<HotswapCommand>(&mut cur).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn unknown_command_is_rejected() {
        let payload = br#"{"cmd":"rm_rf"}"#;
        let mut wire = Vec::new();
        wire.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        wire.extend_from_slice(payload);
        let mut cur = Cursor::new(wire);
        let err = read_framed_json::<HotswapCommand>(&mut cur).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn peer_uid_authorizes_owner_and_root_only() {
        let (a, _b) = UnixStream::pair().unwrap();
        let me = geteuid();
        assert!(is_authorized_peer(&a, me));
        if me != 0 {
            assert!(!is_authorized_peer(&a, me.wrapping_add(1)));
        }
    }
}
