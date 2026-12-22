//! A workspace's `arca-pass` asks (passwords.md §12): what
//! `/atrium/bin/arca-pass` may ask its Terminal, the words the Terminal
//! shows for it, the arcad op it becomes, and the answer the Terminal types
//! back.
//!
//! The request is `ESC ] 7770 ; pass ; <words> BEL`, words one of
//! `list`, `list-json`, `new SITE ACCOUNT`, `delete ITEM`, `show ITEM`,
//! `copy ITEM` and `more`. ITEM is an id from `list` (32 hex). Words that
//! are not exactly canonical are refused, never repaired: what the person
//! is shown is what arcad gets.
//!
//! An answer is frames, each one OSC on one line, `ESC ] 7770 ; ok ;
//! <status> ; <left> ; <token> ; <base64> BEL CR`, with nothing else
//! outside the frame. The first frame carries no data: it is typed when
//! arcad answers, perhaps long after the press, to whoever reads the pty
//! then. Each data frame (at most [`CHUNK`] bytes, so one line fits a pty's
//! canonical input queue) is typed only in answer to `more <token>` (no
//! press: the person already said yes to the whole answer), so only a
//! program that read the first frame and speaks this protocol gets data;
//! the token is random per answer. The Terminal sends a frame
//! only while the pty has ECHO off and ICANON on, as the script sets it (a
//! shell's line editor runs with ICANON off), and while the foreground
//! process group is still the one that asked: a password prompt that takes
//! over the pty gets nothing.
//!
//! No dependencies, so the Terminal, stoa-term and arcad's tests share it.

/// The arcad ops and limits these asks use (`arcad::proto::pw_op`,
/// `arca_store::caps`); arcad's tests check that they match.
pub mod wire {
    pub const PW_LIST: u16 = 0x100;
    pub const PW_SET: u16 = 0x102;
    pub const PW_DELETE: u16 = 0x103;
    pub const REUSED: u8 = 1;
    pub const VERIFY_EACH_USE: u8 = 2;
    pub const APP_SERVER: u8 = 4;
    pub const MAX_LIST: usize = 4096;
    pub const HOST: usize = 253;
    pub const ACCOUNT: usize = 512;
    pub const APP_ID: usize = 255;
    /// arcad's `status::OK`.
    pub const OK: u8 = 0;
}

/// The longest request words taken (bytes), as stoa-term's `ASK_MAX`.
pub const MAX_WORDS: usize = 256;

/// The most bytes of answer one frame carries (before base64): a frame is
/// then under 1100 bytes, well inside a FreeBSD pty's input queue (1920 at
/// the default 9600 speed).
pub const CHUNK: usize = 768;

/// The longest site text in a list row (`app:` + 64 hex + `/` + an app id).
const SITE_MAX: usize = 4 + 64 + 1 + wire::APP_ID;

/// An item's id.
pub type Id = [u8; 16];

/// What a workspace asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassOp {
    /// The sign-ins, as tab-separated text or JSON.
    List { json: bool },
    /// A new sign-in with a generated password.
    New { site: String, account: String },
    Delete(Id),
    /// Open Passwords on this sign-in (its own Show and Copy do the rest).
    Show(Id),
    Copy(Id),
    /// The next frame of the answer with this token.
    More(Id),
}

impl PassOp {
    /// From the request's words; `None` unless they are canonical.
    pub fn parse(words: &[u8]) -> Option<PassOp> {
        if words.len() > MAX_WORDS {
            return None;
        }
        let s = std::str::from_utf8(words).ok()?;
        let mut it = s.split(' ');
        let op = it.next()?;
        let (a, b) = (it.next(), it.next());
        if it.next().is_some() {
            return None;
        }
        Some(match (op, a, b) {
            ("list", None, None) => PassOp::List { json: false },
            ("list-json", None, None) => PassOp::List { json: true },
            ("more", Some(t), None) => PassOp::More(parse_id(t)?),
            ("delete", Some(i), None) => PassOp::Delete(parse_id(i)?),
            ("show", Some(i), None) => PassOp::Show(parse_id(i)?),
            ("copy", Some(i), None) => PassOp::Copy(parse_id(i)?),
            ("new", Some(site), Some(account)) => {
                // Only the canonical spelling: shown as given, saved as shown.
                if canonical_site(site)? != site || !valid_account(account) {
                    return None;
                }
                PassOp::New { site: site.into(), account: account.into() }
            }
            _ => return None,
        })
    }

