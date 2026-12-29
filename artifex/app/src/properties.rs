//! The Level view's panel (docs/spec/ludus.md §9.40): what `level.toml` and
//! the pieces' own files say of the thing that is chosen, or of the level,
//! a row each, and what a person types there as a change of that key.

use ludus_level::{Body, Change, Level, Scale, Shape, Surfaces, Value};

/// Whose key it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Of {
    Level,
    View,
    Sun,
    Values,
    Named(String),
}

impl Of {
    pub fn text(&self) -> ludus_level::Of<'_> {
        match self {
            Of::Level => ludus_level::Of::Level,
            Of::View => ludus_level::Of::View,
            Of::Sun => ludus_level::Of::Sun,
            Of::Values => ludus_level::Of::Values,
            Of::Named(name) => ludus_level::Of::Named(name),
        }
    }
}

/// A key of `level.toml`, by the names that lead to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub of: Of,
    pub path: Vec<String>,
}

/// What a row can be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takes {
    Number,
    /// One number for every way, or three.
    Scale,
    /// So many numbers, from the first to the second.
    Numbers(usize, usize),
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Show {
    /// Typed. `tint` is the colour that the numbers are, for the screen.
    Typed { value: String, takes: Takes, tint: Option<[u8; 3]> },
    /// One of a few.
    Switch { options: &'static [&'static str], on: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub key: Key,
    /// The level says it; else it is the file's, or what holds unsaid.
    pub says: bool,
    pub show: Show,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Head(String),
    Row(Row),
}

impl Entry {
    pub fn row(&self) -> Option<&Row> {
        match self {
            Entry::Head(_) => None,
            Entry::Row(row) => Some(row),
        }
    }
}

const BODIES: &[&str] = &["File's", "None", "Fixed", "Moves"];
const SHAPES: &[&str] = &["Box", "Ball"];
const FLAG: &[&str] = &["No", "Yes"];

/// Changes that make sense together, as [`ludus_level::set`] takes them.
pub type Changes = Vec<(Vec<String>, Option<Value>)>;

/// The shortest text that reads back as this number.
fn number(x: f32) -> String {
    (x + 0.0).to_string()
}
fn list<T: std::fmt::Display>(all: impl IntoIterator<Item = T>) -> String {
    all.into_iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")
}
fn numbers(all: &[f32]) -> String {
    all.iter().map(|x| number(*x)).collect::<Vec<_>>().join(", ")
}

/// Linear numbers as the screen has them, the largest at most full.
fn tint(of: [f32; 3]) -> [u8; 3] {
    let most = of.iter().copied().fold(1.0, f32::max);
    of.map(|x| {
        let x = (x / most).clamp(0.0, 1.0);
        let x = if x <= 0.003_130_8 { x * 12.92 } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 };
        // A cast of a float saturates.
        (x * 255.0).round() as u8
    })
}

/// Rows of one thing's keys.
struct Rows {
    of: Of,
    all: Vec<Entry>,
}

impl Rows {
    fn head(&mut self, text: impl Into<String>) {
        self.all.push(Entry::Head(text.into()));
    }
    fn row(&mut self, label: &str, path: &[&str], says: bool, show: Show) {
        let key = Key { of: self.of.clone(), path: path.iter().map(|k| k.to_string()).collect() };
        self.all.push(Entry::Row(Row { label: label.into(), key, says, show }));
    }
    fn typed(&mut self, label: &str, path: &[&str], says: bool, value: String, takes: Takes) {
        self.row(label, path, says, Show::Typed { value, takes, tint: None });
    }
    fn one(&mut self, label: &str, path: &[&str], says: bool, x: f32) {
        self.typed(label, path, says, number(x), Takes::Number);
    }
    fn three(&mut self, label: &str, path: &[&str], says: bool, x: [f32; 3]) {
        self.typed(label, path, says, numbers(&x), Takes::Numbers(3, 3));
    }
    fn colour(&mut self, label: &str, path: &[&str], says: bool, x: [f32; 3]) {
        self.row(label, path, says, Show::Typed { value: numbers(&x), takes: Takes::Numbers(3, 3), tint: Some(tint(x)) });
    }
    fn flag(&mut self, label: &str, path: &[&str], on: bool) {
        self.row(label, path, true, Show::Switch { options: FLAG, on: usize::from(on) });
    }

