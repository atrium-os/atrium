//! Read-only status socket (`moderamend-status.sock`) for cooperative batch
//! daemons (`docs/spec/game-mode.md` §§2.1, 8.3).
//!
//! Serves `{ active, owner, game_jail }` snapshots on connect and on state
//! transitions, with bounded subscriber capacity and non-blocking / short-timeout
//! writes so a stalled subscriber cannot wedge `moderamend`. Never writes any
//! flag files.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::proto::{read_frame, write_frame, StatusSnapshot};

/// Maximum concurrent subscribers on `moderamend-status.sock`.
pub const MAX_STATUS_SUBSCRIBERS: usize = 128;

/// Short write timeout for pushing snapshots to status subscribers so a hung
/// subscriber (`SIGSTOP`) is dropped instead of stalling `moderamend`.
const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_millis(50);

/// Fan-out hub for `/var/run/atrium/moderamen-status/moderamend-status.sock`.
pub struct StatusHub {
    current: StatusSnapshot,
    subscribers: Vec<UnixStream>,
}

impl StatusHub {
    /// Create a new hub initialized to `StatusSnapshot::inactive()`.
    pub fn new() -> Self {
        Self {
            current: StatusSnapshot::inactive(),
            subscribers: Vec::new(),
        }
    }

    /// Borrow the latest published snapshot.
    pub fn current(&self) -> &StatusSnapshot {
        &self.current
    }

    /// Number of currently connected subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    /// Register a newly accepted read-only status subscriber, sending the
    /// current snapshot immediately. Drops the connection if the subscriber
    /// cap is full or the write fails.
    pub fn accept(&mut self, mut stream: UnixStream) {
        if self.subscribers.len() >= MAX_STATUS_SUBSCRIBERS {
            // Re-broadcast current snapshot to prune any stale/closed subscribers first.
            let snap = self.current.clone();
            self.push_to_all(&snap);
            if self.subscribers.len() >= MAX_STATUS_SUBSCRIBERS {
                return;
            }
        }
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(SUBSCRIBER_WRITE_TIMEOUT));
        if write_frame(&mut stream, &self.current).is_ok() {
            self.subscribers.push(stream);
        }
    }

    /// Update the active snapshot and push it to all subscribers when changed.
    pub fn publish(&mut self, snapshot: StatusSnapshot) {
        if self.current == snapshot {
            return;
        }
        self.current = snapshot;
        let snap = self.current.clone();
        self.push_to_all(&snap);
    }

    fn push_to_all(&mut self, snapshot: &StatusSnapshot) {
        let mut live = Vec::with_capacity(self.subscribers.len());
        for mut stream in self.subscribers.drain(..) {
            if write_frame(&mut stream, snapshot).is_ok() {
                live.push(stream);
            }
        }
        self.subscribers = live;
    }
}

impl Default for StatusHub {
    fn default() -> Self {
        Self::new()
    }
}

/// Fail-open query helper for cooperative daemons (`opifexd`, `memoryd`, etc.):
/// returns `StatusSnapshot::inactive()` on `ECONNREFUSED`, `NotFound`, `EOF`,
/// or malformed data.
pub fn query_status_fail_open(socket_path: &Path, timeout: Duration) -> StatusSnapshot {
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return StatusSnapshot::inactive();
    };
    let _ = stream.set_read_timeout(Some(timeout));
    match read_frame::<StatusSnapshot, _>(&mut stream) {
        Ok(Some(snap)) => snap,
        Ok(None) | Err(_) => StatusSnapshot::inactive(),
    }
}
