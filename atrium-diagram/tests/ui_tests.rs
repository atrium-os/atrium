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
    assert!(view.stencils.borrow().len() >= 9, "all 9 clean-room built-in stencil packs present");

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
fn stencil_dock_has_exactly_nine_packs_and_places_distinct_masters_without_id_collision() {
    let packs = stencil_dock::all_builtin_stencils();
    assert_eq!(packs.len(), 9, "expected exactly 9 clean-room built-in stencil packs");
    assert_eq!(packs[7].name, "Floor Plan & Architecture");
    assert_eq!(packs[8].name, "UI Wireframe & Mobile");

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

    {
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

    // Verify all 9 packs instantiate cleanly (including Floor Plan Dimension Line & UI Wireframe).
    for (pi, pack) in packs.iter().enumerate() {
        assert!(!pack.masters.is_empty(), "pack {} must have masters", pack.name);
        view.run_dock_action(DockAction::SelectPack(pi));
        view.run_dock_action(DockAction::PlaceMaster {
            pack_idx: pi,
            master_idx: 0,
        });
        let _ = app.tick();
        let sid = view.canvas.borrow().selected[0];
        assert!(
            view.doc.borrow().current_page().unwrap().shape(sid).is_some(),
            "master from pack {} must instantiate cleanly",
            pack.name
        );
    }

    // Specifically instantiate Floor Plan's Dimension Line master and verify valid live 1D line_1d.
    let dim_idx = packs[7]
        .masters
        .iter()
        .position(|m| m.name == "Dimension Line")
        .expect("Dimension Line master in Floor Plan pack");
    view.run_dock_action(DockAction::PlaceMaster {
        pack_idx: 7,
        master_idx: dim_idx,
    });
    let _ = app.tick();
    let dim_sid = view.canvas.borrow().selected[0];
    let doc = view.doc.borrow();
    let dim_sh = doc.current_page().unwrap().shape(dim_sid).unwrap();
    assert!(dim_sh.is_1d && dim_sh.line_1d.is_some());
    assert_eq!(dim_sh.geoms.len(), 2, "Dimension Line master keeps main bar + extension ticks");
}

fn ensure_test_picture_decoder() {
    use officina_text::picture::{Decoder, Pixels};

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

    let _ = officina_text::picture::install(Box::new(SplitColorDecoder));
}

#[test]
fn clipped_raster_cache_updates_on_pan() {
    use atrium_diagram::decode;
    use officina_diagram::model::Diagram;
    use pergola::geom::Rect;

    ensure_test_picture_decoder();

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

    // Collect every canvas-area Node::Fill in exact paint order from the emitted NodeTree
    // (excluding left Stencil Dock vector thumbnails rendered outside `cam.viewport`).
    let vp_x = view.canvas.borrow().camera.viewport.x();
    let fills: Vec<&fresco_protocol::FillParams> = collect_all_node_ids(app.tree())
        .into_iter()
        .filter_map(|id| match app.tree().get(id) {
            Some(Node::Fill(fp)) => {
                let in_canvas = fp.points.iter().any(|&[lx, ly]| {
                    let sx = fp.transform[0] * lx + fp.transform[2] * ly + fp.transform[4];
                    sx >= vp_x - 1.0
                });
                in_canvas.then_some(fp.as_ref())
            }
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

fn collect_text_nodes(tree: &NodeTree) -> Vec<String> {
    collect_all_node_ids(tree)
        .into_iter()
        .filter_map(|id| match tree.get(id) {
            Some(Node::Text { content, .. }) => Some(content.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn bottom_page_tabs_add_switch_bg_badge_rename_duplicate_delete_and_undo() {
    let (view, mut app) = make_app();
    assert_eq!(view.doc.borrow().diagram.pages.len(), 1);

    // 1. Add a second page and mark it as a background page -> `[BG]` badge appears in bottom tabs.
    view.run_dock_action(DockAction::AddPage);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.pages.len(), 2);
    assert_eq!(view.doc.borrow().page_idx, 1);

    view.run_dock_action(DockAction::TogglePageBackground(1));
    let _ = app.tick();
    assert!(view.doc.borrow().diagram.pages[1].is_background);
    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t.contains("[BG] Page-2")),
        "expected [BG] badge in page tabs, got: {texts:?}"
    );

    // 2. Switch back to Page-1, link the background page, rename, and duplicate.
    view.run_dock_action(DockAction::SelectPage(0));
    view.run_dock_action(DockAction::AssignBackPage(0));
    let _ = app.tick();
    let bg_id = view.doc.borrow().diagram.pages[1].id;
    assert_eq!(view.doc.borrow().diagram.pages[0].back_page, Some(bg_id));

    view.run_dock_action(DockAction::RenamePageTo(0, "Architecture".into()));
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.pages[0].name, "Architecture");

    view.run_dock_action(DockAction::DuplicatePage(0));
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.pages.len(), 3);
    assert_eq!(view.doc.borrow().diagram.pages[1].name, "Architecture Copy");

    // 3. Delete the background page (now at index 2) -> clears Architecture's back_page link atomically.
    view.run_dock_action(DockAction::DeletePage(2));
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.pages.len(), 2);
    assert_eq!(view.doc.borrow().diagram.pages[0].back_page, None);

    // 4. Single Undo restores BOTH the deleted background page AND the back_page link.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.pages.len(), 3);
    assert_eq!(view.doc.borrow().diagram.pages[0].back_page, Some(bg_id));

    // 5. Unified ZoomStatusBar displays zoom %, quiet status, and Phosphor icon Grid/Snap toggles.
    view.run_cmd(Cmd::InsertRect);
    view.set_zoom(1.0);
    let _ = app.tick();
    let status_texts = collect_text_nodes(app.tree());
    assert!(status_texts.iter().any(|t| t == "100%"), "zoom readout missing");
    assert!(
        status_texts.iter().any(|t| t == &pergola::widgets::phosphor::GRID_NINE.to_string()),
        "grid icon toggle missing"
    );
    assert!(
        status_texts.iter().any(|t| t == &pergola::widgets::phosphor::MAGNET.to_string()),
        "snap icon toggle missing"
    );
    assert!(
        status_texts
            .iter()
            .any(|t| t.contains("Shapes: 1") && t.contains("Sel: 1")),
        "shape/selection count missing in status bar: {status_texts:?}"
    );

    assert!(view.canvas.borrow().show_grid);
    assert!(view.canvas.borrow().snap_to_grid);
    view.run_cmd(Cmd::ToggleGrid);
    view.run_cmd(Cmd::ToggleSnap);
    let _ = app.tick();
    assert!(!view.canvas.borrow().show_grid);
    assert!(!view.canvas.borrow().snap_to_grid);
}

#[test]
fn inspector_interactive_edits_style_connector_shape_data_and_shapesheet() {
    use atrium_diagram::inspector::InspectorAction;
    use officina_diagram::model::{Color, DashPattern, Fill};
    use officina_diagram::routing::{self, LineRouteExt, RouteStyle};

    let (view, mut app) = make_app();
    view.run_cmd(Cmd::InsertRect);
    let _ = app.tick();
    let sid = view.canvas.borrow().selected[0];

    // 1. Style edits: fill swatch, gradient/hatch cycler, stroke color/width, dash, opacity, angle, flip.
    view.run_inspector_action(InspectorAction::SetFill(Some((0xDB, 0xEA, 0xFE))));
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().style.fill,
        Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE)))
    );

    view.run_inspector_action(InspectorAction::CycleFillStyle);
    assert!(matches!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().style.fill,
        Some(Fill::Linear { .. })
    ));
    view.run_inspector_action(InspectorAction::CycleFillStyle);
    assert!(matches!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().style.fill,
        Some(Fill::Radial { .. })
    ));
    view.run_inspector_action(InspectorAction::CycleFillStyle);
    assert!(matches!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().style.fill,
        Some(Fill::Hatch { .. })
    ));

    view.run_inspector_action(InspectorAction::SetStrokeColor((0x25, 0x63, 0xEB)));
    view.run_inspector_action(InspectorAction::AdjustStrokeWidth(1.5));
    view.run_inspector_action(InspectorAction::CycleDash);
    view.run_inspector_action(InspectorAction::AdjustOpacity(-0.20));
    view.run_inspector_action(InspectorAction::NudgeGeom {
        dx: 0.0,
        dy: 0.0,
        dw: 0.0,
        dh: 0.0,
        dangle_deg: -15.0,
    });
    view.run_inspector_action(InspectorAction::FlipX);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(sid).unwrap();
        let st = sh.style.stroke.as_ref().unwrap();
        assert_eq!(st.color, Some(Color::rgb(0x25, 0x63, 0xEB)));
        assert!((st.width_pt - 2.25).abs() < 1e-6);
        assert_eq!(st.dash, DashPattern::Dash);
        assert!((sh.style.opacity.unwrap() - 0.80).abs() < 1e-4);
        assert!((sh.xform.angle.to_degrees() + 15.0).abs() < 1e-4);
        assert!(sh.xform.flip_x);
    }

    // 2. Shape Data CRUD: Add -> Edit Value -> Remove -> Undo restores!
    view.run_inspector_action(InspectorAction::AddShapeProperty);
    view.run_inspector_action(InspectorAction::BeginEditShapeProperty(0));
    view.run_inspector_action(InspectorAction::CommitShapeProperty {
        index: 0,
        value: "Tier-1".into(),
    });
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().properties[0].value,
        "Tier-1"
    );
    view.run_inspector_action(InspectorAction::DeleteShapeProperty(0));
    assert!(view.doc.borrow().current_page().unwrap().shape(sid).unwrap().properties.is_empty());
    view.run_cmd(Cmd::Undo);
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().properties[0].value,
        "Tier-1"
    );

    // 3. Collapsible ShapeSheet drawer: inspect key cells + interactive formula edit + recalc + Undo!
    view.run_inspector_action(InspectorAction::ToggleShapeSheet);
    let _ = app.tick();
    assert!(view.shapesheet_open.get());
    let rows = inspector::shapesheet_rows(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap(),
    );
    for required in ["PinX", "PinY", "Width", "Height", "Angle", "TxtPinX"] {
        assert!(
            rows.iter().any(|r| r.name == required),
            "ShapeSheet drawer missing {required}: {rows:?}"
        );
    }
    let orig_w = view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.width;
    view.run_inspector_action(InspectorAction::CommitShapeSheetFormula {
        cell_name: "Width".into(),
        formula: "2.5".into(),
    });
    let _ = app.tick();
    assert!(
        (view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.width - 2.5).abs()
            < 1e-6
    );
    view.run_cmd(Cmd::Undo);
    assert!(
        (view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.width - orig_w).abs()
            < 1e-6,
        "Undo after ShapeSheet Width formula edit must restore original width"
    );

    // 4. 1D Connector inspector: arrowheads, routing mode, line jump override, Clear Manual Waypoints.
    let cid = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut conn = Shape::new_connector(50, 1.0, 2.0, 6.0, 4.0);
        routing::set_manual_waypoints(&mut conn, &[(3.5, 5.0)]);
        doc.run(
            "Add Conn",
            vec![
                DiagramOp::SetNextId { next_id: 60 },
                DiagramOp::InsertShape {
                    page_id: pid,
                    shape: Box::new(conn),
                    parent: None,
                    z_index: 1,
                },
            ],
        );
        50
    };
    view.canvas.borrow_mut().selected = vec![cid];
    let _ = app.tick();

    view.run_inspector_action(InspectorAction::CycleBeginArrow);
    view.run_inspector_action(InspectorAction::CycleEndArrow);
    view.run_inspector_action(InspectorAction::SetRouteStyle(
        RouteStyle::RightAngle,
        LineRouteExt::Curved,
    ));
    view.run_inspector_action(InspectorAction::CycleLineJump);
    view.run_inspector_action(InspectorAction::ClearManualWaypoints);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let conn = doc.current_page().unwrap().shape(cid).unwrap();
        let st = conn.style.stroke.as_ref().unwrap();
        assert!(st.begin_arrow > 0 && st.begin_arrow <= 45);
        assert!(st.end_arrow > 0 && st.end_arrow <= 45);
        let l = conn.line_1d.unwrap();
        assert_eq!(l.route_ext, LineRouteExt::Curved as u8);
        assert!(l.line_jump_code.is_some());
        assert!(routing::manual_waypoints(conn).is_empty(), "ClearManualWaypoints must clear waypoints");
    }
    view.run_cmd(Cmd::Undo);
    assert_eq!(
        routing::manual_waypoints(view.doc.borrow().current_page().unwrap().shape(cid).unwrap()).len(),
        1,
        "Undo must restore cleared manual waypoints"
    );
}

#[test]
fn rotate_handle_drag_shift_15_snap_escape_cancel_and_commit() {
    use atrium_diagram::render::{rotate_handle_center, selection_screen_aabb};

    let (view, mut app) = make_app();
    view.run_cmd(Cmd::InsertRect);
    let _ = app.tick();
    let sid = view.canvas.borrow().selected[0];

    let (rot_pt, center_pt) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        let sel_r = selection_screen_aabb(page, &[sid], &cam).unwrap();
        let rc = rotate_handle_center(sel_r);
        let sh = page.shape(sid).unwrap();
        let c = cam.in_to_screen(page.height_in, sh.xform.pin_x, sh.xform.pin_y);
        (rc, c)
    };
    let target_pt = Point::new(center_pt.x + 80.0, center_pt.y - 30.0);

    // Hold Shift (15° snap), start drag on rotate handle, move without releasing.
    let shift_mods = Modifiers {
        shift: true,
        ..Default::default()
    };
    app.handle_event(key_down(Key::Char, "", shift_mods));
    let edits_before = view.doc.borrow().edits;
    app.handle_event(Event::PointerDown { at: rot_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: target_pt });
    let _ = app.tick();

    assert!(view.doc.borrow().has_preview());
    assert_eq!(view.doc.borrow().edits, edits_before, "live rotate must not push history");
    let live_deg = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(sid)
        .unwrap()
        .xform
        .angle
        .to_degrees();
    assert!(live_deg.abs() >= 14.9, "expected non-zero rotation, got {live_deg}");
    assert!(
        ((live_deg / 15.0).round() * 15.0 - live_deg).abs() < 1e-4,
        "Shift rotate must snap to exact 15° increments, got {live_deg}"
    );

    // Escape cancels cleanly without pushing history or disturbing redo.
    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.doc.borrow().has_preview());
    assert!(!view.doc.borrow().can_redo());
    assert!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.angle.abs() < 1e-6,
        "Escape must revert angle to 0"
    );

    // Drag again with Shift held and release PointerUp -> commits single undoable Transaction.
    app.handle_event(key_down(Key::Char, "", shift_mods));
    app.handle_event(Event::PointerDown { at: rot_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: target_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: target_pt });
    let _ = app.tick();

    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    let committed_deg = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(sid)
        .unwrap()
        .xform
        .angle
        .to_degrees();
    assert!(
        committed_deg.abs() >= 14.9
            && ((committed_deg / 15.0).round() * 15.0 - committed_deg).abs() < 1e-4,
        "committed Shift-rotate must be snapped to 15°, got {committed_deg}"
    );

    // Single Undo restores 0°.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().xform.angle.abs() < 1e-6
    );
}

#[test]
fn connector_waypoint_handle_drag_and_magnetic_port_glue_snap() {
    use atrium_diagram::render::{connector_waypoint_handles, ConnectorHandleKind};
    use officina_diagram::routing;

    let (view, mut app) = make_app();
    // Place 3 boxes (A, B, D) and a connector C glued from A's East port to B's West port.
    let (cid, id_b, id_d) = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let a = Shape::new_rect(10, 1.0, 3.0, 1.5, 1.0);
        let b = Shape::new_rect(11, 5.5, 3.0, 1.5, 1.0);
        let d = Shape::new_rect(12, 5.5, 5.5, 1.5, 1.0);
        let mut c = Shape::new_connector(13, 2.5, 3.5, 5.5, 3.5);
        c.geoms = vec![GeomSection {
            ix: 0,
            no_fill: true,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: 3.0, y: 0.0 },
            ],
            ..Default::default()
        }];
        c.xform.pin_x = 2.5;
        c.xform.pin_y = 3.5;
        c.xform.loc_pin_x = 0.0;
        c.xform.loc_pin_y = 0.0;
        c.xform.angle = 0.0;
        doc.run(
            "Setup Waypoint Test",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(a), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(b), parent: None, z_index: 1 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(d), parent: None, z_index: 2 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(c), parent: None, z_index: 3 },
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
            ],
        );
        (13, 11, 12)
    };
    view.canvas.borrow_mut().selected = vec![cid];
    let _ = app.tick();

    // 1. Drag mid-segment waypoint handle -> Escape cancels cleanly -> drag + PointerUp commits single undo!
    let mid_handle = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        connector_waypoint_handles(page, cid, &cam)
            .into_iter()
            .find(|h| matches!(h.kind, ConnectorHandleKind::SegmentMidpoint(_)))
            .expect("selected connector must expose a SegmentMidpoint handle")
    };
    let dragged_mid = Point::new(mid_handle.screen.x, mid_handle.screen.y - 60.0);

    app.handle_event(Event::PointerDown { at: mid_handle.screen });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: dragged_mid });
    let _ = app.tick();
    assert!(
        !routing::manual_waypoints(view.doc.borrow().current_page().unwrap().shape(cid).unwrap())
            .is_empty(),
        "dragging mid-segment handle must create live manual waypoint"
    );

    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(
        routing::manual_waypoints(view.doc.borrow().current_page().unwrap().shape(cid).unwrap())
            .is_empty(),
        "Escape must cancel manual waypoint drag cleanly"
    );

    app.handle_event(Event::PointerDown { at: mid_handle.screen });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: dragged_mid });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: dragged_mid });
    let _ = app.tick();
    assert_eq!(
        routing::manual_waypoints(view.doc.borrow().current_page().unwrap().shape(cid).unwrap())
            .len(),
        1
    );
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert!(
        routing::manual_waypoints(view.doc.borrow().current_page().unwrap().shape(cid).unwrap())
            .is_empty(),
        "Undo must remove committed manual waypoint"
    );

    // 2. Drag connector End handle onto box D's West port -> magnetic port glow + atomic re-glue!
    view.canvas.borrow_mut().selected = vec![cid];
    let _ = app.tick();
    let (end_handle, port_d_west) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        let eh = connector_waypoint_handles(page, cid, &cam)
            .into_iter()
            .find(|h| matches!(h.kind, ConnectorHandleKind::End))
            .expect("selected connector must expose End handle");
        // Box D is at (5.5, 5.5, 1.5, 1.0) -> West port is (5.5, 6.0).
        let pd = cam.in_to_screen(page.height_in, 5.5, 6.0);
        (eh, pd)
    };

    app.handle_event(Event::PointerDown { at: end_handle.screen });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: port_d_west });
    let _ = app.tick();
    assert_eq!(
        view.canvas.borrow().hover_port.map(|(sid, _)| sid),
        Some(id_d),
        "dragging connector endpoint near target port must activate magnetic port glow"
    );
    app.handle_event(Event::PointerUp { at: port_d_west });
    let _ = app.tick();

    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let end_conn = page
            .connects
            .iter()
            .find(|c| c.from_sheet == cid && c.from_part == FROM_PART_END)
            .expect("End connect must exist after re-glue");
        assert_eq!(end_conn.to_sheet, id_d, "connector End must re-glue to box D");
    }

    // Single Undo restores glue back to box B!
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let end_conn = page
            .connects
            .iter()
            .find(|c| c.from_sheet == cid && c.from_part == FROM_PART_END)
            .expect("End connect must exist after Undo");
        assert_eq!(end_conn.to_sheet, id_b, "Undo must restore End glue back to box B");
    }
}

#[test]
fn in_group_edit_shows_dimmed_backdrop_and_breadcrumb_exits_on_escape() {
    let (view, mut app) = make_app();
    view.run_cmd(Cmd::InsertRect);
    view.run_cmd(Cmd::InsertEllipse);
    view.run_cmd(Cmd::SelectAll);
    view.run_cmd(Cmd::Group);
    let _ = app.tick();
    let gid = view.canvas.borrow().selected[0];

    // Press Enter on selected group to enter in-group editing mode.
    app.handle_event(key_down(Key::Enter, "", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().editing_group, Some(gid));

    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t.contains("Exit Group (Esc)")),
        "in-group edit breadcrumb bar must be rendered, got: {texts:?}"
    );
    let has_dim_rect = collect_all_node_ids(app.tree()).into_iter().any(|id| {
        matches!(
            app.tree().get(id),
            Some(Node::Rect { fill, .. }) if (fill.a - 0.32).abs() < 0.05
        )
    });
    assert!(has_dim_rect, "in-group editing must emit dimmed backdrop outside active group");

    // Press Escape -> exits group edit mode cleanly.
    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().editing_group, None);
}

#[test]
fn scale_2000_shapes_pan_zoom_stays_under_8000_ops_and_hits_display_cache() {
    use officina_diagram::model::{Color, Diagram, Fill, Shape, ShapeText};

    let mut diagram = Diagram::new();
    diagram.pages[0].width_in = 100.0;
    diagram.pages[0].height_in = 80.0;
    let mut next_id = 1u32;

    // Populate 2,000 shapes in a 50x40 grid across the 100x80 inch page.
    for row in 0..40 {
        for col in 0..50 {
            let sid = next_id;
            next_id += 1;
            let x = 0.5 + col as f64 * 1.95;
            let y = 0.5 + row as f64 * 1.95;
            let mut s = Shape::new_rect(sid, x, y, 1.4, 1.0);
            s.style.fill = Some(Fill::Solid(Color::rgb(
                ((col * 5) % 255) as u8,
                ((row * 6) % 255) as u8,
                210,
            )));
            s.text = ShapeText::plain(format!("N{sid}"));
            diagram.pages[0].add_shape(s);
        }
    }
    diagram.next_id = next_id;
    assert_eq!(diagram.pages[0].shapes.len(), 2_000);

    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(
        Doc::from_diagram("scale_2000.odiagram", diagram),
        dirty.clone(),
        (1280.0, 800.0),
    );
    let mut app = App::new_with_flag(view.clone(), dirty);
    let _ = app.tick();
    assert_eq!(view.display_cache.borrow().misses, 1, "first frame builds display-list cache");

    // Sweep 10%..=800% zoom + pan offsets, verifying cache reuse, < 8,000 resident ops,
    // FILL_MAX_COORD bounds, and ISOLATE_DEPTH <= 3.
    for (step, zoom) in [0.10, 0.25, 0.50, 1.0, 2.0, 4.0, 8.0].into_iter().enumerate() {
        {
            let mut cv = view.canvas.borrow_mut();
            let vp = cv.camera.viewport;
            cv.camera
                .zoom_at(zoom, Point::new(vp.x() + vp.w() * 0.5, vp.y() + vp.h() * 0.5));
            cv.camera.origin_x += (step as f64 - 3.0) * 120.0;
            cv.camera.origin_y -= (step as f64 - 3.0) * 80.0;
        }
        view.changed();
        let _ = app.tick();

        assert!(
            view.last_stats.get().cache_hit,
            "zoom={zoom}: pure pan/zoom frame must hit display-list cache"
        );

        let all_ids = collect_all_node_ids(app.tree());
        assert!(
            all_ids.len() < 8_000,
            "zoom={zoom}: total resident Fresco ops ({}) must stay strictly < 8,000",
            all_ids.len()
        );

        let tree_iso_depth = max_isolate_depth_in_tree(app.tree());
        assert!(
            tree_iso_depth <= 3,
            "zoom={zoom}: ISOLATE_DEPTH {tree_iso_depth} exceeded 3"
        );

        for id in all_ids {
            if let Some(Node::Fill(fp)) = app.tree().get(id) {
                fp.validate()
                    .unwrap_or_else(|e| panic!("zoom={zoom}: FillParams validate failed: {e:?}"));
                for &[x, y] in &fp.points {
                    assert!(
                        x.is_finite()
                            && y.is_finite()
                            && x.abs() <= FILL_MAX_COORD
                            && y.abs() <= FILL_MAX_COORD,
                        "zoom={zoom}: FillParams point ({x}, {y}) exceeded ±FILL_MAX_COORD"
                    );
                }
            }
        }
    }

    assert_eq!(
        view.display_cache.borrow().misses,
        1,
        "display list must never rebuild across pure pan/zoom frames"
    );
    assert!(
        view.display_cache.borrow().hits >= 7,
        "expected >= 7 display-list cache hits"
    );
}

