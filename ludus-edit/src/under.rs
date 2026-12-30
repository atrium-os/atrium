//! How far a thing is from what it would stand on.

use ludus::prelude::*;

use crate::Bounds;

/// Places looked at along each side of the thing's box: an odd number, so
/// that its middle is one, where a ball touches the ground.
const SIDE: u16 = 129;
/// How much of a side is left out at each end, so that what the thing only
/// touches beside it does not hold it up.
const EDGE: f32 = 0.005;

/// A triangle in the world, its corners in the order that turns its front
/// to who sees them go round to the left.
pub type Triangle = [Vec3; 3];

/// Heights at places over the ground under a box.
struct Heights {
    low: Vec2,
    step: Vec2,
    at: Vec<Option<f32>>,
}

impl Heights {
    fn new(over: &Bounds) -> Self {
        let (low, high) = (Vec2::new(over.low.x, over.low.z), Vec2::new(over.high.x, over.high.z));
        let size = high - low;
        Self {
            low: low + size * EDGE,
            step: size * (1.0 - 2.0 * EDGE) / f32::from(SIDE - 1),
            at: vec![None; usize::from(SIDE) * usize::from(SIDE)],
        }
    }

    /// Put the heights of `triangle` in, of two at a place the one that
    /// `better` takes.
    fn draw(&mut self, triangle: &Triangle, better: impl Fn(f32, Option<f32>) -> bool) {
        let flat = triangle.map(|p| Vec2::new(p.x, p.z));
        let [a, b, c] = flat;
        let whole = (b - a).perp_dot(c - a);
        // One on its edge has its heights in those beside it.
        if !whole.is_finite() || whole.abs() < 1e-12 {
            return;
        }
        let (least, most) = (a.min(b).min(c), a.max(b).max(c));
        // Which places along a side are in the triangle's box; a cast of a
        // float saturates.
        let along = |least: f32, most: f32, low: f32, step: f32| {
            let place = |x: f32| ((x - low) / step.max(1e-9)).clamp(-1.0, f32::from(SIDE));
            (place(least).floor().max(0.0) as u16)..=(place(most).ceil().min(f32::from(SIDE - 1)).max(0.0) as u16)
        };
        if most.cmplt(self.low).any() || least.cmpgt(self.low + self.step * f32::from(SIDE - 1)).any() {
            return;
        }
        for row in along(least.y, most.y, self.low.y, self.step.y) {
            for column in along(least.x, most.x, self.low.x, self.step.x) {
                let p = self.low + self.step * Vec2::new(f32::from(column), f32::from(row));
                let part = [(b - p).perp_dot(c - p), (c - p).perp_dot(a - p), (a - p).perp_dot(b - p)].map(|x| x / whole);
                if part.iter().any(|x| *x < -1e-4) {
                    continue;
                }
                let height: f32 = part.iter().zip(triangle).map(|(x, p)| x * p.y).sum();
                if let Some(at) = self.at.get_mut(usize::from(row) * usize::from(SIDE) + usize::from(column)) {
                    if height.is_finite() && better(height, *at) {
                        *at = Some(height);
                    }
                }
            }
        }
    }
}