    /// The words again (`parse(words()) == self`).
    pub fn words(&self) -> String {
        match self {
            PassOp::List { json: false } => "list".into(),
            PassOp::List { json: true } => "list-json".into(),
            PassOp::More(t) => format!("more {}", hex(t)),
            PassOp::Delete(id) => format!("delete {}", hex(id)),
            PassOp::Show(id) => format!("show {}", hex(id)),
            PassOp::Copy(id) => format!("copy {}", hex(id)),
            PassOp::New { site, account } => format!("new {site} {account}"),
        }
    }

    /// Whether this needs the person's press (`more` is part of an answer
    /// they already said yes to).
    pub fn pressed(&self) -> bool {
        !matches!(self, PassOp::More(_))
    }

    /// What the person is asked, and the button that says yes. An item is
    /// never named here: arcad's sheet (or Passwords) names it next, from
    /// the store, so a workspace can't dress one item up as another.
    pub fn question(&self, ws: &str) -> (String, &'static str) {
        match self {
            PassOp::List { .. } => (format!("{ws} asks to list your sign-ins (sites and accounts, no passwords)"), "List"),
            PassOp::New { site, account } => {
                (format!("{ws} asks to save a new sign-in for {site} as {account}, with a new generated password"), "Save")
            }
            PassOp::Delete(_) => (format!("{ws} asks to delete a sign-in (you'll see which next)"), "Delete"),
            PassOp::Show(_) | PassOp::Copy(_) => (format!("{ws} asks to open a sign-in in Passwords (you'll see which there)"), "Open Passwords"),
            PassOp::More(_) => (String::new(), ""),
        }
    }

    /// The arcad op and body, for the ops arcad answers.
    pub fn request(&self) -> Option<(u16, Vec<u8>)> {
        match self {
            // The first page: a workspace's press is for one answer.
            PassOp::List { .. } => Some((wire::PW_LIST, Vec::new())),
            PassOp::Delete(id) => Some((wire::PW_DELETE, id.to_vec())),
            PassOp::New { site, account } => {
                let mut b = vec![1u8];
                put_str(&mut b, site);
                put_str(&mut b, account);
                b.push(2); // generate
                Some((wire::PW_SET, b))
            }
            PassOp::Show(_) | PassOp::Copy(_) | PassOp::More(_) => None,
        }
    }
}

/// An item id as `list` prints it: 32 lowercase hex.
pub fn parse_id(s: &str) -> Option<Id> {
    let b = s.as_bytes();
    if b.len() != 32 || !b.iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c)) {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, o) in id.iter_mut().enumerate() {
        *o = (nibble(b[2 * i])? << 4) | nibble(b[2 * i + 1])?;
    }
    Some(id)
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A site as arcad spells it (`recipient_text` of `parse_recipient`):
/// `https://host` (`:port` unless 443) for a lowercase DNS name, or
/// `app:<64 hex>/<app id>`. A bare host means `https://host`. arcad still
/// refuses public suffixes.
pub fn canonical_site(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix("app:") {
        let (h, app) = rest.split_once('/')?;
        let ok = h.len() == 64 && h.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && !app.is_empty() && app.len() <= wire::APP_ID
            && app.bytes().all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c));
        return ok.then(|| s.to_string());
    }
    let rest = s.strip_prefix("https://").unwrap_or(s);
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => {
            if p.is_empty() || p.len() > 5 || !p.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            (h, p.parse::<u16>().ok().filter(|&p| p != 0)?)
        }
        None => (rest, 443),
    };
    if !valid_host(host) {
        return None;
    }
    Some(if port == 443 { format!("https://{host}") } else { format!("https://{host}:{port}") })
}

