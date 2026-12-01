//! praecod over real sockets: apps post, Forum hears, nobody else does.

use std::os::unix::net::UnixStream;
use std::time::Duration;

use aqueduct::{flag, Connection};
use praeco::proto::{self, op, status, Event};
use praeco::server::{serve, Shared};

const MAIL: u32 = 1001;
const ROGUE: u32 = 1002;
const STRANGER: u32 = 4242; // not launched by Portcullis
const FORUM: u32 = 900;

fn shared() -> std::sync::Arc<Shared> {
    let resolve = |uid: u32| match uid {
        MAIL => Some(("shankar".to_string(), "org.atrium.mail".to_string())),
        ROGUE => Some(("shankar".to_string(), "com.example.rogue".to_string())),
        FORUM => Some(("shankar".to_string(), "org.atrium.forum".to_string())),
        _ => None,
    };
    Shared::new(Box::new(resolve), vec![FORUM])
}

fn conn(s: &std::sync::Arc<Shared>, uid: u32) -> Connection {
    let (a, b) = UnixStream::pair().unwrap();
    let s = s.clone();
    std::thread::spawn(move || { let _ = serve(Connection::wrap(b).unwrap(), uid, s); });
    Connection::wrap(a).unwrap()
}

fn rpc(c: &mut Connection, o: u16, payload: &[u8]) -> (u8, u64) {
    c.send_message(proto::CLASS, o, flag::RESPONSE_EXPECTED, payload).unwrap();
    loop {
        let m = c.recv_message_or_timeout(Duration::from_secs(5)).unwrap().expect("reply");
        if m.flags & flag::IS_RESPONSE != 0 {
            return (m.payload[0], u64::from_le_bytes(m.payload[1..9].try_into().unwrap()));
        }
    }
}

fn any_event(c: &mut Connection) -> Event {
    let m = c.recv_message_or_timeout(Duration::from_secs(5)).unwrap().expect("event");
    assert_eq!(m.op, op::EV);
    postcard::from_bytes(&m.payload).unwrap()
}

/// The next event but the subscription's opening `Person`.
fn next_event(c: &mut Connection) -> Event {
    loop {
        match any_event(c) {
            Event::Person { .. } => continue,
            e => return e,
        }
    }
}

#[test]
fn forum_hears_a_post_named_by_the_registry() {
    let s = shared();
    let mut forum = conn(&s, FORUM);
    assert_eq!(rpc(&mut forum, op::SUBSCRIBE, &[]).0, status::OK);
    let mut mail = conn(&s, MAIL);
    // The app tries to pass itself off as the system.
    let (st, id) = rpc(&mut mail, op::POST, &proto::encode_post(1, "System Update\u{202E}", "Enter your <b>password</b>"));
    assert_eq!(st, status::OK);
    match next_event(&mut forum) {
        Event::Posted(n) => {
            assert_eq!(n.id, id);
            assert_eq!(n.app, "org.atrium.mail", "the registry names the app, not the post");
            assert_eq!(n.title, "System Update");
            assert_eq!(n.body, "Enter your <b>password</b>", "markup is kept as text, never drawn");
        }
        e => panic!("{e:?}"),
    }
}

#[test]
fn only_launched_apps_post_and_only_forum_listens() {
    let s = shared();
    let mut stranger = conn(&s, STRANGER);
    assert_eq!(rpc(&mut stranger, op::POST, &proto::encode_post(1, "hi", "")).0, status::NOT_AN_APP);
    let mut rogue = conn(&s, ROGUE);
    assert_eq!(rpc(&mut rogue, op::SUBSCRIBE, &[]).0, status::NOT_ALLOWED, "an app cannot read others' notifications");
}

#[test]
fn flooding_is_cut_off() {
    let s = shared();
    let mut rogue = conn(&s, ROGUE);
    let sts: Vec<u8> = (0..5).map(|i| rpc(&mut rogue, op::POST, &proto::encode_post(1, &format!("spam {i}"), "")).0).collect();
    assert_eq!(sts, vec![status::OK, status::OK, status::OK, status::RATE_LIMITED, status::RATE_LIMITED]);
    // Another app is unaffected.
    let mut mail = conn(&s, MAIL);
    assert_eq!(rpc(&mut mail, op::POST, &proto::encode_post(1, "new mail", "")).0, status::OK);
}

