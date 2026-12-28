//! The host identity a jailed app sees.
//!
//! ★★★ NEVER THE REAL MACHINE'S (portcullis.md §9.1c). A jail created without
//! host parameters reports hostid 0 and an all-zero host UUID — identical on
//! every machine, which breaks anything that keys a licence to the host
//! (FlexLM's `lmhostid` and kin) — and passing the real values through would
//! hand every app a stable machine fingerprint to correlate with every other
//! app. Decided: every app gets a SYNTHETIC identity, and no capability exposes
//! the real one.
//!
//! The synthetic identity is `HMAC-SHA256(machine secret, app id)`:
//!
//!   - **stable** — the same app on the same machine gets the same hostid and
//!     UUID across launches and reboots, so a licence activated against it
//!     keeps working;
//!   - **machine-bound** — the secret is per machine, so a node-locked licence
//!     is still node-locked;
//!   - **per app** — two apps cannot compare identities to learn they share a
//!     machine;
//!   - **unrelated to the real machine** — nothing is derived from real
//!     hardware or the host's own hostid.
//!
//! The secret is 32 random bytes in a root-only file, created on first use.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Where the machine secret lives. Root-only; see [`load_or_create_secret`].
pub const SECRET_PATH: &str = "/var/db/atrium/host-identity.key";

/// Domain label: a derivation for any other purpose must never collide with
/// this one, even from the same secret and input.
const DOMAIN: &[u8] = b"atrium-host-identity/v1\0";
/// The MAC has its own label, so it shares no bits with the hostid/UUID —
/// knowing one tells an app nothing about the other.
const MAC_DOMAIN: &[u8] = b"atrium-host-mac/v1\0";

/// What a jail is told about its host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostIdentity {
    /// `host.hostid` — what `gethostid(3)` returns inside. Never 0.
    pub hostid: u32,
    /// `host.hostuuid` — RFC 9562 layout, version 8 (vendor-specific).
    pub hostuuid: String,
    /// The MAC of the app's own interface when it has network (network.md
    /// §0): locally administered, unicast (`x2:…`), so it can never collide
    /// with a vendor-assigned address — and never the real NIC's.
    pub mac: String,
}

fn uuid_v8_bytes(digest16: [u8; 16]) -> [u8; 16] {
    let mut u = digest16;
    u[6] = (u[6] & 0x0f) | 0x80; // version 8: custom
    u[8] = (u[8] & 0x3f) | 0x80; // RFC variant
    u
}

fn nonzero_hostid(bytes: [u8; 4]) -> u32 {
    let raw = u32::from_be_bytes(bytes);
    if raw == 0 { 1 } else { raw }
}

fn local_unicast_mac_bytes(digest6: [u8; 6]) -> [u8; 6] {
    let mut out = digest6;
    // Locally administered (bit 1 set), unicast (bit 0 clear).
    out[0] = (out[0] & 0xfc) | 0x02;
    out
}

fn hex_lower_bytes<const N: usize, const M: usize>(bytes: &[u8; N]) -> [u8; M] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; M];
    for (i, &b) in bytes.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    out
}

/// Derive the identity for `app_id` from the machine secret. Pure.
pub fn derive(secret: &[u8; 32], app_id: &str) -> HostIdentity {
    let mac = hmac_sha256(secret, &[DOMAIN, app_id.as_bytes()].concat());
    let mut raw16 = [0u8; 16];
    raw16.copy_from_slice(&mac[..16]);
    let u = uuid_v8_bytes(raw16);
    let hex_bytes: [u8; 32] = hex_lower_bytes(&u);
    let hex = std::str::from_utf8(&hex_bytes).expect("HEX table is ASCII");
    let hostuuid = format!("{}-{}-{}-{}-{}",
        &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]);
    // ★ Never 0: hostid 0 is what an un-configured jail reports, and licence
    // managers commonly treat it as "no hostid".
    let hostid = nonzero_hostid([mac[16], mac[17], mac[18], mac[19]]);
    let m = hmac_sha256(secret, &[MAC_DOMAIN, app_id.as_bytes()].concat());
    let mb = local_unicast_mac_bytes([m[0], m[1], m[2], m[3], m[4], m[5]]);
    let mac = format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", mb[0], mb[1], mb[2], mb[3], mb[4], mb[5]);
    HostIdentity { hostid, hostuuid, mac }
}

/// HMAC-SHA256 (RFC 2104) over `sha2`, so the one hash crate the tree already
/// audits is the only one involved.
fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    k[..32].copy_from_slice(key);
    let ipad: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    let inner = Sha256::new().chain_update(&ipad).chain_update(msg).finalize();
    Sha256::new().chain_update(&opad).chain_update(inner).finalize().into()
}

