//! `.rtf` (Rich Text Format) in and out.

#[cfg(feature = "read")]
pub mod read;
pub mod write;

#[cfg(feature = "read")]
pub use read::{read, Loaded, RtfError};
pub use write::write;
