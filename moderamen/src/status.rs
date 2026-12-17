//! Read-only status socket (`moderamend-status.sock`) for cooperative batch
//! daemons (`docs/spec/game-mode.md` §§2.1, 8.3).
//!
//! Serves `{ active, owner, game_jail }` snapshots on connect and on state
//! transitions, with bounded subscriber capacity and strictly non-blocking
//! writes so a stalled subscriber cannot wedge `moderamend`. Never writes any
//! flag files.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::proto::{read_frame, write_frame, StatusSnapshot};

/// Maximum concurrent subscribers on `moderamend-status.sock`.
pub const MAX_STATUS_SUBSCRIBERS: usize = 128;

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

    /// Register a newly accepted read-only status subscriber, putting it in
    /// strictly non-blocking mode and sending the current snapshot immediately.
    /// Drops the connection if non-blocking setup fails, the subscriber cap is
    /// full, or the write fails / would block.
    pub fn accept(&mut self, mut stream: UnixStream) {
        if self.subscribers.len() >= MAX_STATUS_SUBSCRIBERS {
            // Re-broadcast current snapshot to prune any stale/closed subscribers first.
            let snap = self.current.clone();
            self.push_to_all(&snap);
            if self.subscribers.len() >= MAX_STATUS_SUBSCRIBERS {
                return;
            }
        }
        if stream.set_nonblocking(true).is_err() {
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::LeaseProfile;
    use std::io::Write;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn stalled_subscribers_dropped_nonblocking_without_stalling_healthy_peers() {
        let mut hub = StatusHub::new();

        // Attach 32 non-reading subscribers whose kernel socket buffers will fill.
        let mut stalled_readers = Vec::new();
        for _ in 0..32 {
            let (srv, cli) = UnixStream::pair().expect("unix socketpair");
            hub.accept(srv);
            stalled_readers.push(cli);
        }

        // Attach one healthy reader that drains frames on a background thread.
        let (healthy_srv, mut healthy_cli) = UnixStream::pair().expect("healthy pair");
        let _ = healthy_cli.set_read_timeout(Some(Duration::from_secs(2)));
        hub.accept(healthy_srv);
        assert_eq!(hub.subscriber_count(), 33);

        let initial = read_frame::<StatusSnapshot, _>(&mut healthy_cli)
            .unwrap()
            .unwrap();
        assert!(!initial.active);

        let (tx, rx) = mpsc::channel();
        let reader_h = thread::spawn(move || {
            let mut last = None;
            while let Ok(Some(snap)) = read_frame::<StatusSnapshot, _>(&mut healthy_cli) {
                let done = snap.game_jail.as_ref().is_some_and(|(n, _)| n == "app-final");
                last = Some(snap);
                if done {
                    break;
                }
            }
            let _ = tx.send(last);
        });

        // Pre-fill all 32 stalled subscribers' send/recv buffers via published
        // frames until every stalled peer overflows and gets dropped, then push
        // one more stalled subscriber whose buffer we pre-fill 100% before a
        // final timed `publish()` call.
        let big_jail = "app-stalled-buffer-filler-0123456789abcdef0123456789abcdef".to_string();
        for i in 1u64..=600 {
            let t0 = Instant::now();
            hub.publish(StatusSnapshot {
                active: true,
                owner: Some("alice".into()),
                game_jail: Some((big_jail.clone(), i)),
                worker_jails: Vec::new(),
                profile: Some(LeaseProfile::InteractiveRealtime),
                power: None,
            });
            assert!(
                t0.elapsed() < Duration::from_millis(200),
                "publish must never block on slow subscribers"
            );
            if hub.subscriber_count() == 1 {
                break;
            }
        }
        assert_eq!(
            hub.subscriber_count(),
            1,
            "all 32 stalled subscribers must be dropped, leaving only healthy peer"
        );

        // Also attach a subscriber whose peer socket buffer is already saturated
        // with zero reads, then verify a single `publish()` drops it in < 200 ms.
        let (mut sat_srv, sat_cli) = UnixStream::pair().expect("saturated pair");
        hub.accept(sat_srv.try_clone().expect("clone"));
        let _ = sat_srv.set_nonblocking(true);
        let filler = [b'x'; 4096];
        while sat_srv.write(&filler).is_ok() {}
        drop(sat_srv);
        assert_eq!(hub.subscriber_count(), 2);

        let final_snap = StatusSnapshot {
            active: true,
            owner: Some("alice".into()),
            game_jail: Some(("app-final".into(), 999)),
            worker_jails: Vec::new(),
            profile: Some(LeaseProfile::InteractiveRealtime),
            power: None,
        };
        let t_final = Instant::now();
        hub.publish(final_snap.clone());
        assert!(
            t_final.elapsed() < Duration::from_millis(200),
            "publish with saturated subscriber blocked: {:?}",
            t_final.elapsed()
        );
        assert_eq!(hub.subscriber_count(), 1);

        let got = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("healthy reader")
            .expect("final snapshot");
        assert_eq!(got, final_snap);
        reader_h.join().unwrap();
        drop(stalled_readers);
        drop(sat_cli);
    }
}
