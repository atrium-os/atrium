//! Archive's manifest asks for what archive.md §2 says and no more.

#[test]
fn the_manifest_is_valid_and_least() {
    let (m, r) = portcullis_toml::parse_and_validate(include_str!("../atrium.toml")).expect("parses");
    assert!(r.is_ok(), "{:?}", r.errors);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(m.capabilities.system_only().is_empty(), "nothing system-only: Archive keeps its console");
    assert!(m.capabilities.restricted().is_empty());
}
