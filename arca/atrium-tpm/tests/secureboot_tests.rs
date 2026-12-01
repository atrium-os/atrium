//! Host unit tests for P6A UEFI Secure Boot variable tooling, Microsoft CA
//! preservation, and PE/COFF Authenticode digest & P-256 verification.

use std::process::Command;

use atrium_tpm::boot::hex_encode;
use atrium_tpm::crypto::sha256;
use atrium_tpm::secureboot::{
    build_db_esl, build_setup_mode_bundles, build_signed_auth_var_in_setup_mode, encode_esl_lists,
    generate_p256_cert_der, inspect_and_verify_auth_var, parse_and_validate_x509_der,
    parse_esl_lists, pe_authenticode_sha256, sign_pe_image_p256, validate_db_esl,
    verify_pe_image_against_db, verify_pe_image_p256, EfiSignatureList, EfiTime,
    MicrosoftCaPolicy, SecureBootVarKind, SetupMode, ATRIUM_SIGNATURE_OWNER_GUID,
    EFI_CERT_X509_GUID, MAX_X509_DER_BYTES, MICROSOFT_UEFI_CA_2011_SHA256,
    MICROSOFT_UEFI_CA_2023_SHA256, MICROSOFT_WINDOWS_PCA_2011_SHA256, WINDOWS_UEFI_CA_2023_SHA256,
};
use p256::ecdsa::SigningKey;
use tempfile::TempDir;

