//! Retained renderer output BO import and Output-lease lifetime tracking.
//!
//! Connects a retained renderer's exported GPU buffer object (`B`) and its
//! independent Opifex `LeaseKind::Output` artifact lease (`L`) to compositor
//! composition and retirement:
//!
//! - An imported output stays pinned for as long as it is the window's active
//!   front surface OR any in-flight compositor frame holds a compose pin on it.
//! - Producer retirement requests, superseding frames, window destruction, or
//!   renderer disconnect never free an imported BO or its output lease while a
//!   compose frame is still reading it; instead, the entry transitions to
//!   retiring and releases deterministically once the last compose pin drops.
//! - When constructed with [`OutputImportTable::with_deferred_unbind`], even
//!   unpinned releases queue `(ReleasedOutput, L)` in a bounded pending-unbind
//!   list so the compositor GPU thread unbinds its imported VM BO mapping
//!   (`VM_UNBIND` + `close`) strictly before dropping the artifact `Output`
//!   lease (`L`) and before notifying `Msg::OutputReleased`.
//! - Window owner and monotonic generation high-water marks stay pinned across
//!   `request_retire` for the window's whole life and are cleared only after
//!   explicit window destruction (`retire_window` / `disconnect_client`) and
//!   completion of every pending unbind on that window.

use std::collections::{HashMap, HashSet};

use crate::MAX_WINDOW_DIM;

/// Maximum live (active + retiring + pending-unbind) retained outputs per window.
pub const MAX_OUTPUTS_PER_WINDOW: usize = 8;

/// Maximum live + pending-unbind retained outputs across the entire compositor.
pub const MAX_TOTAL_OUTPUTS: usize = 512;

/// Maximum in-flight compositor frames tracked concurrently.
pub const MAX_INFLIGHT_FRAMES: usize = 64;

/// Largest imported output BO size (64 MiB, aligned with `gpu::MAX_BUFFER_BYTES`).
pub const MAX_OUTPUT_BO_BYTES: u32 = crate::gpu::MAX_BUFFER_BYTES;

/// Failure reason when admitting or retiring a retained output import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportError {
    InvalidOutputId,
    InvalidGeneration,
    InvalidDimensions,
    InvalidSize,
    WrongOwner,
    StaleGeneration,
    DuplicateOutputId,
    UnknownOutput,
    CapacityExceeded,
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidOutputId => write!(f, "output id must be non-zero"),
            Self::InvalidGeneration => write!(f, "renderer generation must be non-zero"),
            Self::InvalidDimensions => write!(f, "output dimensions out of range"),
            Self::InvalidSize => write!(f, "output buffer size out of range"),
            Self::WrongOwner => write!(f, "output does not belong to this client"),
            Self::StaleGeneration => write!(f, "stale renderer generation refused"),
            Self::DuplicateOutputId => write!(f, "output id already live on this window"),
            Self::UnknownOutput => write!(f, "unknown retained output"),
            Self::CapacityExceeded => write!(f, "retained output import capacity exceeded"),
        }
    }
}

impl std::error::Error for ImportError {}

/// Metadata describing an output import request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputImportSpec {
    pub client_id: u8,
    pub window: u32,
    pub output_id: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub bytes: u32,
    pub fence: u64,
}

/// Receipt emitted once an imported output's BO and Output lease have been
/// deterministically released by the compositor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReleasedOutput {
    pub client_id: u8,
    pub window: u32,
    pub output_id: u32,
    pub generation: u64,
}

/// Snapshot of a live imported output pinned for a compose frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedOutputRef {
    pub client_id: u8,
    pub window: u32,
    pub output_id: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub bytes: u32,
    pub fence: u64,
}

/// Key uniquely identifying one imported output in the compositor table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OutputKey {
    pub window: u32,
    pub output_id: u32,
    pub generation: u64,
}

struct TrackedOutput<B, L> {
    client_id: u8,
    window: u32,
    output_id: u32,
    generation: u64,
    width: u32,
    height: u32,
    bytes: u32,
    fence: u64,
    compose_pins: usize,
    retiring: bool,
    bo: B,
    lease: L,
}

impl<B, L> TrackedOutput<B, L> {
    fn as_ref(&self) -> PinnedOutputRef {
        PinnedOutputRef {
            client_id: self.client_id,
            window: self.window,
            output_id: self.output_id,
            generation: self.generation,
            width: self.width,
            height: self.height,
            bytes: self.bytes,
            fence: self.fence,
        }
    }

