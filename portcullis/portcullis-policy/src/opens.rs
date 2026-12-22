//! Default apps per file type (opening-files.md §5.2): the user's own
//! choices over the system's, in `/var/db/atrium/<user>/opens.toml` next
//! to their policy. Installing an app changes nothing here; only
//! Scrinium's Open with sheet and Curia change it, each with a press
//! token (D7), through portcullisd.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use atrium_types::Family;
use serde::{Deserialize, Serialize};

/// The system's first choices, by type, then by family.
pub const PLAYER: &str = "org.atrium.player";
pub const WRITE: &str = "org.atrium.write";
pub const SHEETS: &str = "org.atrium.sheets";
pub const SLIDES: &str = "org.atrium.slides";
pub const DIAGRAM: &str = "org.atrium.diagram";
/// The Navigator shows documents through its document worker (limen
/// `doc-viewer`), and pictures when Image is not installed.
pub const NAVIGATOR: &str = "org.atrium.navigator";
/// Image, the picture viewer (image-viewer.md): the pictures the system's
/// image decoder reads (D5).
pub const IMAGE: &str = "org.atrium.image";

/// Whether pictures open in Image before the person chooses. Off until
/// Image's open-from-Files VM check passes (image-viewer.md §6, review M3):
/// until then the Navigator stays the default and Image is a choice in Open
/// with. The `image-default` feature turns it on for that check's
/// portcullisd only.
pub const IMAGE_IS_DEFAULT: bool = cfg!(feature = "image-default");

/// The picture types Image opens: what `org.atrium.image-decode` decodes.
pub const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp", "image/svg+xml"];

/// The system's default for a type, before the user chooses.
pub fn system_default(mime: &str) -> Option<&'static str> {
    let t = atrium_types::by_mime(mime)?;
    match (t.mime, t.family) {
        (m, _) if IMAGE_TYPES.contains(&m) => Some(if IMAGE_IS_DEFAULT { IMAGE } else { NAVIGATOR }),
        ("application/pdf", _) => Some(NAVIGATOR),
        (
            "application/vnd.atrium.odiagram"
            | "application/vnd.atrium.ostencil"
            | "application/vnd.ms-visio.drawing.main+xml"
            | "application/vnd.ms-visio.stencil.main+xml"
            | "application/vnd.ms-visio.template.main+xml"
            | "application/vnd.ms-visio.drawing.macroenabled.main+xml"
            | "application/vnd.ms-visio.stencil.macroenabled.main+xml"
            | "application/vnd.ms-visio.template.macroenabled.main+xml"
            | "application/vnd.visio"
            | "application/vnd.visio.xml"
            | "application/vnd.oasis.opendocument.graphics"
            | "application/vnd.jgraph.mxfile"
            | "application/vnd.excalidraw+json"
            | "text/vnd.mermaid"
            | "text/vnd.graphviz"
            | "text/x-plantuml"
            | "text/x-d2",
            _,
        ) => Some(DIAGRAM),
        ("text/plain" | "text/markdown" | "application/json" | "application/xml", _) => Some(WRITE),
        (_, Family::Audio | Family::Video) => Some(PLAYER),
        (_, Family::Document | Family::Text) => Some(WRITE),
        (_, Family::Spreadsheet) => Some(SHEETS),
        (_, Family::Presentation) => Some(SLIDES),
        (_, Family::WebPage | Family::Image) => Some(NAVIGATOR),
        (_, Family::Archive | Family::Program | Family::Link | Family::Bundle) => None,
    }
}

/// The system's second choice when its first is not installed: pictures go
/// back to the Navigator's document worker.
fn fallback(system: &str) -> Option<&'static str> {
    (system == IMAGE).then_some(NAVIGATOR)
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    /// Media type -> app id: what the user chose.
    #[serde(default)]
    pub chosen: BTreeMap<String, String>,
}

impl Defaults {
    pub fn user_path(user: &str) -> PathBuf {
        PathBuf::from("/var/db/atrium").join(user).join("opens.toml")
    }

    /// Missing file: no choices yet.
    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, toml::to_string_pretty(self).map_err(io::Error::other)?)?;
        fs::rename(&tmp, path)
    }

    /// The app that opens `mime`: the user's choice, else the system's,
    /// as long as that app is installed and still declares the type
    /// (`declares`). `None`: ask, in the Open with sheet.
    pub fn app_for(&self, mime: &str, declares: impl Fn(&str) -> bool) -> Option<String> {
        resolve_open_app(
            self.chosen.get(mime).map(String::as_str),
            system_default(mime),
            atrium_types::by_mime(mime).is_some_and(|t| t.family.declarable()),
            declares,
        )
    }

    /// Choose `app` for `mime`. Refused for a type the table doesn't know
    /// or never opens in an app; the caller checks the app declares it.
    pub fn choose(&mut self, mime: &str, app: &str) -> Result<(), String> {
        match atrium_types::by_mime(mime) {
            Some(t) if t.family.declarable() => {
                self.chosen.insert(mime.to_string(), app.to_string());
                Ok(())
            }
            Some(_) => Err(format!("{mime} files are never opened in an app")),
            None => Err(format!("{mime} is not a type Atrium knows")),
        }
    }
}

