//! Live guest probe for `forum-shelf` (`Shelf`) subscribed to real `praecod`.
//!
//! Verifies against live `praecod` + unprivileged `moderamend` (`uid=65059`):
//! - Tier 1 critical `Event::Posted` is shown immediately
//! - Tier 2 visual `Event::Posted` is shown immediately
//! - Tier 2 `Event::ChimeOnly` creates ZERO visual toast, records into
//!   `silent_review`, queues audible chime ONLY when unlocked (verified `audible == false`
//!   when `SeatState::ActiveLocked` and `audible == true` when `SeatState::ActiveUnlocked`)
//! - Tier 3 non-allowlisted notifications stay absent while the lease is active
//!   and flush as `org.atrium.praeco` `deferred_summary` `Event::Posted` on lease release.

use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use aqueduct::{flag, Connection};
use forum_shelf::{DeliveryOutcome, SeatState, Shelf};
use praeco::proto::{self, op, status, Event};

fn main() -> ExitCode {
    let Some(work_dir) = env::args().nth(1).map(PathBuf::from) else {
        eprintln!("usage: gm-shelf-probe <work-dir>");
        return ExitCode::from(2);
    };

    let sock = praeco::client::socket();
    let seat_path = praeco::seat::path_from_env("SHELF_SEAT");

    let mut conn = match Connection::connect(&sock) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("gm-shelf-probe: connect {}: {e}", sock.display());
            return ExitCode::from(1);
        }
    };
    let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
    if let Err(e) = conn.send_message(proto::CLASS, op::SUBSCRIBE, flag::RESPONSE_EXPECTED, &[]) {
        eprintln!("gm-shelf-probe: subscribe send failed: {e}");
        return ExitCode::from(1);
    }

    let sub_reply = match conn.recv_message() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("gm-shelf-probe: subscribe reply failed: {e}");
            return ExitCode::from(1);
        }
    };
    if sub_reply.flags & flag::IS_RESPONSE == 0 || sub_reply.payload.first() != Some(&status::OK) {
        eprintln!("gm-shelf-probe: praecod refused subscription: {:?}", sub_reply.payload);
        return ExitCode::from(1);
    }

    let mut shelf = Shelf::new("alice");
    shelf.refresh_seat(&seat_path);
    if !shelf.seat_state.is_unlocked() {
        eprintln!("gm-shelf-probe: expected unlocked seat for alice, got {:?}", shelf.seat_state);
        return ExitCode::from(1);
    }

    let ready_path = work_dir.join("shelf.ready");
    if let Err(e) = fs::write(&ready_path, format!("seat={:?}\n", shelf.seat_state)) {
        eprintln!("gm-shelf-probe: write {}: {e}", ready_path.display());
        return ExitCode::from(1);
    }

    let t0 = Instant::now();
    let now_ms = || t0.elapsed().as_secs_f64() * 1000.0;

    let mut tier1_posted = false;
    let mut tier2_visual_posted = false;
    let mut tier2_chime_ok = false;
    let mut tier2_locked_silent_ok = false;
    let mut tier3_leaked_early = false;
    let mut tier3_summary_flushed = false;
    let mut active_window_marked = false;

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if tier1_posted && tier2_visual_posted && tier2_chime_ok && !active_window_marked {
            // Confirm no premature Tier 3 delivery before letting orchestrator release the lease.
            let active_path = work_dir.join("shelf.active_seen");
            if let Err(e) = fs::write(
                &active_path,
                format!("tier1={tier1_posted} tier2_vis={tier2_visual_posted} tier2_chime={tier2_chime_ok}\n"),
            ) {
                eprintln!("gm-shelf-probe: write {}: {e}", active_path.display());
                return ExitCode::from(1);
            }
            active_window_marked = true;
        }
        if active_window_marked && tier3_summary_flushed {
            break;
        }

        match conn.recv_message() {
            Ok(msg) => {
                if msg.op != op::EV {
                    continue;
                }
                let Ok(ev) = postcard::from_bytes::<Event>(&msg.payload) else {
                    continue;
                };
                match ev {
                    Event::Person { user } => {
                        shelf.user = user;
                        shelf.refresh_seat(&seat_path);
                    }
                    Event::Seat(st) => {
                        shelf.set_seat_state(st);
                        if seat_path.exists() {
                            shelf.refresh_seat(&seat_path);
                        }
                    }
                    Event::Posted(n) => {
                        let app = n.app.clone();
                        let title = n.title.clone();
                        let body = n.body.clone();
                        let now = now_ms();
                        let outcome = shelf.posted_checked(n, now);
                        let visible_apps: Vec<String> = shelf
                            .display_toasts()
                            .into_iter()
                            .map(|t| t.app)
                            .collect();

                        if !matches!(outcome, DeliveryOutcome::ShownUnlocked { .. }) {
                            eprintln!("gm-shelf-probe: unexpected Posted outcome {outcome:?} for {app}");
                            return ExitCode::from(1);
                        }
                        if app == "System" && title == "Thermal Critical" {
                            tier1_posted = visible_apps.iter().any(|a| a == "System");
                        } else if app == "org.atrium.calls" && title == "Incoming Call" {
                            tier2_visual_posted = visible_apps.iter().any(|a| a == "org.atrium.calls");
                        } else if app == "org.atrium.navigator" {
                            tier3_leaked_early = true;
                        } else if app == "org.atrium.praeco"
                            && (body.contains("Download Ready") || title.contains("Game Mode") || body.contains("Navigator"))
                        {
                            tier3_summary_flushed = visible_apps.iter().any(|a| a == "org.atrium.praeco");
                        }
                    }
                    Event::ChimeOnly(n) => {
                        // Negative security check: locked seat MUST NOT produce an audible chime or visual toast.
                        let mut locked = Shelf::new("alice");
                        locked.set_seat_state(SeatState::ActiveLocked);
                        let locked_out = locked.posted_chime_only(n.clone());
                        let locked_chimes = locked.take_chimes();
                        tier2_locked_silent_ok = locked_out == DeliveryOutcome::ChimeOnly { audible: false }
                            && locked_chimes.is_empty()
                            && locked.display_toasts().is_empty()
                            && locked.silent_review.len() == 1;

                        let out = shelf.posted_chime_only(n);
                        let chimes = shelf.take_chimes();
                        let no_visual_toast = !shelf
                            .display_toasts()
                            .iter()
                            .any(|t| t.app == "org.atrium.chat");
                        let recorded_silent = shelf
                            .silent_review
                            .iter()
                            .any(|r| r.app == "org.atrium.chat" && r.title == "Team Ping");
                        if out == (DeliveryOutcome::ChimeOnly { audible: true })
                            && chimes.len() == 1
                            && chimes[0].app == "org.atrium.chat"
                            && no_visual_toast
                            && recorded_silent
                        {
                            tier2_chime_ok = true;
                        } else {
                            eprintln!(
                                "gm-shelf-probe: chime_only invariant failed out={out:?} chimes={} no_visual={no_visual_toast} silent={recorded_silent}",
                                chimes.len()
                            );
                            return ExitCode::from(1);
                        }
                    }
                    Event::Withdrawn { id } => {
                        shelf.withdrawn(id, now_ms());
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => {
                eprintln!("gm-shelf-probe: praecod read error: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let all_ok = tier1_posted
        && tier2_visual_posted
        && tier2_chime_ok
        && tier2_locked_silent_ok
        && !tier3_leaked_early
        && tier3_summary_flushed;

    let summary = format!(
        "SHELF_OK tier1={tier1_posted} tier2_visual={tier2_visual_posted} tier2_chime={tier2_chime_ok} locked_silent={tier2_locked_silent_ok} tier3_deferred_no_leak={} tier3_summary_flushed={tier3_summary_flushed}\n",
        !tier3_leaked_early
    );
    let _ = fs::write(work_dir.join("shelf.passed"), &summary);
    if all_ok {
        print!("{summary}");
        ExitCode::SUCCESS
    } else {
        eprintln!("SHELF_FAIL {summary}");
        ExitCode::from(1)
    }
}
