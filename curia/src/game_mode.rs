//! Curia › Game Mode settings model & bounded per-user persistence
//! (`docs/spec/game-mode.md` §§2.2, 9.3, 10).
//!
//! Manages:
//! - Automatic fullscreen Game Mode detection (default on)
//! - Notification breakthrough allowlist (Calls & Alarms default; per-app
//!   opt-in; visual vs chime-only toggle)
//! - Background storage I/O and network shaping toggles (default on)
//! - Lightweight performance / stutter-attribution HUD toggle (default off)
//! - Per-app `Auto | Always | Never` policy, `[app] category = "game"`
//!   explicit consent confirmation, and Tier U1 `Keep responsive` companion opt-in
//!
//! Persists strictly validated tokens via atomic temp-file + rename to
//! `$CURIA_GAME_MODE_STATE` and mirrors `forum-wm` keys to `$FORUM_CONFIG`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use pergola::Mutable;

pub const MAX_CONFIG_BYTES: usize = 16 * 1024;
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_STATUS_FRAME_BYTES: usize = 16 * 1024;
pub const MAX_ENTRIES: usize = 256;
pub const DEFAULT_STATUS_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
pub const DEFAULT_APPS_DIR: &str = "/usr/local/share/atrium/apps";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AppGameModePolicy {
    #[default]
    Auto,
    Always,
    Never,
}

impl AppGameModePolicy {
    pub const ALL: [AppGameModePolicy; 3] = [
        AppGameModePolicy::Auto,
        AppGameModePolicy::Always,
        AppGameModePolicy::Never,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::Always => 1,
            Self::Never => 2,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Always,
            2 => Self::Never,
            _ => Self::Auto,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Always => "Always",
            Self::Never => "Never",
        }
    }

    pub const fn as_token(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    pub fn from_token(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// System-wide target smoothness preference persisted to `gpu-policy.toml`
/// (`docs/design/native-graphics-compute-stack.md` §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TargetSmoothness {
    #[default]
    MatchDisplay,
    Fps60,
    Fps120,
    Battery,
}

impl TargetSmoothness {
    pub const ALL: [TargetSmoothness; 4] = [
        TargetSmoothness::MatchDisplay,
        TargetSmoothness::Fps60,
        TargetSmoothness::Fps120,
        TargetSmoothness::Battery,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::MatchDisplay => 0,
            Self::Fps60 => 1,
            Self::Fps120 => 2,
            Self::Battery => 3,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Fps60,
            2 => Self::Fps120,
            3 => Self::Battery,
            _ => Self::MatchDisplay,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::MatchDisplay => "Match Display",
            Self::Fps60 => "60 FPS",
            Self::Fps120 => "120 FPS",
            Self::Battery => "Battery",
        }
    }

    pub const fn as_token(self) -> &'static str {
        match self {
            Self::MatchDisplay => "match_display",
            Self::Fps60 => "60",
            Self::Fps120 => "120",
            Self::Battery => "battery",
        }
    }

    pub fn from_token(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "match_display" | "match" | "vrr" => Some(Self::MatchDisplay),
            "60" => Some(Self::Fps60),
            "120" => Some(Self::Fps120),
            "battery" => Some(Self::Battery),
            _ => None,
        }
    }
}

/// System-wide quality bias preference persisted to `gpu-policy.toml`
/// (`docs/design/native-graphics-compute-stack.md` §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum QualityBias {
    Fidelity,
    #[default]
    Balanced,
    Responsive,
    Fixed,
}

