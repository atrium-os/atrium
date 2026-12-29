//! Shared `#![no_std]` Atrium GPU ABI v3 kernel front-end (`atrium-gpu-fe`).
//!
//! Normative spec: `docs/spec/atrium-gpu-abi-v3.md`.
//!
//! Build invariants:
//!   - Compiles both as a standalone Cargo crate (`cargo test` against `MockHwBackend`)
//!     and as a `#[path = "../../atrium-gpu-fe/src/lib.rs"] pub mod fe;` submodule
//!     inside FreeBSD `kmod.rust.mk` kernel modules (`--cfg atrium_kmod`).
//!   - ZERO `crate::` paths anywhere in `src/` (only `super::` / `self::`).
//!   - `#![cfg_attr(not(atrium_kmod), no_std)]` keeps the crate `#![no_std]` on host
//!     builds without emitting an invalid crate-level attribute when included as a
//!     submodule under `kmod.rust.mk` (where the parent `.ko` root already sets `#![no_std]`).

#![cfg_attr(not(atrium_kmod), no_std)]

extern crate alloc;
#[cfg(not(atrium_kmod))]
extern crate std;

pub mod abi;
pub mod account;
pub mod backend;
pub mod bo;
pub mod caps;
pub mod ioctl;
pub mod lease;
pub mod queue;
pub mod sync;
pub mod syncobj;
pub mod telemetry;
pub mod vm;

pub use self::abi::Errno;
pub use self::backend::{CallerCred, DeviceDesc, GpuHwBackend};
pub use self::ioctl::{ClientHandle, ExportedMap, GpuFrontEnd, ShareHandle};
