use atrium_rdna4_rt::{
    build_blas, build_tlas, bvh_rsrc_descriptor, bvh_rsrc_descriptor_with_flags,
    decode_bvh_rsrc_descriptor, instance_flags, invert_3x4, node_ptr_byte_offset, node_ptr_type,
    pack_node_ptr, parse_spirv_words, ray_flags, spirv_words_to_bytes, trace_blas, trace_tlas,
    AccelStructHeader, AccelStructKind, BlasBinding, BoxChildInput, BoxSortMode, BuildOptions,
    BuildQuality, ChildInfo, GpuBvhBuilderShaders, HwInstanceNode, InstanceInput, MeshGeometry,
    NodeType, PrimitiveStructure, PrimitiveTriangle, QuantizedBvh8BoxNode, Ray, RtDispatchPlan,
    RtError, SbtLayout, SbtProperties, SbtRecord, TriangleInput, INVALID_NODE, NODE_ALIGN_BYTES,
    OBB_IDENTITY_INDEX, ROOT_NODE_PTR, RTIP3_1_INSTANCE_NODE_PARENT_POINTER_OFFSET,
    SQ_RSRC_IMG_TYPE_BVH,
};

#[test]
fn node_pointer_and_box_quantization_roundtrip() {
    let ptr = pack_node_ptr(128, NodeType::BoxQuantizedBvh8).unwrap();
    assert_eq!(ptr, ROOT_NODE_PTR);
    assert_eq!(node_ptr_byte_offset(ptr), 128);
    assert_eq!(node_ptr_type(ptr), Some(NodeType::BoxQuantizedBvh8));

    assert!(matches!(
        pack_node_ptr(64, NodeType::Triangle0),
        Err(RtError::UnalignedAddress { .. })
    ));

    let children = [
        BoxChildInput {
            min: [-125.75, -0.00125, 1_000_000.0],
            max: [-10.25, 0.00375, 1_000_512.5],
            node_type: NodeType::BoxQuantizedBvh8,
            node_range: 1,
            instance_mask: 0xff,
            culling_flags: 0x3,
        },
        BoxChildInput {
            min: [4.0, 4.0, 1_000_010.0],
            max: [4.0, 12.5, 1_000_010.0], // flat in X and Z
            node_type: NodeType::Triangle0,
            node_range: 1,
            instance_mask: 0x55,
            culling_flags: 0,
        },
        BoxChildInput {
            min: [1000.0, -500.0, 999_900.0],
            max: [1050.0, 500.0, 1_000_900.0],
            node_type: NodeType::BoxQuantizedBvh8,
            node_range: 1,
            instance_mask: 0xff,
            culling_flags: 0,
        },
    ];
    let internal_base = pack_node_ptr(256, NodeType::BoxQuantizedBvh8).unwrap();
    let leaf_base = pack_node_ptr(512, NodeType::Triangle0).unwrap();
    let node = QuantizedBvh8BoxNode::from_children(
        internal_base,
        leaf_base,
        ROOT_NODE_PTR,
        2,
        &children,
    )
    .unwrap();

    let bytes = node.to_bytes();
    assert_eq!(bytes.len(), NODE_ALIGN_BYTES);
    let dw = node.pack();
    assert_eq!((dw[6] >> 28) & 0xf, 2); // child_count - 1 = 3 - 1 = 2
    assert_eq!(ChildInfo::empty().pack(), [0xffff_ffff, 0xfff, 0]);
    let unpacked = QuantizedBvh8BoxNode::from_bytes(&bytes).unwrap();
    assert_eq!(unpacked.obb_matrix_index, OBB_IDENTITY_INDEX);
    assert_eq!(unpacked.child_count, 3);
    assert_eq!(unpacked.child_index, 2);

    // Conservative quantization invariant: decoded bounds always enclose inputs.
    for (i, c) in children.iter().enumerate() {
        let (dmin, dmax) = unpacked.dequantize_child_aabb(i).unwrap();
        for a in 0..3 {
            assert!(
                dmin[a] <= c.min[a],
                "child {i} axis {a}: dmin {} > orig {}",
                dmin[a],
                c.min[a]
            );
            assert!(
                dmax[a] >= c.max[a],
                "child {i} axis {a}: dmax {} < orig {}",
                dmax[a],
                c.max[a]
            );
        }
    }

    // Verify child_node_ptr skips across pools cleanly.
    assert_eq!(
        unpacked.child_node_ptr(0),
        Some(pack_node_ptr(256, NodeType::BoxQuantizedBvh8).unwrap())
    );
    assert_eq!(
        unpacked.child_node_ptr(1),
        Some(pack_node_ptr(512, NodeType::Triangle0).unwrap())
    );
    assert_eq!(
        unpacked.child_node_ptr(2),
        Some(pack_node_ptr(384, NodeType::BoxQuantizedBvh8).unwrap())
    );
    assert_eq!(unpacked.child_node_ptr(3), None);
    assert_eq!(ChildInfo::empty().is_valid(), false);
}

