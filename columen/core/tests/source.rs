//! What the kernel's source must keep saying.

#![allow(clippy::unwrap_used)]

/// A core's block comes to name no thread in one place only,
/// `stand_down`, which counts for a core in a call of its own
/// (review findings C-B-6, C-B-7): a new place that stops a
/// thread calls it, or this fails.
#[test]
fn a_core_stops_running_a_thread_in_one_place_only() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let needle = ["set_run(", "None)"];
    let mut found = Vec::new();
    for file in std::fs::read_dir(dir).unwrap() {
        let path = file.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let mut inside = String::new();
        for line in text.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("pub(crate) fn ") {
                inside = rest.split(['(', '<']).next().unwrap().to_string();
            } else if let Some(rest) = line.trim_start().strip_prefix("fn ") {
                inside = rest.split(['(', '<']).next().unwrap().to_string();
            } else if let Some(rest) = line.trim_start().strip_prefix("pub fn ") {
                inside = rest.split(['(', '<']).next().unwrap().to_string();
            }
            let code = line.split("//").next().unwrap();
            if needle.iter().all(|n| code.contains(n)) {
                found.push(inside.clone());
            }
        }
    }
    assert_eq!(found, ["stand_down"], "{found:?}");
}
