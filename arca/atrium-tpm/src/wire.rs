//! Bounded TPM 2.0 wire encoding/decoding, constants, and core structures.
//!
//! Every length, count, and frame size is checked against explicit protocol caps
//! before buffering or decoding. No `unwrap`, `expect`, or unchecked slicing is
//! performed on wire bytes.

use zeroize::Zeroize;

use crate::error::{Result, TpmError};

/// Maximum TPM 2.0 command frame size accepted or emitted (FreeBSD `TPM_BUFSIZE`).
pub const MAX_COMMAND_SIZE: usize = 4096;
/// Maximum TPM 2.0 response frame size accepted from a device or socket.
pub const MAX_RESPONSE_SIZE: usize = 4096;
/// Minimum TPM 2.0 header size (`tag: u16`, `size: u32`, `code: u32`).
pub const HEADER_SIZE: usize = 10;
/// Maximum size of any single `TPM2B_*` buffer decoded from a peer.
pub const MAX_TPM2B_SIZE: usize = 2048;
/// Maximum digest size supported (SHA-512 = 64 bytes).
pub const MAX_DIGEST_SIZE: usize = 64;
/// Maximum number of capability items in one `GetCapability` reply.
pub const MAX_CAP_ITEMS: usize = 128;
/// Maximum number of PCR banks in `TPML_PCR_SELECTION`.
pub const MAX_PCR_BANKS: usize = 8;
/// Maximum PCR bitmap byte length in `TPMS_PCR_SELECTION`.
pub const MAX_PCR_SELECT_BYTES: usize = 8;
/// Maximum digest entries in `TPML_DIGEST`.
pub const MAX_DIGEST_COUNT: usize = 32;
/// Maximum authorization sessions in a single `ST_SESSIONS` frame.
pub const MAX_SESSIONS: usize = 3;

// Structure tags (`TPM_ST`).
pub const TPM_ST_NO_SESSIONS: u16 = 0x8001;
pub const TPM_ST_SESSIONS: u16 = 0x8002;
pub const TPM_ST_CREATION: u16 = 0x8021;
pub const TPM_ST_VERIFIED: u16 = 0x8022;
pub const TPM_ST_HASHCHECK: u16 = 0x8024;

// Command codes (`TPM_CC`).
pub const TPM_CC_NV_INCREMENT: u32 = 0x0000_0134;
pub const TPM_CC_NV_DEFINE_SPACE: u32 = 0x0000_012A;
pub const TPM_CC_CREATE_PRIMARY: u32 = 0x0000_0131;
pub const TPM_CC_NV_READ: u32 = 0x0000_014E;
pub const TPM_CC_CREATE: u32 = 0x0000_0153;
pub const TPM_CC_LOAD: u32 = 0x0000_0157;
pub const TPM_CC_SIGN: u32 = 0x0000_015D;
pub const TPM_CC_UNSEAL: u32 = 0x0000_015E;
pub const TPM_CC_CONTEXT_LOAD: u32 = 0x0000_0161;
pub const TPM_CC_CONTEXT_SAVE: u32 = 0x0000_0162;
pub const TPM_CC_FLUSH_CONTEXT: u32 = 0x0000_0165;
pub const TPM_CC_LOAD_EXTERNAL: u32 = 0x0000_0167;
pub const TPM_CC_POLICY_AUTHORIZE: u32 = 0x0000_016A;
pub const TPM_CC_POLICY_AUTH_VALUE: u32 = 0x0000_016B;
pub const TPM_CC_START_AUTH_SESSION: u32 = 0x0000_0176;
pub const TPM_CC_VERIFY_SIGNATURE: u32 = 0x0000_0177;
pub const TPM_CC_GET_CAPABILITY: u32 = 0x0000_017A;
pub const TPM_CC_GET_RANDOM: u32 = 0x0000_017B;
pub const TPM_CC_PCR_READ: u32 = 0x0000_017E;
pub const TPM_CC_POLICY_PCR: u32 = 0x0000_017F;
pub const TPM_CC_POLICY_GET_DIGEST: u32 = 0x0000_0189;

// Well-known response codes (`TPM_RC`).
pub const TPM_RC_SUCCESS: u32 = 0x0000_0000;
pub const TPM_RC_AUTH_FAIL: u32 = 0x0000_098E; // S1 + 0x0E (BAD_AUTH | S | 1)
pub const TPM_RC_VALUE: u32 = 0x0000_0084;
pub const TPM_RC_RETRY: u32 = 0x0000_0922;
pub const TPM_RC_LOCKOUT: u32 = 0x0000_0921;

// Algorithms (`TPM_ALG_ID`).
pub const TPM_ALG_RSA: u16 = 0x0001;
pub const TPM_ALG_SHA1: u16 = 0x0004;
pub const TPM_ALG_HMAC: u16 = 0x0005;
pub const TPM_ALG_AES: u16 = 0x0006;
pub const TPM_ALG_KEYEDHASH: u16 = 0x0008;
pub const TPM_ALG_SHA256: u16 = 0x000B;
pub const TPM_ALG_SHA384: u16 = 0x000C;
pub const TPM_ALG_SHA512: u16 = 0x000D;
pub const TPM_ALG_NULL: u16 = 0x0010;
pub const TPM_ALG_ECDSA: u16 = 0x0018;
pub const TPM_ALG_ECDH: u16 = 0x0019;
pub const TPM_ALG_KDF1_SP800_56A: u16 = 0x0020;
pub const TPM_ALG_KDF1_SP800_108: u16 = 0x0022;
pub const TPM_ALG_ECC: u16 = 0x0023;
pub const TPM_ALG_SYMCIPHER: u16 = 0x0025;
pub const TPM_ALG_CFB: u16 = 0x0043;

