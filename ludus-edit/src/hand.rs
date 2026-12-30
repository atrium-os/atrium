//! The handles of what is chosen: what they look like, which one is under
//! the pointer, and where a drag of it puts the thing.

use ludus::bevy_math::{EulerRot, Mat4};
use ludus::prelude::*;
use ludus_level::Placing;

use crate::Bounds;

/// Placings snap to these: metres, degrees, and parts of the file's size.
pub const SNAP_METRES: f32 = 0.25;
pub const SNAP_DEGREES: f32 = 15.0;
pub const SNAP_SIZE: f32 = 0.05;
/// How long an arrow is, and the least radius of a ring, for each metre
/// the eye is away.
const LONG: f32 = 0.13;
/// How much of an arrow its tip is.
const TIP: f32 = 0.25;
/// How thick an arrow's shaft is, for each metre the eye is away.
const THICK: f32 = 0.004;
/// How near a handle the pointer takes it, for each pixel the picture is
/// high, and the least of it in pixels.
const NEAR: f32 = 0.012;
const LEAST: f32 = 4.0;
/// The sine of the least angle at which a drag along a line or round a
/// ring still says how far.
const FLAT: f32 = 0.08;
/// The size nothing shrinks or grows past, of what the file has.
const SMALLEST: f32 = 0.001;
const LARGEST: f32 = 1000.0;

/// What the handles do to what is chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
    #[default]
    Move,
    Turn,
    Size,
}

/// What a handle is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paint {
    X,
    Y,
    Z,
    /// Every axis at once, and the box round what is chosen.
    All,
}
const PAINTS: [Paint; 3] = [Paint::X, Paint::Y, Paint::Z];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Cube,
    Cone,
    Ring,
}

/// A way out of the picture: from the eye through a point of it.
#[derive(Clone, Copy, Debug)]
pub struct Ray {
    from: Vec3,
    way: Vec3,
}
impl Ray {
    /// Through the point `at` of a picture of `view` of `size` pixels.
    pub fn through(view: &View, size: Vec2, at: Vec2) -> Self {
        let up = (view.field_of_view / 2.0).tan();
        let (x, y) = (at.x / size.x * 2.0 - 1.0, 1.0 - at.y / size.y * 2.0);
        Self { from: view.origin, way: (view.rotation * Vec3::new(x * up * view.aspect, y * up, -1.0)).normalize() }
    }

    /// The point `far` metres along it.
    pub fn at(&self, far: f32) -> Vec3 {
        self.from + self.way * far
    }

    /// How far along `axis`, of length one, from `origin` the line comes
    /// nearest to this one; nothing where they run side by side.
    fn along(&self, origin: Vec3, axis: Vec3) -> Option<f32> {
        let (w, b) = (origin - self.from, axis.dot(self.way));
        let apart = 1.0 - b * b;
        if apart < FLAT * FLAT {
            return None;
        }
        let far = (b * self.way.dot(w) - axis.dot(w)) / apart;
        (self.way.dot(w) + far * b > 0.0).then_some(far)
    }

    /// Where it meets the plane through `centre` across `axis`, from there.
    fn across(&self, centre: Vec3, axis: Vec3) -> Option<Vec3> {
        let steep = self.way.dot(axis);
        if steep.abs() < FLAT {
            return None;
        }
        let far = (centre - self.from).dot(axis) / steep;
        (far > 0.0).then(|| self.from + self.way * far - centre)
    }
}

/// Where a view shows a point of the world, in a picture's pixels; nothing
/// for one behind the eye.
pub fn shown(view: &View, size: Vec2, at: Vec3) -> Option<Vec2> {
    let p = view.rotation.inverse() * (at - view.origin);
    if p.z > -1e-3 {
        return None;
    }
    let up = (view.field_of_view / 2.0).tan();
    let (x, y) = (p.x / -p.z / (up * view.aspect), p.y / -p.z / up);
    Some(Vec2::new((x + 1.0) / 2.0, (1.0 - y) / 2.0) * size)
}

