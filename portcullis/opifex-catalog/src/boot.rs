//! Signed Atrium boot manifest (`docs/spec/tpm-boot.md` §5.1, §5.2, §6.2).
//!
//! One canonical line-based manifest per OS release listing the kernel and
//! kernel module SHA-256 digests and a bounded loader tunable allowlist. The
//! loader measures its exact canonical bytes once into PCR 9 (`pcr9_digest`)
//! and verifies its signature against a `"boot"` key in `root.toml`.

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{hex, key_id, sign, unhex32, verify, Hash, Root, Scope};

pub const BOOT_MANIFEST_MAGIC: &str = "atrium-boot-manifest/1";
pub const MAX_BOOT_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_RELEASE_LEN: usize = 128;
pub const MAX_BOOT_FILES: usize = 128;
pub const MAX_BOOT_PATH_LEN: usize = 256;
pub const MAX_ALLOWED_TUNABLES: usize = 32;
pub const MAX_TUNABLE_NAME_LEN: usize = 64;
pub const MAX_TUNABLE_VALUE_LEN: usize = 256;
pub const MAX_SIG_LINE_BYTES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootFile {
    pub path: String,
    pub sha256: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootManifest {
    pub release: String,
    pub files: Vec<BootFile>,
    pub allowed_tunables: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedBootManifest {
    pub manifest: BootManifest,
    pub raw: String,
    pub signer: String,
    pub sig_b64: String,
}

/// Returns `true` for loader tunables that are unconditionally refused
/// (`tpm-boot.md` §5.2: no `boot_single`, no `kern.securelevel` lowering,
/// no extra modules or alternate init/kernel overrides).
pub fn is_forbidden_tunable(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "boot_single"
            | "boot.single"
            | "kern.securelevel"
            | "kernel"
            | "kernel_options"
            | "kernelname"
            | "bootfile"
            | "module_path"
            | "module_blacklist"
            | "loader_conf_files"
            | "loader_conf_dirs"
            | "local_loader_conf_files"
            | "nextboot_enable"
            | "nextboot_conf"
            | "currdev"
            | "rootdev"
            | "loaddev"
            | "init_path"
            | "init_script"
            | "init_shell"
            | "init_chroot"
            | "boot_ddb"
            | "boot_gdb"
            | "boot_kmdb"
            | "ddb"
            | "security"
            | "vfs.root.mountfrom"
            | "vfs.root.mountfrom.options"
    ) {
        return true;
    }
    if lower.starts_with("kern.securelevel.")
        || lower.starts_with("ddb.")
        || lower.starts_with("debug.")
        || lower.starts_with("security.")
    {
        return true;
    }
    matches_module_directive(&lower)
}

fn matches_module_directive(lower: &str) -> bool {
    ["_load", "_name", "_type", "_flags", "_before", "_after", "_error"]
        .iter()
        .any(|sfx| lower.ends_with(sfx))
}

fn release_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_RELEASE_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

fn boot_path_ok(p: &str) -> bool {
    if !p.starts_with("/boot/")
        || p.len() <= "/boot/".len()
        || p.len() > MAX_BOOT_PATH_LEN
        || p.contains("//")
        || p.ends_with('/')
        || !p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        return false;
    }
    p[1..]
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn is_kernel_path(p: &str) -> bool {
    p.starts_with("/boot/") && p.ends_with("/kernel")
}

fn tunable_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TUNABLE_NAME_LEN
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl BootManifest {
    /// Construct and validate a canonical boot manifest (sorting files and allowlisted tunables).
    pub fn new(
        release: impl Into<String>,
        mut files: Vec<BootFile>,
        mut allowed_tunables: Vec<String>,
    ) -> Result<Self, String> {
        let release = release.into();
        if !release_ok(&release) {
            return Err("boot manifest: invalid release string".into());
        }
        if files.is_empty() || files.len() > MAX_BOOT_FILES {
            return Err("boot manifest: file list empty or exceeds bound".into());
        }
        for f in &files {
            if !boot_path_ok(&f.path) {
                return Err(format!("boot manifest: invalid file path {:?}", f.path));
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for pair in files.windows(2) {
            if pair[0].path == pair[1].path {
                return Err(format!("boot manifest: duplicate file {:?}", pair[0].path));
            }
        }
        if !files.iter().any(|f| is_kernel_path(&f.path)) {
            return Err("boot manifest: missing kernel entry".into());
        }

        if allowed_tunables.len() > MAX_ALLOWED_TUNABLES {
            return Err("boot manifest: tunable allowlist exceeds bound".into());
        }
        for t in &allowed_tunables {
            if !tunable_name_ok(t) {
                return Err(format!("boot manifest: invalid tunable name {t:?}"));
            }
            if is_forbidden_tunable(t) {
                return Err(format!("boot manifest: forbidden tunable {t:?}"));
            }
        }
        allowed_tunables.sort();
        for pair in allowed_tunables.windows(2) {
            if pair[0] == pair[1] {
                return Err(format!("boot manifest: duplicate tunable {:?}", pair[0]));
            }
        }

        let m = Self {
            release,
            files,
            allowed_tunables,
        };
        if m.canonical_text().len() > MAX_BOOT_MANIFEST_BYTES {
            return Err("boot manifest: exceeds size bound".into());
        }
        Ok(m)
    }

    /// Canonical line-based encoding measured once into PCR 9 and signed by the `"boot"` key.
    pub fn canonical_text(&self) -> String {
        let mut out = format!("{BOOT_MANIFEST_MAGIC}\nrelease {}\n", self.release);
        for f in &self.files {
            out.push_str(&format!("file {} {}\n", f.path, hex(&f.sha256)));
        }
        for t in &self.allowed_tunables {
            out.push_str(&format!("allow-tunable {t}\n"));
        }
        out
    }

    /// Parse and strictly validate a canonical boot manifest.
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > MAX_BOOT_MANIFEST_BYTES {
            return Err("boot manifest: exceeds size bound".into());
        }
        if !text.ends_with('\n') || text.contains('\r') || text.contains('\0') {
            return Err("boot manifest: not canonical LF-terminated text".into());
        }
        let mut lines = text.lines();
        if lines.next() != Some(BOOT_MANIFEST_MAGIC) {
            return Err("boot manifest: bad magic".into());
        }
        let rel_line = lines.next().ok_or("boot manifest: missing release")?;
        let release = rel_line
            .strip_prefix("release ")
            .ok_or("boot manifest: expected release line")?
            .to_string();

        let mut files = Vec::new();
        let mut allowed_tunables = Vec::new();
        let mut seen_tunable = false;

        for line in lines {
            if let Some(rest) = line.strip_prefix("file ") {
                if seen_tunable {
                    return Err("boot manifest: file entry after allow-tunable".into());
                }
                if files.len() >= MAX_BOOT_FILES {
                    return Err("boot manifest: too many files".into());
                }
                let mut parts = rest.split(' ');
                let (Some(path), Some(digest_hex), None) = (parts.next(), parts.next(), parts.next())
                else {
                    return Err("boot manifest: malformed file line".into());
                };
                if !digest_hex
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err("boot manifest: file digest must be lowercase hex".into());
                }
                let sha256 = unhex32(digest_hex).ok_or("boot manifest: bad sha256 hex")?;
                files.push(BootFile {
                    path: path.to_string(),
                    sha256,
                });
            } else if let Some(name) = line.strip_prefix("allow-tunable ") {
                seen_tunable = true;
                if allowed_tunables.len() >= MAX_ALLOWED_TUNABLES {
                    return Err("boot manifest: too many allowed tunables".into());
                }
                allowed_tunables.push(name.to_string());
            } else {
                return Err("boot manifest: unknown or malformed line".into());
            }
        }

        // Preserve exact ordering check (canonical form forbids unsorted input).
        for pair in files.windows(2) {
            if pair[0].path >= pair[1].path {
                return Err("boot manifest: files not strictly sorted".into());
            }
        }
        for pair in allowed_tunables.windows(2) {
            if pair[0] >= pair[1] {
                return Err("boot manifest: tunables not strictly sorted".into());
            }
        }

        let m = Self::new(release, files, allowed_tunables)?;
        if m.canonical_text() != text {
            return Err("boot manifest: not in canonical form".into());
        }
        Ok(m)
    }

    /// SHA-256 digest of the canonical manifest bytes (input to `TPM2_PCR_Extend(PCR 9, ...)`).
    pub fn pcr9_digest(&self) -> Hash {
        Sha256::digest(self.canonical_text().as_bytes()).into()
    }

    /// Expected PCR 9 register value after extending a zeroed PCR 9 with `pcr9_digest()`.
    pub fn expected_pcr9(&self) -> Hash {
        let mut h = Sha256::new();
        h.update([0u8; 32]);
        h.update(self.pcr9_digest());
        h.finalize().into()
    }

    /// Verify a loaded kernel or module against the signed manifest.
    pub fn check_file(&self, path: &str, actual_sha256: &Hash) -> Result<(), String> {
        let Some(entry) = self.files.iter().find(|f| f.path == path) else {
            return Err(format!("boot manifest: unlisted boot file {path:?}"));
        };
        if &entry.sha256 != actual_sha256 {
            return Err(format!("boot manifest: sha256 mismatch for {path:?}"));
        }
        Ok(())
    }

    /// Verify a loader tunable name and value against the allowlist and explicit refusals.
    pub fn check_tunable(&self, name: &str, value: &str) -> Result<(), String> {
        if !tunable_name_ok(name) {
            return Err(format!("boot manifest: invalid tunable name {name:?}"));
        }
        if is_forbidden_tunable(name) {
            return Err(format!("boot manifest: forbidden tunable {name:?}"));
        }
        if !self.allowed_tunables.iter().any(|t| t == name) {
            return Err(format!("boot manifest: unlisted tunable {name:?}"));
        }
        if value.len() > MAX_TUNABLE_VALUE_LEN
            || value.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(format!("boot manifest: invalid value for tunable {name:?}"));
        }
        Ok(())
    }

    /// Sign the canonical manifest using a `"boot"` private key PEM (or token key ref).
    pub fn sign(&self, key_pem: &str, pub_pem: &str) -> Result<SignedBootManifest, String> {
        let raw = self.canonical_text();
        let signer = key_id(pub_pem)?;
        let sig_b64 = sign(raw.as_bytes(), key_pem)?;
        Ok(SignedBootManifest {
            manifest: self.clone(),
            raw,
            signer,
            sig_b64,
        })
    }
}

