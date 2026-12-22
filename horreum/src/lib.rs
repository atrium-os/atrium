//! Horreum, the backup service (backup.md §13): which versions to keep, the
//! wire its clients speak, and the `/dev/tessera_backup` calls. The daemon
//! (`horreumd`) and the `backup` command are built on this.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod caller;
pub mod cli;
pub mod daemon;
pub mod dev;
pub mod retention;
pub mod schedule;
pub mod service;
pub mod wire;
