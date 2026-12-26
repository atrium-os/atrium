//! Particles: an emitter is numbers, and where each of its particles is at
//! a given age is a closed formula of those numbers. Nobody keeps a
//! particle: the reference and every renderer of the scene call
//! [`EmitterParams::live`] and draw what it returns.

use serde::{Deserialize, Serialize};

use crate::PhysicalCameraParams;

/// Particles one emitter may have alive at once.
pub const MAX_EMITTER_PARTICLES: u32 = 4096;
/// Particles every emitter of a scene together may have alive at once.
pub const MAX_SCENE_PARTICLES: u32 = 1 << 16;
/// The longest side a particle is drawn with, as a part of the longer edge
/// of the view at the particle's depth.
pub const MAX_PARTICLE_VIEW: f32 = 0.25;
/// How much the particles of a scene together may cover in one frame, in
/// views: what they cost a renderer to fill is bounded by this and the
/// frame's size, whatever their count and sizes.
pub const MAX_SCENE_FILL: f64 = 8.0;
/// [`EmitterParams::blend`]: each particle's colour is added to what is
/// behind it.
pub const BLEND_ADD: u8 = 0;
/// [`EmitterParams::blend`]: each particle covers what is behind it by its
/// alpha, the farthest from the eye first.
pub const BLEND_OVER: u8 = 1;

/// The declaration an [`EMITTER`](crate::EMITTER) record carries. Setting
/// the record again with a later `age` is how its particles move.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct EmitterParams {
    /// Where particles are born, in world metres.
    pub origin: [f32; 3],
    /// Seconds since the emitter began. Particle `i` is born at `i / rate`.
    pub age: f32,
    /// Particles born a second.
    pub rate: f32,
    /// Seconds a particle lives.
    pub lifetime: f32,
    /// The axis of the cone of starting velocities. Any length from a
    /// thousandth to a thousand.
    pub direction: [f32; 3],
    /// The cone's half angle, in radians: zero for a jet, pi for every way.
    pub spread: f32,
    /// The least and the greatest starting speed, in metres a second.
    pub speed: [f32; 2],
    /// Metres a second squared, on every particle alike.
    pub gravity: [f32; 3],
    /// A particle's side at birth and at death, in metres.
    pub size: [f32; 2],
    /// Its colour and alpha at birth and at death, each 0..=1. A renderer
    /// holds each to a byte, as [`Particle::tint`] does.
    pub colour: [[f32; 4]; 2],
    /// A texture whose colour multiplies the particle's, or zero for none.
    pub texture: u32,
    /// [`BLEND_ADD`] or [`BLEND_OVER`].
    pub blend: u8,
    /// A particle fades to nothing towards its edge, as a disc, instead of
    /// being a square.
    pub soft: bool,
    /// Which of the possible sprays this is.
    pub seed: u32,
    /// The most particles alive at once: `rate * lifetime`, rounded up, may
    /// not be more, and it is what the emitter is charged for. The product
    /// is of the two floats as they are, so 150 a second for 1.2 seconds
    /// needs 181.
    pub ceiling: u32,
}

/// One live particle: a square that faces the eye.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Particle {
    /// Its centre, in world metres.
    pub centre: [f32; 3],
    /// Its side, in metres.
    pub size: f32,
    /// Its colour and alpha as a renderer holds them: 0..=255 for 0..=1.
    pub tint: [u8; 4],
}

impl Particle {
    /// How much of the particle there is at (u, v) on it, (0, 0) its top
    /// left as the eye sees it: its alpha, fading towards the edge of a
    /// soft one.
    pub fn amount(&self, soft: bool, uv: [f32; 2]) -> f32 {
        let alpha = f32::from(self.tint[3]) / 255.0;
        if !soft {
            return alpha;
        }
        let (x, y) = (2.0 * uv[0] - 1.0, 2.0 * uv[1] - 1.0);
        alpha * (1.0 - (x * x + y * y)).max(0.0)
    }
}

