//! Scale & §8 performance verification suite (`docs/spec/officina-diagram.md` §8):
//!
//! 1. Cold open (`.odiagram` deserialize + first `draw_page`) of a 1,000-shape,
//!    500-connector diagram (`< 250 ms` target in release).
//! 2. 2,000-shape page pan/zoom (`10%`, `100%`, `400%`, `800%`) across 30 frames
//!    using `draw_page_in_viewport` + `PageSpatialIndex` (`< 8 ms` median in release,
//!    visible `DrawItem` count well below `8,000` ops), plus exact parity between
//!    `hit_test_page_indexed` and brute-force `hit_test_page` across 200 random points.
//! 3. Live 20-connector orthogonal reroute (`< 8 ms`, target `< 1 ms` in release).
//! 4. Viewport culling correctness for background pages and crossing connectors with line jumps.

use std::f64::consts::FRAC_PI_6;
use std::time::Instant;

use officina_diagram::draw::{draw_page, draw_page_in_viewport, DrawItem, DrawOptions};
use officina_diagram::geom::{hit_test_page, PathStep};
use officina_diagram::model::{
    Color, Connect, Diagram, Fill, GeomRow, GeomSection, GradientStop, Layer, Page, Shape,
    ShapeKind, ShapeText, Stroke, FROM_PART_BEGIN, FROM_PART_END, TO_PART_CONNECTION_BASE,
    TO_PART_WHOLE_SHAPE,
};
use officina_diagram::native::{read_diagram, write_diagram};
use officina_diagram::routing::reroute_connected;
use officina_diagram::spatial::{build_page_index, hit_test_page_indexed};
use officina_text::layout::PinnedFonts;

/// Deterministic splitmix64 PRNG (zero external deps, reproducible seeds).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn f64_unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.f64_unit()
    }
}

fn median_ms(samples: &mut [f64]) -> f64 {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        samples[n / 2]
    } else {
        (samples[n / 2 - 1] + samples[n / 2]) * 0.5
    }
}

