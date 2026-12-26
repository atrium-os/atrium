//! The cooker against the yard and arm fixtures (written by
//! `fixtures/make-yard.py` and `make-arm.py`, which need `python3`) and
//! against small scenes built here.

use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine;
use ludus_cook::{cook, Options};
use ludus_scene::index::{Body, Index, Shape};
use serde_json::{json, Value};

struct Dir(PathBuf);
impl Dir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ludus-cook-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn yard(dir: &Path) -> PathBuf {
    let script = format!("{}/fixtures/make-yard.py", env!("CARGO_MANIFEST_DIR"));
    let status = Command::new("python3").arg(script).arg(dir).status().expect("python3");
    assert!(status.success());
    dir.join("yard.gltf")
}

fn close(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() <= 1e-5)
}

/// The vertex and triangle counts in a cooked geometry's header.
fn counts(assets: &Path, hash: &[u8; 32]) -> (u32, u32) {
    let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let blob = std::fs::read(assets.join(name)).unwrap();
    assert_eq!(aqueduct::cas::hash(&blob), *hash, "a blob is named by its own hash");
    assert_eq!(&blob[..8], b"LUDUSGEO");
    let word = |at: usize| u32::from_le_bytes(blob[at..at + 4].try_into().unwrap());
    (word(12), word(16))
}

#[test]
fn the_yard_cooks_to_what_its_author_wrote() {
    let dir = Dir::new("yard");
    let source = yard(&dir.0.join("src"));
    let out = dir.0.join("cooked");
    let report = cook(&source, &out, &Options { environment: [0.1, 0.2, 0.3] }).unwrap();
    let index = Index::decode(&std::fs::read(out.join("scene.ludus")).unwrap()).unwrap();
    assert_eq!(index, report.index);
    assert_eq!(report.notes, Vec::<String>::new(), "the yard uses nothing Ludus leaves out");
    assert_eq!(index.environment, [0.1, 0.2, 0.3]);

    // Three cube meshes with the same bytes are one geometry; the ball is
    // the other. One image, four materials.
    assert_eq!(index.geometries.len(), 2);
    assert_eq!(index.textures.len(), 1);
    assert_eq!(index.materials.len(), 4);
    let names: Vec<&str> = index.models.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["ground", "ball", "crate-a", "crate-b", "post", "goal", "wall", "ramp"]);
    let model = |name: &str| index.models.iter().find(|m| m.name == name).unwrap();

    let ground = model("ground");
    assert_eq!(counts(&out.join("assets"), &index.geometries[ground.geometry as usize]), (24, 12));
    assert!(close(&ground.translation, &[0., -0.5, 0.]) && close(&ground.scale, &[10., 0.5, 10.]));
    assert_eq!(ground.body, Body::Fixed);
    assert_eq!(ground.shape, Shape::Box { centre: [0.; 3], half: [1.; 3] });
    let material = index.materials[ground.material as usize];
    assert_eq!((material.base_colour, material.texture), ([1.; 3], Some(0)));

    let ball = model("ball");
    assert_eq!(counts(&out.join("assets"), &index.geometries[ball.geometry as usize]), (17 * 33, 16 * 32 * 2));
    assert!(close(&ball.translation, &[0., 3., 0.]) && close(&ball.scale, &[0.5; 3]));
    assert_eq!(ball.body, Body::Dynamic);
    match ball.shape {
        Shape::Ball { centre, radius } => assert!(close(&centre, &[0.; 3]) && (radius - 1.0).abs() < 1e-6),
        other => panic!("{other:?}"),
    }
    let red = index.materials[ball.material as usize];
    assert!(close(&red.base_colour, &[0.8, 0.1, 0.1]) && red.texture.is_none());

    // crate-b hangs under a parent that moves and shrinks it.
    let (a, b) = (model("crate-a"), model("crate-b"));
    assert_eq!(a.geometry, b.geometry);
    assert_eq!(a.geometry, ground.geometry);
    assert!(close(&b.translation, &[3., 2.5, 0.]) && close(&b.scale, &[0.375; 3]));
    assert!(close(&b.rotation, &[0., 0., 0., 1.]));
    assert_eq!(model("post").body, Body::None);
    // The goal is the post's mesh laid flat, and nothing to bump into.
    let goal = model("goal");
    assert_eq!((goal.geometry, goal.body), (model("post").geometry, Body::None));
    assert!(close(&goal.translation, &[-5., 0.02, 5.]) && close(&goal.scale, &[1., 0.02, 1.]));
    // The wall and the ramp are fixed boxes; the ramp keeps its tilt.
    let (wall, ramp) = (model("wall"), model("ramp"));
    assert_eq!((wall.body, ramp.body), (Body::Fixed, Body::Fixed));
    assert!(close(&wall.translation, &[-2., 0.3, 2.5]) && close(&wall.scale, &[2., 0.3, 0.15]));
    assert!(close(&ramp.rotation, &[(-0.1f32).sin(), 0., 0., (-0.1f32).cos()]));

    let camera = index.camera.unwrap();
    assert!(close(&camera.origin, &[0., 4., 11.]));
    assert!(close(&camera.rotation, &[(-0.15f32).sin(), 0., 0., (-0.15f32).cos()]));
    assert!((camera.field_of_view - 0.7).abs() < 1e-6 && (camera.aspect - 16. / 9.).abs() < 1e-6);

    // 2049 lux is 3 W/m2. The light's -z is where it shines, so the way to
    // the light is its +z turned by the node: x, y, z of the quaternion
    // (-0.5, 0.25, 0, 0.8291562) give (2(xz + wy), 2(yz - wx), 1 - 2(xx + yy)).
    let sun = index.sun.unwrap();
    assert!(close(&sun.irradiance, &[3.0; 3]));
    assert!(close(&sun.direction, &[2. * 0.8291562 * 0.25, 2. * 0.8291562 * 0.5, 1. - 2. * (0.25 + 0.0625)]));
    assert!(sun.direction[1] > 0.5, "the light is overhead");

    // The same input cooks to the same bytes.
    let again = dir.0.join("again");
    cook(&source, &again, &Options { environment: [0.1, 0.2, 0.3] }).unwrap();
    assert_eq!(std::fs::read(out.join("scene.ludus")).unwrap(), std::fs::read(again.join("scene.ludus")).unwrap());
    let listing = |d: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(d.join("assets")).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        names
    };
    assert_eq!(listing(&out), listing(&again));
    assert_eq!(listing(&out).len(), 3);

    // A directory that already holds a cooked scene is left alone.
    let err = cook(&source, &out, &Options::default()).unwrap_err();
    assert!(err.to_string().contains("already holds a cooked scene"), "{err}");
}

