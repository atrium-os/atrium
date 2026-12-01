//! Cross-backend differential tests for `BuiltinKind::NumWorkgroups` (`uvec3`).
//!
//! Exercises Cranelift, Bespoke ARM64, Bespoke x86-64, and the SPIR-V
//! interpreter oracle across multi-workgroup `[gx, gy, gz]` grids, verifies
//! `compile_blob` emits zero-relocation blobs on all three backends, and
//! verifies non-compute stages fail closed cleanly.

use std::path::Path;
use std::process::Command;

use atrium_spv_backend_bespoke::{
    compile as bespoke_compile, compile_blob as bespoke_compile_blob,
    BackendError as BespokeError, Target as BespokeTarget,
};
use atrium_spv_backend_bespoke_x86::{
    compile as bespoke_x86_compile, compile_blob as bespoke_x86_compile_blob,
    BackendError as BespokeX86Error, Target as BespokeX86Target,
};
use atrium_spv_backend_cranelift::{
    compile as cranelift_compile, compile_blob as cranelift_compile_blob,
    BackendError as CraneliftError, Target as CraneliftTarget,
};
use atrium_spv_frontend::translate;
use atrium_spv_tests::interpreter::Interpreter;
use tempfile::TempDir;

type CsMain = unsafe extern "C" fn(
    *const u8,
    *const u8,
    *mut u8,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    *mut u8,
);

