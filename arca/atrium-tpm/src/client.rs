//! TPM 2.0 client, salted/encrypted sessions, and command implementations.

use zeroize::Zeroizing;

use crate::crypto::{
    aes_128_cfb_decrypt, aes_128_cfb_encrypt, compute_cp_hash, compute_rp_hash, ct_eq,
    ecc_p256_session_salt, fill_random, hmac_sha256, kdfa_sha256, tpmt_public_name,
    trim_auth_zeros,
};
use crate::error::{Result, TpmError};
use crate::transport::TpmTransport;
use crate::wire::{
    build_command, decode_pcr_selection_list, encode_pcr_selection_list, parse_response, AuthCmd,
    CapabilityData, CreatedObject, CreatedPrimary, EcdsaSignature, NvPublic, PcrReadResult,
    PcrSelection, Reader, SensitiveBytes, SymDef, TpmContext, TpmTicket, TpmtPublic, Writer,
    HEADER_SIZE, MAX_CAP_ITEMS, MAX_DIGEST_COUNT, MAX_DIGEST_SIZE, MAX_TPM2B_SIZE, TPMA_SESSION_CONTINUE_SESSION,
    TPMA_SESSION_DECRYPT, TPMA_SESSION_ENCRYPT, TPM_ALG_AES, TPM_ALG_CFB, TPM_ALG_NULL,
    TPM_ALG_SHA256, TPM_CAP_ALGS, TPM_CAP_HANDLES, TPM_CAP_PCRS, TPM_CAP_TPM_PROPERTIES,
    TPM_CC_CONTEXT_LOAD, TPM_CC_CONTEXT_SAVE, TPM_CC_CREATE, TPM_CC_CREATE_PRIMARY,
    TPM_CC_FLUSH_CONTEXT, TPM_CC_GET_CAPABILITY, TPM_CC_GET_RANDOM, TPM_CC_LOAD,
    TPM_CC_LOAD_EXTERNAL, TPM_CC_NV_DEFINE_SPACE, TPM_CC_NV_INCREMENT, TPM_CC_NV_READ,
    TPM_CC_PCR_READ, TPM_CC_POLICY_AUTHORIZE, TPM_CC_POLICY_AUTH_VALUE, TPM_CC_POLICY_GET_DIGEST,
    TPM_CC_POLICY_PCR, TPM_CC_SIGN, TPM_CC_START_AUTH_SESSION, TPM_CC_UNSEAL,
    TPM_CC_VERIFY_SIGNATURE, TPM_RC_RETRY, TPM_RH_NULL, TPM_SE_HMAC, TPM_SE_POLICY, TPM_SE_TRIAL,
};

const NONCE_SIZE: usize = 32;

/// An active TPM 2.0 authorization / policy / trial session.
#[derive(Clone)]
pub struct Session {
    handle: u32,
    session_type: u8,
    salted: bool,
    bound_handle: Option<u32>,
    symmetric_cfb: bool,
    session_key: Zeroizing<Vec<u8>>,
    nonce_tpm: Vec<u8>,
    nonce_caller: Vec<u8>,
}

impl Session {
    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn session_type(&self) -> u8 {
        self.session_type
    }

    pub fn is_salted(&self) -> bool {
        self.salted
    }

    pub fn has_cfb_encryption(&self) -> bool {
        self.symmetric_cfb
    }

    fn hmac_key(&self, target_handle: u32, auth_value: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut key = Zeroizing::new(Vec::with_capacity(
            self.session_key.len() + auth_value.len(),
        ));
        key.extend_from_slice(&self.session_key);
        if self.bound_handle != Some(target_handle) {
            key.extend_from_slice(trim_auth_zeros(auth_value));
        }
        key
    }

    fn cfb_key(&self, auth_value: &[u8]) -> Zeroizing<Vec<u8>> {
        let trimmed = trim_auth_zeros(auth_value);
        let mut key = Zeroizing::new(Vec::with_capacity(
            self.session_key.len() + trimmed.len(),
        ));
        key.extend_from_slice(&self.session_key);
        key.extend_from_slice(trimmed);
        key
    }
}

/// Authorization mode for commands that take a handle authorization.
pub enum Auth<'a> {
    /// Cleartext password authorization (`TPM_RS_PW`).
    Password(&'a [u8]),
    /// HMAC or Policy session authorization, optionally encrypting parameters.
    Session {
        session: &'a mut Session,
        auth_value: &'a [u8],
        decrypt_cmd: bool,
        encrypt_resp: bool,
    },
}

impl<'a> Auth<'a> {
    pub fn empty_password() -> Self {
        Auth::Password(&[])
    }
}

/// Pinned primary key identity recorded at enrolment (`tpm-boot.md` §4.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrimaryKeyPin {
    pub name: Vec<u8>,
    pub public: TpmtPublic,
}

