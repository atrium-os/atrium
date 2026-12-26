//! peregrinus-launch-static compiles peregrinus-runtime's sources under its own manifest, so
//! the two manifests and lock files must not drift apart. The test lives here because this
//! crate builds on any host, and those two only for FreeBSD.

use std::collections::{BTreeMap, BTreeSet};

fn read(rel: &str) -> String {
    std::fs::read_to_string(format!("{}/../{rel}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The lines of one `[section]`, comments and blanks dropped.
fn section(manifest: &str, name: &str) -> BTreeSet<String> {
    let mut on = false;
    let mut out = BTreeSet::new();
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            on = line == format!("[{name}]");
        } else if on && !line.is_empty() && !line.starts_with('#') {
            out.insert(line.to_string());
        }
    }
    assert!(!out.is_empty(), "no [{name}] section");
    out
}

/// `name -> versions` of a lock file.
fn locked(lock: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut name = None;
    for line in lock.lines() {
        if let Some(n) = line.strip_prefix("name = ") {
            name = Some(n.trim_matches('"').to_string());
        } else if let (Some(v), Some(n)) = (line.strip_prefix("version = "), name.take()) {
            out.entry(n).or_default().insert(v.trim_matches('"').to_string());
        }
    }
    out
}

#[test]
fn the_dependency_lists_match_except_the_engine_revision() {
    let ours = section(&read("peregrinus-launch-static/Cargo.toml"), "dependencies");
    let theirs = section(&read("peregrinus-runtime/Cargo.toml"), "dependencies");
    let engine = |l: &String| l.starts_with("vaahana-x86-user ");
    let rest = |s: &BTreeSet<String>| s.iter().filter(|l| !engine(l)).cloned().collect::<BTreeSet<_>>();
    assert_eq!(rest(&ours), rest(&theirs));
    // The engine line differs in its revision and in nothing else.
    let rev_cut = |s: &BTreeSet<String>| {
        let l = s.iter().find(|l| engine(l)).expect("an engine dependency").clone();
        let a = l.find("rev = \"").expect("a pinned revision");
        let b = a + 7 + l[a + 7..].find('"').unwrap();
        format!("{}{}", &l[..a], &l[b + 1..])
    };
    assert_eq!(rev_cut(&ours), rev_cut(&theirs));
}

#[test]
fn both_lock_files_resolve_shared_crates_to_the_same_versions() {
    let ours = locked(&read("peregrinus-launch-static/Cargo.lock"));
    let theirs = locked(&read("peregrinus-runtime/Cargo.lock"));
    let mut shared = 0;
    for (name, versions) in &ours {
        // The engine itself is at another revision (same version string or not).
        if let Some(t) = theirs.get(name) {
            assert_eq!(versions, t, "{name} is locked differently");
            shared += 1;
        }
    }
    assert!(shared > 50, "only {shared} crates in common: wrong files?");
}
