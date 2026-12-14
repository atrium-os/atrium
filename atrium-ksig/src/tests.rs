#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate std;

use std::format;
use std::string::String;
use std::sync::Mutex;
use std::vec;
use std::vec::Vec;

use crate::ffi::{
    atrium_ksig_boot_key_count, atrium_ksig_set_boot_keys, atrium_ksig_verify_kld,
    atrium_ksig_verify_kld_ws, atrium_ksig_verify_klp, atrium_ksig_verify_klp_ws,
    atrium_ksig_workspace_size, AtriumKsigBootKey,
};
use crate::{
    encode_envelope, encode_header, signing_digest_for_header, verify_klp, verify_kmod, BootKey,
    SigKind, SignedEnvelope, VerifyError, ENVELOPE_SIZE, HEADER_SIGNED_END, MAX_PAYLOAD_LEN,
};
use p256::ecdsa::{signature::hazmat::PrehashSigner, Signature, SigningKey};
use sha2::{Digest, Sha256};

static FFI_TEST_LOCK: Mutex<()> = Mutex::new(());

fn test_key(seed: u8) -> (SigningKey, [u8; 64], BootKey, Vec<u8>) {
    let sk = SigningKey::from_bytes(&[seed; 32].into()).unwrap();
    let vk = sk.verifying_key();
    let sec1 = vk.to_encoded_point(false).as_bytes().to_vec();
    let sec1_hash: [u8; 32] = Sha256::digest(&sec1).into();
    let hex_id: String = sec1_hash.iter().map(|b| format!("{b:02x}")).collect();
    let mut id_bytes = [0u8; 64];
    id_bytes.copy_from_slice(hex_id.as_bytes());
    let boot_key = BootKey::from_sec1(&id_bytes, &sec1).unwrap();
    (sk, id_bytes, boot_key, sec1)
}

fn sign_envelope(
    sk: &SigningKey,
    key_id: &[u8],
    kind: SigKind,
    patch_epoch: u64,
    target_name: &[u8],
    target_build_id: &[u8],
    payload: &[u8],
) -> [u8; ENVELOPE_SIZE] {
    let payload_sha256: [u8; 32] = Sha256::digest(payload).into();
    let mut hdr = [0u8; HEADER_SIGNED_END];
    encode_header(
        kind,
        patch_epoch,
        target_name,
        target_build_id,
        payload.len() as u64,
        &payload_sha256,
        key_id,
        &mut hdr,
    )
    .unwrap();
    let digest = signing_digest_for_header(&hdr);
    let sig: Signature = sk.sign_prehash(&digest).unwrap();
    let der = sig.to_der();
    encode_envelope(
        kind,
        patch_epoch,
        target_name,
        target_build_id,
        payload.len() as u64,
        &payload_sha256,
        key_id,
        der.as_bytes(),
    )
    .unwrap()
}

#[test]
fn valid_klp_and_kmod_signatures_verify_with_sha1_and_sha256_build_ids() {
    let (sk1, key_id1, bk1, sec1_uncompressed) = test_key(0x11);
    let (sk2, key_id2, _, _) = test_key(0x22);
    // Also test compressed SEC1 (33 bytes) public key.
    let compressed = sk2.verifying_key().to_encoded_point(true).as_bytes().to_vec();
    let bk2 = BootKey::from_sec1(&key_id2, &compressed).unwrap();
    let keys = [bk1, bk2];

    let elf = b"\x7fELF-klp-patch-payload";
    let sha1_bid = [0xabu8; 20];
    let sha256_bid = [0xcdu8; 32];

    let env_klp = sign_envelope(&sk1, &key_id1, SigKind::Klp, 10, b"kernel", &sha1_bid, elf);
    let epoch = verify_klp(elf, &env_klp, b"kernel", &sha1_bid, 9, &keys).unwrap();
    assert_eq!(epoch, 10);

    let env_kmod = sign_envelope(
        &sk2,
        &key_id2,
        SigKind::Kmod,
        10,
        b"tessera_fs.ko",
        &sha256_bid,
        elf,
    );
    assert_eq!(sec1_uncompressed.len(), 65);
    let kmod_epoch =
        verify_kmod(elf, &env_kmod, b"tessera_fs.ko", &sha256_bid, 10, &keys).unwrap();
    assert_eq!(kmod_epoch, 10);
}

