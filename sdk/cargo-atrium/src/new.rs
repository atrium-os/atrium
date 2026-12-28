//! `cargo atrium new` (dev-tools.md §5.5, app-composition.md §4.3): a
//! project from an SDK template.
//!
//! Templates live in `sdk/templates/<name>/` and are built into the tool.
//! `{{name}}`, `{{title}}`, `{{id}}` and `{{registry}}` are filled in;
//! `{{dep:<crate>}}` becomes a registry dependency on the SDK crate, or,
//! with `--sdk-path <atrium checkout>`, a path dependency on it (how the
//! SDK's own tests build templates before the registry is published).

use std::path::{Path, PathBuf};

/// Where the SDK registry's index is (opifex.md §8.4: the catalog's Pages
/// site under /sdk/; a domain later redirects from here).
pub const REGISTRY: &str = "sparse+https://atrium-os.github.io/catalog/sdk/index/";
/// The SDK version templates ask for.
pub const SDK_VERSION: &str = "0.1";

/// (file in the template, where it goes, text).
type File = (&'static str, &'static str, &'static str);

const APP: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/app/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/app/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/app/src/main.rs")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/app/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/app/cargo-config.toml.tmpl")),
];

const C_APP: &[File] = &[
    ("Makefile.tmpl", "Makefile", include_str!("../../templates/c-app/Makefile.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/c-app/atrium.toml.tmpl")),
    ("main.c.tmpl", "{{name}}.c", include_str!("../../templates/c-app/main.c.tmpl")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/c-app/gitignore.tmpl")),
];

const VIEWER: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/viewer/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/viewer/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/viewer/src/main.rs")),
    ("src/lib.rs", "src/lib.rs", include_str!("../../templates/viewer/src/lib.rs")),
    ("src/bin/decode.rs", "src/bin/decode.rs", include_str!("../../templates/viewer/src/bin/decode.rs")),
    ("fuzz/seed.bmp", "fuzz/corpus/worker-decode/seed.bmp", include_str!("../../templates/viewer/fuzz/seed.bmp")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/viewer/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/viewer/cargo-config.toml.tmpl")),
];

const INDEXER: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/indexer/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/indexer/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/indexer/src/main.rs")),
    ("src/lib.rs", "src/lib.rs", include_str!("../../templates/indexer/src/lib.rs")),
    ("src/bin/index.rs", "src/bin/index.rs", include_str!("../../templates/indexer/src/bin/index.rs")),
    ("fuzz/seed", "fuzz/corpus/worker-index/seed", include_str!("../../templates/indexer/fuzz/seed")),
    ("fuzz/long-words", "fuzz/corpus/worker-index/long-words", include_str!("../../templates/indexer/fuzz/long-words")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/indexer/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/indexer/cargo-config.toml.tmpl")),
];

const CLIENT: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/client/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/client/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/client/src/main.rs")),
    ("src/lib.rs", "src/lib.rs", include_str!("../../templates/client/src/lib.rs")),
    ("src/bin/parse.rs", "src/bin/parse.rs", include_str!("../../templates/client/src/bin/parse.rs")),
    ("fuzz/seed.json", "fuzz/corpus/worker-parse/seed.json", include_str!("../../templates/client/fuzz/seed.json")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/client/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/client/cargo-config.toml.tmpl")),
];

const MEDIA: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/media/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/media/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/media/src/main.rs")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/media/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/media/cargo-config.toml.tmpl")),
];

const SERVICE: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/service/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/service/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/service/src/main.rs")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/service/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/service/cargo-config.toml.tmpl")),
];

const STATUS_ITEM: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/status-item/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/status-item/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/status-item/src/main.rs")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/status-item/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/status-item/cargo-config.toml.tmpl")),
];

const SERVER: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/server/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/server/atrium.toml.tmpl")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/server/src/main.rs")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/server/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/server/cargo-config.toml.tmpl")),
];