    /// A material: what the level says of it, else what its file does.
    fn material(&mut self, name: &str, says: Option<&Change>, file: Option<&Change>) {
        let none = Change::default();
        let (says, known) = (says.unwrap_or(&none), file.is_some());
        let file = file.unwrap_or(&none);
        self.head(if name.is_empty() { "Material without a name".into() } else { format!("Material {name}") });
        if let Some(x) = says.colour.or(file.colour) {
            self.colour("Colour", &["materials", name, "colour"], says.colour.is_some(), x);
        }
        // One that a stage of the title's own draws takes its numbers.
        if let Some(own) = says.own.as_ref().or(file.own.as_ref()) {
            let path = ["materials", name, "own"];
            self.typed("Own numbers", &path, says.own.is_some(), numbers(own), Takes::Numbers(1, ludus_level::MAX_OWN));
        }
        for (label, key, says, file) in [
            ("Metallic", "metallic", says.metallic, file.metallic),
            ("Roughness", "roughness", says.roughness, file.roughness),
            ("Opacity", "opacity", says.opacity, file.opacity),
        ] {
            if let Some(x) = says.or(file) {
                self.one(label, &["materials", name, key], says.is_some(), x);
            }
        }
        if let Some(x) = says.emissive.or(file.emissive) {
            self.colour("Glow", &["materials", name, "emissive"], says.emissive.is_some(), x);
        }
        if !known {
            self.head("The rest is known once the level is cooked");
        }
    }
}

/// The head over the level's values.
pub const VALUES: &str = "Values the game reads";

/// The panel for `chosen`, or for the level where nothing of that name is
/// chosen.
pub fn entries(level: &Level, chosen: Option<&str>, surfaces: &Surfaces) -> Vec<Entry> {
    let of = |of| Rows { of, all: Vec::new() };
    if let Some(p) = level.pieces.iter().find(|p| Some(p.name.as_str()) == chosen) {
        let mut r = of(Of::Named(p.name.clone()));
        r.head(match &p.node {
            Some(node) => format!("{node} in {}", p.file),
            None => format!("All of {}", p.file),
        });
        r.three("Place, m", &["at"], p.at != [0.0; 3], p.at);
        r.three("Turn, \u{b0}", &["turn"], p.turn != [0.0; 3], p.turn);
        let scale = match p.scale {
            Scale::Even(x) => number(x),
            Scale::Each(x) => numbers(&x),
        };
        r.typed("Size", &["scale"], p.scale != Scale::default(), scale, Takes::Scale);
        // A body is one node's.
        if p.node.is_some() {
            let on = match p.body {
                None => 0,
                Some(Body::None) => 1,
                Some(Body::Fixed) => 2,
                Some(Body::Dynamic) => 3,
            };
            r.row("Body", &["body"], p.body.is_some(), Show::Switch { options: BODIES, on });
            if let Some(shape) = p.shape {
                r.row("Shape", &["shape"], true, Show::Switch { options: SHAPES, on: usize::from(shape == Shape::Ball) });
            }
        }
        let mut told: Vec<&str> = Vec::new();
        for s in surfaces.of(&p.name) {
            if !told.contains(&s.material.as_str()) {
                told.push(&s.material);
                r.material(&s.material, p.materials.get(&s.material), Some(&s.file));
            }
        }
        for (name, says) in p.materials.iter().filter(|(name, _)| !told.contains(&name.as_str())) {
            r.material(name, Some(says), None);
        }
        return r.all;
    }
    if let Some(l) = level.lights.iter().find(|l| Some(l.name.as_str()) == chosen) {
        let mut r = of(Of::Named(l.name.clone()));
        r.head(if l.spot.is_some() { "Spot light" } else { "Lamp" });
        r.three("Place, m", &["at"], true, l.at);
        r.colour("Power, W", &["power"], true, l.power);
        r.one("Reach, m", &["range"], true, l.range);
        if let Some(spot) = &l.spot {
            r.three("Towards", &["spot", "towards"], true, spot.towards);
            r.typed("Cone, \u{b0}", &["spot", "cone"], true, numbers(&spot.cone), Takes::Numbers(2, 2));
            r.flag("Shadows", &["spot", "shadow"], spot.shadow);
        }
        return r.all;
    }
    let mut r = of(Of::Level);
    r.head("The level");
    r.colour("Sky", &["sky"], true, level.sky);
    if let Some(sun) = &level.sun {
        r.of = Of::Sun;
        r.head("Sun");
        r.three("Stands to", &["from"], true, sun.from);
        r.colour("Light, W/m\u{b2}", &["irradiance"], true, sun.irradiance);
    }
    if let Some(view) = &level.view {
        r.of = Of::View;
        r.head("First view");
        r.three("From, m", &["at"], true, view.at);
        r.three("Looks at", &["look_at"], true, view.look_at);
        r.one("Height, \u{b0}", &["field_of_view"], true, view.field_of_view);
        r.one("Width / height", &["aspect"], true, view.aspect);
    }
    if !level.values.is_empty() {
        r.of = Of::Values;
        r.head(VALUES);
    }
    for (name, value) in &level.values {
        let path = [name.as_str()];
        match value {
            Value::Number(x) => r.typed(name, &path, true, (x + 0.0).to_string(), Takes::Number),
            Value::Numbers(all) => r.typed(name, &path, true, list(all.iter().map(|x| x + 0.0)), Takes::Numbers(2, 4)),
            Value::Text(x) => r.typed(name, &path, true, x.clone(), Takes::Text),
            Value::Flag(on) => r.flag(name, &path, *on),
        }
    }
    r.all
}