fn mix(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

/// The `k`th number in [0, 1) of particle `i` of the spray `seed`.
fn chance(seed: u32, i: u64, k: u32) -> f32 {
    // Truncations meant: the two halves of the index are mixed in turn.
    let index = mix(i as u32) ^ mix((i >> 32) as u32 ^ 0x9e37_79b9);
    (mix(seed ^ mix(index.wrapping_add(k.wrapping_mul(0x85eb_ca6b)))) >> 8) as f32 / 16_777_216.0
}

fn length(v: [f32; 3]) -> f32 {
    v.iter().map(|x| x * x).sum::<f32>().sqrt()
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

impl EmitterParams {
    /// Every number finite and in range, and the ceiling enough for the
    /// rate and the lifetime.
    pub(crate) fn valid(&self) -> bool {
        // Each test is false for a NaN.
        self.origin.iter().all(|x| x.abs() <= 1e6)
            && (0.0..=1e6).contains(&self.age)
            && self.rate > 0.0
            && self.rate <= 1e4
            && (1e-3..=60.0).contains(&self.lifetime)
            && self.direction.iter().all(|x| x.abs() <= 1e3)
            && (1e-3..=1e3).contains(&length(self.direction))
            && (0.0..=std::f32::consts::PI).contains(&self.spread)
            && self.speed[0] >= 0.0
            && self.speed[0] <= self.speed[1]
            && self.speed[1] <= 1e3
            && self.gravity.iter().all(|x| x.abs() <= 1e3)
            && self.size.iter().all(|x| (0.0..=1e3).contains(x))
            && self.colour.iter().flatten().all(|x| (0.0..=1.0).contains(x))
            && matches!(self.blend, BLEND_ADD | BLEND_OVER)
            && (1..=MAX_EMITTER_PARTICLES).contains(&self.ceiling)
            && (f64::from(self.rate) * f64::from(self.lifetime)).ceil() <= f64::from(self.ceiling)
    }

    /// The particles alive at this age, the oldest first: at most
    /// `ceiling` of them, the newest if there would be more.
    pub fn live(&self) -> Vec<Particle> {
        let (age, rate, lifetime) = (f64::from(self.age), f64::from(self.rate), f64::from(self.lifetime));
        if !self.valid() {
            return Vec::new();
        }
        // Particle `i` is alive while 0 <= age - i / rate < lifetime. The
        // casts saturate, and `valid` keeps both products far inside u64.
        let newest = (age * rate).floor() as u64;
        let oldest = (((age - lifetime) * rate).floor() + 1.0).max(0.0) as u64;
        let oldest = oldest.max((newest + 1).saturating_sub(u64::from(self.ceiling)));
        // Two directions across the cone's axis.
        let axis = self.direction.map(|x| x / length(self.direction));
        let aside = if axis[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0] };
        let across = cross(aside, axis);
        let across = across.map(|x| x / length(across));
        let other = cross(axis, across);
        (oldest..=newest)
            .filter_map(|i| {
                let lived = (age - i as f64 / rate) as f32;
                if !(0.0..self.lifetime).contains(&lived) {
                    return None;
                }
                // Even over the cone's cap: the cosine of the angle from
                // the axis is even between one and the spread's.
                let cosine = 1.0 - chance(self.seed, i, 0) * (1.0 - self.spread.cos());
                let sine = (1.0 - cosine * cosine).max(0.0).sqrt();
                let (s, c) = (std::f32::consts::TAU * chance(self.seed, i, 1)).sin_cos();
                let speed = self.speed[0] + chance(self.seed, i, 2) * (self.speed[1] - self.speed[0]);
                let centre = std::array::from_fn(|k| {
                    let way = axis[k] * cosine + (across[k] * c + other[k] * s) * sine;
                    self.origin[k] + way * speed * lived + 0.5 * self.gravity[k] * lived * lived
                });
                let part = lived / self.lifetime;
                let tint = std::array::from_fn(|k| {
                    let value = self.colour[0][k] + (self.colour[1][k] - self.colour[0][k]) * part;
                    // In 0..=255 after the clamp.
                    (value.clamp(0.0, 1.0) * 255.0).round() as u8
                });
                Some(Particle { centre, size: self.size[0] + (self.size[1] - self.size[0]) * part, tint })
            })
            .collect()
    }

    /// [`live`](Self::live) in the order they are drawn for `camera`: as
    /// they are for an adding emitter, and the farthest in front of the eye
    /// first for one whose particles cover.
    pub fn drawn(&self, camera: &PhysicalCameraParams) -> Vec<Particle> {
        let Some(view) = View::of(camera) else { return Vec::new() };
        let mut particles: Vec<(f32, Particle)> = self
            .live()
            .into_iter()
            .filter_map(|p| view.fitted(p).map(|p| (view.depth(&p), p)))
            .collect();
        if self.blend == BLEND_OVER {
            // Stable: particles at one depth keep their order of birth.
            particles.sort_by(|a, b| b.0.total_cmp(&a.0));
        }
        particles.into_iter().map(|(_, p)| p).collect()
    }
}

/// What every emitter of a scene draws for `camera`, one list an emitter
/// in the order given, each as [`EmitterParams::drawn`] has it and
/// together within [`MAX_SCENE_FILL`]: where the particles would cover
/// more, the farthest from the eye are left out, whichever emitter's
/// they are. The reference and every renderer draw exactly these.
pub fn sprayed<'a>(
    emitters: impl IntoIterator<Item = &'a EmitterParams>,
    camera: &PhysicalCameraParams,
) -> Vec<Vec<Particle>> {
    let mut lists: Vec<Vec<Particle>> = emitters.into_iter().map(|e| e.drawn(camera)).collect();
    let Some(view) = View::of(camera) else { return lists };
    // Each particle's depth and cover, once.
    let mut order: Vec<(f32, u32, u32, f64)> = Vec::with_capacity(lists.iter().map(Vec::len).sum());
    let mut fill = 0.0;
    for (e, list) in lists.iter().enumerate() {
        for (i, p) in list.iter().enumerate() {
            let cover = view.cover(p);
            fill += cover;
            // A scene has at most 65,536 particles: the indices fit.
            order.push((view.depth(p), e as u32, i as u32, cover));
        }
    }
    if fill <= MAX_SCENE_FILL {
        return lists;
    }
    // Nearest first; particles at one depth in the order they are drawn.
    // Only the nearest are wanted, so only they are sorted: the nearest
    // `some` are parted from the rest and put in order, and four times
    // as many if those do not use the budget up.
    let nearer = |a: &(f32, u32, u32, f64), b: &(f32, u32, u32, f64)| {
        a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
    };
    let mut some = 256;
    let within = loop {
        let sorted = some.min(order.len());
        if sorted < order.len() {
            order.select_nth_unstable_by(sorted, nearer);
        }
        order[..sorted].sort_unstable_by(nearer);
        let mut total = 0.0;
        let within = order[..sorted].iter().take_while(|p| {
            total += p.3;
            total <= MAX_SCENE_FILL
        });
        let within = within.count();
        if within < sorted || sorted == order.len() {
            break within;
        }
        some *= 4;
    };
    let mut kept: Vec<Vec<bool>> = lists.iter().map(|list| vec![false; list.len()]).collect();
    for &(_, e, i, _) in &order[..within] {
        kept[e as usize][i as usize] = true;
    }
    for (list, kept) in lists.iter_mut().zip(kept) {
        let mut kept = kept.into_iter();
        list.retain(|_| kept.next() == Some(true));
    }
    lists
}

