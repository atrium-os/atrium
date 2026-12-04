//! OpenDocument Drawing (`.odg`, ODF 1.3) in and out (`docs/spec/officina-diagram.md` §4.1, §4.3, §9 D5).
//!
//! `read` compiles only under `feature = "read"` (inside the sandboxed
//! `officina-convert` worker). `write` compiles unconditionally with zero XML
//! or image parsers so `atrium-diagram` can link `officina-convert` with
//! `default-features = false`.

#[cfg(feature = "read")]
pub mod read;
pub mod write;

#[cfg(feature = "read")]
pub use read::{read, Loaded, OdgError};
pub use write::{write, write_bytes};

/// Canonical ODF 1.3 Drawing MIME type (stored uncompressed first in ZIP).
pub const MIME_ODG: &str = "application/vnd.oasis.opendocument.graphics";

/// Hard upper bound on serialized `.odg` ZIP package output (`32 MiB`).
pub const MAX_ODG_EXPORT_BYTES: usize = 32 << 20;
