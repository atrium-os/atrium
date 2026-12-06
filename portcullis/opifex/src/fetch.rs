//! opifexd's network (opifex.md §7.2 step 2, build step C4).
//!
//! opifexd has no network. When it needs bytes from the internet (a sync, an
//! archive), it starts `opifex-fetch`, an ordinary launched system bundle
//! (`org.atrium.opifex.fetch`) whose only capability is `net-fetch` narrowed
//! by `net-fetch-sites`, so every byte comes through Nuntius in the
//! fetcher's jail. opifexd starts it with `portcullis launch`, whose stdio
//! are handed to the jailed app: opifexd's pipes are the fetcher's stdin and
//! stdout, private to the two of them. Nothing the fetcher returns is
//! trusted: catalog files are checked by signature and tree, archives by
//! hash and size.
//!
//! The wire: opifexd writes one JSON [`Ask`] per line; the fetcher answers
//! each with one JSON [`Got`] line, followed by exactly `len` body bytes when
//! it is `Ok`. EOF on its stdin ends the fetcher.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde::{Deserialize, Serialize};

/// The fetcher's bundle id.
pub const FETCH_APP: &str = "org.atrium.opifex.fetch";
/// How opifexd starts it unless told otherwise (`OPIFEX_FETCH`, space separated).
pub const FETCH_CMD: &[&str] = &["/usr/local/bin/portcullis", "launch", "--no-prompt", FETCH_APP];
/// Where the Atrium catalog is served until a signed `locations` entry says
/// otherwise (§6.4).
pub const CATALOG_URL: &str = "https://atrium-os.github.io/catalog/";
/// The largest catalog file (a head, a bundle of 256 entries).
pub const CATALOG_FILE_MAX: u64 = 16 << 20;
pub const URL_MAX: usize = 2048;
/// Maximum items in a single pipelined `Ask::GetBatch` request.
pub const MAX_BATCH: usize = 16;
/// Default concurrency batch size for CAS delta chunk fetches.
pub const CAS_FETCH_BATCH: usize = 8;
/// Cumulative byte limit across all items in one `Ask::GetBatch` request (16 MiB).
pub const MAX_BATCH_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum byte limit for a single `Ask::Get` request (512 MiB).
pub const MAX_SINGLE_GET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ASK_LINE: u64 = (MAX_BATCH as u64) * (URL_MAX as u64 + 64) + 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchGet {
    pub url: String,
    pub max: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    /// GET `url` (https only), at most `max` bytes.
    Get { url: String, max: u64 },
    /// Pipelined GET of up to [`MAX_BATCH`] plain-https URLs, answered sequentially in order.
    GetBatch { items: Vec<BatchGet> },
    /// The TXT records of `name`, one per line (a publisher's domain proof,
    /// C7). No records: an empty body.
    Txt { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Got {
    /// `len` bytes follow.
    Ok { len: u64 },
    /// Not fetched (an HTTP status, a refusal, too big).
    Err { why: String },
}

/// Whether `url` may be asked for at all: https, no credentials, bounded.
pub fn plain_https(url: &str) -> bool {
    url.len() <= URL_MAX
        && url.strip_prefix("https://").is_some_and(|rest| {
            let host = rest.split('/').next().unwrap_or("");
            !host.is_empty() && !host.contains('@') && rest.bytes().all(|b| b.is_ascii_graphic())
        })
}

/// The fetcher that may reach any https host: third-party catalogs, their
/// archives, publishers' domain proofs and WebAuthn RP checks (C7). The
/// Atrium catalog keeps its narrowed fetcher.
pub const FETCH_ANY_APP: &str = "org.atrium.opifex.fetch-any";
pub const FETCH_ANY_CMD: &[&str] = &["/usr/local/bin/portcullis", "launch", "--no-prompt", FETCH_ANY_APP];
/// The largest proof or `.well-known` file read.
pub const PROOF_MAX: u64 = 16 << 10;

/// `base` joined with a catalog `path` (`head`, `entries/000000`).
pub fn join(base: &str, path: &str) -> String {
    if base.ends_with('/') { format!("{base}{path}") } else { format!("{base}/{path}") }
}

/// opifexd's end: a running fetcher, started on first use.
pub struct Fetcher {
    cmd: Vec<String>,
    run: Option<(Child, ChildStdin, BufReader<ChildStdout>)>,
}

impl Fetcher {
    pub fn new(cmd: Vec<String>) -> Fetcher {
        Fetcher { cmd, run: None }
    }

    fn start(&mut self) -> Result<(), String> {
        if self.run.is_some() {
            return Ok(());
        }
        let (prog, args) = self.cmd.split_first().ok_or("no fetcher configured")?;
        let mut c = Command::new(prog).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit())
            .spawn().map_err(|e| format!("starting the fetcher ({prog}): {e}"))?;
        let (i, o) = (c.stdin.take().ok_or("fetcher stdin")?, c.stdout.take().ok_or("fetcher stdout")?);
        self.run = Some((c, i, BufReader::new(o)));
        Ok(())
    }

    /// The body of `url`, at most `max` bytes.
    pub fn get(&mut self, url: &str, max: u64) -> Result<Vec<u8>, String> {
        if !plain_https(url) {
            return Err(format!("{url}: not a plain https URL"));
        }
        self.ask(&Ask::Get { url: url.into(), max }, url, max)
    }

    /// Pipelined fetch of up to [`MAX_BATCH`] plain-https URLs in one round-trip.
    pub fn get_batch(&mut self, items: &[(String, u64)]) -> Result<Vec<Result<Vec<u8>, String>>, String> {
        if items.is_empty() || items.len() > MAX_BATCH {
            return Err(format!("batch size {} outside 1..={MAX_BATCH}", items.len()));
        }
        let mut total_max = 0u64;
        let mut reqs = Vec::with_capacity(items.len());
        for (url, max) in items {
            if !plain_https(url) {
                return Err(format!("{url}: not a plain https URL"));
            }
            total_max = total_max
                .checked_add(*max)
                .filter(|&sum| sum <= MAX_BATCH_TOTAL_BYTES)
                .ok_or_else(|| format!("batch byte budget exceeds {MAX_BATCH_TOTAL_BYTES}"))?;
            reqs.push(BatchGet { url: url.clone(), max: *max });
        }
        self.start()?;
        let res = (|| -> Result<Vec<Result<Vec<u8>, String>>, String> {
            let (_, i, o) = self.run.as_mut().expect("started");
            let mut line = serde_json::to_vec(&Ask::GetBatch { items: reqs }).map_err(|e| e.to_string())?;
            line.push(b'\n');
            i.write_all(&line).and_then(|_| i.flush()).map_err(|e| format!("fetcher: {e}"))?;
            let mut out = Vec::with_capacity(items.len());
            for (url, max) in items {
                let mut back = String::new();
                let n = o.by_ref().take(4096).read_line(&mut back).map_err(|e| format!("fetcher: {e}"))?;
                if n == 0 {
                    return Err("the fetcher ended (is org.atrium.opifex.fetch installed and granted?)".to_string());
                }
                if !back.ends_with('\n') {
                    return Err("fetcher: response header line exceeded 4096 bytes".to_string());
                }
                match serde_json::from_str::<Got>(back.trim_end()).map_err(|e| format!("fetcher: {e}"))? {
                    Got::Err { why } => out.push(Err(format!("{url}: {why}"))),
                    Got::Ok { len } if len > *max => {
                        return Err(format!("fetcher: {url} sent {len} bytes exceeding max {max}"));
                    }
                    Got::Ok { len } => {
                        let mut body = Vec::with_capacity(len as usize);
                        o.by_ref().take(len).read_to_end(&mut body).map_err(|e| format!("fetcher: {e}"))?;
                        if body.len() as u64 != len {
                            return Err(format!("fetcher: {url}: sent {} of {len} bytes", body.len()));
                        }
                        out.push(Ok(body));
                    }
                }
            }
            Ok(out)
        })();
        let any_timeout = res.as_ref().is_ok_and(|items| {
            items
                .iter()
                .any(|r| r.as_ref().is_err_and(|e| e.ends_with(": timed out")))
        });
        if res.is_err() || any_timeout {
            self.stop();
        }
        res
    }

    /// The TXT records of `name`.
    pub fn txt(&mut self, name: &str) -> Result<Vec<String>, String> {
        if !txt_name_ok(name) {
            return Err(format!("{name}: not a DNS name"));
        }
        let b = self.ask(&Ask::Txt { name: name.into() }, name, PROOF_MAX)?;
        let t = String::from_utf8(b).map_err(|_| format!("{name}: TXT not UTF-8"))?;
        Ok(t.lines().map(str::to_string).collect())
    }

    fn ask(&mut self, ask: &Ask, url: &str, max: u64) -> Result<Vec<u8>, String> {
        self.start()?;
        let r = (|| {
            let (_, i, o) = self.run.as_mut().expect("started");
            let mut line = serde_json::to_vec(ask).map_err(|e| e.to_string())?;
            line.push(b'\n');
            i.write_all(&line).and_then(|_| i.flush()).map_err(|e| format!("fetcher: {e}"))?;
            let mut back = String::new();
            let n = o.by_ref().take(4096).read_line(&mut back).map_err(|e| format!("fetcher: {e}"))?;
            if n == 0 {
                return Err("the fetcher ended (is org.atrium.opifex.fetch installed and granted?)".to_string());
            }
            if !back.ends_with('\n') {
                return Err("fetcher: response header line exceeded 4096 bytes".to_string());
            }
            match serde_json::from_str::<Got>(back.trim_end()).map_err(|e| format!("fetcher: {e}"))? {
                Got::Err { why } => Err(format!("{url}: {why}")),
                Got::Ok { len } if len > max => Err(format!("{url}: bigger than {max} bytes")),
                Got::Ok { len } => {
                    let mut body = Vec::with_capacity(len as usize);
                    o.by_ref().take(len).read_to_end(&mut body).map_err(|e| format!("fetcher: {e}"))?;
                    if body.len() as u64 != len {
                        return Err(format!("{url}: the fetcher sent {} of {len} bytes", body.len()));
                    }
                    Ok(body)
                }
            }
        })();
        // After a broken exchange the stream can't be trusted to be in step.
        if r.as_ref().is_err_and(|e| e.starts_with("fetcher:") || e.contains("the fetcher")) {
            self.stop();
        }
        r
    }

    pub fn stop(&mut self) {
        if let Some((mut c, i, _)) = self.run.take() {
            drop(i);
            let _ = c.wait();
        }
    }
}

impl Drop for Fetcher {
    fn drop(&mut self) { self.stop() }
}

/// A name a TXT lookup may ask for (as Nuntius checks it).
pub fn txt_name_ok(n: &str) -> bool {
    n.len() <= 253 && n.split('.').count() >= 2
        && n.split('.').all(|l| !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

/// The fetcher's end: answer each [`Ask`] on `input` with `get`, `get_batch`, and `txt` until EOF.
pub fn serve_with_batch(
    input: impl Read,
    mut out: impl Write,
    mut get: impl FnMut(&str, u64) -> Result<Vec<u8>, String>,
    mut get_batch: impl FnMut(&[BatchGet]) -> Vec<Result<Vec<u8>, String>>,
    mut txt: impl FnMut(&str) -> Result<Vec<String>, String>,
) -> io::Result<()> {
    fn send_one<W: Write>(out: &mut W, res: Result<Vec<u8>, String>, max: Option<u64>) -> io::Result<()> {
        let checked = match (res, max) {
            (Ok(b), Some(m)) if b.len() as u64 > m => Err(format!("bigger than {m} bytes")),
            (r, _) => r,
        };
        let (head, body) = match checked {
            Ok(b) => (Got::Ok { len: b.len() as u64 }, b),
            Err(why) => (Got::Err { why }, Vec::new()),
        };
        let mut l = serde_json::to_vec(&head).map_err(io::Error::other)?;
        l.push(b'\n');
        out.write_all(&l)?;
        out.write_all(&body)?;
        Ok(())
    }
    let mut input = BufReader::new(input);

    loop {
        let mut line = String::new();
        let n = input.by_ref().take(MAX_ASK_LINE + 1).read_line(&mut line)?;
        if n == 0 {
            return Ok(());
        }
        if n as u64 > MAX_ASK_LINE || !line.ends_with('\n') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "ask line too long"));
        }
        match serde_json::from_str::<Ask>(line.trim_end()) {
            Ok(Ask::GetBatch { items }) => {
                if items.is_empty() || items.len() > MAX_BATCH {
                    send_one(&mut out, Err(format!("batch size {} outside 1..={MAX_BATCH}", items.len())), None)?;
                    out.flush()?;
                    continue;
                }
                let mut total_max = 0u64;
                let mut budget_err: Option<String> = None;
                for it in &items {
                    match total_max.checked_add(it.max) {
                        Some(sum) if sum <= MAX_BATCH_TOTAL_BYTES => total_max = sum,
                        _ => {
                            budget_err = Some(format!("batch byte budget exceeds {MAX_BATCH_TOTAL_BYTES}"));
                            break;
                        }
                    }
                }
                if let Some(why) = budget_err {
                    for _ in &items {
                        send_one(&mut out, Err(why.clone()), None)?;
                    }
                    out.flush()?;
                    continue;
                }
                let results = get_batch(&items);
                for (idx, it) in items.iter().enumerate() {
                    let r = if !plain_https(&it.url) {
                        Err("not a plain https URL".into())
                    } else {
                        results
                            .get(idx)
                            .cloned()
                            .unwrap_or_else(|| Err("missing batch result".into()))
                    };
                    send_one(&mut out, r, Some(it.max))?;
                }
                out.flush()?;
            }
            Ok(Ask::Get { url, max }) if plain_https(&url) => {
                let r = if max > MAX_SINGLE_GET_BYTES {
                    Err(format!("max {max} exceeds {MAX_SINGLE_GET_BYTES}"))
                } else {
                    get(&url, max)
                };
                send_one(&mut out, r, Some(max))?;
                out.flush()?;
            }
            Ok(Ask::Get { .. }) => {
                send_one(&mut out, Err("not a plain https URL".into()), None)?;
                out.flush()?;
            }
            Ok(Ask::Txt { name }) if txt_name_ok(&name) => {
                let r = txt(&name).map(|v| {
                    let mut b = Vec::new();
                    for t in v.iter().filter(|t| !t.contains('\n')) {
                        b.extend_from_slice(t.as_bytes());
                        b.push(b'\n');
                    }
                    b.truncate(PROOF_MAX as usize);
                    b
                });
                send_one(&mut out, r, None)?;
                out.flush()?;
            }
            Ok(Ask::Txt { .. }) => {
                send_one(&mut out, Err("not a DNS name".into()), None)?;
                out.flush()?;
            }
            Err(e) => {
                send_one(&mut out, Err(format!("bad ask: {e}")), None)?;
                out.flush()?;
            }
        }
    }
}

