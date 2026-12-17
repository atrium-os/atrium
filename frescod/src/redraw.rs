//! Damage-driven redraw signal (task #25).
//!
//! frescod's display loop used to render + page-flip at a fixed 30 fps
//! regardless of whether the composited image changed — continuous CPU +
//! GPU work on a static idle screen. The display engine scans out the
//! shared VRAM BO independently (the decoupled display architecture), so
//! frescod only needs to recompose + flip when the output actually
//! changes.
//!
//! This is a monotonic generation counter guarded by a mutex + condvar.
//! Every damage source (client scene/window ops via the socket server;
//! input + compositor events via the fan-out thread) calls `wake()`,
//! which bumps the counter and notifies. The frame loop renders only when
//! the counter advanced past what it last drew, and otherwise blocks
//! indefinitely in `wait_past_opt(..., None)` unless an explicit deadline
//! (video, hotplug, animation, or diagnostic `FRESCOD_IDLE_HEARTBEAT_MS`)
//! is active.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub struct RedrawSignal {
    /// Bumped on every damage event. Starts at 1 so a frame loop tracking
    /// `last = 0` always renders the first frame.
    gen: Mutex<u64>,
    cv: Condvar,
}

pub type Redraw = Arc<RedrawSignal>;

impl RedrawSignal {
    pub fn new() -> Redraw {
        Arc::new(Self { gen: Mutex::new(1), cv: Condvar::new() })
    }

    /// Signal that render-relevant state changed. Cheap; safe to over-call
    /// (bumps coalesce — the frame loop renders once per observed value).
    pub fn wake(&self) {
        let mut g = self.gen.lock().unwrap();
        *g = g.wrapping_add(1);
        self.cv.notify_all();
    }

    /// Current generation (what the next render would be drawing).
    pub fn current(&self) -> u64 {
        *self.gen.lock().unwrap()
    }

    /// Block until the generation differs from `last`, or `timeout` elapses
    /// (sleeping indefinitely when `timeout` is `None`). Returns the
    /// generation observed on wake — pass it back as the next `last`.
    pub fn wait_past_opt(&self, last: u64, timeout: Option<Duration>) -> u64 {
        let mut g = self.gen.lock().unwrap();
        while *g == last {
            match timeout {
                Some(d) => {
                    let (next, res) = self.cv.wait_timeout(g, d).unwrap();
                    g = next;
                    if res.timed_out() {
                        break;
                    }
                }
                None => {
                    g = self.cv.wait(g).unwrap();
                }
            }
        }
        *g
    }

    /// Block until the generation differs from `last`, or `timeout` elapses.
    /// Returns the generation observed on wake — pass it back as the next
    /// `last`.
    #[allow(dead_code)]
    pub fn wait_past(&self, last: u64, timeout: Duration) -> u64 {
        self.wait_past_opt(last, Some(timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn wait_past_opt_returns_immediately_when_generation_advanced() {
        let sig = RedrawSignal::new();
        assert_eq!(sig.wait_past_opt(0, None), 1);
        sig.wake();
        assert_eq!(sig.wait_past_opt(1, Some(Duration::from_secs(5))), 2);
    }

    #[test]
    fn wait_past_opt_none_wakes_on_signal() {
        let sig = RedrawSignal::new();
        let sig2 = Arc::clone(&sig);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            sig2.wake();
        });
        let got = sig.wait_past_opt(1, None);
        t.join().unwrap();
        assert_eq!(got, 2);
    }

    #[test]
    fn wait_past_opt_some_times_out_when_idle() {
        let sig = RedrawSignal::new();
        let t0 = Instant::now();
        let got = sig.wait_past_opt(1, Some(Duration::from_millis(20)));
        assert_eq!(got, 1);
        assert!(t0.elapsed() >= Duration::from_millis(15));
    }
}
