//! SPIR-V constant ids → IR-friendly constant values.
//!
//! Phase 1 v1 stores constants as a side table indexed by
//! SPIR-V id. When the function-translation pass
//! encounters a use of a constant id, it emits an
//! [`atrium_spv_ir::Op::ConstInt`] / `ConstFloat` /
//! `ConstVec` / `ConstNull` instruction with the result
//! mapped back to that id in the SSA renaming map.

use std::collections::HashMap;

use atrium_spv_ir::{FloatKind, IntKind, Op, Type};
use rspirv::dr::{Instruction, Module, Operand};
use rspirv::spirv::{Op as SpvOp, Word};

use crate::error::FrontendError;
use crate::types::TypeContext;

/// One stored SPIR-V constant.
///
/// `result_type` is the SPIR-V id of the constant's
/// result type — looked up against [`TypeContext`] later
/// to construct the IR [`atrium_spv_ir::Value`] when this
/// constant is referenced.
#[derive(Debug, Clone)]
pub struct StoredConstant {
    /// SPIR-V id of the constant's result type.
    pub type_id: Word,
    /// Logical shape of the constant.
    pub kind: ConstantKind,
}

/// Logical structure of a stored constant.
///
/// The function-translation pass uses this to materialise
/// the constant as one or more IR instructions on first
/// use. Scalars become one `Op::ConstInt` or `ConstFloat`;
/// composites become N scalar-defining Insts plus one
/// `Op::ConstVec` aggregating them.
#[derive(Debug, Clone)]
pub enum ConstantKind {
    /// A scalar (int or float). The Op variant carries
    /// the actual value.
    Scalar(Op),
    /// The null / zero value for the constant's type.
    Null,
    /// A composite (vector or matrix) whose elements
    /// are themselves stored constants. SPIR-V ids of
    /// the element constants, in lane order.
    Composite(Vec<Word>),
}

/// Map from SPIR-V constant id → [`StoredConstant`].
#[derive(Debug, Default)]
pub struct ConstantContext {
    pub(crate) constants: HashMap<Word, StoredConstant>,
}

impl ConstantContext {
    /// Walk OpConstant* in declaration order, applying no
    /// spec-constant overrides (each `OpSpecConstant*` keeps
    /// its SPIR-V-declared default).  Convenience wrapper
    /// around [`Self::build_with_spec_overrides`].
    pub fn build(
        module: &Module,
        types: &TypeContext,
    ) -> Result<Self, FrontendError> {
        Self::build_with_spec_overrides(
            module, types, &std::collections::HashMap::new())
    }

    /// Walk OpConstant* / OpSpecConstant* in declaration
    /// order.  `spec_overrides` maps an `OpSpecConstant*`
    /// result id to its host-supplied 32-bit override value
    /// (the value's bit-encoding for f32; non-zero=`true` for
    /// bool).  Missing entries fall through to the
    /// SPIR-V-declared default.
    pub fn build_with_spec_overrides(
        module: &Module,
        types: &TypeContext,
        spec_overrides: &std::collections::HashMap<rspirv::spirv::Word, u32>,
    ) -> Result<Self, FrontendError> {
        let mut ctx = ConstantContext::default();
        for inst in &module.types_global_values {
            let id = match inst.result_id { Some(id) => id, None => continue };
            // Apply spec-constant override if present: rewrite
            // the OpSpecConstant{,True,False}'s payload bytes
            // to the host-supplied value, then fall through to
            // the regular constant decoder.  Composites carry
            // no SpecId of their own — only their scalar
            // operands do, so they need no special handling.
            let mut inst_owned: Option<rspirv::dr::Instruction>;
            let inst: &rspirv::dr::Instruction =
                if let Some(value) = spec_overrides.get(&id).copied() {
                    inst_owned = Some(inst.clone());
                    let cloned = inst_owned.as_mut().unwrap();
                    use rspirv::dr::Operand;
                    use rspirv::spirv::Op as SpvOp;
                    match cloned.class.opcode {
                        SpvOp::SpecConstant => {
                            // Replace the first literal operand.
                            if let Some(slot) = cloned.operands.first_mut() {
                                *slot = Operand::LiteralBit32(value);
                            }
                            // Re-tag as a plain Constant so the
                            // dispatch below decodes it.
                            cloned.class = rspirv::grammar::INSTRUCTION_TABLE.get(
                                SpvOp::Constant);
                        }
                        SpvOp::SpecConstantTrue | SpvOp::SpecConstantFalse => {
                            cloned.class = rspirv::grammar::INSTRUCTION_TABLE.get(
                                if value != 0 { SpvOp::ConstantTrue }
                                else { SpvOp::ConstantFalse });
                        }
                        _ => {}
                    }
                    cloned
                } else {
                    inst
                };
            let constant = match inst.class.opcode {
                // OpSpecConstant{,True,False,Composite} share
                // the exact wire encoding of their OpConstant
                // counterparts -- the only difference is that
                // a Vulkan API caller MAY override the value
                // via VkSpecializationInfo at pipeline-create
                // time.  Tier-2 v1 uses the SPIR-V-declared
                // default value (no VkSpecializationInfo
                // plumbing yet); this covers the common case
                // where the shader's compile-time default
                // matches the host's intent.  Folded here so
                // any later operand resolution treats the
                // spec constant as a regular constant.
                SpvOp::Constant | SpvOp::SpecConstant =>
                    translate_op_constant(inst, types)?,
                SpvOp::ConstantTrue | SpvOp::SpecConstantTrue => StoredConstant {
                    type_id: inst.result_type.ok_or_else(|| FrontendError::Malformed(
                        "ConstantTrue without result type".to_string()))?,
                    kind: ConstantKind::Scalar(Op::ConstInt {
                        value: 1, kind: IntKind::I32,
                    }),
                },
                SpvOp::ConstantFalse | SpvOp::SpecConstantFalse => StoredConstant {
                    type_id: inst.result_type.ok_or_else(|| FrontendError::Malformed(
                        "ConstantFalse without result type".to_string()))?,
                    kind: ConstantKind::Scalar(Op::ConstInt {
                        value: 0, kind: IntKind::I32,
                    }),
                },
                SpvOp::ConstantNull => StoredConstant {
                    type_id: inst.result_type.ok_or_else(|| FrontendError::Malformed(
                        "ConstantNull without result type".to_string()))?,
                    kind: ConstantKind::Null,
                },
                // OpUndef at module scope: any value of the type
                // is a legal refinement — pick zero (= Null).
                // spirv-opt's ssa-rewrite emits these for phi
                // inputs on paths where the value was never
                // assigned, so SSA-legalized shaders need it.
                SpvOp::Undef => StoredConstant {
                    type_id: inst.result_type.ok_or_else(|| FrontendError::Malformed(
                        "Undef without result type".to_string()))?,
                    kind: ConstantKind::Null,
                },
                SpvOp::ConstantComposite | SpvOp::SpecConstantComposite =>
                    translate_constant_composite(inst, &ctx)?,
                // OpSpecConstantOp: constant expression on
                // previously-resolved spec/regular constants.
                // Operand layout: <opcode-literal> <id>...
                // Evaluate at compile time against ctx; the
                // result enters ctx as if it were an OpConstant.
                SpvOp::SpecConstantOp => translate_spec_constant_op(
                    inst, types, &ctx)?,
                _ => continue,
            };
            ctx.constants.insert(id, constant);
        }
        Ok(ctx)
    }

