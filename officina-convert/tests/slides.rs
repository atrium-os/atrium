//! Decks through `.pptx` and `.odp` and back (docs/spec/officina.md §9.2, O6c).

#[path = "support/slides_sample.rs"]
mod sample;

use officina_convert::{odp, pptx};
use officina_slides::model::*;
use sample::{compare, sample};

fn check(fails: &mut Vec<String>) -> impl FnMut(&str, bool, String) + '_ {
    move |what, ok, detail| {
        if !ok {
            fails.push(format!("{what}: {detail}"));
        }
    }
}

#[test]
fn pptx_round_trip() {
    let mut deck = sample();
    let bytes = pptx::write(&mut deck, Vec::new()).unwrap();
    let (mut back, loaded) = pptx::read(&bytes).unwrap();
    let mut fails = Vec::new();
    compare(&mut check(&mut fails), "pptx", &mut deck, &mut back);
    assert!(fails.is_empty(), "{fails:#?}");
    assert_eq!(loaded.pictures, 1);
    // Masters, layouts and level styles come back as they went.
    assert_eq!(back.masters.len(), deck.masters.len());
    assert_eq!(back.layouts.len(), deck.layouts.len());
    assert_eq!(back.masters[0].body_style, deck.masters[0].body_style);
    let s = back.slide(1).unwrap();
    assert_eq!(s.builds.len(), 2);
    assert!(matches!(s.builds[1].effect, Effect::FlyIn(Dir::Left)));
    assert!(matches!(back.slide(0).unwrap().transition, Some(Transition { kind: TransitionKind::Fade, .. })));
}

#[test]
fn odp_round_trip() {
    let mut deck = sample();
    let bytes = odp::write(&mut deck, Vec::new()).unwrap();
    let (mut back, loaded) = odp::read(&bytes).unwrap();
    let mut fails = Vec::new();
    compare(&mut check(&mut fails), "odp", &mut deck, &mut back);
    assert!(fails.is_empty(), "{fails:#?}");
    assert_eq!(loaded.pictures, 1);
    assert!(loaded.report.is_empty(), "{:?}", loaded.report.lines());
    // One master page per layout.
    assert_eq!(back.masters.len(), deck.layouts.len());
    let s = back.slide(1).unwrap().clone();
    assert!(matches!(s.transition, Some(Transition { kind: TransitionKind::Push(Dir::Left), .. })));
    let b: Vec<(Effect, Trigger)> = s.builds.iter().map(|b| (b.effect, b.trigger)).collect();
    assert_eq!(b, vec![(Effect::Fade, Trigger::OnClick), (Effect::FlyIn(Dir::Left), Trigger::AfterPrevious)]);
    let s4 = back.slide(3).unwrap();
    assert_eq!(s4.transition.as_ref().and_then(|t| t.after_ms), Some(3000));
    assert!(s4.hidden);
    // The custom outline stays an outline.
    let s3 = back.slide(2).unwrap().clone();
    assert!(s3.shapes.iter().any(|x| matches!(&x.kind, ShapeKind::Geom { geom: Some(Geom::Custom(p)), .. } if p[0].cmds.len() == 4)));
    // Written again, the same file.
    let again = odp::write(&mut back, Vec::new()).unwrap();
    let (mut third, _) = odp::read(&again).unwrap();
    let mut fails = Vec::new();
    compare(&mut check(&mut fails), "odp twice", &mut deck, &mut third);
    assert!(fails.is_empty(), "{fails:#?}");
}

#[test]
fn across_formats() {
    let mut deck = sample();
    let (mut a, _) = odp::read(&odp::write(&mut deck, Vec::new()).unwrap()).unwrap();
    let (mut b, _) = pptx::read(&pptx::write(&mut a, Vec::new()).unwrap()).unwrap();
    let (mut c, _) = odp::read(&odp::write(&mut b, Vec::new()).unwrap()).unwrap();
    let mut fails = Vec::new();
    compare(&mut check(&mut fails), "odp→pptx→odp", &mut deck, &mut c);
    assert!(fails.is_empty(), "{fails:#?}");
}

fn mangle(bytes: &[u8], seed: u64, f: impl Fn(&[u8])) {
    let mut x = seed;
    for _ in 0..1500 {
        let mut b = bytes.to_vec();
        for _ in 0..1 + (x % 8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let i = (x as usize) % b.len();
            b[i] = (x >> 32) as u8;
        }
        if x % 5 == 0 {
            b.truncate((x as usize) % b.len());
        }
        f(&b);
    }
}

#[test]
fn hostile_packages_fail_cleanly() {
    let mut deck = sample();
    let p = pptx::write(&mut deck, Vec::new()).unwrap();
    mangle(&p, 0x51de, |b| {
        let _ = pptx::read(b);
    });
    let o = odp::write(&mut deck, Vec::new()).unwrap();
    mangle(&o, 0x0d9, |b| {
        let _ = odp::read(b);
    });
}

