//! Headless UI tests driving `atrium_diagram::DiagramApp` + `pergola::App` +
//! `pergola::event::Event` via `App::tick()` / `NodeDelta` without `frescod`
//! (`docs/spec/officina-diagram.md` §8, §9 D4).

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use atrium_diagram::app::{Cmd, DiagramApp};
use atrium_diagram::doc::{self, Doc};
use atrium_diagram::files::{self, Format};
use atrium_diagram::inspector;
use atrium_diagram::print::{self, PrintConfig, PrintScaleMode};
use atrium_diagram::stencil_dock::{self, DockAction};
use fresco_protocol::FILL_MAX_COORD;
use officina_convert::launch::ConvertError;
use officina_diagram::model::{
    Connect, GeomRow, GeomSection, Layer, PropType, Shape, ShapeKind, ShapeProperty, ShapeText,
    FROM_PART_BEGIN, FROM_PART_END, TO_PART_CONNECTION_BASE,
};
use officina_diagram::ops::DiagramOp;
use pergola::clipboard::{self, Backend, Error as ClipError, Token};
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::Point;
use pergola::node::{Node, NodeId, NodeTree};
use pergola::text_edit::TextEdit;
use pergola::App;

fn make_app() -> (DiagramApp, App<DiagramApp>) {
    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(Doc::new("Test.odiagram"), dirty.clone(), (1280.0, 800.0));
    let mut app = App::new_with_flag(view.clone(), dirty);
    let deltas = app.tick();
    assert!(!deltas.is_empty(), "initial tick must emit scene deltas");
    (view, app)
}

fn key_down(key: Key, chars: &str, modifiers: Modifiers) -> Event {
    Event::Key {
        kind: KeyEventKind::Down,
        key,
        modifiers,
        chars: chars.into(),
    }
}

fn collect_all_node_ids(tree: &NodeTree) -> Vec<NodeId> {
    fn walk(tree: &NodeTree, id: NodeId, out: &mut Vec<NodeId>) {
        out.push(id);
        for &child in tree.children_of(id) {
            walk(tree, child, out);
        }
    }
    let mut out = Vec::new();
    for root in tree.roots() {
        walk(tree, root, &mut out);
    }
    out
}

fn max_isolate_depth_in_tree(tree: &NodeTree) -> u32 {
    fn walk(tree: &NodeTree, id: NodeId, depth: u32) -> u32 {
        let next = match tree.get(id) {
            Some(Node::Stack { isolate: true, .. }) | Some(Node::Stack { alpha_mask: true, .. }) => {
                depth + 1
            }
            _ => depth,
        };
        let mut best = next;
        for &child in tree.children_of(id) {
            best = best.max(walk(tree, child, next));
        }
        best
    }
    let mut best = 0;
    for root in tree.roots() {
        best = best.max(walk(tree, root, 0));
    }
    best
}

#[test]
fn place_shapes_from_stencil_dock_and_undo() {
    let (view, mut app) = make_app();
    assert!(view.stencils.borrow().len() >= 7, "all 7 clean-room built-in stencil packs present");

    // Place a Flowchart master from the stencil dock.
    view.run_dock_action(DockAction::PlaceMaster {
        pack_idx: 1,
        master_idx: 0,
    });
    let deltas = app.tick();
    assert!(!deltas.is_empty());
    assert_eq!(view.doc.borrow().current_page().unwrap().shapes.len(), 1);
    assert_eq!(view.canvas.borrow().selected.len(), 1);

    // Undo removes the placed shape cleanly in one transaction.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().current_page().unwrap().shapes.len(), 0);
}

