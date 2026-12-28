//! Forum bar app-menu client (`forum-status.sock`, `ToStatus::SetAppMenu` <->
//! `FromStatus::AppMenuPicked`).
//!
//! Connects persistently to `forum-wm`'s status socket (best-effort) so focused
//! foreign GUI apps can publish top-level menus in `forum-bar` and receive
//! non-blocking `(menu, index)` picks. If the socket is absent, refused, or
//! denied by `forum-wm`, the client degrades cleanly to unavailable so the
//! guest falls back to an in-window Atrium menu bar.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use forum_ctl::{FromStatus, StatusEntry, ToStatus};
use peregrinus_wire::{AppMenuItem, AppMenuMessage};

/// Maximum incoming `FromStatus` frames drained in a single `poll_picked()` call.
const MAX_FRAMES_PER_POLL: usize = 64;
/// Maximum `read(2)` syscalls issued in a single `poll_picked()` call.
const MAX_READ_CALLS_PER_POLL: usize = 512;
/// Maximum consecutive `EINTR` retries before yielding or failing a bounded I/O loop.
const MAX_EINTR_RETRIES: usize = 16;
/// Bounded wall-clock wait for non-blocking writes on a congested `AF_UNIX` peer.
const MAX_WRITE_WAIT: Duration = Duration::from_millis(250);
/// Maximum `WouldBlock` iterations allowed during a single frame write.
const MAX_WRITE_WOULD_BLOCK_ITERS: usize = 256;
/// Incremental read chunk size; prevents upfront 1 MiB allocations on hostile length prefixes.
const READ_CHUNK_BYTES: usize = 4096;

#[derive(Debug)]
enum ReadState {
    Header { buf: [u8; 4], filled: usize },
    Body { expected: usize, buf: Vec<u8> },
}

enum FrameRead {
    Complete(Vec<u8>),
    WouldBlock,
    CleanEof,
}

/// Resolve the Forum status-item socket path (`$FORUM_STATUS_SOCKET` -> jailed path -> dev fallback).
pub fn default_socket_path() -> PathBuf {
    forum_ctl::status_socket_path()
}

/// Persistent client for publishing focused application menus to `forum-bar` via `forum-wm`.
#[derive(Debug)]
pub struct ForumMenuClient {
    stream: UnixStream,
    path: PathBuf,
    available: bool,
    denied: bool,
    read_state: ReadState,
}

impl ForumMenuClient {
    /// Attempt a best-effort connection to the default Forum status socket.
    pub fn try_connect_default() -> Option<Self> {
        let path = default_socket_path();
        Self::try_connect_path(&path)
    }

    /// Attempt a best-effort connection to an explicit Forum status socket path.
    pub fn try_connect_path(path: &Path) -> Option<Self> {
        let stream = UnixStream::connect(path).ok()?;
        stream.set_nonblocking(true).ok()?;
        Some(Self {
            stream,
            path: path.to_path_buf(),
            available: true,
            denied: false,
            read_state: ReadState::Header {
                buf: [0; 4],
                filled: 0,
            },
        })
    }

    /// Whether the status socket is still connected and accepted by `forum-wm`.
    pub fn is_available(&self) -> bool {
        self.available
    }

    /// The socket to try again once this connection is lost, as when
    /// `forum-wm` is started again; `None` after a denial, which stands.
    pub fn retry_path(self) -> Option<PathBuf> {
        (!self.denied).then_some(self.path)
    }

    /// Publish or replace the focused app's top-level menus in `forum-bar`.
    pub fn set_app_menu(&mut self, msg: &AppMenuMessage) -> io::Result<()> {
        let status = translate_app_menu(msg);
        self.send_status(&status)
    }

    /// Clear the focused app's published menus from `forum-bar`.
    pub fn clear_app_menu(&mut self) -> io::Result<()> {
        self.send_status(&ToStatus::ClearAppMenu)
    }

