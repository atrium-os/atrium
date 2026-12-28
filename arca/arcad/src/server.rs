//! Request handling: one pure function from (label, op, body) to a reply,
//! so every rule is testable without sockets.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use arca_store::codec::{Reader, Writer};
use arca_store::model::{caps, valid_user};
use arca_store::secret::LockedBuf;
use arca_store::{flags, Access, KdfParams, Class, Error, ItemId, Kind, LockState, NewItem, Provenance, Recipient, RootKey, Scheme, Shape, Store};
use ed25519_dalek::{Signer, SigningKey};

use crate::courier::{app_persona, CourierLabel};
use crate::label::Label;
use crate::proto::{broker_op, courier_op, op, sb_op, share_op, ssh_op, status, volume_op, MAX_SIGN_MSG};
use crate::share::ShareLabel;

/// Storage partition for existing generic app operations. S/MIME uses
/// the attested launch persona carried by the app's label.
pub const PERSONA: &str = "main";

/// The machine store's user and persona (arca.md §6.4). It lives in
/// `<dir>/machine`, apart from `<dir>/users/*`, so no login can name it.
pub const MACHINE_USER: &str = "_machine";
pub const MACHINE_PERSONA: &str = "machine";

pub struct State {
    mail_leases: HashMap<[u8; 16], mail_refresh::Lease>,
    dir: PathBuf,
    /// The parameters new users get. Tests lower it; shipped builds use
    /// [`KdfParams::NO_TPM`] until TPM sealing lands (A4).
    /// Set at the start only: a store is saved with the ones answered just
    /// before it was made.
    pub kdf_default: KdfParams,
    /// None: the file is damaged ([`salt_seed`]).
    salt_seed: Option<[u8; 32]>,
    stores: HashMap<String, Store>,
    audit: Option<File>,
    handles: crate::handles::Handles,
    tickets: crate::tickets::Tickets,
    pub mail_sign_ins: crate::oauth::Sessions,
    #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
    pub legacy_smime_registry: Option<PathBuf>,
    #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
    legacy_smime_pending: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
    legacy_smime_management: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The machine store (arca.md §6.4): open from boot, for services.
    machine: Option<Store>,
    /// Unrecorded trails' cookie jars: in memory only (`crate::jar`).
    jars: crate::jar::Jars,
    /// Unix seconds; tests move it to expire cookies.
    pub clock: fn() -> u64,
    /// The most Recently deleted keeps for one Arca persona and class, at
    /// most `caps::ITEMS_PER_GROUP` (one group); tests lower it.
    pub keep_deleted_max: usize,
    /// Passwords' reused sign-ins, per person, worked out at a listing's
    /// first page and used by its later pages for a short while.
    pub(crate) pw_reused: HashMap<String, (std::time::Instant, std::collections::HashSet<ItemId>)>,
    /// Set only by [`State::handle_verified`], for the one request it runs:
    /// Sigillum verified the user for this use of a verify-each-use item.
    verified: bool,
    /// The kernel keyring (`/dev/tesserakeys`), opened at start; `None`:
    /// the volume ops answer `UNSUPPORTED`.
    pub keyring: Option<Box<dyn crate::volume::Keyring>>,
    /// Key-group keys (tessera-encryption.md §5.4, E4.6) loaded for each
    /// user's personas: `(persona, key_id)` pairs dropped when that persona or
    /// the user's whole store locks, so their folders lock with them. Sticks'
    /// keys aren't here: sticks are unmounted at the lock screen already
    /// (device-assignment.md §4.6).
    group_keys: HashMap<String, Vec<(String, [u8; 16])>>,
    /// A first-boot restore in progress (backup.md §15.7).
    restore: Option<restore::HeldRestore>,
    /// The store copy GK_STORE is handing out: user, disk, sealed copy, when.
    store_copy: Option<(String, [u8; 16], Vec<u8>, std::time::Instant)>,
    /// TPM 2.0 configuration (`tpm-boot.md` §4, §8 P2).
    tpm_config: crate::tpm::TpmConfig,
    /// Optional external signed boot PCR policy (`PolicyAuthorize`).
    boot_policy: Option<crate::tpm::BootPolicyConfig>,
    /// Optional P5 release-bound `BootPolicy` (`ATRMBPL2`).
    boot_policy_v2: Option<atrium_tpm::BootPolicy>,
    /// Optional `root.toml` + signed boot manifest trust anchor for P5.
    boot_trust: Option<crate::tpm::BootTrustConfig>,
    /// Latched if loading configured boot policy/manifest files failed (fail closed).
    boot_config_failed: bool,
    /// Active TPM runtime (pinned primary key + NV rollback counter).
    tpm: Option<crate::tpm::TpmRuntime>,
    /// Latched when an enrolled TPM store or pinned key fails validation.
    tpm_failed: bool,
    /// Wrong passcodes in a row, per store.
    guesses: crate::guess::Guesses,
}

fn system_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A reply body. Secret bodies stay in locked memory up to the socket.
pub enum Body {
    Plain(Vec<u8>),
    Secret(LockedBuf),
}

impl Body {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Body::Plain(v) => v,
            Body::Secret(b) => b.as_ref(),
        }
    }
}

pub struct Reply {
    pub status: u8,
    pub body: Body,
}

fn reply(status: u8) -> Reply {
    Reply { status, body: Body::Plain(Vec::new()) }
}

fn ok(body: Vec<u8>) -> Reply {
    Reply { status: status::OK, body: Body::Plain(body) }
}

fn map_err(e: Error) -> Reply {
    reply(match e {
        Error::Denied => status::DENIED,
        Error::Locked => status::LOCKED,
        Error::NeedsVerification => status::NEEDS_VERIFICATION,
        Error::Full => status::FULL,
        Error::BadInput(_) | Error::BadRecipient => status::MALFORMED,
        Error::WrongRootKey => status::WRONG_ROOT,
        Error::Exists => status::EXISTS,
        Error::TpmLockout => status::TPM_LOCKOUT,
        Error::RecoveryRequired => status::RECOVERY_REQUIRED,
        Error::TpmFirmwareUntrusted => status::TPM_FIRMWARE_UNTRUSTED,
        Error::Io(_) | Error::Corrupt(_) | Error::Unsealed | Error::Rollback => status::INTERNAL,
    })
}

/// Bail out of a handler with a reply.
macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return map_err(e),
        }
    };
}

/// [`tri`] in a function that answers `Result<_, Reply>`.
macro_rules! tri_r {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return Err(map_err(e)),
        }
    };
}

fn malformed() -> Reply {
    reply(status::MALFORMED)
}

fn class_for_app(v: u8) -> Result<Class, Reply> {
    match Class::from_u8(v) {
        // Verify-each-use: each use passes Sigillum's VERIFY_USER first
        // (crate::verify, sigillum.md §8).
        Ok(c) => Ok(c),
        Err(_) => Err(malformed()),
    }
}

fn print_pin_binding<'a>(r: &mut Reader<'a>) -> Result<(&'a str, &'a str, [u8; 32], &'a str), Error> {
    let user = r.str(caps::USER)?;
    let persona = r.str(caps::PERSONA)?;
    let key = r.array::<32>()?;
    let uuid = r.str(36)?;
    if !valid_user(user) || !arca_store::model::valid_persona(persona) || uuid.len() != 36
        || !uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(Error::BadRecipient);
    }
    Ok((user, persona, key, uuid))
}

mod mail_refresh;