#[test]
fn jpeg_verbatim_pdf_passthrough_and_vdx_format_dispatch() {
    use officina_diagram::model::{Diagram, Fill, Shape};
    use officina_text::layout::FixedFonts;

    assert_eq!(files::format_of("Legacy2003.VDX"), Format::Vdx);

    // Minimal valid SOF0 JPEG header (1x1, 3-component YCbCr) recognized by `officina-pdf` `jpeg_info`.
    let tiny_jpeg: Vec<u8> = vec![
        0xFF, 0xD8, // SOI
        0xFF, 0xC0, // SOF0
        0x00, 0x11, // length = 17
        0x08, // 8-bit precision
        0x00, 0x01, // height = 1
        0x00, 0x01, // width = 1
        0x03, // 3 components
        0x01, 0x11, 0x00,
        0x02, 0x11, 0x00,
        0x03, 0x11, 0x00,
        0xFF, 0xD9, // EOI
    ];

    let mut diagram = Diagram::new();
    let mid = diagram
        .add_media("image/jpeg", tiny_jpeg.clone(), 1, 1)
        .expect("add_media jpeg");
    let mut sh = Shape::new_rect(1, 1.0, 1.0, 2.0, 2.0);
    sh.style.fill = Some(Fill::Picture {
        media: mid,
        crop: [0.0; 4],
    });
    diagram.pages[0].add_shape(sh);

    let pdf = print::render_pdf(&diagram, &PrintConfig::default(), &FixedFonts)
        .expect("render PDF with verbatim JPEG");
    assert!(pdf.starts_with(b"%PDF-1."));
    assert!(
        pdf.windows(b"/DCTDecode".len()).any(|w| w == b"/DCTDecode"),
        "image/jpeg media must pass through verbatim via MediaPayload::Encoded -> /DCTDecode"
    );
    assert!(
        pdf.windows(tiny_jpeg.len()).any(|w| w == tiny_jpeg.as_slice()),
        "verbatim JPEG stream bytes must appear untouched in PDF output"
    );
}

#[test]
fn canvas_click_clears_inline_editors_redo_prunes_selection_and_empty_page_caches() {
    use atrium_diagram::inspector::InspectorAction;

    let (view, mut app) = make_app();

    // 1. Empty page display-list cache hits cleanly across pure pan/zoom frames.
    assert_eq!(view.display_cache.borrow().misses, 1);
    view.set_zoom(1.5);
    let _ = app.tick();
    assert!(view.last_stats.get().cache_hit, "empty page must hit display-list cache");
    assert_eq!(view.display_cache.borrow().misses, 1);

    // 2. Canvas PointerDown clears hidden inspector inline editors & page rename so autofocus works.
    view.run_cmd(Cmd::InsertRect);
    let _ = app.tick();
    view.run_inspector_action(InspectorAction::AddShapeProperty);
    view.run_inspector_action(InspectorAction::BeginEditShapeProperty(0));
    view.run_dock_action(DockAction::BeginRenamePage(0));
    let _ = app.tick();
    assert!(view.inspector_state.borrow().is_editing());
    assert!(view.renaming_page.get().is_some());

    let vp = view.canvas.borrow().camera.viewport;
    let empty_pt = Point::new(vp.x() + 12.0, vp.y() + 12.0);
    app.handle_event(Event::PointerDown { at: empty_pt });
    app.handle_event(Event::PointerUp { at: empty_pt });
    let _ = app.tick();
    assert!(!view.inspector_state.borrow().is_editing(), "canvas click must clear inspector inline edit");
    assert!(view.renaming_page.get().is_none(), "canvas click must clear inline page rename");

    // 3. Cmd::Redo of Delete prunes deleted ShapeId from selection cleanly.
    view.run_cmd(Cmd::SelectAll);
    let sid = view.canvas.borrow().selected[0];
    view.run_cmd(Cmd::DeleteSelected);
    view.run_cmd(Cmd::Undo);
    view.canvas.borrow_mut().selected = vec![sid];
    view.run_cmd(Cmd::Redo);
    assert!(
        view.canvas.borrow().selected.is_empty(),
        "Cmd::Redo after Delete must prune deleted ShapeId from selection"
    );

    // 4. duplicate_page caps long names to MAX_NAME_BYTES and never collides page IDs.
    let long_name = "P".repeat(officina_diagram::model::MAX_NAME_BYTES);
    view.run_dock_action(DockAction::RenamePageTo(0, long_name));
    view.run_dock_action(DockAction::DuplicatePage(0));
    let doc = view.doc.borrow();
    assert_eq!(doc.diagram.pages.len(), 2);
    assert_ne!(doc.diagram.pages[0].id, doc.diagram.pages[1].id);
    assert!(doc.diagram.pages[1].name.len() <= officina_diagram::model::MAX_NAME_BYTES);
}

#[test]
fn rotated_cropped_translucent_image_emits_native_image_xf_and_skips_singular() {
    use atrium_diagram::render::{render_display_list, Camera};
    use fresco_protocol::TextureXfParams;
    use officina_diagram::draw::DrawItem;
    use officina_diagram::model::{Diagram, Fill, Shape, ShapeKind};
    use pergola::geom::Rect;
    use pergola::node::NodeTree;

    ensure_test_picture_decoder();

    let mut diagram = Diagram::new();
    let mid = diagram
        .add_media("image/png", vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4], 100, 20)
        .expect("add_media png");

    // 1. Rotated (20°) + translucent Foreign embedded image shape -> single-image group folds
    // opacity directly into `Node::ImageXf` with zero CPU pixel rotation.
    let mut foreign = Shape::new_rect(10, 2.0, 4.0, 2.0, 1.0);
    foreign.kind = ShapeKind::Foreign { media: Some(mid) };
    foreign.geoms.clear();
    foreign.xform.angle = 20.0_f64.to_radians();
    foreign.style.opacity = Some(0.6);
    diagram.pages[0].add_shape(foreign);

    // 2. Rotated (25°) + UV-cropped Picture fill shape.
    let mut cropped = Shape::new_rect(11, 5.5, 4.0, 2.0, 1.0);
    cropped.xform.angle = 25.0_f64.to_radians();
    cropped.style.fill = Some(Fill::Picture {
        media: mid,
        crop: [0.10, 0.20, 0.15, 0.05],
    });
    diagram.pages[0].add_shape(cropped);

    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(
        Doc::from_diagram("image_xf.odiagram", diagram.clone()),
        dirty.clone(),
        (1280.0, 720.0),
    );
    let mut app = App::new_with_flag(view.clone(), dirty);
    let _ = app.tick();

    let xf_nodes: Vec<_> = collect_all_node_ids(app.tree())
        .into_iter()
        .filter_map(|id| match app.tree().get(id) {
            Some(Node::ImageXf {
                image,
                transform,
                w,
                h,
                uv_rect,
                opacity,
                clip,
            }) => Some((
                image.data().id,
                image.data().width,
                image.data().height,
                *transform,
                *w,
                *h,
                *uv_rect,
                *opacity,
                *clip,
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        xf_nodes.len(),
        2,
        "expected 2 native Node::ImageXf nodes (rotated Foreign + rotated cropped Picture)"
    );

    let mut saw_translucent_foreign = false;
    let mut saw_cropped_picture = false;
    let first_img_id = xf_nodes[0].0;
    for (img_id, iw, ih, transform, w, h, uv_rect, opacity, clip) in &xf_nodes {
        assert_eq!((*iw, *ih), (100, 20), "raw RGBA texture must not be CPU-rotated");
        assert_eq!(*img_id, first_img_id, "both shapes must reuse the same cached ImageId");
        assert!(
            transform[1].abs() > 0.1 && transform[2].abs() > 0.1,
            "rotation must live in ImageXf affine transform, got {transform:?}"
        );
        let wire = TextureXfParams {
            slot_id: 1,
            transform: *transform,
            w: *w,
            h: *h,
            uv_rect: *uv_rect,
            opacity: *opacity,
            clip: *clip,
        };
        wire.validate()
            .unwrap_or_else(|e| panic!("ImageXf wire params must validate: {e}"));
        if (*opacity - 0.6).abs() < 1e-3 && *uv_rect == [0.0, 0.0, 1.0, 1.0] {
            saw_translucent_foreign = true;
        }
        if (uv_rect[0] - 0.10).abs() < 1e-3
            && (uv_rect[1] - 0.20).abs() < 1e-3
            && (uv_rect[2] - 0.85).abs() < 1e-3
            && (uv_rect[3] - 0.95).abs() < 1e-3
        {
            saw_cropped_picture = true;
        }
    }
    assert!(saw_translucent_foreign, "expected translucent rotated Foreign ImageXf");
    assert!(saw_cropped_picture, "expected cropped rotated Picture ImageXf");

    // Pan/zoom must reuse the exact same cached ImageId (no re-decode / re-upload).
    view.set_zoom(1.5);
    let _ = app.tick();
    let zoomed_ids: Vec<u32> = collect_all_node_ids(app.tree())
        .into_iter()
        .filter_map(|id| match app.tree().get(id) {
            Some(Node::ImageXf { image, .. }) => Some(image.data().id),
            _ => None,
        })
        .collect();
    assert_eq!(zoomed_ids, vec![first_img_id, first_img_id]);

    // Singular transform (`det == 0`) must skip safely without emitting an invalid node or panicking.
    let mut tree = NodeTree::new();
    let mut interactions = pergola::interaction::Interactions::default();
    let mut ctx = pergola::view::Ctx::new(&mut tree, &mut interactions, pergola::theme::Semantic::LIGHT);
    let cam = Camera {
        zoom: 1.0,
        origin_x: 0.0,
        origin_y: 0.0,
        viewport: Rect::new(0.0, 0.0, 800.0, 600.0),
    };
    let singular_items = vec![DrawItem::Image {
        shape_id: Some(99),
        media: mid,
        xf: [0.0, 0.0, 0.0, 0.0, 50.0, 50.0],
        w_pt: 100.0,
        h_pt: 20.0,
        crop: [0.0; 4],
    }];
    let stats = render_display_list(&mut ctx, &diagram, 777, &singular_items, &cam);
    assert_eq!(stats.canvas_ops_emitted, 0, "singular Image transform must be skipped safely");
}

#[test]
fn auto_layout_arrange_match_size_fit_page_and_single_undo() {
    use atrium_diagram::inspector::InspectorAction;
    use atrium_diagram::palette::ENTRIES;
    use officina_diagram::layout::{LayoutAlgorithm, LayoutDir, MatchSizeMode};
    use officina_diagram::model::TO_PART_WHOLE_SHAPE;

    // Verify all Wave 3 layout & arrange commands are exposed in the Command Palette.
    for required in [
        "Layout: Top-Down",
        "Layout: Left-Right",
        "Layout: Bottom-Up",
        "Layout: Right-Left",
        "Layout: Org Tree",
        "Layout: Network",
        "Distribute Horizontally",
        "Distribute Vertically",
        "Match Width",
        "Match Height",
        "Match Size",
        "Fit Page to Content",
    ] {
        assert!(
            ENTRIES.iter().any(|e| e.label == required),
            "Command Palette missing entry {required:?}"
        );
    }

    let (view, mut app) = make_app();
    // Build a 3-node tree (Root -> Left, Root -> Right) stacked on top of each other initially.
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let root = Shape::new_rect(10, 4.0, 4.0, 2.0, 1.0);
        let left = Shape::new_rect(11, 4.0, 4.0, 1.2, 0.8);
        let right = Shape::new_rect(12, 4.0, 4.0, 1.6, 1.4);
        let c1 = Shape::new_connector(13, 5.0, 4.0, 4.6, 4.0);
        let c2 = Shape::new_connector(14, 5.0, 4.0, 4.8, 4.0);
        doc.run(
            "Setup Graph",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(root), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(left), parent: None, z_index: 1 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(right), parent: None, z_index: 2 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(c1), parent: None, z_index: 3 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(c2), parent: None, z_index: 4 },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 0,
                    connect: Connect {
                        from_sheet: 13,
                        from_cell: "BeginX".into(),
                        from_part: FROM_PART_BEGIN,
                        to_sheet: 10,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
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
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    },
                },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 2,
                    connect: Connect {
                        from_sheet: 14,
                        from_cell: "BeginX".into(),
                        from_part: FROM_PART_BEGIN,
                        to_sheet: 10,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    },
                },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 3,
                    connect: Connect {
                        from_sheet: 14,
                        from_cell: "EndX".into(),
                        from_part: FROM_PART_END,
                        to_sheet: 12,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    },
                },
            ],
        );
    }

    let snapshot_positions = || {
        let d = view.doc.borrow();
        let p = d.current_page().unwrap();
        (
            p.width_in,
            p.height_in,
            p.shape(10).unwrap().xform,
            p.shape(11).unwrap().xform,
            p.shape(12).unwrap().xform,
        )
    };
    let before = snapshot_positions();

    // 1. Hierarchical Top-Down layout -> root placed above children, single Undo restores exact state.
    view.run_cmd(Cmd::LayoutTopDown);
    let _ = app.tick();
    let after_td = snapshot_positions();
    assert!(
        after_td.2.pin_y > after_td.3.pin_y && after_td.2.pin_y > after_td.4.pin_y,
        "TopToBottom layout must place root above children (Y-up), got root={:?}, left={:?}, right={:?}",
        after_td.2,
        after_td.3,
        after_td.4
    );
    view.run_cmd(Cmd::Undo);
    assert_eq!(snapshot_positions(), before, "single Undo must revert TopToBottom layout");

    // 2. Org Tree layout (via InspectorAction) -> root centered above children, single Undo restores.
    view.run_inspector_action(InspectorAction::AutoLayout(LayoutAlgorithm::Tree(
        LayoutDir::TopToBottom,
    )));
    let _ = app.tick();
    let after_tree = snapshot_positions();
    assert!(
        after_tree.2.pin_y > after_tree.3.pin_y && after_tree.2.pin_y > after_tree.4.pin_y,
        "Tree layout must place root above children"
    );
    assert!(
        (after_tree.3.pin_x - after_tree.4.pin_x).abs() > 0.5,
        "Tree layout must separate sibling children horizontally"
    );
    view.run_cmd(Cmd::Undo);
    assert_eq!(snapshot_positions(), before, "single Undo must revert Tree layout");

    // 3. Match Size (Both) -> shapes 11 & 12 adopt shape 10's 2.0x1.0 size, single Undo restores.
    view.canvas.borrow_mut().selected = vec![10, 11, 12];
    view.run_inspector_action(InspectorAction::MatchSize(MatchSizeMode::Both));
    let after_match = snapshot_positions();
    assert!((after_match.3.width - 2.0).abs() < 1e-6 && (after_match.3.height - 1.0).abs() < 1e-6);
    assert!((after_match.4.width - 2.0).abs() < 1e-6 && (after_match.4.height - 1.0).abs() < 1e-6);
    view.run_cmd(Cmd::Undo);
    assert_eq!(snapshot_positions(), before, "single Undo must revert Match Size");

    // 4. Layout Top-Down followed by Fit Page to Content -> page shrinks to content + 0.5 in margin, single Undo restores!
    view.run_cmd(Cmd::LayoutTopDown);
    let before_fit = snapshot_positions();
    view.run_cmd(Cmd::FitPageToContent);
    let after_fit = snapshot_positions();
    assert!(
        after_fit.0 < before_fit.0 || after_fit.1 < before_fit.1,
        "Fit Page to Content must resize page to tightly fit content (before={}x{}, after={}x{})",
        before_fit.0,
        before_fit.1,
        after_fit.0,
        after_fit.1
    );
    view.run_cmd(Cmd::Undo);
    assert_eq!(
        snapshot_positions(),
        before_fit,
        "single Undo must restore pre-FitPageToContent page size and coordinates"
    );
}

#[test]
fn vsd_format_dispatch_and_1280x720_bottom_bars_fully_visible() {
    use officina_diagram::model::{Diagram, Page};
    use officina_text::layout::FixedFonts;

    assert_eq!(files::format_of("Legacy2007.vsd"), Format::Vsd);
    assert_eq!(files::format_of("ARCHIVE.VSD"), Format::Vsd);
    assert!(files::is_import_only("Legacy2007.vsd"));
    assert!(files::is_import_only("Legacy2003.vdx"));
    assert!(!files::is_import_only("Modern.vsdx"));
    assert!(!files::is_import_only("Native.odiagram"));

    // Encoding Format::Vsd falls back safely to native `.odiagram` bytes (view/import-only format).
    let doc = Doc::new("Legacy2007.vsd");
    let encoded = files::encode(&doc, Format::Vsd, &FixedFonts).expect("encode Vsd fallback");
    assert!(encoded.starts_with(b"OFFICINA"));

    // Verify 1280x720 layout keeps both Page Tabs and Status Bar 100% visible inside y in 0..=720.
    let mut diagram = Diagram::new();
    diagram.pages[0].name = "Architecture".into();
    let mut bg = Page::new(2, "TitleBlock");
    bg.is_background = true;
    diagram.pages.push(bg);
    diagram.pages[0].back_page = Some(2);

    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(
        Doc::from_diagram("wave3_1280x720.odiagram", diagram),
        dirty.clone(),
        (1280.0, 720.0),
    );
    let mut app = App::new_with_flag(view, dirty);
    let _ = app.tick();

    let mut saw_arch_tab = false;
    let mut saw_bg_tab = false;
    let mut saw_status_zoom = false;
    for id in collect_all_node_ids(app.tree()) {
        if let Some(Node::Text { rect, content, .. }) = app.tree().get(id) {
            if content == "Architecture" && rect.y() >= 690.0 {
                assert!(
                    rect.y() + rect.h() <= 720.0,
                    "Architecture page tab cropped below 720px: {rect:?}"
                );
                saw_arch_tab = true;
            } else if content.contains("TitleBlock") && rect.y() >= 690.0 {
                assert!(
                    rect.y() + rect.h() <= 720.0,
                    "TitleBlock page tab cropped below 720px: {rect:?}"
                );
                saw_bg_tab = true;
            } else if content.ends_with('%') && rect.y() >= 690.0 {
                assert!(
                    rect.y() + rect.h() <= 720.0,
                    "Status bar zoom cropped below 720px: {rect:?}"
                );
                saw_status_zoom = true;
            }
        }
    }
    assert!(saw_arch_tab, "expected Architecture page tab visible at 1280x720");
    assert!(saw_bg_tab, "expected [BG] TitleBlock page tab visible at 1280x720");
    assert!(saw_status_zoom, "expected unified ZoomStatusBar visible at 1280x720");
}

#[test]
fn smart_find_replace_across_pages_text_shape_data_layers_and_single_undo() {
    use atrium_diagram::find::MatchKind;
    use officina_diagram::model::{Diagram, Page};

    let mut diagram = Diagram::new();
    diagram.pages[0].name = "Page-1".into();
    diagram.pages[0].layers.push(Layer {
        id: 7,
        name: "Gateway Tier".into(),
        ..Default::default()
    });
    let mut s1 = Shape::new_rect(10, 1.0, 6.0, 1.5, 1.0);
    s1.text = ShapeText::plain("Primary Gateway");
    let mut s2 = Shape::new_rect(11, 4.0, 4.0, 1.5, 1.0);
    s2.text = ShapeText::plain("DB Node");
    s2.properties.push(ShapeProperty {
        name: "Role".into(),
        label: "Role".into(),
        prop_type: PropType::String,
        value: "Gateway Proxy".into(),
        ..Default::default()
    });
    let mut s3 = Shape::new_rect(12, 8.0, 2.0, 1.5, 1.0);
    s3.text = ShapeText::plain("Cache");
    s3.layer_members.push(7);
    diagram.pages[0].add_shape(s1);
    diagram.pages[0].add_shape(s2);
    diagram.pages[0].add_shape(s3);

    let mut p2 = Page::new(2, "Page-2");
    let mut s4 = Shape::new_rect(20, 7.5, 6.5, 1.8, 1.0);
    s4.text = ShapeText::plain("Backup GATEWAY");
    p2.add_shape(s4);
    diagram.pages.push(p2);
    diagram.next_id = 30;

    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(Doc::from_diagram("find.odiagram", diagram), dirty.clone(), (1280.0, 800.0));
    let mut app = App::new_with_flag(view.clone(), dirty);
    let _ = app.tick();

    // Cmd/Ctrl+F opens the Find & Replace bar.
    app.handle_event(key_down(
        Key::Char,
        "f",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    let _ = app.tick();
    assert!(view.find.borrow().open, "Ctrl+F must open Smart Find & Replace");

    // Search active page: matches shape text (10), Shape Data value (11), and Layer name (12).
    view.set_find_query("gateway");
    let _ = app.tick();
    {
        let f = view.find.borrow();
        assert_eq!(f.matches.len(), 3, "active page should match text + shape data + layer");
        assert_eq!(f.matches[0].shape_id, 10);
        assert_eq!(f.matches[0].kind, MatchKind::Text);
        assert_eq!(f.matches[1].shape_id, 11);
        assert_eq!(f.matches[1].kind, MatchKind::ShapeData);
        assert_eq!(f.matches[2].shape_id, 12);
        assert_eq!(f.matches[2].kind, MatchKind::Layer);
    }

    // Expand scope to All Pages -> picks up shape 20 on Page-2.
    view.set_find_all_pages(true);
    let _ = app.tick();
    assert_eq!(view.find.borrow().matches.len(), 4);

    // Zoom in so camera centering changes visibly between matches.
    view.set_zoom(2.0);
    let _ = app.tick();

    // Navigate Next -> 11 -> 12 -> 20 (switches to Page-2 and centers viewport on shape 20).
    let m1 = view.find_next().expect("match 2");
    assert_eq!(m1.shape_id, 11);
    let m2 = view.find_next().expect("match 3");
    assert_eq!(m2.shape_id, 12);
    let m3 = view.find_next().expect("match 4 on Page-2");
    assert_eq!(m3.page_idx, 1);
    assert_eq!(m3.shape_id, 20);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().page_idx, 1, "Next Match must switch to Page-2");
    assert_eq!(view.canvas.borrow().selected, vec![20]);
    {
        let cam = view.canvas.borrow().camera;
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let center_pt = cam.in_to_screen(page.height_in, 7.5 + 0.9, 6.5 + 0.5);
        let vp_cx = cam.viewport.x() + cam.viewport.w() * 0.5;
        let vp_cy = cam.viewport.y() + cam.viewport.h() * 0.5;
        assert!(
            (center_pt.x - vp_cx).abs() < 2.0 && (center_pt.y - vp_cy).abs() < 2.0,
            "viewport must auto-center onto active match: shape={center_pt:?} vp=({vp_cx},{vp_cy})"
        );
    }

    // Prev Match returns to Page-1 shape 12.
    let prev = view.find_prev().expect("prev match");
    assert_eq!(prev.page_idx, 0);
    assert_eq!(prev.shape_id, 12);
    assert_eq!(view.doc.borrow().page_idx, 0);

    // Replace All updates matching shape text across BOTH pages in ONE atomic undoable transaction.
    view.set_find_replacement("Ingress");
    let edits_before = view.doc.borrow().edits;
    let replaced = view.find_replace_all();
    let _ = app.tick();
    assert_eq!(replaced, 2, "only shapes with matching text (10 & 20) should be replaced");
    assert_eq!(
        view.doc.borrow().edits,
        edits_before + 1,
        "Replace All must commit as a single atomic Doc transaction"
    );
    {
        let doc = view.doc.borrow();
        assert_eq!(doc.diagram.pages[0].shape(10).unwrap().text.plain_string(), "Primary Ingress");
        assert_eq!(doc.diagram.pages[0].shape(11).unwrap().text.plain_string(), "DB Node");
        assert_eq!(doc.diagram.pages[0].shape(12).unwrap().text.plain_string(), "Cache");
        assert_eq!(doc.diagram.pages[1].shape(20).unwrap().text.plain_string(), "Backup Ingress");
    }

    // Single Undo restores BOTH pages cleanly.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        assert_eq!(doc.diagram.pages[0].shape(10).unwrap().text.plain_string(), "Primary Gateway");
        assert_eq!(doc.diagram.pages[1].shape(20).unwrap().text.plain_string(), "Backup GATEWAY");
    }
}