#[test]
fn rejects_wrong_key_and_unconfigured_keys() {
    let (sk1, key_id1, _bk1, _) = test_key(0x31);
    let (_sk2, _key_id2, bk2, _) = test_key(0x32);
    let elf = b"patch-bytes";
    let bid = [0x11u8; 20];
    let env = sign_envelope(&sk1, &key_id1, SigKind::Klp, 2, b"kernel", &bid, elf);

    assert_eq!(
        verify_klp(elf, &env, b"kernel", &bid, 1, &[]),
        Err(VerifyError::NoTrustedKeys)
    );
    assert_eq!(
        verify_klp(elf, &env, b"kernel", &bid, 1, &[bk2.clone()]),
        Err(VerifyError::UnknownKeyId)
    );

    // Even if key_id is spoofed to match bk2's key_id, ECDSA verification fails.
    let forged = sign_envelope(&sk1, bk2.key_id(), SigKind::Klp, 2, b"kernel", &bid, elf);
    assert_eq!(
        verify_klp(elf, &forged, b"kernel", &bid, 1, &[bk2]),
        Err(VerifyError::BadSignature)
    );
}

#[test]
fn rejects_tampered_payload_epoch_target_build_id_and_replay() {
    let (sk, key_id, bk, _) = test_key(0x41);
    let keys = [bk];
    let elf = b"original-elf-payload";
    let bid = [0x22u8; 20];
    let env = sign_envelope(&sk, &key_id, SigKind::Klp, 5, b"kernel", &bid, elf);

    // Tampered payload byte (same length).
    let mut bad_elf = elf.to_vec();
    bad_elf[3] ^= 0xff;
    assert_eq!(
        verify_klp(&bad_elf, &env, b"kernel", &bid, 0, &keys),
        Err(VerifyError::PayloadDigestMismatch)
    );

    // Replayed epoch: patch_epoch <= min_epoch for KLP, patch_epoch < min_epoch for KMOD.
    assert_eq!(
        verify_klp(elf, &env, b"kernel", &bid, 5, &keys),
        Err(VerifyError::EpochReplay)
    );
    assert_eq!(
        verify_klp(elf, &env, b"kernel", &bid, 6, &keys),
        Err(VerifyError::EpochReplay)
    );
    assert_eq!(
        verify_klp(elf, &env, b"kernel", &bid, 4, &keys),
        Ok(5)
    );

    // Kind confusion: KMOD envelope rejected by verify_klp.
    let env_kmod = sign_envelope(&sk, &key_id, SigKind::Kmod, 5, b"kernel", &bid, elf);
    assert_eq!(
        verify_klp(elf, &env_kmod, b"kernel", &bid, 0, &keys),
        Err(VerifyError::KindMismatch)
    );
    assert_eq!(
        verify_kmod(elf, &env_kmod, b"kernel", &bid, 6, &keys),
        Err(VerifyError::EpochReplay)
    );

    // Target name mismatch & build_id mismatch.
    assert_eq!(
        verify_klp(elf, &env, b"tessera_fs.ko", &bid, 0, &keys),
        Err(VerifyError::TargetMismatch)
    );
    let mut wrong_bid = bid;
    wrong_bid[0] ^= 1;
    assert_eq!(
        verify_klp(elf, &env, b"kernel", &wrong_bid, 0, &keys),
        Err(VerifyError::BuildIdMismatch)
    );

    // Tampered epoch inside envelope bytes without re-signing -> BadSignature.
    let mut tampered_epoch = env;
    tampered_epoch[24..32].copy_from_slice(&99u64.to_be_bytes());
    assert_eq!(
        verify_klp(elf, &tampered_epoch, b"kernel", &bid, 0, &keys),
        Err(VerifyError::BadSignature)
    );
}

