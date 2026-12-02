//! Hardened clean-room PlantUML (`.puml` / `.plantuml`) diagram importer.
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker (Capsicum + rlimits, zero external parser crates).

#[cfg(feature = "read")]
pub mod read;

#[cfg(feature = "read")]
pub use read::{
    read, Loaded, PlantUmlError, MAX_LABEL_BYTES, MAX_LINE_BYTES, MAX_PACKAGE_DEPTH,
    MAX_PUML_BYTES, MAX_PUML_EDGES, MAX_PUML_LINES, MAX_PUML_NODES,
};
