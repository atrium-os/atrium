//! Ludus, the game engine runtime (docs/spec/ludus.md §7).
//!
//! A game is entities and systems. The runtime gives them time, physics and
//! input, and draws the world by describing it: once a frame, a system turns
//! every placement that changed into a scene edit and commits them together
//! (`ludus-scene`). Nothing here parses glTF or an image or holds a GPU
//! handle; a level arrives cooked, as a scene index naming assets by hash.
//! [`play::play`] is the whole of a game started the ordinary way but its
//! rules.
//!
//! ```text
//! FixedUpdate   Simulate::Control   the game's own systems: read Input, push bodies
//!               Simulate::Animate   clips move on, and pose their rigs and morphs
//!               Simulate::Physics   one physics step
//!               Simulate::Settle    bodies' poses written to their Transforms
//! PostUpdate    Draw                changed Transforms, Rigs and View to scene edits, one commit
//! ```

pub mod anim;
pub mod host;
pub mod levels;
pub mod live;
pub mod menu;
pub mod play;
pub mod save;
pub mod sound;
pub mod system;
mod level;
pub mod limb;
mod limp;
mod morph;
mod physics;
mod values;
pub mod walk;

use std::collections::{BTreeSet, HashMap};

use bevy_app::{App, FixedLast, FixedUpdate, PostUpdate};
use bevy_ecs::prelude::*;
use bevy_math::{Mat3, Mat4, Quat, Vec2, Vec3};
use bevy_time::{Fixed, Time, TimePlugin, TimeUpdateStrategy, Virtual};
use bevy_transform::components::Transform;
use ludus_scene::{Camera, Placement};

pub use levels::Levels;
pub use limb::Stance;
pub use limp::{Bend, Limp, Part, Ragdoll};
pub use level::{finish_of, Lamps, Level, Shine, Textures};
pub use ludus_scene::index::{self, Index};
pub use ludus_scene::{Lamp, Light, Scene};
/// The mathematics that [`Transform`](prelude::Transform) and [`View`] are in.
pub use bevy_math;
/// The most [`Game::pick`]s a game may make between two frames: each waits
/// for the worker, which draws nothing meanwhile.
pub const MAX_PICKS: u32 = 16;
/// One thing the player did over the scene.
pub use ludus_scene::Input as Heard;
pub use morph::{Morph, MorphAnimator};
pub use physics::{Body, Physics};
pub use values::Values;
pub use walk::Walker;

/// What a game needs in scope.
pub mod prelude {
    pub use crate::anim::{Animator, Clips};
    pub use crate::menu::Controls;
    pub use crate::play::Headline;
    pub use crate::sound::Sounds;
    pub use crate::{Body, Button, Clock, Draw, Drawn, Game, Input, Levels, Limp, Look, Morph, MorphAnimator, Physics, Ragdoll, Rig, Row, Shine, Simulate, Spray, Stance, Values, View, Walker};
    pub use ludus_scene::{EmitterParams, BLEND_ADD, BLEND_OVER};
    pub use bevy_app::{App, FixedUpdate, PostUpdate, Update};
    pub use bevy_ecs::prelude::*;
    pub use bevy_math::{Quat, Vec2, Vec3};
    pub use bevy_time::{Fixed, Time};
    pub use bevy_transform::components::Transform;
}

/// The simulation steps a second.
pub const TICK_RATE: f64 = 60.0;

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Simulate {
    Control,
    Animate,
    Physics,
    Settle,
}

/// The system set that sends the frame's edits.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Draw;

/// An entity the worker draws. Its `Transform` is where.
#[derive(Component, Clone, Copy, Debug)]
pub struct Drawn {
    model: ludus_scene::Model,
    /// Where the worker has it, so that a placement goes once.
    sent: Placement,
}
impl Drawn {
    /// A model already placed at `at` in the scene.
    pub fn new(model: ludus_scene::Model, at: &Transform) -> Self {
        Self { model, sent: placement(at) }
    }
    pub fn model(&self) -> ludus_scene::Model {
        self.model
    }
}

/// An entity whose model a game's own surface stage draws
/// (a level's look for its material, or [`Game::restage`]). `own` is the sixteen numbers the stage reads; a
/// frame in which they changed sends them, and nothing else of the look.
/// Models a level gave one material share its look: new numbers on one
/// of them are new numbers for all.
#[derive(Component, Clone, Copy, Debug)]
pub struct Look {
    staged: ludus_scene::Staged,
    pub own: [f32; 16],
    /// What the worker has.
    sent: [f32; 16],
}
impl Look {
    /// A look the scene already has with these numbers.
    pub(crate) fn new(staged: ludus_scene::Staged, own: [f32; 16]) -> Self {
        Self { staged, own, sent: own }
    }
}

/// An entity the worker draws as one row of a batch. Its `Transform` is
/// where, as for a [`Drawn`].
#[derive(Component, Clone, Copy, Debug)]
pub struct Row {
    batch: ludus_scene::Batch,
    row: u32,
    pub tint: [u8; 3],
}
impl Row {
    pub fn batch(&self) -> ludus_scene::Batch {
        self.batch
    }
    pub fn row(&self) -> u32 {
        self.row
    }
}