#[test]
fn live_preview_drag_escape_cancels_and_pointer_up_commits_single_undo() {
    let (view, mut app) = make_app();
    view.run_dock_action(DockAction::PlaceMaster {
        pack_idx: 0,
        master_idx: 0,
    });
    let _ = app.tick();

    let sid = view.canvas.borrow().selected[0];
    let (orig_x, orig_y, start_pt) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let sh = page.shape(sid).unwrap();
        let cam = view.canvas.borrow().camera;
        let sp = cam.in_to_screen(page.height_in, sh.xform.pin_x, sh.xform.pin_y);
        (sh.xform.pin_x, sh.xform.pin_y, sp)
    };

    // Start drag and move without releasing: LivePreview mutates live without pushing History.
    let edits_before = view.doc.borrow().edits;
    app.handle_event(Event::PointerDown { at: start_pt });
    let _ = app.tick();
    let moved_pt = Point::new(start_pt.x + 80.0, start_pt.y + 40.0);
    app.handle_event(Event::PointerMove { at: moved_pt });
    let _ = app.tick();
    assert!(view.doc.borrow().has_preview());
    assert_eq!(view.doc.borrow().edits, edits_before, "drag preview must not push history");
    let mid_x = view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.pin_x;
    assert!((mid_x - orig_x).abs() > 0.2, "shape should move during live preview");

    // Press Escape: reverts cleanly without disturbing redo stack.
    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.doc.borrow().has_preview());
    assert!(!view.doc.borrow().can_redo());
    let after_esc = view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform;
    assert!((after_esc.pin_x - orig_x).abs() < 1e-6);
    assert!((after_esc.pin_y - orig_y).abs() < 1e-6);

    // Now drag and release PointerUp: commits ONE undoable transaction.
    app.handle_event(Event::PointerDown { at: start_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: moved_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: moved_pt });
    let _ = app.tick();

    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    let moved_x = view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.pin_x;
    assert!((moved_x - orig_x).abs() > 0.2);

    // Single Undo restores exact original coordinates.
    app.handle_event(key_down(
        Key::Char,
        "z",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    let _ = app.tick();
    let undone_x = view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.pin_x;
    assert!((undone_x - orig_x).abs() < 1e-6);
}

#[test]
fn glue_connector_and_move_target_live_reroutes() {
    let (view, mut app) = make_app();
    // Place two boxes at known coordinates.
    let (id_a, id_b) = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let a = Shape::new_rect(10, 1.0, 3.0, 1.5, 1.0);
        let b = Shape::new_rect(11, 5.0, 3.0, 1.5, 1.0);
        doc.run(
            "Add Boxes",
            vec![
                DiagramOp::SetNextId { next_id: 12 },
                DiagramOp::InsertShape {
                    page_id: pid,
                    shape: Box::new(a),
                    parent: None,
                    z_index: 0,
                },
                DiagramOp::InsertShape {
                    page_id: pid,
                    shape: Box::new(b),
                    parent: None,
                    z_index: 1,
                },
            ],
        );
        (10, 11)
    };
    let _ = app.tick();

    // Activate Connector tool via 'c' key and drag from A's East port to B's West port.
    app.handle_event(key_down(Key::Char, "c", Modifiers::default()));
    let _ = app.tick();

    let (port_a, port_b, center_b) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        // East port of A: (2.5, 3.5); West port of B: (5.0, 3.5); Center of B: (5.75, 3.5).
        (
            cam.in_to_screen(page.height_in, 2.5, 3.5),
            cam.in_to_screen(page.height_in, 5.0, 3.5),
            cam.in_to_screen(page.height_in, 5.75, 3.5),
        )
    };

    app.handle_event(Event::PointerDown { at: port_a });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: port_b });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: port_b });
    let _ = app.tick();

    let cid = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert_eq!(page.connects.len(), 2, "both endpoints should glue to A and B");
        let conn = page.shapes.iter().find(|s| s.is_1d).unwrap();
        assert_eq!(page.connects[0].to_sheet, id_a);
        assert_eq!(page.connects[1].to_sheet, id_b);
        conn.id
    };
    let orig_end = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(cid)
        .unwrap()
        .line_1d
        .unwrap();

    // Switch back to Select tool ('v') and drag Shape B upwards and right.
    app.handle_event(key_down(Key::Char, "v", Modifiers::default()));
    let _ = app.tick();
    let new_b = Point::new(center_b.x + 100.0, center_b.y - 80.0);
    app.handle_event(Event::PointerDown { at: center_b });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: new_b });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: new_b });
    let _ = app.tick();

    let rerouted = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(cid)
        .unwrap()
        .line_1d
        .unwrap();
    assert!(
        (rerouted.end_x - orig_end.end_x).abs() > 0.5
            && (rerouted.end_y - orig_end.end_y).abs() > 0.3,
        "connector endpoint must live-reroute when target shape moves: before={orig_end:?} after={rerouted:?}"
    );
}

#[test]
fn inline_text_editing_commits_and_undoes() {
    let (view, mut app) = make_app();
    view.run_cmd(Cmd::InsertRect);
    let _ = app.tick();
    let sid = view.canvas.borrow().selected[0];

    // Press Enter on selected shape to open inline text editor.
    app.handle_event(key_down(Key::Enter, "", Modifiers::default()));
    let _ = app.tick();
    assert!(view.canvas.borrow().text_edit.is_some());

    // Type "HelloX", Backspace -> "Hello", Ctrl+B bold, Enter to commit.
    for ch in ["H", "e", "l", "l", "o", "X"] {
        app.handle_event(key_down(Key::Char, ch, Modifiers::default()));
    }
    app.handle_event(key_down(Key::Backspace, "", Modifiers::default()));
    app.handle_event(key_down(
        Key::Char,
        "b",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    app.handle_event(key_down(Key::Enter, "", Modifiers::default()));
    let _ = app.tick();

    assert!(view.canvas.borrow().text_edit.is_none());
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(sid).unwrap();
        assert_eq!(sh.text.plain_string(), "Hello");
        assert!(sh.text.char_styles[0].bold);
    }

    // Undo restores empty text.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .text
            .plain_string(),
        ""
    );
}

#[test]
fn zoom_10_to_800_enforces_fill_max_coord_and_isolate_depth() {
    let (view, mut app) = make_app();

    // Add a giant 120-inch shape (8,640 pt -> 92,160 px at 800% zoom!) AND
    // 8 deeply nested translucent groups (opacity = 0.85) to stress Rule 2 & Rule 3!
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut ops = Vec::new();
        let giant = Shape::new_rect(100, 0.0, 0.0, 120.0, 80.0);
        ops.push(DiagramOp::InsertShape {
            page_id: pid,
            shape: Box::new(giant),
            parent: None,
            z_index: 0,
        });
        let mut parent = None;
        for depth in 0..8u32 {
            let gid = 200 + depth;
            let mut g = Shape::new_rect(gid, 1.0, 1.0, 4.0, 3.0);
            g.kind = if depth < 7 {
                ShapeKind::Group
            } else {
                ShapeKind::Shape
            };
            g.style.opacity = Some(0.85);
            ops.push(DiagramOp::InsertShape {
                page_id: pid,
                shape: Box::new(g),
                parent,
                z_index: 0,
            });
            parent = Some(gid);
        }
        ops.push(DiagramOp::SetNextId { next_id: 300 });
        doc.run("Stress Giant & Deep Opacity", ops);
    }

    for zoom in [0.10, 0.25, 0.50, 1.0, 2.0, 4.0, 8.0] {
        view.set_zoom(zoom);
        let _ = app.tick();

        let stats = view.last_stats.get();
        assert!(
            stats.max_isolate_depth <= 3,
            "zoom={zoom}: isolate depth {} must stay <= 3 (< ISOLATE_DEPTH = 4)",
            stats.max_isolate_depth
        );
        assert!(
            stats.flattened_groups >= 4,
            "zoom={zoom}: excess nested groups should flatten into leaf alpha (flattened={})",
            stats.flattened_groups
        );
        assert!(
            stats.grid_fills <= 2,
            "zoom={zoom}: adaptive snap grid must batch into 1-2 FillParams (got {})",
            stats.grid_fills
        );

        let tree_iso_depth = max_isolate_depth_in_tree(app.tree());
        assert!(
            tree_iso_depth <= 3,
            "zoom={zoom}: NodeTree actual isolate/mask depth {tree_iso_depth} exceeded 3"
        );

        let mut fill_count = 0usize;
        for id in collect_all_node_ids(app.tree()) {
            if let Some(Node::Fill(fp)) = app.tree().get(id) {
                fill_count += 1;
                fp.validate()
                    .unwrap_or_else(|e| panic!("zoom={zoom}: FillParams failed validate: {e:?}"));
                for &[x, y] in &fp.points {
                    assert!(
                        x.is_finite()
                            && y.is_finite()
                            && x.abs() <= FILL_MAX_COORD
                            && y.abs() <= FILL_MAX_COORD,
                        "zoom={zoom}: FillParams point ({x}, {y}) exceeded ±FILL_MAX_COORD ({FILL_MAX_COORD})"
                    );
                }
            }
        }
        assert!(fill_count > 0, "zoom={zoom}: expected rendered fills");
    }
}

