//! The alarm's sound (clock.md §5): the shelf that draws a sounding card
//! plays it, a two-beep pattern whose level rises over [`RISE_SECS`].
//! Praeco decides which card sounds and stops it after ten minutes; this
//! only makes the samples.

/// Seconds for the level to rise from [`START`] to full.
pub const RISE_SECS: f32 = 30.0;
/// The level the alarm starts at.
pub const START: f32 = 0.15;
/// The pattern repeats every this many seconds.
pub const PERIOD: f32 = 1.0;
const PITCH: f32 = 880.0;
/// The beeps within a period: (start, end) in seconds.
const BEEPS: [(f32, f32); 2] = [(0.0, 0.15), (0.25, 0.40)];
/// Each beep's edges fade over this long, so they don't click.
const EDGE: f32 = 0.01;

/// The level `t` seconds after the alarm began sounding.
pub fn level(t: f32) -> f32 {
    if !t.is_finite() || t <= 0.0 {
        return START;
    }
    (START + (1.0 - START) * (t / RISE_SECS)).min(1.0)
}

/// Mono samples at `rate` from frame `from` (counted since the alarm
/// began sounding), `n` of them.
pub fn samples(rate: u32, from: u64, n: usize) -> Vec<f32> {
    let rate = rate.max(1) as f32;
    (0..n as u64)
        .map(|i| {
            let t = (from + i) as f32 / rate;
            let p = t % PERIOD;
            let Some(&(a, b)) = BEEPS.iter().find(|(a, b)| p >= *a && p < *b) else { return 0.0 };
            let edge = ((p - a) / EDGE).min((b - p) / EDGE).min(1.0);
            (std::f32::consts::TAU * PITCH * t).sin() * edge * level(t) * 0.8
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peak(s: &[f32]) -> f32 {
        s.iter().fold(0.0f32, |m, x| m.max(x.abs()))
    }

    #[test]
    fn it_beeps_twice_a_second_and_rises() {
        let r = 48_000;
        let one = samples(r, 0, r as usize);
        // Sound in the beeps, silence between them.
        assert!(peak(&one[..(0.1 * 48_000.0) as usize]) > 0.05);
        assert_eq!(peak(&one[(0.16 * 48_000.0) as usize..(0.24 * 48_000.0) as usize]), 0.0);
        assert!(peak(&one[(0.3 * 48_000.0) as usize..(0.35 * 48_000.0) as usize]) > 0.05);
        assert_eq!(peak(&one[(0.42 * 48_000.0) as usize..]), 0.0);
        // Quiet first, full after the rise, never above full.
        let late = samples(r, (RISE_SECS as u64 + 5) * r as u64, r as usize);
        assert!(peak(&late) > 3.0 * peak(&one));
        assert!(peak(&late) <= 0.8 + 1e-6);
        assert_eq!(level(f32::NAN), START);
        assert_eq!(level(1e9), 1.0);
    }
}