/// An entity that is a source of particles. Its `Transform` is where they
/// are born and which way the spray's axis is turned; `params` is the rest
/// (its `origin`, `age` and `texture` are not read). While it runs, every
/// simulation step ages it a step, and a frame sends the emitter's few
/// numbers, never a particle: the worker works out where each one is.
#[derive(Component, Clone, Debug)]
pub struct Spray {
    emitter: ludus_scene::Emitter,
    pub params: ludus_scene::EmitterParams,
    /// Whether steps age it. A stopped spray keeps the particles it has,
    /// where they are.
    pub running: bool,
    /// Steps it has run.
    steps: u64,
    /// What the worker has.
    sent: ludus_scene::EmitterParams,
}
impl Spray {
    /// Seconds it has run.
    pub fn age(&self) -> f32 {
        // An emitter's age ends at a million seconds; it stays there.
        ((self.steps as f64 / TICK_RATE) as f32).min(1e6)
    }
    /// Begin again from no particles.
    pub fn restart(&mut self) {
        self.steps = 0;
    }
    /// The emitter as the worker should have it for an entity at `at`.
    fn now(&self, at: &Transform) -> ludus_scene::EmitterParams {
        ludus_scene::EmitterParams {
            origin: at.translation.to_array(),
            direction: (at.rotation * Vec3::from_array(self.params.direction)).to_array(),
            age: self.age(),
            ..self.params.clone()
        }
    }
}

/// Age every running spray by one step.
fn spray(mut sprays: Query<&mut Spray>) {
    for mut spray in &mut sprays {
        if spray.running {
            spray.steps = spray.steps.saturating_add(1);
        }
    }
}

/// An entity the worker draws under a skin. Its `Transform` places the
/// whole of it; `joints` places each joint relative to its parent, and
/// whatever sets them (a game's own system, an animation) poses the mesh.
/// A frame sends the joints whose place in the mesh changed, and no vertex.
#[derive(Component, Clone, Debug)]
pub struct Rig {
    model: ludus_scene::Skinned,
    pose: ludus_scene::Pose,
    skin: std::sync::Arc<index::Skin>,
    /// Which of the index's skins that is.
    skin_index: u32,
    /// One for each joint of the skin, in its order: a parent comes before
    /// its children.
    pub joints: Vec<Transform>,
    /// What the worker has: the model's place and each joint's rows.
    placed: Placement,
    sent: Vec<ludus_scene::Joint>,
    /// The pose last asked for could not be sent, and that has been said.
    unfit: bool,
}
impl Rig {
    /// The number of the joint the skin names `name`, if exactly one has
    /// that name.
    pub fn joint(&self, name: &str) -> Option<usize> {
        let mut found = self.skin.joints.iter().enumerate().filter(|(_, j)| j.name == name).map(|(at, _)| at);
        match (found.next(), found.next()) {
            (Some(at), None) => Some(at),
            _ => None,
        }
    }
    pub fn skin(&self) -> &index::Skin {
        &self.skin
    }
    /// The skin's place in the level's index.
    pub fn skin_index(&self) -> u32 {
        self.skin_index
    }
    /// Where the skin's author left joint `at`, relative to its parent.
    pub fn rest(&self, at: usize) -> Option<Transform> {
        self.skin.joints.get(at).map(rest)
    }
    /// A rig for `model` under `pose`, both already in the scene with the
    /// skin at rest and the model at `at`.
    pub(crate) fn new(
        model: ludus_scene::Skinned,
        pose: ludus_scene::Pose,
        skin: std::sync::Arc<index::Skin>,
        skin_index: u32,
        at: &Transform,
    ) -> Self {
        let joints: Vec<Transform> = skin.joints.iter().map(rest).collect();
        let sent = joint_rows(&skin, &joints);
        Self { model, pose, skin, skin_index, joints, placed: placement(at), sent, unfit: false }
    }
}

/// What an entity out of the picture is drawn as once it is back.
#[derive(Component)]
enum Away {
    Drawn(ludus_scene::Model),
    Rig(Box<Rig>),
}

/// Each joint's rows for the pose `joints` gives a skin: the joint's place
/// in the mesh's space, through its parents, times its inverse bind. A
/// joint the pose leaves out rests.
pub(crate) fn joint_rows(skin: &index::Skin, joints: &[Transform]) -> Vec<ludus_scene::Joint> {
    let mut placed: Vec<Mat4> = Vec::with_capacity(skin.joints.len());
    let mut out = Vec::with_capacity(skin.joints.len());
    for (at, joint) in skin.joints.iter().enumerate() {
        let local = joints.get(at).copied().unwrap_or_else(|| rest(joint));
        let local = Mat4::from_scale_rotation_translation(local.scale, local.rotation, local.translation);
        // The index is read with every parent before its joint.
        let above = joint.parent.and_then(|p| placed.get(p as usize)).copied().unwrap_or(Mat4::IDENTITY);
        let world = above * local;
        let b = &joint.inverse_bind;
        let bind = Mat4::from_cols_array_2d(&[b[0], b[1], b[2], [0., 0., 0., 1.]]).transpose();
        let m = world * bind;
        let row = |i: usize| [m.x_axis[i], m.y_axis[i], m.z_axis[i], m.w_axis[i]];
        out.push([row(0), row(1), row(2)]);
        placed.push(world);
    }
    out
}

pub(crate) fn rest(joint: &index::Joint) -> Transform {
    Transform {
        translation: Vec3::from(joint.translation),
        rotation: Quat::from_array(joint.rotation),
        scale: Vec3::from(joint.scale),
    }
}

/// Something a player can hold down. The numbers are Ludus's own; whatever
/// delivers input maps its keys and pads onto them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Button(pub u16);
impl Button {
    pub const LEFT: Self = Self(1);
    pub const RIGHT: Self = Self(2);
    pub const UP: Self = Self(3);
    pub const DOWN: Self = Self(4);
    pub const ACTION: Self = Self(5);
    /// Start again.
    pub const AGAIN: Self = Self(6);
}

