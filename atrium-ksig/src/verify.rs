//! ECDSA P-256 verification and pinned boot key trust store (`no_std`, no alloc).

#![deny(clippy::undocumented_unsafe_blocks)]

use p256::ecdsa::{Signature, VerifyingKey};
use p256::elliptic_curve::{
    group::Group,
    ops::{Invert, Reduce},
    point::{AffineCoordinates, Double},
};
use p256::{ProjectivePoint, Scalar, U256};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::envelope::{
    is_valid_build_id_len, is_valid_key_id, is_valid_target_name, SigKind, SignedEnvelope,
    VerifyError, MAX_KEY_ID_LEN, MAX_PAYLOAD_LEN, SIGN_DOMAIN,
};

pub const MAX_BOOT_KEYS: usize = 8;
pub const SEC1_COMPRESSED_LEN: usize = 33;
pub const SEC1_UNCOMPRESSED_LEN: usize = 65;

/// Reusable verification scratch workspace so kernel callers can place all
/// ECC/hash scratch state on the kernel heap (`malloc(9)`) rather than the
/// 16 KiB arm64 kernel stack.
#[repr(C)]
pub struct VerifyWorkspace {
    q: ProjectivePoint,
    g_plus_q: ProjectivePoint,
    acc: ProjectivePoint,
    tmp: ProjectivePoint,
    u1: [u8; 32],
    u2: [u8; 32],
    rx_bytes: [u8; 32],
    digest: [u8; 32],
    payload_sha: [u8; 32],
    pub(crate) vk: VerifyingKey,
}

impl VerifyWorkspace {
    /// Construct a zeroed/identity workspace (note: callers on small stacks
    /// should allocate this on the heap via `atrium_ksig_workspace_size()`).
    pub fn new() -> Self {
        Self {
            q: ProjectivePoint::IDENTITY,
            g_plus_q: ProjectivePoint::IDENTITY,
            acc: ProjectivePoint::IDENTITY,
            tmp: ProjectivePoint::IDENTITY,
            u1: [0u8; 32],
            u2: [0u8; 32],
            rx_bytes: [0u8; 32],
            digest: [0u8; 32],
            payload_sha: [0u8; 32],
            vk: VerifyingKey::from_affine(p256::AffinePoint::GENERATOR)
                .expect("P-256 generator is a valid point"),
        }
    }

    pub fn scrub(&mut self) {
        self.q = ProjectivePoint::IDENTITY;
        self.g_plus_q = ProjectivePoint::IDENTITY;
        self.acc = ProjectivePoint::IDENTITY;
        self.tmp = ProjectivePoint::IDENTITY;
        self.u1 = [0u8; 32];
        self.u2 = [0u8; 32];
        self.rx_bytes = [0u8; 32];
        self.digest = [0u8; 32];
        self.payload_sha = [0u8; 32];
    }

    /// Initialize an uninitialized workspace in place without constructing a
    /// full `VerifyWorkspace` value on the stack.
    #[inline(never)]
    pub(crate) fn init_at(dst: &mut core::mem::MaybeUninit<Self>) {
        let ptr = dst.as_mut_ptr();
        // SAFETY: `ptr` points to valid writable memory for `VerifyWorkspace`;
        // every field is written before `assume_init` is called.
        #[allow(unsafe_code)]
        unsafe {
            Self::write_fields(ptr);
        }
    }
}

#[allow(unsafe_code)]
impl VerifyWorkspace {
    unsafe fn write_fields(ptr: *mut Self) {
        // SAFETY: caller ensures `ptr` is valid, aligned, and exclusively owned.
        unsafe {
            core::ptr::addr_of_mut!((*ptr).q).write(ProjectivePoint::IDENTITY);
            core::ptr::addr_of_mut!((*ptr).g_plus_q).write(ProjectivePoint::IDENTITY);
            core::ptr::addr_of_mut!((*ptr).acc).write(ProjectivePoint::IDENTITY);
            core::ptr::addr_of_mut!((*ptr).tmp).write(ProjectivePoint::IDENTITY);
            core::ptr::addr_of_mut!((*ptr).u1).write([0u8; 32]);
            core::ptr::addr_of_mut!((*ptr).u2).write([0u8; 32]);
            core::ptr::addr_of_mut!((*ptr).rx_bytes).write([0u8; 32]);
            core::ptr::addr_of_mut!((*ptr).digest).write([0u8; 32]);
            core::ptr::addr_of_mut!((*ptr).payload_sha).write([0u8; 32]);
            core::ptr::addr_of_mut!((*ptr).vk).write(
                VerifyingKey::from_affine(p256::AffinePoint::GENERATOR)
                    .expect("P-256 generator is a valid point"),
            );
        }
    }
}

impl Default for VerifyWorkspace {
    fn default() -> Self {
        Self::new()
    }
}

/// A pinned P-256 `"boot"` public key identified by its lowercase hex `key_id`.
#[derive(Clone)]
pub struct BootKey {
    key_id: [u8; MAX_KEY_ID_LEN],
    key_id_len: u8,
    verifying_key: VerifyingKey,
}

