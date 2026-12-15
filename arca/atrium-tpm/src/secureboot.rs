//! UEFI Secure Boot variable tooling, Microsoft CA preservation, and
//! PE/COFF Authenticode P-256 signing/verification (`docs/spec/tpm-boot.md` §6.2–§6.3).
//!
//! Pure Rust with zero GPL dependencies (replaces `sbsigntools` for PE/COFF
//! Authenticode hashing/verification and builds/validates UEFI `EFI_SIGNATURE_LIST`
//! and `EFI_VARIABLE_AUTHENTICATION_2` bundles for `db`, `KEK`, and `PK`).

use std::collections::HashSet;
use std::fmt;

use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use sha2::{Digest, Sha256};

use crate::crypto::{ct_eq, sha256};
use crate::error::{Result, TpmError};

pub const MAX_X509_DER_BYTES: usize = 16 * 1024;
pub const MIN_X509_DER_BYTES: usize = 64;
pub const MAX_ESL_BYTES: usize = 256 * 1024;
pub const MAX_ESL_LISTS: usize = 128;
pub const MAX_ESL_ENTRIES: usize = 256;
pub const MAX_AUTH_VAR_BYTES: usize = 512 * 1024;
pub const MAX_PKCS7_BYTES: usize = 128 * 1024;
pub const MAX_PE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PE_SECTIONS: usize = 96;
pub const MAX_WIN_CERT_BYTES: usize = 128 * 1024;

/// `EFI_VARIABLE_NON_VOLATILE | BOOTSERVICE_ACCESS | RUNTIME_ACCESS | TIME_BASED_AUTHENTICATED_WRITE_ACCESS`
pub const EFI_VAR_ATTR_TIME_AUTH: u32 = 0x0000_0027;
pub const WIN_CERT_REVISION_2_0: u16 = 0x0200;
pub const WIN_CERT_TYPE_PKCS_SIGNED_DATA: u16 = 0x0002;
pub const WIN_CERT_TYPE_EFI_GUID: u16 = 0x0EF1;

/// Microsoft Corporation UEFI CA 2011 (`MicCorUEFCA2011_2011-06-27.crt`) SHA-256 DER fingerprint.
pub const MICROSOFT_UEFI_CA_2011_SHA256: [u8; 32] = [
    0x48, 0xe9, 0x9b, 0x99, 0x1f, 0x57, 0xfc, 0x52, 0xf7, 0x61, 0x49, 0x59, 0x9b, 0xff, 0x0a, 0x58,
    0xc4, 0x71, 0x54, 0x22, 0x9b, 0x9f, 0x8d, 0x60, 0x3a, 0xc4, 0x0d, 0x35, 0x00, 0x24, 0x85, 0x07,
];

/// Microsoft UEFI CA 2023 (`microsoft uefi ca 2023.der`) SHA-256 DER fingerprint.
pub const MICROSOFT_UEFI_CA_2023_SHA256: [u8; 32] = [
    0xf6, 0x12, 0x4e, 0x34, 0x12, 0x5b, 0xee, 0x3f, 0xe6, 0xd7, 0x9a, 0x57, 0x4e, 0xaa, 0x7b, 0x91,
    0xc0, 0xe7, 0xbd, 0x9d, 0x92, 0x9c, 0x1a, 0x32, 0x11, 0x78, 0xef, 0xd6, 0x11, 0xda, 0xd9, 0x01,
];

/// Microsoft Windows Production PCA 2011 (`MicWinProPCA2011_2011-10-19.crt`) SHA-256 DER fingerprint.
pub const MICROSOFT_WINDOWS_PCA_2011_SHA256: [u8; 32] = [
    0xe8, 0xe9, 0x5f, 0x07, 0x33, 0xa5, 0x5e, 0x8b, 0xad, 0x7b, 0xe0, 0xa1, 0x41, 0x3e, 0xe2, 0x3c,
    0x51, 0xfc, 0xea, 0x64, 0xb3, 0xc8, 0xfa, 0x6a, 0x78, 0x69, 0x35, 0xfd, 0xdc, 0xc7, 0x19, 0x61,
];

/// Windows UEFI CA 2023 (`windows uefi ca 2023.der`) SHA-256 DER fingerprint.
pub const WINDOWS_UEFI_CA_2023_SHA256: [u8; 32] = [
    0x07, 0x6f, 0x1f, 0xea, 0x90, 0xac, 0x29, 0x15, 0x5e, 0xbf, 0x77, 0xc1, 0x76, 0x82, 0xf7, 0x5f,
    0x1f, 0xdd, 0x1b, 0xe1, 0x96, 0xda, 0x30, 0x2d, 0xc8, 0x46, 0x1e, 0x35, 0x0a, 0x9a, 0xe3, 0x30,
];

/// UEFI mixed-endian 16-byte GUID.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct EfiGuid(pub [u8; 16]);

impl EfiGuid {
    pub const fn from_fields(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        let a = d1.to_le_bytes();
        let b = d2.to_le_bytes();
        let c = d3.to_le_bytes();
        Self([
            a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4],
            d4[5], d4[6], d4[7],
        ])
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        let arr: [u8; 16] = b
            .try_into()
            .map_err(|_| TpmError::Framing("EFI_GUID must be 16 bytes"))?;
        Ok(Self(arr))
    }
}

impl fmt::Debug for EfiGuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EfiGuid({self})")
    }
}

impl fmt::Display for EfiGuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d1 = u32::from_le_bytes([self.0[0], self.0[1], self.0[2], self.0[3]]);
        let d2 = u16::from_le_bytes([self.0[4], self.0[5]]);
        let d3 = u16::from_le_bytes([self.0[6], self.0[7]]);
        write!(
            f,
            "{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.0[8],
            self.0[9],
            self.0[10],
            self.0[11],
            self.0[12],
            self.0[13],
            self.0[14],
            self.0[15]
        )
    }
}

/// `{8be4df61-93ca-11d2-aa0d-00e098032b8c}` (`PK`, `KEK`, `SetupMode`, `SecureBoot`)
pub const EFI_GLOBAL_VARIABLE_GUID: EfiGuid =
    EfiGuid::from_fields(0x8be4_df61, 0x93ca, 0x11d2, [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c]);

/// `{d719b2cb-3d3a-4596-a3bc-dad00e67656f}` (`db`, `dbx`)
pub const EFI_IMAGE_SECURITY_DATABASE_GUID: EfiGuid =
    EfiGuid::from_fields(0xd719_b2cb, 0x3d3a, 0x4596, [0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f]);

/// `{a5c059a1-94e4-4aa7-87b5-ab155c2bf072}` (`EFI_CERT_X509_GUID`)
pub const EFI_CERT_X509_GUID: EfiGuid =
    EfiGuid::from_fields(0xa5c0_59a1, 0x94e4, 0x4aa7, [0x87, 0xb5, 0xab, 0x15, 0x5c, 0x2b, 0xf0, 0x72]);

/// `{c1c41626-504c-4092-aca9-41f936934328}` (`EFI_CERT_SHA256_GUID`)
pub const EFI_CERT_SHA256_GUID: EfiGuid =
    EfiGuid::from_fields(0xc1c4_1626, 0x504c, 0x4092, [0xac, 0xa9, 0x41, 0xf9, 0x36, 0x93, 0x43, 0x28]);

/// `{4aafd29d-68df-49ee-8aa9-347d375665a7}` (`EFI_CERT_TYPE_PKCS7_GUID`)
pub const EFI_CERT_TYPE_PKCS7_GUID: EfiGuid =
    EfiGuid::from_fields(0x4aaf_d29d, 0x68df, 0x49ee, [0x8a, 0xa9, 0x34, 0x7d, 0x37, 0x56, 0x65, 0xa7]);

/// `{77fa9abd-0359-4d32-bd60-28f4e78f784b}` (Microsoft UEFI SignatureOwner GUID)
pub const MICROSOFT_SIGNATURE_OWNER_GUID: EfiGuid =
    EfiGuid::from_fields(0x77fa_9abd, 0x0359, 0x4d32, [0xbd, 0x60, 0x28, 0xf4, 0xe7, 0x8f, 0x78, 0x4b]);

/// `{a7b4c8d1-5e23-4a9b-8c12-41545249554d}` (Atrium SignatureOwner GUID)
pub const ATRIUM_SIGNATURE_OWNER_GUID: EfiGuid =
    EfiGuid::from_fields(0xa7b4_c8d1, 0x5e23, 0x4a9b, [0x8c, 0x12, 0x41, 0x54, 0x52, 0x49, 0x55, 0x4d]);

/// UEFI `SetupMode` variable state (`EFI_GLOBAL_VARIABLE_GUID`: `SetupMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupMode {
    /// `SetupMode == 1`: firmware has no PK enrolled; initial key enrolment permitted.
    Setup,
    /// `SetupMode == 0`: User Mode; PK is enrolled and updates require PK/KEK signature.
    User,
    /// `SetupMode` unavailable or non-canonical.
    Unknown,
}

impl SetupMode {
    pub fn from_efi_var_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 1 {
            return Err(TpmError::Framing("SetupMode variable must be 1 byte"));
        }
        match bytes[0] {
            0 => Ok(Self::User),
            1 => Ok(Self::Setup),
            _ => Err(TpmError::Framing("SetupMode variable byte must be 0 or 1")),
        }
    }

    pub fn require_setup(self) -> Result<()> {
        match self {
            SetupMode::Setup => Ok(()),
            SetupMode::User => Err(TpmError::Protocol(
                "firmware is not in Setup Mode (SetupMode == 0; clear PK in firmware first)",
            )),
            SetupMode::Unknown => Err(TpmError::Protocol(
                "firmware SetupMode state is unknown; refusing Secure Boot enrolment",
            )),
        }
    }
}

/// Which Secure Boot variable an `EFI_VARIABLE_AUTHENTICATION_2` bundle targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecureBootVarKind {
    Pk,
    Kek,
    Db,
}

impl SecureBootVarKind {
    pub fn name(self) -> &'static str {
        match self {
            SecureBootVarKind::Pk => "PK",
            SecureBootVarKind::Kek => "KEK",
            SecureBootVarKind::Db => "db",
        }
    }

    pub fn from_name(s: &str) -> Result<Self> {
        match s {
            "PK" | "pk" => Ok(Self::Pk),
            "KEK" | "kek" => Ok(Self::Kek),
            "db" | "DB" => Ok(Self::Db),
            _ => Err(TpmError::InvalidArg("unknown Secure Boot variable name (expected PK, KEK, or db)")),
        }
    }

    pub fn vendor_guid(self) -> EfiGuid {
        match self {
            SecureBootVarKind::Pk | SecureBootVarKind::Kek => EFI_GLOBAL_VARIABLE_GUID,
            SecureBootVarKind::Db => EFI_IMAGE_SECURITY_DATABASE_GUID,
        }
    }

    fn utf16le_name_no_nul(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.name().len() * 2);
        for u in self.name().encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    }
}

/// UEFI `EFI_TIME` (16 bytes, little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EfiTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub nanosecond: u32,
    pub timezone: i16,
    pub daylight: u8,
}

impl EfiTime {
    pub fn new(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Result<Self> {
        let t = Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            nanosecond: 0,
            timezone: 0,
            daylight: 0,
        };
        t.validate()?;
        Ok(t)
    }

    pub fn validate(&self) -> Result<()> {
        if !(1970..=9999).contains(&self.year)
            || !(1..=12).contains(&self.month)
            || !(1..=31).contains(&self.day)
            || self.hour > 23
            || self.minute > 59
            || self.second > 59
            || self.nanosecond >= 1_000_000_000
        {
            return Err(TpmError::InvalidArg("invalid EFI_TIME fields"));
        }
        Ok(())
    }

    pub fn to_bytes(&self) -> Result<[u8; 16]> {
        self.validate()?;
        let mut out = [0u8; 16];
        out[0..2].copy_from_slice(&self.year.to_le_bytes());
        out[2] = self.month;
        out[3] = self.day;
        out[4] = self.hour;
        out[5] = self.minute;
        out[6] = self.second;
        out[7] = 0;
        out[8..12].copy_from_slice(&self.nanosecond.to_le_bytes());
        out[12..14].copy_from_slice(&self.timezone.to_le_bytes());
        out[14] = self.daylight;
        out[15] = 0;
        Ok(out)
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        if b.len() != 16 {
            return Err(TpmError::Framing("EFI_TIME must be 16 bytes"));
        }
        if b[7] != 0 || b[15] != 0 {
            return Err(TpmError::Framing("non-zero EFI_TIME padding"));
        }
        let t = Self {
            year: u16::from_le_bytes([b[0], b[1]]),
            month: b[2],
            day: b[3],
            hour: b[4],
            minute: b[5],
            second: b[6],
            nanosecond: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            timezone: i16::from_le_bytes([b[12], b[13]]),
            daylight: b[14],
        };
        t.validate()?;
        Ok(t)
    }
}

