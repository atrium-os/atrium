//! Inverse kinematics (docs/spec/ludus.md §9.45): a limb of two bones bent
//! so that its end is where it should be, and feet put on the ground.
//!
//! Both only set a rig's joints, after whatever posed them; a frame then
//! sends the joints that moved, as for any pose.

use bevy_ecs::prelude::*;
use bevy_math::{Mat4, Quat, Vec3};
use bevy_time::{Fixed, Time};
use bevy_transform::components::Transform;
use ludus_scene::index::Skin;

use crate::limp::Limp;
use crate::physics::{Body, Physics};
use crate::{rest, Rig, Walker};

/// Where the pose `joints` gives a skin puts joint `at`, in the rig's
/// space. A joint the pose leaves out rests.
pub(crate) fn place_of(skin: &Skin, joints: &[Transform], at: usize) -> Option<Mat4> {
    let mut place = Mat4::IDENTITY;
    let mut next = Some(at);
    // A joint's parent comes before it, so this ends.
    while let Some(at) = next {
        let joint = skin.joints.get(at)?;
        place = joints.get(at).copied().unwrap_or_else(|| rest(joint)).to_matrix() * place;
        next = joint.parent.map(|parent| parent as usize).filter(|parent| *parent < at);
    }
    Some(place)
}

fn above(skin: &Skin, upper: usize, lower: usize) -> bool {
    let mut next = Some(lower);
    while let Some(at) = next {
        next = skin.joints.get(at).and_then(|j| j.parent).map(|p| p as usize).filter(|p| *p < at);
        if next == Some(upper) {
            return true;
        }
    }
    false
}

pub(crate) fn turn_of(place: &Mat4) -> Quat {
    place.to_scale_rotation_translation().1
}

/// Turn joint `at` by `turn`, given in the rig's space, about itself.
fn turn_by(skin: &Skin, joints: &mut [Transform], at: usize, turn: Quat) -> Option<()> {
    let parent = skin.joints.get(at)?.parent.map(|parent| parent as usize);
    let held = match parent {
        Some(parent) => turn_of(&place_of(skin, joints, parent)?),
        None => Quat::IDENTITY,
    };
    let joint = joints.get_mut(at)?;
    joint.rotation = (held.inverse() * turn * held * joint.rotation).normalize();
    Some(())
}

/// Where the middle joint and the end of a limb go: bones of `upper` and
/// `lower` metres from `root`, the end as near `target` as they reach, and
/// the middle on the side `pole` points to.
///
/// The middle is `along` metres on the way to the end and `out` metres to
/// the pole's side, with `along` = (u² + d² − l²) / 2d and `out` =
/// √(u² − along²), for `d` the way to the end. `None` where there is no
/// direction to bend in or no bone.
pub fn two_bones(root: Vec3, upper: f32, lower: f32, target: Vec3, pole: Vec3) -> Option<(Vec3, Vec3)> {
    if !(upper > 1e-6 && lower > 1e-6 && (upper + lower).is_finite() && target.is_finite() && root.is_finite()) {
        return None;
    }
    let way = target - root;
    // At the root itself every direction is as good: straight down.
    let forward = way.try_normalize().unwrap_or(Vec3::NEG_Y);
    let distance = way.length().clamp((upper - lower).abs().max(1e-4), upper + lower);
    let side = (pole - forward * pole.dot(forward)).try_normalize()?;
    let along = (upper * upper + distance * distance - lower * lower) / (2.0 * distance);
    let out = (upper * upper - along * along).max(0.0).sqrt();
    Some((root + forward * along + side * out, root + forward * distance))
}

