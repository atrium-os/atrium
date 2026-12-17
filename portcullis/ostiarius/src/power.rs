//! Privileged power, sleep, backlight, and scheduler sysctl actuation (D1, D2).
//!
//! `ostiarius` runs as `_ostiarius` with controlled device/sysctl access and acts
//! as the privileged actuator for power requests from `moderamend` (`_moderamen`,
//! unprivileged), `vestibulum`, and authorized session controls.

#[cfg(target_os = "freebsd")]
use std::ffi::CString;
#[cfg(target_os = "freebsd")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "freebsd")]
use std::process::Command;

/// Maximum valid `kern.sched.power_policy` posture (`0 = powersave .. 10 = performance`).
pub const MAX_POWER_POLICY: u8 = 10;

/// Maximum valid panel backlight percentage (`0..=100`).
pub const MAX_BACKLIGHT_PERCENT: u8 = 100;

/// Maximum accepted `kern.sched.energy_cap_mw` value (10 kW sanity bound; `0` disables).
pub const MAX_ENERGY_CAP_MW: u64 = 10_000_000;

/// Default FreeBSD panel backlight device (`dev/backlight(9)`).
pub const DEFAULT_BACKLIGHT_DEV: &str = "/dev/backlight/backlight0";

/// Default peer UID for `_moderamen`.
pub const DEFAULT_MODERAMEN_UID: u32 = 65059;

const BACKLIGHT_MAX_LEVELS: usize = 100;

#[repr(C)]
#[derive(Clone, Copy)]
struct BacklightProps {
    brightness: u32,
    nlevels: u32,
    levels: [u32; BACKLIGHT_MAX_LEVELS],
}

const _: () = assert!(std::mem::size_of::<BacklightProps>() == 408);

const IOC_INOUT: u64 = 0xc000_0000;

const fn iowr<T>(group: u8, num: u8) -> u64 {
    let sz = std::mem::size_of::<T>() & 0x1fff;
    IOC_INOUT | ((sz as u64) << 16) | ((group as u64) << 8) | (num as u64)
}

#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
const BACKLIGHTGETSTATUS: u64 = iowr::<BacklightProps>(b'G', 0);
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
const BACKLIGHTUPDATESTATUS: u64 = iowr::<BacklightProps>(b'G', 1);

/// Validate `power_policy` (`0..=10`).
pub fn validate_power_policy(policy: u8) -> Result<u8, String> {
    if policy > MAX_POWER_POLICY {
        Err(format!("power_policy {policy} out of 0..={MAX_POWER_POLICY}"))
    } else {
        Ok(policy)
    }
}

/// Validate backlight brightness percentage (`0..=100`).
pub fn validate_backlight_percent(percent: u8) -> Result<u8, String> {
    if percent > MAX_BACKLIGHT_PERCENT {
        Err(format!(
            "backlight percent {percent} out of 0..={MAX_BACKLIGHT_PERCENT}"
        ))
    } else {
        Ok(percent)
    }
}

/// Validate federation energy cap in milliwatts (`0..=MAX_ENERGY_CAP_MW`).
pub fn validate_energy_cap_mw(cap_mw: u64) -> Result<u64, String> {
    if cap_mw > MAX_ENERGY_CAP_MW {
        Err(format!(
            "energy_cap_mw {cap_mw} exceeds maximum {MAX_ENERGY_CAP_MW}"
        ))
    } else {
        Ok(cap_mw)
    }
}

/// Return the authorized `_moderamen` UID (`$OSTIARIUS_MODERAMEN_UID` or `65059`).
pub fn configured_moderamen_uid() -> u32 {
    std::env::var("OSTIARIUS_MODERAMEN_UID")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&uid| uid > 0)
        .unwrap_or(DEFAULT_MODERAMEN_UID)
}

/// Privileged host power/sleep/backlight/sysctl actuator seam.
pub trait PowerActuator: Send {
    fn set_power_policy(&mut self, policy: u8) -> Result<(), String>;
    fn set_energy_cap_mw(&mut self, cap_mw: u64) -> Result<(), String>;
    fn set_backlight(&mut self, percent: u8) -> Result<(), String>;
    fn get_backlight(&self) -> Result<u8, String>;
    fn suspend(&mut self) -> Result<(), String>;
    fn reboot(&mut self) -> Result<(), String>;
    fn shutdown(&mut self) -> Result<(), String>;
}

/// Production FreeBSD host power actuator (`sysctlbyname`, `/dev/backlight/*`, `acpiconf`, `shutdown`).
#[derive(Debug, Clone)]
pub struct SystemPowerActuator {
    backlight_dev: String,
}

impl SystemPowerActuator {
    pub fn new(backlight_dev: impl Into<String>) -> Self {
        Self {
            backlight_dev: backlight_dev.into(),
        }
    }

    pub fn from_env() -> Self {
        let dev = std::env::var("OSTIARIUS_BACKLIGHT_DEV")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_BACKLIGHT_DEV.to_string());
        Self::new(dev)
    }
}

impl Default for SystemPowerActuator {
    fn default() -> Self {
        Self::from_env()
    }
}

