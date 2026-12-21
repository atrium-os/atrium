//! Who may see what apps use and quit them (docs/spec/system-monitor.md
//! §3): the rules portcullisd's `Usage` and `QuitApp` keep, without the
//! kernel, so they are tested here.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use portcullis_peer::AppRegistry;

/// System Monitor's app id.
pub const MONITOR: &str = "org.atrium.monitor";
/// forum-wm's session component id.
pub const FORUM_WM: &str = crate::pictures::FORUM_WM;
/// A workspace's registry id starts with this (`/` is in no app id).
pub const WORKSPACE_PREFIX: &str = "workspace/";
/// The most instances in one answer.
pub const MAX_INSTANCES: usize = 256;
/// Quits a workspace or the person's shell may make in a minute.
pub const QUITS_PER_MINUTE: usize = 4;
/// A coarse caller's step for disk and network bytes.
pub const COARSE_BYTES: u64 = 64 << 10;
/// How often a coarse caller gets a new answer.
pub const COARSE_EVERY: Duration = Duration::from_secs(1);
/// How often Monitor or forum-wm may ask.
pub const FULL_EVERY: Duration = Duration::from_millis(250);

/// Who is asking, and so what they see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Viewer {
    /// Monitor or forum-wm: every persona of the session, exact counters.
    System { owner: String },
    /// A workspace, or the person's own shell: untrusted code of the
    /// person's, so only its own persona, coarse counters, and no quitting
    /// of an app with a window. `persona` `None` is Personal.
    Own { owner: String, persona: Option<String> },
}

impl Viewer {
    pub fn owner(&self) -> &str {
        match self {
            Viewer::System { owner } | Viewer::Own { owner, .. } => owner,
        }
    }
}

/// The viewer for peer `uid`, or why not. `monitor_installed` says
/// whether the installer put Monitor there (its id alone is no proof);
/// `person` is the owner when `uid` is a person's own login uid and in no
/// registry entry.
pub fn viewer(r: &AppRegistry, uid: u32, monitor_installed: &dyn Fn() -> bool, person: Option<&str>) -> Result<Viewer, String> {
    let denied = || "cap.usage.denied: only System Monitor, Forum, a workspace or your own shell see what apps use".to_string();
    match r.resolve(uid) {
        Some((owner, app)) if r.is_session(uid) => {
            if app == FORUM_WM {
                Ok(Viewer::System { owner: owner.into() })
            } else {
                Err(denied())
            }
        }
        Some((owner, app)) if app == MONITOR => {
            if monitor_installed() {
                Ok(Viewer::System { owner: owner.into() })
            } else {
                Err(denied())
            }
        }
        Some((owner, app)) if app.starts_with(WORKSPACE_PREFIX) => {
            Ok(Viewer::Own { owner: owner.into(), persona: r.persona(uid).flatten().map(String::from) })
        }
        // An app, or an app's console (which runs as the app's uid): never.
        Some(_) => Err(denied()),
        None => match person {
            Some(p) => Ok(Viewer::Own { owner: p.into(), persona: None }),
            None => Err(denied()),
        },
    }
}

/// One running app instance, as portcullisd finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub uid: u32,
    pub app_id: String,
    pub persona: Option<String>,
    pub counters: Counters,
    /// Its manifest asks for a display: it may have a window.
    pub windowed: bool,
}

/// What an instance uses. `None` where the system can't say, never 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    pub cpu_ns: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub swap_bytes: Option<u64>,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    pub net_rx: Option<u64>,
    pub net_tx: Option<u64>,
}

impl Counters {
    /// As a coarse caller sees them: CPU in whole hundredths of a second,
    /// memory in whole MiB, disk and network in [`COARSE_BYTES`] steps.
    pub fn coarse(self) -> Counters {
        let step = |v: Option<u64>, s: u64| v.map(|v| v / s * s);
        Counters {
            cpu_ns: step(self.cpu_ns, 10_000_000),
            memory_bytes: step(self.memory_bytes, 1 << 20),
            swap_bytes: step(self.swap_bytes, 1 << 20),
            read_bytes: step(self.read_bytes, COARSE_BYTES),
            write_bytes: step(self.write_bytes, COARSE_BYTES),
            net_rx: step(self.net_rx, COARSE_BYTES),
            net_tx: step(self.net_tx, COARSE_BYTES),
        }
    }
}