// ECC curves (`TPM_ECC_CURVE`).
pub const TPM_ECC_NIST_P256: u16 = 0x0003;

// Permanent / reserved handles (`TPM_RH` / `TPM_RS`).
pub const TPM_RH_OWNER: u32 = 0x4000_0001;
pub const TPM_RH_NULL: u32 = 0x4000_0007;
pub const TPM_RS_PW: u32 = 0x4000_0009;
pub const TPM_RH_LOCKOUT: u32 = 0x4000_000A;
pub const TPM_RH_ENDORSEMENT: u32 = 0x4000_000B;
pub const TPM_RH_PLATFORM: u32 = 0x4000_000C;

// Session types (`TPM_SE`).
pub const TPM_SE_HMAC: u8 = 0x00;
pub const TPM_SE_POLICY: u8 = 0x01;
pub const TPM_SE_TRIAL: u8 = 0x03;

// Session attributes (`TPMA_SESSION`).
pub const TPMA_SESSION_CONTINUE_SESSION: u8 = 0x01;
pub const TPMA_SESSION_AUDIT_EXCLUSIVE: u8 = 0x02;
pub const TPMA_SESSION_AUDIT_RESET: u8 = 0x04;
pub const TPMA_SESSION_DECRYPT: u8 = 0x20;
pub const TPMA_SESSION_ENCRYPT: u8 = 0x40;
pub const TPMA_SESSION_AUDIT: u8 = 0x80;

// Object attributes (`TPMA_OBJECT`).
pub const TPMA_OBJECT_FIXED_TPM: u32 = 0x0000_0002;
pub const TPMA_OBJECT_ST_CLEAR: u32 = 0x0000_0004;
pub const TPMA_OBJECT_FIXED_PARENT: u32 = 0x0000_0010;
pub const TPMA_OBJECT_SENSITIVE_DATA_ORIGIN: u32 = 0x0000_0020;
pub const TPMA_OBJECT_USER_WITH_AUTH: u32 = 0x0000_0040;
pub const TPMA_OBJECT_ADMIN_WITH_POLICY: u32 = 0x0000_0080;
pub const TPMA_OBJECT_NO_DA: u32 = 0x0000_0400;
pub const TPMA_OBJECT_RESTRICTED: u32 = 0x0001_0000;
pub const TPMA_OBJECT_DECRYPT: u32 = 0x0002_0000;
pub const TPMA_OBJECT_SIGN: u32 = 0x0004_0000;

// NV attributes (`TPMA_NV`).
pub const TPMA_NV_OWNERWRITE: u32 = 0x0000_0002;
pub const TPMA_NV_AUTHWRITE: u32 = 0x0000_0004;
pub const TPMA_NV_POLICYWRITE: u32 = 0x0000_0008;
pub const TPMA_NV_NT_COUNTER: u32 = 0x0000_0010; // TPM_NT_COUNTER = 1 << 4
pub const TPMA_NV_OWNERREAD: u32 = 0x0002_0000;
pub const TPMA_NV_AUTHREAD: u32 = 0x0004_0000;
pub const TPMA_NV_POLICYREAD: u32 = 0x0008_0000;
pub const TPMA_NV_NO_DA: u32 = 0x0200_0000;
pub const TPMA_NV_WRITTEN: u32 = 0x2000_0000;

// Capability constants (`TPM_CAP` and `TPM_PT`).
pub const TPM_CAP_ALGS: u32 = 0x0000_0000;
pub const TPM_CAP_HANDLES: u32 = 0x0000_0001;
pub const TPM_CAP_PCRS: u32 = 0x0000_0005;
pub const TPM_CAP_TPM_PROPERTIES: u32 = 0x0000_0006;

pub const TPM_PT_FIXED: u32 = 0x0000_0100;
pub const TPM_PT_MANUFACTURER: u32 = 0x0000_0105;
pub const TPM_PT_VENDOR_STRING_1: u32 = 0x0000_0106;
pub const TPM_PT_VENDOR_STRING_2: u32 = 0x0000_0107;
pub const TPM_PT_VENDOR_STRING_3: u32 = 0x0000_0108;
pub const TPM_PT_VENDOR_STRING_4: u32 = 0x0000_0109;
pub const TPM_PT_FIRMWARE_VERSION_1: u32 = 0x0000_010B;
pub const TPM_PT_FIRMWARE_VERSION_2: u32 = 0x0000_010C;
pub const TPM_PT_PCR_COUNT: u32 = 0x0000_0112;
pub const TPM_PT_VAR: u32 = 0x0000_0200;
pub const TPM_PT_LOCKOUT_COUNTER: u32 = 0x0000_0202;
pub const TPM_PT_MAX_AUTH_FAIL: u32 = 0x0000_0203;
pub const TPM_PT_LOCKOUT_INTERVAL: u32 = 0x0000_0204;
pub const TPM_PT_LOCKOUT_RECOVERY: u32 = 0x0000_0205;