// ── Strict canonical DER reader & writer ─────────────────────────────────────

const TAG_BOOLEAN: u8 = 0x01;
const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_NULL: u8 = 0x05;
const TAG_OID: u8 = 0x06;
const TAG_UTF8_STRING: u8 = 0x0C;
const TAG_PRINTABLE_STRING: u8 = 0x13;
const TAG_IA5_STRING: u8 = 0x16;
const TAG_UTC_TIME: u8 = 0x17;
const TAG_GENERALIZED_TIME: u8 = 0x18;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_SET: u8 = 0x31;

struct DerTlv<'a> {
    tag: u8,
    tlv: &'a [u8],
    value: &'a [u8],
}

struct DerCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

/// Zero-allocation DER TLV scanner validating canonical minimal length encoding
/// and checked offset bounds. Returns `(tag, value_start, tlv_end)`.
pub fn scan_der_tlv_bounds(buf: &[u8], pos: usize) -> Result<(u8, usize, usize)> {
    let tag = *buf.get(pos).ok_or(TpmError::Framing("DER truncated tag"))?;
    if (tag & 0x1F) == 0x1F {
        return Err(TpmError::Framing("DER high-tag-number unsupported"));
    }
    let len_pos = pos
        .checked_add(1)
        .ok_or(TpmError::BoundedLimit("DER offset overflow"))?;
    let len_first = *buf
        .get(len_pos)
        .ok_or(TpmError::Framing("DER truncated length"))?;
    let mut cur = len_pos
        .checked_add(1)
        .ok_or(TpmError::BoundedLimit("DER offset overflow"))?;

    let len: usize = if (len_first & 0x80) == 0 {
        usize::from(len_first)
    } else {
        let n_octets = usize::from(len_first & 0x7F);
        if n_octets == 0 {
            return Err(TpmError::Framing("DER indefinite length forbidden"));
        }
        if n_octets > 4 {
            return Err(TpmError::BoundedLimit("DER length octets > 4"));
        }
        let octets_end = cur
            .checked_add(n_octets)
            .ok_or(TpmError::BoundedLimit("DER length octets overflow"))?;
        let len_bytes = buf
            .get(cur..octets_end)
            .ok_or(TpmError::Framing("DER truncated long length"))?;
        if len_bytes.first() == Some(&0) {
            return Err(TpmError::Framing("DER non-minimal length encoding"));
        }
        cur = octets_end;
        let mut acc: usize = 0;
        for &b in len_bytes {
            acc = (acc << 8) | usize::from(b);
        }
        if acc < 128 {
            return Err(TpmError::Framing("DER long-form used for length < 128"));
        }
        acc
    };

    let end = cur
        .checked_add(len)
        .ok_or(TpmError::BoundedLimit("DER length overflow"))?;
    if end > buf.len() {
        return Err(TpmError::Framing("DER truncated value"));
    }
    Ok((tag, cur, end))
}

impl<'a> DerCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn peek_tag(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    fn next_tlv(&mut self) -> Result<DerTlv<'a>> {
        let start = self.pos;
        let (tag, val_start, end) = scan_der_tlv_bounds(self.buf, start)?;
        let value = self
            .buf
            .get(val_start..end)
            .ok_or(TpmError::Framing("DER truncated value"))?;
        let tlv = self
            .buf
            .get(start..end)
            .ok_or(TpmError::Framing("DER slice bounds"))?;
        self.pos = end;
        Ok(DerTlv { tag, tlv, value })
    }

    fn expect_tag(&mut self, expected: u8) -> Result<DerTlv<'a>> {
        let t = self.next_tlv()?;
        if t.tag != expected {
            return Err(TpmError::Framing("DER unexpected tag"));
        }
        Ok(t)
    }

    fn ensure_empty(&self) -> Result<()> {
        if self.pos != self.buf.len() {
            return Err(TpmError::Framing("DER trailing bytes"));
        }
        Ok(())
    }
}

fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 5 + value.len());
    out.push(tag);
    let len = value.len();
    if len < 128 {
        out.push(len as u8);
    } else {
        let be = (len as u32).to_be_bytes();
        let start = be.iter().position(|&b| b != 0).unwrap_or(3);
        let octets = &be[start..];
        out.push(0x80 | (octets.len() as u8));
        out.extend_from_slice(octets);
    }
    out.extend_from_slice(value);
    out
}

fn der_concat(parts: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = parts.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

fn der_sequence(parts: &[Vec<u8>]) -> Vec<u8> {
    der_tlv(TAG_SEQUENCE, &der_concat(parts))
}

fn der_set(mut parts: Vec<Vec<u8>>) -> Vec<u8> {
    parts.sort();
    der_tlv(TAG_SET, &der_concat(&parts))
}

fn der_oid(raw_oid_bytes: &[u8]) -> Vec<u8> {
    der_tlv(TAG_OID, raw_oid_bytes)
}

fn der_integer_positive(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > 20 || bytes.iter().all(|&b| b == 0) {
        return Err(TpmError::InvalidArg("invalid positive DER integer"));
    }
    let trimmed = match bytes.iter().position(|&b| b != 0) {
        Some(idx) => &bytes[idx..],
        None => return Err(TpmError::InvalidArg("zero serial")),
    };
    let mut val = Vec::with_capacity(trimmed.len() + 1);
    if (trimmed[0] & 0x80) != 0 {
        val.push(0);
    }
    val.extend_from_slice(trimmed);
    Ok(der_tlv(TAG_INTEGER, &val))
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + bytes.len());
    v.push(0);
    v.extend_from_slice(bytes);
    der_tlv(TAG_BIT_STRING, &v)
}

// Well-known DER-encoded OID value octets:
// 1.2.840.10045.4.3.2 (ecdsa-with-SHA256)
const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
// 1.2.840.10045.2.1 (ecPublicKey)
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
// 1.2.840.10045.3.1.7 (prime256v1 / secp256r1)
const OID_PRIME256V1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
// 1.2.840.113549.1.1.1 (rsaEncryption)
const OID_RSA_ENCRYPTION: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];
// 2.16.840.1.101.3.4.2.1 (id-sha256)
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
// 1.2.840.113549.1.7.1 (pkcs7-data)
const OID_PKCS7_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01];
// 1.2.840.113549.1.7.2 (pkcs7-signedData)
const OID_PKCS7_SIGNED_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];
// 1.2.840.113549.1.9.3 (contentType)
const OID_ATTR_CONTENT_TYPE: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x03];
// 1.2.840.113549.1.9.4 (messageDigest)
const OID_ATTR_MESSAGE_DIGEST: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x04];
// 1.3.6.1.4.1.311.2.1.4 (SPC_INDIRECT_DATA_OBJID)
const OID_SPC_INDIRECT_DATA: &[u8] = &[0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x04];
// 1.3.6.1.4.1.311.2.1.15 (SPC_PE_IMAGE_DATAOBJ)
const OID_SPC_PE_IMAGE_DATA: &[u8] = &[0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x0F];
// 2.5.4.3 (commonName)
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
// 2.5.29.14 (subjectKeyIdentifier)
const OID_EXT_SKI: &[u8] = &[0x55, 0x1D, 0x0E];
// 2.5.29.15 (keyUsage)
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x0F];
// 2.5.29.19 (basicConstraints)
const OID_EXT_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13];

// ── Strict X.509 DER parser & builder ────────────────────────────────────────

/// Validated public-key kind inside an X.509 certificate SPKI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertPublicKeyKind {
    EcP256,
    Rsa,
}

/// Validated metadata extracted from a strict X.509 DER certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedX509Cert {
    pub der: Vec<u8>,
    pub sha256: [u8; 32],
    pub tbs_der: Vec<u8>,
    pub issuer_der: Vec<u8>,
    pub subject_der: Vec<u8>,
    pub serial_der: Vec<u8>,
    pub spki_der: Vec<u8>,
    pub sig_alg_oid: Vec<u8>,
    pub signature_bits: Vec<u8>,
    pub key_kind: CertPublicKeyKind,
    pub common_name: Option<String>,
}

fn validate_der_time(tlv: &DerTlv<'_>) -> Result<()> {
    match tlv.tag {
        TAG_UTC_TIME => {
            if tlv.value.len() != 13 || !tlv.value.ends_with(b"Z") {
                return Err(TpmError::Framing("X.509 UTCTime must be YYMMDDHHMMSSZ"));
            }
            if !tlv.value[..12].iter().all(u8::is_ascii_digit) {
                return Err(TpmError::Framing("X.509 UTCTime non-digit"));
            }
            Ok(())
        }
        TAG_GENERALIZED_TIME => {
            if tlv.value.len() != 15 || !tlv.value.ends_with(b"Z") {
                return Err(TpmError::Framing(
                    "X.509 GeneralizedTime must be YYYYMMDDHHMMSSZ",
                ));
            }
            if !tlv.value[..14].iter().all(u8::is_ascii_digit) {
                return Err(TpmError::Framing("X.509 GeneralizedTime non-digit"));
            }
            Ok(())
        }
        _ => Err(TpmError::Framing("X.509 validity invalid time tag")),
    }
}

fn validate_x509_name(name_val: &[u8]) -> Result<Option<String>> {
    let mut cur = DerCursor::new(name_val);
    if cur.is_empty() {
        return Err(TpmError::Framing("X.509 empty Name"));
    }
    let mut cn: Option<String> = None;
    let mut rdns = 0usize;
    while !cur.is_empty() {
        rdns += 1;
        if rdns > 32 {
            return Err(TpmError::BoundedLimit("X.509 Name too many RDNs"));
        }
        let rdn = cur.expect_tag(TAG_SET)?;
        let mut rdn_cur = DerCursor::new(rdn.value);
        if rdn_cur.is_empty() {
            return Err(TpmError::Framing("X.509 empty RDN SET"));
        }
        while !rdn_cur.is_empty() {
            let atv = rdn_cur.expect_tag(TAG_SEQUENCE)?;
            let mut atv_cur = DerCursor::new(atv.value);
            let oid = atv_cur.expect_tag(TAG_OID)?;
            let val = atv_cur.next_tlv()?;
            atv_cur.ensure_empty()?;
            if oid.value == OID_COMMON_NAME
                && matches!(val.tag, TAG_UTF8_STRING | TAG_PRINTABLE_STRING | TAG_IA5_STRING)
            {
                if let Ok(s) = std::str::from_utf8(val.value) {
                    cn = Some(s.to_string());
                }
            }
        }
    }
    Ok(cn)
}

fn validate_spki(spki_tlv: &DerTlv<'_>) -> Result<CertPublicKeyKind> {
    let mut cur = DerCursor::new(spki_tlv.value);
    let alg = cur.expect_tag(TAG_SEQUENCE)?;
    let pk_bits = cur.expect_tag(TAG_BIT_STRING)?;
    cur.ensure_empty()?;
    if pk_bits.value.len() < 2 || pk_bits.value[0] != 0 {
        return Err(TpmError::Framing("X.509 SPKI BIT STRING invalid"));
    }

    let mut alg_cur = DerCursor::new(alg.value);
    let alg_oid = alg_cur.expect_tag(TAG_OID)?;
    if alg_oid.value == OID_EC_PUBLIC_KEY {
        let curve = alg_cur.expect_tag(TAG_OID)?;
        alg_cur.ensure_empty()?;
        if curve.value != OID_PRIME256V1 {
            return Err(TpmError::Crypto("X.509 EC key is not P-256"));
        }
        VerifyingKey::from_public_key_der(spki_tlv.tlv)
            .map_err(|_| TpmError::Crypto("invalid P-256 SubjectPublicKeyInfo"))?;
        Ok(CertPublicKeyKind::EcP256)
    } else if alg_oid.value == OID_RSA_ENCRYPTION {
        if !alg_cur.is_empty() {
            let _ = alg_cur.expect_tag(TAG_NULL)?;
        }
        alg_cur.ensure_empty()?;
        // Validate RSA SubjectPublicKey DER SEQUENCE { modulus INTEGER, exponent INTEGER }.
        let mut rsa_cur = DerCursor::new(&pk_bits.value[1..]);
        let rsa_seq = rsa_cur.expect_tag(TAG_SEQUENCE)?;
        rsa_cur.ensure_empty()?;
        let mut inner = DerCursor::new(rsa_seq.value);
        let modulus = inner.expect_tag(TAG_INTEGER)?;
        let exp = inner.expect_tag(TAG_INTEGER)?;
        inner.ensure_empty()?;
        if modulus.value.len() < 128 || exp.value.is_empty() {
            return Err(TpmError::Crypto("X.509 RSA SPKI key parameters invalid"));
        }
        Ok(CertPublicKeyKind::Rsa)
    } else {
        Err(TpmError::Crypto("unsupported X.509 SubjectPublicKeyInfo algorithm"))
    }
}