const GAME: &[File] = &[
    ("Cargo.toml.tmpl", "Cargo.toml", include_str!("../../templates/game/Cargo.toml.tmpl")),
    ("atrium.toml.tmpl", "atrium.toml", include_str!("../../templates/game/atrium.toml.tmpl")),
    ("level.toml", "level.toml", include_str!("../../templates/game/level.toml")),
    ("art/pieces.gltf", "art/pieces.gltf", include_str!("../../templates/game/art/pieces.gltf")),
    ("src/main.rs", "src/main.rs", include_str!("../../templates/game/src/main.rs")),
    ("src/rules.rs", "src/rules.rs", include_str!("../../templates/game/src/rules.rs")),
    ("gitignore.tmpl", ".gitignore", include_str!("../../templates/game/gitignore.tmpl")),
    ("cargo-config.toml.tmpl", ".cargo/config.toml", include_str!("../../templates/game/cargo-config.toml.tmpl")),
];

/// (template, what it is, its files).
pub const TEMPLATES: &[(&str, &str, &[File])] = &[
    ("app", "a window and nothing else: start here for an app that opens no files and uses no network", APP),
    ("c-app", "the same in C: a window on libatrium, a Makefile on atrium.app.mk (make, make run)", C_APP),
    ("viewer", "opens files the person picks and parses them in a worker with no capabilities (a BMP viewer)", VIEWER),
    ("indexer", "keeps one worker for the app's run and talks to it in messages (word counts of opened text)", INDEXER),
    ("client", "fetches through Nuntius (net-fetch) and parses each response in a worker (a JSON Feed reader)", CLIENT),
    ("media", "plays opened audio and video in the system's media player, embedded through Limen (no codecs in the app)", MEDIA),
    ("service", "provides a role to other apps: a share target that keeps the text people share to it", SERVICE),
    ("status-item", "an item in the bar with a menu and no window, opened at sign-in if the person allows it", STATUS_ITEM),
    ("server", "a windowless HTTP server on port 8080 that devices on the person's network may reach, if they allow it", SERVER),
    ("game", "a 3D game on Ludus: a level in level.toml, pieces from glTF files, and rules that push a ball about", GAME),
];

/// Where an SDK crate is in an Atrium checkout.
fn sdk_crate_path(root: &Path, krate: &str) -> PathBuf {
    match krate {
        "atrium-message" | "atrium-worker" | "atrium-schema" => root.join("sdk").join(krate),
        other => root.join(other),
    }
}

pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= 48 && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub struct Opts<'a> {
    pub name:     &'a str,
    pub template: &'a str,
    pub id:       Option<&'a str>,
    pub sdk_path: Option<&'a Path>,
    pub registry: &'a str,
}

fn title(name: &str) -> String {
    let mut s: String = name.replace('-', " ");
    if let Some(f) = s.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    s
}

/// The template's files, filled in: (relative path, text).
pub fn render(o: &Opts) -> Result<Vec<(String, String)>, String> {
    if !valid_name(o.name) {
        return Err(format!("{:?}: a name is lowercase letters, digits and dashes", o.name));
    }
    let (_, _, files) = TEMPLATES.iter().find(|t| t.0 == o.template)
        .ok_or_else(|| format!("no template {:?} (cargo atrium new --list)", o.template))?;
    let id = o.id.map(str::to_string).unwrap_or_else(|| format!("org.example.{}", o.name));
    let mut out = Vec::new();
    for (_, to, text) in files.iter() {
        if o.sdk_path.is_some() && *to == ".cargo/config.toml" {
            continue;
        }
        let mut t = text.replace("{{name}}", o.name).replace("{{crate}}", &o.name.replace('-', "_")).replace("{{title}}", &title(o.name))
            .replace("{{id}}", &id).replace("{{registry}}", o.registry);
        while let Some(at) = t.find("{{dep:") {
            let end = t[at..].find("}}").ok_or("a {{dep: without }}")? + at;
            let krate = &t[at + 6..end];
            let dep = match o.sdk_path {
                Some(root) => format!("{{ path = {:?} }}", sdk_crate_path(root, krate).display().to_string()),
                None => format!("{{ version = \"{SDK_VERSION}\", registry = \"atrium\" }}"),
            };
            t.replace_range(at..end + 2, &dep);
        }
        out.push((to.replace("{{name}}", o.name), t));
    }
    Ok(out)
}

