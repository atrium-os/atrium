//! `atrium-tpm` CLI — probe TPM 2.0 availability, interface, firmware, PCR banks,
//! tier, and inspect/verify UEFI Secure Boot bundles and PE/COFF Authenticode images.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use atrium_tpm::boot::hex_encode;
use atrium_tpm::secureboot::{
    inspect_and_verify_auth_var, pe_authenticode_sha256, validate_db_esl, verify_pe_image_p256,
    MicrosoftCaPolicy, SecureBootVarKind, MAX_AUTH_VAR_BYTES, MAX_ESL_BYTES, MAX_PE_IMAGE_BYTES,
    MAX_X509_DER_BYTES,
};
use atrium_tpm::efi_var::{enroll_auth_var_bundles, read_secure_boot_status};
use atrium_tpm::{probe_system, Result, TpmError};

fn usage() {
    eprintln!(
        "usage:\n  \
         atrium-tpm probe [--swtpm <UNIX_OR_TCP_SPEC>]\n  \
         atrium-tpm sb-status\n  \
         atrium-tpm sb-enroll --from-bundle-dir <DIR>\n  \
         atrium-tpm sb-inspect-esl <DB_ESL_FILE>\n  \
         atrium-tpm sb-inspect-auth <PK|KEK|db> <AUTH_FILE> [SIGNER_CERT_DER]\n  \
         atrium-tpm sb-pe-digest <EFI_IMAGE>\n  \
         atrium-tpm sb-pe-verify <EFI_IMAGE> <CERT_DER>"
    );
}

fn read_capped(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let f = File::open(path)?;
    let meta_len = f.metadata()?.len();
    if meta_len > cap as u64 {
        return Err(TpmError::BoundedLimit("input file exceeds size bound"));
    }
    let mut buf = Vec::new();
    f.take((cap as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > cap {
        return Err(TpmError::BoundedLimit("input file exceeded size bound"));
    }
    Ok(buf)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let Some(subcmd) = args.get(1).map(String::as_str) else {
        usage();
        return ExitCode::from(2);
    };

    match subcmd {
        "probe" => {
            let mut swtpm_spec: Option<&str> = None;
            let mut i = 2;
            while i < args.len() {
                match args.get(i).map(String::as_str) {
                    Some("--swtpm") => {
                        let Some(val) = args.get(i + 1).map(String::as_str) else {
                            eprintln!("atrium-tpm: --swtpm requires an endpoint argument");
                            return ExitCode::from(2);
                        };
                        swtpm_spec = Some(val);
                        i += 2;
                    }
                    Some(other) => {
                        eprintln!("atrium-tpm: unknown option '{other}'");
                        usage();
                        return ExitCode::from(2);
                    }
                    None => break,
                }
            }
            match probe_system(swtpm_spec) {
                Ok(report) => {
                    print!("{}", report.format_text());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("atrium-tpm probe failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "sb-inspect-esl" => {
            let Some(path) = args.get(2) else {
                usage();
                return ExitCode::from(2);
            };
            let bytes = match read_capped(Path::new(path), MAX_ESL_BYTES) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("atrium-tpm sb-inspect-esl failed: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match validate_db_esl(&bytes, None, &MicrosoftCaPolicy::Pinned2011And2023) {
                Ok(info) => {
                    println!(
                        "db_certs={} ms_uefi_2011={} ms_uefi_2023={} ms_windows_ca={}",
                        info.x509_cert_sha256s.len(),
                        info.has_ms_uefi_2011,
                        info.has_ms_uefi_2023,
                        info.has_ms_windows_ca
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("atrium-tpm sb-inspect-esl failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "sb-inspect-auth" => {
            let (Some(kind_s), Some(auth_path)) = (args.get(2), args.get(3)) else {
                usage();
                return ExitCode::from(2);
            };
            let kind = match SecureBootVarKind::from_name(kind_s) {
                Ok(k) => k,
                Err(e) => {
                    eprintln!("atrium-tpm sb-inspect-auth failed: {e}");
                    return ExitCode::from(2);
                }
            };
            let auth_bytes = match read_capped(Path::new(auth_path), MAX_AUTH_VAR_BYTES) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("atrium-tpm sb-inspect-auth failed: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let signer_cert = match args.get(4) {
                Some(p) => match read_capped(Path::new(p), MAX_X509_DER_BYTES) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("atrium-tpm sb-inspect-auth failed: {e}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let signers: Vec<&[u8]> = signer_cert.as_deref().into_iter().collect();
            match inspect_and_verify_auth_var(
                kind,
                &auth_bytes,
                &signers,
                &MicrosoftCaPolicy::Pinned2011And2023,
            ) {
                Ok(insp) => {
                    println!(
                        "var={} lists={} signer_sha256={}",
                        insp.kind.name(),
                        insp.lists.len(),
                        hex_encode(&insp.signer_cert_sha256)
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("atrium-tpm sb-inspect-auth failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "sb-pe-digest" => {
            let Some(pe_path) = args.get(2) else {
                usage();
                return ExitCode::from(2);
            };
            let bytes = match read_capped(Path::new(pe_path), MAX_PE_IMAGE_BYTES) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("atrium-tpm sb-pe-digest failed: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match pe_authenticode_sha256(&bytes) {
                Ok(dig) => {
                    println!("{}", hex_encode(&dig));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("atrium-tpm sb-pe-digest failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "sb-pe-verify" => {
            let (Some(pe_path), Some(cert_path)) = (args.get(2), args.get(3)) else {
                usage();
                return ExitCode::from(2);
            };
            let pe = match read_capped(Path::new(pe_path), MAX_PE_IMAGE_BYTES) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("atrium-tpm sb-pe-verify failed: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let cert = match read_capped(Path::new(cert_path), MAX_X509_DER_BYTES) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("atrium-tpm sb-pe-verify failed: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match verify_pe_image_p256(&pe, &[&cert]) {
                Ok(v) => {
                    println!(
                        "verified authenticode_sha256={} signer_sha256={}",
                        hex_encode(&v.authenticode_sha256),
                        hex_encode(&v.signer_cert_sha256)
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("atrium-tpm sb-pe-verify failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "sb-status" => match read_secure_boot_status() {
            Ok(st) => {
                print!("{}", st.format_text());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("atrium-tpm sb-status failed: {e}");
                ExitCode::FAILURE
            }
        },
        "sb-enroll" => {
            let Some("--from-bundle-dir") = args.get(2).map(String::as_str) else {
                usage();
                return ExitCode::from(2);
            };
            let Some(dir) = args.get(3) else {
                usage();
                return ExitCode::from(2);
            };
            let dir_path = Path::new(dir);
            let read_var = |name: &str| read_capped(&dir_path.join(name), MAX_AUTH_VAR_BYTES);
            let (db_auth, kek_auth, pk_auth) = match (
                read_var("db.auth"),
                read_var("KEK.auth"),
                read_var("PK.auth"),
            ) {
                (Ok(d), Ok(k), Ok(p)) => (d, k, p),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                    eprintln!("atrium-tpm sb-enroll failed reading bundle: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match enroll_auth_var_bundles(&db_auth, &kek_auth, &pk_auth) {
                Ok(st) => {
                    print!("{}", st.format_text());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("atrium-tpm sb-enroll failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            usage();
            ExitCode::from(2)
        }
    }
}
