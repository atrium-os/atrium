//! Per-user space config — the persistent preference layer (`forum.md`
//! §2.4). A user who never writes one gets the default flow (4 unnamed
//! spaces, every window opening on the active one).
//!
//! Location: `$FORUM_CONFIG` if set, else `/var/db/atrium/<user>/forum.toml`
//! (the same per-user convention as portcullis `policy.toml`). A missing file
//! is normal (defaults); a malformed file logs a warning and falls back to
//! defaults — config never takes the WM down.
//!
//! ```toml
//! spaces = 6
//! names = ["main", "web", "comms", "media", "build", "scratch"]
//!
//! # Per-app landing rules: app-id → space index (0-based). These apply
//! # once frescod reports real app-ids in WM_ENUMERATE (today owner_app is a
//! # per-connection id, so rules stay inert and a new window opens on the
//! # active space — the default). Forward-compatible: the rule plumbing is
//! # live, only the key isn't populated yet.
//! [assign]
//! "org.atrium.navigator" = 1
//! "org.atrium.term" = 0
//! ```

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Hard ceiling on `forum.toml` size (`16 KiB`) on bounded load/reload.
pub const MAX_CONFIG_BYTES: usize = 16 * 1024;
/// Hard ceiling on space count — a sanity clamp, not a design limit.
const MAX_SPACES: usize = 32;
/// Default space count when unconfigured. Mirrors
/// `forum_wm::daemon::DEFAULT_SPACES`.
const DEFAULT_SPACES: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForumConfig {
    /// Number of spaces (virtual desktops).
    /// `workspaces` is the name it had before desktops became spaces.
    #[serde(default = "default_spaces", alias = "workspaces")]
    pub spaces: usize,
    /// Optional space names, indexed `0..spaces` (cosmetic — used in
    /// logs / the overview). Extra names past `spaces` are ignored.
    #[serde(default)]
    pub names: Vec<String>,
    /// Per-app space assignment: app-id → space index (0-based).
    #[serde(default)]
    pub assign: HashMap<String, usize>,
    /// Automatic fullscreen Game Mode detection (Curia › Game Mode, default on).
    #[serde(default = "default_game_mode_auto")]
    pub game_mode_auto_detect: bool,
    /// Lightweight performance HUD preference (`curia/src/game_mode.rs::sync_forum_config_at`, default off).
    #[serde(default)]
    pub game_mode_hud: bool,
    /// Per-app Game Mode policy override (`auto | always | never`).
    #[serde(default)]
    pub game_mode_apps: HashMap<String, forum_wm::game_mode::AppGameModePolicy>,
    /// App IDs with user-consented signed manifest Game Mode hints.
    #[serde(default)]
    pub game_mode_consented_hints: Vec<String>,
}

fn default_spaces() -> usize {
    DEFAULT_SPACES
}

fn default_game_mode_auto() -> bool {
    true
}

