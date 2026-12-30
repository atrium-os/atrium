//! A game's sound: short clips mixed by the game into one stream.
//!
//! On Atrium the stream is a `game` stream at Choragus (lyra-v1.md §5): the
//! game writes samples into a shared ring and never touches a device. On a
//! build host, or for a check, the same mix goes to whatever [`Output`] the
//! game is given. The mixer is called once a frame and writes as much as
//! its output wants, sound or silence, so the stream never runs dry while
//! the game runs.

use std::io;
use std::sync::Arc;

/// The most clips sounding at once; one more replaces the one nearest its end.
pub const VOICES: usize = 16;
/// The longest clip, in frames: a minute at 48 kHz.
pub const MAX_CLIP_FRAMES: usize = 48_000 * 60;

/// One sound, mono, at its own rate.
#[derive(Clone)]
pub struct Clip {
    rate: u32,
    samples: Arc<[f32]>,
}

impl Clip {
    /// A clip from decoded mono samples. Refused when empty, too long, at
    /// a rate outside 8 to 192 kHz, or holding a sample that is not finite.
    pub fn from_pcm(rate: u32, samples: Vec<f32>) -> Option<Self> {
        let sane = (8_000..=192_000).contains(&rate)
            && !samples.is_empty()
            && samples.len() <= MAX_CLIP_FRAMES
            && samples.iter().all(|s| s.is_finite());
        sane.then(|| Self { rate, samples: samples.into() })
    }

    /// A struck tone: a sine at `hertz` dying away over `seconds`.
    pub fn struck(hertz: f32, seconds: f32) -> Option<Self> {
        const RATE: u32 = 48_000;
        if !(20.0..=20_000.0).contains(&hertz) || !(0.01..=10.0).contains(&seconds) {
            return None;
        }
        // At most 480,000 frames: exact in an f32, and well inside a usize.
        let frames = (seconds * RATE as f32) as usize;
        let samples = (0..frames)
            .map(|n| {
                let t = n as f32 / RATE as f32;
                (std::f32::consts::TAU * hertz * t).sin() * (-6.0 * t / seconds).exp()
            })
            .collect();
        Self::from_pcm(RATE, samples)
    }

    pub fn frames(&self) -> usize {
        self.samples.len()
    }
}

/// Where the mix goes.
pub trait Output {
    /// Frames a second.
    fn rate(&self) -> u32;
    /// Samples a frame: 1 or 2.
    fn channels(&self) -> usize;
    /// How many frames it wants now.
    fn due(&mut self) -> usize;
    /// Take interleaved frames; all of them, or as many as fit.
    fn write(&mut self, frames: &[f32]);
}

struct Voice {
    clip: Clip,
    /// Where in the clip the next output frame reads, in clip frames.
    at: f64,
    gain: f32,
    /// It is the menu's, and sounds while the game's are held.
    menu: bool,
}

/// The game's mixer.
pub struct Mixer {
    output: Box<dyn Output>,
    voices: Vec<Voice>,
    scratch: Vec<f32>,
    volume: f32,
    held: bool,
    /// Frames written since the mixer was made.
    pub written: u64,
}

/// The most frames one call writes, whatever the output asks: a second.
const MAX_PUMP: usize = 48_000;

impl Mixer {
    pub fn new(output: Box<dyn Output>) -> Self {
        Self { output, voices: Vec::new(), scratch: Vec::new(), volume: 1.0, held: false, written: 0 }
    }