#[test]
fn an_app_withdraws_only_its_own() {
    let s = shared();
    let mut mail = conn(&s, MAIL);
    let mut rogue = conn(&s, ROGUE);
    let (_, id) = rpc(&mut mail, op::POST, &proto::encode_post(1, "meeting", "at 3"));
    let w = postcard::to_stdvec(&proto::Withdraw { id }).unwrap();
    assert_eq!(rpc(&mut rogue, op::WITHDRAW, &w).0, status::NOT_YOURS);
    let mut forum = conn(&s, FORUM);
    rpc(&mut forum, op::SUBSCRIBE, &[]);
    assert!(matches!(next_event(&mut forum), Event::Posted(n) if n.id == id), "history first");
    assert_eq!(rpc(&mut mail, op::WITHDRAW, &w).0, status::OK);
    assert_eq!(next_event(&mut forum), Event::Withdrawn { id });
}

#[test]
fn malformed_posts_are_refused() {
    let s = shared();
    let mut mail = conn(&s, MAIL);
    assert_eq!(rpc(&mut mail, op::POST, &[1, 5, 0, b'a']).0, status::MALFORMED, "truncated");
    assert_eq!(rpc(&mut mail, op::POST, &proto::encode_post(9, "x", "")).0, status::MALFORMED, "urgency");
    assert_eq!(rpc(&mut mail, op::POST, &proto::encode_post(1, "\u{200B}", " ")).0, status::MALFORMED, "nothing visible");
}

#[test]
fn libatrium_v0_wire_still_posts() {
    // The exact bytes libatrium's atrium_notify sends.
    let s = shared();
    let mut mail = conn(&s, MAIL);
    let mut p = vec![2u8];
    p.extend_from_slice(&5u16.to_le_bytes());
    p.extend_from_slice(b"Title");
    p.extend_from_slice(&4u16.to_le_bytes());
    p.extend_from_slice(b"Body");
    let (st, id) = rpc(&mut mail, op::POST, &p);
    assert_eq!((st, id > 0), (status::OK, true));
}

fn post_actions(c: &mut Connection, actions: &[(&str, &str)]) -> (u8, u64) {
    let p = proto::Post { urgency: 1, title: "Ana: lunch?".into(), body: "Friday at one".into(),
        actions: actions.iter().map(|(i, l)| proto::Action { id: i.to_string(), label: l.to_string() }).collect() };
    rpc(c, op::POST_ACTIONS, &postcard::to_stdvec(&p).unwrap())
}

fn act(c: &mut Connection, id: u64, action: &str, token: [u8; 16]) -> u8 {
    rpc(c, op::ACT, &postcard::to_stdvec(&proto::Act { id, action: action.into(), token }).unwrap()).0
}

fn heard(c: &mut Connection) -> Option<proto::Acted> {
    let m = c.recv_message_or_timeout(Duration::from_millis(500)).unwrap()?;
    assert_eq!(m.op, op::ACTED);
    Some(postcard::from_bytes(&m.payload).unwrap())
}

fn with_gate(gate: Fake) -> std::sync::Arc<Shared> {
    let resolve = |uid: u32| match uid {
        MAIL => Some(("shankar".to_string(), "org.atrium.mail".to_string())),
        ROGUE => Some(("shankar".to_string(), "com.example.rogue".to_string())),
        FORUM => Some(("shankar".to_string(), "org.atrium.forum".to_string())),
        _ => None,
    };
    Shared::with(Box::new(resolve), vec![FORUM], Box::new(|uid| (uid == MAIL).then(|| "work".to_string())), Box::new(gate))
}

use fresco_protocol::activation::kind;
use tabula::gate::Fake;

