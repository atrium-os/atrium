//! Bounded per-user Curia `game-mode.toml` reader (`docs/spec/game-mode.md` §10).
//!
//! Reads `$MODERAMEN_USER_CONFIG` (if non-empty) or
//! `<MODERAMEN_USER_CONFIG_BASE | /var/db/atrium>/<owner>/game-mode.toml`,
//! matching `curia/src/game_mode.rs::render_state_toml`.
//!
//! Security invariants:
//! - `owner` is strictly validated (`[A-Za-z0-9._-]`, no `/`, no `..`, non-empty).
//! - Rejects symlinks, FIFOs, directories, and non-regular files via
//!   `symlink_metadata` + `O_NOFOLLOW` + `fstat` re-check on the open fd.
//! - Bounds input size (`MAX_CONFIG_BYTES = 16384`) and entry counts
//!   (`MAX_ENTRIES = 256`) before parsing.
//! - Fails safe to baseline defaults (`background_io_shaping = true`,
//!   `background_net_shaping = true`, Calls & Alarms Tier 2 allowlist) on
//!   missing, unreadable, or invalid files.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::proto::{valid_owner, MAX_CONFIG_ENTRIES};

/// Explicit path override for testing or single-user deployments.
pub const ENV_USER_CONFIG: &str = "MODERAMEN_USER_CONFIG";

/// Base directory override (default `/var/db/atrium`) holding `<owner>/game-mode.toml`.
pub const ENV_USER_CONFIG_BASE: &str = "MODERAMEN_USER_CONFIG_BASE";

/// Default base directory for per-user Curia state.
pub const DEFAULT_USER_CONFIG_BASE: &str = "/var/db/atrium";

/// Maximum accepted `game-mode.toml` size in bytes (16 KiB).
pub const MAX_CONFIG_BYTES: usize = 16 * 1024;

/// Maximum `[[notifications]]` and `[[apps]]` entries parsed per file.
pub const MAX_ENTRIES: usize = MAX_CONFIG_ENTRIES;

/// Per-app Game Mode policy stored in `game-mode.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppPolicy {
    #[default]
    Auto,
    Always,
    Never,
}

impl AppPolicy {
    fn from_token(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// Notification breakthrough rule from `[[notifications]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationRule {
    pub app_id: String,
    pub label: String,
    pub system_default: bool,
    pub allowed: bool,
    pub chime_only: bool,
}

/// Per-app policy & Tier U1 companion opt-in from `[[apps]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRule {
    pub app_id: String,
    pub display_name: String,
    pub policy: AppPolicy,
    pub declared_game_hint: bool,
    pub hint_consented: bool,
    pub keep_responsive: bool,
}

/// Parsed per-user Game Mode preferences from Curia's `game-mode.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserGameModeConfig {
    pub auto_activate: bool,
    pub background_io_shaping: bool,
    pub background_net_shaping: bool,
    pub performance_hud: bool,
    pub notifications: Vec<NotificationRule>,
    pub apps: Vec<AppRule>,
}

impl Default for UserGameModeConfig {
    fn default() -> Self {
        Self {
            auto_activate: true,
            background_io_shaping: true,
            background_net_shaping: true,
            performance_hud: false,
            notifications: default_notifications(),
            apps: Vec::new(),
        }
    }
}

impl UserGameModeConfig {
    /// Allowed Tier 2 notification exceptions (`allowed == true`).
    pub fn allowed_notifications(&self) -> Vec<(String, bool)> {
        self.notifications
            .iter()
            .filter(|r| r.allowed && valid_id_token(&r.app_id))
            .take(MAX_ENTRIES)
            .map(|r| (r.app_id.clone(), r.chime_only))
            .collect()
    }

    /// App IDs opted into Tier U1 `keep_responsive = true` by the user.
    pub fn keep_responsive_app_ids(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for app in self.apps.iter().take(MAX_ENTRIES) {
            if app.keep_responsive
                && valid_id_token(&app.app_id)
                && seen.insert(app.app_id.clone())
            {
                out.push(app.app_id.clone());
            }
        }
        out
    }
}

fn default_notifications() -> Vec<NotificationRule> {
    vec![
        NotificationRule {
            app_id: "org.atrium.calls".into(),
            label: "Calls".into(),
            system_default: true,
            allowed: true,
            chime_only: false,
        },
        NotificationRule {
            app_id: "org.atrium.alarms".into(),
            label: "Alarms".into(),
            system_default: true,
            allowed: true,
            chime_only: false,
        },
    ]
}

/// Validate an app identifier token (`[A-Za-z0-9._-]`, non-empty, `<= 128`, no `..`).
pub fn valid_id_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn valid_label(s: &str) -> bool {
    s.len() <= 64
        && !s.bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\')
}

