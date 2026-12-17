//! Live guest subscriber probe for `forum-bar` Game Mode status reader.
//!
//! Subscribes via `forum_bar::game_mode::follow()` to live `moderamend-status.sock`,
//! records `active: true` -> `active: false` -> `active: true` -> fail-open
//! (`available: false, active: false`) after `moderamend` `SIGKILL`, plus verifies
//! `query_status_fail_open()` on the dead socket.

use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

#[path = "../src/game_mode.rs"]
#[allow(dead_code)]
mod game_mode;

#[path = "../src/power.rs"]
#[allow(dead_code)]
mod power;

use game_mode::{follow, query_status_fail_open, GameModeShown};

fn wait_for<F>(
    rx: &Receiver<GameModeShown>,
    timeout: Duration,
    seen: &mut Vec<GameModeShown>,
    mut pred: F,
) -> Option<GameModeShown>
where
    F: FnMut(&GameModeShown) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let rem = deadline.saturating_duration_since(now);
        match rx.recv_timeout(rem.min(Duration::from_millis(250))) {
            Ok(st) => {
                seen.push(st.clone());
                if pred(&st) {
                    return Some(st);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn touch(path: &PathBuf, text: &str) -> bool {
    match File::create(path).and_then(|mut f| f.write_all(text.as_bytes())) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("forum-bar probe: failed writing {}: {e}", path.display());
            false
        }
    }
}

fn main() -> ExitCode {
    let Some(work_dir) = env::args().nth(1).map(PathBuf::from) else {
        eprintln!("usage: gm-bar-probe <work-dir>");
        return ExitCode::from(2);
    };

    let rx = follow();
    let mut seen = Vec::new();

    // Wait for initial live snapshot from moderamend-status.sock (or active=false connect).
    let Some(init) = wait_for(&rx, Duration::from_secs(8), &mut seen, |s| s.available) else {
        eprintln!("forum-bar probe: timed out waiting for initial live snapshot ({seen:?})");
        return ExitCode::from(1);
    };
    if !touch(&work_dir.join("bar.ready"), &format!("{init:?}\n")) {
        return ExitCode::from(1);
    }

    // Phase 1: transition to active: true with owner + game jail.
    let p1 = if init.active {
        init
    } else {
        let Some(s) = wait_for(&rx, Duration::from_secs(10), &mut seen, |s| {
            s.available && s.active
        }) else {
            eprintln!("forum-bar probe: timed out waiting for active=true ({seen:?})");
            return ExitCode::from(1);
        };
        s
    };
    let p1_ok = p1.owner.as_deref() == Some("alice")
        && p1.jail_name.as_deref() == Some("app-org-atrium-game");
    if !p1_ok {
        eprintln!("forum-bar probe: unexpected active snapshot {p1:?}");
        return ExitCode::from(1);
    }
    if !touch(&work_dir.join("bar.phase1"), &format!("{p1:?}\n")) {
        return ExitCode::from(1);
    }

    // Phase 2: transition back to active: false (available stays true) on release.
    let Some(p2) = wait_for(&rx, Duration::from_secs(10), &mut seen, |s| {
        s.available && !s.active
    }) else {
        eprintln!("forum-bar probe: timed out waiting for active=false ({seen:?})");
        return ExitCode::from(1);
    };
    if !touch(&work_dir.join("bar.phase2"), &format!("{p2:?}\n")) {
        return ExitCode::from(1);
    }

    // Phase 3: transition back to active: true before moderamend SIGKILL test.
    let Some(p3) = wait_for(&rx, Duration::from_secs(10), &mut seen, |s| {
        s.available && s.active
    }) else {
        eprintln!("forum-bar probe: timed out waiting for second active=true ({seen:?})");
        return ExitCode::from(1);
    };
    if !touch(&work_dir.join("bar.phase3"), &format!("{p3:?}\n")) {
        return ExitCode::from(1);
    }

    // Phase 4: fail-open on moderamend SIGKILL (available == false, active == false).
    let Some(p4) = wait_for(&rx, Duration::from_secs(10), &mut seen, |s| {
        !s.available && !s.active
    }) else {
        eprintln!("forum-bar probe: timed out waiting for fail-open after SIGKILL ({seen:?})");
        return ExitCode::from(1);
    };
    let one_shot = query_status_fail_open();
    if one_shot != GameModeShown::default() {
        eprintln!("forum-bar probe: query_status_fail_open returned non-default {one_shot:?}");
        return ExitCode::from(1);
    }

    let summary = format!(
        "BAR_OK p1=({},{:?},{:?}) p2=({},active={}) p3=({},active={}) fail_open=({},{}) one_shot_default=true\n",
        p1.available,
        p1.owner,
        p1.jail_name,
        p2.available,
        p2.active,
        p3.available,
        p3.active,
        p4.available,
        p4.active
    );
    let _ = fs::write(work_dir.join("bar.passed"), &summary);
    print!("{summary}");
    ExitCode::SUCCESS
}