/// Builds a realistic 1,000-shape + 500-connector diagram with layers, labels,
/// varied fills, and a linked background title block page.
fn build_1000_shape_500_connector_diagram() -> Diagram {
    let mut doc = Diagram::new();
    doc.title = "1000-Shape Scale Architecture".into();

    // Background page with title block.
    let mut bg = Page::new(2, "BG-Frame");
    bg.is_background = true;
    bg.width_in = 80.0;
    bg.height_in = 56.0;
    let mut border = Shape::new_rect(10_001, 0.25, 0.25, 79.5, 55.5);
    border.style.fill = Some(Fill::None);
    border.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x94, 0xA3, 0xB8)),
        width_pt: 1.5,
        ..Default::default()
    });
    bg.add_shape(border);
    doc.pages.push(bg);

    let page = &mut doc.pages[0];
    page.width_in = 80.0;
    page.height_in = 56.0;
    page.back_page = Some(2);
    page.layers.push(Layer { id: 0, name: "Nodes".into(), ..Default::default() });
    page.layers.push(Layer { id: 1, name: "Links".into(), ..Default::default() });

    // 40 x 25 = 1,000 2D shapes.
    let cols = 40usize;
    let rows = 25usize;
    let cell_w = 1.9;
    let cell_h = 2.1;
    let mut next_id = 1u32;
    let mut grid_ids = Vec::with_capacity(cols * rows);

    for r in 0..rows {
        for c in 0..cols {
            let id = next_id;
            next_id += 1;
            let x = 1.0 + c as f64 * cell_w;
            let y = 1.0 + r as f64 * cell_h;
            let mut s = Shape::new_rect(id, x, y, 1.35, 0.85);
            s.layer_members = vec![0];
            if (r + c) % 5 == 0 {
                s.geoms = vec![GeomSection::unit_ellipse(1.35, 0.85)];
            }
            s.style.fill = Some(match (r + c) % 4 {
                0 => Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE)),
                1 => Fill::Solid(Color::rgb(0xDC, 0xFC, 0xE7)),
                2 => Fill::Linear {
                    stops: vec![
                        GradientStop { pos: 0.0, color: Color::rgb(0xFE, 0xF3, 0xC7) },
                        GradientStop { pos: 1.0, color: Color::rgb(0xFD, 0xE6, 0x8A) },
                    ],
                    angle_deg: 0.0,
                },
                _ => Fill::Solid(Color::rgb(0xF3, 0xE8, 0xFF)),
            });
            if id % 4 == 0 {
                s.text = ShapeText::plain(format!("Svc-{id}"));
            }
            page.add_shape(s);
            grid_ids.push((id, x, y));
        }
    }

    // 500 orthogonal 1D connectors with glue entries and arrowheads.
    for i in 0..500usize {
        let cid = next_id;
        next_id += 1;
        let src_idx = (i * 2) % grid_ids.len();
        let dst_idx = (src_idx + 1).min(grid_ids.len() - 1);
        let (sid, sx, sy) = grid_ids[src_idx];
        let (tid, tx, ty) = grid_ids[dst_idx];
        let p0 = (sx + 1.35, sy + 0.425);
        let p1 = (tx, ty + 0.425);
        let mid_x = (p0.0 + p1.0) * 0.5;
        let mut conn = Shape::new_connector(cid, p0.0, p0.1, p1.0, p1.1);
        conn.layer_members = vec![1];
        conn.xform.pin_x = p0.0;
        conn.xform.pin_y = p0.1;
        conn.xform.loc_pin_x = 0.0;
        conn.xform.loc_pin_y = 0.0;
        conn.xform.angle = 0.0;
        conn.geoms = vec![GeomSection {
            ix: 0,
            no_fill: true,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: mid_x - p0.0, y: 0.0 },
                GeomRow::LineTo { x: mid_x - p0.0, y: p1.1 - p0.1 },
                GeomRow::LineTo { x: p1.0 - p0.0, y: p1.1 - p0.1 },
            ],
            ..Default::default()
        }];
        page.add_shape(conn);
        page.connects.push(Connect {
            from_sheet: cid,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: sid,
            to_cell: "Connections.X2".into(),
            to_part: TO_PART_CONNECTION_BASE + 1,
        });
        page.connects.push(Connect {
            from_sheet: cid,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: tid,
            to_cell: "Connections.X4".into(),
            to_part: TO_PART_CONNECTION_BASE + 3,
        });
    }
    doc.next_id = next_id;
    doc
}

