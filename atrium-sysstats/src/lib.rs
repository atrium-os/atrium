//! The machine's totals (docs/spec/system-monitor.md §3.1): sysctls any
//! uid may read, so System Monitor and `portcullis stats` read them
//! themselves. A value the system doesn't give is `None`, never 0.

/// CPU states per core in `kern.cp_times`: user, nice, system, interrupt, idle.
pub const CPUSTATES: usize = 5;
const IDLE: usize = 4;
/// Most cores read.
pub const MAX_CPUS: usize = 1024;
/// Most temperature sensors read.
pub const MAX_SENSORS: usize = 256;

/// One reading of the machine.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    /// `kern.cp_times`: [`CPUSTATES`] ticks per core.
    pub cp_times: Vec<u64>,
    pub physmem: Option<u64>,
    pub free_bytes: Option<u64>,
    pub boot_secs: Option<u64>,
    /// 1, 5 and 15 minutes.
    pub load: Option<[f64; 3]>,
    /// `kern.pressure.memory` where the kernel has it.
    pub memory_pressure: Option<u64>,
    /// Degrees Celsius per core, where the hardware reports them.
    pub temperatures: Vec<Option<f32>>,
    /// Battery charge, percent.
    pub battery: Option<u8>,
}

/// How busy each core was between two samples, 0.0 to 1.0. A core whose
/// ticks went backwards or didn't move is `None`.
pub fn busy(before: &[u64], after: &[u64]) -> Vec<Option<f32>> {
    before
        .chunks_exact(CPUSTATES)
        .zip(after.chunks_exact(CPUSTATES))
        .map(|(a, b)| {
            let d: Option<Vec<u64>> = a.iter().zip(b).map(|(x, y)| y.checked_sub(*x)).collect();
            let d = d?;
            let total: u64 = d.iter().sum();
            (total > 0).then(|| (total - d[IDLE]) as f32 / total as f32)
        })
        .collect()
}

/// All cores together, 0.0 to 1.0.
pub fn busy_all(before: &[u64], after: &[u64]) -> Option<f32> {
    let per: Vec<f32> = busy(before, after).into_iter().flatten().collect();
    (!per.is_empty()).then(|| per.iter().sum::<f32>() / per.len() as f32)
}

/// CPU % out of all `cores` (100 % = every core busy) between two
/// readings `wall_ns` apart. `None` when either is unknown or time didn't
/// pass; a counter that went back (a new instance) is unknown too.
pub fn cpu_percent(before: Option<u64>, after: Option<u64>, wall_ns: u64, cores: u32) -> Option<f32> {
    let used = after?.checked_sub(before?)?;
    let total = wall_ns.checked_mul(u64::from(cores.max(1))).filter(|t| *t > 0)?;
    Some((used as f64 / total as f64 * 100.0).min(100.0) as f32)
}

/// `dev.cpu.N.temperature` is tenths of a kelvin.
pub fn celsius(decikelvin: i32) -> Option<f32> {
    let c = decikelvin as f32 / 10.0 - 273.15;
    (-60.0..=200.0).contains(&c).then_some(c)
}

#[cfg(target_os = "freebsd")]
mod sys {
    use std::ffi::CString;