#[test]
fn double_click_1d_connector_edits_inline_label_with_white_halo_and_undoes() {
    use atrium_diagram::frame::CONNECTOR_HALO_WHITE;

    let (view, mut app) = make_app();
    let cid = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut c = Shape::new_connector(15, 2.0, 4.0, 6.0, 4.0);
        c.geoms = vec![GeomSection {
            ix: 0,
            no_fill: true,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: 4.0, y: 0.0 },
            ],
            ..Default::default()
        }];
        c.xform.pin_x = 2.0;
        c.xform.pin_y = 4.0;
        c.xform.loc_pin_x = 0.0;
        c.xform.loc_pin_y = 0.0;
        c.xform.angle = 0.0;
        assert!(c.style.text_bkgnd.is_none());
        doc.run(
            "Add Connector",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape {
                    page_id: pid,
                    shape: Box::new(c),
                    parent: None,
                    z_index: 0,
                },
            ],
        );
        15
    };
    let _ = app.tick();

    let mid_screen = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        cam.in_to_screen(page.height_in, 4.0, 4.0)
    };

    // Double-click directly on the 1D connector's midpoint.
    app.handle_event(Event::PointerDown { at: mid_screen });
    app.handle_event(Event::PointerUp { at: mid_screen });
    let _ = app.tick();
    app.handle_event(Event::PointerDown { at: mid_screen });
    app.handle_event(Event::PointerUp { at: mid_screen });
    let _ = app.tick();

    assert!(
        view.canvas.borrow().text_edit.is_some(),
        "double-clicking a 1D connector must open inline FrameEdit"
    );

    // Type text and verify Escape cancels both text and white halo without touching history.
    let edits_before = view.doc.borrow().edits;
    for ch in ["N", "o"] {
        app.handle_event(key_down(Key::Char, ch, Modifiers::default()));
    }
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(cid).unwrap().style.text_bkgnd,
        Some(CONNECTOR_HALO_WHITE),
        "live connector typing must preview white halo background"
    );
    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(view.canvas.borrow().text_edit.is_none());
    assert_eq!(view.doc.borrow().edits, edits_before);
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(cid).unwrap();
        assert_eq!(sh.text.plain_string(), "");
        assert!(sh.style.text_bkgnd.is_none(), "Escape must restore original text_bkgnd");
    }

    // Double-click again on the (now already-selected!) 1D connector midpoint, type "gRPC", commit with Enter.
    app.handle_event(Event::PointerDown { at: mid_screen });
    app.handle_event(Event::PointerUp { at: mid_screen });
    let _ = app.tick();
    app.handle_event(Event::PointerDown { at: mid_screen });
    app.handle_event(Event::PointerUp { at: mid_screen });
    let _ = app.tick();
    assert!(view.canvas.borrow().text_edit.is_some());

    for ch in ["g", "R", "P", "C"] {
        app.handle_event(key_down(Key::Char, ch, Modifiers::default()));
    }
    app.handle_event(key_down(Key::Enter, "", Modifiers::default()));
    let _ = app.tick();

    assert!(view.canvas.borrow().text_edit.is_none());
    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(cid).unwrap();
        assert_eq!(sh.text.plain_string(), "gRPC");
        assert_eq!(
            sh.style.text_bkgnd,
            Some(CONNECTOR_HALO_WHITE),
            "committed 1D connector label must have white halo text_bkgnd"
        );
        assert!(sh.text.xform.is_some(), "connector label should get centered midpoint TextTransform");
    }

    // Single Undo restores both empty text and `text_bkgnd == None`.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(cid).unwrap();
        assert_eq!(sh.text.plain_string(), "");
        assert!(sh.style.text_bkgnd.is_none(), "single Undo must revert connector halo too");
    }
}

#[test]
fn port_ring_drag_to_connect_in_select_mode_glues_and_escape_cancels() {
    use atrium_diagram::canvas::Tool;

    let (view, mut app) = make_app();
    let (id_a, id_b) = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let a = Shape::new_rect(10, 1.5, 3.5, 1.5, 1.0);
        let b = Shape::new_rect(11, 5.5, 3.5, 1.5, 1.0);
        doc.run(
            "Add Two Boxes",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(a), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(b), parent: None, z_index: 1 },
            ],
        );
        (10, 11)
    };
    assert_eq!(view.canvas.borrow().tool, Tool::Select);
    let _ = app.tick();

    let (port_a_east, port_b_west) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        (
            cam.in_to_screen(page.height_in, 3.0, 4.0),
            cam.in_to_screen(page.height_in, 5.5, 4.0),
        )
    };

    // Hover Box A's East port in Select mode -> port ring highlights!
    app.handle_event(Event::PointerMove { at: port_a_east });
    let _ = app.tick();
    assert_eq!(
        view.canvas.borrow().hover_port,
        Some((id_a, 1)),
        "hovering near Box A's East port in Select mode must light up hover_port"
    );

    // Drag from Box A's East port toward Box B, then press Escape -> cancels cleanly with 0 connectors!
    let edits_before = view.doc.borrow().edits;
    app.handle_event(Event::PointerDown { at: port_a_east });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: port_b_west });
    let _ = app.tick();
    assert!(view.canvas.borrow().is_dragging());
    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.canvas.borrow().is_dragging());
    assert_eq!(view.doc.borrow().edits, edits_before);
    assert_eq!(
        view.doc.borrow().current_page().unwrap().connects.len(),
        0,
        "Escape must cancel port-ring drag-to-connect without creating a connector"
    );

    // Drag from Box A's East port to Box B's West port in Select mode and release -> glued orthogonal connector!
    assert_eq!(view.canvas.borrow().tool, Tool::Select);
    app.handle_event(Event::PointerDown { at: port_a_east });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: port_b_west });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: port_b_west });
    let _ = app.tick();

    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let conn = page.shapes.iter().find(|s| s.is_1d).expect("connector created");
        assert_eq!(page.connects.len(), 2, "connector must glue to both A and B");
        assert_eq!(page.connects[0].from_sheet, conn.id);
        assert_eq!(page.connects[0].to_sheet, id_a);
        assert_eq!(page.connects[1].from_sheet, conn.id);
        assert_eq!(page.connects[1].to_sheet, id_b);
    }

    // Single Undo removes both the connector and its connects.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert!(page.shapes.iter().all(|s| !s.is_1d));
        assert!(page.connects.is_empty());
    }
}

#[test]
fn format_painter_copies_and_applies_full_style_in_single_undo() {
    use officina_diagram::model::{CharStyle, Color as ModelColor, DashPattern, Fill, Shadow, Stroke};

    let (view, mut app) = make_app();
    let (id_src, id_dst1, id_dst2) = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut src = Shape::new_rect(10, 1.0, 4.0, 1.5, 1.0);
        src.style.fill = Some(Fill::Solid(ModelColor::rgb(0x25, 0x63, 0xEB)));
        src.style.stroke = Some(Stroke {
            color: Some(ModelColor::rgb(0xDC, 0x26, 0x26)),
            width_pt: 2.5,
            dash: DashPattern::DashDot,
            begin_arrow: 13,
            end_arrow: 4,
            ..Default::default()
        });
        src.style.shadow = Some(Shadow {
            color: ModelColor::rgb(0, 0, 0),
            offset_x_in: 0.05,
            offset_y_in: -0.05,
            blur_pt: 4.0,
            opacity: 0.3,
        });
        src.style.opacity = Some(0.75);
        src.text = ShapeText::plain("Source");
        src.text.char_styles[0] = CharStyle {
            ix: 0,
            font: "IBM Plex Sans".into(),
            size_pt: 14.0,
            color: ModelColor::rgb(0xFF, 0xFF, 0xFF),
            bold: true,
            italic: true,
            underline: true,
            strike: false,
        };

        let mut dst1 = Shape::new_rect(11, 4.0, 4.0, 1.5, 1.0);
        dst1.text = ShapeText::plain("Target One");
        let mut dst2 = Shape::new_rect(12, 7.0, 4.0, 1.5, 1.0);
        dst2.text = ShapeText::plain("Target Two");

        doc.run(
            "Add Format Painter Shapes",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(src), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(dst1), parent: None, z_index: 1 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(dst2), parent: None, z_index: 2 },
            ],
        );
        (10, 11, 12)
    };
    let _ = app.tick();

    // Copy style from Source with Ctrl+Shift+C.
    view.canvas.borrow_mut().selected = vec![id_src];
    let _ = app.tick();
    app.handle_event(key_down(
        Key::Char,
        "c",
        Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        },
    ));
    let _ = app.tick();
    assert!(view.copied_format.borrow().is_some(), "Ctrl+Shift+C must capture CopiedFormat");

    // Select both targets and apply with Ctrl+Shift+V.
    let edits_before = view.doc.borrow().edits;
    view.canvas.borrow_mut().selected = vec![id_dst1, id_dst2];
    let _ = app.tick();
    app.handle_event(key_down(
        Key::Char,
        "v",
        Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        },
    ));
    let _ = app.tick();

    assert_eq!(
        view.doc.borrow().edits,
        edits_before + 1,
        "Format Painter apply must commit in one atomic undoable transaction"
    );
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        for (id, expected_text) in [(id_dst1, "Target One"), (id_dst2, "Target Two")] {
            let sh = page.shape(id).unwrap();
            assert_eq!(sh.text.plain_string(), expected_text, "text content must be preserved");
            assert_eq!(sh.style.fill, Some(Fill::Solid(ModelColor::rgb(0x25, 0x63, 0xEB))));
            let st = sh.style.stroke.as_ref().unwrap();
            assert_eq!(st.dash, DashPattern::DashDot);
            assert_eq!(st.begin_arrow, 13);
            assert_eq!(st.end_arrow, 4);
            assert!(sh.style.shadow.is_some());
            assert_eq!(sh.style.opacity, Some(0.75));
            let cs = &sh.text.char_styles[0];
            assert!(cs.bold && cs.italic && cs.underline);
            assert!((cs.size_pt - 14.0).abs() < 1e-6);
        }
    }

    // Single Undo restores both targets cleanly.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        for id in [id_dst1, id_dst2] {
            let sh = page.shape(id).unwrap();
            assert_eq!(sh.style.opacity, None);
            assert!(sh.style.shadow.is_none());
            assert_eq!(sh.style.stroke.as_ref().unwrap().dash, DashPattern::Solid);
            assert!(!sh.text.char_styles[0].bold);
        }
    }
}

#[test]
fn minimap_toggle_click_to_pan_and_op_coord_budgets() {
    use atrium_diagram::render::compute_minimap_layout;

    let (view, mut app) = make_app();
    // Populate 300 shapes (far exceeding MINIMAP_MAX_SHAPES = 96) to verify strict op cap.
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut ops = Vec::with_capacity(301);
        for i in 0..300u32 {
            let col = (i % 20) as f64;
            let row = (i / 20) as f64;
            let s = Shape::new_rect(100 + i, 0.3 + col * 0.5, 0.3 + row * 0.5, 0.35, 0.3);
            ops.push(DiagramOp::InsertShape {
                page_id: pid,
                shape: Box::new(s),
                parent: None,
                z_index: i as usize,
            });
        }
        ops.push(DiagramOp::SetNextId { next_id: 500 });
        doc.run("Populate 300 Shapes", ops);
    }
    let _ = app.tick();

    assert!(view.minimap_open.get());
    let stats_on = view.last_stats.get();
    assert!(
        stats_on.minimap_ops_emitted > 0 && stats_on.minimap_ops_emitted < 120,
        "mini-map must emit >0 and strictly <120 lightweight ops (got {})",
        stats_on.minimap_ops_emitted
    );

    // 'm' toggles Mini-map off and back on.
    app.handle_event(key_down(Key::Char, "m", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.minimap_open.get());
    assert_eq!(view.last_stats.get().minimap_ops_emitted, 0);

    app.handle_event(key_down(Key::Char, "m", Modifiers::default()));
    let _ = app.tick();
    assert!(view.minimap_open.get());
    assert!(view.last_stats.get().minimap_ops_emitted < 120);

    // Zoom in and click inside the mini-map near (9.2 in, 6.8 in) -> pans main camera center there!
    view.set_zoom(2.5);
    let _ = app.tick();

    let (click_pt, target_in, old_center_in) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        let layout = compute_minimap_layout(cam.viewport, page).expect("minimap layout");
        let target = (9.2, 6.8);
        let pt = layout.in_to_screen(target.0, target.1);
        let vp_center = Point::new(
            cam.viewport.x() + cam.viewport.w() * 0.5,
            cam.viewport.y() + cam.viewport.h() * 0.5,
        );
        let old_c = cam.screen_to_in(page.height_in, vp_center);
        (pt, target, old_c)
    };

    app.handle_event(Event::PointerDown { at: click_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: click_pt });
    let _ = app.tick();

    let new_center_in = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        let vp_center = Point::new(
            cam.viewport.x() + cam.viewport.w() * 0.5,
            cam.viewport.y() + cam.viewport.h() * 0.5,
        );
        cam.screen_to_in(page.height_in, vp_center)
    };
    assert!(
        (new_center_in.0 - old_center_in.0).hypot(new_center_in.1 - old_center_in.1) > 1.0,
        "clicking mini-map must pan camera: old={old_center_in:?} new={new_center_in:?}"
    );
    assert!(
        (new_center_in.0 - target_in.0).abs() < 0.25 && (new_center_in.1 - target_in.1).abs() < 0.25,
        "camera center should land on clicked mini-map target {target_in:?}, got {new_center_in:?}"
    );

    // Every emitted FillParams stays strictly within FILL_MAX_COORD.
    for id in collect_all_node_ids(app.tree()) {
        if let Some(Node::Fill(fp)) = app.tree().get(id) {
            fp.validate().expect("FillParams valid");
            for &[x, y] in &fp.points {
                assert!(x.is_finite() && y.is_finite() && x.abs() <= FILL_MAX_COORD && y.abs() <= FILL_MAX_COORD);
            }
        }
    }
}

#[test]
fn mermaid_and_dot_format_dispatch_and_import_only_save_as() {
    use officina_text::layout::FixedFonts;

    assert_eq!(files::format_of("architecture.mmd"), Format::Mermaid);
    assert_eq!(files::format_of("FLOW.MMD"), Format::Mermaid);
    assert_eq!(files::format_of("graph.dot"), Format::Dot);
    assert_eq!(files::format_of("TOPOLOGY.DOT"), Format::Dot);

    assert!(files::is_import_only("architecture.mmd"));
    assert!(files::is_import_only("graph.dot"));
    assert!(!files::is_import_only("diagram.odiagram"));
    assert!(!files::is_import_only("diagram.vsdx"));

    // Explicit Mermaid and Graphviz DOT code export produces valid UTF-8 diagram source.
    let mut doc = Doc::new("architecture.mmd");
    let pid = doc.current_page_id().unwrap();
    let mut s = Shape::new_rect(10, 1.0, 4.0, 1.5, 1.0);
    s.text = ShapeText::plain("API Gateway");
    doc.run(
        "Add Box",
        vec![DiagramOp::InsertShape {
            page_id: pid,
            shape: Box::new(s),
            parent: None,
            z_index: 0,
        }],
    );

    let mmd = String::from_utf8(
        files::encode(&doc, Format::Mermaid, &FixedFonts).expect("encode Mermaid"),
    )
    .expect("utf8 mmd");
    assert!(mmd.starts_with("flowchart "), "expected Mermaid header, got: {mmd}");
    assert!(mmd.contains("API Gateway"), "expected node label in Mermaid: {mmd}");

    let dot = String::from_utf8(
        files::encode(&doc, Format::Dot, &FixedFonts).expect("encode DOT"),
    )
    .expect("utf8 dot");
    assert!(dot.starts_with("digraph "), "expected DOT header, got: {dot}");
    assert!(dot.contains("API Gateway"), "expected node label in DOT: {dot}");
}

// ── Wave 5 Pro Vector Tools, Layer CRUD, and .drawio Tests ───────────────────

#[test]
fn wave5_boolean_ops_union_subtract_fragment_and_single_undo() {
    use atrium_diagram::inspector::InspectorAction;
    use atrium_diagram::palette::ENTRIES;
    use officina_diagram::boolean::{extract_shape_rings_page, polygon_area, BoolOp};

    let (view, mut app) = make_app();
    // Place two overlapping 3x3 rectangles:
    // A = [1..4] x [1..4] (area 9), B = [2.5..5.5] x [2..5] (area 9), overlap = 3.
    {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let a = Shape::new_rect(10, 1.0, 1.0, 3.0, 3.0);
        let b = Shape::new_rect(11, 2.5, 2.0, 3.0, 3.0);
        doc.run(
            "Add Overlapping Rects",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(a), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(b), parent: None, z_index: 1 },
            ],
        );
    }
    view.canvas.borrow_mut().selected = vec![10, 11];
    view.inspector_open.set(true);
    view.inspector_state.borrow().shell.select_tab(1); // Arrange tab
    view.changed();
    let _ = app.tick();

    // Inspector Arrange tab surfaces Boolean ops when 2+ shapes are selected, and Palette exposes all 5.
    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t == "BOOLEAN OPS") && texts.iter().any(|t| t == "Union"),
        "expected BOOLEAN OPS controls in Inspector Arrange tab when 2 shapes selected"
    );
    for lbl in [
        "Boolean: Union",
        "Boolean: Subtract",
        "Boolean: Intersect",
        "Boolean: Exclude",
        "Boolean: Fragment",
    ] {
        assert!(
            ENTRIES.iter().any(|e| e.label == lbl),
            "Command Palette missing {lbl}"
        );
    }

    // 1. Union via Cmd::BoolUnion -> 1 shape (area = 15.0) + single Undo restores A & B.
    let edits_before = view.doc.borrow().edits;
    view.run_cmd(Cmd::BoolUnion);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    assert_eq!(view.canvas.borrow().selected.len(), 1);
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert_eq!(page.top_level.len(), 1);
        let rid = view.canvas.borrow().selected[0];
        let (rings, _) = extract_shape_rings_page(&doc.diagram, page, rid).unwrap();
        assert!((polygon_area(&rings) - 15.0).abs() < 1e-4);
    }
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().current_page().unwrap().top_level.len(), 2);

    // 2. Subtract via InspectorAction::Boolean -> 1 shape (area = 6.0) + single Undo restores A & B.
    view.canvas.borrow_mut().selected = vec![10, 11];
    view.run_inspector_action(InspectorAction::Boolean(BoolOp::Subtract));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().selected.len(), 1);
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert_eq!(page.top_level.len(), 1);
        let rid = view.canvas.borrow().selected[0];
        let (rings, _) = extract_shape_rings_page(&doc.diagram, page, rid).unwrap();
        assert!((polygon_area(&rings) - 6.0).abs() < 1e-4);
    }
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().current_page().unwrap().top_level.len(), 2);

    // 3. Fragment via Cmd::BoolFragment -> 3 non-overlapping fragments (total area = 15.0) + single Undo!
    view.canvas.borrow_mut().selected = vec![10, 11];
    view.run_cmd(Cmd::BoolFragment);
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().selected.len(), 3);
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert_eq!(page.top_level.len(), 3);
        let total_area: f64 = view
            .canvas
            .borrow()
            .selected
            .iter()
            .map(|&rid| {
                let (rings, _) = extract_shape_rings_page(&doc.diagram, page, rid).unwrap();
                polygon_area(&rings)
            })
            .sum();
        assert!((total_area - 15.0).abs() < 1e-4);
    }
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert_eq!(page.top_level.len(), 2);
        assert!(page.shape(10).is_some() && page.shape(11).is_some());
    }
}

#[test]
fn wave5_freehand_pen_tool_drag_bezier_escape_cancel_and_undo() {
    use atrium_diagram::canvas::Tool;

    let (view, mut app) = make_app();

    // Activate Pen tool with 'p' key.
    app.handle_event(key_down(Key::Char, "p", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().tool, Tool::Pen);

    let pts_screen: Vec<Point> = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        (0..=16)
            .map(|i| {
                let t = i as f64 / 16.0;
                let x = 2.0 + t * 4.0;
                let y = 4.0 + (t * std::f64::consts::TAU).sin() * 0.85;
                cam.in_to_screen(page.height_in, x, y)
            })
            .collect()
    };

    // 1. Drag halfway then press Escape -> cancels cleanly with 0 shapes and 0 history edits!
    let edits_before = view.doc.borrow().edits;
    app.handle_event(Event::PointerDown { at: pts_screen[0] });
    for &p in &pts_screen[1..8] {
        app.handle_event(Event::PointerMove { at: p });
    }
    let _ = app.tick();
    assert!(view.canvas.borrow().is_dragging());
    assert!(view.canvas.borrow().overlay_state(None).live_freehand_pts.len() >= 5);

    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.canvas.borrow().is_dragging());
    assert_eq!(view.doc.borrow().edits, edits_before);
    assert_eq!(view.doc.borrow().current_page().unwrap().shapes.len(), 0);
    assert!(!view.doc.borrow().can_redo());

    // 2. Drag full S-curve and release PointerUp -> fits smooth cubic Bézier shape in 1 undoable op!
    assert_eq!(view.canvas.borrow().tool, Tool::Pen);
    app.handle_event(Event::PointerDown { at: pts_screen[0] });
    for &p in &pts_screen[1..] {
        app.handle_event(Event::PointerMove { at: p });
    }
    app.handle_event(Event::PointerUp { at: *pts_screen.last().unwrap() });
    let _ = app.tick();

    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    assert_eq!(view.canvas.borrow().selected.len(), 1);
    let sid = view.canvas.borrow().selected[0];
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(sid).unwrap();
        assert!(!sh.geoms.is_empty());
        let has_cubic = sh.geoms[0]
            .rows
            .iter()
            .any(|r| matches!(r, GeomRow::RelCubBezTo { .. }));
        assert!(
            has_cubic,
            "smooth S-curve freehand drag should fit RelCubBezTo segments, got: {:?}",
            sh.geoms[0].rows
        );
    }

    // 3. Single Undo removes the freehand shape cleanly.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().current_page().unwrap().shapes.len(), 0);
}

