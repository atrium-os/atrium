//! What the compiler does not write: the trap, the time counter, the
//! stop, and the first references to the pages a cell shares with the
//! kernel. The crate's only `unsafe` code; each block is a row in
//! `columen/TRUSTED.md`. A wrong line here harms the cell it runs in
//! and nothing of the kernel's.

#[cfg(target_arch = "x86_64")]
pub mod x86_64;

/// The module of the processor this is built for. Everything outside this
/// directory uses that name and no processor's.
#[cfg(target_arch = "x86_64")]
pub use x86_64 as own;
