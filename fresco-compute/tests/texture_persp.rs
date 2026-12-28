//! Projective textured quads (`TexturePersp`, `KIND_TEXTURE_PERSP`).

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

/// Opaque varied 8×6 RGBA8 texture.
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

/// 16×16 RGBA8 texture divided into a 4×4 grid of 4×4-texel solid cells, each
/// with a distinct colour. Any interior sample at `frac(q*4) in [0.2, 0.8]`
/// hits all 4 bilinear taps inside the same cell and yields its exact colour.
fn checker_16x16_tex() -> (Texture, [[u32; 4]; 4]) {
    let mut palette = [[0u32; 4]; 4];
    let mut rgb = [[[0u8; 4]; 4]; 4];
    for cy in 0..4usize {
        for cx in 0..4usize {
            let r = (30 + cx * 60) as u8;
            let g = (35 + cy * 60) as u8;
            let b = (220 - ((cx + cy) % 4) * 50) as u8;
            rgb[cy][cx] = [r, g, b, 255];
            palette[cy][cx] = 0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        }
    }
    let mut data = Vec::with_capacity(16 * 16 * 4);
    for ty in 0..16usize {
        for tx in 0..16usize {
            data.extend_from_slice(&rgb[ty / 4][tx / 4]);
        }
    }
    (Texture { width: 16, height: 16, format: TexFormat::Rgba8Srgb, data }, palette)
}

/// Exact CSS `perspective(d) rotateY(deg)` forward homography mapping `[0, 1]^2`
/// onto a quad of size `(qw, qh)` centred at `(cx, cy)`.
fn persp_rotate_y(cx: f32, cy: f32, qw: f32, qh: f32, d: f32, deg: f32) -> [f32; 9] {
    let (s, c) = deg.to_radians().sin_cos();
    let h6 = (qw * s) / d;
    let h8 = 1.0 - 0.5 * h6;
    [
        qw * c + cx * h6, 0.0, -0.5 * qw * c + cx * h8,
        cy * h6,          qh,  -0.5 * qh + cy * h8,
        h6,               0.0, h8,
    ]
}

fn render_persp(tex: Texture, persps: &[TexturePersp]) -> Vec<u32> {
    let scene = Scene { textures: vec![tex], ..Default::default() };
    let (frame, _) = Frame::pack_cached_with_textures(&scene, &[], persps, W, H, W, None);
    reference::render(&frame)
}

