//! Mode 6 — Headless First-Boot Account, Persona, Policy & Scratch Provisioning
//! (`atrium-oobe --provision-account ...`).
//!
//! Reads `/var/db/atrium/oobe-pending.toml` (or an existing handoff copy on
//! idempotent re-runs), validates all fields strictly without following symlinks,
//! and provisions:
//! 1. Locked primary Unix user (`pw useradd ... -w no`) and `0700` home dir.
//! 2. `files-<user>` group, `0755 root:wheel` `<home>/.atrium`, and `2770`
//!    `<home>/{Documents,Downloads,Pictures,Music,Videos}`.
//! 3. Optional `work_persona`: `persona_group(person, persona)` (matching
//!    `portcullisd/src/home.rs`), `0755` persona dirs + `2770` persona folders,
//!    and `<policy_dir>/<user>/policy.toml` via `portcullis_policy::Policy`
//!    with empty `crossings` (idempotent; fails closed on colour conflict).
//! 4. Optional `enable_scratch_workspace`: `<home>/.atrium/workspaces/scratch`
//!    layout and atomic `0600` `workspace.toml`.
//! 5. Atomic handoff of `oobe-pending.toml` to `<handoff_dir>/oobe-pending.toml`
//!    owned by `<handoff_user>` (`0700` dir, `0600` file), unlinking the
//!    original `oobe_file` so `_ostiarius` cleans it up after `arcad` sealing.

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{lchown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use ostiarius::recovery::fill_random;
use portcullis_policy::Policy;

use crate::oobe_config::{
    is_valid_username, parse_oobe_pending, remove_oobe_pending, OobeConfigError, OobePendingConfig,
    DEFAULT_OOBE_PENDING_PATH, MAX_OOBE_FILE_BYTES,
};

/// Default per-user policy root directory.
pub const DEFAULT_POLICY_DIR: &str = "/var/db/atrium";
/// Default Unix home parent directory.
pub const DEFAULT_HOME_BASE: &str = "/home";
/// Default handoff directory owned by `_ostiarius`.
pub const DEFAULT_HANDOFF_DIR: &str = "/var/db/atrium/oobe";
/// Default unprivileged account receiving `oobe-pending.toml`.
pub const DEFAULT_HANDOFF_USER: &str = "_ostiarius";
/// Default handoff file path used by `--first-boot` when present.
pub const DEFAULT_HANDOFF_OOBE_PENDING_PATH: &str = "/var/db/atrium/oobe/oobe-pending.toml";

/// Standard personal / per-persona user folders (`portcullisd/src/home.rs`).
pub const FOLDERS: &[&str] = &["Documents", "Downloads", "Pictures", "Music", "Videos"];

/// Reserved system usernames refused for primary account provisioning.
pub const RESERVED_USERNAMES: &[&str] = &[
    "root", "toor", "daemon", "operator", "bin", "tty", "kmem", "games", "news", "man", "sshd",
    "nobody", "wheel",
];

/// Exact `Record` TOML for the default `scratch` workspace (`portcullisd/src/workspace.rs`).
pub const SCRATCH_WORKSPACE_TOML: &str = "\
name = \"scratch\"
toolchain = \"c\"
persona = \"personal\"
network = \"outbound\"
uses = []
object-cache = false
layers = []
";

/// Errors produced by account provisioning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvisionError {
    /// Config/parse/validation/symlink/reserved-user/policy conflict error (exit 2).
    Config(String),
    /// Runtime/`pw`/`id`/filesystem I/O error (exit 1).
    Runtime(String),
}

impl ProvisionError {
    pub fn exit_code(&self) -> i32 {
        match self {
            ProvisionError::Config(_) => 2,
            ProvisionError::Runtime(_) => 1,
        }
    }
}

impl core::fmt::Display for ProvisionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ProvisionError::Config(msg) | ProvisionError::Runtime(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ProvisionError {}

/// Configuration for `provision_account`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionConfig {
    pub oobe_file: PathBuf,
    pub policy_dir: PathBuf,
    pub home_base: PathBuf,
    pub handoff_dir: Option<PathBuf>,
    pub handoff_user: Option<String>,
}

