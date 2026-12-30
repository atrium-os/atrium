//! The level on show: what the person does over it, and what is marked.

use std::collections::HashSet;

use ludus::bevy_math::Mat4;
use ludus::prelude::*;
use ludus::{Lamps, Scene, Textures};
use ludus_level::{Change, Level, Light, Piece, Placing, Shape, Surface};
use ludus_scene::index::Alpha;
use ludus_scene::{Finish, Geometry, Input as Heard, Material, Placement};

use crate::hand::{band, carried, matrix, shown, stepped, Form, Hand, Paint, Pull, Ray};
use crate::take::mesh_of;
use crate::under::{gap, Triangle};
use crate::{said, Bounds, Eye, Taken, Tool, SNAP_METRES};

/// Fresco's numbers for the pointer's buttons.
const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const MIDDLE: u8 = 3;
/// Either Shift, in the byte of modifiers.
const SHIFT: u8 = 0x22;
const CTRL: u8 = 0x11;
/// The most things that are chosen at once.
pub const MOST: usize = 128;
/// Keys by their USB HID usage.
const A: u16 = 0x04;
const D: u16 = 0x07;
const E: u16 = 0x08;
const F: u16 = 0x09;
const R: u16 = 0x15;
const S: u16 = 0x16;
const W: u16 = 0x1a;
const Y: u16 = 0x1c;
const Z: u16 = 0x1d;
const ESCAPE: u16 = 0x29;
const HOME: u16 = 0x4a;
const DELETE: u16 = 0x4c;
const END: u16 = 0x4d;
const LEFT_CTRL: u16 = 0xe0;
const RIGHT_CTRL: u16 = 0xe4;
/// A press on a handle is a drag of it from this many pixels on.
const DRAG: f32 = 3.0;
/// Half the side of the box that stands for a light.
const LIGHT: f32 = 0.15;
/// How far beside a light its copy stands, and how far over what is looked
/// at a new one, in metres.
const BESIDE: f32 = 1.0;
const OVER: f32 = 2.0;
/// How thick a mark's bars are, for each metre they are away.
const THICK: f32 = 0.004;
/// What the marks and the handles are drawn in, which is light of their own.
const GLOWS: [(Paint, [f32; 3]); 4] = [
    (Paint::All, [1.0, 0.42, 0.04]),
    (Paint::X, [0.9, 0.04, 0.05]),
    (Paint::Y, [0.05, 0.6, 0.06]),
    (Paint::Z, [0.05, 0.16, 1.0]),
];

/// What the person did that the rest of the editor shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Did {
    /// Chose these in the picture, and no others; the last one leads.
    Chose(Vec<String>),
    /// Let go of a handle with things at other places, where they are
    /// drawn already.
    Placed(Vec<(String, Placing)>),
    /// Took another tool by its key.
    Took(Tool),
    /// Asked by its keys for the last change to be undone, or done again,
    /// or for the level to be saved, or its game to be run.
    Undo,
    Redo,
    Save,
    Run,
    /// What was asked for, of the things of these names, for the level's
    /// text: a second of each there; that they go.
    Copy(Vec<(String, Placing)>),
    Remove(Vec<String>),
    /// A new light there.
    Light([f32; 3]),
    /// The new piece asked for by [`Editor::stand_new`], there.
    Piece([f32; 3]),
    /// What is seen now as the game's first view; the angle in degrees.
    View { at: [f32; 3], look_at: [f32; 3], field_of_view: f32 },
    /// What was asked for cannot be, and why.
    Not(String),
}

/// What can be asked for that depends on what is on show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// A copy of what is chosen, beside it.
    Copy,
    /// The chosen thing on what is below it.
    Down,
    /// A new light over what is looked at.
    Light,
    /// What is seen now as the level's view.
    View,
}

/// Which model of the level: by its name, and which of those of that name,
/// from nought, in the level's order.
pub type Which = (String, u32);

/// One model of a piece.
struct Part {
    entity: Entity,
    which: Which,
    /// Where the cooker put it.
    cooked: Transform,
    /// The box of its mesh, as the mesh was made.
    shape: Option<Bounds>,
    /// Its mesh in the editor's folder.
    mesh: Option<[u8; 32]>,
    /// The index's number of its material.
    material: u32,
}

/// A material of a piece, as its file has it but for the numbers a level
/// may change.
struct Worn {
    surface: Surface,
    /// What it is with nothing changed.
    colour: [f32; 3],
    texture: Option<ludus_scene::Texture>,
    finish: Finish,
    /// What the level that is shown changes.
    now: Change,
    /// The piece's own copy in the scene, from its first change on: the
    /// cooked one may be others' too.
    own: Option<Material>,
}

/// The file and the node in it that a piece is.
type Kind = (String, Option<String>);

/// A piece or a light of the level.
struct Thing {
    name: String,
    /// The file and the node a piece is; nothing for a light.
    of: Option<Kind>,
    /// The level that is shown lacks it, and so does the picture. It is
    /// kept: undone, or copied from it, it is there without a cook.
    away: bool,
    /// The box round it, if any of it is drawn.
    at: Option<Bounds>,
    parts: Vec<Part>,
    worn: Vec<Worn>,
    /// Its lamp in the scene, for a light.
    lamp: Option<(ludus_scene::Lamp, ludus_scene::Light)>,
    /// Where the level that was cooked has it, and where it stands now.
    cooked: Placing,
    now: Placing,
    /// It must grow every way at once: a ball's body cannot be an egg.
    even: bool,
}

fn kind(piece: &Piece) -> Kind {
    (piece.file.clone(), piece.node.clone())
}

fn drawn(place: &Transform) -> Mat4 {
    Mat4::from_scale_rotation_translation(place.scale, place.rotation, place.translation)
}

impl Thing {
    fn new(name: &str, placing: Placing) -> Self {
        Self { name: name.to_owned(), of: None, away: false, at: None, parts: Vec::new(), worn: Vec::new(), lamp: None, cooked: placing, now: placing, even: false }
    }

    /// Where its parts are drawn with the thing at `to`. Nothing for a
    /// placing that shears one of them, which a model cannot hold and the
    /// cooker refuses.
    fn drawn_at(&self, to: &Placing) -> Option<Vec<Transform>> {
        if *to == self.cooked {
            return Some(self.parts.iter().map(|part| part.cooked).collect());
        }
        let by = matrix(to) * matrix(&self.cooked).inverse();
        let place = |part: &Part| {
            let whole = by * drawn(&part.cooked);
            let (scale, rotation, translation) = whole.to_scale_rotation_translation();
            let place = Transform { translation, rotation, scale };
            let size = whole.to_cols_array().iter().fold(1.0f32, |m, x| m.max(x.abs()));
            (whole.is_finite() && drawn(&place).abs_diff_eq(whole, 1e-4 * size)).then_some(place)
        };
        self.parts.iter().map(place).collect()
    }

