//! Unit tests: NIST AES-128-CFB128 KAT, KDFs, firmware advisories, and bounded hostile-response parsing.

use atrium_tpm::client::TpmClient;
use atrium_tpm::crypto::{
    aes_128_cfb_decrypt, aes_128_cfb_encrypt, kdfa_sha256, kdfe_sha256, trim_auth_zeros,
};
use atrium_tpm::probe::{check_firmware_advisory, MFR_AMD, MFR_IBM, MFR_IFX, MFR_INTC, MFR_STM};
use atrium_tpm::transport::{SwtpmSpec, TpmTransport, TransportKind};
use atrium_tpm::wire::{
    parse_response, EcdsaSignature, Reader, TpmContext, TpmtPublic, HEADER_SIZE, MAX_RESPONSE_SIZE,
    TPM_CAP_PCRS, TPM_CAP_TPM_PROPERTIES, TPM_PT_MANUFACTURER, TPM_ST_NO_SESSIONS, TPM_ST_SESSIONS,
};
use atrium_tpm::{Result, TpmError};

struct StubTransport {
    reply: Vec<u8>,
}

impl TpmTransport for StubTransport {
    fn transmit(&mut self, _command: &[u8]) -> Result<Vec<u8>> {
        Ok(self.reply.clone())
    }

    fn kind(&self) -> TransportKind {
        TransportKind::SwtpmUnix
    }
}

#[test]
fn nist_sp800_38a_aes_128_cfb128_kat() {
    // NIST SP 800-38A F.3.13 CFB128-AES128.Encrypt / Decrypt
    let key: [u8; 16] = [
        0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f,
        0x3c,
    ];
    let iv: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    let pt: [u8; 32] = [
        0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93, 0x17,
        0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac, 0x45, 0xaf,
        0x8e, 0x51,
    ];
    let expected_ct: [u8; 32] = [
        0x3b, 0x3f, 0xd9, 0x2e, 0xb7, 0x2d, 0xad, 0x20, 0x33, 0x34, 0x49, 0xf8, 0xe8, 0x3c, 0xfb,
        0x4a, 0xc8, 0xa6, 0x45, 0x37, 0xa0, 0xb3, 0xa9, 0x3f, 0xcd, 0xe3, 0xcd, 0xad, 0x9f, 0x1c,
        0xe5, 0x8b,
    ];

    let mut buf = pt;
    aes_128_cfb_encrypt(&key, &iv, &mut buf);
    assert_eq!(buf, expected_ct);

    aes_128_cfb_decrypt(&key, &iv, &mut buf);
    assert_eq!(buf, pt);

    // Partial final block round-trip (23 bytes, non-multiple of 16).
    let mut partial = *b"atrium-tpm-partial-blk!";
    let orig = partial;
    aes_128_cfb_encrypt(&key, &iv, &mut partial);
    assert_ne!(partial, orig);
    aes_128_cfb_decrypt(&key, &iv, &mut partial);
    assert_eq!(partial, orig);
}

#[test]
fn kdf_and_auth_trim_checks() {
    assert_eq!(trim_auth_zeros(b"abc\0\0"), b"abc");
    assert_eq!(trim_auth_zeros(b"\0\0\0"), b"");
    assert_eq!(trim_auth_zeros(b""), b"");

    let k1 = kdfa_sha256(b"key", b"ATHKEY\0", b"u", b"v", 256).unwrap();
    let k2 = kdfa_sha256(b"key", b"ATHKEY\0", b"u", b"v", 256).unwrap();
    assert_eq!(&*k1, &*k2);
    assert_eq!(k1.len(), 32);

    let s1 = kdfe_sha256(b"shared", b"SECRET\0", b"u", b"v", 256).unwrap();
    assert_eq!(s1.len(), 32);
    assert!(kdfa_sha256(b"key", b"L\0", b"u", b"v", 0).is_err());
    assert!(kdfe_sha256(b"z", b"L\0", b"u", b"v", 8192).is_err());
}

