//! Wire protocol — length-prefixed JSON, mirrors jaild's shape.
//!
//! Spec: `docs/spec/atrium-volumes.md` §3.

use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read, Write};

use crate::VolumesError;

pub const MAX_FRAME_BYTES: u32 = 64 * 1024;
pub const MAX_TOKEN_LEN: usize = 128;
pub const MAX_MOUNT_AT_LEN: usize = 1024;
/// Maximum accepted `size_max` (fits signed 64-bit `off_t` / quota counters).
pub const MAX_VOLUME_SIZE_BYTES: u64 = i64::MAX as u64;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Provision(ProvisionRequest),
    Destroy(DestroyRequest),
    Status(StatusRequest),
    ListBackends,
    /// A persona's folders, encrypted in its key group (E4.6).
    PersonaFolders(PersonaFoldersRequest),
    /// A removed persona's folders: crypto-erased.
    EraseFolders(EraseFoldersRequest),
    /// A person's encrypted folders by persona, with each folder's quota
    /// domain: what Backup copies (backup.md §13.11). Read-only.
    GroupSources(GroupSourcesRequest),
    /// The end of a persona's restore from a backup disk (backup.md
    /// §15.10 step 5), or "Start fresh": its roots take no restore any more
    /// and its plain folders that waited move in at the next login.
    /// portcullisd sends it for horreumd, for the session's own person.
    RestoreFinished(RestoreFinishedRequest),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RestoreFinishedRequest {
    pub person:  String,
    /// `personal` for Personal.
    pub persona: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GroupSourcesRequest {
    pub person: String,
}

/// One persona's group: its volume, its folders' domains, and whether its
/// key is loaded (every folder open).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct GroupSource {
    /// `personal` for Personal.
    pub persona:     String,
    pub volume_uuid: String,
    pub group_id:    u64,
    pub open:        bool,
    pub folders:     Vec<SourceFolder>,
    /// The group came from a backup disk and its restore isn't finished.
    #[serde(default)]
    pub restore_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SourceFolder {
    pub path:   String,
    pub domain: u64,
    /// An empty root that takes one restore (the kernel's flag).
    #[serde(default)]
    pub restore_root: bool,
    /// The folder as atrium-volumes found it (`st_dev`, `st_ino`), for
    /// portcullisd to check the restore target it opens is this one.
    #[serde(default)]
    pub dev: u64,
    #[serde(default)]
    pub ino: u64,
}

/// tessera-encryption.md §5.4, E4.6: make `folders` (absolute paths, the
/// persona's) encrypted in the persona's key group, loading its key from
/// the person's Arca; new folders are `uid:gid` with `mode`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PersonaFoldersRequest {
    pub person:  String,
    /// `personal` for Personal.
    pub persona: String,
    pub folders: Vec<String>,
    pub uid:     u32,
    pub gid:     u32,
    pub mode:    u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EraseFoldersRequest {
    pub person:  String,
    pub persona: String,
    /// The person's home: its volume is scrubbed after (E5), since the
    /// persona's app data was deleted in the clear.
    #[serde(default)]
    pub home:    Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProvisionRequest {
    pub jail_name: String,
    pub volume:    VolumeSpec,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VolumeSpec {
    pub name:      String,
    pub kind:      VolumeKind,
    /// Operator-configured backend name; `None` = use the
    /// default-marked backend.
    #[serde(default)]
    pub backend:   Option<String>,
    pub mount_at:  String,
    pub mode:      u32,
    pub owner_uid: u32,
    pub owner_gid: u32,
    #[serde(default)]
    pub size_max:  Option<u64>,
    /// Dedup domain policy for the volume root (Tessera only;
    /// other backends ignore it). `None` = don't touch, i.e. the
    /// volume inherits whatever domain its parent tree is in.
    #[serde(default)]
    pub dedup_policy: Option<DedupPolicy>,
}

/// Tessera dedup-domain policy (`tessera-fs.md` §20.2). The values match
/// `TESSERA_DEDUP_*` in `tessera/format.h`; `salted` is deliberately absent
/// because the kmod rejects it (it changes the chunk hash, so it can only be
/// chosen at domain creation and nothing implements it).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DedupPolicy {
    /// Chunks dedup against every other tree on the volume. Maximum sharing;
    /// also means a writer can learn whether a chunk already exists elsewhere
    /// by watching free space (the existence oracle, §20.1).
    Global,
    /// A duplicate chunk still costs a full write; the losing extent goes to
    /// the dead-extent log and is reclaimed later. Closes the oracle at the
    /// cost of one write per duplicate.
    Deferred,
}

impl DedupPolicy {
    /// The `uint64_t` the `TESSERA_IOC_DEDUP_POLICY` ioctl takes.
    pub fn as_ioctl_arg(self) -> u64 {
        match self {
            DedupPolicy::Global   => 0,   // TESSERA_DEDUP_GLOBAL
            DedupPolicy::Deferred => 1,   // TESSERA_DEDUP_DEFERRED
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VolumeKind {
    Persistent,
    Tmpfs,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DestroyRequest {
    pub jail_name: String,
    pub volume:    String,
    /// Without this set true, atrium-volumes refuses; data is
    /// preserved by default per `storage.md` principle.
    #[serde(default)]
    pub really_yes: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StatusRequest {
    /// `None` = all jails.
    #[serde(default)]
    pub jail_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Ok,

    Provisioned        { host_path: String },
    AlreadyProvisioned { host_path: String },
    Destroyed,

    Status   { volumes: Vec<VolumeRecord> },
    Backends { backends: Vec<BackendInfo> },

    BackendUnavailable    { name: String, configured: Vec<String> },
    BackendDoesNotSupport { feature: String },

    /// `encrypted` false: the folders stay plain (not on Tessera, or no
    /// keys on this machine), and never were encrypted. `moved`: folders
    /// whose old files were moved in this time.
    /// `waiting`: plain folders left as they are for now because they are
    /// in use (something mounted in or from them); a later ask moves them.
    /// `restore_pending`: the persona's group came from a backup disk
    /// (backup.md §15.7): its roots stay empty for the restore, or "Start
    /// fresh"; a plain folder with files in it waits in `waiting`.
    FoldersReady {
        encrypted: bool,
        moved: Vec<String>,
        #[serde(default)]
        waiting: Vec<String>,
        #[serde(default)]
        restore_pending: bool,
    },
    /// A folder isn't in the group it must be in (§5.4 expected groups):
    /// don't hand it out.
    FoldersRefused { folder: String, detail: String },
    /// `erased` false: the persona had no encrypted folders.
    FoldersErased { erased: bool },
    /// RestoreFinished: `cleared` roots no longer take a restore.
    RestoreFinished { cleared: u32 },
    /// GroupSources: the person's groups that are as expected now. A
    /// folder that is missing, plain or not its group's own root is left
    /// out (and logged): it is not backed up as that group's.
    GroupSources { groups: Vec<GroupSource> },

    PolicyDenied { rule: String, detail: String },
    Error        { detail: String },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VolumeRecord {
    pub jail_name:        String,
    pub volume_name:      String,
    pub backend:          String,
    pub backend_kind:     String,
    pub host_path:        String,
    pub mount_at:         String,
    pub allocated_at_unix: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BackendInfo {
    pub name:     String,
    pub kind:     String,
    pub default:  bool,
    pub features: Vec<String>,
}

// -----------------------------------------------------------------
// Request & token validation (fail-closed before filesystem ops).
// -----------------------------------------------------------------

fn has_dotdot_bytes(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'.' && bytes[i + 1] == b'.' {
            return true;
        }
        i += 1;
    }
    false
}

/// Validate a jail, volume, or backend token: non-empty ASCII `[A-Za-z0-9._-]`,
/// bounded to `MAX_TOKEN_LEN`, never `"."` or `".."`, and never containing `".."`.
pub fn valid_volume_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_TOKEN_LEN
        && s != "."
        && s != ".."
        && !has_dotdot_bytes(s.as_bytes())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Validate a jail-internal mountpoint path: non-empty, bounded, absolute,
/// NUL-free, and free of `.` / `..` traversal components.
pub fn valid_mount_at(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MOUNT_AT_LEN || bytes[0] != b'/' {
        return false;
    }
    let mut seg_start = 1usize;
    let mut i = 1usize;
    while i <= bytes.len() {
        if i == bytes.len() || bytes[i] == b'/' {
            let seg_len = i - seg_start;
            if (seg_len == 1 && bytes[seg_start] == b'.')
                || (seg_len == 2 && bytes[seg_start] == b'.' && bytes[seg_start + 1] == b'.')
            {
                return false;
            }
            seg_start = i + 1;
        } else if bytes[i] == b'\0' {
            return false;
        }
        i += 1;
    }
    true
}

/// Pure pre-allocation check for inbound/outbound frame lengths (`1..=MAX_FRAME_BYTES`).
pub fn valid_frame_len(len: u32) -> bool {
    len != 0 && len <= MAX_FRAME_BYTES
}

/// Validate `size_max`: `None` (unbounded) or within `[0, MAX_VOLUME_SIZE_BYTES]`.
pub fn valid_size_max(size_max: Option<u64>) -> bool {
    size_max.is_none_or(|n| n <= MAX_VOLUME_SIZE_BYTES)
}

/// Pure, allocation-free validation of a volume provisioning spec.
pub fn validate_provision_fields(
    jail_name: &str,
    volume_name: &str,
    backend: Option<&str>,
    mount_at: &str,
    mode: u32,
    size_max: Option<u64>,
) -> Result<(), &'static str> {
    if !valid_volume_token(jail_name) {
        return Err("provision.invalid_jail_name");
    }
    if !valid_volume_token(volume_name) {
        return Err("provision.invalid_volume_name");
    }
    if let Some(b) = backend {
        if !valid_volume_token(b) {
            return Err("provision.invalid_backend");
        }
    }
    if !valid_mount_at(mount_at) {
        return Err("provision.invalid_mount_at");
    }
    if mode > 0o7777 {
        return Err("provision.invalid_mode");
    }
    if !valid_size_max(size_max) {
        return Err("provision.size_max_overflow");
    }
    Ok(())
}

/// Pure, allocation-free validation of a volume destroy target.
pub fn validate_destroy_fields(jail_name: &str, volume: &str) -> Result<(), &'static str> {
    if !valid_volume_token(jail_name) {
        return Err("destroy.invalid_jail_name");
    }
    if !valid_volume_token(volume) {
        return Err("destroy.invalid_volume_name");
    }
    Ok(())
}

/// Validate a `ProvisionRequest` before consulting policy or touching disk.
pub fn validate_provision_request(req: &ProvisionRequest) -> Result<(), VolumesError> {
    if let Err(rule) = validate_provision_fields(
        &req.jail_name,
        &req.volume.name,
        req.volume.backend.as_deref(),
        &req.volume.mount_at,
        req.volume.mode,
        req.volume.size_max,
    ) {
        let detail = match rule {
            "provision.invalid_jail_name" => format!("invalid jail_name {:?}", req.jail_name),
            "provision.invalid_volume_name" => format!("invalid volume name {:?}", req.volume.name),
            "provision.invalid_backend" => format!("invalid backend name {:?}", req.volume.backend),
            "provision.invalid_mount_at" => format!("invalid mount_at {:?}", req.volume.mount_at),
            "provision.invalid_mode" => format!("invalid mode {:#o}", req.volume.mode),
            _ => "size_max exceeds signed 64-bit quota limit".into(),
        };
        return Err(VolumesError::PolicyViolation { rule, detail });
    }
    Ok(())
}

/// Validate a `DestroyRequest` before looking up state or touching disk.
pub fn validate_destroy_request(req: &DestroyRequest) -> Result<(), VolumesError> {
    if let Err(rule) = validate_destroy_fields(&req.jail_name, &req.volume) {
        let detail = match rule {
            "destroy.invalid_jail_name" => format!("invalid jail_name {:?}", req.jail_name),
            _ => format!("invalid volume name {:?}", req.volume),
        };
        return Err(VolumesError::PolicyViolation { rule, detail });
    }
    Ok(())
}

// -----------------------------------------------------------------
// Length-prefixed framing (same as jaild).
// -----------------------------------------------------------------

pub fn read_frame<R: Read>(mut r: R) -> Result<Option<Vec<u8>>, VolumesError> {
    let mut len_buf = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        let Some(dst) = len_buf.get_mut(read..) else {
            return Err(VolumesError::Io(std::io::Error::new(
                ErrorKind::InvalidData,
                "frame header bounds error",
            )));
        };
        match r.read(dst) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(VolumesError::Io(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated frame length header",
                )));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(VolumesError::Io(e)),
        }
    }
    let len = u32::from_le_bytes(len_buf);
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(VolumesError::Io(std::io::Error::new(
            ErrorKind::InvalidData,
            format!("frame length out of bounds: {len} not in 1..={MAX_FRAME_BYTES}"),
        )));
    }
    let len_usize = usize::try_from(len).map_err(|_| {
        VolumesError::Io(std::io::Error::new(
            ErrorKind::InvalidData,
            "frame length exceeds usize",
        ))
    })?;
    let mut buf = vec![0u8; len_usize];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

pub fn write_frame<W: Write>(mut w: W, body: &[u8]) -> Result<(), VolumesError> {
    let len = u32::try_from(body.len()).map_err(|_| {
        VolumesError::Io(std::io::Error::new(
            ErrorKind::InvalidData,
            "outbound frame exceeds u32",
        ))
    })?;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(VolumesError::Io(std::io::Error::new(
            ErrorKind::InvalidData,
            format!("outbound frame length {len} not in 1..={MAX_FRAME_BYTES}"),
        )));
    }
    w.write_all(&len.to_le_bytes())?;
    w.write_all(body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_round_trip() {
        let req = Request::Ping;
        let body = serde_json::to_vec(&req).unwrap();
        let mut buf = Vec::new();
        write_frame(&mut buf, &body).unwrap();
        let mut r = std::io::Cursor::new(&buf);
        let got = read_frame(&mut r).unwrap().expect("frame");
        let _: Request = serde_json::from_slice(&got).unwrap();
    }

    #[test]
    fn provision_request_serde() {
        let req = Request::Provision(ProvisionRequest {
            jail_name: "mysqld".into(),
            volume: VolumeSpec {
                name:      "data".into(),
                kind:      VolumeKind::Persistent,
                backend:   Some("fast-db".into()),
                mount_at:  "/var/db/mysql".into(),
                mode:      0o700,
                owner_uid: 88,
                owner_gid: 88,
                size_max:  Some(100 * 1024 * 1024 * 1024),
                dedup_policy: Some(DedupPolicy::Deferred),
            },
        });
        let bytes = serde_json::to_vec(&req).unwrap();
        let back: Request = serde_json::from_slice(&bytes).unwrap();
        match back {
            Request::Provision(p) => {
                assert_eq!(p.jail_name, "mysqld");
                assert_eq!(p.volume.name, "data");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn validate_provision_rejects_traversal_and_invalid_fields() {
        let mut req = ProvisionRequest {
            jail_name: "mysqld".into(),
            volume: VolumeSpec {
                name: "data".into(),
                kind: VolumeKind::Persistent,
                backend: Some("default".into()),
                mount_at: "/var/db/mysql".into(),
                mode: 0o700,
                owner_uid: 88,
                owner_gid: 88,
                size_max: Some(1024),
                dedup_policy: None,
            },
        };
        assert!(validate_provision_request(&req).is_ok());

        for bad in ["", ".", "..", "a/b", "a\\b", "a\0b", "a b"] {
            req.jail_name = bad.into();
            assert!(validate_provision_request(&req).is_err(), "accepted jail_name {bad:?}");
        }
        req.jail_name = "mysqld".into();
        for bad in ["", ".", "..", "a/b", "a..b"] {
            req.volume.name = bad.into();
            assert!(validate_provision_request(&req).is_err(), "accepted volume name {bad:?}");
        }
        req.volume.name = "data".into();
        for bad in ["", "relative/path", "/a/../b", "/a/./b", "/a\0b"] {
            req.volume.mount_at = bad.into();
            assert!(validate_provision_request(&req).is_err(), "accepted mount_at {bad:?}");
        }
        req.volume.mount_at = "/var/db/mysql".into();
        req.volume.mode = 0o100_700;
        assert!(validate_provision_request(&req).is_err());
        req.volume.mode = 0o700;
        req.volume.size_max = Some(u64::MAX);
        assert!(validate_provision_request(&req).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_valid_volume_token_bounds() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: safe ASCII conversion without unsafe via std::str::from_utf8.
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if valid_volume_token(s) {
                assert!(!s.is_empty() && s.len() <= MAX_TOKEN_LEN);
                assert!(s != "." && s != ".." && !has_dotdot_bytes(s.as_bytes()));
            }
        }
        assert!(!valid_volume_token(""));
        assert!(!valid_volume_token("."));
        assert!(!valid_volume_token(".."));
        assert!(!valid_volume_token("a/b"));
        assert!(!valid_volume_token("a..b"));
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_valid_mount_at_and_size_max() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if valid_mount_at(s) {
                assert!(!s.is_empty() && s.len() <= MAX_MOUNT_AT_LEN);
                assert_eq!(s.as_bytes()[0], b'/');
            }
        }
        assert!(!valid_mount_at(""));
        assert!(!valid_mount_at("rel"));
        assert!(!valid_mount_at("/a/../b"));

        let has_sz: bool = kani::any();
        let sz: u64 = kani::any();
        let opt = if has_sz { Some(sz) } else { None };
        assert_eq!(valid_size_max(opt), !has_sz || sz <= MAX_VOLUME_SIZE_BYTES);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_validate_provision_and_destroy_requests() {
        let bad_jail: bool = kani::any();
        let bad_vol: bool = kani::any();
        let bad_backend: bool = kani::any();
        let bad_mount: bool = kani::any();
        let mode: u32 = kani::any();
        let size_val: u64 = kani::any();

        let jail = if bad_jail { ".." } else { "app1" };
        let vol = if bad_vol { "." } else { "data" };
        let backend = if bad_backend { Some("a/b") } else { Some("def") };
        let mount = if bad_mount { "rel" } else { "/data" };

        let expected_ok = !bad_jail
            && !bad_vol
            && !bad_backend
            && !bad_mount
            && mode <= 0o7777
            && size_val <= MAX_VOLUME_SIZE_BYTES;
        assert_eq!(
            validate_provision_fields(jail, vol, backend, mount, mode, Some(size_val)).is_ok(),
            expected_ok
        );

        let djail = if bad_jail { "" } else { "app1" };
        let dvol = if bad_vol { "a/b" } else { "data" };
        assert_eq!(
            validate_destroy_fields(djail, dvol).is_ok(),
            !bad_jail && !bad_vol
        );
    }

    #[kani::proof]
    fn prove_frame_bounds_reject_zero_and_oversized() {
        let len: u32 = kani::any();
        assert_eq!(valid_frame_len(len), len >= 1 && len <= MAX_FRAME_BYTES);
    }
}
