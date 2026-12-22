//! Curia, the Settings app (docs/spec/curia.md). The pages' models are here
//! (pure, tested on the host); `view.rs` draws them, `main.rs` does the I/O.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod app_updates;
pub mod apps;
pub mod bluetooth;
pub mod devices;
pub mod display;
pub mod fde;
pub mod game_mode;
pub mod gpu_trial;
pub mod network;
pub mod power;
pub mod printers;
pub mod backup;
pub mod secure_boot;
pub mod security_keys;
pub mod sound;
pub mod view;
pub mod vpn;
pub mod workspace_access;
