//! Clean-room jailed OLE2 binary Visio Drawing (`.vsd`, v6 and v11) importer
//! (docs/spec/officina-diagram.md §4.1, §4.3, §9 D6).
//!
//! `read` compiles only under `feature = "read"` (inside the sandboxed
//! `officina-convert` worker). With `--no-default-features`, this module links
//! zero parsers or decoders.

#[cfg(feature = "read")]
pub mod read;

#[cfg(feature = "read")]
pub use read::{read, Loaded, VsdError, MAX_VSD_POINTERS, MAX_VSD_STREAM_BYTES};

/// Visio binary `VisioDocument` stream signature (20 bytes at offset 0).
pub const VSD_SIGNATURE: &[u8; 20] = b"Visio (TM) Drawing\r\n";

/// Supported Visio binary format major versions: 6 (Visio 2000–2002) and 11 (Visio 2003–2010).
pub const VSD_VERSION_6: u8 = 6;
pub const VSD_VERSION_11: u8 = 11;
