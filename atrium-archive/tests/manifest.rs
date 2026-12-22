//! Archive's manifest asks for what archive.md §2 says and no more.

#[test]
fn the_manifest_is_valid_and_least() {
    let (m, r) = portcullis_toml::parse_and_validate(include_str!("../atrium.toml")).expect("parses");
    assert!(r.is_ok(), "{:?}", r.errors);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    // Open one file hands bytes to other apps through portcullisd: only a
    // system-granted app may (archive-bundle.sh grants it). Nothing else.
    assert_eq!(m.capabilities.system_only(), ["open-attachments"]);
    assert_eq!(m.capabilities.restricted(), ["open-attachments"]);
}
