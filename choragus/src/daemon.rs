//! choragusd: the front door apps use for sound (lyra-v1.md §3–5).
//!
//! For each app connection: identity from the peer uid ([`crate::identity`]),
//! `Hello` → `Welcome`, then the app's streams. choragusd owns policy (roles,
//! ducking, the seat, the app's own volume) and composes each stream's level
//! into one `SetGain` for lyrad. It brokers each stream's ring fd from lyrad
//! to the app, and forwards lyrad's events (flushed, drained, underrun) to the
//! app that owns the stream. An app can name only its own streams.
//!
//! The volume UI connects to `audio-control/` ([`serve_control`]): it lists its
//! user's apps that are playing and sets the user's level per app, the master
//! and the output (lyra-v1.md §7). Those levels persist ([`crate::volumes`]).
//! A stream plays at `policy × app's own volume × user's app level × master`.
//!
//! limend connects to `audio-attribution/` ([`serve_attribution`]) for
//! tickets: an embedded player that says one in `Hello` plays as its parent
//! app, and only if the parent holds `audio` (lyra-v1.md §4, decision 4).

use crate::app::{role_from_wire, CAP_ATTRIBUTION, CAP_AUDIO, CAP_CONTROL, CAP_DEVICE, CAP_GAMEMODE, CAP_MEDIA};
use crate::gamemode::{
    baseline_target_fill_frames, clamp_ttl_ms, gamemode_target_fill_frames, recv_msg, send_msg,
    valid_owner, GameModeHold, Reply, Request, MAX_COMPANION_UIDS, MAX_LEASES,
};
use crate::media::MediaRegistry;
use crate::grant::GrantStore;
use crate::policy::{Device, DeviceKind, Session, Stream};
use crate::volumes::{clamp, Level, OutputSettings, VolumeStore};
use lyra_protocol::fdpass::{recv_fd, send_fd};
use lyra_protocol::wire::{
    self, AppEntry, DenyCode, FromAttribution, FromControl, FromDevice, FromEngine, FromMedia, MediaAction, NowPlaying,
    Output, OutputKind, Role as WireRole, VolumeMode, SessionState, Ticket, ToApp, ToAttribution, ToChoragus, ToControl, ToDevice,
    ToEngine, ToMedia,
};
use portcullis_peer::AppRegistry;
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Level for a stream held silent (seat switch), in dB.
pub const HELD_DB: f32 = -120.0;

/// Maximum concurrent connections accepted on `audio-gamemode.sock`.
const MAX_GAMEMODE_CONNECTIONS: usize = 16;

pub struct Config {
    /// `(socket path, capability bits it allows)`.
    pub listeners: Vec<(String, u8)>,
    pub lyrad: String,
    pub registry: Option<String>,
    /// Users' Portcullis policies (`<base>/<user>/policy.toml`); else `grants`.
    pub policy_base: Option<String>,
    pub grants: GrantStore,
    /// Gate streams on the seat's active session (`seat_path`).
    pub seat: bool,
    pub seat_path: String,
    /// Identity only from the registry (the service).
    pub strict: bool,
    /// What lyrad plays at (sent in `Welcome`).
    pub device_rate: u32,
    pub device_channels: u8,
    pub period_frames: u32,
    /// Where users' volumes persist (`<dir>/<user>.toml`); `None`: memory only.
    pub state_dir: Option<String>,
    /// System A2DP driver admitted on the external-device socket.
    pub device_driver_uid: Option<u32>,
    /// limend's uid: the only peer served on the attribution socket.
    pub limen_uid: Option<u32>,
    /// moderamend's uid: the only peer served on the Game Mode control socket.
    pub moderamen_uid: Option<u32>,
}

/// Where the system's own session components are (portcullis-trust's
/// `COMPONENTS_DIR`): root's, on every installed system.
const COMPONENTS_DIR: &str = "/usr/local/share/atrium/apps";

impl Config {
    /// What `(person, app id)` is granted, asked for `uid`. A session
    /// component (the bar, the shelf) is part of the system and in nobody's
    /// policy: it has what its own manifest says. The registry line tells it
    /// from an app installed under the same id.
    fn grant_to(&self, registry: Option<&AppRegistry>, uid: u32) -> impl Fn(&str, &str) -> u8 + '_ {
        let component = registry.is_some_and(|r| r.is_session(uid));
        move |user, app_id| match &self.policy_base {
            Some(_) if component => GrantStore::of_component(COMPONENTS_DIR, app_id),
            Some(base) => GrantStore::load_portcullis(base, user).granted(app_id),
            None => self.grants.granted(app_id),
        }
    }
}

/// Tickets one limend connection may hold at once.
pub const MAX_TICKETS: usize = 256;

/// A ticket limend asked for: who may present it, and whom it plays as.
struct TicketRec {
    child_uid: u32,
    user: String,
    app_id: String,
    /// The limend connection that holds it.
    limen: u64,
    /// Presented already (it works once), and by which app connection.
    used: bool,
    conn: Option<u64>,
}

struct StreamRec {
    conn: u64,
    uid: u32,
    user: String,
    app_id: String,
    label: String,
    role: WireRole,
    tag: u32,
    rate: u32,
    ring_frames: u64,
    ring_bytes: usize,
    baseline_fill_frames: u64,
    target_fill_frames: u64,
    duck_protected: bool,
    policy_db: f32,
    app_gain: f32,
    /// The user's level × master for this app, linear (from [`VolumeStore`]).
    user_gain: f32,
    held: bool,
    sent_db: Option<f32>,
    /// Whether lyrad was told the stream goes through virtual surround.
    sent_spatial: Option<bool>,
    /// For an alarm stream, the `AlarmFloored` last sent to its app.
    sent_floored: Option<bool>,
    open: bool,
}

struct AppConn {
    writer: UnixStream,
    streams: Vec<u32>,
}

/// A volume UI connection.
struct ControlConn {
    writer: UnixStream,
    user: String,
}

/// A now-playing connection (`media-control/`): Forum's bar, forum-wm, the
/// lock screen, or the system audio-device driver (`user: None`, scoped to the
/// active seat's user with `lock_screen: true`).
struct MediaConn {
    writer: UnixStream,
    user: Option<String>,
    lock_screen: bool,
    /// What it was last told, so it hears only changes.
    last: Option<Option<NowPlaying>>,
}

/// An external output (lyra-external-device.md): a device driver's output,
/// known to the volume UI by its output id, to lyrad by `engine`.
struct ExtOutput {
    persistent_id: u64,
    name: String,
    kind: OutputKind,
    hw_volume: bool,
    /// lyrad's id for the device now (a new one after each reconfiguration),
    /// and the one it replaces until lyrad has the new one.
    engine: u32,
    old_engine: Option<u32>,
    /// The driver's connection while it is there.
    writer: Option<UnixStream>,
    /// Gone, waiting the grace period out: which time it went.
    gone: Option<u64>,
    /// Shown as an output (lyrad had it at least once).
    listed: bool,
    /// The output that was current when this one took over.
    previous: crate::policy::DeviceId,
}

/// A device announced again within this long keeps its output.
const DEVICE_GRACE: Duration = Duration::from_secs(2);

/// Where an output's volume goes: the user's `setting`, else the device's
/// control when it has one (`hw`), else the mix. `Hardware` without a
/// control is `Digital`. Headphone dongles with no control of their own stay
/// `Digital` unless the user says `Fixed`: 100% into headphones is too loud.
pub fn resolve_volume_mode(setting: Option<VolumeMode>, hw: bool) -> VolumeMode {
    match setting {
        Some(VolumeMode::Fixed) => VolumeMode::Fixed,
        Some(VolumeMode::Digital) => VolumeMode::Digital,
        Some(VolumeMode::Hardware) | None if hw => VolumeMode::Hardware,
        _ => VolumeMode::Digital,
    }
}

/// An alarm stream's gain from the person's levels (clock.md §5): none of
/// the per-app level or mute, the master only above [`wire::ALARM_FLOOR`].
/// Whether the app `app_id` (by the registry) may open a stream of
/// `role`: only the alarm surface rings, only Music plays as Music.
pub fn role_allowed(role: WireRole, app_id: &str) -> bool {
    match role {
        WireRole::Alarm => app_id == wire::ALARM_APP,
        WireRole::Music => app_id == wire::MUSIC_APP,
        _ => true,
    }
}

pub fn alarm_in_mix(mode: VolumeMode, master: f32, muted: bool) -> f32 {
    match mode {
        // The master applies in the mix: never below the floor, muted or not.
        VolumeMode::Digital => (if muted { 0.0 } else { master }).max(wire::ALARM_FLOOR),
        // The device or amplifier sets the level (send_device_volume
        // lifts a muted Hardware output to the floor while an alarm plays).
        VolumeMode::Fixed | VolumeMode::Hardware => 1.0,
    }
}

/// Whether an alarm plays only because of the floor: the person's master
/// (muted, or below [`wire::ALARM_FLOOR`]) would have left it quieter. A
/// Fixed output's level is the amplifier's, unknown here, so never.
pub fn alarm_floored(mode: VolumeMode, master: f32, muted: bool) -> bool {
    match mode {
        VolumeMode::Digital | VolumeMode::Hardware => muted || master < wire::ALARM_FLOOR,
        VolumeMode::Fixed => false,
    }
}

/// The master's share of a stream's gain in the mix: all of it on a Digital
/// output, none on a Hardware one (the device applies it) or a Fixed one
/// (the amplifier's knob is the volume), except that mute still silences a
/// Fixed output.
pub fn master_in_mix(mode: VolumeMode, master_gain: f32, muted: bool) -> f32 {
    match mode {
        VolumeMode::Digital => master_gain,
        VolumeMode::Fixed if muted => 0.0,
        VolumeMode::Fixed | VolumeMode::Hardware => 1.0,
    }
}

struct State {
    sess: Session,
    ext: HashMap<u32, ExtOutput>,
    /// lyrad device id → output id, until lyrad answers `AddDevice`.
    pending_devices: HashMap<u32, u32>,
    next_output: u32,
    next_engine: u32,
    gone_seq: u64,
    /// The user whose volume a device's own volume control moves when there
    /// is no seat (development): the last one to connect.
    last_user: Option<String>,
    media: MediaRegistry,
    media_conns: HashMap<u64, MediaConn>,
    volumes: VolumeStore,
    /// The outputs' balance (system-wide), and where it is kept.
    outputs: OutputSettings,
    state_dir: Option<String>,
    /// The device's channel count, as lyrad last reported it.
    device_channels: u8,
    /// The built-in card lyrad has open: its name, and whether it has a
    /// volume control of its own (`FromEngine::BuiltIn`).
    builtin_card: String,
    builtin_hw: bool,
    /// The seat file, when streams are gated on the active session.
    seat: Option<String>,
    controls: HashMap<u64, ControlConn>,
    tickets: HashMap<Ticket, TicketRec>,
    lyrad: UnixStream,
    next_stream: u32,
    next_conn: u64,
    period_frames: u32,
    streams: HashMap<u32, StreamRec>,
    apps: HashMap<u64, AppConn>,
    gamemode_leases: HashMap<(String, u32), GameModeHold>,
    /// Whether an alarm stream was open when the device's volume was last
    /// sent (a Hardware output is lifted to the floor while one rings).
    alarm_sent: bool,
}

