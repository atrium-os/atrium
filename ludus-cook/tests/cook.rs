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
    let report = cook(&source, &out, &Options { environment: [0.1, 0.2, 0.3], ..Options::default() }).unwrap();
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
    cook(&source, &again, &Options { environment: [0.1, 0.2, 0.3], ..Options::default() }).unwrap();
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

#[test]
fn point_lights_and_spots_cook_to_watts_a_range_and_a_cone_and_no_more_than_a_scene_holds() {
    use std::f32::consts::PI;
    let dir = Dir::new("lights");
    let lit = |name: &str, edit: &dyn Fn(&mut Value)| {
        let at = dir.0.join(name);
        cook(
            &triangle(&at, |doc| {
                doc["extensionsUsed"] = json!(["KHR_lights_punctual"]);
                edit(doc);
            }),
            &at.join("out"),
            &Options::default(),
        )
    };
    let report = lit("three", &|doc| {
        doc["extensions"] = json!({"KHR_lights_punctual": {"lights": [
            {"type": "point", "color": [1.0, 0.5, 0.25], "intensity": 683.0, "range": 6.0},
            {"type": "spot", "intensity": 1366.0,
             "spot": {"innerConeAngle": 0.2, "outerConeAngle": 0.6}},
            {"type": "point", "intensity": 54.35},
        ]}});
        doc["scenes"][0]["nodes"] = json!([0, 1, 2, 3]);
        doc["nodes"].as_array_mut().unwrap().extend([
            json!({"name": "bulb", "translation": [1, 2, 3], "extensions": {"KHR_lights_punctual": {"light": 0}}}),
            // Turned a quarter about x: its -z, the way it shines, is up.
            json!({"name": "torch", "translation": [0, 1, 0], "rotation": [0.70710678, 0, 0, 0.70710678],
                   "scale": [2, 2, 2], "extensions": {"KHR_lights_punctual": {"light": 1}}}),
            json!({"name": "ember", "extensions": {"KHR_lights_punctual": {"light": 2}}}),
        ]);
    })
    .unwrap();
    let lights = &report.index.lights;
    assert_eq!(lights.len(), 3);
    // 683 candela is one watt a steradian: 4 pi watts all round.
    assert_eq!((lights[0].position, lights[0].range, lights[0].spot), ([1.0, 2.0, 3.0], 6.0, 0));
    assert!(close(&lights[0].power, &[4.0 * PI, 2.0 * PI, PI]), "{:?}", lights[0].power);
    assert_eq!((lights[0].direction, lights[0].cone), ([0.0; 3], [0.0; 2]));
    // A spot's candela are not spread over its cone, and it has no range:
    // it ends where 2 W/sr give 0.002 W/m², at the square root of 1,000.
    assert_eq!((lights[1].position, lights[1].spot, lights[1].cone), ([0.0, 1.0, 0.0], 1, [0.2, 0.6]));
    assert!(close(&lights[1].power, &[8.0 * PI; 3]), "{:?}", lights[1].power);
    assert!(close(&lights[1].direction, &[0.0, 1.0, 0.0]), "{:?}", lights[1].direction);
    assert!((lights[1].range - 1000f32.sqrt()).abs() < 1e-3, "{}", lights[1].range);
    // A fainter light ends nearer.
    assert!(((lights[2].range) - (54.35f32 / 683.0 / 0.002).sqrt()).abs() < 1e-3, "{}", lights[2].range);
    assert_eq!(
        report.notes,
        ["torch: this light gives no range; it reaches 31.6 m", "ember: this light gives no range; it reaches 6.3 m"]
    );
    assert!(lights.iter().all(fresco_3d::LightParams::valid));
    assert_eq!(Index::decode(&report.index.encode().unwrap()).unwrap().lights, *lights);

    // Strengths beyond the record's are held to it, and a cone wider than
    // a quarter turn is a quarter turn.
    let report = lit("held", &|doc| {
        doc["extensions"] = json!({"KHR_lights_punctual": {"lights": [
            {"type": "spot", "intensity": 1e12, "range": 1e9,
             "spot": {"innerConeAngle": 0.0, "outerConeAngle": 1.5707963}},
        ]}});
        doc["nodes"][0]["extensions"] = json!({"KHR_lights_punctual": {"light": 0}});
    })
    .unwrap();
    assert_eq!(report.notes, ["tri: this light is stronger than a scene file holds; it is cooked at 1000000 W"]);
    let held = &report.index.lights[0];
    assert_eq!((held.power, held.range), ([ludus_scene::index::MAX_NUMBER; 3], fresco_3d::MAX_LIGHT_RANGE));
    assert!(held.valid() && held.cone[1] <= std::f32::consts::FRAC_PI_2, "{held:?}");

    // A watt over what a file holds is held too and said, and the game
    // it cooks to opens; at the most itself nothing is said.
    let watts = |watts: f32| {
        let name = format!("at-{watts}");
        let report = lit(&name, &|doc| {
            doc["extensions"] = json!({"KHR_lights_punctual": {"lights": [
                {"type": "point", "intensity": f64::from(watts) * 683.0 / (4.0 * std::f64::consts::PI), "range": 5.0},
            ]}});
            doc["nodes"][0]["extensions"] = json!({"KHR_lights_punctual": {"light": 0}});
        })
        .unwrap();
        let read = Index::decode(&std::fs::read(dir.0.join(&name).join("out/scene.ludus")).unwrap()).unwrap();
        assert_eq!(read.lights, report.index.lights);
        (read.lights[0].power[0], report.notes.len())
    };
    let (kept, notes) = watts(999_000.0);
    assert!((kept - 999_000.0).abs() < 10.0 && notes == 0, "{kept} {notes}");
    assert_eq!(watts(1_000_001.5), (1e6, 1));

    // A spot named in its node's extras casts shadows: four of a scene,
    // the fifth by name none; a wide one and a light that is no spot
    // are refused.
    let casting = |lights: Value, count: usize| {
        lit(&format!("casting-{count}-{}", lights.to_string().len()), &|doc| {
            doc["extensions"] = json!({"KHR_lights_punctual": {"lights": lights}});
            let nodes: Vec<Value> = (0..count)
                .map(|n| json!({"name": format!("s{n}"), "translation": [n, 2, 0], "extras": {"ludus": {"shadow": true}},
                                "extensions": {"KHR_lights_punctual": {"light": 0}}}))
                .collect();
            doc["scenes"][0]["nodes"] = json!((0..=nodes.len()).collect::<Vec<_>>());
            doc["nodes"].as_array_mut().unwrap().extend(nodes);
        })
    };
    let narrow = json!([{"type": "spot", "intensity": 100.0, "range": 4.0, "spot": {"outerConeAngle": 0.7}}]);
    let report = casting(narrow, 5).unwrap();
    assert_eq!(report.index.lights.iter().map(|light| light.shadow).collect::<Vec<_>>(), [1, 1, 1, 1, 0]);
    assert_eq!(report.notes, ["s4: a scene holds 4 spots that cast shadows; this one casts none"]);
    let why = casting(json!([{"type": "spot", "intensity": 100.0, "range": 4.0, "spot": {"outerConeAngle": 1.3}}]), 1).unwrap_err().to_string();
    assert!(why.contains("a cone of at most 1.2 radians"), "{why}");
    let why = casting(json!([{"type": "point", "intensity": 100.0, "range": 4.0}]), 1).unwrap_err().to_string();
    assert!(why.contains("only a spot light casts shadows"), "{why}");
    let why = lit("half-a-body", &|doc| doc["nodes"][0]["extras"] = json!({"ludus": {"body": "fixed"}})).unwrap_err().to_string();
    assert!(why.contains("a body and a shape together"), "{why}");

    // One light more than a scene holds is left out by name.
    let report = lit("many", &|doc| {
        doc["extensions"] = json!({"KHR_lights_punctual": {"lights": [{"type": "point", "intensity": 100.0, "range": 2.0}]}});
        let nodes: Vec<Value> = (0..=fresco_3d::MAX_LIGHTS)
            .map(|n| json!({"translation": [n, 0, 0], "extensions": {"KHR_lights_punctual": {"light": 0}}}))
            .collect();
        doc["scenes"][0]["nodes"] = json!((0..=nodes.len()).collect::<Vec<_>>());
        doc["nodes"].as_array_mut().unwrap().extend(nodes);
    })
    .unwrap();
    assert_eq!(report.index.lights.len(), fresco_3d::MAX_LIGHTS);
    assert_eq!(report.notes.len(), 1);
    assert!(report.notes[0].ends_with("a scene holds 256 lights; this light is left out"), "{:?}", report.notes);
}

