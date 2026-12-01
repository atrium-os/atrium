//! Deterministic presenting benchmark: measures Audience + Presenter render
//! and Pergola tree-diff latency across a multi-slide deck with shapes,
//! gradients, text, notes, builds, and transitions.
//!
//!   cargo run --release --example present_bench

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use atrium_slides::present::{old_on_top, Audience, Presenter, Stage};
use officina_slides::model::*;
use officina_slides::ops::new_slide;
use officina_slides::show::Go;
use officina_text::layout::FixedFonts;
use pergola::App;

fn build_deck(slides_n: usize) -> Deck {
    let mut deck = Deck::new();
    let (w, h) = deck.size;
    let title = deck.layout_of_kind("title").or_else(|| deck.layout_of_kind("obj")).map(|l| l.id).expect("layout");
    let obj = deck.layout_of_kind("obj").map(|l| l.id).unwrap_or(title);
    let transitions = [
        TransitionKind::Push(Dir::Left),
        TransitionKind::Fade,
        TransitionKind::Wipe(Dir::Right),
        TransitionKind::Cover(Dir::Up),
        TransitionKind::Uncover(Dir::Left),
        TransitionKind::Split { vertical: true, out: true },
        TransitionKind::Zoom { out: false },
    ];
    let effects = [
        Effect::FlyIn(Dir::Left),
        Effect::Fade,
        Effect::Zoom,
        Effect::Wipe(Dir::Right),
        Effect::Appear,
        Effect::FadeOut,
    ];
    let presets = ["roundRect", "ellipse", "triangle", "star5", "rightArrow", "hexagon"];
    let colours = [0x2F6FDB, 0xE0533D, 0x2DA44E, 0xBF8700, 0x7A4988, 0x0F766E];
    for i in 0..slides_n {
        let mut s = new_slide(&mut deck, if i == 0 { title } else { obj });
        if let Some(t) = s.shapes.iter_mut().find(|x| x.ph.is_some()).and_then(|x| x.text_mut()) {
            *t = TextBody::plain(&format!("Slide {}: Presenting Performance & Transitions", i + 1));
        }
        s.shapes.retain(|x| x.ph.is_none() || x.text().is_some_and(|t| !t.text().is_empty()));
        for k in 0..48usize {
            let id = deck.new_id();
            let col = k % 8;
            let row = k / 8;
            let sw = w / 11;
            let sh_h = h / 10;
            let x = w / 18 + col as i64 * (sw + w / 50);
            let y = h / 5 + row as i64 * (sh_h + h / 40);
            let fill = if k % 2 == 0 {
                Fill::Gradient {
                    angle: ((i * 30 + k * 15) % 360) as i32 * 60_000,
                    radial: false,
                    stops: vec![
                        GradientStop { pos: 0, color: Color::rgb(colours[k % colours.len()]) },
                        GradientStop { pos: 100_000, color: Color::rgb(colours[(k + 2) % colours.len()]) },
                    ],
                }
            } else {
                Fill::Solid(Color::rgb(colours[(i + k) % colours.len()]))
            };
            let preset = presets[k % presets.len()];
            let text = if k % 3 == 0 {
                Some(TextBody::plain(&format!("Item {} — alpha beta gamma delta", k + 1)))
            } else {
                None
            };
            let mut sh = Shape::new(
                id,
                Rect::new(x, y, sw, sh_h),
                ShapeKind::Geom {
                    geom: Some(Geom::preset(preset)),
                    fill: Some(fill),
                    line: Some(Stroke::solid(Color::rgb(0x1E293B), 19050)),
                    text,
                },
            );
            sh.name = format!("Shape {id}").into();
            s.shapes.push(sh);
            if k < 4 {
                let trigger = if k == 0 { Trigger::OnClick } else { Trigger::AfterPrevious };
                s.builds.push(Build {
                    shape: id,
                    effect: effects[(i + k) % effects.len()],
                    trigger,
                    ms: 400,
                    delay_ms: 0,
                    by_paragraph: false,
                });
            }
        }
        s.transition = if i == 0 {
            None
        } else {
            Some(Transition {
                kind: transitions[i % transitions.len()],
                ms: 600,
                on_click: true,
                after_ms: None,
            })
        };
        s.notes = Some(TextBody::plain(&format!(
            "Speaker notes for slide {}: explain architecture, walk through the four build elements, highlight latency measurements and next step.",
            i + 1
        )));
        deck.push_slide(s);
    }
    deck
}

