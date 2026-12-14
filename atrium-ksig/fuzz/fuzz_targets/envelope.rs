//! Fuzz `atrium_ksig` canonical `atrium-klp-sig/1` envelope parsing and verification.
//! Asserts strict length/padding/field validation, no panics, and that `verify_envelope`
//! never succeeds on arbitrary inputs with mismatched digest or signature.
#![no_main]

use std::sync::LazyLock;

use atrium_ksig::{
    encode_envelope, verify_envelope, BootKey, SigKind, SignedEnvelope, VerifyError,
    VerifyWorkspace, BUILD_ID_SHA1_LEN, BUILD_ID_SHA256_LEN, ENVELOPE_SIZE, MAX_KEY_ID_LEN,
    MAX_PAYLOAD_LEN, MAX_SIG_DER_LEN, MAX_TARGET_NAME_LEN,
};
use libfuzzer_sys::fuzz_target;
use p256::ecdsa::{signature::hazmat::PrehashVerifier, Signature, SigningKey};
use sha2::{Digest, Sha256};

static TEST_BOOT_KEY: LazyLock<BootKey> = LazyLock::new(|| {
    let sk = SigningKey::from_bytes(&[0x5au8; 32].into()).expect("valid P-256 test key");
    let vk = sk.verifying_key();
    let sec1 = vk.to_encoded_point(false).as_bytes().to_vec();
    let hash: [u8; 32] = Sha256::digest(&sec1).into();
    let mut key_id = [0u8; 64];
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, b) in hash.iter().enumerate() {
        key_id[i * 2] = HEX[(b >> 4) as usize];
        key_id[i * 2 + 1] = HEX[(b & 0xf) as usize];
    }
    BootKey::from_sec1(&key_id, &sec1).expect("valid test BootKey")
});

fuzz_target!(|data: &[u8]| {
    let boot_key = &*TEST_BOOT_KEY;
    let keys = std::slice::from_ref(boot_key);

    // Exercise VerifyWorkspace initialization and scrubbing.
    let mut ws = Box::new(VerifyWorkspace::new());
    ws.scrub();

    // Exercise BootKey::from_sec1 on arbitrary slices.
    if data.len() >= 2 {
        let split = (data[0] as usize).min(data.len() - 1);
        let _ = BootKey::from_sec1(&data[1..=split], &data[split + 1..]);
    }

    // 1. Parse envelope strictly.
    let parsed = SignedEnvelope::parse(data);
    if data.len() != ENVELOPE_SIZE {
        assert!(
            parsed.is_err(),
            "envelope of length {} != {} must be rejected",
            data.len(),
            ENVELOPE_SIZE
        );
    }

    let (env_slice, payload) = if data.len() > ENVELOPE_SIZE {
        (&data[..ENVELOPE_SIZE], &data[ENVELOPE_SIZE..])
    } else {
        (data, b"atrium-ksig-fuzz-payload".as_slice())
    };

    if let Ok(env) = parsed {
        assert!(env.payload_len >= 1 && env.payload_len <= MAX_PAYLOAD_LEN);
        assert!(!env.target_name.is_empty() && env.target_name.len() <= MAX_TARGET_NAME_LEN);
        assert!(
            env.target_build_id.len() == BUILD_ID_SHA1_LEN
                || env.target_build_id.len() == BUILD_ID_SHA256_LEN
        );
        assert!(!env.key_id.is_empty() && env.key_id.len() <= MAX_KEY_ID_LEN);
        assert!(!env.sig_der.is_empty() && env.sig_der.len() <= MAX_SIG_DER_LEN);

        // Strict canonical encoding must round-trip byte-for-byte.
        let reencoded = encode_envelope(
            env.kind,
            env.patch_epoch,
            env.target_name,
            env.target_build_id,
            env.payload_len,
            &env.payload_sha256,
            env.key_id,
            env.sig_der,
        )
        .expect("parsed envelope must re-encode cleanly");
        assert_eq!(reencoded.as_slice(), data);

        // Exercise verify_envelope using the parsed target metadata so fuzzer reaches digest/sig checks.
        let res = verify_envelope(
            payload,
            data,
            env.kind,
            env.target_name,
            env.target_build_id,
            0,
            keys,
        );
        let actual_digest: [u8; 32] = Sha256::digest(payload).into();
        if actual_digest != env.payload_sha256
            || env.payload_len != payload.len() as u64
            || env.key_id != boot_key.key_id()
        {
            assert!(
                res.is_err(),
                "verify_envelope succeeded despite mismatched digest/length/key_id: {res:?}"
            );
        } else if res.is_ok() {
            // If it ever accepted, an independent P-256 verifier must also agree.
            let sig = Signature::from_der(env.sig_der).expect("valid DER");
            boot_key
                .verifying_key()
                .verify_prehash(&env.signing_digest(), &sig)
                .expect("accepted signature must verify independently");
        }
    }

    // 2. Also call verify_envelope directly against fixed target metadata and arbitrary bytes.
    let bid_sha1 = [0x11u8; BUILD_ID_SHA1_LEN];
    let res_fixed = verify_envelope(payload, env_slice, SigKind::Klp, b"kernel", &bid_sha1, 1, keys);
    if let Ok(env) = SignedEnvelope::parse(env_slice) {
        let actual_digest: [u8; 32] = Sha256::digest(payload).into();
        if actual_digest != env.payload_sha256 || env.key_id != boot_key.key_id() {
            assert!(res_fixed.is_err());
        }
    } else {
        assert!(res_fixed.is_err());
    }

    // Empty trusted key slice must never succeed.
    assert!(matches!(
        verify_envelope(payload, env_slice, SigKind::Kmod, b"kernel", &bid_sha1, 0, &[]),
        Err(VerifyError::InvalidLength
            | VerifyError::TrailingBytes
            | VerifyError::BadMagic
            | VerifyError::UnsupportedVersion
            | VerifyError::InvalidKind
            | VerifyError::KindMismatch
            | VerifyError::InvalidTargetName
            | VerifyError::NonZeroPadding
            | VerifyError::InvalidBuildIdLen
            | VerifyError::PayloadLenOutOfRange
            | VerifyError::InvalidKeyId
            | VerifyError::InvalidSigDerLen
            | VerifyError::TargetMismatch
            | VerifyError::BuildIdMismatch
            | VerifyError::EpochReplay
            | VerifyError::PayloadLenMismatch
            | VerifyError::NoTrustedKeys)
    ));
});
