//! Host-isolated Tabula activation token ledger (`docs/spec/tabula.md`).
//!
//! Stores `[u8; 16]` activation tokens strictly in host memory outside guest VA,
//! bound to `window_id` and mint timestamp. Tokens are valid for at most 1 s,
//! require focus on `window_id`, and are consumed once.

use std::time::{Duration, Instant};

/// All-zero sentinel representing the absence of an activation token.
pub const ACTIVATION_NONE: [u8; 16] = [0u8; 16];

/// Maximum lifetime of an activation token (`1 s` per `docs/spec/tabula.md`).
pub const MAX_ACTIVATION_AGE: Duration = Duration::from_secs(1);

/// Maximum number of per-window pending tokens tracked concurrently.
pub const MAX_LEDGER_WINDOWS: usize = 64;

#[derive(Debug, Clone, Copy)]
struct Entry<T> {
    token: [u8; 16],
    minted_at: T,
}

/// Timestamp-generic fixed-capacity ledger state so pure time-step and capacity
/// invariants can be verified without OS clock calls, heap growth, or hash randomization.
#[derive(Debug)]
pub(crate) struct LedgerState<T, const MAX_WIN: usize> {
    slots: [Option<(u32, Entry<T>)>; MAX_WIN],
}

impl<T, const MAX_WIN: usize> Default for LedgerState<T, MAX_WIN> {
    fn default() -> Self {
        Self {
            slots: [const { None }; MAX_WIN],
        }
    }
}

impl<T: Copy + Ord, const MAX_WIN: usize> LedgerState<T, MAX_WIN> {
    #[cfg(any(test, kani))]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.slots.iter().all(Option::is_none)
    }

    pub(crate) fn record_with<F>(
        &mut self,
        window_id: u32,
        token: [u8; 16],
        now: T,
        elapsed: F,
    ) where
        F: Fn(T, T) -> Option<Duration>,
    {
        if window_id == 0 || u128::from_ne_bytes(token) == 0 || MAX_WIN == 0 {
            return;
        }
        self.prune_expired_with(now, &elapsed);
        let mut free_idx = None;
        let mut oldest: Option<(usize, T)> = None;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            match slot {
                Some((w, existing)) if *w == window_id => {
                    *existing = Entry {
                        token,
                        minted_at: now,
                    };
                    return;
                }
                Some((_, e)) => {
                    if oldest.is_none_or(|(_, t)| e.minted_at < t) {
                        oldest = Some((idx, e.minted_at));
                    }
                }
                None => {
                    if free_idx.is_none() {
                        free_idx = Some(idx);
                    }
                }
            }
        }
        let dst = free_idx.or(oldest.map(|(idx, _)| idx));
        if let Some(idx) = dst {
            self.slots[idx] = Some((
                window_id,
                Entry {
                    token,
                    minted_at: now,
                },
            ));
        }
    }

    pub(crate) fn take_for_clipboard_with<F>(
        &mut self,
        window_id: u32,
        focused_window: Option<u32>,
        now: T,
        elapsed: F,
    ) -> Option<[u8; 16]>
    where
        F: Fn(T, T) -> Option<Duration>,
    {
        if window_id == 0 || focused_window != Some(window_id) {
            return None;
        }
        let idx = self
            .slots
            .iter()
            .position(|s| matches!(s, Some((w, _)) if *w == window_id))?;
        let (_, entry) = self.slots[idx]?;
        let age = elapsed(now, entry.minted_at)?;
        if age > MAX_ACTIVATION_AGE {
            self.slots[idx] = None;
            return None;
        }
        self.slots[idx] = None;
        Some(entry.token)
    }

    pub(crate) fn clear_window(&mut self, window_id: u32) {
        for slot in &mut self.slots {
            if matches!(slot, Some((w, _)) if *w == window_id) {
                *slot = None;
            }
        }
    }

    fn prune_expired_with<F>(&mut self, now: T, elapsed: F)
    where
        F: Fn(T, T) -> Option<Duration>,
    {
        for slot in &mut self.slots {
            if let Some((_, e)) = slot {
                let keep = elapsed(now, e.minted_at).is_some_and(|age| age <= MAX_ACTIVATION_AGE);
                if !keep {
                    *slot = None;
                }
            }
        }
    }
}

/// Host-isolated ledger holding pending Tabula gesture tokens per window.
#[derive(Debug, Default)]
pub struct ActivationLedger {
    state: LedgerState<Instant, MAX_LEDGER_WINDOWS>,
}

