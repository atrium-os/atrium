//! `Usage` and `QuitApp` (system-monitor.md §3): what each running app of
//! a session uses, and ending one. The rules are portcullis-policy's
//! `usage`; this reads the processes and sends the signals.

use std::collections::HashMap;
use std::io::Read;
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use portcullis_ipc::{AppUsage, Response};
use portcullis_peer::AppRegistry;
use portcullis_policy::usage::{self, Counters, Found, Instance, InstanceIds, Pace, Proc, QuitBudget, Viewer};

use crate::launch;

#[derive(Default)]
struct State {
    ids: InstanceIds,
    quits: QuitBudget,
    pace: Pace,
    /// A coarse caller's last answer, given again when it asks too soon.
    last: HashMap<u32, (Instant, Response)>,
    /// One process list for every caller within [`usage::FULL_EVERY`].
    snapshot: Option<(Instant, HashMap<u32, usage::Ps>)>,
}

/// The most processes read from the kernel at once.
const MAX_PROCS: usize = 1 << 17;
/// A coarse caller's last answer is forgotten after this.
const KEEP_LAST: Duration = Duration::from_secs(10);

/// Every process, from one `kern.proc.proc` read. An entry of a size this
/// build doesn't know is an error, never misread.
fn processes() -> Result<Vec<Proc>, String> {
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PROC];
    let one = std::mem::size_of::<libc::kinfo_proc>();
    for _ in 0..4 {
        let mut len: libc::size_t = 0;
        // SAFETY: a NULL old pointer asks only for the length, written to `len`.
        if unsafe { libc::sysctl(mib.as_ptr(), 3, std::ptr::null_mut(), &mut len, std::ptr::null(), 0) } != 0 {
            return Err(format!("kern.proc.proc: {}", std::io::Error::last_os_error()));
        }
        // Room for processes started between the two calls.
        let n = (len / one + 16).min(MAX_PROCS);
        let mut buf: Vec<libc::kinfo_proc> = Vec::with_capacity(n);
        let mut len = n * one;
        // SAFETY: `buf` has room for `n` entries, `len` bytes; the kernel
        // writes at most `len` and sets it to what it wrote.
        let r = unsafe { libc::sysctl(mib.as_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null(), 0) };
        if r != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM) && n < MAX_PROCS {
                continue;
            }
            return Err(format!("kern.proc.proc: {}", std::io::Error::last_os_error()));
        }
        if len % one != 0 {
            return Err(format!("kern.proc.proc: {len} bytes is no whole number of {one}-byte entries"));
        }
        // SAFETY: the kernel filled the first `len / one` entries.
        unsafe { buf.set_len(len / one) };
        return buf.iter().map(|k| {
            if usize::try_from(k.ki_structsize).ok() != Some(one) {
                return Err(format!("kern.proc.proc: entries of {} bytes, this build reads {one}", k.ki_structsize));
            }
            Ok(Proc {
                uid: k.ki_ruid,
                pid: u32::try_from(k.ki_pid).unwrap_or(0),
                jid: k.ki_jid,
                start_us: u64::try_from(k.ki_start.tv_sec).unwrap_or(0).saturating_mul(1_000_000).saturating_add(u64::try_from(k.ki_start.tv_usec).unwrap_or(0)),
                runtime_us: k.ki_runtime,
                rss_bytes: u64::try_from(k.ki_rssize).unwrap_or(0).saturating_mul(page_size()),
            })
        }).collect();
    }
    Err("kern.proc.proc: the process list kept growing".into())
}

fn page_size() -> u64 {
    // SAFETY: sysconf reads a constant.
    u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096)
}

fn now_us() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX)).unwrap_or(0)
}

/// Every uid's processes, read at most once per [`usage::FULL_EVERY`].
fn snapshot(st: &mut State) -> Result<HashMap<u32, usage::Ps>, String> {
    if let Some((at, s)) = &st.snapshot {
        if at.elapsed() < usage::FULL_EVERY {
            return Ok(s.clone());
        }
    }
    let g = usage::group(&processes()?, now_us());
    st.snapshot = Some((Instant::now(), g.clone()));
    Ok(g)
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
    let person = crate::is_person(reg, uid, user).then_some(user);
    usage::viewer(reg, uid, &|| launch::installed_by_system(usage::MONITOR), person)
}