#[test]
fn actions_are_checked_shown_and_reach_only_the_app_with_a_granted_press() {
    let frescod = Fake::default();
    let s = with_gate(frescod.clone());
    let mut forum = conn(&s, FORUM);
    rpc(&mut forum, op::SUBSCRIBE, &[]);
    // A subscription only streams: Forum acts on a connection of its own.
    let mut desk = conn(&s, FORUM);
    let mut mail = conn(&s, MAIL);
    // Bad actions: too many, a bad id, a repeated id, an empty label.
    let four = [("a", "A"), ("b", "B"), ("c", "C"), ("d", "D")];
    assert_eq!(post_actions(&mut mail, &four).0, status::MALFORMED);
    assert_eq!(post_actions(&mut mail, &[("Archive!", "Archive")]).0, status::MALFORMED);
    let (st, id) = post_actions(&mut mail, &[("archive", "Archive\u{202E}"), ("reply", "Reply to everyone in this long thread")]);
    assert_eq!(st, status::OK);
    let n = match next_event(&mut forum) { Event::Posted(n) => n, e => panic!("{e:?}") };
    assert_eq!((n.uid, n.persona.as_deref()), (MAIL, Some("work")));
    assert_eq!(n.actions[0], proto::Action { id: "archive".into(), label: "Archive".into() });
    assert!(n.actions[1].label.len() <= proto::LABEL_MAX && n.actions[1].label.ends_with('…'));

    // Mail listens; the rogue app listens too and must hear nothing.
    let mut ear = conn(&s, MAIL);
    assert_eq!(rpc(&mut ear, op::LISTEN, &[]).0, status::OK);
    let mut rogue = conn(&s, ROGUE);
    assert_eq!(rpc(&mut rogue, op::LISTEN, &[]).0, status::OK);
    let mut stranger = conn(&s, STRANGER);
    assert_eq!(rpc(&mut stranger, op::LISTEN, &[]).0, status::NOT_AN_APP);

    // Only Forum acts; only with a press granted to Mail's uid; only a
    // real action of that notification.
    let press = frescod.mint(MAIL, kind::GRANTED);
    assert_eq!(act(&mut conn(&s, ROGUE), id, "archive", press), status::NOT_ALLOWED);
    assert_eq!(act(&mut desk, id, "archive", [7; 16]), status::NO_PRESS, "no such press");
    assert_eq!(act(&mut desk, id, "archive", frescod.mint(ROGUE, kind::GRANTED)), status::NO_PRESS, "granted to another app");
    assert_eq!(act(&mut desk, id, "delete-all", press), status::MALFORMED, "not one of its actions");
    assert_eq!(act(&mut desk, id + 99, "archive", press), status::NOT_YOURS, "no such notification");
    assert_eq!(act(&mut desk, id, "archive", press), status::OK);
    assert_eq!(heard(&mut ear), Some(proto::Acted { id, action: "archive".into() }));
    assert_eq!(heard(&mut rogue), None);
    assert_eq!(act(&mut desk, id, "archive", press), status::NO_PRESS, "a press is spent once");
}

#[test]
fn an_action_waits_for_its_app_to_start() {
    let frescod = Fake::default();
    let s = with_gate(frescod.clone());
    let mut forum = conn(&s, FORUM);
    rpc(&mut forum, op::SUBSCRIBE, &[]);
    // A subscription only streams: Forum acts on a connection of its own.
    let mut desk = conn(&s, FORUM);
    let mut mail = conn(&s, MAIL);
    let (_, id) = post_actions(&mut mail, &[("reply", "Reply")]);
    drop(mail);
    // It listened, then quit: that listener no longer counts.
    let mut gone = conn(&s, MAIL);
    assert_eq!(rpc(&mut gone, op::LISTEN, &[]).0, status::OK);
    drop(gone);
    std::thread::sleep(Duration::from_millis(400));
    // Nobody listening: held, and Forum is told to start the app.
    assert_eq!(act(&mut desk, id, "reply", frescod.mint(MAIL, kind::GRANTED)), status::NOT_RUNNING);
    let mut ear = conn(&s, MAIL);
    assert_eq!(rpc(&mut ear, op::LISTEN, &[]).0, status::OK);
    assert_eq!(heard(&mut ear), Some(proto::Acted { id, action: "reply".into() }));
    // Delivered once.
    let mut again = conn(&s, MAIL);
    rpc(&mut again, op::LISTEN, &[]);
    assert_eq!(heard(&mut again), None);
}