/// One triangle, as a glTF document whose buffer is a data URI. `edit`
/// changes the document before it is written.
fn triangle(dir: &Path, edit: impl FnOnce(&mut Value)) -> PathBuf {
    let mut bytes = Vec::new();
    for x in [0.0f32, 0., 0., 1., 0., 0., 0., 1., 0.] {
        bytes.extend_from_slice(&x.to_le_bytes());
    }
    let uri = format!(
        "data:application/octet-stream;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    );
    let mut doc = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"name": "tri", "mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "material": 0}]}],
        "materials": [{"doubleSided": true, "pbrMetallicRoughness": {"metallicFactor": 0}}],
        "buffers": [{"uri": uri, "byteLength": 36}],
        "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": 36}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                       "min": [0, 0, 0], "max": [1, 1, 0]}],
    });
    edit(&mut doc);
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("scene.gltf");
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    path
}

#[test]
fn a_scene_without_indices_or_extras_cooks_plainly() {
    let dir = Dir::new("plain");
    let report = cook(&triangle(&dir.0, |_| {}), &dir.0.join("out"), &Options::default()).unwrap();
    assert_eq!(report.index.models.len(), 1);
    assert_eq!(counts(&dir.0.join("out/assets"), &report.index.geometries[0]), (3, 1));
    assert_eq!(report.index.models[0].body, Body::None);
    assert!(report.index.camera.is_none() && report.index.sun.is_none());
    assert!(report.notes.is_empty(), "{:?}", report.notes);
}

