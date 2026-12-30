//! Generic bounded, SHA-256-keyed, symlink-safe byte cache for compiled Tier-3 shaders.
//!
//! Re-exported from [`atrium_shader_cache`] so both `aqueduct-gpu-host` and minimal
//! jailed GPU executors (with zero Vulkan or compiler dependencies) share one audited
//! implementation.

pub use atrium_shader_cache::{ByteDiskCache, CacheError, CacheStats};