/// Bend the limb of `joints` (its root, its middle and its end, each
/// somewhere under the one before) so that its end goes to `target`, or as
/// near as it reaches, in the rig's space, and its middle points to `pole`.
/// The end keeps the turn it had in the rig's space, or takes `turn`.
/// `false` leaves the pose alone: these joints are no limb, or a number is
/// none.
pub fn reach(
    skin: &Skin,
    joints: &mut [Transform],
    [root, middle, end]: [usize; 3],
    target: Vec3,
    pole: Vec3,
    turn: Option<Quat>,
) -> bool {
    if joints.len() != skin.joints.len() || !above(skin, root, middle) || !above(skin, middle, end) {
        return false;
    }
    let before = joints.to_vec();
    let bent = (|| {
        let at = |joints: &[Transform], joint| Some(place_of(skin, joints, joint)?.w_axis.truncate());
        let (from, knee, foot) = (at(joints, root)?, at(joints, middle)?, at(joints, end)?);
        let turn = turn.unwrap_or(turn_of(&place_of(skin, joints, end)?));
        // A pole along the limb says nothing: the way it is bent now does,
        // and for a straight one any way across it.
        let across = |pole: Vec3| {
            let forward = (target - from).try_normalize().unwrap_or(Vec3::NEG_Y);
            (pole - forward * pole.dot(forward)).length() > 1e-4 * pole.length()
        };
        let pole = [pole, knee - from, Vec3::Z, Vec3::X].into_iter().find(|pole| across(*pole))?;
        let (upper, lower) = (knee.distance(from), foot.distance(knee));
        let (goes, ends) = two_bones(from, upper, lower, target, pole)?;
        turn_by(skin, joints, root, Quat::from_rotation_arc((knee - from).try_normalize()?, (goes - from).try_normalize()?))?;
        let (knee, foot) = (at(joints, middle)?, at(joints, end)?);
        turn_by(skin, joints, middle, Quat::from_rotation_arc((foot - knee).try_normalize()?, (ends - knee).try_normalize()?))?;
        let now = turn_of(&place_of(skin, joints, end)?);
        turn_by(skin, joints, end, turn * now.inverse())?;
        joints.iter().all(|joint| joint.is_finite()).then_some(())
    })();
    if bent.is_none() {
        joints.copy_from_slice(&before);
    }
    bent.is_some()
}

impl Rig {
    /// Where joint `at` is in the rig's space, which the entity's
    /// `Transform` places in the world.
    pub fn place(&self, at: usize) -> Option<Mat4> {
        place_of(self.skin(), &self.joints, at)
    }
    /// [`reach`] on this rig, its `target` and `pole` in the rig's space.
    pub fn reach(&mut self, limb: [usize; 3], target: Vec3, pole: Vec3, turn: Option<Quat>) -> bool {
        let mut joints = std::mem::take(&mut self.joints);
        let bent = reach(self.skin(), &mut joints, limb, target, pole, turn);
        self.joints = joints;
        bent
    }
}

/// Puts a rig's feet on the ground, whatever poses it. Once a step, after
/// the clips and the bodies, a ray goes down past each ankle. Each foot goes
/// as high over the ground found as the pose has it over the level ground
/// it was made for, and leans with it. The hips sink, or rise, until the
/// leg with the farthest to go is as long as the pose has it, and the
/// others bend.
#[derive(Component, Clone, Debug)]
pub struct Stance {
    /// Hip, knee and ankle of each leg.
    pub legs: Vec<[usize; 3]>,
    /// The joint that carries the legs and the body.
    pub hips: usize,
    /// Where the knees point, in the rig's space.
    pub knees: Vec3,
    /// The ankles' height over the soles, and the level ground the poses
    /// were made for, both in the rig's space.
    pub sole: f32,
    pub ground: f32,
    /// How far above and below that ground a foot looks for its own.
    pub step: f32,
    /// How quickly a foot takes to new ground: the share of the way left
    /// falls by e in one over this many seconds. Infinite: at once.
    pub quick: f32,
    /// The feet's ground now: how much higher it is, and its normal; and
    /// how far the hips have sunk with it.
    held: Vec<(f32, Vec3)>,
    sunk: f32,
    /// The pose this was last given, and the pose it made of it. While
    /// nobody poses the rig anew the same pose is stood again, not the
    /// stood one a second time.
    given: Vec<Transform>,
    made: Vec<Transform>,
}

