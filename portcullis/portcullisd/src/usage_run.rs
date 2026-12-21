//! `Usage` and `QuitApp` (system-monitor.md §3): what each running app of
//! a session uses, and ending one. The rules are portcullis-policy's
//! `usage`; this reads the processes and sends the signals.

use std::io::Read;
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use portcullis_ipc::{AppUsage, Response};
use portcullis_peer::AppRegistry;
use portcullis_policy::usage::{self, Counters, Found, InstanceIds, Pace, QuitBudget, Viewer};

use crate::launch;

#[derive(Default)]
struct State {
    ids: InstanceIds,
    quits: QuitBudget,
    pace: Pace,
    /// A coarse caller's last answer, given again when it asks too soon.
    last: std::collections::HashMap<u32, Response>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn fresh_id() -> [u8; 16] {
    let mut id = [0u8; 16];
    // An id nobody can guess or a failure: never a predictable one.
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut id)).is_err() {
        std::process::abort();
    }
    id
}

fn hex(id: &[u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    if b.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        let n = |c: u8| (c as char).to_digit(16);
        *o = (n(b[2 * i])? * 16 + n(b[2 * i + 1])?) as u8;
    }
    Some(out)
}

/// The viewer for `uid`, `user` being its login name.
fn viewer(reg: &AppRegistry, uid: u32, user: &str) -> Result<Viewer, String> {
    let person = (reg.resolve(uid).is_none() && uid >= 1000 && portcullis_overlay::home_of(user).is_some()).then_some(user);
    usage::viewer(reg, uid, &|| launch::installed_by_system(usage::MONITOR), person)
}

/// `owner`'s running app instances (not session parts, not workspaces).
fn running(reg: &AppRegistry, owner: &str) -> Vec<(Found, usage::Ps)> {
    let mut out = Vec::new();
    for uid in reg.user_uids(owner) {
        let Some((_, app)) = reg.resolve(uid) else { continue };
        if app.starts_with(usage::WORKSPACE_PREFIX) {
            continue;
        }
        let Ok(o) = Command::new("ps").args(["-U", &uid.to_string(), "-o", "pid=,etimes=,cputime=,rss="]).output() else { continue };
        let Some(ps) = usage::ps(&String::from_utf8_lossy(&o.stdout)) else { continue };
        let windowed = launch::installed_manifest(app).is_none_or(|m| m.capabilities.graphics.as_deref().is_some_and(|g| g != "none"));
        let counters = Counters { cpu_ns: ps.cpu_ns, memory_bytes: ps.memory_bytes, ..Counters::default() };
        out.push((Found { uid, app_id: app.into(), persona: reg.persona(uid).flatten().map(String::from), counters, windowed }, ps));
    }
    out
}

pub fn handle_usage(uid: u32, user: &str) -> Response {
    let reg = crate::load_registry();
    let v = match viewer(&reg, uid, user) {
        Ok(v) => v,
        Err(why) => {
            eprintln!("portcullisd: Usage REFUSED to uid {uid}: {why}");
            return Response::Error { message: why };
        }
    };
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if !st.pace.fresh(uid, &v, Instant::now()) {
        return match (&v, st.last.get(&uid)) {
            (Viewer::Own { .. }, Some(r)) => r.clone(),
            _ => Response::Error { message: "Usage asked again too soon".into() },
        };
    }
    let found = running(&reg, v.owner());
    let started: std::collections::HashMap<u32, usage::Ps> = found.iter().map(|(f, p)| (f.uid, *p)).collect();
    let (seen, truncated) = usage::visible(&v, found.into_iter().map(|(f, _)| f).collect());
    let names: std::collections::HashMap<String, String> = launch::installed_texts().into_iter().map(|(_, _, m)| (m.app.id.clone(), m.app.name.clone())).collect();
    let mut apps = Vec::with_capacity(seen.len());
    for f in seen {
        let Some(ps) = started.get(&f.uid) else { continue };
        let id = st.ids.id(f.uid, u64::from(ps.oldest_pid), &mut fresh_id);
        let running_secs = match v {
            Viewer::System { .. } => Some(ps.running_secs),
            Viewer::Own { .. } => Some(ps.running_secs / 60 * 60),
        };
        apps.push(AppUsage {
            instance: hex(&id),
            name: names.get(&f.app_id).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| f.app_id.clone()),
            app_id: f.app_id,
            persona: f.persona,
            running_secs,
            cpu_ns: f.counters.cpu_ns,
            memory_bytes: f.counters.memory_bytes,
            swap_bytes: f.counters.swap_bytes,
            read_bytes: f.counters.read_bytes,
            write_bytes: f.counters.write_bytes,
            net_rx: f.counters.net_rx,
            net_tx: f.counters.net_tx,
            windowed: f.windowed,
        });
    }
    let r = Response::Usage { apps, truncated };
    if matches!(v, Viewer::Own { .. }) {
        st.last.insert(uid, r.clone());
    }
    r
}

pub fn handle_quit(uid: u32, user: &str, instance: &str, force: bool, activation: Option<[u8; 16]>) -> Response {
    let refuse = |why: String| {
        eprintln!("portcullisd: QuitApp REFUSED to uid {uid}: {why}");
        Response::Error { message: why }
    };
    let reg = crate::load_registry();
    let v = match viewer(&reg, uid, user) {
        Ok(v) => v,
        Err(why) => return refuse(why),
    };
    // forum-wm quits background apps through the bar's own request.
    let monitor = matches!(reg.resolve(uid), Some((_, usage::MONITOR)));
    if matches!(v, Viewer::System { .. }) && !monitor {
        return refuse("cap.usage.denied: only System Monitor quits apps this way".into());
    }
    let Some(id) = unhex(instance) else { return refuse("no such app".into()) };
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some((target, oldest)) = st.ids.named(&id) else { return refuse("no such app".into()) };
    // Still that instance, of this session: its oldest process unchanged.
    let Some((found, ps)) = running(&reg, v.owner()).into_iter().find(|(f, _)| f.uid == target) else {
        return refuse("no such app".into());
    };
    if u64::from(ps.oldest_pid) != oldest {
        return refuse("no such app".into());
    }
    if let Err(why) = usage::may_quit(&v, &found, force) {
        return refuse(why);
    }
    if monitor {
        let token = activation.unwrap_or(fresco_protocol::activation::NONE);
        if let Err(why) = portcullisd::opens::spend_press_for(&portcullisd::opens::activation_socket(), token, uid, fresco_protocol::activation::purpose::APPROVE) {
            return refuse(why);
        }
    } else if let Err(why) = st.quits.spend(uid, Instant::now()) {
        return refuse(why);
    }
    drop(st);
    // A supervised background app stays stopped this session.
    let _ = crate::background_run::quit(v.owner(), &portcullisd::background::Key { app_id: found.app_id.clone(), persona: found.persona.clone() });
    let sig = if force { "-KILL" } else { "-TERM" };
    let _ = Command::new("pkill").args([sig, "-U", &target.to_string()]).status();
    eprintln!("portcullisd: {} {} ({}) for uid {uid}", if force { "force quit" } else { "quit" }, found.app_id, found.persona.as_deref().unwrap_or("personal"));
    Response::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_odd_ones_name_nothing() {
        let id = [0xab; 16];
        assert_eq!(unhex(&hex(&id)), Some(id));
        assert_eq!(unhex("ab"), None);
        assert_eq!(unhex(&"zz".repeat(16)), None);
        assert_eq!(unhex(&"é".repeat(16)), None);
    }
}
