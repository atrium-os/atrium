//! The `clock` command (clock.md §7): in Clock's own console, on the same
//! file under the same per-edit lock as the window.
//!
//!   clock alarms                                 the alarms, each with its next ring
//!   clock alarm add HH:MM [--days D] [--label TEXT]
//!   clock alarm on|off|delete ID
//!   clock timer LENGTH [NAME…]                   Clock starts it (now, or when it opens)
//!   clock timers                                 Clock's timers as it last wrote them
//!   clock world [ZONE…]                          the cities, or add these
//!   clock time ZONE                              the time there
//!
//! D is "mon-fri", "sat,sun", "weekdays", "every" or "once". LENGTH is like
//! 25m, 1h30m or 5:00. ZONE is an IANA name (Asia/Kolkata) or a unique part
//! of one (kolkata). The command can't make Praeco ring anything: only the
//! running Clock posts alarms.

use std::io::Write;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use crate::file::Folder;
use crate::model::{city_name, find_zones, hms, offset_words, parse_length, parse_time, Book, Days, Refused};

pub const USAGE: &str = "usage: clock alarms | alarm add HH:MM [--days D] [--label TEXT] | alarm on|off|delete ID | timer LENGTH [NAME…] | timers | world [ZONE…] | time ZONE";

/// How a command ended: the exit status and what was said on stderr.
#[derive(Debug, PartialEq, Eq)]
pub struct Done {
    pub status: i32,
    pub said: String,
}

impl Done {
    fn ok() -> Done {
        Done { status: 0, said: String::new() }
    }
    fn no(why: impl Into<String>) -> Done {
        Done { status: 1, said: why.into() }
    }
    fn usage() -> Done {
        Done { status: 2, said: USAGE.into() }
    }
}

/// The zone `q` names: an exact IANA name, or the one zone it is part of.
pub fn zone(q: &str) -> Result<Tz, String> {
    if let Ok(z) = q.parse::<Tz>() {
        return Ok(z);
    }
    match find_zones(q, 2).as_slice() {
        [z] => Ok(*z),
        [] => Err(format!("{q}: no such time zone")),
        _ => Err(format!("{q}: more than one time zone; give more of its name")),
    }
}

fn id(s: Option<&String>) -> Result<u32, Done> {
    s.and_then(|s| s.parse().ok()).ok_or_else(Done::usage)
}

fn at(t: DateTime<Utc>, tz: Tz, f: &str) -> String {
    t.with_timezone(&tz).format(f).to_string()
}

/// One change under the lock, said as `Done`.
fn edit<T>(folder: &Folder, f: impl FnOnce(&mut Book) -> Result<T, Refused>) -> Result<(T, Book), Done> {
    folder.edit(|b| f(b).map_err(|e| std::io::Error::other(e.words()))).map_err(|e| Done::no(e.to_string()))
}

pub fn run(args: &[String], folder: &Folder, now: DateTime<Utc>, tz: Tz, out: &mut dyn Write) -> Done {
    match go(args, folder, now, tz, out) {
        Ok(()) => Done::ok(),
        Err(d) => d,
    }
}