/// Strictly parse and structurally validate a DER-encoded X.509 certificate.
pub fn parse_and_validate_x509_der(der: &[u8]) -> Result<ParsedX509Cert> {
    if der.len() > MAX_X509_DER_BYTES {
        return Err(TpmError::BoundedLimit("X.509 DER exceeds 16 KiB bound"));
    }
    if der.len() < MIN_X509_DER_BYTES {
        return Err(TpmError::Framing("X.509 DER shorter than minimum size"));
    }

    let mut top = DerCursor::new(der);
    let cert_seq = top.expect_tag(TAG_SEQUENCE)?;
    top.ensure_empty()?;

    let mut cert_cur = DerCursor::new(cert_seq.value);
    let tbs = cert_cur.expect_tag(TAG_SEQUENCE)?;
    let outer_sig_alg = cert_cur.expect_tag(TAG_SEQUENCE)?;
    let sig_bits = cert_cur.expect_tag(TAG_BIT_STRING)?;
    cert_cur.ensure_empty()?;

    if sig_bits.value.len() < 2 || sig_bits.value[0] != 0 {
        return Err(TpmError::Framing("X.509 signature BIT STRING invalid"));
    }

    let mut outer_alg_cur = DerCursor::new(outer_sig_alg.value);
    let outer_alg_oid = outer_alg_cur.expect_tag(TAG_OID)?;

    let mut tbs_cur = DerCursor::new(tbs.value);
    // Optional [0] EXPLICIT version
    if tbs_cur.peek_tag() == Some(0xA0) {
        let ver_wrap = tbs_cur.next_tlv()?;
        let mut vc = DerCursor::new(ver_wrap.value);
        let ver_int = vc.expect_tag(TAG_INTEGER)?;
        vc.ensure_empty()?;
        if ver_int.value.len() != 1 || ver_int.value[0] > 2 {
            return Err(TpmError::Framing("X.509 invalid version"));
        }
    }

    let serial = tbs_cur.expect_tag(TAG_INTEGER)?;
    if serial.value.is_empty() || serial.value.len() > 21 {
        return Err(TpmError::Framing("X.509 invalid serialNumber"));
    }

    let inner_sig_alg = tbs_cur.expect_tag(TAG_SEQUENCE)?;
    if inner_sig_alg.tlv != outer_sig_alg.tlv {
        return Err(TpmError::Framing(
            "X.509 tbsCertificate.signature does not match outer signatureAlgorithm",
        ));
    }

    let issuer = tbs_cur.expect_tag(TAG_SEQUENCE)?;
    let _ = validate_x509_name(issuer.value)?;

    let validity = tbs_cur.expect_tag(TAG_SEQUENCE)?;
    let mut val_cur = DerCursor::new(validity.value);
    let not_before = val_cur.next_tlv()?;
    let not_after = val_cur.next_tlv()?;
    val_cur.ensure_empty()?;
    validate_der_time(&not_before)?;
    validate_der_time(&not_after)?;

    let subject = tbs_cur.expect_tag(TAG_SEQUENCE)?;
    let common_name = validate_x509_name(subject.value)?;

    let spki = tbs_cur.expect_tag(TAG_SEQUENCE)?;
    let key_kind = validate_spki(&spki)?;

    // Optional issuerUniqueID [1], subjectUniqueID [2], extensions [3]
    if tbs_cur.peek_tag() == Some(0x81) {
        let _ = tbs_cur.next_tlv()?;
    }
    if tbs_cur.peek_tag() == Some(0x82) {
        let _ = tbs_cur.next_tlv()?;
    }
    if tbs_cur.peek_tag() == Some(0xA3) {
        let exts_wrap = tbs_cur.next_tlv()?;
        let mut ec = DerCursor::new(exts_wrap.value);
        let exts_seq = ec.expect_tag(TAG_SEQUENCE)?;
        ec.ensure_empty()?;
        let mut e_cur = DerCursor::new(exts_seq.value);
        let mut ext_count = 0usize;
        while !e_cur.is_empty() {
            ext_count += 1;
            if ext_count > 32 {
                return Err(TpmError::BoundedLimit("X.509 too many extensions"));
            }
            let ext = e_cur.expect_tag(TAG_SEQUENCE)?;
            let mut x_cur = DerCursor::new(ext.value);
            let _ = x_cur.expect_tag(TAG_OID)?;
            if x_cur.peek_tag() == Some(TAG_BOOLEAN) {
                let b = x_cur.next_tlv()?;
                if b.value.len() != 1 {
                    return Err(TpmError::Framing("X.509 extension critical BOOLEAN invalid"));
                }
            }
            let _ = x_cur.expect_tag(TAG_OCTET_STRING)?;
            x_cur.ensure_empty()?;
        }
    }
    tbs_cur.ensure_empty()?;

    Ok(ParsedX509Cert {
        der: der.to_vec(),
        sha256: sha256(der),
        tbs_der: tbs.tlv.to_vec(),
        issuer_der: issuer.tlv.to_vec(),
        subject_der: subject.tlv.to_vec(),
        serial_der: serial.tlv.to_vec(),
        spki_der: spki.tlv.to_vec(),
        sig_alg_oid: outer_alg_oid.value.to_vec(),
        signature_bits: sig_bits.value[1..].to_vec(),
        key_kind,
        common_name,
    })
}

impl ParsedX509Cert {
    pub fn verify_signature_p256(&self, issuer_spki_der: &[u8]) -> Result<()> {
        if self.sig_alg_oid != OID_ECDSA_WITH_SHA256 {
            return Err(TpmError::Crypto("certificate signatureAlgorithm is not ecdsa-with-SHA256"));
        }
        let vk = VerifyingKey::from_public_key_der(issuer_spki_der)
            .map_err(|_| TpmError::Crypto("invalid P-256 issuer SPKI"))?;
        let sig = Signature::from_der(&self.signature_bits)
            .map_err(|_| TpmError::Crypto("invalid DER ECDSA signature in X.509 cert"))?;
        vk.verify(&self.tbs_der, &sig)
            .map_err(|_| TpmError::Crypto("X.509 certificate signature verification failed"))
    }

    pub fn verify_self_signed_p256(&self) -> Result<()> {
        if self.issuer_der != self.subject_der {
            return Err(TpmError::Crypto("certificate is not self-signed (issuer != subject)"));
        }
        self.verify_signature_p256(&self.spki_der)
    }

    pub fn verifying_key_p256(&self) -> Result<VerifyingKey> {
        if self.key_kind != CertPublicKeyKind::EcP256 {
            return Err(TpmError::Crypto("certificate public key is not EC P-256"));
        }
        VerifyingKey::from_public_key_der(&self.spki_der)
            .map_err(|_| TpmError::Crypto("invalid P-256 SPKI"))
    }
}

/// Generate a valid DER-encoded X.509 v3 P-256 certificate signed by `sk`.
pub fn generate_p256_cert_der(
    sk: &SigningKey,
    common_name: &str,
    serial: &[u8],
    is_ca: bool,
    not_before_utc: &str,
    not_after_utc: &str,
) -> Result<Vec<u8>> {
    if common_name.is_empty()
        || common_name.len() > 64
        || common_name.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(TpmError::InvalidArg("invalid X.509 common name"));
    }
    if not_before_utc.len() != 13
        || !not_before_utc.ends_with('Z')
        || !not_before_utc.as_bytes()[..12].iter().all(u8::is_ascii_digit)
        || not_after_utc.len() != 13
        || !not_after_utc.ends_with('Z')
        || !not_after_utc.as_bytes()[..12].iter().all(u8::is_ascii_digit)
    {
        return Err(TpmError::InvalidArg("invalid X.509 UTCTime"));
    }

    let version = der_tlv(0xA0, &der_tlv(TAG_INTEGER, &[2]));
    let serial_der = der_integer_positive(serial)?;
    let sig_alg = der_sequence(&[der_oid(OID_ECDSA_WITH_SHA256)]);
    let cn_atv = der_sequence(&[
        der_oid(OID_COMMON_NAME),
        der_tlv(TAG_UTF8_STRING, common_name.as_bytes()),
    ]);
    let name = der_sequence(&[der_tlv(TAG_SET, &cn_atv)]);
    let validity = der_sequence(&[
        der_tlv(TAG_UTC_TIME, not_before_utc.as_bytes()),
        der_tlv(TAG_UTC_TIME, not_after_utc.as_bytes()),
    ]);
    let spki = sk
        .verifying_key()
        .to_public_key_der()
        .map_err(|_| TpmError::Crypto("encode P-256 SPKI DER"))?;

    let bc_val = if is_ca {
        der_sequence(&[der_tlv(TAG_BOOLEAN, &[0xFF])])
    } else {
        der_sequence(&[])
    };
    let bc_ext = der_sequence(&[
        der_oid(OID_EXT_BASIC_CONSTRAINTS),
        der_tlv(TAG_BOOLEAN, &[0xFF]),
        der_tlv(TAG_OCTET_STRING, &bc_val),
    ]);

    // KeyUsage BIT STRING: bit 0 = digitalSignature (0x80), bit 5 = keyCertSign (0x04), bit 6 = cRLSign (0x02)
    let ku_bits: Vec<u8> = if is_ca {
        vec![1, 0x06] // 7 bits used (1 unused bit): keyCertSign | cRLSign
    } else {
        vec![7, 0x80] // 1 bit used (7 unused bits): digitalSignature
    };
    let ku_ext = der_sequence(&[
        der_oid(OID_EXT_KEY_USAGE),
        der_tlv(TAG_BOOLEAN, &[0xFF]),
        der_tlv(TAG_OCTET_STRING, &der_tlv(TAG_BIT_STRING, &ku_bits)),
    ]);

    let spki_hash = sha256(spki.as_bytes());
    let ski_ext = der_sequence(&[
        der_oid(OID_EXT_SKI),
        der_tlv(TAG_OCTET_STRING, &der_tlv(TAG_OCTET_STRING, &spki_hash[..20])),
    ]);

    let extensions = der_tlv(0xA3, &der_sequence(&[bc_ext, ku_ext, ski_ext]));
    let tbs = der_sequence(&[
        version,
        serial_der,
        sig_alg.clone(),
        name.clone(),
        validity,
        name,
        spki.as_bytes().to_vec(),
        extensions,
    ]);

    let sig: Signature = sk.sign(&tbs);
    let cert_der = der_sequence(&[tbs, sig_alg, der_bit_string(sig.to_der().as_bytes())]);
    // Self-check that our generated cert passes our strict validator.
    parse_and_validate_x509_der(&cert_der)?;
    Ok(cert_der)
}

// ── EFI_SIGNATURE_LIST ───────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EfiSignatureData {
    pub owner: EfiGuid,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EfiSignatureList {
    pub signature_type: EfiGuid,
    pub signature_header: Vec<u8>,
    pub signatures: Vec<EfiSignatureData>,
}

impl EfiSignatureList {
    pub fn new_x509(owner: EfiGuid, cert_der: &[u8]) -> Result<Self> {
        parse_and_validate_x509_der(cert_der)?;
        Ok(Self {
            signature_type: EFI_CERT_X509_GUID,
            signature_header: Vec::new(),
            signatures: vec![EfiSignatureData {
                owner,
                data: cert_der.to_vec(),
            }],
        })
    }

