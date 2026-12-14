#![deny(clippy::undocumented_unsafe_blocks)]

pub mod boot_guard;
pub mod client;

pub use boot_guard::{write_boot_file_atomic_with_bak, BootMountOps, BootRwGuard, RealBootMountOps};
pub use client::{ArcaFdeClient, FdeArcaStatus};
