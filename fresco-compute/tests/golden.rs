//! fresco-compute against `fresco_vulkan::HeadlessRenderer`, the renderer it
//! replaces, on whatever Vulkan ICD the loader finds (lavapipe in CI:
//! VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json). Needs the
//! bundles built (bundles/*/build.sh). Skips when either is missing.
//!
//! The two can't agree bit for bit: the Vulkan path blends each draw in an
//! 8-bit sRGB attachment (quantising between draws), takes fwidth() from
//! 2x2 quad differences and filters textures in fixed point. So the test
//! bounds the difference instead.

use std::path::Path as FsPath;

use ash::vk;
use fresco_compute as fc;
use fresco_compute::*;
use fresco_vulkan as fv;

#[path = "kernels.rs"]
#[allow(dead_code)]
mod kernels;

struct StagedBundles {
    _tmp: Option<tempfile::TempDir>,
    dirs: Vec<std::path::PathBuf>,
}

fn build_pipe_glyph_run_vert_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::DrawParameters);
    b.capability(Capability::Shader);
    b.extension("SPV_KHR_storage_buffer_storage_class");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let bool_t = b.type_bool();

    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_t);
    let inst_rec = b.type_struct([v4f, v4f, v4f]);
    b.member_decorate(inst_rec, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(inst_rec, 1, Decoration::Offset, [Operand::LiteralBit32(16)]);
    b.member_decorate(inst_rec, 2, Decoration::Offset, [Operand::LiteralBit32(32)]);
    let ptr_ssbo_rec = b.type_pointer(None, StorageClass::StorageBuffer, inst_rec);
    b.decorate(ptr_ssbo_rec, Decoration::ArrayStride, [Operand::LiteralBit32(48)]);
    let rt_rec = b.type_runtime_array(inst_rec);
    b.decorate(rt_rec, Decoration::ArrayStride, [Operand::LiteralBit32(48)]);
    let ssbo_st = b.type_struct([rt_rec]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo_st = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_v4 = b.type_pointer(None, StorageClass::StorageBuffer, v4f);

    let screen_st = b.type_struct([v2f]);
    b.decorate(screen_st, Decoration::Block, []);
    b.member_decorate(screen_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_uni_st = b.type_pointer(None, StorageClass::Uniform, screen_st);
    let ptr_uni_v2 = b.type_pointer(None, StorageClass::Uniform, v2f);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let ptr_out_v2 = b.type_pointer(None, StorageClass::Output, v2f);

    let c_i0 = b.constant_bit32(i32_t, 0);
    let c_u0 = b.constant_bit32(u32_t, 0);
    let c_u1 = b.constant_bit32(u32_t, 1);
    let c_u2 = b.constant_bit32(u32_t, 2);
    let c_f0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let c_f1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let c_f2 = b.constant_bit32(f32_t, 2.0f32.to_bits());
    let c_v2_1 = b.constant_composite(v2f, [c_f1, c_f1]);

    let gl_inst_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_inst_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::InstanceIndex)]);
    let gl_base_inst = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_inst, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseInstance)]);
    let gl_vert_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_vert_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let gl_base_vert = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_vert, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseVertex)]);

    let instances = b.variable(ptr_ssbo_st, None, StorageClass::StorageBuffer, None);
    b.decorate(instances, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(instances, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(instances, Decoration::NonWritable, []);

    let screen = b.variable(ptr_uni_st, None, StorageClass::Uniform, None);
    b.decorate(screen, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(screen, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let gl_pos = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(gl_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    let out_uv = b.variable(ptr_out_v2, None, StorageClass::Output, None);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let iid = b.load(i32_t, None, gl_inst_idx, None, []).unwrap();
    let biid = b.load(i32_t, None, gl_base_inst, None, []).unwrap();
    let irel = b.i_sub(i32_t, None, iid, biid).unwrap();
    let irel_u = b.bitcast(u32_t, None, irel).unwrap();
    let rec_ptr = b.access_chain(ptr_ssbo_rec, None, instances, [c_i0, irel_u]).unwrap();
    let p_dst = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u0]).unwrap();
    let p_src = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u1]).unwrap();
    let p_col = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u2]).unwrap();
    let dst_rect = b.load(v4f, None, p_dst, None, []).unwrap();
    let src_rect = b.load(v4f, None, p_src, None, []).unwrap();
    let col = b.load(v4f, None, p_col, None, []).unwrap();

    let vid = b.load(i32_t, None, gl_vert_idx, None, []).unwrap();
    let bvid = b.load(i32_t, None, gl_base_vert, None, []).unwrap();
    let vrel = b.i_sub(i32_t, None, vid, bvid).unwrap();
    let vrel_u = b.bitcast(u32_t, None, vrel).unwrap();
    let bit0 = b.bitwise_and(u32_t, None, vrel_u, c_u1).unwrap();
    let bit1 = b.bitwise_and(u32_t, None, vrel_u, c_u2).unwrap();
    let b0 = b.i_not_equal(bool_t, None, bit0, c_u0).unwrap();
    let b1 = b.i_not_equal(bool_t, None, bit1, c_u0).unwrap();
    let ux = b.select(f32_t, None, b0, c_f1, c_f0).unwrap();
    let uy = b.select(f32_t, None, b1, c_f1, c_f0).unwrap();
    let unit = b.composite_construct(v2f, None, [ux, uy]).unwrap();

    let dst_xy = b.vector_shuffle(v2f, None, dst_rect, dst_rect, [0, 1]).unwrap();
    let dst_wh = b.vector_shuffle(v2f, None, dst_rect, dst_rect, [2, 3]).unwrap();
    let off = b.f_mul(v2f, None, unit, dst_wh).unwrap();
    let pos = b.f_add(v2f, None, dst_xy, off).unwrap();

    let p_screen = b.access_chain(ptr_uni_v2, None, screen, [c_i0]).unwrap();
    let sz = b.load(v2f, None, p_screen, None, []).unwrap();
    let norm = b.f_div(v2f, None, pos, sz).unwrap();
    let scaled = b.vector_times_scalar(v2f, None, norm, c_f2).unwrap();
    let clip = b.f_sub(v2f, None, scaled, c_v2_1).unwrap();
    let cx = b.composite_extract(f32_t, None, clip, [0]).unwrap();
    let cy = b.composite_extract(f32_t, None, clip, [1]).unwrap();
    let out_pos = b.composite_construct(v4f, None, [cx, cy, c_f0, c_f1]).unwrap();

    let uv0 = b.vector_shuffle(v2f, None, src_rect, src_rect, [0, 1]).unwrap();
    let uv1 = b.vector_shuffle(v2f, None, src_rect, src_rect, [2, 3]).unwrap();
    let uv_span = b.f_sub(v2f, None, uv1, uv0).unwrap();
    let uv_off = b.f_mul(v2f, None, uv_span, unit).unwrap();
    let uv = b.f_add(v2f, None, uv0, uv_off).unwrap();

    b.store(gl_pos, out_pos, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Vertex,
        main_fn,
        "main",
        [instances, screen, gl_pos, out_uv, out_col, gl_vert_idx, gl_base_vert, gl_inst_idx, gl_base_inst],
    );
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn build_pipe_glyph_run_frag_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode, ExecutionModel, FunctionControl,
        ImageFormat, MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let ptr_in_v2 = b.type_pointer(None, StorageClass::Input, v2f);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_img_t = b.type_sampled_image(img_t);
    let ptr_uni_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_img_t);

    let in_uv = b.variable(ptr_in_v2, None, StorageClass::Input, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let in_col = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    let atlas = b.variable(ptr_uni_samp, None, StorageClass::UniformConstant, None);
    b.decorate(atlas, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(atlas, Decoration::Binding, [Operand::LiteralBit32(2)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    let samp = b.load(samp_img_t, None, atlas, None, []).unwrap();
    let sampled = b.image_sample_implicit_lod(v4f, None, samp, uv, None, []).unwrap();
    let cov = b.composite_extract(f32_t, None, sampled, [0]).unwrap();
    let r = b.composite_extract(f32_t, None, col, [0]).unwrap();
    let g = b.composite_extract(f32_t, None, col, [1]).unwrap();
    let bl = b.composite_extract(f32_t, None, col, [2]).unwrap();
    let a = b.composite_extract(f32_t, None, col, [3]).unwrap();
    let out_a = b.f_mul(f32_t, None, a, cov).unwrap();
    let fin = b.composite_construct(v4f, None, [r, g, bl, out_a]).unwrap();
    b.store(out_col, fin, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main_fn, "main", [atlas, out_col, in_uv, in_col]);
    b.execution_mode(main_fn, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn bundles() -> Option<StagedBundles> {
    let root = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../bundles");
    let core = root.join("atrium-core");
    let text = root.join("atrium-text");
    if !core.join("compute/op_rectangle.comp.spv").exists()
        || !text.join("compute/op_glyph_run.comp.spv").exists()
    {
        return None;
    }
    if text.join("pipelines/pipe_glyph_run.vert.spv").exists()
        && text.join("pipelines/pipe_glyph_run.frag.spv").exists()
    {
        return Some(StagedBundles { _tmp: None, dirs: vec![core, text] });
    }
    let tmp = tempfile::tempdir().ok()?;
    let staged_text = tmp.path().join("atrium-text");
    std::fs::create_dir_all(staged_text.join("compute")).ok()?;
    std::fs::create_dir_all(staged_text.join("pipelines")).ok()?;
    std::fs::copy(text.join("manifest.json"), staged_text.join("manifest.json")).ok()?;
    std::fs::copy(
        text.join("compute/op_glyph_run.comp.spv"),
        staged_text.join("compute/op_glyph_run.comp.spv"),
    )
    .ok()?;
    std::fs::write(
        staged_text.join("pipelines/pipe_glyph_run.vert.spv"),
        build_pipe_glyph_run_vert_spv(),
    )
    .ok()?;
    std::fs::write(
        staged_text.join("pipelines/pipe_glyph_run.frag.spv"),
        build_pipe_glyph_run_frag_spv(),
    )
    .ok()?;
    Some(StagedBundles { _tmp: Some(tmp), dirs: vec![core, staged_text] })
}

/// Render `scene` with the Vulkan renderer, BGRA8 words, and per-run queue progress.
fn vulkan(name: &str, scene: &fc::Scene, w: u32, h: u32) -> Option<Vec<u32>> {
    let b = bundles()?;
    let mut r = match fv::HeadlessRenderer::new(w, h) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("skip: no Vulkan ({e})");
            return None;
        }
    };
    for p in &b.dirs {
        r.load_bundle(p).expect("load_bundle");
    }
    let uploads = scene.textures.iter().enumerate().map(|(i, t)| fv::UploadRequest::Texture {
        slot_id: 100 + i as u32,
        bytes: t.data.clone(),
        width: t.width,
        height: t.height,
        format: match t.format {
            fc::TexFormat::Rgba8Srgb => vk::Format::R8G8B8A8_SRGB,
            fc::TexFormat::R8 => vk::Format::R8_UNORM,
        },
    }).collect();
    r.process_uploads(uploads, vec![]).expect("uploads");
    r.set_rect_nodes(scene.rects.iter().map(|n| fv::SceneNode {
        position: n.position, size: n.size, color: n.color, radius: n.radius, _pad: [0.0; 3],
    }).collect());
    r.set_path_nodes(scene.paths.iter().map(|n| fv::PathNode {
        model: n.model, extra: [n.angle, 0.0, 0.0, 0.0], color: n.color,
    }).collect());
    r.set_texture_batches(scene.texture_batches.iter().map(|b| fv::TextureBatch {
        slot_id: 100 + b.texture as u32,
        nodes: b.quads.iter().map(|q| fv::TextureNode { model: *q }).collect(),
    }).collect());
    r.set_glyph_run_batches(scene.glyph_batches.iter().map(|b| {
        let t = &scene.textures[b.atlas];
        let mut nodes = vec![];
        let mut glyphs = vec![];
        for run in &b.runs {
            nodes.push(fv::GlyphRunNode {
                origin: [run.origin[0], run.origin[1], 0.0, 0.0],
                atlas_dim: [t.width as f32, t.height as f32, 0.0, 0.0],
                color: run.color,
                meta: [run.glyphs.len() as i32, glyphs.len() as i32, 0, 0],
            });
            glyphs.extend(run.glyphs.iter().map(|g| fv::GlyphInstance {
                d_offset: g.d_offset, atlas_uv: g.atlas_uv, bearing: g.bearing, ..Default::default()
            }));
        }
        fv::GlyphRunBatch { atlas_slot_id: 100 + b.atlas as u32, nodes, glyphs }
    }).collect());
    let progress = r.render_to_buffer_with_progress().expect("render");
    eprintln!(
        "{name}: queue progress: submissions={}, compute_dispatches={}, draw_calls={}, compute_nodes={}, counter_instances={}, drawn_instances={}",
        progress.submissions,
        progress.compute_dispatches,
        progress.draw_calls,
        progress.compute_nodes,
        progress.counter_instances,
        progress.drawn_instances,
    );
    let px = r.read_pixels_vec().expect("read_pixels");
    Some(px.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], 255])).collect())
}