fn turned(turn: [f32; 3]) -> Quat {
    let [x, y, z] = turn.map(f32::to_radians);
    Quat::from_euler(EulerRot::YXZ, y, x, z)
}

/// The placing as the cooker has it: what a node's own turn and size are
/// put under.
pub fn matrix(placing: &Placing) -> Mat4 {
    Mat4::from_scale_rotation_translation(placing.scale.into(), turned(placing.turn), placing.at.into())
}

/// Where a thing that stood at `was` is once what it is part of went from
/// `from` to `to`: moved, turned and sized with it, about the point `from`
/// stands at. `from` has no turn and no size of its own. A `light` is a
/// point, which only moves.
pub fn carried(was: &Placing, from: &Placing, to: &Placing, light: bool) -> Placing {
    let turn = turned(to.turn);
    let [size, ..] = to.scale;
    let pivot = Vec3::from(from.at);
    let there = Vec3::from(to.at) + turn * (Vec3::from(was.at) - pivot) * size;
    let mut now = *was;
    for (at, there) in now.at.iter_mut().zip(there.to_array()) {
        // What does not move keeps its number to the last bit.
        if (there - *at).abs() >= 5e-5 {
            *at = stepped(there, 1e-4);
        }
    }
    if light {
        return now;
    }
    if to.turn != [0.0; 3] {
        now.turn = match (was.turn, to.turn) {
            // Upright it stays upright.
            ([x, y, z], [0.0, by, 0.0]) if x == 0.0 && z == 0.0 => [x, wrapped(stepped(y + by, 0.01)), z],
            _ => {
                let (y, x, z) = (turn * turned(was.turn)).to_euler(EulerRot::YXZ);
                [x, y, z].map(|a| wrapped(stepped(a.to_degrees(), 0.01)))
            }
        };
    }
    if size != 1.0 {
        now.scale = was.scale.map(|s| stepped(s.abs() * size, 1e-4).clamp(SMALLEST, LARGEST).copysign(s));
    }
    now
}

/// Four bars that frame a part of the picture between two of its points, as
/// they stand right before the eye.
pub fn band(view: &View, size: Vec2, from: Vec2, to: Vec2) -> [ludus_scene::Placement; 4] {
    /// Before the eye by this much, and this thick there.
    const BEFORE: f32 = 0.25;
    const THIN: f32 = 0.0006;
    let up = (view.field_of_view / 2.0).tan() * BEFORE;
    let point = |at: Vec2| Vec2::new((at.x / size.x * 2.0 - 1.0) * up * view.aspect, (1.0 - at.y / size.y * 2.0) * up);
    let (a, b) = (point(from), point(to));
    let (middle, wide) = ((a + b) / 2.0, (a - b).abs() + THIN);
    let axes = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| view.rotation * axis);
    [(middle.x, a.y, wide.x, THIN), (middle.x, b.y, wide.x, THIN), (a.x, middle.y, THIN, wide.y), (b.x, middle.y, THIN, wide.y)]
        .map(|(x, y, w, h)| rows([axes[0] * w, axes[1] * h, axes[2] * THIN], view.origin + view.rotation * Vec3::new(x, y, -BEFORE)))
}

/// Which handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grip {
    /// The arrow of the axis.
    Along(usize),
    /// The ring round the axis.
    Round(usize),
    /// The one that sizes every way.
    Every,
    /// None: the thing itself, by the point it was pressed at.
    Itself,
}

/// A thing's handles as they stand for an eye.
#[derive(Clone, Debug)]
pub struct Hand {
    tool: Tool,
    /// Where the thing's own origin is, which it turns and grows about.
    centre: Vec3,
    /// The arrows, each its grip, its way of length one and where along it
    /// the shaft begins.
    arrows: Vec<(Grip, Vec3, f32)>,
    long: f32,
    thick: f32,
    radius: f32,
}

