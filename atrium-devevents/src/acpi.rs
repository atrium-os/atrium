//! Structured FreeBSD ACPI `devd` notifications (`acpi_UserNotify` in `sys/dev/acpica/`).
//!
//! FreeBSD formats ACPI events on `/var/run/devd.seqpacket.pipe` as:
//!
//! ```text
//! !system=ACPI subsystem=<SS> type=<handle> notify=0x<hex>
//! ```
//!
//! Input is bounded by [`crate::devctl::parse_line`] (`MAX_LINE = 8192`) and
//! validated against strict subsystem/notify rules before returning [`AcpiEvent`].

use crate::devctl::{self, DevEvent};

/// Maximum accepted ACPI handle / thermal zone path length.
pub const MAX_ACPI_HANDLE_LEN: usize = 128;

const TZ_NOTIFY_CRITICAL: u8 = 0xcc;

/// Structured FreeBSD ACPI notification emitted via `devd(8)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpiEvent {
    AcAdapter { on_ac: bool },
    Battery { handle: String, notify: u8 },
    Lid { open: bool },
    PowerButton,
    SleepButton,
    Thermal { zone: String, notify: u8, critical: bool },
    Suspend { sleep_type: u8 },
    Resume { sleep_type: u8 },
}

fn handle_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ACPI_HANDLE_LEN
        && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

impl AcpiEvent {
    /// Extract an [`AcpiEvent`] from a parsed [`DevEvent`].
    pub fn from_dev_event(ev: &DevEvent) -> Option<Self> {
        let DevEvent::Notify {
            system,
            subsystem,
            kind,
            fields,
        } = ev
        else {
            return None;
        };
        if system != "ACPI" || !handle_ok(kind) {
            return None;
        }
        let notify_u32 = fields.hex("notify")?;
        let notify = u8::try_from(notify_u32).ok()?;

        match subsystem.as_str() {
            "ACAD" => match notify {
                0x00 => Some(Self::AcAdapter { on_ac: false }),
                0x01 => Some(Self::AcAdapter { on_ac: true }),
                _ => None,
            },
            "CMBAT" => Some(Self::Battery {
                handle: kind.clone(),
                notify,
            }),
            "Lid" => match notify {
                0x00 => Some(Self::Lid { open: false }),
                0x01 => Some(Self::Lid { open: true }),
                _ => None,
            },
            "Button" => match notify {
                0x00 => Some(Self::PowerButton),
                0x01 => Some(Self::SleepButton),
                _ => None,
            },
            "Thermal" => Some(Self::Thermal {
                zone: kind.clone(),
                notify,
                critical: notify == TZ_NOTIFY_CRITICAL,
            }),
            "Suspend" => Some(Self::Suspend { sleep_type: notify }),
            "Resume" => Some(Self::Resume { sleep_type: notify }),
            _ => None,
        }
    }

    /// Parse a raw FreeBSD `devd(8)` line into an [`AcpiEvent`].
    pub fn parse_devd_line(line: &str) -> Option<Self> {
        let ev = devctl::parse_line(line)?;
        Self::from_dev_event(&ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_supported_freebsd_acpi_events() {
        assert_eq!(
            AcpiEvent::parse_devd_line(
                "!system=ACPI subsystem=ACAD type=\\_SB_.PCI0.LPC_.EC__.AC__ notify=0x01"
            ),
            Some(AcpiEvent::AcAdapter { on_ac: true })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line("!system=ACPI subsystem=ACAD type=ACPI0003:00 notify=0x00"),
            Some(AcpiEvent::AcAdapter { on_ac: false })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line(
                "!system=ACPI subsystem=CMBAT type=\\_SB_.PCI0.LPC_.EC__.BAT0 notify=0x80"
            ),
            Some(AcpiEvent::Battery {
                handle: "\\_SB_.PCI0.LPC_.EC__.BAT0".into(),
                notify: 0x80,
            })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line(
                "!system=ACPI subsystem=CMBAT type=\\_SB_.PCI0.LPC_.EC__.BAT0 notify=0x81"
            ),
            Some(AcpiEvent::Battery {
                handle: "\\_SB_.PCI0.LPC_.EC__.BAT0".into(),
                notify: 0x81,
            })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line("!system=ACPI subsystem=Lid type=\\_SB_.LID_ notify=0x00"),
            Some(AcpiEvent::Lid { open: false })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line("!system=ACPI subsystem=Lid type=\\_SB_.LID_ notify=0x01"),
            Some(AcpiEvent::Lid { open: true })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line(
                "!system=ACPI subsystem=Button type=\\_SB_.PWRB notify=0x00"
            ),
            Some(AcpiEvent::PowerButton)
        );
        assert_eq!(
            AcpiEvent::parse_devd_line(
                "!system=ACPI subsystem=Button type=\\_SB_.SLPB notify=0x01"
            ),
            Some(AcpiEvent::SleepButton)
        );
        assert_eq!(
            AcpiEvent::parse_devd_line(
                "!system=ACPI subsystem=Thermal type=\\_TZ_.TZ00 notify=0x80"
            ),
            Some(AcpiEvent::Thermal {
                zone: "\\_TZ_.TZ00".into(),
                notify: 0x80,
                critical: false,
            })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line(
                "!system=ACPI subsystem=Thermal type=\\_TZ_.TZ00 notify=0xcc"
            ),
            Some(AcpiEvent::Thermal {
                zone: "\\_TZ_.TZ00".into(),
                notify: 0xcc,
                critical: true,
            })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line("!system=ACPI subsystem=Suspend type=\\ notify=0x03"),
            Some(AcpiEvent::Suspend { sleep_type: 3 })
        );
        assert_eq!(
            AcpiEvent::parse_devd_line("!system=ACPI subsystem=Resume type=\\ notify=0x03"),
            Some(AcpiEvent::Resume { sleep_type: 3 })
        );
    }

    #[test]
    fn rejects_invalid_or_non_acpi_events() {
        let too_long_handle = "A".repeat(MAX_ACPI_HANDLE_LEN + 1);
        let long_line = format!(
            "!system=ACPI subsystem=Thermal type={too_long_handle} notify=0x80"
        );
        for line in [
            "!system=DEVFS subsystem=CDEV type=CREATE cdev=hidraw0",
            "!system=ACPI subsystem=ACAD type=\\_SB_.AC__ notify=0x02",
            "!system=ACPI subsystem=Lid type=\\_SB_.LID_ notify=0x05",
            "!system=ACPI subsystem=Button type=\\_SB_.PWRB notify=0x02",
            "!system=ACPI subsystem=ACAD type=\\_SB_.AC__",
            "!system=ACPI subsystem=ACAD type=\\_SB_.AC__ notify=0x100",
            "!system=ACPI subsystem=ACAD type= notify=0x01",
            "!system=ACPI subsystem=Unknown type=\\_SB_.X notify=0x01",
            "+ugen0.4 at port=4 on uhub0",
            &long_line,
        ] {
            assert_eq!(AcpiEvent::parse_devd_line(line), None, "line: {line}");
        }
    }
}
