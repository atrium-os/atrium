//! TPM 2.0 cryptographic primitives (SHA-256, KDFa, KDFe, AES-128-CFB, ECDH, ECDSA).
//!
//! Uses only the vetted RustCrypto crates already in `arca/` (`aes`, `hmac`,
//! `sha2`, `p256`, `subtle`, `zeroize`, `getrandom`).

use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use aes::Aes128;
use hmac::{Hmac, Mac};
use p256::ecdh::diffie_hellman;
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::sec1::{FromEncodedPoint, ToEncodedPoint};
use p256::{EncodedPoint, PublicKey, SecretKey};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::error::{Result, TpmError};
use crate::wire::{
    EcdsaSignature, NvPublic, TpmtPublic, TpmsEccPoint, Writer, TPM_ALG_SHA256,
};

type HmacSha256 = Hmac<Sha256>;

/// Strip trailing zero bytes from a TPM `authValue` per TPM 2.0 Part 1 §19.6.5.
pub fn trim_auth_zeros(auth: &[u8]) -> &[u8] {
    let mut end = auth.len();
    while end > 0 && auth.get(end - 1) == Some(&0) {
        end -= 1;
    }
    auth.get(..end).unwrap_or(&[])
}

/// Constant-time slice equality check.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Compute SHA-256 digest.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// Compute HMAC-SHA256.
pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Result<[u8; 32]> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key)
        .map_err(|_| TpmError::Crypto("invalid HMAC key"))?;
    for part in parts {
        mac.update(part);
    }
    Ok(mac.finalize().into_bytes().into())
}

/// TPM 2.0 `KDFa` (NIST SP 800-108 counter mode with HMAC-SHA256, Part 1 §11.4.10.2).
///
/// `label` MUST include the TPM trailing NUL byte (e.g. `b"ATHKEY\0"`, `b"CFB\0"`).
pub fn kdfa_sha256(
    key: &[u8],
    label: &[u8],
    context_u: &[u8],
    context_v: &[u8],
    bits: u32,
) -> Result<Zeroizing<Vec<u8>>> {
    if bits == 0 || bits > 4096 {
        return Err(TpmError::BoundedLimit("KDFa bit length out of bounds"));
    }
    let total_bytes = usize::try_from(bits.div_ceil(8))
        .map_err(|_| TpmError::BoundedLimit("KDFa byte length overflow"))?;
    let mut out = Zeroizing::new(Vec::with_capacity(total_bytes));
    let mut counter: u32 = 1;
    let bits_be = bits.to_be_bytes();

    while out.len() < total_bytes {
        let ctr_be = counter.to_be_bytes();
        let block = hmac_sha256(key, &[&ctr_be, label, context_u, context_v, &bits_be])?;
        let need = total_bytes - out.len();
        let take = need.min(block.len());
        out.extend_from_slice(
            block
                .get(..take)
                .ok_or(TpmError::Crypto("KDFa slice bounds"))?,
        );
        counter = counter
            .checked_add(1)
            .ok_or(TpmError::Crypto("KDFa counter overflow"))?;
    }

    let rem_bits = bits % 8;
    if rem_bits != 0 {
        if let Some(first) = out.first_mut() {
            let mask = (1u8 << rem_bits) - 1;
            *first &= mask;
        }
    }
    Ok(out)
}

/// TPM 2.0 `KDFe` (NIST SP 800-56A Concat KDF with SHA-256, Part 1 §11.4.10.3).
///
/// `label` MUST include the TPM trailing NUL byte (e.g. `b"SECRET\0"`).
pub fn kdfe_sha256(
    z: &[u8],
    label: &[u8],
    party_u: &[u8],
    party_v: &[u8],
    bits: u32,
) -> Result<Zeroizing<Vec<u8>>> {
    if bits == 0 || bits > 4096 {
        return Err(TpmError::BoundedLimit("KDFe bit length out of bounds"));
    }
    let total_bytes = usize::try_from(bits.div_ceil(8))
        .map_err(|_| TpmError::BoundedLimit("KDFe byte length overflow"))?;
    let mut out = Zeroizing::new(Vec::with_capacity(total_bytes));
    let mut counter: u32 = 1;

    while out.len() < total_bytes {
        let mut h = Sha256::new();
        h.update(counter.to_be_bytes());
        h.update(z);
        h.update(label);
        h.update(party_u);
        h.update(party_v);
        let block: [u8; 32] = h.finalize().into();
        let need = total_bytes - out.len();
        let take = need.min(block.len());
        out.extend_from_slice(
            block
                .get(..take)
                .ok_or(TpmError::Crypto("KDFe slice bounds"))?,
        );
        counter = counter
            .checked_add(1)
            .ok_or(TpmError::Crypto("KDFe counter overflow"))?;
    }
    Ok(out)
}

