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
use peregrinus_bridge::{
    ForumMenuClient, FrescoBridge, FrescoBridgeConfig, SliceGuestMemory, TabulaClient,
};
use peregrinus_wire::{
    GuestMessage, WindowHeader, MAX_RECORD_BYTES, WINDOW_HEADER_LEN, WINDOW_MAGIC,
};

use crate::rootfs::{create_private_short_dir, PrivateDirGuard};

const MAX_UNIX_SOCK_PATH_BYTES: usize = 100;
const POLL_SLICE_MS: i32 = 10;

/// Optional clients and appearance settings for [`FenestraBridgeServer`] and
/// [`serve_stream_with_options`].
pub struct BridgeServerOptions {
    pub tabula: Option<TabulaClient>,
    pub forum_menu: Option<ForumMenuClient>,
    pub force_light_only: bool,
    pub push_initial_appearance: bool,
}

impl std::fmt::Debug for BridgeServerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeServerOptions")
            .field("has_tabula", &self.tabula.is_some())
            .field("has_forum_menu", &self.forum_menu.is_some())
            .field("force_light_only", &self.force_light_only)
            .field("push_initial_appearance", &self.push_initial_appearance)
            .finish()
    }
}

impl Default for BridgeServerOptions {
    fn default() -> Self {
        Self {
            tabula: None,
            forum_menu: None,
            force_light_only: false,
            push_initial_appearance: true,
        }
    }
}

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
        Self::start_with_forum_menu(overlay_base, fresco, tabula, None, config)
    }

    /// Start listening on a unique `AF_UNIX` socket with an optional `ForumMenuClient`
    /// attached to the underlying `FrescoBridge`.
    pub fn start_with_forum_menu(
        overlay_base: &Path,
        fresco: FrescoConn,
        tabula: Option<TabulaClient>,
        forum_menu: Option<ForumMenuClient>,
        config: FrescoBridgeConfig,
    ) -> Result<Self, String> {
        Self::start_with_options(
            overlay_base,
            fresco,
            config,
            BridgeServerOptions {
                tabula,
                forum_menu,
                ..BridgeServerOptions::default()
            },
        )
    }

    /// Start listening on a unique `AF_UNIX` socket with full [`BridgeServerOptions`].
    pub fn start_with_options(
        overlay_base: &Path,
        fresco: FrescoConn,
        config: FrescoBridgeConfig,
        options: BridgeServerOptions,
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
            .spawn(move || serve_listener(listener, fresco, config, options, thread_stop))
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

/// Read a 4-byte FEN1 stream/record prefix.
///
/// Returns `Ok(None)` only at a clean record boundary (`got == 0`) when the peer
/// closed cleanly (`Ok(0)`) or closed with unread host->guest bytes still queued
/// in its `AF_UNIX` receive buffer (`ConnectionReset`). Any partial prefix
/// (`got > 0`) fails closed.
fn read_prefix4_or_eof<R: Read>(r: &mut R) -> Result<Option<[u8; 4]>, io::Error> {
    let mut buf = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        let Some(dst) = buf.get_mut(got..) else {
            break;
        };
        match r.read(dst) {
            Ok(0) => {
                if got == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated FEN1 4-byte prefix",
                ));
            }
            Ok(n) => got = got.saturating_add(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if got == 0 && e.kind() == io::ErrorKind::ConnectionReset => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Some(buf))
}