#[test]
fn swtpm_spec_parsing() {
    assert_eq!(
        SwtpmSpec::parse("unix:/tmp/tpm.sock").unwrap(),
        SwtpmSpec::Unix("/tmp/tpm.sock".into())
    );
    assert_eq!(
        SwtpmSpec::parse("/var/run/swtpm.sock").unwrap(),
        SwtpmSpec::Unix("/var/run/swtpm.sock".into())
    );
    assert_eq!(
        SwtpmSpec::parse("tcp:127.0.0.1:2321").unwrap(),
        SwtpmSpec::Tcp("127.0.0.1:2321".into())
    );
    assert_eq!(
        SwtpmSpec::parse("127.0.0.1:2321").unwrap(),
        SwtpmSpec::Tcp("127.0.0.1:2321".into())
    );
    assert!(SwtpmSpec::parse("").is_err());
    assert!(SwtpmSpec::parse("unix:").is_err());
    assert!(SwtpmSpec::parse("tcp:noport").is_err());

    // Nonexistent device node fails cleanly; probe_system(None) degrades to Tier N if absent.
    assert!(matches!(
        atrium_tpm::DevTpm::open("/nonexistent/atrium-tpm0"),
        Err(TpmError::Io(_))
    ));
    if !std::path::Path::new("/dev/tpm0").exists() {
        let rep = atrium_tpm::probe_system(None).expect("probe_system(None) without /dev/tpm0");
        assert!(!rep.present);
        assert_eq!(rep.tier, atrium_tpm::HardwareTier::N);
    }
}

#[test]
fn known_bad_firmware_advisories() {
    // Intel PTT TPM-FAIL vulnerable vs patched.
    let v1_11_8 = (11 << 16) | 8;
    let adv = check_firmware_advisory(MFR_INTC, v1_11_8, 65 << 16).expect("vulnerable Intel 11.8.65");
    assert_eq!(adv.id, "INTEL-SA-00297");
    assert!(adv.allow_sealing);
    assert!(!adv.allow_device_bound_signing);
    assert!(check_firmware_advisory(MFR_INTC, v1_11_8, 70 << 16).is_none());

    let v1_402 = (402 << 16) | 1;
    assert!(check_firmware_advisory(MFR_INTC, v1_402, 0).is_some());

    // Infineon ROCA vulnerable vs patched.
    assert!(check_firmware_advisory(MFR_IFX, (6 << 16) | 40, 0).is_some());
    assert!(check_firmware_advisory(MFR_IFX, (7 << 16) | 62, 0).is_some());
    assert!(check_firmware_advisory(MFR_IFX, (7 << 16) | 63, 0).is_none());
    assert!(check_firmware_advisory(MFR_IFX, (13 << 16) | 12, 0).is_none());

    // STMicro TPM-FAIL vulnerable vs patched.
    assert!(check_firmware_advisory(MFR_STM, (73 << 16) | 3, 0).is_some());
    assert!(check_firmware_advisory(MFR_STM, (73 << 16) | 4, 0).is_none());

    // IBM swtpm and AMD unaffected.
    assert!(check_firmware_advisory(MFR_IBM, (2019 << 16) | 1, 0).is_none());
    assert!(check_firmware_advisory(MFR_AMD, (3 << 16) | 27, 0).is_none());
}

