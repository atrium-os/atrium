//! Moderamen — Atrium Game Mode Focus Lease policy coordinator (`docs/spec/game-mode.md`).
//!
//! Runs strictly unprivileged as `_moderamen` with zero direct `rctl(4)` or
//! `pf(4)` privileges, no access to user files, no secrets, and no app pixels.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod acpi_probe;
pub mod auth;
pub mod downstream;
pub mod identity;
pub mod laminar_ctl;
pub mod lease;
pub mod power;
pub mod power_actuator;
pub mod proto;
pub mod seat;
pub mod server;
pub mod status;
pub mod user_config;
