//! What a backup disk carries so a new machine can restore from it with the
//! person's recovery key (backup.md §15, review §15.4).
//!
//! Every blob is sealed to the recovery public key (X25519 to an ephemeral
//! key, then XChaCha20-Poly1305 under a key from HKDF with the blob's own
//! info) AND carries an HMAC-SHA256 under a key derived from `K_auth`, the
//! backup authentication key every store keeps from its recovery key. The
//! seal keeps the secret; the MAC proves the store wrote it, since anyone
//! with the public key could seal. An opener checks the MAC before it does
//! anything else with the blob.
//!
//! Envelope (`.horreum/<group>.key`), version 1:
//! `"HORRENV1"` | disk uuid 16 | group u64 | ephemeral public key 32 |
//! nonce 24 | ciphertext (u32 length, then bytes) | tag 16 | mac 32.
//! The AEAD's associated data names the purpose, the version, the disk,
//! the group, the recovery key's fingerprint and the ephemeral key; the
//! plaintext names the user, the persona, the group key's id, the key uuid
//! its blobs use, then the group key K_p itself. The MAC covers every byte
//! before it.

use std::io;

use arca_store::codec::{Reader, Writer};
use arca_store::model::{caps, valid_persona, valid_user};
use arca_store::secret::LockedBuf;
use arca_store::{Error, RootKey};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};
use zeroize::Zeroizing;

pub const ENVELOPE_MAGIC: &[u8; 8] = b"HORRENV1";
/// The largest envelope: its fixed fields and the largest plaintext.
pub const ENVELOPE_MAX: usize = 8 + 16 + 8 + 32 + 24 + 4 + PLAIN_MAX + 16 + 32;
const PLAIN_MAX: usize = 4 + caps::USER + 4 + caps::PERSONA + 16 + 16 + 32;
const MAC_LEN: usize = 32;

/// `K_auth = HKDF(recovery, "atrium-horreum-backup-auth-v1")`.
pub fn backup_auth(recovery: &RootKey) -> Result<LockedBuf, Error> {
    let hk = Hkdf::<Sha256>::new(None, recovery.as_bytes());
    let mut k = LockedBuf::zeroed(32)?;
    hk.expand(b"atrium-horreum-backup-auth-v1", k.as_mut()).map_err(|_| Error::Corrupt("hkdf"))?;
    Ok(k)
}

/// The recovery public key's fingerprint, as blobs name it.
pub fn fingerprint(rec_pub: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"atrium recovery public key\0");
    h.update(rec_pub);
    h.finalize().into()
}

/// A backup disk's folder names' MAC (backup.md §15.12): HMAC-SHA256
/// under HKDF(K_auth, `atrium-horreum-names-mac-v1`) of the purpose,
/// version 1, the disk, the group and the names.
pub fn names_mac(k_auth: &[u8], disk: &[u8; 16], group: u64, names: &str) -> Result<[u8; MAC_LEN], Error> {
    let hk = Hkdf::<Sha256>::new(None, k_auth);
    let mut k = Zeroizing::new([0u8; 32]);
    hk.expand(b"atrium-horreum-names-mac-v1", &mut *k).map_err(|_| Error::Corrupt("hkdf"))?;
    let mut w = Writer::new();
    w.str("atrium/horreum/names");
    w.u8(1);
    w.raw(disk);
    w.u64(group);
    w.str(names);
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&*k).map_err(|_| Error::Corrupt("mac key"))?;
    m.update(&w.buf);
    Ok(m.finalize().into_bytes().into())
}

pub const STORE_MAGIC: &[u8; 8] = b"HORRSTO1";
/// The most bytes a store copy holds in all (backup.md §15.13).
pub const STORE_MAX: usize = 16 << 20;
/// The most files a store copy holds.
pub const STORE_FILES_MAX: usize = 4096;

/// A person's Arca store as it travels on a backup disk (B4d): the store
/// directory's files as written, all ciphertext but for the header's
/// public fields; nothing is decrypted to make it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCopy {
    pub user: String,
    pub made_ns: u64,
    pub counter: u64,
    /// Personas sealed under their own secret: they come back locked, or
    /// not at all where that secret was the old computer's TPM's.
    pub sealed_personas: Vec<String>,
    pub files: Vec<(String, Vec<u8>)>,
}

