//! `atrium-install` — Conditor Graphical OS Installer UI (`docs/spec/conditor.md` §7).
//!
//! Runs jailed as `_installer` with zero block device nodes, zero disk-write
//! privileges, zero parsers, and zero `unsafe` code, communicating exclusively
//! over `CLASS_INSTALLER = 22` with `conditord` (or an in-process `MockBackend`
//! in `--demo` / headless test mode).

#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod backend;
pub mod state;
pub mod views;

pub use backend::{InstallStream, InstallerBackend, IpcBackend, MockBackend};
pub use state::{HostAction, StageStatus, WizardState, WizardStep};
pub use views::WizardView;
