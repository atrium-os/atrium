//! The install sheet's state (opifex.md §7.1): the app's name, what it is,
//! where it comes from, what it may do in plain words (the ones that reach
//! beyond its window marked), its size, and *Install* · *Not now*. `view`
//! draws it and opifex-sheetd runs it. *Install* counts only once frescod
//! has counted its press (`PROMPT`, self-spent: the rows are the guard).

use opifex::proto::Described;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Install,
    RebuildFromSource,
    NotNow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Do {
    Nothing,
    Redraw,
    NextPage,
    /// Spend `token` with frescod; if it counts, perform the pending approval action
    /// (`Install` or `RebuildFromSource`).
    Spend { token: [u8; 16] },
    Done(Outcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Install,
    RebuildFromSource,
    NotNow,
}

pub const ROWS: [Row; 2] = [Row::Install, Row::NotNow];
pub const ROWS_WITH_REBUILD: [Row; 3] = [Row::Install, Row::RebuildFromSource, Row::NotNow];

/// How a line of text is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Body,
    Quiet,
    Marked,
}

/// A catalog someone asks to add (opifex.md §6.5): its name, where it is
/// served, and its root.toml's hash (what the press approves).
#[derive(Debug, Clone, PartialEq)]
pub struct Adding {
    pub name: String,
    pub url: String,
    pub root_sha256: String,
    pub warning: String,
}

#[derive(Debug, Clone)]
pub struct Sheet {
    pub app: Described,
    /// Set when the sheet asks about adding a catalog, not an app.
    pub adding: Option<Adding>,
    /// Sanitized, bounded summary of signed `[release.source]` provenance
    /// (`docs/spec/opifex.md` §10.5), populated from `app.source_summary`.
    pub source_summary: Option<String>,
    page: usize,
    pub focus: usize,
    pending: Outcome,
    pub notice: Option<&'static str>,
}

impl Sheet {
    pub fn new(app: Described) -> Sheet {
        let source_summary = app
            .source_summary
            .as_deref()
            .and_then(opifex::proto::sanitize_source_summary);
        let mut sheet = Sheet {
            app,
            adding: None,
            source_summary,
            page: 0,
            focus: 1,
            pending: Outcome::Install,
            notice: None,
        };
        // Not now is always the default: Enter alone never installs or rebuilds.
        sheet.focus = sheet.not_now_index();
        sheet
    }

    pub fn catalog(a: Adding) -> Sheet {
        Sheet {
            app: Described::default(),
            adding: Some(a),
            source_summary: None,
            page: 0,
            focus: 1,
            pending: Outcome::Install,
            notice: None,
        }
    }

    /// Override the displayed source provenance line, sanitizing and bounding it.
    pub fn with_source_summary(mut self, summary: Option<&str>) -> Sheet {
        self.source_summary = summary.and_then(opifex::proto::sanitize_source_summary);
        self.focus = self.not_now_index();
        self.pending = Outcome::Install;
        self
    }

    /// Whether this sheet offers the interactive *Rebuild from source* row.
    pub fn can_rebuild_from_source(&self) -> bool {
        self.adding.is_none()
            && !self.app.local
            && !self.runtime_only()
            && self.app.kind == "app"
            && self
                .source_summary
                .as_deref()
                .and_then(opifex::proto::sanitize_source_summary)
                .is_some()
    }

