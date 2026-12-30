//! A cooked animation clip: what `ludus-cook` writes for a glTF animation
//! of one skin or of one mesh's morph targets, and what a game reads to
//! play it. It holds keys for joints or for weights and nothing of a mesh;
//! the worker never sees one.
//!
//! Like the scene index it comes from the title's signed bundle and is
//! read as if it did not: every count is bounded by the bytes that are
//! left before anything is allocated, every number is checked, and a file
//! with bytes left over is refused.
//!
//! Format 1, little-endian:
//!
//! ```text
//! "LUDUSCLP"  u32 format
//! u32 joints of the skin it moves, or targets of the morph (1 to 256)
//! f32 duration in seconds (above 0, at most 3600)
//! u32 tracks
//! tracks × { u16 joint or target,
//!            u8 path (0 translation, 1 rotation, 2 scale, 3 weight),
//!            u8 mode (0 step, 1 linear), u32 keys (1 to 65,536),
//!            keys × f32 time, keys × value }
//! ```
//!
//! A value is three floats, four for a rotation (a unit quaternion,
//! x y z w) or one for a weight. A clip with a weight has nothing else. A track's times rise strictly from 0 or later to the duration
//! or earlier. A joint has at most one track for each path, and tracks
//! stand in order of joint, then path.

pub const MAGIC: &[u8; 8] = b"LUDUSCLP";
pub const FORMAT: u32 = 1;
pub const MAX_CLIP_BYTES: usize = 16 << 20;
pub const MAX_KEYS: u32 = 65_536;
pub const MAX_SECONDS: f32 = 3600.0;
use crate::index::MAX_JOINTS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Path {
    Translation,
    Rotation,
    Scale,
    /// The weight of a morph target.
    Weight,
}

impl Path {
    /// Numbers a key.
    fn width(self) -> usize {
        match self {
            Path::Rotation => 4,
            Path::Weight => 1,
            Path::Translation | Path::Scale => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A key's value holds until the next key.
    Step,
    /// Between two keys the value goes straight from one to the other; a
    /// rotation by the shorter way, brought back to length one.
    Linear,
}

/// The keys of one joint's translation, rotation or scale, or of one
/// target's weight.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// The joint, or the target of a weight.
    pub joint: u16,
    pub path: Path,
    pub mode: Mode,
    pub times: Vec<f32>,
    /// [`Track::width`] numbers a key, key after key.
    pub values: Vec<f32>,
}

impl Track {
    /// Numbers a key.
    pub fn width(&self) -> usize {
        self.path.width()
    }

    /// The track's value at `time`: the first key's before it, the last
    /// key's after it. Padded with zeros where the path has fewer numbers
    /// than four.
    pub fn at(&self, time: f32) -> [f32; 4] {
        let width = self.width();
        let key = |i: usize| -> [f32; 4] {
            let mut out = [0.0; 4];
            if let Some(value) = self.values.get(i * width..(i + 1) * width) {
                out[..width].copy_from_slice(value);
            }
            out
        };
        // The first key later than `time`.
        let next = self.times.partition_point(|t| *t <= time);
        if next == 0 {
            return key(0);
        }
        if next >= self.times.len() || self.mode == Mode::Step {
            return key(next - 1);
        }
        let (t0, t1) = (self.times[next - 1], self.times[next]);
        let share = ((time - t0) / (t1 - t0)).clamp(0.0, 1.0);
        let (a, mut b) = (key(next - 1), key(next));
        if self.path == Path::Rotation && a.iter().zip(&b).map(|(x, y)| x * y).sum::<f32>() < 0.0 {
            b = b.map(|x| -x);
        }
        let mut out: [f32; 4] = std::array::from_fn(|i| a[i] + (b[i] - a[i]) * share);
        if self.path == Path::Rotation {
            let length = out.iter().map(|x| x * x).sum::<f32>().sqrt();
            // Two unit quaternions on one side of the sphere never meet at
            // zero; the first key stands in if they somehow do.
            out = if length > 1e-6 { out.map(|x| x / length) } else { a };
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    /// How many joints the skin it was cooked for has.
    pub joints: u32,
    pub duration: f32,
    pub tracks: Vec<Track>,
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let (head, tail) = self.0.split_at_checked(n).ok_or("clip is cut short")?;
        self.0 = tail;
        Ok(head)
    }
    fn u32(&mut self) -> Result<u32, &'static str> {
        let bytes: [u8; 4] = self.take(4)?.try_into().map_err(|_| "clip is cut short")?;
        Ok(u32::from_le_bytes(bytes))
    }
    /// `count` finite numbers no larger than a million either way.
    fn floats(&mut self, count: usize) -> Result<Vec<f32>, &'static str> {
        let bytes = self.take(count.checked_mul(4).ok_or("clip is cut short")?)?;
        let mut out = Vec::with_capacity(count);
        for chunk in bytes.chunks_exact(4) {
            let value = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if !(value.is_finite() && value.abs() <= 1e6) {
                return Err("clip holds a number out of range");
            }
            out.push(value);
        }
        Ok(out)
    }
}

