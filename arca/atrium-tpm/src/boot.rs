//! Atrium signed boot manifest, `root.toml` `"boot"` key verification, and
//! offline PCR 4/(7)/9 `PolicyAuthorize` policy signing (`docs/spec/tpm-boot.md` §5.1–§5.3).

use std::collections::HashSet;

use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use sha2::{Digest, Sha256};

use crate::crypto::{
    ct_eq, policy_authorize_ahash, sha256, sign_prehash_p256, verifying_key_to_point,
    verify_prehash_p256,
};
use crate::error::{Result, TpmError};
use crate::wire::{
    decode_pcr_selection_list, encode_pcr_selection_list, EcdsaSignature, PcrSelection, Reader,
    TpmsEccPoint, Writer, MAX_DIGEST_SIZE, TPM_ALG_SHA256, TPM_CC_POLICY_PCR,
};

pub const BOOT_MANIFEST_MAGIC: &str = "atrium-boot-manifest/1";
pub const BOOT_POLICY_V2_MAGIC: &[u8; 8] = b"ATRMBPL2";
pub const DEFAULT_BOOT_POLICY_REF: &[u8] = b"atrium-boot-v1";

pub const MAX_BOOT_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_ROOT_TOML_BYTES: usize = 256 * 1024;
pub const MAX_BOOT_POLICY_BYTES: usize = 16 * 1024;
pub const MAX_RELEASE_LEN: usize = 128;
pub const MAX_BOOT_FILES: usize = 128;
pub const MAX_BOOT_PATH_LEN: usize = 256;
pub const MAX_ALLOWED_TUNABLES: usize = 32;
pub const MAX_TUNABLE_NAME_LEN: usize = 64;
pub const MAX_TUNABLE_VALUE_LEN: usize = 256;
pub const MAX_SIG_LINE_BYTES: usize = 512;
pub const MAX_POLICY_REF_LEN: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootFile {
    pub path: String,
    pub sha256: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootManifest {
    pub release: String,
    pub files: Vec<BootFile>,
    pub allowed_tunables: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedBootManifest {
    pub manifest: BootManifest,
    pub raw: String,
    pub signer: String,
    pub sig_b64: String,
}

/// Signed `PolicyAuthorize` boot policy bound to a release's [`BootManifest`] and PCRs 4/(7)/9.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootPolicy {
    pub release: String,
    pub manifest_digest: [u8; 32],
    pub boot_pubkey: TpmsEccPoint,
    pub policy_ref: Vec<u8>,
    pub pcrs: Vec<PcrSelection>,
    pub approved_policy: Vec<u8>,
    pub signature: EcdsaSignature,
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
        || lower.starts_with("atrium.fde.")
    {
        return true;
    }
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

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let pair = s.get(2 * i..2 * i + 2)?;
        *slot = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

pub fn verifying_key_id_hex(vk: &VerifyingKey) -> Result<String> {
    let der = vk
        .to_public_key_der()
        .map_err(|_| TpmError::Crypto("encode verifying key SPKI DER"))?;
    Ok(hex_encode(&sha256(der.as_bytes())))
}

pub fn verifying_key_to_pem(vk: &VerifyingKey) -> Result<String> {
    vk.to_public_key_pem(Default::default())
        .map_err(|_| TpmError::Crypto("encode verifying key PEM"))
}

impl BootManifest {
    /// Construct and validate a canonical boot manifest (sorting files and allowlisted tunables).
    pub fn new(
        release: impl Into<String>,
        mut files: Vec<BootFile>,
        mut allowed_tunables: Vec<String>,
    ) -> Result<Self> {
        let release = release.into();
        if !release_ok(&release) {
            return Err(TpmError::InvalidArg("boot manifest: invalid release string"));
        }
        if files.is_empty() || files.len() > MAX_BOOT_FILES {
            return Err(TpmError::BoundedLimit(
                "boot manifest: file list empty or exceeds cap",
            ));
        }
        for f in &files {
            if !boot_path_ok(&f.path) {
                return Err(TpmError::InvalidArg("boot manifest: invalid file path"));
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for pair in files.windows(2) {
            if pair[0].path == pair[1].path {
                return Err(TpmError::InvalidArg("boot manifest: duplicate file path"));
            }
        }
        if !files.iter().any(|f| is_kernel_path(&f.path)) {
            return Err(TpmError::InvalidArg("boot manifest: missing kernel entry"));
        }

        if allowed_tunables.len() > MAX_ALLOWED_TUNABLES {
            return Err(TpmError::BoundedLimit(
                "boot manifest: tunable allowlist exceeds cap",
            ));
        }
        for t in &allowed_tunables {
            if !tunable_name_ok(t) || is_forbidden_tunable(t) {
                return Err(TpmError::InvalidArg(
                    "boot manifest: invalid or forbidden tunable",
                ));
            }
        }
        allowed_tunables.sort();
        for pair in allowed_tunables.windows(2) {
            if pair[0] == pair[1] {
                return Err(TpmError::InvalidArg("boot manifest: duplicate tunable"));
            }
        }

        let m = Self {
            release,
            files,
            allowed_tunables,
        };
        if m.canonical_text().len() > MAX_BOOT_MANIFEST_BYTES {
            return Err(TpmError::BoundedLimit("boot manifest exceeds size bound"));
        }
        Ok(m)
    }

    pub fn canonical_text(&self) -> String {
        let mut out = format!("{BOOT_MANIFEST_MAGIC}\nrelease {}\n", self.release);
        for f in &self.files {
            out.push_str(&format!("file {} {}\n", f.path, hex_encode(&f.sha256)));
        }
        for t in &self.allowed_tunables {
            out.push_str(&format!("allow-tunable {t}\n"));
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > MAX_BOOT_MANIFEST_BYTES {
            return Err(TpmError::BoundedLimit("boot manifest exceeds size bound"));
        }
        if !text.ends_with('\n') || text.contains('\r') || text.contains('\0') {
            return Err(TpmError::Framing(
                "boot manifest not canonical LF-terminated text",
            ));
        }
        let mut lines = text.lines();
        if lines.next() != Some(BOOT_MANIFEST_MAGIC) {
            return Err(TpmError::Framing("boot manifest bad magic"));
        }
        let rel_line = lines
            .next()
            .ok_or(TpmError::Framing("boot manifest missing release"))?;
        let release = rel_line
            .strip_prefix("release ")
            .ok_or(TpmError::Framing("boot manifest expected release line"))?
            .to_string();

        let mut files = Vec::new();
        let mut allowed_tunables = Vec::new();
        let mut seen_tunable = false;

        for line in lines {
            if let Some(rest) = line.strip_prefix("file ") {
                if seen_tunable {
                    return Err(TpmError::Framing("boot manifest file after allow-tunable"));
                }
                if files.len() >= MAX_BOOT_FILES {
                    return Err(TpmError::BoundedLimit("boot manifest too many files"));
                }
                let mut parts = rest.split(' ');
                let (Some(path), Some(digest_hex), None) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return Err(TpmError::Framing("boot manifest malformed file line"));
                };
                if !digest_hex
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err(TpmError::Framing("boot manifest digest not lowercase hex"));
                }
                let digest = hex_decode_32(digest_hex)
                    .ok_or(TpmError::Framing("boot manifest bad sha256 hex"))?;
                files.push(BootFile {
                    path: path.to_string(),
                    sha256: digest,
                });
            } else if let Some(name) = line.strip_prefix("allow-tunable ") {
                seen_tunable = true;
                if allowed_tunables.len() >= MAX_ALLOWED_TUNABLES {
                    return Err(TpmError::BoundedLimit("boot manifest too many tunables"));
                }
                allowed_tunables.push(name.to_string());
            } else {
                return Err(TpmError::Framing("boot manifest unknown line"));
            }
        }

        for pair in files.windows(2) {
            if pair[0].path >= pair[1].path {
                return Err(TpmError::Framing("boot manifest files not sorted"));
            }
        }
        for pair in allowed_tunables.windows(2) {
            if pair[0] >= pair[1] {
                return Err(TpmError::Framing("boot manifest tunables not sorted"));
            }
        }

        let m = Self::new(release, files, allowed_tunables)?;
        if m.canonical_text() != text {
            return Err(TpmError::Framing("boot manifest not canonical"));
        }
        Ok(m)
    }

    /// SHA-256 digest of the canonical manifest bytes (input to `TPM2_PCR_Extend(PCR 9, ...)`).
    pub fn pcr9_digest(&self) -> [u8; 32] {
        sha256(self.canonical_text().as_bytes())
    }

    /// Expected PCR 9 value after extending a zeroed PCR 9 with `pcr9_digest()`.
    pub fn expected_pcr9(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update([0u8; 32]);
        h.update(self.pcr9_digest());
        h.finalize().into()
    }

    /// Verify a loaded kernel or module against the manifest.
    pub fn check_file(&self, path: &str, actual_sha256: &[u8; 32]) -> Result<()> {
        let Some(entry) = self.files.iter().find(|f| f.path == path) else {
            return Err(TpmError::Protocol("unlisted boot file refused"));
        };
        if !ct_eq(&entry.sha256, actual_sha256) {
            return Err(TpmError::Crypto("boot file SHA-256 mismatch"));
        }
        Ok(())
    }

    /// Verify a loader tunable against the allowlist and explicit refusals.
    pub fn check_tunable(&self, name: &str, value: &str) -> Result<()> {
        if !tunable_name_ok(name) || is_forbidden_tunable(name) {
            return Err(TpmError::Protocol("forbidden loader tunable refused"));
        }
        if !self.allowed_tunables.iter().any(|t| t == name) {
            return Err(TpmError::Protocol("unlisted loader tunable refused"));
        }
        if value.len() > MAX_TUNABLE_VALUE_LEN
            || value.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(TpmError::InvalidArg("invalid loader tunable value"));
        }
        Ok(())
    }

    /// Sign the canonical manifest with a P-256 `"boot"` signing key.
    pub fn sign(&self, sk: &SigningKey) -> Result<SignedBootManifest> {
        let raw = self.canonical_text();
        let sig: Signature = sk.sign(raw.as_bytes());
        let sig_b64 = b64_encode(sig.to_der().as_bytes());
        let signer = verifying_key_id_hex(sk.verifying_key())?;
        Ok(SignedBootManifest {
            manifest: self.clone(),
            raw,
            signer,
            sig_b64,
        })
    }
}

impl SignedBootManifest {
    pub fn sig_line(&self) -> String {
        format!("{} {}\n", self.signer, self.sig_b64)
    }

    pub fn parse_and_verify(
        manifest_text: &str,
        sig_line: &str,
        trusted_keys: &[VerifyingKey],
    ) -> Result<Self> {
        if sig_line.len() > MAX_SIG_LINE_BYTES {
            return Err(TpmError::BoundedLimit("boot signature line exceeds cap"));
        }
        let manifest = BootManifest::parse(manifest_text)?;
        let mut parts = sig_line.split_whitespace();
        let (Some(signer), Some(sig_b64), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(TpmError::Framing("malformed boot manifest signature line"));
        };
        if !signer
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || hex_decode_32(signer).is_none()
        {
            return Err(TpmError::Framing("invalid boot signer key id"));
        }
        let signed = Self {
            manifest,
            raw: manifest_text.to_string(),
            signer: signer.to_string(),
            sig_b64: sig_b64.to_string(),
        };
        signed.verify_with_keys(trusted_keys)?;
        Ok(signed)
    }

    pub fn parse_and_verify_root_toml(
        manifest_text: &str,
        sig_line: &str,
        root_toml: &str,
    ) -> Result<Self> {
        let keys = parse_root_toml_boot_keys(root_toml)?;
        Self::parse_and_verify(manifest_text, sig_line, &keys)
    }

    pub fn verify_with_keys(&self, trusted_keys: &[VerifyingKey]) -> Result<VerifyingKey> {
        if self.manifest.canonical_text() != self.raw {
            return Err(TpmError::Framing("boot manifest raw bytes not canonical"));
        }
        let der = b64_decode(&self.sig_b64)?;
        let sig = Signature::from_der(&der)
            .map_err(|_| TpmError::Crypto("invalid DER ECDSA boot manifest signature"))?;
        for vk in trusted_keys {
            if verifying_key_id_hex(vk)? == self.signer
                && vk.verify(self.raw.as_bytes(), &sig).is_ok()
            {
                return Ok(*vk);
            }
        }
        Err(TpmError::Crypto(
            "boot manifest not signed by a trusted boot key",
        ))
    }
}

/// Compute expected post-loader SHA-256 PCR 11 digest for `mode`
/// (`docs/spec/tessera-fde.md` §4.1):
/// `SHA256([0u8; 32] || SHA256("atrium-fde-post-loader/1:" || mode))`.
pub fn pcr11_posture_digest(mode: &str) -> [u8; 32] {
    let mut ev = Vec::with_capacity(32 + mode.len());
    ev.extend_from_slice(b"atrium-fde-post-loader/1:");
    ev.extend_from_slice(mode.as_bytes());
    let ev_digest = sha256(&ev);
    let mut ext = [0u8; 64];
    ext[32..].copy_from_slice(&ev_digest);
    sha256(&ext)
}

/// Default PCR selection for P5 boot policy (`PCR 4`, optional `PCR 7` when
/// Secure Boot is active, and `PCR 9` for the signed boot manifest).
pub fn pcr_selection(include_pcr7: bool) -> Result<Vec<PcrSelection>> {
    pcr_selection_with_pcr11(include_pcr7, false)
}

/// PCR selection with optional `PCR 7` (Secure Boot) and optional `PCR 11` (Tessera FDE).
pub fn pcr_selection_with_pcr11(
    include_pcr7: bool,
    include_pcr11: bool,
) -> Result<Vec<PcrSelection>> {
    let sel = match (include_pcr7, include_pcr11) {
        (false, false) => PcrSelection::from_pcrs(TPM_ALG_SHA256, &[4, 9])?,
        (true, false) => PcrSelection::from_pcrs(TPM_ALG_SHA256, &[4, 7, 9])?,
        (false, true) => PcrSelection::from_pcrs(TPM_ALG_SHA256, &[4, 9, 11])?,
        (true, true) => PcrSelection::from_pcrs(TPM_ALG_SHA256, &[4, 7, 9, 11])?,
    };
    Ok(vec![sel])
}

/// Compute `TPM2_PolicyPCR` `pcrDigest = SHA256(PCR4 || [PCR7 ||] PCR9)`.
pub fn compute_pcr_composite_digest(
    pcr4: &[u8; 32],
    pcr7: Option<&[u8; 32]>,
    pcr9: &[u8; 32],
) -> [u8; 32] {
    compute_pcr_composite_digest_with_pcr11(pcr4, pcr7, pcr9, None)
}

/// Compute `TPM2_PolicyPCR` `pcrDigest = SHA256(PCR4 || [PCR7 ||] PCR9 [|| PCR11])`.
pub fn compute_pcr_composite_digest_with_pcr11(
    pcr4: &[u8; 32],
    pcr7: Option<&[u8; 32]>,
    pcr9: &[u8; 32],
    pcr11: Option<&[u8; 32]>,
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(pcr4);
    if let Some(p7) = pcr7 {
        h.update(p7);
    }
    h.update(pcr9);
    if let Some(p11) = pcr11 {
        h.update(p11);
    }
    h.finalize().into()
}

/// Compute `TPM2_PolicyPCR` `approvedPolicy` digest purely offline from `pcrs` and
/// `pcr_composite_digest` (TPM 2.0 Part 3 §23.7).
pub fn compute_offline_policy_pcr_digest(
    pcrs: &[PcrSelection],
    pcr_composite_digest: &[u8; 32],
) -> Result<[u8; 32]> {
    let mut sel_w = Writer::new();
    encode_pcr_selection_list(pcrs, &mut sel_w)?;
    let mut h = Sha256::new();
    h.update([0u8; 32]);
    h.update(TPM_CC_POLICY_PCR.to_be_bytes());
    h.update(sel_w.as_slice());
    h.update(pcr_composite_digest);
    Ok(h.finalize().into())
}

/// Validate that a `TPML_PCR_SELECTION` covers SHA-256 PCRs `{4, 9}` or `{4, 7, 9}`.
pub fn validate_boot_pcr_selection(pcrs: &[PcrSelection]) -> Result<bool> {
    let (include_pcr7, include_pcr11) = validate_boot_pcr_selection_ext(pcrs)?;
    if include_pcr11 {
        return Err(TpmError::Protocol(
            "boot policy must not select PCR 11 for non-FDE validation",
        ));
    }
    Ok(include_pcr7)
}

/// Validate that `pcrs` covers `{4, [7,] 9}` or `{4, [7,] 9, 11}`, returning `(pcr7, pcr11)`.
pub fn validate_boot_pcr_selection_ext(pcrs: &[PcrSelection]) -> Result<(bool, bool)> {
    if pcrs.len() != 1 {
        return Err(TpmError::Protocol("boot policy must select exactly one PCR bank"));
    }
    let sel = &pcrs[0];
    if sel.hash_alg != TPM_ALG_SHA256 {
        return Err(TpmError::Protocol("boot policy must use SHA-256 PCR bank"));
    }
    let indices = sel.selected_indices();
    match indices.as_slice() {
        [4, 9] => Ok((false, false)),
        [4, 7, 9] => Ok((true, false)),
        [4, 9, 11] => Ok((false, true)),
        [4, 7, 9, 11] => Ok((true, true)),
        _ => Err(TpmError::Protocol(
            "boot policy must bind PCR 4, optional PCR 7, PCR 9, and optional PCR 11",
        )),
    }
}

impl BootPolicy {
    /// Sign a `PolicyAuthorize` PCR policy for `manifest` and `(pcr4, pcr7, manifest.expected_pcr9())`.
    pub fn sign_for_manifest(
        sk: &SigningKey,
        manifest: &BootManifest,
        pcr4: &[u8; 32],
        pcr7: Option<&[u8; 32]>,
        policy_ref: &[u8],
    ) -> Result<Self> {
        Self::sign_for_manifest_with_pcr11(sk, manifest, pcr4, pcr7, None, policy_ref)
    }

    /// Sign a `PolicyAuthorize` PCR policy optionally binding `PCR 11`
    /// (`Some(&[0u8; 32])` for loader `boot.policy`, `Some(&pcr11_posture_digest(mode))`
    /// for `arcad` `boot-post.policy`).
    pub fn sign_for_manifest_with_pcr11(
        sk: &SigningKey,
        manifest: &BootManifest,
        pcr4: &[u8; 32],
        pcr7: Option<&[u8; 32]>,
        pcr11: Option<&[u8; 32]>,
        policy_ref: &[u8],
    ) -> Result<Self> {
        if policy_ref.len() > MAX_POLICY_REF_LEN {
            return Err(TpmError::BoundedLimit("boot policy_ref exceeds cap"));
        }
        let pcrs = pcr_selection_with_pcr11(pcr7.is_some(), pcr11.is_some())?;
        let pcr9 = manifest.expected_pcr9();
        let composite = compute_pcr_composite_digest_with_pcr11(pcr4, pcr7, &pcr9, pcr11);
        let approved = compute_offline_policy_pcr_digest(&pcrs, &composite)?;
        let a_hash = policy_authorize_ahash(&approved, policy_ref);
        let signature = sign_prehash_p256(sk, &a_hash)?;
        let boot_pubkey = verifying_key_to_point(sk.verifying_key())?;
        Ok(Self {
            release: manifest.release.clone(),
            manifest_digest: manifest.pcr9_digest(),
            boot_pubkey,
            policy_ref: policy_ref.to_vec(),
            pcrs,
            approved_policy: approved.to_vec(),
            signature,
        })
    }

    /// Verify that this `BootPolicy` is authorized by `trusted_boot_keys`, matches `manifest`,
    /// and commits to the expected `(pcr4, pcr7, manifest.expected_pcr9())` policy digest.
    pub fn verify_for_manifest(
        &self,
        manifest: &BootManifest,
        trusted_boot_keys: &[VerifyingKey],
        pcr4: &[u8; 32],
        pcr7: Option<&[u8; 32]>,
    ) -> Result<()> {
        self.verify_for_manifest_with_pcr11(manifest, trusted_boot_keys, pcr4, pcr7, None)
    }

    /// Verify that this `BootPolicy` commits to `(pcr4, pcr7, manifest.expected_pcr9(), pcr11)`.
    pub fn verify_for_manifest_with_pcr11(
        &self,
        manifest: &BootManifest,
        trusted_boot_keys: &[VerifyingKey],
        pcr4: &[u8; 32],
        pcr7: Option<&[u8; 32]>,
        pcr11: Option<&[u8; 32]>,
    ) -> Result<()> {
        if self.release != manifest.release {
            return Err(TpmError::Crypto("boot policy release mismatch"));
        }
        if !ct_eq(&self.manifest_digest, &manifest.pcr9_digest()) {
            return Err(TpmError::Crypto("boot policy manifest digest mismatch"));
        }
        let (include_pcr7, include_pcr11) = validate_boot_pcr_selection_ext(&self.pcrs)?;
        if include_pcr7 != pcr7.is_some() {
            return Err(TpmError::Crypto("boot policy PCR 7 selection mismatch"));
        }
        if include_pcr11 != pcr11.is_some() {
            return Err(TpmError::Crypto("boot policy PCR 11 selection mismatch"));
        }
        let matched_key = trusted_boot_keys.iter().any(|vk| {
            verifying_key_to_point(vk)
                .map(|pt| pt == self.boot_pubkey)
                .unwrap_or(false)
        });
        if !matched_key {
            return Err(TpmError::Crypto(
                "boot policy key is not an authorized boot key in root.toml",
            ));
        }
        let a_hash = policy_authorize_ahash(&self.approved_policy, &self.policy_ref);
        verify_prehash_p256(&self.boot_pubkey, &a_hash, &self.signature)?;

        let pcr9 = manifest.expected_pcr9();
        let composite = compute_pcr_composite_digest_with_pcr11(pcr4, pcr7, &pcr9, pcr11);
        let expected_approved = compute_offline_policy_pcr_digest(&self.pcrs, &composite)?;
        if !ct_eq(&self.approved_policy, &expected_approved) {
            return Err(TpmError::Crypto(
                "boot policy approved_policy does not match expected PCRs",
            ));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        if !release_ok(&self.release) || self.policy_ref.len() > MAX_POLICY_REF_LEN {
            return Err(TpmError::InvalidArg("boot policy bounds"));
        }
        let mut w = Writer::new();
        w.raw(BOOT_POLICY_V2_MAGIC)?;
        w.tpm2b(self.release.as_bytes())?;
        w.raw(&self.manifest_digest)?;
        w.tpm2b(&self.boot_pubkey.x)?;
        w.tpm2b(&self.boot_pubkey.y)?;
        w.tpm2b(&self.policy_ref)?;
        encode_pcr_selection_list(&self.pcrs, &mut w)?;
        w.tpm2b(&self.approved_policy)?;
        w.u16(self.signature.hash_alg)?;
        w.tpm2b(&self.signature.r)?;
        w.tpm2b(&self.signature.s)?;
        Ok(w.into_vec())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_BOOT_POLICY_BYTES {
            return Err(TpmError::BoundedLimit("boot policy exceeds size bound"));
        }
        let mut r = Reader::new(bytes);
        if &r.array::<8>()? != BOOT_POLICY_V2_MAGIC {
            return Err(TpmError::Framing("boot policy bad magic"));
        }
        let rel_bytes = r.tpm2b(MAX_RELEASE_LEN)?;
        let release = std::str::from_utf8(&rel_bytes)
            .map_err(|_| TpmError::Framing("boot policy release not UTF-8"))?
            .to_string();
        if !release_ok(&release) {
            return Err(TpmError::Framing("boot policy invalid release"));
        }
        let manifest_digest = r.array::<32>()?;
        let x = r.tpm2b(MAX_DIGEST_SIZE)?;
        let y = r.tpm2b(MAX_DIGEST_SIZE)?;
        let policy_ref = r.tpm2b(MAX_POLICY_REF_LEN)?;
        let pcrs = decode_pcr_selection_list(&mut r)?;
        let approved_policy = r.tpm2b(MAX_DIGEST_SIZE)?;
        let hash_alg = r.u16()?;
        let sig_r = r.tpm2b(MAX_DIGEST_SIZE)?;
        let sig_s = r.tpm2b(MAX_DIGEST_SIZE)?;
        r.end()?;
        Ok(Self {
            release,
            manifest_digest,
            boot_pubkey: TpmsEccPoint { x, y },
            policy_ref,
            pcrs,
            approved_policy,
            signature: EcdsaSignature {
                hash_alg,
                r: sig_r,
                s: sig_s,
            },
        })
    }
}

// ── Strict root.toml parser for `"boot"` keys ────────────────────────────────

#[derive(Default)]
struct ParsedKeyBlock {
    pem: Option<String>,
    roles: Option<Vec<String>>,
    prefixes: Option<Vec<String>>,
    kinds: Option<Vec<String>>,
    devices: Option<bool>,
    until: Option<u64>,
}

/// Strictly parse an Opifex `root.toml` (`atrium-catalog-root/1`) and return
/// all authorized P-256 `"boot"` keys. Fails closed on any unknown role,
/// mixed role on a `"boot"` or `"root"` key, package scopes on a `"boot"` key,
/// duplicate fields, malformed TOML syntax, or missing `"boot"` keys.
pub fn parse_root_toml_boot_keys(text: &str) -> Result<Vec<VerifyingKey>> {
    if text.len() > MAX_ROOT_TOML_BYTES {
        return Err(TpmError::BoundedLimit("root.toml exceeds size cap"));
    }

    let mut schema: Option<String> = None;
    let mut name: Option<String> = None;
    let mut version: Option<u64> = None;
    let mut expires: Option<u64> = None;
    let mut threshold: Option<usize> = None;
    let mut keys: Vec<ParsedKeyBlock> = Vec::new();
    let mut cur: Option<ParsedKeyBlock> = None;

    let mut chars = text.char_indices().peekable();
    while let Some(&(idx, ch)) = chars.peek() {
        if ch.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        if ch == '#' {
            for (_, c) in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            continue;
        }
        if text.get(idx..).is_some_and(|s| s.starts_with("[[key]]")) {
            for _ in 0..7 {
                chars.next();
            }
            skip_ws_and_comment_to_eol(&mut chars)?;
            if let Some(prev) = cur.take() {
                keys.push(prev);
            }
            if keys.len() >= 64 {
                return Err(TpmError::BoundedLimit("root.toml too many keys"));
            }
            cur = Some(ParsedKeyBlock::default());
            continue;
        }
        if ch == '[' {
            return Err(TpmError::Framing("root.toml unexpected table header"));
        }

        // Parse `key = value`
        let key_name = parse_bare_key(&mut chars)?;
        skip_inline_ws(&mut chars);
        if chars.next().map(|(_, c)| c) != Some('=') {
            return Err(TpmError::Framing("root.toml expected '='"));
        }
        skip_inline_ws(&mut chars);

        match cur.as_mut() {
            None => match key_name.as_str() {
                "schema" => {
                    if schema.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate schema"));
                    }
                    schema = Some(parse_toml_string(text, &mut chars)?);
                }
                "name" => {
                    if name.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate name"));
                    }
                    name = Some(parse_toml_string(text, &mut chars)?);
                }
                "version" => {
                    if version.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate version"));
                    }
                    version = Some(parse_toml_u64(&mut chars)?);
                }
                "expires" => {
                    if expires.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate expires"));
                    }
                    expires = Some(parse_toml_u64(&mut chars)?);
                }
                "threshold" => {
                    if threshold.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate threshold"));
                    }
                    let v = parse_toml_u64(&mut chars)?;
                    threshold = Some(
                        usize::try_from(v)
                            .map_err(|_| TpmError::Framing("root.toml threshold overflow"))?,
                    );
                }
                _ => return Err(TpmError::Framing("root.toml unknown header field")),
            },
            Some(blk) => match key_name.as_str() {
                "pem" => {
                    if blk.pem.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate pem"));
                    }
                    blk.pem = Some(parse_toml_string(text, &mut chars)?);
                }
                "roles" => {
                    if blk.roles.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate roles"));
                    }
                    blk.roles = Some(parse_toml_string_array(text, &mut chars)?);
                }
                "prefixes" => {
                    if blk.prefixes.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate prefixes"));
                    }
                    blk.prefixes = Some(parse_toml_string_array(text, &mut chars)?);
                }
                "kinds" => {
                    if blk.kinds.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate kinds"));
                    }
                    blk.kinds = Some(parse_toml_string_array(text, &mut chars)?);
                }
                "devices" => {
                    if blk.devices.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate devices"));
                    }
                    blk.devices = Some(parse_toml_bool(&mut chars)?);
                }
                "until" => {
                    if blk.until.is_some() {
                        return Err(TpmError::Framing("root.toml duplicate until"));
                    }
                    blk.until = Some(parse_toml_u64(&mut chars)?);
                }
                _ => return Err(TpmError::Framing("root.toml unknown key field")),
            },
        }
        skip_ws_and_comment_to_eol(&mut chars)?;
    }

    if let Some(last) = cur.take() {
        keys.push(last);
    }
    if schema.as_deref() != Some("atrium-catalog-root/1") {
        return Err(TpmError::Framing("root.toml bad schema"));
    }
    if name.is_none() || version.is_none() || expires.is_none() {
        return Err(TpmError::Framing("root.toml missing required header field"));
    }

    let mut seen_ids = HashSet::new();
    let mut root_count = 0usize;
    let mut catalog_count = 0usize;
    let mut platform_count = 0usize;
    let mut active_platform_count = 0usize;
    let mut boot_keys = Vec::new();

    for blk in keys {
        let pem = blk.pem.ok_or(TpmError::Framing("root.toml key missing pem"))?;
        let roles = blk
            .roles
            .ok_or(TpmError::Framing("root.toml key missing roles"))?;
        let prefixes = blk.prefixes.unwrap_or_default();
        let kinds = blk.kinds.unwrap_or_default();
        let devices = blk.devices.unwrap_or(false);
        if roles.is_empty() {
            return Err(TpmError::Framing("root.toml key has empty roles"));
        }
        let vk = VerifyingKey::from_public_key_pem(&pem)
            .map_err(|_| TpmError::Crypto("root.toml invalid public key PEM"))?;
        let kid = verifying_key_id_hex(&vk)?;
        if !seen_ids.insert(kid) {
            return Err(TpmError::Framing("root.toml duplicate key"));
        }

        let mut role_set = HashSet::new();
        for r in &roles {
            if !["root", "catalog", "platform", "boot"].contains(&r.as_str()) {
                return Err(TpmError::Framing("root.toml unknown role"));
            }
            if !role_set.insert(r.as_str()) {
                return Err(TpmError::Framing("root.toml duplicate role"));
            }
        }
        for k in &kinds {
            if !["app", "service", "layer", "font", "driver", "firmware", "runtime"]
                .contains(&k.as_str())
            {
                return Err(TpmError::Framing("root.toml unknown kind"));
            }
        }
        if roles.iter().any(|r| r == "root") {
            if roles.len() > 1 {
                return Err(TpmError::Framing("root.toml root key has extra role"));
            }
            root_count += 1;
        }
        if roles.iter().any(|r| r == "catalog") {
            catalog_count += 1;
        }
        if roles.iter().any(|r| r == "platform") {
            platform_count += 1;
            if blk.until.is_none() {
                active_platform_count += 1;
            }
        }
        if blk.until.is_some() && roles != ["platform"] {
            return Err(TpmError::Framing("root.toml until on non-platform key"));
        }
        if roles.iter().any(|r| r == "boot") {
            if roles.len() > 1 {
                return Err(TpmError::Framing("root.toml boot key has extra role"));
            }
            if !prefixes.is_empty() || !kinds.is_empty() || devices {
                return Err(TpmError::Framing(
                    "root.toml boot key cannot carry package scopes",
                ));
            }
            boot_keys.push(vk);
        }
    }

    let thr = threshold.unwrap_or(0);
    if thr == 0 || thr > root_count {
        return Err(TpmError::Framing("root.toml invalid threshold"));
    }
    if catalog_count == 0 {
        return Err(TpmError::Framing("root.toml missing catalog key"));
    }
    if platform_count > 0 && active_platform_count == 0 {
        return Err(TpmError::Framing("root.toml every platform key retired"));
    }
    if boot_keys.is_empty() {
        return Err(TpmError::Crypto("root.toml contains no boot keys"));
    }

    Ok(boot_keys)
}