    /// Non-blocking poll for `(menu, index)` picks sent by `forum-wm`.
    pub fn poll_picked(&mut self) -> io::Result<Vec<(u32, u32)>> {
        if !self.available {
            return Ok(Vec::new());
        }

        let mut picks = Vec::new();
        let mut read_calls = 0usize;

        for _ in 0..MAX_FRAMES_PER_POLL {
            match self.try_read_one_frame(&mut read_calls) {
                Ok(FrameRead::WouldBlock) => break,
                Ok(FrameRead::CleanEof) => {
                    self.mark_unavailable();
                    break;
                }
                Err(e) => {
                    self.mark_unavailable();
                    return Err(e);
                }
                Ok(FrameRead::Complete(payload)) => {
                    match forum_ctl::decode::<FromStatus>(&payload) {
                        Ok(FromStatus::AppMenuPicked { menu, index }) => {
                            picks.push((menu, index));
                        }
                        Ok(FromStatus::Denied { message }) => {
                            log::warn!("peregrinus-bridge: forum-status denied app menu: {message}");
                            self.denied = true;
                            self.mark_unavailable();
                            break;
                        }
                        Ok(
                            FromStatus::Picked { .. }
                            | FromStatus::Slid { .. }
                            | FromStatus::Changed { .. }
                            | FromStatus::OpenPanel { .. },
                        ) => {
                            log::debug!(
                                "peregrinus-bridge: ignoring non-app-menu FromStatus event"
                            );
                        }
                        Err(e) => {
                            self.mark_unavailable();
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("decode forum-status frame: {e}"),
                            ));
                        }
                    }
                }
            }
        }

        Ok(picks)
    }

    fn mark_unavailable(&mut self) {
        self.available = false;
        self.read_state = ReadState::Header {
            buf: [0; 4],
            filled: 0,
        };
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn send_status(&mut self, msg: &ToStatus) -> io::Result<()> {
        if !self.available {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "forum-status socket is not available",
            ));
        }

        let payload = forum_ctl::encode(msg).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("encode forum-status message: {e}"),
            )
        })?;
        if payload.len() > forum_ctl::MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "forum-status frame exceeds MAX_FRAME",
            ));
        }
        let len_u32 = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "forum-status frame length overflows u32",
            )
        })?;

        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&len_u32.to_le_bytes());
        frame.extend_from_slice(&payload);

        let deadline = Instant::now() + MAX_WRITE_WAIT;
        let mut written = 0usize;
        let mut eintr = 0usize;
        let mut would_block_iters = 0usize;

        while written < frame.len() {
            let Some(remaining) = frame.get(written..) else {
                self.mark_unavailable();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "forum-status write offset out of bounds",
                ));
            };
            match self.stream.write(remaining) {
                Ok(0) => {
                    self.mark_unavailable();
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "forum-status socket write returned 0",
                    ));
                }
                Ok(n) => {
                    if n > remaining.len() {
                        self.mark_unavailable();
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "forum-status write count exceeded slice length",
                        ));
                    }
                    written = written.saturating_add(n);
                    eintr = 0;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    eintr = eintr.saturating_add(1);
                    if eintr >= MAX_EINTR_RETRIES {
                        self.mark_unavailable();
                        return Err(e);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    would_block_iters = would_block_iters.saturating_add(1);
                    if would_block_iters >= MAX_WRITE_WOULD_BLOCK_ITERS
                        || Instant::now() >= deadline
                    {
                        self.mark_unavailable();
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "forum-status socket write timed out",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => {
                    self.mark_unavailable();
                    return Err(e);
                }
            }
        }

        Ok(())
    }

    fn try_read_one_frame(&mut self, read_calls: &mut usize) -> io::Result<FrameRead> {
        let mut eintr = 0usize;

        while *read_calls < MAX_READ_CALLS_PER_POLL {
            match &mut self.read_state {
                ReadState::Header { buf, filled } => {
                    let Some(dst) = buf.get_mut(*filled..) else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "forum-status header offset out of bounds",
                        ));
                    };
                    *read_calls = read_calls.saturating_add(1);
                    match self.stream.read(dst) {
                        Ok(0) => {
                            if *filled == 0 {
                                return Ok(FrameRead::CleanEof);
                            }
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated forum-status frame header",
                            ));
                        }
                        Ok(n) => {
                            if n > dst.len() {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "forum-status header read exceeded buffer",
                                ));
                            }
                            *filled = filled.saturating_add(n);
                            eintr = 0;
                            if *filled == 4 {
                                let len_u32 = u32::from_le_bytes(*buf);
                                let len = usize::try_from(len_u32).map_err(|_| {
                                    io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "forum-status frame length overflows usize",
                                    )
                                })?;
                                if len == 0 || len > forum_ctl::MAX_FRAME {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!(
                                            "invalid forum-status frame length {len} (expected 1..={})",
                                            forum_ctl::MAX_FRAME
                                        ),
                                    ));
                                }
                                self.read_state = ReadState::Body {
                                    expected: len,
                                    buf: Vec::with_capacity(len.min(READ_CHUNK_BYTES)),
                                };
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            return Ok(FrameRead::WouldBlock);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                            eintr = eintr.saturating_add(1);
                            if eintr >= MAX_EINTR_RETRIES {
                                return Ok(FrameRead::WouldBlock);
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                ReadState::Body { expected, buf } => {
                    let need = expected.saturating_sub(buf.len());
                    if need == 0 {
                        let payload = std::mem::take(buf);
                        self.read_state = ReadState::Header {
                            buf: [0; 4],
                            filled: 0,
                        };
                        return Ok(FrameRead::Complete(payload));
                    }
                    let mut tmp = [0u8; READ_CHUNK_BYTES];
                    let to_read = need.min(tmp.len());
                    let Some(dst) = tmp.get_mut(..to_read) else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "forum-status body slice out of bounds",
                        ));
                    };
                    *read_calls = read_calls.saturating_add(1);
                    match self.stream.read(dst) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated forum-status frame body",
                            ));
                        }
                        Ok(n) => {
                            let Some(chunk) = dst.get(..n) else {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "forum-status body read exceeded buffer",
                                ));
                            };
                            buf.extend_from_slice(chunk);
                            eintr = 0;
                            if buf.len() == *expected {
                                let payload = std::mem::take(buf);
                                self.read_state = ReadState::Header {
                                    buf: [0; 4],
                                    filled: 0,
                                };
                                return Ok(FrameRead::Complete(payload));
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            return Ok(FrameRead::WouldBlock);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                            eintr = eintr.saturating_add(1);
                            if eintr >= MAX_EINTR_RETRIES {
                                return Ok(FrameRead::WouldBlock);
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }

        Ok(FrameRead::WouldBlock)
    }
}

