//! The CPU backends have no argument for `gl_SampleMask`. They refuse a shader
//! that writes it: the store would otherwise land in colour output 0.

use atrium_spv_differential::{BespokeRunner, CraneliftRunner};
use atrium_spv_tests::harness::{BackendError, ShaderRunner};
use atrium_spv_tests::interpreter::ShaderInputs;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, MemoryModel, StorageClass,
};

/// `o = vec4(0.5); if (mask) gl_SampleMask[0] = 1;`, without the `if`.
fn shader(mask: bool) -> Vec<u8> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let vec4 = b.type_vector(f32_t, 4);
    let one_u = b.constant_bit32(u32_t, 1);
    let masks = b.type_array(i32_t, one_u);
    let main_t = b.type_function(void, []);
    let p_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let p_masks = b.type_pointer(None, StorageClass::Output, masks);
    let p_i32 = b.type_pointer(None, StorageClass::Output, i32_t);
    let half = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let grey = b.constant_composite(vec4, [half; 4]);
    let zero = b.constant_bit32(i32_t, 0);
    let one = b.constant_bit32(i32_t, 1);
    let out = b.variable(p_vec4, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, [Operand::LiteralBit32(0)]);
    let mask_var = b.variable(p_masks, None, StorageClass::Output, None);
    b.decorate(mask_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::SampleMask)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, main_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(out, grey, None, []).unwrap();
    if mask {
        let p = b.access_chain(p_i32, None, mask_var, [zero]).unwrap();
        b.store(p, one, None, []).unwrap();
    }
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", [out, mask_var]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn a_sample_mask_is_refused_not_written_to_the_colour() {
    let inputs = ShaderInputs::default();
    let runners: [&dyn ShaderRunner; 2] = [&CraneliftRunner, &BespokeRunner];
    for runner in runners {
        let out = runner.run(&shader(false), &inputs).expect("without a mask");
        assert_eq!(out.pixels[0], [0.5; 4], "{}", runner.name());
        match runner.run(&shader(true), &inputs) {
            Err(BackendError::Unsupported(why)) => {
                assert!(why.contains("gl_SampleMask"), "{}: {why}", runner.name());
            }
            other => panic!("{}: {other:?}", runner.name()),
        }
    }
}
