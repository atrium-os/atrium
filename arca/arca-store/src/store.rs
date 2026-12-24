//! The store: key hierarchy, recipient groups, classes, lock (arca.md §6).
//!
//! ```text
//! root key (from Vestibulum)
//!  └─ master key                      header, wrapped by root
//!       ├─ class key AfterFirstUnlock header, wrapped by master; kept while locked
//!       ├─ class key WhileUnlocked    header, wrapped by master; evicted at lock
//!       └─ class key VerifyEachUse    header, wrapped by master; unwrapped per use
//!            └─ data key, one per (persona, recipient, class): a group file
//!                 └─ items: meta and value sealed separately
//! ```
//!
//! # Files
//!
//! `<dir>/header` and `<dir>/groups/<16 random bytes, hex>`. File names
//! say nothing about recipients: which sites a user has accounts on is
//! itself private. Every write is atomic (temp file, fsync, rename, fsync
//! the directory).
//!
//! # Binding
//!
//! Every AEAD's associated data names exactly what the sealed bytes belong
//! to. An item's AAD carries user, persona, class, recipient, group, item
//! id, version and which part (meta or value) it is. A record copied into
//! another recipient's group, or replayed under another id or version,
//! fails to decrypt, and is also under the wrong data key.
//!
//! # What this module does not do
//!
//! It does not decide who is asking. Callers pass the recipient the system
//! verified (arca.md §3), and the store releases an item only when that
//! recipient equals the item's. Rollback detection needs a TPM monotonic
//! counter (A4). "Forget" deletes the recipient's wrapped data key from the
//! live store; against someone holding both the passcode and raw old disk
//! blocks it is only as final as the medium, until the class keys are
//! sealed under a TPM-held key that is rotated on forget (A4).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};

use crate::codec::{Reader, Writer};
use crate::model::*;
use crate::root::RootKey;
use crate::secret::LockedBuf;
use crate::Error;

const HEADER_MAGIC: &[u8; 8] = b"ARCAHDR1";
const HEADER_MAGIC_V2: &[u8; 8] = b"ARCAHDR2";
const HEADER_MAGIC_V3: &[u8; 8] = b"ARCAHDR3";
const HEADER_MAGIC_V4: &[u8; 8] = b"ARCAHDR4";
const GROUP_MAGIC: &[u8; 8] = b"ARCAGRP1";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const ROLLBACK_SEALED_LEN: usize = NONCE_LEN + 8 + TAG_LEN;
const RECOVERY_SEALED_LEN: usize = NONCE_LEN + KEY_LEN + TAG_LEN;
/// Cap on any one sealed blob read from disk.
const SEALED_CAP: usize = NONCE_LEN + TAG_LEN + caps::VALUE + caps::ACCOUNT + caps::SCOPE + 64;
/// Cap on one group file: its own header plus its items.
const GROUP_FILE_CAP: usize = 32 * 1024 * 1024;
/// Cap on a sealed group header: persona, recipient, data key.
const GROUP_HDR_CAP: usize = NONCE_LEN + TAG_LEN + 1024;

// ── AEAD ─────────────────────────────────────────────────────────────────────

/// nonce | ciphertext | tag. The plaintext is never copied to unlocked memory.
fn seal(key: &LockedBuf, aad: &[u8], plain: &[u8]) -> Result<Vec<u8>, Error> {
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| Error::Corrupt("key length"))?;
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce).map_err(std::io::Error::other)?;
    let mut buf = LockedBuf::from_slice(plain)?;
    let tag = cipher
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), aad, buf.as_mut())
        .map_err(|_| Error::Corrupt("seal"))?;
    let mut out = Vec::with_capacity(NONCE_LEN + plain.len() + TAG_LEN);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(buf.as_ref());
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Open into locked memory. Any failure is `Error::Unsealed`: wrong key,
/// wrong binding and tampering look the same.
fn open(key: &LockedBuf, aad: &[u8], sealed: &[u8]) -> Result<LockedBuf, Error> {
    if sealed.len() < NONCE_LEN + TAG_LEN {
        return Err(Error::Unsealed);
    }
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| Error::Corrupt("key length"))?;
    let (nonce, rest) = sealed.split_at(NONCE_LEN);
    let (ct, tag) = rest.split_at(rest.len() - TAG_LEN);
    let mut buf = LockedBuf::from_slice(ct)?;
    cipher
        .decrypt_in_place_detached(XNonce::from_slice(nonce), aad, buf.as_mut(), Tag::from_slice(tag))
        .map_err(|_| Error::Unsealed)?;
    Ok(buf)
}

fn aad_master(user: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("arca/v1/master");
    w.str(user);
    w.buf
}

fn aad_class(user: &str, class: Class) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("arca/v1/class");
    w.str(user);
    w.u8(class as u8);
    w.buf
}

fn aad_rollback(user: &str, counter: u64) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("arca/v1/rollback");
    w.str(user);
    w.u64(counter);
    w.buf
}

fn aad_backup_auth(user: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("arca/v1/backup-auth");
    w.str(user);
    w.buf
}

fn aad_recovery(user: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("arca/v1/recovery");
    w.str(user);
    w.buf
}

fn effective_class_key(ck: &LockedBuf, p_sec: Option<&LockedBuf>) -> Result<LockedBuf, Error> {
    let Some(ps) = p_sec else {
        return Ok(LockedBuf::from_slice(ck.as_ref())?);
    };
    if ps.len() != KEY_LEN || ck.len() != KEY_LEN {
        return Err(Error::Corrupt("key length"));
    }
    let mut out = LockedBuf::zeroed(KEY_LEN)?;
    for ((dst, &a), &b) in out.as_mut().iter_mut().zip(ck.as_ref()).zip(ps.as_ref()) {
        *dst = a ^ b;
    }
    Ok(out)
}

fn aad_group(user: &str, gid: &[u8; 16], class: Class) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("arca/v1/group");
    w.str(user);
    w.raw(gid);
    w.u8(class as u8);
    w.buf
}

#[derive(Clone, Copy)]
enum Part {
    Meta = 1,
    Value = 2,
}

fn aad_item(user: &str, g: &Group, gid: &[u8; 16], id: &ItemId, version: u64, part: Part) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("arca/v1/item");
    w.str(user);
    w.str(&g.persona);
    w.u8(g.class as u8);
    g.recipient.encode(&mut w);
    w.raw(gid);
    w.raw(&id.0);
    w.u64(version);
    w.u8(part as u8);
    w.buf
}

