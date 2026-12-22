//! When each persona's copy runs (backup.md §13.3, §13.7 B2-M1): hourly
//! while a disk is attached, at attach, and when asked, with asks
//! coalesced to one queued copy per persona at most every 10 minutes (a
//! copy holds the source's gate for up to `backup_capture_max_ms`).

use std::collections::BTreeMap;

use crate::retention::HOUR_NS;
use crate::wire::{Persona, NOW_SPACING_NS};

#[derive(Debug, Default, Clone)]
struct Entry {
    /// The last copy that started (ns).
    last_try: Option<u64>,
    /// An asked copy, not before this time.
    asked_at: Option<u64>,
}

/// The copies due, per persona. horreumd owns one; it is in memory only.
#[derive(Debug, Default)]
pub struct Schedule {
    e: BTreeMap<Persona, Entry>,
}

impl Schedule {
    /// A persona with a disk: its first copy is due now (at attach).
    pub fn attach(&mut self, p: &Persona) {
        self.e.entry(p.clone()).or_default();
    }

    pub fn detach(&mut self, p: &Persona) {
        self.e.remove(p);
    }

    /// Back Up Now: when the copy will run. Asking again before it ran
    /// changes nothing; asking right after a copy waits out the spacing.
    pub fn ask(&mut self, p: &Persona, now: u64) -> Option<u64> {
        let e = self.e.get_mut(p)?;
        if let Some(at) = e.asked_at {
            return Some(at);
        }
        let at = e.last_try.map_or(now, |t| now.max(t.saturating_add(NOW_SPACING_NS)));
        e.asked_at = Some(at);
        Some(at)
    }

    /// When the persona's next copy is due.
    pub fn next(&self, p: &Persona) -> Option<u64> {
        let e = self.e.get(p)?;
        let hourly = e.last_try.map_or(0, |t| t.saturating_add(HOUR_NS));
        Some(e.asked_at.map_or(hourly, |a| a.min(hourly)))
    }

    /// The personas due at `now`, in order.
    pub fn due(&self, now: u64) -> Vec<Persona> {
        self.e.keys().filter(|p| self.next(p).is_some_and(|t| t <= now)).cloned().collect()
    }

    /// A copy of `p` started at `now`; whatever was asked is served by it.
    pub fn started(&mut self, p: &Persona, now: u64) {
        if let Some(e) = self.e.get_mut(p) {
            e.last_try = Some(now);
            e.asked_at = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 60 * 1_000_000_000;

    #[test]
    fn hourly_after_attach() {
        let mut s = Schedule::default();
        let p: Persona = None;
        s.attach(&p);
        assert_eq!(s.due(0), vec![None]);
        s.started(&p, 5 * M);
        assert!(s.due(64 * M).is_empty());
        assert_eq!(s.due(65 * M), vec![None]);
    }

    #[test]
    fn asks_coalesce_and_space_out() {
        let mut s = Schedule::default();
        let p: Persona = Some("work".into());
        assert_eq!(s.ask(&p, 0), None); // no disk: nothing to queue
        s.attach(&p);
        s.started(&p, 0);
        // Right after a copy: not before ten minutes.
        assert_eq!(s.ask(&p, M), Some(10 * M));
        // Asking again changes nothing.
        assert_eq!(s.ask(&p, 2 * M), Some(10 * M));
        assert!(s.due(9 * M).is_empty());
        assert_eq!(s.due(10 * M), vec![p.clone()]);
        s.started(&p, 10 * M);
        // The ask was served; the hour counts from the asked copy.
        assert!(s.due(69 * M).is_empty());
        assert_eq!(s.due(70 * M), vec![p.clone()]);
        // Long after the last copy, an ask runs at once.
        assert_eq!(s.ask(&p, 200 * M), Some(200 * M));
        s.detach(&p);
        assert!(s.due(u64::MAX).is_empty());
    }
}