    /// The box round it with its parts at `places`.
    fn round(&self, places: &[Transform], to: &Placing) -> Option<Bounds> {
        if self.lamp.is_some() {
            let at = Vec3::from(to.at);
            return Some(Bounds { low: at - LIGHT, high: at + LIGHT });
        }
        let boxes = self.parts.iter().zip(places).filter_map(|(part, place)| {
            Bounds::round(part.shape?.corners().map(|corner| place.transform_point(corner)))
        });
        boxes.reduce(Bounds::with)
    }
}

enum Drag {
    /// The eye, from the last place of the pointer.
    Turn(Vec2),
    Slide(Vec2),
    /// What is chosen, by a handle or itself.
    Hand(Held),
    /// A frame round what is to be chosen too, between two places of the
    /// picture.
    Band(Vec2, Vec2),
}

/// What is chosen, held by the pointer.
struct Held {
    pull: Pull,
    /// Where in the picture it was taken.
    from: Vec2,
    /// The pointer has gone far enough since to mean it.
    meant: bool,
    /// Each thing that is held, and where it stood.
    was: Vec<(usize, Placing)>,
    /// The one that was pressed, if it was no handle.
    on: Option<usize>,
}

/// The meshes that were read so far, by their hashes.
type Meshes = std::collections::HashMap<[u8; 32], crate::take::Mesh>;

/// What a mark or a handle is drawn as.
type Shown = (Form, Paint, Placement);

pub struct Editor {
    game: Game,
    /// The editor's folder, where the meshes are.
    own: std::path::PathBuf,
    things: Vec<Thing>,
    /// The picture's size in pixels.
    size: Vec2,
    /// The level's own view, at the picture's shape.
    home: View,
    /// The level has one of its own.
    viewed: bool,
    /// The sky and the sun, as the worker has them.
    sky: [f32; 3],
    sun: Option<ludus_scene::Sun>,
    /// Where it is seen from; none is the level's own view.
    eye: Option<Eye>,
    /// What is chosen, each once; the last one leads.
    chosen: Vec<usize>,
    tool: Tool,
    /// The bars of the chosen thing's box and its handles, as the worker
    /// has them.
    marks: Vec<(ludus_scene::Model, Shown)>,
    forms: [(Form, Geometry); 3],
    glows: Vec<(Paint, Material)>,
    drag: Option<Drag>,
    /// Ctrl is held: a drag does not snap.
    free: bool,
    /// Where a running game has the models, while one is followed.
    game_has: Option<std::collections::HashMap<Which, Transform>>,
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

/// The view of a level without one: all of it, from above and in front.
fn whole(all: Option<Bounds>, aspect: f32) -> View {
    let view = View { origin: Vec3::ZERO, rotation: Quat::IDENTITY, field_of_view: 0.7, aspect };
    let mut eye = Eye { target: Vec3::ZERO, distance: 10.0, heading: 0.0, tilt: -0.45 };
    if let Some(all) = all {
        eye.frame(all, &view);
    }
    eye.view(&view)
}

/// A piece's finish as the level changes it.
fn made(worn: &Worn) -> ([f32; 3], Finish) {
    said::finish(worn.finish, worn.colour, &worn.now)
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

        let mut things: Vec<Thing> = Vec::with_capacity(level.pieces.len() + level.lights.len());
        for piece in &level.pieces {
            let mut thing = Thing::new(&piece.name, Placing::from(piece));
            thing.of = Some(kind(piece));
            thing.even = piece.shape == Some(Shape::Ball);
            things.push(thing);
        }
        let mut entities: std::collections::HashMap<String, Vec<(Entity, Transform)>> = std::collections::HashMap::new();
        let world = game.app.world_mut();
        for (entity, name, place) in world.query::<(Entity, &Name, &Transform)>().iter(world) {
            entities.entry(name.as_str().to_owned()).or_default().push((entity, *place));
        }
        for all in entities.values_mut() {
            // In the order they were made, which is the index's.
            all.sort_by_key(|(entity, _)| *entity);
            all.reverse();
        }
        let mut named: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
        for model in &taken.index.models {
            let before = named.entry(&model.name).or_default();
            let which = (model.name.clone(), *before);
            *before += 1;
            let Some((entity, cooked)) = entities.get_mut(&model.name).and_then(Vec::pop) else { continue };
            let of = piece_of(&model.name, level.pieces.iter().map(|piece| piece.name.as_str()));
            let Some(thing) = of.and_then(|of| things.iter_mut().find(|thing| thing.name == of)) else { continue };
            let geometry = usize::try_from(model.geometry).ok();
            let shape = geometry.and_then(|at| taken.shapes.get(at).copied().flatten());
            let mesh = geometry.and_then(|at| taken.index.geometries.get(at).copied());
            thing.parts.push(Part { entity, which, cooked, shape, mesh, material: model.material });
        }
        let textures = game.app.world().get_resource::<Textures>().map(|all| all.0.clone()).unwrap_or_default();
        for surface in &taken.surfaces.all {
            // One a stage draws has no finish in the index.
            let made = taken.index.finishes.iter().find(|finish| finish.material == surface.at);
            let thing = things.iter_mut().find(|thing| thing.name == surface.piece);
            let said = level.pieces.iter().find(|piece| piece.name == surface.piece);
            let base = usize::try_from(surface.at).ok().and_then(|at| taken.index.materials.get(at));
            let (Some(made), Some(thing), Some(said), Some(base)) = (made, thing, said, base) else { continue };
            let finish = ludus::finish_of(made, &textures).map_err(say)?;
            let (colour, finish) = said::finish(finish, base.base_colour, &surface.file);
            let texture = base.texture.and_then(|at| textures.get(usize::try_from(at).ok()?).copied());
            let now = said.materials.get(&surface.material).cloned().unwrap_or_default();
            thing.worn.push(Worn { surface: surface.clone(), colour, texture, finish, now, own: None });
        }
        // The level's own lights come after those of its pieces' files.
        let lamps = game.app.world().get_resource::<Lamps>().map(|lamps| lamps.0.clone()).unwrap_or_default();
        let own = lamps.len().min(taken.index.lights.len()).saturating_sub(level.lights.len());
        for (light, lamp) in level.lights.iter().zip(lamps.into_iter().zip(&taken.index.lights).skip(own)) {
            let mut thing = Thing::new(&light.name, Placing::from(light));
            thing.lamp = Some((lamp.0, lamp.1.clone()));
            things.push(thing);
        }
        for thing in &mut things {
            let places: Vec<Transform> = thing.parts.iter().map(|part| part.cooked).collect();
            thing.at = thing.round(&places, &thing.now);
        }

        let all = things.iter().filter_map(|thing| thing.at).reduce(Bounds::with);
        let seen = game.app.world().get_resource::<View>().copied();
        let home = seen.unwrap_or_else(|| whole(all, size.x / size.y));
        let link = &mut *game.link_mut();
        let tools = taken.tools;
        let mut form = |form, asset| Ok::<_, String>((form, link.stage().geometry_asset(asset).map_err(say)?));
        let forms = [form(Form::Cube, tools.cube)?, form(Form::Cone, tools.cone)?, form(Form::Ring, tools.ring)?];
        // Blended, so that the marks cast no shadow on what they are round.
        let finish = |emissive| Finish {
            metallic: 0.0,
            roughness: 1.0,
            measures: None,
            normal: None,
            normal_scale: 1.0,
            occlusion: None,
            occlusion_strength: 0.0,
            emissive,
            emissive_texture: None,
            opacity: 0.999,
            alpha: Alpha::Blended,
        };
        let mut glow = |(paint, light)| Ok((paint, link.stage().finish([0.0; 3], None, &finish(light)).map_err(say)?));
        let glows = GLOWS.into_iter().map(&mut glow).collect::<Result<Vec<_>, String>>()?;
        let mut editor = Self {
            game,
            own: taken.assets.clone(),
            things,
            size,
            home,
            viewed: level.view.is_some(),
            sky: level.sky,
            sun: said::sun(level),
            eye: None,
            chosen: Vec::new(),
            tool: Tool::Move,
            marks: Vec::new(),
            forms,
            glows,
            drag: None,
            free: false,
            game_has: None,
        };
        editor.game.app.insert_resource(home);
        editor.game.settle()?;
        Ok(editor)
    }