/// The instances `v` may see, from those of the session's owner: its own
/// persona's for a coarse caller, coarsened; at most [`MAX_INSTANCES`],
/// and whether more were cut.
pub fn visible(v: &Viewer, all: Vec<Found>) -> (Vec<Found>, bool) {
    let mut out: Vec<Found> = all
        .into_iter()
        .filter(|f| match v {
            Viewer::System { .. } => true,
            Viewer::Own { persona, .. } => f.persona == *persona,
        })
        .map(|mut f| {
            if matches!(v, Viewer::Own { .. }) {
                f.counters = f.counters.coarse();
            }
            f
        })
        .collect();
    out.sort_by(|a, b| (a.persona.as_deref(), a.app_id.as_str(), a.uid).cmp(&(b.persona.as_deref(), b.app_id.as_str(), b.uid)));
    let cut = out.len() > MAX_INSTANCES;
    out.truncate(MAX_INSTANCES);
    (out, cut)
}

/// One process from the kernel's process list (`kern.proc.proc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub uid: u32,
    pub pid: u32,
    pub jid: i32,
    /// When it started, µs since the epoch.
    pub start_us: u64,
    /// CPU time used, µs.
    pub runtime_us: u64,
    pub rss_bytes: u64,
}

/// One instance's processes: every process of an app uid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ps {
    /// The process that started first, and when: with the uid and app id,
    /// what the instance's id is keyed by.
    pub oldest_pid: u32,
    pub start_us: u64,
    /// The jail the oldest process is in: the one Quit signals.
    pub jid: i32,
    pub running_secs: u64,
    pub cpu_ns: Option<u64>,
    pub memory_bytes: Option<u64>,
}

/// The processes of one snapshot grouped by uid, `now_us` since the epoch.
/// A sum that overflows is unknown, not wrapped.
pub fn group(procs: &[Proc], now_us: u64) -> HashMap<u32, Ps> {
    let mut out: HashMap<u32, Ps> = HashMap::new();
    for p in procs {
        let e = out.entry(p.uid).or_insert(Ps { oldest_pid: p.pid, start_us: p.start_us, jid: p.jid, running_secs: 0, cpu_ns: Some(0), memory_bytes: Some(0) });
        if (p.start_us, p.pid) < (e.start_us, e.oldest_pid) {
            (e.oldest_pid, e.start_us, e.jid) = (p.pid, p.start_us, p.jid);
        }
        e.cpu_ns = e.cpu_ns.and_then(|c| c.checked_add(p.runtime_us.checked_mul(1000)?));
        e.memory_bytes = e.memory_bytes.and_then(|m| m.checked_add(p.rss_bytes));
    }
    for e in out.values_mut() {
        e.running_secs = now_us.saturating_sub(e.start_us) / 1_000_000;
    }
    out
}

/// What an instance id stands for: the uid, the app on it, and its oldest
/// process with that process's start. A pid and a uid can both be reused;
/// all four together are not, short of a clock that goes back.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Instance {
    pub uid: u32,
    pub app_id: String,
    pub pid: u32,
    pub start_us: u64,
}

/// Random ids for instances, so an id from a log or an old answer can't
/// name a new instance: one per [`Instance`], made the first time it is
/// listed.
#[derive(Debug, Default)]
pub struct InstanceIds {
    ids: HashMap<Instance, [u8; 16]>,
    by_id: HashMap<[u8; 16], Instance>,
}

impl InstanceIds {
    pub fn id(&mut self, i: Instance, fresh: &mut dyn FnMut() -> [u8; 16]) -> [u8; 16] {
        if let Some(id) = self.ids.get(&i) {
            return *id;
        }
        let mut id = fresh();
        while self.by_id.contains_key(&id) {
            id = fresh();
        }
        // An older instance on this uid has ended.
        self.ids.retain(|old, old_id| {
            let keep = old.uid != i.uid;
            if !keep {
                self.by_id.remove(old_id);
            }
            keep
        });
        self.ids.insert(i.clone(), id);
        self.by_id.insert(id, i);
        id
    }

    /// The instance `id` names, if it still names one.
    pub fn named(&self, id: &[u8; 16]) -> Option<&Instance> {
        self.by_id.get(id)
    }

    /// Forget instances whose uid isn't in `live`.
    pub fn keep_only(&mut self, live: &dyn Fn(u32) -> bool) {
        self.by_id.retain(|_, i| live(i.uid));
        self.ids.retain(|i, _| live(i.uid));
    }
}

/// May `v` quit `f` (`force`: SIGKILL)? A coarse caller only its own
/// persona's, and only one with no window: an app with one may hold
/// unsaved work, which the person quits from Monitor's window.
pub fn may_quit(v: &Viewer, f: &Found, force: bool) -> Result<(), String> {
    match v {
        Viewer::System { .. } => Ok(()),
        Viewer::Own { persona, .. } if f.persona != *persona => Err("no such app".into()),
        Viewer::Own { .. } if f.windowed => Err("it has a window: quit it there, or from System Monitor".into()),
        Viewer::Own { .. } if force => Err("force quit only from System Monitor".into()),
        Viewer::Own { .. } => Ok(()),
    }
}