#[test]
fn rejects_malformed_der_trailing_bytes_nonzero_padding_and_oversized_payload() {
    let (sk, key_id, bk, _) = test_key(0x51);
    let keys = [bk];
    let elf = b"payload";
    let bid = [0x33u8; 20];
    let env = sign_envelope(&sk, &key_id, SigKind::Klp, 1, b"kernel", &bid, elf);

    // Trailing bytes after 320-byte envelope.
    let mut trailing = env.to_vec();
    trailing.push(0);
    assert_eq!(
        SignedEnvelope::parse(&trailing),
        Err(VerifyError::TrailingBytes)
    );
    assert_eq!(
        verify_klp(elf, &trailing, b"kernel", &bid, 0, &keys),
        Err(VerifyError::TrailingBytes)
    );

    // Truncated envelope.
    assert_eq!(
        SignedEnvelope::parse(&env[..ENVELOPE_SIZE - 1]),
        Err(VerifyError::InvalidLength)
    );

    // Non-zero padding in target_name[34..98], target_build_id[100..132], key_id[174..238], sig_der[240..320].
    for pad_offset in [34 + 63, 100 + 31, 174 + 63, 240 + 79] {
        // Note: key_id is 64 bytes so test a shorter key_id for padding test separately below.
        if pad_offset == 174 + 63 {
            continue;
        }
        let mut bad_pad = env;
        bad_pad[pad_offset] = 0x01;
        assert_eq!(
            SignedEnvelope::parse(&bad_pad),
            Err(VerifyError::NonZeroPadding),
            "offset {pad_offset}"
        );
    }

    // Short key_id with non-zero padding byte.
    let mut short_kid_env = sign_envelope(&sk, b"abcd", SigKind::Klp, 1, b"kernel", &bid, elf);
    short_kid_env[174 + 4] = 0x42;
    assert_eq!(
        SignedEnvelope::parse(&short_kid_env),
        Err(VerifyError::NonZeroPadding)
    );

    // Uppercase hex in key_id rejected.
    let mut upper_kid = env;
    upper_kid[174] = b'A';
    assert_eq!(
        SignedEnvelope::parse(&upper_kid),
        Err(VerifyError::InvalidKeyId)
    );

    // Invalid character in target_name rejected.
    let mut bad_target = env;
    bad_target[34] = b'/';
    assert_eq!(
        SignedEnvelope::parse(&bad_target),
        Err(VerifyError::InvalidTargetName)
    );

    // Malformed DER signature (valid length, zero-padded, invalid ASN.1).
    let mut bad_der = env;
    bad_der[238..240].copy_from_slice(&4u16.to_be_bytes());
    bad_der[240..320].fill(0);
    bad_der[240..244].copy_from_slice(&[0x30, 0x02, 0x02, 0x00]);
    assert_eq!(
        verify_klp(elf, &bad_der, b"kernel", &bid, 0, &keys),
        Err(VerifyError::MalformedDer)
    );

    // Oversized payload_len in envelope (> 16 MiB) and 0 payload_len.
    let mut oversized = env;
    oversized[132..140].copy_from_slice(&(MAX_PAYLOAD_LEN + 1).to_be_bytes());
    assert_eq!(
        SignedEnvelope::parse(&oversized),
        Err(VerifyError::PayloadLenOutOfRange)
    );
    let mut zero_len = env;
    zero_len[132..140].copy_from_slice(&0u64.to_be_bytes());
    assert_eq!(
        SignedEnvelope::parse(&zero_len),
        Err(VerifyError::PayloadLenOutOfRange)
    );
}

