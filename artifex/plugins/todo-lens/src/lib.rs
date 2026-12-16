//! The TODOs and FIXMEs in the open files (a sample Artifex plugin,
//! dev-tools.md §3.8): marked as hints, listed in its panel, counted by a
//! palette command, and marked done by a quick fix. Columns are chars
//! (`utf-32`).

use atrium_artifex_ext::{json, Value};

/// One TODO: line, char column of the word, the word, and the rest of the
/// line after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Todo {
    pub line: usize,
    pub col: usize,
    pub word: &'static str,
    pub text: String,
}

/// Most kept from one file.
pub const MAX_TODOS: usize = 1000;
const WORDS: [&str; 2] = ["TODO", "FIXME"];
/// Maximum directory depth walked by [`in_tree`].
pub const MAX_WALK_DEPTH: usize = 16;

/// Returns `start + word_len` iff it fits in `0..=line_len` without overflowing `usize`.
pub fn checked_word_window_end(start: usize, word_len: usize, line_len: usize) -> Option<usize> {
    start.checked_add(word_len).filter(|&end| end <= line_len)
}

/// Returns `true` iff directory traversal may descend from `depth`.
pub fn can_descend_dir(depth: usize) -> bool {
    depth < MAX_WALK_DEPTH
}

/// Returns `true` iff another TODO can be recorded without exceeding [`MAX_TODOS`].
pub fn can_push_todo(current: usize) -> bool {
    current < MAX_TODOS
}

/// The TODOs in `text`: the word whole, not inside another (`TODOS`).
/// Files [`in_tree`] reads at most, and the most of each it reads.
pub const MAX_FILES: usize = 5000;
pub const MAX_FILE: u64 = 512 << 10;

/// The TODOs in the text files under `root` (read-only, the workspace):
/// (files with any, TODOs). Hidden folders and `target` are skipped, links
/// aren't followed, and at most [`MAX_FILES`] files of at most
/// [`MAX_FILE`] each are read, so a huge tree costs a bounded walk.
pub fn in_tree(root: &std::path::Path) -> (usize, usize) {
    let (mut files, mut count, mut seen) = (0usize, 0usize, 0usize);
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let Ok(ft) = e.file_type() else { continue };
            if name.starts_with('.') || ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if can_descend_dir(depth) && name != "target" {
                    stack.push((e.path(), depth + 1));
                }
                continue;
            }
            seen = seen.saturating_add(1);
            if seen > MAX_FILES {
                return (files, count);
            }
            let Ok(f) = std::fs::File::open(e.path()) else { continue };
            let mut bytes = Vec::new();
            if std::io::Read::read_to_end(&mut std::io::Read::take(f, MAX_FILE), &mut bytes).is_err() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else { continue };
            let n = todos(text).len();
            if n > 0 {
                files = files.saturating_add(1);
                count = count.saturating_add(n);
            }
        }
    }
    (files, count)
}

pub fn todos(text: &str) -> Vec<Todo> {
    let mut out = Vec::new();
    for (n, l) in text.lines().enumerate() {
        let c: Vec<char> = l.chars().collect();
        for w in WORDS {
            let wc: Vec<char> = w.chars().collect();
            let mut i = 0;
            while let Some(end) = checked_word_window_end(i, wc.len(), c.len()) {
                let whole = c[i..end] == wc[..]
                    && (i == 0 || !c[i - 1].is_alphanumeric())
                    && c.get(end).is_none_or(|x| !x.is_alphanumeric());
                if whole && can_push_todo(out.len()) {
                    let rest: String = c[end..].iter().collect();
                    let rest = rest.trim_start_matches([':', ' ', '(']).trim().chars().take(200).collect();
                    out.push(Todo { line: n, col: i, word: w, text: rest });
                    i = end;
                } else {
                    i += 1;
                }
            }
        }
    }
    out.sort_by_key(|t| (t.line, t.col));
    out
}

