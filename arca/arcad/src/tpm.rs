//! TPM 2.0 sealing, primary-key pinning, NV rollback counter, user root mix,
//! device-bound P-256 keys, and persona wrapping-secret rotation for `arcad`
//! (`docs/spec/tpm-boot.md` §4, §8 P2–P4).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use arca_store::codec::{Reader as StoreReader, Writer as StoreWriter};
use arca_store::model::{caps, valid_persona};
use arca_store::secret::LockedBuf;
use arca_store::{Error, RootKey};
use atrium_tpm::boot::{
    compute_offline_policy_pcr_digest, compute_pcr_composite_digest_with_pcr11,
    parse_root_toml_boot_keys, validate_boot_pcr_selection_ext, BootManifest, BootPolicy,
    SignedBootManifest, MAX_BOOT_MANIFEST_BYTES, MAX_BOOT_POLICY_BYTES, MAX_ROOT_TOML_BYTES,
    MAX_SIG_LINE_BYTES,
};
use atrium_tpm::crypto::{
    ct_eq, nv_public_name, pad_p256_coord, policy_authorize_ahash, sign_prehash_p256,
    verifying_key_to_point, verify_prehash_p256,
};
use atrium_tpm::transport::{DevTpm, SwtpmSpec, SwtpmTransport, TpmTransport, TransportKind};
use atrium_tpm::wire::{
    decode_pcr_selection_list, encode_pcr_selection_list, CapabilityData, CreatedPrimary,
    EcdsaSignature, NvPublic, PcrSelection, Reader as TpmReader, TpmtPublic, TpmsEccPoint,
    Writer as TpmWriter, MAX_DIGEST_SIZE, MAX_TPM2B_SIZE, TPMA_NV_WRITTEN, TPM_ALG_SHA256,
    TPM_CAP_HANDLES, TPM_RH_OWNER, TPM_SE_HMAC, TPM_SE_POLICY,
};
use atrium_tpm::{
    probe_client, Auth, FirmwareAdvisory, LockoutInfo, PrimaryKeyPin, TpmClient, TpmError,
};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use p256::ecdsa::{Signature, SigningKey};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};
use zeroize::Zeroizing;

pub const DEFAULT_TPM_PATH: &str = "/dev/tpm0";
pub const DEFAULT_POLICY_REF: &[u8] = b"atrium-boot-v1";
const TPM_PIN_MAGIC: &[u8; 8] = b"ARCATPM1";
const MACHINE_TPM_MAGIC: &[u8; 8] = b"ARCAMAC1";
const USER_TPM_MAGIC: &[u8; 8] = b"ARCAUSR1";
const PERSONA_TPM_MAGIC: &[u8; 8] = b"ARCAPRS1";
const PERSONA_REC_MAGIC: &[u8; 8] = b"ARCAREC1";
const SEALED_P256_MAGIC: &[u8; 8] = b"ATRMKEY1";
const BOOT_POLICY_MAGIC: &[u8; 8] = b"ATRMBPL1";
const TPM_FILE_CAP: usize = 16 * 1024;
const NV_OWNER_MIN: u32 = 0x0180_0000;
const NV_OWNER_MAX: u32 = 0x01BF_FFFF;
const NV_SEARCH_START: u32 = 0x0180_0001;
const NV_SEARCH_END: u32 = 0x0180_0040;
const TPM_RC_NV_DEFINED: u32 = 0x0000_014C;

/// How `arcad` locates the TPM 2.0 device or emulator.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TpmConfig {
    /// Inspect `ARCA_TPM_SWTPM` then `ARCA_TPM_PATH` (default `/dev/tpm0` on FreeBSD).
    FromEnv,
    /// Connect to an explicit `swtpm` endpoint (`unix:/path`, `tcp:host:port`).
    Swtpm(String),
    /// Open an explicit TPM character device path (e.g. `/dev/tpm0`).
    Device(PathBuf),
    /// No TPM configured (Tier N unless an enrolled store already exists on disk).
    #[default]
    Disabled,
}

impl TpmConfig {
    /// Resolve configuration from `ARCA_TPM_SWTPM` and `ARCA_TPM_PATH`.
    pub fn from_env() -> Self {
        let swtpm = std::env::var("ARCA_TPM_SWTPM").ok();
        let path = std::env::var("ARCA_TPM_PATH").ok();
        Self::from_env_vals(swtpm.as_deref(), path.as_deref())
    }

    pub fn from_env_vals(swtpm: Option<&str>, path: Option<&str>) -> Self {
        if let Some(spec) = swtpm.map(str::trim).filter(|s| !s.is_empty()) {
            if spec == "none" {
                return Self::Disabled;
            }
            return Self::Swtpm(spec.to_string());
        }
        if let Some(p) = path.map(str::trim).filter(|s| !s.is_empty()) {
            if p == "none" {
                return Self::Disabled;
            }
            return Self::Device(PathBuf::from(p));
        }
        #[cfg(target_os = "freebsd")]
        {
            Self::Device(PathBuf::from(DEFAULT_TPM_PATH))
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            Self::Disabled
        }
    }
}

/// Transport wrapper keeping one persistent `/dev/tpm0` fd or `swtpm` socket.
pub enum ArcaTransport {
    Dev(DevTpm),
    Swtpm(SwtpmTransport),
}

impl TpmTransport for ArcaTransport {
    fn transmit(&mut self, command: &[u8]) -> atrium_tpm::Result<Vec<u8>> {
        match self {
            ArcaTransport::Dev(d) => d.transmit(command),
            ArcaTransport::Swtpm(s) => s.transmit(command),
        }
    }

    fn kind(&self) -> TransportKind {
        match self {
            ArcaTransport::Dev(d) => d.kind(),
            ArcaTransport::Swtpm(s) => s.kind(),
        }
    }
}

/// Signed boot PCR policy (`tpm-boot.md` §4.3, §5.2) authorizing the machine store key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootPolicyConfig {
    pub boot_pubkey: TpmsEccPoint,
    pub policy_ref: Vec<u8>,
    pub pcrs: Vec<PcrSelection>,
    pub approved_policy: Vec<u8>,
    pub signature: EcdsaSignature,
}

impl BootPolicyConfig {
    /// Sign `approved_policy` for `(pcrs, policy_ref)` using `sk`.
    pub fn sign_with_key(
        sk: &SigningKey,
        pcrs: Vec<PcrSelection>,
        policy_ref: Vec<u8>,
        approved_policy: Vec<u8>,
    ) -> Result<Self, Error> {
        if policy_ref.len() > 64 || approved_policy.len() > MAX_DIGEST_SIZE {
            return Err(Error::BadInput("boot policy bounds"));
        }
        let boot_pubkey = verifying_key_to_point(sk.verifying_key()).map_err(map_tpm_err)?;
        let a_hash = policy_authorize_ahash(&approved_policy, &policy_ref);
        let signature = sign_prehash_p256(sk, &a_hash).map_err(map_tpm_err)?;
        Ok(Self {
            boot_pubkey,
            policy_ref,
            pcrs,
            approved_policy,
            signature,
        })
    }

    /// Encode into bounded binary representation (`ATRMBPL1`).
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut pcr_w = TpmWriter::new();
        encode_pcr_selection_list(&self.pcrs, &mut pcr_w).map_err(map_tpm_err)?;
        let mut w = StoreWriter::new();
        w.raw(BOOT_POLICY_MAGIC);
        w.bytes(&self.boot_pubkey.x);
        w.bytes(&self.boot_pubkey.y);
        w.bytes(&self.policy_ref);
        w.bytes(pcr_w.as_slice());
        w.bytes(&self.approved_policy);
        w.u16(self.signature.hash_alg);
        w.bytes(&self.signature.r);
        w.bytes(&self.signature.s);
        Ok(w.buf)
    }

    /// Decode from bounded binary representation (`ATRMBPL1`).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = StoreReader::new(bytes);
        if r.raw(8)? != BOOT_POLICY_MAGIC {
            return Err(Error::Corrupt("boot policy magic"));
        }
        let x = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let y = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let policy_ref = r.bytes(64)?.to_vec();
        let pcr_raw = r.bytes(256)?;
        let mut tpm_r = TpmReader::new(pcr_raw);
        let pcrs = decode_pcr_selection_list(&mut tpm_r).map_err(map_tpm_err)?;
        tpm_r.end().map_err(map_tpm_err)?;
        let approved_policy = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let hash_alg = r.u16()?;
        let sig_r = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let sig_s = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        r.end()?;
        Ok(Self {
            boot_pubkey: TpmsEccPoint { x, y },
            policy_ref,
            pcrs,
            approved_policy,
            signature: EcdsaSignature {
                hash_alg,
                r: sig_r,
                s: sig_s,
            },
        })
    }

    pub fn load_file(path: &Path) -> Result<Self, Error> {
        let (cfg, _) = Self::load_any_file(path)?;
        Ok(cfg)
    }

    pub fn from_boot_policy(p: &BootPolicy) -> Self {
        Self {
            boot_pubkey: p.boot_pubkey.clone(),
            policy_ref: p.policy_ref.clone(),
            pcrs: p.pcrs.clone(),
            approved_policy: p.approved_policy.clone(),
            signature: p.signature.clone(),
        }
    }

    /// Load either `ATRMBPL1` (`BootPolicyConfig`) or `ATRMBPL2` (`atrium_tpm::BootPolicy`).
    pub fn load_any_file(path: &Path) -> Result<(Self, Option<BootPolicy>), Error> {
        let bytes = read_capped(path, MAX_BOOT_POLICY_BYTES)?;
        if bytes.starts_with(atrium_tpm::boot::BOOT_POLICY_V2_MAGIC) {
            let p = BootPolicy::decode(&bytes).map_err(map_tpm_err)?;
            Ok((Self::from_boot_policy(&p), Some(p)))
        } else {
            Ok((Self::from_bytes(&bytes)?, None))
        }
    }
}

/// Trusted `root.toml` + signed boot manifest inputs for P5 `PolicyAuthorize` enforcement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootTrustConfig {
    pub root_toml: String,
    pub manifest_text: String,
    pub manifest_sig: String,
}