/// Builds a 2,000-shape page (including rotated shapes, groups, NoFill frames,
/// hidden/locked layers, and 100 crossing 1D connectors) on a 110 x 88 in canvas.
fn build_2000_shape_diagram() -> Diagram {
    let mut doc = Diagram::new();
    doc.title = "2000-Shape Pan/Zoom Benchmark".into();

    let mut bg = Page::new(2, "BG-GridTitle");
    bg.is_background = true;
    bg.width_in = 110.0;
    bg.height_in = 88.0;
    let mut title_box = Shape::new_rect(90_001, 0.5, 0.5, 8.0, 1.5);
    title_box.style.fill = Some(Fill::Solid(Color::rgb(0xF8, 0xFA, 0xFC)));
    bg.add_shape(title_box);
    doc.pages.push(bg);

    let page = &mut doc.pages[0];
    page.width_in = 110.0;
    page.height_in = 88.0;
    page.back_page = Some(2);
    page.layers.push(Layer { id: 0, name: "Main".into(), ..Default::default() });
    page.layers.push(Layer { id: 1, name: "Hidden".into(), visible: false, ..Default::default() });
    page.layers.push(Layer { id: 2, name: "Locked".into(), visible: true, lock: true, ..Default::default() });

    let mut next_id = 1u32;
    // 1,860 2D shapes laid out on a 60 x 31 grid (spacing 1.8 x 2.7 in).
    let cols = 60usize;
    let rows = 31usize;
    for r in 0..rows {
        for c in 0..cols {
            let id = next_id;
            next_id += 1;
            let x = 1.0 + c as f64 * 1.8;
            let y = 2.5 + r as f64 * 2.7;
            let mut s = Shape::new_rect(id, x, y, 1.3, 0.9);
            if id % 13 == 0 {
                s.xform.angle = FRAC_PI_6;
            }
            if id % 17 == 0 {
                s.style.fill = Some(Fill::None);
                s.style.stroke = Some(Stroke { width_pt: 2.0, ..Default::default() });
            } else {
                s.style.fill = Some(Fill::Solid(Color::rgb(
                    ((c * 7) % 200 + 40) as u8,
                    ((r * 9) % 200 + 40) as u8,
                    220,
                )));
            }
            if id % 37 == 0 {
                s.layer_members = vec![1]; // hidden
            } else if id % 41 == 0 {
                s.layer_members = vec![2]; // locked
            } else {
                s.layer_members = vec![0];
            }
            if id % 5 == 0 {
                s.text = ShapeText::plain(format!("N{id}"));
            }
            page.add_shape(s);
        }
    }

    // 20 groups x (1 parent + 1 child) = 40 shapes (total 1,900 so far).
    for g in 0..20usize {
        let gid = next_id;
        next_id += 1;
        let cid = next_id;
        next_id += 1;
        let gx = 4.0 + (g % 5) as f64 * 20.0;
        let gy = 5.0 + (g / 5) as f64 * 20.0;

        let mut child = Shape::new_rect(cid, 0.2, 0.2, 1.4, 0.8);
        child.style.fill = Some(Fill::Solid(Color::rgb(0x16, 0xA3, 0x4A)));
        page.shapes.push(child);

        let mut grp = Shape::new_rect(gid, gx, gy, 2.0, 1.4);
        grp.kind = ShapeKind::Group;
        grp.geoms.clear();
        grp.children = vec![cid];
        page.add_shape(grp);
    }

    // 100 crossing routed 1D connectors -> total 2,000 shapes!
    for i in 0..100usize {
        let cid = next_id;
        next_id += 1;
        let (x0, y0, x1, y1) = if i % 2 == 0 {
            let y = 3.0 + (i / 2) as f64 * 1.6;
            (1.5, y, 106.0, y)
        } else {
            let x = 2.0 + (i / 2) as f64 * 2.1;
            (x, 2.5, x, 85.0)
        };
        let mut conn = Shape::new_connector(cid, x0, y0, x1, y1);
        conn.xform.pin_x = x0;
        conn.xform.pin_y = y0;
        conn.xform.loc_pin_x = 0.0;
        conn.xform.loc_pin_y = 0.0;
        conn.xform.angle = 0.0;
        conn.geoms = vec![GeomSection {
            ix: 0,
            no_fill: true,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: x1 - x0, y: y1 - y0 },
            ],
            ..Default::default()
        }];
        page.add_shape(conn);
    }

    assert_eq!(page.shapes.len(), 2_000, "exact 2,000-shape page");
    doc.next_id = next_id;
    doc
}