    /// How loud all of it is, 0 to 1, from the next [`Mixer::pump`] on.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 0.0 };
    }
    /// Hold what sounds where it is, or let it go on. The output still gets
    /// its silence.
    pub fn hold(&mut self, held: bool) {
        self.held = held;
    }

    /// Start `clip` now, at `gain` (0 to 1; anything else is held to that).
    pub fn play(&mut self, clip: &Clip, gain: f32) {
        self.start(clip, gain, false);
    }
    /// As [`Mixer::play`], and heard while the rest is held: a menu's.
    pub fn play_over(&mut self, clip: &Clip, gain: f32) {
        self.start(clip, gain, true);
    }
    fn start(&mut self, clip: &Clip, gain: f32, menu: bool) {
        let gain = if gain.is_finite() { gain.clamp(0.0, 1.0) } else { 0.0 };
        if self.voices.len() == VOICES {
            // The one with the least left to say gives way.
            let left = |v: &Voice| v.clip.samples.len() as f64 - v.at;
            if let Some(least) = (0..VOICES).min_by(|a, b| left(&self.voices[*a]).total_cmp(&left(&self.voices[*b]))) {
                self.voices.swap_remove(least);
            }
        }
        self.voices.push(Voice { clip: clip.clone(), at: 0.0, gain, menu });
    }

    /// How many clips are sounding.
    pub fn sounding(&self) -> usize {
        self.voices.len()
    }

    /// Write what the output wants now: the voices summed, each read at
    /// the output's rate between its two nearest samples, and the sum held
    /// to full scale. Call once a frame.
    pub fn pump(&mut self) {
        let frames = self.output.due().min(MAX_PUMP);
        let channels = self.output.channels().clamp(1, 2);
        let rate = f64::from(self.output.rate().max(1));
        self.scratch.clear();
        self.scratch.resize(frames * channels, 0.0);
        let held = self.held;
        for voice in self.voices.iter_mut().filter(|voice| voice.menu || !held) {
            let step = f64::from(voice.clip.rate) / rate;
            let samples = &voice.clip.samples;
            for frame in self.scratch.chunks_exact_mut(channels) {
                // `at` is below the clip's length, at most a few million.
                let whole = voice.at as usize;
                let Some(&here) = samples.get(whole) else { break };
                let next = samples.get(whole + 1).copied().unwrap_or(0.0);
                let between = (voice.at - whole as f64) as f32;
                let value = (here + (next - here) * between) * voice.gain;
                for sample in frame {
                    *sample += value;
                }
                voice.at += step;
            }
        }
        self.voices.retain(|v| v.at < v.clip.samples.len() as f64);
        for sample in &mut self.scratch {
            *sample = sample.clamp(-1.0, 1.0) * self.volume;
        }
        self.output.write(&self.scratch);
        self.written += frames as u64;
    }
}

/// What a game's systems want heard: [`crate::play::play`] takes it to the
/// player's ears once a frame.
#[derive(bevy_ecs::prelude::Resource, Default)]
pub struct Sounds(Vec<(Clip, f32)>);

impl Sounds {
    /// Have `clip` start with this frame, at `gain` (0 to 1). No more start
    /// in one frame than can sound at once.
    pub fn play(&mut self, clip: &Clip, gain: f32) {
        if self.0.len() < VOICES {
            self.0.push((clip.clone(), gain));
        }
    }
    /// What was asked for since the last call.
    pub fn take(&mut self) -> Vec<(Clip, f32)> {
        std::mem::take(&mut self.0)
    }
}

/// An output that keeps everything it is given: for a check, or to write a
/// game's sound to a file. It wants `per_pump` frames each time.
pub struct Capture {
    pub rate: u32,
    pub per_pump: usize,
    pub frames: std::sync::Arc<std::sync::Mutex<Vec<f32>>>,
}

impl Output for Capture {
    fn rate(&self) -> u32 {
        self.rate
    }
    fn channels(&self) -> usize {
        1
    }
    fn due(&mut self) -> usize {
        self.per_pump
    }
    fn write(&mut self, frames: &[f32]) {
        if let Ok(mut kept) = self.frames.lock() {
            kept.extend_from_slice(frames);
        }
    }
}

/// The system's audio service, as a `game` stream.
pub struct System {
    // Held for the stream's life: Choragus ends a stream with its connection.
    _client: lyra_protocol::client::Client,
    stream: lyra_protocol::client::Stream,
}

/// Where a jailed app with the `audio` capability finds Choragus.
pub const AUDIO_SOCKET: &str = "/atrium/sockets/audio/audio.sock";

impl System {
    /// Open the game's stream, named `label` in the volume panel, and
    /// start it. An error where the game holds no `audio` capability or
    /// there is no audio service: the game then plays without sound.
    pub fn open(label: &str) -> io::Result<Self> {
        use lyra_protocol::wire::{Role, StreamParams};
        let mut client = lyra_protocol::client::Client::connect(AUDIO_SOCKET, None)?;
        let label: String = label.chars().take(32).collect();
        let stream = client.open(StreamParams { role: Role::Game, rate: 48_000, channels: 2, buffer_ms: 60, label })?;
        client.start(&stream)?;
        Ok(Self { _client: client, stream })
    }
}