fn skip_inline_ws(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) {
    while let Some(&(_, c)) = chars.peek() {
        if c == ' ' || c == '\t' {
            chars.next();
        } else {
            break;
        }
    }
}

fn skip_ws_and_comment_to_eol(
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
) -> Result<()> {
    skip_inline_ws(chars);
    match chars.peek() {
        None => Ok(()),
        Some(&(_, '\n')) => {
            chars.next();
            Ok(())
        }
        Some(&(_, '\r')) => {
            chars.next();
            if chars.peek().map(|&(_, c)| c) == Some('\n') {
                chars.next();
            }
            Ok(())
        }
        Some(&(_, '#')) => {
            for (_, c) in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            Ok(())
        }
        _ => Err(TpmError::Framing("root.toml unexpected trailing token")),
    }
}

fn parse_bare_key(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) -> Result<String> {
    let mut s = String::new();
    while let Some(&(_, c)) = chars.peek() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            s.push(c);
            chars.next();
        } else {
            break;
        }
    }
    if s.is_empty() || s.len() > 32 {
        return Err(TpmError::Framing("root.toml invalid key name"));
    }
    Ok(s)
}

fn parse_toml_u64(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) -> Result<u64> {
    let mut s = String::new();
    while let Some(&(_, c)) = chars.peek() {
        if c.is_ascii_digit() {
            s.push(c);
            chars.next();
        } else if c == '_' {
            chars.next();
        } else {
            break;
        }
    }
    s.parse::<u64>()
        .map_err(|_| TpmError::Framing("root.toml invalid integer"))
}