/// Pure media-type default resolution without map lookup.
pub fn resolve_open_app(
    chosen: Option<&str>,
    system: Option<&str>,
    declarable_ok: bool,
    declares: impl Fn(&str) -> bool,
) -> Option<String> {
    if !declarable_ok {
        return None;
    }
    chosen
        .into_iter()
        .chain(system)
        .chain(system.and_then(fallback))
        .find(|a| declares(a))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_defaults() {
        assert_eq!(system_default("audio/flac"), Some(PLAYER));
        assert_eq!(system_default("video/mp4"), Some(PLAYER));
        assert_eq!(system_default("application/vnd.oasis.opendocument.text"), Some(WRITE));
        assert_eq!(system_default("application/vnd.oasis.opendocument.spreadsheet"), Some(SHEETS));
        assert_eq!(system_default("text/csv"), Some(SHEETS));
        assert_eq!(system_default("application/pdf"), Some(NAVIGATOR));
        let picture = if IMAGE_IS_DEFAULT { IMAGE } else { NAVIGATOR };
        assert_eq!(system_default("image/png"), Some(picture));
        assert_eq!(system_default("image/svg+xml"), Some(picture));
        // Types the decoder doesn't read stay with the Navigator.
        assert_eq!(system_default("image/tiff"), Some(NAVIGATOR));
        assert_eq!(system_default("application/x-executable"), None);
        assert_eq!(system_default("application/zip"), None);
        assert_eq!(system_default("nope/nope"), None);
    }

    #[test]
    fn pictures_go_to_image_and_back_to_the_navigator_without_it() {
        let d = Defaults::default();
        let both = |a: &str| a == IMAGE || a == NAVIGATOR;
        let picture = if IMAGE_IS_DEFAULT { IMAGE } else { NAVIGATOR };
        assert_eq!(d.app_for("image/jpeg", both).as_deref(), Some(picture));
        assert_eq!(d.app_for("image/jpeg", |a| a == NAVIGATOR).as_deref(), Some(NAVIGATOR));
        assert_eq!(d.app_for("image/jpeg", |_| false), None);
        // The fallback is for pictures only.
        assert_eq!(d.app_for("audio/flac", |a| a == NAVIGATOR), None);
    }

    #[test]
    fn diagram_system_defaults() {
        let diagram_mimes = [
            "application/vnd.atrium.odiagram",
            "application/vnd.atrium.ostencil",
            "application/vnd.ms-visio.drawing.main+xml",
            "application/vnd.ms-visio.stencil.main+xml",
            "application/vnd.ms-visio.template.main+xml",
            "application/vnd.ms-visio.drawing.macroenabled.main+xml",
            "application/vnd.ms-visio.stencil.macroenabled.main+xml",
            "application/vnd.ms-visio.template.macroenabled.main+xml",
            "application/vnd.visio",
            "application/vnd.visio.xml",
            "application/vnd.oasis.opendocument.graphics",
            "application/vnd.jgraph.mxfile",
            "application/vnd.excalidraw+json",
            "text/vnd.mermaid",
            "text/vnd.graphviz",
            "text/x-plantuml",
            "text/x-d2",
        ];
        for mime in diagram_mimes {
            assert_eq!(system_default(mime), Some(DIAGRAM), "expected DIAGRAM for {mime}");
        }
        // SVG is a picture, not a diagram: Image shows it (opening-files.md D5).
        assert_ne!(system_default("image/svg+xml"), Some(DIAGRAM));
        // Non-diagram Document types stay routed to Write.
        assert_eq!(
            system_default("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
            Some(WRITE)
        );

        // Every MIME type declared by atrium-diagram/atrium.toml routes to DIAGRAM.
        let manifest_path = format!("{}/../../atrium-diagram/atrium.toml", env!("CARGO_MANIFEST_DIR"));
        let text = fs::read_to_string(&manifest_path)
            .unwrap_or_else(|e| panic!("read {manifest_path}: {e}"));
        let manifest = portcullis_toml::Manifest::from_str(&text)
            .unwrap_or_else(|e| panic!("parse {manifest_path}: {e:?}"));
        assert_eq!(manifest.app.id, DIAGRAM);
        let declared: Vec<&str> = manifest
            .opens
            .iter()
            .flat_map(|o| o.types.iter().map(String::as_str))
            .collect();
        assert_eq!(declared.len(), diagram_mimes.len());
        for mime in declared {
            assert_eq!(
                system_default(mime),
                Some(DIAGRAM),
                "manifest MIME {mime} must resolve to DIAGRAM"
            );
        }
    }

    #[test]
    fn diagram_user_override_and_fallback() {
        let mut d = Defaults::default();
        let custom = "org.example.diagram-alt";
        let both_installed = |a: &str| a == DIAGRAM || a == custom;

        for mime in [
            "application/vnd.atrium.odiagram",
            "application/vnd.ms-visio.drawing.main+xml",
            "application/vnd.excalidraw+json",
            "text/vnd.mermaid",
            "text/x-plantuml",
            "text/x-d2",
        ] {
            assert_eq!(d.app_for(mime, both_installed).as_deref(), Some(DIAGRAM), "{mime}");
            d.choose(mime, custom).unwrap();
            assert_eq!(d.app_for(mime, both_installed).as_deref(), Some(custom), "{mime}");
            // If the user-chosen app no longer declares the type, fall back to DIAGRAM.
            assert_eq!(d.app_for(mime, |a| a == DIAGRAM).as_deref(), Some(DIAGRAM), "{mime}");
            // If no app declares it, ask.
            assert_eq!(d.app_for(mime, |_| false), None, "{mime}");
        }

        // image/svg+xml defaults to NAVIGATOR even if DIAGRAM also declares it,
        // while still honoring an explicit user override.
        assert_eq!(
            d.app_for("image/svg+xml", |a| a == NAVIGATOR || a == DIAGRAM).as_deref(),
            Some(NAVIGATOR)
        );
        d.choose("image/svg+xml", DIAGRAM).unwrap();
        assert_eq!(
            d.app_for("image/svg+xml", |a| a == NAVIGATOR || a == DIAGRAM).as_deref(),
            Some(DIAGRAM)
        );
    }

    #[test]
    fn the_users_choice_then_the_systems_then_ask() {
        let mut d = Defaults::default();
        let installed = |a: &str| a == PLAYER || a == "org.example.music";
        assert_eq!(d.app_for("audio/flac", installed).as_deref(), Some(PLAYER));
        d.choose("audio/flac", "org.example.music").unwrap();
        assert_eq!(d.app_for("audio/flac", installed).as_deref(), Some("org.example.music"));
        // The chosen app gone (or no longer declaring it): the system's.
        assert_eq!(d.app_for("audio/flac", |a| a == PLAYER).as_deref(), Some(PLAYER));
        // Nothing installed that opens it: ask.
        assert_eq!(d.app_for("audio/flac", |_| false), None);
        assert!(d.choose("application/x-shellscript", "org.example.music").is_err());
        assert!(d.choose("audio/x-mine", "org.example.music").is_err());
    }

    #[test]
    fn saved_and_loaded() {
        let p = std::env::temp_dir().join(format!("opens-{}/opens.toml", std::process::id()));
        assert_eq!(Defaults::load(&p).unwrap(), Defaults::default());
        let mut d = Defaults::default();
        d.choose("audio/flac", "org.example.music").unwrap();
        d.save(&p).unwrap();
        assert_eq!(Defaults::load(&p).unwrap(), d);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn app_for_refuses_non_declarable_or_unknown_even_if_in_chosen() {
        let mut d = Defaults::default();
        d.chosen.insert("application/x-executable".into(), "org.evil.app".into());
        d.chosen.insert("application/x-desktop".into(), "org.evil.app".into());
        d.chosen.insert("application/vnd.atrium.insula".into(), "org.evil.app".into());
        d.chosen.insert("nope/nope".into(), "org.evil.app".into());
        assert_eq!(d.app_for("application/x-executable", |_| true), None);
        assert_eq!(d.app_for("application/x-desktop", |_| true), None);
        assert_eq!(d.app_for("application/vnd.atrium.insula", |_| true), None);
        assert_eq!(d.app_for("nope/nope", |_| true), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(16)]
    fn verify_opens_app_for_fail_closed() {
        let has_chosen: bool = kani::any();
        let has_system: bool = kani::any();
        let declarable_ok: bool = kani::any();
        let declares_chosen: bool = kani::any();
        let declares_sys: bool = kani::any();

        let chosen = if has_chosen { Some("org.user.app") } else { None };
        let system = if has_system { Some("org.sys.app") } else { None };
        let res = resolve_open_app(chosen, system, declarable_ok, |a| {
            if a == "org.user.app" { declares_chosen } else { declares_sys }
        });

        if !declarable_ok {
            assert!(res.is_none());
        } else if has_chosen && declares_chosen {
            assert_eq!(res.as_deref(), Some("org.user.app"));
        } else if has_system && declares_sys {
            assert_eq!(res.as_deref(), Some("org.sys.app"));
        } else {
            assert!(res.is_none());
        }
    }
}
