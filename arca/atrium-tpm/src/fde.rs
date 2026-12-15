//! Pure-Rust Tessera FDE container codecs (`ATRMFDE1`, `ATRMHWM1`), HKDF subkey
//! schedule, Argon2id + XChaCha20-Poly1305 passphrase/recovery slot sealing,
//! 6x5 Crockford recovery key codec, and TPM 2.0 `PolicyAuthorize` / NV counter
//! helpers (`docs/spec/tessera-fde.md` §§3–4).
//!
//! All binary fields and crypto domain separators match `stand/common/atrium_fde_hdr.c`
//! and `atrium-tessera/kmod/tessera_keyring.c` byte-for-byte.

use std::convert::TryInto;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::ecdsa::SigningKey;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::boot::{pcr11_posture_digest, BootManifest, BootPolicy};
use crate::crypto::{ct_eq, fill_random, nv_public_name, sha256, tpmt_public_name, verifying_key_to_point};
use crate::error::{Result, TpmError};
use crate::transport::TpmTransport;
use crate::wire::{
    NvPublic, TpmsEccPoint, TpmtPublic, MAX_DIGEST_SIZE, TPM_RH_OWNER, TPM_SE_HMAC,
};
use crate::{Auth, TpmClient};

const TPM_RC_NV_DEFINED: u32 = 0x0000_014C;

type HmacSha256 = Hmac<Sha256>;

pub const FDE_HDR_MAGIC: &[u8; 8] = b"ATRMFDE1";
pub const FDE_HWM_MAGIC: &[u8; 8] = b"ATRMHWM1";
pub const FDE_HDR_VERSION: u32 = 1;
pub const FDE_HWM_VERSION: u32 = 1;

pub const FDE_HDR_SIZE: usize = 6576;
pub const FDE_HWM_SIZE: usize = 128;
pub const FDE_MAX_VOLS: usize = 4;
pub const FDE_MAX_SLOTS: usize = 8;

pub const FDE_HDR_ROOT_REQUIRED: u32 = 1 << 0;
pub const FDE_HDR_TPM_PINNED: u32 = 1 << 1;
pub const FDE_HDR_HAS_NV_HWM: u32 = 1 << 2;

pub const FDE_SLOT_PASSPHRASE: u8 = 1;
pub const FDE_SLOT_TPM2: u8 = 2;
pub const FDE_SLOT_RECOVERY: u8 = 3;

pub const FDE_KDF_NONE: u8 = 0;
pub const FDE_KDF_ARGON2ID: u8 = 1;

pub const FDE_SLOT_TPM_PIN_REQUIRED: u16 = 1 << 0;
pub const FDE_SLOT_TPM_PCR7_BOUND: u16 = 1 << 1;

pub const FDE_SUITE_XAES_256_GCM: u8 = 1;
pub const FDE_SUITE_XCHACHA20_POLY: u8 = 2;

pub const FDE_NV_HWM_INDEX: u32 = 0x0180_0041;
pub const FDE_POLICY_REF: &[u8] = b"atrium-fde-v1";

pub const FDE_ROLE_ROOT: u8 = 1;
pub const FDE_ROLE_ROOT_A: u8 = 2;
pub const FDE_ROLE_ROOT_B: u8 = 3;
pub const FDE_ROLE_DATA: u8 = 4;

/// Default Argon2id cost parameters matching Conditor / `atrium_argon2id.h`.
pub const FDE_ARGON2_MEM_KIB: u32 = 64 * 1024;
pub const FDE_ARGON2_TIME: u32 = 3;
pub const FDE_ARGON2_LANES: u32 = 1;

pub const FDE_ARGON2_MIN_MEM_KIB: u32 = 16 * 1024;
pub const FDE_ARGON2_MAX_MEM_KIB: u32 = 256 * 1024;
pub const FDE_ARGON2_MIN_TIME: u32 = 1;
pub const FDE_ARGON2_MAX_TIME: u32 = 16;

const CROCKFORD_ALPH: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdeVolumeEntry {
    pub role: u8,
    pub uuid: [u8; 16],
    pub key_id: [u8; 16],
    pub gpt_label: [u8; 28],
}