/// Summary returned on successful provisioning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionOutcome {
    pub user: String,
    pub uid: u32,
    pub files_group: String,
    pub work_persona: Option<String>,
    pub work_colour: Option<String>,
    pub scratch: bool,
    pub handoff: Option<PathBuf>,
}

impl ProvisionOutcome {
    /// Format single-line machine-readable summary required by the CLI contract.
    pub fn format_summary(&self) -> String {
        format!(
            "oobe_provision=ok user={} uid={} files_group={} work_persona={} work_colour={} scratch={} handoff={}",
            self.user,
            self.uid,
            self.files_group,
            self.work_persona.as_deref().unwrap_or("none"),
            self.work_colour.as_deref().unwrap_or("none"),
            u8::from(self.scratch),
            self.handoff
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "none".to_string()),
        )
    }
}

/// Prefer `handoff` if it exists as a non-symlink regular file; otherwise `primary`.
pub fn resolve_oobe_pending_path_in(handoff: &Path, primary: &Path) -> PathBuf {
    if let Ok(meta) = fs::symlink_metadata(handoff) {
        if !meta.file_type().is_symlink() && meta.is_file() {
            return handoff.to_path_buf();
        }
    }
    primary.to_path_buf()
}

/// Resolve the default `oobe-pending.toml` path for first-boot execution.
pub fn resolve_default_oobe_pending_path() -> PathBuf {
    resolve_oobe_pending_path_in(
        Path::new(DEFAULT_HANDOFF_OOBE_PENDING_PATH),
        Path::new(DEFAULT_OOBE_PENDING_PATH),
    )
}

/// Validate `--handoff-user`: `^[a-z_][a-z0-9_-]{0,31}$` and never `root`/`toor`.
pub fn is_valid_handoff_user(u: &str) -> bool {
    let b = u.as_bytes();
    if b.is_empty() || b.len() > 32 {
        return false;
    }
    if !(b[0].is_ascii_lowercase() || b[0] == b'_') {
        return false;
    }
    if !b[1..]
        .iter()
        .all(|&c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    {
        return false;
    }
    u != "root" && u != "toor"
}

/// Whether `u` is a reserved system username or begins with `_`.
pub fn is_reserved_username(u: &str) -> bool {
    u.starts_with('_') || RESERVED_USERNAMES.contains(&u)
}

/// Validate `full_name`: 1..=128 printable ASCII bytes, no `:`, no control chars.
pub fn is_valid_full_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes().all(|b| (0x20..=0x7e).contains(&b) && b != b':')
}

/// Validate a persona name against `^[a-z][a-z0-9-]{0,31}$` and `!= "personal"`.
pub fn is_valid_persona_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|&c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        && name != "personal"
        && name != "portal"
        && name != "vpn"
}

/// Map a Conditor OOBE color token onto `portcullis_policy::PERSONA_COLOURS`.
pub fn map_persona_colour(token: &str) -> Option<&'static str> {
    match token {
        "teal" => Some("teal"),
        "blue" => Some("blue"),
        "indigo" | "purple" => Some("purple"),
        "violet" | "pink" => Some("pink"),
        "rose" | "red" => Some("red"),
        "amber" | "orange" => Some("orange"),
        "emerald" | "green" => Some("green"),
        "slate" | "yellow" => Some("yellow"),
        _ => None,
    }
}