impl QualityBias {
    pub const ALL: [QualityBias; 4] = [
        QualityBias::Fidelity,
        QualityBias::Balanced,
        QualityBias::Responsive,
        QualityBias::Fixed,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::Fidelity => 0,
            Self::Balanced => 1,
            Self::Responsive => 2,
            Self::Fixed => 3,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Fidelity,
            2 => Self::Responsive,
            3 => Self::Fixed,
            _ => Self::Balanced,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fidelity => "Fidelity",
            Self::Balanced => "Balanced",
            Self::Responsive => "Responsive",
            Self::Fixed => "Fixed",
        }
    }

    pub const fn as_token(self) -> &'static str {
        match self {
            Self::Fidelity => "fidelity",
            Self::Balanced => "balanced",
            Self::Responsive => "responsive",
            Self::Fixed => "fixed",
        }
    }

    pub fn from_token(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fidelity" => Some(Self::Fidelity),
            "balanced" => Some(Self::Balanced),
            "responsive" => Some(Self::Responsive),
            "fixed" => Some(Self::Fixed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationRule {
    pub app_id: String,
    pub label: String,
    pub is_system_default: bool,
    pub allowed: bool,
    pub chime_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppGameModeEntry {
    pub app_id: String,
    pub display_name: String,
    pub policy: AppGameModePolicy,
    pub declared_game_hint: bool,
    pub hint_consented: bool,
    pub keep_responsive: bool,
}

impl AppGameModeEntry {
    pub fn default_for(app_id: &str, display_name: &str, declared_game_hint: bool) -> Self {
        Self {
            app_id: app_id.to_string(),
            display_name: display_name.to_string(),
            policy: AppGameModePolicy::Auto,
            declared_game_hint,
            hint_consented: false,
            keep_responsive: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveStatus {
    pub active: bool,
    pub owner: Option<String>,
    pub game_jail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    Refresh,
    Save,
}

#[derive(Clone, Debug)]
pub enum Got {
    Status(LiveStatus),
    Hints(BTreeSet<String>),
    Saved(Result<(), String>),
}

#[derive(Clone, Debug)]
pub struct GameModePage {
    pub auto_activate: bool,
    pub background_io_shaping: bool,
    pub background_net_shaping: bool,
    pub performance_hud: bool,
    pub target_smoothness: TargetSmoothness,
    pub quality_bias: QualityBias,
    pub notification_rules: Vec<NotificationRule>,
    pub apps: BTreeMap<String, AppGameModeEntry>,
    pub declared_hints: BTreeSet<String>,
    /// App ID awaiting explicit user consent confirmation for `[app] category = "game"`.
    pub confirm_hint: Option<String>,
    /// Deferred `Always` policy awaiting hint consent confirmation for `(app_id, policy)`.
    pub pending_policy: Option<(String, AppGameModePolicy)>,
    pub live: LiveStatus,
    pub dirty: bool,
    pub busy: bool,
    pub note: Option<(bool, String)>,
    pub wants: Vec<Want>,
}

impl Default for GameModePage {
    fn default() -> Self {
        Self::new()
    }
}

impl GameModePage {
    pub fn new() -> Self {
        Self {
            auto_activate: true,
            background_io_shaping: true,
            background_net_shaping: true,
            performance_hud: false,
            target_smoothness: TargetSmoothness::MatchDisplay,
            quality_bias: QualityBias::Balanced,
            notification_rules: default_notification_rules(),
            apps: BTreeMap::new(),
            declared_hints: BTreeSet::new(),
            confirm_hint: None,
            pending_policy: None,
            live: LiveStatus::default(),
            dirty: false,
            busy: false,
            note: None,
            wants: vec![Want::Refresh],
        }
    }

    pub fn take_wants(&mut self) -> Vec<Want> {
        std::mem::take(&mut self.wants)
    }

    pub fn refresh(&mut self) {
        if !self.wants.contains(&Want::Refresh) {
            self.wants.push(Want::Refresh);
        }
    }

    pub fn apply(&mut self, got: Got) {
        match got {
            Got::Status(s) => self.live = s,
            Got::Hints(hints) => {
                self.declared_hints = hints.clone();
                for (id, entry) in &mut self.apps {
                    if hints.contains(id) {
                        entry.declared_game_hint = true;
                    }
                }
            }
            Got::Saved(Ok(())) => {
                self.busy = false;
                self.dirty = false;
                self.note = Some((false, "Saved Game Mode settings".into()));
            }
            Got::Saved(Err(e)) => {
                self.busy = false;
                self.note = Some((true, e));
            }
        }
    }

    pub fn sync_apps(&mut self, entries: &[(String, String)]) {
        for (id, name) in entries {
            if !valid_id_token(id) || self.apps.len() >= MAX_ENTRIES {
                continue;
            }
            let declared = self.declared_hints.contains(id);
            self.apps
                .entry(id.clone())
                .and_modify(|e| {
                    if !name.trim().is_empty() && valid_label(name) {
                        e.display_name = name.clone();
                    }
                    if declared {
                        e.declared_game_hint = true;
                    }
                })
                .or_insert_with(|| AppGameModeEntry::default_for(id, name, declared));

            if !self.notification_rules.iter().any(|r| r.app_id == *id)
                && self.notification_rules.len() < MAX_ENTRIES
            {
                let label = if valid_label(name) {
                    name.clone()
                } else {
                    id.clone()
                };
                self.notification_rules.push(NotificationRule {
                    app_id: id.clone(),
                    label,
                    is_system_default: false,
                    allowed: false,
                    chime_only: false,
                });
            }
        }
    }

    pub fn toggle_auto_activate(&mut self) {
        self.auto_activate = !self.auto_activate;
        self.mark_changed();
    }

    pub fn toggle_io_shaping(&mut self) {
        self.background_io_shaping = !self.background_io_shaping;
        self.mark_changed();
    }

    pub fn toggle_net_shaping(&mut self) {
        self.background_net_shaping = !self.background_net_shaping;
        self.mark_changed();
    }

    pub fn toggle_performance_hud(&mut self) {
        self.performance_hud = !self.performance_hud;
        self.mark_changed();
    }

    pub fn set_target_smoothness(&mut self, value: TargetSmoothness) {
        if self.target_smoothness != value {
            self.target_smoothness = value;
            self.mark_changed();
        }
    }

    pub fn set_quality_bias(&mut self, value: QualityBias) {
        if self.quality_bias != value {
            self.quality_bias = value;
            self.mark_changed();
        }
    }

    pub fn toggle_notification_allow(&mut self, app_id: &str) {
        if let Some(r) = self.notification_rules.iter_mut().find(|r| r.app_id == app_id) {
            r.allowed = !r.allowed;
            self.mark_changed();
        }
    }

    pub fn toggle_notification_chime_only(&mut self, app_id: &str) {
        if let Some(r) = self.notification_rules.iter_mut().find(|r| r.app_id == app_id) {
            r.chime_only = !r.chime_only;
            self.mark_changed();
        }
    }

    pub fn app_entry(&self, app_id: &str, display_name: &str) -> AppGameModeEntry {
        if let Some(e) = self.apps.get(app_id) {
            let mut copy = e.clone();
            if self.declared_hints.contains(app_id) {
                copy.declared_game_hint = true;
            }
            copy
        } else {
            AppGameModeEntry::default_for(
                app_id,
                display_name,
                self.declared_hints.contains(app_id),
            )
        }
    }

    pub fn set_app_policy(&mut self, app_id: &str, display_name: &str, policy: AppGameModePolicy) {
        if !valid_id_token(app_id) {
            return;
        }
        let declared = self.declared_hints.contains(app_id);
        let entry = self
            .apps
            .entry(app_id.to_string())
            .or_insert_with(|| AppGameModeEntry::default_for(app_id, display_name, declared));
        if policy == AppGameModePolicy::Always && entry.declared_game_hint && !entry.hint_consented
        {
            // Explicit confirmation required before elevated Always/hint promotion
            // on a manifest declaring `[app] category = "game"`.
            self.confirm_hint = Some(app_id.to_string());
            self.pending_policy = Some((app_id.to_string(), policy));
            return;
        }
        if self.confirm_hint.as_deref() == Some(app_id) {
            self.confirm_hint = None;
            self.pending_policy = None;
        }
        entry.policy = policy;
        self.mark_changed();
    }

    pub fn request_hint_consent(&mut self, app_id: &str) {
        self.pending_policy = None;
        self.confirm_hint = Some(app_id.to_string());
    }

    pub fn cancel_hint_consent(&mut self) {
        self.confirm_hint = None;
        self.pending_policy = None;
    }

    pub fn confirm_hint_consent(&mut self, app_id: &str, display_name: &str) {
        if !valid_id_token(app_id) {
            return;
        }
        self.declared_hints.insert(app_id.to_string());
        let entry = self
            .apps
            .entry(app_id.to_string())
            .or_insert_with(|| AppGameModeEntry::default_for(app_id, display_name, true));
        entry.declared_game_hint = true;
        entry.hint_consented = true;
        if let Some((pending_id, pol)) = self.pending_policy.take() {
            if pending_id == app_id {
                entry.policy = pol;
            }
        }
        self.confirm_hint = None;
        self.mark_changed();
    }

    pub fn revoke_hint_consent(&mut self, app_id: &str) {
        if let Some(entry) = self.apps.get_mut(app_id) {
            entry.hint_consented = false;
            self.confirm_hint = None;
            self.mark_changed();
        }
    }

    pub fn toggle_keep_responsive(&mut self, app_id: &str, display_name: &str) {
        if !valid_id_token(app_id) {
            return;
        }
        let declared = self.declared_hints.contains(app_id);
        let entry = self
            .apps
            .entry(app_id.to_string())
            .or_insert_with(|| AppGameModeEntry::default_for(app_id, display_name, declared));
        entry.keep_responsive = !entry.keep_responsive;
        self.mark_changed();
    }

    pub fn save_now(&mut self) {
        if !self.busy {
            self.busy = true;
            self.note = None;
            if !self.wants.contains(&Want::Save) {
                self.wants.push(Want::Save);
            }
        }
    }

    pub fn summary(&self) -> String {
        let mode = if self.live.active {
            match &self.live.game_jail {
                Some(j) => format!("Active ({j})"),
                None => "Active".into(),
            }
        } else if self.auto_activate {
            "Ready (auto-activate on)".into()
        } else {
            "Manual only (auto-activate off)".into()
        };
        let allow_n = self.notification_rules.iter().filter(|r| r.allowed).count();
        let comp_n = self.apps.values().filter(|a| a.keep_responsive).count();
        format!("{mode} · {allow_n} alert rule(s) · {comp_n} companion(s)")
    }

    fn mark_changed(&mut self) {
        self.dirty = true;
        self.note = None;
        if !self.wants.contains(&Want::Save) {
            self.wants.push(Want::Save);
        }
    }
}

pub fn with_game_mode(page: &Mutable<GameModePage>, f: impl FnOnce(&mut GameModePage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

pub fn default_notification_rules() -> Vec<NotificationRule> {
    vec![
        NotificationRule {
            app_id: "org.atrium.calls".into(),
            label: "Calls".into(),
            is_system_default: true,
            allowed: true,
            chime_only: false,
        },
        NotificationRule {
            app_id: "org.atrium.alarms".into(),
            label: "Alarms".into(),
            is_system_default: true,
            allowed: true,
            chime_only: false,
        },
    ]
}

pub fn valid_id_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub fn valid_label(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 64
        && !s.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\')
}

pub fn state_path() -> PathBuf {
    if let Ok(p) = std::env::var("CURIA_GAME_MODE_STATE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let user = current_user();
    PathBuf::from(format!("/var/db/atrium/{user}/game-mode.toml"))
}

pub fn forum_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("FORUM_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let user = current_user();
    PathBuf::from(format!("/var/db/atrium/{user}/forum.toml"))
}

pub fn gpu_policy_path() -> PathBuf {
    if let Ok(p) = std::env::var("CURIA_GPU_POLICY_PATH") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let user = current_user();
    PathBuf::from(format!("/var/db/atrium/{user}/gpu-policy.toml"))
}

pub fn status_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("MODERAMEN_STATUS_SOCK") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(DEFAULT_STATUS_SOCK)
}

pub fn apps_dir_path() -> PathBuf {
    if let Ok(p) = std::env::var("ATRIUM_APPS_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(DEFAULT_APPS_DIR)
}

fn current_user() -> String {
    for k in ["CURIA_USER", "USER", "LOGNAME"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() && valid_id_token(v.trim()) {
                return v.trim().to_string();
            }
        }
    }
    "root".to_string()
}

fn read_bounded_regular(path: &Path, limit: usize) -> Result<String, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > limit as u64 {
        return Err(format!("{} exceeds {limit} bytes", path.display()));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(limit) + 1);
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit {
        return Err(format!("{} exceeds {limit} bytes", path.display()));
    }
    String::from_utf8(bytes).map_err(|_| format!("{} is not valid UTF-8", path.display()))
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static SAVE_LOCK: Mutex<()> = Mutex::new(());

fn atomic_write_config(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!("refusing symlink or non-regular {}", path.display()));
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)
        .map_err(|e| format!("open {}: {e}", tmp.display()))?;
    // game-mode.toml / forum.toml hold non-secret user preferences and must be readable by
    // unprivileged _moderamen (uid 65059) and the session's forum-wm UID across ro_nullfs.
    let write_res = (|| -> std::io::Result<()> {
        f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", tmp.display()));
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename {}: {e}", path.display()));
    }
    Ok(())
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_quoted(v: &str) -> Option<String> {
    let t = v.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        Some(t[1..t.len() - 1].to_string())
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

/// Scan installed app manifests under `apps_dir` for `[app] category = "game"`
/// or `[performance] profile = "interactive-realtime"`.
pub fn scan_declared_game_hints_in(apps_dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(rd) = fs::read_dir(apps_dir) else {
        return out;
    };
    for ent in rd.flatten().take(MAX_ENTRIES) {
        let name = ent.file_name();
        let Some(app_id) = name.to_str() else { continue };
        if !valid_id_token(app_id) {
            continue;
        }
        let manifest_path = ent.path().join("atrium.toml");
        let Ok(text) = read_bounded_regular(&manifest_path, MAX_MANIFEST_BYTES) else {
            continue;
        };
        if manifest_declares_game(&text) {
            out.insert(app_id.to_string());
        }
    }
    out
}

pub fn manifest_declares_game(text: &str) -> bool {
    let mut section = "";
    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if section == "app" && key == "category" && parse_quoted(v).as_deref() == Some("game") {
                return true;
            }
            if section == "performance"
                && key == "profile"
                && parse_quoted(v).as_deref() == Some("interactive-realtime")
            {
                return true;
            }
        }
    }
    false
}

/// Render [`GameModePage`] to bounded validated TOML (refusing any unsafe token).
pub fn render_state_toml(page: &GameModePage) -> Result<String, String> {
    let mut out = String::new();
    out.push_str("# Atrium Game Mode settings (managed by Curia)\n");
    out.push_str("[game_mode]\n");
    out.push_str(&format!("auto_activate = {}\n", page.auto_activate));
    out.push_str(&format!(
        "background_io_shaping = {}\n",
        page.background_io_shaping
    ));
    out.push_str(&format!(
        "background_net_shaping = {}\n",
        page.background_net_shaping
    ));
    out.push_str(&format!("performance_hud = {}\n", page.performance_hud));
    out.push_str(&format!(
        "target_smoothness = \"{}\"\n",
        page.target_smoothness.as_token()
    ));
    out.push_str(&format!(
        "quality_bias = \"{}\"\n",
        page.quality_bias.as_token()
    ));

    for r in page.notification_rules.iter().take(MAX_ENTRIES) {
        if !valid_id_token(&r.app_id) || !valid_label(&r.label) {
            return Err(format!("unsafe notification rule token {:?}", r.app_id));
        }
        out.push_str("\n[[notifications]]\n");
        out.push_str(&format!("app_id = \"{}\"\n", r.app_id));
        out.push_str(&format!("label = \"{}\"\n", r.label));
        out.push_str(&format!("system_default = {}\n", r.is_system_default));
        out.push_str(&format!("allowed = {}\n", r.allowed));
        out.push_str(&format!("chime_only = {}\n", r.chime_only));
    }

    for entry in page.apps.values().take(MAX_ENTRIES) {
        if !valid_id_token(&entry.app_id) || !valid_label(&entry.display_name) {
            return Err(format!("unsafe app rule token {:?}", entry.app_id));
        }
        out.push_str("\n[[apps]]\n");
        out.push_str(&format!("app_id = \"{}\"\n", entry.app_id));
        out.push_str(&format!("display_name = \"{}\"\n", entry.display_name));
        out.push_str(&format!("policy = \"{}\"\n", entry.policy.as_token()));
        out.push_str(&format!("declared_game_hint = {}\n", entry.declared_game_hint));
        out.push_str(&format!("hint_consented = {}\n", entry.hint_consented));
        out.push_str(&format!("keep_responsive = {}\n", entry.keep_responsive));
    }

    if out.len() > MAX_CONFIG_BYTES {
        return Err("rendered game-mode.toml exceeds size cap".into());
    }
    Ok(out)
}

/// Strictly parse bounded `game-mode.toml` text into a [`GameModePage`].
pub fn parse_state_toml(text: &str) -> Result<GameModePage, String> {
    if text.len() > MAX_CONFIG_BYTES {
        return Err("game-mode.toml exceeds size limit".into());
    }
    let mut page = GameModePage {
        wants: Vec::new(),
        ..GameModePage::new()
    };
    page.notification_rules.clear();

    #[derive(Clone, Copy)]
    enum Section {
        None,
        GameMode,
        Notification,
        App,
    }
    let mut sec = Section::None;
    let mut cur_notif: Option<NotificationRule> = None;
    let mut cur_app: Option<AppGameModeEntry> = None;

    let flush_notif = |cur: &mut Option<NotificationRule>, list: &mut Vec<NotificationRule>| -> Result<(), String> {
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
    let flush_app = |cur: &mut Option<AppGameModeEntry>, map: &mut BTreeMap<String, AppGameModeEntry>| -> Result<(), String> {
        if let Some(a) = cur.take() {
            if !valid_id_token(&a.app_id) || !valid_label(&a.display_name) {
                return Err(format!("invalid app rule {:?}", a.app_id));
            }
            if map.len() < MAX_ENTRIES {
                map.insert(a.app_id.clone(), a);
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
                flush_notif(&mut cur_notif, &mut page.notification_rules)?;
                flush_app(&mut cur_app, &mut page.apps)?;
                sec = Section::GameMode;
                continue;
            }
            "[[notifications]]" => {
                flush_notif(&mut cur_notif, &mut page.notification_rules)?;
                flush_app(&mut cur_app, &mut page.apps)?;
                cur_notif = Some(NotificationRule {
                    app_id: String::new(),
                    label: String::new(),
                    is_system_default: false,
                    allowed: false,
                    chime_only: false,
                });
                sec = Section::Notification;
                continue;
            }
            "[[apps]]" => {
                flush_notif(&mut cur_notif, &mut page.notification_rules)?;
                flush_app(&mut cur_app, &mut page.apps)?;
                cur_app = Some(AppGameModeEntry::default_for("", "", false));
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
                    page.auto_activate = parse_bool(v).ok_or("invalid auto_activate")?;
                }
                "background_io_shaping" => {
                    page.background_io_shaping =
                        parse_bool(v).ok_or("invalid background_io_shaping")?;
                }
                "background_net_shaping" => {
                    page.background_net_shaping =
                        parse_bool(v).ok_or("invalid background_net_shaping")?;
                }
                "performance_hud" => {
                    page.performance_hud = parse_bool(v).ok_or("invalid performance_hud")?;
                }
                "target_smoothness" => {
                    let tok = parse_quoted(v).ok_or("invalid target_smoothness")?;
                    page.target_smoothness = TargetSmoothness::from_token(&tok)
                        .ok_or("unknown target_smoothness token")?;
                }
                "quality_bias" => {
                    let tok = parse_quoted(v).ok_or("invalid quality_bias")?;
                    page.quality_bias =
                        QualityBias::from_token(&tok).ok_or("unknown quality_bias token")?;
                }
                other => return Err(format!("unknown [game_mode] key {other}")),
            },
            Section::Notification => {
                let n = cur_notif.as_mut().expect("in notification section");
                match key {
                    "app_id" => n.app_id = parse_quoted(v).ok_or("invalid app_id")?,
                    "label" => n.label = parse_quoted(v).ok_or("invalid label")?,
                    "system_default" => {
                        n.is_system_default = parse_bool(v).ok_or("invalid system_default")?;
                    }
                    "allowed" => n.allowed = parse_bool(v).ok_or("invalid allowed")?,
                    "chime_only" => n.chime_only = parse_bool(v).ok_or("invalid chime_only")?,
                    other => return Err(format!("unknown [[notifications]] key {other}")),
                }
            }
            Section::App => {
                let a = cur_app.as_mut().expect("in app section");
                match key {
                    "app_id" => a.app_id = parse_quoted(v).ok_or("invalid app_id")?,
                    "display_name" => {
                        a.display_name = parse_quoted(v).ok_or("invalid display_name")?;
                    }
                    "policy" => {
                        let tok = parse_quoted(v).ok_or("invalid policy")?;
                        a.policy =
                            AppGameModePolicy::from_token(&tok).ok_or("unknown policy token")?;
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

    flush_notif(&mut cur_notif, &mut page.notification_rules)?;
    flush_app(&mut cur_app, &mut page.apps)?;

    // Ensure Calls & Alarms defaults are always present unless explicitly edited.
    for def in default_notification_rules().into_iter().rev() {
        if !page.notification_rules.iter().any(|r| r.app_id == def.app_id) {
            page.notification_rules.insert(0, def);
        }
    }
    Ok(page)
}

/// Validated per-app override stanza `[apps."<app_id>"]` preserved across Curia saves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AppGpuPolicyOverride {
    target_smoothness: Option<TargetSmoothness>,
    quality_bias: Option<QualityBias>,
}

/// Parse an `[apps."<app_id>"]` or `[apps.<app_id>]` section header into a validated `app_id`.
fn parse_gpu_policy_app_header(line: &str) -> Option<String> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?.trim();
    let rest = inner.strip_prefix("apps.")?;
    let id = if let Some(q) = parse_quoted(rest) {
        q
    } else {
        rest.trim().to_string()
    };
    valid_id_token(&id).then_some(id)
}

/// Strictly parse existing `gpu-policy.toml` text into validated top-level settings
/// and validated `[apps."<app_id>"]` overrides (`<= MAX_ENTRIES`), refusing any
/// unknown section, unknown key, invalid token, or over-cap map.
fn parse_gpu_policy_toml(
    text: &str,
) -> Result<
    (
        Option<TargetSmoothness>,
        Option<QualityBias>,
        BTreeMap<String, AppGpuPolicyOverride>,
    ),
    String,
> {
    if text.len() > MAX_CONFIG_BYTES {
        return Err("gpu-policy.toml exceeds size cap".into());
    }
    let mut global_smooth: Option<TargetSmoothness> = None;
    let mut global_bias: Option<QualityBias> = None;
    let mut apps: BTreeMap<String, AppGpuPolicyOverride> = BTreeMap::new();
    let mut current_app: Option<String> = None;

    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let app_id = parse_gpu_policy_app_header(line)
                .ok_or_else(|| format!("invalid gpu-policy.toml section {line:?}"))?;
            if !apps.contains_key(&app_id) && apps.len() >= MAX_ENTRIES {
                return Err("gpu-policy.toml exceeds MAX_ENTRIES per-app overrides".into());
            }
            apps.entry(app_id.clone()).or_default();
            current_app = Some(app_id);
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("malformed gpu-policy.toml line {line:?}"))?;
        let key = k.trim();
        match key {
            "target_smoothness" => {
                let tok = parse_quoted(v).ok_or("invalid target_smoothness")?;
                let val = TargetSmoothness::from_token(&tok)
                    .ok_or("unknown target_smoothness token")?;
                if let Some(ref app_id) = current_app {
                    if let Some(ov) = apps.get_mut(app_id) {
                        ov.target_smoothness = Some(val);
                    }
                } else {
                    global_smooth = Some(val);
                }
            }
            "quality_bias" => {
                let tok = parse_quoted(v).ok_or("invalid quality_bias")?;
                let val = QualityBias::from_token(&tok).ok_or("unknown quality_bias token")?;
                if let Some(ref app_id) = current_app {
                    if let Some(ov) = apps.get_mut(app_id) {
                        ov.quality_bias = Some(val);
                    }
                } else {
                    global_bias = Some(val);
                }
            }
            other => return Err(format!("unknown gpu-policy.toml key {other:?}")),
        }
    }
    Ok((global_smooth, global_bias, apps))
}

/// Render `/var/db/atrium/<user>/gpu-policy.toml` from validated enum tokens
/// in exact schema parity with `gpu-brokerd/src/policy.rs`.
pub fn render_gpu_policy_toml(page: &GameModePage) -> Result<String, String> {
    render_gpu_policy_with_apps(page, &BTreeMap::new())
}

fn render_gpu_policy_with_apps(
    page: &GameModePage,
    apps: &BTreeMap<String, AppGpuPolicyOverride>,
) -> Result<String, String> {
    if apps.len() > MAX_ENTRIES {
        return Err("gpu-policy.toml per-app overrides exceed MAX_ENTRIES".into());
    }
    let mut out = String::new();
    out.push_str("# Atrium GPU quality policy (managed by Curia)\n");
    out.push_str(&format!(
        "target_smoothness = \"{}\"\n",
        page.target_smoothness.as_token()
    ));
    out.push_str(&format!(
        "quality_bias = \"{}\"\n",
        page.quality_bias.as_token()
    ));
    for (app_id, ov) in apps {
        if !valid_id_token(app_id) {
            return Err(format!("unsafe gpu-policy.toml app_id {app_id:?}"));
        }
        if ov.target_smoothness.is_none() && ov.quality_bias.is_none() {
            continue;
        }
        out.push_str(&format!("\n[apps.\"{app_id}\"]\n"));
        if let Some(s) = ov.target_smoothness {
            out.push_str(&format!("target_smoothness = \"{}\"\n", s.as_token()));
        }
        if let Some(b) = ov.quality_bias {
            out.push_str(&format!("quality_bias = \"{}\"\n", b.as_token()));
        }
    }
    if out.len() > MAX_CONFIG_BYTES {
        return Err("rendered gpu-policy.toml exceeds size cap".into());
    }
    Ok(out)
}

/// Load top-level `target_smoothness` and `quality_bias` from `gpu-policy.toml`
/// into `page`, safely no-oping if the file does not yet exist.
pub fn load_gpu_policy_into(page: &mut GameModePage, path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(_) => {}
    }
    let text = read_bounded_regular(path, MAX_CONFIG_BYTES)?;
    let (smooth, bias, _apps) = parse_gpu_policy_toml(&text)?;
    if let Some(val) = smooth {
        page.target_smoothness = val;
    }
    if let Some(val) = bias {
        page.quality_bias = val;
    }
    Ok(())
}

/// Atomically persist `gpu-policy.toml` (`O_CREAT | O_EXCL`, `0644`, rename),
/// strictly parsing and canonically re-rendering any existing validated
/// `[apps."<app_id>"]` override sections already on disk.
pub fn save_gpu_policy_to(page: &GameModePage, path: &Path) -> Result<(), String> {
    let existing_apps = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(_) => {
            let text = read_bounded_regular(path, MAX_CONFIG_BYTES)?;
            let (_s, _b, apps) = parse_gpu_policy_toml(&text)?;
            apps
        }
    };
    let rendered = render_gpu_policy_with_apps(page, &existing_apps)?;
    atomic_write_config(path, &rendered)
}

pub fn load_state_from(path: &Path) -> Result<GameModePage, String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GameModePage::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
        Ok(_) => {
            let text = read_bounded_regular(path, MAX_CONFIG_BYTES)?;
            parse_state_toml(&text)
        }
    }
}

pub fn save_state_to(page: &GameModePage, path: &Path, forum_path: Option<&Path>) -> Result<(), String> {
    save_state_and_policy_to(page, path, forum_path, None)
}

/// Persist `game-mode.toml`, optional `forum.toml`, and optional `gpu-policy.toml`.
/// Each file is written atomically via temp+rename, sequentially (non-transactional
/// across the three files); a subsequent save converges all three to `page`.
pub fn save_state_and_policy_to(
    page: &GameModePage,
    path: &Path,
    forum_path: Option<&Path>,
    gpu_policy_path: Option<&Path>,
) -> Result<(), String> {
    let _guard = SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let rendered = render_state_toml(page)?;
    atomic_write_config(path, &rendered)?;
    if let Some(fpath) = forum_path {
        sync_forum_config_at(page, fpath)?;
    }
    if let Some(gpath) = gpu_policy_path {
        save_gpu_policy_to(page, gpath)?;
    }
    Ok(())
}

fn bracket_delta_outside_quotes(s: &str, depth: &mut usize) {
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in s.chars() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '[' => *depth = depth.saturating_add(1),
            ']' => *depth = depth.saturating_sub(1),
            _ => {}
        }
    }
}

/// Update `game_mode_auto_detect`, `game_mode_hud`,
/// `game_mode_consented_hints`, and `[game_mode_apps]` inside `forum.toml`
/// (`ForumConfig` uses `deny_unknown_fields`), preserving any existing
/// `spaces`, `names`, and `[assign]` keys.
pub fn sync_forum_config_at(page: &GameModePage, forum_path: &Path) -> Result<(), String> {
    let existing = match fs::symlink_metadata(forum_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", forum_path.display())),
        Ok(_) => read_bounded_regular(forum_path, MAX_CONFIG_BYTES)?,
    };

    let mut preserved = Vec::new();
    let mut skip_section = false;
    let mut skip_bracket_depth: usize = 0;
    for raw in existing.lines() {
        let trimmed = strip_toml_comment(raw).trim();
        if skip_bracket_depth > 0 {
            bracket_delta_outside_quotes(trimmed, &mut skip_bracket_depth);
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let sec = trimmed[1..trimmed.len() - 1].trim();
            skip_section = sec == "game_mode_apps";
            if !skip_section {
                preserved.push(raw.to_string());
            }
            continue;
        }
        if skip_section {
            continue;
        }
        if let Some((k, rhs)) = trimmed.split_once('=') {
            let key = k.trim();
            if matches!(
                key,
                "game_mode_auto_detect"
                    | "game_mode_hud"
                    | "game_mode_consented_hints"
                    | "game_mode_apps"
            ) {
                bracket_delta_outside_quotes(rhs, &mut skip_bracket_depth);
                continue;
            }
        }
        preserved.push(raw.to_string());
    }

    while preserved.last().is_some_and(|l| l.trim().is_empty()) {
        preserved.pop();
    }

    let mut top = String::new();
    top.push_str(&format!("game_mode_auto_detect = {}\n", page.auto_activate));
    top.push_str(&format!("game_mode_hud = {}\n", page.performance_hud));

    let mut consented = Vec::new();
    for a in page.apps.values() {
        if a.hint_consented {
            if !valid_id_token(&a.app_id) {
                return Err(format!("unsafe app_id {:?}", a.app_id));
            }
            consented.push(format!("\"{}\"", a.app_id));
        }
    }
    top.push_str(&format!(
        "game_mode_consented_hints = [{}]\n",
        consented.join(", ")
    ));

    if !preserved.is_empty() {
        top.push_str(&preserved.join("\n"));
        top.push('\n');
    }

    let mut has_apps = false;
    for a in page.apps.values() {
        if a.policy != AppGameModePolicy::Auto {
            if !valid_id_token(&a.app_id) {
                return Err(format!("unsafe app_id {:?}", a.app_id));
            }
            if !has_apps {
                top.push_str("\n[game_mode_apps]\n");
                has_apps = true;
            }
            top.push_str(&format!("\"{}\" = \"{}\"\n", a.app_id, a.policy.as_token()));
        }
    }

    if top.len() > MAX_CONFIG_BYTES {
        return Err("rendered forum.toml exceeds size cap".into());
    }
    atomic_write_config(forum_path, &top)
}

/// Fail-open query against `moderamend-status.sock` (`EOF`/`ECONNREFUSED` -> inactive).
pub fn query_live_status_at(sock: &Path) -> LiveStatus {
    let mut stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(_) => return LiveStatus::default(),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
    let mut hdr = [0u8; 4];
    if stream.read_exact(&mut hdr).is_err() {
        return LiveStatus::default();
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_STATUS_FRAME_BYTES {
        return LiveStatus::default();
    }
    let mut body = vec![0u8; len];
    if stream.read_exact(&mut body).is_err() {
        return LiveStatus::default();
    }
    let Ok(text) = std::str::from_utf8(&body) else {
        return LiveStatus::default();
    };
    parse_status_json_summary(text)
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn take(&mut self, expected: u8) -> bool {
        self.skip_ws();
        if self.bytes.get(self.pos).copied() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_string(&mut self, max_len: usize) -> Option<String> {
        self.skip_ws();
        if self.bytes.get(self.pos).copied() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut raw = Vec::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if b == b'"' {
                let s = String::from_utf8(raw).ok()?;
                if s.bytes().any(|c| c < 0x20 || c == 0x7f) {
                    return None;
                }
                return Some(s);
            }
            if b == b'\\' {
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                let out = match esc {
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'/' => b'/',
                    b'b' | b'f' | b'n' | b'r' | b't' => b' ',
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return None;
                        }
                        self.pos += 4;
                        b'?'
                    }
                    _ => return None,
                };
                if raw.len() >= max_len {
                    return None;
                }
                raw.push(out);
            } else {
                if b < 0x20 || raw.len() >= max_len {
                    return None;
                }
                raw.push(b);
            }
        }
        None
    }

    fn parse_bool(&mut self) -> Option<bool> {
        self.skip_ws();
        let rest = &self.bytes[self.pos..];
        if rest.starts_with(b"true") {
            self.pos += 4;
            Some(true)
        } else if rest.starts_with(b"false") {
            self.pos += 5;
            Some(false)
        } else {
            None
        }
    }

    fn skip_value(&mut self, depth: usize) -> Option<()> {
        if depth > 8 {
            return None;
        }
        match self.peek()? {
            b'"' => {
                let _ = self.parse_string(MAX_STATUS_FRAME_BYTES)?;
                Some(())
            }
            b'{' => {
                self.pos += 1;
                if self.take(b'}') {
                    return Some(());
                }
                for _ in 0..MAX_ENTRIES {
                    let _ = self.parse_string(256)?;
                    if !self.take(b':') {
                        return None;
                    }
                    self.skip_value(depth + 1)?;
                    if self.take(b',') {
                        continue;
                    }
                    return self.take(b'}').then_some(());
                }
                None
            }
            b'[' => {
                self.pos += 1;
                if self.take(b']') {
                    return Some(());
                }
                for _ in 0..MAX_ENTRIES {
                    self.skip_value(depth + 1)?;
                    if self.take(b',') {
                        continue;
                    }
                    return self.take(b']').then_some(());
                }
                None
            }
            _ => {
                while let Some(&b) = self.bytes.get(self.pos) {
                    if b == b',' || b == b'}' || b == b']' || b.is_ascii_whitespace() {
                        break;
                    }
                    self.pos += 1;
                }
                Some(())
            }
        }
    }
}

fn parse_status_json_summary(text: &str) -> LiveStatus {
    if text.len() > MAX_STATUS_FRAME_BYTES {
        return LiveStatus::default();
    }
    let mut cur = JsonCursor::new(text);
    if !cur.take(b'{') {
        return LiveStatus::default();
    }
    if cur.take(b'}') {
        return LiveStatus::default();
    }

    let mut active = false;
    let mut owner: Option<String> = None;
    let mut game_jail: Option<String> = None;

    for _ in 0..MAX_ENTRIES {
        let Some(key) = cur.parse_string(128) else {
            return LiveStatus::default();
        };
        if !cur.take(b':') {
            return LiveStatus::default();
        }
        match key.as_str() {
            "active" => {
                let Some(val) = cur.parse_bool() else {
                    return LiveStatus::default();
                };
                active = val;
            }
            "owner" => match cur.peek() {
                Some(b'"') => {
                    if let Some(s) = cur.parse_string(128) {
                        if valid_id_token(&s) || valid_label(&s) {
                            owner = Some(s);
                        }
                    } else {
                        return LiveStatus::default();
                    }
                }
                Some(_) => {
                    if cur.skip_value(0).is_none() {
                        return LiveStatus::default();
                    }
                }
                None => return LiveStatus::default(),
            },
            "game_jail" => match cur.peek() {
                Some(b'[') => {
                    cur.pos += 1;
                    if !cur.take(b']') {
                        if cur.peek() == Some(b'"') {
                            if let Some(jail) = cur.parse_string(128) {
                                if valid_id_token(&jail) {
                                    game_jail = Some(jail);
                                }
                            } else {
                                return LiveStatus::default();
                            }
                        } else if cur.skip_value(1).is_none() {
                            return LiveStatus::default();
                        }
                        while cur.take(b',') {
                            if cur.skip_value(1).is_none() {
                                return LiveStatus::default();
                            }
                        }
                        if !cur.take(b']') {
                            return LiveStatus::default();
                        }
                    }
                }
                Some(_) => {
                    if cur.skip_value(0).is_none() {
                        return LiveStatus::default();
                    }
                }
                None => return LiveStatus::default(),
            },
            _ => {
                if cur.skip_value(0).is_none() {
                    return LiveStatus::default();
                }
            }
        }
        if cur.take(b',') {
            continue;
        }
        if !cur.take(b'}') {
            return LiveStatus::default();
        }
        break;
    }

    if !active {
        return LiveStatus::default();
    }
    LiveStatus {
        active: true,
        owner,
        game_jail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_toml_roundtrip_preserve_system_calls_and_alarms() {
        let mut p = GameModePage::new();
        assert!(p.auto_activate);
        assert!(p.background_io_shaping);
        assert!(p.background_net_shaping);
        assert!(!p.performance_hud);
        assert!(p
            .notification_rules
            .iter()
            .any(|r| r.app_id == "org.atrium.calls" && r.allowed && !r.chime_only));
        assert!(p
            .notification_rules
            .iter()
            .any(|r| r.app_id == "org.atrium.alarms" && r.allowed && !r.chime_only));

        p.toggle_performance_hud();
        p.toggle_notification_chime_only("org.atrium.alarms");
        p.confirm_hint_consent("org.example.game", "Example Game");
        p.set_app_policy("org.example.game", "Example Game", AppGameModePolicy::Always);
        p.toggle_keep_responsive("org.example.chat", "Voice Chat");

        let rendered = render_state_toml(&p).unwrap();
        let parsed = parse_state_toml(&rendered).unwrap();
        assert_eq!(parsed.auto_activate, true);
        assert_eq!(parsed.performance_hud, true);
        let alarms = parsed
            .notification_rules
            .iter()
            .find(|r| r.app_id == "org.atrium.alarms")
            .unwrap();
        assert!(alarms.chime_only);
        let game = parsed.apps.get("org.example.game").unwrap();
        assert_eq!(game.policy, AppGameModePolicy::Always);
        assert!(game.hint_consented);
        assert!(parsed.apps.get("org.example.chat").unwrap().keep_responsive);
    }

    #[test]
    fn consent_required_on_declared_game_category_and_syncs_forum_toml() {
        let dir = std::env::temp_dir().join(format!("curia-gm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let apps_dir = dir.join("apps");
        fs::create_dir_all(apps_dir.join("org.example.racer")).unwrap();
        fs::write(
            apps_dir.join("org.example.racer/atrium.toml"),
            "[app]\nid = \"org.example.racer\"\ncategory = \"game\"\n",
        )
        .unwrap();
        let hints = scan_declared_game_hints_in(&apps_dir);
        assert!(hints.contains("org.example.racer"));

        let mut p = GameModePage::new();
        p.take_wants();
        p.apply(Got::Hints(hints));
        p.sync_apps(&[("org.example.racer".into(), "Racer".into())]);
        p.set_app_policy("org.example.racer", "Racer", AppGameModePolicy::Always);
        assert_eq!(
            p.confirm_hint.as_deref(),
            Some("org.example.racer"),
            "Always on unconsented category=game must prompt confirmation"
        );
        // Must NOT mutate policy or queue Want::Save before consent confirmation.
        assert_eq!(
            p.apps.get("org.example.racer").unwrap().policy,
            AppGameModePolicy::Auto
        );
        assert!(!p.dirty);
        assert!(!p.take_wants().contains(&Want::Save));

        // Cancelling keeps Auto unchanged.
        p.cancel_hint_consent();
        assert_eq!(p.confirm_hint, None);
        assert_eq!(
            p.apps.get("org.example.racer").unwrap().policy,
            AppGameModePolicy::Auto
        );

        // Re-request Always and confirm: promotes to Always and queues Save.
        p.set_app_policy("org.example.racer", "Racer", AppGameModePolicy::Always);
        p.confirm_hint_consent("org.example.racer", "Racer");
        p.toggle_performance_hud();
        assert!(p.performance_hud);
        assert_eq!(p.confirm_hint, None);
        assert_eq!(
            p.apps.get("org.example.racer").unwrap().policy,
            AppGameModePolicy::Always
        );
        assert!(p.take_wants().contains(&Want::Save));

        let state_file = dir.join("game-mode.toml");
        let forum_file = dir.join("forum.toml");
        fs::write(
            &forum_file,
            "spaces = 6\ngame_mode_hud = false\ngame_mode_consented_hints = [\n  \"org.old.game\",\n]\n[assign]\n\"org.atrium.mail\" = 2\n",
        )
        .unwrap();

        save_state_to(&p, &state_file, Some(&forum_file)).unwrap();
        let forum_text = fs::read_to_string(&forum_file).unwrap();
        assert!(forum_text.contains("spaces = 6"));
        assert!(forum_text.contains("[assign]"));
        assert!(!forum_text.contains("org.old.game"));
        assert!(!forum_text.contains("game_mode_hud = false"));
        assert!(forum_text.contains("game_mode_auto_detect = true"));
        assert!(forum_text.contains("game_mode_hud = true"));
        assert!(forum_text.contains("game_mode_consented_hints = [\"org.example.racer\"]"));
        assert!(forum_text.contains("\"org.example.racer\" = \"always\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsafe_tokens_are_refused_never_escaped() {
        let mut p = GameModePage::new();
        p.apps.insert(
            "bad\"id".into(),
            AppGameModeEntry::default_for("bad\"id", "Evil", false),
        );
        assert!(render_state_toml(&p).is_err());
        assert!(parse_state_toml("unknown = 1\n").is_err());
    }

    #[test]
    fn live_status_fails_open_on_missing_or_malformed_and_parses_active() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("curia-gm-sock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(!query_live_status_at(&dir.join("missing.sock")).active);

        let sock = dir.join("status.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let t = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let payload = br#"{"active":true,"owner":"ada","game_jail":["app-racer--0",9]}"#;
            conn.write_all(&(payload.len() as u32).to_le_bytes())
                .unwrap();
            conn.write_all(payload).unwrap();
        });
        let st = query_live_status_at(&sock);
        t.join().unwrap();
        assert!(st.active);
        assert_eq!(st.owner.as_deref(), Some("ada"));
        assert_eq!(st.game_jail.as_deref(), Some("app-racer--0"));

        // Colons/escaped quotes inside unrelated fields must not confuse owner/game_jail,
        // and invalid game_jail tokens must be dropped cleanly.
        let escaped = parse_status_json_summary(
            r#"{"note":"fake\"active\":false","owner":"ada:1","game_jail":["bad\"jail",4],"active":true}"#,
        );
        assert!(escaped.active);
        assert_eq!(escaped.owner.as_deref(), Some("ada:1"));
        assert_eq!(escaped.game_jail, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlink_and_fifo_configs_are_rejected_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("curia-gm-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let target = dir.join("real.toml");
        fs::write(&target, "auto_detect = false\n").unwrap();
        let sym_state = dir.join("game-mode-sym.toml");
        std::os::unix::fs::symlink(&target, &sym_state).unwrap();
        assert!(load_state_from(&sym_state).is_err());

        let fifo_state = dir.join("game-mode-fifo.toml");
        let c_fifo_state = std::ffi::CString::new(fifo_state.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo_state` is a valid NUL-terminated path inside this test's temp directory.
        assert_eq!(unsafe { libc::mkfifo(c_fifo_state.as_ptr(), 0o600) }, 0);

        let fifo_forum = dir.join("forum-fifo.toml");
        let c_fifo_forum = std::ffi::CString::new(fifo_forum.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo_forum` is a valid NUL-terminated path inside this test's temp directory.
        assert_eq!(unsafe { libc::mkfifo(c_fifo_forum.as_ptr(), 0o600) }, 0);

        let page = GameModePage::new();
        let t0 = Instant::now();
        assert!(load_state_from(&fifo_state).is_err());
        assert!(sync_forum_config_at(&page, &fifo_forum).is_err());
        assert!(sync_forum_config_at(&page, &sym_state).is_err());
        assert!(t0.elapsed() < Duration::from_millis(200));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_policy_roundtrip_preserves_apps_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!("curia-gpu-pol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let state_p = dir.join("game-mode.toml");
        let forum_p = dir.join("forum.toml");
        let gpu_p = dir.join("gpu-policy.toml");

        // Pre-seed per-app override section on disk to verify Curia preserves it.
        fs::write(
            &gpu_p,
            "target_smoothness = \"60\"\nquality_bias = \"fidelity\"\n\n[apps.\"org.atrium.cad\"]\nquality_bias = \"fixed\"\n",
        )
        .unwrap();

        let mut page = GameModePage::new();
        load_gpu_policy_into(&mut page, &gpu_p).unwrap();
        assert_eq!(page.target_smoothness, TargetSmoothness::Fps60);
        assert_eq!(page.quality_bias, QualityBias::Fidelity);

        // Update via Curia setters and save atomically.
        page.set_target_smoothness(TargetSmoothness::Fps120);
        page.set_quality_bias(QualityBias::Responsive);
        save_state_and_policy_to(&page, &state_p, Some(&forum_p), Some(&gpu_p)).unwrap();

        // Reload game-mode.toml and verify both fields persisted.
        let reloaded = load_state_from(&state_p).unwrap();
        assert_eq!(reloaded.target_smoothness, TargetSmoothness::Fps120);
        assert_eq!(reloaded.quality_bias, QualityBias::Responsive);

        // Verify gpu-policy.toml tokens match gpu-brokerd schema and kept [apps.*].
        let raw_gpu = fs::read_to_string(&gpu_p).unwrap();
        assert!(raw_gpu.contains("target_smoothness = \"120\""));
        assert!(raw_gpu.contains("quality_bias = \"responsive\""));
        assert!(raw_gpu.contains("[apps.\"org.atrium.cad\"]"));
        assert!(raw_gpu.contains("quality_bias = \"fixed\""));

        // Symlink refusal on both load and save.
        let sym_gpu = dir.join("gpu-policy-sym.toml");
        std::os::unix::fs::symlink(&gpu_p, &sym_gpu).unwrap();
        let mut tmp = GameModePage::new();
        assert!(load_gpu_policy_into(&mut tmp, &sym_gpu).is_err());
        assert!(save_gpu_policy_to(&page, &sym_gpu).is_err());

        // Malformed / injected sections in existing gpu-policy.toml are refused (never copied raw).
        let bad_gpu = dir.join("gpu-policy-bad.toml");
        fs::write(
            &bad_gpu,
            "target_smoothness = \"60\"\n[apps.\"../escape\"]\nquality_bias = \"fixed\"\n",
        )
        .unwrap();
        assert!(save_gpu_policy_to(&page, &bad_gpu).is_err());
        fs::write(&bad_gpu, "target_smoothness = \"60\"\n[rogue]\nfoo = \"bar\"\n").unwrap();
        assert!(save_gpu_policy_to(&page, &bad_gpu).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