    /// Action rows shown on this sheet, top down.
    /// Keeps the exact 2-row `[Install, NotNow]` layout unless signed source
    /// provenance is available on a non-local, non-runtime-only catalog install.
    pub fn rows(&self) -> &'static [Row] {
        if self.can_rebuild_from_source() {
            &ROWS_WITH_REBUILD
        } else {
            &ROWS
        }
    }

    /// Index of `Row::NotNow` in [`Sheet::rows`] (always the default focus).
    pub fn not_now_index(&self) -> usize {
        self.rows().len().saturating_sub(1)
    }

    /// The sanitized source provenance line shown for a release, if applicable.
    pub fn source_line(&self) -> Option<String> {
        if self.adding.is_some() || self.runtime_only() {
            return None;
        }
        // Always re-sanitize on read so direct mutation of `source_summary`
        // cannot inject control characters, ANSI escapes, or unbounded text.
        let sanitized = self
            .source_summary
            .as_deref()
            .and_then(opifex::proto::sanitize_source_summary);
        if self.app.local {
            sanitized
        } else {
            Some(sanitized.unwrap_or_else(|| opifex::proto::SOURCE_NOT_PUBLISHED.to_string()))
        }
    }

    /// The window's title.
    pub fn window_title(&self) -> &'static str {
        if self.adding.is_some() { "Add a catalog" } else { "Install" }
    }

    pub fn update(&self) -> bool {
        self.app.installed.is_some()
    }

    pub fn title(&self) -> String {
        if let Some(a) = &self.adding {
            return format!("Add the catalog {}?", a.name);
        }
        let name = if self.app.name.is_empty() { &self.app.id } else { &self.app.name };
        if self.runtime_only() {
            return format!("Update shared runtimes for {name}?");
        }
        if self.app.local && self.app.installed.as_deref() == Some(&self.app.latest) {
            return format!("Replace {name} from this file?");
        }
        if self.update() {
            format!("Update {name} to {}?", self.app.latest)
        } else {
            format!("Install {name}?")
        }
    }

    fn runtime_only(&self) -> bool {
        self.app.runtime_only
    }

    const PAGE_LINES: usize = 10;

    pub fn lines(&self) -> Vec<(String, Tone)> {
        let lines = self.body();
        if self.app.runtime_updates.is_empty() { return lines; }
        let start = page_start_index(self.page, Self::PAGE_LINES);
        lines.into_iter().skip(start).take(Self::PAGE_LINES).collect()
    }

    fn more(&self) -> bool {
        !self.app.runtime_updates.is_empty() && page_has_more(self.page, Self::PAGE_LINES, self.body().len())
    }

    fn body(&self) -> Vec<(String, Tone)> {
        let mut v = Vec::new();
        if let Some(c) = &self.adding {
            v.push((format!("From {}", c.url), Tone::Quiet));
            v.push((c.warning.clone(), Tone::Marked));
            v.push(("Its apps will be offered to you only. Nothing is installed until you ask for an app.".into(), Tone::Body));
            let short: String = c.root_sha256.chars().take(16).collect();
            v.push((format!("Its keys: {short}"), Tone::Quiet));
            if let Some(n) = self.notice {
                v.push((n.into(), Tone::Marked));
            }
            return v;
        }
        let a = &self.app;
        if !a.description.is_empty() {
            v.push((a.description.clone(), Tone::Body));
        }
        if self.runtime_only() {
            v.push((format!("App {} · version {}", a.id, a.latest), Tone::Quiet));
        } else if a.local {
            let key: String = a.publisher.chars().take(12).collect();
            v.push((format!("{} {} from a file, signed by key {key}", a.id, a.latest), Tone::Quiet));
            if a.runtime_updates.is_empty() {
                v.push(("Not from a catalog: it won't update by itself. Install it only if you know where the file came from.".into(), Tone::Marked));
            } else {
                v.push(("Install this app from a file. Its delegated libraries update from their catalogs.".into(), Tone::Marked));
            }
        } else if a.third_party {
            let who = if a.publisher_domains.is_empty() { a.publisher_name.clone() }
                      else { format!("{} ({})", a.publisher_name, a.publisher_domains.join(", ")) };
            v.push((format!("{} {} from {who}, in the {} catalog you added", a.id, a.latest, a.catalog), Tone::Quiet));
            v.push(("Atrium has not reviewed this catalog's apps.".into(), Tone::Marked));
        } else {
            let key: String = a.publisher.chars().take(12).collect();
            v.push((format!("{} {} from the {} catalog, signed by key {key}", a.id, a.latest, a.catalog), Tone::Quiet));
        }
        if let Some(src) = self.source_line() {
            v.push((src, Tone::Quiet));
        }
        if a.recovered {
            v.push(("Its publisher lost its key, and the catalog's owners replaced it. Check this update is one you expect.".into(), Tone::Marked));
        }
        if let Some(old) = &a.installed {
            v.push((format!("You have {old}."), Tone::Quiet));
        }
        // An update shows only what it adds: the rest was agreed to already.
        let (head, list) = if self.update() { ("It now also asks to:", &a.added) } else { ("It may:", &a.capabilities) };
        if a.kind == "font" {
            v.push(("Fonts run nothing and see nothing; every app can draw with them.".into(), Tone::Body));
        } else if self.update() && list.is_empty() {
            v.push(("It asks for nothing new.".into(), Tone::Body));
        } else if list.is_empty() {
            v.push(("It may use nothing beyond its own window.".into(), Tone::Body));
        } else {
            v.push((head.into(), Tone::Body));
            for c in list {
                let (w, risky) = crate::words(c);
                v.push((format!("  {w}"), if risky { Tone::Marked } else { Tone::Body }));
            }
        }
        if !a.runtime_updates.is_empty() {
            v.push(("Selected shared runtimes".into(), Tone::Body));
            v.extend(a.runtime_updates.iter().cloned().map(|line| (line,Tone::Marked)));
        }
        v.push((format!("{} to download.", crate::size(a.archive_size)), Tone::Quiet));
        if let Some(n) = self.notice {
            v.push((n.into(), Tone::Marked));
        }
        if a.runtime_updates.is_empty() { return v; }
        // Keep every character of a catalog identity or exact pin visible within the fixed sheet width.
        let mut wrapped = Vec::new();
        for (line,tone) in v {
            let mut chars = line.chars().peekable();
            while chars.peek().is_some() {
                wrapped.push((chars.by_ref().take(48).collect(),tone));
            }
        }
        wrapped
    }

    pub fn label(&self, r: Row) -> &'static str {
        if r == Row::Install && self.more() { return "Continue"; }
        match (r, self.update()) {
            (Row::Install, _) if self.adding.is_some() => "Add",
            (Row::Install, false) => "Install",
            (Row::Install, true) => "Update",
            (Row::RebuildFromSource, _) => "Rebuild from source",
            (Row::NotNow, _) => "Not now",
        }
    }

    pub fn press(&mut self, i: usize, token: [u8; 16]) -> Do {
        match self.rows().get(i).copied() {
            Some(Row::Install) => {
                self.pending = Outcome::Install;
                Do::Spend { token }
            }
            Some(Row::RebuildFromSource) => {
                if self.more() {
                    return Do::Nothing;
                }
                self.pending = Outcome::RebuildFromSource;
                Do::Spend { token }
            }
            Some(Row::NotNow) => {
                self.pending = Outcome::Install;
                Do::Done(Outcome::NotNow)
            }
            None => Do::Nothing,
        }
    }

    /// What frescod said of the press on Install or Rebuild from source.
    pub fn spent(&mut self, counted: bool) -> Do {
        if counted && self.more() {
            self.page += 1;
            self.focus = self.not_now_index();
            self.pending = Outcome::Install;
            Do::NextPage
        } else if counted {
            let outcome = if self.pending == Outcome::RebuildFromSource && self.can_rebuild_from_source() {
                Outcome::RebuildFromSource
            } else {
                Outcome::Install
            };
            self.pending = Outcome::Install;
            Do::Done(outcome)
        } else {
            self.notice = Some("That press didn't count: the sheet was covered or had just moved. Press again.");
            Do::Redraw
        }
    }

    pub fn key(&mut self, k: Key, token: [u8; 16]) -> Do {
        let rows = self.rows();
        let n = rows.len();
        let cur = if n == 0 { 0 } else { self.focus.min(n - 1) };
        match k {
            Key::Up => {
                self.focus = step_row_focus(cur, n, false);
                Do::Redraw
            }
            Key::Down | Key::Tab => {
                self.focus = step_row_focus(cur, n, true);
                Do::Redraw
            }
            // frescod counts a key for PROMPT only if it is Enter.
            Key::Enter => self.press(cur, token),
            Key::Space if rows.get(cur) == Some(&Row::NotNow) => Do::Done(Outcome::NotNow),
            Key::Escape => Do::Done(Outcome::NotNow),
            Key::Space | Key::Other => Do::Nothing,
        }
    }
}