/// Big-endian bounded wire writer.
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    pub fn u8(&mut self, v: u8) -> Result<()> {
        self.check_cap(1)?;
        self.buf.push(v);
        Ok(())
    }

    pub fn u16(&mut self, v: u16) -> Result<()> {
        self.check_cap(2)?;
        self.buf.extend_from_slice(&v.to_be_bytes());
        Ok(())
    }

    pub fn u32(&mut self, v: u32) -> Result<()> {
        self.check_cap(4)?;
        self.buf.extend_from_slice(&v.to_be_bytes());
        Ok(())
    }

    pub fn u64(&mut self, v: u64) -> Result<()> {
        self.check_cap(8)?;
        self.buf.extend_from_slice(&v.to_be_bytes());
        Ok(())
    }

    pub fn raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.check_cap(bytes.len())?;
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    /// Write a `TPM2B` (`u16` length followed by raw bytes).
    pub fn tpm2b(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > MAX_TPM2B_SIZE {
            return Err(TpmError::BoundedLimit("TPM2B write exceeds cap"));
        }
        let len = u16::try_from(bytes.len())
            .map_err(|_| TpmError::BoundedLimit("TPM2B length overflows u16"))?;
        self.u16(len)?;
        self.raw(bytes)
    }

    /// Write a `u32` byte-count prefix followed by `bytes` (e.g. authorization area).
    pub fn u32_prefixed(&mut self, bytes: &[u8]) -> Result<()> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| TpmError::BoundedLimit("u32-prefixed block overflows u32"))?;
        self.u32(len)?;
        self.raw(bytes)
    }

    fn check_cap(&self, add: usize) -> Result<()> {
        let next = self
            .buf
            .len()
            .checked_add(add)
            .ok_or(TpmError::BoundedLimit("command size overflow"))?;
        if next > MAX_COMMAND_SIZE {
            return Err(TpmError::BoundedLimit("command exceeds MAX_COMMAND_SIZE"));
        }
        Ok(())
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

/// Big-endian bounded wire reader.
pub struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b }
    }

    pub fn remaining(&self) -> usize {
        self.b.len()
    }

    pub fn raw(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.b.len() {
            return Err(TpmError::Framing("unexpected end of TPM response"));
        }
        let (head, tail) = self.b.split_at(n);
        self.b = tail;
        Ok(head)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let slice = self.raw(N)?;
        slice
            .try_into()
            .map_err(|_| TpmError::Framing("array length mismatch"))
    }

    pub fn u8(&mut self) -> Result<u8> {
        let [b] = self.array::<1>()?;
        Ok(b)
    }

    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array::<2>()?))
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.array::<4>()?))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.array::<8>()?))
    }

    /// Read a `TPM2B` (`u16` length + bytes) bounded by `cap`.
    pub fn tpm2b(&mut self, cap: usize) -> Result<Vec<u8>> {
        let n = usize::from(self.u16()?);
        if n > cap {
            return Err(TpmError::BoundedLimit("TPM2B exceeds declared cap"));
        }
        Ok(self.raw(n)?.to_vec())
    }

    /// Read a `TPM2B` slice (`u16` length + bytes) bounded by `cap` without allocating.
    pub fn tpm2b_slice(&mut self, cap: usize) -> Result<&'a [u8]> {
        let n = usize::from(self.u16()?);
        if n > cap {
            return Err(TpmError::BoundedLimit("TPM2B exceeds declared cap"));
        }
        self.raw(n)
    }

    /// Read a `u32` byte-count prefixed slice bounded by `cap`.
    pub fn u32_prefixed_slice(&mut self, cap: usize) -> Result<&'a [u8]> {
        let raw_len = self.u32()?;
        let n = usize::try_from(raw_len)
            .map_err(|_| TpmError::BoundedLimit("length exceeds usize"))?;
        if n > cap {
            return Err(TpmError::BoundedLimit("u32-prefixed block exceeds cap"));
        }
        self.raw(n)
    }

    pub fn end(&self) -> Result<()> {
        if self.b.is_empty() {
            Ok(())
        } else {
            Err(TpmError::Framing("trailing bytes in TPM response"))
        }
    }
}

/// An authorization entry inside a `TPM_ST_SESSIONS` command header.
#[derive(Clone, Debug)]
pub struct AuthCmd {
    pub session_handle: u32,
    pub nonce: Vec<u8>,
    pub session_attributes: u8,
    pub hmac: Vec<u8>,
}

impl AuthCmd {
    /// Password authorization (`TPM_RS_PW`) with an optional `authValue`.
    pub fn password(auth: &[u8]) -> Self {
        Self {
            session_handle: TPM_RS_PW,
            nonce: Vec::new(),
            session_attributes: TPMA_SESSION_CONTINUE_SESSION,
            hmac: auth.to_vec(),
        }
    }

    pub fn encode(&self, w: &mut Writer) -> Result<()> {
        w.u32(self.session_handle)?;
        w.tpm2b(&self.nonce)?;
        w.u8(self.session_attributes)?;
        w.tpm2b(&self.hmac)?;
        Ok(())
    }
}