    pub fn new_sha256(entries: Vec<(EfiGuid, [u8; 32])>) -> Result<Self> {
        if entries.is_empty() || entries.len() > MAX_ESL_ENTRIES {
            return Err(TpmError::BoundedLimit("SHA256 ESL entries empty or over cap"));
        }
        Ok(Self {
            signature_type: EFI_CERT_SHA256_GUID,
            signature_header: Vec::new(),
            signatures: entries
                .into_iter()
                .map(|(owner, h)| EfiSignatureData {
                    owner,
                    data: h.to_vec(),
                })
                .collect(),
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.signatures.is_empty() || self.signatures.len() > MAX_ESL_ENTRIES {
            return Err(TpmError::BoundedLimit("ESL signature count empty or over cap"));
        }
        if self.signature_type == EFI_CERT_X509_GUID && !self.signature_header.is_empty() {
            return Err(TpmError::InvalidArg("X.509 ESL must have empty SignatureHeader"));
        }
        let first_len = self.signatures[0].data.len();
        if first_len == 0 {
            return Err(TpmError::InvalidArg("ESL entry cannot be empty"));
        }
        for sig in &self.signatures {
            if sig.data.len() != first_len {
                return Err(TpmError::InvalidArg("ESL entries in one list must share SignatureSize"));
            }
            if self.signature_type == EFI_CERT_X509_GUID {
                parse_and_validate_x509_der(&sig.data)?;
            } else if self.signature_type == EFI_CERT_SHA256_GUID && sig.data.len() != 32 {
                return Err(TpmError::InvalidArg("SHA256 ESL entry must be 32 bytes"));
            }
        }
        let sig_size = 16usize
            .checked_add(first_len)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(TpmError::BoundedLimit("ESL SignatureSize overflow"))?;
        let header_size = u32::try_from(self.signature_header.len())
            .map_err(|_| TpmError::BoundedLimit("ESL SignatureHeaderSize overflow"))?;
        let entries_bytes = (sig_size as usize)
            .checked_mul(self.signatures.len())
            .ok_or(TpmError::BoundedLimit("ESL entries total overflow"))?;
        let list_size = 28usize
            .checked_add(self.signature_header.len())
            .and_then(|v| v.checked_add(entries_bytes))
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(TpmError::BoundedLimit("ESL SignatureListSize overflow"))?;
        if (list_size as usize) > MAX_ESL_BYTES {
            return Err(TpmError::BoundedLimit("ESL exceeds size cap"));
        }

        let mut out = Vec::with_capacity(list_size as usize);
        out.extend_from_slice(&self.signature_type.0);
        out.extend_from_slice(&list_size.to_le_bytes());
        out.extend_from_slice(&header_size.to_le_bytes());
        out.extend_from_slice(&sig_size.to_le_bytes());
        out.extend_from_slice(&self.signature_header);
        for sig in &self.signatures {
            out.extend_from_slice(&sig.owner.0);
            out.extend_from_slice(&sig.data);
        }
        Ok(out)
    }
}

pub fn encode_esl_lists(lists: &[EfiSignatureList]) -> Result<Vec<u8>> {
    if lists.is_empty() || lists.len() > MAX_ESL_LISTS {
        return Err(TpmError::BoundedLimit("ESL list count empty or over cap"));
    }
    let mut out = Vec::new();
    for list in lists {
        let enc = list.encode()?;
        if out.len().saturating_add(enc.len()) > MAX_ESL_BYTES {
            return Err(TpmError::BoundedLimit("concatenated ESL exceeds 256 KiB cap"));
        }
        out.extend_from_slice(&enc);
    }
    Ok(out)
}

pub fn parse_esl_lists(bytes: &[u8]) -> Result<Vec<EfiSignatureList>> {
    if bytes.is_empty() {
        return Err(TpmError::Framing("empty EFI_SIGNATURE_LIST buffer"));
    }
    if bytes.len() > MAX_ESL_BYTES {
        return Err(TpmError::BoundedLimit("EFI_SIGNATURE_LIST buffer exceeds 256 KiB"));
    }

    let mut pos = 0usize;
    let mut lists = Vec::new();
    let mut total_entries = 0usize;

    while pos < bytes.len() {
        if lists.len() >= MAX_ESL_LISTS {
            return Err(TpmError::BoundedLimit("too many EFI_SIGNATURE_LIST entries"));
        }
        let hdr = bytes
            .get(pos..pos.checked_add(28).ok_or(TpmError::Framing("ESL offset overflow"))?)
            .ok_or(TpmError::Framing("truncated EFI_SIGNATURE_LIST header"))?;
        let signature_type = EfiGuid::from_bytes(&hdr[0..16])?;
        let list_size = usize::try_from(u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]))
            .map_err(|_| TpmError::BoundedLimit("ESL list_size overflow"))?;
        let header_size = usize::try_from(u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]))
            .map_err(|_| TpmError::BoundedLimit("ESL header_size overflow"))?;
        let sig_size = usize::try_from(u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]))
            .map_err(|_| TpmError::BoundedLimit("ESL sig_size overflow"))?;

        let list_end = pos
            .checked_add(list_size)
            .ok_or(TpmError::Framing("ESL list_end overflow"))?;
        if list_end > bytes.len() {
            return Err(TpmError::Framing("ESL SignatureListSize past end of buffer"));
        }
        let body_start = pos
            .checked_add(28)
            .and_then(|v| v.checked_add(header_size))
            .ok_or(TpmError::Framing("ESL header offset overflow"))?;
        if body_start >= list_end {
            return Err(TpmError::Framing("ESL contains no signature entries"));
        }
        if sig_size <= 16 {
            return Err(TpmError::Framing("ESL SignatureSize <= 16"));
        }
        let payload_bytes = list_end - body_start;
        if payload_bytes % sig_size != 0 {
            return Err(TpmError::Framing("ESL payload not divisible by SignatureSize"));
        }
        let count = payload_bytes / sig_size;
        total_entries = total_entries
            .checked_add(count)
            .ok_or(TpmError::BoundedLimit("ESL entry count overflow"))?;
        if total_entries > MAX_ESL_ENTRIES {
            return Err(TpmError::BoundedLimit("ESL total signature count exceeds cap"));
        }

        if signature_type == EFI_CERT_X509_GUID && header_size != 0 {
            return Err(TpmError::Framing("X.509 ESL must have SignatureHeaderSize == 0"));
        }
        if signature_type == EFI_CERT_SHA256_GUID && (header_size != 0 || sig_size != 48) {
            return Err(TpmError::Framing("SHA256 ESL must have header_size=0, sig_size=48"));
        }
        if signature_type != EFI_CERT_X509_GUID && signature_type != EFI_CERT_SHA256_GUID {
            return Err(TpmError::Framing("unsupported ESL SignatureType GUID"));
        }

        let signature_header = bytes[pos + 28..body_start].to_vec();
        let mut signatures = Vec::with_capacity(count);
        for idx in 0..count {
            let entry_off = body_start + idx * sig_size;
            let entry = &bytes[entry_off..entry_off + sig_size];
            let owner = EfiGuid::from_bytes(&entry[..16])?;
            let data = &entry[16..];
            if signature_type == EFI_CERT_X509_GUID {
                parse_and_validate_x509_der(data)?;
            }
            signatures.push(EfiSignatureData {
                owner,
                data: data.to_vec(),
            });
        }
        lists.push(EfiSignatureList {
            signature_type,
            signature_header,
            signatures,
        });
        pos = list_end;
    }

    Ok(lists)
}

// ── Microsoft CA preservation policy (`tpm-boot.md` §6.3) ───────────────────

/// Policy enforcing `tpm-boot.md` §6.3 Microsoft UEFI CA preservation in `db`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MicrosoftCaPolicy {
    /// Production default: requires Microsoft Corporation UEFI CA 2011,
    /// Microsoft UEFI CA 2023, and at least one Windows CA (Windows Production PCA 2011
    /// or Windows UEFI CA 2023).
    Pinned2011And2023,
    /// Stricter production check: requires all 4 Microsoft certificates.
    RequireAllFour,
    /// Explicit fingerprint set for synthetic/VM-gate fixtures (never production default).
    CustomFingerprints {
        uefi_ca_2011: [u8; 32],
        uefi_ca_2023: [u8; 32],
        windows_cas: Vec<[u8; 32]>,
    },
}

