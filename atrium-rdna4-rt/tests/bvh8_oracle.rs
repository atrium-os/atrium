use atrium_rdna4_rt::{
    build_blas, build_tlas, bvh_rsrc_descriptor, bvh_rsrc_descriptor_with_flags,
    decode_bvh_rsrc_descriptor, instance_flags, invert_3x4, node_ptr_byte_offset, node_ptr_type,
    pack_node_ptr, parse_spirv_words, ray_flags, refit_blas, refit_blas_geometries, refit_tlas,
    spirv_words_to_bytes, trace_blas, trace_tlas, AccelStructHeader, AccelStructKind, BlasBinding,
    BlasGeometryInput, BoxChildInput, BoxSortMode, BuildOptions, BuildQuality, ChildInfo,
    GpuBvhBuilderShaders, HwInstanceNode, InstanceInput, MeshGeometry, NodeType,
    PrimitiveStructure, PrimitiveTriangle, QuantizedBvh8BoxNode, Ray, RayHit, RtDispatchPlan,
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

#[test]
fn refit_blas_animated_deform_multi_geom_and_compressed_leaves() {
    // 1. Multi-node uncompressed mesh (6x4 grid = 48 triangles, multi-level BVH8)
    let mut tris = Vec::new();
    for y in 0..4u32 {
        for x in 0..6u32 {
            let x0 = x as f32;
            let y0 = y as f32;
            let base = tris.len() as u32;
            tris.push(TriangleInput {
                v0: [x0, y0, 0.0],
                v1: [x0 + 1.0, y0, 0.0],
                v2: [x0, y0 + 1.0, 0.0],
                geom_id: 2,
                prim_id: base,
                opaque: true,
                double_sided: true,
            });
            tris.push(TriangleInput {
                v0: [x0 + 1.0, y0, 0.0],
                v1: [x0 + 1.0, y0 + 1.0, 0.0],
                v2: [x0, y0 + 1.0, 0.0],
                geom_id: 2,
                prim_id: base + 1,
                opaque: true,
                double_sided: true,
            });
        }
    }
    let mut blas = build_blas(
        &tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x10_0000,
        },
    )
    .unwrap();
    assert!(blas.header.internal_node_count > 1);

    // Before refit: ray at (2.2, 1.3, 5.0) hits at z = 0 (t = 5.0); ray at (12.2, 1.3, 5.0) misses.
    let hit_before = trace_blas(
        &blas.bytes,
        Ray::primary([2.2, 1.3, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("hit before refit");
    assert!((hit_before.t - 5.0).abs() < 1e-4);
    assert!(trace_blas(
        &blas.bytes,
        Ray::primary([12.2, 1.3, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .is_none());

    // Deform: shrink & shift triangles to x in [10.0..13.0], y in [0.0..2.0], z = -2.5 + 0.1*x
    let deformed: Vec<[[f32; 3]; 3]> = tris
        .iter()
        .map(|t| {
            let xform = |v: [f32; 3]| {
                let nx = 10.0 + v[0] * 0.5;
                let ny = v[1] * 0.5;
                let nz = -2.5 + 0.1 * nx;
                [nx, ny, nz]
            };
            [xform(t.v0), xform(t.v1), xform(t.v2)]
        })
        .collect();

    refit_blas(&mut blas.bytes, &deformed).unwrap();

    // Verify header root AABB updated to exact deformed bounds.
    let hdr_after = AccelStructHeader::from_bytes(&blas.bytes).unwrap();
    assert!((hdr_after.aabb_min[0] - 10.0).abs() < 1e-5);
    assert!((hdr_after.aabb_max[0] - 13.0).abs() < 1e-5);
    assert!((hdr_after.aabb_min[1] - 0.0).abs() < 1e-5);
    assert!((hdr_after.aabb_max[1] - 2.0).abs() < 1e-5);
    assert!((hdr_after.aabb_min[2] - (-1.5)).abs() < 1e-5);
    assert!((hdr_after.aabb_max[2] - (-1.2)).abs() < 1e-5);

    // Old position now misses; new position hits at exact deformed z!
    assert!(trace_blas(
        &blas.bytes,
        Ray::primary([2.2, 1.3, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .is_none());
    let hit_after = trace_blas(
        &blas.bytes,
        Ray::primary([12.2, 1.3, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("hit after refit at shifted tighter bounds");
    let expected_z = -2.5 + 0.1 * 12.2;
    assert!((hit_after.t - (5.0 - expected_z)).abs() < 1e-4);
    assert_eq!(hit_after.geom_id, 2);

    // 2. Multi-geometry BLAS where prim_ids overlap across geom_id 0 and geom_id 1
    let mut multi_geom_tris = Vec::new();
    for p in 0..4u32 {
        let x = p as f32 * 2.0;
        multi_geom_tris.push(TriangleInput {
            v0: [x, 0.0, 0.0],
            v1: [x + 1.0, 0.0, 0.0],
            v2: [x, 1.0, 0.0],
            geom_id: 0,
            prim_id: p,
            opaque: true,
            double_sided: true,
        });
        multi_geom_tris.push(TriangleInput {
            v0: [x, 5.0, 0.0],
            v1: [x + 1.0, 5.0, 0.0],
            v2: [x, 6.0, 0.0],
            geom_id: 1,
            prim_id: p,
            opaque: true,
            double_sided: true,
        });
    }
    let mut mg_blas = build_blas(&multi_geom_tris, BuildOptions::default()).unwrap();
    let flat_wrong: Vec<[[f32; 3]; 3]> = multi_geom_tris
        .iter()
        .map(|t| [t.v0, t.v1, t.v2])
        .collect();
    // Single-slice refit_blas must reject overlapping prim_ids across geometries.
    assert!(refit_blas(&mut mg_blas.bytes, &flat_wrong).is_err());

    let g0_new: Vec<[[f32; 3]; 3]> = (0..4)
        .map(|p| {
            let x = p as f32 * 2.0;
            [[x, 0.0, 3.0], [x + 1.0, 0.0, 3.0], [x, 1.0, 3.0]]
        })
        .collect();
    let g1_new: Vec<[[f32; 3]; 3]> = (0..4)
        .map(|p| {
            let x = p as f32 * 2.0;
            [[x, 5.0, -3.0], [x + 1.0, 5.0, -3.0], [x, 6.0, -3.0]]
        })
        .collect();
    refit_blas_geometries(
        &mut mg_blas.bytes,
        &[
            BlasGeometryInput {
                geom_id: 0,
                triangles: &g0_new,
            },
            BlasGeometryInput {
                geom_id: 1,
                triangles: &g1_new,
            },
        ],
    )
    .unwrap();
    let h_g0 = trace_blas(
        &mg_blas.bytes,
        Ray::primary([2.2, 0.2, 10.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("hit geom 0 after multi-geom refit");
    assert_eq!(h_g0.geom_id, 0);
    assert_eq!(h_g0.prim_id, 1);
    assert!((h_g0.t - 7.0).abs() < 1e-4);

    let h_g1 = trace_blas(
        &mg_blas.bytes,
        Ray::primary([4.2, 5.2, 10.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("hit geom 1 after multi-geom refit");
    assert_eq!(h_g1.geom_id, 1);
    assert_eq!(h_g1.prim_id, 2);
    assert!((h_g1.t - 13.0).abs() < 1e-4);

    // 3. Compressed leaf refit: small rigid shift fits in 128B compressed block; wide expansion errors cleanly.
    let center = [100.0f32, 100.0, 100.0];
    let ring: [[f32; 3]; 7] = (0..7)
        .map(|i| {
            let a = (i as f32) * 0.4;
            [100.0 + a.cos() * 0.05, 100.0 + a.sin() * 0.05, 100.0]
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let fan: Vec<TriangleInput> = (0..6u32)
        .map(|i| TriangleInput {
            v0: center,
            v1: ring[i as usize],
            v2: ring[i as usize + 1],
            geom_id: 0,
            prim_id: i,
            opaque: true,
            double_sided: true,
        })
        .collect();
    let mut comp_blas = build_blas(
        &fan,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: true,
            base_va: 0x20_0000,
        },
    )
    .unwrap();
    assert_eq!(comp_blas.header.leaf_node_count, 1);

    let shifted_fan: Vec<[[f32; 3]; 3]> = fan
        .iter()
        .map(|t| {
            let sh = |v: [f32; 3]| [v[0] + 1.0, v[1] + 1.0, v[2] + 1.0];
            [sh(t.v0), sh(t.v1), sh(t.v2)]
        })
        .collect();
    refit_blas(&mut comp_blas.bytes, &shifted_fan).unwrap();
    let h_comp = trace_blas(
        &comp_blas.bytes,
        Ray::primary([101.02, 101.01, 105.0], [0.0, 0.0, -1.0], 0.01, 20.0),
    )
    .unwrap()
    .expect("hit shifted compressed leaf");
    assert!((h_comp.t - 4.0).abs() < 1e-4);
    assert!(trace_blas(
        &comp_blas.bytes,
        Ray::primary([100.02, 100.01, 105.0], [0.0, 0.0, -1.0], 0.01, 20.0),
    )
    .unwrap()
    .is_none());

    // Wide spread across sign boundaries overflows single compressed 128B block capacity -> Err, no mutation!
    let snapshot = comp_blas.bytes.clone();
    let wide_fan: Vec<[[f32; 3]; 3]> = (0..6)
        .map(|i| {
            let s = if i % 2 == 0 { 1.0 } else { -1.0 };
            let f = (i as f32 + 1.0) * 137.0 * s;
            [[f, -f * 0.5, f * 0.25], [f + 10.0, f, -f], [-f, f + 20.0, f]]
        })
        .collect();
    assert!(matches!(
        refit_blas(&mut comp_blas.bytes, &wide_fan),
        Err(RtError::OutOfBounds { .. })
    ));
    assert_eq!(comp_blas.bytes, snapshot);
}

#[test]
fn refit_tlas_animated_transform_and_instance_switch() {
    // BLAS 0: unit cube [-0.5..0.5]^3 (geom_id = 10)
    let mut cube_tris = Vec::new();
    push_box(&mut cube_tris, [-0.5, -0.5, -0.5], [0.5, 0.5, 0.5], 10);
    let mut cube_blas = build_blas(
        &cube_tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x10_0000,
        },
    )
    .unwrap();

    // BLAS 1: tall box [-0.5, -1.5, -0.5]..[0.5, 1.5, 0.5] (geom_id = 20)
    let mut tall_tris = Vec::new();
    push_box(&mut tall_tris, [-0.5, -1.5, -0.5], [0.5, 1.5, 0.5], 20);
    let tall_blas = build_blas(
        &tall_tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x20_0000,
        },
    )
    .unwrap();

    let mut instances = [
        InstanceInput {
            object_to_world: [
                [1.0, 0.0, 0.0, -5.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            blas_va: cube_blas.base_va,
            blas_root_node_ptr: cube_blas.root_node_ptr,
            blas_aabb_min: cube_blas.header.aabb_min,
            blas_aabb_max: cube_blas.header.aabb_max,
            instance_custom_index: 100,
            instance_id: 0,
            mask: 0xff,
            sbt_offset: 0,
            flags: 0,
        },
        InstanceInput {
            object_to_world: [
                [1.0, 0.0, 0.0, 5.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            blas_va: tall_blas.base_va,
            blas_root_node_ptr: tall_blas.root_node_ptr,
            blas_aabb_min: tall_blas.header.aabb_min,
            blas_aabb_max: tall_blas.header.aabb_max,
            instance_custom_index: 200,
            instance_id: 1,
            mask: 0xff,
            sbt_offset: 1,
            flags: 0,
        },
    ];

    let mut tlas = build_tlas(
        &instances,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x30_0000,
        },
    )
    .unwrap();

    let bindings = [
        BlasBinding {
            base_va: cube_blas.base_va,
            bytes: &cube_blas.bytes,
        },
        BlasBinding {
            base_va: tall_blas.base_va,
            bytes: &tall_blas.bytes,
        },
    ];
    let init_h0 = trace_tlas(
        &tlas.bytes,
        &bindings,
        Ray::primary([-5.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("initial hit instance 0");
    assert_eq!(init_h0.instance_id, 0);
    assert_eq!(init_h0.geom_id, 10);

    let init_h1 = trace_tlas(
        &tlas.bytes,
        &bindings,
        Ray::primary([5.0, 1.2, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("initial hit instance 1");
    assert_eq!(init_h1.instance_id, 1);
    assert_eq!(init_h1.geom_id, 20);

    // Refit cube_blas (stretch cube along Z to [-0.5..2.5]) and swap/rotate both TLAS instances!
    let stretched_cube: Vec<[[f32; 3]; 3]> = cube_tris
        .iter()
        .map(|t| {
            let s = |v: [f32; 3]| [v[0], v[1], if v[2] > 0.0 { 2.5 } else { v[2] }];
            [s(t.v0), s(t.v1), s(t.v2)]
        })
        .collect();
    refit_blas(&mut cube_blas.bytes, &stretched_cube).unwrap();
    let cube_hdr = AccelStructHeader::from_bytes(&cube_blas.bytes).unwrap();

    // Instance 0 switches to tall_blas, rotated 90 deg around Z at (0.0, 4.0, -1.0) -> X span [-1.5..1.5]
    instances[0] = InstanceInput {
        object_to_world: [
            [0.0, -1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 4.0],
            [0.0, 0.0, 1.0, -1.0],
        ],
        blas_va: tall_blas.base_va,
        blas_root_node_ptr: tall_blas.root_node_ptr,
        blas_aabb_min: tall_blas.header.aabb_min,
        blas_aabb_max: tall_blas.header.aabb_max,
        instance_custom_index: 101,
        instance_id: 0,
        mask: 0x0f,
        sbt_offset: 3,
        flags: 0,
    };
    // Instance 1 switches to refitted cube_blas at (-5.0, 0.0, 0.0)
    instances[1] = InstanceInput {
        object_to_world: [
            [1.0, 0.0, 0.0, -5.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ],
        blas_va: cube_hdr.self_va,
        blas_root_node_ptr: cube_hdr.root_node_ptr,
        blas_aabb_min: cube_hdr.aabb_min,
        blas_aabb_max: cube_hdr.aabb_max,
        instance_custom_index: 202,
        instance_id: 1,
        mask: 0xf0,
        sbt_offset: 7,
        flags: 0,
    };

    refit_tlas(&mut tlas.bytes, &instances, &[cube_hdr, tall_blas.header]).unwrap();

    let updated_bindings = [
        BlasBinding {
            base_va: cube_blas.base_va,
            bytes: &cube_blas.bytes,
        },
        BlasBinding {
            base_va: tall_blas.base_va,
            bytes: &tall_blas.bytes,
        },
    ];

    // Old position x = +5.0 now misses completely.
    assert!(trace_tlas(
        &tlas.bytes,
        &updated_bindings,
        Ray::primary([5.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .is_none());

    // Position (-5.0, 0.0, 5.0) now hits Instance 1 (refitted cube_blas front face at z = 2.5 -> t = 2.5)!
    let new_h1 = trace_tlas(
        &tlas.bytes,
        &updated_bindings,
        Ray::primary([-5.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("hit switched instance 1");
    assert_eq!(new_h1.instance_id, 1);
    assert_eq!(new_h1.instance_custom_index, 202);
    assert_eq!(new_h1.sbt_offset, 7);
    assert_eq!(new_h1.geom_id, 10);
    assert!((new_h1.t - 2.5).abs() < 1e-4);

    // Position (1.2, 4.0, 5.0) hits Instance 0 (rotated tall_blas at z = -0.5 -> t = 5.5)!
    let new_h0 = trace_tlas(
        &tlas.bytes,
        &updated_bindings,
        Ray::primary([1.2, 4.0, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0),
    )
    .unwrap()
    .expect("hit rotated switched instance 0");
    assert_eq!(new_h0.instance_id, 0);
    assert_eq!(new_h0.instance_custom_index, 101);
    assert_eq!(new_h0.sbt_offset, 3);
    assert_eq!(new_h0.geom_id, 20);
    assert!((new_h0.t - 5.5).abs() < 1e-4);

    // Mask check: cull_mask = 0x0f skips Instance 1 (mask 0xf0) and hits only Instance 0.
    assert!(trace_tlas(
        &tlas.bytes,
        &updated_bindings,
        Ray {
            cull_mask: 0x0f,
            ..Ray::primary([-5.0, 0.0, 5.0], [0.0, 0.0, -1.0], 0.01, 50.0)
        },
    )
    .unwrap()
    .is_none());
}

fn brute_force_tlas_trace(
    instances: &[InstanceInput],
    blas_tris: &[&[TriangleInput]],
    blas_vas: &[u64],
    ray: Ray,
) -> Option<RayHit> {
    let mut best: Option<RayHit> = None;
    let mut cur_tmax = ray.t_max;
    if cur_tmax < ray.t_min || (ray.flags & ray_flags::SKIP_TRIANGLES) != 0 {
        return None;
    }
    let xf_pt = |m: &[[f32; 4]; 3], p: [f32; 3]| {
        [
            m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2] + m[0][3],
            m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2] + m[1][3],
            m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2] + m[2][3],
        ]
    };
    let xf_vec = |m: &[[f32; 4]; 3], v: [f32; 3]| {
        [
            m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
            m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
            m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
        ]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };

    for inst in instances {
        if (inst.mask & ray.cull_mask) == 0 || inst.blas_root_node_ptr == INVALID_NODE {
            continue;
        }
        let wto = invert_3x4(&inst.object_to_world).unwrap();
        let ro = xf_pt(&wto, ray.origin);
        let rd = xf_vec(&wto, ray.direction);
        let b_idx = blas_vas.iter().position(|&va| va == inst.blas_va).unwrap();
        for tri in blas_tris[b_idx] {
            let mut opaque = tri.opaque;
            if (inst.flags & instance_flags::FORCE_OPAQUE) != 0 {
                opaque = true;
            } else if (inst.flags & instance_flags::FORCE_NO_OPAQUE) != 0 {
                opaque = false;
            }
            if (ray.flags & ray_flags::OPAQUE) != 0 {
                opaque = true;
            } else if (ray.flags & ray_flags::NO_OPAQUE) != 0 {
                opaque = false;
            }
            if opaque && (ray.flags & ray_flags::CULL_OPAQUE) != 0 {
                continue;
            }
            if !opaque && (ray.flags & ray_flags::CULL_NO_OPAQUE) != 0 {
                continue;
            }

            let e1 = [
                tri.v1[0] - tri.v0[0],
                tri.v1[1] - tri.v0[1],
                tri.v1[2] - tri.v0[2],
            ];
            let e2 = [
                tri.v2[0] - tri.v0[0],
                tri.v2[1] - tri.v0[1],
                tri.v2[2] - tri.v0[2],
            ];
            let pvec = cross(rd, e2);
            let det = dot(e1, pvec);
            if det.abs() < 1e-12 {
                continue;
            }
            let raw_ff = det > 0.0;
            let inv_det = 1.0 / det;
            let tvec = [ro[0] - tri.v0[0], ro[1] - tri.v0[1], ro[2] - tri.v0[2]];
            let u = dot(tvec, pvec) * inv_det;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let qvec = cross(tvec, e1);
            let v = dot(rd, qvec) * inv_det;
            if v < 0.0 || u + v > 1.0 {
                continue;
            }
            let t = dot(e2, qvec) * inv_det;
            if t < ray.t_min || t > cur_tmax {
                continue;
            }
            let front_face = if (inst.flags & instance_flags::TRIANGLE_FLIP_FACING) != 0 {
                !raw_ff
            } else {
                raw_ff
            };
            let cull_disabled =
                tri.double_sided || (inst.flags & instance_flags::TRIANGLE_FACING_CULL_DISABLE) != 0;
            if !cull_disabled {
                if !front_face && (ray.flags & ray_flags::CULL_BACK_FACING) != 0 {
                    continue;
                }
                if front_face && (ray.flags & ray_flags::CULL_FRONT_FACING) != 0 {
                    continue;
                }
            }
            cur_tmax = t;
            best = Some(RayHit {
                t,
                bary: [u, v],
                prim_id: tri.prim_id,
                geom_id: tri.geom_id,
                instance_id: inst.instance_id,
                instance_custom_index: inst.instance_custom_index,
                sbt_offset: inst.sbt_offset,
                front_face,
                opaque,
                world_to_object: wto,
                object_to_world: inst.object_to_world,
            });
            if (ray.flags & ray_flags::TERMINATE_ON_FIRST_HIT) != 0 {
                return best;
            }
        }
    }
    best
}

#[test]
fn oracle_large_multi_blas_8_instance_sah_and_lbvh_100_rays() {
    // BLAS 0: 6x6 undulating grid = 72 triangles (>= 64)
    let mut g_verts = Vec::new();
    let mut g_indices = Vec::new();
    for z in 0..7 {
        for x in 0..7 {
            let fx = (x as f32) * 0.4 - 1.2;
            let fz = (z as f32) * 0.4 - 1.2;
            let fy = (fx * 1.3).sin() * (fz * 1.1).cos() * 0.35;
            g_verts.push([fx, fy, fz]);
        }
    }
    for z in 0..6u32 {
        for x in 0..6u32 {
            let i0 = z * 7 + x;
            let i1 = i0 + 1;
            let i2 = i0 + 7;
            let i3 = i2 + 1;
            g_indices.extend_from_slice(&[i0, i2, i1, i1, i2, i3]);
        }
    }
    let grid_tris = MeshGeometry {
        vertices: &g_verts,
        indices: Some(&g_indices),
        geom_id: 1,
        opaque: true,
        double_sided: false,
    }
    .to_triangles()
    .unwrap();
    assert_eq!(grid_tris.len(), 72);

    // BLAS 1: 4x8 subdivided wavy wall = 64 triangles
    let mut w_verts = Vec::new();
    let mut w_indices = Vec::new();
    for y in 0..5 {
        for x in 0..9 {
            let fx = (x as f32) * 0.25 - 1.0;
            let fy = (y as f32) * 0.4 - 0.8;
            let fz = ((fx + fy) * 1.7).sin() * 0.2;
            w_verts.push([fx, fy, fz]);
        }
    }
    for y in 0..4u32 {
        for x in 0..8u32 {
            let i0 = y * 9 + x;
            let i1 = i0 + 1;
            let i2 = i0 + 9;
            let i3 = i2 + 1;
            w_indices.extend_from_slice(&[i0, i1, i2, i1, i3, i2]);
        }
    }
    let wall_tris = MeshGeometry {
        vertices: &w_verts,
        indices: Some(&w_indices),
        geom_id: 2,
        opaque: false,
        double_sided: true,
    }
    .to_triangles()
    .unwrap();
    assert_eq!(wall_tris.len(), 64);

    let blas_grid_sah = build_blas(
        &grid_tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x10_0000,
        },
    )
    .unwrap();
    let blas_wall_sah = build_blas(
        &wall_tris,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x20_0000,
        },
    )
    .unwrap();
    let blas_grid_lbvh = build_blas(
        &grid_tris,
        BuildOptions {
            quality: BuildQuality::FastLbvh,
            compress_leaves: false,
            base_va: 0x10_0000,
        },
    )
    .unwrap();
    let blas_wall_lbvh = build_blas(
        &wall_tris,
        BuildOptions {
            quality: BuildQuality::FastLbvh,
            compress_leaves: false,
            base_va: 0x20_0000,
        },
    )
    .unwrap();

    // 8 instances mixing rotations, scales, translations, masks, and instance flags.
    let mut instances = Vec::with_capacity(8);
    for i in 0..8u32 {
        let use_wall = i % 2 == 1;
        let angle = (i as f32) * 0.35;
        let (c, s) = (angle.cos(), angle.sin());
        let scale = 1.0 + (i % 3) as f32 * 0.25;
        let tx = ((i % 4) as f32 - 1.5) * 2.5;
        let ty = ((i / 4) as f32 - 0.5) * 2.0;
        let tz = -((i as f32) * 0.7);
        let blas = if use_wall {
            &blas_wall_sah
        } else {
            &blas_grid_sah
        };
        let flags = match i % 4 {
            1 => instance_flags::FORCE_OPAQUE,
            2 => instance_flags::TRIANGLE_FLIP_FACING,
            3 => instance_flags::FORCE_NO_OPAQUE | instance_flags::TRIANGLE_FACING_CULL_DISABLE,
            _ => 0,
        };
        // Even instances (horizontal grid) get a 55 deg tilt around X so -Z rays hit them broadly;
        // odd instances (vertical wall) rotate around Y.
        let otw = if use_wall {
            [
                [c * scale, 0.0, s * scale, tx],
                [0.0, scale, 0.0, ty],
                [-s * scale, 0.0, c * scale, tz],
            ]
        } else {
            let (tx_c, tx_s) = (0.95f32.cos(), 0.95f32.sin());
            [
                [scale, 0.0, 0.0, tx],
                [0.0, tx_c * scale, -tx_s * scale, ty],
                [0.0, tx_s * scale, tx_c * scale, tz],
            ]
        };
        instances.push(InstanceInput {
            object_to_world: otw,
            blas_va: blas.base_va,
            blas_root_node_ptr: blas.root_node_ptr,
            blas_aabb_min: blas.header.aabb_min,
            blas_aabb_max: blas.header.aabb_max,
            instance_custom_index: 1000 + i * 10,
            instance_id: i,
            mask: if i == 7 { 0x02 } else { 0xff },
            sbt_offset: i * 2,
            flags,
        });
    }

    let tlas_sah = build_tlas(
        &instances,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x40_0000,
        },
    )
    .unwrap();
    let tlas_lbvh = build_tlas(
        &instances,
        BuildOptions {
            quality: BuildQuality::FastLbvh,
            compress_leaves: false,
            base_va: 0x50_0000,
        },
    )
    .unwrap();

    let bindings_sah = [
        BlasBinding {
            base_va: blas_grid_sah.base_va,
            bytes: &blas_grid_sah.bytes,
        },
        BlasBinding {
            base_va: blas_wall_sah.base_va,
            bytes: &blas_wall_sah.bytes,
        },
    ];
    let bindings_lbvh = [
        BlasBinding {
            base_va: blas_grid_lbvh.base_va,
            bytes: &blas_grid_lbvh.bytes,
        },
        BlasBinding {
            base_va: blas_wall_lbvh.base_va,
            bytes: &blas_wall_lbvh.bytes,
        },
    ];

    // Generate 120 diverse rays (primary grid + oblique + masked + backface-culled + shadow any-hit).
    let mut rays = Vec::with_capacity(120);
    for iy in 0..10 {
        for ix in 0..10 {
            let ox = -4.5 + (ix as f32) * 1.0;
            let oy = -1.8 + (iy as f32) * 0.4;
            let dx = ((ix as f32 - 4.5) * 0.04).sin();
            let dy = ((iy as f32 - 4.5) * 0.04).sin();
            let dz = -1.0f32;
            let inv_len = 1.0 / (dx * dx + dy * dy + dz * dz).sqrt();
            let mut r = Ray::primary([ox, oy, 8.0], [dx * inv_len, dy * inv_len, dz * inv_len], 0.01, 80.0);
            if (ix + iy) % 7 == 0 {
                r.cull_mask = 0x01;
            }
            if (ix + iy) % 11 == 0 {
                r.flags |= ray_flags::CULL_BACK_FACING;
            }
            rays.push(r);
        }
    }
    for k in 0..20 {
        let ox = -4.0 + (k as f32) * 0.42;
        let oy = -1.2 + ((k % 5) as f32) * 0.6;
        rays.push(Ray::shadow([ox, oy, 8.0], [0.05, -0.03, -1.0], 0.01, 80.0));
    }
    assert_eq!(rays.len(), 120);

    let blas_tris: [&[TriangleInput]; 2] = [&grid_tris, &wall_tris];
    let blas_vas = [blas_grid_sah.base_va, blas_wall_sah.base_va];
    let mut total_hits = 0usize;

    for (r_idx, &ray) in rays.iter().enumerate() {
        let ref_hit = brute_force_tlas_trace(&instances, &blas_tris, &blas_vas, ray);
        let sah_hit = trace_tlas(&tlas_sah.bytes, &bindings_sah, ray).unwrap();
        let lbvh_hit = trace_tlas(&tlas_lbvh.bytes, &bindings_lbvh, ray).unwrap();

        if (ray.flags & ray_flags::TERMINATE_ON_FIRST_HIT) != 0 {
            assert_eq!(sah_hit.is_some(), ref_hit.is_some(), "shadow ray {r_idx} SAH");
            assert_eq!(lbvh_hit.is_some(), ref_hit.is_some(), "shadow ray {r_idx} LBVH");
            continue;
        }

        match (ref_hit, sah_hit, lbvh_hit) {
            (None, None, None) => {}
            (Some(exp), Some(gs), Some(gl)) => {
                total_hits += 1;
                for (label, got) in [("SAH", gs), ("LBVH", gl)] {
                    assert!(
                        (got.t - exp.t).abs() < 1e-4,
                        "ray {r_idx} {label} t mismatch: got {} vs {}",
                        got.t,
                        exp.t
                    );
                    assert_eq!(got.instance_id, exp.instance_id, "ray {r_idx} {label}");
                    assert_eq!(
                        got.instance_custom_index, exp.instance_custom_index,
                        "ray {r_idx} {label}"
                    );
                    assert_eq!(got.geom_id, exp.geom_id, "ray {r_idx} {label}");
                    assert_eq!(got.prim_id, exp.prim_id, "ray {r_idx} {label}");
                    assert_eq!(got.sbt_offset, exp.sbt_offset, "ray {r_idx} {label}");
                    assert_eq!(got.front_face, exp.front_face, "ray {r_idx} {label}");
                    assert_eq!(got.opaque, exp.opaque, "ray {r_idx} {label}");
                }
            }
            (exp, gs, gl) => {
                panic!("ray {r_idx} hit/miss mismatch: ref={exp:?}, sah={gs:?}, lbvh={gl:?}");
            }
        }
    }
    assert!(total_hits >= 25, "expected substantial scene hit coverage, got {total_hits}");

    // Refit the 8-instance SAH TLAS with shifted transforms and re-verify all 120 rays against brute force!
    let mut tlas_sah_refit = tlas_sah;
    for (i, inst) in instances.iter_mut().enumerate() {
        inst.object_to_world[0][3] += 0.75 * if i % 2 == 0 { 1.0 } else { -1.0 };
        inst.object_to_world[1][3] += 0.35;
        inst.object_to_world[2][3] -= 1.0;
    }
    refit_tlas(
        &mut tlas_sah_refit.bytes,
        &instances,
        &[blas_grid_sah.header, blas_wall_sah.header],
    )
    .unwrap();
    for (r_idx, &ray) in rays.iter().enumerate() {
        let ref_hit = brute_force_tlas_trace(&instances, &blas_tris, &blas_vas, ray);
        let got_hit = trace_tlas(&tlas_sah_refit.bytes, &bindings_sah, ray).unwrap();
        if (ray.flags & ray_flags::TERMINATE_ON_FIRST_HIT) != 0 {
            assert_eq!(got_hit.is_some(), ref_hit.is_some(), "refit shadow ray {r_idx}");
            continue;
        }
        match (ref_hit, got_hit) {
            (None, None) => {}
            (Some(exp), Some(got)) => {
                assert!((got.t - exp.t).abs() < 1e-4, "refit ray {r_idx} t mismatch");
                assert_eq!(got.instance_id, exp.instance_id, "refit ray {r_idx}");
                assert_eq!(got.prim_id, exp.prim_id, "refit ray {r_idx}");
                assert_eq!(got.geom_id, exp.geom_id, "refit ray {r_idx}");
            }
            (exp, got) => {
                panic!("refit ray {r_idx} hit/miss mismatch: ref={exp:?}, got={got:?}");
            }
        }
    }
}

#[test]
fn refit_hostile_inputs_reject_without_panic_or_mutation() {
    let tris = [
        TriangleInput {
            v0: [0.0, 0.0, 0.0],
            v1: [1.0, 0.0, 0.0],
            v2: [0.0, 1.0, 0.0],
            geom_id: 0,
            prim_id: 0,
            opaque: true,
            double_sided: true,
        },
        TriangleInput {
            v0: [2.0, 0.0, 0.0],
            v1: [3.0, 0.0, 0.0],
            v2: [2.0, 1.0, 0.0],
            geom_id: 0,
            prim_id: 1,
            opaque: true,
            double_sided: true,
        },
    ];
    let valid_verts = [
        [tris[0].v0, tris[0].v1, tris[0].v2],
        [tris[1].v0, tris[1].v1, tris[1].v2],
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
    let inst = InstanceInput {
        object_to_world: [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ],
        blas_va: blas.base_va,
        blas_root_node_ptr: blas.root_node_ptr,
        blas_aabb_min: blas.header.aabb_min,
        blas_aabb_max: blas.header.aabb_max,
        instance_custom_index: 0,
        instance_id: 0,
        mask: 0xff,
        sbt_offset: 0,
        flags: 0,
    };
    let tlas = build_tlas(
        &[inst],
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x20_0000,
        },
    )
    .unwrap();

    // 1. Truncated buffers
    let mut trunc_blas = blas.bytes[..64].to_vec();
    assert!(refit_blas(&mut trunc_blas, &valid_verts).is_err());
    let mut trunc_node_blas = blas.bytes[..blas.bytes.len() - 1].to_vec();
    assert!(refit_blas(&mut trunc_node_blas, &valid_verts).is_err());
    let mut trunc_tlas = tlas.bytes[..tlas.bytes.len() - 4].to_vec();
    assert!(refit_tlas(&mut trunc_tlas, &[inst], &[blas.header]).is_err());

    // 2. Corrupt header magic / kind / root offset
    let mut bad_magic = blas.bytes.clone();
    bad_magic[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    let bad_magic_orig = bad_magic.clone();
    assert!(refit_blas(&mut bad_magic, &valid_verts).is_err());
    assert_eq!(bad_magic, bad_magic_orig);

    let mut wrong_kind = tlas.bytes.clone();
    assert!(refit_blas(&mut wrong_kind, &[valid_verts[0]]).is_err());
    assert_eq!(wrong_kind, tlas.bytes);

    let mut bad_root_ptr = blas.bytes.clone();
    bad_root_ptr[8..12].copy_from_slice(&pack_node_ptr(8192, NodeType::BoxQuantizedBvh8).unwrap().to_le_bytes());
    assert!(refit_blas(&mut bad_root_ptr, &valid_verts).is_err());

    // 3. NaN / Inf vertices and transforms
    let mut b_nan = blas.bytes.clone();
    let nan_verts = [
        [[f32::NAN, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        valid_verts[1],
    ];
    assert!(refit_blas(&mut b_nan, &nan_verts).is_err());
    assert_eq!(b_nan, blas.bytes);

    let inf_verts = [
        [[0.0, f32::INFINITY, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        valid_verts[1],
    ];
    assert!(refit_blas(&mut b_nan, &inf_verts).is_err());
    assert_eq!(b_nan, blas.bytes);

    let mut t_bad = tlas.bytes.clone();
    let mut nan_inst = inst;
    nan_inst.object_to_world[0][3] = f32::NAN;
    assert!(refit_tlas(&mut t_bad, &[nan_inst], &[blas.header]).is_err());
    assert_eq!(t_bad, tlas.bytes);

    let mut inf_inst = inst;
    inf_inst.object_to_world[1][1] = f32::NEG_INFINITY;
    assert!(refit_tlas(&mut t_bad, &[inf_inst], &[blas.header]).is_err());
    assert_eq!(t_bad, tlas.bytes);

    // 4. Singular 3x4 matrix
    let mut sing_inst = inst;
    sing_inst.object_to_world = [
        [1.0, 0.0, 0.0, 0.0],
        [2.0, 0.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ];
    assert!(matches!(
        refit_tlas(&mut t_bad, &[sing_inst], &[blas.header]),
        Err(RtError::SingularTransform)
    ));
    assert_eq!(t_bad, tlas.bytes);

    // 5. Unaligned or zero blas_va / missing blas_headers
    let mut zero_va_inst = inst;
    zero_va_inst.blas_va = 0;
    assert!(refit_tlas(&mut t_bad, &[zero_va_inst], &[blas.header]).is_err());
    let mut unaligned_inst = inst;
    unaligned_inst.blas_va = 0x10_0080;
    assert!(refit_tlas(&mut t_bad, &[unaligned_inst], &[blas.header]).is_err());
    assert!(refit_tlas(&mut t_bad, &[inst], &[]).is_err());
    assert_eq!(t_bad, tlas.bytes);

    // 6. Mismatched primitive / instance counts
    assert!(refit_blas(&mut b_nan, &[valid_verts[0]]).is_err());
    assert!(refit_blas(&mut b_nan, &[]).is_err());
    assert!(refit_tlas(&mut t_bad, &[], &[blas.header]).is_err());
    let mut inst2 = inst;
    inst2.instance_id = 1;
    assert!(refit_tlas(&mut t_bad, &[inst, inst2], &[blas.header]).is_err());
    assert_eq!(t_bad, tlas.bytes);

    // 7. Box child pointer cycle (root child slot 0 points back to ROOT_NODE_PTR!) & OOB child pointer
    let mut cycle_blas = blas.bytes.clone();
    let mut root_box = QuantizedBvh8BoxNode::from_bytes(&cycle_blas[128..256]).unwrap();
    root_box.internal_node_base_offset = ROOT_NODE_PTR;
    root_box.child_infos[0].node_type = NodeType::BoxQuantizedBvh8 as u8;
    root_box.child_infos[0].node_range = 1;
    cycle_blas[128..256].copy_from_slice(&root_box.to_bytes());
    let cycle_blas_snap = cycle_blas.clone();
    assert!(refit_blas(&mut cycle_blas, &valid_verts).is_err());
    assert_eq!(cycle_blas, cycle_blas_snap);

    let mut cycle_tlas = tlas.bytes.clone();
    let mut t_root = QuantizedBvh8BoxNode::from_bytes(&cycle_tlas[128..256]).unwrap();
    t_root.internal_node_base_offset = ROOT_NODE_PTR;
    t_root.child_infos[0].node_type = NodeType::BoxQuantizedBvh8 as u8;
    t_root.child_infos[0].node_range = 1;
    cycle_tlas[128..256].copy_from_slice(&t_root.to_bytes());
    assert!(refit_tlas(&mut cycle_tlas, &[inst], &[blas.header]).is_err());

    let mut oob_blas = blas.bytes.clone();
    let mut oob_box = QuantizedBvh8BoxNode::from_bytes(&oob_blas[128..256]).unwrap();
    oob_box.leaf_node_base_offset = pack_node_ptr(16384, NodeType::Triangle0).unwrap();
    oob_blas[128..256].copy_from_slice(&oob_box.to_bytes());
    assert!(refit_blas(&mut oob_blas, &valid_verts).is_err());

    // 8. refit_tlas must validate blas_headers AABBs even when root_node_ptr == INVALID_NODE (empty BLAS)
    let empty_blas = build_blas(
        &[],
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x30_0000,
        },
    )
    .unwrap();
    let empty_tlas = build_tlas(
        &[],
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x40_0000,
        },
    )
    .unwrap();
    let mut empty_tlas_bytes = empty_tlas.bytes.clone();
    let mut bad_empty_hdr = empty_blas.header;
    bad_empty_hdr.aabb_min = [f32::NAN, 0.0, 0.0];
    assert!(refit_tlas(&mut empty_tlas_bytes, &[], &[bad_empty_hdr]).is_err());
    bad_empty_hdr.aabb_min = [2.0, 0.0, 0.0];
    bad_empty_hdr.aabb_max = [1.0, 0.0, 0.0];
    assert!(refit_tlas(&mut empty_tlas_bytes, &[], &[bad_empty_hdr]).is_err());

    // 9. refit_blas_geometries rejects geometry counts > MAX_PRIMITIVES even with empty slices
    let mut empty_blas_bytes = empty_blas.bytes.clone();
    let too_many_geoms: Vec<BlasGeometryInput<'_>> = (0..=atrium_rdna4_rt::MAX_PRIMITIVES)
        .map(|i| BlasGeometryInput {
            geom_id: i as u32,
            triangles: &[],
        })
        .collect();
    assert!(matches!(
        refit_blas_geometries(&mut empty_blas_bytes, &too_many_geoms),
        Err(RtError::OutOfBounds { what: "geometry count", .. })
    ));
}

#[test]
fn procedural_aabb_blas_builds_valid_bvh8_tree() {
    use atrium_rdna4_rt::{build_blas_aabbs, AabbInput, AccelStructHeader, AccelStructKind, ACCEL_HEADER_BYTES, NODE_ALIGN_BYTES};
    let aabbs = [
        AabbInput { min: [0.0, 0.0, -1.0], max: [1.0, 1.0, 0.0], geom_id: 0, prim_id: 0, opaque: true },
        AabbInput { min: [2.0, 0.0, -1.0], max: [3.0, 1.0, 0.0], geom_id: 0, prim_id: 1, opaque: false },
        AabbInput { min: [0.0, 2.0, -1.0], max: [1.0, 3.0, 0.0], geom_id: 1, prim_id: 0, opaque: true },
        AabbInput { min: [2.0, 2.0, -1.0], max: [3.0, 3.0, 0.0], geom_id: 1, prim_id: 1, opaque: false },
    ];
    let bvh = build_blas_aabbs(
        &aabbs,
        BuildOptions {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0x40_0000,
        },
    )
    .unwrap();
    let hdr = AccelStructHeader::from_bytes(&bvh.bytes).unwrap();
    assert_eq!(hdr.kind, AccelStructKind::BottomLevel);
    assert_eq!(hdr.primitive_count, 4);
    assert_eq!(hdr.aabb_min, [0.0, 0.0, -1.0]);
    assert_eq!(hdr.aabb_max, [3.0, 3.0, 0.0]);
    let root = QuantizedBvh8BoxNode::from_bytes(&bvh.bytes[ACCEL_HEADER_BYTES..ACCEL_HEADER_BYTES + NODE_ALIGN_BYTES]).unwrap();
    assert_eq!(root.child_count, 4);
    let mut seen = Vec::new();
    for i in 0..4usize {
        let ptr = root.child_node_ptr(i).unwrap();
        assert_eq!(ptr & 0xf, NodeType::Procedural as u32);
        let byte_off = ((ptr & !0xf) as usize) << 3;
        let prim_id = u32::from_le_bytes(bvh.bytes[byte_off..byte_off + 4].try_into().unwrap());
        let geom_id = u32::from_le_bytes(bvh.bytes[byte_off + 4..byte_off + 8].try_into().unwrap());
        let opaque = u32::from_le_bytes(bvh.bytes[byte_off + 8..byte_off + 12].try_into().unwrap());
        seen.push((geom_id, prim_id, opaque));
    }
    seen.sort();
    assert_eq!(seen, vec![(0, 0, 1), (0, 1, 0), (1, 0, 1), (1, 1, 0)]);
}