/// A store file's name as a copy may carry it: `header`, or a group file
/// `groups/<32 hex digits>`.
pub fn store_file_name_ok(n: &str) -> bool {
    n == "header" || n.strip_prefix("groups/").is_some_and(|h| h.len() == 32 && h.bytes().all(|c| c.is_ascii_hexdigit()))
}

fn store_mac(k_auth: &[u8], bytes: &[u8]) -> Result<[u8; MAC_LEN], Error> {
    let hk = Hkdf::<Sha256>::new(None, k_auth);
    let mut k = Zeroizing::new([0u8; 32]);
    hk.expand(b"atrium-horreum-store-mac-v1", &mut *k).map_err(|_| Error::Corrupt("hkdf"))?;
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&*k).map_err(|_| Error::Corrupt("mac key"))?;
    m.update(bytes);
    Ok(m.finalize().into_bytes().into())
}

/// `"HORRSTO1"` | version 1 | disk | user | made-at | counter | n files ×
/// (name, bytes) | HMAC under HKDF(K_auth, `atrium-horreum-store-mac-v1`)
/// of everything before it.
pub fn seal_store_copy(c: &StoreCopy, disk: &[u8; 16], k_auth: &[u8]) -> Result<Vec<u8>, Error> {
    if !valid_user(&c.user) || c.files.len() > STORE_FILES_MAX || !c.files.iter().any(|(n, _)| n == "header")
        || c.sealed_personas.len() > 64 || !c.sealed_personas.iter().all(|p| valid_persona(p)) {
        return Err(Error::BadInput("store copy"));
    }
    let mut w = Writer::new();
    w.raw(STORE_MAGIC);
    w.u8(1);
    w.raw(disk);
    w.str(&c.user);
    w.u64(c.made_ns);
    w.u64(c.counter);
    w.u32(c.sealed_personas.len() as u32);
    for p in &c.sealed_personas {
        w.str(p);
    }
    w.u32(c.files.len() as u32);
    for (n, b) in &c.files {
        if !store_file_name_ok(n) {
            return Err(Error::BadInput("store file name"));
        }
        w.str(n);
        w.bytes(b);
    }
    if w.buf.len() + MAC_LEN > STORE_MAX {
        return Err(Error::BadInput("the store is too large to copy"));
    }
    let m = store_mac(k_auth, &w.buf)?;
    w.raw(&m);
    Ok(w.buf)
}

/// A store copy from `disk`, its MAC checked first (constant time), then
/// its shape: one header, no name twice, every name a store file's.
pub fn open_store_copy(bytes: &[u8], disk: &[u8; 16], k_auth: &[u8]) -> Result<StoreCopy, Error> {
    if bytes.len() > STORE_MAX || bytes.len() < 8 + 1 + 16 + MAC_LEN {
        return Err(Error::Corrupt("store copy size"));
    }
    let (body, tag) = bytes.split_at(bytes.len() - MAC_LEN);
    let want = store_mac(k_auth, body)?;
    if want.iter().zip(tag).fold(0u8, |d, (x, y)| d | (x ^ y)) != 0 {
        return Err(Error::Unsealed);
    }
    let mut r = Reader::new(body);
    if r.raw(8)? != STORE_MAGIC || r.u8()? != 1 {
        return Err(Error::Corrupt("not a store copy"));
    }
    if r.array::<16>()? != *disk {
        return Err(Error::Corrupt("another disk's store copy"));
    }
    let user = r.str(caps::USER)?.to_string();
    if !valid_user(&user) {
        return Err(Error::Corrupt("user"));
    }
    let (made_ns, counter) = (r.u64()?, r.u64()?);
    let k = r.u32()? as usize;
    if k > 64 {
        return Err(Error::Corrupt("too many personas"));
    }
    let mut sealed_personas = Vec::with_capacity(k);
    for _ in 0..k {
        let p = r.str(caps::PERSONA)?;
        if !valid_persona(p) {
            return Err(Error::Corrupt("persona"));
        }
        sealed_personas.push(p.to_string());
    }
    let n = r.u32()? as usize;
    if n > STORE_FILES_MAX {
        return Err(Error::Corrupt("too many files"));
    }
    let mut files: Vec<(String, Vec<u8>)> = Vec::with_capacity(n);
    for _ in 0..n {
        let name = r.str(64)?.to_string();
        let b = r.bytes(STORE_MAX)?.to_vec();
        if !store_file_name_ok(&name) || files.iter().any(|(x, _)| *x == name) {
            return Err(Error::Corrupt("store file name"));
        }
        files.push((name, b));
    }
    r.end()?;
    if !files.iter().any(|(x, _)| x == "header") {
        return Err(Error::Corrupt("no header"));
    }
    Ok(StoreCopy { user, made_ns, counter, sealed_personas, files })
}

