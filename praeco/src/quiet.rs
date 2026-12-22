//! System-wide and per-persona quiet-hours policy (docs/spec/tabula.md §5.3,
//! docs/spec/calendar.md §6.1, docs/spec/mail.md §12).
//!
//! Policy file format (UTF-8, bounded):
//!   `<scope> <rule> [<rule>...]`
//! where:
//! - `<scope>` is `system`, `personal`, or `persona=<name>` (validated with
//!   `portcullis_peer::valid_person_persona`).
//! - `<rule>` is `dnd`, `weekends`, or `HH:MM-HH:MM` (24-hour local time;
//!   `to < from` wraps past midnight).
//!
//! Fails closed: if a configured policy file exists but is unreadable,
//! oversized or malformed — or if local time cannot be read while a policy
//! is active — quiet hours evaluate to active (`true`) so intrusive/audible
//! alerts are suppressed rather than leaked.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Environment variable naming the quiet-hours policy file.
pub const ENV_QUIET_POLICY: &str = "PRAECO_QUIET_POLICY";

/// Maximum policy file size in bytes.
pub const MAX_POLICY_BYTES: usize = 16 * 1024;

/// Maximum non-empty rule lines accepted in a policy file.
pub const MAX_POLICY_LINES: usize = 64;

/// Local wall clock used to evaluate quiet hours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalClock {
    /// 0 = Monday .. 6 = Sunday.
    pub weekday: u8,
    /// Minutes since local midnight (`0..1440`).
    pub minute_of_day: u16,
}

impl LocalClock {
    pub fn new(weekday: u8, hour: u8, minute: u8) -> Option<Self> {
        if weekday > 6 || hour >= 24 || minute >= 60 {
            return None;
        }
        Some(Self {
            weekday,
            minute_of_day: u16::from(hour) * 60 + u16::from(minute),
        })
    }

    /// Derive a UTC `LocalClock` from Unix seconds (deterministic helper).
    pub fn from_unix_secs_utc(secs: i64) -> Option<Self> {
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        // 1970-01-01 was Thursday (weekday = 3 when 0 = Monday).
        let weekday = u8::try_from((days + 3).rem_euclid(7)).ok()?;
        let minute_of_day = u16::try_from(rem / 60).ok()?;
        if weekday <= 6 && minute_of_day < 1440 {
            Some(Self {
                weekday,
                minute_of_day,
            })
        } else {
            None
        }
    }

    /// Current local weekday and minute-of-day from the OS timezone.
    pub fn now_local() -> Option<Self> {
        let dur = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        Self::at_unix(dur.as_secs())
    }

    /// Local weekday and minute-of-day of Unix second `secs`.
    pub fn at_unix(secs: u64) -> Option<Self> {
        let secs = libc::time_t::try_from(secs).ok()?;
        let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
        // SAFETY: `secs` is a valid initialized `time_t` pointer and
        // `tm.as_mut_ptr()` points to writable, properly aligned `libc::tm`
        // storage for the duration of the reentrant `localtime_r` call.
        let res = unsafe { libc::localtime_r(&secs, tm.as_mut_ptr()) };
        if res.is_null() {
            return None;
        }
        // SAFETY: `localtime_r` returned non-null, so `tm` is initialized.
        let tm = unsafe { tm.assume_init() };
        if !(0..=6).contains(&tm.tm_wday)
            || !(0..=23).contains(&tm.tm_hour)
            || !(0..=59).contains(&tm.tm_min)
        {
            return None;
        }
        // POSIX `tm_wday` has 0 = Sunday .. 6 = Saturday; convert to 0 = Monday.
        let weekday = ((tm.tm_wday + 6) % 7) as u8;
        let minute_of_day = (tm.tm_hour as u16) * 60 + (tm.tm_min as u16);
        Some(Self {
            weekday,
            minute_of_day,
        })
    }
}