    /// Get a constant by SPIR-V id.
    pub fn get(&self, id: Word) -> Option<&StoredConstant> {
        self.constants.get(&id)
    }

    /// Iterate over every (id, stored-constant) pair.
    /// Used by multi-block translation to pre-materialise
    /// every constant in the entry block so SSA references
    /// from any subsequent block stay dominated.
    pub fn iter(&self) -> impl Iterator<Item = (&Word, &StoredConstant)> {
        self.constants.iter()
    }
}

fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = (bits >> 10) & 0x1f;
    let frac = (bits & 0x03ff) as u32;
    let out = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut m = frac;
            let mut e = 127u32 - 15 + 1;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 0x1f {
        sign | 0x7f80_0000 | (frac << 13)
    } else {
        sign | (((exp as u32) + (127 - 15)) << 23) | (frac << 13)
    };
    f32::from_bits(out)
}

fn translate_op_constant(
    inst: &Instruction,
    types: &TypeContext,
) -> Result<StoredConstant, FrontendError> {
    let type_id = inst.result_type.ok_or_else(|| FrontendError::Malformed(
        "Constant without result type".to_string()))?;
    let ty = types.get(type_id)?;
    match ty {
        Type::I8 | Type::U8 => {
            let bits = match inst.operands.first() {
                Some(Operand::LiteralBit32(v)) => *v & 0xff,
                other => return Err(FrontendError::Malformed(format!(
                    "Constant<i8/u8> expected LiteralBit32, got {other:?}",
                ))),
            };
            let kind = if matches!(ty, Type::I8) { IntKind::I8 } else { IntKind::U8 };
            let value = if matches!(ty, Type::I8) {
                bits as u8 as i8 as i64
            } else {
                bits as i64
            };
            Ok(StoredConstant {
                type_id,
                kind: ConstantKind::Scalar(Op::ConstInt { value, kind }),
            })
        }
        Type::I16 | Type::U16 => {
            let bits = match inst.operands.first() {
                Some(Operand::LiteralBit32(v)) => *v & 0xffff,
                other => return Err(FrontendError::Malformed(format!(
                    "Constant<i16/u16> expected LiteralBit32, got {other:?}",
                ))),
            };
            let kind = if matches!(ty, Type::I16) { IntKind::I16 } else { IntKind::U16 };
            let value = if matches!(ty, Type::I16) {
                bits as u16 as i16 as i64
            } else {
                bits as i64
            };
            Ok(StoredConstant {
                type_id,
                kind: ConstantKind::Scalar(Op::ConstInt { value, kind }),
            })
        }
        Type::I32 | Type::U32 => {
            let bits = match inst.operands.first() {
                Some(Operand::LiteralBit32(v)) => *v,
                other => return Err(FrontendError::Malformed(format!(
                    "Constant<i32/u32> expected LiteralBit32, got {other:?}",
                ))),
            };
            let kind = if matches!(ty, Type::I32) { IntKind::I32 } else { IntKind::U32 };
            let value = if matches!(ty, Type::I32) {
                bits as i32 as i64
            } else {
                bits as i64
            };
            Ok(StoredConstant {
                type_id,
                kind: ConstantKind::Scalar(Op::ConstInt { value, kind }),
            })
        }
        Type::I64 | Type::U64 => {
            // SPIR-V 64-bit constants encode as either a single
            // LiteralBit64 or two LiteralBit32 (low, high). Handle
            // both.
            let value = match inst.operands.first() {
                Some(Operand::LiteralBit64(v)) => *v as i64,
                Some(Operand::LiteralBit32(lo)) => {
                    let hi = match inst.operands.get(1) {
                        Some(Operand::LiteralBit32(v)) => *v,
                        other => return Err(FrontendError::Malformed(format!(
                            "Constant<i64/u64> expected LiteralBit32 high half, got {other:?}",
                        ))),
                    };
                    (((hi as u64) << 32) | (*lo as u64)) as i64
                }
                other => return Err(FrontendError::Malformed(format!(
                    "Constant<i64/u64> expected literal, got {other:?}",
                ))),
            };
            let kind = if matches!(ty, Type::I64) { IntKind::I64 } else { IntKind::U64 };
            Ok(StoredConstant {
                type_id,
                kind: ConstantKind::Scalar(Op::ConstInt { value, kind }),
            })
        }
        Type::F16 => {
            let bits = match inst.operands.first() {
                Some(Operand::LiteralBit32(v)) => (*v & 0xffff) as u16,
                other => return Err(FrontendError::Malformed(format!(
                    "Constant<f16> expected LiteralBit32, got {other:?}",
                ))),
            };
            Ok(StoredConstant {
                type_id,
                kind: ConstantKind::Scalar(Op::ConstFloat {
                    value: f16_bits_to_f32(bits) as f64,
                    kind: FloatKind::F16,
                }),
            })
        }
        Type::F32 => {
            let bits = match inst.operands.first() {
                Some(Operand::LiteralBit32(v)) => *v,
                other => return Err(FrontendError::Malformed(format!(
                    "Constant<f32> expected LiteralBit32, got {other:?}",
                ))),
            };
            Ok(StoredConstant {
                type_id,
                kind: ConstantKind::Scalar(Op::ConstFloat {
                    value: f32::from_bits(bits) as f64,
                    kind: FloatKind::F32,
                }),
            })
        }
        Type::F64 => {
            let bits = match inst.operands.first() {
                Some(Operand::LiteralBit64(v)) => *v,
                Some(Operand::LiteralBit32(lo)) => {
                    let hi = match inst.operands.get(1) {
                        Some(Operand::LiteralBit32(v)) => *v,
                        other => return Err(FrontendError::Malformed(format!(
                            "Constant<f64> expected LiteralBit32 high half, got {other:?}",
                        ))),
                    };
                    ((hi as u64) << 32) | (*lo as u64)
                }
                other => return Err(FrontendError::Malformed(format!(
                    "Constant<f64> expected literal, got {other:?}",
                ))),
            };
            Ok(StoredConstant {
                type_id,
                kind: ConstantKind::Scalar(Op::ConstFloat {
                    value: f64::from_bits(bits),
                    kind: FloatKind::F64,
                }),
            })
        }
        other => Err(FrontendError::Unsupported(format!(
            "OpConstant for type {other:?} not supported",
        ))),
    }
}