/// Compute a persona's files group (`files-<person>-<persona>`, or FNV-1a
/// truncated when > 32 chars), matching `portcullisd/src/home.rs:554`.
pub fn persona_group(person: &str, persona: &str) -> String {
    let g = format!("files-{person}-{persona}");
    if g.len() <= 32 {
        return g;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in persona.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    let base: String = format!("files-{person}").chars().take(22).collect();
    format!("{base}-{:08x}", h as u32)
}

/// Pluggable OS user/group and ownership backend for `provision_account`.
pub trait ProvisionOps {
    /// Look up Unix user `user`, returning `Some((uid, gid))` if present.
    fn lookup_user(&self, user: &str) -> Result<Option<(u32, u32)>, String>;
    /// Create Unix user `user` with locked password and return `(uid, gid)`.
    fn create_user(
        &self,
        user: &str,
        full_name: &str,
        home_dir: &Path,
    ) -> Result<(u32, u32), String>;
    /// Look up Unix group `group`, returning `Some(gid)` if present.
    fn lookup_group(&self, group: &str) -> Result<Option<u32>, String>;
    /// Create Unix group `group` and return its `gid`.
    fn create_group(&self, group: &str) -> Result<u32, String>;
    /// Change ownership of `path` to `uid:gid` without following symlinks.
    fn chown_path(&self, path: &Path, uid: u32, gid: u32) -> Result<(), String>;
    /// Verify an existing directory's owner is acceptable for `expected_uid`.
    fn verify_dir_owner(&self, path: &Path, expected_uid: u32) -> Result<(), String>;
}

/// Production backend using FreeBSD `pw(8)` argv arrays and `lchown(2)`.
pub struct SystemProvisionOps;

impl SystemProvisionOps {
    fn run_pw(args: &[&str]) -> Result<std::process::Output, String> {
        Command::new("pw")
            .args(args)
            .output()
            .map_err(|e| format!("exec pw {}: {e}", args.join(" ")))
    }
}

impl ProvisionOps for SystemProvisionOps {
    fn lookup_user(&self, user: &str) -> Result<Option<(u32, u32)>, String> {
        let out = Self::run_pw(&["usershow", user])?;
        if !out.status.success() {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&out.stdout);
        let first = line.lines().next().unwrap_or("").trim();
        let fields: Vec<&str> = first.split(':').collect();
        let uid = fields
            .get(2)
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("unexpected pw usershow output for {user}"))?;
        let gid = fields
            .get(3)
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("unexpected pw usershow gid for {user}"))?;
        Ok(Some((uid, gid)))
    }

    fn create_user(
        &self,
        user: &str,
        full_name: &str,
        home_dir: &Path,
    ) -> Result<(u32, u32), String> {
        let home_str = home_dir
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 home path: {}", home_dir.display()))?;
        let out = Self::run_pw(&[
            "useradd", user, "-c", full_name, "-m", "-d", home_str, "-s", "/bin/sh", "-w", "no",
        ])?;
        if !out.status.success() {
            return Err(format!(
                "pw useradd {user}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        self.lookup_user(user)?
            .ok_or_else(|| format!("pw usershow {user} still missing after useradd"))
    }

    fn lookup_group(&self, group: &str) -> Result<Option<u32>, String> {
        let out = Self::run_pw(&["groupshow", group])?;
        if !out.status.success() {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&out.stdout);
        let first = line.lines().next().unwrap_or("").trim();
        let fields: Vec<&str> = first.split(':').collect();
        let gid = fields
            .get(2)
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("unexpected pw groupshow output for {group}"))?;
        Ok(Some(gid))
    }

    fn create_group(&self, group: &str) -> Result<u32, String> {
        let out = Self::run_pw(&["groupadd", group])?;
        if !out.status.success() {
            return Err(format!(
                "pw groupadd {group}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        self.lookup_group(group)?
            .ok_or_else(|| format!("pw groupshow {group} still missing after groupadd"))
    }

    fn chown_path(&self, path: &Path, uid: u32, gid: u32) -> Result<(), String> {
        lchown(path, Some(uid), Some(gid))
            .map_err(|e| format!("chown {}: {e}", path.display()))
    }

    fn verify_dir_owner(&self, path: &Path, expected_uid: u32) -> Result<(), String> {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        let actual = meta.uid();
        if expected_uid == 0 {
            if actual != 0 {
                return Err(format!(
                    "{} is owned by uid {actual}, expected root (0)",
                    path.display()
                ));
            }
        } else if actual != expected_uid && actual != 0 {
            return Err(format!(
                "{} is owned by uid {actual}, expected uid {expected_uid}",
                path.display()
            ));
        }
        Ok(())
    }
}

fn check_parent_not_symlink(path: &Path) -> Result<(), ProvisionError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            match fs::symlink_metadata(parent) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(ProvisionError::Config(format!(
                            "refusing symlink or non-directory parent {}",
                            parent.display()
                        )));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(ProvisionError::Runtime(format!(
                        "inspect parent {}: {e}",
                        parent.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn inspect_candidate_file(path: &Path) -> Result<Option<()>, ProvisionError> {
    check_parent_not_symlink(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ProvisionError::Config(format!(
                    "refusing symlink oobe-pending path {}",
                    path.display()
                )));
            }
            if !meta.is_file() {
                return Err(ProvisionError::Config(format!(
                    "oobe-pending path {} is not a regular file",
                    path.display()
                )));
            }
            Ok(Some(()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ProvisionError::Runtime(format!(
            "inspect {}: {e}",
            path.display()
        ))),
    }
}

fn read_oobe_bytes_nofollow(path: &Path) -> Result<Vec<u8>, ProvisionError> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                ProvisionError::Config(format!(
                    "refusing symlink oobe-pending path {}",
                    path.display()
                ))
            } else {
                ProvisionError::Runtime(format!("open {}: {e}", path.display()))
            }
        })?;
    let meta = f
        .metadata()
        .map_err(|e| ProvisionError::Runtime(format!("stat {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(ProvisionError::Config(format!(
            "oobe-pending path {} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_OOBE_FILE_BYTES as u64 {
        return Err(ProvisionError::Config(format!(
            "oobe-pending.toml exceeds {MAX_OOBE_FILE_BYTES} bytes"
        )));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_OOBE_FILE_BYTES));
    f.take(MAX_OOBE_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| ProvisionError::Runtime(format!("read {}: {e}", path.display())))?;
    if buf.len() > MAX_OOBE_FILE_BYTES {
        return Err(ProvisionError::Config(format!(
            "oobe-pending.toml exceeds {MAX_OOBE_FILE_BYTES} bytes"
        )));
    }
    Ok(buf)
}

/// Validate a parsed `OobePendingConfig` for account provisioning.
pub fn validate_oobe_config(cfg: &OobePendingConfig) -> Result<Option<(&str, &'static str)>, ProvisionError> {
    if !is_valid_username(&cfg.username) {
        return Err(ProvisionError::Config(format!(
            "invalid username {:?}",
            cfg.username
        )));
    }
    if is_reserved_username(&cfg.username) {
        return Err(ProvisionError::Config(format!(
            "reserved username {:?} is not allowed",
            cfg.username
        )));
    }
    if !is_valid_full_name(&cfg.full_name) {
        return Err(ProvisionError::Config(format!(
            "invalid full_name {:?}",
            cfg.full_name
        )));
    }
    if let Some(wp) = &cfg.work_persona {
        if !is_valid_persona_name(&wp.name) {
            return Err(ProvisionError::Config(format!(
                "invalid work_persona.name {:?}",
                wp.name
            )));
        }
        let canon = map_persona_colour(&wp.color_token).ok_or_else(|| {
            ProvisionError::Config(format!(
                "unknown work_persona.color_token {:?}",
                wp.color_token
            ))
        })?;
        Ok(Some((wp.name.as_str(), canon)))
    } else {
        Ok(None)
    }
}

/// Resolve, read (without following symlinks), parse, and validate `oobe-pending.toml`.
///
/// If `oobe_file` is missing (`NotFound`) and `handoff_dir` holds an existing
/// handoff copy (`<handoff_dir>/<basename>` or `<handoff_dir>/oobe-pending.toml`),
/// loads from that file for idempotent re-runs.
pub fn load_oobe_config(
    oobe_file: &Path,
    handoff_dir: Option<&Path>,
) -> Result<(OobePendingConfig, PathBuf, Vec<u8>), ProvisionError> {
    let source_path = if inspect_candidate_file(oobe_file)?.is_some() {
        oobe_file.to_path_buf()
    } else if let Some(hdir) = handoff_dir {
        let base = oobe_file
            .file_name()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OsStr::new("oobe-pending.toml"));
        let cand1 = hdir.join(base);
        if inspect_candidate_file(&cand1)?.is_some() {
            cand1
        } else {
            let cand2 = hdir.join("oobe-pending.toml");
            if cand2 != cand1 && inspect_candidate_file(&cand2)?.is_some() {
                cand2
            } else {
                return Err(ProvisionError::Runtime(format!(
                    "oobe-pending file not found at {} or {}",
                    oobe_file.display(),
                    cand1.display()
                )));
            }
        }
    } else {
        return Err(ProvisionError::Runtime(format!(
            "oobe-pending file not found: {}",
            oobe_file.display()
        )));
    };

    let bytes = read_oobe_bytes_nofollow(&source_path)?;
    let cfg = parse_oobe_pending(&bytes).map_err(|e| match e {
        OobeConfigError::Io(ioe) => ProvisionError::Runtime(ioe.to_string()),
        OobeConfigError::Oversized | OobeConfigError::Parse(_) => {
            ProvisionError::Config(e.to_string())
        }
    })?;
    let _ = validate_oobe_config(&cfg)?;
    Ok((cfg, source_path, bytes))
}

fn ensure_base_dir(path: &Path) -> Result<(), ProvisionError> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(ProvisionError::Config(format!(
            "{} is not a directory",
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path)
            .map_err(|e| ProvisionError::Runtime(format!("create {}: {e}", path.display()))),
        Err(e) => Err(ProvisionError::Runtime(format!(
            "inspect {}: {e}",
            path.display()
        ))),
    }
}

fn ensure_dir_no_symlink_with_parent_check(
    path: &Path,
    check_parent: bool,
    uid: u32,
    gid: u32,
    mode: u32,
    ops: &dyn ProvisionOps,
) -> Result<(), ProvisionError> {
    if check_parent {
        check_parent_not_symlink(path)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ProvisionError::Config(format!(
                    "{} is a symlink or not a directory",
                    path.display()
                )));
            }
            ops.verify_dir_owner(path, uid)
                .map_err(ProvisionError::Runtime)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(mode & 0o777)
                .create(path)
                .map_err(|e| {
                    ProvisionError::Runtime(format!("create {}: {e}", path.display()))
                })?;
        }
        Err(e) => {
            return Err(ProvisionError::Runtime(format!(
                "inspect {}: {e}",
                path.display()
            )));
        }
    }
    ops.chown_path(path, uid, gid)
        .map_err(ProvisionError::Runtime)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| {
        ProvisionError::Runtime(format!("chmod {:04o} {}: {e}", mode, path.display()))
    })?;
    Ok(())
}