/// What is held down now, and what the player did over the scene. Whoever
/// owns the game's input sets it between frames; systems read it.
#[derive(Resource, Default, Debug)]
pub struct Input {
    held: BTreeSet<Button>,
    /// Pressed since the last simulation step, let go since or not.
    fresh: BTreeSet<Button>,
    stick: Vec2,
    pointer: Option<Vec2>,
    /// The pointer's buttons, as Fresco numbers them.
    pressed: BTreeSet<u8>,
    happened: Vec<ludus_scene::Input>,
}
impl Input {
    /// Where the pointer was last seen over the scene, in the picture's
    /// pixels from its top left corner. It may be outside while a button
    /// that went down inside is held.
    pub fn pointer(&self) -> Option<Vec2> {
        self.pointer
    }
    /// Whether a button of the pointer that went down over the scene is
    /// still held.
    pub fn pointer_held(&self, button: u8) -> bool {
        self.pressed.contains(&button)
    }
    /// All the player did over the scene between the last two calls of
    /// [`Game::hear`], in order: the clicks, turns of the wheel and keys.
    /// A frame may run several simulation steps, or none, so a system in
    /// `FixedUpdate` may meet the same events twice or never; one that
    /// answers them belongs in `Update`.
    pub fn happened(&self) -> &[ludus_scene::Input] {
        &self.happened
    }
    fn hear(&mut self, events: Vec<ludus_scene::Input>) {
        use ludus_scene::Input::{Focus, Key, Lost, Pointer, Scroll};
        for event in &events {
            match *event {
                Pointer { x, y } => self.pointer = Some(Vec2::new(x, y)),
                ludus_scene::Input::Button { x, y, button, pressed, .. } => {
                    self.pointer = Some(Vec2::new(x, y));
                    if pressed {
                        self.pressed.insert(button);
                    } else {
                        self.pressed.remove(&button);
                    }
                }
                Lost => self.pressed.clear(),
                Scroll { .. } | Key { .. } | Focus { .. } => (),
            }
        }
        self.happened = events;
    }

    pub fn press(&mut self, button: Button) {
        self.held.insert(button);
        self.fresh.insert(button);
    }
    pub fn release(&mut self, button: Button) {
        self.held.remove(&button);
    }
    /// Whether `button` is down. One that was pressed and let go between two
    /// simulation steps is down for the next, so that no press is too quick
    /// for a slow frame.
    pub fn held(&self, button: Button) -> bool {
        self.held.contains(&button) || self.fresh.contains(&button)
    }
    /// A step has met all that was pressed.
    fn met(&mut self) {
        self.fresh.clear();
    }
    /// Nothing that was let go is still to be met by a step.
    fn forget(&mut self) {
        self.fresh.retain(|button| self.held.contains(button));
    }
    /// Where a pad's stick is: x to the right, y down, no longer than one.
    pub fn set_stick(&mut self, stick: Vec2) {
        self.stick = if stick.is_finite() { stick.clamp_length_max(1.0) } else { Vec2::ZERO };
    }
    /// The way the player wants to go, by the four directions or a pad's
    /// stick: x to the right, y down, no longer than one.
    pub fn way(&self) -> Vec2 {
        let keys = Vec2::new(self.axis(Button::LEFT, Button::RIGHT), self.axis(Button::UP, Button::DOWN));
        (keys + self.stick).clamp_length_max(1.0)
    }
    /// -1, 0 or 1: `positive` held against `negative`.
    pub fn axis(&self, negative: Button, positive: Button) -> f32 {
        f32::from(i8::from(self.held(positive)) - i8::from(self.held(negative)))
    }
}

/// Where the scene is seen from.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub origin: Vec3,
    /// Unrotated, the view looks along -z with +y up.
    pub rotation: Quat,
    /// Top to bottom, in radians.
    pub field_of_view: f32,
    /// Width over height.
    pub aspect: f32,
}
impl View {
    /// This view moved to `eye` and turned to look at `target`, level with
    /// the ground (+y up). Looking straight up or down has no level
    /// direction, so there the view keeps the turn it had.
    pub fn looking_at(self, eye: Vec3, target: Vec3) -> Self {
        let forward = (target - eye).normalize_or_zero();
        let right = forward.cross(Vec3::Y).normalize_or_zero();
        if forward == Vec3::ZERO || right == Vec3::ZERO {
            return Self { origin: eye, ..self };
        }
        let up = right.cross(forward);
        Self { origin: eye, rotation: Quat::from_mat3(&Mat3::from_cols(right, up, -forward)), ..self }
    }

    /// The image plane one metre in front of the eye.
    fn camera(&self) -> Camera {
        let (right, up, forward) = (self.rotation * Vec3::X, self.rotation * Vec3::Y, self.rotation * Vec3::NEG_Z);
        let half_height = (self.field_of_view / 2.0).tan();
        let half_width = half_height * self.aspect;
        Camera {
            origin: self.origin.into(),
            lower_left: (self.origin + forward - right * half_width - up * half_height).into(),
            horizontal: (right * 2.0 * half_width).into(),
            vertical: (up * 2.0 * half_height).into(),
        }
    }
}

/// How the game's time moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// By the wall clock: a frame runs as many simulation steps as are due.
    Wall,
    /// One simulation step every frame, whatever the wall clock says. The
    /// same inputs then give the same game.
    Stepped,
}

