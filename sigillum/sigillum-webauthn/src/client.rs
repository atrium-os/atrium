//! The two ceremonies, end to end: checked options and the origin the
//! broker knows in, a `PublicKeyCredential` in WebAuthn L3's JSON forms
//! (`RegistrationResponseJSON`, `AuthenticationResponseJSON`) out.
//!
//! What comes back from `sigillumd` is checked again before the page sees
//! it: the RP ID hash, user presence, user verification when it was
//! required, and that the credential is the one the reply names. A reply
//! that fails a check is `NotAllowedError`, like any other failure the
//! page may not learn more about (§9.4).

use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Serialize;
use sha2::{Digest, Sha256};
use sigillum_cbor::Value;
use sigillum_ctap::authdata::{flags, AuthData};
use sigillum_ctap::cose::{alg, CoseKey};
use sigillum_proto::client::{self as wire, Assert, Attestation, AuthenticatorClass, CeremonyId, Refusal, Register, Reply, Request};
use sigillum_proto::{read_msg, write_msg};

use crate::client_data::{self, client_data_json};
use crate::options::{CreationOptions, RequestOptions, Uv};
use crate::origin::Origin;
use crate::{b64url, DomError};

/// The way to `sigillumd`: one request out, its reply back.
pub trait Transport {
    /// A ceremony id not used before on this transport.
    fn next_ceremony(&mut self) -> CeremonyId;
    fn ask(&mut self, req: &Request) -> io::Result<Reply>;
}

/// `sigillumd`'s client socket.
pub struct Sigillumd {
    stream: UnixStream,
    next: CeremonyId,
    /// The ceremony in flight, for [`Canceller`]; 0 when none.
    current: Arc<AtomicU64>,
}

impl Sigillumd {
    pub fn connect(path: impl AsRef<Path>) -> io::Result<Sigillumd> {
        Ok(Sigillumd::from_stream(UnixStream::connect(path)?))
    }

    pub fn from_stream(stream: UnixStream) -> Sigillumd {
        Sigillumd { stream, next: 1, current: Arc::new(AtomicU64::new(0)) }
    }

    /// A handle that cancels the ceremony in flight from another thread
    /// (the page's `AbortSignal`, or the tab going away).
    pub fn canceller(&self) -> io::Result<Canceller> {
        Ok(Canceller { stream: self.stream.try_clone()?, current: self.current.clone() })
    }
}

impl Transport for Sigillumd {
    fn next_ceremony(&mut self) -> CeremonyId {
        let id = self.next;
        self.next += 1;
        id
    }

    fn ask(&mut self, req: &Request) -> io::Result<Reply> {
        self.current.store(req.ceremony(), Ordering::SeqCst);
        let r = write_msg(&mut self.stream, req, wire::MAX_MESSAGE).and_then(|()| read_msg::<Reply>(&mut self.stream, wire::MAX_MESSAGE));
        self.current.store(0, Ordering::SeqCst);
        r?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "sigillumd closed"))
    }
}

pub struct Canceller {
    stream: UnixStream,
    current: Arc<AtomicU64>,
}

impl Canceller {
    /// Cancel the ceremony in flight, if any. Its `ask` then returns the
    /// daemon's `Refused`, which the page sees as `NotAllowedError`.
    pub fn cancel(&mut self) -> io::Result<()> {
        match self.current.load(Ordering::SeqCst) {
            0 => Ok(()),
            id => write_msg(&mut self.stream, &Request::Cancel { ceremony: id }, wire::MAX_MESSAGE),
        }
    }
}

/// `RegistrationResponseJSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub id: String,
    pub raw_id: String,
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub authenticator_attachment: &'static str,
    pub response: AttestationResponse,
    pub client_extension_results: Empty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttestationResponse {
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: String,
    pub authenticator_data: String,
    pub transports: Vec<&'static str>,
    /// SubjectPublicKeyInfo, DER.
    pub public_key: String,
    pub public_key_algorithm: i64,
    pub attestation_object: String,
}

