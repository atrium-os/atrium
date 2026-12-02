//! Transformed textured quads (`TextureXf`, `KIND_TEXTURE_XF`).

use fresco_compute::*;

const W: u32 = 64;
const H: u32 = 48;

/// Distinct 4×4 RGBA8 texture: outer border is bright red `(255, 0, 0, 255)`,
/// inner 2×2 (`[0.25, 0.25, 0.75, 0.75]`) has four distinct non-red colours so
/// any bleed across the UV sub-rect boundary shows up immediately.
fn quadrant_tex() -> Texture {
    let r = [255u8, 0, 0, 255];
    let c00 = [0u8, 220, 40, 255];
    let c10 = [20u8, 60, 240, 255];
    let c01 = [240u8, 220, 0, 255];
    let c11 = [200u8, 40, 220, 255];
    let grid = [
        [r, r, r, r],
        [r, c00, c10, r],
        [r, c01, c11, r],
        [r, r, r, r],
    ];
    let mut data = Vec::with_capacity(4 * 4 * 4);
    for row in grid {
        for px in row {
            data.extend_from_slice(&px);
        }
    }
    Texture { width: 4, height: 4, format: TexFormat::Rgba8Srgb, data }
}

/// Opaque varied 8×6 RGBA8 texture (matches `KIND_TEXTURE` straight-alpha sampling bit-for-bit).
fn opaque_pattern_tex() -> Texture {
    let data: Vec<u8> = (0..(8 * 6) as u32)
        .flat_map(|i| {
            let x = i % 8;
            let y = i / 8;
            [
                ((x * 31 + 17) % 256) as u8,
                ((y * 41 + 29) % 256) as u8,
                (((x * 13 + y * 23) * 7) % 256) as u8,
                255,
            ]
        })
        .collect();
    Texture { width: 8, height: 6, format: TexFormat::Rgba8Srgb, data }
}

/// Varied 8×6 RGBA8 texture with both opaque and translucent pixels.
fn pattern_tex() -> Texture {
    let data: Vec<u8> = (0..(8 * 6) as u32)
        .flat_map(|i| {
            let x = i % 8;
            let y = i / 8;
            [
                ((x * 31 + 17) % 256) as u8,
                ((y * 41 + 29) % 256) as u8,
                (((x * 13 + y * 23) * 7) % 256) as u8,
                if (x + y) % 3 == 0 { 160 } else { 255 },
            ]
        })
        .collect();
    Texture { width: 8, height: 6, format: TexFormat::Rgba8Srgb, data }
}

fn render_xf(tex: Texture, xfs: &[TextureXf]) -> Vec<u32> {
    let scene = Scene { textures: vec![tex], ..Default::default() };
    let (frame, _) = Frame::pack_cached_with_texture_xfs(&scene, xfs, W, H, W, None);
    reference::render(&frame)
}

fn at(img: &[u32], x: u32, y: u32) -> u32 {
    img[(y * W + x) as usize]
}

/// (a) Integer-aligned identity `TEXTURE_XF` on an opaque texture matches `KIND_TEXTURE` pixel-for-pixel.
#[test]
fn identity_matches_texture_pixel_for_pixel() {
    for (x, y, w, h) in [
        (8.0, 6.0, 16.0, 12.0),
        (10.0, 7.0, 19.0, 13.0),
        (-3.0, 38.0, 15.0, 14.0),
    ] {
        let tex = opaque_pattern_tex();
        let plain_scene = Scene {
            textures: vec![tex.clone()],
            texture_batches: vec![TextureBatch { texture: 0, quads: vec![[x, y, w, h]] }],
            ..Default::default()
        };
        let plain = reference::render(&Frame::pack(&plain_scene, W, H, W));
        let xf = render_xf(
            tex,
            &[TextureXf {
                texture: 0,
                transform: [1.0, 0.0, 0.0, 1.0, x, y],
                w,
                h,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }],
        );
        assert_eq!(xf, plain, "identity mismatch at ({x},{y} {w}x{h})");
    }
}

