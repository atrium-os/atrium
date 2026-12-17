//! Live battery, AC, thermal, and posture menu for `forum-bar`.
//!
//! Snapshots arrive over `moderamend-status.sock` (shared with `game_mode.rs`),
//! while posture switches and power actions (Lock, Sleep, Restart, Shut down)
//! are sent over `moderamend-power.sock` (`[u32 LE len][JSON]`).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pergola::widgets::phosphor;
use pergola::widgets::popup::MenuItem;

/// Default `moderamend` power socket path.
pub const DEFAULT_POWER_SOCK: &str = "/var/run/atrium/moderamen-power/moderamend-power.sock";

/// Hard upper bound on a single `moderamend` reply frame (matches `moderamen::proto`).
pub const MAX_POWER_FRAME_BYTES: usize = 16 * 1024;

const MAX_STR_BYTES: usize = 4096;

/// Override socket path for host tests, falling back to `DEFAULT_POWER_SOCK`.
pub fn power_socket_path() -> PathBuf {
    std::env::var_os("FORUM_BAR_POWER_SOCK")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_POWER_SOCK))
}

/// User-selectable power posture levels exposed in `forum-bar`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PowerPosture {
    #[default]
    Auto,
    LowPower,
    Balanced,
    Performance,
}

impl PowerPosture {
    /// Map `(mode, manual_level)` from `moderamend`'s `PostureMode` wire object.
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

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::LowPower => "Low Power",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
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
}

/// Explicit power transitions routed through `moderamend-power.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Lock,
    Suspend,
    Reboot,
    Shutdown,
}