/// Write the project into `dir` (which must not exist, or be empty).
pub fn create(dir: &Path, o: &Opts) -> Result<Vec<String>, String> {
    let files = render(o)?;
    if dir.exists() && std::fs::read_dir(dir).map(|mut d| d.next().is_some()).unwrap_or(true) {
        return Err(format!("{} exists and isn't empty", dir.display()));
    }
    let mut written = Vec::new();
    for (rel, text) in files {
        let p = dir.join(&rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))?;
        written.push(rel);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_templates() {
        for (t, worker) in [("viewer", "decode"), ("indexer", "index"), ("client", "parse")] {
            let o = Opts { name: "my-app", template: t, id: None, sdk_path: None, registry: REGISTRY };
            let f = render(&o).unwrap();
            assert!(f.iter().all(|x| !x.1.contains("{{")), "{t}: unfilled placeholder");
            let bin = f.iter().find(|x| x.0 == format!("src/bin/{worker}.rs")).unwrap();
            assert!(bin.1.contains(&format!("atrium_worker::main!(my_app::workers::{worker});")), "{}", bin.1);
            assert!(f.iter().any(|x| x.0.starts_with(&format!("fuzz/corpus/worker-{worker}/seed"))));
            let m = &f.iter().find(|x| x.0 == "atrium.toml").unwrap().1;
            let (findings, _, _) = crate::check::manifest(m);
            assert!(findings.iter().all(|x| x.level != crate::check::Level::Error), "{t}: {findings:?}");
            let cargo = &f.iter().find(|x| x.0 == "Cargo.toml").unwrap().1;
            let targets = crate::fuzz::targets(cargo, Some(m)).unwrap();
            assert_eq!(targets.len(), 1, "{t}");
            assert_eq!(targets[0].name, format!("worker:{worker}"));
            assert_eq!(targets[0].function, format!("my_app::workers::{worker}"));
        }
    }

    #[test]
    fn service() {
        let o = Opts { name: "my-service", template: "service", id: None, sdk_path: None, registry: REGISTRY };
        let f = render(&o).unwrap();
        assert!(f.iter().all(|x| !x.1.contains("{{")), "unfilled placeholder");
        let m = &f.iter().find(|x| x.0 == "atrium.toml").unwrap().1;
        assert!(m.contains("implements = [\"share-target\"]"), "{m}");
        let (findings, _, _) = crate::check::manifest(m);
        assert!(findings.iter().all(|x| x.level != crate::check::Level::Error), "{findings:?}");
    }

    #[test]
    fn background_templates() {
        for (t, line) in [("status-item", "Opens when you sign in"), ("server", "Lets devices on your network connect on port 8080")] {
            let o = Opts { name: "my-bg", template: t, id: None, sdk_path: None, registry: REGISTRY };
            let f = render(&o).unwrap();
            assert!(f.iter().all(|x| !x.1.contains("{{")), "{t}: unfilled placeholder");
            let m = &f.iter().find(|x| x.0 == "atrium.toml").unwrap().1;
            let man = portcullis_toml::Manifest::from_str(m).unwrap();
            assert!(portcullis_toml::validate(&man).errors.is_empty(), "{t}");
            assert!(man.resident().is_some(), "{t}: runs in the background");
            assert!(man.background_lines().iter().any(|l| l.starts_with(line)), "{t}: {:?}", man.background_lines());
            let (findings, _, _) = crate::check::manifest(m);
            assert!(findings.iter().all(|x| x.level != crate::check::Level::Error), "{t}: {findings:?}");
        }
        let f = render(&Opts { name: "my-bg", template: "status-item", id: None, sdk_path: Some(Path::new("/src/atrium")), registry: REGISTRY }).unwrap();
        assert!(f.iter().any(|x| x.0 == "Cargo.toml" && x.1.contains("forum-ctl = { path = \"/src/atrium/forum-ctl\" }")));
    }

    #[test]
    fn c_app() {
        let o = Opts { name: "hello", template: "c-app", id: Some("org.x.hello"), sdk_path: None, registry: REGISTRY };
        let f = render(&o).unwrap();
        let names: Vec<&str> = f.iter().map(|x| x.0.as_str()).collect();
        assert!(names.contains(&"hello.c") && names.contains(&"Makefile"), "{names:?}");
        assert!(f.iter().any(|x| x.0 == "atrium.toml" && x.1.contains("entry = \"hello\"") && x.1.contains("org.x.hello")));
        assert!(!f.iter().any(|x| x.1.contains("{{")));
    }

    #[test]
    fn registry_and_path_dependencies() {
        let o = Opts { name: "hello-world", template: "app", id: None, sdk_path: None, registry: REGISTRY };
        let f = render(&o).unwrap();
        let cargo = &f.iter().find(|x| x.0 == "Cargo.toml").unwrap().1;
        assert!(cargo.contains("pergola = { version = \"0.1\", registry = \"atrium\" }"), "{cargo}");
        let m = &f.iter().find(|x| x.0 == "atrium.toml").unwrap().1;
        assert!(m.contains("id = \"org.example.hello-world\"") && m.contains("name = \"Hello world\""));
        assert!(f.iter().any(|x| x.0 == ".cargo/config.toml" && x.1.contains(REGISTRY)));
        assert!(f.iter().all(|x| !x.1.contains("{{")), "unfilled placeholder");
        let root = Path::new("/src/atrium");
        let f = render(&Opts { sdk_path: Some(root), ..o }).unwrap();
        let cargo = &f.iter().find(|x| x.0 == "Cargo.toml").unwrap().1;
        assert!(cargo.contains("pergola = { path = \"/src/atrium/pergola\" }"), "{cargo}");
        assert!(!f.iter().any(|x| x.0 == ".cargo/config.toml"));
        // Its manifest passes check.
        let (findings, consent, _) = crate::check::manifest(m);
        assert!(findings.is_empty(), "{findings:?}");
        assert!(!consent.is_empty());
    }

    #[test]
    fn game() {
        let o = Opts { name: "my-game", template: "game", id: None, sdk_path: None, registry: REGISTRY };
        let f = render(&o).unwrap();
        assert!(f.iter().all(|x| !x.1.contains("{{")), "unfilled placeholder");
        let text = |name: &str| &f.iter().find(|x| x.0 == name).unwrap_or_else(|| panic!("no {name}")).1;
        let (findings, _, _) = crate::check::manifest(text("atrium.toml"));
        assert!(findings.is_empty(), "{findings:?}");
        // limend draws a scene for an app whose manifest asks for one.
        let man = portcullis_toml::Manifest::from_str(text("atrium.toml")).unwrap();
        assert_eq!(man.capabilities.embeds.as_deref(), Some(&["scene".to_string()][..]));
        // Every piece's file comes with the project, and git keeps what is cooked out.
        let level: toml::Value = text(crate::level::SOURCE).parse().unwrap();
        for piece in level["piece"].as_array().unwrap() {
            let art: serde_json::Value = serde_json::from_str(text(piece["file"].as_str().unwrap())).unwrap();
            assert!(art["nodes"].as_array().unwrap().iter().any(|n| n["name"].as_str() == piece["node"].as_str()), "{piece}");
        }
        assert!(text(".gitignore").contains(&format!("/{}\n", crate::level::COOKED)));
        let f = render(&Opts { sdk_path: Some(Path::new("/src/atrium")), ..o }).unwrap();
        assert!(f.iter().any(|x| x.0 == "Cargo.toml" && x.1.contains("ludus = { path = \"/src/atrium/ludus\" }")));
    }

    #[test]
    fn names() {
        assert!(valid_name("a") && valid_name("photo-viewer2"));
        for n in ["", "A", "-x", "x_y", "x/y", "../x", &"a".repeat(49)] {
            assert!(!valid_name(n), "{n}");
        }
        assert!(render(&Opts { name: "x", template: "nope", id: None, sdk_path: None, registry: REGISTRY }).is_err());
    }
}
