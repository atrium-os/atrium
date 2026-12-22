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
fn one_post_per_alarm_and_bounded_rates() {
    let mut a = Alarms::default();
    a.admit(&me(), &post(1, T), T).unwrap();
    assert_eq!(a.admit(&me(), &post(1, T), T + 1), Err(Refused::Again));
    for i in 2..=PENDING as u32 {
        a.admit(&me(), &post(i, T), T).unwrap();
    }
    assert_eq!(a.admit(&me(), &post(99, T), T), Err(Refused::Full));
    for _ in 0..PENDING {
        a.step(T);
        let tok = a.sounding().unwrap().token;
        a.act(tok, false, T).unwrap();
    }
    a.admit(&me(), &post(10, T), T).unwrap();
    a.admit(&me(), &post(11, T), T).unwrap();
    assert_eq!(a.admit(&me(), &post(12, T), T), Err(Refused::TooOften));
    let other = Poster { app: "org.example.timer".into(), ..me() };
    assert!(a.admit(&other, &post(12, T), T).is_ok(), "counted per poster");
}

#[test]
fn praeco_owns_the_snooze_and_it_costs_no_post() {
    let mut a = Alarms::default();
    let tok = a.admit(&me(), &post(1, T), T).unwrap();
    let mut now = T;
    for n in 0..SNOOZES {
        a.step(now);
        assert_eq!(a.sounding().map(|p| p.token), Some(tok), "snooze {n}");
        let (_, ans) = a.act(tok, true, now).unwrap();
        assert_eq!(ans.answer, Answer::Snooze { secs: 600 });
        a.step(now + 1);
        assert!(a.sounding().is_none() && a.cards(now + 1).count() == 0, "quiet until the snooze ends");
        now += 600_000;
    }
    // Twelve snoozes took no fresh post, and a snoozed alarm isn't one
    // of the four pending.
    for i in 2..=PENDING as u32 + 1 {
        a.admit(&me(), &post(i, now), now).unwrap();
    }
    a.step(now);
    assert!(!a.cards(now).find(|p| p.token == tok).unwrap().can_snooze());
    assert!(a.act(tok, true, now).is_none(), "past the snoozes, Snooze does nothing");
    assert!(a.cards(now).any(|p| p.token == tok), "and it keeps ringing until Stop");
    assert_eq!(a.act(tok, false, now).unwrap().1.answer, Answer::Stop);
}

#[test]
fn posters_take_turns() {
    let mut a = Alarms::default();
    let nuisance = Poster { app: "org.example.nag".into(), ..me() };
    for i in 1..=PENDING as u32 {
        a.admit(&nuisance, &post(i, T), T).unwrap();
    }
    a.step(T);
    assert_eq!(a.sounding().unwrap().poster, nuisance);
    let mine = a.admit(&me(), &post(1, T + 1000), T + 1000).unwrap();
    a.step(T + 30_000);
    assert_eq!(a.sounding().unwrap().poster, nuisance, "its turn isn't over");
    a.step(T + TURN);
    assert_eq!(a.sounding().unwrap().token, mine, "within a minute, mine sounds");
    assert_eq!(a.cards(T + TURN).count(), PENDING + 1, "the rest are silent cards");
    // A silent card can be answered.
    let silent = a.cards(T + TURN).find(|p| p.poster == nuisance).unwrap().token;
    assert!(a.act(silent, false, T + TURN).is_some());
}

#[test]
fn unanswered_alarms_end_as_missed() {
    let mut a = Alarms::default();
    a.admit(&me(), &post(1, T), T).unwrap();
    a.step(T);
    let missed = a.step(T + RING_FOR);
    assert_eq!(missed, vec![(1, me(), AlarmAnswer { id: 1, due_ms: T, answer: Answer::Missed })]);
    assert_eq!(a.waiting(), 0);
}

#[test]
fn another_seat_takes_its_alarms_back_as_missed() {
    let mut a = Alarms::default();
    a.admit(&me(), &post(1, T), T).unwrap();
    let theirs = Poster { owner: "ravi".into(), ..me() };
    a.admit(&theirs, &post(1, T), T).unwrap();
    let gone = a.drop_where(|p| p.owner == "ravi");
    assert_eq!(gone, vec![(1, me(), AlarmAnswer { id: 1, due_ms: T, answer: Answer::Missed })]);
    a.step(T);
    assert_eq!(a.sounding().unwrap().poster, theirs);
}
