//! What the kernel's source must keep saying.

#![allow(clippy::unwrap_used)]

/// A core's block comes to name no thread in one place only,
/// `Kernel::stand_down`, which counts for a core in a call of its
/// own (review findings C-B-6, C-B-7). The types hold it: `set_run`
/// takes a thread, and `clear_run` is private to the module that has
/// `stand_down` alone. This is the backstop: that module has one
/// function beside `clear_run`, one call of it, and no other file
/// writes "no thread" into the block.
#[test]
fn a_core_stops_running_a_thread_in_one_place_only() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let code = |text: &str| -> Vec<String> {
        text.lines()
            .map(|l| l.split("//").next().unwrap().to_string())
            .collect()
    };
    let stand = code(&std::fs::read_to_string(src.join("cores/stand.rs")).unwrap());
    let count = |lines: &[String], what: &str| lines.iter().filter(|l| l.contains(what)).count();
    assert_eq!(count(&stand, "fn "), 2);
    assert_eq!(count(&stand, "fn clear_run("), 1);
    assert_eq!(count(&stand, "fn stand_down<"), 1);
    assert_eq!(count(&stand, "self.clear_run("), 1);
    let cores = code(&std::fs::read_to_string(src.join("cores.rs")).unwrap());
    assert_eq!(count(&cores, "cb::RUN_THREAD, "), 1);
    assert_eq!(count(&cores, "cb::RUN_THREAD, Some(run.thread)"), 1);
    for file in std::fs::read_dir(&src).unwrap() {
        let path = file.unwrap().path();
        if path.is_dir() || path.ends_with("cores.rs") || path.ends_with("layout.rs") {
            continue;
        }
        let other = code(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(count(&other, "RUN_THREAD"), 0, "{path:?}");
    }
}