#[inline]
pub(crate) fn page_start_index(page: usize, page_lines: usize) -> usize {
    page.saturating_mul(page_lines)
}

#[inline]
pub(crate) fn page_has_more(page: usize, page_lines: usize, total_lines: usize) -> bool {
    page.saturating_add(1).saturating_mul(page_lines) < total_lines
}

#[inline]
pub(crate) fn step_row_focus(cur: usize, len: usize, down: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let clamped = cur.min(len - 1);
    if down {
        if clamped + 1 >= len { 0 } else { clamped + 1 }
    } else if clamped == 0 {
        len - 1
    } else {
        clamped - 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Tab,
    Enter,
    Space,
    Escape,
    Other,
}

impl Key {
    /// From a HID usage (page 7).
    pub fn from_hid(hid: u16) -> Key {
        match hid {
            0x52 => Key::Up,
            0x51 => Key::Down,
            0x2B => Key::Tab,
            0x28 | 0x58 => Key::Enter,
            0x2C => Key::Space,
            0x29 => Key::Escape,
            _ => Key::Other,
        }
    }
}

#[cfg(test)]
pub(crate) fn described(installed: Option<&str>) -> Described {
    Described {
        id: "org.atrium.hello".into(), kind: "app".into(), name: "Hello".into(), description: "Says hello".into(),
        latest: "1.1".into(), publisher: "0123456789abcdef0123".into(), catalog: "Atrium".into(),
        capabilities: vec!["clipboard".into(), "network".into()], archive_size: 2_500_000,
        installed: installed.map(Into::into), manifest_sha256: "ab".repeat(32), added: vec![],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rebuilt_file_identifies_the_app_and_signer_at_the_same_version() {
        let app = Described { local:true, runtime_updates:vec!["codec 1".into()], ..described(Some("1.1")) };
        let sheet = Sheet::new(app);
        assert!(sheet.title().starts_with("Replace Hello from this file"));
        assert!(sheet.lines().iter().any(|(l,_)| l.contains("from a file, signed by key")));
    }

    #[test]
    fn every_runtime_authority_is_visible_before_the_install_press() {
        let pin = "0a".repeat(32);
        let catalog = "1f".repeat(32);
        let id = format!("com.example.{}", "decoder".repeat(15));
        let authority = format!("runtime:{id} from pub:0123456789abcdef in sha256:{catalog} (ABI codec-1, {pin})");
        let mut app = described(None);
        app.runtime_updates = vec!["org.atrium.codec 1.0".into(); 16];
        app.capabilities = vec![authority.clone()];
        let mut sheet = Sheet::new(app);
        let mut text = String::new();
        for _ in 0..16 {
            for (line,_) in sheet.lines() { assert!(line.chars().count() <= 48); text.push_str(&line); }
            if sheet.label(Row::Install) != "Continue" { break; }
            assert_eq!(sheet.press(0,[1;16]), Do::Spend{token:[1;16]});
            assert_eq!(sheet.spent(true), Do::NextPage);
        }
        assert!(text.contains(&pin) && text.contains(&catalog) && text.contains(&id));
        assert_eq!(text.matches("org.atrium.codec 1.0").count(),16);
        assert_eq!(sheet.press(0,[1;16]), Do::Spend{token:[1;16]});
    }


    #[test]
    fn install_counts_only_with_its_press() {
        let mut s = Sheet::new(described(None));
        assert_eq!(s.focus, 1, "Not now has the focus");
        assert_eq!(s.key(Key::Enter, [1; 16]), Do::Done(Outcome::NotNow));
        assert_eq!(s.press(0, [7; 16]), Do::Spend { token: [7; 16] });
        assert_eq!(s.spent(false), Do::Redraw);
        assert!(s.lines().iter().any(|(l, t)| l.contains("didn't count") && *t == Tone::Marked));
        assert_eq!(s.spent(true), Do::Done(Outcome::Install));
        assert_eq!(s.key(Key::Up, [0; 16]), Do::Redraw);
        assert_eq!(s.key(Key::Space, [3; 16]), Do::Nothing, "frescod wouldn't count it");
        assert_eq!(s.key(Key::Enter, [3; 16]), Do::Spend { token: [3; 16] });
        assert_eq!(s.key(Key::Escape, [0; 16]), Do::Done(Outcome::NotNow));
        assert_eq!(s.press(5, [0; 16]), Do::Nothing);
    }

    #[test]
    fn says_what_it_is_and_may_do() {
        let s = Sheet::new(described(None));
        assert_eq!(s.title(), "Install Hello?");
        let l = s.lines();
        assert!(l.iter().any(|(x, _)| x.contains("from the Atrium catalog, signed by key 0123456789ab")));
        assert!(l.contains(&("  use the network".into(), Tone::Marked)));
        assert!(l.contains(&("  read and write the clipboard".into(), Tone::Body)));
        assert!(l.iter().any(|(x, _)| x == "2.5 MB to download."));
        let u = Sheet::new(described(Some("1.0")));
        assert_eq!(u.title(), "Update Hello to 1.1?");
        assert_eq!(u.label(Row::Install), "Update");
        assert!(u.lines().iter().any(|(x, _)| x == "You have 1.0."));
        assert!(u.lines().iter().any(|(x, _)| x == "It asks for nothing new."));
        assert!(!u.lines().iter().any(|(x, _)| x.contains("clipboard")));
        let mut d = described(Some("1.0"));
        d.added = vec!["network".into()];
        let l = Sheet::new(d).lines();
        assert!(l.iter().any(|(x, _)| x == "It now also asks to:"));
        assert!(l.contains(&("  use the network".into(), Tone::Marked)));
        assert!(!l.iter().any(|(x, _)| x.contains("clipboard")));
        let f = Sheet::new(Described { kind: "font".into(), capabilities: vec![], ..described(None) });
        let mut t = described(None);
        (t.third_party, t.publisher_name, t.publisher_domains, t.catalog, t.recovered) =
            (true, "Example Ltd".into(), vec!["example.com".into()], "Example Apps".into(), true);
        let l = Sheet::new(t).lines();
        assert!(l.iter().any(|(x, _)| x.contains("from Example Ltd (example.com), in the Example Apps catalog you added")));
        assert!(l.contains(&("Atrium has not reviewed this catalog's apps.".into(), Tone::Marked)));
        assert!(l.iter().any(|(x, t)| x.starts_with("Its publisher lost its key") && *t == Tone::Marked));
        let c = Sheet::catalog(Adding { name: "Example Apps".into(), url: "https://apps.example.com/cat/".into(),
                                        root_sha256: "ab".repeat(32), warning: "Apps from this catalog are checked by nobody.".into() });
        assert_eq!((c.title().as_str(), c.label(Row::Install), c.window_title()), ("Add the catalog Example Apps?", "Add", "Add a catalog"));
        assert!(c.lines().contains(&("Apps from this catalog are checked by nobody.".into(), Tone::Marked)));
        assert_eq!(c.focus, 1, "Not now has the focus");
        assert_eq!(f.title(), "Install Hello?");
        assert!(f.lines().iter().any(|(x, _)| x.starts_with("Fonts run nothing")));
    }

    #[test]
    fn published_source_provenance_renders_sanitized_host_commit_and_kind() {
        let summary = "Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)";
        let app = Described {
            source_summary: Some(summary.into()),
            ..described(None)
        };
        let sheet = Sheet::new(app);
        assert_eq!(sheet.source_line().as_deref(), Some(summary));
        assert!(sheet.lines().contains(&(summary.into(), Tone::Quiet)));

        // with_source_summary also updates and prefixes cleanly.
        let updated = sheet.with_source_summary(Some("code.example.org/team/app@0123456789ab (meson)"));
        let expected = "Source: code.example.org/team/app@0123456789ab (meson)";
        assert_eq!(updated.source_line().as_deref(), Some(expected));
        assert!(updated.lines().contains(&(expected.into(), Tone::Quiet)));
    }

    #[test]
    fn missing_source_provenance_renders_not_published_for_catalog_releases() {
        let sheet = Sheet::new(described(None));
        assert_eq!(sheet.source_line().as_deref(), Some("Source: not published"));
        assert!(sheet.lines().contains(&("Source: not published".into(), Tone::Quiet)));

        // Add-catalog sheets and local side-loads do not emit "Source: not published".
        let cat = Sheet::catalog(Adding {
            name: "Example".into(),
            url: "https://example.org/cat/".into(),
            root_sha256: "ab".repeat(32),
            warning: "warn".into(),
        });
        assert_eq!(cat.source_line(), None);
        assert!(!cat.lines().iter().any(|(l, _)| l.starts_with("Source:")));

        let local = Sheet::new(Described { local: true, ..described(None) });
        assert_eq!(local.source_line(), None);
        assert!(!local.lines().iter().any(|(l, _)| l.starts_with("Source:")));
    }

    #[test]
    fn hostile_and_oversized_source_provenance_is_sanitized_and_bounded() {
        let hostile = format!(
            "Source: \x1b[31m\x1b]0;spoof\x07evil.example/repo\u{202E}exe\r\n\t\0/{}@1234567890ab (cmake)",
            "a".repeat(300)
        );
        let mut sheet = Sheet::new(Described {
            source_summary: Some(hostile.clone()),
            ..described(None)
        });
        let line = sheet.source_line().expect("sanitized line");
        assert!(line.starts_with("Source: evil.example/repoexe "));
        assert!(line.len() <= opifex::proto::MAX_SOURCE_SUMMARY_LEN);
        assert!(line.ends_with("..."));
        assert!(line.bytes().all(|b| (0x20..=0x7e).contains(&b)));
        assert!(!line.contains('\x1b') && !line.contains('\n') && !line.contains('\r') && !line.contains('\0'));
        assert!(sheet.lines().contains(&(line.clone(), Tone::Quiet)));

        // Direct field mutation with control-only bytes still fails closed to "Source: not published".
        sheet.source_summary = Some("\x1b[31m\r\n\t\0\u{202E}   ".into());
        assert_eq!(sheet.source_line().as_deref(), Some("Source: not published"));
        assert!(sheet.lines().contains(&("Source: not published".into(), Tone::Quiet)));
        assert_eq!(sheet.rows(), &ROWS);
    }

    #[test]
    fn rebuild_from_source_row_only_appears_with_signed_catalog_provenance() {
        // Without source_summary: exact 2-row [Install, NotNow] layout, focus on NotNow (1).
        let no_src = Sheet::new(described(None));
        assert_eq!(no_src.rows(), &ROWS);
        assert_eq!(no_src.focus, 1);

        // Catalog addition: exact 2-row layout.
        let cat = Sheet::catalog(Adding {
            name: "Example".into(),
            url: "https://example.org/cat/".into(),
            root_sha256: "ab".repeat(32),
            warning: "warn".into(),
        });
        assert_eq!(cat.rows(), &ROWS);
        assert_eq!(cat.focus, 1);

        // Local side-load even with source_summary: exact 2-row layout.
        let local = Sheet::new(Described {
            local: true,
            source_summary: Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into()),
            ..described(None)
        });
        assert_eq!(local.rows(), &ROWS);
        assert_eq!(local.focus, 1);

        // Runtime-only update even with source_summary: exact 2-row layout.
        let rt_only = Sheet::new(Described {
            runtime_only: true,
            source_summary: Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into()),
            ..described(None)
        });
        assert_eq!(rt_only.rows(), &ROWS);
        assert_eq!(rt_only.focus, 1);

        // Non-app package (e.g. font) even with source_summary: exact 2-row layout.
        let font = Sheet::new(Described {
            kind: "font".into(),
            source_summary: Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into()),
            ..described(None)
        });
        assert_eq!(font.rows(), &ROWS);
        assert_eq!(font.focus, 1);
        assert!(!font.can_rebuild_from_source());

        // Catalog release with signed provenance: 3-row [Install, RebuildFromSource, NotNow],
        // default focus strictly on NotNow (index 2).
        let with_src = Sheet::new(Described {
            source_summary: Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into()),
            ..described(None)
        });
        assert_eq!(with_src.rows(), &ROWS_WITH_REBUILD);
        assert_eq!(with_src.focus, 2, "Not now must keep default focus");
        assert_eq!(with_src.label(Row::Install), "Install");
        assert_eq!(with_src.label(Row::RebuildFromSource), "Rebuild from source");
        assert_eq!(with_src.label(Row::NotNow), "Not now");

        // with_source_summary keeps default focus on NotNow as row count changes.
        let upgraded = no_src.with_source_summary(Some("github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)"));
        assert_eq!(upgraded.rows(), &ROWS_WITH_REBUILD);
        assert_eq!(upgraded.focus, 2);
        let downgraded = upgraded.with_source_summary(None);
        assert_eq!(downgraded.rows(), &ROWS);
        assert_eq!(downgraded.focus, 1);
    }

    #[test]
    fn rebuild_from_source_requires_counted_press_and_preserves_notnow_default() {
        let mut s = Sheet::new(Described {
            source_summary: Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into()),
            ..described(None)
        });
        // Default focus is NotNow (2): Enter or Space alone never installs or rebuilds.
        assert_eq!(s.focus, 2);
        assert_eq!(s.key(Key::Enter, [1; 16]), Do::Done(Outcome::NotNow));
        assert_eq!(s.key(Key::Space, [1; 16]), Do::Done(Outcome::NotNow));

        // Up once moves to RebuildFromSource (1); Space is ignored (frescod only counts Enter).
        assert_eq!(s.key(Key::Up, [0; 16]), Do::Redraw);
        assert_eq!(s.focus, 1);
        assert_eq!(s.key(Key::Space, [2; 16]), Do::Nothing);
        assert_eq!(s.key(Key::Enter, [2; 16]), Do::Spend { token: [2; 16] });
        // Uncounted press shows notice and never triggers RebuildFromSource.
        assert_eq!(s.spent(false), Do::Redraw);
        assert!(s.lines().iter().any(|(l, t)| l.contains("didn't count") && *t == Tone::Marked));
        // Counted press triggers Outcome::RebuildFromSource.
        assert_eq!(s.press(1, [3; 16]), Do::Spend { token: [3; 16] });
        assert_eq!(s.spent(true), Do::Done(Outcome::RebuildFromSource));

        // Pressing Install (0) after a failed RebuildFromSource spend switches pending back to Install.
        assert_eq!(s.press(1, [4; 16]), Do::Spend { token: [4; 16] });
        assert_eq!(s.spent(false), Do::Redraw);
        assert_eq!(s.press(0, [5; 16]), Do::Spend { token: [5; 16] });
        assert_eq!(s.spent(true), Do::Done(Outcome::Install));

        // Keyboard cycling across all 3 rows works cleanly in both directions.
        s.focus = 2;
        assert_eq!(s.key(Key::Down, [0; 16]), Do::Redraw);
        assert_eq!(s.focus, 0);
        assert_eq!(s.key(Key::Tab, [0; 16]), Do::Redraw);
        assert_eq!(s.focus, 1);
        assert_eq!(s.key(Key::Tab, [0; 16]), Do::Redraw);
        assert_eq!(s.focus, 2);
        assert_eq!(s.press(2, [6; 16]), Do::Done(Outcome::NotNow));
        assert_eq!(s.press(3, [6; 16]), Do::Nothing);
    }

    #[test]
    fn rebuild_from_source_cannot_bypass_multipage_runtime_consent() {
        let mut app = described(None);
        app.source_summary = Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into());
        app.runtime_updates = vec!["org.atrium.codec 1.0".into(); 12];
        let mut sheet = Sheet::new(app);
        assert_eq!(sheet.rows(), &ROWS_WITH_REBUILD);
        assert_eq!(sheet.focus, 2);
        assert_eq!(sheet.label(Row::Install), "Continue");
        // Pressing RebuildFromSource before seeing every runtime page must not complete.
        assert_eq!(sheet.press(1, [9; 16]), Do::Nothing);
        // Advance through all pages via Continue + Spend.
        while sheet.label(Row::Install) == "Continue" {
            assert_eq!(sheet.press(0, [1; 16]), Do::Spend { token: [1; 16] });
            assert_eq!(sheet.spent(true), Do::NextPage);
            assert_eq!(sheet.focus, 2, "focus resets to NotNow on every page");
        }
        // On the final page, RebuildFromSource requires Spend and then returns RebuildFromSource.
        assert_eq!(sheet.press(1, [8; 16]), Do::Spend { token: [8; 16] });
        assert_eq!(sheet.spent(true), Do::Done(Outcome::RebuildFromSource));
    }
}

