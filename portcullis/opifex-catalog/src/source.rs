//! Signed source-build provenance for Opifex catalog releases
//! (`docs/spec/opifex.md` §10.5, `docs/spec/fabrica.md`).
//!
//! Attached as an optional `source` table on [`crate::Release`], covered by the
//! catalog Merkle log and signed tree head. Every field is strictly bounded and
//! validated so hostile or malformed provenance fails closed.

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{hex, is_zero_u64};

/// Maximum byte length for `url` and `vendor_url`.
pub const MAX_URL_LEN: usize = 512;
/// Maximum byte length for `subdir`.
pub const MAX_SUBDIR_LEN: usize = 256;
/// Maximum number of toolchain layer references in `toolchains`.
pub const MAX_TOOLCHAINS: usize = 8;
/// Maximum byte length for a single `<name>@<version>` toolchain reference.
pub const MAX_TOOLCHAIN_LEN: usize = 128;
/// Maximum TOML input size accepted by [`SourceProvenance::parse`].
pub const MAX_PROVENANCE_TOML_BYTES: usize = 8 * 1024;
/// Maximum accepted `source_date_epoch` (2100-01-01T00:00:00Z).
/// Bounded well inside signed 64-bit TOML integers and 32-bit unsigned archive
/// timestamps so canonical TOML serialization never overflows.
pub const MAX_SOURCE_DATE_EPOCH: u64 = 4_102_444_800;
/// Default build backend when `build_kind` is omitted in TOML.
pub const DEFAULT_BUILD_KIND: &str = "cargo";
/// Allowlisted source-build backends.
pub const BUILD_KINDS: [&str; 3] = ["cargo", "cmake", "meson"];

fn default_build_kind() -> String {
    DEFAULT_BUILD_KIND.to_string()
}

/// Pinned source inputs required to reproducibly rebuild a catalog release.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceProvenance {
    /// `https://` Git repository URL (or source tarball URL when `archive_sha256` is set).
    pub url: String,
    /// Full 40-character lowercase hex Git commit hash.
    pub commit: String,
    /// Optional 64-character lowercase hex SHA-256 of the source tarball at `url`
    /// (enables Phase 1 source fetch via jailed `opifex-fetch` without host `git`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub archive_sha256: String,
    /// 64-character lowercase hex SHA-256 of the lockfile at `commit`.
    pub lock_sha256: String,
    /// Ordered list (`1..=8`) of `<name>@<version>` toolchain layer references.
    pub toolchains: Vec<String>,
    /// Allowlisted build backend (`"cargo"`, `"cmake"`, or `"meson"`).
    #[serde(default = "default_build_kind")]
    pub build_kind: String,
    /// Optional safe relative subdirectory inside the repository.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subdir: String,
    /// Optional `https://` URL of a vendored dependency tarball (paired with `vendor_sha256`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vendor_url: String,
    /// Optional 64-character lowercase hex SHA-256 of the vendored tarball (paired with `vendor_url`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vendor_sha256: String,
    /// Optional commit timestamp in Unix seconds (`0` = omitted).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub source_date_epoch: u64,
}

impl SourceProvenance {
    /// Parse and strictly validate a standalone TOML `SourceProvenance`.
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > MAX_PROVENANCE_TOML_BYTES {
            return Err(format!(
                "source: TOML exceeds maximum size of {MAX_PROVENANCE_TOML_BYTES} bytes"
            ));
        }
        let parsed: Self = toml::from_str(text).map_err(|e| format!("source: {e}"))?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validate every provenance invariant, failing closed on any violation.
    pub fn validate(&self) -> Result<(), String> {
        validate_https_url("url", &self.url)?;
        if !is_lower_hex(&self.commit, 40) {
            return Err("source.commit: must be exact 40 lowercase hex characters".into());
        }
        if !self.archive_sha256.is_empty() && !is_lower_hex(&self.archive_sha256, 64) {
            return Err("source.archive_sha256: must be exact 64 lowercase hex characters".into());
        }
        if !is_lower_hex(&self.lock_sha256, 64) {
            return Err("source.lock_sha256: must be exact 64 lowercase hex characters".into());
        }
        validate_toolchains(&self.toolchains)?;
        if !BUILD_KINDS.contains(&self.build_kind.as_str()) {
            return Err(format!(
                "source.build_kind: {:?} is not allowed (expected one of: {})",
                self.build_kind,
                BUILD_KINDS.join(", ")
            ));
        }
        if !self.subdir.is_empty() {
            validate_subdir(&self.subdir)?;
        }
        match (self.vendor_url.is_empty(), self.vendor_sha256.is_empty()) {
            (true, true) => {}
            (false, true) => {
                return Err("source.vendor_url: requires paired vendor_sha256".into());
            }
            (true, false) => {
                return Err("source.vendor_sha256: requires paired vendor_url".into());
            }
            (false, false) => {
                validate_https_url("vendor_url", &self.vendor_url)?;
                if !is_lower_hex(&self.vendor_sha256, 64) {
                    return Err(
                        "source.vendor_sha256: must be exact 64 lowercase hex characters".into(),
                    );
                }
            }
        }
        if self.source_date_epoch > MAX_SOURCE_DATE_EPOCH {
            return Err(format!(
                "source.source_date_epoch: {} exceeds maximum allowed timestamp ({MAX_SOURCE_DATE_EPOCH})",
                self.source_date_epoch
            ));
        }
        Ok(())
    }