/// `owner`'s running app instances (not session parts, not workspaces)
/// in the snapshot `procs`.
fn running(reg: &AppRegistry, owner: &str, procs: &HashMap<u32, usage::Ps>) -> Vec<(Found, usage::Ps)> {
    let mut out = Vec::new();
    for uid in reg.user_uids(owner) {
        let Some((_, app)) = reg.resolve(uid) else { continue };
        if app.starts_with(usage::WORKSPACE_PREFIX) {
            continue;
        }
        let Some(ps) = procs.get(&uid) else { continue };
        let windowed = launch::installed_manifest(app).is_none_or(|m| m.capabilities.graphics.as_deref().is_some_and(|g| g != "none"));
        let counters = Counters { cpu_ns: ps.cpu_ns, memory_bytes: ps.memory_bytes, ..Counters::default() };
        out.push((Found { uid, app_id: app.into(), persona: reg.persona(uid).flatten().map(String::from), counters, windowed }, *ps));
    }
    out
}

fn instance_of(f: &Found, ps: &usage::Ps) -> Instance {
    Instance { uid: f.uid, app_id: f.app_id.clone(), pid: ps.oldest_pid, start_us: ps.start_us }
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
    let now = Instant::now();
    st.last.retain(|_, (at, _)| now.saturating_duration_since(*at) < KEEP_LAST);
    if !st.pace.fresh(uid, &v, now) {
        return match (&v, st.last.get(&uid)) {
            (Viewer::Own { .. }, Some((_, r))) => r.clone(),
            _ => Response::Error { message: "Usage asked again too soon".into() },
        };
    }
    let procs = match snapshot(&mut st) {
        Ok(p) => p,
        Err(why) => {
            eprintln!("portcullisd: Usage: {why}");
            return Response::Error { message: "the process list couldn't be read".into() };
        }
    };
    // The snapshot is every process: a uid with none has no instance.
    st.ids.keep_only(&|u| procs.contains_key(&u));
    let found = running(&reg, v.owner(), &procs);
    let started: HashMap<u32, usage::Ps> = found.iter().map(|(f, p)| (f.uid, *p)).collect();
    let (seen, truncated) = usage::visible(&v, found.into_iter().map(|(f, _)| f).collect());
    let names: std::collections::HashMap<String, String> = launch::installed_texts().into_iter().map(|(_, _, m)| (m.app.id.clone(), m.app.name.clone())).collect();
    let mut apps = Vec::with_capacity(seen.len());
    for f in seen {
        let Some(ps) = started.get(&f.uid) else { continue };
        let id = st.ids.id(instance_of(&f, ps), &mut fresh_id);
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
        st.last.insert(uid, (now, r.clone()));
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
    let Some(named) = st.ids.named(&id).cloned() else { return refuse("no such app".into()) };
    // Still that instance, of this session: the same app on the uid, its
    // oldest process the same one, started at the same time.
    st.snapshot = None;
    let procs = match snapshot(&mut st) {
        Ok(p) => p,
        Err(why) => return refuse(why),
    };
    let Some((found, ps)) = running(&reg, v.owner(), &procs).into_iter().find(|(f, _)| f.uid == named.uid) else {
        return refuse("no such app: it has ended".into());
    };
    if instance_of(&found, &ps) != named {
        return refuse("no such app: it has ended".into());
    }
    // Every app runs in a jail of its own; one that isn't is not ours to signal.
    if ps.jid <= 0 {
        return refuse(format!("{} isn't in a jail", found.app_id));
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
    // The app's processes in its jail: the app and any console of it,
    // which runs as the same uid in the same jail.
    let sig = if force { "-KILL" } else { "-TERM" };
    match Command::new("/bin/pkill").args([sig, "-j", &ps.jid.to_string(), "-U", &named.uid.to_string()]).status() {
        Ok(s) if s.success() => {}
        Ok(s) if s.code() == Some(1) => return Response::Error { message: "it had already ended".into() },
        Ok(s) => return Response::Error { message: format!("pkill failed: {s}") },
        Err(e) => return Response::Error { message: format!("pkill: {e}") },
    }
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
