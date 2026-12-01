//! Pure-Rust TPM 2.0 client and probe library for Atrium (`docs/spec/tpm-boot.md`).

pub mod boot;
pub mod client;
pub mod crypto;
pub mod error;
pub mod probe;
pub mod transport;
pub mod wire;

pub use boot::{
    compute_offline_policy_pcr_digest, compute_pcr_composite_digest, is_forbidden_tunable,
    parse_root_toml_boot_keys, pcr_selection, BootFile, BootManifest, BootPolicy,
    SignedBootManifest, DEFAULT_BOOT_POLICY_REF,
};

pub use client::{session_type, Auth, PrimaryKeyPin, Session, TpmClient};
pub use error::{Result, TpmError};
pub use probe::{
    check_firmware_advisory, probe_client, probe_system, FirmwareAdvisory, HardwareTier,
    LockoutInfo, ProbeReport, SecureBootState, TpmInterface,
};
pub use transport::{DevTpm, SwtpmSpec, SwtpmTransport, TpmTransport, TransportKind};
pub use wire::{
    CapabilityData, CreatedObject, CreatedPrimary, EcdsaSignature, NvPublic, PcrReadResult,
    PcrSelection, PublicDetail, SensitiveBytes, SymDef, TpmContext, TpmTicket, TpmtPublic,
    TpmsEccPoint,
};
