//! The level on show: what the person does over it, and what is marked.

use ludus::prelude::*;
use ludus::Scene;
use ludus_level::Level;
use ludus_scene::index::Alpha;
use ludus_scene::{Finish, Geometry, Input as Heard, Material, Placement};

use crate::{Bounds, Eye, Taken};

/// Fresco's numbers for the pointer's buttons.
const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const MIDDLE: u8 = 3;
/// Either Shift, in the byte of modifiers.
const SHIFT: u8 = 0x22;
/// Keys by their USB HID usage.
const F: u16 = 0x09;
const ESCAPE: u16 = 0x29;
const HOME: u16 = 0x4a;
/// Half the side of the box that stands for a light.
const LIGHT: f32 = 0.15;
/// How thick a mark's bars are, for each metre they are away.
const THICK: f32 = 0.004;
/// The marks' colour, which is light of their own.
const GLOW: [f32; 3] = [1.0, 0.42, 0.04];

/// What the person did that the rest of the editor shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Did {
    /// Chose a piece in the picture, or nothing.
    Chose(Option<String>),
}

/// A piece or a light of the level.
struct Thing {
    name: String,
    /// The box round it, if any of it is drawn.
    at: Option<Bounds>,
}

#[derive(Clone, Copy)]
enum Drag {
    Turn,
    Slide,
}

pub struct Editor {
    game: Game,
    things: Vec<Thing>,
    /// The picture's size in pixels.
    size: Vec2,
    /// The level's own view, at the picture's shape.
    home: View,
    /// Where it is seen from; none is the level's own view.
    eye: Option<Eye>,
    chosen: Option<usize>,
    /// The bars of the chosen thing's box, as the worker has them.
    marks: Vec<(ludus_scene::Model, Placement)>,
    cube: Geometry,
    glow: Material,
    drag: Option<(Drag, Vec2)>,
}

/// The piece the model named `model` is part of: the piece of that name, or
/// the one whose name stands before a slash, the longest of them.
fn piece_of<'a>(model: &str, names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    names
        .filter(|name| model.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
        .max_by_key(|name| name.len())
}

/// The twelve edges of a box as bars `thick` metres thick, just outside it.
fn bars(at: Bounds, thick: f32) -> [Placement; 12] {
    let (centre, size) = (at.centre(), at.high - at.low + Vec3::splat(thick));
    std::array::from_fn(|i| {
        let (along, side) = (i / 4, i % 4);
        let mut place = [[0.0; 4]; 3];
        for (axis, row) in place.iter_mut().enumerate() {
            // Of the two axes across the bar, the first takes bit 0.
            let bit = usize::from((axis + 3 - along) % 3 == 2);
            let off = match (axis == along, side >> bit & 1) {
                (true, _) => 0.0,
                (_, 0) => -0.5,
                _ => 0.5,
            };
            row[axis] = if axis == along { size[axis] + thick } else { thick };
            row[3] = centre[axis] + size[axis] * off;
        }
        place
    })
}

fn say(e: ludus_scene::Error) -> String {
    e.to_string()
}

impl Editor {
    /// Show `taken`, cooked from `level`, in `scene`, whose picture is
    /// `size` pixels. It is on show when this returns.
    pub fn open(scene: Scene, taken: &Taken, level: &Level, size: (u32, u32)) -> Result<Self, String> {
        let mut game = Game::open(scene, &taken.index, Clock::Stepped).map_err(say)?;
        // A worker without a window tells of no input; one with a window
        // says how large its picture is.
        let size = game.listen().map_err(say)?.unwrap_or(size);
        let size = Vec2::new(size.0.max(1) as f32, size.1.max(1) as f32);

        let names: Vec<&str> = level.pieces.iter().map(|piece| piece.name.as_str()).collect();
        let mut things: Vec<Thing> = names.iter().map(|name| Thing { name: (*name).to_owned(), at: None }).collect();
        for model in &taken.index.models {
            let of = piece_of(&model.name, names.iter().copied()).and_then(|of| things.iter_mut().find(|t| t.name == of));
            let shape = usize::try_from(model.geometry).ok().and_then(|at| taken.shapes.get(at).copied().flatten());
            let (Some(thing), Some(shape)) = (of, shape) else { continue };
            let place = Transform {
                translation: Vec3::from(model.translation),
                rotation: Quat::from_array(model.rotation),
                scale: Vec3::from(model.scale),
            };
            let Some(at) = Bounds::round(shape.corners().map(|corner| place.transform_point(corner))) else { continue };
            thing.at = Some(thing.at.map_or(at, |had| had.with(at)));
        }
        things.extend(level.lights.iter().map(|light| {
            let at = Vec3::from(light.at);
            Thing { name: light.name.clone(), at: Some(Bounds { low: at - LIGHT, high: at + LIGHT }) }
        }));

        let all = things.iter().filter_map(|thing| thing.at).reduce(Bounds::with);
        let seen = game.app.world().get_resource::<View>().copied();
        let home = seen.unwrap_or_else(|| {
            // A level without a view is seen whole, from above and in front.
            let view = View { origin: Vec3::ZERO, rotation: Quat::IDENTITY, field_of_view: 0.7, aspect: size.x / size.y };
            let mut eye = Eye { target: Vec3::ZERO, distance: 10.0, heading: 0.0, tilt: -0.45 };
            if let Some(all) = all {
                eye.frame(all, &view);
            }
            eye.view(&view)
        });
        let link = &mut *game.link_mut();
        let cube = link.stage().geometry_asset(taken.cube).map_err(say)?;
        // Blended, so that the marks cast no shadow on what they are round.
        let finish = Finish {
            metallic: 0.0,
            roughness: 1.0,
            measures: None,
            normal: None,
            normal_scale: 1.0,
            occlusion: None,
            occlusion_strength: 0.0,
            emissive: GLOW,
            emissive_texture: None,
            opacity: 0.999,
            alpha: Alpha::Blended,
        };
        let glow = link.stage().finish([0.0; 3], None, &finish).map_err(say)?;
        let mut editor =
            Self { game, things, size, home, eye: None, chosen: None, marks: Vec::new(), cube, glow, drag: None };
        editor.game.app.insert_resource(home);
        editor.game.settle()?;
        Ok(editor)
    }

