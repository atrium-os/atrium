//! The scene stream, end to end without a network (fenestra.md §5, R1): a
//! host frontend driven by random client ops, a `Writer` per window, and
//! viewers whose `Reader`s apply the stream to frontends of their own. After
//! every frame each viewer that has caught up must pack the window to the
//! same bytes as the host: same ops, textures, texels and header.
//! Acknowledgements are dropped at random, and stream bytes arrive in random
//! pieces.

mod common;
use common::*;

use fresco_protocol::*;
use fresco_render_core::pack::SceneState;
use fresco_render_core::stream::{Ack, Reader, Writer};
use fresco_scene_server::command::envelope_frontend::EnvelopeFrontend;

struct Viewer {
    fe: EnvelopeFrontend,
    scene: SceneState,
    reader: Reader,
    /// The ack the host has (the latest that was not dropped).
    host_has: Option<(u64, u64)>,
    caught_up: u32,
    bytes: usize,
}

fn viewer() -> Viewer {
    let mut fe = frontend();
    let win = window(&mut fe);
    Viewer { fe, scene: SceneState::default(), reader: Reader::new(win, CLIENT), host_has: None, caught_up: 0, bytes: 0 }
}

fn run(seed: u64, frames: u32, drop_acks: f64) -> (u32, usize) {
    let mut r = Rng(seed | 1);
    let mut host = frontend();
    let mut scene = SceneState::default();
    let win = window(&mut host);
    let mut writer = Writer::new(seed);
    let mut viewers: Vec<Viewer> = (0..2).map(|_| viewer()).collect();
    let mut now_ns = 1_000_000_000u64;
    let mut compared = 0;
    for frame in 0..frames {
        let b = encode(&SceneFrameBeginPayload::default()).unwrap();
        host.dispatch(&msg(control::OP_SCENE_FRAME_BEGIN, win, b), CLIENT).unwrap();
        for _ in 0..1 + r.below(6) {
            for (op, payload) in random_op(&mut r, &host, win) {
                if op == 0xFFFF {
                    host.ingest_blob(&payload);
                    continue;
                }
                // Refusals are part of the run: the host's state is what
                // its validator kept.
                let _ = host.dispatch(&msg(op, win, payload), CLIENT);
            }
        }
        let b = encode(&SceneFrameEndPayload::default()).unwrap();
        host.dispatch(&msg(control::OP_SCENE_FRAME_END, win, b), CLIENT).unwrap();
        now_ns += 16_000_000;
        host.tick_animations(now_ns);
        let (u, c) = host.take_pending_uploads();
        scene.apply(u, c);
        let st = host.window_state(win as u32).unwrap();
        writer.update(st, &scene, (W, H));
        let want = packed(&host, &scene, win);

        for (vi, v) in viewers.iter_mut().enumerate() {
            // The second viewer sometimes misses a frame's send entirely
            // (it is behind; the next diff covers it).
            if vi == 1 && r.chance(0.2) {
                continue;
            }
            let mut out = Vec::new();
            let stats = writer.diff(st, &scene, v.host_has, &mut out);
            v.bytes += out.len();
            let mut ack = Ack::None;
            let mut at = 0;
            while at < out.len() {
                let n = (1 + r.below(out.len() as u64 / 2 + 1) as usize).min(out.len() - at);
                match v.reader.feed(&mut v.fe, &mut v.scene, &out[at..at + n]).unwrap_or_else(|e| panic!("seed {seed} frame {frame} viewer {vi}: {e}")) {
                    Ack::None => {}
                    a => ack = a,
                }
                at += n;
            }
            match ack {
                Ack::Holds(e, ver) => {
                    assert_eq!((e, ver), (writer.epoch(), writer.version()));
                    if !r.chance(drop_acks) {
                        v.host_has = Some((e, ver));
                    }
                }
                Ack::Whole => panic!("seed {seed} frame {frame} viewer {vi}: refused ({stats:?})"),
                Ack::None => assert!(out.is_empty(), "a frame sent but not applied"),
            }
            if v.reader.held() == Some((writer.epoch(), writer.version())) {
                let got = packed(&v.fe, &v.scene, v.reader.window());
                assert_eq!(got.is_some(), want.is_some(), "seed {seed} frame {frame} viewer {vi}: window drawn on one side only");
                if got != want {
                    panic!("seed {seed} frame {frame} viewer {vi}: packed frames differ ({stats:?})");
                }
                v.caught_up += 1;
                compared += 1;
            }
        }
    }
    let bytes = viewers.iter().map(|v| v.bytes).sum();
    (compared, bytes)
}