impl BootTrustConfig {
    pub fn load_files(
        root_toml_path: &Path,
        manifest_path: &Path,
        sig_path: &Path,
    ) -> Result<Self, Error> {
        let root_bytes = read_capped(root_toml_path, MAX_ROOT_TOML_BYTES)?;
        let manifest_bytes = read_capped(manifest_path, MAX_BOOT_MANIFEST_BYTES)?;
        let sig_bytes = read_capped(sig_path, MAX_SIG_LINE_BYTES)?;
        let root_toml =
            String::from_utf8(root_bytes).map_err(|_| Error::Corrupt("root.toml utf8"))?;
        let manifest_text =
            String::from_utf8(manifest_bytes).map_err(|_| Error::Corrupt("boot.manifest utf8"))?;
        let manifest_sig =
            String::from_utf8(sig_bytes).map_err(|_| Error::Corrupt("boot.manifest.sig utf8"))?;
        Ok(Self {
            root_toml,
            manifest_text,
            manifest_sig,
        })
    }

    pub fn verify_manifest(&self) -> Result<(Vec<p256::ecdsa::VerifyingKey>, BootManifest), Error> {
        let keys = parse_root_toml_boot_keys(&self.root_toml).map_err(map_tpm_err)?;
        let signed = SignedBootManifest::parse_and_verify(
            &self.manifest_text,
            &self.manifest_sig,
            &keys,
        )
        .map_err(map_tpm_err)?;
        Ok((keys, signed.manifest))
    }
}

/// Default PCR selection for P2 (`PCR 4` firmware/loader + `PCR 9` boot manifest).
pub fn default_pcr_selection() -> Result<Vec<PcrSelection>, Error> {
    let sel = PcrSelection::from_pcrs(TPM_ALG_SHA256, &[4, 9]).map_err(map_tpm_err)?;
    Ok(vec![sel])
}

/// Active TPM runtime held by `State` once connected and pinned.
pub struct TpmRuntime {
    client: TpmClient<ArcaTransport>,
    pin: PrimaryKeyPin,
    nv_index: u32,
    firmware_advisory: Option<FirmwareAdvisory>,
}

/// Errors returned when unsealing a DA-protected user root secret.
#[derive(Debug)]
pub enum UserUnsealError {
    WrongPasscode,
    Lockout,
    Other(Error),
}

impl From<Error> for UserUnsealError {
    fn from(e: Error) -> Self {
        UserUnsealError::Other(e)
    }
}

#[derive(Clone, Debug)]
struct TpmEnrollment {
    pin: PrimaryKeyPin,
    nv_index: u32,
}

#[derive(Clone, Debug)]
struct SealedMachineBlob {
    out_private: Vec<u8>,
    out_public: TpmtPublic,
    policy: BootPolicyConfig,
}

/// TPM-sealed user secret (`<user_dir>/user.tpm`, `tpm-boot.md` §4.2).
#[derive(Clone, Debug)]
pub struct SealedUserBlob {
    out_private: Vec<u8>,
    out_public: TpmtPublic,
}

/// TPM-sealed per-persona wrapping secret (`<user_dir>/personas/<stem>.tpm`, `tpm-boot.md` §4.5).
#[derive(Clone, Debug)]
pub struct SealedPersonaBlob {
    persona: String,
    out_private: Vec<u8>,
    out_public: TpmtPublic,
}

/// TPM-resident device-bound P-256 signing key (`tpm-boot.md` §4.5).
#[derive(Clone, Debug)]
pub struct SealedP256Key {
    pub out_private: Vec<u8>,
    pub out_public: TpmtPublic,
}

pub fn is_tpm_lockout(rc: u32) -> bool {
    (rc & 0x0FFF) == 0x0921
}

pub fn is_tpm_auth_fail(rc: u32) -> bool {
    (rc & 0x0080) != 0 && matches!(rc & 0x007F, 0x0E | 0x22)
}

/// Derive the TPM sealed object `authValue` from `a = Argon2id(passcode, salt)` (`tpm-boot.md` §4.2).
pub fn derive_user_tpm_auth(a: &RootKey) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(None, a.as_bytes());
    let mut out = Zeroizing::new([0u8; 32]);
    hk.expand(b"atrium tpm auth", out.as_mut())
        .expect("32-byte HKDF output");
    out
}

/// Derive the final 32-byte user root key `HKDF(a || s [|| fido2], "atrium user root")` (`tpm-boot.md` §4.2).
pub fn derive_user_root(
    a: &RootKey,
    s: &[u8; 32],
    fido2: Option<&[u8]>,
) -> Result<RootKey, Error> {
    let mut ikm = LockedBuf::zeroed(32 + 32 + fido2.map_or(0, |f| f.len()))?;
    ikm.as_mut()[..32].copy_from_slice(a.as_bytes());
    ikm.as_mut()[32..64].copy_from_slice(s);
    if let Some(f) = fido2 {
        ikm.as_mut()[64..].copy_from_slice(f);
    }
    let hk = Hkdf::<Sha256>::new(None, ikm.as_ref());
    let mut out = LockedBuf::zeroed(32)?;
    hk.expand(b"atrium user root", out.as_mut())
        .map_err(|_| Error::Corrupt("hkdf"))?;
    RootKey::from_bytes(out.as_ref())
}

/// Derive the X25519 recovery public key from Vestibulum's 32-byte recovery key.
pub fn recovery_pubkey(recovery: &RootKey) -> Result<[u8; 32], Error> {
    let arr: [u8; 32] = recovery
        .as_bytes()
        .try_into()
        .map_err(|_| Error::BadInput("recovery key length"))?;
    let sk = X25519Secret::from(arr);
    Ok(X25519Public::from(&sk).to_bytes())
}

/// Collision-free hex stem for `<user_dir>/personas/<stem>.tpm`.
pub fn persona_file_stem(persona: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"atrium persona file\0");
    h.update(persona.as_bytes());
    let digest: [u8; 32] = h.finalize().into();
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn persona_rec_aad(user: &str, persona: &str) -> Vec<u8> {
    let mut w = StoreWriter::new();
    w.str("atrium/v1/persona-rec");
    w.str(user);
    w.str(persona);
    w.buf
}

fn persona_rec_key(shared: &[u8; 32]) -> Result<LockedBuf, Error> {
    let hk = Hkdf::<Sha256>::new(None, shared);
    let mut k = LockedBuf::zeroed(32)?;
    hk.expand(b"atrium persona rec key", k.as_mut())
        .map_err(|_| Error::Corrupt("hkdf"))?;
    Ok(k)
}

fn seal_persona_recovery(
    user: &str,
    persona: &str,
    rec_pub: &[u8; 32],
    secret: &[u8],
) -> Result<Vec<u8>, Error> {
    if secret.len() != 32 {
        return Err(Error::BadInput("persona secret length"));
    }
    let mut eph_bytes = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut *eph_bytes).map_err(io::Error::other)?;
    let eph_sk = X25519Secret::from(*eph_bytes);
    let eph_pk = X25519Public::from(&eph_sk).to_bytes();
    let shared = eph_sk.diffie_hellman(&X25519Public::from(*rec_pub));
    let key = persona_rec_key(shared.as_bytes())?;

    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).map_err(io::Error::other)?;
    let mut buf = LockedBuf::from_slice(secret)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref())
        .map_err(|_| Error::Corrupt("key length"))?;
    let tag = cipher
        .encrypt_in_place_detached(
            XNonce::from_slice(&nonce),
            &persona_rec_aad(user, persona),
            buf.as_mut(),
        )
        .map_err(|_| Error::Corrupt("seal"))?;

    let mut w = StoreWriter::new();
    w.raw(PERSONA_REC_MAGIC);
    w.str(persona);
    w.raw(&eph_pk);
    w.raw(&nonce);
    w.raw(buf.as_ref());
    w.raw(&tag);
    Ok(w.buf)
}

fn open_persona_recovery(
    user: &str,
    recovery: &RootKey,
    bytes: &[u8],
) -> Result<(String, LockedBuf), Error> {
    let mut r = StoreReader::new(bytes);
    if r.raw(8)? != PERSONA_REC_MAGIC {
        return Err(Error::Corrupt("persona.rec magic"));
    }
    let persona = r.str(caps::PERSONA)?.to_string();
    if !valid_persona(&persona) {
        return Err(Error::Corrupt("persona.rec name"));
    }
    let eph_pk = r.array::<32>()?;
    let nonce = r.array::<24>()?;
    let ct = r.array::<32>()?;
    let tag = r.array::<16>()?;
    r.end()?;

    let rec_arr: [u8; 32] = recovery
        .as_bytes()
        .try_into()
        .map_err(|_| Error::BadInput("recovery key length"))?;
    let rec_sk = X25519Secret::from(rec_arr);
    let shared = rec_sk.diffie_hellman(&X25519Public::from(eph_pk));
    let key = persona_rec_key(shared.as_bytes())?;

    let mut buf = LockedBuf::from_slice(&ct)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref())
        .map_err(|_| Error::Corrupt("key length"))?;
    cipher
        .decrypt_in_place_detached(
            XNonce::from_slice(&nonce),
            &persona_rec_aad(user, &persona),
            buf.as_mut(),
            Tag::from_slice(&tag),
        )
        .map_err(|_| Error::WrongRootKey)?;
    Ok((persona, buf))
}

fn map_tpm_err(e: TpmError) -> Error {
    match e {
        TpmError::Io(io_err) => Error::Io(io_err),
        TpmError::PrimaryKeyMismatch => {
            eprintln!("arcad: TPM primary key pin MISMATCH (possible chip swap or interposer); failing closed");
            Error::Unsealed
        }
        TpmError::TpmRc(rc) => {
            eprintln!("arcad: TPM command refused: {}", TpmError::format_rc(rc));
            Error::Unsealed
        }
        TpmError::Crypto(msg) | TpmError::Protocol(msg) => {
            eprintln!("arcad: TPM error: {msg}");
            Error::Unsealed
        }
        TpmError::Framing(msg) | TpmError::BoundedLimit(msg) => {
            eprintln!("arcad: TPM wire error: {msg}");
            Error::Corrupt("tpm wire")
        }
        TpmError::InvalidArg(msg) => {
            eprintln!("arcad: TPM invalid argument: {msg}");
            Error::BadInput("tpm")
        }
    }
}

fn is_absent_device_err(err: &io::Error) -> bool {
    if err.kind() == ErrorKind::NotFound {
        return true;
    }
    matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ENXIO | libc::ENODEV))
}

fn read_capped(path: &Path, cap: usize) -> Result<Vec<u8>, Error> {
    let len = fs::metadata(path)?.len();
    if len > cap as u64 {
        return Err(Error::Corrupt("tpm state file over cap"));
    }
    Ok(fs::read(path)?)
}

