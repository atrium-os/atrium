//! Host-isolated Tabula activation token ledger (`docs/spec/tabula.md`).
//!
//! Stores `[u8; 16]` activation tokens strictly in host memory outside guest VA,
//! bound to `window_id` and mint timestamp. Tokens are valid for at most 1 s,
//! require focus on `window_id`, and are consumed once.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// All-zero sentinel representing the absence of an activation token.
pub const ACTIVATION_NONE: [u8; 16] = [0u8; 16];

/// Maximum lifetime of an activation token (`1 s` per `docs/spec/tabula.md`).
pub const MAX_ACTIVATION_AGE: Duration = Duration::from_secs(1);

/// Maximum number of per-window pending tokens tracked concurrently.
pub const MAX_LEDGER_WINDOWS: usize = 64;

#[derive(Debug, Clone, Copy)]
struct Entry {
    token: [u8; 16],
    minted_at: Instant,
}

/// Host-isolated ledger holding pending Tabula gesture tokens per window.
#[derive(Debug, Default)]
pub struct ActivationLedger {
    entries: HashMap<u32, Entry>,
}

impl ActivationLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Record a freshly minted activation token for `window_id` at `now`.
    ///
    /// Ignores zero tokens (`ACTIVATION_NONE`) and invalid `window_id == 0`.
    pub fn record(&mut self, window_id: u32, token: [u8; 16], now: Instant) {
        if window_id == 0 || token == ACTIVATION_NONE {
            return;
        }
        self.prune_expired(now);
        if !self.entries.contains_key(&window_id) && self.entries.len() >= MAX_LEDGER_WINDOWS {
            if let Some(&oldest_win) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.minted_at)
                .map(|(w, _)| w)
            {
                self.entries.remove(&oldest_win);
            }
        }
        self.entries.insert(
            window_id,
            Entry {
                token,
                minted_at: now,
            },
        );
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
        if window_id == 0 || focused_window != Some(window_id) {
            return None;
        }
        let entry = self.entries.get(&window_id).copied()?;
        let age = match now.checked_duration_since(entry.minted_at) {
            Some(d) => d,
            None => return None,
        };
        if age > MAX_ACTIVATION_AGE {
            self.entries.remove(&window_id);
            return None;
        }
        self.entries.remove(&window_id);
        Some(entry.token)
    }

    /// Drop any pending token for a closed or reset window.
    pub fn clear_window(&mut self, window_id: u32) {
        self.entries.remove(&window_id);
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, e| {
            now.checked_duration_since(e.minted_at)
                .is_some_and(|age| age <= MAX_ACTIVATION_AGE)
        });
    }
}
