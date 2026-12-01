//! O6a gates (docs/spec/officina.md §16.33): inheritance, theme colours,
//! drawing, ops and their inverses, the native file read lazily, the journal.

use std::sync::Arc;

use officina_core::history::{History, Op};
use officina_slides::draw::{draw_slide, DrawItem, Notes};
use officina_slides::model::*;
use officina_slides::native::{self, decode_record, encode_record};
use officina_slides::ops::{new_slide, DeckOp, Target, NOTES};
use officina_slides::resolve::{color, resolve, Owner};
use officina_text::layout::FixedFonts;
use officina_text::ops::{Fragment, TextOp};
use officina_text::paint::Item;

fn deck_with(n: usize) -> Deck {
    let mut d = Deck::new();
    let title = d.layout_of_kind("title").unwrap().id;
    let obj = d.layout_of_kind("obj").unwrap().id;
    for i in 0..n {
        let mut s = new_slide(&mut d, if i == 0 { title } else { obj });
        for sh in s.shapes.iter_mut() {
            let t = match sh.ph.unwrap().kind {
                PhKind::CtrTitle | PhKind::Title => format!("Slide {}", i + 1),
                _ => format!("First point {i}\n\tA detail\nSecond point"),
            };
            set_plain(&mut sh.text_mut().unwrap().doc, &t);
        }
        d.push_slide(s);
    }
    d
}

fn bytes(d: &Deck) -> Vec<u8> {
    native::save_to_vec(d)
}

/// The deck's content (not its id watermark, which undo never takes back).
fn content(d: &mut Deck) -> (usize, Vec<Slide>, Vec<Master>, Vec<Layout>, Theme, (i64, i64)) {
    let slides = (0..d.slide_count()).map(|i| d.slide(i).unwrap().clone()).collect();
    (d.slide_count(), slides, d.masters.clone(), d.layouts.clone(), d.theme.clone(), d.size)
}

fn texts(items: &[DrawItem]) -> Vec<String> {
    let mut v = Vec::new();
    for it in items {
        if let DrawItem::Text { items, .. } = it {
            let s: String = items.iter().filter_map(|i| if let Item::Glyphs(g) = i { Some(g.text.as_str()) } else { None }).collect::<Vec<_>>().join("|");
            v.push(s);
        }
    }
    v
}

#[test]
fn placeholders_inherit_from_layout_and_master() {
    let mut d = deck_with(2);
    let lid = d.slide(1).unwrap().layout;
    let s = d.slide(1).unwrap().clone();
    let title = s.shapes.iter().find(|x| x.ph.unwrap().kind == PhKind::Title).unwrap();
    let body = s.shapes.iter().find(|x| x.ph.unwrap().kind == PhKind::Body).unwrap();
    let rt = resolve(&d, Owner::Slide(lid), title);
    let rb = resolve(&d, Owner::Slide(lid), body);
    // Frames from the layout; title text style from the master (44 pt, the
    // theme's heading font), body levels with bullets and indents.
    assert_eq!(rt.frame, Rect::new(838_200, 365_125, 10_515_600, 1_325_563));
    assert_eq!(rb.frame, Rect::new(838_200, 1_825_625, 10_515_600, 4_351_338));
    assert_eq!(rt.levels[0].chars.size, Some(88));
    assert_eq!(rt.levels[0].chars.family.as_deref(), Some("+mj-lt"));
    assert_eq!(rb.levels[0].chars.size, Some(56));
    assert_eq!(rb.levels[1].chars.size, Some(48));
    assert!(matches!(rb.levels[0].bullet, Some(Bullet::Char { ch: '•', .. })));
    assert_eq!(rb.levels[1].para.indent_start, Some(1080));
    // A frame of its own wins; the title slide's centred subtitle has no bullet.
    let mut moved = body.clone();
    moved.frame = Some(Rect::new(1, 2, 3, 4));
    assert_eq!(resolve(&d, Owner::Slide(lid), &moved).frame, Rect::new(1, 2, 3, 4));
    let s0 = d.slide(0).unwrap().clone();
    let sub = s0.shapes.iter().find(|x| x.ph.unwrap().kind == PhKind::SubTitle).unwrap();
    let rs = resolve(&d, Owner::Slide(s0.layout), sub);
    assert_eq!(rs.levels[0].bullet, Some(Bullet::None));
    assert_eq!(rs.levels[0].chars.size, Some(48));
    assert_eq!(rs.levels[0].para.align, Some(officina_text::model::Align::Center));
}