    fn receipt(&self) -> ReleasedOutput {
        ReleasedOutput {
            client_id: self.client_id,
            window: self.window,
            output_id: self.output_id,
            generation: self.generation,
        }
    }
}

fn release_entry<B, L>(entry: TrackedOutput<B, L>) -> ReleasedOutput {
    let receipt = entry.receipt();
    // Drop the compositor BO handle first (VM_UNBIND + close fd), then retire
    // the independent artifact Output lease.
    drop(entry.bo);
    drop(entry.lease);
    receipt
}

/// Bounded compositor-side tracker for imported retained renderer BOs (`B`)
/// paired with their independent artifact `Output` leases (`L`).
pub struct OutputImportTable<B, L> {
    entries: HashMap<(u32, u32), TrackedOutput<B, L>>,
    /// Active front `(window -> output_id)` selected for the next compose pass.
    active_front: HashMap<u32, u32>,
    /// Owner client and highest admitted generation per window (preserved until
    /// explicit window destruction + retirement of all entries on that window).
    window_owner: HashMap<u32, (u8, u64)>,
    /// Windows explicitly destroyed via `retire_window` / `disconnect_client`.
    destroyed_windows: HashSet<u32>,
    /// Per-window live + pending-unbind counts (bounds hostile churn).
    window_counts: HashMap<u32, usize>,
    /// Outputs pinned by each in-flight compose frame (`frame_seq -> keys`).
    inflight_frames: HashMap<u64, Vec<(u32, u32)>>,
    /// When true, unpinned releases park `(ReleasedOutput, L)` here until the
    /// compositor GPU thread invokes `drain_pending_releases_with` to unbind
    /// its VM BO mapping strictly before `L` drops.
    defer_unbind: bool,
    pending_unbind: Vec<(ReleasedOutput, L)>,
}