fn temp_path_for(path: &Path) -> Result<PathBuf, Error> {
    let mut rnd = [0u8; 8];
    getrandom::getrandom(&mut rnd).map_err(io::Error::other)?;
    let suffix: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(Error::BadInput("path"))?;
    Ok(path.with_file_name(format!(".{name}.tmp.{suffix}")))
}

/// Write a brand-new private (`0600`) file using `O_CREAT | O_EXCL` on a unique
/// temp path and `hard_link` so an existing destination is never overwritten.
fn create_new_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let dir = path.parent().ok_or(Error::BadInput("path"))?;
    let tmp = temp_path_for(path)?;
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    let link_res = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    link_res?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Atomically replace/write a private (`0600`) file via an `O_CREAT | O_EXCL` temp file.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let dir = path.parent().ok_or(Error::BadInput("path"))?;
    let tmp = temp_path_for(path)?;
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(Error::Io(e));
    }
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Overwrite a plain key file with zeros, sync it, and remove it.
pub fn shred_and_remove(path: &Path) -> Result<(), Error> {
    let len = fs::metadata(path)?.len().min(4096) as usize;
    let zeros = vec![0u8; len.max(32)];
    {
        let mut f = OpenOptions::new().write(true).open(path)?;
        f.write_all(&zeros)?;
        f.sync_all()?;
    }
    fs::remove_file(path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

impl TpmEnrollment {
    fn read_from(path: &Path) -> Result<Self, Error> {
        let bytes = read_capped(path, TPM_FILE_CAP)?;
        let mut r = StoreReader::new(&bytes);
        if r.raw(8)? != TPM_PIN_MAGIC {
            return Err(Error::Corrupt("tpm.pin magic"));
        }
        let name = r.bytes(MAX_DIGEST_SIZE + 2)?.to_vec();
        let pub_raw = r.bytes(MAX_TPM2B_SIZE)?;
        let mut tr = TpmReader::new(pub_raw);
        let public = TpmtPublic::decode_body(&mut tr).map_err(map_tpm_err)?;
        tr.end().map_err(map_tpm_err)?;
        let nv_index = r.u32()?;
        if !(NV_OWNER_MIN..=NV_OWNER_MAX).contains(&nv_index) {
            return Err(Error::Corrupt("tpm.pin nv_index"));
        }
        r.end()?;
        Ok(Self {
            pin: PrimaryKeyPin { name, public },
            nv_index,
        })
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        let pub_body = self.pin.public.encode_body().map_err(map_tpm_err)?;
        let mut w = StoreWriter::new();
        w.raw(TPM_PIN_MAGIC);
        w.bytes(&self.pin.name);
        w.bytes(&pub_body);
        w.u32(self.nv_index);
        Ok(w.buf)
    }

    fn write_new_to(&self, path: &Path) -> Result<(), Error> {
        let buf = self.encode()?;
        create_new_private_atomic(path, &buf)
    }

    fn write_replace_to(&self, path: &Path) -> Result<(), Error> {
        let buf = self.encode()?;
        write_private_atomic(path, &buf)
    }
}

impl SealedMachineBlob {
    fn read_from(path: &Path) -> Result<Self, Error> {
        let bytes = read_capped(path, TPM_FILE_CAP)?;
        let mut r = StoreReader::new(&bytes);
        if r.raw(8)? != MACHINE_TPM_MAGIC {
            return Err(Error::Corrupt("machine.tpm magic"));
        }
        let out_private = r.bytes(MAX_TPM2B_SIZE)?.to_vec();
        let pub_raw = r.bytes(MAX_TPM2B_SIZE)?;
        let mut tr = TpmReader::new(pub_raw);
        let out_public = TpmtPublic::decode_body(&mut tr).map_err(map_tpm_err)?;
        tr.end().map_err(map_tpm_err)?;

        let x = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let y = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let policy_ref = r.bytes(64)?.to_vec();
        let pcr_raw = r.bytes(256)?;
        let mut pcr_r = TpmReader::new(pcr_raw);
        let pcrs = decode_pcr_selection_list(&mut pcr_r).map_err(map_tpm_err)?;
        pcr_r.end().map_err(map_tpm_err)?;
        let approved_policy = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let hash_alg = r.u16()?;
        let sig_r = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        let sig_s = r.bytes(MAX_DIGEST_SIZE)?.to_vec();
        r.end()?;

        Ok(Self {
            out_private,
            out_public,
            policy: BootPolicyConfig {
                boot_pubkey: TpmsEccPoint { x, y },
                policy_ref,
                pcrs,
                approved_policy,
                signature: EcdsaSignature {
                    hash_alg,
                    r: sig_r,
                    s: sig_s,
                },
            },
        })
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        let pub_body = self.out_public.encode_body().map_err(map_tpm_err)?;
        let mut pcr_w = TpmWriter::new();
        encode_pcr_selection_list(&self.policy.pcrs, &mut pcr_w).map_err(map_tpm_err)?;
        let mut w = StoreWriter::new();
        w.raw(MACHINE_TPM_MAGIC);
        w.bytes(&self.out_private);
        w.bytes(&pub_body);
        w.bytes(&self.policy.boot_pubkey.x);
        w.bytes(&self.policy.boot_pubkey.y);
        w.bytes(&self.policy.policy_ref);
        w.bytes(pcr_w.as_slice());
        w.bytes(&self.policy.approved_policy);
        w.u16(self.policy.signature.hash_alg);
        w.bytes(&self.policy.signature.r);
        w.bytes(&self.policy.signature.s);
        Ok(w.buf)
    }

    fn write_new_to(&self, path: &Path) -> Result<(), Error> {
        let buf = self.encode()?;
        create_new_private_atomic(path, &buf)
    }

    fn write_replace_to(&self, path: &Path) -> Result<(), Error> {
        let buf = self.encode()?;
        write_private_atomic(path, &buf)
    }
}

impl SealedUserBlob {
    fn read_from(path: &Path) -> Result<Self, Error> {
        let bytes = read_capped(path, TPM_FILE_CAP)?;
        let mut r = StoreReader::new(&bytes);
        if r.raw(8)? != USER_TPM_MAGIC {
            return Err(Error::Corrupt("user.tpm magic"));
        }
        let out_private = r.bytes(MAX_TPM2B_SIZE)?.to_vec();
        let pub_raw = r.bytes(MAX_TPM2B_SIZE)?;
        let mut tr = TpmReader::new(pub_raw);
        let out_public = TpmtPublic::decode_body(&mut tr).map_err(map_tpm_err)?;
        tr.end().map_err(map_tpm_err)?;
        r.end()?;
        Ok(Self {
            out_private,
            out_public,
        })
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        let pub_body = self.out_public.encode_body().map_err(map_tpm_err)?;
        let mut w = StoreWriter::new();
        w.raw(USER_TPM_MAGIC);
        w.bytes(&self.out_private);
        w.bytes(&pub_body);
        Ok(w.buf)
    }

    fn write_new_to(&self, path: &Path) -> Result<(), Error> {
        let buf = self.encode()?;
        create_new_private_atomic(path, &buf)
    }

    fn write_replace_to(&self, path: &Path) -> Result<(), Error> {
        let buf = self.encode()?;
        write_private_atomic(path, &buf)
    }
}

impl SealedPersonaBlob {
    fn read_from(path: &Path) -> Result<Self, Error> {
        let bytes = read_capped(path, TPM_FILE_CAP)?;
        let mut r = StoreReader::new(&bytes);
        if r.raw(8)? != PERSONA_TPM_MAGIC {
            return Err(Error::Corrupt("persona.tpm magic"));
        }
        let persona = r.str(caps::PERSONA)?.to_string();
        if !valid_persona(&persona) {
            return Err(Error::Corrupt("persona.tpm name"));
        }
        let out_private = r.bytes(MAX_TPM2B_SIZE)?.to_vec();
        let pub_raw = r.bytes(MAX_TPM2B_SIZE)?;
        let mut tr = TpmReader::new(pub_raw);
        let out_public = TpmtPublic::decode_body(&mut tr).map_err(map_tpm_err)?;
        tr.end().map_err(map_tpm_err)?;
        r.end()?;
        Ok(Self {
            persona,
            out_private,
            out_public,
        })
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        let pub_body = self.out_public.encode_body().map_err(map_tpm_err)?;
        let mut w = StoreWriter::new();
        w.raw(PERSONA_TPM_MAGIC);
        w.str(&self.persona);
        w.bytes(&self.out_private);
        w.bytes(&pub_body);
        Ok(w.buf)
    }

    fn write_replace_to(&self, path: &Path) -> Result<(), Error> {
        let buf = self.encode()?;
        write_private_atomic(path, &buf)
    }
}

impl SealedP256Key {
    pub fn is_tpm_blob(bytes: &[u8]) -> bool {
        bytes.starts_with(SEALED_P256_MAGIC)
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let pub_body = self.out_public.encode_body().map_err(map_tpm_err)?;
        let mut w = StoreWriter::new();
        w.raw(SEALED_P256_MAGIC);
        w.bytes(&self.out_private);
        w.bytes(&pub_body);
        Ok(w.buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = StoreReader::new(bytes);
        if r.raw(8)? != SEALED_P256_MAGIC {
            return Err(Error::Corrupt("tpm p256 key magic"));
        }
        let out_private = r.bytes(MAX_TPM2B_SIZE)?.to_vec();
        let pub_raw = r.bytes(MAX_TPM2B_SIZE)?;
        let mut tr = TpmReader::new(pub_raw);
        let out_public = TpmtPublic::decode_body(&mut tr).map_err(map_tpm_err)?;
        tr.end().map_err(map_tpm_err)?;
        r.end()?;
        Ok(Self {
            out_private,
            out_public,
        })
    }

    pub fn public_point(&self) -> Result<TpmsEccPoint, Error> {
        self.out_public
            .ecc_point()
            .cloned()
            .ok_or(Error::Corrupt("tpm p256 missing ecc point"))
    }

    pub fn public_sec1(&self) -> Result<[u8; 65], Error> {
        let pt = self.public_point()?;
        let x = pad_p256_coord(&pt.x).map_err(map_tpm_err)?;
        let y = pad_p256_coord(&pt.y).map_err(map_tpm_err)?;
        let mut out = [0u8; 65];
        out[0] = 0x04;
        out[1..33].copy_from_slice(&x);
        out[33..65].copy_from_slice(&y);
        Ok(out)
    }
}

/// Check whether `dir` already contains TPM enrollment state.
pub fn has_enrolled_state(dir: &Path) -> bool {
    if dir.join("tpm.pin").exists() || dir.join("machine.tpm").exists() {
        return true;
    }
    let users_dir = dir.join("users");
    if let Ok(entries) = fs::read_dir(users_dir) {
        for entry in entries.flatten() {
            if entry.path().join("user.tpm").exists() {
                return true;
            }
        }
    }
    false
}

/// Try connecting to the configured TPM transport.
///
/// Returns `Ok(None)` when no TPM is configured or `/dev/tpm0` does not exist.
/// Returns `Err` if an explicit `swtpm` endpoint fails or `/dev/tpm0` exists
/// but refuses open (e.g. `EACCES`/`EBUSY`).
pub fn connect_transport(cfg: &TpmConfig) -> Result<Option<TpmClient<ArcaTransport>>, Error> {
    match cfg {
        TpmConfig::FromEnv => connect_transport(&TpmConfig::from_env()),
        TpmConfig::Disabled => Ok(None),
        TpmConfig::Swtpm(spec_str) => {
            let spec = SwtpmSpec::parse(spec_str).map_err(map_tpm_err)?;
            let transport = SwtpmTransport::connect(&spec).map_err(map_tpm_err)?;
            Ok(Some(TpmClient::new(ArcaTransport::Swtpm(transport))))
        }
        TpmConfig::Device(path) => match DevTpm::open(path) {
            Ok(dev) => Ok(Some(TpmClient::new(ArcaTransport::Dev(dev)))),
            Err(TpmError::Io(e)) if is_absent_device_err(&e) => Ok(None),
            Err(e) => Err(map_tpm_err(e)),
        },
    }
}

fn define_and_init_nv_counter(client: &mut TpmClient<ArcaTransport>) -> Result<u32, Error> {
    let existing = match client.get_capability(TPM_CAP_HANDLES, NV_OWNER_MIN, 64) {
        Ok((_, CapabilityData::Handles(h))) => h,
        Ok(_) => Vec::new(),
        Err(e) => return Err(map_tpm_err(e)),
    };

    for idx in NV_SEARCH_START..=NV_SEARCH_END {
        if existing.contains(&idx) {
            continue;
        }
        let nv_pub = NvPublic::counter(idx);
        match client.nv_define_space(TPM_RH_OWNER, &[], &nv_pub, Auth::empty_password()) {
            Ok(()) => {
                let nv_name = nv_public_name(&nv_pub).map_err(map_tpm_err)?;
                let owner_name = TPM_RH_OWNER.to_be_bytes();
                client
                    .nv_increment(
                        TPM_RH_OWNER,
                        &owner_name,
                        idx,
                        &nv_name,
                        Auth::empty_password(),
                    )
                    .map_err(map_tpm_err)?;
                return Ok(idx);
            }
            Err(TpmError::TpmRc(TPM_RC_NV_DEFINED)) => continue,
            Err(e) => return Err(map_tpm_err(e)),
        }
    }
    Err(Error::Full)
}

fn generate_ephemeral_signed_policy(
    client: &mut TpmClient<ArcaTransport>,
) -> Result<BootPolicyConfig, Error> {
    let mut raw_sk = Zeroizing::new([0u8; 32]);
    let sk = loop {
        getrandom::getrandom(&mut *raw_sk).map_err(io::Error::other)?;
        if let Ok(k) = SigningKey::from_slice(&*raw_sk) {
            break k;
        }
    };
    let pcrs = default_pcr_selection()?;
    let approved_policy = client
        .compute_policy_pcr_digest(&[], &pcrs)
        .map_err(map_tpm_err)?;
    BootPolicyConfig::sign_with_key(&sk, pcrs, DEFAULT_POLICY_REF.to_vec(), approved_policy)
}

impl TpmRuntime {
    /// Open or enroll the TPM primary-key pin and NV rollback counter index in `dir`.
    pub fn open_or_enroll(
        mut client: TpmClient<ArcaTransport>,
        dir: &Path,
    ) -> Result<Self, Error> {
        let pin_path = dir.join("tpm.pin");
        let mac_tpm_path = dir.join("machine.tpm");

        let probe = probe_client(&mut client).map_err(map_tpm_err)?;
        if let Some(ref adv) = probe.firmware_advisory {
            eprintln!(
                "arcad: TPM firmware advisory {} ({}; sealing={}, signing={})",
                adv.id, adv.summary, adv.allow_sealing, adv.allow_device_bound_signing
            );
        }

        let srk = client
            .create_primary(
                TPM_RH_OWNER,
                &[],
                &TpmtPublic::srk_p256(),
                Auth::empty_password(),
            )
            .map_err(map_tpm_err)?;

        let res = (|| {
            if pin_path.exists() {
                let enrollment = TpmEnrollment::read_from(&pin_path)?;
                enrollment.pin.verify(&srk).map_err(map_tpm_err)?;
                Ok(enrollment)
            } else if mac_tpm_path.exists() {
                Err(Error::Corrupt("machine.tpm exists without tpm.pin"))
            } else {
                let pin = PrimaryKeyPin::from_created(&srk);
                let nv_index = define_and_init_nv_counter(&mut client)?;
                let enrollment = TpmEnrollment { pin, nv_index };
                enrollment.write_new_to(&pin_path)?;
                Ok(enrollment)
            }
        })();
        let _ = client.flush_context(srk.handle);

        let enrollment = res?;
        let mut rt = Self {
            client,
            pin: enrollment.pin,
            nv_index: enrollment.nv_index,
            firmware_advisory: probe.firmware_advisory,
        };
        // Sanity-verify that the NV counter is readable over a pinned salted session.
        let _ = rt.read_nv_counter()?;
        Ok(rt)
    }

    /// Re-enroll a replacement or cleared TPM after recovery-key authentication (`tpm-boot.md` §4.2).
    ///
    /// If the existing `tpm.pin` matches the current TPM and its NV index is readable,
    /// preserves the existing enrollment; otherwise creates a fresh pin + NV counter index.
    pub fn open_or_reenroll_after_recovery(
        mut client: TpmClient<ArcaTransport>,
        dir: &Path,
    ) -> Result<(Self, bool), Error> {
        let pin_path = dir.join("tpm.pin");
        let probe = probe_client(&mut client).map_err(map_tpm_err)?;
        let srk = client
            .create_primary(
                TPM_RH_OWNER,
                &[],
                &TpmtPublic::srk_p256(),
                Auth::empty_password(),
            )
            .map_err(map_tpm_err)?;

        let existing = if pin_path.exists() {
            TpmEnrollment::read_from(&pin_path)
                .ok()
                .filter(|en| en.pin.verify(&srk).is_ok())
        } else {
            None
        };

        if let Some(en) = existing {
            let _ = client.flush_context(srk.handle);
            let mut rt = Self {
                client,
                pin: en.pin,
                nv_index: en.nv_index,
                firmware_advisory: probe.firmware_advisory.clone(),
            };
            if rt.read_nv_counter().is_ok() {
                return Ok((rt, false));
            }
            // Same SRK (e.g. NV index cleared/missing) -> re-define NV counter.
            let nv_index = define_and_init_nv_counter(&mut rt.client)?;
            let updated = TpmEnrollment {
                pin: rt.pin.clone(),
                nv_index,
            };
            updated.write_replace_to(&pin_path)?;
            rt.nv_index = nv_index;
            let _ = rt.read_nv_counter()?;
            return Ok((rt, true));
        }

        let pin = PrimaryKeyPin::from_created(&srk);
        let _ = client.flush_context(srk.handle);
        let nv_index = define_and_init_nv_counter(&mut client)?;
        let enrollment = TpmEnrollment { pin, nv_index };
        enrollment.write_replace_to(&pin_path)?;
        let mut rt = Self {
            client,
            pin: enrollment.pin,
            nv_index: enrollment.nv_index,
            firmware_advisory: probe.firmware_advisory,
        };
        let _ = rt.read_nv_counter()?;
        Ok((rt, true))
    }

    pub fn nv_index(&self) -> u32 {
        self.nv_index
    }

    pub fn pin(&self) -> &PrimaryKeyPin {
        &self.pin
    }

    pub fn firmware_advisory(&self) -> Option<&FirmwareAdvisory> {
        self.firmware_advisory.as_ref()
    }

    /// Whether device-bound P-256 signing key creation/use is permitted (`tpm-boot.md` §4.6).
    pub fn allows_device_bound_signing(&self) -> bool {
        self.firmware_advisory
            .as_ref()
            .is_none_or(|adv| adv.allow_device_bound_signing)
    }

    /// Override the probed firmware advisory (for testing known-bad firmware refusal).
    pub fn set_firmware_advisory_override(&mut self, adv: Option<FirmwareAdvisory>) {
        self.firmware_advisory = adv;
    }

    /// Query live TPM dictionary-attack lockout state (`tpm-boot.md` §4.2, §4.6).
    pub fn lockout_info(&mut self) -> Result<LockoutInfo, Error> {
        let rep = probe_client(&mut self.client).map_err(map_tpm_err)?;
        Ok(rep.lockout)
    }

    pub fn get_random_32(&mut self) -> Result<[u8; 32], Error> {
        let b = self.client.get_random(32).map_err(map_tpm_err)?;
        b.try_into().map_err(|_| Error::Corrupt("tpm getrandom len"))
    }

    fn create_verified_srk(&mut self) -> Result<CreatedPrimary, Error> {
        let srk = self
            .client
            .create_primary(
                TPM_RH_OWNER,
                &[],
                &TpmtPublic::srk_p256(),
                Auth::empty_password(),
            )
            .map_err(map_tpm_err)?;
        if let Err(e) = self.pin.verify(&srk) {
            let _ = self.client.flush_context(srk.handle);
            return Err(map_tpm_err(e));
        }
        Ok(srk)
    }

    /// Read the NV monotonic rollback counter over a salted AES-128-CFB HMAC session.
    pub fn read_nv_counter(&mut self) -> Result<u64, Error> {
        let srk = self.create_verified_srk()?;
        let res = (|| {
            let mut nv_pub = NvPublic::counter(self.nv_index);
            nv_pub.attributes |= TPMA_NV_WRITTEN;
            let nv_name = nv_public_name(&nv_pub).map_err(map_tpm_err)?;
            let owner_name = TPM_RH_OWNER.to_be_bytes();

            let mut sess = self
                .client
                .start_auth_session(Some((srk.handle, &self.pin.public)), None, TPM_SE_HMAC, true)
                .map_err(map_tpm_err)?;
            let read_res = self.client.nv_read(
                TPM_RH_OWNER,
                &owner_name,
                self.nv_index,
                &nv_name,
                8,
                0,
                Auth::Session {
                    session: &mut sess,
                    auth_value: &[],
                    decrypt_cmd: false,
                    encrypt_resp: true,
                },
            );
            let _ = self.client.flush_context(sess.handle());
            let raw = read_res.map_err(map_tpm_err)?;
            let bytes: [u8; 8] = raw
                .try_into()
                .map_err(|_| Error::Corrupt("nv counter length"))?;
            Ok(u64::from_be_bytes(bytes))
        })();
        let _ = self.client.flush_context(srk.handle);
        res
    }

    /// Increment the NV monotonic rollback counter and read back its new value.
    pub fn increment_nv_counter(&mut self) -> Result<u64, Error> {
        let srk = self.create_verified_srk()?;
        let res = (|| {
            let mut nv_pub = NvPublic::counter(self.nv_index);
            nv_pub.attributes |= TPMA_NV_WRITTEN;
            let nv_name = nv_public_name(&nv_pub).map_err(map_tpm_err)?;
            let owner_name = TPM_RH_OWNER.to_be_bytes();

            let mut sess = self
                .client
                .start_auth_session(Some((srk.handle, &self.pin.public)), None, TPM_SE_HMAC, true)
                .map_err(map_tpm_err)?;
            let op_res = (|| {
                self.client
                    .nv_increment(
                        TPM_RH_OWNER,
                        &owner_name,
                        self.nv_index,
                        &nv_name,
                        Auth::Session {
                            session: &mut sess,
                            auth_value: &[],
                            decrypt_cmd: false,
                            encrypt_resp: false,
                        },
                    )
                    .map_err(map_tpm_err)?;
                let raw = self
                    .client
                    .nv_read(
                        TPM_RH_OWNER,
                        &owner_name,
                        self.nv_index,
                        &nv_name,
                        8,
                        0,
                        Auth::Session {
                            session: &mut sess,
                            auth_value: &[],
                            decrypt_cmd: false,
                            encrypt_resp: true,
                        },
                    )
                    .map_err(map_tpm_err)?;
                let bytes: [u8; 8] = raw
                    .try_into()
                    .map_err(|_| Error::Corrupt("nv counter length"))?;
                Ok(u64::from_be_bytes(bytes))
            })();
            let _ = self.client.flush_context(sess.handle());
            op_res
        })();
        let _ = self.client.flush_context(srk.handle);
        res
    }

    /// Verify that `trust` (`root.toml` `"boot"` keys + signed `BootManifest`), `policy`
    /// (`BootPolicyConfig` / `BootPolicy`), and live TPM PCRs 4/(7)/9 match before sealing
    /// or unsealing the machine store key (`tpm-boot.md` §5.2).
    pub fn verify_boot_trust_and_policy(
        &mut self,
        trust: &BootTrustConfig,
        policy: Option<&BootPolicyConfig>,
        policy_v2: Option<&BootPolicy>,
    ) -> Result<BootPolicyConfig, Error> {
        let (boot_keys, manifest) = trust.verify_manifest()?;
        let pol = policy.ok_or(Error::Unsealed)?;
        let (include_pcr7, include_pcr11) =
            validate_boot_pcr_selection_ext(&pol.pcrs).map_err(map_tpm_err)?;

        let authorized_key = boot_keys.iter().any(|vk| {
            verifying_key_to_point(vk)
                .map(|pt| pt == pol.boot_pubkey)
                .unwrap_or(false)
        });
        if !authorized_key {
            eprintln!("arcad: boot policy key is not an authorized boot key in root.toml");
            return Err(Error::Unsealed);
        }

        let a_hash = policy_authorize_ahash(&pol.approved_policy, &pol.policy_ref);
        verify_prehash_p256(&pol.boot_pubkey, &a_hash, &pol.signature).map_err(map_tpm_err)?;

        let pcr_read = self.client.pcr_read(&pol.pcrs).map_err(map_tpm_err)?;
        if pcr_read.selections != pol.pcrs {
            return Err(Error::Corrupt("tpm pcr_read selection mismatch"));
        }
        let expected_count = 2 + usize::from(include_pcr7) + usize::from(include_pcr11);
        if pcr_read.digests.len() != expected_count {
            return Err(Error::Corrupt("tpm pcr_read digest count"));
        }
        let mut idx = 0usize;
        let pcr4: [u8; 32] = pcr_read.digests[idx]
            .as_slice()
            .try_into()
            .map_err(|_| Error::Corrupt("tpm pcr4 length"))?;
        idx += 1;
        let pcr7: Option<[u8; 32]> = if include_pcr7 {
            let d: [u8; 32] = pcr_read.digests[idx]
                .as_slice()
                .try_into()
                .map_err(|_| Error::Corrupt("tpm pcr7 length"))?;
            idx += 1;
            Some(d)
        } else {
            None
        };
        let pcr9: [u8; 32] = pcr_read.digests[idx]
            .as_slice()
            .try_into()
            .map_err(|_| Error::Corrupt("tpm pcr9 length"))?;
        idx += 1;
        let pcr11: Option<[u8; 32]> = if include_pcr11 {
            let d: [u8; 32] = pcr_read.digests[idx]
                .as_slice()
                .try_into()
                .map_err(|_| Error::Corrupt("tpm pcr11 length"))?;
            if ct_eq(&d, &[0u8; 32]) {
                eprintln!("arcad: PCR 11 is still zero post-loader; refusing FDE unseal");
                return Err(Error::Unsealed);
            }
            Some(d)
        } else {
            None
        };

        let expected_pcr9 = manifest.expected_pcr9();
        if !ct_eq(&pcr9, &expected_pcr9) {
            eprintln!("arcad: live PCR 9 does not match signed Atrium boot manifest");
            return Err(Error::Unsealed);
        }

        if let Some(p2) = policy_v2 {
            p2.verify_for_manifest_with_pcr11(
                &manifest,
                &boot_keys,
                &pcr4,
                pcr7.as_ref(),
                pcr11.as_ref(),
            )
            .map_err(map_tpm_err)?;
        }

        let composite = compute_pcr_composite_digest_with_pcr11(
            &pcr4,
            pcr7.as_ref(),
            &expected_pcr9,
            pcr11.as_ref(),
        );
        let expected_approved =
            compute_offline_policy_pcr_digest(&pol.pcrs, &composite).map_err(map_tpm_err)?;
        if !ct_eq(&pol.approved_policy, &expected_approved) {
            eprintln!("arcad: boot policy approved_policy does not match live PCRs 4/(7)/9");
            return Err(Error::Unsealed);
        }

        Ok(pol.clone())
    }

    /// Seal the 32-byte machine store root key under `PolicyAuthorize` + signed PCR policy
    /// and persist `<dir>/machine.tpm` (`0600`, `O_EXCL`).
    pub fn seal_machine_key(
        &mut self,
        dir: &Path,
        key: &[u8; 32],
        external_policy: Option<&BootPolicyConfig>,
    ) -> Result<(), Error> {
        self.seal_machine_key_with_trust(dir, key, external_policy, None, None)
    }

    /// Seal the 32-byte machine store root key, enforcing `boot_trust` when supplied.
    pub fn seal_machine_key_with_trust(
        &mut self,
        dir: &Path,
        key: &[u8; 32],
        external_policy: Option<&BootPolicyConfig>,
        policy_v2: Option<&BootPolicy>,
        boot_trust: Option<&BootTrustConfig>,
    ) -> Result<(), Error> {
        let policy = if let Some(trust) = boot_trust {
            self.verify_boot_trust_and_policy(trust, external_policy, policy_v2)?
        } else {
            match external_policy {
                Some(p) => p.clone(),
                None => generate_ephemeral_signed_policy(&mut self.client)?,
            }
        };
        let ext_pub = TpmtPublic::external_p256_verify(policy.boot_pubkey.clone());
        let seal_policy = self
            .client
            .compute_policy_authorize_digest(&ext_pub, &policy.policy_ref)
            .map_err(map_tpm_err)?;

        let srk = self.create_verified_srk()?;
        let created = (|| {
            let tmpl = TpmtPublic::sealed_data(seal_policy, false, true, true);
            self.client
                .create(
                    srk.handle,
                    &srk.name,
                    &[],
                    key,
                    &tmpl,
                    Auth::empty_password(),
                )
                .map_err(map_tpm_err)
        })();
        let _ = self.client.flush_context(srk.handle);
        let created = created?;

        let blob = SealedMachineBlob {
            out_private: created.out_private,
            out_public: created.out_public,
            policy,
        };
        blob.write_new_to(&dir.join("machine.tpm"))
    }

    /// Unseal the 32-byte machine store root key from `<dir>/machine.tpm`, verifying the
    /// pinned SRK, `PolicyPCR`, `PolicyAuthorize`, and parameter-encrypted response.
    pub fn unseal_machine_key(
        &mut self,
        dir: &Path,
        override_policy: Option<&BootPolicyConfig>,
    ) -> Result<LockedBuf, Error> {
        self.unseal_machine_key_with_trust(dir, override_policy, None, None)
    }

    /// Unseal the 32-byte machine store root key, enforcing `boot_trust` when supplied.
    pub fn unseal_machine_key_with_trust(
        &mut self,
        dir: &Path,
        override_policy: Option<&BootPolicyConfig>,
        policy_v2: Option<&BootPolicy>,
        boot_trust: Option<&BootTrustConfig>,
    ) -> Result<LockedBuf, Error> {
        let verified_policy = if let Some(trust) = boot_trust {
            Some(self.verify_boot_trust_and_policy(trust, override_policy, policy_v2)?)
        } else {
            None
        };
        let mac_path = dir.join("machine.tpm");
        let mut blob = SealedMachineBlob::read_from(&mac_path)?;
        let effective_override = verified_policy.as_ref().or(override_policy);
        let active_policy = match effective_override {
            Some(ov) => {
                if ov.boot_pubkey != blob.policy.boot_pubkey
                    || ov.policy_ref != blob.policy.policy_ref
                {
                    eprintln!("arcad: boot policy key/ref mismatch against enrolled machine.tpm");
                    return Err(Error::Unsealed);
                }
                ov.clone()
            }
            None => blob.policy.clone(),
        };

        let srk = self.create_verified_srk()?;
        let unsealed_res = (|| {
            let ext_pub = TpmtPublic::external_p256_verify(blob.policy.boot_pubkey.clone());
            let (ext_handle, ext_name) = self
                .client
                .load_external_public(&ext_pub, TPM_RH_OWNER)
                .map_err(map_tpm_err)?;

            let inner_res = (|| {
                let a_hash = policy_authorize_ahash(
                    &active_policy.approved_policy,
                    &blob.policy.policy_ref,
                );
                let check_ticket = self
                    .client
                    .verify_signature(ext_handle, &a_hash, &active_policy.signature)
                    .map_err(map_tpm_err)?;

                let (item_handle, item_name) = self
                    .client
                    .load(
                        srk.handle,
                        &srk.name,
                        &blob.out_private,
                        &blob.out_public,
                        Auth::empty_password(),
                    )
                    .map_err(map_tpm_err)?;

                let item_res = (|| {
                    let mut sess = self
                        .client
                        .start_auth_session(
                            Some((srk.handle, &self.pin.public)),
                            None,
                            TPM_SE_POLICY,
                            true,
                        )
                        .map_err(map_tpm_err)?;
                    let sess_res = (|| {
                        self.client
                            .policy_pcr(sess.handle(), &[], &active_policy.pcrs)
                            .map_err(map_tpm_err)?;
                        self.client
                            .policy_authorize(
                                sess.handle(),
                                &active_policy.approved_policy,
                                &blob.policy.policy_ref,
                                &ext_name,
                                &check_ticket,
                            )
                            .map_err(map_tpm_err)?;
                        let sensitive = self
                            .client
                            .unseal(
                                item_handle,
                                &item_name,
                                Auth::Session {
                                    session: &mut sess,
                                    auth_value: &[],
                                    decrypt_cmd: false,
                                    encrypt_resp: true,
                                },
                            )
                            .map_err(map_tpm_err)?;
                        if sensitive.as_slice().len() != 32 {
                            return Err(Error::Corrupt("unsealed machine key length"));
                        }
                        LockedBuf::from_slice(sensitive.as_slice()).map_err(Error::Io)
                    })();
                    let _ = self.client.flush_context(sess.handle());
                    sess_res
                })();
                let _ = self.client.flush_context(item_handle);
                item_res
            })();
            let _ = self.client.flush_context(ext_handle);
            inner_res
        })();
        let _ = self.client.flush_context(srk.handle);

        let key = unsealed_res?;
        if effective_override.is_some() && active_policy != blob.policy {
            blob.policy = active_policy;
            blob.write_replace_to(&mac_path)?;
        }
        Ok(key)
    }

    /// Seal `fde_mk` to the verified TPM SRK under `PolicyAuthorize` (+ optional Boot PIN).
    pub fn seal_fde_mk(
        &mut self,
        approved_policy_signer: &TpmsEccPoint,
        policy_ref: &[u8],
        pin: Option<&[u8]>,
        fde_mk: &[u8; 32],
    ) -> Result<atrium_tpm::fde::FdeTpmBlob, Error> {
        let srk = self.create_verified_srk()?;
        let res = atrium_tpm::fde::seal_fde_mk_to_tpm(
            &mut self.client,
            srk.handle,
            &srk.out_public,
            approved_policy_signer,
            policy_ref,
            pin,
            fde_mk,
        )
        .map_err(map_tpm_err);
        let _ = self.client.flush_context(srk.handle);
        res
    }

    /// Ensure and bump the FDE monotonic anti-rollback NV counter (`0x01800041`).
    pub fn bump_fde_nv(&mut self, nv_index: u32) -> Result<u64, Error> {
        let _ = atrium_tpm::fde::ensure_fde_nv_counter(&mut self.client, nv_index, 1)
            .map_err(map_tpm_err)?;
        atrium_tpm::fde::bump_fde_nv_counter(&mut self.client, nv_index).map_err(map_tpm_err)
    }

    pub fn read_fde_nv(&mut self, nv_index: u32) -> Result<u64, Error> {
        atrium_tpm::fde::read_fde_nv_counter(&mut self.client, nv_index).map_err(map_tpm_err)
    }

    /// Compute a trial `PolicyPCR` digest for `pcrs` against the live TPM's current PCRs.
    pub fn compute_current_pcr_digest(&mut self, pcrs: &[PcrSelection]) -> Result<Vec<u8>, Error> {
        self.client
            .compute_policy_pcr_digest(&[], pcrs)
            .map_err(map_tpm_err)
    }

    /// Generate a fresh 32-byte random secret mixed from OS CSPRNG and TPM `GetRandom`.
    fn mixed_random_32(&mut self) -> Result<Zeroizing<[u8; 32]>, Error> {
        let mut s = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(&mut *s).map_err(io::Error::other)?;
        let tpm_rnd = self.get_random_32()?;
        for (dst, src) in s.iter_mut().zip(tpm_rnd.iter()) {
            *dst ^= *src;
        }
        Ok(s)
    }

    /// Create a DA-protected, authValue-only TPM sealed object for a user root secret (`tpm-boot.md` §4.2).
    ///
    /// Uses a salted AES-128-CFB HMAC session (`decrypt_cmd = true`) so neither `auth_value`
    /// nor `s` crosses the TPM bus in the clear, and sets `no_da = false` and empty `auth_policy`
    /// (no PCRs, so OS updates never lock out the passcode).
    pub fn prepare_user_secret(
        &mut self,
        auth_value: &[u8; 32],
    ) -> Result<(Zeroizing<[u8; 32]>, SealedUserBlob), Error> {
        let s = self.mixed_random_32()?;
        let srk = self.create_verified_srk()?;
        let res = (|| {
            let mut sess = self
                .client
                .start_auth_session(Some((srk.handle, &self.pin.public)), None, TPM_SE_HMAC, true)
                .map_err(map_tpm_err)?;
            let tmpl = TpmtPublic::sealed_data(Vec::new(), true, false, false);
            let created = self
                .client
                .create(
                    srk.handle,
                    &srk.name,
                    auth_value,
                    s.as_ref(),
                    &tmpl,
                    Auth::Session {
                        session: &mut sess,
                        auth_value: &[],
                        decrypt_cmd: true,
                        encrypt_resp: false,
                    },
                )
                .map_err(map_tpm_err);
            let _ = self.client.flush_context(sess.handle());
            created
        })();
        let _ = self.client.flush_context(srk.handle);
        let created = res?;
        Ok((
            s,
            SealedUserBlob {
                out_private: created.out_private,
                out_public: created.out_public,
            },
        ))
    }

    /// Persist a [`SealedUserBlob`] to `<user_dir>/user.tpm` (`0600`).
    pub fn write_user_secret(
        user_dir: &Path,
        blob: &SealedUserBlob,
        overwrite: bool,
    ) -> Result<(), Error> {
        let path = user_dir.join("user.tpm");
        if overwrite {
            blob.write_replace_to(&path)
        } else {
            blob.write_new_to(&path)
        }
    }

    /// Unseal the user's 32-byte TPM secret `s` from `<user_dir>/user.tpm` using `auth_value`
    /// over a salted AES-128-CFB HMAC session (`tpm-boot.md` §4.2).
    pub fn unseal_user_secret(
        &mut self,
        user_dir: &Path,
        auth_value: &[u8; 32],
    ) -> Result<Zeroizing<[u8; 32]>, UserUnsealError> {
        let blob = SealedUserBlob::read_from(&user_dir.join("user.tpm"))?;
        let srk = self.create_verified_srk()?;
        let res = (|| {
            let (item_handle, item_name) = match self.client.load(
                srk.handle,
                &srk.name,
                &blob.out_private,
                &blob.out_public,
                Auth::empty_password(),
            ) {
                Ok(v) => v,
                Err(TpmError::TpmRc(rc)) if is_tpm_lockout(rc) => {
                    return Err(UserUnsealError::Lockout);
                }
                Err(e) => return Err(UserUnsealError::Other(map_tpm_err(e))),
            };

            let item_res = (|| {
                let mut sess = self
                    .client
                    .start_auth_session(
                        Some((srk.handle, &self.pin.public)),
                        None,
                        TPM_SE_HMAC,
                        true,
                    )
                    .map_err(|e| UserUnsealError::Other(map_tpm_err(e)))?;
                let unseal_res = self.client.unseal(
                    item_handle,
                    &item_name,
                    Auth::Session {
                        session: &mut sess,
                        auth_value,
                        decrypt_cmd: false,
                        encrypt_resp: true,
                    },
                );
                let _ = self.client.flush_context(sess.handle());
                match unseal_res {
                    Ok(sens) => {
                        let arr: [u8; 32] = sens
                            .as_slice()
                            .try_into()
                            .map_err(|_| UserUnsealError::Other(Error::Corrupt("user secret len")))?;
                        Ok(Zeroizing::new(arr))
                    }
                    Err(TpmError::TpmRc(rc)) if is_tpm_lockout(rc) => Err(UserUnsealError::Lockout),
                    Err(TpmError::TpmRc(rc)) if is_tpm_auth_fail(rc) => {
                        Err(UserUnsealError::WrongPasscode)
                    }
                    Err(e) => Err(UserUnsealError::Other(map_tpm_err(e))),
                }
            })();
            let _ = self.client.flush_context(item_handle);
            item_res
        })();
        let _ = self.client.flush_context(srk.handle);
        res
    }

    /// Create a TPM-sealed per-persona wrapping secret in memory (`tpm-boot.md` §4.5).
    pub fn prepare_persona_secret(
        &mut self,
        persona: &str,
        preset: Option<[u8; 32]>,
    ) -> Result<(LockedBuf, SealedPersonaBlob), Error> {
        if !valid_persona(persona) {
            return Err(Error::BadInput("persona"));
        }
        let secret_arr = match preset {
            Some(v) => Zeroizing::new(v),
            None => self.mixed_random_32()?,
        };
        let secret = LockedBuf::from_slice(secret_arr.as_ref())?;
        let srk = self.create_verified_srk()?;
        let res = (|| {
            let mut sess = self
                .client
                .start_auth_session(Some((srk.handle, &self.pin.public)), None, TPM_SE_HMAC, true)
                .map_err(map_tpm_err)?;
            let tmpl = TpmtPublic::sealed_data(Vec::new(), true, false, true);
            let created = self
                .client
                .create(
                    srk.handle,
                    &srk.name,
                    &[],
                    secret.as_ref(),
                    &tmpl,
                    Auth::Session {
                        session: &mut sess,
                        auth_value: &[],
                        decrypt_cmd: true,
                        encrypt_resp: false,
                    },
                )
                .map_err(map_tpm_err);
            let _ = self.client.flush_context(sess.handle());
            created
        })();
        let _ = self.client.flush_context(srk.handle);
        let created = res?;
        Ok((
            secret,
            SealedPersonaBlob {
                persona: persona.to_string(),
                out_private: created.out_private,
                out_public: created.out_public,
            },
        ))
    }

    /// Persist a persona's TPM sealed object (and optional recovery backup) to `<user_dir>/personas/`.
    pub fn write_persona_secret(
        user_dir: &Path,
        user: &str,
        blob: &SealedPersonaBlob,
        rec_pub: Option<&[u8; 32]>,
        secret: &LockedBuf,
    ) -> Result<(), Error> {
        let dir = user_dir.join("personas");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let stem = persona_file_stem(&blob.persona);
        blob.write_replace_to(&dir.join(format!("{stem}.tpm")))?;
        if let Some(pk) = rec_pub {
            let rec_bytes = seal_persona_recovery(user, &blob.persona, pk, secret.as_ref())?;
            write_private_atomic(&dir.join(format!("{stem}.rec")), &rec_bytes)?;
        }
        Ok(())
    }

    /// Unseal all active persona wrapping secrets from `<user_dir>/personas/*.tpm`.
    pub fn unseal_all_persona_secrets(
        &mut self,
        user_dir: &Path,
    ) -> Result<HashMap<String, LockedBuf>, Error> {
        let dir = user_dir.join("personas");
        let mut out = HashMap::new();
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(Error::Io(e)),
        };

        let mut blobs = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            let Some(stem) = name_str.strip_suffix(".tpm") else {
                continue;
            };
            let blob = SealedPersonaBlob::read_from(&entry.path())?;
            if persona_file_stem(&blob.persona) != stem {
                return Err(Error::Corrupt("persona.tpm stem mismatch"));
            }
            blobs.push(blob);
        }
        if blobs.is_empty() {
            return Ok(out);
        }

        let srk = self.create_verified_srk()?;
        let res = (|| -> Result<(), Error> {
            for blob in blobs {
                let buf = self.unseal_persona_blob(&srk, &blob)?;
                out.insert(blob.persona, buf);
            }
            Ok(())
        })();
        let _ = self.client.flush_context(srk.handle);
        res?;
        Ok(out)
    }

    fn unseal_persona_blob(
        &mut self,
        srk: &CreatedPrimary,
        blob: &SealedPersonaBlob,
    ) -> Result<LockedBuf, Error> {
        let (item_handle, item_name) = self
            .client
            .load(
                srk.handle,
                &srk.name,
                &blob.out_private,
                &blob.out_public,
                Auth::empty_password(),
            )
            .map_err(map_tpm_err)?;
        let item_res = (|| -> Result<LockedBuf, Error> {
            let mut sess = self
                .client
                .start_auth_session(
                    Some((srk.handle, &self.pin.public)),
                    None,
                    TPM_SE_HMAC,
                    true,
                )
                .map_err(map_tpm_err)?;
            let sensitive = self.client.unseal(
                item_handle,
                &item_name,
                Auth::Session {
                    session: &mut sess,
                    auth_value: &[],
                    decrypt_cmd: false,
                    encrypt_resp: true,
                },
            );
            let _ = self.client.flush_context(sess.handle());
            let sensitive = sensitive.map_err(map_tpm_err)?;
            if sensitive.as_slice().len() != 32 {
                return Err(Error::Corrupt("persona secret length"));
            }
            Ok(LockedBuf::from_slice(sensitive.as_slice())?)
        })();
        let _ = self.client.flush_context(item_handle);
        item_res
    }

    /// Unseal a single persona's TPM wrapping secret from `<user_dir>/personas/<stem>.tpm`.
    pub fn unseal_persona_secret(
        &mut self,
        user_dir: &Path,
        persona: &str,
    ) -> Result<Option<LockedBuf>, Error> {
        if !valid_persona(persona) {
            return Err(Error::BadInput("persona"));
        }
        let stem = persona_file_stem(persona);
        let path = user_dir.join("personas").join(format!("{stem}.tpm"));
        if !path.exists() {
            return Ok(None);
        }
        let blob = SealedPersonaBlob::read_from(&path)?;
        if blob.persona != persona || persona_file_stem(&blob.persona) != stem {
            return Err(Error::Corrupt("persona.tpm stem mismatch"));
        }
        let srk = self.create_verified_srk()?;
        let res = self.unseal_persona_blob(&srk, &blob);
        let _ = self.client.flush_context(srk.handle);
        res.map(Some)
    }

    /// Recover all persona wrapping secrets from `<user_dir>/personas/*.rec` using `recovery`
    /// and re-seal them into `<stem>.tpm` on the active TPM (`tpm-boot.md` §4.2, §4.5).
    pub fn recover_persona_secrets(
        &mut self,
        user_dir: &Path,
        user: &str,
        recovery: &RootKey,
        rec_pub: Option<&[u8; 32]>,
    ) -> Result<HashMap<String, LockedBuf>, Error> {
        let dir = user_dir.join("personas");
        let mut out = HashMap::new();
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(Error::Io(e)),
        };

        let mut recovered = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            let Some(stem) = name_str.strip_suffix(".rec") else {
                continue;
            };
            let bytes = read_capped(&entry.path(), TPM_FILE_CAP)?;
            let (persona, secret) = open_persona_recovery(user, recovery, &bytes)?;
            if persona_file_stem(&persona) != stem {
                return Err(Error::Corrupt("persona.rec stem mismatch"));
            }
            recovered.push((persona, secret));
        }

        for (persona, secret) in recovered {
            let arr: [u8; 32] = secret
                .as_ref()
                .try_into()
                .map_err(|_| Error::Corrupt("persona secret length"))?;
            let (sec_buf, blob) = self.prepare_persona_secret(&persona, Some(arr))?;
            Self::write_persona_secret(user_dir, user, &blob, rec_pub, &sec_buf)?;
            out.insert(persona, sec_buf);
        }
        Ok(out)
    }

    /// Create a TPM-resident P-256 signing key under the pinned SRK (`tpm-boot.md` §4.5).
    ///
    /// Refuses with [`Error::TpmFirmwareUntrusted`] on known-bad TPM firmware (§4.6).
    pub fn create_p256_signing_key(&mut self) -> Result<SealedP256Key, Error> {
        if !self.allows_device_bound_signing() {
            return Err(Error::TpmFirmwareUntrusted);
        }
        let srk = self.create_verified_srk()?;
        let tmpl = TpmtPublic::signing_p256(Vec::new(), true);
        let created = self
            .client
            .create(
                srk.handle,
                &srk.name,
                &[],
                &[],
                &tmpl,
                Auth::empty_password(),
            )
            .map_err(map_tpm_err);
        let _ = self.client.flush_context(srk.handle);
        let created = created?;
        Ok(SealedP256Key {
            out_private: created.out_private,
            out_public: created.out_public,
        })
    }

    /// Sign a 32-byte SHA-256 `digest` inside the TPM with a [`SealedP256Key`], returning DER ECDSA.
    ///
    /// Refuses with [`Error::TpmFirmwareUntrusted`] on known-bad TPM firmware (§4.6).
    pub fn sign_p256(&mut self, key: &SealedP256Key, digest: &[u8; 32]) -> Result<Vec<u8>, Error> {
        if !self.allows_device_bound_signing() {
            return Err(Error::TpmFirmwareUntrusted);
        }
        let srk = self.create_verified_srk()?;
        let res = (|| {
            let (key_handle, key_name) = self
                .client
                .load(
                    srk.handle,
                    &srk.name,
                    &key.out_private,
                    &key.out_public,
                    Auth::empty_password(),
                )
                .map_err(map_tpm_err)?;
            let sign_res = (|| {
                let mut sess = self
                    .client
                    .start_auth_session(
                        Some((srk.handle, &self.pin.public)),
                        None,
                        TPM_SE_HMAC,
                        true,
                    )
                    .map_err(map_tpm_err)?;
                let sig = self
                    .client
                    .sign(
                        key_handle,
                        &key_name,
                        digest,
                        Auth::Session {
                            session: &mut sess,
                            auth_value: &[],
                            decrypt_cmd: true,
                            encrypt_resp: false,
                        },
                    )
                    .map_err(map_tpm_err);
                let _ = self.client.flush_context(sess.handle());
                sig
            })();
            let _ = self.client.flush_context(key_handle);
            sign_res
        })();
        let _ = self.client.flush_context(srk.handle);
        let sig = res?;

        let r = pad_p256_coord(&sig.r).map_err(map_tpm_err)?;
        let s = pad_p256_coord(&sig.s).map_err(map_tpm_err)?;
        let mut rs = [0u8; 64];
        rs[..32].copy_from_slice(&r);
        rs[32..64].copy_from_slice(&s);
        let ecdsa = Signature::from_slice(&rs).map_err(|_| Error::Corrupt("tpm ecdsa sig"))?;
        Ok(ecdsa.to_der().as_bytes().to_vec())
    }

    /// Borrow the underlying TPM client (for diagnostics / tests).
    pub fn client_mut(&mut self) -> &mut TpmClient<ArcaTransport> {
        &mut self.client
    }
}

