//! First-boot restore from a backup disk, arcad's half (backup.md §15.7,
//! steps 2 to 6): what setup hands arcad, what arcad holds, and what the
//! first account gets from it.

use std::time::{Duration, Instant};

use super::*;
use crate::horreum::{self, Envelope};
use crate::proto::rs_op;
use crate::volume::{encode_copy_scope, encode_scope, LoadInfo, RECIPIENT, VALUE_LEN};

/// A restore not ended in this long is dropped.
pub const RESTORE_MAX_AGE: Duration = Duration::from_secs(30 * 60);
/// Written at the first V_CREATE, in arcad's own directory: once an account
/// was made here, no restore is ever begun again.
pub const CREATED_MARK: &str = "first-account-made";
/// The persona whose items hold the disk's own key (as for a stick).
const PERSONAL: &str = "personal";

/// What a running restore holds, all in locked memory.
pub struct HeldRestore {
    recovery: RootKey,
    disk: [u8; 16],
    disk_key_id: [u8; 16],
    disk_key: LockedBuf,
    envelopes: Vec<Envelope>,
    /// The store copy (RS_STORE): the parts so far, then the copy.
    store_parts: Vec<u8>,
    store: Option<horreum::StoreCopy>,
    began: Instant,
}

/// The scope of a persona's folder key restored from a backup disk and not
/// yet bound to a volume: `key_id | key uuid | group | "restored"` (48
/// bytes, a length no other volume key item has).
pub const RESTORED_SCOPE_LEN: usize = 48;
const RESTORED_TAG: &[u8; 8] = b"restored";

pub fn encode_restored_scope(key_id: &[u8; 16], key_uuid: &[u8; 16], group: u64) -> [u8; RESTORED_SCOPE_LEN] {
    let mut s = [0u8; RESTORED_SCOPE_LEN];
    s[..40].copy_from_slice(&encode_scope(key_id, key_uuid, group));
    s[40..].copy_from_slice(RESTORED_TAG);
    s
}

pub fn decode_restored_scope(s: &[u8]) -> Option<([u8; 16], [u8; 16], u64)> {
    if s.len() != RESTORED_SCOPE_LEN || &s[40..] != RESTORED_TAG {
        return None;
    }
    crate::volume::decode_scope(&s[..40]).filter(|&(_, _, g)| g != 0)
}

/// A store copy's files (backup.md §15.13): `header` as given (the
/// store's backup header, no root wrap), then each `groups/<hex>` of the
/// store directory as written, regular files only, never through a link,
/// within the copy's caps. Anything else there (temporaries, the TPM's
/// files) stays behind.
pub fn read_store_dir(dir: &std::path::Path, header: Vec<u8>) -> Result<Vec<(String, Vec<u8>)>, Error> {
    use std::io::Read;
    let read = |p: &std::path::Path| -> Result<Vec<u8>, Error> {
        let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p)?;
        if !f.metadata()?.is_file() {
            return Err(Error::Corrupt("not a file"));
        }
        let mut b = Vec::new();
        f.take(horreum::STORE_MAX as u64 + 1).read_to_end(&mut b)?;
        if b.len() > horreum::STORE_MAX {
            return Err(Error::BadInput("the store is too large to copy"));
        }
        Ok(b)
    };
    let mut files = vec![("header".to_string(), header)];
    let mut total = files[0].1.len();
    let mut names: Vec<String> = Vec::new();
    for e in std::fs::read_dir(dir.join("groups"))? {
        let e = e?;
        let Some(n) = e.file_name().to_str().map(|n| format!("groups/{n}")) else { continue };
        if horreum::store_file_name_ok(&n) {
            names.push(n);
        }
    }
    names.sort();
    if names.len() + 1 > horreum::STORE_FILES_MAX {
        return Err(Error::BadInput("the store has too many files to copy"));
    }
    for n in names {
        let b = read(&dir.join(&n))?;
        total += b.len();
        if total > horreum::STORE_MAX {
            return Err(Error::BadInput("the store is too large to copy"));
        }
        files.push((n, b));
    }
    Ok(files)
}