#[test]
fn what_is_left_out_is_named_and_what_cannot_be_kept_is_refused() {
    let dir = Dir::new("refusals");
    let mut n = 0;
    let mut attempt = |edit: &dyn Fn(&mut Value)| {
        n += 1;
        let at = dir.0.join(n.to_string());
        cook(&triangle(&at, |doc| edit(doc)), &at.join("out"), &Options::default())
    };

    let report = attempt(&|doc| {
        doc["materials"][0] = json!({"name": "shiny", "alphaMode": "BLEND",
            "emissiveFactor": [1, 0, 0], "pbrMetallicRoughness": {}});
    })
    .unwrap();
    assert_eq!(
        report.notes,
        [
            "material shiny: metalness and roughness are not drawn yet; it is drawn matt",
            "material shiny: emission is not drawn yet",
            "material shiny: transparency is not drawn yet; it is drawn opaque",
            "single-sided materials are drawn on both sides",
        ]
    );

    let refused = |result: Result<ludus_cook::Report, ludus_cook::Error>| result.unwrap_err().to_string();
    let why = refused(attempt(&|doc| doc["nodes"][0]["matrix"] = json!([1, 0, 0, 0, 0.5, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1])));
    assert!(why.contains("its placement shears"), "{why}");
    let round = attempt(&|doc| doc["nodes"][0]["extras"] = json!({"ludus": {"body": "dynamic", "shape": "ball"}})).unwrap();
    assert_eq!(round.index.models[0].shape, Shape::Ball { centre: [0.5, 0.5, 0.], radius: 0.5 });
    let why = refused(attempt(&|doc| {
        doc["nodes"][0]["scale"] = json!([1, 2, 1]);
        doc["nodes"][0]["extras"] = json!({"ludus": {"body": "dynamic", "shape": "ball"}});
    }));
    assert!(why.contains("a ball needs the same scale on each axis"), "{why}");
    let why = refused(attempt(&|doc| doc["nodes"][0]["extras"] = json!({"ludus": {"body": "ghost", "shape": "box"}})));
    assert!(why.contains("body \"ghost\" is not known"), "{why}");
    let why = refused(attempt(&|doc| doc["nodes"][0]["extras"] = json!({"ludus": {"body": "fixed", "shape": "box", "mass": 3}})));
    assert!(why.contains("extras"), "{why}");
    let why = refused(attempt(&|doc| doc["meshes"][0]["primitives"][0]["mode"] = json!(1)));
    assert!(why.contains("only triangle lists are cooked"), "{why}");
    for uri in ["../outside.bin", "/etc/passwd", "file:///etc/passwd", "sub/../../outside.bin"] {
        let why = refused(attempt(&|doc| doc["buffers"][0]["uri"] = json!(uri)));
        assert!(why.contains("stay inside the scene's directory") || why.contains("only data URIs"), "{uri}: {why}");
    }
    let why = refused(attempt(&|doc| doc["buffers"][0]["uri"] = json!("data:application/octet-stream;base64,AAAA")));
    assert!(why.contains("shorter than the scene says"), "{why}");
}

fn arm(dir: &Path) -> PathBuf {
    let script = format!("{}/fixtures/make-arm.py", env!("CARGO_MANIFEST_DIR"));
    let status = Command::new("python3").arg(script).arg(dir).status().expect("python3");
    assert!(status.success());
    dir.join("arm.gltf")
}