impl FdeVolumeEntry {
    pub fn label_str(&self) -> &str {
        let len = self
            .gpt_label
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.gpt_label.len());
        std::str::from_utf8(&self.gpt_label[..len]).unwrap_or("")
    }

    pub fn set_label_bytes(
        role: u8,
        uuid: [u8; 16],
        key_id: [u8; 16],
        bytes: &[u8],
    ) -> Result<Self> {
        if bytes.len() > 28 || !bytes.is_ascii() {
            return Err(TpmError::InvalidArg("GPT label exceeds 28 ASCII bytes"));
        }
        let mut gpt_label = [0u8; 28];
        gpt_label[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            role,
            uuid,
            key_id,
            gpt_label,
        })
    }

    pub fn set_label(role: u8, uuid: [u8; 16], key_id: [u8; 16], label: &str) -> Result<Self> {
        Self::set_label_bytes(role, uuid, key_id, label.as_bytes())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct FdeKeySlot {
    pub slot_type: u8,
    pub kdf_alg: u8,
    pub slot_flags: u16,
    pub argon2_mem_kib: u32,
    pub argon2_time: u32,
    pub argon2_lanes: u32,
    pub salt: [u8; 16],
    pub wrapped_key: [u8; 72],
    pub tpm_policy_ref: Vec<u8>,
    pub tpm_pub: Vec<u8>,
    pub tpm_priv: Vec<u8>,
}

impl Default for FdeKeySlot {
    fn default() -> Self {
        Self {
            slot_type: 0,
            kdf_alg: 0,
            slot_flags: 0,
            argon2_mem_kib: 0,
            argon2_time: 0,
            argon2_lanes: 0,
            salt: [0u8; 16],
            wrapped_key: [0u8; 72],
            tpm_policy_ref: Vec::new(),
            tpm_pub: Vec::new(),
            tpm_priv: Vec::new(),
        }
    }
}

impl Zeroize for FdeKeySlot {
    fn zeroize(&mut self) {
        self.slot_type = 0;
        self.kdf_alg = 0;
        self.slot_flags = 0;
        self.argon2_mem_kib = 0;
        self.argon2_time = 0;
        self.argon2_lanes = 0;
        self.salt.zeroize();
        self.wrapped_key.zeroize();
        self.tpm_policy_ref.zeroize();
        self.tpm_pub.zeroize();
        self.tpm_priv.zeroize();
    }
}

impl std::fmt::Debug for FdeKeySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FdeKeySlot")
            .field("slot_type", &self.slot_type)
            .field("kdf_alg", &self.kdf_alg)
            .field("slot_flags", &self.slot_flags)
            .field("argon2_mem_kib", &self.argon2_mem_kib)
            .field("argon2_time", &self.argon2_time)
            .field("tpm_pub_len", &self.tpm_pub.len())
            .field("tpm_priv_len", &self.tpm_priv.len())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdeHeader {
    pub version: u32,
    pub flags: u32,
    pub fde_key_id: [u8; 16],
    pub fde_check: [u8; 32],
    pub tpm_nv_index: u32,
    pub enc_suite: u8,
    pub srk_pub_x: [u8; 32],
    pub srk_pub_y: [u8; 32],
    pub vols: Vec<FdeVolumeEntry>,
    pub slots: Vec<FdeKeySlot>,
    pub hdr_mac: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdeHwm {
    pub version: u32,
    pub fde_key_id: [u8; 16],
    pub nv_counter: u64,
    pub gen_root: u64,
    pub gen_root_a: u64,
    pub gen_root_b: u64,
    pub gen_data: u64,
    pub hwm_mac: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdeTpmBlob {
    pub srk_pub_x: [u8; 32],
    pub srk_pub_y: [u8; 32],
    pub policy_ref: Vec<u8>,
    pub tpm_pub: Vec<u8>,
    pub tpm_priv: Vec<u8>,
}

/// Derive `(k_hdr, fde_check, k_arca_bind)` from `fde_mk` and `fde_key_id`
/// (`docs/spec/tessera-fde.md` §3.1, matching `atrium_fde_hdr.c` & `tessera_keyring.c`).
pub fn derive_fde_subkeys(
    fde_mk: &[u8; 32],
    fde_key_id: &[u8; 16],
) -> (Zeroizing<[u8; 32]>, [u8; 32], Zeroizing<[u8; 32]>) {
    let hk = Hkdf::<Sha256>::new(Some(b"atrium-fde-v1"), fde_mk);

    let mut info_hdr = [0u8; 3 + 16];
    info_hdr[..3].copy_from_slice(b"hdr");
    info_hdr[3..].copy_from_slice(fde_key_id);
    let mut k_hdr = Zeroizing::new([0u8; 32]);
    hk.expand(&info_hdr, &mut *k_hdr).expect("32-byte HKDF");

    let mut info_chk = [0u8; 5 + 16];
    info_chk[..5].copy_from_slice(b"check");
    info_chk[5..].copy_from_slice(fde_key_id);
    let mut k_chk = Zeroizing::new([0u8; 32]);
    hk.expand(&info_chk, &mut *k_chk).expect("32-byte HKDF");

    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(&*k_chk).expect("HMAC key");
    mac.update(b"atrium-fde-check/v1");
    let fde_check: [u8; 32] = mac.finalize().into_bytes().into();

    let mut info_bind = [0u8; 9 + 16];
    info_bind[..9].copy_from_slice(b"arca-bind");
    info_bind[9..].copy_from_slice(fde_key_id);
    let mut k_arca_bind = Zeroizing::new([0u8; 32]);
    hk.expand(&info_bind, &mut *k_arca_bind)
        .expect("32-byte HKDF");

    info_hdr.zeroize();
    info_chk.zeroize();
    info_bind.zeroize();
    (k_hdr, fde_check, k_arca_bind)
}

fn role_ascii(role: u8) -> Result<&'static [u8]> {
    match role {
        FDE_ROLE_ROOT => Ok(b"root"),
        FDE_ROLE_ROOT_A => Ok(b"root-a"),
        FDE_ROLE_ROOT_B => Ok(b"root-b"),
        FDE_ROLE_DATA => Ok(b"data"),
        _ => Err(TpmError::InvalidArg("invalid FDE volume role")),
    }
}

/// Derive a per-volume 256-bit key `K_vol` matching `atrium-tessera/kmod/tessera_keyring.c`.
pub fn derive_volume_key(
    fde_mk: &[u8; 32],
    role: u8,
    vol_uuid: &[u8; 16],
) -> Result<Zeroizing<[u8; 32]>> {
    let r = role_ascii(role)?;
    let mut info = Zeroizing::new(Vec::with_capacity(r.len() + 16));
    info.extend_from_slice(r);
    info.extend_from_slice(vol_uuid);

    let hk = Hkdf::<Sha256>::new(Some(b"atrium-fde-vk/v1"), fde_mk);
    let mut vk = Zeroizing::new([0u8; 32]);
    hk.expand(&info, &mut *vk).expect("32-byte HKDF");
    Ok(vk)
}

/// Derive XTS-split/AES-GCM volume key identical across kernel and Conditor/FDE tooling.
pub fn slot_aead_aad(fde_key_id: &[u8; 16], slot_type: u8) -> [u8; 35] {
    let pfx = b"atrium-fde-slot/v1";
    let mut aad = [0u8; 18 + 16 + 1];
    aad[..18].copy_from_slice(pfx);
    aad[18..34].copy_from_slice(fde_key_id);
    aad[34] = slot_type;
    aad
}

fn argon2id_derive(
    secret: &[u8],
    salt: &[u8; 16],
    mem_kib: u32,
    time: u32,
    lanes: u32,
) -> Result<Zeroizing<[u8; 32]>> {
    if !(FDE_ARGON2_MIN_MEM_KIB..=FDE_ARGON2_MAX_MEM_KIB).contains(&mem_kib)
        || !(FDE_ARGON2_MIN_TIME..=FDE_ARGON2_MAX_TIME).contains(&time)
        || lanes != FDE_ARGON2_LANES
    {
        return Err(TpmError::InvalidArg("argon2id parameters out of range"));
    }
    let params = Params::new(mem_kib, time, lanes, Some(32))
        .map_err(|_| TpmError::Crypto("invalid argon2id params"))?;
    let a2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut kek = Zeroizing::new([0u8; 32]);
    a2.hash_password_into(secret, salt, &mut *kek)
        .map_err(|_| TpmError::Crypto("argon2id derivation failed"))?;
    Ok(kek)
}

/// Wrap `fde_mk` into an Argon2id + XChaCha20-Poly1305 Passphrase or Recovery slot.
pub fn seal_passphrase_or_recovery_slot(
    slot_type: u8,
    fde_key_id: &[u8; 16],
    secret: &[u8],
    fde_mk: &[u8; 32],
    mem_kib: u32,
    time: u32,
) -> Result<FdeKeySlot> {
    if slot_type != FDE_SLOT_PASSPHRASE && slot_type != FDE_SLOT_RECOVERY {
        return Err(TpmError::InvalidArg("expected passphrase or recovery slot"));
    }
    if secret.is_empty() {
        return Err(TpmError::InvalidArg("empty FDE secret"));
    }

    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 24];
    fill_random(&mut salt)?;
    fill_random(&mut nonce)?;

    let kek = argon2id_derive(secret, &salt, mem_kib, time, FDE_ARGON2_LANES)?;
    let cipher = XChaCha20Poly1305::new((&*kek).into());
    let mut ct = Zeroizing::new(*fde_mk);
    let aad = slot_aead_aad(fde_key_id, slot_type);
    let tag: Tag = cipher
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), &aad, &mut *ct)
        .map_err(|_| TpmError::Crypto("XChaCha20-Poly1305 encrypt failed"))?;

    let mut wrapped_key = [0u8; 72];
    wrapped_key[..24].copy_from_slice(&nonce);
    wrapped_key[24..56].copy_from_slice(&*ct);
    wrapped_key[56..72].copy_from_slice(tag.as_slice());

    Ok(FdeKeySlot {
        slot_type,
        kdf_alg: FDE_KDF_ARGON2ID,
        slot_flags: 0,
        argon2_mem_kib: mem_kib,
        argon2_time: time,
        argon2_lanes: FDE_ARGON2_LANES,
        salt,
        wrapped_key,
        tpm_policy_ref: Vec::new(),
        tpm_pub: Vec::new(),
        tpm_priv: Vec::new(),
    })
}