/// A lowercase DNS name, as Arca's store takes one (no IPv4 literal).
fn valid_host(h: &str) -> bool {
    if h.is_empty() || h.len() > wire::HOST || h.starts_with('.') || h.ends_with('.') {
        return false;
    }
    if !h.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.') {
        return false;
    }
    if h.split('.').any(|l| l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-')) {
        return false;
    }
    !h.rsplit('.').next().is_some_and(|l| l.bytes().all(|c| c.is_ascii_digit()))
}

/// An account for `new`: one word of text, no control or
/// direction-changing characters, at most arcad's cap.
pub fn valid_account(a: &str) -> bool {
    !a.is_empty() && a.len() <= wire::ACCOUNT && a.chars().all(|c| !c.is_control() && !c.is_whitespace() && !is_bidi_control(c))
}

/// The characters that change the direction text reads in
/// (`atrium_chrome::is_bidi_control`).
pub fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Store text as it is printed in the person's terminal: no control or
/// direction-changing characters (a site or account can't move the cursor,
/// end a field, or reorder what's shown).
pub fn clean(s: &str) -> String {
    s.chars().filter(|&c| !c.is_control() && !is_bidi_control(c)).collect()
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    // Callers bound `s` (MAX_WORDS), so it fits a u32.
    b.extend_from_slice(&(s.len() as u32).to_le_bytes());
    b.extend_from_slice(s.as_bytes());
}

/// A sign-in, as `PW_LIST` answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: Id,
    pub site: String,
    pub account: String,
    pub created: u64,
    pub updated: u64,
    pub flags: u8,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self, cap: usize) -> Option<&'a str> {
        let n = usize::try_from(self.u32()?).ok()?;
        if n > cap {
            return None;
        }
        std::str::from_utf8(self.take(n)?).ok()
    }
}

/// A `PW_LIST` page: its rows and whether more follow. `None` for an
/// answer that isn't one (too many rows, a field over its cap, trailing
/// bytes).
pub fn parse_list(b: &[u8]) -> Option<(Vec<Row>, bool)> {
    let mut r = Reader(b);
    let n = usize::try_from(r.u32()?).ok()?;
    if n > wire::MAX_LIST {
        return None;
    }
    let more = r.u8()? != 0;
    let mut rows = Vec::with_capacity(n);
    for _ in 0..n {
        let id: Id = r.take(16)?.try_into().ok()?;
        let site = r.str(SITE_MAX)?.to_string();
        let account = r.str(wire::ACCOUNT)?.to_string();
        let (created, updated, flags) = (r.u64()?, r.u64()?, r.u8()?);
        rows.push(Row { id, site, account, created, updated, flags });
    }
    r.0.is_empty().then_some((rows, more))
}

fn flag_words(f: u8) -> String {
    let mut w: Vec<&str> = Vec::new();
    if f & wire::REUSED != 0 {
        w.push("reused");
    }
    if f & wire::VERIFY_EACH_USE != 0 {
        w.push("verify-each-use");
    }
    if f & wire::APP_SERVER != 0 {
        w.push("app-server");
    }
    if w.is_empty() { "-".into() } else { w.join(",") }
}

/// The list as `arca-pass list` prints it: `ITEM<TAB>SITE<TAB>ACCOUNT<TAB>FLAGS`
/// per line. A list cut at one answer is answered with [`TRUNCATED`].
pub fn list_text(rows: &[Row]) -> Vec<u8> {
    let mut out = String::new();
    for r in rows {
        out.push_str(&format!("{}\t{}\t{}\t{}\n", hex(&r.id), clean(&r.site), clean(&r.account), flag_words(r.flags)));
    }
    out.into_bytes()
}

/// The status of a list that has more sign-ins than one answer holds:
/// the rows still go to stdout, the script says so on stderr and exits
/// with it, so a partial list is never taken for the whole.
pub const TRUNCATED: u8 = 100;