struct Stats { differ: usize, over2: usize, over8: usize, worst: u32, worst_at: (u32, u32) }

fn compare(a: &[u32], b: &[u32], w: u32) -> Stats {
    let mut s = Stats { differ: 0, over2: 0, over8: 0, worst: 0, worst_at: (0, 0) };
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let d = [0, 8, 16].iter().map(|sh| ((x >> sh) & 255).abs_diff((y >> sh) & 255)).max().unwrap();
        if d > 0 { s.differ += 1; }
        if d > 2 { s.over2 += 1; }
        if d > 8 { s.over8 += 1; }
        if d > s.worst { s.worst = d; s.worst_at = (i as u32 % w, i as u32 / w); }
    }
    s
}

fn check(name: &str, scene: &fc::Scene, w: u32, h: u32) -> Option<Stats> {
    let v = vulkan(name, scene, w, h)?;
    let f = fc::Frame::pack(scene, w, h, w);
    let c = fc::reference::render(&f);
    let s = compare(&c, &v, w);
    eprintln!(
        "{name}: {}x{h}: {} pixels differ, {} by more than 2, {} by more than 8, worst {} at {:?}",
        w, s.differ, s.over2, s.over8, s.worst, s.worst_at
    );
    if let Some(dir) = std::env::var_os("GOLDEN_DUMP") {
        for (tag, img) in [("compute", &c), ("vulkan", &v)] {
            let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
            for p in img.iter() {
                let [b, g, r, _] = p.to_le_bytes();
                ppm.extend_from_slice(&[r, g, b]);
            }
            std::fs::write(FsPath::new(&dir).join(format!("{name}-{tag}.ppm")), ppm).unwrap();
        }
    }
    Some(s)
}