impl Row {
    /// What was typed in this row, as a change of its key. Nothing typed
    /// takes the key away, so that what holds without it holds again; a
    /// value of the game's stays.
    pub fn typed(&self, typed: &str) -> Result<Changes, String> {
        let Show::Typed { takes, .. } = &self.show else { return Err("this one is switched".into()) };
        let is = |value| Ok(vec![(self.key.path.clone(), value)]);
        if *takes == Takes::Text {
            return is(Some(Value::Text(typed.into())));
        }
        if typed.trim().is_empty() && self.key.of != Of::Values {
            return is(None);
        }
        let parts = typed.split(|c: char| c == ',' || c.is_whitespace()).filter(|part| !part.is_empty());
        let all = parts
            .map(|part| part.parse::<f64>().ok().filter(|x| x.is_finite()).ok_or_else(|| format!("\"{}\" is no number", crate::ui::fit(part, 200.0, 12.0))))
            .collect::<Result<Vec<_>, _>>()?;
        match (*takes, all.as_slice()) {
            (Takes::Number | Takes::Scale, [x]) => is(Some(Value::Number(*x))),
            (Takes::Number, _) => Err("it is one number".into()),
            (Takes::Scale, [_, _, _]) => is(Some(Value::Numbers(all))),
            (Takes::Scale, _) => Err("it is one number, or three".into()),
            (Takes::Numbers(least, most), _) if (least..=most).contains(&all.len()) => is(Some(Value::Numbers(all))),
            (Takes::Numbers(least, most), _) if least == most => Err(format!("it is {least} numbers")),
            (Takes::Numbers(least, most), _) => Err(format!("it is {least} to {most} numbers")),
            (Takes::Text, _) => Err("it is text".into()),
        }
    }