impl State {
    fn total_db(r: &StreamRec) -> f32 {
        let g = r.app_gain * r.user_gain;
        if r.held || g <= 0.0 {
            return HELD_DB;
        }
        (r.policy_db + 20.0 * g.log10()).max(HELD_DB)
    }

    /// Re-run policy and send lyrad the level of every stream whose level changed.
    fn recompute(&mut self) {
        let keys: Vec<(u32, String, String)> =
            self.streams.iter().map(|(id, r)| (*id, r.user.clone(), r.app_id.clone())).collect();
        for (id, user, app) in keys {
            // The master is applied in the mix only for a Digital output: a
            // Hardware one takes it on the device (twice would attenuate
            // twice), a Fixed one stays at 100% (the amplifier's knob).
            let mode = self.current_volume_mode();
            let v = self.volumes.user(&user);
            let alarm = self.streams.get(&id).is_some_and(|r| r.role == WireRole::Alarm);
            if alarm {
                let floored = alarm_floored(mode, v.master_gain(), v.master_muted);
                let _ = v;
                if let Some(r) = self.streams.get_mut(&id) {
                    if r.open && r.sent_floored != Some(floored) {
                        r.sent_floored = Some(floored);
                        let conn = r.conn;
                        self.to_app(conn, &ToApp::AlarmFloored { stream: id, floored });
                    }
                }
            }
            let v = self.volumes.user(&user);
            let g = if alarm {
                alarm_in_mix(mode, v.master_gain(), v.master_muted)
            } else {
                v.app(&app).gain() * master_in_mix(mode, v.master_gain(), v.master_muted)
            };
            if let Some(r) = self.streams.get_mut(&id) {
                r.user_gain = g;
            }
        }
        for d in self.sess.resolve() {
            if let Some(r) = self.streams.get_mut(&d.stream) {
                r.policy_db = d.gain_db;
            }
        }
        let ringing = self.streams.values().any(|r| r.role == WireRole::Alarm);
        if ringing != self.alarm_sent {
            self.alarm_sent = ringing;
            self.send_device_volume();
        }
        let mut sends = Vec::new();
        for (id, r) in self.streams.iter_mut() {
            // Pro streams (production, measurement) never go through virtual
            // surround, nor do the apps the user opted out. Sent before the
            // stream's first level, so it is never heard the other way.
            let spatial = r.role != WireRole::Pro && self.volumes.user(&r.user).app(&r.app_id).spatial;
            if r.sent_spatial != Some(spatial) {
                r.sent_spatial = Some(spatial);
                sends.push(ToEngine::SetStreamSpatial { stream: *id, on: spatial });
            }
            let db = Self::total_db(r);
            if r.sent_db.map_or(true, |s| (s - db).abs() > 1e-4) {
                r.sent_db = Some(db);
                sends.push(ToEngine::SetGain { stream: *id, db });
            }
        }
        for m in sends {
            let _ = wire::send(&mut self.lyrad, &m);
        }
    }

