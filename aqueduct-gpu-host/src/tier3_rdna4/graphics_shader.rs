//! Lower the straight-line vertex-fetch and constant-fragment profile to F6.
//! Only the resolved fragment literals cross the service boundary.
use rspirv::dr::Operand::*;
use rspirv::dr::{Instruction, Operand};
use rspirv::spirv::{self as spv, ExecutionModel, Op, StorageClass as Class};
use std::collections::{HashMap, HashSet};

type Checked<T> = Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum InterfaceDecoration {
    Block,
    LocationZero,
    PositionMember,
    OffsetZero,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Value {
    Void,
    FunctionType,
    Float,
    Int,
    Vec3,
    Vec4,
    PositionBlock,
    Pointer(Class, u32),
    Variable(Class, u32),
    Integer(u32),
    Scalar(u32),
    InputPosition,
    Component(u32),
    Position,
    PositionAddress,
    Color([u32; 4]),
}

fn id(i: &Instruction) -> Checked<u32> {
    i.result_id.ok_or("missing instruction result")
}

fn stage(bytes: &[u8], model: ExecutionModel) -> Checked<Option<[u32; 4]>> {
    if bytes.len() > 4096 || bytes.len() % 4 != 0 {
        return Err("unsupported graphics shader size");
    }
    let m = rspirv::dr::load_bytes(bytes).map_err(|_| "invalid graphics SPIR-V")?;
    let header = m.header.as_ref().ok_or("missing SPIR-V header")?;
    if !(1..=256).contains(&header.bound) || header.version != 0x10000 {
        return Err("unsupported graphics SPIR-V header");
    }
    let mut ids = HashSet::new();
    for i in m.all_inst_iter() {
        if i.result_id
            .is_some_and(|r| r == 0 || r >= header.bound || !ids.insert(r))
        {
            return Err("invalid or repeated result ID");
        }
    }
    let [fun] = m.functions.as_slice() else {
        return Err("expected a single entry function");
    };
    let f = fun.def.as_ref().ok_or("missing function")?;
    let [block] = fun.blocks.as_slice() else {
        return Err("expected a straight-line entry");
    };
    let [entry] = m.entry_points.as_slice() else {
        return Err("expected one entry point");
    };
    let [Operand::ExecutionModel(e), IdRef(main), LiteralString(name), interface @ ..] =
        entry.operands.as_slice()
    else {
        return Err("invalid entry point");
    };
    if *e != model || name != "main" || *main != id(f)? || !fun.parameters.is_empty() {
        return Err("unsupported entry point");
    }
    let mut values = HashMap::new();
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut decorations = HashSet::new();
    let mut expected = HashSet::new();
    let mut color = None;
    let mut stores = 0;
    let mut returned = false;
    let valid_mode = match model {
        ExecutionModel::Vertex => m.execution_modes.is_empty(),
        ExecutionModel::Fragment => {
            matches!(m.execution_modes.as_slice(), [mode] if matches!(mode.operands.as_slice(), [IdRef(target), Operand::ExecutionMode(spv::ExecutionMode::OriginUpperLeft)] if target == main))
        }
        _ => false,
    };
    if !valid_mode
        || m.capabilities.len() != 1
        || m.memory_model.is_none()
        || !matches!(
            block.instructions.last().map(|i| i.class.opcode),
            Some(Op::Return)
        )
    {
        return Err("unsupported execution environment");
    }
    for i in m.all_inst_iter() {
        let ops = i.operands.as_slice();
        let ty = i.result_type.and_then(|t| values.get(&t)).copied();
        let get = |r: &u32| values.get(r).copied();
        let val = match (i.class.opcode, ops) {
            (Op::Capability, [Capability(spv::Capability::Shader)])
            | (
                Op::MemoryModel,
                [AddressingModel(spv::AddressingModel::Logical), MemoryModel(spv::MemoryModel::GLSL450)],
            )
            | (Op::EntryPoint, _)
            | (Op::ExecutionMode, _)
            | (Op::Label, [])
            | (Op::FunctionEnd, []) => continue,
            (Op::Decorate, [IdRef(r), Decoration(spv::Decoration::Block)]) => {
                decorations.insert((*r, InterfaceDecoration::Block));
                continue;
            }
            (Op::Decorate, [IdRef(r), Decoration(spv::Decoration::Location), LiteralBit32(0)]) => {
                decorations.insert((*r, InterfaceDecoration::LocationZero));
                continue;
            }
            (
                Op::MemberDecorate,
                [IdRef(r), LiteralBit32(0), Decoration(spv::Decoration::BuiltIn), BuiltIn(spv::BuiltIn::Position)],
            ) => {
                decorations.insert((*r, InterfaceDecoration::PositionMember));
                continue;
            }
            (
                Op::MemberDecorate,
                [IdRef(r), LiteralBit32(0), Decoration(spv::Decoration::Offset), LiteralBit32(0)],
            ) => {
                decorations.insert((*r, InterfaceDecoration::OffsetZero));
                continue;
            }
            (Op::TypeVoid, []) => Value::Void,
            (Op::TypeFloat, [LiteralBit32(32)]) => Value::Float,
            (Op::TypeInt, [LiteralBit32(32), LiteralBit32(0 | 1)]) => Value::Int,
            (Op::TypeVector, [IdRef(t), LiteralBit32(n)]) if get(t) == Some(Value::Float) => {
                match n {
                    3 => Value::Vec3,
                    4 => Value::Vec4,
                    _ => return Err("unsupported vector width"),
                }
            }
            (Op::TypeStruct, [IdRef(t)]) if get(t) == Some(Value::Vec4) => Value::PositionBlock,
            (Op::TypeFunction, [IdRef(t)]) if get(t) == Some(Value::Void) => Value::FunctionType,
            (Op::TypePointer, [StorageClass(s @ (Class::Input | Class::Output)), IdRef(t)])
                if get(t).is_some() =>
            {
                Value::Pointer(*s, *t)
            }
            (Op::Constant, [LiteralBit32(n)]) if ty == Some(Value::Int) => Value::Integer(*n),
            (Op::Constant, [LiteralBit32(n)])
                if ty == Some(Value::Float) && f32::from_bits(*n).is_finite() =>
            {
                Value::Scalar(*n)
            }
            (Op::Variable, [StorageClass(s)]) => {
                let Some(Value::Pointer(c, t)) = ty else {
                    return Err("invalid variable type");
                };
                if *s != c {
                    return Err("variable storage class mismatch");
                }
                let r = id(i)?;
                match (model, c, get(&t)) {
                    (ExecutionModel::Vertex, Class::Input, Some(Value::Vec3)) => {
                        inputs.push(r);
                        expected.insert((r, InterfaceDecoration::LocationZero));
                    }
                    (ExecutionModel::Vertex, Class::Output, Some(Value::PositionBlock)) => {
                        outputs.push(r);
                        expected.extend([
                            (t, InterfaceDecoration::Block),
                            (t, InterfaceDecoration::PositionMember),
                        ]);
                        if decorations.contains(&(t, InterfaceDecoration::OffsetZero)) {
                            expected.insert((t, InterfaceDecoration::OffsetZero));
                        }
                    }
                    (ExecutionModel::Fragment, Class::Output, Some(Value::Vec4)) => {
                        outputs.push(r);
                        expected.insert((r, InterfaceDecoration::LocationZero));
                    }
                    _ => return Err("unsupported graphics interface variable"),
                }
                Value::Variable(c, t)
            }
            (Op::Function, [FunctionControl(ctrl), IdRef(sig)])
                if ctrl.is_empty()
                    && ty == Some(Value::Void)
                    && get(sig) == Some(Value::FunctionType) =>
            {
                continue
            }
            (Op::Load, [IdRef(src)]) if inputs.as_slice() == [*src] && ty == Some(Value::Vec3) => {
                Value::InputPosition
            }
            (Op::CompositeExtract, [IdRef(src), LiteralBit32(n @ 0..=2)])
                if get(src) == Some(Value::InputPosition) && ty == Some(Value::Float) =>
            {
                Value::Component(*n)
            }
            (
                Op::CompositeConstruct | Op::ConstantComposite,
                [IdRef(a), IdRef(b), IdRef(c), IdRef(d)],
            ) if ty == Some(Value::Vec4) => match [get(a), get(b), get(c), get(d)] {
                [Some(Value::Component(0)), Some(Value::Component(1)), Some(Value::Component(2)), Some(Value::Scalar(w))]
                    if i.class.opcode == Op::CompositeConstruct && w == 1.0f32.to_bits() =>
                {
                    Value::Position
                }
                [Some(Value::Scalar(a)), Some(Value::Scalar(b)), Some(Value::Scalar(c)), Some(Value::Scalar(d))] => {
                    Value::Color([a, b, c, d])
                }
                _ => return Err("unsupported vector construction"),
            },
            (Op::AccessChain, [IdRef(base), IdRef(member)])
                if model == ExecutionModel::Vertex
                    && outputs.as_slice() == [*base]
                    && get(member) == Some(Value::Integer(0))
                    && matches!(ty,Some(Value::Pointer(Class::Output,t)) if get(&t)==Some(Value::Vec4)) =>
            {
                Value::PositionAddress
            }
            (Op::Store, [IdRef(dst), IdRef(src)]) if !returned => {
                match (model, get(dst), get(src)) {
                    (
                        ExecutionModel::Vertex,
                        Some(Value::PositionAddress),
                        Some(Value::Position),
                    ) => {}
                    (ExecutionModel::Fragment, _, Some(Value::Color(rgba)))
                        if outputs.as_slice() == [*dst] =>
                    {
                        color = Some(rgba)
                    }
                    _ => return Err("unsupported graphics shader output"),
                }
                stores += 1;
                continue;
            }
            (Op::Return, []) if !returned => {
                returned = true;
                continue;
            }
            _ => return Err("graphics shader outside the native straight-line profile"),
        };
        values.insert(id(i)?, val);
    }
    let expected_interfaces: HashSet<_> = outputs.iter().chain(&inputs).copied().collect();
    let actual_interfaces: Option<HashSet<_>> = interface
        .iter()
        .map(|o| if let IdRef(r) = o { Some(*r) } else { None })
        .collect();
    if expected != decorations
        || outputs.len() != 1
        || inputs.len() != usize::from(model == ExecutionModel::Vertex)
        || interface.len() != expected_interfaces.len()
        || actual_interfaces != Some(expected_interfaces)
        || !returned
        || stores != 1
    {
        return Err("invalid graphics shader interface or output");
    }
    Ok(color)
}

pub(super) fn pipeline(vs: &[u8], fs: &[u8]) -> Result<[u32; 4], String> {
    stage(vs, ExecutionModel::Vertex)?;
    let color = stage(fs, ExecutionModel::Fragment)?.ok_or("missing fragment color")?;
    if color
        .iter()
        .any(|&bits| !(0.0..=1.0).contains(&f32::from_bits(bits)))
    {
        return Err("fragment color outside the native UNORM profile".into());
    }
    Ok(color)
}

#[cfg(test)]
#[path = "../../../atrium-vk-icd/tests/common/triangle_shaders.rs"]
mod samples;

#[cfg(test)]
mod tests {
    use super::*;
    use rspirv::binary::Assemble;

    #[test]
    fn fragment_constants_follow_the_application() {
        let vs = samples::build_passthrough_vs();
        for rgba in [[1.0, 0.2, 0.2, 1.0], [0.0, 0.25, 0.5, 0.75]] {
            assert_eq!(
                pipeline(&vs, &samples::build_constant_color_fs(rgba)).unwrap(),
                rgba.map(f32::to_bits)
            );
        }
    }

    #[test]
    fn rejects_a_vertex_shader_swizzling_xy() {
        let mut vs = rspirv::dr::load_bytes(samples::build_passthrough_vs()).unwrap();
        let value = vs.functions[0].blocks[0]
            .instructions
            .iter_mut()
            .find(|i| i.class.opcode == Op::CompositeConstruct)
            .unwrap();
        value.operands.swap(0, 1);
        let bytes: Vec<_> = vs
            .assemble()
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert!(pipeline(&bytes, &samples::build_constant_color_fs([1.0; 4])).is_err());
    }
}
