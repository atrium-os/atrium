//! `atrium-klp-sig/1` canonical envelope, NT_GNU_BUILD_ID extraction,
//! and ECDSA P-256 signing / verification.

use std::fs;
use std::path::Path;

use object::{Object, ObjectSection};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{DerSignature, Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePublicKey};
use p256::SecretKey;
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const KLP_MAX_KEY_FILE_BYTES: usize = 16 * 1024;
pub const KLP_KEYREF_MAX_MODULE_LEN: usize = 4096;
pub const KLP_KEYREF_MAX_SERIAL_LEN: usize = 256;
pub const KLP_KEYREF_MAX_ID_LEN: usize = 128;
pub const KLP_KEYREF_MAX_PUBLIC_LINE_LEN: usize = 4096;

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

pub(crate) fn parse_gnu_build_id_note_slice(data: &[u8]) -> Option<&[u8]> {
    let mut off = 0usize;
    while data.len().saturating_sub(off) >= 12 {
        let namesz = u32::from_le_bytes(data[off..off + 4].try_into().ok()?) as usize;
        let descsz = u32::from_le_bytes(data[off + 4..off + 8].try_into().ok()?) as usize;
        let ntype = u32::from_le_bytes(data[off + 8..off + 12].try_into().ok()?);
        off += 12;
        let name_aligned = namesz.checked_add(3)? & !3;
        let desc_aligned = descsz.checked_add(3)? & !3;
        let desc_off = off.checked_add(name_aligned)?;
        let next_off = desc_off.checked_add(desc_aligned)?;
        if next_off > data.len() {
            return None;
        }
        let name = &data[off..off + namesz];
        let desc = &data[desc_off..desc_off + descsz];
        if ntype == 3 && name == b"GNU\0" {
            return Some(desc);
        }
        off = next_off;
    }
    None
}

fn parse_gnu_build_id_note(data: &[u8]) -> Option<Vec<u8>> {
    parse_gnu_build_id_note_slice(data).map(|s| s.to_vec())
}

/// Abstract P-256 ECDSA (SHA-256 prehash) signer for `atrium-klp-sig/1` envelopes.
pub trait KlpSigner {
    /// Return the signer's P-256 verifying key (used to derive `key_id` and self-verify).
    fn verifying_key(&self) -> Result<VerifyingKey, SigError>;

    /// Sign `msg` (already domain-separated) with ECDSA P-256 SHA-256, returning ASN.1 DER bytes.
    fn sign_der(&self, msg: &[u8]) -> Result<Vec<u8>, SigError>;
}

impl KlpSigner for SigningKey {
    fn verifying_key(&self) -> Result<VerifyingKey, SigError> {
        Ok(VerifyingKey::from(self))
    }

    fn sign_der(&self, msg: &[u8]) -> Result<Vec<u8>, SigError> {
        let sig: DerSignature = self.sign(msg);
        Ok(sig.as_bytes().to_vec())
    }
}

#[cfg(feature = "token-signing")]
#[derive(Debug, Clone, PartialEq)]
pub enum KeyRefKind {
    /// PKCS#11 hardware token reference (`atrium-token-key = 1`).
    Pkcs11(portcullis_token::KeyRef),
    /// Arca / OpenSSH agent key reference (`atrium-agent-key = 1`).
    Agent(portcullis_token::agent::AgentKey),
}

#[cfg(feature = "token-signing")]
#[derive(Debug, Clone, PartialEq)]
pub enum KeySource {
    /// Inline PEM private key (PKCS#8 or SEC1).
    Pem,
    /// External hardware token or SSH-agent reference.
    KeyRef(KeyRefKind),
}

/// Validate raw key/KeyRef text length and control/NUL invariants before parsing.
pub fn validate_key_text_bounds(text: &str) -> Result<(), SigError> {
    if text.len() > KLP_MAX_KEY_FILE_BYTES {
        return Err(SigError::InvalidKey(format!(
            "key file length {} exceeds limit {KLP_MAX_KEY_FILE_BYTES}",
            text.len()
        )));
    }
    if text.contains('\0') {
        return Err(SigError::InvalidKey("key file contains NUL byte".into()));
    }
    if text.trim().is_empty() {
        return Err(SigError::InvalidKey("empty key file".into()));
    }
    Ok(())
}

