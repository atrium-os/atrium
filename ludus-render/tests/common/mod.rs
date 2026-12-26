//! What the tests that draw on a device share.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

/// The directory of compiled shaders: where `LUDUS_SHADERS` says, else the
/// crate's own where these tests were built, else `/shaders`, where the
/// bundle has them that the jailed gate runs these tests from.
pub fn shaders() -> PathBuf {
    if let Some(named) = std::env::var_os("LUDUS_SHADERS") {
        return named.into();
    }
    let built = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/shaders"));
    if built.is_dir() { built } else { "/shaders".into() }
}

/// Held by a test for as long as it runs, so that one test at a time has a
/// device whatever the harness was told: a bundle's entry is run without
/// arguments. A test that failed while holding it does not stop the rest.
pub fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Says a line where the harness does not keep it back: a gate that runs
/// these tests without arguments reads it.
pub fn say(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

/// Says once which adapter the tests draw on.
pub fn adapter(name: &str) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| say(&format!("adapter: {name}")));
}