/// Construct a minimal well-formed PE32+ EFI image for host/gate testing.
fn make_synthetic_pe32_plus(extra_tail: &[u8]) -> Vec<u8> {
    let pe_off = 0x80usize;
    let coff_off = pe_off + 4;
    let opt_off = coff_off + 20;
    let size_of_opt = 112 + 16 * 8; // PE32+ with 16 DataDirectories = 240
    let sec_table_off = opt_off + size_of_opt;
    let size_of_headers = 0x200usize;
    let text_off = 0x200usize;
    let text_data = vec![0x90u8; 0x100];
    let rdata_off = text_off + text_data.len();
    let rdata_data = b"Atrium Loader Fixture\0".to_vec();
    let mut img = vec![0u8; rdata_off + rdata_data.len()];

    // DOS header
    img[0..2].copy_from_slice(b"MZ");
    img[0x3C..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());

    // PE + COFF
    img[pe_off..coff_off].copy_from_slice(b"PE\0\0");
    img[coff_off..coff_off + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
    img[coff_off + 2..coff_off + 4].copy_from_slice(&2u16.to_le_bytes()); // 2 sections
    img[coff_off + 16..coff_off + 18].copy_from_slice(&(size_of_opt as u16).to_le_bytes());

    // OptionalHeader (PE32+)
    img[opt_off..opt_off + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
    img[opt_off + 60..opt_off + 64].copy_from_slice(&(size_of_headers as u32).to_le_bytes());
    img[opt_off + 64..opt_off + 68].copy_from_slice(&0x1234_5678u32.to_le_bytes()); // CheckSum
    img[opt_off + 108..opt_off + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

    // Section 0: .text
    let s0 = sec_table_off;
    img[s0..s0 + 6].copy_from_slice(b".text\0");
    img[s0 + 16..s0 + 20].copy_from_slice(&(text_data.len() as u32).to_le_bytes());
    img[s0 + 20..s0 + 24].copy_from_slice(&(text_off as u32).to_le_bytes());
    img[text_off..text_off + text_data.len()].copy_from_slice(&text_data);

    // Section 1: .rdata
    let s1 = sec_table_off + 40;
    img[s1..s1 + 7].copy_from_slice(b".rdata\0");
    img[s1 + 16..s1 + 20].copy_from_slice(&(rdata_data.len() as u32).to_le_bytes());
    img[s1 + 20..s1 + 24].copy_from_slice(&(rdata_off as u32).to_le_bytes());
    img[rdata_off..rdata_off + rdata_data.len()].copy_from_slice(&rdata_data);

    img.extend_from_slice(extra_tail);
    img
}

fn synthetic_ms_certs_and_policy() -> (Vec<Vec<u8>>, MicrosoftCaPolicy) {
    let sk_u11 = SigningKey::from_slice(&[0x61u8; 32]).unwrap();
    let sk_u23 = SigningKey::from_slice(&[0x62u8; 32]).unwrap();
    let sk_w11 = SigningKey::from_slice(&[0x63u8; 32]).unwrap();
    let sk_w23 = SigningKey::from_slice(&[0x64u8; 32]).unwrap();

    let c_u11 = generate_p256_cert_der(&sk_u11, "Test MS UEFI CA 2011", &[1], true, "200101000000Z", "350101000000Z").unwrap();
    let c_u23 = generate_p256_cert_der(&sk_u23, "Test MS UEFI CA 2023", &[2], true, "230101000000Z", "380101000000Z").unwrap();
    let c_w11 = generate_p256_cert_der(&sk_w11, "Test MS Windows PCA 2011", &[3], true, "200101000000Z", "350101000000Z").unwrap();
    let c_w23 = generate_p256_cert_der(&sk_w23, "Test Windows UEFI CA 2023", &[4], true, "230101000000Z", "380101000000Z").unwrap();

    let policy = MicrosoftCaPolicy::CustomFingerprints {
        uefi_ca_2011: sha256(&c_u11),
        uefi_ca_2023: sha256(&c_u23),
        windows_cas: vec![sha256(&c_w11), sha256(&c_w23)],
    };
    (vec![c_u11, c_u23, c_w11, c_w23], policy)
}

#[test]
fn x509_der_strict_validation_and_hostile_rejections() {
    let sk = SigningKey::from_slice(&[0x71u8; 32]).unwrap();
    let cert = generate_p256_cert_der(&sk, "Atrium Boot Key", &[0x01, 0x02], false, "260101000000Z", "360101000000Z").unwrap();
    let parsed = parse_and_validate_x509_der(&cert).unwrap();
    assert_eq!(parsed.common_name.as_deref(), Some("Atrium Boot Key"));
    parsed.verify_self_signed_p256().unwrap();

    // Trailing byte rejected.
    let mut trailing = cert.clone();
    trailing.push(0x00);
    assert!(parse_and_validate_x509_der(&trailing).is_err());

    // Truncated rejected.
    assert!(parse_and_validate_x509_der(&cert[..cert.len() - 1]).is_err());

    // Oversized rejected.
    let big = vec![0x30u8; MAX_X509_DER_BYTES + 1];
    assert!(parse_and_validate_x509_der(&big).is_err());

    // Indefinite length rejected.
    let mut indef = vec![0x30u8, 0x80];
    indef.resize(80, 0);
    assert!(parse_and_validate_x509_der(&indef).is_err());

    // Non-minimal long-form length for <128 rejected.
    let mut non_minimal = vec![0x30, 0x81, 0x40];
    non_minimal.extend_from_slice(&[0x05u8; 0x40]);
    assert!(parse_and_validate_x509_der(&non_minimal).is_err());

    // Signature flip rejected.
    let mut bad_sig = cert.clone();
    let last = bad_sig.len() - 1;
    bad_sig[last] ^= 0xFF;
    if let Ok(p) = parse_and_validate_x509_der(&bad_sig) {
        assert!(p.verify_self_signed_p256().is_err());
    }
}

#[test]
fn microsoft_ca_preservation_enforced_fail_closed() {
    let sk_boot = SigningKey::from_slice(&[0x44u8; 32]).unwrap();
    let boot_cert = generate_p256_cert_der(&sk_boot, "Atrium Boot Signing", &[0x10], false, "260101000000Z", "360101000000Z").unwrap();

    // Verify pinned SHA-256 fingerprint constants match expected lengths & distinctness.
    assert_eq!(
        hex_encode(&MICROSOFT_UEFI_CA_2011_SHA256),
        "48e99b991f57fc52f76149599bff0a58c47154229b9f8d603ac40d3500248507"
    );
    assert_eq!(
        hex_encode(&MICROSOFT_UEFI_CA_2023_SHA256),
        "f6124e34125bee3fe6d79a574eaa7b91c0e7bd9d929c1a321178efd611dad901"
    );
    assert_eq!(
        hex_encode(&MICROSOFT_WINDOWS_PCA_2011_SHA256),
        "e8e95f0733a55e8bad7be0a1413ee23c51fcea64b3c8fa6a786935fddcc71961"
    );
    assert_eq!(
        hex_encode(&WINDOWS_UEFI_CA_2023_SHA256),
        "076f1fea90ac29155ebf77c17682f75f1fdd1be196da302dc8461e350a9ae330"
    );

    // Production default policy MUST reject Atrium-only db (missing Microsoft CAs).
    assert!(build_db_esl(&boot_cert, &[], &MicrosoftCaPolicy::Pinned2011And2023).is_err());
    let atrium_only_esl = encode_esl_lists(&[
        EfiSignatureList::new_x509(ATRIUM_SIGNATURE_OWNER_GUID, &boot_cert).unwrap(),
    ])
    .unwrap();
    assert!(validate_db_esl(&atrium_only_esl, None, &MicrosoftCaPolicy::Pinned2011And2023).is_err());

    // Synthetic policy with full Microsoft CA set: passes when all present, fails closed if any missing.
    let (ms_certs, policy) = synthetic_ms_certs_and_policy();
    let ms_refs: Vec<&[u8]> = ms_certs.iter().map(Vec::as_slice).collect();
    let db_esl = build_db_esl(&boot_cert, &ms_refs, &policy).unwrap();
    let boot_sha = sha256(&boot_cert);
    let insp = validate_db_esl(&db_esl, Some(&boot_sha), &policy).unwrap();
    assert!(insp.has_ms_uefi_2011);
    assert!(insp.has_ms_uefi_2023);
    assert!(insp.has_ms_windows_ca);
    assert_eq!(insp.atrium_boot_cert_present, Some(true));

    // Drop UEFI CA 2011 -> refused.
    assert!(build_db_esl(&boot_cert, &ms_refs[1..], &policy).is_err());
    // Drop UEFI CA 2023 -> refused.
    assert!(build_db_esl(&boot_cert, &[ms_refs[0], ms_refs[2], ms_refs[3]], &policy).is_err());
    // Drop both Windows CAs -> refused.
    assert!(build_db_esl(&boot_cert, &ms_refs[..2], &policy).is_err());

    // Hostile ESL bounds checks.
    assert!(parse_esl_lists(&[]).is_err());
    let mut bad_esl = vec![0u8; 28];
    bad_esl[0..16].copy_from_slice(&EFI_CERT_X509_GUID.0);
    bad_esl[16..20].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    assert!(parse_esl_lists(&bad_esl).is_err());
}

#[test]
fn setup_mode_auth_var_bundles_build_verify_and_refuse_tampering() {
    let sk_pk = SigningKey::from_slice(&[0x31u8; 32]).unwrap();
    let sk_kek = SigningKey::from_slice(&[0x32u8; 32]).unwrap();
    let sk_boot = SigningKey::from_slice(&[0x33u8; 32]).unwrap();
    let sk_rogue = SigningKey::from_slice(&[0x99u8; 32]).unwrap();

    let pk_cert = generate_p256_cert_der(&sk_pk, "Atrium Machine PK", &[1], true, "260101000000Z", "360101000000Z").unwrap();
    let kek_cert = generate_p256_cert_der(&sk_kek, "Atrium Machine KEK", &[2], true, "260101000000Z", "360101000000Z").unwrap();
    let boot_cert = generate_p256_cert_der(&sk_boot, "Atrium Boot", &[3], false, "260101000000Z", "360101000000Z").unwrap();
    let rogue_cert = generate_p256_cert_der(&sk_rogue, "Rogue", &[4], true, "260101000000Z", "360101000000Z").unwrap();

    let (ms_certs, ms_policy) = synthetic_ms_certs_and_policy();
    let ms_refs: Vec<&[u8]> = ms_certs.iter().map(Vec::as_slice).collect();
    let ts = EfiTime::new(2026, 12, 1, 9, 30, 0).unwrap();

    // User mode (SetupMode == 0) and Unknown MUST refuse Setup Mode bundle generation.
    for bad_mode in [SetupMode::User, SetupMode::Unknown] {
        assert!(build_setup_mode_bundles(
            bad_mode,
            ts,
            &sk_pk,
            &pk_cert,
            &sk_kek,
            &kek_cert,
            &boot_cert,
            &ms_refs,
            &ms_policy,
        )
        .is_err());
    }

    // SetupMode::Setup (1) succeeds and produces verifiable PK, KEK, db bundles.
    let bundle = build_setup_mode_bundles(
        SetupMode::Setup,
        ts,
        &sk_pk,
        &pk_cert,
        &sk_kek,
        &kek_cert,
        &boot_cert,
        &ms_refs,
        &ms_policy,
    )
    .unwrap();

    let pk_insp = inspect_and_verify_auth_var(SecureBootVarKind::Pk, &bundle.pk_auth_var, &[], &ms_policy).unwrap();
    assert_eq!(pk_insp.signer_cert_sha256, sha256(&pk_cert));

    let kek_insp = inspect_and_verify_auth_var(SecureBootVarKind::Kek, &bundle.kek_auth_var, &[&pk_cert], &ms_policy).unwrap();
    assert_eq!(kek_insp.signer_cert_sha256, sha256(&pk_cert));

    let db_insp = inspect_and_verify_auth_var(SecureBootVarKind::Db, &bundle.db_auth_var, &[&kek_cert], &ms_policy).unwrap();
    assert_eq!(db_insp.signer_cert_sha256, sha256(&kek_cert));
    assert!(db_insp.db_inspection.as_ref().unwrap().has_ms_uefi_2011);

    // Wrong variable kind (replaying db bundle as KEK) MUST fail.
    assert!(inspect_and_verify_auth_var(SecureBootVarKind::Kek, &bundle.db_auth_var, &[&kek_cert], &ms_policy).is_err());

    // Wrong signer cert MUST fail.
    assert!(inspect_and_verify_auth_var(SecureBootVarKind::Kek, &bundle.kek_auth_var, &[&rogue_cert], &ms_policy).is_err());

    // Production default MicrosoftCaPolicy MUST refuse synthetic db bundle.
    assert!(inspect_and_verify_auth_var(
        SecureBootVarKind::Db,
        &bundle.db_auth_var,
        &[&kek_cert],
        &MicrosoftCaPolicy::Pinned2011And2023
    )
    .is_err());

    // Tampering a byte in timestamp or payload MUST fail.
    let mut bad_ts = bundle.db_auth_var.clone();
    bad_ts[6] ^= 0x01;
    assert!(inspect_and_verify_auth_var(SecureBootVarKind::Db, &bad_ts, &[&kek_cert], &ms_policy).is_err());

    // Atrium-only db refused at build_signed_auth_var_in_setup_mode under production policy.
    let atrium_only_esl = encode_esl_lists(&[
        EfiSignatureList::new_x509(ATRIUM_SIGNATURE_OWNER_GUID, &boot_cert).unwrap(),
    ])
    .unwrap();
    assert!(build_signed_auth_var_in_setup_mode(
        SecureBootVarKind::Db,
        SetupMode::Setup,
        ts,
        &atrium_only_esl,
        &sk_kek,
        &kek_cert,
        &MicrosoftCaPolicy::Pinned2011And2023,
    )
    .is_err());
}

#[test]
fn pe_authenticode_digest_and_p256_verify_without_sbsigntools() {
    let sk_boot = SigningKey::from_slice(&[0x51u8; 32]).unwrap();
    let sk_other = SigningKey::from_slice(&[0x52u8; 32]).unwrap();
    let boot_cert = generate_p256_cert_der(&sk_boot, "Atrium Boot", &[1], false, "260101000000Z", "360101000000Z").unwrap();
    let other_cert = generate_p256_cert_der(&sk_other, "Other Boot", &[2], false, "260101000000Z", "360101000000Z").unwrap();

    // Test both 8-byte-aligned and non-8-byte-aligned PE images.
    for extra in [&b""[..], &b"123"[..]] {
        let mut pe = make_synthetic_pe32_plus(extra);
        let d1 = pe_authenticode_sha256(&pe).unwrap();
        // Modifying CheckSum must not change Authenticode digest.
        pe[0x80 + 4 + 20 + 64] ^= 0xAA;
        let d2 = pe_authenticode_sha256(&pe).unwrap();
        assert_eq!(d1, d2);

        let signed = sign_pe_image_p256(&pe, &sk_boot, &boot_cert).unwrap();
        let ver = verify_pe_image_p256(&signed, &[&boot_cert]).unwrap();
        assert_eq!(ver.signer_cert_sha256, sha256(&boot_cert));

        // Wrong trusted cert MUST fail.
        assert!(verify_pe_image_p256(&signed, &[&other_cert]).is_err());

        // Tampering a byte in .text section MUST fail.
        let mut tampered = signed.clone();
        tampered[0x210] ^= 0x01;
        assert!(verify_pe_image_p256(&tampered, &[&boot_cert]).is_err());

        // Verify against validated db ESL (with synthetic MS CAs).
        let (ms_certs, ms_policy) = synthetic_ms_certs_and_policy();
        let ms_refs: Vec<&[u8]> = ms_certs.iter().map(Vec::as_slice).collect();
        let db_esl = build_db_esl(&boot_cert, &ms_refs, &ms_policy).unwrap();
        verify_pe_image_against_db(&signed, &db_esl, &ms_policy).unwrap();
        // Production policy rejects synthetic MS CAs even if signature is valid.
        assert!(verify_pe_image_against_db(&signed, &db_esl, &MicrosoftCaPolicy::Pinned2011And2023).is_err());
    }

    // Hostile PE bounds checks.
    assert!(pe_authenticode_sha256(b"short").is_err());
    let mut bad_lfanew = make_synthetic_pe32_plus(b"");
    bad_lfanew[0x3C..0x40].copy_from_slice(&0x10u32.to_le_bytes());
    assert!(pe_authenticode_sha256(&bad_lfanew).is_err());

    let mut bad_sec_ovf = make_synthetic_pe32_plus(b"");
    let sec0_raw_size_off = 0x80 + 4 + 20 + (112 + 16 * 8) + 16;
    bad_sec_ovf[sec0_raw_size_off..sec0_raw_size_off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    assert!(pe_authenticode_sha256(&bad_sec_ovf).is_err());
}

#[test]
fn atrium_tpm_cli_secureboot_subcommands() {
    let dir = TempDir::new().unwrap();
    let sk_boot = SigningKey::from_slice(&[0x44u8; 32]).unwrap();
    let boot_cert = generate_p256_cert_der(&sk_boot, "Atrium Boot", &[1], false, "260101000000Z", "360101000000Z").unwrap();
    let pe = make_synthetic_pe32_plus(b"");
    let signed_pe = sign_pe_image_p256(&pe, &sk_boot, &boot_cert).unwrap();

    let pe_path = dir.path().join("loader.efi");
    let cert_path = dir.path().join("boot.cer");
    let bad_esl_path = dir.path().join("atrium-only-db.esl");
    std::fs::write(&pe_path, &signed_pe).unwrap();
    std::fs::write(&cert_path, &boot_cert).unwrap();
    let atrium_only_esl = encode_esl_lists(&[
        EfiSignatureList::new_x509(ATRIUM_SIGNATURE_OWNER_GUID, &boot_cert).unwrap(),
    ])
    .unwrap();
    std::fs::write(&bad_esl_path, &atrium_only_esl).unwrap();

    let bin = env!("CARGO_BIN_EXE_atrium-tpm");
    let dig = Command::new(bin).arg("sb-pe-digest").arg(&pe_path).output().unwrap();
    assert!(dig.status.success());
    assert_eq!(String::from_utf8(dig.stdout).unwrap().trim().len(), 64);

    let ver = Command::new(bin)
        .args(["sb-pe-verify", pe_path.to_str().unwrap(), cert_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(ver.status.success(), "{}", String::from_utf8_lossy(&ver.stderr));
    assert!(String::from_utf8(ver.stdout).unwrap().contains("verified authenticode_sha256="));

    // sb-inspect-esl MUST fail closed on Atrium-only db lacking Microsoft CAs.
    let bad = Command::new(bin).args(["sb-inspect-esl", bad_esl_path.to_str().unwrap()]).output().unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("Microsoft"));
}