struct MockClipboard {
    store: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl Backend for MockClipboard {
    fn set(
        &mut self,
        _token: Token,
        formats: &[(&str, &[u8])],
        _sensitive: bool,
    ) -> Result<(), ClipError> {
        let mut g = self.store.lock().unwrap();
        g.clear();
        for &(mime, data) in formats {
            g.insert(mime.to_string(), data.to_vec());
        }
        Ok(())
    }

    fn get(&mut self, _token: Token, accept: &[&str]) -> Result<Option<(String, Vec<u8>)>, ClipError> {
        let g = self.store.lock().unwrap();
        for &mime in accept {
            if let Some(data) = g.get(mime) {
                return Ok(Some((mime.to_string(), data.clone())));
            }
        }
        Ok(None)
    }

    fn drop_get(
        &mut self,
        _token: Token,
        _accept: &[&str],
    ) -> Result<Option<(String, Vec<u8>)>, ClipError> {
        Ok(None)
    }
}

#[test]
fn copy_paste_publishes_all_formats_and_rebinds_internal_glue() {
    let store = Arc::new(Mutex::new(HashMap::new()));
    clipboard::set_backend(Box::new(MockClipboard {
        store: store.clone(),
    }));

    let (view, mut app) = make_app();
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut a = Shape::new_rect(10, 1.0, 2.0, 1.5, 1.0);
        a.text = ShapeText::plain("Alpha");
        let mut b = Shape::new_rect(11, 4.0, 2.0, 1.5, 1.0);
        b.text = ShapeText::plain("Beta");
        let ext = Shape::new_rect(12, 7.0, 2.0, 1.5, 1.0);
        let c_int = Shape::new_connector(13, 2.5, 2.5, 4.0, 2.5);
        let c_ext = Shape::new_connector(14, 5.5, 2.5, 7.0, 2.5);
        doc.run(
            "Setup Clipboard Graph",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(a), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(b), parent: None, z_index: 1 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(ext), parent: None, z_index: 2 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(c_int), parent: None, z_index: 3 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(c_ext), parent: None, z_index: 4 },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 0,
                    connect: Connect {
                        from_sheet: 13,
                        from_cell: "BeginX".into(),
                        from_part: FROM_PART_BEGIN,
                        to_sheet: 10,
                        to_cell: "Connections.X2".into(),
                        to_part: TO_PART_CONNECTION_BASE + 1,
                    },
                },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 1,
                    connect: Connect {
                        from_sheet: 13,
                        from_cell: "EndX".into(),
                        from_part: FROM_PART_END,
                        to_sheet: 11,
                        to_cell: "Connections.X4".into(),
                        to_part: TO_PART_CONNECTION_BASE + 3,
                    },
                },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 2,
                    connect: Connect {
                        from_sheet: 14,
                        from_cell: "EndX".into(),
                        from_part: FROM_PART_END,
                        to_sheet: 12,
                        to_cell: "Connections.X4".into(),
                        to_part: TO_PART_CONNECTION_BASE + 3,
                    },
                },
            ],
        );
    }
    // Select A, B, internal connector, and external connector (NOT external shape 12).
    view.canvas.borrow_mut().selected = vec![10, 11, 13, 14];
    let _ = app.tick();

    let token: Token = [7u8; 16];
    app.handle_event_activated(
        key_down(
            Key::Char,
            "c",
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
        ),
        Some(token),
    );
    let _ = app.tick();

    {
        let g = store.lock().unwrap();
        assert!(g.contains_key(atrium_diagram::clipboard::MIME_DIAGRAM));
        assert!(g.contains_key(atrium_diagram::clipboard::MIME_SVG));
        assert!(g.contains_key(atrium_diagram::clipboard::MIME_PNG));
        assert!(g.contains_key(atrium_diagram::clipboard::MIME_TEXT));
        let txt = String::from_utf8_lossy(g.get(atrium_diagram::clipboard::MIME_TEXT).unwrap());
        assert!(txt.contains("Alpha") && txt.contains("Beta"));
    }

    app.handle_event_activated(
        key_down(
            Key::Char,
            "v",
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
        ),
        Some(token),
    );
    let _ = app.tick();

    let doc = view.doc.borrow();
    let page = doc.current_page().unwrap();
    assert_eq!(page.shapes.len(), 9, "5 original + 4 pasted shapes");
    // Only the 2 internal connects (13->10, 13->11) were remapped; external connect (14->12) detached.
    assert_eq!(page.connects.len(), 5, "3 original + 2 remapped internal connects");
    let pasted_ids = view.canvas.borrow().selected.clone();
    assert_eq!(pasted_ids.len(), 4);
    for c in &page.connects[3..] {
        assert!(pasted_ids.contains(&c.from_sheet) && pasted_ids.contains(&c.to_sheet));
    }
}