/// An authorization acknowledgement parsed from a `TPM_ST_SESSIONS` response.
#[derive(Clone, Debug)]
pub struct AuthResp {
    pub nonce_tpm: Vec<u8>,
    pub session_attributes: u8,
    pub hmac: Vec<u8>,
}

impl AuthResp {
    pub fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let nonce_tpm = r.tpm2b(MAX_DIGEST_SIZE)?;
        let session_attributes = r.u8()?;
        let hmac = r.tpm2b(MAX_DIGEST_SIZE)?;
        Ok(Self {
            nonce_tpm,
            session_attributes,
            hmac,
        })
    }
}

/// Build a full TPM 2.0 command frame (`0x8001` or `0x8002`).
pub fn build_command(
    command_code: u32,
    handles: &[u32],
    sessions: &[AuthCmd],
    params: &[u8],
) -> Result<Vec<u8>> {
    if sessions.len() > MAX_SESSIONS {
        return Err(TpmError::BoundedLimit("too many authorization sessions"));
    }
    let tag = if sessions.is_empty() {
        TPM_ST_NO_SESSIONS
    } else {
        TPM_ST_SESSIONS
    };

    let mut w = Writer::new();
    w.u16(tag)?;
    w.u32(0)?; // commandSize placeholder
    w.u32(command_code)?;
    for &h in handles {
        w.u32(h)?;
    }
    if !sessions.is_empty() {
        let mut auth_w = Writer::new();
        for s in sessions {
            s.encode(&mut auth_w)?;
        }
        w.u32_prefixed(auth_w.as_slice())?;
    }
    w.raw(params)?;

    let mut out = w.into_vec();
    let total = u32::try_from(out.len())
        .map_err(|_| TpmError::BoundedLimit("command frame exceeds u32"))?;
    let size_bytes = total.to_be_bytes();
    let header_size_slot = out
        .get_mut(2..6)
        .ok_or(TpmError::Framing("command header missing size slot"))?;
    header_size_slot.copy_from_slice(&size_bytes);
    Ok(out)
}

/// Parsed response frame returned by a TPM 2.0 device/simulator.
#[derive(Clone, Debug)]
pub struct ParsedResponse {
    pub tag: u16,
    pub response_code: u32,
    pub handles: Vec<u32>,
    pub auth_resps: Vec<AuthResp>,
    pub params: Vec<u8>,
}

/// Validate a raw TPM 2.0 response frame header without allocating, returning
/// `(tag, declared_size, response_code)`.
pub fn validate_response_header(raw: &[u8], expected_handles: usize) -> Result<(u16, usize, u32)> {
    if raw.len() < HEADER_SIZE {
        return Err(TpmError::Framing("response shorter than 10-byte header"));
    }
    if raw.len() > MAX_RESPONSE_SIZE {
        return Err(TpmError::BoundedLimit("response exceeds MAX_RESPONSE_SIZE"));
    }
    if expected_handles > 8 {
        return Err(TpmError::BoundedLimit("expected_handles cap exceeded"));
    }

    let mut r = Reader::new(raw);
    let tag = r.u16()?;
    let declared_size = usize::try_from(r.u32()?)
        .map_err(|_| TpmError::BoundedLimit("declared response size overflows usize"))?;
    let response_code = r.u32()?;

    if declared_size < HEADER_SIZE || declared_size > MAX_RESPONSE_SIZE {
        return Err(TpmError::Framing("declared response size out of bounds"));
    }
    if declared_size != raw.len() {
        return Err(TpmError::Framing(
            "declared response size does not match received byte count",
        ));
    }

    if tag != TPM_ST_NO_SESSIONS && tag != TPM_ST_SESSIONS {
        return Err(TpmError::Framing("unexpected TPM response tag"));
    }

    if response_code != TPM_RC_SUCCESS {
        // Error responses carry no handles, sessions, or parameters.
        if declared_size != HEADER_SIZE {
            return Err(TpmError::Framing("non-zero TPM_RC response has extra bytes"));
        }
        return Err(TpmError::TpmRc(response_code));
    }

    Ok((tag, declared_size, response_code))
}

/// Parse and validate a raw TPM 2.0 response frame, enforcing header bounds,
/// handle count, session area length, and `TPM_RC` error handling.
pub fn parse_response(raw: &[u8], expected_handles: usize) -> Result<ParsedResponse> {
    let (tag, _declared_size, response_code) = validate_response_header(raw, expected_handles)?;
    let mut r = Reader::new(&raw[HEADER_SIZE..]);

    let mut handles = Vec::with_capacity(expected_handles);
    for _ in 0..expected_handles {
        handles.push(r.u32()?);
    }

    let (auth_resps, params) = if tag == TPM_ST_SESSIONS {
        let param_len = usize::try_from(r.u32()?)
            .map_err(|_| TpmError::BoundedLimit("parameterSize overflows usize"))?;
        if param_len > r.remaining() {
            return Err(TpmError::Framing("parameterSize exceeds remaining bytes"));
        }
        let params = r.raw(param_len)?.to_vec();
        let mut auths = Vec::new();
        while r.remaining() > 0 {
            if auths.len() >= MAX_SESSIONS {
                return Err(TpmError::BoundedLimit("too many response sessions"));
            }
            auths.push(AuthResp::decode(&mut r)?);
        }
        r.end()?;
        (auths, params)
    } else {
        let params = r.raw(r.remaining())?.to_vec();
        (Vec::new(), params)
    };

    Ok(ParsedResponse {
        tag,
        response_code,
        handles,
        auth_resps,
        params,
    })
}