#[test]
fn wave5_vertex_edit_mode_drag_escape_delete_vertex_and_undo() {
    use atrium_diagram::canvas::Tool;
    use officina_diagram::path_edit::{extract_editable_vertices, HandleKind};

    let (view, mut app) = make_app();
    // Insert a 5-vertex closed pentagon so we can test drag, Escape cancel, commit, and Delete vertex!
    let sid = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let mut s = Shape::new_rect(10, 2.0, 2.0, 3.0, 3.0);
        s.geoms = vec![GeomSection {
            ix: 0,
            no_fill: false,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: 3.0, y: 0.0 },
                GeomRow::LineTo { x: 3.0, y: 2.0 },
                GeomRow::LineTo { x: 1.5, y: 3.0 },
                GeomRow::LineTo { x: 0.0, y: 2.0 },
                GeomRow::LineTo { x: 0.0, y: 0.0 },
            ],
            ..Default::default()
        }];
        doc.run(
            "Add Pentagon",
            vec![
                DiagramOp::SetNextId { next_id: 20 },
                DiagramOp::InsertShape {
                    page_id: pid,
                    shape: Box::new(s),
                    parent: None,
                    z_index: 0,
                },
            ],
        );
        10
    };
    view.canvas.borrow_mut().selected = vec![sid];
    view.canvas.borrow_mut().snap_to_grid = false;
    let _ = app.tick();

    // Press 'v' while shape is selected in Select mode -> toggles into Tool::VertexEdit!
    app.handle_event(key_down(Key::Char, "v", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().tool, Tool::VertexEdit);

    // Pick vertex at row_ix = 3 (apex at page (3.5, 5.0)).
    let (v_orig_pos, v_screen, target_screen) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let verts = extract_editable_vertices(page, sid);
        let apex = verts
            .iter()
            .find(|v| v.row_ix == 3 && v.handle == HandleKind::Anchor)
            .expect("apex vertex");
        let cam = view.canvas.borrow().camera;
        let sp = cam.in_to_screen(page.height_in, apex.page_pos.0, apex.page_pos.1);
        let dst = Point::new(sp.x + 60.0, sp.y - 40.0);
        (apex.page_pos, sp, dst)
    };

    // 1. Live drag + Escape cancels cleanly without pushing history!
    let edits_before = view.doc.borrow().edits;
    app.handle_event(Event::PointerDown { at: v_screen });
    app.handle_event(Event::PointerMove { at: target_screen });
    let _ = app.tick();
    assert!(view.doc.borrow().has_preview());
    assert_eq!(view.doc.borrow().edits, edits_before);

    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.doc.borrow().has_preview());
    assert!(!view.doc.borrow().can_redo());
    {
        let doc = view.doc.borrow();
        let verts = extract_editable_vertices(doc.current_page().unwrap(), sid);
        let apex = verts.iter().find(|v| v.row_ix == 3).unwrap();
        assert!((apex.page_pos.0 - v_orig_pos.0).abs() < 1e-6);
        assert!((apex.page_pos.1 - v_orig_pos.1).abs() < 1e-6);
    }

    // 2. Drag + PointerUp commits single undoable op moving the vertex!
    app.handle_event(Event::PointerDown { at: v_screen });
    app.handle_event(Event::PointerMove { at: target_screen });
    app.handle_event(Event::PointerUp { at: target_screen });
    let _ = app.tick();
    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    assert_eq!(view.canvas.borrow().active_vertex, Some((0, 3, HandleKind::Anchor)));
    {
        let doc = view.doc.borrow();
        let verts = extract_editable_vertices(doc.current_page().unwrap(), sid);
        let apex = verts.iter().find(|v| v.row_ix == 3).unwrap();
        assert!(
            (apex.page_pos.0 - v_orig_pos.0).hypot(apex.page_pos.1 - v_orig_pos.1) > 0.4,
            "vertex must move after PointerUp"
        );
    }

    // 3. Delete key removes the active vertex (6 rows -> 5 rows) without deleting the shape!
    app.handle_event(key_down(Key::Delete, "", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().geoms[0].rows.len(),
        5
    );

    // 4. Undo twice restores deleted vertex AND original vertex coordinates!
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(sid).unwrap().geoms[0].rows.len(),
        6
    );
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let verts = extract_editable_vertices(doc.current_page().unwrap(), sid);
        let apex = verts.iter().find(|v| v.row_ix == 3).unwrap();
        assert!((apex.page_pos.0 - v_orig_pos.0).abs() < 1e-6);
        assert!((apex.page_pos.1 - v_orig_pos.1).abs() < 1e-6);
    }

    // Press 'v' again toggles back out of VertexEdit to Select.
    app.handle_event(key_down(Key::Char, "v", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().tool, Tool::Select);
}

#[test]
fn wave5_dimension_tool_drag_live_readout_endpoint_drag_and_scale() {
    use atrium_diagram::canvas::Tool;
    use atrium_diagram::render::{connector_waypoint_handles, ConnectorHandleKind};
    use officina_diagram::shapesheet::{recalc_page, resolve_shape_fields};
    use officina_diagram::units::Unit;

    let (view, mut app) = make_app();
    view.canvas.borrow_mut().snap_to_grid = false;

    // Activate Dimension tool via 'd' key.
    app.handle_event(key_down(Key::Char, "d", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().tool, Tool::Dimension);

    let (p0_screen, p1_screen, p2_screen) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        (
            cam.in_to_screen(page.height_in, 2.0, 4.0),
            cam.in_to_screen(page.height_in, 6.0, 4.0),
            cam.in_to_screen(page.height_in, 8.0, 4.0),
        )
    };

    // Drag from (2, 4) to (6, 4) -> creates live 4.00 in architectural dimension line!
    app.handle_event(Event::PointerDown { at: p0_screen });
    app.handle_event(Event::PointerMove { at: p1_screen });
    let _ = app.tick();
    assert!(view.canvas.borrow().overlay_state(None).live_dimension.is_some());
    app.handle_event(Event::PointerUp { at: p1_screen });
    let _ = app.tick();

    assert_eq!(view.canvas.borrow().selected.len(), 1);
    let dim_id = view.canvas.borrow().selected[0];
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let sh = page.shape(dim_id).unwrap();
        assert!(sh.is_1d);
        assert_eq!(sh.geoms.len(), 2, "dimension shape must have main bar + extension ticks");
        let st = sh.style.stroke.as_ref().unwrap();
        assert_eq!(st.begin_arrow, 4);
        assert_eq!(st.end_arrow, 4);
        let readout = resolve_shape_fields(&doc.diagram, doc.page_idx, sh).plain_string();
        assert_eq!(readout, "4.00 in");
    }

    // Switch back to Select ('v') and drag the End handle from x=6.0 to x=8.0 -> live readout updates to 6.00 in!
    app.handle_event(key_down(Key::Char, "v", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().tool, Tool::Select);

    let end_handle_screen = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        connector_waypoint_handles(page, dim_id, &cam)
            .into_iter()
            .find(|h| h.kind == ConnectorHandleKind::End)
            .expect("dimension End handle")
            .screen
    };

    app.handle_event(Event::PointerDown { at: end_handle_screen });
    app.handle_event(Event::PointerMove { at: p2_screen });
    app.handle_event(Event::PointerUp { at: p2_screen });
    let _ = app.tick();

    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(dim_id).unwrap();
        assert_eq!(sh.geoms.len(), 2, "endpoint drag must preserve extension ticks");
        let readout = resolve_shape_fields(&doc.diagram, doc.page_idx, sh).plain_string();
        assert_eq!(readout, "6.00 in");
    }

    // Change page DrawingScale to 1 in = 1 ft (`drawing_scale = 12.0`, `unit = Unit::Ft`) -> updates to `6' 0"`!
    {
        let mut doc = view.doc.borrow_mut();
        let idx = doc.page_idx;
        doc.diagram.pages[idx].drawing_scale = 12.0;
        doc.diagram.pages[idx].page_scale = 1.0;
        doc.diagram.pages[idx].unit = Unit::Ft;
        let _ = recalc_page(&mut doc.diagram, idx);
    }
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(dim_id).unwrap();
        assert_eq!(sh.text.plain_string(), "6' 0\"");
    }

    // Single Undo reverts the endpoint drag cleanly (6' 0" -> 4' 0").
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(dim_id).unwrap();
        assert_eq!(sh.text.plain_string(), "4' 0\"");
    }
}

#[test]
fn wave5_layer_crud_add_rename_toggle_color_delete_and_undo() {
    use atrium_diagram::stencil_dock::DockTab;

    let (view, mut app) = make_app();
    view.run_dock_action(DockAction::SwitchTab(DockTab::Layers));
    view.run_dock_action(DockAction::AddLayer);
    let _ = app.tick();

    let lid = view.doc.borrow().current_page().unwrap().layers[0].id;
    assert_eq!(view.doc.borrow().current_page().unwrap().layers[0].name, "Layer 1");

    // Rename layer via BeginRenameLayer + RenameLayerTo.
    view.run_dock_action(DockAction::BeginRenameLayer(lid));
    assert_eq!(view.renaming_layer.get(), Some(lid));
    view.run_dock_action(DockAction::RenameLayerTo(lid, "Dimensions".into()));
    let _ = app.tick();
    assert_eq!(view.renaming_layer.get(), None);
    assert_eq!(view.doc.borrow().current_page().unwrap().layers[0].name, "Dimensions");

    // Assign a shape to the layer and toggle Visible / Lock / Print / Color-Override.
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

    view.run_dock_action(DockAction::ToggleLayerPrint(lid));
    view.run_dock_action(DockAction::ToggleLayerLock(lid));
    view.run_dock_action(DockAction::ToggleLayerColor(lid));
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let layer = &doc.current_page().unwrap().layers[0];
        assert!(!layer.print);
        assert!(layer.lock);
        assert!(layer.color.is_some(), "ToggleLayerColor must enable 24-bit color override");
    }
    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t == "Dimensions"),
        "Layers tab must render renamed layer name"
    );

    // Delete layer atomically removes the layer AND strips it from shape.layer_members.
    let edits_before = view.doc.borrow().edits;
    view.run_dock_action(DockAction::DeleteLayer(lid));
    let _ = app.tick();
    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert!(page.layers.is_empty(), "layer must be removed");
        assert!(
            page.shape(sid).unwrap().layer_members.is_empty(),
            "deleting layer must strip shape memberships atomically"
        );
    }

    // Single Undo restores BOTH the layer (with name/flags/color) AND the shape's membership!
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert_eq!(page.layers.len(), 1);
        assert_eq!(page.layers[0].name, "Dimensions");
        assert!(page.layers[0].color.is_some());
        assert_eq!(page.shape(sid).unwrap().layer_members, vec![lid]);
    }
}

#[test]
fn wave5_drawio_format_export_and_dispatch() {
    use atrium_diagram::palette::ENTRIES;
    use officina_text::layout::FixedFonts;

    assert_eq!(files::format_of("topology.drawio"), Format::Drawio);
    assert_eq!(files::format_of("ARCH.DRAWIO"), Format::Drawio);
    assert!(!files::is_import_only("topology.drawio"), ".drawio supports Save in-place");
    assert!(!files::is_template("topology.drawio"));
    assert!(ENTRIES.iter().any(|e| e.cmd == Cmd::ExportDrawio));

    let mut doc = Doc::new("topology.drawio");
    let pid = doc.current_page_id().unwrap();
    let mut s1 = Shape::new_rect(10, 1.0, 4.0, 2.0, 1.0);
    s1.text = ShapeText::plain("Atrium Ingress");
    let mut s2 = Shape::new_rect(11, 5.0, 4.0, 2.0, 1.0);
    s2.text = ShapeText::plain("Tessera Store");
    let conn = Shape::new_connector(12, 3.0, 4.5, 5.0, 4.5);
    doc.run(
        "Build Drawio Diagram",
        vec![
            DiagramOp::SetNextId { next_id: 20 },
            DiagramOp::InsertShape { page_id: pid, shape: Box::new(s1), parent: None, z_index: 0 },
            DiagramOp::InsertShape { page_id: pid, shape: Box::new(s2), parent: None, z_index: 1 },
            DiagramOp::InsertShape { page_id: pid, shape: Box::new(conn), parent: None, z_index: 2 },
        ],
    );

    let xml_bytes = files::encode(&doc, Format::Drawio, &FixedFonts).expect("encode .drawio");
    let xml = String::from_utf8(xml_bytes).expect("utf8 drawio xml");
    assert!(xml.contains("<mxfile host=\"Atrium Officina Diagram\">"));
    assert!(xml.contains("Atrium Ingress"));
    assert!(xml.contains("Tessera Store"));
    assert!(xml.contains("edge=\"1\""));
}

#[test]
fn wave6_theme_picker_command_palette_and_single_undo() {
    use atrium_diagram::inspector::InspectorAction;
    use atrium_diagram::palette::ENTRIES;
    use officina_diagram::model::{Cell, CellVal, Color, Fill};
    use officina_diagram::themes::builtin_themes;
    use officina_diagram::units::Unit;

    let accent1_color = |rgb: u32| -> Color {
        Color::rgb(
            ((rgb >> 16) & 0xFF) as u8,
            ((rgb >> 8) & 0xFF) as u8,
            (rgb & 0xFF) as u8,
        )
    };

    let (view, mut app) = make_app();
    let presets = builtin_themes();
    assert_eq!(presets.len(), 6, "expected 6 curated Wave 6 built-in themes");

    // All 6 theme commands must be registered in the Command Palette.
    for cmd in [
        Cmd::ThemeAtriumClassic,
        Cmd::ThemeNordicSlate,
        Cmd::ThemeTerracottaWarm,
        Cmd::ThemeBlueprintTechnical,
        Cmd::ThemeForestEditorial,
        Cmd::ThemeHighContrastMono,
    ] {
        assert!(
            ENTRIES.iter().any(|e| e.cmd == cmd),
            "palette must include {cmd:?}"
        );
    }

    // Open Inspector with no selection: Style tab renders THEME header + all 6 ThemePaletteCard chips.
    view.inspector_open.set(true);
    view.changed();
    let _ = app.tick();
    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t.starts_with("THEME (")),
        "unselected Inspector Style tab must display THEME picker header"
    );
    for btn in [
        "Atrium Classic",
        "Nordic Slate",
        "Terracotta",
        "Blueprint",
        "Forest Edit.",
        "High-Contrast",
    ] {
        assert!(
            texts.iter().any(|t| t == btn),
            "THEME picker must display preset button '{btn}'"
        );
    }

    // Add a shape whose FillForegnd uses THEMEVAL("Accent1").
    let sid = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let id = doc.diagram.alloc_id();
        let mut sh = Shape::new_rect(id, 4.0, 4.0, 2.0, 1.0);
        sh.cells.insert(
            "FillForegnd".into(),
            Cell {
                val: CellVal::Str("#2563EB".into()),
                unit: Unit::Str,
                formula: Some("THEMEVAL(\"Accent1\")".into()),
                del: false,
                err: None,
            },
        );
        doc.run(
            "Add Themed Shape",
            vec![DiagramOp::InsertShape {
                page_id: pid,
                shape: Box::new(sh),
                parent: None,
                z_index: 0,
            }],
        );
        id
    };
    let _ = app.tick();

    // Apply Nordic Slate via InspectorAction::ApplyTheme.
    let nordic = presets.iter().find(|p| p.id == "nordic-slate").unwrap();
    let edits_before = view.doc.borrow().edits;
    let mut show_grid = true;
    assert!(inspector::apply_action(
        &mut view.doc.borrow_mut(),
        &[],
        InspectorAction::ApplyTheme(nordic.id),
        &mut show_grid,
        None,
    ));
    let _ = app.tick();
    assert_eq!(view.doc.borrow().edits, edits_before + 1);
    assert_eq!(view.doc.borrow().diagram.theme.name, "Nordic Slate");
    let fill_after_nordic = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(sid)
        .unwrap()
        .style
        .fill
        .clone();
    assert_eq!(fill_after_nordic, Some(Fill::Solid(accent1_color(nordic.theme.colors[4]))));

    // Apply Terracotta Warm via Command Palette Cmd.
    let terracotta = presets.iter().find(|p| p.id == "terracotta-warm").unwrap();
    view.run_cmd(Cmd::ThemeTerracottaWarm);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.theme.name, "Terracotta Warm");
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .style
            .fill,
        Some(Fill::Solid(accent1_color(terracotta.theme.colors[4])))
    );

    // Apply High-Contrast Monochrome via Command Palette Cmd.
    let mono = presets.iter().find(|p| p.id == "high-contrast-monochrome").unwrap();
    view.run_cmd(Cmd::ThemeHighContrastMono);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.theme.name, "High-Contrast Monochrome");
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .style
            .fill,
        Some(Fill::Solid(accent1_color(mono.theme.colors[4])))
    );

    // Single Undo restores Terracotta Warm and its exact shape fill.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.theme.name, "Terracotta Warm");
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .style
            .fill,
        Some(Fill::Solid(accent1_color(terracotta.theme.colors[4])))
    );

    // Another Undo restores Nordic Slate.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(view.doc.borrow().diagram.theme.name, "Nordic Slate");
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .style
            .fill,
        Some(Fill::Solid(accent1_color(nordic.theme.colors[4])))
    );
}

#[test]
fn wave6_connector_split_insert_on_drop_and_single_undo() {
    use officina_diagram::model::TO_PART_WHOLE_SHAPE;

    let (view, mut app) = make_app();

    // Build A (left), B (right), connector C glued A -> B, and unglued shape Mid below the connector.
    let (id_a, id_b, id_c, id_mid) = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let a_id = doc.diagram.alloc_id();
        let b_id = doc.diagram.alloc_id();
        let c_id = doc.diagram.alloc_id();
        let mid_id = doc.diagram.alloc_id();

        // Shape::new_rect takes bottom-left (x, y); center A at (2.0, 4.5), B at (8.0, 4.5), Mid at (5.0, 2.0).
        let a = Shape::new_rect(a_id, 1.3, 4.05, 1.4, 0.9);
        let b = Shape::new_rect(b_id, 7.3, 4.05, 1.4, 0.9);
        let c = Shape::new_connector(c_id, 2.7, 4.5, 7.3, 4.5);
        let mid = Shape::new_rect(mid_id, 4.3, 1.55, 1.4, 0.9);

        doc.run(
            "Seed Split Scenario",
            vec![
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(a), parent: None, z_index: 0 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(b), parent: None, z_index: 1 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(c), parent: None, z_index: 2 },
                DiagramOp::InsertShape { page_id: pid, shape: Box::new(mid), parent: None, z_index: 3 },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 0,
                    connect: Connect {
                        from_sheet: c_id,
                        from_cell: "BeginX".into(),
                        from_part: FROM_PART_BEGIN,
                        to_sheet: a_id,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    },
                },
                DiagramOp::InsertConnect {
                    page_id: pid,
                    index: 1,
                    connect: Connect {
                        from_sheet: c_id,
                        from_cell: "EndX".into(),
                        from_part: FROM_PART_END,
                        to_sheet: b_id,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    },
                },
            ],
        );
        (a_id, b_id, c_id, mid_id)
    };
    let _ = app.tick();

    // Drag Mid from (5.0, 2.0) straight up onto the connector C at (5.0, 4.5).
    let (start_pt, drop_pt) = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let cam = view.canvas.borrow().camera;
        (
            cam.in_to_screen(page.height_in, 5.0, 2.0),
            cam.in_to_screen(page.height_in, 5.0, 4.5),
        )
    };

    let edits_before = view.doc.borrow().edits;
    app.handle_event(Event::PointerDown { at: start_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerMove { at: drop_pt });
    let _ = app.tick();
    app.handle_event(Event::PointerUp { at: drop_pt });
    let _ = app.tick();

    assert_eq!(
        view.doc.borrow().edits,
        edits_before + 1,
        "drag + connector split-insert must commit as ONE undoable transaction"
    );
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let conns: Vec<_> = page.shapes.iter().filter(|s| s.is_1d).collect();
        assert_eq!(conns.len(), 2, "dropping Mid onto A->B must split into 2 connectors");

        // Original connector C must now connect A -> Mid (ToPart = 3).
        assert!(page.connects.iter().any(|c| {
            c.from_sheet == id_c
                && c.from_part == FROM_PART_BEGIN
                && c.to_sheet == id_a
                && c.to_part == TO_PART_WHOLE_SHAPE
        }));
        assert!(page.connects.iter().any(|c| {
            c.from_sheet == id_c
                && c.from_part == FROM_PART_END
                && c.to_sheet == id_mid
                && c.to_part == TO_PART_WHOLE_SHAPE
        }));

        // New cloned connector must connect Mid -> B (ToPart = 3).
        let new_c_id = conns.iter().find(|s| s.id != id_c).unwrap().id;
        assert!(page.connects.iter().any(|c| {
            c.from_sheet == new_c_id
                && c.from_part == FROM_PART_BEGIN
                && c.to_sheet == id_mid
                && c.to_part == TO_PART_WHOLE_SHAPE
        }));
        assert!(page.connects.iter().any(|c| {
            c.from_sheet == new_c_id
                && c.from_part == FROM_PART_END
                && c.to_sheet == id_b
                && c.to_part == TO_PART_WHOLE_SHAPE
        }));
    }

    // Single Undo restores original unsplit A -> B connector AND Mid's original position.
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let conns: Vec<_> = page.shapes.iter().filter(|s| s.is_1d).collect();
        assert_eq!(conns.len(), 1, "single Undo must remove cloned connector");
        assert_eq!(conns[0].id, id_c);
        assert!(page.connects.iter().any(|c| {
            c.from_sheet == id_c && c.from_part == FROM_PART_BEGIN && c.to_sheet == id_a
        }));
        assert!(page.connects.iter().any(|c| {
            c.from_sheet == id_c && c.from_part == FROM_PART_END && c.to_sheet == id_b
        }));
        let mid_after = page.shape(id_mid).unwrap();
        assert!((mid_after.xform.pin_y - 2.0).abs() < 1e-6);
    }

    // Also verify run_with_split_insert (used by stencil/quick-shape placement) splits atomically.
    let placed_id = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let sid = doc.diagram.alloc_id();
        let sh = Shape::new_rect(sid, 4.4, 4.1, 1.2, 0.8);
        let new_c = doc.run_with_split_insert(
            "Place On Connector",
            vec![DiagramOp::InsertShape {
                page_id: pid,
                shape: Box::new(sh),
                parent: None,
                z_index: 4,
            }],
            sid,
        );
        assert!(new_c.is_some(), "placing a 2D shape on connector must split it");
        sid
    };
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shapes
            .iter()
            .filter(|s| s.is_1d)
            .count(),
        2
    );
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert!(page.shape(placed_id).is_none());
        assert_eq!(page.shapes.iter().filter(|s| s.is_1d).count(), 1);
    }
}