    fn to_app(&mut self, conn: u64, msg: &ToApp) {
        if let Some(a) = self.apps.get_mut(&conn) {
            if wire::send(&mut a.writer, msg).is_err() {
                // A stuck or gone app: hang up; its reader thread cleans up.
                let _ = a.writer.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn close_stream(&mut self, id: u32) {
        if let Some(r) = self.streams.remove(&id) {
            if let Some(a) = self.apps.get_mut(&r.conn) {
                a.streams.retain(|s| *s != id);
            }
            self.sess.close(id);
            let _ = wire::send(&mut self.lyrad, &ToEngine::Close { stream: id });
            self.recompute();
            if r.open {
                self.notify_controls(Some(&r.user));
            }
        }
    }

    fn owns(&self, conn: u64, stream: u32) -> bool {
        self.streams.get(&stream).is_some_and(|r| r.conn == conn && r.open)
    }

    fn outputs_msg(&self) -> FromControl {
        let outputs = self.sess.devices.iter()
            .map(|d| {
                let key = self.output_key(d);
                Output {
                    id: d.id,
                    volume: self.volume_mode(d),
                    volume_setting: self.outputs.volume_mode(&self.volume_key(d)),
                    hw_volume: self.has_hw_volume(d),
                    balance: self.outputs.balance(&key),
                    channels: self.outputs.layout(&key),
                    spatial: self.outputs.spatial(&key),
                    name: self.output_label(d),
                }
            })
            .collect();
        FromControl::Outputs { current: self.sess.default_device, outputs }
    }

    /// Tell lyrad the current output's balance, speaker layout and virtual
    /// surround.
    fn send_balance(&mut self) {
        let sink = self.sess.default_device;
        let name = self.sess.devices.iter().find(|d| d.id == sink).map(|d| self.output_key(d)).unwrap_or_default();
        let (balance, channels) = (self.outputs.balance(&name), self.outputs.layout(&name));
        let _ = wire::send(&mut self.lyrad, &ToEngine::SetBalance { sink, balance });
        let _ = wire::send(&mut self.lyrad, &ToEngine::SetLayout { sink, channels });
        let on = self.outputs.spatial(&name);
        let _ = wire::send(&mut self.lyrad, &ToEngine::SetSpatial { sink, on });
    }

    /// Whether `user`'s session is the active one (always, without a seat).
    fn active(&self, user: &str) -> bool {
        match &self.seat {
            Some(p) => portcullis_peer::seat::active_at(p).as_deref() == Some(user),
            None => true,
        }
    }

    /// `user`'s apps with a stream open, for the volume UI.
    fn apps_for(&mut self, user: &str) -> FromControl {
        let mut apps: Vec<AppEntry> = Vec::new();
        if self.active(user) {
            let mut ids: Vec<&u32> = self.streams.iter().filter(|(_, r)| r.user == user && r.open).map(|(id, _)| id).collect();
            ids.sort();
            let recs: Vec<(String, String, WireRole)> = ids.iter()
                .map(|id| { let r = &self.streams[id]; (r.app_id.clone(), r.label.clone(), r.role) }).collect();
            for (app_id, label, role) in recs {
                if let Some(e) = apps.iter_mut().find(|e| e.app_id == app_id) {
                    e.streams = e.streams.saturating_add(1);
                    continue;
                }
                if apps.len() >= wire::MAX_CONTROL_APPS {
                    continue;
                }
                let l = self.volumes.user(user).app(&app_id);
                let mut shown = app_id.clone();
                shown.truncate(wire::MAX_APP_ID);
                apps.push(AppEntry { app_id: shown, label, role, volume: l.volume, muted: l.muted, streams: 1, spatial: l.spatial });
            }
        }
        let v = self.volumes.user(user);
        FromControl::Apps { master: v.master, master_muted: v.master_muted, apps }
    }

    fn to_control(&mut self, conn: u64, msg: &FromControl) {
        if let Some(c) = self.controls.get_mut(&conn) {
            if wire::send(&mut c.writer, msg).is_err() {
                let _ = c.writer.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// Tell `user`'s volume UIs (or everyone's, for `None`) the list changed.
    fn notify_controls(&mut self, user: Option<&str>) {
        let conns: Vec<(u64, String)> = self.controls.iter()
            .filter(|(_, c)| user.map_or(true, |u| c.user == u))
            .map(|(id, c)| (*id, c.user.clone())).collect();
        for (conn, u) in conns {
            let m = self.apps_for(&u);
            self.to_control(conn, &m);
        }
    }

    fn prune_expired_gamemode(&mut self, now: Instant) -> bool {
        let before = self.gamemode_leases.len();
        self.gamemode_leases.retain(|_, h| !h.is_expired(now));
        self.gamemode_leases.len() != before
    }

    fn apply_gamemode_streams(&mut self, now: Instant) {
        self.prune_expired_gamemode(now);
        let mut duck_changed = false;
        for (id, r) in self.streams.iter_mut() {
            let active = self
                .gamemode_leases
                .get(&(r.user.clone(), r.uid))
                .is_some_and(|h| !h.is_expired(now));
            r.target_fill_frames = if active {
                gamemode_target_fill_frames(
                    r.rate,
                    self.period_frames,
                    r.baseline_fill_frames,
                    r.ring_frames,
                )
            } else {
                r.baseline_fill_frames
            };
            if r.duck_protected != active {
                r.duck_protected = active;
                if self.sess.set_duck_protected(*id, active) {
                    duck_changed = true;
                }
            }
        }
        if duck_changed {
            self.recompute();
        }
    }

    fn companion_uids_for(
        &mut self,
        owner: &str,
        exclude_uid: Option<u32>,
        now: Instant,
    ) -> Vec<u32> {
        self.prune_expired_gamemode(now);
        // Any UID actively running a `Role::Game` stream belongs to a game
        // rather than a background audio companion; exclude it even if it also
        // holds a `Media` or `Communication` stream (e.g. menu music / voice).
        let game_uids: HashSet<u32> = self
            .streams
            .values()
            .filter(|r| r.open && r.user == owner && r.role == WireRole::Game)
            .map(|r| r.uid)
            .collect();
        let mut uids: Vec<u32> = self
            .streams
            .values()
            .filter(|r| {
                r.open
                    && r.user == owner
                    && Some(r.uid) != exclude_uid
                    && !game_uids.contains(&r.uid)
                    && matches!(
                        r.role,
                        WireRole::Communication | WireRole::Media | WireRole::Pro | WireRole::Music
                    )
            })
            .map(|r| r.uid)
            .collect();
        uids.sort_unstable();
        uids.dedup();
        uids.truncate(MAX_COMPANION_UIDS);
        uids
    }

    fn handle_gamemode_req(&mut self, conn_id: u64, req: Request, now: Instant) -> Reply {
        match req {
            Request::QueryCompanions { owner, exclude_uid } => {
                if !valid_owner(&owner) {
                    return Reply::Denied { reason: "invalid owner".into() };
                }
                let companion_uids = self.companion_uids_for(&owner, exclude_uid, now);
                Reply::Companions { owner, companion_uids }
            }
            Request::AcquireLease { lease_id, owner, game_uid, ttl_ms }
            | Request::RefreshLease { lease_id, owner, game_uid, ttl_ms } => {
                if lease_id == 0 || game_uid == 0 {
                    return Reply::Denied {
                        reason: "invalid lease_id or game_uid".into(),
                    };
                }
                if !valid_owner(&owner) {
                    return Reply::Denied { reason: "invalid owner".into() };
                }
                self.prune_expired_gamemode(now);
                let key = (owner.clone(), game_uid);
                if !self.gamemode_leases.contains_key(&key) && self.gamemode_leases.len() >= MAX_LEASES {
                    return Reply::Denied { reason: "lease limit reached".into() };
                }
                let ttl = clamp_ttl_ms(ttl_ms);
                self.gamemode_leases.insert(
                    key,
                    GameModeHold {
                        lease_id,
                        conn_id,
                        owner: owner.clone(),
                        game_uid,
                        expires_at: now + Duration::from_millis(ttl),
                    },
                );
                self.apply_gamemode_streams(now);
                let mut affected_streams = 0usize;
                let mut first_target = None;
                for r in self.streams.values() {
                    if r.open && r.user == owner && r.uid == game_uid {
                        affected_streams += 1;
                        if first_target.is_none() {
                            first_target = Some(r.target_fill_frames);
                        }
                    }
                }
                let target_fill_frames = first_target.unwrap_or_else(|| {
                    gamemode_target_fill_frames(48_000, self.period_frames, 48_000 / 20, 4096)
                });
                Reply::LeaseOk {
                    lease_id,
                    expires_in_ms: ttl,
                    affected_streams,
                    target_fill_frames,
                }
            }
            Request::ReleaseLease { lease_id, owner } => {
                if !valid_owner(&owner) {
                    return Reply::Denied { reason: "invalid owner".into() };
                }
                self.prune_expired_gamemode(now);
                self.gamemode_leases
                    .retain(|_, h| !(h.owner == owner && (lease_id == 0 || h.lease_id == lease_id)));
                self.apply_gamemode_streams(now);
                Reply::Released { lease_id }
            }
        }
    }

    fn release_gamemode_for_conn(&mut self, conn_id: u64, now: Instant) {
        let mut removed = self.prune_expired_gamemode(now);
        let before = self.gamemode_leases.len();
        self.gamemode_leases.retain(|_, h| h.conn_id != conn_id);
        removed |= self.gamemode_leases.len() != before;
        if removed {
            self.apply_gamemode_streams(now);
        }
    }
}

impl State {
    /// What `conn` should see now: its user's active session (or the active
    /// seat's user for a system device driver), if that user is the seat's;
    /// titles only off the lock screen or if the user allows.
    fn now_playing_for(&mut self, conn: u64) -> Option<NowPlaying> {
        let (bound_user, lock) = self.media_conns.get(&conn).map(|c| (c.user.clone(), c.lock_screen))?;
        let user = match bound_user {
            Some(u) => u,
            None => self.volume_user()?,
        };
        if !self.active(&user) {
            return None;
        }
        let titles = !lock || self.volumes.user(&user).lock_titles;
        self.media.now_playing(&user, titles)
    }

    fn to_media(&mut self, conn: u64, msg: &FromMedia) {
        if let Some(c) = self.media_conns.get_mut(&conn) {
            if wire::send(&mut c.writer, msg).is_err() {
                let _ = c.writer.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// Tell `user`'s now-playing connections (or everyone's) what changed.
    fn notify_media(&mut self, user: Option<&str>) {
        let conns: Vec<u64> = self.media_conns.iter()
            .filter(|(_, c)| match (&c.user, user) {
                (Some(cu), Some(u)) => cu == u,
                _ => true,
            })
            .map(|(id, _)| *id).collect();
        for conn in conns {
            let np = self.now_playing_for(conn);
            let c = self.media_conns.get_mut(&conn).unwrap();
            if c.last.as_ref() == Some(&np) {
                continue;
            }
            c.last = Some(np.clone());
            self.to_media(conn, &FromMedia::NowPlaying(np));
        }
    }
}

impl State {
    /// The key an output's settings are kept under.
    fn output_key(&self, d: &Device) -> String {
        if let Some(e) = self.ext.get(&d.id) {
            return format!("device-{:016x}", e.persistent_id);
        }
        match d.kind {
            DeviceKind::Speakers => "Speakers",
            DeviceKind::Headset => "Headset",
            DeviceKind::Hdmi => "HDMI",
            DeviceKind::External => "External",
        }
        .to_string()
    }

    /// The name the volume UI shows.
    fn output_label(&self, d: &Device) -> String {
        match self.ext.get(&d.id) {
            Some(e) => e.name.clone(),
            None => self.output_key(d),
        }
    }

    /// lyrad's id for an output (0: the built-in device).
    fn engine_output(&self, id: crate::policy::DeviceId) -> u32 {
        self.ext.get(&id).map_or(0, |e| e.engine)
    }

    /// The output's device has a volume control of its own: an external
    /// device that said so, or the built-in card when lyrad found one.
    fn has_hw_volume(&self, d: &Device) -> bool {
        match self.ext.get(&d.id) {
            Some(e) => e.hw_volume && e.writer.is_some(),
            None => self.builtin_hw,
        }
    }

    /// Where an output's volume mode is kept: by card for the built-in device
    /// (the default unit can be any card, e.g. a USB DAC), else the output.
    fn volume_key(&self, d: &Device) -> String {
        if !self.ext.contains_key(&d.id) && !self.builtin_card.is_empty() {
            return format!("card:{}", self.builtin_card);
        }
        self.output_key(d)
    }

    /// Where the output's volume is applied (lyra-hires.md §5): the user's
    /// choice, else the device's control when it has one, else the mix.
    /// `Hardware` needs a control; without one it is `Digital`.
    fn volume_mode(&self, d: &Device) -> VolumeMode {
        resolve_volume_mode(self.outputs.volume_mode(&self.volume_key(d)), self.has_hw_volume(d))
    }

    /// The current output's volume mode.
    fn current_volume_mode(&self) -> VolumeMode {
        let id = self.sess.default_device;
        self.sess.devices.iter().find(|d| d.id == id).map_or(VolumeMode::Digital, |d| self.volume_mode(d))
    }

    /// Whose master volume a device's volume control moves: the seat's
    /// user, or (without a seat) the last user to connect.
    fn volume_user(&self) -> Option<String> {
        match &self.seat {
            Some(p) => portcullis_peer::seat::active_at(p),
            None => self.last_user.clone(),
        }
    }

    /// Tell the current output's device its volume, if it has a control:
    /// the master for a Hardware output, 100% for a Fixed or Digital one (so
    /// a control left low earlier doesn't hold the level down).
    fn send_device_volume(&mut self) {
        let id = self.sess.default_device;
        let Some(d) = self.sess.devices.iter().find(|d| d.id == id).copied() else { return };
        if !self.has_hw_volume(&d) {
            return;
        }
        let volume = match self.volume_mode(&d) {
            VolumeMode::Hardware => {
                let Some(user) = self.volume_user() else { return };
                let v = self.volumes.user(&user);
                let level = if v.master_muted { 0.0 } else { v.master };
                // A ringing alarm lifts the device to the floor.
                let ringing = self.streams.values().any(|r| r.role == WireRole::Alarm && r.user == user);
                if ringing { level.max(wire::ALARM_FLOOR) } else { level }
            }
            VolumeMode::Fixed | VolumeMode::Digital => 1.0,
        };
        if let Some(e) = self.ext.get_mut(&id) {
            if let Some(w) = e.writer.as_mut() {
                let _ = wire::send(w, &FromDevice::SetVolume { volume });
            }
        } else {
            let _ = wire::send(&mut self.lyrad, &ToEngine::SetHwVolume { volume });
        }
    }

    /// Make the session's current output lyrad's, and tell everyone.
    fn use_output(&mut self) {
        let engine = self.engine_output(self.sess.default_device);
        let _ = wire::send(&mut self.lyrad, &ToEngine::UseOutput { device: engine });
        self.send_balance();
        self.send_device_volume();
        self.recompute();
        let m = self.outputs_msg();
        for c in self.controls.keys().copied().collect::<Vec<_>>() {
            self.to_control(c, &m);
        }
    }

    /// The grace period ran out: the output goes. If it was current, the one
    /// before it comes back, and if it was headphones, what was playing pauses
    /// (it would otherwise carry on through the speakers).
    fn remove_output(&mut self, id: u32) {
        let Some(e) = self.ext.remove(&id) else { return };
        let _ = wire::send(&mut self.lyrad, &ToEngine::RemoveDevice { device: e.engine });
        let was_current = self.sess.default_device == id;
        self.sess.devices.retain(|d| d.id != id);
        eprintln!("choragusd: output '{}' gone", e.name);
        if was_current {
            let back = if self.sess.devices.iter().any(|d| d.id == e.previous) { e.previous } else { 0 };
            self.sess.default_device = back;
            if matches!(e.kind, OutputKind::Headphones | OutputKind::Headset) {
                if let Some(user) = self.volume_user() {
                    let playing = self.media.active(&user).is_some_and(|(_, s)| s.state == SessionState::Playing);
                    if playing {
                        if let Some((conn, m)) = self.media.control(&user, MediaAction::Pause, None, None) {
                            self.to_app(conn, &m);
                        }
                    }
                }
            }
        }
        self.use_output();
    }

    /// lyrad made the device: hand it to the driver, and show or switch the output.
    fn device_added(&mut self, engine: u32, ring_frames: u64, ring: &std::os::fd::OwnedFd, page: &std::os::fd::OwnedFd) {
        let Some(id) = self.pending_devices.remove(&engine) else {
            let _ = wire::send(&mut self.lyrad, &ToEngine::RemoveDevice { device: engine });
            return;
        };
        let current = self.sess.default_device == id;
        let Some(e) = self.ext.get_mut(&id).filter(|e| e.engine == engine && e.writer.is_some()) else {
            let _ = wire::send(&mut self.lyrad, &ToEngine::RemoveDevice { device: engine });
            return;
        };
        let w = e.writer.as_mut().unwrap();
        let sent = wire::send(w, &FromDevice::Ready { device: id, ring_frames }).is_ok()
            && send_fd(w.as_raw_fd(), ring.as_raw_fd()).is_ok()
            && send_fd(w.as_raw_fd(), page.as_raw_fd()).is_ok();
        if !sent {
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
        if let Some(old) = e.old_engine.take() {
            // A reconfiguration: the same output, a new lyrad device.
            if current {
                let _ = wire::send(&mut self.lyrad, &ToEngine::UseOutput { device: engine });
            }
            let _ = wire::send(&mut self.lyrad, &ToEngine::RemoveDevice { device: old });
            self.send_device_volume();
            return;
        }
        if e.listed {
            return;
        }
        e.listed = true;
        let takes_over = matches!(e.kind, OutputKind::Headphones | OutputKind::Headset);
        let kind = if takes_over { DeviceKind::Headset } else { DeviceKind::External };
        eprintln!("choragusd: output '{}' added{}", e.name, if takes_over { "; now current" } else { "" });
        if takes_over {
            e.previous = self.sess.default_device;
        }
        self.sess.devices.push(Device { id, kind });
        if takes_over {
            self.sess.default_device = id;
        }
        self.use_output();
    }
}

type Shared = Arc<Mutex<State>>;

/// Handle one app connection to its end.
fn serve_app(mut app: UnixStream, state: Shared, cfg: Arc<Config>, socket_caps: u8) {
    let uid = match lyra_protocol::peer::peer_uid(app.as_raw_fd()) {
        Ok(u) => u,
        Err(_) => return,
    };
    let _ = app.set_read_timeout(Some(Duration::from_secs(5)));
    let ticket = match wire::recv(&mut app) {
        Ok(ToChoragus::Hello { ticket, .. }) => ticket,
        _ => return,
    };
    let _ = app.set_read_timeout(None);
    let registry = cfg.registry.as_deref().map(|p| AppRegistry::load(p).unwrap_or_default());
    let grant = cfg.grant_to(registry.as_ref(), uid);
    let verified = match ticket {
        // An embedded player: it plays as the parent the ticket names, with
        // the parent's grant. (Its own jail reached this socket only because
        // its own manifest holds `audio`.) A ticket works once, only for the
        // uid limend said, and only while limend's embed lives.
        Some(t) => {
            let mut st = state.lock().unwrap();
            match st.tickets.get_mut(&t) {
                Some(r) if r.child_uid == uid && !r.used => {
                    r.used = true;
                    let (user, app_id) = (r.user.clone(), r.app_id.clone());
                    let caps = grant(&user, &app_id) & socket_caps;
                    eprintln!("choragusd: uid {uid} plays as '{app_id}' (user {user}) by attribution ticket");
                    Some(crate::identity::Verified { app_id, user, caps })
                }
                _ => None,
            }
        }
        None => {
            // In development (no registry, not strict) the "hello" app id is the uid's user.
            let claimed = portcullis_peer::username(uid).unwrap_or_default();
            crate::identity::resolve(uid, &claimed, registry.as_ref(), cfg.strict, socket_caps, grant)
        }
    };
    let Some(v) = verified.filter(|v| v.caps & CAP_AUDIO != 0) else {
        eprintln!("choragusd: uid {uid} refused (not in the registry, or no audio grant)");
        let _ = wire::send(&mut app, &ToApp::Denied { tag: 0, code: DenyCode::NotGranted });
        return;
    };
    let device_channels = state.lock().unwrap().device_channels;
    let welcome = ToApp::Welcome { device_rate: cfg.device_rate, device_channels, period_frames: cfg.period_frames };
    if wire::send(&mut app, &welcome).is_err() {
        return;
    }
    let Ok(writer) = app.try_clone() else { return };
    let _ = writer.set_write_timeout(Some(Duration::from_secs(1)));
    let conn = {
        let mut st = state.lock().unwrap();
        st.next_conn += 1;
        let c = st.next_conn;
        st.apps.insert(c, AppConn { writer, streams: Vec::new() });
        st.last_user = Some(v.user.clone());
        if let Some(r) = ticket.and_then(|t| st.tickets.get_mut(&t)) {
            r.conn = Some(c);
        } else if ticket.is_some() {
            // Cancelled between the check and now: the embed is gone.
            st.apps.remove(&c);
            return;
        }
        c
    };
    eprintln!("choragusd: '{}' (user {}, uid {uid}) connected", v.app_id, v.user);

    while let Ok(msg) = wire::recv::<_, ToChoragus>(&mut app) {
        let mut st = state.lock().unwrap();
        match msg {
            ToChoragus::Hello { .. } => {}
            ToChoragus::Open { tag, params } => {
                let deny = |st: &mut State, code| st.to_app(conn, &ToApp::Denied { tag, code });
                if let Err(code) = params.check() {
                    deny(&mut st, code);
                    continue;
                }
                let (count, used) = st.streams.values().filter(|r| r.conn == conn)
                    .fold((0usize, 0usize), |(n, b), r| (n + 1, b + r.ring_bytes));
                if count >= wire::MAX_STREAMS_PER_APP {
                    deny(&mut st, DenyCode::TooManyStreams);
                    continue;
                }
                if used + params.ring_bytes() > wire::MAX_RING_BYTES_PER_APP {
                    deny(&mut st, DenyCode::TooMuchMemory);
                    continue;
                }
                if !role_allowed(params.role, &v.app_id) {
                    deny(&mut st, DenyCode::NotGranted);
                    continue;
                }
                let id = st.next_stream;
                st.next_stream = st.next_stream.wrapping_add(1);
                let ring_frames = params.ring_frames();
                let baseline_fill_frames = baseline_target_fill_frames(params.rate, params.buffer_ms, ring_frames);
                let now = Instant::now();
                st.prune_expired_gamemode(now);
                let gm_active = st
                    .gamemode_leases
                    .get(&(v.user.clone(), uid))
                    .is_some_and(|h| !h.is_expired(now));
                let target_fill_frames = if gm_active {
                    gamemode_target_fill_frames(params.rate, st.period_frames, baseline_fill_frames, ring_frames)
                } else {
                    baseline_fill_frames
                };
                let mut policy_stream = Stream::new(id, role_from_wire(params.role));
                policy_stream.duck_protected = gm_active;
                if st.sess.open(policy_stream).is_err() {
                    deny(&mut st, DenyCode::EngineUnavailable);
                    continue;
                }
                let held = cfg.seat && portcullis_peer::seat::active_at(&cfg.seat_path).as_deref() != Some(v.user.as_str());
                st.streams.insert(id, StreamRec {
                    conn, uid, user: v.user.clone(), app_id: v.app_id.clone(), label: params.label.clone(),
                    role: params.role, tag, rate: params.rate, ring_frames, ring_bytes: params.ring_bytes(),
                    baseline_fill_frames, target_fill_frames, duck_protected: gm_active,
                    policy_db: 0.0, app_gain: 1.0, user_gain: 1.0, held, sent_db: None, sent_spatial: None, sent_floored: None, open: false,
                });
                st.apps.get_mut(&conn).unwrap().streams.push(id);
                let open = ToEngine::Open { stream: id, rate: params.rate, channels: params.channels, ring_frames: params.ring_frames() };
                if wire::send(&mut st.lyrad, &open).is_err() {
                    st.streams.remove(&id);
                    st.sess.close(id);
                    deny(&mut st, DenyCode::EngineUnavailable);
                    continue;
                }
                st.recompute();
                eprintln!("choragusd: '{}' opened stream {id} ({:?}, {} Hz, {} ch, \"{}\")",
                    v.app_id, params.role, params.rate, params.channels, params.label);
            }
            ToChoragus::Start { stream } | ToChoragus::Pause { stream } | ToChoragus::Flush { stream } | ToChoragus::Drain { stream }
                if !st.owns(conn, stream) =>
            {
                st.to_app(conn, &ToApp::Denied { tag: 0, code: DenyCode::NoSuchStream });
            }
            ToChoragus::Start { stream } => { let _ = wire::send(&mut st.lyrad, &ToEngine::Start { stream }); }
            ToChoragus::Pause { stream } => { let _ = wire::send(&mut st.lyrad, &ToEngine::Pause { stream }); }
            ToChoragus::Flush { stream } => { let _ = wire::send(&mut st.lyrad, &ToEngine::Flush { stream }); }
            ToChoragus::Drain { stream } => { let _ = wire::send(&mut st.lyrad, &ToEngine::Drain { stream }); }
            ToChoragus::SetVolume { stream, gain } => {
                if !st.owns(conn, stream) {
                    st.to_app(conn, &ToApp::Denied { tag: 0, code: DenyCode::NoSuchStream });
                    continue;
                }
                let g = if gain.is_finite() { gain.clamp(0.0, 1.0) } else { 0.0 };
                st.streams.get_mut(&stream).unwrap().app_gain = g;
                st.recompute();
            }
            ToChoragus::Close { stream } => {
                if st.streams.get(&stream).is_some_and(|r| r.conn == conn) {
                    st.close_stream(stream);
                }
            }
            ToChoragus::Session { state, title, artist, actions, duration, position } => {
                // Counted for the app it plays as (an embed's parent), so the
                // bar shows "Navigator", not the embedded player.
                if st.media.update(conn, &v.user, &v.app_id, state, &title, &artist, actions, duration, position, Instant::now()) {
                    st.notify_media(Some(&v.user));
                }
            }
        }
    }
    let mut st = state.lock().unwrap();
    if st.media.remove(conn).is_some() {
        st.notify_media(Some(&v.user));
    }
    if let Some(a) = st.apps.remove(&conn) {
        for id in a.streams {
            st.close_stream(id);
        }
    }
    eprintln!("choragusd: '{}' (uid {uid}) disconnected", v.app_id);
}

/// Handle one output device driver (`audio-device/`,
/// lyra-external-device.md §5).
fn serve_device(mut c: UnixStream, state: Shared, cfg: Arc<Config>, socket_caps: u8) {
    let uid = match lyra_protocol::peer::peer_uid(c.as_raw_fd()) {
        Ok(u) => u,
        Err(_) => return,
    };
    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
    if !matches!(wire::recv::<_, ToDevice>(&mut c), Ok(ToDevice::Hello { .. })) {
        return;
    }
    let _ = c.set_read_timeout(None);
    let driver = if cfg.device_driver_uid == Some(uid) && socket_caps == CAP_DEVICE {
        // A system service has no app launch-registry entry. This kernel uid
        // grant applies only to this socket and never names a persona.
        "_vinculum-audio".to_string()
    } else {
        let registry = cfg.registry.as_deref().map(|p| AppRegistry::load(p).unwrap_or_default());
        let grant = cfg.grant_to(registry.as_ref(), uid);
        let claimed = portcullis_peer::username(uid).unwrap_or_default();
        let verified = crate::identity::resolve(uid, &claimed, registry.as_ref(), cfg.strict, socket_caps, grant);
        let Some(v) = verified.filter(|v| v.caps & CAP_DEVICE != 0) else {
            eprintln!("choragusd: uid {uid} refused on audio-device (no audio-device grant)");
            let _ = wire::send(&mut c, &FromDevice::Denied { code: DenyCode::NotGranted });
            return;
        };
        v.app_id
    };
    if wire::send(&mut c, &FromDevice::Welcome).is_err() {
        return;
    }
    eprintln!("choragusd: device driver '{}' (uid {uid}) connected", driver);
    let mut mine: Option<u32> = None;
    while let Ok(msg) = wire::recv::<_, ToDevice>(&mut c) {
        match msg {
            ToDevice::Hello { .. } => {}
            ToDevice::Announce { persistent_id, name, kind, rate, channels, hw_volume, initial_delay_frames } => {
                let deny = |c: &mut UnixStream, code| { let _ = wire::send(c, &FromDevice::Denied { code }); };
                if mine.is_some() || !wire::DEVICE_RATES.contains(&rate) || !(1..=2).contains(&channels) {
                    deny(&mut c, DenyCode::BadFormat);
                    continue;
                }
                let mut name = crate::media::clean(&name);
                while name.len() > wire::MAX_DEVICE_NAME {
                    name.pop();
                }
                if name.is_empty() {
                    name = "Bluetooth".into();
                }
                let Ok(writer) = c.try_clone() else { break };
                let _ = writer.set_write_timeout(Some(Duration::from_secs(1)));
                let mut st = state.lock().unwrap();
                let back = st.ext.iter().find(|(_, e)| e.persistent_id == persistent_id).map(|(id, e)| (*id, e.gone.is_some()));
                if back.is_some_and(|(_, gone)| !gone) || st.ext.len() >= 8 {
                    drop(st);
                    deny(&mut c, DenyCode::NotGranted);
                    continue;
                }
                let engine = st.next_engine;
                st.next_engine = st.next_engine.wrapping_add(1).max(1);
                let id = match back {
                    Some((id, _)) => {
                        let e = st.ext.get_mut(&id).unwrap();
                        let old = e.engine;
                        *e = ExtOutput { name, kind, hw_volume, engine, old_engine: Some(old), writer: Some(writer), gone: None, ..*e };
                        eprintln!("choragusd: output '{}' announced again ({rate} Hz, {channels} ch)", e.name);
                        id
                    }
                    None => {
                        let id = st.next_output;
                        st.next_output += 1;
                        st.ext.insert(id, ExtOutput {
                            persistent_id, name, kind, hw_volume, engine, old_engine: None, writer: Some(writer),
                            gone: None, listed: false, previous: 0,
                        });
                        id
                    }
                };
                st.pending_devices.insert(engine, id);
                let add = ToEngine::AddDevice { device: engine, rate, channels, initial_delay_frames };
                let _ = wire::send(&mut st.lyrad, &add);
                mine = Some(id);
            }
            ToDevice::Volume { volume } => {
                let mut st = state.lock().unwrap();
                let Some(id) = mine else { continue };
                let hardware = st.sess.devices.iter().find(|d| d.id == id).is_some_and(|d| st.volume_mode(d) == VolumeMode::Hardware);
                if !hardware || st.sess.default_device != id {
                    continue;
                }
                let Some(user) = st.volume_user() else { continue };
                let volume = clamp(volume);
                if let Err(e) = st.volumes.update(&user, |u| { u.master = volume; u.master_muted = false; }) {
                    eprintln!("choragusd: saving {user}'s volumes: {e}");
                }
                st.recompute();
                st.notify_controls(Some(&user));
            }
            ToDevice::Gone => {
                if let Some(id) = mine.take() {
                    device_gone(&state, id);
                }
            }
        }
    }
    if let Some(id) = mine {
        device_gone(&state, id);
    }
    eprintln!("choragusd: device driver '{}' (uid {uid}) disconnected", driver);
}

/// The device dropped: keep its output for [`DEVICE_GRACE`] in case it comes
/// back (a reconfiguration), then remove it.
fn device_gone(state: &Shared, id: u32) {
    let seq = {
        let mut st = state.lock().unwrap();
        st.gone_seq += 1;
        let seq = st.gone_seq;
        let Some(e) = st.ext.get_mut(&id) else { return };
        e.gone = Some(seq);
        e.writer = None;
        // Its volume control is gone too: the master applies digitally again.
        st.recompute();
        seq
    };
    let state = state.clone();
    std::thread::spawn(move || {
        std::thread::sleep(DEVICE_GRACE);
        let mut st = state.lock().unwrap();
        if st.ext.get(&id).is_some_and(|e| e.gone == Some(seq)) {
            st.remove_output(id);
        }
    });
}

/// Handle one volume UI connection (`audio-control/`, lyra-v1.md §7). It may
/// change only its own user's levels, and sees only that user's apps, and
/// only while that user's session is the active one.
fn serve_control(mut c: UnixStream, state: Shared, cfg: Arc<Config>, socket_caps: u8) {
    let uid = match lyra_protocol::peer::peer_uid(c.as_raw_fd()) {
        Ok(u) => u,
        Err(_) => return,
    };
    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
    if !matches!(wire::recv::<_, ToControl>(&mut c), Ok(ToControl::Hello { .. })) {
        return;
    }
    let _ = c.set_read_timeout(None);
    let registry = cfg.registry.as_deref().map(|p| AppRegistry::load(p).unwrap_or_default());
    let grant = cfg.grant_to(registry.as_ref(), uid);
    let claimed = portcullis_peer::username(uid).unwrap_or_default();
    let verified = crate::identity::resolve(uid, &claimed, registry.as_ref(), cfg.strict, socket_caps, grant);
    let Some(v) = verified.filter(|v| v.caps & CAP_CONTROL != 0) else {
        eprintln!("choragusd: uid {uid} refused on audio-control (no audio-control grant)");
        let _ = wire::send(&mut c, &FromControl::Denied { code: DenyCode::NotGranted });
        return;
    };
    if wire::send(&mut c, &FromControl::Welcome).is_err() {
        return;
    }
    let Ok(writer) = c.try_clone() else { return };
    let _ = writer.set_write_timeout(Some(Duration::from_secs(1)));
    let conn = {
        let mut st = state.lock().unwrap();
        st.next_conn += 1;
        let id = st.next_conn;
        st.controls.insert(id, ControlConn { writer, user: v.user.clone() });
        st.last_user = Some(v.user.clone());
        id
    };
    eprintln!("choragusd: volume UI '{}' (user {}, uid {uid}) connected", v.app_id, v.user);
    let user = v.user.as_str();
    while let Ok(msg) = wire::recv::<_, ToControl>(&mut c) {
        let mut st = state.lock().unwrap();
        let set_app = |st: &mut State, app_id: &str, f: &dyn Fn(&mut Level)| {
            if app_id.is_empty() || app_id.len() > wire::MAX_APP_ID {
                st.to_control(conn, &FromControl::Denied { code: DenyCode::BadFormat });
                return;
            }
            if let Err(e) = st.volumes.update(user, |u| f(u.apps.entry(app_id.to_string()).or_default())) {
                eprintln!("choragusd: saving {user}'s volumes: {e}");
            }
            st.recompute();
            st.notify_controls(Some(user));
        };
        match msg {
            ToControl::Hello { .. } => {}
            ToControl::List => {
                let m = st.apps_for(user);
                st.to_control(conn, &m);
            }
            ToControl::SetAppVolume { app_id, volume } => set_app(&mut st, &app_id, &|l| l.volume = clamp(volume)),
            ToControl::SetAppMute { app_id, muted } => set_app(&mut st, &app_id, &|l| l.muted = muted),
            ToControl::SetAppSpatial { app_id, on } => set_app(&mut st, &app_id, &|l| l.spatial = on),
            ToControl::SetMaster { .. } | ToControl::SetMasterMute { .. } => {
                let r = st.volumes.update(user, |u| match msg {
                    ToControl::SetMaster { volume } => u.master = clamp(volume),
                    ToControl::SetMasterMute { muted } => u.master_muted = muted,
                    _ => {}
                });
                if let Err(e) = r {
                    eprintln!("choragusd: saving {user}'s volumes: {e}");
                }
                st.recompute();
                st.notify_controls(Some(user));
                if st.volume_user().as_deref() == Some(user) {
                    st.send_device_volume();
                }
            }
            ToControl::ListOutputs => {
                let m = st.outputs_msg();
                st.to_control(conn, &m);
            }
            ToControl::SetVolumeMode { output, mode } => {
                // A system setting of the output, like its balance.
                let Some(d) = st.sess.devices.iter().find(|d| d.id == output).copied() else {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                };
                if !st.active(user) {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                }
                if mode == Some(VolumeMode::Hardware) && !st.has_hw_volume(&d) {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::BadFormat });
                    continue;
                }
                let dir = st.state_dir.clone();
                let key = st.volume_key(&d);
                if let Err(e) = st.outputs.set_volume_mode(&dir, &key, mode) {
                    eprintln!("choragusd: saving output settings: {e}");
                }
                eprintln!("choragusd: {key}: volume {:?} (chosen {:?})", st.volume_mode(&d), mode);
                st.send_device_volume();
                st.recompute();
                let m = st.outputs_msg();
                for c in st.controls.keys().copied().collect::<Vec<_>>() {
                    st.to_control(c, &m);
                }
            }
            ToControl::SetLayout { output, channels } => {
                let Some(d) = st.sess.devices.iter().find(|d| d.id == output).copied() else {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                };
                if !st.active(user) || !crate::volumes::LAYOUTS.contains(&channels) {
                    let code = if st.active(user) { DenyCode::BadFormat } else { DenyCode::NotGranted };
                    st.to_control(conn, &FromControl::Denied { code });
                    continue;
                }
                let dir = st.state_dir.clone();
                let key = st.output_key(&d);
                if let Err(e) = st.outputs.set_layout(&dir, &key, channels) {
                    eprintln!("choragusd: saving output settings: {e}");
                }
                st.send_balance();
                let m = st.outputs_msg();
                for c in st.controls.keys().copied().collect::<Vec<_>>() {
                    st.to_control(c, &m);
                }
            }
            ToControl::SetSpatial { output, on } => {
                // A system setting of the output, like its balance.
                let Some(d) = st.sess.devices.iter().find(|d| d.id == output).copied() else {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                };
                if !st.active(user) {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                }
                let dir = st.state_dir.clone();
                let key = st.output_key(&d);
                if let Err(e) = st.outputs.set_spatial(&dir, &key, on) {
                    eprintln!("choragusd: saving output settings: {e}");
                }
                st.send_balance();
                let m = st.outputs_msg();
                for c in st.controls.keys().copied().collect::<Vec<_>>() {
                    st.to_control(c, &m);
                }
            }
            ToControl::SetBalance { output, balance } => {
                // A system setting of the output: only the active session.
                let Some(d) = st.sess.devices.iter().find(|d| d.id == output).copied() else {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                };
                if !st.active(user) {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                }
                let dir = st.state_dir.clone();
                let key = st.output_key(&d);
                if let Err(e) = st.outputs.set_balance(&dir, &key, balance) {
                    eprintln!("choragusd: saving output settings: {e}");
                }
                st.send_balance();
                let m = st.outputs_msg();
                for c in st.controls.keys().copied().collect::<Vec<_>>() {
                    st.to_control(c, &m);
                }
            }
            ToControl::SetOutput { output } => {
                // The output is the seat's, so only the active session moves it.
                if !st.active(user) || !st.sess.devices.iter().any(|d| d.id == output) {
                    st.to_control(conn, &FromControl::Denied { code: DenyCode::NotGranted });
                    continue;
                }
                let before = st.sess.resolve();
                st.sess.default_device = output;
                st.use_output();
                for ch in crate::policy::diff(&before, &st.sess.resolve()) {
                    if let crate::policy::Change::Reroute { stream, to_sink } = ch {
                        let _ = wire::send(&mut st.lyrad, &ToEngine::Reroute { stream, sink: to_sink });
                    }
                }
                st.recompute();
            }
        }
    }
    state.lock().unwrap().controls.remove(&conn);
    eprintln!("choragusd: volume UI '{}' (uid {uid}) disconnected", v.app_id);
}

/// Handle one now-playing connection (`media-control/`,
/// atrium-player-pip-keys.md §4). User clients see and steer only their own
/// user's active session while on the seat. The configured system audio-device
/// driver (`--device-driver-uid`, e.g. `_vinculum-audio` 65026) is admitted on
/// the `media-control` door only, pinned to lock-screen visibility, refused
/// `Focused` and `SetLockTitles`, and fails closed when no seat user is active.
fn serve_media(mut c: UnixStream, state: Shared, cfg: Arc<Config>, socket_caps: u8) {
    let uid = match lyra_protocol::peer::peer_uid(c.as_raw_fd()) {
        Ok(u) => u,
        Err(_) => return,
    };
    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
    let requested_lock_screen = match wire::recv::<_, ToMedia>(&mut c) {
        Ok(ToMedia::Hello { lock_screen, .. }) => lock_screen,
        _ => return,
    };
    let _ = c.set_read_timeout(None);
    let (app_id, bound_user, lock_screen) = if cfg.device_driver_uid == Some(uid) && socket_caps == CAP_MEDIA {
        // System audio-device driver (lyra-external-device.md §5): counts as a
        // lock screen (forced regardless of Hello), targets only the active seat.
        ("_vinculum-audio".to_string(), None, true)
    } else {
        let registry = cfg.registry.as_deref().map(|p| AppRegistry::load(p).unwrap_or_default());
        let grant = cfg.grant_to(registry.as_ref(), uid);
        let claimed = portcullis_peer::username(uid).unwrap_or_default();
        let verified = crate::identity::resolve(uid, &claimed, registry.as_ref(), cfg.strict, socket_caps, grant);
        let Some(v) = verified.filter(|v| v.caps & CAP_MEDIA != 0) else {
            eprintln!("choragusd: uid {uid} refused on media-control (no media-control grant)");
            let _ = wire::send(&mut c, &FromMedia::Denied { code: DenyCode::NotGranted });
            return;
        };
        (v.app_id, Some(v.user), requested_lock_screen)
    };
    if wire::send(&mut c, &FromMedia::Welcome).is_err() {
        return;
    }
    let Ok(writer) = c.try_clone() else { return };
    let _ = writer.set_write_timeout(Some(Duration::from_secs(1)));
    let conn = {
        let mut st = state.lock().unwrap();
        st.next_conn += 1;
        let id = st.next_conn;
        st.media_conns.insert(id, MediaConn { writer, user: bound_user.clone(), lock_screen, last: None });
        id
    };
    eprintln!("choragusd: now-playing '{}' (user {}, uid {uid}{}) connected", app_id,
        bound_user.as_deref().unwrap_or("<active-seat>"),
        if lock_screen { ", lock screen" } else { "" });
    while let Ok(msg) = wire::recv::<_, ToMedia>(&mut c) {
        let mut st = state.lock().unwrap();
        match msg {
            ToMedia::Hello { .. } => {}
            ToMedia::NowPlaying => {
                let np = st.now_playing_for(conn);
                st.media_conns.get_mut(&conn).unwrap().last = Some(np.clone());
                st.to_media(conn, &FromMedia::NowPlaying(np));
            }
            ToMedia::Control { action, seek_offset, seek_time } => {
                let target_user = match &bound_user {
                    Some(u) => Some(u.clone()),
                    None => st.volume_user(),
                };
                let Some(user) = target_user.filter(|u| st.active(u)) else {
                    st.to_media(conn, &FromMedia::Denied { code: DenyCode::NotGranted });
                    continue;
                };
                // Not offered, or nothing active: ignored (a key press with
                // nothing playing does nothing).
                if let Some((app, m)) = st.media.control(&user, action, seek_offset, seek_time) {
                    st.to_app(app, &m);
                }
            }
            ToMedia::Focused { app_id } => {
                // Only persona-bound window managers may report focus.
                let Some(user) = bound_user.as_deref() else {
                    st.to_media(conn, &FromMedia::Denied { code: DenyCode::NotGranted });
                    continue;
                };
                if app_id.len() > wire::MAX_APP_ID {
                    st.to_media(conn, &FromMedia::Denied { code: DenyCode::BadFormat });
                    continue;
                }
                st.media.focused(user, &app_id);
            }
            ToMedia::SetLockTitles { on } => {
                // The user's choice, made in settings: not by the lock screen or a device driver.
                let Some(user) = bound_user.as_deref().filter(|_| !lock_screen) else {
                    st.to_media(conn, &FromMedia::Denied { code: DenyCode::NotGranted });
                    continue;
                };
                if let Err(e) = st.volumes.update(user, |u| u.lock_titles = on) {
                    eprintln!("choragusd: saving {user}'s settings: {e}");
                }
                st.notify_media(Some(user));
            }
        }
    }
    state.lock().unwrap().media_conns.remove(&conn);
    eprintln!("choragusd: now-playing '{}' (uid {uid}) disconnected", app_id);
}

fn new_ticket() -> io::Result<Ticket> {
    use std::io::Read;
    let mut t = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut t)?;
    Ok(t)
}

/// Serve limend on `audio-attribution/` (lyra-v1.md §4). Only limend's uid;
/// its tickets die with its connection.
fn serve_attribution(mut c: UnixStream, state: Shared, cfg: Arc<Config>) {
    let uid = match lyra_protocol::peer::peer_uid(c.as_raw_fd()) {
        Ok(u) => u,
        Err(_) => return,
    };
    if cfg.limen_uid != Some(uid) {
        eprintln!("choragusd: uid {uid} refused on audio-attribution (not limend)");
        return;
    }
    let conn = {
        let mut st = state.lock().unwrap();
        st.next_conn += 1;
        st.next_conn
    };
    while let Ok(msg) = wire::recv::<_, ToAttribution>(&mut c) {
        let reply = match msg {
            ToAttribution::Issue { child_uid, parent_uid } => {
                let registry = cfg.registry.as_deref().map(|p| AppRegistry::load(p).unwrap_or_default());
                let grant = cfg.grant_to(registry.as_ref(), parent_uid);
                let parent = registry.as_ref()
                    .and_then(|r| r.resolve(parent_uid))
                    .map(|(u, a)| (u.to_string(), a.to_string()));
                let mut st = state.lock().unwrap();
                let held = st.tickets.values().filter(|r| r.limen == conn).count();
                match parent {
                    Some((user, app_id)) if grant(&user, &app_id) & CAP_AUDIO != 0 && held < MAX_TICKETS => {
                        match new_ticket() {
                            Ok(t) => {
                                st.tickets.insert(t, TicketRec { child_uid, user, app_id, limen: conn, used: false, conn: None });
                                FromAttribution::Issued { ticket: t }
                            }
                            Err(_) => FromAttribution::Refused,
                        }
                    }
                    other => {
                        eprintln!("choragusd: no ticket for uid {child_uid} under uid {parent_uid} ({:?} lacks audio, or limend holds {held})",
                            other.map(|(_, a)| a));
                        FromAttribution::Refused
                    }
                }
            }
            ToAttribution::Cancel { ticket } => {
                let mut st = state.lock().unwrap();
                if st.tickets.get(&ticket).is_some_and(|r| r.limen == conn) {
                    cancel(&mut st, &ticket);
                }
                FromAttribution::Cancelled
            }
        };
        if wire::send(&mut c, &reply).is_err() {
            break;
        }
    }
    let mut st = state.lock().unwrap();
    let mine: Vec<Ticket> = st.tickets.iter().filter(|(_, r)| r.limen == conn).map(|(t, _)| *t).collect();
    for t in mine {
        cancel(&mut st, &t);
    }
}

/// End a ticket: an app connection that played with it is hung up (its
/// reader then closes its streams).
fn cancel(st: &mut State, t: &Ticket) {
    if let Some(r) = st.tickets.remove(t) {
        if let Some(a) = r.conn.and_then(|c| st.apps.get(&c)) {
            let _ = a.writer.shutdown(std::net::Shutdown::Both);
        }
    }
}

struct GameModeConnGuard {
    state: Shared,
    conn_id: u64,
}

impl Drop for GameModeConnGuard {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap()
            .release_gamemode_for_conn(self.conn_id, Instant::now());
    }
}

struct GameModeConnSlot(Arc<AtomicUsize>);

impl Drop for GameModeConnSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_gamemode_slot(counter: &Arc<AtomicUsize>) -> Option<GameModeConnSlot> {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (cur < MAX_GAMEMODE_CONNECTIONS).then_some(cur + 1)
        })
        .ok()
        .map(|_| GameModeConnSlot(Arc::clone(counter)))
}

/// Serve `_moderamen` on `audio-gamemode/` (`docs/spec/game-mode.md` §5, §11).
/// Strictly peer-UID gated; every lease is scoped to both socket `EOF` and a
/// `5–10 s` TTL. Never touches `/dev/dsp` or OSS fragments.
fn serve_gamemode(mut c: UnixStream, state: Shared, gm_cv: Arc<Condvar>, cfg: Arc<Config>) {
    let uid = match lyra_protocol::peer::peer_uid(c.as_raw_fd()) {
        Ok(u) => u,
        Err(_) => return,
    };
    let _ = c.set_write_timeout(Some(Duration::from_secs(1)));
    if cfg.moderamen_uid != Some(uid) {
        eprintln!("choragusd: uid {uid} refused on audio-gamemode (not moderamend)");
        let _ = send_msg(
            &mut c,
            &Reply::Denied {
                reason: "unauthorized peer".into(),
            },
        );
        return;
    }
    let conn_id = {
        let mut st = state.lock().unwrap();
        st.next_conn += 1;
        st.next_conn
    };
    let _guard = GameModeConnGuard {
        state: state.clone(),
        conn_id,
    };
    while let Ok(req) = recv_msg::<_, Request>(&mut c) {
        let reply = state
            .lock()
            .unwrap()
            .handle_gamemode_req(conn_id, req, Instant::now());
        if matches!(reply, Reply::LeaseOk { .. }) {
            gm_cv.notify_one();
        }
        if send_msg(&mut c, &reply).is_err() {
            break;
        }
    }
}

/// Read lyrad's messages: hand ring fds to apps, forward events. Returns when
/// lyrad hangs up.
fn serve_lyrad(mut rd: UnixStream, state: Shared) -> io::Error {
    loop {
        let msg: FromEngine = match wire::recv(&mut rd) {
            Ok(m) => m,
            Err(e) => return e,
        };
        match msg {
            FromEngine::Opened { stream, ring_frames, latency_ns } => {
                let (ring, clock) = match (recv_fd(rd.as_raw_fd()), recv_fd(rd.as_raw_fd())) {
                    (Ok(r), Ok(c)) => (r, c),
                    (Err(e), _) | (_, Err(e)) => return e,
                };
                let mut st = state.lock().unwrap();
                let Some(r) = st.streams.get_mut(&stream) else { continue };
                r.open = true;
                let (conn, tag) = (r.conn, r.tag);
                st.to_app(conn, &ToApp::Opened { tag, stream, ring_frames, latency_ns });
                if let Some(a) = st.apps.get(&conn) {
                    let _ = send_fd(a.writer.as_raw_fd(), ring.as_raw_fd());
                    let _ = send_fd(a.writer.as_raw_fd(), clock.as_raw_fd());
                }
                // Tell the app at once if its stream starts out held.
                if st.streams.get(&stream).is_some_and(|r| r.held) {
                    st.to_app(conn, &ToApp::Held { stream, held: true });
                }
                // An alarm's first AlarmFloored goes now that it is open.
                if st.streams.get(&stream).is_some_and(|r| r.role == WireRole::Alarm) {
                    st.recompute();
                }
                let user = st.streams[&stream].user.clone();
                st.notify_controls(Some(&user));
            }
            FromEngine::OpenFailed { stream } => {
                let mut st = state.lock().unwrap();
                if let Some(r) = st.streams.remove(&stream) {
                    st.sess.close(stream);
                    if let Some(a) = st.apps.get_mut(&r.conn) {
                        a.streams.retain(|s| *s != stream);
                    }
                    st.to_app(r.conn, &ToApp::Denied { tag: r.tag, code: DenyCode::EngineUnavailable });
                    st.recompute();
                }
            }
            FromEngine::Flushed { stream, frame } => forward(&state, stream, ToApp::Flushed { stream, frame }),
            FromEngine::Drained { stream } => forward(&state, stream, ToApp::Drained { stream }),
            FromEngine::Underrun { stream, frames } => forward(&state, stream, ToApp::Underrun { stream, frames }),
            FromEngine::DeviceAdded { device, ring_frames } => {
                let (ring, page) = match (recv_fd(rd.as_raw_fd()), recv_fd(rd.as_raw_fd())) {
                    (Ok(r), Ok(p)) => (r, p),
                    (Err(e), _) | (_, Err(e)) => return e,
                };
                state.lock().unwrap().device_added(device, ring_frames, &ring, &page);
            }
            FromEngine::DeviceFailed { device } => {
                let mut st = state.lock().unwrap();
                if let Some(id) = st.pending_devices.remove(&device) {
                    eprintln!("choragusd: lyrad couldn't make device {device}");
                    if let Some(w) = st.ext.get_mut(&id).and_then(|e| e.writer.as_mut()) {
                        let _ = wire::send(w, &FromDevice::Denied { code: DenyCode::EngineUnavailable });
                    }
                }
            }
            FromEngine::OutputInUse { device } => eprintln!("choragusd: lyrad mixes for output {device}"),
            FromEngine::BuiltIn { name, hw_volume } => {
                let mut st = state.lock().unwrap();
                let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
                eprintln!("choragusd: built-in card \"{name}\"{}", if hw_volume { ", with its own volume" } else { "" });
                st.builtin_card = name;
                st.builtin_hw = hw_volume;
                st.send_device_volume();
                st.recompute();
                let m = st.outputs_msg();
                for c in st.controls.keys().copied().collect::<Vec<_>>() {
                    st.to_control(c, &m);
                }
            }
            FromEngine::Layout { channels } => {
                let mut st = state.lock().unwrap();
                // The device refused a layout: keep what it has, and show it.
                let sink = st.sess.default_device;
                let builtin = st.sess.devices.iter().find(|d| d.id == sink && !st.ext.contains_key(&d.id)).copied();
                if let Some(name) = builtin.map(|d| st.output_key(&d)) {
                    if st.outputs.layout(&name) != channels {
                        eprintln!("choragusd: {name} can't take {} channels; kept at {channels}", st.outputs.layout(&name));
                        let dir = st.state_dir.clone();
                        let _ = st.outputs.set_layout(&dir, &name, channels);
                        let m = st.outputs_msg();
                        for c in st.controls.keys().copied().collect::<Vec<_>>() {
                            st.to_control(c, &m);
                        }
                    }
                }
                if channels != st.device_channels {
                    eprintln!("choragusd: output now {channels} channels");
                    st.device_channels = channels;
                    for conn in st.apps.keys().copied().collect::<Vec<_>>() {
                        st.to_app(conn, &ToApp::OutputChanged { device_channels: channels });
                    }
                }
            }
        }
    }
}

fn forward(state: &Shared, stream: u32, msg: ToApp) {
    let mut st = state.lock().unwrap();
    if let Some(conn) = st.streams.get(&stream).map(|r| r.conn) {
        st.to_app(conn, &msg);
    }
}

/// Re-check the seat; hold or release streams whose owner's session changed.
fn apply_seat(state: &Shared, seat_path: &str) {
    let active = portcullis_peer::seat::active_at(seat_path);
    let mut st = state.lock().unwrap();
    // Now-playing follows the seat (deduplicated, so this is quiet).
    st.notify_media(None);
    let mut changed = Vec::new();
    for (id, r) in st.streams.iter_mut() {
        let held = active.as_deref() != Some(r.user.as_str());
        if held != r.held {
            r.held = held;
            if r.open {
                changed.push((r.conn, *id, held));
            }
        }
    }
    if changed.is_empty() {
        return;
    }
    st.recompute();
    for (conn, stream, held) in changed {
        st.to_app(conn, &ToApp::Held { stream, held });
    }
    st.notify_controls(None);
    st.send_device_volume();
}

/// Run the daemon. Returns only on an error: binding a socket, reaching lyrad,
/// or lyrad hanging up (the caller exits so the supervisor restarts both).
pub fn run(cfg: Config) -> io::Error {
    let lyrad = match UnixStream::connect(&cfg.lyrad) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let rd = match lyrad.try_clone() {
        Ok(s) => s,
        Err(e) => return e,
    };
    let spk = Device { id: 0, kind: DeviceKind::Speakers };
    let state: Shared = Arc::new(Mutex::new(State {
        sess: Session::new(vec![spk], spk.id),
        ext: HashMap::new(),
        pending_devices: HashMap::new(),
        next_output: 1,
        next_engine: 1,
        gone_seq: 0,
        last_user: None,
        media: MediaRegistry::default(),
        media_conns: HashMap::new(),
        volumes: VolumeStore::new(cfg.state_dir.clone()),
        outputs: OutputSettings::load(&cfg.state_dir),
        state_dir: cfg.state_dir.clone(),
        device_channels: cfg.device_channels,
        builtin_card: String::new(),
        builtin_hw: false,
        seat: cfg.seat.then(|| cfg.seat_path.clone()),
        controls: HashMap::new(),
        tickets: HashMap::new(),
        lyrad,
        next_stream: 1,
        next_conn: 0,
        period_frames: cfg.period_frames,
        streams: HashMap::new(),
        apps: HashMap::new(),
        gamemode_leases: HashMap::new(),
            alarm_sent: false,
    }));
    let cfg = Arc::new(cfg);
    let gm_cv = Arc::new(Condvar::new());
    {
        let sweep_state = state.clone();
        let sweep_cv = gm_cv.clone();
        std::thread::spawn(move || {
            let mut st = sweep_state.lock().unwrap();
            loop {
                let now = Instant::now();
                if st.prune_expired_gamemode(now) {
                    st.apply_gamemode_streams(now);
                }
                let next_expiry = st.gamemode_leases.values().map(|h| h.expires_at).min();
                st = match next_expiry {
                    None => sweep_cv.wait(st).unwrap(),
                    Some(exp) => {
                        let wait = exp.saturating_duration_since(Instant::now());
                        if wait.is_zero() {
                            st
                        } else {
                            sweep_cv.wait_timeout(st, wait).unwrap().0
                        }
                    }
                };
            }
        });
    }
    if cfg.seat {
        let (state, path) = (state.clone(), cfg.seat_path.clone());
        std::thread::spawn(move || {
            #[cfg(any(target_os = "freebsd", target_os = "macos"))]
            let mut watcher: Option<portcullis_peer::seat::SeatWatch> = None;
            loop {
                #[cfg(any(target_os = "freebsd", target_os = "macos"))]
                match watcher.as_mut() {
                    Some(w) => w.refresh(),
                    None => watcher = portcullis_peer::seat::SeatWatch::new(&path).ok(),
                }
                apply_seat(&state, &path);
                #[cfg(any(target_os = "freebsd", target_os = "macos"))]
                {
                    if let Some(ref mut w) = watcher {
                        if w.wait(None).is_err() {
                            watcher = None;
                        }
                    } else {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
                #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
                std::thread::sleep(Duration::from_millis(200));
            }
        });
    }
    for (path, caps) in &cfg.listeners {
        let (listener, origin) = match atrium_listen::listener(path) {
            Ok(l) => l,
            Err(e) => return io::Error::new(e.kind(), format!("bind {path}: {e}")),
        };
        if origin == atrium_listen::Origin::Bound {
            // Reaching the socket is not what authorizes; the directory (mounted
            // only for jails holding the capability), the registry identity and
            // the grant are.
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666));
        }
        eprintln!("choragusd: apps at {path} (allows {:?})", crate::app::cap_names(*caps));
        let (state, cfg, gm_cv, caps) = (state.clone(), cfg.clone(), gm_cv.clone(), *caps);
        let gm_conns = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for app in listener.incoming() {
                let Ok(mut app) = app else { continue };
                let (state, cfg, gm_cv) = (state.clone(), cfg.clone(), gm_cv.clone());
                if caps == CAP_ATTRIBUTION {
                    std::thread::spawn(move || serve_attribution(app, state, cfg));
                } else if caps == CAP_GAMEMODE {
                    let Some(slot) = try_acquire_gamemode_slot(&gm_conns) else {
                        let _ = app.set_write_timeout(Some(Duration::from_millis(200)));
                        let _ = send_msg(
                            &mut app,
                            &Reply::Denied {
                                reason: "too many gamemode connections".into(),
                            },
                        );
                        continue;
                    };
                    std::thread::spawn(move || {
                        let _slot = slot;
                        serve_gamemode(app, state, gm_cv, cfg);
                    });
                } else if caps == CAP_CONTROL {
                    std::thread::spawn(move || serve_control(app, state, cfg, caps));
                } else if caps == CAP_MEDIA {
                    std::thread::spawn(move || serve_media(app, state, cfg, caps));
                } else if caps == CAP_DEVICE {
                    std::thread::spawn(move || serve_device(app, state, cfg, caps));
                } else {
                    std::thread::spawn(move || serve_app(app, state, cfg, caps));
                }
            }
        });
    }
    // lyrad starts centred; give it the kept balance.
    state.lock().unwrap().send_balance();
    let e = serve_lyrad(rd, state.clone());
    // Tell every app its streams are gone before we go.
    let mut st = state.lock().unwrap();
    let all: Vec<(u64, u32)> = st.streams.iter().map(|(id, r)| (r.conn, *id)).collect();
    for (conn, stream) in all {
        st.to_app(conn, &ToApp::StreamLost { stream });
    }
    e
}

#[cfg(test)]
mod volume_mode_tests {
    use super::*;

    #[test]
    fn automatic_uses_the_devices_control_when_it_has_one() {
        assert_eq!(resolve_volume_mode(None, true), VolumeMode::Hardware);
        assert_eq!(resolve_volume_mode(None, false), VolumeMode::Digital);
    }

    #[test]
    fn the_users_choice_wins_but_hardware_needs_a_control() {
        assert_eq!(resolve_volume_mode(Some(VolumeMode::Fixed), false), VolumeMode::Fixed);
        assert_eq!(resolve_volume_mode(Some(VolumeMode::Fixed), true), VolumeMode::Fixed);
        assert_eq!(resolve_volume_mode(Some(VolumeMode::Digital), true), VolumeMode::Digital);
        assert_eq!(resolve_volume_mode(Some(VolumeMode::Hardware), true), VolumeMode::Hardware);
        assert_eq!(resolve_volume_mode(Some(VolumeMode::Hardware), false), VolumeMode::Digital);
    }

    #[test]
    fn only_a_digital_output_scales_the_mix_and_mute_always_silences() {
        assert_eq!(master_in_mix(VolumeMode::Digital, 0.25, false), 0.25);
        assert_eq!(master_in_mix(VolumeMode::Hardware, 0.25, false), 1.0);
        assert_eq!(master_in_mix(VolumeMode::Fixed, 0.25, false), 1.0, "the amplifier is the volume");
        assert_eq!(master_in_mix(VolumeMode::Fixed, 0.25, true), 0.0, "mute still mutes");
        // A muted Digital master is already 0 in master_gain; Hardware mutes on the device.
        assert_eq!(master_in_mix(VolumeMode::Hardware, 0.0, true), 1.0);
    }
}

#[cfg(test)]
mod gamemode_tests {
    use super::*;
    use crate::gamemode::MIN_TTL_MS;
    use std::os::unix::net::UnixStream;

    #[test]
    fn only_the_alarm_surface_rings_and_only_music_plays_as_music() {
        assert!(role_allowed(WireRole::Alarm, wire::ALARM_APP));
        assert!(role_allowed(WireRole::Music, wire::MUSIC_APP));
        for app in ["org.atrium.player", "org.atrium.music.helper", "org.atrium.musi", "", "com.example.music"] {
            assert!(!role_allowed(WireRole::Music, app), "{app}");
            assert!(!role_allowed(WireRole::Alarm, app), "{app}");
            assert!(role_allowed(WireRole::Media, app));
        }
        assert!(!role_allowed(WireRole::Music, wire::ALARM_APP));
        assert!(!role_allowed(WireRole::Alarm, wire::MUSIC_APP));
    }

    #[test]
    fn an_alarm_plays_through_mute_and_app_levels() {
        let mut st = test_state();
        insert_stream(&mut st, 1, 1, 50_001, "alice", WireRole::Alarm, 50, true);
        insert_stream(&mut st, 2, 1, 50_001, "alice", WireRole::Notification, 50, true);
        st.streams.get_mut(&1).unwrap().app_id = wire::ALARM_APP.into();
        st.streams.get_mut(&2).unwrap().app_id = wire::ALARM_APP.into();
        st.volumes.update("alice", |u| {
            u.master_muted = true;
        }).unwrap();
        st.volumes.update("alice", |u| {
            u.apps.insert(wire::ALARM_APP.into(), crate::volumes::Level { volume: 0.0, muted: true, ..Default::default() });
        }).unwrap();
        st.recompute();
        let (alarm, note) = (&st.streams[&1], &st.streams[&2]);
        assert!(alarm.user_gain >= wire::ALARM_FLOOR, "muted master and app: the alarm still sounds ({})", alarm.user_gain);
        assert!(State::total_db(alarm) > HELD_DB);
        assert_eq!(note.user_gain, 0.0, "a notification stays muted");
        assert_eq!(alarm_in_mix(VolumeMode::Digital, 0.9, false), 0.9, "above the floor the master holds");
        assert!(st.alarm_sent, "a Hardware output is lifted while it rings");
        assert_eq!(st.streams[&1].sent_floored, Some(true), "the shelf is told the alarm plays only at the floor");
        assert_eq!(st.streams[&2].sent_floored, None, "only alarm streams are told");
        st.volumes.update("alice", |u| {
            u.master_muted = false;
            u.master = 0.9;
        }).unwrap();
        st.recompute();
        assert_eq!(st.streams[&1].sent_floored, Some(false), "unmuted at 90%: the card says nothing");
        assert!(alarm_floored(VolumeMode::Hardware, 0.2, false));
        assert!(!alarm_floored(VolumeMode::Fixed, 0.0, true), "a Fixed output's level is unknown");
    }

    fn test_state() -> State {
        let (lyrad, _peer) = UnixStream::pair().unwrap();
        let spk = Device { id: 0, kind: DeviceKind::Speakers };
        State {
            sess: Session::new(vec![spk], spk.id),
            ext: HashMap::new(),
            pending_devices: HashMap::new(),
            next_output: 1,
            next_engine: 1,
            gone_seq: 0,
            last_user: None,
            media: MediaRegistry::default(),
            media_conns: HashMap::new(),
            volumes: VolumeStore::new(None),
            outputs: OutputSettings::default(),
            state_dir: None,
            device_channels: 2,
            builtin_card: String::new(),
            builtin_hw: false,
            seat: None,
            controls: HashMap::new(),
            tickets: HashMap::new(),
            lyrad,
            next_stream: 1,
            next_conn: 0,
            period_frames: 128,
            streams: HashMap::new(),
            apps: HashMap::new(),
            gamemode_leases: HashMap::new(),
            alarm_sent: false,
        }
    }

    fn insert_stream(
        st: &mut State,
        id: u32,
        conn: u64,
        uid: u32,
        user: &str,
        role: WireRole,
        buffer_ms: u32,
        open: bool,
    ) {
        let rate = 48_000;
        let ring_frames = ((rate as u64 * buffer_ms as u64).div_ceil(1000)).max(1).next_power_of_two();
        let baseline = baseline_target_fill_frames(rate, buffer_ms, ring_frames);
        st.sess.open(Stream::new(id, role_from_wire(role))).unwrap();
        st.streams.insert(
            id,
            StreamRec {
                conn,
                uid,
                user: user.into(),
                app_id: format!("app.{uid}"),
                label: "Stream".into(),
                role,
                tag: id,
                rate,
                ring_frames,
                ring_bytes: (ring_frames as usize) * 8,
                baseline_fill_frames: baseline,
                target_fill_frames: baseline,
                duck_protected: false,
                policy_db: 0.0,
                app_gain: 1.0,
                user_gain: 1.0,
                held: false,
                sent_db: None,
                sent_spatial: None,
                sent_floored: None,
                open,
            },
        );
    }

    #[test]
    fn companion_uids_are_strictly_scoped_to_owner() {
        let mut st = test_state();
        let now = Instant::now();
        insert_stream(&mut st, 1, 1, 50_001, "alice", WireRole::Game, 50, true);
        insert_stream(&mut st, 2, 2, 50_002, "alice", WireRole::Communication, 50, true);
        insert_stream(&mut st, 3, 2, 50_002, "alice", WireRole::Media, 50, true);
        insert_stream(&mut st, 4, 3, 50_003, "alice", WireRole::Media, 50, false); // not open yet
        insert_stream(&mut st, 5, 4, 50_010, "bob", WireRole::Communication, 50, true);
        insert_stream(&mut st, 6, 5, 50_011, "bob", WireRole::Media, 50, true);
        // Unfocused second game (Game + Media streams) and transient Notification app
        // must NOT be auto-promoted into Tier U1 companions.
        insert_stream(&mut st, 7, 6, 50_004, "alice", WireRole::Game, 50, true);
        insert_stream(&mut st, 8, 6, 50_004, "alice", WireRole::Media, 50, true);
        insert_stream(&mut st, 9, 7, 50_005, "alice", WireRole::Notification, 50, true);
        insert_stream(&mut st, 10, 8, 50_006, "alice", WireRole::Pro, 50, true);

        assert_eq!(
            st.handle_gamemode_req(
                9,
                Request::QueryCompanions { owner: "alice".into(), exclude_uid: Some(50_001) },
                now,
            ),
            Reply::Companions { owner: "alice".into(), companion_uids: vec![50_002, 50_006] }
        );
        // Even with `exclude_uid: None`, game UIDs (50_001, 50_004) are never companions.
        assert_eq!(
            st.handle_gamemode_req(
                9,
                Request::QueryCompanions { owner: "alice".into(), exclude_uid: None },
                now,
            ),
            Reply::Companions { owner: "alice".into(), companion_uids: vec![50_002, 50_006] }
        );
        assert_eq!(
            st.handle_gamemode_req(
                9,
                Request::QueryCompanions { owner: "bob".into(), exclude_uid: None },
                now,
            ),
            Reply::Companions { owner: "bob".into(), companion_uids: vec![50_010, 50_011] }
        );
        assert!(matches!(
            st.handle_gamemode_req(
                9,
                Request::QueryCompanions { owner: "*".into(), exclude_uid: None },
                now,
            ),
            Reply::Denied { .. }
        ));
    }

    #[test]
    fn ring_fill_target_and_anti_ducking_apply_and_revert_on_ttl_and_eof() {
        let mut st = test_state();
        let t0 = Instant::now();
        insert_stream(&mut st, 1, 1, 50_001, "alice", WireRole::Game, 50, true);
        insert_stream(&mut st, 2, 2, 50_002, "alice", WireRole::Communication, 50, true);
        insert_stream(&mut st, 3, 3, 50_003, "alice", WireRole::Media, 50, true);
        st.recompute();
        assert_eq!(st.streams[&1].policy_db, -18.0, "baseline game stream ducked by comms");
        assert_eq!(st.streams[&1].target_fill_frames, 2400);

        // Acquire lease (requested 500ms clamped up to 5000ms).
        let rep = st.handle_gamemode_req(
            77,
            Request::AcquireLease {
                lease_id: 1,
                owner: "alice".into(),
                game_uid: 50_001,
                ttl_ms: 500,
            },
            t0,
        );
        assert_eq!(
            rep,
            Reply::LeaseOk {
                lease_id: 1,
                expires_in_ms: MIN_TTL_MS,
                affected_streams: 1,
                target_fill_frames: 256,
            }
        );
        assert_eq!(st.streams[&1].target_fill_frames, 256);
        assert!(st.streams[&1].duck_protected);
        assert_eq!(st.streams[&1].policy_db, 0.0, "game stream protected from comms ducking");
        // Voice chat & background media keep baseline fill targets; background media still ducks.
        assert_eq!(st.streams[&2].target_fill_frames, 2400);
        assert_eq!(st.streams[&3].target_fill_frames, 2400);
        assert_eq!(st.streams[&3].policy_db, -18.0);

        // Before 5s TTL expires, still active; at 5s TTL expires and reverts!
        assert!(!st.prune_expired_gamemode(t0 + Duration::from_secs(4)));
        assert!(st.prune_expired_gamemode(t0 + Duration::from_millis(MIN_TTL_MS)));
        st.apply_gamemode_streams(t0 + Duration::from_millis(MIN_TTL_MS));
        assert_eq!(st.streams[&1].target_fill_frames, 2400);
        assert!(!st.streams[&1].duck_protected);
        assert_eq!(st.streams[&1].policy_db, -18.0);

        // Re-acquire on conn 88, then simulate socket EOF cleanup.
        let t1 = t0 + Duration::from_secs(6);
        assert!(matches!(
            st.handle_gamemode_req(
                88,
                Request::AcquireLease { lease_id: 2, owner: "alice".into(), game_uid: 50_001, ttl_ms: 8_000 },
                t1,
            ),
            Reply::LeaseOk { affected_streams: 1, target_fill_frames: 256, .. }
        ));
        assert_eq!(st.streams[&1].policy_db, 0.0);
        st.release_gamemode_for_conn(88, t1 + Duration::from_secs(1));
        assert_eq!(st.streams[&1].target_fill_frames, 2400);
        assert!(!st.streams[&1].duck_protected);
        assert_eq!(st.streams[&1].policy_db, -18.0);
    }

    #[test]
    fn acquire_and_refresh_reject_zero_lease_id_or_game_uid() {
        let mut st = test_state();
        let now = Instant::now();
        for req in [
            Request::AcquireLease {
                lease_id: 0,
                owner: "alice".into(),
                game_uid: 50_001,
                ttl_ms: 5_000,
            },
            Request::AcquireLease {
                lease_id: 1,
                owner: "alice".into(),
                game_uid: 0,
                ttl_ms: 5_000,
            },
            Request::RefreshLease {
                lease_id: 0,
                owner: "alice".into(),
                game_uid: 50_001,
                ttl_ms: 5_000,
            },
            Request::RefreshLease {
                lease_id: 1,
                owner: "alice".into(),
                game_uid: 0,
                ttl_ms: 5_000,
            },
        ] {
            assert_eq!(
                st.handle_gamemode_req(9, req, now),
                Reply::Denied {
                    reason: "invalid lease_id or game_uid".into(),
                }
            );
            assert!(st.gamemode_leases.is_empty());
        }
    }

    #[test]
    fn gamemode_connection_slot_caps_at_max_and_releases_on_drop() {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut slots = Vec::with_capacity(MAX_GAMEMODE_CONNECTIONS);
        for _ in 0..MAX_GAMEMODE_CONNECTIONS {
            slots.push(try_acquire_gamemode_slot(&counter).expect("slot within cap"));
        }
        assert_eq!(counter.load(Ordering::Acquire), MAX_GAMEMODE_CONNECTIONS);
        assert!(try_acquire_gamemode_slot(&counter).is_none());

        // Dropping one slot frees capacity for exactly one more connection.
        slots.pop();
        assert_eq!(counter.load(Ordering::Acquire), MAX_GAMEMODE_CONNECTIONS - 1);
        let replacement = try_acquire_gamemode_slot(&counter).expect("freed slot available");
        assert_eq!(counter.load(Ordering::Acquire), MAX_GAMEMODE_CONNECTIONS);
        assert!(try_acquire_gamemode_slot(&counter).is_none());

        drop(replacement);
        drop(slots);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }
}