impl PowerAction {
    fn wire_name(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::Suspend => "suspend",
            Self::Reboot => "reboot",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Combined action emitted by the bar power menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerMenuAction {
    SetPosture(PowerPosture),
    Action(PowerAction),
}

/// Live power & supply state rendered by `forum-bar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerShown {
    pub available: bool,
    pub on_ac: bool,
    pub battery_percent: Option<u8>,
    pub battery_charging: bool,
    pub posture: PowerPosture,
    pub baseline_posture: u8,
    pub stage: String,
    pub lid_open: bool,
    pub thermal_critical: bool,
    pub blank_inhibited: bool,
    pub sleep_inhibited: bool,
    pub active_inhibitors: usize,
}

impl Default for PowerShown {
    fn default() -> Self {
        Self {
            available: false,
            on_ac: true,
            battery_percent: None,
            battery_charging: false,
            posture: PowerPosture::Auto,
            baseline_posture: 5,
            stage: "active".into(),
            lid_open: true,
            thermal_critical: false,
            blank_inhibited: false,
            sleep_inhibited: false,
            active_inhibitors: 0,
        }
    }
}

/// Pick the bar icon glyph (verified `phosphor` icons) and optional percentage label.
pub fn battery_glyph_and_label(p: &PowerShown) -> (char, Option<String>) {
    if !p.available {
        return (phosphor::BATTERY_CHARGING, None);
    }
    if p.on_ac && p.battery_percent.is_none() {
        return (phosphor::PLUGS_CONNECTED, None);
    }
    let glyph = if p.battery_charging {
        phosphor::BATTERY_CHARGING
    } else {
        phosphor::BATTERY_HIGH
    };
    let label = p.battery_percent.map(|pct| format!("{}%", pct.min(100)));
    (glyph, label)
}

/// Build menu items and corresponding actions for the bar power dropdown.
pub fn power_menu_items(p: &PowerShown) -> (Vec<MenuItem>, Vec<Option<PowerMenuAction>>) {
    let mut items = Vec::new();
    let mut acts = Vec::new();

    if !p.available {
        items.push(MenuItem::new("Power daemon unavailable").enabled(false));
        acts.push(None);
    } else {
        let supply = match (p.on_ac, p.battery_percent, p.battery_charging) {
            (_, Some(pct), true) => format!("Battery {}% · Charging", pct.min(100)),
            (false, Some(pct), false) => format!("Battery {}%", pct.min(100)),
            (true, Some(pct), false) => format!("AC power · Battery {}%", pct.min(100)),
            (true, None, _) => "AC power".to_string(),
            (false, None, _) => "Battery".to_string(),
        };
        let header = format!("{supply} · {} ({})", p.posture.label(), p.baseline_posture);
        items.push(MenuItem::new(header).enabled(false));
        acts.push(None);

        if p.thermal_critical || p.active_inhibitors > 0 {
            let mut notes = Vec::new();
            if p.thermal_critical {
                notes.push("Thermal limit active".to_string());
            }
            if p.blank_inhibited {
                notes.push(format!("Display sleep inhibited ({})", p.active_inhibitors));
            } else if p.sleep_inhibited {
                notes.push(format!("System sleep inhibited ({})", p.active_inhibitors));
            } else if p.active_inhibitors > 0 {
                notes.push(format!("{} power inhibitor(s)", p.active_inhibitors));
            }
            items.push(MenuItem::new(notes.join(" · ")).enabled(false));
            acts.push(None);
        }
    }

    for (posture, name) in [
        (PowerPosture::Auto, "Auto posture"),
        (PowerPosture::LowPower, "Low Power"),
        (PowerPosture::Balanced, "Balanced"),
        (PowerPosture::Performance, "Performance"),
    ] {
        let label = if p.available && p.posture == posture {
            format!("✓ {name}")
        } else {
            name.to_string()
        };
        items.push(MenuItem::new(label));
        acts.push(Some(PowerMenuAction::SetPosture(posture)));
    }

    for (action, name) in [
        (PowerAction::Lock, "Lock screen"),
        (PowerAction::Suspend, "Sleep"),
        (PowerAction::Reboot, "Restart"),
        (PowerAction::Shutdown, "Shut down"),
    ] {
        items.push(MenuItem::new(name));
        acts.push(Some(PowerMenuAction::Action(action)));
    }

    (items, acts)
}

/// Encode `PowerFrame::SetPosture` JSON frame `[u32 LE len][UTF-8 JSON]`.
pub fn encode_set_posture(posture: PowerPosture) -> Vec<u8> {
    let body = format!(r#"{{"op":"set_posture","mode":{}}}"#, posture.mode_json());
    frame_bytes(body.as_bytes())
}

/// Encode `PowerFrame::RequestAction` JSON frame `[u32 LE len][UTF-8 JSON]`.
pub fn encode_request_action(action: PowerAction) -> Vec<u8> {
    let body = format!(r#"{{"op":"request_action","action":"{}"}}"#, action.wire_name());
    frame_bytes(body.as_bytes())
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

fn check_power_reply(bytes: &[u8]) -> Result<(), String> {
    let s = std::str::from_utf8(bytes).map_err(|_| "power reply not UTF-8".to_string())?;
    if let Some((kind, reason)) = parse_reply_kind_and_reason(s.as_bytes())? {
        if kind == "denied" {
            return Err(reason.unwrap_or_else(|| "power request denied".to_string()));
        }
        return Ok(());
    }
    Err("missing kind in power reply".to_string())
}

fn parse_reply_kind_and_reason(bytes: &[u8]) -> Result<Option<(String, Option<String>)>, String> {
    let mut i = 0usize;
    let skip_ws = |b: &[u8], pos: &mut usize| {
        while *pos < b.len() && matches!(b[*pos], b' ' | b'\t' | b'\r' | b'\n') {
            *pos += 1;
        }
    };
    let read_str = |b: &[u8], pos: &mut usize| -> Result<String, String> {
        skip_ws(b, pos);
        if b.get(*pos) != Some(&b'"') {
            return Err("expected json string".into());
        }
        *pos += 1;
        let mut out = String::new();
        while *pos < b.len() {
            let ch = b[*pos];
            *pos += 1;
            match ch {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *b.get(*pos).ok_or("unterminated escape")?;
                    *pos += 1;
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
                0..=0x1f => return Err("control character in string".into()),
                _ => {
                    let rest = &b[(*pos - 1)..];
                    let valid = match std::str::from_utf8(rest) {
                        Ok(v) => v,
                        Err(e) => std::str::from_utf8(&rest[..e.valid_up_to()])
                            .map_err(|_| "bad utf8")?,
                    };
                    let c = valid.chars().next().ok_or("bad utf8")?;
                    out.push(c);
                    *pos = (*pos - 1) + c.len_utf8();
                }
            }
            if out.len() > MAX_STR_BYTES {
                return Err("reply string too long".into());
            }
        }
        Err("unterminated json string".into())
    };
    let skip_val = |b: &[u8], pos: &mut usize| -> Result<(), String> {
        let mut depth = 0usize;
        skip_ws(b, pos);
        match b.get(*pos) {
            Some(b'"') => {
                let _ = read_str(b, pos)?;
                return Ok(());
            }
            Some(b'{') | Some(b'[') => {
                while *pos < b.len() {
                    match b[*pos] {
                        b'{' | b'[' => {
                            depth += 1;
                            if depth > 16 {
                                return Err("json nesting too deep".into());
                            }
                            *pos += 1;
                        }
                        b'}' | b']' => {
                            depth = depth.saturating_sub(1);
                            *pos += 1;
                            if depth == 0 {
                                return Ok(());
                            }
                        }
                        b'"' => {
                            let _ = read_str(b, pos)?;
                        }
                        _ => *pos += 1,
                    }
                }
                return Err("unterminated container".into());
            }
            _ => {
                while *pos < b.len() && !matches!(b[*pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    *pos += 1;
                }
                return Ok(());
            }
        }
    };

    skip_ws(bytes, &mut i);
    if bytes.get(i) != Some(&b'{') {
        return Err("expected json object".into());
    }
    i += 1;
    let mut kind: Option<String> = None;
    let mut reason: Option<String> = None;
    skip_ws(bytes, &mut i);
    if bytes.get(i) == Some(&b'}') {
        return Ok(None);
    }
    loop {
        let key = read_str(bytes, &mut i)?;
        skip_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b':') {
            return Err("expected :".into());
        }
        i += 1;
        skip_ws(bytes, &mut i);
        match key.as_str() {
            "kind" => kind = Some(read_str(bytes, &mut i)?),
            "reason" => {
                if bytes.get(i) == Some(&b'"') {
                    reason = Some(read_str(bytes, &mut i)?);
                } else {
                    skip_val(bytes, &mut i)?;
                }
            }
            _ => skip_val(bytes, &mut i)?,
        }
        skip_ws(bytes, &mut i);
        match bytes.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => break,
            _ => return Err("expected , or }".into()),
        }
    }
    Ok(kind.map(|k| (k, reason)))
}

/// Send a framed request over an arbitrary stream and validate the bounded reply.
pub fn send_frame_over_stream<S: Read + Write>(stream: &mut S, frame: &[u8]) -> Result<(), String> {
    stream
        .write_all(frame)
        .map_err(|e| format!("write moderamend-power frame: {e}"))?;
    let reply = read_bounded_frame(stream)?;
    check_power_reply(&reply)
}

pub fn send_power_posture_at(sock: &Path, posture: PowerPosture) -> Result<(), String> {
    let mut stream =
        UnixStream::connect(sock).map_err(|e| format!("connect {}: {e}", sock.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    send_frame_over_stream(&mut stream, &encode_set_posture(posture))
}

pub fn send_power_action_at(sock: &Path, action: PowerAction) -> Result<(), String> {
    let mut stream =
        UnixStream::connect(sock).map_err(|e| format!("connect {}: {e}", sock.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    send_frame_over_stream(&mut stream, &encode_request_action(action))
}

pub fn send_power_posture(posture: PowerPosture) -> Result<(), String> {
    send_power_posture_at(&power_socket_path(), posture)
}

pub fn send_power_action(action: PowerAction) -> Result<(), String> {
    send_power_action_at(&power_socket_path(), action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_round_trips_posture_and_action_frames() {
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let req = read_bounded_frame(&mut srv).unwrap();
            assert_eq!(
                std::str::from_utf8(&req).unwrap(),
                r#"{"op":"set_posture","mode":{"mode":"manual","level":2}}"#
            );
            srv.write_all(&frame_bytes(br#"{"kind":"ok"}"#)).unwrap();

            let req2 = read_bounded_frame(&mut srv).unwrap();
            assert_eq!(
                std::str::from_utf8(&req2).unwrap(),
                r#"{"op":"request_action","action":"suspend"}"#
            );
            srv.write_all(&frame_bytes(br#"{"kind":"denied","reason":"inhibited"}"#))
                .unwrap();
        });

        send_frame_over_stream(&mut cli, &encode_set_posture(PowerPosture::LowPower)).unwrap();
        let err = send_frame_over_stream(&mut cli, &encode_request_action(PowerAction::Suspend))
            .unwrap_err();
        assert!(err.contains("inhibited"), "unexpected err: {err}");
        h.join().unwrap();
    }

    #[test]
    fn rejects_oversized_reply_before_buffering() {
        let (mut srv, mut cli) = UnixStream::pair().unwrap();
        srv.write_all(&((MAX_POWER_FRAME_BYTES as u32) + 1).to_le_bytes())
            .unwrap();
        let err = send_frame_over_stream(&mut cli, &encode_set_posture(PowerPosture::Auto))
            .unwrap_err();
        drop(srv);
        assert!(err.contains("outside"), "unexpected err: {err}");
    }

    #[test]
    fn glyph_and_label_cover_ac_charging_discharging_and_unavailable() {
        assert_eq!(
            battery_glyph_and_label(&PowerShown::default()),
            (phosphor::BATTERY_CHARGING, None)
        );
        let ac_desktop = PowerShown {
            available: true,
            on_ac: true,
            battery_percent: None,
            ..PowerShown::default()
        };
        assert_eq!(
            battery_glyph_and_label(&ac_desktop),
            (phosphor::PLUGS_CONNECTED, None)
        );
        let charging = PowerShown {
            available: true,
            on_ac: true,
            battery_percent: Some(64),
            battery_charging: true,
            ..PowerShown::default()
        };
        assert_eq!(
            battery_glyph_and_label(&charging),
            (phosphor::BATTERY_CHARGING, Some("64%".into()))
        );
        let discharging = PowerShown {
            available: true,
            on_ac: false,
            battery_percent: Some(41),
            battery_charging: false,
            ..PowerShown::default()
        };
        assert_eq!(
            battery_glyph_and_label(&discharging),
            (phosphor::BATTERY_HIGH, Some("41%".into()))
        );
    }

    #[test]
    fn power_menu_lists_postures_and_actions() {
        let p = PowerShown {
            available: true,
            on_ac: false,
            battery_percent: Some(74),
            battery_charging: true,
            posture: PowerPosture::LowPower,
            baseline_posture: 2,
            active_inhibitors: 1,
            sleep_inhibited: true,
            ..PowerShown::default()
        };
        let (items, acts) = power_menu_items(&p);
        assert_eq!(items.len(), acts.len());
        assert!(!items[0].enabled);
        assert!(items[0].label.contains("74%"));
        assert!(items.iter().any(|it| it.label == "✓ Low Power"));
        assert!(acts.contains(&Some(PowerMenuAction::Action(PowerAction::Suspend))));
        assert!(acts.contains(&Some(PowerMenuAction::Action(PowerAction::Lock))));
    }
}