/// One opaque white texel, as a PNG.
const TEXEL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[test]
fn every_material_cooks_to_its_finish_by_gltfs_defaults_and_within_range() {
    use ludus_scene::index::Finish;
    let dir = Dir::new("finish");
    let mut n = 0;
    let mut attempt = |edit: &dyn Fn(&mut Value)| {
        n += 1;
        let at = dir.0.join(n.to_string());
        cook(&triangle(&at, |doc| edit(doc)), &at.join("out"), &Options::default())
    };
    let plain = Finish {
        material: 0,
        metallic: 1.0,
        roughness: 1.0,
        measures: None,
        normal: None,
        normal_scale: 1.0,
        occlusion: None,
        occlusion_strength: 1.0,
        emissive: [0.0; 3],
        emissive_texture: None,
        opacity: 1.0,
        alpha: ludus_scene::index::Alpha::Opaque,
    };
    // The helper's material says only that it is no metal.
    let report = attempt(&|_| {}).unwrap();
    assert_eq!(report.index.finishes, [Finish { metallic: 0.0, ..plain }]);
    // A material that says nothing is glTF's: all metal, all rough.
    let report = attempt(&|doc| doc["materials"][0] = json!({"doubleSided": true})).unwrap();
    assert_eq!(report.index.finishes, [plain]);
    // Its numbers as written, and brought into range where the file
    // strays from glTF's.
    let report = attempt(&|doc| {
        doc["materials"][0] = json!({"doubleSided": true, "emissiveFactor": [1, 0.25, 0],
            "pbrMetallicRoughness": {"metallicFactor": 0.5, "roughnessFactor": 0.25}});
    })
    .unwrap();
    assert_eq!(report.index.finishes, [Finish { metallic: 0.5, roughness: 0.25, emissive: [1.0, 0.25, 0.0], ..plain }]);

    // How its alpha is read: glTF's three modes, the cutoff a half
    // where the file gives none, and an opaque material's alpha not read
    // at all.
    use ludus_scene::index::Alpha;
    let mut alpha = |mode: Value, factor: f32| {
        let mut material = json!({"doubleSided": true, "pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, factor]}});
        for (key, value) in mode.as_object().unwrap() {
            material[key] = value.clone();
        }
        let report = attempt(&|doc| doc["materials"][0] = material.clone()).unwrap();
        assert!(report.notes.is_empty(), "{:?}", report.notes);
        let finish = report.index.finishes[0];
        // The alpha survives the index's own bytes.
        let again = ludus_scene::index::Index::decode(&report.index.encode().unwrap()).unwrap();
        assert_eq!(again.finishes, report.index.finishes);
        (finish.opacity, finish.alpha)
    };
    assert_eq!(alpha(json!({}), 0.25), (1.0, Alpha::Opaque));
    assert_eq!(alpha(json!({"alphaMode": "OPAQUE"}), 0.25), (1.0, Alpha::Opaque));
    assert_eq!(alpha(json!({"alphaMode": "BLEND"}), 0.25), (0.25, Alpha::Blended));
    assert_eq!(alpha(json!({"alphaMode": "MASK"}), 0.75), (0.75, Alpha::Cut(0.5)));
    assert_eq!(alpha(json!({"alphaMode": "MASK", "alphaCutoff": 0.9}), 1.0), (1.0, Alpha::Cut(0.9)));
    assert_eq!(alpha(json!({"alphaMode": "MASK", "alphaCutoff": 7.0}), 1.0), (1.0, Alpha::Cut(1.0)));

    // Every texture of a finish, each the file's one image: cooked once.
    let textured = |doc: &mut Value| {
        let mut bytes = Vec::new();
        for x in [0.0f32, 0., 1., 0., 0., 1.] {
            bytes.extend_from_slice(&x.to_le_bytes());
        }
        let uri = format!("data:application/octet-stream;base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes));
        doc["buffers"].as_array_mut().unwrap().push(json!({"uri": uri, "byteLength": 24}));
        doc["bufferViews"].as_array_mut().unwrap().push(json!({"buffer": 1, "byteOffset": 0, "byteLength": 24}));
        doc["accessors"].as_array_mut().unwrap().push(json!({"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC2"}));
        doc["meshes"][0]["primitives"][0]["attributes"]["TEXCOORD_0"] = json!(1);
        doc["images"] = json!([{"uri": TEXEL}]);
        doc["samplers"] = json!([{"wrapS": 10497, "wrapT": 10497}]);
        doc["textures"] = json!([{"source": 0, "sampler": 0}]);
        doc["materials"][0] = json!({"doubleSided": true,
            "normalTexture": {"index": 0, "scale": -0.5},
            "occlusionTexture": {"index": 0, "strength": 0.75},
            "emissiveTexture": {"index": 0}, "emissiveFactor": [1, 1, 1],
            "pbrMetallicRoughness": {"metallicRoughnessTexture": {"index": 0}}});
    };
    let report = attempt(&textured).unwrap();
    assert_eq!(report.index.textures.len(), 1);
    assert_eq!(
        report.index.finishes,
        [Finish {
            measures: Some(0),
            normal: Some(0),
            normal_scale: -0.5,
            occlusion: Some(0),
            occlusion_strength: 0.75,
            emissive: [1.0; 3],
            emissive_texture: Some(0),
            ..plain
        }]
    );
    assert!(report.notes.is_empty(), "{:?}", report.notes);

    let refused = |result: Result<ludus_cook::Report, ludus_cook::Error>| result.unwrap_err().to_string();
    // A texture of the finish on a mesh with no coordinates to read it at.
    let why = refused(attempt(&|doc| {
        textured(doc);
        doc["meshes"][0]["primitives"][0]["attributes"].as_object_mut().unwrap().remove("TEXCOORD_0");
    }));
    assert!(why.contains("its material has a texture and the mesh has no UVs"), "{why}");
    let why = refused(attempt(&|doc| {
        textured(doc);
        doc["materials"][0]["occlusionTexture"]["texCoord"] = json!(1);
    }));
    assert!(why.contains("its occlusion texture uses a second UV set"), "{why}");
    let why = refused(attempt(&|doc| {
        textured(doc);
        doc["materials"][0]["normalTexture"]["scale"] = json!(17);
    }));
    assert!(why.contains("its normal texture is scaled past 16"), "{why}");
    // A texture the file does not have: refused, by the reader or here.
    assert!(attempt(&|doc| {
        textured(doc);
        doc["materials"][0]["normalTexture"]["index"] = json!(3);
    })
    .is_err());
    // Numbers outside glTF's ranges never reach the index as written.
    for (factor, value) in [("metallicFactor", 5.0), ("roughnessFactor", -2.0)] {
        match attempt(&|doc| doc["materials"][0]["pbrMetallicRoughness"][factor] = json!(value)) {
            Ok(report) => {
                let finish = report.index.finishes[0];
                assert!((0.0..=1.0).contains(&finish.metallic) && (0.0..=1.0).contains(&finish.roughness), "{finish:?}");
            }
            Err(_) => {}
        }
    }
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

fn face(dir: &Path) -> PathBuf {
    let script = format!("{}/fixtures/make-face.py", env!("CARGO_MANIFEST_DIR"));
    let status = Command::new("python3").arg(script).arg(dir).status().expect("python3");
    assert!(status.success());
    dir.join("face.gltf")
}

#[test]
fn morph_targets_cook_to_the_vertices_they_move_with_names_weights_and_clips() {
    use fresco_3d::Targets;
    use ludus_scene::clip::{Clip, Mode, Path as Moves};
    let dir = Dir::new("face");
    let source = face(&dir.0);
    let report = cook(&source, &dir.0.join("out"), &Options::default()).unwrap();
    assert_eq!(report.notes, ["swell: cubic-spline keys are resampled 60 times a second, as straight runs"]);
    let index = &report.index;
    let blob = |hash: &[u8; 32]| {
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        let blob = std::fs::read(dir.0.join("out/assets").join(name)).unwrap();
        assert_eq!(aqueduct::cas::hash(&blob), *hash);
        blob
    };
    // Three nodes draw one mesh of two parts, each with its own targets.
    assert_eq!((index.geometries.len(), index.models.len()), (2, 6));
    let morphs = &index.morphs.morphs;
    assert_eq!(morphs.iter().map(|m| (m.geometry, m.names.join(" "))).collect::<Vec<_>>(), [
        (0, "smile puff".to_owned()),
        (1, "smile puff".to_owned())
    ]);
    // The mesh's weights where a node has none of its own.
    let standing: Vec<_> = index.morphs.standing.iter().map(|(at, w)| (index.models[*at as usize].name.as_str(), w.as_slice())).collect();
    let (rest, own) = (&[0.0, 0.25][..], &[1.0, 0.0][..]);
    assert_eq!(standing, [("calm", rest), ("calm", rest), ("merry", own), ("merry", own), ("talker", rest), ("talker", rest)]);

    let skin = Targets::from_cooked(&blob(&morphs[0].targets), morphs[0].targets).unwrap();
    assert_eq!((skin.vertices, skin.normals, skin.targets.len()), (21 * 21, true, 2));
    // The smile moves the six rows below -0.2 but for the middle column.
    let smile = &skin.targets[0];
    assert_eq!(smile.vertices.len(), 6 * 20);
    assert!(smile.vertices.iter().all(|v| v / 21 < 6 && v % 21 != 10));
    assert!(close(&smile.positions[0], &[0.0, 0.2, 0.0]), "{:?}", smile.positions[0]);
    assert!(smile.normals.iter().all(|n| *n == [0.0; 3]));
    // The puff moves all but the edge, by 0.3 in the middle; the edge's
    // normals lean though it stays, but for its corners.
    let puff = &skin.targets[1];
    assert_eq!(puff.vertices.len(), 21 * 21 - 4);
    let at = |x: u32, y: u32| puff.vertices.iter().position(|v| *v == y * 21 + x).unwrap();
    assert!(close(&puff.positions[at(10, 10)], &[0.0, 0.0, 0.3]));
    assert!(close(&puff.positions[at(0, 10)], &[0.0; 3]) && close(&puff.normals[at(0, 10)], &[-1.2, 0.0, 0.0]));
    // x = 0.25, y = 0: 0.3 (1 - 1/4), and 2.4 x 0.25.
    assert!(close(&puff.positions[at(15, 10)], &[0.0, 0.0, 0.225]) && close(&puff.normals[at(15, 10)], &[0.6, 0.0, 0.0]));

    let plate = Targets::from_cooked(&blob(&morphs[1].targets), morphs[1].targets).unwrap();
    assert_eq!((plate.vertices, plate.normals), (4, false));
    assert_eq!((plate.targets[0].vertices.len(), plate.targets[1].vertices.as_slice()), (0, &[2, 3][..]));

    // Each part has its clip of the two animations: the same bytes.
    let clips: Vec<_> = index.morphs.clips.iter().map(|c| (c.name.as_str(), c.morph)).collect();
    assert_eq!(clips, [("talk", 0), ("talk", 1), ("swell", 0), ("swell", 1)]);
    assert_eq!(index.morphs.clips[0].hash, index.morphs.clips[1].hash);
    let talk = Clip::decode(&blob(&index.morphs.clips[0].hash)).unwrap();
    assert_eq!((talk.joints, talk.duration, talk.tracks.len()), (2, 2.0, 2));
    let tracks: Vec<_> = talk.tracks.iter().map(|t| (t.joint, t.path, t.mode, t.values.as_slice())).collect();
    assert_eq!(tracks, [
        (0, Moves::Weight, Mode::Linear, &[0.0, 1.0, 0.0][..]),
        (1, Moves::Weight, Mode::Linear, &[0.25; 3][..])
    ]);
    // Level ends: 5/32 of the way at a quarter of the time.
    let swell = Clip::decode(&blob(&index.morphs.clips[2].hash)).unwrap();
    assert_eq!((swell.tracks[1].times.len(), swell.tracks[0].at(0.3)[0]), (31, 0.0));
    assert!((swell.tracks[1].at(0.125)[0] - 5.0 / 32.0).abs() < 5e-3);

    let mut n = 0;
    let mut attempt = |edit: &dyn Fn(&mut Value)| {
        n += 1;
        let at = dir.0.join(n.to_string());
        std::fs::create_dir(&at).unwrap();
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&source).unwrap()).unwrap();
        edit(&mut doc);
        std::fs::write(at.join("face.gltf"), serde_json::to_vec(&doc).unwrap()).unwrap();
        cook(&at.join("face.gltf"), &at.join("out"), &Options::default()).map_err(|e| e.to_string())
    };
    // A mesh whose targets have no names is cooked, and its models without
    // weights of their own stand at none.
    let plain = attempt(&|doc| {
        doc["meshes"][0].as_object_mut().unwrap().remove("extras");
        doc["meshes"][0].as_object_mut().unwrap().remove("weights");
    })
    .unwrap()
    .index;
    assert_eq!(plain.morphs.morphs[0].names, ["", ""]);
    assert_eq!(plain.morphs.standing.len(), 2);
    // Two parts alike but for their targets stay two geometries.
    let alike = attempt(&|doc| {
        let mut twin = doc["meshes"][0]["primitives"][0].clone();
        twin["targets"].as_array_mut().unwrap().reverse();
        doc["meshes"][0]["primitives"][1] = twin;
    })
    .unwrap()
    .index;
    assert_eq!(alike.geometries[0], alike.geometries[1]);
    assert_ne!(alike.morphs.morphs[0].targets, alike.morphs.morphs[1].targets);
    // Two nodes of one mesh, animated in two ways, are said to be.
    let two = attempt(&|doc| {
        let mut channel = doc["animations"][0]["channels"][0].clone();
        channel["target"]["node"] = json!(0);
        channel["sampler"] = json!(1);
        let input = doc["animations"][0]["samplers"][0]["input"].clone();
        let mut sampler = doc["animations"][0]["samplers"][0].clone();
        sampler["input"] = input;
        sampler["interpolation"] = json!("STEP");
        doc["animations"][0]["samplers"].as_array_mut().unwrap().push(sampler);
        doc["animations"][0]["channels"].as_array_mut().unwrap().push(channel);
    })
    .unwrap();
    assert!(two.notes.iter().any(|note| note.contains("talk: it weighs one mesh's targets in two ways")), "{:?}", two.notes);
    assert_eq!(two.index.morphs.clips.len(), 4);
    // A mesh without targets is weighed by nothing.
    let bare = attempt(&|doc| {
        for part in 0..2 {
            doc["meshes"][0]["primitives"][part].as_object_mut().unwrap().remove("targets");
        }
        doc["meshes"][0].as_object_mut().unwrap().remove("weights");
        doc["nodes"][1].as_object_mut().unwrap().remove("weights");
    })
    .unwrap();
    assert_eq!(bare.index.morphs, Default::default());
    assert!(bare.notes[0].contains("talk: it weighs the morph targets of talker, of which none are cooked"), "{:?}", bare.notes);

    type Edit<'a> = (&'a str, &'a dyn Fn(&mut Value));
    let refused: [Edit; 5] = [
        ("calm: it has 2 morph targets and 3 weights", &|doc| doc["meshes"][0]["weights"] = json!([0, 0, 0])),
        ("merry: a morph target's weight is at most 16", &|doc| doc["nodes"][1]["weights"] = json!([17, 0])),
        ("calm: the parts of its mesh have different numbers of morph targets", &|doc| {
            doc["meshes"][0]["primitives"][1]["targets"].as_array_mut().unwrap().pop();
        }),
        ("calm: morph target 0 and its positions differ in length", &|doc| {
            let other = doc["meshes"][0]["primitives"][1]["targets"][0].clone();
            doc["meshes"][0]["primitives"][0]["targets"][0] = other;
        }),
        ("talk: a channel's keys and values differ in number", &|doc| {
            let other = doc["animations"][1]["samplers"][0]["input"].clone();
            doc["animations"][0]["samplers"][0]["input"] = other;
        }),
    ];
    for (says, edit) in refused {
        let why = attempt(edit).err().unwrap_or_default();
        assert!(why.contains(says), "{says}: {why}");
    }
}

/// A triangle whose material is drawn by the surface function `surface`,
/// written beside it as `look.glsl`, with `own` as its numbers.
fn looked(dir: &Path, surface: &str, own: Value) -> PathBuf {
    let path = triangle(dir, |doc| {
        doc["materials"][0]["extras"] = json!({"ludus": {"stage": "look.glsl", "own": own}});
    });
    std::fs::write(dir.join("look.glsl"), surface).unwrap();
    path
}

#[test]
fn a_materials_surface_function_cooks_to_a_stage_a_worker_admits() {
    let dir = Dir::new("stage");
    let toon = std::fs::read_to_string(format!("{}/fixtures/toon.surface.glsl", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let out = dir.0.join("out");
    let report = cook(&looked(&dir.0, &toon, json!([3, 1.2, 0, 0, 0.1, 0.1, 0.5])), &out, &Options::default()).unwrap();
    assert_eq!((report.stages, report.index.looks.len()), (1, 1));
    let look = report.index.looks[0];
    assert_eq!(look.material, 0);
    let mut own = [0.0f32; 16];
    own[..7].copy_from_slice(&[3., 1.2, 0., 0., 0.1, 0.1, 0.5]);
    assert_eq!(look.own, own);
    // The stage is in the bundle under its hash, it is what a worker
    // admits, and the index on disk names it.
    let name: String = look.stage.iter().map(|b| format!("{b:02x}")).collect();
    let stage = std::fs::read(out.join("assets").join(name)).unwrap();
    assert_eq!(report.stage_bytes, stage.len() as u64);
    fresco_3d::admit_stage(&stage).unwrap();
    let index = Index::decode(&std::fs::read(out.join("scene.ludus")).unwrap()).unwrap();
    assert_eq!(index.looks, report.index.looks);
    // Nothing of the build is left in the bundle.
    assert!(!out.join("stage.tmp").exists());
    assert_eq!(std::fs::read_dir(out.join("assets")).unwrap().count(), 2);

    // The yard with its toon ball: the red material alone has the look.
    let yard_dir = Dir::new("stage-yard");
    let script = format!("{}/fixtures/make-yard.py", env!("CARGO_MANIFEST_DIR"));
    assert!(Command::new("python3").arg(script).arg(&yard_dir.0).arg("--toon").status().unwrap().success());
    let report = cook(&yard_dir.0.join("yard.gltf"), &yard_dir.0.join("out"), &Options::default()).unwrap();
    assert_eq!(report.index.looks.len(), 1);
    let ball = report.index.models.iter().find(|m| m.name == "ball").unwrap();
    assert_eq!(report.index.looks[0].material, ball.material);
    assert_eq!(report.index.materials[ball.material as usize].base_colour, [0.8, 0.1, 0.1]);
    // The same function, the same stage.
    assert_eq!(report.index.looks[0].stage, look.stage);

    // What cannot be a stage is refused, and the cook says why in the
    // title's own terms.
    let refused = |tag: &str, surface: &str, own: Value, options: &Options| {
        let dir = Dir::new(tag);
        let said = cook(&looked(&dir.0, surface, own), &dir.0.join("out"), options).unwrap_err().to_string();
        assert!(!dir.0.join("out/stage.tmp").exists(), "{tag}: the build was left behind");
        said
    };
    let plain = Options::default();
    // A mistake on the function's second line is reported there.
    let said = refused("stage-typo", "vec3 surface(Surface s, vec4 own[4]) {\n    return s.bas;\n}\n", json!([]), &plain);
    assert!(said.contains("look.glsl: it does not compile") && said.contains(":2:"), "{said}");
    let looping = "vec3 surface(Surface s, vec4 own[4]) {\n    vec3 c = s.base;\n    for (int i = 0; i < 4; i++) c *= 0.9;\n    return c;\n}\n";
    let said = refused("stage-loop", looping, json!([]), &plain);
    assert!(said.ends_with("look.glsl: no worker would run it: stage: a loop"), "{said}");
    let discarding = "vec3 surface(Surface s, vec4 own[4]) {\n    if (s.uv.x > 0.5) discard;\n    return s.base;\n}\n";
    let said = refused("stage-discard", discarding, json!([]), &plain);
    assert!(said.ends_with("no worker would run it: stage: a discard"), "{said}");
    let reaching = "layout(set = 2, binding = 0) uniform sampler2D other;\nvec3 surface(Surface s, vec4 own[4]) {\n    return texture(other, s.uv).rgb;\n}\n";
    let said = refused("stage-reach", reaching, json!([]), &plain);
    assert!(said.contains("no worker would run it: stage: "), "{said}");
    let said = refused("stage-many", &toon, json!([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]), &plain);
    assert!(said.ends_with("a stage reads at most sixteen numbers, each a finite one"), "{said}");
    let lacking = Options { glslang: "/nonexistent/glslangValidator".into(), ..Options::default() };
    let said = refused("stage-tool", &toon, json!([]), &lacking);
    assert!(said.contains("/nonexistent/glslangValidator"), "{said}");
    // A function elsewhere than beside the scene is not read.
    let dir = Dir::new("stage-away");
    let path = triangle(&dir.0, |doc| doc["materials"][0]["extras"] = json!({"ludus": {"stage": "../look.glsl"}}));
    let said = cook(&path, &dir.0.join("out"), &plain).unwrap_err().to_string();
    assert!(said.contains("a path must stay inside the scene's directory"), "{said}");
}

#[test]
fn a_stage_built_with_the_optimiser_is_admitted_too() {
    // What a title can write with branches, a helper and a ternary, built
    // as the cooker builds it and again with glslang's optimiser on: the
    // worker's check takes both.
    let surface = "\
float band(float x, float steps) {
    return floor(x * steps) / steps;
}
vec3 surface(Surface s, vec4 own[4]) {
    float b = dot(s.light, vec3(0.2126, 0.7152, 0.0722));
    vec3 c = s.base;
    if (b > own[0].y) {
        c *= own[1].rgb;
    } else if (s.uv.x > 0.5) {
        c = mix(c, own[2].rgb, band(b, max(own[0].x, 1.0)));
    }
    float rim = s.normal.y > 0.0 ? own[3].x : own[3].y;
    return c * (b + rim);
}
";
    let dir = Dir::new("stage-optimised");
    let system = std::fs::read_to_string(format!("{}/../ludus-render/shaders/scene.frag", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let source = dir.0.join("stage.frag");
    std::fs::write(&source, format!("{system}\n#line 1\n{surface}")).unwrap();
    let mut sizes = Vec::new();
    for optimise in [None, Some("-Os")] {
        let module = dir.0.join("stage.spv");
        let mut build = Command::new("glslangValidator");
        build.args(["--quiet", "-V", "--target-env", "vulkan1.0", "-DSURFACE"]);
        build.args(optimise);
        assert!(build.arg("-o").arg(&module).arg(&source).status().unwrap().success());
        let bytes = std::fs::read(&module).unwrap();
        let words = fresco_3d::admit_stage(&bytes).unwrap_or_else(|why| panic!("{optimise:?}: {why}"));
        sizes.push(words.len());
    }
    // The optimiser did rewrite it.
    assert!(sizes[1] < sizes[0], "{sizes:?}");
    println!("a branching stage: {} words plain, {} optimised", sizes[0], sizes[1]);
}