/// The game's end of its scene, and what has gone over it.
#[derive(Resource)]
pub struct Link {
    scene: Scene,
    /// The view the worker has.
    view: Option<View>,
    /// Set by the first failure; nothing is sent after it.
    fault: Option<String>,
    /// Each batch's rows as the worker has them.
    batches: HashMap<ludus_scene::Batch, Vec<ludus_scene::Row>>,
    /// Picks made since the last frame.
    picks: u32,
    /// Something is staged that no frame has committed yet.
    staged: bool,
    /// Rows sent, in all.
    pub rows: u64,
    /// Joints sent, in all.
    pub joints: u64,
    /// Weights of morph targets sent, in all.
    pub weights: u64,
    /// Emitters sent again, in all.
    pub sprays: u64,
    /// Looks whose numbers were sent again, in all.
    pub looks: u64,
    /// The title's surface stages the worker has, by their hash.
    stages: HashMap<[u8; 32], ludus_scene::Stage>,
    /// Placements sent, in all and in the last frame that sent any.
    pub placements: u64,
    pub last_placements: u64,
    pub commits: u64,
    /// Bytes the last committed frame put on the channel.
    pub last_bytes: u64,
}
impl Link {
    pub fn scene(&mut self) -> &mut Scene {
        &mut self.scene
    }
    /// The scene, for edits of a game's or an editor's own that the next
    /// frame commits with the rest.
    pub fn stage(&mut self) -> &mut Scene {
        self.staged = true;
        &mut self.scene
    }
    pub fn sent_bytes(&self) -> u64 {
        self.scene.sent_bytes()
    }
}

pub(crate) fn placement(transform: &Transform) -> Placement {
    let m = Mat4::from_scale_rotation_translation(transform.scale, transform.rotation, transform.translation);
    let row = |i: usize| [m.x_axis[i], m.y_axis[i], m.z_axis[i], m.w_axis[i]];
    [row(0), row(1), row(2)]
}

/// Send what changed since the last frame, and commit it as one version.
fn draw(
    mut link: ResMut<Link>,
    mut moved: Query<(&mut Drawn, &Transform), Changed<Transform>>,
    rows: Query<(&Row, &Transform), Or<(Changed<Transform>, Changed<Row>)>>,
    mut rigs: Query<(&mut Rig, &Transform), Or<(Changed<Transform>, Changed<Rig>)>>,
    mut sprays: Query<(&mut Spray, &Transform), Or<(Changed<Transform>, Changed<Spray>)>>,
    mut looks: Query<&mut Look, Changed<Look>>,
    mut morphs: Query<&mut Morph, Changed<Morph>>,
    mut shines: Query<&mut Shine, Changed<Shine>>,
    view: Option<Res<View>>,
) {
    let link = &mut *link;
    if link.fault.is_some() {
        return;
    }
    let before = link.scene.sent_bytes();
    let mut sent = 0u64;
    let result = (|| {
        for (mut drawn, transform) in &mut moved {
            let at = placement(transform);
            if at != drawn.sent {
                link.scene.place(drawn.model, at)?;
                drawn.sent = at;
                sent += 1;
            }
        }
        // Rows that differ from what the worker has, by batch; each run of
        // neighbours goes as one edit.
        let mut rows_sent = false;
        let mut differ: HashMap<ludus_scene::Batch, Vec<u32>> = HashMap::new();
        for (row, transform) in &rows {
            let now = ludus_scene::Row { at: placement(transform), tint: row.tint };
            let has = link.batches.get_mut(&row.batch).and_then(|has| has.get_mut(row.row as usize));
            let has = has.ok_or(ludus_scene::Error::Protocol("a row of no batch"))?;
            if *has != now {
                *has = now;
                differ.entry(row.batch).or_default().push(row.row);
            }
        }
        for (batch, mut which) in differ {
            which.sort_unstable();
            let has = &link.batches[&batch];
            for run in which.chunk_by(|a, b| a + 1 == *b) {
                let (first, last) = (run[0] as usize, run[run.len() - 1] as usize);
                link.scene.set_rows(batch, run[0], &has[first..=last])?;
                link.rows += run.len() as u64;
                rows_sent = true;
            }
        }
        // A rig's joints that are elsewhere in the mesh than the worker has
        // them; each run of neighbours goes as one edit.
        for (mut rig, transform) in &mut rigs {
            let at = placement(transform);
            // The worker refuses a joint that is no number or is past a
            // million, and a refused edit ends the scene. Joints in range
            // one by one can still multiply out of it down a long chain,
            // so a pose that does is not sent: the skin rests, or if even
            // that is out of range stays as the worker has it.
            let fits = |rows: &[ludus_scene::Joint]| rows.iter().flatten().flatten().all(|x| x.abs() <= 1e6);
            let asked = joint_rows(&rig.skin, &rig.joints);
            let unfit = !fits(&asked);
            let now = if !unfit {
                asked
            } else {
                if !rig.unfit {
                    eprintln!("ludus: a rig's pose puts a joint out of range; it is drawn at rest until its pose fits");
                }
                let rest = joint_rows(&rig.skin, &[]);
                if fits(&rest) { rest } else { rig.sent.clone() }
            };
            if unfit != rig.unfit {
                rig.unfit = unfit;
            }
            if at == rig.placed && now == rig.sent {
                continue;
            }
            // Only here is the rig written, so that a rig nothing moved is
            // not seen as changed in the next frame.
            let rig = &mut *rig;
            if at != rig.placed {
                link.scene.place_skinned(rig.model, at)?;
                rig.placed = at;
                sent += 1;
            }
            let differ: Vec<u32> = (0u32..).zip(now.iter().zip(&rig.sent)).filter(|(_, (a, b))| a != b).map(|(i, _)| i).collect();
            for run in differ.chunk_by(|a, b| a + 1 == *b) {
                let (first, last) = (run[0] as usize, run[run.len() - 1] as usize);
                link.scene.set_joints(rig.pose, run[0], &now[first..=last])?;
                link.joints += run.len() as u64;
                rows_sent = true;
            }
            rig.sent = now;
        }
        // An emitter whose numbers are not the worker's goes whole: it is
        // a hundred bytes or so.
        for (mut spray, transform) in &mut sprays {
            let now = spray.now(transform);
            if now != spray.sent {
                link.scene.set_emitter(spray.emitter, &now)?;
                link.sprays += 1;
                rows_sent = true;
                spray.sent = now;
            }
        }
        // The weights that are not the worker's; each run of neighbours
        // goes as one edit.
        for mut morph in &mut morphs {
            let now = morph.now();
            if now == morph.sent {
                continue;
            }
            let differ: Vec<u32> =
                (0u32..).zip(now.iter().zip(&morph.sent)).filter(|(_, (a, b))| a != b).map(|(i, _)| i).collect();
            for run in differ.chunk_by(|a, b| a + 1 == *b) {
                let (first, last) = (run[0] as usize, run[run.len() - 1] as usize);
                link.scene.set_weights(morph.morph, run[0], &now[first..=last])?;
                link.weights += run.len() as u64;
                rows_sent = true;
            }
            morph.sent = now;
        }
        // A look whose numbers are not the worker's: the numbers alone.
        // Compared by their bits, so that numbers that are none go, and
        // are refused by the worker, once.
        for mut look in &mut looks {
            if look.own.map(f32::to_bits) != look.sent.map(f32::to_bits) {
                link.scene.set_own(look.staged, look.own)?;
                link.looks += 1;
                rows_sent = true;
                look.sent = look.own;
            }
        }
        for mut shine in &mut shines {
            if shine.light != shine.sent {
                link.scene.set_light(shine.lamp, &shine.light)?;
                rows_sent = true;
                shine.sent = shine.light.clone();
            }
        }
        let mut staged = sent != 0 || rows_sent || std::mem::take(&mut link.staged);
        if let Some(view) = view.filter(|v| link.view != Some(**v)) {
            link.scene.set_camera(&view.camera())?;
            link.view = Some(*view);
            staged = true;
        }
        if staged {
            link.scene.commit()?;
        }
        Ok::<bool, ludus_scene::Error>(staged)
    })();
    match result {
        Ok(false) => {}
        Ok(true) => {
            link.placements += sent;
            link.last_placements = sent;
            link.commits += 1;
            link.last_bytes = link.scene.sent_bytes() - before;
        }
        Err(e) => link.fault = Some(e.to_string()),
    }
}