impl Default for MicrosoftCaPolicy {
    fn default() -> Self {
        Self::Pinned2011And2023
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbInspection {
    pub x509_cert_sha256s: Vec<[u8; 32]>,
    pub sha256_entries: Vec<[u8; 32]>,
    pub has_ms_uefi_2011: bool,
    pub has_ms_uefi_2023: bool,
    pub has_ms_windows_ca: bool,
    pub atrium_boot_cert_present: Option<bool>,
}

impl MicrosoftCaPolicy {
    pub fn verify_fingerprints(&self, cert_hashes: &[[u8; 32]]) -> Result<(bool, bool, bool)> {
        let has = |target: &[u8; 32]| cert_hashes.iter().any(|h| ct_eq(h, target));
        match self {
            MicrosoftCaPolicy::Pinned2011And2023 => {
                let u11 = has(&MICROSOFT_UEFI_CA_2011_SHA256);
                let u23 = has(&MICROSOFT_UEFI_CA_2023_SHA256);
                let w11 = has(&MICROSOFT_WINDOWS_PCA_2011_SHA256);
                let w23 = has(&WINDOWS_UEFI_CA_2023_SHA256);
                if !u11 {
                    return Err(TpmError::Protocol(
                        "db missing Microsoft Corporation UEFI CA 2011 (tpm-boot.md §6.3)",
                    ));
                }
                if !u23 {
                    return Err(TpmError::Protocol(
                        "db missing Microsoft UEFI CA 2023 (tpm-boot.md §6.3)",
                    ));
                }
                if !(w11 || w23) {
                    return Err(TpmError::Protocol(
                        "db missing Microsoft Windows CA (2011 or 2023, tpm-boot.md §6.3)",
                    ));
                }
                Ok((u11, u23, true))
            }
            MicrosoftCaPolicy::RequireAllFour => {
                let u11 = has(&MICROSOFT_UEFI_CA_2011_SHA256);
                let u23 = has(&MICROSOFT_UEFI_CA_2023_SHA256);
                let w11 = has(&MICROSOFT_WINDOWS_PCA_2011_SHA256);
                let w23 = has(&WINDOWS_UEFI_CA_2023_SHA256);
                if !(u11 && u23 && w11 && w23) {
                    return Err(TpmError::Protocol(
                        "db missing one or more required Microsoft UEFI/Windows 2011/2023 CAs",
                    ));
                }
                Ok((true, true, true))
            }
            MicrosoftCaPolicy::CustomFingerprints {
                uefi_ca_2011,
                uefi_ca_2023,
                windows_cas,
            } => {
                if windows_cas.is_empty() {
                    return Err(TpmError::InvalidArg("custom Microsoft CA policy empty windows_cas"));
                }
                let u11 = has(uefi_ca_2011);
                let u23 = has(uefi_ca_2023);
                let win = windows_cas.iter().any(|w| has(w));
                if !u11 {
                    return Err(TpmError::Protocol(
                        "db missing Microsoft UEFI CA 2011 (tpm-boot.md §6.3)",
                    ));
                }
                if !u23 {
                    return Err(TpmError::Protocol(
                        "db missing Microsoft UEFI CA 2023 (tpm-boot.md §6.3)",
                    ));
                }
                if !win {
                    return Err(TpmError::Protocol(
                        "db missing Microsoft Windows CA (tpm-boot.md §6.3)",
                    ));
                }
                Ok((true, true, true))
            }
        }
    }
}

/// Build a concatenated `EFI_SIGNATURE_LIST` for `db` containing Atrium's `"boot"`
/// X.509 certificate alongside the preserved Microsoft UEFI/Windows CA certificates.
///
/// Fails closed if any certificate is invalid DER or if `policy` rejects the preserved
/// Microsoft CA set.
pub fn build_db_esl(
    atrium_boot_cert_der: &[u8],
    preserved_ms_certs_der: &[&[u8]],
    policy: &MicrosoftCaPolicy,
) -> Result<Vec<u8>> {
    let atrium_parsed = parse_and_validate_x509_der(atrium_boot_cert_der)?;
    if atrium_parsed.key_kind != CertPublicKeyKind::EcP256 {
        return Err(TpmError::Crypto("Atrium boot certificate must use P-256"));
    }

    let mut ms_hashes = Vec::with_capacity(preserved_ms_certs_der.len());
    let mut lists = Vec::with_capacity(1 + preserved_ms_certs_der.len());
    let mut seen = HashSet::new();

    seen.insert(atrium_parsed.sha256);
    lists.push(EfiSignatureList::new_x509(
        ATRIUM_SIGNATURE_OWNER_GUID,
        atrium_boot_cert_der,
    )?);

    for cert in preserved_ms_certs_der {
        let parsed = parse_and_validate_x509_der(cert)?;
        ms_hashes.push(parsed.sha256);
        if seen.insert(parsed.sha256) {
            lists.push(EfiSignatureList::new_x509(
                MICROSOFT_SIGNATURE_OWNER_GUID,
                cert,
            )?);
        }
    }

    policy.verify_fingerprints(&ms_hashes)?;
    encode_esl_lists(&lists)
}

/// Parse and validate a `db` `EFI_SIGNATURE_LIST` buffer, enforcing `policy`
/// Microsoft CA preservation and optionally checking Atrium's `"boot"` cert fingerprint.
pub fn validate_db_esl(
    esl_bytes: &[u8],
    expected_atrium_cert_sha256: Option<&[u8; 32]>,
    policy: &MicrosoftCaPolicy,
) -> Result<DbInspection> {
    let lists = parse_esl_lists(esl_bytes)?;
    let mut x509_hashes = Vec::new();
    let mut sha256_entries = Vec::new();

    for list in &lists {
        if list.signature_type == EFI_CERT_X509_GUID {
            for sig in &list.signatures {
                x509_hashes.push(sha256(&sig.data));
            }
        } else if list.signature_type == EFI_CERT_SHA256_GUID {
            for sig in &list.signatures {
                if let Ok(arr) = <[u8; 32]>::try_from(sig.data.as_slice()) {
                    sha256_entries.push(arr);
                }
            }
        }
    }

    let (has_ms_uefi_2011, has_ms_uefi_2023, has_ms_windows_ca) =
        policy.verify_fingerprints(&x509_hashes)?;
    let atrium_boot_cert_present = expected_atrium_cert_sha256.map(|exp| {
        x509_hashes.iter().any(|h| ct_eq(h, exp))
    });
    if atrium_boot_cert_present == Some(false) {
        return Err(TpmError::Protocol(
            "db EFI_SIGNATURE_LIST does not include expected Atrium boot certificate",
        ));
    }

    Ok(DbInspection {
        x509_cert_sha256s: x509_hashes,
        sha256_entries,
        has_ms_uefi_2011,
        has_ms_uefi_2023,
        has_ms_windows_ca,
        atrium_boot_cert_present,
    })
}

// ── CMS / PKCS#7 SignedData (for EFI_VARIABLE_AUTHENTICATION_2 & PE) ─────────

enum EncapContent {
    /// Standard CMS `[0] EXPLICIT OCTET STRING` (`0x04`): `bytes` is both the
    /// encapsulated payload and the `messageDigest` preimage.
    OctetString(Vec<u8>),
    /// Authenticode / FreeBSD `uefisign(8)` `[0] EXPLICIT SEQUENCE` (`0x30`):
    /// `tlv` is the full `SpcIndirectDataContent` `SEQUENCE` TLV (`0x30 || len || value`),
    /// and `value` is the inner content octets hashed for `messageDigest` (RFC 2315 §9.3 /
    /// OpenSSL `PKCS7_dataDigest` / `uefisign.c`).
    Sequence { tlv: Vec<u8>, value: Vec<u8> },
}

struct ParsedSignedData {
    encap_oid: Vec<u8>,
    encap_content: Option<EncapContent>,
    certs_der: Vec<Vec<u8>>,
    signer_issuer_der: Vec<u8>,
    signer_serial_der: Vec<u8>,
    signed_attrs_set_der: Vec<u8>,
    attr_content_type: Vec<u8>,
    attr_message_digest: Vec<u8>,
    signature_der: Vec<u8>,
}

fn build_cms_signed_data_p256(
    sk: &SigningKey,
    signer_cert_der: &[u8],
    encap_oid: &[u8],
    encap_content: Option<&[u8]>,
    preimage_digest: &[u8; 32],
) -> Result<Vec<u8>> {
    let cert = parse_and_validate_x509_der(signer_cert_der)?;
    let cert_vk = cert.verifying_key_p256()?;
    if cert_vk != *sk.verifying_key() {
        return Err(TpmError::Crypto("signer private key does not match certificate"));
    }

    let attr_ct = der_sequence(&[
        der_oid(OID_ATTR_CONTENT_TYPE),
        der_set(vec![der_oid(encap_oid)]),
    ]);
    let attr_md = der_sequence(&[
        der_oid(OID_ATTR_MESSAGE_DIGEST),
        der_set(vec![der_tlv(TAG_OCTET_STRING, preimage_digest)]),
    ]);

    let mut attrs_sorted = vec![attr_ct, attr_md];
    attrs_sorted.sort();
    let attrs_concat = der_concat(&attrs_sorted);
    let signed_attrs_set = der_tlv(TAG_SET, &attrs_concat);
    let signed_attrs_implicit = der_tlv(0xA0, &attrs_concat);

    let sig: Signature = sk.sign(&signed_attrs_set);
    let sig_der = sig.to_der().as_bytes().to_vec();

    let sha256_alg = der_sequence(&[der_oid(OID_SHA256), der_tlv(TAG_NULL, &[])]);
    let ecdsa_alg = der_sequence(&[der_oid(OID_ECDSA_WITH_SHA256)]);

    let encap_info = match encap_content {
        Some(content) => der_sequence(&[
            der_oid(encap_oid),
            der_tlv(0xA0, &der_tlv(TAG_OCTET_STRING, content)),
        ]),
        None => der_sequence(&[der_oid(encap_oid)]),
    };

    let sid = der_sequence(&[cert.issuer_der, cert.serial_der]);
    let signer_info = der_sequence(&[
        der_tlv(TAG_INTEGER, &[1]),
        sid,
        sha256_alg.clone(),
        signed_attrs_implicit,
        ecdsa_alg,
        der_tlv(TAG_OCTET_STRING, &sig_der),
    ]);

    let certs_ctx = der_tlv(0xA0, signer_cert_der);
    let signed_data = der_sequence(&[
        der_tlv(TAG_INTEGER, &[1]),
        der_set(vec![sha256_alg]),
        encap_info,
        certs_ctx,
        der_set(vec![signer_info]),
    ]);

    let content_info = der_sequence(&[
        der_oid(OID_PKCS7_SIGNED_DATA),
        der_tlv(0xA0, &signed_data),
    ]);
    if content_info.len() > MAX_PKCS7_BYTES {
        return Err(TpmError::BoundedLimit("CMS SignedData exceeds cap"));
    }
    Ok(content_info)
}

fn parse_cms_signed_data(der: &[u8]) -> Result<ParsedSignedData> {
    if der.len() > MAX_PKCS7_BYTES {
        return Err(TpmError::BoundedLimit("PKCS#7 SignedData exceeds 128 KiB cap"));
    }
    let mut top = DerCursor::new(der);
    let ci = top.expect_tag(TAG_SEQUENCE)?;
    top.ensure_empty()?;

    let mut ci_cur = DerCursor::new(ci.value);
    let ct_oid = ci_cur.expect_tag(TAG_OID)?;
    if ct_oid.value != OID_PKCS7_SIGNED_DATA {
        return Err(TpmError::Framing("PKCS#7 ContentInfo is not signedData"));
    }
    let sd_wrap = ci_cur.expect_tag(0xA0)?;
    ci_cur.ensure_empty()?;

    let mut sd_wrap_cur = DerCursor::new(sd_wrap.value);
    let sd = sd_wrap_cur.expect_tag(TAG_SEQUENCE)?;
    sd_wrap_cur.ensure_empty()?;

    let mut sd_cur = DerCursor::new(sd.value);
    let ver = sd_cur.expect_tag(TAG_INTEGER)?;
    if ver.value.len() != 1 || !matches!(ver.value[0], 1 | 3) {
        return Err(TpmError::Framing("CMS SignedData unsupported version"));
    }

    let digest_algs = sd_cur.expect_tag(TAG_SET)?;
    let mut da_cur = DerCursor::new(digest_algs.value);
    let mut has_sha256 = false;
    let mut da_count = 0usize;
    while !da_cur.is_empty() {
        da_count += 1;
        if da_count > 8 {
            return Err(TpmError::BoundedLimit("CMS too many digestAlgorithms"));
        }
        let alg = da_cur.expect_tag(TAG_SEQUENCE)?;
        let mut a_cur = DerCursor::new(alg.value);
        let oid = a_cur.expect_tag(TAG_OID)?;
        if oid.value == OID_SHA256 {
            has_sha256 = true;
        }
    }
    if !has_sha256 {
        return Err(TpmError::Crypto("CMS SignedData missing SHA-256 digestAlgorithm"));
    }

    let encap_seq = sd_cur.expect_tag(TAG_SEQUENCE)?;
    let mut enc_cur = DerCursor::new(encap_seq.value);
    let encap_oid = enc_cur.expect_tag(TAG_OID)?.value.to_vec();
    let encap_content = if enc_cur.peek_tag() == Some(0xA0) {
        let wrap = enc_cur.next_tlv()?;
        let mut wc = DerCursor::new(wrap.value);
        let inner = wc.next_tlv()?;
        wc.ensure_empty()?;
        match inner.tag {
            TAG_OCTET_STRING => Some(EncapContent::OctetString(inner.value.to_vec())),
            TAG_SEQUENCE if encap_oid == OID_SPC_INDIRECT_DATA => Some(EncapContent::Sequence {
                tlv: inner.tlv.to_vec(),
                value: inner.value.to_vec(),
            }),
            _ => {
                return Err(TpmError::Framing(
                    "CMS encapContentInfo has unsupported inner tag",
                ));
            }
        }
    } else {
        None
    };
    enc_cur.ensure_empty()?;

    let mut certs_der = Vec::new();
    if sd_cur.peek_tag() == Some(0xA0) {
        let certs_wrap = sd_cur.next_tlv()?;
        let mut cc = DerCursor::new(certs_wrap.value);
        while !cc.is_empty() {
            if certs_der.len() >= 16 {
                return Err(TpmError::BoundedLimit("CMS too many embedded certificates"));
            }
            let c = cc.expect_tag(TAG_SEQUENCE)?;
            parse_and_validate_x509_der(c.tlv)?;
            certs_der.push(c.tlv.to_vec());
        }
    }
    if sd_cur.peek_tag() == Some(0xA1) {
        let _ = sd_cur.next_tlv()?;
    }

    let signer_infos = sd_cur.expect_tag(TAG_SET)?;
    sd_cur.ensure_empty()?;

    let mut si_cur = DerCursor::new(signer_infos.value);
    let si = si_cur.expect_tag(TAG_SEQUENCE)?;
    if !si_cur.is_empty() {
        return Err(TpmError::Framing("CMS SignerInfos must contain exactly 1 signer"));
    }

    let mut s_cur = DerCursor::new(si.value);
    let si_ver = s_cur.expect_tag(TAG_INTEGER)?;
    if si_ver.value != [1] {
        return Err(TpmError::Framing("CMS SignerInfo version must be 1 (IssuerAndSerialNumber)"));
    }
    let sid = s_cur.expect_tag(TAG_SEQUENCE)?;
    let mut sid_cur = DerCursor::new(sid.value);
    let signer_issuer = sid_cur.expect_tag(TAG_SEQUENCE)?;
    let signer_serial = sid_cur.expect_tag(TAG_INTEGER)?;
    sid_cur.ensure_empty()?;

    let si_dig_alg = s_cur.expect_tag(TAG_SEQUENCE)?;
    let mut sda_cur = DerCursor::new(si_dig_alg.value);
    if sda_cur.expect_tag(TAG_OID)?.value != OID_SHA256 {
        return Err(TpmError::Crypto("CMS SignerInfo digestAlgorithm is not SHA-256"));
    }
    if !sda_cur.is_empty() {
        let param = sda_cur.expect_tag(TAG_NULL)?;
        if !param.value.is_empty() {
            return Err(TpmError::Framing("CMS SignerInfo SHA-256 parameter must be NULL"));
        }
        sda_cur.ensure_empty()?;
    }

    let signed_attrs = s_cur.expect_tag(0xA0)?;
    let signed_attrs_set_der = der_tlv(TAG_SET, signed_attrs.value);
    let mut sa_cur = DerCursor::new(signed_attrs.value);
    let mut attr_ct: Option<Vec<u8>> = None;
    let mut attr_md: Option<Vec<u8>> = None;
    let mut attr_count = 0usize;
    while !sa_cur.is_empty() {
        attr_count += 1;
        if attr_count > 16 {
            return Err(TpmError::BoundedLimit("CMS too many signedAttrs"));
        }
        let attr = sa_cur.expect_tag(TAG_SEQUENCE)?;
        let mut ac = DerCursor::new(attr.value);
        let a_oid = ac.expect_tag(TAG_OID)?;
        let a_set = ac.expect_tag(TAG_SET)?;
        ac.ensure_empty()?;
        let mut vc = DerCursor::new(a_set.value);
        let a_val = vc.next_tlv()?;
        vc.ensure_empty()?;
        if a_oid.value == OID_ATTR_CONTENT_TYPE {
            if attr_ct.is_some() || a_val.tag != TAG_OID {
                return Err(TpmError::Framing("CMS invalid contentType signedAttr"));
            }
            attr_ct = Some(a_val.value.to_vec());
        } else if a_oid.value == OID_ATTR_MESSAGE_DIGEST {
            if attr_md.is_some() || a_val.tag != TAG_OCTET_STRING {
                return Err(TpmError::Framing("CMS invalid messageDigest signedAttr"));
            }
            attr_md = Some(a_val.value.to_vec());
        }
    }

    let sig_alg = s_cur.expect_tag(TAG_SEQUENCE)?;
    let mut sig_alg_cur = DerCursor::new(sig_alg.value);
    let sig_oid = sig_alg_cur.expect_tag(TAG_OID)?;
    if sig_oid.value != OID_ECDSA_WITH_SHA256 && sig_oid.value != OID_EC_PUBLIC_KEY {
        return Err(TpmError::Crypto("CMS signatureAlgorithm is not ECDSA-with-SHA256"));
    }

    let sig_oct = s_cur.expect_tag(TAG_OCTET_STRING)?;
    if !s_cur.is_empty() && s_cur.peek_tag() == Some(0xA1) {
        let _ = s_cur.next_tlv()?;
    }
    s_cur.ensure_empty()?;

    Ok(ParsedSignedData {
        encap_oid,
        encap_content,
        certs_der,
        signer_issuer_der: signer_issuer.tlv.to_vec(),
        signer_serial_der: signer_serial.tlv.to_vec(),
        signed_attrs_set_der,
        attr_content_type: attr_ct.ok_or(TpmError::Framing("CMS missing contentType"))?,
        attr_message_digest: attr_md.ok_or(TpmError::Framing("CMS missing messageDigest"))?,
        signature_der: sig_oct.value.to_vec(),
    })
}

fn verify_cms_p256(
    cms: &ParsedSignedData,
    expected_digest: &[u8; 32],
    trusted_certs_der: &[&[u8]],
) -> Result<[u8; 32]> {
    if cms.attr_content_type != cms.encap_oid {
        return Err(TpmError::Crypto("CMS contentType attribute does not match encapContentInfo"));
    }
    if !ct_eq(&cms.attr_message_digest, expected_digest) {
        return Err(TpmError::Crypto("CMS messageDigest mismatch"));
    }

    let sig = Signature::from_der(&cms.signature_der)
        .map_err(|_| TpmError::Crypto("CMS invalid DER ECDSA signature"))?;

    for cert_der in trusted_certs_der {
        let parsed = parse_and_validate_x509_der(cert_der)?;
        if parsed.issuer_der == cms.signer_issuer_der && parsed.serial_der == cms.signer_serial_der {
            let vk = parsed.verifying_key_p256()?;
            if vk.verify(&cms.signed_attrs_set_der, &sig).is_ok() {
                return Ok(parsed.sha256);
            }
        }
    }

    Err(TpmError::Crypto("CMS signature not verified by any trusted certificate"))
}

// ── EFI_VARIABLE_AUTHENTICATION_2 ────────────────────────────────────────────

fn compute_efi_auth_v2_digest(
    kind: SecureBootVarKind,
    timestamp_bytes: &[u8; 16],
    payload_esl: &[u8],
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(kind.utf16le_name_no_nul());
    h.update(kind.vendor_guid().0);
    h.update(EFI_VAR_ATTR_TIME_AUTH.to_le_bytes());
    h.update(timestamp_bytes);
    h.update(payload_esl);
    h.finalize().into()
}

/// Inspection result of a verified `EFI_VARIABLE_AUTHENTICATION_2` variable bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthVarInspection {
    pub kind: SecureBootVarKind,
    pub timestamp: EfiTime,
    pub signer_cert_sha256: [u8; 32],
    pub lists: Vec<EfiSignatureList>,
    pub db_inspection: Option<DbInspection>,
}

/// Build an `EFI_VARIABLE_AUTHENTICATION_2` variable bundle in Setup Mode (`SetupMode == 1`).
///
/// Enforces:
/// - `setup_mode == SetupMode::Setup` (fails closed otherwise)
/// - bounded X.509 DER & `EFI_SIGNATURE_LIST` sizes
/// - `PK` contains exactly 1 self-signed X.509 cert matching `signer_cert_der`
/// - `db` enforces `ms_policy` (Microsoft UEFI CA 2011 & 2023 + Windows CA preservation)
pub fn build_signed_auth_var_in_setup_mode(
    kind: SecureBootVarKind,
    setup_mode: SetupMode,
    timestamp: EfiTime,
    payload_esl: &[u8],
    signer_sk: &SigningKey,
    signer_cert_der: &[u8],
    ms_policy: &MicrosoftCaPolicy,
) -> Result<Vec<u8>> {
    setup_mode.require_setup()?;
    build_signed_auth_var_inner(kind, timestamp, payload_esl, signer_sk, signer_cert_der, ms_policy)
}

/// Build an `EFI_VARIABLE_AUTHENTICATION_2` variable bundle for an authenticated update
/// (e.g. rotating `KEK` or `db` signed by archived `PK`/`KEK` in User Mode).
pub fn build_signed_auth_var_for_update(
    kind: SecureBootVarKind,
    timestamp: EfiTime,
    payload_esl: &[u8],
    signer_sk: &SigningKey,
    signer_cert_der: &[u8],
    ms_policy: &MicrosoftCaPolicy,
) -> Result<Vec<u8>> {
    build_signed_auth_var_inner(kind, timestamp, payload_esl, signer_sk, signer_cert_der, ms_policy)
}

fn build_signed_auth_var_inner(
    kind: SecureBootVarKind,
    timestamp: EfiTime,
    payload_esl: &[u8],
    signer_sk: &SigningKey,
    signer_cert_der: &[u8],
    ms_policy: &MicrosoftCaPolicy,
) -> Result<Vec<u8>> {
    let lists = parse_esl_lists(payload_esl)?;
    let signer_parsed = parse_and_validate_x509_der(signer_cert_der)?;
    if kind == SecureBootVarKind::Pk {
        if lists.len() != 1
            || lists[0].signature_type != EFI_CERT_X509_GUID
            || lists[0].signatures.len() != 1
        {
            return Err(TpmError::InvalidArg("PK variable must contain exactly one X.509 certificate"));
        }
        if sha256(&lists[0].signatures[0].data) != signer_parsed.sha256 {
            return Err(TpmError::Crypto("PK payload certificate must match self-signing PK certificate"));
        }
    } else if kind == SecureBootVarKind::Db {
        validate_db_esl(payload_esl, None, ms_policy)?;
    }

    let ts_bytes = timestamp.to_bytes()?;
    let digest = compute_efi_auth_v2_digest(kind, &ts_bytes, payload_esl);
    let pkcs7 = build_cms_signed_data_p256(
        signer_sk,
        signer_cert_der,
        OID_PKCS7_DATA,
        None,
        &digest,
    )?;

    let dw_len = 24usize
        .checked_add(pkcs7.len())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(TpmError::BoundedLimit("WIN_CERTIFICATE dwLength overflow"))?;
    let total = 16usize
        .checked_add(dw_len as usize)
        .and_then(|v| v.checked_add(payload_esl.len()))
        .ok_or(TpmError::BoundedLimit("AUTH_2 bundle size overflow"))?;
    if total > MAX_AUTH_VAR_BYTES {
        return Err(TpmError::BoundedLimit("AUTH_2 bundle exceeds 512 KiB cap"));
    }

    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&ts_bytes);
    out.extend_from_slice(&dw_len.to_le_bytes());
    out.extend_from_slice(&WIN_CERT_REVISION_2_0.to_le_bytes());
    out.extend_from_slice(&WIN_CERT_TYPE_EFI_GUID.to_le_bytes());
    out.extend_from_slice(&EFI_CERT_TYPE_PKCS7_GUID.0);
    out.extend_from_slice(&pkcs7);
    out.extend_from_slice(payload_esl);
    Ok(out)
}

