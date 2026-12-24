//! lyrad as a service (lyra-v1.md §3 and §5, work items A2 and A4).
//!
//! - **One socket, one peer.** `lyrad.sock` speaks [`wire::ToEngine`] /
//!   [`wire::FromEngine`], and lyrad accepts a connection only from the uids it
//!   was told to trust (choragusd's). A stream's ring is made only by the
//!   `Open` that creates the stream, on that connection.
//! - **Sessions.** The trusted peer's connection is a session. Every stream
//!   belongs to it: when it ends (choragusd exits or restarts) every stream is
//!   closed, and commands from a stale session are ignored.
//! - **Streams** have their own rate (8 to 192 kHz) and channel count (1, 2,
//!   6, 8). lyrad converts each once, to the device's rate and layout
//!   ([`Adapter`]), checks its samples ([`sanitize`]), applies its gain and sums.
//!   A stream starts paused; `Flush` drops what is queued; `Drain` reports when
//!   the last frame has been played; empty rings are reported as underruns, at
//!   most once a second.
//! - **The clock** (§6): every period lyrad writes each playing stream's clock
//!   page: which stream frame is heard at which `CLOCK_MONOTONIC` instant,
//!   from the adapter's position, the device's queue and the measured device
//!   speed.
//! - **Runs until stopped**, reopening the device if it goes away.
//!
//! The engine ([`Engine`]) is host-testable; [`run`] is the FreeBSD loop.

use crate::binaural::Virtualizer;
use crate::channels::{matrix, ChannelMap};
use crate::gain::Gain;
use crate::oss::OssSink;
use crate::ring::Ring;
use lyra_protocol::clock::{self, Clock, ClockWriter, STATE_PAUSED, STATE_PLAYING};
use lyra_protocol::device::{DeviceReader, DeviceState, STATE_STREAMING};
use lyra_protocol::wire::{self, FromEngine, ToEngine};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

/// The most streams lyrad mixes at once (lyra-v1.md §5).
pub const MAX_STREAMS: usize = 64;
/// Largest ring lyrad will make, in frames (2 s at 768 kHz, rounded up).
pub const MAX_RING_FRAMES: u64 = 1 << 21;

/// The mix period at `rate` for a base period set at 48 kHz: the base, doubled
/// per doubling of the rate above 48 kHz, so a period lasts about as long at
/// 384 kHz as at 48 kHz (2.7 ms for 128 frames) and the wakeups stay as few.
pub fn period_for(base: usize, rate: u32) -> usize {
    base * (rate as usize).div_ceil(48_000).max(1).next_power_of_two()
}
/// Largest magnitude a sample may have after [`sanitize`].
pub const SAMPLE_LIMIT: f32 = 4.0;

/// Replace NaN and infinity with 0 and clamp to ±[`SAMPLE_LIMIT`]. Run on each
/// stream's samples before they are summed, so a hostile or broken stream can't
/// poison the shared mix.
pub fn sanitize(buf: &mut [f32]) {
    for s in buf.iter_mut() {
        *s = if s.is_finite() { s.clamp(-SAMPLE_LIMIT, SAMPLE_LIMIT) } else { 0.0 };
    }
}

fn layout(channels: u8) -> Option<ChannelMap> {
    Some(match channels {
        1 => ChannelMap::mono(),
        2 => ChannelMap::stereo(),
        6 => ChannelMap::surround_5_1(),
        8 => ChannelMap::surround_7_1(),
        _ => return None,
    })
}

/// Converts one stream to the device: pulls frames from its ring at the
/// stream's rate, resamples (linear; resample once, architecture §4) and maps
/// channels, producing exactly the frames the period needs.
pub struct Adapter {
    /// The stream's rate.
    rate: u32,
    ch: usize,
    dev_ch: usize,
    /// Stream frames per device frame.
    ratio: f64,
    frac: f64,
    /// Stream frames read but not yet used; always starts with the left
    /// interpolation point.
    carry: Vec<f32>,
    m: Vec<Vec<f32>>,
    scratch: Vec<f32>,
}

impl Adapter {
    /// Convert to another device layout from the next period on.
    pub fn set_device_channels(&mut self, dev: u8) -> bool {
        let Some(m) = layout(self.ch as u8).zip(layout(dev)).map(|(a, b)| matrix(&a, &b)) else { return false };
        self.m = m;
        self.dev_ch = dev as usize;
        true
    }

    pub fn device_channels(&self) -> usize {
        self.dev_ch
    }

    /// Convert to another device rate from the next period on (the output
    /// changed to a device in another clock domain).
    pub fn set_device_rate(&mut self, rate: u32, dev_rate: u32) {
        self.ratio = rate as f64 / dev_rate as f64;
    }

    pub fn new(rate: u32, channels: u8, dev_rate: u32, dev_channels: u8) -> Option<Adapter> {
        let m = matrix(&layout(channels)?, &layout(dev_channels)?);
        let ch = channels as usize;
        Some(Adapter {
            rate,
            ch,
            dev_ch: dev_channels as usize,
            ratio: rate as f64 / dev_rate as f64,
            frac: 0.0,
            carry: vec![0.0; ch],
            m,
            scratch: Vec::new(),
        })
    }

    /// The stream position (fractional, stream frames) the next output frame
    /// will sample, given the ring's consumed count. The first carried frame is
    /// the one before `consumed - carried + 1`.
    pub fn position(&self, consumed: u64) -> f64 {
        consumed as f64 - (self.carry.len() / self.ch) as f64 + self.frac
    }

    /// Stream frames per device frame.
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// The stream's rate.
    pub fn stream_rate(&self) -> u32 {
        self.rate
    }

    /// Passes samples through unchanged: no resampling (ratio exactly 1, phase
    /// 0, so every output is `carry[i]·1 + carry[i+1]·0`) and an identity
    /// channel map.
    pub fn is_identity(&self) -> bool {
        self.ratio == 1.0 && self.frac == 0.0 && self.ch == self.dev_ch
            && self.m.iter().enumerate().all(|(o, row)| row.iter().enumerate().all(|(c, &g)| g == if o == c { 1.0 } else { 0.0 }))
    }

    /// Forget carried frames (a flush).
    pub fn reset(&mut self) {
        self.frac = 0.0;
        self.carry.clear();
        self.carry.resize(self.ch, 0.0);
    }

    /// Fill `out` (`n × dev_ch` interleaved) from `ring`. Returns the device
    /// frames that had real input; the rest are zero (an underrun).
    pub fn pull(&mut self, ring: &Ring, out: &mut [f32]) -> usize {
        let n = out.len() / self.dev_ch;
        let ch = self.ch;
        let have = self.carry.len() / ch;
        // Highest stream index the n outputs touch, plus its right neighbour.
        let need = (self.frac + (n.saturating_sub(1)) as f64 * self.ratio).floor() as usize + 2;
        if need > have {
            let start = self.carry.len();
            self.carry.resize(need * ch, 0.0);
            let got = ring.read(&mut self.carry[start..]) as usize;
            self.carry.truncate(start + got * ch);
        }
        let have = self.carry.len() / ch;
        self.scratch.resize(ch, 0.0);
        let mut produced = 0;
        for k in 0..n {
            let x = self.frac + k as f64 * self.ratio;
            let i = x.floor() as usize;
            if i + 1 >= have {
                break;
            }
            let t = (x - i as f64) as f32;
            for c in 0..ch {
                self.scratch[c] = self.carry[i * ch + c] * (1.0 - t) + self.carry[(i + 1) * ch + c] * t;
            }
            for o in 0..self.dev_ch {
                let mut acc = 0.0;
                for c in 0..ch {
                    acc += self.m[o][c] * self.scratch[c];
                }
                out[k * self.dev_ch + o] = acc;
            }
            produced += 1;
        }
        out[produced * self.dev_ch..].iter_mut().for_each(|v| *v = 0.0);
        // Drop the stream frames fully behind the next output's left point.
        let next = self.frac + produced as f64 * self.ratio;
        let drop = (next.floor() as usize).min(have.saturating_sub(1));
        self.frac = next - drop as f64;
        self.carry.drain(..drop * ch);
        if produced < n {
            // Underrun: keep only the last frame as the left point, and restart
            // the phase there so the next frames line up.
            let keep = self.carry.len().saturating_sub(ch);
            self.carry.drain(..keep);
            self.frac = 0.0;
        }
        produced
    }
}

/// A command for the engine, applied at a period boundary.
pub enum Cmd {
    /// A trusted peer connected: session `gen` begins with no streams.
    Begin(u64),
    /// Session `gen`'s connection ended: close its streams.
    End(u64),
    Msg(u64, ToEngine),
    /// A stream made by session `gen`'s `Open`: the consumer end of its ring
    /// and the writer of its clock page.
    Open(u64, u32, Box<Adapter>, Ring, ClockWriter),
    /// An external device made by session `gen`'s `AddDevice`.
    AddDevice(u64, Box<ExtDevice>),
}

/// An external output device (lyra-external-device.md): lyrad writes its mix
/// into `ring`, the device reads it and reports its delay on `page`.
pub struct ExtDevice {
    pub id: u32,
    pub ring: Ring,
    pub page: DeviceReader,
    pub rate: u32,
    pub channels: u8,
    pub initial_delay: u32,
}

/// Most external devices at once.
pub const MAX_DEVICES: usize = 8;

struct Slot {
    id: u32,
    gain: Gain,
    ring: Ring,
    adapter: Box<Adapter>,
    clock: ClockWriter,
    stream_rate: u32,
    flush_epoch: u32,
    playing: bool,
    /// Started at least once: from then on level changes ramp.
    started: bool,
    /// Goes through the output's virtual surround when it is on.
    spatial: bool,
    /// Periods left before `Drained`, once the ring has run dry.
    drain: Option<Option<u32>>,
    underrun_frames: u64,
    periods_since_report: u32,
}

/// The mix state: the current session and its streams.
pub struct Engine {
    gen: u64,
    slots: Vec<Slot>,
    rate: u32,
    period_frames: usize,
    /// The period at 48 kHz; [`period_for`] scales it with the rate.
    base_period: usize,
    tmp: Vec<f32>,
    /// Events for the current session, taken by [`Engine::take_events`].
    events: Vec<FromEngine>,
    /// Measured device speed against nominal (ppm), for the clock pages.
    pub rate_ppm: i32,
    channels: usize,
    /// The output's left and right gains, from its balance.
    balance: [Gain; 2],
    /// A layout choragusd asked for, until the run loop reopens the device.
    pub want_channels: Option<u8>,
    /// Headphone virtual surround switched on for the output.
    spatial: bool,
    virt: Virtualizer,
    /// The virtual 7.1 bed the spatial streams mix into (period × 8).
    bed: Vec<f32>,
    /// A device rate the run loop should reopen the built-in device at: the
    /// rate of a stream that started while nothing else played (so it plays
    /// untouched, see [`Engine::bit_perfect`]).
    pub want_rate: Option<u32>,
    /// Rates the built-in device refused; never asked for again.
    pub refused_rates: Vec<u32>,
    /// The built-in device's own master level, as choragusd last set it.
    pub hw_volume: Option<f32>,
    /// It changed since the run loop last applied it.
    pub hw_volume_changed: bool,
    /// The built-in device lyrad has open (its card name, and whether it has a
    /// volume control), told again to each new session.
    builtin: Option<(String, bool)>,
    /// The last period went to the device bit for bit as one stream sent it.
    bit_perfect: Option<u32>,
    /// Streams sounding in the last period.
    sounding: usize,
    /// External devices choragusd added, and the output mixed for (0: the
    /// built-in device).
    devices: Vec<ExtDevice>,
    pub output: u32,
    /// An output choragusd asked for (or 0 after the current device went),
    /// until the run loop switches.
    pub want_output: Option<u32>,
}

/// The virtual speaker bed: 7.1.
const BED_CHANNELS: usize = 8;

/// Left and right gains for a balance in −1..1: the far side fades, the near
/// side stays at full level. Not a number counts as centred.
pub fn balance_gains(b: f32) -> [f32; 2] {
    let b = if b.is_finite() { b.clamp(-1.0, 1.0) } else { 0.0 };
    [(1.0 - b).min(1.0), (1.0 + b).min(1.0)]
}