fn parse_toml_bool(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) -> Result<bool> {
    let mut s = String::new();
    while let Some(&(_, c)) = chars.peek() {
        if c.is_ascii_alphabetic() {
            s.push(c);
            chars.next();
        } else {
            break;
        }
    }
    match s.as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(TpmError::Framing("root.toml invalid boolean")),
    }
}

fn parse_toml_string(
    text: &str,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
) -> Result<String> {
    let &(idx, quote) = chars
        .peek()
        .ok_or(TpmError::Framing("root.toml expected string"))?;
    if quote == '"' {
        if text.get(idx..).is_some_and(|s| s.starts_with("\"\"\"")) {
            for _ in 0..3 {
                chars.next();
            }
            if chars.peek().map(|&(_, c)| c) == Some('\r') {
                chars.next();
            }
            if chars.peek().map(|&(_, c)| c) == Some('\n') {
                chars.next();
            }
            let mut out = String::new();
            while let Some((i, c)) = chars.next() {
                if c == '"' && text.get(i..).is_some_and(|s| s.starts_with("\"\"\"")) {
                    chars.next();
                    chars.next();
                    return Ok(out);
                }
                if c == '\\' {
                    out.push(unescape_char(chars)?);
                } else {
                    out.push(c);
                }
                if out.len() > 8192 {
                    return Err(TpmError::BoundedLimit("root.toml string exceeds cap"));
                }
            }
            return Err(TpmError::Framing("root.toml unterminated multiline string"));
        }
        chars.next();
        let mut out = String::new();
        while let Some((_, c)) = chars.next() {
            if c == '"' {
                return Ok(out);
            }
            if c == '\n' {
                return Err(TpmError::Framing("root.toml newline in single-line string"));
            }
            if c == '\\' {
                out.push(unescape_char(chars)?);
            } else {
                out.push(c);
            }
            if out.len() > 8192 {
                return Err(TpmError::BoundedLimit("root.toml string exceeds cap"));
            }
        }
        Err(TpmError::Framing("root.toml unterminated string"))
    } else if quote == '\'' {
        if text.get(idx..).is_some_and(|s| s.starts_with("'''")) {
            for _ in 0..3 {
                chars.next();
            }
            if chars.peek().map(|&(_, c)| c) == Some('\r') {
                chars.next();
            }
            if chars.peek().map(|&(_, c)| c) == Some('\n') {
                chars.next();
            }
            let mut out = String::new();
            while let Some((i, c)) = chars.next() {
                if c == '\'' && text.get(i..).is_some_and(|s| s.starts_with("'''")) {
                    chars.next();
                    chars.next();
                    return Ok(out);
                }
                out.push(c);
                if out.len() > 8192 {
                    return Err(TpmError::BoundedLimit("root.toml string exceeds cap"));
                }
            }
            return Err(TpmError::Framing("root.toml unterminated multiline literal string"));
        }
        chars.next();
        let mut out = String::new();
        for (_, c) in chars.by_ref() {
            if c == '\'' {
                return Ok(out);
            }
            if c == '\n' {
                return Err(TpmError::Framing("root.toml newline in literal string"));
            }
            out.push(c);
            if out.len() > 8192 {
                return Err(TpmError::BoundedLimit("root.toml string exceeds cap"));
            }
        }
        Err(TpmError::Framing("root.toml unterminated literal string"))
    } else {
        Err(TpmError::Framing("root.toml expected quoted string"))
    }
}