/// One persona's group key, as an envelope carries it.
pub struct Envelope {
    pub user: String,
    pub persona: String,
    pub group: u64,
    pub key_id: [u8; 16],
    pub key_uuid: [u8; 16],
    pub key: LockedBuf,
}

fn mac_key(k_auth: &[u8]) -> Result<Zeroizing<[u8; 32]>, Error> {
    let hk = Hkdf::<Sha256>::new(None, k_auth);
    let mut k = Zeroizing::new([0u8; 32]);
    hk.expand(b"atrium-horreum-envelope-mac-v1", &mut *k).map_err(|_| Error::Corrupt("hkdf"))?;
    Ok(k)
}

fn mac(k_auth: &[u8], bytes: &[u8]) -> Result<[u8; MAC_LEN], Error> {
    let k = mac_key(k_auth)?;
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&*k).map_err(|_| Error::Corrupt("mac key"))?;
    m.update(bytes);
    Ok(m.finalize().into_bytes().into())
}

fn seal_key(shared: &[u8; 32], eph_pk: &[u8; 32], rec_pub: &[u8; 32]) -> Result<LockedBuf, Error> {
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(eph_pk);
    salt[32..].copy_from_slice(rec_pub);
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared);
    let mut k = LockedBuf::zeroed(32)?;
    hk.expand(b"atrium-horreum-envelope-key-v1", k.as_mut()).map_err(|_| Error::Corrupt("hkdf"))?;
    Ok(k)
}

fn aad(disk: &[u8; 16], group: u64, rec_pub: &[u8; 32], eph_pk: &[u8; 32]) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("atrium/horreum/envelope");
    w.u8(1);
    w.raw(disk);
    w.u64(group);
    w.raw(&fingerprint(rec_pub));
    w.raw(eph_pk);
    w.buf
}

/// Seal `e` for the backup disk `disk`, to `rec_pub`, MAC'd under `k_auth`.
pub fn seal_envelope(e: &Envelope, disk: &[u8; 16], rec_pub: &[u8; 32], k_auth: &[u8]) -> Result<Vec<u8>, Error> {
    if !valid_user(&e.user) || !valid_persona(&e.persona) || e.group == 0 || e.key.as_ref().len() != 32 || k_auth.len() != 32 {
        return Err(Error::BadInput("envelope"));
    }
    let mut eph = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut *eph).map_err(io::Error::other)?;
    let eph_sk = X25519Secret::from(*eph);
    let eph_pk = X25519Public::from(&eph_sk).to_bytes();
    let shared = eph_sk.diffie_hellman(&X25519Public::from(*rec_pub));
    if !shared.was_contributory() {
        return Err(Error::BadInput("recovery public key"));
    }
    let key = seal_key(shared.as_bytes(), &eph_pk, rec_pub)?;

    let mut p = Writer::new();
    p.str(&e.user);
    p.str(&e.persona);
    p.raw(&e.key_id);
    p.raw(&e.key_uuid);
    let mut plain = LockedBuf::zeroed(p.buf.len() + 32)?;
    plain.as_mut()[..p.buf.len()].copy_from_slice(&p.buf);
    plain.as_mut()[p.buf.len()..].copy_from_slice(e.key.as_ref());

    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).map_err(io::Error::other)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| Error::Corrupt("key length"))?;
    let tag = cipher
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), &aad(disk, e.group, rec_pub, &eph_pk), plain.as_mut())
        .map_err(|_| Error::Corrupt("seal"))?;

    let mut w = Writer::new();
    w.raw(ENVELOPE_MAGIC);
    w.raw(disk);
    w.u64(e.group);
    w.raw(&eph_pk);
    w.raw(&nonce);
    w.bytes(plain.as_ref());
    w.raw(&tag);
    let m = mac(k_auth, &w.buf)?;
    w.raw(&m);
    Ok(w.buf)
}

