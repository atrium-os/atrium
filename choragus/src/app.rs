//! Capability bits and the wire role ⟷ policy role mapping.

use crate::policy::Role;
use lyra_protocol::wire;

/// What a connection may do (lyra-v1.md §4): its user's grant, capped by the
/// socket it reached ([`crate::identity`]).
pub const CAP_AUDIO: u8 = 1;
pub const CAP_MICROPHONE: u8 = 2;
pub const CAP_MONITOR: u8 = 4;
/// The volume UI: other apps' levels, the master, the output. No samples.
pub const CAP_CONTROL: u8 = 8;
/// Now-playing and the media keys (atrium-player-pip-keys.md §4): read and
/// steer the active media session. No samples, no levels.
pub const CAP_MEDIA: u8 = 0x10;
/// An output device driver (vinculum-audio; lyra-external-device.md): adds
/// an output and reads its mix. No other app's samples or levels.
pub const CAP_DEVICE: u8 = 0x20;
/// Not a grant: marks `_moderamen`'s Game Mode control socket among the listeners.
pub const CAP_GAMEMODE: u8 = 0x40;
/// Not a grant: marks limend's attribution socket among the listeners.
pub const CAP_ATTRIBUTION: u8 = 0x80;

/// Human-readable names of the set capability bits, for logs.
pub fn cap_names(bits: u8) -> Vec<&'static str> {
    let mut v = Vec::new();
    if bits & CAP_AUDIO != 0 { v.push("audio"); }
    if bits & CAP_MICROPHONE != 0 { v.push("microphone"); }
    if bits & CAP_MONITOR != 0 { v.push("audio_monitor"); }
    if bits & CAP_CONTROL != 0 { v.push("audio_control"); }
    if bits & CAP_MEDIA != 0 { v.push("media_control"); }
    if bits & CAP_DEVICE != 0 { v.push("audio_device"); }
    v
}

pub fn role_from_wire(r: wire::Role) -> Role {
    match r {
        wire::Role::Media => Role::Media,
        wire::Role::Communication => Role::Communication,
        wire::Role::Notification => Role::Notification,
        wire::Role::Game => Role::Game,
        wire::Role::Pro => Role::Pro,
        wire::Role::Alarm => Role::Alarm,
        wire::Role::Music => Role::Music,
    }
}