/// The list as `arca-pass list --json` prints it.
pub fn list_json(rows: &[Row], more: bool) -> Vec<u8> {
    let items: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{{\"id\":\"{}\",\"site\":{},\"account\":{},\"created\":{},\"updated\":{},\"reused\":{},\"verify_each_use\":{},\"app_server\":{}}}",
                hex(&r.id),
                json_str(&clean(&r.site)),
                json_str(&clean(&r.account)),
                r.created,
                r.updated,
                r.flags & wire::REUSED != 0,
                r.flags & wire::VERIFY_EACH_USE != 0,
                r.flags & wire::APP_SERVER != 0
            )
        })
        .collect();
    format!("{{\"sign_ins\":[{}],\"truncated\":{}}}\n", items.join(","), more).into_bytes()
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// What arcad's status means, for the script to print.
pub fn status_words(status: u8) -> &'static str {
    match status {
        0 => "done",
        1 => "not allowed, or no such sign-in",
        2 => "Arca is locked",
        3 => "not confirmed",
        4 => "arcad didn't take the request",
        6 => "Arca is full",
        10 => "that sign-in already exists",
        12 => "not supported in this workspace's persona yet",
        TRUNCATED => "more sign-ins than one answer holds; open Passwords to see them all",
        _ => "Arca refused",
    }
}