#[test]
fn theme_colours_resolve_and_follow_the_theme() {
    let t = Theme::default();
    assert_eq!(color(&t, &Color::theme(Slot::Accent1)), 0x4472C4FF);
    // accent1 75 % luminance (PowerPoint's "darker 25 %") is 2F5597.
    assert_eq!(color(&t, &Color::theme(Slot::Accent1).with(ColorMod::LumMod(75_000))), 0x2F5597FF);
    // lighter 40 %: lumMod 60000 lumOff 40000 is 8FAADC.
    let near = |a: u32, b: u32| (0..4).all(|k| ((a >> (8 * k)) & 255).abs_diff((b >> (8 * k)) & 255) <= 1);
    assert!(near(color(&t, &Color::theme(Slot::Accent1).with(ColorMod::LumMod(60_000)).with(ColorMod::LumOff(40_000))), 0x8FAADCFF));
    assert_eq!(color(&t, &Color::rgb(0x123456).with(ColorMod::Alpha(50_000))), 0x12345680);
    let mut t2 = t.clone();
    t2.colors[Slot::Accent1 as usize] = 0xFF0000;
    assert_eq!(color(&t2, &Color::theme(Slot::Accent1)), 0xFF0000FF);
}

#[test]
fn slides_draw_with_master_layout_and_own_text() {
    let mut d = deck_with(3);
    let mut n = Notes::default();
    let items = draw_slide(&mut d, 1, &FixedFonts, &mut n).unwrap();
    // The background first, white from the master's lt1.
    match &items[0] {
        DrawItem::Path { fill: Some(officina_slides::draw::Paint::Solid(c)), .. } => assert_eq!(*c, 0xFFFFFFFF),
        x => panic!("{x:?}"),
    }
    let t = texts(&items);
    assert_eq!(t.len(), 2, "{t:?}");
    assert!(t[0].contains("Slide") && t[0].contains('2'), "{t:?}");
    // Bullets before the body's points, the detail indented further.
    assert!(t[1].starts_with('•'), "{t:?}");
    assert!(t[1].contains("First") && t[1].contains("detail"), "{t:?}");
    // A layout placeholder with no slide shape (date) draws nothing.
    assert!(n.unknown_presets.is_empty());
    // Text moves with its frame: the body's first glyph is below the title's.
    let tops: Vec<f64> = items.iter().filter_map(|i| if let DrawItem::Text { xf, .. } = i { Some(xf[5]) } else { None }).collect();
    assert!(tops[1] > tops[0]);
    // A shape of a preset we don't draw is drawn as its box and reported.
    let sid = d.slide_ids().nth(1).unwrap();
    let id = d.new_id();
    let mut s = Shape::rect(id, Rect::new(0, 0, 100_000, 100_000), Fill::Solid(Color::theme(Slot::Accent2)));
    if let ShapeKind::Geom { geom, .. } = &mut s.kind {
        *geom = Some(Geom::preset("notAPreset"));
    }
    DeckOp::InsertShape { target: Target::Slide(sid), group: None, at: 9, shape: Box::new(s) }.apply(&mut d);
    let items = draw_slide(&mut d, 1, &FixedFonts, &mut n).unwrap();
    assert_eq!(n.unknown_presets, vec![Arc::<str>::from("notAPreset")]);
    assert!(items.iter().any(|i| matches!(i, DrawItem::Path { fill: Some(officina_slides::draw::Paint::Solid(0xED7D31FF)), .. })));
}

#[test]
fn wide_numbered_label_reserves_room_before_wrapping() {
    use officina_text::model::{ListKind, ListRef};

    let mut deck = deck_with(2);
    let slide = deck.slide_mut(1).unwrap();
    let shape = slide.shapes.iter_mut().find(|s| s.ph.is_some_and(|p| p.kind == PhKind::Body)).unwrap();
    let id = shape.id;
    shape.frame = Some(Rect::new(838_200, 1_825_625, 2_540_000, 4_351_338));
    let body = shape.text_mut().unwrap();
    set_plain(&mut body.doc, "Revenue grew again in April");
    body.bullets.push(Bullet::Number { scheme: "arabicPeriod".into(), start: 123 });
    body.doc.blocks.update(0, |block| {
        block.as_para_mut().unwrap().props.list = Some(Some(ListRef { id: 1, kind: ListKind::Numbered, level: 0 }));
    });

    let items = draw_slide(&mut deck, 1, &FixedFonts, &mut Notes::default()).unwrap();
    let runs = items.iter().find_map(|item| match item {
        DrawItem::Text { shape, items, .. } if *shape == id => Some(items),
        _ => None,
    }).unwrap();
    let runs: Vec<_> = runs.iter().filter_map(|item| match item {
        Item::Glyphs(run) => Some(run),
        _ => None,
    }).collect();
    let label = runs[0];
    let first = runs[1];
    assert_eq!(label.text, "123.");
    assert_eq!(label.y, first.y);
    assert!(first.x > label.x + label.glyphs.last().unwrap().x + label.size / 2);
    assert!(runs[2..].iter().any(|run| run.y > first.y));
    assert!(runs[1..].iter().all(|run| run.x == first.x));
}