/// Validate that `owner` is a safe single path segment (no `/`, no `..`).
pub fn valid_owner_segment(owner: &str) -> bool {
    valid_owner(owner) && !owner.contains('/') && !owner.contains('\\')
}

/// Resolve the `game-mode.toml` path for `owner`, rejecting invalid `owner` tokens.
pub fn config_path_for_owner(owner: &str) -> Option<PathBuf> {
    if !valid_owner_segment(owner) {
        return None;
    }
    if let Some(p) = std::env::var_os(ENV_USER_CONFIG).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os(ENV_USER_CONFIG_BASE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_USER_CONFIG_BASE));
    Some(base.join(owner).join("game-mode.toml"))
}

/// Load and validate `owner`'s `game-mode.toml`, failing safe to defaults on
/// missing, symlinked, oversized, or malformed files.
pub fn load_for_owner(owner: &str) -> UserGameModeConfig {
    let Some(path) = config_path_for_owner(owner) else {
        return UserGameModeConfig::default();
    };
    load_from_path_fail_safe(&path)
}

/// Load from `path`, failing safe to `UserGameModeConfig::default()` on `NotFound`
/// or validation errors (logging non-`NotFound` errors once per load).
pub fn load_from_path_fail_safe(path: &Path) -> UserGameModeConfig {
    match load_from_path(path) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => UserGameModeConfig::default(),
        Err(e) => {
            eprintln!(
                "moderamend: ignoring invalid user config {}: {e}; using defaults",
                path.display()
            );
            UserGameModeConfig::default()
        }
    }
}

/// Strict bounded load from `path`: returns `Ok(None)` only when `NotFound`,
/// `Err(...)` for symlinks, FIFOs, non-regular files, oversized files, or
/// malformed TOML.
pub fn load_from_path(path: &Path) -> Result<Option<UserGameModeConfig>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !meta.file_type().is_file() {
        return Err("not a regular file".into());
    }
    let max_u64 = u64::try_from(MAX_CONFIG_BYTES).unwrap_or(16 * 1024);
    if meta.len() > max_u64 {
        return Err(format!("exceeds {MAX_CONFIG_BYTES} bytes"));
    }

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };

    let fmeta = file.metadata().map_err(|e| e.to_string())?;
    if !fmeta.file_type().is_file() {
        return Err("opened target is not a regular file".into());
    }
    if fmeta.len() > max_u64 {
        return Err(format!("opened file exceeds {MAX_CONFIG_BYTES} bytes"));
    }

    let mut bytes = Vec::new();
    file.take(max_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(format!("read exceeded {MAX_CONFIG_BYTES} bytes"));
    }

    let text = String::from_utf8(bytes).map_err(|_| "not valid UTF-8".to_string())?;
    parse_state_toml(&text).map(Some)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return line.get(..idx).unwrap_or(line),
            _ => {}
        }
    }
    line
}

