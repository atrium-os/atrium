//! What a project's glTF files are said to have (`art`), against what
//! cooks from them.

use std::path::{Path, PathBuf};
use std::process::Command;

use glam::{Mat4, Vec3};
use ludus_cook::{art, cook_level, Options};
use ludus_scene::index::Index;

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ludus-art-{}-{name}", std::process::id()));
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

/// The box round what a cooked level draws.
fn drawn(out: &Path, index: &Index) -> (Vec3, Vec3) {
    let mut all = (Vec3::INFINITY, Vec3::NEG_INFINITY);
    for model in &index.models {
        let hash: String = index.geometries[model.geometry as usize].iter().map(|b| format!("{b:02x}")).collect();
        let cooked = std::fs::read(out.join("assets").join(hash)).unwrap();
        let vertices = u32::from_le_bytes(cooked[12..16].try_into().unwrap()) as usize;
        let place = Mat4::from_scale_rotation_translation(model.scale.into(), glam::Quat::from_array(model.rotation), model.translation.into());
        for p in cooked[fresco_3d::COOKED_GEOMETRY_HEADER..][..vertices * 12].chunks_exact(12) {
            let x = |at: usize| f32::from_le_bytes(p[at..at + 4].try_into().unwrap());
            let at = place.transform_point3(Vec3::new(x(0), x(4), x(8)));
            all = (all.0.min(at), all.1.max(at));
        }
    }
    all
}

#[test]
fn every_node_a_project_is_said_to_have_cooks_as_a_piece_as_large_as_it_says() {
    let dir = Dir::new("sizes");
    for project in ["lamplighter", "sdk/templates/game"] {
        let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(project);
        for one in art(&project).unwrap() {
            assert_eq!(one.error, None);
            let nodes = one.nodes.iter().map(|node| (Some(&node.name), Some(node.size)));
            for (node, size) in nodes.chain([(None, one.size)]) {
                let node = node.map_or(String::new(), |name| format!("node = \"{name}\"\n"));
                std::fs::write(dir.0.join("level.toml"), format!("format = 1\n[[piece]]\nname = \"p\"\nfile = \"{}\"\n{node}", one.file)).unwrap();
                let out = dir.0.join("out");
                let _ = std::fs::remove_dir_all(&out);
                let report = cook_level(&dir.0.join("level.toml"), &out, &Options { beside: Some(project.clone()), ..Options::default() });
                let index = report.unwrap_or_else(|e| panic!("{} {node}: {e}", one.file)).index;
                // A figure's mesh stands where its joints have it.
                if index.skins.is_empty() {
                    let ((low, high), size) = (drawn(&out, &index), size.unwrap());
                    let off = (low - Vec3::from(size.low)).abs().max((high - Vec3::from(size.high)).abs()).max_element();
                    // A box round turned boxes can be larger than what is in them, never smaller.
                    let inside = low.cmpge(Vec3::from(size.low) - 1e-3).all() && high.cmple(Vec3::from(size.high) + 1e-3).all();
                    assert!(inside && (off < 1e-3 || !node.is_empty() || size.high[0] > 50.0), "{} {node}: {low} {high} is not {size:?}", one.file);
                }
            }
        }
    }
}

/// A box about the origin, without a buffer that is there.
fn gltf(nodes: &str, scene: &str) -> String {
    format!(
        "{{\"asset\":{{\"version\":\"2.0\"}},\"scene\":0,\"scenes\":[{{\"nodes\":[{scene}]}}],\"nodes\":[{nodes}],\
         \"meshes\":[{{\"primitives\":[{{\"attributes\":{{\"POSITION\":0}}}}]}}],\
         \"accessors\":[{{\"bufferView\":0,\"componentType\":5126,\"count\":3,\"type\":\"VEC3\",\"min\":[-1,0,-1],\"max\":[1,2,1]}}],\
         \"bufferViews\":[{{\"buffer\":0,\"byteLength\":36}}],\"buffers\":[{{\"byteLength\":36,\"uri\":\"not-there.bin\"}}]}}"
    )
}