impl SignedBootManifest {
    /// Format the companion signature line (`<key_id> <base64_sig>\n`).
    pub fn sig_line(&self) -> String {
        format!("{} {}\n", self.signer, self.sig_b64)
    }

    /// Parse `manifest_text` + `sig_line` and verify against a `"boot"` key in `root`.
    pub fn parse_and_verify(
        manifest_text: &str,
        sig_line: &str,
        root: &Root,
    ) -> Result<Self, String> {
        if sig_line.len() > MAX_SIG_LINE_BYTES {
            return Err("boot manifest: signature line exceeds bound".into());
        }
        let manifest = BootManifest::parse(manifest_text)?;
        let mut parts = sig_line.split_whitespace();
        let (Some(signer), Some(sig_b64), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err("boot manifest: missing or malformed signature".into());
        };
        if unhex32(signer).is_none() {
            return Err("boot manifest: invalid signer key id".into());
        }
        let signed = Self {
            manifest,
            raw: manifest_text.to_string(),
            signer: signer.to_string(),
            sig_b64: sig_b64.to_string(),
        };
        signed.verify_with_root(root)?;
        Ok(signed)
    }

    /// Verify this signed manifest against a `"boot"` key in `root`.
    pub fn verify_with_root(&self, root: &Root) -> Result<(), String> {
        if self.manifest.canonical_text() != self.raw {
            return Err("boot manifest: raw bytes not canonical".into());
        }
        let key = root
            .key(&self.signer)
            .ok_or("boot manifest: signer not in root.toml")?;
        if !key.roles.iter().any(|r| r == "boot") {
            return Err("boot manifest: signer does not have the boot role".into());
        }
        if !verify(self.raw.as_bytes(), &self.sig_b64, &key.pem) {
            return Err("boot manifest: bad signature".into());
        }
        Ok(())
    }
}

// ── kind = "klp" boot-key-scoped live-patch catalog metadata ────────────────

pub const KLP_KIND: &str = "klp";
pub const KLP_SIG_MAGIC: &[u8; 16] = b"atrium-klp-sig/1";
pub const KLP_SIG_DOMAIN: &[u8; 17] = b"atrium-klp-sig/1\0";
pub const KLP_SIG_ENVELOPE_BYTES: usize = 320;
pub const KLP_SIG_HEADER_SIGNED_END: usize = 238;
pub const MAX_KLP_SIG_BYTES: usize = 4096;
pub const MAX_KLP_ID_LEN: usize = 64;
pub const MAX_KLP_ARCH_LEN: usize = 32;
pub const MAX_KLP_TARGET_NAME_LEN: usize = 64;
pub const KLP_BUILD_ID_SHA1_LEN: usize = 20;
pub const KLP_BUILD_ID_SHA256_LEN: usize = 32;
pub const MAX_KLP_ARCHIVE_BYTES: u64 = 16 * 1024 * 1024;
pub const KLP_ARCHIVE_OVERHEAD_BYTES: u64 = 64 * 1024;
pub const MAX_KLP_PACKED_ARCHIVE_BYTES: u64 = MAX_KLP_ARCHIVE_BYTES + KLP_ARCHIVE_OVERHEAD_BYTES;
pub const KLP_ARCHES: [&str; 2] = ["aarch64", "amd64"];
pub const MAX_KLP_URLS: usize = 16;
pub const MAX_KLP_URL_LEN: usize = 512;

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// Catalog entry metadata for a bootless kernel/kmod live update (`kind = "klp"`).
///
/// Strictly scoped to `"boot"` keys in `root.toml`; `"platform"` keys and
/// third-party `"publisher"` keys are unconditionally refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KlpCatalogEntry {
    pub kind: String,
    pub id: String,
    pub arch: String,
    pub target_name: String,
    pub target_build_id: String,
    pub patch_epoch: u64,
    pub payload_sha256: String,
    pub payload_size: u64,
    pub signer: String,
    /// Base64-encoded canonical 320-byte `atrium-klp-sig/1` signed envelope.
    pub sig: String,
    #[serde(default)]
    pub urls: Vec<String>,
    /// Must remain empty: third-party publisher keys cannot issue `klp` entries.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publisher: String,
    /// `.insula` archive SHA-256 (lowercase hex) and size when published in the catalog.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub archive_sha256: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub archive_size: u64,
    /// `sha256:<hex>` of `content.index` inside the `.insula` archive.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
}

/// Parsed canonical 320-byte `atrium-klp-sig/1` envelope fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KlpEnvelopeMeta {
    pub patch_epoch: u64,
    pub target_name: String,
    pub target_build_id: String,
    pub payload_sha256: String,
    pub payload_size: u64,
    pub signer: String,
    pub sig_b64: String,
}