impl Output for System {
    fn rate(&self) -> u32 {
        self.stream.rate
    }
    fn channels(&self) -> usize {
        usize::from(self.stream.channels)
    }
    fn due(&mut self) -> usize {
        usize::try_from(self.stream.writable()).unwrap_or(0)
    }
    fn write(&mut self, frames: &[f32]) {
        self.stream.write(frames);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn mixer(rate: u32, per_pump: usize) -> (Mixer, Arc<Mutex<Vec<f32>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        (Mixer::new(Box::new(Capture { rate, per_pump, frames: frames.clone() })), frames)
    }

    #[test]
    fn clips_sum_at_the_outputs_rate_and_silence_fills_the_rest() {
        let (mut mix, heard) = mixer(48_000, 8);
        mix.pump();
        assert_eq!(*heard.lock().unwrap(), [0.0; 8], "nothing playing is silence, not nothing");
        // A clip at half the output's rate is read between its samples.
        let ramp = Clip::from_pcm(24_000, vec![0.0, 0.2, 0.4]).unwrap();
        let flat = Clip::from_pcm(48_000, vec![0.1; 4]).unwrap();
        mix.play(&ramp, 1.0);
        mix.play(&flat, 0.5);
        assert_eq!(mix.sounding(), 2);
        mix.pump();
        let got = heard.lock().unwrap()[8..].to_vec();
        let want = [0.05, 0.15, 0.25, 0.35, 0.4, 0.2, 0.0, 0.0];
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-6, "{got:?}");
        }
        assert_eq!(mix.sounding(), 0, "a clip that has ended is dropped");
        assert_eq!(mix.written, 16);
    }

    #[test]
    fn the_sum_is_held_to_full_scale_and_voices_are_bounded() {
        let (mut mix, heard) = mixer(48_000, 4);
        let loud = Clip::from_pcm(48_000, vec![0.9; 64]).unwrap();
        let short = Clip::from_pcm(48_000, vec![-0.9; 2]).unwrap();
        mix.play(&short, 1.0);
        for _ in 0..VOICES + 3 {
            mix.play(&loud, f32::INFINITY.min(7.0));
        }
        assert_eq!(mix.sounding(), VOICES);
        mix.pump();
        // The short clip gave way first; what is left is all the loud one.
        assert_eq!(*heard.lock().unwrap(), [1.0; 4]);
        mix.play(&loud, f32::NAN);
        assert_eq!(mix.sounding(), VOICES);
    }

    #[test]
    fn what_is_held_goes_on_where_it_stopped_and_the_volume_is_over_all() {
        let (mut mix, heard) = mixer(48_000, 2);
        let next = |mix: &mut Mixer| {
            mix.pump();
            std::mem::take(&mut *heard.lock().unwrap())
        };
        mix.play(&Clip::from_pcm(48_000, vec![0.1, 0.2, 0.3, 0.4]).unwrap(), 1.0);
        assert_eq!(next(&mut mix), [0.1, 0.2]);
        mix.hold(true);
        assert_eq!(next(&mut mix), [0.0, 0.0]);
        mix.play_over(&Clip::from_pcm(48_000, vec![0.8; 2]).unwrap(), 1.0);
        mix.set_volume(0.5);
        assert_eq!(next(&mut mix), [0.4, 0.4]);
        mix.hold(false);
        assert_eq!(next(&mut mix), [0.15, 0.2]);
        mix.play(&Clip::from_pcm(48_000, vec![0.8; 2]).unwrap(), 1.0);
        mix.set_volume(f32::NAN);
        assert_eq!(next(&mut mix), [0.0, 0.0]);
    }

    #[test]
    fn a_clip_that_is_not_sound_is_refused() {
        assert!(Clip::from_pcm(48_000, vec![]).is_none());
        assert!(Clip::from_pcm(48_000, vec![0.0, f32::NAN]).is_none());
        assert!(Clip::from_pcm(100, vec![0.0]).is_none());
        assert!(Clip::from_pcm(48_000, vec![0.0; MAX_CLIP_FRAMES + 1]).is_none());
        assert!(Clip::struck(5.0, 1.0).is_none());
        let bell = Clip::struck(440.0, 0.25).unwrap();
        assert_eq!(bell.frames(), 12_000);
    }
}