/// Evaluate `OpSpecConstantOp` at compile time.
///
/// SPIR-V operand layout:
///   <result_type> <result_id> <sub_opcode:LiteralBit32>
///   <operand_id> [<operand_id>...]
///
/// The sub_opcode literal names another SPIR-V opcode whose
/// operands must already be constants (regular or spec).  We
/// look each operand up in `ctx.constants`, evaluate the
/// expression in Rust, and return the resulting StoredConstant.
///
/// Supported sub-opcodes (the set glslang typically emits for
/// arithmetic on spec constants):
///   IAdd, ISub, IMul, SDiv, UDiv, SRem, SMod, UMod, SNegate
///   BitwiseAnd, BitwiseOr, BitwiseXor
///   ShiftLeftLogical, ShiftRightLogical, ShiftRightArithmetic
///   IEqual, INotEqual,
///   SLessThan, ULessThan, SLessThanEqual, ULessThanEqual,
///   SGreaterThan, UGreaterThan, SGreaterThanEqual,
///   UGreaterThanEqual
///   LogicalNot, LogicalAnd, LogicalOr, LogicalEqual,
///   LogicalNotEqual
///   Select
fn translate_spec_constant_op(
    inst: &Instruction,
    types: &TypeContext,
    ctx: &ConstantContext,
) -> Result<StoredConstant, FrontendError> {
    let type_id = inst.result_type.ok_or_else(|| FrontendError::Malformed(
        "SpecConstantOp without result type".to_string()))?;
    let result_ty = types.get(type_id)?;
    let sub_op = match inst.operands.first() {
        Some(Operand::LiteralSpecConstantOpInteger(op)) => *op,
        Some(Operand::LiteralBit32(v)) => {
            use rspirv::spirv::Op as SpvOp;
            // Map u32 -> SpvOp.  Only the opcodes we evaluate
            // need to round-trip; unknown ones fall through to
            // the Unsupported error below.
            match *v {
                128 => SpvOp::IAdd,
                130 => SpvOp::ISub,
                132 => SpvOp::IMul,
                134 => SpvOp::UDiv,
                135 => SpvOp::SDiv,
                137 => SpvOp::UMod,
                138 => SpvOp::SRem,
                139 => SpvOp::SMod,
                126 => SpvOp::SNegate,
                199 => SpvOp::BitwiseAnd,
                197 => SpvOp::BitwiseOr,
                198 => SpvOp::BitwiseXor,
                196 => SpvOp::ShiftLeftLogical,
                194 => SpvOp::ShiftRightLogical,
                195 => SpvOp::ShiftRightArithmetic,
                170 => SpvOp::IEqual,
                171 => SpvOp::INotEqual,
                177 => SpvOp::SLessThan,
                176 => SpvOp::ULessThan,
                179 => SpvOp::SLessThanEqual,
                178 => SpvOp::ULessThanEqual,
                173 => SpvOp::SGreaterThan,
                172 => SpvOp::UGreaterThan,
                175 => SpvOp::SGreaterThanEqual,
                174 => SpvOp::UGreaterThanEqual,
                // Arc 56: per SPIR-V spec the Logical/Select
                // block runs 164..169.  Previous mapping had
                // 167/168/169 shifted by one (LogicalEqual /
                // LogicalAnd / LogicalNot), which made spec-
                // const OpLogicalAnd evaluate as LogicalEqual
                // ((a!=0) == (b!=0)) -- diverges from true AND
                // semantics on (false, false): AND returns 0,
                // Equal returns 1.  Mapping corrected; Select
                // (169) now reachable.
                164 => SpvOp::LogicalEqual,
                165 => SpvOp::LogicalNotEqual,
                166 => SpvOp::LogicalOr,
                167 => SpvOp::LogicalAnd,
                168 => SpvOp::LogicalNot,
                169 => SpvOp::Select,
                81 => SpvOp::CompositeExtract,
                _ => return Err(FrontendError::Unsupported(format!(
                    "SpecConstantOp sub-opcode literal {v} not recognised"))),
            }
        }
        other => return Err(FrontendError::Malformed(format!(
            "SpecConstantOp expected opcode literal, got {other:?}"))),
    };
    // Pull operand id refs (everything after the opcode literal).
    let mut operand_ids: Vec<Word> = Vec::with_capacity(inst.operands.len());
    for op in inst.operands.iter().skip(1) {
        if let Operand::IdRef(id) = op {
            operand_ids.push(*id);
        }
    }
    let load_int = |id: Word| -> Result<(i64, IntKind), FrontendError> {
        let sc = ctx.constants.get(&id).ok_or_else(||
            FrontendError::Malformed(format!(
                "SpecConstantOp operand {id} not a resolved constant")))?;
        match &sc.kind {
            ConstantKind::Scalar(Op::ConstInt { value, kind }) => Ok((*value, *kind)),
            other => Err(FrontendError::Unsupported(format!(
                "SpecConstantOp expected integer operand, got {other:?}"))),
        }
    };
    let as_signed = |v: i64, k: IntKind| -> i64 {
        match k {
            IntKind::I8 | IntKind::U8 => (v as i8) as i64,
            IntKind::I16 | IntKind::U16 => (v as i16) as i64,
            IntKind::I32 | IntKind::U32 => (v as i32) as i64,
            IntKind::I64 | IntKind::U64 => v,
        }
    };
    let as_unsigned = |v: i64, k: IntKind| -> u64 {
        match k {
            IntKind::I8 | IntKind::U8 => (v as u8) as u64,
            IntKind::I16 | IntKind::U16 => (v as u16) as u64,
            IntKind::I32 | IntKind::U32 => (v as u32) as u64,
            IntKind::I64 | IntKind::U64 => v as u64,
        }
    };
    let shift_mask = |k: IntKind| -> u32 {
        match k {
            IntKind::I8 | IntKind::U8 => 7,
            IntKind::I16 | IntKind::U16 => 15,
            IntKind::I32 | IntKind::U32 => 31,
            IntKind::I64 | IntKind::U64 => 63,
        }
    };
    let kind_from_ty = |ty: &Type| match ty {
        Type::I8 => IntKind::I8,
        Type::U8 => IntKind::U8,
        Type::I16 => IntKind::I16,
        Type::U16 => IntKind::U16,
        Type::I32 | Type::Bool => IntKind::I32,
        Type::U32 => IntKind::U32,
        Type::I64 => IntKind::I64,
        Type::U64 => IntKind::U64,
        _ => IntKind::I32,
    };
    use rspirv::spirv::Op as SpvOp;
    let kind = kind_from_ty(&result_ty);
    // Helper to wrap a computed i64 into a StoredConstant, truncating/sign-extending to `k`.
    let wrap = |v: i64, k: IntKind| {
        let norm = match k {
            IntKind::I8 => (v as i8) as i64,
            IntKind::U8 => (v as u8) as i64,
            IntKind::I16 => (v as i16) as i64,
            IntKind::U16 => (v as u16) as i64,
            IntKind::I32 => (v as i32) as i64,
            IntKind::U32 => (v as u32) as i64,
            IntKind::I64 | IntKind::U64 => v,
        };
        StoredConstant {
            type_id,
            kind: ConstantKind::Scalar(Op::ConstInt { value: norm, kind: k }),
        }
    };
    // Binary integer ops: load two operands (with source IntKind) then evaluate.
    let bin_int = |f: &dyn Fn((i64, IntKind), (i64, IntKind)) -> i64|
        -> Result<StoredConstant, FrontendError>
    {
        if operand_ids.len() < 2 {
            return Err(FrontendError::Malformed(format!(
                "SpecConstantOp {sub_op:?} needs ≥2 operands, got {}",
                operand_ids.len())));
        }
        let a = load_int(operand_ids[0])?;
        let b = load_int(operand_ids[1])?;
        Ok(wrap(f(a, b), kind))
    };
    // Comparison: produce bool (StoredConstant carries i32 1/0).
    let cmp = |f: &dyn Fn((i64, IntKind), (i64, IntKind)) -> bool|
        -> Result<StoredConstant, FrontendError>
    {
        if operand_ids.len() < 2 {
            return Err(FrontendError::Malformed(format!(
                "SpecConstantOp {sub_op:?} needs ≥2 operands, got {}",
                operand_ids.len())));
        }
        let a = load_int(operand_ids[0])?;
        let b = load_int(operand_ids[1])?;
        Ok(wrap(if f(a, b) { 1 } else { 0 }, IntKind::I32))
    };
    let result = match sub_op {
        SpvOp::IAdd => bin_int(&|(a, ka), (b, kb)| {
            as_unsigned(a, ka).wrapping_add(as_unsigned(b, kb)) as i64
        })?,
        SpvOp::ISub => bin_int(&|(a, ka), (b, kb)| {
            as_unsigned(a, ka).wrapping_sub(as_unsigned(b, kb)) as i64
        })?,
        SpvOp::IMul => bin_int(&|(a, ka), (b, kb)| {
            as_unsigned(a, ka).wrapping_mul(as_unsigned(b, kb)) as i64
        })?,
        SpvOp::SDiv => bin_int(&|(a, ka), (b, kb)| {
            let (sa, sb) = (as_signed(a, ka), as_signed(b, kb));
            if sb == 0 { 0 } else { sa.wrapping_div(sb) }
        })?,
        SpvOp::UDiv => bin_int(&|(a, ka), (b, kb)| {
            let (ua, ub) = (as_unsigned(a, ka), as_unsigned(b, kb));
            if ub == 0 { 0 } else { (ua / ub) as i64 }
        })?,
        SpvOp::SRem => bin_int(&|(a, ka), (b, kb)| {
            let (sa, sb) = (as_signed(a, ka), as_signed(b, kb));
            if sb == 0 { 0 } else { sa.wrapping_rem(sb) }
        })?,
        SpvOp::SMod => bin_int(&|(a, ka), (b, kb)| {
            let (sa, sb) = (as_signed(a, ka), as_signed(b, kb));
            if sb == 0 {
                0
            } else {
                let r = sa.wrapping_rem(sb);
                if r != 0 && ((r < 0) != (sb < 0)) {
                    r.wrapping_add(sb)
                } else {
                    r
                }
            }
        })?,
        SpvOp::UMod => bin_int(&|(a, ka), (b, kb)| {
            let (ua, ub) = (as_unsigned(a, ka), as_unsigned(b, kb));
            if ub == 0 { 0 } else { (ua % ub) as i64 }
        })?,
        SpvOp::SNegate => {
            let Some(&op0) = operand_ids.first() else {
                return Err(FrontendError::Malformed(
                    "SpecConstantOp SNegate needs ≥1 operand, got 0".into(),
                ));
            };
            let (a, ka) = load_int(op0)?;
            wrap(as_signed(a, ka).wrapping_neg(), kind)
        }
        SpvOp::BitwiseAnd => bin_int(&|(a, ka), (b, kb)| {
            (as_unsigned(a, ka) & as_unsigned(b, kb)) as i64
        })?,
        SpvOp::BitwiseOr => bin_int(&|(a, ka), (b, kb)| {
            (as_unsigned(a, ka) | as_unsigned(b, kb)) as i64
        })?,
        SpvOp::BitwiseXor => bin_int(&|(a, ka), (b, kb)| {
            (as_unsigned(a, ka) ^ as_unsigned(b, kb)) as i64
        })?,
        SpvOp::ShiftLeftLogical => bin_int(&|(a, ka), (b, kb)| {
            let sh = (as_unsigned(b, kb) as u32) & shift_mask(ka);
            as_unsigned(a, ka).wrapping_shl(sh) as i64
        })?,
        SpvOp::ShiftRightLogical => bin_int(&|(a, ka), (b, kb)| {
            let sh = (as_unsigned(b, kb) as u32) & shift_mask(ka);
            as_unsigned(a, ka).wrapping_shr(sh) as i64
        })?,
        SpvOp::ShiftRightArithmetic => bin_int(&|(a, ka), (b, kb)| {
            let sh = (as_unsigned(b, kb) as u32) & shift_mask(ka);
            as_signed(a, ka).wrapping_shr(sh)
        })?,
        SpvOp::IEqual    => cmp(&|(a, ka), (b, kb)| as_unsigned(a, ka) == as_unsigned(b, kb))?,
        SpvOp::INotEqual => cmp(&|(a, ka), (b, kb)| as_unsigned(a, ka) != as_unsigned(b, kb))?,
        SpvOp::SLessThan         => cmp(&|(a, ka), (b, kb)| as_signed(a, ka) <  as_signed(b, kb))?,
        SpvOp::SLessThanEqual    => cmp(&|(a, ka), (b, kb)| as_signed(a, ka) <= as_signed(b, kb))?,
        SpvOp::SGreaterThan      => cmp(&|(a, ka), (b, kb)| as_signed(a, ka) >  as_signed(b, kb))?,
        SpvOp::SGreaterThanEqual => cmp(&|(a, ka), (b, kb)| as_signed(a, ka) >= as_signed(b, kb))?,
        SpvOp::ULessThan         => cmp(&|(a, ka), (b, kb)| as_unsigned(a, ka) <  as_unsigned(b, kb))?,
        SpvOp::ULessThanEqual    => cmp(&|(a, ka), (b, kb)| as_unsigned(a, ka) <= as_unsigned(b, kb))?,
        SpvOp::UGreaterThan      => cmp(&|(a, ka), (b, kb)| as_unsigned(a, ka) >  as_unsigned(b, kb))?,
        SpvOp::UGreaterThanEqual => cmp(&|(a, ka), (b, kb)| as_unsigned(a, ka) >= as_unsigned(b, kb))?,
        SpvOp::LogicalAnd => cmp(&|(a, _), (b, _)| (a != 0) && (b != 0))?,
        SpvOp::LogicalOr  => cmp(&|(a, _), (b, _)| (a != 0) || (b != 0))?,
        SpvOp::LogicalEqual    => cmp(&|(a, _), (b, _)| (a != 0) == (b != 0))?,
        SpvOp::LogicalNotEqual => cmp(&|(a, _), (b, _)| (a != 0) != (b != 0))?,
        SpvOp::LogicalNot => {
            let Some(&op0) = operand_ids.first() else {
                return Err(FrontendError::Malformed(
                    "SpecConstantOp LogicalNot needs ≥1 operand, got 0".into(),
                ));
            };
            let (a, _) = load_int(op0)?;
            wrap(if a == 0 { 1 } else { 0 }, IntKind::I32)
        }
        SpvOp::Select => {
            if operand_ids.len() < 3 {
                return Err(FrontendError::Malformed(
                    "SpecConstantOp Select needs 3 operands".into()));
            }
            let (cond, _) = load_int(operand_ids[0])?;
            let pick = if cond != 0 {
                operand_ids[1]
            } else {
                operand_ids[2]
            };
            // Clone the picked constant under our result type.
            let sc = ctx.constants.get(&pick).ok_or_else(||
                FrontendError::Malformed(format!(
                    "SpecConstantOp Select operand {pick} not resolved")))?;
            StoredConstant { type_id, kind: sc.kind.clone() }
        }
        SpvOp::CompositeExtract => {
            let comp_id = match inst.operands.get(1) {
                Some(Operand::IdRef(id)) => *id,
                other => {
                    return Err(FrontendError::Malformed(format!(
                        "SpecConstantOp CompositeExtract expected composite IdRef, got {other:?}"
                    )));
                }
            };
            let indices: Vec<u32> = inst
                .operands
                .iter()
                .skip(2)
                .map(|op| match op {
                    Operand::LiteralBit32(idx) => Ok(*idx),
                    other => Err(FrontendError::Malformed(format!(
                        "SpecConstantOp CompositeExtract expected literal index, got {other:?}"
                    ))),
                })
                .collect::<Result<_, _>>()?;
            if indices.is_empty() || indices.len() > 8 {
                return Err(FrontendError::Malformed(format!(
                    "SpecConstantOp CompositeExtract index count {} not in 1..=8",
                    indices.len()
                )));
            }
            let mut cur = ctx.constants.get(&comp_id).ok_or_else(|| {
                FrontendError::Malformed(format!(
                    "SpecConstantOp CompositeExtract operand {comp_id} not a resolved constant"
                ))
            })?;
            for idx in indices {
                match &cur.kind {
                    ConstantKind::Composite(elems) => {
                        let elem_id = elems.get(idx as usize).copied().ok_or_else(|| {
                            FrontendError::Malformed(format!(
                                "SpecConstantOp CompositeExtract index {idx} out of bounds (len {})",
                                elems.len()
                            ))
                        })?;
                        cur = ctx.constants.get(&elem_id).ok_or_else(|| {
                            FrontendError::Malformed(format!(
                                "SpecConstantOp CompositeExtract element {elem_id} not resolved"
                            ))
                        })?;
                    }
                    ConstantKind::Null => {
                        return Ok(StoredConstant {
                            type_id,
                            kind: ConstantKind::Null,
                        });
                    }
                    ConstantKind::Scalar(op) => {
                        return Err(FrontendError::Malformed(format!(
                            "SpecConstantOp CompositeExtract indexed into scalar {op:?}"
                        )));
                    }
                }
            }
            StoredConstant {
                type_id,
                kind: cur.kind.clone(),
            }
        }
        other => return Err(FrontendError::Unsupported(format!(
            "SpecConstantOp sub-opcode {other:?} not supported"))),
    };
    Ok(result)
}