fn klp_ident_ok(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn decode_lower_hex_build_id(s: &str) -> Result<Vec<u8>, String> {
    let expected_bytes = match s.len() {
        40 => KLP_BUILD_ID_SHA1_LEN,
        64 => KLP_BUILD_ID_SHA256_LEN,
        _ => {
            return Err(format!(
                "klp catalog entry: target_build_id must be 40 or 64 hex chars, got {}",
                s.len()
            ));
        }
    };
    if !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("klp catalog entry: target_build_id must be lowercase hex".into());
    }
    let mut out = Vec::with_capacity(expected_bytes);
    for i in 0..expected_bytes {
        let byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
            .map_err(|_| "klp catalog entry: invalid target_build_id hex".to_string())?;
        out.push(byte);
    }
    Ok(out)
}

fn lower_hex32(s: &str, field: &str) -> Result<Hash, String> {
    if s.len() != 64 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!("klp catalog entry: {field} must be 64 lowercase hex chars"));
    }
    unhex32(s).ok_or_else(|| format!("klp catalog entry: invalid {field} hex"))
}

fn parse_raw_klp_envelope(raw: &[u8]) -> Result<([u8; KLP_SIG_ENVELOPE_BYTES], KlpEnvelopeMeta), String> {
    if raw.len() != KLP_SIG_ENVELOPE_BYTES {
        return Err(format!(
            "klp catalog entry: envelope must be {KLP_SIG_ENVELOPE_BYTES} bytes, got {}",
            raw.len()
        ));
    }
    let env: [u8; KLP_SIG_ENVELOPE_BYTES] = raw.try_into().unwrap();
    if &env[0..16] != KLP_SIG_MAGIC {
        return Err("klp catalog entry: bad envelope magic".into());
    }
    if u32::from_be_bytes(env[16..20].try_into().unwrap()) != 1 {
        return Err("klp catalog entry: bad envelope version".into());
    }
    if u32::from_be_bytes(env[20..24].try_into().unwrap()) != 1 {
        return Err("klp catalog entry: envelope kind must be KLP (1)".into());
    }
    let patch_epoch = u64::from_be_bytes(env[24..32].try_into().unwrap());
    if patch_epoch == 0 {
        return Err("klp catalog entry: patch_epoch must be >= 1".into());
    }

    let tname_len = u16::from_be_bytes(env[32..34].try_into().unwrap()) as usize;
    if tname_len == 0 || tname_len > MAX_KLP_TARGET_NAME_LEN {
        return Err("klp catalog entry: invalid envelope target_name_len".into());
    }
    let target_name = std::str::from_utf8(&env[34..34 + tname_len])
        .map_err(|_| "klp catalog entry: invalid envelope target_name UTF-8".to_string())?
        .to_string();
    if !klp_ident_ok(&target_name, MAX_KLP_TARGET_NAME_LEN)
        || !env[34 + tname_len..98].iter().all(|&b| b == 0)
    {
        return Err("klp catalog entry: invalid envelope target_name or non-zero padding".into());
    }

    let bid_len = u16::from_be_bytes(env[98..100].try_into().unwrap()) as usize;
    if bid_len != KLP_BUILD_ID_SHA1_LEN && bid_len != KLP_BUILD_ID_SHA256_LEN {
        return Err("klp catalog entry: invalid envelope target_build_id_len".into());
    }
    if !env[100 + bid_len..132].iter().all(|&b| b == 0) {
        return Err("klp catalog entry: non-zero envelope target_build_id padding".into());
    }
    let target_build_id = hex(&env[100..100 + bid_len]);

    let payload_size = u64::from_be_bytes(env[132..140].try_into().unwrap());
    if payload_size == 0 || payload_size > MAX_KLP_ARCHIVE_BYTES {
        return Err("klp catalog entry: envelope payload_len out of bounds".into());
    }
    let payload_sha256 = hex(&env[140..172]);

    let kid_len = u16::from_be_bytes(env[172..174].try_into().unwrap()) as usize;
    if kid_len == 0 || kid_len > 64 {
        return Err("klp catalog entry: invalid envelope key_id_len".into());
    }
    let signer = std::str::from_utf8(&env[174..174 + kid_len])
        .map_err(|_| "klp catalog entry: invalid envelope key_id UTF-8".to_string())?
        .to_string();
    if lower_hex32(&signer, "signer").is_err()
        || !env[174 + kid_len..238].iter().all(|&b| b == 0)
    {
        return Err("klp catalog entry: invalid envelope key_id or non-zero padding".into());
    }

    let sig_len = u16::from_be_bytes(env[238..240].try_into().unwrap()) as usize;
    if sig_len == 0 || sig_len > 80 || !env[240 + sig_len..320].iter().all(|&b| b == 0) {
        return Err("klp catalog entry: invalid envelope sig_der_len or non-zero padding".into());
    }

    Ok((
        env,
        KlpEnvelopeMeta {
            patch_epoch,
            target_name,
            target_build_id,
            payload_sha256,
            payload_size,
            signer,
            sig_b64: base64::engine::general_purpose::STANDARD.encode(env),
        },
    ))
}

fn verify_envelope_boot_sig(
    env: &[u8; KLP_SIG_ENVELOPE_BYTES],
    signer: &str,
    root: &Root,
) -> Result<(), String> {
    let key = root
        .key(signer)
        .ok_or("klp catalog entry: signer not in root.toml")?;
    if key.roles.iter().any(|r| r == "platform") {
        return Err(
            "klp catalog entry: platform keys are not permitted to sign klp updates".into(),
        );
    }
    if key.roles.as_slice() != ["boot"] {
        return Err("klp catalog entry: signer does not have the boot role".into());
    }
    let sig_len = u16::from_be_bytes(env[238..240].try_into().unwrap()) as usize;
    let sig_der = env
        .get(240..240 + sig_len)
        .ok_or("klp catalog entry: invalid sig_der_len")?;
    let mut msg = Vec::with_capacity(KLP_SIG_DOMAIN.len() + KLP_SIG_HEADER_SIGNED_END);
    msg.extend_from_slice(KLP_SIG_DOMAIN);
    msg.extend_from_slice(&env[..KLP_SIG_HEADER_SIGNED_END]);
    portcullis_sig::verify_one(&msg, sig_der, &key.pem)
        .map_err(|_| "klp catalog entry: bad boot key signature".to_string())
}

/// Parse a raw 320-byte `atrium-klp-sig/1` `.sig` file, verify its payload
/// length and SHA-256 against `elf_bytes`, and verify its ECDSA P-256
/// signature exclusively against a `"boot"` key in `root`.
pub fn verify_klp_artifact(
    elf_bytes: &[u8],
    sig_bytes: &[u8],
    root: &Root,
) -> Result<KlpEnvelopeMeta, String> {
    if elf_bytes.is_empty() || elf_bytes.len() as u64 > MAX_KLP_ARCHIVE_BYTES {
        return Err("klp artifact: .klp.ko size out of bounds".into());
    }
    if sig_bytes.len() > MAX_KLP_SIG_BYTES {
        return Err("klp artifact: .sig exceeds bound".into());
    }
    let (env, meta) = parse_raw_klp_envelope(sig_bytes)?;
    if elf_bytes.len() as u64 != meta.payload_size {
        return Err("klp artifact: .klp.ko length differs from envelope".into());
    }
    let actual_sha: Hash = Sha256::digest(elf_bytes).into();
    if hex(&actual_sha) != meta.payload_sha256 {
        return Err("klp artifact: .klp.ko sha256 differs from envelope".into());
    }
    verify_envelope_boot_sig(&env, &meta.signer, root)?;
    Ok(meta)
}