fn ensure_dir_no_symlink(
    path: &Path,
    uid: u32,
    gid: u32,
    mode: u32,
    ops: &dyn ProvisionOps,
) -> Result<(), ProvisionError> {
    ensure_dir_no_symlink_with_parent_check(path, true, uid, gid, mode, ops)
}

fn ensure_regular_non_symlink_if_exists(path: &Path) -> Result<bool, ProvisionError> {
    check_parent_not_symlink(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ProvisionError::Config(format!(
                    "refusing symlink or non-regular file {}",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ProvisionError::Runtime(format!(
            "inspect {}: {e}",
            path.display()
        ))),
    }
}

fn write_file_atomic_nofollow(
    dir: &Path,
    target: &Path,
    tmp_prefix: &str,
    bytes: &[u8],
    uid: u32,
    gid: u32,
    mode: u32,
    ops: &dyn ProvisionOps,
) -> Result<(), ProvisionError> {
    let mut nonce = [0u8; 6];
    fill_random(&mut nonce)
        .map_err(|e| ProvisionError::Runtime(format!("random temp suffix: {e}")))?;
    let hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = dir.join(format!(".{tmp_prefix}.{}.{hex}", std::process::id()));

    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| ProvisionError::Runtime(format!("create {}: {e}", tmp.display())))?;

    let write_res = f.write_all(bytes).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(ProvisionError::Runtime(format!(
            "write {}: {e}",
            tmp.display()
        )));
    }

    if let Err(e) = ops.chown_path(&tmp, uid, gid) {
        let _ = fs::remove_file(&tmp);
        return Err(ProvisionError::Runtime(e));
    }
    if let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)) {
        let _ = fs::remove_file(&tmp);
        return Err(ProvisionError::Runtime(format!(
            "chmod {:04o} {}: {e}",
            mode,
            tmp.display()
        )));
    }
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(ProvisionError::Runtime(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            target.display()
        )));
    }

    let dir_f = fs::File::open(dir)
        .map_err(|e| ProvisionError::Runtime(format!("open {} for fsync: {e}", dir.display())))?;
    dir_f
        .sync_all()
        .map_err(|e| ProvisionError::Runtime(format!("fsync {}: {e}", dir.display())))?;
    Ok(())
}