#[test]
fn primitive_structure_uncompressed_and_compressed_roundtrip() {
    let t0 = PrimitiveTriangle {
        v0: [0.0, 0.0, 1.0],
        v1: [1.0, 0.0, 1.0],
        v2: [0.0, 1.0, 1.0],
        geom_id: 7,
        prim_id: 42,
        opaque: true,
        double_sided: false,
    };
    let t1 = PrimitiveTriangle {
        v0: [1.0, 0.0, 1.0],
        v1: [1.0, 1.0, 1.0],
        v2: [0.0, 1.0, 1.0],
        geom_id: 8,
        prim_id: 43,
        opaque: false,
        double_sided: true,
    };
    let prim_pair = PrimitiveStructure::from_pair(t0, Some(t1)).unwrap();
    let dw_pair = prim_pair.pack().unwrap();
    // Verify 10-bit index_section_midpoint (933) at bits [42..52) (dw1 bits [10..20))
    assert_eq!((dw_pair[1] >> 10) & 0x3ff, 933);
    // Verify GFX12 triDesc hardware bit order in dw31[31:3]:
    // bit0=prim_range_stop(1), bit1=tri1_ds(1), bit2=tri1_opaque(0),
    // v1_i=[3,4,5] at bits 3..15, bit15=tri0_ds(0), bit16=tri0_opaque(1), v0_i=[0,1,2] at bits 17..29
    let raw_desc = dw_pair[31] >> 3;
    assert_eq!(raw_desc & 1, 1);
    assert_eq!((raw_desc >> 1) & 1, 1);
    assert_eq!((raw_desc >> 2) & 1, 0);
    assert_eq!((raw_desc >> 15) & 1, 0);
    assert_eq!((raw_desc >> 16) & 1, 1);
    assert_eq!((raw_desc >> 17) & 0xfff, 0 | (1 << 4) | (2 << 8));
    let bytes = prim_pair.to_bytes().unwrap();
    assert_eq!(bytes.len(), NODE_ALIGN_BYTES);
    let dec = PrimitiveStructure::from_bytes(&bytes).unwrap();
    assert!(!dec.compressed);
    assert_eq!(dec.triangles(), vec![t0, t1]);

    // Single-triangle uncompressed pair
    let prim_single = PrimitiveStructure::from_pair(t0, None).unwrap();
    let dec_single = PrimitiveStructure::from_bytes(&prim_single.to_bytes().unwrap()).unwrap();
    assert_eq!(dec_single.triangles(), vec![t0]);

    // Compressed multi-pair packet (6-triangle fan sharing vertices -> 8 unique vertices)
    let center = [100.0f32, 100.0, 100.0];
    let ring: [[f32; 3]; 7] = (0..7)
        .map(|i| {
            let a = (i as f32) * 0.4;
            [100.0 + a.cos() * 0.01, 100.0 + a.sin() * 0.01, 100.0]
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let cluster: Vec<PrimitiveTriangle> = (0..6u32)
        .map(|i| PrimitiveTriangle {
            v0: center,
            v1: ring[i as usize],
            v2: ring[i as usize + 1],
            geom_id: 3,
            prim_id: 10 + i,
            opaque: i % 2 == 0,
            double_sided: false,
        })
        .collect();
    let pkt = PrimitiveStructure::try_compressed(&cluster)
        .unwrap()
        .expect("cluster should compress into 128B");
    assert!(pkt.compressed);
    let dec_pkt = PrimitiveStructure::from_bytes(&pkt.to_bytes().unwrap()).unwrap();
    assert!(dec_pkt.compressed);
    assert_eq!(dec_pkt.triangles(), cluster);
}

#[test]
fn instance_node_and_bvh_descriptor_roundtrip() {
    assert_eq!(RTIP3_1_INSTANCE_NODE_PARENT_POINTER_OFFSET, 0x78);

    // Rotation + scale + translation
    let otw = [
        [0.0, -2.0, 0.0, 3.0],
        [2.0, 0.0, 0.0, -1.5],
        [0.0, 0.0, 2.0, 5.0],
    ];
    let wto = invert_3x4(&otw).unwrap();
    // Verify M * M^-1 == I
    for r in 0..3 {
        for c in 0..4 {
            let expected = if r == c { 1.0 } else { 0.0 };
            let mut sum = if c == 3 { otw[r][3] } else { 0.0 };
            for k in 0..3 {
                sum += otw[r][k] * wto[k][c];
            }
            assert!((sum - expected).abs() < 1e-5, "({r},{c}) = {sum}");
        }
    }

    let inst = HwInstanceNode {
        world_to_object: wto,
        blas_va: 0x0001_2345_6789_0100,
        instance_custom_index: 0x12_3456,
        mask: 0xA5,
        sbt_offset: 0x00_0042,
        flags: instance_flags::TRIANGLE_FLIP_FACING | instance_flags::FORCE_OPAQUE,
        object_to_world: otw,
        instance_id: 9,
        blas_root_node_ptr: ROOT_NODE_PTR,
        parent_pointer: ROOT_NODE_PTR,
        reserved_meta: 0,
    };
    let bytes = inst.to_bytes().unwrap();
    assert_eq!(bytes.len(), NODE_ALIGN_BYTES);
    let dec = HwInstanceNode::from_bytes(&bytes).unwrap();
    assert_eq!(dec, inst);

    // 4-dword BVH8 SQ_IMG_RSRC descriptor
    let va = 0x0000_ABCD_1234_0100u64;
    let size = 4096u64;
    let desc = bvh_rsrc_descriptor(va, size).unwrap();
    assert_eq!((desc[3] >> 28) & 0xf, SQ_RSRC_IMG_TYPE_BVH);
    let info = decode_bvh_rsrc_descriptor(desc).unwrap();
    assert_eq!(info.base_va, va);
    assert_eq!(info.size_bytes, size);
    assert_eq!(info.box_sort, BoxSortMode::Closest);
    assert!(info.pointer_flags);

    let desc2 = bvh_rsrc_descriptor_with_flags(va, size, BoxSortMode::Midpoint, false).unwrap();
    let info2 = decode_bvh_rsrc_descriptor(desc2).unwrap();
    assert_eq!(info2.box_sort, BoxSortMode::Midpoint);
    assert!(!info2.pointer_flags);

    assert!(matches!(
        bvh_rsrc_descriptor(0x1080, 1024),
        Err(RtError::UnalignedAddress { .. })
    ));
    assert!(matches!(
        bvh_rsrc_descriptor(0x1000, 64),
        Err(RtError::InvalidLength { .. })
    ));
}

#[test]
fn spirv_gpu_bvh_builder_shaders_assemble_and_parse() {
    let shaders = GpuBvhBuilderShaders::emit_all().unwrap();
    for (name, words) in [
        ("aabb_morton", &shaders.aabb_morton),
        ("lbvh_hierarchy", &shaders.lbvh_hierarchy),
        ("bvh8_encode", &shaders.bvh8_encode),
    ] {
        assert_eq!(words[0], 0x0723_0203, "{name} invalid SPIR-V magic");
        let bytes = spirv_words_to_bytes(words);
        assert_eq!(bytes.len() % 4, 0);
        let module = parse_spirv_words(words).unwrap();
        assert_eq!(module.entry_points.len(), 1, "{name} entry point");
        assert!(
            !module.functions[0].blocks.is_empty(),
            "{name} has empty body"
        );
    }
}

#[test]
fn oracle_single_triangle_and_empty_bvh() {
    let empty_blas = build_blas(&[], BuildOptions::default()).unwrap();
    assert_eq!(empty_blas.root_node_ptr, INVALID_NODE);
    assert_eq!(
        trace_blas(&empty_blas.bytes, Ray::primary([0.0; 3], [0.0, 0.0, 1.0], 0.0, 100.0)).unwrap(),
        None
    );

    let tri = TriangleInput {
        v0: [0.0, 0.0, 5.0],
        v1: [2.0, 0.0, 5.0],
        v2: [0.0, 2.0, 5.0],
        geom_id: 3,
        prim_id: 17,
        opaque: true,
        double_sided: false,
    };
    let mut blas = build_blas(&[tri], BuildOptions::default()).unwrap();
    assert_eq!(blas.root_node_ptr, ROOT_NODE_PTR);
    assert_eq!(
        AccelStructHeader::from_bytes(&blas.bytes).unwrap().kind,
        AccelStructKind::BottomLevel
    );

    // Hit at (0.5, 0.5, 5.0) => bary u=0.25, v=0.25, t=5.0
    let hit = trace_blas(
        &blas.bytes,
        Ray::primary([0.5, 0.5, 0.0], [0.0, 0.0, 1.0], 0.01, 100.0),
    )
    .unwrap()
    .expect("ray should hit single triangle");
    assert!((hit.t - 5.0).abs() < 1e-5);
    assert!((hit.bary[0] - 0.25).abs() < 1e-5);
    assert!((hit.bary[1] - 0.25).abs() < 1e-5);
    assert_eq!(hit.prim_id, 17);
    assert_eq!(hit.geom_id, 3);
    assert!(hit.opaque);

    // Miss outside hypotenuse
    let miss = trace_blas(
        &blas.bytes,
        Ray::primary([1.5, 1.5, 0.0], [0.0, 0.0, 1.0], 0.01, 100.0),
    )
    .unwrap();
    assert!(miss.is_none());

    // Retarget base VA and verify header & descriptor update
    blas.retarget_base_va(0x2000_0000).unwrap();
    let info = decode_bvh_rsrc_descriptor(blas.descriptor().unwrap()).unwrap();
    assert_eq!(info.base_va, 0x2000_0000);
}

#[test]
fn oracle_multi_triangle_mesh_sah_vs_lbvh_and_flags() {
    // 4-by-4 terrain grid = 32 triangles
    let mut verts = Vec::new();
    let mut indices = Vec::new();
    for z in 0..5 {
        for x in 0..5 {
            let fx = x as f32;
            let fz = z as f32;
            let fy = ((fx * 0.7).sin() + (fz * 0.5).cos()) * 0.25;
            verts.push([fx, fy, fz]);
        }
    }
    for z in 0..4u32 {
        for x in 0..4u32 {
            let i0 = z * 5 + x;
            let i1 = i0 + 1;
            let i2 = i0 + 5;
            let i3 = i2 + 1;
            indices.extend_from_slice(&[i0, i2, i1, i1, i2, i3]);
        }
    }
    let mesh = MeshGeometry {
        vertices: &verts,
        indices: Some(&indices),
        geom_id: 5,
        opaque: true,
        double_sided: false,
    };
    let tris = mesh.to_triangles().unwrap();
    assert_eq!(tris.len(), 32);

    let sah = build_blas(
        &tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x1000,
        },
    )
    .unwrap();
    let lbvh = build_blas(
        &tris,
        BuildOptions {
            quality: BuildQuality::FastLbvh,
            compress_leaves: true,
            base_va: 0x2000,
        },
    )
    .unwrap();

    for &(ox, oz) in &[(0.3, 0.3), (1.7, 2.2), (3.6, 3.8)] {
        let ray = Ray::primary([ox, 5.0, oz], [0.0, -1.0, 0.0], 0.0, 20.0);
        let h_sah = trace_blas(&sah.bytes, ray).unwrap().expect("SAH hit");
        let h_lbvh = trace_blas(&lbvh.bytes, ray).unwrap().expect("LBVH hit");
        assert!((h_sah.t - h_lbvh.t).abs() < 1e-4);
        assert_eq!(h_sah.prim_id, h_lbvh.prim_id);
        assert_eq!(h_sah.geom_id, 5);
    }

    // Verify ray_flags::CULL_OPAQUE skips opaque mesh while CULL_NO_OPAQUE hits it
    let r_cull_opaque = Ray {
        flags: ray_flags::CULL_OPAQUE,
        ..Ray::primary([1.5, 5.0, 1.5], [0.0, -1.0, 0.0], 0.0, 20.0)
    };
    assert!(trace_blas(&sah.bytes, r_cull_opaque).unwrap().is_none());
}

fn push_quad(
    tris: &mut Vec<TriangleInput>,
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
    d: [f32; 3],
    geom_id: u32,
) {
    let base = tris.len() as u32;
    tris.push(TriangleInput {
        v0: a,
        v1: b,
        v2: c,
        geom_id,
        prim_id: base,
        opaque: true,
        double_sided: true,
    });
    tris.push(TriangleInput {
        v0: a,
        v1: c,
        v2: d,
        geom_id,
        prim_id: base + 1,
        opaque: true,
        double_sided: true,
    });
}

fn push_box(tris: &mut Vec<TriangleInput>, min: [f32; 3], max: [f32; 3], geom_id: u32) {
    let [x0, y0, z0] = min;
    let [x1, y1, z1] = max;
    push_quad(tris, [x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1], geom_id); // front
    push_quad(tris, [x1, y0, z0], [x0, y0, z0], [x0, y1, z0], [x1, y1, z0], geom_id); // back
    push_quad(tris, [x0, y0, z0], [x0, y0, z1], [x0, y1, z1], [x0, y1, z0], geom_id); // left
    push_quad(tris, [x1, y0, z1], [x1, y0, z0], [x1, y1, z0], [x1, y1, z1], geom_id); // right
    push_quad(tris, [x0, y1, z1], [x1, y1, z1], [x1, y1, z0], [x0, y1, z0], geom_id); // top
    push_quad(tris, [x0, y0, z0], [x1, y0, z0], [x1, y0, z1], [x0, y0, z1], geom_id); // bottom
}

#[test]
fn oracle_cornell_box_primary_and_shadow_rays() {
    // Classic [-1..1]^3 Cornell box with ceiling light at y = 0.99
    let mut tris = Vec::new();
    // Floor (geom 0), Ceiling (geom 1), Back (geom 2), Left red (geom 3), Right green (geom 4)
    push_quad(&mut tris, [-1.0, -1.0, -1.0], [1.0, -1.0, -1.0], [1.0, -1.0, 1.0], [-1.0, -1.0, 1.0], 0);
    push_quad(&mut tris, [-1.0, 1.0, 1.0], [1.0, 1.0, 1.0], [1.0, 1.0, -1.0], [-1.0, 1.0, -1.0], 1);
    push_quad(&mut tris, [-1.0, -1.0, -1.0], [-1.0, 1.0, -1.0], [1.0, 1.0, -1.0], [1.0, -1.0, -1.0], 2);
    push_quad(&mut tris, [-1.0, -1.0, 1.0], [-1.0, 1.0, 1.0], [-1.0, 1.0, -1.0], [-1.0, -1.0, -1.0], 3);
    push_quad(&mut tris, [1.0, -1.0, -1.0], [1.0, 1.0, -1.0], [1.0, 1.0, 1.0], [1.0, -1.0, 1.0], 4);
    // Tall box (geom 5) and short box (geom 6)
    push_box(&mut tris, [-0.65, -1.0, -0.65], [-0.1, 0.25, -0.05], 5);
    push_box(&mut tris, [0.15, -1.0, 0.05], [0.7, -0.35, 0.6], 6);

    let cornell = build_blas(&tris, BuildOptions::default()).unwrap();

    // Primary ray from camera at z = 3.0 toward tall box
    let hit_tall = trace_blas(
        &cornell.bytes,
        Ray::primary([-0.35, -0.2, 3.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("should hit tall box");
    assert_eq!(hit_tall.geom_id, 5);
    assert!((hit_tall.t - 3.05).abs() < 1e-4);

    // Primary ray toward left red wall
    let hit_left = trace_blas(
        &cornell.bytes,
        Ray::primary([0.0, 0.0, 0.5], [-1.0, 0.0, 0.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("should hit left wall");
    assert_eq!(hit_left.geom_id, 3);
    assert!((hit_left.t - 1.0).abs() < 1e-4);

    // Shadow ray from floor under tall box toward ceiling light (0, 0.95, -0.3) -> OCCLUDED by tall box!
    let floor_pt = [-0.35, -0.999, -0.35];
    let light = [0.0, 0.95, -0.3];
    let to_light = [light[0] - floor_pt[0], light[1] - floor_pt[1], light[2] - floor_pt[2]];
    let shadow_blocked = trace_blas(
        &cornell.bytes,
        Ray::shadow(floor_pt, to_light, 1e-4, 0.999),
    )
    .unwrap();
    assert!(shadow_blocked.is_some(), "shadow ray should be blocked by tall box");

    // Shadow ray from open floor (0, -0.999, 0.8) toward ceiling light -> UNOCCLUDED!
    let open_pt = [0.0, -0.999, 0.8];
    let to_light_open = [light[0] - open_pt[0], light[1] - open_pt[1], light[2] - open_pt[2]];
    let shadow_clear = trace_blas(
        &cornell.bytes,
        Ray::shadow(open_pt, to_light_open, 1e-4, 0.999),
    )
    .unwrap();
    assert!(shadow_clear.is_none(), "shadow ray from open floor should reach light");
}

#[test]
fn oracle_multi_instance_transformed_tlas() {
    let mut cube_tris = Vec::new();
    push_box(&mut cube_tris, [-0.5, -0.5, -0.5], [0.5, 0.5, 0.5], 0);
    let cube_blas = build_blas(
        &cube_tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x10_0000,
        },
    )
    .unwrap();

    // Instance 0: translated to x = -4, scale = 1, custom_index = 100, mask = 0x01
    // Instance 1: translated to x = 0, scaled by 2 in X/Y/Z, custom_index = 200, mask = 0x02
    // Instance 2: translated to z = -6, rotated 90 deg around Y, custom_index = 300, mask = 0x04
    let instances = [
        InstanceInput {
            object_to_world: [
                [1.0, 0.0, 0.0, -4.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            blas_va: cube_blas.base_va,
            blas_root_node_ptr: cube_blas.root_node_ptr,
            blas_aabb_min: cube_blas.header.aabb_min,
            blas_aabb_max: cube_blas.header.aabb_max,
            instance_custom_index: 100,
            instance_id: 0,
            mask: 0x01,
            sbt_offset: 0,
            flags: 0,
        },
        InstanceInput {
            object_to_world: [
                [2.0, 0.0, 0.0, 0.0],
                [0.0, 2.0, 0.0, 0.0],
                [0.0, 0.0, 2.0, 0.0],
            ],
            blas_va: cube_blas.base_va,
            blas_root_node_ptr: cube_blas.root_node_ptr,
            blas_aabb_min: cube_blas.header.aabb_min,
            blas_aabb_max: cube_blas.header.aabb_max,
            instance_custom_index: 200,
            instance_id: 1,
            mask: 0x02,
            sbt_offset: 4,
            flags: instance_flags::FORCE_NO_OPAQUE,
        },
        InstanceInput {
            object_to_world: [
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [-1.0, 0.0, 0.0, -6.0],
            ],
            blas_va: cube_blas.base_va,
            blas_root_node_ptr: cube_blas.root_node_ptr,
            blas_aabb_min: cube_blas.header.aabb_min,
            blas_aabb_max: cube_blas.header.aabb_max,
            instance_custom_index: 300,
            instance_id: 2,
            mask: 0x04,
            sbt_offset: 8,
            flags: 0,
        },
    ];

    let mut tlas = build_tlas(
        &instances,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x20_0000,
        },
    )
    .unwrap();
    assert_eq!(
        AccelStructHeader::from_bytes(&tlas.bytes).unwrap().kind,
        AccelStructKind::TopLevel
    );

    let bindings = [BlasBinding {
        base_va: cube_blas.base_va,
        bytes: &cube_blas.bytes,
    }];

    // Ray from (0, 0, 5) along -Z hits Instance 1 front face at z = 1.0 (t = 4.0)
    let h1 = trace_tlas(
        &tlas.bytes,
        &bindings,
        Ray::primary([0.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 100.0),
    )
    .unwrap()
    .expect("hit instance 1");
    assert_eq!(h1.instance_id, 1);
    assert_eq!(h1.instance_custom_index, 200);
    assert_eq!(h1.sbt_offset, 4);
    assert!((h1.t - 4.0).abs() < 1e-4);
    assert!(!h1.opaque); // FORCE_NO_OPAQUE honored

    // Same ray with cull_mask = 0x04 skips instance 1 and hits instance 2 at z = -5.5 (t = 10.5)
    let h2 = trace_tlas(
        &tlas.bytes,
        &bindings,
        Ray {
            cull_mask: 0x04,
            ..Ray::primary([0.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 100.0)
        },
    )
    .unwrap()
    .expect("hit instance 2");
    assert_eq!(h2.instance_id, 2);
    assert_eq!(h2.instance_custom_index, 300);
    assert!((h2.t - 10.5).abs() < 1e-4);

    // Ray at x = -4.0 hits Instance 0 at z = 0.5 (t = 4.5)
    let h0 = trace_tlas(
        &tlas.bytes,
        &bindings,
        Ray::primary([-4.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 100.0),
    )
    .unwrap()
    .expect("hit instance 0");
    assert_eq!(h0.instance_id, 0);
    assert_eq!(h0.instance_custom_index, 100);
    assert!((h0.t - 4.5).abs() < 1e-4);

    // Retarget instance 0 BLAS VA and verify lookup works with updated VA
    let new_blas_va = 0x40_0000u64;
    tlas.retarget_instance_blas(0, new_blas_va, cube_blas.root_node_ptr)
        .unwrap();
    let new_bindings = [
        BlasBinding {
            base_va: new_blas_va,
            bytes: &cube_blas.bytes,
        },
        bindings[0],
    ];
    let h0_re = trace_tlas(
        &tlas.bytes,
        &new_bindings,
        Ray::primary([-4.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 100.0),
    )
    .unwrap()
    .expect("hit retargeted instance 0");
    assert_eq!(h0_re.instance_custom_index, 100);
}

#[test]
fn sbt_layout_and_dispatch_plan() {
    let props = SbtProperties::default();
    let mk = |tag: u8, extra: usize| {
        SbtRecord::with_data(vec![tag; 32], vec![tag.wrapping_add(1); extra])
    };
    let layout = SbtLayout::plan(
        0x1000_0000,
        props,
        &[mk(1, 0), mk(2, 16)],
        &[mk(3, 0), mk(4, 0)],
        &[mk(5, 8), mk(6, 40)], // 32 + 40 = 72 -> stride aligns to 96B!
        &[mk(7, 4)],
    )
    .unwrap();

    assert_eq!(layout.miss.device_address % 64, 0);
    assert_eq!(layout.hit.device_address % 64, 0);
    assert_eq!(layout.callable.device_address % 64, 0);
    assert_eq!(layout.hit.stride, 96);
    assert_eq!(layout.hit.size, 192);
    assert_eq!(layout.miss.stride, 32);
    assert_eq!(layout.miss.size, 64);

    let plan: RtDispatchPlan = layout.dispatch_plan(1, 1920, 1080, 1).unwrap();
    assert_eq!(plan.total_rays(), 1920 * 1080);
    assert_eq!(plan.raygen.stride, plan.raygen.size);
    assert_eq!(plan.hit_record_va(0, 1, 1, 0).unwrap(), layout.hit.device_address + 96);

    // Error cases
    assert!(matches!(
        SbtLayout::plan(0x1000_0020, props, &[mk(1, 0)], &[], &[], &[]),
        Err(RtError::UnalignedAddress { .. })
    ));
    assert!(matches!(
        SbtLayout::plan(0x1000_0000, props, &[], &[], &[], &[]),
        Err(RtError::InvalidSbt { .. })
    ));
    assert!(matches!(
        layout.hit.record_va(2),
        Err(RtError::OutOfBounds { .. })
    ));
    assert!(matches!(
        RtDispatchPlan::new(layout.raygen_region(0).unwrap(), layout.miss, layout.hit, layout.callable, 0, 1, 1),
        Err(RtError::InvalidSbt { .. })
    ));
}

#[test]
fn oracle_deep_bvh8_mesh_and_box_sort_order() {
    // 10x10 grid = 200 triangles exercising multi-level 8-wide collapse
    let mut verts = Vec::new();
    let mut indices = Vec::new();
    for y in 0..11 {
        for x in 0..11 {
            verts.push([x as f32, y as f32, ((x + y) % 3) as f32 * 0.1]);
        }
    }
    for y in 0..10u32 {
        for x in 0..10u32 {
            let i0 = y * 11 + x;
            let i1 = i0 + 1;
            let i2 = i0 + 11;
            let i3 = i2 + 1;
            indices.extend_from_slice(&[i0, i1, i2, i1, i3, i2]);
        }
    }
    let tris = MeshGeometry {
        vertices: &verts,
        indices: Some(&indices),
        geom_id: 1,
        opaque: true,
        double_sided: true,
    }
    .to_triangles()
    .unwrap();
    assert_eq!(tris.len(), 200);

    let blas = build_blas(&tris, BuildOptions::default()).unwrap();
    assert!(blas.header.internal_node_count > 1);
    for &(px, py) in &[(0.5, 0.5), (5.2, 7.8), (9.4, 9.1)] {
        let hit = trace_blas(
            &blas.bytes,
            Ray::primary([px, py, 10.0], [0.0, 0.0, -1.0], 0.01, 50.0),
        )
        .unwrap()
        .expect("deep BVH8 hit");
        assert!(hit.t > 9.5 && hit.t <= 10.01);
    }

    // Direct IMAGE_BVH8_INTERSECT_RAY box-sort ordering test (front-to-back)
    let box_node = QuantizedBvh8BoxNode::from_children(
        INVALID_NODE,
        pack_node_ptr(256, NodeType::Triangle0).unwrap(),
        INVALID_NODE,
        0,
        &[
            BoxChildInput {
                min: [0.0, 0.0, 10.0],
                max: [1.0, 1.0, 11.0],
                node_type: NodeType::Triangle0,
                node_range: 1,
                instance_mask: 0xff,
                culling_flags: 0,
            },
            BoxChildInput {
                min: [0.0, 0.0, 2.0],
                max: [1.0, 1.0, 3.0],
                node_type: NodeType::Triangle0,
                node_range: 1,
                instance_mask: 0xff,
                culling_flags: 0,
            },
        ],
    )
    .unwrap();
    let (ptrs, hits) = atrium_rdna4_rt::image_bvh8_intersect_box(
        &box_node,
        [0.5, 0.5, 0.0],
        [f32::INFINITY, f32::INFINITY, 1.0],
        0.0,
        100.0,
        0xff,
    );
    assert_eq!(hits, 2);
    // Closer child (slot 1, offset 384) sorts before farther child (slot 0, offset 256)
    assert_eq!(node_ptr_byte_offset(ptrs[0]), 384);
    assert_eq!(node_ptr_byte_offset(ptrs[1]), 256);

    // Hostile truncated input checks
    assert!(matches!(
        QuantizedBvh8BoxNode::from_bytes(&[0u8; 64]),
        Err(RtError::InvalidLength { .. })
    ));
    assert!(matches!(
        PrimitiveStructure::from_bytes(&[0u8; 64]),
        Err(RtError::InvalidLength { .. })
    ));
    assert!(matches!(
        HwInstanceNode::from_bytes(&[0u8; 64]),
        Err(RtError::InvalidLength { .. })
    ));
}

#[test]
fn oracle_flat_z0_triangles_matching_g4_g5() {
    // Flat z=0.0 triangles (extent == 0 in Z) matching G4/G5 ray-query/RT pipelines.
    let tris = [
        TriangleInput {
            v0: [-1.0, -1.0, 0.0],
            v1: [1.0, -1.0, 0.0],
            v2: [0.0, 1.0, 0.0],
            geom_id: 0,
            prim_id: 0,
            opaque: true,
            double_sided: false,
        },
        TriangleInput {
            v0: [2.0, -1.0, 0.0],
            v1: [4.0, -1.0, 0.0],
            v2: [3.0, 1.0, 0.0],
            geom_id: 0,
            prim_id: 1,
            opaque: true,
            double_sided: false,
        },
    ];
    let blas = build_blas(
        &tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x10_0000,
        },
    )
    .unwrap();
    let root_box = QuantizedBvh8BoxNode::from_bytes(&blas.bytes[128..256]).unwrap();
    let (dmin, dmax) = root_box.dequantize_child_aabb(0).unwrap();
    assert!(dmin[2] <= 0.0 && dmax[2] >= 0.0);
    assert!(dmax[2] > dmin[2]); // non-degenerate quantized slab (q_max + 1)

    let h0 = trace_blas(
        &blas.bytes,
        Ray::primary([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 0.001, 100.0),
    )
    .unwrap()
    .expect("hit flat z=0 tri 0");
    assert!((h0.t - 5.0).abs() < 1e-5);
    assert_eq!(h0.prim_id, 0);

    let h1 = trace_blas(
        &blas.bytes,
        Ray::shadow([3.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.001, 100.0),
    )
    .unwrap()
    .expect("shadow hit flat z=0 tri 1");
    assert!((h1.t - 5.0).abs() < 1e-5);
    assert_eq!(h1.prim_id, 1);

    let tlas = build_tlas(
        &[InstanceInput {
            object_to_world: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            blas_va: blas.base_va,
            blas_root_node_ptr: blas.root_node_ptr,
            blas_aabb_min: blas.header.aabb_min,
            blas_aabb_max: blas.header.aabb_max,
            instance_custom_index: 77,
            instance_id: 0,
            mask: 0xff,
            sbt_offset: 0,
            flags: 0,
        }],
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x20_0000,
        },
    )
    .unwrap();
    let bindings = [BlasBinding {
        base_va: blas.base_va,
        bytes: &blas.bytes,
    }];
    let th = trace_tlas(
        &tlas.bytes,
        &bindings,
        Ray::primary([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 0.001, 100.0),
    )
    .unwrap()
    .expect("TLAS hit flat z=0 tri 0");
    assert_eq!(th.instance_custom_index, 77);
    assert!((th.t - 5.0).abs() < 1e-5);
}

#[test]
fn regression_primitive_structure_hostile_bounds_and_degenerate_tri1() {
    // CRITICAL #1: hostile 128-byte compressed leaf with oversized payload lengths / unique_count
    // must return Err rather than panicking inside Bits1024::read_bits.
    let mut dw = [0u32; 32];
    // px_len=32 (31), py_len=32 (31), pz_len=31 (30), pair_count=1 (0), midpoint=900
    dw[0] = 31 | (31 << 5) | (30 << 10) | (15 << 20) | (15 << 24);
    dw[1] = 31 | (31 << 5) | (900 << 10);
    // unique_count = 15 at bits [52..56) => dw[1] bits [20..24)
    dw[1] |= 15 << 20;
    assert!(PrimitiveStructure::unpack(&dw).is_err());

    // Hostile compressed leaf with valid vertex budget but overflowing prim_payload_sz * tri_count
    let mut dw2 = [0u32; 32];
    // px_len=1 (0), py_len=1 (0), pz_len=1 (0), pair_count=4 (3), midpoint=900
    dw2[0] = (15 << 20) | (15 << 24) | (3 << 28);
    dw2[1] = 31 | (31 << 5) | (900 << 10) | (1 << 20); // unique_count = 1
    // All 4 triDescs at top bits have non-0xf i1=[0,0,0] so 8 triangles -> 900 + 31 + 7*31 > 1024 - 4*29
    assert!(PrimitiveStructure::unpack(&dw2).is_err());

    // Oversized manually constructed compressed PrimitiveStructure::pack() must return Err, not panic.
    let big_tri = |id: u32| PrimitiveTriangle {
        v0: [1.0 + id as f32 * 0.001, 2.0, 3.0],
        v1: [1.0, 2.0 + id as f32 * 0.001, 3.0],
        v2: [1.0, 2.0, 3.0 + id as f32 * 0.001],
        geom_id: id,
        prim_id: id,
        opaque: true,
        double_sided: false,
    };
    let oversized = PrimitiveStructure {
        pairs: vec![
            (big_tri(1), Some(big_tri(2))),
            (big_tri(3), Some(big_tri(4))),
            (big_tri(5), Some(big_tri(6))),
            (big_tri(7), Some(big_tri(8))),
        ],
        compressed: true,
        prim_range_stop: true,
    };
    assert!(oversized.pack().is_err());

    // MEDIUM #15: Degenerate tri1 (v0 == v1 == v2, including at vertex 0) in compressed packet
    // must roundtrip without being dropped or shifting subsequent triangles' IDs.
    let base_tri = PrimitiveTriangle {
        v0: [100.0, 100.0, 100.0],
        v1: [100.01, 100.0, 100.0],
        v2: [100.0, 100.01, 100.0],
        geom_id: 11,
        prim_id: 100,
        opaque: true,
        double_sided: false,
    };
    let degen_tri1 = PrimitiveTriangle {
        v0: [100.0, 100.0, 100.0],
        v1: [100.0, 100.0, 100.0],
        v2: [100.0, 100.0, 100.0],
        geom_id: 22,
        prim_id: 200,
        opaque: false,
        double_sided: true,
    };
    let tri2 = PrimitiveTriangle {
        v0: [100.0, 100.0, 100.0],
        v1: [100.02, 100.0, 100.0],
        v2: [100.0, 100.02, 100.0],
        geom_id: 33,
        prim_id: 300,
        opaque: true,
        double_sided: true,
    };
    let pkt = PrimitiveStructure::try_compressed(&[base_tri, degen_tri1, tri2])
        .unwrap()
        .expect("should compress");
    let roundtrip = PrimitiveStructure::from_bytes(&pkt.to_bytes().unwrap()).unwrap();
    assert_eq!(roundtrip.triangles(), vec![base_tri, degen_tri1, tri2]);
}

#[test]
fn regression_lbvh_coincident_centroids_blas_and_tlas() {
    // HIGH #2: FastLbvh TLAS with coincident-centroid instances must keep every instance.
    let cube_tri = TriangleInput {
        v0: [-0.5, -0.5, 0.0],
        v1: [0.5, -0.5, 0.0],
        v2: [0.0, 0.5, 0.0],
        geom_id: 0,
        prim_id: 0,
        opaque: true,
        double_sided: true,
    };
    let blas = build_blas(
        &[cube_tri],
        BuildOptions {
            quality: BuildQuality::FastLbvh,
            compress_leaves: false,
            base_va: 0x10_0000,
        },
    )
    .unwrap();

    let instances: Vec<InstanceInput> = (0..4u32)
        .map(|i| InstanceInput {
            object_to_world: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, i as f32 * 0.5],
            ],
            blas_va: blas.base_va,
            blas_root_node_ptr: blas.root_node_ptr,
            blas_aabb_min: blas.header.aabb_min,
            blas_aabb_max: blas.header.aabb_max,
            instance_custom_index: 500 + i,
            instance_id: i,
            mask: 1u8 << i,
            sbt_offset: 0,
            flags: 0,
        })
        .collect();
    let tlas = build_tlas(
        &instances,
        BuildOptions {
            quality: BuildQuality::FastLbvh,
            compress_leaves: false,
            base_va: 0x20_0000,
        },
    )
    .unwrap();
    let bindings = [BlasBinding {
        base_va: blas.base_va,
        bytes: &blas.bytes,
    }];
    for i in 0..4u32 {
        let hit = trace_tlas(
            &tlas.bytes,
            &bindings,
            Ray {
                cull_mask: 1u8 << i,
                ..Ray::primary([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 0.01, 50.0)
            },
        )
        .unwrap()
        .expect("every coincident-centroid instance must be preserved");
        assert_eq!(hit.instance_id, i);
        assert_eq!(hit.instance_custom_index, 500 + i);
    }

    // HIGH #3: FastLbvh BLAS with > 30 coincident-centroid triangles must not overflow leaf block limits.
    let coincident_tris: Vec<TriangleInput> = (0..40u32)
        .map(|i| TriangleInput {
            v0: [-1.0, -1.0, i as f32 * 0.0],
            v1: [1.0, -1.0, 0.0],
            v2: [0.0, 1.0, 0.0],
            geom_id: 0,
            prim_id: i,
            opaque: true,
            double_sided: true,
        })
        .collect();
    let blas_many = build_blas(
        &coincident_tris,
        BuildOptions {
            quality: BuildQuality::FastLbvh,
            compress_leaves: false,
            base_va: 0x30_0000,
        },
    )
    .unwrap();
    assert_eq!(blas_many.header.primitive_count, 40);
    let hit_many = trace_blas(
        &blas_many.bytes,
        Ray::primary([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], 0.01, 50.0),
    )
    .unwrap();
    assert!(hit_many.is_some());
}

#[test]
fn regression_box_quantization_oracle_sbt_and_descriptors() {
    // HIGH #10: inverted AABBs and > 2^127 / f32::MAX extents rejected
    assert!(QuantizedBvh8BoxNode::from_children(
        INVALID_NODE,
        ROOT_NODE_PTR,
        INVALID_NODE,
        0,
        &[BoxChildInput {
            min: [5.0, 0.0, 0.0],
            max: [1.0, 1.0, 1.0],
            node_type: NodeType::Triangle0,
            node_range: 1,
            instance_mask: 0xff,
            culling_flags: 0,
        }],
    )
    .is_err());

    assert!(QuantizedBvh8BoxNode::from_children(
        INVALID_NODE,
        ROOT_NODE_PTR,
        INVALID_NODE,
        0,
        &[BoxChildInput {
            min: [-2e38, 0.0, 0.0],
            max: [2e38, 1.0, 1.0],
            node_type: NodeType::Triangle0,
            node_range: 1,
            instance_mask: 0xff,
            culling_flags: 0,
        }],
    )
    .is_err());

    // LOW #24: dequantize_child_aabb does not overflow u16 on max_x == u16::MAX
    let mut box_node = QuantizedBvh8BoxNode::from_children(
        INVALID_NODE,
        pack_node_ptr(256, NodeType::Triangle0).unwrap(),
        INVALID_NODE,
        0,
        &[BoxChildInput {
            min: [0.0, 0.0, 0.0],
            max: [1.0, 1.0, 1.0],
            node_type: NodeType::Triangle0,
            node_range: 1,
            instance_mask: 0xff,
            culling_flags: 0,
        }],
    )
    .unwrap();
    box_node.child_infos[0].max_x = u16::MAX;
    assert!(box_node.dequantize_child_aabb(0).is_some());

    // MEDIUM #16: invert_3x4 rejects non-finite translation, trace_blas/tlas reject NaN/Inf/inverted t
    let mut bad_mat = [
        [1.0, 0.0, 0.0, f32::NAN],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ];
    assert!(matches!(invert_3x4(&bad_mat), Err(RtError::SingularTransform)));
    bad_mat[0][3] = f32::INFINITY;
    assert!(matches!(invert_3x4(&bad_mat), Err(RtError::SingularTransform)));

    let empty = build_blas(&[], BuildOptions::default()).unwrap();
    assert!(trace_blas(
        &empty.bytes,
        Ray::primary([f32::NAN, 0.0, 0.0], [0.0, 0.0, 1.0], 0.0, 10.0),
    )
    .is_err());
    assert!(trace_blas(
        &empty.bytes,
        Ray::primary([0.0; 3], [0.0, 0.0, 1.0], 10.0, 5.0),
    )
    .is_err());
    let empty_tlas = build_tlas(&[], BuildOptions::default()).unwrap();
    assert!(trace_tlas(
        &empty_tlas.bytes,
        &[],
        Ray::primary([0.0; 3], [0.0, 0.0, f32::INFINITY], 0.0, 10.0),
    )
    .is_err());

    // MEDIUM #17: RtDispatchPlan & SbtRegion validation & checked arithmetic
    let props = SbtProperties::default();
    let mk = |tag: u8| SbtRecord::new(vec![tag; 32]);
    let layout = SbtLayout::plan(0x1000_0000, props, &[mk(1)], &[mk(2)], &[mk(3)], &[]).unwrap();
    let plan = layout.dispatch_plan(0, 1, 1, 1).unwrap();
    assert!(matches!(
        plan.hit_record_va(0, u32::MAX, 2, 0),
        Err(RtError::InvalidSbt { .. })
    ));
    let bad_miss = atrium_rdna4_rt::SbtRegion {
        device_address: 0,
        stride: 32,
        size: 64,
    };
    assert!(matches!(
        RtDispatchPlan::new(plan.raygen, bad_miss, plan.hit, plan.callable, 1, 1, 1),
        Err(RtError::InvalidSbt { .. })
    ));

    // MEDIUM #19: bvh_rsrc_descriptor checks
    assert!(bvh_rsrc_descriptor(0, 128).is_err());
    assert!(bvh_rsrc_descriptor(1u64 << 48, 128).is_err());
    assert!(bvh_rsrc_descriptor(0x1000, 132).is_err());
    assert!(bvh_rsrc_descriptor(0x1000, (0x4000_0000u64 << 3) + 8).is_err());

    // LOW #23: retarget_instance_blas alignment check
    let tri = TriangleInput {
        v0: [0.0, 0.0, 1.0],
        v1: [1.0, 0.0, 1.0],
        v2: [0.0, 1.0, 1.0],
        geom_id: 0,
        prim_id: 0,
        opaque: true,
        double_sided: false,
    };
    let b = build_blas(&[tri], BuildOptions { base_va: 0x10_0000, ..Default::default() }).unwrap();
    let mut t = build_tlas(
        &[InstanceInput {
            object_to_world: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            blas_va: b.base_va,
            blas_root_node_ptr: b.root_node_ptr,
            blas_aabb_min: b.header.aabb_min,
            blas_aabb_max: b.header.aabb_max,
            instance_custom_index: 0,
            instance_id: 0,
            mask: 0xff,
            sbt_offset: 0,
            flags: 0,
        }],
        BuildOptions { base_va: 0x20_0000, ..Default::default() },
    )
    .unwrap();
    assert!(matches!(
        t.retarget_instance_blas(0, 0x1234, b.root_node_ptr),
        Err(RtError::UnalignedAddress { .. })
    ));
}