/// Parse, inspect, and cryptographically verify an `EFI_VARIABLE_AUTHENTICATION_2` variable bundle.
pub fn inspect_and_verify_auth_var(
    kind: SecureBootVarKind,
    auth_var_bytes: &[u8],
    trusted_signer_certs_der: &[&[u8]],
    ms_policy: &MicrosoftCaPolicy,
) -> Result<AuthVarInspection> {
    if auth_var_bytes.len() > MAX_AUTH_VAR_BYTES {
        return Err(TpmError::BoundedLimit("EFI_VARIABLE_AUTHENTICATION_2 exceeds 512 KiB cap"));
    }
    if auth_var_bytes.len() < 16 + 24 + 1 {
        return Err(TpmError::Framing("EFI_VARIABLE_AUTHENTICATION_2 truncated"));
    }
    let ts_bytes: [u8; 16] = auth_var_bytes[0..16]
        .try_into()
        .map_err(|_| TpmError::Framing("EFI_TIME slice"))?;
    let timestamp = EfiTime::from_bytes(&ts_bytes)?;

    let dw_len = usize::try_from(u32::from_le_bytes([
        auth_var_bytes[16],
        auth_var_bytes[17],
        auth_var_bytes[18],
        auth_var_bytes[19],
    ]))
    .map_err(|_| TpmError::BoundedLimit("dwLength overflow"))?;
    let rev = u16::from_le_bytes([auth_var_bytes[20], auth_var_bytes[21]]);
    let cert_type_hdr = u16::from_le_bytes([auth_var_bytes[22], auth_var_bytes[23]]);
    if rev != WIN_CERT_REVISION_2_0 || cert_type_hdr != WIN_CERT_TYPE_EFI_GUID {
        return Err(TpmError::Framing("unexpected WIN_CERTIFICATE revision/type"));
    }
    if dw_len < 24 || dw_len > MAX_PKCS7_BYTES + 24 {
        return Err(TpmError::BoundedLimit("WIN_CERTIFICATE dwLength out of bounds"));
    }
    let cert_guid = EfiGuid::from_bytes(&auth_var_bytes[24..40])?;
    if cert_guid != EFI_CERT_TYPE_PKCS7_GUID {
        return Err(TpmError::Framing("AuthInfo CertType is not EFI_CERT_TYPE_PKCS7_GUID"));
    }

    let payload_off = 16usize
        .checked_add(dw_len)
        .ok_or(TpmError::Framing("AUTH_2 payload offset overflow"))?;
    let pkcs7_bytes = auth_var_bytes
        .get(40..payload_off)
        .ok_or(TpmError::Framing("AUTH_2 PKCS#7 slice truncated"))?;
    let payload_esl = auth_var_bytes
        .get(payload_off..)
        .ok_or(TpmError::Framing("AUTH_2 payload missing"))?;

    let lists = parse_esl_lists(payload_esl)?;
    let db_inspection = if kind == SecureBootVarKind::Db {
        Some(validate_db_esl(payload_esl, None, ms_policy)?)
    } else {
        None
    };

    let expected_digest = compute_efi_auth_v2_digest(kind, &ts_bytes, payload_esl);
    let cms = parse_cms_signed_data(pkcs7_bytes)?;
    if cms.encap_oid != OID_PKCS7_DATA || cms.encap_content.is_some() {
        return Err(TpmError::Framing("AUTH_2 CMS must be detached id-data"));
    }

    let pk_self_storage: Vec<u8>;
    let mut effective_signers: Vec<&[u8]> = trusted_signer_certs_der.to_vec();
    if effective_signers.is_empty() && kind == SecureBootVarKind::Pk {
        if lists.len() == 1
            && lists[0].signature_type == EFI_CERT_X509_GUID
            && lists[0].signatures.len() == 1
        {
            pk_self_storage = lists[0].signatures[0].data.clone();
            effective_signers.push(&pk_self_storage);
        }
    }
    if effective_signers.is_empty() {
        return Err(TpmError::InvalidArg("no trusted signer certificates provided"));
    }

    let signer_cert_sha256 = verify_cms_p256(&cms, &expected_digest, &effective_signers)?;
    if !cms.certs_der.is_empty() && !cms.certs_der.iter().any(|c| ct_eq(&sha256(c), &signer_cert_sha256)) {
        return Err(TpmError::Crypto("CMS embedded cert does not match verified trusted signer"));
    }

    Ok(AuthVarInspection {
        kind,
        timestamp,
        signer_cert_sha256,
        lists,
        db_inspection,
    })
}