impl KlpCatalogEntry {
    /// Parse a TOML `kind = "klp"` catalog entry and validate all bounds.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let entry: Self =
            toml::from_str(text).map_err(|e| format!("klp catalog entry: {e}"))?;
        entry.validate()?;
        Ok(entry)
    }

    /// Return the decoded 20-byte SHA-1 or 32-byte SHA-256 `target_build_id`.
    pub fn decoded_build_id(&self) -> Result<Vec<u8>, String> {
        decode_lower_hex_build_id(&self.target_build_id)
    }

    /// Return the decoded 320-byte `atrium-klp-sig/1` envelope after validating
    /// field consistency.
    pub fn decode_and_check_envelope(&self) -> Result<[u8; KLP_SIG_ENVELOPE_BYTES], String> {
        if self.sig.trim().len() > MAX_KLP_SIG_BYTES * 2 {
            return Err("klp catalog entry: signature exceeds bound".into());
        }
        let raw = base64::engine::general_purpose::STANDARD
            .decode(self.sig.trim())
            .map_err(|_| "klp catalog entry: bad base64 envelope".to_string())?;
        let (env, meta) = parse_raw_klp_envelope(&raw)?;
        if meta.patch_epoch != self.patch_epoch {
            return Err("klp catalog entry: envelope patch_epoch mismatch".into());
        }
        if meta.target_name != self.target_name {
            return Err("klp catalog entry: envelope target_name mismatch".into());
        }
        if meta.target_build_id != self.target_build_id {
            return Err("klp catalog entry: envelope target_build_id mismatch".into());
        }
        if meta.payload_size != self.payload_size {
            return Err("klp catalog entry: envelope payload_len mismatch".into());
        }
        if meta.payload_sha256 != self.payload_sha256 {
            return Err("klp catalog entry: envelope payload_sha256 mismatch".into());
        }
        if meta.signer != self.signer {
            return Err("klp catalog entry: envelope key_id mismatch".into());
        }
        Ok(env)
    }

    /// Attach `.insula` archive metadata (`archive_sha256`, `archive_size`, `content`)
    /// and re-validate.
    pub fn with_archive(
        mut self,
        archive_sha256: impl Into<String>,
        archive_size: u64,
        content: impl Into<String>,
    ) -> Result<Self, String> {
        self.archive_sha256 = archive_sha256.into();
        self.archive_size = archive_size;
        self.content = content.into();
        self.require_archive()?;
        self.validate()?;
        Ok(self)
    }
}

pub fn validate_https_urls(
    urls: &[String],
    max_urls: usize,
    max_len: usize,
    what: &str,
) -> Result<(), String> {
    if urls.is_empty() || urls.len() > max_urls {
        return Err(format!("{what}: urls empty or exceeds bound ({max_urls})"));
    }
    for url in urls {
        let host = url
            .strip_prefix("https://")
            .map(|r| r.split('/').next().unwrap_or(""))
            .unwrap_or("");
        if url.len() > max_len
            || host.is_empty()
            || host.contains('@')
            || !url.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(format!("{what}: invalid url (must be bounded https://)"));
        }
    }
    Ok(())
}

/// Shared validator for optional CAS index + mirror URL tuples (`Release` and `OsCatalogEntry`).
/// Returns `Ok(true)` when CAS metadata is present and valid, `Ok(false)` when completely absent.
pub fn validate_optional_cas_refs(
    cas_index_sha256: &str,
    cas_index_size: u64,
    cas_urls: &[String],
    what: &str,
) -> Result<bool, String> {
    let has_any = !cas_index_sha256.is_empty() || cas_index_size != 0 || !cas_urls.is_empty();
    if !has_any {
        return Ok(false);
    }
    if crate::unhex32_lower(cas_index_sha256).is_none()
        || cas_index_size == 0
        || cas_index_size > crate::cas::MAX_CAS_INDEX_BYTES as u64
    {
        return Err(format!("{what}: invalid cas_index_sha256 or cas_index_size"));
    }
    validate_https_urls(cas_urls, MAX_KLP_URLS, 2048, what)?;
    Ok(true)
}

impl KlpCatalogEntry {
    /// Require that `.insula` archive digest and size are present and bounded.
    pub fn require_archive(&self) -> Result<(), String> {
        if self.archive_sha256.is_empty() || self.archive_size == 0 {
            return Err(format!(
                "klp catalog entry {}: missing archive_sha256 or archive_size",
                self.id
            ));
        }
        let _ = lower_hex32(&self.archive_sha256, "archive_sha256")?;
        if self.archive_size > MAX_KLP_PACKED_ARCHIVE_BYTES {
            return Err(format!(
                "klp catalog entry {}: archive_size {} exceeds bound",
                self.id, self.archive_size
            ));
        }
        if !self.content.is_empty() {
            let hex_part = self
                .content
                .strip_prefix("sha256:")
                .ok_or("klp catalog entry: content must start with sha256:")?;
            let _ = lower_hex32(hex_part, "content")?;
        }
        Ok(())
    }

    /// Validate metadata fields, bounds, and canonical `atrium-klp-sig/1` envelope consistency.
    pub fn validate(&self) -> Result<(), String> {
        if self.kind != KLP_KIND {
            return Err(format!(
                "klp catalog entry: kind must be {:?}, got {:?}",
                KLP_KIND, self.kind
            ));
        }
        if !self.publisher.is_empty() {
            return Err(
                "klp catalog entry: third-party publisher keys are forbidden for klp".into(),
            );
        }
        if !klp_ident_ok(&self.id, MAX_KLP_ID_LEN) || self.id.starts_with("dev.") {
            return Err("klp catalog entry: invalid id".into());
        }
        if !KLP_ARCHES.contains(&self.arch.as_str()) {
            return Err(format!(
                "klp catalog entry: arch must be aarch64 or amd64, got {:?}",
                self.arch
            ));
        }
        if !klp_ident_ok(&self.target_name, MAX_KLP_TARGET_NAME_LEN) {
            return Err("klp catalog entry: invalid target_name".into());
        }
        let _ = decode_lower_hex_build_id(&self.target_build_id)?;
        if self.patch_epoch == 0 {
            return Err("klp catalog entry: patch_epoch must be >= 1".into());
        }
        let _ = lower_hex32(&self.payload_sha256, "payload_sha256")?;
        if self.payload_size == 0 || self.payload_size > MAX_KLP_ARCHIVE_BYTES {
            return Err("klp catalog entry: payload_size out of bounds".into());
        }
        let _ = lower_hex32(&self.signer, "signer")?;
        if !self.archive_sha256.is_empty() || self.archive_size != 0 {
            let _ = lower_hex32(&self.archive_sha256, "archive_sha256")?;
            if self.archive_size == 0 || self.archive_size > MAX_KLP_PACKED_ARCHIVE_BYTES {
                return Err("klp catalog entry: archive_size out of bounds".into());
            }
        }
        if !self.content.is_empty() {
            let hex_part = self
                .content
                .strip_prefix("sha256:")
                .ok_or("klp catalog entry: content must start with sha256:")?;
            let _ = lower_hex32(hex_part, "content")?;
        }
        validate_https_urls(&self.urls, MAX_KLP_URLS, MAX_KLP_URL_LEN, "klp catalog entry")?;
        let _ = self.decode_and_check_envelope()?;
        Ok(())
    }

    /// Verify a `kind = "klp"` catalog entry against `root.toml` and `min_epoch`.
    ///
    /// Requires the signing key to carry exclusively the `"boot"` role in `root`
    /// (refusing `"platform"`, `"catalog"`, `"root"`, or third-party `"publisher"` keys).
    pub fn verify_with_root(&self, root: &Root, min_epoch: u64) -> Result<(), String> {
        self.validate()?;
        if self.patch_epoch <= min_epoch {
            return Err(format!(
                "klp catalog entry: patch_epoch {} is not newer than min_epoch {min_epoch}",
                self.patch_epoch
            ));
        }
        let env = self.decode_and_check_envelope()?;
        verify_envelope_boot_sig(&env, &self.signer, root)
    }