impl Engine {
    pub fn new(rate: u32, channels: usize, period_frames: usize) -> Self {
        Engine {
            gen: 0,
            slots: Vec::new(),
            rate,
            period_frames: period_for(period_frames, rate),
            base_period: period_frames,
            tmp: vec![0.0; period_for(period_frames, rate) * channels.max(BED_CHANNELS)],
            events: Vec::new(),
            rate_ppm: 0,
            channels,
            balance: [Gain::new(1.0, rate as f32, 20.0), Gain::new(1.0, rate as f32, 20.0)],
            want_channels: None,
            spatial: false,
            virt: Virtualizer::for_period(rate as f32, period_for(period_frames, rate)),
            bed: vec![0.0; period_for(period_frames, rate) * BED_CHANNELS],
            devices: Vec::new(),
            output: 0,
            want_output: None,
            want_rate: None,
            refused_rates: Vec::new(),
            hw_volume: None,
            hw_volume_changed: false,
            builtin: None,
            bit_perfect: None,
            sounding: 0,
        }
    }

    /// Frames per period at the current rate.
    pub fn period_frames(&self) -> usize {
        self.period_frames
    }

    /// Mix at another device rate from the next period on: every stream's
    /// adapter resamples to it, and its clock page follows.
    pub fn set_rate(&mut self, rate: u32) {
        if rate == self.rate {
            return;
        }
        self.rate = rate;
        for s in &mut self.slots {
            s.adapter.set_device_rate(s.stream_rate, rate);
        }
        self.period_frames = period_for(self.base_period, rate);
        self.tmp.resize(self.period_frames * self.channels.max(BED_CHANNELS), 0.0);
        self.bed.resize(self.period_frames * BED_CHANNELS, 0.0);
        // The measured HRTFs are 48 kHz; at other rates the model renders.
        self.virt = Virtualizer::for_period(rate as f32, self.period_frames);
        self.balance = [Gain::new(self.balance[0].target(), rate as f32, 20.0), Gain::new(self.balance[1].target(), rate as f32, 20.0)];
    }

    /// The built-in device was opened: tell choragusd now and each new session.
    pub fn set_builtin(&mut self, name: String, hw_volume: bool) {
        self.builtin = Some((name.clone(), hw_volume));
        self.events.push(FromEngine::BuiltIn { name, hw_volume });
    }

    /// The stream the last period carried bit for bit, if it did.
    pub fn bit_perfect(&self) -> Option<u32> {
        self.bit_perfect
    }

    /// Streams sounding in the last period.
    pub fn sounding(&self) -> usize {
        self.sounding
    }

    /// Whether any stream is currently playing or draining.
    pub fn has_active_streams(&self) -> bool {
        self.slots.iter().any(|s| s.playing || s.drain.is_some())
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn device(&self, id: u32) -> Option<&ExtDevice> {
        self.devices.iter().find(|d| d.id == id)
    }

    fn drop_devices(&mut self) {
        self.devices.clear();
        if self.output != 0 {
            self.want_output = Some(0);
        }
    }

    /// Virtual surround is rendered: switched on, and the device is stereo
    /// (on real speakers the layout itself is the surround).
    fn virtual_on(&self) -> bool {
        self.spatial && self.channels == 2
    }

    /// The layout a stream's adapter mixes to: the bed for a spatial stream
    /// while virtual surround is on, the device's otherwise.
    fn target_channels(&self, stream_spatial: bool) -> usize {
        if stream_spatial && self.virtual_on() { BED_CHANNELS } else { self.channels }
    }

    /// Point every stream's adapter at its layout (after a change of layout,
    /// of the spatial switch, or of a stream's opt-out).
    fn retarget(&mut self) {
        let (virt, ch) = (self.virtual_on(), self.channels);
        for s in &mut self.slots {
            let t = if s.spatial && virt { BED_CHANNELS } else { ch };
            if s.adapter.device_channels() != t {
                s.adapter.set_device_channels(t as u8);
            }
        }
    }

    /// Mix for a device with `ch` channels from the next period on (the
    /// device was reopened with them). Every stream keeps its ring and clock.
    pub fn set_channels(&mut self, ch: usize) {
        self.channels = ch;
        self.tmp.resize(self.period_frames * ch.max(BED_CHANNELS), 0.0);
        self.retarget();
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn streams(&self) -> usize {
        self.slots.len()
    }

    pub fn is_open(&self, stream: u32) -> bool {
        self.slots.iter().any(|s| s.id == stream)
    }

    pub fn session(&self) -> u64 {
        self.gen
    }

    pub fn take_events(&mut self) -> Vec<FromEngine> {
        std::mem::take(&mut self.events)
    }

    fn slot(&mut self, stream: u32) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|s| s.id == stream)
    }

    /// Apply one command. Commands from a session that is not the current one
    /// are ignored, so a stale connection can't touch the new session's streams.
    pub fn apply(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Begin(g) => {
                if !self.slots.is_empty() {
                    eprintln!("lyrad: new session {g}; closing {} stream(s) of session {}", self.slots.len(), self.gen);
                }
                self.slots.clear();
                self.events.clear();
                self.gen = g;
                self.drop_devices();
                if let Some((name, hw_volume)) = self.builtin.clone() {
                    self.events.push(FromEngine::BuiltIn { name, hw_volume });
                }
            }
            Cmd::End(g) if g == self.gen => {
                if !self.slots.is_empty() {
                    eprintln!("lyrad: session {g} ended; closing {} stream(s)", self.slots.len());
                }
                self.slots.clear();
                self.events.clear();
                self.drop_devices();
            }
            Cmd::End(_) => {}
            Cmd::Msg(g, _) | Cmd::Open(g, ..) | Cmd::AddDevice(g, _) if g != self.gen => {}
            Cmd::AddDevice(_, d) => {
                if self.device(d.id).is_none() && self.devices.len() < MAX_DEVICES && d.id != 0 {
                    self.devices.push(*d);
                }
            }
            Cmd::Open(_, id, mut adapter, ring, clock) => {
                // Made for the layout the connection thread knew of. New
                // streams are spatial until choragusd says otherwise.
                let target = self.target_channels(true);
                if adapter.device_channels() != target && !adapter.set_device_channels(target as u8) {
                    return;
                }
                if self.is_open(id) || self.slots.len() >= MAX_STREAMS {
                    return;
                }
                // Made for the configured rate; the device may be at another
                // (it follows streams that start alone).
                let stream_rate = adapter.stream_rate();
                adapter.set_device_rate(stream_rate, self.rate);
                clock.publish(&Clock { state: STATE_PAUSED, frame: 0, heard_ns: 0, rate_ppm: self.rate_ppm, flush_epoch: 0, rate: stream_rate });
                self.slots.push(Slot {
                    id,
                    // Silent until choragusd sets its level, so a stream the
                    // user muted or turned down is never heard at full level.
                    gain: Gain::new(0.0, self.rate as f32, 20.0),
                    ring,
                    adapter,
                    clock,
                    stream_rate,
                    flush_epoch: 0,
                    playing: false,
                    started: false,
                    spatial: true,
                    drain: None,
                    underrun_frames: 0,
                    periods_since_report: 0,
                });
            }
            Cmd::Msg(_, m) => self.apply_msg(m),
        }
    }

    fn apply_msg(&mut self, m: ToEngine) {
        match m {
            ToEngine::Open { .. } | ToEngine::AddDevice { .. } => {} // made by the connection thread
            ToEngine::RemoveDevice { device } => {
                self.devices.retain(|d| d.id != device);
                if self.output == device && device != 0 {
                    self.want_output = Some(0);
                }
            }
            ToEngine::SetHwVolume { volume } => {
                self.hw_volume = Some(if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 0.0 });
                self.hw_volume_changed = true;
            }
            ToEngine::UseOutput { device } => {
                if device == 0 || self.device(device).is_some() {
                    self.want_output = Some(device);
                }
            }
            ToEngine::Close { stream } => self.slots.retain(|s| s.id != stream),
            ToEngine::Start { stream } => {
                // Alone: the device follows the stream's rate, so it plays
                // without resampling (and bit for bit, if nothing else
                // touches it). Joining others: it is resampled to theirs.
                let alone = !self.slots.iter().any(|s| s.playing && s.id != stream);
                let (rate, refused) = (self.rate, self.refused_rates.clone());
                if let Some(s) = self.slot(stream) {
                    s.playing = true;
                    s.started = true;
                    if alone && s.stream_rate != rate && !refused.contains(&s.stream_rate) {
                        self.want_rate = Some(s.stream_rate);
                    }
                }
            }
            ToEngine::Pause { stream } => {
                let ppm = self.rate_ppm;
                if let Some(s) = self.slot(stream) {
                    s.playing = false;
                    s.clock.publish(&Clock { state: STATE_PAUSED, frame: s.ring.consumed(), heard_ns: 0, rate_ppm: ppm, flush_epoch: s.flush_epoch, rate: s.stream_rate });
                }
            }
            ToEngine::Flush { stream } => {
                if let Some(s) = self.slot(stream) {
                    let frame = s.ring.discard();
                    s.adapter.reset();
                    s.drain = None;
                    s.flush_epoch = s.flush_epoch.wrapping_add(1);
                    self.events.push(FromEngine::Flushed { stream, frame });
                }
            }
            ToEngine::Drain { stream } => {
                if let Some(s) = self.slot(stream) {
                    s.drain = Some(None);
                }
            }
            ToEngine::SetGain { stream, db } => {
                if let Some(s) = self.slot(stream) {
                    // A non-finite or absurd level from the wire is clamped too.
                    let db = if db.is_finite() { db.clamp(-120.0, 12.0) } else { -120.0 };
                    let g = if db <= -120.0 { 0.0 } else { 10f32.powf(db / 20.0) };
                    // Nothing has heard it yet: no ramp to hear (a ramp from
                    // the old level would play a muted stream for 20 ms).
                    if s.started { s.gain.set_target(g) } else { s.gain.jump(g) }
                }
            }
            ToEngine::Reroute { .. } => {} // single sink in v1
            ToEngine::SetLayout { channels, .. } => {
                if layout(channels).is_some() && channels >= 2 {
                    self.want_channels = Some(channels);
                }
            }
            ToEngine::SetSpatial { on, .. } => {
                if self.spatial != on {
                    self.spatial = on;
                    self.virt.reset();
                    self.retarget();
                }
            }
            ToEngine::SetStreamSpatial { stream, on } => {
                if let Some(s) = self.slot(stream) {
                    s.spatial = on;
                }
                self.retarget();
            }
            ToEngine::SetBalance { balance, .. } => {
                let [l, r] = balance_gains(balance);
                self.balance[0].set_target(l);
                self.balance[1].set_target(r);
            }
        }
    }

    /// Mix one period into `mix` (interleaved, `period_frames × channels`).
    /// `device_delay_frames` is what the device still has queued (for `Drain`
    /// and the clock), and `now_ns` is `CLOCK_MONOTONIC` now: this period's
    /// first frame is heard `device_delay_frames` later.
    pub fn mix(&mut self, mix: &mut [f32], device_delay_frames: u64, now_ns: i64) {
        let start_ns = now_ns + (device_delay_frames as i128 * 1_000_000_000 / self.rate as i128) as i64;
        self.mix_at(mix, device_delay_frames, start_ns);
    }

    /// As [`Engine::mix`], with the time this period's first frame is heard
    /// given (from [`DeviceClock`], smoother than one reading of the delay).
    pub fn mix_at(&mut self, mix: &mut [f32], device_delay_frames: u64, start_ns: i64) {
        mix.iter_mut().for_each(|v| *v = 0.0);
        let virt = self.virtual_on();
        if virt {
            self.bed.iter_mut().for_each(|v| *v = 0.0);
        }
        let dev_rate = self.rate as f64;
        let ppm = self.rate_ppm;
        // Bit-perfect this period: exactly one stream sounding, at the device
        // rate and layout, at unity gain, outside virtual surround, with the
        // balance centred. Its samples are then summed onto zeros and
        // multiplied by exactly 1.0: unchanged.
        let sounding: Vec<&Slot> = self.slots.iter().filter(|s| s.playing).collect();
        let exact = match sounding.as_slice() {
            [s] => s.adapter.is_identity()
                && s.gain.settled() && s.gain.current() == 1.0
                && !(virt && s.adapter.device_channels() == BED_CHANNELS)
                && self.balance.iter().all(|b| b.settled() && b.current() == 1.0),
            _ => false,
        };
        self.bit_perfect = if exact { Some(sounding[0].id) } else { None };
        self.sounding = sounding.len();
        let drain_periods = (device_delay_frames as usize).div_ceil(self.period_frames) as u32 + 1;
        let report_every = (self.rate as usize / self.period_frames).max(1) as u32;
        for s in self.slots.iter_mut() {
            if !s.playing {
                continue;
            }
            // The clock: output frame k samples stream position x0 + k·ratio,
            // and is heard at start + k / device rate. Anchor on the first
            // whole stream frame at or after x0.
            let x0 = s.adapter.position(s.ring.consumed());
            // A spatial stream mixes into the bed, the rest straight to
            // the device (Pro and opted-out streams join after the
            // binaural stage, untouched by it).
            let into_bed = virt && s.adapter.device_channels() == BED_CHANNELS;
            let tmp = &mut self.tmp[..self.period_frames * s.adapter.device_channels()];
            let got = s.adapter.pull(&s.ring, tmp);
            if got > 0 {
                let frame = x0.max(0.0).ceil();
                let k = (frame - x0) / s.adapter.ratio();
                let heard_ns = start_ns + (k / dev_rate * 1e9).round() as i64;
                s.clock.publish(&Clock { state: STATE_PLAYING, frame: frame as u64, heard_ns, rate_ppm: ppm, flush_epoch: s.flush_epoch, rate: s.stream_rate });
            }
            let short = (self.period_frames - got) as u64;
            match s.drain {
                Some(None) if short > 0 || s.ring.readable() == 0 => s.drain = Some(Some(drain_periods)),
                Some(Some(0)) => {
                    self.events.push(FromEngine::Drained { stream: s.id });
                    s.drain = None;
                    s.playing = false;
                }
                Some(Some(ref mut left)) => *left -= 1,
                _ => s.underrun_frames += short,
            }
            s.periods_since_report += 1;
            if s.periods_since_report >= report_every {
                if s.underrun_frames > 0 {
                    self.events.push(FromEngine::Underrun { stream: s.id, frames: s.underrun_frames });
                    s.underrun_frames = 0;
                }
                s.periods_since_report = 0;
            }
            sanitize(tmp);
            s.gain.process_frames(tmp, s.adapter.device_channels());
            let dest: &mut [f32] = if into_bed { &mut self.bed } else { mix };
            for (m, t) in dest.iter_mut().zip(tmp.iter()) {
                *m += *t;
            }
        }
        if virt {
            self.virt.render_add(&self.bed, mix);
        }
        // The output's balance: left-side speakers (FL, SL, RL) take the
        // left gain, right-side ones (FR, SR, RR) the right; FC and LFE none.
        if self.channels >= 2 {
            let (lefts, rights): (&[usize], &[usize]) = match self.channels {
                6 => (&[0, 4], &[1, 5]),
                8 => (&[0, 4, 6], &[1, 5, 7]),
                _ => (&[0], &[1]),
            };
            for f in mix.chunks_exact_mut(self.channels) {
                let (l, r) = (self.balance[0].next(), self.balance[1].next());
                lefts.iter().for_each(|&i| f[i] *= l);
                rights.iter().for_each(|&i| f[i] *= r);
            }
        }
    }
}

