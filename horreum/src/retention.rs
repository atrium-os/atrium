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

/// The generations to retire from `versions` at `now_ns`, oldest first.
/// `full`: the disk is past [`FULL_PERCENT`].
pub fn due(versions: &[Version], now_ns: u64, full: bool) -> Vec<u64> {
    let newest = match versions.iter().map(|v| v.generation).max() {
        Some(g) => g,
        None => return Vec::new(),
    };
    // Newest first, so the first version met in a day or week is the one
    // that day or week keeps.
    let mut by_age: Vec<Version> = versions.to_vec();
    by_age.sort_by(|a, b| b.time_ns.cmp(&a.time_ns).then(b.generation.cmp(&a.generation)));
    by_age.dedup_by_key(|v| v.generation);
    let (mut days, mut weeks) = (BTreeSet::new(), BTreeSet::new());
    let mut keep_weekly = Vec::new();
    let mut out = Vec::new();
    for v in &by_age {
        if v.generation == newest || v.time_ns >= now_ns {
            continue;
        }
        let age = now_ns - v.time_ns;
        if age < KEEP_ALL_NS {
            continue;
        }
        if age < KEEP_DAILY_NS {
            if !days.insert(v.time_ns / DAY_NS) {
                out.push(v.generation);
            }
            continue;
        }
        if weeks.insert(v.time_ns / WEEK_NS) {
            keep_weekly.push(*v);
        } else {
            out.push(v.generation);
        }
    }
    if full {
        // by_age is newest first, so the last weekly one kept is the oldest.
        if let Some(v) = keep_weekly.last() {
            out.push(v.generation);
        }
    }
    let mut out_sorted: Vec<(u64, u64)> = out
        .iter()
        .filter_map(|g| by_age.iter().find(|v| v.generation == *g).map(|v| (v.time_ns, v.generation)))
        .collect();
    out_sorted.sort();
    out_sorted.into_iter().map(|(_, g)| g).collect()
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
            let gone = due(&kept, now, false);
            kept.retain(|v| !gone.contains(&v.generation));
        }
        let age = |v: &Version| now - v.time_ns;
        // Every version of the last day.
        assert_eq!(kept.iter().filter(|v| age(v) < KEEP_ALL_NS).count(), 24);
        // One a day between a day and 30 days (each day bucket once).
        let daily: Vec<_> = kept.iter().filter(|v| (KEEP_ALL_NS..KEEP_DAILY_NS).contains(&age(v))).collect();
        let days: BTreeSet<u64> = daily.iter().map(|v| v.time_ns / DAY_NS).collect();
        assert_eq!(days.len(), daily.len());
        assert!((28..=30).contains(&daily.len()), "{}", daily.len());
        // One a week beyond; about 48 weeks of them.
        let weekly: Vec<_> = kept.iter().filter(|v| age(v) >= KEEP_DAILY_NS).collect();
        let weeks: BTreeSet<u64> = weekly.iter().map(|v| v.time_ns / WEEK_NS).collect();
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
        assert!(due(&one, now, true).is_empty());
        // The newest by generation, even when its time is older than
        // another's (a clock that went back).
        let two = [
            Version { generation: 9, time_ns: now - 300 * DAY_NS },
            Version { generation: 8, time_ns: now - 2 * HOUR_NS },
        ];
        assert!(due(&two, now, true).is_empty());
    }

    #[test]
    fn full_retires_the_oldest_weekly_only() {
        let now = T0 + 200 * DAY_NS;
        let v = |g, days_ago: u64| Version { generation: g, time_ns: now - days_ago * DAY_NS };
        // Weekly versions 60, 90 and 150 days old; a daily one; the newest.
        let vs = [v(1, 150), v(2, 90), v(3, 60), v(4, 10), v(5, 0)];
        assert!(due(&vs, now, false).is_empty());
        assert_eq!(due(&vs, now, true), vec![1]);
        // Nothing weekly to give: full retires no daily or recent one.
        let young = [v(4, 10), v(6, 3), v(5, 0)];
        assert!(due(&young, now, true).is_empty());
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
        assert_eq!(due(&vs, now, false), vec![1]);
    }

    #[test]
    fn future_versions_and_the_last_day_stay() {
        let now = T0;
        let mut vs = hourly(24, now);
        vs.push(Version { generation: 100, time_ns: now + DAY_NS });
        vs.push(Version { generation: 101, time_ns: now + 2 * DAY_NS });
        assert!(due(&vs, now, true).is_empty());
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
