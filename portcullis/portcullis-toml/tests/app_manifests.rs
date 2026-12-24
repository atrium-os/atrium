//! The shipped app manifests (Write, Player, Mail) must stay valid, with no
//! validation errors, and say what they open (opening-files.md §5).

use portcullis_toml::{validate, Manifest, OpenMode};

fn load(rel: &str) -> Manifest {
    let path = format!("{}/../../{}", env!("CARGO_MANIFEST_DIR"), rel);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let m = Manifest::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e:?}"));
    let r = validate(&m);
    assert!(r.errors.is_empty(), "{rel}: {:?}", r.errors);
    m
}

#[test]
fn write_edits_documents_and_reads_no_folders() {
    let m = load("atrium-write/atrium.toml");
    assert_eq!(m.app.id, "org.atrium.write");
    assert_eq!(m.capabilities.removable_files, None);
    assert!(m.opens.iter().all(|o| o.mode == OpenMode::Edit));
    assert!(m.opens.iter().any(|o| o.types.iter().any(|t| t == "application/vnd.oasis.opendocument.text")));
    assert_eq!(m.capabilities.embeds.as_deref(), Some(&["picker".to_string(), "print".to_string()][..]));
}

#[test]
fn player_only_views() {
    let m = load("atrium-player/atrium.toml");
    assert_eq!(m.app.id, "org.atrium.player");
    assert!(m.opens.iter().all(|o| o.mode == OpenMode::View));
    assert!(m.opens.iter().any(|o| o.types.iter().any(|t| t == "audio/flac")));
}

#[test]
fn mail_takes_mailto_and_fetches_only_through_nuntius() {
    let m = load("mail/atrium-mail/atrium.toml");
    assert_eq!(m.app.id, "org.atrium.mail");
    assert_eq!(m.capabilities.net_fetch, Some(true));
    assert_eq!(m.capabilities.network.as_ref().map(|n| n.mode()), Some(portcullis_toml::NetworkCap::None));
    assert!(m.links.iter().any(|l| l.schemes.iter().any(|s| s == "mailto")));
}

