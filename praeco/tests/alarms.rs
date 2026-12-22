//! Praeco's alarm rules (clock.md §5): each refusal, the queue, answers.

use praeco::alarms::*;

const T: u64 = 1_766_400_000_000;

fn me() -> Poster {
    Poster { owner: "mina".into(), app: "org.atrium.clock".into(), persona: "personal".into() }
}
fn post(id: u32, due: u64) -> AlarmPost {
    AlarmPost { id, due_ms: due, label: "wake\u{202e} up\x1b".into(), snooze_secs: 600 }
}

#[test]
fn only_alarms_due_now() {
    let mut a = Alarms::default();
    assert_eq!(a.admit(&me(), &post(1, T + NEAR + 1), T), Err(Refused::NotNow), "not queued ahead");
    assert_eq!(a.admit(&me(), &post(1, T - NEAR - 1), T), Err(Refused::NotNow), "not stale");
    assert!(a.admit(&me(), &post(1, T + NEAR), T).is_ok());
    let mut bad = post(2, T);
    bad.snooze_secs = 5;
    assert_eq!(a.admit(&me(), &bad, T), Err(Refused::Malformed));
}

#[test]
fn one_ring_per_alarm_and_bounded_rates() {
    let mut a = Alarms::default();
    a.admit(&me(), &post(1, T), T).unwrap();
    assert_eq!(a.admit(&me(), &post(1, T), T + 1), Err(Refused::Again));
    for i in 2..=PENDING as u32 {
        a.admit(&me(), &post(i, T), T).unwrap();
    }
    assert_eq!(a.admit(&me(), &post(99, T), T), Err(Refused::Full));
    // Answer them all; then the hour's count stops more.
    for _ in 0..PENDING {
        let tok = a.sounding(T).0.unwrap().token;
        a.act(tok, false).unwrap();
    }
    a.admit(&me(), &post(10, T), T).unwrap();
    a.admit(&me(), &post(11, T), T).unwrap();
    assert_eq!(a.admit(&me(), &post(12, T), T), Err(Refused::TooOften));
    // Another poster isn't counted with this one.
    let other = Poster { app: "org.example.timer".into(), ..me() };
    assert!(a.admit(&other, &post(12, T), T).is_ok());
    // An hour on, room again.
    let later = T + 3_600_000;
    for _ in 0..a.waiting() {
        let tok = a.sounding(later).0.unwrap().token;
        a.act(tok, false);
    }
    assert!(a.admit(&me(), &post(13, later), later).is_ok());
}

#[test]
fn one_sounds_at_a_time_and_answers_go_back() {
    let mut a = Alarms::default();
    let first = a.admit(&me(), &post(1, T), T).unwrap();
    let second = a.admit(&me(), &post(2, T), T).unwrap();
    let (s, _) = a.sounding(T);
    let s = s.unwrap();
    assert_eq!((s.token, s.label.as_str()), (first, "wake up"));
    assert!(a.act(second, false).is_none(), "only the one sounding can be answered");
    let (who, ans) = a.act(first, true).unwrap();
    assert_eq!((who, ans), (me(), AlarmAnswer { id: 1, due_ms: T, answer: Answer::Snooze { secs: 600 } }));
    assert_eq!(a.sounding(T + 5).0.unwrap().token, second);
    // Unanswered for ten minutes: missed, and the next sounds.
    let (_, missed) = a.sounding(T + 5 + RING_FOR);
    assert_eq!(missed, vec![(me(), AlarmAnswer { id: 2, due_ms: T, answer: Answer::Missed })]);
    assert_eq!(a.waiting(), 0);
}

#[test]
fn another_seat_takes_its_alarms_back_as_missed() {
    let mut a = Alarms::default();
    a.admit(&me(), &post(1, T), T).unwrap();
    let theirs = Poster { owner: "ravi".into(), ..me() };
    a.admit(&theirs, &post(1, T), T).unwrap();
    let gone = a.drop_where(|p| p.owner == "ravi");
    assert_eq!(gone, vec![(me(), AlarmAnswer { id: 1, due_ms: T, answer: Answer::Missed })]);
    assert_eq!(a.sounding(T).0.unwrap().poster, theirs);
}
