//! `atrium-klp-sig/1` canonical envelope, NT_GNU_BUILD_ID extraction,
//! and ECDSA P-256 signing / verification.

use std::fs;
use std::path::Path;

use object::{Object, ObjectSection};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{DerSignature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePublicKey};
use p256::SecretKey;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::abi::{
    KLP_MAX_ELF_SIZE, KLP_MAX_SIG_SIZE, KLP_SIG_DOMAIN_SEP, KLP_SIG_ENVELOPE_SIZE,
    KLP_SIG_KIND_KLP, KLP_SIG_KIND_KMOD, KLP_SIG_MAGIC, KLP_SIG_MAX_DER_LEN,
    KLP_SIG_MAX_KEY_ID_LEN, KLP_SIG_MAX_TARGET_NAME_LEN, KLP_SIG_SIGNED_PREFIX_LEN,
    KLP_SIG_VERSION,
};

#[derive(Debug, Error)]
pub enum SigError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid signature envelope: {0}")]
    InvalidEnvelope(String),
    #[error("invalid key: {0}")]
    InvalidKey(String),
    #[error("signature verification failed: {0}")]
    VerifyFailed(String),
    #[error("ELF parse/build-id error: {0}")]
    BuildId(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum EnvelopeKind {
    Klp = KLP_SIG_KIND_KLP,
    Kmod = KLP_SIG_KIND_KMOD,
}

impl EnvelopeKind {
    pub fn from_u32(v: u32) -> Result<Self, SigError> {
        match v {
            KLP_SIG_KIND_KLP => Ok(Self::Klp),
            KLP_SIG_KIND_KMOD => Ok(Self::Kmod),
            _ => Err(SigError::InvalidEnvelope(format!(
                "unsupported envelope kind {v}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigEnvelope {
    pub version: u32,
    pub kind: EnvelopeKind,
    pub patch_epoch: u64,
    pub target_name: String,
    pub target_build_id: Vec<u8>,
    pub payload_len: u64,
    pub payload_sha256: [u8; 32],
    pub key_id: String,
    pub sig_der: Vec<u8>,
}

pub fn validate_target_name(name: &str) -> Result<(), SigError> {
    if name.is_empty() || name.len() > KLP_SIG_MAX_TARGET_NAME_LEN {
        return Err(SigError::InvalidEnvelope(format!(
            "target_name length {} out of range 1..={KLP_SIG_MAX_TARGET_NAME_LEN}",
            name.len()
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(SigError::InvalidEnvelope(format!(
            "target_name '{name}' contains disallowed characters"
        )));
    }
    Ok(())
}

pub fn validate_key_id(key_id: &str) -> Result<(), SigError> {
    if key_id.is_empty() || key_id.len() > KLP_SIG_MAX_KEY_ID_LEN {
        return Err(SigError::InvalidEnvelope(format!(
            "key_id length {} out of range 1..={KLP_SIG_MAX_KEY_ID_LEN}",
            key_id.len()
        )));
    }
    if !key_id
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(SigError::InvalidEnvelope(format!(
            "key_id '{key_id}' must be lowercase ASCII hex"
        )));
    }
    Ok(())
}

pub fn validate_build_id(build_id: &[u8]) -> Result<(), SigError> {
    if build_id.len() != 20 && build_id.len() != 32 {
        return Err(SigError::InvalidEnvelope(format!(
            "target_build_id_len {} must be 20 (SHA-1) or 32 (SHA-256)",
            build_id.len()
        )));
    }
    Ok(())
}

impl SigEnvelope {
    /// Encode the canonical prefix `[0..238]` covered by the signature.
    pub fn encode_signed_prefix(&self) -> Result<[u8; KLP_SIG_SIGNED_PREFIX_LEN], SigError> {
        validate_target_name(&self.target_name)?;
        validate_build_id(&self.target_build_id)?;
        validate_key_id(&self.key_id)?;
        if self.version != KLP_SIG_VERSION {
            return Err(SigError::InvalidEnvelope(format!(
                "unsupported version {}",
                self.version
            )));
        }
        if self.payload_len == 0 || self.payload_len > KLP_MAX_ELF_SIZE as u64 {
            return Err(SigError::InvalidEnvelope(format!(
                "payload_len {} out of range 1..={KLP_MAX_ELF_SIZE}",
                self.payload_len
            )));
        }

        let mut buf = [0u8; KLP_SIG_SIGNED_PREFIX_LEN];
        buf[0..16].copy_from_slice(KLP_SIG_MAGIC);
        buf[16..20].copy_from_slice(&self.version.to_be_bytes());
        buf[20..24].copy_from_slice(&(self.kind as u32).to_be_bytes());
        buf[24..32].copy_from_slice(&self.patch_epoch.to_be_bytes());

        let tlen = self.target_name.len() as u16;
        buf[32..34].copy_from_slice(&tlen.to_be_bytes());
        buf[34..34 + self.target_name.len()].copy_from_slice(self.target_name.as_bytes());

        let blen = self.target_build_id.len() as u16;
        buf[98..100].copy_from_slice(&blen.to_be_bytes());
        buf[100..100 + self.target_build_id.len()].copy_from_slice(&self.target_build_id);

        buf[132..140].copy_from_slice(&self.payload_len.to_be_bytes());
        buf[140..172].copy_from_slice(&self.payload_sha256);

        let klen = self.key_id.len() as u16;
        buf[172..174].copy_from_slice(&klen.to_be_bytes());
        buf[174..174 + self.key_id.len()].copy_from_slice(self.key_id.as_bytes());

        Ok(buf)
    }

    /// Encode the full 320-byte canonical `atrium-klp-sig/1` envelope.
    pub fn to_bytes(&self) -> Result<[u8; KLP_SIG_ENVELOPE_SIZE], SigError> {
        if self.sig_der.is_empty() || self.sig_der.len() > KLP_SIG_MAX_DER_LEN {
            return Err(SigError::InvalidEnvelope(format!(
                "sig_der_len {} out of range 1..={KLP_SIG_MAX_DER_LEN}",
                self.sig_der.len()
            )));
        }
        let prefix = self.encode_signed_prefix()?;
        let mut out = [0u8; KLP_SIG_ENVELOPE_SIZE];
        out[..KLP_SIG_SIGNED_PREFIX_LEN].copy_from_slice(&prefix);
        let slen = self.sig_der.len() as u16;
        out[238..240].copy_from_slice(&slen.to_be_bytes());
        out[240..240 + self.sig_der.len()].copy_from_slice(&self.sig_der);
        Ok(out)
    }

    /// Parse and strictly validate a canonical `atrium-klp-sig/1` envelope.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SigError> {
        if bytes.len() > KLP_MAX_SIG_SIZE {
            return Err(SigError::InvalidEnvelope(format!(
                "envelope length {} exceeds KLP_MAX_SIG_SIZE ({KLP_MAX_SIG_SIZE})",
                bytes.len()
            )));
        }
        if bytes.len() != KLP_SIG_ENVELOPE_SIZE {
            return Err(SigError::InvalidEnvelope(format!(
                "expected exact {KLP_SIG_ENVELOPE_SIZE}-byte envelope, got {} bytes",
                bytes.len()
            )));
        }
        if &bytes[0..16] != KLP_SIG_MAGIC {
            return Err(SigError::InvalidEnvelope("bad magic".into()));
        }
        let version = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        if version != KLP_SIG_VERSION {
            return Err(SigError::InvalidEnvelope(format!(
                "unsupported version {version}"
            )));
        }
        let kind = EnvelopeKind::from_u32(u32::from_be_bytes(bytes[20..24].try_into().unwrap()))?;
        let patch_epoch = u64::from_be_bytes(bytes[24..32].try_into().unwrap());

        let target_name_len = u16::from_be_bytes(bytes[32..34].try_into().unwrap()) as usize;
        if target_name_len == 0 || target_name_len > KLP_SIG_MAX_TARGET_NAME_LEN {
            return Err(SigError::InvalidEnvelope(format!(
                "target_name_len {target_name_len} out of range"
            )));
        }
        if bytes[34 + target_name_len..98].iter().any(|&b| b != 0) {
            return Err(SigError::InvalidEnvelope(
                "non-zero padding in target_name".into(),
            ));
        }
        let target_name = std::str::from_utf8(&bytes[34..34 + target_name_len])
            .map_err(|_| SigError::InvalidEnvelope("non-UTF8 target_name".into()))?
            .to_owned();
        validate_target_name(&target_name)?;

        let target_build_id_len = u16::from_be_bytes(bytes[98..100].try_into().unwrap()) as usize;
        if target_build_id_len != 20 && target_build_id_len != 32 {
            return Err(SigError::InvalidEnvelope(format!(
                "target_build_id_len {target_build_id_len} must be 20 or 32"
            )));
        }
        if bytes[100 + target_build_id_len..132].iter().any(|&b| b != 0) {
            return Err(SigError::InvalidEnvelope(
                "non-zero padding in target_build_id".into(),
            ));
        }
        let target_build_id = bytes[100..100 + target_build_id_len].to_vec();

        let payload_len = u64::from_be_bytes(bytes[132..140].try_into().unwrap());
        if payload_len == 0 || payload_len > KLP_MAX_ELF_SIZE as u64 {
            return Err(SigError::InvalidEnvelope(format!(
                "payload_len {payload_len} out of range"
            )));
        }
        let mut payload_sha256 = [0u8; 32];
        payload_sha256.copy_from_slice(&bytes[140..172]);

        let key_id_len = u16::from_be_bytes(bytes[172..174].try_into().unwrap()) as usize;
        if key_id_len == 0 || key_id_len > KLP_SIG_MAX_KEY_ID_LEN {
            return Err(SigError::InvalidEnvelope(format!(
                "key_id_len {key_id_len} out of range"
            )));
        }
        if bytes[174 + key_id_len..238].iter().any(|&b| b != 0) {
            return Err(SigError::InvalidEnvelope(
                "non-zero padding in key_id".into(),
            ));
        }
        let key_id = std::str::from_utf8(&bytes[174..174 + key_id_len])
            .map_err(|_| SigError::InvalidEnvelope("non-UTF8 key_id".into()))?
            .to_owned();
        validate_key_id(&key_id)?;

        let sig_der_len = u16::from_be_bytes(bytes[238..240].try_into().unwrap()) as usize;
        if sig_der_len == 0 || sig_der_len > KLP_SIG_MAX_DER_LEN {
            return Err(SigError::InvalidEnvelope(format!(
                "sig_der_len {sig_der_len} out of range"
            )));
        }
        if bytes[240 + sig_der_len..320].iter().any(|&b| b != 0) {
            return Err(SigError::InvalidEnvelope(
                "non-zero padding in sig_der".into(),
            ));
        }
        let sig_der = bytes[240..240 + sig_der_len].to_vec();

        Ok(Self {
            version,
            kind,
            patch_epoch,
            target_name,
            target_build_id,
            payload_len,
            payload_sha256,
            key_id,
            sig_der,
        })
    }
}

/// Compute the domain-separated message input `"atrium-klp-sig/1\0" || prefix[0..238]`.
pub fn domain_separated_message(prefix: &[u8; KLP_SIG_SIGNED_PREFIX_LEN]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(KLP_SIG_DOMAIN_SEP.len() + prefix.len());
    msg.extend_from_slice(KLP_SIG_DOMAIN_SEP);
    msg.extend_from_slice(prefix);
    msg
}

/// Compute the canonical `key_id` for a P-256 public key: lowercase hex SHA-256 of SPKI DER.
pub fn derive_key_id(vk: &VerifyingKey) -> Result<String, SigError> {
    let spki_der = vk
        .to_public_key_der()
        .map_err(|e| SigError::InvalidKey(format!("SPKI encode failed: {e}")))?;
    let digest = Sha256::digest(spki_der.as_bytes());
    Ok(hex::encode(digest))
}

/// Load a P-256 signing key from either PKCS#8 PEM or SEC1 EC PEM.
pub fn load_signing_key_pem(pem: &str) -> Result<SigningKey, SigError> {
    if let Ok(sk) = SigningKey::from_pkcs8_pem(pem) {
        return Ok(sk);
    }
    if let Ok(secret) = SecretKey::from_sec1_pem(pem) {
        return Ok(SigningKey::from(secret));
    }
    Err(SigError::InvalidKey(
        "expected P-256 PKCS#8 or SEC1 private key PEM".into(),
    ))
}

/// Load a P-256 verifying key from SPKI PEM (`-----BEGIN PUBLIC KEY-----`).
pub fn load_verifying_key_pem(pem: &str) -> Result<VerifyingKey, SigError> {
    VerifyingKey::from_public_key_pem(pem)
        .map_err(|e| SigError::InvalidKey(format!("invalid P-256 SPKI PEM: {e}")))
}

/// Extract `NT_GNU_BUILD_ID` (20-byte SHA-1 or 32-byte SHA-256) from an ELF binary.
pub fn read_elf_build_id(elf_bytes: &[u8]) -> Result<Vec<u8>, SigError> {
    let obj = object::File::parse(elf_bytes)
        .map_err(|e| SigError::BuildId(format!("failed to parse ELF: {e}")))?;

    if let Ok(Some(id)) = obj.build_id() {
        validate_build_id(id).map_err(|e| SigError::BuildId(e.to_string()))?;
        return Ok(id.to_vec());
    }

    // Fallback: scan SHT_NOTE sections manually if build_id() returned None.
    for sec in obj.sections() {
        if sec.name() == Ok(".note.gnu.build-id") {
            if let Ok(data) = sec.data() {
                if let Some(id) = parse_gnu_build_id_note(data) {
                    validate_build_id(&id).map_err(|e| SigError::BuildId(e.to_string()))?;
                    return Ok(id);
                }
            }
        }
    }

    Err(SigError::BuildId(
        "target ELF does not contain an NT_GNU_BUILD_ID note".into(),
    ))
}

fn parse_gnu_build_id_note(data: &[u8]) -> Option<Vec<u8>> {
    let mut off = 0usize;
    while off + 12 <= data.len() {
        let namesz = u32::from_le_bytes(data[off..off + 4].try_into().ok()?) as usize;
        let descsz = u32::from_le_bytes(data[off + 4..off + 8].try_into().ok()?) as usize;
        let ntype = u32::from_le_bytes(data[off + 8..off + 12].try_into().ok()?);
        off += 12;
        let name_aligned = (namesz + 3) & !3;
        let desc_aligned = (descsz + 3) & !3;
        if off + name_aligned + desc_aligned > data.len() {
            return None;
        }
        let name = &data[off..off + namesz];
        let desc = &data[off + name_aligned..off + name_aligned + descsz];
        if ntype == 3 && name == b"GNU\0" {
            return Some(desc.to_vec());
        }
        off += name_aligned + desc_aligned;
    }
    None
}

/// Sign a `.klp.ko` (or `.ko`) payload into a 320-byte canonical `atrium-klp-sig/1` envelope.
#[allow(clippy::too_many_arguments)]
pub fn sign_payload(
    payload_bytes: &[u8],
    target_name: &str,
    target_build_id: &[u8],
    kind: EnvelopeKind,
    patch_epoch: u64,
    signing_key: &SigningKey,
    key_id_override: Option<&str>,
) -> Result<[u8; KLP_SIG_ENVELOPE_SIZE], SigError> {
    if payload_bytes.is_empty() || payload_bytes.len() > KLP_MAX_ELF_SIZE {
        return Err(SigError::InvalidEnvelope(format!(
            "payload size {} out of bounds (1..={KLP_MAX_ELF_SIZE})",
            payload_bytes.len()
        )));
    }
    validate_target_name(target_name)?;
    validate_build_id(target_build_id)?;

    let vk = VerifyingKey::from(signing_key);
    let key_id = match key_id_override {
        Some(id) => {
            validate_key_id(id)?;
            id.to_owned()
        }
        None => derive_key_id(&vk)?,
    };

    let payload_sha256: [u8; 32] = Sha256::digest(payload_bytes).into();
    let mut env = SigEnvelope {
        version: KLP_SIG_VERSION,
        kind,
        patch_epoch,
        target_name: target_name.to_owned(),
        target_build_id: target_build_id.to_vec(),
        payload_len: payload_bytes.len() as u64,
        payload_sha256,
        key_id,
        sig_der: Vec::new(),
    };
    let prefix = env.encode_signed_prefix()?;
    let msg = domain_separated_message(&prefix);
    let sig: DerSignature = signing_key.sign(&msg);
    let sig_bytes = sig.as_bytes();
    if sig_bytes.is_empty() || sig_bytes.len() > KLP_SIG_MAX_DER_LEN {
        return Err(SigError::InvalidEnvelope(format!(
            "DER signature length {} exceeds {KLP_SIG_MAX_DER_LEN}",
            sig_bytes.len()
        )));
    }
    env.sig_der = sig_bytes.to_vec();
    env.to_bytes()
}

/// Verify a canonical `atrium-klp-sig/1` envelope against payload bytes, target metadata, and P-256 public key.
pub fn verify_envelope(
    envelope_bytes: &[u8],
    payload_bytes: &[u8],
    expected_target_name: Option<&str>,
    expected_build_id: Option<&[u8]>,
    min_epoch: u64,
    verifying_key: &VerifyingKey,
) -> Result<SigEnvelope, SigError> {
    let env = SigEnvelope::from_bytes(envelope_bytes)?;

    if payload_bytes.len() as u64 != env.payload_len {
        return Err(SigError::VerifyFailed(format!(
            "payload length mismatch: got {}, envelope claims {}",
            payload_bytes.len(),
            env.payload_len
        )));
    }
    let actual_sha: [u8; 32] = Sha256::digest(payload_bytes).into();
    if actual_sha != env.payload_sha256 {
        return Err(SigError::VerifyFailed(
            "payload SHA-256 digest mismatch".into(),
        ));
    }
    if let Some(expected_name) = expected_target_name {
        if env.target_name != expected_name {
            return Err(SigError::VerifyFailed(format!(
                "target_name mismatch: envelope '{}', expected '{expected_name}'",
                env.target_name
            )));
        }
    }
    if let Some(expected_bid) = expected_build_id {
        if env.target_build_id.as_slice() != expected_bid {
            return Err(SigError::VerifyFailed(
                "target_build_id mismatch against target ELF".into(),
            ));
        }
    }
    match env.kind {
        EnvelopeKind::Klp => {
            if env.patch_epoch <= min_epoch {
                return Err(SigError::VerifyFailed(format!(
                    "rollback rejected: KLP patch_epoch {} <= min_epoch {min_epoch}",
                    env.patch_epoch
                )));
            }
        }
        EnvelopeKind::Kmod => {
            if env.patch_epoch < min_epoch {
                return Err(SigError::VerifyFailed(format!(
                    "rollback rejected: KMOD patch_epoch {} < min_epoch {min_epoch}",
                    env.patch_epoch
                )));
            }
        }
    }

    let prefix = env.encode_signed_prefix()?;
    let msg = domain_separated_message(&prefix);
    let sig = DerSignature::from_bytes(&env.sig_der)
        .map_err(|e| SigError::VerifyFailed(format!("malformed ASN.1 DER signature: {e}")))?;
    let sig = p256::ecdsa::Signature::from_der(sig.as_bytes())
        .map_err(|e| SigError::VerifyFailed(format!("invalid ECDSA signature: {e}")))?;
    verifying_key
        .verify(&msg, &sig)
        .map_err(|_| SigError::VerifyFailed("ECDSA P-256 signature invalid".into()))?;

    Ok(env)
}

pub fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, SigError> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(SigError::InvalidEnvelope(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(SigError::InvalidEnvelope(format!(
            "{} size {} exceeds limit {max_bytes}",
            path.display(),
            meta.len()
        )));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.by_ref().take((max_bytes as u64) + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(SigError::InvalidEnvelope(format!(
            "{} exceeds limit {max_bytes}",
            path.display()
        )));
    }
    Ok(buf)
}
