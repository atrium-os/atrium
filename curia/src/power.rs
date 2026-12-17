//! Power, Battery, Posture, and Sleep settings model + bounded `moderamend-power.sock` client.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pergola::reactive::Mutable;

/// Default `moderamend` power socket path inside service/session jails.
pub const DEFAULT_POWER_SOCK: &str = "/var/run/atrium/moderamen-power/moderamend-power.sock";

/// Hard upper bound on a single `moderamend` reply frame (`moderamen::proto::MAX_POWER_FRAME`).
pub const MAX_POWER_FRAME_BYTES: usize = 16 * 1024;

const MAX_STR_BYTES: usize = 4096;
const MAX_JSON_DEPTH: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const SUSPEND_IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum named personas per user configured to lock on sleep (`moderamen::proto::MAX_LOCK_PERSONAS`).
pub const MAX_LOCK_PERSONAS: usize = 8;
/// Maximum persona token length (`portcullis_peer::valid_person_persona`).
pub const MAX_PERSONA_LEN: usize = 32;

/// Validate a named persona token (`1..=32` of `[a-z0-9-]`, starting with `[a-z]`,
/// never `"personal"` or `"portal"`).
pub fn valid_persona_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PERSONA_LEN
        && name != "personal"
        && name != "portal"
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Override socket path for tests, defaulting to [`DEFAULT_POWER_SOCK`].
pub fn power_socket_path() -> PathBuf {
    std::env::var_os("CURIA_POWER_SOCK")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_POWER_SOCK))
}

/// Performance/power posture modes mapped to `moderamend` `PostureMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PostureChoice {
    #[default]
    Auto,
    LowPower,
    Balanced,
    Performance,
}

impl PostureChoice {
    pub const ALL: [Self; 4] = [
        Self::Auto,
        Self::LowPower,
        Self::Balanced,
        Self::Performance,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::LowPower => "Low Power",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }

    pub fn from_wire(mode: &str, level: Option<u64>) -> Self {
        match mode {
            "auto" => Self::Auto,
            "manual" => match level.unwrap_or(5) {
                0..=3 => Self::LowPower,
                4..=6 => Self::Balanced,
                _ => Self::Performance,
            },
            _ => Self::Auto,
        }
    }

    fn mode_json(self) -> &'static str {
        match self {
            Self::Auto => r#"{"mode":"auto"}"#,
            Self::LowPower => r#"{"mode":"manual","level":2}"#,
            Self::Balanced => r#"{"mode":"manual","level":5}"#,
            Self::Performance => r#"{"mode":"manual","level":8}"#,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::LowPower => 1,
            Self::Balanced => 2,
            Self::Performance => 3,
        }
    }
}

/// Configurable AC/battery idle timeouts & backlight targets (`moderamen::proto::IdleTimeouts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerTimeouts {
    pub ac_dim_secs: u64,
    pub ac_lock_secs: u64,
    /// D3 lock-to-display-off grace on AC (default `30` s).
    pub ac_lock_display_off_secs: u64,
    pub ac_suspend_secs: u64,
    pub bat_dim_secs: u64,
    pub bat_lock_secs: u64,
    /// D3 lock-to-display-off grace on battery (default `15` s).
    pub bat_lock_display_off_secs: u64,
    pub bat_suspend_secs: u64,
    pub dim_backlight_percent: u8,
    pub normal_backlight_percent: u8,
    pub low_battery_threshold: u8,
}

impl Default for PowerTimeouts {
    fn default() -> Self {
        Self {
            ac_dim_secs: 300,
            ac_lock_secs: 600,
            ac_lock_display_off_secs: 30,
            ac_suspend_secs: 0,
            bat_dim_secs: 120,
            bat_lock_secs: 180,
            bat_lock_display_off_secs: 15,
            bat_suspend_secs: 600,
            dim_backlight_percent: 20,
            normal_backlight_percent: 80,
            low_battery_threshold: 20,
        }
    }
}

