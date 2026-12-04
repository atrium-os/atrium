//! The windowed player: one loop for a window of its own (`atrium-player
//! FILE`) and for a Limen `media-player` child, which is the same window
//! shown in the parent's slot and driven by the parent's messages
//! (limen.md §2.2, atrium-player.md §6–7).
use std::fs::File;
use std::io;
use std::time::{Duration, Instant};

use fresco_client::{Connection, Event};
use limen::media_player::{code, Source as LoadSource, TextChoice, ToChild, ToParent, RANGES_MAX, TIME_HZ_MAX};

use crate::audio_out::AudioOut;
use crate::controls::{Action, Controls};
use crate::fresco_sink::FrescoSink;
use crate::supervisor::{Options, Player, PlayerEvent, Source, Subtitles};
use crate::wire::err;

/// Play that has not moved for this long is reported to the parent as
/// `Waiting` (the page shows it is loading; Time resumes after).
const WAITING_AFTER: Duration = Duration::from_millis(500);

/// What the app hears from whoever embeds it.
#[derive(Debug)]
pub enum HostEvent {
    Msg(ToChild),
    /// `Load` with its descriptor: a read-only file or pipe, checked and
    /// narrowed by limend; `true` if it is still being written (until
    /// `LoadDone`).
    Load(std::os::fd::OwnedFd, bool),
    /// `TextTrack` with its WebVTT file.
    TextTrack { id: u8, lang: String, label: String, file: std::os::fd::OwnedFd },
    /// The slot is hidden: pause, and keep the position.
    Suspend,
    Resume,
    /// The parent detached us, or the channel broke.
    Gone,
    /// limend put our window into picture-in-picture, or took it back.
    Pip(bool),
    /// Limen's audio ticket arrived. limend asks choragusd for it off its
    /// own lock, so it can come after the media's audio track did: open the
    /// sound then.
    AudioTicket,
}

pub trait Host {
    /// Waiting at most `wait`.
    fn poll(&mut self, wait: Duration) -> Vec<HostEvent>;
    fn emit(&mut self, m: ToParent);
    /// Limen's attribution ticket for Lyra, for an embedded player.
    fn audio_ticket(&self) -> Option<[u8; 16]> {
        None
    }
    /// Whether this host can do picture-in-picture at all.
    fn can_pip(&self) -> bool {
        false
    }
    /// Whether the player is embedded inside a parent app via Limen (`--limen`).
    /// Embedded players keep controls minimal (no standalone top title/info HUD).
    fn is_embedded(&self) -> bool {
        false
    }
    /// Ask for PiP (`on`) or to go back; `aspect` is the video's.
    /// Answered with `HostEvent::Pip`; false if refused here.
    fn pip(&mut self, _on: bool, _aspect: [u32; 2]) -> bool {
        false
    }
}

/// A window of its own: nobody to tell.
pub struct Standalone;
impl Host for Standalone {
    fn poll(&mut self, _: Duration) -> Vec<HostEvent> {
        Vec::new()
    }
    fn emit(&mut self, _: ToParent) {}
}

/// A Limen `media-player` child: the parent's messages arrive through
/// limend, checked by [`ToChild::decode`]; anything out of shape is dropped.
pub struct LimenHost {
    pub child: limen::client::Child,
    pub embed: limen::proto::EmbedId,
    pub dropped: u32,
    pub ticket: Option<[u8; 16]>,
}