/// Quits per caller in the last minute.
#[derive(Debug, Default)]
pub struct QuitBudget {
    used: HashMap<u32, Vec<Instant>>,
}

impl QuitBudget {
    pub fn spend(&mut self, uid: u32, now: Instant) -> Result<(), String> {
        let v = self.used.entry(uid).or_default();
        v.retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(60));
        if v.len() >= QUITS_PER_MINUTE {
            return Err(format!("at most {QUITS_PER_MINUTE} quits a minute"));
        }
        v.push(now);
        Ok(())
    }
}

/// When each caller may have a new answer.
#[derive(Debug, Default)]
pub struct Pace {
    last: HashMap<u32, Instant>,
}

impl Pace {
    /// Whether `uid` (`v`) may have a fresh answer at `now`; a coarse
    /// caller asking sooner gets its last one again, so how often it asks
    /// tells it nothing more.
    pub fn fresh(&mut self, uid: u32, v: &Viewer, now: Instant) -> bool {
        let gap = match v {
            Viewer::System { .. } => FULL_EVERY,
            Viewer::Own { .. } => COARSE_EVERY,
        };
        match self.last.get(&uid) {
            Some(t) if now.saturating_duration_since(*t) < gap => false,
            _ => {
                self.last.insert(uid, now);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg() -> AppRegistry {
        AppRegistry::parse(
            "50001 alice org.atrium.forum-wm session\n\
             50002 alice org.atrium.monitor\n\
             50003 alice workspace/scratch\n\
             50004 alice workspace/job persona=work\n\
             50005 alice org.example.mail persona=work\n\
             50006 alice org.atrium.forum-bar session\n\
             50007 bob org.atrium.forum-wm session\n",
        )
    }

    fn found(uid: u32, app: &str, persona: Option<&str>, windowed: bool) -> Found {
        Found { uid, app_id: app.into(), persona: persona.map(String::from), counters: Counters::default(), windowed }
    }

    #[test]
    fn who_sees_what() {
        let r = reg();
        let yes = || true;
        assert_eq!(viewer(&r, 50001, &yes, None), Ok(Viewer::System { owner: "alice".into() }));
        assert_eq!(viewer(&r, 50002, &yes, None), Ok(Viewer::System { owner: "alice".into() }));
        assert!(viewer(&r, 50002, &|| false, None).is_err(), "a Monitor the installer didn't put there");
        assert_eq!(viewer(&r, 50003, &yes, None), Ok(Viewer::Own { owner: "alice".into(), persona: None }));
        assert_eq!(viewer(&r, 50004, &yes, None), Ok(Viewer::Own { owner: "alice".into(), persona: Some("work".into()) }));
        assert!(viewer(&r, 50005, &yes, None).is_err(), "an app, or its console, never");
        assert!(viewer(&r, 50006, &yes, None).is_err(), "the bar is not forum-wm");
        assert_eq!(viewer(&r, 50007, &yes, None).map(|v| v.owner().to_string()), Ok("bob".into()), "each forum-wm its own session");
        assert_eq!(viewer(&r, 1001, &yes, Some("alice")), Ok(Viewer::Own { owner: "alice".into(), persona: None }));
        assert!(viewer(&r, 1001, &yes, None).is_err());
    }

    #[test]
    fn a_workspace_sees_its_persona_only_and_coarse() {
        let mut mail = found(1, "org.example.mail", Some("work"), true);
        mail.counters = Counters { cpu_ns: Some(1_234_567_891), memory_bytes: Some(5 << 20 | 12345), read_bytes: Some(100_000), net_rx: None, ..Counters::default() };
        let all = vec![mail.clone(), found(2, "org.example.notes", None, true)];
        let ws = Viewer::Own { owner: "alice".into(), persona: None };
        let (v, cut) = visible(&ws, all.clone());
        assert_eq!((v.iter().map(|f| f.uid).collect::<Vec<_>>(), cut), (vec![2], false), "Personal sees no Work app");
        let work = Viewer::Own { owner: "alice".into(), persona: Some("work".into()) };
        let c = visible(&work, all.clone()).0[0].counters;
        assert_eq!(c.cpu_ns, Some(1_230_000_000));
        assert_eq!(c.memory_bytes, Some(5 << 20));
        assert_eq!(c.read_bytes, Some(65536));
        assert_eq!(c.net_rx, None, "unknown stays unknown");
        let sys = Viewer::System { owner: "alice".into() };
        let (v, _) = visible(&sys, all);
        assert_eq!(v.len(), 2);
        assert_eq!(v.iter().find(|f| f.uid == 1).map(|f| f.counters.cpu_ns), Some(Some(1_234_567_891)), "exact for Monitor");
    }

    #[test]
    fn past_256_the_answer_says_it_was_cut() {
        let all: Vec<Found> = (0..300).map(|i| found(i, "org.example.x", None, false)).collect();
        let (v, cut) = visible(&Viewer::System { owner: "a".into() }, all);
        assert_eq!((v.len(), cut), (MAX_INSTANCES, true));
    }

    #[test]
    fn one_snapshot_grouped_by_uid() {
        let p = |uid, pid, start_us, runtime_us, rss_bytes| Proc { uid, pid, jid: uid as i32, start_us, runtime_us, rss_bytes };
        let g = group(&[p(7, 900, 5_000_000, 1_500_000, 100), p(7, 12, 9_000_000, 500, 28), p(8, 3, 1, 0, 0)], 65_000_000);
        assert_eq!(g[&7], Ps { oldest_pid: 900, start_us: 5_000_000, jid: 7, running_secs: 60, cpu_ns: Some(1_500_500_000), memory_bytes: Some(128) },
                   "the oldest by start, not by the lower pid");
        assert_eq!(g.len(), 2);
        let big = group(&[p(9, 1, 0, u64::MAX, 0)], 0);
        assert_eq!(big[&9].cpu_ns, None, "an overflow is unknown");
        assert!(group(&[], 0).is_empty(), "nothing running: no instance");
    }

    #[test]
    fn instance_ids_are_random_and_die_with_their_instance() {
        let mut n = 0u8;
        let mut fresh = || {
            n += 1;
            [n; 16]
        };
        let i = |uid, app: &str, pid, start_us| Instance { uid, app_id: app.into(), pid, start_us };
        let mut ids = InstanceIds::default();
        let a = ids.id(i(50005, "org.example.mail", 100, 1), &mut fresh);
        assert_eq!(ids.id(i(50005, "org.example.mail", 100, 1), &mut fresh), a, "the same instance keeps its id");
        assert_eq!(ids.named(&a), Some(&i(50005, "org.example.mail", 100, 1)));
        let b = ids.id(i(50005, "org.example.mail", 100, 2), &mut fresh);
        assert_ne!(a, b, "the pid came round again: a new instance");
        assert_eq!(ids.named(&a), None, "the old id names nothing now");
        let c = ids.id(i(50005, "org.example.notes", 100, 2), &mut fresh);
        assert_ne!(b, c, "the uid went to another app");
        let mut same = || [9u8; 16];
        let d = ids.id(i(1, "x", 1, 1), &mut same);
        let mut once = true;
        let mut clash = || if std::mem::take(&mut once) { [9u8; 16] } else { [10u8; 16] };
        assert_ne!(ids.id(i(2, "x", 1, 1), &mut clash), d, "never two instances on one id");
        ids.keep_only(&|uid| uid != 1);
        assert_eq!(ids.named(&d), None, "an ended uid is forgotten");
    }

    #[test]
    fn quitting() {
        let sys = Viewer::System { owner: "a".into() };
        let ws = Viewer::Own { owner: "a".into(), persona: None };
        let tray = found(1, "org.example.tray", None, false);
        let mail = found(2, "org.example.mail", None, true);
        let work = found(3, "org.example.tray", Some("work"), false);
        assert!(may_quit(&sys, &mail, true).is_ok());
        assert!(may_quit(&ws, &tray, false).is_ok());
        assert!(may_quit(&ws, &tray, true).is_err(), "no force from a workspace");
        assert!(may_quit(&ws, &mail, false).is_err(), "not an app with a window");
        assert_eq!(may_quit(&ws, &work, false), Err("no such app".into()), "another persona's isn't there");
        let mut b = QuitBudget::default();
        let t = Instant::now();
        for _ in 0..QUITS_PER_MINUTE {
            b.spend(7, t).unwrap();
        }
        assert!(b.spend(7, t + Duration::from_secs(59)).is_err(), "a fifth in a minute");
        assert!(b.spend(8, t).is_ok(), "another caller's own budget");
        assert!(b.spend(7, t + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn a_coarse_caller_gets_one_answer_a_second() {
        let mut p = Pace::default();
        let t = Instant::now();
        let ws = Viewer::Own { owner: "a".into(), persona: None };
        assert!(p.fresh(1, &ws, t));
        assert!(!p.fresh(1, &ws, t + Duration::from_millis(500)));
        assert!(p.fresh(1, &ws, t + COARSE_EVERY));
        let sys = Viewer::System { owner: "a".into() };
        assert!(p.fresh(2, &sys, t) && p.fresh(2, &sys, t + FULL_EVERY));
    }
}