/// The fetcher's end: answer each [`Ask`] on `input` with `get` (and TXT
/// lookups with `txt`), until EOF.
pub fn serve(input: impl Read, out: impl Write, mut get: impl FnMut(&str, u64) -> Result<Vec<u8>, String>,
             txt: impl FnMut(&str) -> Result<Vec<String>, String>) -> io::Result<()> {
    // SAFETY/INVARIANT: `get` is used sequentially when `serve` is called without custom concurrency.
    let get_cell = std::cell::RefCell::new(&mut get);
    serve_with_batch(
        input,
        out,
        |url, max| (get_cell.borrow_mut())(url, max),
        |items| {
            let mut g = get_cell.borrow_mut();
            items
                .iter()
                .map(|it| {
                    if !plain_https(&it.url) {
                        Err("not a plain https URL".into())
                    } else {
                        g(&it.url, it.max)
                    }
                })
                .collect()
        },
        txt,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert!(plain_https("https://atrium-os.github.io/catalog/head"));
        for u in ["http://x/", "https://", "https://u:p@x/", "https://x/a b", "file:///etc/passwd"] {
            assert!(!plain_https(u), "{u}");
        }
        assert_eq!(join("https://a/c/", "head"), "https://a/c/head");
        assert_eq!(join("https://a/c", "head"), "https://a/c/head");
    }

    #[test]
    fn serve_answers_in_order() {
        let asks = [Ask::Get { url: "https://a/x".into(), max: 10 }, Ask::Get { url: "https://a/big".into(), max: 2 },
                    Ask::Get { url: "http://a/x".into(), max: 10 }];
        let input: Vec<u8> = asks.iter().flat_map(|a| { let mut v = serde_json::to_vec(a).unwrap(); v.push(b'\n'); v }).collect();
        let mut out = Vec::new();
        serve(&input[..], &mut out, |u, _| Ok(u.as_bytes()[8..].to_vec()), |_| Ok(Vec::new())).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s, "{\"ok\":{\"len\":3}}\na/x{\"err\":{\"why\":\"bigger than 2 bytes\"}}\n{\"err\":{\"why\":\"not a plain https URL\"}}\n");
    }

    #[test]
    fn txt_lookups() {
        let asks = [Ask::Txt { name: "_atrium-publisher.example.com".into() }, Ask::Txt { name: "bad name".into() }];
        let input: Vec<u8> = asks.iter().flat_map(|a| { let mut v = serde_json::to_vec(a).unwrap(); v.push(b'\n'); v }).collect();
        let mut out = Vec::new();
        serve(&input[..], &mut out, |_, _| Err("no".into()), |n| Ok(vec![format!("for {n}"), "two".into()])).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("{\"ok\":{\"len\":38}}\nfor _atrium-publisher.example.com\ntwo\n{\"err\""), "{s}");
    }

    #[test]
    fn serve_batch_answers_in_order_and_enforces_bounds() {
        let asks = [
            Ask::GetBatch { items: vec![] },
            Ask::GetBatch {
                items: (0..=MAX_BATCH)
                    .map(|i| BatchGet { url: format!("https://a/{i}"), max: 16 })
                    .collect(),
            },
            Ask::GetBatch {
                items: vec![
                    BatchGet { url: "https://a/first".into(), max: 10 },
                    BatchGet { url: "https://a/big".into(), max: 2 },
                    BatchGet { url: "http://a/bad".into(), max: 10 },
                    BatchGet { url: "https://a/last".into(), max: 10 },
                ],
            },
        ];
        let input: Vec<u8> = asks
            .iter()
            .flat_map(|a| {
                let mut v = serde_json::to_vec(a).unwrap();
                v.push(b'\n');
                v
            })
            .collect();
        let mut out = Vec::new();
        serve_with_batch(
            &input[..],
            &mut out,
            |_, _| Err("unused".into()),
            |items| {
                items
                    .iter()
                    .map(|it| Ok(it.url.as_bytes()[8..].to_vec()))
                    .collect()
            },
            |_| Ok(Vec::new()),
        )
        .unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("batch size 0 outside"), "{s}");
        assert!(s.contains(&format!("batch size {} outside", MAX_BATCH + 1)), "{s}");
        assert!(
            s.contains("{\"ok\":{\"len\":7}}\na/first{\"err\":{\"why\":\"bigger than 2 bytes\"}}\n{\"err\":{\"why\":\"not a plain https URL\"}}\n{\"ok\":{\"len\":6}}\na/last"),
            "{s}"
        );
    }
}
