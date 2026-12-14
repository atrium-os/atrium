//! Canonical `atrium-klp-sig/1` signed envelope wire parser and encoder.

use sha2::{Digest, Sha256};

pub const ENVELOPE_MAGIC: &[u8; 16] = b"atrium-klp-sig/1";
pub const SIGN_DOMAIN: &[u8; 17] = b"atrium-klp-sig/1\0";
pub const ENVELOPE_VERSION: u32 = 1;
pub const ENVELOPE_SIZE: usize = 320;
pub const MAX_SIG_SIZE: usize = 4096;

pub const MAX_TARGET_NAME_LEN: usize = 64;
pub const BUILD_ID_SHA1_LEN: usize = 20;
pub const BUILD_ID_SHA256_LEN: usize = 32;
pub const MAX_BUILD_ID_LEN: usize = 32;
pub const MAX_PAYLOAD_LEN: u64 = 16 * 1024 * 1024;
pub const MAX_KEY_ID_LEN: usize = 64;
pub const MAX_SIG_DER_LEN: usize = 80;

// Byte offsets in the canonical 320-byte big-endian envelope.
const OFF_MAGIC: usize = 0;
const OFF_VERSION: usize = 16;
const OFF_KIND: usize = 20;
const OFF_EPOCH: usize = 24;
const OFF_TARGET_NAME_LEN: usize = 32;
const OFF_TARGET_NAME: usize = 34;
const OFF_BUILD_ID_LEN: usize = 98;
const OFF_BUILD_ID: usize = 100;
const OFF_PAYLOAD_LEN: usize = 132;
const OFF_PAYLOAD_SHA256: usize = 140;
const OFF_KEY_ID_LEN: usize = 172;
const OFF_KEY_ID: usize = 174;
pub const HEADER_SIGNED_END: usize = 238;
const OFF_SIG_DER_LEN: usize = 238;
const OFF_SIG_DER: usize = 240;

const _: () = assert!(OFF_SIG_DER + MAX_SIG_DER_LEN == ENVELOPE_SIZE);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SigKind {
    Klp = 1,
    Kmod = 2,
}

impl SigKind {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::Klp),
            2 => Some(Self::Kmod),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyError {
    NullPointer,
    InvalidLength,
    TrailingBytes,
    BadMagic,
    UnsupportedVersion,
    InvalidKind,
    KindMismatch,
    InvalidTargetName,
    NonZeroPadding,
    InvalidBuildIdLen,
    PayloadLenOutOfRange,
    InvalidKeyId,
    InvalidSigDerLen,
    MalformedDer,
    TargetMismatch,
    BuildIdMismatch,
    EpochReplay,
    PayloadLenMismatch,
    PayloadDigestMismatch,
    NoTrustedKeys,
    UnknownKeyId,
    InvalidPublicKey,
    BadSignature,
    TooManyKeys,
    DuplicateKeyId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignedEnvelope<'a> {
    pub kind: SigKind,
    pub patch_epoch: u64,
    pub target_name: &'a [u8],
    pub target_build_id: &'a [u8],
    pub payload_len: u64,
    pub payload_sha256: [u8; 32],
    pub key_id: &'a [u8],
    pub sig_der: &'a [u8],
    pub signed_header: &'a [u8],
}

pub fn is_valid_target_name(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_TARGET_NAME_LEN {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
            return false;
        }
        i += 1;
    }
    true
}

pub fn is_valid_build_id_len(len: usize) -> bool {
    len == BUILD_ID_SHA1_LEN || len == BUILD_ID_SHA256_LEN
}

pub fn is_valid_key_id(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_KEY_ID_LEN {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if !matches!(bytes[i], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        i += 1;
    }
    true
}

fn is_all_zero(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0 {
            return false;
        }
        i += 1;
    }
    true
}

