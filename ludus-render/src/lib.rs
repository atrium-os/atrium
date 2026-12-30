//! Ludus's real-time renderer: layer 2 of the scene worker
//! (docs/spec/ludus.md §5), written against the device interface of layer 3
//! (§6). It takes the worker's resolved scene and never sees a game's bytes.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod device;
pub mod display;
pub mod input;
pub mod native;
pub mod quality;
mod shared;
mod scene;
pub mod vulkan;
pub mod worker;

pub use quality::{
    QualityBias, QualityController, QualityDecision, TargetBudget, TargetSmoothness, ThermalTier,
};
pub use scene::{Frame, Renderer, ShaderFiles, Shaders, PROBES, probe_arm, SHADOW_DISTANCE};