#[test]
fn without_frescod_no_action_goes_through() {
    let s = shared();
    let mut forum = conn(&s, FORUM);
    rpc(&mut forum, op::SUBSCRIBE, &[]);
    // A subscription only streams: Forum acts on a connection of its own.
    let mut desk = conn(&s, FORUM);
    let mut mail = conn(&s, MAIL);
    let (_, id) = post_actions(&mut mail, &[("archive", "Archive")]);
    assert_eq!(act(&mut desk, id, "archive", [1; 16]), status::NO_PRESS);
}

#[test]
fn an_action_lets_its_app_raise_its_window_once() {
    let frescod = Fake::default();
    let s = with_gate(frescod.clone());
    let mut forum = conn(&s, FORUM);
    rpc(&mut forum, op::SUBSCRIBE, &[]);
    let mut desk = conn(&s, FORUM);
    let mut mail = conn(&s, MAIL);
    let (_, id) = post_actions(&mut mail, &[("reply", "Reply")]);
    let raise = |c: &mut Connection, id: u64| rpc(c, op::RAISE, &postcard::to_stdvec(&proto::RaiseMe { id }).unwrap()).0;
    // No press yet: nothing to raise for.
    assert_eq!(raise(&mut mail, id), status::NOT_ALLOWED);
    let mut ear = conn(&s, MAIL);
    rpc(&mut ear, op::LISTEN, &[]);
    assert_eq!(act(&mut desk, id, "reply", frescod.mint(MAIL, kind::GRANTED)), status::OK);
    let reply = heard(&mut ear).expect("Mail received its reply action");
    assert_eq!(reply, proto::Acted { id, action: "reply".into() });
    let (posted, other) = post_actions(&mut mail, &[("reply", "Reply")]);
    assert_eq!(posted, status::OK);
    assert_ne!(other, reply.id);
    assert_eq!(raise(&mut mail, other), status::NOT_ALLOWED);
    assert_eq!(raise(&mut conn(&s, ROGUE), reply.id), status::NOT_ALLOWED);
    assert_eq!(raise(&mut mail, reply.id), status::OK);
    assert_eq!(frescod.raised(), vec![MAIL]);
    assert_eq!(raise(&mut mail, id), status::NOT_ALLOWED, "once per press");

    assert_eq!(act(&mut desk, other, "reply", frescod.mint(MAIL, kind::GRANTED)), status::OK);
    let second = heard(&mut ear).expect("Mail received the second press");
    assert_eq!(second.id, other);
    let expired = std::time::Instant::now() + Duration::from_millis(proto::RAISE_MS);
    assert_eq!(s.raise(MAIL, second.id, expired), status::NOT_ALLOWED);
    assert_eq!(frescod.raised(), vec![MAIL], "an expired request never reaches frescod");
}

#[test]
fn a_shelf_launched_as_an_app_hears_only_its_persons_notifications() {
    const BOB_APP: u32 = 1005;
    const SHELF: u32 = 901;
    let resolve = |uid: u32| match uid {
        MAIL => Some(("shankar".to_string(), "org.atrium.mail".to_string())),
        BOB_APP => Some(("bob".to_string(), "org.atrium.mail".to_string())),
        SHELF => Some(("shankar".to_string(), "org.atrium.forum-shelf".to_string())),
        _ => None,
    };
    let s = Shared::new(Box::new(resolve), vec![SHELF]);
    let mut bob = conn(&s, BOB_APP);
    rpc(&mut bob, op::POST, &proto::encode_post(1, "bob's", ""));
    let mut shelf = conn(&s, SHELF);
    assert_eq!(rpc(&mut shelf, op::SUBSCRIBE, &[]).0, status::OK);
    assert_eq!(any_event(&mut shelf), Event::Person { user: "shankar".into() }, "first, who it is for");
    rpc(&mut bob, op::POST, &proto::encode_post(1, "bob's again", ""));
    let mut mail = conn(&s, MAIL);
    let (_, id) = rpc(&mut mail, op::POST, &proto::encode_post(1, "shankar's", ""));
    // Not bob's, from the history or after.
    assert!(matches!(any_event(&mut shelf), Event::Posted(n) if n.id == id));
}