    /// What is chosen, by its name in the level: of several, the last.
    pub fn chosen(&self) -> Option<&str> {
        self.all_chosen().last()
    }
    /// All that is chosen, in the order it was.
    pub fn all_chosen(&self) -> impl Iterator<Item = &str> {
        self.chosen.iter().filter_map(|i| self.things.get(*i)).map(|thing| thing.name.as_str())
    }
    fn chose(&self) -> Did {
        Did::Chose(self.all_chosen().map(str::to_owned).collect())
    }
    /// What is chosen, for a line that is said of it.
    fn who(&self) -> String {
        match (self.chosen.len(), self.chosen()) {
            (0 | 1, name) => name.unwrap_or("nothing").to_owned(),
            (n, _) => format!("{n} things"),
        }
    }
    /// The box round all that is chosen.
    fn round_chosen(&self) -> Option<Bounds> {
        self.chosen.iter().filter_map(|i| self.things.get(*i)?.at).reduce(Bounds::with)
    }

    /// Which thing of the picture has that name.
    fn named(&self, name: &str) -> Option<usize> {
        self.things.iter().position(|thing| !thing.away && thing.name == name)
    }

    /// The box round everything in the picture.
    fn about(&self) -> Option<Bounds> {
        self.things.iter().filter_map(|thing| thing.at).reduce(Bounds::with)
    }

    /// The box round a piece or a light of the level, if any of it is drawn.
    pub fn bounds(&self, name: &str) -> Option<Bounds> {
        self.things.get(self.named(name)?)?.at
    }