#[cfg(target_os = "freebsd")]
fn sysctl_write<T>(name: &str, value: &T) -> Result<(), String> {
    let cname = CString::new(name).map_err(|_| format!("invalid sysctl name {name:?}"))?;
    // SAFETY: `cname` is NUL-terminated and `value` points to an initialized `T`
    // valid for `size_of::<T>()` bytes while `oldp` is NULL.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            (value as *const T).cast::<libc::c_void>(),
            std::mem::size_of::<T>(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("sysctl {name}: {}", std::io::Error::last_os_error()))
    }
}

#[cfg(target_os = "freebsd")]
fn open_backlight(path: &str, flags: libc::c_int) -> Result<OwnedFd, String> {
    let cpath = CString::new(path).map_err(|_| "NUL byte in backlight device path".to_string())?;
    // SAFETY: `cpath` is a valid NUL-terminated string; returned fd is checked >= 0 before wrapping.
    let fd = unsafe { libc::open(cpath.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(format!("open {path}: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `fd` is an owned descriptor returned by `open` above.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "freebsd")]
fn run_status(prog: &str, args: &[&str]) -> Result<(), String> {
    let status = Command::new(prog)
        .args(args)
        .status()
        .map_err(|e| format!("{prog}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{prog} exited with {status}"))
    }
}

impl PowerActuator for SystemPowerActuator {
    fn set_power_policy(&mut self, policy: u8) -> Result<(), String> {
        let valid = validate_power_policy(policy)?;
        #[cfg(target_os = "freebsd")]
        {
            let v = i32::from(valid);
            sysctl_write("kern.sched.power_policy", &v)
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = valid;
            Err("set_power_policy requires FreeBSD host".into())
        }
    }

    fn set_energy_cap_mw(&mut self, cap_mw: u64) -> Result<(), String> {
        let valid = validate_energy_cap_mw(cap_mw)?;
        #[cfg(target_os = "freebsd")]
        {
            sysctl_write("kern.sched.energy_cap_mw", &valid)
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = valid;
            Err("set_energy_cap_mw requires FreeBSD host".into())
        }
    }

    fn set_backlight(&mut self, percent: u8) -> Result<(), String> {
        let valid = validate_backlight_percent(percent)?;
        #[cfg(target_os = "freebsd")]
        {
            let fd = open_backlight(&self.backlight_dev, libc::O_RDWR)?;
            let mut props = BacklightProps {
                brightness: u32::from(valid),
                nlevels: 0,
                levels: [0u32; BACKLIGHT_MAX_LEVELS],
            };
            // SAFETY: `fd` is an open backlight cdev and `props` matches FreeBSD's
            // `struct backlight_props` layout (`_IOWR('G', 1, struct backlight_props)`).
            let rc = unsafe { libc::ioctl(fd.as_raw_fd(), BACKLIGHTUPDATESTATUS as _, &mut props) };
            if rc < 0 {
                Err(format!(
                    "backlight update {}: {}",
                    self.backlight_dev,
                    std::io::Error::last_os_error()
                ))
            } else {
                Ok(())
            }
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = (valid, &self.backlight_dev);
            Err("set_backlight requires FreeBSD host".into())
        }
    }

    fn get_backlight(&self) -> Result<u8, String> {
        #[cfg(target_os = "freebsd")]
        {
            let fd = open_backlight(&self.backlight_dev, libc::O_RDONLY)?;
            let mut props = BacklightProps {
                brightness: 0,
                nlevels: 0,
                levels: [0u32; BACKLIGHT_MAX_LEVELS],
            };
            // SAFETY: `fd` is an open backlight cdev and `props` matches FreeBSD's
            // `struct backlight_props` layout (`_IOWR('G', 0, struct backlight_props)`).
            let rc = unsafe { libc::ioctl(fd.as_raw_fd(), BACKLIGHTGETSTATUS as _, &mut props) };
            if rc < 0 {
                return Err(format!(
                    "backlight status {}: {}",
                    self.backlight_dev,
                    std::io::Error::last_os_error()
                ));
            }
            u8::try_from(props.brightness.min(u32::from(MAX_BACKLIGHT_PERCENT)))
                .map_err(|_| "backlight brightness overflow".to_string())
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = &self.backlight_dev;
            Err("get_backlight requires FreeBSD host".into())
        }
    }

    fn suspend(&mut self) -> Result<(), String> {
        #[cfg(target_os = "freebsd")]
        {
            match run_status("/usr/sbin/acpiconf", &["-s", "3"]) {
                Ok(()) => Ok(()),
                Err(first_err) => run_status("/usr/sbin/zzz", &[])
                    .map_err(|fallback_err| format!("{first_err}; fallback {fallback_err}")),
            }
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            Err("suspend requires FreeBSD host".into())
        }
    }

    fn reboot(&mut self) -> Result<(), String> {
        #[cfg(target_os = "freebsd")]
        {
            run_status("/sbin/shutdown", &["-r", "now"])
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            Err("reboot requires FreeBSD host".into())
        }
    }

    fn shutdown(&mut self) -> Result<(), String> {
        #[cfg(target_os = "freebsd")]
        {
            run_status("/sbin/shutdown", &["-p", "now"])
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            Err("shutdown requires FreeBSD host".into())
        }
    }
}
