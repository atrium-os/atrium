//! A level cooked from text (`cook_level`), against the same scene cooked
//! from glTF and against placements worked by hand.
//! Needs python3 for the fixture writers and glslang for the toon ball.

use std::path::{Path, PathBuf};
use std::process::Command;

use glam::{EulerRot, Mat4, Quat, Vec3};
use ludus_cook::{cook, cook_level, Options, Report};
use ludus_scene::clip::{self, Clip};
use ludus_scene::index::{Alpha, Body, Index, Setting, Shape};

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ludus-level-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(maker: &str, out: &Path, more: &[&str]) {
    let maker = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(maker);
    assert!(Command::new("python3").arg(maker).arg(out).args(more).status().unwrap().success());
}

/// Cook the level `text`, put beside the files in `dir`.
fn level(dir: &Dir, name: &str, text: &str) -> Result<Report, String> {
    let source = dir.0.join("src").join(format!("{name}.toml"));
    std::fs::write(&source, text).unwrap();
    let out = dir.0.join(name);
    let report = cook_level(&source, &out, &Options::default()).map_err(|e| e.to_string())?;
    let index = Index::decode(&std::fs::read(out.join("scene.ludus")).unwrap()).unwrap();
    assert_eq!(index, report.index);
    Ok(report)
}

#[track_caller]
fn close(what: &str, a: &[f32], b: &[f32]) {
    assert!(a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() < 2e-5 * b.abs().max(1.0)), "{what}: {a:?} {b:?}");
}
/// Either sign of a quaternion is the same turn.
#[track_caller]
fn same_turn(what: &str, a: [f32; 4], b: [f32; 4]) {
    let dot: f32 = a.iter().zip(&b).map(|(a, b)| a * b).sum();
    close(what, &a.map(|x| x * dot.signum()), &b);
}

#[test]
fn the_yard_written_as_a_level_cooks_to_the_scene_its_gltf_cooks_to() {
    let dir = Dir::new("yard");
    fixture("make-yard.py", &dir.0.join("src"), &["--fountain", "--toon", "--lit"]);
    let gltf = cook(&dir.0.join("src/yard.gltf"), &dir.0.join("gltf"), &Options::default()).unwrap().index;
    let made = level(&dir, "level", include_str!("../fixtures/yard.toml")).unwrap();
    assert_eq!(made.notes, Vec::<String>::new());
    let level = made.index;

    // Everything named, by its bytes or in its order, is the same exactly.
    assert_eq!(level.geometries, gltf.geometries);
    assert_eq!(level.textures, gltf.textures);
    assert_eq!(level.materials, gltf.materials);
    assert_eq!(level.finishes, gltf.finishes);
    assert_eq!(level.looks, gltf.looks);
    assert_eq!(level.looks.len(), 1, "the toon ball");
    assert_eq!((level.skins.len(), level.clips.len(), level.environment), (0, 0, gltf.environment));
    assert_eq!(level.models.len(), gltf.models.len());
    for (a, b) in level.models.iter().zip(&gltf.models) {
        let what = b.name.as_str();
        assert_eq!((&a.name, a.geometry, a.material, a.body, a.shape), (&b.name, b.geometry, b.material, b.body, b.shape));
        close(what, &a.translation, &b.translation);
        close(what, &a.scale, &b.scale);
        same_turn(what, a.rotation, b.rotation);
    }
    let (a, b) = (level.camera.unwrap(), gltf.camera.unwrap());
    close("view", &a.origin, &b.origin);
    same_turn("view", a.rotation, b.rotation);
    close("view", &[a.field_of_view, a.aspect], &[b.field_of_view, b.aspect]);
    let (a, b) = (level.sun.unwrap(), gltf.sun.unwrap());
    close("sun", &a.direction, &b.direction);
    close("sun", &a.irradiance, &b.irradiance);
    assert_eq!((level.lights.len(), gltf.lights.len()), (2, 2));
    for (a, b) in level.lights.iter().zip(&gltf.lights) {
        close("light", &a.position, &b.position);
        close("light", &a.power, &b.power);
        close("light", &a.direction, &b.direction);
        close("light", &[a.range, a.cone[0], a.cone[1]], &[b.range, b.cone[0], b.cone[1]]);
        assert_eq!((a.spot, a.shadow), (b.spot, b.shadow));
    }

    // What glTF has no word for.
    assert!(gltf.settings.is_empty());
    let want = [
        ("night", Setting::Flag(false)),
        ("par", Setting::Number(45.0)),
        ("push", Setting::Number(0.05)),
        ("start", Setting::Numbers(vec![0.0, 3.0, 0.0])),
        ("title", Setting::Text("The yard".into())),
    ];
    assert_eq!(level.settings, want.map(|(name, value)| (name.to_owned(), value)));
}