/// AES-128-CFB (128-bit feedback, NIST SP 800-38A) encryption over `aes::Aes128`.
pub fn aes_128_cfb_encrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut feedback = *iv;
    for chunk in data.chunks_mut(16) {
        let mut keystream = GenericArray::from(feedback);
        cipher.encrypt_block(&mut keystream);
        for (b, ks) in chunk.iter_mut().zip(keystream.iter()) {
            *b ^= *ks;
        }
        if chunk.len() == 16 {
            feedback.copy_from_slice(chunk);
        }
    }
    feedback.zeroize();
}

/// AES-128-CFB (128-bit feedback, NIST SP 800-38A) decryption over `aes::Aes128`.
pub fn aes_128_cfb_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut feedback = *iv;
    for chunk in data.chunks_mut(16) {
        let mut next_fb = [0u8; 16];
        let full = chunk.len() == 16;
        if full {
            next_fb.copy_from_slice(chunk);
        }
        let mut keystream = GenericArray::from(feedback);
        cipher.encrypt_block(&mut keystream);
        for (b, ks) in chunk.iter_mut().zip(keystream.iter()) {
            *b ^= *ks;
        }
        if full {
            feedback = next_fb;
        }
    }
    feedback.zeroize();
}

/// Left-pad an ECC coordinate (`<= 32` bytes) to a 32-byte big-endian P-256 scalar/field element.
pub fn pad_p256_coord(coord: &[u8]) -> Result<[u8; 32]> {
    if coord.is_empty() || coord.len() > 32 {
        return Err(TpmError::Crypto("invalid P-256 coordinate length"));
    }
    let mut out = [0u8; 32];
    let start = 32 - coord.len();
    let dst = out
        .get_mut(start..)
        .ok_or(TpmError::Crypto("P-256 padding bounds"))?;
    dst.copy_from_slice(coord);
    Ok(out)
}

/// Generate an ephemeral P-256 ECDH salt and `TPM2B_ENCRYPTED_SECRET` for `StartAuthSession`.
///
/// Returns `(encrypted_salt_wire_bytes, salt_32_bytes)`.
pub fn ecc_p256_session_salt(tpm_point: &TpmsEccPoint) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>)> {
    let tpm_x = pad_p256_coord(&tpm_point.x)?;
    let tpm_y = pad_p256_coord(&tpm_point.y)?;

    let mut sec1 = [0u8; 65];
    sec1[0] = 0x04;
    sec1[1..33].copy_from_slice(&tpm_x);
    sec1[33..65].copy_from_slice(&tpm_y);
    let tpm_pk = PublicKey::from_sec1_bytes(&sec1)
        .map_err(|_| TpmError::Crypto("invalid TPM ECC P-256 public point"))?;

    // Sample a valid ephemeral P-256 secret scalar using OS CSPRNG.
    let mut raw_sk = Zeroizing::new([0u8; 32]);
    let eph_sk = loop {
        getrandom::getrandom(&mut *raw_sk)
            .map_err(|_| TpmError::Crypto("CSPRNG failure generating ECDH secret"))?;
        if let Ok(sk) = SecretKey::from_slice(&*raw_sk) {
            break sk;
        }
    };

    let eph_pub = eph_sk.public_key().to_encoded_point(false);
    let eph_x = eph_pub
        .x()
        .ok_or(TpmError::Crypto("ephemeral point missing X"))?;
    let eph_y = eph_pub
        .y()
        .ok_or(TpmError::Crypto("ephemeral point missing Y"))?;

    let shared = diffie_hellman(eph_sk.to_nonzero_scalar(), tpm_pk.as_affine());
    let salt = kdfe_sha256(
        shared.raw_secret_bytes().as_slice(),
        b"SECRET\0",
        eph_x.as_slice(),
        &tpm_x,
        256,
    )?;

    let mut pt_w = Writer::new();
    TpmsEccPoint {
        x: eph_x.as_slice().to_vec(),
        y: eph_y.as_slice().to_vec(),
    }
    .encode(&mut pt_w)?;

    Ok((pt_w.into_vec(), salt))
}

/// Compute a TPM 2.0 `Name` (`nameAlg || SHA256(TPMT_PUBLIC)`) for a SHA-256 object.
pub fn tpmt_public_name(public: &TpmtPublic) -> Result<Vec<u8>> {
    if public.name_alg != TPM_ALG_SHA256 {
        return Err(TpmError::Protocol(
            "only SHA-256 nameAlg is supported for object Name",
        ));
    }
    let body = public.encode_body()?;
    let digest = sha256(&body);
    let mut name = Vec::with_capacity(2 + 32);
    name.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    name.extend_from_slice(&digest);
    Ok(name)
}