#[test]
fn hostile_response_parser_bounds() {
    // 1. Short frames (0..9 bytes).
    for len in 0..HEADER_SIZE {
        let buf = vec![0u8; len];
        assert!(matches!(parse_response(&buf, 0), Err(TpmError::Framing(_))));
    }

    // 2. Oversized frame (> MAX_RESPONSE_SIZE).
    let oversized = vec![0u8; MAX_RESPONSE_SIZE + 1];
    assert!(matches!(
        parse_response(&oversized, 0),
        Err(TpmError::BoundedLimit(_))
    ));

    // 3. Declared size mismatch (header says 100, actual is 10).
    let mut mismatch = Vec::new();
    mismatch.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
    mismatch.extend_from_slice(&100u32.to_be_bytes());
    mismatch.extend_from_slice(&0u32.to_be_bytes());
    assert!(matches!(
        parse_response(&mismatch, 0),
        Err(TpmError::Framing(_))
    ));

    // 4. Unknown tag.
    let mut bad_tag = Vec::new();
    bad_tag.extend_from_slice(&0x9999u16.to_be_bytes());
    bad_tag.extend_from_slice(&10u32.to_be_bytes());
    bad_tag.extend_from_slice(&0u32.to_be_bytes());
    assert!(matches!(
        parse_response(&bad_tag, 0),
        Err(TpmError::Framing(_))
    ));

    // 5. Non-zero TPM_RC with trailing bytes must fail as Framing, not TpmRc.
    let mut err_trailing = Vec::new();
    err_trailing.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
    err_trailing.extend_from_slice(&12u32.to_be_bytes());
    err_trailing.extend_from_slice(&0x0000_0101u32.to_be_bytes());
    err_trailing.extend_from_slice(&[0xAA, 0xBB]);
    assert!(matches!(
        parse_response(&err_trailing, 0),
        Err(TpmError::Framing(_))
    ));

    // 6. Clean non-zero TPM_RC returns TpmRc.
    let mut err_clean = Vec::new();
    err_clean.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
    err_clean.extend_from_slice(&10u32.to_be_bytes());
    err_clean.extend_from_slice(&0x0000_098Eu32.to_be_bytes());
    assert!(matches!(
        parse_response(&err_clean, 0),
        Err(TpmError::TpmRc(0x0000_098E))
    ));

    // 7. ST_SESSIONS with parameterSize > remaining bytes.
    let mut bad_param_sz = Vec::new();
    bad_param_sz.extend_from_slice(&TPM_ST_SESSIONS.to_be_bytes());
    bad_param_sz.extend_from_slice(&14u32.to_be_bytes());
    bad_param_sz.extend_from_slice(&0u32.to_be_bytes());
    bad_param_sz.extend_from_slice(&9999u32.to_be_bytes());
    assert!(matches!(
        parse_response(&bad_param_sz, 0),
        Err(TpmError::Framing(_))
    ));

    // 8. Hostile GetCapability claiming 0x7FFF_FFFF properties -> BoundedLimit without OOM.
    let mut cap_bomb = Vec::new();
    cap_bomb.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
    cap_bomb.extend_from_slice(&19u32.to_be_bytes());
    cap_bomb.extend_from_slice(&0u32.to_be_bytes());
    cap_bomb.push(0); // moreData
    cap_bomb.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
    cap_bomb.extend_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
    let mut client = TpmClient::new(StubTransport { reply: cap_bomb });
    assert!(matches!(
        client.get_capability(TPM_CAP_TPM_PROPERTIES, TPM_PT_MANUFACTURER, 1),
        Err(TpmError::BoundedLimit(_))
    ));

    // 9. Hostile GetCapability claiming 255 PCR banks -> BoundedLimit without OOM.
    let mut pcr_bomb = Vec::new();
    pcr_bomb.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
    pcr_bomb.extend_from_slice(&19u32.to_be_bytes());
    pcr_bomb.extend_from_slice(&0u32.to_be_bytes());
    pcr_bomb.push(0);
    pcr_bomb.extend_from_slice(&TPM_CAP_PCRS.to_be_bytes());
    pcr_bomb.extend_from_slice(&255u32.to_be_bytes());
    let mut client2 = TpmClient::new(StubTransport { reply: pcr_bomb });
    assert!(matches!(
        client2.get_capability(TPM_CAP_PCRS, 0, 8),
        Err(TpmError::BoundedLimit(_))
    ));

    // 10. Deterministic pseudo-random fuzzing of all response/struct decoders (5,000 inputs).
    let mut state: u64 = 0x5EED_CAFE_BEEF_1234;
    let mut next_byte = || -> u8 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 24) as u8
    };
    for i in 0..5000usize {
        let len = (i * 19) % 512;
        let mut raw = vec![0u8; len];
        for b in &mut raw {
            *b = next_byte();
        }
        // Inject valid-looking tag/size occasionally to reach deeper branches.
        if len >= 10 && i % 3 == 0 {
            let tag = if i % 2 == 0 { TPM_ST_NO_SESSIONS } else { TPM_ST_SESSIONS };
            raw[0..2].copy_from_slice(&tag.to_be_bytes());
            raw[2..6].copy_from_slice(&(len as u32).to_be_bytes());
            raw[6..10].copy_from_slice(&0u32.to_be_bytes());
        }
        let _ = parse_response(&raw, i % 4);
        let mut r1 = Reader::new(&raw);
        let _ = TpmtPublic::decode_tpm2b(&mut r1);
        let mut r2 = Reader::new(&raw);
        let _ = EcdsaSignature::decode(&mut r2);
        let mut r3 = Reader::new(&raw);
        let _ = TpmContext::decode(&mut r3);
    }
}