    /// The raw bytes of sysctl `name`, at most `max`.
    pub fn bytes(name: &str, max: usize) -> Option<Vec<u8>> {
        let c = CString::new(name).ok()?;
        let mut len: libc::size_t = 0;
        // SAFETY: a NULL old pointer asks only for the length, written to `len`.
        if unsafe { libc::sysctlbyname(c.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null(), 0) } != 0 || len == 0 || len > max {
            return None;
        }
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` holds `len` bytes, and the kernel writes at most `len`, updating it.
        if unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null(), 0) } != 0 {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }

    pub fn int(name: &str) -> Option<i64> {
        let b = bytes(name, 8)?;
        match b.len() {
            4 => Some(i32::from_ne_bytes(b.try_into().ok()?) as i64),
            8 => Some(i64::from_ne_bytes(b.try_into().ok()?)),
            _ => None,
        }
    }
}

/// Read the machine now.
#[cfg(target_os = "freebsd")]
pub fn sample() -> Sample {
    use std::mem::size_of;
    let longs = |b: Vec<u8>| -> Vec<u64> { b.chunks_exact(size_of::<libc::c_long>()).map(|c| c.iter().rev().fold(0u64, |a, x| a << 8 | u64::from(*x))).collect() };
    let cp_times = sys::bytes("kern.cp_times", MAX_CPUS * CPUSTATES * size_of::<libc::c_long>()).map(longs).unwrap_or_default();
    let page = sys::int("vm.stats.vm.v_page_size").and_then(|p| u64::try_from(p).ok());
    let free = sys::int("vm.stats.vm.v_free_count").and_then(|f| u64::try_from(f).ok());
    let boot_secs = sys::bytes("kern.boottime", 64).and_then(|b| b.get(..8).map(|s| i64::from_ne_bytes(s.try_into().unwrap_or([0; 8]))))
        .and_then(|boot| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
            now.checked_sub(u64::try_from(boot).ok()?)
        });
    let load = sys::bytes("vm.loadavg", 64).and_then(|b| {
        // struct loadavg { fixpt_t ldavg[3]; long fscale; }
        let u = |i: usize| b.get(i * 4..i * 4 + 4).map(|s| u32::from_ne_bytes(s.try_into().unwrap_or([0; 4])));
        let scale_at = 12usize.next_multiple_of(size_of::<libc::c_long>());
        let scale = b.get(scale_at..scale_at + size_of::<libc::c_long>()).map(|s| s.iter().rev().fold(0u64, |a, x| a << 8 | u64::from(*x)))?;
        (scale > 0).then(|| [0, 1, 2].map(|i| u(i).unwrap_or(0) as f64 / scale as f64))
    });
    let ncpu = cp_times.len() / CPUSTATES;
    let temperatures = (0..ncpu.min(MAX_SENSORS))
        .map(|i| sys::int(&format!("dev.cpu.{i}.temperature")).and_then(|t| celsius(t as i32)))
        .collect();
    Sample {
        physmem: sys::int("hw.physmem").and_then(|v| u64::try_from(v).ok()),
        free_bytes: page.zip(free).and_then(|(p, f)| p.checked_mul(f)),
        boot_secs,
        load,
        memory_pressure: sys::int("kern.pressure.memory").and_then(|v| u64::try_from(v).ok()),
        temperatures,
        battery: sys::int("hw.acpi.battery.life").and_then(|v| u8::try_from(v).ok()).filter(|v| *v <= 100),
        cp_times,
    }
}

/// Off FreeBSD nothing is known.
#[cfg(not(target_os = "freebsd"))]
pub fn sample() -> Sample {
    Sample::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_per_core_and_together() {
        // Two cores: the first 75 % busy, the second idle.
        let a = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let b = [30, 0, 0, 0, 10, 0, 0, 0, 0, 40];
        assert_eq!(busy(&a, &b), vec![Some(0.75), Some(0.0)]);
        assert_eq!(busy_all(&a, &b), Some(0.375));
        assert_eq!(busy(&b, &a), vec![None, None], "ticks that went back are unknown");
        assert_eq!(busy(&a, &a), vec![None, None], "no ticks: unknown, not idle");
        assert_eq!(busy_all(&a, &a), None);
    }

    #[test]
    fn cpu_percent_of_every_core() {
        assert_eq!(cpu_percent(Some(0), Some(500_000_000), 1_000_000_000, 4), Some(12.5));
        assert_eq!(cpu_percent(Some(5), Some(1), 1_000_000_000, 4), None, "went back");
        assert_eq!(cpu_percent(None, Some(1), 1_000_000_000, 4), None);
        assert_eq!(cpu_percent(Some(0), Some(1), 0, 4), None);
        assert_eq!(cpu_percent(Some(0), Some(9_000_000_000), 1_000_000_000, 4), Some(100.0), "capped");
    }

    #[test]
    fn temperatures_in_celsius() {
        assert!(celsius(3232).is_some_and(|c| (c - 50.05).abs() < 0.01));
        assert_eq!(celsius(0), None, "a sensor reading 0 K is no reading");
    }
}