impl PowerTimeouts {
    fn to_json(self) -> String {
        format!(
            concat!(
                r#"{{"ac_dim_secs":{},"ac_lock_secs":{},"ac_lock_display_off_secs":{},"ac_suspend_secs":{},"#,
                r#""bat_dim_secs":{},"bat_lock_secs":{},"bat_lock_display_off_secs":{},"bat_suspend_secs":{},"#,
                r#""dim_backlight_percent":{},"normal_backlight_percent":{},"low_battery_threshold":{}}}"#
            ),
            self.ac_dim_secs,
            self.ac_lock_secs,
            self.ac_lock_display_off_secs,
            self.ac_suspend_secs,
            self.bat_dim_secs,
            self.bat_lock_secs,
            self.bat_lock_display_off_secs,
            self.bat_suspend_secs,
            self.dim_backlight_percent,
            self.normal_backlight_percent,
            self.low_battery_threshold,
        )
    }
}

pub const DIM_PRESETS: [(&str, u64); 5] = [
    ("1 min", 60),
    ("2 min", 120),
    ("5 min", 300),
    ("10 min", 600),
    ("Never", 0),
];

pub const LOCK_PRESETS: [(&str, u64); 5] = [
    ("1 min", 60),
    ("3 min", 180),
    ("5 min", 300),
    ("10 min", 600),
    ("Never", 0),
];

pub const DISPLAY_OFF_PRESETS: [(&str, u64); 4] = [
    ("15 s", 15),
    ("30 s", 30),
    ("1 min", 60),
    ("Never", 0),
];

pub const SUSPEND_PRESETS: [(&str, u64); 4] = [
    ("10 min", 600),
    ("20 min", 1200),
    ("30 min", 1800),
    ("Never", 0),
];

pub const DIM_PCT_PRESETS: [(&str, u8); 4] = [
    ("10%", 10),
    ("20%", 20),
    ("30%", 30),
    ("40%", 40),
];

pub const NORMAL_PCT_PRESETS: [(&str, u8); 4] = [
    ("50%", 50),
    ("70%", 70),
    ("80%", 80),
    ("100%", 100),
];

/// Return labels and matching index for a duration preset slice; appends custom value if needed.
pub fn u64_preset_options(presets: &[(&'static str, u64)], current: u64) -> (Vec<String>, Vec<u64>, usize) {
    let mut labels: Vec<String> = presets.iter().map(|(l, _)| (*l).to_string()).collect();
    let mut values: Vec<u64> = presets.iter().map(|(_, v)| *v).collect();
    if let Some(pos) = values.iter().position(|&v| v == current) {
        return (labels, values, pos);
    }
    labels.push(format!("{current} s"));
    values.push(current);
    let last = values.len() - 1;
    (labels, values, last)
}

/// Return labels and matching index for a percentage preset slice; appends custom value if needed.
pub fn u8_preset_options(presets: &[(&'static str, u8)], current: u8) -> (Vec<String>, Vec<u8>, usize) {
    let mut labels: Vec<String> = presets.iter().map(|(l, _)| (*l).to_string()).collect();
    let mut values: Vec<u8> = presets.iter().map(|(_, v)| *v).collect();
    if let Some(pos) = values.iter().position(|&v| v == current) {
        return (labels, values, pos);
    }
    labels.push(format!("{current}%"));
    values.push(current);
    let last = values.len() - 1;
    (labels, values, last)
}

/// Live `moderamend` power snapshot parsed from `PowerReply::Status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerSnapshot {
    pub posture: PostureChoice,
    pub baseline_posture: u8,
    pub stage: String,
    pub on_ac: bool,
    pub battery_percent: Option<u8>,
    pub battery_charging: bool,
    pub lid_open: bool,
    pub external_displays: u32,
    pub thermal_critical: bool,
    pub blank_inhibited: bool,
    pub sleep_inhibited: bool,
    pub active_inhibitors: usize,
    pub timeouts: PowerTimeouts,
    pub lock_personas_on_sleep: Vec<String>,
}

impl Default for PowerSnapshot {
    fn default() -> Self {
        Self {
            posture: PostureChoice::Auto,
            baseline_posture: 5,
            stage: "active".into(),
            on_ac: true,
            battery_percent: None,
            battery_charging: false,
            lid_open: true,
            external_displays: 0,
            thermal_critical: false,
            blank_inhibited: false,
            sleep_inhibited: false,
            active_inhibitors: 0,
            timeouts: PowerTimeouts::default(),
            lock_personas_on_sleep: Vec::new(),
        }
    }
}

/// User-initiated power transitions dispatched through `moderamend-power.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Lock,
    Suspend,
}

impl PowerAction {
    fn wire_name(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::Suspend => "suspend",
        }
    }

    fn done_note(self) -> &'static str {
        match self {
            Self::Lock => "Lock requested",
            Self::Suspend => "Sleep requested",
        }
    }
}

