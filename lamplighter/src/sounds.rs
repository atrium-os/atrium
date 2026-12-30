//! The game's sounds, made here: no recording is shipped.

use bevy_ecs::prelude::Resource;
use ludus::sound::Clip;

const RATE: u32 = 48_000;

/// `seconds` of what `wave` says for each moment, dying away.
fn made(seconds: f32, mut wave: impl FnMut(f32) -> f32) -> Option<Clip> {
    let frames = (seconds * RATE as f32) as usize;
    Clip::from_pcm(RATE, (0..frames).map(|n| {
        let t = n as f32 / RATE as f32;
        // Up in two milliseconds, so that it does not click.
        wave(t) * (-6.0 * t / seconds).exp() * (t / 0.002).min(1.0)
    }).collect())
}

/// Noise with what is over `hertz` taken off.
fn noise(hertz: f32) -> impl FnMut() -> f32 {
    let (mut seed, mut held) = (0x2545_f491_u32, 0.0f32);
    let share = 1.0 - (-std::f32::consts::TAU * hertz / RATE as f32).exp();
    move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        held += (seed as f32 / u32::MAX as f32 * 2.0 - 1.0 - held) * share;
        held
    }
}

/// Bells: each tone starts so many seconds in.
fn bells(seconds: f32, tones: &[(f32, f32)]) -> Option<Clip> {
    made(seconds, |t| {
        let one = |&(at, hertz): &(f32, f32)| {
            let t = t - at;
            let turn = std::f32::consts::TAU * hertz * t;
            if t < 0.0 { 0.0 } else { (turn.sin() + 0.35 * (turn * 2.76).sin() * (-9.0 * t).exp()) * (-3.0 * t).exp() }
        };
        tones.iter().map(one).sum::<f32>() / tones.len() as f32
    })
}

#[derive(Resource, Clone)]
pub struct Made {
    pub step: Clip,
    pub leap: Clip,
    pub splash: Clip,
    pub blow: Clip,
    /// One for each lantern lit, each higher than the last.
    pub lit: Vec<Clip>,
    pub gate: Clip,
    /// A rotten plank under a foot.
    pub creak: Clip,
    pub home: Clip,
}

impl Made {
    pub fn new(lanterns: usize) -> Option<Self> {
        // Steps of a pentatonic scale from G.
        const SCALE: [f32; 5] = [1.0, 9.0 / 8.0, 5.0 / 4.0, 3.0 / 2.0, 5.0 / 3.0];
        let tone = |n: usize| 392.0 * SCALE[n % 5] * if (n / 5) % 2 == 1 { 2.0 } else { 1.0 };
        let (mut low, mut mid, mut high, mut stone) = (noise(500.0), noise(1500.0), noise(4000.0), noise(300.0));
        Some(Self {
            step: made(0.09, |_| 2.0 * low())?,
            leap: made(0.16, |_| 0.8 * mid())?,
            splash: made(0.9, |_| 0.9 * high())?,
            blow: made(0.35, |t| 1.5 * stone_and(&mut stone, t))?,
            lit: (0..lanterns).map(|n| bells(1.6, &[(0.0, tone(n)), (0.09, tone(n) * 1.5)])).collect::<Option<_>>()?,
            gate: made(1.4, |t| 0.8 * (std::f32::consts::TAU * 70.0 * t).sin() * (0.6 + 0.4 * (std::f32::consts::TAU * 14.0 * t).sin()))?,
            creak: made(0.3, |t| 0.5 * (std::f32::consts::TAU * (150.0 + 240.0 * t) * t).sin().powi(5) + 0.5 * mid())?,
            home: bells(3.0, &[(0.0, 392.0), (0.16, 490.0), (0.32, 588.0), (0.48, 784.0)])?,
        })
    }
}

/// A blow: a low thud under the noise.
fn stone_and(noise: &mut impl FnMut() -> f32, t: f32) -> f32 {
    noise() + 0.5 * (std::f32::consts::TAU * 80.0 * t).sin()
}