impl<B, L> Default for OutputImportTable<B, L> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B, L> OutputImportTable<B, L> {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            active_front: HashMap::new(),
            window_owner: HashMap::new(),
            destroyed_windows: HashSet::new(),
            window_counts: HashMap::new(),
            inflight_frames: HashMap::new(),
            defer_unbind: false,
            pending_unbind: Vec::new(),
        }
    }

    /// Construct a table where all unpinned releases park their `Output` lease
    /// in `pending_unbind` until the compositor thread explicitly drains them
    /// through [`Self::drain_pending_releases_with`] (or [`Self::end_compose_with`]),
    /// guaranteeing GPU VM `VM_UNBIND` completes before lease drop and
    /// `Msg::OutputReleased`.
    pub fn with_deferred_unbind() -> Self {
        Self {
            defer_unbind: true,
            ..Self::new()
        }
    }

    /// Validate and import a completed retained output BO + `Output` lease for
    /// `spec.window`.
    ///
    /// If this supersedes an unpinned previous front output on the same window:
    /// - in immediate mode (`new()`), releases it immediately and returns `Some(receipt)`;
    /// - in deferred-unbind mode (`with_deferred_unbind()`), drops the broker BO fd
    ///   and queues its `Output` lease in `pending_unbind` (returning `None`) until
    ///   the compositor thread runs `drain_pending_releases_with`.
    pub fn import(
        &mut self,
        spec: OutputImportSpec,
        bo: B,
        lease: L,
    ) -> Result<Option<ReleasedOutput>, ImportError> {
        if spec.output_id == 0 {
            return Err(ImportError::InvalidOutputId);
        }
        if spec.generation == 0 {
            return Err(ImportError::InvalidGeneration);
        }
        if spec.width == 0
            || spec.height == 0
            || spec.width > MAX_WINDOW_DIM
            || spec.height > MAX_WINDOW_DIM
        {
            return Err(ImportError::InvalidDimensions);
        }
        let min_bytes = u64::from(spec.width)
            .checked_mul(u64::from(spec.height))
            .and_then(|px| px.checked_mul(4))
            .ok_or(ImportError::InvalidSize)?;
        if spec.bytes == 0
            || spec.bytes > MAX_OUTPUT_BO_BYTES
            || u64::from(spec.bytes) < min_bytes
        {
            return Err(ImportError::InvalidSize);
        }
        if let Some(&(owner, max_gen)) = self.window_owner.get(&spec.window) {
            if owner != spec.client_id {
                return Err(ImportError::WrongOwner);
            }
            if spec.generation < max_gen {
                return Err(ImportError::StaleGeneration);
            }
        }
        let key = (spec.window, spec.output_id);
        if self.entries.contains_key(&key) {
            return Err(ImportError::DuplicateOutputId);
        }
        let win_count = self.window_counts.get(&spec.window).copied().unwrap_or(0);
        if win_count >= MAX_OUTPUTS_PER_WINDOW
            || self.entries.len() + self.pending_unbind.len() >= MAX_TOTAL_OUTPUTS
        {
            return Err(ImportError::CapacityExceeded);
        }

        // Fresh import on a window clears any stale destroyed marker (only reachable
        // once a prior destroyed window completely drained and freed its owner).
        self.destroyed_windows.remove(&spec.window);

        self.entries.insert(
            key,
            TrackedOutput {
                client_id: spec.client_id,
                window: spec.window,
                output_id: spec.output_id,
                generation: spec.generation,
                width: spec.width,
                height: spec.height,
                bytes: spec.bytes,
                fence: spec.fence,
                compose_pins: 0,
                retiring: false,
                bo,
                lease,
            },
        );
        *self.window_counts.entry(spec.window).or_insert(0) += 1;
        self.window_owner
            .insert(spec.window, (spec.client_id, spec.generation));

        let prev = self.active_front.insert(spec.window, spec.output_id);
        if let Some(prev_id) = prev {
            if prev_id != spec.output_id {
                return Ok(self.mark_retiring_or_release(spec.window, prev_id));
            }
        }
        Ok(None)
    }

    /// Pin the active front outputs of `windows` for compositor frame
    /// `frame_seq`. Pinned outputs cannot be freed until `end_compose(frame_seq)`
    /// completes, even if superseded, retired, or disconnected in the meantime.
    pub fn begin_compose(&mut self, windows: &[u32], frame_seq: u64) -> Vec<PinnedOutputRef> {
        if self.inflight_frames.contains_key(&frame_seq)
            || self.inflight_frames.len() >= MAX_INFLIGHT_FRAMES
        {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut pinned_keys = Vec::new();
        let mut refs = Vec::new();
        for &window in windows {
            if !seen.insert(window) {
                continue;
            }
            if let Some(&output_id) = self.active_front.get(&window) {
                if let Some(entry) = self.entries.get_mut(&(window, output_id)) {
                    entry.compose_pins += 1;
                    pinned_keys.push((window, output_id));
                    refs.push(entry.as_ref());
                }
            }
        }
        if !pinned_keys.is_empty() {
            self.inflight_frames.insert(frame_seq, pinned_keys);
        }
        refs
    }

    /// Release all compose pins held by compositor frame `frame_seq`,
    /// deterministically dropping any retiring BO + Output lease whose last pin
    /// just cleared.
    pub fn end_compose(&mut self, frame_seq: u64) -> Vec<ReleasedOutput> {
        self.end_compose_with(frame_seq, |_| {})
    }

    /// Like [`Self::end_compose`], invoking `before_lease_drop` after every
    /// retiring entry's broker BO handle (`B`) has dropped and strictly before
    /// its artifact `Output` lease (`L`) drops. Also flushes any queued
    /// `pending_unbind` entries through the same unbind-before-lease-drop order.
    pub fn end_compose_with<F: FnMut(&[ReleasedOutput])>(
        &mut self,
        frame_seq: u64,
        mut before_lease_drop: F,
    ) -> Vec<ReleasedOutput> {
        let mut ready: Vec<(ReleasedOutput, L)> = Vec::new();
        if let Some(keys) = self.inflight_frames.remove(&frame_seq) {
            for (window, output_id) in keys {
                let should_drop = if let Some(entry) = self.entries.get_mut(&(window, output_id)) {
                    entry.compose_pins = entry.compose_pins.saturating_sub(1);
                    entry.compose_pins == 0 && entry.retiring
                } else {
                    false
                };
                if should_drop {
                    if let Some(entry) = self.entries.remove(&(window, output_id)) {
                        let receipt = entry.receipt();
                        drop(entry.bo);
                        ready.push((receipt, entry.lease));
                        self.decrement_window_count(window);
                    }
                }
            }
        }
        if !self.pending_unbind.is_empty() {
            let queued = std::mem::take(&mut self.pending_unbind);
            for (receipt, lease) in queued {
                self.decrement_window_count(receipt.window);
                ready.push((receipt, lease));
            }
        }
        if ready.is_empty() {
            return Vec::new();
        }
        let mut receipts = Vec::with_capacity(ready.len());
        let mut leases = Vec::with_capacity(ready.len());
        for (receipt, lease) in ready {
            receipts.push(receipt);
            leases.push(lease);
        }
        before_lease_drop(&receipts);
        drop(leases);
        receipts
    }

    /// Drain all unpinned releases queued in `pending_unbind`, invoking
    /// `before_lease_drop` (compositor GPU `VM_UNBIND`) strictly before
    /// dropping their `Output` leases.
    pub fn drain_pending_releases_with<F: FnMut(&[ReleasedOutput])>(
        &mut self,
        mut before_lease_drop: F,
    ) -> Vec<ReleasedOutput> {
        if self.pending_unbind.is_empty() {
            return Vec::new();
        }
        let queued = std::mem::take(&mut self.pending_unbind);
        let mut receipts = Vec::with_capacity(queued.len());
        let mut leases = Vec::with_capacity(queued.len());
        for (receipt, lease) in queued {
            self.decrement_window_count(receipt.window);
            receipts.push(receipt);
            leases.push(lease);
        }
        before_lease_drop(&receipts);
        drop(leases);
        receipts
    }

    /// Producer requests retiring `(window, output_id, generation)`.
    /// Keeps the window's owner and highest admitted generation intact so
    /// stale-generation replay on this live window stays refused.
    pub fn request_retire(
        &mut self,
        client_id: u8,
        window: u32,
        output_id: u32,
        generation: u64,
    ) -> Result<Option<ReleasedOutput>, ImportError> {
        if output_id == 0 {
            return Err(ImportError::InvalidOutputId);
        }
        if generation == 0 {
            return Err(ImportError::InvalidGeneration);
        }
        let Some(entry) = self.entries.get(&(window, output_id)) else {
            return Err(ImportError::UnknownOutput);
        };
        if entry.client_id != client_id {
            return Err(ImportError::WrongOwner);
        }
        if entry.generation != generation {
            return Err(ImportError::StaleGeneration);
        }
        if self.active_front.get(&window) == Some(&output_id) {
            self.active_front.remove(&window);
        }
        Ok(self.mark_retiring_or_release(window, output_id))
    }

    /// Mark `window` destroyed and retire every output attached to
    /// `(client_id, window)`. Unpinned outputs release immediately (or queue
    /// for GPU unbind in deferred mode); any output currently in a compose pass
    /// stays pinned until `end_compose`. Window ownership is released only once
    /// all live and pending-unbind entries for the destroyed window have cleared.
    pub fn retire_window(&mut self, client_id: u8, window: u32) -> Vec<ReleasedOutput> {
        if self
            .window_owner
            .get(&window)
            .is_some_and(|&(owner, _)| owner != client_id)
        {
            return Vec::new();
        }
        self.destroyed_windows.insert(window);
        self.active_front.remove(&window);
        let ids: Vec<u32> = self
            .entries
            .iter()
            .filter(|(&(w, _), e)| w == window && e.client_id == client_id)
            .map(|(&(_, id), _)| id)
            .collect();
        let mut released = Vec::new();
        for id in ids {
            if let Some(r) = self.mark_retiring_or_release(window, id) {
                released.push(r);
            }
        }
        self.cleanup_window_if_destroyed_and_empty(window);
        released
    }

    /// Retire all outputs belonging to a disconnecting/crashed renderer client.
    pub fn disconnect_client(&mut self, client_id: u8) -> Vec<ReleasedOutput> {
        let windows: Vec<u32> = self
            .window_owner
            .iter()
            .filter(|(_, &(owner, _))| owner == client_id)
            .map(|(&w, _)| w)
            .collect();
        let mut released = Vec::new();
        for w in windows {
            released.extend(self.retire_window(client_id, w));
        }
        released
    }

    /// Deterministically drop every remaining BO and Output lease on compositor
    /// shutdown (after GPU queues have drained).
    pub fn drain_all_on_shutdown(&mut self) -> Vec<ReleasedOutput> {
        self.drain_all_on_shutdown_with(|_| {})
    }

    /// Shutdown drain invoking `before_lease_drop` (compositor GPU `VM_UNBIND`)
    /// after dropping broker BO handles and strictly before dropping `Output` leases.
    pub fn drain_all_on_shutdown_with<F: FnMut(&[ReleasedOutput])>(
        &mut self,
        mut before_lease_drop: F,
    ) -> Vec<ReleasedOutput> {
        self.inflight_frames.clear();
        self.active_front.clear();
        self.window_owner.clear();
        self.destroyed_windows.clear();
        self.window_counts.clear();
        let mut keys: Vec<(u32, u32)> = self.entries.keys().copied().collect();
        keys.sort_unstable();
        let mut receipts = Vec::with_capacity(keys.len() + self.pending_unbind.len());
        let mut leases = Vec::with_capacity(keys.len() + self.pending_unbind.len());
        for key in keys {
            if let Some(entry) = self.entries.remove(&key) {
                receipts.push(entry.receipt());
                drop(entry.bo);
                leases.push(entry.lease);
            }
        }
        for (receipt, lease) in std::mem::take(&mut self.pending_unbind) {
            receipts.push(receipt);
            leases.push(lease);
        }
        if !receipts.is_empty() {
            before_lease_drop(&receipts);
        }
        drop(leases);
        receipts
    }

    /// Inspect any live (active or retiring-while-pinned) entry by `(window, output_id)`.
    /// Safe against races where a renderer supersedes or retires the front output
    /// between `begin_compose` and GPU BO import.
    pub fn get_live(&self, window: u32, output_id: u32) -> Option<(PinnedOutputRef, &B)> {
        let entry = self.entries.get(&(window, output_id))?;
        Some((entry.as_ref(), &entry.bo))
    }

    /// Inspect the active front output for `window` along with its BO handle.
    pub fn active_for_window(&self, window: u32) -> Option<(PinnedOutputRef, &B)> {
        let &output_id = self.active_front.get(&window)?;
        self.get_live(window, output_id)
    }

    /// Total number of live (active + retiring) imported outputs.
    pub fn live_count(&self) -> usize {
        self.entries.len()
    }

    /// Number of unpinned releases awaiting compositor GPU unbind drain.
    pub fn pending_unbind_count(&self) -> usize {
        self.pending_unbind.len()
    }

    /// Number of imported outputs currently marked retiring (awaiting compose end).
    pub fn retiring_count(&self) -> usize {
        self.entries.values().filter(|e| e.retiring).count()
    }

    /// Number of currently active in-flight compose frames holding pins.
    pub fn inflight_frame_count(&self) -> usize {
        self.inflight_frames.len()
    }

    /// Whether `(window, output_id)` is still pinned/live in the compositor.
    pub fn is_live(&self, window: u32, output_id: u32) -> bool {
        self.entries.contains_key(&(window, output_id))
    }

    fn mark_retiring_or_release(&mut self, window: u32, output_id: u32) -> Option<ReleasedOutput> {
        let unpinned = match self.entries.get_mut(&(window, output_id)) {
            Some(entry) => {
                entry.retiring = true;
                entry.compose_pins == 0
            }
            None => return None,
        };
        if !unpinned {
            return None;
        }
        let entry = self.entries.remove(&(window, output_id))?;
        if self.defer_unbind {
            // Keep window_counts accounted until GPU unbind drains this entry,
            // preventing unbounded churn into `pending_unbind`.
            let receipt = entry.receipt();
            drop(entry.bo);
            self.pending_unbind.push((receipt, entry.lease));
            None
        } else {
            self.decrement_window_count(window);
            Some(release_entry(entry))
        }
    }

    fn decrement_window_count(&mut self, window: u32) {
        if let Some(count) = self.window_counts.get_mut(&window) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.window_counts.remove(&window);
            }
        }
        self.cleanup_window_if_destroyed_and_empty(window);
    }

    fn cleanup_window_if_destroyed_and_empty(&mut self, window: u32) {
        if self.destroyed_windows.contains(&window)
            && self.window_counts.get(&window).copied().unwrap_or(0) == 0
        {
            self.destroyed_windows.remove(&window);
            self.window_owner.remove(&window);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum DropEvent {
        Bo(u32),
        Lease(u32),
    }

    struct TrackedBo {
        id: u32,
        log: Arc<Mutex<Vec<DropEvent>>>,
    }

    impl Drop for TrackedBo {
        fn drop(&mut self) {
            self.log.lock().unwrap().push(DropEvent::Bo(self.id));
        }
    }

    struct TrackedLease {
        id: u32,
        log: Arc<Mutex<Vec<DropEvent>>>,
    }

    impl Drop for TrackedLease {
        fn drop(&mut self) {
            self.log.lock().unwrap().push(DropEvent::Lease(self.id));
        }
    }

    fn spec(client_id: u8, window: u32, output_id: u32, generation: u64) -> OutputImportSpec {
        OutputImportSpec {
            client_id,
            window,
            output_id,
            generation,
            width: 80,
            height: 60,
            bytes: 80 * 60 * 4,
            fence: output_id as u64,
        }
    }

    #[test]
    fn bo_and_lease_stay_pinned_while_composing_and_drop_in_order_on_retirement() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut table = OutputImportTable::new();

        assert_eq!(
            table
                .import(
                    spec(1, 10, 1, 1),
                    TrackedBo { id: 1, log: log.clone() },
                    TrackedLease { id: 1, log: log.clone() },
                )
                .unwrap(),
            None
        );
        assert_eq!(table.live_count(), 1);
        assert!(table.is_live(10, 1));

        let pinned = table.begin_compose(&[10], 100);
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].output_id, 1);

        assert_eq!(
            table
                .import(
                    spec(1, 10, 2, 1),
                    TrackedBo { id: 2, log: log.clone() },
                    TrackedLease { id: 2, log: log.clone() },
                )
                .unwrap(),
            None
        );
        assert!(table.is_live(10, 1), "output 1 must stay pinned during compose");
        // Even after superseding active_front, get_live still finds pinned output 1.
        assert_eq!(table.get_live(10, 1).unwrap().0.output_id, 1);
        assert_eq!(table.active_for_window(10).unwrap().0.output_id, 2);
        assert!(table.is_live(10, 2));
        assert_eq!(table.retiring_count(), 1);
        assert!(log.lock().unwrap().is_empty(), "nothing dropped while composing");

        let released = table.end_compose(100);
        assert_eq!(
            released,
            vec![ReleasedOutput {
                client_id: 1,
                window: 10,
                output_id: 1,
                generation: 1,
            }]
        );
        assert!(!table.is_live(10, 1));
        assert!(table.is_live(10, 2));
        assert_eq!(
            *log.lock().unwrap(),
            vec![DropEvent::Bo(1), DropEvent::Lease(1)],
            "BO must unbind/drop strictly before Output lease retires"
        );

        let rel2 = table.request_retire(1, 10, 2, 1).unwrap();
        assert_eq!(
            rel2,
            Some(ReleasedOutput {
                client_id: 1,
                window: 10,
                output_id: 2,
                generation: 1,
            })
        );
        assert_eq!(table.live_count(), 0);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                DropEvent::Bo(1),
                DropEvent::Lease(1),
                DropEvent::Bo(2),
                DropEvent::Lease(2),
            ]
        );
    }

    #[test]
    fn deferred_unbind_keeps_lease_alive_for_unpinned_supersede_retire_and_disconnect() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        enum Ev {
            BrokerBoDrop(u32),
            GpuVmUnbind(u32),
            OutputLeaseDrop(u32),
        }
        struct BoMark(u32, Arc<Mutex<Vec<Ev>>>);
        impl Drop for BoMark {
            fn drop(&mut self) {
                self.1.lock().unwrap().push(Ev::BrokerBoDrop(self.0));
            }
        }
        struct LeaseMark(u32, Arc<Mutex<Vec<Ev>>>);
        impl Drop for LeaseMark {
            fn drop(&mut self) {
                self.1.lock().unwrap().push(Ev::OutputLeaseDrop(self.0));
            }
        }

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut table = OutputImportTable::with_deferred_unbind();

        // Import output 1, compose and finish frame 1 (now unpinned, still imported in GPU VM).
        assert_eq!(
            table
                .import(
                    spec(1, 10, 1, 1),
                    BoMark(1, log.clone()),
                    LeaseMark(1, log.clone()),
                )
                .unwrap(),
            None
        );
        assert_eq!(table.begin_compose(&[10], 1).len(), 1);
        assert!(table.end_compose(1).is_empty());

        // Supersede unpinned output 1 with output 2: lease 1 MUST stay alive in pending_unbind!
        assert_eq!(
            table
                .import(
                    spec(1, 10, 2, 1),
                    BoMark(2, log.clone()),
                    LeaseMark(2, log.clone()),
                )
                .unwrap(),
            None
        );
        assert_eq!(table.pending_unbind_count(), 1);
        assert_eq!(*log.lock().unwrap(), vec![Ev::BrokerBoDrop(1)]);

        // Unpinned explicit request_retire of output 2 also parks lease 2 until GPU unbind drains.
        assert_eq!(table.request_retire(1, 10, 2, 1).unwrap(), None);
        assert_eq!(table.pending_unbind_count(), 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![Ev::BrokerBoDrop(1), Ev::BrokerBoDrop(2)]
        );

        // Compositor drains pending unbinds: GPU VM unbinds BOTH strictly before either lease drops.
        let log_cb = log.clone();
        let released = table.drain_pending_releases_with(|rels| {
            for r in rels {
                log_cb.lock().unwrap().push(Ev::GpuVmUnbind(r.output_id));
            }
        });
        assert_eq!(released.len(), 2);
        assert_eq!(table.pending_unbind_count(), 0);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                Ev::BrokerBoDrop(1),
                Ev::BrokerBoDrop(2),
                Ev::GpuVmUnbind(1),
                Ev::GpuVmUnbind(2),
                Ev::OutputLeaseDrop(1),
                Ev::OutputLeaseDrop(2),
            ]
        );
    }

    #[test]
    fn request_retire_preserves_window_owner_and_stale_generation_protection() {
        let mut table: OutputImportTable<(), ()> = OutputImportTable::new();

        // Admit generation 2 on window 5 owned by client 1, then retire the sole output.
        table.import(spec(1, 5, 1, 2), (), ()).unwrap();
        assert!(table.request_retire(1, 5, 1, 2).unwrap().is_some());
        assert_eq!(table.live_count(), 0);

        // Window 5 is still live: stale generation 1 AND foreign client 2 MUST still be refused!
        assert_eq!(
            table.import(spec(1, 5, 2, 1), (), ()),
            Err(ImportError::StaleGeneration)
        );
        assert_eq!(
            table.import(spec(2, 5, 2, 2), (), ()),
            Err(ImportError::WrongOwner)
        );
        // Same owner at generation >= 2 still succeeds.
        table.import(spec(1, 5, 2, 2), (), ()).unwrap();

        // Only explicit window destruction (`retire_window`) frees ownership once drained.
        assert_eq!(table.retire_window(1, 5).len(), 1);
        // Now a fresh window reusing global id 5 for client 2 at generation 1 is allowed.
        table.import(spec(2, 5, 1, 1), (), ()).unwrap();
    }

    #[test]
    fn disconnect_defers_release_until_inflight_compose_ends() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut table = OutputImportTable::new();

        table
            .import(
                spec(2, 20, 11, 1),
                TrackedBo { id: 11, log: log.clone() },
                TrackedLease { id: 11, log: log.clone() },
            )
            .unwrap();
        table
            .import(
                spec(2, 21, 12, 1),
                TrackedBo { id: 12, log: log.clone() },
                TrackedLease { id: 12, log: log.clone() },
            )
            .unwrap();

        let _ = table.begin_compose(&[20], 5);

        let immediate = table.disconnect_client(2);
        assert_eq!(immediate.len(), 1);
        assert_eq!(immediate[0].output_id, 12);
        assert!(!table.is_live(21, 12));
        assert!(table.is_live(20, 11), "in-flight BO must stay alive across client disconnect");
        assert_eq!(*log.lock().unwrap(), vec![DropEvent::Bo(12), DropEvent::Lease(12)]);

        let deferred = table.end_compose(5);
        assert_eq!(deferred.len(), 1);
        assert_eq!(deferred[0].output_id, 11);
        assert_eq!(table.live_count(), 0);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                DropEvent::Bo(12),
                DropEvent::Lease(12),
                DropEvent::Bo(11),
                DropEvent::Lease(11),
            ]
        );
    }

    #[test]
    fn rejects_cross_owner_stale_generation_bad_bounds_and_capacity_exhaustion() {
        let mut table: OutputImportTable<(), ()> = OutputImportTable::new();

        assert_eq!(
            table.import(spec(1, 1, 0, 1), (), ()),
            Err(ImportError::InvalidOutputId)
        );
        assert_eq!(
            table.import(spec(1, 1, 1, 0), (), ()),
            Err(ImportError::InvalidGeneration)
        );
        let mut bad_dim = spec(1, 1, 1, 1);
        bad_dim.width = 0;
        assert_eq!(table.import(bad_dim, (), ()), Err(ImportError::InvalidDimensions));
        let mut short_buf = spec(1, 1, 1, 1);
        short_buf.bytes = 80 * 60 * 4 - 1;
        assert_eq!(table.import(short_buf, (), ()), Err(ImportError::InvalidSize));

        table.import(spec(1, 5, 1, 2), (), ()).unwrap();
        assert_eq!(
            table.import(spec(2, 5, 2, 2), (), ()),
            Err(ImportError::WrongOwner)
        );
        assert_eq!(
            table.request_retire(2, 5, 1, 2),
            Err(ImportError::WrongOwner)
        );
        assert_eq!(
            table.import(spec(1, 5, 2, 1), (), ()),
            Err(ImportError::StaleGeneration)
        );
        assert_eq!(
            table.request_retire(1, 5, 1, 1),
            Err(ImportError::StaleGeneration)
        );
        assert_eq!(
            table.import(spec(1, 5, 1, 2), (), ()),
            Err(ImportError::DuplicateOutputId)
        );

        let mut frame = 1u64;
        for id in 2..=(MAX_OUTPUTS_PER_WINDOW as u32) {
            let _ = table.begin_compose(&[5], frame);
            frame += 1;
            table.import(spec(1, 5, id, 2), (), ()).unwrap();
        }
        assert_eq!(table.live_count(), MAX_OUTPUTS_PER_WINDOW);
        let _ = table.begin_compose(&[5], frame);
        assert_eq!(
            table.import(spec(1, 5, 99, 2), (), ()),
            Err(ImportError::CapacityExceeded)
        );
    }

    #[test]
    fn multi_frame_overlap_and_gpu_unbind_hook_preserve_strict_release_order() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        enum Ev {
            BrokerBoDrop(u32),
            GpuVmUnbind(u32),
            OutputLeaseDrop(u32),
        }
        struct BoMark(u32, Arc<Mutex<Vec<Ev>>>);
        impl Drop for BoMark {
            fn drop(&mut self) {
                self.1.lock().unwrap().push(Ev::BrokerBoDrop(self.0));
            }
        }
        struct LeaseMark(u32, Arc<Mutex<Vec<Ev>>>);
        impl Drop for LeaseMark {
            fn drop(&mut self) {
                self.1.lock().unwrap().push(Ev::OutputLeaseDrop(self.0));
            }
        }

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut table = OutputImportTable::new();
        table
            .import(
                spec(1, 7, 1, 1),
                BoMark(1, log.clone()),
                LeaseMark(1, log.clone()),
            )
            .unwrap();

        assert_eq!(table.begin_compose(&[7], 10).len(), 1);
        assert_eq!(table.begin_compose(&[7], 11).len(), 1);

        assert_eq!(
            table
                .import(
                    spec(1, 7, 2, 1),
                    BoMark(2, log.clone()),
                    LeaseMark(2, log.clone()),
                )
                .unwrap(),
            None
        );

        let log_cb = log.clone();
        let rel10 = table.end_compose_with(10, |rels| {
            for r in rels {
                log_cb.lock().unwrap().push(Ev::GpuVmUnbind(r.output_id));
            }
        });
        assert!(rel10.is_empty());
        assert!(table.is_live(7, 1));
        assert!(log.lock().unwrap().is_empty());

        let log_cb = log.clone();
        let rel11 = table.end_compose_with(11, |rels| {
            for r in rels {
                log_cb.lock().unwrap().push(Ev::GpuVmUnbind(r.output_id));
            }
        });
        assert_eq!(rel11.len(), 1);
        assert_eq!(rel11[0].output_id, 1);
        assert!(!table.is_live(7, 1));
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                Ev::BrokerBoDrop(1),
                Ev::GpuVmUnbind(1),
                Ev::OutputLeaseDrop(1),
            ]
        );

        assert!(table.retire_window(9, 7).is_empty());
        assert!(table.is_live(7, 2));
        let log_cb = log.clone();
        let drained = table.drain_all_on_shutdown_with(|rels| {
            for r in rels {
                log_cb.lock().unwrap().push(Ev::GpuVmUnbind(r.output_id));
            }
        });
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].output_id, 2);
        assert_eq!(table.live_count(), 0);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                Ev::BrokerBoDrop(1),
                Ev::GpuVmUnbind(1),
                Ev::OutputLeaseDrop(1),
                Ev::BrokerBoDrop(2),
                Ev::GpuVmUnbind(2),
                Ev::OutputLeaseDrop(2),
            ]
        );
    }
}
