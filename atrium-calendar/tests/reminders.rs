use atrium_calendar::{store::Store, EditScope, Entry, Kind, Span};
use chrono::{DateTime, Days, NaiveDate, TimeZone, Utc};
use uuid::Uuid;

#[test]
fn wake_groups_receipts_and_only_a_continuous_fresh_trigger_can_leave_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path()).unwrap();
    s.sync_device(chrono_tz::UTC).unwrap();
    let day = Utc::now().date_naive() + Days::new(2);
    let time = |hh, mm, ss| Utc.from_utc_datetime(&day.and_hms_opt(hh, mm, ss).unwrap());
    let mut ids = Vec::new();
    for i in 0..21 {
        let (start, end) = match i {
            18 => (546, 565),
            19 => (545, 555),
            20 => (547, 568),
            _ => (540, 542),
        };
        let id = Uuid::new_v4();
        let row = Entry {
            id,
            date: day,
            title: format!("Meeting {i}"),
            kind: Kind::Appointment,
            span: Span { start, end },
            excluded: vec![],
            zone: None,
            source: None,
            import_hash: None,
            invitation: None,
        };
        s.add(s.day(day).revision, row).unwrap();
        s.set_reminder(s.day(day).revision, id, day, true).unwrap();
        ids.push(id);
    }
    s.change(
        s.day(day).revision,
        ids[19],
        day,
        EditScope::ThisEvent,
        None,
    )
    .unwrap();
    s.tick_reminders(time(8, 0, 0)).unwrap();
    let before = s.poll_reminders(None, time(8, 0, 0).timestamp());
    let wake = time(9, 6, 2);
    s.tick_reminders(wake).unwrap();
    let missed = s.poll_reminders(Some(before.token), wake.timestamp());
    assert_eq!(
        (
            missed.review.upcoming,
            missed.review.history,
            missed.fresh_due
        ),
        (1, 18, None)
    );
    assert_eq!(missed.review.items[0].title, "Meeting 18");
    for _ in 0..2 {
        s.tick_reminders(wake).unwrap();
        assert_eq!(
            s.poll_reminders(None, wake.timestamp()).review,
            missed.review
        );
    }
    drop(s);
    let mut s = Store::open(dir.path()).unwrap();
    s.tick_reminders(time(9, 6, 58)).unwrap();
    assert_eq!(s.reminder_review(time(9, 6, 58).timestamp()), missed.review);
    let lease = s.poll_reminders(None, time(9, 6, 58).timestamp()).token;
    s.tick_reminders(time(9, 7, 0)).unwrap();
    let f = s.poll_reminders(Some(lease), time(9, 7, 0).timestamp());
    assert_eq!(f.fresh_due, Some(time(9, 7, 0).timestamp()));
    assert_eq!(f.review.items.len(), 20);
    assert_eq!(
        s.poll_reminders(Some(f.token), time(9, 7, 0).timestamp())
            .fresh_due,
        None
    );
    drop(s);
    let mut s = Store::open(dir.path()).unwrap();
    s.tick_reminders(time(9, 7, 1)).unwrap();
    assert_eq!(
        s.poll_reminders(Some(f.token), time(9, 7, 1).timestamp())
            .fresh_due,
        None
    );
}

#[test]
fn a_reminder_tracks_its_original_weekly_slot_through_a_local_move() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path()).unwrap();
    s.sync_device(chrono_tz::UTC).unwrap();
    let first = Utc::now().date_naive() + Days::new(1);
    let slot = first + Days::new(7);
    let moved = slot + Days::new(2);
    let id = Uuid::new_v4();
    let row = Entry {
        id,
        date: first,
        span: Span {
            start: 600,
            end: 630,
        },
        title: "Weekly".into(),
        kind: Kind::Weekly,
        excluded: vec![],
        zone: None,
        source: None,
        import_hash: None,
        invitation: None,
    };
    s.add(0, row.clone()).unwrap();
    s.set_reminder(1, id, slot, true).unwrap();
    let mut change = row.fields_on(moved);
    change.date = moved;
    s.change(2, id, slot, EditScope::ThisEvent, Some(change))
        .unwrap();
    let old = slot.and_hms_opt(10, 0, 0).unwrap().and_utc();
    s.tick_reminders(old).unwrap();
    assert!(s.reminder_review(old.timestamp()).items.is_empty());
    let new = moved.and_hms_opt(10, 0, 0).unwrap().and_utc();
    s.tick_reminders(new).unwrap();
    assert_eq!(s.reminder_review(new.timestamp()).items.len(), 1);
    let occurrence = s.day(moved).entries[0].id;
    s.set_reminder(s.day(moved).revision, occurrence, moved, false)
        .unwrap();
    assert!(s.reminder_review(new.timestamp()).items.is_empty());
}

#[test]
fn a_failed_device_zone_write_suspends_unpinned_triggers_until_the_clock_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path()).unwrap();
    s.observe_device(Some(chrono_tz::UTC)).unwrap();
    let snapshot = dir.path().join("calendar.json");
    std::fs::create_dir(&snapshot).unwrap();
    assert!(s.observe_device(Some(chrono_tz::Europe::Paris)).is_err());
    assert!(!s.clock_available());
    std::fs::remove_dir(&snapshot).unwrap();
    s.observe_device(Some(chrono_tz::Europe::Paris)).unwrap();
    assert!(s.clock_available());
    assert_eq!(s.viewing_zone(), chrono_tz::Europe::Paris);
    let rev = s.day(Utc::now().date_naive()).revision;
    s.set_viewing_zone(rev, Some(chrono_tz::UTC)).unwrap();
    assert!(s.observe_device(None).is_err());
    assert!(s.clock_available());
    assert_eq!(s.viewing_zone(), chrono_tz::UTC);
}

