//! Runs named tests of one of the renderer's test programs, several times.
//!
//! An app's jail starts its entry with no arguments, so a gate that wants
//! two tests of a file run three times puts this program in as the entry,
//! the test program beside it, and a file `only.txt` at the bundle's root:
//!
//! ```text
//! fixture-reference
//! 3
//! a_test_name
//! another_test_name
//! ```
//!
//! The first line is the program in this one's own directory, the second
//! how many runs, the rest the tests, by their exact names. Each run is the
//! test program's own, one test at a time, and its output is its own; this
//! program adds a line before each run and one at the end. It exits 0 when
//! every run was made, whatever the tests said, since a gate reads the
//! runs' own results: an arm of a comparison may be meant to fail.

use std::path::PathBuf;
use std::process::{Command, ExitCode};

/// No comparison needs more runs or more tests than these.
const MAX_RUNS: usize = 10;
const MAX_TESTS: usize = 16;
const MAX_FILE: u64 = 4096;

fn plain(name: &str, more: &[char]) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || more.contains(&c))
}

fn plan() -> Result<(PathBuf, usize, Vec<String>), String> {
    let exe = std::env::current_exe().map_err(|e| format!("no path of its own: {e}"))?;
    let bin = exe.parent().ok_or("its own path has no directory")?;
    let root = bin.parent().ok_or("its directory has no parent")?;
    let file = root.join("only.txt");
    let size = std::fs::metadata(&file).map_err(|e| format!("{}: {e}", file.display()))?.len();
    if size > MAX_FILE {
        return Err(format!("{} is {size} bytes", file.display()));
    }
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut lines = text.lines();
    let program = lines.next().ok_or("only.txt names no program")?;
    if !plain(program, &['-']) {
        return Err(format!("only.txt names the program '{program}'"));
    }
    let runs: usize = lines.next().and_then(|l| l.parse().ok()).ok_or("only.txt gives no count of runs")?;
    if runs == 0 || runs > MAX_RUNS {
        return Err(format!("only.txt asks for {runs} runs"));
    }
    let tests: Vec<String> = lines.map(str::to_owned).collect();
    if tests.is_empty() || tests.len() > MAX_TESTS || !tests.iter().all(|t| plain(t, &['_'])) {
        return Err(format!("only.txt names {} tests, or one that is no test's name", tests.len()));
    }
    Ok((bin.join(program), runs, tests))
}

fn main() -> ExitCode {
    let (program, runs, tests) = match plan() {
        Ok(plan) => plan,
        Err(why) => {
            eprintln!("fixture-only: {why}");
            return ExitCode::from(2);
        }
    };
    let mut made = 0;
    for run in 1..=runs {
        println!("fixture-only: run {run} of {runs}, {} tests", tests.len());
        match Command::new(&program).args(&tests).args(["--exact", "--test-threads=1"]).status() {
            Ok(status) => {
                made += 1;
                println!("fixture-only: run {run} ended, {status}");
            }
            Err(e) => eprintln!("fixture-only: run {run} did not start: {e}"),
        }
    }
    println!("fixture-only: {made} of {runs} runs made");
    if made == runs {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