#[test]
fn sheets_and_slides_convert_in_a_worker_and_read_no_folders() {
    for (rel, id, ty) in [
        ("atrium-sheets/atrium.toml", "org.atrium.sheets", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        ("atrium-slides/atrium.toml", "org.atrium.slides", "application/vnd.oasis.opendocument.presentation"),
    ] {
        let m = load(rel);
        assert_eq!(m.app.id, id);
        assert_eq!(m.capabilities.removable_files, None);
        assert_eq!(m.capabilities.network.as_ref().map(|n| n.mode()), Some(portcullis_toml::NetworkCap::None));
        assert!(m.workers.iter().any(|w| w.name == "convert"), "{rel}");
        assert!(m.opens.iter().any(|o| o.mode == OpenMode::Edit && o.types.iter().any(|t| t == ty)), "{rel}");
        assert_eq!(m.capabilities.embeds.as_ref().and_then(|e| e.first()).map(String::as_str), Some("picker"), "{rel}");
    }
    // Both print; only Slides plays video, in Limen's media player.
    assert_eq!(load("atrium-slides/atrium.toml").capabilities.embeds.as_deref().map(|e| e.len()), Some(3));
    assert_eq!(load("atrium-sheets/atrium.toml").capabilities.embeds.as_deref().map(|e| e.len()), Some(2));
    for rel in ["atrium-sheets/atrium.toml", "atrium-slides/atrium.toml"] {
        assert!(load(rel).capabilities.embeds.unwrap_or_default().iter().any(|e| e == "print"), "{rel}");
    }
    // Sheets reads .xls but doesn't write it.
    let m = load("atrium-sheets/atrium.toml");
    assert!(m.opens.iter().any(|o| o.mode == OpenMode::View && o.types.iter().any(|t| t == "application/vnd.ms-excel")));
}

#[test]
fn diagram_converts_in_a_worker_and_views_templates() {
    let m = load("atrium-diagram/atrium.toml");
    assert_eq!(m.app.id, "org.atrium.diagram");
    assert_eq!(m.app.entry, "bin/atrium-diagram");
    assert_eq!(m.app.icon.as_deref(), Some("flow-arrow"));
    assert_eq!(m.capabilities.graphics.as_deref(), Some("fresco"));
    assert_eq!(m.capabilities.filesystem, None);
    assert_eq!(m.capabilities.removable_files, None);
    assert_eq!(m.capabilities.home_files, None);
    assert_eq!(m.capabilities.network.as_ref().map(|n| n.mode()), Some(portcullis_toml::NetworkCap::None));
    assert_eq!(m.capabilities.clipboard, Some(true));
    assert_eq!(m.capabilities.open_uri, Some(true));
    assert_eq!(m.capabilities.embeds.as_deref(), Some(&["picker".to_string(), "print".to_string()][..]));
    assert!(m.workers.iter().any(|w| w.name == "convert" && w.entry == "bin/officina-convert"));

    let edit_mimes = [
        "application/vnd.atrium.odiagram",
        "application/vnd.atrium.ostencil",
        "application/vnd.ms-visio.drawing.main+xml",
        "application/vnd.ms-visio.stencil.main+xml",
        "application/vnd.ms-visio.drawing.macroenabled.main+xml",
        "application/vnd.ms-visio.stencil.macroenabled.main+xml",
        "application/vnd.oasis.opendocument.graphics",
        "application/vnd.jgraph.mxfile",
        "application/vnd.excalidraw+json",
    ];
    for edit_mime in edit_mimes {
        assert_eq!(m.opens(edit_mime), Some(OpenMode::Edit), "expected edit MIME {edit_mime}");
    }
    let view_mimes = [
        "application/vnd.ms-visio.template.main+xml",
        "application/vnd.ms-visio.template.macroenabled.main+xml",
        "application/vnd.visio",
        "application/vnd.visio.xml",
        "text/vnd.mermaid",
        "text/vnd.graphviz",
        "text/x-plantuml",
        "text/x-d2",
    ];
    for view_mime in view_mimes {
        assert_eq!(m.opens(view_mime), Some(OpenMode::View), "expected view MIME {view_mime}");
    }
    let declared_edit: usize = m.opens.iter().filter(|o| o.mode == OpenMode::Edit).map(|o| o.types.len()).sum();
    let declared_view: usize = m.opens.iter().filter(|o| o.mode == OpenMode::View).map(|o| o.types.len()).sum();
    assert_eq!(declared_edit, edit_mimes.len());
    assert_eq!(declared_view, view_mimes.len());
    // SVG stays routed to Navigator (opening-files.md D5), not Diagram.
    assert_eq!(m.opens("image/svg+xml"), None);
}

#[test]
fn notes_and_clock_ask_for_little() {
    let n = load("atrium-notes/atrium.toml");
    assert_eq!(n.app.id, "org.atrium.notes");
    assert_eq!(n.capabilities.network.as_ref().map(|x| x.mode()), Some(portcullis_toml::NetworkCap::None));
    assert!(n.opens.is_empty() && n.links.is_empty());
    assert_eq!(n.capabilities.embeds.as_deref(), Some(&["picker".to_string()][..]), "Export and Import");
    let c = load("atrium-clock/atrium.toml");
    assert_eq!(c.app.id, "org.atrium.clock");
    assert_eq!(c.capabilities.status_item, Some(true));
    assert_eq!(c.capabilities.alarms, Some(true));
    assert_eq!(c.capabilities.network.as_ref().map(|x| x.mode()), Some(portcullis_toml::NetworkCap::None));
    assert!(c.background_lines().iter().any(|l| !l.is_empty()), "asks to run while signed in");
}

#[test]
fn music_plays_the_music_folder_and_reaches_nothing_else() {
    let m = load("atrium-music/atrium.toml");
    assert_eq!(m.app.id, "org.atrium.music");
    assert_eq!((m.capabilities.music, m.capabilities.audio), (Some(true), Some(true)));
    assert_eq!(m.capabilities.pictures, None);
    assert!(m.opens.is_empty());
    assert_eq!(m.capabilities.embeds.as_deref(), Some(&[][..]));
}