fn read_u16_be(buf: &[u8], off: usize) -> Option<u16> {
    let s = buf.get(off..off + 2)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

fn read_u32_be(buf: &[u8], off: usize) -> Option<u32> {
    let s = buf.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_be(buf: &[u8], off: usize) -> Option<u64> {
    let s = buf.get(off..off + 8)?;
    Some(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

impl<'a> SignedEnvelope<'a> {
    /// Parse and strictly validate a canonical 320-byte `atrium-klp-sig/1` envelope.
    pub fn parse(raw: &'a [u8]) -> Result<Self, VerifyError> {
        if raw.len() > MAX_SIG_SIZE || raw.len() > ENVELOPE_SIZE {
            return Err(VerifyError::TrailingBytes);
        }
        if raw.len() < ENVELOPE_SIZE {
            return Err(VerifyError::InvalidLength);
        }

        let magic = raw.get(OFF_MAGIC..OFF_VERSION).ok_or(VerifyError::InvalidLength)?;
        if magic != ENVELOPE_MAGIC {
            return Err(VerifyError::BadMagic);
        }

        let version = read_u32_be(raw, OFF_VERSION).ok_or(VerifyError::InvalidLength)?;
        if version != ENVELOPE_VERSION {
            return Err(VerifyError::UnsupportedVersion);
        }

        let kind_raw = read_u32_be(raw, OFF_KIND).ok_or(VerifyError::InvalidLength)?;
        let kind = SigKind::from_u32(kind_raw).ok_or(VerifyError::InvalidKind)?;

        let patch_epoch = read_u64_be(raw, OFF_EPOCH).ok_or(VerifyError::InvalidLength)?;

        let target_name_len =
            read_u16_be(raw, OFF_TARGET_NAME_LEN).ok_or(VerifyError::InvalidLength)? as usize;
        if target_name_len == 0 || target_name_len > MAX_TARGET_NAME_LEN {
            return Err(VerifyError::InvalidTargetName);
        }
        let target_name_arr = raw
            .get(OFF_TARGET_NAME..OFF_TARGET_NAME + MAX_TARGET_NAME_LEN)
            .ok_or(VerifyError::InvalidLength)?;
        let (target_name, target_pad) = target_name_arr.split_at(target_name_len);
        if !is_valid_target_name(target_name) {
            return Err(VerifyError::InvalidTargetName);
        }
        if !is_all_zero(target_pad) {
            return Err(VerifyError::NonZeroPadding);
        }

        let build_id_len =
            read_u16_be(raw, OFF_BUILD_ID_LEN).ok_or(VerifyError::InvalidLength)? as usize;
        if !is_valid_build_id_len(build_id_len) {
            return Err(VerifyError::InvalidBuildIdLen);
        }
        let build_id_arr = raw
            .get(OFF_BUILD_ID..OFF_BUILD_ID + MAX_BUILD_ID_LEN)
            .ok_or(VerifyError::InvalidLength)?;
        let (target_build_id, build_id_pad) = build_id_arr.split_at(build_id_len);
        if !is_all_zero(build_id_pad) {
            return Err(VerifyError::NonZeroPadding);
        }

        let payload_len = read_u64_be(raw, OFF_PAYLOAD_LEN).ok_or(VerifyError::InvalidLength)?;
        if payload_len == 0 || payload_len > MAX_PAYLOAD_LEN {
            return Err(VerifyError::PayloadLenOutOfRange);
        }

        let sha_slice = raw
            .get(OFF_PAYLOAD_SHA256..OFF_PAYLOAD_SHA256 + 32)
            .ok_or(VerifyError::InvalidLength)?;
        let mut payload_sha256 = [0u8; 32];
        payload_sha256.copy_from_slice(sha_slice);

        let key_id_len =
            read_u16_be(raw, OFF_KEY_ID_LEN).ok_or(VerifyError::InvalidLength)? as usize;
        if key_id_len == 0 || key_id_len > MAX_KEY_ID_LEN {
            return Err(VerifyError::InvalidKeyId);
        }
        let key_id_arr = raw
            .get(OFF_KEY_ID..OFF_KEY_ID + MAX_KEY_ID_LEN)
            .ok_or(VerifyError::InvalidLength)?;
        let (key_id, key_id_pad) = key_id_arr.split_at(key_id_len);
        if !is_valid_key_id(key_id) {
            return Err(VerifyError::InvalidKeyId);
        }
        if !is_all_zero(key_id_pad) {
            return Err(VerifyError::NonZeroPadding);
        }

        let sig_der_len =
            read_u16_be(raw, OFF_SIG_DER_LEN).ok_or(VerifyError::InvalidLength)? as usize;
        if sig_der_len == 0 || sig_der_len > MAX_SIG_DER_LEN {
            return Err(VerifyError::InvalidSigDerLen);
        }
        let sig_der_arr = raw
            .get(OFF_SIG_DER..OFF_SIG_DER + MAX_SIG_DER_LEN)
            .ok_or(VerifyError::InvalidLength)?;
        let (sig_der, sig_der_pad) = sig_der_arr.split_at(sig_der_len);
        if !is_all_zero(sig_der_pad) {
            return Err(VerifyError::NonZeroPadding);
        }

        let signed_header = raw.get(..HEADER_SIGNED_END).ok_or(VerifyError::InvalidLength)?;

        Ok(Self {
            kind,
            patch_epoch,
            target_name,
            target_build_id,
            payload_len,
            payload_sha256,
            key_id,
            sig_der,
            signed_header,
        })
    }

    /// Compute the domain-separated SHA-256 digest covered by `sig_der`.
    pub fn signing_digest(&self) -> [u8; 32] {
        signing_digest_for_header(self.signed_header)
    }
}

/// Compute `SHA256(b"atrium-klp-sig/1\0" || header[0..238])`.
pub fn signing_digest_for_header(header_up_to_key_id: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SIGN_DOMAIN);
    hasher.update(header_up_to_key_id);
    hasher.finalize().into()
}

/// Encode the canonical 238-byte signed header prefix into `out[..238]`.
pub fn encode_header(
    kind: SigKind,
    patch_epoch: u64,
    target_name: &[u8],
    target_build_id: &[u8],
    payload_len: u64,
    payload_sha256: &[u8; 32],
    key_id: &[u8],
    out: &mut [u8; HEADER_SIGNED_END],
) -> Result<(), VerifyError> {
    if !is_valid_target_name(target_name) {
        return Err(VerifyError::InvalidTargetName);
    }
    if !is_valid_build_id_len(target_build_id.len()) {
        return Err(VerifyError::InvalidBuildIdLen);
    }
    if payload_len == 0 || payload_len > MAX_PAYLOAD_LEN {
        return Err(VerifyError::PayloadLenOutOfRange);
    }
    if !is_valid_key_id(key_id) {
        return Err(VerifyError::InvalidKeyId);
    }

    out.fill(0);
    out[OFF_MAGIC..OFF_VERSION].copy_from_slice(ENVELOPE_MAGIC);
    out[OFF_VERSION..OFF_KIND].copy_from_slice(&ENVELOPE_VERSION.to_be_bytes());
    out[OFF_KIND..OFF_EPOCH].copy_from_slice(&(kind as u32).to_be_bytes());
    out[OFF_EPOCH..OFF_TARGET_NAME_LEN].copy_from_slice(&patch_epoch.to_be_bytes());
    out[OFF_TARGET_NAME_LEN..OFF_TARGET_NAME]
        .copy_from_slice(&(target_name.len() as u16).to_be_bytes());
    out[OFF_TARGET_NAME..OFF_TARGET_NAME + target_name.len()].copy_from_slice(target_name);
    out[OFF_BUILD_ID_LEN..OFF_BUILD_ID]
        .copy_from_slice(&(target_build_id.len() as u16).to_be_bytes());
    out[OFF_BUILD_ID..OFF_BUILD_ID + target_build_id.len()].copy_from_slice(target_build_id);
    out[OFF_PAYLOAD_LEN..OFF_PAYLOAD_SHA256].copy_from_slice(&payload_len.to_be_bytes());
    out[OFF_PAYLOAD_SHA256..OFF_KEY_ID_LEN].copy_from_slice(payload_sha256);
    out[OFF_KEY_ID_LEN..OFF_KEY_ID].copy_from_slice(&(key_id.len() as u16).to_be_bytes());
    out[OFF_KEY_ID..OFF_KEY_ID + key_id.len()].copy_from_slice(key_id);
    Ok(())
}

/// Assemble a complete 320-byte `atrium-klp-sig/1` envelope from its header and DER signature.
pub fn encode_envelope(
    kind: SigKind,
    patch_epoch: u64,
    target_name: &[u8],
    target_build_id: &[u8],
    payload_len: u64,
    payload_sha256: &[u8; 32],
    key_id: &[u8],
    sig_der: &[u8],
) -> Result<[u8; ENVELOPE_SIZE], VerifyError> {
    if sig_der.is_empty() || sig_der.len() > MAX_SIG_DER_LEN {
        return Err(VerifyError::InvalidSigDerLen);
    }
    let mut out = [0u8; ENVELOPE_SIZE];
    let mut hdr = [0u8; HEADER_SIGNED_END];
    encode_header(
        kind,
        patch_epoch,
        target_name,
        target_build_id,
        payload_len,
        payload_sha256,
        key_id,
        &mut hdr,
    )?;
    out[..HEADER_SIGNED_END].copy_from_slice(&hdr);
    out[OFF_SIG_DER_LEN..OFF_SIG_DER]
        .copy_from_slice(&(sig_der.len() as u16).to_be_bytes());
    out[OFF_SIG_DER..OFF_SIG_DER + sig_der.len()].copy_from_slice(sig_der);
    Ok(out)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(82)]
    fn prove_envelope_parse_no_panic_and_invariants() {
        let buf: [u8; ENVELOPE_SIZE] = kani::any();
        if let Ok(env) = SignedEnvelope::parse(&buf) {
            assert_eq!(env.signed_header.len(), HEADER_SIGNED_END);
            assert!(is_valid_target_name(env.target_name));
            assert!(is_valid_build_id_len(env.target_build_id.len()));
            assert!(is_valid_key_id(env.key_id));
            assert!(env.payload_len > 0 && env.payload_len <= MAX_PAYLOAD_LEN);
            assert!(!env.sig_der.is_empty() && env.sig_der.len() <= MAX_SIG_DER_LEN);

            for i in 0..MAX_TARGET_NAME_LEN {
                if i >= env.target_name.len() {
                    assert_eq!(buf[OFF_TARGET_NAME + i], 0);
                }
            }
            for i in 0..MAX_BUILD_ID_LEN {
                if i >= env.target_build_id.len() {
                    assert_eq!(buf[OFF_BUILD_ID + i], 0);
                }
            }
            for i in 0..MAX_KEY_ID_LEN {
                if i >= env.key_id.len() {
                    assert_eq!(buf[OFF_KEY_ID + i], 0);
                }
            }
            for i in 0..MAX_SIG_DER_LEN {
                if i >= env.sig_der.len() {
                    assert_eq!(buf[OFF_SIG_DER + i], 0);
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn prove_envelope_rejects_wrong_len() {
        let buf: [u8; ENVELOPE_SIZE + 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len() && len != ENVELOPE_SIZE);

        let res = SignedEnvelope::parse(&buf[..len]);
        assert!(matches!(
            res,
            Err(VerifyError::InvalidLength | VerifyError::TrailingBytes)
        ));
        if len < ENVELOPE_SIZE {
            assert_eq!(res, Err(VerifyError::InvalidLength));
        } else {
            assert_eq!(res, Err(VerifyError::TrailingBytes));
        }
    }
}
