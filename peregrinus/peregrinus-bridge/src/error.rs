//! Error types for `peregrinus-bridge`.

use std::io;

use peregrinus_wire::WireError;
use thiserror::Error;

/// Errors returned by Peregrinus bridge components.
#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("FEN1 wire error: {0}")]
    Wire(#[from] WireError),

    #[error("integer overflow while computing {0}")]
    Overflow(&'static str),

    #[error("invalid argument or state: {0}")]
    Invalid(&'static str),

    #[error("texture budget exceeded: used={used} B, requested={requested} B, limit={limit} B")]
    TextureBudgetExceeded {
        used: u64,
        requested: u64,
        limit: u64,
    },

    #[error("Tabula clipboard denied: {0}")]
    ClipboardDenied(&'static str),

    #[error("Monstrator URL rejected: {0}")]
    InvalidUrl(&'static str),

    #[error("audio stream error: {0}")]
    Audio(&'static str),

    #[error("guest execution failed: {0}")]
    Execution(String),
}
