use super::frame::Access;
use super::{
    frame::{plan, Address, Pipeline},
    shader,
};
use aqueduct_gpu::ids::ResourceId;
use aqueduct_gpu::{frame::FrameBuilder, opcodes::FrameOp, Tier2ComputeStateBlob};
use atrium_gpu_app::{op, record};
use rspirv::binary::Assemble;
use rspirv::spirv::{
    AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
    MemoryModel, StorageClass,
};
use std::collections::HashMap;

/// Build SPIR-V for: `layout(binding=0) buffer SSBO { uint data[]; };
/// void main() { data[0] = 42u; }`.
fn store_shader(index: u32, value: u32) -> Vec<u8> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let rt_arr = b.type_runtime_array(u32_ty);
    b.decorate(
        rt_arr,
        Decoration::ArrayStride,
        vec![rspirv::dr::Operand::LiteralBit32(4)],
    );
    let s = b.type_struct(vec![rt_arr]);
    b.decorate(s, Decoration::Block, vec![]);
    b.member_decorate(
        s,
        0,
        Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)],
    );
    let ptr_s = b.type_pointer(None, StorageClass::StorageBuffer, s);
    let ptr_u = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_s, None, StorageClass::StorageBuffer, None);
    b.decorate(
        ssbo,
        Decoration::DescriptorSet,
        vec![rspirv::dr::Operand::LiteralBit32(0)],
    );
    b.decorate(
        ssbo,
        Decoration::Binding,
        vec![rspirv::dr::Operand::LiteralBit32(0)],
    );

    let c_zero = b.constant_bit32(u32_ty, 0);
    let c_index = b.constant_bit32(u32_ty, index);
    let c_value = b.constant_bit32(u32_ty, value);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let dst = b
        .access_chain(ptr_u, None, ssbo, vec![c_zero, c_index])
        .unwrap();
    b.store(dst, c_value, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

fn state() -> Tier2ComputeStateBlob {
    Tier2ComputeStateBlob {
        ssbo_binding_count: 1,
        ..Default::default()
    }
}

#[test]
fn native_compiler_uses_the_supplied_store_value_and_offset() {
    let first = shader::compile(&store_shader(0, 42), &state()).unwrap();
    let second = shader::compile(&store_shader(3, 57), &state()).unwrap();
    assert_eq!(first.access, Access::Store(4));
    assert_eq!(second.access, Access::Store(16));
    assert_ne!(first.code, second.code);
    assert_ne!(
        first.code,
        shader::compile(&store_shader(0, 57), &state())
            .unwrap()
            .code
    );
}
#[test]
fn native_compiler_rejects_unsupported_state_and_source() {
    let bytes = store_shader(0, 99);
    assert!(shader::compile(
        &bytes,
        &Tier2ComputeStateBlob {
            uses_barrier: true,
            ..state()
        }
    )
    .is_err());
    assert!(shader::compile(&store_shader(1 << 30, 99), &state()).is_err());
    let mut malformed = bytes;
    malformed[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(shader::compile(&malformed, &state()).is_err());
}

#[test]
fn native_dispatch_binds_the_descriptor_window_and_checks_the_whole_frame() {
    let p = HashMap::from([(
        ResourceId(7),
        Pipeline {
            code: 3,
            access: Access::Store(8),
        },
    )]);
    let b = |id| {
        (id == ResourceId(19)).then_some(Address {
            va: 0x12_3456_0000,
            size: 20,
        })
    };
    let mut frame = FrameBuilder::new(1024);
    frame
        .push(FrameOp::BindPipeline, &7u32.to_le_bytes())
        .unwrap();
    let bind: Vec<u8> = [0u32, 1, 0, 7, 19, 0, 0, 12, 0, 8, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    frame.push(FrameOp::BindDescriptors, &bind).unwrap();
    let groups = [1u32.to_le_bytes(); 3].concat();
    frame.push(FrameOp::Dispatch, &groups).unwrap();
    let want: Vec<u8> = [
        record(op::BIND_CODE, &[3]),
        record(op::USER_SGPRS, &[2, 0x3456_000c, 0x12]),
        record(op::DISPATCH, &[1, 1, 1, 0, 0, 0]),
    ]
    .concat();
    let mut invalid_range = bind.clone();
    invalid_range[36..44].copy_from_slice(&0u64.to_le_bytes());
    let mut invalid = FrameBuilder::new(1024);
    invalid
        .push(FrameOp::BindDescriptors, &invalid_range)
        .unwrap();
    invalid
        .push(FrameOp::BindPipeline, &7u32.to_le_bytes())
        .unwrap();
    invalid.push(FrameOp::Dispatch, &groups).unwrap();
    assert!(plan(&invalid.into_buf(), &p, b).is_err());
    let mut commands = frame.into_buf();
    assert_eq!(plan(&commands, &p, b).unwrap(), want);
    assert!(plan(&commands, &p, |_| None).is_err());
    assert!(plan(
        &commands,
        &HashMap::from([(
            ResourceId(7),
            Pipeline {
                code: 3,
                access: Access::Store(9)
            }
        )]),
        b
    )
    .is_err());
    commands.push(0);
    assert!(plan(&commands, &p, b).is_err());
}

#[test]
fn native_staging_write_and_completion_read_pass_the_f6_decoder() {
    use fresco_split::gpu::GpuMsg;
    assert!(super::ordered_write(3, 12, 0).is_none());
    let [write, read] = super::ordered_write(3, 12, 4).unwrap();
    assert_eq!(
        GpuMsg::decode(&write.encode()).unwrap(),
        GpuMsg::Write {
            id: 3,
            offset: 12,
            bytes: 4
        }
    );
    assert_eq!(
        GpuMsg::decode(&read.encode()).unwrap(),
        GpuMsg::Read {
            id: 3,
            offset: 12,
            bytes: 1
        }
    );
}