impl Host for LimenHost {
    fn poll(&mut self, wait: Duration) -> Vec<HostEvent> {
        use limen::proto::ChildEvent;
        let mut out = Vec::new();
        // A zero read timeout is refused by the socket; aqueduct keeps a
        // message cut off by a timeout, so short ones are safe.
        let mut wait = wait.max(Duration::from_millis(1));
        loop {
            let ev = match self.child.poll(wait) {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    out.push(HostEvent::Gone);
                    break;
                }
            };
            wait = Duration::from_millis(1);
            match ev {
                ChildEvent::Message { embed, bytes } if embed == self.embed => match ToChild::decode(&bytes) {
                    Some(m) => out.push(HostEvent::Msg(m)),
                    None => self.dropped += 1,
                },
                ChildEvent::MessageFd { embed, bytes } => {
                    // Taken whatever it is, so none is left for a later message.
                    let fd = self.child.take_fd();
                    match (embed == self.embed, ToChild::decode(&bytes), fd) {
                        (true, Some(ToChild::Load { source: LoadSource::Fd, growing, .. }), Some(fd)) => out.push(HostEvent::Load(fd, growing)),
                        (true, Some(ToChild::TextTrack { id, lang, label }), Some(fd)) => out.push(HostEvent::TextTrack { id, lang, label, file: fd }),
                        _ => self.dropped += 1,
                    }
                }
                ChildEvent::Suspended { embed } if embed == self.embed => out.push(HostEvent::Suspend),
                ChildEvent::Resumed { embed } if embed == self.embed => out.push(HostEvent::Resume),
                ChildEvent::Detaching { embed } if embed == self.embed => out.push(HostEvent::Gone),
                ChildEvent::AudioTicket { embed, ticket } if embed == self.embed => {
                    self.ticket = Some(ticket);
                    out.push(HostEvent::AudioTicket);
                }
                ChildEvent::Pip { embed, on } if embed == self.embed => out.push(HostEvent::Pip(on)),
                _ => {}
            }
        }
        out
    }

    fn emit(&mut self, m: ToParent) {
        let _ = self.child.emit(self.embed, m.encode());
    }

    fn audio_ticket(&self) -> Option<[u8; 16]> {
        self.ticket
    }

    fn can_pip(&self) -> bool {
        true
    }

    fn is_embedded(&self) -> bool {
        true
    }

    fn pip(&mut self, on: bool, aspect: [u32; 2]) -> bool {
        self.child.pip(self.embed, on, aspect).is_ok()
    }
}

pub struct App<H: Host> {
    pub host: H,
    sink: Option<FrescoSink>,
    pub player: Option<Player<FrescoSink>>,
    pub controls: Controls,
    opts: Options,
    duration: Option<f64>,
    ready_sent: bool,
    pending_seek: Option<(u32, u64, f64)>,
    video: Option<(u32, u32)>,
    want_play: bool,
    suspended: bool,
    last_time: Instant,
    /// The position last seen moving, and when: play that stops moving
    /// (a feed waiting for its next segment) is reported as `Waiting`.
    moved: (Option<i64>, Instant),
    waiting_sent: bool,
    last_frame: Instant,
    ended_sent: bool,
    exit_at_end: bool,
    ended_at: Option<Instant>,
    pcm: Vec<f32>,
    pub frames: u32,
    reported_counts: (u32, u32),
    last_counts: Instant,
    pub done: bool,
    /// Buffered ranges of the first track the feed reported, in seconds.
    shown_track: Option<u8>,
    pub audio: Option<AudioOut>,
    /// Print `start-trace` lines for the island Start trace (an embed of
    /// the Navigator's): the first media message, the first frame.
    pub trace_start: bool,
    /// The audio track's rate and channels, once the media reported one.
    audio_format: Option<(u32, u16)>,
    /// choragusd's socket.
    pub audio_socket: String,
    volume: f32,
    /// Playback rate, pitch kept.
    rate: f64,
    /// Since when play is waiting for the audio to start.
    audio_wait: Option<Instant>,
    /// The page's subtitle files (id, language, label), for the player
    /// whenever it starts.
    texts: Vec<(u8, String, String, File)>,
    subtitles: Subtitles,
    /// What `c` turns subtitles back on to.
    subtitles_were: Subtitles,
    /// Muted from the player's own keys (the page mutes with volume 0).
    muted: bool,
    /// The page's media session: metadata for now-playing, and the
    /// actions it handles (atrium-player-pip-keys.md §4.4).
    pub media_metadata: (String, String, String),
    page_actions: u16,
    /// The session's name without the page's metadata (the standalone
    /// player's file name).
    pub session_name: String,
    /// What was last sent to choragusd, and when.
    session_sent: Option<(SessionKey, Instant)>,
    /// In picture-in-picture (limend said so).
    pip: bool,
}

/// A media session as last reported: state, title, artist, actions,
/// duration in ms.
type SessionKey = (u8, String, String, u16, Option<i64>);

fn secs(ns: i64) -> f64 {
    ns as f64 / 1e9
}

fn ns(s: f64) -> i64 {
    if s.is_infinite() {
        i64::MAX
    } else {
        (s * 1e9) as i64
    }
}

fn limen_code(c: u32) -> u16 {
    match c {
        err::DECODE => code::DECODE,
        err::UNSUPPORTED => code::UNSUPPORTED,
        err::TOO_BIG => code::TOO_BIG,
        err::STATE => code::STATE,
        _ => code::DECODE,
    }
}

