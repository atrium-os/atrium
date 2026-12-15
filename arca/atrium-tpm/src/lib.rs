//! Pure-Rust TPM 2.0 client and probe library for Atrium (`docs/spec/tpm-boot.md`).

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod boot;
pub mod client;
pub mod crypto;
pub mod efi_var;
pub mod error;
pub mod fde;
pub mod probe;
pub mod secureboot;
pub mod transport;
pub mod wire;

pub use boot::{
    compute_offline_policy_pcr_digest, compute_pcr_composite_digest, is_forbidden_tunable,
    parse_root_toml_boot_keys, pcr_selection, BootFile, BootManifest, BootPolicy,
    SignedBootManifest, DEFAULT_BOOT_POLICY_REF,
};

pub use client::{session_type, Auth, PrimaryKeyPin, Session, TpmClient};
pub use efi_var::{
    enroll_auth_var_bundles, read_efi_var, read_secure_boot_status, write_efi_var,
    EfiSecureBootStatus,
};
pub use error::{Result, TpmError};
pub use probe::{
    check_firmware_advisory, probe_client, probe_system, FirmwareAdvisory, HardwareTier,
    LockoutInfo, ProbeReport, SecureBootState, TpmInterface,
};
pub use secureboot::{
    build_db_esl, build_setup_mode_bundles, build_signed_auth_var_for_update,
    build_signed_auth_var_in_setup_mode, encode_esl_lists, generate_p256_cert_der,
    inspect_and_verify_auth_var, parse_and_validate_x509_der, parse_esl_lists,
    pe_authenticode_sha256, sign_pe_image_p256, validate_db_esl, verify_pe_image_against_db,
    verify_pe_image_p256, AuthVarInspection, CertPublicKeyKind, DbInspection, EfiGuid,
    EfiSignatureData, EfiSignatureList, EfiTime, MicrosoftCaPolicy, ParsedX509Cert,
    PeVerification, SecureBootVarKind, SetupMode, SetupModeBundle,
};
pub use transport::{DevTpm, SwtpmSpec, SwtpmTransport, TpmTransport, TransportKind};
pub use wire::{
    CapabilityData, CreatedObject, CreatedPrimary, EcdsaSignature, NvPublic, PcrReadResult,
    PcrSelection, PublicDetail, SensitiveBytes, SymDef, TpmContext, TpmTicket, TpmtPublic,
    TpmsEccPoint,
};

#[cfg(kani)]
mod verification {
    use crate::fde::{FdeHwm, FdeVolumeEntry, FDE_HWM_SIZE};
    use crate::secureboot::scan_der_tlv_bounds;
    use crate::wire::{
        validate_response_header, Reader, SymDef, HEADER_SIZE, TPM_RC_SUCCESS, TPM_ST_NO_SESSIONS,
        TPM_ST_SESSIONS,
    };

    #[kani::proof]
    fn prove_validate_response_header_total_and_bounds() {
        let len: usize = kani::any();
        kani::assume(len <= 24);
        let expected_handles: usize = kani::any();
        let raw: [u8; 24] = kani::any();
        if let Ok((tag, declared_size, rc)) =
            validate_response_header(&raw[..len], expected_handles)
        {
            assert!(declared_size == len && declared_size >= HEADER_SIZE);
            assert!(expected_handles <= 8);
            assert!(tag == TPM_ST_NO_SESSIONS || tag == TPM_ST_SESSIONS);
            assert_eq!(rc, TPM_RC_SUCCESS);
        }
    }

    #[kani::proof]
    fn prove_reader_tpm2b_and_symdef_bounds() {
        let len: usize = kani::any();
        kani::assume(len <= 20);
        let cap: usize = kani::any();
        let buf: [u8; 20] = kani::any();
        let mut r1 = Reader::new(&buf[..len]);
        if let Ok(slice) = r1.tpm2b_slice(cap) {
            assert!(slice.len() <= cap);
            assert!(slice.len() + 2 <= len);
        }
        let mut r2 = Reader::new(&buf[..len]);
        if let Ok(slice) = r2.u32_prefixed_slice(cap) {
            assert!(slice.len() <= cap);
            assert!(slice.len() + 4 <= len);
        }
        let mut r3 = Reader::new(&buf[..len]);
        let _ = SymDef::decode(&mut r3);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_scan_der_tlv_bounds_total_and_canonical() {
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let pos: usize = kani::any();
        let buf: [u8; 16] = kani::any();
        if let Ok((tag, val_start, end)) = scan_der_tlv_bounds(&buf[..len], pos) {
            assert_ne!(tag & 0x1F, 0x1F);
            assert!(pos < val_start && val_start <= end && end <= len);
        }
    }

    #[kani::proof]
    fn prove_fde_hwm_decode_unverified_bounds() {
        let mut raw = [0u8; FDE_HWM_SIZE];
        let hdr: [u8; 12] = kani::any();
        raw[..12].copy_from_slice(&hdr);
        if let Ok(hwm) = FdeHwm::decode_unverified(&raw) {
            assert_eq!(&raw[..8], crate::fde::FDE_HWM_MAGIC);
            assert_eq!(hwm.version, crate::fde::FDE_HWM_VERSION);
        }
        let short_len: usize = kani::any();
        kani::assume(short_len < FDE_HWM_SIZE);
        assert!(FdeHwm::decode_unverified(&raw[..short_len]).is_err());

        let role: u8 = kani::any();
        assert!(FdeVolumeEntry::set_label_bytes(role, [0u8; 16], [0u8; 16], &[b'a'; 29]).is_err());
        assert!(FdeVolumeEntry::set_label_bytes(role, [0u8; 16], [0u8; 16], &[0x80u8; 4]).is_err());
    }
}