fn go(args: &[String], folder: &Folder, now: DateTime<Utc>, tz: Tz, out: &mut dyn Write) -> Result<(), Done> {
    let w = |r: std::io::Result<()>| r.map_err(|e| Done::no(e.to_string()));
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let load = || folder.load().map(|(b, _)| b).map_err(|e| Done::no(e.to_string()));
    match a.as_slice() {
        ["alarms"] => {
            let book = load()?;
            if book.alarms.is_empty() {
                return w(writeln!(out, "No alarms"));
            }
            for al in &book.alarms {
                let next = if al.on { al.next_after(now, tz).map(|t| format!("  next {}", at(t, tz, "%a %d %b %H:%M"))).unwrap_or_default() } else { String::new() };
                w(writeln!(out, "{:>3}  {:02}:{:02}  {:<9}  {:<3}  {}{next}", al.id, al.hour, al.minute, al.days.words(), if al.on { "on" } else { "off" }, al.label))?;
            }
            Ok(())
        }
        ["alarm", "add", time, rest @ ..] => {
            let (h, m) = parse_time(time).ok_or_else(|| Done::no(Refused::BadTime.words()))?;
            let (mut days, mut label) = (Days::default(), String::new());
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                match (*flag, it.next()) {
                    ("--days", Some(d)) => days = Days::parse(d).ok_or_else(|| Done::no(format!("{d}: days are like mon-fri, sat,sun, weekdays, every or once")))?,
                    ("--label", Some(l)) => label = (*l).to_string(),
                    _ => return Err(Done::usage()),
                }
            }
            let (new, book) = edit(folder, |b| b.add_alarm(h, m, days, &label, now, tz))?;
            let next = book.alarms.iter().find(|x| x.id == new).and_then(|x| x.next_after(now, tz));
            w(writeln!(out, "Alarm {new} at {h:02}:{m:02}, {}{}", days.words(), next.map(|t| format!("; next {}", at(t, tz, "%a %d %b %H:%M"))).unwrap_or_default()))
        }
        ["alarm", what @ ("on" | "off" | "delete"), n] => {
            let n = id(Some(&(*n).to_string()))?;
            match *what {
                "delete" => edit(folder, |b| b.remove(n).map(|_| ()))?,
                on => edit(folder, |b| b.set_on(n, on == "on", now, tz))?,
            };
            Ok(())
        }
        ["timer", len, name @ ..] => {
            let len = parse_length(len).ok_or_else(|| Done::no("A length is like 25m, 1h30m or 5:00"))?;
            let name = name.join(" ");
            edit(folder, |b| b.ask_timer(&name, len, now))?;
            w(writeln!(out, "Clock starts a {} timer{} (now if it's running, else when it opens)", hms(len, false), if name.trim().is_empty() { String::new() } else { format!(", {}", name.trim()) }))
        }
        ["timers"] => {
            let book = load()?;
            if book.timers.is_empty() && book.asked.is_empty() {
                return w(writeln!(out, "No timers"));
            }
            for t in &book.timers {
                let left = match t.state.as_str() {
                    "running" => format!("{} left", hms(std::time::Duration::from_secs(u64::try_from(t.ends.saturating_sub(now.timestamp())).unwrap_or(0)), false)),
                    "paused" => format!("{} left, paused", hms(std::time::Duration::from_secs(u64::try_from(t.ends).unwrap_or(0)), false)),
                    _ => "done".into(),
                };
                w(writeln!(out, "{}  {left}", if t.name.is_empty() { "Timer" } else { &t.name }))?;
            }
            for t in &book.asked {
                w(writeln!(out, "{}  {} (waiting for Clock)", if t.name.is_empty() { "Timer" } else { &t.name }, hms(std::time::Duration::from_secs(t.secs), false)))?;
            }
            Ok(())
        }
        ["world"] => {
            let book = load()?;
            if book.cities.is_empty() {
                return w(writeln!(out, "No cities"));
            }
            for c in &book.cities {
                let Ok(z) = c.parse::<Tz>() else { continue };
                w(writeln!(out, "{:<20}  {}  {}", city_name(z), at(now, z, "%a %H:%M"), offset_words(now, tz, z)))?;
            }
            Ok(())
        }
        ["world", zones @ ..] => {
            let found: Vec<Tz> = zones.iter().map(|q| zone(q)).collect::<Result<_, _>>().map_err(Done::no)?;
            edit(folder, |b| {
                for z in &found {
                    if !b.cities.iter().any(|c| c == z.name()) {
                        b.add_city(z.name())?;
                    }
                }
                Ok(())
            })?;
            for z in found {
                w(writeln!(out, "{}: {}", city_name(z), at(now, z, "%a %H:%M")))?;
            }
            Ok(())
        }
        ["time", q] => {
            let z = zone(q).map_err(Done::no)?;
            w(writeln!(out, "{}  {} ({}, {})", city_name(z), at(now, z, "%a %d %b %H:%M"), z.name(), offset_words(now, tz, z)))
        }
        _ => Err(Done::usage()),
    }
}