#[cfg(test)]
mod w19_tests {
    use super::*;

    #[test]
    fn page_and_focus_helpers_resist_overflow_and_zero_len() {
        assert_eq!(page_start_index(usize::MAX, 10), usize::MAX);
        assert!(!page_has_more(usize::MAX, 10, 100));
        assert!(page_has_more(0, 10, 11));
        assert_eq!(step_row_focus(0, 0, true), 0);
        assert_eq!(step_row_focus(usize::MAX, 3, true), 0);
        assert_eq!(step_row_focus(0, 3, false), 2);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_step_row_focus_in_bounds() {
        let cur: usize = kani::any();
        let len: usize = kani::any();
        let down: bool = kani::any();
        let next = step_row_focus(cur, len, down);
        if len == 0 {
            assert_eq!(next, 0);
        } else {
            assert!(next < len);
        }
    }

    #[kani::proof]
    fn verify_page_start_monotone_and_safe() {
        let page: u16 = kani::any();
        let pl: u8 = kani::any();
        kani::assume(pl > 0 && pl <= 64);
        let start = page_start_index(page as usize, pl as usize);
        assert_eq!(start, (page as usize) * (pl as usize));
    }

    #[kani::proof]
    fn verify_page_has_more_implies_nonempty_tail() {
        let page: u16 = kani::any();
        let pl: u8 = kani::any();
        let total: u16 = kani::any();
        kani::assume(pl > 0 && pl <= 64);
        if page_has_more(page as usize, pl as usize, total as usize) {
            let start = page_start_index(page as usize, pl as usize);
            assert!(start < total as usize);
        }
    }
}