/// Open an envelope read from disk `disk`'s `.horreum/<group>.key` with the
/// typed recovery key. The MAC is checked first; any failure is
/// `Error::Unsealed` (wrong key, wrong disk or group, tampering).
pub fn open_envelope(bytes: &[u8], disk: &[u8; 16], group: u64, recovery: &RootKey) -> Result<Envelope, Error> {
    if bytes.len() > ENVELOPE_MAX || bytes.len() < MAC_LEN {
        return Err(Error::Corrupt("envelope length"));
    }
    let k_auth = backup_auth(recovery)?;
    let (body, got) = bytes.split_at(bytes.len() - MAC_LEN);
    let want = mac(k_auth.as_ref(), body)?;
    if got.iter().zip(want).fold(0u8, |d, (a, b)| d | (a ^ b)) != 0 {
        return Err(Error::Unsealed);
    }
    let mut r = Reader::new(body);
    if r.raw(8)? != ENVELOPE_MAGIC {
        return Err(Error::Corrupt("envelope magic"));
    }
    if r.array::<16>()? != *disk || r.u64()? != group || group == 0 {
        return Err(Error::Unsealed);
    }
    let eph_pk = r.array::<32>()?;
    let nonce = r.array::<24>()?;
    let ct = r.bytes(PLAIN_MAX)?;
    let tag = r.array::<16>()?;
    r.end()?;

    let rec: [u8; 32] = recovery.as_bytes().try_into().map_err(|_| Error::BadInput("recovery key length"))?;
    let sk = X25519Secret::from(rec);
    let rec_pub = X25519Public::from(&sk).to_bytes();
    let shared = sk.diffie_hellman(&X25519Public::from(eph_pk));
    if !shared.was_contributory() {
        return Err(Error::Unsealed);
    }
    let key = seal_key(shared.as_bytes(), &eph_pk, &rec_pub)?;
    let mut plain = LockedBuf::from_slice(ct)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| Error::Corrupt("key length"))?;
    cipher
        .decrypt_in_place_detached(XNonce::from_slice(&nonce), &aad(disk, group, &rec_pub, &eph_pk), plain.as_mut(), Tag::from_slice(&tag))
        .map_err(|_| Error::Unsealed)?;

    let p = plain.as_ref();
    if p.len() < 32 {
        return Err(Error::Corrupt("envelope plaintext"));
    }
    let (head, k) = p.split_at(p.len() - 32);
    let mut r = Reader::new(head);
    let user = r.str(caps::USER)?.to_string();
    let persona = r.str(caps::PERSONA)?.to_string();
    let key_id = r.array::<16>()?;
    let key_uuid = r.array::<16>()?;
    r.end()?;
    if !valid_user(&user) || !valid_persona(&persona) {
        return Err(Error::Corrupt("envelope names"));
    }
    Ok(Envelope { user, persona, group, key_id, key_uuid, key: LockedBuf::from_slice(k)? })
}

// ── The disk's recovery-key slot (B4b) ───────────────────────────────

/// `TESSERA_KEY_SLOT_RECOVERY_KEY` (format.h).
pub const SLOT_TYPE: u8 = 4;
pub const SLOT_LEN: usize = 256;
const SLOT_VERSION: u32 = 1;
const S_VER: usize = 4;
const S_EPH: usize = 8;
const S_NONCE: usize = 40;
const S_CT: usize = 64;
const S_TAG: usize = 96;
const S_MAC: usize = 112;
/// `credential_id` (format.h): the volume key's id, as for type 3.
const S_CRED: usize = 144;
/// The recovery key's fingerprint, in the clear (under the MAC): the kernel
/// keeps one type 4 slot per recovery key, so people sharing a disk each
/// keep theirs (review B4b-M1).
const S_FPR: usize = 160;
const S_END: usize = 192;

fn slot_key(shared: &[u8; 32], eph_pk: &[u8; 32], rec_pub: &[u8; 32]) -> Result<LockedBuf, Error> {
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(eph_pk);
    salt[32..].copy_from_slice(rec_pub);
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared);
    let mut k = LockedBuf::zeroed(32)?;
    hk.expand(b"atrium-horreum-vk-slot-key-v1", k.as_mut()).map_err(|_| Error::Corrupt("hkdf"))?;
    Ok(k)
}

fn slot_aad(uuid: &[u8; 16], key_id: &[u8; 16], rec_pub: &[u8; 32], eph_pk: &[u8; 32]) -> Vec<u8> {
    let mut w = Writer::new();
    w.str("atrium/horreum/vk-slot");
    w.u8(1);
    w.raw(uuid);
    w.raw(key_id);
    w.raw(&fingerprint(rec_pub));
    w.raw(eph_pk);
    w.buf
}

