//! Passwords' model (docs/spec/passwords.md §5): arcad's lists read and
//! bounded, the search, the selection, and a shown password, zeroed when
//! it is let go: after [`SHOW_FOR`], on Hide, and when the window is
//! hidden. The window is in [`ui`]; [`arca`] talks to arcad.

pub mod arca;
pub mod ui;

use std::time::{Duration, Instant};

use arca_store::codec::Reader;
use arca_store::secret::LockedBuf;
use arcad::proto::pw_op;

/// How long a shown password stays on screen.
pub const SHOW_FOR: Duration = Duration::from_secs(30);
/// The longest site or account text read from arcad.
pub const MAX_TEXT: usize = 512;

/// One sign-in (or a Recently deleted one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: [u8; 16],
    /// `https://host[:port]` or `app:<publisher>/<app id>`.
    pub site: String,
    pub account: String,
    pub created: u64,
    /// For a deleted one, when it was deleted.
    pub updated: u64,
    pub reused: bool,
    pub verify_each_use: bool,
    /// One an app keeps for one of its servers (`imaps://host:993`).
    pub app_server: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passkey {
    pub id: [u8; 16],
    pub rp: String,
    pub account: String,
    pub created: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BadAnswer {
    Short,
    TooMany,
}

fn text(r: &mut Reader<'_>) -> Result<String, BadAnswer> {
    let s = r.str(MAX_TEXT).map_err(|_| BadAnswer::Short)?;
    Ok(s.chars().filter(|c| !c.is_control() && !atrium_chrome::is_bidi_control(*c)).collect())
}

/// A page of a `PW_LIST` or `PW_DELETED` answer, and whether more follow.
pub fn parse_list(b: &[u8]) -> Result<(Vec<Entry>, bool), BadAnswer> {
    let mut r = Reader::new(b);
    let n = r.u32().map_err(|_| BadAnswer::Short)? as usize;
    if n > pw_op::MAX_LIST {
        return Err(BadAnswer::TooMany);
    }
    let truncated = r.u8().map_err(|_| BadAnswer::Short)? != 0;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let id = r.array::<16>().map_err(|_| BadAnswer::Short)?;
        let site = text(&mut r)?;
        let account = text(&mut r)?;
        let created = r.u64().map_err(|_| BadAnswer::Short)?;
        let updated = r.u64().map_err(|_| BadAnswer::Short)?;
        let flags = r.u8().map_err(|_| BadAnswer::Short)?;
        out.push(Entry {
            id,
            site,
            account,
            created,
            updated,
            reused: flags & pw_op::REUSED != 0,
            verify_each_use: flags & pw_op::VERIFY_EACH_USE != 0,
            app_server: flags & pw_op::APP_SERVER != 0,
        });
    }
    r.end().map_err(|_| BadAnswer::Short)?;
    Ok((out, truncated))
}

/// A page of a `PW_PASSKEYS` answer, and whether more follow.
pub fn parse_passkeys(b: &[u8]) -> Result<(Vec<Passkey>, bool), BadAnswer> {
    let mut r = Reader::new(b);
    let n = r.u32().map_err(|_| BadAnswer::Short)? as usize;
    if n > pw_op::MAX_LIST {
        return Err(BadAnswer::TooMany);
    }
    let more = r.u8().map_err(|_| BadAnswer::Short)? != 0;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let id = r.array::<16>().map_err(|_| BadAnswer::Short)?;
        let rp = text(&mut r)?;
        let account = text(&mut r)?;
        let created = r.u64().map_err(|_| BadAnswer::Short)?;
        out.push(Passkey { id, rp, account, created });
    }
    r.end().map_err(|_| BadAnswer::Short)?;
    Ok((out, more))
}

/// A site as people read it: the host, the app's id, or an app's server
/// as `imaps://host:993`.
pub fn site_words(site: &str) -> String {
    if let Some(h) = site.strip_prefix("https://") {
        return h.to_string();
    }
    if let Some(rest) = site.strip_prefix("app:") {
        return rest.split_once('/').map(|(_, id)| id.to_string()).unwrap_or_else(|| rest.to_string());
    }
    site.to_string()
}

/// The link scheme Passwords takes (`[[links]]` in its manifest):
/// `org.atrium.passwords:item/<32 hex>` opens it on that sign-in, as the
/// Terminal's `arca-pass show|copy` asks (passwords.md §12.3).
pub const LINK_SCHEME: &str = "org.atrium.passwords";

