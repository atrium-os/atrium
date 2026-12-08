//! Interoperability and hostile-DER tests between FreeBSD `uefisign(8)`
//! (including PKCS#11 `-P/-K` signing) and `atrium_tpm::secureboot`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use atrium_tpm::crypto::sha256;
use atrium_tpm::secureboot::{
    build_db_esl, generate_p256_cert_der, pe_authenticode_sha256, sign_pe_image_p256,
    verify_pe_image_against_db, verify_pe_image_p256, MicrosoftCaPolicy, WIN_CERT_REVISION_2_0,
    WIN_CERT_TYPE_PKCS_SIGNED_DATA,
};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::EncodePrivateKey;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// Construct a minimal well-formed PE32+ EFI image (ARM64 or AMD64) for testing.
fn make_minimal_pe32_plus(machine: u16, extra_tail: &[u8]) -> Vec<u8> {
    let pe_off = 0x40usize;
    let coff_off = pe_off + 4;
    let opt_off = coff_off + 20;
    let size_of_opt = 240usize; // 112 + 16 * 8
    let sec_table_off = opt_off + size_of_opt; // 0x148
    let size_of_headers = 0x200usize; // 512
    let text_off = 0x200usize;
    let text_len = 0x200usize;
    let mut img = vec![0u8; text_off + text_len + extra_tail.len()];

    // DOS header
    img[0..2].copy_from_slice(b"MZ");
    img[0x3C..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());

    // PE signature + COFF header
    img[pe_off..coff_off].copy_from_slice(b"PE\0\0");
    img[coff_off..coff_off + 2].copy_from_slice(&machine.to_le_bytes());
    img[coff_off + 2..coff_off + 4].copy_from_slice(&1u16.to_le_bytes()); // 1 section
    img[coff_off + 16..coff_off + 18].copy_from_slice(&(size_of_opt as u16).to_le_bytes());

    // OptionalHeader (PE32+)
    img[opt_off..opt_off + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
    img[opt_off + 60..opt_off + 64].copy_from_slice(&(size_of_headers as u32).to_le_bytes());
    img[opt_off + 68..opt_off + 70].copy_from_slice(&10u16.to_le_bytes()); // EFI_APPLICATION
    img[opt_off + 108..opt_off + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

    // Section 0: .text
    img[sec_table_off..sec_table_off + 5].copy_from_slice(b".text");
    img[sec_table_off + 16..sec_table_off + 20].copy_from_slice(&(text_len as u32).to_le_bytes());
    img[sec_table_off + 20..sec_table_off + 24].copy_from_slice(&(text_off as u32).to_le_bytes());
    img[text_off..text_off + text_len].fill(0xCC);
    img[text_off + text_len..].copy_from_slice(extra_tail);

    img
}

fn synthetic_ms_certs_and_policy() -> (Vec<Vec<u8>>, MicrosoftCaPolicy) {
    let sk_u11 = SigningKey::from_slice(&[0x61u8; 32]).unwrap();
    let sk_u23 = SigningKey::from_slice(&[0x62u8; 32]).unwrap();
    let sk_w11 = SigningKey::from_slice(&[0x63u8; 32]).unwrap();
    let sk_w23 = SigningKey::from_slice(&[0x64u8; 32]).unwrap();

    let c_u11 = generate_p256_cert_der(
        &sk_u11,
        "Test MS UEFI CA 2011",
        &[1],
        true,
        "200101000000Z",
        "350101000000Z",
    )
    .unwrap();
    let c_u23 = generate_p256_cert_der(
        &sk_u23,
        "Test MS UEFI CA 2023",
        &[2],
        true,
        "230101000000Z",
        "380101000000Z",
    )
    .unwrap();
    let c_w11 = generate_p256_cert_der(
        &sk_w11,
        "Test MS Windows PCA 2011",
        &[3],
        true,
        "200101000000Z",
        "350101000000Z",
    )
    .unwrap();
    let c_w23 = generate_p256_cert_der(
        &sk_w23,
        "Test Windows UEFI CA 2023",
        &[4],
        true,
        "230101000000Z",
        "380101000000Z",
    )
    .unwrap();

    let policy = MicrosoftCaPolicy::CustomFingerprints {
        uefi_ca_2011: sha256(&c_u11),
        uefi_ca_2023: sha256(&c_u23),
        windows_cas: vec![sha256(&c_w11), sha256(&c_w23)],
    };
    (vec![c_u11, c_u23, c_w11, c_w23], policy)
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity((der.len() + 2) / 3 * 4);
    for chunk in der.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        b64.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        b64.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        b64.push(if chunk.len() > 2 {
            TABLE[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    let mut pem = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

// ── Minimal DER helpers for building/mutating test CMS fixtures ──────────────

fn der_tlv(tag: u8, val: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 5 + val.len());
    out.push(tag);
    if val.len() < 128 {
        out.push(val.len() as u8);
    } else {
        let be = (val.len() as u32).to_be_bytes();
        let start = be.iter().position(|&b| b != 0).unwrap_or(3);
        let octs = &be[start..];
        out.push(0x80 | (octs.len() as u8));
        out.extend_from_slice(octs);
    }
    out.extend_from_slice(val);
    out
}

fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for p in parts {
        body.extend_from_slice(p);
    }
    der_tlv(0x30, &body)
}

fn der_set(mut parts: Vec<Vec<u8>>) -> Vec<u8> {
    parts.sort();
    let mut body = Vec::new();
    for p in parts {
        body.extend_from_slice(&p);
    }
    der_tlv(0x31, &body)
}

/// Extract issuer and serial TLV from a DER X.509 certificate.
fn extract_cert_issuer_serial_tlv(cert_der: &[u8]) -> (Vec<u8>, Vec<u8>) {
    fn next_tlv(buf: &[u8], pos: &mut usize) -> (u8, usize, usize, usize) {
        let start = *pos;
        let tag = buf[*pos];
        *pos += 1;
        let lf = buf[*pos];
        *pos += 1;
        let len = if (lf & 0x80) == 0 {
            usize::from(lf)
        } else {
            let n = usize::from(lf & 0x7F);
            let mut acc = 0usize;
            for &b in &buf[*pos..*pos + n] {
                acc = (acc << 8) | usize::from(b);
            }
            *pos += n;
            acc
        };
        let val_start = *pos;
        *pos += len;
        (tag, start, val_start, *pos)
    }

    let mut p = 0;
    let (_, _, c_vs, _) = next_tlv(cert_der, &mut p);
    p = c_vs;
    let (_, _, t_vs, _) = next_tlv(cert_der, &mut p);
    p = t_vs;
    if cert_der[p] == 0xA0 {
        let _ = next_tlv(cert_der, &mut p);
    }
    let (_, ser_s, _, ser_e) = next_tlv(cert_der, &mut p);
    let _sig_alg = next_tlv(cert_der, &mut p);
    let (_, iss_s, _, iss_e) = next_tlv(cert_der, &mut p);
    (cert_der[iss_s..iss_e].to_vec(), cert_der[ser_s..ser_e].to_vec())
}

/// Build an unsigned PE wrapped with a custom PKCS#7 SignedData blob in WIN_CERTIFICATE.
fn wrap_pe_with_pkcs7(pe: &[u8], pkcs7: &[u8]) -> Vec<u8> {
    let pe_off = u32::from_le_bytes(pe[0x3C..0x40].try_into().unwrap()) as usize;
    let opt_off = pe_off + 24;
    let cd_off = opt_off + 112 + 4 * 8;
    let checksum_off = opt_off + 64;

    let cert_off = pe.len();
    let dw_len = 8 + pkcs7.len();
    let pad_after = (8 - (dw_len % 8)) % 8;
    let cert_table_total = dw_len + pad_after;

    let mut out = Vec::with_capacity(cert_off + cert_table_total);
    out.extend_from_slice(pe);
    out.extend_from_slice(&(dw_len as u32).to_le_bytes());
    out.extend_from_slice(&WIN_CERT_REVISION_2_0.to_le_bytes());
    out.extend_from_slice(&WIN_CERT_TYPE_PKCS_SIGNED_DATA.to_le_bytes());
    out.extend_from_slice(pkcs7);
    out.resize(cert_off + cert_table_total, 0);

    out[cd_off..cd_off + 4].copy_from_slice(&(cert_off as u32).to_le_bytes());
    out[cd_off + 4..cd_off + 8].copy_from_slice(&(cert_table_total as u32).to_le_bytes());
    out[checksum_off..checksum_off + 4].copy_from_slice(&0u32.to_le_bytes());
    out
}

/// Construct a CMS SignedData blob matching `uefisign(8)`'s `V_ASN1_SEQUENCE`
/// `encapContentInfo` format, with caller-controlled `[0]` inner bytes and
/// `messageDigest` bytes for positive and hostile-DER negative testing.
fn build_uefisign_style_pkcs7(
    sk: &SigningKey,
    cert_der: &[u8],
    econtent_inner_tlv: &[u8],
    message_digest: &[u8],
    encap_oid: &[u8],
) -> Vec<u8> {
    const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
    const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
    const OID_PKCS7_SIGNED_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];
    const OID_ATTR_CONTENT_TYPE: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x03];
    const OID_ATTR_MESSAGE_DIGEST: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x04];

    let (issuer_tlv, serial_tlv) = extract_cert_issuer_serial_tlv(cert_der);
    let attr_ct = der_seq(&[
        der_tlv(0x06, OID_ATTR_CONTENT_TYPE),
        der_set(vec![der_tlv(0x06, encap_oid)]),
    ]);
    let attr_md = der_seq(&[
        der_tlv(0x06, OID_ATTR_MESSAGE_DIGEST),
        der_set(vec![der_tlv(0x04, message_digest)]),
    ]);
    let mut attrs = vec![attr_ct, attr_md];
    attrs.sort();
    let mut attrs_concat = Vec::new();
    for a in &attrs {
        attrs_concat.extend_from_slice(a);
    }
    let signed_attrs_set = der_tlv(0x31, &attrs_concat);
    let signed_attrs_implicit = der_tlv(0xA0, &attrs_concat);

    let sig: Signature = sk.sign(&signed_attrs_set);
    let sig_der = sig.to_der().as_bytes().to_vec();

    let sha256_alg = der_seq(&[der_tlv(0x06, OID_SHA256), der_tlv(0x05, &[])]);
    let ecdsa_alg = der_seq(&[der_tlv(0x06, OID_ECDSA_WITH_SHA256)]);

    let encap_info = der_seq(&[der_tlv(0x06, encap_oid), der_tlv(0xA0, econtent_inner_tlv)]);

    let signer_info = der_seq(&[
        der_tlv(0x02, &[1]),
        der_seq(&[issuer_tlv, serial_tlv]),
        sha256_alg.clone(),
        signed_attrs_implicit,
        ecdsa_alg,
        der_tlv(0x04, &sig_der),
    ]);

    let signed_data = der_seq(&[
        der_tlv(0x02, &[1]),
        der_set(vec![sha256_alg]),
        encap_info,
        der_tlv(0xA0, cert_der),
        der_set(vec![signer_info]),
    ]);

    der_seq(&[
        der_tlv(0x06, OID_PKCS7_SIGNED_DATA),
        der_tlv(0xA0, &signed_data),
    ])
}

fn build_spc_indirect_sequence(pe_digest: &[u8; 32]) -> Vec<u8> {
    const OID_SPC_PE_IMAGE_DATA: &[u8] = &[0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x0F];
    const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
    let spc_pe = der_seq(&[der_tlv(0x03, &[0x00])]);
    let data = der_seq(&[der_tlv(0x06, OID_SPC_PE_IMAGE_DATA), spc_pe]);
    let alg = der_seq(&[der_tlv(0x06, OID_SHA256), der_tlv(0x05, &[])]);
    let di = der_seq(&[alg, der_tlv(0x04, pe_digest)]);
    der_seq(&[data, di])
}

fn find_libcrypto_flags() -> (Vec<String>, Vec<String>) {
    if let Ok(out) = Command::new("pkg-config")
        .args(["--cflags", "libcrypto"])
        .output()
    {
        if out.status.success() {
            let cflags: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .map(str::to_string)
                .collect();
            if let Ok(lout) = Command::new("pkg-config")
                .args(["--libs", "libcrypto"])
                .output()
            {
                if lout.status.success() {
                    let libs: Vec<String> = String::from_utf8_lossy(&lout.stdout)
                        .split_whitespace()
                        .map(str::to_string)
                        .collect();
                    return (cflags, libs);
                }
            }
        }
    }

    for prefix in [
        "/opt/homebrew/opt/openssl@3",
        "/opt/homebrew/opt/openssl",
        "/usr/local/opt/openssl@3",
        "/usr/local/opt/openssl",
    ] {
        let p = Path::new(prefix);
        if p.join("include/openssl/pkcs7.h").exists() {
            return (
                vec![format!("-I{}", p.join("include").display())],
                vec![format!("-L{}", p.join("lib").display()), "-lcrypto".into()],
            );
        }
    }

    (Vec::new(), vec!["-lcrypto".into()])
}

fn compile_host_uefisign(out_dir: &Path) -> (PathBuf, PathBuf) {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let efisign_dir = manifest_dir.join("../../freebsd-src/usr/src/usr.sbin/efisign");
    let legacy_dir = manifest_dir.join("../../freebsd-src/usr/src/usr.sbin/uefisign");
    let (tool_dir, main_c) = if efisign_dir.join("efisign.c").exists() {
        (efisign_dir, "efisign.c")
    } else {
        (legacy_dir, "uefisign.c")
    };
    assert!(
        tool_dir.join(main_c).exists(),
        "missing FreeBSD efisign/uefisign sources at {}",
        tool_dir.display()
    );

    let (cflags, libs) = find_libcrypto_flags();
    let uefisign_bin = out_dir.join("efisign");
    let mock_ext = if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let mock_lib = out_dir.join(format!("mock_pkcs11.{mock_ext}"));

    let mut cmd = Command::new("cc");
    cmd.arg("-O2")
        .arg("-Wall")
        .arg(format!("-I{}", tool_dir.display()))
        .args(&cflags)
        .arg("-o")
        .arg(&uefisign_bin)
        .arg(tool_dir.join(main_c))
        .arg(tool_dir.join("child.c"))
        .arg(tool_dir.join("pe.c"))
        .arg(tool_dir.join("pkcs11.c"))
        .args(&libs);
    let out = cmd.output().expect("invoke host cc for efisign");
    assert!(
        out.status.success(),
        "compile efisign failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut mcmd = Command::new("cc");
    mcmd.arg("-O2")
        .arg("-Wall")
        .arg("-DMOCK_PKCS11_MODULE")
        .arg("-shared")
        .arg("-fPIC")
        .arg(format!("-I{}", tool_dir.display()))
        .args(&cflags)
        .arg("-o")
        .arg(&mock_lib)
        .arg(tool_dir.join("tests/pkcs11_test.c"))
        .args(&libs);
    let mout = mcmd.output().expect("invoke host cc for mock_pkcs11");
    assert!(
        mout.status.success(),
        "compile mock_pkcs11 failed: {}",
        String::from_utf8_lossy(&mout.stderr)
    );

    (uefisign_bin, mock_lib)
}

#[test]
fn real_host_uefisign_pkcs11_and_keyfile_verify_with_atrium_tpm() {
    let dir = TempDir::new().unwrap();
    let (uefisign_bin, mock_lib) = compile_host_uefisign(dir.path());

    let sk_boot = SigningKey::from_slice(&[0x41u8; 32]).unwrap();
    let boot_cert_der = generate_p256_cert_der(
        &sk_boot,
        "Atrium Uefisign Interop",
        &[0x11, 0x22],
        false,
        "260101000000Z",
        "360101000000Z",
    )
    .unwrap();
    let boot_key_pem = sk_boot
        .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
        .unwrap();
    let boot_cert_pem = encode_pem("CERTIFICATE", &boot_cert_der);

    let key_pem_path = dir.path().join("boot.key");
    let cert_pem_path = dir.path().join("boot.pem");
    let cert_der_path = dir.path().join("boot.der");
    fs::write(&key_pem_path, boot_key_pem.as_bytes()).unwrap();
    fs::write(&cert_pem_path, boot_cert_pem.as_bytes()).unwrap();
    fs::write(&cert_der_path, &boot_cert_der).unwrap();

    let (ms_certs, ms_policy) = synthetic_ms_certs_and_policy();
    let ms_refs: Vec<&[u8]> = ms_certs.iter().map(Vec::as_slice).collect();
    let db_esl = build_db_esl(&boot_cert_der, &ms_refs, &ms_policy).unwrap();
    let other_sk = SigningKey::from_slice(&[0x77u8; 32]).unwrap();
    let other_cert = generate_p256_cert_der(
        &other_sk,
        "Untrusted Key",
        &[0x99],
        false,
        "260101000000Z",
        "360101000000Z",
    )
    .unwrap();

    let atrium_bin = env!("CARGO_BIN_EXE_atrium-tpm");

    // Test both 8-byte-aligned and unaligned PE32+ binaries across ARM64 & AMD64.
    for (idx, (machine, tail)) in [(0xAA64u16, &b""[..]), (0x8664u16, &b"123"[..])]
        .into_iter()
        .enumerate()
    {
        let pe = make_minimal_pe32_plus(machine, tail);
        let expected_pe_digest = pe_authenticode_sha256(&pe).unwrap();

        let unsigned_path = dir.path().join(format!("unsigned_{idx}.efi"));
        let signed_p11_path = dir.path().join(format!("signed_p11_{idx}.efi"));
        let signed_k_path = dir.path().join(format!("signed_k_{idx}.efi"));
        fs::write(&unsigned_path, &pe).unwrap();

        // 1. Sign via real uefisign -P/-K (mock PKCS#11 token).
        let p11_out = Command::new(&uefisign_bin)
            .env("MOCK_P256_KEY", &key_pem_path)
            .env("UEFISIGN_PKCS11_PIN", "123456")
            .args([
                "-c",
                cert_pem_path.to_str().unwrap(),
                "-P",
                mock_lib.to_str().unwrap(),
                "-K",
                "01",
                "-o",
                signed_p11_path.to_str().unwrap(),
                "-v",
                unsigned_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            p11_out.status.success(),
            "uefisign -P/-K failed: {}",
            String::from_utf8_lossy(&p11_out.stderr)
        );

        // 2. Sign via real uefisign -k (PEM keyfile).
        let k_out = Command::new(&uefisign_bin)
            .args([
                "-c",
                cert_pem_path.to_str().unwrap(),
                "-k",
                key_pem_path.to_str().unwrap(),
                "-o",
                signed_k_path.to_str().unwrap(),
                unsigned_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            k_out.status.success(),
            "uefisign -k failed: {}",
            String::from_utf8_lossy(&k_out.stderr)
        );

        // 3. Sign via pure-Rust sign_pe_image_p256 (OCTET STRING format).
        // Note: sign_pe_image_p256 pads unaligned images to 8 bytes before hashing.
        let signed_rust = sign_pe_image_p256(&pe, &sk_boot, &boot_cert_der).unwrap();
        let ver_rust = verify_pe_image_p256(&signed_rust, &[&boot_cert_der]).unwrap();
        assert_eq!(ver_rust.signer_cert_sha256, sha256(&boot_cert_der));
        if tail.is_empty() {
            assert_eq!(ver_rust.authenticode_sha256, expected_pe_digest);
        }
        verify_pe_image_against_db(&signed_rust, &db_esl, &ms_policy).unwrap();

        // 4. Verify BOTH uefisign outputs with atrium-tpm library & CLI!
        for signed_path in [&signed_p11_path, &signed_k_path] {
            let signed_bytes = fs::read(signed_path).unwrap();
            let ver = verify_pe_image_p256(&signed_bytes, &[&boot_cert_der]).unwrap();
            assert_eq!(ver.authenticode_sha256, expected_pe_digest);
            assert_eq!(ver.signer_cert_sha256, sha256(&boot_cert_der));

            verify_pe_image_against_db(&signed_bytes, &db_esl, &ms_policy).unwrap();

            // Untrusted signer cert MUST fail.
            assert!(verify_pe_image_p256(&signed_bytes, &[&other_cert]).is_err());

            // `uefisign -V` MUST also accept the signed PE.
            let uefi_ver = Command::new(&uefisign_bin)
                .args(["-V", signed_path.to_str().unwrap()])
                .output()
                .unwrap();
            assert!(
                uefi_ver.status.success(),
                "uefisign -V failed on {}: {}",
                signed_path.display(),
                String::from_utf8_lossy(&uefi_ver.stderr)
            );

            // 1-byte tamper in PE .text section MUST fail.
            let mut tampered = signed_bytes.clone();
            tampered[0x210] ^= 0x01;
            assert!(verify_pe_image_p256(&tampered, &[&boot_cert_der]).is_err());

            // CLI `atrium-tpm sb-pe-verify` MUST succeed.
            let cli = Command::new(atrium_bin)
                .args([
                    "sb-pe-verify",
                    signed_path.to_str().unwrap(),
                    cert_der_path.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                cli.status.success(),
                "atrium-tpm sb-pe-verify failed on {}: {}",
                signed_path.display(),
                String::from_utf8_lossy(&cli.stderr)
            );
            assert!(String::from_utf8_lossy(&cli.stdout).contains("verified authenticode_sha256="));
        }
    }
}

#[test]
fn uefisign_sequence_econtent_positive_and_hostile_der_negative() {
    const OID_SPC_INDIRECT_DATA: &[u8] =
        &[0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x04];
    const OID_PKCS7_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01];

    let sk = SigningKey::from_slice(&[0x55u8; 32]).unwrap();
    let cert_der = generate_p256_cert_der(
        &sk,
        "Atrium Sequence Fixture",
        &[0x42],
        false,
        "260101000000Z",
        "360101000000Z",
    )
    .unwrap();
    let other_sk = SigningKey::from_slice(&[0x56u8; 32]).unwrap();
    let other_cert = generate_p256_cert_der(
        &other_sk,
        "Untrusted Fixture",
        &[0x43],
        false,
        "260101000000Z",
        "360101000000Z",
    )
    .unwrap();

    let pe = make_minimal_pe32_plus(0x8664, b"");
    let pe_digest = pe_authenticode_sha256(&pe).unwrap();
    let spc_seq_tlv = build_spc_indirect_sequence(&pe_digest);
    // Outer SEQUENCE tag (0x30) + 1-byte short-form length (0x47 = 71).
    assert_eq!(spc_seq_tlv[0], 0x30);
    assert!(spc_seq_tlv[1] < 0x80);
    let spc_seq_value = &spc_seq_tlv[2..];
    let uefisign_md: [u8; 32] = Sha256::digest(spc_seq_value).into();

    // Positive: V_ASN1_SEQUENCE inside [0], messageDigest = SHA256(SEQUENCE value octets).
    let good_p7 = build_uefisign_style_pkcs7(
        &sk,
        &cert_der,
        &spc_seq_tlv,
        &uefisign_md,
        OID_SPC_INDIRECT_DATA,
    );
    let good_pe = wrap_pe_with_pkcs7(&pe, &good_p7);
    let ver = verify_pe_image_p256(&good_pe, &[&cert_der]).unwrap();
    assert_eq!(ver.authenticode_sha256, pe_digest);
    assert_eq!(ver.signer_cert_sha256, sha256(&cert_der));

    // Negative 1: untrusted signer cert.
    assert!(verify_pe_image_p256(&good_pe, &[&other_cert]).is_err());

    // Negative 2: 1-byte tamper in PE body.
    let mut bad_body = good_pe.clone();
    bad_body[0x220] ^= 0x80;
    assert!(verify_pe_image_p256(&bad_body, &[&cert_der]).is_err());

    // Negative 3: altered messageDigest (1-bit flip).
    let mut bad_md = uefisign_md;
    bad_md[0] ^= 0x01;
    let bad_md_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(
            &sk,
            &cert_der,
            &spc_seq_tlv,
            &bad_md,
            OID_SPC_INDIRECT_DATA,
        ),
    );
    assert!(verify_pe_image_p256(&bad_md_pe, &[&cert_der]).is_err());

    // Negative 4 (tag-confusion guard): hashing full SEQUENCE TLV instead of SEQUENCE value
    // octets for V_ASN1_SEQUENCE eContent MUST be rejected!
    let full_tlv_md: [u8; 32] = Sha256::digest(&spc_seq_tlv).into();
    let confused_md_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(
            &sk,
            &cert_der,
            &spc_seq_tlv,
            &full_tlv_md,
            OID_SPC_INDIRECT_DATA,
        ),
    );
    assert!(verify_pe_image_p256(&confused_md_pe, &[&cert_der]).is_err());

    // Negative 5: trailing bytes inside [0] after SpcIndirectDataContent SEQUENCE.
    let mut trailing_in_ctx = spc_seq_tlv.clone();
    trailing_in_ctx.extend_from_slice(&[0x05, 0x00]); // trailing DER NULL
    let trailing_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(
            &sk,
            &cert_der,
            &trailing_in_ctx,
            &uefisign_md,
            OID_SPC_INDIRECT_DATA,
        ),
    );
    assert!(verify_pe_image_p256(&trailing_pe, &[&cert_der]).is_err());

    // Negative 6: trailing raw garbage byte inside [0].
    let mut trailing_byte_ctx = spc_seq_tlv.clone();
    trailing_byte_ctx.push(0x00);
    let trailing_byte_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(
            &sk,
            &cert_der,
            &trailing_byte_ctx,
            &uefisign_md,
            OID_SPC_INDIRECT_DATA,
        ),
    );
    assert!(verify_pe_image_p256(&trailing_byte_pe, &[&cert_der]).is_err());

    // Negative 7: invalid tags inside [0] (INTEGER, NULL, BIT STRING, OID, SET).
    for bad_inner in [
        der_tlv(0x02, &[0x01]),
        der_tlv(0x05, &[]),
        der_tlv(0x03, &[0x00, 0xAA]),
        der_tlv(0x06, &[0x2A, 0x03]),
        der_tlv(0x31, spc_seq_value),
    ] {
        let md: [u8; 32] = Sha256::digest(&bad_inner).into();
        let bad_tag_pe = wrap_pe_with_pkcs7(
            &pe,
            &build_uefisign_style_pkcs7(&sk, &cert_der, &bad_inner, &md, OID_SPC_INDIRECT_DATA),
        );
        assert!(verify_pe_image_p256(&bad_tag_pe, &[&cert_der]).is_err());
    }

    // Negative 8: empty [0] (`A0 00`).
    let empty_ctx_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(&sk, &cert_der, &[], &uefisign_md, OID_SPC_INDIRECT_DATA),
    );
    assert!(verify_pe_image_p256(&empty_ctx_pe, &[&cert_der]).is_err());

    // Negative 9: V_ASN1_SEQUENCE inside [0] with non-SPC OID (`pkcs7-data`).
    let wrong_oid_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(&sk, &cert_der, &spc_seq_tlv, &uefisign_md, OID_PKCS7_DATA),
    );
    assert!(verify_pe_image_p256(&wrong_oid_pe, &[&cert_der]).is_err());

    // Negative 10: trailing byte inside SpcIndirectDataContent SEQUENCE itself.
    let mut seq_body_trailing = spc_seq_value.to_vec();
    seq_body_trailing.extend_from_slice(&[0x05, 0x00]);
    let seq_trailing_tlv = der_tlv(0x30, &seq_body_trailing);
    let seq_trailing_md: [u8; 32] = Sha256::digest(&seq_body_trailing).into();
    let seq_trailing_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(
            &sk,
            &cert_der,
            &seq_trailing_tlv,
            &seq_trailing_md,
            OID_SPC_INDIRECT_DATA,
        ),
    );
    assert!(verify_pe_image_p256(&seq_trailing_pe, &[&cert_der]).is_err());

    // Negative 11: reverse tag-confusion guard — OCTET STRING eContent with
    // messageDigest = SHA256(inner SEQUENCE value) instead of SHA256(OCTET STRING value).
    let oct_inner_tlv = der_tlv(0x04, &spc_seq_tlv);
    let oct_confused_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(
            &sk,
            &cert_der,
            &oct_inner_tlv,
            &uefisign_md,
            OID_SPC_INDIRECT_DATA,
        ),
    );
    assert!(verify_pe_image_p256(&oct_confused_pe, &[&cert_der]).is_err());

    // Negative 12: truncated SpcIndirectDataContent inside [0].
    let trunc_seq = &spc_seq_tlv[..spc_seq_tlv.len() - 4];
    let trunc_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(&sk, &cert_der, trunc_seq, &uefisign_md, OID_SPC_INDIRECT_DATA),
    );
    assert!(verify_pe_image_p256(&trunc_pe, &[&cert_der]).is_err());

    // Negative 13: indefinite-length SEQUENCE inside [0].
    let mut indef_seq = vec![0x30u8, 0x80];
    indef_seq.extend_from_slice(spc_seq_value);
    indef_seq.extend_from_slice(&[0x00, 0x00]);
    let indef_pe = wrap_pe_with_pkcs7(
        &pe,
        &build_uefisign_style_pkcs7(&sk, &cert_der, &indef_seq, &uefisign_md, OID_SPC_INDIRECT_DATA),
    );
    assert!(verify_pe_image_p256(&indef_pe, &[&cert_der]).is_err());
}