#[test]
fn layer_visibility_and_lock_toggle() {
    let (view, mut app) = make_app();
    let lid = stencil_dock::add_layer(&mut view.doc.borrow_mut(), "Infra").unwrap();
    view.run_cmd(Cmd::InsertRect);
    let sid = view.canvas.borrow().selected[0];
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        doc.run(
            "Assign Layer",
            vec![DiagramOp::SetShapeLayerMembers {
                page_id: pid,
                shape_id: sid,
                layers: vec![lid],
            }],
        );
    }
    let _ = app.tick();
    let fills_visible = view.last_stats.get().fills_emitted;

    // Hide the layer -> shape disappears from rendered fills.
    view.run_dock_action(DockAction::ToggleLayerVisible(lid));
    let _ = app.tick();
    let fills_hidden = view.last_stats.get().fills_emitted;
    assert!(fills_hidden < fills_visible, "hiding layer must omit shape fills");

    // Unhide and lock the layer -> dragging the shape must be blocked.
    view.run_dock_action(DockAction::ToggleLayerVisible(lid));
    view.run_dock_action(DockAction::ToggleLayerLock(lid));
    let _ = app.tick();

    let (orig_x, sp) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let sh = page.shape(sid).unwrap();
        let cam = view.canvas.borrow().camera;
        (sh.xform.pin_x, cam.in_to_screen(page.height_in, sh.xform.pin_x, sh.xform.pin_y))
    };
    app.handle_event(Event::PointerDown { at: sp });
    app.handle_event(Event::PointerMove {
        at: Point::new(sp.x + 80.0, sp.y),
    });
    app.handle_event(Event::PointerUp {
        at: Point::new(sp.x + 80.0, sp.y),
    });
    let _ = app.tick();
    let after_x = view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.pin_x;
    assert!((after_x - orig_x).abs() < 1e-6, "locked layer shape must not move");
}

#[test]
fn shape_data_crud_and_shapesheet_recalc() {
    let (view, mut app) = make_app();
    view.run_cmd(Cmd::InsertRect);
    let sid = view.canvas.borrow().selected[0];

    // Typed Shape Data CRUD.
    assert!(inspector::upsert_shape_property(
        &mut view.doc.borrow_mut(),
        sid,
        ShapeProperty {
            name: "Cost".into(),
            label: "Monthly Cost".into(),
            prop_type: PropType::Currency,
            value: "420".into(),
            ..Default::default()
        }
    ));
    assert!(inspector::upsert_shape_property(
        &mut view.doc.borrow_mut(),
        sid,
        ShapeProperty {
            name: "Owner".into(),
            label: "Owner".into(),
            prop_type: PropType::String,
            value: "Platform".into(),
            ..Default::default()
        }
    ));
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().properties.len(),
        2
    );
    assert!(inspector::remove_shape_property(&mut view.doc.borrow_mut(), sid, 0));
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().properties[0].name,
        "Owner"
    );

    // ShapeSheet formula cell edit & live reactive recalc.
    assert!(inspector::set_shapesheet_formula(
        &mut view.doc.borrow_mut(),
        sid,
        "User.DoubleWidth",
        "Width * 2"
    ));
    let _ = app.tick();
    let val = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(sid)
        .unwrap()
        .cells
        .get("User.DoubleWidth")
        .and_then(|c| c.val.as_f64())
        .unwrap();
    assert!((val - 3.0).abs() < 1e-6, "Width (1.5) * 2 = 3.0, got {val}");
}