/// Load the machine secret, creating it on first use.
///
/// ★ Refused, not repaired, if the file exists but is not exactly 32 bytes,
/// owned by root, mode 0600. A secret that other users could read would let
/// them compute every app's identity; one that has been truncated or replaced
/// would silently change every app's identity and invalidate every licence
/// bound to it — both are for a human to look at, not for this to paper over.
pub fn load_or_create_secret(path: &Path) -> io::Result<[u8; 32]> {
    load_or_create_owned(path, 0)
}

/// As above, for a file that `owner` must own.
fn load_or_create_owned(path: &Path, owner: u32) -> io::Result<[u8; 32]> {
    match std::fs::File::open(path) {
        Ok(mut f) => {
            let md = f.metadata()?;
            if md.len() != 32 || md.uid() != owner || md.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!(
                    "{} must be 32 bytes, owned by uid {owner}, mode 0600 (is {} bytes, uid {}, mode {:o})",
                    path.display(), md.len(), md.uid(), md.permissions().mode() & 0o777)));
            }
            let mut s = [0u8; 32];
            f.read_exact(&mut s)?;
            clear_unplaced(path);
            Ok(s)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)?; }
            let mut s = [0u8; 32];
            fill_random(&mut s);
            // The secret appears under its name whole or not at all: a second
            // first launch, or a machine that lost power here, must never find
            // part of one. Whoever links first wins; the others read theirs.
            let fresh = unplaced_name(path);
            let placed = place_whole(&fresh, path, &s);
            let _ = std::fs::remove_file(&fresh);
            match placed {
                Ok(()) => Ok(s),
                // Another launch was first. It, or one after it, may have
                // cleared this one's file before it could be linked.
                Err(_) if path.exists() => load_or_create_owned(path, owner),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// Write `secret` to `fresh`, a name nobody else uses, and give the finished
/// file the name `path`. `AlreadyExists` when `path` is taken.
fn place_whole(fresh: &Path, path: &Path, secret: &[u8; 32]) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(fresh)?;
    f.write_all(secret)?;
    f.sync_all()?;
    std::fs::hard_link(fresh, path)?;
    match path.parent() {
        Some(dir) => std::fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

/// `NAME.<16 hex>.new`, beside `path`.
fn unplaced_name(path: &Path) -> PathBuf {
    let mut name = [0u8; 8];
    fill_random(&mut name);
    path.with_extension(format!("{:016x}.new", u64::from_ne_bytes(name)))
}

/// Remove secrets that a launch cut short wrote and never placed. Only once
/// `path` is there: until then such a file may be the one about to become it.
fn clear_unplaced(path: &Path) {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) else { return };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let middle = name.to_str().and_then(|n| n.strip_prefix(stem)?.strip_prefix('.')?.strip_suffix(".new"));
        if middle.is_some_and(|m| m.len() == 16 && m.bytes().all(|b| b.is_ascii_hexdigit())) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The consent key naming an app's inbound pf tables (network.md §0.1):
/// 16 hex of SHA-256 over a domain label and the app id. No machine secret —
/// the DIALER must derive the same key from the target's app id — and table
/// names are only visible to root on the host anyway.
pub fn consent_key(app_id: &str) -> String {
    let d = Sha256::new().chain_update(b"atrium-consent/v1\0").chain_update(app_id.as_bytes()).finalize();
    d[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The identity for `app_id` on this machine.
pub fn for_app(app_id: &str) -> io::Result<HostIdentity> {
    Ok(derive(&load_or_create_secret(Path::new(SECRET_PATH))?, app_id))
}

#[cfg(not(target_os = "linux"))]
fn fill_random(buf: &mut [u8]) {
    // SAFETY: arc4random_buf fills exactly `len` bytes and cannot fail.
    unsafe { libc::arc4random_buf(buf.as_mut_ptr().cast(), buf.len()) }
}

/// Linux (host tests only): the libc crate has no arc4random_buf for glibc, so
/// use getrandom(2), which blocks only until the pool is seeded.
#[cfg(target_os = "linux")]
fn fill_random(buf: &mut [u8]) {
    let mut off = 0;
    while off < buf.len() {
        // SAFETY: writes at most `len - off` bytes into the slice's tail.
        let n = unsafe { libc::getrandom(buf[off..].as_mut_ptr().cast(), buf.len() - off, 0) };
        if n > 0 {
            off += n as usize;
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            panic!("getrandom failed: {}", std::io::Error::last_os_error());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S1: [u8; 32] = [7u8; 32];
    const S2: [u8; 32] = [9u8; 32];

    /// Stable: a licence activated against it keeps working.
    #[test]
    fn same_app_same_machine_same_identity() {
        assert_eq!(derive(&S1, "org.x.cad"), derive(&S1, "org.x.cad"));
    }

    /// Per app: two apps cannot compare identities to learn they share a host.
    #[test]
    fn different_apps_get_unrelated_identities() {
        let (a, b) = (derive(&S1, "org.x.cad"), derive(&S1, "org.y.eda"));
        assert_ne!(a.hostid, b.hostid);
        assert_ne!(a.hostuuid, b.hostuuid);
    }

    /// Machine-bound: another machine's secret gives another identity.
    #[test]
    fn different_machines_get_different_identities() {
        assert_ne!(derive(&S1, "org.x.cad"), derive(&S2, "org.x.cad"));
    }

    /// A well-formed version-8 UUID, and never the zero values an
    /// unconfigured jail reports.
    #[test]
    fn the_identity_is_well_formed_and_never_zero() {
        let id = derive(&S1, "org.x.cad");
        assert_ne!(id.hostid, 0);
        let u = &id.hostuuid;
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "8", "version nibble: {u}");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"), "variant: {u}");
        assert_ne!(u, "00000000-0000-0000-0000-000000000000");
    }

    /// The hand-built HMAC against an independent implementation:
    /// `printf hello | openssl dgst -sha256 -mac HMAC -macopt hexkey:07…07`.
    #[test]
    fn hmac_matches_openssl() {
        let got = hmac_sha256(&S1, b"hello");
        let hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, OPENSSL_HMAC_07_HELLO);
    }
    const OPENSSL_HMAC_07_HELLO: &str = "290af183d08286ae740dfed386724985dc666de6350a8df2e8520307ae2503ed";

    /// The MAC: locally administered unicast, stable, per app, per machine.
    #[test]
    fn the_mac_is_locally_administered_unicast_and_per_app() {
        let a = derive(&S1, "org.x.cad");
        let first = u8::from_str_radix(&a.mac[0..2], 16).unwrap();
        assert_eq!(first & 0x01, 0, "multicast bit set: {}", a.mac);
        assert_eq!(first & 0x02, 0x02, "not locally administered: {}", a.mac);
        assert_eq!(a.mac.len(), 17);
        assert_eq!(a.mac, derive(&S1, "org.x.cad").mac);
        assert_ne!(a.mac, derive(&S1, "org.y.eda").mac);
        assert_ne!(a.mac, derive(&S2, "org.x.cad").mac);
    }

    #[test]
    fn consent_keys_are_stable_hex16_per_app() {
        let k = consent_key("org.atrium.db");
        assert_eq!(k.len(), 16);
        assert!(k.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(k, consent_key("org.atrium.db"));
        assert_ne!(k, consent_key("org.atrium.web"));
    }

    #[test]
    fn a_secret_that_is_not_root_only_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("k");
        std::fs::write(&p, [1u8; 32]).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create_secret(&p).is_err());
    }

    #[test]
    fn first_launches_at_once_all_get_one_whole_secret() {
        let dir = std::env::temp_dir().join(format!("host-identity-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: geteuid takes nothing and cannot fail.
        let me = unsafe { libc::geteuid() };
        for round in 0..200 {
            let path = dir.join(format!("{round}.key"));
            let start = std::sync::Barrier::new(4);
            let got: Vec<_> = std::thread::scope(|s| {
                let all: Vec<_> = (0..4).map(|_| s.spawn(|| { start.wait(); load_or_create_owned(&path, me) })).collect();
                all.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let kept = std::fs::read(&path).unwrap();
            for g in got {
                assert_eq!(g.unwrap_or_else(|e| panic!("round {round}: {e}"))[..], kept[..]);
            }
        }
        let left = std::fs::read_dir(&dir).unwrap().filter(|f| f.as_ref().unwrap().path().extension().unwrap() == "new").count();
        assert_eq!(left, 0);

        // What a launch cut short left behind goes at the next one; a file
        // that is not such a leftover stays.
        let key = dir.join("0.key");
        let (old, other) = (dir.join("0.0123456789abcdef.new"), dir.join("0.notes.new"));
        std::fs::write(&old, [7; 32]).unwrap();
        std::fs::write(&other, "").unwrap();
        load_or_create_owned(&key, me).unwrap();
        assert!(!old.exists() && other.exists() && key.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_uuid_v8_bits_and_nonzero_hostid() {
        let raw: [u8; 16] = kani::any();
        let u = uuid_v8_bytes(raw);
        assert_eq!(u[6] >> 4, 8);
        assert_eq!(u[8] >> 6, 0b10);

        let hb: [u8; 4] = kani::any();
        let hid = nonzero_hostid(hb);
        assert_ne!(hid, 0);
        if hb != [0; 4] {
            assert_eq!(hid, u32::from_be_bytes(hb));
        }
    }

    #[kani::proof]
    fn prove_local_unicast_mac_and_hex16_invariants() {
        let raw_mac: [u8; 6] = kani::any();
        let mac = local_unicast_mac_bytes(raw_mac);
        assert_eq!(mac[0] & 0x01, 0);
        assert_eq!(mac[0] & 0x02, 0x02);
        assert_eq!(&mac[1..], &raw_mac[1..]);

        let raw8: [u8; 8] = kani::any();
        let hex: [u8; 16] = hex_lower_bytes(&raw8);
        for &b in &hex {
            assert!(matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        }
    }
}
