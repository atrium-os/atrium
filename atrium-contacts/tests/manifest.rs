//! Contacts' manifest asks for what contacts.md §2 says and no more: no
//! network, no system grant (so it keeps its console, review CT-M1).

#[test]
fn the_manifest_is_valid_and_least() {
    let (m, r) = portcullis_toml::parse_and_validate(include_str!("../atrium.toml")).expect("parses");
    assert!(r.is_ok(), "{:?}", r.errors);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(m.capabilities.system_only().is_empty());
    assert!(m.capabilities.restricted().is_empty());
    assert_eq!(m.capabilities.decoders.as_deref(), Some(&["contacts".to_string()][..]));
}
