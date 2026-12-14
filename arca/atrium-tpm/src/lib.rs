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