/// Background request queued by the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerWant {
    Refresh,
    SetPosture(PostureChoice),
    SetTimeouts(PowerTimeouts),
    SetPersonaLockOnSleep { persona: String, lock: bool },
    Action(PowerAction),
}

/// Background result delivered to `CuriaView`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerGot {
    Status(Result<PowerSnapshot, String>),
    Updated(Result<String, String>),
}

/// State model for Curia's Power & Battery settings page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PowerPage {
    pub available: bool,
    pub snapshot: PowerSnapshot,
    pub status_note: Option<(bool, String)>,
    pub busy: bool,
    wants: Vec<PowerWant>,
}

impl PowerPage {
    pub fn refresh(&mut self) {
        if !self.wants.contains(&PowerWant::Refresh) {
            self.wants.push(PowerWant::Refresh);
        }
    }

    pub fn set_posture(&mut self, posture: PostureChoice) {
        self.snapshot.posture = posture;
        self.busy = true;
        self.status_note = None;
        self.wants.push(PowerWant::SetPosture(posture));
    }

    pub fn update_timeouts(&mut self, timeouts: PowerTimeouts) {
        self.snapshot.timeouts = timeouts;
        self.busy = true;
        self.status_note = None;
        self.wants.push(PowerWant::SetTimeouts(timeouts));
    }

    pub fn is_persona_locked_on_sleep(&self, persona: &str) -> bool {
        self.snapshot.lock_personas_on_sleep.iter().any(|p| p == persona)
    }

    pub fn set_persona_lock_on_sleep(&mut self, persona: &str, lock: bool) {
        if !valid_persona_name(persona) {
            self.status_note = Some((true, format!("invalid persona name {persona:?}")));
            return;
        }
        if lock {
            if !self.is_persona_locked_on_sleep(persona) {
                if self.snapshot.lock_personas_on_sleep.len() >= MAX_LOCK_PERSONAS {
                    self.status_note = Some((
                        true,
                        format!("at most {MAX_LOCK_PERSONAS} personas may lock on sleep"),
                    ));
                    return;
                }
                self.snapshot.lock_personas_on_sleep.push(persona.to_string());
                self.snapshot.lock_personas_on_sleep.sort();
            }
        } else {
            self.snapshot.lock_personas_on_sleep.retain(|p| p != persona);
        }
        self.busy = true;
        self.status_note = None;
        self.wants.push(PowerWant::SetPersonaLockOnSleep {
            persona: persona.to_string(),
            lock,
        });
    }

    pub fn request_action(&mut self, action: PowerAction) {
        self.busy = true;
        self.status_note = None;
        self.wants.push(PowerWant::Action(action));
    }

    pub fn take_wants(&mut self) -> Vec<PowerWant> {
        std::mem::take(&mut self.wants)
    }

    pub fn apply(&mut self, got: PowerGot) {
        match got {
            PowerGot::Status(Ok(snap)) => {
                self.available = true;
                self.snapshot = snap;
                self.busy = false;
                if matches!(&self.status_note, Some((true, _))) {
                    self.status_note = None;
                }
            }
            PowerGot::Status(Err(why)) => {
                self.available = false;
                self.busy = false;
                self.status_note = Some((true, why));
            }
            PowerGot::Updated(Ok(msg)) => {
                self.busy = false;
                self.status_note = Some((false, msg));
                self.refresh();
            }
            PowerGot::Updated(Err(why)) => {
                self.busy = false;
                self.status_note = Some((true, why));
                self.refresh();
            }
        }
    }