/// The two ways across `axis`, which with it are a frame.
fn sides(axis: Vec3) -> (Vec3, Vec3) {
    let some = if axis.x.abs() < 0.8 { Vec3::X } else { Vec3::Y };
    let u = axis.cross(some).normalize();
    (u, axis.cross(u))
}

fn rows([x, y, z]: [Vec3; 3], at: Vec3) -> ludus_scene::Placement {
    [0, 1, 2].map(|i| [x[i], y[i], z[i], at[i]])
}

impl Hand {
    /// The handles of `tool` on a thing that stands at `placing` in the box
    /// `at`, for an eye at `eye`. `even` is a thing that must grow every
    /// way at once.
    pub fn new(tool: Tool, placing: &Placing, at: &Bounds, eye: Vec3, even: bool) -> Self {
        let centre = Vec3::from(placing.at);
        let away = eye.distance(centre).max(0.05);
        let turn = turned(placing.turn);
        let far = |way: Vec3| at.corners().into_iter().map(|c| (c - centre).dot(way)).fold(0.0, f32::max);
        let arrow = |grip: Grip, way: Vec3| (grip, way, far(way));
        let axes = [Vec3::X, Vec3::Y, Vec3::Z];
        let arrows = match tool {
            Tool::Move => axes.iter().enumerate().map(|(i, axis)| arrow(Grip::Along(i), *axis)).collect(),
            Tool::Turn => Vec::new(),
            Tool::Size => {
                let each = axes.iter().enumerate().filter(|_| !even).map(|(i, axis)| arrow(Grip::Along(i), turn * *axis));
                each.chain([arrow(Grip::Every, turn * Vec3::ONE.normalize())]).collect()
            }
        };
        let out = at.corners().into_iter().map(|c| c.distance(centre)).fold(0.0, f32::max);
        Self { tool, centre, arrows, long: away * LONG, thick: away * THICK, radius: (out * 1.1).max(away * LONG) }
    }

    /// What is drawn for them.
    pub fn parts(&self) -> Vec<(Form, Paint, ludus_scene::Placement)> {
        if self.tool == Tool::Turn {
            return [Vec3::X, Vec3::Y, Vec3::Z]
                .into_iter()
                .zip(PAINTS)
                .map(|(axis, paint)| {
                    let (u, v) = sides(axis);
                    (Form::Ring, paint, rows([u, v, axis].map(|way| way * self.radius), self.centre))
                })
                .collect();
        }
        let mut parts = Vec::new();
        for (grip, way, from) in &self.arrows {
            let paint = match grip {
                Grip::Along(i) | Grip::Round(i) => PAINTS.get(*i).copied().unwrap_or(Paint::All),
                Grip::Every | Grip::Itself => Paint::All,
            };
            let (u, v) = sides(*way);
            let (shaft, tip) = (self.long * (1.0 - TIP), self.long * TIP);
            let at = |along: f32| self.centre + *way * (from + along);
            parts.push((Form::Cube, paint, rows([u * self.thick, v * self.thick, *way * shaft], at(shaft / 2.0))));
            let (form, wide, tall) = match self.tool {
                Tool::Size => (Form::Cube, tip * 0.6, tip * 0.6),
                _ => (Form::Cone, tip * 0.6, tip),
            };
            parts.push((form, paint, rows([u * wide, v * wide, *way * tall], at(shaft + tall / 2.0))));
        }
        parts
    }

