//! What a project has to build its levels from: its glTF files, and the
//! nodes of each that a piece of a level can be, for an editor to offer
//! (docs/spec/ludus.md §9.52). Nothing is cooked, and no file's buffers are
//! read: how large a mesh is, a glTF says beside its positions.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use glam::{Mat4, Vec3};
use serde::Serialize;

use crate::{read, shown, Error, Result, MAX_DEPTH};

/// The most files that are listed, and how many entries of how many
/// folders in one another are gone through for them.
const MAX_FILES: usize = 256;
const MAX_ENTRIES: usize = 20_000;
const MAX_FOLDERS: usize = 8;
/// The most nodes that are listed of a file, and that one may have to be
/// gone through.
const MAX_LISTED: usize = 512;
const MAX_NODES: usize = 16_384;
/// The longest name of a node, in bytes, and the longest path of a file.
const MAX_NAME: usize = 256;
const MAX_PATH: usize = 1024;

/// A box about the origin of a piece that is placed at nought.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Size {
    pub low: [f32; 3],
    pub high: [f32; 3],
}

/// A node that a piece can be.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Node {
    pub name: String,
    /// How many listed ones it stands under.
    pub depth: usize,
    pub size: Size,
}

/// A glTF file of the project.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Art {
    /// As a level names it, from the project's folder.
    pub file: String,
    /// All that the file shows, which a piece without a node is.
    pub size: Option<Size>,
    pub nodes: Vec<Node>,
    /// Why nothing is known of it.
    pub error: Option<String>,
}

#[derive(Clone, Copy)]
struct Round(Vec3, Vec3);
impl Round {
    fn with(self, other: Self) -> Self {
        Self(self.0.min(other.0), self.1.max(other.1))
    }
    fn size(self) -> Option<Size> {
        (self.0.is_finite() && self.1.is_finite()).then(|| Size { low: self.0.into(), high: self.1.into() })
    }
}

/// The box a mesh says it is in.
fn of_mesh(mesh: &gltf::Mesh<'_>, place: Mat4) -> Option<Round> {
    let corner = |value: Option<serde_json::Value>| -> Option<Vec3> {
        let all: Vec<f32> = value?.as_array()?.iter().filter_map(|x| x.as_f64()).map(|x| x as f32).collect();
        <[f32; 3]>::try_from(all).ok().map(Vec3::from)
    };
    let boxes = mesh.primitives().filter_map(|part| {
        let positions = part.get(&gltf::Semantic::Positions)?;
        let (low, high) = (corner(positions.min())?, corner(positions.max())?);
        let corners = (0..8u8).map(|i| {
            let side = |bit: u8, low: f32, high: f32| if i >> bit & 1 == 1 { high } else { low };
            place.transform_point3(Vec3::new(side(0, low.x, high.x), side(1, low.y, high.y), side(2, low.z, high.z)))
        });
        corners.map(|at| Round(at, at)).reduce(Round::with)
    });
    boxes.reduce(Round::with)
}

/// A file while it is gone through.
struct Walk<'a> {
    names: HashMap<&'a str, usize>,
    listed: Vec<Node>,
}

/// What stands under a node, and it itself.
#[derive(Default)]
struct Under {
    round: Option<Round>,
    nodes: HashSet<usize>,
    joints: HashSet<usize>,
}

/// All of `node` and what is under it, with it at `place`, `deep` nodes
/// down.
fn under(node: &gltf::Node<'_>, place: Mat4, deep: usize, all: &mut Under) -> Result<()> {
    if deep > MAX_DEPTH {
        return Err(Error(format!("nodes stand more than {MAX_DEPTH} deep")));
    }
    if !all.nodes.insert(node.index()) {
        return Err(Error(format!("node {} stands under itself or under two others", node.index())));
    }
    if let Some(round) = node.mesh().and_then(|mesh| of_mesh(&mesh, place)) {
        all.round = Some(all.round.map_or(round, |was| was.with(round)));
    }
    if let Some(skin) = node.skin() {
        all.joints.extend(skin.joints().map(|joint| joint.index()));
    }
    for child in node.children() {
        under(&child, place * Mat4::from_cols_array_2d(&child.transform().matrix()), deep + 1, all)?;
    }
    Ok(())
}