pub(crate) fn translate_app_menu(msg: &AppMenuMessage) -> ToStatus {
    if msg.sections.is_empty() {
        return ToStatus::ClearAppMenu;
    }
    let app_name = forum_ctl::sanitize_bar_title(&msg.app_name, forum_ctl::APP_MENU_MAX_TITLE);
    let menus: Vec<forum_ctl::AppMenuSection> = msg
        .sections
        .iter()
        .take(forum_ctl::APP_MENU_MAX_MENUS)
        .filter_map(|sec| {
            let title = forum_ctl::sanitize_bar_title(&sec.title, forum_ctl::APP_MENU_MAX_TITLE);
            if title.is_empty() {
                return None;
            }
            let items = sec
                .items
                .iter()
                .take(forum_ctl::APP_MENU_MAX_ITEMS)
                .map(translate_item)
                .collect();
            Some(forum_ctl::AppMenuSection { title, items })
        })
        .collect();
    if menus.is_empty() {
        ToStatus::ClearAppMenu
    } else {
        ToStatus::SetAppMenu { app_name, menus }
    }
}

fn translate_item(item: &AppMenuItem) -> StatusEntry {
    match item {
        AppMenuItem::Action { label, enabled } => StatusEntry::Action {
            label: forum_ctl::sanitize_bar_title(label, forum_ctl::STATUS_MAX_LABEL),
            enabled: *enabled,
        },
        AppMenuItem::Check {
            label,
            enabled,
            checked,
        } => StatusEntry::Check {
            label: forum_ctl::sanitize_bar_title(label, forum_ctl::STATUS_MAX_LABEL),
            on: *checked,
            enabled: *enabled,
        },
        AppMenuItem::Radio {
            label,
            enabled,
            checked,
        } => StatusEntry::Radio {
            label: forum_ctl::sanitize_bar_title(label, forum_ctl::STATUS_MAX_LABEL),
            on: *checked,
            enabled: *enabled,
        },
        AppMenuItem::Separator => StatusEntry::Separator,
    }
}