fn slot_mac(k_auth: &[u8], slot: &[u8], uuid: &[u8; 16]) -> Result<[u8; MAC_LEN], Error> {
    let hk = Hkdf::<Sha256>::new(None, k_auth);
    let mut k = Zeroizing::new([0u8; 32]);
    hk.expand(b"atrium-horreum-vk-slot-mac-v1", &mut *k).map_err(|_| Error::Corrupt("hkdf"))?;
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&*k).map_err(|_| Error::Corrupt("mac key"))?;
    // Every byte of the slot but the MAC itself, and the volume it is for.
    m.update(&slot[..S_MAC]);
    m.update(&slot[S_MAC + MAC_LEN..]);
    m.update(uuid);
    Ok(m.finalize().into_bytes().into())
}

/// A type 4 slot: the volume key `vk` of volume `uuid` (key id `key_id`)
/// sealed to `rec_pub` and MAC'd under `k_auth`. Layout: type 4 | 0 |
/// flags 0 | version u32 | ephemeral key 32 | nonce 24 | ciphertext 32 |
/// tag 16 | mac 32 | credential_id = key id 16 | recovery key fingerprint
/// 32 | zeros.
pub fn make_vk_slot(vk: &[u8], uuid: &[u8; 16], key_id: &[u8; 16], rec_pub: &[u8; 32], k_auth: &[u8]) -> Result<[u8; SLOT_LEN], Error> {
    if vk.len() != 32 || k_auth.len() != 32 {
        return Err(Error::BadInput("slot"));
    }
    let mut eph = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut *eph).map_err(io::Error::other)?;
    let eph_sk = X25519Secret::from(*eph);
    let eph_pk = X25519Public::from(&eph_sk).to_bytes();
    let shared = eph_sk.diffie_hellman(&X25519Public::from(*rec_pub));
    if !shared.was_contributory() {
        return Err(Error::BadInput("recovery public key"));
    }
    let key = slot_key(shared.as_bytes(), &eph_pk, rec_pub)?;
    let mut s = [0u8; SLOT_LEN];
    s[0] = SLOT_TYPE;
    s[S_VER..S_VER + 4].copy_from_slice(&SLOT_VERSION.to_le_bytes());
    s[S_EPH..S_EPH + 32].copy_from_slice(&eph_pk);
    getrandom::getrandom(&mut s[S_NONCE..S_NONCE + 24]).map_err(io::Error::other)?;
    s[S_CT..S_CT + 32].copy_from_slice(vk);
    s[S_CRED..S_CRED + 16].copy_from_slice(key_id);
    s[S_FPR..S_END].copy_from_slice(&fingerprint(rec_pub));
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| Error::Corrupt("key length"))?;
    let nonce = *XNonce::from_slice(&s[S_NONCE..S_NONCE + 24]);
    let tag = cipher
        .encrypt_in_place_detached(&nonce, &slot_aad(uuid, key_id, rec_pub, &eph_pk), &mut s[S_CT..S_CT + 32])
        .map_err(|_| Error::Corrupt("seal"))?;
    s[S_TAG..S_TAG + 16].copy_from_slice(&tag);
    let m = slot_mac(k_auth, &s, uuid)?;
    s[S_MAC..S_MAC + MAC_LEN].copy_from_slice(&m);
    Ok(s)
}

