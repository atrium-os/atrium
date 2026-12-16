//! Strict, bounded parser and cleanup for `/var/db/atrium/oobe-pending.toml`
//! (`docs/spec/conditor.md` §5.5 & §6.2).
//!
//! Matches the exact key-value schema written by `conditord`'s
//! `render_oobe_pending_toml`, refusing symlinks (`O_NOFOLLOW`), oversized files
//! (`> 8 KiB`), unknown keys, and unvalidated tokens.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Default path of the pending first-boot OOBE marker written by `conditord`.
pub const DEFAULT_OOBE_PENDING_PATH: &str = "/var/db/atrium/oobe-pending.toml";
/// Hard upper bound on `oobe-pending.toml` file size (`8 KiB`).
pub const MAX_OOBE_FILE_BYTES: usize = 8192;
const EXPECTED_SCHEMA: u32 = 1;

/// TPM 2.0 security tier detected for this machine (`docs/spec/tpm-boot.md` §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TpmTier {
    /// Tier T: TPM 2.0 + Atrium Secure Boot.
    T,
    /// Tier M: TPM 2.0 measured boot (without Atrium Secure Boot).
    M,
    /// Tier N: No usable TPM 2.0 (or known-bad firmware).
    N,
}

impl TpmTier {
    pub fn short_label(self) -> &'static str {
        match self {
            TpmTier::T => "TPM Tier T",
            TpmTier::M => "TPM Tier M",
            TpmTier::N => "TPM Tier N",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            TpmTier::T => "TPM 2.0 + Secure Boot active — vault seals to target PCRs.",
            TpmTier::M => "TPM 2.0 measured boot active — vault seals to target PCRs.",
            TpmTier::N => {
                "No TPM 2.0 detected — vault is passcode-only. Add a FIDO2 key in Curia."
            }
        }
    }

    pub fn is_tpm_backed(self) -> bool {
        matches!(self, TpmTier::T | TpmTier::M)
    }
}

/// Optional Work persona pre-staged during installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedWorkPersona {
    pub name: String,
    pub color_token: String,
    pub cross_persona_crossing: bool,
}

/// Parsed first-boot OOBE configuration from `/var/db/atrium/oobe-pending.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OobePendingConfig {
    pub username: String,
    pub full_name: String,
    pub hostname: String,
    pub timezone: String,
    pub keymap: String,
    pub use_24h_clock: bool,
    pub enable_scratch_workspace: bool,
    pub gpu_trial_armed: bool,
    pub tpm_tier: TpmTier,
    pub work_persona: Option<StagedWorkPersona>,
}

impl OobePendingConfig {
    /// Clean demonstration config used by `--first-boot --demo` when no file is given.
    pub fn demo() -> Self {
        Self {
            username: "atrium".to_string(),
            full_name: "Atrium User".to_string(),
            hostname: "atrium-workstation".to_string(),
            timezone: "UTC".to_string(),
            keymap: "us".to_string(),
            use_24h_clock: true,
            enable_scratch_workspace: false,
            gpu_trial_armed: false,
            tpm_tier: TpmTier::M,
            work_persona: None,
        }
    }
}

/// Errors returned while reading or parsing `oobe-pending.toml`.
#[derive(Debug)]
pub enum OobeConfigError {
    Io(io::Error),
    Oversized,
    Parse(String),
}

impl core::fmt::Display for OobeConfigError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            OobeConfigError::Io(e) => write!(f, "oobe-pending I/O error: {e}"),
            OobeConfigError::Oversized => {
                write!(f, "oobe-pending.toml exceeds {MAX_OOBE_FILE_BYTES} bytes")
            }
            OobeConfigError::Parse(msg) => write!(f, "malformed oobe-pending.toml: {msg}"),
        }
    }
}

impl std::error::Error for OobeConfigError {}

impl From<io::Error> for OobeConfigError {
    fn from(e: io::Error) -> Self {
        OobeConfigError::Io(e)
    }
}

/// Validate a Unix username against `^[a-z][a-z0-9_-]{0,31}$` (`docs/spec/conditor.md` §6.2).
pub fn is_valid_username(u: &str) -> bool {
    is_valid_username_bytes(u.as_bytes())
}

#[inline]
pub(crate) fn is_valid_username_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > 32 {
        return false;
    }
    if !b[0].is_ascii_lowercase() {
        return false;
    }
    b[1..]
        .iter()
        .all(|&c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Validate a single-label RFC-1123 hostname (`1..=63` ASCII alphanumerics or `-`,
/// without leading or trailing `-`).
pub fn is_valid_hostname_label(s: &str) -> bool {
    is_valid_hostname_bytes(s.as_bytes())
}

#[inline]
pub(crate) fn is_valid_hostname_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > 63 {
        return false;
    }
    if b[0] == b'-' || b[b.len() - 1] == b'-' {
        return false;
    }
    b.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'-')
}

#[inline]
pub(crate) fn checked_oobe_file_cap(meta_len: u64) -> Option<usize> {
    if meta_len > MAX_OOBE_FILE_BYTES as u64 {
        None
    } else {
        Some(meta_len as usize)
    }
}