#[test]
fn a_piece_brings_what_is_under_its_node_and_takes_the_levels_changes() {
    let dir = Dir::new("pieces");
    fixture("make-yard.py", &dir.0.join("src"), &["--toon"]);
    let index = level(
        &dir,
        "level",
        r#"
format = 1
[[piece]]
name = "pile"
file = "yard.gltf"
node = "stack"
at = [1, 2, 3]
turn = [0, 90, 0]
scale = [2, 1, 1]
[[piece]]
name = "green"
file = "yard.gltf"
node = "crate-a"
materials.orange = { colour = [0.1, 0.8, 0.2], roughness = 0.25 }
[[piece]]
name = "ghost"
file = "yard.gltf"
node = "crate-a"
body = "none"
materials.orange = { colour = [0.1, 0.8, 0.2], roughness = 0.25 }
[[piece]]
name = "ball"
file = "yard.gltf"
node = "ball"
materials.red = { own = [5] }
"#,
    )
    .unwrap()
    .index;
    let names: Vec<&str> = index.models.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["pile/crate-b", "green", "ghost", "ball"]);
    // The stack is 0.75 of its size in its file and holds a crate of 0.5;
    // the level doubles x, turns it a quarter about y and puts it down.
    let pile = &index.models[0];
    close("pile", &pile.translation, &[1., 2., 3.]);
    close("pile", &pile.scale, &[0.75, 0.375, 0.375]);
    same_turn("pile", pile.rotation, [0., 0.5f32.sqrt(), 0., 0.5f32.sqrt()]);
    assert_eq!(pile.body, Body::Dynamic, "the file's extras say so");

    // Two pieces with the same change share its material; the rest of the
    // finish is the file's.
    let (green, ghost) = (&index.models[1], &index.models[2]);
    assert_eq!((green.body, ghost.body, ghost.shape), (Body::Dynamic, Body::None, Shape::None));
    assert_eq!(green.material, ghost.material);
    assert_ne!(green.material, pile.material);
    assert_eq!(index.materials[green.material as usize].base_colour, [0.1, 0.8, 0.2]);
    let finish = index.finishes.iter().find(|f| f.material == green.material).unwrap();
    assert_eq!((finish.roughness, finish.metallic, finish.alpha), (0.25, 0.0, Alpha::Opaque));
    let mut own = [0.0; 16];
    own[0] = 5.0;
    assert_eq!(index.looks[0].own, own, "the level's numbers in the place of the file's");
}

/// The clip `name` moves, read back from what was cooked.
fn clip(out: &Path, index: &Index, skin: u32, name: &str) -> Clip {
    let clip = index.clips.iter().find(|c| c.skin == skin && c.name == name).unwrap();
    let file: String = clip.hash.iter().map(|b| format!("{b:02x}")).collect();
    Clip::decode(&std::fs::read(out.join("assets").join(file)).unwrap()).unwrap()
}

#[test]
fn a_skeleton_stands_where_its_piece_is_put_and_its_clips_move_it_there() {
    let dir = Dir::new("arm");
    fixture("make-arm.py", &dir.0.join("src"), &[]);
    let gltf = cook(&dir.0.join("src/arm.gltf"), &dir.0.join("gltf"), &Options::default()).unwrap().index;
    let made = level(
        &dir,
        "level",
        "format = 1\n[[piece]]\nname = \"here\"\nfile = \"arm.gltf\"\n\
         [[piece]]\nname = \"there\"\nfile = \"arm.gltf\"\nat = [5, 0, -2]\nturn = [10, 90, 20]\nscale = 2\n",
    )
    .unwrap()
    .index;
    // The first is the file's own scene, but for its name.
    assert_eq!(made.geometries, gltf.geometries, "both draw the one mesh");
    assert_eq!((made.skins.len(), made.models.len()), (2, 2));
    assert_eq!(made.skins[0], gltf.skins[0]);
    assert_eq!((made.models[0].name.as_str(), made.models[1].name.as_str()), ("here/arm", "there/arm"));
    assert_eq!((made.models[0].skin, made.models[1].skin), (Some(0), Some(1)));

    let put = Mat4::from_scale_rotation_translation(
        Vec3::splat(2.0),
        Quat::from_euler(EulerRot::YXZ, 90f32.to_radians(), 10f32.to_radians(), 20f32.to_radians()),
        Vec3::new(5., 0., -2.),
    );
    for (a, b) in made.skins[1].joints.iter().zip(&gltf.skins[0].joints) {
        let rest = Mat4::from_scale_rotation_translation(b.scale.into(), Quat::from_array(b.rotation), b.translation.into());
        let want = if b.parent.is_none() { put * rest } else { rest };
        let got = Mat4::from_scale_rotation_translation(a.scale.into(), Quat::from_array(a.rotation), a.translation.into());
        close(&b.name, &got.to_cols_array(), &want.to_cols_array());
        assert_eq!((&a.name, a.parent, a.inverse_bind), (&b.name, b.parent, b.inverse_bind));
    }
    // The shoulder has no joint above it: its keys are places in the
    // level. The others' are relative to a joint and stay as they were.
    let (was, is) = (clip(&dir.0.join("gltf"), &gltf, 0, "wave"), clip(&dir.0.join("level"), &made, 1, "wave"));
    assert_eq!(clip(&dir.0.join("level"), &made, 0, "wave"), was);
    assert_eq!(was.tracks.len(), is.tracks.len());
    let mut moved = 0;
    for (was, is) in was.tracks.iter().zip(&is.tracks) {
        assert_eq!((was.joint, was.path, &was.times), (is.joint, is.path, &is.times));
        if gltf.skins[0].joints[usize::from(was.joint)].parent.is_some() {
            assert_eq!(was.values, is.values);
        } else {
            assert_eq!(was.path, clip::Path::Translation);
            moved += 1;
            for (was, is) in was.values.chunks_exact(3).zip(is.values.chunks_exact(3)) {
                close("a key", is, &put.transform_point3(Vec3::from_slice(was)).to_array());
            }
        }
    }
    assert_eq!(moved, 1, "the shoulder rises");
}

