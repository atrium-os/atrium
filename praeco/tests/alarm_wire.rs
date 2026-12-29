//! The alarm socket (clock.md §5): posters named by their uid, answers
//! only on the posting connection, the shelf's cards and acts.

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aqueduct::Connection;
use praeco::alarm_desk::{serve, Ctx, Desk, Slots, PER_POSTER, PER_SURFACE, POSTERS};
use praeco::alarms::*;
use praeco::proto::{op, status, CLASS};
use praeco::server::ShelfOf;

const T: u64 = 1_766_400_000_000;
const CLOCK: u32 = 3001;
const OTHER: u32 = 3002;
const SHELF: u32 = 500;
/// Ravi's own shelf, his session's.
const RAVIS: u32 = 501;
const PRESS: [u8; 16] = [0x5e; 16];
const LOCK: u32 = 600;

struct World {
    desk: Arc<Desk>,
    now: Arc<AtomicU64>,
    seat: Arc<std::sync::Mutex<String>>,
    locked: Arc<std::sync::atomic::AtomicBool>,
}

impl World {
    fn new() -> Self {
        World { desk: Arc::new(Desk::default()), now: Arc::new(AtomicU64::new(T)), seat: Arc::new(std::sync::Mutex::new("mina".into())), locked: Arc::new(std::sync::atomic::AtomicBool::new(false)) }
    }
    fn connect(&self, uid: u32) -> Connection {
        let (a, b) = UnixStream::pair().unwrap();
        let (desk, now, seat, locked) = (self.desk.clone(), self.now.clone(), self.seat.clone(), self.locked.clone());
        std::thread::spawn(move || {
            let poster = |u: u32| match u {
                CLOCK => Some(Poster { owner: "mina".into(), app: "org.atrium.clock".into(), persona: "personal".into() }),
                OTHER => Some(Poster { owner: "ravi".into(), app: "org.atrium.clock".into(), persona: "personal".into() }),
                _ => None,
            };
            let on_seat = |o: &str| *seat.lock().unwrap() == o;
            let clock = || now.load(Ordering::SeqCst);
            let ctx = Ctx { desk: &desk, shelf: &|u| (u == SHELF).then_some(ShelfOf::Everyone).or_else(|| (u == RAVIS).then(|| ShelfOf::Person("ravi".into()))), poster: &poster, on_seat: &on_seat, now: &clock, pressed: &|press, by| press == PRESS && (by == SHELF || by == RAVIS), lock_surface: &|u| u == LOCK, locked: &|o: &str| o == "mina" && locked.load(Ordering::SeqCst) };
            let _ = serve(Connection::wrap(b).unwrap(), uid, &ctx);
        });
        Connection::wrap(a).unwrap()
    }
    fn tick(&self) {
        let seat = self.seat.lock().unwrap().clone();
        self.desk.tick(self.now.load(Ordering::SeqCst), &|o| o == seat);
    }
}

fn post(id: u32) -> Vec<u8> {
    postcard::to_stdvec(&AlarmPost { id, due_ms: T, label: "wake".into(), snooze_secs: 600 }).unwrap()
}

fn ask(c: &mut Connection, o: u16, body: &[u8]) -> (u8, u64) {
    c.send_message(CLASS, o, 0, body).unwrap();
    let m = c.recv_message().unwrap();
    assert_eq!(m.op, o);
    (m.payload[0], u64::from_le_bytes(m.payload[1..9].try_into().unwrap()))
}

fn answer(c: &mut Connection) -> Option<AlarmAnswer> {
    let m = c.recv_message_or_timeout(Duration::from_millis(400)).unwrap()?;
    assert_eq!(m.op, op::ALARM_ANSWER);
    Some(postcard::from_bytes(&m.payload).unwrap())
}

fn act(w: &World, token: u64, snooze: bool) -> u8 {
    let mut s = w.connect(SHELF);
    ask(&mut s, op::ALARM_ACT, &postcard::to_stdvec(&Act { token, snooze, press: PRESS }).unwrap()).0
}