/// The sign-in a link opens Passwords on, if it is one.
pub fn item_link(url: &str) -> Option<[u8; 16]> {
    let rest = url.get(..LINK_SCHEME.len() + 1).filter(|p| p.eq_ignore_ascii_case(&format!("{LINK_SCHEME}:")))
        .and_then(|_| url.get(LINK_SCHEME.len() + 1..))?;
    arca_pass::parse_id(rest.strip_prefix("item/")?)
}

/// The link that opens Passwords on `id`.
pub fn link_for(id: &[u8; 16]) -> String {
    format!("{LINK_SCHEME}:item/{}", arca_pass::hex(id))
}

/// What a person types as a site: a bare host means `https://host`.
pub fn site_from_words(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    if s.starts_with("app:") {
        // App ids keep their case.
        s.to_string()
    } else {
        format!("https://{}", s.strip_prefix("https://").unwrap_or(s).to_ascii_lowercase())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    SignIns,
    Passkeys,
    Deleted,
}

/// A password in this process: in locked memory where the jail allows
/// `mlock`, else in ordinary memory (app jails swap only to GELI one-time
/// swap and write no cores, data-at-rest A3/A4), zeroed when dropped
/// either way. Its characters reach frescod as text while shown, which no
/// lock here could cover; the window is kept out of screen pictures.
pub enum Secret {
    Locked(LockedBuf),
    Plain(zeroize::Zeroizing<Vec<u8>>),
}

impl Secret {
    pub fn zeroed(n: usize) -> Option<Secret> {
        match LockedBuf::zeroed(n) {
            Ok(b) => Some(Secret::Locked(b)),
            Err(_) => Some(Secret::Plain(zeroize::Zeroizing::new(vec![0; n]))),
        }
    }

    pub fn from_slice(b: &[u8]) -> Option<Secret> {
        let mut s = Secret::zeroed(b.len())?;
        s.as_mut().copy_from_slice(b);
        Some(s)
    }

    pub fn as_mut(&mut self) -> &mut [u8] {
        match self {
            Secret::Locked(b) => b.as_mut(),
            Secret::Plain(v) => v.as_mut_slice(),
        }
    }
}

impl AsRef<[u8]> for Secret {
    fn as_ref(&self) -> &[u8] {
        match self {
            Secret::Locked(b) => b.as_ref(),
            Secret::Plain(v) => v.as_slice(),
        }
    }
}

/// A password on screen.
pub struct Shown {
    pub id: [u8; 16],
    pub value: Secret,
    pub since: Instant,
}

/// Everything the window knows.
#[derive(Default)]
pub struct Book {
    pub entries: Vec<Entry>,
    pub truncated: bool,
    pub deleted: Vec<Entry>,
    pub passkeys: Vec<Passkey>,
    pub tab: Tab,
    pub search: String,
    pub selected: Option<[u8; 16]>,
    pub shown: Option<Shown>,
}

impl Book {
    /// The rows of the current tab that match the search, sorted by site.
    /// (site, account, id, reused) rows.
    pub fn rows(&self) -> Vec<(String, String, [u8; 16], bool)> {
        let q = self.search.to_lowercase();
        let hit = |a: &str, b: &str| q.is_empty() || a.to_lowercase().contains(&q) || b.to_lowercase().contains(&q);
        let mut v: Vec<(String, String, [u8; 16], bool)> = match self.tab {
            Tab::SignIns => self.entries.iter().map(|e| (site_words(&e.site), e.account.clone(), e.id, e.reused)).collect(),
            Tab::Deleted => self.deleted.iter().map(|e| (site_words(&e.site), e.account.clone(), e.id, false)).collect(),
            Tab::Passkeys => self.passkeys.iter().map(|p| (p.rp.clone(), p.account.clone(), p.id, false)).collect(),
        };
        v.retain(|(s, a, _, _)| hit(s, a));
        v.sort_by(|a, b| (a.0.to_lowercase(), a.1.to_lowercase()).cmp(&(b.0.to_lowercase(), b.1.to_lowercase())));
        v
    }

    pub fn entry(&self, id: &[u8; 16]) -> Option<&Entry> {
        match self.tab {
            Tab::SignIns => self.entries.iter().find(|e| e.id == *id),
            Tab::Deleted => self.deleted.iter().find(|e| e.id == *id),
            Tab::Passkeys => None,
        }
    }

    pub fn chosen_entry(&self) -> Option<&Entry> {
        self.entry(self.selected.as_ref()?)
    }

    pub fn chosen_passkey(&self) -> Option<&Passkey> {
        let s = self.selected?;
        (self.tab == Tab::Passkeys).then(|| self.passkeys.iter().find(|p| p.id == s)).flatten()
    }

    /// Let go of a shown password (zeroed as it drops).
    pub fn hide(&mut self) {
        self.shown = None;
    }

    /// Hide a password shown for [`SHOW_FOR`]; whether one was.
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.shown.as_ref().is_some_and(|s| now.saturating_duration_since(s.since) >= SHOW_FOR) {
            self.hide();
            return true;
        }
        false
    }

    /// The selection goes, and the shown password with it, when its row does.
    pub fn keep_selection(&mut self) {
        let ids: Vec<[u8; 16]> = self.rows().into_iter().map(|r| r.2).collect();
        if self.selected.is_some_and(|s| !ids.contains(&s)) {
            self.selected = None;
        }
        if self.shown.as_ref().is_some_and(|s| Some(s.id) != self.selected || self.tab != Tab::SignIns) {
            self.hide();
        }
    }

    pub fn reused(&self) -> usize {
        self.entries.iter().filter(|e| e.reused).count()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use arca_store::codec::Writer;

    pub fn list_bytes(rows: &[([u8; 16], &str, &str, u8)]) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32(rows.len() as u32);
        w.u8(0);
        for (id, site, acct, flags) in rows {
            w.raw(id);
            w.str(site);
            w.str(acct);
            w.u64(1);
            w.u64(2);
            w.u8(*flags);
        }
        w.buf
    }

    #[test]
    fn lists_are_read_and_bounded() {
        let b = list_bytes(&[([1; 16], "https://mail.example.com", "ana\u{202e}", pw_op::REUSED)]);
        let (v, cut) = parse_list(&b).unwrap();
        assert!(!cut);
        assert_eq!((v[0].account.as_str(), v[0].reused), ("ana", true), "bidi control dropped");
        assert_eq!(parse_list(&b[..b.len() - 1]), Err(BadAnswer::Short));
        let mut more = b.clone();
        more.push(0);
        assert_eq!(parse_list(&more), Err(BadAnswer::Short), "trailing bytes");
        let mut huge = Writer::new();
        huge.u32(5000);
        huge.u8(0);
        assert_eq!(parse_list(&huge.buf), Err(BadAnswer::TooMany));
    }

    #[test]
    fn sites_in_words_and_back() {
        assert_eq!(site_words("https://mail.example.com"), "mail.example.com");
        assert_eq!(site_words(&format!("app:{}/org.example.mail", "07".repeat(32))), "org.example.mail");
        assert_eq!(site_from_words(" Mail.Example.com/ "), "https://mail.example.com");
        assert_eq!(site_from_words("https://h.example:8443"), "https://h.example:8443");
    }

    #[test]
    fn search_selection_and_a_shown_password() {
        let mut b = Book::default();
        b.entries = parse_list(&list_bytes(&[([1; 16], "https://mail.example.com", "ana", 0), ([2; 16], "https://bank.example.com", "bo", 0)])).unwrap().0;
        assert_eq!(b.rows().iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["bank.example.com", "mail.example.com"]);
        b.search = "MAIL".into();
        assert_eq!(b.rows().len(), 1);
        b.selected = Some([1; 16]);
        let t0 = Instant::now();
        b.shown = Some(Shown { id: [1; 16], value: Secret::from_slice(b"pw").unwrap(), since: t0 });
        assert!(!b.expire(t0 + Duration::from_secs(29)));
        assert!(b.expire(t0 + SHOW_FOR), "30 s on screen at most");
        assert!(b.shown.is_none());
        b.shown = Some(Shown { id: [1; 16], value: Secret::from_slice(b"pw").unwrap(), since: t0 });
        b.search = "bank".into();
        b.keep_selection();
        assert_eq!((b.selected, b.shown.is_some()), (None, false), "searched out of view: unselected and hidden");
    }
}