/// Where lyrad listens, whom it trusts, and the device format.
#[derive(Clone)]
pub struct Config {
    pub socket: PathBuf,
    /// Peer uids allowed to connect. Empty = only lyrad's own uid (development).
    pub peers: Vec<u32>,
    pub rate: u32,
    pub channels: u32,
    pub period_frames: u32,
    pub nfrags: u32,
}

impl Config {
    /// From the environment (jaild passes only `ATRIUM_*` variables):
    /// `ATRIUM_LYRAD_SOCK` (default `/atrium/sockets/lyrad/lyrad.sock`) and
    /// `ATRIUM_LYRAD_PEERS`, a comma-separated list of user names or uids
    /// (default `_choragus`). A name that does not resolve is an error, so a
    /// missing system user fails the start instead of trusting nobody silently.
    pub fn from_env() -> io::Result<Config> {
        let socket = std::env::var("ATRIUM_LYRAD_SOCK").unwrap_or_else(|_| "/atrium/sockets/lyrad/lyrad.sock".into());
        let peers_s = std::env::var("ATRIUM_LYRAD_PEERS").unwrap_or_else(|_| "_choragus".into());
        Ok(Config { socket: socket.into(), peers: parse_peers(&peers_s)?, rate: 48_000, channels: 2, period_frames: 128, nfrags: 8 })
    }

    /// The output latency a new stream sees: the device queue plus one period.
    pub fn latency_ns(&self) -> u64 {
        (self.nfrags as u64 + 1) * self.period_frames as u64 * 1_000_000_000 / self.rate as u64
    }
}

/// Parse `name,uid,...` into uids.
pub fn parse_peers(s: &str) -> io::Result<Vec<u32>> {
    let mut out = Vec::new();
    for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let uid = match p.parse::<u32>() {
            Ok(u) => u,
            Err(_) => lyra_protocol::peer::uid_of(p)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no such user '{p}'")))?,
        };
        out.push(uid);
    }
    Ok(out)
}

/// Whether a peer uid may connect.
pub fn peer_allowed(uid: u32, peers: &[u32]) -> bool {
    if peers.is_empty() {
        // SAFETY: `getuid()` takes no arguments and cannot fail.
        uid == unsafe { libc::getuid() }
    } else {
        peers.contains(&uid)
    }
}

/// The current session's write side, shared by its connection thread (which
/// answers `Open` with a ring fd) and the event writer (engine events).
type Writer = Arc<Mutex<Option<(u64, UnixStream)>>>;

/// Make a ring for an `Open`, or `None` if its parameters are out of range.
#[allow(clippy::type_complexity)]
fn make_stream(cfg: &Config, rate: u32, channels: u8, ring_frames: u64) -> Option<(Box<Adapter>, Ring, std::os::fd::OwnedFd, ClockWriter, std::os::fd::OwnedFd)> {
    if !(wire::MIN_RATE..=wire::MAX_RATE).contains(&rate)
        || !ring_frames.is_power_of_two()
        || ring_frames > MAX_RING_FRAMES
    {
        return None;
    }
    let adapter = Adapter::new(rate, channels, cfg.rate, cfg.channels as u8)?;
    let (ring, fd) = Ring::create_anon(ring_frames, channels as u64, false).ok()?;
    let (clock, clock_fd) = clock::create().ok()?;
    Some((Box::new(adapter), ring, fd, clock, clock_fd))
}

/// The fill lyrad keeps in an external device's ring: 40 ms (enough for the
/// device's largest read) plus one period. More would only add delay.
pub fn device_target_fill(rate: u32, period: u32) -> u64 {
    rate as u64 / 25 + period as u64
}

impl ExtDevice {
    pub fn ring_frames(&self) -> u64 {
        self.ring.writable() + self.ring.readable()
    }
}

/// Make an external device for an `AddDevice`, or `None` if its format is
/// out of range.
#[allow(clippy::type_complexity)]
fn make_device(cfg: &Config, id: u32, rate: u32, channels: u8, initial_delay: u32)
    -> Option<(Box<ExtDevice>, std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    if id == 0 || !wire::DEVICE_RATES.contains(&rate) || !(1..=2).contains(&channels) {
        return None;
    }
    let ring_frames = device_target_fill(rate, cfg.period_frames).next_power_of_two();
    let (ring, ring_fd) = Ring::create_anon(ring_frames, channels as u64, true).ok()?;
    let (page, page_fd) = lyra_protocol::device::create().ok()?;
    let initial_delay = initial_delay.min(rate * wire::MAX_DEVICE_DELAY_S);
    Some((Box::new(ExtDevice { id, ring, page, rate, channels, initial_delay }), ring_fd, page_fd))
}

/// Serve one trusted connection as session `gen`.
fn serve_session(mut conn: UnixStream, gen: u64, cfg: Config, tx: mpsc::Sender<Cmd>, writer: Writer) {
    let _ = tx.send(Cmd::Begin(gen));
    if let Ok(w) = conn.try_clone() {
        *writer.lock().unwrap() = Some((gen, w));
    }
    loop {
        let msg: ToEngine = match wire::recv(&mut conn) {
            Ok(m) => m,
            Err(_) => break,
        };
        match msg {
            ToEngine::Open { stream, rate, channels, ring_frames } => {
                let reply = match make_stream(&cfg, rate, channels, ring_frames) {
                    Some((adapter, ring, fd, clock, clock_fd)) => {
                        let _ = tx.send(Cmd::Open(gen, stream, adapter, ring, clock));
                        Some((fd, clock_fd))
                    }
                    None => None,
                };
                let mut w = writer.lock().unwrap();
                let Some((g, w)) = w.as_mut() else { break };
                if *g != gen {
                    break; // a newer session took over
                }
                let ok = match reply {
                    Some((fd, clock_fd)) => wire::send(w, &FromEngine::Opened { stream, ring_frames, latency_ns: cfg.latency_ns() }).is_ok()
                        && crate::fdpass::send_fd(w.as_raw_fd(), fd.as_raw_fd()).is_ok()
                        && crate::fdpass::send_fd(w.as_raw_fd(), clock_fd.as_raw_fd()).is_ok(),
                    None => wire::send(w, &FromEngine::OpenFailed { stream }).is_ok(),
                };
                if !ok {
                    break;
                }
            }
            ToEngine::AddDevice { device, rate, channels, initial_delay_frames } => {
                let made = make_device(&cfg, device, rate, channels, initial_delay_frames);
                let mut w = writer.lock().unwrap();
                let Some((g, w)) = w.as_mut() else { break };
                if *g != gen {
                    break;
                }
                let ok = match made {
                    Some((dev, ring_fd, page_fd)) => {
                        let ring_frames = dev.ring_frames();
                        let _ = tx.send(Cmd::AddDevice(gen, dev));
                        wire::send(w, &FromEngine::DeviceAdded { device, ring_frames }).is_ok()
                            && crate::fdpass::send_fd(w.as_raw_fd(), ring_fd.as_raw_fd()).is_ok()
                            && crate::fdpass::send_fd(w.as_raw_fd(), page_fd.as_raw_fd()).is_ok()
                    }
                    None => wire::send(w, &FromEngine::DeviceFailed { device }).is_ok(),
                };
                if !ok {
                    break;
                }
            }
            other => {
                let _ = tx.send(Cmd::Msg(gen, other));
            }
        }
    }
    let _ = tx.send(Cmd::End(gen));
    let mut w = writer.lock().unwrap();
    if matches!(w.as_ref(), Some((g, _)) if *g == gen) {
        *w = None;
    }
}

/// Bind the socket and accept trusted peers forever (on its own thread).
pub fn listen(cfg: &Config, tx: mpsc::Sender<Cmd>, writer: Writer) -> io::Result<()> {
    // The supervisor's socket if it bound one for us (it may already hold
    // choragusd's connection in its backlog), else our own.
    let (listener, origin) = atrium_listen::listener(&cfg.socket)?;
    if origin == atrium_listen::Origin::Bound {
        // Group-connectable; the directory (owned _lyra, group _choragus, 0750)
        // and the peer-uid check below are what keep everyone else out.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cfg.socket, std::fs::Permissions::from_mode(0o660))?;
    }
    let cfg = cfg.clone();
    std::thread::spawn(move || {
        let mut gen = 0u64;
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let uid = match lyra_protocol::peer::peer_uid(conn.as_raw_fd()) {
                Ok(u) => u,
                Err(_) => continue,
            };
            if !peer_allowed(uid, &cfg.peers) {
                eprintln!("lyrad: refused a connection from uid {uid} (not a trusted peer)");
                continue; // dropping `conn` hangs up
            }
            gen += 1;
            eprintln!("lyrad: session {gen} from uid {uid}");
            let (tx, writer, cfg) = (tx.clone(), writer.clone(), cfg.clone());
            std::thread::spawn(move || serve_session(conn, gen, cfg, tx, writer));
        }
    });
    Ok(())
}

/// Send engine events to the current session, off the mix thread.
fn event_writer(rx: mpsc::Receiver<(u64, FromEngine)>, writer: Writer) {
    for (gen, ev) in rx {
        let mut w = writer.lock().unwrap();
        if let Some((g, s)) = w.as_mut() {
            if *g == gen {
                let _ = wire::send(s, &ev);
            }
        }
    }
}

