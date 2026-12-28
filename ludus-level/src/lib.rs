//! A Ludus level as text (docs/spec/ludus.md §9.36): `level.toml`, written
//! by hand or by the editor, and cooked by `ludus-cook`.
//!
//! ```toml
//! format = 1
//! sky = [0.25, 0.3, 0.4]           # what a ray that leaves the level sees
//!
//! [view]
//! at = [0, 4, 11]
//! look_at = [0, 1, 0]
//! field_of_view = 40               # degrees, top to bottom
//!
//! [sun]
//! from = [0.4, 0.8, 0.4]           # the way to the sun
//! irradiance = [3, 3, 3]           # W/m2 on what faces it
//!
//! [[piece]]
//! name = "crate-a"
//! file = "yard.gltf"               # beside the level
//! node = "crate"                   # without it, the file's whole scene
//! at = [3, 0.5, 0]
//! turn = [0, 45, 0]                # degrees about x, y and z
//! scale = 0.5                      # or one for each axis
//! body = "dynamic"                 # or "fixed", or "none"
//! shape = "box"                    # or "ball"
//! materials.orange = { colour = [0.9, 0.5, 0.1], roughness = 0.4 }
//!
//! [[light]]
//! name = "lamp"
//! at = [-5, 1.5, 2.5]
//! power = [300, 240, 180]          # watts
//! range = 6
//! spot = { towards = [0, -1, 0], cone = [17, 28], shadow = true }
//!
//! [values]
//! push = 12.5
//! title = "The yard"
//! ```
//!
//! A key that is not known is refused, with its line. Numbers are checked
//! here for being numbers and for their sense; what a scene holds at most
//! is the cooker's to say.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path};

use serde::Deserialize;