#[test]
fn command_palette_opens_filters_and_executes() {
    let (view, mut app) = make_app();
    assert!(!view.palette.borrow().open);

    app.handle_event(key_down(
        Key::Char,
        "k",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    let _ = app.tick();
    assert!(view.palette.borrow().open);

    view.palette.borrow().query.set(TextEdit::new("ellipse"));
    let _ = app.tick();
    let matches = view.palette.borrow().matches();
    assert_eq!(matches[0].cmd, Cmd::InsertEllipse);

    // Execute via Enter through palette handler.
    let chosen = view
        .palette
        .borrow_mut()
        .handle_key(&key_down(Key::Enter, "", Modifiers::default()))
        .flatten();
    assert_eq!(chosen, Some(Cmd::InsertEllipse));
    view.run_cmd(chosen.unwrap());
    let _ = app.tick();
    assert!(!view.palette.borrow().open);
    assert_eq!(view.doc.borrow().current_page().unwrap().shapes.len(), 1);
}

#[test]
fn save_reopen_sealed_autosave_recovery_and_svg_png_pdf_exports() {
    let (view, _app) = make_app();

    // Add a printable shape, a non-printing layer shape, and an InfiniteLine construction guide.
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut s = Shape::new_rect(10, 1.0, 2.0, 2.0, 1.0);
        s.text = ShapeText::plain("Server A");
        let mut hidden_print = Shape::new_rect(11, 4.0, 2.0, 1.0, 1.0);
        hidden_print.layer_members = vec![1];
        let mut guide = Shape::new_rect(12, 0.0, 0.0, 11.0, 8.5);
        guide.kind = ShapeKind::Guide;
        guide.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::InfiniteLine {
                x: 5.0,
                y: 0.0,
                a: 5.0,
                b: 8.5,
            }],
            ..Default::default()
        }];
        doc.run(
            "Build Diagram",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::SetLayer {
                    page_id: pid,
                    layer: Layer {
                        id: 1,
                        name: "NoPrint".into(),
                        visible: true,
                        print: false,
                        ..Default::default()
                    },
                },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(s), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(hidden_print), parent: None, z_index: 1 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(guide), parent: None, z_index: 2 },
            ],
        );
    }

    // 1. Plain .odiagram save & reopen.
    let raw = files::encode(&view.doc.borrow(), Format::Native, view.fonts()).unwrap();
    let reopened = files::load_with("arch.odiagram", &raw, None).unwrap();
    assert_eq!(reopened.current_page().unwrap().shapes.len(), 3);
    assert_eq!(
        reopened.current_page().unwrap().shape(10).unwrap().text.plain_string(),
        "Server A"
    );

    // 2. Password-sealed .odiagram round-trip.
    view.doc.borrow_mut().set_password(Some("correct horse")).unwrap();
    let sealed_bytes = files::encode(&view.doc.borrow(), Format::Native, view.fonts()).unwrap();
    assert_eq!(
        files::load_with("secret.odiagram", &sealed_bytes, None).err(),
        Some(ConvertError::NeedsPassword)
    );
    assert_eq!(
        files::load_with("secret.odiagram", &sealed_bytes, Some("wrong")).err(),
        Some(ConvertError::WrongPassword)
    );
    let unlocked = files::load_with("secret.odiagram", &sealed_bytes, Some("correct horse")).unwrap();
    assert_eq!(unlocked.current_page().unwrap().shapes.len(), 3);

    // 3. Export SVG, PNG, and PDF (including poster tiling).
    let svg_bytes = files::encode(&view.doc.borrow(), Format::Svg, view.fonts()).unwrap();
    let svg_str = String::from_utf8(svg_bytes).unwrap();
    assert!(svg_str.contains("<svg") && svg_str.contains("Server A"));

    let png_bytes = files::encode(&view.doc.borrow(), Format::Png, view.fonts()).unwrap();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let pdf_fit = print::render_pdf(&view.doc.borrow().diagram, &PrintConfig::default(), view.fonts()).unwrap();
    assert!(pdf_fit.starts_with(b"%PDF-1.") && pdf_fit.ends_with(b"%%EOF\n"));

    let mut poster_cfg = PrintConfig::default();
    poster_cfg.scale_mode = PrintScaleMode::PosterTile {
        overlap_pt: 18,
        cut_marks: true,
    };
    let pdf_poster = print::render_pdf(&view.doc.borrow().diagram, &poster_cfg, view.fonts()).unwrap();
    assert!(pdf_poster.starts_with(b"%PDF-1.") && pdf_poster.ends_with(b"%%EOF\n"));

    // 4. Autosave crash recovery (`base.<g>.odiagram` + `journal.<g>` + torn tail).
    let dir = std::env::temp_dir().join(format!("atrium-diagram-recover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let mut d = Doc::new("CrashTest");
        d.autosave_to(&dir).unwrap();
        let pid = d.current_page_id().unwrap();
        d.run(
            "Add Box",
            vec![DiagramOp::InsertShape {
                page_id: pid,
                shape: Box::new(Shape::new_rect(5, 2.0, 2.0, 1.5, 1.0)),
                parent: None,
                z_index: 0,
            }],
        );
        d.autosave().unwrap().sync().unwrap();
        // Simulate crash (drop without calling `close()`).
    }
    // Append torn bytes to journal.1 to verify crash tolerance.
    {
        use std::io::Write;
        let mut jf = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("journal.1"))
            .unwrap();
        jf.write_all(&[0xDE, 0xAD, 0xBE]).unwrap();
    }
    let (recovered, info) = doc::recover(&dir).unwrap();
    assert_eq!(info.actions, 1);
    assert_eq!(info.torn_bytes, 3);
    assert_eq!(recovered.current_page().unwrap().shapes.len(), 1);
    let _ = recovered.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stencil_dock_has_exactly_seven_packs_and_places_distinct_masters_without_id_collision() {
    let packs = stencil_dock::all_builtin_stencils();
    assert_eq!(packs.len(), 7, "expected exactly 7 clean-room built-in stencil packs");

    let (view, mut app) = make_app();
    let mut placed_ids = Vec::new();
    for mi in 0..4 {
        view.run_dock_action(DockAction::PlaceMaster {
            pack_idx: 0,
            master_idx: mi,
        });
        let _ = app.tick();
        placed_ids.push(view.canvas.borrow().selected[0]);
    }

    let doc = view.doc.borrow();
    let page = doc.current_page().unwrap();
    assert_eq!(doc.diagram.masters.len(), 4, "all 4 distinct masters must be embedded without ID collision");
    for (mi, &sid) in placed_ids.iter().enumerate() {
        let sh = page.shape(sid).unwrap();
        let mid = sh.master_id.unwrap();
        let embedded = doc.diagram.master(mid).unwrap();
        assert_eq!(
            embedded.unique_id, packs[0].masters[mi].unique_id,
            "shape {sid} must bind to master {} ({}), not collide with another master",
            mi, packs[0].masters[mi].name
        );
    }
}

#[test]
fn clipped_raster_cache_updates_on_pan() {
    use atrium_diagram::decode;
    use officina_diagram::model::Diagram;
    use officina_text::picture::{Decoder, Pixels};
    use pergola::geom::Rect;

    struct SplitColorDecoder;
    impl Decoder for SplitColorDecoder {
        fn decode(&self, _bytes: &[u8], _target: Option<(u32, u32)>) -> Option<Pixels> {
            // 100x20 image: left half (x < 50) solid red, right half (x >= 50) solid blue.
            let (w, h) = (100u32, 20u32);
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    if x < 50 {
                        rgba[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
                    } else {
                        rgba[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
                    }
                }
            }
            Some(Pixels { width: w, height: h, rgba })
        }
        fn size(&self, _bytes: &[u8]) -> Option<(u32, u32)> {
            Some((100, 20))
        }
    }

    officina_text::picture::install(Box::new(SplitColorDecoder));

    let mut diagram = Diagram::new();
    let mid = diagram.add_media("image/png", vec![1, 2, 3, 4], 100, 20).unwrap();
    let viewport = Rect::new(0.0, 0.0, 40.0, 20.0);

    // Pan 1: image origin at x = 0 -> viewport (0..40) shows left half (red).
    let xf_left = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let (_, img_left) = decode::render_image_clipped(&diagram, 999, mid, &xf_left, 100.0, 20.0, [0.0; 4], viewport, 1.0).unwrap();
    let px_l = &img_left.data().rgba[0..4];
    assert_eq!(px_l, &[255, 0, 0, 255], "left pan must sample red half");

    // Pan 2: image shifted left by 60 px -> viewport (0..40) shows right half (blue), same (out_w, out_h)!
    let xf_right = [1.0, 0.0, 0.0, 1.0, -60.0, 0.0];
    let (_, img_right) = decode::render_image_clipped(&diagram, 999, mid, &xf_right, 100.0, 20.0, [0.0; 4], viewport, 1.0).unwrap();
    let px_r = &img_right.data().rgba[0..4];
    assert_eq!(px_r, &[0, 0, 255, 255], "right pan must not hit stale left-half cache entry");
}