/// Quiet-hours configuration for one scope (system-wide or one persona).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuietWindow {
    /// Do Not Disturb: suppress intrusive/audible alerts at all times.
    pub dnd: bool,
    /// Daily quiet interval `(from_minute, to_minute)`, each `< 1440`.
    /// When `to < from`, wraps across midnight (e.g. 22:00–07:00).
    /// When `from == to`, daily interval is inactive.
    pub window: Option<(u16, u16)>,
    /// Saturday (5) and Sunday (6) are quiet all day.
    pub weekends: bool,
}

impl QuietWindow {
    pub fn is_empty(&self) -> bool {
        !self.dnd && self.window.is_none() && !self.weekends
    }

    /// Evaluate whether quiet hours apply at `clock`.
    /// Invalid clock or out-of-range endpoints fail closed (`true`).
    pub fn is_quiet(&self, clock: LocalClock) -> bool {
        if clock.weekday > 6 || clock.minute_of_day >= 1440 {
            return true;
        }
        if self.dnd {
            return true;
        }
        if self.weekends && clock.weekday >= 5 {
            return true;
        }
        match self.window {
            Some((from, to)) if from >= 1440 || to >= 1440 => true,
            Some((from, to)) if from == to => false,
            Some((from, to)) if from < to => {
                clock.minute_of_day >= from && clock.minute_of_day < to
            }
            Some((from, to)) => clock.minute_of_day >= from || clock.minute_of_day < to,
            None => false,
        }
    }
}

/// System-wide and per-persona quiet-hours policy.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuietPolicy {
    pub system: QuietWindow,
    /// Per-persona windows (`None` = Personal, `Some("work")` = Work, ...).
    pub personas: BTreeMap<Option<String>, QuietWindow>,
}

impl QuietPolicy {
    pub fn is_empty(&self) -> bool {
        self.system.is_empty() && self.personas.values().all(QuietWindow::is_empty)
    }

    /// Set quiet window for a specific persona (`None` = Personal).
    pub fn set_persona(&mut self, persona: Option<String>, window: QuietWindow) {
        self.personas.insert(persona, window);
    }

    /// Evaluate quiet hours for `persona` at `clock`.
    /// System-wide quiet hours apply to every persona; per-persona quiet hours
    /// apply strictly to that persona alone.
    pub fn is_quiet(&self, persona: Option<&str>, clock: LocalClock) -> bool {
        if self.system.is_quiet(clock) {
            return true;
        }
        let key = persona.map(str::to_owned);
        self.personas
            .get(&key)
            .is_some_and(|w| w.is_quiet(clock))
    }

    /// Parse a quiet-hours policy text. Any syntax error or invalid scope
    /// returns `Err(InvalidData)`.
    pub fn parse(text: &str) -> io::Result<Self> {
        let mut policy = Self::default();
        let mut rule_lines = 0usize;
        for raw_line in text.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            rule_lines += 1;
            if rule_lines > MAX_POLICY_LINES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "quiet policy exceeds line limit",
                ));
            }
            let mut parts = line.split_whitespace();
            let Some(scope) = parts.next() else {
                continue;
            };
            let target = match scope {
                "system" => &mut policy.system,
                "personal" => policy.personas.entry(None).or_default(),
                other => {
                    let Some(name) = other.strip_prefix("persona=") else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid quiet policy scope",
                        ));
                    };
                    if !portcullis_peer::valid_person_persona(name) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid persona name in quiet policy",
                        ));
                    }
                    policy.personas.entry(Some(name.to_owned())).or_default()
                }
            };
            let mut saw_rule = false;
            for token in parts {
                saw_rule = true;
                match token {
                    "dnd" => target.dnd = true,
                    "weekends" => target.weekends = true,
                    range => {
                        let parsed = parse_time_range(range).ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid quiet hours rule",
                            )
                        })?;
                        target.window = Some(parsed);
                    }
                }
            }
            if !saw_rule {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "quiet policy scope missing rule",
                ));
            }
        }
        Ok(policy)
    }

    /// Load a quiet-hours policy file.
    /// Returns `Ok(QuietPolicy::default())` only when the file does not exist.
    /// Any I/O error, oversize file, invalid UTF-8, or malformed rule returns `Err`.
    pub fn load(path: &Path) -> io::Result<Self> {
        let Some(bytes) = crate::seat::read_bounded(path, MAX_POLICY_BYTES)? else {
            return Ok(Self::default());
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "quiet policy not UTF-8"))?;
        Self::parse(text)
    }

    /// Evaluate quiet hours from an optional policy path.
    /// Fails closed (`true`) when the policy file is unreadable/corrupt or when
    /// a non-empty policy is configured but `clock` is `None`.
    pub fn is_quiet_at_path(
        path: Option<&Path>,
        persona: Option<&str>,
        clock: Option<LocalClock>,
    ) -> bool {
        let Some(path) = path else {
            return false;
        };
        let Ok(policy) = Self::load(path) else {
            return true;
        };
        if policy.is_empty() {
            return false;
        }
        let Some(clock) = clock else {
            return true;
        };
        policy.is_quiet(persona, clock)
    }
}