#[test]
fn groups_map_their_children() {
    let mut d = deck_with(1);
    let sid = d.slide_ids().next().unwrap();
    let a = d.new_id();
    let g = d.new_id();
    let child = Shape::rect(a, Rect::new(100, 100, 100, 100), Fill::Solid(Color::rgb(0x00FF00)));
    let mut group = Shape::new(g, Rect::new(1000, 2000, 2000, 2000), ShapeKind::Group { child: Rect::new(100, 100, 200, 200), shapes: vec![child] });
    group.name = "Group".into();
    DeckOp::InsertShape { target: Target::Slide(sid), group: None, at: 0, shape: Box::new(group) }.apply(&mut d);
    let items = draw_slide(&mut d, 0, &FixedFonts, &mut Notes::default()).unwrap();
    let xf = items.iter().find_map(|i| match i {
        DrawItem::Path { xf, fill: Some(officina_slides::draw::Paint::Solid(0x00FF00FF)), .. } => Some(*xf),
        _ => None,
    });
    let xf = xf.unwrap();
    // The child's box (100..200 in the group's 100..300) is the group's first half.
    assert_eq!(officina_slides::draw::apply(&xf, 0.0, 0.0), (1000.0, 2000.0));
    assert_eq!(officina_slides::draw::apply(&xf, 100.0, 100.0), (2000.0, 3000.0));
}

/// A little random generator (no dependencies).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn random_op(d: &mut Deck, r: &mut Rng) -> DeckOp {
    let n = d.slide_count();
    let pick_slide = |d: &mut Deck, r: &mut Rng| d.slide_ids().nth(r.below(n)).unwrap();
    match r.below(10) {
        0 => {
            let l = d.layouts[r.below(d.layouts.len())].id;
            let s = new_slide(d, l);
            DeckOp::InsertSlide { at: r.below(n + 1), slide: Box::new(s) }
        }
        1 if n > 1 => DeckOp::RemoveSlide { id: pick_slide(d, r) },
        2 => DeckOp::MoveSlide { id: pick_slide(d, r), to: r.below(n) },
        3 => {
            let id = pick_slide(d, r);
            let i = d.slide_index(id).unwrap();
            let mut p = d.slide(i).unwrap().props();
            p.hidden = !p.hidden;
            p.transition = Some(Transition { kind: TransitionKind::Push(Dir::Left), ms: 500, on_click: true, after_ms: None });
            p.notes = Some(TextBody::plain(&format!("notes {}", r.next() % 100)));
            DeckOp::SetSlide { id, props: Box::new(p) }
        }
        4 => {
            let id = pick_slide(d, r);
            let sid = d.new_id();
            let x = r.below(1000) as i64 * 10_000;
            DeckOp::InsertShape { target: Target::Slide(id), group: None, at: r.below(4), shape: Box::new(Shape::rect(sid, Rect::new(x, x, 500_000, 300_000), Fill::Solid(Color::theme(Slot::Accent3)))) }
        }
        5 => {
            let id = pick_slide(d, r);
            let i = d.slide_index(id).unwrap();
            let s = d.slide(i).unwrap();
            if s.shapes.is_empty() {
                return DeckOp::Nop;
            }
            let sh = s.shapes[r.below(s.shapes.len())].id;
            DeckOp::RemoveShape { target: Target::Slide(id), id: sh }
        }
        6 | 7 => {
            let id = pick_slide(d, r);
            let i = d.slide_index(id).unwrap();
            let s = d.slide(i).unwrap();
            let Some(sh) = s.shapes.iter().find(|x| x.text().is_some()) else { return DeckOp::Nop };
            let at = sh.text().unwrap().doc.para(0).unwrap().text.len() as u32;
            DeckOp::Text { target: Target::Slide(id), shape: sh.id, op: TextOp::Splice { block: 0, at, del: 0, ins: Fragment { text: "x".into(), runs: vec![(0, 0)] } } }
        }
        8 => {
            let id = pick_slide(d, r);
            let i = d.slide_index(id).unwrap();
            let s = d.slide(i).unwrap();
            let Some(mut sh) = s.shapes.first().cloned() else { return DeckOp::Nop };
            sh.frame = Some(Rect::new(r.below(100) as i64, 5, 600_000, 400_000));
            sh.rot = 60_000 * r.below(360) as i32;
            DeckOp::SetShape { target: Target::Slide(id), shape: Box::new(sh) }
        }
        _ => {
            let id = pick_slide(d, r);
            let i = d.slide_index(id).unwrap();
            let s = d.slide(i).unwrap();
            if s.notes.is_none() {
                return DeckOp::Nop;
            }
            DeckOp::Text { target: Target::Slide(id), shape: NOTES, op: TextOp::Splice { block: 0, at: 0, del: 0, ins: Fragment { text: "n".into(), runs: vec![(0, 0)] } } }
        }
    }
}

