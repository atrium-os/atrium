//! Opaque-box E2E test harness for Peregrinus Windows Native Scenegraph &
//! Atrium Look-and-Feel (Feature F16).
//!
//! All modules interact strictly through public wire, bridge, manifest,
//! `fresco-protocol`/`fresco-client`/`aqueduct`, and `forum-ctl` interfaces.

#![forbid(unsafe_code)]

pub mod guest;
pub mod mock_forum_status;
pub mod mock_frescod;
pub mod tokens;