#[test]
fn a_failed_receipt_write_leaves_no_live_offer_and_recovers_silently() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let day = Utc::now().date_naive() + Days::new(1);
    let due = day.and_hms_opt(12, 0, 0).unwrap().and_utc();
    let id = Uuid::new_v4();
    store
        .add(
            0,
            Entry {
                id,
                date: day,
                title: "Receipt retry".into(),
                kind: Kind::Appointment,
                span: Span {
                    start: 720,
                    end: 730,
                },
                excluded: vec![],
                source: None,
                zone: None,
                invitation: None,
                import_hash: None,
            },
        )
        .unwrap();
    store.set_reminder(1, id, day, true).unwrap();
    let prior = due - chrono::Duration::seconds(1);
    store.tick_reminders(prior).unwrap();
    let lease = store.poll_reminders(None, prior.timestamp()).token;

    let path = dir.path().join("calendar.json");
    let saved = dir.path().join("previous");
    std::fs::rename(&path, &saved).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(store.tick_reminders(due).is_err());
    let poll = store.poll_reminders(Some(lease), due.timestamp());
    assert!(poll.fresh_due.is_none() && poll.review.items.is_empty());

    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(saved, &path).unwrap();
    let retry = due + chrono::Duration::seconds(1);
    store.tick_reminders(retry).unwrap();
    let poll = store.poll_reminders(Some(poll.token), retry.timestamp());
    assert!(poll.fresh_due.is_none());
    assert_eq!(poll.review.upcoming, 1);
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.reminder_review(retry.timestamp()), poll.review);
}