/// `TPMS_ECC_POINT` (`x: TPM2B_ECC_PARAMETER`, `y: TPM2B_ECC_PARAMETER`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmsEccPoint {
    pub x: Vec<u8>,
    pub y: Vec<u8>,
}

impl TpmsEccPoint {
    pub fn encode(&self, w: &mut Writer) -> Result<()> {
        w.tpm2b(&self.x)?;
        w.tpm2b(&self.y)
    }

    pub fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let x = r.tpm2b(MAX_DIGEST_SIZE)?;
        let y = r.tpm2b(MAX_DIGEST_SIZE)?;
        Ok(Self { x, y })
    }
}

/// `TPMT_SYM_DEF` / `TPMT_SYM_DEF_OBJECT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SymDef {
    Null,
    AesCfb { key_bits: u16 },
}

impl SymDef {
    pub fn encode(&self, w: &mut Writer) -> Result<()> {
        match *self {
            SymDef::Null => w.u16(TPM_ALG_NULL),
            SymDef::AesCfb { key_bits } => {
                w.u16(TPM_ALG_AES)?;
                w.u16(key_bits)?;
                w.u16(TPM_ALG_CFB)
            }
        }
    }

    pub fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let alg = r.u16()?;
        match alg {
            TPM_ALG_NULL => Ok(SymDef::Null),
            TPM_ALG_AES => {
                let key_bits = r.u16()?;
                let mode = r.u16()?;
                if mode != TPM_ALG_CFB {
                    return Err(TpmError::Framing("unsupported symmetric cipher mode"));
                }
                Ok(SymDef::AesCfb { key_bits })
            }
            _ => Err(TpmError::Framing("unsupported symmetric algorithm")),
        }
    }
}

/// Public key / sealed object metadata (`TPMT_PUBLIC`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmtPublic {
    pub obj_type: u16,
    pub name_alg: u16,
    pub object_attributes: u32,
    pub auth_policy: Vec<u8>,
    pub detail: PublicDetail,
}

/// Type-specific `TPMU_PUBLIC_PARMS` + `TPMU_PUBLIC_ID`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublicDetail {
    Ecc {
        symmetric: SymDef,
        scheme: EccScheme,
        curve_id: u16,
        kdf_scheme: u16,
        unique: TpmsEccPoint,
    },
    KeyedHash {
        scheme: u16,
        hash_alg: u16,
        unique: Vec<u8>,
    },
}

/// `TPMT_ECC_SCHEME`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EccScheme {
    Null,
    Ecdsa { hash_alg: u16 },
}

impl TpmtPublic {
    /// Standard Atrium ECC P-256 Storage Primary Key (SRK) template.
    pub fn srk_p256() -> Self {
        Self {
            obj_type: TPM_ALG_ECC,
            name_alg: TPM_ALG_SHA256,
            object_attributes: TPMA_OBJECT_FIXED_TPM
                | TPMA_OBJECT_FIXED_PARENT
                | TPMA_OBJECT_SENSITIVE_DATA_ORIGIN
                | TPMA_OBJECT_USER_WITH_AUTH
                | TPMA_OBJECT_NO_DA
                | TPMA_OBJECT_RESTRICTED
                | TPMA_OBJECT_DECRYPT,
            auth_policy: Vec::new(),
            detail: PublicDetail::Ecc {
                symmetric: SymDef::AesCfb { key_bits: 128 },
                scheme: EccScheme::Null,
                curve_id: TPM_ECC_NIST_P256,
                kdf_scheme: TPM_ALG_NULL,
                unique: TpmsEccPoint {
                    x: Vec::new(),
                    y: Vec::new(),
                },
            },
        }
    }

    /// Standard Atrium ECC P-256 device-bound signing key template.
    pub fn signing_p256(auth_policy: Vec<u8>, user_with_auth: bool) -> Self {
        let mut attrs = TPMA_OBJECT_FIXED_TPM
            | TPMA_OBJECT_FIXED_PARENT
            | TPMA_OBJECT_SENSITIVE_DATA_ORIGIN
            | TPMA_OBJECT_SIGN;
        if user_with_auth {
            attrs |= TPMA_OBJECT_USER_WITH_AUTH;
        }
        Self {
            obj_type: TPM_ALG_ECC,
            name_alg: TPM_ALG_SHA256,
            object_attributes: attrs,
            auth_policy,
            detail: PublicDetail::Ecc {
                symmetric: SymDef::Null,
                scheme: EccScheme::Ecdsa {
                    hash_alg: TPM_ALG_SHA256,
                },
                curve_id: TPM_ECC_NIST_P256,
                kdf_scheme: TPM_ALG_NULL,
                unique: TpmsEccPoint {
                    x: Vec::new(),
                    y: Vec::new(),
                },
            },
        }
    }

