//! A client for Vestibulum's side of Arca: derive the user's root key from
//! the passcode it just verified, and unlock (or, at first login, create)
//! the user's store; lock it at sign-out (arca.md §4.2, §6.1).

use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use arca_store::codec::{Reader, Writer};
use arca_store::{KdfParams, RootKey};

use crate::proto::{self, op, status};

/// What happened at unlock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unlocked {
    Existing,
    /// First login: a new store was made.
    Created,
}

#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    /// arcad answered with this status.
    Refused(u8),
    /// Too many wrong passcodes in a row: none is looked at for this long.
    TooManyGuesses(Duration),
    Derive,
}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}

pub struct VestibulumLink {
    pub socket: PathBuf,
}

impl VestibulumLink {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        VestibulumLink { socket: socket.into() }
    }

    fn call(&self, opc: u16, body: &[u8]) -> Result<(u8, arca_store::secret::LockedBuf), ClientError> {
        let mut s = UnixStream::connect(&self.socket)?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        proto::write_request(&mut s, opc, body)?;
        let (st, b) = proto::read_reply(&mut s)?;
        if st == status::TOO_MANY_GUESSES {
            let secs = Reader::new(b.as_ref()).u32().unwrap_or(0);
            return Err(ClientError::TooManyGuesses(Duration::from_secs(secs.into())));
        }
        Ok((st, b))
    }

    fn user_body(user: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(user);
        w.buf
    }

    pub fn kdf_params(&self, user: &str) -> Result<([u8; arca_store::root::SALT_LEN], KdfParams), ClientError> {
        let (st, b) = self.call(op::V_KDF, &Self::user_body(user))?;
        if st != status::OK {
            return Err(ClientError::Refused(st));
        }
        let mut r = Reader::new(b.as_ref());
        let parsed = (|| {
            let salt = r.array::<{ arca_store::root::SALT_LEN }>()?;
            let k = KdfParams { m_kib: r.u32()?, t_cost: r.u32()?, p_cost: r.u32()? };
            r.end()?;
            Ok::<_, arca_store::Error>((salt, k))
        })();
        parsed.map_err(|_| ClientError::Refused(status::MALFORMED))
    }

    fn derive_user_auth(&self, user: &str, passcode: &[u8]) -> Result<RootKey, ClientError> {
        let (salt, k) = self.kdf_params(user)?;
        RootKey::derive(passcode, &salt, k).map_err(|_| ClientError::Derive)
    }

    fn user_key_body(user: &str, key: &[u8], extra: Option<&[u8]>) -> Result<arca_store::secret::LockedBuf, ClientError> {
        let ub = Self::user_body(user);
        let extra_len = extra.map_or(0, <[u8]>::len);
        let mut b = arca_store::secret::LockedBuf::zeroed(ub.len() + key.len() + extra_len)?;
        b.as_mut()[..ub.len()].copy_from_slice(&ub);
        b.as_mut()[ub.len()..ub.len() + key.len()].copy_from_slice(key);
        if let Some(ex) = extra {
            b.as_mut()[ub.len() + key.len()..].copy_from_slice(ex);
        }
        Ok(b)
    }

    /// Derive the root key for `user` from `passcode` (which the caller has
    /// just verified) and unlock their store, creating it at first login.
    pub fn unlock(&self, user: &str, passcode: &[u8]) -> Result<Unlocked, ClientError> {
        let root = self.derive_user_auth(user, passcode)?;
        let req = Self::user_key_body(user, root.as_bytes(), None)?;
        match self.call(op::V_UNLOCK, req.as_ref())?.0 {
            status::OK => Ok(Unlocked::Existing),
            status::NO_STORE => match self.call(op::V_CREATE, req.as_ref())?.0 {
                status::OK => Ok(Unlocked::Created),
                st => Err(ClientError::Refused(st)),
            },
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Whether `user` has a store.
    pub fn has_store(&self, user: &str) -> Result<bool, ClientError> {
        match self.call(op::V_VERIFY, &Self::user_body(user))?.0 {
            status::OK => Ok(true),
            status::NO_STORE => Ok(false),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Whether `passcode` is `user`'s, for a person who has a store: `Ok(None)`
    /// says they have none. Unlocks nothing.
    pub fn verify(&self, user: &str, passcode: &[u8]) -> Result<Option<bool>, ClientError> {
        if !self.has_store(user)? {
            return Ok(None);
        }
        let root = self.derive_user_auth(user, passcode)?;
        let req = Self::user_key_body(user, root.as_bytes(), None)?;
        match self.call(op::V_VERIFY, req.as_ref())?.0 {
            status::OK => Ok(Some(true)),
            status::WRONG_ROOT => Ok(Some(false)),
            status::NO_STORE => Ok(None),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Create a user store with a required 32-byte Vestibulum recovery key
    /// (`tpm-boot.md` §4.2 / §4.4). Required on TPM-enrolled machines.
    pub fn create_with_recovery(
        &self,
        user: &str,
        passcode: &[u8],
        recovery_key: &[u8; 32],
    ) -> Result<(), ClientError> {
        let root = self.derive_user_auth(user, passcode)?;
        let req = Self::user_key_body(user, root.as_bytes(), Some(recovery_key))?;
        match self.call(op::V_CREATE, req.as_ref())?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Unlock `user`'s store, or create it with `recovery_key` if `NO_STORE`.
    pub fn unlock_or_create_with_recovery(
        &self,
        user: &str,
        passcode: &[u8],
        recovery_key: &[u8; 32],
    ) -> Result<Unlocked, ClientError> {
        let root = self.derive_user_auth(user, passcode)?;
        let unlock_req = Self::user_key_body(user, root.as_bytes(), None)?;
        match self.call(op::V_UNLOCK, unlock_req.as_ref())?.0 {
            status::OK => Ok(Unlocked::Existing),
            status::NO_STORE => {
                let create_req = Self::user_key_body(user, root.as_bytes(), Some(recovery_key))?;
                match self.call(op::V_CREATE, create_req.as_ref())?.0 {
                    status::OK => Ok(Unlocked::Created),
                    st => Err(ClientError::Refused(st)),
                }
            }
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Change `user`'s passcode (`V_REWRAP`), unsealing the old TPM user object
    /// and re-sealing under the new passcode-derived auth.
    pub fn rewrap(
        &self,
        user: &str,
        old_passcode: &[u8],
        new_passcode: &[u8],
    ) -> Result<(), ClientError> {
        let (salt, k) = self.kdf_params(user)?;
        let old_root = RootKey::derive(old_passcode, &salt, k).map_err(|_| ClientError::Derive)?;
        let new_root = RootKey::derive(new_passcode, &salt, k).map_err(|_| ClientError::Derive)?;
        let req = Self::user_key_body(user, old_root.as_bytes(), Some(new_root.as_bytes()))?;
        match self.call(op::V_REWRAP, req.as_ref())?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Recover `user`'s store using the 32-byte Vestibulum recovery key and set
    /// a new passcode (`V_RECOVER`). Re-enrolls TPM state if the TPM changed.
    pub fn recover(
        &self,
        user: &str,
        recovery_key: &[u8; 32],
        new_passcode: &[u8],
    ) -> Result<(), ClientError> {
        let new_root = self.derive_user_auth(user, new_passcode)?;
        let req = Self::user_key_body(user, recovery_key, Some(new_root.as_bytes()))?;
        match self.call(op::V_RECOVER, req.as_ref())?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Rotate `persona`'s TPM wrapping secret for crypto-erase (`V_ROTATE_PERSONA`).
    pub fn rotate_persona(&self, user: &str, persona: &str) -> Result<(), ClientError> {
        let mut w = Writer::new();
        w.str(user);
        w.str(persona);
        match self.call(op::V_ROTATE_PERSONA, &w.buf)?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Lock `user`'s store: while-unlocked items become unreadable.
    pub fn lock(&self, user: &str) -> Result<(), ClientError> {
        match self.call(op::V_LOCK, &Self::user_body(user))?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Lock one named persona for `user` (`V_LOCK_PERSONA`): drops its Tessera
    /// key-group keys and evicts its Arca groups and TPM persona secret.
    pub fn lock_persona(&self, user: &str, persona: &str) -> Result<(), ClientError> {
        let mut w = Writer::new();
        w.str(user);
        w.str(persona);
        match self.call(op::V_LOCK_PERSONA, &w.buf)?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// Unlock one previously locked named persona for `user` (`V_UNLOCK_PERSONA`).
    pub fn unlock_persona(&self, user: &str, persona: &str) -> Result<(), ClientError> {
        let mut w = Writer::new();
        w.str(user);
        w.str(persona);
        match self.call(op::V_UNLOCK_PERSONA, &w.buf)?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// 0 none, 1 sealed, 2 locked, 3 unlocked.
    pub fn state(&self, user: &str) -> Result<u8, ClientError> {
        let (st, b) = self.call(op::V_STATE, &Self::user_body(user))?;
        if st != status::OK || b.len() != 1 {
            return Err(ClientError::Refused(st));
        }
        Ok(b.as_ref()[0])
    }
}

/// Setup's side of a restore from a backup disk (backup.md §15.7 steps
/// 2 to 6), on arcad's setup socket: root only, before any account.
pub struct SetupLink {
    pub socket: PathBuf,
}

/// The default setup socket (arcad's `ARCA_SETUP_SOCKET`).
pub const SETUP_SOCKET: &str = "/var/run/arca-setup/arcad-setup.sock";

impl SetupLink {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        SetupLink { socket: socket.into() }
    }

    fn call(&self, opc: u16, body: &[u8]) -> Result<(u8, arca_store::secret::LockedBuf), ClientError> {
        let mut s = UnixStream::connect(&self.socket)?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        proto::write_request(&mut s, opc, body)?;
        Ok(proto::read_reply(&mut s)?)
    }

    /// RS_BEGIN: the typed recovery key and the disk's superblock fields
    /// (1 to 8 slots of [`crate::horreum::SLOT_LEN`]). `Refused(WRONG_ROOT)`:
    /// no slot on the disk opens with this key.
    pub fn begin(&self, recovery: &[u8; 32], disk: &[u8; 16], key_id: &[u8; 16], slots: &[[u8; crate::horreum::SLOT_LEN]]) -> Result<(), ClientError> {
        let n = u8::try_from(slots.len()).ok().filter(|n| (1..=8).contains(n)).ok_or(ClientError::Refused(status::MALFORMED))?;
        let mut w = Writer::new();
        w.raw(recovery);
        w.raw(disk);
        w.raw(key_id);
        w.u8(n);
        for s in slots {
            w.raw(s);
        }
        let st = self.call(proto::rs_op::RS_BEGIN, &w.buf);
        // The body held the recovery key.
        w.buf.iter_mut().for_each(|b| *b = 0);
        match st?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }

    /// RS_ENVELOPE: one `.horreum/<group>.key`; arcad answers whose it is.
    pub fn envelope(&self, disk: &[u8; 16], group: u64, bytes: &[u8]) -> Result<(String, String), ClientError> {
        let mut w = Writer::new();
        w.raw(disk);
        w.u64(group);
        w.bytes(bytes);
        match self.call(proto::rs_op::RS_ENVELOPE, &w.buf)? {
            (status::OK, b) => {
                let mut r = Reader::new(b.as_ref());
                let user = r.str(255).map_err(|_| ClientError::Derive)?.to_string();
                let persona = r.str(255).map_err(|_| ClientError::Derive)?.to_string();
                r.end().map_err(|_| ClientError::Derive)?;
                Ok((user, persona))
            }
            (st, _) => Err(ClientError::Refused(st)),
        }
    }

    /// RS_STORE: the disk's store copy of the restore's person, in parts;
    /// arcad answers when it was made and which personas come back locked.
    pub fn store(&self, blob: &[u8]) -> Result<(u64, Vec<String>), ClientError> {
        let part = proto::volume_op::STORE_PART;
        if blob.is_empty() || blob.len() > crate::horreum::STORE_MAX {
            return Err(ClientError::Refused(status::MALFORMED));
        }
        for (i, p) in blob.chunks(part).enumerate() {
            let mut w = Writer::new();
            w.u32(blob.len() as u32);
            w.u32((i * part) as u32);
            w.bytes(p);
            let (st, b) = self.call(proto::rs_op::RS_STORE, &w.buf)?;
            if st != status::OK {
                return Err(ClientError::Refused(st));
            }
            let mut r = Reader::new(b.as_ref());
            if r.u8().map_err(|_| ClientError::Derive)? == 0 {
                continue;
            }
            let made = r.u64().map_err(|_| ClientError::Derive)?;
            let n = r.u32().map_err(|_| ClientError::Derive)?;
            if n > 64 {
                return Err(ClientError::Derive);
            }
            let mut ps = Vec::new();
            for _ in 0..n {
                ps.push(r.str(255).map_err(|_| ClientError::Derive)?.to_string());
            }
            r.end().map_err(|_| ClientError::Derive)?;
            return Ok((made, ps));
        }
        Err(ClientError::Derive)
    }

    /// RS_END: arcad zeroes what it holds and drops the disk's key.
    pub fn end(&self) -> Result<(), ClientError> {
        match self.call(proto::rs_op::RS_END, &[])?.0 {
            status::OK => Ok(()),
            st => Err(ClientError::Refused(st)),
        }
    }
}
