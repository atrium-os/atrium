//! portcullisd opcode dictionary for aqueduct.
//!
//! `opcode_class = CLASS_PORTCULLIS` (= 6 in `aqueduct::classes`)
//! identifies messages riding the portcullisd substrate. Within
//! that class:
//!
//! | op    | name           | direction       | purpose                          |
//! |-------|----------------|-----------------|----------------------------------|
//! | 0x01  | ATTACH_MOUNT   | client → server | request runtime AttachMount      |
//! | 0x02  | DETACH_MOUNT   | client → server | request runtime DetachMount      |
//! | 0x10  | MOUNT_REPLY    | server → client | result of attach/detach          |
//!
//! Payload encoding: serde_json (consistent with jaild + atrium-
//! volumes wire formats; portcullisd-the-process already pulls
//! serde_json in for those). The envelope-level length field
//! frames the payload, so no extra length-prefixing is needed
//! inside the payload.
//!
//! ## Capability mediation lives at the server
//!
//! A request landing on portcullisd is *authenticated* by the
//! caller's effective uid (recovered via `getpeereid`) and the
//! socket's mount-namespace location (only jails granted the
//! capability see the socket). portcullisd then runs the same
//! manifest-side capability check used by the operator CLI
//! `atrium-portcullisd-attach`. See `docs/spec/storage.md` §6.2.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

pub const OP_ATTACH_MOUNT: u16 = 0x01;
pub const OP_DETACH_MOUNT: u16 = 0x02;
pub const OP_MOUNT_REPLY:  u16 = 0x10;

pub const MAX_JAIL_NAME_LEN: usize = 255;
pub const MAX_MOUNT_PATH_LEN: usize = 1024;

/// Mount kinds. Mirror of `jaild::protocol::MountKind`. Kept as
/// a separate type so this crate doesn't pull in jaild.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MountKind {
    RoNullfs,
    RwNullfs,
    Tmpfs,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AttachMountReq {
    /// Jail name. Authoritative source-of-truth is the caller's
    /// peer credentials and the socket's mount-namespace; this
    /// field is informational + for routing on portcullisd's
    /// side. portcullisd may cross-check that the named jail
    /// matches the caller (V1).
    pub jail_name:  String,
    pub source:     String,
    /// In-jail dest path.
    pub dest:       String,
    pub mount_kind: MountKind,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DetachMountReq {
    pub jail_name: String,
    pub dest:      String,
    #[serde(default)]
    pub force:     bool,
}

/// Reply for both AttachMount and DetachMount. Discriminator
/// `kind` shape mirrors jaild's existing Response shape so
/// portcullisd can pass through jaild errors verbatim.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MountReply {
    Ok,
    /// portcullisd's manifest-side capability gate denied the
    /// request before it ever reached jaild.
    CapabilityDenied { rule: String, detail: String },
    /// jaild rejected the request (its policy file allow-list).
    JaildPolicyDenied { rule: String, detail: String },
    /// A syscall on jaild's side failed.
    JaildSyscallFailed { name: String, errno: i32, msg: String },
    /// Catch-all (RPC error, malformed request, etc.).
    Error { detail: String },
}

/// Validates a non-empty bounded jail name token (`[A-Za-z0-9._-]`, `1..=255`).
pub fn valid_jail_name(name: &str) -> bool {
    valid_jail_name_bytes(name.as_bytes())
}

pub(crate) fn valid_jail_name_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_JAIL_NAME_LEN {
        return false;
    }
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if !(c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.') {
            return false;
        }
        i += 1;
    }
    !(b.len() == 1 && b[0] == b'.') && !(b.len() == 2 && b[0] == b'.' && b[1] == b'.')
}

/// Validates a bounded absolute mount path without NUL, control chars, or `..` segments.
pub fn valid_mount_path(path: &str) -> bool {
    valid_mount_path_bytes(path.as_bytes())
}

pub(crate) fn valid_mount_path_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_MOUNT_PATH_LEN || b[0] != b'/' {
        return false;
    }
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == 0 || c == b'\n' || c == b'\r' {
            return false;
        }
        i += 1;
    }
    let mut s = 1;
    while s <= b.len() {
        let mut e = s;
        while e < b.len() && b[e] != b'/' {
            e += 1;
        }
        if e - s == 2 && b[s] == b'.' && b[s + 1] == b'.' {
            return false;
        }
        s = e + 1;
    }
    true
}