fn link_fault(link: &Link) -> Result<(), String> {
    match &link.fault {
        Some(fault) => Err(fault.clone()),
        None => Ok(()),
    }
}

/// A running game: a level's entities, their physics, and the scene they
/// are drawn through.
pub struct Game {
    pub app: App,
    /// The level as it was opened and added to has been drawn.
    settled: bool,
}

impl Game {
    /// Build the world of `index` and describe it to the worker behind
    /// `scene`. The first version is committed before this returns.
    pub fn open(scene: Scene, index: &Index, clock: Clock) -> Result<Self, ludus_scene::Error> {
        let mut app = App::new();
        app.add_plugins(TimePlugin);
        app.insert_resource(Time::<Fixed>::from_hz(TICK_RATE));
        app.insert_resource(match clock {
            Clock::Wall => TimeUpdateStrategy::Automatic,
            Clock::Stepped => TimeUpdateStrategy::FixedTimesteps(1),
        });
        if clock == Clock::Stepped {
            // The first update of a new app measures no time and so runs no
            // step. Spend it here, before any system exists, so that every
            // frame of the game is one step.
            app.update();
        }
        app.init_resource::<Input>();
        app.init_resource::<play::Headline>();
        app.init_resource::<Levels>();
        app.init_resource::<menu::Controls>();
        app.init_resource::<sound::Sounds>();
        app.configure_sets(FixedUpdate, (Simulate::Control, Simulate::Animate, Simulate::Physics, Simulate::Settle).chain());
        app.add_systems(FixedUpdate, (anim::animate, morph::animate).in_set(Simulate::Animate));
        app.add_systems(FixedLast, |mut input: ResMut<Input>| input.met());
        app.add_systems(FixedUpdate, spray.in_set(Simulate::Animate));
        app.add_systems(FixedUpdate, (walk::walk, physics::step).chain().in_set(Simulate::Physics));
        app.add_systems(FixedUpdate, (physics::settle, limp::settle, limb::stand).chain().in_set(Simulate::Settle));
        app.add_systems(PostUpdate, draw.in_set(Draw));

        let mut link = Link {
            scene,
            view: None,
            fault: None,
            batches: HashMap::new(),
            picks: 0,
            staged: false,
            rows: 0,
            joints: 0,
            weights: 0,
            sprays: 0,
            looks: 0,
            stages: HashMap::new(),
            placements: 0,
            last_placements: 0,
            commits: 0,
            last_bytes: 0,
        };
        app.insert_resource(Values::new(&index.settings));
        let mut physics = Physics::default();
        Level::build(index, &mut link.scene, &mut physics, app.world_mut())?;
        link.view = app.world().get_resource::<View>().copied();
        link.scene.commit()?;
        link.commits = 1;
        app.insert_resource(link);
        app.insert_resource(physics);
        Ok(Self { app, settled: false })
    }

