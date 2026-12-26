//! Private `AF_UNIX` `FEN1` listener hosting `peregrinus-bridge` for GUI guests
//! (e.g. `vaahana-engine` with `VAAHANA_FENESTRA_SOCK`).

use std::fs::{self, Permissions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use fresco_client::Connection as FrescoConn;
use peregrinus_bridge::{FrescoBridge, FrescoBridgeConfig, SliceGuestMemory, TabulaClient};
use peregrinus_wire::{
    GuestMessage, WindowHeader, MAX_RECORD_BYTES, WINDOW_HEADER_LEN, WINDOW_MAGIC,
};

use crate::rootfs::{create_private_short_dir, PrivateDirGuard};

const MAX_UNIX_SOCK_PATH_BYTES: usize = 100;
const POLL_SLICE_MS: i32 = 10;

/// Running `FEN1` Unix-socket bridge server bound inside a private `0700` overlay directory.
pub struct FenestraBridgeServer {
    _sock_dir: PrivateDirGuard,
    sock_path: PathBuf,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<u64, String>>>,
}

impl FenestraBridgeServer {
    /// Start listening on a unique `AF_UNIX` socket inside a fresh `0700` directory
    /// under `overlay_base`.
    pub fn start(
        overlay_base: &Path,
        fresco: FrescoConn,
        tabula: Option<TabulaClient>,
        config: FrescoBridgeConfig,
    ) -> Result<Self, String> {
        let sock_dir = create_private_short_dir(overlay_base, "pg")
            .map_err(|e| format!("create private socket dir: {e}"))?;
        let sock_path = sock_dir.path().join("f.sock");
        if sock_path.as_os_str().len() >= MAX_UNIX_SOCK_PATH_BYTES {
            return Err(format!(
                "socket path {} exceeds AF_UNIX sun_path limit ({MAX_UNIX_SOCK_PATH_BYTES} bytes)",
                sock_path.display()
            ));
        }

        let listener = UnixListener::bind(&sock_path)
            .map_err(|e| format!("bind FEN1 socket {}: {e}", sock_path.display()))?;
        fs::set_permissions(&sock_path, Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod FEN1 socket {}: {e}", sock_path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking on FEN1 listener: {e}"))?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop_flag);
        let handle = thread::Builder::new()
            .name("peregrinus-fen1-bridge".into())
            .spawn(move || serve_listener(listener, fresco, tabula, config, thread_stop))
            .map_err(|e| format!("spawn FEN1 bridge thread: {e}"))?;

        Ok(Self {
            _sock_dir: sock_dir,
            sock_path,
            stop_flag,
            handle: Some(handle),
        })
    }

    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    /// Signal the bridge thread to stop and join it cleanly.
    pub fn finish(mut self) -> Result<u64, String> {
        self.stop_flag.store(true, Ordering::Release);
        match self.handle.take() {
            Some(h) => h
                .join()
                .map_err(|_| "FEN1 bridge thread panicked".to_string())?,
            None => Ok(0),
        }
    }
}

impl Drop for FenestraBridgeServer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub(crate) enum PollState {
    Readable,
    Idle,
    Stopped,
}

pub(crate) fn poll_readable(fd: libc::c_int, stop_flag: &AtomicBool) -> Result<PollState, String> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let timeout = if stop_flag.load(Ordering::Acquire) {
            0
        } else {
            POLL_SLICE_MS
        };
        // SAFETY: `pfd` is a valid stack-allocated `libc::pollfd` of length 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll FEN1 stream: {err}"));
        }
        if rc > 0 {
            return Ok(PollState::Readable);
        }
        if stop_flag.load(Ordering::Acquire) {
            return Ok(PollState::Stopped);
        }
        return Ok(PollState::Idle);
    }
}

pub(crate) fn accept_until_stop(
    listener: &UnixListener,
    stop_flag: &AtomicBool,
) -> Result<Option<UnixStream>, String> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(Some(stream)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if stop_flag.load(Ordering::Acquire) {
                    return Ok(None);
                }
                if matches!(
                    poll_readable(listener.as_raw_fd(), stop_flag)?,
                    PollState::Stopped
                ) {
                    // One final non-blocking accept check in case client connected right before stop.
                    return match listener.accept() {
                        Ok((stream, _)) => Ok(Some(stream)),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                        Err(e) => Err(format!("accept FEN1 guest connection: {e}")),
                    };
                }
            }
            Err(e) => return Err(format!("accept FEN1 guest connection: {e}")),
        }
    }
}

enum StreamPreamble {
    Eof,
    WindowHeader,
    FirstMessage(GuestMessage),
}