#[test]
fn viewers_pack_what_the_host_packs() {
    // FENESTRA_STREAM_SEEDS runs more (the gate script runs 1000).
    let seeds: u64 = std::env::var("FENESTRA_STREAM_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
    let mut compared = 0;
    for seed in 1..=seeds {
        compared += run(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 150, 0.3).0;
    }
    assert!(compared > seeds as u32 * 150, "too few frames compared: {compared}");
}

#[test]
fn dropped_acks_cost_bytes_not_correctness() {
    // Every ack lost: each frame is a whole state, and still equal.
    let (compared, all_lost) = run(7, 60, 1.0);
    assert!(compared >= 60);
    let (_, none_lost) = run(7, 60, 0.0);
    assert!(none_lost < all_lost, "differences should be smaller than whole states ({none_lost} vs {all_lost})");
}

/// An idle window sends nothing: no frame, no bytes.
#[test]
fn idle_window_sends_nothing() {
    let mut host = frontend();
    let mut scene = SceneState::default();
    let win = window(&mut host);
    let p = RectParams { x: 1.0, y: 1.0, w: 10.0, h: 10.0, r: 1.0, g: 0.0, b: 0.0, a: 1.0, radius: 0.0 };
    let (op, b) = set(5, scene_ops::ATRIUM_CORE_RECT, encode(&p).unwrap());
    host.dispatch(&msg(op, win, b), CLIENT).unwrap();
    let mut w = Writer::new(1);
    let st = host.window_state(win as u32).unwrap();
    assert!(w.update(st, &scene, (W, H)));
    let mut v = viewer();
    let mut out = Vec::new();
    w.diff(st, &scene, None, &mut out);
    let ack = v.reader.feed(&mut v.fe, &mut v.scene, &out).unwrap();
    assert_eq!(ack, Ack::Holds(1, 1));
    let (u, c) = host.take_pending_uploads();
    scene.apply(u, c);
    let st = host.window_state(win as u32).unwrap();
    assert!(!w.update(st, &scene, (W, H)), "nothing changed");
    let mut out = Vec::new();
    let stats = w.diff(st, &scene, Some((1, 1)), &mut out);
    assert!(out.is_empty() && stats.bytes == 0);
}

/// Replacing a placed drawable with a mesh unplaces the id on both sides.
#[test]
fn placed_leaf_replaced_with_mesh_resource_replays() {
    let mut host = frontend();
    let scene = SceneState::default();
    let win = window(&mut host);
    let mut writer = Writer::new(1);
    let mut v = viewer();
    let rect = RectParams { x: 1., y: 1., w: 2., h: 2., r: 1., g: 0., b: 0., a: 1., radius: 0. };
    for (op, bytes) in [set(5, scene_ops::ATRIUM_CORE_RECT, encode(&rect).unwrap()),
        set(5, scene_ops::ATRIUM_CORE_PLACE, encode(&PlaceParams { parent: None, order: 1 }).unwrap())] {
        host.dispatch(&msg(op, win, bytes), CLIENT).unwrap();
    }
    let state = host.window_state(u32::from(win)).unwrap();
    assert!(writer.update(state, &scene, (W, H)));
    let mut bytes = Vec::new();
    writer.diff(state, &scene, None, &mut bytes);
    assert_eq!(bytes[..4], 33_u32.to_le_bytes()); // Unextended BEGIN counts the tag.
    assert_eq!(v.reader.feed(&mut v.fe, &mut v.scene, &bytes).unwrap(), Ack::Holds(1, 1));

    let mesh = mesh::MeshParams { positions: vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]], triangles: vec![[0, 1, 2]] };
    let (op, b) = set(5, scene_ops::ATRIUM_CORE_MESH, encode(&mesh).unwrap());
    host.dispatch(&msg(op, win, b), CLIENT).unwrap();
    let state = host.window_state(u32::from(win)).unwrap();
    assert!(writer.update(state, &scene, (W, H)));

    // A non-capable (2D-only) peer does not receive mesh frames and cleanly clears the old 2D rect.
    let mut non_cap = viewer();
    non_cap.reader.set_supported_features(0);
    assert_eq!(non_cap.reader.feed(&mut non_cap.fe, &mut non_cap.scene, &bytes), Ok(Ack::Holds(1, 1)));
    let mut first_2d = Vec::new();
    writer.diff_for(state, &scene, non_cap.reader.held(), 0, &mut first_2d);
    assert_eq!(first_2d[..4], 33_u32.to_le_bytes());
    assert_eq!(non_cap.reader.feed(&mut non_cap.fe, &mut non_cap.scene, &first_2d), Ok(Ack::Holds(1, 2)));
    let non_cap_state = non_cap.fe.window_state(u32::from(non_cap.reader.window())).unwrap();
    assert!(!non_cap_state.rect_nodes.contains_key(&5));
    assert!(!non_cap_state.mesh_nodes.contains_key(&5));

    // A capable peer receives the extended BEGIN and mesh op.
    bytes.clear();
    writer.diff_for(state, &scene, v.reader.held(), fresco_render_core::stream::FEATURE_MESH_VIEW, &mut bytes);
    assert_eq!(bytes[..4], 37_u32.to_le_bytes()); // Mesh scenes require the feature word.
    assert_eq!(v.reader.feed(&mut v.fe, &mut v.scene, &bytes).unwrap(), Ack::Holds(1, 2));
    let state = v.fe.window_state(u32::from(v.reader.window())).unwrap();
    assert!(state.mesh_nodes.contains_key(&5));
    assert!(!state.placements.contains_key(&5));

    // A non-capable reader fed a mesh frame refuses it before applying ops.
    let mut legacy = viewer();
    legacy.reader.set_supported_features(0);
    assert!(legacy.reader.feed(&mut legacy.fe, &mut legacy.scene, &bytes).is_err());

    bytes[37] = 0xff; // An unsupported feature is refused before applying ops.
    let mut other = viewer();
    assert!(other.reader.feed(&mut other.fe, &mut other.scene, &bytes).is_err());
}