/// The frames of an answer, each `ESC ] 7770 ; ok ; status ; left ; token ;
/// base64 BEL CR`: first one with no data, whose `left` counts the rest,
/// then `body` in [`CHUNK`]s.
pub fn frames(status: u8, token: &Id, body: &[u8]) -> Vec<Vec<u8>> {
    let parts: Vec<&[u8]> = body.chunks(CHUNK).collect();
    let n = parts.len();
    let frame = |left: usize, p: &[u8]| format!("\x1b]7770;ok;{status};{left};{};{}\x07\r", hex(token), base64(p)).into_bytes();
    std::iter::once(frame(n, &[])).chain(parts.into_iter().enumerate().map(|(i, p)| frame(n - 1 - i, p))).collect()
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn base64(b: &[u8]) -> String {
    let mut o = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let v = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            if k <= c.len() {
                o.push(char::from(B64[((v >> (18 - 6 * k)) & 63) as usize]));
            } else {
                o.push('=');
            }
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_canonical_or_refused() {
        for ok in ["list", "list-json", "more 0123456789abcdef0123456789abcdef", "delete 00112233445566778899aabbccddeeff", "new https://example.org me@x.org", "new https://a.example:8443 bob"] {
            let op = PassOp::parse(ok.as_bytes()).unwrap_or_else(|| panic!("{ok}"));
            assert_eq!(op.words(), ok);
        }
        let app = format!("new app:{}/org.example.app me", "ab".repeat(32));
        assert!(PassOp::parse(app.as_bytes()).is_some());
        for bad in [
            "list ", " list", "list x", "delete 00112233445566778899AABBCCDDEEFF", "delete 0011", "new example.org me",
            "new https://Example.org me", "new https://example.org:443 me", "new https://example.org/ me",
            "new https://example.org me\u{202E}gro", "new https://example.org me\tx", "new https://example.org",
            "new https://1.2.3.4 me", "new https://example.org:0 me", "new https://-a.org me", "pass list",
            "new https://example.org a b", "more",
        ] {
            assert_eq!(PassOp::parse(bad.as_bytes()), None, "{bad:?}");
        }
        assert_eq!(PassOp::parse(&[b'l'; MAX_WORDS + 1]), None);
    }

    #[test]
    fn sites_are_spelled_as_arcad_spells_them() {
        assert_eq!(canonical_site("example.org").as_deref(), Some("https://example.org"));
        assert_eq!(canonical_site("https://example.org:443").as_deref(), Some("https://example.org"));
        assert_eq!(canonical_site("example.org:8443").as_deref(), Some("https://example.org:8443"));
        assert_eq!(canonical_site("EXAMPLE.org"), None);
        assert_eq!(canonical_site("http://example.org"), None);
        assert_eq!(canonical_site("https://example.org:99999"), None);
    }

    #[test]
    fn the_question_never_names_an_item() {
        let id = [0xab; 16];
        for op in [PassOp::Delete(id), PassOp::Show(id), PassOp::Copy(id)] {
            let (q, _) = op.question("dev");
            assert!(!q.contains("abab"), "{q}");
            assert!(q.starts_with("dev asks to "));
        }
    }

    fn row(site: &str, account: &str, flags: u8) -> Vec<u8> {
        let mut b = vec![7u8; 16];
        put_str(&mut b, site);
        put_str(&mut b, account);
        b.extend_from_slice(&5u64.to_le_bytes());
        b.extend_from_slice(&6u64.to_le_bytes());
        b.push(flags);
        b
    }

    #[test]
    fn lists_parse_and_print_without_control_characters() {
        let mut b = 2u32.to_le_bytes().to_vec();
        b.push(1);
        b.extend(row("https://a.example", "me\n\x1b[2Jx", 1));
        b.extend(row("https://b.example", "\u{202E}evil", 0));
        let (rows, more) = parse_list(&b).expect("parses");
        assert!(more);
        assert_eq!(rows.len(), 2);
        let t = String::from_utf8(list_text(&rows)).expect("utf-8");
        assert_eq!(t.lines().count(), 2);
        assert!(t.contains("07070707070707070707070707070707\thttps://a.example\tme[2Jx\treused\n"), "{t}");
        assert!(!t.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || is_bidi_control(c)));
        let j = String::from_utf8(list_json(&rows, more)).expect("utf-8");
        assert!(j.contains("\"account\":\"me[2Jx\"") && j.contains("\"truncated\":true"), "{j}");
        // Trailing bytes, and a count over the cap, are refused.
        let mut t2 = b.clone();
        t2.push(0);
        assert_eq!(parse_list(&t2), None);
        let mut big = (wire::MAX_LIST as u32 + 1).to_le_bytes().to_vec();
        big.push(0);
        assert_eq!(parse_list(&big), None);
        assert_eq!(parse_list(&b[..b.len() - 1]), None);
    }

    #[test]
    fn frames_are_one_line_each_with_nothing_outside() {
        let body: Vec<u8> = (0..=255u8).cycle().take(CHUNK * 2 + 5).collect();
        let tok = [0x5a; 16];
        let fs = frames(0, &tok, &body);
        assert_eq!(fs.len(), 4);
        assert_eq!(fs[0], format!("\x1b]7770;ok;0;3;{};\x07\r", hex(&tok)).into_bytes(), "the first frame has no data");
        let mut back = Vec::new();
        for (i, f) in fs.iter().enumerate() {
            let head = format!("\x1b]7770;ok;0;{};{};", 3 - i, hex(&tok));
            assert!(f.starts_with(head.as_bytes()));
            assert!(f.ends_with(b"\x07\r"));
            let inner = &f[head.len()..f.len() - 2];
            // Inside the frame: base64 only, so no newline, no control byte.
            assert!(inner.iter().all(|c| B64.contains(c) || *c == b'='));
            assert!(f.len() < 1100);
            back.extend(unbase64(inner));
        }
        assert_eq!(back, body);
        assert_eq!(frames(3, &[0; 16], b""), vec![format!("\x1b]7770;ok;3;0;{};\x07\r", "0".repeat(32)).into_bytes()]);
    }

    fn unbase64(s: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for q in s.chunks(4) {
            let mut v = 0u32;
            let mut n = 0;
            for &c in q {
                v <<= 6;
                if c != b'=' {
                    v |= B64.iter().position(|&x| x == c).unwrap() as u32;
                    n += 1;
                }
            }
            let bytes = v.to_be_bytes();
            out.extend_from_slice(&bytes[1..n]);
        }
        out
    }

    #[test]
    fn bodies_are_arcads() {
        let op = PassOp::parse(b"new https://example.org me").unwrap();
        let (code, b) = op.request().unwrap();
        assert_eq!(code, wire::PW_SET);
        assert_eq!(b[0], 1);
        assert_eq!(*b.last().unwrap(), 2);
        assert_eq!(PassOp::Show([0; 16]).request(), None);
        assert_eq!(PassOp::More([0; 16]).request(), None);
        assert!(!PassOp::More([0; 16]).pressed());
    }
}
