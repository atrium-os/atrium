//! Read-only FreeBSD ACPI power-supply sysctl probe (`hw.acpi.*`, `dev.acpi_lid.0.state`).

use crate::proto::AcpiSupplyState;

#[cfg(target_os = "freebsd")]
fn read_sysctl_i32(name: &str) -> Option<i32> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut val: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    // SAFETY: `cname` is NUL-terminated; `val` and `len` are valid writable stack locals.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            (&mut val as *mut i32).cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<i32>()).then_some(val)
}

/// Probe current AC/battery/lid state via FreeBSD sysctls.
///
/// Fails safe to AC-powered desktop defaults on hosts/VMs without ACPI battery
/// or lid devices.
pub fn read_supply_state(external_displays: u32, thermal_critical: bool) -> AcpiSupplyState {
    #[cfg(target_os = "freebsd")]
    {
        let on_ac = read_sysctl_i32("hw.acpi.acline").map_or(true, |v| v != 0);
        let bat_state = read_sysctl_i32("hw.acpi.battery.state");
        // FreeBSD ACPI_BATT_STAT_NOT_PRESENT == 0x07.
        let present = bat_state.is_some_and(|s| s >= 0 && (s & 0x07) != 0x07);
        let battery_charging = bat_state.is_some_and(|s| s >= 0 && (s & 0x02) != 0);
        let battery_percent = if present {
            read_sysctl_i32("hw.acpi.battery.life")
                .filter(|&p| (0..=100).contains(&p))
                .and_then(|p| u8::try_from(p).ok())
        } else {
            None
        };
        let lid_open = read_sysctl_i32("dev.acpi_lid.0.state").map_or(true, |v| v != 0);
        AcpiSupplyState {
            on_ac,
            battery_percent,
            battery_charging,
            lid_open,
            external_displays,
            thermal_critical,
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        AcpiSupplyState {
            external_displays,
            thermal_critical,
            ..AcpiSupplyState::default()
        }
    }
}