#[test]
fn boot_manifest_root_toml_and_offline_policy_checks() {
    use atrium_tpm::boot::{
        parse_root_toml_boot_keys, verifying_key_to_pem, BootFile, BootManifest, BootPolicy,
        SignedBootManifest, DEFAULT_BOOT_POLICY_REF,
    };
    use p256::ecdsa::SigningKey;

    let sk_root = SigningKey::from_slice(&[0x11u8; 32]).unwrap();
    let sk_cat = SigningKey::from_slice(&[0x22u8; 32]).unwrap();
    let sk_plat = SigningKey::from_slice(&[0x33u8; 32]).unwrap();
    let sk_boot = SigningKey::from_slice(&[0x44u8; 32]).unwrap();
    let sk_rogue = SigningKey::from_slice(&[0x55u8; 32]).unwrap();

    let pem_root = verifying_key_to_pem(sk_root.verifying_key()).unwrap();
    let pem_cat = verifying_key_to_pem(sk_cat.verifying_key()).unwrap();
    let pem_plat = verifying_key_to_pem(sk_plat.verifying_key()).unwrap();
    let pem_boot = verifying_key_to_pem(sk_boot.verifying_key()).unwrap();

    let root_toml = format!(
        "schema = \"atrium-catalog-root/1\"\nname = \"Atrium\"\nversion = 1\nexpires = 2000000000\nthreshold = 1\n\
         \n[[key]]\npem = \"\"\"\n{pem_root}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"\n{pem_cat}\"\"\"\nroles = [\"catalog\"]\n\
         \n[[key]]\npem = \"\"\"\n{pem_plat}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\n\
         \n[[key]]\npem = \"\"\"\n{pem_boot}\"\"\"\nroles = [\"boot\"]\n"
    );

    let boot_keys = parse_root_toml_boot_keys(&root_toml).unwrap();
    assert_eq!(boot_keys.len(), 1);
    assert_eq!(boot_keys[0], *sk_boot.verifying_key());

    // Mixed/scoped/unknown roles in root.toml must fail closed.
    let bad_mixed = root_toml.replace("roles = [\"boot\"]", "roles = [\"boot\", \"platform\"]");
    assert!(parse_root_toml_boot_keys(&bad_mixed).is_err());
    let bad_scoped = root_toml.replace("roles = [\"boot\"]", "roles = [\"boot\"]\nprefixes = [\"org.atrium.\"]");
    assert!(parse_root_toml_boot_keys(&bad_scoped).is_err());
    let bad_unknown = root_toml.replace("roles = [\"boot\"]", "roles = [\"unknown\"]");
    assert!(parse_root_toml_boot_keys(&bad_unknown).is_err());

    let manifest = BootManifest::new(
        "16.0-CURRENT-atrium-p5",
        vec![
            BootFile { path: "/boot/kernel/kernel".into(), sha256: [0xAAu8; 32] },
            BootFile { path: "/boot/kernel/tessera_fs.ko".into(), sha256: [0xBBu8; 32] },
        ],
        vec!["console".into(), "autoboot_delay".into()],
    )
    .unwrap();
    let signed = manifest.sign(&sk_boot).unwrap();
    let parsed = SignedBootManifest::parse_and_verify_root_toml(&signed.raw, &signed.sig_line(), &root_toml).unwrap();
    assert_eq!(parsed.manifest, manifest);

    // Non-boot keys (platform, catalog, root, rogue) must fail verification.
    for non_boot in [&sk_plat, &sk_cat, &sk_root, &sk_rogue] {
        let bad_sig = manifest.sign(non_boot).unwrap();
        assert!(SignedBootManifest::parse_and_verify_root_toml(&bad_sig.raw, &bad_sig.sig_line(), &root_toml).is_err());
    }

    // Tunable & module checks (including L2 loader-indirection refusals & L3 /boot/ prefix).
    assert!(manifest.check_tunable("console", "efi").is_ok());
    for bad_t in [
        "boot_single",
        "kern.securelevel",
        "evil_load",
        "loader_conf_files",
        "loader_conf_dirs",
        "local_loader_conf_files",
        "nextboot_enable",
        "nextboot_conf",
        "module_blacklist",
        "hw.unlisted",
    ] {
        assert!(manifest.check_tunable(bad_t, "1").is_err(), "{bad_t} must be refused");
    }
    assert!(BootManifest::new(
        "16.0-CURRENT-atrium-p5",
        vec![BootFile { path: "kernel".into(), sha256: [0xAAu8; 32] }],
        vec![],
    )
    .is_err());
    assert!(manifest.check_file("/boot/kernel/kernel", &[0xAAu8; 32]).is_ok());
    assert!(manifest.check_file("/boot/kernel/kernel", &[0xCCu8; 32]).is_err());
    assert!(manifest.check_file("/boot/kernel/unlisted.ko", &[0xBBu8; 32]).is_err());

    // Duplicate header fields and duplicate [[key]] fields in root.toml must fail closed (M3).
    let dup_hdr = format!("{root_toml}\nthreshold = 1\n");
    assert!(parse_root_toml_boot_keys(&dup_hdr).is_err());
    let dup_blk = root_toml.replacen("roles = [\"boot\"]", "roles = [\"boot\"]\nroles = [\"boot\"]", 1);
    assert!(parse_root_toml_boot_keys(&dup_blk).is_err());

    // Offline BootPolicy roundtrip and verification (both without and with PCR 7).
    let pcr4 = [0x44u8; 32];
    let pcr7 = [0x77u8; 32];
    for opt_pcr7 in [None, Some(&pcr7)] {
        let pol = BootPolicy::sign_for_manifest(&sk_boot, &manifest, &pcr4, opt_pcr7, DEFAULT_BOOT_POLICY_REF).unwrap();
        let enc = pol.encode().unwrap();
        let dec = BootPolicy::decode(&enc).unwrap();
        assert_eq!(pol, dec);
        dec.verify_for_manifest(&manifest, &boot_keys, &pcr4, opt_pcr7).unwrap();
        // Wrong PCR 4, wrong PCR 7 presence, or rogue signer fails.
        assert!(dec.verify_for_manifest(&manifest, &boot_keys, &[0x01u8; 32], opt_pcr7).is_err());
        let bad_pol = BootPolicy::sign_for_manifest(&sk_plat, &manifest, &pcr4, opt_pcr7, DEFAULT_BOOT_POLICY_REF).unwrap();
        assert!(bad_pol.verify_for_manifest(&manifest, &boot_keys, &pcr4, opt_pcr7).is_err());
    }
}