#[test]
fn fasti_live_reminder_enforces_seat_quiet_hours_lock_redaction_and_persona_isolation() {
    use atrium_calendar::invitation::Proposal;
    use portcullis_ipc::calendar::Source;
    use praeco::proto::{op, status, ReminderPost};
    use praeco::quiet::{LocalClock, QuietPolicy, QuietWindow};
    use praeco::reminders::{Mailbox, REDACTED_REMINDER_TITLE};
    use praeco::server::{serve_with_reminders, Shared};
    use std::os::unix::net::UnixListener;
    use std::sync::{mpsc, Arc};

    const WORK_CAL_1: u32 = 5101;
    const WORK_CAL_2: u32 = 5105;
    const WORK_SHELF: u32 = 5102;
    const PERS_CAL: u32 = 5103;
    const PERS_SHELF: u32 = 5104;

    let env_dir = tempfile::tempdir().unwrap();
    let reg_path = env_dir.path().join("registry");
    let seat_path = env_dir.path().join("active-session");
    let lock_path = praeco::seat::locked_path(&seat_path);
    std::fs::write(
        &reg_path,
        format!(
            "{WORK_CAL_1} alice org.atrium.calendar persona=work\n\
             {WORK_CAL_2} alice org.atrium.calendar persona=work\n\
             {WORK_SHELF} alice org.atrium.forum-shelf persona=work\n\
             {PERS_CAL} alice org.atrium.calendar\n\
             {PERS_SHELF} alice org.atrium.forum-shelf\n"
        ),
    )
    .unwrap();
    std::fs::write(&seat_path, "alice\n").unwrap();

    let shared = Shared::new(Box::new(|_| None), vec![WORK_SHELF, PERS_SHELF]);
    let mailbox = Arc::new(Mailbox::with_policy(
        reg_path.to_str().unwrap().to_owned(),
        seat_path.clone(),
        None,
    ));

    let spawn_endpoint = |name: &str, uid: u32| -> std::path::PathBuf {
        let sock = env_dir.path().join(name);
        let listener = UnixListener::bind(&sock).unwrap();
        let s = shared.clone();
        let m = mailbox.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let s = s.clone();
                let m = m.clone();
                std::thread::spawn(move || {
                    if let Ok(conn) = aqueduct::Connection::wrap(stream) {
                        let _ = serve_with_reminders(conn, uid, s, Some(&m));
                    }
                });
            }
        });
        sock
    };

    let work_cal_sock = spawn_endpoint("wc1.sock", WORK_CAL_1);
    let work_cal_sock2 = spawn_endpoint("wc2.sock", WORK_CAL_2);
    let work_shelf_sock = spawn_endpoint("ws.sock", WORK_SHELF);
    let pers_cal_sock = spawn_endpoint("pc.sock", PERS_CAL);
    let pers_shelf_sock = spawn_endpoint("ps.sock", PERS_SHELF);

    let work_dir = tempfile::tempdir().unwrap();
    let pers_dir = tempfile::tempdir().unwrap();
    let mut work_store = Store::open(work_dir.path()).unwrap();
    let mut pers_store = Store::open(pers_dir.path()).unwrap();
    work_store.sync_device(chrono_tz::UTC).unwrap();
    pers_store.sync_device(chrono_tz::UTC).unwrap();

    let schedule_and_fire = |store: &mut Store, title: &str, location: &str, minute: u16| {
        let day = Utc::now().date_naive() + Days::new(3);
        let id = Uuid::new_v4();
        let span = Span {
            start: minute,
            end: minute + 30,
        };
        let entry = Entry {
            id,
            date: day,
            title: title.into(),
            kind: Kind::Appointment,
            span,
            excluded: vec![],
            zone: None,
            source: None,
            import_hash: None,
            invitation: None,
        };
        let rev = store.day(day).revision;
        let saved_id = if location.is_empty() {
            store.add(rev, entry).unwrap();
            id
        } else {
            let src = Source {
                delivery: None,
                account: 1,
                from: "lead@work.example".into(),
                identities: vec!["alice@work.example".into()],
                verified: true,
                reply_destination_matches: true,
            };
            let proposal = Proposal {
                this_and_future: false,
                skips: vec![],
                limit: None,
                exceptions: vec![],
                cancelled_dates: vec![],
                uid: format!("uid-{id}"),
                sequence: 0,
                organizer: "lead@work.example".into(),
                attendees: vec!["alice@work.example".into()],
                location: location.into(),
                original: None,
                weekly_cancellation: false,
                row: Some(entry),
            };
            let review = store.review_invitation(rev, &src, proposal).unwrap();
            let token = review.token.expect("actionable invitation token");
            store.apply_invitation(rev, token).unwrap();
            store
                .day(day)
                .entries
                .iter()
                .find(|e| e.title == title && e.span == span)
                .expect("saved invitation")
                .id
        };
        let rev = store.day(day).revision;
        store.set_reminder(rev, saved_id, day, true).unwrap();

        let due = day
            .and_hms_opt(u32::from(minute / 60), u32::from(minute % 60), 0)
            .unwrap()
            .and_utc();
        let prior = due - chrono::Duration::seconds(1);
        store.tick_reminders(prior).unwrap();
        let lease = store.poll_reminders(None, prior.timestamp()).token;
        store.tick_reminders(due).unwrap();
        let poll = store.poll_reminders(Some(lease), due.timestamp());
        let fresh = poll.fresh.expect("fresh reminder details");
        assert_eq!(fresh.title, title);
        assert_eq!(fresh.location, location);
        let now_ms = u64::try_from(Utc::now().timestamp_millis()).unwrap();
        let post = ReminderPost {
            due_ms: now_ms,
            title: fresh.title,
            location: fresh.location,
            body: String::new(),
        };
        (poll.review, post)
    };

    // 1. Active unlocked seat, quiet hours inactive: Work reminder reaches Work shelf only.
    let (ready_tx, ready_rx) = mpsc::channel();
    let ws = work_shelf_sock.clone();
    let work_watch = std::thread::spawn(move || {
        praeco::reminders::watch(&ws, || {
            let _ = ready_tx.send(());
        })
    });
    ready_rx.recv().unwrap();

    let (work_review, post1) = schedule_and_fire(
        &mut work_store,
        "Confidential Board Review",
        "Executive Room 404",
        600,
    );
    assert_eq!(work_review.upcoming, 1);
    assert_eq!(
        praeco::reminders::post_detail(&work_cal_sock, &post1).unwrap(),
        status::OK
    );
    let delivered = work_watch.join().unwrap().unwrap().expect("unlocked reminder");
    assert_eq!(delivered.title, "Confidential Board Review");
    assert_eq!(delivered.body, "Executive Room 404");
    assert_eq!(delivered.persona.as_deref(), Some("work"));

    // 2. Locked seat: private title and location are redacted before reaching the shelf,
    //    while Fasti's private review still holds the full title.
    std::fs::write(&lock_path, "alice\n").unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let ws = work_shelf_sock.clone();
    let locked_watch = std::thread::spawn(move || {
        praeco::reminders::watch(&ws, || {
            let _ = ready_tx.send(());
        })
    });
    ready_rx.recv().unwrap();

    let (work_review2, post2) =
        schedule_and_fire(&mut work_store, "Salary Review", "HR Vault", 660);
    assert!(work_review2.items.iter().any(|i| i.title == "Salary Review"));
    assert_eq!(
        praeco::reminders::post_detail(&work_cal_sock, &post2).unwrap(),
        status::OK
    );
    let redacted = locked_watch
        .join()
        .unwrap()
        .unwrap()
        .expect("redacted reminder");
    assert_eq!(redacted.title, REDACTED_REMINDER_TITLE);
    assert!(redacted.body.is_empty());
    assert!(redacted.actions.is_empty());
    assert!(!redacted.title.contains("Salary") && !redacted.body.contains("HR"));

    // 3. Quiet hours active in Work only: Work reminder suppressed (`QUIET`),
    //    private review preserved, while Personal delivers normally.
    std::fs::remove_file(&lock_path).unwrap();
    let mut policy = QuietPolicy::default();
    policy.set_persona(
        Some("work".into()),
        QuietWindow {
            dnd: false,
            window: Some((19 * 60, 7 * 60)),
            weekends: false,
        },
    );
    mailbox.set_quiet_policy(Some(policy));
    mailbox.set_clock(LocalClock::new(0, 21, 30));

    let (work_review3, post3) =
        schedule_and_fire(&mut work_store, "Late Evening Call", "Bridge 9", 720);
    assert!(work_review3
        .items
        .iter()
        .any(|i| i.title == "Late Evening Call"));
    assert_eq!(
        praeco::reminders::post_detail(&work_cal_sock, &post3).unwrap(),
        status::QUIET
    );

    let (ready_tx, ready_rx) = mpsc::channel();
    let ps = pers_shelf_sock.clone();
    let pers_watch = std::thread::spawn(move || {
        praeco::reminders::watch(&ps, || {
            let _ = ready_tx.send(());
        })
    });
    ready_rx.recv().unwrap();
    let (pers_review, pers_post) =
        schedule_and_fire(&mut pers_store, "Family Dinner", "Bistro", 720);
    assert_eq!(pers_review.upcoming, 1);
    assert_eq!(
        praeco::reminders::post_detail(&pers_cal_sock, &pers_post).unwrap(),
        status::OK
    );
    let pers_n = pers_watch
        .join()
        .unwrap()
        .unwrap()
        .expect("personal reminder");
    assert_eq!(pers_n.title, "Family Dinner");
    assert_eq!(pers_n.body, "Bistro");
    assert_eq!(pers_n.persona, None);

    // 4. Missing / inactive seat fails closed while preserving Fasti's private review.
    mailbox.set_quiet_policy(None);
    std::fs::remove_file(&seat_path).unwrap();
    let (work_review4, post4) =
        schedule_and_fire(&mut work_store, "Off-Seat Meeting", "Room Z", 780);
    assert!(work_review4
        .items
        .iter()
        .any(|i| i.title == "Off-Seat Meeting"));
    assert_eq!(
        praeco::reminders::post_detail(&work_cal_sock2, &post4).unwrap(),
        status::NOT_ALLOWED
    );
    assert!(praeco::reminders::watch(&work_shelf_sock, || {}).is_err());

    assert_eq!(op::POST_REMINDER_DETAIL, 0x05);
}

