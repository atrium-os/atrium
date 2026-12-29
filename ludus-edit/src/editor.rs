//! The level on show: what the person does over it, and what is marked.

use ludus::bevy_math::Mat4;
use ludus::prelude::*;
use ludus::{Lamps, Scene, Textures};
use ludus_level::{Change, Level, Placing, Shape, Surface};
use ludus_scene::index::Alpha;
use ludus_scene::{Finish, Geometry, Input as Heard, Material, Placement};

use crate::hand::{matrix, Form, Hand, Paint, Pull, Ray};
use crate::{said, Bounds, Eye, Taken, Tool};

/// Fresco's numbers for the pointer's buttons.
const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const MIDDLE: u8 = 3;
/// Either Shift, in the byte of modifiers.
const SHIFT: u8 = 0x22;
const CTRL: u8 = 0x11;
/// Keys by their USB HID usage.
const E: u16 = 0x08;
const F: u16 = 0x09;
const R: u16 = 0x15;
const S: u16 = 0x16;
const W: u16 = 0x1a;
const Y: u16 = 0x1c;
const Z: u16 = 0x1d;
const ESCAPE: u16 = 0x29;
const HOME: u16 = 0x4a;
const LEFT_CTRL: u16 = 0xe0;
const RIGHT_CTRL: u16 = 0xe4;
/// A press on a handle is a drag of it from this many pixels on.
const DRAG: f32 = 3.0;
/// Half the side of the box that stands for a light.
const LIGHT: f32 = 0.15;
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
    /// Chose a piece in the picture, or nothing.
    Chose(Option<String>),
    /// Let go of a handle with the thing at another place, where it is
    /// drawn already.
    Placed(String, Placing),
    /// Took another tool by its key.
    Took(Tool),
    /// Asked by its keys for the last change to be undone, or done again,
    /// or for the level to be saved, or its game to be run.
    Undo,
    Redo,
    Save,
    Run,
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

/// A piece or a light of the level.
struct Thing {
    name: String,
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

fn drawn(place: &Transform) -> Mat4 {
    Mat4::from_scale_rotation_translation(place.scale, place.rotation, place.translation)
}

impl Thing {
    fn new(name: &str, placing: Placing) -> Self {
        Self { name: name.to_owned(), at: None, parts: Vec::new(), worn: Vec::new(), lamp: None, cooked: placing, now: placing, even: false }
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
    /// The chosen thing by a handle, taken at a place of the picture; and
    /// whether the pointer has gone far enough since to mean it.
    Hand(Pull, Vec2, bool),
}

/// What a mark or a handle is drawn as.
type Shown = (Form, Paint, Placement);

pub struct Editor {
    game: Game,
    things: Vec<Thing>,
    /// The picture's size in pixels.
    size: Vec2,
    /// The level's own view, at the picture's shape.
    home: View,
    /// The sky and the sun, as the worker has them.
    sky: [f32; 3],
    sun: Option<ludus_scene::Sun>,
    /// Where it is seen from; none is the level's own view.
    eye: Option<Eye>,
    chosen: Option<usize>,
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
            let shape = usize::try_from(model.geometry).ok().and_then(|at| taken.shapes.get(at).copied().flatten());
            thing.parts.push(Part { entity, which, cooked, shape, material: model.material });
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
            things,
            size,
            home,
            sky: level.sky,
            sun: said::sun(level),
            eye: None,
            chosen: None,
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

    /// What is chosen, by its name in the level.
    pub fn chosen(&self) -> Option<&str> {
        self.chosen.and_then(|at| self.things.get(at)).map(|thing| thing.name.as_str())
    }

    /// The box round a piece or a light of the level, if any of it is drawn.
    pub fn bounds(&self, name: &str) -> Option<Bounds> {
        self.things.iter().find(|thing| thing.name == name)?.at
    }

    /// Choose by name, or nothing. A name the level lacks chooses nothing.
    pub fn choose(&mut self, name: Option<&str>) -> Result<(), String> {
        self.give_back()?;
        self.chosen = name.and_then(|name| self.things.iter().position(|thing| thing.name == name));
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
        Some(self.things.iter().find(|thing| thing.name == name)?.now)
    }