/// A camera as particles need it: where the eye is, which way it looks,
/// and how wide and high the view is a metre in front of it.
struct View {
    eye: [f32; 3],
    forward: [f32; 3],
    /// The view's width and height at depth one.
    extent: [f32; 2],
}

impl View {
    /// `None` for a camera that sees nothing: no particle is drawn for it.
    fn of(camera: &PhysicalCameraParams) -> Option<View> {
        let (_, _, forward) = facing(camera);
        let plane: f32 = (0..3).map(|k| (camera.lower_left[k] - camera.origin[k]) * forward[k]).sum();
        let extent = [length(camera.horizontal) / plane, length(camera.vertical) / plane];
        (plane > 0.0 && extent.iter().all(|x| x.is_finite() && *x > 0.0)).then_some(View {
            eye: camera.origin,
            forward,
            extent,
        })
    }

    /// How far in front of the eye the particle's centre is.
    fn depth(&self, p: &Particle) -> f32 {
        (0..3).map(|k| (p.centre[k] - self.eye[k]) * self.forward[k]).sum()
    }

    /// The particle as it is drawn: no larger than [`MAX_PARTICLE_VIEW`]
    /// allows where it is, and not at all at or behind the eye, where its
    /// square is out of every pixel's sight.
    fn fitted(&self, p: Particle) -> Option<Particle> {
        let depth = self.depth(&p);
        let most = MAX_PARTICLE_VIEW * self.extent[0].max(self.extent[1]) * depth;
        (depth > 0.0 && most > 0.0).then_some(Particle { size: p.size.min(most), ..p })
    }