    /// This row, one of the panel's `all`, switched to its option `to`.
    pub fn switched(&self, all: &[Entry], to: usize) -> Changes {
        let text = |s: &str| Some(Value::Text(s.into()));
        let shapes = ["box", "ball"];
        let key: Vec<&str> = self.key.path.iter().map(String::as_str).collect();
        if !matches!(self.key.of, Of::Named(_)) || !matches!(key.as_slice(), ["body"] | ["shape"]) {
            return vec![(self.key.path.clone(), Some(Value::Flag(to == 1)))];
        }
        if key == ["shape"] {
            return vec![(self.key.path.clone(), text(shapes[usize::from(to == 1)]))];
        }
        // A body is a body and a shape together; a new one is a box.
        let body = match to {
            1 => text("none"),
            2 => text("fixed"),
            3 => text("dynamic"),
            _ => None,
        };
        let had = all.iter().filter_map(Entry::row).find(|row| row.key.path == ["shape"]);
        let shape = had.map_or(0, |row| match row.show {
            Show::Switch { on, .. } => usize::from(on == 1),
            Show::Typed { .. } => 0,
        });
        let shape = if to >= 2 { text(shapes[shape]) } else { None };
        vec![(vec!["body".into()], body), (vec!["shape".into()], shape)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ludus_level::Surface;

    const TEXT: &str = "format = 1\n[sun]\nfrom = [1, 2, 3]\nirradiance = [3, 3, 3]\n[[piece]]\nname = \"crate\"\nfile = \"a.glb\"\nnode = \"box\"\nat = [0.1, 0, -2.5]\n\
        materials.red.roughness = 0.4\nmaterials.gone.metallic = 1\n[[piece]]\nname = \"all\"\nfile = \"a.glb\"\nscale = [1, 2, 1]\n\
        [[light]]\nname = \"lamp\"\nat = [0, 3, 0]\npower = [200, 100, 0]\nrange = 5\nspot = { towards = [0, -1, 0], cone = [20, 40] }\n\
        [values]\npush = 12.5\nnight = false\ntitle = \"Yard\"\nstart = [1, 2.5]\n";

    fn told() -> Surfaces {
        let file = Change { colour: Some([0.5, 0.0, 0.0]), metallic: Some(0.0), roughness: Some(1.0), emissive: Some([0.0; 3]), ..Change::default() };
        let one = Surface { piece: "crate".into(), material: "red".into(), at: 0, file };
        let own = Change { colour: Some([1.0; 3]), own: Some(vec![1.0, 2.0]), ..Change::default() };
        Surfaces { all: vec![one.clone(), Surface { at: 1, ..one.clone() }, Surface { material: "wave".into(), file: own, ..one }] }
    }

    fn shown(all: &[Entry]) -> Vec<String> {
        all.iter()
            .map(|entry| match entry {
                Entry::Head(text) => format!("# {text}"),
                Entry::Row(Row { label, says, show: Show::Typed { value, .. }, .. }) => format!("{label}: {value}{}", if *says { "" } else { " (file)" }),
                Entry::Row(Row { label, show: Show::Switch { options, on }, .. }) => format!("{label}: {}", options[*on]),
            })
            .collect()
    }

    #[test]
    fn the_panel_shows_what_the_level_says_and_what_its_files_do() {
        let level = Level::parse(TEXT).unwrap();
        assert_eq!(shown(&entries(&level, Some("crate"), &told())), [
            "# box in a.glb", "Place, m: 0.1, 0, -2.5", "Turn, \u{b0}: 0, 0, 0 (file)", "Size: 1 (file)", "Body: File's",
            "# Material red", "Colour: 0.5, 0, 0 (file)", "Metallic: 0 (file)", "Roughness: 0.4", "Glow: 0, 0, 0 (file)",
            "# Material wave", "Colour: 1, 1, 1 (file)", "Own numbers: 1, 2 (file)",
            "# Material gone", "Metallic: 1", "# The rest is known once the level is cooked",
        ]);
        assert_eq!(shown(&entries(&level, Some("all"), &told())), ["# All of a.glb", "Place, m: 0, 0, 0 (file)", "Turn, \u{b0}: 0, 0, 0 (file)", "Size: 1, 2, 1"]);
        assert_eq!(shown(&entries(&level, Some("lamp"), &told())), [
            "# Spot light", "Place, m: 0, 3, 0", "Power, W: 200, 100, 0", "Reach, m: 5", "Towards: 0, -1, 0", "Cone, \u{b0}: 20, 40", "Shadows: No",
        ]);
        assert_eq!(shown(&entries(&level, None, &told())), [
            "# The level", "Sky: 0.25, 0.3, 0.4", "# Sun", "Stands to: 1, 2, 3", "Light, W/m\u{b2}: 3, 3, 3",
            "# Values the game reads", "night: No", "push: 12.5", "start: 1, 2.5", "title: Yard",
        ]);
        assert_eq!((tint([0.0, 0.5, 1.0]), tint([200.0, 100.0, 0.0])), ([0, 188, 255], [255, 188, 0]));
    }

    /// The text once the row `label` of `chosen` is given `typed`.
    fn given(text: &str, chosen: Option<&str>, label: &str, typed: Result<&str, usize>) -> Result<String, String> {
        let all = entries(&Level::parse(text).unwrap(), chosen, &told());
        let row = all.iter().filter_map(Entry::row).find(|row| row.label == label).unwrap();
        let changes = match typed {
            Ok(typed) => row.typed(typed)?,
            Err(to) => row.switched(&all, to),
        };
        let keys: Vec<Vec<&str>> = changes.iter().map(|(path, _)| path.iter().map(String::as_str).collect()).collect();
        let changes: Vec<_> = keys.iter().zip(&changes).map(|(path, (_, value))| (path.as_slice(), value.clone())).collect();
        let edits = ludus_level::set(text, row.key.of.text(), &changes).map_err(|e| e.to_string())?;
        let mut text = text.to_owned();
        for edit in edits.into_iter().rev() {
            text.replace_range(edit.range, &edit.text);
        }
        Ok(text)
    }

    #[test]
    fn what_is_typed_is_that_key_in_the_text() {
        let (piece, light) = (Some("crate"), Some("lamp"));
        for (chosen, label, typed, was, is) in [
            (piece, "Place, m", Ok("0.1 0  -3"), "[0.1, 0, -2.5]", "[0.1, 0, -3]"),
            (piece, "Place, m", Ok(" "), "at = [0.1, 0, -2.5]\n", ""),
            (piece, "Roughness", Ok("0.75"), "0.4", "0.75"),
            (piece, "Colour", Ok("0.5, 0, 1"), "metallic = 1\n", "metallic = 1\nmaterials.red.colour = [0.5, 0, 1]\n"),
            (piece, "Body", Err(3), "metallic = 1\n", "metallic = 1\nbody = \"dynamic\"\nshape = \"box\"\n"),
            (Some("all"), "Size", Ok("2"), "[1, 2, 1]", "2"),
            (light, "Power, W", Ok("200, 100, 50"), "[200, 100, 0]", "[200, 100, 50]"),
            (light, "Shadows", Err(1), "[20, 40] }", "[20, 40], shadow = true }"),
            (None, "Stands to", Ok("1, 2, 4"), "[1, 2, 3]", "[1, 2, 4]"),
            (None, "push", Ok("-1e3"), "12.5", "-1000"),
            (None, "night", Err(1), "false", "true"),
            (None, "title", Ok("The \u{fc}ard "), "\"Yard\"", "\"The \u{fc}ard \""),
            (None, "start", Ok("1, 2.5, 3"), "[1, 2.5]", "[1, 2.5, 3]"),
        ] {
            assert_eq!(TEXT.matches(was).count(), 1, "{was}");
            assert_eq!(given(TEXT, chosen, label, typed), Ok(TEXT.replace(was, is)), "{label}");
        }
        let ball = given(&given(TEXT, piece, "Body", Err(2)).unwrap(), piece, "Shape", Err(1)).unwrap();
        assert!(ball.contains("body = \"fixed\"\nshape = \"ball\"\n"), "{ball}");
        let moving = given(&ball, piece, "Body", Err(3)).unwrap();
        assert_eq!(moving, ball.replace("fixed", "dynamic"), "its shape stays");
        assert_eq!(given(&moving, piece, "Body", Err(0)), Ok(TEXT.into()));
        for (chosen, label, typed) in [
            (piece, "Place, m", "1, 2"), (piece, "Place, m", "1, 2, x"), (piece, "Place, m", "1, 2, inf"), (piece, "Size", "1, 2"), (piece, "Size", "0"),
            (piece, "Roughness", "7"), (piece, "Roughness", "0.1 0.2"), (light, "Reach, m", ""), (light, "Cone, \u{b0}", "50, 40"),
            (None, "push", ""), (None, "start", "1"), (None, "start", "1 2 3 4 5"),
        ] {
            assert!(given(TEXT, chosen, label, Ok(typed)).is_err(), "{label}: {typed}");
        }
    }
}