impl Stance {
    /// A stance for a rig whose skin, at rest, stands with its soles
    /// `sole` under its ankles on level ground. Joints go by their names:
    /// `None` if the skin has no one joint of a name, or a leg is no limb.
    /// `knees` is the way they point as the first joint has it, however the
    /// level turns the figure.
    pub fn new(rig: &Rig, hips: &str, legs: &[[&str; 3]], sole: f32, knees: Vec3) -> Option<Self> {
        let skin = rig.skin();
        let legs = legs
            .iter()
            .map(|[hip, knee, ankle]| Some([rig.joint(hip)?, rig.joint(knee)?, rig.joint(ankle)?]))
            .collect::<Option<Vec<_>>>()?;
        if legs.is_empty() || legs.iter().any(|[hip, knee, ankle]| !above(skin, *hip, *knee) || !above(skin, *knee, *ankle)) {
            return None;
        }
        let knees = place_of(skin, &[], 0)?.transform_vector3(knees).try_normalize()?;
        let ankles = legs.iter().map(|leg| Some(place_of(skin, &[], leg[2])?.w_axis.y)).collect::<Option<Vec<_>>>()?;
        Some(Self {
            hips: rig.joint(hips)?,
            legs,
            knees,
            sole,
            ground: ankles.into_iter().fold(f32::INFINITY, f32::min) - sole,
            step: 0.5,
            quick: 15.0,
            held: Vec::new(),
            sunk: 0.0,
            given: Vec::new(),
            made: Vec::new(),
        })
    }

    /// How far the hips stand above where the pose has them, in metres of
    /// the world: below nought where they have sunk.
    pub fn sunk(&self) -> f32 {
        self.sunk
    }

    /// `pose` stood on the ground `below` finds: given a point and how far
    /// to look down from it, the distance to the ground and its normal.
    fn stand(
        &mut self,
        skin: &Skin,
        pose: &[Transform],
        at: &Mat4,
        share: f32,
        below: impl Fn(Vec3, f32) -> Option<(f32, Vec3)>,
    ) -> Option<Vec<Transform>> {
        let mut joints = pose.to_vec();
        let into = at.inverse();
        if !into.is_finite() || !(self.step > 0.0 && self.step.is_finite()) {
            return None;
        }
        let scale = at.y_axis.truncate().length();
        // Where each ankle goes, and the turn the pose gives its foot.
        let mut feet = Vec::with_capacity(self.legs.len());
        let mut sunk: Option<f32> = None;
        self.held.resize(self.legs.len(), (0.0, Vec3::ZERO));
        for (leg, held) in self.legs.iter().zip(&mut self.held) {
            let place = place_of(skin, &joints, leg[2])?;
            let ankle = place.w_axis.truncate();
            let level = at.transform_point3(Vec3::new(ankle.x, self.ground, ankle.z));
            let found = below(level + Vec3::Y * self.step, 2.0 * self.step);
            let (higher, normal) = found.map_or((0.0, Vec3::Y), |(distance, normal)| (self.step - distance, normal));
            // The first ground is taken as it is, as is any at a share of one.
            let share = if held.1 == Vec3::ZERO { 1.0 } else { share };
            held.0 += (higher - held.0) * share;
            held.1 = held.1.lerp(normal, share).try_normalize().unwrap_or(normal);
            let (hip, ankle) = (at.transform_point3(place_of(skin, &joints, leg[0])?.w_axis.truncate()), at.transform_point3(ankle));
            let sole = self.sole * scale;
            let target = level + Vec3::Y * (held.0 + ankle.y - level.y - sole) + held.1 * sole;
            // Where the hip is as far from the target as from the ankle.
            let aside = (hip - target).with_y(0.0).length_squared();
            let over = (hip.distance_squared(ankle) - aside).max(0.0).sqrt();
            let sinks = target.y + over - hip.y;
            sunk = Some(sunk.map_or(sinks, |sunk| sunk.min(sinks)));
            feet.push((target, turn_of(&place)));
        }
        self.sunk = sunk?;
        // The hips move by it in the world; their joint, in its parent's.
        let held = match skin.joints.get(self.hips)?.parent {
            Some(parent) => place_of(skin, &joints, parent as usize)?,
            None => Mat4::IDENTITY,
        };
        let moved = (*at * held).inverse().transform_vector3(Vec3::Y * self.sunk);
        joints.get_mut(self.hips)?.translation += moved;
        for ((leg, (target, turn)), (_, normal)) in self.legs.iter().zip(feet).zip(&self.held) {
            let lean = Quat::from_rotation_arc(
                into.transform_vector3(Vec3::Y).try_normalize()?,
                into.transform_vector3(*normal).try_normalize()?,
            );
            reach(skin, &mut joints, *leg, into.transform_point3(target), self.knees, Some(lean * turn));
        }
        joints.iter().all(|joint| joint.is_finite()).then_some(joints)
    }
}