impl Default for ForumConfig {
    fn default() -> Self {
        Self {
            spaces: DEFAULT_SPACES,
            names: Vec::new(),
            assign: HashMap::new(),
            game_mode_auto_detect: true,
            game_mode_hud: false,
            game_mode_apps: HashMap::new(),
            game_mode_consented_hints: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    dev: u64,
    ino: u64,
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

#[derive(Debug)]
pub enum ConfigLoadError {
    NotFound,
    SymlinkOrNonRegular,
    TooLarge(u64),
    InvalidUtf8,
    Parse(String),
    Io(io::Error),
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "not found"),
            Self::SymlinkOrNonRegular => write!(f, "refusing symlink or non-regular file"),
            Self::TooLarge(n) => write!(f, "config size {n} exceeds {MAX_CONFIG_BYTES} bytes"),
            Self::InvalidUtf8 => write!(f, "config is not valid UTF-8"),
            Self::Parse(e) => write!(f, "parse error: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl ForumConfig {
    /// Load the per-user config, or defaults if absent/invalid (never fails).
    #[allow(dead_code)]
    pub fn load() -> Self {
        let path = config_path();
        match Self::load_bounded_at(&path) {
            Ok((cfg, _)) => {
                eprintln!(
                    "forum-wm: loaded config {} — {} space(s), {} app rule(s)",
                    path.display(),
                    cfg.spaces,
                    cfg.assign.len(),
                );
                cfg
            }
            Err(ConfigLoadError::NotFound) => Self::default(),
            Err(e) => {
                eprintln!("forum-wm: config {}: {e} — using defaults", path.display());
                Self::default()
            }
        }
    }

    fn load_bounded_at(path: &Path) -> Result<(Self, FileStamp), ConfigLoadError> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                ConfigLoadError::NotFound
            } else {
                ConfigLoadError::Io(e)
            }
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(ConfigLoadError::SymlinkOrNonRegular);
        }
        if meta.len() > MAX_CONFIG_BYTES as u64 {
            return Err(ConfigLoadError::TooLarge(meta.len()));
        }
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| ConfigLoadError::SymlinkOrNonRegular)?;
        // SAFETY: `c_path` is a valid NUL-terminated path; `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`
        // prevents symlink traversal, non-blocking FIFO stalls, and descriptor leaks across exec.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(match err.raw_os_error() {
                Some(code) if code == libc::ENOENT => ConfigLoadError::NotFound,
                Some(code) if code == libc::ELOOP => ConfigLoadError::SymlinkOrNonRegular,
                _ => ConfigLoadError::Io(err),
            });
        }
        // SAFETY: `fd` is a freshly opened owned file descriptor (`>= 0`).
        let file = unsafe { File::from_raw_fd(fd) };
        let fmeta = file.metadata().map_err(ConfigLoadError::Io)?;
        if !fmeta.file_type().is_file() {
            return Err(ConfigLoadError::SymlinkOrNonRegular);
        }
        if fmeta.len() > MAX_CONFIG_BYTES as u64 {
            return Err(ConfigLoadError::TooLarge(fmeta.len()));
        }
        let mut bytes = Vec::with_capacity((fmeta.len() as usize).min(MAX_CONFIG_BYTES) + 1);
        file.take((MAX_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(ConfigLoadError::Io)?;
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err(ConfigLoadError::TooLarge(bytes.len() as u64));
        }
        let text = String::from_utf8(bytes).map_err(|_| ConfigLoadError::InvalidUtf8)?;
        let cfg = toml::from_str::<ForumConfig>(&text)
            .map_err(|e| ConfigLoadError::Parse(e.to_string()))?
            .sanitized();
        Ok((cfg, FileStamp::from_meta(&fmeta)))
    }

    /// Clamp the space count into `[1, MAX_SPACES]` and drop assignment
    /// rules pointing past the space range.
    fn sanitized(mut self) -> Self {
        self.spaces = self.spaces.clamp(1, MAX_SPACES);
        self.assign.retain(|_, ws| *ws < self.spaces);
        self
    }

    /// The name of space `i`, if configured.
    pub fn name(&self, i: usize) -> Option<&str> {
        self.names.get(i).map(|s| s.as_str())
    }
}

/// Bounded live-reload watcher for `forum.toml`, preserving the last known-good
/// config on symlinks, non-regular files, oversized files, or parse errors.
pub struct ForumConfigWatcher {
    path: PathBuf,
    last_good: ForumConfig,
    last_good_stamp: Option<FileStamp>,
    last_seen_stamp: Option<FileStamp>,
}

impl ForumConfigWatcher {
    pub fn load_default() -> Self {
        Self::load_at(config_path())
    }

    pub fn load_at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match ForumConfig::load_bounded_at(&path) {
            Ok((cfg, stamp)) => {
                eprintln!(
                    "forum-wm: loaded config {} — {} space(s), {} app rule(s), hud={}",
                    path.display(),
                    cfg.spaces,
                    cfg.assign.len(),
                    cfg.game_mode_hud,
                );
                Self {
                    path,
                    last_good: cfg,
                    last_good_stamp: Some(stamp.clone()),
                    last_seen_stamp: Some(stamp),
                }
            }
            Err(ConfigLoadError::NotFound) => Self {
                path,
                last_good: ForumConfig::default(),
                last_good_stamp: None,
                last_seen_stamp: None,
            },
            Err(e) => {
                eprintln!("forum-wm: config {}: {e} — using defaults", path.display());
                Self {
                    path,
                    last_good: ForumConfig::default(),
                    last_good_stamp: None,
                    last_seen_stamp: None,
                }
            }
        }
    }

    pub fn current(&self) -> &ForumConfig {
        &self.last_good
    }

    /// Reload only if file metadata changed since the last check.
    /// Returns `Some(&ForumConfig)` only when the effective config changed.
    pub fn reload_if_changed(&mut self) -> Option<&ForumConfig> {
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if self.last_good_stamp.is_some() {
                    self.last_good_stamp = None;
                    self.last_seen_stamp = None;
                    self.last_good = ForumConfig::default();
                    return Some(&self.last_good);
                }
                self.last_seen_stamp = None;
                return None;
            }
            Err(e) => {
                eprintln!("forum-wm: reload {}: {e} — keeping last known-good config", self.path.display());
                return None;
            }
        };
        let stamp = FileStamp::from_meta(&meta);
        if Some(&stamp) == self.last_seen_stamp.as_ref() {
            return None;
        }
        self.reload_with_stamp(stamp)
    }

    /// Unconditionally inspect and re-parse `forum.toml` (e.g. `forum-ctl` reload).
    /// Returns `Some(&ForumConfig)` when a valid config updated `last_good`.
    pub fn force_reload(&mut self) -> Option<&ForumConfig> {
        self.last_seen_stamp = None;
        self.reload_if_changed()
    }

    fn reload_with_stamp(&mut self, pre_stamp: FileStamp) -> Option<&ForumConfig> {
        self.last_seen_stamp = Some(pre_stamp);
        match ForumConfig::load_bounded_at(&self.path) {
            Ok((cfg, fstamp)) => {
                self.last_seen_stamp = Some(fstamp.clone());
                self.last_good_stamp = Some(fstamp);
                if cfg != self.last_good {
                    self.last_good = cfg;
                    eprintln!(
                        "forum-wm: reloaded config {} (auto_detect={}, hud={}, apps={})",
                        self.path.display(),
                        self.last_good.game_mode_auto_detect,
                        self.last_good.game_mode_hud,
                        self.last_good.game_mode_apps.len(),
                    );
                    Some(&self.last_good)
                } else {
                    None
                }
            }
            Err(e) => {
                eprintln!(
                    "forum-wm: reload {}: {e} — keeping last known-good config",
                    self.path.display()
                );
                None
            }
        }
    }
}