/// Convenience helper: generate a complete Setup Mode Secure Boot bundle (`PK`, `KEK`, `db`).
pub struct SetupModeBundle {
    pub pk_auth_var: Vec<u8>,
    pub kek_auth_var: Vec<u8>,
    pub db_auth_var: Vec<u8>,
    pub pk_cert_der: Vec<u8>,
    pub kek_cert_der: Vec<u8>,
    pub db_esl: Vec<u8>,
}

pub fn build_setup_mode_bundles(
    setup_mode: SetupMode,
    timestamp: EfiTime,
    pk_sk: &SigningKey,
    pk_cert_der: &[u8],
    kek_sk: &SigningKey,
    kek_cert_der: &[u8],
    atrium_boot_cert_der: &[u8],
    preserved_ms_certs_der: &[&[u8]],
    ms_policy: &MicrosoftCaPolicy,
) -> Result<SetupModeBundle> {
    setup_mode.require_setup()?;

    let pk_esl = encode_esl_lists(&[EfiSignatureList::new_x509(
        ATRIUM_SIGNATURE_OWNER_GUID,
        pk_cert_der,
    )?])?;
    let kek_esl = encode_esl_lists(&[EfiSignatureList::new_x509(
        ATRIUM_SIGNATURE_OWNER_GUID,
        kek_cert_der,
    )?])?;
    let db_esl = build_db_esl(atrium_boot_cert_der, preserved_ms_certs_der, ms_policy)?;

    // In UEFI Setup Mode, PK is self-signed, KEK is signed by PK, and db is signed by KEK (or PK).
    let db_auth_var = build_signed_auth_var_in_setup_mode(
        SecureBootVarKind::Db,
        setup_mode,
        timestamp,
        &db_esl,
        kek_sk,
        kek_cert_der,
        ms_policy,
    )?;
    let kek_auth_var = build_signed_auth_var_in_setup_mode(
        SecureBootVarKind::Kek,
        setup_mode,
        timestamp,
        &kek_esl,
        pk_sk,
        pk_cert_der,
        ms_policy,
    )?;
    let pk_auth_var = build_signed_auth_var_in_setup_mode(
        SecureBootVarKind::Pk,
        setup_mode,
        timestamp,
        &pk_esl,
        pk_sk,
        pk_cert_der,
        ms_policy,
    )?;

    Ok(SetupModeBundle {
        pk_auth_var,
        kek_auth_var,
        db_auth_var,
        pk_cert_der: pk_cert_der.to_vec(),
        kek_cert_der: kek_cert_der.to_vec(),
        db_esl,
    })
}

// ── PE/COFF Authenticode digest & P-256 verification ─────────────────────────

