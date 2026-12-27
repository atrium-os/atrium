//! textureSize / textureQueryLevels read BASE_LEVEL, LAST_LEVEL and DEPTH
//! out of the image descriptor (`isel::rsrc_fields`). Their positions are
//! checked here against the descriptors the ICD writes, for GFX12 and for
//! gfx1036, whose layout differs; and a gfx1036 shader that queries a size
//! carries gfx1036's selectors, not GFX12's.

use atrium_rdna4_cmd::descriptors::{
    build_image_descriptor, build_image_descriptor_gfx10, ImageDescParams, ImageFormat, ImageViewType,
};
use atrium_rdna4_compiler::isel::rsrc_fields;
use atrium_rdna4_compiler::{Options, Target};

fn bfe(d: &[u32; 8], (word, sel): (u8, u32)) -> u32 {
    let (off, width) = (sel & 0x1f, sel >> 16);
    (d[word as usize] >> off) & ((1u32 << width) - 1)
}

fn params(base: u32, last: u32, mips: u32, layers: u32, view: ImageViewType) -> ImageDescParams {
    ImageDescParams {
        va: 0x10_0000,
        width: 1000,
        height: 600,
        format: ImageFormat::Rgba8Unorm,
        view_type: view,
        base_level: base,
        last_level: last,
        mip_levels: mips,
        array_layers: layers,
        ..Default::default()
    }
}

#[test]
fn query_fields_match_the_descriptors_written_for_each_target() {
    let cases = [
        (0, 0, 1, 1, ImageViewType::Tex2D),
        (0, 9, 10, 1, ImageViewType::Tex2D),
        (2, 7, 10, 1, ImageViewType::Tex2D),
        (3, 3, 10, 1, ImageViewType::Tex2D),
        (1, 4, 5, 12, ImageViewType::Tex2DArray),
        (0, 5, 6, 6, ImageViewType::Cube),
    ];
    for (gfx10, name) in [(false, "GFX12"), (true, "gfx1036")] {
        let f = rsrc_fields(gfx10);
        for &(base, last, mips, layers, view) in &cases {
            let p = params(base, last, mips, layers, view);
            let d = if gfx10 { build_image_descriptor_gfx10(&p) } else { build_image_descriptor(&p) }
                .unwrap_or_else(|e| panic!("{name} {base}..{last}: {e}"));
            assert_eq!(bfe(&d, f.base_level), base, "{name} BASE_LEVEL, levels {base}..{last} of {mips}");
            assert_eq!(bfe(&d, f.last_level), last, "{name} LAST_LEVEL, levels {base}..{last} of {mips}");
            // Width and height share one layout on both.
            let w = ((d[1] >> 30) | (d[2] & 0x3fff) << 2) + 1;
            let h = ((d[2] >> 14) & 0xffff) + 1;
            assert_eq!((w, h), (1000, 600), "{name} WIDTH, HEIGHT");
            if view != ImageViewType::Tex2D {
                assert_eq!(bfe(&d, f.depth_m1) + 1, layers, "{name} DEPTH, {layers} layers");
            }
        }
    }
}

/// The selectors differ, so a field read with the other target's would be
/// caught by the test above; and the gfx1036 base level is not the data
/// format's bits, the bug this guards.
#[test]
fn gfx1036_base_level_is_not_read_from_the_format_bits() {
    let p = params(0, 0, 1, 1, ImageViewType::Tex2D);
    let d = build_image_descriptor_gfx10(&p).unwrap();
    assert_ne!(bfe(&d, rsrc_fields(false).base_level), 0, "the GFX12 position holds format bits on gfx1036");
    assert_eq!(bfe(&d, rsrc_fields(true).base_level), 0);
}

#[test]
fn a_gfx1036_size_query_uses_gfx1036_selectors() {
    use atrium_gir::*;
    let mut f = Function {
        name: "qsize10".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 0)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = f.new_value(Ty::I32);
    let c2 = f.new_value(Ty::I32);
    let sz = f.new_value(Ty::V(Scalar::I32, 2));
    let lv = f.new_value(Ty::I32);
    let x = f.new_value(Ty::I32);
    let sum = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c2), op: Op::Const(2) }),
        Node::Inst(Inst { result: Some(sz), op: Op::ImageQuerySize { image: (0, 1), lod: Some(c2) } }),
        Node::Inst(Inst { result: Some(lv), op: Op::ImageQueryLevels { image: (0, 1) } }),
        Node::Inst(Inst { result: Some(x), op: Op::Extract(sz, 0) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::IAdd, x, lv) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c0, sum) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let words = |t| atrium_rdna4_compiler::compile_with(&f, &Options { target: t, ..Default::default() }).unwrap().code;
    let (g10, g12) = (words(Target::Gfx1036), words(Target::Gfx12));
    let has = |c: &[u32], v: u32| c.contains(&v);
    let f10 = rsrc_fields(true);
    assert!(has(&g10, f10.base_level.1) && has(&g10, f10.last_level.1), "gfx1036 selectors missing");
    assert!(!has(&g10, rsrc_fields(false).base_level.1), "gfx1036 code reads GFX12's BASE_LEVEL");
    assert!(has(&g12, rsrc_fields(false).base_level.1), "GFX12 code lost its BASE_LEVEL selector");
}
