//! TPM 2.0 sealing, primary-key pinning, and NV rollback counter integration for `arcad` (`docs/spec/tpm-boot.md` §4, §8 P2).

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use arca_store::codec::{Reader as StoreReader, Writer as StoreWriter};
use arca_store::secret::LockedBuf;
use arca_store::Error;
use atrium_tpm::crypto::{
    nv_public_name, policy_authorize_ahash, sign_prehash_p256, verifying_key_to_point,
};
use atrium_tpm::transport::{DevTpm, SwtpmSpec, SwtpmTransport, TpmTransport, TransportKind};
use atrium_tpm::wire::{
    decode_pcr_selection_list, encode_pcr_selection_list, CapabilityData, CreatedPrimary,
    EcdsaSignature, NvPublic, PcrSelection, Reader as TpmReader, TpmtPublic, TpmsEccPoint,
    Writer as TpmWriter, MAX_DIGEST_SIZE, MAX_TPM2B_SIZE, TPMA_NV_WRITTEN, TPM_ALG_SHA256,
    TPM_CAP_HANDLES, TPM_RH_OWNER, TPM_SE_HMAC, TPM_SE_POLICY,
};
use atrium_tpm::{Auth, PrimaryKeyPin, TpmClient, TpmError};
use p256::ecdsa::SigningKey;
use zeroize::Zeroizing;

pub const DEFAULT_TPM_PATH: &str = "/dev/tpm0";
pub const DEFAULT_POLICY_REF: &[u8] = b"atrium-boot-v1";
const TPM_PIN_MAGIC: &[u8; 8] = b"ARCATPM1";
const MACHINE_TPM_MAGIC: &[u8; 8] = b"ARCAMAC1";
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
        let bytes = read_capped(path, TPM_FILE_CAP)?;
        Self::from_bytes(&bytes)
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
fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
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

    fn write_new_to(&self, path: &Path) -> Result<(), Error> {
        let pub_body = self.pin.public.encode_body().map_err(map_tpm_err)?;
        let mut w = StoreWriter::new();
        w.raw(TPM_PIN_MAGIC);
        w.bytes(&self.pin.name);
        w.bytes(&pub_body);
        w.u32(self.nv_index);
        create_new_private_atomic(path, &w.buf)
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

/// Check whether `dir` already contains TPM enrollment state.
pub fn has_enrolled_state(dir: &Path) -> bool {
    dir.join("tpm.pin").exists() || dir.join("machine.tpm").exists()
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
        };
        // Sanity-verify that the NV counter is readable over a pinned salted session.
        let _ = rt.read_nv_counter()?;
        Ok(rt)
    }

    pub fn nv_index(&self) -> u32 {
        self.nv_index
    }

    pub fn pin(&self) -> &PrimaryKeyPin {
        &self.pin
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

    /// Seal the 32-byte machine store root key under `PolicyAuthorize` + signed PCR policy
    /// and persist `<dir>/machine.tpm` (`0600`, `O_EXCL`).
    pub fn seal_machine_key(
        &mut self,
        dir: &Path,
        key: &[u8; 32],
        external_policy: Option<&BootPolicyConfig>,
    ) -> Result<(), Error> {
        let policy = match external_policy {
            Some(p) => p.clone(),
            None => generate_ephemeral_signed_policy(&mut self.client)?,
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
        let mac_path = dir.join("machine.tpm");
        let mut blob = SealedMachineBlob::read_from(&mac_path)?;
        let active_policy = match override_policy {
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
        if override_policy.is_some() && active_policy != blob.policy {
            blob.policy = active_policy;
            blob.write_replace_to(&mac_path)?;
        }
        Ok(key)
    }

    /// Compute a trial `PolicyPCR` digest for `pcrs` against the live TPM's current PCRs.
    pub fn compute_current_pcr_digest(&mut self, pcrs: &[PcrSelection]) -> Result<Vec<u8>, Error> {
        self.client
            .compute_policy_pcr_digest(&[], pcrs)
            .map_err(map_tpm_err)
    }

    /// Borrow the underlying TPM client (for diagnostics / tests).
    pub fn client_mut(&mut self) -> &mut TpmClient<ArcaTransport> {
        &mut self.client
    }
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
}