    /// Verify a `kind = "klp"` catalog entry in a catalog `Scope`.
    ///
    /// Third-party catalogs and publisher records are unconditionally refused.
    pub fn verify_with_scope(&self, scope: &Scope, min_epoch: u64) -> Result<(), String> {
        if scope.third_party {
            return Err("klp catalog entry: third-party catalogs cannot distribute klp".into());
        }
        if !self.publisher.is_empty()
            || scope.publishers.iter().any(|p| p.key_id == self.signer)
        {
            return Err("klp catalog entry: publisher keys cannot sign klp".into());
        }
        self.verify_with_root(scope.root, min_epoch)
    }

    /// Construct a `KlpCatalogEntry` from an already-verified `atrium-klp-sig/1`
    /// envelope and its packed `.insula` archive metadata.
    pub fn from_verified_artifact(
        id: impl Into<String>,
        arch: impl Into<String>,
        meta: KlpEnvelopeMeta,
        archive_sha256: impl Into<String>,
        archive_size: u64,
        content: impl Into<String>,
        urls: Vec<String>,
    ) -> Result<Self, String> {
        let entry = Self {
            kind: KLP_KIND.into(),
            id: id.into(),
            arch: arch.into(),
            target_name: meta.target_name,
            target_build_id: meta.target_build_id,
            patch_epoch: meta.patch_epoch,
            payload_sha256: meta.payload_sha256,
            payload_size: meta.payload_size,
            signer: meta.signer,
            sig: meta.sig_b64,
            urls,
            publisher: String::new(),
            archive_sha256: archive_sha256.into(),
            archive_size,
            content: content.into(),
        };
        entry.require_archive()?;
        entry.validate()?;
        Ok(entry)
    }

    /// Build and sign a `kind = "klp"` catalog entry with a `"boot"` key PEM.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_new(
        id: impl Into<String>,
        arch: impl Into<String>,
        target_name: impl Into<String>,
        target_build_id: impl Into<String>,
        patch_epoch: u64,
        payload_sha256: &Hash,
        payload_size: u64,
        urls: Vec<String>,
        key_pem: &str,
        pub_pem: &str,
    ) -> Result<Self, String> {
        let id = id.into();
        let arch = arch.into();
        let target_name = target_name.into();
        let target_build_id = target_build_id.into();
        let signer = key_id(pub_pem)?;
        let bid_bytes = decode_lower_hex_build_id(&target_build_id)?;

        if !klp_ident_ok(&target_name, MAX_KLP_TARGET_NAME_LEN) {
            return Err("klp catalog entry: invalid target_name".into());
        }
        if payload_size == 0 || payload_size > MAX_KLP_ARCHIVE_BYTES {
            return Err("klp catalog entry: payload_size out of bounds".into());
        }

        let mut env = [0u8; KLP_SIG_ENVELOPE_BYTES];
        env[0..16].copy_from_slice(KLP_SIG_MAGIC);
        env[16..20].copy_from_slice(&1u32.to_be_bytes());
        env[20..24].copy_from_slice(&1u32.to_be_bytes());
        env[24..32].copy_from_slice(&patch_epoch.to_be_bytes());
        env[32..34].copy_from_slice(&(target_name.len() as u16).to_be_bytes());
        env[34..34 + target_name.len()].copy_from_slice(target_name.as_bytes());
        env[98..100].copy_from_slice(&(bid_bytes.len() as u16).to_be_bytes());
        env[100..100 + bid_bytes.len()].copy_from_slice(&bid_bytes);
        env[132..140].copy_from_slice(&payload_size.to_be_bytes());
        env[140..172].copy_from_slice(payload_sha256);
        env[172..174].copy_from_slice(&(signer.len() as u16).to_be_bytes());
        env[174..174 + signer.len()].copy_from_slice(signer.as_bytes());

        let mut msg = Vec::with_capacity(KLP_SIG_DOMAIN.len() + KLP_SIG_HEADER_SIGNED_END);
        msg.extend_from_slice(KLP_SIG_DOMAIN);
        msg.extend_from_slice(&env[..KLP_SIG_HEADER_SIGNED_END]);
        let der = portcullis_sig::sign(&msg, key_pem).map_err(|e| format!("sign: {e:?}"))?;
        if der.is_empty() || der.len() > 80 {
            return Err("klp catalog entry: DER signature exceeds 80 bytes".into());
        }
        env[238..240].copy_from_slice(&(der.len() as u16).to_be_bytes());
        env[240..240 + der.len()].copy_from_slice(&der);

        let entry = Self {
            kind: KLP_KIND.into(),
            id,
            arch,
            target_name,
            target_build_id,
            patch_epoch,
            payload_sha256: hex(payload_sha256),
            payload_size,
            signer,
            sig: base64::engine::general_purpose::STANDARD.encode(env),
            urls,
            publisher: String::new(),
            archive_sha256: String::new(),
            archive_size: 0,
            content: String::new(),
        };
        entry.validate()?;
        Ok(entry)
    }
}

pub const ROOTFS_MANIFEST_MAGIC: &str = "atrium-rootfs-manifest/1";
pub const MAX_ROOTFS_MANIFEST_BYTES: usize = 128 * 1024;
pub const MAX_ROOTFS_IMAGE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const MIN_ROOTFS_CHUNK_BYTES: u64 = 1024 * 1024;
pub const MAX_ROOTFS_CHUNK_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_ROOTFS_CHUNKS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootfsChunk {
    pub index: u32,
    pub size: u64,
    pub sha256: [u8; 32],
}

/// Shared strict parser for canonical `atrium-rootfs-manifest/1` (`atrium-liveupd` + `opifexd`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootfsManifest {
    pub release: String,
    pub fstype: String,
    pub sha256: [u8; 32],
    pub size: u64,
    pub mount_options: String,
    pub chunk_size: Option<u64>,
    pub chunks: Vec<RootfsChunk>,
    pub cas_index_sha256: Option<[u8; 32]>,
    pub cas_index_size: Option<u64>,
}

pub fn validate_rootfs_fstype(fstype: &str) -> Result<(), String> {
    match fstype {
        "tessera" | "ufs" => Ok(()),
        _ => Err(format!(
            "unsupported rootfs fstype '{fstype}' (expected 'tessera' or 'ufs')"
        )),
    }
}

pub fn validate_rootfs_mount_options(opts: &str) -> Result<(), String> {
    match opts {
        "ro" | "rw" => Ok(()),
        _ => Err(format!(
            "unsupported rootfs mount_options '{opts}' (expected 'ro' or 'rw')"
        )),
    }
}