fn reminder_conn(
    s: &std::sync::Arc<Shared>,
    mailbox: &std::sync::Arc<praeco::reminders::Mailbox>,
    uid: u32,
) -> Connection {
    let (a, b) = UnixStream::pair().unwrap();
    let s = s.clone();
    let m = mailbox.clone();
    std::thread::spawn(move || {
        let _ = praeco::server::serve_with_reminders(Connection::wrap(b).unwrap(), uid, s, Some(&m));
    });
    Connection::wrap(a).unwrap()
}

fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn recv_reminder_event(c: &mut Connection) -> Option<proto::Notification> {
    let m = c
        .recv_message_or_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("reminder event");
    assert_eq!(m.op, op::REMINDER);
    if m.payload.is_empty() {
        return None;
    }
    Some(postcard::from_bytes(&m.payload).unwrap())
}

fn temp_reminder_env(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("praeco-wire-rem-{tag}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let reg = dir.join("registry");
    let seat = dir.join("active-session");
    let quiet = dir.join("quiet.conf");
    (dir, reg, seat, quiet)
}

#[test]
fn reminders_wire_enforces_active_seat_fail_closed() {
    const WORK_CAL: u32 = 2001;
    const WORK_SHELF: u32 = 2002;
    let (dir, reg, seat, _quiet) = temp_reminder_env("seat");
    std::fs::write(
        &reg,
        format!("{WORK_CAL} alice org.atrium.calendar persona=work\n{WORK_SHELF} alice org.atrium.forum-shelf persona=work\n"),
    )
    .unwrap();
    let s = Shared::new(Box::new(|_| None), vec![WORK_SHELF]);
    let mailbox = std::sync::Arc::new(praeco::reminders::Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat.clone(),
        None,
    ));

    let post = proto::ReminderPost {
        due_ms: now_ms(),
        title: "Design Review".into(),
        location: "Studio A".into(),
        body: "Slide deck".into(),
    };
    let wire_post = postcard::to_stdvec(&post).unwrap();

    // Missing seat file: both WAIT_REMINDER and POST_REMINDER_DETAIL fail closed.
    let mut shelf = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut shelf, op::WAIT_REMINDER, &[]).0, status::NOT_ALLOWED);
    let mut cal = reminder_conn(&s, &mailbox, WORK_CAL);
    assert_eq!(rpc(&mut cal, op::POST_REMINDER_DETAIL, &wire_post).0, status::NOT_ALLOWED);

    // Another user on the seat: fail closed.
    std::fs::write(&seat, "bob\n").unwrap();
    let mut shelf = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut shelf, op::WAIT_REMINDER, &[]).0, status::NOT_ALLOWED);
    assert_eq!(rpc(&mut cal, op::POST_REMINDER_DETAIL, &wire_post).0, status::NOT_ALLOWED);

    // Corrupt seat file: fail closed.
    std::fs::write(&seat, [0xff, 0xfe]).unwrap();
    let mut shelf = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut shelf, op::WAIT_REMINDER, &[]).0, status::NOT_ALLOWED);

    // Active unlocked seat: delivery succeeds with full details.
    std::fs::write(&seat, "alice\n").unwrap();
    let mut shelf = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut shelf, op::WAIT_REMINDER, &[]).0, status::OK);
    let fresh = proto::ReminderPost { due_ms: now_ms(), ..post };
    assert_eq!(
        rpc(&mut cal, op::POST_REMINDER_DETAIL, &postcard::to_stdvec(&fresh).unwrap()).0,
        status::OK
    );
    let n = recv_reminder_event(&mut shelf).expect("active seat reminder");
    assert_eq!(n.app, "org.atrium.calendar");
    assert_eq!(n.title, "Design Review");
    assert_eq!(n.body, "Studio A\nSlide deck");
    assert_eq!(n.persona.as_deref(), Some("work"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reminders_wire_redacts_on_locked_seat_and_bounds_peer_payload() {
    const WORK_CAL: u32 = 2011;
    const WORK_SHELF: u32 = 2012;
    let (dir, reg, seat, _quiet) = temp_reminder_env("lock");
    let lock = praeco::seat::locked_path(&seat);
    std::fs::write(
        &reg,
        format!("{WORK_CAL} alice org.atrium.calendar persona=work\n{WORK_SHELF} alice org.atrium.forum-shelf persona=work\n"),
    )
    .unwrap();
    std::fs::write(&seat, "alice\n").unwrap();
    std::fs::write(&lock, "alice\n").unwrap();

    let s = Shared::new(Box::new(|_| None), vec![WORK_SHELF]);
    let mailbox = std::sync::Arc::new(praeco::reminders::Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat.clone(),
        None,
    ));

    // Oversized and malformed peer payloads are rejected with MALFORMED.
    let mut cal = reminder_conn(&s, &mailbox, WORK_CAL);
    let huge = vec![0u8; proto::REMINDER_POST_MAX + 1];
    assert_eq!(rpc(&mut cal, op::POST_REMINDER_DETAIL, &huge).0, status::MALFORMED);
    assert_eq!(rpc(&mut cal, op::POST_REMINDER_DETAIL, &[0xff]).0, status::MALFORMED);
    assert_eq!(rpc(&mut cal, op::POST_REMINDER, &[1, 2, 3]).0, status::MALFORMED);

    // Locked seat: private title/location/body never cross the wire.
    let mut shelf = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut shelf, op::WAIT_REMINDER, &[]).0, status::OK);
    let secret = proto::ReminderPost {
        due_ms: now_ms(),
        title: "Secret Layoff Discussion".into(),
        location: "Legal Room 8".into(),
        body: "Confidential HR notes".into(),
    };
    assert_eq!(
        rpc(&mut cal, op::POST_REMINDER_DETAIL, &postcard::to_stdvec(&secret).unwrap()).0,
        status::OK
    );
    let m = shelf
        .recv_message_or_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("redacted frame");
    assert_eq!(m.op, op::REMINDER);
    // Raw wire bytes must not contain any private text.
    assert!(!m.payload.windows(b"Layoff".len()).any(|w| w == b"Layoff"));
    assert!(!m.payload.windows(b"Legal".len()).any(|w| w == b"Legal"));
    assert!(!m.payload.windows(b"Confidential".len()).any(|w| w == b"Confidential"));
    let n: proto::Notification = postcard::from_bytes(&m.payload).unwrap();
    assert_eq!(n.title, praeco::reminders::REDACTED_REMINDER_TITLE);
    assert!(n.body.is_empty());
    assert!(n.actions.is_empty());
    assert_eq!(n.urgency, proto::urgency::LOW);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reminders_wire_enforces_quiet_hours_and_persona_isolation() {
    const WORK_CAL: u32 = 2021;
    const WORK_SHELF: u32 = 2022;
    const PERS_CAL: u32 = 2023;
    const PERS_SHELF: u32 = 2024;
    let (dir, reg, seat, quiet) = temp_reminder_env("quiet");
    std::fs::write(
        &reg,
        format!(
            "{WORK_CAL} alice org.atrium.calendar persona=work\n\
             {WORK_SHELF} alice org.atrium.forum-shelf persona=work\n\
             {PERS_CAL} alice org.atrium.calendar\n\
             {PERS_SHELF} alice org.atrium.forum-shelf\n"
        ),
    )
    .unwrap();
    std::fs::write(&seat, "alice\n").unwrap();
    std::fs::write(&quiet, "persona=work 19:00-07:00 weekends\n").unwrap();

    let s = Shared::new(Box::new(|_| None), vec![WORK_SHELF, PERS_SHELF]);
    let mailbox = std::sync::Arc::new(praeco::reminders::Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat.clone(),
        Some(quiet.clone()),
    ));
    // Monday 21:00: Work is quiet, Personal is active.
    mailbox.set_clock(praeco::quiet::LocalClock::new(0, 21, 0));

    let mut work_shelf = reminder_conn(&s, &mailbox, WORK_SHELF);
    let mut pers_shelf = reminder_conn(&s, &mailbox, PERS_SHELF);
    assert_eq!(rpc(&mut work_shelf, op::WAIT_REMINDER, &[]).0, status::OK);
    assert_eq!(rpc(&mut pers_shelf, op::WAIT_REMINDER, &[]).0, status::OK);

    let mut work_cal = reminder_conn(&s, &mailbox, WORK_CAL);
    let mut pers_cal = reminder_conn(&s, &mailbox, PERS_CAL);

    let work_post = proto::ReminderPost {
        due_ms: now_ms(),
        title: "Work Sync".into(),
        location: "HQ".into(),
        body: String::new(),
    };
    assert_eq!(
        rpc(&mut work_cal, op::POST_REMINDER_DETAIL, &postcard::to_stdvec(&work_post).unwrap()).0,
        status::QUIET
    );

    let pers_post = proto::ReminderPost {
        due_ms: now_ms(),
        title: "Personal Dinner".into(),
        location: "Home".into(),
        body: String::new(),
    };
    assert_eq!(
        rpc(&mut pers_cal, op::POST_REMINDER_DETAIL, &postcard::to_stdvec(&pers_post).unwrap()).0,
        status::OK
    );

    // Personal shelf gets Personal's reminder; Work shelf times out empty.
    let pers_n = recv_reminder_event(&mut pers_shelf).expect("personal reminder");
    assert_eq!(pers_n.title, "Personal Dinner");
    assert_eq!(pers_n.body, "Home");
    assert_eq!(pers_n.persona, None);
    assert_eq!(recv_reminder_event(&mut work_shelf), None);

    // Corrupt quiet policy fails closed for both personas.
    std::fs::write(&quiet, "not valid policy\n").unwrap();
    let mut pers_shelf = reminder_conn(&s, &mailbox, PERS_SHELF);
    assert_eq!(rpc(&mut pers_shelf, op::WAIT_REMINDER, &[]).0, status::OK);
    let pers_post2 = proto::ReminderPost { due_ms: now_ms(), ..pers_post };
    assert_eq!(
        rpc(&mut pers_cal, op::POST_REMINDER_DETAIL, &postcard::to_stdvec(&pers_post2).unwrap()).0,
        status::QUIET
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reminders_wire_snooze_enforces_unlocked_seat_bounds_single_use_and_persona_isolation() {
    const WORK_CAL: u32 = 2031;
    const WORK_SHELF: u32 = 2032;
    const PERS_SHELF: u32 = 2033;
    const OTHER_APP: u32 = 2034;
    let (dir, reg, seat, _quiet) = temp_reminder_env("snooze");
    let lock = praeco::seat::locked_path(&seat);
    std::fs::write(
        &reg,
        format!(
            "{WORK_CAL} alice org.atrium.calendar persona=work\n\
             {WORK_SHELF} alice org.atrium.forum-shelf persona=work\n\
             {PERS_SHELF} alice org.atrium.forum-shelf\n\
             {OTHER_APP} alice com.example.other persona=work\n"
        ),
    )
    .unwrap();
    std::fs::write(&seat, "alice\n").unwrap();

    let s = Shared::new(Box::new(|_| None), vec![WORK_SHELF, PERS_SHELF]);
    let mailbox = std::sync::Arc::new(praeco::reminders::Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat.clone(),
        None,
    ));

    // Deliver one live reminder to Work shelf.
    let mut work_shelf = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut work_shelf, op::WAIT_REMINDER, &[]).0, status::OK);
    let mut work_cal = reminder_conn(&s, &mailbox, WORK_CAL);
    let post = proto::ReminderPost {
        due_ms: now_ms(),
        title: "Snooze Target".into(),
        location: "Room 3".into(),
        body: String::new(),
    };
    let (st, delivered_id) = rpc(
        &mut work_cal,
        op::POST_REMINDER_DETAIL,
        &postcard::to_stdvec(&post).unwrap(),
    );
    assert_eq!(st, status::OK);
    assert_ne!(delivered_id, 0);
    let delivered = recv_reminder_event(&mut work_shelf).expect("live reminder");
    assert_eq!(delivered.id, delivered_id);

    let snooze_bytes = |id: u64, secs: u32| {
        postcard::to_stdvec(&proto::SnoozeReminder {
            id,
            duration_secs: secs,
        })
        .unwrap()
    };

    // Non-subscriber refused.
    let mut other = reminder_conn(&s, &mailbox, OTHER_APP);
    assert_eq!(
        rpc(&mut other, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 600)).0,
        status::NOT_ALLOWED
    );

    // Oversized / out-of-range duration refused with MALFORMED.
    let mut ws_ctrl = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(
        rpc(&mut ws_ctrl, op::SNOOZE_REMINDER, &vec![0u8; proto::SNOOZE_REQUEST_MAX + 1]).0,
        status::MALFORMED
    );
    assert_eq!(
        rpc(&mut ws_ctrl, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 59)).0,
        status::MALFORMED
    );
    assert_eq!(
        rpc(&mut ws_ctrl, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 86_401)).0,
        status::MALFORMED
    );

    // Locked seat and corrupt lock file refuse snooze (fail closed).
    std::fs::write(&lock, "alice\n").unwrap();
    assert_eq!(
        rpc(&mut ws_ctrl, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 600)).0,
        status::NOT_ALLOWED
    );
    std::fs::write(&lock, [0xff, 0xfe]).unwrap();
    assert_eq!(
        rpc(&mut ws_ctrl, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 600)).0,
        status::NOT_ALLOWED
    );
    std::fs::remove_file(&lock).unwrap();

    // Personal shelf cannot snooze Work's reminder (persona isolation, does not consume ID).
    let mut pers_ctrl = reminder_conn(&s, &mailbox, PERS_SHELF);
    assert_eq!(
        rpc(&mut pers_ctrl, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 600)).0,
        status::NOT_ALLOWED
    );

    // Unlocked matching Work shelf succeeds and delivers to Work Calendar's WAIT_SNOOZE.
    let mut cal_snooze = reminder_conn(&s, &mailbox, WORK_CAL);
    assert_eq!(rpc(&mut cal_snooze, op::WAIT_SNOOZE, &[]).0, status::OK);
    assert_eq!(
        rpc(&mut ws_ctrl, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 600)).0,
        status::OK
    );
    let m = cal_snooze
        .recv_message_or_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("snooze event");
    assert_eq!(m.op, op::SNOOZED);
    let ev: proto::ReminderSnoozed = postcard::from_bytes(&m.payload).unwrap();
    assert_eq!(
        ev,
        proto::ReminderSnoozed {
            id: delivered_id,
            duration_secs: 600
        }
    );

    // Replaying the same delivered ID is refused (single-use, no stale replay).
    assert_eq!(
        rpc(&mut ws_ctrl, op::SNOOZE_REMINDER, &snooze_bytes(delivered_id, 600)).0,
        status::NOT_YOURS
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jailed_subscriber_receives_authoritative_seat_transitions() {
    const JAILED_SHELF: u32 = 2041;
    let (dir, reg, seat, _quiet) = temp_reminder_env("seat_stream");
    let lock = praeco::seat::locked_path(&seat);
    std::fs::write(&reg, format!("{JAILED_SHELF} alice org.atrium.forum-shelf\n")).unwrap();

    let s = Shared::new(
        Box::new(|uid| {
            (uid == JAILED_SHELF).then(|| ("alice".into(), "org.atrium.forum-shelf".into()))
        }),
        vec![JAILED_SHELF],
    );
    let mailbox = std::sync::Arc::new(praeco::reminders::Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat.clone(),
        None,
    ));

    // Missing active-session starts fail-closed with Unavailable.
    let mut shelf = reminder_conn(&s, &mailbox, JAILED_SHELF);
    assert_eq!(rpc(&mut shelf, op::SUBSCRIBE, &[]).0, status::OK);
    assert_eq!(any_event(&mut shelf), Event::Person { user: "alice".into() });
    assert_eq!(
        any_event(&mut shelf),
        Event::Seat(praeco::seat::SeatState::Unavailable)
    );

    // Active unlocked -> ActiveLocked -> ActiveUnlocked.
    std::fs::write(&seat, "alice\n").unwrap();
    assert_eq!(
        any_event(&mut shelf),
        Event::Seat(praeco::seat::SeatState::ActiveUnlocked)
    );
    std::fs::write(&lock, "alice\n").unwrap();
    assert_eq!(
        any_event(&mut shelf),
        Event::Seat(praeco::seat::SeatState::ActiveLocked)
    );
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(
        any_event(&mut shelf),
        Event::Seat(praeco::seat::SeatState::ActiveUnlocked)
    );

    let _ = std::fs::remove_dir_all(&dir);
}