#[test]
fn hostile_odp_xml() {
    // Equations that loop, deep lists, absurd sizes: read without hanging.
    let mut deck = sample();
    let o = odp::write(&mut deck, Vec::new()).unwrap();
    let a = officina_convert::zip::Archive::open(&o).unwrap();
    let content = String::from_utf8(a.read_name("content.xml").unwrap().unwrap()).unwrap();
    let mut evil = String::from(r#"<draw:custom-shape svg:width="1e9cm" svg:height="-5cm" svg:x="NaNcm" draw:transform="rotate (1e300) skewX (1) translate (1e30cm 2cm)"><draw:enhanced-geometry draw:type="weird" draw:enhanced-path="M ?f0 ?f1 L ?f1 ?f0 T 0 0 10 10 0 7200 G 1 1 0 1e9 N"><draw:equation draw:name="f0" draw:formula="?f1+?f1+?f1"/><draw:equation draw:name="f1" draw:formula="?f0*?f0*(((((((((((1)))))))))))"/></draw:enhanced-geometry>"#);
    for _ in 0..30 {
        evil.push_str("<text:list><text:list-item>");
    }
    evil.push_str("<text:p>deep</text:p>");
    for _ in 0..30 {
        evil.push_str("</text:list-item></text:list>");
    }
    evil.push_str(r#"</draw:custom-shape><draw:path svg:viewBox="0 0 10 10" svg:d="M0 0 A 1e9 1e-9 45 1 1 10 10 Q 1 2 3 4 T 5 6 S 1 1 2 2 Z m 1 1 l 1 1"/>"#);
    let content = content.replacen("</draw:page>", &format!("{evil}</draw:page>"), 1);
    let mut z = officina_convert::zip::ZipWriter::new(Vec::new());
    for name in ["mimetype", "styles.xml", "META-INF/manifest.xml"] {
        z.add(name, &a.read_name(name).unwrap().unwrap()).unwrap();
    }
    z.add("content.xml", content.as_bytes()).unwrap();
    let bytes = z.finish().unwrap();
    let (mut d, _) = odp::read(&bytes).unwrap();
    assert_eq!(d.slide_count(), 4);
    let s = d.slide(0).unwrap();
    assert!(s.shapes.iter().any(|x| x.text().is_some_and(|t| t.text().contains("deep"))));
}

#[test]
fn all_caps_and_small_caps_round_trip() {
    use officina_text::model::{Caps, CharAttrs};
    let mut deck = Deck::new();
    let layout = deck.layout_of_kind("titleOnly").unwrap().id;
    let mut s = officina_slides::ops::new_slide(&mut deck, layout);
    let id = deck.new_id();
    let mut tb = TextBody::plain("Upper Small Normal");
    let all_a = tb.doc.attrs.intern(CharAttrs { caps: Some(Caps::All), ..Default::default() });
    let small_a = tb.doc.attrs.intern(CharAttrs { caps: Some(Caps::Small), ..Default::default() });
    let norm_a = tb.doc.attrs.intern(CharAttrs { caps: Some(Caps::Normal), ..Default::default() });
    tb.doc.blocks.update(0, |b| {
        b.as_para_mut().unwrap().runs = vec![(0, all_a), (6, small_a), (12, norm_a)];
    });
    s.shapes.push(Shape::new(id, Rect::new(500_000, 1_500_000, 4_000_000, 1_000_000), ShapeKind::Geom { geom: Some(Geom::preset("rect")), fill: Some(Fill::None), line: Some(Stroke::none()), text: Some(tb) }));
    deck.push_slide(s);

    for to_odp in [false, true] {
        let bytes = if to_odp { odp::write(&mut deck, Vec::new()).unwrap() } else { pptx::write(&mut deck, Vec::new()).unwrap() };
        let (mut back, loaded) = if to_odp { odp::read(&bytes).unwrap() } else { pptx::read(&bytes).unwrap() };
        assert!(!loaded.report.lines().iter().any(|l| l.contains("all caps")), "{:?}", loaded.report.lines());
        let s = back.slide(0).unwrap();
        let sh = s.shapes.iter().find(|x| x.text().is_some_and(|t| t.text().contains("Upper"))).unwrap();
        let t = sh.text().unwrap();
        let p = t.doc.para(0).unwrap();
        let caps: Vec<Option<Caps>> = p.runs.iter().map(|&(_, aid)| t.doc.attrs.get(aid).caps).collect();
        assert!(caps.contains(&Some(Caps::All)) && caps.contains(&Some(Caps::Small)), "{caps:?}");
    }
}

#[test]
fn audio_and_video_media_round_trip_across_pptx_and_odp() {
    let mut deck = Deck::new();
    let layout = deck.layout_of_kind("titleOnly").unwrap().id;
    let mut s = officina_slides::ops::new_slide(&mut deck, layout);
    let poster = deck.add_media("image/png", &sample::png(8, 8));
    let avi = deck.add_media("video/x-msvideo", b"RIFF0000AVI ");
    let m4a = deck.add_media("audio/mp4", b"\x00\x00\x00\x18ftypM4A ");
    let id1 = deck.new_id();
    let id2 = deck.new_id();
    s.shapes.push(Shape::new(id1, Rect::new(100_000, 100_000, 1_000_000, 1_000_000), ShapeKind::Video { media: avi, poster: Some(poster) }));
    s.shapes.push(Shape::new(id2, Rect::new(1_200_000, 100_000, 1_000_000, 1_000_000), ShapeKind::Video { media: m4a, poster: None }));
    deck.push_slide(s);

    let p_bytes = pptx::write(&mut deck, Vec::new()).unwrap();
    let (mut p_back, p_loaded) = pptx::read(&p_bytes).unwrap();
    assert!(!p_loaded.report.lines().iter().any(|l| l.contains("TIFF")), "{:?}", p_loaded.report.lines());
    let o_bytes = odp::write(&mut p_back, Vec::new()).unwrap();
    let (mut o_back, o_loaded) = odp::read(&o_bytes).unwrap();
    assert!(!o_loaded.report.lines().iter().any(|l| l.contains("TIFF") || l.contains("sounds")), "{:?}", o_loaded.report.lines());
    let s = o_back.slide(0).unwrap();
    let vids: Vec<_> = s.shapes.iter().filter(|sh| matches!(sh.kind, ShapeKind::Video { .. })).collect();
    assert_eq!(vids.len(), 2);
}

#[test]
fn cut_transition_empty_group_and_ole_build_target() {
    // 1. Cut transition with on_click=false and empty Group survive .odp.
    let mut deck = Deck::new();
    let layout = deck.layout_of_kind("blank").unwrap().id;
    let mut s = officina_slides::ops::new_slide(&mut deck, layout);
    let gid = deck.new_id();
    s.shapes.push(Shape::new(gid, Rect::new(0, 0, 100_000, 100_000), ShapeKind::Group { child: Rect::new(0, 0, 100_000, 100_000), shapes: Vec::new() }));
    s.transition = Some(Transition { kind: TransitionKind::Cut, ms: 1000, on_click: false, after_ms: None });
    deck.push_slide(s);
    let o_bytes = odp::write(&mut deck, Vec::new()).unwrap();
    let (mut o_back, _) = odp::read(&o_bytes).unwrap();
    let s = o_back.slide(0).unwrap();
    assert_eq!(s.shapes.len(), 1);
    assert!(matches!(s.shapes[0].kind, ShapeKind::Group { .. }));
    assert_eq!(s.transition, Some(Transition { kind: TransitionKind::Cut, ms: 1000, on_click: false, after_ms: None }));

    // 2. OLE fallback picture keeps the outer graphicFrame's build target,
    //    while a build on a dropped chart emits an explicit note instead of a ghost build.
    let mut d2 = Deck::new();
    let l2 = d2.layout_of_kind("blank").unwrap().id;
    let mut s2 = officina_slides::ops::new_slide(&mut d2, l2);
    let pid = d2.new_id();
    s2.shapes.push(Shape::new(pid, Rect::new(0, 0, 1_000_000, 1_000_000), ShapeKind::Picture { media: d2.add_media("image/png", &sample::png(4, 4)), crop: [0; 4], line: None }));
    d2.push_slide(s2);
    let base = pptx::write(&mut d2, Vec::new()).unwrap();
    let a = officina_convert::zip::Archive::open(&base).unwrap();
    let slide_xml = String::from_utf8(a.read_name("ppt/slides/slide1.xml").unwrap().unwrap()).unwrap();
    let pic_start = slide_xml.find("<p:pic>").unwrap();
    let pic_end = slide_xml.find("</p:pic>").unwrap() + "</p:pic>".len();
    let pic_xml = &slide_xml[pic_start..pic_end];
    let ole_frame = format!(
        r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="777" name="Obj"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="0" y="0"/><a:ext cx="1000000" cy="1000000"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/presentationml/2006/main"><p:oleObj name="Eq">{pic_xml}</p:oleObj></a:graphicData></a:graphic></p:graphicFrame><p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="888" name="Chart"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="0" y="0"/><a:ext cx="1000000" cy="1000000"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"/></a:graphic></p:graphicFrame>"#
    );
    let timing = r#"<p:timing><p:tnLst><p:par><p:cTn id="1" nodeType="tmRoot"><p:childTnLst><p:seq><p:cTn id="2" nodeType="mainSeq"><p:childTnLst><p:par><p:cTn id="3" presetID="1" presetClass="entr" nodeType="clickEffect"><p:childTnLst><p:set><p:cBhvr><p:cTn id="4" dur="500"/><p:tgtEl><p:spTgt spid="777"/></p:tgtEl></p:cBhvr></p:set></p:childTnLst></p:cTn></p:par><p:par><p:cTn id="5" presetID="1" presetClass="entr" nodeType="clickEffect"><p:childTnLst><p:set><p:cBhvr><p:cTn id="6" dur="500"/><p:tgtEl><p:spTgt spid="888"/></p:tgtEl></p:cBhvr></p:set></p:childTnLst></p:cTn></p:par></p:childTnLst></p:cTn></p:seq></p:childTnLst></p:cTn></p:par></p:tnLst></p:timing>"#;
    let patched = format!("{}{ole_frame}{}", &slide_xml[..pic_start], &slide_xml[pic_end..]).replacen("</p:sld>", &format!("{timing}</p:sld>"), 1);
    let mut zw = officina_convert::zip::ZipWriter::new(Vec::new());
    for e in &a.entries {
        let bytes = if e.name == "ppt/slides/slide1.xml" { patched.as_bytes().to_vec() } else { a.read(e).unwrap() };
        zw.add(&e.name, &bytes).unwrap();
    }
    let pkg = zw.finish().unwrap();
    let (mut back, loaded) = pptx::read(&pkg).unwrap();
    assert!(loaded.report.lines().iter().any(|l| l.contains("builds on dropped shapes")), "{:?}", loaded.report.lines());
    let sb = back.slide(0).unwrap();
    assert_eq!(sb.builds.len(), 1);
    assert_eq!(sb.builds[0].shape, sb.shapes[0].id);
}

#[test]
fn oversized_xml_and_table_limits_are_bounded() {
    // Huge ODP table grid/rows clamped with explicit note, never unbounded.
    let mut deck = Deck::new();
    let l = deck.layout_of_kind("blank").unwrap().id;
    let mut s = officina_slides::ops::new_slide(&mut deck, l);
    let id = deck.new_id();
    s.shapes.push(Shape::rect(id, Rect::new(0, 0, 1_000_000, 1_000_000), Fill::Solid(Color::rgb(0x112233))));
    deck.push_slide(s);
    let odp_bytes = odp::write(&mut deck, Vec::new()).unwrap();
    let a = officina_convert::zip::Archive::open(&odp_bytes).unwrap();
    let content = String::from_utf8(a.read_name("content.xml").unwrap().unwrap()).unwrap();
    let tbl = r#"<draw:frame svg:x="1cm" svg:y="1cm" svg:width="10cm" svg:height="5cm"><table:table><table:table-column table:number-columns-repeated="999999"/><table:table-row><table:table-cell><text:p>ok</text:p></table:table-cell></table:table-row></table:table></draw:frame>"#;
    let patched = content.replacen("</draw:page>", &format!("{tbl}</draw:page>"), 1);
    let mut zw = officina_convert::zip::ZipWriter::new(Vec::new());
    for e in &a.entries {
        let data = if e.name == "content.xml" { patched.as_bytes().to_vec() } else { a.read(e).unwrap() };
        zw.add(&e.name, &data).unwrap();
    }
    let (_, loaded) = odp::read(&zw.finish().unwrap()).unwrap();
    assert!(loaded.report.lines().iter().any(|l| l.contains("large tables trimmed to the limit")), "{:?}", loaded.report.lines());

    // PPTX bounds: table cols>256/rows>1000 trimmed with note, gradient stops capped at 64, builds capped at 4096.
    let pptx_bytes = pptx::write(&mut deck, Vec::new()).unwrap();
    let pa = officina_convert::zip::Archive::open(&pptx_bytes).unwrap();
    let sxml = String::from_utf8(pa.read_name("ppt/slides/slide1.xml").unwrap().unwrap()).unwrap();
    let mut cols = String::new();
    for _ in 0..270 {
        cols.push_str(r#"<a:gridCol w="10000"/>"#);
    }
    let mut rows = String::new();
    for _ in 0..1010 {
        rows.push_str(r#"<a:tr h="10000"><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>x</a:t></a:r></a:p></a:txBody></a:tc></a:tr>"#);
    }
    let pptx_tbl = format!(
        r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="50" name="BigTbl"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="0" y="0"/><a:ext cx="1000000" cy="1000000"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tblGrid>{cols}</a:tblGrid>{rows}</a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#
    );
    let mut stops = String::new();
    for i in 0..80 {
        stops.push_str(&format!(r#"<a:gs pos="{}"><a:srgbClr val="112233"/></a:gs>"#, i * 1000));
    }
    let grad_sp = format!(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="51" name="Grad"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="500000" cy="500000"/></a:xfrm><a:prstGeom prst="rect"/><a:gradFill><a:gsLst>{stops}</a:gsLst></a:gradFill></p:spPr></p:sp>"#
    );
    let mut builds = String::new();
    for k in 0..4120 {
        let tid = 10 + k * 2;
        builds.push_str(&format!(
            r#"<p:par><p:cTn id="{tid}" presetID="1" presetClass="entr" nodeType="clickEffect"><p:childTnLst><p:set><p:cBhvr><p:cTn id="{}" dur="500"/><p:tgtEl><p:spTgt spid="51"/></p:tgtEl></p:cBhvr></p:set></p:childTnLst></p:cTn></p:par>"#,
            tid + 1
        ));
    }
    let timing = format!(
        r#"<p:timing><p:tnLst><p:par><p:cTn id="1" nodeType="tmRoot"><p:childTnLst><p:seq><p:cTn id="2" nodeType="mainSeq"><p:childTnLst>{builds}</p:childTnLst></p:cTn></p:seq></p:childTnLst></p:cTn></p:par></p:tnLst></p:timing>"#
    );
    let patched_s = sxml
        .replacen("</p:spTree>", &format!("{pptx_tbl}{grad_sp}</p:spTree>"), 1)
        .replacen("</p:sld>", &format!("{timing}</p:sld>"), 1);
    let mut zw2 = officina_convert::zip::ZipWriter::new(Vec::new());
    for e in &pa.entries {
        let data = if e.name == "ppt/slides/slide1.xml" { patched_s.as_bytes().to_vec() } else { pa.read(e).unwrap() };
        zw2.add(&e.name, &data).unwrap();
    }
    let (mut p_back, p_loaded) = pptx::read(&zw2.finish().unwrap()).unwrap();
    assert!(p_loaded.report.lines().iter().any(|l| l.contains("large tables trimmed to the limit")), "{:?}", p_loaded.report.lines());
    let sl = p_back.slide(0).unwrap();
    assert_eq!(sl.builds.len(), 4096);
    let grad = sl.shapes.iter().find(|sh| sh.name.as_ref() == "Grad").unwrap();
    match &grad.kind {
        ShapeKind::Geom { fill: Some(Fill::Gradient { stops, .. }), .. } => assert_eq!(stops.len(), 64),
        other => panic!("expected gradient shape, got {other:?}"),
    }

    // PPTX MAX_XML_BYTES (> 128 MiB uncompressed XML part under ZIP ratio guard) is refused cleanly.
    let mut big_xml = Vec::with_capacity((128 << 20) + 1024);
    big_xml.extend_from_slice(b"<!--");
    let mut state: u32 = 0x1234_5678;
    for _ in 0..300_000 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        big_xml.push(b'a' + (state % 26) as u8);
    }
    big_xml.resize((128 << 20) + 512, b' ');
    big_xml.extend_from_slice(b"--><p:sld/>");
    let mut zw3 = officina_convert::zip::ZipWriter::new(Vec::new());
    for e in &pa.entries {
        if e.name == "ppt/slides/slide1.xml" {
            zw3.add(&e.name, &big_xml).unwrap();
        } else {
            zw3.add(&e.name, &pa.read(e).unwrap()).unwrap();
        }
    }
    let err = pptx::read(&zw3.finish().unwrap()).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("XML limit"), "unexpected error: {msg}");
}

#[test]
fn slides_round2_fidelity_and_bounds() {
    use officina_convert::{odp, ppt, pptx};
    use officina_slides::model::*;
    use officina_slides::ops::new_slide;

    // 1. ODP exports inherited placeholder rot and flip_h from layout (would export rot=0 before fix).
    let mut deck = Deck::new();
    let lid = deck.layout_of_kind("obj").unwrap().id;
    let body = deck.layouts.iter_mut().find(|l| l.id == lid).unwrap().shapes.iter_mut().find(|s| s.ph.is_some_and(|p| p.kind == PhKind::Body)).unwrap();
    body.rot = 5_400_000;
    body.flip_h = true;
    let mut sl = new_slide(&mut deck, lid);
    if let Some(b) = sl.shapes.iter_mut().find(|s| s.ph.is_some_and(|p| p.kind == PhKind::Body)) {
        if let Some(t) = b.text_mut() {
            *t = TextBody::plain("Rotated placeholder");
        }
    }
    sl.notes = Some(TextBody::plain("Notes via idx1"));
    deck.push_slide(sl);
    let odp_bytes = odp::write(&mut deck, Vec::new()).unwrap();
    let (mut odp_back, _) = odp::read(&odp_bytes).unwrap();
    let back_body = odp_back.slide(0).unwrap().shapes.iter().find(|s| s.text().is_some_and(|t| t.text().contains("Rotated placeholder"))).unwrap();
    assert_eq!(back_body.rot, 5_400_000, "inherited layout rotation must export to ODP");
    assert!(back_body.flip_h, "inherited layout flip_h must export to ODP");

    // 2. PPTX custom geometry path count bound + a:ea font fallback + notes idx=1 without type.
    let base_pptx = pptx::write(&mut deck, Vec::new()).unwrap();
    let pa = officina_convert::zip::Archive::open(&base_pptx).unwrap();
    let s1 = pa.find("ppt/slides/slide1.xml").unwrap();
    let mut sxml = String::from_utf8(pa.read(s1).unwrap()).unwrap();
    let mut extra_paths = String::new();
    for _ in 0..1050 {
        extra_paths.push_str(r#"<a:path w="100" h="100"><a:moveTo><a:pt x="0" y="0"/></a:moveTo><a:lnTo><a:pt x="100" y="100"/></a:lnTo><a:close/></a:path>"#);
    }
    let cust_sp = format!(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="90" name="ManyPaths"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="100000" cy="100000"/></a:xfrm><a:custGeom><a:pathLst>{extra_paths}</a:pathLst></a:custGeom></p:spPr><p:txBody><a:bodyPr/><a:p><a:r><a:rPr><a:ea typeface="Noto Sans CJK JP"/></a:rPr><a:t>CJK</a:t></a:r></a:p></p:txBody></p:sp>"#
    );
    sxml = sxml.replacen("</p:spTree>", &format!("{cust_sp}</p:spTree>"), 1);
    let mut zw = officina_convert::zip::ZipWriter::new(Vec::new());
    for e in &pa.entries {
        let data = if e.name == "ppt/slides/slide1.xml" {
            sxml.as_bytes().to_vec()
        } else if e.name.starts_with("ppt/notesSlides/notesSlide") {
            let nxml = String::from_utf8(pa.read(e).unwrap()).unwrap().replace(r#"type="body""#, "");
            nxml.into_bytes()
        } else {
            pa.read(e).unwrap()
        };
        zw.add(&e.name, &data).unwrap();
    }
    let (mut p_back, p_loaded) = pptx::read(&zw.finish().unwrap()).unwrap();
    assert!(p_loaded.report.lines().iter().any(|l| l.contains("custom geometry paths past the limit")), "{:?}", p_loaded.report.lines());
    let cust = p_back.slide(0).unwrap().shapes.iter().find(|s| s.name.as_ref() == "ManyPaths").unwrap();
    let ShapeKind::Geom { geom: Some(Geom::Custom(paths)), text: Some(tb), .. } = &cust.kind else { panic!("expected custom geom") };
    assert_eq!(paths.len(), 1024);
    assert_eq!(tb.doc.attrs.get(tb.doc.para(0).unwrap().runs[0].1).family.as_deref(), Some("Noto Sans CJK JP"));
    assert_eq!(p_back.slide(0).unwrap().notes.as_ref().map(|n| n.text()).as_deref(), Some("Notes via idx1"));

    // 3. ppt::text truncated payloads never panic or read out of bounds.
    let mut bad = vec![0u8; 8];
    bad[0..4].copy_from_slice(&(1u32 << 24).to_le_bytes());
    assert!(ppt::text::style9(&bad[..5]).is_empty());
    assert!(ppt::text::master_style(&[1], 5).is_empty());
}

#[test]
fn slides_round3_inheritance_and_bounds() {
    use officina_convert::{odp, ppt, pptx};
    use officina_slides::model::*;
    use officina_slides::ops::new_slide;

    // 1. Round-trip color_map, per-master theme, default_style, and chrome across PPTX & ODP.
    let mut deck = Deck::new();
    deck.default_style = vec![LevelStyle { chars: officina_text::model::CharAttrs { size: Some(44), ..Default::default() }, ..Default::default() }];
    let mut cmap = DEFAULT_COLOR_MAP;
    cmap[Slot::Lt1 as usize] = Slot::Dk1;
    cmap[Slot::Dk1 as usize] = Slot::Lt1;
    deck.masters[0].color_map = Some(cmap);

    let mut m2 = deck.masters[0].clone();
    m2.id = deck.new_id();
    m2.theme = Some(Theme { name: "AltTheme".into(), colors: [0x101010, 0xFAFAFA, 0x333333, 0xEEEEEE, 0x00AA44, 0, 0, 0, 0, 0, 0, 0], major: "Georgia".into(), minor: "Helvetica".into() });
    deck.masters.push(m2);
    let m2_id = deck.masters[1].id;
    let mut l2 = deck.layouts[0].clone();
    l2.id = deck.new_id();
    l2.master = m2_id;
    deck.layouts.push(l2);

    let l0_id = deck.layouts[0].id;
    let l2_id = deck.layouts.last().unwrap().id;

    let mut s1 = new_slide(&mut deck, l0_id);
    s1.chrome_show = CHROME_SLIDE_NUM | CHROME_FOOTER;
    s1.chrome_hide = CHROME_DATE;
    s1.footer_text = Some("Deck Footer".into());
    s1.date_text = Some("2026-12-01".into());
    s1.color_map = Some(DEFAULT_COLOR_MAP);
    deck.push_slide(s1);

    let mut s2 = new_slide(&mut deck, l2_id);
    s2.background = Some(Fill::None);
    deck.push_slide(s2);

    let pbytes = pptx::write(&mut deck, Vec::new()).unwrap();
    let (mut pback, _) = pptx::read(&pbytes).unwrap();
    assert_eq!(pback.masters.len(), 2);
    assert_eq!(pback.masters[0].color_map, Some(cmap));
    assert_eq!(pback.masters[1].theme.as_ref().map(|t| t.colors[4]), Some(0x00AA44));
    assert_eq!(pback.default_style.first().and_then(|l| l.chars.size), Some(44));
    assert_eq!(pback.slide(0).unwrap().color_map, Some(DEFAULT_COLOR_MAP));
    assert_eq!(pback.slide(0).unwrap().chrome_show, CHROME_SLIDE_NUM | CHROME_FOOTER);
    assert_eq!(pback.slide(0).unwrap().chrome_hide & (CHROME_DATE | CHROME_HEADER), CHROME_DATE | CHROME_HEADER);

    let obytes = odp::write(&mut deck, Vec::new()).unwrap();
    let (mut oback, _) = odp::read(&obytes).unwrap();
    assert_eq!(oback.slide(0).unwrap().chrome_show, CHROME_SLIDE_NUM | CHROME_FOOTER);
    assert_eq!(oback.slide(0).unwrap().chrome_hide & CHROME_DATE, CHROME_DATE);
    assert_eq!(oback.slide(0).unwrap().footer_text.as_deref(), Some("Deck Footer"));
    assert_eq!(oback.slide(1).unwrap().background, Some(Fill::None));

    // 2. PPTX theme bgRef/fillRef, fontRef idx="major", defPPr, and adversarial bounds.
    let pa = officina_convert::zip::Archive::open(&pbytes).unwrap();
    let s1_xml = String::from_utf8(pa.read_name("ppt/slides/slide1.xml").unwrap().unwrap()).unwrap();
    let mut extras = String::new();
    let mut many_gd = String::new();
    for i in 0..24 {
        let _ = std::fmt::Write::write_fmt(&mut many_gd, format_args!(r#"<a:gd name="adj{i}" fmla="val {}"/>"#, 1000 * i));
    }
    extras.push_str(&format!(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="99999999999" name="StyledBox"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="100000" cy="100000"/></a:xfrm><a:prstGeom prst="roundRect"><a:avLst>{many_gd}</a:avLst></a:prstGeom></p:spPr><p:style><a:lnRef idx="999999999999"><a:schemeClr val="accent1"/></a:lnRef><a:fillRef idx="2"><a:schemeClr val="accent1"/></a:fillRef><a:fontRef idx="major"><a:schemeClr val="lt1"/></a:fontRef></p:style><p:txBody><a:bodyPr/><a:lstStyle><a:defPPr marL="127000"><a:defRPr sz="2200"/></a:defPPr><a:lvl1pPr><a:buChar char="›"/></a:lvl1pPr></a:lstStyle><a:p><a:r><a:t>Major Styled</a:t></a:r></a:p></p:txBody></p:sp>"#
    ));
    let patched_s1 = s1_xml
        .replace("<p:bg>", "<p:removedBg/>")
        .replacen("<p:spTree>", "<p:bg><p:bgRef idx=\"1003\"><a:schemeClr val=\"bg1\"/></p:bgRef></p:bg><p:spTree>", 1)
        .replacen("</p:spTree>", &format!("{extras}</p:spTree>"), 1);
    let mut zw = officina_convert::zip::ZipWriter::new(Vec::new());
    for e in &pa.entries {
        let data = if e.name == "ppt/slides/slide1.xml" { patched_s1.as_bytes().to_vec() } else { pa.read(e).unwrap() };
        zw.add(&e.name, &data).unwrap();
    }
    let (mut pt_back, _) = pptx::read(&zw.finish().unwrap()).unwrap();
    let slide0 = pt_back.slide(0).unwrap();
    assert!(matches!(slide0.background, Some(Fill::Gradient { .. })), "bgRef idx=1003 should resolve theme gradient: {:?}", slide0.background);
    let styled = slide0.shapes.iter().find(|s| s.name.as_ref() == "StyledBox").unwrap();
    match &styled.kind {
        ShapeKind::Geom { geom: Some(Geom::Preset { adj, .. }), fill: Some(Fill::Gradient { .. }), text: Some(t), .. } => {
            assert_eq!(adj.len(), 16, "avLst bounded to MAX_MODS=16");
            assert_eq!(t.levels[0].chars.family.as_deref(), Some("+mj-lt"));
            assert_eq!(t.levels[0].chars.size, Some(44), "defPPr defRPr sz inherited into lvl1pPr");
        }
        other => panic!("expected StyledBox gradient + major font + bounded adj, got {other:?}"),
    }

    // 3. ODP hostile deep text:section recursion + non-contiguous outline levels + >16 modifiers bound.
    let oa = officina_convert::zip::Archive::open(&obytes).unwrap();
    let content = String::from_utf8(oa.read_name("content.xml").unwrap().unwrap()).unwrap();
    let styles = String::from_utf8(oa.read_name("styles.xml").unwrap().unwrap()).unwrap();
    let mut deep_sec = String::new();
    for _ in 0..80 {
        deep_sec.push_str("<text:section>");
    }
    deep_sec.push_str("<text:p>TooDeep</text:p>");
    for _ in 0..80 {
        deep_sec.push_str("</text:section>");
    }
    let mod_str = (0..30).map(|i| i.to_string()).collect::<Vec<_>>().join(" ");
    let bad_shape = format!(r#"<draw:custom-shape svg:x="1cm" svg:y="1cm" svg:width="5cm" svg:height="3cm"><draw:enhanced-geometry draw:type="ooxml-rect" draw:modifiers="{mod_str}"/><draw:text-box>{deep_sec}</draw:text-box></draw:custom-shape>"#);
    let patched_content = content.replacen("</draw:page>", &format!("{bad_shape}</draw:page>"), 1);
    let patched_styles = styles.replace("-outline2\"", "-outline_skip\"");
    let mut ozw = officina_convert::zip::ZipWriter::new(Vec::new());
    for e in &oa.entries {
        let data = if e.name == "content.xml" {
            patched_content.as_bytes().to_vec()
        } else if e.name == "styles.xml" {
            patched_styles.as_bytes().to_vec()
        } else {
            oa.read(e).unwrap()
        };
        if e.name == "mimetype" {
            ozw.add_stored(&e.name, &data).unwrap();
        } else {
            ozw.add(&e.name, &data).unwrap();
        }
    }
    let (mut o_adv, _) = odp::read(&ozw.finish().unwrap()).unwrap();
    if let Some(last_s) = o_adv.slide(0).unwrap().shapes.last() {
        if let ShapeKind::Geom { geom: Some(Geom::Preset { adj, .. }), text: Some(t), .. } = &last_s.kind {
            assert_eq!(adj.len(), 16, "odp modifiers bounded to 16");
            assert!(!t.text().contains("TooDeep"), "recursion > 64 clipped cleanly");
        }
    }
    assert!(o_adv.masters[0].body_style.len() >= 3, "non-contiguous outline3 still read after missing outline2");

    // 4. Built-in PPT sample still translates cleanly.
    let ppt_bytes = ppt::sample::deck(None);
    let (ppt_deck, _) = ppt::read(&ppt_bytes, None).unwrap();
    assert!(ppt_deck.slide_count() >= 1);
}

#[test]
fn odp_adjacent_and_repeated_chrome_tokens() {
    use officina_slides::ops::new_slide;

    let mut deck = Deck::new();
    let lay_id = deck.layouts[0].id;
    let mut slide = new_slide(&mut deck, lay_id);

    let samples = [
        ("‹footer›‹date›", "<presentation:footer/><presentation:date-time/>"),
        ("‹date›‹footer›", "<presentation:date-time/><presentation:footer/>"),
        ("‹#›‹header›", "<text:page-number>&lt;number&gt;</text:page-number><presentation:header/>"),
        ("‹footer›‹#›", "<presentation:footer/><text:page-number>&lt;number&gt;</text:page-number>"),
        ("‹footer›‹footer›", "<presentation:footer/><presentation:footer/>"),
        (
            "A‹date›‹#›‹header›‹footer›B",
            "A<presentation:date-time/><text:page-number>&lt;number&gt;</text:page-number><presentation:header/><presentation:footer/>B",
        ),
    ];

    for (i, (text, _)) in samples.iter().enumerate() {
        let id = deck.new_id();
        let shape = Shape::new(
            id,
            Rect::new(100_000, 100_000 + (i as i64) * 400_000, 4_000_000, 300_000),
            ShapeKind::Geom {
                geom: Some(Geom::preset("rect")),
                fill: None,
                line: None,
                text: Some(TextBody::plain(text)),
            },
        );
        slide.shapes.push(shape);
    }
    deck.push_slide(slide);

    let obytes = odp::write(&mut deck, Vec::new()).unwrap();
    let oa = officina_convert::zip::Archive::open(&obytes).unwrap();
    let content = String::from_utf8(oa.read_name("content.xml").unwrap().unwrap()).unwrap();
    for (text, expected_xml) in &samples {
        assert!(
            content.contains(expected_xml),
            "expected '{expected_xml}' in content.xml for '{text}'; content={content}"
        );
    }

    let (mut back, _) = odp::read(&obytes).unwrap();
    let back_slide = back.slide(0).unwrap();
    for (text, _) in &samples {
        assert!(
            back_slide.shapes.iter().any(|s| s.text().is_some_and(|t| t.text() == *text)),
            "round-trip missing exact text '{text}'"
        );
    }
}