    /// Send what is staged and wait until the worker shows it: what a
    /// scene needs made before it can be drawn is made in here and not in a
    /// play's first frames. The first [`Game::frame`] does this by itself;
    /// a game that puts a new level up later calls it before it goes on.
    /// No simulation step runs.
    pub fn settle(&mut self) -> Result<(), String> {
        self.app.world_mut().run_system_cached(draw).map_err(|e| e.to_string())?;
        let link = &mut *self.link_mut();
        if link.fault.is_none() {
            link.fault = link.scene.settle().err().map(|e| e.to_string());
        }
        self.settled = true;
        link_fault(self.link())
    }

    /// Run one frame: input as it stands, the simulation steps that are
    /// due, then the frame's edits. `Err` once the scene is lost.
    pub fn frame(&mut self) -> Result<(), String> {
        if !self.settled {
            self.settle()?;
        }
        self.app.update();
        self.link_mut().picks = 0;
        link_fault(self.link())
    }

    /// Have the game's time stand still, or go on: frames are drawn, and no
    /// step of the simulation runs. The time it stood is not made up for.
    pub fn stand_still(&mut self, still: bool) {
        let mut time = self.app.world_mut().resource_mut::<Time<Virtual>>();
        if still != time.is_paused() {
            if still { time.pause() } else { time.unpause() }
        }
    }

    /// Send what changed as one version, and run nothing else: no system of
    /// the game's and no step of the simulation. For an editor, where a
    /// level is looked at and does not play.
    pub fn show(&mut self) -> Result<(), String> {
        self.app.world_mut().run_system_cached(draw).map_err(|e| e.to_string())?;
        self.link_mut().picks = 0;
        link_fault(self.link())
    }