// ── files ────────────────────────────────────────────────────────────────────

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let dir = path.parent().ok_or(Error::BadInput("path"))?;
    let tmp = path.with_extension("tmp");
    {
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn read_capped(path: &Path, cap: usize) -> Result<Vec<u8>, Error> {
    let len = fs::metadata(path)?.len();
    if len > cap as u64 {
        return Err(Error::Corrupt("file over its cap"));
    }
    Ok(fs::read(path)?)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hex16(b: &[u8; 16]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ── in-memory index ──────────────────────────────────────────────────────────

#[derive(Clone)]
struct ItemRec {
    id: ItemId,
    version: u64,
    meta: Vec<u8>,
    value: Vec<u8>,
}

#[derive(Clone)]
struct Group {
    class: Class,
    persona: String,
    recipient: Recipient,
    /// The sealed group header (persona, recipient, data key) as on disk.
    sealed_hdr: Vec<u8>,
    items: Vec<ItemRec>,
}

/// Proof that Vestibulum verified the user for one verify-each-use access.
/// arcad constructs one only from Vestibulum's answer on its Vestibulum
/// link, and the store consumes it: one check, one use.
pub struct UserVerified {
    _private: (),
}

impl UserVerified {
    /// For arcad: call only after Vestibulum's verification reply for this
    /// request arrived on the Vestibulum channel.
    pub fn vouched_by_vestibulum() -> UserVerified {
        UserVerified { _private: () }
    }
}

/// Who is asking, as the system verified it (arca.md §3, §4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access<'a> {
    pub persona: &'a str,
    pub recipient: &'a Recipient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// Opened after boot, never unlocked: nothing is readable.
    Sealed,
    /// After-first-unlock items only.
    Locked,
    Unlocked,
}

pub struct Store {
    dir: PathBuf,
    user: String,
    /// The sealed master key and class keys as in the header file.
    hdr_master: Vec<u8>,
    hdr_class: Vec<(Class, Vec<u8>)>,
    /// Monotonic TPM NV rollback counter recorded in the header (`tpm-boot.md` §4.4).
    rollback_counter: u64,
    /// AEAD-authenticated `rollback_counter` sealed under the `AfterFirstUnlock` key.
    hdr_rollback: Vec<u8>,
    /// Whether this store was enrolled with a TPM user secret (`tpm-boot.md` §4.2).
    tpm_enrolled: bool,
    /// Master key wrapped independently under Vestibulum's recovery key (`vestibulum.md` §6.1).
    hdr_recovery: Vec<u8>,
    /// Optional X25519 recovery public key for wrapping per-persona TPM secrets.
    rec_pub: Option<[u8; 32]>,
    /// The backup authentication key (backup.md §15.4, B4-H1), sealed under
    /// the after-first-unlock key; empty in a store made before it.
    hdr_auth: Vec<u8>,
    /// Per-persona wrapping secrets (`tpm-boot.md` §4.5, `tessera-encryption.md` §9).
    persona_secrets: HashMap<String, LockedBuf>,
    /// Named personas temporarily locked (e.g. before sleep): persona -> group ids evicted.
    locked_personas: HashMap<String, Vec<[u8; 16]>>,
    master: Option<LockedBuf>,
    afu: Option<LockedBuf>,
    wu: Option<LockedBuf>,
    groups: HashMap<[u8; 16], Group>,
    by_item: HashMap<ItemId, [u8; 16]>,
}

impl Store {
    // ── lifecycle ────────────────────────────────────────────────────────

    /// Make a new store for `user` under `root`. Refuses if one exists.
    pub fn create(dir: &Path, user: &str, root: &RootKey) -> Result<Store, Error> {
        Self::create_with_options(dir, user, root, None, false, None)
    }

    /// Make a new store for `user` under `root` with optional Vestibulum recovery
    /// key wrapping and TPM enrollment flag (`tpm-boot.md` §4.2).
    pub fn create_with_options(
        dir: &Path,
        user: &str,
        root: &RootKey,
        recovery: Option<&RootKey>,
        tpm_enrolled: bool,
        rec_pub: Option<[u8; 32]>,
    ) -> Result<Store, Error> {
        if !valid_user(user) {
            return Err(Error::BadInput("user"));
        }
        if tpm_enrolled && recovery.is_none() {
            return Err(Error::RecoveryRequired);
        }
        if dir.join("header").exists() {
            return Err(Error::Exists);
        }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join("groups"))?;
        let master = LockedBuf::random(KEY_LEN)?;
        let hdr_master = seal(&root.0, &aad_master(user), master.as_ref())?;
        let hdr_recovery = match recovery {
            Some(rec) => seal(&rec.0, &aad_recovery(user), master.as_ref())?,
            None => Vec::new(),
        };
        let mut hdr_class = Vec::new();
        let mut afu_init: Option<LockedBuf> = None;
        for c in Class::ALL {
            let k = LockedBuf::random(KEY_LEN)?;
            hdr_class.push((c, seal(&master, &aad_class(user, c), k.as_ref())?));
            if c == Class::AfterFirstUnlock {
                afu_init = Some(k);
            }
        }
        let afu_key = afu_init.ok_or(Error::Corrupt("missing AFU class key"))?;
        let hdr_rollback = seal(&afu_key, &aad_rollback(user, 0), &0u64.to_le_bytes())?;
        drop(afu_key);
        let hdr_auth = Vec::new();
        let mut s = Store {
            dir: dir.into(),
            user: user.into(),
            hdr_master,
            hdr_class,
            rollback_counter: 0,
            hdr_rollback,
            tpm_enrolled,
            hdr_recovery,
            rec_pub,
            hdr_auth,
            persona_secrets: HashMap::new(),
            locked_personas: HashMap::new(),
            master: None,
            afu: None,
            wu: None,
            groups: HashMap::new(),
            by_item: HashMap::new(),
        };
        s.write_header()?;
        s.unlock(root)?;
        Ok(s)
    }

    /// Open an existing store, sealed. `user` must match the header.
    pub fn open(dir: &Path, user: &str) -> Result<Store, Error> {
        let bytes = read_capped(&dir.join("header"), 4096)?;
        let mut r = Reader::new(&bytes);
        let magic = r.raw(8)?;
        let version = if magic == HEADER_MAGIC_V4 {
            4u8
        } else if magic == HEADER_MAGIC_V3 {
            3u8
        } else if magic == HEADER_MAGIC_V2 {
            2u8
        } else if magic == HEADER_MAGIC {
            1u8
        } else {
            return Err(Error::Corrupt("header magic"));
        };
        let hdr_user = r.str(caps::USER)?;
        if hdr_user != user {
            return Err(Error::Corrupt("header is for another user"));
        }
        let hdr_master = r.bytes(NONCE_LEN + KEY_LEN + TAG_LEN)?.to_vec();
        let n = r.u8()?;
        if n as usize != Class::ALL.len() {
            return Err(Error::Corrupt("class count"));
        }
        let mut hdr_class = Vec::new();
        for want in Class::ALL {
            let c = Class::from_u8(r.u8()?)?;
            if c != want {
                return Err(Error::Corrupt("class order"));
            }
            hdr_class.push((c, r.bytes(NONCE_LEN + KEY_LEN + TAG_LEN)?.to_vec()));
        }
        let (rollback_counter, hdr_rollback) = if version >= 2 {
            let c = r.u64()?;
            let sealed = r.bytes(ROLLBACK_SEALED_LEN)?.to_vec();
            if sealed.len() != ROLLBACK_SEALED_LEN {
                return Err(Error::Corrupt("rollback tag length"));
            }
            (c, sealed)
        } else {
            (0, Vec::new())
        };
        let (tpm_enrolled, hdr_recovery, rec_pub) = if version >= 3 {
            let tpm_flag = r.u8()?;
            let tpm_enrolled = match tpm_flag {
                0 => false,
                1 => true,
                _ => return Err(Error::Corrupt("tpm flag")),
            };
            let hdr_recovery = r.bytes(RECOVERY_SEALED_LEN)?.to_vec();
            if !hdr_recovery.is_empty() && hdr_recovery.len() != RECOVERY_SEALED_LEN {
                return Err(Error::Corrupt("recovery tag length"));
            }
            let rec_pub = match r.u8()? {
                0 => None,
                1 => Some(r.array::<32>()?),
                _ => return Err(Error::Corrupt("rec_pub flag")),
            };
            (tpm_enrolled, hdr_recovery, rec_pub)
        } else {
            (false, Vec::new(), None)
        };
        let hdr_auth = if version >= 4 {
            let sealed = r.bytes(RECOVERY_SEALED_LEN)?.to_vec();
            if sealed.len() != RECOVERY_SEALED_LEN {
                return Err(Error::Corrupt("backup auth length"));
            }
            sealed
        } else {
            Vec::new()
        };
        r.end()?;
        Ok(Store {
            dir: dir.into(),
            user: user.into(),
            hdr_master,
            hdr_class,
            rollback_counter,
            hdr_rollback,
            tpm_enrolled,
            hdr_recovery,
            rec_pub,
            hdr_auth,
            persona_secrets: HashMap::new(),
            locked_personas: HashMap::new(),
            master: None,
            afu: None,
            wu: None,
            groups: HashMap::new(),
            by_item: HashMap::new(),
        })
    }

    fn write_header(&self) -> Result<(), Error> {
        write_atomic(&self.dir.join("header"), &self.header_bytes(false))
    }

    /// The header as a backup disk carries it (backup.md §15.13, B4d-M1):
    /// no root wrap (the passcode's or the TPM's) and not TPM-enrolled, so
    /// it opens only with the recovery key, through
    /// [`Store::recover_root_with_personas`]. `BadInput` for a store with
    /// no recovery wrap.
    pub fn backup_header(&self) -> Result<Vec<u8>, Error> {
        if self.hdr_recovery.is_empty() {
            return Err(Error::RecoveryRequired);
        }
        Ok(self.header_bytes(true))
    }

    /// The personas whose items are sealed under their own secret (loaded
    /// or locked now): on a TPM machine that secret stays with its TPM.
    pub fn secret_personas(&self) -> Vec<String> {
        let mut v: Vec<String> = self.persona_secrets.keys().chain(self.locked_personas.keys()).cloned().collect();
        v.sort();
        v.dedup();
        v
    }

    fn header_bytes(&self, for_backup: bool) -> Vec<u8> {
        let mut w = Writer::new();
        let v4 = !self.hdr_auth.is_empty();
        let v3 = v4 || self.tpm_enrolled || !self.hdr_recovery.is_empty() || self.rec_pub.is_some();
        if v4 {
            w.raw(HEADER_MAGIC_V4);
        } else if v3 {
            w.raw(HEADER_MAGIC_V3);
        } else if self.hdr_rollback.is_empty() {
            w.raw(HEADER_MAGIC);
        } else {
            w.raw(HEADER_MAGIC_V2);
        }
        w.str(&self.user);
        w.bytes(if for_backup { &[] } else { &self.hdr_master });
        w.u8(self.hdr_class.len() as u8);
        for (c, s) in &self.hdr_class {
            w.u8(*c as u8);
            w.bytes(s);
        }
        if v3 || !self.hdr_rollback.is_empty() {
            w.u64(self.rollback_counter);
            w.bytes(&self.hdr_rollback);
        }
        if v3 {
            w.u8(u8::from(self.tpm_enrolled && !for_backup));
            w.bytes(&self.hdr_recovery);
            match self.rec_pub {
                None => w.u8(0),
                Some(pk) => {
                    w.u8(1);
                    w.raw(&pk);
                }
            }
        }
        if v4 {
            w.bytes(&self.hdr_auth);
        }
        w.buf
    }

    /// Whether this store has a Vestibulum recovery-wrapped master key backup.
    pub fn has_recovery(&self) -> bool {
        !self.hdr_recovery.is_empty()
    }

    /// Whether this store was enrolled with a TPM user secret.
    pub fn is_tpm_enrolled(&self) -> bool {
        self.tpm_enrolled
    }

    /// Optional X25519 recovery public key for persona wrapping-secret recovery.
    pub fn recovery_pubkey(&self) -> Option<[u8; 32]> {
        self.rec_pub
    }

    /// Whether this store keeps a backup authentication key.
    pub fn has_backup_auth(&self) -> bool {
        !self.hdr_auth.is_empty()
    }

    /// The backup authentication key (backup.md §15.4): available from the
    /// first unlock on, as the after-first-unlock class is.
    pub fn backup_auth(&self) -> Result<Option<LockedBuf>, Error> {
        if self.hdr_auth.is_empty() {
            return Ok(None);
        }
        let afu = self.afu.as_ref().ok_or(Error::Locked)?;
        let k = open(afu, &aad_backup_auth(&self.user), &self.hdr_auth)?;
        if k.as_ref().len() != KEY_LEN {
            return Err(Error::Corrupt("backup auth length"));
        }
        Ok(Some(k))
    }

    /// Keep `key` as the backup authentication key. The caller derives it
    /// from a recovery key it has just checked with `verify_recovery`; a
    /// store keeps one key for good, so a second, different one is refused.
    pub fn set_backup_auth(&mut self, key: &[u8]) -> Result<(), Error> {
        if key.len() != KEY_LEN {
            return Err(Error::BadInput("backup auth length"));
        }
        if let Some(old) = self.backup_auth()? {
            let differ = old.as_ref().iter().zip(key).fold(0u8, |d, (a, b)| d | (a ^ b));
            return if differ == 0 { Ok(()) } else { Err(Error::Exists) };
        }
        let afu = self.afu.as_ref().ok_or(Error::Locked)?;
        let sealed = seal(afu, &aad_backup_auth(&self.user), key)?;
        let prev = std::mem::replace(&mut self.hdr_auth, sealed);
        if let Err(e) = self.write_header() {
            self.hdr_auth = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Verify that `root` unwraps the master key without mutating store state.
    pub fn verify_root(&self, root: &RootKey) -> Result<(), Error> {
        open(&root.0, &aad_master(&self.user), &self.hdr_master).map(|_| ()).map_err(|e| match e {
            Error::Unsealed => Error::WrongRootKey,
            e => e,
        })
    }

    /// Verify that `recovery` unwraps the recovery-backed master key without mutating store state.
    pub fn verify_recovery(&self, recovery: &RootKey) -> Result<(), Error> {
        if self.hdr_recovery.is_empty() {
            return Err(Error::RecoveryRequired);
        }
        open(&recovery.0, &aad_recovery(&self.user), &self.hdr_recovery)
            .map(|_| ())
            .map_err(|e| match e {
                Error::Unsealed => Error::WrongRootKey,
                e => e,
            })
    }

    /// Monotonic rollback counter recorded in this store's header.
    pub fn rollback_counter(&self) -> u64 {
        self.rollback_counter
    }

    /// Reject the store if its recorded rollback counter is strictly below `min_counter`.
    pub fn check_rollback(&self, min_counter: u64) -> Result<(), Error> {
        if self.rollback_counter < min_counter {
            return Err(Error::Rollback);
        }
        Ok(())
    }

    /// Authenticate and persist an updated monotonic rollback counter in the header.
    ///
    /// Requires the store to be `Locked` or `Unlocked` (`AfterFirstUnlock` key resident),
    /// and refuses to decrease `rollback_counter`.
    pub fn set_rollback_counter(&mut self, counter: u64) -> Result<(), Error> {
        let afu = self.afu.as_ref().ok_or(Error::Locked)?;
        if counter < self.rollback_counter {
            return Err(Error::Rollback);
        }
        let sealed = seal(afu, &aad_rollback(&self.user, counter), &counter.to_le_bytes())?;
        let prev_counter = self.rollback_counter;
        let prev_hdr = std::mem::replace(&mut self.hdr_rollback, sealed);
        self.rollback_counter = counter;
        if let Err(e) = self.write_header() {
            self.rollback_counter = prev_counter;
            self.hdr_rollback = prev_hdr;
            return Err(e);
        }
        Ok(())
    }

    /// Re-anchor the rollback counter to `counter` after TPM-loss recovery and
    /// re-enrolment on a replacement TPM (`tpm-boot.md` §4.2, §4.4).
    ///
    /// Requires the store to be `Unlocked` (having authenticated via recovery).
    pub fn reset_rollback_counter(&mut self, counter: u64) -> Result<(), Error> {
        if self.master.is_none() {
            return Err(Error::Locked);
        }
        let afu = self.afu.as_ref().ok_or(Error::Locked)?;
        let sealed = seal(afu, &aad_rollback(&self.user, counter), &counter.to_le_bytes())?;
        let prev_counter = self.rollback_counter;
        let prev_hdr = std::mem::replace(&mut self.hdr_rollback, sealed);
        self.rollback_counter = counter;
        if let Err(e) = self.write_header() {
            self.rollback_counter = prev_counter;
            self.hdr_rollback = prev_hdr;
            return Err(e);
        }
        Ok(())
    }

    fn sealed_class(&self, c: Class) -> &[u8] {
        &self.hdr_class.iter().find(|(k, _)| *k == c).expect("all classes present").1
    }

    /// Unlock with the root key. A wrong key is `WrongRootKey` and changes
    /// nothing.
    pub fn unlock(&mut self, root: &RootKey) -> Result<(), Error> {
        self.unlock_with_personas(root, &HashMap::new())
    }

    fn clone_persona_secrets(
        persona_secrets: &HashMap<String, LockedBuf>,
    ) -> Result<HashMap<String, LockedBuf>, Error> {
        let mut cloned = HashMap::with_capacity(persona_secrets.len());
        for (p, sec) in persona_secrets {
            if sec.len() != KEY_LEN {
                return Err(Error::BadInput("persona secret length"));
            }
            cloned.insert(p.clone(), LockedBuf::from_slice(sec.as_ref())?);
        }
        Ok(cloned)
    }

    fn install_unlocked_keys(
        &mut self,
        master: LockedBuf,
        afu: LockedBuf,
        wu: LockedBuf,
        persona_secrets: HashMap<String, LockedBuf>,
    ) -> Result<(), Error> {
        let prev_master = self.master.take();
        let prev_afu = self.afu.take();
        let prev_wu = self.wu.take();
        let prev_secrets = std::mem::take(&mut self.persona_secrets);
        let prev_locked = std::mem::take(&mut self.locked_personas);
        let prev_groups = std::mem::take(&mut self.groups);
        let prev_by_item = std::mem::take(&mut self.by_item);

        self.persona_secrets = persona_secrets;
        self.master = Some(master);
        self.afu = Some(afu);
        self.wu = Some(wu);
        if let Err(e) = self.load_groups() {
            self.master = prev_master;
            self.afu = prev_afu;
            self.wu = prev_wu;
            self.persona_secrets = prev_secrets;
            self.locked_personas = prev_locked;
            self.groups = prev_groups;
            self.by_item = prev_by_item;
            return Err(e);
        }
        Ok(())
    }

    /// Unlock with the root key and per-persona TPM wrapping secrets (`tpm-boot.md` §4.5).
    pub fn unlock_with_personas(
        &mut self,
        root: &RootKey,
        persona_secrets: &HashMap<String, LockedBuf>,
    ) -> Result<(), Error> {
        let master = open(&root.0, &aad_master(&self.user), &self.hdr_master).map_err(|e| match e {
            Error::Unsealed => Error::WrongRootKey,
            e => e,
        })?;
        let afu = open(&master, &aad_class(&self.user, Class::AfterFirstUnlock), self.sealed_class(Class::AfterFirstUnlock))?;
        let wu = open(&master, &aad_class(&self.user, Class::WhileUnlocked), self.sealed_class(Class::WhileUnlocked))?;
        if !self.hdr_rollback.is_empty() {
            let rb = open(&afu, &aad_rollback(&self.user, self.rollback_counter), &self.hdr_rollback)?;
            if rb.as_ref() != self.rollback_counter.to_le_bytes() {
                return Err(Error::Unsealed);
            }
        }
        let cloned_secrets = Self::clone_persona_secrets(persona_secrets)?;
        self.install_unlocked_keys(master, afu, wu, cloned_secrets)
    }

    /// Recover access via Vestibulum's recovery key after TPM loss or forgotten passcode,
    /// rewrapping `hdr_master` under `new_root` and unlocking with `persona_secrets`.
    pub fn recover_root_with_personas(
        &mut self,
        recovery: &RootKey,
        new_root: &RootKey,
        tpm_enrolled: bool,
        rec_pub: Option<[u8; 32]>,
        persona_secrets: &HashMap<String, LockedBuf>,
    ) -> Result<(), Error> {
        if self.hdr_recovery.is_empty() {
            return Err(Error::RecoveryRequired);
        }
        let master = open(&recovery.0, &aad_recovery(&self.user), &self.hdr_recovery).map_err(|e| match e {
            Error::Unsealed => Error::WrongRootKey,
            e => e,
        })?;
        let afu = open(&master, &aad_class(&self.user, Class::AfterFirstUnlock), self.sealed_class(Class::AfterFirstUnlock))?;
        let wu = open(&master, &aad_class(&self.user, Class::WhileUnlocked), self.sealed_class(Class::WhileUnlocked))?;
        if !self.hdr_rollback.is_empty() {
            let rb = open(&afu, &aad_rollback(&self.user, self.rollback_counter), &self.hdr_rollback)?;
            if rb.as_ref() != self.rollback_counter.to_le_bytes() {
                return Err(Error::Unsealed);
            }
        }
        let cloned_secrets = Self::clone_persona_secrets(persona_secrets)?;
        let prev_master = self.hdr_master.clone();
        let prev_enrolled = self.tpm_enrolled;
        let prev_pub = self.rec_pub;
        self.hdr_master = seal(&new_root.0, &aad_master(&self.user), master.as_ref())?;
        self.tpm_enrolled = tpm_enrolled;
        if rec_pub.is_some() {
            self.rec_pub = rec_pub;
        }
        if let Err(e) = self.write_header() {
            self.hdr_master = prev_master;
            self.tpm_enrolled = prev_enrolled;
            self.rec_pub = prev_pub;
            return Err(e);
        }
        self.install_unlocked_keys(master, afu, wu, cloned_secrets)
    }

    /// Lock: evict the master and while-unlocked keys, and forget the
    /// recipients of every group that isn't after-first-unlock, so not even
    /// the list of accounts stays in memory while locked.
    pub fn lock(&mut self) {
        self.master = None;
        self.wu = None;
        self.groups.retain(|_, g| g.class == Class::AfterFirstUnlock);
        let groups = &self.groups;
        self.by_item.retain(|_, gid| groups.contains_key(gid));
        self.persona_secrets
            .retain(|p, _| self.groups.values().any(|g| &g.persona == p));
        self.locked_personas.clear();
    }

    pub fn state(&self) -> LockState {
        match (&self.master, &self.afu) {
            (Some(_), _) => LockState::Unlocked,
            (None, Some(_)) => LockState::Locked,
            (None, None) => LockState::Sealed,
        }
    }

    /// Change the root key (the user changed their passcode). Needs the old
    /// root as proof, not only an unlocked store.
    pub fn rewrap_root(&mut self, old: &RootKey, new: &RootKey) -> Result<(), Error> {
        let master = open(&old.0, &aad_master(&self.user), &self.hdr_master).map_err(|_| Error::WrongRootKey)?;
        self.hdr_master = seal(&new.0, &aad_master(&self.user), master.as_ref())?;
        self.write_header()
    }

    /// Whether a per-persona wrapping secret is loaded for `persona`.
    pub fn has_persona_secret(&self, persona: &str) -> bool {
        self.persona_secrets.contains_key(persona)
    }

    /// Whether `persona` is currently locked independently of the user store.
    pub fn is_persona_locked(&self, persona: &str) -> bool {
        self.locked_personas.contains_key(persona)
    }

    /// Lock a single persona while keeping the rest of the user store unlocked:
    /// evicts all in-memory groups/items and TPM wrapping secret for `persona`.
    pub fn lock_persona(&mut self, persona: &str) -> Result<(), Error> {
        if !valid_persona(persona) {
            return Err(Error::BadInput("persona"));
        }
        if self.master.is_none() || self.afu.is_none() {
            return Err(Error::Locked);
        }
        if self.locked_personas.contains_key(persona) {
            return Ok(());
        }
        let mut gids: Vec<[u8; 16]> = self
            .groups
            .iter()
            .filter(|(_, g)| g.persona == persona)
            .map(|(k, _)| *k)
            .collect();
        gids.sort();
        self.groups.retain(|_, g| g.persona != persona);
        let groups = &self.groups;
        self.by_item.retain(|_, gid| groups.contains_key(gid));
        self.persona_secrets.remove(persona);
        self.locked_personas.insert(persona.to_string(), gids);
        Ok(())
    }

    /// Unlock a single persona previously locked by [`Self::lock_persona`],
    /// installing `persona_secret` (when TPM-wrapped) and reloading its groups
    /// from disk. Rolls back completely on error.
    pub fn unlock_persona(
        &mut self,
        persona: &str,
        persona_secret: Option<LockedBuf>,
    ) -> Result<(), Error> {
        if !valid_persona(persona) {
            return Err(Error::BadInput("persona"));
        }
        if self.master.is_none() || self.afu.is_none() {
            return Err(Error::Locked);
        }
        if let Some(ref sec) = persona_secret {
            if sec.len() != KEY_LEN {
                return Err(Error::BadInput("persona secret length"));
            }
        }
        let Some(expected_gids) = self.locked_personas.remove(persona) else {
            return Ok(());
        };
        let prev_secret = self.persona_secrets.remove(persona);
        if let Some(sec) = persona_secret {
            self.persona_secrets.insert(persona.to_string(), sec);
        }
        let prev_groups = self.groups.clone();
        let prev_by_item = self.by_item.clone();
        if let Err(e) = self.load_persona_groups(persona, &expected_gids) {
            self.groups = prev_groups;
            self.by_item = prev_by_item;
            self.persona_secrets.remove(persona);
            if let Some(s) = prev_secret {
                self.persona_secrets.insert(persona.to_string(), s);
            }
            self.locked_personas.insert(persona.to_string(), expected_gids);
            return Err(e);
        }
        Ok(())
    }

    /// Install or replace `persona`'s wrapping secret (re-wrapping any existing
    /// groups of `persona` in memory and on disk).
    pub fn rotate_persona_secret(&mut self, persona: &str, new_secret: LockedBuf) -> Result<(), Error> {
        if !valid_persona(persona) {
            return Err(Error::BadInput("persona"));
        }
        if new_secret.len() != KEY_LEN {
            return Err(Error::BadInput("persona secret length"));
        }
        if self.master.is_none() || self.locked_personas.contains_key(persona) {
            return Err(Error::Locked);
        }
        let gids: Vec<[u8; 16]> = self
            .groups
            .iter()
            .filter(|(_, g)| g.persona == persona)
            .map(|(k, _)| *k)
            .collect();
        let old_secret = self.persona_secrets.get(persona);
        let mut updates: Vec<([u8; 16], Vec<u8>)> = Vec::with_capacity(gids.len());
        for gid in &gids {
            let g = &self.groups[gid];
            let ck = self.class_key_for_meta(g.class)?;
            let old_wrap = effective_class_key(ck.key(), old_secret)?;
            let plain = open(&old_wrap, &aad_group(&self.user, gid, g.class), &g.sealed_hdr)?;
            let new_wrap = effective_class_key(ck.key(), Some(&new_secret))?;
            let new_hdr = seal(&new_wrap, &aad_group(&self.user, gid, g.class), plain.as_ref())?;
            updates.push((*gid, new_hdr));
        }
        let mut prev_hdrs: Vec<([u8; 16], Vec<u8>)> = Vec::with_capacity(updates.len());
        for (gid, new_hdr) in updates {
            let old_hdr = std::mem::replace(&mut self.groups.get_mut(&gid).unwrap().sealed_hdr, new_hdr);
            prev_hdrs.push((gid, old_hdr));
            if let Err(e) = self.write_group(&gid) {
                for (pgid, phdr) in prev_hdrs {
                    self.groups.get_mut(&pgid).unwrap().sealed_hdr = phdr;
                }
                return Err(e);
            }
        }
        self.persona_secrets.insert(persona.to_string(), new_secret);
        Ok(())
    }

    // ── keys ─────────────────────────────────────────────────────────────

    /// The class key for `c`, borrowed or unwrapped for this use.
    fn class_key(&self, c: Class, verified: Option<UserVerified>) -> Result<ClassKey<'_>, Error> {
        match c {
            Class::AfterFirstUnlock => self.afu.as_ref().map(ClassKey::Resident).ok_or(Error::Locked),
            Class::WhileUnlocked => self.wu.as_ref().map(ClassKey::Resident).ok_or(Error::Locked),
            Class::VerifyEachUse => {
                let m = self.master.as_ref().ok_or(Error::Locked)?;
                verified.ok_or(Error::NeedsVerification)?;
                Ok(ClassKey::Transient(open(m, &aad_class(&self.user, c), self.sealed_class(c))?))
            }
        }
    }

    /// Metadata for listing needs the class key but never user verification:
    /// the trusted UI may list verify-each-use items while unlocked.
    fn class_key_for_meta(&self, c: Class) -> Result<ClassKey<'_>, Error> {
        match c {
            Class::VerifyEachUse => {
                let m = self.master.as_ref().ok_or(Error::Locked)?;
                Ok(ClassKey::Transient(open(m, &aad_class(&self.user, c), self.sealed_class(c))?))
            }
            _ => self.class_key(c, None),
        }
    }

    fn data_key(&self, gid: &[u8; 16], g: &Group, ck: &LockedBuf) -> Result<LockedBuf, Error> {
        let wrap = effective_class_key(ck, self.persona_secrets.get(&g.persona))?;
        let plain = open(&wrap, &aad_group(&self.user, gid, g.class), &g.sealed_hdr)?;
        let mut r = Reader::new(plain.as_ref());
        let _persona = r.str(caps::PERSONA)?;
        let _recipient = Recipient::decode(&mut r)?;
        let dk = LockedBuf::from_slice(r.raw(KEY_LEN)?)?;
        r.end()?;
        Ok(dk)
    }

    // ── groups on disk ───────────────────────────────────────────────────

    fn insert_loaded_group(&mut self, gid: [u8; 16], mut g: Group) -> Result<(), Error> {
        if self.groups.values().any(|o| o.persona == g.persona && o.recipient == g.recipient && o.class == g.class) {
            return Err(Error::Corrupt("duplicate group"));
        }
        // One id in two groups is a [`Store::rehome`] a crash cut short: the
        // copy with the higher version is the moved one, and the other goes
        // now. Two copies of one version can't come from a move.
        // The version is read in the clear, so the copy kept must open
        // (its AEAD binds the version) before the other one is dropped.
        let mut stale_here = false;
        let mut stale_there: Vec<([u8; 16], ItemId)> = Vec::new();
        for it in &g.items {
            let Some(other) = self.by_item.get(&it.id) else { continue };
            let theirs = self.groups.get(other).and_then(|o| o.items.iter().find(|r| r.id == it.id));
            match theirs {
                Some(t) if it.version > t.version && self.record_opens(&gid, &g, it) => stale_there.push((*other, it.id)),
                Some(t) if it.version < t.version && self.groups.get(other).is_some_and(|o| self.record_opens(other, o, t)) => stale_here = true,
                _ => return Err(Error::Corrupt("duplicate item id")),
            }
        }
        if stale_here {
            let by_item = &self.by_item;
            let groups = &self.groups;
            g.items.retain(|it| {
                let theirs = by_item.get(&it.id).and_then(|o| groups.get(o)).and_then(|o| o.items.iter().find(|r| r.id == it.id)).map(|r| r.version);
                theirs.is_none_or(|v| it.version > v)
            });
        }
        for (other, id) in &stale_there {
            if let Some(o) = self.groups.get_mut(other) {
                o.items.retain(|r| r.id != *id);
            }
            self.by_item.remove(id);
        }
        for it in &g.items {
            if self.by_item.insert(it.id, gid).is_some() {
                return Err(Error::Corrupt("duplicate item id"));
            }
        }
        self.groups.insert(gid, g);
        let mut touched: Vec<[u8; 16]> = stale_there.iter().map(|(o, _)| *o).collect();
        if stale_here {
            touched.push(gid);
        }
        touched.sort();
        touched.dedup();
        for t in touched {
            if self.groups.get(&t).is_some_and(|o| o.items.is_empty()) {
                self.groups.remove(&t);
                fs::remove_file(self.dir.join("groups").join(hex16(&t)))?;
            } else {
                self.write_group(&t)?;
            }
        }
        Ok(())
    }

    /// Whether a record's metadata opens under its group's keys at its version.
    fn record_opens(&self, gid: &[u8; 16], g: &Group, it: &ItemRec) -> bool {
        let Ok(ck) = self.class_key_for_meta(g.class) else { return false };
        let Ok(dk) = self.data_key(gid, g, ck.key()) else { return false };
        open(&dk, &aad_item(&self.user, g, gid, &it.id, it.version, Part::Meta), &it.meta).is_ok()
    }

    fn load_groups(&mut self) -> Result<(), Error> {
        self.groups.clear();
        self.by_item.clear();
        for entry in fs::read_dir(self.dir.join("groups"))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.len() != 32 || !name.bytes().all(|c| c.is_ascii_hexdigit()) {
                continue; // temp files and anything else that isn't ours
            }
            let bytes = read_capped(&entry.path(), GROUP_FILE_CAP)?;
            let (gid, g) = self.decode_group(&bytes)?;
            if hex16(&gid) != name {
                return Err(Error::Corrupt("group file name"));
            }
            let Some(g) = g else { continue }; // a class not unlocked
            self.insert_loaded_group(gid, g)?;
        }
        Ok(())
    }

    fn load_persona_groups(&mut self, target_persona: &str, expected_gids: &[[u8; 16]]) -> Result<(), Error> {
        let mut expected_set: HashSet<[u8; 16]> = expected_gids.iter().copied().collect();
        for gid in expected_gids {
            let path = self.dir.join("groups").join(hex16(gid));
            let bytes = read_capped(&path, GROUP_FILE_CAP)?;
            let (decoded_gid, g) = self.decode_group(&bytes)?;
            if decoded_gid != *gid {
                return Err(Error::Corrupt("group file name"));
            }
            let Some(g) = g else {
                return Err(Error::Locked);
            };
            if g.persona != target_persona {
                return Err(Error::Corrupt("persona group mismatch"));
            }
            self.insert_loaded_group(*gid, g)?;
        }
        for entry in fs::read_dir(self.dir.join("groups"))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.len() != 32 || !name.bytes().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let bytes = read_capped(&entry.path(), GROUP_FILE_CAP)?;
            let (gid, g) = match self.decode_group(&bytes) {
                Ok(v) => v,
                Err(Error::Unsealed) if !self.locked_personas.is_empty() => continue,
                Err(e) => return Err(e),
            };
            if hex16(&gid) != name {
                return Err(Error::Corrupt("group file name"));
            }
            if expected_set.remove(&gid) || self.groups.contains_key(&gid) {
                continue;
            }
            let Some(g) = g else { continue };
            if g.persona != target_persona {
                continue;
            }
            self.insert_loaded_group(gid, g)?;
        }
        Ok(())
    }

    /// Decode a group file. `Ok((gid, None))` if its class key isn't
    /// available (for a verify-each-use group, the master key is enough).
    fn decode_group(&self, bytes: &[u8]) -> Result<([u8; 16], Option<Group>), Error> {
        let mut r = Reader::new(bytes);
        if r.raw(8)? != GROUP_MAGIC {
            return Err(Error::Corrupt("group magic"));
        }
        let gid = r.array::<16>()?;
        let class = Class::from_u8(r.u8()?)?;
        let sealed_hdr = r.bytes(GROUP_HDR_CAP)?.to_vec();
        let ck = match self.class_key_for_meta(class) {
            Ok(k) => k,
            Err(Error::Locked) => return Ok((gid, None)),
            Err(e) => return Err(e),
        };
        let aad = aad_group(&self.user, &gid, class);
        let mut decrypted: Option<LockedBuf> = None;
        for (p_name, p_sec) in &self.persona_secrets {
            let wrap = effective_class_key(ck.key(), Some(p_sec))?;
            if let Ok(plain) = open(&wrap, &aad, &sealed_hdr) {
                let mut hr = Reader::new(plain.as_ref());
                if hr.str(caps::PERSONA).ok() == Some(p_name.as_str()) {
                    decrypted = Some(plain);
                    break;
                }
            }
        }
        let plain = match decrypted {
            Some(p) => p,
            None => {
                let p = open(ck.key(), &aad, &sealed_hdr)?;
                let mut hr = Reader::new(p.as_ref());
                let persona = hr.str(caps::PERSONA)?;
                if self.persona_secrets.contains_key(persona) {
                    return Err(Error::Unsealed);
                }
                p
            }
        };
        let mut hr = Reader::new(plain.as_ref());
        let persona = hr.str(caps::PERSONA)?.to_string();
        let recipient = Recipient::decode(&mut hr)?;
        hr.raw(KEY_LEN)?;
        hr.end()?;
        let n = r.u32()? as usize;
        if n > caps::ITEMS_PER_GROUP {
            return Err(Error::Corrupt("item count"));
        }
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            let id = ItemId(r.array::<16>()?);
            let version = r.u64()?;
            let meta = r.bytes(SEALED_CAP)?.to_vec();
            let value = r.bytes(SEALED_CAP)?.to_vec();
            items.push(ItemRec { id, version, meta, value });
        }
        r.end()?;
        Ok((gid, Some(Group { class, persona, recipient, sealed_hdr, items })))
    }

    fn write_group(&self, gid: &[u8; 16]) -> Result<(), Error> {
        let g = &self.groups[gid];
        let mut w = Writer::new();
        w.raw(GROUP_MAGIC);
        w.raw(gid);
        w.u8(g.class as u8);
        w.bytes(&g.sealed_hdr);
        w.u32(g.items.len() as u32);
        for it in &g.items {
            w.raw(&it.id.0);
            w.u64(it.version);
            w.bytes(&it.meta);
            w.bytes(&it.value);
        }
        write_atomic(&self.dir.join("groups").join(hex16(gid)), &w.buf)
    }

    fn find_group(&self, persona: &str, recipient: &Recipient, class: Class) -> Option<[u8; 16]> {
        self.groups
            .iter()
            .find(|(_, g)| g.persona == persona && &g.recipient == recipient && g.class == class)
            .map(|(k, _)| *k)
    }

    fn new_group(&mut self, persona: &str, recipient: &Recipient, class: Class) -> Result<[u8; 16], Error> {
        let mut gid = [0u8; 16];
        getrandom::getrandom(&mut gid).map_err(std::io::Error::other)?;
        let dk = LockedBuf::random(KEY_LEN)?;
        let mut w = Writer::new();
        w.str(persona);
        recipient.encode(&mut w);
        let mut plain = LockedBuf::zeroed(w.buf.len() + KEY_LEN)?;
        plain.as_mut()[..w.buf.len()].copy_from_slice(&w.buf);
        plain.as_mut()[w.buf.len()..].copy_from_slice(dk.as_ref());
        let ck = self.class_key_for_meta(class)?;
        let wrap = effective_class_key(ck.key(), self.persona_secrets.get(persona))?;
        let sealed_hdr = seal(&wrap, &aad_group(&self.user, &gid, class), plain.as_ref())?;
        drop(ck);
        self.groups.insert(
            gid,
            Group { class, persona: persona.into(), recipient: recipient.clone(), sealed_hdr, items: Vec::new() },
        );
        Ok(gid)
    }

    // ── items ────────────────────────────────────────────────────────────

    fn encode_meta(m: &ItemMeta) -> Vec<u8> {
        let mut w = Writer::new();
        w.u16(m.kind as u16);
        w.u8(m.provenance as u8);
        w.u64(m.created);
        w.u64(m.updated);
        w.str(&m.account);
        w.bytes(&m.scope);
        w.u32(m.flags);
        w.buf
    }

    fn decode_meta(g: &Group, id: ItemId, version: u64, plain: &[u8]) -> Result<ItemMeta, Error> {
        let mut r = Reader::new(plain);
        let kind = Kind::from_u16(r.u16()?)?;
        let provenance = Provenance::from_u8(r.u8()?)?;
        let created = r.u64()?;
        let updated = r.u64()?;
        let account = r.str(caps::ACCOUNT)?.to_string();
        let scope = r.bytes(caps::SCOPE)?.to_vec();
        let item_flags = r.u32()?;
        if item_flags & !flags::ALL != 0 {
            return Err(Error::Corrupt("unknown flags"));
        }
        r.end()?;
        Ok(ItemMeta {
            id,
            version,
            persona: g.persona.clone(),
            recipient: g.recipient.clone(),
            class: g.class,
            kind,
            provenance,
            account,
            scope,
            created,
            updated,
            flags: item_flags,
        })
    }

    /// Store a new item. Classes other than after-first-unlock need the
    /// store unlocked.
    pub fn add(&mut self, n: NewItem<'_>) -> Result<ItemMeta, Error> {
        if !valid_persona(n.persona) {
            return Err(Error::BadInput("persona"));
        }
        if n.account.len() > caps::ACCOUNT || n.scope.len() > caps::SCOPE || n.value.len() > caps::VALUE {
            return Err(Error::BadInput("field too long"));
        }
        if n.class != Class::AfterFirstUnlock && self.master.is_none() {
            return Err(Error::Locked);
        }
        if self.afu.is_none() || self.locked_personas.contains_key(n.persona) {
            return Err(Error::Locked);
        }
        let gid = match self.find_group(n.persona, &n.recipient, n.class) {
            Some(g) => g,
            None => self.new_group(n.persona, &n.recipient, n.class)?,
        };
        if self.groups[&gid].items.len() >= caps::ITEMS_PER_GROUP {
            return Err(Error::Full);
        }
        let t = now();
        let id = ItemId::random();
        let meta = ItemMeta {
            id,
            version: 1,
            persona: n.persona.into(),
            recipient: n.recipient.clone(),
            class: n.class,
            kind: n.kind,
            provenance: n.provenance,
            account: n.account.into(),
            scope: n.scope.to_vec(),
            created: t,
            updated: t,
            flags: 0,
        };
        let rec = self.seal_item(&gid, &meta, n.value)?;
        self.groups.get_mut(&gid).unwrap().items.push(rec);
        self.by_item.insert(id, gid);
        if let Err(e) = self.write_group(&gid) {
            // Keep memory and disk in step: undo the insert.
            let g = self.groups.get_mut(&gid).unwrap();
            g.items.retain(|r| r.id != id);
            self.by_item.remove(&id);
            if g.items.is_empty() {
                self.groups.remove(&gid);
            }
            return Err(e);
        }
        Ok(meta)
    }

    fn seal_item(&self, gid: &[u8; 16], meta: &ItemMeta, value: &[u8]) -> Result<ItemRec, Error> {
        let g = &self.groups[gid];
        let ck = self.class_key_for_meta(g.class)?;
        let dk = self.data_key(gid, g, ck.key())?;
        let m = seal(&dk, &aad_item(&self.user, g, gid, &meta.id, meta.version, Part::Meta), &Self::encode_meta(meta))?;
        let v = seal(&dk, &aad_item(&self.user, g, gid, &meta.id, meta.version, Part::Value), value)?;
        Ok(ItemRec { id: meta.id, version: meta.version, meta: m, value: v })
    }

    /// Resolve an id for a verified asker. Missing, wrong persona and wrong
    /// recipient are all `Denied`: an asker learns nothing about items that
    /// aren't its own.
    fn locate(&self, id: &ItemId, who: &Access<'_>) -> Result<([u8; 16], usize), Error> {
        if self.locked_personas.contains_key(who.persona) {
            return Err(Error::Locked);
        }
        let gid = *self.by_item.get(id).ok_or(Error::Denied)?;
        let g = &self.groups[&gid];
        if g.persona != who.persona || &g.recipient != who.recipient {
            return Err(Error::Denied);
        }
        let idx = g.items.iter().position(|r| r.id == *id).ok_or(Error::Denied)?;
        Ok((gid, idx))
    }

    fn meta_of(&self, gid: &[u8; 16], idx: usize, dk: &LockedBuf) -> Result<ItemMeta, Error> {
        let g = &self.groups[gid];
        let it = &g.items[idx];
        let plain = open(dk, &aad_item(&self.user, g, gid, &it.id, it.version, Part::Meta), &it.meta)?;
        Self::decode_meta(g, it.id, it.version, plain.as_ref())
    }

    /// The item's metadata, no value.
    pub fn meta(&self, id: &ItemId, who: &Access<'_>) -> Result<ItemMeta, Error> {
        let (gid, idx) = self.locate(id, who)?;
        let g = &self.groups[&gid];
        let ck = self.class_key_for_meta(g.class)?;
        let dk = self.data_key(&gid, g, ck.key())?;
        self.meta_of(&gid, idx, &dk)
    }

    /// Release an item's value to its verified recipient. Verify-each-use
    /// items need a fresh [`UserVerified`]. The value is in locked memory;
    /// drop it as soon as it has been used.
    pub fn release(
        &self,
        id: &ItemId,
        who: &Access<'_>,
        verified: Option<UserVerified>,
    ) -> Result<(ItemMeta, LockedBuf), Error> {
        let (gid, idx) = self.locate(id, who)?;
        let g = &self.groups[&gid];
        let ck = self.class_key(g.class, verified)?;
        let dk = self.data_key(&gid, g, ck.key())?;
        let meta = self.meta_of(&gid, idx, &dk)?;
        let it = &g.items[idx];
        let value = open(&dk, &aad_item(&self.user, g, &gid, &it.id, it.version, Part::Value), &it.value)?;
        Ok((meta, value))
    }

    /// The personas holding any group for `recipient`. Group headers carry
    /// the persona in the clear, so this works while the store is locked.
    pub fn personas_for(&self, recipient: &Recipient) -> Vec<String> {
        let mut out: Vec<String> = self.groups.values().filter(|g| &g.recipient == recipient).map(|g| g.persona.clone()).collect();
        out.sort();
        out.dedup();
        out
    }

    /// Find an S/MIME fingerprint across this user's personas and old
    /// publishers. The caller authorizes enrollment before using this.
    pub fn has_smime_key(&self, kind: Kind, fingerprint: &[u8; 32]) -> Result<bool, Error> {
        for (id, group) in &self.groups {
            let same_purpose = matches!(
                (kind, &group.recipient),
                (Kind::SmimeRsaKey, Recipient::Smime { .. })
                    | (Kind::SmimeLegacyRsaKey, Recipient::SmimeLegacy { .. })
            );
            if !same_purpose {
                continue;
            }
            let class = self.class_key_for_meta(group.class)?;
            let key = self.data_key(id, group, class.key())?;
            for index in 0..group.items.len() {
                let item = self.meta_of(id, index, &key)?;
                if item.kind == kind && item.scope.starts_with(fingerprint) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Items for one recipient, metadata only.
    pub fn list(&self, who: &Access<'_>) -> Result<Vec<ItemMeta>, Error> {
        if self.locked_personas.contains_key(who.persona) {
            return Err(Error::Locked);
        }
        let mut out = Vec::new();
        for (gid, g) in &self.groups {
            if g.persona != who.persona || &g.recipient != who.recipient {
                continue;
            }
            let ck = self.class_key_for_meta(g.class)?;
            let dk = self.data_key(gid, g, ck.key())?;
            for idx in 0..g.items.len() {
                out.push(self.meta_of(gid, idx, &dk)?);
            }
        }
        out.sort_by_key(|m| (m.created, m.id));
        Ok(out)
    }

    /// Replace an item's value (and optionally its account). The version
    /// goes up, so an old sealed record can't be replayed in its place.
    pub fn update(&mut self, id: &ItemId, who: &Access<'_>, value: &[u8], account: Option<&str>) -> Result<ItemMeta, Error> {
        if value.len() > caps::VALUE || account.is_some_and(|a| a.len() > caps::ACCOUNT) {
            return Err(Error::BadInput("field too long"));
        }
        let (gid, idx) = self.locate(id, who)?;
        let class = self.groups[&gid].class;
        if class != Class::AfterFirstUnlock && self.master.is_none() {
            return Err(Error::Locked);
        }
        let mut meta = self.meta(id, who)?;
        meta.version += 1;
        meta.updated = now();
        if let Some(a) = account {
            meta.account = a.into();
        }
        let rec = self.seal_item(&gid, &meta, value)?;
        let old = std::mem::replace(&mut self.groups.get_mut(&gid).unwrap().items[idx], rec);
        if let Err(e) = self.write_group(&gid) {
            self.groups.get_mut(&gid).unwrap().items[idx] = old;
            return Err(e);
        }
        Ok(meta)
    }

    /// Set or clear flag bits. Same version rule as [`Store::update`]: the
    /// value is re-sealed under the new version.
    pub fn set_flags(&mut self, id: &ItemId, who: &Access<'_>, set: u32, clear: u32) -> Result<ItemMeta, Error> {
        if (set | clear) & !flags::ALL != 0 {
            return Err(Error::BadInput("flags"));
        }
        let (gid, idx) = self.locate(id, who)?;
        let class = self.groups[&gid].class;
        if class != Class::AfterFirstUnlock && self.master.is_none() {
            return Err(Error::Locked);
        }
        let verified = (class == Class::VerifyEachUse).then(UserVerified::vouched_by_vestibulum);
        let (mut meta, value) = self.release(id, who, verified)?;
        meta.version += 1;
        meta.updated = now();
        meta.flags = (meta.flags | set) & !clear;
        let rec = self.seal_item(&gid, &meta, value.as_ref())?;
        drop(value);
        let old = std::mem::replace(&mut self.groups.get_mut(&gid).unwrap().items[idx], rec);
        if let Err(e) = self.write_group(&gid) {
            self.groups.get_mut(&gid).unwrap().items[idx] = old;
            return Err(e);
        }
        Ok(meta)
    }

    /// Replace an item's scope (the profile's narrowing, opaque here). Same
    /// version rule as [`Store::update`].
    pub fn set_scope(&mut self, id: &ItemId, who: &Access<'_>, scope: &[u8]) -> Result<ItemMeta, Error> {
        if scope.len() > caps::SCOPE {
            return Err(Error::BadInput("field too long"));
        }
        let (gid, idx) = self.locate(id, who)?;
        let class = self.groups[&gid].class;
        if class != Class::AfterFirstUnlock && self.master.is_none() {
            return Err(Error::Locked);
        }
        let verified = (class == Class::VerifyEachUse).then(UserVerified::vouched_by_vestibulum);
        let (mut meta, value) = self.release(id, who, verified)?;
        meta.version += 1;
        meta.updated = now();
        meta.scope = scope.to_vec();
        let rec = self.seal_item(&gid, &meta, value.as_ref())?;
        drop(value);
        let old = std::mem::replace(&mut self.groups.get_mut(&gid).unwrap().items[idx], rec);
        if let Err(e) = self.write_group(&gid) {
            self.groups.get_mut(&gid).unwrap().items[idx] = old;
            return Err(e);
        }
        Ok(meta)
    }

    /// Move an item to another recipient of its persona, with a new scope,
    /// keeping its id: sealed again under the target group at the next
    /// version and written there first, then dropped from the old group. A
    /// crash between the two leaves the id in both groups, and loading keeps
    /// only the higher version ([`Store::insert_loaded_group`]), so the item
    /// is in exactly one group. Its kind, class, account, value and creation
    /// time go with it. Verify-each-use items move without a fresh
    /// verification here: the caller (Arca's own Passwords ops) asks the
    /// person first.
    pub fn rehome(&mut self, id: &ItemId, who: &Access<'_>, to: &Recipient, scope: &[u8]) -> Result<ItemMeta, Error> {
        self.rehome_with(id, who, to, scope, None, None)
    }

    /// [`Store::rehome`] that also sets the account and the value, in the
    /// same sealing, so no state has one without the other.
    pub fn rehome_with(&mut self, id: &ItemId, who: &Access<'_>, to: &Recipient, scope: &[u8], account: Option<&str>, value: Option<&[u8]>) -> Result<ItemMeta, Error> {
        if scope.len() > caps::SCOPE || account.is_some_and(|a| a.len() > caps::ACCOUNT) || value.is_some_and(|v| v.len() > caps::VALUE) {
            return Err(Error::BadInput("field too long"));
        }
        let (from, _) = self.locate(id, who)?;
        if self.master.is_none() {
            return Err(Error::Locked);
        }
        let class = self.groups[&from].class;
        if to == who.recipient {
            return Err(Error::BadInput("same recipient"));
        }
        let verified = (class == Class::VerifyEachUse).then(UserVerified::vouched_by_vestibulum);
        let (mut meta, old) = self.release(id, who, verified)?;
        let value = match value {
            Some(v) => LockedBuf::from_slice(v)?,
            None => old,
        };
        meta.version += 1;
        meta.updated = now();
        meta.recipient = to.clone();
        meta.scope = scope.to_vec();
        if let Some(a) = account {
            meta.account = a.into();
        }
        let (target, made) = match self.find_group(who.persona, to, class) {
            Some(g) => (g, false),
            None => (self.new_group(who.persona, to, class)?, true),
        };
        if self.groups[&target].items.len() >= caps::ITEMS_PER_GROUP {
            return Err(Error::Full);
        }
        let rec = match self.seal_item(&target, &meta, value.as_ref()) {
            Ok(r) => r,
            Err(e) => {
                if made {
                    self.groups.remove(&target);
                }
                return Err(e);
            }
        };
        drop(value);
        self.groups.get_mut(&target).unwrap().items.push(rec);
        if let Err(e) = self.write_group(&target) {
            let t = self.groups.get_mut(&target).unwrap();
            t.items.retain(|r| r.id != *id);
            if made && t.items.is_empty() {
                self.groups.remove(&target);
            }
            return Err(e);
        }
        // The new sealing is on disk: from here the move has happened.
        self.by_item.insert(*id, target);
        let g = self.groups.get_mut(&from).unwrap();
        g.items.retain(|r| r.id != *id);
        if g.items.is_empty() {
            self.groups.remove(&from);
            fs::remove_file(self.dir.join("groups").join(hex16(&from)))?;
            File::open(self.dir.join("groups"))?.sync_all()?;
        } else {
            self.write_group(&from)?;
        }
        Ok(meta)
    }

    /// Every item of `persona` for which `want(recipient)` holds, metadata
    /// only, for Arca's own Passwords ops. Needs the persona unlocked; a
    /// group whose class key isn't in memory is left out.
    pub fn list_persona(&self, persona: &str, want: &dyn Fn(&Recipient) -> bool) -> Result<Vec<ItemMeta>, Error> {
        if self.locked_personas.contains_key(persona) || self.afu.is_none() {
            return Err(Error::Locked);
        }
        let mut out = Vec::new();
        for (gid, g) in &self.groups {
            if g.persona != persona || !want(&g.recipient) {
                continue;
            }
            let Ok(ck) = self.class_key_for_meta(g.class) else { continue };
            let dk = self.data_key(gid, g, ck.key())?;
            for idx in 0..g.items.len() {
                out.push(self.meta_of(gid, idx, &dk)?);
            }
        }
        out.sort_by_key(|m| (m.created, m.id));
        Ok(out)
    }

    /// Delete one item.
    pub fn delete(&mut self, id: &ItemId, who: &Access<'_>) -> Result<(), Error> {
        let (gid, idx) = self.locate(id, who)?;
        let class = self.groups[&gid].class;
        if class != Class::AfterFirstUnlock && self.master.is_none() {
            return Err(Error::Locked);
        }
        let g = self.groups.get_mut(&gid).unwrap();
        let old = g.items.remove(idx);
        self.by_item.remove(id);
        if g.items.is_empty() {
            self.groups.remove(&gid);
            fs::remove_file(self.dir.join("groups").join(hex16(&gid)))?;
            File::open(self.dir.join("groups"))?.sync_all()?;
            return Ok(());
        }
        if let Err(e) = self.write_group(&gid) {
            self.groups.get_mut(&gid).unwrap().items.insert(idx, old);
            self.by_item.insert(*id, gid);
            return Err(e);
        }
        Ok(())
    }

    /// "Forget this recipient": destroy its groups, and with them their
    /// data keys, in every class (arca.md §6.1, §8.6). Needs the store
    /// unlocked, so that groups of every class are known.
    pub fn forget(&mut self, who: &Access<'_>) -> Result<usize, Error> {
        if self.master.is_none() || self.locked_personas.contains_key(who.persona) {
            return Err(Error::Locked);
        }
        let gids: Vec<[u8; 16]> = self
            .groups
            .iter()
            .filter(|(_, g)| g.persona == who.persona && &g.recipient == who.recipient)
            .map(|(k, _)| *k)
            .collect();
        let mut n = 0;
        for gid in &gids {
            let g = self.groups.remove(gid).unwrap();
            n += g.items.len();
            for it in &g.items {
                self.by_item.remove(&it.id);
            }
            fs::remove_file(self.dir.join("groups").join(hex16(gid)))?;
        }
        File::open(self.dir.join("groups"))?.sync_all()?;
        Ok(n)
    }

    /// A removed persona (personas.md §4.1, tessera-encryption.md §9):
    /// destroy every group of `persona`, for every recipient and class, and
    /// with them their data keys. Needs the store unlocked, so that groups
    /// of every class are known. The number of items destroyed.
    pub fn forget_persona(&mut self, persona: &str) -> Result<usize, Error> {
        if self.master.is_none() || self.locked_personas.contains_key(persona) {
            return Err(Error::Locked);
        }
        let gids: Vec<[u8; 16]> =
            self.groups.iter().filter(|(_, g)| g.persona == persona).map(|(k, _)| *k).collect();
        let mut n = 0;
        for gid in &gids {
            let g = self.groups.remove(gid).unwrap();
            n += g.items.len();
            for it in &g.items {
                self.by_item.remove(&it.id);
            }
            fs::remove_file(self.dir.join("groups").join(hex16(gid)))?;
        }
        File::open(self.dir.join("groups"))?.sync_all()?;
        self.persona_secrets.remove(persona);
        Ok(n)
    }

    /// Every (persona, recipient) with items, for the trusted UI. Needs the
    /// store unlocked.
    pub fn recipients(&self) -> Result<Vec<(String, Recipient)>, Error> {
        if self.master.is_none() {
            return Err(Error::Locked);
        }
        let mut v: Vec<(String, Recipient)> =
            self.groups.values().map(|g| (g.persona.clone(), g.recipient.clone())).collect();
        v.sort();
        v.dedup();
        Ok(v)
    }
}

/// A class key: resident (borrowed) or unwrapped for one use (dropped and
/// zeroized when the borrow ends).
enum ClassKey<'a> {
    Resident(&'a LockedBuf),
    Transient(LockedBuf),
}

impl ClassKey<'_> {
    fn key(&self) -> &LockedBuf {
        match self {
            ClassKey::Resident(k) => k,
            ClassKey::Transient(k) => k,
        }
    }
}
