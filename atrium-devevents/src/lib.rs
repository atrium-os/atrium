//! atrium-devevents — cross-BSD device hotplug events.
//!
//! Each BSD invented its own hotplug event channel:
//!
//!   FreeBSD   — `/var/run/devd.seqpacket.pipe`, line-format messages
//!               from `devd(8)` (a userspace daemon that parses kernel
//!               newbus events and republishes them).
//!   OpenBSD   — `/dev/hotplug`, raw `struct hotplug_event` from the
//!               kernel; no daemon involved.
//!   NetBSD    — `/dev/drvctl` events, similar to OpenBSD.
//!   DragonFly — same shape as FreeBSD's devd.
//!
//! This crate exposes a uniform `DeviceWatcher` over those backends.
//! Consumers (frescod's input reader, future audio server) subscribe
//! once and react to `Event::Added { devnode }` / `Event::Removed`
//! without caring which BSD they're running on.
//!
//! Naming-wise: deliberately not `atrium-udev` or `atrium-devd` —
//! both carry baggage from the systems they're modelled after. The
//! BSDs already produce the events; this crate is just a parser.

#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(target_os = "freebsd")]
mod freebsd;

pub mod acpi;
pub mod devctl;
pub mod hidclass;
pub mod hidowner;

pub use acpi::AcpiEvent;
#[cfg(target_os = "freebsd")]
pub use freebsd::DeviceWatcher;

/// One device-state change. `devnode` is the absolute path the
/// consumer should `open(2)` (e.g. `"/dev/hidraw0"`). `Acpi` carries
/// structured ACPI notifications (`ACAD`, `CMBAT`, `Lid`, `Button`,
/// `Thermal`, `Suspend`, `Resume`). `Other` surfaces unparsed messages
/// for diagnostics — production consumers can ignore it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Added   { devnode: String },
    Removed { devnode: String },
    Acpi    (AcpiEvent),
    Other   { raw: String },
}

// Only a FreeBSD backend exists: elsewhere `DeviceWatcher` is absent, so a
// consumer fails to build, while the portable parts (`hidclass`) build and
// test anywhere.
