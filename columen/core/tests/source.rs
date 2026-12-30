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

/// A number a program chose reaches a table through `within` (the
/// processor's guesses go past a comparison, review finding C-SP-1):
/// every function that turns such a number into a place calls it.
#[test]
fn a_programs_number_is_cut_to_its_table_everywhere() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for (file, function) in [
        ("handle.rs", "fn any_in_cnode<"),
        ("object.rs", "fn table_word<"),
        ("cores.rs", "fn block("),
        ("cores.rs", "fn vector_at("),
        ("kernel.rs", "fn header_of("),
        ("ready.rs", "fn ready_word("),
        ("threads.rs", "fn buffer_word("),
        ("threads.rs", "fn buffer_store("),
        ("wait.rs", "fn copy_words("),
    ] {
        let text = std::fs::read_to_string(src.join(file)).unwrap();
        let (_, from) = text.split_once(function).unwrap();
        // As far as the function's own closing brace.
        let (body, _) = from.split_once("\n    }\n").unwrap();
        assert_eq!(body.matches("within(").count(), 1, "{file}: {function}");
    }
}