/// `CLOCK_MONOTONIC` in ns.
pub fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid writable `libc::timespec`.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64
}

/// The device's clock, measured (architecture §4: measured, not guessed).
///
/// Each period lyrad knows how many frames it has written and how many the
/// device still holds (GETODELAY), so `written − delay` is the frame the
/// device is sounding now. (GETOPTR is no use: on FreeBSD it counts frames
/// taken into the device buffer, which runs ahead in bursts.) One reading is
/// rough: a device (or QEMU's HDA) moves its position in DMA-sized steps, and
/// a timeshare thread reads it late. So the clock is a least-squares line
/// through the readings of the last [`DeviceClock::WINDOW_NS`], in 50 ms
/// buckets: its slope is the device's real rate, and it says when a given
/// frame will be heard.
///
/// When the device ran dry (lyrad was late: the reading shows nothing
/// queued), it sat silent for a while, so every later frame is heard that
/// much later. The rate didn't change, so the line keeps its slope and
/// moves to the reading. Any other reading far off the line (a device
/// reset) starts the line again.
pub struct DeviceClock {
    nominal: f64,
    /// Finished buckets: (mean time ns, mean position frames), relative to `base`.
    buckets: std::collections::VecDeque<(f64, f64)>,
    /// The bucket being filled: sums and count.
    cur: (f64, f64, u32),
    cur_start: i64,
    base: (i64, i64),
    /// The fitted line: position = q0 + slope × (t − t0) (relative to `base`).
    fit: Option<(f64, f64, f64)>,
    last_report: i64,
    /// Times the line moved because the device ran dry.
    pub reanchors: u64,
}

impl DeviceClock {
    pub const WINDOW_NS: i64 = 20_000_000_000;
    const BUCKET_NS: i64 = 50_000_000;
    /// Fit span before the line is used for the time a frame is heard.
    const MIN_FIT_NS: f64 = 1e9;
    /// Fit span before a rate is reported.
    const MIN_RATE_NS: f64 = 5e9;
    /// A reading this far off the line (seconds) restarts it.
    const RESET_S: f64 = 0.030;
    /// Buckets that place the line (half a second).
    const RECENT_BUCKETS: usize = 10;

    pub fn new(nominal: u32) -> Self {
        DeviceClock { nominal: nominal as f64, buckets: Default::default(), cur: (0.0, 0.0, 0), cur_start: 0,
            base: (0, 0), fit: None, last_report: 0, reanchors: 0 }
    }

    fn restart(&mut self, now: i64, pos: i64) {
        self.buckets.clear();
        self.cur = (0.0, 0.0, 0);
        self.cur_start = now;
        self.base = (now, pos);
        self.fit = None;
    }

    fn refit(&mut self) {
        let n = self.buckets.len();
        if n < 3 {
            self.fit = None;
            return;
        }
        let (mt, mq) = self.buckets.iter().fold((0.0, 0.0), |(a, b), (t, q)| (a + t, b + q));
        let (mt, mq) = (mt / n as f64, mq / n as f64);
        let (mut sxx, mut sxy) = (0.0, 0.0);
        for (t, q) in &self.buckets {
            sxx += (t - mt) * (t - mt);
            sxy += (t - mt) * (q - mq);
        }
        if sxx <= 0.0 {
            return;
        }
        let slope = sxy / sxx;
        // A slope wildly off nominal is a bad window, not a device.
        if (slope * 1e9 / self.nominal - 1.0).abs() > 0.05 {
            self.fit = None;
            return;
        }
        // The slope from the whole window, the line's place from the last
        // half second: a shift (a dry spell, a start-up with a short read, a
        // device that changed its reported delay) is followed in half a
        // second instead of being averaged over the window.
        let k = n.min(Self::RECENT_BUCKETS);
        let (rt, rq) = self.buckets.iter().skip(n - k).fold((0.0, 0.0), |(a, b), (t, q)| (a + t, b + q));
        self.fit = Some((rt / k as f64, rq / k as f64, slope));
    }

    fn span_ns(&self) -> f64 {
        match (self.buckets.front(), self.buckets.back()) {
            (Some(a), Some(b)) => b.0 - a.0,
            _ => 0.0,
        }
    }

    /// Feed one reading: the device is sounding frame `pos` at `now`;
    /// `starved`: it had nothing queued (it ran dry, or was about to).
    pub fn sample(&mut self, now: i64, pos: u64, starved: bool) {
        if pos == 0 {
            // Nothing heard yet: the start-up wait isn't the device's pace.
            return;
        }
        let pos = pos as i64;
        if self.cur.2 == 0 && self.buckets.is_empty() {
            self.restart(now, pos);
        }
        let (t, mut q) = ((now - self.base.0) as f64, (pos - self.base.1) as f64);
        if let Some((t0, q0, slope)) = self.fit {
            let behind = q - (q0 + slope * (t - t0));
            if starved && behind < 0.0 {
                // Silent for `behind` frames: move the line, keep its slope.
                self.base.1 += behind.round() as i64;
                self.reanchors += 1;
                q = (pos - self.base.1) as f64;
            } else if (behind / self.nominal).abs() > Self::RESET_S || q < 0.0 {
                self.restart(now, pos);
                return self.sample(now, pos as u64, starved);
            }
        }
        self.cur.0 += t;
        self.cur.1 += q;
        self.cur.2 += 1;
        if now - self.cur_start >= Self::BUCKET_NS {
            let c = self.cur.2 as f64;
            self.buckets.push_back((self.cur.0 / c, self.cur.1 / c));
            self.cur = (0.0, 0.0, 0);
            self.cur_start = now;
            let oldest = t - Self::WINDOW_NS as f64;
            while self.buckets.front().is_some_and(|b| b.0 < oldest) {
                self.buckets.pop_front();
            }
            self.refit();
        }
    }

    /// When frame `pos` (counted as in [`DeviceClock::sample`]) is heard, on
    /// `CLOCK_MONOTONIC`, once the line is long enough to trust.
    pub fn heard_at(&self, pos: u64) -> Option<i64> {
        let (t0, q0, slope) = self.fit?;
        let span = self.span_ns();
        if span < Self::MIN_FIT_NS {
            return None;
        }
        // Until the line spans enough to measure the rate, take the nominal
        // one (a real device is within a few hundred ppm of it; a short fit
        // over a start-up can be off by percents).
        let slope = if span < Self::MIN_RATE_NS { self.nominal / 1e9 } else { slope };
        let q = (pos as i64 - self.base.1) as f64;
        Some(self.base.0 + (t0 + (q - q0) / slope).round() as i64)
    }

    /// The device's rate off nominal in parts per million (clamped to
    /// ±1000), about once a second, once the line spans a few seconds.
    pub fn rate_ppm(&mut self, now: i64) -> Option<i32> {
        let (_, _, slope) = self.fit?;
        if self.span_ns() < Self::MIN_RATE_NS || now - self.last_report < 1_000_000_000 {
            return None;
        }
        self.last_report = now;
        let ppm = (slope * 1e9 / self.nominal - 1.0) * 1e6;
        Some(ppm.clamp(-1000.0, 1000.0).round() as i32)
    }
}

/// Development outputs shared by both backends.
struct DevIo<'a> {
    dump: Option<&'a mut std::fs::File>,
    poslog: Option<&'a mut std::io::BufWriter<std::fs::File>>,
    /// Frames in the dump so far (all outputs), so the poslog's positions
    /// are dump frame indices on every output.
    dumped: u64,
}

fn sleep_ns(ns: i64) {
    if ns > 0 {
        std::thread::sleep(std::time::Duration::from_nanos(ns as u64));
    }
}

/// Mix for the current external device until the output changes or the
/// device goes (lyra-external-device.md §3). The device paces: lyrad keeps
/// its ring at [`device_target_fill`]. A device that is stopped, or has read
/// nothing for a second, gets no samples: lyrad then paces itself on
/// `CLOCK_MONOTONIC`, so streams and their clocks keep moving.
fn run_external(engine: &mut Engine, rx: &mpsc::Receiver<Cmd>, ev_tx: &mpsc::Sender<(u64, FromEngine)>, cfg: &Config, io: &mut DevIo) {
    let id = engine.output;
    let Some(d) = engine.device(id) else { return };
    let (rate, ch, initial_delay) = (d.rate, d.channels as usize, d.initial_delay);
    eprintln!("lyrad: mixing for external device {id} ({rate} Hz, {ch} ch)");
    engine.set_rate(rate);
    engine.set_channels(ch);
    let _ = ev_tx.send((engine.session(), FromEngine::Layout { channels: ch as u8 }));
    let period = cfg.period_frames as u64;
    let target = device_target_fill(rate, cfg.period_frames);
    let period_ns = (period as i128 * 1_000_000_000 / rate as i128) as i64;
    let frames_ns = |f: u64| (f as i128 * 1_000_000_000 / rate as i128) as i64;
    let max_delay = rate * wire::MAX_DEVICE_DELAY_S;
    let mut mix = vec![0.0f32; period as usize * ch];
    let mut out16 = vec![0i16; mix.len()];
    let mut clock = DeviceClock::new(rate);
    let mut next = monotonic_ns();
    let mut last_underruns: Option<u32> = None;
    let mut starved_until = 0i64;
    let mut last_consumed = 0u64;
    let mut progress_at = monotonic_ns();
    let mut stalled = false;
    let mut warned_delay = false;
    loop {
        while let Ok(c) = rx.try_recv() {
            engine.apply(c);
        }
        if engine.want_output.is_some_and(|o| o != id) {
            return;
        }
        engine.want_output = None;
        if engine.want_channels.take().is_some() {
            // The device's channel count is the device's: answer with it.
            let _ = ev_tx.send((engine.session(), FromEngine::Layout { channels: ch as u8 }));
        }
        let Some(d) = engine.device(id) else {
            eprintln!("lyrad: external device {id} went away");
            engine.want_output = Some(0);
            return;
        };
        let page = d.page.read();
        let now = monotonic_ns();
        let consumed = d.ring.peer_consumed().max(last_consumed);
        if consumed > last_consumed {
            last_consumed = consumed;
            progress_at = now;
            if stalled {
                eprintln!("lyrad: external device {id} reads again");
                stalled = false;
            }
        }
        let queued = d.ring.readable();
        let streaming = page.is_some_and(|p| p.state == STATE_STREAMING);
        if streaming && !stalled && queued >= target && now - progress_at > 1_000_000_000 {
            eprintln!("lyrad: external device {id} read nothing for a second; pacing on our own clock");
            stalled = true;
        }
        let feeding = streaming && !stalled;
        if feeding && queued + period > target {
            // Wait for the device to make room, the time the surplus takes.
            sleep_ns(frames_ns(queued + period - target).clamp(200_000, 20_000_000));
            continue;
        }
        if feeding {
            next = now + period_ns;
        } else if !engine.has_active_streams() && io.dump.is_none() && io.poslog.is_none() {
            if let Ok(c) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                engine.apply(c);
            }
            let gen = engine.session();
            for ev in engine.take_events() {
                let _ = ev_tx.send((gen, ev));
            }
            next = monotonic_ns() + period_ns;
            continue;
        } else {
            sleep_ns(next - now);
            next = next.max(now) + period_ns;
        }
        if let Some(p) = page.filter(|p| p.rate != 0 && p.delay_frames > max_delay) {
            if !warned_delay {
                eprintln!("lyrad: external device {id} reports {} frames of delay; clamped to {max_delay}", p.delay_frames);
                warned_delay = true;
            }
        }
        let heard = device_heard(now, page, consumed, initial_delay, max_delay, rate);
        let delay = consumed - heard;
        let underruns = page.map_or(0, |p| p.underruns);
        // A short read shows on the line only from the device's next read,
        // so a re-anchor stays allowed for a while after the count moves.
        if last_underruns.is_some_and(|l| l != underruns) {
            starved_until = now + STARVED_HOLD_NS;
        }
        last_underruns = Some(underruns);
        let starved = now < starved_until;
        let written = d.ring.written();
        let start = if feeding {
            clock.sample(now, heard, starved);
            if let Some(ppm) = clock.rate_ppm(now) {
                engine.rate_ppm = ppm;
            }
            clock.heard_at(written).unwrap_or(now + frames_ns(queued + delay))
        } else {
            now
        };
        engine.mix_at(&mut mix, queued + delay, start);
        let gen = engine.session();
        for ev in engine.take_events() {
            let _ = ev_tx.send((gen, ev));
        }
        if !feeding {
            continue;
        }
        for v in mix.iter_mut() {
            *v = v.clamp(-1.0, 1.0);
        }
        let Some(d) = engine.device(id) else { continue };
        let ring_base = io.dumped - d.ring.written().min(io.dumped);
        let put = d.ring.write(&mix);
        io.dumped += put;
        if let Some(f) = io.dump.as_mut() {
            use std::io::Write;
            for (o, m) in out16.iter_mut().zip(&mix) {
                *o = (m * 32767.0) as i16;
            }
            let n = (put as usize * ch).min(out16.len());
            // SAFETY: `out16[..n]` is initialized `i16` memory, so reinterpreting `n * 2` bytes as `[u8]` is aligned and in-bounds.
            let bytes = unsafe { std::slice::from_raw_parts(out16.as_ptr() as *const u8, n * 2) };
            let _ = f.write_all(bytes);
        }
        if let Some(w) = io.poslog.as_mut() {
            // Columns as for the OSS device, so `written − delay` is the
            // frame heard now: here `consumed − delay`.
            use std::io::Write;
            // Ring counts, moved to the dump's frame index.
            let c = consumed + ring_base;
            let _ = writeln!(w, "{now} {c} {c} {delay}");
            if written % (rate as u64) < period {
                let _ = w.flush();
            }
        }
    }
}