fn range(t: &Todo) -> Value {
    let end_col = t.col.saturating_add(t.word.chars().count());
    json!({ "start": { "line": t.line, "character": t.col }, "end": { "line": t.line, "character": end_col } })
}

/// `textDocument/publishDiagnostics` for `uri`: hints (severity 4).
pub fn diagnostics(uri: &str, todos: &[Todo]) -> Value {
    let d: Vec<Value> = todos.iter().map(|t| json!({ "range": range(t), "severity": 4, "source": "todo",
        "message": if t.text.is_empty() { t.word.to_string() } else { format!("{}: {}", t.word, t.text) } })).collect();
    json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": { "uri": uri, "diagnostics": d } })
}

/// The quick fixes on `line`: each TODO there, made DONE.
pub fn fixes(uri: &str, todos: &[Todo], line: usize) -> Value {
    Value::Array(todos.iter().filter(|t| t.line == line).map(|t| json!({
        "title": format!("Mark this {} done", t.word), "kind": "quickfix",
        "edit": { "changes": { uri: [{ "range": range(t), "newText": "DONE" }] } }
    })).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_without_hidden_folders_targets_or_links() {
        let d = std::env::temp_dir().join(format!("todo-lens-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for (f, s) in [("a.rs", "// TODO one\n// FIXME two\n"), ("src/b.md", "TODO three\n"), ("c.txt", "none\n"),
                       (".git/x", "TODO hidden\n"), ("target/y.rs", "TODO built\n")] {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), s).unwrap();
        }
        std::os::unix::fs::symlink(d.join("a.rs"), d.join("link.rs")).unwrap();
        assert_eq!(in_tree(&d), (2, 3));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn whole_words_with_what_follows() {
        let t = todos("// TODO: say more\nlet TODOS = 1; // FIXME(ana) leaks\nx // TODO\n");
        assert_eq!(t.iter().map(|t| (t.line, t.col, t.word, t.text.as_str())).collect::<Vec<_>>(),
                   vec![(0, 3, "TODO", "say more"), (1, 18, "FIXME", "ana) leaks"), (2, 5, "TODO", "")]);
        let f = fixes("artifex:///a.rs", &t, 1);
        assert_eq!(f[0]["edit"]["changes"]["artifex:///a.rs"][0]["range"]["end"]["character"], 23);
        assert_eq!(diagnostics("artifex:///a.rs", &t)["params"]["diagnostics"][0]["message"], "TODO: say more");
    }
}

#[cfg(test)]
mod w20_tests {
    use super::*;

    #[test]
    fn word_window_depth_and_todo_bounds() {
        assert_eq!(checked_word_window_end(2, 4, 6), Some(6));
        assert_eq!(checked_word_window_end(usize::MAX, 4, usize::MAX), None);
        assert!(can_descend_dir(MAX_WALK_DEPTH - 1));
        assert!(!can_descend_dir(MAX_WALK_DEPTH));
        assert!(can_push_todo(MAX_TODOS - 1));
        assert!(!can_push_todo(MAX_TODOS));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_word_window_end_in_bounds() {
        let start: usize = kani::any();
        let wlen: usize = kani::any();
        let llen: usize = kani::any();
        match checked_word_window_end(start, wlen, llen) {
            Some(end) => {
                assert!(start <= end);
                assert!(end <= llen);
                assert_eq!(end - start, wlen);
            }
            None => {
                assert!(start.checked_add(wlen).is_none_or(|e| e > llen));
            }
        }
    }

    #[kani::proof]
    fn verify_can_descend_dir_bounded() {
        let depth: usize = kani::any();
        assert_eq!(can_descend_dir(depth), depth < MAX_WALK_DEPTH);
    }

    #[kani::proof]
    fn verify_can_push_todo_bounded() {
        let cur: usize = kani::any();
        assert_eq!(can_push_todo(cur), cur < MAX_TODOS);
    }
}
