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
    // The provider of the two pinned roles is its own program.
    let roles = m.roles.as_ref().expect("[roles]");
    assert_eq!(roles.implements, ["contact-picker", "contact-field"]);
    assert_eq!(roles.pinned.as_ref().map(|p| p.entry.as_str()), Some("bin/contacts-ui"));
    for r in &roles.implements {
        assert!(matches!(limen::catalogue::role(r).map(|r| r.provider), Some(limen::catalogue::Provider::Pinned("org.atrium.contacts"))), "{r}");
    }
}
