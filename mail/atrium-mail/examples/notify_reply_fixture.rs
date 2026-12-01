//! Live Mail notification-Reply VM gate helper (`scripts/mail-notify-reply-vm-check.sh`).
//!
//! Subcommands:
//! - `seed <store-dir> <mail-parse-jail>`: pre-populate a JMAP account with one
//!   seen older message in INBOX (`had_mail = true`, state `"s1"`).
//! - `courier <courierd-sock> <trigger-file>`: serve `arca-courierd` + synthetic
//!   JMAP/SSE responses over a Unix socket, pushing state `"s2"` (fresh unread
//!   `Project Lunch` from `Priya`) as soon as `<trigger-file>` appears.
//! - `probe list <wm-sock>`: list all compositor surfaces via `OP_WM_ENUMERATE`.
//! - `probe click <wm-sock> <inject-sock> <dx> <dy>`: click `<dx>,<dy>` inside
//!   `org.atrium.forum-shelf` via `FRESCOD_INPUT_SOCK`.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arca_courier::schema::{Request, Response, Segment};
use mail_engine::{Engine, Parser};
use mail_store::{AccountConfig, Protocol, Reached, Store};
use mail_sync::jmap::{Client as JmapClient, Http};

const ACCOUNT: &str = "a1";
const MAILBOX: &str = "inbox";
const SESSION_URL: &str = "https://jmap.fixture.invalid/.well-known/jmap";
const API_URL: &str = "https://jmap.fixture.invalid/api";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1_796_000_000)
}

fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn rfc3339_utc(t: i64) -> String {
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let (y, m, d) = civil(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn rfc2822_utc(t: i64) -> String {
    const WDAY: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let (y, m, d) = civil(days);
    let wd = WDAY[days.rem_euclid(7) as usize];
    let mo = MON[(m - 1).clamp(0, 11) as usize];
    format!(
        "{wd}, {d:02} {mo} {y:04} {:02}:{:02}:{:02} +0000",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn old_message(ts: i64) -> Vec<u8> {
    let date = rfc2822_utc(ts);
    format!(
        "From: Sam <sam@example.org>\r\n\
         To: Reader <reader@example.org>\r\n\
         Subject: Earlier message\r\n\
         Date: {date}\r\n\
         Message-ID: <m1@fixture.invalid>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n\
         Old message already in inbox.\r\n"
    )
    .into_bytes()
}

fn fresh_message(ts: i64) -> Vec<u8> {
    let date = rfc2822_utc(ts);
    format!(
        "From: Priya <priya@example.org>\r\n\
         To: Reader <reader@example.org>\r\n\
         Subject: Project Lunch\r\n\
         Date: {date}\r\n\
         Message-ID: <m2@fixture.invalid>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n\
         Are we still on for lunch today?\r\n"
    )
    .into_bytes()
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

fn email_json(id: &str, blob_id: &str, bytes: &[u8], seen: bool, received: i64) -> String {
    let text = String::from_utf8_lossy(bytes);
    let head = &text[..text.find("\r\n\r\n").map(|i| i + 2).unwrap_or(text.len())];
    let mut headers = Vec::new();
    for line in head.split_inclusive("\r\n") {
        if let Some((n, v)) = line.split_once(':') {
            let val = v.trim_end_matches("\r\n");
            headers.push(format!(
                r#"{{"name":"{}","value":"{}"}}"#,
                json_escape(n),
                json_escape(val)
            ));
        }
    }
    let keywords = if seen { r#"{"$seen":true}"# } else { "{}" };
    format!(
        r#"{{"id":"{id}","blobId":"{blob_id}","mailboxIds":{{"{MAILBOX}":true}},"keywords":{keywords},"size":{},"receivedAt":"{}","headers":[{}]}}"#,
        bytes.len(),
        rfc3339_utc(received),
        headers.join(",")
    )
}

fn session_json() -> Vec<u8> {
    format!(
        r#"{{
            "capabilities": {{"urn:ietf:params:jmap:core": {{"maxSizeUpload": 50000000}}, "urn:ietf:params:jmap:mail": {{}}}},
            "accounts": {{"{ACCOUNT}": {{"name": "reader@example.org", "isPersonal": true, "accountCapabilities": {{"urn:ietf:params:jmap:mail": {{}}}}}}}},
            "primaryAccounts": {{"urn:ietf:params:jmap:mail": "{ACCOUNT}"}},
            "apiUrl": "{API_URL}",
            "downloadUrl": "https://jmap.fixture.invalid/download/{{accountId}}/{{blobId}}/{{name}}",
            "uploadUrl": "https://jmap.fixture.invalid/upload/{{accountId}}",
            "eventSourceUrl": "https://jmap.fixture.invalid/events?types={{types}}&closeafter={{closeafter}}&ping={{ping}}",
            "state": "s"
        }}"#
    )
    .into_bytes()
}

fn api_response(req_body: &str, m1: &[u8], t1: i64, m2: &[u8], t2: i64, triggered: bool) -> Vec<u8> {
    if req_body.contains("\"Mailbox/get\"") {
        return format!(
            r#"{{"methodResponses":[["Mailbox/get",{{"accountId":"{ACCOUNT}","state":"m1","notFound":[],"list":[{{"id":"{MAILBOX}","name":"Inbox","role":"inbox","parentId":null}}]}},"m"]],"sessionState":"s"}}"#
        )
        .into_bytes();
    }
    if req_body.contains("\"Identity/get\"") {
        return format!(
            r#"{{"methodResponses":[["Identity/get",{{"accountId":"{ACCOUNT}","state":"i1","list":[{{"id":"id1","email":"reader@example.org","name":"Reader"}}]}},"i"]],"sessionState":"s"}}"#
        )
        .into_bytes();
    }
    if req_body.contains("\"Email/changes\"") {
        let since = req_body
            .split("\"sinceState\"")
            .nth(1)
            .and_then(|s| s.split('"').nth(1))
            .unwrap_or("s1");
        if triggered && since == "s1" {
            let e2 = email_json("m2", "b2", m2, false, t2);
            return format!(
                r#"{{"methodResponses":[["Email/changes",{{"accountId":"{ACCOUNT}","oldState":"s1","newState":"s2","hasMoreChanges":false,"created":["m2"],"updated":[],"destroyed":[]}},"c"],["Email/get",{{"accountId":"{ACCOUNT}","state":"s2","list":[{e2}],"notFound":[]}},"gc"],["Email/get",{{"accountId":"{ACCOUNT}","state":"s2","list":[],"notFound":[]}},"gu"]],"sessionState":"s"}}"#
            )
            .into_bytes();
        }
        let st = if since == "s2" || triggered { "s2" } else { "s1" };
        return format!(
            r#"{{"methodResponses":[["Email/changes",{{"accountId":"{ACCOUNT}","oldState":"{since}","newState":"{st}","hasMoreChanges":false,"created":[],"updated":[],"destroyed":[]}},"c"],["Email/get",{{"accountId":"{ACCOUNT}","state":"{st}","list":[],"notFound":[]}},"gc"],["Email/get",{{"accountId":"{ACCOUNT}","state":"{st}","list":[],"notFound":[]}},"gu"]],"sessionState":"s"}}"#
        )
        .into_bytes();
    }
    if req_body.contains("\"Email/query\"") {
        let e1 = email_json("m1", "b1", m1, true, t1);
        if triggered {
            let e2 = email_json("m2", "b2", m2, false, t2);
            return format!(
                r#"{{"methodResponses":[["Email/query",{{"accountId":"{ACCOUNT}","queryState":"q2","position":0,"total":2,"ids":["m2","m1"]}},"q"],["Email/get",{{"accountId":"{ACCOUNT}","state":"s2","list":[{e2},{e1}],"notFound":[]}},"g"]],"sessionState":"s"}}"#
            )
            .into_bytes();
        }
        return format!(
            r#"{{"methodResponses":[["Email/query",{{"accountId":"{ACCOUNT}","queryState":"q1","position":0,"total":1,"ids":["m1"]}},"q"],["Email/get",{{"accountId":"{ACCOUNT}","state":"s1","list":[{e1}],"notFound":[]}},"g"]],"sessionState":"s"}}"#
        )
        .into_bytes();
    }
    if req_body.contains("\"Email/get\"") {
        let st = if triggered { "s2" } else { "s1" };
        if req_body.contains("\"ids\":[]") || req_body.contains("\"ids\": []") {
            return format!(
                r#"{{"methodResponses":[["Email/get",{{"accountId":"{ACCOUNT}","state":"{st}","list":[],"notFound":[]}},"s"]],"sessionState":"s"}}"#
            )
            .into_bytes();
        }
        let e1 = email_json("m1", "b1", m1, true, t1);
        let list = if req_body.contains("\"m2\"") {
            let e2 = email_json("m2", "b2", m2, false, t2);
            if req_body.contains("\"m1\"") {
                format!("{e2},{e1}")
            } else {
                e2
            }
        } else if req_body.contains("\"m1\"") {
            e1
        } else {
            String::new()
        };
        return format!(
            r#"{{"methodResponses":[["Email/get",{{"accountId":"{ACCOUNT}","state":"{st}","list":[{list}],"notFound":[]}},"g"]],"sessionState":"s"}}"#
        )
        .into_bytes();
    }
    br#"{"methodResponses":[],"sessionState":"s"}"#.to_vec()
}

struct SeedHttp {
    m1: Vec<u8>,
    t1: i64,
    last_api: Rc<RefCell<Vec<u8>>>,
}

impl Http for SeedHttp {
    fn get(&mut self, url: &str, max: usize) -> Result<Vec<u8>, String> {
        let body = if url == SESSION_URL {
            session_json()
        } else if url.starts_with("https://jmap.fixture.invalid/download/a1/b1/") {
            self.m1.clone()
        } else {
            return Err(format!("404 {url}"));
        };
        if body.len() > max {
            return Err("over max".into());
        }
        Ok(body)
    }

    fn post(&mut self, url: &str, _content_type: &str, body: &[u8], max: usize) -> Result<Vec<u8>, String> {
        if url != API_URL {
            return Err(format!("404 {url}"));
        }
        let s = String::from_utf8_lossy(body);
        let resp = api_response(&s, &self.m1, self.t1, &[], self.t1, false);
        *self.last_api.borrow_mut() = resp.clone();
        if resp.len() > max {
            return Err("over max".into());
        }
        Ok(resp)
    }
}

fn cmd_seed(store_dir: &Path, parse_jail: PathBuf) {
    let t1 = now_secs() - 7200;
    let m1 = old_message(t1);
    let store = Store::open(store_dir).expect("open store");
    let engine = Engine::new(store, Parser { program: parse_jail });
    let cfg = AccountConfig {
        address: "reader@example.org".into(),
        name: "Reader".into(),
        protocol: Protocol::Jmap {
            session: SESSION_URL.into(),
        },
        incoming_item: Some([1; 16]),
        outgoing_item: Some([1; 16]),
        oauth: None,
        reached: Reached::Ok { at: t1 },
    };
    let account = engine.store.add_configured(&cfg).expect("add account");
    let mut client = JmapClient::connect(
        Box::new(SeedHttp {
            m1,
            t1,
            last_api: Rc::default(),
        }),
        SESSION_URL,
    )
    .expect("connect seed jmap");
    let report = client.sync(&mut engine.sink(account)).expect("seed sync");
    println!("NOTIFY_FIXTURE_SEED_OK account={account} folders={} headers={} texts={}", report.folders, report.headers, report.texts);
}

fn serve_courier_conn(mut sock: UnixStream, trigger: PathBuf) {
    let t1 = now_secs() - 7200;
    let m1 = old_message(t1);
    let mut t2_cache: Option<(i64, Vec<u8>)> = None;

    while let Ok(Some(frame)) = arca_courier::send::read_frame(&mut sock) {
        let Ok(req) = Request::decode(&frame) else {
            let _ = arca_courier::send::write_frame(
                &mut sock,
                &Response::Refused(arca_courier::schema::Refusal::Malformed).encode(),
            );
            return;
        };
        let path = String::from_utf8_lossy(&req.path);
        if path == "/events" || path.starts_with("/events?") {
            let _ = arca_courier::send::write_frame(
                &mut sock,
                &Response::Events {
                    status: 200,
                    headers: vec![("Content-Type".into(), "text/event-stream".into())],
                }
                .encode(),
            );
            let ev1 = format!(
                "event: state\ndata: {{\"@type\":\"StateChange\",\"changed\":{{\"{ACCOUNT}\":{{\"Email\":\"s1\",\"Mailbox\":\"m1\"}}}}}}\n\n"
            );
            if arca_courier::send::write_frame(&mut sock, &Response::Event(ev1.into_bytes()).encode()).is_err() {
                return;
            }
            let mut pushed_s2 = false;
            let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
            loop {
                if !pushed_s2 && trigger.exists() {
                    let ev2 = format!(
                        "event: state\ndata: {{\"@type\":\"StateChange\",\"changed\":{{\"{ACCOUNT}\":{{\"Email\":\"s2\",\"Mailbox\":\"m1\"}}}}}}\n\n"
                    );
                    if arca_courier::send::write_frame(&mut sock, &Response::Event(ev2.into_bytes()).encode()).is_err() {
                        return;
                    }
                    eprintln!("notify_reply_fixture: pushed SSE Email state s2");
                    pushed_s2 = true;
                }
                let mut probe = [0u8; 1];
                match sock.read(&mut probe) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => return,
                }
            }
        }

        let triggered = trigger.exists();
        if triggered && t2_cache.is_none() {
            let t2 = now_secs();
            t2_cache = Some((t2, fresh_message(t2)));
        }
        let (t2, m2) = match &t2_cache {
            Some((t, m)) => (*t, m.as_slice()),
            None => (t1, &[][..]),
        };

        let body = if path == "/.well-known/jmap" {
            session_json()
        } else if path == "/api" {
            let mut req_body = Vec::new();
            for seg in &req.body {
                if let Segment::Literal(b) = seg {
                    req_body.extend_from_slice(b);
                }
            }
            let text = String::from_utf8_lossy(&req_body);
            api_response(&text, &m1, t1, m2, t2, triggered)
        } else if path.starts_with("/download/a1/b1/") {
            m1.clone()
        } else if path.starts_with("/download/a1/b2/") && triggered {
            m2.to_vec()
        } else {
            let resp = Response::Http {
                status: 404,
                headers: vec![],
                body: Vec::new(),
            };
            let _ = arca_courier::send::write_frame(&mut sock, &resp.encode());
            continue;
        };

        let resp = Response::Http {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body,
        };
        if arca_courier::send::write_frame(&mut sock, &resp.encode()).is_err() {
            return;
        }
    }
}

fn cmd_courier(sock_path: &Path, trigger: PathBuf) {
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir socket parent");
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755));
    }
    let _ = std::fs::remove_file(sock_path);
    // SAFETY: Process-wide umask change restricts the newly bound socket inode
    // to 0o600 atomically before restore; `cmd_courier` is single-threaded here.
    let old_umask = unsafe { libc::umask(0o177) };
    let bind_res = UnixListener::bind(sock_path);
    // SAFETY: Restores the caller's original umask immediately after bind(2).
    unsafe {
        libc::umask(old_umask);
    }
    let listener = bind_res.expect("bind courierd sock");
    std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600)).expect("chmod sock");
    eprintln!("notify_reply_fixture: courier listening on {}", sock_path.display());

    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("notify_reply_fixture: accept: {e}");
                continue;
            }
        };
        let Ok(req) = arca_courierd::read_request(&mut stream) else {
            let _ = arca_courierd::send_reply(&stream, arca_courierd::reply::BAD_ENDPOINT, None);
            continue;
        };
        let Some((scheme, host, port, _)) = arca_courierd::decode_request(&req) else {
            let _ = arca_courierd::send_reply(&stream, arca_courierd::reply::BAD_ENDPOINT, None);
            continue;
        };
        if scheme != arca_store::Scheme::Https || host != "jmap.fixture.invalid" || port != 443 {
            let _ = arca_courierd::send_reply(&stream, arca_courierd::reply::NO_ADDRESS, None);
            continue;
        }
        let Ok((a, b)) = UnixStream::pair() else {
            let _ = arca_courierd::send_reply(&stream, arca_courierd::reply::FAILED, None);
            continue;
        };
        if arca_courierd::send_reply(&stream, arca_courierd::reply::OK, Some(a.as_fd())).is_err() {
            continue;
        }
        let trig = trigger.clone();
        std::thread::spawn(move || serve_courier_conn(b, trig));
    }
}