/// (b) 90° rotation, 45° rotation, and horizontal flip.
#[test]
fn rotation_90_45_and_horizontal_flip() {
    let clear = reference::render(&Frame::pack(&Scene::default(), W, H, W))[0];
    let tex = pattern_tex();
    let (ox, oy, qw, qh) = (20u32, 16u32, 8u32, 6u32);
    let upright = render_xf(
        tex.clone(),
        &[TextureXf {
            texture: 0,
            transform: [1.0, 0.0, 0.0, 1.0, ox as f32, oy as f32],
            w: qw as f32,
            h: qh as f32,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
    );

    // 90° CW about (ox, oy): (lx, ly) -> (ox - ly, oy + lx), spans x in [ox-qh, ox), y in [oy, oy+qw).
    let rot90 = render_xf(
        tex.clone(),
        &[TextureXf {
            texture: 0,
            transform: [0.0, 1.0, -1.0, 0.0, ox as f32, oy as f32],
            w: qw as f32,
            h: qh as f32,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
    );
    for ly in 0..qh {
        for lx in 0..qw {
            let src = at(&upright, ox + lx, oy + ly);
            let dst = at(&rot90, ox - 1 - ly, oy + lx);
            assert_eq!(dst, src, "90 deg mismatch at local ({lx},{ly})");
        }
    }
    let count = |img: &[u32]| img.iter().filter(|&&p| p != clear).count();
    assert_eq!(count(&rot90), (qw * qh) as usize);

    // Horizontal flip: lx -> ox + qw - lx.
    let hflip = render_xf(
        tex.clone(),
        &[TextureXf {
            texture: 0,
            transform: [-1.0, 0.0, 0.0, 1.0, (ox + qw) as f32, oy as f32],
            w: qw as f32,
            h: qh as f32,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
    );
    for ly in 0..qh {
        for lx in 0..qw {
            let src = at(&upright, ox + lx, oy + ly);
            let dst = at(&hflip, ox + qw - 1 - lx, oy + ly);
            assert_eq!(dst, src, "hflip mismatch at local ({lx},{ly})");
        }
    }
    assert_eq!(count(&hflip), (qw * qh) as usize);

    // 45° rotation: every lit pixel maps back inside [0, w) x [0, h), and area is preserved.
    let (s, c) = 45.0f32.to_radians().sin_cos();
    let (cx, cy, rw, rh) = (32.0f32, 10.0f32, 16.0f32, 12.0f32);
    let rot45 = render_xf(
        tex,
        &[TextureXf {
            texture: 0,
            transform: [c, s, -s, c, cx, cy],
            w: rw,
            h: rh,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
    );
    let mut drawn_strict_inside = 0usize;
    let mut aa_boundary = 0usize;
    for y in 0..H {
        for x in 0..W {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let lx = c * dx + s * dy;
            let ly = -s * dx + c * dy;
            let dx_px = lx.min(rw - lx);
            let dy_px = ly.min(rh - ly);
            if dx_px >= 0.5 && dy_px >= 0.5 {
                assert_ne!(at(&rot45, x, y), clear, "45 deg missing interior pixel at ({x},{y})");
                drawn_strict_inside += 1;
            } else if dx_px <= -0.5 || dy_px <= -0.5 {
                assert_eq!(at(&rot45, x, y), clear, "45 deg stray outside pixel at ({x},{y})");
            } else {
                // Smooth 1 px AA fringe in (-0.5, 0.5)
                if at(&rot45, x, y) != clear {
                    aa_boundary += 1;
                }
            }
        }
    }
    assert!((145..=195).contains(&drawn_strict_inside), "unexpected 45 deg strict interior count {drawn_strict_inside}");
    assert!(aa_boundary > 0, "expected anti-aliased boundary pixels at 45 deg");
}

/// (c) UV sub-rect crop `[0.25, 0.25, 0.75, 0.75]` clamps to the inner 2×2
/// texels with zero bleed from the red border.
#[test]
fn uv_subrect_crop_clamps_without_neighbor_bleed() {
    let tex = quadrant_tex();
    // Draw the inner 2×2 sub-rect magnified to 16×16 so edge pixels hit
    // fractional texel coordinates near u0/u1/v0/v1.
    let img = render_xf(
        tex,
        &[TextureXf {
            texture: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 8.0, 8.0],
            w: 16.0,
            h: 16.0,
            uv_rect: [0.25, 0.25, 0.75, 0.75],
            opacity: 1.0,
            clip: None,
        }],
    );
    // Top-left corner of the 16×16 quad must be exact c00 = (0, 220, 40) -> BGRA.
    let tl = at(&img, 8, 8);
    assert_eq!(tl, 0xFF00_DC28, "top-left bled: {tl:#010x}");
    // Top-right corner must be exact c10 = (20, 60, 240).
    let tr = at(&img, 23, 8);
    assert_eq!(tr, 0xFF14_3CF0, "top-right bled: {tr:#010x}");
    // Bottom-left corner must be exact c01 = (240, 220, 0).
    let bl = at(&img, 8, 23);
    assert_eq!(bl, 0xFFF0_DC00, "bottom-left bled: {bl:#010x}");
    // Bottom-right corner must be exact c11 = (200, 40, 220).
    let br = at(&img, 23, 23);
    assert_eq!(br, 0xFFC8_28DC, "bottom-right bled: {br:#010x}");
    // No pixel on the top row (between c00 and c10) may have red > 20 (red border is 255).
    for x in 8..24 {
        let p = at(&img, x, 8);
        let r = (p >> 16) & 0xFF;
        assert!(r <= 20, "top-edge red bleed at x={x}: {p:#010x}");
    }
}

/// (d) `opacity = 0.5` straight-alpha blending matches an opaque 50%-alpha rect.
#[test]
fn opacity_half_blends_linearly() {
    // 1×1 white opaque texture drawn at opacity 0.5 over a dark background rect.
    let white = Texture { width: 1, height: 1, format: TexFormat::Rgba8Srgb, data: vec![255, 255, 255, 255] };
    let bg = Rect { position: [0.0, 0.0], size: [W as f32, H as f32], color: [0.2, 0.4, 0.6, 1.0], radius: 0.0 };
    let rect_scene = Scene {
        rects: vec![
            bg,
            Rect { position: [10.0, 10.0], size: [12.0, 12.0], color: [1.0, 1.0, 1.0, 0.5], radius: 0.0 },
        ],
        ..Default::default()
    };
    let expected = reference::render(&Frame::pack(&rect_scene, W, H, W));

    let xf_scene = Scene { rects: vec![bg], textures: vec![white], ..Default::default() };
    let (frame, _) = Frame::pack_cached_with_texture_xfs(
        &xf_scene,
        &[TextureXf {
            texture: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 10.0, 10.0],
            w: 12.0,
            h: 12.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 0.5,
            clip: None,
        }],
        W,
        H,
        W,
        None,
    );
    let actual = reference::render(&frame);
    assert_eq!(actual, expected);
}

/// (e) Clip rect restricts pixels accurately; singular/invalid inputs draw nothing.
#[test]
fn clip_rect_and_singular_matrix_refusal() {
    let clear_frame = reference::render(&Frame::pack(&Scene::default(), W, H, W));
    let clear = clear_frame[0];
    let tex = pattern_tex();

    // Clip rect cuts a 20×20 quad down to [14, 12, 22, 18).
    let clipped = render_xf(
        tex.clone(),
        &[TextureXf {
            texture: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 10.0, 10.0],
            w: 20.0,
            h: 20.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: Some([14.0, 12.0, 22.0, 18.0]),
        }],
    );
    let mut inside_count = 0;
    for y in 0..H {
        for x in 0..W {
            let in_clip = (14..22).contains(&x) && (12..18).contains(&y);
            if in_clip {
                assert_ne!(at(&clipped, x, y), clear, "missing pixel in clip at ({x},{y})");
                inside_count += 1;
            } else {
                assert_eq!(at(&clipped, x, y), clear, "pixel leaked outside clip at ({x},{y})");
            }
        }
    }
    assert_eq!(inside_count, 8 * 6);

    // Singular, near-singular, NaN, bad UV, bad opacity, non-positive dims draw nothing.
    let valid = TextureXf {
        texture: 0,
        transform: [1.0, 0.0, 0.0, 1.0, 10.0, 10.0],
        w: 16.0,
        h: 16.0,
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    for bad in [
        TextureXf { transform: [0.0, 0.0, 0.0, 0.0, 10.0, 10.0], ..valid },
        TextureXf { transform: [1.0, 2.0, 2.0, 4.0, 10.0, 10.0], ..valid },
        TextureXf { transform: [f32::NAN, 0.0, 0.0, 1.0, 10.0, 10.0], ..valid },
        TextureXf { w: 0.0, ..valid },
        TextureXf { h: -4.0, ..valid },
        TextureXf { uv_rect: [0.75, 0.0, 0.25, 1.0], ..valid },
        TextureXf { opacity: 1.5, ..valid },
        TextureXf { opacity: -0.1, ..valid },
    ] {
        assert!(!texture_xf_ok(&bad));
        assert_eq!(render_xf(tex.clone(), &[bad]), clear_frame, "bad xf drew pixels: {bad:?}");
    }
}

/// (f) Tier-2 compiled SPIR-V (`raster.comp.spv`) matches CPU `reference::render`
/// bit-for-bit across identity, rotation, flip, UV crop, opacity, and clip.
#[test]
fn tier2_spirv_matches_reference_bit_for_bit() {
    let dir = tempfile::tempdir().unwrap();
    tier2::Tier2::seed_cache(dir.path()).expect("cranelift");
    let t2 = tier2::Tier2::new(dir.path().to_path_buf(), "/nonexistent/atrium-spv-compile".into()).expect("tier2 load");
    let (s45, c45) = 45.0f32.to_radians().sin_cos();
    let scene = Scene {
        rects: vec![Rect { position: [0.0, 0.0], size: [W as f32, H as f32], color: [0.1, 0.15, 0.2, 1.0], radius: 0.0 }],
        textures: vec![quadrant_tex(), pattern_tex()],
        ..Default::default()
    };
    let xfs = [
        // Identity
        TextureXf { texture: 1, transform: [1.0, 0.0, 0.0, 1.0, 2.0, 2.0], w: 12.0, h: 10.0, uv_rect: [0.0, 0.0, 1.0, 1.0], opacity: 1.0, clip: None },
        // UV crop + opacity
        TextureXf { texture: 0, transform: [1.0, 0.0, 0.0, 1.0, 18.0, 4.0], w: 14.0, h: 14.0, uv_rect: [0.25, 0.25, 0.75, 0.75], opacity: 0.5, clip: None },
        // 45° rotated + clipped
        TextureXf { texture: 1, transform: [c45, s45, -s45, c45, 44.0, 12.0], w: 18.0, h: 12.0, uv_rect: [0.0, 0.0, 1.0, 1.0], opacity: 0.75, clip: Some([34.0, 14.0, 56.0, 34.0]) },
        // Horizontal flip
        TextureXf { texture: 0, transform: [-1.0, 0.0, 0.0, 1.0, 26.0, 26.0], w: 16.0, h: 16.0, uv_rect: [0.0, 0.0, 1.0, 1.0], opacity: 0.8, clip: None },
        // 20° rotated quad with transparent-to-teal border (exercises AA + premul)
        TextureXf {
            texture: 1,
            transform: [
                20.0f32.to_radians().cos(),
                20.0f32.to_radians().sin(),
                -20.0f32.to_radians().sin(),
                20.0f32.to_radians().cos(),
                8.0,
                30.0,
            ],
            w: 18.0,
            h: 10.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 0.9,
            clip: None,
        },
    ];
    let (frame, _) = Frame::pack_cached_with_texture_xfs(&scene, &xfs, W, H, W, None);
    let mut got = vec![0u32; frame.target_words()];
    t2.render(&frame, &mut got).unwrap();
    assert_eq!(got, reference::render(&frame));
}

/// (g) 20°-rotated edges produce smooth intermediate anti-aliased pixels (no binary
/// stair-steps) and premultiplied filtering avoids dark fringes at transparent borders.
#[test]
fn rotated_edge_is_antialiased_and_premul_avoids_dark_halo() {
    let white_bg = Rect { position: [0.0, 0.0], size: [W as f32, H as f32], color: [1.0, 1.0, 1.0, 1.0], radius: 0.0 };
    let solid = Texture {
        width: 2,
        height: 2,
        format: TexFormat::Rgba8Srgb,
        data: [15u8, 118, 110, 255].repeat(4),
    };
    let (s, c) = 20.0f32.to_radians().sin_cos();
    let xf = TextureXf {
        texture: 0,
        transform: [c, s, -s, c, 18.0, 10.0],
        w: 24.0,
        h: 14.0,
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    let scene = Scene { rects: vec![white_bg], textures: vec![solid], ..Default::default() };
    let (frame, _) = Frame::pack_cached_with_texture_xfs(&scene, &[xf], W, H, W, None);
    let img = reference::render(&frame);

    // Distinct green channel values between pure white (255) and interior dark teal (~118):
    let mut mid_tones = std::collections::BTreeSet::new();
    for &px in &img {
        let g = (px >> 8) & 0xFF;
        if (120..253).contains(&g) {
            mid_tones.insert(g);
        }
    }
    assert!(
        mid_tones.len() >= 5,
        "expected smooth AA edge ramp with >=5 intermediate green levels, got {:?}",
        mid_tones
    );

    // Transparent (0, 0, 0, 0) adjacent to bright cyan (20, 220, 200, 255) on white bg:
    // premultiplied filtering must never drop green/blue below the foreground cyan hue.
    let mut edge_tex_data = Vec::with_capacity(4 * 4 * 4);
    for y in 0..4 {
        for x in 0..4 {
            if x == 0 || y == 0 || x == 3 || y == 3 {
                edge_tex_data.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                edge_tex_data.extend_from_slice(&[20, 220, 200, 255]);
            }
        }
    }
    let edge_tex = Texture { width: 4, height: 4, format: TexFormat::Rgba8Srgb, data: edge_tex_data };
    let edge_scene = Scene { rects: vec![white_bg], textures: vec![edge_tex], ..Default::default() };
    let (edge_frame, _) = Frame::pack_cached_with_texture_xfs(
        &edge_scene,
        &[TextureXf {
            texture: 0,
            transform: [c, s, -s, c, 20.0, 12.0],
            w: 16.0,
            h: 16.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
        W,
        H,
        W,
        None,
    );
    let edge_img = reference::render(&edge_frame);
    for &px in &edge_img {
        let g = (px >> 8) & 0xFF;
        assert!(g >= 216, "dark premul halo detected at border pixel: {px:#010x} (g={g})");
    }
}
