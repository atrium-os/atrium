//! Where the editor looks from: an eye that turns about a point.

use ludus::prelude::*;

use crate::Bounds;

/// How near the eye comes to its point and how far it goes, in metres.
const NEAREST: f32 = 0.05;
const FARTHEST: f32 = 1e5;
/// Short of straight up and down, where the view would have no level way.
const STEEPEST: f32 = 1.55;

/// An eye level with the ground, looking at a point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Eye {
    pub target: Vec3,
    /// From the point to the eye, in metres.
    pub distance: f32,
    /// Radians about the vertical; none looks along -z.
    pub heading: f32,
    /// Radians up (looking up at the point) or down.
    pub tilt: f32,
}

impl Eye {
    /// The eye of `view`, turning about what the view has before it at the
    /// depth of `about`'s middle.
    pub fn of(view: &View, about: Option<Bounds>) -> Self {
        let forward = view.rotation * Vec3::NEG_Z;
        let distance = about.map_or(10.0, |b| (b.centre() - view.origin).dot(forward)).clamp(1.0, FARTHEST);
        Self {
            target: view.origin + forward * distance,
            distance,
            heading: f32::atan2(-forward.x, -forward.z),
            tilt: forward.y.clamp(-1.0, 1.0).asin().clamp(-STEEPEST, STEEPEST),
        }
    }

    fn rotation(&self) -> Quat {
        Quat::from_rotation_y(self.heading) * Quat::from_rotation_x(self.tilt)
    }

    /// `view` seen from here.
    pub fn view(&self, view: &View) -> View {
        let rotation = self.rotation();
        View { origin: self.target + rotation * Vec3::Z * self.distance, rotation, ..*view }
    }

    /// Turn about the point: the scene follows a pointer dragged by `by`
    /// pixels over a picture `height` pixels high.
    pub fn turn(&mut self, by: Vec2, height: f32) {
        let angle = by * std::f32::consts::PI / height.max(1.0);
        self.heading = (self.heading - angle.x).rem_euclid(std::f32::consts::TAU);
        self.tilt = (self.tilt - angle.y).clamp(-STEEPEST, STEEPEST);
    }

    /// Slide along the picture, so that what is at the point's depth stays
    /// under the pointer.
    pub fn slide(&mut self, by: Vec2, height: f32, view: &View) {
        let metres = 2.0 * (view.field_of_view / 2.0).tan() * self.distance / height.max(1.0);
        let rotation = self.rotation();
        let to = self.target + (rotation * Vec3::NEG_X * by.x + rotation * Vec3::Y * by.y) * metres;
        self.target = to.clamp(Vec3::splat(-FARTHEST), Vec3::splat(FARTHEST));
    }

    /// Come nearer (below one) or go farther.
    pub fn approach(&mut self, times: f32) {
        self.distance = (self.distance * times).clamp(NEAREST, FARTHEST);
    }

    /// Look at the whole of `at` from the way it is looked at now.
    pub fn frame(&mut self, at: Bounds, view: &View) {
        self.target = at.centre();
        // The narrower of the picture's two angles must hold it.
        let up = (view.field_of_view / 2.0).tan();
        let narrow = up.min(up * view.aspect).atan();
        self.distance = (at.radius().max(NEAREST) / narrow.sin().max(1e-3) * 1.2).clamp(NEAREST, FARTHEST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> View {
        View { origin: Vec3::ZERO, rotation: Quat::IDENTITY, field_of_view: 0.8, aspect: 1.5 }
            .looking_at(Vec3::new(3.0, 4.0, 9.0), Vec3::new(-1.0, 0.5, 0.0))
    }

    /// Where a view shows `at`: -1 to 1 from left to right and bottom to
    /// top, and how far ahead.
    fn seen(view: &View, at: Vec3) -> Vec3 {
        let p = view.rotation.inverse() * (at - view.origin);
        let up = (view.field_of_view / 2.0).tan();
        Vec3::new(p.x / -p.z / (up * view.aspect), p.y / -p.z / up, -p.z)
    }

    #[test]
    fn the_eye_of_a_view_sees_what_the_view_does() {
        let (view, about) = (view(), Bounds { low: Vec3::splat(-2.0), high: Vec3::splat(2.0) });
        let again = Eye::of(&view, Some(about)).view(&view);
        assert!(again.origin.distance(view.origin) < 1e-4, "{again:?}");
        assert!(again.rotation.dot(view.rotation).abs() > 1.0 - 1e-6, "{again:?}");
        // A view straight down has no heading, and still an eye.
        let straight = View { rotation: Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2), ..view };
        let down = Eye::of(&straight, None);
        assert!(down.tilt == -STEEPEST && down.view(&view).origin.is_finite());
    }

    #[test]
    fn a_dragged_picture_stays_under_the_pointer_and_the_eye_never_goes_over_the_top() {
        let view = view();
        let start = Eye::of(&view, None);
        let mut eye = start;
        eye.slide(Vec2::new(30.0, -20.0), 200.0, &view);
        let at = seen(&eye.view(&view), start.target);
        assert!((at.truncate() - Vec2::new(30.0 / 150.0, 20.0 / 100.0)).length() < 1e-4, "{at}");
        // Dragged to the right, what is this side of the point goes right.
        let near = start.view(&view).origin.lerp(start.target, 0.5);
        let mut eye = start;
        eye.turn(Vec2::new(20.0, 0.0), 200.0);
        assert!(seen(&eye.view(&view), near).x > 0.01 && (eye.view(&view).origin.y - start.view(&view).origin.y).abs() < 1e-4);
        // Dragged down, the scene is seen from higher, and no further than
        // from above.
        eye.turn(Vec2::new(0.0, 20.0), 200.0);
        assert!(eye.view(&view).origin.y > start.view(&view).origin.y);
        eye.turn(Vec2::new(0.0, 1e6), 200.0);
        assert_eq!(eye.tilt, -STEEPEST);
    }

    #[test]
    fn a_framed_box_is_all_in_the_picture_and_fills_much_of_it() {
        for aspect in [0.5, 1.0, 2.5] {
            let view = View { aspect, ..view() };
            let at = Bounds { low: Vec3::new(9.0, 0.0, -3.0), high: Vec3::new(11.0, 1.0, -2.0) };
            let mut eye = Eye::of(&view, None);
            eye.frame(at, &view);
            let places = at.corners().map(|c| seen(&eye.view(&view), c));
            let most = places.iter().flat_map(|p| [p.x.abs(), p.y.abs()]).fold(0.0, f32::max);
            assert!(places.iter().all(|p| p.z > 0.0) && (0.3..1.0).contains(&most), "{aspect}: {most}");
        }
        let mut eye = Eye::of(&view(), None);
        eye.approach(0.0);
        assert_eq!(eye.distance, NEAREST);
        eye.approach(f32::INFINITY);
        assert_eq!(eye.distance, FARTHEST);
    }
}
