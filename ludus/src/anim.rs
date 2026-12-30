//! Animation (docs/spec/ludus.md §9.18): cooked clips played on a rig.
//!
//! A clip is keys for the joints of one skin. An [`Animator`] beside a
//! [`Rig`] holds the clips playing on it as layers, each with a time, a
//! speed and a weight. Once a simulation step the layers move on and the
//! rig's joints are set to their blend; the draw step then sends the
//! joints that moved, as for a rig posed by hand.
//!
//! The blend of layers with weights *w* that sum to *W*, joint by joint:
//! each layer says where the joint is (its track's value at the layer's
//! time, or the joint's rest where the clip has no track); translation
//! and scale are the mean weighted by *w/W*; rotation is the same mean of
//! the quaternions, each taken on the side of the sphere the first
//! layer's is on, brought back to length one. With no weight at all the
//! joint rests. The weights of a mesh's morph targets blend likewise
//! ([`Animator::weights`]): the mean of the layers' weights by *w/W*.

use std::collections::BTreeMap;
use std::sync::Arc;

use bevy_ecs::prelude::*;
use bevy_math::{Quat, Vec3, Vec4};
use bevy_time::{Fixed, Time};
use bevy_transform::components::Transform;
use ludus_scene::clip::{Path, Track};
use ludus_scene::index::{Index, Skin};

pub use ludus_scene::clip::Clip;

use crate::Rig;

/// At most this many clips blend on one rig.
pub const MAX_LAYERS: usize = 8;

/// The most bytes all the clips of a level may have.
const MAX_CLIPS: u64 = 256 << 20;

/// The bytes of a file, if there are no more than `left`, which they are
/// taken from.
fn read_within(path: &std::path::Path, left: &mut u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let say = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut bytes = Vec::new();
    std::fs::File::open(path).map_err(say)?.take(left.saturating_add(1)).read_to_end(&mut bytes).map_err(say)?;
    let had = u64::try_from(bytes.len()).ok().and_then(|length| left.checked_sub(length));
    *left = had.ok_or_else(|| format!("{}: the level's movements are too large", path.display()))?;
    Ok(bytes)
}

/// A level's clips, by name and the skin they move.
#[derive(Resource, Default, Clone, Debug)]
pub struct Clips {
    by_name: BTreeMap<(String, u32), Arc<Clip>>,
    /// By name and the morph they weigh.
    of_morphs: BTreeMap<(String, u32), Arc<Clip>>,
}

impl Clips {
    /// Read every clip `index` names with `read`, which is given a clip's
    /// hash and returns the blob of that name. A blob that is not the
    /// bytes its name says, is no clip, or was cooked for a skin or a
    /// morph of another size is refused, and so is a name used twice for
    /// one skin or one morph.
    pub fn load(index: &Index, mut read: impl FnMut(&[u8; 32]) -> Result<Vec<u8>, String>) -> Result<Self, String> {
        let mut clip_of = |which: &str, hash: &[u8; 32], weighs: bool| {
            let bytes = read(hash).map_err(|e| format!("{which}: {e}"))?;
            if aqueduct::cas::hash(&bytes) != *hash {
                return Err(format!("{which}: its bytes are not the ones its name says"));
            }
            let clip = Clip::decode(&bytes).map_err(|e| format!("{which}: {e}"))?;
            if clip.tracks.iter().any(|track| (track.path == Path::Weight) != weighs) {
                return Err(format!("{which}: it moves {}", if weighs { "joints" } else { "a morph's weights" }));
            }
            Ok(clip)
        };
        let mut by_name = BTreeMap::new();
        for named in &index.clips {
            let which = format!("clip {}", named.name);
            let clip = clip_of(&which, &named.hash, false)?;
            let skin = index.skins.get(named.skin as usize).ok_or(format!("{which}: the index lacks its skin"))?;
            if clip.joints as usize != skin.joints.len() {
                return Err(format!("{which}: it moves {} joints and its skin has {}", clip.joints, skin.joints.len()));
            }
            if by_name.insert((named.name.clone(), named.skin), Arc::new(clip)).is_some() {
                return Err(format!("{which}: two clips of one skin have this name"));
            }
        }
        let mut of_morphs = BTreeMap::new();
        for named in &index.morphs.clips {
            let which = format!("clip {}", named.name);
            let clip = clip_of(&which, &named.hash, true)?;
            let morph = index.morphs.morphs.get(named.morph as usize).ok_or(format!("{which}: the index lacks its morph"))?;
            if clip.joints as usize != morph.names.len() {
                return Err(format!("{which}: it weighs {} targets and its morph has {}", clip.joints, morph.names.len()));
            }
            if of_morphs.insert((named.name.clone(), named.morph), Arc::new(clip)).is_some() {
                return Err(format!("{which}: two clips of one morph have this name"));
            }
        }
        Ok(Self { by_name, of_morphs })
    }