/// Bind `arcad`'s machine store key to kernel FDE unlock (`K_arca_bind`,
/// `docs/spec/tessera-fde.md` §3.1) so `machine.tpm` cannot unseal standalone.
pub fn mix_machine_key_with_arca_bind(
    raw: &LockedBuf,
    k_arca_bind: &[u8; 32],
) -> Result<LockedBuf, Error> {
    let hk = Hkdf::<Sha256>::new(Some(k_arca_bind), raw.as_ref());
    let mut mixed = LockedBuf::zeroed(32)?;
    hk.expand(b"atrium-arca-machine-fde/v1", mixed.as_mut())
        .map_err(|_| Error::Unsealed)?;
    Ok(mixed)
}

/// Auto-discovered per-slot boot policy and manifest paths for A/B TPM2 `PolicyAuthorize`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredBootFiles {
    pub policy_path: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub sig_path: Option<PathBuf>,
    pub root_toml_path: Option<PathBuf>,
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Extract the canonical slot directory `<boot_dir>/<slot>` from `kern.bootfile`
/// (e.g. `/boot/kernel.B/kernel` -> `/boot/kernel.B`), rejecting traversal or invalid tokens.
pub fn parse_boot_slot_dir(boot_dir: &Path, bootfile: &str) -> Option<PathBuf> {
    let trimmed = bootfile.trim_end_matches('\0').trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.as_bytes().contains(&0) {
        return None;
    }
    let rel = Path::new(trimmed).strip_prefix(boot_dir).ok()?;
    let mut comps = rel.components();
    let slot_os = match comps.next() {
        Some(std::path::Component::Normal(s)) => s,
        _ => return None,
    };
    let mut rest_count = 0usize;
    for comp in comps {
        match comp {
            std::path::Component::Normal(_) => rest_count += 1,
            _ => return None,
        }
    }
    if rest_count == 0 {
        return None;
    }
    let slot = slot_os.to_str()?;
    if slot.is_empty()
        || slot.len() > 64
        || slot == "."
        || slot == ".."
        || !slot
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(boot_dir.join(slot))
}

