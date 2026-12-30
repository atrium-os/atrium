//! `peregrinus-manifest` — strict parser and validator for `peregrinus.toml`.
//!
//! Uses `#[serde(deny_unknown_fields)]` on every manifest struct, bounds input
//! size, validates bundle-relative paths (rejecting `..`, `.`, leading `/`,
//! NUL, backslashes, and empty components), and enforces ceilings on `[limits]`
//! and `[display]`.

use serde::{Deserialize, Serialize};

/// Supported `peregrinus.toml` schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Maximum serialized `peregrinus.toml` byte length (64 KiB).
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// Maximum bundle-relative path length in bytes.
pub const MAX_PATH_BYTES: usize = 512;
/// Maximum number of static `args` entries.
pub const MAX_ARGS: usize = 64;
/// Maximum byte length of a single `args` entry.
pub const MAX_ARG_BYTES: usize = 4096;

/// Limits defaults and bounds.
pub const MIN_GUEST_MEM_MIB: u32 = 16;
pub const DEFAULT_GUEST_MEM_MIB: u32 = 512;
pub const MAX_GUEST_MEM_MIB: u32 = 16_384;

pub const MIN_JIT_CACHE_MIB: u32 = 4;
pub const DEFAULT_JIT_CACHE_MIB: u32 = 64;
pub const MAX_JIT_CACHE_MIB: u32 = 2_048;

pub const MIN_THREADS: u32 = 1;
pub const DEFAULT_THREADS: u32 = 64;
pub const MAX_THREADS: u32 = 1_024;

pub const MIN_PROCESSES: u32 = 1;
pub const DEFAULT_PROCESSES: u32 = 1;
pub const MAX_PROCESSES: u32 = 256;

/// Display defaults and bounds.
pub const DEFAULT_LOGICAL_WIDTH: u32 = 1280;
pub const DEFAULT_LOGICAL_HEIGHT: u32 = 720;
pub const MAX_LOGICAL_DIM: u32 = 8192;

/// Target guest ABI / OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    #[serde(rename = "windows-x86_64")]
    WindowsX86_64,
    #[serde(rename = "linux-x86_64")]
    LinuxX86_64,
}

/// Execution mode for the foreign bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Gui,
    Cli,
}

/// Process isolation mode for Peregrinus execution (§7.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IsolationMode {
    #[default]
    InProcess,
    Worker,
}

/// Appearance policy for GUI applications (`docs/spec/peregrinus.md` §12.6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppearancePolicy {
    #[default]
    FollowSystem,
    LightOnly,
}

/// Resource ceilings under `[limits]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default = "default_guest_mem_mib")]
    pub guest_mem_mib: u32,
    #[serde(default = "default_jit_cache_mib")]
    pub jit_cache_mib: u32,
    #[serde(default = "default_max_threads")]
    pub max_threads: u32,
    #[serde(default = "default_max_processes")]
    pub max_processes: u32,
}

const fn default_guest_mem_mib() -> u32 {
    DEFAULT_GUEST_MEM_MIB
}
const fn default_jit_cache_mib() -> u32 {
    DEFAULT_JIT_CACHE_MIB
}
const fn default_max_threads() -> u32 {
    DEFAULT_THREADS
}
const fn default_max_processes() -> u32 {
    DEFAULT_PROCESSES
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            guest_mem_mib: DEFAULT_GUEST_MEM_MIB,
            jit_cache_mib: DEFAULT_JIT_CACHE_MIB,
            max_threads: DEFAULT_THREADS,
            max_processes: DEFAULT_PROCESSES,
        }
    }
}

impl Limits {
    /// Return a copy clamped within `[MIN_*, MAX_*]` bounds.
    pub fn clamped(&self) -> Self {
        Self {
            guest_mem_mib: self
                .guest_mem_mib
                .clamp(MIN_GUEST_MEM_MIB, MAX_GUEST_MEM_MIB),
            jit_cache_mib: self
                .jit_cache_mib
                .clamp(MIN_JIT_CACHE_MIB, MAX_JIT_CACHE_MIB),
            max_threads: self.max_threads.clamp(MIN_THREADS, MAX_THREADS),
            max_processes: self.max_processes.clamp(MIN_PROCESSES, MAX_PROCESSES),
        }
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.guest_mem_mib < MIN_GUEST_MEM_MIB || self.guest_mem_mib > MAX_GUEST_MEM_MIB {
            return Err(ManifestError::LimitOutOfRange {
                field: "limits.guest_mem_mib",
                value: self.guest_mem_mib,
                min: MIN_GUEST_MEM_MIB,
                max: MAX_GUEST_MEM_MIB,
            });
        }
        if self.jit_cache_mib < MIN_JIT_CACHE_MIB || self.jit_cache_mib > MAX_JIT_CACHE_MIB {
            return Err(ManifestError::LimitOutOfRange {
                field: "limits.jit_cache_mib",
                value: self.jit_cache_mib,
                min: MIN_JIT_CACHE_MIB,
                max: MAX_JIT_CACHE_MIB,
            });
        }
        if self.max_threads < MIN_THREADS || self.max_threads > MAX_THREADS {
            return Err(ManifestError::LimitOutOfRange {
                field: "limits.max_threads",
                value: self.max_threads,
                min: MIN_THREADS,
                max: MAX_THREADS,
            });
        }
        if self.max_processes < MIN_PROCESSES || self.max_processes > MAX_PROCESSES {
            return Err(ManifestError::LimitOutOfRange {
                field: "limits.max_processes",
                value: self.max_processes,
                min: MIN_PROCESSES,
                max: MAX_PROCESSES,
            });
        }
        Ok(())
    }
}