    pub fn summary(&self) -> String {
        if !self.available {
            return "moderamend power socket unavailable".into();
        }
        let supply = match (self.snapshot.on_ac, self.snapshot.battery_percent, self.snapshot.battery_charging) {
            (_, Some(pct), true) => format!("Battery {}% (charging)", pct.min(100)),
            (false, Some(pct), false) => format!("Battery {}%", pct.min(100)),
            (true, Some(pct), false) => format!("AC power · Battery {}%", pct.min(100)),
            (true, None, _) => "AC power".into(),
            (false, None, _) => "Battery".into(),
        };
        format!(
            "{supply} · {} ({}) · {}",
            self.snapshot.posture.label(),
            self.snapshot.baseline_posture,
            self.snapshot.stage,
        )
    }
}

pub fn with_power(m: &Mutable<PowerPage>, f: impl FnOnce(&mut PowerPage)) {
    let mut p = m.get_cloned();
    f(&mut p);
    m.set(p);
}

fn frame_bytes(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn read_bounded_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .map_err(|e| format!("read power reply header: {e}"))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_POWER_FRAME_BYTES {
        return Err(format!(
            "power reply frame length {len} outside 1..={MAX_POWER_FRAME_BYTES}"
        ));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|e| format!("read power reply body: {e}"))?;
    Ok(buf)
}