fn ensure_group(ops: &dyn ProvisionOps, group: &str) -> Result<u32, ProvisionError> {
    if let Some(gid) = ops.lookup_group(group).map_err(ProvisionError::Runtime)? {
        return Ok(gid);
    }
    ops.create_group(group).map_err(ProvisionError::Runtime)
}

fn same_target_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let norm = |p: &Path| -> Option<PathBuf> {
        let parent = p.parent()?;
        let name = p.file_name()?;
        let canon_parent = fs::canonicalize(parent).ok()?;
        Some(canon_parent.join(name))
    };
    matches!((norm(a), norm(b)), (Some(pa), Some(pb)) if pa == pb)
}

/// Provision the primary Unix account, home folders, optional Work persona &
/// policy, optional scratch workspace, and atomic `_ostiarius` handoff.
pub fn provision_account(
    cfg: &ProvisionConfig,
    ops: &dyn ProvisionOps,
) -> Result<ProvisionOutcome, ProvisionError> {
    let (oobe, _source_path, source_bytes) =
        load_oobe_config(&cfg.oobe_file, cfg.handoff_dir.as_deref())?;
    let work_persona = validate_oobe_config(&oobe)?
        .map(|(name, col)| (name.to_string(), col.to_string()));

    // Verify base paths are directories before creating user trees.
    ensure_base_dir(&cfg.home_base)?;

    // 1. Primary Unix user & home dir (0700 uid:gid).
    let home_dir = cfg.home_base.join(&oobe.username);
    if let Ok(meta) = fs::symlink_metadata(&home_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ProvisionError::Config(format!(
                "home path {} is a symlink or not a directory",
                home_dir.display()
            )));
        }
    }
    let (uid, gid) = match ops
        .lookup_user(&oobe.username)
        .map_err(ProvisionError::Runtime)?
    {
        Some(ids) => ids,
        None => ops
            .create_user(&oobe.username, &oobe.full_name, &home_dir)
            .map_err(ProvisionError::Runtime)?,
    };
    ensure_dir_no_symlink_with_parent_check(&home_dir, false, uid, gid, 0o700, ops)?;

    // 2. files-<user> group, <home>/.atrium (0:0 0755), and 5 personal folders (uid:files_gid 2770).
    let files_group = format!("files-{}", oobe.username);
    let files_gid = ensure_group(ops, &files_group)?;
    let atrium_dir = home_dir.join(".atrium");
    ensure_dir_no_symlink(&atrium_dir, 0, 0, 0o755, ops)?;
    for folder in FOLDERS {
        ensure_dir_no_symlink(&home_dir.join(folder), uid, files_gid, 0o2770, ops)?;
    }

    // 3. Optional work_persona: persona group, dirs, folders, and policy.toml.
    let (out_persona, out_colour) = if let Some((wp_name, wp_colour)) = work_persona {
        let pgroup = persona_group(&oobe.username, &wp_name);
        let pgid = ensure_group(ops, &pgroup)?;
        let personas_root = atrium_dir.join("personas");
        ensure_dir_no_symlink(&personas_root, 0, 0, 0o755, ops)?;
        let persona_dir = personas_root.join(&wp_name);
        ensure_dir_no_symlink(&persona_dir, 0, 0, 0o755, ops)?;
        for folder in FOLDERS {
            ensure_dir_no_symlink(&persona_dir.join(folder), uid, pgid, 0o2770, ops)?;
        }

        ensure_base_dir(&cfg.policy_dir)?;
        let user_policy_dir = cfg.policy_dir.join(&oobe.username);
        ensure_dir_no_symlink_with_parent_check(&user_policy_dir, false, 0, 0, 0o700, ops)?;
        let policy_path = user_policy_dir.join("policy.toml");
        let _ = ensure_regular_non_symlink_if_exists(&policy_path)?;
        let policy_tmp = policy_path.with_extension("toml.tmp");
        if let Ok(meta) = fs::symlink_metadata(&policy_tmp) {
            if meta.file_type().is_symlink() {
                return Err(ProvisionError::Config(format!(
                    "refusing symlink policy temp path {}",
                    policy_tmp.display()
                )));
            }
        }

        let mut policy = Policy::load(&policy_path).map_err(|e| match e.kind() {
            io::ErrorKind::Other => ProvisionError::Config(format!(
                "parse {}: {e}",
                policy_path.display()
            )),
            _ => ProvisionError::Runtime(format!("load {}: {e}", policy_path.display())),
        })?;

        if let Some(existing) = policy.personas.get(&wp_name) {
            if existing.colour != wp_colour {
                return Err(ProvisionError::Config(format!(
                    "persona {:?} already exists in {} with colour {:?} (conflicts with {:?})",
                    wp_name,
                    policy_path.display(),
                    existing.colour,
                    wp_colour
                )));
            }
            policy
                .check_personas()
                .map_err(|e| ProvisionError::Config(e.to_string()))?;
        } else {
            policy
                .add_persona(&wp_name, &wp_colour)
                .map_err(ProvisionError::Config)?;
        }

        policy
            .save(&policy_path)
            .map_err(|e| ProvisionError::Runtime(format!("save {}: {e}", policy_path.display())))?;
        ops.chown_path(&policy_path, 0, 0)
            .map_err(ProvisionError::Runtime)?;
        fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
            ProvisionError::Runtime(format!("chmod 0600 {}: {e}", policy_path.display()))
        })?;

        (Some(wp_name), Some(wp_colour))
    } else {
        (None, None)
    };

    // 4. Optional scratch workspace.
    if oobe.enable_scratch_workspace {
        let workspaces_dir = atrium_dir.join("workspaces");
        ensure_dir_no_symlink(&workspaces_dir, 0, files_gid, 0o750, ops)?;
        let scratch_dir = workspaces_dir.join("scratch");
        ensure_dir_no_symlink(&scratch_dir, 0, files_gid, 0o750, ops)?;
        ensure_dir_no_symlink(&scratch_dir.join("work"), uid, files_gid, 0o2770, ops)?;
        let state_dir = scratch_dir.join(".state");
        ensure_dir_no_symlink(&state_dir, 0, 0, 0o700, ops)?;
        ensure_dir_no_symlink(&state_dir.join("root"), 0, 0, 0o755, ops)?;

        let ws_toml = state_dir.join("workspace.toml");
        if ensure_regular_non_symlink_if_exists(&ws_toml)? {
            ops.chown_path(&ws_toml, 0, 0)
                .map_err(ProvisionError::Runtime)?;
            fs::set_permissions(&ws_toml, fs::Permissions::from_mode(0o600)).map_err(|e| {
                ProvisionError::Runtime(format!("chmod 0600 {}: {e}", ws_toml.display()))
            })?;
        } else {
            write_file_atomic_nofollow(
                &state_dir,
                &ws_toml,
                "workspace.toml.tmp",
                SCRATCH_WORKSPACE_TOML.as_bytes(),
                0,
                0,
                0o600,
                ops,
            )?;
        }
    }

    // 5. Optional handoff to _ostiarius.
    let mut handoff_out: Option<PathBuf> = None;
    if let (Some(hdir), Some(huser)) = (&cfg.handoff_dir, &cfg.handoff_user) {
        if let Some((huid, hgid)) = ops.lookup_user(huser).map_err(ProvisionError::Runtime)? {
            ensure_dir_no_symlink_with_parent_check(hdir, false, huid, hgid, 0o700, ops)?;
            let handoff_path = hdir.join("oobe-pending.toml");
            let _ = ensure_regular_non_symlink_if_exists(&handoff_path)?;
            let same_file = same_target_path(&cfg.oobe_file, &handoff_path);

            write_file_atomic_nofollow(
                hdir,
                &handoff_path,
                "oobe-pending.toml.tmp",
                &source_bytes,
                huid,
                hgid,
                0o600,
                ops,
            )?;

            if !same_file {
                remove_oobe_pending(&cfg.oobe_file).map_err(|e| {
                    if e.kind() == io::ErrorKind::InvalidInput {
                        ProvisionError::Config(e.to_string())
                    } else {
                        ProvisionError::Runtime(format!(
                            "unlink original {}: {e}",
                            cfg.oobe_file.display()
                        ))
                    }
                })?;
            }
            handoff_out = Some(handoff_path);
        }
    }

    Ok(ProvisionOutcome {
        user: oobe.username,
        uid,
        files_group,
        work_persona: out_persona,
        work_colour: out_colour,
        scratch: oobe.enable_scratch_workspace,
        handoff: handoff_out,
    })
}