/// Display settings under `[display]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Display {
    #[serde(default = "default_logical_width")]
    pub logical_width: u32,
    #[serde(default = "default_logical_height")]
    pub logical_height: u32,
    #[serde(default)]
    pub client_decorations: bool,
    #[serde(default = "default_hidpi_aware")]
    pub hidpi_aware: bool,
}

const fn default_logical_width() -> u32 {
    DEFAULT_LOGICAL_WIDTH
}
const fn default_logical_height() -> u32 {
    DEFAULT_LOGICAL_HEIGHT
}
const fn default_hidpi_aware() -> bool {
    true
}

impl Default for Display {
    fn default() -> Self {
        Self {
            logical_width: DEFAULT_LOGICAL_WIDTH,
            logical_height: DEFAULT_LOGICAL_HEIGHT,
            client_decorations: false,
            hidpi_aware: true,
        }
    }
}

impl Display {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.logical_width == 0 || self.logical_width > MAX_LOGICAL_DIM {
            return Err(ManifestError::LimitOutOfRange {
                field: "display.logical_width",
                value: self.logical_width,
                min: 1,
                max: MAX_LOGICAL_DIM,
            });
        }
        if self.logical_height == 0 || self.logical_height > MAX_LOGICAL_DIM {
            return Err(ManifestError::LimitOutOfRange {
                field: "display.logical_height",
                value: self.logical_height,
                min: 1,
                max: MAX_LOGICAL_DIM,
            });
        }
        Ok(())
    }
}

/// Parsed and validated `peregrinus.toml` manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeregrinusManifest {
    pub schema: u32,
    pub target: Target,
    pub mode: Mode,
    #[serde(default)]
    pub isolation: IsolationMode,
    #[serde(default)]
    pub appearance: AppearancePolicy,
    pub entrypoint: String,
    #[serde(default)]
    pub guest_image: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub display: Display,
}

/// Manifest parse and validation errors.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("manifest exceeds {MAX_MANIFEST_BYTES} bytes")]
    ManifestTooLarge,
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("unsupported schema version {0} (expected {SCHEMA_VERSION})")]
    UnsupportedSchema(u32),
    #[error("invalid relative path in {field}: {reason}")]
    InvalidPath {
        field: &'static str,
        reason: &'static str,
    },
    #[error("invalid args: {0}")]
    InvalidArgs(&'static str),
    #[error("{field} value {value} out of range ({min}..={max})")]
    LimitOutOfRange {
        field: &'static str,
        value: u32,
        min: u32,
        max: u32,
    },
}

impl PeregrinusManifest {
    /// Parse and validate `peregrinus.toml` text.
    pub fn parse(input: &str) -> Result<Self, ManifestError> {
        if input.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::ManifestTooLarge);
        }
        let manifest: Self = toml::from_str(input)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validate all fields against schema, path, argument, limit, and display rules.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema != SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedSchema(self.schema));
        }
        validate_rel_path("entrypoint", &self.entrypoint)?;
        if let Some(ref img) = self.guest_image {
            validate_rel_path("guest_image", img)?;
        }
        if self.args.len() > MAX_ARGS {
            return Err(ManifestError::InvalidArgs("too many args"));
        }
        for arg in &self.args {
            if arg.len() > MAX_ARG_BYTES {
                return Err(ManifestError::InvalidArgs("arg exceeds max length"));
            }
            if arg.contains('\0') {
                return Err(ManifestError::InvalidArgs("NUL byte in arg"));
            }
        }
        self.limits.validate()?;
        self.display.validate()?;
        Ok(())
    }
}

