//! `atrium-rdna4-rt` — Native AMD GFX12 (RDNA4 / Navi 48 / RTIP 3.1) BVH8
//! acceleration structures, host/SPIR-V builders, SBT planner, and software
//! traversal oracle.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod builder;
pub mod descriptor;
pub mod error;
pub mod gpu_builder;
pub mod nodes;
pub mod oracle;
pub mod sbt;

pub use builder::{
    build_blas, build_blas_aabbs, build_tlas, morton30, refit_blas, refit_blas_geometries,
    refit_tlas, AabbInput, BlasGeometryInput, BuildOptions, BuildQuality, BuiltBvh, InstanceInput,
    MeshGeometry, TriangleInput,
};
pub use descriptor::{
    bvh_rsrc_descriptor, bvh_rsrc_descriptor_with_flags, decode_bvh_rsrc_descriptor, BoxSortMode,
    BvhRsrcInfo, BVH_BASE_VA_ALIGN, BVH_MIN_SIZE_BYTES, SQ_RSRC_IMG_TYPE_BVH,
};
pub use error::{RtError, MAX_INSTANCES, MAX_PRIMITIVES};
pub use gpu_builder::{
    emit_aabb_morton_spirv, emit_bvh8_encode_spirv, emit_lbvh_hierarchy_spirv, parse_spirv_words,
    spirv_words_to_bytes, GpuBvhBuilderShaders, BUILDER_LOCAL_SIZE_X,
};
pub use nodes::{
    instance_flags, invert_3x4, node_ptr_byte_offset, node_ptr_type, pack_node_ptr,
    AccelStructHeader, AccelStructKind, BoxChildInput, ChildInfo, HwInstanceNode, NodeType,
    PrimitiveStructure, PrimitiveTriangle, QuantizedBvh8BoxNode, ACCEL_HEADER_BYTES,
    ACCEL_HEADER_MAGIC, INVALID_NODE, NODE_ALIGN_BYTES, NODE_DWORDS, OBB_IDENTITY_INDEX,
    QUANTIZED_BVH8_NODE_OFFSET_PARENT_POINTER, ROOT_NODE_PTR,
    RTIP3_1_INSTANCE_NODE_PARENT_POINTER_OFFSET, TRI_PAIR_DESC_BITS,
};
pub use oracle::{
    image_bvh8_intersect_box, ray_flags, trace_blas, trace_tlas, BlasBinding, Ray, RayHit,
    MAX_TRAVERSAL_STACK, MAX_TRAVERSAL_STEPS,
};
pub use sbt::{
    RtDispatchPlan, SbtLayout, SbtProperties, SbtRecord, SbtRegion, MAX_TRACE_DIM,
};