/// How long after an external device's underrun count moves the clock may
/// re-anchor (a few of the device's reads).
const STARVED_HOLD_NS: i64 = 50_000_000;

/// A page older than this is not counted down (the device stopped writing it).
const MAX_PAGE_AGE_NS: i64 = 50_000_000;

/// The frame an external device's listener hears at `now`, at most
/// `consumed` (the ring's count of frames the device has taken). The page's
/// delay is counted down at the device rate from the time it was true, and
/// taken from the read it follows (`page.consumed`) when the page says so;
/// otherwise it is taken as current. Nothing heard yet reads as 0.
pub fn device_heard(now: i64, page: Option<DeviceState>, consumed: u64, initial_delay: u32, max_delay: u32, rate: u32) -> u64 {
    let Some(p) = page.filter(|p| p.rate != 0) else {
        return consumed.saturating_sub(initial_delay as u64);
    };
    let delay = p.delay_frames.min(max_delay) as i64;
    let age = now - p.at_ns as i64;
    let heard = if p.at_ns != 0 && (0..=MAX_PAGE_AGE_NS).contains(&age) && p.consumed <= consumed {
        p.consumed as i64 - delay + (age as i128 * rate as i128 / 1_000_000_000) as i64
    } else {
        consumed as i64 - delay
    };
    heard.clamp(0, consumed as i64) as u64
}

/// The service: listen, then mix to the device forever, reopening it if it goes.
pub fn run(cfg: Config) -> ! {
    let (tx, rx) = mpsc::channel::<Cmd>();
    let writer: Writer = Arc::new(Mutex::new(None));
    if let Err(e) = listen(&cfg, tx, writer.clone()) {
        eprintln!("lyrad: bind {}: {e}", cfg.socket.display());
        std::process::exit(1);
    }
    let (ev_tx, ev_rx) = mpsc::channel::<(u64, FromEngine)>();
    {
        let writer = writer.clone();
        std::thread::spawn(move || event_writer(ev_rx, writer));
    }
    eprintln!("lyrad: serving on {} (trusted peers: {:?})", cfg.socket.display(), cfg.peers);
    let period_us = cfg.period_frames as u64 * 1_000_000 / cfg.rate as u64;
    let mut lane = match crate::lane::self_sponsor(1000, period_us) {
        Ok(fd) => { eprintln!("lyrad: mix thread on the deadline lane"); Some(fd) }
        Err(e) => { eprintln!("lyrad: no deadline lane ({e}); mixing on timeshare"); None }
    };
    let mut engine = Engine::new(cfg.rate, cfg.channels as usize, cfg.period_frames as usize);
    let mut mix = Vec::new();
    let mut out = Vec::new();
    // The device's channel count: 2 until choragusd sets the output's layout.
    let mut channels = cfg.channels;
    // Development: LYRA_DUMP=<file> writes the exact i16 stereo sent to the
    // device, for offline spectral checks (jaild passes no such variable).
    // Appended, so a restarted lyrad keeps what the last one wrote.
    let mut dump = std::env::var("LYRA_DUMP").ok()
        .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
    // Development: LYRA_POSLOG=<file> logs, each period, CLOCK_MONOTONIC, the
    // device's consumed frames (GETOPTR), the frames written so far (the
    // dump's frame index) and GETODELAY: the clock test's truth (§8 check 6).
    let mut poslog = std::env::var("LYRA_POSLOG").ok()
        .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok())
        .map(std::io::BufWriter::new);
    let mut written: u64 = 0;
    // The built-in device's rate: the configured one until a stream that
    // starts alone asks for its own (Engine::want_rate).
    let mut dev_rate = cfg.rate;
    let mut bit_perfect: Option<u32> = None;
    loop {
        if let Some(o) = engine.want_output.take() {
            if o != engine.output {
                eprintln!("lyrad: output {} -> {o}", engine.output);
            }
            engine.output = if o == 0 || engine.device(o).is_some() { o } else { 0 };
            let _ = ev_tx.send((engine.session(), FromEngine::OutputInUse { device: engine.output }));
        }
        if engine.output != 0 {
            let mut io = DevIo { dump: dump.as_mut(), poslog: poslog.as_mut(), dumped: written };
            run_external(&mut engine, &rx, &ev_tx, &cfg, &mut io);
            written = io.dumped;
            continue;
        }
        if let Some(r) = engine.want_rate.take() {
            if r != dev_rate {
                eprintln!("lyrad: device rate {dev_rate} -> {r} Hz (a stream started alone at {r})");
                dev_rate = r;
            }
        }
        engine.set_rate(dev_rate);
        let period = engine.period_frames() as u32;
        // Ask for 32 bits: a bit-perfect device answers with its own depth
        // (S16, S24 or S32), a converting one keeps 24 bits of the mix.
        let sink = match OssSink::open_as(dev_rate, channels, period, cfg.nfrags, crate::oss::Format::S32) {
            Ok(s) => s,
            Err(e) if dev_rate != cfg.rate && e.kind() == io::ErrorKind::InvalidInput => {
                // The device can't run at the stream's rate: back to the
                // configured one (the stream is resampled), and never ask again.
                eprintln!("lyrad: the device refused {dev_rate} Hz ({e}); back to {} Hz", cfg.rate);
                engine.refused_rates.push(dev_rate);
                dev_rate = cfg.rate;
                continue;
            }
            Err(e) if channels != engine.channels() as u32 => {
                // The device refused the new layout: back to the one it had.
                eprintln!("lyrad: the device refused {channels} channels ({e}); staying at {}", engine.channels());
                channels = engine.channels() as u32;
                let _ = ev_tx.send((engine.session(), FromEngine::Layout { channels: channels as u8 }));
                continue;
            }
            Err(e) => {
                eprintln!("lyrad: no OSS device ({e}); retrying in 2 s");
                // Keep the session state current while there is no device.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
                    if let Ok(c) = rx.recv_timeout(left) { engine.apply(c); }
                    if engine.want_output.is_some() { break; }
                }
                continue;
            }
        };
        // The dump's frames from here on are at the mix rate: checks that read
        // the dump split it at these lines.
        eprintln!("lyrad: OSS device open ({} Hz, {} ch, {:?}); mixing at {dev_rate} Hz from dump frame {written}", sink.rate_hz(), sink.channels(), sink.format());
        // The card, and its own master level if it has one: choragusd decides
        // where the volume goes (lyra-hires.md §5) and keeps it per card.
        let hw = crate::oss::HwVolume::open();
        let name = sink.card_name().unwrap_or_default();
        eprintln!("lyrad: card \"{name}\", {}", if hw.is_some() { "with its own volume control" } else { "no volume control of its own" });
        engine.set_builtin(name, hw.is_some());
        engine.hw_volume_changed = true;
        engine.set_channels(channels as usize);
        mix.resize(period as usize * channels as usize, 0.0);
        out.resize(mix.len(), 0);
        let _ = ev_tx.send((engine.session(), FromEngine::Layout { channels: channels as u8 }));
        let mut clock = DeviceClock::new(dev_rate);
        let can_idle_suspend = dump.is_none() && poslog.is_none();
        let idle_limit = (dev_rate as u64 * 2 / period.max(1) as u64).max(1);
        let mut idle_periods: u64 = 0;
        let mut enter_idle = false;
        loop {
            while let Ok(c) = rx.try_recv() {
                engine.apply(c);
            }
            if engine.want_output.is_some_and(|o| o != 0) {
                // Closing the OSS device: the next output is an external one.
                break;
            }
            engine.want_output = engine.want_output.filter(|&o| o != 0);
            if engine.hw_volume_changed {
                engine.hw_volume_changed = false;
                if let (Some(h), Some(v)) = (hw.as_ref(), engine.hw_volume) {
                    if let Err(e) = h.set(v) {
                        eprintln!("lyrad: setting the device's volume: {e}");
                    }
                }
            }
            if engine.want_rate.is_some_and(|r| r != dev_rate) {
                // Reopen at the rate of the stream that started alone. Nothing
                // else is playing, so the gap is before its first frame.
                break;
            }
            engine.want_rate = None;
            if let Some(w) = engine.want_channels.take() {
                if w as u32 != channels {
                    eprintln!("lyrad: output layout {channels} -> {w} channels; reopening the device");
                    channels = w as u32;
                    break;
                }
                // Already so: still answer, so choragusd knows.
                let _ = ev_tx.send((engine.session(), FromEngine::Layout { channels: w }));
            }
            if can_idle_suspend && !engine.has_active_streams() && engine.sounding() == 0 {
                idle_periods += 1;
                if idle_periods >= idle_limit {
                    let gen = engine.session();
                    for ev in engine.take_events() {
                        let _ = ev_tx.send((gen, ev));
                    }
                    eprintln!("lyrad: OSS device idle; suspending until audio resumes");
                    enter_idle = true;
                    break;
                }
            } else {
                idle_periods = 0;
            }
            let delay = sink.delay_frames().unwrap_or(0);
            let now = monotonic_ns();
            // The frame the device is sounding now (see DeviceClock).
            clock.sample(now, written.saturating_sub(delay), delay == 0 && written > 0);
            if let Some(ppm) = clock.rate_ppm(now) {
                engine.rate_ppm = ppm;
                // Once a second, with the rate: did the device run dry?
                // (Each time is a gap heard by everyone, and moves the clock.)
                if let Ok(n) = sink.play_underruns() {
                    if n > 0 {
                        eprintln!("lyrad: the device ran dry {n} times in the last second (clock moved {} times so far)", clock.reanchors);
                    }
                }
            }
            if let Ok(played) = sink.played_frames() {
                if let Some(w) = poslog.as_mut() {
                    use std::io::Write;
                    let _ = writeln!(w, "{now} {played} {written} {delay}");
                    if written % (dev_rate as u64) < period as u64 {
                        let _ = w.flush();
                    }
                }
            }
            // This period's first frame is frame `written`.
            let start = clock.heard_at(written)
                .unwrap_or(now + (delay as i128 * 1_000_000_000 / dev_rate as i128) as i64);
            engine.mix_at(&mut mix, delay, start);
            // Logged while something sounds (silence is neither).
            if engine.sounding() > 0 && engine.bit_perfect() != bit_perfect {
                bit_perfect = engine.bit_perfect();
                match bit_perfect {
                    Some(id) => eprintln!("lyrad: bit-perfect: stream {id} at {dev_rate} Hz, {:?}", sink.format()),
                    None => eprintln!("lyrad: mixing at {dev_rate} Hz, {:?}", sink.format()),
                }
            }
            let gen = engine.session();
            for ev in engine.take_events() {
                let _ = ev_tx.send((gen, ev));
            }
            // The dump stays 16-bit (the checks read it so), quantized the
            // same way as the device's samples.
            for (o, m) in out.iter_mut().zip(&mix) {
                *o = crate::oss::quantize(*m, 16) as i16;
            }
            if let Some(f) = dump.as_mut() {
                use std::io::Write;
                // SAFETY: `out` is a valid initialized `[i16]` slice, so reinterpreting its `out.len() * 2` bytes as `[u8]` is aligned and in-bounds.
                let bytes = unsafe { std::slice::from_raw_parts(out.as_ptr() as *const u8, out.len() * 2) };
                let _ = f.write_all(bytes);
            }
            written += period as u64;
            if let Err(e) = sink.write_f32(&mix) {
                eprintln!("lyrad: device write failed ({e}); reopening");
                break;
            }
        }
        if enter_idle {
            drop(hw);
            drop(sink);
            drop(lane.take());
            while let Ok(c) = rx.recv() {
                engine.apply(c);
                let gen = engine.session();
                for ev in engine.take_events() {
                    let _ = ev_tx.send((gen, ev));
                }
                if engine.has_active_streams()
                    || engine.want_output.is_some_and(|o| o != 0)
                    || engine.hw_volume_changed
                    || engine.want_channels.is_some()
                {
                    break;
                }
            }
            lane = crate::lane::self_sponsor(1000, period_us).ok();
            let _ = &lane;
        }
    }
}