    /// The part of the view the particle's square would cover if all of
    /// it were in the view.
    fn cover(&self, p: &Particle) -> f64 {
        let depth = f64::from(self.depth(p));
        let side = f64::from(p.size);
        side * side / (f64::from(self.extent[0]) * depth * f64::from(self.extent[1]) * depth)
    }
}

/// The directions a particle's square lies along for `camera`, each of
/// length one: to the right of the picture, up it, and into it.
pub fn facing(camera: &PhysicalCameraParams) -> ([f32; 3], [f32; 3], [f32; 3]) {
    let unit = |v: [f32; 3]| {
        let l = length(v);
        if l > 0.0 { v.map(|x| x / l) } else { v }
    };
    let (right, up) = (unit(camera.horizontal), unit(camera.vertical));
    (right, up, unit(cross(up, right)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fountain() -> EmitterParams {
        EmitterParams {
            origin: [1.0, 2.0, 3.0],
            age: 0.0,
            rate: 4.0,
            lifetime: 1.0,
            direction: [0.0, 2.0, 0.0],
            spread: 0.0,
            speed: [3.0, 3.0],
            gravity: [0.0, -10.0, 0.0],
            size: [0.2, 0.6],
            colour: [[1.0, 0.5, 0.0, 1.0], [0.0, 0.5, 1.0, 0.0]],
            texture: 0,
            blend: BLEND_ADD,
            soft: false,
            seed: 7,
            ceiling: 4,
        }
    }

    #[test]
    fn a_jet_is_where_the_formula_worked_by_hand_puts_it() {
        // Age 1.125 s at four a second living one second: particles 1 to
        // 4, born at 0.25, 0.5, 0.75 and 1.0, so aged 0.875 down to 0.125
        // (particle 0 died at age 1). A jet straight up at 3 m/s under
        // -10: height 3a - 5a^2 above the origin.
        let live = EmitterParams { age: 1.125, ..fountain() }.live();
        let ages = [0.875f32, 0.625, 0.375, 0.125];
        assert_eq!(live.len(), 4);
        for (p, a) in live.iter().zip(ages) {
            let want = [1.0, 2.0 + 3.0 * a - 5.0 * a * a, 3.0];
            assert!((0..3).all(|k| (p.centre[k] - want[k]).abs() < 1e-5), "aged {a}: {:?}, not {want:?}", p.centre);
            assert!((p.size - (0.2 + 0.4 * a)).abs() < 1e-6, "aged {a}: side {}", p.size);
            let tint = [1.0 - a, 0.5, a, 1.0 - a].map(|v| (v * 255.0).round() as u8);
            assert_eq!(p.tint, tint, "aged {a}");
        }
        // Worked through for the oldest: 2 + 2.625 - 3.828125.
        assert!((live[0].centre[1] - 0.796_875).abs() < 1e-5);

        // Before the first second there are fewer; a particle is born at
        // age zero and gone at exactly its lifetime.
        assert_eq!(EmitterParams { age: 0.0, ..fountain() }.live().len(), 1);
        assert_eq!(EmitterParams { age: 0.6, ..fountain() }.live().len(), 3);
        assert_eq!(EmitterParams { age: 1.0, ..fountain() }.live().len(), 4);
        // Long after, still four, and never more than the ceiling.
        for age in [10.0, 1000.3, 99_999.9, 1e6] {
            let n = EmitterParams { age, ..fountain() }.live().len();
            assert!((3..=4).contains(&n), "{n} alive at {age}");
        }
    }

    #[test]
    fn a_spray_stays_in_its_cone_at_its_speeds_and_is_the_same_every_time() {
        let spray = EmitterParams {
            origin: [0.0; 3],
            age: 20.0,
            rate: 400.0,
            lifetime: 2.0,
            direction: [1.0, 1.0, 0.0],
            spread: 0.5,
            speed: [1.0, 2.0],
            gravity: [0.0; 3],
            ceiling: 800,
            ..fountain()
        };
        let live = spray.live();
        assert_eq!(live.len(), 800);
        assert_eq!(live, spray.live());
        let axis = [0.5f32.sqrt(), 0.5f32.sqrt(), 0.0];
        let (mut widest, mut slowest, mut fastest) = (0f32, f32::MAX, 0f32);
        // Particles 7201 to 8000. The newest is aged zero and so at the
        // origin; the others tell.
        for (i, p) in live.iter().enumerate().take(799) {
            let lived = 2.0 - (i + 1) as f32 / 400.0;
            let gone = length(p.centre);
            let speed = gone / lived;
            let angle = ((0..3).map(|k| p.centre[k] * axis[k]).sum::<f32>() / gone).clamp(-1.0, 1.0).acos();
            assert!(angle <= 0.5 + 1e-3, "particle {i} is {angle} from the axis");
            assert!((1.0 - 1e-3..=2.0 + 1e-3).contains(&speed), "particle {i} goes at {speed}");
            widest = widest.max(angle);
            slowest = slowest.min(speed);
            fastest = fastest.max(speed);
        }
        // And it fills them: the numbers are not all alike.
        assert!(widest > 0.45 && slowest < 1.05 && fastest > 1.95, "{widest} {slowest} {fastest}");
        // Another seed is another spray.
        assert_ne!(EmitterParams { seed: 8, ..spray.clone() }.live(), live);
    }

    #[test]
    fn covering_particles_are_drawn_from_the_farthest() {
        let camera = PhysicalCameraParams {
            origin: [0.0, 0.0, 5.0],
            lower_left: [-1.0, -1.0, 4.0],
            horizontal: [2.0, 0.0, 0.0],
            vertical: [0.0, 2.0, 0.0],
        };
        let (right, up, forward) = facing(&camera);
        assert_eq!((right, up, forward), ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, -1.0]));
        // A jet towards the eye: the oldest particle is the nearest.
        let jet = EmitterParams { direction: [0.0, 0.0, 1.0], gravity: [0.0; 3], age: 1.125, ..fountain() };
        let born = jet.drawn(&camera);
        assert!(born.windows(2).all(|w| w[0].centre[2] > w[1].centre[2]), "adding: in order of birth");
        let covering = EmitterParams { blend: BLEND_OVER, ..jet }.drawn(&camera);
        assert!(covering.windows(2).all(|w| w[0].centre[2] < w[1].centre[2]), "covering: the farthest first");
    }

    #[test]
    fn what_particles_cover_is_bounded_whatever_their_count_and_sizes() {
        // 16 by 9, two metres wide a metre in front of the eye.
        let camera = PhysicalCameraParams {
            origin: [0.0, 0.0, 5.0],
            lower_left: [-1.0, -0.5625, 4.0],
            horizontal: [2.0, 0.0, 0.0],
            vertical: [0.0, 1.125, 0.0],
        };
        // 4,000 particles a kilometre across, in a line away from the eye
        // from one to five metres in front of it.
        let huge = EmitterParams {
            origin: [0.0, 0.0, 4.0],
            age: 3.9995,
            rate: 1000.0,
            lifetime: 4.0,
            direction: [0.0, 0.0, -1.0],
            spread: 0.0,
            speed: [1.0, 1.0],
            gravity: [0.0; 3],
            size: [1e3, 1e3],
            colour: [[1.0; 4]; 2],
            ceiling: MAX_EMITTER_PARTICLES,
            ..fountain()
        };
        assert!(huge.valid());
        assert_eq!(huge.live().len(), 4000);

        // Each is drawn a quarter of the view's width across where it is.
        let drawn = huge.drawn(&camera);
        assert_eq!(drawn.len(), 4000);
        let view = View::of(&camera).unwrap();
        for p in &drawn {
            let depth = 4.0 - p.centre[2] + 1.0;
            assert!((p.size - 0.5 * depth).abs() <= 1e-5 * depth, "{} at depth {depth}", p.size);
            // A quarter of the width by four ninths of the height.
            assert!((view.cover(p) - 1.0 / 9.0).abs() < 1e-5);
        }
        // A small particle is drawn its own size.
        let small = EmitterParams { size: [0.25, 0.25], ..huge.clone() };
        assert!(small.drawn(&camera).iter().all(|p| p.size == 0.25));

        // Sixteen such emitters are 64,000 particles, and what is drawn of
        // them covers eight views and no more: 72 ninths, the nearest.
        let scene: Vec<EmitterParams> = (0..16).map(|seed| EmitterParams { seed, ..huge.clone() }).collect();
        let lists = sprayed(&scene, &camera);
        assert_eq!(lists.len(), 16);
        let all: Vec<&Particle> = lists.iter().flatten().collect();
        let fill: f64 = all.iter().map(|p| view.cover(p)).sum();
        assert!(fill <= MAX_SCENE_FILL && fill > MAX_SCENE_FILL - 0.2, "{fill}");
        assert!((71..=72).contains(&all.len()), "{}", all.len());
        let farthest = all.iter().map(|p| view.depth(p)).fold(0.0, f32::max);
        // Everything nearer than the farthest one drawn is drawn.
        let nearer = |p: &&Particle| view.depth(p) < farthest;
        let offered: Vec<Particle> = scene.iter().flat_map(|e| e.drawn(&camera)).collect();
        assert_eq!(all.iter().filter(|p| nearer(p)).count(), offered.iter().filter(nearer).count());
        // The same with particles a tenth of a metre across, which no
        // clamp touches: about two thousand of the nearest fill the bound.
        let fine: Vec<EmitterParams> = scene.iter().map(|e| EmitterParams { size: [0.1, 0.1], ..e.clone() }).collect();
        let lists = sprayed(&fine, &camera);
        let all: Vec<&Particle> = lists.iter().flatten().collect();
        let fill: f64 = all.iter().map(|p| view.cover(p)).sum();
        assert!(fill <= MAX_SCENE_FILL && fill > MAX_SCENE_FILL - 0.01, "{fill}");
        assert!((1900..2200).contains(&all.len()), "{}", all.len());
        let farthest = all.iter().map(|p| view.depth(p)).fold(0.0, f32::max);
        let nearer = |p: &&Particle| view.depth(p) < farthest;
        let offered: Vec<Particle> = fine.iter().flat_map(|e| e.drawn(&camera)).collect();
        assert_eq!(all.iter().filter(|p| nearer(p)).count(), offered.iter().filter(nearer).count());
        // Under the bound nothing is left out, and each list is its
        // emitter's own.
        let few: Vec<EmitterParams> = (0..3).map(|seed| EmitterParams { seed, ..fountain() }).collect();
        let few: Vec<EmitterParams> = few.into_iter().map(|e| EmitterParams { age: 1.125, ..e }).collect();
        assert_eq!(sprayed(&few, &camera), few.iter().map(|e| e.drawn(&camera)).collect::<Vec<_>>());

        // Behind the eye nothing is drawn, nor for a camera with no view.
        let behind = EmitterParams { origin: [0.0, 0.0, 9.0], direction: [0.0, 0.0, 1.0], ..huge.clone() };
        assert!(behind.drawn(&camera).is_empty());
        let flat = PhysicalCameraParams { horizontal: [0.0; 3], ..camera };
        assert!(huge.drawn(&flat).is_empty());
    }

    #[test]
    fn an_emitter_out_of_range_is_refused_and_has_no_particles() {
        let bad: [fn(&mut EmitterParams); 14] = [
            |e| e.origin[1] = f32::NAN,
            |e| e.age = -1.0,
            |e| e.age = f32::INFINITY,
            |e| e.rate = 0.0,
            |e| e.rate = 2e4,
            |e| e.lifetime = 0.0,
            |e| e.direction = [0.0; 3],
            |e| e.spread = 4.0,
            |e| e.speed = [2.0, 1.0],
            |e| e.gravity[0] = f32::NAN,
            |e| e.size[1] = -1.0,
            |e| e.colour[1][3] = 1.5,
            |e| e.blend = 2,
            // Four a second for a second and a bit need five.
            |e| e.lifetime = 1.01,
        ];
        assert!(fountain().valid());
        for (i, spoil) in bad.iter().enumerate() {
            let mut e = fountain();
            spoil(&mut e);
            assert!(!e.valid(), "case {i}");
            assert!(e.live().is_empty(), "case {i}");
        }
        let mut e = fountain();
        e.ceiling = MAX_EMITTER_PARTICLES + 1;
        assert!(!e.valid());
    }
}