#[test]
fn container_auto_expand_and_align_reroute_undo_cleanly() {
    use officina_diagram::model::{Structure, StructureKind};

    let (view, mut app) = make_app();
    // 1. Container with one member shape.
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut container = Shape::new_rect(10, 1.0, 2.0, 3.0, 2.0);
        container.structure = Structure {
            kind: StructureKind::Container {
                margin_in: 0.25,
                lock_membership: false,
            },
            members: vec![11],
            relationships: None,
        };
        let member = Shape::new_rect(11, 1.5, 2.5, 1.0, 1.0);
        doc.run(
            "Add Container",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(container), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(member), parent: None, z_index: 1 },
            ],
        );
    }
    let _ = app.tick();

    let (orig_cw, start_pt) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let c = page.shape(10).unwrap();
        let m = page.shape(11).unwrap();
        let cam = view.canvas.borrow().camera;
        (c.xform.width, cam.in_to_screen(page.height_in, m.xform.pin_x, m.xform.pin_y))
    };

    // Drag member far right so container auto-expands, then Escape -> container MUST revert!
    let far_right = Point::new(start_pt.x + 220.0, start_pt.y);
    app.handle_event(Event::PointerDown { at: start_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: far_right });
    let _ = app.tick();
    let expanded_cw = view.doc.borrow().current_page().unwrap().shape(10).unwrap().xform.width;
    assert!(expanded_cw > orig_cw + 0.5, "container should auto-expand during live drag");

    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    let after_esc_cw = view.doc.borrow().current_page().unwrap().shape(10).unwrap().xform.width;
    assert!((after_esc_cw - orig_cw).abs() < 1e-6, "Escape must restore container bounds");

    // Drag member far right and commit PointerUp, then Undo -> container MUST revert!
    app.handle_event(Event::PointerDown { at: start_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: far_right });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: far_right });
    let _ = app.tick();
    assert!(view.doc.borrow().current_page().unwrap().shape(10).unwrap().xform.width > orig_cw + 0.5);

    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    let after_undo_cw = view.doc.borrow().current_page().unwrap().shape(10).unwrap().xform.width;
    assert!((after_undo_cw - orig_cw).abs() < 1e-6, "Undo must restore container bounds");

    // 2. Align two boxes glued by a connector, then Undo -> glued connector MUST restore cleanly!
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let b1 = Shape::new_rect(30, 1.0, 5.0, 1.0, 1.0);
        let b2 = Shape::new_rect(31, 4.0, 6.0, 1.0, 1.0);
        let conn = Shape::new_connector(32, 2.0, 5.5, 4.0, 6.5);
        doc.run(
            "Add Align Pair",
            vec![
                DiagramOp::SetNextId { next_id: 40 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(b1), parent: None, z_index: 2 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(b2), parent: None, z_index: 3 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(conn), parent: None, z_index: 4 },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 0,
                    connect: Connect {
                        from_sheet: 32,
                        from_cell: "BeginX".into(),
                        from_part: FROM_PART_BEGIN,
                        to_sheet: 30,
                        to_cell: "Connections.X2".into(),
                        to_part: TO_PART_CONNECTION_BASE + 1,
                    },
                },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 1,
                    connect: Connect {
                        from_sheet: 32,
                        from_cell: "EndX".into(),
                        from_part: FROM_PART_END,
                        to_sheet: 31,
                        to_cell: "Connections.X4".into(),
                        to_part: TO_PART_CONNECTION_BASE + 3,
                    },
                },
            ],
        );
    }
    let conn_before = view.doc.borrow().current_page().unwrap().shape(32).unwrap().clone();
    view.canvas.borrow_mut().selected = vec![30, 31];
    view.run_cmd(Cmd::AlignLeft);
    let _ = app.tick();
    let conn_aligned = view.doc.borrow().current_page().unwrap().shape(32).unwrap().clone();
    assert_ne!(conn_aligned.line_1d, conn_before.line_1d, "Align must reroute glued connector");

    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    let conn_undone = view.doc.borrow().current_page().unwrap().shape(32).unwrap().clone();
    assert_eq!(conn_undone.line_1d, conn_before.line_1d, "Undo after Align must restore connector endpoints");
    assert_eq!(conn_undone.geoms, conn_before.geoms, "Undo after Align must restore connector geometry");
}