#[test]
fn cold_open_1000_shapes_500_connectors_under_250ms() {
    let fonts = PinnedFonts::new().expect("PinnedFonts loads");
    let doc = build_1000_shape_500_connector_diagram();
    assert_eq!(doc.pages[0].shapes.len(), 1_500);
    assert_eq!(doc.pages[0].connects.len(), 1_000);

    let bytes = write_diagram(&doc, None).expect("serialize 1000-shape .odiagram");
    let mut total_ms_runs = Vec::with_capacity(5);
    let mut deser_ms_runs = Vec::with_capacity(5);
    let mut draw_ms_runs = Vec::with_capacity(5);
    let mut last_items = 0usize;

    for _ in 0..5 {
        let t0 = Instant::now();
        let loaded = read_diagram(&bytes).expect("cold deserialize .odiagram");
        let t1 = Instant::now();
        let items = draw_page(&loaded, 0, &fonts, &DrawOptions::default());
        let t2 = Instant::now();

        assert_eq!(loaded.pages[0].shapes.len(), 1_500);
        assert!(items.len() >= 1_500, "expected >= 1500 draw items, got {}", items.len());
        last_items = items.len();
        deser_ms_runs.push(t1.duration_since(t0).as_secs_f64() * 1000.0);
        draw_ms_runs.push(t2.duration_since(t1).as_secs_f64() * 1000.0);
        total_ms_runs.push(t2.duration_since(t0).as_secs_f64() * 1000.0);
    }

    let med_deser = median_ms(&mut deser_ms_runs);
    let med_draw = median_ms(&mut draw_ms_runs);
    let med_total = median_ms(&mut total_ms_runs);
    eprintln!(
        "[scale_bench] 1000-shape+500-connector cold open ({} KB, {} DrawItems): deser={:.2}ms draw={:.2}ms total={:.2}ms (target <250ms)",
        bytes.len() / 1024,
        last_items,
        med_deser,
        med_draw,
        med_total
    );

    #[cfg(not(debug_assertions))]
    assert!(
        med_total < 250.0,
        "1000-shape+500-connector cold open median {med_total:.2} ms exceeded 250 ms target!"
    );
}