    /// Choose these by name, and nothing else, the leading one last. A name
    /// the level lacks chooses nothing, and neither does one past [`MOST`].
    pub fn choose<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
        self.give_back()?;
        let mut once = HashSet::new();
        self.chosen = names.into_iter().filter_map(|name| self.named(name)).filter(|i| once.insert(*i)).take(MOST).collect();
        Ok(())
    }

    /// What the handles do.
    pub fn tool(&self) -> Tool {
        self.tool
    }
    pub fn take_tool(&mut self, tool: Tool) -> Result<(), String> {
        self.give_back()?;
        self.tool = tool;
        Ok(())
    }

    /// Where a piece or a light of the level stands.
    pub fn placing(&self, name: &str) -> Option<Placing> {
        Some(self.things.get(self.named(name)?)?.now)
    }

    /// Show `level`: which things it has and where, its lights, its pieces'
    /// finishes, the sky, the sun and the view, which takes no cook. A piece
    /// of a file and node that no cooked one is, and what else changed in
    /// one, only a cook shows.
    pub fn arrange(&mut self, level: &Level) -> Result<(), String> {
        self.give_back()?;
        let (pieces, lights) = self.matched(level);
        for i in 0..self.things.len() {
            if !pieces.contains(&Some(i)) && !lights.contains(&Some(i)) {
                self.away(i, true)?;
            }
        }
        self.chosen.retain(|i| self.things.get(*i).is_some_and(|thing| !thing.away));
        for (piece, i) in level.pieces.iter().zip(pieces) {
            let i = match i {
                Some(i) => i,
                None => match self.twin(piece)? {
                    Some(i) => i,
                    None => continue,
                },
            };
            self.call(i, &piece.name);
            self.away(i, false)?;
            if let Some(thing) = self.things.get_mut(i) {
                thing.even = piece.shape == Some(Shape::Ball);
            }
            self.put(i, Placing::from(piece))?;
            self.wear(i, &piece.materials)?;
        }
        let mut shadows = 0;
        for (light, i) in level.lights.iter().zip(lights) {
            // One a scene does not hold stays as it was; the cook says why.
            let new = said::lamp(light).filter(|lamp| lamp.shadow == 0 || shadows < fresco_3d::MAX_SHADOWED);
            let i = match (i, &new) {
                (Some(i), _) => i,
                (None, Some(new)) if self.things.iter().filter(|thing| thing.lamp.is_some()).count() < fresco_3d::MAX_LIGHTS => {
                    self.lit(light, new)?
                }
                _ => continue,
            };
            self.call(i, &light.name);
            if let Some((new, thing)) = new.zip(self.things.get_mut(i)) {
                shadows += usize::from(new.shadow == 1);
                thing.away = false;
                if let Some((lamp, light)) = thing.lamp.as_mut().filter(|(_, light)| *light != new) {
                    self.game.link_mut().stage().set_light(*lamp, &new).map_err(say)?;
                    *light = new;
                }
            }
            self.put(i, Placing::from(light))?;
            if let Some(thing) = self.things.get_mut(i).filter(|thing| !thing.away) {
                thing.at = thing.round(&[], &thing.now);
            }
        }
        let (sky, sun) = (level.sky, said::sun(level));
        if self.sky != sky {
            self.game.link_mut().stage().set_environment(&ludus_scene::Environment { radiance: sky }).map_err(say)?;
            self.sky = sky;
        }
        let same = |a: &ludus_scene::Sun, b: &ludus_scene::Sun| (a.direction, a.irradiance) == (b.direction, b.irradiance);
        // A scene's sun stays; one without light is none.
        let set = match (&self.sun, &sun) {
            (Some(was), Some(sun)) if same(was, sun) => None,
            (Some(was), None) => Some(ludus_scene::Sun { irradiance: [0.0; 3], ..*was }),
            (_, sun) => sun.clone(),
        };
        if let Some(set) = set {
            self.game.link_mut().stage().set_sun(&set).map_err(say)?;
            self.sun = sun;
        }
        // The picture's shape is the window's.
        match &level.view {
            Some(view) => self.home = View { aspect: self.home.aspect, ..said::view(view) },
            None if self.viewed => self.home = whole(self.about(), self.home.aspect),
            None => (),
        }
        self.viewed = level.view.is_some();

        Ok(())
    }

    /// For each piece and each light of `level`, the thing that is it, or
    /// can be: that of its name and kind, else one of its kind that the
    /// level has no more, which is how a new name keeps its thing. No thing
    /// is two. A piece of a kind that was never cooked is shown as its name
    /// was until a cook. A thing that is away is taken before a new one is
    /// made, so there are never more than the most that stood at once.
    fn matched(&self, level: &Level) -> (Vec<Option<usize>>, Vec<Option<usize>>) {
        let mut names: std::collections::HashMap<(&str, bool), Vec<usize>> = std::collections::HashMap::new();
        for (i, thing) in self.things.iter().enumerate() {
            names.entry((&thing.name, thing.lamp.is_some())).or_default().push(i);
        }
        let mut free = vec![true; self.things.len()];
        let mut take = |i: usize| free.get_mut(i).is_some_and(std::mem::take);
        let mut by_name = |name: &str, of: Option<&Kind>| {
            let all = names.get(&(name, of.is_none())).map(Vec::as_slice).unwrap_or_default();
            let same = |i: &&usize| self.things.get(**i).is_some_and(|thing| thing.of.as_ref() == of);
            all.iter().find(same).copied().filter(|i| take(*i))
        };
        let kinds: Vec<Kind> = level.pieces.iter().map(kind).collect();
        let mut pieces: Vec<_> = level.pieces.iter().zip(&kinds).map(|(piece, of)| by_name(&piece.name, Some(of))).collect();
        let mut lights: Vec<_> = level.lights.iter().map(|light| by_name(&light.name, None)).collect();
        let mut rest: std::collections::HashMap<Option<&Kind>, Vec<usize>> = std::collections::HashMap::new();
        // From the last, and what is away before what is not: popped, the
        // first of those in the picture comes first.
        for away in [true, false] {
            for (i, thing) in self.things.iter().enumerate().rev() {
                if thing.away == away && free.get(i) == Some(&true) {
                    rest.entry(thing.of.as_ref()).or_default().push(i);
                }
            }
        }
        for (piece, of) in pieces.iter_mut().zip(&kinds) {
            *piece = piece.or_else(|| rest.get_mut(&Some(of))?.pop());
        }
        for light in &mut lights {
            *light = light.or_else(|| rest.get_mut(&None)?.pop());
        }
        let left: HashSet<usize> = rest.into_values().flatten().collect();
        let known: HashSet<&Kind> = self.things.iter().filter_map(|thing| thing.of.as_ref()).collect();
        for ((piece, i), of) in level.pieces.iter().zip(&mut pieces).zip(&kinds) {
            if i.is_none() && !known.contains(of) {
                let all = names.get(&(piece.name.as_str(), false)).map(Vec::as_slice).unwrap_or_default();
                *i = all.iter().copied().find(|i| left.contains(i) && self.things.get(*i).is_some_and(|thing| !thing.away));
            }
        }
        (pieces, lights)
    }

    /// Give a thing another name.
    fn call(&mut self, i: usize, name: &str) {
        let Some(thing) = self.things.get_mut(i).filter(|thing| thing.name != name) else { return };
        for part in &mut thing.parts {
            let rest = part.which.0.strip_prefix(&thing.name).unwrap_or_default();
            part.which.0 = format!("{name}{rest}");
            self.game.app.world_mut().entity_mut(part.entity).insert(Name::new(part.which.0.clone()));
        }
        thing.name = name.to_owned();
    }

    /// Take a thing out of the picture, or bring it back where it stood.
    fn away(&mut self, i: usize, away: bool) -> Result<(), String> {
        let Some(thing) = self.things.get_mut(i).filter(|thing| thing.away != away) else { return Ok(()) };
        thing.away = away;
        for part in &thing.parts {
            self.game.show_entity(part.entity, !away).map_err(say)?;
        }
        if let Some((lamp, light)) = thing.lamp.as_mut().filter(|_| away) {
            // A scene's light stays; one without power is none.
            *light = ludus_scene::Light { position: light.position, power: [0.0; 3], range: 1.0, spot: 0, direction: [0.0; 3], cone: [0.0; 2], shadow: 0 };
            self.game.link_mut().stage().set_light(*lamp, light).map_err(say)?;
        }
        thing.at = None;
        if let Some(places) = (!away).then(|| thing.drawn_at(&thing.now)).flatten() {
            self.stand(i, places);
        }
        Ok(())
    }

    /// A new thing for `piece`, like one of its file and node, if there is
    /// one.
    fn twin(&mut self, piece: &Piece) -> Result<Option<usize>, String> {
        let of = kind(piece);
        let Some(like) = self.things.iter().find(|thing| thing.of.as_ref() == Some(&of)) else { return Ok(None) };
        let mut thing = Thing { of: Some(of), at: like.at, ..Thing::new(&like.name, like.now) };
        thing.cooked = like.cooked;
        let places = like.drawn_at(&like.now).unwrap_or_else(|| like.parts.iter().map(|part| part.cooked).collect());
        for (part, place) in like.parts.iter().zip(places) {
            let entity = self.game.twin(part.entity, place).map_err(say)?;
            thing.parts.push(Part { entity, which: part.which.clone(), ..*part });
        }
        for worn in &like.worn {
            let mut new = Worn { surface: worn.surface.clone(), now: worn.now.clone(), own: None, ..*worn };
            if worn.own.is_some() {
                // The first one's own is not this one's to change.
                let (colour, finish) = made(&new);
                let own = self.game.link_mut().stage().finish(colour, new.texture, &finish).map_err(say)?;
                for part in thing.parts.iter().filter(|part| part.material == new.surface.at) {
                    self.game.dress(part.entity, own).map_err(say)?;
                }
                new.own = Some(own);
            }
            thing.worn.push(new);
        }
        self.things.push(thing);
        Ok(Some(self.things.len() - 1))
    }

    /// A new thing for `light`.
    fn lit(&mut self, light: &Light, lamp: &ludus_scene::Light) -> Result<usize, String> {
        let mut thing = Thing::new(&light.name, Placing::from(light));
        thing.lamp = Some((self.game.link_mut().stage().light(lamp).map_err(say)?, lamp.clone()));
        self.things.push(thing);
        Ok(self.things.len() - 1)
    }

    /// Give a piece the finishes that `changes` make of its file's.
    fn wear(&mut self, i: usize, changes: &std::collections::BTreeMap<String, Change>) -> Result<(), String> {
        let Some(thing) = self.things.get_mut(i) else { return Ok(()) };
        for worn in &mut thing.worn {
            let new = changes.get(&worn.surface.material).cloned().unwrap_or_default();
            if new == worn.now {
                continue;
            }
            worn.now = new;
            let (colour, finish) = made(worn);
            match worn.own {
                Some(own) => self.game.link_mut().stage().set_finish(own, colour, worn.texture, &finish).map_err(say)?,
                None => {
                    let own = self.game.link_mut().stage().finish(colour, worn.texture, &finish).map_err(say)?;
                    for part in thing.parts.iter().filter(|part| part.material == worn.surface.at) {
                        self.game.dress(part.entity, own).map_err(say)?;
                    }
                    worn.own = Some(own);
                }
            }
        }
        Ok(())
    }

    /// Where a thing's parts are with it at `to`, if it can stand so.
    fn parts_at(&self, i: usize, to: &Placing) -> Option<Vec<Transform>> {
        let thing = self.things.get(i)?;
        let [x, y, z] = to.scale;
        if thing.even && !(x.abs() == y.abs() && y.abs() == z.abs()) {
            return None;
        }
        thing.drawn_at(to).filter(|places| places.iter().all(|place| place.translation.abs().max_element() <= ludus_level::MAX_NUMBER))
    }

    /// Put each of these at its place, or none if one can't stand so.
    fn put_all(&mut self, all: &[(usize, Placing)]) -> Result<bool, String> {
        let can = all.iter().all(|(i, to)| self.parts_at(*i, to).is_some());
        for (i, to) in all.iter().filter(|_| can) {
            self.put(*i, *to)?;
        }
        Ok(can)
    }

    /// Put a thing at `to`, if it can stand so.
    fn put(&mut self, i: usize, to: Placing) -> Result<bool, String> {
        if self.things.get(i).is_some_and(|thing| thing.now == to) {
            return Ok(true);
        }
        let Some(places) = self.parts_at(i, &to) else { return Ok(false) };
        let Some(thing) = self.things.get_mut(i) else { return Ok(false) };
        if let Some((lamp, light)) = &mut thing.lamp {
            light.position = to.at;
            self.game.link_mut().stage().set_light(*lamp, light).map_err(say)?;
        }
        thing.now = to;
        self.stand(i, places);
        Ok(true)
    }

    /// Draw a thing's parts at `places`, but for those a followed game has
    /// somewhere else.
    fn stand(&mut self, i: usize, mut places: Vec<Transform>) {
        let Some(thing) = self.things.get_mut(i) else { return };
        for (part, place) in thing.parts.iter().zip(&mut places) {
            if let Some(there) = self.game_has.as_ref().and_then(|all| all.get(&part.which)) {
                *place = *there;
            }
            if let Some(mut at) = self.game.app.world_mut().get_mut::<Transform>(part.entity) {
                *at = *place;
            }
        }
        thing.at = if thing.away { None } else { thing.round(&places, &thing.now) };
    }

    /// Show the models a running game told of where it has them: from the
    /// first call on the game is followed, and nothing can be dragged. What
    /// a level says goes on being taken, and shows once `None` ends it.
    pub fn follow(&mut self, told: Option<Vec<(Which, Transform)>>) -> Result<(), String> {
        self.give_back()?;
        let of: std::collections::HashSet<String> = match told {
            Some(told) => {
                let names = told.iter().map(|((name, _), _)| name.clone()).collect();
                self.game_has.get_or_insert_default().extend(told);
                names
            }
            None => self.game_has.take().unwrap_or_default().into_keys().map(|(name, _)| name).collect(),
        };
        for i in 0..self.things.len() {
            let Some(thing) = self.things.get(i).filter(|thing| thing.parts.iter().any(|part| of.contains(&part.which.0))) else { continue };
            // It stands so already, so it can.
            if let Some(places) = thing.drawn_at(&thing.now) {
                self.stand(i, places);
            }
        }
        Ok(())
    }

    /// End a drag of a handle as if it had not been.
    fn give_back(&mut self) -> Result<bool, String> {
        match self.drag.take() {
            Some(Drag::Hand(held)) => self.put_all(&held.was),
            other => {
                self.drag = other;
                Ok(false)
            }
        }
    }

    /// Where what is chosen stands, for its handles: one thing where it
    /// does, several where the leading one does, as a thing of no turn and
    /// no size of its own.
    fn stands(&self) -> Option<Placing> {
        let now = self.things.get(*self.chosen.last()?)?.now;
        Some(if self.chosen.len() == 1 { now } else { Placing { at: now.at, turn: [0.0; 3], scale: [1.0; 3] } })
    }

    /// The handles of what is chosen from where the level is seen now.
    fn hand(&self) -> Option<Hand> {
        // The game says where things are, and nobody else.
        if self.game_has.is_some() {
            return None;
        }
        // A light is a point: it can only be somewhere else.
        let points = self.chosen.iter().filter_map(|i| self.things.get(*i)).all(|thing| thing.lamp.is_some());
        let several = self.chosen.len() > 1;
        let tool = if points && !several { Tool::Move } else { self.tool };
        // Several grow every way at once, or a turned one would be sheared.
        let even = several || self.things.get(*self.chosen.last()?)?.even;
        Some(Hand::new(tool, &self.stands()?, &self.round_chosen()?, self.view().origin, even))
    }

    /// Take the handle under a point of the picture, if there is one.
    fn take_hand(&mut self, at: Vec2) -> bool {
        let (Some(hand), view) = (self.hand(), self.view()) else { return false };
        let Some(grip) = hand.grip(&view, self.size, at) else { return false };
        let pull = self.stands().and_then(|was| Pull::take(&hand, grip, was, &Ray::through(&view, self.size, at)));
        // One that points at the eye is held and does not move.
        self.drag = pull.map(|pull| self.held(pull, at, None));
        true
    }

    /// What is chosen, held from the place `from` of the picture on.
    fn held(&self, pull: Pull, from: Vec2, on: Option<usize>) -> Drag {
        let was = self.chosen.iter().filter_map(|i| Some((*i, self.things.get(*i)?.now))).collect();
        Drag::Hand(Held { pull, from, meant: false, was, on })
    }

    /// Choose what is pressed at `at` too, or no more if it is chosen.
    fn also(&mut self, at: Vec2) -> Result<Option<Did>, String> {
        let Some(Some((i, _))) = self.find(at)? else { return Ok(None) };
        match self.chosen.iter().position(|has| *has == i) {
            Some(had) => drop(self.chosen.remove(had)),
            None => return Ok(Some(self.add([i]))),
        }
        Ok(Some(self.chose()))
    }

    /// Choose these too.
    fn add(&mut self, all: impl IntoIterator<Item = usize>) -> Did {
        let had: HashSet<usize> = self.chosen.iter().copied().collect();
        self.chosen.extend(all.into_iter().filter(|i| !had.contains(i)));
        if self.chosen.len() > MOST {
            self.chosen.truncate(MOST);
        }
        self.chose()
    }

    /// The things that are wholly within a frame of the picture. What
    /// reaches out of it, as a floor does under what stands on it, is not
    /// meant.
    fn within(&self, from: Vec2, to: Vec2) -> Vec<usize> {
        let (view, low, high) = (self.view(), from.min(to), from.max(to));
        let inside = |corner: Vec3| shown(&view, self.size, corner).is_some_and(|at| at.cmpge(low).all() && at.cmple(high).all());
        let all = self.things.iter().enumerate();
        all.filter(|(_, thing)| thing.at.is_some_and(|at| at.corners().into_iter().all(inside))).map(|(i, _)| i).collect()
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
        let at = if self.chosen.is_empty() { self.about() } else { self.round_chosen() };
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
        let (about, home) = (self.about(), self.home);
        self.eye.get_or_insert_with(|| Eye::of(&home, about))
    }

    /// Take what the person did over the picture, without waiting.
    pub fn hear(&mut self) -> Result<Vec<Did>, String> {
        let events = self.game.link_mut().scene().input().map_err(say)?;
        self.act(&events)
    }

    /// Do as `events` say: the right button turns the eye about what it
    /// looks at, with Shift or by the middle button it slides, the wheel
    /// brings it nearer; the left button drags a handle of what is chosen,
    /// or with the tool that moves the chosen thing itself over the ground,
    /// freely while Ctrl is held, and else chooses; with Shift it chooses
    /// what it presses too, or all within the frame it draws. W, E and R take the
    /// tool that moves, turns or sizes; F looks at the whole of what is
    /// chosen, Home goes back to the level's view, Escape gives back what
    /// is dragged or chooses nothing. End sets what is chosen down on what is
    /// below it. Ctrl with A chooses everything; with D, Z, Y and S it is
    /// told, and so is Delete.
    pub fn act(&mut self, events: &[Heard]) -> Result<Vec<Did>, String> {
        let mut did = Vec::new();
        for event in events {
            match *event {
                Heard::Button { x, y, button: LEFT, pressed: true, modifiers } => {
                    self.free = modifiers & CTRL != 0;
                    let at = Vec2::new(x, y);
                    // One whose end was not heard is none.
                    self.give_back()?;
                    if modifiers & SHIFT != 0 {
                        self.drag = Some(Drag::Band(at, at));
                        continue;
                    }
                    if self.take_hand(at) {
                        continue;
                    }
                    let Some(found) = self.find(at)? else { continue };
                    if let Some((i, far)) = found.filter(|(i, _)| self.chosen.contains(i)) {
                        // What is chosen can be moved by itself too, and all
                        // of it by any one.
                        if let Some(stands) = self.stands().filter(|_| self.tool == Tool::Move && self.game_has.is_none()) {
                            let on = Ray::through(&self.view(), self.size, at).at(far);
                            self.drag = Some(self.held(Pull::over(stands, on), at, Some(i)));
                        }
                    } else if found.is_some() || !self.chosen.is_empty() {
                        self.chosen = found.map(|(i, _)| i).into_iter().collect();
                        did.push(self.chose());
                    }
                }
                Heard::Button { button: LEFT, pressed: false, .. } => match self.drag.take() {
                    Some(Drag::Hand(held)) => {
                        let now = |(i, was): &(usize, Placing)| {
                            let thing = self.things.get(*i).filter(|thing| thing.now != *was)?;
                            Some((thing.name.clone(), thing.now))
                        };
                        let moved: Vec<_> = held.was.iter().filter_map(now).collect();
                        if !moved.is_empty() {
                            did.push(Did::Placed(moved));
                        } else if let Some(on) = held.on.filter(|_| held.pull.itself() && !held.meant && held.was.len() > 1) {
                            // Pressed and not dragged, it alone was meant.
                            self.chosen = vec![on];
                            did.push(self.chose());
                        }
                    }
                    Some(Drag::Band(from, to)) if from.distance(to) < DRAG => did.extend(self.also(from)?),
                    Some(Drag::Band(from, to)) => {
                        let (had, all) = (self.chosen.len(), self.within(from, to));
                        let chose = self.add(all);
                        if self.chosen.len() != had {
                            did.push(chose);
                        }
                    }
                    other => self.drag = other,
                },
                Heard::Button { x, y, button: button @ (RIGHT | MIDDLE), pressed, modifiers } => {
                    // A handle that is held is let go of first.
                    if !matches!(self.drag, Some(Drag::Hand(..))) {
                        let at = Vec2::new(x, y);
                        let slides = button == MIDDLE || modifiers & SHIFT != 0;
                        self.drag = pressed.then_some(if slides { Drag::Slide(at) } else { Drag::Turn(at) });
                    }
                }
                Heard::Pointer { x, y } => self.point(Vec2::new(x, y))?,
                Heard::Scroll { dy, .. } => self.eye().approach((dy.clamp(-500.0, 500.0) * 0.004).exp()),
                Heard::Key { usage: LEFT_CTRL | RIGHT_CTRL, pressed, .. } => self.free = pressed,
                // Held down, a key undoes on and on, and does all else once.
                Heard::Key { usage, pressed: true, repeat: true, modifiers } if modifiers & CTRL == 0 || !matches!(usage, Z | Y) => (),
                Heard::Key { usage, pressed: true, modifiers, .. } if modifiers & CTRL != 0 => match usage {
                    Z if modifiers & SHIFT != 0 => did.push(Did::Redo),
                    Z => did.push(Did::Undo),
                    Y => did.push(Did::Redo),
                    S => did.push(Did::Save),
                    A => {
                        self.give_back()?;
                        let all: Vec<usize> = self.things.iter().enumerate().filter(|(_, thing)| !thing.away).map(|(i, _)| i).collect();
                        let many = all.len() > MOST;
                        did.push(self.add(all));
                        if many {
                            did.push(Did::Not(format!("at most {MOST} things are chosen at once")));
                        }
                    }
                    D => did.extend(self.ask(Ask::Copy)?),
                    R => did.push(Did::Run),
                    _ => (),
                },
                Heard::Key { usage, pressed: true, .. } => match usage {
                    F => self.frame(),
                    HOME => self.home(),
                    END => did.extend(self.ask(Ask::Down)?),
                    DELETE if !self.chosen.is_empty() => did.push(Did::Remove(self.all_chosen().map(str::to_owned).collect())),
                    W | E | R => {
                        let tool = match usage {
                            W => Tool::Move,
                            E => Tool::Turn,
                            _ => Tool::Size,
                        };
                        // The hand that drags keeps its tool.
                        if self.drag.is_none() && tool != self.tool {
                            self.tool = tool;
                            did.push(Did::Took(tool));
                        }
                    }
                    ESCAPE if matches!(self.drag, Some(Drag::Hand(..))) => {
                        self.give_back()?;
                    }
                    ESCAPE if matches!(self.drag, Some(Drag::Band(..))) => self.drag = None,
                    ESCAPE if !self.chosen.is_empty() => {
                        self.chosen.clear();
                        did.push(self.chose());
                    }
                    _ => (),
                },
                // Whether the button was let go of is not known: what was
                // being dragged goes back.
                Heard::Lost | Heard::Focus { gained: false } => {
                    self.free = false;
                    if !self.give_back()? {
                        self.drag = None;
                    }
                }
                Heard::Button { .. } | Heard::Key { .. } | Heard::Focus { .. } => (),
            }
        }
        Ok(did)
    }

    /// What comes of `ask`: something for the level's text, or why not.
    /// Nothing where it is of what is chosen and nothing is.
    pub fn ask(&mut self, ask: Ask) -> Result<Option<Did>, String> {
        self.give_back()?;
        let near = |x: f32| stepped(x, SNAP_METRES).clamp(-ludus_level::MAX_NUMBER, ludus_level::MAX_NUMBER);
        Ok(match ask {
            Ask::Copy => {
                let all: Vec<(&str, Placing)> = self.chosen.iter().filter_map(|i| self.things.get(*i)).map(|thing| (thing.name.as_str(), thing.now)).collect();
                let points = self.chosen.iter().filter_map(|i| self.things.get(*i)).all(|thing| thing.lamp.is_some());
                let wide = self.round_chosen().filter(|_| !points).map_or(BESIDE, |at| at.high.x - at.low.x);
                let wide = (wide / SNAP_METRES - 1e-3).ceil().max(1.0) * SNAP_METRES;
                // Not where one stands already, such as the copy before.
                let beside = |[x, y, z]: [f32; 3], k: u8| [stepped(x + wide * f32::from(k), 0.001), y, z];
                let taken = |at: [f32; 3]| self.things.iter().any(|other| !other.away && Vec3::from(other.now.at).distance(Vec3::from(at)) < SNAP_METRES / 2.0);
                let k = (1..=64).find(|k| !all.iter().any(|(_, now)| taken(beside(now.at, *k)))).unwrap_or(64);
                let copies: Vec<_> = all.into_iter().map(|(name, now)| (name.to_owned(), Placing { at: beside(now.at, k), ..now })).collect();
                (!copies.is_empty()).then_some(Did::Copy(copies))
            }
            Ask::Down if self.chosen.is_empty() => None,
            Ask::Down => Some(self.down()?),
            Ask::Light => {
                let (about, home) = (self.about(), self.home);
                let target = self.eye.unwrap_or_else(|| Eye::of(&home, about)).target;
                Some(Did::Light([near(target.x), near(target.y + OVER), near(target.z)]))
            }
            Ask::View => {
                let (view, about) = (self.view(), self.about());
                let target = self.eye.unwrap_or_else(|| Eye::of(&view, about)).target;
                let row = |at: Vec3| at.to_array().map(|x| stepped(x, 0.001));
                let field_of_view = stepped(view.field_of_view.to_degrees(), 0.01);
                Some(Did::View { at: row(view.origin), look_at: row(target), field_of_view })
            }
        })
    }

    /// The triangles of a thing as it stands, in the world.
    fn triangles(&self, thing: &Thing, meshes: &mut Meshes) -> Result<Vec<Triangle>, String> {
        let mut all = Vec::new();
        for part in &thing.parts {
            let (Some(hash), Some(place)) = (part.mesh, self.game.transform(part.entity)) else { continue };
            let (points, triangles) = match meshes.entry(hash) {
                std::collections::hash_map::Entry::Occupied(had) => had.into_mut(),
                std::collections::hash_map::Entry::Vacant(new) => new.insert(mesh_of(&self.own, &hash)?),
            };
            let points: Vec<Vec3> = points.iter().map(|p| place.transform_point(*p)).collect();
            // A mirrored one goes round the other way.
            let mirrored = place.scale.x * place.scale.y * place.scale.z < 0.0;
            all.extend(triangles.iter().filter_map(|t| {
                let [a, b, c] = t.map(|at| usize::try_from(at).ok().and_then(|at| points.get(at)).copied());
                let (a, b, c) = (a?, b?, c?);
                Some(if mirrored { [a, c, b] } else { [a, b, c] })
            }));
        }
        Ok(all)
    }

    /// The triangles of all that is over or under `over` and not `but`. The
    /// meshes of the rest are not read.
    fn beneath(&self, over: &Bounds, but: &[usize], meshes: &mut Meshes) -> Result<Vec<Triangle>, String> {
        let beside = |at: &Bounds| at.high.x < over.low.x || at.low.x > over.high.x || at.high.z < over.low.z || at.low.z > over.high.z;
        let mut all = Vec::new();
        for (k, other) in self.things.iter().enumerate() {
            if !but.contains(&k) && other.at.is_some_and(|at| !beside(&at)) {
                all.extend(self.triangles(other, meshes)?);
            }
        }
        Ok(all)
    }

    /// Set what is chosen down on the highest of what is below it: several
    /// as they stand, until the first of them is stopped.
    fn down(&mut self) -> Result<Did, String> {
        let who = self.who();
        if self.game_has.is_some() {
            return Ok(Did::Not("the running game says where things are".into()));
        }
        let (mut meshes, mut least, mut solid) = (Meshes::new(), None::<f32>, false);
        for thing in self.chosen.iter().filter_map(|i| self.things.get(*i)).filter(|thing| thing.lamp.is_none()) {
            let Some(over) = thing.at else { continue };
            solid = true;
            let (mine, others) = (self.triangles(thing, &mut meshes)?, self.beneath(&over, &self.chosen, &mut meshes)?);
            if let Some(gap) = gap(&over, mine.into_iter(), others.into_iter()) {
                least = Some(least.map_or(gap, |least| least.min(gap)));
            }
        }
        let Some(gap) = least else {
            return Ok(Did::Not(if solid { format!("there is nothing below {who}") } else { format!("{who} has nothing to stand on") }));
        };
        let lower = |i: &usize| {
            let now = self.things.get(*i)?.now;
            Some((*i, Placing { at: [now.at[0], stepped(now.at[1] - gap, 0.001), now.at[2]], ..now }))
        };
        let to: Vec<_> = self.chosen.iter().filter_map(lower).collect();
        if !self.put_all(&to)? {
            return Ok(Did::Not(format!("{who} can't stand there")));
        }
        Ok(Did::Placed(to.into_iter().filter_map(|(i, to)| Some((self.things.get(i)?.name.clone(), to))).collect()))
    }

    /// Where a new piece that is as large as `shape` about its own origin
    /// goes: on what the middle of the picture shows, by the steps things
    /// are moved in, standing on the highest of what is under it there.
    pub fn stand_new(&mut self, shape: Bounds) -> Result<Did, String> {
        self.give_back()?;
        self.show()?;
        let middle = self.size / 2.0;
        let hit = self.game.pick(middle).map_err(say)?;
        let on = match hit {
            Some((_, far)) => Ray::through(&self.view(), self.size, middle).at(far),
            None => {
                let (about, home) = (self.about(), self.home);
                self.eye.unwrap_or_else(|| Eye::of(&home, about)).target
            }
        };
        let near = |x: f32| stepped(x, SNAP_METRES);
        let at = Vec3::new(near(on.x), on.y - shape.low.y, near(on.z));
        let over = Bounds { low: at + shape.low, high: at + shape.high };
        let ([a, c], y) = ([over.low, over.high], over.low.y);
        let corner = |x: f32, z: f32| Vec3::new(x, y, z);
        let foot = [[corner(a.x, a.z), corner(a.x, c.z), corner(c.x, c.z)], [corner(a.x, a.z), corner(c.x, c.z), corner(c.x, a.z)]];
        let others = self.beneath(&over, &[], &mut Meshes::new())?;
        let gap = gap(&over, foot.into_iter(), others.into_iter()).unwrap_or(0.0);
        let at = at.with_y(stepped(at.y - gap, 0.001));
        Ok(if at.is_finite() && at.abs().max_element() <= ludus_level::MAX_NUMBER {
            Did::Piece(at.to_array())
        } else {
            Did::Not("the picture looks at nothing a piece can stand on".into())
        })
    }

    /// The pointer is at `to`: what is dragged follows it.
    fn point(&mut self, to: Vec2) -> Result<(), String> {
        let (home, height) = (self.home, self.size.y);
        // The picture's pixels need not be square on screen.
        let square = Vec2::new(home.aspect * height / self.size.x, 1.0);
        match self.drag.take() {
            None => (),
            Some(Drag::Turn(from)) => {
                self.eye().turn((to - from) * square, height);
                self.drag = Some(Drag::Turn(to));
            }
            Some(Drag::Slide(from)) => {
                self.eye().slide((to - from) * square, height, &home);
                self.drag = Some(Drag::Slide(to));
            }
            Some(Drag::Band(from, _)) => self.drag = Some(Drag::Band(from, to)),
            Some(Drag::Hand(mut held)) => {
                held.meant |= to.distance(held.from) >= DRAG;
                let there = held.pull.to(&Ray::through(&self.view(), self.size, to), self.free).filter(|_| held.meant);
                if let Some(there) = there {
                    let go = |(i, was): &(usize, Placing)| {
                        let light = self.things.get(*i)?.lamp.is_some();
                        Some((*i, if held.was.len() == 1 { there } else { carried(was, &held.pull.was, &there, light) }))
                    };
                    let all: Vec<_> = held.was.iter().filter_map(go).collect();
                    self.put_all(&all)?;
                }
                self.drag = Some(Drag::Hand(held));
            }
        }
        Ok(())
    }

    /// The thing drawn at a point of the picture, and how many metres from
    /// the eye: `None` for a point that says nothing, which is one outside
    /// the picture or on a mark.
    #[allow(clippy::option_option)]
    fn find(&mut self, at: Vec2) -> Result<Option<Option<(usize, f32)>>, String> {
        if !(at.cmpge(Vec2::ZERO).all() && at.cmplt(self.size).all()) {
            return Ok(None);
        }
        // What was asked for before this point is on show first.
        self.show()?;
        let hit = self.game.link_mut().scene().pick(at.x, at.y).map_err(say)?;
        if hit.is_some_and(|hit| self.marks.iter().any(|(mark, _)| mark.hit_by(&hit))) {
            return Ok(None);
        }
        let Some((entity, far)) = self.game.pick(at).map_err(say)? else { return Ok(Some(None)) };
        let Some(name) = self.game.app.world().get::<Name>(entity) else { return Ok(Some(None)) };
        let of = piece_of(name.as_str(), self.things.iter().filter(|thing| !thing.away).map(|thing| thing.name.as_str()));
        Ok(Some(of.and_then(|of| self.named(of)).map(|i| (i, far))))
    }

    /// Send what changed. Nothing is sent for a picture that stays.
    pub fn show(&mut self) -> Result<(), String> {
        let view = self.view();
        let mut want: Vec<Shown> = Vec::new();
        for at in self.chosen.iter().filter_map(|i| self.things.get(*i)?.at) {
            let away = (view.origin.distance(at.centre()) - at.radius()).max(at.radius() * 0.5).max(0.1);
            want.extend(bars(at, away * THICK).map(|place| (Form::Cube, Paint::All, place)));
        }
        want.extend(self.hand().iter().flat_map(Hand::parts));
        if let Some(Drag::Band(from, to)) = self.drag {
            want.extend(band(&view, self.size, from, to).map(|place| (Form::Cube, Paint::All, place)));
        }
        let link = &mut *self.game.link_mut();
        let same = self.marks.len() == want.len() && self.marks.iter().zip(&want).all(|((_, a), b)| (a.0, a.1) == (b.0, b.1));
        if !same {
            for (mark, _) in std::mem::take(&mut self.marks) {
                link.stage().remove(mark).map_err(say)?;
            }
            for shown in want {
                let (form, paint, place) = shown;
                let form = self.forms.iter().find(|(this, _)| *this == form).map(|(_, geometry)| *geometry);
                let glow = self.glows.iter().find(|(this, _)| *this == paint).map(|(_, glow)| *glow);
                let (Some(form), Some(glow)) = (form, glow) else { continue };
                self.marks.push((link.stage().model(form, glow, place).map_err(say)?, shown));
            }
        } else {
            for ((mark, had), shown) in self.marks.iter_mut().zip(want) {
                if had.2 != shown.2 {
                    link.stage().place(*mark, shown.2).map_err(say)?;
                    *had = shown;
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
