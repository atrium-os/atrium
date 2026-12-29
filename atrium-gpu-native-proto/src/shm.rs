//! Copy-first, validate-second helpers for untrusted shared memory.
//!
//! This module is the ONLY module in `atrium-gpu-native-proto` containing
//! `unsafe` code. Every copy enforces `len <= cap` and `offset + len <= shm_len`
//! BEFORE allocating and uses `core::ptr::read_volatile` to load each byte once
//! into private executor-owned memory, preventing TOCTOU double-fetch races
//! against peer-writable mappings.

use crate::error::{ProtoError, Result};

/// Copy `len` bytes at `offset` from an untrusted shared-memory slice into a
/// private executor-owned `Vec<u8>`, checking `len <= cap` and bounds BEFORE
/// allocating, using volatile byte reads to prevent TOCTOU double-fetch.
pub fn copy_from_shm(shm: &[u8], offset: usize, len: usize, cap: usize) -> Result<Vec<u8>> {
    // SAFETY: `shm.as_ptr()` is valid for reads of `shm.len()` bytes for the
    // duration of this call; bounds and `cap` are verified before any read.
    unsafe { copy_from_shm_ptr(shm.as_ptr(), shm.len(), offset, len, cap) }
}

/// Raw-pointer variant for `mmap`'d shared-memory regions so callers avoid even
/// forming a `&[u8]` slice over concurrently mutable peer memory.
///
/// # Safety
/// `base` must be valid for volatile byte reads over `0..shm_len` for the
/// duration of this call (unless `len == 0`).
pub unsafe fn copy_from_shm_ptr(
    base: *const u8,
    shm_len: usize,
    offset: usize,
    len: usize,
    cap: usize,
) -> Result<Vec<u8>> {
    if len > cap {
        return Err(ProtoError::CapExceeded {
            what: "shm copy",
            got: len as u64,
            max: cap as u64,
        });
    }
    let end = offset
        .checked_add(len)
        .ok_or(ProtoError::ArithmeticOverflow("shm offset + len"))?;
    if end > shm_len {
        return Err(ProtoError::ShmOutOfBounds {
            offset,
            len,
            shm_len,
        });
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    if base.is_null() {
        return Err(ProtoError::ShmOutOfBounds {
            offset,
            len,
            shm_len,
        });
    }
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        // SAFETY: `offset + len <= shm_len` was verified via `checked_add`, so
        // `offset + i < shm_len` cannot overflow or exceed the mapping, and
        // `base` is non-null and valid for `0..shm_len` per caller contract.
        // `read_volatile` forces a single load per byte into private memory,
        // preventing compiler re-fetches from peer-writable SHM after validation.
        let b = unsafe { core::ptr::read_volatile(base.add(offset + i)) };
        out.push(b);
    }
    Ok(out)
}