impl<H: Host> App<H> {
    /// `size` is the window's in points, as created.
    pub fn new(host: H, mut conn: Connection, window: u32, size: (u32, u32), opts: Options) -> Self {
        let k = conn.window_scale(window);
        let mut controls = Controls::new(size);
        controls.scale = k;
        controls.embedded = host.is_embedded();
        if let Ok(appearance) = conn.appearance() {
            controls.theme = pergola::window::theme_for(&appearance);
        }
        // The video layer is placed in the buffer's device pixels.
        let buffer = ((size.0 as f32 * k).round() as u32, (size.1 as f32 * k).round() as u32);
        App {
            host,
            sink: Some(FrescoSink::new(conn, window, buffer)),
            player: None,
            controls,
            opts,
            duration: None,
            ready_sent: false,
            pending_seek: None,
            video: None,
            want_play: false,
            suspended: false,
            last_time: Instant::now(),
            moved: (None, Instant::now()),
            waiting_sent: false,
            last_frame: Instant::now(),
            ended_sent: false,
            exit_at_end: false,
            ended_at: None,
            pcm: vec![0f32; 48_000 * 2],
            frames: 0,
            reported_counts: (0, 0),
            last_counts: Instant::now(),
            done: false,
            shown_track: None,
            audio: None,
            trace_start: false,
            audio_format: None,
            audio_socket: std::env::var("ATRIUM_AUDIO_SOCKET").unwrap_or_else(|_| crate::audio_out::DEFAULT_SOCKET.into()),
            volume: 1.0,
            rate: 1.0,
            audio_wait: None,
            texts: Vec::new(),
            subtitles: Subtitles::InBand,
            subtitles_were: Subtitles::InBand,
            muted: false,
            media_metadata: Default::default(),
            page_actions: 0,
            session_name: String::new(),
            session_sent: None,
            pip: false,
        }
    }

    pub fn sink(&mut self) -> &mut FrescoSink {
        match self.player.as_mut() {
            Some(p) => &mut p.sink,
            None => self.sink.as_mut().expect("a sink until the player takes it"),
        }
    }

    /// Quit when playback ends (the standalone player).
    pub fn set_exit_at_end(&mut self, yes: bool) {
        self.exit_at_end = yes;
    }

    /// Start playing a whole resource now (the standalone player).
    pub fn play_file(&mut self, f: File, exit_at_end: bool) -> io::Result<()> {
        self.exit_at_end = exit_at_end;
        self.start(Source::File(f), false)?;
        self.set_playing(true);
        Ok(())
    }

    fn start(&mut self, source: Source, growing: bool) -> io::Result<()> {
        let Some(sink) = self.sink.take() else {
            // One source per embed: a new `src` is a new embed.
            self.host.emit(ToParent::Error { code: code::STATE, track: None });
            return Ok(());
        };
        let mut p = match source {
            Source::File(f) if growing => Player::new_growing(self.opts.clone(), sink, f)?,
            source => Player::new(self.opts.clone(), sink, source)?,
        };
        for (id, _, _, f) in &self.texts {
            if let Ok(f) = f.try_clone() {
                let _ = p.add_text_file(*id, f);
            }
        }
        p.set_subtitles(self.subtitles);
        // Paused until Play, with the first frame showing as the poster.
        p.set_paused(true);
        p.show_next();
        self.player = Some(p);
        Ok(())
    }

    fn set_playing(&mut self, play: bool) {
        self.want_play = play;
        self.controls.playing = play;
        self.controls.poke();
        if play && self.player.as_ref().is_some_and(|p| p.ended()) && self.ended_sent {
            // Play after the end starts again.
            self.seek(0.0, false);
        }
        self.audio_wait = None;
        self.sync_paused();
        self.host.emit(if play { ToParent::Playing } else { ToParent::Paused });
    }

