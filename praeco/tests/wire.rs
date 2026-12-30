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

/// Two people signed in, each with a shelf the session layer started.
#[test]
fn a_persons_own_shelf_neither_hears_nor_answers_for_another() {
    const BOB_APP: u32 = 1005;
    const SHELF: u32 = 901;
    const BOBS_SHELF: u32 = 902;
    let resolve = |uid: u32| match uid {
        BOB_APP => Some(("bob".to_string(), "org.atrium.mail".to_string())),
        SHELF => Some(("shankar".to_string(), "org.atrium.forum-shelf".to_string())),
        BOBS_SHELF => Some(("bob".to_string(), "org.atrium.forum-shelf".to_string())),
        // An app installed under the shelf's id.
        ROGUE => Some(("bob".to_string(), "org.atrium.forum-shelf".to_string())),
        _ => None,
    };
    let frescod = Fake::default();
    let s = Shared::with(Box::new(resolve), Vec::new(), Box::new(|_| None), Box::new(frescod.clone()));
    assert_eq!(rpc(&mut conn(&s, SHELF), op::SUBSCRIBE, &[]).0, status::NOT_ALLOWED, "no session layer, no shelf");
    s.set_person_of_shelf(Box::new(|uid| match uid {
        SHELF => Some("shankar".into()),
        BOBS_SHELF => Some("bob".into()),
        _ => None,
    }));
    assert_eq!(rpc(&mut conn(&s, ROGUE), op::SUBSCRIBE, &[]).0, status::NOT_ALLOWED, "an app under the shelf's id is none");
    let mut bobs = conn(&s, BOBS_SHELF);
    assert_eq!(rpc(&mut bobs, op::SUBSCRIBE, &[]).0, status::OK);
    assert_eq!(any_event(&mut bobs), Event::Person { user: "bob".into() });
    let (_, id) = post_actions(&mut conn(&s, BOB_APP), &[("archive", "Archive")]);
    assert!(matches!(any_event(&mut bobs), Event::Posted(n) if n.id == id));
    let mut other = conn(&s, SHELF);
    assert_eq!(rpc(&mut other, op::SUBSCRIBE, &[]).0, status::OK);
    assert_eq!(any_event(&mut other), Event::Person { user: "shankar".into() });
    assert!(other.recv_message_or_timeout(Duration::from_millis(300)).unwrap().is_none(), "bob's is not in the history");
    let press = frescod.mint(BOB_APP, kind::GRANTED);
    assert_eq!(act(&mut conn(&s, SHELF), id, "archive", press), status::NOT_YOURS);
    assert_eq!(act(&mut conn(&s, BOBS_SHELF), id, "archive", press), status::NOT_RUNNING, "and the press is still there for bob");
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

fn gm_lease(
    c: &mut Connection,
    lease_id: u64,
    owner: &str,
    ttl_ms: u64,
    tier2_allow: Vec<proto::Tier2Entry>,
) -> (u8, u64) {
    let req = proto::GameModeLeaseReq {
        lease_id,
        owner: owner.into(),
        ttl_ms,
        tier2_allow,
    };
    rpc(c, op::GAME_MODE_LEASE, &postcard::to_stdvec(&req).unwrap())
}

fn gm_release(c: &mut Connection, lease_id: u64, owner: &str) -> (u8, u64) {
    let req = proto::GameModeReleaseReq {
        lease_id,
        owner: owner.into(),
    };
    rpc(c, op::GAME_MODE_RELEASE, &postcard::to_stdvec(&req).unwrap())
}

fn next_event_timeout(c: &mut Connection, wait: Duration) -> Option<Event> {
    loop {
        let m = c.recv_message_or_timeout(wait).unwrap()?;
        if m.op == op::EV {
            match postcard::from_bytes::<Event>(&m.payload).unwrap() {
                Event::Person { .. } | Event::Seat(_) => continue,
                ev => return Some(ev),
            }
        }
    }
}

#[test]
fn game_mode_three_tier_policy_chime_only_raise_block_and_replay_hygiene() {
    const MODERAMEN: u32 = 65_059;
    const SYS_THERMAL: u32 = 10;
    const SYS_UPDATES: u32 = 11;
    const ALARM: u32 = 1003;
    const CHAT: u32 = 1004;
    const BOB_MAIL: u32 = 1005;
    const ALICE_SHELF: u32 = 900;
    const BOB_SHELF: u32 = 901;

    let frescod = Fake::default();
    let resolve = |uid: u32| match uid {
        SYS_THERMAL => Some((proto::SYSTEM_USER.into(), "Thermal".into())),
        SYS_UPDATES => Some((proto::SYSTEM_USER.into(), "Updates".into())),
        ALARM => Some(("alice".into(), "org.atrium.clock".into())),
        CHAT => Some(("alice".into(), "org.atrium.chat".into())),
        ROGUE => Some(("alice".into(), "com.example.rogue".into())),
        BOB_MAIL => Some(("bob".into(), "org.atrium.mail".into())),
        ALICE_SHELF => Some(("alice".into(), "org.atrium.forum-shelf".into())),
        BOB_SHELF => Some(("bob".into(), "org.atrium.forum-shelf".into())),
        _ => None,
    };
    let s = Shared::with(
        Box::new(resolve),
        vec![ALICE_SHELF, BOB_SHELF],
        Box::new(|_| None),
        Box::new(frescod.clone()),
    );
    s.set_moderamen_uid(Some(MODERAMEN));

    let mut alice_shelf = conn(&s, ALICE_SHELF);
    assert_eq!(rpc(&mut alice_shelf, op::SUBSCRIBE, &[]).0, status::OK);
    let mut bob_shelf = conn(&s, BOB_SHELF);
    assert_eq!(rpc(&mut bob_shelf, op::SUBSCRIBE, &[]).0, status::OK);

    // Unprivileged app cannot forge a Game Mode lease.
    let mut rogue = conn(&s, ROGUE);
    assert_eq!(gm_lease(&mut rogue, 1, "alice", 8_000, vec![]).0, status::NOT_ALLOWED);
    assert!(!s.has_active_game_mode("alice", std::time::Instant::now()));

    // Authorized _moderamen acquires Game Mode for alice: Alarm (chime-only) + Chat (visual).
    let mut mod_conn = conn(&s, MODERAMEN);
    assert_eq!(
        gm_lease(
            &mut mod_conn,
            7,
            "alice",
            8_000,
            vec![
                proto::Tier2Entry { app_id: "org.atrium.clock".into(), chime_only: true },
                proto::Tier2Entry { app_id: "org.atrium.chat".into(), chime_only: false },
            ],
        ),
        (status::OK, 7)
    );

    // Tier 1: SYSTEM_USER + HIGH cannot be silenced.
    let mut sys_therm = conn(&s, SYS_THERMAL);
    let (st, sys_high_id) = rpc(&mut sys_therm, op::POST, &proto::encode_post(proto::urgency::HIGH, "Thermal Emergency", "98C"));
    assert_eq!(st, status::OK);
    assert!(matches!(next_event_timeout(&mut alice_shelf, Duration::from_secs(2)), Some(Event::Posted(n)) if n.id == sys_high_id));
    assert!(matches!(next_event_timeout(&mut bob_shelf, Duration::from_secs(2)), Some(Event::Posted(n)) if n.id == sys_high_id));

    // Non-critical SYSTEM_USER (NORMAL) is deferred for leased alice (and not in alice's SUBSCRIBE replay).
    let mut sys_upd = conn(&s, SYS_UPDATES);
    let (st, sys_norm_id) = rpc(&mut sys_upd, op::POST, &proto::encode_post(proto::urgency::NORMAL, "OS Update Ready", ""));
    assert_eq!(st, status::OK);
    assert_eq!(next_event_timeout(&mut alice_shelf, Duration::from_millis(120)), None);
    // Unleased user bob still gets it immediately.
    assert!(matches!(next_event_timeout(&mut bob_shelf, Duration::from_secs(2)), Some(Event::Posted(n)) if n.id == sys_norm_id));

    // Untrusted app posting HIGH urgency stays deferred (Tier 3).
    let (st, rogue_high_id) = rpc(&mut rogue, op::POST, &proto::encode_post(proto::urgency::HIGH, "FAKE URGENT", "Click me"));
    assert_eq!(st, status::OK);
    assert_eq!(next_event_timeout(&mut alice_shelf, Duration::from_millis(120)), None);

    // Another Tier 3 notification that will be withdrawn while deferred.
    let (st, rogue_withdrawn_id) = rpc(&mut rogue, op::POST, &proto::encode_post(proto::urgency::NORMAL, "Withdrawn Msg", "gone"));
    assert_eq!(st, status::OK);
    let w_bytes = postcard::to_stdvec(&proto::Withdraw { id: rogue_withdrawn_id }).unwrap();
    // Bob's app cannot withdraw alice's deferred item.
    let mut bob_mail = conn(&s, BOB_MAIL);
    assert_eq!(rpc(&mut bob_mail, op::WITHDRAW, &w_bytes).0, status::NOT_YOURS);
    assert_eq!(rpc(&mut rogue, op::WITHDRAW, &w_bytes).0, status::OK);

    // Cross-user isolation: bob's notifications are NOT deferred by alice's Game Mode hold.
    let (st, bob_id) = rpc(&mut bob_mail, op::POST, &proto::encode_post(proto::urgency::NORMAL, "Bob Mail", ""));
    assert_eq!(st, status::OK);
    assert!(matches!(next_event_timeout(&mut bob_shelf, Duration::from_secs(2)), Some(Event::Posted(n)) if n.id == bob_id));

    // Tier 2 chime-only: Alarm delivers as Event::ChimeOnly immediately, and op::RAISE is blocked even with a valid frescod press.
    let mut alarm = conn(&s, ALARM);
    let (st, alarm_id) = post_actions(&mut alarm, &[("snooze", "Snooze")]);
    assert_eq!(st, status::OK);
    assert!(matches!(next_event_timeout(&mut alice_shelf, Duration::from_secs(2)), Some(Event::ChimeOnly(n)) if n.id == alarm_id));
    // Bob's shelf must NOT receive Alice's Event::ChimeOnly.
    assert!(next_event_timeout(&mut bob_shelf, Duration::from_millis(80)).is_none());
    let mut desk = conn(&s, ALICE_SHELF);
    assert_eq!(act(&mut desk, alarm_id, "snooze", frescod.mint(ALARM, kind::GRANTED)), status::NOT_RUNNING);
    let raise_alarm = postcard::to_stdvec(&proto::RaiseMe { id: alarm_id }).unwrap();
    assert_eq!(rpc(&mut alarm, op::RAISE, &raise_alarm).0, status::NOT_ALLOWED);
    assert!(frescod.raised().is_empty(), "chime-only Tier 2 alert must never raise window");

    // Tier 2 visual (chime_only: false): Chat delivers AND op::RAISE works.
    let mut chat = conn(&s, CHAT);
    let (st, chat_id) = post_actions(&mut chat, &[("reply", "Reply")]);
    assert_eq!(st, status::OK);
    assert!(matches!(next_event_timeout(&mut alice_shelf, Duration::from_secs(2)), Some(Event::Posted(n)) if n.id == chat_id));
    assert_eq!(act(&mut desk, chat_id, "reply", frescod.mint(CHAT, kind::GRANTED)), status::NOT_RUNNING);
    let raise_chat = postcard::to_stdvec(&proto::RaiseMe { id: chat_id }).unwrap();
    assert_eq!(rpc(&mut chat, op::RAISE, &raise_chat).0, status::OK);
    assert_eq!(frescod.raised(), vec![CHAT]);

    // SUBSCRIBE replay hygiene while Game Mode is active: deferred items must NOT replay.
    let mut alice_reconn = conn(&s, ALICE_SHELF);
    assert_eq!(rpc(&mut alice_reconn, op::SUBSCRIBE, &[]).0, status::OK);
    let mut replay_ids = Vec::new();
    let mut replay_chime_ids = Vec::new();
    while let Some(ev) = next_event_timeout(&mut alice_reconn, Duration::from_millis(120)) {
        match ev {
            Event::Posted(n) => replay_ids.push(n.id),
            Event::ChimeOnly(n) => replay_chime_ids.push(n.id),
            _ => {}
        }
    }
    assert!(replay_ids.contains(&sys_high_id));
    assert!(replay_chime_ids.contains(&alarm_id), "chime-only alert must replay as Event::ChimeOnly");
    assert!(!replay_ids.contains(&alarm_id), "chime-only alert must not replay as Event::Posted");
    assert!(replay_ids.contains(&chat_id));
    assert!(!replay_ids.contains(&rogue_high_id), "deferred Tier 3 must stay out of SUBSCRIBE replay");
    assert!(!replay_ids.contains(&rogue_withdrawn_id), "withdrawn Tier 3 must stay out");
    assert!(!replay_ids.contains(&sys_norm_id), "deferred system NORMAL must stay out of SUBSCRIBE replay");

    // Release Game Mode -> bounded deferred_summary emitted quietly (LOW urgency), excluding withdrawn item.
    assert_eq!(gm_release(&mut mod_conn, 7, "alice"), (status::OK, 7));
    match next_event_timeout(&mut alice_shelf, Duration::from_secs(2)) {
        Some(Event::Posted(sum)) => {
            assert_eq!(sum.user, "alice");
            assert_eq!(sum.app, proto::GAME_MODE_SUMMARY_APP);
            assert_eq!(sum.urgency, proto::urgency::LOW);
            assert!(sum.title.contains("2 notifications"), "got {:?}", sum.title);
            assert!(!sum.body.contains("Withdrawn Msg"), "withdrawn alert leaked into summary: {:?}", sum.body);
            assert!(sum.body.contains("FAKE URGENT") && sum.body.contains("OS Update Ready"), "got {:?}", sum.body);
        }
        other => panic!("expected deferred_summary on release, got {other:?}"),
    }
    // Bob's shelf must NOT receive alice's deferred_summary.
    assert_eq!(next_event_timeout(&mut bob_shelf, Duration::from_millis(120)), None);

    // Subsequent SUBSCRIBE after release sees deferred (non-withdrawn) items moved into st.history.
    let mut alice_after = conn(&s, ALICE_SHELF);
    assert_eq!(rpc(&mut alice_after, op::SUBSCRIBE, &[]).0, status::OK);
    let mut after_ids = Vec::new();
    while let Some(ev) = next_event_timeout(&mut alice_after, Duration::from_millis(120)) {
        match ev {
            Event::Posted(n) | Event::ChimeOnly(n) => after_ids.push(n.id),
            _ => {}
        }
    }
    assert!(after_ids.contains(&rogue_high_id));
    assert!(after_ids.contains(&sys_norm_id));
    assert!(!after_ids.contains(&rogue_withdrawn_id));
}

#[test]
fn game_mode_ors_with_quiet_policy_never_unmutes_persona_dnd_and_gates_reminders() {
    const MODERAMEN: u32 = 65_059;
    const WORK_CAL: u32 = 2101;
    const PERS_CAL: u32 = 2102;
    const WORK_SHELF: u32 = 2103;
    const PERS_SHELF: u32 = 2104;
    const WORK_MAIL: u32 = 2105;

    let (dir, reg, seat, quiet) = temp_reminder_env("gm_quiet_or");
    std::fs::write(
        &reg,
        format!(
            "{WORK_CAL} alice org.atrium.calendar persona=work\n\
             {PERS_CAL} alice org.atrium.calendar\n\
             {WORK_SHELF} alice org.atrium.forum-shelf persona=work\n\
             {PERS_SHELF} alice org.atrium.forum-shelf\n\
             {WORK_MAIL} alice org.atrium.mail persona=work\n"
        ),
    )
    .unwrap();
    std::fs::write(&seat, "alice\n").unwrap();
    std::fs::write(&quiet, "persona=work dnd\n").unwrap();

    let reg2 = reg.clone();
    let resolve = move |uid: u32| {
        let r = portcullis_peer::AppRegistry::load(reg2.to_str().unwrap()).ok()?;
        r.resolve(uid).map(|(u, a)| (u.into(), a.into()))
    };
    let reg3 = reg.clone();
    let persona_of = move |uid: u32| {
        let r = portcullis_peer::AppRegistry::load(reg3.to_str().unwrap()).ok()?;
        r.persona(uid).flatten().map(str::to_string)
    };
    let s = Shared::with(
        Box::new(resolve),
        vec![WORK_SHELF, PERS_SHELF],
        Box::new(persona_of),
        Box::new(Fake::default()),
    );
    s.set_moderamen_uid(Some(MODERAMEN));
    s.set_quiet_policy_path(Some(quiet.clone()));
    s.set_clock(praeco::quiet::LocalClock::new(0, 12, 0));

    let mailbox = std::sync::Arc::new(praeco::reminders::Mailbox::with_policy(
        reg.to_str().unwrap().to_owned(),
        seat.clone(),
        Some(quiet.clone()),
    ));
    mailbox.set_clock(praeco::quiet::LocalClock::new(0, 12, 0));

    let mut work_shelf_sub = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut work_shelf_sub, op::SUBSCRIBE, &[]).0, status::OK);
    let mut pers_shelf_rem = reminder_conn(&s, &mailbox, PERS_SHELF);
    assert_eq!(rpc(&mut pers_shelf_rem, op::WAIT_REMINDER, &[]).0, status::OK);
    let mut work_shelf_rem = reminder_conn(&s, &mailbox, WORK_SHELF);
    assert_eq!(rpc(&mut work_shelf_rem, op::WAIT_REMINDER, &[]).0, status::OK);

    let mut work_cal = reminder_conn(&s, &mailbox, WORK_CAL);
    let mut pers_cal = reminder_conn(&s, &mailbox, PERS_CAL);
    let mut work_mail = conn(&s, WORK_MAIL);
    let mut mod_conn = conn(&s, MODERAMEN);

    // 1. Game Mode active WITHOUT Calendar in Tier 2: Personal reminder returns status::QUIET too.
    assert_eq!(gm_lease(&mut mod_conn, 10, "alice", 8_000, vec![]), (status::OK, 10));
    let rem_post = || {
        postcard::to_stdvec(&proto::ReminderPost {
            due_ms: now_ms(),
            title: "Standup".into(),
            location: "Room 1".into(),
            body: String::new(),
        })
        .unwrap()
    };
    assert_eq!(rpc(&mut pers_cal, op::POST_REMINDER_DETAIL, &rem_post()).0, status::QUIET);
    assert_eq!(rpc(&mut work_cal, op::POST_REMINDER_DETAIL, &rem_post()).0, status::QUIET);
    assert_eq!(rpc(&mut pers_cal, op::POST_REMINDER, &now_ms().to_le_bytes()).0, status::QUIET);

    // 2. Opt Calendar into Tier 2: Personal delivers, but persona=work DND stays QUIET (never un-muted!).
    assert_eq!(
        gm_lease(
            &mut mod_conn,
            10,
            "alice",
            8_000,
            vec![proto::Tier2Entry { app_id: "org.atrium.calendar".into(), chime_only: false }],
        ),
        (status::OK, 10)
    );
    assert_eq!(rpc(&mut work_cal, op::POST_REMINDER_DETAIL, &rem_post()).0, status::QUIET, "existing persona DND must NEVER be un-muted");
    assert_eq!(rpc(&mut pers_cal, op::POST_REMINDER_DETAIL, &rem_post()).0, status::OK);
    let got_pers = recv_reminder_event(&mut pers_shelf_rem).expect("personal reminder delivers in Tier 2");
    assert_eq!(got_pers.title, "Standup");

    // Work app POST (even if allowlisted in Tier 2) must NOT break through while persona=work is in DND.
    assert_eq!(
        gm_lease(
            &mut mod_conn,
            10,
            "alice",
            8_000,
            vec![
                proto::Tier2Entry { app_id: "org.atrium.calendar".into(), chime_only: false },
                proto::Tier2Entry { app_id: "org.atrium.mail".into(), chime_only: false },
            ],
        ),
        (status::OK, 10)
    );
    let (st, _) = rpc(&mut work_mail, op::POST, &proto::encode_post(proto::urgency::HIGH, "Work Alert", "during dnd"));
    assert_eq!(st, status::OK);
    assert_eq!(next_event_timeout(&mut work_shelf_sub, Duration::from_millis(120)), None);

    // 3. After Game Mode releases, persona=work DND STILL holds in PRAECO_QUIET_POLICY.
    assert_eq!(gm_release(&mut mod_conn, 10, "alice"), (status::OK, 10));
    assert_eq!(rpc(&mut work_cal, op::POST_REMINDER_DETAIL, &rem_post()).0, status::QUIET);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn game_mode_cleans_up_on_socket_eof_and_ttl_expiry() {
    const MODERAMEN: u32 = 65_059;
    const ALICE_SHELF: u32 = 900;

    let resolve = |uid: u32| match uid {
        MAIL => Some(("alice".into(), "org.atrium.mail".into())),
        ALICE_SHELF => Some(("alice".into(), "org.atrium.forum-shelf".into())),
        _ => None,
    };
    let s = Shared::new(Box::new(resolve), vec![ALICE_SHELF]);
    s.set_moderamen_uid(Some(MODERAMEN));

    let mut shelf = conn(&s, ALICE_SHELF);
    assert_eq!(rpc(&mut shelf, op::SUBSCRIBE, &[]).0, status::OK);

    // 1. Socket EOF cleanup: dropping moderamend's socket immediately releases hold and flushes summary.
    let mut mod_conn = conn(&s, MODERAMEN);
    assert_eq!(gm_lease(&mut mod_conn, 21, "alice", 8_000, vec![]), (status::OK, 21));
    let mut mail = conn(&s, MAIL);
    assert_eq!(rpc(&mut mail, op::POST, &proto::encode_post(proto::urgency::NORMAL, "EOF Test", "held")).0, status::OK);
    assert_eq!(next_event_timeout(&mut shelf, Duration::from_millis(100)), None);

    drop(mod_conn);
    match next_event_timeout(&mut shelf, Duration::from_secs(2)) {
        Some(Event::Posted(sum)) => assert!(sum.body.contains("EOF Test"), "got {:?}", sum.body),
        other => panic!("expected EOF flush summary, got {other:?}"),
    }
    assert!(!s.has_active_game_mode("alice", std::time::Instant::now()));

    // 2. TTL expiry (SIGSTOP fail-closed): deterministic sweep_expired after clamped 5-10s TTL flushes summary.
    let t0 = std::time::Instant::now();
    // Requested 500ms is clamped up to GAME_MODE_MIN_TTL_MS (5000ms), requested 999s clamped to 10000ms.
    assert_eq!(
        s.game_mode_lease(
            MODERAMEN,
            99,
            proto::GameModeLeaseReq {
                lease_id: 22,
                owner: "alice".into(),
                ttl_ms: 500,
                tier2_allow: vec![],
            },
            t0,
        ),
        (status::OK, 22)
    );
    assert_eq!(
        s.post(MAIL, &proto::encode_post(proto::urgency::NORMAL, "TTL Test", "held"), t0 + Duration::from_secs(1)).0,
        status::OK
    );
    // At +4s (below 5s minimum clamp), still active!
    s.sweep_expired(t0 + Duration::from_secs(4));
    assert!(s.has_active_game_mode("alice", t0 + Duration::from_secs(4)));
    assert_eq!(next_event_timeout(&mut shelf, Duration::from_millis(80)), None);

    // At +5s, TTL expires and flushes summary!
    s.sweep_expired(t0 + Duration::from_millis(proto::GAME_MODE_MIN_TTL_MS));
    assert!(!s.has_active_game_mode("alice", t0 + Duration::from_millis(proto::GAME_MODE_MIN_TTL_MS)));
    match next_event_timeout(&mut shelf, Duration::from_secs(2)) {
        Some(Event::Posted(sum)) => assert!(sum.body.contains("TTL Test"), "got {:?}", sum.body),
        other => panic!("expected TTL flush summary, got {other:?}"),
    }
}