fn main() {
    let deck = build_deck(12);
    if std::env::args().nth(1).as_deref() == Some("--write") {
        let out = std::env::args().nth(2).unwrap_or_else(|| "/private/tmp/stress.oslides".into());
        let doc = atrium_slides::doc::Doc::from_deck(deck, "stress.oslides");
        let f = std::fs::File::create(&out).expect("create");
        doc.write_native(f).expect("write");
        println!("wrote {out}");
        return;
    }
    let fonts = Rc::new(FixedFonts);
    let stage = Rc::new(RefCell::new(Stage::new(deck, 0x51a7_cafe, fonts)));
    {
        let mut st = stage.borrow_mut();
        st.audience = (1280.0, 720.0);
        st.presenter = (1280.0, 720.0);
        st.scale = 2.0;
    }
    let mut aud = App::new(Audience(stage.clone()));
    let mut pres = App::new(Presenter(stage.clone()));

    let mut cold_ms = 0.0f64;
    let mut steady_aud_us: u64 = 0;
    let mut steady_pres_us: u64 = 0;
    let mut worst_steady_step_us: u64 = 0;
    let mut aud_paints: usize = 0;
    let mut pres_paints: usize = 0;
    let mut max_aud_deltas: usize = 0;
    let mut max_pres_deltas: usize = 0;
    let mut step_idx: usize = 0;

    let mut run_go = |go: Go| -> bool {
        let is_cold = step_idx == 0;
        let mut step_aud = 0u64;
        let mut step_pres = 0u64;
        let tick_aud = |app: &mut App<Audience>| -> usize {
            app.invalidate();
            app.tick().len()
        };
        let tick_pres = |app: &mut App<Presenter>| -> usize {
            app.invalidate();
            app.tick().len()
        };
        let keep = match go {
            Go::Stay => return false,
            Go::End => {
                stage.borrow_mut().ended = true;
                let t0 = Instant::now();
                let ad = tick_aud(&mut aud);
                step_aud += t0.elapsed().as_micros() as u64;
                aud_paints += 1;
                max_aud_deltas = max_aud_deltas.max(ad);
                let t1 = Instant::now();
                let pd = tick_pres(&mut pres);
                step_pres += t1.elapsed().as_micros() as u64;
                pres_paints += 1;
                max_pres_deltas = max_pres_deltas.max(pd);
                false
            }
            Go::Back { slide, done } => {
                {
                    let mut st = stage.borrow_mut();
                    st.visible = Some(slide);
                    st.top = Some(slide);
                    st.ended = false;
                    st.done.insert(slide, done);
                    st.resident = {
                        let Stage { show, deck, .. } = &mut *st;
                        show.resident(deck)
                    };
                    st.prepare();
                }
                let t0 = Instant::now();
                let ad = tick_aud(&mut aud);
                step_aud += t0.elapsed().as_micros() as u64;
                aud_paints += 1;
                max_aud_deltas = max_aud_deltas.max(ad);
                let t1 = Instant::now();
                let pd = tick_pres(&mut pres);
                step_pres += t1.elapsed().as_micros() as u64;
                pres_paints += 1;
                max_pres_deltas = max_pres_deltas.max(pd);
                true
            }
            Go::Step { slide, step } => {
                {
                    let mut st = stage.borrow_mut();
                    st.done.insert(slide, step + 1);
                    st.prepare();
                }
                let t0 = Instant::now();
                let ad = tick_aud(&mut aud);
                step_aud += t0.elapsed().as_micros() as u64;
                aud_paints += 1;
                max_aud_deltas = max_aud_deltas.max(ad);
                let t1 = Instant::now();
                let pd = tick_pres(&mut pres);
                step_pres += t1.elapsed().as_micros() as u64;
                pres_paints += 1;
                max_pres_deltas = max_pres_deltas.max(pd);
                true
            }
            Go::Slide { from, to, transition } => {
                {
                    let mut st = stage.borrow_mut();
                    st.ended = false;
                    st.ready(to);
                    st.done.insert(to, 0);
                    if !st.resident.contains(&to) {
                        st.resident.push(to);
                    }
                    let over_old = transition.is_some_and(|t| old_on_top(t.kind));
                    st.top = if over_old { from } else { Some(to) };
                }
                let t0 = Instant::now();
                let ad0 = tick_aud(&mut aud);
                step_aud += t0.elapsed().as_micros() as u64;
                aud_paints += 1;
                max_aud_deltas = max_aud_deltas.max(ad0);

                {
                    let mut st = stage.borrow_mut();
                    st.visible = Some(to);
                    st.done.insert(to, 1);
                    st.resident = {
                        let Stage { show, deck, .. } = &mut *st;
                        show.resident(deck)
                    };
                    st.prepare();
                }
                let t1 = Instant::now();
                let ad1 = tick_aud(&mut aud);
                step_aud += t1.elapsed().as_micros() as u64;
                aud_paints += 1;
                max_aud_deltas = max_aud_deltas.max(ad1);

                let t2 = Instant::now();
                let pd = tick_pres(&mut pres);
                step_pres += t2.elapsed().as_micros() as u64;
                pres_paints += 1;
                max_pres_deltas = max_pres_deltas.max(pd);
                true
            }
        };
        if is_cold {
            cold_ms = (step_aud + step_pres) as f64 / 1000.0;
        } else {
            steady_aud_us += step_aud;
            steady_pres_us += step_pres;
            worst_steady_step_us = worst_steady_step_us.max(step_aud + step_pres);
        }
        step_idx += 1;
        keep
    };

    let start = {
        let mut st = stage.borrow_mut();
        let Stage { show, deck, .. } = &mut *st;
        show.start(deck, 0)
    };
    let mut keep_going = run_go(start);
    while keep_going {
        let next = {
            let mut st = stage.borrow_mut();
            let Stage { show, deck, .. } = &mut *st;
            show.next(deck)
        };
        keep_going = run_go(next);
    }
    // Also exercise repeated steady-state repaints (such as the 1s presenter
    // clock/elapsed timer and idle/video/decode ticks) across 10 repaints.
    for _ in 0..10 {
        let t0 = Instant::now();
        aud.invalidate();
        let _ = aud.tick();
        let au = t0.elapsed().as_micros() as u64;
        let t1 = Instant::now();
        pres.invalidate();
        let _ = pres.tick();
        let pu = t1.elapsed().as_micros() as u64;
        steady_aud_us += au;
        steady_pres_us += pu;
        aud_paints += 1;
        pres_paints += 1;
        worst_steady_step_us = worst_steady_step_us.max(au + pu);
    }

    println!(
        "present_bench: steps={} cold_ms={:.2} steady_aud_ms={:.2} steady_pres_ms={:.2} steady_total_ms={:.2} worst_steady_step_ms={:.2} aud_paints={} pres_paints={} max_aud_deltas={} max_pres_deltas={} aud_nodes={} pres_nodes={}",
        step_idx,
        cold_ms,
        steady_aud_us as f64 / 1000.0,
        steady_pres_us as f64 / 1000.0,
        (steady_aud_us + steady_pres_us) as f64 / 1000.0,
        worst_steady_step_us as f64 / 1000.0,
        aud_paints,
        pres_paints,
        max_aud_deltas,
        max_pres_deltas,
        aud.tree().len(),
        pres.tree().len(),
    );
}
