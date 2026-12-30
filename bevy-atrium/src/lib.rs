//! Clean-room Bevy 0.20 adapter for Atrium's native retained 3D graphics stack
//! (`bevy/3d_api` → `fresco-3d::Snapshot` → `ludus-render::Renderer<NativeDevice>`
//! → `atrium-gpu-native-executor`).
//!
//! Zero `wgpu`, zero `winit`, zero Vulkan ICD required on Atrium: Bevy ECS meshes,
//! textures, transforms, lights, and PBR materials are cached as retained
//! content-addressed `fresco-3d` resources and rendered through the jailed AGNP
//! native executor with optional §5 System Quality Control (zero-allocation DRS).

#![forbid(unsafe_code)]

pub mod extract;
pub mod material;
pub mod plugin;

pub use extract::{
    affine_to_rows, camera_from_affine, camera_from_transform, extract_snapshot,
    extract_snapshot_with_options, mesh_to_geometry, texture_from_image, transform_to_rows,
    ExtractStats, RetainedAssetCache, MAX_AUTO_BATCHES, MAX_BATCH_ROWS, MAX_CACHED_MESHES,
    MAX_CACHED_TEXTURES, MAX_FRAME_PLACEMENTS, MAX_FRAME_TRIANGLES, MAX_MESH_VERTICES,
};
pub use material::{AtriumAlpha, AtriumMaterial, MaterialBatchKey};
pub use plugin::{
    capture_last_frame, refresh_timing_stats, write_rgba8_ppm, AtriumFrameStats,
    AtriumNativeConfig, AtriumNativePlugin, AtriumPresentTarget, AtriumRenderSet, AtriumTransport,
    MAX_SURFACE_EXTENT,
};
pub use ludus_render::device::{GpuParts, GpuTimestampInfo};
pub use ludus_render::{
    QualityBias, QualityDecision, TargetBudget, ThermalTier,
};
