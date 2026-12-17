//! Peer authentication for `moderamend-wm.sock` (`docs/spec/game-mode.md` §§2.1, 11).
//!
//! Every connecting peer is verified via kernel credentials (`getpeereid` /
//! `SO_PEERCRED`), the Portcullis launch registry (`AppRegistry::is_session(uid)`
//! and `app_id == "org.atrium.forum-wm"`), and Ostiarius's authoritative
//! unlocked seat (`ACTIVE_SESSION` + `session-locked`).

use std::fmt;
use std::os::fd::RawFd;
use std::path::Path;

use portcullis_peer::AppRegistry;

use crate::proto::{valid_owner, FORUM_WM_APP_ID};
use crate::seat::{self, SeatState};

/// Authenticated `forum-wm` session peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmPeer {
    pub uid: u32,
    pub owner: String,
    pub app_id: String,
}

/// Reasons a peer connection or request on `moderamend-wm.sock` is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    PeerCredFailed(String),
    RegistryUnavailable(String),
    UnknownPeerUid(u32),
    NotSessionComponent(u32),
    UnexpectedAppId(String),
    InvalidOwnerToken,
    SeatLocked,
    InactiveSeatOwner,
    SeatUnavailable,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerCredFailed(e) => write!(f, "peer credential check failed: {e}"),
            Self::RegistryUnavailable(e) => write!(f, "app registry unavailable: {e}"),
            Self::UnknownPeerUid(uid) => write!(f, "uid {uid} is not in launch registry"),
            Self::NotSessionComponent(uid) => {
                write!(f, "uid {uid} is not a declared session component")
            }
            Self::UnexpectedAppId(app) => {
                write!(f, "app_id {app:?} is not authorized on moderamend-wm.sock")
            }
            Self::InvalidOwnerToken => write!(f, "invalid owner token in registry"),
            Self::SeatLocked => write!(f, "active seat is locked"),
            Self::InactiveSeatOwner => write!(f, "peer owner does not hold active seat"),
            Self::SeatUnavailable => write!(f, "authoritative active seat unavailable"),
        }
    }
}

impl std::error::Error for AuthError {}

/// Authenticate a connected Unix socket peer using `getpeereid(2)` (or
/// `SO_PEERCRED` on Linux host builds), the Portcullis launch registry, and the
/// authoritative unlocked seat.
pub fn authenticate_wm_connection(
    fd: RawFd,
    registry_path: &Path,
    seat_path: &Path,
) -> Result<WmPeer, AuthError> {
    let (uid, _gid) =
        portcullis_peer::uid_gid(fd).map_err(|e| AuthError::PeerCredFailed(e.to_string()))?;
    authenticate_wm_uid(uid, registry_path, seat_path)
}

/// Authenticate a specific kernel `uid` against `registry_path` and `seat_path`.
pub fn authenticate_wm_uid(
    uid: u32,
    registry_path: &Path,
    seat_path: &Path,
) -> Result<WmPeer, AuthError> {
    let reg_str = registry_path
        .to_str()
        .ok_or_else(|| AuthError::RegistryUnavailable("non-utf8 registry path".into()))?;
    let registry =
        AppRegistry::load(reg_str).map_err(|e| AuthError::RegistryUnavailable(e.to_string()))?;
    authenticate_wm_uid_in_registry(uid, &registry, seat_path)
}

/// Authenticate `uid` using an already-loaded `AppRegistry` and `seat_path`.
pub fn authenticate_wm_uid_in_registry(
    uid: u32,
    registry: &AppRegistry,
    seat_path: &Path,
) -> Result<WmPeer, AuthError> {
    if uid == 0 {
        return Err(AuthError::NotSessionComponent(uid));
    }
    let Some((owner, app_id)) = registry.resolve(uid) else {
        return Err(AuthError::UnknownPeerUid(uid));
    };
    if !registry.is_session(uid) {
        return Err(AuthError::NotSessionComponent(uid));
    }
    if app_id != FORUM_WM_APP_ID {
        return Err(AuthError::UnexpectedAppId(app_id.to_string()));
    }
    if !valid_owner(owner) {
        return Err(AuthError::InvalidOwnerToken);
    }

    match seat::state_for(seat_path, owner) {
        SeatState::ActiveUnlocked => Ok(WmPeer {
            uid,
            owner: owner.to_string(),
            app_id: app_id.to_string(),
        }),
        SeatState::ActiveLocked => Err(AuthError::SeatLocked),
        SeatState::OtherUser => Err(AuthError::InactiveSeatOwner),
        SeatState::Unavailable => Err(AuthError::SeatUnavailable),
    }
}