fn translate_constant_composite(
    inst: &Instruction,
    ctx: &ConstantContext,
) -> Result<StoredConstant, FrontendError> {
    let type_id = inst.result_type.ok_or_else(|| FrontendError::Malformed(
        "ConstantComposite without result type".to_string()))?;
    let mut element_ids = Vec::with_capacity(inst.operands.len());
    for op in &inst.operands {
        match op {
            Operand::IdRef(id) => {
                if !ctx.constants.contains_key(id) {
                    return Err(FrontendError::Malformed(format!(
                        "ConstantComposite references unknown constant {id}",
                    )));
                }
                element_ids.push(*id);
            }
            other => return Err(FrontendError::Malformed(format!(
                "ConstantComposite expected IdRef, got {other:?}",
            ))),
        }
    }
    Ok(StoredConstant {
        type_id,
        kind: ConstantKind::Composite(element_ids),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rspirv::dr::Builder;

    /// Arc 56 follow-up: cover the SpecConstantOp Logical /
    /// Select sub-opcodes that the previous numeric-literal
    /// mapping had off-by-one.  Builds a minimal module with
    /// three spec constants and asserts the expression
    /// `Select(LogicalAnd(true, false), 7, 11)` evaluates to
    /// 11 (since true&&false = false, Select picks the false
    /// arm).  Pre-fix this would have either dispatched
    /// LogicalAnd as LogicalEqual (which returns 1 == 0 = false)
    /// — happens to give the same answer here but a different
    /// op semantics — or hit "sub-opcode literal 169 not
    /// recognised" for Select.
    #[test]
    fn spec_constant_op_logical_and_select() {
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let bool_ty = b.type_bool();
        let i32_ty = b.type_int(32, 1);
        let s_true  = b.spec_constant_true(bool_ty);
        let s_false = b.spec_constant_false(bool_ty);
        let s_7  = b.spec_constant_bit32(i32_ty, 7u32);
        let s_11 = b.spec_constant_bit32(i32_ty, 11u32);
        // a_and_b = LogicalAnd(true, false) -- should be false.
        let a_and_b = b.spec_constant_op(bool_ty, SpvOp::LogicalAnd);
        b.module_mut().types_global_values.last_mut().unwrap()
            .operands.push(Operand::IdRef(s_true));
        b.module_mut().types_global_values.last_mut().unwrap()
            .operands.push(Operand::IdRef(s_false));
        // pick = Select(a_and_b, 7, 11) -- false branch -> 11.
        let pick = b.spec_constant_op(i32_ty, SpvOp::Select);
        b.module_mut().types_global_values.last_mut().unwrap()
            .operands.push(Operand::IdRef(a_and_b));
        b.module_mut().types_global_values.last_mut().unwrap()
            .operands.push(Operand::IdRef(s_7));
        b.module_mut().types_global_values.last_mut().unwrap()
            .operands.push(Operand::IdRef(s_11));

        let module = b.module();
        let types = TypeContext::build(&module).expect("types");
        let ctx = ConstantContext::build(&module, &types).expect("constants");
        let sc = ctx.get(pick).expect("pick should be resolved");
        match &sc.kind {
            ConstantKind::Scalar(Op::ConstInt { value, .. }) => {
                assert_eq!(*value, 11,
                    "expected Select(false, 7, 11) -> 11, got {value}");
            }
            other => panic!("expected ConstInt, got {other:?}"),
        }
    }

    fn eval_spec_binop(sub_op: SpvOp, signed: bool, a: u32, b_val: u32) -> i64 {
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let ty = b.type_int(32, u32::from(signed));
        let sa = b.spec_constant_bit32(ty, a);
        let sb = b.spec_constant_bit32(ty, b_val);
        let res = b.spec_constant_op(ty, sub_op);
        let last = b.module_mut().types_global_values.last_mut().unwrap();
        last.operands.push(Operand::IdRef(sa));
        last.operands.push(Operand::IdRef(sb));
        let module = b.module();
        let types = TypeContext::build(&module).expect("types");
        let ctx = ConstantContext::build(&module, &types).expect("constants");
        match &ctx.get(res).expect("resolved").kind {
            ConstantKind::Scalar(Op::ConstInt { value, .. }) => *value,
            other => panic!("expected ConstInt, got {other:?}"),
        }
    }

    #[test]
    fn spec_constant_op_smod_srem_and_unsigned() {
        // SMod: floored signed remainder (non-zero result takes sign of divisor).
        let smod_cases = [
            (7, 3, 1),
            (-7, 3, 2),
            (7, -3, -2),
            (-7, -3, -1),
            (-6, 3, 0),
            (6, -3, 0),
            (7, 0, 0),
            (i32::MIN, -1, 0),
            (i32::MIN, 3, 1),
            (i32::MAX, i32::MIN, -1),
            (i32::MIN, i32::MIN, 0),
            (5, i32::MIN, -2_147_483_643),
        ];
        for (a, b, expected) in smod_cases {
            assert_eq!(
                eval_spec_binop(SpvOp::SMod, true, a as u32, b as u32),
                expected as i64,
                "SMod({a}, {b})"
            );
        }

        // SRem: truncated signed remainder (non-zero result takes sign of dividend).
        let srem_cases = [
            (7, 3, 1),
            (-7, 3, -1),
            (7, -3, 1),
            (-7, -3, -1),
            (7, 0, 0),
            (i32::MIN, -1, 0),
            (i32::MIN, 3, -2),
        ];
        for (a, b, expected) in srem_cases {
            assert_eq!(
                eval_spec_binop(SpvOp::SRem, true, a as u32, b as u32),
                expected as i64,
                "SRem({a}, {b})"
            );
        }

        // SDiv, UDiv, UMod including 0 and i32::MIN / -1.
        assert_eq!(eval_spec_binop(SpvOp::SDiv, true, (-7i32) as u32, 3), -2);
        assert_eq!(eval_spec_binop(SpvOp::SDiv, true, i32::MIN as u32, (-1i32) as u32), i32::MIN as i64);
        assert_eq!(eval_spec_binop(SpvOp::SDiv, true, 7, 0), 0);

        assert_eq!(eval_spec_binop(SpvOp::UDiv, false, u32::MAX, 2), (u32::MAX / 2) as i64);
        assert_eq!(eval_spec_binop(SpvOp::UDiv, false, 7, 0), 0);
        assert_eq!(eval_spec_binop(SpvOp::UMod, false, u32::MAX, 10), (u32::MAX % 10) as i64);
        assert_eq!(eval_spec_binop(SpvOp::UMod, false, 7, 0), 0);
    }

    #[test]
    fn spec_constant_op_literal_bit32_fallback_opcodes() {
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let i32_ty = b.type_int(32, 1);
        let u32_ty = b.type_int(32, 0);
        let s_neg7 = b.spec_constant_bit32(i32_ty, (-7i32) as u32);
        let s_3 = b.spec_constant_bit32(i32_ty, 3u32);
        let u_max = b.spec_constant_bit32(u32_ty, 0x8000_0008u32);
        let u_2 = b.spec_constant_bit32(u32_ty, 2u32);

        let push_lit_op = |b: &mut Builder, ty: Word, lit: u32, lhs: Word, rhs: Word| -> Word {
            let id = b.spec_constant_op(ty, SpvOp::IAdd);
            let inst = b.module_mut().types_global_values.last_mut().unwrap();
            inst.operands[0] = Operand::LiteralBit32(lit);
            inst.operands.push(Operand::IdRef(lhs));
            inst.operands.push(Operand::IdRef(rhs));
            id
        };

        let udiv = push_lit_op(&mut b, u32_ty, 134, u_max, u_2);
        let sdiv = push_lit_op(&mut b, i32_ty, 135, s_neg7, s_3);
        let srem = push_lit_op(&mut b, i32_ty, 138, s_neg7, s_3);
        let smod = push_lit_op(&mut b, i32_ty, 139, s_neg7, s_3);
        let srl = push_lit_op(&mut b, u32_ty, 194, u_max, u_2);
        let sra = push_lit_op(&mut b, i32_ty, 195, s_neg7, u_2);

        let module = b.module();
        let types = TypeContext::build(&module).expect("types");
        let ctx = ConstantContext::build(&module, &types).expect("constants");
        let get_val = |id| match &ctx.get(id).unwrap().kind {
            ConstantKind::Scalar(Op::ConstInt { value, .. }) => *value,
            other => panic!("expected ConstInt, got {other:?}"),
        };
        assert_eq!(get_val(udiv), (0x8000_0008u32 / 2) as i64);
        assert_eq!(get_val(sdiv), -2);
        assert_eq!(get_val(srem), -1);
        assert_eq!(get_val(smod), 2);
        assert_eq!(get_val(srl), (0x8000_0008u32 >> 2) as i64);
        assert_eq!(get_val(sra), (-7i32 >> 2) as i64);
    }

    #[test]
    fn spec_constant_op_unary_missing_operand_errors() {
        for sub_op in [SpvOp::SNegate, SpvOp::LogicalNot] {
            let mut b = Builder::new();
            b.set_version(1, 3);
            b.memory_model(
                rspirv::spirv::AddressingModel::Logical,
                rspirv::spirv::MemoryModel::GLSL450,
            );
            let i32_ty = b.type_int(32, 1);
            b.spec_constant_op(i32_ty, sub_op);
            let module = b.module();
            let types = TypeContext::build(&module).expect("types");
            let err = ConstantContext::build(&module, &types)
                .err()
                .expect("expected Malformed error on 0-operand unary SpecConstantOp");
            assert!(
                matches!(err, FrontendError::Malformed(_)),
                "expected FrontendError::Malformed for {sub_op:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn spec_constant_op_sub32_widths_and_shifts() {
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.capability(rspirv::spirv::Capability::Shader);
        b.capability(rspirv::spirv::Capability::Int8);
        b.capability(rspirv::spirv::Capability::Int16);
        b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let bool_ty = b.type_bool();
        let i8_ty = b.type_int(8, 1);
        let u8_ty = b.type_int(8, 0);
        let i16_ty = b.type_int(16, 1);
        let u16_ty = b.type_int(16, 0);

        let s_neg16_i8 = b.spec_constant_bit32(i8_ty, 0xf0u32);
        let s_2_i8 = b.spec_constant_bit32(i8_ty, 2u32);
        let s_9_i8 = b.spec_constant_bit32(i8_ty, 9u32);
        let s_200_u8 = b.spec_constant_bit32(u8_ty, 200u32);
        let s_100_u8 = b.spec_constant_bit32(u8_ty, 100u32);
        let s_2_u8 = b.spec_constant_bit32(u8_ty, 2u32);
        let s_neg16_i16 = b.spec_constant_bit32(i16_ty, 0xfff0u32);
        let s_2_i16 = b.spec_constant_bit32(i16_ty, 2u32);
        let s_18_i16 = b.spec_constant_bit32(i16_ty, 18u32);
        let s_40000_u16 = b.spec_constant_bit32(u16_ty, 40000u32);
        let s_1000_u16 = b.spec_constant_bit32(u16_ty, 1000u32);

        let push_op = |b: &mut Builder, ty: Word, op: SpvOp, lhs: Word, rhs: Word| -> Word {
            let id = b.spec_constant_op(ty, op);
            let inst = b.module_mut().types_global_values.last_mut().unwrap();
            inst.operands.push(Operand::IdRef(lhs));
            inst.operands.push(Operand::IdRef(rhs));
            id
        };

        // Negative i8 / i16 logical right shift must zero-extend from 8 / 16 bits, not 32 bits.
        let srl_i8 = push_op(&mut b, i8_ty, SpvOp::ShiftRightLogical, s_neg16_i8, s_2_i8);
        let srl_i8_mask = push_op(&mut b, i8_ty, SpvOp::ShiftRightLogical, s_neg16_i8, s_9_i8);
        let srl_i16 = push_op(&mut b, i16_ty, SpvOp::ShiftRightLogical, s_neg16_i16, s_2_i16);
        let sra_i16_mask = push_op(&mut b, i16_ty, SpvOp::ShiftRightArithmetic, s_neg16_i16, s_18_i16);
        // Signed vs unsigned comparisons across u8 / i8 / u16.
        let u8_slt = push_op(&mut b, bool_ty, SpvOp::SLessThan, s_200_u8, s_100_u8);
        let u8_ult = push_op(&mut b, bool_ty, SpvOp::ULessThan, s_200_u8, s_100_u8);
        let i8_ult = push_op(&mut b, bool_ty, SpvOp::ULessThan, s_neg16_i8, s_2_i8);
        let u16_slt = push_op(&mut b, bool_ty, SpvOp::SLessThan, s_40000_u16, s_1000_u16);
        // Division / modulo on narrow signed/unsigned types.
        let i8_udiv = push_op(&mut b, i8_ty, SpvOp::UDiv, s_neg16_i8, s_2_i8);
        let u8_sdiv = push_op(&mut b, u8_ty, SpvOp::SDiv, s_200_u8, s_2_u8);
        let i8_umod = push_op(&mut b, i8_ty, SpvOp::UMod, s_neg16_i8, s_100_u8);

        let module = b.module();
        let types = TypeContext::build(&module).expect("types");
        let ctx = ConstantContext::build(&module, &types).expect("constants");
        let get_val = |id| match &ctx.get(id).unwrap().kind {
            ConstantKind::Scalar(Op::ConstInt { value, .. }) => *value,
            other => panic!("expected ConstInt, got {other:?}"),
        };
        assert_eq!(get_val(srl_i8), 0x3c);
        assert_eq!(get_val(srl_i8_mask), 0x78); // 0xf0 >> (9 & 7 = 1) = 0x78
        assert_eq!(get_val(srl_i16), 0x3ffc);
        assert_eq!(get_val(sra_i16_mask), -4); // -16 >> (18 & 15 = 2) = -4
        assert_eq!(get_val(u8_slt), 1); // (200 as i8 = -56) < 100
        assert_eq!(get_val(u8_ult), 0); // 200 < 100 is false
        assert_eq!(get_val(i8_ult), 0); // 240 < 2 is false
        assert_eq!(get_val(u16_slt), 1); // (40000 as i16 = -25536) < 1000
        assert_eq!(get_val(i8_udiv), 120); // 240 / 2 = 120
        assert_eq!(get_val(u8_sdiv), 228); // (-56 / 2 = -28) as u8 = 228
        assert_eq!(get_val(i8_umod), 40); // 240 % 100 = 40
    }

    #[test]
    fn spec_constant_op_composite_extract_workgroup_size() {
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.capability(rspirv::spirv::Capability::Shader);
        b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let u32_ty = b.type_int(32, 0);
        let uvec3_ty = b.type_vector(u32_ty, 3);
        let sx = b.spec_constant_bit32(u32_ty, 32);
        let sy = b.spec_constant_bit32(u32_ty, 4);
        let sz = b.spec_constant_bit32(u32_ty, 1);
        let wg = b.spec_constant_composite(uvec3_ty, [sx, sy, sz]);

        let extract_lane = |b: &mut Builder, idx: u32| -> Word {
            let id = b.spec_constant_op(u32_ty, SpvOp::CompositeExtract);
            let inst = b.module_mut().types_global_values.last_mut().unwrap();
            inst.operands.push(Operand::IdRef(wg));
            inst.operands.push(Operand::LiteralBit32(idx));
            id
        };
        let lx = extract_lane(&mut b, 0);
        let ly = extract_lane(&mut b, 1);
        let lz = extract_lane(&mut b, 2);

        let module = b.module();
        let types = TypeContext::build(&module).expect("types");
        let ctx = ConstantContext::build(&module, &types).expect("constants");
        let get_val = |id| match &ctx.get(id).unwrap().kind {
            ConstantKind::Scalar(Op::ConstInt { value, .. }) => *value,
            other => panic!("expected ConstInt, got {other:?}"),
        };
        assert_eq!(get_val(lx), 32);
        assert_eq!(get_val(ly), 4);
        assert_eq!(get_val(lz), 1);

        // Out-of-bounds index must fail cleanly with Malformed error.
        let mut b_oob = Builder::new();
        b_oob.set_version(1, 3);
        b_oob.capability(rspirv::spirv::Capability::Shader);
        b_oob.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let u32_ty2 = b_oob.type_int(32, 0);
        let uvec3_ty2 = b_oob.type_vector(u32_ty2, 3);
        let c1 = b_oob.spec_constant_bit32(u32_ty2, 1);
        let wg2 = b_oob.spec_constant_composite(uvec3_ty2, [c1, c1, c1]);
        let _oob = b_oob.spec_constant_op(u32_ty2, SpvOp::CompositeExtract);
        let inst2 = b_oob.module_mut().types_global_values.last_mut().unwrap();
        inst2.operands.push(Operand::IdRef(wg2));
        inst2.operands.push(Operand::LiteralBit32(3));
        let mod_oob = b_oob.module();
        let types2 = TypeContext::build(&mod_oob).expect("types2");
        assert!(matches!(
            ConstantContext::build(&mod_oob, &types2),
            Err(FrontendError::Malformed(_))
        ));
    }
}