#[test]
fn random_ops_undo_and_redo_exactly() {
    for seed in 1..6u64 {
        let mut d = deck_with(5);
        let start = content(&mut d);
        let mut h = History::new();
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut journal = Vec::new();
        for _ in 0..150 {
            let op = random_op(&mut d, &mut r);
            h.run(&mut d, "op", vec![op.clone()]);
            journal.push(op);
        }
        let end = content(&mut d);
        while h.undo(&mut d).is_some() {}
        assert!(content(&mut d) == start, "seed {seed}: undo all");
        while h.redo(&mut d).is_some() {}
        assert!(content(&mut d) == end, "seed {seed}: redo all");
        let _ = journal;
    }
}

#[test]
fn journal_replays_to_the_same_deck() {
    let mut d = deck_with(4);
    let mut base = native::load(Arc::new(bytes(&d))).unwrap();
    let mut r = Rng(77);
    let mut recs = Vec::new();
    for _ in 0..200 {
        let op = random_op(&mut d, &mut r);
        let _inv = op.clone().apply(&mut d);
        recs.push(encode_record(&d, &op));
    }
    for rec in &recs {
        let op = decode_record(&mut base, rec).unwrap();
        op.apply(&mut base);
    }
    base.load_all().unwrap();
    assert_eq!(bytes(&base), bytes(&d));
}

#[test]
fn native_round_trip_is_exact_and_lazy() {
    let mut d = deck_with(20);
    let png = vec![7u8; 1000];
    let m1 = d.add_media("image/png", &png);
    let m2 = d.add_media("image/png", &png);
    assert_eq!(m1, m2, "the same bytes are one piece");
    let big: Vec<u8> = (0..(native::MEDIA_PIECE + 12345)).map(|i| (i * 31 % 251) as u8).collect();
    let m3 = d.add_media("video/mp4", &big);
    let lone = d.add_media("image/png", b"unused");
    for i in 0..20 {
        let sid = d.slide_ids().nth(i).unwrap();
        let id = d.new_id();
        let pic = Shape::new(id, Rect::new(0, 0, 1000, 1000), ShapeKind::Picture { media: m1, crop: [0; 4], line: None });
        DeckOp::InsertShape { target: Target::Slide(sid), group: None, at: 0, shape: Box::new(pic) }.apply(&mut d);
    }
    let sid = d.slide_ids().next().unwrap();
    let id = d.new_id();
    DeckOp::InsertShape { target: Target::Slide(sid), group: None, at: 0, shape: Box::new(Shape::new(id, Rect::new(0, 0, 10, 10), ShapeKind::Video { media: m3, poster: Some(m1) })) }.apply(&mut d);
    let b = bytes(&d);
    // The logo on 20 slides is stored once; an unused piece not at all.
    assert!(b.len() < 1000 * 2 + big.len() + 200_000, "{}", b.len());
    let mut l = native::load(Arc::new(b.clone())).unwrap();
    assert_eq!(l.slide_count(), 20);
    assert_eq!(l.loaded_count(), 0, "opening reads no slide");
    assert!(l.media(lone).is_none());
    assert_eq!(bytes(&l), b, "saving copies unread slides as they are");
    assert_eq!(*l.media_bytes(m3).unwrap(), big[..]);
    assert_eq!(*l.media_bytes(m1).unwrap(), png[..]);
    let s = l.slide(3).unwrap().clone();
    assert_eq!(l.loaded_count(), 1);
    assert_eq!(s, *d.slide(3).unwrap());
    // A slide read and unchanged goes back to the file; a changed one stays.
    assert!(l.unload_slide(3));
    l.slide_mut(4).unwrap().hidden = true;
    assert!(!l.unload_slide(4));
    // Adding the same bytes to a loaded deck finds the piece in the file.
    assert_eq!(l.add_media("image/png", &png), m1);
    // New ids never collide with the file's.
    let n = l.new_id();
    assert!(n >= d.id_watermark());
}