#[test]
fn a_skin_cooks_to_joints_in_order_and_a_mesh_that_rests_where_it_was_drawn() {
    let dir = Dir::new("arm");
    let source = arm(&dir.0);
    let report = cook(&source, &dir.0.join("out"), &Options::default()).unwrap();
    assert_eq!(
        report.notes,
        [
            "wave: cubic-spline keys are resampled 60 times a second, as straight runs",
            "wave: it moves rig, which is no joint of a cooked skin; that is left out",
        ]
    );
    let index = &report.index;
    assert_eq!(Index::decode(&std::fs::read(dir.0.join("out/scene.ludus")).unwrap()).unwrap(), *index);

    // The skin listed hand, lower, upper: cooked, each parent comes first,
    // and the nodes that are no joints are folded into the joint below.
    let joints = &index.skins[0].joints;
    let names: Vec<&str> = joints.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(names, ["upper", "lower", "hand"]);
    assert_eq!(joints.iter().map(|j| j.parent).collect::<Vec<_>>(), [None, Some(0), Some(1)]);
    for (joint, (at, rests)) in joints.iter().zip([([0., 1., 0.], 0.0), ([1.2, 0., 0.], 1.2), ([0.8, 0., 0.], 2.0)]) {
        assert!(close(&joint.translation, &at), "{}: {:?}", joint.name, joint.translation);
        assert!(close(&joint.rotation, &[0., 0., 0., 1.]) && close(&joint.scale, &[1.; 3]));
        let bind = [[1., 0., 0., -rests], [0., 1., 0., -1.], [0., 0., 1., 0.]];
        assert!(joint.inverse_bind.iter().zip(&bind).all(|(a, b)| close(a, b)), "{}: {:?}", joint.name, joint.inverse_bind);
    }

    // The model is under the skin, and its node's own placement is gone.
    assert_eq!(index.models.len(), 1);
    let model = &index.models[0];
    assert_eq!((model.name.as_str(), model.skin, model.body), ("arm", Some(0), Body::None));
    assert!(close(&model.translation, &[0.; 3]) && close(&model.scale, &[1.; 3]));

    // Its mesh is format 2 and reads back with a skin that names the
    // cooked joints: the shoulder end all joint 0, the far end all joint 2,
    // the elbow shared, and every vertex's weights 255 in all.
    let hash = index.geometries[model.geometry as usize];
    let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let blob = std::fs::read(dir.0.join("out/assets").join(name)).unwrap();
    assert_eq!(blob[8], 2);
    let mesh = fresco_3d::Geometry::from_cooked(&blob, hash).unwrap();
    assert_eq!((mesh.positions.len(), mesh.skin.len(), mesh.joints), (100, 100, 3));
    assert_eq!(mesh.skin[0], [0, 0, 0, 0, 255, 0, 0, 0]);
    assert_eq!(mesh.skin[99], [2, 0, 0, 0, 255, 0, 0, 0]);
    // x = 1.2: the elbow's blend is half way. 127.5 each: the odd 255th
    // goes to the joint the vertex names first.
    assert_eq!(mesh.skin[12 * 4], [0, 1, 0, 0, 128, 127, 0, 0]);
    assert!(mesh.skin.iter().all(|s| s[4..].iter().map(|w| u32::from(*w)).sum::<u32>() == 255));

    // At rest each joint's rows are its place in the scene times its
    // inverse bind, which is no move at all: the mesh rests where its
    // author drew it. With the elbow turned a right angle about z the hand
    // end, 1.2 m along x from the elbow, stands 1.2 m above it.
    let rows = |turn: glam::Quat| {
        let mut world: Vec<glam::Mat4> = Vec::new();
        for (at, joint) in joints.iter().enumerate() {
            let rotation = if at == 1 { turn } else { glam::Quat::from_array(joint.rotation) };
            let local =
                glam::Mat4::from_scale_rotation_translation(joint.scale.into(), rotation, joint.translation.into());
            world.push(joint.parent.map_or(local, |p| world[p as usize] * local));
        }
        world
            .iter()
            .zip(joints)
            .map(|(world, joint)| {
                let b = &joint.inverse_bind;
                let bind = glam::Mat4::from_cols_array_2d(&[b[0], b[1], b[2], [0., 0., 0., 1.]]).transpose();
                let m = (*world * bind).transpose().to_cols_array_2d();
                [m[0], m[1], m[2]]
            })
            .collect::<Vec<fresco_3d::Joint>>()
    };
    let rest = rows(glam::Quat::IDENTITY);
    for at in 0..mesh.positions.len() {
        assert!(close(&mesh.posed(at, &rest).unwrap(), &mesh.positions[at]), "vertex {at} moved at rest");
    }
    let bent = rows(glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2));
    assert!(close(&mesh.posed(0, &bent).unwrap(), &mesh.positions[0]));
    // The last ring's first corner rests at (2.4, 0.85, -0.15).
    assert!(close(&mesh.posed(96, &bent).unwrap(), &[1.2 + 0.15, 1.0 + 1.2, -0.15]), "{:?}", mesh.posed(96, &bent));

    // What a skin cannot hold is refused, by name.
    let mut n = 0;
    let mut attempt = |edit: &dyn Fn(&mut Value)| {
        n += 1;
        let at = dir.0.join(n.to_string());
        std::fs::create_dir(&at).unwrap();
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&source).unwrap()).unwrap();
        edit(&mut doc);
        std::fs::write(at.join("arm.gltf"), serde_json::to_vec(&doc).unwrap()).unwrap();
        cook(&at.join("arm.gltf"), &at.join("out"), &Options::default()).map(|r| r.index).map_err(|e| e.to_string())
    };
    let why = attempt(&|doc| doc["nodes"][5]["extras"] = json!({"ludus": {"body": "fixed", "shape": "box"}})).unwrap_err();
    assert!(why.contains("a model under a skin has no body"), "{why}");
    let why = attempt(&|doc| doc["nodes"][2]["matrix"] = json!([1, 0, 0, 0, 0.5, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1])).unwrap_err();
    assert!(why.contains("lower: its placement shears"), "{why}");
    let why = attempt(&|doc| doc["skins"][0]["joints"] = json!([4, 3])).unwrap_err();
    assert!(why.contains("2 joints and 3 inverse binds"), "{why}");
    let why = attempt(&|doc| {
        doc["skins"][0]["joints"] = json!([4, 3]);
        doc["skins"][0].as_object_mut().unwrap().remove("inverseBindMatrices");
    })
    .unwrap_err();
    assert!(why.contains("a vertex names a joint its skin lacks"), "{why}");
    let why = attempt(&|doc| {
        doc["meshes"][0]["primitives"][0]["attributes"].as_object_mut().unwrap().remove("WEIGHTS_0");
    })
    .unwrap_err();
    assert!(why.contains("names no joints or no weights"), "{why}");
    // A skin with no inverse binds is bound where its mesh is drawn.
    let unbound = attempt(&|doc| {
        doc["skins"][0].as_object_mut().unwrap().remove("inverseBindMatrices");
    })
    .unwrap();
    assert_eq!(unbound.skins[0].joints[2].inverse_bind, [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]]);
}