#[test]
fn wave6_inspector_data_graphics_attach_toggle_clear_and_undo() {
    use atrium_diagram::doc::DataGraphicKind;
    use atrium_diagram::inspector::InspectorAction;
    use officina_diagram::draw::{draw_page, DrawOptions};
    use officina_diagram::model::DataGraphicRule;
    use officina_text::layout::FixedFonts;

    let (view, mut app) = make_app();
    view.run_dock_action(DockAction::PlaceMaster {
        pack_idx: 1,
        master_idx: 0,
    });
    let _ = app.tick();

    let sid = view.canvas.borrow().selected[0];
    // Open Inspector Data tab and verify DATA GRAPHICS controls appear for the selected shape.
    view.inspector_open.set(true);
    view.inspector_state.borrow().shell.select_tab(2); // Data tab
    view.changed();
    let _ = app.tick();
    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t == "DATA GRAPHICS"),
        "Inspector Data tab must show DATA GRAPHICS section for selected shape"
    );
    for btn in ["Data Bar", "Icon Set", "Callout", "ColorVal", "Clear"] {
        assert!(
            texts.iter().any(|t| t == btn),
            "DATA GRAPHICS section must show '{btn}' button"
        );
    }

    let baseline_draw_items = {
        let doc = view.doc.borrow();
        draw_page(&doc.diagram, doc.page_idx, &FixedFonts, &DrawOptions::default()).len()
    };

    let mut show_grid = true;
    // Attach all 4 Data Graphic kinds sequentially via InspectorAction.
    for kind in [
        DataGraphicKind::DataBar,
        DataGraphicKind::IconSet,
        DataGraphicKind::TextCallout,
        DataGraphicKind::ColorByValue,
    ] {
        assert!(
            inspector::apply_action(
                &mut view.doc.borrow_mut(),
                &[sid],
                InspectorAction::ToggleDataGraphic(kind),
                &mut show_grid,
                None,
            ),
            "ToggleDataGraphic({kind:?}) must succeed"
        );
        let _ = app.tick();
    }

    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let sh = page.shape(sid).unwrap();
        assert!(!sh.properties.is_empty(), "default Shape Data properties must be seeded");
        let dg = sh.data_graphic.as_ref().expect("data_graphic must be populated");
        assert_eq!(dg.rules.len(), 4, "all 4 Data Graphic rules must be attached");
        assert!(dg.rules.iter().any(|r| matches!(r, DataGraphicRule::DataBar { .. })));
        assert!(dg.rules.iter().any(|r| matches!(r, DataGraphicRule::IconSet { .. })));
        assert!(dg.rules.iter().any(|r| matches!(r, DataGraphicRule::TextCallout { .. })));
        assert!(dg.rules.iter().any(|r| matches!(r, DataGraphicRule::ColorByValue { .. })));

        let enriched_draw_items =
            draw_page(&doc.diagram, doc.page_idx, &FixedFonts, &DrawOptions::default()).len();
        assert!(
            enriched_draw_items > baseline_draw_items,
            "attached Data Graphics must emit live DrawItems"
        );
    }

    // Toggling DataBar off removes only the DataBar rule.
    assert!(inspector::apply_action(
        &mut view.doc.borrow_mut(),
        &[sid],
        InspectorAction::ToggleDataGraphic(DataGraphicKind::DataBar),
        &mut show_grid,
        None,
    ));
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let dg = doc
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .data_graphic
            .as_ref()
            .unwrap();
        assert_eq!(dg.rules.len(), 3);
        assert!(!dg.rules.iter().any(|r| matches!(r, DataGraphicRule::DataBar { .. })));
    }

    // Clear removes all Data Graphic rules atomically.
    assert!(inspector::apply_action(
        &mut view.doc.borrow_mut(),
        &[sid],
        InspectorAction::ClearDataGraphics,
        &mut show_grid,
        None,
    ));
    let _ = app.tick();
    assert!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .data_graphic
            .is_none()
    );

    // Single Undo restores the 3 rules; second Undo restores all 4 rules!
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .data_graphic
            .as_ref()
            .map(|d| d.rules.len()),
        Some(3)
    );
    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(sid)
            .unwrap()
            .data_graphic
            .as_ref()
            .map(|d| d.rules.len()),
        Some(4)
    );

    // Regression: (1) >256-byte property value & label must not break ColorByValue/TextCallout;
    // (2) existing non-numeric "Progress = TBD" and empty "Status = ''" must not be shadowed or duplicated.
    let (long_sid, collision_sid) = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let id1 = doc.diagram.alloc_id();
        let id2 = doc.diagram.alloc_id();

        let mut s_long = Shape::new_rect(id1, 1.0, 1.0, 2.0, 1.0);
        s_long.properties.push(ShapeProperty {
            name: "Notes".into(),
            label: "L".repeat(320),
            prop_type: PropType::String,
            value: "V".repeat(400),
            ..Default::default()
        });

        let mut s_col = Shape::new_rect(id2, 4.0, 1.0, 2.0, 1.0);
        s_col.properties.push(ShapeProperty {
            name: "Progress".into(),
            label: "Progress".into(),
            prop_type: PropType::String,
            value: "TBD".into(),
            ..Default::default()
        });
        s_col.properties.push(ShapeProperty {
            name: "Status".into(),
            label: "Status".into(),
            prop_type: PropType::String,
            value: "".into(),
            ..Default::default()
        });

        doc.run(
            "Add DataGraphic Edge Shapes",
            vec![
                DiagramOp::InsertShape {
                    page_id: pid,
                    shape: Box::new(s_long),
                    parent: None,
                    z_index: 1,
                },
                DiagramOp::InsertShape {
                    page_id: pid,
                    shape: Box::new(s_col),
                    parent: None,
                    z_index: 2,
                },
            ],
        );
        (id1, id2)
    };
    assert!(inspector::apply_action(
        &mut view.doc.borrow_mut(),
        &[long_sid],
        InspectorAction::ToggleDataGraphic(DataGraphicKind::ColorByValue),
        &mut show_grid,
        None,
    ));
    assert!(inspector::apply_action(
        &mut view.doc.borrow_mut(),
        &[long_sid],
        InspectorAction::ToggleDataGraphic(DataGraphicKind::TextCallout),
        &mut show_grid,
        None,
    ));
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(long_sid).unwrap();
        let dg = sh.data_graphic.as_ref().expect("long prop shape must have rules");
        assert_eq!(dg.rules.len(), 2);
    }

    assert!(inspector::apply_action(
        &mut view.doc.borrow_mut(),
        &[collision_sid],
        InspectorAction::ToggleDataGraphic(DataGraphicKind::DataBar),
        &mut show_grid,
        None,
    ));
    // Also test empty Status reuse on a fresh shape with ONLY Status=""
    let empty_status_sid = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let id3 = doc.diagram.alloc_id();
        let mut s_empty = Shape::new_rect(id3, 7.0, 1.0, 2.0, 1.0);
        s_empty.properties.push(ShapeProperty {
            name: "Status".into(),
            label: "".into(),
            prop_type: PropType::String,
            value: "".into(),
            ..Default::default()
        });
        doc.run(
            "Add Empty Status Shape",
            vec![DiagramOp::InsertShape {
                page_id: pid,
                shape: Box::new(s_empty),
                parent: None,
                z_index: 3,
            }],
        );
        id3
    };
    assert!(inspector::apply_action(
        &mut view.doc.borrow_mut(),
        &[empty_status_sid],
        InspectorAction::ToggleDataGraphic(DataGraphicKind::TextCallout),
        &mut show_grid,
        None,
    ));
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let s_col = page.shape(collision_sid).unwrap();
        // Original non-numeric Progress="TBD" is preserved, and DataBar binds to non-colliding Progress2.
        assert_eq!(s_col.properties[0].name, "Progress");
        assert_eq!(s_col.properties[0].value, "TBD");
        let bar_prop = s_col
            .data_graphic
            .as_ref()
            .and_then(|dg| dg.rules.iter().find_map(|r| match r {
                DataGraphicRule::DataBar { prop, .. } => Some(prop.as_str()),
                _ => None,
            }))
            .expect("DataBar rule present");
        assert_ne!(bar_prop, "Progress", "seeded DataBar must not collide with non-numeric Progress");
        assert!(s_col.properties.iter().any(|p| p.name == bar_prop && p.value == "75%"));

        // Empty Status="" was updated in place without creating a duplicate Status property.
        let s_empty = page.shape(empty_status_sid).unwrap();
        assert_eq!(s_empty.properties.len(), 1, "empty Status prop must be reused in place");
        assert_eq!(s_empty.properties[0].name, "Status");
        assert_eq!(s_empty.properties[0].value, "Active");
    }
}

#[test]
fn wave7_template_gallery_opens_all_six_templates_and_renders() {
    let (view, mut app) = make_app();

    // Open Template Gallery modal and render cleanly.
    view.run_cmd(Cmd::ToggleTemplates);
    assert!(view.templates_open.get());
    let deltas = app.tick();
    assert!(!deltas.is_empty());

    let template_cmds = [
        (Cmd::NewTemplateSystemArch, "System Architecture"),
        (Cmd::NewTemplateMicroservices, "Microservices Topology"),
        (Cmd::NewTemplateBpmn, "Cross-Functional Process"),
        (Cmd::NewTemplateOrgChart, "Engineering Org Chart"),
        (Cmd::NewTemplateErSchema, "Database ER Schema"),
        (Cmd::NewTemplateFloorPlan, "Office Floor Plan"),
    ];
    for (cmd, expected_title) in template_cmds {
        let prev_name = view.doc.borrow().name.clone();
        view.run_cmd(cmd);
        assert!(!view.templates_open.get(), "opening template closes gallery");
        let displaced = view
            .take_replaced_doc()
            .expect("open_template must hand displaced doc to host loop to clear save target");
        assert_eq!(displaced.name, prev_name);
        assert!(view.take_replaced_doc().is_none());
        {
            let doc = view.doc.borrow();
            assert_eq!(doc.diagram.title, expected_title);
            assert!(
                !doc.current_page().unwrap().shapes.is_empty(),
                "template '{expected_title}' must populate page 0"
            );
        }
        let d = app.tick();
        assert!(!d.is_empty());
    }

    // All Wave 7 templates (and later additions) are searchable from the Command Palette.
    let mut pal = view.palette.borrow_mut();
    pal.open();
    pal.query.set(TextEdit::new("Template:"));
    assert!(pal.matches().len() >= 6);
}

#[test]
fn wave7_comments_review_panel_crud_undo_redo_and_canvas_vs_print_pins() {
    let (view, mut app) = make_app();
    let sid = {
        let mut doc = view.doc.borrow_mut();
        let pid = doc.current_page_id().unwrap();
        let id = doc.diagram.alloc_id();
        doc.run(
            "Insert Target",
            vec![DiagramOp::InsertShape {
                page_id: pid,
                shape: Box::new(Shape::new_rect(id, 2.0, 4.0, 2.0, 1.0)),
                parent: None,
                z_index: 0,
            }],
        );
        id
    };

    view.canvas.borrow_mut().selected = vec![sid];
    view.run_cmd(Cmd::AddComment);
    assert!(view.comments_open.get());
    assert_eq!(view.doc.borrow().diagram.comments.len(), 1);
    let cid = view.doc.borrow().diagram.comments[0].id;
    assert_eq!(view.doc.borrow().diagram.comments[0].shape_id, Some(sid));

    // Render with Comments Review Panel open + amber pin badge visible on canvas.
    let deltas = app.tick();
    assert!(!deltas.is_empty());

    // Edit comment text, resolve it, verify print/PDF/SVG omits pin badges while canvas includes them.
    view.run_inspector_action(inspector::InspectorAction::CommitComment {
        comment_id: cid,
        text: "Verify failover path".into(),
    });
    assert_eq!(
        view.doc.borrow().diagram.comments[0].text,
        "Verify failover path"
    );

    view.run_inspector_action(inspector::InspectorAction::ToggleCommentResolved(cid));
    assert!(view.doc.borrow().diagram.comments[0].resolved);

    // Canvas display list (`for_print: false`) contains badge `"1"`, while SVG export (`for_print: true`) omits pins.
    let screen_items = officina_diagram::draw::draw_page(
        &view.doc.borrow().diagram,
        0,
        view.fonts(),
        &officina_diagram::draw::DrawOptions::default(),
    );
    assert!(screen_items.iter().any(
        |it| matches!(it, officina_diagram::draw::DrawItem::Text { plain_text, .. } if plain_text == "1")
    ));

    let svg_bytes = files::encode(&view.doc.borrow(), Format::Svg, view.fonts()).unwrap();
    let svg_str = String::from_utf8(svg_bytes).unwrap();
    assert!(!svg_str.contains("#f59e0b"));
    assert!(!svg_str.contains("#16a34a"));

    // Print PDF (`for_print: true`) builds cleanly without error.
    let pdf_bytes = print::render_pdf(&view.doc.borrow().diagram, &PrintConfig::default(), view.fonts())
        .expect("PDF render with comments");
    assert!(pdf_bytes.starts_with(b"%PDF-"));

    // Delete comment, then Undo restores it, Undo again un-resolves, Undo again restores text, Undo again removes it.
    view.run_inspector_action(inspector::InspectorAction::DeleteComment(cid));
    assert!(view.doc.borrow().diagram.comments.is_empty());

    view.run_cmd(Cmd::Undo);
    assert_eq!(view.doc.borrow().diagram.comments.len(), 1);
    assert!(view.doc.borrow().diagram.comments[0].resolved);
    view.run_cmd(Cmd::Undo);
    assert!(!view.doc.borrow().diagram.comments[0].resolved);
    view.run_cmd(Cmd::Undo);
    assert_eq!(view.doc.borrow().diagram.comments[0].text, "Review note");
    view.run_cmd(Cmd::Undo);
    assert!(view.doc.borrow().diagram.comments.is_empty());
    view.run_cmd(Cmd::Redo);
    assert_eq!(view.doc.borrow().diagram.comments.len(), 1);
}

#[test]
fn wave7_swimlanes_org_subordinate_and_shape_data_csv_json_export() {
    let (view, mut app) = make_app();

    // 1. Insert Horizontal Cross-Functional Swimlane + append 4th lane + Undo/Redo.
    view.run_cmd(Cmd::InsertSwimlaneHorizontal);
    let pool_id = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shapes
        .iter()
        .find(|s| {
            matches!(
                s.structure.kind,
                officina_diagram::model::StructureKind::Swimlane { .. }
            ) && s.structure.members.len() == 3
        })
        .map(|s| s.id)
        .expect("3-lane pool created");

    view.canvas.borrow_mut().selected = vec![pool_id];
    view.run_cmd(Cmd::AddSwimlane);
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(pool_id)
            .unwrap()
            .structure
            .members
            .len(),
        4
    );
    let _ = app.tick();

    view.run_cmd(Cmd::Undo);
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shape(pool_id)
            .unwrap()
            .structure
            .members
            .len(),
        3
    );

    // 2. 1-click Org Chart subordinate on fresh Org Chart doc + single Undo.
    view.open_template("org-chart");
    let before_count = view.doc.borrow().current_page().unwrap().shapes.len();
    let root_id = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shapes
        .iter()
        .find(|s| !s.is_1d)
        .map(|s| s.id)
        .unwrap();
    view.canvas.borrow_mut().selected = vec![root_id];
    view.run_cmd(Cmd::AddOrgSubordinate);
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shapes.len(),
        before_count + 2
    );
    view.run_cmd(Cmd::Undo);
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shapes.len(),
        before_count
    );

    // 3. Export Shape Data CSV & JSON via `files::encode` (no XML/image parsers needed!).
    let csv_bytes = files::encode(&view.doc.borrow(), Format::Csv, view.fonts()).unwrap();
    let csv = String::from_utf8(csv_bytes).unwrap();
    assert!(csv.starts_with("Page,ShapeID,ShapeName,Label,Layer"));
    assert!(csv.contains("Elena Rostova"));
    assert!(csv.contains("VP of Engineering"));

    let json_bytes = files::encode(&view.doc.borrow(), Format::Json, view.fonts()).unwrap();
    let json = String::from_utf8(json_bytes).unwrap();
    assert!(json.trim_start().starts_with('{') && json.trim_end().ends_with('}'));
    assert!(json.contains("Elena Rostova"));
    assert!(json.contains("VP of Engineering"));

    // Command Palette exposes CSV/JSON export commands.
    view.run_cmd(Cmd::ExportShapeDataCsv);
    view.run_cmd(Cmd::ExportShapeDataJson);
    let queued = view.take_cmds();
    assert_eq!(
        queued,
        vec![Cmd::ExportShapeDataCsv, Cmd::ExportShapeDataJson]
    );
}

fn make_app_with(doc: Doc) -> (App<DiagramApp>, DiagramApp) {
    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(doc, dirty.clone(), (1280.0, 800.0));
    let mut app = App::new_with_flag(view.clone(), dirty);
    let _ = app.tick();
    (app, view)
}

#[test]
fn wave8_validation_panel_click_to_jump_and_autofix_undo_redo() {
    use atrium_diagram::palette;
    use officina_diagram::model::{Diagram, Page};

    let mut d = Diagram::new();
    d.pages[0].name = "Page-1".into();
    let mut p1_shape = Shape::new_rect(1, 2.0, 2.0, 2.0, 1.0);
    p1_shape.text = ShapeText::plain("Healthy");
    d.pages[0].add_shape(p1_shape);

    // Second page with an off-page shape (triggers SHAPE_OUT_OF_PAGE_BOUNDS with can_autofix).
    let mut p2 = Page::new(2, "Page-2");
    let mut oob = Shape::new_rect(20, 25.0, 18.0, 2.0, 1.0);
    oob.text = ShapeText::plain("OffPageBox");
    let orig_xform = oob.xform;
    p2.add_shape(oob);
    d.pages.push(p2);

    let (mut app, view) = make_app_with(Doc::from_diagram("val.odiagram", d));
    let _ = app.tick();

    // Run Check Diagram from Command Palette / toolbar command.
    assert!(palette::ENTRIES.iter().any(|e| e.cmd == Cmd::CheckDiagram));
    view.run_cmd(Cmd::CheckDiagram);
    let _ = app.tick();
    assert!(view.validation_open.get());

    let oob_idx = view
        .validation_issues
        .borrow()
        .iter()
        .position(|i| i.rule_id == "SHAPE_OUT_OF_PAGE_BOUNDS" && i.shape_id == Some(20))
        .expect("off-page issue must be detected on page 2");
    assert_eq!(view.doc.borrow().page_idx, 0);

    // Click-to-jump switches to Page-2 and selects shape 20.
    assert!(view.jump_to_validation_issue(oob_idx));
    let _ = app.tick();
    assert_eq!(view.doc.borrow().page_idx, 1);
    assert_eq!(view.canvas.borrow().selected, vec![20]);

    // Auto-Fix Off-Page clamps shape 20 inside bounds and clears the issue; Undo restores it!
    view.run_cmd(Cmd::AutoFixOutOfBounds);
    let _ = app.tick();
    assert!(
        !view
            .validation_issues
            .borrow()
            .iter()
            .any(|i| i.rule_id == "SHAPE_OUT_OF_PAGE_BOUNDS"),
        "off-page issue cleared after auto-fix"
    );
    let fixed_xform = view.doc.borrow().diagram.pages[1].shape(20).unwrap().xform;
    assert_ne!(fixed_xform, orig_xform);

    view.run_cmd(Cmd::Undo);
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().diagram.pages[1].shape(20).unwrap().xform,
        orig_xform
    );
    view.run_cmd(Cmd::Redo);
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().diagram.pages[1].shape(20).unwrap().xform,
        fixed_xform
    );
}

#[test]
fn wave8_hyperlinks_inspector_and_ctrl_click_internal_page_jump() {
    use atrium_diagram::inspector::InspectorAction;
    use officina_diagram::model::{Diagram, Page};
    use pergola::interaction::DragPhase;

    let mut d = Diagram::new();
    d.pages[0].name = "Home".into();
    let mut s1 = Shape::new_rect(10, 2.0, 2.0, 2.5, 1.2);
    s1.text = ShapeText::plain("Jump Box");
    d.pages[0].add_shape(s1);
    let p2 = Page::new(2, "Deep Dive");
    d.pages.push(p2);

    let (mut app, view) = make_app_with(Doc::from_diagram("links.odiagram", d));
    let _ = app.tick();
    view.canvas.borrow_mut().selected = vec![10];

    // Hostile javascript: URL rejected cleanly via Inspector.
    view.run_inspector_action(InspectorAction::CommitHyperlink {
        target: "javascript:alert(1)".into(),
    });
    assert!(view.doc.borrow().current_page().unwrap().shape(10).unwrap().hyperlinks.is_empty());

    // Set internal page link (case-insensitive) via Inspector, undo & redo.
    view.run_inspector_action(InspectorAction::CommitHyperlink {
        target: "deep dive".into(),
    });
    let _ = app.tick();
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(10).unwrap().hyperlinks.len(),
        1
    );
    view.run_cmd(Cmd::Undo);
    assert!(view.doc.borrow().current_page().unwrap().shape(10).unwrap().hyperlinks.is_empty());
    view.run_cmd(Cmd::Redo);
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shape(10).unwrap().hyperlinks.len(),
        1
    );

    // Inspector Jump button switches straight to Page 1 ("Deep Dive").
    view.canvas.borrow_mut().selected = vec![10];
    view.run_inspector_action(InspectorAction::JumpHyperlink);
    assert_eq!(view.doc.borrow().page_idx, 1);

    // Return to Page 0 and Ctrl+Click on shape 10 on the canvas -> jumps straight to Page 1!
    view.doc.borrow_mut().select_page(0);
    let _ = app.tick();
    let click_pt = {
        let cv = view.canvas.borrow();
        let h_in = view.doc.borrow().current_page().unwrap().height_in;
        cv.camera.pt_to_screen(3.25 * 72.0, (h_in - 2.6) * 72.0)
    };
    let mods = Modifiers {
        ctrl: true,
        ..Default::default()
    };
    let outcome = view.canvas.borrow_mut().on_drag(
        &mut view.doc.borrow_mut(),
        DragPhase::Start,
        click_pt,
        mods,
    );
    assert_eq!(outcome, atrium_diagram::canvas::CanvasOutcome::JumpToPage(1));
    assert!(view.jump_to_page(1));
    assert_eq!(view.doc.borrow().page_idx, 1);

    // Return to Page 0 and Clear hyperlink atomically.
    view.doc.borrow_mut().select_page(0);
    view.canvas.borrow_mut().selected = vec![10];
    view.run_inspector_action(InspectorAction::ClearHyperlink);
    assert!(view.doc.borrow().current_page().unwrap().shape(10).unwrap().hyperlinks.is_empty());
}