fn is_safe_ascii_value(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\')
}

fn parse_quoted<'a>(raw: &'a str, key: &str) -> Result<&'a str, OobeConfigError> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| OobeConfigError::Parse(format!("{key} must be a quoted string")))?;
    if inner.bytes().any(|b| b == b'"' || b == b'\\') {
        return Err(OobeConfigError::Parse(format!(
            "{key} contains forbidden quote or backslash"
        )));
    }
    Ok(inner)
}

fn parse_bool(raw: &str, key: &str) -> Result<bool, OobeConfigError> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(OobeConfigError::Parse(format!("{key} must be true or false"))),
    }
}

/// Strictly parse bounded `oobe-pending.toml` bytes (`<= 8 KiB`).
pub fn parse_oobe_pending(bytes: &[u8]) -> Result<OobePendingConfig, OobeConfigError> {
    if bytes.len() > MAX_OOBE_FILE_BYTES {
        return Err(OobeConfigError::Oversized);
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| OobeConfigError::Parse("file is not valid UTF-8".into()))?;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Root,
        WorkPersona,
    }

    let mut section = Section::Root;
    let mut schema: Option<u32> = None;
    let mut username: Option<String> = None;
    let mut full_name: Option<String> = None;
    let mut hostname: Option<String> = None;
    let mut timezone: Option<String> = None;
    let mut keymap: Option<String> = None;
    let mut use_24h_clock = true;
    let mut enable_scratch_workspace = false;
    let mut gpu_trial_armed = false;
    let mut tpm_tier: Option<TpmTier> = None;

    let mut saw_work_section = false;
    let mut wp_name: Option<String> = None;
    let mut wp_color: Option<String> = None;
    let mut wp_crossing = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = line[1..line.len() - 1].trim();
            match sec {
                "work_persona" => {
                    if saw_work_section {
                        return Err(OobeConfigError::Parse(
                            "duplicate [work_persona] section".into(),
                        ));
                    }
                    saw_work_section = true;
                    section = Section::WorkPersona;
                }
                other => {
                    return Err(OobeConfigError::Parse(format!("unknown section [{other}]")));
                }
            }
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            return Err(OobeConfigError::Parse("expected key = value".into()));
        };
        let key = k.trim();
        let val = v.trim();

        match section {
            Section::Root => match key {
                "schema" => {
                    if schema.is_some() {
                        return Err(OobeConfigError::Parse("duplicate schema key".into()));
                    }
                    let n: u32 = val
                        .parse()
                        .map_err(|_| OobeConfigError::Parse("invalid schema integer".into()))?;
                    if n != EXPECTED_SCHEMA {
                        return Err(OobeConfigError::Parse(format!(
                            "unsupported schema version {n}"
                        )));
                    }
                    schema = Some(n);
                }
                "username" => {
                    let u = parse_quoted(val, "username")?;
                    if !is_valid_username(u) {
                        return Err(OobeConfigError::Parse(format!("invalid username {u:?}")));
                    }
                    username = Some(u.to_string());
                }
                "full_name" => {
                    let s = parse_quoted(val, "full_name")?;
                    if !is_safe_ascii_value(s, 128) {
                        return Err(OobeConfigError::Parse("invalid full_name".into()));
                    }
                    full_name = Some(s.to_string());
                }
                "hostname" => {
                    let s = parse_quoted(val, "hostname")?;
                    if !is_valid_hostname_label(s) {
                        return Err(OobeConfigError::Parse("invalid hostname".into()));
                    }
                    hostname = Some(s.to_string());
                }
                "timezone" => {
                    let s = parse_quoted(val, "timezone")?;
                    if !is_safe_ascii_value(s, 64) {
                        return Err(OobeConfigError::Parse("invalid timezone".into()));
                    }
                    timezone = Some(s.to_string());
                }
                "keymap" => {
                    let s = parse_quoted(val, "keymap")?;
                    if !is_safe_ascii_value(s, 32) {
                        return Err(OobeConfigError::Parse("invalid keymap".into()));
                    }
                    keymap = Some(s.to_string());
                }
                "use_24h_clock" => use_24h_clock = parse_bool(val, "use_24h_clock")?,
                "enable_scratch_workspace" => {
                    enable_scratch_workspace = parse_bool(val, "enable_scratch_workspace")?;
                }
                "gpu_trial_armed" => gpu_trial_armed = parse_bool(val, "gpu_trial_armed")?,
                "tpm_tier_detected" => {
                    let s = parse_quoted(val, "tpm_tier_detected")?;
                    tpm_tier = Some(match s {
                        "T" | "TierT" => TpmTier::T,
                        "M" | "TierM" => TpmTier::M,
                        "N" | "TierN" => TpmTier::N,
                        other => {
                            return Err(OobeConfigError::Parse(format!(
                                "invalid tpm_tier_detected {other:?}"
                            )));
                        }
                    });
                }
                other => {
                    return Err(OobeConfigError::Parse(format!("unknown key {other:?}")));
                }
            },
            Section::WorkPersona => match key {
                "name" => {
                    let s = parse_quoted(val, "work_persona.name")?;
                    if !is_safe_ascii_value(s, 32) {
                        return Err(OobeConfigError::Parse("invalid work_persona.name".into()));
                    }
                    wp_name = Some(s.to_string());
                }
                "color_token" => {
                    let s = parse_quoted(val, "work_persona.color_token")?;
                    if !is_safe_ascii_value(s, 32) {
                        return Err(OobeConfigError::Parse(
                            "invalid work_persona.color_token".into(),
                        ));
                    }
                    wp_color = Some(s.to_string());
                }
                "cross_persona_crossing" => {
                    wp_crossing = parse_bool(val, "work_persona.cross_persona_crossing")?;
                }
                other => {
                    return Err(OobeConfigError::Parse(format!(
                        "unknown [work_persona] key {other:?}"
                    )));
                }
            },
        }
    }

    if schema != Some(EXPECTED_SCHEMA) {
        return Err(OobeConfigError::Parse("missing schema = 1".into()));
    }
    let username =
        username.ok_or_else(|| OobeConfigError::Parse("missing username".into()))?;
    let full_name = full_name.unwrap_or_else(|| username.clone());
    let hostname = hostname.unwrap_or_else(|| "atrium".to_string());
    let timezone = timezone.unwrap_or_else(|| "UTC".to_string());
    let keymap = keymap.unwrap_or_else(|| "us".to_string());
    let tpm_tier = tpm_tier.unwrap_or(TpmTier::N);

    let work_persona = if saw_work_section {
        let name = wp_name
            .ok_or_else(|| OobeConfigError::Parse("[work_persona] missing name".into()))?;
        let color_token = wp_color.unwrap_or_else(|| "slate".to_string());
        Some(StagedWorkPersona {
            name,
            color_token,
            cross_persona_crossing: wp_crossing,
        })
    } else {
        None
    };

    Ok(OobePendingConfig {
        username,
        full_name,
        hostname,
        timezone,
        keymap,
        use_24h_clock,
        enable_scratch_workspace,
        gpu_trial_armed,
        tpm_tier,
        work_persona,
    })
}

