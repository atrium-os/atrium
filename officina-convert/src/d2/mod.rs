//! Hardened clean-room D2 (`.d2`) diagram importer.
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker (Capsicum + rlimits, zero external parser crates).

#[cfg(feature = "read")]
pub mod read;

#[cfg(feature = "read")]
pub use read::{
    read, D2Error, Loaded, MAX_D2_BYTES, MAX_D2_DEPTH, MAX_D2_EDGES, MAX_D2_LINES, MAX_D2_NODES,
    MAX_LABEL_BYTES, MAX_LINE_BYTES,
};