    /// External P-256 ECDSA public verification key (for `LoadExternal`).
    pub fn external_p256_verify(point: TpmsEccPoint) -> Self {
        Self {
            obj_type: TPM_ALG_ECC,
            name_alg: TPM_ALG_SHA256,
            object_attributes: TPMA_OBJECT_USER_WITH_AUTH | TPMA_OBJECT_SIGN,
            auth_policy: Vec::new(),
            detail: PublicDetail::Ecc {
                symmetric: SymDef::Null,
                scheme: EccScheme::Ecdsa {
                    hash_alg: TPM_ALG_SHA256,
                },
                curve_id: TPM_ECC_NIST_P256,
                kdf_scheme: TPM_ALG_NULL,
                unique: point,
            },
        }
    }

    /// Sealed data object template (`TPM_ALG_KEYEDHASH`).
    ///
    /// For user root secret (§4.2): `auth_policy = empty`, `user_with_auth = true`,
    /// `no_da = false` (DA-protected against passcode guessing).
    /// For machine store key (§4.3): `auth_policy = PolicyAuthorize digest`,
    /// `user_with_auth = false` (so `Unseal` requires a policy session), `admin_with_policy = true`.
    pub fn sealed_data(
        auth_policy: Vec<u8>,
        user_with_auth: bool,
        admin_with_policy: bool,
        no_da: bool,
    ) -> Self {
        let mut attrs = TPMA_OBJECT_FIXED_TPM | TPMA_OBJECT_FIXED_PARENT;
        if user_with_auth {
            attrs |= TPMA_OBJECT_USER_WITH_AUTH;
        }
        if admin_with_policy {
            attrs |= TPMA_OBJECT_ADMIN_WITH_POLICY;
        }
        if no_da {
            attrs |= TPMA_OBJECT_NO_DA;
        }
        Self {
            obj_type: TPM_ALG_KEYEDHASH,
            name_alg: TPM_ALG_SHA256,
            object_attributes: attrs,
            auth_policy,
            detail: PublicDetail::KeyedHash {
                scheme: TPM_ALG_NULL,
                hash_alg: TPM_ALG_NULL,
                unique: Vec::new(),
            },
        }
    }

    /// Serialize the inner `TPMT_PUBLIC` body (without the outer `TPM2B` size).
    pub fn encode_body(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.u16(self.obj_type)?;
        w.u16(self.name_alg)?;
        w.u32(self.object_attributes)?;
        w.tpm2b(&self.auth_policy)?;
        match &self.detail {
            PublicDetail::Ecc {
                symmetric,
                scheme,
                curve_id,
                kdf_scheme,
                unique,
            } => {
                symmetric.encode(&mut w)?;
                match *scheme {
                    EccScheme::Null => w.u16(TPM_ALG_NULL)?,
                    EccScheme::Ecdsa { hash_alg } => {
                        w.u16(TPM_ALG_ECDSA)?;
                        w.u16(hash_alg)?;
                    }
                }
                w.u16(*curve_id)?;
                w.u16(*kdf_scheme)?;
                unique.encode(&mut w)?;
            }
            PublicDetail::KeyedHash {
                scheme,
                hash_alg,
                unique,
            } => {
                w.u16(*scheme)?;
                if *scheme != TPM_ALG_NULL {
                    w.u16(*hash_alg)?;
                }
                w.tpm2b(unique)?;
            }
        }
        Ok(w.into_vec())
    }

    /// Serialize as `TPM2B_PUBLIC`.
    pub fn encode_tpm2b(&self, w: &mut Writer) -> Result<()> {
        let body = self.encode_body()?;
        w.tpm2b(&body)
    }

    /// Decode a `TPM2B_PUBLIC` (outer `u16` length + `TPMT_PUBLIC`).
    pub fn decode_tpm2b(r: &mut Reader<'_>) -> Result<Self> {
        let body = r.tpm2b_slice(MAX_TPM2B_SIZE)?;
        let mut inner = Reader::new(body);
        let parsed = Self::decode_body(&mut inner)?;
        inner.end()?;
        Ok(parsed)
    }

    /// Decode the inner `TPMT_PUBLIC` body.
    pub fn decode_body(r: &mut Reader<'_>) -> Result<Self> {
        let obj_type = r.u16()?;
        let name_alg = r.u16()?;
        let object_attributes = r.u32()?;
        let auth_policy = r.tpm2b(MAX_DIGEST_SIZE)?;
        let detail = match obj_type {
            TPM_ALG_ECC => {
                let symmetric = SymDef::decode(r)?;
                let scheme_alg = r.u16()?;
                let scheme = match scheme_alg {
                    TPM_ALG_NULL => EccScheme::Null,
                    TPM_ALG_ECDSA => {
                        let hash_alg = r.u16()?;
                        EccScheme::Ecdsa { hash_alg }
                    }
                    _ => return Err(TpmError::Framing("unsupported ECC scheme in TPMT_PUBLIC")),
                };
                let curve_id = r.u16()?;
                let kdf_scheme = r.u16()?;
                if kdf_scheme != TPM_ALG_NULL {
                    return Err(TpmError::Framing("unsupported KDF scheme in TPMT_PUBLIC"));
                }
                let unique = TpmsEccPoint::decode(r)?;
                PublicDetail::Ecc {
                    symmetric,
                    scheme,
                    curve_id,
                    kdf_scheme,
                    unique,
                }
            }
            TPM_ALG_KEYEDHASH => {
                let scheme = r.u16()?;
                let hash_alg = if scheme == TPM_ALG_NULL {
                    TPM_ALG_NULL
                } else {
                    r.u16()?
                };
                let unique = r.tpm2b(MAX_DIGEST_SIZE)?;
                PublicDetail::KeyedHash {
                    scheme,
                    hash_alg,
                    unique,
                }
            }
            _ => return Err(TpmError::Framing("unsupported TPMT_PUBLIC type")),
        };
        Ok(Self {
            obj_type,
            name_alg,
            object_attributes,
            auth_policy,
            detail,
        })
    }