#[test]
fn a_level_that_asks_for_what_is_not_there_is_refused_by_name() {
    let dir = Dir::new("refused");
    fixture("make-yard.py", &dir.0.join("src"), &["--figure", "--toon"]);
    let piece = |rest: &str| format!("format = 1\n[[piece]]\nname = \"p\"\nfile = \"yard.gltf\"\n{rest}");
    let light = "[[light]]\nat = [0, 1, 0]\npower = [1, 1, 1]\nrange = 5\n";
    let many: String = (0..=fresco_3d::MAX_LIGHTS).map(|i| format!("{light}name = \"l{i}\"\n")).collect();
    let spots: String = (0..5)
        .map(|i| format!("{light}name = \"l{i}\"\nspot = {{ towards = [0, -1, 0], cone = [10, 20], shadow = true }}\n"))
        .collect();
    for (at, (text, says)) in [
        (piece("node = \"crate\""), "piece \"p\": yard.gltf has no node \"crate\""),
        (piece("node = \"post\"\nmaterials.blu = { roughness = 0.5 }"), "piece \"p\": nothing in it has a material \"blu\""),
        (piece("node = \"post\"\nmaterials.blue = { opacity = 0.5 }"), "opaque in its file"),
        (piece("node = \"post\"\nmaterials.blue = { own = [1] }"), "no surface stage draws it"),
        (piece("node = \"ball\"\nmaterials.red = { roughness = 0.5 }"), "a surface stage draws it"),
        (piece("node = \"camera\"\nbody = \"fixed\"\nshape = \"box\""), "a body needs a mesh"),
        (piece("node = \"ball\"\nscale = [1, 2, 1]"), "a ball needs the same scale"),
        (piece("node = \"ramp\"\nscale = [1, 1, 9]"), "shears"),
        // The mesh stands beside its skeleton, not over it.
        (piece("node = \"waver\""), "stands outside the piece"),
        ("format = 1\n[[piece]]\nname = \"p\"\nfile = \"none.gltf\"\n".to_owned(), "piece \"p\""),
        (format!("format = 1\n{many}"), "a scene holds 256 lights"),
        (format!("format = 1\n{spots}"), "a scene holds 4 spots"),
        ("format = 1\n[view]\nat = [0, 0, 0]\n".to_owned(), "look_at"),
    ]
    .into_iter()
    .enumerate()
    {
        let why = level(&dir, &format!("r{at}"), &text).map(|_| ()).expect_err(says);
        assert!(why.contains(says), "{says}: {why}");
    }
    // A file's own camera and sun are left out, and named.
    let report = level(&dir, "whole", &piece("")).unwrap();
    assert!(report.index.camera.is_none() && report.index.sun.is_none());
    let left = ["p/camera: the view is the level's", "p/sun: the sun is the level's"];
    assert!(left.iter().all(|left| report.notes.iter().any(|note| note.starts_with(left))), "{:?}", report.notes);
    assert_eq!(report.index.clips.len(), 1);
}

#[test]
fn a_view_straight_down_has_a_top_and_looks_where_it_says() {
    let dir = Dir::new("view");
    std::fs::create_dir_all(dir.0.join("src")).unwrap();
    for (at, (from, to)) in [([1., 5., 2.], [1., 0., 2.]), ([1., 0., 2.], [1., 5., 2.]), ([3., 1., 4.], [-2., 2., 9.])]
        .into_iter()
        .enumerate()
    {
        let text = format!("format = 1\n[view]\nat = {from:?}\nlook_at = {to:?}\n");
        let camera = level(&dir, &format!("v{at}"), &text).unwrap().index.camera.unwrap();
        let ahead = Quat::from_array(camera.rotation) * Vec3::NEG_Z;
        close("ahead", &ahead.to_array(), &(Vec3::from(to) - Vec3::from(from)).normalize().to_array());
    }
}