/// Unwrap an Argon2id + XChaCha20-Poly1305 slot with `secret`.
pub fn unwrap_passphrase_or_recovery_slot(
    fde_key_id: &[u8; 16],
    slot: &FdeKeySlot,
    secret: &[u8],
) -> Result<Zeroizing<[u8; 32]>> {
    if slot.slot_type != FDE_SLOT_PASSPHRASE && slot.slot_type != FDE_SLOT_RECOVERY {
        return Err(TpmError::InvalidArg("expected passphrase or recovery slot"));
    }
    if slot.kdf_alg != FDE_KDF_ARGON2ID {
        return Err(TpmError::Framing("unsupported FDE KDF algorithm"));
    }

    let kek = argon2id_derive(
        secret,
        &slot.salt,
        slot.argon2_mem_kib,
        slot.argon2_time,
        slot.argon2_lanes,
    )?;
    let cipher = XChaCha20Poly1305::new((&*kek).into());
    let aad = slot_aead_aad(fde_key_id, slot.slot_type);
    let nonce = XNonce::from_slice(&slot.wrapped_key[..24]);
    let tag = Tag::from_slice(&slot.wrapped_key[56..72]);
    let mut pt = Zeroizing::new([0u8; 32]);
    pt.copy_from_slice(&slot.wrapped_key[24..56]);
    cipher
        .decrypt_in_place_detached(nonce, &aad, &mut *pt, tag)
        .map_err(|_| TpmError::Crypto("invalid FDE passphrase or recovery key"))?;
    Ok(pt)
}

/// Construct a TPM2 `FdeKeySlot` from a `FdeTpmBlob`.
pub fn tpm_slot_from_blob(blob: &FdeTpmBlob, pin_required: bool, pcr7_bound: bool) -> Result<FdeKeySlot> {
    if blob.tpm_pub.is_empty()
        || blob.tpm_pub.len() > 256
        || blob.tpm_priv.is_empty()
        || blob.tpm_priv.len() > 256
        || blob.policy_ref.len() > 32
    {
        return Err(TpmError::BoundedLimit("TPM sealed blob exceeds FDE slot bounds"));
    }
    let mut slot_flags = 0u16;
    if pin_required {
        slot_flags |= FDE_SLOT_TPM_PIN_REQUIRED;
    }
    if pcr7_bound {
        slot_flags |= FDE_SLOT_TPM_PCR7_BOUND;
    }
    Ok(FdeKeySlot {
        slot_type: FDE_SLOT_TPM2,
        kdf_alg: FDE_KDF_NONE,
        slot_flags,
        tpm_policy_ref: blob.policy_ref.clone(),
        tpm_pub: blob.tpm_pub.clone(),
        tpm_priv: blob.tpm_priv.clone(),
        ..Default::default()
    })
}

fn recovery_checksum(raw_key: &[u8; 16]) -> [u8; 19] {
    let mut h_in = Zeroizing::new([0u8; 26 + 16]);
    h_in[..26].copy_from_slice(b"atrium-fde-recovery-chk/v1");
    h_in[26..].copy_from_slice(raw_key);
    let h = sha256(&*h_in);
    let mut out = [0u8; 19];
    out[..16].copy_from_slice(raw_key);
    out[16] = h[0];
    out[17] = h[1];
    out[18] = h[2] & 0xFC;
    out
}

/// Format a 128-bit recovery key as `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX`
/// with a 22-bit SHA-256 checksum matching `atrium_fde_hdr.c`.
pub fn encode_recovery_key(raw_key: &[u8; 16]) -> Zeroizing<String> {
    let mut bits = Zeroizing::new(recovery_checksum(raw_key));
    let mut s = Zeroizing::new(String::with_capacity(35));
    for sym in 0..30usize {
        if sym > 0 && sym % 5 == 0 {
            s.push('-');
        }
        let bit_pos = sym * 5;
        let byte_idx = bit_pos / 8;
        let bit_off = bit_pos % 8;
        let mut v: u32 = (bits[byte_idx] as u32) << 8;
        if byte_idx + 1 < bits.len() {
            v |= bits[byte_idx + 1] as u32;
        }
        let val = ((v >> (16 - 5 - bit_off)) & 0x1F) as usize;
        s.push(CROCKFORD_ALPH[val] as char);
    }
    bits.zeroize();
    s
}