    /// Extract the ECC public point if this is an `TPM_ALG_ECC` object.
    pub fn ecc_point(&self) -> Option<&TpmsEccPoint> {
        match &self.detail {
            PublicDetail::Ecc { unique, .. } => Some(unique),
            _ => None,
        }
    }
}

/// `TPMS_PCR_SELECTION`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcrSelection {
    pub hash_alg: u16,
    pub bitmap: Vec<u8>,
}

impl PcrSelection {
    /// Construct a 3-byte (24-PCR) selection for the given hash algorithm and PCR indices.
    pub fn from_pcrs(hash_alg: u16, pcrs: &[u8]) -> Result<Self> {
        let mut bitmap = vec![0u8; 3];
        for &pcr in pcrs {
            let idx = usize::from(pcr);
            let byte_idx = idx / 8;
            let bit = idx % 8;
            let slot = bitmap
                .get_mut(byte_idx)
                .ok_or(TpmError::InvalidArg("PCR index >= 24"))?;
            *slot |= 1u8 << bit;
        }
        Ok(Self { hash_alg, bitmap })
    }

    pub fn encode(&self, w: &mut Writer) -> Result<()> {
        let sz = u8::try_from(self.bitmap.len())
            .map_err(|_| TpmError::BoundedLimit("PCR select bitmap overflows u8"))?;
        if self.bitmap.len() > MAX_PCR_SELECT_BYTES {
            return Err(TpmError::BoundedLimit("PCR select bitmap exceeds cap"));
        }
        w.u16(self.hash_alg)?;
        w.u8(sz)?;
        w.raw(&self.bitmap)
    }

    pub fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let hash_alg = r.u16()?;
        let sz = usize::from(r.u8()?);
        if sz > MAX_PCR_SELECT_BYTES {
            return Err(TpmError::BoundedLimit("PCR select bitmap exceeds cap"));
        }
        let bitmap = r.raw(sz)?.to_vec();
        Ok(Self { hash_alg, bitmap })
    }

    /// Return the list of selected PCR indices (0..63).
    pub fn selected_indices(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (byte_i, &b) in self.bitmap.iter().enumerate() {
            let Ok(base) = u8::try_from(byte_i) else {
                break;
            };
            for bit in 0..8u8 {
                if (b & (1u8 << bit)) != 0 {
                    out.push(base.saturating_mul(8).saturating_add(bit));
                }
            }
        }
        out
    }
}

/// Encode `TPML_PCR_SELECTION`.
pub fn encode_pcr_selection_list(list: &[PcrSelection], w: &mut Writer) -> Result<()> {
    if list.len() > MAX_PCR_BANKS {
        return Err(TpmError::BoundedLimit("TPML_PCR_SELECTION exceeds cap"));
    }
    let count = u32::try_from(list.len())
        .map_err(|_| TpmError::BoundedLimit("PCR bank count overflows u32"))?;
    w.u32(count)?;
    for sel in list {
        sel.encode(w)?;
    }
    Ok(())
}

/// Decode `TPML_PCR_SELECTION`.
pub fn decode_pcr_selection_list(r: &mut Reader<'_>) -> Result<Vec<PcrSelection>> {
    let count = usize::try_from(r.u32()?)
        .map_err(|_| TpmError::BoundedLimit("PCR bank count overflows usize"))?;
    if count > MAX_PCR_BANKS {
        return Err(TpmError::BoundedLimit("TPML_PCR_SELECTION exceeds cap"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(PcrSelection::decode(r)?);
    }
    Ok(out)
}

/// `TPMT_TK_VERIFIED` / `TPMT_TK_CREATION` / `TPMT_TK_HASHCHECK`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmTicket {
    pub tag: u16,
    pub hierarchy: u32,
    pub digest: Vec<u8>,
}

impl TpmTicket {
    pub fn empty_verified() -> Self {
        Self {
            tag: TPM_ST_VERIFIED,
            hierarchy: TPM_RH_NULL,
            digest: Vec::new(),
        }
    }

    pub fn hashcheck_null() -> Self {
        Self {
            tag: TPM_ST_HASHCHECK,
            hierarchy: TPM_RH_NULL,
            digest: Vec::new(),
        }
    }

    pub fn encode(&self, w: &mut Writer) -> Result<()> {
        w.u16(self.tag)?;
        w.u32(self.hierarchy)?;
        w.tpm2b(&self.digest)
    }

    pub fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let tag = r.u16()?;
        let hierarchy = r.u32()?;
        let digest = r.tpm2b(MAX_DIGEST_SIZE)?;
        Ok(Self {
            tag,
            hierarchy,
            digest,
        })
    }
}

/// `TPMT_SIGNATURE` (ECDSA).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EcdsaSignature {
    pub hash_alg: u16,
    pub r: Vec<u8>,
    pub s: Vec<u8>,
}