/// `$FORUM_CONFIG` → `/var/db/atrium/<user>/forum.toml`.
fn config_path() -> PathBuf {
    if let Ok(p) = std::env::var("FORUM_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    PathBuf::from(format!("/var/db/atrium/{user}/forum.toml"))
}

// ── Runtime state: learned per-app placements (persisted manual moves) ─────────
//
// Distinct from the hand-authored config: when the human *moves* a window to a
// space, the WM remembers that app's placement here so it survives relaunch
// and reboot. Config `[assign]` seeds the placement; the state file overlays it
// (a move wins over a config default). Delete the state file to forget moves.

/// `$FORUM_STATE` → `/var/db/atrium/<user>/forum-spaces.state`.
fn state_path() -> String {
    if let Ok(p) = std::env::var("FORUM_STATE") {
        return p;
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    format!("/var/db/atrium/{user}/forum-spaces.state")
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    assign: HashMap<String, usize>,
}

/// Load the learned app-id → space placements (empty if no state yet).
pub fn load_state() -> HashMap<String, usize> {
    let path = state_path();
    std::fs::read_to_string(&path)
        // The file's name before desktops became spaces.
        .or_else(|_| std::fs::read_to_string(path.replace("forum-spaces.state", "forum-workspaces.state")))
        .ok()
        .and_then(|t| toml::from_str::<State>(&t).ok())
        .map(|s| s.assign)
        .unwrap_or_default()
}

/// Persist the effective app-id → space map (best-effort; logs on failure).
pub fn save_state(assign: &HashMap<String, usize>) {
    let path = state_path();
    let text = match toml::to_string(&State { assign: assign.clone() }) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("forum-wm: serialize state: {e}");
            return;
        }
    };
    if let Some(dir) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, text) {
        eprintln!("forum-wm: save state {path}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spaces_names_and_assign() {
        let cfg: ForumConfig = toml::from_str(
            r#"
            spaces = 3
            names = ["main", "web", "comms"]
            [assign]
            "org.atrium.navigator" = 1
            "#,
        )
        .unwrap();
        let cfg = cfg.sanitized();
        assert_eq!(cfg.spaces, 3);
        assert_eq!(cfg.name(1), Some("web"));
        assert_eq!(cfg.assign.get("org.atrium.navigator"), Some(&1));
    }

    #[test]
    fn state_serializes_round_trip() {
        let mut m = HashMap::new();
        m.insert("org.atrium.term".to_string(), 2usize);
        let text = toml::to_string(&State { assign: m.clone() }).unwrap();
        let back: State = toml::from_str(&text).unwrap();
        assert_eq!(back.assign, m);
    }

    #[test]
    fn empty_config_is_defaults() {
        let cfg: ForumConfig = toml::from_str("").unwrap();
        let cfg = cfg.sanitized();
        assert_eq!(cfg.spaces, DEFAULT_SPACES);
        assert!(cfg.names.is_empty() && cfg.assign.is_empty());
    }

    #[test]
    fn out_of_range_count_and_rules_are_clamped() {
        let cfg = ForumConfig { spaces: 999, names: vec![], assign: HashMap::new(), ..Default::default() }.sanitized();
        assert_eq!(cfg.spaces, MAX_SPACES);
        // a rule pointing past the (clamped) range is dropped.
        let cfg = ForumConfig {
            spaces: 2,
            names: vec![],
            assign: HashMap::from([("a".into(), 5usize), ("b".into(), 1usize)]),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(cfg.assign.get("a"), None, "rule past range dropped");
        assert_eq!(cfg.assign.get("b"), Some(&1));
    }

    #[test]
    fn parses_game_mode_hud_default_false_and_curia_schema() {
        let def: ForumConfig = toml::from_str("").unwrap();
        assert!(!def.game_mode_hud);
        let cfg: ForumConfig = toml::from_str(
            r#"
            game_mode_auto_detect = false
            game_mode_hud = true
            game_mode_consented_hints = ["org.atrium.game"]
            [game_mode_apps]
            "org.atrium.game" = "always"
            "#,
        )
        .unwrap();
        assert!(!cfg.game_mode_auto_detect);
        assert!(cfg.game_mode_hud);
        assert_eq!(
            cfg.game_mode_apps.get("org.atrium.game"),
            Some(&forum_wm::game_mode::AppGameModePolicy::Always)
        );
    }

    #[test]
    fn live_reload_rejects_symlinks_oversize_and_invalid_toml_preserving_last_good() {
        let dir = std::env::temp_dir().join(format!("forum-wm-cfg-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("forum.toml");
        std::fs::write(
            &cfg_path,
            "game_mode_auto_detect = true\ngame_mode_hud = true\n",
        )
        .unwrap();

        let mut watcher = ForumConfigWatcher::load_at(&cfg_path);
        assert!(watcher.current().game_mode_auto_detect);
        assert!(watcher.current().game_mode_hud);
        assert!(watcher.reload_if_changed().is_none());

        // Valid live update modifies effective config.
        std::fs::write(
            &cfg_path,
            "game_mode_auto_detect = false\ngame_mode_hud = false\n[game_mode_apps]\n\"org.atrium.game\" = \"never\"\n",
        )
        .unwrap();
        let updated = watcher.force_reload().expect("valid edit reloads");
        assert!(!updated.game_mode_auto_detect);
        assert!(!updated.game_mode_hud);
        assert_eq!(
            updated.game_mode_apps.get("org.atrium.game"),
            Some(&forum_wm::game_mode::AppGameModePolicy::Never)
        );

        // Invalid TOML must preserve last known-good config.
        std::fs::write(&cfg_path, "unknown_key = true\n[broken").unwrap();
        assert!(watcher.force_reload().is_none());
        assert!(!watcher.current().game_mode_auto_detect);
        assert_eq!(
            watcher.current().game_mode_apps.get("org.atrium.game"),
            Some(&forum_wm::game_mode::AppGameModePolicy::Never)
        );

        // Oversized (> 16 KiB) file must preserve last known-good config.
        let huge = format!("# {}\n", "x".repeat(MAX_CONFIG_BYTES + 64));
        std::fs::write(&cfg_path, huge).unwrap();
        assert!(watcher.force_reload().is_none());
        assert_eq!(
            watcher.current().game_mode_apps.get("org.atrium.game"),
            Some(&forum_wm::game_mode::AppGameModePolicy::Never)
        );

        // Symlink replacement must be rejected (`O_NOFOLLOW`) and preserve last known-good config.
        let target = dir.join("real.toml");
        std::fs::write(&target, "game_mode_hud = true\n").unwrap();
        std::fs::remove_file(&cfg_path).unwrap();
        std::os::unix::fs::symlink(&target, &cfg_path).unwrap();
        assert!(watcher.force_reload().is_none());
        assert!(!watcher.current().game_mode_hud);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_reload_rejects_fifo_without_blocking_preserving_last_good() {
        let dir = std::env::temp_dir().join(format!("forum-wm-cfg-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("forum.toml");
        std::fs::write(
            &cfg_path,
            "game_mode_auto_detect = true\ngame_mode_hud = false\n[game_mode_apps]\n\"org.atrium.keep\" = \"always\"\n",
        )
        .unwrap();

        let mut watcher = ForumConfigWatcher::load_at(&cfg_path);
        assert!(watcher.current().game_mode_auto_detect);
        assert!(!watcher.current().game_mode_hud);

        std::fs::remove_file(&cfg_path).unwrap();
        let c_fifo = std::ffi::CString::new(cfg_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside this test's temp directory.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let t0 = std::time::Instant::now();
        assert!(watcher.force_reload().is_none());
        assert!(watcher.reload_if_changed().is_none());
        assert!(t0.elapsed() < std::time::Duration::from_millis(200));
        assert!(watcher.current().game_mode_auto_detect);
        assert_eq!(
            watcher.current().game_mode_apps.get("org.atrium.keep"),
            Some(&forum_wm::game_mode::AppGameModePolicy::Always)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
