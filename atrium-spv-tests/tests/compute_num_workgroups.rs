//! Compute interpreter tests for `BuiltIn::NumWorkgroups` and 3D grid indexing.

use atrium_spv_tests::interpreter::Interpreter;

fn build_num_workgroups_3d_cs(local_size: [u32; 3]) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let v3u = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, []);

    let rt_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rt_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct([rt_u32]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);

    let buf = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(buf, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(buf, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in_v3u = b.type_pointer(None, StorageClass::Input, v3u);
    let nwg_var = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(nwg_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::NumWorkgroups)]);
    let gid_var = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let wid_var = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(wid_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorkgroupId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c4 = b.constant_bit32(u32_ty, 4);
    let c5 = b.constant_bit32(u32_ty, 5);
    let c6 = b.constant_bit32(u32_ty, 6);
    let cls_x = b.constant_bit32(u32_ty, local_size[0]);
    let cls_y = b.constant_bit32(u32_ty, local_size[1]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let nwg_v = b.load(v3u, None, nwg_var, None, []).unwrap();
    let nwx = b.composite_extract(u32_ty, None, nwg_v, [0]).unwrap();
    let nwy = b.composite_extract(u32_ty, None, nwg_v, [1]).unwrap();
    let nwz = b.composite_extract(u32_ty, None, nwg_v, [2]).unwrap();

    let gid_v = b.load(v3u, None, gid_var, None, []).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid_v, [0]).unwrap();
    let gy = b.composite_extract(u32_ty, None, gid_v, [1]).unwrap();
    let gz = b.composite_extract(u32_ty, None, gid_v, [2]).unwrap();

    let wid_v = b.load(v3u, None, wid_var, None, []).unwrap();
    let wx = b.composite_extract(u32_ty, None, wid_v, [0]).unwrap();
    let wy = b.composite_extract(u32_ty, None, wid_v, [1]).unwrap();
    let wz = b.composite_extract(u32_ty, None, wid_v, [2]).unwrap();

    // Linear global index = (gz * (nwy * ls_y) + gy) * (nwx * ls_x) + gx
    let dim_x = b.i_mul(u32_ty, None, nwx, cls_x).unwrap();
    let dim_y = b.i_mul(u32_ty, None, nwy, cls_y).unwrap();
    let row = b.i_mul(u32_ty, None, gz, dim_y).unwrap();
    let row_y = b.i_add(u32_ty, None, row, gy).unwrap();
    let plane = b.i_mul(u32_ty, None, row_y, dim_x).unwrap();
    let linear = b.i_add(u32_ty, None, plane, gx).unwrap();
    let base = b.i_mul(u32_ty, None, linear, c6).unwrap();

    for (off, val) in [(c0, nwx), (c1, nwy), (c2, nwz), (c3, wx), (c4, wy), (c5, wz)] {
        let idx = b.i_add(u32_ty, None, base, off).unwrap();
        let ptr = b.access_chain(p_ssbo_u32, None, buf, [c0, idx]).unwrap();
        b.store(ptr, val, None, []).unwrap();
    }

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", [nwg_var, gid_var, wid_var, buf]);
    b.execution_mode(main, ExecutionMode::LocalSize, local_size);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

#[test]
fn interpreter_executes_num_workgroups_multi_workgroup_3d() {
    let ls = [2, 2, 1];
    let grid = [3, 2, 2];
    let spv = build_num_workgroups_3d_cs(ls);
    let interp = Interpreter::new(&spv).expect("parse spv");
    let total_inv = (grid[0] * ls[0] * grid[1] * ls[1] * grid[2] * ls[2]) as usize;
    let mut ssbos = vec![vec![0u8; total_inv * 6 * 4]];
    interp.run_compute(grid, &mut ssbos).expect("run_compute");

    let words: Vec<u32> = ssbos[0]
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    for gz in 0..(grid[2] * ls[2]) {
        for gy in 0..(grid[1] * ls[1]) {
            for gx in 0..(grid[0] * ls[0]) {
                let lin = ((gz * (grid[1] * ls[1]) + gy) * (grid[0] * ls[0]) + gx) as usize;
                let base = lin * 6;
                assert_eq!(&words[base..base + 3], &grid, "NumWorkgroups mismatch at ({gx},{gy},{gz})");
                assert_eq!(words[base + 3], gx / ls[0]);
                assert_eq!(words[base + 4], gy / ls[1]);
                assert_eq!(words[base + 5], gz / ls[2]);
            }
        }
    }
}
