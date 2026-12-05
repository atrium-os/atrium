//! Error types for GFX12 (RDNA4) BVH8 construction, packing, and traversal.

use core::fmt;

/// Maximum number of primitives supported in a single host build call to
/// prevent unbounded host allocations on untrusted geometry counts.
pub const MAX_PRIMITIVES: usize = 16_777_216;

/// Maximum number of TLAS instances supported in a single host build call.
pub const MAX_INSTANCES: usize = 1_048_576;

/// Errors returned by `atrium-rdna4-rt` encoders, builders, and planners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtError {
    /// A GPU virtual address did not satisfy hardware alignment requirements.
    UnalignedAddress {
        /// Human-readable field name.
        what: &'static str,
        /// Provided GPU virtual address.
        va: u64,
        /// Required alignment in bytes.
        required_align: u64,
    },
    /// A buffer or node slice had an unexpected byte length.
    InvalidLength {
        /// Human-readable structure name.
        what: &'static str,
        /// Minimum or exact expected byte count.
        expected: usize,
        /// Actual byte count provided.
        got: usize,
    },
    /// A node pointer, offset, or index exceeded hardware field bounds.
    OutOfBounds {
        /// Human-readable field name.
        what: &'static str,
        /// Offending value.
        value: u64,
        /// Inclusive upper bound.
        max: u64,
    },
    /// An encoded hardware field held an invalid or unsupported enum value.
    InvalidEncoding {
        /// Human-readable field name.
        what: &'static str,
        /// Raw encoded integer value.
        raw: u32,
    },
    /// A 3x4 instance transform matrix was singular and could not be inverted.
    SingularTransform,
    /// A shader binding table record or stride violated alignment/stride limits.
    InvalidSbt {
        /// Description of the SBT constraint violation.
        reason: &'static str,
    },
}

impl fmt::Display for RtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnalignedAddress { what, va, required_align } => {
                write!(f, "{what} VA {va:#x} is not {required_align}-byte aligned")
            }
            Self::InvalidLength { what, expected, got } => {
                write!(f, "{what}: expected {expected} bytes, got {got}")
            }
            Self::OutOfBounds { what, value, max } => {
                write!(f, "{what} value {value} exceeds maximum {max}")
            }
            Self::InvalidEncoding { what, raw } => {
                write!(f, "invalid {what} encoding: {raw:#x}")
            }
            Self::SingularTransform => write!(f, "3x4 transform matrix is singular"),
            Self::InvalidSbt { reason } => write!(f, "invalid SBT configuration: {reason}"),
        }
    }
}

impl std::error::Error for RtError {}