    /// The level's values. A system takes them as `Res<Values>`.
    pub fn values(&self) -> &Values {
        self.app.world().resource::<Values>()
    }
    pub fn link(&self) -> &Link {
        self.app.world().resource::<Link>()
    }
    pub fn link_mut(&mut self) -> Mut<'_, Link> {
        self.app.world_mut().resource_mut::<Link>()
    }
    pub fn input(&mut self) -> Mut<'_, Input> {
        self.app.world_mut().resource_mut::<Input>()
    }

    /// Ask to be told what the player does over the scene; [`Game::hear`]
    /// then takes it. The answer is the picture's size in pixels, or `None`
    /// where the scene's worker shows no window. Once the player has
    /// clicked the scene, the keys come this way too and no longer to the
    /// game's own window.
    pub fn listen(&mut self) -> Result<Option<(u32, u32)>, ludus_scene::Error> {
        self.link_mut().scene.listen()
    }

    /// Take what the player did over the scene since the last call into
    /// the game's [`Input`], without waiting. Call it once before each
    /// frame.
    pub fn hear(&mut self) -> Result<(), ludus_scene::Error> {
        let events = self.link_mut().scene.input()?;
        self.input().hear(events);
        Ok(())
    }

    /// The entity seen at a point of the picture, in pixels, as of the last
    /// frame, and its distance from the eye in metres. A blended surface is
    /// seen where it is not wholly clear; particles are not. The worker is
    /// asked, and answers before it draws on, so past [`MAX_PICKS`] between
    /// two frames it is an error, and the scene goes on.
    pub fn pick(&mut self, at: Vec2) -> Result<Option<(Entity, f32)>, ludus_scene::Error> {
        let link = &mut *self.link_mut();
        if link.picks >= MAX_PICKS {
            return Err(ludus_scene::Error::Refused("too many picks in one frame".into()));
        }
        link.picks += 1;
        let Some(hit) = link.scene.pick(at.x, at.y)? else { return Ok(None) };
        let world = self.app.world_mut();
        let mut drawn = world.query::<(Entity, Option<&Drawn>, Option<&Row>, Option<&Rig>)>();
        let found = drawn.iter(world).find(|(_, drawn, row, rig)| {
            drawn.is_some_and(|drawn| drawn.model.hit_by(&hit))
                || row.is_some_and(|row| row.batch.hit_by(&hit) == Some(row.row))
                || rig.is_some_and(|rig| rig.model.hit_by(&hit))
        });
        Ok(found.map(|(entity, ..)| (entity, hit.distance)))
    }

    /// The entity a level named `name`, if exactly one has that name.
    pub fn named(&mut self, name: &str) -> Option<Entity> {
        let world = self.app.world_mut();
        let mut query = world.query::<(Entity, &Name)>();
        let mut found = query.iter(world).filter(|(_, n)| n.as_str() == name).map(|(e, _)| e);
        match (found.next(), found.next()) {
            (Some(entity), None) => Some(entity),
            _ => None,
        }
    }

    /// How fast an entity's body moves, in metres a second.
    pub fn velocity(&self, entity: Entity) -> Option<Vec3> {
        let world = self.app.world();
        world.resource::<Physics>().velocity(*world.get::<Body>(entity)?)
    }

    /// Put an entity somewhere, at rest: its body, where it has one, and
    /// its `Transform`, which the next frame sends. For a game restoring
    /// what it saved.
    pub fn place(&mut self, entity: Entity, translation: Vec3) {
        let world = self.app.world_mut();
        if let Some(body) = world.get::<Body>(entity).copied() {
            world.resource_mut::<Physics>().place(body, translation);
        }
        if let Some(mut transform) = world.get_mut::<Transform>(entity) {
            transform.translation = translation;
        }
    }

    /// A batch drawn with the geometry and material of `like`, a drawn
    /// entity: one new entity for each of `rows`, with its `Transform`, its
    /// [`Row`] and, where `body` gives a shape, a body. The next frame
    /// commits it. The number of rows is the batch's for life.
    pub fn batch(
        &mut self,
        like: Entity,
        rows: &[(Transform, [u8; 3])],
        body: Option<(ludus_scene::index::Body, ludus_scene::index::Shape)>,
    ) -> Result<Vec<Entity>, ludus_scene::Error> {
        let world = self.app.world_mut();
        let model = world.get::<Drawn>(like).ok_or(ludus_scene::Error::Protocol("not a drawn entity"))?.model;
        let wire: Vec<_> = rows.iter().map(|(at, tint)| ludus_scene::Row { at: placement(at), tint: *tint }).collect();
        let mut link = world.resource_mut::<Link>();
        let batch = link.scene.batch(model.geometry(), model.material(), &wire)?;
        link.batches.insert(batch, wire);
        link.staged = true;
        let mut entities = Vec::with_capacity(rows.len());
        for ((at, tint), row) in rows.iter().zip(0u32..) {
            let solid = body.and_then(|(body, shape)| world.resource_mut::<Physics>().add(body, shape, at));
            let mut entity = world.spawn((*at, Row { batch, row, tint: *tint }));
            if let Some(solid) = solid {
                entity.insert(solid);
            }
            entities.push(entity.id());
        }
        Ok(entities)
    }

    /// Have a drawn entity's model drawn by the title's surface stage
    /// `stage` (the hash the cooker gave it), with `base_colour` as the
    /// stage's base and `own` as its numbers: the entity gains a [`Look`].
    /// The next frame commits it; the worker refuses that commit, and the
    /// game ends with the refusal's name, if it does not admit the stage.
    /// A row of a batch and a rigged model cannot be restaged.
    pub fn restage(
        &mut self,
        entity: Entity,
        stage: [u8; 32],
        base_colour: [f32; 3],
        own: [f32; 16],
    ) -> Result<(), ludus_scene::Error> {
        let world = self.app.world_mut();
        let Some((drawn, at)) = world.get::<Drawn>(entity).copied().zip(world.get::<Transform>(entity).copied()) else {
            return Err(ludus_scene::Error::Protocol("restage: not a drawn model"));
        };
        let mut link = world.resource_mut::<Link>();
        let link = &mut *link;
        let named = match link.stages.get(&stage) {
            Some(named) => *named,
            None => {
                let named = link.scene.stage_asset(stage)?;
                link.stages.insert(stage, named);
                named
            }
        };
        let staged = link.scene.staged(base_colour, None, named, own)?;
        let model = link.scene.dress(drawn.model, staged.material(), placement(&at))?;
        link.staged = true;
        world.entity_mut(entity).insert((Drawn { model, sent: placement(&at) }, Look::new(staged, own)));
        Ok(())
    }

    /// Have a drawn entity, or one a rig poses, drawn with another material
    /// of the scene. The next frame commits it. A row of a batch has its
    /// batch's.
    pub fn dress(&mut self, entity: Entity, material: ludus_scene::Material) -> Result<(), ludus_scene::Error> {
        let world = self.app.world_mut();
        let Some(at) = world.get::<Transform>(entity).map(placement) else {
            return Err(ludus_scene::Error::Protocol("dress: it stands nowhere"));
        };
        let (drawn, rigged) = (world.get::<Drawn>(entity).map(|d| d.model), world.get::<Rig>(entity).map(|rig| rig.model));
        let mut link = world.resource_mut::<Link>();
        link.staged = true;
        match (drawn, rigged) {
            (Some(model), _) => {
                let model = link.scene.dress(model, material, at)?;
                world.entity_mut(entity).insert(Drawn { model, sent: at });
            }
            (_, Some(model)) => {
                let model = link.scene.dress_skinned(model, material, at)?;
                if let Some(mut rig) = world.get_mut::<Rig>(entity) {
                    (rig.model, rig.placed) = (model, at);
                }
            }
            _ => return Err(ludus_scene::Error::Protocol("dress: nothing drawn")),
        }
        Ok(())
    }

    /// Take a drawn entity, or one a rig poses, out of the picture, or put
    /// it back where its `Transform` says. It keeps everything else, its
    /// body too, and cannot be dressed while it is out. The next frame
    /// commits it. A row of a batch stays with its batch.
    pub fn show_entity(&mut self, entity: Entity, shown: bool) -> Result<(), ludus_scene::Error> {
        let world = self.app.world_mut();
        let Some(at) = world.get::<Transform>(entity).map(placement) else {
            return Err(ludus_scene::Error::Protocol("show: it stands nowhere"));
        };
        if shown {
            match world.entity_mut(entity).take::<Away>() {
                Some(Away::Drawn(model)) => {
                    let mut link = world.resource_mut::<Link>();
                    link.staged = true;
                    link.scene.place(model, at)?;
                    world.entity_mut(entity).insert(Drawn { model, sent: at });
                }
                Some(Away::Rig(mut rig)) => {
                    let mut link = world.resource_mut::<Link>();
                    link.staged = true;
                    link.scene.place_skinned(rig.model, at)?;
                    rig.placed = at;
                    world.entity_mut(entity).insert(*rig);
                }
                None => (),
            }
        } else if let Some(drawn) = world.entity_mut(entity).take::<Drawn>() {
            let mut link = world.resource_mut::<Link>();
            link.staged = true;
            link.scene.remove(drawn.model)?;
            world.entity_mut(entity).insert(Away::Drawn(drawn.model));
        } else if let Some(rig) = world.entity_mut(entity).take::<Rig>() {
            let mut link = world.resource_mut::<Link>();
            link.staged = true;
            link.scene.remove_skinned(rig.model)?;
            world.entity_mut(entity).insert(Away::Rig(Box::new(rig)));
        }
        Ok(())
    }

    /// A second of a drawn entity, or of one a rig poses, at `at`: a new
    /// entity in the picture with the same mesh, material and pose, whether
    /// or not the first is in it, and without a name or a body. A rig's
    /// second has a pose of its own, and a morph's has its weights. The
    /// next frame commits it.
    pub fn twin(&mut self, like: Entity, at: Transform) -> Result<Entity, ludus_scene::Error> {
        let world = self.app.world_mut();
        let away = world.get::<Away>(like);
        let model = world.get::<Drawn>(like).map(|drawn| drawn.model).or(match away {
            Some(Away::Drawn(model)) => Some(*model),
            _ => None,
        });
        let rig = world.get::<Rig>(like).or(match away {
            Some(Away::Rig(rig)) => Some(rig),
            _ => None,
        });
        let (rig, look, sent) = (rig.cloned(), world.get::<Look>(like).copied(), placement(&at));
        let mut morph = world.get::<Morph>(like).cloned();
        let mut link = world.resource_mut::<Link>();
        if let Some(morph) = &mut morph {
            morph.morph = link.scene.morph(morph.morph.base(), morph.morph.targets(), &morph.sent)?;
        }
        // What it draws: the mesh the first draws, or its own morph's.
        let drawn = |held| morph.as_ref().map_or(held, |morph: &Morph| morph.morph.geometry());
        let entity = match (model, rig) {
            (Some(model), _) => {
                let model = link.scene.model(drawn(model.geometry()), model.material(), sent)?;
                link.staged = true;
                world.spawn((at, Drawn { model, sent })).id()
            }
            (_, Some(mut rig)) => {
                rig.pose = link.scene.pose(&rig.sent)?;
                rig.model = link.scene.skinned(drawn(rig.model.geometry()), rig.model.material(), rig.pose, sent)?;
                rig.placed = sent;
                link.staged = true;
                world.spawn((at, rig)).id()
            }
            _ => return Err(ludus_scene::Error::Protocol("twin: nothing drawn")),
        };
        if let Some(look) = look {
            world.entity_mut(entity).insert(look);
        }
        if let Some(morph) = morph {
            world.entity_mut(entity).insert(morph);
        }
        Ok(entity)
    }

    /// A source of particles at `at`, running from now: a new entity with
    /// its `Transform` and its [`Spray`]. The next frame commits it; the
    /// worker refuses that commit, and the game ends, if `params` is out
    /// of range (see `EmitterParams`).
    pub fn emitter(
        &mut self,
        at: Transform,
        params: ludus_scene::EmitterParams,
        texture: Option<ludus_scene::Texture>,
    ) -> Result<Entity, ludus_scene::Error> {
        let world = self.app.world_mut();
        let mut spray = Spray {
            // Replaced below, once the scene has made it.
            sent: params.clone(),
            emitter: {
                let first = ludus_scene::EmitterParams {
                    origin: at.translation.to_array(),
                    direction: (at.rotation * Vec3::from_array(params.direction)).to_array(),
                    age: 0.0,
                    ..params.clone()
                };
                let mut link = world.resource_mut::<Link>();
                let emitter = link.scene.emitter(&first, texture)?;
                link.staged = true;
                emitter
            },
            params,
            running: true,
            steps: 0,
        };
        spray.sent = spray.now(&at);
        Ok(world.spawn((at, spray)).id())
    }

    pub fn transform(&self, entity: Entity) -> Option<Transform> {
        self.app.world().get::<Transform>(entity).copied()
    }

    /// Leave the scene. Returns the frames the worker announced and the
    /// version the last one showed.
    pub fn quit(mut self) -> Result<(u64, u64), ludus_scene::Error> {
        match self.app.world_mut().remove_resource::<Link>() {
            Some(link) => link.scene.quit(),
            None => Err(ludus_scene::Error::Protocol("the scene is already gone")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_turned_to_a_target_looks_at_it_and_stays_level() {
        let view = View { origin: Vec3::ZERO, rotation: Quat::IDENTITY, field_of_view: 1.0, aspect: 1.5 };
        let (eye, target) = (Vec3::new(2.0, 4.0, 9.0), Vec3::new(-3.0, 0.5, 1.0));
        let turned = view.looking_at(eye, target);
        assert_eq!(turned.origin, eye);
        let forward = turned.rotation * Vec3::NEG_Z;
        assert!(forward.distance((target - eye).normalize()) < 1e-5, "{forward}");
        // Level: the view's right has no height, and its up leans upward.
        assert!((turned.rotation * Vec3::X).y.abs() < 1e-6);
        assert!((turned.rotation * Vec3::Y).y > 0.0);
        assert!((turned.field_of_view, turned.aspect) == (1.0, 1.5));
        // The centre of the image plane is on the line to the target.
        let camera = turned.camera();
        let centre = Vec3::from(camera.lower_left) + Vec3::from(camera.horizontal) / 2.0 + Vec3::from(camera.vertical) / 2.0;
        assert!((centre - eye).normalize().distance(forward) < 1e-5);
        // Straight down has no level direction: the turn is kept.
        let down = turned.looking_at(eye, eye - Vec3::Y);
        assert_eq!((down.origin, down.rotation), (eye, turned.rotation));
    }
}