    /// The handle under the point `at` of the picture: the one nearest it.
    pub fn grip(&self, view: &View, size: Vec2, at: Vec2) -> Option<Grip> {
        // How far `at` is from the line between two points of the world.
        let gap = |a: Vec3, b: Vec3| {
            let (a, b) = (shown(view, size, a)?, shown(view, size, b)?);
            let along = b - a;
            let part = ((at - a).dot(along) / along.length_squared().max(1e-6)).clamp(0.0, 1.0);
            Some(at.distance(a + along * part))
        };
        let mut gaps = Vec::new();
        for (grip, way, from) in &self.arrows {
            gaps.push((*grip, gap(self.centre + *way * *from, self.centre + *way * (from + self.long))));
        }
        if self.tool == Tool::Turn {
            for (i, axis) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter().enumerate() {
                let (u, v) = sides(axis);
                let point = |k: u16| {
                    let (sin, cos) = (f32::from(k) / 48.0 * std::f32::consts::TAU).sin_cos();
                    self.centre + (u * cos + v * sin) * self.radius
                };
                for k in 0..48 {
                    gaps.push((Grip::Round(i), gap(point(k), point(k + 1))));
                }
            }
        }
        let near = (size.y * NEAR).max(LEAST);
        gaps.into_iter()
            .filter_map(|(grip, gap)| Some((grip, gap.filter(|gap| *gap <= near)?)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(grip, _)| grip)
    }
}

/// `x` to the nearest step, and to no more places than are worth writing.
pub(crate) fn stepped(x: f32, step: f32) -> f32 {
    // Divided by whole numbers, a decimal comes out as it is written.
    let whole = (1.0 / f64::from(step)).round().max(1.0);
    let steps = if step > 1.0 { (f64::from(x / step)).round() * f64::from(step) } else { (f64::from(x) * whole).round() / whole };
    steps as f32 + 0.0
}

/// Degrees over -180 and up to 180.
fn wrapped(degrees: f32) -> f32 {
    let turned = degrees.rem_euclid(360.0);
    if turned > 180.0 { turned - 360.0 } else { turned }
}

/// A handle being dragged.
#[derive(Clone, Debug)]
pub struct Pull {
    grip: Grip,
    tool: Tool,
    /// The way of the handle or the axis of its ring.
    way: Vec3,
    /// Where the thing stood when it was taken.
    pub was: Placing,
    /// How far along the way it was taken, or where on the ring's plane.
    from: Vec3,
}

impl Pull {
    /// The thing itself is held, and none of its handles.
    pub fn itself(&self) -> bool {
        self.grip == Grip::Itself
    }

    /// Take `grip` of `hand` by `ray`. Nothing where the handle points at
    /// the eye, so that a drag could not say how far.
    pub fn take(hand: &Hand, grip: Grip, was: Placing, ray: &Ray) -> Option<Self> {
        let (way, from) = match grip {
            Grip::Round(i) => {
                let axis = *[Vec3::X, Vec3::Y, Vec3::Z].get(i)?;
                (axis, ray.across(hand.centre, axis)?)
            }
            _ => {
                let (_, way, _) = hand.arrows.iter().find(|(this, ..)| *this == grip)?;
                (*way, Vec3::splat(ray.along(hand.centre, *way)?))
            }
        };
        Some(Self { grip, tool: hand.tool, way, was, from })
    }

    /// Take the thing itself at the point `at` of it: it slides level with
    /// the ground, and that point stays under the pointer.
    pub fn over(was: Placing, at: Vec3) -> Self {
        Self { grip: Grip::Itself, tool: Tool::Move, way: Vec3::Y, was, from: at }
    }