/// Shared golden vectors cross-checked byte-for-byte with `portcullis/opifex-catalog/src/tests.rs`.
#[test]
fn boot_golden_vectors_match_opifex_catalog() {
    use atrium_tpm::boot::{
        hex_encode, parse_root_toml_boot_keys, verifying_key_id_hex, verifying_key_to_pem,
        BootFile, BootManifest, SignedBootManifest,
    };
    use p256::ecdsa::SigningKey;

    let sk_r1 = SigningKey::from_slice(&[0x11u8; 32]).unwrap();
    let sk_r2 = SigningKey::from_slice(&[0x12u8; 32]).unwrap();
    let sk_cat = SigningKey::from_slice(&[0x21u8; 32]).unwrap();
    let sk_plat_new = SigningKey::from_slice(&[0x31u8; 32]).unwrap();
    let sk_plat_old = SigningKey::from_slice(&[0x32u8; 32]).unwrap();
    let sk_boot = SigningKey::from_slice(&[0x41u8; 32]).unwrap();

    let pem_r1 = verifying_key_to_pem(sk_r1.verifying_key()).unwrap();
    let pem_r2 = verifying_key_to_pem(sk_r2.verifying_key()).unwrap();
    let pem_cat = verifying_key_to_pem(sk_cat.verifying_key()).unwrap();
    let pem_plat_new = verifying_key_to_pem(sk_plat_new.verifying_key()).unwrap();
    let pem_plat_old_escaped = verifying_key_to_pem(sk_plat_old.verifying_key())
        .unwrap()
        .replace('\n', "\\n");
    let pem_boot = verifying_key_to_pem(sk_boot.verifying_key()).unwrap();

    // Matches `opifex catalog root-new --boot` + `toml::to_string(&RetiredKey)` block.
    let root_toml = format!(
        "schema = \"atrium-catalog-root/1\"\nname = \"Atrium\"\nversion = 2\nexpires = 2000000000\nthreshold = 1\n\
         \n[[key]]\npem = \"\"\"{pem_r1}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"{pem_r2}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"{pem_cat}\"\"\"\nroles = [\"catalog\"]\n\
         \n[[key]]\npem = \"\"\"{pem_plat_new}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"layer\"]\ndevices = true\n\
         \n[[key]]\npem = \"\"\"{pem_boot}\"\"\"\nroles = [\"boot\"]\n\
         \n[[key]]\npem = \"{pem_plat_old_escaped}\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\nuntil = 2\n"
    );
    let keys = parse_root_toml_boot_keys(&root_toml).unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(verifying_key_id_hex(&keys[0]).unwrap(), verifying_key_id_hex(sk_boot.verifying_key()).unwrap());

    let m = BootManifest::new(
        "16.0-CURRENT-atrium-golden",
        vec![
            BootFile { path: "/boot/kernel/kernel".into(), sha256: [0xA1u8; 32] },
            BootFile { path: "/boot/kernel/tessera_fs.ko".into(), sha256: [0xB2u8; 32] },
        ],
        vec!["autoboot_delay".into(), "console".into()],
    )
    .unwrap();
    let signed = m.sign(&sk_boot).unwrap();
    let parsed = SignedBootManifest::parse_and_verify_root_toml(&signed.raw, &signed.sig_line(), &root_toml).unwrap();
    assert_eq!(parsed.manifest, m);
    assert_eq!(
        signed.raw,
        "atrium-boot-manifest/1\n\
         release 16.0-CURRENT-atrium-golden\n\
         file /boot/kernel/kernel a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1\n\
         file /boot/kernel/tessera_fs.ko b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2\n\
         allow-tunable autoboot_delay\n\
         allow-tunable console\n"
    );
    assert_eq!(
        hex_encode(&m.pcr9_digest()),
        "6e5acc704ca95a0532aa7ad17cf4213ed7799729c0352f47c12d9ba1d101c2ce"
    );
    assert_eq!(
        hex_encode(&m.expected_pcr9()),
        "107895f992cd9fc757f6c729f3da7ea8f2cbe99593060f4dfd9388d1ee1ccb6e"
    );
    assert_eq!(
        signed.sig_line(),
        "1153e76a39728a27817efaaa441342d55ccc86296fe1a437b6437c1f0d1a4bdb MEQCIANcsK9mLSPMV0yOpm9SqLOOqYE9PMbLNwXQ9QqkUzdkAiBj71FLpjS5QIQKkOlhgwwCzgFX66txBEPxWRnnU1Au+g==\n"
    );
}