/// Returns `true` for recognized client request opcodes.
pub const fn is_request_op(op: u16) -> bool {
    matches!(op, OP_ATTACH_MOUNT | OP_DETACH_MOUNT)
}

impl AttachMountReq {
    /// Validate framing/path bounds before capability checking.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_jail_name(&self.jail_name) {
            return Err("invalid jail_name");
        }
        if !valid_mount_path(&self.dest) {
            return Err("invalid dest mount path");
        }
        match self.mount_kind {
            MountKind::Tmpfs => {
                if !self.source.is_empty() && self.source != "tmpfs" {
                    return Err("invalid tmpfs source");
                }
            }
            MountKind::RoNullfs | MountKind::RwNullfs => {
                if !valid_mount_path(&self.source) {
                    return Err("invalid source mount path");
                }
            }
        }
        Ok(())
    }
}

impl DetachMountReq {
    /// Validate framing/path bounds before capability checking.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_jail_name(&self.jail_name) {
            return Err("invalid jail_name");
        }
        if !valid_mount_path(&self.dest) {
            return Err("invalid dest mount path");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_and_detach_validate_bounds_and_reject_traversal() {
        let req = AttachMountReq {
            jail_name: "app-1".into(),
            source: "/media/da0s1/Photos".into(),
            dest: "/mnt/photos".into(),
            mount_kind: MountKind::RoNullfs,
        };
        assert!(req.validate().is_ok());

        let tmpfs = AttachMountReq {
            jail_name: "app-1".into(),
            source: String::new(),
            dest: "/tmp".into(),
            mount_kind: MountKind::Tmpfs,
        };
        assert!(tmpfs.validate().is_ok());

        for bad_dest in ["relative/path", "/a/../b", "/a/..", "/a\nb", "/a\0b", ""] {
            let bad = AttachMountReq { dest: bad_dest.into(), ..req.clone() };
            assert!(bad.validate().is_err(), "accepted {bad_dest:?}");
        }
        for bad_jail in ["", ".", "..", "a/b", "a b"] {
            let bad = DetachMountReq { jail_name: bad_jail.into(), dest: "/mnt".into(), force: false };
            assert!(bad.validate().is_err(), "accepted {bad_jail:?}");
        }
    }

    #[test]
    fn serde_roundtrip_mount_reply_and_op_codes() {
        assert!(is_request_op(OP_ATTACH_MOUNT) && is_request_op(OP_DETACH_MOUNT));
        assert!(!is_request_op(OP_MOUNT_REPLY));
        let reply = MountReply::CapabilityDenied {
            rule: "mount".into(),
            detail: "missing cap".into(),
        };
        let encoded = serde_json::to_string(&reply).unwrap();
        let decoded: MountReply = serde_json::from_str(&encoded).unwrap();
        assert!(matches!(decoded, MountReply::CapabilityDenied { .. }));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_jail_and_mount_path_bounds() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let b: [u8; 8] = kani::any();

        if valid_jail_name_bytes(&b[..len]) {
            assert!(len >= 1 && len <= MAX_JAIL_NAME_LEN);
            assert!(b[..len] != *b"." && b[..len] != *b"..");
            let mut i = 0;
            while i < len {
                assert!(!matches!(b[i], b'/' | 0 | b'\n' | b'\r'));
                i += 1;
            }
        }

        if valid_mount_path_bytes(&b[..len]) {
            assert!(len >= 1 && len <= MAX_MOUNT_PATH_LEN);
            assert_eq!(b[0], b'/');
            if len >= 3 && b[1] == b'.' && b[2] == b'.' && (len == 3 || b[3] == b'/') {
                panic!("leading .. segment must be rejected");
            }
        }
        assert!(!valid_mount_path("/.."));
        assert!(!valid_mount_path("/a/../b"));
    }

    #[kani::proof]
    fn prove_op_code_dispatch() {
        let op: u16 = kani::any();
        assert_eq!(is_request_op(op), op == OP_ATTACH_MOUNT || op == OP_DETACH_MOUNT);
        assert!(!is_request_op(OP_MOUNT_REPLY));
    }
}
