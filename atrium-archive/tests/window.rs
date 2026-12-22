//! The window's side (archive.md §4), without a display.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use atrium_archive::extract::Outcome;
use atrium_archive::model::Listing;
use atrium_archive::ui::{outcome_words, Action, ArchiveView, Band, Effect, Msg, Run};
use atrium_archive::{Entry, Format, Kind};

fn e(name: &str, kind: Kind) -> Entry {
    Entry { name: name.into(), kind, size: Some(4), packed: Some(2), mode: 0o644, mtime: Some(0), crc32: None, encrypted: false }
}

fn opened() -> Run {
    let mut r = Run::new(ArchiveView::new((900.0, 600.0), Arc::new(AtomicBool::new(true))));
    r.msg(Msg::Opening { name: "photos.zip".into() });
    let l = Listing::new(Format::Zip, vec![e("trip/", Kind::Dir), e("trip/a.jpg", Kind::File), e("trip/b.jpg", Kind::File), e("notes.txt", Kind::File), e("../x", Kind::File)], None);
    r.msg(Msg::Listed { name: "photos.zip".into(), got: Ok(l) });
    r
}

#[test]
fn opening_lists_the_top_and_says_the_totals() {
    let r = opened();
    let s = r.view.shown.get_cloned();
    assert_eq!(s.title, "photos");
    assert_eq!(s.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["trip", "notes.txt", "../x"]);
    assert!(s.rows[2].refused.is_some());
    assert!(s.status.starts_with("4 files"), "{}", s.status);
    assert!(s.can_extract && s.band.is_none());
}

#[test]
fn extract_takes_everything_the_selection_or_the_folder_open() {
    let mut r = opened();
    assert_eq!(r.action(Action::Extract), [Effect::PickDestination { pick: None, name: "photos".into(), lone: false, from: "photos.zip".into() }], "nothing chosen at the top: all");
    r.action(Action::Click { i: 1, add: false });
    r.action(Action::Click { i: 0, add: true });
    assert_eq!(r.action(Action::Extract), [Effect::PickDestination { pick: Some(vec![0, 1, 2, 3]), name: "photos".into(), lone: false, from: "photos.zip".into() }]);
    r.action(Action::Enter(0));
    assert_eq!(r.view.shown.get_cloned().path, ["trip"]);
    assert_eq!(r.action(Action::Extract), [Effect::PickDestination { pick: Some(vec![0, 1, 2]), name: "photos".into(), lone: false, from: "photos.zip".into() }], "inside a folder with nothing chosen: that folder");
    r.action(Action::Up);
    r.action(Action::Click { i: 2, add: false });
    assert!(r.action(Action::Extract).is_empty(), "a refused entry alone: nothing to take out");
    assert!(matches!(r.view.shown.get_cloned().band, Some(Band::Said(_))));
}

#[test]
fn cancel_stops_a_running_extraction_and_closes_a_band_otherwise() {
    let mut r = opened();
    r.extracting();
    assert!(!r.view.shown.get_cloned().can_extract, "one job at a time");
    assert_eq!(r.action(Action::Cancel), [Effect::Cancel]);
    let o = Outcome { folder: "photos".into(), files: 2, unfinished: vec![("trip/b.jpg".into(), "it is cut short".into())], stopped: Some("Cancelled".into()), ..Outcome::default() };
    r.msg(Msg::Extracted { got: Ok(o) });
    let band = r.view.shown.get_cloned().band;
    let Some(Band::Said(words)) = band else { panic!("{band:?}") };
    assert!(words.contains("Cancelled") && words.contains("trip/b.jpg") && words.contains("cut short"), "{words}");
    assert!(r.action(Action::Cancel).is_empty());
    assert!(r.view.shown.get_cloned().band.is_none());
}

#[test]
fn a_refused_archive_is_said() {
    let mut r = Run::new(ArchiveView::new((900.0, 600.0), Arc::new(AtomicBool::new(true))));
    r.msg(Msg::Listed { name: "x.rar".into(), got: Err("Archive can't open RAR files".into()) });
    let s = r.view.shown.get_cloned();
    assert!(matches!(s.band, Some(Band::Said(w)) if w.contains("RAR")));
    assert!(!s.can_extract);
    assert!(r.action(Action::Extract).is_empty());
}

#[test]
fn outcome_words_name_what_did_not_finish() {
    let o = Outcome { folder: "a\u{202E}b".into(), files: 1, ..Outcome::default() };
    assert_eq!(outcome_words(&o), "Took out 1 file into “a\u{FFFD}b”", "bidi shown, not obeyed");
}

#[test]
fn new_archive_asks_for_files_says_progress_and_what_was_made() {
    use atrium_archive::pack::{PackFormat, Packed};
    let mut r = opened();
    assert_eq!(r.action(Action::New(PackFormat::TarGz)), [Effect::PickToPack { format: PackFormat::TarGz }]);
    r.packing();
    assert_eq!(r.action(Action::New(PackFormat::Zip)), [], "not while one runs");
    assert_eq!(r.action(Action::Cancel), [Effect::Cancel]);
    r.msg(Msg::Packing { bytes: 2048, files: 3 });
    assert!(matches!(r.view.shown.get_cloned().band, Some(Band::Busy(ref t, true)) if t.starts_with("Packing… 3 files")));
    let p = Packed { files: 3, folders: 0, bytes: 2048, skipped: vec![("pick/link".into(), "links aren't packed".into())] };
    r.msg(Msg::Packed { name: "Archive.zip".into(), got: Ok(p) });
    let Some(Band::Said(t)) = r.view.shown.get_cloned().band else { panic!() };
    assert!(t.starts_with("Made “Archive.zip”: 3 files") && t.contains("1 left out (“pick/link”"), "{t}");
    r.msg(Msg::Packed { name: "Archive.zip".into(), got: Err("Cancelled".into()) });
    assert_eq!(r.view.shown.get_cloned().band, Some(Band::Said("“Archive.zip” wasn't made: Cancelled".into())));
    assert_eq!(r.action(Action::New(PackFormat::Zip)), [Effect::PickToPack { format: PackFormat::Zip }], "and again once it ended");
}

#[test]
fn a_double_click_on_a_file_opens_it_and_says_where() {
    let mut r = opened();
    // notes.txt is the second row at the top, entry 3.
    assert_eq!(r.action(Action::Enter(1)), [Effect::OpenEntry { index: 3, name: "notes.txt".into() }]);
    assert!(matches!(r.view.shown.get_cloned().band, Some(Band::Busy(ref t, false)) if t == "Opening “notes.txt”…"));
    r.msg(Msg::OpenedIn { name: "notes.txt".into(), got: Ok("Text Editor".into()) });
    assert_eq!(r.view.shown.get_cloned().band, Some(Band::Said("Opened “notes.txt” in Text Editor".into())));
    r.msg(Msg::OpenedIn { name: "notes.txt".into(), got: Err("No app opens this kind of file.".into()) });
    assert_eq!(r.view.shown.get_cloned().band, Some(Band::Said("“notes.txt” didn't open: No app opens this kind of file.".into())));
    // A refused entry never opens; a folder is gone into.
    assert_eq!(r.action(Action::Enter(2)), []);
    assert_eq!(r.action(Action::Enter(0)), []);
    assert_eq!(r.view.shown.get_cloned().path, ["trip"]);
}