fn crockford_val(ch: u8) -> Option<u8> {
    let up = match ch.to_ascii_uppercase() {
        b'O' => b'0',
        b'I' | b'L' => b'1',
        other => other,
    };
    CROCKFORD_ALPH.iter().position(|&c| c == up).map(|i| i as u8)
}

/// Decode and checksum-verify a 6x5 Crockford recovery key string.
pub fn decode_recovery_key(input: &str) -> Result<Zeroizing<[u8; 16]>> {
    let mut syms = Zeroizing::new([0u8; 30]);
    let mut n = 0usize;
    for b in input.bytes() {
        if matches!(b, b'-' | b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        let v = crockford_val(b)
            .ok_or(TpmError::InvalidArg("invalid Crockford character in recovery key"))?;
        if n >= 30 {
            return Err(TpmError::InvalidArg("recovery key has too many characters"));
        }
        syms[n] = v;
        n += 1;
    }
    if n != 30 {
        return Err(TpmError::InvalidArg("recovery key must contain 30 symbols"));
    }

    let mut bits = Zeroizing::new([0u8; 19]);
    for sym in 0..30usize {
        let bit_pos = sym * 5;
        let byte_idx = bit_pos / 8;
        let bit_off = bit_pos % 8;
        let v = (syms[sym] as u32) << (16 - 5 - bit_off);
        bits[byte_idx] |= ((v >> 8) & 0xFF) as u8;
        if byte_idx + 1 < bits.len() {
            bits[byte_idx + 1] |= (v & 0xFF) as u8;
        }
    }

    let mut key = Zeroizing::new([0u8; 16]);
    key.copy_from_slice(&bits[..16]);
    let expected = Zeroizing::new(recovery_checksum(&key));
    let diff = bits[16..19].ct_eq(&expected[16..19]);
    if diff.unwrap_u8() != 1 {
        return Err(TpmError::Crypto("recovery key checksum mismatch"));
    }
    Ok(key)
}

impl FdeHeader {
    /// Encode header fields to the 6,576-byte `ATRMFDE1` wire image without
    /// recomputing `fde_check` or `hdr_mac` (zeros trailing MAC bytes; intended
    /// for sending a modified header to `arcad` `FDE_UPDATE_HDR_MAC`).
    pub fn encode_unauthenticated(&self) -> Result<[u8; FDE_HDR_SIZE]> {
        if self.vols.is_empty() || self.vols.len() > FDE_MAX_VOLS {
            return Err(TpmError::InvalidArg("FDE volumes count out of range 1..=4"));
        }
        if self.slots.is_empty() || self.slots.len() > FDE_MAX_SLOTS {
            return Err(TpmError::InvalidArg("FDE slots count out of range 1..=8"));
        }
        if self.enc_suite != FDE_SUITE_XAES_256_GCM && self.enc_suite != FDE_SUITE_XCHACHA20_POLY {
            return Err(TpmError::InvalidArg("unsupported FDE cipher suite"));
        }

        let mut buf = [0u8; FDE_HDR_SIZE];
        buf[0..8].copy_from_slice(FDE_HDR_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..16].copy_from_slice(&self.flags.to_le_bytes());
        buf[16..32].copy_from_slice(&self.fde_key_id);
        buf[32..64].copy_from_slice(&self.fde_check);
        buf[64..68].copy_from_slice(&self.tpm_nv_index.to_le_bytes());
        buf[68] = self.enc_suite;
        buf[72..104].copy_from_slice(&self.srk_pub_x);
        buf[104..136].copy_from_slice(&self.srk_pub_y);
        buf[136] = self.vols.len() as u8;
        buf[137] = self.slots.len() as u8;

        for (i, v) in self.vols.iter().enumerate() {
            let _ = role_ascii(v.role)?;
            let off = 144 + i * 64;
            buf[off] = v.role;
            buf[off + 4..off + 20].copy_from_slice(&v.uuid);
            buf[off + 20..off + 36].copy_from_slice(&v.key_id);
            buf[off + 36..off + 64].copy_from_slice(&v.gpt_label);
        }

        for (i, s) in self.slots.iter().enumerate() {
            let off = 400 + i * 768;
            if s.tpm_pub.len() > 256 || s.tpm_priv.len() > 256 || s.tpm_policy_ref.len() > 32 {
                return Err(TpmError::BoundedLimit("FDE TPM slot field exceeds cap"));
            }
            buf[off] = s.slot_type;
            buf[off + 1] = s.kdf_alg;
            buf[off + 2..off + 4].copy_from_slice(&s.slot_flags.to_le_bytes());
            buf[off + 4..off + 8].copy_from_slice(&s.argon2_mem_kib.to_le_bytes());
            buf[off + 8..off + 12].copy_from_slice(&s.argon2_time.to_le_bytes());
            buf[off + 12..off + 16].copy_from_slice(&s.argon2_lanes.to_le_bytes());
            buf[off + 16..off + 32].copy_from_slice(&s.salt);
            buf[off + 32..off + 104].copy_from_slice(&s.wrapped_key);
            buf[off + 104..off + 106].copy_from_slice(&(s.tpm_pub.len() as u16).to_le_bytes());
            buf[off + 106..off + 108].copy_from_slice(&(s.tpm_priv.len() as u16).to_le_bytes());
            buf[off + 108] = s.tpm_policy_ref.len() as u8;
            buf[off + 112..off + 112 + s.tpm_policy_ref.len()].copy_from_slice(&s.tpm_policy_ref);
            buf[off + 144..off + 144 + s.tpm_pub.len()].copy_from_slice(&s.tpm_pub);
            buf[off + 400..off + 400 + s.tpm_priv.len()].copy_from_slice(&s.tpm_priv);
        }

        Ok(buf)
    }

    /// Encode to exact 6,576-byte `ATRMFDE1` wire image and recompute `fde_check` + `hdr_mac`.
    pub fn seal_and_encode(&mut self, fde_mk: &[u8; 32]) -> Result<[u8; FDE_HDR_SIZE]> {
        let (k_hdr, fde_check, _) = derive_fde_subkeys(fde_mk, &self.fde_key_id);
        self.version = FDE_HDR_VERSION;
        self.fde_check = fde_check;
        let mut buf = self.encode_unauthenticated()?;

        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(&*k_hdr).expect("HMAC key");
        mac.update(&buf[..6544]);
        let hdr_mac: [u8; 32] = mac.finalize().into_bytes().into();
        self.hdr_mac = hdr_mac;
        buf[6544..6576].copy_from_slice(&hdr_mac);
        Ok(buf)
    }

    /// Strictly parse a 6,576-byte `ATRMFDE1` image.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() != FDE_HDR_SIZE {
            return Err(TpmError::Framing("fde.hdr must be exactly 6576 bytes"));
        }
        if &buf[0..8] != FDE_HDR_MAGIC {
            return Err(TpmError::Framing("fde.hdr bad magic"));
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if version != FDE_HDR_VERSION {
            return Err(TpmError::Framing("fde.hdr unsupported version"));
        }
        let flags = u32::from_le_bytes(buf[12..16].try_into().unwrap());
        let fde_key_id: [u8; 16] = buf[16..32].try_into().unwrap();
        let fde_check: [u8; 32] = buf[32..64].try_into().unwrap();
        let tpm_nv_index = u32::from_le_bytes(buf[64..68].try_into().unwrap());
        let enc_suite = buf[68];
        if enc_suite != FDE_SUITE_XAES_256_GCM && enc_suite != FDE_SUITE_XCHACHA20_POLY {
            return Err(TpmError::Framing("fde.hdr unsupported cipher suite"));
        }
        let srk_pub_x: [u8; 32] = buf[72..104].try_into().unwrap();
        let srk_pub_y: [u8; 32] = buf[104..136].try_into().unwrap();
        let nvols = buf[136] as usize;
        let nslots = buf[137] as usize;
        if !(1..=FDE_MAX_VOLS).contains(&nvols) || !(1..=FDE_MAX_SLOTS).contains(&nslots) {
            return Err(TpmError::Framing("fde.hdr volume or slot count out of range"));
        }

        let mut vols = Vec::with_capacity(nvols);
        for i in 0..nvols {
            let off = 144 + i * 64;
            let role = buf[off];
            let _ = role_ascii(role)?;
            vols.push(FdeVolumeEntry {
                role,
                uuid: buf[off + 4..off + 20].try_into().unwrap(),
                key_id: buf[off + 20..off + 36].try_into().unwrap(),
                gpt_label: buf[off + 36..off + 64].try_into().unwrap(),
            });
        }

        let mut slots = Vec::with_capacity(nslots);
        for i in 0..nslots {
            let off = 400 + i * 768;
            let slot_type = buf[off];
            let kdf_alg = buf[off + 1];
            let slot_flags = u16::from_le_bytes(buf[off + 2..off + 4].try_into().unwrap());
            let argon2_mem_kib = u32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap());
            let argon2_time = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
            let argon2_lanes = u32::from_le_bytes(buf[off + 12..off + 16].try_into().unwrap());
            let salt: [u8; 16] = buf[off + 16..off + 32].try_into().unwrap();
            let wrapped_key: [u8; 72] = buf[off + 32..off + 104].try_into().unwrap();
            let tpm_pub_len = u16::from_le_bytes(buf[off + 104..off + 106].try_into().unwrap()) as usize;
            let tpm_priv_len = u16::from_le_bytes(buf[off + 106..off + 108].try_into().unwrap()) as usize;
            let pref_len = buf[off + 108] as usize;
            if tpm_pub_len > 256 || tpm_priv_len > 256 || pref_len > 32 {
                return Err(TpmError::Framing("fde.hdr slot length overflow"));
            }
            match slot_type {
                FDE_SLOT_PASSPHRASE | FDE_SLOT_RECOVERY => {
                    if kdf_alg != FDE_KDF_ARGON2ID
                        || !(FDE_ARGON2_MIN_MEM_KIB..=FDE_ARGON2_MAX_MEM_KIB)
                            .contains(&argon2_mem_kib)
                        || !(FDE_ARGON2_MIN_TIME..=FDE_ARGON2_MAX_TIME).contains(&argon2_time)
                        || argon2_lanes != FDE_ARGON2_LANES
                    {
                        return Err(TpmError::Framing("fde.hdr invalid Argon2id slot parameters"));
                    }
                }
                FDE_SLOT_TPM2 => {
                    if tpm_pub_len == 0 || tpm_priv_len == 0 {
                        return Err(TpmError::Framing("fde.hdr empty TPM2 slot blob"));
                    }
                }
                _ => return Err(TpmError::Framing("fde.hdr unknown slot_type")),
            }

            slots.push(FdeKeySlot {
                slot_type,
                kdf_alg,
                slot_flags,
                argon2_mem_kib,
                argon2_time,
                argon2_lanes,
                salt,
                wrapped_key,
                tpm_policy_ref: buf[off + 112..off + 112 + pref_len].to_vec(),
                tpm_pub: buf[off + 144..off + 144 + tpm_pub_len].to_vec(),
                tpm_priv: buf[off + 400..off + 400 + tpm_priv_len].to_vec(),
            });
        }

        Ok(Self {
            version,
            flags,
            fde_key_id,
            fde_check,
            tpm_nv_index,
            enc_suite,
            srk_pub_x,
            srk_pub_y,
            vols,
            slots,
            hdr_mac: buf[6544..6576].try_into().unwrap(),
        })
    }

    /// Authenticate raw 6,576-byte `ATRMFDE1` against `fde_mk`.
    pub fn verify_mac(&self, raw: &[u8], fde_mk: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>> {
        if raw.len() != FDE_HDR_SIZE {
            return Err(TpmError::Framing("fde.hdr size mismatch"));
        }
        let (k_hdr, expected_chk, _) = derive_fde_subkeys(fde_mk, &self.fde_key_id);
        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(&*k_hdr).expect("HMAC key");
        mac.update(&raw[..6544]);
        let expected_mac: [u8; 32] = mac.finalize().into_bytes().into();
        if !ct_eq(&expected_chk, &self.fde_check) || !ct_eq(&expected_mac, &self.hdr_mac) {
            return Err(TpmError::Crypto("fde.hdr MAC or check verification failed"));
        }
        Ok(k_hdr)
    }

    /// Replace or append a slot of type `slot.slot_type`.
    pub fn upsert_slot(&mut self, slot: FdeKeySlot) -> Result<()> {
        if let Some(existing) = self.slots.iter_mut().find(|s| s.slot_type == slot.slot_type) {
            *existing = slot;
            return Ok(());
        }
        if self.slots.len() >= FDE_MAX_SLOTS {
            return Err(TpmError::BoundedLimit("FDE slot table full (max 8)"));
        }
        self.slots.push(slot);
        Ok(())
    }

    /// Remove any slot matching `slot_type`.
    pub fn remove_slot(&mut self, slot_type: u8) -> bool {
        let before = self.slots.len();
        self.slots.retain(|s| s.slot_type != slot_type);
        self.slots.len() != before
    }
}