/// `AuthenticationResponseJSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Authentication {
    pub id: String,
    pub raw_id: String,
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub authenticator_attachment: &'static str,
    pub response: AssertionResponse,
    pub client_extension_results: Empty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssertionResponse {
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_handle: Option<String>,
}

/// `{}`: no client extensions are processed yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Empty {}

impl Registration {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plain data")
    }
}

impl Authentication {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plain data")
    }
}

fn wire_uv(uv: Uv) -> wire::Uv {
    match uv {
        Uv::Required => wire::Uv::Required,
        Uv::Preferred => wire::Uv::Preferred,
        Uv::Discouraged => wire::Uv::Discouraged,
    }
}

fn refusal(r: Refusal) -> DomError {
    match r {
        Refusal::Excluded => DomError::InvalidState,
        // Everything else, including a policy refusal, is NotAllowed: the
        // page learns nothing about why (§9.4).
        _ => DomError::NotAllowed,
    }
}

fn attachment(c: AuthenticatorClass) -> &'static str {
    match c {
        AuthenticatorClass::Platform => "platform",
        _ => "cross-platform",
    }
}

fn transports(c: AuthenticatorClass) -> Vec<&'static str> {
    vec![match c {
        AuthenticatorClass::Platform => "internal",
        AuthenticatorClass::Usb => "usb",
        AuthenticatorClass::Ble => "ble",
        AuthenticatorClass::Nfc => "nfc",
        AuthenticatorClass::Hybrid => "hybrid",
    }]
}

/// Validate the 37-byte authenticator data header (`rpIdHash[32] | flags | signCount[4]`).
pub(crate) fn check_auth_data_header(auth_data: &[u8], want_rp_id_hash: &[u8; 32], uv: Uv) -> Result<(u8, u32), DomError> {
    if auth_data.len() < 37 {
        return Err(DomError::NotAllowed);
    }
    for chunk in 0..4 {
        let off = chunk * 8;
        let a = u64::from_ne_bytes([
            auth_data[off],
            auth_data[off + 1],
            auth_data[off + 2],
            auth_data[off + 3],
            auth_data[off + 4],
            auth_data[off + 5],
            auth_data[off + 6],
            auth_data[off + 7],
        ]);
        let b = u64::from_ne_bytes([
            want_rp_id_hash[off],
            want_rp_id_hash[off + 1],
            want_rp_id_hash[off + 2],
            want_rp_id_hash[off + 3],
            want_rp_id_hash[off + 4],
            want_rp_id_hash[off + 5],
            want_rp_id_hash[off + 6],
            want_rp_id_hash[off + 7],
        ]);
        if a != b {
            return Err(DomError::NotAllowed);
        }
    }
    let fl = auth_data[32];
    if fl & flags::UP == 0 {
        return Err(DomError::NotAllowed);
    }
    if uv == Uv::Required && fl & flags::UV == 0 {
        return Err(DomError::NotAllowed);
    }
    let sign_count = u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
    Ok((fl, sign_count))
}

/// The checks every reply's authenticator data must pass against an expected RP ID hash.
pub(crate) fn check_auth_data_with_hash(auth_data: &[u8], want_rp_id_hash: &[u8; 32], uv: Uv) -> Result<AuthData, DomError> {
    check_auth_data_header(auth_data, want_rp_id_hash, uv)?;
    AuthData::parse(auth_data).map_err(|_| DomError::NotAllowed)
}

/// The checks every reply's authenticator data must pass.
fn check(auth_data: &[u8], rp_id: &str, uv: Uv) -> Result<AuthData, DomError> {
    let want: [u8; 32] = Sha256::digest(rp_id.as_bytes()).into();
    check_auth_data_with_hash(auth_data, &want, uv)
}