#[test]
fn answers_go_only_to_the_posting_connection() {
    let w = World::new();
    let mut first = w.connect(CLOCK);
    let mut second = w.connect(CLOCK);
    let (st, tok) = ask(&mut first, op::POST_ALARM, &post(1));
    assert_eq!(st, status::OK);
    let (st2, tok2) = ask(&mut second, op::POST_ALARM, &post(2));
    assert_eq!(st2, status::OK);
    assert_ne!(tok, tok2);
    w.tick();
    assert_eq!(act(&w, tok, true), status::OK);
    assert_eq!(answer(&mut first).unwrap().answer, Answer::Snooze { secs: 600 });
    assert!(answer(&mut second).is_none(), "the same app's other connection hears nothing of it");
    // Praeco brings the snoozed alarm back itself; no second post.
    w.now.store(T + 600_000, Ordering::SeqCst);
    w.tick();
    assert_eq!(act(&w, tok, false), status::OK);
    assert_eq!(answer(&mut first).unwrap().answer, Answer::Stop);
    assert_eq!(act(&w, tok, false), status::NOT_YOURS, "a stopped alarm takes no more acts");
}

#[test]
fn refusals_before_and_after_decoding() {
    let w = World::new();
    let mut c = w.connect(CLOCK);
    let mut big = post(1);
    big.resize(POST_MAX + 1, 0);
    assert_eq!(ask(&mut c, op::POST_ALARM, &big).0, status::MALFORMED, "too long, not decoded");
    assert_eq!(ask(&mut c, op::POST_ALARM, &[0xff; 3]).0, status::MALFORMED);
    assert_eq!(ask(&mut c, op::ACT, &post(1)).0, status::MALFORMED, "only POST_ALARM here");
    let mut stranger = w.connect(4242);
    assert_eq!(ask(&mut stranger, op::POST_ALARM, &post(1)).0, status::NOT_AN_APP);
    let mut ravi = w.connect(OTHER);
    assert_eq!(ask(&mut ravi, op::POST_ALARM, &post(1)).0, status::NOT_ALLOWED, "not on the seat");
    // A poster can't act on cards.
    assert_eq!(ask(&mut c, op::ALARM_ACT, &postcard::to_stdvec(&Act { token: 1, snooze: false, press: PRESS }).unwrap()).0, status::MALFORMED);
}

#[test]
fn seat_change_and_ring_time_end_as_missed() {
    let w = World::new();
    let mut c = w.connect(CLOCK);
    assert_eq!(ask(&mut c, op::POST_ALARM, &post(1)).0, status::OK);
    *w.seat.lock().unwrap() = "ravi".into();
    w.tick();
    assert_eq!(answer(&mut c).unwrap().answer, Answer::Missed);
    *w.seat.lock().unwrap() = "mina".into();
    let mut c2 = w.connect(CLOCK);
    assert_eq!(ask(&mut c2, op::POST_ALARM, &post(2)).0, status::OK);
    w.tick();
    w.now.store(T + RING_FOR, Ordering::SeqCst);
    w.tick();
    assert_eq!(answer(&mut c2).unwrap().answer, Answer::Missed);
}

#[test]
fn the_shelf_hears_the_cards() {
    let w = World::new();
    let mut s = w.connect(SHELF);
    assert_eq!(ask(&mut s, op::ALARM_LISTEN, &[]).0, status::OK);
    let first: Vec<Card> = postcard::from_bytes(&s.recv_message().unwrap().payload).unwrap();
    assert!(first.is_empty());
    let mut c = w.connect(CLOCK);
    let (_, tok) = ask(&mut c, op::POST_ALARM, &post(1));
    let cards: Vec<Card> = postcard::from_bytes(&s.recv_message().unwrap().payload).unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!((cards[0].token, cards[0].sounding, cards[0].can_snooze), (tok, true, true));
    assert_eq!(cards[0].app, "org.atrium.clock");
    // No press, no answer: the alarm keeps ringing.
    let mut s2 = w.connect(SHELF);
    let unpressed = postcard::to_stdvec(&Act { token: tok, snooze: false, press: [1; 16] }).unwrap();
    assert_eq!(ask(&mut s2, op::ALARM_ACT, &unpressed).0, status::NO_PRESS);
    assert!(answer(&mut c).is_none());
    assert_eq!(act(&w, tok, false), status::OK);
    assert_eq!(answer(&mut c).unwrap().answer, Answer::Stop);
}