    /// Video runs when playing, shown and, with sound, once the audio clock
    /// runs (or has failed to start within a second).
    fn sync_paused(&mut self) {
        let run = self.want_play && !self.suspended;
        if let Some(a) = self.audio.as_mut() {
            a.set_playing(run);
        }
        let audio_ready = match self.audio.as_ref() {
            None => true,
            Some(a) => a.map().is_some() || self.audio_wait.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1),
        };
        if !run {
            self.audio_wait = None;
        }
        let ended = self.player.as_ref().is_some_and(|p| p.ended());
        if let Some(p) = self.player.as_mut() {
            p.set_paused(!(run && (audio_ready || ended)));
        }
    }

    /// Change the playback rate: the new rate applies from where playback
    /// is now, by a seek there (which flushes what is queued at the old one).
    fn set_rate(&mut self, rate: f64) {
        let rate = rate.clamp(0.25, 4.0);
        if rate == self.rate {
            return;
        }
        self.rate = rate;
        self.controls.rate = rate;
        if let Some(a) = self.audio.as_mut() {
            a.set_rate(rate);
        }
        self.sink().clock.rate = rate;
        if self.player.is_none() {
            return;
        }
        let at = self.player.as_ref().and_then(|p| p.position_ns()).map_or(self.controls.position_s, secs);
        self.seek(at.max(0.0), false);
    }

    fn seek(&mut self, to: f64, from_controls: bool) {
        self.seek_request(to, from_controls, None);
    }

    fn seek_request(&mut self, to: f64, from_controls: bool, request: Option<u64>) {
        let to = match self.duration {
            Some(d) if d.is_finite() => to.clamp(0.0, d),
            _ => to.max(0.0),
        };
        self.pending_seek = self.player.as_mut().and_then(|p| {
            let epoch = p.seek_with_epoch(ns(to));
            request.map(|id| (epoch, id, to))
        });
        if let Some(a) = self.audio.as_mut() {
            a.seek(ns(to));
        }
        self.audio_wait = None;
        self.moved.1 = Instant::now();
        self.sink().clock.av = None;
        self.ended_sent = false;
        self.ended_at = None;
        self.controls.position_s = to;
        if from_controls {
            self.host.emit(ToParent::Seeking { secs: to });
        }
    }

    fn on_host(&mut self, ev: HostEvent) -> io::Result<()> {
        let m = match ev {
            HostEvent::Gone => {
                self.done = true;
                return Ok(());
            }
            HostEvent::AudioTicket => {
                // Only a stream opened without the ticket is reopened: one
                // that has the ticket already plays as the parent.
                if self.audio.is_none() { self.open_audio(); }
                return Ok(());
            }
            HostEvent::Pip(on) => {
                self.pip = on;
                self.controls.poke();
                return Ok(());
            }
            HostEvent::Suspend | HostEvent::Resume => {
                self.suspended = matches!(ev, HostEvent::Suspend);
                self.audio_wait = None;
                self.sync_paused();
                return Ok(());
            }
            HostEvent::Load(fd, growing) => return self.start(Source::File(File::from(fd)), growing),
            HostEvent::TextTrack { id, lang, label, file } => {
                let file = File::from(file);
                if !file.metadata().is_ok_and(|m| m.is_file()) {
                    self.host.emit(ToParent::Error { code: code::STATE, track: None });
                    return Ok(());
                }
                if let Some(p) = self.player.as_mut() {
                    if let Ok(f) = file.try_clone() {
                        let _ = p.add_text_file(id, f);
                    }
                }
                self.texts.retain(|t| t.0 != id);
                self.texts.push((id, lang, label, file));
                return Ok(());
            }
            HostEvent::Msg(m) => m,
        };
        fn feed<H: Host>(app: &mut App<H>) -> Option<&mut Player<FrescoSink>> {
            if app.player.is_none() {
                app.host.emit(ToParent::Error { code: code::STATE, track: None });
            }
            app.player.as_mut()
        }
        match m {
            // A `Load` of a descriptor comes as HostEvent::Load; without one
            // it is out of place.
            ToChild::Load { source: LoadSource::Fd, .. } => self.host.emit(ToParent::Error { code: code::STATE, track: None }),
            ToChild::OpenSource => self.start(Source::Feed(Vec::new()), false)?,
            // Its file comes with it, as HostEvent::TextTrack.
            ToChild::TextTrack { .. } => self.host.emit(ToParent::Error { code: code::STATE, track: None }),
            ToChild::ShowText { text } => {
                self.subtitles = match text {
                    TextChoice::None => Subtitles::None,
                    TextChoice::InBand => Subtitles::InBand,
                    TextChoice::Page(id) => Subtitles::Page(id),
                };
                self.controls.subtitles_on = self.subtitles != Subtitles::None;
                if let Some(p) = self.player.as_mut() {
                    p.set_subtitles(self.subtitles);
                }
            }
            ToChild::LoadDone => match self.player.as_mut() {
                Some(p) => p.input_done(),
                None => self.host.emit(ToParent::Error { code: code::STATE, track: None }),
            },
            ToChild::AddTrack { track, mime } => {
                if !atrium_media_demux::mime_supported(&mime) {
                    self.host.emit(ToParent::Error { code: code::UNSUPPORTED, track: None });
                } else if let Some(p) = feed(self) {
                    p.add_track(track, mime);
                }
            }
            ToChild::Append { track, bytes, timestamp_offset } => {
                if let Some(p) = feed(self) {
                    p.append(track, bytes, timestamp_offset.map(ns));
                }
            }
            ToChild::Remove { track, start, end } => {
                if let Some(p) = feed(self) {
                    p.remove(track, ns(start), ns(end));
                }
            }
            ToChild::Abort { track } => {
                if let Some(p) = feed(self) {
                    p.abort(track);
                }
            }
            ToChild::EndOfStream { error } => {
                if error.is_some() {
                    self.set_playing(false);
                } else if let Some(p) = feed(self) {
                    p.end_of_stream();
                }
            }
            ToChild::SetDuration { secs } => {
                self.duration = Some(secs);
                self.controls.duration_s = if secs.is_finite() { secs } else { 0.0 };
            }
            ToChild::CanPlay { mime } => {
                let supported = atrium_media_demux::mime_supported(&mime);
                self.host.emit(ToParent::CanPlay { mime, supported });
            }
            ToChild::Play => self.set_playing(true),
            ToChild::Pause | ToChild::Stop => self.set_playing(false),
            ToChild::SeekTo { request, secs } => self.seek_request(secs, false, Some(request)),
            ToChild::Seek { secs } => self.seek(secs, false),
            ToChild::SetVolume { volume } => {
                self.volume = volume.clamp(0.0, 1.0);
                self.muted = false;
                self.controls.volume = self.volume;
                self.controls.muted = false;
                self.apply_volume();
            }
            ToChild::MediaMetadata { title, artist, album } => self.media_metadata = (title, artist, album),
            ToChild::MediaActions { actions } => self.page_actions = actions,
            ToChild::RequestPip => self.request_pip(true),
            ToChild::ExitPip => self.request_pip(false),
            ToChild::SetRate { rate } => self.set_rate(rate as f64),
        }
        Ok(())
    }

    /// Tell choragusd how this player's session stands (once a second
    /// while playing, and at every change), and act on what it asks.
    fn media_session(&mut self) {
        use lyra_protocol::wire::{action, MediaAction, SessionState};
        let Some(a) = self.audio.as_mut() else { return };
        for (act, offset, time) in std::mem::take(&mut a.session_actions) {
            let pos = self.controls.position_s;
            match act {
                MediaAction::Play => self.set_playing(true),
                MediaAction::Pause | MediaAction::Stop => self.set_playing(false),
                // choragusd resolves Play/Pause to one of the two.
                MediaAction::PlayPause => self.set_playing(!self.want_play),
                MediaAction::SeekBackward => self.seek(pos - offset.unwrap_or(10.0), true),
                MediaAction::SeekForward => self.seek(pos + offset.unwrap_or(10.0), true),
                MediaAction::SeekTo => {
                    if let Some(t) = time {
                        self.seek(t, true)
                    }
                }
                MediaAction::Next if self.page_actions & limen::media_player::media_action::NEXT_TRACK != 0 => {
                    self.host.emit(ToParent::Action { action: limen::media_player::media_action::NEXT_TRACK })
                }
                MediaAction::Previous if self.page_actions & limen::media_player::media_action::PREVIOUS_TRACK != 0 => {
                    self.host.emit(ToParent::Action { action: limen::media_player::media_action::PREVIOUS_TRACK })
                }
                MediaAction::Next | MediaAction::Previous => {}
            }
        }
        let state = if self.want_play && !self.ended_sent { SessionState::Playing } else { SessionState::Paused };
        let (title, artist) = if self.media_metadata.0.is_empty() {
            (self.session_name.clone(), String::new())
        } else {
            (self.media_metadata.0.clone(), self.media_metadata.1.clone())
        };
        let mut actions = action::PLAY | action::PAUSE | action::STOP;
        let duration = self.duration.filter(|d| d.is_finite() && *d > 0.0);
        if duration.is_some() {
            actions |= action::SEEK_BACKWARD | action::SEEK_FORWARD | action::SEEK_TO;
        }
        if self.page_actions & limen::media_player::media_action::NEXT_TRACK != 0 {
            actions |= action::NEXT;
        }
        if self.page_actions & limen::media_player::media_action::PREVIOUS_TRACK != 0 {
            actions |= action::PREVIOUS;
        }
        let key: SessionKey = (state as u8, title, artist, actions, duration.map(|d| (d * 1000.0) as i64));
        let due = match &self.session_sent {
            None => true,
            Some((k, at)) => *k != key || (state == SessionState::Playing && at.elapsed() >= Duration::from_secs(1)),
        };
        if due {
            let pos = self.player.as_ref().and_then(|p| p.position_ns()).map(|t| secs(t).max(0.0));
            if let Some(a) = self.audio.as_mut() {
                a.session(state, &key.1, &key.2, actions, duration, pos);
            }
            self.session_sent = Some((key, Instant::now()));
        }
    }

    /// Into picture-in-picture or back. limend checks for a real press and
    /// answers with `HostEvent::Pip`; a refusal leaves things as they are.
    fn request_pip(&mut self, on: bool) {
        if on == self.pip {
            return;
        }
        let Some((w, h)) = self.video.filter(|v| v.0 > 0 && v.1 > 0) else { return };
        if !self.host.pip(on, [w, h]) && on {
            eprintln!("atrium-player: picture-in-picture refused");
        }
    }

    fn apply_volume(&mut self) {
        let v = if self.muted { 0.0 } else { self.volume };
        if let Some(a) = self.audio.as_mut() {
            a.set_volume(v);
        }
    }

    fn ready(&mut self) {
        if !self.ready_sent {
            self.ready_sent = true;
            let (width, height) = self.video.unwrap_or((0, 0));
            self.host.emit(ToParent::Ready { duration_secs: self.duration.unwrap_or(f64::INFINITY), width, height });
        }
    }

    /// Open the sound for the media's audio track, with Limen's ticket if
    /// one has come (an embedded player plays as its parent).
    fn open_audio(&mut self) {
        let Some((rate, channels)) = self.audio_format else { return };
        match AudioOut::open(&self.audio_socket, self.host.audio_ticket(), rate, channels) {
            Ok(mut a) => {
                let v = if self.muted { 0.0 } else { self.volume };
                if v < 1.0 {
                    a.set_volume(v);
                }
                a.set_rate(self.rate);
                self.audio = Some(a);
                self.sync_paused();
            }
            // No sound for us (no grant, or no Lyra): play silent.
            Err(e) => eprintln!("atrium-player: no audio: {e}"),
        }
    }

        fn on_player(&mut self, ev: PlayerEvent) {
        match ev {
            PlayerEvent::VideoTrack { width, height, bit_depth } => {
                self.video = Some((width, height));
                self.controls.pip_button = self.host.can_pip() && width > 0 && height > 0;
                self.controls.media_info.video_size = Some((width, height));
                self.controls.media_info.bit_depth = bit_depth;
                println!("video-track {width}x{height} {bit_depth}-bit");
            }
            PlayerEvent::AudioTrack { rate, channels } => {
                self.audio_format = Some((rate, channels));
                self.controls.media_info.audio_rate = Some(rate);
                self.controls.media_info.audio_channels = channels;
                if self.audio.is_none() { self.open_audio(); }
            }
            PlayerEvent::Sandboxed(_) | PlayerEvent::Probe { .. } | PlayerEvent::Restarted => {}
            PlayerEvent::Duration(d) => {
                if self.duration.is_none() {
                    self.duration = Some(d);
                    self.controls.duration_s = d;
                }
            }
            PlayerEvent::Frame { pts_ns } => {
                self.frames += 1;
                if self.trace_start && self.frames == 1 {
                    limen::start_trace("player", "first-frame", &format!("pts_ns={pts_ns}"));
                }
                self.last_frame = Instant::now();
                self.controls.position_s = secs(pts_ns);
                self.ready();
            }
            PlayerEvent::SeekAcknowledged { epoch } => {
                if let Some((_, request, secs)) = self.pending_seek.filter(|(current, _, _)| *current == epoch) {
                    self.pending_seek = None;
                    self.host.emit(ToParent::Seeked { request, secs });
                }
            }
            PlayerEvent::Appended { track } => self.host.emit(ToParent::Appended { track }),
            PlayerEvent::Buffered { track, ranges } => {
                let r: Vec<(f64, f64)> = ranges.iter().map(|&(a, b)| (secs(a).max(0.0), secs(b).max(0.0))).collect();
                if self.shown_track.is_none_or(|t| t == track) {
                    self.shown_track = Some(track);
                    self.controls.buffered = r.clone();
                }
                self.host.emit(ToParent::Buffered { track, ranges: r.into_iter().take(RANGES_MAX).collect() });
            }
            PlayerEvent::AppendRefused { track, code } => self.host.emit(ToParent::Error { code: limen_code(code), track: Some(track) }),
            PlayerEvent::Ended => self.ended_at = Some(Instant::now()),
            PlayerEvent::Error(c) => {
                println!("error {c}");
                self.host.emit(ToParent::Error { code: limen_code(c), track: None });
                if self.player.is_none() {
                    self.done = true;
                }
            }
        }
    }

    /// One turn of the loop.
    pub fn step(&mut self) -> io::Result<()> {
        for ev in self.host.poll(Duration::ZERO) {
            self.on_host(ev)?;
        }
        let mut evs = Vec::new();
        if let Some(p) = self.player.as_mut() {
            while let Some(ev) = p.poll(Duration::from_millis(1)) {
                evs.push(ev);
            }
        }
        for ev in evs {
            self.on_player(ev);
        }
        if let Some(p) = self.player.as_mut() {
            let ended = p.ended();
            match self.audio.as_mut() {
                Some(a) => {
                    if !a.pump(p, ended) {
                        eprintln!("atrium-player: Lyra went away; playing on silent");
                        self.audio = None;
                    }
                }
                // No sound: drop it while playing so the worker keeps
                // going; paused, the ring fills and the worker waits.
                None if self.want_play && !self.suspended => while p.read_pcm(&mut self.pcm).0 > 0 {},
                None => {}
            }
        }
        self.media_session();
        let map = self.audio.as_ref().and_then(|a| a.map());
        self.sink().clock.av = map;
        self.sync_paused();
        let (released, other) = self.sink().pump(Duration::from_millis(4))?;
        if let Some(p) = self.player.as_mut() {
            for i in released {
                p.release(i);
            }
        }
        for ev in other {
            self.on_fresco(ev);
        }
        if self.sink().closed {
            self.done = true;
        }
        if self.last_counts.elapsed() >= Duration::from_millis(250) {
            let stats = &self.sink().stats;
            let counts = (stats.presented, stats.dropped);
            self.controls.media_info.presented = counts.0;
            self.controls.media_info.dropped = counts.1;
            if counts != self.reported_counts {
                self.host.emit(ToParent::FrameCounts { presented: counts.0, dropped: counts.1 });
                self.reported_counts = counts;
            }
            self.last_counts = Instant::now();
        }
        // The end: everything decoded, and the last frame's had its time.
        if let Some(t) = self.ended_at {
            let playing = self.player.as_ref().is_some_and(|p| !p.paused());
            // Decode completion can precede the last audible sample by the
            // duration of both PCM rings and the device buffer.
            let audio_done = self.audio.as_ref().is_none_or(AudioOut::drained);
            if playing && audio_done && !self.ended_sent && t.elapsed() > Duration::from_millis(300) && self.last_frame.elapsed() > Duration::from_millis(300) {
                self.ended_sent = true;
                self.ready();
                self.host.emit(ToParent::Ended);
                if self.exit_at_end {
                    self.done = true;
                }
                self.want_play = false;
                self.controls.playing = false;
                if let Some(p) = self.player.as_mut() {
                    p.set_paused(true);
                }
            }
        }
        let pos = self.player.as_ref().and_then(|p| p.position_ns());
        if pos != self.moved.0 {
            self.moved = (pos, Instant::now());
            self.waiting_sent = false;
        } else if self.want_play && !self.suspended && !self.ended_sent && !self.waiting_sent && self.moved.1.elapsed() >= WAITING_AFTER {
            self.waiting_sent = true;
            let at = pos.map_or(self.controls.position_s, secs).max(0.0);
            self.host.emit(ToParent::Waiting { secs: at });
        }
        if self.want_play && !self.suspended && self.last_time.elapsed() >= Duration::from_millis(1000 / TIME_HZ_MAX as u64) {
            self.last_time = Instant::now();
            if let Some(t) = self.player.as_ref().and_then(|p| p.position_ns()) {
                self.host.emit(ToParent::Time { secs: secs(t).max(0.0) });
            }
        }
        if let Some(p) = self.player.as_ref() {
            let t = p.position_ns().unwrap_or(ns(self.controls.position_s));
            let now: Vec<String> = p.cues_at(t).into_iter().map(str::to_string).collect();
            if now != self.controls.subtitles {
                self.controls.subtitles = now;
            }
        }
        let display_title = if !self.media_metadata.0.is_empty() {
            &self.media_metadata.0
        } else {
            &self.session_name
        };
        if self.controls.title != *display_title {
            self.controls.title.clear();
            self.controls.title.push_str(display_title);
        }
        self.controls.volume = self.volume;
        self.controls.muted = self.muted;
        self.controls.rate = self.rate;
        self.controls.subtitles_on = self.subtitles != Subtitles::None;
        let mut c = std::mem::replace(&mut self.controls, Controls::new((0, 0)));
        let r = c.draw(&mut self.sink().conn);
        self.controls = c;
        r
    }

    fn on_fresco(&mut self, ev: Event) {
        let action = match ev {
            Event::Resized { width, height, scale, .. } => {
                self.controls.size = (width, height);
                if scale > 0.0 {
                    self.controls.scale = scale;
                }
                None
            }
            Event::Appearance(a) => {
                self.controls.theme = pergola::window::theme_for(&a);
                None
            }
            Event::PointerMotion { x, y, .. } => self.controls.motion(x, y),
            Event::PointerButton { x, y, button: 1, pressed: true, .. } => self.controls.press(x, y),
            Event::PointerButton { button: 1, pressed: false, .. } => {
                self.controls.release();
                None
            }
            // A held key repeats only for steps and volume, not toggles.
            Event::Key { hid_usage, pressed: true, modifiers, repeat, .. }
                if !repeat || crate::controls::repeats(hid_usage) => self.controls.key(hid_usage, modifiers),
            _ => None,
        };
        match action {
            Some(Action::Toggle) => self.set_playing(!self.want_play),
            Some(Action::Seek(f)) => {
                let d = self.controls.duration_s;
                self.seek(f * d, true);
            }
            Some(Action::Step(s)) => {
                let to = self.controls.position_s + s;
                self.seek(to, true);
            }
            Some(Action::Volume(d)) => {
                self.volume = (self.volume + d).clamp(0.0, 1.0);
                self.muted = false;
                self.controls.volume = self.volume;
                self.controls.muted = false;
                self.apply_volume();
                self.host.emit(ToParent::Volume { volume: self.volume, muted: self.muted });
            }
            Some(Action::SetVolume(v)) => {
                self.volume = v.clamp(0.0, 1.0);
                self.muted = false;
                self.controls.volume = self.volume;
                self.controls.muted = false;
                self.apply_volume();
                self.host.emit(ToParent::Volume { volume: self.volume, muted: self.muted });
            }
            Some(Action::ToggleMute) => {
                self.muted = !self.muted;
                self.controls.muted = self.muted;
                self.apply_volume();
                self.host.emit(ToParent::Volume { volume: self.volume, muted: self.muted });
            }
            Some(Action::ToggleSubtitles) => {
                if self.subtitles == Subtitles::None {
                    self.subtitles = self.subtitles_were;
                } else {
                    self.subtitles_were = self.subtitles;
                    self.subtitles = Subtitles::None;
                }
                self.controls.subtitles_on = self.subtitles != Subtitles::None;
                if let Some(p) = self.player.as_mut() {
                    p.set_subtitles(self.subtitles);
                }
            }
            Some(Action::SetRate(r)) => {
                self.set_rate(r);
            }
            // Only what the page said it handles.
            Some(Action::PageAction(a)) if self.page_actions & a != 0 => self.host.emit(ToParent::Action { action: a }),
            Some(Action::TogglePip) => self.request_pip(!self.pip),
            Some(Action::ToggleFullscreen) => {
                let fill = !self.sink().fill_frame;
                self.sink().set_fill_frame(fill);
                self.controls.fullscreen = fill;
            }
            Some(Action::ToggleInfo) | Some(Action::PageAction(_)) | None => {}
        }
    }
}
