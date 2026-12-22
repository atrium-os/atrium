//! Which versions a disk keeps (backup.md §5, §13.3): every version of the
//! last 24 hours, the newest of each day for 30 days, the newest of each
//! week before that; over 90% full, the oldest weekly one goes too. The
//! newest version is never retired, and neither is one dated in the future
//! (a clock that went back must not cost a backup).

use std::collections::BTreeSet;

pub const HOUR_NS: u64 = 3_600_000_000_000;
pub const DAY_NS: u64 = 24 * HOUR_NS;
pub const WEEK_NS: u64 = 7 * DAY_NS;
/// All versions younger than this are kept.
pub const KEEP_ALL_NS: u64 = DAY_NS;
/// Daily versions are kept for this long; weekly ones beyond.
pub const KEEP_DAILY_NS: u64 = 30 * DAY_NS;
/// Over this share of the disk used (in percent), the oldest weekly goes.
pub const FULL_PERCENT: u64 = 90;

/// One version on a disk, as BK_LIST answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub generation: u64,
    pub time_ns: u64,
}

/// Whether a disk of `bytes` with `free` left is past [`FULL_PERCENT`].
pub fn full(bytes: u64, free: u64) -> bool {
    if bytes == 0 {
        return true;
    }
    let used = bytes.saturating_sub(free.min(bytes));
    // used / bytes > 90 / 100, without overflow.
    u128::from(used) * 100 > u128::from(bytes) * u128::from(FULL_PERCENT)
}

/// How a version's time falls into days and weeks: the person's local
/// day number (days since 1970-01-01 in local time) and its ISO week
/// (Monday first). [`utc`] for tests; horreumd uses [`local`].
pub trait Calendar {
    fn day(&self, ns: u64) -> i64;
    fn week(&self, ns: u64) -> i64 {
        // 1970-01-01 was a Thursday: day 0 is three days into its week.
        (self.day(ns) + 3).div_euclid(7)
    }
}

/// Days in UTC.
pub struct Utc;
impl Calendar for Utc {
    fn day(&self, ns: u64) -> i64 {
        i64::try_from(ns / DAY_NS).unwrap_or(i64::MAX)
    }
}

/// Days in UTC shifted by a fixed offset (seconds east), for tests of a
/// local calendar.
pub struct Offset(pub i64);
impl Calendar for Offset {
    fn day(&self, ns: u64) -> i64 {
        let s = i64::try_from(ns / 1_000_000_000).unwrap_or(i64::MAX);
        s.saturating_add(self.0).div_euclid(86_400)
    }
}