impl Clip {
    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_CLIP_BYTES {
            return Err("clip is too large");
        }
        let mut r = Reader(bytes);
        if r.take(8)? != MAGIC {
            return Err("not a clip");
        }
        if r.u32()? != FORMAT {
            return Err("clip format is not known");
        }
        let joints = r.u32()?;
        if joints == 0 || joints > MAX_JOINTS {
            return Err("a clip moves from 1 to 256 joints");
        }
        let duration = r.floats(1)?[0];
        if !(duration > 0.0 && duration <= MAX_SECONDS) {
            return Err("clip duration is out of range");
        }
        let tracks = r.u32()?;
        // A joint has three paths, and a track is at least 16 bytes.
        if tracks > joints * 3 || usize::try_from(tracks).map_or(true, |n| n.saturating_mul(16) > r.0.len()) {
            return Err("clip holds too many tracks");
        }
        let mut out = Clip { joints, duration, tracks: Vec::new() };
        let mut last = None;
        for _ in 0..tracks {
            let head = r.take(4)?;
            let joint = u16::from_le_bytes([head[0], head[1]]);
            if u32::from(joint) >= joints {
                return Err("a track names a joint the clip lacks");
            }
            let path = match head[2] {
                0 => Path::Translation,
                1 => Path::Rotation,
                2 => Path::Scale,
                3 => Path::Weight,
                _ => return Err("track path is not known"),
            };
            let mode = match head[3] {
                0 => Mode::Step,
                1 => Mode::Linear,
                _ => return Err("track mode is not known"),
            };
            if last.is_some_and(|last| last >= (joint, path)) {
                return Err("tracks are out of order");
            }
            last = Some((joint, path));
            let keys = r.u32()?;
            if keys == 0 || keys > MAX_KEYS {
                return Err("a track holds from 1 to 65,536 keys");
            }
            // The bytes that are left bound both reads before they allocate.
            let keys = usize::try_from(keys).map_err(|_| "clip is cut short")?;
            let times = r.floats(keys)?;
            if times[0] < 0.0 || times.windows(2).any(|pair| pair[0] >= pair[1]) || times[keys - 1] > duration {
                return Err("a track's times do not rise within the clip");
            }
            let values = r.floats(keys * path.width())?;
            match path {
                Path::Rotation => {
                    if values.chunks_exact(4).any(|q| (q.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() > 1e-3) {
                        return Err("a rotation key is not a unit quaternion");
                    }
                }
                Path::Scale => {
                    if values.iter().any(|s| s.abs() < 1e-6) {
                        return Err("a scale key is flat");
                    }
                }
                Path::Weight => {
                    if values.iter().any(|w| w.abs() > fresco_3d::MAX_WEIGHT) {
                        return Err("a weight key is out of range");
                    }
                }
                Path::Translation => {}
            }
            if out.tracks.first().is_some_and(|first| (first.path == Path::Weight) != (path == Path::Weight)) {
                return Err("a clip moves joints or weights, not both");
            }
            out.tracks.push(Track { joint, path, mode, times, values });
        }
        if !r.0.is_empty() {
            return Err("clip has bytes left over");
        }
        Ok(out)
    }