#[test]
fn pan_zoom_2000_shapes_30_frames_and_hit_test_parity() {
    let fonts = PinnedFonts::new().expect("PinnedFonts loads");
    let doc = build_2000_shape_diagram();
    let page = &doc.pages[0];

    let t_idx0 = Instant::now();
    let idx = build_page_index(page);
    let idx_build_ms = t_idx0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(idx.len(), 2_000);

    // 1. Prove indexed hit-test == brute-force hit_test_page across 200 seeded random points!
    let mut rng = Rng(0x2026_1202_5CA1_E001);
    let zooms_hit = [0.10, 1.0, 4.0, 8.0];
    let mut brute_total_ms = 0.0;
    let mut idx_total_ms = 0.0;
    let mut hit_count = 0usize;

    for i in 0..200usize {
        let px = rng.range(0.0, page.width_in);
        let py = rng.range(0.0, page.height_in);
        let zoom = zooms_hit[i % zooms_hit.len()];
        let px_per_in = 96.0 * zoom;

        let tb = Instant::now();
        let brute = hit_test_page(page, px, py, px_per_in);
        brute_total_ms += tb.elapsed().as_secs_f64() * 1000.0;

        let ti = Instant::now();
        let fast = hit_test_page_indexed(page, &idx, px, py, px_per_in);
        idx_total_ms += ti.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(
            fast, brute,
            "hit-test mismatch at sample #{i} ({px:.3}, {py:.3}) zoom={zoom}: fast={fast:?} brute={brute:?}"
        );
        if fast.is_some() {
            hit_count += 1;
        }
    }
    assert!(hit_count > 20, "expected meaningful hit coverage across 200 random points, got {hit_count}");

    // 2. Verify indexed viewport culling matches non-indexed viewport culling byte-for-byte.
    let opts = DrawOptions::default();
    let check_vp = [20.0, 20.0, 33.33, 27.5];
    let culled_idx = draw_page_in_viewport(&doc, 0, &fonts, &opts, Some(check_vp), Some(&idx));
    let culled_scan = draw_page_in_viewport(&doc, 0, &fonts, &opts, Some(check_vp), None);
    assert_eq!(culled_idx, culled_scan, "indexed viewport culling must match unindexed culling identically");

    // 3. Pan & zoom across 30 frames (10%, 100%, 400%, 800%) on a 1280x720 (96 DPI) viewport.
    let screen_w_in_100 = 1280.0 / 96.0;
    let screen_h_in_100 = 720.0 / 96.0;
    // Schedule 30 frames cycling across realistic pan positions and zoom levels (10%, 100%, 400%, 800%).
    let frame_plan: Vec<(f64, f64, f64)> = (0..30usize)
        .map(|f| {
            let zoom = match f % 10 {
                0 => 0.10,       // 3 overview frames at 10%
                1..=4 => 1.00,   // 12 normal-work frames at 100%
                5..=7 => 4.00,   // 9 detail frames at 400%
                _ => 8.00,       // 6 micro-detail frames at 800%
            };
            let cx = 10.0 + ((f * 13) % 90) as f64;
            let cy = 8.0 + ((f * 17) % 72) as f64;
            (zoom, cx, cy)
        })
        .collect();

    let mut frame_ms = Vec::with_capacity(30);
    let mut max_items_normal_zoomed = 0usize;
    let mut items_by_zoom: [(f64, Vec<usize>, Vec<f64>); 4] = [
        (0.10, Vec::new(), Vec::new()),
        (1.00, Vec::new(), Vec::new()),
        (4.00, Vec::new(), Vec::new()),
        (8.00, Vec::new(), Vec::new()),
    ];

    for &(zoom, cx, cy) in &frame_plan {
        let half_w = (screen_w_in_100 / zoom) * 0.5;
        let half_h = (screen_h_in_100 / zoom) * 0.5;
        let vp = [cx - half_w, cy - half_h, cx + half_w, cy + half_h];

        let tf = Instant::now();
        let items = draw_page_in_viewport(&doc, 0, &fonts, &opts, Some(vp), Some(&idx));
        let dt = tf.elapsed().as_secs_f64() * 1000.0;

        frame_ms.push(dt);
        if zoom >= 1.0 {
            max_items_normal_zoomed = max_items_normal_zoomed.max(items.len());
        }
        let slot = match zoom {
            z if (z - 0.10).abs() < 1e-6 => 0,
            z if (z - 1.00).abs() < 1e-6 => 1,
            z if (z - 4.00).abs() < 1e-6 => 2,
            _ => 3,
        };
        items_by_zoom[slot].1.push(items.len());
        items_by_zoom[slot].2.push(dt);
    }

    let med_frame = median_ms(&mut frame_ms.clone());
    let max_frame = frame_ms.iter().copied().fold(0.0_f64, f64::max);

    eprintln!(
        "[scale_bench] 2000-shape page: index_build={:.2}ms | 200-pt hit-test: indexed={:.2}ms vs brute={:.2}ms ({:.1}x faster, {} hits)",
        idx_build_ms,
        idx_total_ms,
        brute_total_ms,
        brute_total_ms / idx_total_ms.max(1e-6),
        hit_count
    );
    eprintln!(
        "[scale_bench] 30-frame pan/zoom: overall median={:.3}ms max={:.3}ms (target <8ms) | max normal/zoomed DrawItems={} (<8000)",
        med_frame, max_frame, max_items_normal_zoomed
    );
    for (z, counts, mut times) in items_by_zoom {
        let med_t = median_ms(&mut times);
        let max_c = counts.iter().copied().max().unwrap_or(0);
        eprintln!(
            "  zoom {:>4.0}%: median={:.3}ms max_items={}",
            z * 100.0,
            med_t,
            max_c
        );
    }

    // Visible DrawItem count must stay well below 8,000 ops at normal/zoomed views!
    assert!(
        max_items_normal_zoomed < 2_000,
        "expected normal/zoomed visible DrawItems << 8000, got {max_items_normal_zoomed}"
    );

    #[cfg(not(debug_assertions))]
    assert!(
        med_frame < 8.0,
        "2000-shape pan/zoom median frame draw {med_frame:.3} ms exceeded 8 ms (60 Hz) target!"
    );
}