#[test]
fn wave8_plantuml_export_and_csv_bulk_shape_data_import() {
    use officina_diagram::model::{Diagram, TO_PART_WHOLE_SHAPE};

    let mut d = Diagram::new();
    d.pages[0].name = "Services".into();
    let mut gw = Shape::new_rect(1, 1.0, 3.0, 2.0, 1.0);
    gw.name = "API Component".into();
    gw.text = ShapeText::plain("Gateway");
    gw.properties.push(ShapeProperty {
        name: "Owner".into(),
        label: "Owner".into(),
        prop_type: PropType::String,
        value: "OldTeam".into(),
        ..Default::default()
    });
    d.pages[0].add_shape(gw);

    let mut db = Shape::new_rect(2, 5.0, 3.0, 2.0, 1.0);
    db.name = "Database".into();
    db.text = ShapeText::plain("LedgerDB");
    d.pages[0].add_shape(db);

    let mut conn = Shape::new_connector(3, 3.0, 3.5, 5.0, 3.5);
    conn.text = ShapeText::plain("gRPC");
    d.pages[0].add_shape(conn);
    d.pages[0].connects.push(Connect {
        from_sheet: 3,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: 1,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    d.pages[0].connects.push(Connect {
        from_sheet: 3,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: 2,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });

    let (_app, view) = make_app_with(Doc::from_diagram("svc.odiagram", d));

    // 1. PlantUML format detection, import-only classification, and export.
    assert_eq!(files::format_of("arch.puml"), Format::PlantUml);
    assert_eq!(files::format_of("arch.plantuml"), Format::PlantUml);
    assert!(files::is_import_only("arch.puml"));

    let puml_bytes = files::encode(&view.doc.borrow(), Format::PlantUml, view.fonts()).unwrap();
    let puml = String::from_utf8(puml_bytes).unwrap();
    assert!(puml.starts_with("@startuml\n"), "{puml}");
    assert!(puml.ends_with("@enduml\n"), "{puml}");
    assert!(puml.contains("component \"Gateway\" as n1"), "{puml}");
    assert!(puml.contains("database \"LedgerDB\" as n2"), "{puml}");
    assert!(puml.contains("n1 --> n2 : gRPC"), "{puml}");

    // 2. Bulk CSV Shape-Data import updates existing & inserts new properties with full Undo/Redo!
    let csv = b"Page,ShapeID,ShapeName,Label,Layer,Owner,SLA\nServices,1,API Component,Gateway,,Platform,99.99%\nServices,2,Database,LedgerDB,,Storage,99.95%\n";
    let stats = view.doc.borrow_mut().import_shape_data_csv(csv).unwrap();
    assert_eq!(stats.shapes_matched, 2);
    assert_eq!(stats.properties_updated, 1);
    assert!(stats.properties_inserted >= 3);

    {
        let doc = view.doc.borrow();
        let sh1 = doc.current_page().unwrap().shape(1).unwrap();
        assert_eq!(
            sh1.properties.iter().find(|p| p.name == "Owner").map(|p| p.value.as_str()),
            Some("Platform")
        );
        assert_eq!(
            sh1.properties.iter().find(|p| p.name == "SLA").map(|p| p.value.as_str()),
            Some("99.99%")
        );
    }

    // Undo restores "OldTeam" and removes inserted "SLA".
    view.run_cmd(Cmd::Undo);
    {
        let doc = view.doc.borrow();
        let sh1 = doc.current_page().unwrap().shape(1).unwrap();
        assert_eq!(
            sh1.properties.iter().find(|p| p.name == "Owner").map(|p| p.value.as_str()),
            Some("OldTeam")
        );
        assert!(sh1.properties.iter().find(|p| p.name == "SLA").is_none());
    }

    // Command Palette queues ExportPlantUml & ImportShapeDataCsv I/O commands.
    view.run_cmd(Cmd::ExportPlantUml);
    view.run_cmd(Cmd::ImportShapeDataCsv);
    assert_eq!(
        view.take_cmds(),
        vec![Cmd::ExportPlantUml, Cmd::ImportShapeDataCsv]
    );
}

#[test]
fn wave9_smart_guides_drag_snap_and_persistent_page_guides() {
    use atrium_diagram::inspector::InspectorAction;
    use atrium_diagram::palette::ENTRIES;
    use officina_diagram::guides::GuideLine;
    use officina_diagram::model::{Diagram, GuideAxis};
    use pergola::interaction::DragPhase;

    for required in [
        "Add Horizontal Guide",
        "Add Vertical Guide",
        "Clear Page Guides",
        "Save Selection as Master",
        "Update Master Style from Selection",
        "Presentation Mode",
        "Export D2 (.d2)…",
        "Export Document Stencil (.ostencil)…",
        "Export Visio Stencil (.vssx)…",
    ] {
        assert!(
            ENTRIES.iter().any(|e| e.label == required),
            "Command Palette missing Wave 9 entry {required:?}"
        );
    }

    let mut d = Diagram::new();
    // Two aligned reference boxes: A at x=[1,2], B at x=[3,4], y=[2,3] (gap = 1.0 in).
    d.pages[0].add_shape(Shape::new_rect(1, 1.0, 2.0, 1.0, 1.0));
    d.pages[0].add_shape(Shape::new_rect(2, 3.0, 2.0, 1.0, 1.0));
    // Box C initially at x=[5.5, 6.5], y=[2.0, 3.0]; we will drag it left near x=5.04 (within snap tolerance of 5.0 equal spacing & y=2.0 alignment).
    d.pages[0].add_shape(Shape::new_rect(3, 5.5, 2.0, 1.0, 1.0));
    d.next_id = 20;

    let (mut app, view) = make_app_with(Doc::from_diagram("guides.odiagram", d));
    view.canvas.borrow_mut().snap_to_grid = false;
    let _ = app.tick();

    // 1. Add persistent Horizontal & Vertical guides via Inspector/Cmd, verify Undo/Redo & Clear.
    view.run_cmd(Cmd::AddHorizontalGuide);
    view.run_inspector_action(InspectorAction::AddVerticalGuide);
    assert_eq!(view.doc.borrow().current_page().unwrap().guides.len(), 2);
    assert!(view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .guides
        .iter()
        .any(|g| g.axis == GuideAxis::Horizontal));
    assert!(view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .guides
        .iter()
        .any(|g| g.axis == GuideAxis::Vertical));

    view.run_cmd(Cmd::Undo);
    assert_eq!(view.doc.borrow().current_page().unwrap().guides.len(), 1);
    view.run_cmd(Cmd::Redo);
    assert_eq!(view.doc.borrow().current_page().unwrap().guides.len(), 2);

    view.run_cmd(Cmd::ClearGuides);
    assert!(view.doc.borrow().current_page().unwrap().guides.is_empty());
    view.run_cmd(Cmd::Undo);
    assert_eq!(view.doc.borrow().current_page().unwrap().guides.len(), 2);
    view.run_cmd(Cmd::ClearGuides);

    // 2. Drag box 3 left by -0.46 in (from pin_x=6.0 to 5.54, i.e. left edge 5.04 -> snaps to 5.0 equal spacing!).
    let (start_pt, move_pt) = {
        let cv = view.canvas.borrow();
        let h_in = view.doc.borrow().current_page().unwrap().height_in;
        (
            cv.camera.in_to_screen(h_in, 6.0, 2.5),
            cv.camera.in_to_screen(h_in, 5.54, 2.52),
        )
    };
    let mods = Modifiers::default();
    view.canvas
        .borrow_mut()
        .on_drag(&mut view.doc.borrow_mut(), DragPhase::Start, start_pt, mods);
    view.canvas
        .borrow_mut()
        .on_drag(&mut view.doc.borrow_mut(), DragPhase::Move, move_pt, mods);

    // Live smart guides must include both horizontal alignment AND equal-spacing indicators!
    {
        let cv = view.canvas.borrow();
        assert!(
            cv.smart_guides
                .iter()
                .any(|g| matches!(g, GuideLine::EqualSpacing { axis: GuideAxis::Horizontal, .. })),
            "expected EqualSpacing smart guide during drag, got {:?}",
            cv.smart_guides
        );
        assert!(
            cv.smart_guides
                .iter()
                .any(|g| matches!(g, GuideLine::Align { axis: GuideAxis::Horizontal, .. })),
            "expected Horizontal alignment guide during drag, got {:?}",
            cv.smart_guides
        );
    }
    // Render while smart guides are active to ensure magenta guide + spacing tick nodes emit cleanly.
    let _ = app.tick();

    // Commit drag and verify snapped coordinates landed cleanly (`pin_x == 5.5`, `pin_y == 2.5`).
    view.canvas
        .borrow_mut()
        .on_drag(&mut view.doc.borrow_mut(), DragPhase::End, move_pt, mods);
    {
        let doc = view.doc.borrow();
        let sh3 = doc.current_page().unwrap().shape(3).unwrap();
        assert!((sh3.xform.pin_x - 5.5).abs() < 1e-4, "snapped pin_x={}", sh3.xform.pin_x);
        assert!((sh3.xform.pin_y - 2.5).abs() < 1e-4, "snapped pin_y={}", sh3.xform.pin_y);
    }
    assert!(view.canvas.borrow().smart_guides.is_empty());
}

#[test]
fn wave9_custom_masters_my_masters_dock_style_propagation_and_stencil_export() {
    use atrium_diagram::stencil_dock::{DockAction, MY_MASTERS_PACK};
    use officina_diagram::model::{Color, Diagram, Fill, Page, Stroke};
    use officina_diagram::native::read_stencil;

    let mut d = Diagram::new();
    d.pages.push(Page::new(2, "Page-2"));
    d.next_id = 50;

    let blue = Color::rgb(0x25, 0x63, 0xEB);
    let emerald = Color::rgb(0x16, 0xA3, 0x4A);
    let rose = Color::rgb(0xE1, 0x1D, 0x48);

    let mut box1 = Shape::new_rect(10, 2.0, 3.0, 2.0, 1.0);
    box1.text = ShapeText::plain("Service Node");
    box1.style.fill = Some(Fill::Solid(blue));
    box1.style.stroke = Some(Stroke { color: Some(Color::rgb(0x11, 0x18, 0x27)), ..Default::default() });
    d.pages[0].add_shape(box1);

    let (mut app, view) = make_app_with(Doc::from_diagram("masters.odiagram", d));
    view.canvas.borrow_mut().selected = vec![10];
    let _ = app.tick();

    // 1. Save Selection as Master via Cmd -> switches Stencil Dock to `My Masters`.
    view.run_cmd(Cmd::SaveSelectionAsMaster);
    assert_eq!(view.active_pack.get(), MY_MASTERS_PACK);
    assert_eq!(view.doc.borrow().diagram.masters.len(), 1);
    assert_eq!(view.doc.borrow().diagram.masters[0].name, "Service Node");
    let mid = view.doc.borrow().diagram.masters[0].id;
    let _ = app.tick();

    // 2. Place a second instance onto Page 1 from `My Masters` dock, and another onto Page 2.
    view.run_dock_action(DockAction::SelectMyMasters);
    view.run_dock_action(DockAction::PlaceDocMaster(0));
    let inst_p1 = view.canvas.borrow().selected[0];
    assert_ne!(inst_p1, 10);

    view.doc.borrow_mut().select_page(1);
    view.run_dock_action(DockAction::PlaceDocMaster(0));
    let inst_p2_sync = view.canvas.borrow().selected[0];
    view.run_dock_action(DockAction::PlaceDocMaster(0));
    let inst_p2_override = view.canvas.borrow().selected[0];

    // Locally override fill on `inst_p2_override` to rose so propagation preserves it.
    {
        let mut doc = view.doc.borrow_mut();
        if let Some(sh) = doc.diagram.pages[1].shape_mut(inst_p2_override) {
            sh.style.fill = Some(Fill::Solid(rose));
        }
    }

    // 3. Recolor original shape 10 on Page 0 to emerald, then propagate master style across pages!
    view.doc.borrow_mut().select_page(0);
    {
        let mut doc = view.doc.borrow_mut();
        if let Some(sh) = doc.diagram.pages[0].shape_mut(10) {
            sh.style.fill = Some(Fill::Solid(emerald));
        }
    }
    view.canvas.borrow_mut().selected = vec![10];
    view.run_cmd(Cmd::PropagateMasterStyle);

    {
        let doc = view.doc.borrow();
        assert_eq!(
            doc.diagram.master(mid).unwrap().root_shape().unwrap().style.fill,
            Some(Fill::Solid(emerald))
        );
        assert_eq!(
            doc.diagram.pages[0].shape(inst_p1).unwrap().style.fill,
            Some(Fill::Solid(emerald))
        );
        assert_eq!(
            doc.diagram.pages[1].shape(inst_p2_sync).unwrap().style.fill,
            Some(Fill::Solid(emerald))
        );
        assert_eq!(
            doc.diagram.pages[1].shape(inst_p2_override).unwrap().style.fill,
            Some(Fill::Solid(rose)),
            "local override must be preserved during master style propagation"
        );
    }

    // Undo reverts master & propagated instances atomically.
    view.run_cmd(Cmd::Undo);
    assert_eq!(
        view.doc.borrow().diagram.pages[1].shape(inst_p2_sync).unwrap().style.fill,
        Some(Fill::Solid(blue))
    );
    view.run_cmd(Cmd::Redo);
    assert_eq!(
        view.doc.borrow().diagram.pages[1].shape(inst_p2_sync).unwrap().style.fill,
        Some(Fill::Solid(emerald))
    );

    // 4. Export Document Stencil as `.ostencil` and `.vssx`.
    let ostencil = files::encode(&view.doc.borrow(), Format::Stencil, view.fonts()).unwrap();
    let loaded = read_stencil(&ostencil).unwrap();
    assert_eq!(loaded.masters.len(), 1);
    assert_eq!(loaded.masters[0].name, "Service Node");

    let vssx = files::encode(&view.doc.borrow(), Format::Vssx, view.fonts()).unwrap();
    assert!(vssx.starts_with(b"PK\x03\x04"), "expected valid ZIP/VSSX stencil package");
}

#[test]
fn wave9_presentation_mode_navigation_single_click_hyperlink_and_toolbar_budget() {
    use officina_diagram::model::{Diagram, Hyperlink, Page};
    use pergola::event::{Event, Key, KeyEventKind};
    use pergola::geom::Rect;

    let mut d = Diagram::new();
    d.pages[0].name = "Overview".into();
    let mut bg = Page::new(2, "MasterBG");
    bg.is_background = true;
    d.pages.push(bg);
    d.pages.push(Page::new(3, "Architecture"));
    d.pages.push(Page::new(4, "Details"));

    let mut btn = Shape::new_rect(10, 4.0, 3.0, 2.5, 1.2);
    btn.text = ShapeText::plain("Jump to Details");
    btn.hyperlinks.push(Hyperlink {
        name: "Details".into(),
        sub_address: "Details".into(),
        ..Default::default()
    });
    d.pages[0].add_shape(btn);

    let (mut app, view) = make_app_with(Doc::from_diagram("deck.odiagram", d));
    view.size.set((1280.0, 720.0));
    let _ = app.tick();

    // Verify 1280x720 OfficinaRibbon renders the 5 tabs + Search… Command Palette pill,
    // and Review tab exposes Present (`F5`).
    let normal_texts: Vec<String> = collect_all_node_ids(app.tree())
        .into_iter()
        .filter_map(|id| match app.tree().get(id) {
            Some(Node::Text { content, .. }) => Some(content.clone()),
            _ => None,
        })
        .collect();
    for tab in ["Draw", "Insert", "Arrange", "Canvas", "Review", "Search…"] {
        assert!(
            normal_texts.iter().any(|s| s == tab),
            "expected Ribbon item '{tab}' at 1280x720"
        );
    }
    view.ribbon_state.ribbon.select_tab(4); // Review tab
    view.changed();
    let _ = app.tick();
    let review_texts = collect_text_nodes(app.tree());
    assert!(
        review_texts.iter().any(|s| s == "Present"),
        "expected Present button on Review tab at 1280x720"
    );

    // 1. Press F5 to enter Presentation Mode -> full-window viewport, hides chrome, shows HUD.
    view.handle_key_event(&Event::Key {
        kind: KeyEventKind::Down,
        key: Key::F(5),
        chars: String::new(),
        modifiers: Modifiers::default(),
    });
    assert!(view.presentation_mode.get());
    let _ = app.tick();
    assert_eq!(view.canvas.borrow().camera.viewport, Rect::new(0.0, 0.0, 1280.0, 720.0));

    let pres_texts: Vec<String> = collect_all_node_ids(app.tree())
        .into_iter()
        .filter_map(|id| match app.tree().get(id) {
            Some(Node::Text { content, .. }) => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert!(pres_texts.iter().any(|s| s == "Page 1 / 3"), "HUD missing Page 1 / 3: {pres_texts:?}");
    assert!(!pres_texts.iter().any(|s| s == "Search…"), "ribbon must be hidden in Presentation Mode");

    // 2. Right arrow skips background page (index 1) and lands on "Architecture" (index 2).
    view.handle_key_event(&Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Right,
        chars: String::new(),
        modifiers: Modifiers::default(),
    });
    assert_eq!(view.doc.borrow().page_idx, 2);

    // Space advances to "Details" (index 3), Left returns to "Architecture" (index 2), Left returns to "Overview" (index 0).
    view.handle_key_event(&Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        chars: " ".into(),
        modifiers: Modifiers::default(),
    });
    assert_eq!(view.doc.borrow().page_idx, 3);
    view.handle_key_event(&Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Left,
        chars: String::new(),
        modifiers: Modifiers::default(),
    });
    assert_eq!(view.doc.borrow().page_idx, 2);
    view.handle_key_event(&Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Left,
        chars: String::new(),
        modifiers: Modifiers::default(),
    });
    assert_eq!(view.doc.borrow().page_idx, 0);
    let _ = app.tick();

    // 3. Single-click (NO Ctrl/Cmd modifier!) on shape 10 jumps directly to "Details" (page_idx 3).
    let click_pt = {
        let cv = view.canvas.borrow();
        let h_in = view.doc.borrow().current_page().unwrap().height_in;
        cv.camera.in_to_screen(h_in, 5.25, 3.6)
    };
    let outcome = view
        .canvas
        .borrow()
        .click_presentation_hyperlink(&view.doc.borrow(), click_pt);
    assert_eq!(outcome, atrium_diagram::canvas::CanvasOutcome::JumpToPage(3));
    assert!(view.jump_to_page(3));
    assert_eq!(view.doc.borrow().page_idx, 3);

    // 4. Esc exits Presentation Mode cleanly and restores normal workspace.
    view.handle_key_event(&Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Escape,
        chars: String::new(),
        modifiers: Modifiers::default(),
    });
    assert!(!view.presentation_mode.get());
}

#[test]
fn wave9_d2_export_format_detection_and_manifest() {
    use officina_diagram::model::{Diagram, TO_PART_WHOLE_SHAPE};

    assert_eq!(files::format_of("topology.d2"), Format::D2);
    assert!(files::is_import_only("topology.d2"));

    let mut d = Diagram::new();
    let mut gw = Shape::new_rect(1, 1.0, 3.0, 2.0, 1.0);
    gw.name = "Cloud Gateway".into();
    gw.text = ShapeText::plain("Edge Gateway");
    d.pages[0].add_shape(gw);

    let mut db = Shape::new_rect(2, 6.0, 3.0, 2.0, 1.0);
    db.name = "Database".into();
    db.text = ShapeText::plain("Tessera CAS");
    d.pages[0].add_shape(db);

    let mut conn = Shape::new_connector(3, 3.0, 3.5, 6.0, 3.5);
    conn.text = ShapeText::plain("TLS");
    d.pages[0].add_shape(conn);
    d.pages[0].connects.push(Connect {
        from_sheet: 3,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: 1,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    d.pages[0].connects.push(Connect {
        from_sheet: 3,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: 2,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });

    let (_app, view) = make_app_with(Doc::from_diagram("topo.odiagram", d));
    let d2_bytes = files::encode(&view.doc.borrow(), Format::D2, view.fonts()).unwrap();
    let d2 = String::from_utf8(d2_bytes).unwrap();
    assert!(d2.starts_with("direction: right\n"), "{d2}");
    assert!(d2.contains("shape: cloud"), "{d2}");
    assert!(d2.contains("shape: cylinder"), "{d2}");
    assert!(d2.contains("n1 -> n2: \"TLS\""), "{d2}");

    view.run_cmd(Cmd::ExportD2);
    view.run_cmd(Cmd::ExportStencil);
    view.run_cmd(Cmd::ExportVssx);
    assert_eq!(
        view.take_cmds(),
        vec![Cmd::ExportD2, Cmd::ExportStencil, Cmd::ExportVssx]
    );
}

#[test]
fn wave10_legend_and_bom_table_smart_builders_undo_redo_and_toolbar_fit() {
    use atrium_diagram::inspector::InspectorAction;
    use atrium_diagram::palette::ENTRIES;
    use officina_diagram::legend::{CELL_BOM_TAG, CELL_LEGEND_TAG};
    use officina_diagram::model::{Color, Diagram, Fill, Layer, PropType, ShapeProperty};

    // 1. Verify all Wave 10 Command Palette entries are registered.
    for required in [
        "Insert Legend Card",
        "Insert BOM Summary Table",
        "Compare with Baseline (Diff)",
        "Compare with File…",
        "Export Diff Markdown (.md)…",
        "Clear Diff Overlay",
        "Export Excalidraw (.excalidraw)…",
    ] {
        assert!(
            ENTRIES.iter().any(|e| e.label == required),
            "Command Palette missing Wave 10 entry {required:?}"
        );
    }

    let mut d = Diagram::new();
    d.pages[0].width_in = 14.0;
    d.pages[0].height_in = 10.0;
    d.pages[0].layers.push(Layer {
        id: 1,
        name: "Compute".into(),
        color: Some(0x2563EB),
        visible: true,
        ..Default::default()
    });
    for i in 0..2u32 {
        let mut s = Shape::new_rect(10 + i, 1.0 + (i as f64) * 2.0, 6.0, 1.5, 0.8);
        s.text = ShapeText::plain("API Node");
        s.layer_members = vec![1];
        s.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
        s.properties.push(ShapeProperty {
            name: "Tier".into(),
            label: "Tier".into(),
            prop_type: PropType::String,
            value: "Edge".into(),
            ..Default::default()
        });
        s.properties.push(ShapeProperty {
            name: "Cost".into(),
            label: "Cost".into(),
            prop_type: PropType::Currency,
            value: "$150".into(),
            ..Default::default()
        });
        d.pages[0].add_shape(s);
    }
    let mut db = Shape::new_rect(20, 1.0, 4.0, 1.5, 0.8);
    db.text = ShapeText::plain("Tessera DB");
    db.style.fill = Some(Fill::Solid(Color::rgb(0x16, 0xA3, 0x4A)));
    db.properties.push(ShapeProperty {
        name: "Tier".into(),
        label: "Tier".into(),
        prop_type: PropType::String,
        value: "Data".into(),
        ..Default::default()
    });
    db.properties.push(ShapeProperty {
        name: "Cost".into(),
        label: "Cost".into(),
        prop_type: PropType::Currency,
        value: "$400".into(),
        ..Default::default()
    });
    d.pages[0].add_shape(db);
    d.next_id = 30;

    let (mut app, view) = make_app_with(Doc::from_diagram("wave10.odiagram", d));
    let _ = app.tick();

    // 2. Verify SMART BUILDERS (+ Legend, + BOM) in Inspector Data tab and 1280x720 Ribbon (`Search…`).
    view.inspector_open.set(true);
    view.inspector_state.borrow().shell.select_tab(2); // Data tab
    view.changed();
    let _ = app.tick();
    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t == "Search…") && texts.iter().any(|t| t == "Review"),
        "1280x720 Ribbon must keep Review tab and Search… pill visible"
    );
    assert!(
        texts.iter().any(|t| t == "+ Legend") && texts.iter().any(|t| t == "+ BOM"),
        "SMART BUILDERS inspector Data tab must expose + Legend and + BOM buttons"
    );

    // 3. Insert Legend Card via Inspector action, verify single Undo/Redo.
    let pre_legend_count = view.doc.borrow().current_page().unwrap().shapes.len();
    view.run_inspector_action(InspectorAction::InsertLegend);
    let _ = app.tick();
    let legend_id = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shapes
        .iter()
        .find(|s| s.kind == ShapeKind::Group && s.cells.contains_key(CELL_LEGEND_TAG))
        .map(|s| s.id)
        .expect("legend group inserted");
    assert_eq!(view.canvas.borrow().selected, vec![legend_id]);
    assert!(view.doc.borrow().current_page().unwrap().shapes.len() > pre_legend_count);

    view.run_cmd(Cmd::Undo);
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shapes.len(),
        pre_legend_count
    );
    view.run_cmd(Cmd::Redo);
    assert!(view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(legend_id)
        .is_some());

    // 4. Insert BOM Summary Table via Cmd::InsertBomTable, verify total ($700.00) & Undo/Redo.
    let pre_bom_count = view.doc.borrow().current_page().unwrap().shapes.len();
    view.run_cmd(Cmd::InsertBomTable);
    let _ = app.tick();
    let bom_id = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shapes
        .iter()
        .find(|s| s.kind == ShapeKind::Group && s.cells.contains_key(CELL_BOM_TAG))
        .map(|s| s.id)
        .expect("BOM group inserted");
    assert_eq!(view.canvas.borrow().selected, vec![bom_id]);
    let bom_child_texts: Vec<String> = {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        let g = page.shape(bom_id).unwrap();
        g.children
            .iter()
            .filter_map(|&cid| page.shape(cid))
            .map(|c| c.text.plain_string())
            .collect()
    };
    assert!(
        bom_child_texts.iter().any(|t| t == "$700.00"),
        "BOM table must sum Cost column ($150*2 + $400 = $700.00); got {bom_child_texts:?}"
    );
    assert!(bom_child_texts.iter().any(|t| t == "API Node"));
    assert!(bom_child_texts.iter().any(|t| t == "Tessera DB"));

    view.run_cmd(Cmd::Undo);
    assert_eq!(
        view.doc.borrow().current_page().unwrap().shapes.len(),
        pre_bom_count
    );
    view.run_cmd(Cmd::Redo);
    assert!(view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(bom_id)
        .is_some());
}