#[test]
fn previews_are_kept_with_their_pictures() {
    let mut d = deck_with(3);
    let photo: Vec<u8> = (0..50_000u32).map(|i| (i * 7 % 253) as u8).collect();
    let m = d.add_media("image/jpeg", &photo);
    let gone = d.add_media("image/png", b"not used");
    assert_eq!(d.pictures_without_preview(), vec![m, gone]);
    assert!(d.set_preview(m, "image/jpeg", 512, 341, b"small copy"));
    assert!(d.set_preview(gone, "image/png", 10, 10, b"x"));
    assert!(!d.set_preview(m, "image/jpeg", 0, 10, b"x"), "an empty preview");
    let sid = d.slide_ids().next().unwrap();
    let id = d.new_id();
    let pic = Shape::new(id, Rect::new(0, 0, 1000, 1000), ShapeKind::Picture { media: m, crop: [0; 4], line: None });
    DeckOp::InsertShape { target: Target::Slide(sid), group: None, at: 0, shape: Box::new(pic) }.apply(&mut d);
    let b = bytes(&d);
    let l = native::load(Arc::new(b.clone())).unwrap();
    assert_eq!(l.preview(m), Some((512, 341)));
    assert_eq!(&*l.preview_bytes(m).unwrap().unwrap(), b"small copy");
    assert!(l.pictures_without_preview().is_empty(), "the unused picture and its preview are dropped");
    assert_eq!(bytes(&l), b, "saving a read deck copies its previews");
    // A damaged preview table costs the previews only.
    let pos = b.windows(10).position(|w| w == b"small copy").unwrap();
    let mut bad = b.clone();
    bad[pos] ^= 1;
    let l = native::load(Arc::new(bad)).unwrap();
    assert!(l.preview_bytes(m).unwrap().is_err(), "the preview fails its checksum");
    assert_eq!(*l.media_bytes(m).unwrap(), photo[..]);
}

#[test]
fn damage_fails_alone_and_never_panics() {
    let d = deck_with(6);
    let b = bytes(&d);
    let l = native::load(Arc::new(b.clone())).unwrap();
    // Flip a byte inside the third slide's chunk: that slide fails, the rest read.
    let pos = b.windows(7).position(|w| w == b"Slide 3").unwrap();
    let mut bad = b.clone();
    bad[pos] ^= 1;
    let mut l2 = native::load(Arc::new(bad)).unwrap();
    assert!(l2.slide(2).is_err());
    assert!(l2.slide(1).is_ok() && l2.slide(5).is_ok());
    drop(l);
    // Truncations and flips: errors, never panics.
    for n in (0..b.len()).step_by(7) {
        let _ = native::load(Arc::new(b[..n].to_vec()));
    }
    for i in (0..b.len()).step_by(3) {
        let mut x = b.clone();
        x[i] ^= 0x41;
        if let Ok(mut dk) = native::load(Arc::new(x)) {
            for s in 0..dk.slide_count() {
                if dk.slide(s).is_ok() {
                    let _ = draw_slide(&mut dk, s, &FixedFonts, &mut Notes::default());
                }
            }
        }
    }
}

#[test]
fn a_thousand_slide_deck_opens_reading_only_what_it_shows() {
    let d = deck_with(1000);
    let b = bytes(&d);
    let t = std::time::Instant::now();
    let mut l = native::load(Arc::new(b)).unwrap();
    let mut n = Notes::default();
    let items = draw_slide(&mut l, 0, &FixedFonts, &mut n).unwrap();
    let took = t.elapsed();
    assert!(!items.is_empty());
    assert_eq!(l.loaded_count(), 1);
    assert!(took.as_millis() < 1000, "{took:?}");
}

#[test]
fn truncated_backing_chunk_fails_cleanly() {
    let d = deck_with(4);
    let mut b = bytes(&d);
    // Truncating into the container tail refuses to open rather than panicking.
    b.truncate(b.len().saturating_sub(24));
    assert!(native::load(Arc::new(b)).is_err());
}

