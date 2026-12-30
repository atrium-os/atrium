//! The lamplighter: how they stand, what they fall apart into, and which
//! of their three movements is to be seen.

use std::sync::Arc;

use ludus::anim::{Clip, Layer};
use ludus::{Bend, Part};
use ludus::prelude::*;

/// Metres over the ground in one round of the clip `walk`.
const STRIDE: f32 = 1.7;
/// Shares of the movements change by e in one over this many seconds.
const BLEND: f32 = 14.0;

/// The movements' places in the figure's `Animator`.
const IDLE: usize = 0;
const WALK: usize = 1;
const LEAP: usize = 2;

/// How the figure stands on what is uneven, and what it falls into. It
/// faces +z: about x a knee bends back and an elbow forward.
pub fn body(rig: &Rig) -> Option<(Stance, Ragdoll)> {
    let stance = Stance::new(rig, "hips", &[["hip.l", "knee.l", "ankle.l"], ["hip.r", "knee.r", "ankle.r"]], 0.08, Vec3::Z)?;
    let knee = Bend::Hinge { axis: Vec3::X, from: 0.0, to: 2.2 };
    let elbow = Bend::Hinge { axis: Vec3::X, from: -2.2, to: 0.0 };
    let tip = |joint: &str, to, radius, bend| Some(Part { joint: rig.joint(joint)?, to, radius, bend });
    let mut parts = vec![
        Part::bone(rig, "hips", "chest", 0.15, Bend::Ball(0.4))?,
        Part::bone(rig, "chest", "head", 0.14, Bend::Ball(0.4))?,
        tip("head", Vec3::Y * 0.2, 0.12, Bend::Ball(0.6))?,
    ];
    for side in ["l", "r"] {
        let [arm, fore, hand, hip, shin, foot] =
            ["arm", "elbow", "hand", "hip", "knee", "ankle"].map(|joint| format!("{joint}.{side}"));
        parts.extend([
            Part::bone(rig, &arm, &fore, 0.055, Bend::Ball(1.3))?,
            Part::bone(rig, &fore, &hand, 0.05, elbow)?,
            Part::bone(rig, &hip, &shin, 0.07, Bend::Ball(1.0))?,
            Part::bone(rig, &shin, &foot, 0.06, knee)?,
            tip(&foot, Vec3::Z * 0.12, 0.045, Bend::Ball(0.5))?,
        ]);
    }
    Some((stance, Ragdoll { parts, density: 1000.0, damping: 0.4 }))
}

/// All three movements playing, the figure standing.
pub fn moves(clips: &Clips, rig: &Rig) -> Result<Animator, String> {
    let clip = |name: &str| clips.get(rig, name).ok_or(format!("the lamplighter has no movement {name}"));
    let layer = |clip: Arc<Clip>, weight, looping| Layer { clip, time: 0.0, speed: 1.0, weight, looping, fade: 0.0 };
    let mut moves = Animator::default();
    for (name, weight, looping) in [("idle", 1.0, true), ("walk", 0.0, true), ("leap", 0.0, false)] {
        moves.add(layer(clip(name)?, weight, looping));
    }
    Ok(moves)
}

/// Show what the walker does: a share of each movement that follows its
/// speed, and strides as long as the way it goes. True where a foot comes
/// down in this step.
pub fn show(walker: &Walker, moves: &mut Animator, seconds: f32) -> bool {
    let along = walker.velocity().with_y(0.0).length();
    let going = if walker.grounded() { (along / 1.5).min(1.0) } else { 0.0 };
    let shares = [if walker.grounded() { 1.0 - going } else { 0.0 }, going, if walker.grounded() { 0.0 } else { 1.0 }];
    let near = 1.0 - (-BLEND * seconds).exp();
    let [idle, walk, leap] = moves.layers_mut() else { return false };
    debug_assert!(IDLE < WALK && WALK < LEAP);
    if !walker.grounded() && leap.weight < 0.05 {
        leap.time = 0.0;
    }
    for (layer, share) in [&mut *idle, &mut *walk, leap].into_iter().zip(shares) {
        layer.weight += (share - layer.weight) * near;
    }
    walk.speed = along / STRIDE * walk.clip.duration;
    // A foot is down at a quarter and at three quarters of the round.
    let quarter = |time: f32| ((time / walk.clip.duration - 0.25) * 2.0).floor();
    going > 0.5 && quarter(walk.time) != quarter(walk.time + walk.speed * seconds)
}