impl BootKey {
    /// Parse a SEC1 compressed (33 B) or uncompressed (65 B) P-256 public key.
    #[inline(never)]
    pub fn from_sec1(key_id: &[u8], pubkey_sec1: &[u8]) -> Result<Self, VerifyError> {
        if !is_valid_key_id(key_id) {
            return Err(VerifyError::InvalidKeyId);
        }
        if pubkey_sec1.len() != SEC1_COMPRESSED_LEN && pubkey_sec1.len() != SEC1_UNCOMPRESSED_LEN {
            return Err(VerifyError::InvalidPublicKey);
        }
        let verifying_key = parse_sec1_key(pubkey_sec1)?;
        let mut id_buf = [0u8; MAX_KEY_ID_LEN];
        id_buf[..key_id.len()].copy_from_slice(key_id);
        Ok(Self {
            key_id: id_buf,
            key_id_len: key_id.len() as u8,
            verifying_key,
        })
    }

    pub fn key_id(&self) -> &[u8] {
        &self.key_id[..self.key_id_len as usize]
    }

    pub fn verifying_key(&self) -> &VerifyingKey {
        &self.verifying_key
    }
}

#[inline(never)]
pub(crate) fn parse_sec1_key(pubkey_sec1: &[u8]) -> Result<VerifyingKey, VerifyError> {
    VerifyingKey::from_sec1_bytes(pubkey_sec1).map_err(|_| VerifyError::InvalidPublicKey)
}

#[inline(never)]
fn point_from_vk(vk: &VerifyingKey, out: &mut ProjectivePoint) {
    *out = ProjectivePoint::from(vk.as_affine());
}

#[inline(never)]
fn point_double_in_place(acc: &mut ProjectivePoint, tmp: &mut ProjectivePoint) {
    *tmp = Double::double(acc);
    *acc = *tmp;
}

#[inline(never)]
fn point_add_in_place(acc: &mut ProjectivePoint, rhs: &ProjectivePoint, tmp: &mut ProjectivePoint) {
    *tmp = *acc + *rhs;
    *acc = *tmp;
}

#[inline(never)]
fn point_add_gen_in_place(acc: &mut ProjectivePoint, tmp: &mut ProjectivePoint) {
    *tmp = *acc + ProjectivePoint::GENERATOR;
    *acc = *tmp;
}

#[inline(never)]
fn point_add_out(a: &ProjectivePoint, b: &ProjectivePoint, out: &mut ProjectivePoint) {
    *out = *a + *b;
}

#[inline(never)]
fn point_to_affine_x(p: &ProjectivePoint, out_x: &mut [u8; 32]) {
    let aff = p.to_affine();
    out_x.copy_from_slice(&aff.x());
}

#[inline(never)]
fn prepare_shamir_scalars(
    digest: &[u8; 32],
    sig: &Signature,
    u1_out: &mut [u8; 32],
    u2_out: &mut [u8; 32],
) {
    let z = <Scalar as Reduce<U256>>::reduce_bytes(digest.into());
    let (r, s) = sig.split_scalars();
    let s_inv = *s.invert_vartime();
    u1_out.copy_from_slice(&(z * s_inv).to_bytes());
    u2_out.copy_from_slice(&(*r * s_inv).to_bytes());
}

#[inline(never)]
fn check_rx_equals_r(sig: &Signature, rx_bytes: &[u8; 32]) -> Result<(), VerifyError> {
    let (r, _) = sig.split_scalars();
    let rx = <Scalar as Reduce<U256>>::reduce_bytes(rx_bytes.into());
    if *r == rx {
        Ok(())
    } else {
        Err(VerifyError::BadSignature)
    }
}

#[inline(never)]
fn sha256_payload(payload: &[u8], out: &mut [u8; 32]) {
    let digest: [u8; 32] = Sha256::digest(payload).into();
    out.copy_from_slice(&digest);
}

#[inline(never)]
fn sha256_signing_header(header_up_to_key_id: &[u8], out: &mut [u8; 32]) {
    let mut hasher = Sha256::new();
    hasher.update(SIGN_DOMAIN);
    hasher.update(header_up_to_key_id);
    let digest: [u8; 32] = hasher.finalize().into();
    out.copy_from_slice(&digest);
}