fn words(b: &[u8]) -> Vec<u32> {
    b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

struct GirRunner {
    bin: atrium_gir::Function,
    raster: atrium_gir::Function,
}

impl GirRunner {
    fn new() -> Self {
        let build = |spv: &[u8]| {
            let m = atrium_spv_frontend::translate(spv).expect("frontend");
            let g = atrium_gir::build::build(&m, 0).expect("GIR build");
            atrium_gir::verify::verify(&g).expect("GIR verify");
            g
        };
        Self { bin: build(BIN_SPV), raster: build(RASTER_SPV) }
    }

    fn run(&self, f: &Frame) -> Vec<u32> {
        let mut bufs: atrium_gir::interp::Buffers =
            f.buffers().into_iter().enumerate().map(|(i, v)| ((0, i as u32), v)).collect();
        atrium_gir::interp::run(&self.bin, f.bin_groups(), &mut bufs).expect("gir bin");
        atrium_gir::interp::run(&self.raster, f.raster_groups(), &mut bufs).expect("gir raster");
        words(&bufs[&(0, binding::TARGET)])
    }
}

/// (1) Pure-affine homographies match `KIND_TEXTURE_XF` (and `KIND_TEXTURE` on
/// opaque rects) bit-for-bit, and positive homogeneous rescaling is invariant.
#[test]
fn pure_affine_matches_texture_xf_bit_for_bit() {
    for (x, y, w, h) in [
        (8.0f32, 6.0, 16.0, 12.0),
        (10.0, 7.0, 19.0, 13.0),
        (-3.0, 38.0, 15.0, 14.0),
    ] {
        // Opaque texture: matches both KIND_TEXTURE and KIND_TEXTURE_XF bit-for-bit.
        let otex = opaque_pattern_tex();
        let plain_scene = Scene {
            textures: vec![otex.clone()],
            texture_batches: vec![TextureBatch { texture: 0, quads: vec![[x, y, w, h]] }],
            ..Default::default()
        };
        let plain = reference::render(&Frame::pack(&plain_scene, W, H, W));
        let xf_scene = Scene { textures: vec![otex.clone()], ..Default::default() };
        let xf = reference::render(
            &Frame::pack_cached_with_texture_xfs(
                &xf_scene,
                &[TextureXf {
                    texture: 0,
                    transform: [1.0, 0.0, 0.0, 1.0, x, y],
                    w,
                    h,
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    opacity: 1.0,
                    clip: None,
                }],
                W, H, W, None,
            ).0,
        );
        let h_mat = [w, 0.0, x, 0.0, h, y, 0.0, 0.0, 1.0];
        let persp = render_persp(
            otex.clone(),
            &[TexturePersp {
                texture: 0,
                homography: h_mat,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }],
        );
        assert_eq!(persp, plain, "opaque identity mismatch vs KIND_TEXTURE at ({x},{y} {w}x{h})");
        assert_eq!(persp, xf, "opaque identity mismatch vs KIND_TEXTURE_XF at ({x},{y} {w}x{h})");

        // Positive homogeneous rescaling (2.5 * H) yields bit-identical output.
        let scaled = render_persp(
            otex,
            &[TexturePersp {
                texture: 0,
                homography: h_mat.map(|v| v * 2.5),
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }],
        );
        assert_eq!(scaled, persp, "homogeneous rescaling changed output at ({x},{y})");

        // Translucent texture: matches KIND_TEXTURE_XF bit-for-bit.
        let ttex = pattern_tex();
        let tscene = Scene { textures: vec![ttex.clone()], ..Default::default() };
        let txf = reference::render(
            &Frame::pack_cached_with_texture_xfs(
                &tscene,
                &[TextureXf {
                    texture: 0,
                    transform: [1.0, 0.0, 0.0, 1.0, x, y],
                    w,
                    h,
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    opacity: 0.75,
                    clip: None,
                }],
                W, H, W, None,
            ).0,
        );
        let tpersp = render_persp(
            ttex,
            &[TexturePersp {
                texture: 0,
                homography: h_mat,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 0.75,
                clip: None,
            }],
        );
        assert_eq!(tpersp, txf, "translucent identity mismatch vs KIND_TEXTURE_XF");
    }

    // 90° CW rotation and horizontal flip match KIND_TEXTURE_XF bit-for-bit.
    let tex = pattern_tex();
    let (ox, oy, qw, qh) = (24.0f32, 16.0f32, 8.0f32, 6.0f32);
    let scene = Scene { textures: vec![tex.clone()], ..Default::default() };
    let rot90_xf = reference::render(
        &Frame::pack_cached_with_texture_xfs(
            &scene,
            &[TextureXf {
                texture: 0,
                transform: [0.0, 1.0, -1.0, 0.0, ox, oy],
                w: qw,
                h: qh,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }],
            W, H, W, None,
        ).0,
    );
    let rot90_persp = render_persp(
        tex.clone(),
        &[TexturePersp {
            texture: 0,
            homography: [0.0, -qh, ox, qw, 0.0, oy, 0.0, 0.0, 1.0],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
    );
    assert_eq!(rot90_persp, rot90_xf, "90° CW rotation mismatch vs KIND_TEXTURE_XF");

    let hflip_xf = reference::render(
        &Frame::pack_cached_with_texture_xfs(
            &scene,
            &[TextureXf {
                texture: 0,
                transform: [-1.0, 0.0, 0.0, 1.0, ox + qw, oy],
                w: qw,
                h: qh,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }],
            W, H, W, None,
        ).0,
    );
    let hflip_persp = render_persp(
        tex,
        &[TexturePersp {
            texture: 0,
            homography: [-qw, 0.0, ox + qw, 0.0, qh, oy, 0.0, 0.0, 1.0],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
    );
    assert_eq!(hflip_persp, hflip_xf, "horizontal flip mismatch vs KIND_TEXTURE_XF");
}

/// (2) 3D perspective keystone (`perspective(600px) rotateY(35deg)` and strong
/// `perspective(120px) rotateY(40deg)`) renders perspective-correct texels
/// matching exact f64 inverse projection with zero affine diagonal seam and
/// smooth slanted-edge AA.
#[test]
fn perspective_rotate_y_exact_inverse_and_no_affine_seam() {
    let (cw, ch) = (128u32, 96u32);
    let (tex, palette) = checker_16x16_tex();
    let white_bg = Rect {
        position: [0.0, 0.0],
        size: [cw as f32, ch as f32],
        color: [1.0, 1.0, 1.0, 1.0],
        radius: 0.0,
    };

    for (d, deg) in [(600.0f32, 35.0f32), (120.0f32, 40.0f32)] {
        let (cx, cy, qw, qh) = (64.0f32, 48.0f32, 96.0f32, 64.0f32);
        let h_mat = persp_rotate_y(cx, cy, qw, qh, d, deg);
        let scene = Scene { rects: vec![white_bg], textures: vec![tex.clone()], ..Default::default() };
        let (frame, _) = Frame::pack_cached_with_textures(
            &scene,
            &[],
            &[TexturePersp {
                texture: 0,
                homography: h_mat,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }],
            cw, ch, cw, None,
        );
        let img = reference::render(&frame);

        // Exact f64 inverse of h_mat.
        let m = h_mat.map(f64::from);
        let det = m[0] * (m[4] * m[8] - m[5] * m[7])
            - m[1] * (m[3] * m[8] - m[5] * m[6])
            + m[2] * (m[3] * m[7] - m[4] * m[6]);
        let inv = [
            (m[4] * m[8] - m[5] * m[7]) / det, (m[2] * m[7] - m[1] * m[8]) / det, (m[1] * m[5] - m[2] * m[4]) / det,
            (m[5] * m[6] - m[3] * m[8]) / det, (m[0] * m[8] - m[2] * m[6]) / det, (m[2] * m[3] - m[0] * m[5]) / det,
            (m[3] * m[7] - m[4] * m[6]) / det, (m[1] * m[6] - m[0] * m[7]) / det, (m[0] * m[4] - m[1] * m[3]) / det,
        ];

        let mut checked_interior = 0usize;
        for y in 0..ch {
            for x in 0..cw {
                let px = x as f64 + 0.5;
                let py = y as f64 + 0.5;
                let wp = inv[6] * px + inv[7] * py + inv[8];
                if wp <= 0.0 {
                    continue;
                }
                let qx = (inv[0] * px + inv[1] * py + inv[2]) / wp;
                let qy = (inv[3] * px + inv[4] * py + inv[5]) / wp;
                if qx > 0.06 && qx < 0.94 && qy > 0.06 && qy < 0.94 {
                    let fx = (qx * 4.0).fract();
                    let fy = (qy * 4.0).fract();
                    if fx > 0.22 && fx < 0.78 && fy > 0.22 && fy < 0.78 {
                        let cell_x = (qx * 4.0).floor() as usize;
                        let cell_y = (qy * 4.0).floor() as usize;
                        let got = img[(y * cw + x) as usize];
                        let want = palette[cell_y][cell_x];
                        assert_eq!(
                            got, want,
                            "d={d} deg={deg} interior mismatch at ({x},{y}) q=({qx:.3},{qy:.3}) cell=({cell_x},{cell_y}): got {got:#010x} want {want:#010x}"
                        );
                        checked_interior += 1;
                    }
                }
            }
        }
        assert!(checked_interior > 800, "too few interior pixels checked ({checked_interior}) for d={d}");

        // Foreshortening check: far side (qx=1) is narrower vertically than near side (qx=0),
        // and the qx=0.5 split lands cleanly at x=cx (not midpoint of [x_left, x_right]).
        let proj = |qx: f64, qy: f64| -> (f64, f64) {
            let w = m[6] * qx + m[7] * qy + m[8];
            ((m[0] * qx + m[1] * qy + m[2]) / w, (m[3] * qx + m[4] * qy + m[5]) / w)
        };
        let (x_near, y_near_top) = proj(0.0, 0.0);
        let (_, y_near_bot) = proj(0.0, 1.0);
        let (x_far, y_far_top) = proj(1.0, 0.0);
        let (_, y_far_bot) = proj(1.0, 1.0);
        let (x_mid, _) = proj(0.5, 0.5);
        assert!((y_far_bot - y_far_top) < (y_near_bot - y_near_top) - 2.0, "expected foreshortening for d={d}");
        assert!((x_mid - f64::from(cx)).abs() < 1e-4);
        assert!((x_mid - 0.5 * (x_near + x_far)).abs() > 1.0, "expected non-affine perspective shift for d={d}");

        // Slanted top/bottom edges produce smooth AA against the white background.
        let mut edge_levels = std::collections::BTreeSet::new();
        for y in 0..ch {
            for x in 0..cw {
                let px = img[(y * cw + x) as usize];
                if px == 0xFFFF_FFFF {
                    continue;
                }
                let is_palette = palette.iter().flatten().any(|&c| c == px);
                if !is_palette {
                    let r = (px >> 16) & 0xFF;
                    if (215..254).contains(&r) {
                        edge_levels.insert(r);
                    }
                }
            }
        }
        assert!(
            edge_levels.len() >= 4,
            "expected >= 4 distinct slanted-edge AA levels for d={d}, got {:?}",
            edge_levels
        );
    }
}

/// (3) `uv_rect` sub-rect cropping never bleeds from neighbouring texels under
/// strong perspective tilt.
#[test]
fn uv_subrect_crop_no_bleed_under_perspective_tilt() {
    let tex = quadrant_tex();
    let black_bg = Rect {
        position: [0.0, 0.0],
        size: [W as f32, H as f32],
        color: [0.0, 0.0, 0.0, 1.0],
        radius: 0.0,
    };
    let h_mat = persp_rotate_y(32.0, 24.0, 44.0, 32.0, 90.0, 42.0);
    let scene = Scene { rects: vec![black_bg], textures: vec![tex], ..Default::default() };
    let (frame, _) = Frame::pack_cached_with_textures(
        &scene,
        &[],
        &[TexturePersp {
            texture: 0,
            homography: h_mat,
            uv_rect: [0.25, 0.25, 0.75, 0.75],
            opacity: 1.0,
            clip: None,
        }],
        W, H, W, None,
    );
    let img = reference::render(&frame);

    // Exact inverse to identify pixels in the upper half (qy < 0.25) where
    // bilinear sampling must only touch c00=(0,220,40) and c10=(20,60,240),
    // never the bright red (255,0,0) outer border.
    let m = h_mat.map(f64::from);
    let det = m[0] * (m[4] * m[8] - m[5] * m[7])
        - m[1] * (m[3] * m[8] - m[5] * m[6])
        + m[2] * (m[3] * m[7] - m[4] * m[6]);
    let inv = [
        (m[4] * m[8] - m[5] * m[7]) / det, (m[2] * m[7] - m[1] * m[8]) / det, (m[1] * m[5] - m[2] * m[4]) / det,
        (m[5] * m[6] - m[3] * m[8]) / det, (m[0] * m[8] - m[2] * m[6]) / det, (m[2] * m[3] - m[0] * m[5]) / det,
        (m[3] * m[7] - m[4] * m[6]) / det, (m[1] * m[6] - m[0] * m[7]) / det, (m[0] * m[4] - m[1] * m[3]) / det,
    ];
    let mut upper_lit = 0usize;
    for y in 0..H {
        for x in 0..W {
            let px = x as f64 + 0.5;
            let py = y as f64 + 0.5;
            let wp = inv[6] * px + inv[7] * py + inv[8];
            let qy = (inv[3] * px + inv[4] * py + inv[5]) / wp;
            if qy <= 0.25 {
                let c = img[(y * W + x) as usize];
                let r = (c >> 16) & 0xFF;
                assert!(r <= 22, "red border bleed at ({x},{y}) qy={qy:.3}: {c:#010x}");
                if c != 0xFF00_0000 {
                    upper_lit += 1;
                }
            }
        }
    }
    assert!(upper_lit > 100, "expected lit pixels in upper half, got {upper_lit}");
}

/// (4) Opacity blends linearly over a background and clip restricts lit pixels strictly.
#[test]
fn opacity_and_clip_under_perspective() {
    let white = Texture { width: 1, height: 1, format: TexFormat::Rgba8Srgb, data: vec![255, 255, 255, 255] };
    let bg = Rect { position: [0.0, 0.0], size: [W as f32, H as f32], color: [0.2, 0.4, 0.6, 1.0], radius: 0.0 };
    let xf_scene = Scene { rects: vec![bg], textures: vec![white.clone()], ..Default::default() };
    let expected = reference::render(
        &Frame::pack_cached_with_texture_xfs(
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
            W, H, W, None,
        ).0,
    );
    let actual = reference::render(
        &Frame::pack_cached_with_textures(
            &xf_scene,
            &[],
            &[TexturePersp {
                texture: 0,
                homography: [12.0, 0.0, 10.0, 0.0, 12.0, 10.0, 0.0, 0.0, 1.0],
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 0.5,
                clip: None,
            }],
            W, H, W, None,
        ).0,
    );
    assert_eq!(actual, expected, "opacity 0.5 mismatch vs KIND_TEXTURE_XF");

    // Clip rect restricts a perspective-tilted quad strictly to [20, 14, 44, 34).
    let clear_frame = reference::render(&Frame::pack(&Scene::default(), W, H, W));
    let clear = clear_frame[0];
    let h_mat = persp_rotate_y(32.0, 24.0, 48.0, 36.0, 150.0, 35.0);
    let clipped = render_persp(
        pattern_tex(),
        &[TexturePersp {
            texture: 0,
            homography: h_mat,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 0.8,
            clip: Some([20.0, 14.0, 44.0, 34.0]),
        }],
    );
    let mut lit_inside = 0usize;
    for y in 0..H {
        for x in 0..W {
            let in_clip = (20..44).contains(&x) && (14..34).contains(&y);
            let px = clipped[(y * W + x) as usize];
            if in_clip {
                if px != clear {
                    lit_inside += 1;
                }
            } else {
                assert_eq!(px, clear, "pixel leaked outside clip at ({x},{y})");
            }
        }
    }
    assert!(lit_inside > 200, "expected lit pixels inside clip, got {lit_inside}");
}

/// (5) Hostile/invalid matrices pack to empty ops and draw nothing, and raw
/// hostile `Op`s (bypassing `pack_texture_persp`) match across reference,
/// Tier-2 SPIR-V JIT, and GIR interpreter with zero phantom pixels.
#[test]
fn hostile_and_invalid_matrices_draw_nothing() {
    let clear_frame = reference::render(&Frame::pack(&Scene::default(), W, H, W));
    let tex = pattern_tex();
    let valid = TexturePersp {
        texture: 0,
        homography: [16.0, 0.0, 10.0, 0.0, 16.0, 10.0, 0.0, 0.0, 1.0],
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    for bad in [
        TexturePersp { homography: [0.0; 9], ..valid },
        TexturePersp { homography: [10.0, 20.0, 0.0, 5.0, 10.0, 0.0, 0.0, 0.0, 1.0], ..valid },
        TexturePersp { homography: [1.0 / 128.0, 0.0, 0.0, 0.0, 1.0 / 128.0, 0.0, 0.0, 0.0, 1.0], ..valid },
        TexturePersp { homography: [f32::NAN, 0.0, 0.0, 0.0, 16.0, 0.0, 0.0, 0.0, 1.0], ..valid },
        TexturePersp { homography: [16.0, 0.0, f32::INFINITY, 0.0, 16.0, 0.0, 0.0, 0.0, 1.0], ..valid },
        TexturePersp { homography: [16.0, 0.0, 10.0, 0.0, 16.0, 10.0, 0.0, 0.0, 0.0], ..valid },
        TexturePersp { homography: [16.0, 0.0, 10.0, 0.0, 16.0, 10.0, 0.0, 0.0, -0.5], ..valid },
        TexturePersp { homography: [16.0, 0.0, 10.0, 0.0, 16.0, 10.0, 0.0, 0.0, 5e-4], ..valid },
        TexturePersp { homography: [16.0, 0.0, 10.0, 0.0, 16.0, 10.0, -1.5, 0.0, 1.0], ..valid },
        TexturePersp { homography: [16.0, 0.0, 10.0, 0.0, 16.0, 10.0, 65.0, 0.0, 1.0], ..valid },
        TexturePersp { homography: [TEXTURE_PERSP_MAX_HOMOG_XY + 64.0, 0.0, 0.0, 0.0, 16.0, 0.0, 0.0, 0.0, 64.0], ..valid },
        TexturePersp { homography: [16.0, 0.0, 30_000.0, 0.0, 16.0, 0.0, 0.0, 0.0, 0.01], ..valid },
        TexturePersp { uv_rect: [0.75, 0.0, 0.25, 1.0], ..valid },
        TexturePersp { uv_rect: [-0.1, 0.0, 1.0, 1.0], ..valid },
        TexturePersp { opacity: 1.5, ..valid },
        TexturePersp { opacity: f32::NAN, ..valid },
        TexturePersp { clip: Some([20.0, 10.0, 10.0, 20.0]), ..valid },
        TexturePersp { clip: Some([0.0, f32::NAN, 10.0, 10.0]), ..valid },
    ] {
        assert!(!texture_persp_ok(&bad), "expected !texture_persp_ok for {bad:?}");
        assert_eq!(render_persp(tex.clone(), &[bad]), clear_frame, "bad persp drew pixels: {bad:?}");
    }

    // Raw hostile Op parity across reference == Tier-2 == GIR == clear_tile (16×16 full tile).
    let dir = tempfile::tempdir().unwrap();
    tier2::Tier2::seed_cache(dir.path()).expect("cranelift");
    let t2 = tier2::Tier2::new(dir.path().to_path_buf(), "/nonexistent/atrium-spv-compile".into()).expect("tier2");
    let gir = GirRunner::new();
    let (tw, th) = (16u32, 16u32);
    let clear_tile = reference::render(&Frame::pack(&Scene::default(), tw, th, tw));
    let base_scene = Scene { textures: vec![tex], ..Default::default() };
    let base_frame = Frame::pack(&base_scene, tw, th, tw);
    let full_box = [0.0, 0.0, tw as f32, th as f32];
    let hostile_ops = [
        // wp == +Inf
        Op {
            p0: [0.05, 0.0, 0.0, 0.0],
            p1: [0.0, 0.05, 0.0, 0.0],
            p2: [0.0, 0.0, 1.0, 1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, 1.0f32.to_bits(), f32::INFINITY.to_bits()],
        },
        // wp == NaN
        Op {
            p0: [0.05, 0.0, 0.0, 0.0],
            p1: [0.0, 0.05, 0.0, 0.0],
            p2: [0.0, 0.0, 1.0, 1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, 1.0f32.to_bits(), f32::NAN.to_bits()],
        },
        // wp == 0.0
        Op {
            p0: [0.05, 0.0, 0.0, 0.0],
            p1: [0.0, 0.05, 0.0, 0.0],
            p2: [0.0, 0.0, 1.0, 1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, 1.0f32.to_bits(), 0.0f32.to_bits()],
        },
        // wp == -1.0
        Op {
            p0: [0.05, 0.0, 0.0, 0.0],
            p1: [0.0, 0.05, 0.0, 0.0],
            p2: [0.0, 0.0, 1.0, 1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, 1.0f32.to_bits(), (-1.0f32).to_bits()],
        },
        // sx_w == +Inf with far-outside qx = -5.0 (must NOT draw phantom hit)
        Op {
            p0: [1e30, 0.0, -5.0, 0.0],
            p1: [0.0, 1.0, 0.5, 0.0],
            p2: [0.0, 0.0, 1.0, 1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, 1.0f32.to_bits(), 1.0f32.to_bits()],
        },
        // meta.z (opacity) == NaN (clamp_ -> 0.0 => clear_tile)
        Op {
            p0: [0.05, 0.0, 0.0, 0.0],
            p1: [0.0, 0.05, 0.0, 0.0],
            p2: [0.0, 0.0, 1.0, 1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, f32::NAN.to_bits(), 1.0f32.to_bits()],
        },
    ];
    for (idx, op) in hostile_ops.into_iter().enumerate() {
        let mut f = base_frame.clone();
        f.ops = vec![op];
        f.header.op_count = 1;
        f.header.wpt = 1;
        let r = reference::render(&f);
        let mut g_t2 = vec![0u32; f.target_words()];
        t2.render(&f, &mut g_t2).unwrap();
        let g_gir = gir.run(&f);
        assert_eq!(r, clear_tile, "hostile op {idx}: reference drew pixels");
        assert_eq!(g_t2, r, "hostile op {idx}: Tier-2 disagreed with reference");
        assert_eq!(g_gir, r, "hostile op {idx}: GIR disagreed with reference");
    }

    // Hostile opacity == +Inf and inverted/NaN uv_rect: valid clamps must match bit-for-bit
    // across reference, Tier-2, and GIR (even though non-empty).
    for (idx, op) in [
        Op {
            p0: [0.1, 0.0, -0.2, 0.0],
            p1: [0.0, 0.1, -0.2, 0.0],
            p2: [0.0, 0.0, 1.0, 1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, f32::INFINITY.to_bits(), 1.0f32.to_bits()],
        },
        Op {
            p0: [0.1, 0.0, -0.2, 0.0],
            p1: [0.0, 0.1, -0.2, 0.0],
            p2: [0.8, f32::NAN, 0.2, -1.0],
            p3: full_box,
            meta: [KIND_TEXTURE_PERSP, 0, 1.0f32.to_bits(), 1.0f32.to_bits()],
        },
    ]
    .into_iter()
    .enumerate()
    {
        let mut f = base_frame.clone();
        f.ops = vec![op];
        f.header.op_count = 1;
        f.header.wpt = 1;
        let r = reference::render(&f);
        let mut g_t2 = vec![0u32; f.target_words()];
        t2.render(&f, &mut g_t2).unwrap();
        let g_gir = gir.run(&f);
        assert_eq!(g_t2, r, "clamped hostile op {idx}: Tier-2 disagreed with reference");
        assert_eq!(g_gir, r, "clamped hostile op {idx}: GIR disagreed with reference");
    }
}

/// (6) Composite scene with identity, 90°-rotated, CSS `perspective(600px) rotateY(35deg)`,
/// strong keystone + `uv_rect` + `opacity` + `clip`, and isolated `Push`/`Pop` group mixing
/// `TextureXf` and `TexturePersp`: bit-exact parity across reference, Tier-2, and GIR.
#[test]
fn tier2_spirv_and_gir_match_reference_bit_for_bit() {
    let dir = tempfile::tempdir().unwrap();
    tier2::Tier2::seed_cache(dir.path()).expect("cranelift");
    let t2 = tier2::Tier2::new(dir.path().to_path_buf(), "/nonexistent/atrium-spv-compile".into()).expect("tier2 load");
    let (cw, ch) = (128u32, 96u32);
    let (checker, _) = checker_16x16_tex();
    let scene = Scene {
        rects: vec![Rect { position: [0.0, 0.0], size: [cw as f32, ch as f32], color: [0.1, 0.15, 0.2, 1.0], radius: 0.0 }],
        textures: vec![quadrant_tex(), pattern_tex(), checker],
        ..Default::default()
    };
    let xfs = [
        TextureXf {
            texture: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 4.0, 56.0],
            w: 24.0,
            h: 20.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 0.85,
            clip: None,
        },
    ];
    let persps = [
        // Identity
        TexturePersp {
            texture: 1,
            homography: [18.0, 0.0, 4.0, 0.0, 14.0, 4.0, 0.0, 0.0, 1.0],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        },
        // 90° rotated
        TexturePersp {
            texture: 0,
            homography: [0.0, -16.0, 46.0, 16.0, 0.0, 4.0, 0.0, 0.0, 1.0],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 0.9,
            clip: None,
        },
        // CSS perspective(600px) rotateY(35deg)
        TexturePersp {
            texture: 2,
            homography: persp_rotate_y(84.0, 40.0, 60.0, 44.0, 600.0, 35.0),
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        },
        // Strong keystone + uv_rect crop + opacity + clip inside isolated group
        TexturePersp {
            texture: 0,
            homography: persp_rotate_y(40.0, 72.0, 44.0, 32.0, 100.0, 38.0),
            uv_rect: [0.25, 0.25, 0.75, 0.75],
            opacity: 0.65,
            clip: Some([22.0, 54.0, 62.0, 90.0]),
        },
    ];
    let order = [
        Placed { item: Node::Rect(0), clip: None },
        Placed { item: Node::TexturePersp(0), clip: None },
        Placed { item: Node::TexturePersp(1), clip: None },
        Placed { item: Node::TexturePersp(2), clip: None },
        Placed { item: Node::Push(0.75f32.to_bits()), clip: None },
        Placed { item: Node::TextureXf(0), clip: None },
        Placed { item: Node::TexturePersp(3), clip: None },
        Placed { item: Node::Pop, clip: None },
    ];
    let (frame, dropped) = Frame::pack_ordered_with_textures(&scene, &xfs, &persps, &order, cw, ch, cw, None);
    assert!(dropped.is_empty());

    let expected = reference::render(&frame);
    let mut got_t2 = vec![0u32; frame.target_words()];
    t2.render(&frame, &mut got_t2).unwrap();
    let got_gir = GirRunner::new().run(&frame);
    assert_eq!(got_t2, expected, "Tier-2 disagreed with reference");
    assert_eq!(got_gir, expected, "GIR disagreed with reference");
}

/// (7) `cost::weight(KIND_TEXTURE_PERSP) == 2` and `damage::tile_signatures`
/// tracks both referenced texel mutations and `m22` changes.
#[test]
fn damage_and_cost_track_texture_persp() {
    assert_eq!(cost::weight(KIND_TEXTURE_PERSP), 2);

    let tex1 = quadrant_tex();
    let mut tex2 = tex1.clone();
    tex2.data[20] ^= 0xFF;

    let p = TexturePersp {
        texture: 0,
        homography: [12.0, 0.0, 2.0, 0.0, 12.0, 2.0, 0.0, 0.0, 1.0],
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    let (f1, _) = Frame::pack_cached_with_textures(
        &Scene { textures: vec![tex1], ..Default::default() },
        &[],
        &[p],
        W, H, W, None,
    );
    let (f2, _) = Frame::pack_cached_with_textures(
        &Scene { textures: vec![tex2], ..Default::default() },
        &[],
        &[p],
        W, H, W, None,
    );
    let s1 = damage::tile_signatures(&f1);
    let s2 = damage::tile_signatures(&f2);
    // Tile (0,0) covers [0..16, 0..16) -> must change; tile (3,2) is untouched -> must match.
    assert_ne!(s1[0], s2[0], "covered tile signature did not change on texel edit");
    assert_eq!(s1[s1.len() - 1], s2[s2.len() - 1], "untouched tile signature changed");

    // Mutating m22 (meta[3]) changes covered tile signature and leaves untouched tile unchanged.
    let mut f3 = f1.clone();
    f3.ops[0].meta[3] = 1.25f32.to_bits();
    let s3 = damage::tile_signatures(&f3);
    assert_ne!(s1[0], s3[0], "covered tile signature did not change on m22 edit");
    assert_eq!(s1[s1.len() - 1], s3[s3.len() - 1], "untouched tile signature changed on m22 edit");
}

/// (8) RDNA4 compiler compiles `raster.comp.spv` with zero VGPR scratch spill.
#[cfg(feature = "rdna4")]
#[test]
fn rdna4_raster_compiles_with_zero_scratch() {
    let r = rdna4::Rdna4::new().expect("rdna4 compile");
    assert_eq!(
        r.raster.bin.scratch_dwords, 0,
        "raster.comp.spv spilled {} scratch dwords on RDNA4",
        r.raster.bin.scratch_dwords
    );
}
