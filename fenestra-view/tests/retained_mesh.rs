//! Real Fenestra session, authenticated QUIC loopback, CPU viewer raster.
use std::{
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant},
};

use aqueduct::{Message, MessageKind};
use fenestra_session::{HostScene, Source, ViewerStats};
use fenestra_view::Views;
use fenestra_wire::{scene::Input, Host, SessionKey, Viewer, WireError};
use fresco_protocol::{
    control, encode,
    mesh::{MeshParams, MeshViewParams},
    scene_ops, SceneNodeSetPayload,
};
use fresco_render_core::{record, stream::Writer};

const WIDTH: u32 = 192;
const HEIGHT: u32 = 128;
const MESH: u32 = 1;
const CAMERA: u32 = 2;

fn geometry() -> MeshParams {
    let mut positions = Vec::new();
    let mut triangles = Vec::new();
    for j in 0..=8_u8 {
        for i in 0..=8_u8 {
            let u = f32::from(i) / 8.0;
            let z = 2.0 + 2.0 * u;
            positions.push([-1.0 + 3.0 * u, (f32::from(j) / 8.0 - 0.5) * z * 0.5, z]);
            if i < 8 && j < 8 && (i < 4 || j < 4) {
                let n = 9 * j + i;
                triangles.extend([[n, n + 1, n + 10], [n, n + 9, n + 10]]);
            }
        }
    }
    MeshParams {
        positions,
        triangles,
    }
}

fn camera(x: f32) -> MeshViewParams {
    MeshViewParams {
        mesh: MESH,
        clip_from_mesh: [
            [1., 0., 0., -x],
            [0., 1., 0., 0.],
            [0., 0., 0.5, 0.],
            [0., 0., 1., 0.],
        ],
        viewport: [0., 0., WIDTH as f32, HEIGHT as f32],
        color: [1., 0., 0., 1.],
    }
}

fn set(host: &mut HostScene, win: u16, id: u32, op: u32, params: Vec<u8>) {
    let payload = encode(&SceneNodeSetPayload {
        node_id: id,
        op_id: op,
        params,
    })
    .unwrap();
    let req = Message {
        opcode_class: fresco_protocol::CLASS_DISPLAY,
        op: control::OP_SCENE_NODE_SET,
        flags: win,
        kind: MessageKind::Request,
        payload,
    };
    assert!(host
        .fe
        .dispatch(&req, record::VIEW_CLIENT)
        .unwrap()
        .is_empty());
}

// A window whose application moves its camera on receipt of a remote key press.
struct MeshApp {
    host: Mutex<HostScene>,
    window: u16,
    wake: tokio::sync::watch::Sender<u64>,
    published: Mutex<Option<Instant>>,
}

impl Source for MeshApp {
    fn features(&self) -> u32 {
        fresco_render_core::stream::FEATURE_MESH_VIEW
    }

    fn windows(&self) -> Result<Vec<u32>, WireError> {
        self.host.windows()
    }

    async fn diff(
        &self,
        win: u32,
        base: Option<(u64, u64)>,
        features: u32,
    ) -> Result<Option<(Vec<u8>, (u64, u64))>, WireError> {
        self.host.diff(win, base, features).await
    }

    fn input(&self, event: Input) {
        let mut host = self.host.lock().unwrap();
        let x = match event {
            Input::Key {
                usage: 0x4f,
                pressed: true,
                modifiers: 0,
            } => 0.5,
            Input::Key {
                usage: 0x50,
                pressed: true,
                modifiers: 0,
            } => 0.0,
            other => panic!("unexpected camera input {other:?}"),
        };
        set(
            &mut host,
            self.window,
            CAMERA,
            scene_ops::ATRIUM_CORE_MESH_VIEW,
            encode(&camera(x)).unwrap(),
        );
        assert!(host.draw());
        *self.published.lock().unwrap() = Some(Instant::now());
        self.wake.send(host.generation).unwrap();
    }
}