impl RootfsManifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() || bytes.len() > MAX_ROOTFS_MANIFEST_BYTES {
            return Err(format!(
                "rootfs.manifest length {} outside 1..={MAX_ROOTFS_MANIFEST_BYTES}",
                bytes.len()
            ));
        }
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "rootfs.manifest is not valid UTF-8".to_string())?;
        if text.bytes().any(|b| b == 0 || b == b'\r' || (b < 0x20 && b != b'\n')) {
            return Err("rootfs.manifest contains control or CR/NUL bytes".into());
        }

        let mut lines = text.lines().filter(|l| !l.is_empty());
        let first = lines.next().ok_or("empty rootfs.manifest")?;
        if first != ROOTFS_MANIFEST_MAGIC {
            return Err(format!("expected '{ROOTFS_MANIFEST_MAGIC}' header"));
        }

        let mut release: Option<String> = None;
        let mut fstype: Option<String> = None;
        let mut sha256: Option<[u8; 32]> = None;
        let mut size: Option<u64> = None;
        let mut mount_options: Option<String> = None;
        let mut chunk_size: Option<u64> = None;
        let mut chunks: Vec<RootfsChunk> = Vec::new();
        let mut cas_index_sha256: Option<[u8; 32]> = None;
        let mut cas_index_size: Option<u64> = None;

        for line in lines {
            let Some((key, val)) = line.split_once(' ') else {
                return Err(format!("malformed rootfs.manifest line '{line}'"));
            };
            if val.is_empty() || val.contains('\t') || (key != "chunk" && val.contains(' ')) {
                return Err(format!("invalid value for '{key}' in rootfs.manifest"));
            }
            match key {
                "release" => {
                    if release.is_some() {
                        return Err("duplicate 'release' in rootfs.manifest".into());
                    }
                    if val.len() > MAX_RELEASE_LEN
                        || !val.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')
                        })
                    {
                        return Err("invalid 'release' token in rootfs.manifest".into());
                    }
                    release = Some(val.to_owned());
                }
                "fstype" => {
                    if fstype.is_some() {
                        return Err("duplicate 'fstype' in rootfs.manifest".into());
                    }
                    validate_rootfs_fstype(val)?;
                    fstype = Some(val.to_owned());
                }
                "sha256" => {
                    if sha256.is_some() {
                        return Err("duplicate 'sha256' in rootfs.manifest".into());
                    }
                    sha256 = Some(lower_hex32(val, "sha256")?);
                }
                "size" => {
                    if size.is_some() {
                        return Err("duplicate 'size' in rootfs.manifest".into());
                    }
                    let parsed: u64 = val
                        .parse()
                        .map_err(|_| "invalid 'size' integer in rootfs.manifest")?;
                    if parsed == 0 || parsed > MAX_ROOTFS_IMAGE_BYTES {
                        return Err(format!(
                            "rootfs size {parsed} out of bounds (1..={MAX_ROOTFS_IMAGE_BYTES})"
                        ));
                    }
                    size = Some(parsed);
                }
                "mount_options" => {
                    if mount_options.is_some() {
                        return Err("duplicate 'mount_options' in rootfs.manifest".into());
                    }
                    validate_rootfs_mount_options(val)?;
                    mount_options = Some(val.to_owned());
                }
                "chunk_size" => {
                    if chunk_size.is_some() {
                        return Err("duplicate 'chunk_size' in rootfs.manifest".into());
                    }
                    let parsed: u64 = val
                        .parse()
                        .map_err(|_| "invalid 'chunk_size' integer in rootfs.manifest")?;
                    if !(MIN_ROOTFS_CHUNK_BYTES..=MAX_ROOTFS_CHUNK_BYTES).contains(&parsed)
                        || (parsed % 4096) != 0
                    {
                        return Err(format!(
                            "chunk_size {parsed} must be 4096-aligned in {MIN_ROOTFS_CHUNK_BYTES}..={MAX_ROOTFS_CHUNK_BYTES}"
                        ));
                    }
                    chunk_size = Some(parsed);
                }
                "chunk" => {
                    if chunks.len() >= MAX_ROOTFS_CHUNKS {
                        return Err(format!("rootfs.manifest exceeds {MAX_ROOTFS_CHUNKS} chunks"));
                    }
                    let mut fields = val.split(' ');
                    let (Some(idx_s), Some(sz_s), Some(hex_s), None) =
                        (fields.next(), fields.next(), fields.next(), fields.next())
                    else {
                        return Err("chunk line must be 'chunk <idx> <size> <sha256>'".into());
                    };
                    let idx: u32 = idx_s
                        .parse()
                        .map_err(|_| "invalid chunk index in rootfs.manifest")?;
                    let csz: u64 = sz_s
                        .parse()
                        .map_err(|_| "invalid chunk size in rootfs.manifest")?;
                    if csz == 0 || csz > MAX_ROOTFS_CHUNK_BYTES {
                        return Err(format!("chunk size {csz} out of bounds"));
                    }
                    let csha = lower_hex32(hex_s, "chunk sha256")?;
                    chunks.push(RootfsChunk {
                        index: idx,
                        size: csz,
                        sha256: csha,
                    });
                }
                "cas_index_sha256" => {
                    if cas_index_sha256.is_some() {
                        return Err("duplicate 'cas_index_sha256' in rootfs.manifest".into());
                    }
                    cas_index_sha256 = Some(lower_hex32(val, "cas_index_sha256")?);
                }
                "cas_index_size" => {
                    if cas_index_size.is_some() {
                        return Err("duplicate 'cas_index_size' in rootfs.manifest".into());
                    }
                    let parsed: u64 = val
                        .parse()
                        .map_err(|_| "invalid 'cas_index_size' integer in rootfs.manifest")?;
                    if parsed == 0 || parsed > crate::cas::MAX_CAS_INDEX_BYTES as u64 {
                        return Err(format!(
                            "cas_index_size {parsed} outside 1..={}",
                            crate::cas::MAX_CAS_INDEX_BYTES
                        ));
                    }
                    cas_index_size = Some(parsed);
                }
                other => return Err(format!("unknown rootfs.manifest key '{other}'")),
            }
        }

        let total_size = size.ok_or("rootfs.manifest missing 'size'")?;
        match (chunk_size, chunks.is_empty()) {
            (Some(_), true) | (None, false) => {
                return Err("rootfs.manifest 'chunk_size' and 'chunk' lines must appear together".into());
            }
            (Some(cs), false) => {
                let mut sum: u64 = 0;
                let last_idx = chunks.len() - 1;
                for (pos, ch) in chunks.iter().enumerate() {
                    if ch.index as usize != pos {
                        return Err(format!(
                            "rootfs.manifest chunk index {} out of order (expected {pos})",
                            ch.index
                        ));
                    }
                    if pos < last_idx && ch.size != cs {
                        return Err(format!(
                            "non-final chunk {} size {} != chunk_size {cs}",
                            ch.index, ch.size
                        ));
                    }
                    if pos == last_idx && (ch.size == 0 || ch.size > cs) {
                        return Err(format!(
                            "final chunk {} size {} outside 1..={cs}",
                            ch.index, ch.size
                        ));
                    }
                    sum = sum.checked_add(ch.size).ok_or("rootfs chunk size sum overflow")?;
                }
                if sum != total_size {
                    return Err(format!(
                        "rootfs chunk sum {sum} != declared size {total_size}"
                    ));
                }
            }
            (None, true) => {}
        }

        match (cas_index_sha256.is_some(), cas_index_size.is_some()) {
            (true, false) | (false, true) => {
                return Err(
                    "rootfs.manifest 'cas_index_sha256' and 'cas_index_size' must appear together"
                        .into(),
                );
            }
            (true, true) if !chunks.is_empty() || chunk_size.is_some() => {
                return Err("rootfs.manifest cannot combine CAS index with fixed chunks".into());
            }
            _ => {}
        }

        Ok(Self {
            release: release.ok_or("rootfs.manifest missing 'release'")?,
            fstype: fstype.ok_or("rootfs.manifest missing 'fstype'")?,
            sha256: sha256.ok_or("rootfs.manifest missing 'sha256'")?,
            size: total_size,
            mount_options: mount_options.unwrap_or_else(|| "ro".to_owned()),
            chunk_size,
            chunks,
            cas_index_sha256,
            cas_index_size,
        })
    }
}