    /// Show what `level` says of where things are, of its lights, its
    /// pieces' finishes, the sky, the sun and the view, which takes no cook.
    /// What the level that was cooked lacks, and what else changed in it,
    /// only a cook shows.
    pub fn arrange(&mut self, level: &Level) -> Result<(), String> {
        self.give_back()?;
        let places: std::collections::HashMap<String, usize> =
            self.things.iter().enumerate().map(|(i, thing)| (thing.name.clone(), i)).collect();
        for piece in &level.pieces {
            let Some(i) = places.get(&piece.name).copied() else { continue };
            if let Some(thing) = self.things.get_mut(i) {
                thing.even = piece.shape == Some(Shape::Ball);
            }
            self.put(i, Placing::from(piece))?;
            self.wear(i, &piece.materials)?;
        }
        let mut shadows = 0;
        for light in &level.lights {
            let Some(i) = places.get(&light.name).copied() else { continue };
            // One a scene does not hold stays as it was; the cook says why.
            let new = said::lamp(light).filter(|lamp| lamp.shadow == 0 || shadows < fresco_3d::MAX_SHADOWED);
            if let Some((new, (lamp, light))) = new.zip(self.things.get_mut(i).and_then(|thing| thing.lamp.as_mut())) {
                shadows += usize::from(new.shadow == 1);
                if *light != new {
                    self.game.link_mut().stage().set_light(*lamp, &new).map_err(say)?;
                    *light = new;
                }
            }
            self.put(i, Placing::from(light))?;
        }
        let (sky, sun) = (level.sky, said::sun(level));
        if self.sky != sky {
            self.game.link_mut().stage().set_environment(&ludus_scene::Environment { radiance: sky }).map_err(say)?;
            self.sky = sky;
        }
        let same = |a: &ludus_scene::Sun, b: &ludus_scene::Sun| (a.direction, a.irradiance) == (b.direction, b.irradiance);
        if let Some(sun) = sun.filter(|sun| !self.sun.as_ref().is_some_and(|was| same(was, sun))) {
            self.game.link_mut().stage().set_sun(&sun).map_err(say)?;
            self.sun = Some(sun);
        }
        if let Some(view) = &level.view {
            // The picture's shape is the window's.
            self.home = View { aspect: self.home.aspect, ..said::view(view) };
        }

        Ok(())
    }

    /// Give a piece the finishes that `changes` make of its file's.
    fn wear(&mut self, i: usize, changes: &std::collections::BTreeMap<String, Change>) -> Result<(), String> {
        let Some(thing) = self.things.get_mut(i) else { return Ok(()) };
        for worn in &mut thing.worn {
            let new = changes.get(&worn.surface.material).cloned().unwrap_or_default();
            if new == worn.now {
                continue;
            }
            let (colour, finish) = said::finish(worn.finish, worn.colour, &new);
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
            worn.now = new;
        }
        Ok(())
    }

    /// Put a thing at `to`, if it can stand so.
    fn put(&mut self, i: usize, to: Placing) -> Result<bool, String> {
        let Some(thing) = self.things.get_mut(i) else { return Ok(false) };
        if thing.now == to {
            return Ok(true);
        }
        let [x, y, z] = to.scale;
        if thing.even && !(x.abs() == y.abs() && y.abs() == z.abs()) {
            return Ok(false);
        }
        let Some(places) = thing.drawn_at(&to) else { return Ok(false) };
        if places.iter().any(|place| place.translation.abs().max_element() > ludus_level::MAX_NUMBER) {
            return Ok(false);
        }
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
        thing.at = thing.round(&places, &thing.now);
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
        match (self.drag.take(), self.chosen) {
            (Some(Drag::Hand(pull, ..)), Some(i)) => self.put(i, pull.was),
            (other, _) => {
                self.drag = other;
                Ok(false)
            }
        }
    }