    /// What is chosen, by its name in the level.
    pub fn chosen(&self) -> Option<&str> {
        self.chosen.and_then(|at| self.things.get(at)).map(|thing| thing.name.as_str())
    }

    /// The box round a piece or a light of the level, if any of it is drawn.
    pub fn bounds(&self, name: &str) -> Option<Bounds> {
        self.things.iter().find(|thing| thing.name == name)?.at
    }

    /// Choose by name, or nothing. A name the level lacks chooses nothing.
    pub fn choose(&mut self, name: Option<&str>) {
        self.chosen = name.and_then(|name| self.things.iter().position(|thing| thing.name == name));
    }

    /// The place on screen has the shape `width` to `height`: the picture,
    /// which keeps its pixels, is stretched to it, so the view must be that
    /// wide to come out right.
    pub fn shaped(&mut self, width: f32, height: f32) {
        let aspect = width / height;
        if aspect.is_finite() && (0.01..=100.0).contains(&aspect) {
            self.home.aspect = aspect;
        }
    }

    /// Back to the level's own view.
    pub fn home(&mut self) {
        self.eye = None;
    }

    /// Look at the whole of what is chosen, or of the level.
    pub fn frame(&mut self) {
        let at = match self.chosen.and_then(|at| self.things.get(at)) {
            Some(thing) => thing.at,
            None => self.things.iter().filter_map(|thing| thing.at).reduce(Bounds::with),
        };
        if let Some(at) = at {
            let home = self.home;
            self.eye().frame(at, &home);
        }
    }

    /// The eye the person moved, if they did, for [`Self::see_from`].
    pub fn seen_from(&self) -> Option<Eye> {
        self.eye
    }

    /// See the level from `eye`, or as its own view does. An editor that
    /// opens a changed level again puts the person back where they were.
    pub fn see_from(&mut self, eye: Option<Eye>) {
        self.eye = eye;
    }

    /// Where the level is seen from now.
    pub fn view(&self) -> View {
        self.eye.map_or(self.home, |eye| eye.view(&self.home))
    }

    /// An eye to move: it starts where the level is seen from now.
    fn eye(&mut self) -> &mut Eye {
        let about = self.things.iter().filter_map(|thing| thing.at).reduce(Bounds::with);
        let home = self.home;
        self.eye.get_or_insert_with(|| Eye::of(&home, about))
    }

    /// Take what the person did over the picture, without waiting.
    pub fn hear(&mut self) -> Result<Vec<Did>, String> {
        let events = self.game.link_mut().scene().input().map_err(say)?;
        self.act(&events)
    }

    /// Do as `events` say: the right button turns the eye about what it
    /// looks at, with Shift or by the middle button it slides, the wheel
    /// brings it nearer, the left button chooses; F looks at the whole of
    /// what is chosen, Home goes back to the level's view, Escape chooses
    /// nothing.
    pub fn act(&mut self, events: &[Heard]) -> Result<Vec<Did>, String> {
        let mut did = Vec::new();
        for event in events {
            match *event {
                Heard::Button { x, y, button: LEFT, pressed: true, .. } => {
                    if let Some(found) = self.find(Vec2::new(x, y))? {
                        if found != self.chosen {
                            self.chosen = found;
                            did.push(Did::Chose(self.chosen().map(str::to_owned)));
                        }
                    }
                }
                Heard::Button { x, y, button: button @ (RIGHT | MIDDLE), pressed, modifiers } => {
                    let how = if button == MIDDLE || modifiers & SHIFT != 0 { Drag::Slide } else { Drag::Turn };
                    self.drag = pressed.then_some((how, Vec2::new(x, y)));
                }
                Heard::Pointer { x, y } => {
                    if let Some((how, from)) = self.drag {
                        let (to, home, height) = (Vec2::new(x, y), self.home, self.size.y);
                        // The picture's pixels need not be square on screen.
                        let by = (to - from) * Vec2::new(home.aspect * height / self.size.x, 1.0);
                        match how {
                            Drag::Turn => self.eye().turn(by, height),
                            Drag::Slide => self.eye().slide(by, height, &home),
                        }
                        self.drag = Some((how, to));
                    }
                }
                Heard::Scroll { dy, .. } => self.eye().approach((dy.clamp(-500.0, 500.0) * 0.004).exp()),
                Heard::Key { usage, pressed: true, .. } => match usage {
                    F => self.frame(),
                    HOME => self.home(),
                    ESCAPE if self.chosen.is_some() => {
                        self.chosen = None;
                        did.push(Did::Chose(None));
                    }
                    _ => (),
                },
                Heard::Lost | Heard::Focus { gained: false } => self.drag = None,
                Heard::Button { .. } | Heard::Key { .. } | Heard::Focus { .. } => (),
            }
        }
        Ok(did)
    }