/// Random bytes of this machine's, in arcad's folder `dir`, that the salts of
/// new stores come from. Made at the first start and never again: a store is
/// opened with the salt answered before it was made, so a seed that is there
/// but can't be read is an error, not a reason for a new one.
fn salt_seed(dir: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let path = dir.join("salt-seed");
    match std::fs::read(&path) {
        Ok(b) => return b.try_into().map_err(|_| std::io::Error::other("salt-seed is not 32 bytes")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(std::io::Error::other)?;
    write_whole(&path, &seed)?;
    Ok(seed)
}

/// `bytes` at `path`, 0600: all of them or, after a crash, none; there for
/// good once this returns. For arcad's own 0700 folders: the temporary name
/// beside it is a fixed one.
fn write_whole(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(path.parent().unwrap_or(path))?.sync_all()
}

impl State {
    /// `dir` holds one store directory per user, plus `audit.log`.
    pub fn new(dir: PathBuf) -> std::io::Result<State> {
        std::fs::DirBuilder::new().recursive(true).create(&dir)?;
        let audit = OpenOptions::new().create(true).append(true).mode(0o600).open(dir.join("audit.log")).ok();
        let salt_seed = salt_seed(&dir)
            .inspect_err(|e| eprintln!("arcad: salt-seed: {e}: no new store can be made; the ones there are not affected"))
            .ok();
        Ok(State {
            salt_seed,
            mail_leases: Default::default(),
            mail_sign_ins: Default::default(),
            #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
            legacy_smime_registry: None,
        #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
            legacy_smime_pending: None,
            #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
            legacy_smime_management: None,
            dir,
            kdf_default: KdfParams::NO_TPM,
            stores: HashMap::new(),
            audit,
            handles: Default::default(),
            tickets: Default::default(),
            machine: None,
            jars: Default::default(),
            clock: system_now,
            keep_deleted_max: caps::ITEMS_PER_GROUP,
            pw_reused: HashMap::new(),
            verified: false,
            keyring: None,
            group_keys: HashMap::new(),
            restore: None,
            store_copy: None,
            tpm_config: crate::tpm::TpmConfig::Disabled,
            boot_policy: None,
            boot_policy_v2: None,
            boot_trust: None,
            boot_config_failed: false,
            tpm: None,
            tpm_failed: false,
            guesses: Default::default(),
        })
    }

    /// Configure the TPM transport (`ARCA_TPM_PATH` / `ARCA_TPM_SWTPM` / `Disabled`).
    pub fn set_tpm_config(&mut self, cfg: crate::tpm::TpmConfig) {
        self.tpm_config = cfg;
    }

    /// Supply an external signed boot PCR policy for `PolicyAuthorize`.
    pub fn set_boot_policy(&mut self, policy: crate::tpm::BootPolicyConfig) {
        self.boot_policy = Some(policy);
        self.boot_policy_v2 = None;
    }

    /// Supply a P5 `BootPolicy` (`ATRMBPL2`) for `PolicyAuthorize`.
    pub fn set_boot_policy_v2(&mut self, policy: atrium_tpm::BootPolicy) {
        self.boot_policy = Some(crate::tpm::BootPolicyConfig::from_boot_policy(&policy));
        self.boot_policy_v2 = Some(policy);
    }

    /// Supply `root.toml` + signed boot manifest for P5 `PolicyAuthorize` enforcement.
    pub fn set_boot_trust(&mut self, trust: crate::tpm::BootTrustConfig) {
        self.boot_trust = Some(trust);
    }

    /// Latch a boot policy/manifest configuration load error so `open_machine` fails closed.
    pub fn fail_boot_config(&mut self) {
        self.boot_config_failed = true;
    }

    /// Whether a TPM runtime is active for this `State`.
    pub fn has_tpm(&self) -> bool {
        self.tpm.is_some()
    }

    /// Borrow the active TPM runtime (for tests and diagnostics).
    pub fn tpm_runtime_mut(&mut self) -> Option<&mut crate::tpm::TpmRuntime> {
        self.tpm.as_mut()
    }

    fn ensure_tpm(&mut self) -> Result<bool, Error> {
        if self.tpm.is_some() {
            return Ok(true);
        }
        if self.tpm_failed {
            return Err(Error::Unsealed);
        }
        let enrolled = crate::tpm::has_enrolled_state(&self.dir);
        match crate::tpm::connect_transport(&self.tpm_config) {
            Ok(Some(client)) => match crate::tpm::TpmRuntime::open_or_enroll(client, &self.dir) {
                Ok(rt) => {
                    self.tpm = Some(rt);
                    Ok(true)
                }
                Err(e) => {
                    self.tpm_failed = true;
                    Err(e)
                }
            },
            Ok(None) => {
                if enrolled {
                    eprintln!(
                        "arcad: TPM-enrolled state exists in {}, but no TPM is available; failing closed",
                        self.dir.display()
                    );
                    self.tpm_failed = true;
                    return Err(Error::Unsealed);
                }
                Ok(false)
            }
            Err(e) => {
                self.tpm_failed = true;
                Err(e)
            }
        }
    }

    fn read_tpm_counter(&mut self) -> Result<Option<u64>, Error> {
        if !self.ensure_tpm()? {
            return Ok(None);
        }
        let Some(rt) = self.tpm.as_mut() else {
            return Ok(None);
        };
        Ok(Some(rt.read_nv_counter()?))
    }

    /// Increment the TPM NV rollback counter on security-critical commits and
    /// record the new value in every open store header (`tpm-boot.md` §4.4).
    fn bump_rollback_counter(&mut self) -> Result<(), Error> {
        if !self.ensure_tpm()? {
            return Ok(());
        }
        let Some(rt) = self.tpm.as_mut() else {
            return Ok(());
        };
        let new_c = rt.increment_nv_counter()?;
        if let Some(m) = self.machine.as_mut() {
            if m.state() != LockState::Sealed {
                m.set_rollback_counter(new_c)?;
            }
        }
        for store in self.stores.values_mut() {
            if store.state() != LockState::Sealed {
                store.set_rollback_counter(new_c)?;
            }
        }
        Ok(())
    }

    fn is_user_tpm_enrolled(&self, user: &str) -> bool {
        if user == MACHINE_USER {
            return false;
        }
        self.user_dir(user).join("user.tpm").exists()
            || self.stores.get(user).is_some_and(|s| s.is_tpm_enrolled())
    }

    /// Ensure `persona` has a TPM-sealed wrapping secret installed on a TPM-enrolled
    /// user store before adding groups to it (`tpm-boot.md` §4.5).
    fn ensure_persona_secret(&mut self, user: &str, persona: &str) -> Result<(), Error> {
        if user == MACHINE_USER || !self.is_user_tpm_enrolled(user) {
            return Ok(());
        }
        if self.stores.get(user).is_some_and(|s| s.has_persona_secret(persona)) {
            return Ok(());
        }
        let user_dir = self.user_dir(user);
        let rec_pub = self.stores.get(user).and_then(|s| s.recovery_pubkey());
        let unlocked = self
            .stores
            .get(user)
            .is_some_and(|s| s.state() == LockState::Unlocked);
        if !unlocked {
            return Ok(());
        }
        if !self.ensure_tpm()? {
            return Err(Error::Unsealed);
        }
        let rt = self.tpm.as_mut().ok_or(Error::Unsealed)?;
        let (secret, blob) = rt.prepare_persona_secret(persona, None)?;
        crate::tpm::TpmRuntime::write_persona_secret(
            &user_dir,
            user,
            &blob,
            rec_pub.as_ref(),
            &secret,
        )?;
        if let Some(store) = self.stores.get_mut(user) {
            store.rotate_persona_secret(persona, secret)?;
        }
        Ok(())
    }

    /// Rotate `persona`'s TPM wrapping secret by re-creating its sealed object,
    /// re-wrapping any surviving groups, and bumping the NV rollback counter
    /// (`tpm-boot.md` §4.5, `tessera-encryption.md` §9).
    fn rotate_persona_wrapping_secret(&mut self, user: &str, persona: &str) -> Result<(), Error> {
        if user == MACHINE_USER {
            return Err(Error::Denied);
        }
        if !self.is_user_tpm_enrolled(user) {
            return Ok(());
        }
        let Some(state) = self.stores.get(user).map(|s| s.state()) else {
            return Err(Error::Locked);
        };
        if state != LockState::Unlocked {
            return Err(Error::Locked);
        }
        if !self.ensure_tpm()? {
            return Err(Error::Unsealed);
        }
        let user_dir = self.user_dir(user);
        let rec_pub = self.stores.get(user).and_then(|s| s.recovery_pubkey());
        let (secret, blob) = {
            let rt = self.tpm.as_mut().ok_or(Error::Unsealed)?;
            rt.prepare_persona_secret(persona, None)?
        };
        let store = self.stores.get_mut(user).ok_or(Error::Locked)?;
        store.rotate_persona_secret(persona, LockedBuf::from_slice(secret.as_ref())?)?;
        crate::tpm::TpmRuntime::write_persona_secret(
            &user_dir,
            user,
            &blob,
            rec_pub.as_ref(),
            &secret,
        )?;
        self.bump_rollback_counter()?;
        Ok(())
    }

    fn mail_begin(&mut self, user: &str, publisher: &[u8; 32], app: &str, body: &[u8], renewing: bool) -> Reply {
        let (ids, body) = if renewing {
            let Some((ids, address)) = body.split_first_chunk::<32>() else { return malformed() };
            (Some(*ids), address)
        } else { (None, body) };
        let Ok(address) = std::str::from_utf8(body) else { return malformed() };
        if !address.is_empty() && (address.len() > caps::ACCOUNT || !address.contains('@') || address.chars().any(|c| c.is_control() || c.is_whitespace())) { return malformed(); }
        if app != "org.atrium.mail" { return reply(status::DENIED); }
        if self.mail_sign_ins.registration.is_none() { return reply(status::UNSUPPORTED); }
        if self.mail_sign_ins.mail_publisher.as_ref() != Some(publisher) { return reply(status::DENIED); }
        if !self.stores.get(user).is_some_and(|s| s.state() == LockState::Unlocked) { return reply(status::LOCKED); }
        let start = if let Some(ids) = ids {
            let persona = app_persona(publisher, app);
            let (_, version) = tri!(mail_refresh::renewal_owner(&self.stores[user], &persona, address, &ids));
            self.mail_sign_ins.begin_for(user, address, Some((ids, version)))
        } else { self.mail_sign_ins.begin(user, address) };
        match start {
            Ok(handle) => ok(handle.to_vec()),
            Err(code) => reply(code),
        }
    }

    fn mail_claim(&mut self, user: &str, body: &[u8]) -> Reply {
        let Ok(handle) = body.try_into() else { return malformed(); };
        match self.mail_sign_ins.claim(user, handle) {
            Some(url) => ok(url.as_bytes().to_vec()),
            None => reply(status::DENIED),
        }
    }

    /// Run a request that answered `NEEDS_VERIFICATION` again, after
    /// Sigillum's `VERIFY_USER` for it succeeded: the store gets one
    /// `UserVerified`, for this request only.
    pub fn handle_verified(&mut self, who: &Label, op: u16, body: &[u8]) -> Reply {
        self.verified = true;
        let r = self.handle(who, op, body);
        self.verified = false;
        r
    }

    /// What to ask Sigillum about a request that answered
    /// `NEEDS_VERIFICATION`: the user, and the item's description for the
    /// sheet. Only an app's own verify-each-use item, by the ops that use one.
    pub fn verify_prompt(&self, who: &Label, op: u16, body: &[u8]) -> Option<(String, String)> {
        if let Label::Passwords { user, .. } = who {
            return self.passwords_prompt(user, op, body).map(|d| (user.clone(), d));
        }
        if *who == Label::PrintBroker && op == crate::proto::ws_op::WS_ASK {
            let (label, inner, rest) = Self::read_ws_ask(body)?;
            return self.verify_prompt(&label, inner, rest);
        }
        if let Label::Workspace { user, workspace, .. } = who {
            let words = self.passwords_prompt(user, op, body)?;
            return Some((user.clone(), format!("Workspace \u{201c}{workspace}\u{201d} asks: {words}")));
        }
        if let Label::Courier(c) = who {
            let Recipient::Endpoint { host, .. } = &c.endpoint else { return None };
            let store = self.stores.get(&c.user)?;
            let who = Access { persona: &c.persona, recipient: &c.endpoint };
            let names: Vec<String> = self
                .fill_items(c, op, body)?
                .iter()
                .filter_map(|id| store.meta(id, &who).ok())
                .filter(|m| m.class == Class::VerifyEachUse)
                .map(|m| format!("\u{201c}{}\u{201d}", m.account))
                .collect();
            return (!names.is_empty()).then(|| (c.user.clone(), format!("{} for {host}", names.join(", "))));
        }
        if let Label::Service(name) = who {
            if name == crate::ssh::SERVICE && op == ssh_op::SA_SIGN {
                let mut r = Reader::new(body);
                let user = r.str(caps::USER).ok()?;
                let persona = r.str(caps::PERSONA).ok()?;
                let workspace = r.str(64).ok()?;
                let id = ItemId(r.array::<16>().ok()?);
                r.bytes(MAX_SIGN_MSG).ok()?;
                r.end().ok()?;
                let store = self.stores.get(user).filter(|s| s.state() == LockState::Unlocked)?;
                let recipient = Recipient::Service(name.clone());
                let meta = store.meta(&id, &Access { persona, recipient: &recipient }).ok()?;
                return (crate::ssh::is_key(meta.kind) && meta.class == Class::VerifyEachUse
                    && crate::ssh::granted(&meta.scope, workspace))
                    .then(|| (user.into(), format!("workspace {workspace}: {}", meta.account)));
            }
            if matches!(op, volume_op::GK_ADOPT | volume_op::GK_DROP) && name == "dispensatord" {
                let mut r = Reader::new(body);
                let user = r.str(caps::USER).ok()?.to_string();
                let persona = r.str(caps::PERSONA).ok()?;
                let disk = r.array::<16>().ok()?;
                r.end().ok()?;
                // The disk by arcad's own name for it, so the sheet can't
                // name another disk than the one the copy is scoped to.
                let disk = self.disk_name(&user, &disk)?;
                let q = |s: &str| format!("\u{201c}{}\u{201d}", passwords::sheet_text(s));
                return Some(if op == volume_op::GK_ADOPT {
                    // Where it can be restored, said before the press: a
                    // store with the recovery key's backup key also writes
                    // the envelope a new computer opens (backup.md §15).
                    let anywhere = self.stores.get(&user).is_some_and(|s| s.recovery_pubkey().is_some() && s.has_backup_auth());
                    let whereto = if anywhere { "on this computer, or on a new one with your recovery key" } else { "on this computer only" };
                    (user, format!("Back up {} to the backup disk {}? It can be restored {whereto}.", q(persona), q(&disk)))
                } else {
                    (user, format!("Stop backing up {} to the backup disk {}", q(persona), q(&disk)))
                });
            }
            if !matches!(op, volume_op::VK_FORGET | volume_op::VK_OLDER | volume_op::VK_CURRENT) || !crate::volume::SERVICES.contains(&name.as_str()) {
                return None;
            }
            let mut r = Reader::new(body);
            let user = r.str(caps::USER).ok()?.to_string();
            let persona = r.str(caps::PERSONA).ok()?.to_string();
            let key_id = r.array::<16>().ok()?;
            let store = if user == MACHINE_USER { self.machine.as_ref()? } else { self.stores.get(&user)? };
            let m = Self::volume_item(store, &persona, &key_id).ok()??;
            if op == volume_op::VK_OLDER {
                return Some((user, format!("Open an older copy of \u{201c}{}\u{201d} read-only", m.account)));
            }
            if op == volume_op::VK_CURRENT {
                return Some((user, format!("Use this older copy of \u{201c}{}\u{201d} as current", m.account)));
            }
            return Some((user, format!("Forget the key of \u{201c}{}\u{201d}", m.account)));
        }
        let (Label::App { user, publisher, app_id, .. } | Label::WebBroker { user, publisher, app_id } | Label::FileManager { user, publisher, app_id }) = who else { return None };
        if !matches!(op, op::PUBKEY | op::SIGN | op::RELEASE) || body.len() < 16 {
            return None;
        }
        let me = Recipient::app(*publisher, app_id).ok()?;
        let id = ItemId(body[..16].try_into().ok()?);
        let m = self.stores.get(user)?.meta(&id, &Access { persona: PERSONA, recipient: &me }).ok()?;
        (m.class == Class::VerifyEachUse).then(|| (user.clone(), format!("\u{201c}{}\u{201d} for {app_id}", m.account)))
    }

    pub fn handle(&mut self, who: &Label, op: u16, body: &[u8]) -> Reply {
        let mut item: Option<ItemId> = None;
        let r = match who {
            #[cfg(all(feature = "legacy-jmap-worker", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
            Label::App { user, publisher, app_id, persona } if matches!(op, op::MAIL_FIXTURE_INSTANCE | op::MAIL_FIXTURE_REVOKE) => {
                if self.legacy_smime_registry.is_none() || user != integration::SYNTHETIC_USER
                    || app_id != smime::MAIL || persona.as_deref() != Some("work")
                    || *publisher == crate::label::UNSIGNED_PUBLISHER
                    || self.mail_sign_ins.mail_publisher.as_ref() != Some(publisher)
                {
                    reply(status::DENIED)
                } else if let Some(store) = self.stores.get_mut(user) {
                    integration::mail_account_request(store, &self.dir, *publisher, op, body)
                } else {
                    reply(status::LOCKED)
                }
            }
            Label::App { user, publisher, app_id, persona } if matches!(op, op::MAIL_SMIME_UNWRAP | op::MAIL_SMIME_CERTS) => {
                if app_id == smime::MAIL && *publisher != crate::label::UNSIGNED_PUBLISHER
                    && self.mail_sign_ins.mail_publisher.as_ref() == Some(publisher)
                {
                    if op == op::MAIL_SMIME_CERTS {
                        self.smime_certs(user, persona.as_deref(), body)
                    } else {
                        self.smime_unwrap(user, persona.as_deref(), body, &mut item)
                    }
                } else {
                    reply(status::DENIED)
                }
            }
            Label::App { user, publisher, app_id, .. } if matches!(op, op::MAIL_SIGN_IN | op::MAIL_REAUTH) => self.mail_begin(user, publisher, app_id, body, op == op::MAIL_REAUTH),
            Label::App { user, publisher, app_id, .. } if op == op::MAIL_SIGN_IN_CANCEL => {
                if app_id != "org.atrium.mail" || Some(publisher) != self.mail_sign_ins.mail_publisher.as_ref() { return reply(status::DENIED); }
                let Ok(ticket) = body.try_into() else { return malformed() };
                if self.mail_sign_ins.cancel(user, ticket) { ok(vec![]) } else { reply(status::DENIED) }
            }
            Label::App { user, publisher, app_id, .. } if op == op::MAIL_SIGN_IN_RESULT => {
                if app_id != "org.atrium.mail" || Some(publisher) != self.mail_sign_ins.mail_publisher.as_ref() { return reply(status::DENIED); }
                let mut r = Reader::new(body);
                let (Ok(ticket), Ok(address)) = (r.array::<16>(), r.str(caps::ACCOUNT)) else { return malformed() };
                if r.end().is_err() { return malformed(); }
                self.mail_sign_ins.result(user, &ticket, address).map_or_else(|| reply(status::DENIED), |ids| ok(ids.to_vec()))
            }
            Label::WebBroker { user, .. } if op == broker_op::W_MAIL_SIGN_IN => self.mail_claim(user, body),
            Label::App { user, publisher, app_id, .. } => match Recipient::app(*publisher, app_id) {
                Ok(me) => self.app_op(user, &me, op, body, &mut item),
                Err(_) => reply(status::UNKNOWN_PEER),
            },
            Label::WebBroker { user, .. } if op == broker_op::W_TICKET => self.broker_ticket(user, body),
            Label::WebBroker { user, .. } if op == broker_op::W_FORGET => self.broker_forget(user, body),
            Label::WebBroker { user, publisher, app_id } if op == broker_op::W_HANDLE_FOR => self.broker_handle_for(user, publisher, app_id, body),
            Label::WebBroker { user, .. } if op == broker_op::W_SIGN_OUT => self.broker_sign_out(user, body),
            Label::WebBroker { user, .. } if op == broker_op::W_ACCOUNTS => self.broker_accounts(user, body),
            Label::WebBroker { user, .. } if op == broker_op::W_SCRIPT_COOKIES => self.broker_script_cookies(user, body),
            Label::WebBroker { user, .. } if op == broker_op::W_SCRIPT_SET_COOKIE => self.broker_script_set_cookie(user, body),
            Label::WebBroker { user, .. } if matches!(op, broker_op::W_DBSC_CREATE | broker_op::W_DBSC_SIGN | broker_op::W_DBSC_PUBKEY | broker_op::W_DBSC_DELETE) => {
                self.broker_dbsc(user, op, body, &mut item)
            }
            Label::WebBroker { user, publisher, app_id } => match Recipient::app(*publisher, app_id) {
                Ok(me) => self.app_op(user, &me, op, body, &mut item),
                Err(_) => reply(status::UNKNOWN_PEER),
            },
            Label::FileManager { user, publisher, app_id } => match Recipient::app(*publisher, app_id) {
                Ok(me) if (0xA0..=0xA3).contains(&op) => self.file_manager_op(user, &me, op, body, &mut item),
                Ok(me) => self.app_op(user, &me, op, body, &mut item),
                Err(_) => reply(status::UNKNOWN_PEER),
            },
            Label::Share(sl) => self.share_op(sl, op, body, &mut item),
            Label::Vestibulum
                if matches!(
                    op,
                    crate::proto::fde_op::FDE_STATUS | crate::proto::fde_op::FDE_IMPORT
                ) =>
            {
                self.fde_op("atrium-oobe", op, body, &mut item)
            }
            Label::Vestibulum if (0xE0..=0xE6).contains(&op) => reply(status::DENIED),
            Label::Vestibulum => self.vestibulum_op(op, body),
            Label::TrustedUi => self.ui_op(op, body, &mut item),
            Label::Passwords { user, persona } if (crate::proto::pw_op::FIRST..=crate::proto::pw_op::LAST).contains(&op) => {
                self.passwords_op(user, persona.as_deref(), op, body, &mut item)
            }
            Label::Passwords { .. } => reply(status::DENIED),
            Label::Courier(c) => self.courier_op(c, op, body, &mut item),
            Label::Service(name) if name == crate::passkey::SIGILLUM && (0x90..=0x92).contains(&op) => {
                self.passkey_op(op, body, &mut item)
            }
            Label::Service(name) if op == crate::proto::volume_op::GK_NAMES => self.gk_names(name, body),
            Label::Service(name) if op == crate::proto::volume_op::GK_STORE => self.gk_store(name, body),
            Label::Service(name) if (0xB0..=0xBF).contains(&op) => self.volume_op(name, op, body, &mut item),
            Label::Service(name) if name == crate::ssh::SERVICE && (0xC0..=0xC9).contains(&op) => self.ssh_op(op, body, &mut item),
            Label::Service(name) if name == sb_op::SERVICE && (0xD0..=0xD3).contains(&op) => {
                self.secure_boot_op(op, body, &mut item)
            }
            Label::Service(name)
                if crate::proto::fde_op::SERVICES.contains(&name.as_str())
                    && (0xE0..=0xE6).contains(&op) =>
            {
                self.fde_op(name, op, body, &mut item)
            }
            Label::Service(name) => self.service_op(name, op, body, &mut item),
            Label::PrintWorker if op == op::TAKE_PRINT_PIN => self.take_print_pin(body),
            Label::PrintWorker if op == op::TAKE_PRINT_LOGIN => self.take_print_login(body),
            Label::Setup if (crate::proto::rs_op::FIRST..=crate::proto::rs_op::LAST).contains(&op) => self.restore_op(op, body),
            Label::Setup => reply(status::DENIED),
            Label::PrintBroker if op == op::PRINT_LOGIN_GRANT => self.print_login_grant(body),
            Label::PrintBroker if op == crate::proto::ws_op::WS_ASK => match Self::read_ws_ask(body) {
                Some((label, inner, rest)) => return self.handle(&label, inner, rest),
                None => malformed(),
            },
            Label::Workspace { user, persona, workspace } if (crate::proto::pw_op::FIRST..=crate::proto::pw_op::LAST).contains(&op) => {
                self.workspace_pw(user, persona, workspace, op, body, &mut item)
            }
            Label::Workspace { .. } => reply(status::DENIED),
            Label::PrintWorker | Label::PrintBroker => reply(status::DENIED),
            Label::Unknown => reply(status::UNKNOWN_PEER),
        };
        self.audit(who, op, item.as_ref(), r.status);
        r
    }

    /// One line per request: who, what, which item, the outcome. Never a
    /// value, a key or an account name (arca.md §10).
    fn audit(&mut self, who: &Label, op: u16, item: Option<&ItemId>, st: u8) {
        let Some(f) = self.audit.as_mut() else { return };
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let who = match who {
            Label::App { user, publisher, app_id, .. } => {
                let p: String = publisher[..6].iter().map(|b| format!("{b:02x}")).collect();
                format!("app:{app_id}/{p}@{user}")
            }
            Label::WebBroker { user, app_id, .. } => format!("broker:{app_id}@{user}"),
            Label::FileManager { user, app_id, .. } => format!("files:{app_id}@{user}"),
            Label::Share(sl) => match &sl.share {
                Recipient::Share { proto, host, port, .. } => format!("share:{}:{host}:{port}@{}", proto.name(), sl.user),
                _ => "share:?".into(),
            },
            Label::Vestibulum => "vestibulum".into(),
            Label::TrustedUi => "ui".into(),
            Label::Passwords { user, persona } => format!("passwords:{}@{user}", persona.as_deref().unwrap_or("personal")),
            Label::Service(n) => format!("service:{n}"),
            Label::Courier(c) => match &c.endpoint {
                Recipient::Endpoint { scheme, host, port, .. } if scheme.is_mail() => format!("courier:{}://{host}:{port}/{}@{}", scheme.name(), c.persona, c.user),
                Recipient::Endpoint { host, port, .. } => format!("courier:{host}:{port}/{}@{}", c.persona, c.user),
                _ => "courier:?".into(),
            },
            Label::PrintWorker => "prelum-ipp".into(),
            Label::PrintBroker => "root".into(),
            Label::Setup => "setup".into(),
            Label::Workspace { user, persona, workspace } => format!("workspace:{workspace}:{persona}@{user}"),
            Label::Unknown => "unknown".into(),
        };
        let item = item.map(|i| i.hex()).unwrap_or_else(|| "-".into());
        let _ = writeln!(f, "{t} {who} op={op:#06x} item={item} status={st}");
    }

    // ── apps ─────────────────────────────────────────────────────────────

    fn app_op(&mut self, user: &str, me: &Recipient, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        if !matches!(
            op,
            op::MINT | op::PUBKEY | op::SIGN | op::STORE | op::RELEASE | op::LIST | op::DELETE | op::STORE_FOR | op::LIST_FOR | op::KEEP_FOR | op::DELETE_FOR | op::DH_X25519
        ) {
            return reply(status::DENIED);
        }
        let verified = std::mem::take(&mut self.verified);
        let uv = || verified.then(arca_store::UserVerified::vouched_by_vestibulum);
        if !self.stores.contains_key(user) {
            return reply(status::LOCKED);
        }
        if matches!(op, op::MINT | op::STORE) {
            tri!(self.ensure_persona_secret(user, PERSONA));
        } else if matches!(op, op::STORE_FOR | op::KEEP_FOR) {
            if let Recipient::App { publisher, app_id } = me {
                tri!(self.ensure_persona_secret(user, &app_persona(publisher, app_id)));
            }
        }
        let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
        let who = Access { persona: PERSONA, recipient: me };
        let mut r = Reader::new(body);
        let mut id = |r: &mut Reader<'_>| -> Result<ItemId, Reply> {
            let i = ItemId(r.array::<16>().map_err(|_| malformed())?);
            *item = Some(i);
            Ok(i)
        };
        macro_rules! field {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => return malformed(),
                }
            };
        }
        macro_rules! rep {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(r) => return r,
                }
            };
        }
        match op {
            op::MINT => {
                let kind = field!(r.u16());
                let class = rep!(class_for_app(field!(r.u8())));
                let account = field!(r.str(caps::ACCOUNT));
                field!(r.end());
                let kind = match Kind::from_u16(kind) {
                    Ok(k @ Kind::Ed25519) => k,
                    // A WireGuard key is used at every handshake, every two
                    // minutes: never "verify each use" (vpn.md §4.3).
                    Ok(k @ Kind::WireGuardKey) if class != Class::VerifyEachUse => k,
                    _ => return reply(status::UNSUPPORTED),
                };
                let seed = tri!(LockedBuf::random(32).map_err(Error::Io));
                let pk = public_of(kind, &seed);
                let m = tri!(store.add(NewItem {
                    persona: PERSONA,
                    recipient: me.clone(),
                    class,
                    kind,
                    provenance: Provenance::AppMinted,
                    account,
                    scope: b"",
                    value: seed.as_ref(),
                }));
                *item = Some(m.id);
                let mut w = Writer::new();
                w.raw(&m.id.0);
                w.raw(&pk);
                ok(w.buf)
            }
            op::PUBKEY | op::SIGN => {
                let i = rep!(id(&mut r));
                let msg = if op == op::SIGN { field!(r.bytes(MAX_SIGN_MSG)) } else { &[][..] };
                field!(r.end());
                let (m, seed) = tri!(store.release(&i, &who, uv()));
                if op == op::PUBKEY && m.kind == Kind::WireGuardKey {
                    return ok(public_of(m.kind, &seed).to_vec());
                }
                if m.kind != Kind::Ed25519 {
                    return reply(status::UNSUPPORTED);
                }
                let sk = signing_key(&seed);
                drop(seed);
                if op == op::PUBKEY {
                    ok(sk.verifying_key().to_bytes().to_vec())
                } else {
                    ok(sk.sign(msg).to_bytes().to_vec())
                }
            }
            op::DH_X25519 => {
                let i = rep!(id(&mut r));
                let point = field!(r.array::<32>());
                field!(r.end());
                let (m, secret) = tri!(store.release(&i, &who, uv()));
                if m.kind != Kind::WireGuardKey {
                    return reply(status::UNSUPPORTED);
                }
                match x25519(&secret, &point) {
                    Some(shared) => ok(shared.to_vec()),
                    None => malformed(),
                }
            }
            op::STORE => {
                let kind = field!(r.u16());
                let class = rep!(class_for_app(field!(r.u8())));
                let account = field!(r.str(caps::ACCOUNT));
                let value = field!(r.bytes(caps::VALUE));
                field!(r.end());
                let Ok(kind) = Kind::from_u16(kind) else { return malformed() };
                if kind.shape() != Shape::Bearer || matches!(kind, Kind::BluetoothKey | Kind::WifiCredential) {
                    // Keys are minted inside Arca, never imported by an app;
                    // bond keys and Wi-Fi credentials are the machine
                    // store's (§6.4).
                    return reply(status::UNSUPPORTED);
                }
                let m = tri!(store.add(NewItem {
                    persona: PERSONA,
                    recipient: me.clone(),
                    class,
                    kind,
                    provenance: Provenance::AppMinted,
                    account,
                    scope: b"",
                    value,
                }));
                *item = Some(m.id);
                ok(m.id.0.to_vec())
            }
            op::RELEASE => {
                let i = rep!(id(&mut r));
                field!(r.end());
                let m = tri!(store.meta(&i, &who));
                if m.kind.shape() == Shape::Key {
                    return reply(status::NOT_RELEASABLE);
                }
                if m.flags & flags::APP_HELD_GRANTED == 0 {
                    return reply(status::GRANT_REQUIRED);
                }
                let (_, v) = tri!(store.release(&i, &who, uv()));
                let mut out = tri!(LockedBuf::zeroed(4 + v.len()).map_err(Error::Io));
                out.as_mut()[..4].copy_from_slice(&(v.len() as u32).to_le_bytes());
                out.as_mut()[4..].copy_from_slice(v.as_ref());
                Reply { status: status::OK, body: Body::Secret(out) }
            }
            op::STORE_FOR => {
                let kind = field!(r.u16());
                let class = rep!(class_for_app(field!(r.u8())));
                let account = field!(r.str(caps::ACCOUNT));
                let endpoint = field!(crate::proto::read_endpoint_any(&mut r));
                let value = field!(r.bytes(caps::VALUE));
                field!(r.end());
                let Ok(kind) = Kind::from_u16(kind) else { return malformed() };
                // Cookies are the server's to set, through its courier.
                if kind.shape() != Shape::Bearer || kind == Kind::Cookie {
                    return reply(status::UNSUPPORTED);
                }
                let Recipient::App { publisher, app_id } = me else { return reply(status::DENIED) };
                let m = tri!(store.add(NewItem {
                    persona: &app_persona(publisher, app_id),
                    recipient: endpoint,
                    class,
                    kind,
                    provenance: Provenance::AppMinted,
                    account,
                    scope: b"",
                    value,
                }));
                *item = Some(m.id);
                ok(m.id.0.to_vec())
            }
            op::KEEP_FOR => {
                let h = field!(r.array::<16>());
                let class = rep!(class_for_app(field!(r.u8())));
                let account = field!(r.str(caps::ACCOUNT)).to_string();
                let n = field!(r.u8()) as usize;
                if n == 0 || n > op::KEEP_FOR_MAX {
                    return malformed();
                }
                let mut endpoints = Vec::with_capacity(n);
                for _ in 0..n {
                    endpoints.push(field!(crate::proto::read_endpoint_any(&mut r)));
                }
                field!(r.end());
                let Recipient::App { publisher, app_id } = me else { return reply(status::DENIED) };
                // The field's handle, for exactly this app (a mismatch burns it).
                let Some(e) = self.handles.take(&h, user, PERSONA, me) else { return reply(status::DENIED) };
                let value = match e.source {
                    crate::handles::Source::Pending(v) => v,
                    crate::handles::Source::Item(src) => {
                        *item = Some(src);
                        tri!(store.release(&src, &who, uv())).1
                    }
                };
                let persona = app_persona(publisher, app_id);
                let mut out = Vec::with_capacity(16 * n);
                for ep in endpoints {
                    let m = tri!(store.add(NewItem {
                        persona: &persona,
                        recipient: ep,
                        class,
                        kind: Kind::Password,
                        provenance: Provenance::AppMinted,
                        account: &account,
                        scope: b"",
                        value: value.as_ref(),
                    }));
                    *item = Some(m.id);
                    out.extend_from_slice(&m.id.0);
                }
                ok(out)
            }
            op::LIST | op::LIST_FOR => {
                let (persona, recipient) = if op == op::LIST_FOR {
                    let ep = field!(crate::proto::read_endpoint_any(&mut r));
                    let Recipient::App { publisher, app_id } = me else { return reply(status::DENIED) };
                    (app_persona(publisher, app_id), ep)
                } else {
                    (PERSONA.to_string(), me.clone())
                };
                field!(r.end());
                let items = tri!(store.list(&Access { persona: &persona, recipient: &recipient }));
                let mut w = Writer::new();
                w.u32(items.len() as u32);
                for m in items {
                    w.raw(&m.id.0);
                    w.u16(m.kind as u16);
                    w.u8(m.class as u8);
                    w.u32(m.flags);
                    w.str(&m.account);
                }
                ok(w.buf)
            }
            op::DELETE => {
                let i = rep!(id(&mut r));
                field!(r.end());
                tri!(store.delete(&i, &who));
                ok(Vec::new())
            }
            op::DELETE_FOR => {
                let ep = field!(crate::proto::read_endpoint_any(&mut r));
                let i = rep!(id(&mut r));
                field!(r.end());
                let Recipient::App { publisher, app_id } = me else { return reply(status::DENIED) };
                let persona = app_persona(publisher, app_id);
                *item = Some(i);
                tri!(store.delete(&i, &Access { persona: &persona, recipient: &ep }));
                ok(Vec::new())
            }
            _ => reply(status::DENIED),
        }
    }

    // ── the machine store ────────────────────────────────────────────────

    /// Open the machine store (arca.md §6.4), creating it and its key on
    /// first boot. When a TPM 2.0 is present (`tpm-boot.md` §4.3, §8 P2),
    /// seals the machine root key via `PolicyAuthorize` + signed PCR policy,
    /// migrates/overwrites plain `machine.key`, pins the SRK, and enforces
    /// the NV monotonic rollback counter (§4.4). Falls back to Tier N
    /// (`<dir>/machine.key`) only when no TPM is present and no TPM-enrolled
    /// store exists.
    pub fn open_machine(&mut self) -> Result<(), Error> {
        use std::io::Read;
        if self.boot_config_failed {
            return Err(Error::Unsealed);
        }
        let dir = self.dir.join("machine");
        let key_path = self.dir.join("machine.key");
        let mac_tpm_path = self.dir.join("machine.tpm");
        let has_store_dir =
            dir.join("header").exists() || (dir.exists() && std::fs::read_dir(&dir)?.next().is_some());

        let has_tpm = self.ensure_tpm()?;
        if has_tpm {
            let nv_counter = self.read_tpm_counter()?.ok_or(Error::Unsealed)?;
            let was_enrolled_machine = mac_tpm_path.exists();
            let raw = if was_enrolled_machine {
                let policy = self.boot_policy.clone();
                let policy_v2 = self.boot_policy_v2.clone();
                let trust = self.boot_trust.clone();
                let rt = self.tpm.as_mut().ok_or(Error::Unsealed)?;
                let key = rt.unseal_machine_key_with_trust(
                    &self.dir,
                    policy.as_ref(),
                    policy_v2.as_ref(),
                    trust.as_ref(),
                )?;
                if key_path.exists() {
                    let _ = crate::tpm::shred_and_remove(&key_path);
                }
                key
            } else if key_path.exists() {
                let mut key = LockedBuf::zeroed(32)?;
                {
                    let mut f = File::open(&key_path)?;
                    f.read_exact(key.as_mut())?;
                    if f.read(&mut [0u8; 1])? != 0 {
                        return Err(Error::Corrupt("machine.key length"));
                    }
                }
                let arr: [u8; 32] = key.as_ref().try_into().map_err(|_| Error::Corrupt("machine.key length"))?;
                let policy = self.boot_policy.clone();
                let policy_v2 = self.boot_policy_v2.clone();
                let trust = self.boot_trust.clone();
                let rt = self.tpm.as_mut().ok_or(Error::Unsealed)?;
                rt.seal_machine_key_with_trust(
                    &self.dir,
                    &arr,
                    policy.as_ref(),
                    policy_v2.as_ref(),
                    trust.as_ref(),
                )?;
                crate::tpm::shred_and_remove(&key_path)?;
                eprintln!(
                    "arcad: migrated machine store key to TPM (PolicyAuthorize); removed {}",
                    key_path.display()
                );
                key
            } else if has_store_dir {
                return Err(Error::Unsealed);
            } else {
                let mut key = LockedBuf::random(32)?;
                let tpm_rnd = {
                    let rt = self.tpm.as_mut().ok_or(Error::Unsealed)?;
                    rt.get_random_32()?
                };
                for (dst, src) in key.as_mut().iter_mut().zip(tpm_rnd.iter()) {
                    *dst ^= *src;
                }
                let arr: [u8; 32] = key.as_ref().try_into().map_err(|_| Error::Corrupt("machine key length"))?;
                let policy = self.boot_policy.clone();
                let policy_v2 = self.boot_policy_v2.clone();
                let trust = self.boot_trust.clone();
                let rt = self.tpm.as_mut().ok_or(Error::Unsealed)?;
                rt.seal_machine_key_with_trust(
                    &self.dir,
                    &arr,
                    policy.as_ref(),
                    policy_v2.as_ref(),
                    trust.as_ref(),
                )?;
                key
            };

            let raw = self.apply_fde_arca_bind(raw)?;
            let root = RootKey::from_bytes(raw.as_ref())?;
            drop(raw);
            let store = if has_store_dir {
                let mut s = Store::open(&dir, MACHINE_USER)?;
                if was_enrolled_machine {
                    s.check_rollback(nv_counter)?;
                }
                s.unlock(&root)?;
                if s.rollback_counter() < nv_counter {
                    s.set_rollback_counter(nv_counter)?;
                }
                s
            } else {
                let mut s = Store::create(&dir, MACHINE_USER, &root)?;
                s.set_rollback_counter(nv_counter)?;
                s
            };
            self.machine = Some(store);
            return Ok(());
        }

        // Tier N: no TPM present and no TPM-enrolled state on disk.
        let mut raw = LockedBuf::zeroed(32)?;
        match File::open(&key_path) {
            Ok(mut f) => {
                f.read_exact(raw.as_mut())?;
                if f.read(&mut [0u8; 1])? != 0 {
                    return Err(Error::Corrupt("machine.key length"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if has_store_dir {
                    return Err(Error::Unsealed);
                }
                getrandom::getrandom(raw.as_mut()).map_err(std::io::Error::other)?;
                let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&key_path)?;
                f.write_all(raw.as_ref())?;
                f.sync_all()?;
                File::open(&self.dir)?.sync_all()?;
            }
            Err(e) => return Err(Error::Io(e)),
        }
        eprintln!(
            "arcad: WARNING the machine store's key is a file ({}), not TPM-sealed: root on this machine can read Bluetooth bonds",
            key_path.display()
        );
        let raw = self.apply_fde_arca_bind(raw)?;
        let root = RootKey::from_bytes(raw.as_ref())?;
        drop(raw);
        let store = if has_store_dir {
            let mut s = Store::open(&dir, MACHINE_USER)?;
            s.unlock(&root)?;
            s
        } else {
            Store::create(&dir, MACHINE_USER, &root)?
        };
        self.machine = Some(store);
        Ok(())
    }

    /// A system service's own items in the machine store: the app ops'
    /// wire, class after boot only, values released to the service itself
    /// (it hands them to hardware: a controller asks for a link key within
    /// milliseconds).
    // ── Tessera volume keys (tessera-encryption.md §4.3) ─────────────────

    /// The owner's store and persona for a volume op: a user's store only
    /// while unlocked (`LOCKED` otherwise) unless `while_locked`; the
    /// machine store under its own persona.
    fn volume_store(&mut self, user: &str, persona: &str, while_locked: bool) -> Result<&mut Store, Reply> {
        if user == MACHINE_USER {
            if persona != MACHINE_PERSONA {
                return Err(reply(status::DENIED));
            }
            return self.machine.as_mut().ok_or_else(|| reply(status::LOCKED));
        }
        if !valid_user(user) || !arca_store::model::valid_persona(persona) {
            return Err(malformed());
        }
        let store = self.stores.get_mut(user).ok_or_else(|| reply(status::LOCKED))?;
        if store.is_persona_locked(persona) {
            return Err(reply(status::LOCKED));
        }
        match store.state() {
            LockState::Unlocked => Ok(store),
            LockState::Locked if while_locked => Ok(store),
            _ => Err(reply(status::LOCKED)),
        }
    }

    /// The volume key item with this key id, if the owner holds one.
    fn volume_item(store: &Store, persona: &str, key_id: &[u8; 16]) -> Result<Option<arca_store::ItemMeta>, Error> {
        let me = Recipient::service(crate::volume::RECIPIENT)?;
        let who = Access { persona, recipient: &me };
        Ok(store.list(&who)?.into_iter().find(|m| {
            m.kind == Kind::VolumeKey && crate::volume::decode_scope(&m.scope).is_some_and(|(k, _, _)| &k == key_id)
        }))
    }

    fn note_group_key(&mut self, user: &str, persona: &str, key_id: [u8; 16]) {
        let ids = self.group_keys.entry(user.to_string()).or_default();
        if !ids.iter().any(|(p, k)| p == persona && k == &key_id) {
            ids.push((persona.to_string(), key_id));
        }
    }

    /// The name a disk's own key was minted with (its VK item, in any of
    /// the user's personas), or None when the user holds no key for it.
    fn disk_name(&self, user: &str, disk: &[u8; 16]) -> Option<String> {
        let me = Recipient::service(crate::volume::RECIPIENT).ok()?;
        let store = self.stores.get(user).filter(|s| s.state() == LockState::Unlocked)?;
        store.personas_for(&me).into_iter().find_map(|p| {
            store.list(&Access { persona: &p, recipient: &me }).ok()?.into_iter().find_map(|m| {
                let (_, u, g) = crate::volume::decode_scope(&m.scope).filter(|_| m.kind == Kind::VolumeKey)?;
                (u == *disk && g == 0).then_some(m.account)
            })
        })
    }

    /// GK_LOAD: the copies of the user's group keys for this backup disk,
    /// loaded for every unlocked persona that has one.
    /// GK_STORE: the person's store copy for a backup disk, by parts.
    fn gk_store(&mut self, name: &str, body: &[u8]) -> Reply {
        use crate::proto::volume_op::{STORE_HOLD_SECS, STORE_PART};
        let mut r = Reader::new(body);
        let (Ok(user), Ok(disk), Ok(offset), Ok(())) = (r.str(caps::USER), r.array::<16>(), r.u32(), r.end()) else {
            return malformed();
        };
        if name != "dispensatord" || user == MACHINE_USER || !valid_user(user) {
            return reply(status::DENIED);
        }
        if offset == 0 {
            self.store_copy = None;
            let store = match self.stores.get(user) {
                Some(s) if s.state() == LockState::Unlocked => s,
                Some(_) | None => return reply(status::LOCKED),
            };
            if store.recovery_pubkey().is_none() {
                return reply(status::DENIED);
            }
            let Some(k) = tri!(store.backup_auth()) else { return reply(status::DENIED) };
            let counter = store.rollback_counter();
            let sealed_personas = store.secret_personas();
            let header = tri!(store.backup_header());
            let files = tri!(restore::read_store_dir(&self.user_dir(user), header));
            let made_ns = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
            let c = crate::horreum::StoreCopy { user: user.to_string(), made_ns, counter, sealed_personas, files };
            let blob = tri!(crate::horreum::seal_store_copy(&c, &disk, k.as_ref()));
            self.store_copy = Some((user.to_string(), disk, blob, std::time::Instant::now()));
        }
        let Some((u, d, blob, at)) = &self.store_copy else { return reply(status::DENIED) };
        if u != user || *d != disk || at.elapsed().as_secs() >= STORE_HOLD_SECS || offset as usize > blob.len() {
            return reply(status::DENIED);
        }
        let end = (offset as usize + STORE_PART).min(blob.len());
        let mut out = (blob.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(&blob[offset as usize..end]);
        if end == blob.len() {
            self.store_copy = None;
        }
        ok(out)
    }

    /// GK_NAMES: the MAC of a backup disk's folder names, for dispensatord.
    fn gk_names(&mut self, name: &str, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let (Ok(user), Ok(disk), Ok(group), Ok(names), Ok(())) =
            (r.str(caps::USER), r.array::<16>(), r.u64(), r.str(crate::proto::volume_op::NAMES_MAX), r.end())
        else {
            return malformed();
        };
        if name != "dispensatord" || user == MACHINE_USER || !valid_user(user) {
            return reply(status::DENIED);
        }
        let store = match self.stores.get(user) {
            Some(s) if s.state() == LockState::Unlocked => s,
            Some(_) | None => return reply(status::LOCKED),
        };
        let Some(k) = tri!(store.backup_auth()) else { return reply(status::DENIED) };
        ok(tri!(crate::horreum::names_mac(k.as_ref(), &disk, group, names)).to_vec())
    }

    fn gk_load(&mut self, name: &str, user: &str, r: &mut Reader) -> Reply {
        use crate::volume::{decode_copy_scope, owner_label, LoadInfo, RECIPIENT, VALUE_LEN};
        let (Ok(disk), Ok(())) = (r.array::<16>(), r.end()) else { return malformed() };
        if name != "dispensatord" || user == MACHINE_USER || !valid_user(user) {
            return reply(status::DENIED);
        }
        let me = tri!(Recipient::service(RECIPIENT));
        let personas = match self.stores.get(user) {
            Some(s) if s.state() == LockState::Unlocked => s.personas_for(&me),
            Some(_) | None => return reply(status::LOCKED),
        };
        let mut found = Vec::new();
        for persona in personas {
            // A locked persona's copy stays out until it is unlocked
            // (V_UNLOCK_PERSONA loads it then).
            let Ok(store) = self.volume_store(user, &persona, false) else { continue };
            let who = Access { persona: &persona, recipient: &me };
            for m in tri!(store.list(&who)) {
                let Some((key_id, d, group, _)) = decode_copy_scope(&m.scope).filter(|_| m.kind == Kind::VolumeKey) else { continue };
                if d != disk {
                    continue;
                }
                let (_, v) = tri!(store.release(&m.id, &who, None));
                if v.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                found.push((persona.clone(), key_id, group, v));
            }
        }
        let mut out = (found.len() as u32).to_le_bytes().to_vec();
        for (persona, key_id, group, v) in found {
            let info = LoadInfo { key_id, uuid: disk, group, high_water: 0, owner_uid: 0, owner_label: owner_label(user, &persona), older_read_only: false, restored: false };
            let key: &[u8; 32] = v.as_ref()[..32].try_into().unwrap();
            match self.keyring.as_mut().unwrap().load(&info, key) {
                Ok(()) => {}
                Err(e) if e == libc::EEXIST => {}
                Err(_) => return reply(status::INTERNAL),
            }
            self.note_group_key(user, &persona, key_id);
            out.extend_from_slice(&key_id);
            out.extend_from_slice(&group.to_le_bytes());
        }
        ok(out)
    }

    /// GK_ADOPT and GK_DROP (backup.md §13.2), both on the person's
    /// verified press.
    #[allow(clippy::too_many_arguments)]
    fn gk_adopt_or_drop(&mut self, name: &str, op: u16, user: &str, persona: &str, disk: [u8; 16], verified: bool, item: &mut Option<ItemId>) -> Reply {
        use crate::volume::{decode_copy_scope, decode_scope, encode_copy_scope, owner_label, LoadInfo, RECIPIENT, VALUE_LEN};
        if name != "dispensatord" || user == MACHINE_USER {
            return reply(status::DENIED);
        }
        let me = tri!(Recipient::service(RECIPIENT));
        let store = match self.volume_store(user, persona, false) {
            Ok(s) => s,
            Err(r) => return r,
        };
        let who = Access { persona, recipient: &me };
        let metas = tri!(store.list(&who));
        let copy = metas.iter().filter(|m| m.kind == Kind::VolumeKey).find_map(|m| decode_copy_scope(&m.scope).filter(|&(_, d, _, _)| d == disk).map(|c| (m.clone(), c)));
        if op == volume_op::GK_DROP {
            let Some((m, (key_id, ..))) = copy else { return reply(status::DENIED) };
            *item = Some(m.id);
            if !verified {
                return reply(status::NEEDS_VERIFICATION);
            }
            tri!(store.delete(&m.id, &who));
            tri!(self.rotate_persona_wrapping_secret(user, persona));
            if let Some(ids) = self.group_keys.get_mut(user) {
                ids.retain(|(_, k)| k != &key_id);
            }
            return match self.keyring.as_mut().unwrap().drop_key(&key_id) {
                Ok(()) => ok(Vec::new()),
                Err(e) if e == libc::ENOENT => ok(Vec::new()),
                Err(_) => reply(status::INTERNAL),
            };
        }
        // The persona's folders' key: exactly one key group.
        let homes: Vec<_> = metas.iter().filter(|m| m.kind == Kind::VolumeKey).filter_map(|m| decode_scope(&m.scope).filter(|&(_, _, g)| g != 0).map(|s| (m, s))).collect();
        let [(home, (home_key_id, home_uuid, group))] = homes[..] else { return reply(status::UNSUPPORTED) };
        *item = Some(home.id);
        if !verified {
            return reply(status::NEEDS_VERIFICATION);
        }
        let (key_id, value, new) = match copy {
            Some((m, (k, _, g, h))) => {
                if g != group || h != home_uuid {
                    return reply(status::INTERNAL);
                }
                let (_, v) = tri!(store.release(&m.id, &who, None));
                (k, v, None)
            }
            None => {
                let mut key_id = [0u8; 16];
                if getrandom::getrandom(&mut key_id).is_err() {
                    return reply(status::INTERNAL);
                }
                let (_, hv) = tri!(store.release(&home.id, &who, None));
                if hv.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                let mut v = tri!(LockedBuf::zeroed(VALUE_LEN).map_err(Error::Io));
                v.as_mut()[..32].copy_from_slice(&hv.as_ref()[..32]);
                let account = format!("{} (backup disk)", home.account);
                let m = tri!(store.add(NewItem {
                    persona,
                    recipient: me.clone(),
                    class: Class::AfterFirstUnlock,
                    kind: Kind::VolumeKey,
                    provenance: Provenance::ArcaGenerated,
                    account: &account,
                    scope: &encode_copy_scope(&key_id, &disk, group, &home_uuid),
                    value: v.as_ref(),
                }));
                (key_id, v, Some(m.id))
            }
        };
        if value.len() != VALUE_LEN {
            return reply(status::INTERNAL);
        }
        let info = LoadInfo { key_id, uuid: disk, group, high_water: 0, owner_uid: 0, owner_label: owner_label(user, persona), older_read_only: false, restored: false };
        let key: &[u8; 32] = value.as_ref()[..32].try_into().unwrap();
        match self.keyring.as_mut().unwrap().load(&info, key) {
            Ok(()) => {}
            Err(e) if e == libc::EEXIST => {}
            Err(_) => {
                // Not usable: don't keep a copy the kernel never saw.
                if let (Some(id), Ok(s)) = (new, self.volume_store(user, persona, false)) {
                    let _ = s.delete(&id, &Access { persona, recipient: &me });
                }
                return reply(status::INTERNAL);
            }
        }
        self.note_group_key(user, persona, key_id);
        let mut out = key_id.to_vec();
        out.extend_from_slice(&group.to_le_bytes());
        out.extend_from_slice(&home_uuid);
        // The envelope a new computer restores from (backup.md §15 B4a),
        // when the store has a recovery key to seal to and its backup key.
        let store = match self.volume_store(user, persona, false) {
            Ok(s) => s,
            Err(r) => return r,
        };
        if let (Some(rec_pub), Some(k_auth)) = (store.recovery_pubkey(), tri!(store.backup_auth())) {
            // First the disk's recovery-key slot (B4b), from the disk's own
            // key, the one its sheet named.
            let Some((p, disk_item, disk_key_id)) = store.personas_for(&me).into_iter().find_map(|p| {
                store.list(&Access { persona: &p, recipient: &me }).ok()?.into_iter().find_map(|m| {
                    let (k, u, g) = decode_scope(&m.scope).filter(|_| m.kind == Kind::VolumeKey)?;
                    (u == disk && g == 0).then_some((p.clone(), m.id, k))
                })
            }) else {
                return reply(status::DENIED);
            };
            let (_, vk) = tri!(store.release(&disk_item, &Access { persona: &p, recipient: &me }, None));
            if vk.len() != VALUE_LEN {
                return reply(status::INTERNAL);
            }
            out.extend_from_slice(&tri!(crate::horreum::make_vk_slot(&vk.as_ref()[..32], &disk, &disk_key_id, &rec_pub, k_auth.as_ref())));
            let e = crate::horreum::Envelope {
                user: user.to_string(),
                persona: persona.to_string(),
                group,
                key_id: home_key_id,
                key_uuid: home_uuid,
                key: tri!(LockedBuf::from_slice(key).map_err(Error::Io)),
            };
            out.extend_from_slice(&tri!(crate::horreum::seal_envelope(&e, &disk, &rec_pub, k_auth.as_ref())));
        }
        ok(out)
    }

    fn volume_op(&mut self, name: &str, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        use crate::volume::{decode_scope, encode_scope, owner_label, LoadInfo, RECIPIENT, SERVICES, VALUE_LEN};
        let verified = std::mem::take(&mut self.verified);
        if !SERVICES.contains(&name) {
            return reply(status::DENIED);
        }
        // A removed persona's items go whether or not there is a keyring.
        if self.keyring.is_none() && !matches!(op, volume_op::PERSONA_DESTROY | volume_op::PERSONA_ROTATE) {
            return reply(status::UNSUPPORTED);
        }
        let mut r = Reader::new(body);
        macro_rules! field {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => return malformed(),
                }
            };
        }
        let user = field!(r.str(caps::USER)).to_string();
        if op == volume_op::VK_FIND {
            // A stick was plugged in: which of the user's personas, if any,
            // holds its key (§7.2). Not the machine store: sticks are a
            // person's.
            let key_id = field!(r.array::<16>());
            let uuid = field!(r.array::<16>());
            let group = field!(r.u64());
            field!(r.end());
            let me = tri!(Recipient::service(RECIPIENT));
            if user == MACHINE_USER || !valid_user(&user) {
                return reply(status::DENIED);
            }
            let personas = match self.stores.get(&user) {
                Some(s) if s.state() == LockState::Unlocked => s.personas_for(&me),
                Some(_) | None => return reply(status::LOCKED),
            };
            for persona in personas {
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { continue };
                // The scope the key was made for, exactly, or nothing.
                if decode_scope(&m.scope) != Some((key_id, uuid, group)) {
                    return reply(status::DENIED);
                }
                *item = Some(m.id);
                let (_, v) = tri!(store.release(&m.id, &Access { persona: &persona, recipient: &me }, None));
                if v.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                let high_water = u64::from_le_bytes(v.as_ref()[32..].try_into().unwrap());
                let info = LoadInfo { key_id, uuid, group, high_water, owner_uid: 0, owner_label: owner_label(&user, &persona), older_read_only: false, restored: false };
                let key: &[u8; 32] = v.as_ref()[..32].try_into().unwrap();
                // The persona, then the name the stick was given (the item's
                // account), for Scrinium and the bar to call it by.
                let mut answer = persona.into_bytes();
                answer.push(0);
                answer.extend_from_slice(m.account.as_bytes());
                return match self.keyring.as_mut().unwrap().load(&info, key) {
                    Ok(()) => ok(answer),
                    Err(e) if e == libc::EEXIST => ok(answer),
                    Err(_) => reply(status::INTERNAL),
                };
            }
            return reply(status::DENIED);
        }
        if op == volume_op::GK_LOAD {
            return self.gk_load(name, &user, &mut r);
        }
        let persona = field!(r.str(caps::PERSONA)).to_string();
        let me = tri!(Recipient::service(RECIPIENT));
        let label = owner_label(&user, &persona);
        match op {
            volume_op::GK_ADOPT | volume_op::GK_DROP => {
                let disk = field!(r.array::<16>());
                field!(r.end());
                // Only a disk this person's Arca holds the key of.
                if self.disk_name(&user, &disk).is_none() {
                    return reply(status::DENIED);
                }
                self.gk_adopt_or_drop(name, op, &user, &persona, disk, verified, item)
            }
            volume_op::VK_MINT => {
                let uuid = field!(r.array::<16>());
                let group = field!(r.u64());
                let account = field!(r.str(volume_op::LABEL_MAX)).to_string();
                field!(r.end());
                let mut key_id = [0u8; 16];
                if getrandom::getrandom(&mut key_id).is_err() {
                    return reply(status::INTERNAL);
                }
                let mut value = tri!(LockedBuf::zeroed(VALUE_LEN).map_err(Error::Io));
                if getrandom::getrandom(&mut value.as_mut()[..32]).is_err() {
                    return reply(status::INTERNAL);
                }
                if let Err(r) = self.volume_store(&user, &persona, false) {
                    return r;
                }
                tri!(self.ensure_persona_secret(&user, &persona));
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let m = tri!(store.add(NewItem {
                    persona: &persona,
                    recipient: me.clone(),
                    class: Class::AfterFirstUnlock,
                    kind: Kind::VolumeKey,
                    provenance: Provenance::ArcaGenerated,
                    account: &account,
                    scope: &encode_scope(&key_id, &uuid, group),
                    value: value.as_ref(),
                }));
                *item = Some(m.id);
                let info = LoadInfo { key_id, uuid, group, high_water: 0, owner_uid: 0, owner_label: label, older_read_only: false, restored: false };
                let key: &[u8; 32] = value.as_ref()[..32].try_into().unwrap();
                if self.keyring.as_mut().unwrap().load(&info, key).is_err() {
                    // Not usable: don't keep a key the kernel never saw.
                    if let Ok(s) = self.volume_store(&user, &persona, false) {
                        let _ = s.delete(&m.id, &Access { persona: &persona, recipient: &me });
                    }
                    return reply(status::INTERNAL);
                }
                if group != 0 {
                    self.note_group_key(&user, &persona, key_id);
                }
                ok(key_id.to_vec())
            }
            volume_op::VK_LOAD => {
                let key_id = field!(r.array::<16>());
                let uuid = field!(r.array::<16>());
                let group = field!(r.u64());
                field!(r.end());
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { return reply(status::DENIED) };
                *item = Some(m.id);
                // The scope the key was made for, exactly: a key never
                // opens another volume or group.
                if decode_scope(&m.scope) != Some((key_id, uuid, group)) {
                    return reply(status::DENIED);
                }
                let (_, v) = tri!(store.release(&m.id, &Access { persona: &persona, recipient: &me }, None));
                if v.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                let high_water = u64::from_le_bytes(v.as_ref()[32..].try_into().unwrap());
                let info = LoadInfo { key_id, uuid, group, high_water, owner_uid: 0, owner_label: label, older_read_only: false, restored: false };
                let key: &[u8; 32] = v.as_ref()[..32].try_into().unwrap();
                match self.keyring.as_mut().unwrap().load(&info, key) {
                    Ok(()) => {}
                    Err(e) if e == libc::EEXIST => {}
                    Err(_) => return reply(status::INTERNAL),
                }
                if group != 0 {
                    self.note_group_key(&user, &persona, key_id);
                }
                ok(Vec::new())
            }
            volume_op::VK_RECORD => {
                let key_id = field!(r.array::<16>());
                field!(r.end());
                let gen = match self.keyring.as_mut().unwrap().generation(&key_id) {
                    Ok(g) => g,
                    Err(_) => return reply(status::DENIED),
                };
                let store = match self.volume_store(&user, &persona, true) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { return reply(status::DENIED) };
                *item = Some(m.id);
                let who = Access { persona: &persona, recipient: &me };
                let (_, mut v) = tri!(store.release(&m.id, &who, None));
                if v.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                let hw = u64::from_le_bytes(v.as_ref()[32..].try_into().unwrap());
                if gen > hw {
                    v.as_mut()[32..].copy_from_slice(&gen.to_le_bytes());
                    tri!(store.update(&m.id, &who, v.as_ref(), None));
                    tri!(self.bump_rollback_counter());
                }
                ok(gen.max(hw).to_le_bytes().to_vec())
            }
            volume_op::VK_FORGET => {
                let key_id = field!(r.array::<16>());
                field!(r.end());
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { return reply(status::DENIED) };
                *item = Some(m.id);
                if !verified {
                    return reply(status::NEEDS_VERIFICATION);
                }
                tri!(store.delete(&m.id, &Access { persona: &persona, recipient: &me }));
                if user != MACHINE_USER && self.stores.get(&user).is_some_and(|s| s.state() == LockState::Unlocked) {
                    tri!(self.rotate_persona_wrapping_secret(&user, &persona));
                } else {
                    tri!(self.bump_rollback_counter());
                }
                match self.keyring.as_mut().unwrap().drop_key(&key_id) {
                    Ok(()) => ok(Vec::new()),
                    Err(e) if e == libc::ENOENT => ok(Vec::new()),
                    Err(_) => reply(status::INTERNAL),
                }
            }
            volume_op::VK_RETIRE => {
                let key_id = field!(r.array::<16>());
                field!(r.end());
                if name != "atrium-volumes" {
                    return reply(status::DENIED);
                }
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { return reply(status::DENIED) };
                *item = Some(m.id);
                // A key group's only: a stick's key goes through VK_FORGET,
                // with the person verified.
                let Some((_, home, group)) = decode_scope(&m.scope).filter(|&(_, _, g)| g != 0) else {
                    return reply(status::DENIED);
                };
                let who = Access { persona: &persona, recipient: &me };
                // Its copies for backup disks go with it: the group is
                // crypto-erased there too (backup.md §10).
                let copies: Vec<(ItemId, [u8; 16])> = tri!(store.list(&who))
                    .into_iter()
                    .filter(|c| c.kind == Kind::VolumeKey)
                    .filter_map(|c| crate::volume::decode_copy_scope(&c.scope).filter(|&(_, _, g, h)| g == group && h == home).map(|(k, ..)| (c.id, k)))
                    .collect();
                for (id, _) in &copies {
                    tri!(store.delete(id, &who));
                }
                tri!(store.delete(&m.id, &who));
                if user != MACHINE_USER && self.stores.get(&user).is_some_and(|s| s.state() == LockState::Unlocked) {
                    tri!(self.rotate_persona_wrapping_secret(&user, &persona));
                } else {
                    tri!(self.bump_rollback_counter());
                }
                let gone: Vec<[u8; 16]> = copies.iter().map(|(_, k)| *k).chain([key_id]).collect();
                if let Some(ids) = self.group_keys.get_mut(&user) {
                    ids.retain(|(_, k)| !gone.contains(k));
                }
                for k in &gone {
                    match self.keyring.as_mut().unwrap().drop_key(k) {
                        Ok(()) => {}
                        Err(e) if e == libc::ENOENT => {}
                        Err(_) => return reply(status::INTERNAL),
                    }
                }
                ok(Vec::new())
            }
            volume_op::VK_RESTORED => {
                let uuid = field!(r.array::<16>());
                let done = field!(r.u8());
                field!(r.end());
                if name != "atrium-volumes" || done > 1 {
                    return reply(status::DENIED);
                }
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let who = Access { persona: &persona, recipient: &me };
                let items = tri!(store.list(&who));
                let Some((m, (key_id, key_uuid, group))) = items
                    .iter()
                    .filter(|m| m.kind == Kind::VolumeKey)
                    .find_map(|m| restore::decode_restored_scope(&m.scope).map(|s| (m.clone(), s)))
                else {
                    return ok(Vec::new());
                };
                *item = Some(m.id);
                if key_uuid == uuid {
                    return reply(status::INTERNAL);
                }
                // The persona's group keys bound to this volume: only the
                // restored key's own (an earlier attempt), never another's.
                let mut bound = None;
                for b in items.iter().filter(|b| b.kind == Kind::VolumeKey) {
                    match crate::volume::decode_scope(&b.scope) {
                        Some((k, u, g)) if u == uuid && g != 0 && k == key_id && g == group => bound = Some(b.id),
                        Some((_, u, g)) if u == uuid && g != 0 => return reply(status::DENIED),
                        _ => {}
                    }
                }
                if done == 1 {
                    // atrium-volumes made the group: only now does the
                    // restored item go, so a failure before resumes.
                    if bound.is_none() {
                        return reply(status::DENIED);
                    }
                    tri!(store.delete(&m.id, &who));
                    return ok(Vec::new());
                }
                let (_, v) = tri!(store.release(&m.id, &who, None));
                let Some(key) = v.as_ref().get(..32).and_then(|k| <&[u8; 32]>::try_from(k).ok()).filter(|_| v.len() == VALUE_LEN) else {
                    return reply(status::INTERNAL);
                };
                let added = match bound {
                    Some(_) => None,
                    None => {
                        let account = m.account.replace(" (restored)", "");
                        Some(tri!(store.add(NewItem {
                            persona: &persona,
                            recipient: me.clone(),
                            class: Class::AfterFirstUnlock,
                            kind: Kind::VolumeKey,
                            provenance: Provenance::ArcaGenerated,
                            account: &account,
                            scope: &encode_scope(&key_id, &uuid, group),
                            value: v.as_ref(),
                        })).id)
                    }
                };
                let info = LoadInfo { key_id, uuid, group, high_water: 0, owner_uid: 0, owner_label: label, older_read_only: false, restored: true };
                let loaded = match self.keyring.as_mut() {
                    None => Err(libc::ENXIO),
                    // Loaded by an earlier attempt, its mark used: load it
                    // again marked.
                    Some(ring) => match ring.load(&info, key) {
                        Err(e) if e == libc::EEXIST => ring.drop_key(&key_id).and_then(|()| ring.load(&info, key)),
                        x => x,
                    },
                };
                if loaded.is_err() {
                    if let Some(id) = added {
                        let store = match self.volume_store(&user, &persona, false) {
                            Ok(s) => s,
                            Err(r) => return r,
                        };
                        let _ = store.delete(&id, &Access { persona: &persona, recipient: &me });
                    }
                    return reply(status::INTERNAL);
                }
                self.note_group_key(&user, &persona, key_id);
                let mut out = key_id.to_vec();
                out.extend_from_slice(&group.to_le_bytes());
                out.extend_from_slice(&key_uuid);
                ok(out)
            }
            volume_op::PERSONA_DESTROY => {
                field!(r.end());
                if name != "atrium-volumes" {
                    return reply(status::DENIED);
                }
                if persona == PERSONA || persona == "personal" || user == MACHINE_USER {
                    return reply(status::DENIED);
                }
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let who = Access { persona: &persona, recipient: &me };
                let keys: Vec<[u8; 16]> = tri!(store.list(&who))
                    .into_iter()
                    .filter(|m| m.kind == Kind::VolumeKey)
                    .filter_map(|m| decode_scope(&m.scope).or_else(|| crate::volume::decode_group_scope(&m.scope)).map(|(k, _, _)| k))
                    .collect();
                if let Some(ring) = self.keyring.as_mut() {
                    for k in &keys {
                        match ring.drop_key(k) {
                            Ok(()) => {}
                            Err(e) if e == libc::ENOENT => {}
                            Err(_) => return reply(status::INTERNAL),
                        }
                    }
                }
                if let Some(ids) = self.group_keys.get_mut(&user) {
                    ids.retain(|(_, k)| !keys.contains(k));
                }
                // Synthetic JMAP accounts are fenced before their sealed
                // rows go with the persona's groups (arca.md, sealed
                // synthetic account).
                #[cfg(all(
                    feature = "legacy-smime-integration",
                    any(all(test, feature = "host-openssl-tests"), all(target_os = "freebsd", feature = "legacy-jmap-worker"))
                ))]
                if let Some(publisher) = self.mail_sign_ins.mail_publisher {
                    let dir = self.dir.clone();
                    let store = match self.volume_store(&user, &persona, false) {
                        Ok(s) => s,
                        Err(r) => return r,
                    };
                    if integration::fence_persona(store, &dir, &persona, publisher).is_err() {
                        return reply(status::INTERNAL);
                    }
                }
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let n = tri!(store.forget_persona(&persona));
                if self.is_user_tpm_enrolled(&user) {
                    tri!(self.rotate_persona_wrapping_secret(&user, &persona));
                } else if n > 0 {
                    tri!(self.bump_rollback_counter());
                }
                ok((n as u32).to_le_bytes().to_vec())
            }
            volume_op::PERSONA_ROTATE => {
                field!(r.end());
                if user == MACHINE_USER || !valid_user(&user) || !arca_store::model::valid_persona(&persona) {
                    return reply(status::DENIED);
                }
                if let Err(r) = self.volume_store(&user, &persona, false) {
                    return r;
                }
                if !self.is_user_tpm_enrolled(&user) {
                    return reply(status::UNSUPPORTED);
                }
                tri!(self.rotate_persona_wrapping_secret(&user, &persona));
                ok(Vec::new())
            }
            volume_op::VK_OLDER => {
                let key_id = field!(r.array::<16>());
                let uuid = field!(r.array::<16>());
                field!(r.end());
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { return reply(status::DENIED) };
                *item = Some(m.id);
                if decode_scope(&m.scope) != Some((key_id, uuid, 0)) {
                    return reply(status::DENIED);
                }
                if !verified {
                    return reply(status::NEEDS_VERIFICATION);
                }
                let (_, v) = tri!(store.release(&m.id, &Access { persona: &persona, recipient: &me }, None));
                if v.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                let high_water = u64::from_le_bytes(v.as_ref()[32..].try_into().unwrap());
                let info = LoadInfo { key_id, uuid, group: 0, high_water, owner_uid: 0, owner_label: label, older_read_only: true, restored: false };
                let key: &[u8; 32] = v.as_ref()[..32].try_into().unwrap();
                let ring = self.keyring.as_mut().unwrap();
                // Loaded as usual (the stick was found): reload it marked.
                match ring.drop_key(&key_id) {
                    Ok(()) => {}
                    Err(e) if e == libc::ENOENT => {}
                    Err(_) => return reply(status::INTERNAL),
                }
                match ring.load(&info, key) {
                    Ok(()) => ok(Vec::new()),
                    Err(_) => reply(status::INTERNAL),
                }
            }
            volume_op::VK_CURRENT => {
                let key_id = field!(r.array::<16>());
                let uuid = field!(r.array::<16>());
                field!(r.end());
                // What the kernel saw mounted: the older copy, opened
                // read-only under a key loaded for that (VK_OLDER).
                let gen = match self.keyring.as_mut().unwrap().generation(&key_id) {
                    Ok(g) if g > 0 => g,
                    _ => return reply(status::DENIED),
                };
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { return reply(status::DENIED) };
                *item = Some(m.id);
                if decode_scope(&m.scope) != Some((key_id, uuid, 0)) {
                    return reply(status::DENIED);
                }
                if !verified {
                    return reply(status::NEEDS_VERIFICATION);
                }
                let who = Access { persona: &persona, recipient: &me };
                let (_, mut v) = tri!(store.release(&m.id, &who, None));
                if v.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                let hw = u64::from_le_bytes(v.as_ref()[32..].try_into().unwrap());
                // Only ever lowered here; a copy at or above the mark is
                // current already.
                if gen < hw {
                    v.as_mut()[32..].copy_from_slice(&gen.to_le_bytes());
                    tri!(store.update(&m.id, &who, v.as_ref(), None));
                    tri!(self.bump_rollback_counter());
                }
                let mark = gen.min(hw);
                let info = LoadInfo { key_id, uuid, group: 0, high_water: mark, owner_uid: 0, owner_label: label, older_read_only: false, restored: false };
                let key: &[u8; 32] = v.as_ref()[..32].try_into().unwrap();
                let ring = self.keyring.as_mut().unwrap();
                match ring.drop_key(&key_id) {
                    Ok(()) => {}
                    Err(e) if e == libc::ENOENT => {}
                    Err(_) => return reply(status::INTERNAL),
                }
                match ring.load(&info, key) {
                    Ok(()) => ok(mark.to_le_bytes().to_vec()),
                    Err(_) => reply(status::INTERNAL),
                }
            }
            volume_op::VK_RECOVERY => {
                let key_id = field!(r.array::<16>());
                let uuid = field!(r.array::<16>());
                field!(r.end());
                let kdf = self.kdf_default;
                let store = match self.volume_store(&user, &persona, false) {
                    Ok(s) => s,
                    Err(r) => return r,
                };
                let Some(m) = tri!(Self::volume_item(store, &persona, &key_id)) else { return reply(status::DENIED) };
                *item = Some(m.id);
                if decode_scope(&m.scope) != Some((key_id, uuid, 0)) {
                    return reply(status::DENIED);
                }
                let (_, v) = tri!(store.release(&m.id, &Access { persona: &persona, recipient: &me }, None));
                if v.len() != VALUE_LEN {
                    return reply(status::INTERNAL);
                }
                let Some((code, slot)) = crate::recovery::make(&v.as_ref()[..32], &uuid, &key_id, &m.account, kdf) else {
                    return reply(status::INTERNAL);
                };
                let mut out = tri!(LockedBuf::zeroed(slot.len() + code.len()).map_err(Error::Io));
                out.as_mut()[..slot.len()].copy_from_slice(&slot);
                out.as_mut()[slot.len()..].copy_from_slice(code.as_bytes());
                Reply { status: status::OK, body: Body::Secret(out) }
            }
            volume_op::VK_ADOPT => {
                let key_id = field!(r.array::<16>());
                let uuid = field!(r.array::<16>());
                let slot = field!(r.array::<{ volume_op::SLOT_LEN }>());
                let keep = field!(r.u8());
                let typed = field!(r.str(volume_op::CODE_MAX)).to_string();
                // No code: a handle for what was typed into Arca's own
                // field follows, so the app that asked never saw it.
                let held = if typed.is_empty() { Some(field!(r.array::<16>())) } else { None };
                field!(r.end());
                if keep > 1 {
                    return malformed();
                }
                let code = match held {
                    None => typed,
                    Some(h) => {
                        let Some(v) = self.handles.take_recovery(&h, &user) else { return reply(status::DENIED) };
                        match std::str::from_utf8(v.as_ref()) {
                            Ok(c) if c.len() <= volume_op::CODE_MAX => c.trim().to_string(),
                            _ => return malformed(),
                        }
                    }
                };
                // The person's own store must be open either way: the key
                // is loaded as theirs.
                if let Err(r) = self.volume_store(&user, &persona, false) {
                    return r;
                }
                let (vk, name) = match crate::recovery::open(&slot, &uuid, &key_id, &code) {
                    Ok(k) => k,
                    Err(crate::recovery::OpenError::BadCode) => return malformed(),
                    Err(_) => return reply(status::DENIED),
                };
                if keep == 1 {
                    let store = self.volume_store(&user, &persona, false).ok().unwrap();
                    match tri!(Self::volume_item(store, &persona, &key_id)) {
                        Some(m) => *item = Some(m.id),
                        None => {
                            let mut value = tri!(LockedBuf::zeroed(VALUE_LEN).map_err(Error::Io));
                            value.as_mut()[..32].copy_from_slice(vk.as_ref());
                            let m = tri!(store.add(NewItem {
                                persona: &persona,
                                recipient: me.clone(),
                                class: Class::AfterFirstUnlock,
                                kind: Kind::VolumeKey,
                                provenance: Provenance::UserTyped,
                                // The name it was given at format, from the slot.
                                account: &name,
                                scope: &encode_scope(&key_id, &uuid, 0),
                                value: value.as_ref(),
                            }));
                            *item = Some(m.id);
                        }
                    }
                }
                let info = LoadInfo { key_id, uuid, group: 0, high_water: 0, owner_uid: 0, owner_label: label, older_read_only: false, restored: false };
                let key: &[u8; 32] = vk.as_ref().try_into().unwrap();
                match self.keyring.as_mut().unwrap().load(&info, key) {
                    Ok(()) => ok(name.into_bytes()),
                    Err(e) if e == libc::EEXIST => ok(name.into_bytes()),
                    Err(_) => reply(status::INTERNAL),
                }
            }
            _ => reply(status::DENIED),
        }
    }

    fn service_op(&mut self, name: &str, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        let Ok(me) = Recipient::service(name) else { return reply(status::UNKNOWN_PEER) };
        if op == op::TAKE_VPN {
            // What the person typed into a VPN sign-in field: only the
            // crypta service redeems it, once, for a tunnel's engine.
            if name != op::CRYPTA_SERVICE {
                return reply(status::DENIED);
            }
            let Ok(h) = <[u8; 16]>::try_from(body) else { return malformed() };
            let Some(v) = self.handles.take_vpn(&h) else { return reply(status::DENIED) };
            let mut out = tri!(LockedBuf::zeroed(4 + v.len()).map_err(Error::Io));
            out.as_mut()[..4].copy_from_slice(&(v.len() as u32).to_le_bytes());
            out.as_mut()[4..].copy_from_slice(v.as_ref());
            return Reply { status: status::OK, body: Body::Secret(out) };
        }
        if op == op::VPN_FORGET_JAR {
            if name != op::CRYPTA_SERVICE {
                return reply(status::DENIED);
            }
            let mut r = Reader::new(body);
            let Ok(profile) = r.str(caps::ACCOUNT) else { return malformed() };
            if r.end().is_err() || profile.is_empty() || profile.contains('.') {
                return malformed();
            }
            return self.vpn_forget_jar(&format!("{}{profile}.", crate::jar::VPN_JAR));
        }
        if op == op::TAKE_WIFI {
            // What the user typed into a Wi-Fi passphrase field: only the
            // Wi-Fi key service redeems it, once (curia.md §4).
            if name != op::WIFI_SERVICE {
                return reply(status::DENIED);
            }
            let Ok(h) = <[u8; 16]>::try_from(body) else { return malformed() };
            let Some(v) = self.handles.take_wifi(&h) else { return reply(status::DENIED) };
            let mut out = tri!(LockedBuf::zeroed(4 + v.len()).map_err(Error::Io));
            out.as_mut()[..4].copy_from_slice(&(v.len() as u32).to_le_bytes());
            out.as_mut()[4..].copy_from_slice(v.as_ref());
            return Reply { status: status::OK, body: Body::Secret(out) };
        }
        let Some(store) = self.machine.as_mut() else { return reply(status::LOCKED) };
        let who = Access { persona: MACHINE_PERSONA, recipient: &me };
        let mut r = Reader::new(body);
        macro_rules! field {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => return malformed(),
                }
            };
        }
        let crypta = name == op::CRYPTA_SERVICE;
        // The Wi-Fi key service mints, signs with and shows TLS client
        // keys only: 802.1X EAP-TLS certificates (wifi.md §7.4 E3).
        let tls_keys = crypta || name == op::WIFI_SERVICE;
        match op {
            // Crypta's WireGuard keys (vpn.md §4.3): minted here, or stored
            // once from an imported file; then only used.
            op::MINT if tls_keys => {
                let kind = field!(r.u16());
                if !crypta && kind != Kind::TlsClientKey as u16 {
                    return reply(status::DENIED);
                }
                let class = field!(r.u8());
                let account = field!(r.str(caps::ACCOUNT));
                field!(r.end());
                if class != Class::AfterFirstUnlock as u8 {
                    return reply(status::UNSUPPORTED);
                }
                if kind == Kind::TlsClientKey as u16 {
                    // A VPN gateway's client key (vpn.md §9.3): P-256.
                    let (seed, pk) = loop {
                        let s = tri!(LockedBuf::random(32).map_err(Error::Io));
                        if let Ok(k) = p256::ecdsa::SigningKey::from_slice(s.as_ref()) {
                            break (s, k.verifying_key().to_encoded_point(false).as_bytes().to_vec());
                        }
                    };
                    let m = tri!(store.add(NewItem {
                        persona: MACHINE_PERSONA,
                        recipient: me.clone(),
                        class: Class::AfterFirstUnlock,
                        kind: Kind::TlsClientKey,
                        provenance: Provenance::ArcaGenerated,
                        account,
                        scope: b"",
                        value: seed.as_ref(),
                    }));
                    *item = Some(m.id);
                    let mut w = Writer::new();
                    w.raw(&m.id.0);
                    w.raw(&pk);
                    return ok(w.buf);
                }
                if kind != Kind::WireGuardKey as u16 {
                    return reply(status::UNSUPPORTED);
                }
                let seed = tri!(LockedBuf::random(32).map_err(Error::Io));
                let pk = public_of(Kind::WireGuardKey, &seed);
                let m = tri!(store.add(NewItem {
                    persona: MACHINE_PERSONA,
                    recipient: me.clone(),
                    class: Class::AfterFirstUnlock,
                    kind: Kind::WireGuardKey,
                    provenance: Provenance::ArcaGenerated,
                    account,
                    scope: b"",
                    value: seed.as_ref(),
                }));
                *item = Some(m.id);
                let mut w = Writer::new();
                w.raw(&m.id.0);
                w.raw(&pk);
                ok(w.buf)
            }
            op::SIGN_DIGEST if tls_keys => {
                let id = ItemId(field!(r.array::<16>()));
                let digest = field!(r.array::<32>());
                field!(r.end());
                *item = Some(id);
                let (m, secret) = tri!(store.release(&id, &who, None));
                if m.kind != Kind::TlsClientKey {
                    return reply(status::UNSUPPORTED);
                }
                let Ok(k) = p256::ecdsa::SigningKey::from_slice(secret.as_ref()) else { return reply(status::INTERNAL) };
                drop(secret);
                use p256::ecdsa::signature::hazmat::PrehashSigner;
                let Ok(sig) = PrehashSigner::<p256::ecdsa::Signature>::sign_prehash(&k, &digest) else { return reply(status::INTERNAL) };
                ok(sig.to_der().as_bytes().to_vec())
            }
            op::PUBKEY | op::DH_X25519 if tls_keys => {
                let id = ItemId(field!(r.array::<16>()));
                let point = if op == op::DH_X25519 { Some(field!(r.array::<32>())) } else { None };
                field!(r.end());
                *item = Some(id);
                let (m, secret) = tri!(store.release(&id, &who, None));
                if !crypta && (point.is_some() || m.kind != Kind::TlsClientKey) {
                    return reply(status::DENIED);
                }
                if m.kind == Kind::TlsClientKey && point.is_none() {
                    let Ok(k) = p256::ecdsa::SigningKey::from_slice(secret.as_ref()) else { return reply(status::INTERNAL) };
                    return ok(k.verifying_key().to_encoded_point(false).as_bytes().to_vec());
                }
                if m.kind != Kind::WireGuardKey {
                    return reply(status::UNSUPPORTED);
                }
                match point {
                    None => ok(public_of(m.kind, &secret).to_vec()),
                    Some(p) => match x25519(&secret, &p) {
                        Some(shared) => ok(shared.to_vec()),
                        None => malformed(),
                    },
                }
            }
            op::STORE => {
                let kind = field!(r.u16());
                let class = field!(r.u8());
                let account = field!(r.str(caps::ACCOUNT));
                let value = field!(r.bytes(caps::VALUE));
                field!(r.end());
                let Ok(kind) = Kind::from_u16(kind) else { return malformed() };
                // The machine store has one class: after boot.
                if class != Class::AfterFirstUnlock as u8 {
                    return reply(status::UNSUPPORTED);
                }
                if crypta && kind == Kind::WireGuardKey {
                    // A key from an imported .conf: 32 bytes, a usable
                    // scalar (not all zero), answered with its public key.
                    let Ok(b) = <[u8; 32]>::try_from(value) else { return malformed() };
                    if b == [0; 32] {
                        return malformed();
                    }
                    let m = tri!(store.add(NewItem {
                        persona: MACHINE_PERSONA,
                        recipient: me.clone(),
                        class: Class::AfterFirstUnlock,
                        kind,
                        provenance: Provenance::UserTyped,
                        account,
                        scope: b"",
                        value,
                    }));
                    *item = Some(m.id);
                    let (_, secret) = tri!(store.release(&m.id, &who, None));
                    let mut w = Writer::new();
                    w.raw(&m.id.0);
                    w.raw(&public_of(kind, &secret));
                    return ok(w.buf);
                }
                // A gateway session cookie is the crypta service's only
                // cookie (vpn.md §9.3, re-authentication).
                if kind.shape() != Shape::Bearer || (kind == Kind::Cookie && !crypta) {
                    return reply(status::UNSUPPORTED);
                }
                let m = tri!(store.add(NewItem {
                    persona: MACHINE_PERSONA,
                    recipient: me.clone(),
                    class: Class::AfterFirstUnlock,
                    kind,
                    provenance: Provenance::AppMinted,
                    account,
                    scope: b"",
                    value,
                }));
                *item = Some(m.id);
                ok(m.id.0.to_vec())
            }
            op::RELEASE => {
                let id = ItemId(field!(r.array::<16>()));
                field!(r.end());
                *item = Some(id);
                let (m, v) = tri!(store.release(&id, &who, None));
                if m.kind.shape() == Shape::Key {
                    return reply(status::NOT_RELEASABLE);
                }
                let mut out = tri!(LockedBuf::zeroed(4 + v.len()).map_err(Error::Io));
                out.as_mut()[..4].copy_from_slice(&(v.len() as u32).to_le_bytes());
                out.as_mut()[4..].copy_from_slice(v.as_ref());
                Reply { status: status::OK, body: Body::Secret(out) }
            }
            op::LIST => {
                field!(r.end());
                let items = tri!(store.list(&who));
                let mut w = Writer::new();
                w.u32(items.len() as u32);
                for m in items {
                    w.raw(&m.id.0);
                    w.u16(m.kind as u16);
                    w.u8(m.class as u8);
                    w.u32(m.flags);
                    w.str(&m.account);
                }
                ok(w.buf)
            }
            op::DELETE => {
                let id = ItemId(field!(r.array::<16>()));
                field!(r.end());
                *item = Some(id);
                tri!(store.delete(&id, &who));
                ok(Vec::new())
            }
            _ => reply(status::DENIED),
        }
    }

    fn apply_fde_arca_bind(&mut self, raw: LockedBuf) -> Result<LockedBuf, Error> {
        let Some(kr) = self.keyring.as_mut() else {
            return Ok(raw);
        };
        match kr.fde_get_arca_bind() {
            Ok(bind) => crate::tpm::mix_machine_key_with_arca_bind(&raw, &bind.k_arca_bind),
            Err(libc::ENOENT | libc::ENXIO | libc::ENOSYS) => Ok(raw),
            Err(_) => Err(Error::Unsealed),
        }
    }

    fn load_fde_mk(
        store: &mut Store,
        who: &Access<'_>,
        item: &mut Option<ItemId>,
    ) -> Result<(zeroize::Zeroizing<[u8; 32]>, [u8; 16]), Reply> {
        use zeroize::Zeroizing;
        let items = store.list(who).map_err(map_err)?;
        let mut found: Option<arca_store::ItemMeta> = None;
        for m in items {
            if m.kind == Kind::FdeMasterKey && m.account == crate::proto::fde_op::ACCOUNT_MK {
                if found.is_some() {
                    return Err(reply(status::INTERNAL));
                }
                found = Some(m);
            }
        }
        let Some(meta) = found else {
            return Err(reply(status::NO_STORE));
        };
        *item = Some(meta.id);
        if meta.scope.len() != 16 {
            return Err(reply(status::INTERNAL));
        }
        let mut key_id = [0u8; 16];
        key_id.copy_from_slice(&meta.scope);
        let (_m, secret) = store.release(&meta.id, who, None).map_err(map_err)?;
        if secret.as_ref().len() != 32 {
            return Err(reply(status::INTERNAL));
        }
        let mut mk = Zeroizing::new([0u8; 32]);
        mk.copy_from_slice(secret.as_ref());
        drop(secret);
        Ok((mk, key_id))
    }

    fn fde_op(&mut self, caller: &str, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        use crate::proto::fde_op;
        use atrium_tpm::crypto::fill_random;
        use atrium_tpm::fde::{
            encode_recovery_key, seal_passphrase_or_recovery_slot, tpm_slot_from_blob, FdeHeader,
            FdeHwm, FDE_ARGON2_MAX_MEM_KIB, FDE_ARGON2_MAX_TIME, FDE_ARGON2_MIN_MEM_KIB,
            FDE_ARGON2_MIN_TIME, FDE_HDR_HAS_NV_HWM, FDE_HDR_SIZE, FDE_HDR_TPM_PINNED,
            FDE_POLICY_REF, FDE_SLOT_PASSPHRASE, FDE_SLOT_RECOVERY, FDE_SLOT_TPM2,
        };
        use atrium_tpm::wire::TpmsEccPoint;
        use zeroize::Zeroizing;

        if self.boot_config_failed || self.tpm_failed || self.machine.is_none() {
            return reply(status::LOCKED);
        }
        let Ok(me) = Recipient::service(fde_op::SERVICES[0]) else {
            return reply(status::UNKNOWN_PEER);
        };
        let who = Access {
            persona: MACHINE_PERSONA,
            recipient: &me,
        };
        let mut r = Reader::new(body);
        macro_rules! field {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => return malformed(),
                }
            };
        }

        match op {
            fde_op::FDE_STATUS => {
                field!(r.end());
                let has_stored_mk = {
                    let Some(store) = self.machine.as_ref() else {
                        return reply(status::LOCKED);
                    };
                    let items = tri!(store.list(&who));
                    items.iter().any(|m| m.kind == Kind::FdeMasterKey && m.account == fde_op::ACCOUNT_MK)
                };
                let (active, enc_suite, nvols, exported, flags, key_id, mode) =
                    match self.keyring.as_mut().map(|kr| kr.fde_status()) {
                        Some(Ok(st)) => (
                            u8::from(st.active),
                            st.enc_suite,
                            st.nvols,
                            u8::from(st.exported),
                            st.flags,
                            st.fde_key_id,
                            st.mode,
                        ),
                        Some(Err(libc::ENOENT | libc::ENXIO | libc::ENOSYS)) | None => {
                            (0, 0, 0, 0, 0, [0u8; 16], "none".to_string())
                        }
                        Some(Err(_)) => return reply(status::INTERNAL),
                    };
                let mut w = Writer::new();
                w.u8(active);
                w.u8(enc_suite);
                w.u8(nvols);
                w.u8(exported);
                w.u32(flags);
                w.raw(&key_id);
                w.str(&mode);
                w.u8(u8::from(has_stored_mk));
                ok(w.buf)
            }
            fde_op::FDE_IMPORT => {
                field!(r.end());
                if !matches!(caller, "atrium-oobe" | "atrium-fde") {
                    return reply(status::DENIED);
                }
                let Some(kr) = self.keyring.as_mut() else {
                    return reply(status::UNSUPPORTED);
                };
                let ex = match kr.fde_export_once() {
                    Ok(v) => v,
                    Err(libc::EALREADY) => return reply(status::EXISTS),
                    Err(libc::ENOENT) => return reply(status::NO_STORE),
                    Err(libc::ENOSYS) => return reply(status::UNSUPPORTED),
                    Err(_) => return reply(status::INTERNAL),
                };
                let id = {
                    let Some(store) = self.machine.as_mut() else {
                        return reply(status::LOCKED);
                    };
                    let old_items = tri!(store.list(&who));
                    for m in old_items {
                        if m.kind == Kind::FdeMasterKey && m.account == fde_op::ACCOUNT_MK {
                            let _ = store.delete(&m.id, &who);
                        }
                    }
                    tri!(store.add(NewItem {
                        persona: MACHINE_PERSONA,
                        recipient: me,
                        class: Class::AfterFirstUnlock,
                        kind: Kind::FdeMasterKey,
                        provenance: Provenance::ArcaGenerated,
                        account: fde_op::ACCOUNT_MK,
                        scope: &ex.fde_key_id,
                        value: &*ex.fde_mk,
                    }))
                };
                *item = Some(id.id);
                let mut w = Writer::new();
                w.raw(&ex.fde_key_id);
                w.u8(ex.enc_suite);
                w.u32(ex.flags);
                ok(w.buf)
            }
            fde_op::FDE_SET_PIN | fde_op::FDE_CLEAR_PIN => {
                if caller != "atrium-fde" {
                    return reply(status::DENIED);
                }
                let raw_hdr = field!(r.bytes(FDE_HDR_SIZE));
                if raw_hdr.len() != FDE_HDR_SIZE {
                    return malformed();
                }
                let pin_bytes = if op == fde_op::FDE_SET_PIN {
                    let p = field!(r.bytes(64));
                    if !(4..=64).contains(&p.len()) {
                        return malformed();
                    }
                    Some(Zeroizing::new(p.to_vec()))
                } else {
                    None
                };
                let sx = field!(r.array::<32>());
                let sy = field!(r.array::<32>());
                let pcr7_bound = field!(r.u8());
                field!(r.end());
                if !matches!(pcr7_bound, 0 | 1) {
                    return malformed();
                }
                let (mk, key_id) = {
                    let Some(store) = self.machine.as_mut() else {
                        return reply(status::LOCKED);
                    };
                    match Self::load_fde_mk(store, &who, item) {
                        Ok(v) => v,
                        Err(rep) => return rep,
                    }
                };
                let mut hdr = match FdeHeader::decode(raw_hdr) {
                    Ok(h) => h,
                    Err(_) => return malformed(),
                };
                if hdr.fde_key_id != key_id || hdr.verify_mac(raw_hdr, &mk).is_err() {
                    return reply(status::DENIED);
                }
                let Some(rt) = self.tpm.as_mut() else {
                    return reply(status::UNSUPPORTED);
                };
                let signer_pt = TpmsEccPoint {
                    x: sx.to_vec(),
                    y: sy.to_vec(),
                };
                let blob = match rt.seal_fde_mk(
                    &signer_pt,
                    FDE_POLICY_REF,
                    pin_bytes.as_deref().map(|v| v.as_slice()),
                    &mk,
                ) {
                    Ok(b) => b,
                    Err(e) => return map_err(e),
                };
                hdr.srk_pub_x = blob.srk_pub_x;
                hdr.srk_pub_y = blob.srk_pub_y;
                hdr.flags |= FDE_HDR_TPM_PINNED | FDE_HDR_HAS_NV_HWM;
                let slot = match tpm_slot_from_blob(&blob, pin_bytes.is_some(), pcr7_bound == 1) {
                    Ok(s) => s,
                    Err(_) => return reply(status::INTERNAL),
                };
                if hdr.upsert_slot(slot).is_err() {
                    return reply(status::FULL);
                }
                let Ok(new_raw) = hdr.seal_and_encode(&mk) else {
                    return reply(status::INTERNAL);
                };
                let mut w = Writer::new();
                w.bytes(&new_raw);
                ok(w.buf)
            }
            fde_op::FDE_CHANGE_PASSPHRASE => {
                if caller != "atrium-fde" {
                    return reply(status::DENIED);
                }
                let raw_hdr = field!(r.bytes(FDE_HDR_SIZE));
                let new_pass = Zeroizing::new(field!(r.bytes(256)).to_vec());
                let mem_kib = field!(r.u32());
                let time = field!(r.u32());
                field!(r.end());
                if raw_hdr.len() != FDE_HDR_SIZE
                    || !(8..=256).contains(&new_pass.len())
                    || !(FDE_ARGON2_MIN_MEM_KIB..=FDE_ARGON2_MAX_MEM_KIB).contains(&mem_kib)
                    || !(FDE_ARGON2_MIN_TIME..=FDE_ARGON2_MAX_TIME).contains(&time)
                {
                    return malformed();
                }
                let (mk, key_id) = {
                    let Some(store) = self.machine.as_mut() else {
                        return reply(status::LOCKED);
                    };
                    match Self::load_fde_mk(store, &who, item) {
                        Ok(v) => v,
                        Err(rep) => return rep,
                    }
                };
                let mut hdr = match FdeHeader::decode(raw_hdr) {
                    Ok(h) => h,
                    Err(_) => return malformed(),
                };
                if hdr.fde_key_id != key_id || hdr.verify_mac(raw_hdr, &mk).is_err() {
                    return reply(status::DENIED);
                }
                let slot = match seal_passphrase_or_recovery_slot(
                    FDE_SLOT_PASSPHRASE,
                    &hdr.fde_key_id,
                    &new_pass,
                    &mk,
                    mem_kib,
                    time,
                ) {
                    Ok(s) => s,
                    Err(_) => return reply(status::INTERNAL),
                };
                if hdr.upsert_slot(slot).is_err() {
                    return reply(status::FULL);
                }
                let Ok(new_raw) = hdr.seal_and_encode(&mk) else {
                    return reply(status::INTERNAL);
                };
                let mut w = Writer::new();
                w.bytes(&new_raw);
                ok(w.buf)
            }
            fde_op::FDE_ROTATE_RECOVERY => {
                if caller != "atrium-fde" {
                    return reply(status::DENIED);
                }
                let raw_hdr = field!(r.bytes(FDE_HDR_SIZE));
                let mem_kib = field!(r.u32());
                let time = field!(r.u32());
                field!(r.end());
                if raw_hdr.len() != FDE_HDR_SIZE
                    || !(FDE_ARGON2_MIN_MEM_KIB..=FDE_ARGON2_MAX_MEM_KIB).contains(&mem_kib)
                    || !(FDE_ARGON2_MIN_TIME..=FDE_ARGON2_MAX_TIME).contains(&time)
                {
                    return malformed();
                }
                let (mk, key_id) = {
                    let Some(store) = self.machine.as_mut() else {
                        return reply(status::LOCKED);
                    };
                    match Self::load_fde_mk(store, &who, item) {
                        Ok(v) => v,
                        Err(rep) => return rep,
                    }
                };
                let mut hdr = match FdeHeader::decode(raw_hdr) {
                    Ok(h) => h,
                    Err(_) => return malformed(),
                };
                if hdr.fde_key_id != key_id || hdr.verify_mac(raw_hdr, &mk).is_err() {
                    return reply(status::DENIED);
                }
                let mut rec_raw = Zeroizing::new([0u8; 16]);
                if fill_random(&mut *rec_raw).is_err() {
                    return reply(status::INTERNAL);
                }
                let code = encode_recovery_key(&rec_raw);
                let slot = match seal_passphrase_or_recovery_slot(
                    FDE_SLOT_RECOVERY,
                    &hdr.fde_key_id,
                    &*rec_raw,
                    &mk,
                    mem_kib,
                    time,
                ) {
                    Ok(s) => s,
                    Err(_) => return reply(status::INTERNAL),
                };
                if hdr.upsert_slot(slot).is_err() {
                    return reply(status::FULL);
                }
                let Ok(new_raw) = hdr.seal_and_encode(&mk) else {
                    return reply(status::INTERNAL);
                };
                let mut w = Writer::new();
                w.bytes(&new_raw);
                w.str(&code);
                match LockedBuf::from_slice(&w.buf) {
                    Ok(lb) => Reply {
                        status: status::OK,
                        body: Body::Secret(lb),
                    },
                    Err(_) => reply(status::INTERNAL),
                }
            }
            fde_op::FDE_UPDATE_HDR_MAC => {
                if !matches!(caller, "atrium-fde" | "atrium-liveupd") {
                    return reply(status::DENIED);
                }
                let raw_hdr = field!(r.bytes(FDE_HDR_SIZE));
                let mut nv_counter = field!(r.u64());
                let gen_root = field!(r.u64());
                let gen_root_a = field!(r.u64());
                let gen_root_b = field!(r.u64());
                let gen_data = field!(r.u64());
                let bump_tpm_nv = field!(r.u8());
                field!(r.end());
                if raw_hdr.len() != FDE_HDR_SIZE || !matches!(bump_tpm_nv, 0 | 1) {
                    return malformed();
                }
                let (mk, key_id) = {
                    let Some(store) = self.machine.as_mut() else {
                        return reply(status::LOCKED);
                    };
                    match Self::load_fde_mk(store, &who, item) {
                        Ok(v) => v,
                        Err(rep) => return rep,
                    }
                };
                let mut hdr = match FdeHeader::decode(raw_hdr) {
                    Ok(h) => h,
                    Err(_) => return malformed(),
                };
                let (k_hdr, expected_chk, _) =
                    atrium_tpm::fde::derive_fde_subkeys(&mk, &hdr.fde_key_id);
                if hdr.fde_key_id != key_id
                    || !atrium_tpm::crypto::ct_eq(&expected_chk, &hdr.fde_check)
                {
                    return reply(status::DENIED);
                }
                if hdr
                    .slots
                    .iter()
                    .any(|s| s.slot_type == FDE_SLOT_TPM2 && (s.tpm_pub.is_empty() || s.tpm_priv.is_empty()))
                {
                    return malformed();
                }
                if bump_tpm_nv == 1 {
                    let Some(rt) = self.tpm.as_mut() else {
                        return reply(status::UNSUPPORTED);
                    };
                    let new_nv = match rt.bump_fde_nv(hdr.tpm_nv_index) {
                        Ok(v) => v,
                        Err(e) => return map_err(e),
                    };
                    nv_counter = new_nv;
                }
                let Ok(new_raw) = hdr.seal_and_encode(&mk) else {
                    return reply(status::INTERNAL);
                };
                let mut hwm = FdeHwm {
                    version: atrium_tpm::fde::FDE_HWM_VERSION,
                    fde_key_id: hdr.fde_key_id,
                    nv_counter,
                    gen_root,
                    gen_root_a,
                    gen_root_b,
                    gen_data,
                    hwm_mac: [0u8; 32],
                };
                let hwm_raw = hwm.seal_and_encode(&k_hdr);
                let mut w = Writer::new();
                w.bytes(&new_raw);
                w.bytes(&hwm_raw);
                ok(w.buf)
            }
            _ => reply(status::DENIED),
        }
    }

    // ── Secure Boot machine Platform Key (`PK`, `tpm-boot.md` §6.3) ──────

    fn find_machine_pk(store: &Store, who: &Access<'_>) -> Result<Option<arca_store::ItemMeta>, Error> {
        let items = store.list(who)?;
        let mut found: Option<arca_store::ItemMeta> = None;
        for m in items {
            if m.kind == Kind::P256 && m.account == sb_op::PK_ACCOUNT {
                if found.is_some() {
                    return Err(Error::Corrupt("multiple machine PK entries"));
                }
                found = Some(m);
            }
        }
        Ok(found)
    }

    fn load_machine_pk(
        store: &mut Store,
        who: &Access<'_>,
        item: &mut Option<ItemId>,
    ) -> Result<(ItemId, p256::ecdsa::SigningKey, Vec<u8>, [u8; 32]), Reply> {
        use atrium_tpm::secureboot::parse_and_validate_x509_der;
        use zeroize::Zeroizing;

        let Some(meta) = Self::find_machine_pk(store, who).map_err(map_err)? else {
            return Err(reply(status::NO_STORE));
        };
        *item = Some(meta.id);
        let (m, secret) = store.release(&meta.id, who, None).map_err(map_err)?;
        let secret_z = Zeroizing::new(secret.as_ref().to_vec());
        drop(secret);
        let Ok(sk) = p256::ecdsa::SigningKey::from_slice(&secret_z) else {
            return Err(reply(status::INTERNAL));
        };
        let Ok(parsed_cert) = parse_and_validate_x509_der(&m.scope) else {
            return Err(reply(status::INTERNAL));
        };
        let Ok(cert_vk) = parsed_cert.verifying_key_p256() else {
            return Err(reply(status::INTERNAL));
        };
        if cert_vk != *sk.verifying_key() {
            return Err(reply(status::INTERNAL));
        }
        Ok((m.id, sk, m.scope, parsed_cert.sha256))
    }

    fn secure_boot_op(&mut self, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        use atrium_tpm::crypto::sha256;
        use atrium_tpm::secureboot::{
            build_signed_auth_var_for_update, generate_p256_cert_der,
            parse_and_validate_x509_der, EfiTime, MicrosoftCaPolicy, SecureBootVarKind,
        };

        if self.boot_config_failed || self.tpm_failed || self.machine.is_none() {
            return reply(status::LOCKED);
        }
        let Ok(me) = Recipient::service(sb_op::SERVICE) else {
            return reply(status::UNKNOWN_PEER);
        };
        let who = Access { persona: MACHINE_PERSONA, recipient: &me };
        let mut r = Reader::new(body);
        macro_rules! field {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => return malformed(),
                }
            };
        }

        match op {
            sb_op::SB_PK_MINT => {
                let replace = field!(r.u8());
                let common_name = field!(r.str(64));
                field!(r.end());
                if !matches!(replace, 0 | 1) || common_name.is_empty() {
                    return malformed();
                }

                let existing = {
                    let Some(store) = self.machine.as_ref() else { return reply(status::LOCKED) };
                    tri!(Self::find_machine_pk(store, &who))
                };
                if existing.is_some() && replace == 0 {
                    return reply(status::EXISTS);
                }

                let mut tpm_mix = [0u8; 32];
                if let Some(rt) = self.tpm.as_mut() {
                    if let Ok(rnd) = rt.get_random_32() {
                        tpm_mix = rnd;
                    }
                }
                let (seed, sk) = loop {
                    let mut s = tri!(LockedBuf::random(32).map_err(Error::Io));
                    for (dst, src) in s.as_mut().iter_mut().zip(tpm_mix.iter()) {
                        *dst ^= *src;
                    }
                    if let Ok(k) = p256::ecdsa::SigningKey::from_slice(s.as_ref()) {
                        break (s, k);
                    }
                };
                let mut serial = [0u8; 16];
                if getrandom::getrandom(&mut serial).is_err() {
                    return reply(status::INTERNAL);
                }
                serial[0] &= 0x7F;
                if serial.iter().all(|&b| b == 0) {
                    serial[15] = 1;
                }
                let Ok(cert_der) = generate_p256_cert_der(
                    &sk,
                    common_name,
                    &serial,
                    true,
                    "260101000000Z",
                    "460101000000Z",
                ) else {
                    return malformed();
                };
                if cert_der.len() > sb_op::PK_CERT_MAX {
                    return reply(status::INTERNAL);
                }
                let pk_sec1 = sk.verifying_key().to_encoded_point(false).as_bytes().to_vec();
                drop(sk);
                let cert_sha = sha256(&cert_der);

                let m = {
                    let Some(store) = self.machine.as_mut() else { return reply(status::LOCKED) };
                    if let Some(prev) = existing {
                        tri!(store.delete(&prev.id, &who));
                    }
                    tri!(store.add(NewItem {
                        persona: MACHINE_PERSONA,
                        recipient: me.clone(),
                        class: Class::AfterFirstUnlock,
                        kind: Kind::P256,
                        provenance: Provenance::ArcaGenerated,
                        account: sb_op::PK_ACCOUNT,
                        scope: &cert_der,
                        value: seed.as_ref(),
                    }))
                };
                drop(seed);
                *item = Some(m.id);
                tri!(self.bump_rollback_counter());

                let mut w = Writer::new();
                w.raw(&m.id.0);
                w.raw(&pk_sec1);
                w.raw(&cert_sha);
                w.bytes(&cert_der);
                ok(w.buf)
            }
            sb_op::SB_PK_ARCHIVE => {
                let replace = field!(r.u8());
                let scalar = field!(r.array::<32>());
                let cert_der = field!(r.bytes(sb_op::PK_CERT_MAX));
                field!(r.end());
                if !matches!(replace, 0 | 1) {
                    return malformed();
                }

                let scalar_buf = tri!(LockedBuf::from_slice(&scalar).map_err(Error::Io));
                let Ok(sk) = p256::ecdsa::SigningKey::from_slice(scalar_buf.as_ref()) else {
                    return malformed();
                };
                let Ok(parsed_cert) = parse_and_validate_x509_der(cert_der) else {
                    return malformed();
                };
                let Ok(cert_vk) = parsed_cert.verifying_key_p256() else {
                    return malformed();
                };
                if cert_vk != *sk.verifying_key() || parsed_cert.verify_self_signed_p256().is_err() {
                    return malformed();
                }

                let existing = {
                    let Some(store) = self.machine.as_ref() else { return reply(status::LOCKED) };
                    tri!(Self::find_machine_pk(store, &who))
                };
                if existing.is_some() && replace == 0 {
                    return reply(status::EXISTS);
                }

                let pk_sec1 = sk.verifying_key().to_encoded_point(false).as_bytes().to_vec();
                drop(sk);

                let m = {
                    let Some(store) = self.machine.as_mut() else { return reply(status::LOCKED) };
                    if let Some(prev) = existing {
                        tri!(store.delete(&prev.id, &who));
                    }
                    tri!(store.add(NewItem {
                        persona: MACHINE_PERSONA,
                        recipient: me.clone(),
                        class: Class::AfterFirstUnlock,
                        kind: Kind::P256,
                        provenance: Provenance::UserTyped,
                        account: sb_op::PK_ACCOUNT,
                        scope: cert_der,
                        value: scalar_buf.as_ref(),
                    }))
                };
                drop(scalar_buf);
                *item = Some(m.id);
                tri!(self.bump_rollback_counter());

                let mut w = Writer::new();
                w.raw(&m.id.0);
                w.raw(&pk_sec1);
                w.raw(&parsed_cert.sha256);
                ok(w.buf)
            }
            sb_op::SB_PK_INFO => {
                field!(r.end());
                let Some(store) = self.machine.as_mut() else { return reply(status::LOCKED) };
                let (id, sk, cert_der, cert_sha) = match Self::load_machine_pk(store, &who, item) {
                    Ok(v) => v,
                    Err(rep) => return rep,
                };
                let pk_sec1 = sk.verifying_key().to_encoded_point(false).as_bytes().to_vec();
                drop(sk);

                let mut w = Writer::new();
                w.raw(&id.0);
                w.raw(&pk_sec1);
                w.raw(&cert_sha);
                w.bytes(&cert_der);
                ok(w.buf)
            }
            sb_op::SB_PK_SIGN_AUTH => {
                let var_kind_u8 = field!(r.u8());
                let ts_raw = field!(r.array::<16>());
                let payload_esl = field!(r.bytes(48 * 1024));
                field!(r.end());

                let var_kind = match var_kind_u8 {
                    1 => SecureBootVarKind::Pk,
                    2 => SecureBootVarKind::Kek,
                    3 => SecureBootVarKind::Db,
                    _ => return malformed(),
                };
                let Ok(ts) = EfiTime::from_bytes(&ts_raw) else {
                    return malformed();
                };

                let Some(store) = self.machine.as_mut() else { return reply(status::LOCKED) };
                let (_, sk, cert_der, _) = match Self::load_machine_pk(store, &who, item) {
                    Ok(v) => v,
                    Err(rep) => return rep,
                };

                match build_signed_auth_var_for_update(
                    var_kind,
                    ts,
                    payload_esl,
                    &sk,
                    &cert_der,
                    &MicrosoftCaPolicy::Pinned2011And2023,
                ) {
                    Ok(auth_var) => ok(auth_var),
                    Err(_) => reply(status::DENIED),
                }
            }
            _ => reply(status::DENIED),
        }
    }

    // ── Vestibulum ───────────────────────────────────────────────────────

    fn user_dir(&self, user: &str) -> PathBuf {
        self.dir.join("users").join(user)
    }

    /// Vestibulum's ops. Those that try a passcode's key against a store are
    /// counted first ([`crate::guess`]).
    fn vestibulum_op(&mut self, op: u16, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let Ok(user) = r.str(caps::USER) else { return malformed() };
        if !valid_user(user) {
            return malformed();
        }
        let tries = matches!(op, op::V_UNLOCK | op::V_VERIFY | op::V_REWRAP) && r.remaining() > 0;
        let dir = self.user_dir(user);
        if !tries || !dir.join("header").exists() {
            let user = user.to_string();
            let rep = self.vestibulum_op_counted(op, body);
            if op == op::V_RECOVER && rep.status == status::OK {
                self.guesses.right(&user, &dir, std::time::Instant::now());
            }
            return rep;
        }
        if let Err(r) = self.can_try(op, user) {
            return r;
        }
        match self.guesses.begin(user, &dir, std::time::Instant::now()) {
            Ok(()) => {}
            Err(crate::guess::Refused::Wait(left)) => {
                let secs = u32::try_from(left.as_millis().div_ceil(1000)).unwrap_or(u32::MAX);
                return Reply { status: status::TOO_MANY_GUESSES, body: Body::Plain(secs.to_le_bytes().to_vec()) };
            }
            Err(crate::guess::Refused::Unsaved(e)) => {
                eprintln!("arcad: no passcode of {user}'s is tried: the try can't be counted: {e:?}");
                return reply(status::INTERNAL);
            }
        }
        // Whatever goes wrong from here on, a fault too, stays counted: the
        // passcode may have been used by then.
        let rep = self.vestibulum_op_counted(op, body);
        if rep.status == status::OK {
            self.guesses.right(user, &dir, std::time::Instant::now());
        }
        rep
    }

    /// What stops a passcode from being looked at, found before it is counted:
    /// a machine whose TPM is not ready must not use up its owner's tries.
    fn can_try(&mut self, op: u16, user: &str) -> Result<(), Reply> {
        let dir = self.user_dir(user);
        let opened = match self.stores.get(user) {
            Some(s) if op == op::V_REWRAP && s.state() != LockState::Unlocked => return Err(reply(status::LOCKED)),
            Some(_) => None,
            None if op == op::V_REWRAP => return Err(reply(status::LOCKED)),
            None => Some(Store::open(&dir, user).map_err(map_err)?),
        };
        let sealed = dir.join("user.tpm").exists();
        if !sealed && !opened.as_ref().or(self.stores.get(user)).is_some_and(Store::is_tpm_enrolled) {
            return Ok(());
        }
        if !self.ensure_tpm().map_err(map_err)? || !sealed {
            return Err(reply(status::INTERNAL));
        }
        if let (Some(c), Some(s)) = (self.read_tpm_counter().map_err(map_err)?, opened) {
            s.check_rollback(c).map_err(map_err)?;
        }
        Ok(())
    }

    fn vestibulum_op_counted(&mut self, op: u16, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let Ok(user) = r.str(caps::USER) else { return malformed() };
        if !valid_user(user) {
            return malformed();
        }
        let user = user.to_string();
        let root = |r: &mut Reader<'_>| -> Result<RootKey, Reply> {
            let b = r.raw(32).map_err(|_| malformed())?;
            RootKey::from_bytes(b).map_err(map_err)
        };
        match op {
            op::V_CREATE => {
                let a = match root(&mut r) {
                    Ok(k) => k,
                    Err(e) => return e,
                };
                let recovery = if r.remaining() > 0 {
                    match root(&mut r) {
                        Ok(k) => Some(k),
                        Err(e) => return e,
                    }
                } else {
                    None
                };
                let fido2 = if r.remaining() > 0 {
                    match r.bytes(64) {
                        Ok(f) => Some(f.to_vec()),
                        Err(_) => return malformed(),
                    }
                } else {
                    None
                };
                if r.end().is_err() {
                    return malformed();
                }
                if self.stores.contains_key(&user) || self.user_dir(&user).join("header").exists() {
                    return reply(status::EXISTS);
                }
                if !self.restore_allows_create(&user, recovery.as_ref()) {
                    return reply(status::DENIED);
                }
                let has_tpm = tri!(self.ensure_tpm());
                let user_dir = self.user_dir(&user);
                if has_tpm {
                    let Some(rec) = recovery else {
                        return reply(status::RECOVERY_REQUIRED);
                    };
                    if rec.as_bytes() == [0u8; 32] || rec.as_bytes() == a.as_bytes() {
                        return malformed();
                    }
                    let auth = crate::tpm::derive_user_tpm_auth(&a);
                    let (tpm_s, user_blob) = {
                        let rt = self.tpm.as_mut().ok_or(Error::Unsealed);
                        tri!(tri!(rt).prepare_user_secret(&auth))
                    };
                    let final_root = tri!(crate::tpm::derive_user_root(&a, &tpm_s, fido2.as_deref()));
                    let rec_pub = tri!(crate::tpm::recovery_pubkey(&rec));
                    let nv_counter = tri!(self.read_tpm_counter());
                    let (mut s, restored) = tri!(self.make_store(&user_dir, &user, &final_root, Some(&rec), true, Some(rec_pub)));
                    if let Err(e) = crate::tpm::TpmRuntime::write_user_secret(&user_dir, &user_blob, false) {
                        let _ = std::fs::remove_dir_all(&user_dir);
                        return map_err(e);
                    }
                    // A store brought back is anchored to this machine's
                    // counter, as after a TPM's loss (tpm-boot.md §4.4).
                    if let Some(c) = nv_counter {
                        tri!(if restored { s.reset_rollback_counter(c) } else { s.set_rollback_counter(c) });
                    }
                    tri!(s.set_backup_auth(tri!(crate::horreum::backup_auth(&rec)).as_ref()));
                    self.stores.insert(user.clone(), s);
                    tri!(self.after_create(&user));
                    ok(Vec::new())
                } else {
                    let rec_pub = recovery
                        .as_ref()
                        .and_then(|rec| crate::tpm::recovery_pubkey(rec).ok());
                    let (mut s, restored) = tri!(self.make_store(&user_dir, &user, &a, recovery.as_ref(), false, rec_pub));
                    if let Some(c) = tri!(self.read_tpm_counter()) {
                        tri!(if restored { s.reset_rollback_counter(c) } else { s.set_rollback_counter(c) });
                    }
                    if let Some(rec) = recovery.as_ref() {
                        tri!(s.set_backup_auth(tri!(crate::horreum::backup_auth(rec)).as_ref()));
                    }
                    self.stores.insert(user.clone(), s);
                    tri!(self.after_create(&user));
                    ok(Vec::new())
                }
            }
            op::V_UNLOCK => {
                let a = match root(&mut r) {
                    Ok(k) => k,
                    Err(e) => return e,
                };
                let fido2 = if r.remaining() > 0 {
                    match r.bytes(64) {
                        Ok(f) => Some(f.to_vec()),
                        Err(_) => return malformed(),
                    }
                } else {
                    None
                };
                if r.end().is_err() {
                    return malformed();
                }
                let user_dir = self.user_dir(&user);
                if !self.stores.contains_key(&user) && !user_dir.join("header").exists() {
                    return reply(status::NO_STORE);
                }
                let mut opened = if !self.stores.contains_key(&user) {
                    Some(tri!(Store::open(&user_dir, &user)))
                } else {
                    None
                };
                let user_tpm_exists = user_dir.join("user.tpm").exists();
                let store_tpm_enrolled = opened
                    .as_ref()
                    .unwrap_or_else(|| self.stores.get(&user).unwrap())
                    .is_tpm_enrolled();
                let is_tpm_store = user_tpm_exists || store_tpm_enrolled;

                if is_tpm_store {
                    if !tri!(self.ensure_tpm()) {
                        return reply(status::INTERNAL);
                    }
                    if !user_tpm_exists {
                        return reply(status::INTERNAL);
                    }
                    let nv_counter = tri!(self.read_tpm_counter());
                    {
                        let s_ref = opened
                            .as_ref()
                            .unwrap_or_else(|| self.stores.get(&user).unwrap());
                        if let Some(c) = nv_counter {
                            tri!(s_ref.check_rollback(c));
                        }
                    }
                    let auth = crate::tpm::derive_user_tpm_auth(&a);
                    let tpm_s = {
                        let rt = self.tpm.as_mut().unwrap();
                        match rt.unseal_user_secret(&user_dir, &auth) {
                            Ok(s) => s,
                            Err(crate::tpm::UserUnsealError::WrongPasscode) => {
                                return reply(status::WRONG_ROOT);
                            }
                            Err(crate::tpm::UserUnsealError::Lockout) => {
                                return reply(status::TPM_LOCKOUT);
                            }
                            Err(crate::tpm::UserUnsealError::Other(e)) => return map_err(e),
                        }
                    };
                    let final_root = tri!(crate::tpm::derive_user_root(&a, &tpm_s, fido2.as_deref()));
                    let persona_secrets = {
                        let rt = self.tpm.as_mut().unwrap();
                        tri!(rt.unseal_all_persona_secrets(&user_dir))
                    };
                    if let Some(mut s) = opened {
                        tri!(s.unlock_with_personas(&final_root, &persona_secrets));
                        self.stores.insert(user.clone(), s);
                    } else {
                        let s = self.stores.get_mut(&user).unwrap();
                        tri!(s.unlock_with_personas(&final_root, &persona_secrets));
                    }
                } else {
                    let nv_counter = tri!(self.read_tpm_counter());
                    if let Some(mut s) = opened.take() {
                        if let Some(c) = nv_counter {
                            tri!(s.check_rollback(c));
                        }
                        tri!(s.unlock(&a));
                        self.stores.insert(user.clone(), s);
                    } else {
                        let s = self.stores.get_mut(&user).unwrap();
                        if let Some(c) = nv_counter {
                            tri!(s.check_rollback(c));
                        }
                        tri!(s.unlock(&a));
                    }
                }
                // Recently deleted sign-ins past their 30 days go at login,
                // whether or not Passwords is opened. A failure here doesn't
                // fail the login; the next Passwords call tries again.
                if let Err(e) = self.purge_deleted(&user) {
                    eprintln!("arcad: purging Recently deleted for {user}: {e:?}");
                }
                ok(Vec::new())
            }
            op::V_VERIFY => {
                let user_dir = self.user_dir(&user);
                if !self.stores.contains_key(&user) && !user_dir.join("header").exists() {
                    return reply(status::NO_STORE);
                }
                if r.remaining() == 0 {
                    return ok(Vec::new());
                }
                let a = match root(&mut r) {
                    Ok(k) => k,
                    Err(e) => return e,
                };
                if r.end().is_err() {
                    return malformed();
                }
                // Not kept: a check leaves the store as closed as it was.
                let opened = match self.stores.contains_key(&user) {
                    true => None,
                    false => Some(tri!(Store::open(&user_dir, &user))),
                };
                // The same refusal as V_UNLOCK's: a store put back from an older
                // copy would answer for a passcode that was changed since.
                if let (Some(c), Some(s)) = (tri!(self.read_tpm_counter()), opened.as_ref().or(self.stores.get(&user))) {
                    tri!(s.check_rollback(c));
                }
                let enrolled = opened.as_ref().or(self.stores.get(&user)).is_some_and(Store::is_tpm_enrolled);
                let key = if enrolled || user_dir.join("user.tpm").exists() {
                    if !tri!(self.ensure_tpm()) {
                        return reply(status::INTERNAL);
                    }
                    let auth = crate::tpm::derive_user_tpm_auth(&a);
                    let Some(rt) = self.tpm.as_mut() else { return reply(status::INTERNAL) };
                    let tpm_s = match rt.unseal_user_secret(&user_dir, &auth) {
                        Ok(s) => s,
                        Err(crate::tpm::UserUnsealError::WrongPasscode) => return reply(status::WRONG_ROOT),
                        Err(crate::tpm::UserUnsealError::Lockout) => return reply(status::TPM_LOCKOUT),
                        Err(crate::tpm::UserUnsealError::Other(e)) => return map_err(e),
                    };
                    tri!(crate::tpm::derive_user_root(&a, &tpm_s, None))
                } else {
                    a
                };
                let Some(store) = opened.as_ref().or(self.stores.get(&user)) else { return reply(status::INTERNAL) };
                tri!(store.verify_root(&key));
                ok(Vec::new())
            }
            op::V_LOCK => {
                if r.end().is_err() {
                    return malformed();
                }
        #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
                if user == integration::SYNTHETIC_USER {
                    if let Some(management) = &self.legacy_smime_management {
                        management.store(true, std::sync::atomic::Ordering::Release);
                    }
                    if let Some(pending) = &self.legacy_smime_pending {
                        pending.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
                let should_bump = self
                    .stores
                    .get(&user)
                    .is_some_and(|s| s.state() != LockState::Sealed);
                if let Some(s) = self.stores.get_mut(&user) {
                    s.lock();
                }
                // The person logged out: their personas' folders lock. The
                // kernel writes back and forgets the group's plaintext
                // before each key goes (TKEY_DROP, E4.4).
                if let (Some(ids), Some(ring)) = (self.group_keys.remove(&user), self.keyring.as_mut()) {
                    for (_, id) in ids {
                        let _ = ring.drop_key(&id);
                    }
                }
                self.mail_sign_ins.lock(&user);
                self.mail_leases.retain(|_, l| !l.belongs_to(&user));
                self.handles.lock_user(&user);
                self.jars.lock(&user);
                if should_bump {
                    tri!(self.bump_rollback_counter());
                }
                ok(Vec::new())
            }
            op::V_REWRAP => {
                let (old_a, new_a) = match (root(&mut r), root(&mut r)) {
                    (Ok(a), Ok(b)) => (a, b),
                    _ => return malformed(),
                };
                if r.end().is_err() {
                    return malformed();
                }
                let Some(state) = self.stores.get(&user).map(|s| s.state()) else {
                    return reply(status::LOCKED);
                };
                if state != LockState::Unlocked {
                    return reply(status::LOCKED);
                }
                let user_dir = self.user_dir(&user);
                if self.is_user_tpm_enrolled(&user) {
                    if !tri!(self.ensure_tpm()) {
                        return reply(status::INTERNAL);
                    }
                    let old_auth = crate::tpm::derive_user_tpm_auth(&old_a);
                    let old_s = {
                        let rt = self.tpm.as_mut().unwrap();
                        match rt.unseal_user_secret(&user_dir, &old_auth) {
                            Ok(s) => s,
                            Err(crate::tpm::UserUnsealError::WrongPasscode) => {
                                return reply(status::WRONG_ROOT);
                            }
                            Err(crate::tpm::UserUnsealError::Lockout) => {
                                return reply(status::TPM_LOCKOUT);
                            }
                            Err(crate::tpm::UserUnsealError::Other(e)) => return map_err(e),
                        }
                    };
                    let old_root = tri!(crate::tpm::derive_user_root(&old_a, &old_s, None));
                    tri!(self.stores.get(&user).unwrap().verify_root(&old_root));

                    let new_auth = crate::tpm::derive_user_tpm_auth(&new_a);
                    let (new_s, new_blob) = {
                        let rt = self.tpm.as_mut().unwrap();
                        tri!(rt.prepare_user_secret(&new_auth))
                    };
                    let new_root = tri!(crate::tpm::derive_user_root(&new_a, &new_s, None));
                    tri!(self.stores.get_mut(&user).unwrap().rewrap_root(&old_root, &new_root));
                    tri!(crate::tpm::TpmRuntime::write_user_secret(&user_dir, &new_blob, true));
                    tri!(self.bump_rollback_counter());
                } else {
                    let s = self.stores.get_mut(&user).unwrap();
                    tri!(s.rewrap_root(&old_a, &new_a));
                }
                ok(Vec::new())
            }
            op::V_RECOVER => {
                let (rec, new_a) = match (root(&mut r), root(&mut r)) {
                    (Ok(a), Ok(b)) => (a, b),
                    _ => return malformed(),
                };
                if r.end().is_err() {
                    return malformed();
                }
                let user_dir = self.user_dir(&user);
                if !user_dir.join("header").exists() {
                    return reply(status::NO_STORE);
                }
                let mut s = tri!(Store::open(&user_dir, &user));
                // Verify recovery key BEFORE touching any TPM pin or user.tpm.
                tri!(s.verify_recovery(&rec));

                let was_tpm_store = s.is_tpm_enrolled() || user_dir.join("user.tpm").exists();
                let mut reenrolled = false;
                if self.tpm.as_mut().is_none_or(|rt| rt.read_nv_counter().is_err()) {
                    match crate::tpm::connect_transport(&self.tpm_config) {
                        Ok(Some(client)) => {
                            let (rt, re) = tri!(crate::tpm::TpmRuntime::open_or_reenroll_after_recovery(client, &self.dir));
                            self.tpm_failed = false;
                            self.tpm = Some(rt);
                            reenrolled = re;
                        }
                        Ok(None) => {
                            if was_tpm_store {
                                return reply(status::INTERNAL);
                            }
                        }
                        Err(e) => return map_err(e),
                    }
                }

                if let Some(rt) = self.tpm.as_mut() {
                    let rec_pub = tri!(crate::tpm::recovery_pubkey(&rec));
                    let persona_secrets = tri!(rt.recover_persona_secrets(
                        &user_dir,
                        &user,
                        &rec,
                        Some(&rec_pub),
                    ));
                    let new_auth = crate::tpm::derive_user_tpm_auth(&new_a);
                    let (new_s, new_blob) = tri!(rt.prepare_user_secret(&new_auth));
                    let new_root = tri!(crate::tpm::derive_user_root(&new_a, &new_s, None));
                    let nv_counter = rt.read_nv_counter().map_err(|e| e);
                    let nv_counter = tri!(nv_counter);
                    if !reenrolled {
                        tri!(s.check_rollback(nv_counter));
                    }
                    tri!(s.recover_root_with_personas(
                        &rec,
                        &new_root,
                        true,
                        Some(rec_pub),
                        &persona_secrets,
                    ));
                    if reenrolled || s.rollback_counter() < nv_counter {
                        tri!(s.reset_rollback_counter(nv_counter));
                    }
                    tri!(crate::tpm::TpmRuntime::write_user_secret(&user_dir, &new_blob, true));
                    if !s.has_backup_auth() {
                        tri!(s.set_backup_auth(tri!(crate::horreum::backup_auth(&rec)).as_ref()));
                    }
                    self.stores.insert(user.clone(), s);
                    tri!(self.bump_rollback_counter());
                } else {
                    // The recovery public key comes from the key just
                    // checked: a store made without it gets it here.
                    let rec_pub = tri!(crate::tpm::recovery_pubkey(&rec));
                    tri!(s.recover_root_with_personas(
                        &rec,
                        &new_a,
                        false,
                        Some(rec_pub),
                        &HashMap::new(),
                    ));
                    // A store made before the backup key gets it here: the
                    // person has just typed the recovery key it comes from.
                    if !s.has_backup_auth() {
                        tri!(s.set_backup_auth(tri!(crate::horreum::backup_auth(&rec)).as_ref()));
                    }
                    self.stores.insert(user.clone(), s);
                }
                ok(Vec::new())
            }
            op::V_ROTATE_PERSONA => {
                let Ok(persona) = r.str(caps::PERSONA) else { return malformed() };
                if r.end().is_err() || !arca_store::model::valid_persona(persona) {
                    return malformed();
                }
                let persona = persona.to_string();
                if !self.stores.get(&user).is_some_and(|s| s.state() == LockState::Unlocked) {
                    return reply(status::LOCKED);
                }
                if !self.is_user_tpm_enrolled(&user) {
                    return reply(status::UNSUPPORTED);
                }
                tri!(self.rotate_persona_wrapping_secret(&user, &persona));
                ok(Vec::new())
            }
            op::V_LOCK_PERSONA => {
                let Ok(persona) = r.str(caps::PERSONA) else { return malformed() };
                if r.end().is_err() || !arca_store::model::valid_persona(persona) {
                    return malformed();
                }
                let persona = persona.to_string();
                if persona == PERSONA || persona.eq_ignore_ascii_case("personal") {
                    return reply(status::DENIED);
                }
                let Some(state) = self.stores.get(&user).map(Store::state) else {
                    return reply(status::LOCKED);
                };
                if state != LockState::Unlocked {
                    return reply(status::LOCKED);
                }
                if self.stores.get(&user).is_some_and(|s| s.is_persona_locked(&persona)) {
                    return ok(Vec::new());
                }
                let vol_recipient = tri!(Recipient::service(crate::volume::RECIPIENT));
                let mut key_ids: Vec<[u8; 16]> = self
                    .group_keys
                    .get(&user)
                    .into_iter()
                    .flatten()
                    .filter(|(p, _)| p == &persona)
                    .map(|(_, id)| *id)
                    .collect();
                {
                    let store = self.stores.get(&user).unwrap();
                    let metas = tri!(store.list(&Access { persona: &persona, recipient: &vol_recipient }));
                    for m in metas {
                        if m.kind == Kind::VolumeKey {
                            if let Some((k, _, group)) = crate::volume::decode_group_scope(&m.scope) {
                                if group != 0 && !key_ids.contains(&k) {
                                    key_ids.push(k);
                                }
                            }
                        }
                    }
                }
                if let Some(ring) = self.keyring.as_mut() {
                    for id in &key_ids {
                        match ring.drop_key(id) {
                            Ok(()) => {}
                            Err(e) if e == libc::ENOENT => {}
                            Err(_) => return reply(status::INTERNAL),
                        }
                    }
                }
                if let Some(ids) = self.group_keys.get_mut(&user) {
                    ids.retain(|(p, _)| p != &persona);
                }
                tri!(self.stores.get_mut(&user).unwrap().lock_persona(&persona));
                self.handles.lock_persona(&user, &persona);
                self.mail_leases.retain(|_, l| !l.belongs_to_persona(&user, &persona));
                ok(Vec::new())
            }
            op::V_UNLOCK_PERSONA => {
                let Ok(persona) = r.str(caps::PERSONA) else { return malformed() };
                if r.end().is_err() || !arca_store::model::valid_persona(persona) {
                    return malformed();
                }
                let persona = persona.to_string();
                if persona == PERSONA || persona.eq_ignore_ascii_case("personal") {
                    return reply(status::DENIED);
                }
                let Some(state) = self.stores.get(&user).map(Store::state) else {
                    return reply(status::LOCKED);
                };
                if state != LockState::Unlocked {
                    return reply(status::LOCKED);
                }
                if !self.stores.get(&user).is_some_and(|s| s.is_persona_locked(&persona)) {
                    return ok(Vec::new());
                }
                let user_dir = self.user_dir(&user);
                let persona_secret = if self.is_user_tpm_enrolled(&user) {
                    if !tri!(self.ensure_tpm()) {
                        return reply(status::INTERNAL);
                    }
                    let rt = self.tpm.as_mut().unwrap();
                    tri!(rt.unseal_persona_secret(&user_dir, &persona))
                } else {
                    None
                };
                tri!(self.stores.get_mut(&user).unwrap().unlock_persona(&persona, persona_secret));
                let vol_recipient = tri!(Recipient::service(crate::volume::RECIPIENT));
                let who = Access { persona: &persona, recipient: &vol_recipient };
                let label = crate::volume::owner_label(&user, &persona);
                let mut loaded_keys = Vec::new();
                if self.keyring.is_some() {
                    let metas = {
                        let store = self.stores.get(&user).unwrap();
                        tri!(store.list(&who))
                    };
                    for m in metas {
                        if m.kind != Kind::VolumeKey {
                            continue;
                        }
                        // Its folders' key and the copies of it on backup disks.
                        let Some((key_id, uuid, group)) = crate::volume::decode_group_scope(&m.scope) else {
                            continue;
                        };
                        let (_, v) = {
                            let store = self.stores.get(&user).unwrap();
                            tri!(store.release(&m.id, &who, None))
                        };
                        if v.len() != crate::volume::VALUE_LEN {
                            return reply(status::INTERNAL);
                        }
                        let high_water = u64::from_le_bytes(v.as_ref()[32..].try_into().unwrap());
                        let info = crate::volume::LoadInfo {
                            key_id,
                            uuid,
                            group,
                            high_water,
                            owner_uid: 0,
                            owner_label: label.clone(),
                            older_read_only: false,
                            restored: false,
                        };
                        let key: &[u8; 32] = v.as_ref()[..32].try_into().unwrap();
                        match self.keyring.as_mut().unwrap().load(&info, key) {
                            Ok(()) => {}
                            Err(e) if e == libc::EEXIST => {}
                            Err(_) => {
                                let _ = self.stores.get_mut(&user).unwrap().lock_persona(&persona);
                                return reply(status::INTERNAL);
                            }
                        }
                        loaded_keys.push(key_id);
                    }
                    for key_id in loaded_keys {
                        self.note_group_key(&user, &persona, key_id);
                    }
                }
                ok(Vec::new())
            }
            op::V_STATE => {
                if r.end().is_err() {
                    return malformed();
                }
                let st = match self.stores.get(&user).map(|s| s.state()) {
                    None => 0,
                    Some(LockState::Sealed) => 1,
                    Some(LockState::Locked) => 2,
                    Some(LockState::Unlocked) => 3,
                };
                ok(vec![st])
            }
            op::V_KDF => {
                if r.end().is_err() {
                    return malformed();
                }
                match self.kdf(&user) {
                    Ok((salt, k)) => {
                        let mut w = Writer::new();
                        w.raw(&salt);
                        w.u32(k.m_kib);
                        w.u32(k.t_cost);
                        w.u32(k.p_cost);
                        ok(w.buf)
                    }
                    Err(e) => map_err(e),
                }
            }
            _ => reply(status::DENIED),
        }
    }

    /// The user's root-key derivation parameters. A name without a store gets
    /// the ones its store would be made with, and nothing is kept for it: the
    /// salt comes from [`salt_seed`], so it is the same at the next ask and
    /// after a restart.
    fn kdf(&self, user: &str) -> Result<([u8; arca_store::root::SALT_LEN], KdfParams), Error> {
        match std::fs::read(self.user_dir(user).join("kdf")) {
            Ok(b) => {
                let mut r = Reader::new(&b);
                let salt = r.array::<{ arca_store::root::SALT_LEN }>()?;
                let k = KdfParams { m_kib: r.u32()?, t_cost: r.u32()?, p_cost: r.u32()? };
                r.end()?;
                // Editing this record gains an attacker nothing: other parameters
                // or another salt give another root key, which fails to unwrap
                // the master. Only sanity is checked.
                if k.t_cost == 0 || k.p_cost == 0 || k.m_kib < 8 * k.p_cost {
                    return Err(Error::Corrupt("kdf parameters"));
                }
                return Ok((salt, k));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut salt = [0u8; arca_store::root::SALT_LEN];
        hkdf::Hkdf::<sha2::Sha256>::new(Some(self.salt_seed.as_ref().ok_or(Error::Corrupt("salt seed"))?), user.as_bytes())
            .expand(b"atrium-arca-kdf-salt-v1", &mut salt)
            .map_err(|_| Error::Corrupt("hkdf"))?;
        Ok((salt, self.kdf_default))
    }

    /// Keep the parameters `user`'s new store was made with beside it.
    fn save_kdf(&self, user: &str) -> Result<(), Error> {
        let (salt, k) = self.kdf(user)?;
        let mut w = Writer::new();
        w.raw(&salt);
        w.u32(k.m_kib);
        w.u32(k.t_cost);
        w.u32(k.p_cost);
        Ok(write_whole(&self.user_dir(user).join("kdf"), &w.buf)?)
    }

    // ── trusted UI ───────────────────────────────────────────────────────

    fn ui_op(&mut self, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        match op {
            op::U_GRANT | op::U_REVOKE => {
                let mut r = Reader::new(body);
                let parsed = (|| {
                    let user = r.str(caps::USER)?.to_string();
                    let publisher = r.array::<32>()?;
                    let app_id = r.str(caps::APP_ID)?.to_string();
                    let id = ItemId(r.array::<16>()?);
                    r.end()?;
                    Ok::<_, Error>((user, publisher, app_id, id))
                })();
                let Ok((user, publisher, app_id, id)) = parsed else { return malformed() };
                *item = Some(id);
                let Ok(app) = Recipient::app(publisher, &app_id) else { return malformed() };
                let Some(s) = self.stores.get_mut(&user) else { return reply(status::LOCKED) };
                let who = Access { persona: PERSONA, recipient: &app };
                let m = tri!(s.meta(&id, &who));
                if m.kind.shape() == Shape::Key {
                    return reply(status::NOT_RELEASABLE);
                }
                let (set, clear) = if op == op::U_GRANT {
                    (flags::APP_HELD_GRANTED, 0)
                } else {
                    (0, flags::APP_HELD_GRANTED)
                };
                tri!(s.set_flags(&id, &who, set, clear));
                ok(Vec::new())
            }
            op::U_ACCOUNTS | op::U_HOLD | op::U_HANDLE | op::U_GENERATE => self.field_op(op, body, item),
            op::U_HOLD_PRINT_PIN => self.hold_print_pin(body),
            op::U_STORE_PRINT_LOGIN => self.store_print_login(body, item),
            op::U_SAVE_PRINT_PIN => self.saved_print_pin(body, true, item),
            op::U_USE_SAVED_PRINT_PIN => self.saved_print_pin(body, false, item),
            op::U_SMIME_IMPORT | op::U_SMIME_PROVISION => self.smime_import(body, item, op == op::U_SMIME_PROVISION),
            op::U_SMIME_FORGET => self.smime_forget(body, item),
            op::U_DROP => {
                let Ok(h) = <[u8; 16]>::try_from(body) else { return malformed() };
                self.handles.drop_handle(&h);
                ok(Vec::new())
            }
            _ => reply(status::DENIED),
        }
    }

    fn store_print_login(&mut self, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let (user, persona, key, uuid) = print_pin_binding(&mut r)?;
            let recipient = Recipient::printer(key, uuid)?;
            let account = r.str(caps::ACCOUNT)?;
            let password = r.bytes(1024)?;
            r.end()?;
            Ok::<_, Error>((user, persona, recipient, account, password))
        })();
        let Ok((user, persona, recipient, account, password)) = parsed else { return malformed() };
        if account.is_empty() || account.contains(':') || account.chars().any(char::is_control)
            || password.is_empty() || password.iter().any(u8::is_ascii_control)
        {
            return malformed();
        }
        if !self.stores.get(user).is_some_and(|s| s.state() == LockState::Unlocked) {
            return reply(status::LOCKED);
        }
        tri!(self.ensure_persona_secret(user, persona));
        let Some(store) = self.stores.get_mut(user) else {
            return reply(status::LOCKED);
        };
        let access = Access { persona, recipient: &recipient };
        let existing = tri!(store.list(&access)).into_iter().find(|m| m.kind == Kind::Password);
        let meta = match existing {
            Some(m) => tri!(store.update(&m.id, &access, password, Some(account))),
            None => tri!(store.add(NewItem {
                persona, recipient, class: Class::WhileUnlocked, kind: Kind::Password,
                provenance: Provenance::UserTyped, account, scope: b"", value: password,
            })),
        };
        *item = Some(meta.id);
        ok(Vec::new())
    }

    fn print_login_grant(&mut self, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let (user, persona, key, uuid) = print_pin_binding(&mut r)?;
            r.end()?;
            Ok::<_, Error>((user, persona, Recipient::printer(key, uuid)?))
        })();
        let Ok((user, persona, recipient)) = parsed else { return malformed() };
        let Some(store) = self.stores.get(user).filter(|s| s.state() == LockState::Unlocked) else {
            // An ordinary job can proceed without credentials.
            return ok(Vec::new());
        };
        let access = Access { persona, recipient: &recipient };
        let Some(meta) = tri!(store.list(&access)).into_iter().find(|m| m.kind == Kind::Password) else {
            return ok(Vec::new());
        };
        let entry = crate::handles::Entry {
            user: user.into(), persona: persona.into(), recipient,
            source: crate::handles::Source::Item(meta.id),
            expires: std::time::Instant::now() + crate::handles::TTL,
            generated: false, hold: crate::handles::HOLD_PRINT_LOGIN, printer: None,
        };
        self.handles.issue(entry).map_or_else(|| reply(status::FULL), |h| ok(h.to_vec()))
    }

    fn take_print_login(&mut self, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let h = r.array::<16>()?;
            let recipient = Recipient::printer(r.array::<32>()?, r.str(36)?)?;
            r.end()?;
            Ok::<_, Error>((h, recipient))
        })();
        let Ok((h, recipient)) = parsed else { return malformed() };
        let Some(entry) = self.handles.take_print_login(&h, &recipient) else { return reply(status::DENIED) };
        let crate::handles::Source::Item(id) = entry.source else { return reply(status::DENIED) };
        let Some(store) = self.stores.get(&entry.user).filter(|s| s.state() == LockState::Unlocked) else {
            return reply(status::LOCKED);
        };
        let (meta, password) = tri!(store.release(&id, &Access { persona: &entry.persona, recipient: &recipient }, None));
        if meta.kind != Kind::Password { return reply(status::DENIED); }
        let n = meta.account.len();
        let mut login = tri!(LockedBuf::zeroed(n + 1 + password.len()).map_err(Error::Io));
        login.as_mut()[..n].copy_from_slice(meta.account.as_bytes());
        login.as_mut()[n] = b':';
        login.as_mut()[n + 1..].copy_from_slice(password.as_ref());
        Reply { status: status::OK, body: Body::Secret(login) }
    }

    fn hold_print_pin(&mut self, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let (user, persona, key, uuid) = print_pin_binding(&mut r)?;
            let pin = r.bytes(255)?;
            r.end()?;
            Ok::<_, Error>((user, persona, key, uuid, pin))
        })();
        let Ok((user, persona, key, uuid, pin)) = parsed else { return malformed() };
        if pin.is_empty() || !pin.iter().all(u8::is_ascii_digit) {
            return malformed();
        }
        if !self.print_user_unlocked(user) {
            return reply(status::LOCKED);
        }
        let value = tri!(LockedBuf::from_slice(pin).map_err(Error::Io));
        let entry = crate::handles::Entry {
            user: user.into(),
            persona: persona.into(),
            recipient: Recipient::Service("prelum-ipp".into()),
            source: crate::handles::Source::Pending(value),
            expires: std::time::Instant::now() + crate::handles::TTL,
            generated: false,
            hold: crate::handles::HOLD_PRINT_PIN,
            printer: Some((key, uuid.into())),
        };
        self.handles.issue(entry).map_or_else(|| reply(status::FULL), |h| ok(h.to_vec()))
    }

    fn saved_print_pin(&mut self, body: &[u8], save: bool, item: &mut Option<ItemId>) -> Reply {
        use crate::handles::{Entry, Source, HOLD_PRINT_PIN, TTL};
        let mut r = Reader::new(body);
        let parsed = (|| {
            let (user, persona, key, uuid) = print_pin_binding(&mut r)?;
            let recipient = Recipient::printer(key, uuid)?;
            let pin = if save { Some(r.bytes(255)?) } else { None };
            r.end()?;
            Ok::<_, Error>((user, persona, key, uuid, recipient, pin))
        })();
        let Ok((user, persona, key, uuid, recipient, pin)) = parsed else { return malformed() };
        if pin.is_some_and(|p| p.is_empty() || !p.iter().all(u8::is_ascii_digit)) {
            return malformed();
        }
        if !self.stores.get(user).is_some_and(|s| s.state() == LockState::Unlocked) {
            return reply(status::LOCKED);
        }
        tri!(self.ensure_persona_secret(user, persona));
        let Some(store) = self.stores.get_mut(user) else {
            return reply(status::LOCKED);
        };
        let access = Access { persona, recipient: &recipient };
        let current = tri!(store.list(&access)).into_iter().find(|m| m.kind == Kind::PrintPin);
        let meta = match (pin, current) {
            (Some(pin), Some(m)) => tri!(store.update(&m.id, &access, pin, None)),
            (Some(pin), None) => tri!(store.add(NewItem {
                persona, recipient: recipient.clone(), class: Class::WhileUnlocked, kind: Kind::PrintPin,
                provenance: Provenance::UserTyped, account: "", scope: b"", value: pin,
            })),
            (None, Some(m)) => m,
            (None, None) => return reply(status::DENIED),
        };
        *item = Some(meta.id);
        let entry = Entry {
            user: user.into(), persona: persona.into(), recipient, source: Source::Item(meta.id),
            expires: std::time::Instant::now() + TTL, generated: false, hold: HOLD_PRINT_PIN,
            printer: Some((key, uuid.into())),
        };
        self.handles.issue(entry).map_or_else(|| reply(status::FULL), |h| ok(h.to_vec()))
    }

    fn print_user_unlocked(&self, user: &str) -> bool {
        self.stores.get(user).is_some_and(|store| store.state() == LockState::Unlocked)
    }

    fn take_print_pin(&mut self, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let handle = r.array::<16>()?;
            let binding = print_pin_binding(&mut r)?;
            r.end()?;
            Ok::<_, Error>((handle, binding))
        })();
        let Ok((handle, (user, persona, key, uuid))) = parsed else { return malformed() };
        if !self.print_user_unlocked(user) {
            return reply(status::LOCKED);
        }
        use crate::handles::Source;
        let Some(entry) = self.handles.take_print_pin(&handle, user, persona, &key, uuid) else {
            return reply(status::DENIED);
        };
        let pin = match entry.source {
            Source::Pending(pin) => pin,
            Source::Item(id) => {
                let access = Access { persona, recipient: &entry.recipient };
                let (meta, pin) = tri!(self.stores[user].release(&id, &access, None));
                if meta.kind != Kind::PrintPin { return reply(status::DENIED); }
                pin
            }
        };
        Reply { status: status::OK, body: Body::Secret(pin) }
    }

    /// The credential field's ops. The recipient is the field's parent app,
    /// which arca-ui resolved from the launch registry by the parent's uid.
    fn field_op(&mut self, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        use crate::handles::{Entry, Source};
        let mut r = Reader::new(body);
        let parsed = (|| {
            let user = r.str(caps::USER)?.to_string();
            let publisher = r.array::<32>()?;
            let app_id = r.str(caps::APP_ID)?.to_string();
            Ok::<_, Error>((user, publisher, app_id))
        })();
        let Ok((user, publisher, app_id)) = parsed else { return malformed() };
        let Ok(app) = Recipient::app(publisher, &app_id) else { return malformed() };
        let Some(store) = self.stores.get(&user) else { return reply(status::LOCKED) };
        let who = Access { persona: PERSONA, recipient: &app };
        let entry = |source, generated, hold| Entry {
            user: user.clone(),
            persona: PERSONA.into(),
            recipient: app.clone(),
            source,
            expires: std::time::Instant::now() + crate::handles::TTL,
            generated,
            hold,
            printer: None,
        };
        let issued = |h: Option<[u8; 16]>| match h {
            Some(h) => ok(h.to_vec()),
            None => reply(status::FULL),
        };
        match op {
            op::U_ACCOUNTS => {
                if r.end().is_err() {
                    return malformed();
                }
                let items = tri!(store.list(&who));
                let mut w = Writer::new();
                let pw: Vec<_> = items.into_iter().filter(|m| m.kind == Kind::Password).collect();
                w.u32(pw.len() as u32);
                for m in pw {
                    w.raw(&m.id.0);
                    w.str(&m.account);
                }
                ok(w.buf)
            }
            op::U_HOLD => {
                let Ok(v) = r.bytes(caps::VALUE) else { return malformed() };
                let hold = match r.remaining() {
                    0 => 0,
                    _ => match r.u8() {
                        Ok(h @ (op::HOLD_FOR_WIFI | op::HOLD_FOR_RECOVERY | op::HOLD_FOR_VPN)) => h,
                        _ => return malformed(),
                    },
                };
                if r.end().is_err() || v.is_empty() {
                    return malformed();
                }
                if store.state() != LockState::Unlocked {
                    return reply(status::LOCKED); // passwords are while-unlocked
                }
                let v = tri!(LockedBuf::from_slice(v).map_err(Error::Io));
                issued(self.handles.issue(entry(Source::Pending(v), false, hold)))
            }
            op::U_HANDLE => {
                let Ok(id) = r.array::<16>() else { return malformed() };
                if r.end().is_err() {
                    return malformed();
                }
                let id = ItemId(id);
                *item = Some(id);
                let m = match store.meta(&id, &who) {
                    Ok(m) => m,
                    // While locked, a while-unlocked item's group isn't in
                    // memory, so it looks absent: tell Arca's own UI the
                    // real reason, so the chip says "locked", not "no".
                    Err(_) if store.state() != LockState::Unlocked => return reply(status::LOCKED),
                    Err(e) => return map_err(e),
                };
                if m.kind != Kind::Password {
                    return reply(status::DENIED);
                }
                if m.class != Class::AfterFirstUnlock && store.state() != LockState::Unlocked {
                    return reply(status::LOCKED);
                }
                issued(self.handles.issue(entry(Source::Item(id), false, 0)))
            }
            op::U_GENERATE => {
                if r.end().is_err() {
                    return malformed();
                }
                if store.state() != LockState::Unlocked {
                    return reply(status::LOCKED);
                }
                let v = tri!(generate_password());
                issued(self.handles.issue(entry(Source::Pending(v), true, 0)))
            }
            _ => reply(status::DENIED),
        }
    }

    // ── the web broker ───────────────────────────────────────────────────

    /// A ticket for one credentialed request (arca.md §8.2). Only for a
    /// user whose store is open: a ticket is useless otherwise.
    fn broker_ticket(&mut self, user: &str, body: &[u8]) -> Reply {
        use crate::tickets::{Reason, Ticket};
        let mut r = Reader::new(body);
        let parsed = (|| {
            let ep = crate::proto::read_endpoint(&mut r)?;
            let partition = r.str(caps::HOST)?;
            let method = r.u8()?;
            let path = r.str(PATH_MAX)?;
            let reason = r.u8()?;
            let initiator = r.str(caps::HOST)?;
            let gesture = r.u8()?;
            let query = if r.remaining() > 0 { r.str(QUERY_MAX)? } else { "" };
            r.end()?;
            Ok::<_, Error>((ep, partition, method, path, reason, initiator, gesture, query))
        })();
        let Ok((ep, partition, method, path, reason, initiator, gesture, query)) = parsed else { return malformed() };
        let (Recipient::Endpoint { host, port, .. }, Some(reason)) = (ep, Reason::from_u8(reason)) else { return malformed() };
        if Recipient::endpoint(Scheme::Https, &host, port, Some(partition)).is_err()
            || !(1..=6).contains(&method)
            || !path.starts_with('/')
            || !uri_text(path, true)
            || !uri_text(query, false)
            || gesture > 1
            || (!initiator.is_empty() && Recipient::endpoint(Scheme::Https, initiator, 443, None).is_err())
        {
            return malformed();
        }
        if !self.stores.contains_key(user) {
            return reply(status::LOCKED);
        }
        let t = Ticket {
            user: user.into(),
            partition: partition.into(),
            host,
            port,
            method,
            path: path.into(),
            query: query.into(),
            reason,
            initiator: initiator.to_ascii_lowercase(),
            gesture: gesture == 1,
        };
        match self.tickets.issue(t) {
            Ok(id) => ok(id.to_vec()),
            Err(_) => reply(status::FULL),
        }
    }

    /// Forget web cookie jars: one partition, or an Unrecorded trail's (or
    /// every Unrecorded trail's) by prefix (`broker_op::W_FORGET`).
    fn broker_forget(&mut self, user: &str, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let p = r.str(caps::HOST)?;
            let prefix = r.u8()?;
            r.end()?;
            Ok::<_, Error>((p, prefix))
        })();
        let Ok((partition, prefix)) = parsed else { return malformed() };
        let ok_ask = match prefix {
            0 => Recipient::endpoint(Scheme::Https, partition, 443, Some(partition)).is_ok(),
            1 => broker_op::forget_prefix_ok(partition),
            _ => false,
        };
        if !ok_ask {
            return malformed();
        }
        // Unrecorded jars are in memory; Personal ones in the store.
        let mem = self.jars.forget(user, partition, prefix == 1);
        let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
        let jars: Vec<Recipient> = tri!(store.recipients())
            .into_iter()
            .filter(|(persona, rec)| {
                persona == broker_op::WEB_PERSONA
                    && matches!(rec, Recipient::Endpoint { partition: Some(p), .. }
                        if if prefix == 1 { p.starts_with(partition) } else { p == partition })
            })
            .map(|(_, rec)| rec)
            .collect();
        let mut n = (mem > 0) as u32;
        for rec in &jars {
            tri!(store.forget(&Access { persona: broker_op::WEB_PERSONA, recipient: rec }));
            n += 1;
        }
        if !jars.is_empty() {
            tri!(self.bump_rollback_counter());
        }
        ok(n.to_le_bytes().to_vec())
    }

    /// A typed password goes with the form the person pressed to send
    /// (`broker_op::W_HANDLE_FOR`).
    fn broker_handle_for(&mut self, user: &str, publisher: &[u8; 32], app_id: &str, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let h = r.array::<16>()?;
            let ep = crate::proto::read_endpoint(&mut r)?;
            let partition = r.str(caps::HOST)?.to_string();
            r.end()?;
            Ok::<_, Error>((h, ep, partition))
        })();
        let Ok((h, ep, partition)) = parsed else { return malformed() };
        let Recipient::Endpoint { scheme, host, port, .. } = ep else { return malformed() };
        let Ok(to) = Recipient::endpoint(scheme, &host, port, Some(&partition)) else { return malformed() };
        let Ok(from) = Recipient::app(*publisher, app_id) else { return malformed() };
        match self.handles.rebind(&h, user, &from, broker_op::WEB_PERSONA, to) {
            Some(n) => ok(n.to_vec()),
            None => reply(status::DENIED),
        }
    }

    /// "Sign out here" (`broker_op::W_SIGN_OUT`): one partition's session
    /// cookies go, in memory or in the store.
    fn broker_sign_out(&mut self, user: &str, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let Ok(partition) = r.str(caps::HOST) else { return malformed() };
        if r.end().is_err() || Recipient::endpoint(Scheme::Https, partition, 443, Some(partition)).is_err() {
            return malformed();
        }
        let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
        if store.state() != arca_store::LockState::Unlocked {
            return reply(status::LOCKED);
        }
        if crate::jar::in_memory(partition) {
            let n = self.jars.sign_out(user, partition) as u32;
            return ok(n.to_le_bytes().to_vec());
        }
        let groups: Vec<Recipient> = tri!(store.recipients())
            .into_iter()
            .filter(|(persona, rec)| {
                persona == broker_op::WEB_PERSONA
                    && matches!(rec, Recipient::Endpoint { partition: Some(p), .. } if p == partition)
            })
            .map(|(_, rec)| rec)
            .collect();
        let mut n = 0u32;
        for rec in &groups {
            let who = Access { persona: broker_op::WEB_PERSONA, recipient: rec };
            for m in tri!(store.list(&who)).into_iter().filter(|m| m.kind == Kind::Cookie) {
                // A session cookie, or one whose scope can't be read.
                if crate::cookie::Attrs::decode(&m.scope).is_none_or(|a| a.expires.is_none()) {
                    tri!(store.delete(&m.id, &who));
                    n += 1;
                }
            }
        }
        if n > 0 {
            tri!(self.bump_rollback_counter());
        }
        ok(n.to_le_bytes().to_vec())
    }

    /// A cookied view's `document.cookie` (`broker_op::W_SCRIPT_COOKIES`):
    /// what a request there would carry, without the `HttpOnly` cookies.
    fn broker_script_cookies(&mut self, user: &str, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let ep = crate::proto::read_endpoint(&mut r)?;
            let partition = r.str(caps::HOST)?;
            let path = r.str(1024)?;
            r.end()?;
            Ok::<_, Error>((ep, partition, path))
        })();
        let Ok((ep, partition, path)) = parsed else { return malformed() };
        let Recipient::Endpoint { host, port, .. } = ep else { return malformed() };
        if !path.starts_with('/') || Recipient::endpoint(Scheme::Https, &host, port, Some(partition)).is_err() {
            return malformed();
        }
        if !self.stores.get(user).is_some_and(|s| s.state() == LockState::Unlocked) {
            return reply(status::LOCKED);
        }
        let now = (self.clock)();
        let found = if crate::jar::in_memory(partition) {
            tri!(self.jars.script_matching(user, partition, &host, path, now).map_err(Error::Io))
        } else {
            let Some(store) = self.stores.get_mut(user) else { return reply(status::LOCKED) };
            let mut found = Vec::new();
            for d in crate::cookie::candidate_domains(&host) {
                let Ok(rec) = Recipient::endpoint(Scheme::Https, &d, port, Some(partition)) else { continue };
                let who = Access { persona: broker_op::WEB_PERSONA, recipient: &rec };
                for m in tri!(store.list(&who)).into_iter().filter(|m| m.kind == Kind::Cookie) {
                    let Some(a) = crate::cookie::Attrs::decode(&m.scope) else { continue };
                    if !a.http_only && crate::cookie::applies(&d, &a, &host, path, now) {
                        let (_, v) = tri!(store.release(&m.id, &who, None));
                        found.push((m.account, v, a.path.len(), a.created));
                    }
                }
            }
            found
        };
        if found.is_empty() {
            return ok(Vec::new());
        }
        Reply { status: status::OK, body: Body::Secret(tri!(crate::cookie::header(found).map_err(Error::Io))) }
    }

    /// A cookie a page's script wrote, kept because the reader took the
    /// transition that wrote it (`broker_op::W_SCRIPT_SET_COOKIE`).
    fn broker_script_set_cookie(&mut self, user: &str, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let parsed = (|| {
            let ep = crate::proto::read_endpoint(&mut r)?;
            let partition = r.str(caps::HOST)?;
            let path = r.str(PATH_MAX)?;
            let line = r.str(COOKIE_NAME_MAX + COOKIE_VALUE_MAX + COOKIE_ATTRS_MAX + 2)?;
            r.end()?;
            Ok::<_, Error>((ep, partition.to_string(), path.to_string(), line.to_string()))
        })();
        let Ok((ep, partition, path, line)) = parsed else { return malformed() };
        let Recipient::Endpoint { host, port, .. } = ep else { return malformed() };
        if !path.starts_with('/') || Recipient::endpoint(Scheme::Https, &host, port, Some(&partition)).is_err() {
            return malformed();
        }
        if !self.stores.get(user).is_some_and(|s| s.state() == LockState::Unlocked) {
            return reply(status::LOCKED);
        }
        // `document.cookie = "n=v; attrs"`: as a Set-Cookie header's value.
        let (pair, attrs) = line.split_once(';').unwrap_or((&line, ""));
        let Some((name, value)) = pair.split_once('=') else { return reply(status::DENIED) };
        let now = (self.clock)();
        let Ok(sc) = crate::cookie::parse(name.trim(), value.trim().as_bytes(), attrs.as_bytes(), &host, &path, now) else {
            return reply(status::DENIED);
        };
        match self.put_cookie(user, broker_op::WEB_PERSONA, port, Some(&partition), sc, now, true) {
            Ok(_) => ok(Vec::new()),
            Err(r) => r,
        }
    }

    /// The sign-on token a VPN gateway set in its sign-in window's jar:
    /// the crypta service's, as `<profile>/sso@<host>`, bound to the host
    /// that set it; the engine asks for its own gateway's only, once.
    fn vpn_token(&mut self, profile: &str, host: &str, value: &[u8], item: &mut Option<ItemId>) -> Reply {
        if value.is_empty() || value.len() > 8192 {
            return reply(status::DENIED);
        }
        let Ok(me) = Recipient::service(op::CRYPTA_SERVICE) else { return reply(status::UNKNOWN_PEER) };
        let Some(store) = self.machine.as_mut() else { return reply(status::LOCKED) };
        let who = Access { persona: MACHINE_PERSONA, recipient: &me };
        let account = format!("{profile}/sso@{host}");
        let old: Vec<ItemId> = tri!(store.list(&who)).into_iter().filter(|m| m.account == account).map(|m| m.id).collect();
        let m = tri!(store.add(NewItem {
            persona: MACHINE_PERSONA,
            recipient: me.clone(),
            class: Class::AfterFirstUnlock,
            kind: Kind::OAuthToken,
            provenance: Provenance::ServerSet,
            account: &account,
            scope: b"",
            value,
        }));
        for o in old {
            let _ = store.delete(&o, &who);
        }
        *item = Some(m.id);
        ok(Vec::new())
    }

    /// A VPN profile's sign-in jar, everywhere it can be reached: memory,
    /// and every unlocked person's store. A locked store keeps its copy
    /// until the profile's name is used again (cryptad asks at `create`
    /// too).
    fn vpn_forget_jar(&mut self, prefix: &str) -> Reply {
        let mut n = 0u32;
        let users: Vec<String> = self.stores.keys().cloned().collect();
        for user in &users {
            n += (self.jars.forget(user, prefix, true) > 0) as u32;
            let Some(store) = self.stores.get_mut(user) else { continue };
            let jars: Vec<Recipient> = tri!(store.recipients())
                .into_iter()
                .filter(|(persona, rec)| {
                    persona == broker_op::WEB_PERSONA && matches!(rec, Recipient::Endpoint { partition: Some(p), .. } if p.starts_with(prefix))
                })
                .map(|(_, rec)| rec)
                .collect();
            for rec in &jars {
                tri!(store.forget(&Access { persona: broker_op::WEB_PERSONA, recipient: rec }));
                n += 1;
            }
        }
        if n > 0 {
            tri!(self.bump_rollback_counter());
        }
        ok(n.to_le_bytes().to_vec())
    }

    /// Keep one cookie a web courier (or, `script`, a page's
    /// `document.cookie`) set, by Arca's rules: one per (name, domain,
    /// path, host-only), expired ones gone, the group's oldest out when
    /// full. An Unrecorded partition's go to memory. A script's never
    /// carries or replaces an `HttpOnly` one.
    #[allow(clippy::too_many_arguments)]
    fn put_cookie(&mut self, user: &str, persona: &str, port: u16, partition: Option<&str>,
                  sc: crate::cookie::SetCookie, now: u64, script: bool) -> Result<Option<ItemId>, Reply> {
        if script && sc.attrs.http_only {
            return Err(reply(status::DENIED));
        }
        let Ok(rec) = Recipient::endpoint(Scheme::Https, &sc.domain, port, partition) else {
            return Err(reply(status::DENIED));
        };
        // An Unrecorded trail's jar is never written (crate::jar).
        if let Some(p) = partition.filter(|p| crate::jar::in_memory(p)) {
            if !self.stores.get(user).is_some_and(|s| s.state() == arca_store::LockState::Unlocked) {
                return Err(reply(status::LOCKED));
            }
            if script && self.jars.http_only_named(user, p, &sc) {
                return Err(reply(status::DENIED));
            }
            tri_r!(self.jars.set(user, p, sc, now).map_err(Error::Io));
            return Ok(None);
        }
        let who = Access { persona, recipient: &rec };
        if !self.stores.contains_key(user) {
            return Err(reply(status::LOCKED));
        }
        tri_r!(self.ensure_persona_secret(user, persona));
        let Some(store) = self.stores.get_mut(user) else { return Err(reply(status::LOCKED)) };
        let mut sc = sc;
        let mut cookies: Vec<(ItemId, Option<crate::cookie::Attrs>, String)> = tri_r!(store.list(&who))
            .into_iter()
            .filter(|m| m.kind == Kind::Cookie)
            .map(|m| (m.id, crate::cookie::Attrs::decode(&m.scope), m.account))
            .collect();
        // One cookie per (name, domain, path, host-only): a new one
        // replaces it, keeping its creation time; an expired one
        // deletes it. An unreadable scope is dropped.
        let same = |a: &Option<crate::cookie::Attrs>, n: &str| {
            a.as_ref().is_none_or(|a| n == sc.name && a.path == sc.attrs.path && a.host_only == sc.attrs.host_only)
        };
        // ★ A script never replaces an HttpOnly cookie (RFC 6265bis
        // §5.7 step 21).
        if script && cookies.iter().any(|(_, a, n)| a.as_ref().is_some_and(|a| a.http_only) && same(a, n)) {
            return Err(reply(status::DENIED));
        }
        for (id, a, n) in &cookies {
            if same(a, n) {
                if let Some(a) = a {
                    sc.attrs.created = a.created;
                }
                tri_r!(store.delete(id, &who));
            }
        }
        cookies.retain(|(_, a, n)| !same(a, n));
        if sc.expired(now) {
            return Ok(None);
        }
        // Expired ones go; then, if the group is full, the oldest.
        let mut live: Vec<(ItemId, u64)> = Vec::new();
        for (id, a, _) in &cookies {
            match a {
                Some(a) if a.expires.is_none_or(|e| e > now) => live.push((*id, a.created)),
                _ => tri_r!(store.delete(id, &who)),
            }
        }
        live.sort_by_key(|c| c.1);
        let excess = (live.len() + 1).saturating_sub(crate::cookie::PER_GROUP);
        for (id, _) in live.iter().take(excess) {
            tri_r!(store.delete(id, &who));
        }
        let scope = sc.attrs.encode();
        let m = tri_r!(store.add(NewItem {
            persona,
            recipient: rec.clone(),
            class: Class::AfterFirstUnlock,
            kind: Kind::Cookie,
            provenance: Provenance::ServerSet,
            account: &sc.name,
            scope: &scope,
            value: &sc.value,
        }));
        Ok(Some(m.id))
    }

    /// The accounts Arca holds for a site (`broker_op::W_ACCOUNTS`): names
    /// of passkeys and web passwords, never a value.
    fn broker_accounts(&mut self, user: &str, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        let Ok(site) = r.str(caps::HOST) else { return malformed() };
        if r.end().is_err() || Recipient::rp_id(site).is_err() {
            return malformed();
        }
        let Some(store) = self.stores.get(user) else { return reply(status::LOCKED) };
        if store.state() != arca_store::LockState::Unlocked {
            return reply(status::LOCKED);
        }
        let under = |h: &str| h == site || h.strip_suffix(site).is_some_and(|p| p.ends_with('.'));
        let mut found: Vec<(u8, String)> = Vec::new();
        for (persona, rec) in tri!(store.recipients()) {
            let kind = match &rec {
                Recipient::RpId(rp) if persona == PERSONA && under(rp) => broker_op::ACCOUNT_PASSKEY,
                Recipient::Endpoint { scheme: Scheme::Https, host, .. } if persona == broker_op::WEB_PERSONA && under(host) => broker_op::ACCOUNT_PASSWORD,
                _ => continue,
            };
            let want = |k: Kind| {
                if kind == broker_op::ACCOUNT_PASSKEY {
                    matches!(k, Kind::P256 | Kind::DeviceBoundP256)
                } else {
                    k == Kind::Password
                }
            };
            for m in tri!(store.list(&Access { persona: &persona, recipient: &rec })) {
                if want(m.kind) && !found.iter().any(|(k, a)| *k == kind && *a == m.account) {
                    found.push((kind, m.account));
                }
            }
        }
        found.sort();
        found.truncate(broker_op::ACCOUNTS_MAX);
        let mut w = Writer::new();
        w.u32(found.len() as u32);
        for (k, a) in &found {
            w.u8(*k);
            w.str(a);
        }
        ok(w.buf)
    }

    /// Sigillum's passkey ops (`sigillum_op`), supporting both software and TPM-resident device-bound P-256 keys.
    fn passkey_op(&mut self, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        if op == crate::proto::sigillum_op::P_CREATE {
            let mut r = Reader::new(body);
            if let Ok(user) = r.str(caps::USER) {
                if valid_user(user) && self.stores.contains_key(user) {
                    let user = user.to_string();
                    tri!(self.ensure_persona_secret(&user, PERSONA));
                }
            }
        }
        if matches!(
            op,
            crate::proto::sigillum_op::P_CREATE | crate::proto::sigillum_op::P_ASSERT
        ) && self.tpm.is_none()
            && self.tpm_config != crate::tpm::TpmConfig::Disabled
        {
            if let Err(e) = self.ensure_tpm() {
                if op == crate::proto::sigillum_op::P_ASSERT || self.tpm_failed {
                    return map_err(e);
                }
            }
        }
        match crate::passkey::handle_with_tpm(
            &mut self.stores,
            PERSONA,
            op,
            body,
            item,
            self.tpm.as_mut(),
        ) {
            Ok(b) => ok(b),
            Err(e) => map_err(e),
        }
    }

    /// Device-Bound Session Credentials (`broker_op::W_DBSC_*`, `tpm-boot.md` §4.5).
    fn broker_dbsc(&mut self, user: &str, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        use p256::ecdsa::signature::hazmat::PrehashSigner;
        use sha2::Digest;

        let mut r = Reader::new(body);
        let Ok(ep) = crate::proto::read_endpoint(&mut r) else {
            return malformed();
        };
        let Ok(partition) = r.str(caps::HOST) else {
            return malformed();
        };
        let partition = partition.to_string();
        let Recipient::Endpoint { host, port, .. } = ep else {
            return malformed();
        };
        let Ok(rec) = Recipient::endpoint(Scheme::Https, &host, port, Some(&partition)) else {
            return malformed();
        };
        let who = Access {
            persona: broker_op::WEB_PERSONA,
            recipient: &rec,
        };

        match op {
            broker_op::W_DBSC_CREATE => {
                let Ok(session_id) = r.str(caps::ACCOUNT) else {
                    return malformed();
                };
                if r.end().is_err() || session_id.is_empty() {
                    return malformed();
                }
                let session_id = session_id.to_string();
                if !self
                    .stores
                    .get(user)
                    .is_some_and(|s| s.state() == LockState::Unlocked)
                {
                    return reply(status::LOCKED);
                }
                tri!(self.ensure_persona_secret(user, broker_op::WEB_PERSONA));
                let has_tpm = tri!(self.ensure_tpm());
                let (value_bytes, sec1) = if has_tpm {
                    let rt = self.tpm.as_mut().unwrap();
                    let key = tri!(rt.create_p256_signing_key());
                    let sec1 = tri!(key.public_sec1()).to_vec();
                    let blob = tri!(key.encode());
                    (LockedBuf::from_slice(&blob).map_err(Error::Io), sec1)
                } else {
                    if self.is_user_tpm_enrolled(user) {
                        return reply(status::INTERNAL);
                    }
                    let (scalar, sk) = loop {
                        let s = tri!(LockedBuf::random(32).map_err(Error::Io));
                        if let Ok(k) = p256::ecdsa::SigningKey::from_slice(s.as_ref()) {
                            break (s, k);
                        }
                    };
                    let sec1 = sk
                        .verifying_key()
                        .to_encoded_point(false)
                        .as_bytes()
                        .to_vec();
                    (Ok(scalar), sec1)
                };
                let value = tri!(value_bytes);
                let store = self.stores.get_mut(user).unwrap();
                let m = tri!(store.add(NewItem {
                    persona: broker_op::WEB_PERSONA,
                    recipient: rec,
                    class: Class::AfterFirstUnlock,
                    kind: Kind::DbscKey,
                    provenance: Provenance::ArcaGenerated,
                    account: &session_id,
                    scope: b"",
                    value: value.as_ref(),
                }));
                drop(value);
                *item = Some(m.id);
                let mut w = Writer::new();
                w.raw(&m.id.0);
                w.raw(&sec1);
                ok(w.buf)
            }
            broker_op::W_DBSC_SIGN => {
                let Ok(id_raw) = r.array::<16>() else {
                    return malformed();
                };
                let Ok(challenge) = r.bytes(MAX_SIGN_MSG) else {
                    return malformed();
                };
                if r.end().is_err() {
                    return malformed();
                }
                let id = ItemId(id_raw);
                *item = Some(id);
                let Some(store) = self.stores.get(user) else {
                    return reply(status::LOCKED);
                };
                if store.state() == LockState::Sealed {
                    return reply(status::LOCKED);
                }
                let (m, val) = tri!(store.release(&id, &who, None));
                if m.kind != Kind::DbscKey {
                    return reply(status::DENIED);
                }
                let digest: [u8; 32] = sha2::Sha256::digest(challenge).into();
                if crate::tpm::SealedP256Key::is_tpm_blob(val.as_ref()) {
                    let key = tri!(crate::tpm::SealedP256Key::decode(val.as_ref()));
                    drop(val);
                    if !tri!(self.ensure_tpm()) {
                        return reply(status::INTERNAL);
                    }
                    let rt = self.tpm.as_mut().unwrap();
                    let sig_der = tri!(rt.sign_p256(&key, &digest));
                    ok(sig_der)
                } else {
                    if self.is_user_tpm_enrolled(user) {
                        return reply(status::INTERNAL);
                    }
                    let Ok(sk) = p256::ecdsa::SigningKey::from_slice(val.as_ref()) else {
                        return reply(status::INTERNAL);
                    };
                    drop(val);
                    let Ok(sig) = PrehashSigner::<p256::ecdsa::Signature>::sign_prehash(&sk, &digest)
                    else {
                        return reply(status::INTERNAL);
                    };
                    ok(sig.to_der().as_bytes().to_vec())
                }
            }
            broker_op::W_DBSC_PUBKEY => {
                let Ok(id_raw) = r.array::<16>() else {
                    return malformed();
                };
                if r.end().is_err() {
                    return malformed();
                }
                let id = ItemId(id_raw);
                *item = Some(id);
                let Some(store) = self.stores.get(user) else {
                    return reply(status::LOCKED);
                };
                if store.state() == LockState::Sealed {
                    return reply(status::LOCKED);
                }
                let (m, val) = tri!(store.release(&id, &who, None));
                if m.kind != Kind::DbscKey {
                    return reply(status::DENIED);
                }
                if crate::tpm::SealedP256Key::is_tpm_blob(val.as_ref()) {
                    let key = tri!(crate::tpm::SealedP256Key::decode(val.as_ref()));
                    let sec1 = tri!(key.public_sec1());
                    ok(sec1.to_vec())
                } else {
                    if self.is_user_tpm_enrolled(user) {
                        return reply(status::INTERNAL);
                    }
                    let Ok(sk) = p256::ecdsa::SigningKey::from_slice(val.as_ref()) else {
                        return reply(status::INTERNAL);
                    };
                    ok(sk
                        .verifying_key()
                        .to_encoded_point(false)
                        .as_bytes()
                        .to_vec())
                }
            }
            broker_op::W_DBSC_DELETE => {
                let Ok(id_raw) = r.array::<16>() else {
                    return malformed();
                };
                if r.end().is_err() {
                    return malformed();
                }
                let id = ItemId(id_raw);
                *item = Some(id);
                let Some(store) = self.stores.get_mut(user) else {
                    return reply(status::LOCKED);
                };
                if store.state() == LockState::Sealed {
                    return reply(status::LOCKED);
                }
                let m = tri!(store.meta(&id, &who));
                if m.kind != Kind::DbscKey {
                    return reply(status::DENIED);
                }
                tri!(store.delete(&id, &who));
                tri!(self.bump_rollback_counter());
                ok(Vec::new())
            }
            _ => reply(status::DENIED),
        }
    }

    /// The ticket a web courier names for this request, checked against
    /// its own label.
    /// Redeeming names the whole request (`exact`: method and query) — a
    /// ticket is for that one request; a response's Set-Cookies name only
    /// the path of the request whose ticket was redeemed.
    fn courier_ticket(&mut self, c: &CourierLabel, path: &str, exact: Option<(u8, &str)>, id: &[u8; 16], redeem: bool) -> Option<crate::tickets::Ticket> {
        self.courier_ticket_from(c, path, exact, None, id, redeem)
    }

    /// As [`Self::courier_ticket`], for a request that names `origin` (an
    /// `Origin` header, navigator-islands.md I6.5): only a ticket whose
    /// initiator is on that origin's site is one for it, so the header and
    /// the initiator Arca's same-site rule goes by are one claim.
    fn courier_ticket_from(&mut self, c: &CourierLabel, path: &str, exact: Option<(u8, &str)>, origin: Option<&str>, id: &[u8; 16], redeem: bool) -> Option<crate::tickets::Ticket> {
        let Recipient::Endpoint { host, port, partition: Some(partition), .. } = &c.endpoint else { return None };
        let from_site = |o: &str, initiator: &str| {
            let host = o.strip_prefix("https://").map(|h| h.split(':').next().unwrap_or(h));
            !initiator.is_empty() && host.is_some_and(|h| !h.is_empty() && crate::cookie::site(h) == crate::cookie::site(initiator))
        };
        let ok = |t: &crate::tickets::Ticket| {
            t.user == c.user && &t.partition == partition && &t.host == host && t.port == *port && t.path == path
                && exact.is_none_or(|(m, q)| t.method == m && t.query == q)
                && origin.is_none_or(|o| from_site(o, &t.initiator))
        };
        if redeem {
            self.tickets.redeem(id, ok)
        } else {
            self.tickets.response(id, ok)
        }
    }

    // ── couriers ─────────────────────────────────────────────────────────

    /// The stored items a `FILL` names, directly or through a handle
    /// (looked at, not redeemed). `None` if it isn't a well-formed `FILL`.
    fn fill_items(&self, c: &CourierLabel, op: u16, body: &[u8]) -> Option<Vec<ItemId>> {
        if op != courier_op::FILL {
            return None;
        }
        let mut r = Reader::new(body);
        let n = r.u8().ok()? as usize;
        if n == 0 || n > courier_op::MAX_SLOTS {
            return None;
        }
        let mut out = Vec::new();
        for _ in 0..n {
            let (src, x) = (r.u8().ok()?, r.array::<16>().ok()?);
            match src {
                courier_op::SOURCE_ITEM => out.push(ItemId(x)),
                courier_op::SOURCE_HANDLE => out.extend(self.handles.item_of(&x, &c.user, &c.persona, &c.endpoint)),
                _ => return None,
            }
        }
        r.end().ok()?;
        Some(out)
    }

    /// A courier asks only after its TLS handshake with its endpoint, and
    /// only for its own label's (persona, endpoint): the store's access
    /// check and the handle's binding both use the registry's label.
    fn mail_exchange(&mut self, c: &CourierLabel, op: u16, body: &[u8]) -> Reply {
        use crate::oauth::{mail_partition, MICROSOFT};
        let mut r = Reader::new(body);
        let Ok(ticket) = r.array::<16>() else { return malformed() };
        let expected = Recipient::endpoint(Scheme::Https, MICROSOFT.token_host, 443, Some(&mail_partition(&ticket)));
        if c.persona != "web" || expected.ok().as_ref() != Some(&c.endpoint) { return reply(status::DENIED); }
        if !self.stores.get(&c.user).is_some_and(|s| s.state() == LockState::Unlocked) { return reply(status::LOCKED); }
        if op == courier_op::MAIL_CODE {
            let Ok(url) = r.str(8192) else { return malformed() };
            if r.end().is_err() { return malformed(); }
            let Some(form) = self.mail_sign_ins.exchange(&c.user, &ticket, url) else { return reply(status::DENIED) };
            return match LockedBuf::from_slice(&form) {
                Ok(buf) => Reply { status: status::OK, body: Body::Secret(buf) },
                Err(_) => reply(status::INTERNAL),
            };
        }
        let Ok(token) = r.bytes(crate::oauth::MAX_TOKEN) else { return malformed() };
        if r.end().is_err() || token.is_empty() || !token.iter().all(u8::is_ascii_graphic) { return malformed(); }
        let Some(client) = self.mail_sign_ins.registration.clone() else { return reply(status::DENIED) };
        let Some(publisher) = self.mail_sign_ins.mail_publisher else { return reply(status::DENIED) };
        let Some((account, renewal)) = self.mail_sign_ins.exchanging_account(&c.user, &ticket) else { return reply(status::DENIED) };
        let account = account.to_string();
        let persona = app_persona(&publisher, "org.atrium.mail");
        let head = format!("oauth1 microsoft {client} ");
        let mut grant = tri!(LockedBuf::zeroed(head.len() + token.len()).map_err(Error::Io));
        grant.as_mut()[..head.len()].copy_from_slice(head.as_bytes());
        grant.as_mut()[head.len()..].copy_from_slice(token);
        let imap = tri!(Recipient::endpoint(Scheme::Imaps, MICROSOFT.imap.0, MICROSOFT.imap.1, None));
        let smtp = tri!(Recipient::endpoint(Scheme::Submission, MICROSOFT.smtp.0, MICROSOFT.smtp.1, None));
        if renewal.is_none() {
            tri!(self.ensure_persona_secret(&c.user, &persona));
        }
        let Some(store) = self.stores.get_mut(&c.user).filter(|s| s.state() == LockState::Unlocked) else { return reply(status::LOCKED) };
        if let Some((ids, expected_version)) = renewal {
            let (owner, version) = tri!(mail_refresh::renewal_owner(store, &persona, &account, &ids));
            if version != expected_version { return reply(status::DENIED); }
            tri!(store.update(&owner, &Access { persona: &persona, recipient: &imap }, grant.as_ref(), None));
            self.mail_leases.retain(|_, lease| !lease.uses(&c.user, owner));
            self.mail_sign_ins.complete(&ticket, ids);
            return ok(vec![]);
        }
        let mut add = |recipient, value: &[u8], scope: &[u8]| store.add(NewItem { persona: &persona, recipient, class: Class::AfterFirstUnlock,
            kind: Kind::OAuthToken, provenance: Provenance::AppMinted, account: &account, scope, value });
        let incoming = tri!(add(imap.clone(), grant.as_ref(), mail_refresh::OWNER)).id;
        let outgoing = match add(smtp, &mail_refresh::link(incoming), b"") {
            Ok(meta) => meta.id,
            Err(err) => {
                tri!(store.delete(&incoming, &Access { persona: &persona, recipient: &imap }));
                return map_err(err);
            }
        };
        let mut ids = [0; 32];
        ids[..16].copy_from_slice(&incoming.0);
        ids[16..].copy_from_slice(&outgoing.0);
        self.mail_sign_ins.complete(&ticket, ids);
        ok(vec![])
    }

    fn courier_op(&mut self, c: &CourierLabel, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        if matches!(op, courier_op::MAIL_REFRESH_BEGIN | courier_op::MAIL_REFRESH_FINISH | courier_op::MAIL_REFRESH_CANCEL) { return self.refresh_mail(c, op, body); }
        if matches!(op, courier_op::MAIL_CODE | courier_op::MAIL_GRANT) { return self.mail_exchange(c, op, body); }
        let verified = std::mem::take(&mut self.verified);
        let mut r = Reader::new(body);
        let who = Access { persona: &c.persona, recipient: &c.endpoint };
        match op {
            courier_op::FILL => {
                if matches!(&c.endpoint, Recipient::Endpoint { scheme, .. } if scheme.is_mail()) {
                    return reply(status::DENIED);
                }
                let Ok(n) = r.u8() else { return malformed() };
                let n = n as usize;
                if n == 0 || n > courier_op::MAX_SLOTS {
                    return malformed();
                }
                let mut refs = Vec::with_capacity(n);
                for _ in 0..n {
                    match (r.u8(), r.array::<16>()) {
                        (Ok(s), Ok(x)) => refs.push((s, x)),
                        _ => return malformed(),
                    }
                }
                if r.end().is_err() {
                    return malformed();
                }
                let Some(store) = self.stores.get(&c.user) else { return reply(status::LOCKED) };
                // Verify-each-use (arca.md §6.2): one check covers the whole
                // fill. Looked at before any handle is redeemed, so a fill
                // that waits for the sheet keeps its handles.
                if !verified {
                    for id in self.fill_items(c, op, body).unwrap_or_default() {
                        if store.meta(&id, &who).is_ok_and(|m| m.class == Class::VerifyEachUse) {
                            *item = Some(id);
                            return reply(status::NEEDS_VERIFICATION);
                        }
                    }
                }
                let uv = || verified.then(arca_store::UserVerified::vouched_by_vestibulum);
                let mut vals = Vec::with_capacity(n);
                for (src, x) in refs {
                    let v = match src {
                        courier_op::SOURCE_ITEM => {
                            let id = ItemId(x);
                            *item = Some(id);
                            let m = tri!(store.meta(&id, &who));
                            // Cookies go by Arca's own matching (A2), never by id.
                            if m.kind.shape() != Shape::Bearer || m.kind == Kind::Cookie {
                                return reply(status::DENIED);
                            }
                            tri!(store.release(&id, &who, uv())).1
                        }
                        courier_op::SOURCE_HANDLE => {
                            let Some(e) = self.handles.take(&x, &c.user, &c.persona, &c.endpoint) else {
                                return reply(status::DENIED);
                            };
                            match e.source {
                                crate::handles::Source::Pending(v) => v,
                                crate::handles::Source::Item(id) => {
                                    *item = Some(id);
                                    tri!(store.release(&id, &who, uv())).1
                                }
                            }
                        }
                        _ => return malformed(),
                    };
                    vals.push(v);
                }
                let total: usize = vals.iter().map(|v| 4 + v.len()).sum();
                let mut out = tri!(LockedBuf::zeroed(total).map_err(Error::Io));
                let mut at = 0;
                for v in &vals {
                    out.as_mut()[at..at + 4].copy_from_slice(&(v.len() as u32).to_le_bytes());
                    out.as_mut()[at + 4..at + 4 + v.len()].copy_from_slice(v.as_ref());
                    at += 4 + v.len();
                }
                Reply { status: status::OK, body: Body::Secret(out) }
            }
            courier_op::LOGIN => {
                let parsed = (|| {
                    let src = r.u8()?;
                    let x = r.array::<16>()?;
                    r.end()?;
                    Ok::<_, Error>((src, x))
                })();
                let Ok((src, x)) = parsed else { return malformed() };
                if src != courier_op::SOURCE_ITEM {
                    return malformed();
                }
                if let Some(login) = self.handles.take_mail_login(&x, &c.user, &c.persona, &c.endpoint) {
                    return Reply { status: status::OK, body: Body::Secret(login) };
                }
                // Only a mail courier logs in; an https courier fills slots.
                let Recipient::Endpoint { scheme, .. } = &c.endpoint else { return reply(status::DENIED) };
                if !scheme.is_mail() {
                    return reply(status::DENIED);
                }
                let Some(store) = self.stores.get(&c.user) else { return reply(status::LOCKED) };
                let id = ItemId(x);
                *item = Some(id);
                let m = tri!(store.meta(&id, &who));
                if !matches!(m.kind, Kind::Password | Kind::OAuthToken) {
                    return reply(status::DENIED);
                }
                if m.class == Class::VerifyEachUse && !verified {
                    return reply(status::NEEDS_VERIFICATION);
                }
                let uv = verified.then(arca_store::UserVerified::vouched_by_vestibulum);
                let (_, v) = tri!(store.release(&id, &who, uv));
                if m.kind == Kind::OAuthToken && (m.scope == mail_refresh::OWNER || v.as_ref().starts_with(mail_refresh::LINK)) { return reply(status::DENIED); }
                let acct = m.account.as_bytes();
                let total = 4 + acct.len() + 4 + v.len() + 1;
                let mut out = tri!(LockedBuf::zeroed(total).map_err(Error::Io));
                let b = out.as_mut();
                b[..4].copy_from_slice(&(acct.len() as u32).to_le_bytes());
                b[4..4 + acct.len()].copy_from_slice(acct);
                let at = 4 + acct.len();
                b[at..at + 4].copy_from_slice(&(v.len() as u32).to_le_bytes());
                b[at + 4..total - 1].copy_from_slice(v.as_ref());
                b[total - 1] = if m.kind == Kind::OAuthToken { courier_op::LOGIN_OAUTH } else { courier_op::LOGIN_PASSWORD };
                Reply { status: status::OK, body: Body::Secret(out) }
            }
            courier_op::REFRESHED => {
                let parsed = (|| {
                    let src = r.u8()?;
                    let x = r.array::<16>()?;
                    let v = r.bytes(arca_store::model::caps::VALUE)?;
                    r.end()?;
                    Ok::<_, Error>((src, x, v))
                })();
                let Ok((src, x, v)) = parsed else { return malformed() };
                if src != courier_op::SOURCE_ITEM {
                    return malformed();
                }
                let Recipient::Endpoint { scheme, .. } = &c.endpoint else { return reply(status::DENIED) };
                if !scheme.is_mail() {
                    return reply(status::DENIED);
                }
                // Only an OAuth item of this courier's endpoint (as LOGIN),
                // and only its refresh token changes: the same provider and
                // client id, so a courier can't point the item elsewhere.
                let id = ItemId(x);
                *item = Some(id);
                let Some(store) = self.stores.get_mut(&c.user) else { return reply(status::LOCKED) };
                let m = tri!(store.meta(&id, &who));
                if m.kind != Kind::OAuthToken {
                    return reply(status::DENIED);
                }
                let (_, old) = tri!(store.release(&id, &who, None));
                if m.scope == mail_refresh::OWNER || old.as_ref().starts_with(mail_refresh::LINK) { return reply(status::DENIED); }
                let head = |g: &[u8]| -> Option<usize> {
                    let g = g.strip_prefix(b"oauth1 ")?;
                    let last = g.iter().rposition(|&b| b == b' ')?;
                    let tok = &g[last + 1..];
                    (!tok.is_empty() && tok.iter().all(|b| b.is_ascii_graphic())).then_some(7 + last)
                };
                let same = match (head(old.as_ref()), head(v)) {
                    (Some(a), Some(b)) => a == b && old.as_ref()[..a] == v[..b],
                    _ => false,
                };
                drop(old);
                if !same {
                    return reply(status::DENIED);
                }
                tri!(store.update(&id, &who, v, None));
                reply(status::OK)
            }
            courier_op::ANOMALY => {
                let parsed = (|| {
                    let code = r.u8()?;
                    let detail = r.str(courier_op::ANOMALY_DETAIL_MAX)?;
                    r.end()?;
                    Ok::<_, Error>((code, detail.to_string()))
                })();
                let Ok((code, detail)) = parsed else { return malformed() };
                // A name, never a value: only a command-shaped token is kept.
                let detail: String = detail.split_ascii_whitespace().next().unwrap_or("")
                    .chars().filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-').collect();
                let what = match code {
                    courier_op::anomaly::REFUSED_COMMAND => "refused-command",
                    courier_op::anomaly::MALFORMED => "malformed",
                    _ => return malformed(),
                };
                if let (Some(f), Recipient::Endpoint { scheme, host, port, .. }) = (self.audit.as_mut(), &c.endpoint) {
                    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    let _ = writeln!(f, "{t} ANOMALY courier:{}://{host}:{port}/{}@{} {what} {detail}", scheme.name(), c.persona, c.user);
                }
                ok(Vec::new())
            }
            courier_op::SET_COOKIE => {
                let parsed = (|| {
                    let name = r.str(COOKIE_NAME_MAX)?;
                    let value = r.bytes(COOKIE_VALUE_MAX)?;
                    let attrs = r.bytes(COOKIE_ATTRS_MAX)?;
                    let path = r.str(PATH_MAX)?;
                    let ticket = if r.remaining() == 16 { Some(r.array::<16>()?) } else { None };
                    r.end()?;
                    Ok::<_, Error>((name, value, attrs, path, ticket))
                })();
                let Ok((name, value, attrs, path, ticket)) = parsed else { return malformed() };
                let Recipient::Endpoint { host, port, partition, .. } = &c.endpoint else { return reply(status::DENIED) };
                // A web courier's cookies come only from a response to a
                // request the broker ticketed; an app's courier has none.
                match (partition, ticket) {
                    (None, None) => {}
                    (Some(_), Some(t)) if self.courier_ticket(c, path, None, &t, false).is_some() => {}
                    _ => return reply(status::DENIED),
                }
                // A VPN sign-in window's jar (vpn.md §9.3, SAML): the
                // gateway's sign-on token is Crypta's, never the page's.
                let vpn = partition.as_deref().and_then(crate::jar::vpn_profile);
                if let Some(profile) = vpn.as_ref() {
                    if name == crate::jar::VPN_SSO_COOKIE || name == crate::jar::VPN_GP_TOKEN {
                        let (host, value) = (host.clone(), value.to_vec());
                        return self.vpn_token(profile, &host, &value, item);
                    }
                }
                if name == crate::jar::VPN_GP_TOKEN {
                    return reply(status::DENIED);
                }
                let now = (self.clock)();
                let sc = match crate::cookie::parse(name, value, attrs, host, path, now) {
                    Ok(sc) => sc,
                    // Ignored, as a browser ignores it; the courier drops the header either way.
                    Err(_) => return reply(status::DENIED),
                };
                let (user, persona, port, partition) = (c.user.clone(), c.persona.clone(), *port, partition.clone());
                match self.put_cookie(&user, &persona, port, partition.as_deref(), sc, now, false) {
                    Ok(id) => {
                        *item = id;
                        ok(Vec::new())
                    }
                    Err(r) => r,
                }
            }
            courier_op::COOKIES => {
                let Ok(path) = r.str(PATH_MAX) else { return malformed() };
                // A web courier's ticket comes with the request's method and
                // query: it is redeemed only for exactly that request.
                let ticket = if r.remaining() > 0 {
                    match (r.array::<16>(), r.u8(), r.str(QUERY_MAX)) {
                        (Ok(t), Ok(m), Ok(q)) => Some((t, m, q)),
                        _ => return malformed(),
                    }
                } else { None };
                // The request's `Origin`, if it sends one (I6.5).
                let origin = if r.remaining() > 0 {
                    match r.str(courier_op::ORIGIN_MAX) { Ok(o) => Some(o), Err(_) => return malformed() }
                } else { None };
                if r.end().is_err() || !path.starts_with('/') {
                    return malformed();
                }
                let Recipient::Endpoint { host, port, partition, .. } = &c.endpoint else { return reply(status::DENIED) };
                // A web courier redeems the broker's ticket for exactly this
                // request, and SameSite goes by it. An app's courier has none.
                let ctx = match (partition, ticket) {
                    (None, None) => None,
                    (Some(_), Some((t, m, q))) => match self.courier_ticket_from(c, path, Some((m, q)), origin, &t, true) {
                        Some(t) => Some(t),
                        None => return reply(status::DENIED),
                    },
                    _ => return reply(status::DENIED),
                };
                // An Origin only with a web courier's ticket.
                if origin.is_some() && ctx.is_none() { return reply(status::DENIED); }
                let now = (self.clock)();
                if let Some(p) = partition.as_deref().filter(|p| crate::jar::in_memory(p)) {
                    if !self.stores.get(&c.user).is_some_and(|s| s.state() == arca_store::LockState::Unlocked) {
                        return reply(status::LOCKED);
                    }
                    let found = tri!(self.jars.matching(&c.user, p, host, path, now, ctx.as_ref()).map_err(Error::Io));
                    if found.is_empty() {
                        return ok(Vec::new());
                    }
                    return Reply { status: status::OK, body: Body::Secret(tri!(crate::cookie::header(found).map_err(Error::Io))) };
                }
                let Some(store) = self.stores.get_mut(&c.user) else { return reply(status::LOCKED) };
                let mut found = Vec::new();
                for d in crate::cookie::candidate_domains(host) {
                    let Ok(rec) = Recipient::endpoint(Scheme::Https, &d, *port, partition.as_deref()) else { continue };
                    let who = Access { persona: &c.persona, recipient: &rec };
                    for m in tri!(store.list(&who)).into_iter().filter(|m| m.kind == Kind::Cookie) {
                        let Some(a) = crate::cookie::Attrs::decode(&m.scope) else { continue };
                        if a.expires.is_some_and(|e| e <= now) {
                            tri!(store.delete(&m.id, &who));
                            continue;
                        }
                        if crate::cookie::applies(&d, &a, host, path, now)
                            && ctx.as_ref().is_none_or(|t| crate::cookie::same_site_allows(&a, t))
                        {
                            let (_, v) = tri!(store.release(&m.id, &who, None));
                            found.push((m.account, v, a.path.len(), a.created));
                        }
                    }
                }
                if found.is_empty() {
                    return ok(Vec::new());
                }
                Reply { status: status::OK, body: Body::Secret(tri!(crate::cookie::header(found).map_err(Error::Io))) }
            }
            _ => reply(status::DENIED),
        }
    }

    // ── network shares ───────────────────────────────────────────────────

    /// The file manager's share ops (network-shares.md §5.2). The value it
    /// saves comes from its own credential field, by handle: the file
    /// manager never sees it, and only it may bind a typed password to a
    /// server, so another app can't have the user type a password and then
    /// send it to a server of its choosing.
    fn file_manager_op(&mut self, user: &str, me: &Recipient, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        use crate::handles::Source;
        use crate::share::{read_share, write_share};
        let mut r = Reader::new(body);
        macro_rules! field {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => return malformed(),
                }
            };
        }
        // Shares' items are while-unlocked (a lock unmounts shares, §7).
        if self.stores.get(user).is_none_or(|s| s.state() != LockState::Unlocked) {
            return reply(status::LOCKED);
        }
        match op {
            share_op::SH_SAVE => {
                let h = field!(r.array::<16>());
                let share = field!(read_share(&mut r));
                let account = field!(r.str(caps::ACCOUNT));
                field!(r.end());
                if account.is_empty() {
                    return malformed();
                }
                let Some(e) = self.handles.take(&h, user, PERSONA, me) else { return reply(status::DENIED) };
                tri!(self.ensure_persona_secret(user, PERSONA));
                let store = self.stores.get_mut(user).expect("checked above");
                if store.state() != LockState::Unlocked {
                    return reply(status::LOCKED);
                }
                let (value, provenance) = match e.source {
                    Source::Pending(v) => (v, if e.generated { Provenance::ArcaGenerated } else { Provenance::UserTyped }),
                    Source::Item(id) => {
                        // A password the user had saved for the file manager itself.
                        let mine = Access { persona: PERSONA, recipient: me };
                        let m = tri!(store.meta(&id, &mine));
                        if m.kind != Kind::Password {
                            return reply(status::DENIED);
                        }
                        (tri!(store.release(&id, &mine, None)).1, Provenance::UserTyped)
                    }
                };
                let who = Access { persona: PERSONA, recipient: &share };
                for m in tri!(store.list(&who)) {
                    if m.kind == Kind::Password && m.account == account {
                        tri!(store.delete(&m.id, &who));
                    }
                }
                let m = tri!(store.add(NewItem {
                    persona: PERSONA,
                    recipient: share.clone(),
                    class: Class::WhileUnlocked,
                    kind: Kind::Password,
                    provenance,
                    account,
                    scope: b"",
                    value: value.as_ref(),
                }));
                *item = Some(m.id);
                ok(m.id.0.to_vec())
            }
            share_op::SH_MINT => {
                let share = field!(read_share(&mut r));
                let account = field!(r.str(caps::ACCOUNT));
                field!(r.end());
                if account.is_empty() {
                    return malformed();
                }
                tri!(self.ensure_persona_secret(user, PERSONA));
                let store = self.stores.get_mut(user).expect("checked above");
                let seed = tri!(LockedBuf::random(32).map_err(Error::Io));
                let pk = signing_key(&seed).verifying_key().to_bytes();
                let m = tri!(store.add(NewItem {
                    persona: PERSONA,
                    recipient: share,
                    class: Class::WhileUnlocked,
                    kind: Kind::Ed25519,
                    provenance: Provenance::ArcaGenerated,
                    account,
                    scope: b"",
                    value: seed.as_ref(),
                }));
                *item = Some(m.id);
                let mut w = Writer::new();
                w.raw(&m.id.0);
                w.raw(&pk);
                ok(w.buf)
            }
            share_op::SH_LIST => {
                field!(r.end());
                let store = &self.stores[user];
                let mut n = 0u32;
                let mut w = Writer::new();
                for (persona, rec) in tri!(store.recipients()) {
                    if persona != PERSONA || !matches!(rec, Recipient::Share { .. }) {
                        continue;
                    }
                    for m in tri!(store.list(&Access { persona: PERSONA, recipient: &rec })) {
                        write_share(&mut w, &rec);
                        w.raw(&m.id.0);
                        w.u16(m.kind as u16);
                        w.str(&m.account);
                        n += 1;
                    }
                }
                let mut out = Writer::new();
                out.u32(n);
                out.raw(&w.buf);
                ok(out.buf)
            }
            share_op::SH_DELETE => {
                let share = field!(read_share(&mut r));
                let id = ItemId(field!(r.array::<16>()));
                field!(r.end());
                *item = Some(id);
                let store = self.stores.get_mut(user).expect("checked above");
                tri!(store.delete(&id, &Access { persona: PERSONA, recipient: &share }));
                ok(Vec::new())
            }
            _ => reply(status::DENIED),
        }
    }

    /// The SSH agent (arca.md §9.1): keys in the owner's persona for the
    /// agent's recipient; a workspace sees and signs with only those
    /// granted to it by name.
    fn ssh_op(&mut self, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        use crate::ssh::{granted, token_account, valid_host, valid_workspace, with_grant, SERVICE};
        let verified = std::mem::take(&mut self.verified);
        let mut r = Reader::new(body);
        macro_rules! field {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => return malformed(),
                }
            };
        }
        let user = field!(r.str(caps::USER)).to_string();
        let persona = field!(r.str(caps::PERSONA)).to_string();
        if !valid_user(&user) || !arca_store::model::valid_persona(&persona) {
            return malformed();
        }
        let me = Recipient::Service(SERVICE.into());
        let who = Access { persona: &persona, recipient: &me };
        if !self.stores.get(&user).is_some_and(|s| s.state() == LockState::Unlocked) {
            return reply(status::LOCKED);
        }
        if matches!(op, ssh_op::SA_MINT | ssh_op::SA_TOKEN_ADD) {
            tri!(self.ensure_persona_secret(&user, &persona));
        }
        let Some(store) = self.stores.get_mut(&user).filter(|s| s.state() == LockState::Unlocked) else {
            return reply(status::LOCKED);
        };
        let pubkey = |store: &Store, m: &arca_store::model::ItemMeta| -> Result<Vec<u8>, Error> {
            if m.class == Class::VerifyEachUse {
                return crate::ssh::scope_public_key(m.kind, &m.scope).ok_or(Error::BadInput("SSH public key metadata"));
            }
            let (_, seed) = store.release(&m.id, &who, None)?;
            agent_public(m.kind, &seed)
        };
        match op {
            ssh_op::SA_MINT => {
                let comment = field!(r.str(ssh_op::COMMENT_MAX));
                let class = if r.remaining() == 0 {
                    Class::WhileUnlocked
                } else {
                    match field!(r.u8()) {
                        c if c == Class::VerifyEachUse as u8 => Class::VerifyEachUse,
                        c if c == Class::WhileUnlocked as u8 => Class::WhileUnlocked,
                        _ => return malformed(),
                    }
                };
                let kind = if r.remaining() == 0 {
                    Kind::Ed25519
                } else {
                    match field!(r.u16()) {
                        k if k == Kind::Ed25519 as u16 => Kind::Ed25519,
                        k if k == Kind::P256 as u16 => Kind::P256,
                        _ => return malformed(),
                    }
                };
                field!(r.end());
                if comment.chars().any(|c| c.is_control()) {
                    return malformed();
                }
                // A P-256 scalar must be below the order: a draw that isn't
                // (about 2^-32) is drawn again.
                let mut seed = tri!(LockedBuf::random(32).map_err(Error::Io));
                for _ in 0..8 {
                    if agent_public(kind, &seed).is_ok() {
                        break;
                    }
                    seed = tri!(LockedBuf::random(32).map_err(Error::Io));
                }
                let pk = tri!(agent_public(kind, &seed));
                let scope = if class == Class::VerifyEachUse { crate::ssh::public_scope(kind, &pk) } else { Vec::new() };
                let m = tri!(store.add(NewItem {
                    persona: &persona,
                    recipient: me.clone(),
                    class,
                    kind,
                    provenance: Provenance::ArcaGenerated,
                    account: comment,
                    scope: &scope,
                    value: seed.as_ref(),
                }));
                *item = Some(m.id);
                let mut w = Writer::new();
                w.raw(&m.id.0);
                w.raw(&pk);
                ok(w.buf)
            }
            ssh_op::SA_LIST | ssh_op::SA_KEYS => {
                let ws = if op == ssh_op::SA_KEYS {
                    let ws = field!(r.str(64));
                    if !valid_workspace(ws) {
                        return malformed();
                    }
                    Some(ws)
                } else {
                    None
                };
                field!(r.end());
                let mut n = 0u32;
                let mut w = Writer::new();
                for m in tri!(store.list(&who)) {
                    let listed = match ws {
                        Some(ws) => crate::ssh::is_key(m.kind) && granted(&m.scope, ws),
                        None => crate::ssh::is_key(m.kind) || m.kind == Kind::ApiKey,
                    };
                    if !listed {
                        continue;
                    }
                    w.raw(&m.id.0);
                    w.u16(m.kind as u16);
                    if crate::ssh::is_key(m.kind) {
                        w.bytes(&tri!(pubkey(store, &m)));
                    } else {
                        w.bytes(&[]);
                    }
                    w.str(&m.account);
                    if ws.is_none() {
                        w.str(&crate::ssh::grants(&m.scope).join("\n"));
                    }
                    n += 1;
                }
                let mut out = Writer::new();
                out.u32(n);
                out.raw(&w.buf);
                ok(out.buf)
            }
            ssh_op::SA_GRANT | ssh_op::SA_REVOKE => {
                let id = ItemId(field!(r.array::<16>()));
                let ws = field!(r.str(64));
                field!(r.end());
                if !valid_workspace(ws) {
                    return malformed();
                }
                *item = Some(id);
                let m = tri!(store.meta(&id, &who));
                tri!(store.set_scope(&id, &who, &with_grant(&m.scope, ws, op == ssh_op::SA_GRANT)));
                ok(Vec::new())
            }
            ssh_op::SA_TOKEN_ADD => {
                let host = field!(r.str(253));
                let username = field!(r.str(128));
                let token = field!(r.bytes(ssh_op::TOKEN_MAX));
                field!(r.end());
                if !valid_host(host) || username.is_empty() || username.chars().any(|c| c.is_control() || c == ' ') || token.is_empty() {
                    return malformed();
                }
                let account = token_account(host, username);
                // Replaced, grants kept.
                let mut scope = Vec::new();
                for m in tri!(store.list(&who)) {
                    if m.kind == Kind::ApiKey && m.account == account {
                        scope = m.scope.clone();
                        tri!(store.delete(&m.id, &who));
                    }
                }
                let m = tri!(store.add(NewItem {
                    persona: &persona,
                    recipient: me.clone(),
                    class: Class::WhileUnlocked,
                    kind: Kind::ApiKey,
                    provenance: Provenance::UserTyped,
                    account: &account,
                    scope: &scope,
                    value: token,
                }));
                *item = Some(m.id);
                ok(m.id.0.to_vec())
            }
            ssh_op::SA_TOKEN_GET => {
                let ws = field!(r.str(64));
                let host = field!(r.str(253));
                field!(r.end());
                if !valid_workspace(ws) || !valid_host(host) {
                    return malformed();
                }
                let prefix = format!("{host} ");
                let Some(m) = tri!(store.list(&who)).into_iter()
                    .find(|m| m.kind == Kind::ApiKey && m.account.starts_with(&prefix) && granted(&m.scope, ws)) else {
                    return reply(status::DENIED);
                };
                *item = Some(m.id);
                let (_, v) = tri!(store.release(&m.id, &who, None));
                let user = &m.account[prefix.len()..];
                let mut out = tri!(LockedBuf::zeroed(4 + user.len() + 4 + v.len()).map_err(Error::Io));
                let b = out.as_mut();
                b[..4].copy_from_slice(&(user.len() as u32).to_le_bytes());
                b[4..4 + user.len()].copy_from_slice(user.as_bytes());
                let o = 4 + user.len();
                b[o..o + 4].copy_from_slice(&(v.len() as u32).to_le_bytes());
                b[o + 4..].copy_from_slice(v.as_ref());
                Reply { status: status::OK, body: Body::Secret(out) }
            }
            ssh_op::SA_FORGET => {
                let ws = field!(r.str(64));
                field!(r.end());
                if !valid_workspace(ws) {
                    return malformed();
                }
                let mut n = 0u32;
                for m in tri!(store.list(&who)) {
                    if granted(&m.scope, ws) {
                        tri!(store.set_scope(&m.id, &who, &with_grant(&m.scope, ws, false)));
                        n += 1;
                    }
                }
                ok(n.to_le_bytes().to_vec())
            }
            ssh_op::SA_DELETE => {
                let id = ItemId(field!(r.array::<16>()));
                field!(r.end());
                *item = Some(id);
                tri!(store.delete(&id, &who));
                ok(Vec::new())
            }
            ssh_op::SA_SIGN => {
                let ws = field!(r.str(64));
                let id = ItemId(field!(r.array::<16>()));
                let msg = field!(r.bytes(MAX_SIGN_MSG));
                field!(r.end());
                *item = Some(id);
                let m = tri!(store.meta(&id, &who));
                // Not granted reads as not there: DENIED either way.
                if !crate::ssh::is_key(m.kind) || !granted(&m.scope, ws) {
                    return reply(status::DENIED);
                }
                let verified = verified.then(arca_store::UserVerified::vouched_by_vestibulum);
                let (_, seed) = tri!(store.release(&id, &who, verified));
                if m.kind == Kind::P256 {
                    // ECDSA with the SHA-256 prehash: what ecdsa-sha2-nistp256
                    // and a bundle's atrium.toml.sig both are.
                    use p256::ecdsa::signature::Signer as _;
                    let Ok(sk) = p256::ecdsa::SigningKey::from_slice(seed.as_ref()) else { return reply(status::INTERNAL) };
                    drop(seed);
                    let sig: p256::ecdsa::Signature = sk.sign(msg);
                    return ok(sig.to_bytes().to_vec());
                }
                let sk = signing_key(&seed);
                drop(seed);
                ok(sk.sign(msg).to_bytes().to_vec())
            }
            _ => reply(status::DENIED),
        }
    }

    /// A share server asks after its handshake, naming the identity the
    /// server proved; Arca answers only if that is the identity pinned in
    /// the share server's own label, and only with that share's items.
    fn share_op(&mut self, sl: &ShareLabel, op: u16, body: &[u8], item: &mut Option<ItemId>) -> Reply {
        let mut r = Reader::new(body);
        let Ok(key) = r.array::<32>() else { return malformed() };
        if !matches!(op, share_op::SH_ITEMS | share_op::SH_FILL | share_op::SH_PUBKEY | share_op::SH_SIGN) {
            return reply(status::DENIED);
        }
        if &key != sl.key() {
            return reply(status::DENIED);
        }
        let Some(store) = self.stores.get(&sl.user).filter(|s| s.state() == LockState::Unlocked) else {
            return reply(status::LOCKED);
        };
        let who = Access { persona: PERSONA, recipient: &sl.share };
        if op == share_op::SH_ITEMS {
            if r.end().is_err() {
                return malformed();
            }
            let items = tri!(store.list(&who));
            let mut w = Writer::new();
            w.u32(items.len() as u32);
            for m in items {
                w.raw(&m.id.0);
                w.u16(m.kind as u16);
                w.str(&m.account);
            }
            return ok(w.buf);
        }
        let Ok(id) = r.array::<16>() else { return malformed() };
        let id = ItemId(id);
        *item = Some(id);
        let msg = if op == share_op::SH_SIGN {
            match r.bytes(MAX_SIGN_MSG) {
                Ok(m) => m,
                Err(_) => return malformed(),
            }
        } else {
            &[][..]
        };
        if r.end().is_err() {
            return malformed();
        }
        let m = tri!(store.meta(&id, &who));
        match (op, m.kind) {
            (share_op::SH_FILL, Kind::Password) => {
                let (_, v) = tri!(store.release(&id, &who, None));
                let mut out = tri!(LockedBuf::zeroed(4 + v.len()).map_err(Error::Io));
                out.as_mut()[..4].copy_from_slice(&(v.len() as u32).to_le_bytes());
                out.as_mut()[4..].copy_from_slice(v.as_ref());
                Reply { status: status::OK, body: Body::Secret(out) }
            }
            (share_op::SH_PUBKEY | share_op::SH_SIGN, Kind::Ed25519) => {
                let (_, seed) = tri!(store.release(&id, &who, None));
                let sk = signing_key(&seed);
                drop(seed);
                if op == share_op::SH_PUBKEY {
                    ok(sk.verifying_key().to_bytes().to_vec())
                } else {
                    ok(sk.sign(msg).to_bytes().to_vec())
                }
            }
            // A key's seed is never filled; a password signs nothing.
            _ => reply(status::DENIED),
        }
    }

    /// For the courier (A1) and tests: redeem a handle for the verified
    /// recipient, once. The value is in locked memory.
    pub fn redeem(&mut self, handle: &[u8; 16], user: &str, recipient: &Recipient) -> Option<LockedBuf> {
        use crate::handles::Source;
        let e = self.handles.take(handle, user, PERSONA, recipient)?;
        match e.source {
            Source::Pending(v) => Some(v),
            Source::Item(id) => {
                let store = self.stores.get(user)?;
                let who = Access { persona: PERSONA, recipient };
                store.release(&id, &who, None).ok().map(|(_, v)| v)
            }
        }
    }
}