impl<'a> Walk<'a> {
    /// List `node` if a level can name it, something of it is seen and its
    /// skins have their joints with them; and then what is under it.
    fn list(&mut self, node: &gltf::Node<'a>, depth: usize) -> Result<()> {
        // As a piece places it: turned and sized as in its file, and from
        // where it stands there cut.
        let mut place = Mat4::from_cols_array_2d(&node.transform().matrix());
        place.w_axis = glam::Vec4::W;
        let mut all = Under::default();
        under(node, place, 0, &mut all)?;
        let whole = all.joints.is_subset(&all.nodes);
        let name = node.name().filter(|name| self.names.get(name) == Some(&1) && (1..=MAX_NAME).contains(&name.len()));
        let mut below = depth;
        if let (Some(name), Some(size), true) = (name, all.round.and_then(Round::size), whole && self.listed.len() < MAX_LISTED) {
            self.listed.push(Node { name: name.to_owned(), depth, size });
            below += 1;
        }
        // The parts of a figure are not pieces of their own.
        if all.round.is_some() && !(whole && !all.joints.is_empty()) && self.listed.len() < MAX_LISTED {
            for child in node.children() {
                self.list(&child, below)?;
            }
        }
        Ok(())
    }
}

/// What the glTF file at `path` has.
fn of_file(path: &Path) -> Result<(Option<Size>, Vec<Node>)> {
    let say = |e: &dyn std::fmt::Display| Error(e.to_string());
    let gltf = gltf::Gltf::from_slice(&read(path)?).map_err(|e| say(&e))?;
    let document = &gltf.document;
    if document.nodes().len() > MAX_NODES {
        return Err(Error(format!("more than {MAX_NODES} nodes")));
    }
    let (mut names, mut children) = (HashMap::new(), HashSet::new());
    for node in document.nodes() {
        if let Some(name) = node.name() {
            *names.entry(name).or_insert(0usize) += 1;
        }
        children.extend(node.children().map(|child| child.index()));
    }
    let mut round = Under::default();
    for node in shown(document)?.nodes() {
        under(&node, Mat4::from_cols_array_2d(&node.transform().matrix()), 0, &mut round)?;
    }
    let mut walk = Walk { names, listed: Vec::new() };
    for node in document.nodes().filter(|node| !children.contains(&node.index())) {
        walk.list(&node, 0)?;
    }
    Ok((round.round.and_then(Round::size), walk.listed))
}

/// The glTF files in the project's folder and the folders in it, by their
/// paths there, but for hidden ones, links and what a build leaves.
fn files(project: &Path) -> Result<Vec<String>> {
    let (mut found, mut left) = (Vec::new(), MAX_ENTRIES);
    let mut folders = vec![(String::new(), 0)];
    while let Some((folder, deep)) = folders.pop() {
        let say = |e: std::io::Error| Error(format!("{}: {e}", if folder.is_empty() { "." } else { &folder }));
        for entry in std::fs::read_dir(project.join(&folder)).map_err(say)? {
            let entry = entry.map_err(say)?;
            left = left.checked_sub(1).ok_or_else(|| Error(format!("more than {MAX_ENTRIES} files in the project")))?;
            let (name, kind) = (entry.file_name(), entry.file_type().map_err(say)?);
            // A level is text, and a path in it has no backslash.
            let Some(name) = name.to_str().filter(|name| !name.starts_with('.') && !name.contains('\\')) else { continue };
            let path = if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") };
            let art = Path::new(name).extension().is_some_and(|kind| kind.eq_ignore_ascii_case("glb") || kind.eq_ignore_ascii_case("gltf"));
            if kind.is_dir() && deep < MAX_FOLDERS && !matches!(path.as_str(), "target" | "bundle" | "assets/level") {
                folders.push((path, deep + 1));
            } else if kind.is_file() && art && path.len() <= MAX_PATH {
                found.push(path);
            }
        }
    }
    found.sort();
    if found.len() > MAX_FILES {
        return Err(Error(format!("more than {MAX_FILES} glTF files in the project")));
    }
    Ok(found)
}

/// What the project in `project` has to build a level from. A file that
/// cannot be read is there with why.
pub fn art(project: &Path) -> Result<Vec<Art>> {
    let of = |file: String| match of_file(&project.join(&file)) {
        Ok((size, nodes)) => Art { file, size, nodes, error: None },
        Err(e) => Art { file, size: None, nodes: Vec::new(), error: Some(e.to_string()) },
    };
    Ok(files(project)?.into_iter().map(of).collect())
}