    /// The bytes [`Clip::decode`] reads back. `Err` if `decode` would
    /// refuse them.
    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        let mut out = MAGIC.to_vec();
        out.extend(FORMAT.to_le_bytes());
        out.extend(self.joints.to_le_bytes());
        out.extend(self.duration.to_le_bytes());
        out.extend(u32::try_from(self.tracks.len()).map_err(|_| "clip holds too many tracks")?.to_le_bytes());
        for track in &self.tracks {
            if track.values.len() != track.times.len() * track.width() {
                return Err("a track's keys and values differ in number");
            }
            out.extend(track.joint.to_le_bytes());
            out.push(match track.path {
                Path::Translation => 0,
                Path::Rotation => 1,
                Path::Scale => 2,
                Path::Weight => 3,
            });
            out.push(match track.mode {
                Mode::Step => 0,
                Mode::Linear => 1,
            });
            out.extend(u32::try_from(track.times.len()).map_err(|_| "a track holds from 1 to 65,536 keys")?.to_le_bytes());
            out.extend(track.times.iter().chain(&track.values).flat_map(|x| x.to_le_bytes()));
        }
        Self::decode(&out)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;

    fn sample() -> Clip {
        Clip {
            joints: 3,
            duration: 2.0,
            tracks: vec![
                Track {
                    joint: 0,
                    path: Path::Translation,
                    mode: Mode::Step,
                    times: vec![0.5, 1.5],
                    values: vec![0., 1., 0., 0., 2., 0.],
                },
                Track {
                    joint: 1,
                    path: Path::Rotation,
                    mode: Mode::Linear,
                    times: vec![0.0, 1.0, 2.0],
                    // At rest, a quarter turn about z, and the same turn
                    // written on the sphere's other side.
                    values: vec![0., 0., 0., 1., 0., 0., HALF, HALF, 0., 0., -HALF, -HALF],
                },
                Track { joint: 1, path: Path::Scale, mode: Mode::Linear, times: vec![0.0, 2.0], values: vec![1., 1., 1., 3., 1., 1.] },
            ],
        }
    }