    /// The clips of a cooked level, from its directory of assets.
    pub fn of_level(index: &Index, assets: &std::path::Path) -> Result<Self, String> {
        let mut left = MAX_CLIPS;
        Self::load(index, |hash| {
            let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
            read_within(&assets.join(name), &mut left)
        })
    }

    /// The clip called `name` that weighs the targets of `morph`.
    pub fn of_morph(&self, morph: &crate::Morph, name: &str) -> Option<Arc<Clip>> {
        self.of_morphs.get(&(name.to_owned(), morph.morph_index())).cloned()
    }

    /// The clip called `name` that moves the skin `rig` is drawn under.
    pub fn get(&self, rig: &Rig, name: &str) -> Option<Arc<Clip>> {
        self.by_name.get(&(name.to_owned(), rig.skin_index())).cloned()
    }
}

/// One clip playing on a rig.
#[derive(Clone, Debug)]
pub struct Layer {
    pub clip: Arc<Clip>,
    /// Seconds into the clip.
    pub time: f32,
    /// Clip seconds a second of the game.
    pub speed: f32,
    /// Its share of the blend, from zero to one before the shares are
    /// brought to sum to one.
    pub weight: f32,
    /// At its end the clip starts again; otherwise it holds its last pose.
    pub looping: bool,
    /// What `weight` gains a second, until it reaches one or, falling,
    /// zero, where the layer is dropped.
    pub fade: f32,
}

/// The clips playing on the rig beside it.
#[derive(Component, Clone, Debug, Default)]
pub struct Animator {
    layers: Vec<Layer>,
}

impl Animator {
    /// Play `clip` alone, from its start.
    pub fn play(&mut self, clip: Arc<Clip>, looping: bool) {
        self.layers.clear();
        self.layers.push(Layer { clip, time: 0.0, speed: 1.0, weight: 1.0, looping, fade: 0.0 });
    }

    /// Start `clip` and bring it in over `seconds` while everything now
    /// playing goes out over the same time.
    pub fn cross_fade(&mut self, clip: Arc<Clip>, seconds: f32, looping: bool) {
        if !(seconds > 0.0) {
            return self.play(clip, looping);
        }
        for layer in &mut self.layers {
            layer.fade = -1.0 / seconds;
        }
        self.add(Layer { clip, time: 0.0, speed: 1.0, weight: 0.0, looping, fade: 1.0 / seconds });
    }

