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
        let mut particles = self.live();
        if self.blend == BLEND_OVER {
            let (_, _, forward) = facing(camera);
            let depth = |p: &Particle| -> f32 {
                (0..3).map(|k| (p.centre[k] - camera.origin[k]) * forward[k]).sum()
            };
            // Stable: particles at one depth keep their order of birth.
            particles.sort_by(|a, b| depth(b).total_cmp(&depth(a)));
        }
        particles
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