/// Compute a TPM 2.0 NV index `Name` (`nameAlg || SHA256(TPMS_NV_PUBLIC)`).
pub fn nv_public_name(nv: &NvPublic) -> Result<Vec<u8>> {
    if nv.name_alg != TPM_ALG_SHA256 {
        return Err(TpmError::Protocol(
            "only SHA-256 nameAlg is supported for NV Name",
        ));
    }
    let body = nv.encode_body()?;
    let digest = sha256(&body);
    let mut name = Vec::with_capacity(2 + 32);
    name.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    name.extend_from_slice(&digest);
    Ok(name)
}

/// Compute `cpHash` (`SHA256(commandCode || handleNames... || params)`).
pub fn compute_cp_hash(command_code: u32, handle_names: &[&[u8]], params: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(command_code.to_be_bytes());
    for name in handle_names {
        h.update(name);
    }
    h.update(params);
    h.finalize().into()
}

/// Compute `rpHash` (`SHA256(responseCode || commandCode || params)`).
pub fn compute_rp_hash(response_code: u32, command_code: u32, params: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(response_code.to_be_bytes());
    h.update(command_code.to_be_bytes());
    h.update(params);
    h.finalize().into()
}

/// Compute the `PolicyAuthorize` `aHash = SHA256(approvedPolicy || policyRef)`.
pub fn policy_authorize_ahash(approved_policy: &[u8], policy_ref: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(approved_policy);
    h.update(policy_ref);
    h.finalize().into()
}

/// Convert a `p256::ecdsa::VerifyingKey` to a TPM `TpmsEccPoint`.
pub fn verifying_key_to_point(vk: &VerifyingKey) -> Result<TpmsEccPoint> {
    let encoded = vk.to_encoded_point(false);
    let x = encoded
        .x()
        .ok_or(TpmError::Crypto("verifying key missing X"))?;
    let y = encoded
        .y()
        .ok_or(TpmError::Crypto("verifying key missing Y"))?;
    Ok(TpmsEccPoint {
        x: x.as_slice().to_vec(),
        y: y.as_slice().to_vec(),
    })
}

/// Sign a pre-hashed 32-byte digest with a host `p256::ecdsa::SigningKey`, returning a TPM `EcdsaSignature`.
pub fn sign_prehash_p256(sk: &SigningKey, digest: &[u8; 32]) -> Result<EcdsaSignature> {
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    let sig: Signature = sk
        .sign_prehash(digest)
        .map_err(|_| TpmError::Crypto("P-256 prehash signing failed"))?;
    let bytes = sig.to_bytes();
    Ok(EcdsaSignature {
        hash_alg: TPM_ALG_SHA256,
        r: bytes.get(..32).ok_or(TpmError::Crypto("sig R"))?.to_vec(),
        s: bytes.get(32..64).ok_or(TpmError::Crypto("sig S"))?.to_vec(),
    })
}

/// Verify a TPM `EcdsaSignature` over a 32-byte pre-hashed digest against a `TpmsEccPoint`.
pub fn verify_prehash_p256(
    point: &TpmsEccPoint,
    digest: &[u8; 32],
    sig: &EcdsaSignature,
) -> Result<()> {
    let x = pad_p256_coord(&point.x)?;
    let y = pad_p256_coord(&point.y)?;
    let mut sec1 = [0u8; 65];
    sec1[0] = 0x04;
    sec1[1..33].copy_from_slice(&x);
    sec1[33..65].copy_from_slice(&y);
    let encoded = EncodedPoint::from_bytes(&sec1)
        .map_err(|_| TpmError::Crypto("invalid P-256 public point"))?;
    let pk = Option::<PublicKey>::from(PublicKey::from_encoded_point(&encoded))
        .ok_or(TpmError::Crypto("invalid P-256 curve point"))?;
    let vk = VerifyingKey::from(pk);

    let r = pad_p256_coord(&sig.r)?;
    let s = pad_p256_coord(&sig.s)?;
    let mut rs = [0u8; 64];
    rs[..32].copy_from_slice(&r);
    rs[32..64].copy_from_slice(&s);
    let ecdsa_sig = Signature::from_slice(&rs)
        .map_err(|_| TpmError::Crypto("invalid ECDSA signature scalars"))?;
    vk.verify_prehash(digest, &ecdsa_sig)
        .map_err(|_| TpmError::Crypto("ECDSA signature verification failed"))
}

/// Fill a slice with OS cryptographic randomness via `getrandom`.
pub fn fill_random(dst: &mut [u8]) -> Result<()> {
    getrandom::getrandom(dst).map_err(|_| TpmError::Crypto("getrandom failed"))
}
