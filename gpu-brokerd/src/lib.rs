//! Minimal standalone Atrium GPU broker (`docs/spec/gpu-brokerd.md`).
//!
//! Security boundary: `gpu-brokerd` runs jailed as `_gpu-broker` (UID `65014`,
//! ruleset `38`, `/dev/atrium-gpu*ctl` only). It never links any shader
//! compiler, Vulkan ICD, or rendering engine, never touches user shader
//! payloads or draw commands, and immediately closes its own copy of every
//! minted client `device_fd` after `SCM_RIGHTS` handoff.

pub mod cache;
pub mod ctl;
pub mod doors;
pub mod policy;
pub mod proto;
pub mod reactor;
