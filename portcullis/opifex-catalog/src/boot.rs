//! Signed Atrium boot manifest (`docs/spec/tpm-boot.md` §5.1, §5.2, §6.2).
//!
//! One canonical line-based manifest per OS release listing the kernel and
//! kernel module SHA-256 digests and a bounded loader tunable allowlist. The
//! loader measures its exact canonical bytes once into PCR 9 (`pcr9_digest`)
//! and verifies its signature against a `"boot"` key in `root.toml`.

use sha2::{Digest, Sha256};

use crate::{hex, key_id, sign, unhex32, verify, Hash, Root};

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