#[test]
fn matches_vulkan_renderer() {
    // The Vulkan renderer has no filled paths, no turned glyph runs and no
    // colour glyphs.
    let mut scene = fc::Scene { fills: Vec::new(), ..kernels::scene() };
    let textures = scene.textures.clone();
    scene.glyph_batches.retain(|b| textures[b.atlas].format == fc::TexFormat::R8);
    for b in &mut scene.glyph_batches {
        b.runs.retain(|r| r.turn.is_none());
    }
    let Some(s) = check("ops", &scene, kernels::W, kernels::H) else { return };
    let total = (kernels::W * kernels::H) as usize;
    assert!(s.over2 * 100 <= total, "{} of {total} pixels off by more than 2", s.over2);
    assert!(s.worst <= 8, "worst channel delta {}", s.worst);
}

fn desktop() -> Scene {
    let mut s = Scene::default();
    // windows: shadow, body, title bar, controls
    for (i, (x, y, w, h)) in [(80.0, 60.0, 900.0, 600.0), (700.0, 300.0, 800.0, 560.0), (1300.0, 120.0, 520.0, 380.0)].iter().enumerate() {
        s.rects.push(Rect { position: [x - 8.0, y - 4.0], size: [w + 16.0, h + 16.0], color: [0.0, 0.0, 0.0, 0.25], radius: 14.0 });
        s.rects.push(Rect { position: [*x, *y], size: [*w, *h], color: [0.95, 0.95, 0.96, 1.0], radius: 10.0 });
        s.rects.push(Rect { position: [*x, *y], size: [*w, 36.0], color: [0.3 + 0.2 * i as f32, 0.35, 0.5, 1.0], radius: 10.0 });
        for b in 0..3 {
            s.rects.push(Rect { position: [x + 12.0 + 22.0 * b as f32, y + 11.0], size: [14.0, 14.0], color: [0.9, 0.3 + 0.3 * b as f32, 0.2, 1.0], radius: 7.0 });
        }
        for row in 0..10 {
            s.rects.push(Rect { position: [x + 20.0, y + 50.0 + 18.0 * row as f32], size: [w - 40.0 - (row * 7 % 200) as f32, 10.0], color: [0.2, 0.2, 0.25, 0.8], radius: 2.0 });
        }
    }
    // dock
    s.rects.push(Rect { position: [560.0, 1000.0], size: [800.0, 70.0], color: [0.1, 0.1, 0.12, 0.6], radius: 18.0 });
    for k in 0..12 {
        s.rects.push(Rect { position: [580.0 + 64.0 * k as f32, 1010.0], size: [50.0, 50.0], color: [0.2 + 0.05 * k as f32, 0.5, 0.8 - 0.05 * k as f32, 1.0], radius: 12.0 });
    }
    // a chart: path segments
    for k in 0..60 {
        let x = 120.0 + 12.0 * k as f32;
        s.paths.push(Path { model: [x, 500.0 + 60.0 * (k as f32 * 0.3).sin(), 13.0, 2.0], angle: 0.3 * (k as f32 * 0.3).cos(), color: [0.1, 0.5, 0.9, 1.0] });
    }
    s
}


/// Kept under 64 rects: the Vulkan renderer's instance order comes from an
/// atomic slot counter, so past one 64-wide workgroup its z-order between
/// rects is whatever order the workgroups ran in. fresco-compute keeps list
/// order; past 64 the two legitimately differ.
#[test]
fn desktop_matches_vulkan_renderer() {
    assert!(desktop().rects.len() < 64);
    let (w, h) = (1920, 1080);
    let Some(s) = check("desktop", &desktop(), w, h) else { return };
    let total = (w * h) as usize;
    // Measured on lavapipe: ~1.1 M pixels 1 level apart (sRGB encode
    // rounding), ~400 more than 2 and ~50 more than 8, the latter single
    // pixels on rounded corners (analytic fwidth vs 2x2 quad differences)
    // and on non-antialiased path edges (pixel centre on the edge).
    assert!(s.over2 * 1000 <= total, "{} of {total} pixels off by more than 2", s.over2);
    assert!(s.over8 * 10_000 <= total, "{} of {total} pixels off by more than 8", s.over8);
}
