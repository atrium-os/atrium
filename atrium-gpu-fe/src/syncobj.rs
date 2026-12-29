// 64-bit monotonic timeline syncobj with sticky error propagation.
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §2.3, §4.2 (TIMELINE_ERROR).
// Lock level: `syncobj.mtx` (level 6, non-sleepable leaf mutex).

use alloc::sync::Arc;

use super::abi::{Errno, ATRIUM_GPU_ERR_NONE, ATRIUM_GPU_NOTE_ERROR};
use super::account::Charge;
use super::sync::FeMtx;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncobjSnapshot {
    pub value: u64,
    pub error: u32,
    pub error_value: u64,
    pub note_flags: u32,
}

#[derive(Debug)]
struct SyncobjInner {
    value: u64,
    error: u32,
    error_value: u64,
    note_flags: u32,
}

/// Kernel syncobj timeline object.
#[derive(Debug)]
pub struct Syncobj {
    id: u64,
    device_id: u64,
    _charge: Charge,
    inner: FeMtx<SyncobjInner>,
}

impl Syncobj {
    pub fn new(id: u64, device_id: u64, charge: Charge) -> Arc<Self> {
        Arc::new(Self {
            id,
            device_id,
            _charge: charge,
            inner: FeMtx::new(SyncobjInner {
                value: 0,
                error: ATRIUM_GPU_ERR_NONE,
                error_value: 0,
                note_flags: 0,
            }),
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn device_id(&self) -> u64 {
        self.device_id
    }

    /// Monotonically advance the timeline counter to `value`.
    pub fn signal(&self, value: u64) -> Result<(), Errno> {
        if value == 0 {
            return Err(Errno::Einval);
        }
        let mut s = self.inner.lock();
        if value > s.value {
            s.value = value;
        }
        Ok(())
    }

    /// Record a fault/hang/dependency error at `at_value` and set `ATRIUM_GPU_NOTE_ERROR`.
    pub fn mark_error(&self, err_code: u32, at_value: u64) {
        let mut s = self.inner.lock();
        if s.error == ATRIUM_GPU_ERR_NONE {
            s.error = err_code;
            s.error_value = at_value;
        }
        s.note_flags |= ATRIUM_GPU_NOTE_ERROR;
    }

    pub fn snapshot(&self) -> SyncobjSnapshot {
        let s = self.inner.lock();
        SyncobjSnapshot {
            value: s.value,
            error: s.error,
            error_value: s.error_value,
            note_flags: s.note_flags,
        }
    }

    /// Non-blocking / host-deterministic wait check for timeline point `target`.
    /// Returns `Ok(())` when `value >= target` and no error was recorded at or
    /// before `target`, `Err(Errno::Eio)` if errored, or `Err(Errno::Etimedout)`
    /// if not yet signalled.
    pub fn check_wait(&self, target: u64) -> Result<(), Errno> {
        let s = self.inner.lock();
        if s.error != ATRIUM_GPU_ERR_NONE && (s.error_value == 0 || s.error_value <= target) {
            return Err(Errno::Eio);
        }
        if s.value >= target {
            Ok(())
        } else {
            Err(Errno::Etimedout)
        }
    }
}