    /// The chosen thing's handles from where the level is seen now.
    fn hand(&self) -> Option<Hand> {
        // The game says where things are, and nobody else.
        if self.game_has.is_some() {
            return None;
        }
        let thing = self.things.get(self.chosen?)?;
        // A light is a point: it can only be somewhere else.
        let tool = if thing.lamp.is_some() { Tool::Move } else { self.tool };
        Some(Hand::new(tool, &thing.now, &thing.at?, self.view().origin, thing.even))
    }

    /// Take the handle under a point of the picture, if there is one.
    fn take_hand(&mut self, at: Vec2) -> bool {
        let (Some(hand), view) = (self.hand(), self.view()) else { return false };
        let Some(grip) = hand.grip(&view, self.size, at) else { return false };
        let was = self.chosen.and_then(|i| self.things.get(i)).map(|thing| thing.now);
        let pull = was.and_then(|was| Pull::take(&hand, grip, was, &Ray::through(&view, self.size, at)));
        // One that points at the eye is held and does not move.
        self.drag = pull.map(|pull| Drag::Hand(pull, at, false));
        true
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
    /// brings it nearer; the left button drags a handle of what is chosen,
    /// freely while Ctrl is held, and else chooses. W, E and R take the
    /// tool that moves, turns or sizes; F looks at the whole of what is
    /// chosen, Home goes back to the level's view, Escape gives back what
    /// is dragged or chooses nothing. Ctrl with Z, Y and S are told.
    pub fn act(&mut self, events: &[Heard]) -> Result<Vec<Did>, String> {
        let mut did = Vec::new();
        for event in events {
            match *event {
                Heard::Button { x, y, button: LEFT, pressed: true, modifiers } => {
                    self.free = modifiers & CTRL != 0;
                    let at = Vec2::new(x, y);
                    if self.take_hand(at) {
                        continue;
                    }
                    if let Some(found) = self.find(at)? {
                        if found != self.chosen {
                            self.chosen = found;
                            did.push(Did::Chose(self.chosen().map(str::to_owned)));
                        }
                    }
                }
                Heard::Button { button: LEFT, pressed: false, .. } => {
                    if let Some(Drag::Hand(pull, ..)) = &self.drag {
                        let was = pull.was;
                        self.drag = None;
                        if let Some(thing) = self.chosen.and_then(|i| self.things.get(i)).filter(|thing| thing.now != was) {
                            did.push(Did::Placed(thing.name.clone(), thing.now));
                        }
                    }
                }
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
                Heard::Key { usage, pressed: true, modifiers, .. } if modifiers & CTRL != 0 => match usage {
                    Z if modifiers & SHIFT != 0 => did.push(Did::Redo),
                    Z => did.push(Did::Undo),
                    Y => did.push(Did::Redo),
                    S => did.push(Did::Save),
                    R => did.push(Did::Run),
                    _ => (),
                },
                Heard::Key { usage, pressed: true, .. } => match usage {
                    F => self.frame(),
                    HOME => self.home(),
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
                    ESCAPE if self.chosen.is_some() => {
                        self.chosen = None;
                        did.push(Did::Chose(None));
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
            Some(Drag::Hand(pull, from, meant)) => {
                let meant = meant || to.distance(from) >= DRAG;
                if meant {
                    let there = pull.to(&Ray::through(&self.view(), self.size, to), self.free);
                    if let (Some(there), Some(i)) = (there, self.chosen) {
                        self.put(i, there)?;
                    }
                }
                self.drag = Some(Drag::Hand(pull, from, meant));
            }
        }
        Ok(())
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
        let mut want: Vec<Shown> = Vec::new();
        if let Some(at) = self.chosen.and_then(|at| self.things.get(at)).and_then(|thing| thing.at) {
            let away = (view.origin.distance(at.centre()) - at.radius()).max(at.radius() * 0.5).max(0.1);
            want.extend(bars(at, away * THICK).map(|place| (Form::Cube, Paint::All, place)));
        }
        want.extend(self.hand().iter().flat_map(Hand::parts));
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