/// Validate a bundle-relative POSIX path (`NO ..`, `NO .`, `NO leading /`, `NO NUL`).
pub fn validate_rel_path(field: &'static str, path: &str) -> Result<(), ManifestError> {
    let b = path.as_bytes();
    if b.is_empty() {
        return Err(ManifestError::InvalidPath {
            field,
            reason: "empty path",
        });
    }
    if b.len() > MAX_PATH_BYTES {
        return Err(ManifestError::InvalidPath {
            field,
            reason: "path exceeds maximum length",
        });
    }
    if b[0] == b'/' {
        return Err(ManifestError::InvalidPath {
            field,
            reason: "leading slash not allowed",
        });
    }
    if b[b.len() - 1] == b'/' {
        return Err(ManifestError::InvalidPath {
            field,
            reason: "trailing slash not allowed",
        });
    }
    // Reject Windows drive prefix like "C:foo"
    if b.get(1) == Some(&b':') {
        return Err(ManifestError::InvalidPath {
            field,
            reason: "drive prefix not allowed",
        });
    }
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i <= b.len() {
        if i == b.len() || b[i] == b'/' {
            let seg = &b[seg_start..i];
            if seg.is_empty() {
                return Err(ManifestError::InvalidPath {
                    field,
                    reason: "empty path segment",
                });
            }
            if seg == b"." || seg == b".." {
                return Err(ManifestError::InvalidPath {
                    field,
                    reason: "'.' and '..' segments not allowed",
                });
            }
            seg_start = i + 1;
        } else {
            let ch = b[i];
            if ch == 0 || ch < 0x20 || ch == 0x7f {
                return Err(ManifestError::InvalidPath {
                    field,
                    reason: "control or NUL byte in path",
                });
            }
            if ch == b'\\' {
                return Err(ManifestError::InvalidPath {
                    field,
                    reason: "backslash not allowed",
                });
            }
        }
        i += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lib_manifest_validate_and_parse_fail_closed() {
        assert!(validate_rel_path("entrypoint", "guest/app.exe").is_ok());
        assert!(validate_rel_path("entrypoint", "../app.exe").is_err());
        assert!(validate_rel_path("entrypoint", "/abs").is_err());
        assert!(validate_rel_path("entrypoint", "C:app.exe").is_err());
        assert!(validate_rel_path("entrypoint", "a//b").is_err());

        let m = PeregrinusManifest::parse(
            "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nisolation = \"worker\"\nentrypoint = \"guest/app.exe\"\n",
        )
        .unwrap();
        assert_eq!(m.isolation, IsolationMode::Worker);
        assert_eq!(m.appearance, AppearancePolicy::FollowSystem);

        assert!(matches!(
            PeregrinusManifest::parse(
                "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nisolation = \"bad\"\nentrypoint = \"guest/app.exe\"\n"
            ),
            Err(ManifestError::Toml(_))
        ));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_validate_rel_path_rejects_traversal_and_controls() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        for i in 0..len {
            kani::assume(buf[i] <= 0x7f);
        }
        // SAFETY: every byte in buf[..len] is <= 0x7f (valid ASCII UTF-8).
        let s = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        if validate_rel_path("entrypoint", s).is_ok() {
            assert!(len >= 1);
            assert!(buf[0] != b'/' && buf[len - 1] != b'/');
            if len >= 2 {
                assert!(buf[1] != b':');
            }
            for i in 0..len {
                let c = buf[i];
                assert!(c >= 0x20 && c != 0x7f && c != b'\\');
            }
        }
        assert!(validate_rel_path("entrypoint", "").is_err());
        assert!(validate_rel_path("entrypoint", ".").is_err());
        assert!(validate_rel_path("entrypoint", "..").is_err());
        assert!(validate_rel_path("entrypoint", "../x").is_err());
        assert!(validate_rel_path("entrypoint", "/abs").is_err());
    }

    #[kani::proof]
    fn prove_limits_clamped_and_display_validate() {
        let l = Limits {
            guest_mem_mib: kani::any(),
            jit_cache_mib: kani::any(),
            max_threads: kani::any(),
            max_processes: kani::any(),
        };
        let c = l.clamped();
        assert!((MIN_GUEST_MEM_MIB..=MAX_GUEST_MEM_MIB).contains(&c.guest_mem_mib));
        assert!((MIN_JIT_CACHE_MIB..=MAX_JIT_CACHE_MIB).contains(&c.jit_cache_mib));
        assert!((MIN_THREADS..=MAX_THREADS).contains(&c.max_threads));
        assert!((MIN_PROCESSES..=MAX_PROCESSES).contains(&c.max_processes));
        // Avoid dropping Result<_, ManifestError> in symbolic loop by checking concrete validation cases.
        assert!(c.guest_mem_mib >= MIN_GUEST_MEM_MIB && c.guest_mem_mib <= MAX_GUEST_MEM_MIB);
        assert!(Limits::default().validate().is_ok());
        assert!(Display::default().validate().is_ok());
        assert!(Display { logical_width: 0, ..Display::default() }.validate().is_err());
        assert!(Display { logical_height: MAX_LOGICAL_DIM + 1, ..Display::default() }.validate().is_err());
    }
}
