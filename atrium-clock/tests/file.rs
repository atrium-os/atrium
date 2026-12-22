//! Clock's file (clock.md §7): per-edit lock, atomic replace, bounds, a bad
//! file kept aside.

use std::io;

use atrium_clock::file::{Folder, Found, MAX_FILE};
use atrium_clock::model::{Days, Refused};

#[test]
fn edits_round_trip_and_two_sides_both_land() {
    let d = tempfile::tempdir().unwrap();
    let a = Folder::open(d.path()).unwrap();
    let b = Folder::open(d.path()).unwrap();
    assert_eq!(a.load().unwrap().1, Found::New);
    let (id, _) = a.edit(|bk| bk.add_alarm(6, 30, Days::WEEKDAYS, "gym", chrono::Utc::now(), chrono_tz::UTC).map_err(|e| io::Error::other(e.words()))).unwrap();
    // The other side (the command) edits while the window lives.
    b.edit(|bk| bk.add_city("Asia/Kolkata").map(|_| ()).map_err(|e| io::Error::other(e.words()))).unwrap();
    let (bk, found) = a.load().unwrap();
    assert_eq!(found, Found::Ok);
    assert_eq!((bk.alarms.len(), bk.alarms[0].id, bk.alarms[0].label.as_str()), (1, id, "gym"));
    assert_eq!(bk.cities, vec!["Asia/Kolkata"]);
}

#[test]
fn a_refused_edit_writes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let a = Folder::open(d.path()).unwrap();
    let r: Result<((), _), io::Error> = a.edit(|bk| {
        bk.add_alarm(7, 0, Days::EVERY, "", chrono::Utc::now(), chrono_tz::UTC).unwrap();
        Err(io::Error::other(Refused::BadTime.words()))
    });
    assert!(r.is_err());
    assert!(a.load().unwrap().0.alarms.is_empty());
}

#[test]
fn a_bad_file_is_kept_aside_and_edits_refuse_until_then() {
    let d = tempfile::tempdir().unwrap();
    let a = Folder::open(d.path()).unwrap();
    std::fs::write(a.path(), "alarms = [ { id = 1, hour = 6 ").unwrap();
    let r: Result<((), _), io::Error> = a.edit(|_| Ok(()));
    assert!(r.unwrap_err().to_string().contains("can't be read"), "never written over");
    let (b, found) = a.load().unwrap();
    assert!(matches!(found, Found::Bad(ref w) if w.contains("format")), "{found:?}");
    assert!(b.alarms.is_empty());
    let kept = || std::fs::read_dir(d.path()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("clock.toml.bad-")).count();
    assert_eq!(kept(), 1);
    assert_eq!(a.load().unwrap().1, Found::New);
    // Too big.
    std::fs::write(a.path(), vec![b'#'; MAX_FILE as usize + 1]).unwrap();
    assert!(matches!(a.load().unwrap().1, Found::Bad(ref w) if w.contains("64 KiB")));
    assert_eq!(kept(), 2, "an earlier bad file is kept too");
    // A link in its place is never followed.
    let outside = d.path().join("outside.toml");
    std::fs::write(&outside, "cities = [\"Europe/London\"]").unwrap();
    std::os::unix::fs::symlink(&outside, a.path()).unwrap();
    let (b, found) = a.load().unwrap();
    assert!(matches!(found, Found::Bad(_)) && b.cities.is_empty());
    // Values out of bounds are brought in.
    std::fs::write(a.path(), "next_id = 1\n[[alarms]]\nid = 1\nhour = 30\nminute = 0\ndays = 255\nlabel = \"\"\non = true\nsnooze = 10\n").unwrap();
    assert!(a.load().unwrap().0.alarms.is_empty());
}