fn report(name: &str, mut samples: Vec<Duration>) {
    samples.sort();
    println!(
        "{name}_us n=30 median={:.1} p95={:.1}",
        (samples[14] + samples[15]).as_secs_f64() * 500_000.,
        samples[28].as_secs_f64() * 1e6
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retains_mesh_and_moves_camera_over_quic() {
    tokio::time::timeout(Duration::from_secs(20), run())
        .await
        .expect("bounded loopback gate");
}

async fn run() {
    let host_key = SessionKey::generate().unwrap();
    let viewer_key = SessionKey::generate().unwrap();
    let secret = fenestra_wire::mint::fresh_secret().unwrap();
    let host = Host::bind(
        "127.0.0.1:0".parse().unwrap(),
        &host_key,
        viewer_key.public(),
        secret.clone(),
    )
    .unwrap();
    let viewer = Viewer::new(&viewer_key, host_key.public()).unwrap();
    let addr = host.local_addr().unwrap();
    let (accepted, connected) = tokio::join!(host.accept(), viewer.connect(addr, &secret));
    let (fe, win) = record::viewer_window(WIDTH, HEIGHT);
    let views = Arc::new(Views::default());
    let stats = Arc::new(ViewerStats::default());
    let (wake, rx) = tokio::sync::watch::channel(0);
    let source = Arc::new(MeshApp {
        host: Mutex::new(HostScene::new(fe, 123)),
        window: win,
        wake,
        published: Mutex::new(None),
    });
    let service = tokio::spawn(fenestra_session::serve(
        accepted.unwrap().unwrap(),
        source.clone(),
        rx,
        stats.clone(),
    ));
    let (input, inputs) = tokio::sync::mpsc::channel(1);
    let client = tokio::spawn(fenestra_view::run(
        connected.unwrap(),
        views.clone(),
        Arc::new(tokio::sync::Mutex::new(inputs)),
    ));
    let mut writer = Writer::new(123);
    let mut held = None;
    let mut previous_bytes = 0;
    let mut input_times = Vec::new();
    let mut publish_times = Vec::new();
    let mut update_sizes = Vec::new();
    for frame in 0..31_u64 {
        let moved = frame % 2 == 1;
        let generation = frame + 1;
        let enqueue = Instant::now();
        if frame == 0 {
            let mut local = source.host.lock().unwrap();
            set(
                &mut local,
                win,
                MESH,
                scene_ops::ATRIUM_CORE_MESH,
                encode(&geometry()).unwrap(),
            );
            set(
                &mut local,
                win,
                CAMERA,
                scene_ops::ATRIUM_CORE_MESH_VIEW,
                encode(&camera(0.0)).unwrap(),
            );
            assert!(local.draw());
            source.wake.send(local.generation).unwrap();
        } else {
            input
                .try_send(Input::Key {
                    usage: if moved { 0x4f } else { 0x50 },
                    pressed: true,
                    modifiers: 0,
                })
                .unwrap();
        }
        while views.frames.load(Ordering::Acquire) < generation {
            tokio::task::yield_now().await;
        }
        let v = views
            .windows
            .lock()
            .unwrap()
            .get(&u32::from(win))
            .unwrap()
            .clone();
        let (_, _, pixels, sha) = v.lock().unwrap().raster_cached().unwrap();
        let complete = Instant::now();
        if frame != 0 {
            let published = source.published.lock().unwrap().unwrap();
            assert!(published >= enqueue);
            input_times.push(complete - enqueue);
            publish_times.push(complete - published);
        }
        let expected_bytes = {
            let local = source.host.lock().unwrap();
            assert_eq!(local.generation, generation);
            let state = local.fe.window_state(u32::from(win)).unwrap();
            assert!(writer.update(state, &local.scene, (WIDTH, HEIGHT)));
            let diff = writer.diff_for(
                state,
                &local.scene,
                held,
                fresco_render_core::stream::FEATURE_MESH_VIEW,
                &mut Vec::new(),
            );
            assert_eq!(diff.whole, frame == 0);
            assert_eq!(diff.nodes, if frame == 0 { 2 } else { 1 });
            assert_eq!(diff.blobs + diff.regions, 0);
            held = Some((writer.epoch(), writer.version()));
            diff.bytes as u64
        };
        let current = views.bytes.load(Ordering::Acquire);
        assert_eq!(current - previous_bytes, expected_bytes);
        previous_bytes = current;
        assert_eq!(
            pixels,
            source
                .host
                .lock()
                .unwrap()
                .raster(u32::from(win))
                .unwrap()
                .2
        );
        // With w=z, this notched plate spans scanlines 48–79. Its left
        // edge is at z=2, its notch at z=3 and its right edge at z=4.
        // Moving the camera by 0.5 shifts them by 24, 16 and 12 pixels.
        let (left, notch, right) = if moved { (24, 96, 132) } else { (48, 112, 144) };
        for (i, &pixel) in pixels.iter().enumerate() {
            let px = i % WIDTH as usize;
            let py = i / WIDTH as usize;
            let edge = if py < 64 { notch } else { right };
            let expected = if (left..edge).contains(&px) && (48..80).contains(&py) {
                0xffff_0000
            } else {
                0x0000_0000
            };
            assert_eq!(pixel, expected, "frame {frame} pixel ({px},{py})");
        }
        if frame < 2 {
            println!("frame {frame} scene_bytes={expected_bytes} sha256={sha}");
            if let Some(dir) = std::env::var_os("FENESTRA_MESH_EVIDENCE") {
                fenestra_view::snapshot(
                    &views,
                    &std::path::Path::new(&dir).join(format!("frame-{frame}")),
                )
                .unwrap();
            }
        }
        if frame != 0 {
            update_sizes.push(expected_bytes);
        }
        while stats.acks.load(Ordering::Acquire) < generation {
            tokio::task::yield_now().await;
        }
    }
    report("viewer_input_to_viewer_cpu_raster", input_times);
    report("host_publish_to_viewer_cpu_raster", publish_times);
    println!(
        "camera_scene_bytes min={} max={}",
        update_sizes.iter().min().unwrap(),
        update_sizes.iter().max().unwrap()
    );
    assert_eq!(
        views.negotiated_features(),
        fresco_render_core::stream::FEATURE_MESH_VIEW
    );
    assert_eq!(
        stats.negotiated_features.load(Ordering::Acquire),
        fresco_render_core::stream::FEATURE_MESH_VIEW
    );
    assert_eq!(stats.inputs.load(Ordering::Acquire), 30);
    assert_eq!(stats.inputs_dropped.load(Ordering::Acquire), 0);
    assert_eq!(stats.wholes.load(Ordering::Acquire), 1);
    assert_eq!(views.errors.load(Ordering::Acquire), 0);
    client.abort();
    service.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_capable_viewer_stays_cleanly_on_2d_over_quic() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let host_key = SessionKey::generate().unwrap();
        let viewer_key = SessionKey::generate().unwrap();
        let secret = fenestra_wire::mint::fresh_secret().unwrap();
        let host = Host::bind(
            "127.0.0.1:0".parse().unwrap(),
            &host_key,
            viewer_key.public(),
            secret.clone(),
        )
        .unwrap();
        let viewer = Viewer::new(&viewer_key, host_key.public()).unwrap();
        let addr = host.local_addr().unwrap();
        let (accepted, connected) = tokio::join!(host.accept(), viewer.connect(addr, &secret));
        let (fe, win) = record::viewer_window(WIDTH, HEIGHT);
        let views = Arc::new(Views::with_features(0));
        let stats = Arc::new(ViewerStats::default());
        let (wake, rx) = tokio::sync::watch::channel(0);
        let source = Arc::new(MeshApp {
            host: Mutex::new(HostScene::new(fe, 456)),
            window: win,
            wake,
            published: Mutex::new(None),
        });
        {
            let mut local = source.host.lock().unwrap();
            let rect = fresco_protocol::RectParams {
                x: 4., y: 4., w: 16., h: 16., r: 0., g: 0., b: 1., a: 1., radius: 0.,
            };
            set(&mut local, win, 99, scene_ops::ATRIUM_CORE_RECT, encode(&rect).unwrap());
            set(&mut local, win, MESH, scene_ops::ATRIUM_CORE_MESH, encode(&geometry()).unwrap());
            set(&mut local, win, CAMERA, scene_ops::ATRIUM_CORE_MESH_VIEW, encode(&camera(0.0)).unwrap());
            assert!(local.draw());
            source.wake.send(local.generation).unwrap();
        }
        let service = tokio::spawn(fenestra_session::serve(
            accepted.unwrap().unwrap(),
            source.clone(),
            rx,
            stats.clone(),
        ));
        let (_input, inputs) = tokio::sync::mpsc::channel(1);
        let client = tokio::spawn(fenestra_view::run(
            connected.unwrap(),
            views.clone(),
            Arc::new(tokio::sync::Mutex::new(inputs)),
        ));
        while views.frames.load(Ordering::Acquire) < 1 {
            tokio::task::yield_now().await;
        }
        assert_eq!(views.negotiated_features(), 0);
        assert_eq!(stats.negotiated_features.load(Ordering::Acquire), 0);
        assert_eq!(views.errors.load(Ordering::Acquire), 0);
        let v = views.windows.lock().unwrap().get(&u32::from(win)).unwrap().clone();
        let bytes_after_initial = views.bytes.load(Ordering::Acquire);
        {
            let g = v.lock().unwrap();
            let st = g.fe.window_state(u32::from(g.reader.window())).unwrap();
            assert!(st.rect_nodes.contains_key(&99));
            assert!(st.mesh_nodes.is_empty() && st.mesh_views.is_empty());
            let (_, _, px, _) = g.raster().unwrap();
            assert_eq!(px[5 * WIDTH as usize + 5], 0xff00_00ff);
            assert_eq!(px[60 * WIDTH as usize + 60], 0x0000_0000);
        }
        // Moving the 3D camera on the host emits 0 bytes to the 2D-only peer.
        {
            let mut local = source.host.lock().unwrap();
            set(&mut local, win, CAMERA, scene_ops::ATRIUM_CORE_MESH_VIEW, encode(&camera(0.5)).unwrap());
            assert!(local.draw());
            source.wake.send(local.generation).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(views.bytes.load(Ordering::Acquire), bytes_after_initial);
        assert_eq!(views.errors.load(Ordering::Acquire), 0);
        client.abort();
        service.abort();
    })
    .await
    .expect("non_capable_viewer_stays_cleanly_on_2d_over_quic");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_viewer_without_capabilities_message_stays_on_2d() {
    use fenestra_wire::{frame::Msg, scene::{Control, WindowHeader, WINDOW_HEADER_LEN}};
    use fresco_render_core::{pack::SceneState, stream::{Ack, Reader}};
    tokio::time::timeout(Duration::from_secs(20), async {
        let host_key = SessionKey::generate().unwrap();
        let viewer_key = SessionKey::generate().unwrap();
        let secret = fenestra_wire::mint::fresh_secret().unwrap();
        let host = Host::bind(
            "127.0.0.1:0".parse().unwrap(),
            &host_key,
            viewer_key.public(),
            secret.clone(),
        )
        .unwrap();
        let viewer = Viewer::new(&viewer_key, host_key.public()).unwrap();
        let addr = host.local_addr().unwrap();
        let (accepted, connected) = tokio::join!(host.accept(), viewer.connect(addr, &secret));
        let (fe, win) = record::viewer_window(WIDTH, HEIGHT);
        let (wake, rx) = tokio::sync::watch::channel(0);
        let mut hs = HostScene::new(fe, 789);
        let rect = fresco_protocol::RectParams {
            x: 1., y: 1., w: 8., h: 8., r: 0., g: 1., b: 0., a: 1., radius: 0.,
        };
        set(&mut hs, win, 10, scene_ops::ATRIUM_CORE_RECT, encode(&rect).unwrap());
        set(&mut hs, win, MESH, scene_ops::ATRIUM_CORE_MESH, encode(&geometry()).unwrap());
        set(&mut hs, win, CAMERA, scene_ops::ATRIUM_CORE_MESH_VIEW, encode(&camera(0.0)).unwrap());
        assert!(hs.draw());
        wake.send(hs.generation).unwrap();
        let source = Arc::new(Mutex::new(hs));
        let stats = Arc::new(ViewerStats::default());
        let service = tokio::spawn(fenestra_session::serve(
            accepted.unwrap().unwrap(),
            source,
            rx,
            stats.clone(),
        ));
        let mut vc = connected.unwrap();
        // Legacy peer sends Resume directly (no Capabilities frame).
        vc.control.send(&Msg::App(Control::Resume(Vec::new()).encode())).await.unwrap();
        let mut uni = vc.conn.accept_uni().await.unwrap();
        let mut hdr = [0u8; WINDOW_HEADER_LEN];
        uni.read_exact(&mut hdr).await.unwrap();
        let _h = WindowHeader::decode(&hdr).unwrap();
        let (mut vfe, vwin) = record::viewer_window(WIDTH, HEIGHT);
        let mut vscene = SceneState::default();
        let mut reader = Reader::with_features(vwin, record::VIEW_CLIENT, 0);
        loop {
            let chunk = uni.read_chunk(4096, true).await.unwrap().unwrap();
            match reader.feed(&mut vfe, &mut vscene, &chunk.bytes).unwrap() {
                Ack::None => {}
                Ack::Holds(_, _) => break,
                Ack::Whole => panic!("unexpected Whole"),
            }
        }
        assert_eq!(stats.negotiated_features.load(Ordering::Acquire), 0);
        let st = vfe.window_state(u32::from(vwin)).unwrap();
        assert!(st.rect_nodes.contains_key(&10));
        assert!(st.mesh_nodes.is_empty() && st.mesh_views.is_empty());
        // Host must not send Control::Capabilities to a legacy peer that never advertised it.
        assert!(tokio::time::timeout(Duration::from_millis(50), vc.control.recv()).await.is_err());
        service.abort();
    })
    .await
    .expect("legacy_viewer_without_capabilities_message_stays_on_2d");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unnegotiated_mesh_or_malformed_frames_from_host_are_refused_over_quic() {
    use fenestra_wire::{frame::Msg, scene::{Control, WindowHeader}};
    tokio::time::timeout(Duration::from_secs(20), async {
        for case in ["unnegotiated_mesh", "oversized_mesh"] {
            let host_key = SessionKey::generate().unwrap();
            let viewer_key = SessionKey::generate().unwrap();
            let secret = fenestra_wire::mint::fresh_secret().unwrap();
            let host = Host::bind(
                "127.0.0.1:0".parse().unwrap(),
                &host_key,
                viewer_key.public(),
                secret.clone(),
            )
            .unwrap();
            let viewer = Viewer::new(&viewer_key, host_key.public()).unwrap();
            let addr = host.local_addr().unwrap();
            let (accepted, connected) = tokio::join!(host.accept(), viewer.connect(addr, &secret));
            let mut hc = accepted.unwrap().unwrap();
            let vc = connected.unwrap();
            let views = Arc::new(Views::default());
            let (_input, inputs) = tokio::sync::mpsc::channel(1);
            let client = tokio::spawn(fenestra_view::run(
                vc,
                views.clone(),
                Arc::new(tokio::sync::Mutex::new(inputs)),
            ));

            // Receive viewer's Capabilities + Resume.
            let Msg::App(b) = hc.control.recv().await.unwrap() else { panic!() };
            assert!(matches!(Control::decode(&b).unwrap(), Control::Capabilities { .. }));
            let Msg::App(b) = hc.control.recv().await.unwrap() else { panic!() };
            assert!(matches!(Control::decode(&b).unwrap(), Control::Resume(_)));

            // Host negotiates 0 for unnegotiated_mesh, or FEATURE_MESH_VIEW for oversized_mesh.
            let caps = if case == "unnegotiated_mesh" {
                0
            } else {
                fresco_render_core::stream::FEATURE_MESH_VIEW
            };
            hc.control
                .send(&Msg::App(Control::Capabilities { features: caps }.encode()))
                .await
                .unwrap();

            let mut uni = hc.conn.open_uni().await.unwrap();
            uni.write_all(&WindowHeader { window: 1, epoch: 1 }.encode()).await.unwrap();
            let mut stream = Vec::new();
            let mut begin = [0u8; 32];
            begin[0..8].copy_from_slice(&1u64.to_le_bytes());
            begin[16..24].copy_from_slice(&1u64.to_le_bytes());
            begin[24..28].copy_from_slice(&WIDTH.to_le_bytes());
            begin[28..32].copy_from_slice(&HEIGHT.to_le_bytes());
            stream.extend_from_slice(&37u32.to_le_bytes());
            stream.push(1); // BEGIN
            stream.extend_from_slice(&begin);
            stream.extend_from_slice(&fresco_render_core::stream::FEATURE_MESH_VIEW.to_le_bytes());
            if case == "oversized_mesh" {
                let payload = encode(&SceneNodeSetPayload {
                    node_id: MESH,
                    op_id: scene_ops::ATRIUM_CORE_MESH,
                    params: vec![0u8; fresco_protocol::mesh::MAX_MESH_WIRE + 1],
                })
                .unwrap();
                let mut op_body = control::OP_SCENE_NODE_SET.to_le_bytes().to_vec();
                op_body.extend_from_slice(&payload);
                stream.extend_from_slice(&((1 + op_body.len()) as u32).to_le_bytes());
                stream.push(2); // OP
                stream.extend_from_slice(&op_body);
            }
            uni.write_all(&stream).await.unwrap();
            let _ = client.await;
            assert!(views.errors.load(Ordering::Acquire) >= 1, "case {case} was not refused");
            assert_eq!(views.frames.load(Ordering::Acquire), 0, "case {case} applied a frame");
        }
    })
    .await
    .expect("unnegotiated_mesh_or_malformed_frames_from_host_are_refused_over_quic");
}