#[cfg(feature = "token-signing")]
pub fn install_token_signer() {
    portcullis_token::install();
}

#[cfg(feature = "token-signing")]
fn validate_pkcs11_keyref(r: &portcullis_token::KeyRef) -> Result<(), SigError> {
    if r.module.trim().is_empty()
        || r.module.len() > KLP_KEYREF_MAX_MODULE_LEN
        || r.module.chars().any(|c| c.is_control())
    {
        return Err(SigError::InvalidKey(
            "token key file: invalid or oversized PKCS#11 module path".into(),
        ));
    }
    if r.serial.trim().is_empty()
        || r.serial.len() > KLP_KEYREF_MAX_SERIAL_LEN
        || r.serial.chars().any(|c| c.is_control())
    {
        return Err(SigError::InvalidKey(
            "token key file: invalid or oversized token serial".into(),
        ));
    }
    if r.id.is_empty() || r.id.len() > KLP_KEYREF_MAX_ID_LEN {
        return Err(SigError::InvalidKey(
            "token key file: key id length out of bounds".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "token-signing")]
fn validate_agent_key(k: &portcullis_token::agent::AgentKey) -> Result<(), SigError> {
    if k.line().len() > KLP_KEYREF_MAX_PUBLIC_LINE_LEN
        || k.comment.len() > KLP_KEYREF_MAX_PUBLIC_LINE_LEN
        || k.comment.chars().any(|c| c.is_control())
    {
        return Err(SigError::InvalidKey(
            "agent key file: oversized or invalid public key line".into(),
        ));
    }
    VerifyingKey::from_sec1_bytes(&k.point)
        .map_err(|_| SigError::InvalidKey("agent key file: invalid P-256 point".into()))?;
    Ok(())
}

/// Parse a `KeyRef` file (`atrium-token-key = 1` or `atrium-agent-key = 1`),
/// returning `Ok(None)` when `text` is a PEM block.
#[cfg(feature = "token-signing")]
pub fn parse_key_ref(text: &str) -> Result<Option<KeyRefKind>, SigError> {
    validate_key_text_bounds(text)?;
    if text.trim_start().starts_with("-----BEGIN") {
        return Ok(None);
    }
    if let Some(res) = portcullis_token::agent::AgentRef::parse(text) {
        let k = res.map_err(SigError::InvalidKey)?;
        validate_agent_key(&k)?;
        return Ok(Some(KeyRefKind::Agent(k)));
    }
    if let Some(res) = portcullis_token::KeyRef::parse(text) {
        let r = res.map_err(SigError::InvalidKey)?;
        validate_pkcs11_keyref(&r)?;
        return Ok(Some(KeyRefKind::Pkcs11(r)));
    }
    Ok(None)
}

/// Parse a key file that is either a P-256 PEM private key or a `KeyRef`.
#[cfg(feature = "token-signing")]
pub fn parse_key_source(text: &str) -> Result<KeySource, SigError> {
    validate_key_text_bounds(text)?;
    if text.trim_start().starts_with("-----BEGIN") {
        load_signing_key_pem(text)?;
        return Ok(KeySource::Pem);
    }
    match parse_key_ref(text)? {
        Some(k) => Ok(KeySource::KeyRef(k)),
        None => Err(SigError::InvalidKey(
            "expected P-256 PEM private key or KeyRef (atrium-token-key = 1 / atrium-agent-key = 1)"
                .into(),
        )),
    }
}

/// Signer backed by `portcullis-sig` + `portcullis-token`, transparently handling
/// PEM private keys, PKCS#11 hardware token `KeyRef` files, and Arca SSH-agent `KeyRef` files.
#[cfg(feature = "token-signing")]
pub struct PortcullisKeySigner<'a> {
    key_text: &'a str,
}

#[cfg(feature = "token-signing")]
impl<'a> PortcullisKeySigner<'a> {
    pub fn new(key_text: &'a str) -> Result<Self, SigError> {
        parse_key_source(key_text)?;
        install_token_signer();
        Ok(Self { key_text })
    }
}

#[cfg(feature = "token-signing")]
impl KlpSigner for PortcullisKeySigner<'_> {
    fn verifying_key(&self) -> Result<VerifyingKey, SigError> {
        let pub_pem = portcullis_sig::public_pem(self.key_text).map_err(|e| {
            SigError::InvalidKey(format!("derive public key from signer: {e:?}"))
        })?;
        load_verifying_key_pem(&pub_pem)
    }

    fn sign_der(&self, msg: &[u8]) -> Result<Vec<u8>, SigError> {
        portcullis_sig::sign(msg, self.key_text)
            .map_err(|e| SigError::InvalidKey(format!("external signer failed: {e:?}")))
    }
}