fn link_to_shared_library(obj: &Path, out: &Path) -> Result<(), String> {
    let flag = if cfg!(target_os = "macos") {
        "-dynamiclib"
    } else {
        "-shared"
    };
    let o = Command::new("cc")
        .arg(flag)
        .arg("-o")
        .arg(out)
        .arg(obj)
        .output()
        .map_err(|e| format!("cc: {e}"))?;
    if !o.status.success() {
        return Err(format!(
            "cc failed: {}\n{}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        ));
    }
    Ok(())
}

/// ABI v5 SSBO descriptor table: either [`atrium_spv_runtime::SsboTable`]
/// (which populates `atrium_num_workgroups` in `[table - 8]`), or a raw
/// header with slot `-8 == 0` when `with_nwg_helper` is false.
enum TestSsboTable {
    Runtime(atrium_spv_runtime::SsboTable),
    NullHelper {
        words: Vec<u64>,
        _sink: Box<[u64; atrium_spv_runtime::SSBO_SINK_BYTES / 8]>,
    },
}

impl TestSsboTable {
    fn new(bufs: &[&mut [u8]], with_nwg_helper: bool) -> Self {
        if with_nwg_helper {
            let descs: Vec<atrium_spv_runtime::SsboDesc> = bufs
                .iter()
                .map(|b| atrium_spv_runtime::SsboDesc {
                    base: b.as_ptr() as u64,
                    size: b.len() as u64,
                })
                .collect();
            return Self::Runtime(atrium_spv_runtime::SsboTable::new(&descs));
        }
        let mut sink = Box::new([0u64; atrium_spv_runtime::SSBO_SINK_BYTES / 8]);
        let mut words = Vec::with_capacity(2 + 2 * bufs.len());
        words.push(sink.as_mut_ptr() as u64);
        words.push(0);
        for b in bufs {
            words.push(b.as_ptr() as u64);
            words.push(b.len() as u64);
        }
        Self::NullHelper { words, _sink: sink }
    }

    fn as_ptr(&self) -> *mut u8 {
        match self {
            Self::Runtime(t) => t.as_ptr(),
            // SAFETY: `words` always has the two 8-byte header slots before entry 0.
            Self::NullHelper { words, .. } => unsafe { words.as_ptr().add(2) as *mut u8 },
        }
    }
}

#[derive(Clone, Copy)]
enum NativeBackend {
    Cranelift,
    Bespoke,
}

fn compile_native_object(spirv: &[u8], backend: NativeBackend) -> (Vec<u8>, usize) {
    let module = translate(spirv).expect("frontend");
    let wg_bytes = module
        .functions
        .first()
        .map(|f| f.workgroup_size as usize)
        .unwrap_or(0);
    let obj = match backend {
        NativeBackend::Cranelift => {
            cranelift_compile(&module, CraneliftTarget::host())
                .expect("cranelift compile")
                .object
        }
        NativeBackend::Bespoke => {
            if cfg!(target_arch = "aarch64") {
                bespoke_compile(&module, BespokeTarget::host())
                    .expect("bespoke arm64 compile")
                    .object
            } else if cfg!(target_arch = "x86_64") {
                bespoke_x86_compile(&module, BespokeX86Target::host())
                    .expect("bespoke x86 compile")
                    .object
            } else {
                unreachable!("unsupported test host arch");
            }
        }
    };
    (obj, wg_bytes)
}

fn run_compute_backend(
    spirv: &[u8],
    backend: NativeBackend,
    grid: [u32; 3],
    local_size: [u32; 3],
    bufs: &mut [Vec<u8>],
    with_nwg_helper: bool,
    uses_barrier: bool,
) {
    let (obj, wg_bytes) = compile_native_object(spirv, backend);
    let dir = TempDir::new().unwrap();
    let obj_path = dir.path().join("shader.o");
    std::fs::write(&obj_path, &obj).unwrap();
    let ext = if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let lib_path = dir.path().join(format!("shader.{ext}"));
    link_to_shared_library(&obj_path, &lib_path).expect("link");
    // SAFETY: `lib_path` was just linked from backend-emitted object bytes.
    let lib = unsafe { libloading::Library::new(&lib_path) }.expect("dlopen");
    // SAFETY: `atrium_cs_main` matches the C ABI `CsMain` signature.
    let cs_main: libloading::Symbol<CsMain> =
        unsafe { lib.get(b"atrium_cs_main") }.expect("atrium_cs_main");

    let mut slices: Vec<&mut [u8]> = bufs.iter_mut().map(|v| v.as_mut_slice()).collect();
    let table = TestSsboTable::new(&slices, with_nwg_helper);
    let out_ptr = table.as_ptr();
    let _ = &mut slices;

    let mut image_table = atrium_spv_runtime::image_table_buffer(0);
    // SAFETY: `atrium_barrier` is static-lifetime and `image_table` outlives the dispatch.
    unsafe {
        atrium_spv_runtime::write_barrier_helper_ptr(
            &mut image_table,
            atrium_spv_runtime::atrium_barrier,
        );
    }
    let uni_ptr = image_table.as_ptr();

    let n_lanes = (local_size[0] * local_size[1] * local_size[2]) as usize;

    for gz in 0..grid[2] {
        for gy in 0..grid[1] {
            for gx in 0..grid[0] {
                if n_lanes > 1 && uses_barrier {
                    let barrier = std::sync::Arc::new(std::sync::Barrier::new(n_lanes));
                    let mut wg_buf = vec![0u8; wg_bytes];
                    let wg_addr = if wg_bytes == 0 {
                        0usize
                    } else {
                        wg_buf.as_mut_ptr() as usize
                    };
                    let uni_addr = uni_ptr as usize;
                    let out_addr = out_ptr as usize;
                    let cs_fn = *cs_main;
                    std::thread::scope(|s| {
                        for lz in 0..local_size[2] {
                            for ly in 0..local_size[1] {
                                for lx in 0..local_size[0] {
                                    let b = barrier.clone();
                                    s.spawn(move || {
                                        atrium_spv_runtime::set_thread_barrier(b);
                                        if with_nwg_helper {
                                            atrium_spv_runtime::set_thread_num_workgroups(grid);
                                        } else {
                                            atrium_spv_runtime::clear_thread_num_workgroups();
                                        }
                                        // SAFETY: all pointers outlive the scoped thread.
                                        unsafe {
                                            cs_fn(
                                                uni_addr as *const u8,
                                                std::ptr::null(),
                                                out_addr as *mut u8,
                                                gx,
                                                gy,
                                                gz,
                                                lx,
                                                ly,
                                                lz,
                                                wg_addr as *mut u8,
                                            );
                                        }
                                        atrium_spv_runtime::clear_thread_num_workgroups();
                                        atrium_spv_runtime::clear_thread_barrier();
                                    });
                                }
                            }
                        }
                    });
                } else {
                    if with_nwg_helper {
                        atrium_spv_runtime::set_thread_num_workgroups(grid);
                    } else {
                        atrium_spv_runtime::clear_thread_num_workgroups();
                    }
                    let mut wg_buf = vec![0u8; wg_bytes];
                    let wg_ptr = if wg_bytes == 0 {
                        std::ptr::null_mut()
                    } else {
                        wg_buf.as_mut_ptr()
                    };
                    for lz in 0..local_size[2] {
                        for ly in 0..local_size[1] {
                            for lx in 0..local_size[0] {
                                // SAFETY: buffers and tables outlive this call.
                                unsafe {
                                    cs_main(
                                        uni_ptr,
                                        std::ptr::null(),
                                        out_ptr,
                                        gx,
                                        gy,
                                        gz,
                                        lx,
                                        ly,
                                        lz,
                                        wg_ptr,
                                    );
                                }
                            }
                        }
                    }
                    atrium_spv_runtime::clear_thread_num_workgroups();
                }
            }
        }
    }
}

fn build_num_workgroups_3d_spv(local_size: [u32; 3], via_access_chain: bool) -> Vec<u8> {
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
    let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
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

    let (nwx, nwy, nwz) = if via_access_chain {
        let px = b.access_chain(p_in_u32, None, nwg_var, [c0]).unwrap();
        let py = b.access_chain(p_in_u32, None, nwg_var, [c1]).unwrap();
        let pz = b.access_chain(p_in_u32, None, nwg_var, [c2]).unwrap();
        (
            b.load(u32_ty, None, px, None, []).unwrap(),
            b.load(u32_ty, None, py, None, []).unwrap(),
            b.load(u32_ty, None, pz, None, []).unwrap(),
        )
    } else {
        let nwg_v = b.load(v3u, None, nwg_var, None, []).unwrap();
        (
            b.composite_extract(u32_ty, None, nwg_v, [0]).unwrap(),
            b.composite_extract(u32_ty, None, nwg_v, [1]).unwrap(),
            b.composite_extract(u32_ty, None, nwg_v, [2]).unwrap(),
        )
    };

    let gid_v = b.load(v3u, None, gid_var, None, []).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid_v, [0]).unwrap();
    let gy = b.composite_extract(u32_ty, None, gid_v, [1]).unwrap();
    let gz = b.composite_extract(u32_ty, None, gid_v, [2]).unwrap();

    let wid_v = b.load(v3u, None, wid_var, None, []).unwrap();
    let wx = b.composite_extract(u32_ty, None, wid_v, [0]).unwrap();
    let wy = b.composite_extract(u32_ty, None, wid_v, [1]).unwrap();
    let wz = b.composite_extract(u32_ty, None, wid_v, [2]).unwrap();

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

/// Exercises `NumWorkgroups` alongside `Workgroup` shared memory + `OpControlBarrier`
/// so register/stack preservation across both `atrium_num_workgroups` and `atrium_barrier`
/// is verified end-to-end.
fn build_num_workgroups_with_barrier_spv(local_size_x: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, MemorySemantics, Scope, StorageClass,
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

    let c_ls = b.constant_bit32(u32_ty, local_size_x);
    let wg_arr_ty = b.type_array(u32_ty, c_ls);
    let p_wg_arr = b.type_pointer(None, StorageClass::Workgroup, wg_arr_ty);
    let p_wg_u32 = b.type_pointer(None, StorageClass::Workgroup, u32_ty);
    let wg_mem = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);

    let buf = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(buf, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(buf, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in_v3u = b.type_pointer(None, StorageClass::Input, v3u);
    let nwg_var = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(nwg_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::NumWorkgroups)]);
    let gid_var = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let lid_var = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(lid_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LocalInvocationId)]);
    let wid_var = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(wid_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorkgroupId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c_scope = b.constant_bit32(u32_ty, Scope::Workgroup as u32);
    let c_sem = b.constant_bit32(
        u32_ty,
        (MemorySemantics::WORKGROUP_MEMORY | MemorySemantics::ACQUIRE_RELEASE).bits(),
    );

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    // Load NumWorkgroups BEFORE barrier, keep values live across barrier!
    let nwg_v = b.load(v3u, None, nwg_var, None, []).unwrap();
    let nwx = b.composite_extract(u32_ty, None, nwg_v, [0]).unwrap();
    let nwy = b.composite_extract(u32_ty, None, nwg_v, [1]).unwrap();
    let nwz = b.composite_extract(u32_ty, None, nwg_v, [2]).unwrap();

    let lid_v = b.load(v3u, None, lid_var, None, []).unwrap();
    let lx = b.composite_extract(u32_ty, None, lid_v, [0]).unwrap();
    let wid_v = b.load(v3u, None, wid_var, None, []).unwrap();
    let wx = b.composite_extract(u32_ty, None, wid_v, [0]).unwrap();
    let wy = b.composite_extract(u32_ty, None, wid_v, [1]).unwrap();
    let gid_v = b.load(v3u, None, gid_var, None, []).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid_v, [0]).unwrap();

    let tag = b.i_add(u32_ty, None, lx, nwx).unwrap();
    let wg_dst = b.access_chain(p_wg_u32, None, wg_mem, [lx]).unwrap();
    b.store(wg_dst, tag, None, []).unwrap();

    b.control_barrier(c_scope, c_scope, c_sem).unwrap();

    let peer_lx = b.bitwise_xor(u32_ty, None, lx, c1).unwrap();
    let wg_src = b.access_chain(p_wg_u32, None, wg_mem, [peer_lx]).unwrap();
    let peer_val = b.load(u32_ty, None, wg_src, None, []).unwrap();

    let nwg_sum = b.i_add(u32_ty, None, nwy, nwz).unwrap();
    let out_val = b.i_add(u32_ty, None, peer_val, nwg_sum).unwrap();

    let wg_stride = b.i_mul(u32_ty, None, nwx, c_ls).unwrap();
    let row_off = b.i_mul(u32_ty, None, wy, wg_stride).unwrap();
    let linear = b.i_add(u32_ty, None, row_off, gx).unwrap();
    let ptr = b.access_chain(p_ssbo_u32, None, buf, [c0, linear]).unwrap();
    let _ = wx;
    let _ = c3;
    b.store(ptr, out_val, None, []).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        [nwg_var, gid_var, lid_var, wid_var, wg_mem, buf],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_size_x, 1, 1]);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn words_from_bytes(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

#[test]
fn differential_num_workgroups_multi_workgroup_3d() {
    let cases = [
        ([2u32, 2, 1], [3u32, 2, 4]),
        ([4u32, 1, 1], [5u32, 1, 2]),
        ([1u32, 1, 1], [1u32, 1, 1]),
    ];
    for (ls, grid) in cases {
        let spv = build_num_workgroups_3d_spv(ls, false);
        let module = translate(&spv).expect("frontend");

        // Verify zero-relocation flat blobs compile on ALL THREE backends.
        assert!(!cranelift_compile_blob(&module, CraneliftTarget::Aarch64FreeBSD).unwrap().blob.is_empty());
        assert!(!cranelift_compile_blob(&module, CraneliftTarget::X86_64FreeBSD).unwrap().blob.is_empty());
        assert!(!bespoke_compile_blob(&module, BespokeTarget::Aarch64FreeBSD).unwrap().blob.is_empty());
        assert!(!bespoke_x86_compile_blob(&module, BespokeX86Target::X86_64FreeBSD).unwrap().blob.is_empty());

        let total_inv = (grid[0] * ls[0] * grid[1] * ls[1] * grid[2] * ls[2]) as usize;
        let buf_bytes = total_inv * 6 * 4;

        let interp = Interpreter::new(&spv).expect("interp parse");
        let mut interp_bufs = vec![vec![0xAAu8; buf_bytes]];
        interp.run_compute(grid, &mut interp_bufs).expect("interp run_compute");

        let mut cl_bufs = vec![vec![0xAAu8; buf_bytes]];
        run_compute_backend(&spv, NativeBackend::Cranelift, grid, ls, &mut cl_bufs, true, false);

        let mut bk_bufs = vec![vec![0xAAu8; buf_bytes]];
        run_compute_backend(&spv, NativeBackend::Bespoke, grid, ls, &mut bk_bufs, true, false);

        assert_eq!(
            words_from_bytes(&cl_bufs[0]),
            words_from_bytes(&interp_bufs[0]),
            "Cranelift vs Interpreter mismatch for ls={ls:?} grid={grid:?}"
        );
        assert_eq!(
            words_from_bytes(&bk_bufs[0]),
            words_from_bytes(&interp_bufs[0]),
            "Bespoke vs Interpreter mismatch for ls={ls:?} grid={grid:?}"
        );
    }
}

#[test]
fn differential_num_workgroups_access_chain_and_fallback() {
    let ls = [2u32, 1, 2];
    let grid = [3u32, 2, 2];
    let spv = build_num_workgroups_3d_spv(ls, true);
    let total_inv = (grid[0] * ls[0] * grid[1] * ls[1] * grid[2] * ls[2]) as usize;
    let buf_bytes = total_inv * 6 * 4;

    let interp = Interpreter::new(&spv).expect("interp parse");
    let mut interp_bufs = vec![vec![0u8; buf_bytes]];
    interp.run_compute(grid, &mut interp_bufs).expect("interp run_compute");

    let mut cl_bufs = vec![vec![0u8; buf_bytes]];
    run_compute_backend(&spv, NativeBackend::Cranelift, grid, ls, &mut cl_bufs, true, false);

    let mut bk_bufs = vec![vec![0u8; buf_bytes]];
    run_compute_backend(&spv, NativeBackend::Bespoke, grid, ls, &mut bk_bufs, true, false);

    assert_eq!(words_from_bytes(&cl_bufs[0]), words_from_bytes(&interp_bufs[0]));
    assert_eq!(words_from_bytes(&bk_bufs[0]), words_from_bytes(&interp_bufs[0]));

    // Null helper slot (header slot -8 == 0) must safely fall back to [1, 1, 1].
    let mut cl_fb = vec![vec![0u8; 6 * 4]];
    run_compute_backend(&spv, NativeBackend::Cranelift, [1, 1, 1], ls, &mut cl_fb, false, false);
    let mut bk_fb = vec![vec![0u8; 6 * 4]];
    run_compute_backend(&spv, NativeBackend::Bespoke, [1, 1, 1], ls, &mut bk_fb, false, false);
    assert_eq!(&words_from_bytes(&cl_fb[0])[0..3], &[1, 1, 1]);
    assert_eq!(&words_from_bytes(&bk_fb[0])[0..3], &[1, 1, 1]);
}

#[test]
fn differential_num_workgroups_with_barrier_and_shared_memory() {
    let ls_x = 4u32;
    let grid = [3u32, 2, 1];
    let spv = build_num_workgroups_with_barrier_spv(ls_x);
    let total_inv = (grid[0] * ls_x * grid[1]) as usize;
    let buf_bytes = total_inv * 4;

    let mut cl_bufs = vec![vec![0u8; buf_bytes]];
    run_compute_backend(&spv, NativeBackend::Cranelift, grid, [ls_x, 1, 1], &mut cl_bufs, true, true);
    let mut bk_bufs = vec![vec![0u8; buf_bytes]];
    run_compute_backend(&spv, NativeBackend::Bespoke, grid, [ls_x, 1, 1], &mut bk_bufs, true, true);

    let cl_w = words_from_bytes(&cl_bufs[0]);
    let bk_w = words_from_bytes(&bk_bufs[0]);
    assert_eq!(cl_w, bk_w, "Cranelift vs Bespoke barrier+NumWorkgroups divergence");
    for wy in 0..grid[1] {
        for gx in 0..(grid[0] * ls_x) {
            let lx = gx % ls_x;
            let peer_lx = lx ^ 1;
            let expected = (peer_lx + grid[0]) + (grid[1] + grid[2]);
            let idx = (wy * (grid[0] * ls_x) + gx) as usize;
            assert_eq!(cl_w[idx], expected, "mismatch at wy={wy} gx={gx}");
        }
    }
}

#[test]
fn num_workgroups_non_compute_stages_fail_closed() {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    for model in [ExecutionModel::Vertex, ExecutionModel::Fragment] {
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_ty = b.type_int(32, 0);
        let v3u = b.type_vector(u32_ty, 3);
        let void_fn = b.type_function(void, []);
        let p_in_v3u = b.type_pointer(None, StorageClass::Input, v3u);
        let nwg = b.variable(p_in_v3u, None, StorageClass::Input, None);
        b.decorate(nwg, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::NumWorkgroups)]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let _ = b.load(v3u, None, nwg, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(model, main, "main", [nwg]);
        if model == ExecutionModel::Fragment {
            b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
        }
        let spv: Vec<u8> = b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect();
        if let Ok(module) = translate(&spv) {
            for target in [CraneliftTarget::Aarch64FreeBSD, CraneliftTarget::X86_64FreeBSD] {
                assert!(matches!(cranelift_compile(&module, target), Err(CraneliftError::Unsupported(_))));
            }
            for target in [BespokeTarget::Aarch64FreeBSD, BespokeTarget::Aarch64Darwin] {
                assert!(matches!(bespoke_compile(&module, target), Err(BespokeError::Unsupported(_))));
            }
            for target in [BespokeX86Target::X86_64FreeBSD, BespokeX86Target::X86_64Linux] {
                assert!(matches!(bespoke_x86_compile(&module, target), Err(BespokeX86Error::Unsupported(_))));
            }
        }
    }
}