#[test]
fn wave10_diagram_diff_baseline_overlays_click_to_jump_and_markdown_export() {
    use officina_diagram::diff::ChangeKind;
    use officina_diagram::model::{Diagram, Page, Xform2D};
    use officina_diagram::ops::DiagramOp;

    let mut d = Diagram::new();
    d.pages[0].name = "Core".into();
    let mut s1 = Shape::new_rect(10, 1.0, 2.0, 2.0, 1.0);
    s1.text = ShapeText::plain("Gateway");
    d.pages[0].add_shape(s1);
    let mut s2 = Shape::new_rect(11, 5.0, 2.0, 2.0, 1.0);
    s2.text = ShapeText::plain("Legacy Bus");
    d.pages[0].add_shape(s2);

    let mut p2 = Page::new(2, "Storage");
    let mut s3 = Shape::new_rect(20, 2.0, 3.0, 2.0, 1.0);
    s3.text = ShapeText::plain("Ledger");
    p2.add_shape(s3);
    d.pages.push(p2);
    d.next_id = 30;

    let (mut app, view) = make_app_with(Doc::from_diagram("arch.odiagram", d));
    let _ = app.tick();

    // Mutate after open (baseline was snapshotted on open!):
    // - Modify shape 10 on Page 0 (move + rename)
    // - Remove shape 11 on Page 0 (ghost box!)
    // - Add shape 31 on Page 0
    // - Modify shape 20 on Page 1 (for cross-page click-to-jump)
    {
        let mut doc = view.doc.borrow_mut();
        let pid0 = doc.diagram.pages[0].id;
        let pid1 = doc.diagram.pages[1].id;
        let mut added = Shape::new_rect(31, 8.0, 5.0, 1.8, 0.9);
        added.text = ShapeText::plain("Audit Sink");
        doc.run(
            "Revise Architecture",
            vec![
                DiagramOp::SetShapeXform {
                    page_id: pid0,
                    shape_id: 10,
                    xform: Xform2D::rect(1.5, 2.5, 2.0, 1.0),
                },
                DiagramOp::SetShapeText {
                    page_id: pid0,
                    shape_id: 10,
                    text: Box::new(ShapeText::plain("Gateway v2")),
                },
                DiagramOp::RemoveShape {
                    page_id: pid0,
                    shape_id: 11,
                },
                DiagramOp::InsertShape {
                    page_id: pid0,
                    shape: Box::new(added),
                    parent: None,
                    z_index: 2,
                },
                DiagramOp::SetShapeText {
                    page_id: pid1,
                    shape_id: 20,
                    text: Box::new(ShapeText::plain("Ledger v2")),
                },
            ],
        );
    }

    // Compare with Baseline works immediately without loading a second file.
    view.run_cmd(Cmd::CompareWithBaseline);
    assert!(view.diff_open.get());
    let diff = view
        .active_diff
        .borrow()
        .clone()
        .expect("active diff populated");
    assert_eq!(diff.pages.len(), 2);
    assert_eq!(diff.shape_diffs.len(), 4);

    // Floating Diff Summary Panel & visual diff badges (+, ~, -) render on tick.
    let _ = app.tick();
    let texts = collect_text_nodes(app.tree());
    assert!(
        texts.iter().any(|t| t.contains("DIAGRAM DIFF") && t.contains("+1") && t.contains("~2") && t.contains("-1")),
        "Diff Summary Panel must show +1 ~2 -1; got {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "+"));
    assert!(texts.iter().any(|t| t == "~"));
    assert!(texts.iter().any(|t| t == "-"));

    // Click-to-jump onto removed ghost shape 11 centers camera without panicking.
    let removed_idx = diff
        .shape_diffs
        .iter()
        .position(|sd| sd.shape_id == 11 && sd.kind == ChangeKind::Removed)
        .expect("removed entry");
    assert!(view.jump_to_diff_entry(removed_idx));
    assert_eq!(view.doc.borrow().page_idx, 0);
    assert!(view.canvas.borrow().selected.is_empty());

    // Click-to-jump onto Page 1 modified shape 20 switches page and selects shape 20!
    let p1_idx = diff
        .shape_diffs
        .iter()
        .position(|sd| sd.shape_id == 20 && sd.page_idx == 1)
        .expect("page 1 entry");
    assert!(view.jump_to_diff_entry(p1_idx));
    assert_eq!(view.doc.borrow().page_idx, 1);
    assert_eq!(view.canvas.borrow().selected, vec![20]);

    // Diff Markdown export returns deterministic bounded changelog.
    let md = view.diff_markdown();
    assert!(md.contains("# Diagram Diff Summary"));
    assert!(md.contains("Audit Sink"));
    assert!(md.contains("Legacy Bus"));
    assert!(md.contains("Ledger v2"));

    // I/O commands queue cleanly.
    view.run_cmd(Cmd::CompareWithFile);
    view.run_cmd(Cmd::ExportDiffMarkdown);
    assert_eq!(
        view.take_cmds(),
        vec![Cmd::CompareWithFile, Cmd::ExportDiffMarkdown]
    );

    // Clear Diff closes panel and removes active diff.
    view.run_cmd(Cmd::ClearDiff);
    assert!(!view.diff_open.get());
    assert!(view.active_diff.borrow().is_none());
}

#[test]
fn wave10_excalidraw_full_edit_format_and_export() {
    use officina_diagram::model::{Diagram, TO_PART_WHOLE_SHAPE};

    assert_eq!(files::format_of("board.excalidraw"), Format::Excalidraw);
    assert_eq!(files::format_of("BOARD.EXCALIDRAW"), Format::Excalidraw);
    assert!(
        !files::is_import_only("board.excalidraw"),
        "Excalidraw is full edit mode, not import-only"
    );

    let mut d = Diagram::new();
    let mut a = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
    a.text = ShapeText::plain("Client");
    d.pages[0].add_shape(a);
    let mut b = Shape::new_rect(2, 5.0, 2.0, 2.0, 1.0);
    b.text = ShapeText::plain("Server");
    d.pages[0].add_shape(b);
    let c = Shape::new_connector(3, 3.0, 2.5, 5.0, 2.5);
    d.pages[0].add_shape(c);
    d.pages[0].connects.push(Connect {
        from_sheet: 3,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: 1,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    d.pages[0].connects.push(Connect {
        from_sheet: 3,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: 2,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });

    let (_app, view) = make_app_with(Doc::from_diagram("board.excalidraw", d));
    let bytes = files::encode(&view.doc.borrow(), Format::Excalidraw, view.fonts())
        .expect("encode excalidraw");
    let json = String::from_utf8(bytes).expect("utf-8 json");
    assert!(json.contains("\"type\":\"excalidraw\"") || json.contains("\"type\": \"excalidraw\""), "{json}");
    assert!(json.contains("Client"), "{json}");
    assert!(json.contains("Server"), "{json}");

    view.run_cmd(Cmd::ExportExcalidraw);
    assert_eq!(view.take_cmds(), vec![Cmd::ExportExcalidraw]);
}

fn make_app_1280x720(doc: Doc) -> (App<DiagramApp>, DiagramApp) {
    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(doc, dirty.clone(), (1280.0, 720.0));
    let mut app = App::new_with_flag(view.clone(), dirty);
    let _ = app.tick();
    (app, view)
}

#[test]
fn wave11_mind_map_builder_child_sibling_contextual_inspector_and_undo_redo() {
    use officina_diagram::mindmap::{is_mind_map_shape, CELL_MINDMAP_ROLE};

    let (mut app, view) = make_app_1280x720(Doc::new("Untitled.odiagram"));

    // Command Palette exposes Mind Map commands.
    let labels: Vec<&str> = atrium_diagram::palette::ENTRIES
        .iter()
        .map(|e| e.label)
        .collect();
    assert!(labels.contains(&"Insert Mind Map"));
    assert!(labels.contains(&"Mind Map: Add Child Topic"));
    assert!(labels.contains(&"Mind Map: Add Sibling Topic"));

    // 1. Insert Mind Map via Cmd -> 5 nodes (1 root + 4 branches) + 4 curved connectors.
    view.run_cmd(Cmd::InsertMindMap);
    {
        let d = view.doc.borrow();
        let page = d.current_page().unwrap();
        let mm_nodes = page.shapes.iter().filter(|s| is_mind_map_shape(s)).count();
        assert_eq!(mm_nodes, 5);
        assert_eq!(page.shapes.len(), 9);
    }

    // Select a primary branch and add child + sibling via Inspector/Cmd.
    let branch_id = {
        let d = view.doc.borrow();
        d.current_page()
            .unwrap()
            .shapes
            .iter()
            .find(|s| s.cells.get(CELL_MINDMAP_ROLE).and_then(|c| c.val.as_str()) == Some("branch"))
            .unwrap()
            .id
    };
    view.canvas.borrow_mut().selected = vec![branch_id];
    let _ = app.tick();

    view.run_cmd(Cmd::AddMindMapChild);
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shapes
            .iter()
            .filter(|s| is_mind_map_shape(s))
            .count(),
        6
    );

    view.run_cmd(Cmd::AddMindMapSibling);
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shapes
            .iter()
            .filter(|s| is_mind_map_shape(s))
            .count(),
        7
    );
    let _ = app.tick();

    // Undo all 3 transactions back to empty page, then Redo all 3.
    view.run_cmd(Cmd::Undo);
    view.run_cmd(Cmd::Undo);
    view.run_cmd(Cmd::Undo);
    assert_eq!(view.doc.borrow().current_page().unwrap().shapes.len(), 0);
    view.run_cmd(Cmd::Redo);
    view.run_cmd(Cmd::Redo);
    view.run_cmd(Cmd::Redo);
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shapes
            .iter()
            .filter(|s| is_mind_map_shape(s))
            .count(),
        7
    );
}

#[test]
fn wave11_timeline_builder_append_redistribute_and_undo_redo() {
    use officina_diagram::timeline::{find_timeline_bar_for_shape, CELL_TIMELINE_ROLE};

    let (mut app, view) = make_app_1280x720(Doc::new("Untitled.odiagram"));
    // Render unselected inspector at 1280x720 to verify SMART BUILDERS (+ MindMap / + Timeln) fits cleanly.
    let _ = app.tick();

    view.run_cmd(Cmd::InsertTimeline);
    let bar_id = view.canvas.borrow().selected[0];
    {
        let d = view.doc.borrow();
        let page = d.current_page().unwrap();
        assert_eq!(find_timeline_bar_for_shape(page, bar_id), Some(bar_id));
        let milestones = page
            .shapes
            .iter()
            .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("milestone"))
            .count();
        assert_eq!(milestones, 4);
    }

    // Render contextual Timeline Inspector (+ Milestone) at 1280x720.
    let _ = app.tick();

    // Append milestone from bar, then append another from the newly selected milestone diamond!
    view.run_cmd(Cmd::AddTimelineMilestone);
    view.run_cmd(Cmd::AddTimelineMilestone);

    {
        let d = view.doc.borrow();
        let page = d.current_page().unwrap();
        let mut xs: Vec<f64> = page
            .shapes
            .iter()
            .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("milestone"))
            .map(|s| s.xform.pin_x)
            .collect();
        assert_eq!(xs.len(), 6);
        xs.sort_by(f64::total_cmp);
        let step = xs[1] - xs[0];
        for win in xs.windows(2) {
            assert!(((win[1] - win[0]) - step).abs() < 1e-4, "uneven timeline spacing: {xs:?}");
        }
    }

    // Undo back to 0 shapes, Redo back to 6 milestones.
    view.run_cmd(Cmd::Undo);
    view.run_cmd(Cmd::Undo);
    view.run_cmd(Cmd::Undo);
    assert_eq!(view.doc.borrow().current_page().unwrap().shapes.len(), 0);
    view.run_cmd(Cmd::Redo);
    view.run_cmd(Cmd::Redo);
    view.run_cmd(Cmd::Redo);
    assert_eq!(
        view.doc
            .borrow()
            .current_page()
            .unwrap()
            .shapes
            .iter()
            .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("milestone"))
            .count(),
        6
    );
}

#[test]
fn wave11_all_eight_templates_gallery_and_commands() {
    use officina_diagram::templates::builtin_templates;

    assert_eq!(builtin_templates().len(), 8);
    let (mut app, view) = make_app_1280x720(Doc::new("Untitled.odiagram"));

    // Open Template Gallery overlay and render at 1280x720 with all 8 cards.
    view.run_cmd(Cmd::ToggleTemplates);
    assert!(view.templates_open.get());
    let _ = app.tick();

    let cases = [
        (Cmd::NewTemplateSystemArch, "System Architecture"),
        (Cmd::NewTemplateMicroservices, "Microservices Topology"),
        (Cmd::NewTemplateBpmn, "Cross-Functional Process"),
        (Cmd::NewTemplateOrgChart, "Engineering Org Chart"),
        (Cmd::NewTemplateErSchema, "Database ER Schema"),
        (Cmd::NewTemplateFloorPlan, "Office Floor Plan"),
        (Cmd::NewTemplateMindMap, "Product Mind Map"),
        (Cmd::NewTemplateTimeline, "Project Timeline"),
    ];
    for (cmd, expected_title) in cases {
        view.run_cmd(cmd);
        let d = view.doc.borrow();
        assert_eq!(d.diagram.title, expected_title);
        assert!(
            !d.current_page().unwrap().shapes.is_empty(),
            "template {expected_title} should populate shapes"
        );
    }

    let mut pal = view.palette.borrow_mut();
    pal.open();
    pal.query.set(TextEdit::new("Template:"));
    assert_eq!(pal.matches().len(), 8);
}

#[test]
fn wave11_odg_edit_export_high_dpi_png_and_interactive_svg() {
    use officina_diagram::model::{Diagram, Hyperlink, Layer, PropType, ShapeProperty};

    // 1. ODG full edit mode + pure-Rust ODF 1.3 export (uncompressed `mimetype` entry #0).
    assert_eq!(files::format_of("roadmap.odg"), Format::Odg);
    assert!(!files::is_import_only("roadmap.odg"));

    let mut d = Diagram::new();
    d.title = "Wave 11 Roadmap".into();
    d.pages[0].layers.push(Layer {
        id: 1,
        name: "Delivery".into(),
        ..Default::default()
    });
    let mut s1 = Shape::new_rect(10, 1.5, 4.0, 2.5, 1.0);
    s1.name = "Release Node".into();
    s1.text = ShapeText::plain("GA Launch");
    s1.layer_members.push(1);
    s1.properties.push(ShapeProperty {
        name: "Owner".into(),
        prop_type: PropType::String,
        value: "Platform".into(),
        ..Default::default()
    });
    s1.hyperlinks.push(Hyperlink {
        address: "https://atrium.example.org/release".into(),
        ..Default::default()
    });
    d.pages[0].add_shape(s1);

    let mut s2 = Shape::new_rect(11, 5.5, 4.0, 2.5, 1.0);
    s2.name = "Hostile".into();
    s2.text = ShapeText::plain("Blocked Link");
    s2.hyperlinks.push(Hyperlink {
        address: "javascript:alert(1)".into(),
        ..Default::default()
    });
    d.pages[0].add_shape(s2);

    let (_app, view) = make_app_with(Doc::from_diagram("roadmap.odg", d));

    let odg_bytes =
        files::encode(&view.doc.borrow(), Format::Odg, view.fonts()).expect("encode .odg");
    assert!(odg_bytes.starts_with(b"PK\x03\x04"), "ODG must be a valid ZIP");
    // ODF 1.3 §3.3: `mimetype` is entry #0, stored uncompressed (method 0), exact MIME string.
    let comp_method = u16::from_le_bytes([odg_bytes[8], odg_bytes[9]]);
    let fname_len = u16::from_le_bytes([odg_bytes[26], odg_bytes[27]]) as usize;
    let extra_len = u16::from_le_bytes([odg_bytes[28], odg_bytes[29]]) as usize;
    assert_eq!(comp_method, 0);
    assert_eq!(extra_len, 0);
    assert_eq!(&odg_bytes[30..30 + fname_len], b"mimetype");
    let mime = b"application/vnd.oasis.opendocument.graphics";
    assert_eq!(&odg_bytes[30 + fname_len..30 + fname_len + mime.len()], mime);

    // 2. High-DPI PNG (150 DPI) vs Standard PNG (96 DPI), both within 4096 px cap.
    let png_96 =
        files::encode(&view.doc.borrow(), Format::Png, view.fonts()).expect("encode 96 dpi png");
    let png_150 = files::encode(&view.doc.borrow(), Format::PngHighDpi, view.fonts())
        .expect("encode 150 dpi png");
    let png_dims = |b: &[u8]| -> (u32, u32) {
        assert!(b.starts_with(b"\x89PNG\r\n\x1a\n"));
        let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
        let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
        (w, h)
    };
    let (w96, h96) = png_dims(&png_96);
    let (w150, h150) = png_dims(&png_150);
    assert_eq!((w96, h96), (1056, 816));
    assert_eq!((w150, h150), (1650, 1275));
    assert!(w150 > w96 && h150 > h96 && w150 <= 4_096 && h150 <= 4_096);

    // 3. Interactive SVG export preserves semantic groups, safe https:// link, and strips javascript:.
    let svg_bytes =
        files::encode(&view.doc.borrow(), Format::Svg, view.fonts()).expect("encode svg");
    let svg = String::from_utf8(svg_bytes).expect("utf-8 svg");
    assert!(svg.contains("<desc>Wave 11 Roadmap</desc>"));
    assert!(svg.contains("data-shape-id=\"10\""));
    assert!(svg.contains("data-layer=\"Delivery\""));
    assert!(svg.contains("data-prop-owner=\"Platform\""));
    assert!(svg.contains("<title>GA Launch</title>"));
    assert!(svg.contains(
        "<a href=\"https://atrium.example.org/release\" target=\"_blank\" rel=\"noopener noreferrer\">"
    ));
    assert!(!svg.contains("javascript:"));

    // 4. I/O commands queue cleanly.
    view.run_cmd(Cmd::ExportOdg);
    view.run_cmd(Cmd::ExportPngHighDpi);
    assert_eq!(
        view.take_cmds(),
        vec![Cmd::ExportOdg, Cmd::ExportPngHighDpi]
    );
}