    /// Add a layer as given. With [`MAX_LAYERS`] playing, the one of least
    /// weight makes room. Returns where the layer stands.
    pub fn add(&mut self, layer: Layer) -> usize {
        if self.layers.len() >= MAX_LAYERS {
            let least = (0..self.layers.len()).min_by(|a, b| self.layers[*a].weight.total_cmp(&self.layers[*b].weight));
            if let Some(least) = least {
                self.layers.remove(least);
            }
        }
        self.layers.push(layer);
        self.layers.len() - 1
    }

    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }
    pub fn layers_mut(&mut self) -> &mut [Layer] {
        &mut self.layers
    }
    pub fn stop(&mut self) {
        self.layers.clear();
    }

    /// Move every layer on by `seconds`: its time, and its weight if it is
    /// fading. A layer that has faded out is dropped.
    /// A step that is no length of time moves nothing.
    pub fn advance(&mut self, seconds: f32) {
        if !seconds.is_finite() {
            return;
        }
        for layer in &mut self.layers {
            let time = layer.time + layer.speed * seconds;
            let duration = layer.clip.duration;
            // A clip made in code may last no time at all, where a cooked
            // one cannot: it is a still pose.
            layer.time = if !time.is_finite() || !(duration > 0.0) {
                0.0
            } else if layer.looping {
                time.rem_euclid(duration)
            } else {
                time.clamp(0.0, duration)
            };
            if !layer.weight.is_finite() {
                layer.weight = 0.0;
            }
            if layer.fade != 0.0 {
                layer.weight = (layer.weight + layer.fade * seconds).clamp(0.0, 1.0);
                if layer.weight >= 1.0 {
                    layer.fade = 0.0;
                }
            }
        }
        self.layers.retain(|layer| !(layer.fade < 0.0 && layer.weight <= 0.0));
    }

    /// Where the layers, as they stand, put each joint of `skin` relative
    /// to its parent.
    pub fn pose(&self, skin: &Skin) -> Vec<Transform> {
        let rest: Vec<Transform> = skin.joints.iter().map(crate::rest).collect();
        let playing: Vec<&Layer> =
            self.layers.iter().filter(|l| l.weight > 0.0 && l.clip.joints as usize == rest.len()).collect();
        let total: f32 = playing.iter().map(|l| l.weight).sum();
        if !(total > 0.0 && total.is_finite()) {
            return rest;
        }
        let mut translation = vec![Vec3::ZERO; rest.len()];
        let mut scale = vec![Vec3::ZERO; rest.len()];
        let mut rotation = vec![Vec4::ZERO; rest.len()];
        // The side of the sphere each joint's first rotation is on.
        let mut side: Vec<Option<Vec4>> = vec![None; rest.len()];
        for layer in playing {
            let share = layer.weight / total;
            let mut local = rest.clone();
            for track in &layer.clip.tracks {
                let Some(joint) = local.get_mut(usize::from(track.joint)) else { continue };
                let [x, y, z, w] = sample(track, layer.time);
                match track.path {
                    Path::Translation => joint.translation = Vec3::new(x, y, z),
                    Path::Rotation => joint.rotation = Quat::from_xyzw(x, y, z, w),
                    Path::Scale => joint.scale = Vec3::new(x, y, z),
                    Path::Weight => (),
                }
            }
            for (at, joint) in local.iter().enumerate() {
                translation[at] += joint.translation * share;
                scale[at] += joint.scale * share;
                let turn = Vec4::from(joint.rotation);
                let first = *side[at].get_or_insert(turn);
                rotation[at] += if turn.dot(first) < 0.0 { -turn } else { turn } * share;
            }
        }
        (0..rest.len())
            .map(|at| Transform {
                translation: translation[at],
                // Turns on one side of the sphere never sum to nothing; the
                // first stands in if they somehow do.
                rotation: match rotation[at].try_normalize() {
                    Some(turn) => Quat::from_vec4(turn),
                    None => side[at].map_or(rest[at].rotation, Quat::from_vec4),
                },
                scale: scale[at],
            })
            .collect()
    }
}

impl Animator {
    /// The weights the layers, as they stand, give the targets of a morph
    /// that has `rest` where nothing plays: for each target the mean of
    /// what each layer says, its track's value or, where the clip has no
    /// track, the rest.
    pub fn weights(&self, rest: &[f32]) -> Vec<f32> {
        let playing: Vec<&Layer> =
            self.layers.iter().filter(|l| l.weight > 0.0 && l.clip.joints as usize == rest.len()).collect();
        let total: f32 = playing.iter().map(|l| l.weight).sum();
        if !(total > 0.0 && total.is_finite()) {
            return rest.to_vec();
        }
        let mut out = vec![0.0; rest.len()];
        for layer in playing {
            let mut says = rest.to_vec();
            for track in layer.clip.tracks.iter().filter(|track| track.path == Path::Weight) {
                if let Some(weight) = says.get_mut(usize::from(track.joint)) {
                    *weight = sample(track, layer.time)[0];
                }
            }
            for (sum, weight) in out.iter_mut().zip(says) {
                *sum += weight * (layer.weight / total);
            }
        }
        out
    }
}