#[test]
fn placeholder_inherits_rotation_flip_and_ops_work() {
    use officina_slides::ops::{duplicate_slide, reset_placeholder, set_slide_layout};
    use officina_slides::resolve::{self, Owner};

    let mut d = Deck::new();
    let obj_lid = d.layout_of_kind("obj").unwrap().id;
    let two_lid = d.layout_of_kind("twoObj").map_or(d.layouts[0].id, |l| l.id);

    // Give the layout body placeholder non-zero rotation and flip_h, and master body color/rotation fallback.
    if let Some(body) = d.layouts.iter_mut().find(|l| l.id == obj_lid).and_then(|l| l.shapes.iter_mut().find(|s| s.ph.is_some_and(|p| p.kind == PhKind::Body))) {
        body.rot = 5_400_000;
        body.flip_h = true;
    }

    let mut s = new_slide(&mut d, obj_lid);
    let body_id = s.shapes.iter().find(|sh| sh.ph.is_some_and(|p| p.kind == PhKind::Body)).unwrap().id;
    // Slide placeholder with frame=None inherits layout rot & flip_h.
    let res = resolve::resolve(&d, Owner::Slide(obj_lid), s.shapes.iter().find(|sh| sh.id == body_id).unwrap());
    assert_eq!(res.rot, 5_400_000);
    assert!(res.flip_h);
    assert!(!res.flip_v);

    // Build attached to body_id + slide text override + frame override.
    s.builds.push(Build { shape: body_id, effect: Effect::Fade, trigger: Trigger::OnClick, ms: 300, delay_ms: 0, by_paragraph: false });
    if let Some(sh) = s.shapes.iter_mut().find(|sh| sh.id == body_id) {
        sh.frame = Some(Rect::new(100, 100, 200, 200));
        sh.rot = 1_200_000;
        if let Some(t) = sh.text_mut() {
            *t = TextBody::plain("Keep text");
        }
    }
    d.push_slide(s);

    // duplicate_slide remaps builds to the new duplicated shape id instead of dropping them.
    let dup = duplicate_slide(&mut d, 0).unwrap();
    let dup_body = dup.shapes.iter().find(|sh| sh.ph.is_some_and(|p| p.kind == PhKind::Body)).unwrap().id;
    assert_ne!(dup_body, body_id);
    assert_eq!(dup.builds.len(), 1);
    assert_eq!(dup.builds[0].shape, dup_body);

    // reset_placeholder clears frame/rot overrides while keeping text.
    let overridden = d.slide(0).unwrap().shapes.iter().find(|sh| sh.id == body_id).unwrap();
    let reset = reset_placeholder(overridden).unwrap();
    assert_eq!(reset.frame, None);
    assert_eq!(reset.rot, 0);
    assert_eq!(reset.text().unwrap().text(), "Keep text");
    let res_after = resolve::resolve(&d, Owner::Slide(obj_lid), &reset);
    assert_eq!(res_after.rot, 5_400_000);

    // set_slide_layout switches layout and inserts missing non-footer placeholders.
    if two_lid != obj_lid {
        let ops = set_slide_layout(&mut d, 0, two_lid).unwrap();
        assert!(!ops.is_empty());
        for op in ops {
            op.apply(&mut d);
        }
        assert_eq!(d.slide(0).unwrap().layout, two_lid);
    }
}

