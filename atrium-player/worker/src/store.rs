//! The coded samples of one stream, in decode order, with a cursor at the
//! next one to decode. In a segment feed the samples stay until the parent
//! removes them (MSE's buffered ranges); in `Load` mode played ones go.
use std::collections::VecDeque;

use atrium_media_demux::Sample;

/// Samples closer than this count as one buffered range.
const GAP_NS: i64 = 100_000_000;
/// Duration of a sample whose container didn't say.
const DEFAULT_DUR_NS: i64 = 40_000_000;

#[derive(Default)]
pub struct Store {
    s: VecDeque<Sample>,
    cursor: usize,
    segment_feed: bool,
    decoded_end: Option<i64>,
    bytes: u64,
    /// A seek to a time not yet buffered (a segment feed): nothing is
    /// decoded until appends cover it, then the cursor goes there.
    pending: Option<i64>,
}

impl Store {
    pub fn new(segment_feed: bool) -> Self {
        Self { segment_feed, ..Self::default() }
    }

    fn waiting_for_data(&self) -> bool {
        self.pending.is_some()
            || self.decoded_end.zip(self.s.get(self.cursor)).is_some_and(|(end, next)| is_decode_gap(end, next.dts_ns))
    }

    pub fn push(&mut self, s: Sample) {
        self.bytes = self.bytes.saturating_add(s.data.len() as u64);
        match self.s.back() {
            Some(b) if s.dts_ns <= b.dts_ns => {
                // An overlapping append (MSE): replace a sample at the same
                // time, or insert in order.
                let i = self.s.partition_point(|x| x.dts_ns < s.dts_ns);
                if self.s.get(i).is_some_and(|x| x.dts_ns == s.dts_ns) {
                    self.bytes = self.bytes.saturating_sub(self.s[i].data.len() as u64);
                    self.s[i] = s;
                } else {
                    self.s.insert(i, s);
                    if i < self.cursor {
                        self.cursor += 1;
                    }
                }
            }
            _ => self.s.push_back(s),
        }
        if let Some(t) = self.pending {
            self.seek(t);
        }
    }

    pub fn next(&self) -> Option<&Sample> {
        if self.waiting_for_data() {
            return None;
        }
        self.s.get(self.cursor)
    }


    pub fn next_mut(&mut self) -> Option<&mut Sample> {
        if self.waiting_for_data() {
            return None;
        }
        self.s.get_mut(self.cursor)
    }

    pub fn advance(&mut self) {
        if self.segment_feed {
            if let Some(s) = self.s.get(self.cursor) {
                let duration = s.duration_ns.map_or(DEFAULT_DUR_NS, |d| d.min(10_000_000_000) as i64);
                self.decoded_end = Some(s.dts_ns.saturating_add(duration));
            }
        }
        self.cursor = advance_cursor(self.cursor, self.s.len());
    }

    pub fn rewind(&mut self) {
        self.decoded_end = None;
        self.cursor = 0;
    }

    /// Samples not yet decoded.
    pub fn ahead(&self) -> usize {
        if self.waiting_for_data() {
            return 0;
        }
        remaining_ahead(self.s.len(), self.cursor)
    }