#[cfg(test)]
mod klp_tests {
    use super::*;
    use crate::publisher::Publisher;

    fn mk_key(seed: u8) -> (String, String) {
        portcullis_sig::new_key([seed; 32]).unwrap()
    }

    fn root_with_keys(boot_pk: &str, plat_pk: &str) -> Root {
        let (r1_sk, r1_pk) = mk_key(1);
        let (cat_sk, cat_pk) = mk_key(2);
        let _ = (r1_sk, cat_sk);
        let toml = format!(
            "schema = \"atrium-catalog-root/1\"\n\
             name = \"Atrium\"\n\
             version = 1\n\
             expires = 2000000000\n\
             threshold = 1\n\
             \n[[key]]\npem = \"\"\"{r1_pk}\"\"\"\nroles = [\"root\"]\n\
             \n[[key]]\npem = \"\"\"{cat_pk}\"\"\"\nroles = [\"catalog\"]\n\
             \n[[key]]\npem = \"\"\"{plat_pk}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"layer\"]\n\
             \n[[key]]\npem = \"\"\"{boot_pk}\"\"\"\nroles = [\"boot\"]\n"
        );
        Root::parse(&toml).unwrap()
    }

    #[test]
    fn klp_catalog_requires_boot_key_and_refuses_platform_and_publisher() {
        let (boot_sk, boot_pk) = mk_key(41);
        let (plat_sk, plat_pk) = mk_key(42);
        let (pub_sk, pub_pk) = mk_key(43);
        let root = root_with_keys(&boot_pk, &plat_pk);
        let build_id_sha1 = "aa".repeat(20);
        let payload_sha: Hash = [0x55u8; 32];

        // Valid entry signed by boot key passes (both 20-byte SHA1 and 32-byte SHA256 build IDs).
        let valid = KlpCatalogEntry::sign_new(
            "org.atrium.klp.fix-1",
            "aarch64",
            "kernel",
            &build_id_sha1,
            5,
            &payload_sha,
            4096,
            vec!["https://updates.atrium-os.example/klp-5.klp.ko".into()],
            &boot_sk,
            &boot_pk,
        )
        .unwrap();
        valid.verify_with_root(&root, 4).unwrap();

        let scope = Scope {
            root: &root,
            third_party: false,
            publishers: &[],
        };
        valid.verify_with_scope(&scope, 4).unwrap();

        // Replay epoch <= min_epoch is refused.
        assert!(valid
            .verify_with_root(&root, 5)
            .unwrap_err()
            .contains("min_epoch"));
        assert!(valid
            .verify_with_root(&root, 6)
            .unwrap_err()
            .contains("min_epoch"));

        // Platform key is refused even though it is in root.toml.
        let by_plat = KlpCatalogEntry::sign_new(
            "org.atrium.klp.fix-1",
            "aarch64",
            "tessera_fs.ko",
            &"bb".repeat(32),
            6,
            &payload_sha,
            4096,
            vec!["https://updates.atrium-os.example/klp-6.klp.ko".into()],
            &plat_sk,
            &plat_pk,
        )
        .unwrap();
        assert!(by_plat
            .verify_with_root(&root, 0)
            .unwrap_err()
            .contains("platform"));

        // Third-party catalog scope is refused.
        let third_scope = Scope {
            root: &root,
            third_party: true,
            publishers: &[],
        };
        assert!(valid
            .verify_with_scope(&third_scope, 0)
            .unwrap_err()
            .contains("third-party"));

        // Third-party publisher record or non-empty publisher field is refused.
        let pub_id = crate::publisher::publisher_id(&pub_pk).unwrap();
        let mut with_pub = valid.clone();
        with_pub.publisher = pub_id.clone();
        assert!(with_pub.validate().unwrap_err().contains("publisher"));
        assert!(with_pub
            .verify_with_root(&root, 0)
            .unwrap_err()
            .contains("publisher"));

        let by_pub = KlpCatalogEntry::sign_new(
            "org.atrium.klp.fix-1",
            "aarch64",
            "kernel",
            &build_id_sha1,
            7,
            &payload_sha,
            4096,
            vec!["https://updates.atrium-os.example/klp-7.klp.ko".into()],
            &pub_sk,
            &pub_pk,
        )
        .unwrap();
        let pub_scope = Scope {
            root: &root,
            third_party: false,
            publishers: &[Publisher {
                id: pub_id,
                name: "Third Party".into(),
                domains: vec!["example.com".into()],
                prefixes: vec!["com.example.".into()],
                kinds: vec!["app".into()],
                devices: false,
                key_id: key_id(&pub_pk).unwrap(),
                key: pub_pk,
                ..Publisher::default()
            }],
        };
        assert!(by_pub
            .verify_with_scope(&pub_scope, 0)
            .unwrap_err()
            .contains("publisher"));
    }

    #[test]
    fn klp_catalog_enforces_bounded_fields_and_envelope_binding() {
        let (boot_sk, boot_pk) = mk_key(44);
        let root = root_with_keys(&boot_pk, &mk_key(45).1);
        let entry = KlpCatalogEntry::sign_new(
            "org.atrium.klp.bound",
            "aarch64",
            "tessera_fs.ko",
            &"12".repeat(32),
            1,
            &[0x99u8; 32],
            1024,
            vec!["https://updates.atrium-os.example/t.klp.ko".into()],
            &boot_sk,
            &boot_pk,
        )
        .unwrap();

        // Bounds on target_name.
        let mut bad_name = entry.clone();
        bad_name.target_name = "a".repeat(65);
        assert!(bad_name.validate().is_err());
        bad_name.target_name = "../kernel".into();
        assert!(bad_name.validate().is_err());

        // Bounds on target_build_id (only 20B/40hex or 32B/64hex).
        let mut bad_bid = entry.clone();
        bad_bid.target_build_id = "ab".repeat(16);
        assert!(bad_bid.validate().is_err());
        bad_bid.target_build_id = "AB".repeat(32);
        assert!(bad_bid.validate().is_err());

        // Bounds on patch_epoch and payload_size.
        let mut bad_epoch = entry.clone();
        bad_epoch.patch_epoch = 0;
        assert!(bad_epoch.validate().is_err());

        let mut bad_size = entry.clone();
        bad_size.payload_size = MAX_KLP_ARCHIVE_BYTES + 1;
        assert!(bad_size.validate().is_err());
        bad_size.payload_size = 0;
        assert!(bad_size.validate().is_err());

        // Tampered metadata vs envelope is refused.
        let mut tampered = entry.clone();
        tampered.patch_epoch = 2;
        assert!(tampered.verify_with_root(&root, 0).is_err());

        // Round-trip TOML parsing.
        let toml_text = toml::to_string(&entry).unwrap();
        let parsed = KlpCatalogEntry::from_toml(&toml_text).unwrap();
        parsed.verify_with_root(&root, 0).unwrap();
    }