fn read_preamble_or_first_message(stream: &mut UnixStream) -> Result<StreamPreamble, String> {
    let Some(first4) =
        read_prefix4_or_eof(stream).map_err(|e| format!("read FEN1 stream header: {e}"))?
    else {
        return Ok(StreamPreamble::Eof);
    };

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

/// Read the next framed FEN1 guest record, returning `Ok(None)` only on clean EOF
/// or record-boundary `ConnectionReset` (`got == 0`). Partial headers and mid-body
/// truncation or reset fail closed as `Err`.
fn read_next_guest_message(stream: &mut UnixStream) -> Result<Option<GuestMessage>, String> {
    let Some(len_buf) =
        read_prefix4_or_eof(stream).map_err(|e| format!("read FEN1 guest message: {e}"))?
    else {
        return Ok(None);
    };

    let mut chained = io::Cursor::new(len_buf).chain(stream);
    let msg = GuestMessage::read_from(&mut chained)
        .map_err(|e| format!("read FEN1 guest message: {e}"))?
        .ok_or_else(|| "read FEN1 guest message: unexpected EOF in record".to_string())?;
    Ok(Some(msg))
}

/// Serve a single connected FEN1 guest stream (either `WindowHeader`-prefixed
/// or raw-record `BEGIN`-prefixed) until EOF or `stop_flag`.
pub fn serve_stream(
    stream: UnixStream,
    fresco: FrescoConn,
    tabula: Option<TabulaClient>,
    config: FrescoBridgeConfig,
    stop_flag: &AtomicBool,
) -> Result<u64, String> {
    serve_stream_with_forum_menu(stream, fresco, tabula, None, config, stop_flag)
}

/// Serve a single connected FEN1 guest stream with an optional `ForumMenuClient`
/// attached to the underlying `FrescoBridge`.
pub fn serve_stream_with_forum_menu(
    stream: UnixStream,
    fresco: FrescoConn,
    tabula: Option<TabulaClient>,
    forum_menu: Option<ForumMenuClient>,
    config: FrescoBridgeConfig,
    stop_flag: &AtomicBool,
) -> Result<u64, String> {
    serve_stream_with_options(
        stream,
        fresco,
        config,
        BridgeServerOptions {
            tabula,
            forum_menu,
            ..BridgeServerOptions::default()
        },
        stop_flag,
    )
}

/// Serve a single connected FEN1 guest stream with full [`BridgeServerOptions`].
pub fn serve_stream_with_options(
    mut stream: UnixStream,
    fresco: FrescoConn,
    config: FrescoBridgeConfig,
    options: BridgeServerOptions,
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

    let mut writer = stream
        .try_clone()
        .map_err(|e| format!("clone FEN1 writer stream: {e}"))?;
    let mut bridge = FrescoBridge::new(fresco, config);
    if let Some(tab) = options.tabula {
        bridge.set_tabula(tab);
    }
    if let Some(fm) = options.forum_menu {
        bridge.set_forum_menu(fm);
    }
    bridge.set_force_light_only(options.force_light_only);

    // Push connect-time `TAG_APPEARANCE` (0x84) before waiting for guest bytes so FEN1 v2
    // clients can discover host features (`FEATURE_SCENE_V2`, `FEATURE_APP_MENU`, ...) prior
    // to presenting Frame 1. If the guest already closed its socket after writing buffered
    // frames, ignore `guest_gone` here and still drain those buffered frames below.
    if options.push_initial_appearance {
        match bridge.push_initial_appearance(&mut writer) {
            Ok(_) => {}
            Err(e) if guest_gone(&e) => {}
            Err(e) => return Err(format!("push initial FEN1 appearance: {e}")),
        }
    }

    loop {
        match poll_readable(stream.as_raw_fd(), stop_flag)? {
            PollState::Readable => break,
            PollState::Idle => {
                if options.push_initial_appearance {
                    match bridge.poll_fresco_events(&mut writer, Instant::now()) {
                        Ok(_) => {}
                        Err(e) if guest_gone(&e) => break,
                        Err(e) => return Err(format!("poll frescod events: {e}")),
                    }
                }
            }
            PollState::Stopped => return Ok(0),
        }
    }

    let first_msg = match read_preamble_or_first_message(&mut stream)? {
        StreamPreamble::Eof => return Ok(0),
        StreamPreamble::WindowHeader => None,
        StreamPreamble::FirstMessage(msg) => Some(msg),
    };

    let mem = SliceGuestMemory::default();
    let mut records = 0u64;

    if let Some(msg) = first_msg {
        records = records.saturating_add(1);
        match bridge.handle_guest_message(msg, &mem, Some(&mut writer), Instant::now()) {
            Ok(_) => {}
            Err(e) if guest_gone(&e) => return Ok(records),
            Err(e) => return Err(format!("handle FEN1 guest message: {e}")),
        }
        if !bridge.has_active_frame() {
            match bridge.poll_fresco_events(&mut writer, Instant::now()) {
                Ok(_) => {}
                Err(e) if guest_gone(&e) => return Ok(records),
                Err(e) => return Err(format!("poll frescod events: {e}")),
            }
        }
    }

    loop {
        if !bridge.has_active_frame() {
            match bridge.poll_fresco_events(&mut writer, Instant::now()) {
                Ok(_) => {}
                Err(e) if guest_gone(&e) => break,
                Err(e) => return Err(format!("poll frescod events: {e}")),
            }
        }

        match poll_readable(stream.as_raw_fd(), stop_flag)? {
            PollState::Stopped => break,
            PollState::Idle => continue,
            PollState::Readable => {}
        }

        let Some(msg) = read_next_guest_message(&mut stream)? else {
            break;
        };
        records = records.saturating_add(1);
        match bridge.handle_guest_message(msg, &mem, Some(&mut writer), Instant::now()) {
            Ok(_) => {}
            Err(e) if guest_gone(&e) => break,
            Err(e) => return Err(format!("handle FEN1 guest message: {e}")),
        }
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
    config: FrescoBridgeConfig,
    options: BridgeServerOptions,
    stop_flag: Arc<AtomicBool>,
) -> Result<u64, String> {
    let Some(stream) = accept_until_stop(&listener, &stop_flag)? else {
        return Ok(0);
    };
    serve_stream_with_options(stream, fresco, config, options, &stop_flag)
}

#[cfg(test)]
mod tests {
    use super::read_prefix4_or_eof;
    use std::collections::VecDeque;
    use std::io::{self, Read};

    struct ScriptedReader {
        steps: VecDeque<io::Result<Vec<u8>>>,
    }

    impl ScriptedReader {
        fn new(steps: Vec<io::Result<Vec<u8>>>) -> Self {
            Self {
                steps: steps.into(),
            }
        }
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    if let Some(dst) = buf.get_mut(..n) {
                        if let Some(src) = bytes.get(..n) {
                            dst.copy_from_slice(src);
                        }
                    }
                    Ok(n)
                }
                Some(Err(e)) => Err(e),
                None => Ok(0),
            }
        }
    }

    #[test]
    fn read_prefix4_or_eof_handles_clean_eof_connreset_eintr_and_truncation() {
        // Clean EOF at record boundary -> Ok(None).
        let mut r = ScriptedReader::new(vec![Ok(vec![])]);
        assert_eq!(read_prefix4_or_eof(&mut r).unwrap(), None);

        // EINTR at got == 0 followed by ConnectionReset -> Ok(None).
        let mut r = ScriptedReader::new(vec![
            Err(io::Error::new(io::ErrorKind::Interrupted, "eintr")),
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset")),
        ]);
        assert_eq!(read_prefix4_or_eof(&mut r).unwrap(), None);

        // Split 1-byte reads interleaved with EINTR -> Ok(Some([1, 2, 3, 4])).
        let mut r = ScriptedReader::new(vec![
            Err(io::Error::new(io::ErrorKind::Interrupted, "eintr")),
            Ok(vec![1]),
            Err(io::Error::new(io::ErrorKind::Interrupted, "eintr")),
            Ok(vec![2]),
            Ok(vec![3]),
            Ok(vec![4]),
        ]);
        assert_eq!(read_prefix4_or_eof(&mut r).unwrap(), Some([1, 2, 3, 4]));

        // Partial 2-byte prefix followed by ConnectionReset -> Err(ConnectionReset).
        let mut r = ScriptedReader::new(vec![
            Ok(vec![0x05, 0x00]),
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset")),
        ]);
        let err = read_prefix4_or_eof(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);

        // Partial 2-byte prefix followed by EOF -> Err(UnexpectedEof).
        let mut r = ScriptedReader::new(vec![Ok(vec![0x05, 0x00]), Ok(vec![])]);
        let err = read_prefix4_or_eof(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // Stalled peer (WouldBlock / TimedOut) at got == 0 -> strictly Err.
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
            let mut r = ScriptedReader::new(vec![Err(io::Error::new(kind, "stall"))]);
            let err = read_prefix4_or_eof(&mut r).unwrap_err();
            assert_eq!(err.kind(), kind);
        }
    }
}

