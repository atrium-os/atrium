//! opifex-fetch: opifexd's network, as the system bundle
//! `org.atrium.opifex.fetch` (opifex.md §7.2, build step C4). Its only
//! capability is `net-fetch`, narrowed by `net-fetch-sites` to the catalog's
//! hosts: every byte comes through its own Nuntius. opifexd starts it with
//! `portcullis launch` and asks on its stdin (`opifex::fetch`); it holds no
//! state and checks nothing that matters, because opifexd trusts nothing it
//! brings.
//!
//! `opifex-fetch --dir <root>` answers from files instead
//! (`https://host/path` is `<root>/host/path`), for tests.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use opifex::fetch::{plain_https, serve_with_batch, BatchGet};

/// `https://host/a/b` under `root`, refusing anything that climbs out.
fn local(root: &Path, url: &str) -> Result<PathBuf, String> {
    let rest = url.strip_prefix("https://").ok_or("not https")?;
    let p = Path::new(rest);
    if p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err("not a plain path".into());
    }
    Ok(root.join(p))
}

fn fetch_local_one(root: &Path, url: &str, max: u64) -> Result<Vec<u8>, String> {
    let p = local(root, url)?;
    let f = std::fs::File::open(&p).map_err(|_| "404".to_string())?;
    let mut b = Vec::new();
    f.take(max.saturating_add(1)).read_to_end(&mut b).map_err(|e| e.to_string())?;
    Ok(b)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (stdin, stdout) = (std::io::stdin().lock(), std::io::stdout().lock());
    let r = if let [flag, root] = &args[..] {
        if flag != "--dir" {
            eprintln!("usage: opifex-fetch [--dir <root>]");
            std::process::exit(2);
        }
        let root = PathBuf::from(root);
        serve_with_batch(
            stdin,
            stdout,
            |url, max| fetch_local_one(&root, url, max),
            |items: &[BatchGet]| {
                std::thread::scope(|s| {
                    let handles: Vec<_> = items
                        .iter()
                        .map(|it| {
                            let root = &root;
                            s.spawn(move || {
                                if !plain_https(&it.url) {
                                    return Err("not a plain https URL".to_string());
                                }
                                fetch_local_one(root, &it.url, it.max)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_else(|_| Err("fetch thread panicked".into())))
                        .collect()
                })
            },
            |name| {
                // `<root>/dns/<name>`: one TXT record per line.
                let p = local(&root, &format!("https://dns/{name}"))?;
                Ok(std::fs::read_to_string(p)
                    .map(|t| t.lines().map(str::to_string).collect())
                    .unwrap_or_default())
            },
        )
    } else {
        let f = match nuntius::launch::open() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("opifex-fetch: no fetcher: {e}");
                std::process::exit(1)
            }
        };
        let (c, guard) = f.into_parts();
        let (c, id) = (std::cell::RefCell::new(c), std::cell::Cell::new(0u32));
        let next = || { id.set(id.get().wrapping_add(1)); id.get() };
        serve_with_batch(
            stdin,
            stdout,
            |url, max| {
                let mut c = c.borrow_mut();
                let req_id = next();
                let mut o = nuntius::Open::get(req_id, url);
                o.deliver = nuntius::Deliver::Fd;
                o.limits.max_bytes = max;
                c.open(o).map_err(|e| format!("nuntius: {e}"))?;
                let deadline = Instant::now() + Duration::from_secs(300);
                let (mut status, mut file) = (0, None);
                loop {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        return Err("timed out".into());
                    };
                    match c.recv_timeout(rem.min(Duration::from_secs(30))) {
                        Ok(Some(nuntius::Event::Head { id: ev_id, status: s, .. })) if ev_id == req_id => status = s,
                        Ok(Some(nuntius::Event::Fd { id: ev_id, fd })) if ev_id == req_id => file = Some(std::fs::File::from(fd)),
                        Ok(Some(nuntius::Event::Done { id: ev_id, .. })) if ev_id == req_id => break,
                        Ok(Some(nuntius::Event::Error { id: ev_id, code })) if ev_id == req_id => return Err(format!("{code:?}")),
                        Ok(Some(_)) => {}
                        Ok(None) => {}
                        Err(e) => return Err(format!("nuntius: {e}{}", guard.failure().map(|w| format!(" ({w})")).unwrap_or_default())),
                    }
                }
                if status != 200 {
                    return Err(format!("HTTP {status}"));
                }
                let mut b = Vec::new();
                file.ok_or("no body")?.take(max.saturating_add(1)).read_to_end(&mut b).map_err(|e| e.to_string())?;
                Ok(b)
            },
            |items: &[BatchGet]| {
                struct PendingNuntius {
                    idx: usize,
                    max: u64,
                    status: u16,
                    file: Option<std::fs::File>,
                }
                let mut results: Vec<Result<Vec<u8>, String>> =
                    vec![Err("batch not finished".into()); items.len()];
                let mut pending: HashMap<u32, PendingNuntius> = HashMap::with_capacity(items.len());
                let mut c = c.borrow_mut();
                for (idx, it) in items.iter().enumerate() {
                    if !plain_https(&it.url) {
                        results[idx] = Err("not a plain https URL".into());
                        continue;
                    }
                    let req_id = next();
                    let mut o = nuntius::Open::get(req_id, &it.url);
                    o.deliver = nuntius::Deliver::Fd;
                    o.limits.max_bytes = it.max;
                    match c.open(o) {
                        Ok(()) => {
                            pending.insert(
                                req_id,
                                PendingNuntius {
                                    idx,
                                    max: it.max,
                                    status: 0,
                                    file: None,
                                },
                            );
                        }
                        Err(e) => results[idx] = Err(format!("nuntius: {e}")),
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(300);
                while !pending.is_empty() {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        for (_, p) in pending.drain() {
                            results[p.idx] = Err("timed out".into());
                        }
                        break;
                    };
                    match c.recv_timeout(rem.min(Duration::from_secs(30))) {
                        Ok(Some(nuntius::Event::Head { id: req_id, status: s, .. })) => {
                            if let Some(p) = pending.get_mut(&req_id) {
                                p.status = s;
                            }
                        }
                        Ok(Some(nuntius::Event::Fd { id: req_id, fd })) => {
                            if let Some(p) = pending.get_mut(&req_id) {
                                p.file = Some(std::fs::File::from(fd));
                            }
                        }
                        Ok(Some(nuntius::Event::Done { id: req_id, .. })) => {
                            if let Some(p) = pending.remove(&req_id) {
                                results[p.idx] = if p.status != 200 {
                                    Err(format!("HTTP {}", p.status))
                                } else {
                                    match p.file {
                                        Some(file) => {
                                            let mut b = Vec::new();
                                            match file.take(p.max.saturating_add(1)).read_to_end(&mut b) {
                                                Ok(_) => Ok(b),
                                                Err(e) => Err(e.to_string()),
                                            }
                                        }
                                        None => Err("no body".into()),
                                    }
                                };
                            }
                        }
                        Ok(Some(nuntius::Event::Error { id: req_id, code })) => {
                            if let Some(p) = pending.remove(&req_id) {
                                results[p.idx] = Err(format!("{code:?}"));
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {}
                        Err(e) => {
                            let msg = format!(
                                "nuntius: {e}{}",
                                guard.failure().map(|w| format!(" ({w})")).unwrap_or_default()
                            );
                            for (_, p) in pending.drain() {
                                results[p.idx] = Err(msg.clone());
                            }
                            break;
                        }
                    }
                }
                results
            },
            |name| {
                let mut c = c.borrow_mut();
                let req_id = next();
                c.lookup(nuntius::Lookup { id: req_id, name: name.into(), kind: nuntius::RecordKind::Txt }).map_err(|e| format!("nuntius: {e}"))?;
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        return Err("DNS timed out".into());
                    };
                    match c.recv_timeout(rem) {
                        Ok(Some(nuntius::Event::Records { id: i, records, .. })) if i == req_id => {
                            return Ok(records.into_iter().filter_map(|r| match r { nuntius::Record::Txt(t) => Some(t), _ => None }).collect());
                        }
                        Ok(Some(nuntius::Event::Error { id: i, code })) if i == req_id => return Err(format!("DNS {code:?}")),
                        Ok(Some(_)) => {}
                        Ok(None) => {}
                        Err(e) => return Err(format!("nuntius: {e}")),
                    }
                }
            },
        )
    };
    if let Err(e) = r {
        eprintln!("opifex-fetch: {e}");
        std::process::exit(1);
    }
}