#[derive(Clone, Debug)]
struct PeLayout {
    checksum_off: usize,
    cert_dir_off: Option<usize>,
    size_of_headers: usize,
    cert_table_off: usize,
    cert_table_size: usize,
    sections: Vec<(usize, usize)>,
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16> {
    let b = buf
        .get(off..off.checked_add(2).ok_or(TpmError::Framing("u16 offset overflow"))?)
        .ok_or(TpmError::Framing("PE u16 out of bounds"))?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32> {
    let b = buf
        .get(off..off.checked_add(4).ok_or(TpmError::Framing("u32 offset overflow"))?)
        .ok_or(TpmError::Framing("PE u32 out of bounds"))?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn parse_pe_layout(image: &[u8]) -> Result<PeLayout> {
    if image.len() > MAX_PE_IMAGE_BYTES {
        return Err(TpmError::BoundedLimit("PE image exceeds 64 MiB cap"));
    }
    if image.len() < 64 {
        return Err(TpmError::Framing("PE image shorter than DOS header"));
    }
    if image.get(0..2) != Some(b"MZ") {
        return Err(TpmError::Framing("PE missing MZ magic"));
    }

    let pe_off = usize::try_from(read_u32_le(image, 0x3C)?)
        .map_err(|_| TpmError::BoundedLimit("PE e_lfanew overflow"))?;
    if pe_off < 0x40 {
        return Err(TpmError::Framing("PE e_lfanew overlaps DOS header"));
    }
    let coff_off = pe_off
        .checked_add(4)
        .ok_or(TpmError::Framing("PE offset overflow"))?;
    if image.get(pe_off..coff_off) != Some(b"PE\0\0") {
        return Err(TpmError::Framing("PE missing PE\\0\\0 signature"));
    }

    let opt_off = coff_off
        .checked_add(20)
        .ok_or(TpmError::Framing("COFF offset overflow"))?;
    if opt_off > image.len() {
        return Err(TpmError::Framing("COFF header truncated"));
    }
    let num_sections = usize::from(read_u16_le(image, coff_off + 2)?);
    if num_sections == 0 || num_sections > MAX_PE_SECTIONS {
        return Err(TpmError::BoundedLimit("PE NumberOfSections out of bounds"));
    }
    let size_of_opt = usize::from(read_u16_le(image, coff_off + 16)?);
    let sec_table_off = opt_off
        .checked_add(size_of_opt)
        .ok_or(TpmError::Framing("PE OptionalHeader overflow"))?;
    if sec_table_off > image.len() {
        return Err(TpmError::Framing("PE OptionalHeader truncated"));
    }

    let magic = read_u16_le(image, opt_off)?;
    let (min_opt_before_dd, num_rva_off, dd_off) = match magic {
        0x010B => (96usize, opt_off + 92, opt_off + 96),  // PE32
        0x020B => (112usize, opt_off + 108, opt_off + 112), // PE32+
        _ => return Err(TpmError::Framing("PE OptionalHeader unknown magic")),
    };
    if size_of_opt < min_opt_before_dd {
        return Err(TpmError::Framing("PE OptionalHeader smaller than standard fields"));
    }

    let checksum_off = opt_off
        .checked_add(64)
        .ok_or(TpmError::Framing("PE checksum offset overflow"))?;
    let size_of_headers = usize::try_from(read_u32_le(image, opt_off + 60)?)
        .map_err(|_| TpmError::BoundedLimit("PE SizeOfHeaders overflow"))?;

    let num_rva = usize::try_from(read_u32_le(image, num_rva_off)?)
        .map_err(|_| TpmError::BoundedLimit("PE NumberOfRvaAndSizes overflow"))?;
    if num_rva > 16 {
        return Err(TpmError::BoundedLimit("PE NumberOfRvaAndSizes > 16"));
    }
    let dd_bytes = num_rva
        .checked_mul(8)
        .ok_or(TpmError::Framing("PE DataDirectory size overflow"))?;
    let dd_end = min_opt_before_dd
        .checked_add(dd_bytes)
        .ok_or(TpmError::Framing("PE DataDirectory end overflow"))?;
    if dd_end > size_of_opt {
        return Err(TpmError::Framing("PE DataDirectory exceeds SizeOfOptionalHeader"));
    }

    let (cert_dir_off, cert_table_off, cert_table_size) = if num_rva > 4 {
        let entry_off = dd_off + 4 * 8;
        let off = usize::try_from(read_u32_le(image, entry_off)?)
            .map_err(|_| TpmError::BoundedLimit("PE cert table offset overflow"))?;
        let sz = usize::try_from(read_u32_le(image, entry_off + 4)?)
            .map_err(|_| TpmError::BoundedLimit("PE cert table size overflow"))?;
        (Some(entry_off), off, sz)
    } else {
        (None, 0, 0)
    };

    let sec_table_bytes = num_sections
        .checked_mul(40)
        .ok_or(TpmError::Framing("PE section table size overflow"))?;
    let sec_table_end = sec_table_off
        .checked_add(sec_table_bytes)
        .ok_or(TpmError::Framing("PE section table end overflow"))?;
    if sec_table_end > image.len() {
        return Err(TpmError::Framing("PE section table truncated"));
    }
    if size_of_headers < sec_table_end || size_of_headers > image.len() {
        return Err(TpmError::Framing("PE SizeOfHeaders invalid relative to section table"));
    }

    let mut sections = Vec::with_capacity(num_sections);
    for i in 0..num_sections {
        let s_off = sec_table_off + i * 40;
        let raw_size = usize::try_from(read_u32_le(image, s_off + 16)?)
            .map_err(|_| TpmError::BoundedLimit("PE section SizeOfRawData overflow"))?;
        let raw_ptr = usize::try_from(read_u32_le(image, s_off + 20)?)
            .map_err(|_| TpmError::BoundedLimit("PE section PointerToRawData overflow"))?;
        if raw_size > 0 {
            let raw_end = raw_ptr
                .checked_add(raw_size)
                .ok_or(TpmError::Framing("PE section end overflow"))?;
            if raw_ptr < size_of_headers || raw_end > image.len() {
                return Err(TpmError::Framing("PE section raw data out of image bounds"));
            }
            sections.push((raw_ptr, raw_size));
        }
    }
    sections.sort_by_key(|&(ptr, _)| ptr);
    for pair in sections.windows(2) {
        let end0 = pair[0].0 + pair[0].1;
        if end0 > pair[1].0 {
            return Err(TpmError::Framing("PE sections overlap on disk"));
        }
    }

    if cert_table_size > 0 {
        let cert_end = cert_table_off
            .checked_add(cert_table_size)
            .ok_or(TpmError::Framing("PE cert table end overflow"))?;
        if cert_table_off < size_of_headers || cert_end > image.len() {
            return Err(TpmError::Framing("PE cert table out of bounds"));
        }
        if cert_end != image.len() {
            return Err(TpmError::Framing("PE cert table must sit at end of image"));
        }
        if let Some(&(last_ptr, last_sz)) = sections.last() {
            if last_ptr + last_sz > cert_table_off {
                return Err(TpmError::Framing("PE cert table overlaps section data"));
            }
        }
    } else if cert_table_off != 0 {
        return Err(TpmError::Framing("PE non-zero cert offset with zero size"));
    }

    Ok(PeLayout {
        checksum_off,
        cert_dir_off,
        size_of_headers,
        cert_table_off,
        cert_table_size,
        sections,
    })
}

/// Compute the Microsoft PE/COFF Authenticode SHA-256 digest (`pe_authenticode_sha256`).
///
/// Excludes `OptionalHeader.CheckSum`, `DataDirectory[SECURITY]`, and the trailing
/// `Certificate Table`, hashing headers and raw sections in ascending file-offset order
/// with strict bounds and overflow checks.
pub fn pe_authenticode_sha256(image: &[u8]) -> Result<[u8; 32]> {
    let layout = parse_pe_layout(image)?;
    let mut h = Sha256::new();

    h.update(
        image
            .get(..layout.checksum_off)
            .ok_or(TpmError::Framing("PE header prefix out of bounds"))?,
    );
    let after_cksum = layout
        .checksum_off
        .checked_add(4)
        .ok_or(TpmError::Framing("PE checksum end overflow"))?;
    if let Some(cd_off) = layout.cert_dir_off {
        let cd_end = cd_off
            .checked_add(8)
            .ok_or(TpmError::Framing("PE cert dir end overflow"))?;
        if cd_off < after_cksum || cd_end > layout.size_of_headers {
            return Err(TpmError::Framing("PE Certificate DataDirectory outside headers"));
        }
        h.update(
            image
                .get(after_cksum..cd_off)
                .ok_or(TpmError::Framing("PE header mid out of bounds"))?,
        );
        h.update(
            image
                .get(cd_end..layout.size_of_headers)
                .ok_or(TpmError::Framing("PE header tail out of bounds"))?,
        );
    } else {
        h.update(
            image
                .get(after_cksum..layout.size_of_headers)
                .ok_or(TpmError::Framing("PE header tail out of bounds"))?,
        );
    }

    let mut hashed_bytes = layout.size_of_headers;
    for &(ptr, sz) in &layout.sections {
        let end = ptr
            .checked_add(sz)
            .ok_or(TpmError::Framing("PE section end overflow"))?;
        h.update(
            image
                .get(ptr..end)
                .ok_or(TpmError::Framing("PE section slice out of bounds"))?,
        );
        hashed_bytes = hashed_bytes
            .checked_add(sz)
            .ok_or(TpmError::Framing("PE hashed_bytes overflow"))?;
    }

    let file_limit = if layout.cert_table_size > 0 {
        layout.cert_table_off
    } else {
        image.len()
    };
    if file_limit > hashed_bytes {
        h.update(
            image
                .get(hashed_bytes..file_limit)
                .ok_or(TpmError::Framing("PE trailing slice out of bounds"))?,
        );
    }

    Ok(h.finalize().into())
}

fn build_spc_indirect_data_sha256(digest: &[u8; 32]) -> Vec<u8> {
    // SpcIndirectDataContent ::= SEQUENCE {
    //   data            SpcAttributeTypeAndOptionalValue,
    //   messageDigest   DigestInfo
    // }
    // SpcPeImageData ::= SEQUENCE { flags BIT STRING (0), file [0] EXPLICIT [0] IMPLICIT "" }
    let flags = der_tlv(TAG_BIT_STRING, &[0x00]);
    let spc_pe_image_data = der_sequence(&[flags]);
    let data = der_sequence(&[der_oid(OID_SPC_PE_IMAGE_DATA), spc_pe_image_data]);
    let sha256_alg = der_sequence(&[der_oid(OID_SHA256), der_tlv(TAG_NULL, &[])]);
    let digest_info = der_sequence(&[sha256_alg, der_tlv(TAG_OCTET_STRING, digest)]);
    der_sequence(&[data, digest_info])
}

fn extract_spc_indirect_sha256(content: &[u8]) -> Result<[u8; 32]> {
    let mut top = DerCursor::new(content);
    let seq = top.expect_tag(TAG_SEQUENCE)?;
    top.ensure_empty()?;

    let mut cur = DerCursor::new(seq.value);
    let data = cur.expect_tag(TAG_SEQUENCE)?;
    let digest_info = cur.expect_tag(TAG_SEQUENCE)?;
    cur.ensure_empty()?;

    let mut d_cur = DerCursor::new(data.value);
    let data_oid = d_cur.expect_tag(TAG_OID)?;
    if data_oid.value != OID_SPC_PE_IMAGE_DATA {
        return Err(TpmError::Framing("Authenticode SpcIndirectData is not PE image data"));
    }
    if !d_cur.is_empty() {
        let _ = d_cur.next_tlv()?;
        d_cur.ensure_empty()?;
    }

    let mut di_cur = DerCursor::new(digest_info.value);
    let alg = di_cur.expect_tag(TAG_SEQUENCE)?;
    let dig = di_cur.expect_tag(TAG_OCTET_STRING)?;
    di_cur.ensure_empty()?;

    let mut a_cur = DerCursor::new(alg.value);
    if a_cur.expect_tag(TAG_OID)?.value != OID_SHA256 {
        return Err(TpmError::Crypto("Authenticode DigestInfo algorithm is not SHA-256"));
    }
    if !a_cur.is_empty() {
        let param = a_cur.expect_tag(TAG_NULL)?;
        if !param.value.is_empty() {
            return Err(TpmError::Framing("Authenticode DigestInfo SHA-256 parameter must be NULL"));
        }
        a_cur.ensure_empty()?;
    }
    let arr: [u8; 32] = dig
        .value
        .try_into()
        .map_err(|_| TpmError::Framing("Authenticode DigestInfo digest must be 32 bytes"))?;
    Ok(arr)
}

fn compute_pe_checksum(buf: &[u8], checksum_off: usize) -> u32 {
    let mut sum: u64 = 0;
    let mut i = 0usize;
    while i + 1 < buf.len() {
        if i == checksum_off || i == checksum_off + 2 {
            i += 2;
            continue;
        }
        let word = u64::from(u16::from_le_bytes([buf[i], buf[i + 1]]));
        sum += word;
        sum = (sum & 0xFFFF) + (sum >> 16);
        i += 2;
    }
    if i < buf.len() {
        sum += u64::from(buf[i]);
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum = (sum & 0xFFFF) + (sum >> 16);
    (sum as u32).wrapping_add(buf.len() as u32)
}

/// Sign an unsigned PE/COFF image with a P-256 `"boot"` key and certificate,
/// embedding a `WIN_CERTIFICATE` PKCS#7 Authenticode signature without GPL `sbsigntools`.
pub fn sign_pe_image_p256(
    image: &[u8],
    sk: &SigningKey,
    cert_der: &[u8],
) -> Result<Vec<u8>> {
    let layout = parse_pe_layout(image)?;
    if layout.cert_table_size != 0 {
        return Err(TpmError::InvalidArg("PE image already contains a Certificate Table"));
    }
    let cd_off = layout.cert_dir_off.ok_or(TpmError::InvalidArg(
        "PE OptionalHeader lacks DataDirectory[SECURITY] slot",
    ))?;

    let pad_before = (8 - (image.len() % 8)) % 8;
    let cert_off = image
        .len()
        .checked_add(pad_before)
        .ok_or(TpmError::BoundedLimit("PE cert_off overflow"))?;
    let mut padded_image = Vec::with_capacity(cert_off);
    padded_image.extend_from_slice(image);
    padded_image.resize(cert_off, 0);

    let pe_digest = pe_authenticode_sha256(&padded_image)?;
    let spc_content = build_spc_indirect_data_sha256(&pe_digest);
    let spc_digest = sha256(&spc_content);
    let pkcs7 = build_cms_signed_data_p256(
        sk,
        cert_der,
        OID_SPC_INDIRECT_DATA,
        Some(&spc_content),
        &spc_digest,
    )?;

    let dw_len = 8usize
        .checked_add(pkcs7.len())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(TpmError::BoundedLimit("WIN_CERTIFICATE dwLength overflow"))?;
    let pad_after = (8 - ((dw_len as usize) % 8)) % 8;
    let cert_table_total = (dw_len as usize)
        .checked_add(pad_after)
        .ok_or(TpmError::BoundedLimit("PE cert_table_total overflow"))?;
    let cert_off_u32 = u32::try_from(cert_off)
        .map_err(|_| TpmError::BoundedLimit("PE cert_off u32 overflow"))?;
    let cert_sz_u32 = u32::try_from(cert_table_total)
        .map_err(|_| TpmError::BoundedLimit("PE cert_sz u32 overflow"))?;

    let mut out = Vec::with_capacity(cert_off + cert_table_total);
    out.extend_from_slice(&padded_image);
    out.extend_from_slice(&dw_len.to_le_bytes());
    out.extend_from_slice(&WIN_CERT_REVISION_2_0.to_le_bytes());
    out.extend_from_slice(&WIN_CERT_TYPE_PKCS_SIGNED_DATA.to_le_bytes());
    out.extend_from_slice(&pkcs7);
    out.resize(cert_off + cert_table_total, 0);

    out[cd_off..cd_off + 4].copy_from_slice(&cert_off_u32.to_le_bytes());
    out[cd_off + 4..cd_off + 8].copy_from_slice(&cert_sz_u32.to_le_bytes());

    let cksum = compute_pe_checksum(&out, layout.checksum_off);
    out[layout.checksum_off..layout.checksum_off + 4].copy_from_slice(&cksum.to_le_bytes());

    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeVerification {
    pub authenticode_sha256: [u8; 32],
    pub signer_cert_sha256: [u8; 32],
}

/// Verify a signed PE/COFF image's Authenticode SHA-256 digest and P-256 signature
/// against `trusted_certs_der` (e.g. Atrium `"boot"` certificate).
pub fn verify_pe_image_p256(
    image: &[u8],
    trusted_certs_der: &[&[u8]],
) -> Result<PeVerification> {
    if trusted_certs_der.is_empty() {
        return Err(TpmError::InvalidArg("no trusted certificates supplied for PE verification"));
    }
    let layout = parse_pe_layout(image)?;
    if layout.cert_table_size < 8 || layout.cert_table_size > MAX_WIN_CERT_BYTES {
        return Err(TpmError::Framing("PE image has no valid Certificate Table"));
    }

    let cert_tbl = image
        .get(layout.cert_table_off..layout.cert_table_off + layout.cert_table_size)
        .ok_or(TpmError::Framing("PE Certificate Table slice out of bounds"))?;
    let dw_len = usize::try_from(u32::from_le_bytes([
        cert_tbl[0],
        cert_tbl[1],
        cert_tbl[2],
        cert_tbl[3],
    ]))
    .map_err(|_| TpmError::BoundedLimit("PE WIN_CERTIFICATE dwLength overflow"))?;
    let rev = u16::from_le_bytes([cert_tbl[4], cert_tbl[5]]);
    let wtype = u16::from_le_bytes([cert_tbl[6], cert_tbl[7]]);
    if rev != WIN_CERT_REVISION_2_0 || wtype != WIN_CERT_TYPE_PKCS_SIGNED_DATA {
        return Err(TpmError::Framing("PE WIN_CERTIFICATE must be v2.0 PKCS_SIGNED_DATA"));
    }
    if dw_len <= 8 || dw_len > cert_tbl.len() {
        return Err(TpmError::Framing("PE WIN_CERTIFICATE dwLength invalid"));
    }
    // Check optional 8-byte alignment trailing bytes don't hide a second cert table entry.
    if cert_tbl.len() - dw_len >= 8 {
        return Err(TpmError::Framing("PE multiple WIN_CERTIFICATE entries unsupported"));
    }

    let pkcs7_bytes = &cert_tbl[8..dw_len];
    let cms = parse_cms_signed_data(pkcs7_bytes)?;
    if cms.encap_oid != OID_SPC_INDIRECT_DATA {
        return Err(TpmError::Framing("PE CMS content is not SPC_INDIRECT_DATA_OBJID"));
    }
    let (spc_tlv, digest_preimage): (&[u8], &[u8]) = match cms.encap_content.as_ref() {
        Some(EncapContent::OctetString(bytes)) => (bytes.as_slice(), bytes.as_slice()),
        Some(EncapContent::Sequence { tlv, value }) => (tlv.as_slice(), value.as_slice()),
        None => return Err(TpmError::Framing("PE CMS missing SpcIndirectDataContent")),
    };
    let embedded_digest = extract_spc_indirect_sha256(spc_tlv)?;
    let actual_digest = pe_authenticode_sha256(image)?;
    if !ct_eq(&embedded_digest, &actual_digest) {
        return Err(TpmError::Crypto("PE Authenticode SHA-256 digest mismatch"));
    }

    let spc_digest = sha256(digest_preimage);
    let signer_cert_sha256 = verify_cms_p256(&cms, &spc_digest, trusted_certs_der)?;

    Ok(PeVerification {
        authenticode_sha256: actual_digest,
        signer_cert_sha256,
    })
}

/// Validate a `db` `EFI_SIGNATURE_LIST` (enforcing Microsoft CA preservation) and
/// verify a signed PE/COFF image against the P-256 certificates inside `db`.
pub fn verify_pe_image_against_db(
    image: &[u8],
    db_esl_bytes: &[u8],
    ms_policy: &MicrosoftCaPolicy,
) -> Result<PeVerification> {
    let _ = validate_db_esl(db_esl_bytes, None, ms_policy)?;
    let lists = parse_esl_lists(db_esl_bytes)?;
    let mut certs: Vec<Vec<u8>> = Vec::new();
    for list in lists {
        if list.signature_type == EFI_CERT_X509_GUID {
            for sig in list.signatures {
                certs.push(sig.data);
            }
        }
    }
    let refs: Vec<&[u8]> = certs.iter().map(Vec::as_slice).collect();
    verify_pe_image_p256(image, &refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_tlv_scanner_rejects_non_minimal_indefinite_and_overflow() {
        assert_eq!(scan_der_tlv_bounds(&[0x04, 0x02, 0xaa, 0xbb], 0).unwrap(), (0x04, 2, 4));
        assert!(scan_der_tlv_bounds(&[0x30, 0x80], 0).is_err());
        assert!(scan_der_tlv_bounds(&[0x30, 0x81, 0x05, 1, 2, 3, 4, 5], 0).is_err());
        assert!(scan_der_tlv_bounds(&[0x30, 0x82, 0x00, 0x80], 0).is_err());
        assert!(scan_der_tlv_bounds(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff], 0).is_err());
    }
}