/// The format this crate reads.
pub const FORMAT: u32 = 1;
/// The longest level, in bytes of text.
pub const MAX_BYTES: usize = 4 << 20;
/// The longest name of a piece, a light or a value, in bytes: as a cooked
/// scene holds.
pub const MAX_NAME: usize = 64;
pub const MAX_VALUES: usize = 1024;
/// The longest text a value holds, in bytes.
pub const MAX_TEXT: usize = 1024;
/// No number of a placement or a light is further from zero, as in a
/// cooked scene.
pub const MAX_NUMBER: f32 = 1e6;
/// The most numbers a surface stage of the title's own reads.
pub const MAX_OWN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
fn refuse<T>(why: impl Into<String>) -> Result<T, Error> {
    Err(Error(why.into()))
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Level {
    pub format: u32,
    /// Radiance from every way that meets nothing.
    #[serde(default = "sky")]
    pub sky: [f32; 3],
    pub view: Option<View>,
    pub sun: Option<Sun>,
    #[serde(default, rename = "piece")]
    pub pieces: Vec<Piece>,
    #[serde(default, rename = "light")]
    pub lights: Vec<Light>,
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
}
fn sky() -> [f32; 3] {
    [0.25, 0.3, 0.4]
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub at: [f32; 3],
    pub look_at: [f32; 3],
    /// Degrees, top to bottom.
    #[serde(default = "forty")]
    pub field_of_view: f32,
    /// Width over height, until the window says its own.
    #[serde(default = "wide")]
    pub aspect: f32,
}
fn forty() -> f32 {
    40.0
}
fn wide() -> f32 {
    16.0 / 9.0
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sun {
    /// The way from the level to the sun, of any length but none.
    pub from: [f32; 3],
    /// Watts a square metre on a surface that faces it.
    pub irradiance: [f32; 3],
}

/// Something of a glTF file, placed.
///
/// The node keeps the turn and the size it has in its file, so that it
/// looks as it does there; `scale`, then `turn`, are done to that, and its
/// origin is put at `at`. Where it stands in its file counts for nothing.
/// Without a node the whole scene of the file is placed so, about the
/// file's own origin.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Piece {
    /// The game finds the piece by it. What stands under the node, or in a
    /// whole scene, is `NAME/its own name`.
    pub name: String,
    pub file: String,
    pub node: Option<String>,
    #[serde(default)]
    pub at: [f32; 3],
    /// Degrees about x, y and z: about z first, then x, then y.
    #[serde(default)]
    pub turn: [f32; 3],
    #[serde(default)]
    pub scale: Scale,
    /// The body of the node's own mesh. Without it the file's extras say.
    pub body: Option<Body>,
    pub shape: Option<Shape>,
    /// Changes to the file's materials in this piece, by their names there.
    #[serde(default)]
    pub materials: BTreeMap<String, Change>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Scale {
    Even(f32),
    Each([f32; 3]),
}
impl Default for Scale {
    fn default() -> Self {
        Scale::Even(1.0)
    }
}
impl Scale {
    pub fn each(self) -> [f32; 3] {
        match self {
            Scale::Even(s) => [s; 3],
            Scale::Each(s) => s,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Body {
    /// No body, whatever the file says.
    None,
    Fixed,
    Dynamic,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    Box,
    Ball,
}

/// What a piece changes of a material; the rest stays as its file has it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// The base colour, linear, as glTF's.
    pub colour: Option<[f32; 3]>,
    pub metallic: Option<f32>,
    pub roughness: Option<f32>,
    pub emissive: Option<[f32; 3]>,
    /// For a material that is cut out or blended in its file.
    pub opacity: Option<f32>,
    /// The numbers the title's own surface stage reads, for a material
    /// drawn by one.
    pub own: Option<Vec<f32>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Light {
    pub name: String,
    pub at: [f32; 3],
    /// Watts, sent as strongly every way; a spot's cone cuts it and does
    /// not gather it.
    pub power: [f32; 3],
    /// Metres.
    pub range: f32,
    pub spot: Option<Spot>,
}
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spot {
    /// The way it shines, of any length but none.
    pub towards: [f32; 3],
    /// Degrees from its middle: where it begins to fade, and where it ends.
    pub cone: [f32; 2],
    #[serde(default)]
    pub shadow: bool,
}

/// What the game's code reads by name.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "toml::Value")]
pub enum Value {
    Number(f64),
    Flag(bool),
    Text(String),
    /// Two to four numbers: a point, a colour, a range.
    Numbers(Vec<f64>),
}
impl TryFrom<toml::Value> for Value {
    type Error = &'static str;
    fn try_from(value: toml::Value) -> Result<Self, Self::Error> {
        fn number(value: &toml::Value) -> Result<f64, &'static str> {
            match value {
                toml::Value::Float(x) if x.is_finite() => Ok(*x),
                // A whole number that a game would read back as another.
                toml::Value::Integer(x) if x.unsigned_abs() <= 1 << 53 => Ok(*x as f64),
                toml::Value::Float(_) | toml::Value::Integer(_) => Err("a value's number is not finite, or a whole number past 2^53"),
                _ => Err("a value is a number, true or false, text, or two to four numbers"),
            }
        }
        match &value {
            toml::Value::Boolean(flag) => Ok(Value::Flag(*flag)),
            toml::Value::String(text) if text.len() <= MAX_TEXT => Ok(Value::Text(text.clone())),
            toml::Value::String(_) => Err("a value's text may be at most 1024 bytes"),
            toml::Value::Array(numbers) if (2..=4).contains(&numbers.len()) => {
                numbers.iter().map(number).collect::<Result<_, _>>().map(Value::Numbers)
            }
            one => number(one).map(Value::Number),
        }
    }
}

fn named(what: &str, name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME || name.chars().any(char::is_control) {
        return refuse(format!("{what} \"{}\": a name is 1 to {MAX_NAME} bytes of plain text", name.escape_debug()));
    }
    Ok(())
}
fn numbers(what: &str, key: &str, all: &[f32]) -> Result<(), Error> {
    match all.iter().all(|x| x.is_finite() && x.abs() <= MAX_NUMBER) {
        true => Ok(()),
        false => refuse(format!("{what}: {key}: a number is finite and at most {MAX_NUMBER} either way")),
    }
}
fn within(what: &str, key: &str, all: &[f32], low: f32, high: f32) -> Result<(), Error> {
    match all.iter().all(|x| (low..=high).contains(x)) {
        true => Ok(()),
        false => refuse(format!("{what}: {key}: from {low} to {high}")),
    }
}
fn points(what: &str, key: &str, way: &[f32; 3]) -> Result<(), Error> {
    numbers(what, key, way)?;
    match way.iter().any(|x| x.abs() >= 1e-6) {
        true => Ok(()),
        false => refuse(format!("{what}: {key}: points nowhere")),
    }
}

impl Level {
    /// Read a level. An error of the text says its line; one of sense names
    /// what it is about.
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.len() > MAX_BYTES {
            return refuse(format!("a level may be at most {MAX_BYTES} bytes"));
        }
        let level: Level = toml::from_str(text).map_err(|e| Error(e.to_string().trim_end().to_owned()))?;
        level.check()?;
        Ok(level)
    }

    fn check(&self) -> Result<(), Error> {
        if self.format != FORMAT {
            return refuse(format!("format {} is not known; this reads format {FORMAT}", self.format));
        }
        within("the level", "sky", &self.sky, 0.0, MAX_NUMBER)?;
        if let Some(view) = &self.view {
            numbers("view", "at", &view.at)?;
            numbers("view", "look_at", &view.look_at)?;
            let way = [0, 1, 2].map(|i| view.look_at[i] - view.at[i]);
            points("view", "look_at, from at,", &way)?;
            within("view", "field_of_view", &[view.field_of_view], 1.0, 170.0)?;
            within("view", "aspect", &[view.aspect], 0.01, 100.0)?;
        }
        if let Some(sun) = &self.sun {
            points("sun", "from", &sun.from)?;
            within("sun", "irradiance", &sun.irradiance, 0.0, MAX_NUMBER)?;
        }
        let mut names = std::collections::BTreeSet::new();
        for piece in &self.pieces {
            named("piece", &piece.name)?;
            let what = format!("piece \"{}\"", piece.name);
            if !names.insert(piece.name.as_str()) {
                return refuse(format!("{what}: another piece or light has that name"));
            }
            piece.check(&what)?;
        }
        for light in &self.lights {
            named("light", &light.name)?;
            let what = format!("light \"{}\"", light.name);
            if !names.insert(light.name.as_str()) {
                return refuse(format!("{what}: another piece or light has that name"));
            }
            numbers(&what, "at", &light.at)?;
            within(&what, "power", &light.power, 0.0, MAX_NUMBER)?;
            within(&what, "range", &[light.range], 1e-3, MAX_NUMBER)?;
            if let Some(spot) = &light.spot {
                points(&what, "spot.towards", &spot.towards)?;
                within(&what, "spot.cone", &spot.cone, 0.0, 90.0)?;
                if spot.cone[1] < 0.1 || spot.cone[0] > spot.cone[1] {
                    return refuse(format!("{what}: spot.cone: it fades from its first angle out to its second"));
                }
            }
        }
        if self.values.len() > MAX_VALUES {
            return refuse(format!("a level holds at most {MAX_VALUES} values"));
        }
        for name in self.values.keys() {
            named("value", name)?;
        }
        Ok(())
    }
}

/// The line, counted from nought, on which each piece and each light of a
/// level's text says its name, in the order of the text's pieces and then
/// its lights. Nothing for a text that is no TOML.
pub fn lines(text: &str) -> Vec<(String, usize)> {
    #[derive(Deserialize)]
    struct Named {
        name: toml::Spanned<String>,
    }
    #[derive(Deserialize)]
    struct Names {
        #[serde(default)]
        piece: Vec<Named>,
        #[serde(default)]
        light: Vec<Named>,
    }
    if text.len() > MAX_BYTES {
        return Vec::new();
    }
    let Ok(names) = toml::from_str::<Names>(text) else { return Vec::new() };
    // Counted along the text once, in the order of the places.
    let mut places: Vec<(usize, usize, String)> =
        names.piece.into_iter().chain(names.light).enumerate().map(|(i, n)| (n.name.span().start, i, n.name.into_inner())).collect();
    places.sort_unstable();
    let (mut line, mut from) = (0, 0);
    let mut found: Vec<(usize, String, usize)> = Vec::with_capacity(places.len());
    for (at, i, name) in places {
        line += text.as_bytes().get(from..at).unwrap_or(&[]).iter().filter(|b| **b == b'\n').count();
        from = at;
        found.push((i, name, line));
    }
    found.sort_unstable();
    found.into_iter().map(|(_, name, line)| (name, line)).collect()
}

impl Piece {
    fn check(&self, what: &str) -> Result<(), Error> {
        let path = Path::new(&self.file);
        let inside = !self.file.is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)));
        if !inside || self.file.contains('\\') {
            return refuse(format!("{what}: file: \"{}\": a plain path beside the level", self.file.escape_debug()));
        }
        numbers(what, "at", &self.at)?;
        numbers(what, "turn", &self.turn)?;
        let scale = self.scale.each();
        numbers(what, "scale", &scale)?;
        if scale.iter().any(|s| s.abs() < 1e-6) {
            return refuse(format!("{what}: scale: nothing would be left of it"));
        }
        match (self.body, self.shape) {
            (None | Some(Body::None), None) | (Some(Body::Fixed | Body::Dynamic), Some(_)) => {}
            _ => return refuse(format!("{what}: a body is a body and a shape together")),
        }
        if self.body.is_some() && self.node.is_none() {
            return refuse(format!("{what}: a body is one node's; name the node"));
        }
        for (name, change) in &self.materials {
            let what = format!("{what}: material \"{name}\"");
            within(&what, "colour", change.colour.as_ref().map_or(&[], |c| c.as_slice()), 0.0, 1.0)?;
            within(&what, "emissive", change.emissive.as_ref().map_or(&[], |c| c.as_slice()), 0.0, 1.0)?;
            for (key, number) in
                [("metallic", change.metallic), ("roughness", change.roughness), ("opacity", change.opacity)]
            {
                within(&what, key, number.as_slice(), 0.0, 1.0)?;
            }
            let own = change.own.as_deref().unwrap_or(&[]);
            numbers(&what, "own", own)?;
            if own.len() > MAX_OWN {
                return refuse(format!("{what}: own: a stage reads at most {MAX_OWN} numbers"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: &str = r#"
format = 1
sky = [0.1, 0.2, 0.3]
[view]
at = [0, 4, 11]
look_at = [0, 1, 0]
[sun]
from = [1, 2, 3]
irradiance = [3, 3, 3]
[[piece]]
name = "crate"
file = "parts/yard.gltf"
node = "crate-a"
at = [3, 0.5, 0]
turn = [0, 45, 0]
scale = 0.5
body = "dynamic"
shape = "box"
materials.orange = { colour = [0.9, 0.5, 0.1], roughness = 0.4 }
[[piece]]
name = "rest"
file = "yard.gltf"
[[light]]
name = "spot"
at = [0, 3, 0]
power = [300, 200, 100]
range = 6
spot = { towards = [0, -1, 0], cone = [17, 28], shadow = true }
[values]
push = 12.5
lives = 3
night = false
title = "The yard"
start = [1, 2.5, 3]
"#;

    #[test]
    fn a_level_reads_as_it_is_written_with_what_it_leaves_out_filled_in() {
        let level = Level::parse(WHOLE).unwrap();
        assert_eq!(level.sky, [0.1, 0.2, 0.3]);
        let view = level.view.as_ref().unwrap();
        assert_eq!((view.at, view.field_of_view, view.aspect), ([0., 4., 11.], 40., 16. / 9.));
        let crate_ = &level.pieces[0];
        assert_eq!((crate_.at, crate_.turn, crate_.scale.each()), ([3., 0.5, 0.], [0., 45., 0.], [0.5; 3]));
        assert_eq!((crate_.body, crate_.shape), (Some(Body::Dynamic), Some(Shape::Box)));
        let change = &crate_.materials["orange"];
        assert_eq!((change.colour, change.roughness, change.metallic), (Some([0.9, 0.5, 0.1]), Some(0.4), None));
        let rest = &level.pieces[1];
        assert_eq!((rest.node.as_ref(), rest.at, rest.scale.each(), rest.body), (None, [0.; 3], [1.; 3], None));
        assert!(level.lights[0].spot.as_ref().unwrap().shadow);
        let want = [
            ("lives", Value::Number(3.0)),
            ("night", Value::Flag(false)),
            ("push", Value::Number(12.5)),
            ("start", Value::Numbers(vec![1.0, 2.5, 3.0])),
            ("title", Value::Text("The yard".into())),
        ];
        assert_eq!(level.values, want.map(|(name, value)| (name.to_owned(), value)).into());
        // The least a level is.
        assert_eq!(Level::parse("format = 1").unwrap().sky, [0.25, 0.3, 0.4]);
    }

    #[test]
    fn each_name_is_found_on_its_line() {
        let found = lines(WHOLE);
        let names: Vec<_> = found.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["crate", "rest", "spot"]);
        for (name, line) in &found {
            assert_eq!(WHOLE.lines().nth(*line).unwrap(), format!("name = \"{name}\""));
        }
        // A light before the pieces is told after them, on its own line.
        let text = "light = [{ name = \"l\" }]\n\n[[piece]]\nfile = \"\u{e9}\"\nname = 'p'";
        assert_eq!(lines(text), [("p".to_owned(), 4), ("l".to_owned(), 0)]);
        assert_eq!((lines("[[piece"), lines("[[piece]]"), lines("")), (vec![], vec![], vec![]));
    }

    #[test]
    fn what_makes_no_sense_is_refused_and_says_where() {
        // Each: a change to the whole level, and what the refusal says.
        for (from, to, says) in [
            ("format = 1", "format = 2", "format 2 is not known"),
            ("sky = [0.1, 0.2, 0.3]", "sky = [0.1, 0.2]", "line 3"),
            ("sky = [0.1, 0.2, 0.3]", "sky = [0.1, 0.2, -1]", "sky"),
            ("sky = [0.1, 0.2, 0.3]", "sky = [0.1, 0.2, nan]", "sky"),
            ("look_at = [0, 1, 0]", "look_at = [0, 4, 11]", "points nowhere"),
            ("from = [1, 2, 3]", "from = [0, 0, 0]", "points nowhere"),
            ("turn = [0, 45, 0]", "tern = [0, 45, 0]", "tern"),
            ("turn = [0, 45, 0]", "turn = [0, inf, 0]", "turn"),
            ("scale = 0.5", "scale = [1, 0, 1]", "nothing would be left"),
            ("file = \"parts/yard.gltf\"", "file = \"../yard.gltf\"", "beside the level"),
            ("file = \"parts/yard.gltf\"", "file = \"/yard.gltf\"", "beside the level"),
            ("file = \"parts/yard.gltf\"", "file = \"\"", "beside the level"),
            ("name = \"rest\"", "name = \"crate\"", "has that name"),
            ("name = \"spot\"", "name = \"crate\"", "has that name"),
            ("name = \"rest\"", "name = \"\"", "a name is"),
            ("body = \"dynamic\"", "body = \"none\"", "together"),
            ("body = \"dynamic\"\n", "", "together"),
            ("body = \"dynamic\"", "body = \"bouncy\"", "bouncy"),
            ("node = \"crate-a\"\n", "", "name the node"),
            ("roughness = 0.4", "roughness = 1.4", "roughness"),
            ("roughness = 0.4", "shine = 0.4", "shine"),
            ("cone = [17, 28]", "cone = [28, 17]", "fades"),
            ("cone = [17, 28]", "cone = [17, 91]", "cone"),
            ("range = 6", "range = 0", "range"),
            ("push = 12.5", "push = nan", "not finite"),
            ("lives = 3", "lives = 9007199254740993", "2^53"),
            ("start = [1, 2.5, 3]", "start = [1]", "two to four"),
            ("start = [1, 2.5, 3]", "start = [1, \"a\"]", "two to four"),
            ("night = false", "night = 2026-12-28", "two to four"),
        ] {
            assert_eq!(WHOLE.matches(from).count(), 1, "{from}");
            let why = Level::parse(&WHOLE.replace(from, to)).expect_err(to).to_string();
            assert!(why.contains(says), "{to}: {why}");
        }
        let long = format!("format = 1\n[values]\nx = \"{}\"", "x".repeat(MAX_TEXT + 1));
        assert!(Level::parse(&long).unwrap_err().to_string().contains("1024"));
        let many: String = (0..=MAX_VALUES).map(|i| format!("v{i} = 1\n")).collect();
        assert!(Level::parse(&format!("format = 1\n[values]\n{many}")).unwrap_err().to_string().contains("at most 1024"));
        assert!(Level::parse(&" ".repeat(MAX_BYTES + 1)).unwrap_err().to_string().contains("bytes"));
    }
}
