//! The long-lived worker driven as a game would drive it: a few hundred
//! frames of moving models over one connection. Needs `sh shaders/build.sh`.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

use aqueduct::{envelope, flag, Header};
use fresco_3d::{
    cook_geometry, cook_texture, primary_at, shaded_at, Assets, GeometryAssetParams,
    MaterialParams, ModelParams, PhysicalCameraParams, PhysicalEnvironmentParams, Snapshot,
    SunParams, TextureAssetParams, ACCEPT, CAMERA, COLOUR, ENVIRONMENT, FRAME, GEOMETRY_ASSET,
    HELLO, LIMITS, MATERIAL, MAX_RECORD, MODEL, QUIT, SUN, TEXTURE_ASSET,
};
use fresco_protocol::{control, SceneNodeSetPayload, CLASS_DISPLAY};
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config, STATS};
use ludus_render::{Renderer, Shaders};

const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const MODELS: u32 = 20;
const FRAMES: u64 = 300;

fn spirv(name: &str) -> Vec<u32> {
    let path = format!("{}/shaders/{name}.spv", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}; run `sh ludus-render/shaders/build.sh`"));
    bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

struct Store(std::path::PathBuf);
impl Store {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("ludus-worker-assets-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn put(&self, bytes: &[u8]) -> [u8; 32] {
        let hash = aqueduct::cas::hash(bytes);
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(self.0.join(name), bytes).unwrap();
        hash
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn set<T: serde::Serialize>(app: &mut UnixStream, node_id: u32, op_id: u32, value: T) {
    let payload = fresco_protocol::encode(&SceneNodeSetPayload {
        node_id,
        op_id,
        params: fresco_protocol::encode(&value).unwrap(),
    })
    .unwrap();
    let h = Header::new(CLASS_DISPLAY, control::OP_SCENE_NODE_SET, 0, payload.len() as u32);
    envelope::write_message(app, h, &payload).unwrap();
}

fn ask(app: &mut UnixStream, op: u16, payload: &[u8]) {
    let h = Header::new(CLASS_DISPLAY, op, flag::RESPONSE_EXPECTED, payload.len() as u32);
    envelope::write_message(app, h, payload).unwrap();
    app.flush().unwrap();
}

/// The next message from the worker: its op, flags and payload.
fn next(app: &mut UnixStream) -> (u16, u16, Vec<u8>) {
    let mut buf = [0u8; MAX_RECORD];
    let (h, p) = envelope::read_message(app, &mut buf).unwrap();
    (h.op, h.flags, p.to_vec())
}

fn words(payload: &[u8]) -> Vec<u64> {
    payload.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect()
}

/// Read up to the reply to `op`, noting any frame events on the way.
fn reply(app: &mut UnixStream, op: u16, shown: &mut Vec<u64>) -> (u16, Vec<u8>) {
    loop {
        let (got, flags, payload) = next(app);
        if got == FRAME && flags == 0 {
            let event = words(&payload);
            assert_eq!(event[1], shown.len() as u64 + 1, "frame events are counted in order");
            shown.push(event[0]);
            continue;
        }
        assert_eq!(got, op);
        return (flags, payload);
    }
}

/// Where model `i` is at frame `t`: a ring of cards turning about the y axis.
fn placement(i: u32, t: u64) -> [[f32; 4]; 3] {
    let angle = i as f32 * std::f32::consts::TAU / MODELS as f32 + t as f32 * 0.01;
    let (sin, cos) = angle.sin_cos();
    let lift = (i as f32 - MODELS as f32 / 2.0) * 0.07;
    [[0.25, 0., 0., 1.4 * cos], [0., 0.25, 0., lift], [0., 0., 0.25, 1.4 * sin - 1.0]]
}

fn camera() -> PhysicalCameraParams {
    PhysicalCameraParams {
        origin: [0., 0.4, 4.],
        lower_left: [-1.6, -0.9 + 0.4, 2.],
        horizontal: [3.2, 0., 0.],
        vertical: [0., 1.8, 0.],
    }
}

#[test]
fn three_hundred_frames_of_moving_models_over_one_connection() {
    let store = Store::new();
    let positions = [[-1., -1., 0.], [1., -1., 0.], [1., 1., 0.], [-1., 1., 0.]];
    let uvs = [[0., 1.], [1., 1.], [1., 0.], [0., 0.]];
    let card = store.put(&cook_geometry(&positions, &[[0, 1, 2], [0, 2, 3]], None, Some(&uvs)).unwrap());
    let mut texels = Vec::new();
    for y in 0..64u32 {
        for x in 0..64u32 {
            let bright = if (x / 8 + y / 8) % 2 == 0 { 255 } else { 120 };
            texels.extend_from_slice(&[bright, (x * 4) as u8, (y * 4) as u8, 255]);
        }
    }
    let image = store.put(&cook_texture(64, 64, &texels).unwrap());
    let once = (4 * 20 + 2 * 12 + 64 * 64 * 4) as u64;

    let token = [0x4c; 16];
    let (mut app, worker) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let assets = Assets::new(std::fs::File::open(&store.0).unwrap().into());
    let (last_tx, last_rx) = mpsc::channel();
    let served = std::thread::spawn(move || {
        let (vertex, fragment, shadow) = (spirv("scene.vert"), spirv("scene.frag"), spirv("shadow.vert"));
        let device = Vulkan::new(WIDTH as u32, HEIGHT as u32).expect("a Vulkan adapter");
        let shaders =
            Shaders { scene_vertex: &vertex, scene_fragment: &fragment, shadow_vertex: &shadow };
        let mut renderer = Renderer::new(device, &shaders, 4096).unwrap();
        let mut last = None;
        let config = Config { token, generation: 3, grant: 1 << 20, assets: Some(assets) };
        serve(worker, config, &mut renderer, |version, frame| {
            last = Some((version, frame.colour.clone(), frame.visibility.clone()));
            Ok(())
        })
        .unwrap();
        last_tx.send(last).unwrap();
    });

    let mut shown = Vec::new();
    ask(&mut app, HELLO, &[]);
    let (flags, handle) = reply(&mut app, HELLO, &mut shown);
    assert_eq!((flags, handle.len()), (flag::IS_RESPONSE, 24));
    ask(&mut app, LIMITS, &[]);
    let (_, limits) = reply(&mut app, LIMITS, &mut shown);
    assert_eq!(u64::from_le_bytes(limits[8..16].try_into().unwrap()), 1 << 20);
    let commit = |app: &mut UnixStream, expected: u64| {
        let mut payload = handle.clone();
        payload.extend_from_slice(&expected.to_le_bytes());
        ask(app, ACCEPT, &payload);
    };

    let sun = SunParams { direction: [0.3, 0.8, 0.5], irradiance: [3., 3., 2.5] };
    let environment = PhysicalEnvironmentParams { radiance: [0.3, 0.35, 0.4] };
    set(&mut app, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: card });
    set(&mut app, 2, TEXTURE_ASSET, TextureAssetParams { hash: image });
    set(&mut app, 3, MATERIAL, MaterialParams { base_colour: [0.9; 3], base_colour_texture: 2 });
    set(&mut app, 4, CAMERA, camera());
    set(&mut app, 5, ENVIRONMENT, environment.clone());
    set(&mut app, 6, SUN, sun.clone());

    // The game loop: every model moves every frame, and the game waits only
    // for the acknowledgement, never for pixels.
    let mut records = 6u64;
    for t in 0..FRAMES {
        for i in 0..MODELS {
            set(&mut app, 100 + i, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: placement(i, t) });
            records += 1;
        }
        commit(&mut app, t);
        let (flags, version) = reply(&mut app, ACCEPT, &mut shown);
        assert_eq!((flags, words(&version)), (flag::IS_RESPONSE, vec![t + 1]));
    }
    assert!(records > 4096, "{records} records: more than the diagnostic worker takes");

    // A feature this worker does not have is refused by name and changes
    // nothing: the extension colour node needs a negotiated binding.
    set(&mut app, 900, COLOUR, fresco_3d::ColourParams { binding: [0; 32], gain: 1.0 });
    commit(&mut app, FRAMES);
    let (flags, reason) = reply(&mut app, ACCEPT, &mut shown);
    assert_eq!((flags, reason.as_slice()), (flag::IS_RESPONSE | flag::IS_ERROR, &b"unsupported"[..]));
    // So is a stale version, and a forged capability.
    commit(&mut app, 7);
    assert_eq!(reply(&mut app, ACCEPT, &mut shown).0, flag::IS_RESPONSE | flag::IS_ERROR);
    ask(&mut app, ACCEPT, &[0; 32]);
    assert_eq!(reply(&mut app, ACCEPT, &mut shown), (flag::IS_RESPONSE | flag::IS_ERROR, b"unavailable".to_vec()));

    // What reached the device over all those frames: the card and the
    // texture, once. Moving twenty models three hundred times sent nothing.
    ask(&mut app, STATS, &[]);
    let (flags, stats) = reply(&mut app, STATS, &mut shown);
    assert_eq!(flags, flag::IS_RESPONSE);
    let stats = words(&stats);
    assert_eq!(stats[0], shown.len() as u64);
    assert_eq!(stats[1], *shown.last().unwrap());
    assert_eq!(stats[2], once);

    ask(&mut app, QUIT, &[]);
    assert_eq!(reply(&mut app, QUIT, &mut shown).0, flag::IS_RESPONSE);
    served.join().unwrap();

    // Frames never went back, the worker was never more than one accepted
    // version behind while the game kept sending, and the last frame shows
    // the last version.
    assert!(shown.windows(2).all(|w| w[0] < w[1]), "{shown:?}");
    assert_eq!(shown.last(), Some(&FRAMES));
    assert!(shown.len() as u64 >= FRAMES / 2, "only {} frames for {FRAMES} versions", shown.len());
    println!("{} frames presented for {FRAMES} accepted versions, {records} records", shown.len());

    // The last frame is the last scene, by the reference's lighting.
    let (version, colour, visibility) = last_rx.recv().unwrap().expect("a frame");
    assert_eq!(version, FRAMES);
    let quad = fresco_3d::Geometry {
        declared: fresco_3d::GeometryParams { vertices: 4, triangles: 2, streams: fresco_3d::HAS_UVS },
        asset: None,
        positions: positions.to_vec(),
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        normals: Vec::new(),
        uvs: uvs.to_vec(),
    };
    let (quad, texture) = (
        std::sync::Arc::new(quad),
        std::sync::Arc::new(fresco_3d::Texture { width: 64, height: 64, rgba: texels, asset: image }),
    );
    let expected = Snapshot {
        surfaces: Vec::new(),
        geometry: (0..MODELS)
            .map(|i| fresco_3d::GeometrySurface {
                geometry: quad.clone(),
                surface: fresco_3d::PhysicalSurfaceParams { mesh: 1, reflectance: [0.9; 3] },
                world_from_mesh: Some(placement(i, FRAMES - 1)),
                texture: Some(texture.clone()),
                batch: None,
            })
            .collect(),
        camera: camera(),
        environment,
        sun: Some(SunParams { direction: sun.direction.map(|x| x / 0.98f32.sqrt()), ..sun }),
    };
    let seen = primary_at(&expected, WIDTH, HEIGHT).unwrap();
    let lit = shaded_at(&expected, WIDTH, HEIGHT).unwrap();
    let (mut compared, mut wrong, mut unseen) = (0, 0, 0);
    for i in 0..seen.len() {
        if seen[i].map(|s| s.0) != visibility[i].map(|s| s.0) {
            unseen += 1;
            continue;
        }
        if seen[i].is_none() {
            continue;
        }
        compared += 1;
        let error = (0..3).map(|c| (colour[i][c] - lit[i][c]).abs()).fold(0.0, f32::max);
        if error > 0.02 * (0.4 + 3.0 / std::f32::consts::PI) {
            wrong += 1;
        }
    }
    println!("last frame: {compared} px compared, {wrong} differ, {unseen} see differently");
    assert!(compared > 5000);
    assert!(unseen as f64 <= 0.0002 * seen.len() as f64, "{unseen} pixels see differently");
    assert!(wrong as f64 <= 0.005 * compared as f64, "{wrong} of {compared} pixels differ");
}

#[test]
fn the_worker_binary_serves_its_standard_input_and_dumps_its_last_frame() {
    let dir = std::env::temp_dir().join(format!("ludus-worker-bin-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let dump = dir.join("last.rgba32f");
    let (mut app, worker) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ludus-worker"))
        .args(["--token", "4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e", "--generation", "2"])
        .args(["--scene-limit", "65536", "--extent", "160x90", "--shadow-side", "256"])
        .arg("--shaders")
        .arg(format!("{}/shaders", env!("CARGO_MANIFEST_DIR")))
        .arg("--dump-last")
        .arg(&dump)
        .stdin(std::process::Stdio::from(std::os::fd::OwnedFd::from(worker)))
        .spawn()
        .unwrap();

    let mut shown = Vec::new();
    ask(&mut app, HELLO, &[]);
    let (_, handle) = reply(&mut app, HELLO, &mut shown);
    assert_eq!(handle[..16], [0x4e; 16]);
    assert_eq!(words(&handle[16..]), [2]);
    let environment = PhysicalEnvironmentParams { radiance: [0.25, 0.5, 0.75] };
    set(&mut app, 4, CAMERA, camera());
    set(&mut app, 5, ENVIRONMENT, environment);
    let mut payload = handle.clone();
    payload.extend_from_slice(&0u64.to_le_bytes());
    ask(&mut app, ACCEPT, &payload);
    assert_eq!(words(&reply(&mut app, ACCEPT, &mut shown).1), [1]);
    ask(&mut app, QUIT, &[]);
    assert_eq!(reply(&mut app, QUIT, &mut shown).0, flag::IS_RESPONSE);
    assert!(child.wait().unwrap().success());
    assert_eq!(shown, [1]);

    // An empty scene is the environment everywhere.
    let bytes = std::fs::read(&dump).unwrap();
    assert_eq!(bytes.len(), 8 + 160 * 90 * 16);
    assert_eq!(bytes[..8], [160u32.to_le_bytes(), 90u32.to_le_bytes()].concat());
    let pixel: Vec<u8> = [0.25f32, 0.5, 0.75, 1.0].iter().flat_map(|x| x.to_le_bytes()).collect();
    assert!(bytes[8..].chunks_exact(16).all(|px| px == pixel));
    std::fs::remove_dir_all(&dir).unwrap();
}