#[test]
fn vsdx_export_preserves_inert_parts_in_vsdm_strips_in_vsdx_and_pdf_tiles_cleanly() {
    use atrium_diagram::doc::Doc;
    use atrium_diagram::files::{encode, Format};
    use atrium_diagram::print::{render_pdf_with_stats, PrintConfig, PrintScaleMode};
    use officina_convert::sealed::Protection;
    use officina_diagram::model::{
        Color, Connect, Fill, Layer, OpaquePart, Page, Shape, ShapeText, Stroke,
        FROM_PART_BEGIN, FROM_PART_END, TO_PART_CONNECTION_BASE,
    };
    use officina_diagram::stencils::{builtin_stencils, instantiate_master};
    use officina_text::layout::FixedFonts;
    use pergola::print::{Orientation, Paper};

    let mut diagram = officina_diagram::model::Diagram::new();
    diagram.title = "Wave3 Integration".into();
    diagram.pages[0].width_in = 16.0;
    diagram.pages[0].height_in = 12.0;
    diagram.pages[0].layers = vec![
        Layer { id: 0, name: "Main".into(), visible: true, print: true, ..Default::default() },
        Layer { id: 1, name: "ScreenOnly".into(), visible: true, print: false, ..Default::default() },
    ];
    let packs = builtin_stencils();
    let m0 = &packs[0].masters[0];
    let s1 = instantiate_master(&mut diagram, 0, m0, 3.0, 6.0).unwrap();
    let s2 = instantiate_master(&mut diagram, 0, m0, 9.0, 6.0).unwrap();
    if let Some(sh) = diagram.pages[0].shape_mut(s1) {
        sh.text = ShapeText::plain("Ingress");
        sh.layer_members = vec![0];
    }
    if let Some(sh) = diagram.pages[0].shape_mut(s2) {
        sh.text = ShapeText::plain("Egress");
        sh.layer_members = vec![0];
    }
    let cid = diagram.alloc_id();
    let mut conn = Shape::new_connector(cid, 3.75, 6.0, 8.25, 6.0);
    conn.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x1D, 0x4E, 0xD8)),
        width_pt: 1.5,
        end_arrow: 4,
        ..Default::default()
    });
    diagram.pages[0].add_shape(conn);
    diagram.pages[0].connects.push(Connect {
        from_sheet: cid,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: s1,
        to_cell: "Connections.X2".into(),
        to_part: TO_PART_CONNECTION_BASE + 1,
    });
    diagram.pages[0].connects.push(Connect {
        from_sheet: cid,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: s2,
        to_cell: "Connections.X4".into(),
        to_part: TO_PART_CONNECTION_BASE + 3,
    });

    // Screen-only note (Print = 0) and background page (skipped standalone, composited behind).
    let nid = diagram.alloc_id();
    let mut note = Shape::new_rect(nid, 1.0, 1.0, 2.0, 1.0);
    note.text = ShapeText::plain("SCREEN_ONLY_NOTE");
    note.layer_members = vec![1];
    diagram.pages[0].add_shape(note);

    let bg_id = diagram.alloc_id();
    let mut bg = Page::new(bg_id, "TitleBlock");
    bg.is_background = true;
    let bsid = diagram.alloc_id();
    let mut frame = Shape::new_rect(bsid, 0.25, 0.25, 15.5, 11.5);
    frame.style.fill = Some(Fill::None);
    bg.add_shape(frame);
    diagram.pages[0].back_page = Some(bg_id);
    diagram.pages.push(bg);

    // Attach inert VBA part + inert OLE part to verify .vsdm preservation vs .vsdx stripping.
    let vba_payload = b"INERT_VBA_BLOB_WAVE3_MARKER".to_vec();
    diagram.opaque_parts.push(OpaquePart {
        path: "visio/vbaProject.bin".into(),
        content_type: "application/vnd.ms-office.vbaProject".into(),
        data: vba_payload.clone(),
    });

    let doc = Doc::from_diagram("arch.vsdm", diagram);
    let fonts = FixedFonts;

    // 1. Export .vsdm: valid ZIP containing visio/document.xml, visio/pages/page1.xml, AND vbaProject.bin.
    let vsdm = encode(&doc, Format::Vsdm, &fonts).expect("encode .vsdm");
    assert!(vsdm.starts_with(b"PK\x03\x04"), ".vsdm must be a ZIP OPC package");
    assert!(vsdm.windows(b"visio/document.xml".len()).any(|w| w == b"visio/document.xml"));
    assert!(vsdm.windows(b"visio/vbaProject.bin".len()).any(|w| w == b"visio/vbaProject.bin"));

    // 2. Export .vsdx: valid ZIP with VBA stripped.
    let vsdx = encode(&doc, Format::Vsdx, &fonts).expect("encode .vsdx");
    assert!(vsdx.starts_with(b"PK\x03\x04"), ".vsdx must be a ZIP OPC package");
    assert!(vsdx.windows(b"visio/document.xml".len()).any(|w| w == b"visio/document.xml"));
    assert!(!vsdx.windows(b"visio/vbaProject.bin".len()).any(|w| w == b"visio/vbaProject.bin"));

    // 3. Export .vssx stencil and .vstx template.
    let vssx = encode(&doc, Format::Vssx, &fonts).expect("encode .vssx");
    assert!(vssx.starts_with(b"PK\x03\x04"));
    let vstx = encode(&doc, Format::Vstx, &fonts).expect("encode .vstx");
    assert!(vstx.starts_with(b"PK\x03\x04"));

    // 4. Password-protected .vsdx wraps in OOXML agile encryption (OLE CFBF header, not plaintext PK).
    let mut protected_doc = Doc::from_diagram("secret.vsdx", doc.diagram.clone());
    protected_doc.protection = Some(Protection::new("s3cr3t"));
    let enc_vsdx = encode(&protected_doc, Format::Vsdx, &fonts).expect("encode encrypted .vsdx");
    assert!(!enc_vsdx.starts_with(b"PK\x03\x04"), "protected .vsdx must be encrypted");
    assert_eq!(&enc_vsdx[..8], b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1");

    // 5. Export .odg (uncompressed ODF 1.3 mimetype + content.xml) and password-protected .odg (ODF encryption).
    let odg = encode(&doc, Format::Odg, &fonts).expect("encode .odg");
    assert!(odg.starts_with(b"PK\x03\x04"), ".odg must be a ZIP package");
    assert!(
        odg.windows(b"application/vnd.oasis.opendocument.graphics".len())
            .any(|w| w == b"application/vnd.oasis.opendocument.graphics"),
        ".odg must store uncompressed ODF graphics mimetype"
    );
    assert!(odg.windows(b"content.xml".len()).any(|w| w == b"content.xml"));

    let mut protected_odg_doc = Doc::from_diagram("secret.odg", doc.diagram.clone());
    protected_odg_doc.protection = Some(Protection::new("odf-s3cr3t"));
    let enc_odg = encode(&protected_odg_doc, Format::Odg, &fonts).expect("encode encrypted .odg");
    assert!(enc_odg.starts_with(b"PK\x03\x04"), "protected .odg remains an ODF encrypted ZIP");
    assert!(
        !enc_odg.windows(b"Ingress".len()).any(|w| w == b"Ingress"),
        "protected .odg must encrypt content.xml (no plaintext shape text)"
    );

    // 6. Real officina-pdf vector export: FitToPage, ActualSize, and multi-sheet PosterTile.
    let pdf_default = encode(&doc, Format::Pdf, &fonts).expect("encode .pdf");
    assert!(pdf_default.starts_with(b"%PDF-1.7"));
    assert!(pdf_default.ends_with(b"%%EOF\n"));

    let poster_cfg = PrintConfig {
        paper: Paper::A4,
        orientation: Orientation::Portrait,
        margins_pt: 24.0,
        scale_mode: PrintScaleMode::PosterTile { overlap_pt: 18, cut_marks: true },
    };
    let (poster_pdf, stats) =
        render_pdf_with_stats(&doc.diagram, &poster_cfg, &fonts).expect("poster pdf");
    assert!(poster_pdf.starts_with(b"%PDF-1.7"));
    assert_eq!(stats.skipped_backgrounds, 1, "background page skipped standalone");
    assert!(stats.stats.pages >= 4, "16x12 in diagram on Letter portrait must tile to >= 4 sheets (got {})", stats.stats.pages);
}

