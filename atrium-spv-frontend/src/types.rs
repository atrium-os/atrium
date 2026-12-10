//! SPIR-V type ids → [`atrium_spv_ir::Type`].
//!
//! Walks `OpType*` instructions in declaration order and
//! builds an `id -> Type` map. Subsequent passes look up
//! types by SPIR-V id.

use std::collections::HashMap;

use atrium_spv_ir::{ImageDimensionality, StorageClass, Type, VecElement};
use rspirv::dr::{Instruction, Module, Operand};
use rspirv::spirv::{Decoration, Op, StorageClass as SpvStorageClass, Word};

use crate::error::FrontendError;

/// Map from SPIR-V type id → translated IR type.
///
/// Built once at translate-time; consumed by every later
/// pass.
#[derive(Debug, Default)]
pub struct TypeContext {
    pub(crate) types: HashMap<Word, Type>,
    /// Raw `OpType*` instruction for each id; needed by
    /// the interface pass to read structure members,
    /// pointer pointee types, etc., without re-walking the
    /// module.
    pub(crate) raw: HashMap<Word, Instruction>,
    /// `ArrayStride` decoration for each `OpTypeArray` /
    /// `OpTypeRuntimeArray` id.  This is the std430/std140
    /// element stride (including trailing padding) and is the
    /// authoritative byte step for a dynamic AccessChain into
    /// an array — notably for aggregate (struct) elements
    /// whose packed leaf size doesn't capture layout padding.
    pub(crate) array_strides: HashMap<Word, u32>,
}

impl TypeContext {
    /// Walk the module's types and build the map.
    pub fn build(module: &Module) -> Result<Self, FrontendError> {
        let mut ctx = TypeContext::default();
        for inst in &module.types_global_values {
            // OpType* opcodes always have a result id.
            let id = match inst.result_id { Some(id) => id, None => continue };
            // Only handle type opcodes here; constants and
            // variables are processed by other passes.
            match inst.class.opcode {
                Op::TypeVoid | Op::TypeBool | Op::TypeInt | Op::TypeFloat
                | Op::TypeVector | Op::TypeMatrix | Op::TypePointer
                | Op::TypeFunction
                | Op::TypeImage | Op::TypeSampler | Op::TypeSampledImage
                | Op::TypeAccelerationStructureKHR | Op::TypeRayQueryKHR => {
                    ctx.raw.insert(id, inst.clone());
                    let ty = ctx.translate_inst(inst)?;
                    ctx.types.insert(id, ty);
                }
                // TypeStruct / TypeArray have no leaf IR
                // Type (pointers to them get resolved by
                // OpAccessChain in the frontend, before
                // they reach the backend). We still need
                // the raw instruction so the interface
                // pass can walk struct members.
                Op::TypeStruct | Op::TypeArray | Op::TypeRuntimeArray => {
                    ctx.raw.insert(id, inst.clone());
                }
                _ => {}
            }
        }

        // Record ArrayStride decorations (on array type ids).
        for inst in &module.annotations {
            if inst.class.opcode != Op::Decorate { continue; }
            let target = match inst.operands.first() {
                Some(Operand::IdRef(id)) => *id,
                _ => continue,
            };
            let kind = match inst.operands.get(1) {
                Some(Operand::Decoration(d)) => *d,
                _ => continue,
            };
            if kind != Decoration::ArrayStride { continue; }
            if let Some(Operand::LiteralBit32(stride)) = inst.operands.get(2) {
                ctx.array_strides.insert(target, *stride);
            }
        }
        Ok(ctx)
    }

    /// The `ArrayStride` decoration for an array type id, if
    /// present.  Authoritative element step for dynamic
    /// AccessChain address arithmetic.
    pub(crate) fn array_stride(&self, id: Word) -> Option<u32> {
        self.array_strides.get(&id).copied()
    }