#[test]
fn ffi_set_boot_keys_and_verify_klp_round_trip() {
    let _guard = FFI_TEST_LOCK.lock().unwrap();
    let (sk, key_id, _, sec1) = test_key(0x61);
    let elf = b"ffi-klp-elf-bytes";
    let bid = [0x77u8; 32];
    let env = sign_envelope(&sk, &key_id, SigKind::Klp, 42, b"tessera_fs.ko", &bid, elf);

    // Clear keys -> fail closed with EACCES (13) and out_epoch = 0.
    // SAFETY: null pointer with count 0 is valid to clear the boot key store.
    assert_eq!(unsafe { atrium_ksig_set_boot_keys(core::ptr::null(), 0) }, 0);
    assert_eq!(atrium_ksig_boot_key_count(), 0);
    let mut out_epoch = 999u64;
    // SAFETY: `elf`, `env`, `c"tessera_fs.ko"`, `bid`, and `&mut out_epoch` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_klp(
            elf.as_ptr(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"tessera_fs.ko".as_ptr(),
            bid.as_ptr(),
            bid.len(),
            10,
            &mut out_epoch,
        )
    };
    assert_eq!(rc, 13);
    assert_eq!(out_epoch, 0);

    // Set pinned key via C ABI.
    let mut c_key = AtriumKsigBootKey {
        key_id,
        key_id_len: 64,
        pubkey: [0u8; 65],
        pubkey_len: sec1.len() as u16,
    };
    c_key.pubkey[..sec1.len()].copy_from_slice(&sec1);
    // SAFETY: `&c_key` points to 1 initialized `AtriumKsigBootKey`.
    assert_eq!(unsafe { atrium_ksig_set_boot_keys(&c_key, 1) }, 0);
    assert_eq!(atrium_ksig_boot_key_count(), 1);

    // Valid verify succeeds and writes out_epoch = 42.
    // SAFETY: all input slices, C string literal, and `out_epoch` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_klp(
            elf.as_ptr(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"tessera_fs.ko".as_ptr(),
            bid.as_ptr(),
            bid.len(),
            41,
            &mut out_epoch,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(out_epoch, 42);

    // Replay at min_epoch = 42 fails closed with EACCES (13) and resets out_epoch = 0.
    // SAFETY: all input slices, C string literal, and `out_epoch` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_klp(
            elf.as_ptr(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"tessera_fs.ko".as_ptr(),
            bid.as_ptr(),
            bid.len(),
            42,
            &mut out_epoch,
        )
    };
    assert_eq!(rc, 13);
    assert_eq!(out_epoch, 0);

    // Null pointer check returns EINVAL (22).
    // SAFETY: null `elf` pointer tests the null-check path; remaining pointers are valid.
    let rc = unsafe {
        atrium_ksig_verify_klp(
            core::ptr::null(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"kernel".as_ptr(),
            bid.as_ptr(),
            bid.len(),
            0,
            &mut out_epoch,
        )
    };
    assert_eq!(rc, 22);

    // Valid verify via heap-allocated workspace (matching kmod path) succeeds too.
    let mut ws_buf = vec![0u64; (atrium_ksig_workspace_size() + 7) / 8];
    out_epoch = 0;
    // SAFETY: `ws_buf` provides 8-byte-aligned workspace >= `atrium_ksig_workspace_size()` bytes; other pointers are valid.
    let rc = unsafe {
        atrium_ksig_verify_klp_ws(
            elf.as_ptr(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"tessera_fs.ko".as_ptr(),
            bid.as_ptr(),
            bid.len(),
            41,
            &mut out_epoch,
            ws_buf.as_mut_ptr().cast(),
            ws_buf.len() * 8,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(out_epoch, 42);

    // Undersized workspace returns EINVAL (22) and resets out_epoch = 0.
    // SAFETY: passes intentionally small `ws_len = 16` to test size validation; pointers are valid.
    let rc = unsafe {
        atrium_ksig_verify_klp_ws(
            elf.as_ptr(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"tessera_fs.ko".as_ptr(),
            bid.as_ptr(),
            bid.len(),
            41,
            &mut out_epoch,
            ws_buf.as_mut_ptr().cast(),
            16,
        )
    };
    assert_eq!(rc, 22);
    assert_eq!(out_epoch, 0);

    // Invalid C-ABI key sets are rejected and preserve existing keys.
    let compressed = sk.verifying_key().to_encoded_point(true).as_bytes().to_vec();
    let mut bad_pad_key = AtriumKsigBootKey {
        key_id,
        key_id_len: 64,
        pubkey: [0u8; 65],
        pubkey_len: compressed.len() as u16,
    };
    bad_pad_key.pubkey[..compressed.len()].copy_from_slice(&compressed);
    bad_pad_key.pubkey[compressed.len()] = 1;
    assert_eq!(
        // SAFETY: `&bad_pad_key` points to 1 initialized `AtriumKsigBootKey`.
        unsafe { atrium_ksig_set_boot_keys(&bad_pad_key, 1) },
        22
    );
    assert_eq!(atrium_ksig_boot_key_count(), 1);

    let dup_keys = [c_key, c_key];
    assert_eq!(
        // SAFETY: `dup_keys` has 2 initialized `AtriumKsigBootKey` entries.
        unsafe { atrium_ksig_set_boot_keys(dup_keys.as_ptr(), 2) },
        22
    );
    assert_eq!(atrium_ksig_boot_key_count(), 1);

    let mut bad_point_key = c_key;
    bad_point_key.pubkey.fill(0);
    bad_point_key.pubkey[0] = 0x04;
    assert_eq!(
        // SAFETY: `&bad_point_key` points to 1 initialized `AtriumKsigBootKey`.
        unsafe { atrium_ksig_set_boot_keys(&bad_point_key, 1) },
        22
    );
    assert_eq!(atrium_ksig_boot_key_count(), 1);

    // Too many keys (> MAX_BOOT_KEYS = 8) rejected.
    assert_eq!(
        // SAFETY: `count = 9 > MAX_BOOT_KEYS` is rejected before dereferencing `keys`.
        unsafe { atrium_ksig_set_boot_keys(&c_key, 9) },
        22
    );
    assert_eq!(atrium_ksig_boot_key_count(), 1);

    // Invalid target_name and build_id_len rejected with EINVAL (22).
    // SAFETY: all input pointers and `out_epoch` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_klp(
            elf.as_ptr(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"../kernel".as_ptr(),
            bid.as_ptr(),
            bid.len(),
            0,
            &mut out_epoch,
        )
    };
    assert_eq!(rc, 22);
    // SAFETY: `build_id_len = 16` is smaller than `bid.len()` and valid to test length rejection.
    let rc = unsafe {
        atrium_ksig_verify_klp(
            elf.as_ptr(),
            elf.len(),
            env.as_ptr(),
            env.len(),
            c"kernel".as_ptr(),
            bid.as_ptr(),
            16,
            0,
            &mut out_epoch,
        )
    };
    assert_eq!(rc, 22);

    // Clean up global store.
    // SAFETY: null pointer with count 0 is valid to clear the boot key store.
    assert_eq!(unsafe { atrium_ksig_set_boot_keys(core::ptr::null(), 0) }, 0);
}

#[test]
fn ffi_verify_kld_ws_enforces_kmod_kind_basename_build_id_key_and_epoch() {
    let _guard = FFI_TEST_LOCK.lock().unwrap();
    let (sk1, key_id1, _, sec1) = test_key(0x71);
    let (sk_wrong, key_id_wrong, _, _) = test_key(0x72);

    let ko = b"\x7fELF-fake-kmod-payload-hospes-trap";
    let bid = [0x99u8; 20];
    let env_ko = sign_envelope(&sk1, &key_id1, SigKind::Kmod, 5, b"hospes_trap.ko", &bid, ko);
    let env_stem = sign_envelope(&sk1, &key_id1, SigKind::Kmod, 5, b"hospes_trap", &bid, ko);
    let env_fresco = sign_envelope(&sk1, &key_id1, SigKind::Kmod, 7, b"fresco.ko", &bid, ko);
    let env_wrong_key = sign_envelope(
        &sk_wrong,
        &key_id_wrong,
        SigKind::Kmod,
        5,
        b"hospes_trap.ko",
        &bid,
        ko,
    );
    let env_wrong_kind = sign_envelope(&sk1, &key_id1, SigKind::Klp, 5, b"hospes_trap.ko", &bid, ko);

    let mut c_key = AtriumKsigBootKey {
        key_id: key_id1,
        key_id_len: 64,
        pubkey: [0u8; 65],
        pubkey_len: sec1.len() as u16,
    };
    c_key.pubkey[..sec1.len()].copy_from_slice(&sec1);
    // SAFETY: `&c_key` points to 1 initialized `AtriumKsigBootKey`.
    assert_eq!(unsafe { atrium_ksig_set_boot_keys(&c_key, 1) }, 0);

    let mut ws_buf = vec![0u64; (atrium_ksig_workspace_size() + 7) / 8];
    let ws_ptr = ws_buf.as_mut_ptr().cast();
    let ws_len = ws_buf.len() * 8;
    let mut out_epoch = 0u64;

    // 1. Valid KMOD with full path and ".ko" basename (min_epoch == patch_epoch allowed for KMOD).
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/boot/modules/hospes_trap.ko".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_ko.as_ptr(),
            env_ko.len(),
            bid.as_ptr(),
            bid.len(),
            5,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(out_epoch, 5);

    // 2. Valid KMOD when envelope target_name omits ".ko" and path includes ".ko".
    out_epoch = 0;
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/var/db/atrium/liveupd/staged/tx1/hospes_trap.ko".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_stem.as_ptr(),
            env_stem.len(),
            bid.as_ptr(),
            bid.len(),
            5,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(out_epoch, 5);

    // 3. Valid KMOD when path omits ".ko" and envelope target_name includes ".ko".
    out_epoch = 0;
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/tmp/hospes_trap".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_ko.as_ptr(),
            env_ko.len(),
            bid.as_ptr(),
            bid.len(),
            0,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(out_epoch, 5);

    // 4. Valid KMOD via direct kld_verify_fn_t entry point ("fresco.ko").
    out_epoch = 0;
    // SAFETY: all input slices, C string literal, and `out_epoch` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld(
            c"/boot/modules/fresco.ko".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_fresco.as_ptr(),
            env_fresco.len(),
            bid.as_ptr(),
            bid.len(),
            7,
            &mut out_epoch,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(out_epoch, 7);

    // 5. Wrong signing key rejected (EACCES = 13).
    out_epoch = 99;
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/boot/modules/hospes_trap.ko".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_wrong_key.as_ptr(),
            env_wrong_key.len(),
            bid.as_ptr(),
            bid.len(),
            0,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 13);
    assert_eq!(out_epoch, 0);

    // 6. Tampered .ko payload rejected (EACCES = 13).
    let mut tampered_ko = ko.to_vec();
    tampered_ko[5] ^= 0x55;
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/boot/modules/hospes_trap.ko".as_ptr(),
            tampered_ko.as_ptr(),
            tampered_ko.len(),
            env_ko.as_ptr(),
            env_ko.len(),
            bid.as_ptr(),
            bid.len(),
            0,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 13);
    assert_eq!(out_epoch, 0);

    // 7. Wrong build-id rejected (EACCES = 13).
    let mut wrong_bid = bid;
    wrong_bid[0] ^= 0x01;
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/boot/modules/hospes_trap.ko".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_ko.as_ptr(),
            env_ko.len(),
            wrong_bid.as_ptr(),
            wrong_bid.len(),
            0,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 13);
    assert_eq!(out_epoch, 0);

    // 8. Stale epoch (patch_epoch < min_epoch) rejected (EACCES = 13).
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/boot/modules/hospes_trap.ko".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_ko.as_ptr(),
            env_ko.len(),
            bid.as_ptr(),
            bid.len(),
            6,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 13);
    assert_eq!(out_epoch, 0);

    // 9. Kind confusion (KLP envelope passed to KLD verifier) rejected (EACCES = 13).
    // SAFETY: all input slices, C string literal, `out_epoch`, and aligned `ws_ptr` are valid for this call.
    let rc = unsafe {
        atrium_ksig_verify_kld_ws(
            c"/boot/modules/hospes_trap.ko".as_ptr(),
            ko.as_ptr(),
            ko.len(),
            env_wrong_kind.as_ptr(),
            env_wrong_kind.len(),
            bid.as_ptr(),
            bid.len(),
            0,
            &mut out_epoch,
            ws_ptr,
            ws_len,
        )
    };
    assert_eq!(rc, 13);

    // 10. Basename mismatch and extra extension rejected (EACCES = 13).
    for bad_path in [
        c"/boot/modules/other.ko".as_ptr(),
        c"/boot/modules/hospes_trap.ko.bak".as_ptr(),
        c"/boot/modules/hospes_trap_v2.ko".as_ptr(),
    ] {
        // SAFETY: `bad_path` is a NUL-terminated C string literal; remaining pointers and `ws_ptr` are valid.
        let rc = unsafe {
            atrium_ksig_verify_kld_ws(
                bad_path,
                ko.as_ptr(),
                ko.len(),
                env_ko.as_ptr(),
                env_ko.len(),
                bid.as_ptr(),
                bid.len(),
                0,
                &mut out_epoch,
                ws_ptr,
                ws_len,
            )
        };
        assert_eq!(rc, 13);
    }

    // 11. Invalid path forms rejected (EINVAL = 22).
    for invalid_path in [
        c"".as_ptr(),
        c"/boot/modules/".as_ptr(),
        c"/boot/modules/.".as_ptr(),
        c"/boot/modules/..".as_ptr(),
        c"/boot/modules/.ko".as_ptr(),
    ] {
        // SAFETY: `invalid_path` is a NUL-terminated C string literal; remaining pointers and `ws_ptr` are valid.
        let rc = unsafe {
            atrium_ksig_verify_kld_ws(
                invalid_path,
                ko.as_ptr(),
                ko.len(),
                env_ko.as_ptr(),
                env_ko.len(),
                bid.as_ptr(),
                bid.len(),
                0,
                &mut out_epoch,
                ws_ptr,
                ws_len,
            )
        };
        assert_eq!(rc, 22);
    }

    // Clean up global store.
    // SAFETY: null pointer with count 0 is valid to clear the boot key store.
    assert_eq!(unsafe { atrium_ksig_set_boot_keys(core::ptr::null(), 0) }, 0);
}