fn collect_tree_texts(tree: &NodeTree) -> Vec<String> {
    collect_all_node_ids(tree)
        .into_iter()
        .filter_map(|id| match tree.get(id) {
            Some(Node::Text { content, .. }) => Some(content.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn wave13_richtext_inline_markup_inspector_controls_palette_and_undo_redo() {
    use atrium_diagram::inspector::InspectorAction;
    use officina_diagram::richtext::{format_inline_rich_text, BULLET_PREFIX, MONO_FONT_FAMILY};

    let (view, mut app) = make_app();
    view.run_cmd(Cmd::InsertRect);
    let _ = app.tick();
    let sid = view.canvas.borrow().selected[0];

    // 1. Inline text edit round-trips lightweight inline rich-text markup into native multi-run ShapeText.
    app.handle_event(key_down(Key::Enter, "", Modifiers::default()));
    let _ = app.tick();
    assert!(view.canvas.borrow().text_edit.is_some());

    let markup = "- **Launch** *fast* `v2`";
    for ch in markup.chars() {
        app.handle_event(key_down(Key::Char, &ch.to_string(), Modifiers::default()));
    }
    app.handle_event(key_down(Key::Enter, "", Modifiers::default()));
    let _ = app.tick();
    assert!(view.canvas.borrow().text_edit.is_none());

    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(sid).unwrap();
        assert_eq!(sh.text.plain_string(), format!("{BULLET_PREFIX}Launch fast v2"));
        assert_eq!(format_inline_rich_text(&sh.text), markup);
        assert!(sh.text.char_styles.iter().any(|c| c.bold));
        assert!(sh.text.char_styles.iter().any(|c| c.italic));
        assert!(sh.text.char_styles.iter().any(|c| c.font == MONO_FONT_FAMILY));
    }

    // Re-opening FrameEdit loads lossless inline markup back into the editor.
    app.handle_event(key_down(Key::Enter, "", Modifiers::default()));
    let _ = app.tick();
    assert_eq!(
        view.canvas.borrow().text_edit.as_ref().map(|e| e.text.as_str()),
        Some(markup)
    );
    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();

    // 2. Contextual Selection Inspector Style tab renders visual TEXT controls (Phosphor B/I/U/• + Stepper).
    view.inspector_open.set(true);
    view.inspector_state.borrow().shell.select_tab(0); // Style tab
    view.changed();
    let _ = app.tick();
    let labels = collect_tree_texts(app.tree());
    assert!(labels.iter().any(|t| t.starts_with("TEXT (")), "TEXT section missing: {labels:?}");
    for glyph in [
        pergola::widgets::phosphor::TEXT_B,
        pergola::widgets::phosphor::TEXT_ITALIC,
        pergola::widgets::phosphor::TEXT_UNDERLINE,
        pergola::widgets::phosphor::LIST_BULLETS,
    ] {
        let s = glyph.to_string();
        assert!(labels.iter().any(|t| t == &s), "missing rich-text icon {glyph:?}");
    }

    // Toggle Bold, Italic, Bullet OFF, Size +2pt via Inspector and verify Undo/Redo.
    let size_before = view
        .doc
        .borrow()
        .current_page()
        .unwrap()
        .shape(sid)
        .unwrap()
        .text
        .char_styles[0]
        .size_pt;
    view.run_inspector_action(InspectorAction::RichTextToggleBold);
    view.run_inspector_action(InspectorAction::RichTextToggleItalic);
    view.run_inspector_action(InspectorAction::RichTextToggleBullet);
    view.run_inspector_action(InspectorAction::RichTextFontSizeDelta(2.0));
    let _ = app.tick();
    {
        let doc = view.doc.borrow();
        let sh = doc.current_page().unwrap().shape(sid).unwrap();
        assert!(sh.text.char_styles.iter().all(|c| c.bold));
        assert!(sh.text.char_styles.iter().all(|c| c.italic));
        assert!(!sh.text.plain_string().starts_with(BULLET_PREFIX));
        assert!((sh.text.char_styles[0].size_pt - (size_before + 2.0)).abs() < 1e-6);
    }

    // Command Palette exposes Text formatting entries.
    {
        let mut pal = view.palette.borrow_mut();
        pal.open();
        pal.query.set(TextEdit::new("Text:"));
        assert!(pal.matches().len() >= 6);
        pal.close();
    }

    // Undo all 4 style ops back to the inline-markup state.
    for _ in 0..4 {
        view.run_cmd(Cmd::Undo);
    }
    assert_eq!(
        format_inline_rich_text(&view.doc.borrow().current_page().unwrap().shape(sid).unwrap().text),
        markup
    );
    for _ in 0..4 {
        view.run_cmd(Cmd::Redo);
    }
    assert!(
        (view.doc.borrow().current_page().unwrap().shape(sid).unwrap().text.char_styles[0].size_pt
            - (size_before + 2.0))
            .abs()
            < 1e-6
    );
}

#[test]
fn wave13_interactive_table_ui_inspector_palette_and_undo_redo() {
    use atrium_diagram::inspector::InspectorAction;
    use officina_diagram::table::{find_table_for_shape, read_table_grid};

    let (view, mut app) = make_app();

    // Command Palette exposes Insert Table + row/column actions.
    {
        let mut pal = view.palette.borrow_mut();
        pal.open();
        pal.query.set(TextEdit::new("Insert Table"));
        assert!(pal.matches().iter().any(|e| e.cmd == Cmd::InsertTable));
        pal.close();
    }

    // Insert 3x3 table via Cmd::InsertTable.
    view.run_cmd(Cmd::InsertTable);
    let _ = app.tick();
    let table_id = view.canvas.borrow().selected[0];
    {
        let doc = view.doc.borrow();
        let page = doc.current_page().unwrap();
        assert_eq!(find_table_for_shape(page, table_id), Some((table_id, None)));
        let (rows, cols, grid) = read_table_grid(page, table_id).expect("table grid");
        assert_eq!((rows, cols), (3, 3));
        assert_eq!(grid[0], vec!["Name", "Details", "Status"]);
    }

    // Selection Inspector Data tab shows contextual TABLE section with `+ Row`, `+ Col`, `Edit Cell`,
    // AND contextual `[Table]` Ribbon tab appears in Tier 1.
    view.inspector_open.set(true);
    view.inspector_state.borrow().shell.select_tab(2); // Data tab
    view.changed();
    let _ = app.tick();
    let labels = collect_tree_texts(app.tree());
    assert!(labels.iter().any(|t| t == "Table"), "contextual Table ribbon tab missing");
    assert!(labels.iter().any(|t| t == "TABLE (3X3)"), "TABLE section missing: {labels:?}");
    assert!(labels.iter().any(|t| t == "+ Row"));
    assert!(labels.iter().any(|t| t == "+ Col"));
    assert!(labels.iter().any(|t| t == "Edit Cell"));

    // Edit cell (1, 0) via Inspector inline edit flow with rich text, then add row + column.
    view.run_inspector_action(InspectorAction::BeginEditTableCell {
        table_id,
        row: 1,
        col: 0,
    });
    assert_eq!(
        view.inspector_state.borrow().editing_table_cell,
        Some((table_id, 1, 0))
    );
    view.run_inspector_action(InspectorAction::CommitTableCell {
        table_id,
        row: 1,
        col: 0,
        text: "**Gateway** `v2`".into(),
    });
    assert!(view.inspector_state.borrow().editing_table_cell.is_none());

    view.run_inspector_action(InspectorAction::AddTableRow);
    view.run_inspector_action(InspectorAction::AddTableCol);
    let _ = app.tick();
    let labels_grown = collect_tree_texts(app.tree());
    assert!(labels_grown.iter().any(|t| t == "TABLE (4X4)"));

    {
        let doc = view.doc.borrow();
        let (r, c, grid) = read_table_grid(doc.current_page().unwrap(), table_id).expect("4x4 grid");
        assert_eq!((r, c), (4, 4));
        assert_eq!(grid[0], vec!["Name", "Details", "Status", "Column 4"]);
        assert_eq!(grid[1][0], "Gateway v2");
    }

    // Undo all 4 operations (Add Col, Add Row, Edit Cell, Insert Table) -> empty page, then Redo.
    for _ in 0..4 {
        view.run_cmd(Cmd::Undo);
    }
    assert!(view.doc.borrow().current_page().unwrap().shapes.is_empty());
    for _ in 0..4 {
        view.run_cmd(Cmd::Redo);
    }
    let (r, c, grid) =
        read_table_grid(view.doc.borrow().current_page().unwrap(), table_id).expect("redone grid");
    assert_eq!((r, c), (4, 4));
    assert_eq!(grid[1][0], "Gateway v2");
}

#[test]
fn wave13_undo_history_and_keyboard_shortcuts_overlays_and_720p_chrome_bounds() {
    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(Doc::new("Layout720p.odiagram"), dirty.clone(), (1280.0, 720.0));
    let mut app = App::new_with_flag(view.clone(), dirty);

    // 1. Verify 1280x720 OfficinaRibbon stays within 1280 px and open Inspector fits cleanly above ZoomStatusBar.
    view.inspector_open.set(true);
    view.changed();
    let _ = app.tick();
    let mut max_toolbar_right = 0.0_f32;
    let mut max_insp_bottom = 0.0_f32;
    let insp_left = 1280.0 - atrium_diagram::inspector::INSPECTOR_W;
    let content_bottom = 720.0 - atrium_diagram::app::STATUS_H;
    for id in collect_all_node_ids(app.tree()) {
        let r = match app.tree().get(id) {
            Some(Node::Rect { rect, .. }) | Some(Node::Text { rect, .. }) => *rect,
            _ => continue,
        };
        // Ignore full-width background rect (`w == 1280.0`).
        if r.y() < atrium_diagram::app::TOOLBAR_H && r.w() < 1200.0 {
            max_toolbar_right = max_toolbar_right.max(r.x() + r.w());
        }
        if r.x() >= insp_left && r.y() >= atrium_diagram::app::TOOLBAR_H && r.h() < 200.0 && r.y() < content_bottom {
            max_insp_bottom = max_insp_bottom.max(r.y() + r.h());
        }
    }
    assert!(
        max_toolbar_right <= 1280.0,
        "1280x720 ribbon exceeded 1280px: {max_toolbar_right}"
    );
    assert!(
        max_insp_bottom <= content_bottom + 1.0,
        "Inspector clipped past content_bottom ({content_bottom}): {max_insp_bottom}"
    );

    // 2. Perform edits and verify Doc::undo_labels() / redo_labels() + Undo History overlay.
    view.run_cmd(Cmd::InsertRect);
    view.run_cmd(Cmd::InsertTable);
    assert_eq!(view.doc.borrow().undo_labels(), &["Insert Shape", "Insert Table"]);
    assert!(view.doc.borrow().redo_labels().is_empty());

    view.run_cmd(Cmd::Undo);
    assert_eq!(view.doc.borrow().undo_labels(), &["Insert Shape"]);
    assert_eq!(view.doc.borrow().redo_labels(), &["Insert Table"]);

    // Command Palette exposes both overlays.
    {
        let mut pal = view.palette.borrow_mut();
        pal.open();
        pal.query.set(TextEdit::new("Show Undo History"));
        assert!(pal.matches().iter().any(|e| e.cmd == Cmd::ToggleHistory));
        pal.query.set(TextEdit::new("Keyboard Shortcuts"));
        assert!(pal.matches().iter().any(|e| e.cmd == Cmd::ToggleShortcuts));
        pal.close();
    }

    view.run_cmd(Cmd::ToggleHistory);
    assert!(view.history_open.get());
    let _ = app.tick();
    let hist_texts = collect_tree_texts(app.tree());
    assert!(hist_texts.iter().any(|t| t.contains("UNDO HISTORY (1 undo / 1 redo)")));
    assert!(hist_texts.iter().any(|t| t.contains("Insert Shape")));
    assert!(hist_texts.iter().any(|t| t.contains("[Redo +1] Insert Table")));

    // Escape closes Undo History overlay.
    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.history_open.get());

    // 3. `?` opens Keyboard Shortcuts overlay; `Esc` closes it cleanly.
    app.handle_event(key_down(Key::Char, "?", Modifiers::default()));
    let _ = app.tick();
    assert!(view.shortcuts_open.get());
    let sc_texts = collect_tree_texts(app.tree());
    assert!(sc_texts.iter().any(|t| t == "Keyboard Shortcuts"));
    assert!(sc_texts.iter().any(|t| t == "Ctrl+K"));
    assert!(sc_texts.iter().any(|t| t == "Command Palette"));

    app.handle_event(key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.shortcuts_open.get());
}

// ── UI Wave 2 Verification Suite (`docs/spec/officina-ui.md` §3.2, §6.1) ─────

#[test]
fn ui_wave2_default_1280x720_canvas_area_ge_75_percent_and_rulers_toggle() {
    use atrium_diagram::app::compute_canvas_viewport;
    use officina_chrome::{RIBBON_COLLAPSED_H, RIBBON_EXPANDED_H};
    use pergola::geom::Rect;

    // Pure geometry check matching `docs/spec/officina-ui.md` §3.2 table.
    let vp_fn = compute_canvas_viewport((1280.0, 720.0), RIBBON_EXPANDED_H, true, false, false, false);
    assert_eq!(vp_fn, Rect::new(164.0, 72.0, 1116.0, 620.0));
    let pct_fn = (vp_fn.w() * vp_fn.h()) / (1280.0 * 720.0) * 100.0;
    assert!(
        pct_fn >= 75.0,
        "default 1280x720 canvas area must be >= 75.0%, got {pct_fn:.2}%"
    );

    // Live DiagramApp default state at 1280x720.
    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(Doc::new("Wave2Budget.odiagram"), dirty.clone(), (1280.0, 720.0));
    let mut app = App::new_with_flag(view.clone(), dirty);
    assert!(view.dock_open.get(), "Stencil dock open by default (164 px)");
    assert!(!view.inspector_open.get(), "Inspector hidden by default");
    assert!(!view.rulers_open.get(), "Rulers OFF by default");

    let _ = app.tick();
    let vp = view.canvas.borrow().camera.viewport;
    assert_eq!(vp, Rect::new(164.0, 72.0, 1116.0, 620.0));
    let pct = (vp.w() * vp.h()) / (1280.0 * 720.0) * 100.0;
    assert!(pct >= 75.0, "live default canvas area {pct:.2}% < 75.0%");

    // Fold Ribbon via Ctrl+F1 -> 32 px top chrome, canvas grows to 1116 x 660 (79.9%).
    view.handle_key_event(&key_down(
        Key::F(1),
        "",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    let _ = app.tick();
    assert_eq!(view.ribbon_state.ribbon.height(), RIBBON_COLLAPSED_H);
    let vp_folded = view.canvas.borrow().camera.viewport;
    assert_eq!(vp_folded, Rect::new(164.0, 32.0, 1116.0, 660.0));

    // Unfold Ribbon and toggle Rulers ON -> subtracts 22 px top and left.
    view.handle_key_event(&key_down(
        Key::F(1),
        "",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    view.run_cmd(Cmd::ToggleRulers);
    let _ = app.tick();
    assert!(view.rulers_open.get());
    let vp_rulers = view.canvas.borrow().camera.viewport;
    assert_eq!(vp_rulers, Rect::new(186.0, 94.0, 1094.0, 598.0));
}

#[test]
fn ui_wave2_zero_solid_accent_fill_and_under_600_chrome_ops_at_1280x720() {
    use pergola::theme::Semantic;

    let close_color = |a: pergola::Color, b: pergola::Color| {
        (a.r - b.r).abs() < 1e-3
            && (a.g - b.g).abs() < 1e-3
            && (a.b - b.b).abs() < 1e-3
            && (a.a - b.a).abs() < 1e-3
    };

    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(Doc::new("Wave2Chrome.odiagram"), dirty.clone(), (1280.0, 720.0));
    view.canvas.borrow_mut().show_grid = false;
    view.minimap_open.set(false);
    let mut app = App::new_with_flag(view.clone(), dirty);

    for theme in [Semantic::LIGHT, Semantic::DARK] {
        app.set_theme(theme);
        view.changed();
        let _ = app.tick();

        let accent = theme.accent_fill();
        let ids = collect_all_node_ids(app.tree());
        let mut accent_fill_nodes = 0usize;
        let mut dock_vector_fills = 0usize;
        let mut visible_ops = 0usize;

        for id in &ids {
            match app.tree().get(*id) {
                Some(Node::Rect { fill, .. }) => {
                    if fill.a > 0.0 {
                        visible_ops += 1;
                    }
                    if close_color(*fill, accent) {
                        accent_fill_nodes += 1;
                    }
                }
                Some(Node::Fill(fp)) => {
                    visible_ops += 1;
                    if let fresco_protocol::FillPaint::Solid { r, g, b, a } = fp.paint {
                        let c = pergola::Color::rgba(r, g, b, a);
                        if close_color(c, accent) {
                            accent_fill_nodes += 1;
                        }
                    }
                    let in_dock = fp.points.iter().any(|&[lx, ly]| {
                        let sx = fp.transform[0] * lx + fp.transform[2] * ly + fp.transform[4];
                        sx < atrium_diagram::stencil_dock::DOCK_W
                    });
                    if in_dock {
                        dock_vector_fills += 1;
                    }
                }
                Some(Node::Text { .. }) | Some(Node::Path { .. }) | Some(Node::Glyphs { .. }) => {
                    visible_ops += 1;
                }
                _ => {}
            }
        }

        assert_eq!(
            accent_fill_nodes, 0,
            "default chrome must contain ZERO solid accent_fill nodes"
        );
        assert!(
            visible_ops < 600,
            "persistent default chrome op count must stay < 600, got {visible_ops} (total nodes: {})",
            ids.len()
        );
        assert!(
            dock_vector_fills >= 6,
            "Stencil Dock must render miniature cached Node::Fill vector previews, got {dock_vector_fills}"
        );
    }
}

#[test]
fn ui_wave2_ctrl_shift_p_opens_palette_without_print_and_preserves_zoom_shortcuts() {
    let (view, mut app) = make_app();
    assert!(!view.palette.borrow().open);

    // 1. Ctrl+Shift+P opens Command Palette and MUST NOT queue Cmd::Print.
    view.handle_key_event(&key_down(
        Key::Char,
        "p",
        Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        },
    ));
    let _ = app.tick();
    assert!(view.palette.borrow().open, "Ctrl+Shift+P must open Command Palette");
    assert!(
        !view.take_cmds().contains(&Cmd::Print),
        "Ctrl+Shift+P must NEVER trigger Cmd::Print"
    );

    // Close with Escape, then verify plain Ctrl+P (no shift) DOES queue Cmd::Print.
    view.handle_key_event(&key_down(Key::Escape, "", Modifiers::default()));
    let _ = app.tick();
    assert!(!view.palette.borrow().open);

    view.handle_key_event(&key_down(
        Key::Char,
        "p",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    assert!(!view.palette.borrow().open, "Ctrl+P must not open Command Palette");
    assert!(
        view.take_cmds().contains(&Cmd::Print),
        "Ctrl+P without Shift must queue Cmd::Print"
    );

    // 2. Ctrl+K alias still opens Command Palette in Diagram.
    view.handle_key_event(&key_down(
        Key::Char,
        "k",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    assert!(view.palette.borrow().open, "Ctrl+K alias must still open Command Palette");
    view.handle_key_event(&key_down(Key::Escape, "", Modifiers::default()));

    // 3. Ctrl+1 resets zoom to 100%, Ctrl+0 fits page cleanly.
    view.set_zoom(2.0);
    view.handle_key_event(&key_down(
        Key::Char,
        "1",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    assert!((view.canvas.borrow().camera.zoom - 1.0).abs() < 1e-6, "Ctrl+1 must reset zoom to 100%");

    view.handle_key_event(&key_down(
        Key::Char,
        "0",
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    ));
    let fit_zoom = view.canvas.borrow().camera.zoom;
    assert!(
        (fit_zoom - 1.0).abs() > 1e-3 && fit_zoom > 0.2 && fit_zoom < 2.0,
        "Ctrl+0 must fit page cleanly, got zoom={fit_zoom}"
    );

    // 4. Ctrl+Alt+I toggles right Inspector.
    assert!(!view.inspector_open.get());
    view.handle_key_event(&key_down(
        Key::Char,
        "i",
        Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        },
    ));
    assert!(view.inspector_open.get(), "Ctrl+Alt+I must open Inspector");
    view.handle_key_event(&key_down(
        Key::Char,
        "i",
        Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        },
    ));
    assert!(!view.inspector_open.get(), "Ctrl+Alt+I again must close Inspector");
}

#[test]
fn ui_wave2_ribbon_tabs_visual_inspector_and_layers_phosphor_icons() {
    use atrium_diagram::stencil_dock::DockTab;
    let (view, mut app) = make_app();

    // 1. Cycle all 5 Ribbon tabs (Draw, Insert, Arrange, Canvas, Review) cleanly.
    for tab_idx in 0..5 {
        view.ribbon_state.ribbon.select_tab(tab_idx);
        view.changed();
        let _ = app.tick();
        let texts = collect_text_nodes(app.tree());
        assert!(texts.iter().any(|t| t == "Draw"));
        if tab_idx == 3 {
            // Canvas tab renders inline ThemePaletteCard chips.
            assert!(texts.iter().any(|t| t == "Atrium Classic"));
            assert!(texts.iter().any(|t| t == "Nordic Slate"));
        }
    }

    // 2. Switch Dock to Layers tab and add a layer: verify Phosphor icons replace V/L/P/A/C text.
    view.run_dock_action(DockAction::SwitchTab(DockTab::Layers));
    view.run_dock_action(DockAction::AddLayer);
    let _ = app.tick();
    let layer_texts = collect_text_nodes(app.tree());
    assert!(
        layer_texts.iter().any(|t| t == &pergola::widgets::phosphor::EYE.to_string()),
        "Layers tab must use Phosphor EYE icon"
    );
    assert!(
        !layer_texts.iter().any(|t| t == "V" || t == "L" || t == "P" || t == "A" || t == "C"),
        "Layers tab must not render legacy V/L/P/A/C text buttons"
    );

    // 3. Select a shape, open visual tabbed Inspector, verify Style / Arrange / Data tabs.
    view.run_cmd(Cmd::InsertRect);
    view.inspector_open.set(true);
    view.inspector_state.borrow().shell.select_tab(0); // Style
    view.changed();
    let _ = app.tick();
    let style_texts = collect_text_nodes(app.tree());
    assert!(style_texts.iter().any(|t| t == "Opacity"));
    assert!(style_texts.iter().any(|t| t == "Start Arrow"));
    assert!(style_texts.iter().any(|t| t == "End Arrow"));
    assert!(
        !style_texts.iter().any(|t| t == "Wht" || t == "Blu" || t.starts_with("BegArrow:")),
        "Inspector Style tab must replace text color swatches and numeric BegArrow cyclers"
    );

    view.inspector_state.borrow().shell.select_tab(1); // Arrange
    view.changed();
    let _ = app.tick();
    let arr_texts = collect_text_nodes(app.tree());
    assert!(arr_texts.iter().any(|t| t == "GEOMETRY"));
    assert!(arr_texts.iter().any(|t| t == "Rot"));

    view.inspector_state.borrow().shell.select_tab(2); // Data
    view.changed();
    let _ = app.tick();
    let data_texts = collect_text_nodes(app.tree());
    assert!(data_texts.iter().any(|t| t == "DATA GRAPHICS"));
    assert!(data_texts.iter().any(|t| t == "SHAPESHEET CELLS"));
}

#[test]
fn ui_wave2_tier2_zero_overlap_and_dirty_flag_wiring() {
    use officina_chrome::{RIBBON_EXPANDED_H, RIBBON_TIER1_H};
    use pergola::geom::Rect;
    use pergola::widgets::MenuState;
    use std::sync::atomic::Ordering;

    let dirty = Arc::new(AtomicBool::new(true));
    let view = DiagramApp::new(Doc::new("OverlapAndDirty.odiagram"), dirty.clone(), (1280.0, 720.0));
    let mut app = App::new_with_flag(view.clone(), dirty.clone());

    // 1. Verify zero horizontal overlap between Tier-2 controls/dividers across all 5 tabs at 1280x720.
    for tab_idx in 0..5 {
        view.ribbon_state.ribbon.select_tab(tab_idx);
        view.changed();
        let _ = app.tick();

        let mut dividers: Vec<Rect> = Vec::new();
        let mut control_boxes: Vec<Rect> = Vec::new();
        for id in collect_all_node_ids(app.tree()) {
            let Some(Node::Rect { rect, fill, .. }) = app.tree().get(id) else {
                continue;
            };
            // Strictly inside Tier 2 (y in 34..71), ignore full-width background & bottom hairline.
            if rect.y() < RIBBON_TIER1_H + 1.0 || rect.y() >= RIBBON_EXPANDED_H - 1.5 {
                continue;
            }
            if rect.w() > 1000.0 || fill.a == 0.0 {
                continue;
            }
            assert!(
                rect.x() + rect.w() <= 1280.5,
                "Tab {tab_idx}: Tier-2 rect overflows 1280px: {rect:?}"
            );
            // Ribbon group dividers sit at top level (not inside a Stepper/SplitButton).
            let is_top_level = app.tree().parent_of(id).is_none();
            if is_top_level && rect.w() <= 1.5 && rect.h() >= 14.0 && rect.h() <= 24.0 {
                dividers.push(*rect);
            } else if rect.h() >= 24.0 && rect.h() <= 30.0 && rect.w() >= 20.0 {
                control_boxes.push(*rect);
            }
        }
        assert!(
            !dividers.is_empty(),
            "Tab {tab_idx}: expected at least one Tier-2 group divider"
        );

        for div in &dividers {
            for ctrl in &control_boxes {
                let horiz_overlap = ctrl.x() < div.x() + div.w() - 0.5 && ctrl.x() + ctrl.w() > div.x() + 0.5;
                assert!(
                    !horiz_overlap,
                    "Tab {tab_idx}: Tier-2 control {ctrl:?} overlaps vertical divider {div:?}"
                );
            }
        }
    }

    // 2. Verify all chrome Mutables are wired to `dirty` (never silently dropped on live VM).
    dirty.store(false, Ordering::SeqCst);
    view.ribbon_state.ribbon.select_tab(2);
    assert!(dirty.load(Ordering::SeqCst), "ribbon tab switch must set dirty");

    dirty.store(false, Ordering::SeqCst);
    view.ribbon_state.ribbon.toggle_collapsed();
    assert!(dirty.load(Ordering::SeqCst), "ribbon fold must set dirty");

    dirty.store(false, Ordering::SeqCst);
    view.ribbon_state.builders_open.set(MenuState::opened(None));
    assert!(dirty.load(Ordering::SeqCst), "ribbon popover open must set dirty");

    dirty.store(false, Ordering::SeqCst);
    view.dock_ui.pack_menu.set(MenuState::opened(None));
    assert!(dirty.load(Ordering::SeqCst), "dock pack menu open must set dirty");

    dirty.store(false, Ordering::SeqCst);
    view.zoom_state.zoom.set(1.5);
    assert!(dirty.load(Ordering::SeqCst), "zoom slider update must set dirty");

    dirty.store(false, Ordering::SeqCst);
    view.inspector_state.borrow().shell.select_tab(1);
    assert!(dirty.load(Ordering::SeqCst), "inspector tab switch must set dirty");

    dirty.store(false, Ordering::SeqCst);
    view.palette.borrow_mut().open();
    assert!(dirty.load(Ordering::SeqCst), "palette open must set dirty");

    dirty.store(false, Ordering::SeqCst);
    view.palette.borrow().query.set(TextEdit::new("layout"));
    assert!(dirty.load(Ordering::SeqCst), "palette typing must set dirty");
}