#[test]
fn a_persons_own_shelf_has_nothing_to_do_with_anothers_alarm() {
    let w = World::new();
    let mut theirs = w.connect(RAVIS);
    assert_eq!(ask(&mut theirs, op::ALARM_LISTEN, &[]).0, status::OK);
    let first: Vec<Card> = postcard::from_bytes(&theirs.recv_message().unwrap().payload).unwrap();
    assert!(first.is_empty());
    let mut c = w.connect(CLOCK);
    let (_, tok) = ask(&mut c, op::POST_ALARM, &post(1));
    let mut s = w.connect(RAVIS);
    let stop = postcard::to_stdvec(&Act { token: tok, snooze: false, press: PRESS }).unwrap();
    assert_eq!(ask(&mut s, op::ALARM_ACT, &stop).0, status::NOT_YOURS);
    assert_eq!(ask(&mut s, op::ALARM_UNHEARD, &tok.to_le_bytes()).0, status::NOT_YOURS);
    assert!(answer(&mut c).is_none(), "it keeps ringing for mina");
    assert!(theirs.recv_message_or_timeout(Duration::from_millis(1200)).unwrap().is_none(), "ravi's shelf shows no card");
    assert_eq!(act(&w, tok, false), status::OK);
}

#[test]
fn the_client_posts_and_hears_its_answer() {
    let w = World::new();
    let dir = std::env::temp_dir().join(format!("praeco-alarm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (desk, now) = (w.desk.clone(), w.now.clone());
    std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let poster = |_| Some(Poster { owner: "mina".into(), app: "org.atrium.clock".into(), persona: "personal".into() });
        let clock = || now.load(Ordering::SeqCst);
        let ctx = Ctx { desk: &desk, shelf: &|_| None, poster: &poster, on_seat: &|_| true, now: &clock, pressed: &|_, _| false, lock_surface: &|_| false, locked: &|_| false };
        let _ = serve(Connection::wrap(s).unwrap(), CLOCK, &ctx);
    });
    let mut r = praeco::client::post_alarm(&path, &AlarmPost { id: 7, due_ms: T, label: "tea".into(), snooze_secs: 300 }).unwrap();
    w.tick();
    assert_eq!(act(&w, r.token, false), status::OK);
    let a = r.answer(Duration::from_secs(2)).unwrap().unwrap();
    assert_eq!((a.id, a.answer), (7, Answer::Stop));
    assert_eq!(praeco::client::post_alarm(&dir.join("none.sock"), &AlarmPost { id: 7, due_ms: T, label: String::new(), snooze_secs: 300 }).err(), Some(praeco::client::AlarmRefused::NoSocket));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_lock_screen_sees_no_label_and_answers_only_while_locked() {
    let w = World::new();
    let mut c = w.connect(CLOCK);
    let (_, tok) = ask(&mut c, op::POST_ALARM, &post(1));
    w.tick();
    let mut l = w.connect(LOCK);
    let no_press = postcard::to_stdvec(&Act { token: tok, snooze: false, press: [0; 16] }).unwrap();
    assert_eq!(ask(&mut l, op::ALARM_ACT, &no_press).0, status::NO_PRESS, "unlocked: not the lock screen's to answer");
    w.locked.store(true, Ordering::SeqCst);
    let mut listen = w.connect(LOCK);
    assert_eq!(ask(&mut listen, op::ALARM_LISTEN, &[]).0, status::OK);
    let cards: Vec<Card> = postcard::from_bytes(&listen.recv_message().unwrap().payload).unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!((cards[0].token, cards[0].label.as_str()), (tok, ""), "the label stays hidden");
    assert_eq!(ask(&mut l, op::ALARM_ACT, &no_press).0, status::OK);
    assert_eq!(answer(&mut c).unwrap().answer, Answer::Stop);
}

#[test]
fn one_poster_cannot_crowd_out_the_others_or_the_shelf() {
    let slots = Slots::default();
    let mine: Vec<_> = (0..PER_POSTER).map(|_| slots.take(CLOCK, false).unwrap()).collect();
    assert!(slots.take(CLOCK, false).is_none(), "a poster's own cap");
    assert!(slots.take(OTHER, false).is_some(), "another poster still gets in");
    let others: Vec<_> = (1..=POSTERS as u32).filter_map(|u| slots.take(10_000 + u, false)).collect();
    assert_eq!(mine.len() + others.len(), POSTERS, "all posters together are capped");
    let shelf: Vec<_> = (0..PER_SURFACE).map(|_| slots.take(SHELF, true).unwrap()).collect();
    assert!(slots.take(SHELF, true).is_none(), "a surface has its own cap");
    drop(mine);
    assert!(slots.take(CLOCK, false).is_some(), "places come back when connections end");
    drop(shelf);
}

#[test]
fn a_locked_seat_hides_the_label_from_the_shelf_too() {
    let w = World::new();
    let mut s = w.connect(SHELF);
    assert_eq!(ask(&mut s, op::ALARM_LISTEN, &[]).0, status::OK);
    let _: Vec<Card> = postcard::from_bytes(&s.recv_message().unwrap().payload).unwrap();
    let mut c = w.connect(CLOCK);
    ask(&mut c, op::POST_ALARM, &post(1));
    let cards: Vec<Card> = postcard::from_bytes(&s.recv_message().unwrap().payload).unwrap();
    assert_eq!(cards[0].label, "wake");
    w.locked.store(true, Ordering::SeqCst);
    let cards: Vec<Card> = postcard::from_bytes(&s.recv_message().unwrap().payload).unwrap();
    assert_eq!((cards.len(), cards[0].label.as_str()), (1, ""), "still sent (the shelf sounds it), no label");
    // Another person's alarm never reaches this seat's surfaces.
    *w.seat.lock().unwrap() = "ravi".into();
    let cards: Vec<Card> = postcard::from_bytes(&s.recv_message().unwrap().payload).unwrap();
    assert!(cards.is_empty());
}

#[test]
fn an_unheard_alarm_is_told_to_its_poster_once_and_rings_on() {
    let w = World::new();
    let mut c = w.connect(CLOCK);
    let (_, tok) = ask(&mut c, op::POST_ALARM, &post(1));
    w.tick();
    let mut s = w.connect(SHELF);
    assert_eq!(ask(&mut s, op::ALARM_UNHEARD, &tok.to_le_bytes()).0, status::OK);
    assert_eq!(answer(&mut c).unwrap().answer, Answer::Unheard);
    assert_eq!(ask(&mut s, op::ALARM_UNHEARD, &tok.to_le_bytes()).0, status::OK);
    assert!(answer(&mut c).is_none(), "once");
    assert_eq!(ask(&mut s, op::ALARM_UNHEARD, &[1, 2]).0, status::MALFORMED);
    assert_eq!(ask(&mut s, op::ALARM_UNHEARD, &999u64.to_le_bytes()).0, status::NOT_YOURS);
    let mut lock = w.connect(LOCK);
    assert_eq!(ask(&mut lock, op::ALARM_UNHEARD, &tok.to_le_bytes()).0, status::MALFORMED, "the shelf's to say");
    // It goes on ringing until answered.
    assert_eq!(act(&w, tok, false), status::OK);
    assert_eq!(answer(&mut c).unwrap().answer, Answer::Stop);
}