#[test]
fn live_reroute_20_connectors_under_8ms() {
    let mut page = Page::new(1, "LiveReroute");
    page.width_in = 30.0;
    page.height_in = 24.0;

    // Central hub shape glued to 20 surrounding targets.
    let hub_id = 1u32;
    page.add_shape(Shape::new_rect(hub_id, 14.0, 11.0, 2.0, 1.5));

    let mut next_id = 2u32;
    let mut target_ids = Vec::with_capacity(20);
    for i in 0..20usize {
        let tid = next_id;
        next_id += 1;
        let angle = (i as f64) * std::f64::consts::TAU / 20.0;
        let tx = 15.0 + angle.cos() * 7.5 - 0.75;
        let ty = 11.75 + angle.sin() * 6.5 - 0.5;
        page.add_shape(Shape::new_rect(tid, tx, ty, 1.5, 1.0));
        target_ids.push(tid);
    }

    // Add 80 extra background obstacle shapes on the page to make routing realistic.
    for k in 0..80usize {
        let oid = next_id;
        next_id += 1;
        let ox = 1.0 + (k % 10) as f64 * 2.8;
        let oy = 1.0 + (k / 10) as f64 * 2.8;
        // Skip area right around the hub.
        if (ox - 14.0).abs() < 3.0 && (oy - 11.0).abs() < 3.0 {
            continue;
        }
        page.add_shape(Shape::new_rect(oid, ox, oy, 1.0, 0.7));
    }

    for (i, &tid) in target_ids.iter().enumerate() {
        let cid = next_id;
        next_id += 1;
        let conn = Shape::new_connector(cid, 15.0, 11.75, 16.0, 12.0);
        page.add_shape(conn);
        page.connects.push(Connect {
            from_sheet: cid,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: hub_id,
            to_cell: "PinX".into(),
            to_part: if i % 2 == 0 {
                TO_PART_WHOLE_SHAPE
            } else {
                TO_PART_CONNECTION_BASE + (i as i32 % 4)
            },
        });
        page.connects.push(Connect {
            from_sheet: cid,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: tid,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
    }

    let mut samples_ms = Vec::with_capacity(10);
    for step in 0..10usize {
        if let Some(hub) = page.shape_mut(hub_id) {
            hub.xform.pin_x = 15.0 + (step as f64 - 5.0) * 0.18;
            hub.xform.pin_y = 11.75 + ((step as f64) * 0.3).sin() * 0.4;
        }
        let t0 = Instant::now();
        let rerouted = reroute_connected(&mut page, &[hub_id]);
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rerouted, 20, "all 20 glued connectors must reroute");
        samples_ms.push(dt);
    }

    let med = median_ms(&mut samples_ms.clone());
    let max = samples_ms.iter().copied().fold(0.0_f64, f64::max);
    eprintln!(
        "[scale_bench] 20-connector live reroute (10 drag frames): median={:.3}ms max={:.3}ms (target <8ms, stretch <1ms)",
        med, max
    );

    #[cfg(not(debug_assertions))]
    assert!(
        med < 8.0,
        "20-connector live reroute median {med:.3} ms exceeded 8 ms target!"
    );
}

#[test]
fn viewport_culling_keeps_background_pages_and_crossing_connectors_with_jumps() {
    let fonts = PinnedFonts::new().expect("PinnedFonts loads");
    let mut doc = Diagram::new();
    doc.pages[0].width_in = 12.0;
    doc.pages[0].height_in = 8.0;
    doc.pages[0].back_page = Some(2);
    doc.pages[0].routing.line_jump_code = 1; // horizontal jumps vertical
    doc.pages[0].routing.line_jump_style = 0; // arc

    // Background page with a title block near bottom-left (0.5..3.0, 0.5..2.0).
    let mut bg = Page::new(2, "BG");
    bg.is_background = true;
    bg.width_in = 12.0;
    bg.height_in = 8.0;
    let mut bg_title = Shape::new_rect(100, 0.5, 0.5, 2.5, 1.5);
    bg_title.style.fill = Some(Fill::Solid(Color::rgb(0xE2, 0xE8, 0xF0)));
    bg.add_shape(bg_title);
    doc.pages.push(bg);

    // Off-screen foreground shape at top-right (9..11, 6..7.5).
    let far = Shape::new_rect(10, 9.0, 6.0, 2.0, 1.5);
    doc.pages[0].add_shape(far);

    // Horizontal connector spanning (0.5, 4.0) -> (11.5, 4.0): BOTH endpoints outside [4..7, 3..5]!
    let mut h_conn = Shape::new_connector(20, 0.5, 4.0, 11.5, 4.0);
    h_conn.xform.pin_x = 0.5;
    h_conn.xform.pin_y = 4.0;
    h_conn.xform.loc_pin_x = 0.0;
    h_conn.xform.loc_pin_y = 0.0;
    h_conn.xform.angle = 0.0;
    h_conn.geoms = vec![GeomSection {
        ix: 0,
        no_fill: true,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::LineTo { x: 11.0, y: 0.0 },
        ],
        ..Default::default()
    }];
    doc.pages[0].add_shape(h_conn);

    // Vertical connector spanning (5.5, 0.5) -> (5.5, 7.5): crosses h_conn at (5.5, 4.0) inside viewport!
    let mut v_conn = Shape::new_connector(21, 5.5, 0.5, 5.5, 7.5);
    v_conn.xform.pin_x = 5.5;
    v_conn.xform.pin_y = 0.5;
    v_conn.xform.loc_pin_x = 0.0;
    v_conn.xform.loc_pin_y = 0.0;
    v_conn.xform.angle = 0.0;
    v_conn.geoms = vec![GeomSection {
        ix: 0,
        no_fill: true,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::LineTo { x: 0.0, y: 7.0 },
        ],
        ..Default::default()
    }];
    doc.pages[0].add_shape(v_conn);

    let idx = build_page_index(&doc.pages[0]);
    let opts = DrawOptions::default();

    // 1. Viewport centered on the crossing (4..7, 3..5): must keep BOTH crossing connectors AND the arc jump,
    //    while culling off-screen shape #10 and off-screen background #100.
    let center_vp = [4.0, 3.0, 7.0, 5.0];
    let center_items = draw_page_in_viewport(&doc, 0, &fonts, &opts, Some(center_vp), Some(&idx));
    let has_id = |items: &[DrawItem], target: u32| {
        items.iter().any(|it| match it {
            DrawItem::Path { shape_id: Some(id), .. }
            | DrawItem::Image { shape_id: Some(id), .. }
            | DrawItem::PushGroup { shape_id: Some(id), .. } => *id == target,
            DrawItem::Text { shape_id: id, .. } => *id == target,
            _ => false,
        })
    };
    assert!(has_id(&center_items, 20), "horizontal crossing connector kept in viewport");
    assert!(has_id(&center_items, 21), "vertical crossing connector kept in viewport");
    assert!(!has_id(&center_items, 10), "off-screen foreground box culled");
    assert!(!has_id(&center_items, 100), "off-screen background box culled");

    // Verify the line-jump arc (`PathStep::CubicTo`) on horizontal connector #20 was preserved!
    let has_jump_arc = center_items.iter().any(|it| match it {
        DrawItem::Path { shape_id: Some(20), steps, .. } => {
            steps.iter().any(|s| matches!(s, PathStep::CubicTo(..)))
        }
        _ => false,
    });
    assert!(has_jump_arc, "line-jump arc on crossing connector must be preserved under viewport culling");

    // 2. Viewport over bottom-left (0..3.5, 0..2.5): background title block #100 IS rendered!
    let bg_vp = [0.0, 0.0, 3.5, 2.5];
    let bg_items = draw_page_in_viewport(&doc, 0, &fonts, &opts, Some(bg_vp), Some(&idx));
    assert!(has_id(&bg_items, 100), "visible background page shape kept in viewport");
    assert!(!has_id(&bg_items, 10), "off-screen foreground box culled");
}
