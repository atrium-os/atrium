//! Resolve straight-line shader semantics before selecting a typed F6 graphics pipeline.
use rspirv::dr::Operand::*;
use rspirv::dr::{Instruction, Operand};
use rspirv::spirv::{self as spv, ExecutionModel, Op, StorageClass as Class};
use std::collections::{HashMap, HashSet};

type Checked<T> = Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum InterfaceDecoration {
    Block,
    Location(u32),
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
    InputColor,
    Component(u32),
    Position,
    PositionAddress,
    Color([u32; 4]),
}

fn id(i: &Instruction) -> Checked<u32> {
    i.result_id.ok_or("missing instruction result")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FragmentColor {
    Constant([u32; 4]),
    Interpolated,
}

impl FragmentColor {
    pub fn request(self, id: u32) -> fresco_split::gpu::GpuMsg {
        use fresco_split::gpu::GpuMsg;
        match self {
            Self::Constant(rgba) => GpuMsg::GraphicsPipeline { id, rgba },
            Self::Interpolated => GpuMsg::GraphicsVaryingPipeline { id },
        }
    }

    pub fn vertex_stride(self) -> u32 {
        match self {
            Self::Constant(_) => 12,
            Self::Interpolated => 28,
        }
    }
}

enum Stage {
    Vertex { exports_color: bool },
    Fragment(FragmentColor),
}

fn stage(bytes: &[u8], model: ExecutionModel) -> Checked<Stage> {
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
    let mut position_in = None;
    let mut position_block = None;
    let mut color_in = None;
    let mut color_out = None;
    let mut decorations = HashSet::new();
    let mut expected = HashSet::new();
    let mut color = None;
    let mut position_written = false;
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
            (
                Op::Decorate,
                [IdRef(r), Decoration(spv::Decoration::Location), LiteralBit32(loc @ 0..=1)],
            ) => {
                decorations.insert((*r, InterfaceDecoration::Location(*loc)));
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
                let slot = match (model, c, get(&t)) {
                    (ExecutionModel::Vertex, Class::Input, Some(Value::Vec3)) => {
                        expected.insert((r, InterfaceDecoration::Location(0)));
                        &mut position_in
                    }
                    (ExecutionModel::Vertex, Class::Output, Some(Value::PositionBlock)) => {
                        expected.extend([
                            (t, InterfaceDecoration::Block),
                            (t, InterfaceDecoration::PositionMember),
                        ]);
                        if decorations.contains(&(t, InterfaceDecoration::OffsetZero)) {
                            expected.insert((t, InterfaceDecoration::OffsetZero));
                        }
                        &mut position_block
                    }
                    (
                        ExecutionModel::Vertex | ExecutionModel::Fragment,
                        Class::Input,
                        Some(Value::Vec4),
                    ) => {
                        let location = u32::from(model == ExecutionModel::Vertex);
                        expected.insert((r, InterfaceDecoration::Location(location)));
                        &mut color_in
                    }
                    (_, Class::Output, Some(Value::Vec4)) => {
                        expected.insert((r, InterfaceDecoration::Location(0)));
                        &mut color_out
                    }
                    _ => return Err("unsupported graphics interface variable"),
                };
                if slot.replace(r).is_some() {
                    return Err("duplicate graphics interface");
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
            (Op::Load, [IdRef(src)]) if position_in == Some(*src) && ty == Some(Value::Vec3) => {
                Value::InputPosition
            }
            (Op::Load, [IdRef(src)]) if color_in == Some(*src) && ty == Some(Value::Vec4) => {
                Value::InputColor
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
                    && position_block == Some(*base)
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
                    ) if !position_written => {
                        position_written = true;
                    }
                    (_, _, Some(Value::InputColor))
                        if color_out == Some(*dst) && color.is_none() =>
                    {
                        color = Some(FragmentColor::Interpolated);
                    }
                    (ExecutionModel::Fragment, _, Some(Value::Color(rgba)))
                        if color_out == Some(*dst) && color.is_none() =>
                    {
                        color = Some(FragmentColor::Constant(rgba));
                    }
                    _ => return Err("unsupported graphics shader output"),
                }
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
    let expected_interfaces: HashSet<_> = [position_in, position_block, color_in, color_out]
        .into_iter()
        .flatten()
        .collect();
    let actual_interfaces: Option<HashSet<_>> = interface
        .iter()
        .map(|o| if let IdRef(r) = o { Some(*r) } else { None })
        .collect();
    if expected != decorations
        || interface.len() != expected_interfaces.len()
        || actual_interfaces != Some(expected_interfaces)
        || !returned
    {
        return Err("invalid graphics shader interface or output");
    }
    match model {
        ExecutionModel::Vertex
            if position_written
                && position_in.is_some()
                && position_block.is_some()
                && color_in.is_some() == color_out.is_some()
                && color_out.is_some() == color.is_some() =>
        {
            Ok(Stage::Vertex {
                exports_color: color.is_some(),
            })
        }
        ExecutionModel::Fragment => {
            let color = color.ok_or("missing fragment output")?;
            if color_in.is_some() != (color == FragmentColor::Interpolated) {
                return Err("fragment input does not match output");
            }
            Ok(Stage::Fragment(color))
        }
        _ => Err("incomplete shader interface"),
    }
}

pub(super) fn pipeline(vs: &[u8], fs: &[u8]) -> Result<FragmentColor, String> {
    let Stage::Vertex { exports_color } = stage(vs, ExecutionModel::Vertex)? else {
        return Err("missing vertex stage".into());
    };
    let Stage::Fragment(color) = stage(fs, ExecutionModel::Fragment)? else {
        return Err("missing fragment stage".into());
    };
    if exports_color != (color == FragmentColor::Interpolated) {
        return Err("unmatched smooth color interface".into());
    }
    if let FragmentColor::Constant(rgba) = color {
        if rgba
            .iter()
            .any(|&bits| !(0.0..=1.0).contains(&f32::from_bits(bits)))
        {
            return Err("fragment color outside the native UNORM profile".into());
        }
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
                FragmentColor::Constant(rgba.map(f32::to_bits))
            );
        }
    }

    fn encoded(module: &rspirv::dr::Module) -> Vec<u8> {
        module
            .assemble()
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    #[test]
    fn smooth_color_links_only_matching_stages() {
        let vs = samples::build_vertex_color_vs();
        let fs = samples::build_vertex_color_fs();
        assert_eq!(pipeline(&vs, &fs).unwrap(), FragmentColor::Interpolated);
        let msg = pipeline(&vs, &fs).unwrap().request(7);
        assert_eq!(
            fresco_split::gpu::GpuMsg::decode(&msg.encode()).unwrap(),
            fresco_split::gpu::GpuMsg::GraphicsVaryingPipeline { id: 7 }
        );
        assert!(pipeline(&samples::build_passthrough_vs(), &fs).is_err());
        assert!(pipeline(&vs, &samples::build_constant_color_fs([1.; 4])).is_err());
    }

    #[test]
    fn vertex_color_needs_exact_location_smooth_interpolation_and_color_store() {
        let vs = samples::build_vertex_color_vs();
        let fs = samples::build_vertex_color_fs();
        let mut wrong_location = rspirv::dr::load_bytes(&vs).unwrap();
        let loc = wrong_location
            .annotations
            .iter_mut()
            .find(|i| {
                matches!(
                    i.operands.as_slice(),
                    [
                        IdRef(_),
                        Decoration(spv::Decoration::Location),
                        LiteralBit32(1)
                    ]
                )
            })
            .unwrap();
        loc.operands[2] = LiteralBit32(0);
        assert!(pipeline(&encoded(&wrong_location), &fs).is_err());

        let mut flat = rspirv::dr::load_bytes(&fs).unwrap();
        let input = flat
            .types_global_values
            .iter()
            .find(|i| matches!(i.operands.as_slice(), [StorageClass(Class::Input)]))
            .unwrap()
            .result_id
            .unwrap();
        flat.annotations.push(Instruction::new(
            Op::Decorate,
            None,
            None,
            vec![IdRef(input), Decoration(spv::Decoration::Flat)],
        ));
        assert!(pipeline(&vs, &encoded(&flat)).is_err());

        let mut missing_store = rspirv::dr::load_bytes(&vs).unwrap();
        let ops = &mut missing_store.functions[0].blocks[0].instructions;
        ops.remove(
            ops.iter()
                .rposition(|i| i.class.opcode == Op::Store)
                .unwrap(),
        );
        assert!(pipeline(&encoded(&missing_store), &fs).is_err());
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