fn read_preamble_or_first_message(stream: &mut UnixStream) -> Result<StreamPreamble, String> {
    let mut first4 = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        match stream.read(&mut first4[got..]) {
            Ok(0) => {
                if got == 0 {
                    return Ok(StreamPreamble::Eof);
                }
                return Err("truncated FEN1 stream header".to_string());
            }
            Ok(n) => got = got.saturating_add(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read FEN1 stream header: {e}")),
        }
    }

    let first4_u32 = u32::from_le_bytes(first4);
    if first4_u32 == WINDOW_MAGIC {
        let mut hdr_buf = [0u8; WINDOW_HEADER_LEN];
        hdr_buf[..4].copy_from_slice(&first4);
        stream
            .read_exact(&mut hdr_buf[4..])
            .map_err(|e| format!("read FEN1 window header: {e}"))?;
        let _hdr = WindowHeader::decode(&hdr_buf)
            .map_err(|e| format!("read FEN1 window header: {e}"))?;
        return Ok(StreamPreamble::WindowHeader);
    }

    let first_len =
        usize::try_from(first4_u32).map_err(|_| "FEN1 record length overflow".to_string())?;
    if first_len == 0 || first_len > MAX_RECORD_BYTES {
        return Err(format!(
            "invalid FEN1 first record length {first_len} (expected WINDOW_MAGIC or 1..={MAX_RECORD_BYTES})"
        ));
    }

    let mut chained = io::Cursor::new(first4).chain(stream);
    let msg = GuestMessage::read_from(&mut chained)
        .map_err(|e| format!("read first FEN1 guest message: {e}"))?
        .ok_or_else(|| "unexpected EOF in first FEN1 guest message".to_string())?;
    Ok(StreamPreamble::FirstMessage(msg))
}

/// Serve a single connected FEN1 guest stream (either `WindowHeader`-prefixed
/// or raw-record `BEGIN`-prefixed) until EOF or `stop_flag`.
pub fn serve_stream(
    mut stream: UnixStream,
    fresco: FrescoConn,
    tabula: Option<TabulaClient>,
    config: FrescoBridgeConfig,
    stop_flag: &AtomicBool,
) -> Result<u64, String> {
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("set blocking on FEN1 stream: {e}"))?;
    if let Err(e) = stream.set_read_timeout(Some(Duration::from_secs(5))) {
        // macOS XNU returns EINVAL if the peer already closed the UnixStream before setsockopt.
        if !(cfg!(target_os = "macos") && e.kind() == io::ErrorKind::InvalidInput) {
            return Err(format!("set read timeout on FEN1 stream: {e}"));
        }
    }
    if let Err(e) = stream.set_write_timeout(Some(Duration::from_secs(5))) {
        if !(cfg!(target_os = "macos") && e.kind() == io::ErrorKind::InvalidInput) {
            return Err(format!("set write timeout on FEN1 stream: {e}"));
        }
    }

    loop {
        match poll_readable(stream.as_raw_fd(), stop_flag)? {
            PollState::Readable => break,
            PollState::Idle => continue,
            PollState::Stopped => return Ok(0),
        }
    }

    let first_msg = match read_preamble_or_first_message(&mut stream)? {
        StreamPreamble::Eof => return Ok(0),
        StreamPreamble::WindowHeader => None,
        StreamPreamble::FirstMessage(msg) => Some(msg),
    };

    let mut writer = stream
        .try_clone()
        .map_err(|e| format!("clone FEN1 writer stream: {e}"))?;
    let mut bridge = FrescoBridge::new(fresco, config);
    if let Some(tab) = tabula {
        bridge.set_tabula(tab);
    }
    let mem = SliceGuestMemory::default();
    let mut records = 0u64;

    if let Some(msg) = first_msg {
        records = records.saturating_add(1);
        match bridge.handle_guest_message(msg, &mem, Some(&mut writer), Instant::now()) {
            Ok(_) => {}
            Err(e) if guest_gone(&e) => return Ok(records),
            Err(e) => return Err(format!("handle FEN1 guest message: {e}")),
        }
        let _ = bridge.poll_fresco_events(&mut writer, Instant::now());
    }

    loop {
        bridge
            .poll_fresco_events(&mut writer, Instant::now())
            .map_err(|e| format!("poll frescod events: {e}"))?;

        match poll_readable(stream.as_raw_fd(), stop_flag)? {
            PollState::Stopped => break,
            PollState::Idle => continue,
            PollState::Readable => {}
        }

        let msg = match GuestMessage::read_from(&mut stream) {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => return Err(format!("read FEN1 guest message: {e}")),
        };
        records = records.saturating_add(1);
        match bridge.handle_guest_message(msg, &mem, Some(&mut writer), Instant::now()) {
            Ok(_) => {}
            Err(e) if guest_gone(&e) => break,
            Err(e) => return Err(format!("handle FEN1 guest message: {e}")),
        }
        let _ = bridge.poll_fresco_events(&mut writer, Instant::now());
    }

    Ok(records)
}

/// The reply to a guest record met a socket the guest had already closed: the program exited
/// with its last frame unacknowledged. That ends the stream as end-of-file does; it is not a
/// failure of the bridge. Only the FEN1 side counts: `Wire` errors come from the guest's
/// socket, while frescod's connection fails as `BridgeError::Io` and stays an error.
fn guest_gone(e: &peregrinus_bridge::BridgeError) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
    matches!(e, peregrinus_bridge::BridgeError::Wire(peregrinus_wire::WireError::Io(io))
        if matches!(io.kind(), BrokenPipe | ConnectionReset))
}

fn serve_listener(
    listener: UnixListener,
    fresco: FrescoConn,
    tabula: Option<TabulaClient>,
    config: FrescoBridgeConfig,
    stop_flag: Arc<AtomicBool>,
) -> Result<u64, String> {
    let Some(stream) = accept_until_stop(&listener, &stop_flag)? else {
        return Ok(0);
    };
    serve_stream(stream, fresco, tabula, config, &stop_flag)
}