impl ActivationLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.state.len()
    }

    pub fn is_empty(&self) -> bool {
        self.state.is_empty()
    }

    /// Record a freshly minted activation token for `window_id` at `now`.
    ///
    /// Ignores zero tokens (`ACTIVATION_NONE`) and invalid `window_id == 0`.
    pub fn record(&mut self, window_id: u32, token: [u8; 16], now: Instant) {
        self.state
            .record_with(window_id, token, now, |n, m| n.checked_duration_since(m));
    }

    /// Consume the activation token for `window_id` if and only if
    /// `focused_window == Some(window_id)` and `age <= 1 s`.
    ///
    /// Fails closed (`None`) otherwise. Unfocused calls do not burn the token;
    /// expired calls drop the stale entry and return `None`.
    pub fn take_for_clipboard(
        &mut self,
        window_id: u32,
        focused_window: Option<u32>,
        now: Instant,
    ) -> Option<[u8; 16]> {
        self.state
            .take_for_clipboard_with(window_id, focused_window, now, |n, m| {
                n.checked_duration_since(m)
            })
    }

    /// Drop any pending token for a closed or reset window.
    pub fn clear_window(&mut self, window_id: u32) {
        self.state.clear_window(window_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms_elapsed(now: u64, minted: u64) -> Option<Duration> {
        now.checked_sub(minted).map(Duration::from_millis)
    }

    #[test]
    fn ledger_state_single_use_expiry_clock_skew_and_capacity() {
        let mut ledger: LedgerState<u64, MAX_LEDGER_WINDOWS> = LedgerState::new();
        let tok = [0xAA; 16];
        ledger.record_with(0, tok, 100, ms_elapsed);
        ledger.record_with(1, ACTIVATION_NONE, 100, ms_elapsed);
        assert!(ledger.is_empty());

        ledger.record_with(1, tok, 100, ms_elapsed);
        // Clock skew (now < minted) fails closed without burning.
        assert_eq!(
            ledger.take_for_clipboard_with(1, Some(1), 99, ms_elapsed),
            None
        );
        // Wrong focus does not burn.
        assert_eq!(
            ledger.take_for_clipboard_with(1, Some(2), 500, ms_elapsed),
            None
        );
        // Valid focus at exact 1000 ms boundary succeeds once.
        assert_eq!(
            ledger.take_for_clipboard_with(1, Some(1), 1100, ms_elapsed),
            Some(tok)
        );
        // Replay fails.
        assert_eq!(
            ledger.take_for_clipboard_with(1, Some(1), 1100, ms_elapsed),
            None
        );

        // Expiry (> 1000 ms) returns None and evicts.
        ledger.record_with(2, tok, 100, ms_elapsed);
        assert_eq!(
            ledger.take_for_clipboard_with(2, Some(2), 1101, ms_elapsed),
            None
        );
        assert!(ledger.is_empty());

        // Clear window removes pending token.
        ledger.record_with(3, tok, 200, ms_elapsed);
        ledger.clear_window(3);
        assert!(ledger.is_empty());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn ms_elapsed(now: u64, minted: u64) -> Option<Duration> {
        now.checked_sub(minted).map(Duration::from_millis)
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_activation_single_use_focus_and_expiry() {
        let win: u32 = kani::any();
        let focus: Option<u32> = kani::any();
        let tok_u128: u128 = kani::any();
        let tok = tok_u128.to_ne_bytes();
        let t0: u64 = kani::any();
        let t1: u64 = kani::any();

        let mut ledger: LedgerState<u64, 2> = LedgerState::new();
        ledger.record_with(win, tok, t0, ms_elapsed);

        if win == 0 || tok_u128 == 0 {
            assert!(ledger.is_empty());
            assert!(ledger
                .take_for_clipboard_with(win, focus, t1, ms_elapsed)
                .is_none());
            return;
        }
        assert_eq!(ledger.len(), 1);

        let got = ledger.take_for_clipboard_with(win, focus, t1, ms_elapsed);
        let in_ttl = t1.checked_sub(t0).is_some_and(|d| d <= 1000);
        if focus == Some(win) && in_ttl {
            assert_eq!(got.map(u128::from_ne_bytes), Some(tok_u128));
            assert!(ledger.is_empty());
            // Single-use: second consume always fails.
            assert!(ledger
                .take_for_clipboard_with(win, focus, t1, ms_elapsed)
                .is_none());
        } else {
            assert!(got.is_none());
            if focus == Some(win) && t1 >= t0 {
                // Expired entry must be evicted.
                assert!(ledger.is_empty());
            } else {
                // Unfocused or clock-skew check must NOT burn valid token.
                assert_eq!(ledger.len(), 1);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_activation_clear_window_drops_token() {
        let win: u32 = kani::any();
        let tok_u128: u128 = kani::any();
        kani::assume(win != 0 && tok_u128 != 0);
        let tok = tok_u128.to_ne_bytes();
        let t0: u64 = kani::any();

        let mut ledger: LedgerState<u64, 2> = LedgerState::new();
        ledger.record_with(win, tok, t0, ms_elapsed);
        assert_eq!(ledger.len(), 1);
        ledger.clear_window(win);
        assert!(ledger.is_empty());
        assert!(ledger
            .take_for_clipboard_with(win, Some(win), t0, ms_elapsed)
            .is_none());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_activation_capacity_eviction_oldest_window() {
        let mut ledger: LedgerState<u64, 2> = LedgerState::new();
        let t0: u64 = 1000;
        let t1: u64 = 1100;
        let t2: u64 = 1200;
        let tok1 = 1u128.to_ne_bytes();
        let tok2 = 2u128.to_ne_bytes();
        let tok3 = 3u128.to_ne_bytes();

        ledger.record_with(1, tok1, t0, ms_elapsed);
        ledger.record_with(2, tok2, t1, ms_elapsed);
        assert_eq!(ledger.len(), 2);

        // Recording a third distinct window evicts oldest (window 1).
        ledger.record_with(3, tok3, t2, ms_elapsed);
        assert_eq!(ledger.len(), 2);
        assert!(ledger
            .take_for_clipboard_with(1, Some(1), t2, ms_elapsed)
            .is_none());
        assert_eq!(
            ledger
                .take_for_clipboard_with(2, Some(2), t2, ms_elapsed)
                .map(u128::from_ne_bytes),
            Some(2)
        );
        assert_eq!(
            ledger
                .take_for_clipboard_with(3, Some(3), t2, ms_elapsed)
                .map(u128::from_ne_bytes),
            Some(3)
        );
    }
}