/// The machine's local time (/etc/localtime through `localtime_r`, so
/// daylight saving is right).
pub struct Local;
impl Calendar for Local {
    fn day(&self, ns: u64) -> i64 {
        let t = libc::time_t::try_from(ns / 1_000_000_000).unwrap_or(libc::time_t::MAX);
        // SAFETY: tm is plain data that localtime_r fills; t is a live
        // time_t. A null return leaves tm zeroed and is handled below.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: as above; both pointers are to live locals.
        if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
            return Utc.day(ns);
        }
        days_from_civil(i64::from(tm.tm_year) + 1900, i64::from(tm.tm_mon) + 1, i64::from(tm.tm_mday))
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The generations to retire from `versions` at `now_ns`, oldest first.
/// `full`: the disk is past [`FULL_PERCENT`]. Days and weeks are `cal`'s.
pub fn due(versions: &[Version], now_ns: u64, full: bool, cal: &dyn Calendar) -> Vec<u64> {
    let newest = match versions.iter().map(|v| v.generation).max() {
        Some(g) => g,
        None => return Vec::new(),
    };
    // Versions are made in generation order, so none is truly younger than
    // a later one, nor than now: a time past either (a clock set ahead) is
    // taken down to it, so such versions age out like the rest.
    let mut by_gen: Vec<Version> = versions.to_vec();
    by_gen.sort_by_key(|v| std::cmp::Reverse(v.generation));
    by_gen.dedup_by_key(|v| v.generation);
    let mut floor = now_ns;
    for v in by_gen.iter_mut() {
        v.time_ns = v.time_ns.min(floor);
        floor = v.time_ns;
    }
    // Newest first (by_gen already is, and times now descend with it), so
    // the first version met in a day or week is the one that day or week
    // keeps.
    let (mut days, mut weeks) = (BTreeSet::new(), BTreeSet::new());
    let (mut hourly, mut daily, mut weekly) = (Vec::new(), Vec::new(), Vec::new());
    let mut out = Vec::new();
    for v in &by_gen {
        if v.generation == newest {
            continue;
        }
        let age = now_ns - v.time_ns;
        if age < KEEP_ALL_NS {
            hourly.push(v.generation);
            continue;
        }
        if age < KEEP_DAILY_NS {
            if days.insert(cal.day(v.time_ns)) {
                daily.push(v.generation);
            } else {
                out.push(v.generation);
            }
            continue;
        }
        if weeks.insert(cal.week(v.time_ns)) {
            weekly.push(v.generation);
        } else {
            out.push(v.generation);
        }
    }
    if full {
        // Each list is newest first, so its last is its oldest; the oldest
        // weekly goes first, then the oldest daily, then the oldest of the
        // last day, so a full disk still takes new copies.
        if let Some(g) = weekly.last().or(daily.last()).or(hourly.last()) {
            out.push(*g);
        }
    }
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000 * 1_000_000_000; // a Monday-ish epoch, whole

    fn hourly(hours: u64, now: u64) -> Vec<Version> {
        (0..hours).map(|h| Version { generation: h + 1, time_ns: now - (hours - h) * HOUR_NS }).collect()
    }

    /// Applies `due` once an hour for a year, as horreumd does after each
    /// copy, and checks what is left.
    #[test]
    fn a_year_of_hourly_versions() {
        let mut kept: Vec<Version> = Vec::new();
        let mut now = T0;
        for g in 1..=(365 * 24) {
            now += HOUR_NS;
            kept.push(Version { generation: g, time_ns: now });
            let gone = due(&kept, now, false, &Utc);
            kept.retain(|v| !gone.contains(&v.generation));
        }
        let age = |v: &Version| now - v.time_ns;
        // Every version of the last day.
        assert_eq!(kept.iter().filter(|v| age(v) < KEEP_ALL_NS).count(), 24);
        // One a day between a day and 30 days (each day bucket once).
        let daily: Vec<_> = kept.iter().filter(|v| (KEEP_ALL_NS..KEEP_DAILY_NS).contains(&age(v))).collect();
        let days: BTreeSet<i64> = daily.iter().map(|v| Utc.day(v.time_ns)).collect();
        assert_eq!(days.len(), daily.len());
        assert!((28..=30).contains(&daily.len()), "{}", daily.len());
        // One a week beyond; about 48 weeks of them.
        let weekly: Vec<_> = kept.iter().filter(|v| age(v) >= KEEP_DAILY_NS).collect();
        let weeks: BTreeSet<i64> = weekly.iter().map(|v| Utc.week(v.time_ns)).collect();
        assert_eq!(weeks.len(), weekly.len());
        assert!((46..=50).contains(&weekly.len()), "{}", weekly.len());
        // The oldest version still kept is about a year old.
        assert!(kept.iter().map(age).max().unwrap() > 340 * DAY_NS);
    }

    #[test]
    fn the_newest_is_never_retired() {
        let now = T0;
        // One old version alone, a disk past full.
        let one = [Version { generation: 7, time_ns: now - 400 * DAY_NS }];
        assert!(due(&one, now, true, &Utc).is_empty());
        // The newest is the newest by generation, even when its time is
        // older than another's (a clock that went back): the older one is
        // taken back to its time, and it is the one a full disk gives up.
        let two = [
            Version { generation: 9, time_ns: now - 300 * DAY_NS },
            Version { generation: 8, time_ns: now - 2 * HOUR_NS },
        ];
        assert!(due(&two, now, false, &Utc).is_empty());
        assert_eq!(due(&two, now, true, &Utc), vec![8]);
    }

    #[test]
    fn full_retires_the_oldest_weekly_only() {
        let now = T0 + 200 * DAY_NS;
        let v = |g, days_ago: u64| Version { generation: g, time_ns: now - days_ago * DAY_NS };
        // Weekly versions 60, 90 and 150 days old; a daily one; the newest.
        let vs = [v(1, 150), v(2, 90), v(3, 60), v(4, 10), v(5, 0)];
        assert!(due(&vs, now, false, &Utc).is_empty());
        assert_eq!(due(&vs, now, true, &Utc), vec![1]);
        // Nothing weekly to give: the oldest daily goes, then the oldest
        // of the last day; never the newest.
        let young = [v(4, 10), v(5, 3), v(6, 0)];
        assert_eq!(due(&young, now, true, &Utc), vec![4]);
        let day = [Version { generation: 7, time_ns: now - 5 * HOUR_NS }, v(8, 0)];
        assert_eq!(due(&day, now, true, &Utc), vec![7]);
    }

    /// A disk full from day 10 on still takes every hourly copy: each run
    /// retires one older version, never the newest.
    #[test]
    fn a_disk_full_early_keeps_taking_copies() {
        let mut kept: Vec<Version> = Vec::new();
        let mut now = T0;
        for g in 1..=(20 * 24) {
            now += HOUR_NS;
            kept.push(Version { generation: g, time_ns: now });
            let full = g > 10 * 24;
            let gone = due(&kept, now, full, &Utc);
            assert!(!gone.contains(&g));
            if full && kept.len() > 1 {
                assert!(!gone.is_empty(), "nothing retired at {g}");
            }
            kept.retain(|v| !gone.contains(&v.generation));
        }
        assert!(kept.iter().any(|v| v.generation == 20 * 24));
    }

    #[test]
    fn days_are_local() {
        // 23:00 and 01:00 UTC on two UTC days are 04:30 and 06:30 of one
        // day in IST (+05:30).
        let base = (T0 / DAY_NS + 50) * DAY_NS;
        let a = Version { generation: 1, time_ns: base - HOUR_NS };
        let b = Version { generation: 2, time_ns: base + HOUR_NS };
        let c = Version { generation: 3, time_ns: base + 10 * DAY_NS };
        let now = c.time_ns;
        assert!(due(&[a, b, c], now, false, &Utc).is_empty());
        assert_eq!(due(&[a, b, c], now, false, &Offset(19_800)), vec![1]);
        // ISO weeks start on Monday: 1970-01-04 (Sun) and 01-05 (Mon).
        assert_eq!(Utc.week(3 * DAY_NS), 0);
        assert_eq!(Utc.week(4 * DAY_NS), 1);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
    }

    #[test]
    fn two_in_a_day_keep_the_newer() {
        let now = T0 + 100 * DAY_NS;
        let day = (now - 5 * DAY_NS) / DAY_NS * DAY_NS;
        let vs = [
            Version { generation: 1, time_ns: day + HOUR_NS },
            Version { generation: 2, time_ns: day + 5 * HOUR_NS },
            Version { generation: 3, time_ns: now },
        ];
        assert_eq!(due(&vs, now, false, &Utc), vec![1]);
    }

    #[test]
    fn future_versions_and_the_last_day_stay() {
        let now = T0;
        let mut vs = hourly(24, now);
        vs.push(Version { generation: 100, time_ns: now + DAY_NS });
        vs.push(Version { generation: 101, time_ns: now + 2 * DAY_NS });
        assert!(due(&vs, now, false, &Utc).is_empty());
        // Full: the oldest of the last day goes, never the newest.
        assert_eq!(due(&vs, now, true, &Utc), vec![1]);
    }

    /// Versions made while the clock was a year ahead age out once a
    /// later version has a true time: theirs is taken down to it.
    #[test]
    fn a_clock_set_ahead_does_not_keep_versions_forever() {
        let now = T0 + 400 * DAY_NS;
        let mut vs: Vec<Version> =
            (1..=5).map(|g| Version { generation: g, time_ns: now + 365 * DAY_NS + g * HOUR_NS }).collect();
        vs.push(Version { generation: 6, time_ns: now - 40 * DAY_NS });
        vs.push(Version { generation: 7, time_ns: now });
        assert_eq!(due(&vs, now, false, &Utc), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn fullness() {
        assert!(!full(100, 10));
        assert!(full(100, 9));
        assert!(full(0, 0));
        assert!(!full(u64::MAX, u64::MAX));
        assert!(full(u64::MAX, 0));
        // free above bytes is a broken answer: read as nothing used.
        assert!(!full(100, 200));
    }
}