#[test]
fn round3_theme_scheme_bullets_default_style_chrome_and_prev_from_end() {
    use officina_slides::show::{Go, Show};
    use officina_text::model::{ListKind, ListRef};

    let mut d = Deck::new();
    // 1. Presentation-wide default_style applies to non-placeholder shapes.
    d.default_style = vec![LevelStyle { chars: officina_text::model::CharAttrs { size: Some(50), ..Default::default() }, ..Default::default() }];
    let lid = d.layouts[0].id;
    let mut non_ph = Shape::rect(d.new_id(), Rect::new(100_000, 100_000, 500_000, 500_000), Fill::None);
    non_ph.kind = ShapeKind::Geom { geom: Some(Geom::preset("rect")), fill: Some(Fill::None), line: Some(Stroke::none()), text: Some(TextBody::plain("Plain")) };
    let mut sl = new_slide(&mut d, lid);
    sl.shapes.push(non_ph.clone());
    let resolved_non_ph = officina_slides::resolve::resolve(&d, officina_slides::resolve::Owner::Slide(lid), &non_ph);
    assert_eq!(resolved_non_ph.levels[0].chars.size, Some(50));

    // 2. Second master with its own Theme + swapped ColorMap (`bg1` <-> `tx1`).
    let mut m2 = d.masters[0].clone();
    m2.id = d.new_id();
    m2.theme = Some(Theme { name: "DarkRed".into(), colors: [0x112233, 0xAABBCC, 0x223344, 0xDDEEFF, 0xCC0000, 0, 0, 0, 0, 0, 0, 0], major: "Georgia".into(), minor: "Verdana".into() });
    let mut cmap = DEFAULT_COLOR_MAP;
    cmap[Slot::Lt1 as usize] = Slot::Dk1;
    cmap[Slot::Dk1 as usize] = Slot::Lt1;
    m2.color_map = Some(cmap);
    // Swapped bg1->Dk1 (0x112233) on master m2; set body bullet defaults for bullet inheritance test.
    m2.body_style[0].bullet = Some(Bullet::Char { ch: '•', font: Some("Arial".into()), color: Some(Color::theme(Slot::Accent1)), size_pct: Some(75_000) });
    d.masters.push(m2);
    let m2_id = d.masters[1].id;
    let mut l2 = d.layouts.iter().find(|l| l.kind.as_ref() == "obj").unwrap().clone();
    l2.id = d.new_id();
    l2.master = m2_id;
    d.layouts.push(l2);
    let l2_id = d.layouts.last().unwrap().id;

    // 3. Partial Bullet::Char override keeps parent's color/font/size_pct.
    let mut s_m2 = new_slide(&mut d, l2_id);
    if let Some(b) = s_m2.shapes.iter_mut().find(|x| x.ph.is_some_and(|p| p.kind == PhKind::Body)) {
        let tb = b.text_mut().unwrap();
        set_plain(&mut tb.doc, "Inherited bullet");
        tb.bullets.push(Bullet::Char { ch: '▪', font: None, color: None, size_pct: None });
        tb.doc.blocks.update(0, |blk| {
            blk.as_para_mut().unwrap().props.list = Some(Some(ListRef { id: 1, kind: ListKind::Bullet, level: 0 }));
        });
    }
    // Enable slide number, footer and explicit date chrome placeholders from layout/master.
    s_m2.chrome_show = CHROME_SLIDE_NUM | CHROME_FOOTER | CHROME_DATE;
    s_m2.footer_text = Some("Atrium Footer".into());
    s_m2.date_text = Some("2026-12-01".into());
    d.push_slide(sl); // index 0 (visible)
    d.push_slide(s_m2); // index 1 (on m2)
    let mut hidden_last = new_slide(&mut d, l2_id);
    hidden_last.hidden = true;
    d.push_slide(hidden_last); // index 2 (hidden)

    // Draw slide 1: m2 background (`Slot::Lt1` remapped via cmap -> `Dk1` = 0x112233FF), bullet color (`Accent1` = 0xCC0000FF), and chrome auto-text.
    let items = draw_slide(&mut d, 1, &FixedFonts, &mut Notes::default()).unwrap();
    match &items[0] {
        DrawItem::Path { fill: Some(officina_slides::draw::Paint::Solid(c)), .. } => assert_eq!(*c, 0x112233FF),
        x => panic!("expected m2 mapped background, got {x:?}"),
    }
    let body_text_colors: Vec<u32> = items.iter().filter_map(|it| match it {
        DrawItem::Text { items, .. } => items.iter().find_map(|x| match x {
            officina_text::paint::Item::Glyphs(r) if r.text.starts_with('▪') => Some(r.color),
            _ => None,
        }),
        _ => None,
    }).collect();
    assert_eq!(body_text_colors, vec![0xCC0000]);
    let all_t = texts(&items);
    assert!(all_t.iter().any(|t| t.contains('2')), "slide number: {all_t:?}");
    assert!(all_t.iter().any(|t| t.contains("Atrium Footer")), "footer: {all_t:?}");
    assert!(all_t.iter().any(|t| t.contains("2026-12-01")), "date: {all_t:?}");

    // Slide-level color_map override back to DEFAULT_COLOR_MAP restores lt1 = 0xAABBCC.
    let sid1 = d.slide(1).unwrap().id;
    let mut p = d.slide(1).unwrap().props();
    p.color_map = Some(DEFAULT_COLOR_MAP);
    let op = DeckOp::SetSlide { id: sid1, props: Box::new(p) };
    let rec = native::encode_record(&d, &op);
    let back_op = native::decode_record(&mut d, &rec).unwrap();
    assert!(matches!(&back_op, DeckOp::SetSlide { id, props } if *id == sid1 && props.color_map == Some(DEFAULT_COLOR_MAP)));
    back_op.apply(&mut d);
    let items_ovr = draw_slide(&mut d, 1, &FixedFonts, &mut Notes::default()).unwrap();
    match &items_ovr[0] {
        DrawItem::Path { fill: Some(officina_slides::draw::Paint::Solid(c)), .. } => assert_eq!(*c, 0xAABBCCFF),
        x => panic!("expected slide color_map override, got {x:?}"),
    }

    // Native save/load round-trips default_style, per-master theme/color_map, and slide chrome fields.
    let saved = native::save_to_vec(&d);
    let mut loaded = native::load(Arc::new(saved)).unwrap();
    assert_eq!(loaded.default_style, d.default_style);
    assert_eq!(loaded.masters[1].theme, d.masters[1].theme);
    assert_eq!(loaded.masters[1].color_map, d.masters[1].color_map);
    let ls1 = loaded.slide(1).unwrap();
    assert_eq!(ls1.color_map, Some(DEFAULT_COLOR_MAP));
    assert_eq!(ls1.chrome_show, CHROME_SLIDE_NUM | CHROME_FOOTER | CHROME_DATE);
    assert_eq!(ls1.footer_text.as_deref(), Some("Atrium Footer"));

    // Show::prev from ended skips hidden slides if current slide was hidden since ending.
    let mut sh = Show::new(&d);
    sh.start(&mut d, 1);
    assert_eq!(sh.next(&mut d), Go::End);
    d.slide_mut(1).unwrap().hidden = true;
    assert_eq!(sh.prev(&mut d), Go::Back { slide: 0, done: 1 });
}