/// Ten changes to one node while a viewer is behind travel as one record.
#[test]
fn skipped_states_are_not_queued() {
    let mut host = frontend();
    let scene = SceneState::default();
    let win = window(&mut host);
    let mut w = Writer::new(1);
    let rect = |x: f32| RectParams { x, y: 1.0, w: 10.0, h: 10.0, r: 1.0, g: 0.0, b: 0.0, a: 1.0, radius: 0.0 };
    let (op, b) = set(5, scene_ops::ATRIUM_CORE_RECT, encode(&rect(0.0)).unwrap());
    host.dispatch(&msg(op, win, b), CLIENT).unwrap();
    w.update(host.window_state(win as u32).unwrap(), &scene, (W, H));
    let acked = Some((1, w.version()));
    for i in 1..=10 {
        let (op, b) = set(5, scene_ops::ATRIUM_CORE_RECT, encode(&rect(i as f32)).unwrap());
        host.dispatch(&msg(op, win, b), CLIENT).unwrap();
        w.update(host.window_state(win as u32).unwrap(), &scene, (W, H));
    }
    let mut out = Vec::new();
    let stats = w.diff(host.window_state(win as u32).unwrap(), &scene, acked, &mut out);
    assert!(!stats.whole);
    assert_eq!(stats.nodes, 1);
}

