//! Target-independent compiler and ray-tracing lowering seams.
//!
//! GPU backends implement [`TargetCompiler`] and (when ray-tracing pipelines
//! are supported) [`TargetRtLowerer`] so upper layers can configure shader ABI
//! and RT lowering knobs without depending on any vendor-specific compiler crate.

use crate::Function;

/// Target-independent knobs controlling how a GPU backend lowers a [`Function`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetLoweringConfig {
    /// Target hardware subgroup / wavefront width (lanes per wave).
    pub subgroup_size: u32,
    /// Inline push-constant dwords (`0` = indirect pointer; `1..=8` = inline user SGPRs).
    pub inline_push_dwords: u8,
    /// Bitmask of fragment MRT export slots using packed FP16 exports.
    pub fp16_export_mask: u8,
    /// Logical-to-physical fragment color export slot remapping (`0xff` = unused).
    pub mrt_remap: [u8; 4],
    /// Enable bounds-checked, pre-zeroed SSBO/storage loads and guarded stores.
    pub robust_buffer_access: bool,
    /// Enable bounds-checked, pre-zeroed vertex attribute fetches.
    pub robust_vertex_fetch: bool,
    /// Prefer wide-wavefront execution (e.g. Wave64 on AMD GFX) when safe.
    pub wave64: bool,
    /// Enable fused FP16/FP32 output mixing optimizations when safe.
    pub prefer_fma_mix: bool,
    /// Enable non-temporal streaming memory hints on eligible compute kernels.
    pub stream_nt_buffers: bool,
}

impl Default for TargetLoweringConfig {
    fn default() -> Self {
        Self {
            subgroup_size: 32,
            inline_push_dwords: 0,
            fp16_export_mask: 0,
            mrt_remap: [0, 1, 2, 3],
            robust_buffer_access: false,
            robust_vertex_fetch: false,
            wave64: false,
            prefer_fma_mix: false,
            stream_nt_buffers: false,
        }
    }
}

/// Target-independent compiler backend interface from GIR [`Function`] to
/// target ISA bytes/metadata.
pub trait TargetCompiler {
    /// Compiled machine-code artifact produced by this backend.
    type Artifact;
    /// Backend compilation error type.
    type Error;

    /// Stable target architecture identifier (e.g. `"amd-rdna4-gfx12"`).
    fn target_name(&self) -> &'static str;

    /// Native hardware subgroup/wavefront width reported by this compiler target.
    fn native_subgroup_size(&self) -> u32;

    /// Compile an optimized GIR [`Function`] using `config`.
    fn compile_gir(
        &self,
        func: &Function,
        config: &TargetLoweringConfig,
    ) -> Result<Self::Artifact, Self::Error>;
}

/// Target-independent configuration for lowering a ray-tracing pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtLoweringConfig {
    /// Dispatch workgroup local size `(x, y, z)` for linked ray-tracing kernels.
    pub local_size: [u32; 3],
    /// Enable bounds checks on SBT and shader buffer accesses.
    pub robust_buffer_access: bool,
    /// Maximum hardware/software BVH traversal iterations per `Proceed`.
    pub max_traversal_steps: u32,
    /// Use hardware box/triangle intersection instructions when available.
    pub use_hw_box_intersect: bool,
}

impl Default for RtLoweringConfig {
    fn default() -> Self {
        Self {
            local_size: [8, 8, 1],
            robust_buffer_access: false,
            max_traversal_steps: 256,
            use_hw_box_intersect: true,
        }
    }
}

/// Target-independent ray-tracing pipeline lowering interface.
pub trait TargetRtLowerer {
    /// Target-specific ray-tracing pipeline input descriptor.
    type PipelineDesc<'a>;
    /// Compiled ray-tracing pipeline artifact.
    type Artifact;
    /// Lowering or compilation error type.
    type Error;

    /// Stable target identifier (e.g. `"amd-rdna4-gfx12-rt"`).
    fn target_name(&self) -> &'static str;

    /// Lower a multi-stage ray-tracing pipeline into a target artifact.
    fn lower_rt_pipeline<'a>(
        &self,
        desc: &Self::PipelineDesc<'a>,
        config: &RtLoweringConfig,
    ) -> Result<Self::Artifact, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Region, Stage};

    struct MockCompiler;
    impl TargetCompiler for MockCompiler {
        type Artifact = String;
        type Error = ();

        fn target_name(&self) -> &'static str {
            "mock-gpu-v1"
        }

        fn native_subgroup_size(&self) -> u32 {
            16
        }

        fn compile_gir(
            &self,
            func: &Function,
            config: &TargetLoweringConfig,
        ) -> Result<Self::Artifact, Self::Error> {
            Ok(format!(
                "{}:{:?}:sg{}:rb{}",
                self.target_name(),
                func.stage,
                config.subgroup_size,
                u8::from(config.robust_buffer_access)
            ))
        }
    }

    struct MockRtDesc<'a> {
        tag: &'a str,
    }

    struct MockRtLowerer;
    impl TargetRtLowerer for MockRtLowerer {
        type PipelineDesc<'a> = MockRtDesc<'a>;
        type Artifact = String;
        type Error = ();

        fn target_name(&self) -> &'static str {
            "mock-gpu-v1-rt"
        }

        fn lower_rt_pipeline<'a>(
            &self,
            desc: &Self::PipelineDesc<'a>,
            config: &RtLoweringConfig,
        ) -> Result<Self::Artifact, Self::Error> {
            Ok(format!(
                "{}:{}:{:?}",
                self.target_name(),
                desc.tag,
                config.local_size
            ))
        }
    }

    fn run_generic_compiler<C: TargetCompiler>(
        c: &C,
        f: &Function,
        cfg: &TargetLoweringConfig,
    ) -> Result<C::Artifact, C::Error> {
        assert!(!c.target_name().is_empty());
        assert!(c.native_subgroup_size() >= 1);
        c.compile_gir(f, cfg)
    }

    #[test]
    fn target_traits_work_for_generic_consumers() {
        let cfg = TargetLoweringConfig::default();
        assert_eq!(cfg.subgroup_size, 32);
        assert_eq!(cfg.mrt_remap, [0, 1, 2, 3]);
        assert!(!cfg.robust_buffer_access);

        let f = Function {
            name: "main".to_string(),
            stage: Stage::Compute,
            inputs: Vec::new(),
            outputs: Vec::new(),
            local_size: [1, 1, 1],
            types: Vec::new(),
            privates: Vec::new(),
            workgroup_bytes: 0,
            buffers: Vec::new(),
            push_bytes: 0,
            descriptor_arrays: Vec::new(),
            ray_query_arrays: Vec::new(),
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: Region::default(),
        };
        let compiled = run_generic_compiler(&MockCompiler, &f, &cfg).unwrap();
        assert_eq!(compiled, "mock-gpu-v1:Compute:sg32:rb0");

        let rt_cfg = RtLoweringConfig::default();
        assert_eq!(rt_cfg.local_size, [8, 8, 1]);
        assert_eq!(rt_cfg.max_traversal_steps, 256);
        let rt_out = MockRtLowerer
            .lower_rt_pipeline(&MockRtDesc { tag: "uber" }, &rt_cfg)
            .unwrap();
        assert_eq!(rt_out, "mock-gpu-v1-rt:uber:[8, 8, 1]");
    }
}