#[test]
fn whole_series_reminder_respects_moves_cancellations_mutes_and_persists_across_reload() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path()).unwrap();
    s.sync_device(chrono_tz::UTC).unwrap();

    let w1 = Utc::now().date_naive() + Days::new(2);
    let w2 = w1 + Days::new(7);
    let w2_moved = w2 + Days::new(1);
    let w3 = w1 + Days::new(14);
    let w4 = w1 + Days::new(21);
    let w5 = w1 + Days::new(28);

    let id = Uuid::new_v4();
    let weekly = Entry {
        id,
        date: w1,
        span: Span {
            start: 600,
            end: 630,
        },
        title: "Team Standup".into(),
        kind: Kind::Weekly,
        excluded: vec![],
        zone: None,
        source: None,
        import_hash: None,
        invitation: None,
    };
    s.add(0, weekly.clone()).unwrap();
    // Enable whole-series reminder starting at Week 1.
    s.set_series_reminder(1, id, w1, true).unwrap();
    assert!(s.has_series_reminder(id));

    // Move Week 2 to the following day at 14:00–14:30.
    let mut moved_fields = weekly.fields_on(w2_moved);
    moved_fields.date = w2_moved;
    moved_fields.span = Span {
        start: 840,
        end: 870,
    };
    let rev = s.day(w2).revision;
    s.change(rev, id, w2, EditScope::ThisEvent, Some(moved_fields))
        .unwrap();

    // Cancel/delete Week 3 occurrence.
    let rev = s.day(w3).revision;
    s.change(rev, id, w3, EditScope::ThisEvent, None).unwrap();

    // Mute Week 4 occurrence individually without disabling the whole series.
    let rev = s.day(w4).revision;
    s.set_reminder(rev, id, w4, false).unwrap();
    assert!(s.has_series_reminder(id));

    // Reload from disk to verify snapshot version 15 persistence.
    drop(s);
    let mut s = Store::open(dir.path()).unwrap();
    s.sync_device(chrono_tz::UTC).unwrap();
    assert!(s.has_series_reminder(id));

    let page_w4 = s.page(w4, None);
    let row_w4 = page_w4.on(w4).find(|e| e.id == id).unwrap();
    let slot_w4 = atrium_calendar::store::reminders::Slot::for_row(&row_w4, w4);
    assert!(!page_w4.reminder_enabled_for(slot_w4));
    let page_w5 = s.page(w5, None);
    let row_w5 = page_w5.on(w5).find(|e| e.id == id).unwrap();
    let slot_w5 = atrium_calendar::store::reminders::Slot::for_row(&row_w5, w5);
    assert!(page_w5.reminder_enabled_for(slot_w5));

    // Week 1 fires fresh at 10:00.
    let w1_due = w1.and_hms_opt(10, 0, 0).unwrap().and_utc();
    let w1_prior = w1_due - chrono::Duration::seconds(1);
    s.tick_reminders(w1_prior).unwrap();
    let lease = s.poll_reminders(None, w1_prior.timestamp()).token;
    s.tick_reminders(w1_due).unwrap();
    let poll1 = s.poll_reminders(Some(lease), w1_due.timestamp());
    assert_eq!(poll1.fresh_due, Some(w1_due.timestamp()));
    assert_eq!(poll1.review.items.len(), 1);

    // Week 2 does NOT fire at its old 10:00 slot.
    let w2_old = w2.and_hms_opt(10, 0, 0).unwrap().and_utc();
    s.tick_reminders(w2_old).unwrap();
    assert_eq!(s.reminder_review(w2_old.timestamp()).items.len(), 1);

    // Week 2 DOES fire fresh at its moved Wednesday 14:00 slot.
    let w2_new = w2_moved.and_hms_opt(14, 0, 0).unwrap().and_utc();
    let w2_prior = w2_new - chrono::Duration::seconds(1);
    s.tick_reminders(w2_prior).unwrap();
    let lease = s.poll_reminders(None, w2_prior.timestamp()).token;
    s.tick_reminders(w2_new).unwrap();
    let poll2 = s.poll_reminders(Some(lease), w2_new.timestamp());
    assert_eq!(poll2.fresh_due, Some(w2_new.timestamp()));
    assert_eq!(poll2.review.items.len(), 2);

    // Week 3 (cancelled) fires nothing.
    let w3_due = w3.and_hms_opt(10, 0, 0).unwrap().and_utc();
    s.tick_reminders(w3_due).unwrap();
    assert_eq!(s.reminder_review(w3_due.timestamp()).items.len(), 2);

    // Week 4 (individually muted) fires nothing.
    let w4_due = w4.and_hms_opt(10, 0, 0).unwrap().and_utc();
    s.tick_reminders(w4_due).unwrap();
    assert_eq!(s.reminder_review(w4_due.timestamp()).items.len(), 2);

    // Week 5 fires fresh at 10:00.
    let w5_due = w5.and_hms_opt(10, 0, 0).unwrap().and_utc();
    let w5_prior = w5_due - chrono::Duration::seconds(1);
    s.tick_reminders(w5_prior).unwrap();
    let lease = s.poll_reminders(None, w5_prior.timestamp()).token;
    s.tick_reminders(w5_due).unwrap();
    let poll5 = s.poll_reminders(Some(lease), w5_due.timestamp());
    assert_eq!(poll5.fresh_due, Some(w5_due.timestamp()));
    assert_eq!(poll5.review.items.len(), 3);

    // Deleting the whole series drops the series rule; Undo restores it.
    let rev = s.day(w5).revision;
    let receipt = s
        .change(rev, id, w5, EditScope::WholeSeries, None)
        .unwrap()
        .expect("undo receipt");
    assert!(!s.has_series_reminder(id));
    s.undo(receipt).unwrap();
    assert!(s.has_series_reminder(id));
}