/// Fail-closed validation of an assertion reply's header and credential/signature fields.
pub(crate) fn verify_assertion_header_fields(
    auth_data: &[u8],
    want_rp_id_hash: &[u8; 32],
    uv: Uv,
    allow: &[Vec<u8>],
    cred_id: &[u8],
    signature: &[u8],
    user_handle: Option<&[u8]>,
) -> Result<(u8, u32), DomError> {
    let (fl, sign_count) = check_auth_data_header(auth_data, want_rp_id_hash, uv)?;
    if fl & flags::AT != 0 || cred_id.is_empty() || signature.is_empty() {
        return Err(DomError::NotAllowed);
    }
    if !allow.is_empty() && !allow.iter().any(|c| c.as_slice() == cred_id) {
        return Err(DomError::NotAllowed);
    }
    // A discoverable credential (empty allow list) must name its user.
    if allow.is_empty() && user_handle.is_none_or(|h| h.is_empty()) {
        return Err(DomError::NotAllowed);
    }
    Ok((fl, sign_count))
}

/// Fail-closed validation of an assertion reply's fields.
pub(crate) fn verify_assertion_fields(
    auth_data: &[u8],
    want_rp_id_hash: &[u8; 32],
    uv: Uv,
    allow: &[Vec<u8>],
    cred_id: &[u8],
    signature: &[u8],
    user_handle: Option<&[u8]>,
) -> Result<AuthData, DomError> {
    verify_assertion_header_fields(auth_data, want_rp_id_hash, uv, allow, cred_id, signature, user_handle)?;
    let ad = AuthData::parse(auth_data).map_err(|_| DomError::NotAllowed)?;
    if ad.attested.is_some() {
        return Err(DomError::NotAllowed);
    }
    Ok(ad)
}

/// The DER prefix of a P-256 SubjectPublicKeyInfo (id-ecPublicKey,
/// prime256v1), before the 65-byte uncompressed point.
const P256_SPKI: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

fn spki(x: &[u8; 32], y: &[u8; 32]) -> Vec<u8> {
    let mut v = P256_SPKI.to_vec();
    v.push(0x04);
    v.extend_from_slice(x);
    v.extend_from_slice(y);
    v
}

/// `navigator.credentials.create()`. `origin` is the broker's (from the
/// courier), never the page's word; `top_origin` only for a cross-origin
/// frame.
pub fn create(t: &mut impl Transport, origin: &Origin, top_origin: Option<&Origin>, o: &CreationOptions) -> Result<Registration, DomError> {
    let rp_id = origin.rp_id(o.rp_id.as_deref())?;
    let cdj = client_data_json(client_data::Type::Create, &o.challenge, origin, top_origin);
    let ceremony = t.next_ceremony();
    let req = Request::Register(Register {
        ceremony,
        timeout_ms: o.timeout_ms,
        rp_id: rp_id.clone(),
        rp_name: o.rp_name.clone(),
        client_data_hash: client_data::hash(&cdj),
        user_id: o.user_id.clone(),
        user_name: o.user_name.clone(),
        user_display_name: o.user_display_name.clone(),
        exclude: o.exclude.clone(),
        resident_key: o.resident_key,
        uv: wire_uv(o.uv),
        // `direct` needs the user's yes on the sheet (§9.3), not built.
        attestation: Attestation::None,
    });
    let reply = t.ask(&req).map_err(|_| DomError::NotAllowed)?;
    let (cred_id, auth_data, att_obj, class) = match reply {
        Reply::Registered { ceremony: c, cred_id, auth_data, att_obj, authenticator } if c == ceremony => (cred_id, auth_data, att_obj, authenticator),
        Reply::Refused { ceremony: c, reason } if c == ceremony => return Err(refusal(reason)),
        _ => return Err(DomError::NotAllowed),
    };
    let ad = check(&auth_data, &rp_id, o.uv)?;
    let attested = ad.attested.as_ref().ok_or(DomError::NotAllowed)?;
    if attested.cred_id != cred_id {
        return Err(DomError::NotAllowed);
    }
    let CoseKey::P256 { alg: alg::ES256, x, y } = &attested.public_key else { return Err(DomError::NotAllowed) };
    // The attestation object must carry the same authenticator data.
    let obj = sigillum_cbor::decode(&att_obj).map_err(|_| DomError::NotAllowed)?;
    if obj.get_text("authData").and_then(Value::as_bytes) != Some(&auth_data[..]) {
        return Err(DomError::NotAllowed);
    }
    Ok(Registration {
        id: b64url(&cred_id),
        raw_id: b64url(&cred_id),
        ty: "public-key",
        authenticator_attachment: attachment(class),
        response: AttestationResponse {
            client_data_json: b64url(cdj.as_bytes()),
            authenticator_data: b64url(&auth_data),
            transports: transports(class),
            public_key: b64url(&spki(x, y)),
            public_key_algorithm: alg::ES256,
            attestation_object: b64url(&att_obj),
        },
        client_extension_results: Empty {},
    })
}