/// Answers TPM_RC_RETRY `busy` times, then 4 random bytes.
struct BusyTransport {
    busy: usize,
    sent: Vec<Vec<u8>>,
}

impl TpmTransport for BusyTransport {
    fn transmit(&mut self, command: &[u8]) -> Result<Vec<u8>> {
        self.sent.push(command.to_vec());
        let (rc, body): (u32, &[u8]) = match self.sent.len() <= self.busy {
            true => (0x922, &[]),
            false => (0, &[0, 4, 1, 2, 3, 4]),
        };
        let mut f = TPM_ST_NO_SESSIONS.to_be_bytes().to_vec();
        f.extend_from_slice(&((HEADER_SIZE + body.len()) as u32).to_be_bytes());
        f.extend_from_slice(&rc.to_be_bytes());
        f.extend_from_slice(body);
        Ok(f)
    }

    fn kind(&self) -> TransportKind {
        TransportKind::SwtpmUnix
    }
}

#[test]
fn a_command_the_tpm_did_not_start_is_sent_again_and_not_for_ever() {
    let mut c = TpmClient::new(BusyTransport { busy: 2, sent: vec![] });
    assert_eq!(c.get_random(4).unwrap().as_slice(), &[1, 2, 3, 4]);
    let sent = &c.transport().sent;
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|s| *s == sent[0]));

    let mut c = TpmClient::new(BusyTransport { busy: usize::MAX, sent: vec![] });
    assert!(matches!(c.get_random(4), Err(TpmError::TpmRc(0x922))));
    assert_eq!(c.transport().sent.len(), 10);
}