const COOKIE_NAME_MAX: usize = 256;
const COOKIE_VALUE_MAX: usize = 4096;
const COOKIE_ATTRS_MAX: usize = 4096;
/// A request path as the courier sent it.
const PATH_MAX: usize = 8192;
const QUERY_MAX: usize = 8192;

/// A request target's text as the courier's schema admits it: visible
/// ASCII, no `#`, and in a path no `?`.
fn uri_text(s: &str, path: bool) -> bool {
    s.bytes().all(|c| (0x21..=0x7e).contains(&c) && c != b'#' && !(path && c == b'?'))
}

/// A strong password: four groups of five from [a-zA-Z0-9] joined by '-'
/// (about 119 bits), typeable on any keyboard and accepted by nearly every
/// site's rules. Made in locked memory; never logged or shown.
fn generate_password() -> Result<LockedBuf, Error> {
    const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut out = LockedBuf::zeroed(23)?;
    let mut rnd = LockedBuf::zeroed(64)?;
    let mut i = 0;
    let mut pos = 0;
    while pos < 23 {
        if pos == 5 || pos == 11 || pos == 17 {
            out.as_mut()[pos] = b'-';
            pos += 1;
            continue;
        }
        if i == rnd.len() {
            i = 0;
        }
        if i == 0 {
            getrandom::getrandom(rnd.as_mut()).map_err(std::io::Error::other)?;
        }
        let b = rnd.as_ref()[i];
        i += 1;
        // Rejection sampling: 248 = 4 × 62, so no bias.
        if b < 248 {
            out.as_mut()[pos] = ALPHA[(b % 62) as usize];
            pos += 1;
        }
    }
    Ok(out)
}