#[test]
fn what_is_listed_is_what_a_level_can_name() {
    let dir = Dir::new("names");
    let put = |path: &str, text: &str| {
        let path = dir.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    // Two of one name, one of none, one with nothing to see, and a set of
    // parts that is moved and sized as a whole.
    let nodes = "{\"name\":\"set\",\"scale\":[2,2,2],\"translation\":[9,9,9],\"children\":[1,2,3]},{\"name\":\"left\",\"mesh\":0,\"translation\":[-3,0,0]},\
                 {\"name\":\"twin\",\"mesh\":0},{\"name\":\"twin\",\"mesh\":0},{\"mesh\":0},{\"name\":\"empty\"}";
    put("art/set.gltf", &gltf(nodes, "0,4,5"));
    put("art/deep/BAD.GLB", "not one");
    put("art/loop.gltf", &gltf("{\"name\":\"a\",\"mesh\":0,\"children\":[1]},{\"name\":\"b\",\"children\":[0]}", "0"));
    for not in [".hidden/a.gltf", "target/a.gltf", "assets/level/a.gltf", "bundle/a.gltf", "art/notes.txt", "art/back\\slash.gltf"] {
        put(not, "x");
    }
    std::os::unix::fs::symlink(dir.0.join("art/set.gltf"), dir.0.join("link.gltf")).unwrap();
    std::os::unix::fs::symlink("/", dir.0.join("all")).unwrap();
    let all = art(&dir.0).unwrap();
    assert_eq!(all.iter().map(|one| (one.file.as_str(), one.error.is_some())).collect::<Vec<_>>(), [("art/deep/BAD.GLB", true), ("art/loop.gltf", true), ("art/set.gltf", false)]);
    let set = &all[2];
    let nodes: Vec<_> = set.nodes.iter().map(|node| (node.name.as_str(), node.depth, node.size.low, node.size.high)).collect();
    // The set from its own origin at its own size, its part at its own.
    assert_eq!(nodes, [("set", 0, [-8.0, 0.0, -2.0], [2.0, 4.0, 2.0]), ("left", 1, [-1.0, 0.0, -1.0], [1.0, 2.0, 1.0])]);
    assert_eq!(set.size.map(|size| (size.low, size.high)), Some(([-1.0, 0.0, -1.0], [11.0, 13.0, 11.0])));

    // As the program says it.
    let said = Command::new(env!("CARGO_BIN_EXE_ludus-cook")).arg("--art").arg(&dir.0).output().unwrap();
    let said: serde_json::Value = serde_json::from_slice(&said.stdout).unwrap();
    assert_eq!(said[2]["nodes"][1], serde_json::json!({"name": "left", "depth": 1, "size": {"low": [-1.0, 0.0, -1.0], "high": [1.0, 2.0, 1.0]}}));
    assert!(!Command::new(env!("CARGO_BIN_EXE_ludus-cook")).arg("--art").arg(dir.0.join("none")).output().unwrap().status.success());
}

#[test]
fn a_figure_is_one_piece_and_its_parts_are_none() {
    let dir = Dir::new("figure");
    let maker = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/make-arm.py");
    let made = Command::new("python3").arg(maker).arg(dir.0.join("arm.gltf")).status().unwrap();
    assert!(made.success());
    // The arm's mesh has its joints beside it and not under it, so that no
    // node alone is the arm; all of the file is.
    let arm = &art(&dir.0).unwrap()[0];
    assert_eq!((&arm.error, arm.nodes.len(), arm.size.is_some()), (&None, 0, true));
    // Lamplighter's has its own under it, and is one piece.
    let game = art(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../lamplighter")).unwrap();
    let figure = game.iter().find(|one| one.file == "art/figure.gltf").unwrap();
    assert_eq!(figure.nodes.iter().map(|node| node.name.as_str()).collect::<Vec<_>>(), ["figure"]);
}