/// Policy file path from `primary_env`, falling back to `PRAECO_QUIET_POLICY`.
pub fn path_from_env(primary_env: &str) -> Option<PathBuf> {
    for var in [primary_env, ENV_QUIET_POLICY] {
        if let Some(p) = std::env::var_os(var).filter(|p| !p.is_empty()) {
            return Some(PathBuf::from(p));
        }
    }
    None
}

fn parse_hhmm(s: &str) -> Option<u16> {
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    if !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hh: u16 = h.parse().ok()?;
    let mm: u16 = m.parse().ok()?;
    if hh < 24 && mm < 60 {
        Some(hh * 60 + mm)
    } else {
        None
    }
}

fn parse_time_range(s: &str) -> Option<(u16, u16)> {
    let (from, to) = s.split_once('-')?;
    Some((parse_hhmm(from)?, parse_hhmm(to)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn daily_wraparound_weekends_and_dnd() {
        let mut p = QuietPolicy::default();
        p.set_persona(
            Some("work".into()),
            QuietWindow {
                dnd: false,
                window: Some((19 * 60, 7 * 60)),
                weekends: true,
            },
        );
        // Monday 20:00: quiet in Work, active in Personal.
        let mon_eve = LocalClock::new(0, 20, 0).unwrap();
        assert!(p.is_quiet(Some("work"), mon_eve));
        assert!(!p.is_quiet(None, mon_eve));

        // Tuesday 06:59 vs 07:00 across midnight.
        assert!(p.is_quiet(Some("work"), LocalClock::new(1, 6, 59).unwrap()));
        assert!(!p.is_quiet(Some("work"), LocalClock::new(1, 7, 0).unwrap()));

        // Saturday noon: quiet in Work only.
        let sat_noon = LocalClock::new(5, 12, 0).unwrap();
        assert!(p.is_quiet(Some("work"), sat_noon));
        assert!(!p.is_quiet(None, sat_noon));

        // System-wide DND silences every persona.
        p.system.dnd = true;
        assert!(p.is_quiet(None, LocalClock::new(1, 10, 0).unwrap()));
        assert!(p.is_quiet(Some("work"), LocalClock::new(1, 10, 0).unwrap()));
    }

    #[test]
    fn parses_policy_and_fails_closed_on_malformed_or_unreadable_files() {
        let parsed = QuietPolicy::parse(
            "# comment\nsystem 22:00-07:00\npersona=work 19:00-08:00 weekends\npersonal dnd\n",
        )
        .unwrap();
        let tue_21 = LocalClock::new(1, 21, 0).unwrap();
        assert!(parsed.is_quiet(Some("work"), tue_21));
        assert!(parsed.is_quiet(None, tue_21));
        assert!(!parsed.is_quiet(Some("home"), tue_21));
        assert!(parsed.is_quiet(Some("home"), LocalClock::new(1, 23, 0).unwrap()));

        // Invalid syntax is rejected.
        assert!(QuietPolicy::parse("persona=Work 19:00-08:00").is_err());
        assert!(QuietPolicy::parse("persona=personal 19:00-08:00").is_err());
        assert!(QuietPolicy::parse("unknown 19:00-08:00").is_err());
        assert!(QuietPolicy::parse("system 25:00-07:00").is_err());
        assert!(QuietPolicy::parse("system").is_err());

        // Corrupt policy file fails closed to quiet (`true`).
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("praeco-quiet-{}-{nonce}", std::process::id()));
        assert!(!QuietPolicy::is_quiet_at_path(
            Some(&path),
            Some("work"),
            Some(LocalClock::new(1, 12, 0).unwrap())
        ));
        fs::write(&path, "garbled nonsense\n").unwrap();
        assert!(QuietPolicy::is_quiet_at_path(
            Some(&path),
            Some("work"),
            Some(LocalClock::new(1, 12, 0).unwrap())
        ));
        // Missing clock with active policy also fails closed.
        fs::write(&path, "system 22:00-07:00\n").unwrap();
        assert!(QuietPolicy::is_quiet_at_path(Some(&path), None, None));
        let _ = fs::remove_file(&path);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_local_clock_bounds_and_unix_conversion() {
        let w: u8 = kani::any();
        let h: u8 = kani::any();
        let m: u8 = kani::any();
        match LocalClock::new(w, h, m) {
            Some(c) => {
                assert!(w <= 6 && h < 24 && m < 60);
                assert!(c.weekday <= 6 && c.minute_of_day < 1440);
            }
            None => {
                assert!(w > 6 || h >= 24 || m >= 60);
            }
        }

        let secs: i64 = kani::any();
        let c = LocalClock::from_unix_secs_utc(secs).expect("any unix sec yields a valid UTC LocalClock");
        assert!(c.weekday <= 6 && c.minute_of_day < 1440);
    }

    #[kani::proof]
    fn prove_quiet_window_wraparound_and_fail_closed() {
        let clock = LocalClock {
            weekday: kani::any(),
            minute_of_day: kani::any(),
        };
        let dnd: bool = kani::any();
        let weekends: bool = kani::any();
        let has_win: bool = kani::any();
        let from: u16 = kani::any();
        let to: u16 = kani::any();
        let win = QuietWindow {
            dnd,
            window: has_win.then_some((from, to)),
            weekends,
        };
        let q = win.is_quiet(clock);

        if clock.weekday > 6 || clock.minute_of_day >= 1440 {
            assert!(q, "invalid clock must fail closed to quiet");
        } else if dnd {
            assert!(q);
        } else if weekends && clock.weekday >= 5 {
            assert!(q);
        } else if let Some((f, t)) = win.window {
            if f >= 1440 || t >= 1440 {
                assert!(q, "out-of-range window must fail closed to quiet");
            } else if f == t {
                assert!(!q);
            } else if f < t {
                assert_eq!(q, clock.minute_of_day >= f && clock.minute_of_day < t);
            } else {
                assert_eq!(q, clock.minute_of_day >= f || clock.minute_of_day < t);
            }
        } else {
            assert!(!q);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_parse_hhmm_bounds() {
        let raw: [u8; 5] = kani::any();
        for &b in &raw {
            kani::assume(b < 0x80);
        }
        // SAFETY: all 5 bytes are ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw) };
        if let Some(m) = parse_hhmm(s) {
            assert!(m < 1440);
            assert_eq!(raw[2], b':');
            assert!(raw[0].is_ascii_digit() && raw[1].is_ascii_digit());
            assert!(raw[3].is_ascii_digit() && raw[4].is_ascii_digit());
        }
    }
}