/// The public half of a minted key item.
fn public_of(kind: Kind, seed: &LockedBuf) -> [u8; 32] {
    match kind {
        Kind::WireGuardKey => {
            let mut b = [0u8; 32];
            b.copy_from_slice(seed.as_ref());
            let s = x25519_dalek::StaticSecret::from(b);
            zeroize_array(&mut b);
            x25519_dalek::PublicKey::from(&s).to_bytes()
        }
        _ => signing_key(seed).verifying_key().to_bytes(),
    }
}

/// X25519 with a stored private key; `None` for a low-order point (an
/// all-zero result), which WireGuard refuses too.
fn x25519(secret: &LockedBuf, point: &[u8; 32]) -> Option<zeroize::Zeroizing<[u8; 32]>> {
    let mut b = [0u8; 32];
    b.copy_from_slice(secret.as_ref());
    let s = x25519_dalek::StaticSecret::from(b);
    zeroize_array(&mut b);
    let shared = s.diffie_hellman(&x25519_dalek::PublicKey::from(*point));
    shared.was_contributory().then(|| zeroize::Zeroizing::new(shared.to_bytes()))
}

/// The public half of an agent key: Ed25519's 32 bytes, or P-256's
/// uncompressed SEC1 point (65 bytes). An error for a P-256 scalar that is
/// zero or not below the order.
fn agent_public(kind: Kind, seed: &LockedBuf) -> Result<Vec<u8>, Error> {
    if kind == Kind::P256 {
        let sk = p256::ecdsa::SigningKey::from_slice(seed.as_ref()).map_err(|_| Error::BadInput("P-256 scalar"))?;
        return Ok(sk.verifying_key().to_encoded_point(false).as_bytes().to_vec());
    }
    Ok(signing_key(seed).verifying_key().to_bytes().to_vec())
}

fn signing_key(seed: &LockedBuf) -> SigningKey {
    let mut b = [0u8; 32];
    b.copy_from_slice(seed.as_ref());
    let sk = SigningKey::from_bytes(&b);
    zeroize_array(&mut b);
    sk
}

fn zeroize_array(b: &mut [u8; 32]) {
    for x in b.iter_mut() {
        // SAFETY: plain volatile writes to our own stack array.
        unsafe { std::ptr::write_volatile(x, 0) };
    }
}

#[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
pub use smime::integration;
mod smime;
pub mod passwords;
pub mod restore;
pub use passwords::{parse_recipient, recipient_text};
