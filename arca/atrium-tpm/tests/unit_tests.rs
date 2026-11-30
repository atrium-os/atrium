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