/// `navigator.credentials.get()`, as [`create`].
pub fn get(t: &mut impl Transport, origin: &Origin, top_origin: Option<&Origin>, o: &RequestOptions) -> Result<Authentication, DomError> {
    let rp_id = origin.rp_id(o.rp_id.as_deref())?;
    let cdj = client_data_json(client_data::Type::Get, &o.challenge, origin, top_origin);
    let ceremony = t.next_ceremony();
    let req = Request::Assert(Assert {
        ceremony,
        timeout_ms: o.timeout_ms,
        rp_id: rp_id.clone(),
        client_data_hash: client_data::hash(&cdj),
        allow: o.allow.clone(),
        uv: wire_uv(o.uv),
    });
    let reply = t.ask(&req).map_err(|_| DomError::NotAllowed)?;
    let (cred_id, auth_data, signature, user_handle, class) = match reply {
        Reply::Asserted { ceremony: c, cred_id, auth_data, signature, user_handle, authenticator } if c == ceremony => {
            (cred_id, auth_data, signature, user_handle, authenticator)
        }
        Reply::Refused { ceremony: c, reason } if c == ceremony => return Err(refusal(reason)),
        _ => return Err(DomError::NotAllowed),
    };
    let want: [u8; 32] = Sha256::digest(rp_id.as_bytes()).into();
    verify_assertion_fields(&auth_data, &want, o.uv, &o.allow, &cred_id, &signature, user_handle.as_deref())?;
    Ok(Authentication {
        id: b64url(&cred_id),
        raw_id: b64url(&cred_id),
        ty: "public-key",
        authenticator_attachment: attachment(class),
        response: AssertionResponse {
            client_data_json: b64url(cdj.as_bytes()),
            authenticator_data: b64url(&auth_data),
            signature: b64url(&signature),
            user_handle: user_handle.filter(|h| !h.is_empty()).map(|h| b64url(&h)),
        },
        client_extension_results: Empty {},
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::RequestOptions;

    struct StubTransport(Reply);
    impl Transport for StubTransport {
        fn next_ceremony(&mut self) -> CeremonyId {
            1
        }
        fn ask(&mut self, _: &Request) -> io::Result<Reply> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn get_rejects_attested_flag_empty_cred_id_and_empty_signature() {
        let origin = Origin::parse("https://example.com").unwrap();
        let req = RequestOptions::from_json(r#"{"challenge":"AQID","rpId":"example.com","userVerification":"preferred"}"#).unwrap();

        let mut ad_at = Sha256::digest(b"example.com").to_vec();
        ad_at.push(flags::UP | flags::AT);
        ad_at.extend_from_slice(&1u32.to_be_bytes());
        ad_at.extend_from_slice(&[0u8; 16]); // aaguid
        ad_at.extend_from_slice(&3u16.to_be_bytes());
        ad_at.extend_from_slice(&[1, 2, 3]); // cred_id
        ad_at.extend_from_slice(&sigillum_cbor::encode(&CoseKey::Ed25519 { x: [7; 32] }.to_value()));

        let mut t1 = StubTransport(Reply::Asserted {
            ceremony: 1,
            cred_id: vec![1, 2, 3],
            auth_data: ad_at,
            signature: vec![1, 2],
            user_handle: Some(vec![9]),
            authenticator: AuthenticatorClass::Usb,
        });
        assert_eq!(get(&mut t1, &origin, None, &req).unwrap_err(), DomError::NotAllowed);

        let mut ad_ok = Sha256::digest(b"example.com").to_vec();
        ad_ok.push(flags::UP);
        ad_ok.extend_from_slice(&1u32.to_be_bytes());

        let mut t2 = StubTransport(Reply::Asserted {
            ceremony: 1,
            cred_id: vec![],
            auth_data: ad_ok.clone(),
            signature: vec![1, 2],
            user_handle: Some(vec![9]),
            authenticator: AuthenticatorClass::Usb,
        });
        assert_eq!(get(&mut t2, &origin, None, &req).unwrap_err(), DomError::NotAllowed);

        let mut t3 = StubTransport(Reply::Asserted {
            ceremony: 1,
            cred_id: vec![1, 2, 3],
            auth_data: ad_ok,
            signature: vec![],
            user_handle: Some(vec![9]),
            authenticator: AuthenticatorClass::Usb,
        });
        assert_eq!(get(&mut t3, &origin, None, &req).unwrap_err(), DomError::NotAllowed);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_auth_data_flags_and_sign_count_validation() {
        let want_hash: [u8; 32] = [0x11; 32];
        let rp_match: bool = kani::any();
        let up: bool = kani::any();
        let uv_bit: bool = kani::any();
        let sign_count: u32 = kani::any();
        let uv_req = match kani::any::<u8>() % 3 {
            0 => Uv::Required,
            1 => Uv::Preferred,
            _ => Uv::Discouraged,
        };

        let mut ad_bytes = [0u8; 37];
        ad_bytes[..32].copy_from_slice(&want_hash);
        if !rp_match {
            ad_bytes[0] ^= 0xff;
        }
        let mut fl = 0u8;
        if up {
            fl |= flags::UP;
        }
        if uv_bit {
            fl |= flags::UV;
        }
        ad_bytes[32] = fl;
        ad_bytes[33..37].copy_from_slice(&sign_count.to_be_bytes());

        let res = check_auth_data_header(&ad_bytes, &want_hash, uv_req);
        let should_ok = rp_match && up && (uv_req != Uv::Required || uv_bit);
        assert_eq!(res.is_ok(), should_ok);
        if let Ok((got_fl, got_cnt)) = res {
            assert_eq!(got_cnt, sign_count);
            assert_eq!(got_fl, fl);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_verify_assertion_fields_fail_closed() {
        let want_hash: [u8; 32] = [0x22; 32];
        let mut ad_bytes = [0u8; 37];
        ad_bytes[..32].copy_from_slice(&want_hash);
        let has_at: bool = kani::any();
        ad_bytes[32] = flags::UP | flags::UV | if has_at { flags::AT } else { 0 };
        ad_bytes[33..37].copy_from_slice(&7u32.to_be_bytes());

        let empty_cred: bool = kani::any();
        let empty_sig: bool = kani::any();
        let has_allow: bool = kani::any();
        let allow_match: bool = kani::any();
        let has_uh: bool = kani::any();

        let cred_id = if empty_cred { &[][..] } else { &[1u8, 2][..] };
        let sig = if empty_sig { &[][..] } else { &[3u8][..] };
        let allow = if !has_allow {
            Vec::new()
        } else if allow_match {
            vec![vec![1u8, 2]]
        } else {
            vec![vec![9u8, 9]]
        };
        let uh = if has_uh { Some(&[4u8][..]) } else { None };

        let res = verify_assertion_header_fields(&ad_bytes, &want_hash, Uv::Required, &allow, cred_id, sig, uh);
        let expect_ok = !has_at && !empty_cred && !empty_sig && (!has_allow || allow_match) && (has_allow || has_uh);
        assert_eq!(res.is_ok(), expect_ok);
    }
}