pub fn query_power_over_stream<S: Read + Write>(stream: &mut S) -> Result<PowerSnapshot, String> {
    stream
        .write_all(&frame_bytes(br#"{"op":"query_power"}"#))
        .map_err(|e| format!("write query_power: {e}"))?;
    let bytes = read_bounded_frame(stream)?;
    match parse_power_reply(&bytes).map_err(str::to_string)? {
        ParsedReply::Status(snap) => Ok(snap),
        ParsedReply::Denied(reason) => Err(reason),
        ParsedReply::Ok => Err("unexpected ok reply to query_power".into()),
    }
}

pub fn send_want_over_stream<S: Read + Write>(stream: &mut S, want: &PowerWant) -> Result<String, String> {
    let (body, ok_msg) = match want {
        PowerWant::Refresh => return query_power_over_stream(stream).map(|_| String::new()),
        PowerWant::SetPosture(p) => (
            format!(r#"{{"op":"set_posture","mode":{}}}"#, p.mode_json()),
            format!("Power posture set to {}", p.label()),
        ),
        PowerWant::SetTimeouts(t) => (
            format!(r#"{{"op":"set_timeouts","timeouts":{}}}"#, t.to_json()),
            "Idle and display timeouts updated".into(),
        ),
        PowerWant::SetPersonaLockOnSleep { persona, lock } => {
            if !valid_persona_name(persona) {
                return Err(format!("invalid named persona {persona:?}"));
            }
            let display = crate::apps::persona_name(persona);
            let msg = if *lock {
                format!("{display} will lock on sleep")
            } else {
                format!("{display} will stay open across sleep")
            };
            (
                format!(
                    r#"{{"op":"set_persona_lock_on_sleep","persona":"{}","lock":{}}}"#,
                    persona, lock
                ),
                msg,
            )
        }
        PowerWant::Action(a) => (
            format!(r#"{{"op":"request_action","action":"{}"}}"#, a.wire_name()),
            a.done_note().into(),
        ),
    };
    stream
        .write_all(&frame_bytes(body.as_bytes()))
        .map_err(|e| format!("write moderamend-power request: {e}"))?;
    let bytes = read_bounded_frame(stream)?;
    match parse_power_reply(&bytes).map_err(str::to_string)? {
        ParsedReply::Ok | ParsedReply::Status(_) => Ok(ok_msg),
        ParsedReply::Denied(reason) => Err(reason),
    }
}

pub fn query_power_at(sock: &Path) -> Result<PowerSnapshot, String> {
    let mut stream =
        UnixStream::connect(sock).map_err(|e| format!("moderamend-power unavailable: {e}"))?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    query_power_over_stream(&mut stream)
}

pub fn send_want_at(sock: &Path, want: &PowerWant) -> Result<String, String> {
    let mut stream =
        UnixStream::connect(sock).map_err(|e| format!("moderamend-power unavailable: {e}"))?;
    let read_timeout = if matches!(want, PowerWant::Action(PowerAction::Suspend)) {
        SUSPEND_IO_TIMEOUT
    } else {
        IO_TIMEOUT
    };
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    send_want_over_stream(&mut stream, want)
}

pub fn query_power_default() -> Result<PowerSnapshot, String> {
    query_power_at(&power_socket_path())
}

pub fn send_want_default(want: &PowerWant) -> Result<String, String> {
    send_want_at(&power_socket_path(), want)
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedReply {
    Status(PowerSnapshot),
    Ok,
    Denied(String),
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), &'static str> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err("unexpected json delimiter")
        }
    }

    fn take_literal(&mut self, lit: &[u8]) -> Result<(), &'static str> {
        self.skip_ws();
        let end = self.pos.checked_add(lit.len()).ok_or("overflow")?;
        if self.bytes.get(self.pos..end) == Some(lit) {
            self.pos = end;
            Ok(())
        } else {
            Err("invalid json literal")
        }
    }

    fn parse_bool(&mut self) -> Result<bool, &'static str> {
        match self.peek() {
            Some(b't') => {
                self.take_literal(b"true")?;
                Ok(true)
            }
            Some(b'f') => {
                self.take_literal(b"false")?;
                Ok(false)
            }
            _ => Err("expected boolean"),
        }
    }

    fn parse_u64(&mut self) -> Result<u64, &'static str> {
        self.skip_ws();
        let start = self.pos;
        while matches!(self.bytes.get(self.pos), Some(b) if b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err("expected integer");
        }
        let s = std::str::from_utf8(self.bytes.get(start..self.pos).ok_or("bad integer slice")?)
            .map_err(|_| "bad utf8")?;
        s.parse::<u64>().map_err(|_| "integer overflow")
    }

    fn parse_string(&mut self) -> Result<String, &'static str> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => out.push(esc as char),
                    }
                }
                0..=0x1f => return Err("control character in string"),
                _ => {
                    let start = self.pos - 1;
                    let rest = self.bytes.get(start..).ok_or("eof")?;
                    let valid = match std::str::from_utf8(rest) {
                        Ok(s) => s,
                        Err(e) => std::str::from_utf8(
                            rest.get(..e.valid_up_to()).ok_or("bad utf8")?,
                        )
                        .map_err(|_| "bad utf8")?,
                    };
                    let ch = valid.chars().next().ok_or("bad utf8")?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
            if out.len() > MAX_STR_BYTES {
                return Err("json string exceeds limit");
            }
        }
        Err("unterminated json string")
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), &'static str> {
        if depth > MAX_JSON_DEPTH {
            return Err("json nesting too deep");
        }
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b't') => self.take_literal(b"true"),
            Some(b'f') => self.take_literal(b"false"),
            Some(b'n') => self.take_literal(b"null"),
            Some(b'{') => {
                self.expect_byte(b'{')?;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected , or }"),
                    }
                }
            }
            Some(b'[') => {
                self.expect_byte(b'[')?;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected , or ]"),
                    }
                }
            }
            _ => {
                if self.bytes.get(self.pos) == Some(&b'-') {
                    self.pos += 1;
                }
                let _ = self.parse_u64()?;
                Ok(())
            }
        }
    }

    fn parse_posture_mode(&mut self) -> Result<PostureChoice, &'static str> {
        self.expect_byte(b'{')?;
        let mut mode = String::new();
        let mut level = None;
        if self.peek() != Some(b'}') {
            loop {
                let k = self.parse_string()?;
                self.expect_byte(b':')?;
                match k.as_str() {
                    "mode" => mode = self.parse_string()?,
                    "level" => level = Some(self.parse_u64()?),
                    _ => self.skip_value(1)?,
                }
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => break,
                    _ => return Err("expected , or }"),
                }
            }
        }
        self.expect_byte(b'}')?;
        Ok(PostureChoice::from_wire(&mode, level))
    }

    fn parse_timeouts(&mut self) -> Result<PowerTimeouts, &'static str> {
        self.expect_byte(b'{')?;
        let mut t = PowerTimeouts::default();
        if self.peek() != Some(b'}') {
            loop {
                let k = self.parse_string()?;
                self.expect_byte(b':')?;
                match k.as_str() {
                    "ac_dim_secs" => t.ac_dim_secs = self.parse_u64()?,
                    "ac_lock_secs" => t.ac_lock_secs = self.parse_u64()?,
                    "ac_lock_display_off_secs" => t.ac_lock_display_off_secs = self.parse_u64()?,
                    "ac_suspend_secs" => t.ac_suspend_secs = self.parse_u64()?,
                    "bat_dim_secs" => t.bat_dim_secs = self.parse_u64()?,
                    "bat_lock_secs" => t.bat_lock_secs = self.parse_u64()?,
                    "bat_lock_display_off_secs" => t.bat_lock_display_off_secs = self.parse_u64()?,
                    "bat_suspend_secs" => t.bat_suspend_secs = self.parse_u64()?,
                    "dim_backlight_percent" => t.dim_backlight_percent = self.parse_u64()?.min(100) as u8,
                    "normal_backlight_percent" => t.normal_backlight_percent = self.parse_u64()?.min(100) as u8,
                    "low_battery_threshold" => t.low_battery_threshold = self.parse_u64()?.min(100) as u8,
                    _ => self.skip_value(1)?,
                }
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => break,
                    _ => return Err("expected , or }"),
                }
            }
        }
        self.expect_byte(b'}')?;
        Ok(t)
    }

    fn parse_persona_array(&mut self) -> Result<Vec<String>, &'static str> {
        self.expect_byte(b'[')?;
        let mut out = Vec::new();
        if self.peek() != Some(b']') {
            loop {
                if out.len() >= MAX_LOCK_PERSONAS {
                    return Err("lock_personas_on_sleep exceeds limit");
                }
                let p = self.parse_string()?;
                if !valid_persona_name(&p) {
                    return Err("invalid persona in lock_personas_on_sleep");
                }
                if !out.contains(&p) {
                    out.push(p);
                }
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => break,
                    _ => return Err("expected , or ]"),
                }
            }
        }
        self.expect_byte(b']')?;
        out.sort();
        Ok(out)
    }
}