/// Verify an ECDSA P-256 signature against `ws.digest` using Shamir's trick
/// (`u1*G + u2*Q`) with all ECC point state kept inside `ws`.
#[inline(never)]
pub(crate) fn verify_p256_prehash_ws(
    vk: &VerifyingKey,
    sig: &Signature,
    ws: &mut VerifyWorkspace,
) -> Result<(), VerifyError> {
    prepare_shamir_scalars(&ws.digest, sig, &mut ws.u1, &mut ws.u2);

    point_from_vk(vk, &mut ws.q);
    point_add_out(&ProjectivePoint::GENERATOR, &ws.q, &mut ws.g_plus_q);
    ws.acc = ProjectivePoint::IDENTITY;

    for byte_idx in 0..32usize {
        let b1 = ws.u1[byte_idx];
        let b2 = ws.u2[byte_idx];
        for shift in (0..8u8).rev() {
            point_double_in_place(&mut ws.acc, &mut ws.tmp);
            let sel = (((b1 >> shift) & 1) << 1) | ((b2 >> shift) & 1);
            match sel {
                1 => point_add_in_place(&mut ws.acc, &ws.q, &mut ws.tmp),
                2 => point_add_gen_in_place(&mut ws.acc, &mut ws.tmp),
                3 => point_add_in_place(&mut ws.acc, &ws.g_plus_q, &mut ws.tmp),
                _ => {}
            }
        }
    }

    if bool::from(ws.acc.is_identity()) {
        return Err(VerifyError::BadSignature);
    }

    point_to_affine_x(&ws.acc, &mut ws.rx_bytes);
    check_rx_equals_r(sig, &ws.rx_bytes)
}

#[inline(never)]
fn parse_der_sig(sig_der: &[u8]) -> Result<Signature, VerifyError> {
    Signature::from_der(sig_der).map_err(|_| VerifyError::MalformedDer)
}

/// Verify parsed envelope payload SHA-256, DER syntax, and P-256 ECDSA signature
/// using caller-provided workspace `ws`.
#[inline(never)]
pub(crate) fn verify_parsed_envelope_ws(
    payload: &[u8],
    env: &SignedEnvelope<'_>,
    vk: &VerifyingKey,
    ws: &mut VerifyWorkspace,
) -> Result<u64, VerifyError> {
    let sig = parse_der_sig(env.sig_der)?;

    sha256_payload(payload, &mut ws.payload_sha);
    if !bool::from(ws.payload_sha.ct_eq(&env.payload_sha256)) {
        return Err(VerifyError::PayloadDigestMismatch);
    }

    sha256_signing_header(env.signed_header, &mut ws.digest);
    verify_p256_prehash_ws(vk, &sig, ws)?;
    Ok(env.patch_epoch)
}

/// Verify a signed `atrium-klp-sig/1` envelope and payload against a slice of pinned boot keys.
pub fn verify_envelope(
    payload: &[u8],
    sig_envelope: &[u8],
    expected_kind: SigKind,
    target_name: &[u8],
    target_build_id: &[u8],
    min_epoch: u64,
    keys: &[BootKey],
) -> Result<u64, VerifyError> {
    if !is_valid_target_name(target_name) {
        return Err(VerifyError::InvalidTargetName);
    }
    if !is_valid_build_id_len(target_build_id.len()) {
        return Err(VerifyError::InvalidBuildIdLen);
    }
    if payload.is_empty() || (payload.len() as u64) > MAX_PAYLOAD_LEN {
        return Err(VerifyError::PayloadLenOutOfRange);
    }

    let env = SignedEnvelope::parse(sig_envelope)?;
    if env.kind != expected_kind {
        return Err(VerifyError::KindMismatch);
    }
    if env.target_name != target_name {
        return Err(VerifyError::TargetMismatch);
    }
    if env.target_build_id != target_build_id {
        return Err(VerifyError::BuildIdMismatch);
    }

    let epoch_ok = match expected_kind {
        SigKind::Klp => env.patch_epoch > min_epoch,
        SigKind::Kmod => env.patch_epoch >= min_epoch,
    };
    if !epoch_ok {
        return Err(VerifyError::EpochReplay);
    }

    if env.payload_len != payload.len() as u64 {
        return Err(VerifyError::PayloadLenMismatch);
    }

    if keys.is_empty() {
        return Err(VerifyError::NoTrustedKeys);
    }

    let trusted = keys
        .iter()
        .find(|k| k.key_id() == env.key_id)
        .ok_or(VerifyError::UnknownKeyId)?;

    let mut ws = VerifyWorkspace::new();
    let res = verify_parsed_envelope_ws(payload, &env, trusted.verifying_key(), &mut ws);
    ws.scrub();
    res
}

/// Verify a live patch (`kind = KLP`, strictly monotonic `patch_epoch > min_epoch`).
pub fn verify_klp(
    elf: &[u8],
    sig_envelope: &[u8],
    target_name: &[u8],
    target_build_id: &[u8],
    min_epoch: u64,
    keys: &[BootKey],
) -> Result<u64, VerifyError> {
    verify_envelope(
        elf,
        sig_envelope,
        SigKind::Klp,
        target_name,
        target_build_id,
        min_epoch,
        keys,
    )
}

/// Verify a kernel module (`kind = KMOD`, monotonic `patch_epoch >= min_epoch`).
pub fn verify_kmod(
    kmod: &[u8],
    sig_envelope: &[u8],
    target_name: &[u8],
    target_build_id: &[u8],
    min_epoch: u64,
    keys: &[BootKey],
) -> Result<u64, VerifyError> {
    verify_envelope(
        kmod,
        sig_envelope,
        SigKind::Kmod,
        target_name,
        target_build_id,
        min_epoch,
        keys,
    )
}