fn sample(track: &Track, time: f32) -> [f32; 4] {
    track.at(time)
}

/// Move every animator on by one simulation step and pose its rig. A rig
/// whose animator plays nothing is left as it is, for the game to pose.
pub(crate) fn animate(time: Res<Time<Fixed>>, mut rigs: Query<(&mut Animator, &mut Rig), Without<crate::Limp>>) {
    let step = time.delta_secs();
    for (mut animator, mut rig) in &mut rigs {
        if animator.layers.is_empty() {
            continue;
        }
        animator.advance(step);
        let pose = animator.pose(rig.skin());
        if rig.joints != pose {
            rig.joints = pose;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ludus_scene::clip::Mode;
    use ludus_scene::index::Joint;

    #[test]
    fn a_levels_clips_are_bounded_together() {
        let path = std::env::temp_dir().join(format!("ludus-clips-{}", std::process::id()));
        std::fs::write(&path, [7; 40]).unwrap();
        let mut left = 100;
        assert_eq!(read_within(&path, &mut left).map(|bytes| bytes.len()), Ok(40));
        assert!(read_within(&path, &mut left).is_ok() && left == 20);
        assert!(read_within(&path, &mut left).is_err());
        left = 40;
        assert!(read_within(&path, &mut left).is_ok() && left == 0);
        std::fs::remove_file(&path).unwrap();
        assert!(read_within(&path, &mut left).is_err());
    }

    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;

    /// A shoulder a metre up and an elbow 1.2 m along it.
    fn skin() -> Skin {
        let joint = |parent, translation| Joint {
            name: String::new(),
            parent,
            translation,
            rotation: [0., 0., 0., 1.],
            scale: [1.; 3],
            inverse_bind: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
        };
        Skin { joints: vec![joint(None, [0., 1., 0.]), joint(Some(0), [1.2, 0., 0.])] }
    }

    /// The elbow turns a quarter about z in a second.
    fn turn() -> Arc<Clip> {
        Arc::new(Clip {
            joints: 2,
            duration: 1.0,
            tracks: vec![Track {
                joint: 1,
                path: Path::Rotation,
                mode: Mode::Linear,
                times: vec![0.0, 1.0],
                values: vec![0., 0., 0., 1., 0., 0., HALF, HALF],
            }],
        })
    }

    /// The elbow rises 0.4 m in a second, held at a quarter turn about z
    /// that is written on the far side of the sphere.
    fn rise() -> Arc<Clip> {
        Arc::new(Clip {
            joints: 2,
            duration: 1.0,
            tracks: vec![
                Track {
                    joint: 1,
                    path: Path::Translation,
                    mode: Mode::Linear,
                    times: vec![0.0, 1.0],
                    values: vec![1.2, 0., 0., 1.2, 0.4, 0.],
                },
                Track { joint: 1, path: Path::Rotation, mode: Mode::Step, times: vec![0.0], values: vec![0., 0., -HALF, -HALF] },
            ],
        })
    }

    fn layer(clip: Arc<Clip>, time: f32, weight: f32) -> Layer {
        Layer { clip, time, speed: 1.0, weight, looping: false, fade: 0.0 }
    }

    fn close(a: Vec3, b: [f32; 3]) -> bool {
        a.distance(Vec3::from(b)) < 1e-6
    }
    /// A turn about z by `angle`, or the same turn's other name.
    fn about_z(turn: Quat, angle: f32) -> bool {
        let want = Quat::from_rotation_z(angle);
        turn.dot(want).abs() > 1.0 - 1e-6
    }

    #[test]
    fn two_clips_blend_to_values_worked_by_hand() {
        let skin = skin();
        let mut animator = Animator::default();
        // Nothing playing: the skin rests.
        let rest = animator.pose(&skin);
        assert!(close(rest[0].translation, [0., 1., 0.]) && close(rest[1].translation, [1.2, 0., 0.]));

        // One clip half way: an eighth of a turn, and what it has no track
        // for rests.
        animator.add(layer(turn(), 0.5, 1.0));
        let pose = animator.pose(&skin);
        assert!(about_z(pose[1].rotation, std::f32::consts::FRAC_PI_4), "{:?}", pose[1].rotation);
        assert!(close(pose[1].translation, [1.2, 0., 0.]) && close(pose[1].scale, [1.; 3]));
        assert!(close(pose[0].translation, [0., 1., 0.]) && about_z(pose[0].rotation, 0.0));

        // Three parts of the turn at its start to one of the rise half
        // way. The elbow stands at 3/4 (1.2, 0, 0) + 1/4 (1.2, 0.2, 0). Its
        // turn is 3/4 of no turn plus 1/4 of the quarter turn, taken on
        // the first's side of the sphere: (0, 0, h/4, 3/4 + h/4) with
        // h = sqrt(1/2), at length one, which is a turn of
        // 2 atan2(h/4, 3/4 + h/4).
        animator.stop();
        animator.add(layer(turn(), 0.0, 0.75));
        animator.add(layer(rise(), 0.5, 0.25));
        let pose = animator.pose(&skin);
        assert!(close(pose[1].translation, [1.2, 0.05, 0.]), "{}", pose[1].translation);
        let angle = 2.0 * (HALF / 4.0).atan2(0.75 + HALF / 4.0);
        // atan(0.17678 / 0.92678) = atan(0.19075) = 0.18848, twice: 0.37696.
        assert!((angle - 0.37696).abs() < 1e-4, "{angle}");
        assert!(about_z(pose[1].rotation, angle), "{:?}", pose[1].rotation);
        assert!(close(pose[0].translation, [0., 1., 0.]));
        // Had the far side's name been summed as written, the turn would
        // have gone the other way round.
        assert!(!about_z(pose[1].rotation, -2.0 * (HALF / 4.0).atan2(0.75 - HALF / 4.0)));

        // Only the shares matter: 0.3 to 0.1 is the same pose.
        let mut scaled = Animator::default();
        scaled.add(layer(turn(), 0.0, 0.3));
        scaled.add(layer(rise(), 0.5, 0.1));
        let same = scaled.pose(&skin);
        assert!(close(same[1].translation, [1.2, 0.05, 0.]) && about_z(same[1].rotation, angle));

        // No weight at all, or a clip cooked for another skin: rest.
        let mut none = Animator::default();
        none.add(layer(rise(), 0.5, 0.0));
        assert!(close(none.pose(&skin)[1].translation, [1.2, 0., 0.]));
        let mut other = Animator::default();
        other.add(layer(Arc::new(Clip { joints: 3, ..(*rise()).clone() }), 0.5, 1.0));
        assert!(close(other.pose(&skin)[1].translation, [1.2, 0., 0.]));
    }

    #[test]
    fn clips_of_weights_blend_by_their_shares_and_rest_where_they_say_nothing() {
        let clip = |joint, values: [f32; 2]| {
            let track = Track { joint, path: Path::Weight, mode: Mode::Linear, times: vec![0.0, 1.0], values: values.to_vec() };
            Arc::new(Clip { joints: 3, duration: 1.0, tracks: vec![track] })
        };
        let rest = [0.0, 0.5, -1.0];
        let mut animator = Animator::default();
        assert_eq!(animator.weights(&rest), rest);
        // Half way to one on the first target; the others rest.
        animator.add(layer(clip(0, [0.0, 1.0]), 0.5, 1.0));
        assert_eq!(animator.weights(&rest), [0.5, 0.5, -1.0]);
        // Three to one with a clip that has the second at one: the first
        // is 3/4 of a half and 1/4 of its rest, the second 3/4 of its rest
        // and 1/4 of one.
        animator.layers_mut()[0].weight = 0.75;
        animator.add(layer(clip(1, [1.0, 1.0]), 0.0, 0.25));
        assert_eq!(animator.weights(&rest), [0.375, 0.625, -1.0]);
        // Of no weight, or for another number of targets: as it rests.
        animator.layers_mut().iter_mut().for_each(|layer| layer.weight = 0.0);
        assert_eq!(animator.weights(&rest), rest);
        animator.layers_mut()[0].weight = 1.0;
        assert_eq!(animator.weights(&rest[..2]), rest[..2]);
        // A clip of weights moves no joint.
        animator.play(Arc::new(Clip { joints: 2, ..(*clip(1, [1.0, 1.0])).clone() }), false);
        assert!(close(animator.pose(&skin())[1].translation, [1.2, 0., 0.]));
    }

    #[test]
    fn clips_move_on_loop_or_hold_and_cross_fade_by_the_clock() {
        let mut animator = Animator::default();
        animator.play(turn(), true);
        animator.advance(1.25);
        assert_eq!(animator.layers()[0].time, 0.25);
        animator.play(turn(), false);
        animator.advance(1.25);
        assert_eq!(animator.layers()[0].time, 1.0);
        // Backwards, a looping clip comes round from its end.
        animator.play(turn(), true);
        animator.layers_mut()[0].speed = -1.0;
        animator.advance(0.25);
        assert_eq!(animator.layers()[0].time, 0.75);

        // A fade of half a second: a quarter of a second in, the two are
        // even; at its end the old clip is gone and the new one whole.
        animator.play(turn(), false);
        animator.cross_fade(rise(), 0.5, false);
        animator.advance(0.25);
        let weights: Vec<f32> = animator.layers().iter().map(|l| l.weight).collect();
        assert_eq!(weights, [0.5, 0.5]);
        let pose = animator.pose(&skin());
        // The turn a quarter second in, evenly with the rise a quarter in.
        assert!(close(pose[1].translation, [1.2, 0.05, 0.]), "{}", pose[1].translation);
        animator.advance(0.25);
        assert_eq!(animator.layers().len(), 1);
        assert_eq!((animator.layers()[0].weight, animator.layers()[0].fade, animator.layers()[0].time), (1.0, 0.0, 0.5));
        // A fade of no length is a cut.
        animator.cross_fade(turn(), 0.0, false);
        assert_eq!((animator.layers().len(), animator.layers()[0].weight), (1, 1.0));

        // A clip made in code that lasts no time is a still pose, looping
        // or not, and a step that is no length of time moves nothing: no
        // layer's time or weight becomes a number that is none.
        let still = Arc::new(Clip { duration: 0.0, ..(*rise()).clone() });
        for looping in [true, false] {
            animator.play(still.clone(), looping);
            animator.advance(0.25);
            assert_eq!(animator.layers()[0].time, 0.0);
            assert!(close(animator.pose(&skin())[1].translation, [1.2, 0., 0.]));
        }
        animator.play(turn(), true);
        animator.cross_fade(rise(), 0.5, false);
        animator.advance(0.125);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            animator.advance(bad);
        }
        let state: Vec<(f32, f32)> = animator.layers().iter().map(|l| (l.time, l.weight)).collect();
        assert_eq!(state, [(0.125, 0.75), (0.125, 0.25)]);
        animator.layers_mut()[0].speed = f32::INFINITY;
        animator.layers_mut()[1].weight = f32::NAN;
        animator.advance(0.125);
        assert_eq!(animator.layers()[0].time, 0.0);
        assert!(animator.layers().iter().all(|l| l.time.is_finite() && l.weight.is_finite()));

        // A ninth layer takes the place of the one of least weight.
        let mut many = Animator::default();
        for at in 0..MAX_LAYERS {
            many.add(layer(turn(), 0.0, if at == 3 { 0.01 } else { 0.5 }));
        }
        many.add(layer(rise(), 0.0, 0.2));
        assert_eq!(many.layers().len(), MAX_LAYERS);
        assert!(many.layers().iter().all(|l| l.weight != 0.01));
    }
}