/// Query FreeBSD's `kern.bootfile` sysctl into a bounded buffer.
pub fn query_kern_bootfile() -> Option<String> {
    #[cfg(target_os = "freebsd")]
    {
        let mut buf = [0u8; 256];
        let mut len = buf.len();
        // SAFETY: `"kern.bootfile\0"` is NUL-terminated, `buf` points to `len` writable bytes,
        // `oldp` and `newp` arguments follow `sysctlbyname(3)`, and `len` is bounded to 256 bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.bootfile".as_ptr(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 || len == 0 || len > buf.len() {
            return None;
        }
        let s = std::str::from_utf8(&buf[..len]).ok()?;
        let trimmed = s.trim_end_matches('\0').trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        None
    }
}

/// Locate `<slot_dir>/boot-post.policy` + `<slot_dir>/boot.manifest(.sig)` (preferring the
/// booted `kern.bootfile` slot, falling back to top-level `<boot_dir>/*`), and `root.toml`.
pub fn discover_slot_boot_files(
    boot_dir: &Path,
    bootfile: Option<&str>,
    root_toml_override: Option<&Path>,
    default_root_toml: &Path,
) -> Option<DiscoveredBootFiles> {
    let slot_dir = bootfile.and_then(|bf| parse_boot_slot_dir(boot_dir, bf));

    let policy_path = slot_dir
        .as_ref()
        .map(|d| d.join("boot-post.policy"))
        .filter(|p| is_regular_file(p))
        .or_else(|| {
            let p = boot_dir.join("boot-post.policy");
            is_regular_file(&p).then_some(p)
        })?;

    let (manifest_path, sig_path) = slot_dir
        .as_ref()
        .and_then(|d| {
            let m = d.join("boot.manifest");
            let s = d.join("boot.manifest.sig");
            (is_regular_file(&m) && is_regular_file(&s)).then_some((Some(m), Some(s)))
        })
        .unwrap_or_else(|| {
            let m = boot_dir.join("boot.manifest");
            let s = boot_dir.join("boot.manifest.sig");
            if is_regular_file(&m) && is_regular_file(&s) {
                (Some(m), Some(s))
            } else {
                (None, None)
            }
        });

    let root_toml_path = root_toml_override.map(Path::to_path_buf).or_else(|| {
        if is_regular_file(default_root_toml) {
            Some(default_root_toml.to_path_buf())
        } else {
            let p = boot_dir.join("root.toml");
            is_regular_file(&p).then_some(p)
        }
    });

    Some(DiscoveredBootFiles {
        policy_path,
        manifest_path,
        sig_path,
        root_toml_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_config_precedence_and_none_override() {
        assert_eq!(
            TpmConfig::from_env_vals(Some("unix:/tmp/s.sock"), Some("/dev/tpm0")),
            TpmConfig::Swtpm("unix:/tmp/s.sock".into())
        );
        assert_eq!(
            TpmConfig::from_env_vals(Some("none"), Some("/dev/tpm0")),
            TpmConfig::Disabled
        );
        assert_eq!(
            TpmConfig::from_env_vals(None, Some("/dev/tpm1")),
            TpmConfig::Device(PathBuf::from("/dev/tpm1"))
        );
        assert_eq!(
            TpmConfig::from_env_vals(None, Some("none")),
            TpmConfig::Disabled
        );
        #[cfg(target_os = "freebsd")]
        assert_eq!(
            TpmConfig::from_env_vals(None, None),
            TpmConfig::Device(PathBuf::from(DEFAULT_TPM_PATH))
        );
        #[cfg(not(target_os = "freebsd"))]
        assert_eq!(TpmConfig::from_env_vals(None, None), TpmConfig::Disabled);
    }

    #[test]
    fn boot_policy_roundtrip_and_bounds() {
        let sk = SigningKey::from_slice(&[0x33u8; 32]).unwrap();
        let pcrs = default_pcr_selection().unwrap();
        let pol = BootPolicyConfig::sign_with_key(
            &sk,
            pcrs,
            DEFAULT_POLICY_REF.to_vec(),
            vec![0x11u8; 32],
        )
        .unwrap();
        let enc = pol.to_bytes().unwrap();
        let dec = BootPolicyConfig::from_bytes(&enc).unwrap();
        assert_eq!(pol, dec);
        assert!(BootPolicyConfig::from_bytes(&enc[..enc.len() - 1]).is_err());
    }

    #[test]
    fn parse_boot_slot_dir_validates_and_rejects_traversal() {
        let boot = Path::new("/boot");
        assert_eq!(
            parse_boot_slot_dir(boot, "/boot/kernel.A/kernel"),
            Some(PathBuf::from("/boot/kernel.A"))
        );
        assert_eq!(
            parse_boot_slot_dir(boot, "/boot/kernel.B/kernel\0\0"),
            Some(PathBuf::from("/boot/kernel.B"))
        );
        assert_eq!(parse_boot_slot_dir(boot, "/boot/../tmp/kernel"), None);
        assert_eq!(parse_boot_slot_dir(boot, "/boot/kernel.A/../evil"), None);
        assert_eq!(parse_boot_slot_dir(boot, "/boot/kernel$bad/kernel"), None);
        assert_eq!(parse_boot_slot_dir(boot, "/boot/kernel.A"), None);
        assert_eq!(parse_boot_slot_dir(boot, "/other/kernel.A/kernel"), None);
        assert_eq!(parse_boot_slot_dir(boot, ""), None);
    }

    #[test]
    fn discover_slot_boot_files_prefers_slot_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let boot = dir.path().join("boot");
        let slot_a = boot.join("kernel.A");
        let slot_b = boot.join("kernel.B");
        let default_root = dir.path().join("etc/root.toml");
        fs::create_dir_all(&slot_a).unwrap();
        fs::create_dir_all(&slot_b).unwrap();
        fs::create_dir_all(default_root.parent().unwrap()).unwrap();

        // Missing policy -> None
        assert_eq!(
            discover_slot_boot_files(&boot, Some(&format!("{}/kernel.A/kernel", boot.display())), None, &default_root),
            None
        );

        // Top-level files present, slot B has per-slot overrides, default_root missing -> falls back to boot/root.toml
        fs::write(boot.join("boot-post.policy"), b"top-pol").unwrap();
        fs::write(boot.join("boot.manifest"), b"top-man").unwrap();
        fs::write(boot.join("boot.manifest.sig"), b"top-sig").unwrap();
        fs::write(boot.join("root.toml"), b"boot-root").unwrap();
        fs::write(slot_b.join("boot-post.policy"), b"b-pol").unwrap();
        fs::write(slot_b.join("boot.manifest"), b"b-man").unwrap();
        fs::write(slot_b.join("boot.manifest.sig"), b"b-sig").unwrap();

        let disc_b = discover_slot_boot_files(
            &boot,
            Some(&format!("{}/kernel.B/kernel", boot.display())),
            None,
            &default_root,
        )
        .unwrap();
        assert_eq!(disc_b.policy_path, slot_b.join("boot-post.policy"));
        assert_eq!(disc_b.manifest_path, Some(slot_b.join("boot.manifest")));
        assert_eq!(disc_b.sig_path, Some(slot_b.join("boot.manifest.sig")));
        assert_eq!(disc_b.root_toml_path, Some(boot.join("root.toml")));

        // Slot A has no slot files -> falls back to top-level boot files; default_root exists -> preferred over boot/root.toml
        fs::write(&default_root, b"etc-root").unwrap();
        let disc_a = discover_slot_boot_files(
            &boot,
            Some(&format!("{}/kernel.A/kernel", boot.display())),
            None,
            &default_root,
        )
        .unwrap();
        assert_eq!(disc_a.policy_path, boot.join("boot-post.policy"));
        assert_eq!(disc_a.manifest_path, Some(boot.join("boot.manifest")));
        assert_eq!(disc_a.sig_path, Some(boot.join("boot.manifest.sig")));
        assert_eq!(disc_a.root_toml_path, Some(default_root.clone()));

        // root_toml_override beats default_root
        let ovr_root = dir.path().join("override-root.toml");
        let disc_ovr = discover_slot_boot_files(&boot, None, Some(&ovr_root), &default_root).unwrap();
        assert_eq!(disc_ovr.root_toml_path, Some(ovr_root));

        // Symlinked slot policy/manifest are ignored
        #[cfg(unix)]
        {
            fs::remove_file(slot_b.join("boot-post.policy")).unwrap();
            fs::remove_file(slot_b.join("boot.manifest")).unwrap();
            std::os::unix::fs::symlink(boot.join("boot-post.policy"), slot_b.join("boot-post.policy"))
                .unwrap();
            std::os::unix::fs::symlink(boot.join("boot.manifest"), slot_b.join("boot.manifest"))
                .unwrap();
            let disc_sym = discover_slot_boot_files(
                &boot,
                Some(&format!("{}/kernel.B/kernel", boot.display())),
                None,
                &default_root,
            )
            .unwrap();
            assert_eq!(disc_sym.policy_path, boot.join("boot-post.policy"));
            assert_eq!(disc_sym.manifest_path, Some(boot.join("boot.manifest")));
        }
    }
}