/// A recorded session (the format frescod writes with `fenestra-record`)
/// reads back as it was written and replays equal, with several windows.
#[test]
fn recorded_sessions_replay_equal() {
    use fresco_render_core::record::{self, Event, Recorder};
    let mut r = Rng(99);
    let mut host = frontend();
    let mut buf = Vec::new();
    let mut rec = Recorder::new(&mut buf).unwrap();
    let mut events = Vec::new();
    let mut put = |rec: &mut Recorder<&mut Vec<u8>>, e: Event| {
        match &e {
            Event::Msg { client, msg } => rec.msg(*client, msg).unwrap(),
            Event::Blob(b) => rec.blob(b).unwrap(),
            Event::Tick(t) => rec.tick(*t).unwrap(),
            Event::Draw => rec.draw().unwrap(),
        }
        events.push(e);
    };
    // Two clients, three windows.
    let p = WindowCreatePayload { width: W, height: H, title: "t".into(), hints: Default::default(), parent_window_id: 0 };
    let mut wins = Vec::new();
    for client in [1u8, 2, 1] {
        let m = msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap());
        let out = host.dispatch(&m, client).unwrap();
        wins.push((client, decode::<WindowCreateReply>(&out[0].payload).unwrap().window_id as u16));
        put(&mut rec, Event::Msg { client, msg: m });
    }
    let mut now = 1_000_000_000u64;
    for _ in 0..120 {
        let (client, win) = wins[r.below(3) as usize];
        for (op, payload) in random_op(&mut r, &host, win) {
            if op == 0xFFFF {
                host.ingest_blob(&payload);
                put(&mut rec, Event::Blob(payload));
                continue;
            }
            let m = msg(op, win, payload);
            let _ = host.dispatch(&m, client);
            put(&mut rec, Event::Msg { client, msg: m });
        }
        now += 16_000_000;
        host.tick_animations(now);
        put(&mut rec, Event::Tick(now));
        let _ = host.take_pending_uploads();
        put(&mut rec, Event::Draw);
    }
    rec.flush().unwrap();
    drop(rec);
    let back = record::read(&buf[..]).unwrap();
    assert_eq!(back.len(), events.len());
    let rep = record::replay(&back, 2, 0.3, 5);
    assert!(rep.passed(), "{rep:?}");
    assert_eq!(rep.windows, 3);
    assert!(rep.compared > 200, "{rep:?}");
    // A torn last record is dropped, not an error.
    let torn = record::read(&buf[..buf.len() - 3]).unwrap();
    assert_eq!(torn.len(), events.len() - 1);
}