    /// Media time buffered ahead of the cursor.
    pub fn ahead_ns(&self) -> i64 {
        match (self.s.get(self.cursor), self.s.back()) {
            (Some(a), Some(b)) => b.pts_ns.saturating_sub(a.pts_ns),
            _ => 0,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn clear(&mut self) {
        self.s.clear();
        self.decoded_end = None;
        self.cursor = 0;
        self.bytes = 0;
        self.pending = None;
    }

    /// Drop what's been decoded (`Load` mode).
    pub fn evict_played(&mut self) {
        for _ in 0..self.cursor {
            if let Some(x) = self.s.pop_front() {
                self.bytes = self.bytes.saturating_sub(x.data.len() as u64);
            }
        }
        self.cursor = 0;
    }

    /// Move the cursor to the keyframe at or before `t_ns`, if that and
    /// `t_ns` itself are buffered. If not, hold decoding until appends
    /// cover it (or the caller clears the store and reads again).
    pub fn seek(&mut self, t_ns: i64) -> bool {
        let found = self.find(t_ns);
        self.pending = (!found).then_some(t_ns);
        found
    }

    fn find(&mut self, t_ns: i64) -> bool {
        let covered = self.ranges().iter().any(|&(a, b)| a <= t_ns.max(self.s.front().map_or(0, |x| x.pts_ns)) && t_ns < b);
        if !covered {
            return false;
        }
        let Some(k) = self.s.iter().enumerate().filter(|(_, x)| x.key && x.pts_ns <= t_ns).map(|(i, _)| i).next_back() else {
            return false;
        };
        self.decoded_end = None;
        self.cursor = k;
        true
    }

    /// Remove samples with presentation times in `[start, end)`.
    pub fn remove(&mut self, start: i64, end: i64) {
        let mut i = 0;
        while i < self.s.len() {
            let t = self.s[i].pts_ns;
            if t >= start && t < end {
                let x = self.s.remove(i).unwrap();
                self.bytes = self.bytes.saturating_sub(x.data.len() as u64);
                if i < self.cursor {
                    self.cursor -= 1;
                }
            } else {
                i += 1;
            }
        }
        self.cursor = self.cursor.min(self.s.len());
    }

    /// Buffered ranges in presentation time, merged across small gaps.
    pub fn ranges(&self) -> Vec<(i64, i64)> {
        let mut spans: Vec<(i64, i64)> = self
            .s
            .iter()
            .map(|x| (x.pts_ns, x.pts_ns.saturating_add(x.duration_ns.map_or(DEFAULT_DUR_NS, |d| d.min(10_000_000_000) as i64))))
            .collect();
        spans.sort_unstable();
        let mut out: Vec<(i64, i64)> = Vec::new();
        for (a, b) in spans {
            match out.last_mut() {
                Some(l) if a <= l.1 + GAP_NS => l.1 = l.1.max(b),
                _ => out.push((a, b)),
            }
        }
        out
    }
}

/// Where both streams are buffered (MSE reports the intersection).
pub fn intersect(a: &[(i64, i64)], b: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for &(a0, a1) in a {
        for &(b0, b1) in b {
            let (s, e) = (a0.max(b0), a1.min(b1));
            if s < e {
                out.push((s, e));
            }
        }
    }
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(pts_ms: i64, key: bool) -> Sample {
        Sample { track: 0, pts_ns: pts_ms * 1_000_000, dts_ns: pts_ms * 1_000_000, duration_ns: Some(40_000_000), key, data: vec![0; 10], crypto: None }
    }

    #[test]
    fn feed_waits_at_a_gap_after_seeking_back() {
        let mut st = Store::new(true);
        for t in [0, 40, 240, 280] { st.push(s(t, true)); }
        assert!(st.seek(240_000_000));
        st.advance();
        assert!(st.seek(0));
        st.advance();
        st.advance();
        assert!(st.next().is_none());
        assert!(st.next_mut().is_none());
        assert_eq!(st.ahead(), 0);
        for t in [80, 120, 160, 200, 240] {
            st.push(s(t, true));
            assert_eq!(st.next().unwrap().pts_ns, t * 1_000_000);
            st.advance();
        }
    }

    #[test]
    fn ranges_seek_remove() {
        let mut st = Store::default();
        for (t, k) in [(0, true), (40, false), (80, false), (1000, true), (1040, false)] {
            st.push(s(t, k));
        }
        assert_eq!(st.ranges(), vec![(0, 120_000_000), (1_000_000_000, 1_080_000_000)]);
        assert!(st.seek(1_050_000_000));
        assert_eq!(st.next().unwrap().pts_ns, 1_000_000_000);
        assert!(!st.seek(500_000_000), "a gap isn't buffered");
        assert!(st.next().is_none(), "nothing to decode until it is");
        st.push(s(480, true));
        st.push(s(520, false));
        assert_eq!(st.next().unwrap().pts_ns, 480_000_000, "the append covering it moves the cursor there");
        assert!(st.seek(1_050_000_000));
        st.remove(0, 900_000_000);
        assert_eq!(st.ranges(), vec![(1_000_000_000, 1_080_000_000)]);
        assert_eq!(st.bytes(), 20);
        assert_eq!(st.next().unwrap().pts_ns, 1_000_000_000);
        // Overlapping append replaces.
        st.push(s(1000, true));
        assert_eq!(st.bytes(), 20);
        assert_eq!(intersect(&[(0, 10), (20, 30)], &[(5, 25)]), vec![(5, 10), (20, 25)]);
    }
}

/// Advances the decode cursor by one without overflowing `usize::MAX` or exceeding `len`.
#[inline]
pub(crate) fn advance_cursor(cursor: usize, len: usize) -> usize {
    cursor.saturating_add(1).min(len)
}

/// Returns how many samples remain ahead of `cursor` without underflowing when `cursor > len`.
#[inline]
pub(crate) const fn remaining_ahead(len: usize, cursor: usize) -> usize {
    len.saturating_sub(cursor)
}

/// Checks whether the next queued sample lies past the contiguous decode gap threshold.
#[inline]
pub(crate) const fn is_decode_gap(decoded_end: i64, next_dts: i64) -> bool {
    next_dts > decoded_end.saturating_add(GAP_NS)
}

#[cfg(test)]
mod w22_tests {
    use super::*;

    #[test]
    fn cursor_ahead_and_decode_gap_guards() {
        assert_eq!(advance_cursor(usize::MAX, 4), 4);
        assert_eq!(advance_cursor(2, 4), 3);
        assert_eq!(remaining_ahead(3, 5), 0);
        assert_eq!(remaining_ahead(5, 2), 3);
        assert!(!is_decode_gap(i64::MAX, i64::MAX));
        assert!(is_decode_gap(0, GAP_NS + 1));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_advance_cursor() {
        let cursor: usize = kani::any();
        let len: usize = kani::any();
        let next = advance_cursor(cursor, len);
        assert!(next <= len);
        if cursor < len {
            assert_eq!(next, cursor + 1);
        }
    }

    #[kani::proof]
    fn verify_remaining_ahead() {
        let len: usize = kani::any();
        let cursor: usize = kani::any();
        let rem = remaining_ahead(len, cursor);
        assert!(rem <= len);
        if cursor >= len {
            assert_eq!(rem, 0);
        } else {
            assert_eq!(rem + cursor, len);
        }
    }

    #[kani::proof]
    fn verify_is_decode_gap_no_overflow() {
        let end: i64 = kani::any();
        let next_dts: i64 = kani::any();
        let gap = is_decode_gap(end, next_dts);
        if end >= i64::MAX - GAP_NS {
            assert!(!gap);
        }
    }
}
