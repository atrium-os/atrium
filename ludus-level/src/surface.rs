//! What a level's cooker tells an editor of the materials of its pieces: a
//! file beside the cooked scene, which a bundle leaves out.

use serde::{Deserialize, Serialize};

use crate::{named, refuse, Change, Error, MAX_BYTES};

/// The file, beside the scene's index. A dot name: no bundle carries it.
pub const SURFACES: &str = ".surfaces.toml";

/// The most of them an editor reads, and the longest name of a material.
pub const MAX_SURFACES: usize = 4096;
pub const MAX_MATERIAL: usize = 256;

/// A material of a piece, which the level may change by its name.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Surface {
    pub piece: String,
    /// Its name in the piece's file.
    pub material: String,
    /// Which of the cooked scene's materials it is.
    pub at: u32,
    /// The piece's file's own: what holds where the level says nothing. An
    /// opaque one has no opacity to change; `own` is there for one that a
    /// stage of the title's own draws, which reads its colour and nothing
    /// else of this.
    pub file: Change,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Surfaces {
    #[serde(default, rename = "surface")]
    pub all: Vec<Surface>,
}

/// Can a material of this name be told of?
fn told(material: &str) -> bool {
    material.len() <= MAX_MATERIAL && !material.chars().any(char::is_control)
}

impl Surfaces {
    /// Add one, if a reader would take it: past the limits an editor shows
    /// less, and the level cooks all the same.
    pub fn tell(&mut self, one: Surface) {
        if self.all.len() < MAX_SURFACES && told(&one.material) {
            self.all.push(one);
        }
    }

    pub fn write(&self) -> Result<String, Error> {
        toml::to_string(self).map_err(|e| Error(e.to_string()))
    }

    /// Read what a workspace says, which may be anything.
    pub fn read(text: &str) -> Result<Self, Error> {
        if text.len() > MAX_BYTES {
            return refuse(format!("the surfaces may be at most {MAX_BYTES} bytes"));
        }
        let read: Self = toml::from_str(text).map_err(|e| Error(e.to_string()))?;
        if read.all.len() > MAX_SURFACES {
            return refuse(format!("at most {MAX_SURFACES} surfaces are read"));
        }
        for one in &read.all {
            named("piece", &one.piece)?;
            if !told(&one.material) {
                return refuse(format!("a material's name is plain text of at most {MAX_MATERIAL} bytes"));
            }
            one.file.check(&format!("material \"{}\"", one.material))?;
        }
        Ok(read)
    }

    pub fn of<'a>(&'a self, piece: &'a str) -> impl Iterator<Item = &'a Surface> + 'a {
        self.all.iter().filter(move |one| one.piece == piece)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surfaces_read_back_as_written_and_nothing_out_of_range_is_taken() {
        let file = Change { colour: Some([0.1, 0.25, 1.0]), metallic: Some(0.0), roughness: Some(0.3), emissive: Some([0.0; 3]), ..Change::default() };
        let one = Surface { piece: "a b".into(), material: "it's \"red\"".into(), at: 3, file };
        let two = Surface { at: 0, material: String::new(), file: Change { own: Some(vec![1.5, -2.0]), ..Change::default() }, ..one.clone() };
        let all = Surfaces { all: vec![one, two] };
        let text = all.write().unwrap();
        assert_eq!(Surfaces::read(&text), Ok(all.clone()));
        assert_eq!(all.of("a b").count(), 2);
        assert_eq!(all.of("a").count(), 0);
        assert_eq!(Surfaces::read(&Surfaces::default().write().unwrap()), Ok(Surfaces::default()));
        for (was, is) in [("roughness = ", "roughness = 7"), ("piece = \"a b\"", "piece = \"\""), ("at = 3", "at = -3"), ("at = 3", "to = 3")] {
            assert!(text.contains(was) && Surfaces::read(&text.replace(was, is)).is_err(), "{was}");
        }
        // As many as are read, with a name as long as is read; and one more
        // of either, which a cook leaves out.
        let long = |n| Surface { piece: "p".into(), material: "m".repeat(n), at: 0, file: Change::default() };
        let mut full = Surfaces::default();
        full.tell(long(MAX_MATERIAL + 1));
        assert_eq!(full.all.len(), 0);
        for _ in 0..MAX_SURFACES + 1 {
            full.tell(long(1));
        }
        full.all[0] = long(MAX_MATERIAL);
        assert_eq!(full.all.len(), MAX_SURFACES);
        assert_eq!(Surfaces::read(&full.write().unwrap()), Ok(full.clone()));
        full.all[0] = long(MAX_MATERIAL + 1);
        assert!(Surfaces::read(&full.write().unwrap()).is_err());
        full.all[0] = long(1);
        full.all.push(long(1));
        assert!(Surfaces::read(&full.write().unwrap()).is_err());
        assert!(Surfaces::read(&" ".repeat(MAX_BYTES + 1)).is_err());
    }
}