/// Sign a `.klp.ko` (or `.ko`) payload into a 320-byte canonical `atrium-klp-sig/1` envelope
/// using any [`KlpSigner`] implementation (local key, mock signer, PKCS#11 token, or SSH agent).
#[allow(clippy::too_many_arguments)]
pub fn sign_payload_with_signer<S: KlpSigner + ?Sized>(
    payload_bytes: &[u8],
    target_name: &str,
    target_build_id: &[u8],
    kind: EnvelopeKind,
    patch_epoch: u64,
    signer: &S,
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

    let vk = signer.verifying_key()?;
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
    let sig_bytes = signer.sign_der(&msg)?;
    if sig_bytes.is_empty() || sig_bytes.len() > KLP_SIG_MAX_DER_LEN {
        return Err(SigError::InvalidEnvelope(format!(
            "DER signature length {} out of range 1..={KLP_SIG_MAX_DER_LEN}",
            sig_bytes.len()
        )));
    }
    let der = DerSignature::from_bytes(&sig_bytes)
        .map_err(|e| SigError::InvalidEnvelope(format!("malformed ASN.1 DER signature: {e}")))?;
    let sig = Signature::from_der(der.as_bytes())
        .map_err(|e| SigError::InvalidEnvelope(format!("invalid ECDSA signature: {e}")))?;
    vk.verify(&msg, &sig).map_err(|_| {
        SigError::InvalidKey("signer produced signature that does not verify against its public key".into())
    })?;
    let canonical_sig = sig.normalize_s().unwrap_or(sig);
    let canonical_der = canonical_sig.to_der().as_bytes().to_vec();
    if canonical_der.is_empty() || canonical_der.len() > KLP_SIG_MAX_DER_LEN {
        return Err(SigError::InvalidEnvelope(format!(
            "DER signature length {} out of range 1..={KLP_SIG_MAX_DER_LEN}",
            canonical_der.len()
        )));
    }
    env.sig_der = canonical_der;
    env.to_bytes()
}

/// Sign a `.klp.ko` (or `.ko`) payload using raw key text (PEM private key or `KeyRef`),
/// optionally verifying that the signer's public key matches `expected_pub_pem`.
#[cfg(feature = "token-signing")]
#[allow(clippy::too_many_arguments)]
pub fn sign_payload_with_key_text(
    payload_bytes: &[u8],
    target_name: &str,
    target_build_id: &[u8],
    kind: EnvelopeKind,
    patch_epoch: u64,
    key_text: &str,
    expected_pub_pem: Option<&str>,
    key_id_override: Option<&str>,
) -> Result<[u8; KLP_SIG_ENVELOPE_SIZE], SigError> {
    let signer = PortcullisKeySigner::new(key_text)?;
    if let Some(pub_pem) = expected_pub_pem {
        let expected_vk = load_verifying_key_pem(pub_pem)?;
        let actual_vk = signer.verifying_key()?;
        if actual_vk != expected_vk {
            return Err(SigError::InvalidKey(
                "--pub public key does not match --key signer".into(),
            ));
        }
    }
    sign_payload_with_signer(
        payload_bytes,
        target_name,
        target_build_id,
        kind,
        patch_epoch,
        &signer,
        key_id_override,
    )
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
    sign_payload_with_signer(
        payload_bytes,
        target_name,
        target_build_id,
        kind,
        patch_epoch,
        signing_key,
        key_id_override,
    )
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