fn unescape_char(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) -> Result<char> {
    let (_, esc) = chars
        .next()
        .ok_or(TpmError::Framing("root.toml trailing backslash"))?;
    match esc {
        'n' => Ok('\n'),
        'r' => Ok('\r'),
        't' => Ok('\t'),
        '\\' => Ok('\\'),
        '"' => Ok('"'),
        _ => Err(TpmError::Framing("root.toml unsupported string escape")),
    }
}

fn parse_toml_string_array(
    text: &str,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
) -> Result<Vec<String>> {
    if chars.next().map(|(_, c)| c) != Some('[') {
        return Err(TpmError::Framing("root.toml expected '['"));
    }
    let mut items = Vec::new();
    loop {
        while let Some(&(_, c)) = chars.peek() {
            if c.is_ascii_whitespace() {
                chars.next();
            } else if c == '#' {
                for (_, ch) in chars.by_ref() {
                    if ch == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
        match chars.peek().map(|&(_, c)| c) {
            Some(']') => {
                chars.next();
                return Ok(items);
            }
            Some(_) => {
                if items.len() >= 64 {
                    return Err(TpmError::BoundedLimit("root.toml array exceeds cap"));
                }
                items.push(parse_toml_string(text, chars)?);
                while let Some(&(_, c)) = chars.peek() {
                    if c.is_ascii_whitespace() {
                        chars.next();
                    } else {
                        break;
                    }
                }
                match chars.peek().map(|&(_, c)| c) {
                    Some(',') => {
                        chars.next();
                    }
                    Some(']') => {}
                    _ => return Err(TpmError::Framing("root.toml expected ',' or ']'")),
                }
            }
            None => return Err(TpmError::Framing("root.toml unterminated array")),
        }
    }
}

// ── Minimal strict RFC 4648 Base64 ───────────────────────────────────────────

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(char::from(B64_ALPHABET[((n >> 18) & 0x3F) as usize]));
        out.push(char::from(B64_ALPHABET[((n >> 12) & 0x3F) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(B64_ALPHABET[((n >> 6) & 0x3F) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(B64_ALPHABET[(n & 0x3F) as usize])
        } else {
            '='
        });
    }
    out
}

pub fn b64_decode(input: &str) -> Result<Vec<u8>> {
    let s = input.trim();
    if s.is_empty() || s.len() > 4096 || s.len() % 4 != 0 {
        return Err(TpmError::Framing("invalid base64 length"));
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                if !is_last || i < 2 {
                    return Err(TpmError::Framing("invalid base64 padding"));
                }
                pad += 1;
                vals[i] = 0;
            } else {
                if pad > 0 {
                    return Err(TpmError::Framing("non-trailing base64 padding"));
                }
                vals[i] = b64_val(c)?;
            }
        }
        let n = (u32::from(vals[0]) << 18)
            | (u32::from(vals[1]) << 12)
            | (u32::from(vals[2]) << 6)
            | u32::from(vals[3]);
        out.push(((n >> 16) & 0xFF) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if pad == 0 {
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn b64_val(c: u8) -> Result<u8> {
    match c {
        b'A'..=b'Z' => Ok(c - b'A'),
        b'a'..=b'z' => Ok(c - b'a' + 26),
        b'0'..=b'9' => Ok(c - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(TpmError::Framing("invalid base64 character")),
    }
}
