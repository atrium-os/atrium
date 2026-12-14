//! Fuzz `BootManifest`, `SignedBootManifest`, `RootfsManifest`, `AbBootState` JSON,
//! and key/token parsers in `atrium-liveupd` / `opifex-catalog`.
//! Asserts bounded reads, canonical manifest invariants, no forbidden tunables,
//! and no panics.
#![no_main]

use std::sync::LazyLock;

use atrium_liveupd::ab_boot::{
    validate_rootfs_dev_token, validate_rootfs_fstype, validate_rootfs_mount_options,
    AbBootState, Slot, TpmTier, AB_STATE_SCHEMA_VERSION, MAX_AB_STATE_BYTES,
};
use atrium_liveupd::sig::{
    parse_root_toml_boot_keys, parse_spki_pem_keys, validate_ident_token, validate_kmod_token,
    MAX_KEY_FILE_BYTES, MAX_TOKEN_LEN,
};
use libfuzzer_sys::fuzz_target;
use opifex_catalog::boot::{
    is_forbidden_tunable, BootManifest, RootfsManifest, SignedBootManifest, MAX_ALLOWED_TUNABLES,
    MAX_BOOT_FILES, MAX_BOOT_MANIFEST_BYTES, MAX_SIG_LINE_BYTES,
};
use opifex_catalog::{Key, Root, ROOT_SCHEMA};
use p256::ecdsa::SigningKey;
use p256::pkcs8::{EncodePublicKey, LineEnding};

static TEST_ROOT: LazyLock<Root> = LazyLock::new(|| {
    let root_sk = SigningKey::from_bytes(&[0x11u8; 32].into()).expect("valid root key");
    let cat_sk = SigningKey::from_bytes(&[0x22u8; 32].into()).expect("valid catalog key");
    let boot_sk = SigningKey::from_bytes(&[0x33u8; 32].into()).expect("valid boot key");

    let pem = |sk: &SigningKey| -> String {
        sk.verifying_key()
            .to_public_key_pem(LineEnding::LF)
            .expect("SPKI PEM")
    };

    Root {
        schema: ROOT_SCHEMA.to_string(),
        name: "fuzz-root".to_string(),
        version: 1,
        expires: u64::MAX,
        threshold: 1,
        keys: vec![
            Key {
                pem: pem(&root_sk),
                roles: vec!["root".to_string()],
                prefixes: vec![],
                kinds: vec![],
                devices: false,
                until: None,
            },
            Key {
                pem: pem(&cat_sk),
                roles: vec!["catalog".to_string()],
                prefixes: vec![],
                kinds: vec![],
                devices: false,
                until: None,
            },
            Key {
                pem: pem(&boot_sk),
                roles: vec!["boot".to_string()],
                prefixes: vec![],
                kinds: vec![],
                devices: false,
                until: None,
            },
        ],
    }
});

fuzz_target!(|data: &[u8]| {
    let root = &*TEST_ROOT;

    // 1. RootfsManifest binary/text parser.
    let _ = RootfsManifest::parse(data);

    // 2. AbBootState JSON parsing + strict validation + bounded size check.
    if let Ok(state) = serde_json::from_slice::<AbBootState>(data) {
        if state.validate().is_ok() {
            assert_eq!(state.schema_version, AB_STATE_SCHEMA_VERSION);
            for meta in [&state.slot_a, &state.slot_b].into_iter().flatten() {
                assert!(meta.file_count >= 1 && meta.file_count <= MAX_BOOT_FILES);
                assert!(!meta.release.is_empty());
                assert!(!meta.release.bytes().any(|b| b < 0x20 || b == 0x7f));
                assert_eq!(meta.rootfs_fstype.is_some(), meta.rootfs_dev.is_some());
            }
            if data.len() <= MAX_AB_STATE_BYTES {
                let re = serde_json::to_vec(&state).expect("validated AbBootState must serialize");
                let back: AbBootState = serde_json::from_slice(&re).expect("round-trip JSON");
                assert_eq!(back, state);
            }
        }
    }

    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    // 3. BootManifest canonical text parsing + security invariants.
    let bm_res = BootManifest::parse(text);
    if text.len() > MAX_BOOT_MANIFEST_BYTES {
        assert!(bm_res.is_err(), "oversized boot manifest must be rejected");
    }
    if let Ok(bm) = bm_res {
        assert_eq!(bm.canonical_text(), text, "parsed manifest must be canonical");
        assert!(!bm.files.is_empty() && bm.files.len() <= MAX_BOOT_FILES);
        assert!(bm.allowed_tunables.len() <= MAX_ALLOWED_TUNABLES);
        for f in &bm.files {
            assert!(f.path.starts_with("/boot/"));
            assert!(!f.path.split('/').any(|seg| seg == "." || seg == ".."));
        }
        for t in &bm.allowed_tunables {
            assert!(!is_forbidden_tunable(t), "forbidden tunable accepted: {t:?}");
        }
        // Forbidden tunables must always be refused by check_tunable.
        assert!(bm.check_tunable("boot_single", "1").is_err());
        assert!(bm.check_tunable("kern.securelevel", "-1").is_err());
        assert_eq!(BootManifest::parse(&bm.canonical_text()), Ok(bm));
    }

    // 4. SignedBootManifest::parse_and_verify (split input into manifest + sig line).
    if let Some((manifest_part, sig_part)) = text.split_once("\n---\n") {
        let sbm_res = SignedBootManifest::parse_and_verify(manifest_part, sig_part, root);
        if sig_part.len() > MAX_SIG_LINE_BYTES {
            assert!(sbm_res.is_err(), "oversized sig_line must be rejected");
        }
        if let Ok(sbm) = sbm_res {
            assert!(sbm.verify_with_root(root).is_ok());
        }
    } else {
        let _ = SignedBootManifest::parse_and_verify(text, text, root);
    }

    // 5. Key/token & rootfs validation helpers (bounded reads and strict character sets).
    let pem_res = parse_spki_pem_keys(text);
    let root_res = parse_root_toml_boot_keys(text);
    if text.len() > MAX_KEY_FILE_BYTES {
        assert!(pem_res.is_err());
        assert!(root_res.is_err());
    }

    if validate_ident_token(text, MAX_TOKEN_LEN).is_ok() {
        assert!(!text.is_empty() && text.len() <= MAX_TOKEN_LEN);
        assert!(!text.contains(".."));
    }
    if validate_kmod_token(text).is_ok() {
        assert!(!text.is_empty() && text.len() <= MAX_TOKEN_LEN);
        assert!(text.as_bytes()[0].is_ascii_alphanumeric());
    }
    let _ = Slot::parse(text);
    let _ = TpmTier::parse(text);
    let _ = validate_rootfs_fstype(text);
    let _ = validate_rootfs_mount_options(text);
    let _ = validate_rootfs_dev_token(text, false);
    let _ = validate_rootfs_dev_token(text, true);
});