    /// Validate and serialize into a deterministic canonical TOML document.
    pub fn canonical_toml(&self) -> Result<String, String> {
        self.validate()?;
        toml::to_string(self).map_err(|e| format!("source: canonical serialize: {e}"))
    }

    /// SHA-256 lowercase hex digest of [`Self::canonical_toml`].
    pub fn digest_hex(&self) -> Result<String, String> {
        let canonical = self.canonical_toml()?;
        Ok(hex(&Sha256::digest(canonical.as_bytes())))
    }
}

fn is_lower_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn validate_https_url(field: &str, url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Err(format!("source.{field}: must not be empty"));
    }
    if url.len() > MAX_URL_LEN {
        return Err(format!(
            "source.{field}: exceeds maximum length of {MAX_URL_LEN} bytes"
        ));
    }
    if !url.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "source.{field}: must contain only printable ASCII without whitespace or control characters"
        ));
    }
    if url.contains('\\') {
        return Err(format!("source.{field}: backslash is forbidden"));
    }
    if url.contains('#') {
        return Err(format!("source.{field}: URL fragment '#' is forbidden"));
    }
    if url
        .bytes()
        .any(|b| matches!(b, b'"' | b'<' | b'>' | b'^' | b'`' | b'{' | b'|' | b'}'))
    {
        return Err(format!(
            "source.{field}: contains forbidden URI character"
        ));
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(format!("source.{field}: must use the https:// scheme"));
    };

    let (authority, suffix) = match rest.find(|c| matches!(c, '/' | '?')) {
        Some(idx) => {
            let auth = rest
                .get(..idx)
                .ok_or_else(|| format!("source.{field}: invalid authority boundary"))?;
            let tail = rest
                .get(idx..)
                .ok_or_else(|| format!("source.{field}: invalid path boundary"))?;
            (auth, tail)
        }
        None => (rest, ""),
    };

    validate_authority(field, authority)?;

    let (path, query) = match suffix.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (suffix, None),
    };

    if !path.is_empty() {
        if path.contains("//") {
            return Err(format!(
                "source.{field}: path must not contain empty '//' segments"
            ));
        }
        for seg in path.trim_start_matches('/').split('/') {
            if !seg.is_empty() {
                validate_url_path_segment(field, seg)?;
            }
        }
    }

    if let Some(q) = query {
        validate_url_percent_encoding(field, q, false)?;
    }

    Ok(())
}

fn validate_authority(field: &str, authority: &str) -> Result<(), String> {
    if authority.is_empty() {
        return Err(format!("source.{field}: missing host"));
    }
    if authority.contains('@') {
        return Err(format!(
            "source.{field}: userinfo '@' in authority is forbidden"
        ));
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, port_part)) = after_bracket.split_once(']') else {
            return Err(format!("source.{field}: unterminated IPv6 host literal"));
        };
        if ipv6.parse::<Ipv6Addr>().is_err() {
            return Err(format!("source.{field}: invalid IPv6 host literal"));
        }
        if !port_part.is_empty() {
            let Some(port_str) = port_part.strip_prefix(':') else {
                return Err(format!(
                    "source.{field}: invalid authority suffix after IPv6 host"
                ));
            };
            validate_port(field, port_str)?;
        }
    } else {
        let (host, port_opt) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        validate_host(field, host)?;
        if let Some(port_str) = port_opt {
            validate_port(field, port_str)?;
        }
    }
    Ok(())
}

