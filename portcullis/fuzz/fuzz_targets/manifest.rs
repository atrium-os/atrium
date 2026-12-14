//! Fuzz `atrium.toml` manifest parsing, validation, and jail config build.
//! Asserts no panics and security invariants on validated output:
//! valid jail name, safe `exec.start`, no `..` traversal in mount paths,
//! no injection characters, and vnet isolation defaults.
#![no_main]

use std::path::{Component, PathBuf};

use libfuzzer_sys::fuzz_target;
use portcullis_jail::{build, BuildOpts, Value, APP_DEVFS_RULESET};
use portcullis_toml::{validate, Manifest};

fn has_parent_dir(p: &std::path::Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
}

fn has_injection_chars(s: &str) -> bool {
    s.bytes()
        .any(|b| b == 0 || b == b'\n' || b == b'\r' || b == b'"' || b == b'\'' || b == b'$' || b == b'\\' || b == b';')
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    let Ok(manifest) = Manifest::from_str(text) else {
        return;
    };

    let report = validate(&manifest);
    if !report.is_ok() {
        return;
    }

    let opts = BuildOpts {
        root_path: PathBuf::from("/var/lib/atrium/jails/fuzz-app"),
        host_sockets: PathBuf::from("/atrium/sockets"),
        user_home: PathBuf::from("/home/fuzz"),
        user_name: "fuzzuser".to_string(),
        devfs_ruleset: APP_DEVFS_RULESET,
        instance: None,
        persist: true,
        host_identity: portcullis_identity::derive(&[0x42; 32], &manifest.app.id),
        sysfil: None,
    };

    let Ok(jc) = build(&manifest, &opts) else {
        return;
    };

    // Jail name must be non-empty, single-level (no dots/slashes), and free of injection chars.
    assert!(!jc.name.is_empty(), "jail name must not be empty");
    assert!(
        jc.name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "unexpected char in jail name: {:?}",
        jc.name
    );

    // Every mount must stay rooted under opts.root_path and avoid `..` traversal or injection chars.
    for m in &jc.mounts {
        assert!(
            m.dst.starts_with(&opts.root_path),
            "mount dst escaped jail root: {:?}",
            m.dst
        );
        assert!(
            !has_parent_dir(&m.dst),
            "mount dst contains '..': {:?}",
            m.dst
        );
        assert!(
            !has_parent_dir(&m.src),
            "mount src contains '..': {:?}",
            m.src
        );
        if let Some(s) = m.src.to_str() {
            assert!(!has_injection_chars(s), "injection char in mount src: {s:?}");
        }
        if let Some(d) = m.dst.to_str() {
            assert!(!has_injection_chars(d), "injection char in mount dst: {d:?}");
        }
    }

    // exec.start and other rendered string parameters must contain no `..` or injection chars.
    for (k, v) in &jc.params {
        if let Value::String(s) = v {
            assert!(
                !s.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r'),
                "control char in param {k}: {s:?}"
            );
            if k == "exec.start" {
                assert!(s.starts_with('/'), "exec.start must be absolute: {s:?}");
                assert!(
                    !has_parent_dir(std::path::Path::new(s)),
                    "exec.start contains '..': {s:?}"
                );
                assert!(
                    !has_injection_chars(s) && !s.bytes().any(|b| b.is_ascii_whitespace()),
                    "exec.start contains whitespace or injection chars: {s:?}"
                );
            }
        }
    }

    // Never inherit the host network stack or set ip4/ip6 restrictions on vnet=new.
    let vnet = jc.params.iter().find(|(k, _)| k == "vnet");
    assert!(
        matches!(vnet, Some((_, Value::Symbolic(s))) if s == "new"),
        "expected vnet=new, got {vnet:?}"
    );
    for forbidden in ["ip4", "ip6", "ip4.addr", "ip6.addr"] {
        assert!(!jc.has_set(forbidden), "unexpected param {forbidden} on vnet jail");
    }
});