fn sanitize_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

fn parse_power_reply(bytes: &[u8]) -> Result<ParsedReply, &'static str> {
    if bytes.len() > MAX_POWER_FRAME_BYTES {
        return Err("oversized power reply");
    }
    let _ = std::str::from_utf8(bytes).map_err(|_| "invalid utf-8")?;
    let mut cur = JsonCursor::new(bytes);
    cur.expect_byte(b'{')?;
    let mut kind: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut snap = PowerSnapshot::default();
    if cur.peek() != Some(b'}') {
        loop {
            let k = cur.parse_string()?;
            cur.expect_byte(b':')?;
            match k.as_str() {
                "kind" => kind = Some(cur.parse_string()?),
                "reason" => {
                    if cur.peek() == Some(b'n') {
                        cur.take_literal(b"null")?;
                    } else {
                        reason = Some(sanitize_token(&cur.parse_string()?));
                    }
                }
                "posture_mode" => snap.posture = cur.parse_posture_mode()?,
                "baseline_posture" => snap.baseline_posture = cur.parse_u64()?.min(10) as u8,
                "stage" => snap.stage = sanitize_token(&cur.parse_string()?),
                "on_ac" => snap.on_ac = cur.parse_bool()?,
                "battery_percent" => {
                    if cur.peek() == Some(b'n') {
                        cur.take_literal(b"null")?;
                        snap.battery_percent = None;
                    } else {
                        snap.battery_percent = Some(cur.parse_u64()?.min(100) as u8);
                    }
                }
                "battery_charging" => snap.battery_charging = cur.parse_bool()?,
                "lid_open" => snap.lid_open = cur.parse_bool()?,
                "external_displays" => snap.external_displays = cur.parse_u64()? as u32,
                "thermal_critical" => snap.thermal_critical = cur.parse_bool()?,
                "blank_inhibited" => snap.blank_inhibited = cur.parse_bool()?,
                "sleep_inhibited" => snap.sleep_inhibited = cur.parse_bool()?,
                "active_inhibitors" => snap.active_inhibitors = cur.parse_u64()? as usize,
                "timeouts" => snap.timeouts = cur.parse_timeouts()?,
                "lock_personas_on_sleep" => snap.lock_personas_on_sleep = cur.parse_persona_array()?,
                _ => cur.skip_value(1)?,
            }
            match cur.peek() {
                Some(b',') => cur.pos += 1,
                Some(b'}') => break,
                _ => return Err("expected , or }"),
            }
        }
    }
    cur.expect_byte(b'}')?;
    cur.skip_ws();
    if cur.pos != bytes.len() {
        return Err("trailing json bytes");
    }
    match kind.as_deref() {
        Some("status") => Ok(ParsedReply::Status(snap)),
        Some("ok") => Ok(ParsedReply::Ok),
        Some("denied") => Ok(ParsedReply::Denied(
            reason.unwrap_or_else(|| "power request denied".into()),
        )),
        _ => Err("unknown power reply kind"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_flat_power_status_posture_and_timeouts() {
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let q = read_bounded_frame(&mut srv).unwrap();
            assert_eq!(std::str::from_utf8(&q).unwrap(), r#"{"op":"query_power"}"#);
            let status_json = br#"{"kind":"status","posture_mode":{"mode":"auto"},"baseline_posture":4,"stage":"active","on_ac":false,"battery_percent":82,"battery_charging":false,"lid_open":true,"external_displays":1,"thermal_critical":false,"blank_inhibited":false,"sleep_inhibited":true,"active_inhibitors":1,"timeouts":{"ac_dim_secs":300,"ac_lock_secs":600,"ac_lock_display_off_secs":30,"ac_suspend_secs":0,"bat_dim_secs":120,"bat_lock_secs":180,"bat_lock_display_off_secs":15,"bat_suspend_secs":600,"dim_backlight_percent":20,"normal_backlight_percent":80,"low_battery_threshold":20}}"#;
            srv.write_all(&frame_bytes(status_json)).unwrap();

            let p = read_bounded_frame(&mut srv).unwrap();
            assert_eq!(
                std::str::from_utf8(&p).unwrap(),
                r#"{"op":"set_posture","mode":{"mode":"manual","level":2}}"#
            );
            srv.write_all(&frame_bytes(br#"{"kind":"ok"}"#)).unwrap();

            let t = read_bounded_frame(&mut srv).unwrap();
            let t_str = std::str::from_utf8(&t).unwrap();
            assert!(t_str.contains(r#""op":"set_timeouts""#));
            assert!(t_str.contains(r#""bat_lock_display_off_secs":15"#));
            srv.write_all(&frame_bytes(br#"{"kind":"ok"}"#)).unwrap();

            let a = read_bounded_frame(&mut srv).unwrap();
            assert_eq!(
                std::str::from_utf8(&a).unwrap(),
                r#"{"op":"request_action","action":"suspend"}"#
            );
            srv.write_all(&frame_bytes(br#"{"kind":"denied","reason":"inhibited"}"#))
                .unwrap();
        });

        let snap = query_power_over_stream(&mut cli).unwrap();
        assert_eq!(snap.posture, PostureChoice::Auto);
        assert_eq!(snap.baseline_posture, 4);
        assert_eq!(snap.battery_percent, Some(82));
        assert_eq!(snap.external_displays, 1);
        assert!(snap.sleep_inhibited);
        assert_eq!(snap.timeouts.ac_lock_display_off_secs, 30);
        assert_eq!(snap.timeouts.bat_lock_display_off_secs, 15);

        send_want_over_stream(&mut cli, &PowerWant::SetPosture(PostureChoice::LowPower)).unwrap();
        send_want_over_stream(&mut cli, &PowerWant::SetTimeouts(snap.timeouts)).unwrap();
        let err = send_want_over_stream(&mut cli, &PowerWant::Action(PowerAction::Suspend)).unwrap_err();
        assert_eq!(err, "inhibited");
        h.join().unwrap();
    }

    #[test]
    fn oversized_and_eof_replies_fail_cleanly() {
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        let _keep = std::thread::spawn(move || {
            let _ = read_bounded_frame(&mut srv);
            let _ = srv.write_all(&((MAX_POWER_FRAME_BYTES as u32) + 1).to_le_bytes());
        });
        let err = query_power_over_stream(&mut cli).unwrap_err();
        assert!(err.contains("outside"), "unexpected err: {err}");

        let (srv, mut cli) = UnixStream::pair().unwrap();
        drop(srv);
        assert!(query_power_over_stream(&mut cli).is_err());
    }

    #[test]
    fn round_trips_and_validates_persona_sleep_locks() {
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let q = read_bounded_frame(&mut srv).unwrap();
            assert_eq!(std::str::from_utf8(&q).unwrap(), r#"{"op":"query_power"}"#);
            let status_json = br#"{"kind":"status","posture_mode":{"mode":"auto"},"baseline_posture":5,"stage":"active","on_ac":true,"battery_percent":null,"battery_charging":false,"lid_open":true,"external_displays":0,"thermal_critical":false,"blank_inhibited":false,"sleep_inhibited":false,"active_inhibitors":0,"timeouts":{"ac_dim_secs":300,"ac_lock_secs":600,"ac_lock_display_off_secs":30,"ac_suspend_secs":0,"bat_dim_secs":120,"bat_lock_secs":180,"bat_lock_display_off_secs":15,"bat_suspend_secs":600,"dim_backlight_percent":20,"normal_backlight_percent":80,"low_battery_threshold":20},"lock_personas_on_sleep":["work","finance"]}"#;
            srv.write_all(&frame_bytes(status_json)).unwrap();

            let p = read_bounded_frame(&mut srv).unwrap();
            assert_eq!(
                std::str::from_utf8(&p).unwrap(),
                r#"{"op":"set_persona_lock_on_sleep","persona":"work","lock":false}"#
            );
            srv.write_all(&frame_bytes(br#"{"kind":"ok"}"#)).unwrap();
        });

        let snap = query_power_over_stream(&mut cli).unwrap();
        assert_eq!(
            snap.lock_personas_on_sleep,
            vec!["finance".to_string(), "work".to_string()]
        );

        let note = send_want_over_stream(
            &mut cli,
            &PowerWant::SetPersonaLockOnSleep {
                persona: "work".into(),
                lock: false,
            },
        )
        .unwrap();
        assert_eq!(note, "Work will stay open across sleep");
        h.join().unwrap();

        let (_srv2, mut cli2) = UnixStream::pair().unwrap();
        for bad in ["personal", "portal", "Work", "../x", ""] {
            assert!(
                send_want_over_stream(
                    &mut cli2,
                    &PowerWant::SetPersonaLockOnSleep {
                        persona: bad.into(),
                        lock: true,
                    },
                )
                .is_err()
            );
        }

        let mut page = PowerPage::default();
        page.set_persona_lock_on_sleep("work", true);
        assert!(page.is_persona_locked_on_sleep("work"));
        assert_eq!(
            page.take_wants(),
            vec![PowerWant::SetPersonaLockOnSleep {
                persona: "work".into(),
                lock: true,
            }]
        );
        page.set_persona_lock_on_sleep("personal", true);
        assert!(matches!(page.status_note, Some((true, _))));
        assert!(page.take_wants().is_empty());
    }
}