#[test]
fn non_capable_peer_stays_2d_and_smuggled_or_malformed_mesh_ops_are_refused() {
    use fresco_render_core::stream::{tag, StreamError, FEATURE_MESH_VIEW};
    let mut host = frontend();
    let scene = SceneState::default();
    let win = window(&mut host);
    let mut writer = Writer::new(7);

    // Window has both a 2D rect and a 3D mesh + view.
    let rect = RectParams { x: 2., y: 2., w: 12., h: 10., r: 0., g: 0., b: 1., a: 1., radius: 0. };
    let mesh = mesh::MeshParams {
        positions: vec![[-1., -1., 1.], [1., -1., 1.], [0., 1., 1.]],
        triangles: vec![[0, 1, 2]],
    };
    let view = |x: f32| mesh::MeshViewParams {
        mesh: 2,
        clip_from_mesh: [[1., 0., 0., x], [0., 1., 0., 0.], [0., 0., 1., 0.], [0., 0., 0., 1.]],
        viewport: [0., 0., W as f32, H as f32],
        color: [1., 0., 0., 1.],
    };
    for (op, b) in [
        set(1, scene_ops::ATRIUM_CORE_RECT, encode(&rect).unwrap()),
        set(2, scene_ops::ATRIUM_CORE_MESH, encode(&mesh).unwrap()),
        set(3, scene_ops::ATRIUM_CORE_MESH_VIEW, encode(&view(0.0)).unwrap()),
    ] {
        host.dispatch(&msg(op, win, b), CLIENT).unwrap();
    }
    let st = host.window_state(u32::from(win)).unwrap();
    assert!(writer.update(st, &scene, (W, H)));

    // 2D-only peer: gets only the 2D rect with 32-byte BEGIN.
    let mut v2d = viewer();
    v2d.reader.set_supported_features(0);
    let mut out2d = Vec::new();
    let stats2d = writer.diff_for(st, &scene, None, 0, &mut out2d);
    assert_eq!(out2d[..4], 33_u32.to_le_bytes());
    assert_eq!(stats2d.nodes, 1);
    assert_eq!(v2d.reader.feed(&mut v2d.fe, &mut v2d.scene, &out2d), Ok(Ack::Holds(7, 1)));
    let st2d = v2d.fe.window_state(u32::from(v2d.reader.window())).unwrap();
    assert!(st2d.rect_nodes.contains_key(&1));
    assert!(st2d.mesh_nodes.is_empty() && st2d.mesh_views.is_empty());

    // Capable peer: gets both 2D and 3D with FEATURE_MESH_VIEW.
    let mut v3d = viewer();
    let mut out3d = Vec::new();
    let stats3d = writer.diff_for(st, &scene, None, FEATURE_MESH_VIEW, &mut out3d);
    assert_eq!(out3d[..4], 37_u32.to_le_bytes());
    assert_eq!(stats3d.nodes, 3);
    assert_eq!(v3d.reader.feed(&mut v3d.fe, &mut v3d.scene, &out3d), Ok(Ack::Holds(7, 1)));
    assert_eq!(packed(&v3d.fe, &v3d.scene, v3d.reader.window()), packed(&host, &scene, win));

    // Camera-only move: capable peer gets update; 2D-only peer gets 0 bytes.
    let (op, b) = set(3, scene_ops::ATRIUM_CORE_MESH_VIEW, encode(&view(0.25)).unwrap());
    host.dispatch(&msg(op, win, b), CLIENT).unwrap();
    let st = host.window_state(u32::from(win)).unwrap();
    assert!(writer.update(st, &scene, (W, H)));

    let mut upd2d = Vec::new();
    let s2 = writer.diff_for(st, &scene, Some((7, 1)), 0, &mut upd2d);
    assert!(upd2d.is_empty() && s2.bytes == 0);

    let mut upd3d = Vec::new();
    let s3 = writer.diff_for(st, &scene, Some((7, 1)), FEATURE_MESH_VIEW, &mut upd3d);
    assert!(!upd3d.is_empty() && s3.nodes == 1);
    assert_eq!(v3d.reader.feed(&mut v3d.fe, &mut v3d.scene, &upd3d), Ok(Ack::Holds(7, 2)));
    assert_eq!(packed(&v3d.fe, &v3d.scene, v3d.reader.window()), packed(&host, &scene, win));

    // Smuggled mesh op inside a 2D BEGIN (32 bytes, features = 0) must be refused.
    let mut smuggled = Vec::new();
    let mut begin2d = [0u8; 32];
    begin2d[0..8].copy_from_slice(&9u64.to_le_bytes());
    begin2d[16..24].copy_from_slice(&1u64.to_le_bytes());
    begin2d[24..28].copy_from_slice(&W.to_le_bytes());
    begin2d[28..32].copy_from_slice(&H.to_le_bytes());
    smuggled.extend_from_slice(&33u32.to_le_bytes());
    smuggled.push(tag::BEGIN);
    smuggled.extend_from_slice(&begin2d);
    let (_, mesh_payload) = set(1, scene_ops::ATRIUM_CORE_MESH, encode(&mesh).unwrap());
    let mut op_body = control::OP_SCENE_NODE_SET.to_le_bytes().to_vec();
    op_body.extend_from_slice(&mesh_payload);
    smuggled.extend_from_slice(&((1 + op_body.len()) as u32).to_le_bytes());
    smuggled.push(tag::OP);
    smuggled.extend_from_slice(&op_body);
    let mut cap = viewer();
    assert_eq!(
        cap.reader.feed(&mut cap.fe, &mut cap.scene, &smuggled),
        Err(StreamError::Framing("mesh op without negotiated mesh feature"))
    );

    // Oversized mesh payload inside a mesh-featured stream must be refused as TooBig before allocation.
    let mut too_big = Vec::new();
    too_big.extend_from_slice(&37u32.to_le_bytes());
    too_big.push(tag::BEGIN);
    too_big.extend_from_slice(&begin2d);
    too_big.extend_from_slice(&FEATURE_MESH_VIEW.to_le_bytes());
    let (_, huge_payload) = set(1, scene_ops::ATRIUM_CORE_MESH, vec![0u8; mesh::MAX_MESH_WIRE + 1]);
    let mut op_body = control::OP_SCENE_NODE_SET.to_le_bytes().to_vec();
    op_body.extend_from_slice(&huge_payload);
    too_big.extend_from_slice(&((1 + op_body.len()) as u32).to_le_bytes());
    too_big.push(tag::OP);
    too_big.extend_from_slice(&op_body);
    let mut cap2 = viewer();
    assert_eq!(cap2.reader.feed(&mut cap2.fe, &mut cap2.scene, &too_big), Err(StreamError::TooBig));
}
