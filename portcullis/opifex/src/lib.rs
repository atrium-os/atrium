//! Opifex, Atrium's package system (docs/spec/opifex.md). The library behind
//! the `opifex` CLI, `opifexd` and the `opifex-check` worker.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod advisory;
pub mod app;
pub mod archive;
pub mod catalogs;
pub mod content;
pub mod daemon;
pub mod driver;
pub mod fdpass;
pub mod fetch;
pub mod font;
pub mod health;
pub mod installed;
pub mod inventory;
pub mod layer;
pub mod moderamen;
pub mod proto;
pub mod renderer;
pub mod revision;
pub mod rp;
pub mod runtime;
pub mod sign;
pub mod updates;

pub mod shared_runtime;