/// A store copy's files written into a new store directory `dir`: 0700
/// directories, each file new (O_EXCL), 0600 and synced, then the
/// directories synced. Names are the copy's, checked when it was opened.
fn write_store_dir(dir: &std::path::Path, files: &[(String, Vec<u8>)]) -> Result<(), Error> {
    if let Some(p) = dir.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(p)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    std::fs::DirBuilder::new().mode(0o700).create(dir.join("groups"))?;
    for (n, b) in files {
        if !horreum::store_file_name_ok(n) {
            return Err(Error::Corrupt("store file name"));
        }
        let mut f = OpenOptions::new().create_new(true).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(dir.join(n))?;
        f.write_all(b)?;
        f.sync_all()?;
    }
    File::open(dir.join("groups"))?.sync_all()?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl State {
    /// Whether any account was ever made by this arcad: a store exists, or
    /// the mark the first V_CREATE leaves.
    /// Anything that can't be read counts as an account: never "can't
    /// tell" as empty.
    fn any_account(&self) -> bool {
        if !self.stores.is_empty() {
            return true;
        }
        match std::fs::symlink_metadata(self.dir.join(CREATED_MARK)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return true,
        }
        match std::fs::read_dir(self.dir.join("users")) {
            Ok(mut d) => d.next().is_some(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    /// The one-way mark: made once (O_EXCL), then the directory synced.
    fn mark_created(&self) -> Result<(), Error> {
        match OpenOptions::new().create_new(true).write(true).mode(0o600).open(self.dir.join(CREATED_MARK)) {
            Ok(f) => f.sync_all()?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    fn restore_live(&mut self) -> Option<&mut HeldRestore> {
        if self.restore.as_ref().is_some_and(|r| r.began.elapsed() > RESTORE_MAX_AGE) {
            self.end_restore();
        }
        self.restore.as_mut()
    }

    fn end_restore(&mut self) {
        if let Some(r) = self.restore.take() {
            if let Some(ring) = self.keyring.as_mut() {
                let _ = ring.drop_key(&r.disk_key_id);
            }
            // The keys are LockedBuf and RootKey: zeroed when dropped.
            drop(r);
        }
    }

    /// RS_BEGIN, RS_ENVELOPE, RS_END: from root only (the label for uid 0).
    pub(super) fn restore_op(&mut self, op: u16, body: &[u8]) -> Reply {
        let mut r = Reader::new(body);
        match op {
            rs_op::RS_BEGIN => {
                if self.restore_live().is_some() || self.any_account() {
                    return reply(status::DENIED);
                }
                let (Ok(rec), Ok(disk), Ok(key_id), Ok(n)) = (r.raw(32), r.array::<16>(), r.array::<16>(), r.u8()) else { return malformed() };
                if !(1..=8).contains(&n) {
                    return malformed();
                }
                let mut slots = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let Ok(s) = r.raw(horreum::SLOT_LEN) else { return malformed() };
                    slots.push(s);
                }
                if r.end().is_err() {
                    return malformed();
                }
                let recovery = tri!(RootKey::from_bytes(rec));
                // Only a slot the typed key opens; any other is someone
                // else's on a shared disk, or not a type 4 slot at all.
                let Some(vk) = slots.iter().find_map(|s| horreum::open_vk_slot(s, &disk, &key_id, &recovery).ok()) else {
                    return reply(status::WRONG_ROOT);
                };
                let Some(ring) = self.keyring.as_mut() else { return reply(status::INTERNAL) };
                let info = LoadInfo { key_id, uuid: disk, group: 0, high_water: 0, owner_uid: 0, owner_label: "restore".into(), older_read_only: false, restored: false };
                let Ok(key) = <&[u8; 32]>::try_from(vk.as_ref()) else { return reply(status::INTERNAL) };
                match ring.load(&info, key) {
                    Ok(()) => {}
                    Err(e) if e == libc::EEXIST => {}
                    Err(_) => return reply(status::INTERNAL),
                }
                self.restore = Some(HeldRestore { recovery, disk, disk_key_id: key_id, disk_key: vk, envelopes: Vec::new(), store_parts: Vec::new(), store: None, began: Instant::now() });
                ok(Vec::new())
            }
            rs_op::RS_ENVELOPE => {
                let (Ok(disk), Ok(group), Ok(bytes)) = (r.array::<16>(), r.u64(), r.bytes(horreum::ENVELOPE_MAX)) else { return malformed() };
                if r.end().is_err() {
                    return malformed();
                }
                let Some(held) = self.restore_live() else { return reply(status::DENIED) };
                if disk != held.disk {
                    return reply(status::DENIED);
                }
                if held.envelopes.len() >= rs_op::MAX_ENVELOPES {
                    return reply(status::FULL);
                }
                let e = match horreum::open_envelope(bytes, &disk, group, &held.recovery) {
                    Ok(e) => e,
                    Err(Error::Unsealed) => return reply(status::WRONG_ROOT),
                    Err(_) => return malformed(),
                };
                // One person per restore, one envelope per persona.
                if held.envelopes.first().is_some_and(|f| f.user != e.user) || held.envelopes.iter().any(|h| h.persona == e.persona || h.group == e.group) {
                    return reply(status::DENIED);
                }
                let mut w = Writer::new();
                w.str(&e.user);
                w.str(&e.persona);
                held.envelopes.push(e);
                ok(w.buf)
            }
            rs_op::RS_STORE => {
                use crate::proto::volume_op::STORE_PART;
                let (Ok(total), Ok(offset), Ok(part)) = (r.u32(), r.u32(), r.bytes(STORE_PART)) else { return malformed() };
                if r.end().is_err() || total as usize > horreum::STORE_MAX {
                    return malformed();
                }
                let Some(held) = self.restore_live() else { return reply(status::DENIED) };
                let Some(user) = held.envelopes.first().map(|e| e.user.clone()) else { return reply(status::DENIED) };
                if offset == 0 {
                    held.store_parts = Vec::new();
                    held.store = None;
                }
                if held.store.is_some() || offset as usize != held.store_parts.len() || held.store_parts.len() + part.len() > total as usize {
                    return malformed();
                }
                held.store_parts.extend_from_slice(part);
                if held.store_parts.len() < total as usize {
                    return ok(vec![0]);
                }
                let bytes = std::mem::take(&mut held.store_parts);
                let k = tri!(horreum::backup_auth(&held.recovery));
                let c = match horreum::open_store_copy(&bytes, &held.disk, k.as_ref()) {
                    Ok(c) => c,
                    Err(Error::Unsealed) => return reply(status::WRONG_ROOT),
                    Err(_) => return malformed(),
                };
                if c.user != user {
                    return reply(status::DENIED);
                }
                let mut w = Writer::new();
                w.u8(1);
                w.u64(c.made_ns);
                w.u32(c.sealed_personas.len() as u32);
                for p in &c.sealed_personas {
                    w.str(p);
                }
                held.store = Some(c);
                ok(w.buf)
            }
            rs_op::RS_END => {
                if r.end().is_err() {
                    return malformed();
                }
                self.end_restore();
                ok(Vec::new())
            }
            _ => reply(status::DENIED),
        }
    }

    /// Before V_CREATE: with a restore held, only its person, only with
    /// the same recovery key.
    pub(super) fn restore_allows_create(&mut self, user: &str, recovery: Option<&RootKey>) -> bool {
        let Some(held) = self.restore_live() else { return true };
        let Some(first) = held.envelopes.first() else { return false };
        first.user == user && recovery.is_some_and(|r| same(r.as_bytes(), held.recovery.as_bytes()))
    }

    /// V_CREATE's store for `user`: with a restore holding a store copy,
    /// that copy written into `dir` and opened with the held recovery key,
    /// its master key now wrapped under `root` (backup.md §15.13); else a
    /// new store. The bool: it came from a copy.
    pub(super) fn make_store(&mut self, dir: &std::path::Path, user: &str, root: &RootKey, recovery: Option<&RootKey>, tpm: bool, rec_pub: Option<[u8; 32]>) -> Result<(Store, bool), Error> {
        let copy = self.restore_live().and_then(|h| h.store.as_ref().map(|c| (c.files.clone(), RootKey::from_bytes(h.recovery.as_bytes()))));
        let Some((files, rec)) = copy else {
            return Ok((Store::create_with_options(dir, user, root, recovery, tpm, rec_pub)?, false));
        };
        let rec = rec?;
        let r = (|| {
            write_store_dir(dir, &files)?;
            let mut s = Store::open(dir, user)?;
            s.recover_root_with_personas(&rec, root, tpm, rec_pub, &HashMap::new())?;
            Ok(s)
        })();
        match r {
            Ok(s) => Ok((s, true)),
            Err(e) => {
                let _ = std::fs::remove_dir_all(dir);
                Err(e)
            }
        }
    }

    /// After V_CREATE made `user`'s store: what a restore holds becomes
    /// the person's (§15.7 step 5), then the mark that ends restores for
    /// good. If the import fails, the new store goes again, with no mark,
    /// so setup can begin the restore again.
    pub(super) fn after_create(&mut self, user: &str) -> Result<(), Error> {
        if let Err(e) = self.save_kdf(user) {
            self.stores.remove(user);
            let _ = std::fs::remove_dir_all(self.user_dir(user));
            return Err(e);
        }
        if let Some(held) = self.restore.take() {
            let r = self.import_restore(user, &held);
            self.restore = Some(held);
            self.end_restore();
            if let Err(e) = r {
                self.stores.remove(user);
                let _ = std::fs::remove_dir_all(self.user_dir(user));
                return Err(e);
            }
        }
        self.mark_created()
    }

    fn import_restore(&mut self, user: &str, held: &HeldRestore) -> Result<(), Error> {
        let me = Recipient::service(RECIPIENT)?;
        for e in &held.envelopes {
            self.ensure_persona_secret(user, &e.persona)?;
        }
        let store = self.stores.get_mut(user).ok_or(Error::Locked)?;
        // The disk's own key, in Personal, so the disk opens here.
        let mut dk = LockedBuf::zeroed(VALUE_LEN)?;
        dk.as_mut()[..32].copy_from_slice(held.disk_key.as_ref());
        store.add(NewItem {
            persona: PERSONAL,
            recipient: me.clone(),
            class: Class::AfterFirstUnlock,
            kind: Kind::VolumeKey,
            provenance: Provenance::ArcaGenerated,
            account: "Backup disk",
            scope: &encode_scope(&held.disk_key_id, &held.disk, 0),
            value: dk.as_ref(),
        })?;
        for e in &held.envelopes {
            let mut v = LockedBuf::zeroed(VALUE_LEN)?;
            v.as_mut()[..32].copy_from_slice(e.key.as_ref());
            let account = format!("{} folders (restored)", if e.persona == PERSONAL { "Personal" } else { &e.persona });
            store.add(NewItem {
                persona: &e.persona,
                recipient: me.clone(),
                class: Class::AfterFirstUnlock,
                kind: Kind::VolumeKey,
                provenance: Provenance::ArcaGenerated,
                account: &account,
                scope: &encode_restored_scope(&e.key_id, &e.key_uuid, e.group),
                value: v.as_ref(),
            })?;
            // This disk is already the persona's backup disk here: the
            // copy GK_ADOPT would make.
            let mut copy_id = [0u8; 16];
            getrandom::getrandom(&mut copy_id).map_err(std::io::Error::other)?;
            store.add(NewItem {
                persona: &e.persona,
                recipient: me.clone(),
                class: Class::AfterFirstUnlock,
                kind: Kind::VolumeKey,
                provenance: Provenance::ArcaGenerated,
                account: &format!("{account} (backup disk)"),
                scope: &encode_copy_scope(&copy_id, &held.disk, e.group, &e.key_uuid),
                value: v.as_ref(),
            })?;
        }
        Ok(())
    }
}