    #[test]
    fn os_catalog_entry_enforces_boot_key_bounds_and_cas_refs() {
        let (boot_sk, boot_pk) = mk_key(51);
        let (plat_sk, plat_pk) = mk_key(52);
        let root = root_with_keys(&boot_pk, &plat_pk);

        let rm_sha = [0x44u8; 32];
        let k_sha = [0x33u8; 32];
        let bm = BootManifest::new(
            "16.0-atrium-v2",
            vec![
                BootFile { path: "/boot/kernel/kernel".into(), sha256: k_sha },
                BootFile { path: "/boot/kernel/rootfs.manifest".into(), sha256: rm_sha },
            ],
            vec!["kern.hz".into()],
        )
        .unwrap();
        let signed = bm.sign(&boot_sk, &boot_pk).unwrap();
        let entry = OsCatalogEntry {
            kind: OS_KIND.into(),
            id: "org.atrium.os".into(),
            release: "16.0-atrium-v2".into(),
            arch: "aarch64".into(),
            boot_manifest: signed.raw.clone(),
            boot_manifest_sig: signed.sig_line(),
            bundle_archive_sha256: "aa".repeat(32),
            bundle_archive_size: 4096,
            bundle_urls: vec!["https://updates.atrium-os.example/os-v2-boot.insula".into()],
            rootfs_cas_index_sha256: "bb".repeat(32),
            rootfs_cas_index_size: 1024,
            rootfs_cas_urls: vec!["https://updates.atrium-os.example/os-cas".into()],
            publisher: String::new(),
        };
        let verified = entry.verify_with_root(&root).unwrap();
        assert_eq!(verified.manifest.release, "16.0-atrium-v2");

        // Platform key signature on boot.manifest is refused.
        let plat_signed = bm.sign(&plat_sk, &plat_pk).unwrap();
        let mut forged = entry.clone();
        forged.boot_manifest_sig = plat_signed.sig_line();
        assert!(forged.verify_with_root(&root).unwrap_err().contains("boot role"));

        // Release mismatch vs signed boot.manifest is refused.
        let mut mismatch = entry.clone();
        mismatch.release = "16.0-atrium-v3".into();
        assert!(mismatch.validate().is_err());

        // Missing rootfs.manifest file in boot.manifest when CAS URLs are advertised is refused,
        // and conversely rootfs.manifest in boot.manifest cannot have rootfs_cas_* stripped.
        let bm_no_rfs = BootManifest::new(
            "16.0-atrium-v2",
            vec![BootFile { path: "/boot/kernel/kernel".into(), sha256: k_sha }],
            vec![],
        )
        .unwrap();
        let s_no_rfs = bm_no_rfs.sign(&boot_sk, &boot_pk).unwrap();
        let mut bad_cas = entry.clone();
        bad_cas.boot_manifest_sig = s_no_rfs.sig_line();
        bad_cas.boot_manifest = s_no_rfs.raw;
        assert!(bad_cas.validate().unwrap_err().contains("rootfs.manifest"));

        let mut stripped_cas = entry.clone();
        stripped_cas.rootfs_cas_index_sha256.clear();
        stripped_cas.rootfs_cas_index_size = 0;
        stripped_cas.rootfs_cas_urls.clear();
        assert!(stripped_cas.validate().unwrap_err().contains("rootfs_cas_*"));

        // Publisher / third-party scope is refused.
        let mut with_pub = entry.clone();
        with_pub.publisher = "someone".into();
        assert!(with_pub.validate().is_err());
    }
}

// ── kind = "os" boot-key-scoped OS release catalog metadata ─────────────────

pub const OS_KIND: &str = "os";
pub const MAX_OS_RELEASE_LEN: usize = 64;
pub const MAX_OS_BUNDLE_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// Catalog entry for a signed lockstep A/B kernel + optional CAS rootfs release (`kind = "os"`).
/// Strictly scoped to `"boot"` keys in `root.toml`; platform and third-party publisher keys refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OsCatalogEntry {
    pub kind: String,
    pub id: String,
    pub release: String,
    pub arch: String,
    pub boot_manifest: String,
    pub boot_manifest_sig: String,
    pub bundle_archive_sha256: String,
    pub bundle_archive_size: u64,
    #[serde(default)]
    pub bundle_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rootfs_cas_index_sha256: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rootfs_cas_index_size: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rootfs_cas_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publisher: String,
}

impl OsCatalogEntry {
    pub fn validate(&self) -> Result<BootManifest, String> {
        if self.kind != OS_KIND {
            return Err(format!(
                "os catalog entry: kind must be {:?}, got {:?}",
                OS_KIND, self.kind
            ));
        }
        if !self.publisher.is_empty() {
            return Err("os catalog entry: third-party publishers cannot distribute os".into());
        }
        if !klp_ident_ok(&self.id, MAX_KLP_ID_LEN) || self.id.starts_with("dev.") {
            return Err("os catalog entry: invalid id".into());
        }
        if self.release.is_empty()
            || self.release.len() > MAX_OS_RELEASE_LEN
            || self.release.contains("..")
            || self.release.bytes().any(|b| b <= 0x20 || b >= 0x7f)
        {
            return Err("os catalog entry: invalid release token".into());
        }
        if !KLP_ARCHES.contains(&self.arch.as_str()) {
            return Err(format!(
                "os catalog entry: arch must be aarch64 or amd64, got {:?}",
                self.arch
            ));
        }
        if self.boot_manifest.is_empty() || self.boot_manifest.len() > MAX_BOOT_MANIFEST_BYTES {
            return Err("os catalog entry: boot_manifest empty or exceeds bound".into());
        }
        if self.boot_manifest_sig.is_empty() || self.boot_manifest_sig.len() > MAX_SIG_LINE_BYTES {
            return Err("os catalog entry: boot_manifest_sig empty or exceeds bound".into());
        }
        let bm = BootManifest::parse(&self.boot_manifest)?;
        if bm.canonical_text() != self.boot_manifest {
            return Err("os catalog entry: boot_manifest not canonical".into());
        }
        if bm.release != self.release {
            return Err(format!(
                "os catalog entry: release {:?} disagrees with boot.manifest release {:?}",
                self.release, bm.release
            ));
        }
        let _ = lower_hex32(&self.bundle_archive_sha256, "bundle_archive_sha256")?;
        if self.bundle_archive_size == 0 || self.bundle_archive_size > MAX_OS_BUNDLE_ARCHIVE_BYTES {
            return Err("os catalog entry: bundle_archive_size out of bounds".into());
        }
        validate_https_urls(
            &self.bundle_urls,
            MAX_KLP_URLS,
            MAX_KLP_URL_LEN,
            "os catalog entry bundle_urls",
        )?;
        let has_cas = validate_optional_cas_refs(
            &self.rootfs_cas_index_sha256,
            self.rootfs_cas_index_size,
            &self.rootfs_cas_urls,
            "os catalog entry rootfs_cas",
        )?;
        let has_rfs = bm.files.iter().any(|f| f.path == "/boot/kernel/rootfs.manifest");
        if has_cas && !has_rfs {
            return Err(
                "os catalog entry: rootfs_cas_* requires /boot/kernel/rootfs.manifest in boot.manifest"
                    .into(),
            );
        }
        if !has_cas && has_rfs {
            return Err(
                "os catalog entry: /boot/kernel/rootfs.manifest in boot.manifest requires rootfs_cas_*"
                    .into(),
            );
        }
        Ok(bm)
    }

    pub fn verify_with_root(&self, root: &Root) -> Result<SignedBootManifest, String> {
        let _ = self.validate()?;
        let signed = SignedBootManifest::parse_and_verify(
            &self.boot_manifest,
            &self.boot_manifest_sig,
            root,
        )?;
        let key = root
            .key(&signed.signer)
            .ok_or("os catalog entry: signer missing from root.toml")?;
        if key.roles.as_slice() != ["boot"] {
            return Err(
                "os catalog entry: signer key must carry exclusively the 'boot' role".into(),
            );
        }
        Ok(signed)
    }

    pub fn verify_with_scope(&self, scope: &Scope) -> Result<SignedBootManifest, String> {
        if scope.third_party {
            return Err("os catalog entry: third-party catalogs cannot distribute os".into());
        }
        let signed = self.verify_with_root(scope.root)?;
        if scope.publishers.iter().any(|p| p.key_id == signed.signer) {
            return Err("os catalog entry: publisher keys cannot sign os releases".into());
        }
        Ok(signed)
    }
}