fn cmd_probe(args: &[String]) -> Result<(), String> {
    match args {
        [sub, wm_sock] if sub == "list" => {
            let mut client = fresco_client::Connection::connect(wm_sock).expect("connect wm sock");
            let reply = client.wm_enumerate_all().expect("wm_enumerate_all");
            for s in reply.surfaces {
                println!(
                    "surface={} app={} uid={} role={:?} rect={},{},{},{}",
                    s.surface_id,
                    s.owner_app,
                    s.owner_uid,
                    s.role,
                    s.rect.x,
                    s.rect.y,
                    s.rect.w,
                    s.rect.h
                );
            }
            Ok(())
        }
        [sub, ..] if sub == "list" => {
            Err("usage: notify_reply_fixture probe list <wm-sock>".into())
        }
        [sub, wm_sock, inject_sock, shelf_uid, dx, dy] if sub == "click" => {
            let shelf_uid: u32 = shelf_uid
                .parse()
                .map_err(|e| format!("invalid shelf_uid '{shelf_uid}': {e}"))?;
            let dx: i32 = dx.parse().map_err(|e| format!("invalid dx '{dx}': {e}"))?;
            let dy: i32 = dy.parse().map_err(|e| format!("invalid dy '{dy}': {e}"))?;
            let mut client = fresco_client::Connection::connect(wm_sock).expect("connect wm sock");
            let reply = client.wm_enumerate_all().expect("wm_enumerate_all");
            let shelf = reply
                .surfaces
                .iter()
                .find(|s| s.owner_uid == shelf_uid && s.role == fresco_client::WmRole::Notification)
                .expect("forum-shelf Notification surface not found");
            let px = shelf.rect.x + dx;
            let py = shelf.rect.y + dy;
            let mut inj = UnixStream::connect(inject_sock).expect("connect inject sock");
            writeln!(inj, "MOVE {px} {py}").expect("MOVE");
            writeln!(inj, "BTN 1 1").expect("BTN down");
            writeln!(inj, "BTN 1 0").expect("BTN up");
            inj.flush().expect("flush");
            println!(
                "NOTIFY_FIXTURE_CLICKED {px},{py} shelf_rect={},{},{},{}",
                shelf.rect.x, shelf.rect.y, shelf.rect.w, shelf.rect.h
            );
            Ok(())
        }
        [sub, ..] if sub == "click" => Err(
            "usage: notify_reply_fixture probe click <wm-sock> <inject-sock> <shelf-uid> <dx> <dy>"
                .into(),
        ),
        _ => Err("usage: notify_reply_fixture probe <list|click> ...".into()),
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    match args {
        [_, sub, store_dir, parse_jail] if sub == "seed" => {
            cmd_seed(Path::new(store_dir), PathBuf::from(parse_jail));
            Ok(())
        }
        [_, sub, ..] if sub == "seed" => {
            Err("usage: notify_reply_fixture seed <store-dir> <mail-parse-jail>".into())
        }
        [_, sub, sock_path, trigger] if sub == "courier" => {
            cmd_courier(Path::new(sock_path), PathBuf::from(trigger));
            Ok(())
        }
        [_, sub, ..] if sub == "courier" => {
            Err("usage: notify_reply_fixture courier <courierd-sock> <trigger-file>".into())
        }
        [_, sub, rest @ ..] if sub == "probe" => cmd_probe(rest),
        _ => Err("usage: notify_reply_fixture <seed|courier|probe> ...".into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Err(err) = dispatch(&args) {
        eprintln!("notify_reply_fixture: {err}");
        std::process::exit(2);
    }
}