fn parse_quoted(v: &str) -> Option<String> {
    let t = v.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t.get(1..t.len() - 1).map(str::to_string)
    } else {
        None
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Strictly parse bounded `game-mode.toml` matching `curia/src/game_mode.rs`.
pub fn parse_state_toml(text: &str) -> Result<UserGameModeConfig, String> {
    if text.len() > MAX_CONFIG_BYTES {
        return Err("game-mode.toml exceeds size limit".into());
    }
    let mut cfg = UserGameModeConfig {
        notifications: Vec::new(),
        ..UserGameModeConfig::default()
    };

    #[derive(Clone, Copy)]
    enum Section {
        None,
        GameMode,
        Notification,
        App,
    }
    let mut sec = Section::None;
    let mut cur_notif: Option<NotificationRule> = None;
    let mut cur_app: Option<AppRule> = None;

    let flush_notif = |cur: &mut Option<NotificationRule>,
                       list: &mut Vec<NotificationRule>|
     -> Result<(), String> {
        if let Some(n) = cur.take() {
            if !valid_id_token(&n.app_id) || !valid_label(&n.label) {
                return Err(format!("invalid notification rule {:?}", n.app_id));
            }
            if list.len() < MAX_ENTRIES && !list.iter().any(|x| x.app_id == n.app_id) {
                list.push(n);
            }
        }
        Ok(())
    };
    let flush_app =
        |cur: &mut Option<AppRule>, list: &mut Vec<AppRule>| -> Result<(), String> {
            if let Some(a) = cur.take() {
                if !valid_id_token(&a.app_id) || !valid_label(&a.display_name) {
                    return Err(format!("invalid app rule {:?}", a.app_id));
                }
                if list.len() < MAX_ENTRIES && !list.iter().any(|x| x.app_id == a.app_id) {
                    list.push(a);
                }
            }
            Ok(())
        };

    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "[game_mode]" => {
                flush_notif(&mut cur_notif, &mut cfg.notifications)?;
                flush_app(&mut cur_app, &mut cfg.apps)?;
                sec = Section::GameMode;
                continue;
            }
            "[[notifications]]" => {
                flush_notif(&mut cur_notif, &mut cfg.notifications)?;
                flush_app(&mut cur_app, &mut cfg.apps)?;
                cur_notif = Some(NotificationRule {
                    app_id: String::new(),
                    label: String::new(),
                    system_default: false,
                    allowed: false,
                    chime_only: false,
                });
                sec = Section::Notification;
                continue;
            }
            "[[apps]]" => {
                flush_notif(&mut cur_notif, &mut cfg.notifications)?;
                flush_app(&mut cur_app, &mut cfg.apps)?;
                cur_app = Some(AppRule {
                    app_id: String::new(),
                    display_name: String::new(),
                    policy: AppPolicy::Auto,
                    declared_game_hint: false,
                    hint_consented: false,
                    keep_responsive: false,
                });
                sec = Section::App;
                continue;
            }
            _ if line.starts_with('[') => {
                return Err(format!("unknown section {line}"));
            }
            _ => {}
        }

        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("malformed line {line:?}"))?;
        let key = k.trim();
        match sec {
            Section::GameMode => match key {
                "auto_activate" => {
                    cfg.auto_activate = parse_bool(v).ok_or("invalid auto_activate")?;
                }
                "background_io_shaping" => {
                    cfg.background_io_shaping =
                        parse_bool(v).ok_or("invalid background_io_shaping")?;
                }
                "background_net_shaping" => {
                    cfg.background_net_shaping =
                        parse_bool(v).ok_or("invalid background_net_shaping")?;
                }
                "performance_hud" => {
                    cfg.performance_hud = parse_bool(v).ok_or("invalid performance_hud")?;
                }
                other => return Err(format!("unknown [game_mode] key {other}")),
            },
            Section::Notification => {
                let Some(n) = cur_notif.as_mut() else {
                    return Err("notification key without active section".into());
                };
                match key {
                    "app_id" => n.app_id = parse_quoted(v).ok_or("invalid app_id")?,
                    "label" => n.label = parse_quoted(v).ok_or("invalid label")?,
                    "system_default" => {
                        n.system_default = parse_bool(v).ok_or("invalid system_default")?;
                    }
                    "allowed" => n.allowed = parse_bool(v).ok_or("invalid allowed")?,
                    "chime_only" => n.chime_only = parse_bool(v).ok_or("invalid chime_only")?,
                    other => return Err(format!("unknown [[notifications]] key {other}")),
                }
            }
            Section::App => {
                let Some(a) = cur_app.as_mut() else {
                    return Err("app key without active section".into());
                };
                match key {
                    "app_id" => a.app_id = parse_quoted(v).ok_or("invalid app_id")?,
                    "display_name" => {
                        a.display_name = parse_quoted(v).ok_or("invalid display_name")?;
                    }
                    "policy" => {
                        let tok = parse_quoted(v).ok_or("invalid policy")?;
                        a.policy =
                            AppPolicy::from_token(&tok).ok_or("unknown policy token")?;
                    }
                    "declared_game_hint" => {
                        a.declared_game_hint =
                            parse_bool(v).ok_or("invalid declared_game_hint")?;
                    }
                    "hint_consented" => {
                        a.hint_consented = parse_bool(v).ok_or("invalid hint_consented")?;
                    }
                    "keep_responsive" => {
                        a.keep_responsive = parse_bool(v).ok_or("invalid keep_responsive")?;
                    }
                    other => return Err(format!("unknown [[apps]] key {other}")),
                }
            }
            Section::None => return Err("key outside section".into()),
        }
    }

    flush_notif(&mut cur_notif, &mut cfg.notifications)?;
    flush_app(&mut cur_app, &mut cfg.apps)?;

    for def in default_notifications().into_iter().rev() {
        if !cfg.notifications.iter().any(|r| r.app_id == def.app_id)
            && cfg.notifications.len() < MAX_ENTRIES
        {
            cfg.notifications.insert(0, def);
        }
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct CfgTmpDir(PathBuf);

    impl CfgTmpDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = PathBuf::from(format!("/tmp/mod-cfg-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for CfgTmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fifo_user_config_fails_safe_to_defaults_without_blocking() {
        let dir = CfgTmpDir::new("fifo");
        let fifo = dir.path().join("game-mode.toml");
        let c_path = CString::new(fifo.to_str().expect("utf8 fifo path")).expect("cstr");
        // SAFETY: `c_path` is a valid NUL-terminated path inside our owned temp dir.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        let t0 = Instant::now();
        let strict = load_from_path(&fifo);
        assert!(strict.is_err(), "strict load must reject FIFO: {strict:?}");
        let safe = load_from_path_fail_safe(&fifo);
        assert_eq!(safe, UserGameModeConfig::default());
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "FIFO user config took {:?}",
            t0.elapsed()
        );
    }
}
