//! Times: local ones without a zone in FAT, which are taken for UTC, and
//! ones with a zone in exFAT.

/// The nanoseconds of a second, and the seconds of a day.
const SECOND: u64 = 1_000_000_000;
const DAY: u64 = 86_400;

/// The days from the beginning of 1970 to this day, from 1980 on.
fn days(year: u64, month: u64, day: u64) -> u64 {
    // As if each year began in March: the day that some have more is the
    // last one then. (Howard Hinnant, "chrono-Compatible Low-Level Date
    // Algorithms".)
    let (year, month) = if month > 2 {
        (year, month.saturating_sub(3))
    } else {
        (year.saturating_sub(1), month.saturating_add(9))
    };
    let of_year = month.saturating_mul(153).saturating_add(2) / 5;
    let leaps = (year / 4).saturating_sub(year / 100);
    let leaps = leaps.saturating_add(year / 400);
    let days = year.saturating_mul(365).saturating_add(leaps);
    let days = days.saturating_add(of_year).saturating_add(day);
    days.saturating_sub(719_469)
}

/// In nanoseconds since 1970. A field that can't be is the nearest one that
/// can: no file is refused for its time. No time at all is nought.
#[must_use]
pub fn time(date: u16, clock: u16, hundredths: u8) -> u64 {
    if date == 0 {
        return 0;
    }
    let [date, clock, hundredths] = [date, clock, hundredths.into()].map(u64::from);
    let (month, day) = (date >> 5 & 15, date & 31);
    let days = days(
        1980u64.saturating_add(date >> 9),
        month.clamp(1, 12),
        day.max(1),
    );
    let (hour, minute, two) = (clock >> 11, clock >> 5 & 63, clock & 31);
    let seconds = days
        .saturating_mul(DAY)
        .saturating_add(hour.min(23).saturating_mul(3600))
        .saturating_add(minute.min(59).saturating_mul(60))
        .saturating_add(two.min(29).saturating_mul(2));
    let part = hundredths.min(199).saturating_mul(SECOND / 100);
    seconds.saturating_mul(SECOND).saturating_add(part)
}

/// The same with what exFAT says of the zone: quarters of an hour that it is
/// ahead, in seven bits with a sign, if the eighth is set.
#[must_use]
pub fn zoned(date: u16, clock: u16, hundredths: u8, zone: u8) -> u64 {
    const QUARTER: u64 = 900 * SECOND;
    let time = time(date, clock, hundredths);
    let quarters = u64::from(zone & 0x3f);
    match zone >> 6 {
        0b10 => time.saturating_sub(quarters.saturating_mul(QUARTER)),
        0b11 => {
            let behind = 64u64.saturating_sub(quarters);
            time.saturating_add(behind.saturating_mul(QUARTER))
        }
        _ => time,
    }
}

/// The date, the clock and the hundredths of a second that say this time, as
/// near as they can: the first that they can say is 1980, the last 2107.
#[must_use]
pub fn fields(time: u64) -> (u16, u16, u8) {
    // The seconds from 1970 to 1980 and to 2108.
    const FIRST: u64 = 315_532_800;
    const END: u64 = 4_354_819_200;
    let seconds = (time / SECOND).clamp(FIRST, END.saturating_sub(1));
    let part = time.checked_rem(SECOND).unwrap_or(0) / (SECOND / 100);
    let (day, second) = (seconds / DAY, seconds % DAY);
    // The other way round, from March of the year nought.
    let day = day.saturating_add(719_468);
    let (era, day) = (day / 146_097, day % 146_097);
    let year = day
        .saturating_sub(day / 1460)
        .saturating_add(day / 36_524)
        .saturating_sub(day / 146_096)
        / 365;
    let before = year.saturating_mul(365).saturating_add(year / 4);
    let day = day.saturating_sub(before.saturating_sub(year / 100));
    let month = day.saturating_mul(5).saturating_add(2) / 153;
    let begins = month.saturating_mul(153).saturating_add(2) / 5;
    let day = day.saturating_sub(begins).saturating_add(1);
    let (month, next) = if month < 10 {
        (month.saturating_add(3), 0)
    } else {
        (month.saturating_sub(9), 1)
    };
    let year = era.saturating_mul(400).saturating_add(year);
    let year = year.saturating_add(next).saturating_sub(1980);
    let date = year << 9 | month << 5 | day;
    let clock = (second / 3600) << 11 | (second / 60 % 60) << 5 | (second % 60 / 2);
    let hundredths = (second % 2).saturating_mul(100).saturating_add(part);
    let two = |n: u64| u16::try_from(n).unwrap_or(0);
    let hundredths = u8::try_from(hundredths).unwrap_or(0);
    (two(date), two(clock), hundredths)
}