impl PrimaryKeyPin {
    pub fn from_created(primary: &CreatedPrimary) -> Self {
        Self {
            name: primary.name.clone(),
            public: primary.out_public.clone(),
        }
    }

    /// Verify in constant time that a primary key created on this boot matches
    /// the pinned primary key recorded at enrolment.
    pub fn verify(&self, candidate: &CreatedPrimary) -> Result<()> {
        if !ct_eq(&self.name, &candidate.name) {
            return Err(TpmError::PrimaryKeyMismatch);
        }
        let expected_body = self.public.encode_body()?;
        let got_body = candidate.out_public.encode_body()?;
        if !ct_eq(&expected_body, &got_body) {
            return Err(TpmError::PrimaryKeyMismatch);
        }
        Ok(())
    }
}

/// Waits between sends of a command the TPM did not start: about 2.5 s in all.
const RETRY_WAITS_MS: [u64; 9] = [5, 10, 20, 40, 80, 160, 320, 640, 1280];

/// Pure-Rust TPM 2.0 client over any [`TpmTransport`].
pub struct TpmClient<T: TpmTransport> {
    transport: T,
}

impl<T: TpmTransport> TpmClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn into_inner(self) -> T {
        self.transport
    }

    /// Send a command, again for as long as the TPM says it did not start it
    /// (`TPM_RC_RETRY`): the first use of an object with dictionary-attack
    /// protection after a TPM start answers that, on software and real TPMs.
    /// Nothing ran and no nonce moved, so the same bytes are right.
    fn submit(&mut self, cmd: &[u8]) -> Result<Vec<u8>> {
        for wait in RETRY_WAITS_MS {
            let raw = self.transport.transmit(cmd)?;
            if raw.get(6..HEADER_SIZE) != Some(&TPM_RC_RETRY.to_be_bytes()[..]) {
                return Ok(raw);
            }
            std::thread::sleep(std::time::Duration::from_millis(wait));
        }
        self.transport.transmit(cmd)
    }

    /// Send a sessionless (`0x8001`) command and decode its response.
    fn exec_no_sessions(
        &mut self,
        cc: u32,
        handles: &[u32],
        params: &[u8],
        expected_resp_handles: usize,
    ) -> Result<(Vec<u32>, Vec<u8>)> {
        let cmd = build_command(cc, handles, &[], params)?;
        let raw = self.submit(&cmd)?;
        let resp = parse_response(&raw, expected_resp_handles)?;
        if !resp.auth_resps.is_empty() {
            return Err(TpmError::Framing("unexpected session area in 0x8001 response"));
        }
        Ok((resp.handles, resp.params))
    }

    /// Send an authorized (`0x8002`) command where handle index 0 is authorized.
    #[allow(clippy::too_many_arguments)]
    fn exec_authorized(
        &mut self,
        cc: u32,
        auth_handle: u32,
        auth_handle_name: &[u8],
        extra_handles: &[u32],
        extra_handle_names: &[&[u8]],
        params: &[u8],
        expected_resp_handles: usize,
        auth: Auth<'_>,
    ) -> Result<(Vec<u32>, Vec<u8>)> {
        let mut all_handles = Vec::with_capacity(1 + extra_handles.len());
        all_handles.push(auth_handle);
        all_handles.extend_from_slice(extra_handles);

        match auth {
            Auth::Password(pw) => {
                let cmd = build_command(cc, &all_handles, &[AuthCmd::password(pw)], params)?;
                let raw = self.submit(&cmd)?;
                let resp = parse_response(&raw, expected_resp_handles)?;
                if resp.auth_resps.len() != 1 {
                    return Err(TpmError::Framing("expected 1 auth response for TPM_RS_PW"));
                }
                Ok((resp.handles, resp.params))
            }
            Auth::Session {
                session,
                auth_value,
                decrypt_cmd,
                encrypt_resp,
            } => {
                if (decrypt_cmd || encrypt_resp) && !session.symmetric_cfb {
                    return Err(TpmError::Protocol(
                        "parameter encryption requested on session without AES-CFB",
                    ));
                }

                fill_random(&mut session.nonce_caller)?;

                let mut handle_names: Vec<&[u8]> = Vec::with_capacity(1 + extra_handle_names.len());
                handle_names.push(auth_handle_name);
                handle_names.extend_from_slice(extra_handle_names);

                let hmac_key = session.hmac_key(auth_handle, auth_value);
                let cfb_key = session.cfb_key(auth_value);
                if (decrypt_cmd || encrypt_resp) && cfb_key.is_empty() {
                    return Err(TpmError::Protocol(
                        "parameter encryption requires a salted or bound session key",
                    ));
                }

                let mut wire_params = params.to_vec();
                if decrypt_cmd {
                    encrypt_first_tpm2b(
                        &cfb_key,
                        &session.nonce_caller,
                        &session.nonce_tpm,
                        &mut wire_params,
                    )?;
                }

                // TPM 2.0 computes cpHash over the encrypted command parameter buffer.
                let cp_hash = compute_cp_hash(cc, &handle_names, &wire_params);

                let mut attrs = TPMA_SESSION_CONTINUE_SESSION;
                if decrypt_cmd {
                    attrs |= TPMA_SESSION_DECRYPT;
                }
                if encrypt_resp {
                    attrs |= TPMA_SESSION_ENCRYPT;
                }

                let cmd_hmac = if hmac_key.is_empty() {
                    Vec::new()
                } else {
                    hmac_sha256(
                        &hmac_key,
                        &[
                            &cp_hash,
                            &session.nonce_caller,
                            &session.nonce_tpm,
                            &[attrs],
                        ],
                    )?
                    .to_vec()
                };

                let auth_cmd = AuthCmd {
                    session_handle: session.handle,
                    nonce: session.nonce_caller.clone(),
                    session_attributes: attrs,
                    hmac: cmd_hmac,
                };

                let cmd = build_command(cc, &all_handles, &[auth_cmd], &wire_params)?;
                let raw = self.submit(&cmd)?;
                let mut resp = parse_response(&raw, expected_resp_handles)?;
                if resp.auth_resps.len() != 1 {
                    return Err(TpmError::Framing("expected 1 auth response in 0x8002 reply"));
                }
                let auth_resp = resp
                    .auth_resps
                    .pop()
                    .ok_or(TpmError::Framing("missing auth response"))?;
                if auth_resp.nonce_tpm.is_empty() {
                    return Err(TpmError::Framing("TPM returned empty nonceTPM"));
                }

                session.nonce_tpm = auth_resp.nonce_tpm;

                // TPM 2.0 computes rpHash over the wire (encrypted) response parameters.
                let rp_hash = compute_rp_hash(resp.response_code, cc, &resp.params);
                if hmac_key.is_empty() {
                    if !auth_resp.hmac.is_empty() {
                        return Err(TpmError::Crypto("unexpected HMAC on empty-key session"));
                    }
                } else {
                    let expected_hmac = hmac_sha256(
                        &hmac_key,
                        &[
                            &rp_hash,
                            &session.nonce_tpm,
                            &session.nonce_caller,
                            &[auth_resp.session_attributes],
                        ],
                    )?;
                    if !ct_eq(&auth_resp.hmac, &expected_hmac) {
                        return Err(TpmError::Crypto("TPM response HMAC mismatch"));
                    }
                }

                if encrypt_resp {
                    decrypt_first_tpm2b(
                        &cfb_key,
                        &session.nonce_tpm,
                        &session.nonce_caller,
                        &mut resp.params,
                    )?;
                }

                Ok((resp.handles, resp.params))
            }
        }
    }

    // -----------------------------------------------------------------------
    // 1. TPM2_GetCapability
    // -----------------------------------------------------------------------

    pub fn get_capability(
        &mut self,
        capability: u32,
        property: u32,
        property_count: u32,
    ) -> Result<(bool, CapabilityData)> {
        let mut w = Writer::new();
        w.u32(capability)?;
        w.u32(property)?;
        w.u32(property_count)?;

        let (_, params) = self.exec_no_sessions(TPM_CC_GET_CAPABILITY, &[], w.as_slice(), 0)?;
        let mut r = Reader::new(&params);
        let more_data = r.u8()? != 0;
        let cap = r.u32()?;
        let data = match cap {
            TPM_CAP_ALGS => {
                let count = usize::try_from(r.u32()?)
                    .map_err(|_| TpmError::BoundedLimit("alg count overflow"))?;
                if count > MAX_CAP_ITEMS {
                    return Err(TpmError::BoundedLimit("alg capability count exceeds cap"));
                }
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push((r.u16()?, r.u32()?));
                }
                CapabilityData::Algorithms(items)
            }
            TPM_CAP_HANDLES => {
                let count = usize::try_from(r.u32()?)
                    .map_err(|_| TpmError::BoundedLimit("handle count overflow"))?;
                if count > MAX_CAP_ITEMS {
                    return Err(TpmError::BoundedLimit("handle capability count exceeds cap"));
                }
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(r.u32()?);
                }
                CapabilityData::Handles(items)
            }
            TPM_CAP_PCRS => {
                let pcrs = decode_pcr_selection_list(&mut r)?;
                CapabilityData::Pcrs(pcrs)
            }
            TPM_CAP_TPM_PROPERTIES => {
                let count = usize::try_from(r.u32()?)
                    .map_err(|_| TpmError::BoundedLimit("property count overflow"))?;
                if count > MAX_CAP_ITEMS {
                    return Err(TpmError::BoundedLimit("property capability count exceeds cap"));
                }
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push((r.u32()?, r.u32()?));
                }
                CapabilityData::TpmProperties(items)
            }
            other => {
                // Consume remaining capability payload safely; caller gets the tag.
                let _ = r.raw(r.remaining())?;
                CapabilityData::Other(other)
            }
        };
        r.end()?;
        Ok((more_data, data))
    }

    // -----------------------------------------------------------------------
    // 2. TPM2_GetRandom
    // -----------------------------------------------------------------------

    pub fn get_random(&mut self, bytes_requested: u16) -> Result<Vec<u8>> {
        if usize::from(bytes_requested) > MAX_TPM2B_SIZE {
            return Err(TpmError::BoundedLimit("GetRandom request exceeds cap"));
        }
        let mut w = Writer::new();
        w.u16(bytes_requested)?;
        let (_, params) = self.exec_no_sessions(TPM_CC_GET_RANDOM, &[], w.as_slice(), 0)?;
        let mut r = Reader::new(&params);
        let bytes = r.tpm2b(MAX_TPM2B_SIZE)?;
        r.end()?;
        Ok(bytes)
    }

    // -----------------------------------------------------------------------
    // 3. TPM2_CreatePrimary
    // -----------------------------------------------------------------------

    pub fn create_primary(
        &mut self,
        primary_handle: u32,
        user_auth: &[u8],
        in_public: &TpmtPublic,
        auth: Auth<'_>,
    ) -> Result<CreatedPrimary> {
        let mut w = Writer::new();
        encode_sensitive_create(&mut w, user_auth, &[])?;
        in_public.encode_tpm2b(&mut w)?;
        w.tpm2b(&[])?; // outsideInfo
        encode_pcr_selection_list(&[], &mut w)?;

        let primary_name = primary_handle.to_be_bytes();
        let (handles, params) = self.exec_authorized(
            TPM_CC_CREATE_PRIMARY,
            primary_handle,
            &primary_name,
            &[],
            &[],
            w.as_slice(),
            1,
            auth,
        )?;
        let handle = *handles
            .first()
            .ok_or(TpmError::Framing("CreatePrimary missing handle"))?;
        let mut r = Reader::new(&params);
        let out_public = TpmtPublic::decode_tpm2b(&mut r)?;
        let _creation_data = r.tpm2b_slice(MAX_TPM2B_SIZE)?;
        let _creation_hash = r.tpm2b_slice(MAX_DIGEST_SIZE)?;
        let _creation_ticket = TpmTicket::decode(&mut r)?;
        let name = r.tpm2b(MAX_DIGEST_SIZE + 2)?;
        r.end()?;

        Ok(CreatedPrimary {
            handle,
            out_public,
            name,
        })
    }

    // -----------------------------------------------------------------------
    // 4. TPM2_Create
    // -----------------------------------------------------------------------

    pub fn create(
        &mut self,
        parent_handle: u32,
        parent_name: &[u8],
        user_auth: &[u8],
        sensitive_data: &[u8],
        in_public: &TpmtPublic,
        auth: Auth<'_>,
    ) -> Result<CreatedObject> {
        let mut w = Writer::new();
        encode_sensitive_create(&mut w, user_auth, sensitive_data)?;
        in_public.encode_tpm2b(&mut w)?;
        w.tpm2b(&[])?; // outsideInfo
        encode_pcr_selection_list(&[], &mut w)?;

        let (_, params) = self.exec_authorized(
            TPM_CC_CREATE,
            parent_handle,
            parent_name,
            &[],
            &[],
            w.as_slice(),
            0,
            auth,
        )?;

        let mut r = Reader::new(&params);
        let out_private = r.tpm2b(MAX_TPM2B_SIZE)?;
        let out_public = TpmtPublic::decode_tpm2b(&mut r)?;
        let _creation_data = r.tpm2b_slice(MAX_TPM2B_SIZE)?;
        let _creation_hash = r.tpm2b_slice(MAX_DIGEST_SIZE)?;
        let _creation_ticket = TpmTicket::decode(&mut r)?;
        r.end()?;

        Ok(CreatedObject {
            out_private,
            out_public,
        })
    }

    // -----------------------------------------------------------------------
    // 5. TPM2_Load
    // -----------------------------------------------------------------------

    pub fn load(
        &mut self,
        parent_handle: u32,
        parent_name: &[u8],
        in_private: &[u8],
        in_public: &TpmtPublic,
        auth: Auth<'_>,
    ) -> Result<(u32, Vec<u8>)> {
        let mut w = Writer::new();
        w.tpm2b(in_private)?;
        in_public.encode_tpm2b(&mut w)?;

        let (handles, params) = self.exec_authorized(
            TPM_CC_LOAD,
            parent_handle,
            parent_name,
            &[],
            &[],
            w.as_slice(),
            1,
            auth,
        )?;
        let handle = *handles
            .first()
            .ok_or(TpmError::Framing("Load missing object handle"))?;
        let mut r = Reader::new(&params);
        let name = r.tpm2b(MAX_DIGEST_SIZE + 2)?;
        r.end()?;
        Ok((handle, name))
    }

    // -----------------------------------------------------------------------
    // 6. TPM2_Unseal
    // -----------------------------------------------------------------------

    pub fn unseal(
        &mut self,
        item_handle: u32,
        item_name: &[u8],
        auth: Auth<'_>,
    ) -> Result<SensitiveBytes> {
        let (_, params) = self.exec_authorized(
            TPM_CC_UNSEAL,
            item_handle,
            item_name,
            &[],
            &[],
            &[],
            0,
            auth,
        )?;
        let mut r = Reader::new(&params);
        let out_data = r.tpm2b(MAX_TPM2B_SIZE)?;
        r.end()?;
        Ok(SensitiveBytes(out_data))
    }

    // -----------------------------------------------------------------------
    // 7. TPM2_Sign
    // -----------------------------------------------------------------------

    pub fn sign(
        &mut self,
        key_handle: u32,
        key_name: &[u8],
        digest: &[u8; 32],
        auth: Auth<'_>,
    ) -> Result<EcdsaSignature> {
        let mut w = Writer::new();
        w.tpm2b(digest)?;
        w.u16(TPM_ALG_NULL)?; // use key's signing scheme
        TpmTicket::hashcheck_null().encode(&mut w)?;

        let (_, params) = self.exec_authorized(
            TPM_CC_SIGN,
            key_handle,
            key_name,
            &[],
            &[],
            w.as_slice(),
            0,
            auth,
        )?;
        let mut r = Reader::new(&params);
        let sig = EcdsaSignature::decode(&mut r)?;
        r.end()?;
        Ok(sig)
    }

    // -----------------------------------------------------------------------
    // 8. TPM2_StartAuthSession
    // -----------------------------------------------------------------------

    /// Start an HMAC, Policy, or Trial session.
    ///
    /// When `salt_key` is `Some((tpm_key_handle, tpm_key_public))`, performs an
    /// ephemeral ECDH P-256 key exchange salted to that primary key (`tpm-boot.md` §4.1).
    /// When `bind` is `Some((bind_handle, bind_auth))`, binds the session key to `bind_handle`.
    pub fn start_auth_session(
        &mut self,
        salt_key: Option<(u32, &TpmtPublic)>,
        bind: Option<(u32, &[u8])>,
        session_type: u8,
        enable_aes_cfb: bool,
    ) -> Result<Session> {
        let mut nonce_caller = vec![0u8; NONCE_SIZE];
        fill_random(&mut nonce_caller)?;

        let (tpm_key_handle, encrypted_salt, salt) = match salt_key {
            Some((handle, public)) => {
                let point = public.ecc_point().ok_or(TpmError::InvalidArg(
                    "salted session requires an ECC P-256 primary key",
                ))?;
                let (enc_salt, salt) = ecc_p256_session_salt(point)?;
                (handle, enc_salt, Some(salt))
            }
            None => (TPM_RH_NULL, Vec::new(), None),
        };

        let (bind_handle, bind_auth) = match bind {
            Some((h, a)) => (h, trim_auth_zeros(a)),
            None => (TPM_RH_NULL, &[][..]),
        };

        let sym = if enable_aes_cfb {
            SymDef::AesCfb { key_bits: 128 }
        } else {
            SymDef::Null
        };

        let mut w = Writer::new();
        w.tpm2b(&nonce_caller)?;
        w.tpm2b(&encrypted_salt)?;
        w.u8(session_type)?;
        sym.encode(&mut w)?;
        w.u16(TPM_ALG_SHA256)?;

        let (handles, params) = self.exec_no_sessions(
            TPM_CC_START_AUTH_SESSION,
            &[tpm_key_handle, bind_handle],
            w.as_slice(),
            1,
        )?;
        let handle = *handles
            .first()
            .ok_or(TpmError::Framing("StartAuthSession missing handle"))?;
        let mut r = Reader::new(&params);
        let nonce_tpm = r.tpm2b(MAX_DIGEST_SIZE)?;
        r.end()?;
        if nonce_tpm.is_empty() {
            return Err(TpmError::Framing("StartAuthSession returned empty nonceTPM"));
        }

        let session_key = if salt.is_none() && bind_handle == TPM_RH_NULL {
            Zeroizing::new(Vec::new())
        } else {
            let mut key_material = Zeroizing::new(Vec::new());
            key_material.extend_from_slice(bind_auth);
            if let Some(ref s) = salt {
                key_material.extend_from_slice(s);
            }
            kdfa_sha256(
                &key_material,
                b"ATH\0",
                &nonce_tpm,
                &nonce_caller,
                256,
            )?
        };

        Ok(Session {
            handle,
            session_type,
            salted: salt.is_some(),
            bound_handle: if bind_handle == TPM_RH_NULL {
                None
            } else {
                Some(bind_handle)
            },
            symmetric_cfb: enable_aes_cfb,
            session_key,
            nonce_tpm,
            nonce_caller,
        })
    }

    // -----------------------------------------------------------------------
    // 9. TPM2_PolicyPCR
    // -----------------------------------------------------------------------

    pub fn policy_pcr(
        &mut self,
        policy_session: u32,
        pcr_digest: &[u8],
        pcrs: &[PcrSelection],
    ) -> Result<()> {
        let mut w = Writer::new();
        w.tpm2b(pcr_digest)?;
        encode_pcr_selection_list(pcrs, &mut w)?;
        self.exec_no_sessions(TPM_CC_POLICY_PCR, &[policy_session], w.as_slice(), 0)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 10. TPM2_PolicyAuthValue
    // -----------------------------------------------------------------------

    pub fn policy_auth_value(&mut self, policy_session: u32) -> Result<()> {
        self.exec_no_sessions(TPM_CC_POLICY_AUTH_VALUE, &[policy_session], &[], 0)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 11. TPM2_PolicyAuthorize
    // -----------------------------------------------------------------------

    pub fn policy_authorize(
        &mut self,
        policy_session: u32,
        approved_policy: &[u8],
        policy_ref: &[u8],
        key_sign_name: &[u8],
        check_ticket: &TpmTicket,
    ) -> Result<()> {
        let mut w = Writer::new();
        w.tpm2b(approved_policy)?;
        w.tpm2b(policy_ref)?;
        w.tpm2b(key_sign_name)?;
        check_ticket.encode(&mut w)?;
        self.exec_no_sessions(TPM_CC_POLICY_AUTHORIZE, &[policy_session], w.as_slice(), 0)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 12. TPM2_PolicyGetDigest
    // -----------------------------------------------------------------------

    pub fn policy_get_digest(&mut self, policy_session: u32) -> Result<Vec<u8>> {
        let (_, params) =
            self.exec_no_sessions(TPM_CC_POLICY_GET_DIGEST, &[policy_session], &[], 0)?;
        let mut r = Reader::new(&params);
        let digest = r.tpm2b(MAX_DIGEST_SIZE)?;
        r.end()?;
        Ok(digest)
    }

    // -----------------------------------------------------------------------
    // 13. TPM2_LoadExternal
    // -----------------------------------------------------------------------

    pub fn load_external_public(
        &mut self,
        in_public: &TpmtPublic,
        hierarchy: u32,
    ) -> Result<(u32, Vec<u8>)> {
        let mut w = Writer::new();
        w.tpm2b(&[])?; // empty inPrivate
        in_public.encode_tpm2b(&mut w)?;
        w.u32(hierarchy)?;

        let (handles, params) =
            self.exec_no_sessions(TPM_CC_LOAD_EXTERNAL, &[], w.as_slice(), 1)?;
        let handle = *handles
            .first()
            .ok_or(TpmError::Framing("LoadExternal missing handle"))?;
        let mut r = Reader::new(&params);
        let name = r.tpm2b(MAX_DIGEST_SIZE + 2)?;
        r.end()?;
        Ok((handle, name))
    }

    // -----------------------------------------------------------------------
    // 14. TPM2_VerifySignature
    // -----------------------------------------------------------------------

    pub fn verify_signature(
        &mut self,
        key_handle: u32,
        digest: &[u8; 32],
        signature: &EcdsaSignature,
    ) -> Result<TpmTicket> {
        let mut w = Writer::new();
        w.tpm2b(digest)?;
        signature.encode(&mut w)?;
        let (_, params) =
            self.exec_no_sessions(TPM_CC_VERIFY_SIGNATURE, &[key_handle], w.as_slice(), 0)?;
        let mut r = Reader::new(&params);
        let ticket = TpmTicket::decode(&mut r)?;
        r.end()?;
        Ok(ticket)
    }

    // -----------------------------------------------------------------------
    // 15. TPM2_NV_DefineSpace
    // -----------------------------------------------------------------------

    pub fn nv_define_space(
        &mut self,
        auth_handle: u32,
        nv_auth: &[u8],
        public_info: &NvPublic,
        auth: Auth<'_>,
    ) -> Result<()> {
        let mut w = Writer::new();
        w.tpm2b(nv_auth)?;
        public_info.encode_tpm2b(&mut w)?;
        let auth_name = auth_handle.to_be_bytes();
        self.exec_authorized(
            TPM_CC_NV_DEFINE_SPACE,
            auth_handle,
            &auth_name,
            &[],
            &[],
            w.as_slice(),
            0,
            auth,
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 16. TPM2_NV_Increment
    // -----------------------------------------------------------------------

    pub fn nv_increment(
        &mut self,
        auth_handle: u32,
        auth_handle_name: &[u8],
        nv_index: u32,
        nv_name: &[u8],
        auth: Auth<'_>,
    ) -> Result<()> {
        self.exec_authorized(
            TPM_CC_NV_INCREMENT,
            auth_handle,
            auth_handle_name,
            &[nv_index],
            &[nv_name],
            &[],
            0,
            auth,
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 17. TPM2_NV_Read
    // -----------------------------------------------------------------------

    pub fn nv_read(
        &mut self,
        auth_handle: u32,
        auth_handle_name: &[u8],
        nv_index: u32,
        nv_name: &[u8],
        size: u16,
        offset: u16,
        auth: Auth<'_>,
    ) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.u16(size)?;
        w.u16(offset)?;
        let (_, params) = self.exec_authorized(
            TPM_CC_NV_READ,
            auth_handle,
            auth_handle_name,
            &[nv_index],
            &[nv_name],
            w.as_slice(),
            0,
            auth,
        )?;
        let mut r = Reader::new(&params);
        let data = r.tpm2b(MAX_TPM2B_SIZE)?;
        r.end()?;
        Ok(data)
    }

    // -----------------------------------------------------------------------
    // 18. TPM2_PCR_Read
    // -----------------------------------------------------------------------

    pub fn pcr_read(&mut self, selection: &[PcrSelection]) -> Result<PcrReadResult> {
        let mut w = Writer::new();
        encode_pcr_selection_list(selection, &mut w)?;
        let (_, params) = self.exec_no_sessions(TPM_CC_PCR_READ, &[], w.as_slice(), 0)?;
        let mut r = Reader::new(&params);
        let update_counter = r.u32()?;
        let selections = decode_pcr_selection_list(&mut r)?;
        let count = usize::try_from(r.u32()?)
            .map_err(|_| TpmError::BoundedLimit("PCR digest count overflow"))?;
        if count > MAX_DIGEST_COUNT {
            return Err(TpmError::BoundedLimit("PCR digest count exceeds cap"));
        }
        let mut digests = Vec::with_capacity(count);
        for _ in 0..count {
            digests.push(r.tpm2b(MAX_DIGEST_SIZE)?);
        }
        r.end()?;
        Ok(PcrReadResult {
            update_counter,
            selections,
            digests,
        })
    }

    // -----------------------------------------------------------------------
    // 19. TPM2_FlushContext
    // -----------------------------------------------------------------------

    pub fn flush_context(&mut self, handle: u32) -> Result<()> {
        let mut w = Writer::new();
        w.u32(handle)?;
        self.exec_no_sessions(TPM_CC_FLUSH_CONTEXT, &[], w.as_slice(), 0)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 20. TPM2_ContextSave
    // -----------------------------------------------------------------------

    pub fn context_save(&mut self, save_handle: u32) -> Result<TpmContext> {
        let (_, params) = self.exec_no_sessions(TPM_CC_CONTEXT_SAVE, &[save_handle], &[], 0)?;
        let mut r = Reader::new(&params);
        let ctx = TpmContext::decode(&mut r)?;
        r.end()?;
        Ok(ctx)
    }

    // -----------------------------------------------------------------------
    // 21. TPM2_ContextLoad
    // -----------------------------------------------------------------------

    pub fn context_load(&mut self, context: &TpmContext) -> Result<u32> {
        let mut w = Writer::new();
        context.encode(&mut w)?;
        let (handles, params) =
            self.exec_no_sessions(TPM_CC_CONTEXT_LOAD, &[], w.as_slice(), 1)?;
        if !params.is_empty() {
            return Err(TpmError::Framing("unexpected parameters in ContextLoad reply"));
        }
        handles
            .first()
            .copied()
            .ok_or(TpmError::Framing("ContextLoad missing handle"))
    }

    // -----------------------------------------------------------------------
    // Higher-level Atrium helpers
    // -----------------------------------------------------------------------

    /// Compute the `PolicyAuthorize` sealed object `authPolicy` digest for a given
    /// external boot-policy signing key (`tpm-boot.md` §4.3) using a `TPM_SE_TRIAL` session.
    pub fn compute_policy_authorize_digest(
        &mut self,
        key_sign_public: &TpmtPublic,
        policy_ref: &[u8],
    ) -> Result<Vec<u8>> {
        let key_sign_name = tpmt_public_name(key_sign_public)?;
        let trial = self.start_auth_session(None, None, TPM_SE_TRIAL, false)?;
        let res = (|| {
            self.policy_authorize(
                trial.handle(),
                &[],
                policy_ref,
                &key_sign_name,
                &TpmTicket::empty_verified(),
            )?;
            self.policy_get_digest(trial.handle())
        })();
        let _ = self.flush_context(trial.handle());
        res
    }

    /// Compute the `PolicyPCR` digest (`approvedPolicy`) for the given PCR selection
    /// using a `TPM_SE_TRIAL` session.
    pub fn compute_policy_pcr_digest(
        &mut self,
        pcr_digest: &[u8],
        pcrs: &[PcrSelection],
    ) -> Result<Vec<u8>> {
        let trial = self.start_auth_session(None, None, TPM_SE_TRIAL, false)?;
        let res = (|| {
            self.policy_pcr(trial.handle(), pcr_digest, pcrs)?;
            self.policy_get_digest(trial.handle())
        })();
        let _ = self.flush_context(trial.handle());
        res
    }
}

fn encode_sensitive_create(w: &mut Writer, user_auth: &[u8], data: &[u8]) -> Result<()> {
    let mut inner = Writer::new();
    inner.tpm2b(user_auth)?;
    inner.tpm2b(data)?;
    w.tpm2b(inner.as_slice())
}

fn derive_cfb_key_iv(
    base_key: &[u8],
    nonce_newer: &[u8],
    nonce_older: &[u8],
) -> Result<([u8; 16], [u8; 16])> {
    let raw = kdfa_sha256(base_key, b"CFB\0", nonce_newer, nonce_older, 256)?;
    let key: [u8; 16] = raw
        .get(..16)
        .ok_or(TpmError::Crypto("CFB key slice"))?
        .try_into()
        .map_err(|_| TpmError::Crypto("CFB key length"))?;
    let iv: [u8; 16] = raw
        .get(16..32)
        .ok_or(TpmError::Crypto("CFB iv slice"))?
        .try_into()
        .map_err(|_| TpmError::Crypto("CFB iv length"))?;
    Ok((key, iv))
}

fn first_tpm2b_range(buf: &[u8]) -> Result<(usize, usize)> {
    let len_bytes: [u8; 2] = buf
        .get(..2)
        .ok_or(TpmError::Framing("encrypted parameter missing TPM2B length"))?
        .try_into()
        .map_err(|_| TpmError::Framing("TPM2B length bytes"))?;
    let payload_len = usize::from(u16::from_be_bytes(len_bytes));
    let end = 2usize
        .checked_add(payload_len)
        .ok_or(TpmError::BoundedLimit("TPM2B end overflow"))?;
    if end > buf.len() {
        return Err(TpmError::Framing("TPM2B parameter truncated"));
    }
    Ok((2, end))
}

fn encrypt_first_tpm2b(
    base_key: &[u8],
    nonce_newer: &[u8],
    nonce_older: &[u8],
    params: &mut [u8],
) -> Result<()> {
    let (start, end) = first_tpm2b_range(params)?;
    let payload = params
        .get_mut(start..end)
        .ok_or(TpmError::Framing("TPM2B encrypt slice"))?;
    let (key, iv) = derive_cfb_key_iv(base_key, nonce_newer, nonce_older)?;
    aes_128_cfb_encrypt(&key, &iv, payload);
    Ok(())
}

fn decrypt_first_tpm2b(
    base_key: &[u8],
    nonce_newer: &[u8],
    nonce_older: &[u8],
    params: &mut [u8],
) -> Result<()> {
    let (start, end) = first_tpm2b_range(params)?;
    let payload = params
        .get_mut(start..end)
        .ok_or(TpmError::Framing("TPM2B decrypt slice"))?;
    let (key, iv) = derive_cfb_key_iv(base_key, nonce_newer, nonce_older)?;
    aes_128_cfb_decrypt(&key, &iv, payload);
    Ok(())
}

/// Session constants re-exported for callers.
pub mod session_type {
    pub const HMAC: u8 = super::TPM_SE_HMAC;
    pub const POLICY: u8 = super::TPM_SE_POLICY;
    pub const TRIAL: u8 = super::TPM_SE_TRIAL;
}

/// Ensure unused constants (`TPM_ALG_AES`, `TPM_ALG_CFB`) are referenced cleanly.
#[allow(dead_code)]
const _: (u16, u16) = (TPM_ALG_AES, TPM_ALG_CFB);