fn validate_host(field: &str, host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err(format!("source.{field}: invalid host length"));
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(format!("source.{field}: malformed host"));
    }
    let mut all_numeric = true;
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!("source.{field}: invalid host label"));
        }
        if !label.bytes().all(|b| b.is_ascii_digit()) {
            all_numeric = false;
        }
    }
    if all_numeric && host.parse::<Ipv4Addr>().is_err() {
        return Err(format!("source.{field}: invalid numeric IPv4 host"));
    }
    Ok(())
}

fn validate_port(field: &str, port_str: &str) -> Result<(), String> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("source.{field}: invalid port"));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("source.{field}: port out of range"))?;
    if port == 0 {
        return Err(format!("source.{field}: port must be non-zero"));
    }
    Ok(())
}

fn validate_url_path_segment(field: &str, seg: &str) -> Result<(), String> {
    if seg == "." || seg == ".." {
        return Err(format!(
            "source.{field}: path must not contain '.' or '..' segments"
        ));
    }
    let decoded = validate_url_percent_encoding(field, seg, true)?;
    if decoded.as_slice() == b"." || decoded.as_slice() == b".." {
        return Err(format!(
            "source.{field}: path must not contain '.' or '..' segments"
        ));
    }
    Ok(())
}

fn validate_url_percent_encoding(
    field: &str,
    part: &str,
    forbid_slashes: bool,
) -> Result<Vec<u8>, String> {
    let mut decoded = Vec::with_capacity(part.len());
    let mut bytes = part.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let Some(hi) = bytes.next().and_then(hex_nibble) else {
                return Err(format!("source.{field}: malformed percent-encoding"));
            };
            let Some(lo) = bytes.next().and_then(hex_nibble) else {
                return Err(format!("source.{field}: malformed percent-encoding"));
            };
            let val = (hi << 4) | lo;
            if val < 0x20 || val == 0x7f {
                return Err(format!(
                    "source.{field}: percent-encoded control character is forbidden"
                ));
            }
            if forbid_slashes && (val == b'/' || val == b'\\') {
                return Err(format!(
                    "source.{field}: percent-encoded path separator is forbidden"
                ));
            }
            decoded.push(val);
        } else {
            decoded.push(b);
        }
    }
    Ok(decoded)
}

fn validate_toolchains(toolchains: &[String]) -> Result<(), String> {
    if toolchains.is_empty() {
        return Err("source.toolchains: must list at least one toolchain layer".into());
    }
    if toolchains.len() > MAX_TOOLCHAINS {
        return Err(format!(
            "source.toolchains: at most {MAX_TOOLCHAINS} toolchain layers allowed"
        ));
    }
    let mut seen_refs = HashSet::with_capacity(toolchains.len());
    let mut seen_names = HashSet::with_capacity(toolchains.len());
    for tc in toolchains {
        if tc.is_empty() || tc.len() > MAX_TOOLCHAIN_LEN {
            return Err(format!(
                "source.toolchains: entry length must be 1..={MAX_TOOLCHAIN_LEN} bytes"
            ));
        }
        let Some((name, _version)) = portcullis_toml::layer::parse_ref(tc) else {
            return Err(format!(
                "source.toolchains: invalid layer reference {tc:?} (expected <name>@<version>)"
            ));
        };
        if !seen_refs.insert(tc.as_str()) {
            return Err(format!("source.toolchains: duplicate toolchain {tc:?}"));
        }
        if !seen_names.insert(name) {
            return Err(format!(
                "source.toolchains: duplicate toolchain layer name {name:?}"
            ));
        }
    }
    Ok(())
}

fn validate_subdir(subdir: &str) -> Result<(), String> {
    if subdir.len() > MAX_SUBDIR_LEN {
        return Err(format!(
            "source.subdir: exceeds maximum length of {MAX_SUBDIR_LEN} bytes"
        ));
    }
    if subdir.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("source.subdir: must not contain NUL or control characters".into());
    }
    if subdir.contains('\\') {
        return Err("source.subdir: backslash is forbidden".into());
    }
    if subdir.starts_with('/') {
        return Err("source.subdir: must be a relative path without leading '/'".into());
    }
    if subdir.ends_with('/') {
        return Err("source.subdir: must not end with '/'".into());
    }
    if subdir.contains("//") {
        return Err("source.subdir: must not contain empty '//' segments".into());
    }
    if subdir.starts_with('-') {
        return Err("source.subdir: must not start with '-'".into());
    }
    if !subdir
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b'@'))
    {
        return Err(
            "source.subdir: must contain only safe ASCII relative path characters".into(),
        );
    }
    for seg in subdir.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err("source.subdir: must not contain '.', '..' or empty components".into());
        }
    }
    Ok(())
}
