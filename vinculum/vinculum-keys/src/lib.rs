//! Bond records and the key store seam (docs/spec/bluetooth.md §4.1, §9).
//!
//! A [`Bond`] is what `vinculumd` keeps per paired device: the keys, how
//! strong they are, and who paired it. A [`KeyStore`] holds them:
//!
//! - [`FileStore`] on stock FreeBSD: one sealed file per bond (AES-256-GCM
//!   under a machine key held apart from the store).
//! - [`arca::ArcaStore`] on Atrium (feature `atrium`): the Arca machine
//!   store, item kind 7, class "after boot" (arca.md §6.4).
//! - [`MemoryStore`] for tests and development runs.
//!
//! `vinculumd` lists and loads every bond once at start and keeps them in
//! memory, since the controller asks for keys without time for a round
//! trip; new bonds are stored at once and removed bonds deleted (§9).
#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod file;
mod record;

#[cfg(feature = "atrium")]
pub mod arca;

pub use file::{load_or_create_machine_key, FileStore};
pub use record::{Address, Bond, DecodeError};

/// A stored bond's id, assigned by the store.
pub type Id = [u8; 16];

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// A stored item that does not open (wrong key, tampered) or parse.
    Corrupt(&'static str),
    /// The store refused (Arca: no machine store open, or not ours).
    Refused(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Corrupt(w) => write!(f, "corrupt bond: {w}"),
            Error::Refused(w) => write!(f, "key store refused: {w}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}

pub trait KeyStore {
    /// Every bond. An item that fails to open is reported, not skipped
    /// silently, so the caller can say which device must be paired again.
    fn load_all(&mut self) -> Result<Vec<(Id, Result<Bond, Error>)>, Error>;
    fn store(&mut self, bond: &Bond) -> Result<Id, Error>;
    fn delete(&mut self, id: &Id) -> Result<(), Error>;

    /// Deletes every stored item not in `keep`: after a store whose reply
    /// was lost, the item may exist although the pairing was reported
    /// failed, and it must not be honoured at the next start.
    fn forget_unknown(&mut self, keep: &[Id]) -> Result<usize, Error> {
        let mut n = 0;
        for (id, _) in self.load_all()? {
            if !keep.contains(&id) {
                self.delete(&id)?;
                n += 1;
            }
        }
        Ok(n)
    }
}

/// Splits loaded bonds into the usable ones and the ids to delete, for
/// records that share an address or identity. Records of one device with
/// the same key are copies (a rename stores the new record before deleting
/// the old one): one is kept, a named one first. Records with different
/// keys can't be told apart, so none is used and that device pairs again.
pub fn split_duplicates(bonds: Vec<(Id, Bond)>) -> (Vec<(Id, Bond)>, Vec<Id>) {
    let same = |a: &Bond, b: &Bond| a.address == b.address || (a.identity.is_some() && a.identity == b.identity);
    let n = bonds.len();
    // Group each record with every record it shares a device with.
    let mut group: Vec<usize> = (0..n).collect();
    for i in 0..n {
        for j in 0..i {
            if same(&bonds[i].1, &bonds[j].1) {
                let (gi, gj) = (group[i], group[j]);
                for g in group.iter_mut() {
                    if *g == gi {
                        *g = gj;
                    }
                }
            }
        }
    }
    let mut keep_idx = vec![false; n];
    for g in 0..n {
        let members: Vec<usize> = (0..n).filter(|&i| group[i] == g).collect();
        let Some(&first) = members.first() else { continue };
        let copies = members.iter().all(|&i| {
            let (a, b) = (&bonds[i].1, &bonds[first].1);
            a.paired_by == b.paired_by && a.ltk == b.ltk && a.classic == b.classic && a.key_size == b.key_size && a.authenticated == b.authenticated && a.secure_connections == b.secure_connections && a.peer_irk == b.peer_irk
        });
        if copies {
            // A crash between permission writes can leave both records. Keep
            // the ungranted one even if the granted copy has a better name.
            let pick = members.iter().copied().min_by_key(|&i| {
                (bonds[i].1.audio_allowed, bonds[i].1.name.trim().is_empty())
            }).unwrap_or(first);
            keep_idx[pick] = true;
        }
    }
    let mut keep = Vec::new();
    let mut drop = Vec::new();
    for ((id, b), k) in bonds.into_iter().zip(keep_idx) {
        if k { keep.push((id, b)) } else { drop.push(id) }
    }
    (keep, drop)
}

/// Bonds in memory only.
#[derive(Default)]
pub struct MemoryStore {
    items: Vec<(Id, Vec<u8>)>,
    next: u128,
}

impl KeyStore for MemoryStore {
    fn load_all(&mut self) -> Result<Vec<(Id, Result<Bond, Error>)>, Error> {
        Ok(self.items.iter().map(|(id, b)| (*id, Bond::decode(b).map_err(|e| Error::Corrupt(e.0)))).collect())
    }
    fn store(&mut self, bond: &Bond) -> Result<Id, Error> {
        self.next += 1;
        let id = self.next.to_le_bytes();
        self.items.push((id, bond.encode()));
        Ok(id)
    }
    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        self.items.retain(|(i, _)| i != id);
        Ok(())
    }
}

/// Finds the bond for a peer seen at `addr`: by the address it paired
/// from, its identity address, or by resolving a resolvable private address
/// with its IRK (Core 6.0 Vol 6 Part B §1.3.2.3).
pub fn find<'a>(bonds: impl IntoIterator<Item = &'a Bond>, addr: &Address) -> Option<&'a Bond> {
    bonds.into_iter().find(|b| b.address == *addr || b.identity.as_ref() == Some(addr) || b.resolves(addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::validate_record_header;

    fn sample_bond() -> Bond {
        Bond {
            address: Address::from_msb([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF], true),
            classic: true,
            audio_allowed: true,
            identity: Some(Address { kind: 0, bytes: [1, 2, 3, 4, 5, 6] }),
            ltk: [0x11; 16],
            key_size: 16,
            secure_connections: true,
            authenticated: true,
            peer_irk: Some([0x22; 16]),
            paired_by: 1000,
            name: "Écouteurs".into(),
        }
    }

    #[test]
    fn bond_record_round_trip_and_refusals() {
        let bond = sample_bond();
        let raw = bond.encode();
        let decoded = Bond::decode(&raw).unwrap();
        assert_eq!(decoded, bond);

        let mut bad_ver = raw.clone();
        bad_ver[0] = 2;
        assert_eq!(Bond::decode(&bad_ver), Err(DecodeError("unknown record version")));

        let mut bad_audio_flag = raw.clone();
        bad_audio_flag[1] = 0x20;
        assert_eq!(Bond::decode(&bad_audio_flag), Err(DecodeError("unknown flags")));

        let mut bad_key = raw.clone();
        bad_key[2] = 6;
        assert_eq!(validate_record_header(&bad_key), Err(DecodeError("bad key size")));

        let mut trunc = raw.clone();
        trunc.pop();
        assert_eq!(Bond::decode(&trunc), Err(DecodeError("bad name length")));
    }

    #[test]
    fn split_duplicates_prefers_ungranted_and_drops_mismatched_keys() {
        let mut a = sample_bond();
        a.audio_allowed = false;
        let b = sample_bond();
        let mut c = sample_bond();
        c.ltk[0] ^= 0xff;
        let (keep, drop) = split_duplicates(vec![([1; 16], a.clone()), ([2; 16], b)]);
        assert_eq!(keep.len(), 1);
        assert!(!keep[0].1.audio_allowed);
        assert_eq!(drop, vec![[2; 16]]);

        let (keep2, drop2) = split_duplicates(vec![([1; 16], a), ([3; 16], c)]);
        assert!(keep2.is_empty());
        assert_eq!(drop2.len(), 2);
    }
}

#[cfg(kani)]
mod verification {
    use crate::file::valid_hex_id_bytes;
    use crate::record::validate_record_header;
    use crate::Address;

    #[kani::proof]
    fn prove_validate_record_header_enforces_invariants() {
        let buf: [u8; 64] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let b = &buf[..len];
        if let Ok((flags, key_size, n)) = validate_record_header(b) {
            assert_eq!(b[0], 1);
            assert!(len == 54 + n && n <= 64);
            assert!((7..=16).contains(&key_size));
            assert_eq!(flags & !0x3F, 0);
            if flags & 0x20 != 0 {
                assert!(flags & 0x10 != 0);
            }
            assert!(b[3] <= 1);
            if flags & 8 != 0 {
                assert!(b[10] <= 1);
            }
        }
    }

    #[kani::proof]
    fn prove_address_resolvable_top_bits() {
        let kind: u8 = kani::any();
        let bytes: [u8; 6] = kani::any();
        let a = Address { kind, bytes };
        assert_eq!(a.is_resolvable(), kind == 1 && (bytes[5] >> 6) == 0b01);
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn prove_valid_hex_id_bytes_exact() {
        let buf: [u8; 32] = kani::any();
        if valid_hex_id_bytes(&buf) {
            let mut i = 0;
            while i < 32 {
                let c = buf[i];
                assert!((b'0'..=b'9').contains(&c) || (b'a'..=b'f').contains(&c));
                i += 1;
            }
        }
    }
}