    /// The thing drawn at a point of the picture: `None` for a point that
    /// says nothing, which is one outside the picture or on a mark.
    #[allow(clippy::option_option)]
    fn find(&mut self, at: Vec2) -> Result<Option<Option<usize>>, String> {
        if !(at.cmpge(Vec2::ZERO).all() && at.cmplt(self.size).all()) {
            return Ok(None);
        }
        // What was asked for before this point is on show first.
        self.show()?;
        let hit = self.game.link_mut().scene().pick(at.x, at.y).map_err(say)?;
        if hit.is_some_and(|hit| self.marks.iter().any(|(mark, _)| mark.hit_by(&hit))) {
            return Ok(None);
        }
        let Some((entity, _)) = self.game.pick(at).map_err(say)? else { return Ok(Some(None)) };
        let Some(name) = self.game.app.world().get::<Name>(entity) else { return Ok(Some(None)) };
        let of = piece_of(name.as_str(), self.things.iter().map(|thing| thing.name.as_str()));
        Ok(Some(of.and_then(|of| self.things.iter().position(|thing| thing.name == of))))
    }

    /// Send what changed. Nothing is sent for a picture that stays.
    pub fn show(&mut self) -> Result<(), String> {
        let view = self.view();
        let want = match self.chosen.and_then(|at| self.things.get(at)).and_then(|thing| thing.at) {
            None => Vec::new(),
            Some(at) => {
                let away = (view.origin.distance(at.centre()) - at.radius()).max(at.radius() * 0.5).max(0.1);
                bars(at, away * THICK).to_vec()
            }
        };
        let link = &mut *self.game.link_mut();
        if want.is_empty() {
            for (mark, _) in std::mem::take(&mut self.marks) {
                link.stage().remove(mark).map_err(say)?;
            }
        } else if self.marks.is_empty() {
            for place in want {
                let mark = link.stage().model(self.cube, self.glow, place).map_err(say)?;
                self.marks.push((mark, place));
            }
        } else {
            for ((mark, had), place) in self.marks.iter_mut().zip(want) {
                if *had != place {
                    link.stage().place(*mark, place).map_err(say)?;
                    *had = place;
                }
            }
        }
        if self.game.app.world().get_resource::<View>() != Some(&view) {
            self.game.app.insert_resource(view);
        }
        self.game.show()
    }

    /// Wait until what was last sent is on show.
    pub fn settle(&mut self) -> Result<(), String> {
        self.show()?;
        self.game.settle()
    }

    /// Leave the scene.
    pub fn quit(self) -> Result<(), String> {
        self.game.quit().map(|_| ()).map_err(say)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_is_of_the_piece_its_name_begins_with() {
        let names = ["crate", "crate/lid", "crates"];
        let of = |model| piece_of(model, names.iter().copied());
        assert_eq!(of("crate"), Some("crate"));
        assert_eq!(of("crate/hinge"), Some("crate"));
        assert_eq!(of("crate/lid/knob"), Some("crate/lid"));
        assert_eq!((of("crated"), of("crates"), of("")), (None, Some("crates"), None));
    }

    #[test]
    fn the_bars_are_the_twelve_edges_of_the_box() {
        let at = Bounds { low: Vec3::new(1.0, 2.0, 3.0), high: Vec3::new(3.0, 5.0, 9.0) };
        let mut edges: Vec<_> = bars(at, 0.0).map(|place| {
            let centre = place.map(|row| row[3]);
            let long = [0, 1, 2].map(|axis| place[axis][axis]);
            // An edge runs along one axis, and is at a side of both others.
            let along = long.iter().position(|side| *side > 0.0).unwrap();
            assert_eq!(long[along], (at.high - at.low)[along]);
            assert_eq!(long.iter().filter(|side| **side > 0.0).count(), 1);
            for axis in 0..3 {
                let sides = if axis == along { vec![at.centre()[axis]] } else { vec![at.low[axis], at.high[axis]] };
                assert!(sides.contains(&centre[axis]), "{centre:?}");
            }
            centre.map(f32::to_bits)
        }).to_vec();
        edges.sort_unstable();
        edges.dedup();
        assert_eq!(edges.len(), 12);
    }
}