/// Strictly read and parse `oobe-pending.toml` (`O_NOFOLLOW`, regular file, `<= 8 KiB`).
pub fn read_oobe_pending(path: &Path) -> Result<OobePendingConfig, OobeConfigError> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(OobeConfigError::Parse(
            "oobe-pending path is not a regular file".into(),
        ));
    }
    let cap = checked_oobe_file_cap(meta.len()).ok_or(OobeConfigError::Oversized)?;
    let mut buf = Vec::with_capacity(cap);
    f.take(MAX_OOBE_FILE_BYTES as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_OOBE_FILE_BYTES {
        return Err(OobeConfigError::Oversized);
    }
    parse_oobe_pending(&buf)
}

/// Remove the pending OOBE marker file on completion (refusing symlinks; `NotFound` is OK).
pub fn remove_oobe_pending(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to remove symlink oobe-pending path",
                ));
            }
            std::fs::remove_file(path)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod w19_tests {
    use super::*;

    #[test]
    fn oobe_hostname_and_username_enforce_strict_syntax() {
        assert!(is_valid_hostname_label("atrium-workstation"));
        assert!(!is_valid_hostname_label(""));
        assert!(!is_valid_hostname_label("-bad"));
        assert!(!is_valid_hostname_label("bad-"));
        assert!(!is_valid_hostname_label("bad host"));
        assert!(!is_valid_hostname_label("bad/host"));
        assert!(!is_valid_hostname_label(&"a".repeat(64)));

        let bad_cfg = b"schema = 1\nusername = \"alice\"\nhostname = \"bad host\"\n";
        assert!(parse_oobe_pending(bad_cfg).is_err());

        let ok_cfg = b"schema = 1\nusername = \"alice\"\nhostname = \"atrium-01\"\n";
        assert_eq!(parse_oobe_pending(ok_cfg).unwrap().hostname, "atrium-01");
        assert_eq!(checked_oobe_file_cap(MAX_OOBE_FILE_BYTES as u64 + 1), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_oobe_hostname_rejects_bad_boundaries() {
        let arr: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 4);
        if is_valid_hostname_bytes(&arr[..len]) {
            assert!(len > 0 && len <= 63);
            assert!(arr[0] != b'-' && arr[len - 1] != b'-');
            for i in 0..len {
                assert!(arr[i].is_ascii_alphanumeric() || arr[i] == b'-');
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_oobe_username_starts_lowercase() {
        let arr: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 4);
        if is_valid_username_bytes(&arr[..len]) {
            assert!(len > 0 && len <= 32);
            assert!(arr[0].is_ascii_lowercase());
        }
    }

    #[kani::proof]
    fn verify_oobe_file_cap_bounded() {
        let meta_len: u64 = kani::any();
        match checked_oobe_file_cap(meta_len) {
            None => { assert!(meta_len > MAX_OOBE_FILE_BYTES as u64); }
            Some(cap) => { assert!(cap <= MAX_OOBE_FILE_BYTES); }
        }
    }
}
