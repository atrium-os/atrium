//! The directories that a store has for its clients: which one is an
//! entry's own says the plan, by the number of a row here in the rights it
//! gives (`columen_files::calls::reads`), and what that number stands for
//! says the store. Both have it from this table.

/// See [`PLACES`]: that of the boot test's.
pub const TRIAL: usize = 0;

/// Likewise, where the boot test changes files.
pub const TRIAL_CHANGES: usize = 1;

/// Where programs are, each under the hexadecimal digits of its SHA-256
/// (`columen_fetch`).
pub const PROGRAMS: usize = 2;

/// The paths from the volume's root. A row that is there stays: no number
/// is to stand for another directory in the next version.
pub const PLACES: &[&[u8]] = &[b"trial/own", b"trial/changes", b"programs"];
