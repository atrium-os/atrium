use atrium_calendar::{store::Store, EditScope, Entry, Kind, Span};
use chrono::{Days, TimeZone, Utc};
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