impl EcdsaSignature {
    pub fn encode(&self, w: &mut Writer) -> Result<()> {
        w.u16(TPM_ALG_ECDSA)?;
        w.u16(self.hash_alg)?;
        w.tpm2b(&self.r)?;
        w.tpm2b(&self.s)
    }

    pub fn decode(r_in: &mut Reader<'_>) -> Result<Self> {
        let sig_alg = r_in.u16()?;
        if sig_alg != TPM_ALG_ECDSA {
            return Err(TpmError::Framing("unsupported TPM signature algorithm"));
        }
        let hash_alg = r_in.u16()?;
        let r = r_in.tpm2b(MAX_DIGEST_SIZE)?;
        let s = r_in.tpm2b(MAX_DIGEST_SIZE)?;
        Ok(Self { hash_alg, r, s })
    }
}

/// `TPMS_CONTEXT` saved by `TPM2_ContextSave` and loaded by `TPM2_ContextLoad`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmContext {
    pub sequence: u64,
    pub saved_handle: u32,
    pub hierarchy: u32,
    pub context_blob: Vec<u8>,
}

impl TpmContext {
    pub fn encode(&self, w: &mut Writer) -> Result<()> {
        w.u64(self.sequence)?;
        w.u32(self.saved_handle)?;
        w.u32(self.hierarchy)?;
        w.tpm2b(&self.context_blob)
    }

    pub fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let sequence = r.u64()?;
        let saved_handle = r.u32()?;
        let hierarchy = r.u32()?;
        let context_blob = r.tpm2b(MAX_TPM2B_SIZE)?;
        Ok(Self {
            sequence,
            saved_handle,
            hierarchy,
            context_blob,
        })
    }
}

/// `TPMS_NV_PUBLIC` for NV space definition and Name computation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvPublic {
    pub nv_index: u32,
    pub name_alg: u16,
    pub attributes: u32,
    pub auth_policy: Vec<u8>,
    pub data_size: u16,
}

impl NvPublic {
    pub fn counter(nv_index: u32) -> Self {
        Self {
            nv_index,
            name_alg: TPM_ALG_SHA256,
            attributes: TPMA_NV_OWNERWRITE
                | TPMA_NV_NT_COUNTER
                | TPMA_NV_OWNERREAD
                | TPMA_NV_AUTHREAD
                | TPMA_NV_NO_DA,
            auth_policy: Vec::new(),
            data_size: 8,
        }
    }

    pub fn encode_body(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.u32(self.nv_index)?;
        w.u16(self.name_alg)?;
        w.u32(self.attributes)?;
        w.tpm2b(&self.auth_policy)?;
        w.u16(self.data_size)?;
        Ok(w.into_vec())
    }

    pub fn encode_tpm2b(&self, w: &mut Writer) -> Result<()> {
        let body = self.encode_body()?;
        w.tpm2b(&body)
    }
}

/// Decoded capability data from `TPM2_GetCapability`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapabilityData {
    Algorithms(Vec<(u16, u32)>),
    Handles(Vec<u32>),
    Pcrs(Vec<PcrSelection>),
    TpmProperties(Vec<(u32, u32)>),
    Other(u32),
}

/// Output of `TPM2_CreatePrimary`.
#[derive(Clone, Debug)]
pub struct CreatedPrimary {
    pub handle: u32,
    pub out_public: TpmtPublic,
    pub name: Vec<u8>,
}

/// Output of `TPM2_Create`.
#[derive(Clone, Debug)]
pub struct CreatedObject {
    pub out_private: Vec<u8>,
    pub out_public: TpmtPublic,
}

/// Output of `TPM2_PCR_Read`.
#[derive(Clone, Debug)]
pub struct PcrReadResult {
    pub update_counter: u32,
    pub selections: Vec<PcrSelection>,
    pub digests: Vec<Vec<u8>>,
}

/// Sensitive bytes wrapper zeroized on drop.
#[derive(Clone, Zeroize)]
#[zeroize(drop)]
pub struct SensitiveBytes(pub Vec<u8>);

impl SensitiveBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for SensitiveBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SensitiveBytes([{} bytes])", self.0.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_reader_and_response_header_enforce_bounds() {
        assert!(validate_response_header(&[0u8; 9], 0).is_err());
        let mut frame = [0u8; 12];
        frame[0..2].copy_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
        frame[2..6].copy_from_slice(&12u32.to_be_bytes());
        assert_eq!(validate_response_header(&frame, 0).unwrap(), (TPM_ST_NO_SESSIONS, 12, 0));

        // Non-zero RC with trailing bytes must fail closed.
        frame[6..10].copy_from_slice(&TPM_RC_VALUE.to_be_bytes());
        assert!(validate_response_header(&frame, 0).is_err());

        // Zero-alloc tpm2b_slice & SymDef decode.
        let mut r = Reader::new(&[0x00, 0x03, 1, 2, 3]);
        assert_eq!(r.tpm2b_slice(4).unwrap(), &[1, 2, 3]);
        let mut r2 = Reader::new(&[0x00, 0x03, 1, 2, 3]);
        assert!(r2.tpm2b_slice(2).is_err());
        let mut sr = Reader::new(&[0x00, 0x06, 0x00, 0x80, 0x00, 0x43]);
        assert_eq!(SymDef::decode(&mut sr).unwrap(), SymDef::AesCfb { key_bits: 128 });
    }
}