#[test]
fn snooze_reschedules_bounded_duration_without_stale_replay_and_bridges_praeco() {
    use atrium_calendar::store::reminders::{
        MAX_SNOOZE_COUNT, MAX_SNOOZE_SECONDS, MIN_SNOOZE_SECONDS,
    };
    use praeco::proto::{status, ReminderPost};
    use praeco::quiet::{LocalClock, QuietPolicy, QuietWindow};
    use praeco::reminders::Mailbox;
    use praeco::server::{serve_with_reminders, Shared};
    use std::os::unix::net::UnixListener;
    use std::sync::{mpsc, Arc};

    const WORK_CAL: u32 = 5201;
    const WORK_SHELF: u32 = 5202;
    const PERS_SHELF: u32 = 5203;

    let env_dir = tempfile::tempdir().unwrap();
    let reg = env_dir.path().join("registry");
    let seat = env_dir.path().join("active-session");
    let lock = praeco::seat::locked_path(&seat);
    std::fs::write(
        &reg,
        format!(
            "{WORK_CAL} alice org.atrium.calendar persona=work\n\
             {WORK_SHELF} alice org.atrium.forum-shelf persona=work\n\
             {PERS_SHELF} alice org.atrium.forum-shelf\n"
        ),
    )
    .unwrap();
    std::fs::write(&seat, "alice\n").unwrap();

    let shared = Shared::new(Box::new(|_| None), vec![WORK_SHELF, PERS_SHELF]);
    let mailbox = Arc::new(Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat.clone(),
        None,
    ));

    let spawn = |name: &str, uid: u32| -> std::path::PathBuf {
        let sock = env_dir.path().join(name);
        let listener = UnixListener::bind(&sock).unwrap();
        let s = shared.clone();
        let m = mailbox.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let s = s.clone();
                let m = m.clone();
                std::thread::spawn(move || {
                    if let Ok(conn) = aqueduct::Connection::wrap(stream) {
                        let _ = serve_with_reminders(conn, uid, s, Some(&m));
                    }
                });
            }
        });
        sock
    };
    let work_cal = spawn("wc.sock", WORK_CAL);
    let work_shelf = spawn("ws.sock", WORK_SHELF);
    let pers_shelf = spawn("ps.sock", PERS_SHELF);

    let store_dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(store_dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();
    let day = Utc::now().date_naive() + Days::new(2);
    let id = Uuid::new_v4();
    store
        .add(
            0,
            Entry {
                id,
                date: day,
                title: "Architecture Review".into(),
                kind: Kind::Appointment,
                span: Span {
                    start: 600,
                    end: 660,
                },
                excluded: vec![],
                zone: None,
                source: None,
                import_hash: None,
                invitation: None,
            },
        )
        .unwrap();
    store.set_reminder(1, id, day, true).unwrap();

    let due = day.and_hms_opt(10, 0, 0).unwrap().and_utc();
    let prior = due - chrono::Duration::seconds(1);
    store.tick_reminders(prior).unwrap();
    let lease = store.poll_reminders(None, prior.timestamp()).token;
    store.tick_reminders(due).unwrap();
    let poll = store.poll_reminders(Some(lease), due.timestamp());
    let fresh = poll.fresh.expect("initial fresh reminder");
    let slot = fresh.slot;

    // Deliver live reminder to Work shelf and obtain its delivered ID.
    let (ready_tx, ready_rx) = mpsc::channel();
    let ws = work_shelf.clone();
    let watch_rem = std::thread::spawn(move || {
        praeco::reminders::watch(&ws, || {
            let _ = ready_tx.send(());
        })
    });
    ready_rx.recv().unwrap();
    let now_ms = u64::try_from(Utc::now().timestamp_millis()).unwrap();
    let post = ReminderPost {
        due_ms: now_ms,
        title: fresh.title.clone(),
        location: String::new(),
        body: String::new(),
    };
    let (st, delivered_id) = praeco::reminders::post_detail_with_id(&work_cal, &post).unwrap();
    assert_eq!(st, status::OK);
    assert_ne!(delivered_id, 0);
    let _ = watch_rem.join().unwrap().unwrap().expect("delivered notice");

    // 1. Out-of-bounds snooze durations rejected in both Fasti and Praeco.
    assert!(store
        .snooze_reminder(slot, MIN_SNOOZE_SECONDS - 1, due)
        .is_err());
    assert!(store
        .snooze_reminder(slot, MAX_SNOOZE_SECONDS + 1, due)
        .is_err());
    assert!(praeco::reminders::snooze(&work_shelf, delivered_id, 59).is_err());
    assert!(praeco::reminders::snooze(&work_shelf, delivered_id, 86_401).is_err());

    // 2. Snooze refused on locked seat, corrupt lock file, missing seat, and foreign persona.
    std::fs::write(&lock, "alice\n").unwrap();
    assert_eq!(
        praeco::reminders::snooze(&work_shelf, delivered_id, 600).unwrap(),
        status::NOT_ALLOWED
    );
    std::fs::write(&lock, [0xff, 0x00]).unwrap();
    assert_eq!(
        praeco::reminders::snooze(&work_shelf, delivered_id, 600).unwrap(),
        status::NOT_ALLOWED
    );
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(
        praeco::reminders::snooze(&pers_shelf, delivered_id, 600).unwrap(),
        status::NOT_ALLOWED
    );

    // 3. Unlocked Work shelf snoozes; Calendar receives snooze event once; replay refused.
    let (snooze_ready_tx, snooze_ready_rx) = mpsc::channel();
    let wc = work_cal.clone();
    let watch_snz = std::thread::spawn(move || {
        praeco::reminders::watch_snooze(&wc, || {
            let _ = snooze_ready_tx.send(());
        })
    });
    snooze_ready_rx.recv().unwrap();
    assert_eq!(
        praeco::reminders::snooze(&work_shelf, delivered_id, 600).unwrap(),
        status::OK
    );
    let snz_ev = watch_snz.join().unwrap().unwrap().expect("snooze event");
    assert_eq!((snz_ev.id, snz_ev.duration_secs), (delivered_id, 600));
    // Replaying the same delivered ID is rejected.
    assert_eq!(
        praeco::reminders::snooze(&work_shelf, delivered_id, 600).unwrap(),
        status::NOT_YOURS
    );

    // 4. Fasti persists snooze across restart and fires once at wake_at without replaying old receipt.
    let snoozed_at = due + chrono::Duration::seconds(60);
    let wake_at = store
        .snooze_reminder(slot, i64::from(snz_ev.duration_secs), snoozed_at)
        .unwrap();
    assert_eq!(wake_at, snoozed_at.timestamp() + 600);
    let mid_review = store.reminder_review(snoozed_at.timestamp() + 30);
    assert_eq!(mid_review.items.len(), 1);
    assert_eq!(mid_review.items[0].snoozed_until, Some(wake_at));

    drop(store);
    let mut store = Store::open(store_dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();

    let before_wake = chrono::DateTime::from_timestamp(wake_at - 1, 0).unwrap();
    store.tick_reminders(before_wake).unwrap();
    let lease = store.poll_reminders(None, before_wake.timestamp()).token;
    let at_wake = chrono::DateTime::from_timestamp(wake_at, 0).unwrap();
    store.tick_reminders(at_wake).unwrap();
    let wake_poll = store.poll_reminders(Some(lease), at_wake.timestamp());
    assert_eq!(wake_poll.fresh_due, Some(wake_at));
    assert_eq!(wake_poll.review.items.len(), 1);
    assert_eq!(wake_poll.review.items[0].snoozed_until, None);
    // Polling again never replays.
    assert_eq!(
        store
            .poll_reminders(Some(wake_poll.token), at_wake.timestamp())
            .fresh_due,
        None
    );

    // 5. If wake lands during quiet hours, Praeco suppresses live delivery while
    //    Fasti keeps the private review intact.
    let mut quiet = QuietPolicy::default();
    quiet.set_persona(
        Some("work".into()),
        QuietWindow {
            dnd: true,
            ..QuietWindow::default()
        },
    );
    mailbox.set_quiet_policy(Some(quiet));
    mailbox.set_clock(LocalClock::new(0, 10, 11));
    let wake_post = ReminderPost {
        due_ms: u64::try_from(Utc::now().timestamp_millis()).unwrap(),
        title: wake_poll.fresh.unwrap().title,
        location: String::new(),
        body: String::new(),
    };
    assert_eq!(
        praeco::reminders::post_detail(&work_cal, &wake_post).unwrap(),
        status::QUIET
    );

    // 6. Snoozing past the meeting end or past MAX_SNOOZE_COUNT is rejected.
    let ended = day.and_hms_opt(11, 0, 0).unwrap().and_utc();
    assert!(store.snooze_reminder(slot, 600, ended).is_err());
    for _ in 1..MAX_SNOOZE_COUNT {
        store.snooze_reminder(slot, 60, at_wake).unwrap();
    }
    assert!(store.snooze_reminder(slot, 60, at_wake).is_err());
}

#[test]
fn eight_staggered_series_through_week_32_do_not_starve_week_33_one_offs_or_snoozes_and_do_not_replay_moved_occurrence(
) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();

    let first = Utc::now().date_naive() + Days::new(2);
    let mut series_ids = Vec::new();
    let mut entries = Vec::new();
    for i in 0..8u16 {
        let id = Uuid::new_v4();
        let day = first + Days::new(u64::from(i % 4));
        let start = 540 + i * 30;
        let row = Entry {
            id,
            date: day,
            title: format!("Series {i}"),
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
        let rev = store.day(day).revision;
        store.add(rev, row.clone()).unwrap();
        let rev = store.day(day).revision;
        store.set_series_reminder(rev, id, day, true).unwrap();
        series_ids.push((id, day, start));
        entries.push(row);
    }

    // Move Series 0's Week 2 occurrence (+7 days) to +2 days and +2 hours.
    let (s0_id, s0_day, s0_start) = series_ids[0];
    let w2_orig = s0_day + Days::new(7);
    let w2_moved = w2_orig + Days::new(2);
    let mut w2_change = entries[0].fields_on(w2_moved);
    w2_change.date = w2_moved;
    w2_change.span = Span {
        start: s0_start + 120,
        end: s0_start + 145,
    };
    let rev = store.day(w2_orig).revision;
    store
        .change(rev, s0_id, w2_orig, EditScope::ThisEvent, Some(w2_change))
        .unwrap();

    // Advance all 8 staggered series through Weeks 1..=32 (32 * 8 = 256 occurrences),
    // pausing mid-meeting on Week 32 of Series 7 to snooze an active reminder.
    let mut events: Vec<(DateTime<Utc>, Option<(usize, NaiveDate)>)> = Vec::new();
    for week in 0..32u64 {
        for (idx, &(_, base_day, base_start)) in series_ids.iter().enumerate() {
            if idx == 0 && week == 1 {
                // Old Week 2 slot must NOT fire; moved slot fires instead.
                let old_due = w2_orig
                    .and_hms_opt(u32::from(base_start / 60), u32::from(base_start % 60), 0)
                    .unwrap()
                    .and_utc();
                events.push((old_due, None));
                let moved_start = s0_start + 120;
                let moved_due = w2_moved
                    .and_hms_opt(u32::from(moved_start / 60), u32::from(moved_start % 60), 0)
                    .unwrap()
                    .and_utc();
                events.push((moved_due, Some((0, w2_orig))));
                continue;
            }
            let occ_day = base_day + Days::new(week * 7);
            let due = occ_day
                .and_hms_opt(u32::from(base_start / 60), u32::from(base_start % 60), 0)
                .unwrap()
                .and_utc();
            events.push((due, Some((idx, occ_day))));
        }
    }
    events.sort_by_key(|(due, _)| *due);

    for &(due, expect) in &events {
        let prior = due - chrono::Duration::seconds(1);
        store.tick_reminders(prior).unwrap();
        let lease = store.poll_reminders(None, prior.timestamp()).token;
        store.tick_reminders(due).unwrap();
        let poll = store.poll_reminders(Some(lease), due.timestamp());
        if let Some((idx, orig)) = expect {
            let fresh = poll.fresh.unwrap_or_else(|| {
                panic!("expected fresh reminder for series {idx} on {orig} at {due}")
            });
            assert_eq!(fresh.slot.event_id(), series_ids[idx].0);
            assert_eq!(fresh.slot.original_date(), Some(orig));
        } else {
            assert!(
                poll.fresh.is_none(),
                "moved Week 2 occurrence must not fire at old slot {due}"
            );
        }
    }

    // Snooze Series 7's active Week 32 reminder before it ends.
    let (s7_id, s7_day, s7_start) = series_ids[7];
    let w32_s7_orig = s7_day + Days::new(31 * 7);
    let w32_s7_due = w32_s7_orig
        .and_hms_opt(u32::from(s7_start / 60), u32::from(s7_start % 60), 0)
        .unwrap()
        .and_utc();
    let snooze_at = w32_s7_due + chrono::Duration::seconds(60);
    let snooze_slot = atrium_calendar::store::reminders::Slot::for_row(
        &Entry {
            id: s7_id,
            date: w32_s7_orig,
            title: "Series 7".into(),
            kind: Kind::Weekly,
            span: Span {
                start: s7_start,
                end: s7_start + 25,
            },
            excluded: vec![],
            zone: None,
            source: None,
            import_hash: None,
            invitation: None,
        },
        w32_s7_orig,
    );
    let wake_at = store.snooze_reminder(snooze_slot, 600, snooze_at).unwrap();

    // Reload from disk.
    drop(store);
    let mut store = Store::open(dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();

    // Active snooze survived reload and fires fresh at wake_at.
    let before_wake = chrono::DateTime::from_timestamp(wake_at - 1, 0).unwrap();
    store.tick_reminders(before_wake).unwrap();
    let lease = store.poll_reminders(None, before_wake.timestamp()).token;
    let at_wake = chrono::DateTime::from_timestamp(wake_at, 0).unwrap();
    store.tick_reminders(at_wake).unwrap();
    let wake_poll = store.poll_reminders(Some(lease), at_wake.timestamp());
    assert_eq!(wake_poll.fresh_due, Some(wake_at));
    assert_eq!(
        wake_poll.fresh.as_ref().map(|f| f.slot),
        Some(snooze_slot)
    );

    // Add a new one-off reminder in Week 33 (must not be refused).
    let w33_one_off_day = first + Days::new(32 * 7 + 5);
    let one_off_id = Uuid::new_v4();
    let rev = store.day(w33_one_off_day).revision;
    store
        .add(
            rev,
            Entry {
                id: one_off_id,
                date: w33_one_off_day,
                title: "Week 33 One-off".into(),
                kind: Kind::Appointment,
                span: Span {
                    start: 800,
                    end: 830,
                },
                excluded: vec![],
                zone: None,
                source: None,
                import_hash: None,
                invitation: None,
            },
        )
        .unwrap();
    let rev = store.day(w33_one_off_day).revision;
    store
        .set_reminder(rev, one_off_id, w33_one_off_day, true)
        .unwrap();

    // Advance through Week 33: all 8 series occurrences and the one-off fire fresh.
    let mut w33_events: Vec<(DateTime<Utc>, Uuid, Option<NaiveDate>)> = series_ids
        .iter()
        .map(|&(id, base_day, base_start)| {
            let orig = base_day + Days::new(32 * 7);
            let due = orig
                .and_hms_opt(u32::from(base_start / 60), u32::from(base_start % 60), 0)
                .unwrap()
                .and_utc();
            (due, id, Some(orig))
        })
        .collect();
    let one_off_due = w33_one_off_day.and_hms_opt(13, 20, 0).unwrap().and_utc();
    w33_events.push((one_off_due, one_off_id, None));
    w33_events.sort_by_key(|(due, _, _)| *due);

    for &(due, expected_id, expected_orig) in &w33_events {
        let prior = due - chrono::Duration::seconds(1);
        store.tick_reminders(prior).unwrap();
        let lease = store.poll_reminders(None, prior.timestamp()).token;
        store.tick_reminders(due).unwrap();
        let poll = store.poll_reminders(Some(lease), due.timestamp());
        let fresh = poll.fresh.unwrap_or_else(|| {
            panic!("expected fresh reminder in Week 33 for {expected_id} at {due}")
        });
        assert_eq!(fresh.slot.event_id(), expected_id);
        assert_eq!(fresh.slot.original_date(), expected_orig);
    }

    // Old moved Week 2 occurrence must not replay after Week 33 and reload.
    let count_moved_w2 = |review: &atrium_calendar::store::reminders::Review| {
        review
            .items
            .iter()
            .filter(|item| {
                item.slot.is_some_and(|s| {
                    s.event_id() == s0_id && s.original_date() == Some(w2_orig)
                })
            })
            .count()
    };
    let after_w33 = one_off_due + chrono::Duration::seconds(10);
    let rev_before = store.reminder_review(after_w33.timestamp());
    assert!(rev_before.history <= 256);
    assert_eq!(rev_before.upcoming, 1);
    assert!(count_moved_w2(&rev_before) <= 1);

    drop(store);
    let mut store = Store::open(dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();
    let later = after_w33 + chrono::Duration::seconds(60);
    store.tick_reminders(later).unwrap();
    let poll_later = store.poll_reminders(None, later.timestamp());
    assert!(poll_later.fresh.is_none());
    assert!(count_moved_w2(&poll_later.review) <= 1);
    assert!(poll_later.review.history <= 256);

    // Once the Week 33 one-off ends, it graduates cleanly into bounded receipt history.
    let settled = one_off_due + chrono::Duration::minutes(31);
    store.tick_reminders(settled).unwrap();
    let rev_settled = store.reminder_review(settled.timestamp());
    assert_eq!(rev_settled.upcoming, 0);
    assert!(rev_settled.history <= 256);
    assert!(rev_settled.items.len() <= 256);
}

#[test]
fn corrupted_snapshot_with_overlapping_or_overlong_receipts_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.sync_device(chrono_tz::UTC).unwrap();
    let day = Utc::now().date_naive() + Days::new(1);
    let id = Uuid::new_v4();
    store
        .add(
            0,
            Entry {
                id,
                date: day,
                title: "Overlap".into(),
                kind: Kind::Appointment,
                span: Span {
                    start: 600,
                    end: 615,
                },
                excluded: vec![],
                zone: None,
                source: None,
                import_hash: None,
                invitation: None,
            },
        )
        .unwrap();
    store.set_reminder(1, id, day, true).unwrap();
    let due = day.and_hms_opt(10, 0, 0).unwrap().and_utc();
    store.tick_reminders(due).unwrap();
    drop(store);

    let path = dir.path().join("calendar.json");
    let raw = std::fs::read_to_string(&path).unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let active_alarm = doc["reminders"][0].clone();
    let trigger = active_alarm["trigger"].clone();
    doc["version"] = serde_json::json!(16);
    doc["receipts"] = serde_json::json!([{
        "slot": active_alarm["slot"],
        "trigger": trigger,
        "received": due.timestamp(),
        "due": due.timestamp()
    }]);
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert!(Store::open(dir.path()).is_err());

    // Over-limit receipt list (> 256) is also rejected.
    doc["reminders"] = serde_json::json!([]);
    let many: Vec<serde_json::Value> = (0..257)
        .map(|_| {
            serde_json::json!({
                "slot": { "event": Uuid::new_v4(), "original": null },
                "trigger": trigger,
                "received": due.timestamp(),
                "due": due.timestamp()
            })
        })
        .collect();
    doc["receipts"] = serde_json::Value::Array(many);
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert!(Store::open(dir.path()).is_err());
}