#[test]
fn animations_cook_to_clips_keyed_for_the_cooked_joints() {
    use ludus_scene::clip::{Clip, Mode, Path as Moves};
    let dir = Dir::new("clips");
    let source = arm(&dir.0);
    let report = cook(&source, &dir.0.join("out"), &Options::default()).unwrap();
    let index = &report.index;
    assert_eq!(index.clips.iter().map(|c| (c.name.as_str(), c.skin)).collect::<Vec<_>>(), [("bend", 0), ("wave", 0)]);
    let clip = |at: usize| {
        let name: String = index.clips[at].hash.iter().map(|b| format!("{b:02x}")).collect();
        let blob = std::fs::read(dir.0.join("out/assets").join(name)).unwrap();
        assert_eq!(aqueduct::cas::hash(&blob), index.clips[at].hash);
        (Clip::decode(&blob).unwrap(), blob.len() as u64)
    };
    let ((bend, bend_bytes), (wave, wave_bytes)) = (clip(0), clip(1));
    assert_eq!(report.clip_bytes, bend_bytes + wave_bytes);

    // The elbow is the skin's second joint listed and the cooked skin's
    // joint 1; its keys are as written.
    let half = std::f32::consts::FRAC_1_SQRT_2;
    assert_eq!((bend.joints, bend.duration, bend.tracks.len()), (3, 2.0, 1));
    let turn = &bend.tracks[0];
    assert_eq!((turn.joint, turn.path, turn.mode), (1, Moves::Rotation, Mode::Linear));
    assert_eq!(turn.times, [0.0, 1.0, 2.0]);
    assert!(close(&turn.values, &[0., 0., 0., 1., 0., 0., half, half, 0., 0., 0., 1.]), "{:?}", turn.values);

    // Tracks stand by joint, then path. The shoulder's spline is sampled
    // every 60th of a second to its last key, and is keyed where the rig
    // above it puts it: a metre up. Level ends make the middle the mean.
    let which: Vec<_> = wave.tracks.iter().map(|t| (t.joint, t.path, t.mode, t.times.len())).collect();
    assert_eq!(
        which,
        [
            (0, Moves::Translation, Mode::Linear, 31),
            (1, Moves::Translation, Mode::Linear, 2),
            (2, Moves::Translation, Mode::Linear, 2),
            (2, Moves::Rotation, Mode::Step, 2),
        ]
    );
    assert_eq!(wave.duration, 1.0);
    let rise = &wave.tracks[0];
    assert_eq!((rise.times[0], rise.times[30]), (0.0, 0.5));
    assert!(close(&rise.values[..3], &[0., 1., 0.]) && close(&rise.values[90..], &[0., 1.3, 0.]));
    assert!(close(&rise.values[45..48], &[0., 1.15, 0.]), "{:?}", &rise.values[45..48]);
    assert!(rise.values.chunks(3).zip(rise.values.chunks(3).skip(1)).all(|(a, b)| b[1] > a[1]), "the rise is not steady");
    // A quarter of the way in time a spline with level ends has gone
    // 3s^2 - 2s^3 = 5/32 of the way, not a quarter.
    let quarter = rise.at(0.125);
    assert!((quarter[1] - (1.0 + 0.3 * 5.0 / 32.0)).abs() < 2e-3, "{quarter:?}");
    // The elbow's keys are relative to the shoulder: the spacer's 1.2 m
    // are in them.
    assert!(close(&wave.tracks[1].values, &[1.2, 0., 0., 1.2, 0.1, 0.]), "{:?}", wave.tracks[1].values);
    assert!(close(&wave.tracks[2].values, &[0.8, 0., 0., 0.8, 0.2, 0.]));
    assert!(close(&wave.tracks[3].values, &[0., 0., 0., 1., 0.3f32.sin(), 0., 0., 0.3f32.cos()]));

    // What a clip cannot hold is refused, by name.
    let mut n = 0;
    let mut attempt = |edit: &dyn Fn(&mut Value)| {
        n += 1;
        let at = dir.0.join(n.to_string());
        std::fs::create_dir(&at).unwrap();
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&source).unwrap()).unwrap();
        edit(&mut doc);
        std::fs::write(at.join("arm.gltf"), serde_json::to_vec(&doc).unwrap()).unwrap();
        cook(&at.join("arm.gltf"), &at.join("out"), &Options::default()).map(|r| r.index).map_err(|e| e.to_string())
    };
    let why = attempt(&|doc| doc["nodes"][2]["scale"] = json!([1, 2, 1])).unwrap_err();
    assert!(why.contains("bend: it moves a joint under a node that is scaled unevenly"), "{why}");
    let why = attempt(&|doc| {
        let again = doc["animations"][0]["channels"][0].clone();
        doc["animations"][0]["channels"].as_array_mut().unwrap().push(again);
    })
    .unwrap_err();
    assert!(why.contains("bend: two channels move the same thing"), "{why}");
    let why = attempt(&|doc| {
        let times = doc["animations"][1]["samplers"][1]["input"].clone();
        doc["animations"][0]["samplers"][0]["input"] = times;
    })
    .unwrap_err();
    assert!(why.contains("bend: a channel's keys and values differ in number"), "{why}");
    // An animation of a skin no node of the scene wears moves no cooked
    // joint: every channel is named and no clip is written.
    let bare = attempt(&|doc| {
        doc["nodes"][5].as_object_mut().unwrap().remove("skin");
        doc["meshes"][0]["primitives"][0]["attributes"].as_object_mut().unwrap().remove("JOINTS_0");
        doc["meshes"][0]["primitives"][0]["attributes"].as_object_mut().unwrap().remove("WEIGHTS_0");
    })
    .unwrap();
    assert!(bare.clips.is_empty() && bare.skins.is_empty());
}