/// Access level granted on `moderamend-power.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAccess {
    /// Any registered app owned by the active unlocked seat user: may query
    /// status and manage its own `DisplayBlank` / `SystemSleep` inhibitor leases.
    InhibitOnly,
    /// Trusted shell / settings / lock UI (`forum-bar`, `forum-wm`, `curia`,
    /// `vestibulum`, or `root`): may also adjust posture, timeouts, and trigger
    /// lock/suspend/reboot/shutdown.
    Control,
}

/// Authenticated peer on `moderamend-power.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerPeer {
    pub uid: u32,
    pub owner: String,
    pub app_id: String,
    pub access: PowerAccess,
}

const TRUSTED_POWER_CONTROL_APPS: &[&str] = &[
    "org.atrium.forum-bar",
    "org.atrium.forum-wm",
    "org.atrium.curia",
];

/// Authenticate a connected Unix socket peer on `moderamend-power.sock`.
pub fn authenticate_power_connection(
    fd: RawFd,
    registry_path: &Path,
    seat_path: &Path,
) -> Result<PowerPeer, AuthError> {
    let (uid, _gid) =
        portcullis_peer::uid_gid(fd).map_err(|e| AuthError::PeerCredFailed(e.to_string()))?;
    let reg_str = registry_path
        .to_str()
        .ok_or_else(|| AuthError::RegistryUnavailable("non-utf8 registry path".into()))?;
    let registry =
        AppRegistry::load(reg_str).map_err(|e| AuthError::RegistryUnavailable(e.to_string()))?;
    authenticate_power_uid_in_registry(uid, &registry, seat_path)
}

/// Authenticate `uid` on `moderamend-power.sock` against `registry` and `seat_path`.
pub fn authenticate_power_uid_in_registry(
    uid: u32,
    registry: &AppRegistry,
    seat_path: &Path,
) -> Result<PowerPeer, AuthError> {
    if uid == 0 {
        return Ok(PowerPeer {
            uid,
            owner: "root".into(),
            app_id: "root".into(),
            access: PowerAccess::Control,
        });
    }
    let Some((owner, app_id)) = registry.resolve(uid) else {
        return Err(AuthError::UnknownPeerUid(uid));
    };
    if !valid_owner(owner) {
        return Err(AuthError::InvalidOwnerToken);
    }

    // `vestibulum` (`_login`) acts on the lock/login screen while the seat is locked or empty.
    if app_id == "org.atrium.vestibulum" && owner == "_login" && registry.is_session(uid) {
        return Ok(PowerPeer {
            uid,
            owner: owner.to_string(),
            app_id: app_id.to_string(),
            access: PowerAccess::Control,
        });
    }

    let is_control_app = registry.is_session(uid) && TRUSTED_POWER_CONTROL_APPS.contains(&app_id);
    match seat::state_for(seat_path, owner) {
        SeatState::ActiveUnlocked => Ok(PowerPeer {
            uid,
            owner: owner.to_string(),
            app_id: app_id.to_string(),
            access: if is_control_app {
                PowerAccess::Control
            } else {
                PowerAccess::InhibitOnly
            },
        }),
        SeatState::ActiveLocked => Err(AuthError::SeatLocked),
        SeatState::OtherUser => Err(AuthError::InactiveSeatOwner),
        SeatState::Unavailable => Err(AuthError::SeatUnavailable),
    }
}