#[test]
fn grid_paints_under_shapes_and_connector_renders_visibly_between_boxes() {
    use fresco_protocol::FillPaint;
    use officina_diagram::model::{Color, Diagram, Fill, Shape, ShapeText, Stroke};
    use pergola::node::Node;

    // Build the exact 2-box + 1-connector scene (blue Ingress, green Egress, charcoal arrow Link).
    let mut diagram = Diagram::new();
    diagram.pages[0].width_in = 11.0;
    diagram.pages[0].height_in = 8.5;

    let mut s1 = Shape::new_rect(1, 1.9, 4.45, 2.2, 1.1);
    s1.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
    s1.text = ShapeText::plain("Atrium Ingress");

    let mut s2 = Shape::new_rect(2, 6.4, 4.45, 2.2, 1.1);
    s2.style.fill = Some(Fill::Solid(Color::rgb(0x16, 0xA3, 0x4A)));
    s2.text = ShapeText::plain("FreeBSD Egress");

    let mut conn = Shape::new_connector(3, 4.1, 5.0, 6.4, 5.0);
    conn.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x1F, 0x29, 0x37)),
        width_pt: 1.8,
        end_arrow: 4,
        ..Default::default()
    });
    diagram.pages[0].add_shape(s1);
    diagram.pages[0].add_shape(s2);
    diagram.pages[0].add_shape(conn);

    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(
        atrium_diagram::doc::Doc::from_diagram("visual.odiagram", diagram),
        dirty.clone(),
        (1280.0, 800.0),
    );
    let mut app = App::new_with_flag(view.clone(), dirty);
    view.canvas.borrow_mut().show_grid = true;
    let _ = app.tick();

    // Collect every Node::Fill in exact paint order from the emitted NodeTree.
    let fills: Vec<&fresco_protocol::FillParams> = collect_all_node_ids(app.tree())
        .into_iter()
        .filter_map(|id| match app.tree().get(id) {
            Some(Node::Fill(fp)) => Some(fp.as_ref()),
            _ => None,
        })
        .collect();

    // Identify grid fill (`Color::rgba(0.55, 0.60, 0.68, 0.22)`, batched grid segments)
    // vs blue box (b > r + 0.3), green box (g > r + 0.2), and charcoal connector (dark r,g,b < 0.08).
    let mut grid_indices = Vec::new();
    let mut blue_indices = Vec::new();
    let mut green_indices = Vec::new();
    let mut dark_connector_spans = Vec::new();

    for (idx, fp) in fills.iter().enumerate() {
        if let FillPaint::Solid { r, g, b, a } = fp.paint {
            if (r - 0.55).abs() < 0.05 && (a - 0.22).abs() < 0.05 && fp.verbs.len() > 20 {
                grid_indices.push(idx);
            } else if b > r + 0.3 && b > g + 0.2 {
                blue_indices.push(idx);
            } else if g > r + 0.2 && g > b + 0.1 {
                green_indices.push(idx);
            } else if r < 0.08 && g < 0.08 && b < 0.08 && a > 0.9 {
                let mut min_x = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                for &[lx, ly] in &fp.points {
                    let sx = fp.transform[0] * lx + fp.transform[2] * ly + fp.transform[4];
                    min_x = min_x.min(sx);
                    max_x = max_x.max(sx);
                }
                if min_x.is_finite() {
                    dark_connector_spans.push((idx, min_x, max_x));
                }
            }
        }
    }

    assert!(!grid_indices.is_empty(), "snap grid fill must be emitted");
    assert!(!blue_indices.is_empty(), "blue Ingress box fill must be emitted");
    assert!(!green_indices.is_empty(), "green Egress box fill must be emitted");

    let max_grid_idx = *grid_indices.iter().max().unwrap();
    let min_shape_idx = blue_indices.iter().chain(green_indices.iter()).copied().min().unwrap();
    assert!(
        max_grid_idx < min_shape_idx,
        "snap grid (max idx {max_grid_idx}) MUST paint strictly BEFORE shapes (min shape idx {min_shape_idx})"
    );

    // Connector shaft + arrowhead must span between the right edge of blue box (x=4.1 in)
    // and left edge of green box (x=6.4 in).
    let cam = view.canvas.borrow().camera;
    let x_begin = cam.in_to_screen(8.5, 4.1, 5.0).x;
    let x_end = cam.in_to_screen(8.5, 6.4, 5.0).x;
    let has_connector_shaft = dark_connector_spans
        .iter()
        .any(|&(_, x0, x1)| x0 <= x_begin + 3.0 && x1 >= x_end - 20.0 && (x1 - x0) > (x_end - x_begin) * 0.7);
    let has_connector_arrow = dark_connector_spans
        .iter()
        .any(|&(_, x0, x1)| x1 >= x_end - 2.0 && x0 >= x_end - 30.0 && (x1 - x0) > 2.0);
    assert!(
        has_connector_shaft && has_connector_arrow,
        "visible connector shaft & arrowhead must span [{x_begin:.1}..{x_end:.1}], got {dark_connector_spans:?}"
    );
}