    /// Where a drag to `ray` puts the thing, snapped or, if `free`, as the
    /// pointer has it. Nothing where the pointer says nothing.
    pub fn to(&self, ray: &Ray, free: bool) -> Option<Placing> {
        let centre = Vec3::from(self.was.at);
        let mut to = self.was;
        match (self.tool, self.grip) {
            (Tool::Turn, Grip::Round(i)) => {
                let now = ray.across(centre, self.way)?;
                if now.length() < 1e-4 || self.from.length() < 1e-4 {
                    return None;
                }
                let by = self.way.dot(self.from.cross(now)).atan2(self.from.dot(now)).to_degrees();
                let step = if free { 0.1 } else { SNAP_DEGREES };
                let [x, _, z] = self.was.turn;
                if i == 1 && x == 0.0 && z == 0.0 {
                    // Upright it stays upright, and its one number snaps.
                    to.turn[1] = wrapped(stepped(self.was.turn[1] + by, step));
                } else {
                    let by = Quat::from_axis_angle(self.way, stepped(by, step).to_radians());
                    let (y, x, z) = (by * turned(self.was.turn)).to_euler(EulerRot::YXZ);
                    to.turn = [x, y, z].map(|a| wrapped(stepped(a.to_degrees(), 0.01)));
                }
            }
            (Tool::Move, Grip::Along(i)) => {
                let by = ray.along(centre, self.way)? - self.from.x;
                let at = to.at.get_mut(i)?;
                *at = stepped(*at + by, if free { 0.001 } else { SNAP_METRES });
            }
            (Tool::Move, Grip::Itself) => {
                let by = ray.across(self.from, self.way)?;
                let step = if free { 0.001 } else { SNAP_METRES };
                let [x, _, z] = &mut to.at;
                for (at, by) in [(x, by.x), (z, by.z)] {
                    // Off the steps it stays so, the way it is not dragged.
                    if by.abs() >= step / 2.0 {
                        *at = stepped(*at + by, step);
                    }
                }
            }
            (Tool::Size, grip) => {
                let far = self.from.x;
                let times = ray.along(centre, self.way)? / if far.abs() < 1e-4 { return None } else { far };
                let step = if free { 0.001 } else { SNAP_SIZE };
                let sized = |was: f32| stepped(was.abs() * times, step).clamp(step.max(SMALLEST), LARGEST).copysign(was);
                match grip {
                    Grip::Along(i) => {
                        let size = to.scale.get_mut(i)?;
                        *size = sized(*size);
                    }
                    _ => {
                        // The first axis takes the step and the others keep
                        // their share of it.
                        let [x, ..] = self.was.scale;
                        let times = sized(x) / x;
                        to.scale = to.scale.map(|s| if s == x { sized(x) } else { stepped(s * times, 0.0001) });
                    }
                }
            }
            _ => return None,
        }
        Some(to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Vec2 = Vec2::new(960.0, 600.0);
    const REST: Placing = Placing { at: [3.0, 0.5, -1.0], turn: [0.0; 3], scale: [1.0; 3] };

    fn view() -> View {
        View { origin: Vec3::ZERO, rotation: Quat::IDENTITY, field_of_view: 0.7, aspect: 1.6 }
            .looking_at(Vec3::new(2.0, 5.0, 9.0), Vec3::new(2.0, 0.5, 0.0))
    }
    fn hand(tool: Tool, placing: &Placing) -> Hand {
        let at = Vec3::from(placing.at);
        Hand::new(tool, placing, &Bounds { low: at - 0.5, high: at + 0.5 }, view().origin, false)
    }
    /// Take the handle at `from` and drag it to `to`, both in the world.
    fn drag(tool: Tool, was: Placing, from: Vec3, to: Vec3, free: bool) -> (Grip, Placing) {
        let (view, hand) = (view(), hand(tool, &was));
        let pixel = |at| shown(&view, SIZE, at).unwrap();
        let grip = hand.grip(&view, SIZE, pixel(from)).expect("a handle there");
        let pull = Pull::take(&hand, grip, was, &Ray::through(&view, SIZE, pixel(from))).unwrap();
        (grip, pull.to(&Ray::through(&view, SIZE, pixel(to)), free).unwrap())
    }

    #[test]
    fn an_arrow_moves_along_its_own_axis_by_as_much_as_the_pointer_goes() {
        let at = Vec3::from(REST.at);
        for (i, axis) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter().enumerate() {
            let from = at + axis * 1.0;
            let (grip, to) = drag(Tool::Move, REST, from, from + axis * 0.813, true);
            assert_eq!(grip, Grip::Along(i));
            let mut want = REST;
            want.at[i] = stepped(REST.at[i] + 0.813, 0.001);
            assert!((to.at[i] - want.at[i]).abs() < 0.002, "{to:?}");
            to.at.iter().zip(want.at).enumerate().filter(|(k, _)| *k != i).for_each(|(_, (a, b))| assert_eq!(*a, b));
            let (_, snapped) = drag(Tool::Move, REST, from, from + axis * 0.813, false);
            want.at[i] = REST.at[i] + 0.75;
            assert_eq!(snapped, want);
        }
        // What stood off the steps comes onto them.
        let off = Placing { at: [3.1, 0.5, -1.0], ..REST };
        let from = Vec3::from(off.at) + Vec3::X;
        assert_eq!(drag(Tool::Move, off, from, from + Vec3::X * 0.2, false).1.at, [3.25, 0.5, -1.0]);
    }

    #[test]
    fn a_thing_dragged_itself_slides_level_and_the_point_it_was_taken_by_stays_under_the_pointer() {
        let off = Placing { at: [3.1, 0.6, -1.1], ..REST };
        let (view, taken) = (view(), Vec3::new(3.4, 1.1, -0.9));
        let to = |by: Vec3, free| {
            let pixel = shown(&view, SIZE, taken + by).unwrap();
            Pull::over(off, taken).to(&Ray::through(&view, SIZE, pixel), free).unwrap().at
        };
        let free = to(Vec3::new(1.37, 0.0, -0.61), true);
        assert!((free[0] - 4.47).abs() < 0.002 && free[1] == 0.6 && (free[2] + 1.71).abs() < 0.002, "{free:?}");
        assert_eq!(to(Vec3::new(1.37, 0.0, -0.61), false), [4.5, 0.6, -1.75]);
        // Dragged along x alone, it keeps its z though that is off the steps.
        assert_eq!(to(Vec3::new(-0.9, 0.0, 0.05), false), [2.25, 0.6, -1.1]);
        // Over the horizon the pointer says nothing.
        let up = Ray::through(&view, SIZE, Vec2::new(480.0, -900.0));
        assert_eq!(Pull::over(off, taken).to(&up, true), None);
    }

    #[test]
    fn a_ring_turns_about_its_axis() {
        let hand = hand(Tool::Turn, &REST);
        let (centre, r) = (Vec3::from(REST.at), hand.radius);
        let on = |degrees: f32| {
            let (sin, cos) = degrees.to_radians().sin_cos();
            // About y, from z towards x.
            centre + Vec3::new(sin, 0.0, cos) * r
        };
        let (grip, to) = drag(Tool::Turn, REST, on(20.0), on(62.0), false);
        assert_eq!((grip, to.turn), (Grip::Round(1), [0.0, 45.0, 0.0]));
        let (_, to) = drag(Tool::Turn, REST, on(20.0), on(62.0), true);
        assert!((to.turn[1] - 42.0).abs() < 0.15 && to.turn[0] == 0.0, "{to:?}");
        // Past half a turn it is said the short way round.
        let far = Placing { turn: [0.0, 170.0, 0.0], ..REST };
        assert_eq!(drag(Tool::Turn, far, on(20.0), on(50.0), false).1.turn, [0.0, -165.0, 0.0]);
        // One that is tipped turns about the world's axis all the same.
        let tipped = Placing { turn: [30.0, 0.0, 0.0], ..REST };
        let (_, to) = drag(Tool::Turn, tipped, on(20.0), on(62.0), false);
        let want = Quat::from_rotation_y(45f32.to_radians()) * turned(tipped.turn);
        assert!(turned(to.turn).dot(want).abs() > 1.0 - 1e-6, "{to:?}");
    }

    #[test]
    fn a_size_grows_from_the_things_own_origin_and_never_to_nothing() {
        let at = Vec3::from(REST.at);
        let (grip, to) = drag(Tool::Size, REST, at + Vec3::X * 1.0, at + Vec3::X * 1.52, false);
        assert_eq!((grip, to.scale), (Grip::Along(0), [1.5, 1.0, 1.0]));
        let (_, to) = drag(Tool::Size, REST, at + Vec3::X * 1.0, at - Vec3::X * 1.0, false);
        assert_eq!(to.scale, [SNAP_SIZE, 1.0, 1.0]);
        // Every way at once, each keeping its share, a mirrored one too.
        let was = Placing { scale: [2.0, 1.0, -2.0], ..REST };
        let way = Vec3::ONE.normalize();
        let (grip, to) = drag(Tool::Size, was, at + way * 1.4, at + way * 2.1, false);
        assert_eq!((grip, to.scale), (Grip::Every, [3.0, 1.5, -3.0]));
        // Along its own axes, turned with it.
        let turned = Placing { turn: [0.0, 90.0, 0.0], ..REST };
        let (grip, to) = drag(Tool::Size, turned, at - Vec3::Z * 1.0, at - Vec3::Z * 2.0, false);
        assert_eq!((grip, to.scale), (Grip::Along(0), [2.0, 1.0, 1.0]));
    }

    #[test]
    fn what_is_carried_keeps_its_place_in_the_whole() {
        let whole = |at, turn, size| Placing { at, turn, scale: [size; 3] };
        let from = whole([3.0, 0.5, -1.0], [0.0; 3], 1.0);
        let tipped = Placing { at: [4.0, 1.5, -1.0], turn: [30.0, 20.0, 10.0], scale: [2.0, 1.0, -0.5] };
        for to in [whole([3.25, 0.5, -1.0], [0.0; 3], 1.0), whole(from.at, [0.0, 45.0, 0.0], 1.0), whole(from.at, [15.0, 0.0, 30.0], 1.0), whole(from.at, [0.0; 3], 1.35)] {
            // As a part of one body goes, by the matrices the cooker uses.
            let want = matrix(&to) * matrix(&from).inverse() * matrix(&tipped);
            let now = carried(&tipped, &from, &to, false);
            assert!(matrix(&now).abs_diff_eq(want, 1e-3), "{to:?}: {now:?}");
            let lamp = Placing { turn: [0.0; 3], scale: [1.0; 3], ..tipped };
            assert_eq!(carried(&lamp, &from, &to, true), Placing { at: now.at, ..lamp });
        }
        // The numbers that do not change stay as they were written.
        let odd = Placing { at: [0.123456, 7.654321, 1.0], ..tipped };
        assert_eq!(carried(&odd, &from, &whole([3.0, 0.5, 0.0], [0.0; 3], 1.0), false), Placing { at: [0.123456, 7.654321, 2.0], ..tipped });
        // An upright one stays so.
        let up = Placing { turn: [0.0, 170.0, 0.0], ..tipped };
        assert_eq!(carried(&up, &from, &whole(from.at, [0.0, 45.0, 0.0], 1.0), false).turn, [0.0, -145.0, 0.0]);
    }

    #[test]
    fn a_handle_that_points_at_the_eye_is_not_taken_and_a_miss_takes_none() {
        let at = Vec3::from(REST.at);
        let ahead = View { origin: Vec3::ZERO, rotation: Quat::IDENTITY, field_of_view: 0.7, aspect: 1.6 }
            .looking_at(at + Vec3::Z * 9.0, at);
        let hand = Hand::new(Tool::Move, &REST, &Bounds { low: at - 0.5, high: at + 0.5 }, ahead.origin, false);
        let middle = Ray::through(&ahead, SIZE, SIZE / 2.0);
        assert!(Pull::take(&hand, Grip::Along(2), REST, &middle).is_none());
        assert_eq!(hand.grip(&ahead, SIZE, Vec2::new(40.0, 40.0)), None);
        // Something that must stay even has one handle for its size.
        let even = Hand::new(Tool::Size, &REST, &Bounds { low: at - 0.5, high: at + 0.5 }, ahead.origin, true);
        assert_eq!(even.arrows.iter().map(|a| a.0).collect::<Vec<_>>(), [Grip::Every]);
    }
}