/// Stand every rig that has a stance and is not limp.
pub(crate) fn stand(
    time: Res<Time<Fixed>>,
    physics: Res<Physics>,
    mut rigs: Query<(&mut Stance, &mut Rig, &Transform, Option<&Body>, Option<&Walker>), Without<Limp>>,
) {
    for (mut stance, mut rig, at, body, walker) in &mut rigs {
        let stance = &mut *stance;
        // In the air the feet hang as they are posed, and find the ground
        // anew when they are back.
        if walker.is_some_and(|walker| !walker.grounded()) {
            stance.held.clear();
            continue;
        }
        let body = walker.map(Walker::body).or(body.copied());
        if rig.joints != stance.made {
            stance.given.clone_from(&rig.joints);
        }
        let share = if stance.quick.is_finite() { 1.0 - (-stance.quick.max(0.0) * time.delta_secs()).exp() } else { 1.0 };
        let given = stance.given.clone();
        // The figure's own body is no ground to stand on.
        let below = |from, far| physics.ray(from, Vec3::NEG_Y, far, body);
        if let Some(made) = stance.stand(rig.skin(), &given, &at.to_matrix(), share, below) {
            stance.made.clone_from(&made);
            if rig.joints != made {
                rig.joints = made;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ludus_scene::index::Joint;

    fn joint(name: &str, parent: Option<u32>, translation: [f32; 3]) -> Joint {
        Joint {
            name: name.into(),
            parent,
            translation,
            rotation: [0., 0., 0., 1.],
            scale: [1.; 3],
            inverse_bind: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
        }
    }
    fn resting(skin: &Skin) -> Vec<Transform> {
        skin.joints.iter().map(rest).collect()
    }
    fn at(skin: &Skin, joints: &[Transform], joint: usize) -> Vec3 {
        place_of(skin, joints, joint).unwrap().w_axis.truncate()
    }
    #[track_caller]
    fn near(a: Vec3, b: [f32; 3]) {
        assert!(a.distance(Vec3::from(b)) < 1e-4, "{a} is not {b:?}");
    }

    #[test]
    fn two_bones_go_where_a_drawing_puts_them() {
        // Three, four and five: the knee is 9/5 along and 12/5 out.
        let (knee, foot) = two_bones(Vec3::ZERO, 3.0, 4.0, Vec3::new(0., -5., 0.), Vec3::Z).unwrap();
        near(knee, [0., -1.8, 2.4]);
        near(foot, [0., -5., 0.]);
        // Too far: straight, as near as it reaches. Too near: folded.
        let (knee, foot) = two_bones(Vec3::ZERO, 3.0, 4.0, Vec3::new(0., -9., 0.), Vec3::Z).unwrap();
        near(knee, [0., -3., 0.]);
        near(foot, [0., -7., 0.]);
        let (knee, foot) = two_bones(Vec3::ZERO, 3.0, 4.0, Vec3::new(0., -0.5, 0.), Vec3::Z).unwrap();
        near(knee, [0., 3., 0.]);
        near(foot, [0., -1., 0.]);
        // A pole not square to the way counts by its part that is.
        let (knee, _) = two_bones(Vec3::ZERO, 3.0, 4.0, Vec3::new(0., -5., 0.), Vec3::new(0., 7., 2.)).unwrap();
        near(knee, [0., -1.8, 2.4]);
        assert!(two_bones(Vec3::ZERO, 3.0, 4.0, Vec3::NEG_Y, Vec3::Y).is_none());
        assert!(two_bones(Vec3::ZERO, 0.0, 4.0, Vec3::NEG_Y, Vec3::Z).is_none());
        assert!(two_bones(Vec3::ZERO, 3.0, 4.0, Vec3::splat(f32::NAN), Vec3::Z).is_none());
    }

    /// Hips a metre up with a leg of half a metre and half a metre under
    /// a turned joint, a joint of no limb between knee and ankle, and a
    /// toe.
    fn leg() -> Skin {
        let mut hips = joint("hips", None, [0., 1., 0.]);
        hips.rotation = Quat::from_rotation_y(0.7).into();
        Skin {
            joints: vec![
                hips,
                joint("hip", Some(0), [0., 0., 0.]),
                joint("knee", Some(1), [0., -0.5, 0.]),
                joint("shin", Some(2), [0., -0.2, 0.]),
                joint("ankle", Some(3), [0., -0.3, 0.]),
                joint("toe", Some(4), [0., 0., 0.2]),
            ],
        }
    }

    #[test]
    fn a_limb_reaches_its_target_and_its_end_keeps_its_turn() {
        let skin = leg();
        let mut joints = resting(&skin);
        let toe = at(&skin, &joints, 5) - at(&skin, &joints, 4);
        // Half the root of two away: the two bones stand square, the knee
        // half way and as far out to +z, though the hips face elsewhere.
        let root = std::f32::consts::FRAC_1_SQRT_2;
        assert!(reach(&skin, &mut joints, [1, 2, 4], Vec3::new(0., 1. - root, 0.), Vec3::Z, None));
        near(at(&skin, &joints, 2), [0., 1. - root / 2., root / 2.]);
        near(at(&skin, &joints, 4), [0., 1. - root, 0.]);
        near(at(&skin, &joints, 5) - at(&skin, &joints, 4), toe.into());
        // The joint between them stays on the bone, two fifths down it.
        near(at(&skin, &joints, 3), [0., 1. - root * 0.7, root / 2. * 0.6]);
        // Again from there to the side, the knee to -x, the foot turned.
        let quarter = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
        assert!(reach(&skin, &mut joints, [1, 2, 4], Vec3::new(0., 1., 0.6), Vec3::NEG_X, Some(quarter)));
        // 0.5, 0.5 and 0.6: 0.3 along and 0.4 out.
        near(at(&skin, &joints, 2), [-0.4, 1., 0.3]);
        near(at(&skin, &joints, 4), [0., 1., 0.6]);
        near(at(&skin, &joints, 5), [0.2, 1., 0.6]);
        // A pole that points down the limb: the knee stays on its side.
        assert!(reach(&skin, &mut joints, [1, 2, 4], Vec3::new(0., 1., 0.8), Vec3::Z, None));
        near(at(&skin, &joints, 2), [-0.3, 1., 0.4]);

        // What is no limb, and a target that is no place, change nothing.
        let was = joints.clone();
        for limb in [[2, 1, 4], [1, 2, 9], [4, 2, 1], [1, 1, 4]] {
            assert!(!reach(&skin, &mut joints, limb, Vec3::ZERO, Vec3::Z, None), "{limb:?}");
        }
        assert!(!reach(&skin, &mut joints, [1, 2, 4], Vec3::splat(f32::NAN), Vec3::Z, None));
        assert!(!reach(&skin, &mut joints[..3], [1, 2, 4], Vec3::ZERO, Vec3::Z, None));
        assert_eq!(joints, was);
    }

    /// Two legs of 0.45 m and 0.45 m, 0.4 m apart, ankles 0.1 m up.
    fn walker() -> Skin {
        Skin {
            joints: vec![
                joint("hips", None, [0., 1., 0.]),
                joint("hip.l", Some(0), [-0.2, 0., 0.]),
                joint("knee.l", Some(1), [0., -0.45, 0.]),
                joint("ankle.l", Some(2), [0., -0.45, 0.]),
                joint("hip.r", Some(0), [0.2, 0., 0.]),
                joint("knee.r", Some(4), [0., -0.45, 0.]),
                joint("ankle.r", Some(5), [0., -0.45, 0.]),
            ],
        }
    }
    fn stance() -> Stance {
        Stance {
            legs: vec![[1, 2, 3], [4, 5, 6]],
            hips: 0,
            knees: Vec3::Z,
            sole: 0.1,
            ground: 0.0,
            step: 0.5,
            quick: f32::INFINITY,
            held: Vec::new(),
            sunk: 0.0,
            given: Vec::new(),
            made: Vec::new(),
        }
    }

    #[test]
    fn feet_stand_on_a_slope_as_the_pose_stands_on_level_ground() {
        let (skin, pose) = (walker(), resting(&walker()));
        // The figure stands at (5, 2, -1), turned a quarter: its left is
        // the world's +z. The ground climbs 3 in 4 along +z, through its
        // origin.
        let place = Transform::from_xyz(5., 2., -1.).with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2));
        let place = place.to_matrix();
        let normal = Vec3::new(0., 0.8, -0.6);
        let ground = |z: f32| 2.0 + 0.75 * (z + 1.0);
        let slope = |from: Vec3, far: f32| Some((from.y - ground(from.z), normal)).filter(|(d, _)| (0.0..=far).contains(d));
        let mut stance = stance();
        let made = stance.stand(&skin, &pose, &place, 1.0, slope).unwrap();
        let world = |joints: &[Transform], joint| place.transform_point3(at(&skin, joints, joint));
        // The feet are 0.2 m either side: the ground there is 0.15 m up on
        // the left and as much down on the right. Each ankle is 0.1 m from
        // its ground, along the slope's normal. The right leg, straight as
        // posed, stays straight: its hip is over the ankle by the side of a
        // triangle whose long side is 0.9 and whose short one is 0.06.
        let hips = 1.85 + 0.08 + (0.9f32 * 0.9 - 0.06 * 0.06).sqrt();
        assert!((stance.sunk() - (hips - 3.0)).abs() < 1e-5, "{}", stance.sunk());
        near(world(&made, 0), [5., hips, -1.]);
        near(world(&made, 3), [5., 2.15 + 0.08, -0.8 - 0.06]);
        near(world(&made, 6), [5., 1.85 + 0.08, -1.2 - 0.06]);
        // Bones keep their lengths.
        for leg in [[1, 2, 3], [4, 5, 6]] {
            let [hip, knee, ankle] = leg.map(|joint| world(&made, joint));
            assert!((hip.distance(knee) - 0.45).abs() < 1e-5 && (knee.distance(ankle) - 0.45).abs() < 1e-5);
        }
        // The left one is too long by about 0.3 m and bends the way the
        // figure faces, the world's +x.
        assert!(world(&made, 2).x > 5.1, "{}", world(&made, 2));
        // The soles lie on the slope.
        let up = |joint| place.transform_vector3(place_of(&skin, &made, joint).unwrap().transform_vector3(Vec3::Y));
        near(up(3), normal.into());
        near(up(6), normal.into());

        // A foot the pose lifts is lifted as much over the slope.
        let mut stepping = pose.clone();
        assert!(reach(&skin, &mut stepping, [1, 2, 3], Vec3::new(-0.2, 0.3, 0.0), Vec3::Z, None));
        let made = stance.stand(&skin, &stepping, &place, 1.0, slope).unwrap();
        near(world(&made, 3), [5., 2.15 + 0.08 + 0.2, -0.8 - 0.06]);

        // On level ground, and over none, the pose is as it was.
        let level = |from: Vec3, _| Some((from.y - 2.0, Vec3::Y));
        for (what, made) in [
            ("level", self::stance().stand(&skin, &pose, &place, 1.0, level).unwrap()),
            ("nothing", self::stance().stand(&skin, &pose, &place, 1.0, |_, _| None).unwrap()),
        ] {
            for joint in 0..7 {
                assert!(world(&made, joint).distance(world(&pose, joint)) < 1e-3, "{what}: {joint}");
            }
        }
        // New ground is taken to by shares: half of the way, then half of
        // what is left.
        let mut slow = self::stance();
        slow.stand(&skin, &pose, &place, 0.5, level).unwrap();
        slow.given = pose.clone();
        let sunk = |from: Vec3, _| Some((from.y - 1.8, Vec3::Y));
        for want in [-0.1, -0.15] {
            slow.stand(&skin, &pose, &place, 0.5, sunk).unwrap();
            assert!((slow.sunk() - want).abs() < 1e-5, "{}", slow.sunk());
        }
    }
}