/// The volume key from a type 4 slot read from volume `uuid`, with the
/// typed recovery key: the MAC first, then the seal. Any failure past the
/// slot's shape is `Error::Unsealed`.
pub fn open_vk_slot(slot: &[u8], uuid: &[u8; 16], key_id: &[u8; 16], recovery: &RootKey) -> Result<LockedBuf, Error> {
    if slot.len() != SLOT_LEN || slot[0] != SLOT_TYPE || slot[1..S_VER] != [0, 0, 0] || slot[S_VER..S_VER + 4] != SLOT_VERSION.to_le_bytes() {
        return Err(Error::Corrupt("not a recovery-key slot"));
    }
    if slot[S_CRED..S_CRED + 16] != key_id[..] || slot[S_END..].iter().any(|&b| b != 0) {
        return Err(Error::Corrupt("recovery-key slot"));
    }
    let k_auth = backup_auth(recovery)?;
    let want = slot_mac(k_auth.as_ref(), slot, uuid)?;
    if slot[S_MAC..S_MAC + MAC_LEN].iter().zip(want).fold(0u8, |d, (a, b)| d | (a ^ b)) != 0 {
        return Err(Error::Unsealed);
    }
    let rec: [u8; 32] = recovery.as_bytes().try_into().map_err(|_| Error::BadInput("recovery key length"))?;
    let sk = X25519Secret::from(rec);
    let rec_pub = X25519Public::from(&sk).to_bytes();
    if slot[S_FPR..S_END] != fingerprint(&rec_pub) {
        return Err(Error::Unsealed);
    }
    let eph_pk: [u8; 32] = slot[S_EPH..S_EPH + 32].try_into().map_err(|_| Error::Corrupt("slot"))?;
    let shared = sk.diffie_hellman(&X25519Public::from(eph_pk));
    if !shared.was_contributory() {
        return Err(Error::Unsealed);
    }
    let key = slot_key(shared.as_bytes(), &eph_pk, &rec_pub)?;
    let mut vk = LockedBuf::from_slice(&slot[S_CT..S_CT + 32])?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| Error::Corrupt("key length"))?;
    cipher
        .decrypt_in_place_detached(
            XNonce::from_slice(&slot[S_NONCE..S_NONCE + 24]),
            &slot_aad(uuid, key_id, &rec_pub, &eph_pk),
            vk.as_mut(),
            Tag::from_slice(&slot[S_TAG..S_TAG + 16]),
        )
        .map_err(|_| Error::Unsealed)?;
    Ok(vk)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_store_copy_opens_with_its_backup_key_only_and_whole() {
        let k = [7u8; 32];
        let c = StoreCopy {
            user: "alice".into(),
            made_ns: 5,
            counter: 3,
            sealed_personas: vec!["work".into()],
            files: vec![("header".into(), b"hdr".to_vec()), (format!("groups/{}", "ab".repeat(16)), vec![1, 2, 3])],
        };
        let b = seal_store_copy(&c, &[9; 16], &k).unwrap();
        assert_eq!(open_store_copy(&b, &[9; 16], &k).unwrap(), c);
        assert!(open_store_copy(&b, &[9; 16], &[8; 32]).is_err(), "another backup key");
        assert!(open_store_copy(&b, &[1; 16], &k).is_err(), "another disk");
        for i in [0, 9, 30, b.len() / 2, b.len() - 1] {
            let mut x = b.clone();
            x[i] ^= 1;
            assert!(open_store_copy(&x, &[9; 16], &k).is_err(), "byte {i}");
        }
        assert!(open_store_copy(&b[..b.len() - 1], &[9; 16], &k).is_err());
        // Names a copy can't carry, and no header: not sealed at all.
        for bad in ["../header", "groups/zz", "groups/../../x", ""] {
            let mut d = c.clone();
            d.files.push((bad.into(), vec![]));
            assert!(seal_store_copy(&d, &[9; 16], &k).is_err(), "{bad:?}");
        }
        let mut d = c.clone();
        d.files.remove(0);
        assert!(seal_store_copy(&d, &[9; 16], &k).is_err());
        let mut d = c.clone();
        d.files.push(("header".into(), vec![]));
        let b = seal_store_copy(&d, &[9; 16], &k).unwrap();
        assert!(open_store_copy(&b, &[9; 16], &k).is_err(), "a name twice");
    }

    use super::*;

    fn rec(b: u8) -> RootKey {
        RootKey::from_bytes(&[b; 32]).unwrap()
    }

    fn pubkey(r: &RootKey) -> [u8; 32] {
        crate::tpm::recovery_pubkey(r).unwrap()
    }

    fn env() -> Envelope {
        Envelope {
            user: "alice".into(),
            persona: "work".into(),
            group: 7,
            key_id: [1; 16],
            key_uuid: [2; 16],
            key: LockedBuf::from_slice(&[0x77; 32]).unwrap(),
        }
    }

    const DISK: [u8; 16] = [0xd1; 16];

    fn sealed() -> Vec<u8> {
        let r = rec(9);
        seal_envelope(&env(), &DISK, &pubkey(&r), backup_auth(&r).unwrap().as_ref()).unwrap()
    }

    #[test]
    fn the_recovery_key_opens_what_the_store_sealed() {
        let b = sealed();
        assert!(b.len() <= ENVELOPE_MAX);
        assert!(!b.windows(32).any(|w| w == [0x77; 32]), "K_p never in the clear");
        assert!(!b.windows(5).any(|w| w == b"alice"), "no names in the clear");
        let e = open_envelope(&b, &DISK, 7, &rec(9)).unwrap();
        assert_eq!((e.user.as_str(), e.persona.as_str(), e.group, e.key_id, e.key_uuid), ("alice", "work", 7, [1; 16], [2; 16]));
        assert_eq!(e.key.as_ref(), &[0x77; 32]);
    }

    #[test]
    fn another_key_disk_or_group_does_not_open_it() {
        let b = sealed();
        assert!(matches!(open_envelope(&b, &DISK, 7, &rec(8)), Err(Error::Unsealed)));
        assert!(matches!(open_envelope(&b, &[0xd2; 16], 7, &rec(9)), Err(Error::Unsealed)));
        assert!(matches!(open_envelope(&b, &DISK, 8, &rec(9)), Err(Error::Unsealed)));
    }

    #[test]
    fn a_blob_sealed_to_the_public_key_without_k_auth_is_refused() {
        // Anyone with the public key can seal; only the store has K_auth.
        let r = rec(9);
        let forged = seal_envelope(&env(), &DISK, &pubkey(&r), &[0xee; 32]).unwrap();
        assert!(matches!(open_envelope(&forged, &DISK, 7, &r), Err(Error::Unsealed)));
    }

    #[test]
    fn every_flipped_or_cut_byte_is_refused() {
        let b = sealed();
        for i in 0..b.len() {
            let mut m = b.clone();
            m[i] ^= 0x40;
            assert!(open_envelope(&m, &DISK, 7, &rec(9)).is_err(), "byte {i}");
        }
        for n in 0..b.len() {
            assert!(open_envelope(&b[..n], &DISK, 7, &rec(9)).is_err(), "cut at {n}");
        }
        let mut long = b.clone();
        long.push(0);
        assert!(open_envelope(&long, &DISK, 7, &rec(9)).is_err());
    }

    #[test]
    fn the_recovery_key_opens_the_slot_for_its_volume_only() {
        let r = rec(9);
        let k = backup_auth(&r).unwrap();
        let s = make_vk_slot(&[0x33; 32], &DISK, &[4; 16], &pubkey(&r), k.as_ref()).unwrap();
        assert_eq!(s[0], 4);
        assert_eq!(s[144..160], [4; 16], "credential_id names the volume key");
        assert_eq!(s[160..192], fingerprint(&pubkey(&r)), "the kernel tells people's slots apart by it");
        assert!(s[192..].iter().all(|&b| b == 0) && s[1..4] == [0, 0, 0] && s[4..8] == 1u32.to_le_bytes(), "the fields the kernel checks");
        assert!(!s.windows(32).any(|w| w == [0x33; 32]));
        assert_eq!(open_vk_slot(&s, &DISK, &[4; 16], &r).unwrap().as_ref(), &[0x33; 32]);
        assert!(matches!(open_vk_slot(&s, &DISK, &[4; 16], &rec(8)), Err(Error::Unsealed)));
        assert!(matches!(open_vk_slot(&s, &[0xd2; 16], &[4; 16], &r), Err(Error::Unsealed)));
        assert!(open_vk_slot(&s, &DISK, &[5; 16], &r).is_err());
        for i in 0..SLOT_LEN {
            let mut m = s;
            m[i] ^= 0x01;
            assert!(open_vk_slot(&m, &DISK, &[4; 16], &r).is_err(), "byte {i}");
        }
        assert!(open_vk_slot(&s[..255], &DISK, &[4; 16], &r).is_err());
        // Sealed to the public key by someone without K_auth: refused.
        let forged = make_vk_slot(&[0x33; 32], &DISK, &[4; 16], &pubkey(&r), &[0xee; 32]).unwrap();
        assert!(matches!(open_vk_slot(&forged, &DISK, &[4; 16], &r), Err(Error::Unsealed)));
    }

    #[test]
    fn k_auth_has_its_own_derivation() {
        let r = rec(9);
        let k = backup_auth(&r).unwrap();
        assert_ne!(k.as_ref(), r.as_bytes());
        assert_eq!(k.as_ref(), backup_auth(&rec(9)).unwrap().as_ref());
        assert_ne!(k.as_ref(), backup_auth(&rec(8)).unwrap().as_ref());
    }
}