#[test]
fn embedded_diagram_round_trips_draws_vectors_and_rejects_malformed() {
    use officina_diagram::model::{
        rgb as drgb, Color as DColor, Connect, Diagram, Fill as DFill, GradientStop as DStop,
        Shape as DShape, ShapeText, Stroke as DStroke, FROM_PART_BEGIN, FROM_PART_END,
        TO_PART_WHOLE_SHAPE,
    };
    use officina_diagram::native::write_diagram;
    use officina_diagram::routing::reroute_connected;

    // Build a multi-shape glued diagram with arrowheads, gradient fill, and text.
    let mut diag = Diagram::new();
    let a_id = diag.alloc_id();
    let b_id = diag.alloc_id();
    let c_id = diag.alloc_id();
    let mut a = DShape::new_rect(a_id, 1.5, 4.0, 2.0, 1.0);
    a.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x44, 0x72, 0xC4))));
    a.text = ShapeText::plain("Ingest");
    let mut b = DShape::new_rect(b_id, 5.5, 4.0, 2.0, 1.0);
    b.style.fill = Some(DFill::Linear {
        angle_deg: 45.0,
        stops: vec![
            DStop { pos: 0.0, color: DColor::Rgba(drgb(0x70, 0xAD, 0x47)) },
            DStop { pos: 1.0, color: DColor::Rgba(drgb(0x38, 0x76, 0x1D)) },
        ],
    });
    b.text = ShapeText::plain("Storage");
    let mut conn = DShape::new_connector(c_id, 2.5, 4.0, 4.5, 4.0);
    let mut cst = conn.style.stroke.unwrap_or_else(DStroke::default);
    cst.end_arrow = 4; // stealth arrowhead
    cst.width_pt = 2.0;
    conn.style.stroke = Some(cst);
    conn.text = ShapeText::plain("Write");
    let pg = &mut diag.pages[0];
    pg.add_shape(a);
    pg.add_shape(b);
    pg.add_shape(conn);
    pg.connects.push(Connect {
        from_sheet: c_id,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: a_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    pg.connects.push(Connect {
        from_sheet: c_id,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: b_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    let _ = reroute_connected(pg, &[a_id, b_id]);
    let odiagram = write_diagram(&diag, None).unwrap();

    // Embed into a Slide, save and reload .oslides, and verify full vector display list.
    let mut deck = Deck::new();
    let layout = deck.layouts[0].id;
    let sid = deck.new_id();
    DeckOp::InsertSlide { at: 0, slide: Box::new(Slide::new(sid, layout)) }.apply(&mut deck);
    let sh_id = deck.new_id();
    let dshape = Shape::diagram(sh_id, Rect::new(914_400, 914_400, 7_315_200, 4_572_000), odiagram.clone(), 0).unwrap();
    DeckOp::InsertShape {
        target: Target::Slide(sid),
        group: None,
        at: 0,
        shape: Box::new(dshape.clone()),
    }
    .apply(&mut deck);

    let saved = native::save_to_vec(&deck);
    let mut reloaded = native::load(Arc::new(saved)).unwrap();
    let rslide = reloaded.slide(0).unwrap();
    assert!(matches!(
        &rslide.shapes[0].kind,
        ShapeKind::Diagram { diagram, .. } if diagram.page_index() == 0 && diagram.bytes() == odiagram.as_slice()
    ));

    let items = draw_slide(&mut reloaded, 0, &FixedFonts, &mut Notes::default()).unwrap();
    // Expect background + 2 boxes + connector shaft + filled arrowhead >= 5 Path items,
    // plus linear gradient Paint and Text items for "Ingest" / "Storage".
    let path_count = items.iter().filter(|it| matches!(it, DrawItem::Path { .. })).count();
    let has_gradient = items.iter().any(|it| {
        matches!(it, DrawItem::Path { fill: Some(officina_slides::draw::Paint::Linear { .. }), .. })
    });
    let all_text = texts(&items);
    assert!(path_count >= 5, "expected vector paths from embedded diagram, got {path_count}");
    assert!(has_gradient, "expected linear gradient lowered from embedded diagram");
    assert!(all_text.iter().any(|t| t.contains("Ingest")), "missing 'Ingest' in {all_text:?}");
    assert!(all_text.iter().any(|t| t.contains("Storage")), "missing 'Storage' in {all_text:?}");

    // Op journal record round-trip for ShapeKind::Diagram.
    let op = DeckOp::InsertShape {
        target: Target::Slide(sid),
        group: None,
        at: 0,
        shape: Box::new(dshape.clone()),
    };
    let rec = native::encode_record(&reloaded, &op);
    let decoded = native::decode_record(&mut reloaded, &rec).unwrap();
    assert!(matches!(
        decoded,
        DeckOp::InsertShape { target: Target::Slide(id), shape, .. }
            if id == sid && shape.as_ref() == &dshape
    ));

    // Malformed .odiagram payloads fail cleanly without panic.
    assert!(EmbeddedDiagram::new(Vec::new(), 0).is_err());
    assert!(EmbeddedDiagram::new(b"not-an-odiagram".to_vec(), 0).is_err());
    assert!(EmbeddedDiagram::new(odiagram.clone(), 5).is_err());
    let mut bad_crc = odiagram;
    bad_crc[24] ^= 0xFF;
    assert!(EmbeddedDiagram::new(bad_crc, 0).is_err());
}