#[cfg(test)]
mod tests {

    /// A device at `ppm` off 48 kHz whose position moves in 10 ms DMA steps,
    /// read each 128-frame period by a thread up to 2 ms late.
    fn bursty(ppm: f64, secs: f64, mut each: impl FnMut(i64, u64, u64)) {
        let rate = 48_000.0 * (1.0 + ppm / 1e6);
        let mut seed = 12345u64;
        let mut written = 0u64;
        let mut t = 1_000_000_000.0f64;
        while t < 1e9 + secs * 1e9 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let late = (seed >> 40) as f64 / (1u64 << 24) as f64 * 2e6;
            let now = t + late;
            let true_pos = (now - 1e9) / 1e9 * rate;
            let stepped = (true_pos / 480.0).floor() * 480.0;
            each(now as i64, stepped as u64, written);
            written += 128;
            t += 128.0 / rate * 1e9;
        }
    }

    #[test]
    fn the_device_clock_smooths_a_bursty_device_and_finds_its_rate() {
        for ppm in [-950.0, 0.0, 300.0] {
            let mut c = DeviceClock::new(48_000);
            let mut worst = 0.0f64;
            let mut last_ppm = None;
            let rate = 48_000.0 * (1.0 + ppm / 1e6);
            bursty(ppm, 30.0, |now, pos, _| {
                c.sample(now, pos, false);
                if let Some(p) = c.rate_ppm(now) { last_ppm = Some(p); }
                // Once the rate is measured (5 s): when is the frame 100 ms
                // ahead heard? (Before, the nominal rate stands in.)
                if now > 7_000_000_000 {
                    let f = pos + 4800;
                    // The true time (the position is floored to 480-frame steps,
                    // so the true line runs half a step above the steps).
                    let truth = 1e9 + (f as f64 + 240.0) / rate * 1e9;
                    let got = c.heard_at(f).expect("fitted") as f64;
                    worst = worst.max((got - truth).abs());
                }
            });
            assert!(worst < 0.5e6, "{ppm} ppm: worst error {:.2} ms", worst / 1e6);
            let p = last_ppm.expect("a rate") as f64;
            assert!((p - ppm).abs() <= 20.0, "{ppm} ppm measured as {p}");
        }
    }

    #[test]
    fn the_device_clock_starts_again_after_a_stall() {
        let mut c = DeviceClock::new(48_000);
        let mut t = 0i64;
        let mut pos = 0u64;
        for _ in 0..2000 {
            c.sample(t, pos, false);
            t += 2_666_667;
            pos += 128;
        }
        let before = c.heard_at(pos).unwrap();
        assert!((before - t).abs() < 100_000);
        // The device stalls for 200 ms (an underrun), then plays on.
        t += 200_000_000;
        for _ in 0..2000 {
            c.sample(t, pos, false);
            t += 2_666_667;
            pos += 128;
        }
        assert!((c.heard_at(pos).unwrap() - t).abs() < 100_000, "the line follows the stall");
    }

    #[test]
    fn when_the_device_runs_dry_the_line_moves_and_keeps_its_rate() {
        let mut c = DeviceClock::new(48_000);
        // A device 500 ppm slow.
        let step = (128.0 / (48_000.0 * (1.0 - 500e-6)) * 1e9) as i64;
        let (mut t, mut pos) = (0i64, 0u64);
        for _ in 0..4000 {
            c.sample(t, pos, false);
            t += step;
            pos += 128;
        }
        // It runs dry for 12 ms (less than the restart threshold): lyrad
        // sees nothing queued.
        t += 12_000_000;
        c.sample(t, pos, true);
        assert_eq!(c.reanchors, 1);
        // At once, not after a refit, the line says the next frames come 12 ms later.
        let got = c.heard_at(pos + 4800).unwrap();
        let want = t + (4800.0 / (48_000.0 * (1.0 - 500e-6)) * 1e9) as i64;
        assert!((got - want).abs() < 200_000, "{} ms off", (got - want) as f64 / 1e6);
        for _ in 0..4000 {
            t += step;
            pos += 128;
            c.sample(t, pos, false);
        }
        let p = c.rate_ppm(t + 2_000_000_000).unwrap();
        assert!((p + 500).abs() <= 1, "{p}");
    }

    use super::*;

    /// A named ring pair (named shm works on the Linux host; anonymous is
    /// FreeBSD-only).
    fn ring_pair(tag: &str, frames: u64, ch: u64) -> (Ring, Ring) {
        let name = format!("/lyra-test-{tag}-{}", std::process::id());
        let p = Ring::create(&name, frames, ch).unwrap();
        let c = Ring::open(&name, false).unwrap();
        (p, c)
    }

    fn writer() -> ClockWriter {
        clock::create().unwrap().0
    }

    /// Opened and at 0 dB, not started.
    fn open_paused(e: &mut Engine, gen: u64, id: u32, rate: u32, ch: u8, ring: Ring) {
        e.apply(Cmd::Open(gen, id, Box::new(Adapter::new(rate, ch, 48_000, 2).unwrap()), ring, writer()));
        e.apply(Cmd::Msg(gen, ToEngine::SetGain { stream: id, db: 0.0 }));
    }

    fn open(e: &mut Engine, gen: u64, id: u32, rate: u32, ch: u8, ring: Ring) {
        e.apply(Cmd::Open(gen, id, Box::new(Adapter::new(rate, ch, 48_000, 2).unwrap()), ring, writer()));
        // choragusd sets every new stream's level before the app can start it.
        e.apply(Cmd::Msg(gen, ToEngine::SetGain { stream: id, db: 0.0 }));
        e.apply(Cmd::Msg(gen, ToEngine::Start { stream: id }));
    }

    #[test]
    fn the_device_delay_counts_down_from_when_it_was_true() {
        let p = |delay, at_ns, consumed| Some(DeviceState { state: STATE_STREAMING, delay_frames: delay, underruns: 0, rate: 48_000, at_ns, consumed });
        let max = 48_000;
        // No page yet: the announced delay.
        assert_eq!(device_heard(0, None, 10_000, 7_200, max, 48_000), 2_800);
        // An untimed page is taken as current.
        assert_eq!(device_heard(5, p(7_456, 0, 0), 10_000, 7_200, max, 48_000), 2_544);
        // Timed: 1 ms (48 frames) after it was written, against the read it follows,
        // even though the device has since read another chunk.
        assert_eq!(device_heard(3_000_000, p(7_456, 2_000_000, 10_000), 10_256, 7_200, max, 48_000), 2_592);
        // Too old, or claiming frames the ring hasn't given: taken as current.
        assert_eq!(device_heard(200_000_000, p(7_456, 2_000_000, 10_000), 10_000, 7_200, max, 48_000), 2_544);
        assert_eq!(device_heard(3_000_000, p(7_456, 2_000_000, 99_999), 10_000, 7_200, max, 48_000), 2_544);
        // Clamped: never more delay than a second, never past what was taken, never negative.
        assert_eq!(device_heard(5, p(u32::MAX, 0, 0), 100_000, 7_200, max, 48_000), 52_000);
        assert_eq!(device_heard(40_000_000, p(0, 1, 10_000), 10_000, 7_200, max, 48_000), 10_000);
        assert_eq!(device_heard(5, p(7_456, 0, 0), 1_000, 7_200, max, 48_000), 0);
    }

    /// lyra-external-device.md E1: a fake device reads lyrad's ring on its
    /// own clock and reports a 150 ms delay (kept current as its queue
    /// drains). A click the app writes at 2 s is heard when the app's clock
    /// page, read a second earlier, said it would be.
    #[test]
    fn an_external_device_plays_and_the_clock_includes_its_delay() {
        use lyra_protocol::clock::ClockReader;
        use lyra_protocol::device::DeviceWriter;
        const RATE: u64 = 48_000;
        const D: u64 = 7_200;
        const N: u64 = 96_000;
        let name = format!("/lyra-test-extdev-{}", std::process::id());
        let dev_ring = Ring::create(&name, 4096, 2).unwrap();
        let (page, page_fd) = lyra_protocol::device::create().unwrap();
        let mut e = Engine::new(48_000, 2, 128);
        e.apply(Cmd::Begin(1));
        e.apply(Cmd::AddDevice(1, Box::new(ExtDevice { id: 5, ring: dev_ring, page, rate: 48_000, channels: 2, initial_delay: D as u32 })));
        let (p, c) = ring_pair("extdev-stream", 16384, 2);
        let (cw, cfd) = clock::create().unwrap();
        e.apply(Cmd::Open(1, 1, Box::new(Adapter::new(48_000, 2, 48_000, 2).unwrap()), c, cw));
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 1, db: 0.0 }));
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        e.apply(Cmd::Msg(1, ToEngine::UseOutput { device: 5 }));
        e.output = 5;
        e.want_output = None;
        let reader = ClockReader::from_fd(cfd).unwrap();
        let (tx, rx) = mpsc::channel();
        let (heard_tx, heard_rx) = mpsc::channel();
        let cfg = Config { socket: "/nonexistent".into(), peers: vec![], rate: 48_000, channels: 2, period_frames: 128, nfrags: 8 };
        let mix = std::thread::spawn(move || {
            let (ev_tx, _ev_rx) = mpsc::channel();
            let mut io = DevIo { dump: None, poslog: None, dumped: 0 };
            run_external(&mut e, &rx, &ev_tx, &cfg, &mut io);
            e.output
        });
        // The app: silence with one click at stream frame N.
        let app = std::thread::spawn(move || {
            let mut f = 0u64;
            let mut buf = vec![0.0f32; 256];
            while f < N + 48_000 {
                if p.writable() >= 128 {
                    for (i, v) in buf.iter_mut().enumerate() {
                        *v = if f + (i as u64 / 2) == N { 0.9 } else { 0.0 };
                    }
                    p.write(&buf);
                    f += 128;
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(500));
                }
            }
        });
        // The device: reads 256 frames every 256 frames' time, and plays each
        // chunk out over the next 256 frames' time, D frames later.
        let dev = std::thread::spawn(move || {
            let ring = Ring::open(&name, false).unwrap();
            let w = DeviceWriter::from_fd(page_fd).unwrap();
            let t0 = monotonic_ns();
            let mut buf = vec![0.0f32; 512];
            let mut k = 0u64;
            let mut underruns = 0u32;
            while monotonic_ns() - t0 < 3_500_000_000 {
                let now = monotonic_ns();
                let tk = t0 + (k * 256 * 1_000_000_000 / RATE) as i64;
                if now >= tk {
                    let got = ring.read(&mut buf);
                    if got < 256 {
                        underruns += 1;
                    }
                    if let Some(j) = (0..got as usize).find(|&j| buf[j * 2] > 0.5) {
                        let _ = heard_tx.send(tk + ((D + j as u64) * 1_000_000_000 / RATE) as i64);
                    }
                    k += 1;
                    // After each read: at tk the listener hears the frame D
                    // before this chunk, so the delay is D plus the chunk.
                    w.publish(&DeviceState { state: STATE_STREAMING, delay_frames: (D + got) as u32, underruns, rate: 48_000,
                        at_ns: tk as u64, consumed: ring.consumed() });
                }
                std::thread::sleep(std::time::Duration::from_micros(300));
            }
        });
        // A second before the click: when does the clock page say it is heard?
        std::thread::sleep(std::time::Duration::from_millis(1600));
        let ck = reader.read();
        assert_eq!(ck.state, STATE_PLAYING);
        let predicted = ck.heard_at(N);
        let heard = heard_rx.recv_timeout(std::time::Duration::from_secs(3)).expect("the click reached the device");
        let err_ms = (predicted - heard) as f64 / 1e6;
        eprintln!("external device: predicted minus heard {err_ms:.3} ms");
        assert!(err_ms.abs() < 1.0, "predicted minus heard {err_ms:.3} ms");
        dev.join().unwrap();
        app.join().unwrap();
        tx.send(Cmd::Msg(1, ToEngine::RemoveDevice { device: 5 })).unwrap();
        assert_eq!(mix.join().unwrap(), 5, "left the device loop when the device went");
    }

    #[test]
    fn a_device_at_another_rate_resamples_every_stream_to_it() {
        let (p, c) = ring_pair("rate-switch", 32768, 2);
        let mut e = Engine::new(48_000, 2, 128);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 1, 48_000, 2, c);
        p.write(&vec![0.1f32; 2 * 30_000]);
        e.set_rate(44_100);
        let mut mix = vec![0.0f32; 256];
        for _ in 0..100 {
            e.mix_at(&mut mix, 0, 0);
        }
        // 12,800 device frames at 44.1 kHz take 12,800 × 48/44.1 stream frames.
        let want = (12_800.0 * 48_000.0 / 44_100.0) as i64;
        let used = 30_000 - p.readable() as i64;
        assert!((used - want).abs() <= 3, "used {used} stream frames, want about {want}");
        assert!(mix.iter().all(|v| (v - 0.1).abs() < 1e-3));
    }

    #[test]
    fn the_period_keeps_its_length_as_the_rate_rises() {
        assert_eq!(period_for(128, 44_100), 128);
        assert_eq!(period_for(128, 48_000), 128);
        assert_eq!(period_for(128, 96_000), 256);
        assert_eq!(period_for(128, 176_400), 512);
        assert_eq!(period_for(128, 384_000), 1024);
        assert_eq!(period_for(128, 768_000), 2048);
    }

    #[test]
    fn a_stream_that_starts_alone_sets_the_device_rate() {
        let (_p1, c1) = ring_pair("follow-1", 1024, 2);
        let (_p2, c2) = ring_pair("follow-2", 1024, 2);
        let mut e = Engine::new(48_000, 2, 128);
        e.apply(Cmd::Begin(1));
        open_paused(&mut e, 1, 1, 192_000, 2, c1);
        open_paused(&mut e, 1, 2, 44_100, 2, c2);
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        assert_eq!(e.want_rate, Some(192_000), "alone: the device follows it");
        e.want_rate = None;
        e.set_rate(192_000);
        assert_eq!(e.period_frames(), 512);
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 2 }));
        assert_eq!(e.want_rate, None, "joining a playing stream: resampled instead");
        assert_eq!(e.slots[1].adapter.ratio(), 44_100.0 / 192_000.0);
        // A rate the device refused is not asked for again.
        e.apply(Cmd::Msg(1, ToEngine::Pause { stream: 1 }));
        e.apply(Cmd::Msg(1, ToEngine::Pause { stream: 2 }));
        e.refused_rates.push(44_100);
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 2 }));
        assert_eq!(e.want_rate, None);
    }

    #[test]
    fn a_stream_opened_while_the_device_follows_another_rate_is_converted_to_it() {
        let (_p, c) = ring_pair("follow-open", 1024, 2);
        let mut e = Engine::new(48_000, 2, 128);
        e.apply(Cmd::Begin(1));
        e.set_rate(96_000);
        // Made by the connection thread for the configured 48 kHz.
        open_paused(&mut e, 1, 1, 44_100, 2, c);
        assert_eq!(e.slots[0].adapter.ratio(), 44_100.0 / 96_000.0);
        assert_eq!(e.slots[0].stream_rate, 44_100);
    }

    #[test]
    fn a_lone_stream_at_the_device_rate_and_unity_gain_is_bit_perfect() {
        // 24-bit samples at 384 kHz, as an app's f32: the mix must hold them
        // exactly, and the output encoder then gives back the same integers.
        let (p, c) = ring_pair("bitperfect", 1 << 14, 2);
        let mut e = Engine::new(48_000, 2, 128);
        e.apply(Cmd::Begin(1));
        e.set_rate(384_000);
        let period = e.period_frames();
        open_paused(&mut e, 1, 1, 384_000, 2, c);
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        let src: Vec<i32> = (0..4 * period * 2).map(|i| ((i as i64 * 2_654_435_761) % (1 << 23)) as i32 - (1 << 22)).collect();
        p.write(&src.iter().map(|&v| v as f32 / 8_388_608.0).collect::<Vec<f32>>());
        let mut mix = vec![0.0f32; period * 2];
        let mut got = Vec::new();
        for _ in 0..3 {
            e.mix_at(&mut mix, 0, 0);
            assert_eq!(e.bit_perfect(), Some(1));
            let mut bytes = Vec::new();
            crate::oss::encode_f32(&mix, crate::oss::Format::S24, &mut bytes);
            got.extend(bytes.chunks(3).map(|c| i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8));
        }
        // The adapter starts from a silent left point, so the stream begins
        // one frame in; from there, every sample is out as it came in.
        assert_eq!(got[..2], [0, 0]);
        assert_eq!(got[2..], src[..got.len() - 2], "every sample out as it came in");
        // Anything that changes the samples ends it: a level below unity...
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 1, db: -1.0 }));
        e.mix_at(&mut mix, 0, 0);
        assert_eq!(e.bit_perfect(), None);
    }

    #[test]
    fn a_second_stream_or_resampling_ends_bit_perfect() {
        let (p1, c1) = ring_pair("bp-two-1", 4096, 2);
        let (p2, c2) = ring_pair("bp-two-2", 4096, 2);
        let mut e = Engine::new(48_000, 2, 128);
        e.apply(Cmd::Begin(1));
        open_paused(&mut e, 1, 1, 48_000, 2, c1);
        open_paused(&mut e, 1, 2, 44_100, 2, c2);
        p1.write(&vec![0.25f32; 4096]);
        p2.write(&vec![0.25f32; 4096]);
        let mut mix = vec![0.0f32; 256];
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        e.mix_at(&mut mix, 0, 0);
        assert_eq!(e.bit_perfect(), Some(1));
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 2 }));
        e.mix_at(&mut mix, 0, 0);
        assert_eq!(e.bit_perfect(), None, "two streams are a mix");
        e.apply(Cmd::Msg(1, ToEngine::Pause { stream: 1 }));
        e.mix_at(&mut mix, 0, 0);
        assert_eq!(e.bit_perfect(), None, "44.1 kHz into 48 kHz is resampled");
    }

    #[test]
    fn sanitize_zeroes_non_finite_and_clamps() {
        let mut b = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e9, -1e9, 0.5];
        sanitize(&mut b);
        assert_eq!(b, [0.0, 0.0, 0.0, SAMPLE_LIMIT, -SAMPLE_LIMIT, 0.5]);
    }

    /// ★ One stream writes NaN, infinity and huge values; the other's level
    /// comes through exactly. Before, one NaN made the whole sum NaN: silence
    /// for every app.
    #[test]
    fn a_poisoned_stream_does_not_touch_the_others() {
        let (pa, ca) = ring_pair("poison-a", 64, 2);
        let (pb, cb) = ring_pair("poison-b", 64, 2);
        let mut e = Engine::new(48_000, 2, 8);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 1, 48_000, 2, ca);
        open(&mut e, 1, 2, 48_000, 2, cb);
        let mut bad = vec![f32::NAN; 32];
        bad[3] = f32::INFINITY;
        bad[5] = 1e30;
        pa.write(&bad);
        pb.write(&[0.25; 32]);
        let mut mix = [0.0f32; 16];
        e.mix(&mut mix, 0, 0);
        assert!(mix.iter().all(|v| v.is_finite()), "{mix:?}");
        // The adapter starts with one zero frame as its left point, so output
        // frame k is stream frame k-1; frame 0 is that silent start.
        assert_eq!(&mix[..2], &[0.0, 0.0]);
        assert!(mix[2..].iter().all(|&v| v == 0.25 || v == 0.25 + SAMPLE_LIMIT), "{mix:?}");
    }

    #[test]
    fn a_new_stream_is_paused_until_start() {
        let (p, c) = ring_pair("paused", 64, 2);
        let mut e = Engine::new(48_000, 2, 8);
        e.apply(Cmd::Begin(1));
        e.apply(Cmd::Open(1, 1, Box::new(Adapter::new(48_000, 2, 48_000, 2).unwrap()), c, writer()));
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 1, db: 0.0 }));
        p.write(&[0.5; 32]);
        let mut mix = [0.0f32; 16];
        e.mix(&mut mix, 0, 0);
        assert!(mix.iter().all(|&v| v == 0.0), "paused: nothing read");
        assert_eq!(p.writable(), 64 - 16, "the ring was not touched");
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        e.mix(&mut mix, 0, 0);
        assert_eq!(mix[15], 0.5);
    }

    #[test]
    fn flush_drops_the_queue_and_reports_the_position() {
        let (p, c) = ring_pair("flush", 64, 2);
        let mut e = Engine::new(48_000, 2, 8);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 1, 48_000, 2, c);
        p.write(&[0.5; 40]); // 20 frames
        e.apply(Cmd::Msg(1, ToEngine::Flush { stream: 1 }));
        assert_eq!(e.take_events(), vec![FromEngine::Flushed { stream: 1, frame: 20 }]);
        let mut mix = [0.0f32; 16];
        e.mix(&mut mix, 0, 0);
        assert!(mix.iter().all(|&v| v == 0.0), "nothing left to play");
    }

    #[test]
    fn drain_reports_after_the_device_queue_plays_out() {
        let (p, c) = ring_pair("drain", 64, 2);
        let mut e = Engine::new(48_000, 2, 8);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 1, 48_000, 2, c);
        p.write(&[0.5; 8]); // 4 frames, less than one period
        e.apply(Cmd::Msg(1, ToEngine::Drain { stream: 1 }));
        let mut mix = [0.0f32; 16];
        // device has 16 frames queued = 2 periods; Drained after those + 1.
        let mut periods = 0;
        loop {
            e.mix(&mut mix, 16, 0);
            periods += 1;
            if e.take_events().contains(&FromEngine::Drained { stream: 1 }) {
                break;
            }
            assert!(periods < 10, "never drained");
        }
        assert_eq!(periods, 5, "dry period, then 3 periods of device queue + margin, then report");
    }

    #[test]
    fn underruns_are_reported_at_most_once_a_second() {
        let (_p, c) = ring_pair("underrun", 64, 2);
        let mut e = Engine::new(800, 2, 8); // 100 periods a second
        e.apply(Cmd::Begin(1));
        e.apply(Cmd::Open(1, 1, Box::new(Adapter::new(800, 2, 800, 2).unwrap()), c, writer()));
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        let mut mix = [0.0f32; 16];
        let mut reports = Vec::new();
        for _ in 0..250 {
            e.mix(&mut mix, 0, 0);
            reports.extend(e.take_events());
        }
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert_eq!(reports[0], FromEngine::Underrun { stream: 1, frames: 800 });
    }

    #[test]
    fn the_adapter_resamples_and_maps_channels() {
        // 24 kHz mono ramp into 48 kHz stereo: each stream frame becomes two
        // device frames, interpolated, on both channels at -3 dB (mono folds
        // to L and R as the centre does).
        let (p, c) = ring_pair("adapt", 64, 1);
        let mut a = Adapter::new(24_000, 1, 48_000, 2).unwrap();
        p.write(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        let mut out = [0.0f32; 8 * 2];
        let got = a.pull(&c, &mut out);
        assert_eq!(got, 8);
        let k = std::f32::consts::FRAC_1_SQRT_2;
        let left: Vec<f32> = out.chunks(2).map(|f| (f[0] / k * 10.0).round() / 10.0).collect();
        assert_eq!(left, vec![0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5]);
        assert!(out.chunks(2).all(|f| f[0] == f[1]));
        // 44.1 kHz into 48 kHz consumes 44.1/48 stream frames per device frame.
        let (p, c) = ring_pair("adapt2", 4096, 2);
        let mut a = Adapter::new(44_100, 2, 48_000, 2).unwrap();
        p.write(&vec![0.1; 4000 * 2]);
        let mut out = vec![0.0f32; 480 * 2];
        for _ in 0..8 {
            assert_eq!(a.pull(&c, &mut out), 480);
        }
        let used = c.consumed() as f64;
        assert!((used - 3840.0 * 44_100.0 / 48_000.0).abs() < 3.0, "{used}");
    }

    #[test]
    fn unsupported_layouts_are_refused() {
        for ch in [0u8, 3, 4, 5, 7, 9] {
            assert!(Adapter::new(48_000, ch, 48_000, 2).is_none(), "{ch}");
        }
    }

    #[test]
    fn commands_from_a_stale_session_are_ignored() {
        let (_p, c1) = ring_pair("stale1", 8, 2);
        let (_q, c2) = ring_pair("stale2", 8, 2);
        let mut e = Engine::new(48_000, 2, 4);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 7, 48_000, 2, c1);
        e.apply(Cmd::Begin(2)); // choragusd restarted
        assert_eq!(e.streams(), 0, "a new session starts empty");
        open(&mut e, 1, 8, 48_000, 2, c2);
        e.apply(Cmd::End(1));
        assert_eq!(e.streams(), 0, "the old session can't open or close anything");
    }

    #[test]
    fn a_new_stream_starts_at_its_set_level_not_full() {
        let (_p, c) = ring_pair("first-gain", 8, 2);
        let mut e = Engine::new(48_000, 2, 4);
        e.apply(Cmd::Begin(1));
        e.apply(Cmd::Open(1, 1, Box::new(Adapter::new(48_000, 2, 48_000, 2).unwrap()), c, writer()));
        assert_eq!(e.slots[0].gain.current(), 0.0, "silent before choragusd says");
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 1, db: -120.0 }));
        assert_eq!(e.slots[0].gain.current(), 0.0);
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 1, db: -6.0 }));
        assert!((e.slots[0].gain.current() - 0.501).abs() < 0.001, "jumps before it plays");
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 1, db: 0.0 }));
        assert!(e.slots[0].gain.current() < 0.6, "ramps once it plays");
    }

    #[test]
    fn virtual_surround_places_the_bed_and_leaves_bypassed_streams_alone() {
        let mut e = Engine::new(48_000, 2, 64);
        e.apply(Cmd::Begin(1));
        // A 7.1 stream with sound only in the left surround, and a stereo
        // stream that opts out (as a Pro stream would).
        let (p1, c1) = ring_pair("virt-sl", 4096, 8);
        open(&mut e, 1, 1, 48_000, 8, c1);
        let (p2, c2) = ring_pair("virt-pro", 4096, 2);
        e.apply(Cmd::Open(1, 2, Box::new(Adapter::new(48_000, 2, 48_000, 2).unwrap()), c2, writer()));
        e.apply(Cmd::Msg(1, ToEngine::SetStreamSpatial { stream: 2, on: false }));
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 2, db: 0.0 }));
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 2 }));
        e.apply(Cmd::Msg(1, ToEngine::SetSpatial { sink: 0, on: true }));
        // A 2 kHz tone in the left surround (period 64 = 2/3 ms).
        let tone_sl = |k: usize| -> Vec<f32> {
            (0..64 * 8).map(|j| if j % 8 == 4 { 0.5 * (2.0 * std::f32::consts::PI * 2000.0 * ((k * 64 + j / 8) as f32) / 48_000.0).sin() } else { 0.0 }).collect()
        };
        let mut mix = vec![0.0f32; 128];
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for k in 0..50 {
            p1.write(&tone_sl(k));
            p2.write(&[0.0; 128]);
            e.mix(&mut mix, 0, 0);
            if k >= 40 {
                l += mix.iter().step_by(2).map(|x| x * x).sum::<f32>();
                r += mix.iter().skip(1).step_by(2).map(|x| x * x).sum::<f32>();
            }
        }
        // Behind on the left: the left ear hears it much louder (FABIAN: 12.8 dB at 2 kHz).
        let d = 10.0 * (l / r).log10();
        assert!((d - 12.8).abs() < 1.5, "left over right {d:.1} dB");

        // The opted-out stream alone: bit-perfect even with surround on.
        p1.write(&[0.0; 64 * 8]);
        let tone: Vec<f32> = (0..128).map(|i| ((i as f32) * 0.37).sin() * 0.7).collect();
        e.apply(Cmd::Msg(1, ToEngine::Close { stream: 1 }));
        e.mix(&mut mix, 0, 0); // let the virtualizer's tail die out
        e.apply(Cmd::Msg(1, ToEngine::SetSpatial { sink: 0, on: false }));
        e.apply(Cmd::Msg(1, ToEngine::SetSpatial { sink: 0, on: true }));
        p2.write(&tone);
        e.mix(&mut mix, 0, 0);
        // (The adapter holds one frame back for its interpolation.)
        assert_eq!(mix[2..], tone[..126]);

        // On a 5.1 output the surround switch does nothing: the speakers
        // are real.
        let (p3, c3) = ring_pair("virt-51", 4096, 8);
        e.set_channels(6);
        open(&mut e, 1, 3, 48_000, 8, c3);
        e.apply(Cmd::Msg(1, ToEngine::Close { stream: 2 }));
        let mut sl = [0.0f32; 64 * 8];
        sl.iter_mut().skip(4).step_by(8).for_each(|v| *v = 0.5);
        let mut mix6 = vec![0.0f32; 64 * 6];
        for _ in 0..50 {
            p3.write(&sl);
            e.mix(&mut mix6, 0, 0);
        }
        assert!((mix6[64 * 6 - 6 + 4] - 0.5).abs() < 1e-3, "{:?}", &mix6[64 * 6 - 6..]);
        assert_eq!(mix6[64 * 6 - 6], 0.0);
    }

    #[test]
    fn balance_fades_the_far_side_only() {
        assert_eq!(balance_gains(0.0), [1.0, 1.0]);
        assert_eq!(balance_gains(-0.5), [1.0, 0.5]);
        assert_eq!(balance_gains(1.0), [0.0, 1.0]);
        assert_eq!(balance_gains(f32::NAN), [1.0, 1.0]);
        assert_eq!(balance_gains(-7.0), [1.0, 0.0]);
        let (p, c) = ring_pair("balance", 4096, 2);
        let mut e = Engine::new(48_000, 2, 64);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 1, 48_000, 2, c);
        e.apply(Cmd::Msg(1, ToEngine::SetBalance { sink: 0, balance: 0.5 }));
        let mut mix = vec![0.0f32; 128];
        for _ in 0..200 {
            p.write(&[0.5; 128]);
            e.mix(&mut mix, 0, 0);
        }
        assert!((mix[126] - 0.25).abs() < 0.01 && (mix[127] - 0.5).abs() < 0.01, "{:?}", &mix[126..]);
    }

    #[test]
    fn a_layout_change_keeps_streams_playing_in_the_new_layout() {
        let (p, c) = ring_pair("layout", 4096, 2);
        let mut e = Engine::new(48_000, 2, 64);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 1, 48_000, 2, c);
        e.apply(Cmd::Msg(1, ToEngine::SetLayout { sink: 0, channels: 6 }));
        assert_eq!(e.want_channels.take(), Some(6));
        e.set_channels(6);
        // A stream opened for the old layout is converted to the new one.
        let (p2, c2) = ring_pair("layout2", 4096, 1);
        e.apply(Cmd::Open(1, 2, Box::new(Adapter::new(48_000, 1, 48_000, 2).unwrap()), c2, writer()));
        e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 2, db: 0.0 }));
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 2 }));
        e.apply(Cmd::Msg(1, ToEngine::SetBalance { sink: 0, balance: 1.0 }));
        let mut mix = vec![0.0f32; 64 * 6];
        for _ in 0..200 {
            p.write(&[0.5; 128]);
            p2.write(&[0.25; 64]);
            e.mix(&mut mix, 0, 0);
        }
        let f = &mix[mix.len() - 6..];
        // FL faded out by the balance, FR full; mono lands in the centre;
        // nothing in LFE or the surrounds.
        assert!(f[0].abs() < 0.01 && (f[1] - 0.5).abs() < 0.01, "{f:?}");
        assert!((f[2] - 0.25).abs() < 0.01, "{f:?}");
        assert_eq!((f[3], f[4], f[5]), (0.0, 0.0, 0.0), "{f:?}");
        // Unknown layouts are ignored.
        e.apply(Cmd::Msg(1, ToEngine::SetLayout { sink: 0, channels: 5 }));
        assert_eq!(e.want_channels, None);
    }

    #[test]
    fn wild_gains_are_clamped() {
        let (_p, c) = ring_pair("gain", 8, 2);
        let mut e = Engine::new(48_000, 2, 4);
        e.apply(Cmd::Begin(1));
        open(&mut e, 1, 1, 48_000, 2, c);
        for db in [f32::NAN, f32::INFINITY, 1e9] {
            e.apply(Cmd::Msg(1, ToEngine::SetGain { stream: 1, db }));
            assert!(e.slots[0].gain.current().is_finite());
        }
    }

    #[test]
    fn peers_parse_and_check() {
        assert_eq!(parse_peers("65017, 0").unwrap(), vec![65017, 0]);
        assert!(parse_peers("_no_such_user_xyz").is_err());
        assert!(peer_allowed(65017, &[65017]));
        assert!(!peer_allowed(1234, &[65017]));
        // SAFETY: `getuid()` takes no arguments and cannot fail.
        let me = unsafe { libc::getuid() };
        assert!(peer_allowed(me, &[]), "dev mode: own uid only");
        assert!(!peer_allowed(me.wrapping_add(1), &[]));
    }

    /// The socket refuses an untrusted uid and serves a trusted one.
    #[test]
    fn socket_refuses_untrusted_and_serves_trusted() {
        let dir = std::env::temp_dir().join(format!("lyrad-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // SAFETY: `getuid()` takes no arguments and cannot fail.
        let me = unsafe { libc::getuid() };
        let base = Config { socket: dir.join("a.sock"), peers: vec![me.wrapping_add(1)], rate: 48_000, channels: 2, period_frames: 4, nfrags: 2 };
        let (tx, rx) = mpsc::channel();
        listen(&base, tx, Arc::new(Mutex::new(None))).unwrap();
        let mut c = UnixStream::connect(&base.socket).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        let mut b = [0u8; 1];
        use std::io::Read;
        assert_eq!(c.read(&mut b).unwrap_or(0), 0, "hung up on the untrusted peer");
        assert!(rx.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "no session began");

        let cfg = Config { socket: dir.join("b.sock"), peers: vec![me], ..base };
        let (tx, rx) = mpsc::channel();
        listen(&cfg, tx, Arc::new(Mutex::new(None))).unwrap();
        let mut c = UnixStream::connect(&cfg.socket).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        // Out-of-range Open: refused with OpenFailed, no stream.
        wire::send(&mut c, &ToEngine::Open { stream: 3, rate: 1, channels: 2, ring_frames: 64 }).unwrap();
        assert_eq!(wire::recv::<_, FromEngine>(&mut c).unwrap(), FromEngine::OpenFailed { stream: 3 });
        wire::send(&mut c, &ToEngine::Start { stream: 3 }).unwrap();
        let t = std::time::Duration::from_secs(2);
        assert!(matches!(rx.recv_timeout(t).unwrap(), Cmd::Begin(1)));
        assert!(matches!(rx.recv_timeout(t).unwrap(), Cmd::Msg(1, ToEngine::Start { stream: 3 })));
        drop(c);
        assert!(matches!(rx.recv_timeout(t).unwrap(), Cmd::End(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_has_active_streams_tracks_play_pause_drain_close() {
        let (_p, c) = ring_pair("active", 8, 2);
        let mut e = Engine::new(48_000, 2, 4);
        assert!(!e.has_active_streams());
        e.apply(Cmd::Begin(1));
        open_paused(&mut e, 1, 1, 48_000, 2, c);
        assert!(!e.has_active_streams());
        e.apply(Cmd::Msg(1, ToEngine::Start { stream: 1 }));
        assert!(e.has_active_streams());
        e.apply(Cmd::Msg(1, ToEngine::Pause { stream: 1 }));
        assert!(!e.has_active_streams());
        e.apply(Cmd::Msg(1, ToEngine::Drain { stream: 1 }));
        assert!(e.has_active_streams());
        e.apply(Cmd::Msg(1, ToEngine::Close { stream: 1 }));
        assert!(!e.has_active_streams());
    }
}