/// How far down a thing in the box `over` can go until it stands on
/// something of `others`; less than nothing if it is sunk into it. What it
/// is sunk into past its middle is above it and does not count, and
/// neither does what faces down. Nothing where there is only air below.
pub fn gap(over: &Bounds, thing: impl Iterator<Item = Triangle>, others: impl Iterator<Item = Triangle>) -> Option<f32> {
    let (mut under, mut ground) = (Heights::new(over), Heights::new(over));
    thing.for_each(|t| under.draw(&t, |height, was| was.is_none_or(|was| height < was)));
    let middle = over.centre().y;
    for t in others.filter(|[a, b, c]| (b - a).cross(c - a).y > 0.0) {
        ground.draw(&t, |height, was| height <= middle && was.is_none_or(|was| height > was));
    }
    // A sheet that stands on its edge has nothing at any place.
    let sheet = under.at.iter().all(Option::is_none).then_some(over.low.y);
    let gaps = under.at.iter().zip(&ground.at).filter_map(|(under, ground)| Some(under.or(sheet)? - (*ground)?));
    gaps.reduce(f32::min)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A box whose faces look outward.
    fn block(low: Vec3, high: Vec3) -> Vec<Triangle> {
        let c = Bounds { low, high }.corners();
        let quads = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]];
        quads.iter().flat_map(|q| [[c[q[0]], c[q[1]], c[q[2]]], [c[q[0]], c[q[2]], c[q[3]]]]).collect()
    }
    fn down(thing: &[Triangle], others: &[Triangle]) -> Option<f32> {
        gap(&Bounds::round(thing.iter().flatten().copied()).unwrap(), thing.iter().copied(), others.iter().copied())
    }
    fn near(a: Option<f32>, b: f32) -> bool {
        a.is_some_and(|a| (a - b).abs() < 0.01)
    }

    #[test]
    fn a_thing_goes_down_to_the_highest_that_is_under_it_and_not_to_what_is_beside_or_above() {
        let crate_ = block(Vec3::new(2.0, 3.0, 0.0), Vec3::new(3.0, 4.0, 1.0));
        let floor = block(Vec3::new(-9.0, -1.0, -9.0), Vec3::new(9.0, 0.0, 9.0));
        assert!(near(down(&crate_, &floor), 3.0));
        let with = |other: Vec<Triangle>| down(&crate_, &[floor.clone(), other].concat());
        // A corner of it over another is enough; side by side is not.
        assert!(near(with(block(Vec3::new(2.9, 0.0, 0.9), Vec3::new(4.0, 1.0, 2.0))), 2.0));
        assert!(near(with(block(Vec3::new(3.0, 0.0, 0.0), Vec3::new(4.0, 1.0, 1.0))), 3.0));
        // What it is a little sunk into lifts it; what is over its middle
        // is above it.
        assert!(near(with(block(Vec3::new(2.0, 0.0, 0.0), Vec3::new(4.0, 3.25, 1.0))), -0.25));
        assert!(near(with(block(Vec3::new(2.0, 2.0, 0.0), Vec3::new(4.0, 3.75, 1.0))), 3.0));
        assert_eq!(down(&crate_, &block(Vec3::new(5.0, 0.0, 0.0), Vec3::new(6.0, 1.0, 1.0))), None);
        assert_eq!(down(&crate_, &[]), None);
        // Upright and thin as a sheet, it stands on its lower edge.
        let c = [Vec3::new(2.0, 1.0, 0.5), Vec3::new(3.0, 1.0, 0.5), Vec3::new(2.0, 2.0, 0.5)];
        assert!(near(down(&[c], &floor), 1.0));
    }

    #[test]
    fn a_slope_holds_a_box_at_its_edge_and_a_point_where_it_is() {
        // Rising with x by one in two.
        let slope = [[Vec3::new(-8.0, -4.0, 8.0), Vec3::new(8.0, 4.0, 8.0), Vec3::new(8.0, 4.0, -8.0)], [Vec3::new(-8.0, -4.0, 8.0), Vec3::new(8.0, 4.0, -8.0), Vec3::new(-8.0, -4.0, -8.0)]];
        assert!(near(down(&block(Vec3::new(1.0, 3.0, 0.0), Vec3::new(2.0, 3.5, 1.0)), &slope), 2.0));
        // A peak turned down, which touches with its middle alone.
        let (tip, high) = (Vec3::new(1.0, 3.0, 1.0), 4.0);
        let base = [Vec3::new(0.0, high, 0.0), Vec3::new(2.0, high, 0.0), Vec3::new(2.0, high, 2.0), Vec3::new(0.0, high, 2.0)];
        let peak: Vec<Triangle> = (0..4).map(|i| [tip, base[i], base[(i + 1) % 4]]).collect();
        assert!((down(&peak, &slope).unwrap() - 2.5).abs() < 1e-3);
        // The same from below holds nothing up: it faces down.
        assert_eq!(down(&peak, &slope.map(|[a, b, c]| [a, c, b])), None);
    }
}
