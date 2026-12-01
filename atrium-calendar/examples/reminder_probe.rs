//! Synthetic installed-gate driver. The real Calendar window polls Fasti and
//! forwards the live handoff using its own signed app identity.
#[cfg(target_os = "freebsd")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use atrium_calendar::{
        wire::{call, exchange, page, EventChange, Request},
        EditScope, Entry, Kind, Span,
    };
    use chrono::{Days, NaiveDate};
    use std::io::Write;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};
    use uuid::Uuid;

    fn status_code(name: &str) -> Result<u8, Box<dyn std::error::Error>> {
        use praeco::proto::status;
        Ok(match name {
            "ok" => status::OK,
            "quiet" => status::QUIET,
            "not_allowed" => status::NOT_ALLOWED,
            "not_running" => status::NOT_RUNNING,
            "not_yours" => status::NOT_YOURS,
            "malformed" => status::MALFORMED,
            other => return Err(format!("unknown status {other}").into()),
        })
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let date: NaiveDate = "2031-10-14".parse()?;
    let cal = Path::new("/atrium/sockets/calendar/calendar.sock");
    let sock = praeco::client::socket();
    match args.first().map(String::as_str) {
        Some("seed") => {
            let mut rev = call(cal, &Request::Day { date })?.revision;
            for i in 0..21 {
                let (start, end) = match i {
                    18 => (546, 565),
                    19 => (545, 555),
                    20 => (548, 568),
                    _ => (540, 542),
                };
                let id = Uuid::new_v4();
                let entry = Entry {
                    id,
                    date,
                    title: format!("Synthetic reminder {i}"),
                    span: Span { start, end },
                    kind: Kind::Appointment,
                    excluded: vec![],
                    source: None,
                    zone: None,
                    invitation: None,
                    import_hash: None,
                };
                rev = page(
                    cal,
                    &Request::Add {
                        revision: rev,
                        entry,
                    },
                )?
                .revision;
                rev = page(
                    cal,
                    &Request::SetReminder {
                        revision: rev,
                        id,
                        shown: date,
                        enabled: true,
                    },
                )?
                .revision;
                if i == 19 {
                    rev = page(
                        cal,
                        &Request::Change {
                            revision: rev,
                            id,
                            shown: date,
                            scope: EditScope::ThisEvent,
                            operation: EventChange::Delete,
                        },
                    )?
                    .revision;
                }
            }
            let saved = page(cal, &Request::Day { date })?;
            assert_eq!(saved.reminders.len(), 20);
            assert_eq!(saved.entries.len(), 20);
            println!(
                "Seeded 21 opted-in appointments through Calendar IPC; one cancelled before due."
            );
        }
        Some("pin") => {
            let current = page(cal, &Request::Day { date })?;
            let pinned = Some(chrono_tz::UTC);
            assert_eq!(
                page(
                    cal,
                    &Request::SetViewingZone {
                        revision: current.revision,
                        date,
                        view: current.view,
                        pinned
                    }
                )?
                .pinned_zone,
                pinned
            );
        }
        Some("zone") => {
            let result = page(cal, &Request::Day { date });
            if args[1] == "unavailable" {
                if result.err().as_deref() != Some("Device time zone unavailable") {
                    return Err("expected unavailable clock".into());
                }
            } else if result?.viewing_zone.name() != args[1] {
                return Err("unexpected viewing zone".into());
            }
            println!("Calendar zone {}", args[1]);
        }
        Some("review") => {
            // Reading a review never takes a live offer away from Calendar.
            let r: atrium_calendar::store::reminders::Review =
                exchange(cal, &Request::ReminderReview)?;
            let current: usize = args[1].parse()?;
            let history: usize = args[2].parse()?;
            assert_eq!((r.upcoming, r.history), (current, history));
            assert_eq!(r.items.len(), current + history);
            assert!(r.items.iter().all(|r| r.title != "Synthetic reminder 19"));
            if current > 0 {
                assert_eq!(r.items[0].title, "Synthetic reminder 18");
            }
            println!(
                "Private review: {current} current, {history} history, cancelled item absent."
            );
        }
        Some("add-live") => {
            let day: NaiveDate = args[1].parse()?;
            let start: u16 = args[2].parse()?;
            let end: u16 = args[3].parse()?;
            let title = args[4].clone();
            let opt_in = args.get(5).map(String::as_str) != Some("0");
            let mut rev = call(cal, &Request::Day { date: day })?.revision;
            let id = Uuid::new_v4();
            let entry = Entry {
                id,
                date: day,
                title,
                span: Span { start, end },
                kind: Kind::Appointment,
                excluded: vec![],
                source: None,
                zone: None,
                invitation: None,
                import_hash: None,
            };
            rev = page(cal, &Request::Add { revision: rev, entry })?.revision;
            if opt_in {
                let saved = page(
                    cal,
                    &Request::SetReminder {
                        revision: rev,
                        id,
                        shown: day,
                        enabled: true,
                    },
                )?;
                assert!(saved.reminders.iter().any(|s| s.event_id() == id));
            }
            println!("ADDED {id}");
        }
        Some("seed-series") => {
            let day: NaiveDate = args[1].parse()?;
            let start: u16 = args[2].parse()?;
            let end: u16 = args[3].parse()?;
            let title = args[4].clone();
            let move_w2 = args.get(5).map(String::as_str) == Some("1");
            let cancel_w3 = args.get(6).map(String::as_str) == Some("1");
            let mute_w4 = args.get(7).map(String::as_str) == Some("1");

            let mut rev = call(cal, &Request::Day { date: day })?.revision;
            let id = Uuid::new_v4();
            let entry = Entry {
                id,
                date: day,
                title: title.clone(),
                span: Span { start, end },
                kind: Kind::Weekly,
                excluded: vec![],
                source: None,
                zone: None,
                invitation: None,
                import_hash: None,
            };
            rev = page(
                cal,
                &Request::Add {
                    revision: rev,
                    entry: entry.clone(),
                },
            )?
            .revision;
            let saved = page(
                cal,
                &Request::SetSeriesReminder {
                    revision: rev,
                    id,
                    from_date: day,
                    enabled: true,
                },
            )?;
            assert!(saved.series_reminder_enabled(id));
            rev = saved.revision;

            if move_w2 {
                let w2 = day + Days::new(7);
                let w2_moved = w2 + Days::new(1);
                let mut fields = entry.fields_on(w2_moved);
                fields.date = w2_moved;
                fields.span = Span {
                    start: start + 30,
                    end: end + 30,
                };
                rev = page(
                    cal,
                    &Request::Change {
                        revision: rev,
                        id,
                        shown: w2,
                        scope: EditScope::ThisEvent,
                        operation: EventChange::Update(fields),
                    },
                )?
                .revision;
            }
            if cancel_w3 {
                let w3 = day + Days::new(14);
                rev = page(
                    cal,
                    &Request::Change {
                        revision: rev,
                        id,
                        shown: w3,
                        scope: EditScope::ThisEvent,
                        operation: EventChange::Delete,
                    },
                )?
                .revision;
            }
            if mute_w4 {
                let w4 = day + Days::new(21);
                let muted = page(
                    cal,
                    &Request::SetReminder {
                        revision: rev,
                        id,
                        shown: w4,
                        enabled: false,
                    },
                )?;
                let slot_w4 = muted
                    .on(w4)
                    .find(|e| e.id == id)
                    .map(|e| atrium_calendar::store::reminders::Slot::for_row(&e, w4))
                    .ok_or("missing w4 occurrence")?;
                assert!(!muted.reminder_enabled_for(slot_w4));
            }
            println!("SERIES {id}");
        }
        Some("series-reminder") => {
            let day: NaiveDate = args[1].parse()?;
            let title = args[2].as_str();
            let enabled = match args[3].as_str() {
                "on" => true,
                "off" => false,
                other => return Err(format!("expected on|off, got {other}").into()),
            };
            let current = page(cal, &Request::Day { date: day })?;
            let row = current
                .on(day)
                .find(|e| e.title == title)
                .ok_or("series row not found")?;
            let id = row.series_id().unwrap_or(row.id);
            let updated = page(
                cal,
                &Request::SetSeriesReminder {
                    revision: current.revision,
                    id,
                    from_date: day,
                    enabled,
                },
            )?;
            assert_eq!(updated.series_reminder_enabled(id), enabled);
            println!("SERIES_REMINDER {id} enabled={enabled}");
        }
        Some("seed-staggered") => {
            let first: NaiveDate = args[1].parse()?;
            let mut series_ids = Vec::new();
            let mut first_entry: Option<(Entry, NaiveDate, u16)> = None;
            for i in 0..8u16 {
                let id = Uuid::new_v4();
                let day = first + Days::new(u64::from(i % 4));
                let start = 540 + i * 30;
                let entry = Entry {
                    id,
                    date: day,
                    title: format!("Staggered {i}"),
                    kind: Kind::Weekly,
                    span: Span {
                        start,
                        end: start + 25,
                    },
                    excluded: vec![],
                    zone: None,
                    source: None,
                    import_hash: None,
                    invitation: None,
                };
                let rev = call(cal, &Request::Day { date: day })?.revision;
                let rev = page(
                    cal,
                    &Request::Add {
                        revision: rev,
                        entry: entry.clone(),
                    },
                )?
                .revision;
                let saved = page(
                    cal,
                    &Request::SetSeriesReminder {
                        revision: rev,
                        id,
                        from_date: day,
                        enabled: true,
                    },
                )?;
                assert!(saved.series_reminder_enabled(id));
                if i == 0 {
                    first_entry = Some((entry, day, start));
                }
                series_ids.push(id);
            }
            if let Some((entry, s0_day, s0_start)) = first_entry {
                let w2_orig = s0_day + Days::new(7);
                let w2_moved = w2_orig + Days::new(2);
                let mut fields = entry.fields_on(w2_moved);
                fields.date = w2_moved;
                fields.span = Span {
                    start: s0_start + 120,
                    end: s0_start + 145,
                };
                let rev = call(cal, &Request::Day { date: w2_orig })?.revision;
                page(
                    cal,
                    &Request::Change {
                        revision: rev,
                        id: entry.id,
                        shown: w2_orig,
                        scope: EditScope::ThisEvent,
                        operation: EventChange::Update(fields),
                    },
                )?;
            }
            println!("STAGGERED {}", series_ids.len());
        }
        Some("snooze") => {
            let title = args[1].as_str();
            let duration_secs: i64 = args[2].parse()?;
            let expect_err = args.get(3).map(String::as_str) == Some("expect-err");
            let r: atrium_calendar::store::reminders::Review =
                exchange(cal, &Request::ReminderReview)?;
            let slot = r
                .items
                .iter()
                .find(|item| item.title == title)
                .and_then(|item| item.slot)
                .ok_or("matching review item not found")?;
            let res: Result<atrium_calendar::store::reminders::Review, String> = exchange(
                cal,
                &Request::SnoozeReminder {
                    slot,
                    duration_secs,
                },
            );
            if expect_err {
                let err = res.expect_err("expected snooze refusal");
                println!("SNOOZE_REFUSED {err}");
            } else {
                let rev = res?;
                assert!(rev
                    .items
                    .iter()
                    .any(|item| item.title == title && item.snoozed_until.is_some()));
                println!("SNOOZED {title}");
            }
        }
        Some("check-review") => {
            let title = args[1].as_str();
            let mode = args[2].as_str();
            let r: atrium_calendar::store::reminders::Review =
                exchange(cal, &Request::ReminderReview)?;
            let found = r.items.iter().find(|item| item.title == title);
            match mode {
                "absent" => assert!(found.is_none(), "expected {title} absent, got {found:?}"),
                "present" => assert!(found.is_some(), "expected {title} present"),
                "snoozed" => {
                    let item = found.expect("item present");
                    assert!(item.snoozed_until.is_some(), "expected snoozed_until");
                }
                "unsnoozed" => {
                    let item = found.expect("item present");
                    assert!(item.snoozed_until.is_none(), "expected snoozed_until None");
                }
                other => return Err(format!("unknown check-review mode {other}").into()),
            }
            println!(
                "REVIEW_CHECK title={title} mode={mode} total={}",
                r.items.len()
            );
        }
        Some("post-detail") => {
            let title = args[1].clone();
            let location = args[2].clone();
            let expected = status_code(&args[3])?;
            let due_ms = u64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)?
                    .as_millis(),
            )?;
            let post = praeco::proto::ReminderPost {
                due_ms,
                title,
                location,
                body: String::new(),
            };
            let (st, id) = praeco::reminders::post_detail_with_id(&sock, &post)?;
            assert_eq!(st, expected, "unexpected post_detail status {st}");
            println!("DELIVERED id={id} status={st}");
        }
        Some("snooze-rpc") => {
            let id: u64 = args[1].parse()?;
            let duration_secs: u32 = args[2].parse()?;
            let expected = args[3].as_str();
            if expected == "err" {
                assert!(praeco::reminders::snooze(&sock, id, duration_secs).is_err());
                println!("SNOOZE_RPC_ERR id={id}");
            } else {
                let want = status_code(expected)?;
                let st = praeco::reminders::snooze(&sock, id, duration_secs)?;
                assert_eq!(st, want, "unexpected snooze status {st}");
                println!("SNOOZE_RPC id={id} status={st}");
            }
        }
        Some("watch") => {
            let wanted = args.get(1).ok_or("missing expected result")?;
            let mut received = 0;
            let waits = args
                .get(2)
                .map(|n| n.parse::<usize>())
                .transpose()?
                .unwrap_or(5);
            assert!((1..=10).contains(&waits));
            let mode = args.get(3).map(String::as_str);
            for _ in 0..waits {
                match praeco::reminders::watch(&sock, || {
                    println!("READY");
                    std::io::stdout().flush().unwrap();
                }) {
                    Ok(Some(n)) => {
                        assert_eq!(n.app, "org.atrium.calendar");
                        assert_eq!(n.user, "calfixture");
                        if let Some(m) = mode {
                            if m == "locked" {
                                assert_eq!(n.title, praeco::reminders::REDACTED_REMINDER_TITLE);
                                assert!(n.body.is_empty());
                                assert_eq!(n.urgency, praeco::proto::urgency::LOW);
                            } else if let Some(expected_title) = m.strip_prefix("title=") {
                                assert_eq!(n.title, expected_title);
                            } else if m == "personal" {
                                assert_eq!(n.persona, None);
                            }
                        } else {
                            assert_eq!(n.persona.as_deref(), Some("work"));
                            assert!(
                                n.title == praeco::reminders::REDACTED_REMINDER_TITLE
                                    || n.title.starts_with("Synthetic reminder ")
                            );
                        }
                        assert!(n.actions.is_empty());
                        println!(
                            "LIVE id={} due_ms={} owner={} persona={:?} title={}",
                            n.id, n.at_ms, n.user, n.persona, n.title
                        );
                        received += 1;
                    }
                    Ok(None) => (),
                    Err(e) if wanted == "denied" => {
                        assert_eq!(e.to_string(), "Live reminder unavailable");
                        println!("DENIED unresolved subscriber");
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            assert_ne!(wanted, "denied");
            assert_eq!(received, wanted.parse::<usize>()?);
            println!("PASS received {received} live reminders");
        }
        Some("verify-v16") => {
            let path = Path::new(&args[1]);
            let raw = std::fs::read_to_string(path)?;
            let doc: serde_json::Value = serde_json::from_str(&raw)?;
            let version = doc["version"].as_u64().ok_or("missing version")?;
            assert_eq!(version, 16, "expected snapshot version 16, got {version}");
            let receipts = doc["receipts"]
                .as_array()
                .ok_or("missing receipts array")?;
            assert!(
                !receipts.is_empty() && receipts.len() <= 256,
                "expected 1..=256 receipts, got {}",
                receipts.len()
            );
            let series = doc["series_reminders"]
                .as_array()
                .ok_or("missing series_reminders")?;
            assert!(
                series.iter().any(|s| s.get("fired_through_due").and_then(|v| v.as_i64()).is_some()),
                "expected fired_through_due watermark on series_reminders"
            );
            let active = doc["reminders"].as_array().map_or(0, Vec::len);
            println!(
                "VERIFY_V16 version={version} receipts={} active_reminders={active} series={}",
                receipts.len(),
                series.len()
            );
        }
        Some("history") => {
            use aqueduct::{flag, Connection};
            use praeco::proto::{self, op, status};
            let mut c = Connection::connect(&sock)?;
            c.send_message(proto::CLASS, op::SUBSCRIBE, flag::RESPONSE_EXPECTED, &[])?;
            let reply = c
                .recv_message_or_timeout(std::time::Duration::from_secs(2))?
                .ok_or("missing acknowledgement")?;
            assert_eq!(
                (reply.op, reply.payload.first()),
                (op::SUBSCRIBE, Some(&status::OK))
            );
            let mut frames = 0;
            while let Some(m) = c.recv_message_or_timeout(std::time::Duration::from_millis(500))? {
                frames += 1;
                assert!(frames <= 1, "unexpected ordinary history");
                assert_eq!(m.op, op::EV);
                // Ordinary history would carry the post's app ID and title.
                assert!(!m
                    .payload
                    .windows(b"org.atrium.calendar".len())
                    .any(|w| w == b"org.atrium.calendar"));
                assert!(m.payload.len() < 128);
            }
            println!("Ordinary subscription received zero Calendar history entries");
        }
        _ => return Err("unknown reminder_probe command".into()),
    }
    Ok(())
}
#[cfg(not(target_os = "freebsd"))]
fn main() {}