    #[test]
    fn a_clip_reads_back_as_written_and_a_damaged_one_is_refused() {
        let clip = sample();
        let bytes = clip.encode().unwrap();
        assert_eq!(Clip::decode(&bytes).unwrap(), clip);
        for len in 0..bytes.len() {
            assert!(Clip::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(Clip::decode(&longer), Err("clip has bytes left over"));

        let refused = |change: &dyn Fn(&mut Clip)| {
            let mut clip = sample();
            change(&mut clip);
            clip.encode().unwrap_err()
        };
        assert_eq!(refused(&|c| c.joints = 0), "a clip moves from 1 to 256 joints");
        assert_eq!(refused(&|c| c.joints = 257), "a clip moves from 1 to 256 joints");
        assert_eq!(refused(&|c| c.joints = 1), "a track names a joint the clip lacks");
        assert_eq!(refused(&|c| c.duration = 0.0), "clip duration is out of range");
        assert_eq!(refused(&|c| c.duration = f32::NAN), "clip holds a number out of range");
        assert_eq!(refused(&|c| c.duration = 1.9), "a track's times do not rise within the clip");
        assert_eq!(refused(&|c| c.tracks[0].times = vec![0.5, 0.5]), "a track's times do not rise within the clip");
        assert_eq!(refused(&|c| c.tracks[0].times[0] = -0.1), "a track's times do not rise within the clip");
        assert_eq!(refused(&|c| c.tracks.swap(0, 1)), "tracks are out of order");
        assert_eq!(refused(&|c| c.tracks[2].path = Path::Rotation), "a track's keys and values differ in number");
        assert_eq!(
            refused(&|c| {
                let again = c.tracks[1].clone();
                c.tracks.insert(1, again);
            }),
            "tracks are out of order"
        );
        assert_eq!(refused(&|c| c.tracks[1].values[3] = 0.5), "a rotation key is not a unit quaternion");
        assert_eq!(refused(&|c| c.tracks[2].values[4] = 0.0), "a scale key is flat");
        assert_eq!(refused(&|c| c.tracks[0].values[1] = f32::INFINITY), "clip holds a number out of range");
        assert_eq!(
            refused(&|c| {
                c.tracks[0].times.clear();
                c.tracks[0].values.clear();
            }),
            "a track holds from 1 to 65,536 keys"
        );

        // Counts far above what the bytes could hold allocate nothing.
        let mut greedy = bytes.clone();
        greedy[12..16].copy_from_slice(&4u32.to_le_bytes());
        greedy[20..24].copy_from_slice(&12u32.to_le_bytes());
        assert_eq!(Clip::decode(&greedy), Err("clip holds too many tracks"));
        let mut greedy = bytes.clone();
        greedy[28..32].copy_from_slice(&MAX_KEYS.to_le_bytes());
        assert_eq!(Clip::decode(&greedy), Err("clip is cut short"));
        let mut other = bytes.clone();
        other[8] = 2;
        assert_eq!(Clip::decode(&other), Err("clip format is not known"));
        for (at, why) in [(26, "track path is not known"), (27, "track mode is not known")] {
            let mut bad = bytes.clone();
            bad[at] = 4;
            assert_eq!(Clip::decode(&bad), Err(why));
        }
    }

    #[test]
    fn a_clip_of_weights_reads_back_and_goes_straight_between_its_keys() {
        let clip = Clip {
            joints: 2,
            duration: 2.0,
            tracks: vec![
                Track { joint: 0, path: Path::Weight, mode: Mode::Linear, times: vec![0.0, 2.0], values: vec![1.0, -0.5] },
                Track { joint: 1, path: Path::Weight, mode: Mode::Step, times: vec![1.0], values: vec![0.25] },
            ],
        };
        let bytes = clip.encode().unwrap();
        assert_eq!(Clip::decode(&bytes).unwrap(), clip);
        assert_eq!(clip.tracks[0].at(1.0), [0.25, 0.0, 0.0, 0.0]);
        let refused = |change: &dyn Fn(&mut Clip)| {
            let mut clip = clip.clone();
            change(&mut clip);
            clip.encode().unwrap_err()
        };
        assert_eq!(refused(&|c| c.tracks[0].values[1] = 16.5), "a weight key is out of range");
        assert_eq!(refused(&|c| c.tracks[1].values.push(0.0)), "a track's keys and values differ in number");
        for at in [0, 1] {
            assert_eq!(
                refused(&|c| {
                    c.tracks[at].path = Path::Translation;
                    c.tracks[at].values = vec![0.0; 3 * c.tracks[at].times.len()];
                }),
                "a clip moves joints or weights, not both"
            );
        }
    }

    #[test]
    fn a_track_holds_steps_goes_straight_between_keys_and_turns_the_shorter_way() {
        let clip = sample();
        let close = |a: [f32; 4], b: [f32; 4]| a.iter().zip(&b).all(|(x, y)| (x - y).abs() < 1e-6);
        // Step: the first key before it, each key until the next, the last after.
        let step = &clip.tracks[0];
        for (time, y) in [(0.0, 1.0), (0.5, 1.0), (1.49, 1.0), (1.5, 2.0), (9.0, 2.0)] {
            assert!(close(step.at(time), [0., y, 0., 0.]), "{time}: {:?}", step.at(time));
        }
        // Linear: a third of the way is a third of the way.
        let scale = &clip.tracks[2];
        assert!(close(scale.at(0.5), [1.5, 1., 1., 0.]));
        assert!(close(scale.at(2.0), [3., 1., 1., 0.]) && close(scale.at(-1.0), [1., 1., 1., 0.]));
        // A rotation half way from rest to a quarter turn is an eighth of
        // a turn exactly: the mean of two unit quaternions, at length one.
        let turn = &clip.tracks[1];
        let eighth = (std::f32::consts::FRAC_PI_8.sin(), std::f32::consts::FRAC_PI_8.cos());
        assert!(close(turn.at(0.5), [0., 0., eighth.0, eighth.1]), "{:?}", turn.at(0.5));
        // A quarter of the way is not a sixteenth of a turn but the angle
        // of 3/4 of the first plus 1/4 of the second: atan2(s/4, 3/4 + c/4)
        // with s and c of the eighth-turn's double, a quarter turn's half.
        let angle = (0.25 * HALF).atan2(0.75 + 0.25 * HALF);
        assert!(close(turn.at(0.25), [0., 0., angle.sin(), angle.cos()]), "{:?}", turn.at(0.25));
        // The third key is the second on the far side of the sphere: the
        // way between them is no turn at all, not a whole one.
        assert!(close(turn.at(1.5), [0., 0., HALF, HALF]), "{:?}", turn.at(1.5));
    }
}