impl FdeHwm {
    pub fn seal_and_encode(&mut self, k_hdr: &[u8; 32]) -> [u8; FDE_HWM_SIZE] {
        self.version = FDE_HWM_VERSION;
        let mut buf = [0u8; FDE_HWM_SIZE];
        buf[0..8].copy_from_slice(FDE_HWM_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[16..32].copy_from_slice(&self.fde_key_id);
        buf[32..40].copy_from_slice(&self.nv_counter.to_le_bytes());
        buf[40..48].copy_from_slice(&self.gen_root.to_le_bytes());
        buf[48..56].copy_from_slice(&self.gen_root_a.to_le_bytes());
        buf[56..64].copy_from_slice(&self.gen_root_b.to_le_bytes());
        buf[64..72].copy_from_slice(&self.gen_data.to_le_bytes());

        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(k_hdr).expect("HMAC key");
        mac.update(b"atrium-fde-hwm/v1");
        mac.update(&buf[..96]);
        let tag: [u8; 32] = mac.finalize().into_bytes().into();
        self.hwm_mac = tag;
        buf[96..128].copy_from_slice(&tag);
        buf
    }

    /// Parse `ATRMHWM1` header fields without verifying the HMAC (for
    /// unprivileged callers that lack `k_hdr` and forward the header + proposed
    /// bump to `arcad` `FDE_UPDATE_HDR_MAC` for authenticated verification).
    pub fn decode_unverified(buf: &[u8]) -> Result<Self> {
        if buf.len() != FDE_HWM_SIZE {
            return Err(TpmError::Framing("fde.hwm must be exactly 128 bytes"));
        }
        if &buf[0..8] != FDE_HWM_MAGIC {
            return Err(TpmError::Framing("fde.hwm bad magic"));
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if version != FDE_HWM_VERSION {
            return Err(TpmError::Framing("fde.hwm unsupported version"));
        }
        Ok(Self {
            version,
            fde_key_id: buf[16..32].try_into().unwrap(),
            nv_counter: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
            gen_root: u64::from_le_bytes(buf[40..48].try_into().unwrap()),
            gen_root_a: u64::from_le_bytes(buf[48..56].try_into().unwrap()),
            gen_root_b: u64::from_le_bytes(buf[56..64].try_into().unwrap()),
            gen_data: u64::from_le_bytes(buf[64..72].try_into().unwrap()),
            hwm_mac: buf[96..128].try_into().unwrap(),
        })
    }

    pub fn decode_and_verify(
        buf: &[u8],
        expected_key_id: &[u8; 16],
        k_hdr: &[u8; 32],
    ) -> Result<Self> {
        let parsed = Self::decode_unverified(buf)?;
        if !ct_eq(&parsed.fde_key_id, expected_key_id) {
            return Err(TpmError::Crypto("fde.hwm fde_key_id mismatch"));
        }

        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(k_hdr).expect("HMAC key");
        mac.update(b"atrium-fde-hwm/v1");
        mac.update(&buf[..96]);
        let expected_mac: [u8; 32] = mac.finalize().into_bytes().into();
        if !ct_eq(&expected_mac, &parsed.hwm_mac) {
            return Err(TpmError::Crypto("fde.hwm MAC verification failed"));
        }

        Ok(parsed)
    }
}

/// Seal `fde_mk` to the TPM2 SRK under a `PolicyAuthorize` (plus `PolicyAuthValue` when
/// `pin` is `Some`) policy matching `stand/common/atrium_fde_tpm.c` verbatim.
pub fn seal_fde_mk_to_tpm<T: TpmTransport>(
    client: &mut TpmClient<T>,
    srk_handle: u32,
    srk_pub: &TpmtPublic,
    approved_policy_signer: &TpmsEccPoint,
    policy_ref: &[u8],
    pin: Option<&[u8]>,
    fde_mk: &[u8; 32],
) -> Result<FdeTpmBlob> {
    if policy_ref.len() > 32 {
        return Err(TpmError::InvalidArg("FDE TPM policy_ref exceeds 32 bytes"));
    }
    let pt = srk_pub
        .ecc_point()
        .ok_or(TpmError::Protocol("SRK is not a P-256 ECC key"))?;
    let mut srk_x = [0u8; 32];
    let mut srk_y = [0u8; 32];
    if pt.x.len() != 32 || pt.y.len() != 32 {
        return Err(TpmError::Protocol("SRK P-256 coordinate length invalid"));
    }
    srk_x.copy_from_slice(&pt.x);
    srk_y.copy_from_slice(&pt.y);

    let srk_name = tpmt_public_name(srk_pub)?;
    let sign_pub = TpmtPublic::external_p256_verify(approved_policy_signer.clone());
    let sign_name = tpmt_public_name(&sign_pub)?;
    let trial = client.start_auth_session(None, None, crate::wire::TPM_SE_TRIAL, false)?;
    let auth_policy_res = (|| {
        client.policy_authorize(
            trial.handle(),
            &[],
            policy_ref,
            &sign_name,
            &crate::wire::TpmTicket::empty_verified(),
        )?;
        if pin.is_some() {
            client.policy_auth_value(trial.handle())?;
        }
        client.policy_get_digest(trial.handle())
    })();
    let _ = client.flush_context(trial.handle());
    let auth_policy = auth_policy_res?;

    let user_auth = pin.unwrap_or(&[]);
    let no_da = pin.is_none();
    let sealed_pub = TpmtPublic::sealed_data(auth_policy, false, true, no_da);

    let mut hmac_sess =
        client.start_auth_session(Some((srk_handle, srk_pub)), None, TPM_SE_HMAC, true)?;
    let created = {
        let sess_auth = Auth::Session {
            session: &mut hmac_sess,
            auth_value: &[],
            decrypt_cmd: true,
            encrypt_resp: false,
        };
        client.create(srk_handle, &srk_name, user_auth, fde_mk, &sealed_pub, sess_auth)
    };
    let _ = client.flush_context(hmac_sess.handle());
    let created = created?;

    let tpm_pub = created.out_public.encode_body()?;
    if tpm_pub.len() > 256 || created.out_private.len() > 256 {
        return Err(TpmError::BoundedLimit("created FDE TPM object exceeds 256 bytes"));
    }

    Ok(FdeTpmBlob {
        srk_pub_x: srk_x,
        srk_pub_y: srk_y,
        policy_ref: policy_ref.to_vec(),
        tpm_pub,
        tpm_priv: created.out_private,
    })
}

/// Define NV counter `FDE_NV_HWM_INDEX` (`0x01800041`) if absent, then read its current value.
pub fn ensure_fde_nv_counter<T: TpmTransport>(
    client: &mut TpmClient<T>,
    nv_index: u32,
    initial_min: u64,
) -> Result<u64> {
    let nv_pub = NvPublic::counter(nv_index);
    let nv_name = nv_public_name(&nv_pub)?;
    let owner_name = TPM_RH_OWNER.to_be_bytes();
    match client.nv_define_space(TPM_RH_OWNER, &[], &nv_pub, Auth::Password(&[])) {
        Ok(()) => {
            let mut val = 0u64;
            let bumps = initial_min.clamp(1, 8);
            for _ in 0..bumps {
                client.nv_increment(TPM_RH_OWNER, &owner_name, nv_index, &nv_name, Auth::Password(&[]))?;
                val = read_fde_nv_counter(client, nv_index)?;
            }
            Ok(val)
        }
        Err(TpmError::TpmRc(rc)) if (rc & 0xFFF) == (TPM_RC_NV_DEFINED & 0xFFF) => {
            read_fde_nv_counter(client, nv_index)
        }
        Err(e) => Err(e),
    }
}

pub fn read_fde_nv_counter<T: TpmTransport>(
    client: &mut TpmClient<T>,
    nv_index: u32,
) -> Result<u64> {
    let nv_pub = NvPublic::counter(nv_index);
    let nv_name = nv_public_name(&nv_pub)?;
    let owner_name = TPM_RH_OWNER.to_be_bytes();
    let bytes = client.nv_read(
        TPM_RH_OWNER,
        &owner_name,
        nv_index,
        &nv_name,
        8,
        0,
        Auth::Password(&[]),
    )?;
    if bytes.len() != 8 {
        return Err(TpmError::Protocol("TPM NV counter read did not return 8 bytes"));
    }
    Ok(u64::from_be_bytes(bytes[..8].try_into().unwrap()))
}

pub fn bump_fde_nv_counter<T: TpmTransport>(
    client: &mut TpmClient<T>,
    nv_index: u32,
) -> Result<u64> {
    let nv_pub = NvPublic::counter(nv_index);
    let nv_name = nv_public_name(&nv_pub)?;
    let owner_name = TPM_RH_OWNER.to_be_bytes();
    client.nv_increment(
        TPM_RH_OWNER,
        &owner_name,
        nv_index,
        &nv_name,
        Auth::Password(&[]),
    )?;
    read_fde_nv_counter(client, nv_index)
}

/// Sign BOTH pre-boot `boot.policy` (PCR 11 == `0x00*32`) and post-boot `boot-post.policy`
/// (PCR 11 == `pcr11_posture_digest(mode)`) for an FDE system (`docs/spec/tessera-fde.md` §4.1).
pub fn sign_fde_boot_policies(
    sk: &SigningKey,
    manifest: &BootManifest,
    pcr4: &[u8; 32],
    pcr7: Option<&[u8; 32]>,
    mode: &str,
    policy_ref: &[u8],
) -> Result<(BootPolicy, BootPolicy)> {
    let pre = BootPolicy::sign_for_manifest_with_pcr11(
        sk,
        manifest,
        pcr4,
        pcr7,
        Some(&[0u8; 32]),
        policy_ref,
    )?;
    let post_pcr11 = pcr11_posture_digest(mode);
    let post = BootPolicy::sign_for_manifest_with_pcr11(
        sk,
        manifest,
        pcr4,
        pcr7,
        Some(&post_pcr11),
        policy_ref,
    )?;
    let _ = verifying_key_to_point(sk.verifying_key())?;
    if !ct_eq(&pre.manifest_digest, &post.manifest_digest)
        || pre.approved_policy.len() > MAX_DIGEST_SIZE
    {
        return Err(TpmError::Crypto("policy invariant violation"));
    }
    Ok((pre, post))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::{pcr_selection_with_pcr11, BootFile};

    #[test]
    fn header_hwm_roundtrip_and_tamper() {
        let mk = [0x42u8; 32];
        let kid = [0x11u8; 16];
        let v_uuid = [0x22u8; 16];
        let v_kid = [0x33u8; 16];

        let vol = FdeVolumeEntry::set_label(FDE_ROLE_ROOT, v_uuid, v_kid, "atrium-root-a").unwrap();
        let pass_slot = seal_passphrase_or_recovery_slot(
            FDE_SLOT_PASSPHRASE,
            &kid,
            b"hunter2-test-passphrase",
            &mk,
            FDE_ARGON2_MIN_MEM_KIB,
            1,
        )
        .unwrap();
        let rec_raw = [0xABu8; 16];
        let rec_str = encode_recovery_key(&rec_raw);
        let rec_dec = decode_recovery_key(&rec_str).unwrap();
        assert_eq!(&*rec_dec, &rec_raw);

        let rec_slot = seal_passphrase_or_recovery_slot(
            FDE_SLOT_RECOVERY,
            &kid,
            &*rec_dec,
            &mk,
            FDE_ARGON2_MIN_MEM_KIB,
            1,
        )
        .unwrap();

        let mut hdr = FdeHeader {
            version: FDE_HDR_VERSION,
            flags: FDE_HDR_ROOT_REQUIRED,
            fde_key_id: kid,
            fde_check: [0u8; 32],
            tpm_nv_index: FDE_NV_HWM_INDEX,
            enc_suite: FDE_SUITE_XCHACHA20_POLY,
            srk_pub_x: [0u8; 32],
            srk_pub_y: [0u8; 32],
            vols: vec![vol],
            slots: vec![pass_slot, rec_slot],
            hdr_mac: [0u8; 32],
        };
        let raw = hdr.seal_and_encode(&mk).unwrap();
        assert_eq!(raw.len(), FDE_HDR_SIZE);

        let parsed = FdeHeader::decode(&raw).unwrap();
        let k_hdr = parsed.verify_mac(&raw, &mk).unwrap();
        assert_eq!(parsed.vols[0].label_str(), "atrium-root-a");

        let unwrapped = unwrap_passphrase_or_recovery_slot(
            &parsed.fde_key_id,
            &parsed.slots[0],
            b"hunter2-test-passphrase",
        )
        .unwrap();
        assert_eq!(&*unwrapped, &mk);
        assert!(unwrap_passphrase_or_recovery_slot(&parsed.fde_key_id, &parsed.slots[0], b"wrong").is_err());

        let unwrapped_rec =
            unwrap_passphrase_or_recovery_slot(&parsed.fde_key_id, &parsed.slots[1], &*rec_dec)
                .unwrap();
        assert_eq!(&*unwrapped_rec, &mk);

        // Tamper detection on raw header
        let mut tampered = raw;
        tampered[500] ^= 1;
        let tp = FdeHeader::decode(&tampered).unwrap();
        assert!(tp.verify_mac(&tampered, &mk).is_err());

        // HWM encode/decode/verify
        let mut hwm = FdeHwm {
            version: FDE_HWM_VERSION,
            fde_key_id: kid,
            nv_counter: 5,
            gen_root: 11,
            gen_root_a: 11,
            gen_root_b: 0,
            gen_data: 3,
            hwm_mac: [0u8; 32],
        };
        let hwm_raw = hwm.seal_and_encode(&k_hdr);
        let hwm_parsed = FdeHwm::decode_and_verify(&hwm_raw, &kid, &k_hdr).unwrap();
        assert_eq!(hwm_parsed.nv_counter, 5);
        let mut bad_hwm = hwm_raw;
        bad_hwm[32] ^= 1;
        assert!(FdeHwm::decode_and_verify(&bad_hwm, &kid, &k_hdr).is_err());
    }

    #[test]
    fn crockford_recovery_detects_typos() {
        let key = [0x7Fu8, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70];
        let s = encode_recovery_key(&key);
        assert_eq!(s.len(), 35);
        // Case-insensitive + O->0 / I,L->1 normalization
        let lower = s.to_ascii_lowercase().replace('0', "o").replace('1', "l");
        assert_eq!(&*decode_recovery_key(&lower).unwrap(), &key);

        // Single symbol flip must fail 22-bit checksum
        let mut flipped = s.as_bytes().to_vec();
        flipped[0] = if flipped[0] == b'0' { b'1' } else { b'0' };
        assert!(decode_recovery_key(std::str::from_utf8(&flipped).unwrap()).is_err());
    }

    #[test]
    fn argon2id_matches_loader_c_kat() {
        // Exact match with stand/common/tests/atrium_fde_test.c KAT:
        // pw = "correct-horse-battery-staple", salt = [0x42; 16], m = 16384 KiB, t = 2, p = 1.
        let expected: [u8; 32] = [
            0xf0, 0x4b, 0x50, 0xca, 0xa8, 0xe7, 0x1b, 0x4d, 0xe6, 0xcb, 0x98, 0xe9, 0x3d, 0xa7,
            0xa9, 0x57, 0xad, 0xb2, 0xfa, 0x0f, 0xb0, 0x59, 0x07, 0xdc, 0x77, 0xed, 0x7d, 0x7e,
            0x12, 0xd1, 0x45, 0xf5,
        ];
        let salt = [0x42u8; 16];
        let kek =
            argon2id_derive(b"correct-horse-battery-staple", &salt, 16384, 2, 1).unwrap();
        assert_eq!(&*kek, &expected);
    }

    #[test]
    fn volume_key_matches_kernel_label_expectation() {
        let mk = [0x99u8; 32];
        let uuid = [0x55u8; 16];
        let vk_root = derive_volume_key(&mk, FDE_ROLE_ROOT, &uuid).unwrap();
        let vk_data = derive_volume_key(&mk, FDE_ROLE_DATA, &uuid).unwrap();
        assert_ne!(&*vk_root, &*vk_data);
    }

    #[test]
    fn boot_policy_pcr11_split_enforces_pre_and_post() {
        let sk = SigningKey::from_slice(&[0x33u8; 32]).unwrap();
        let vk = *sk.verifying_key();
        let manifest = BootManifest {
            release: "16.0-CURRENT".to_string(),
            files: vec![BootFile {
                path: "/boot/kernel/kernel".to_string(),
                sha256: [0x22u8; 32],
            }],
            allowed_tunables: vec![],
        };
        let pcr4 = [0x44u8; 32];
        let (pre, post) =
            sign_fde_boot_policies(&sk, &manifest, &pcr4, None, "tpm-sealed", FDE_POLICY_REF)
                .unwrap();

        let pre_dec = BootPolicy::decode(&pre.encode().unwrap()).unwrap();
        let post_dec = BootPolicy::decode(&post.encode().unwrap()).unwrap();

        let zero = [0u8; 32];
        let post_p11 = pcr11_posture_digest("tpm-sealed");

        pre_dec
            .verify_for_manifest_with_pcr11(&manifest, &[vk], &pcr4, None, Some(&zero))
            .unwrap();
        assert!(pre_dec
            .verify_for_manifest_with_pcr11(&manifest, &[vk], &pcr4, None, Some(&post_p11))
            .is_err());

        post_dec
            .verify_for_manifest_with_pcr11(&manifest, &[vk], &pcr4, None, Some(&post_p11))
            .unwrap();
        assert!(post_dec
            .verify_for_manifest_with_pcr11(&manifest, &[vk], &pcr4, None, Some(&zero))
            .is_err());

        // Selection explicitly includes PCR 11
        assert_eq!(pre_dec.pcrs, pcr_selection_with_pcr11(false, true).unwrap());
    }

}