    /// Look up a type by SPIR-V id.
    pub fn get(&self, id: Word) -> Result<&Type, FrontendError> {
        self.types.get(&id).ok_or_else(|| FrontendError::Malformed(
            format!("type id {id} not found"),
        ))
    }

    /// Look up the raw `OpType*` instruction by SPIR-V id.
    ///
    /// Used by the interface pass to walk pointer pointee
    /// types and struct members.
    pub fn get_raw(&self, id: Word) -> Result<&Instruction, FrontendError> {
        self.raw.get(&id).ok_or_else(|| FrontendError::Malformed(
            format!("type id {id} not found (raw)"),
        ))
    }

    fn translate_inst(&self, inst: &Instruction) -> Result<Type, FrontendError> {
        match inst.class.opcode {
            Op::TypeVoid => Ok(Type::Void),
            Op::TypeBool => Ok(Type::Bool),
            Op::TypeInt => {
                let width = read_lit(&inst.operands, 0)?;
                let signed = read_lit(&inst.operands, 1)? != 0;
                match (width, signed) {
                    (8, false)  => Ok(Type::U8),
                    (8, true)   => Ok(Type::I8),
                    (16, false) => Ok(Type::U16),
                    (16, true)  => Ok(Type::I16),
                    (32, false) => Ok(Type::U32),
                    (32, true)  => Ok(Type::I32),
                    (64, false) => Ok(Type::U64),
                    (64, true)  => Ok(Type::I64),
                    other => Err(FrontendError::Unsupported(format!(
                        "OpTypeInt width={}, signed={} not supported",
                        other.0, other.1,
                    ))),
                }
            }
            Op::TypeFloat => {
                let width = read_lit(&inst.operands, 0)?;
                match width {
                    16 => Ok(Type::F16),
                    32 => Ok(Type::F32),
                    64 => Ok(Type::F64),
                    other => Err(FrontendError::Unsupported(format!(
                        "OpTypeFloat width={other} not supported (need 16, 32, or 64)",
                    ))),
                }
            }
            Op::TypeVector => {
                let elem_id = read_id(&inst.operands, 0)?;
                let count = read_lit(&inst.operands, 1)?;
                let elem = self.types.get(&elem_id).ok_or_else(||
                    FrontendError::Malformed(format!(
                        "TypeVector references unknown element type {elem_id}",
                    )))?;
                let elem_kind = match elem {
                    Type::F16 => VecElement::F16,
                    Type::F32 => VecElement::F32,
                    Type::F64 => VecElement::F64,
                    Type::I8  => VecElement::I8,
                    Type::U8  => VecElement::U8,
                    Type::I16 => VecElement::I16,
                    Type::U16 => VecElement::U16,
                    Type::I32 => VecElement::I32,
                    Type::U32 => VecElement::U32,
                    Type::I64 => VecElement::I64,
                    Type::U64 => VecElement::U64,
                    // Arc 46: bvec<N> aliased to uvec<N>.
                    // Bools are i32-backed (0 or 1) per
                    // constraint B4, so the bit-level layout
                    // is identical and Any/All/LogicalAnd/Or
                    // can fold them with the existing
                    // bitwise ops.
                    Type::Bool => VecElement::U32,
                    other => return Err(FrontendError::Unsupported(format!(
                        "vector of {other:?} not supported",
                    ))),
                };
                match count {
                    2 => Ok(Type::Vec2(elem_kind)),
                    3 => Ok(Type::Vec3(elem_kind)),
                    4 => Ok(Type::Vec4(elem_kind)),
                    other => Err(FrontendError::Unsupported(format!(
                        "vector length {other} not supported (need 2/3/4)",
                    ))),
                }
            }
            Op::TypeMatrix => {
                // OpTypeMatrix column_type column_count.
                let column_type_id = read_id(&inst.operands, 0)?;
                let column_count = read_lit(&inst.operands, 1)?;
                let col_ty = self.types.get(&column_type_id).ok_or_else(||
                    FrontendError::Malformed(format!(
                        "TypeMatrix column type {column_type_id} unknown")))?;
                let shape = match col_ty {
                    Type::Vec2(e @ (VecElement::F32 | VecElement::F16)) => Some((2u8, *e)),
                    Type::Vec3(e @ (VecElement::F32 | VecElement::F16)) => Some((3u8, *e)),
                    Type::Vec4(e @ (VecElement::F32 | VecElement::F16)) => Some((4u8, *e)),
                    _ => None,
                };
                if let (Ok(cols), Some((rows, elem))) = (u8::try_from(column_count), shape) {
                    if let Some(mat_ty) = Type::matrix(cols, rows, elem) {
                        return Ok(mat_ty);
                    }
                }
                Err(FrontendError::Unsupported(format!(
                    "TypeMatrix ({column_count} cols of {col_ty:?}) not supported \
                     (2..=4 x 2..=4 f16/f32 only)",
                )))
            }
            Op::TypePointer => {
                let storage = read_storage(&inst.operands, 0)?;
                let pointee_id = read_id(&inst.operands, 1)?;
                // The pointee might be an aggregate (Struct
                // / Array) that has no IR Type; we still
                // need a Pointer with *some* pointee for
                // type tracking through Store/AccessChain.
                // Fall back to Void — leaf pointers (used by
                // OpLoad) always go through OpAccessChain,
                // which builds a fresh Pointer with the
                // resolved leaf type, so this placeholder
                // never reaches the backend's load path.
                let pointee = self.types.get(&pointee_id)
                    .cloned()
                    .unwrap_or(Type::Void);
                Ok(Type::Pointer(translate_storage(storage)?, Box::new(pointee)))
            }
            Op::TypeFunction => {
                // Function types aren't represented in
                // atrium-spv-ir as a Type variant — the
                // function's signature lives on the
                // Function struct itself. We never look up
                // a function-type via TypeContext::get(),
                // only via get_raw() during function
                // translation. Return a Void placeholder.
                Ok(Type::Void)
            }
            Op::TypeImage => {
                // OpTypeImage operands: SampledType, Dim,
                // Depth, Arrayed, MS, Sampled, Format,
                // [AccessQualifier].
                let dim_op = inst.operands.get(1)
                    .ok_or_else(|| FrontendError::Malformed(
                        "TypeImage missing Dim operand".to_string()))?;
                let dim = match dim_op {
                    Operand::Dim(d) => *d,
                    _ => return Err(FrontendError::Malformed(
                        "TypeImage operand 1 is not Dim".to_string())),
                };
                let depth = match inst.operands.get(2) {
                    Some(Operand::LiteralBit32(v)) => *v,
                    Some(other) => {
                        return Err(FrontendError::Malformed(format!(
                            "TypeImage operand 2 (Depth) is not LiteralBit32: {other:?}",
                        )));
                    }
                    None => 0,
                };
                let arrayed = match inst.operands.get(3) {
                    Some(Operand::LiteralBit32(v)) => *v != 0,
                    Some(other) => {
                        return Err(FrontendError::Malformed(format!(
                            "TypeImage operand 3 (Arrayed) is not LiteralBit32: {other:?}",
                        )));
                    }
                    None => false,
                };
                let ms = match inst.operands.get(4) {
                    Some(Operand::LiteralBit32(v)) => *v,
                    Some(other) => {
                        return Err(FrontendError::Malformed(format!(
                            "TypeImage operand 4 (MS) is not LiteralBit32: {other:?}",
                        )));
                    }
                    None => 0,
                };
                let sampled = match inst.operands.get(5) {
                    Some(Operand::LiteralBit32(v)) => *v,
                    Some(other) => {
                        return Err(FrontendError::Malformed(format!(
                            "TypeImage operand 5 (Sampled) is not LiteralBit32: {other:?}",
                        )));
                    }
                    None => 0,
                };
                let translated = if matches!(dim, rspirv::spirv::Dim::DimSubpassData) {
                    if arrayed {
                        return Err(FrontendError::Unsupported(format!(
                            "arrayed image dimensionality {dim:?} not supported",
                        )));
                    }
                    if depth != 0 {
                        return Err(FrontendError::Unsupported(format!(
                            "SubpassData image with Depth={depth} not supported",
                        )));
                    }
                    if !matches!(sampled, 0 | 2) {
                        return Err(FrontendError::Unsupported(format!(
                            "SubpassData image with Sampled={sampled} not supported",
                        )));
                    }
                    if ms == 1 {
                        ImageDimensionality::SubpassDataMs
                    } else if ms == 0 {
                        ImageDimensionality::SubpassData
                    } else {
                        return Err(FrontendError::Unsupported(format!(
                            "TypeImage MS={ms} not supported",
                        )));
                    }
                } else if ms == 1 {
                    if !arrayed && matches!(dim, rspirv::spirv::Dim::Dim2D) {
                        ImageDimensionality::Dim2DMS
                    } else {
                        return Err(FrontendError::Unsupported(format!(
                            "multisampled image dim={dim:?} arrayed={arrayed} not supported",
                        )));
                    }
                } else if ms > 1 {
                    return Err(FrontendError::Unsupported(format!(
                        "TypeImage MS={ms} not supported",
                    )));
                } else if arrayed {
                    match dim {
                        rspirv::spirv::Dim::Dim1D => ImageDimensionality::Dim1DArray,
                        rspirv::spirv::Dim::Dim2D => ImageDimensionality::Dim2DArray,
                        rspirv::spirv::Dim::DimCube => ImageDimensionality::CubeArray,
                        other => {
                            return Err(FrontendError::Unsupported(format!(
                                "arrayed image dimensionality {other:?} not supported",
                            )));
                        }
                    }
                } else {
                    translate_dim(dim)?
                };
                Ok(Type::Image(translated))
            }
            Op::TypeSampler => Ok(Type::Sampler),
            Op::TypeSampledImage => {
                // SampledImage operand 0 is the underlying image type id.
                let img_id = read_id(&inst.operands, 0)?;
                let img = self.types.get(&img_id).ok_or_else(||
                    FrontendError::Malformed(format!(
                        "TypeSampledImage references unknown image type {img_id}",
                    )))?;
                let dim = match img {
                    Type::Image(d) if d.is_subpass() => {
                        return Err(FrontendError::Unsupported(
                            "TypeSampledImage cannot wrap SubpassData image".to_string(),
                        ));
                    }
                    Type::Image(d) => *d,
                    other => return Err(FrontendError::Malformed(format!(
                        "TypeSampledImage's image is not an Image type: {other:?}",
                    ))),
                };
                Ok(Type::SampledImage(dim))
            }
            Op::TypeAccelerationStructureKHR => Ok(Type::AccelerationStructure),
            Op::TypeRayQueryKHR => Ok(Type::RayQuery),
            other => Err(FrontendError::Internal(format!(
                "translate_inst called on non-type opcode {other:?}",
            ))),
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────

fn read_id(operands: &[Operand], i: usize) -> Result<Word, FrontendError> {
    match operands.get(i) {
        Some(Operand::IdRef(id)) => Ok(*id),
        Some(other) => Err(FrontendError::Malformed(format!(
            "expected IdRef at operand {i}, got {other:?}",
        ))),
        None => Err(FrontendError::Malformed(format!(
            "missing operand {i}",
        ))),
    }
}

fn read_lit(operands: &[Operand], i: usize) -> Result<u32, FrontendError> {
    match operands.get(i) {
        Some(Operand::LiteralBit32(v)) => Ok(*v),
        Some(other) => Err(FrontendError::Malformed(format!(
            "expected LiteralBit32 at operand {i}, got {other:?}",
        ))),
        None => Err(FrontendError::Malformed(format!(
            "missing operand {i}",
        ))),
    }
}

fn read_storage(operands: &[Operand], i: usize) -> Result<SpvStorageClass, FrontendError> {
    match operands.get(i) {
        Some(Operand::StorageClass(sc)) => Ok(*sc),
        Some(other) => Err(FrontendError::Malformed(format!(
            "expected StorageClass at operand {i}, got {other:?}",
        ))),
        None => Err(FrontendError::Malformed(format!(
            "missing operand {i}",
        ))),
    }
}

/// SPIR-V `StorageClass` → IR `StorageClass`.
pub(crate) fn translate_storage(sc: SpvStorageClass) -> Result<StorageClass, FrontendError> {
    match sc {
        SpvStorageClass::Input         => Ok(StorageClass::Input),
        SpvStorageClass::Output        => Ok(StorageClass::Output),
        SpvStorageClass::Uniform       => Ok(StorageClass::Uniform),
        SpvStorageClass::UniformConstant => Ok(StorageClass::UniformConstant),
        SpvStorageClass::StorageBuffer => Ok(StorageClass::StorageBuffer),
        SpvStorageClass::PushConstant  => Ok(StorageClass::PushConstant),
        SpvStorageClass::Function      => Ok(StorageClass::Function),
        SpvStorageClass::Private       => Ok(StorageClass::Private),
        SpvStorageClass::Workgroup     => Ok(StorageClass::Workgroup),
        SpvStorageClass::Image         => Ok(StorageClass::Image),
        SpvStorageClass::RayPayloadKHR => Ok(StorageClass::RayPayload),
        SpvStorageClass::IncomingRayPayloadKHR => Ok(StorageClass::IncomingRayPayload),
        SpvStorageClass::HitAttributeKHR => Ok(StorageClass::HitAttribute),
        SpvStorageClass::CallableDataKHR => Ok(StorageClass::CallableData),
        SpvStorageClass::IncomingCallableDataKHR => Ok(StorageClass::IncomingCallableData),
        SpvStorageClass::ShaderRecordBufferKHR => Ok(StorageClass::ShaderRecordBuffer),
        SpvStorageClass::PhysicalStorageBuffer => Ok(StorageClass::PhysicalStorageBuffer),
        other => Err(FrontendError::Unsupported(format!(
            "storage class {other:?} not supported",
        ))),
    }
}

fn translate_dim(d: rspirv::spirv::Dim) -> Result<ImageDimensionality, FrontendError> {
    use rspirv::spirv::Dim;
    match d {
        Dim::Dim1D     => Ok(ImageDimensionality::Dim1D),
        Dim::Dim2D     => Ok(ImageDimensionality::Dim2D),
        Dim::Dim3D     => Ok(ImageDimensionality::Dim3D),
        Dim::DimCube   => Ok(ImageDimensionality::Cube),
        Dim::DimRect   => Ok(ImageDimensionality::Rect),
        Dim::DimBuffer => Ok(ImageDimensionality::Buffer),
        Dim::DimSubpassData => Ok(ImageDimensionality::SubpassData),
        other => Err(FrontendError::Unsupported(format!(
            "image dimensionality {other:?} not supported",
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rspirv::dr::{Builder, Module};
    use rspirv::spirv::{AddressingModel, Capability, Dim, ImageFormat, MemoryModel};

    #[test]
    fn type_image_rejects_non_literal_arrayed_operand() {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let f32_t = b.type_float(32, None);
        let mut m: Module = b.module();
        let img_id = 100;
        m.types_global_values.push(Instruction::new(
            Op::TypeImage,
            None,
            Some(img_id),
            vec![
                Operand::IdRef(f32_t),
                Operand::Dim(Dim::Dim2D),
                Operand::LiteralBit32(0),
                Operand::IdRef(1),
                Operand::LiteralBit32(0),
                Operand::LiteralBit32(1),
                Operand::ImageFormat(ImageFormat::Unknown),
            ],
        ));
        let err = TypeContext::build(&m).expect_err("non-LiteralBit32 Arrayed operand must fail");
        assert!(matches!(err, FrontendError::Malformed(_)), "got {err:?}");
    }
}
